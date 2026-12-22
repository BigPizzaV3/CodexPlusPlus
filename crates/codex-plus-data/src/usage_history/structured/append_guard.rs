//! 普通 rollout 的追加核对。只持久化摘要，原文窗口随正在使用的读取器释放。
//! v2 采用三点抽样（首部 256 B + 中段 256 B + 尾部 256 B，总计至多 768 B），
//! 可发现原地截短再增长及不触碰首尾的中段改写；兼容核验旧版 v1（首尾 512 B）摘要并在下次追加提交时升级到 v2。
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

const REGION: usize = 256;
const V1_SAMPLE_BYTES: u64 = (2 * REGION) as u64;
pub(super) const SAMPLE_BYTES: u64 = (3 * REGION) as u64;
pub(super) const V1_VERSION: u8 = 1;
pub(super) const V2_VERSION: u8 = 2;

#[derive(Clone, Copy)]
struct Sample {
    bytes: [u8; REGION * 3],
    len: usize,
    // false 表示 bytes[..len] 连续保存 [0..len)；
    // true 表示 bytes[0..256] 为首部、bytes[512..768] 为尾部，bytes[256..512] 仅在 v2_ready 时保存中段。
    split: bool,
    v2_ready: bool,
}

impl Default for Sample {
    fn default() -> Self {
        Self {
            bytes: [0; REGION * 3],
            len: 0,
            split: false,
            v2_ready: true,
        }
    }
}

impl Sample {
    // 复用解析时读到的字节：<= 768 B 直接保留全量前缀；> 768 B 保留首尾并在提交前从磁盘补齐中段并交叉核对。
    fn extend(&mut self, part: &[u8]) {
        if part.is_empty() {
            return;
        }
        if !self.split {
            if self.len + part.len() <= REGION * 3 {
                self.bytes[self.len..self.len + part.len()].copy_from_slice(part);
                self.len += part.len();
                return;
            }
            let head_fill = REGION.saturating_sub(self.len).min(part.len());
            if head_fill > 0 {
                self.bytes[self.len..self.len + head_fill].copy_from_slice(&part[..head_fill]);
            }
            if part.len() >= REGION {
                self.bytes[REGION * 2..REGION * 3]
                    .copy_from_slice(&part[part.len() - REGION..]);
            } else {
                let keep = REGION - part.len();
                self.bytes
                    .copy_within(self.len - keep..self.len, REGION * 2);
                self.bytes[REGION * 2 + keep..REGION * 3].copy_from_slice(part);
            }
            self.len = REGION * 3;
            self.split = true;
            self.v2_ready = false;
            return;
        }
        if part.len() >= REGION {
            self.bytes[REGION * 2..REGION * 3].copy_from_slice(&part[part.len() - REGION..]);
        } else {
            let keep = REGION - part.len();
            self.bytes
                .copy_within(REGION * 3 - keep..REGION * 3, REGION * 2);
            self.bytes[REGION * 2 + keep..REGION * 3].copy_from_slice(part);
        }
        self.v2_ready = false;
    }

    fn read_v1(file: &mut File, offset: u64) -> io::Result<Self> {
        file.seek(SeekFrom::Start(0))?;
        if offset <= V1_SAMPLE_BYTES {
            let len = offset as usize;
            let mut sample = Self {
                len,
                split: false,
                v2_ready: true,
                ..Self::default()
            };
            file.read_exact(&mut sample.bytes[..len])?;
            Ok(sample)
        } else {
            let mut sample = Self {
                len: REGION * 3,
                split: true,
                v2_ready: false,
                ..Self::default()
            };
            file.read_exact(&mut sample.bytes[..REGION])?;
            file.seek(SeekFrom::Start(offset - REGION as u64))?;
            file.read_exact(&mut sample.bytes[REGION * 2..REGION * 3])?;
            Ok(sample)
        }
    }

    fn read_v2(file: &mut File, offset: u64) -> io::Result<Self> {
        file.seek(SeekFrom::Start(0))?;
        if offset <= SAMPLE_BYTES {
            let len = offset as usize;
            let mut sample = Self {
                len,
                split: false,
                v2_ready: true,
                ..Self::default()
            };
            file.read_exact(&mut sample.bytes[..len])?;
            Ok(sample)
        } else {
            let mut sample = Self {
                len: REGION * 3,
                split: true,
                v2_ready: true,
                ..Self::default()
            };
            let mid_start = offset / 2 - (REGION / 2) as u64;
            file.read_exact(&mut sample.bytes[..REGION])?;
            file.seek(SeekFrom::Start(mid_start))?;
            file.read_exact(&mut sample.bytes[REGION..REGION * 2])?;
            file.seek(SeekFrom::Start(offset - REGION as u64))?;
            file.read_exact(&mut sample.bytes[REGION * 2..REGION * 3])?;
            Ok(sample)
        }
    }

