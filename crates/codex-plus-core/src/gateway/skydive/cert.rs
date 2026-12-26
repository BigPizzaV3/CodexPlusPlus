//! Skydive 官方应用本地桥接证书管理（纯 Rust `rcgen` + `rustls`，零外部命令生成）。
//!
//! - 根证书（`ca.pem` / `ca-key.pem`）保存在状态目录 `skydive-bridge-certs/`，一旦生成不覆盖，
//!   避免每次重启让钥匙串信任失效；附加 `BasicConstraints(CA, pathLen=0)` 与 `NameConstraints`
//!   （仅允许 `chatgpt.com` 与 `localhost`），最大限度收窄本地 CA 信任边界。
//! - `chatgpt.com` 叶子证书有效期 90 天（低于 Apple SecTrust 398 天上限），携带 AKI 扩展、
//!   ECDSA 专用 `DigitalSignature` 与随机 16 字节正整数序列号，剩余不足 7 天时自动用已有 CA 重签。
//! - macOS 信任写入当前用户的登录钥匙串（无需 root），查询结果带 5 秒短时缓存，并支持一键撤销与清理。

use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, NameConstraints, SanType, SerialNumber,
};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
#[cfg(target_os = "macos")]
use sha1::Digest as _;
use tokio_rustls::TlsAcceptor;

pub const CERT_SUBDIR: &str = "skydive-bridge-certs";
pub const CA_CERT_FILE: &str = "ca.pem";
pub const CA_KEY_FILE: &str = "ca-key.pem";
pub const LEAF_CERT_FILE: &str = "chatgpt.com.pem";
pub const LEAF_KEY_FILE: &str = "chatgpt.com-key.pem";
pub const CA_COMMON_NAME: &str = "Codex++ Skydive Local CA";

/// 叶子证书签发有效期：90 天（`now - 1d` .. `now + 89d`），严格低于 Apple SecTrust 398 天与 SC-081 200 天限制。
pub const LEAF_VALIDITY_DAYS: i64 = 90;
pub const MAX_ACCEPTED_LEAF_VALIDITY_DAYS: i64 = 180;
const MIN_REMAINING_VALIDITY_SECS: i64 = 7 * 86_400;
const TRUST_CACHE_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct BridgeCertBundle {
    pub cert_dir: PathBuf,
    pub ca_cert_path: PathBuf,
    pub ca_key_path: PathBuf,
    pub leaf_cert_path: PathBuf,
    pub leaf_key_path: PathBuf,
    pub ca_cert_pem: String,
    pub leaf_cert_pem: String,
    pub leaf_key_pem: String,
    pub newly_generated: bool,
}

impl BridgeCertBundle {
    pub fn build_tls_acceptor(&self) -> Result<TlsAcceptor> {
        build_tls_acceptor(&self.leaf_cert_pem, &self.leaf_key_pem)
    }
}

pub fn default_cert_dir() -> PathBuf {
    crate::paths::default_app_state_dir().join(CERT_SUBDIR)
}

