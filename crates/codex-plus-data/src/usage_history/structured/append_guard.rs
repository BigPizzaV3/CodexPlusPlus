//! 普通 rollout 的追加核对。只持久化摘要，原文窗口随正在使用的读取器释放。
//! 首尾抽样用于发现原地截短再增长，不能据此保证文件中段没有改写。
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

const EDGE: usize = 256;
pub(super) const SAMPLE_BYTES: u64 = (2 * EDGE) as u64;

#[derive(Clone, Copy)]
struct Sample {
    bytes: [u8; EDGE * 2],
    len: usize,
}

impl Default for Sample {
    fn default() -> Self {
        Self {
            bytes: [0; EDGE * 2],
            len: 0,
        }
    }
}

impl Sample {
    // 复用解析时读到的字节，首次建库和生成新断点不额外读文件。
    fn extend(&mut self, part: &[u8]) {
        let head = part.len().min(EDGE.saturating_sub(self.len));
        self.bytes[self.len..self.len + head].copy_from_slice(&part[..head]);
        self.len += head;
        let rest = &part[head..];
        if rest.is_empty() {
            return;
        }
        let tail = rest.len().min(EDGE);
        let keep = (self.len - EDGE).min(EDGE - tail);
        self.bytes.copy_within(self.len - keep..self.len, EDGE);
        self.len = EDGE + keep + tail;
        self.bytes[EDGE + keep..self.len].copy_from_slice(&rest[rest.len() - tail..]);
    }

    fn read(file: &mut File, offset: u64) -> io::Result<Self> {
        let mut sample = Self {
            len: offset.min(SAMPLE_BYTES) as usize,
            ..Self::default()
        };
        file.seek(SeekFrom::Start(0))?;
        if offset <= SAMPLE_BYTES {
            file.read_exact(&mut sample.bytes[..sample.len])?;
        } else {
            file.read_exact(&mut sample.bytes[..EDGE])?;
            file.seek(SeekFrom::Start(offset - EDGE as u64))?;
            file.read_exact(&mut sample.bytes[EDGE..])?;
        }
        Ok(sample)
    }

    fn digest(&self, identity: (u64, u64), offset: u64) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(identity.0.to_le_bytes());
        hash.update(identity.1.to_le_bytes());
        hash.update(offset.to_le_bytes());
        hash.update(&self.bytes[..self.len]);
        hash.finalize().into()
    }
}

#[derive(Default)]
pub(super) struct AppendGuard {
    restored: Option<[u8; 32]>,
    // 文件在半行或超大行中间暂停时，只提交最后已接收行的窗口。
    committed: Sample,
    observed: Sample,
}

impl AppendGuard {
    pub(super) fn restore(digest: [u8; 32]) -> Self {
        Self {
            restored: Some(digest),
            ..Self::default()
        }
    }

    pub(super) fn needs_seed(&self) -> bool {
        self.restored.is_some()
    }

    pub(super) fn verify(
        &mut self,
        file: &mut File,
        identity: (u64, u64),
        offset: u64,
    ) -> io::Result<bool> {
        let sample = Sample::read(file, offset)?;
        let expected = self
            .restored
            .unwrap_or_else(|| self.observed.digest(identity, offset));
        if sample.digest(identity, offset) != expected {
            return Ok(false);
        }
        if self.restored.take().is_some() {
            self.committed = sample;
            self.observed = sample;
        }
        Ok(true)
    }

    pub(super) fn extend(&mut self, part: &[u8]) {
        self.observed.extend(part);
    }

    pub(super) fn commit_line(&mut self) {
        self.committed = self.observed;
    }

    pub(super) fn digest(&self, identity: (u64, u64), offset: u64) -> [u8; 32] {
        self.restored
            .unwrap_or_else(|| self.committed.digest(identity, offset))
    }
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
        for n in [1usize, 255, 256, 257, 511, 512, 513, 2227, raw.len()] {
            for chunk in [1, 11, 255, 256, 258, 512, 513, 4096] {
                let mut guard = AppendGuard::default();
                for part in raw[..n].chunks(chunk) {
                    guard.extend(part);
                }
                guard.commit_line();
                guard.extend(b"uncommitted");
                let offset = n as u64;
                let saved = guard.digest(id, offset);
                let mut restored = AppendGuard::restore(saved);
                assert!(restored.verify(&mut file, id, offset)?, "n={n} chunk={chunk}");
                assert!(!restored.needs_seed());
                assert_eq!(restored.digest(id, offset), saved);
                assert!(!AppendGuard::restore(saved).verify(&mut file, (7, 43), offset)?);
            }
        }
        Ok(())
    }
}