    fn matches_edges(&self, disk: &Self, offset: u64) -> bool {
        if !self.split {
            return !disk.split
                && self.len == disk.len
                && self.bytes[..self.len] == disk.bytes[..disk.len];
        }
        if self.bytes[..REGION] != disk.bytes[..REGION] {
            return false;
        }
        if !disk.split {
            let end = offset as usize;
            end >= REGION && self.bytes[REGION * 2..REGION * 3] == disk.bytes[end - REGION..end]
        } else {
            self.bytes[REGION * 2..REGION * 3] == disk.bytes[REGION * 2..REGION * 3]
        }
    }

    fn digest_v1(&self, identity: (u64, u64), offset: u64) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(identity.0.to_le_bytes());
        hash.update(identity.1.to_le_bytes());
        hash.update(offset.to_le_bytes());
        if self.split {
            hash.update(&self.bytes[..REGION]);
            hash.update(&self.bytes[REGION * 2..REGION * 3]);
        } else {
            hash.update(&self.bytes[..self.len]);
        }
        hash.finalize().into()
    }

    fn digest_v2(&self, identity: (u64, u64), offset: u64) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update([V2_VERSION]);
        hash.update(identity.0.to_le_bytes());
        hash.update(identity.1.to_le_bytes());
        hash.update(offset.to_le_bytes());
        hash.update(&self.bytes[..self.len]);
        hash.finalize().into()
    }
}

#[derive(Default)]
pub(super) struct AppendGuard {
    restored: Option<([u8; 32], u8)>,
    // 文件在半行或超大行中间暂停时，只提交最后已接收行的窗口。
    committed: Sample,
    observed: Sample,
}

impl AppendGuard {
    pub(super) fn restore(digest: [u8; 32], version: u8) -> Self {
        Self {
            restored: Some((digest, version)),
            ..Self::default()
        }
    }

    pub(super) fn needs_seed(&self) -> bool {
        self.restored.is_some()
    }

    pub(super) fn probe_bytes(&self, offset: u64) -> u64 {
        match self.restored {
            Some((_, V1_VERSION)) => offset.min(V1_SAMPLE_BYTES),
            _ => offset.min(SAMPLE_BYTES),
        }
    }

    pub(super) fn verify(
        &mut self,
        file: &mut File,
        identity: (u64, u64),
        offset: u64,
    ) -> io::Result<bool> {
        match self.restored {
            Some((expected, V1_VERSION)) => {
                let sample = Sample::read_v1(file, offset)?;
                if sample.digest_v1(identity, offset) != expected {
                    return Ok(false);
                }
                self.restored = None;
                self.committed = sample;
                self.observed = sample;
                Ok(true)
            }
            Some((expected, V2_VERSION)) => {
                let sample = Sample::read_v2(file, offset)?;
                if sample.digest_v2(identity, offset) != expected {
                    return Ok(false);
                }
                self.restored = None;
                self.committed = sample;
                self.observed = sample;
                Ok(true)
            }
            Some(_) => Ok(false),
            None => {
                let sample = Sample::read_v2(file, offset)?;
                let matched = if self.observed.v2_ready {
                    sample.digest_v2(identity, offset) == self.observed.digest_v2(identity, offset)
                } else {
                    self.observed.matches_edges(&sample, offset)
                };
                if !matched {
                    return Ok(false);
                }
                self.observed = sample;
                Ok(true)
            }
        }
    }

    pub(super) fn extend(&mut self, part: &[u8]) {
        self.observed.extend(part);
    }

    pub(super) fn commit_line(&mut self) {
        self.committed = self.observed;
    }

    pub(super) fn needs_capture(&self, offset: u64) -> bool {
        offset != 0 && self.restored.is_none() && !self.committed.v2_ready
    }

    pub(super) fn needs_observed_capture(&self, offset: u64) -> bool {
        offset != 0 && self.restored.is_none() && !self.observed.v2_ready
    }