/// 确保本地 Root CA 与 90 天 `chatgpt.com` 叶子证书存在且有效。
pub fn ensure_local_certs(cert_dir: &Path) -> Result<BridgeCertBundle> {
    let ca_cert_path = cert_dir.join(CA_CERT_FILE);
    let ca_key_path = cert_dir.join(CA_KEY_FILE);
    let leaf_cert_path = cert_dir.join(LEAF_CERT_FILE);
    let leaf_key_path = cert_dir.join(LEAF_KEY_FILE);
    let now_unix = current_unix_secs();

    if ca_cert_path.is_file() && ca_key_path.is_file() {
        let ca_cert_pem = fs::read_to_string(&ca_cert_path)?;
        let ca_key_pem = fs::read_to_string(&ca_key_path)?;
        if let Ok(ca_chain) = parse_cert_chain_pem(&ca_cert_pem)
            && is_ca_validity_compliant(&ca_cert_pem, now_unix)
            && KeyPair::from_pem(&ca_key_pem).is_ok()
        {
            if leaf_cert_path.is_file() && leaf_key_path.is_file() {
                let leaf_cert_pem = fs::read_to_string(&leaf_cert_path)?;
                let leaf_key_pem = fs::read_to_string(&leaf_key_path)?;
                if build_tls_acceptor(&leaf_cert_pem, &leaf_key_pem).is_ok()
                    && is_leaf_validity_compliant(&leaf_cert_pem, now_unix)
                    && leaf_chain_matches_ca(&leaf_cert_pem, &ca_chain[0])
                {
                    return Ok(BridgeCertBundle {
                        cert_dir: cert_dir.to_path_buf(),
                        ca_cert_path,
                        ca_key_path,
                        leaf_cert_path,
                        leaf_key_path,
                        ca_cert_pem,
                        leaf_cert_pem,
                        leaf_key_pem,
                        newly_generated: false,
                    });
                }
            }
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "skydive.cert.leaf_reissued",
                serde_json::json!({ "validityDays": LEAF_VALIDITY_DAYS }),
            );
            return issue_leaf_with_existing_ca(cert_dir, ca_cert_pem, &ca_key_pem);
        }
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "skydive.cert.ca_regenerating",
            serde_json::json!({ "reason": "invalid_or_expired" }),
        );
    }

    let bundle = generate_fresh_bundle(cert_dir)?;
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "skydive.cert.bundle_generated",
        serde_json::json!({ "leafValidityDays": LEAF_VALIDITY_DAYS }),
    );
    Ok(bundle)
}

fn leaf_chain_matches_ca(leaf_cert_pem: &str, ca_der: &CertificateDer<'_>) -> bool {
    parse_cert_chain_pem(leaf_cert_pem)
        .ok()
        .is_some_and(|chain| chain.len() >= 2 && chain[1].as_ref() == ca_der.as_ref())
}

fn random_positive_serial() -> SerialNumber {
    let mut bytes = *uuid::Uuid::new_v4().as_bytes();
    // ASN.1 INTEGER 正数：最高位清 0，保证非零。
    bytes[0] = (bytes[0] & 0x7F) | 0x01;
    SerialNumber::from_slice(&bytes)
}

fn ca_params() -> CertificateParams {
    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(DnType::CommonName, CA_COMMON_NAME);
    params
        .distinguished_name
        .push(DnType::OrganizationName, "CodexPlusPlus");
    // pathLen=0 禁止签发中间 CA；NameConstraints 严格限定仅允许 chatgpt.com 与 localhost。
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.name_constraints = Some(NameConstraints {
        permitted_subtrees: vec![
            GeneralSubtree::DnsName("chatgpt.com".to_string()),
            GeneralSubtree::DnsName("localhost".to_string()),
        ],
        excluded_subtrees: Vec::new(),
    });
    params.serial_number = Some(random_positive_serial());
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(3650);
    params
}

fn leaf_params() -> Result<CertificateParams> {
    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(DnType::CommonName, "chatgpt.com");
    params
        .distinguished_name
        .push(DnType::OrganizationName, "CodexPlusPlus Local Bridge");
    params.is_ca = IsCa::NoCa;
    // ECDSA P-256 服务端证书遵循 RFC 8813，仅设置 DigitalSignature，并强制写入 AKI。
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    params.serial_number = Some(random_positive_serial());
    // 仅精确覆盖 chatgpt.com（与本地测试用 localhost），绝不签发通配 *.chatgpt.com 避免误拦 ab.chatgpt.com。
    params.subject_alt_names = vec![
        SanType::DnsName("chatgpt.com".try_into().context("无效 SAN")?),
        SanType::DnsName("localhost".try_into().context("无效 SAN")?),
    ];
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(LEAF_VALIDITY_DAYS - 1);
    Ok(params)
}

fn generate_fresh_bundle(cert_dir: &Path) -> Result<BridgeCertBundle> {
    fs::create_dir_all(cert_dir)
        .with_context(|| format!("创建证书目录失败：{}", cert_dir.display()))?;
    restrict_dir_permissions(cert_dir);

    let ca_key = KeyPair::generate().context("生成本地 CA 密钥失败")?;
    let ca_key_pem = ca_key.serialize_pem();
    let ca_p = ca_params();
    let ca_cert = ca_p.self_signed(&ca_key).context("签发本地 CA 失败")?;
    let ca_cert_pem = ca_cert.pem();

    let ca_cert_path = cert_dir.join(CA_CERT_FILE);
    let ca_key_path = cert_dir.join(CA_KEY_FILE);
    fs::write(&ca_cert_path, &ca_cert_pem)?;
    write_private_key(&ca_key_path, &ca_key_pem)?;

    let mut bundle = issue_leaf_with_existing_ca(cert_dir, ca_cert_pem, &ca_key_pem)?;
    bundle.newly_generated = true;
    Ok(bundle)
}

