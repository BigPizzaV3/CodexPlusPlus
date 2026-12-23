//! 云同步端到端加密信封（PBKDF2-HMAC-SHA256 + gzip + AES-256-GCM）。
//!
//! 远端存储（WebDAV / S3）只保存加密后的 JSON 信封，不含明文配置与 API Key；
//! 元数据（版本、KDF、迭代次数、盐、算法、压缩方式）绑定进 GCM AAD，防篡改与降级攻击。

use std::io::{Read, Write};

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::rand_core::{OsRng, RngCore};
use aes_gcm::aead::{Aead, KeyInit, Nonce, Payload};
use anyhow::{Context, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const ENVELOPE_VERSION: u32 = 1;
pub const DEFAULT_PBKDF2_ITERATIONS: u32 = 600_000;
pub const MAX_PBKDF2_ITERATIONS: u32 = 2_000_000;
pub const KDF_PBKDF2_HMAC_SHA256: &str = "pbkdf2-hmac-sha256";
pub const CIPHER_AES_256_GCM: &str = "aes-256-gcm";
pub const COMPRESSION_GZIP: &str = "gzip";
/// 压缩前和解压后的明文共用上限，避免生成无法恢复的快照。
pub const MAX_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;

const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const DECRYPT_FAILED_MSG: &str = "解密失败：同步口令不正确或云端数据已损坏";

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptedEnvelope {
    pub version: u32,
    pub kdf: String,
    pub iterations: u32,
    pub salt_b64: String,
    pub cipher: String,
    pub nonce_b64: String,
    pub compression: String,
    pub ciphertext_b64: String,
}

/// 纯 Rust PBKDF2-HMAC-SHA256（RFC 2898 / RFC 6070）。
pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    if out.is_empty() || iterations == 0 {
        return;
    }
    let base_mac = <HmacSha256 as hmac::Mac>::new_from_slice(password).expect("HMAC 接受任意长度密钥");
    for (chunk_index, chunk) in out.chunks_mut(32).enumerate() {
        let block_index = (chunk_index as u32)
            .checked_add(1)
            .expect("PBKDF2 块索引溢出");
        let mut mac = base_mac.clone();
        mac.update(salt);
        mac.update(&block_index.to_be_bytes());
        let mut u = [0u8; 32];
        u.copy_from_slice(&mac.finalize().into_bytes());
        let mut acc = u;

        for _ in 1..iterations {
            let mut next_mac = base_mac.clone();
            next_mac.update(&u);
            u.copy_from_slice(&next_mac.finalize().into_bytes());
            for (dst, src) in acc.iter_mut().zip(u.iter()) {
                *dst ^= *src;
            }
        }
        chunk.copy_from_slice(&acc[..chunk.len()]);
    }
}

/// 计算字节序列的 SHA-256 小写十六进制摘要。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_lower(&digest)
}

/// 将字节编码为小写十六进制字符串。
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn zeroize_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: `byte` is a valid, aligned, uniquely borrowed mutable reference
        // into `bytes`; writing 0 via `write_volatile` followed by a compiler fence
        // prevents LLVM dead-store elimination from eliding secret key erasure.
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn build_aad(
    version: u32,
    kdf: &str,
    iterations: u32,
    salt_b64: &str,
    cipher: &str,
    compression: &str,
) -> Vec<u8> {
    format!("{version}|{kdf}|{iterations}|{salt_b64}|{cipher}|{compression}").into_bytes()
}

/// 使用默认迭代次数（600,000）压缩并加密明文字节。
pub fn encrypt_bytes(plaintext: &[u8], passphrase: &str) -> anyhow::Result<EncryptedEnvelope> {
    encrypt_bytes_with_iterations(plaintext, passphrase, DEFAULT_PBKDF2_ITERATIONS)
}