    pub(super) fn capture_committed(
        &mut self,
        file: &mut File,
        offset: u64,
        sync_observed: bool,
    ) -> io::Result<()> {
        let disk = Sample::read_v2(file, offset)?;
        if !self.committed.matches_edges(&disk, offset) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "rollout changed while capturing append guard",
            ));
        }
        self.committed = disk;
        if sync_observed {
            self.observed = disk;
        }
        Ok(())
    }

    pub(super) fn capture_observed(&mut self, file: &mut File, offset: u64) -> io::Result<()> {
        let disk = Sample::read_v2(file, offset)?;
        if !self.observed.matches_edges(&disk, offset) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "rollout changed while capturing append guard",
            ));
        }
        self.observed = disk;
        Ok(())
    }

    pub(super) fn digest(&self, identity: (u64, u64), offset: u64) -> Option<([u8; 32], u8)> {
        if let Some(restored) = self.restored {
            return Some(restored);
        }
        if !self.committed.v2_ready {
            return None;
        }
        Some((self.committed.digest_v2(identity, offset), V2_VERSION))
    }
}

#[cfg(test)]
pub(super) fn v1_digest(
    file: &mut File,
    identity: (u64, u64),
    offset: u64,
) -> io::Result<[u8; 32]> {
    Ok(Sample::read_v1(file, offset)?.digest_v1(identity, offset))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn streamed_samples_match_disk_and_ignore_pending_bytes() -> io::Result<()> {
        let id = (7, 42);
        let raw: Vec<_> = (0..4096).map(|i| (i % 251) as u8).collect();
        let mut file = tempfile::tempfile()?;
        file.write_all(&raw)?;
        for n in [1usize, 255, 256, 257, 511, 512, 513, 767, 768, 769, 2227, raw.len()] {
            for chunk in [1, 11, 255, 256, 258, 512, 513, 768, 769, 4096] {
                let mut guard = AppendGuard::default();
                for part in raw[..n].chunks(chunk) {
                    guard.extend(part);
                }
                guard.commit_line();
                guard.extend(b"uncommitted");
                let offset = n as u64;
                if guard.needs_capture(offset) {
                    guard.capture_committed(&mut file, offset, false)?;
                }
                let (saved, version) = guard.digest(id, offset).expect("v2 digest ready");
                assert_eq!(version, V2_VERSION);
                let mut restored = AppendGuard::restore(saved, version);
                assert!(restored.verify(&mut file, id, offset)?, "n={n} chunk={chunk}");
                assert!(!restored.needs_seed());
                assert_eq!(restored.digest(id, offset), Some((saved, V2_VERSION)));
                assert!(
                    !AppendGuard::restore(saved, version).verify(&mut file, (7, 43), offset)?
                );
            }
        }
        Ok(())
    }

    #[test]
    fn mid_file_rewrite_is_detected_without_touching_head_or_tail() -> io::Result<()> {
        let id = (9, 88);
        let raw: Vec<_> = (0..4096).map(|i| ((i * 31 + 7) % 251) as u8).collect();
        let mut file = tempfile::tempfile()?;
        file.write_all(&raw)?;
        let offset = raw.len() as u64;

        let mut guard = AppendGuard::default();
        guard.extend(&raw);
        guard.commit_line();
        assert!(guard.needs_capture(offset));
        guard.capture_committed(&mut file, offset, true)?;
        let (v2_saved, version) = guard.digest(id, offset).expect("v2 digest");
        assert_eq!(version, V2_VERSION);
        let v1_saved = v1_digest(&mut file, id, offset)?;

        // 仅改写中段抽样区间内的单个字节，首部 [0..256) 与尾部 [3840..4096) 保持完全不变。
        let mid = offset / 2;
        let flipped = raw[mid as usize] ^ 0xFF;
        file.seek(SeekFrom::Start(mid))?;
        file.write_all(&[flipped])?;

        assert!(
            !AppendGuard::restore(v2_saved, V2_VERSION).verify(&mut file, id, offset)?,
            "v2 三点护栏必须检测到中段原地改写"
        );
        // 对照：旧版 v1 仅抽样首尾，无法发现该中段改写。
        assert!(AppendGuard::restore(v1_saved, V1_VERSION).verify(&mut file, id, offset)?);

        // 还原该字节后 v2 护栏恢复通过，且 v1 升级路径也能产出 v2 摘要。
        file.seek(SeekFrom::Start(mid))?;
        file.write_all(&[raw[mid as usize]])?;
        assert!(AppendGuard::restore(v2_saved, V2_VERSION).verify(&mut file, id, offset)?);
        let mut upgraded = AppendGuard::restore(v1_saved, V1_VERSION);
        assert_eq!(upgraded.probe_bytes(offset), V1_SAMPLE_BYTES);
        assert!(upgraded.verify(&mut file, id, offset)?);
        assert!(upgraded.needs_capture(offset));
        upgraded.capture_committed(&mut file, offset, true)?;
        assert_eq!(upgraded.digest(id, offset), Some((v2_saved, V2_VERSION)));
        Ok(())
    }
}