fn issue_leaf_with_existing_ca(
    cert_dir: &Path,
    ca_cert_pem: String,
    ca_key_pem: &str,
) -> Result<BridgeCertBundle> {
    let ca_key = KeyPair::from_pem(ca_key_pem).context("读取已有 CA 密钥失败")?;
    let issuer = Issuer::new(ca_params(), ca_key);
    let leaf_key = KeyPair::generate().context("生成叶子证书密钥失败")?;
    let leaf_cert = leaf_params()?
        .signed_by(&leaf_key, &issuer)
        .context("签发 chatgpt.com 叶子证书失败")?;

    let leaf_cert_pem = format!("{}{}", leaf_cert.pem(), ca_cert_pem);
    let leaf_key_pem = leaf_key.serialize_pem();

    let ca_cert_path = cert_dir.join(CA_CERT_FILE);
    let ca_key_path = cert_dir.join(CA_KEY_FILE);
    let leaf_cert_path = cert_dir.join(LEAF_CERT_FILE);
    let leaf_key_path = cert_dir.join(LEAF_KEY_FILE);

    fs::write(&leaf_cert_path, &leaf_cert_pem)?;
    write_private_key(&leaf_key_path, &leaf_key_pem)?;

    Ok(BridgeCertBundle {
        cert_dir: cert_dir.to_path_buf(),
        ca_cert_path,
        ca_key_path,
        leaf_cert_path,
        leaf_key_path,
        ca_cert_pem,
        leaf_cert_pem,
        leaf_key_pem,
        newly_generated: false,
    })
}

fn restrict_dir_permissions(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

/// 原子创建 `0600` 私钥文件，消除写入到 chmod 之间的权限暴露窗口。
fn write_private_key(path: &Path, pem: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(pem.as_bytes())?;
        file.sync_all()?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(path, pem)?;
    }
    Ok(())
}

pub fn parse_cert_chain_pem(pem: &str) -> Result<Vec<CertificateDer<'static>>> {
    let mut certs = Vec::new();
    let mut body = String::new();
    let mut in_block = false;
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed == "-----BEGIN CERTIFICATE-----" {
            in_block = true;
            body.clear();
            continue;
        }
        if trimmed == "-----END CERTIFICATE-----" && in_block {
            in_block = false;
            let der = base64::engine::general_purpose::STANDARD
                .decode(body.trim())
                .map_err(|e| anyhow!("证书 PEM 解码失败：{e}"))?;
            certs.push(CertificateDer::from(der));
            continue;
        }
        if in_block {
            body.push_str(trimmed);
        }
    }
    if certs.is_empty() {
        bail!("PEM 中未包含 X.509 证书");
    }
    Ok(certs)
}

fn parse_private_key_pem(pem: &str) -> Result<PrivateKeyDer<'static>> {
    let mut body = String::new();
    let mut in_block = false;
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("-----BEGIN ") && trimmed.ends_with("PRIVATE KEY-----") {
            in_block = true;
            body.clear();
            continue;
        }
        if trimmed.starts_with("-----END ") && trimmed.ends_with("PRIVATE KEY-----") && in_block {
            let der = base64::engine::general_purpose::STANDARD
                .decode(body.trim())
                .map_err(|e| anyhow!("私钥 PEM 解码失败：{e}"))?;
            return Ok(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der)));
        }
        if in_block {
            body.push_str(trimmed);
        }
    }
    bail!("PEM 中未包含私钥")
}

