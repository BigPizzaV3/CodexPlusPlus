//! Codex 原生会话文件（rollout jsonl）的定位、读取与原子写入，供侧聊保存使用。
//!
//! 原先还有会话分享的导出 / 导入 / 加密链接，分享下线后只留文件读写这一块。

use anyhow::{Context, bail};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(crate) struct SourceHistory {
    pub bytes: Vec<u8>,
    pub chain_sha256: String,
    pub continued: bool,
}

/// 截止值是各段有效前缀拼接后的长度。保存时仍允许最后一个分片在分叉后追加。
pub(crate) fn read_rollout(
    home: &Path,
    session_id: &str,
    length: Option<u64>,
) -> anyhow::Result<SourceHistory> {
    use crate::rollout_history::{
        checked_file_header, locate_leaf, physical_id, reader_from, resolve_history,
        visit_segment_lines,
    };
    use sha2::{Digest, Sha256};

    let leaf = locate_leaf(home, session_id)?;
    let history = resolve_history(home, session_id, &leaf)?;
    history.require_complete()?;
    let owners = crate::rollout_history::RegistrationIndex::load(
        crate::codex_sqlite::writable_session_db_paths_from_home(home),
    )?;
    let mut bytes = Vec::new();
    let mut chain = Sha256::new();
    let mut previous = (None, None, None);
    for segment in &history.segments {
        owners.verify(home, session_id, &segment.path)?;
        let mut file = fs::File::open(&segment.path)?;
        let meta = checked_file_header(&segment.path, session_id, &mut file)?
            .context("主会话的分片缺少元数据")?;
        let base = meta
            .history_base
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()?;
        if meta.invalid_history_base
            || (base, meta.end_ordinal, meta.end_byte) != previous
            || meta.subagent_history_start_ordinal.is_some() != segment.has_inherited_snapshot
        {
            bail!("主会话文件在读取期间发生变化，请稍后重试");
        }
        previous = (
            physical_id(&segment.path),
            segment.end_ordinal,
            segment.end_byte,
        );
        // 指纹不使用目录或压缩后缀，归档与重新压缩不会改变分片身份。
        chain.update(serde_json::to_vec(&(
            physical_id(&segment.path).map(Uuid::into_bytes),
            segment.start_ordinal,
            segment.end_ordinal,
            segment.end_byte,
        ))?);
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        let input = reader_from(&segment.path, file)?;
        if segment.path == leaf && !segment.has_inherited_snapshot {
            // 热路径保留轻量快照解析，避免为长会话的每条工具输出构造完整 JSON。
            let remaining = length
                .unwrap_or(u64::MAX)
                .saturating_sub(bytes.len() as u64);
            input.take(remaining).read_to_end(&mut bytes)?;
        } else {
            visit_segment_lines(segment, session_id, input, |_, raw| {
                bytes.extend_from_slice(raw);
                Ok(())
            })?;
        }
    }
    if let Some(length) = length {
        bytes.truncate(usize::try_from(length)?);
    }
    Ok(SourceHistory {
        bytes,
        chain_sha256: format!("{:x}", chain.finalize()),
        continued: history.segments.len() > 1,
    })
}

/// 原子写入完整历史。索引登记由调用方或原生 thread/resume 完成。
pub(crate) fn write_rollout(
    directory: &Path,
    filename: &str,
    content: &str,
) -> anyhow::Result<PathBuf> {
    fs::create_dir_all(directory).context("创建会话目录失败")?;
    let path = directory.join(filename);
    if path.exists() {
        if fs::read_to_string(&path)? == content {
            return Ok(path);
        }
        bail!("保存目标已存在且内容不同，未覆盖原文件");
    }
    let temporary = directory.join(format!("{}.tmp", Uuid::new_v4()));
    let result = (|| -> anyhow::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        // 原子发布且不覆盖同名文件，避免并发重试时 rename 覆盖已有内容。
        fs::hard_link(&temporary, &path)?;
        Ok(())
    })();
    let _ = fs::remove_file(&temporary);
    result.context("写入会话文件失败")?;
    Ok(path)
}