/// 使用指定 PBKDF2 迭代次数压缩并加密明文字节。
pub fn encrypt_bytes_with_iterations(
    plaintext: &[u8],
    passphrase: &str,
    iterations: u32,
) -> anyhow::Result<EncryptedEnvelope> {
    ensure!(!passphrase.is_empty(), "同步口令不能为空");
    ensure!(
        (1..=MAX_PBKDF2_ITERATIONS).contains(&iterations),
        "PBKDF2 迭代次数超出允许范围（1..={MAX_PBKDF2_ITERATIONS}）"
    );

    ensure!(
        plaintext.len() <= MAX_DECOMPRESSED_BYTES,
        "云同步数据压缩前超过 32 MiB 上限，已停止上传，请缩小同步范围"
    );

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(plaintext)
        .context("gzip 压缩云同步数据失败")?;
    let compressed = encoder.finish().context("完成 gzip 压缩失败")?;

    let mut salt = [0u8; SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut salt);
    OsRng.fill_bytes(&mut nonce_bytes);

    let mut key = [0u8; KEY_LEN];
    pbkdf2_hmac_sha256(passphrase.as_bytes(), &salt, iterations, &mut key);

    let salt_b64 = STANDARD.encode(salt);
    let nonce_b64 = STANDARD.encode(nonce_bytes);
    let aad = build_aad(
        ENVELOPE_VERSION,
        KDF_PBKDF2_HMAC_SHA256,
        iterations,
        &salt_b64,
        CIPHER_AES_256_GCM,
        COMPRESSION_GZIP,
    );

    let cipher = Aes256Gcm::new_from_slice(&key).expect("AES-256-GCM 密钥长度固定为 32 字节");
    zeroize_bytes(&mut key);

    let nonce = Nonce::<Aes256Gcm>::from(nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: compressed.as_slice(),
                aad: aad.as_slice(),
            },
        )
        .map_err(|_| anyhow::anyhow!("AES-256-GCM 加密失败"))?;

    Ok(EncryptedEnvelope {
        version: ENVELOPE_VERSION,
        kdf: KDF_PBKDF2_HMAC_SHA256.to_string(),
        iterations,
        salt_b64,
        cipher: CIPHER_AES_256_GCM.to_string(),
        nonce_b64,
        compression: COMPRESSION_GZIP.to_string(),
        ciphertext_b64: STANDARD.encode(ciphertext),
    })
}

/// 校验信封元数据、解密并安全解压明文字节。
pub fn decrypt_bytes(envelope: &EncryptedEnvelope, passphrase: &str) -> anyhow::Result<Vec<u8>> {
    ensure!(!passphrase.is_empty(), "同步口令不能为空");
    ensure!(
        envelope.version == ENVELOPE_VERSION,
        "不支持的云同步信封版本：{}",
        envelope.version
    );
    ensure!(
        envelope.kdf == KDF_PBKDF2_HMAC_SHA256,
        "不支持的密钥派生算法：{}",
        envelope.kdf
    );
    ensure!(
        envelope.cipher == CIPHER_AES_256_GCM,
        "不支持的加密算法：{}",
        envelope.cipher
    );
    ensure!(
        envelope.compression == COMPRESSION_GZIP,
        "不支持的压缩格式：{}",
        envelope.compression
    );
    ensure!(
        (1..=MAX_PBKDF2_ITERATIONS).contains(&envelope.iterations),
        "云端信封的 PBKDF2 迭代次数不合法：{}",
        envelope.iterations
    );

    let salt = STANDARD
        .decode(envelope.salt_b64.trim())
        .map_err(|_| anyhow::anyhow!(DECRYPT_FAILED_MSG))?;
    if salt.is_empty() {
        bail!(DECRYPT_FAILED_MSG);
    }

    let nonce_vec = STANDARD
        .decode(envelope.nonce_b64.trim())
        .map_err(|_| anyhow::anyhow!(DECRYPT_FAILED_MSG))?;
    let nonce_bytes: [u8; NONCE_LEN] = nonce_vec
        .try_into()
        .map_err(|_| anyhow::anyhow!(DECRYPT_FAILED_MSG))?;

    let ciphertext = STANDARD
        .decode(envelope.ciphertext_b64.trim())
        .map_err(|_| anyhow::anyhow!(DECRYPT_FAILED_MSG))?;

    let mut key = [0u8; KEY_LEN];
    pbkdf2_hmac_sha256(passphrase.as_bytes(), &salt, envelope.iterations, &mut key);

    let aad = build_aad(
        envelope.version,
        &envelope.kdf,
        envelope.iterations,
        &envelope.salt_b64,
        &envelope.cipher,
        &envelope.compression,
    );

    let cipher = Aes256Gcm::new_from_slice(&key).expect("AES-256-GCM 密钥长度固定为 32 字节");
    zeroize_bytes(&mut key);

    let nonce = Nonce::<Aes256Gcm>::from(nonce_bytes);
    let compressed = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: ciphertext.as_slice(),
                aad: aad.as_slice(),
            },
        )
        .map_err(|_| anyhow::anyhow!(DECRYPT_FAILED_MSG))?;

    let mut decoder = GzDecoder::new(compressed.as_slice());
    let mut limited = (&mut decoder).take((MAX_DECOMPRESSED_BYTES as u64) + 1);
    let mut plaintext = Vec::new();
    limited
        .read_to_end(&mut plaintext)
        .map_err(|_| anyhow::anyhow!(DECRYPT_FAILED_MSG))?;
    if plaintext.len() > MAX_DECOMPRESSED_BYTES {
        bail!("云端数据解压后超过 32 MiB 上限，已中止恢复");
    }
    Ok(plaintext)
}