pub fn build_tls_acceptor(leaf_cert_pem: &str, leaf_key_pem: &str) -> Result<TlsAcceptor> {
    let certs = parse_cert_chain_pem(leaf_cert_pem)?;
    let key = parse_private_key_pem(leaf_key_pem)?;
    let mut config = ServerConfig::builder_with_provider(crate::tls_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("rustls 协议配置失败：{e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| anyhow!("证书与私钥不匹配：{e}"))?;
    // 仅声明 HTTP/1.1，确保 Apple URLSession 协商到 HTTP/1.1 处理器。
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(1_775_000_000)
}

fn is_ca_validity_compliant(ca_cert_pem: &str, now_unix: i64) -> bool {
    let Ok(certs) = parse_cert_chain_pem(ca_cert_pem) else {
        return false;
    };
    let Ok((nb, na)) = parse_x509_validity_unix(certs[0].as_ref()) else {
        return false;
    };
    na > nb && now_unix >= nb && (now_unix + MIN_REMAINING_VALIDITY_SECS) < na
}

/// 返回当前磁盘 `chatgpt.com` 叶子证书剩余有效天数（供桥接诊断展示；文件缺失或解析失败返回 `None`）。
pub fn leaf_days_remaining(cert_dir: &Path) -> Option<i64> {
    let leaf = cert_dir.join(LEAF_CERT_FILE);
    let pem = fs::read_to_string(leaf).ok()?;
    let certs = parse_cert_chain_pem(&pem).ok()?;
    let (_nb, na) = parse_x509_validity_unix(certs[0].as_ref()).ok()?;
    Some((na - current_unix_secs()).div_euclid(86_400))
}

fn is_leaf_validity_compliant(leaf_cert_pem: &str, now_unix: i64) -> bool {
    let Ok(certs) = parse_cert_chain_pem(leaf_cert_pem) else {
        return false;
    };
    let Ok((nb, na)) = parse_x509_validity_unix(certs[0].as_ref()) else {
        return false;
    };
    let span = na - nb;
    span > 0
        && span <= MAX_ACCEPTED_LEAF_VALIDITY_DAYS * 86_400
        && now_unix >= nb
        && (now_unix + MIN_REMAINING_VALIDITY_SECS) < na
}

/// 直接解析 DER X.509 叶子证书的 Validity (notBefore, notAfter) Unix 时间戳。
pub fn parse_x509_validity_unix(cert_der: &[u8]) -> Result<(i64, i64)> {
    let (_, cert_body, _) = read_der_tlv(cert_der)?;
    let (tbs_tag, tbs_body, _) = read_der_tlv(cert_body)?;
    if tbs_tag != 0x30 {
        bail!("TBSCertificate 不是 SEQUENCE");
    }
    let (first_tag, _, after_first) = read_der_tlv(tbs_body)?;
    let rest = if first_tag == 0xA0 {
        let (_, _, after_serial) = read_der_tlv(after_first)?;
        after_serial
    } else {
        after_first
    };
    let (_, _, after_sig) = read_der_tlv(rest)?;
    let (_, _, after_issuer) = read_der_tlv(after_sig)?;
    let (val_tag, val_body, _) = read_der_tlv(after_issuer)?;
    if val_tag != 0x30 {
        bail!("Validity 不是 SEQUENCE");
    }
    let (nb_tag, nb_val, after_nb) = read_der_tlv(val_body)?;
    let (na_tag, na_val, _) = read_der_tlv(after_nb)?;
    Ok((
        parse_asn1_time_unix(nb_tag, nb_val)?,
        parse_asn1_time_unix(na_tag, na_val)?,
    ))
}

fn read_der_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    if input.len() < 2 {
        bail!("DER TLV 长度不足");
    }
    let tag = input[0];
    let len_byte = input[1];
    let (len, hdr) = if (len_byte & 0x80) == 0 {
        (len_byte as usize, 2)
    } else {
        let count = (len_byte & 0x7F) as usize;
        if count == 0 || count > 4 || input.len() < 2 + count {
            bail!("DER 长度字段无效");
        }
        let mut l = 0usize;
        for &b in &input[2..2 + count] {
            l = (l << 8) | (b as usize);
        }
        (l, 2 + count)
    };
    if input.len() < hdr + len {
        bail!("DER 内容越界");
    }
    Ok((tag, &input[hdr..hdr + len], &input[hdr + len..]))
}

fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

fn parse_asn1_time_unix(tag: u8, bytes: &[u8]) -> Result<i64> {
    let s = std::str::from_utf8(bytes)
        .map_err(|_| anyhow!("ASN.1 时间非 UTF-8"))?
        .trim_end_matches('Z');
    if !s.is_ascii() {
        bail!("ASN.1 时间包含非 ASCII 字符");
    }
    let (year, rest) = match tag {
        0x17 => {
            if s.len() < 12 {
                bail!("UTCTime 长度无效");
            }
            let yy: i32 = s[0..2].parse()?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, &s[2..])
        }
        0x18 => {
            if s.len() < 14 {
                bail!("GeneralizedTime 长度无效");
            }
            (s[0..4].parse()?, &s[4..])
        }
        _ => bail!("未知 ASN.1 时间标记 0x{tag:02x}"),
    };
    if rest.len() < 10 {
        bail!("ASN.1 时间字段不完整");
    }
    let month: u8 = rest[0..2].parse()?;
    let day: u8 = rest[2..4].parse()?;
    let hour: i64 = rest[4..6].parse()?;
    let min: i64 = rest[6..8].parse()?;
    let sec: i64 = rest[8..10].parse()?;
    Ok(days_from_civil(year, month, day) * 86_400 + hour * 3600 + min * 60 + sec)
}

fn trust_cache() -> &'static Mutex<HashMap<PathBuf, (bool, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (bool, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn invalidate_trust_cache(cert_dir: &Path) {
    trust_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(cert_dir);
}

fn check_ca_trusted_uncached(cert_dir: &Path) -> bool {
    let leaf = cert_dir.join(LEAF_CERT_FILE);
    let ca = cert_dir.join(CA_CERT_FILE);
    if !leaf.is_file() || !ca.is_file() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/security")
            .args(["verify-cert", "-q", "-L", "-c"])
            .arg(&leaf)
            .args(["-p", "ssl", "-n", "chatgpt.com"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (leaf, ca);
        false
    }
}

/// 检查本机系统是否已信任该目录下的 `chatgpt.com` 叶子证书（5 秒短时缓存，避免轮询频繁 fork）。
pub fn is_ca_trusted(cert_dir: &Path) -> bool {
    if let Some((trusted, exp)) = trust_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(cert_dir)
        .copied()
        && Instant::now() < exp
    {
        return trusted;
    }
    let trusted = check_ca_trusted_uncached(cert_dir);
    trust_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(cert_dir.to_path_buf(), (trusted, Instant::now() + TRUST_CACHE_TTL));
    trusted
}

#[cfg(target_os = "macos")]
fn default_user_keychain() -> Option<PathBuf> {
    if let Ok(out) = std::process::Command::new("/usr/bin/security")
        .args(["default-keychain", "-d", "user"])
        .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let trimmed = text.trim().trim_matches('"');
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    crate::user_dirs::BaseDirs::new()
        .map(|dirs| dirs.home_dir().join("Library/Keychains/login.keychain-db"))
}

#[cfg(target_os = "macos")]
fn ca_sha1_hex(ca_path: &Path) -> Option<String> {
    let pem = fs::read_to_string(ca_path).ok()?;
    let certs = parse_cert_chain_pem(&pem).ok()?;
    let digest = sha1::Sha1::digest(certs[0].as_ref());
    Some(digest.iter().map(|b| format!("{b:02X}")).collect())
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn classify_trust_stderr(stderr_raw: &str, default_err: &'static str) -> &'static str {
    let stderr = stderr_raw.to_ascii_lowercase();
    if stderr.contains("interaction is not allowed")
        || stderr.contains("errsecinteractionnotallowed")
        || stderr.contains("-25308")
        || stderr.contains("keychain is locked")
    {
        return "keychain_locked";
    }
    if stderr.contains("canceled") || stderr.contains("cancelled") || stderr.contains("-128") {
        return "auth_cancelled";
    }
    default_err
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_security_sha1_hashes(output: &str) -> Vec<String> {
    let mut hashes = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some((label, value)) = trimmed.split_once(':')
            && label.trim().eq_ignore_ascii_case("SHA-1 hash")
        {
            let hex = value.trim().to_ascii_uppercase();
            if hex.len() == 40
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
                && !hashes.contains(&hex)
            {
                hashes.push(hex);
            }
        }
    }
    hashes
}

#[cfg(target_os = "macos")]
fn find_keychain_ca_sha1s_by_cn(keychain: &Path) -> Vec<String> {
    let Ok(out) = std::process::Command::new("/usr/bin/security")
        .args(["find-certificate", "-a", "-c", CA_COMMON_NAME, "-Z"])
        .arg(keychain)
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_security_sha1_hashes(&String::from_utf8_lossy(&out.stdout))
}

/// 将本地 Root CA 加入当前用户的 macOS 登录钥匙串信任列表（无需 sudo，会触发系统原生确认框）。
pub fn trust_ca(cert_dir: &Path) -> std::result::Result<(), &'static str> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cert_dir;
        Err("bridge_unsupported")
    }
    #[cfg(target_os = "macos")]
    {
        let bundle = ensure_local_certs(cert_dir).map_err(|_| "cert_generate_failed")?;
        invalidate_trust_cache(cert_dir);
        if check_ca_trusted_uncached(cert_dir) {
            return Ok(());
        }
        let keychain = default_user_keychain().ok_or("cert_trust_failed")?;
        let out = std::process::Command::new("/usr/bin/security")
            .args(["add-trusted-cert", "-r", "trustRoot", "-p", "ssl", "-k"])
            .arg(&keychain)
            .arg(&bundle.ca_cert_path)
            .output()
            .map_err(|_| "cert_trust_failed")?;
        invalidate_trust_cache(cert_dir);
        if !out.status.success() {
            let code = classify_trust_stderr(
                &String::from_utf8_lossy(&out.stderr),
                "cert_trust_failed",
            );
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "skydive.cert.trust_failed",
                serde_json::json!({ "errorCode": code }),
            );
            return Err(code);
        }
        if !check_ca_trusted_uncached(cert_dir) {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "skydive.cert.trust_failed",
                serde_json::json!({ "errorCode": "verify_after_trust_failed" }),
            );
            return Err("cert_trust_failed");
        }
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "skydive.cert.trusted",
            serde_json::json!({ "leafDaysRemaining": leaf_days_remaining(cert_dir) }),
        );
        Ok(())
    }
}

/// 从 macOS 钥匙串撤销本地 Root CA 信任，并按当前 SHA-1 与 CN 清理登录钥匙串中的全部历史同名 CA 实体。
pub fn untrust_ca(cert_dir: &Path) -> std::result::Result<(), &'static str> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cert_dir;
        Err("bridge_unsupported")
    }
    #[cfg(target_os = "macos")]
    {
        let ca = cert_dir.join(CA_CERT_FILE);
        invalidate_trust_cache(cert_dir);

        if ca.is_file()
            && let Ok(out) = std::process::Command::new("/usr/bin/security")
                .args(["remove-trusted-cert"])
                .arg(&ca)
                .output()
            && !out.status.success()
        {
            let err = classify_trust_stderr(
                &String::from_utf8_lossy(&out.stderr),
                "cert_untrust_failed",
            );
            if matches!(err, "auth_cancelled" | "keychain_locked") {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "skydive.cert.untrust_aborted",
                    serde_json::json!({ "errorCode": err }),
                );
                return Err(err);
            }
        }

        let mut deleted_count = 0usize;
        if let Some(keychain) = default_user_keychain() {
            let mut hashes = find_keychain_ca_sha1s_by_cn(&keychain);
            if ca.is_file()
                && let Some(sha1_hex) = ca_sha1_hex(&ca)
                && !hashes.contains(&sha1_hex)
            {
                hashes.push(sha1_hex);
            }
            for sha1_hex in hashes {
                if let Ok(out) = std::process::Command::new("/usr/bin/security")
                    .args(["delete-certificate", "-Z", &sha1_hex])
                    .arg(&keychain)
                    .output()
                {
                    if out.status.success() {
                        deleted_count += 1;
                    } else {
                        let err = classify_trust_stderr(
                            &String::from_utf8_lossy(&out.stderr),
                            "cert_untrust_failed",
                        );
                        if matches!(err, "auth_cancelled" | "keychain_locked") {
                            let _ = crate::diagnostic_log::append_diagnostic_log(
                                "skydive.cert.untrust_aborted",
                                serde_json::json!({ "errorCode": err }),
                            );
                            return Err(err);
                        }
                    }
                }
            }
        }

        if ca.is_file() && check_ca_trusted_uncached(cert_dir) {
            let _ = std::process::Command::new("/usr/bin/security")
                .args(["remove-trusted-cert", "-d"])
                .arg(&ca)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        invalidate_trust_cache(cert_dir);
        if ca.is_file() && check_ca_trusted_uncached(cert_dir) {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "skydive.cert.untrust_failed",
                serde_json::json!({ "deletedCount": deleted_count }),
            );
            return Err("cert_untrust_failed");
        }
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "skydive.cert.untrusted",
            serde_json::json!({ "deletedCount": deleted_count }),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_compliant_90d_leaf_and_reuses_existing_ca() {
        let dir = tempfile::tempdir().unwrap();
        let first = ensure_local_certs(dir.path()).unwrap();
        assert!(first.newly_generated);
        assert!(first.ca_cert_path.is_file());
        assert!(first.leaf_cert_path.is_file());
        assert!(first.build_tls_acceptor().is_ok());

        let certs = parse_cert_chain_pem(&first.leaf_cert_pem).unwrap();
        assert_eq!(certs.len(), 2, "叶子证书文件应包含叶子+CA链");
        let (nb, na) = parse_x509_validity_unix(certs[0].as_ref()).unwrap();
        let days = (na - nb) / 86_400;
        assert!((88..=92).contains(&days), "叶子有效期应约 90 天，实际 {days}");

        let second = ensure_local_certs(dir.path()).unwrap();
        assert!(!second.newly_generated);
        assert_eq!(second.ca_cert_pem, first.ca_cert_pem);
        assert_eq!(second.leaf_cert_pem, first.leaf_cert_pem);

        fs::remove_file(&first.leaf_cert_path).unwrap();
        let reissued = ensure_local_certs(dir.path()).unwrap();
        assert!(!reissued.newly_generated);
        assert_eq!(reissued.ca_cert_pem, first.ca_cert_pem);
        assert_ne!(reissued.leaf_cert_pem, first.leaf_cert_pem);
        assert!(reissued.build_tls_acceptor().is_ok());
    }

    #[test]
    fn rejects_non_ascii_asn1_time_without_panicking() {
        assert!(parse_asn1_time_unix(0x17, "中文时间测试".as_bytes()).is_err());
    }

    #[test]
    fn reports_leaf_days_remaining_and_parses_keychain_hashes_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(leaf_days_remaining(dir.path()), None);
        let bundle = ensure_local_certs(dir.path()).unwrap();
        let remaining = leaf_days_remaining(dir.path()).unwrap();
        assert!((87..=90).contains(&remaining), "剩余天数应约 88..=90，实际 {remaining}");
        assert!(is_ca_validity_compliant(&bundle.ca_cert_pem, current_unix_secs()));
        assert!(!is_ca_validity_compliant(
            &bundle.ca_cert_pem,
            current_unix_secs() + 4000 * 86_400
        ));

        assert_eq!(
            classify_trust_stderr("SecTrustSettingsSetTrustSettings: User interaction is not allowed. (-25308)", "cert_trust_failed"),
            "keychain_locked"
        );
        assert_eq!(
            classify_trust_stderr("User canceled the operation (-128)", "cert_trust_failed"),
            "auth_cancelled"
        );
        assert_eq!(
            classify_trust_stderr("some other error", "cert_trust_failed"),
            "cert_trust_failed"
        );

        let sample = "SHA-256 hash: 1111\nSHA-1 hash: aabbccddeeff00112233445566778899aabbccdd\nkeychain: login\nSHA-1 hash: 00112233445566778899AABBCCDDEEFF00112233\n";
        assert_eq!(
            parse_security_sha1_hashes(sample),
            vec![
                "AABBCCDDEEFF00112233445566778899AABBCCDD".to_string(),
                "00112233445566778899AABBCCDDEEFF00112233".to_string(),
            ]
        );
    }
}
