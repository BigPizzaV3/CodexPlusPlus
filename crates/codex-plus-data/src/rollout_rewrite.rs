//! 续接截止点按父分片解压后的实际字节计数，改写元数据时必须沿依赖链换算。
use crate::rollout;
use anyhow::{Context, ensure};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// 业务改写与截止点变更在同一行上合并。预检和最终写入必须使用同一种序列化。
pub(crate) fn rewrite_line(
    record: &str,
    replacement: Option<String>,
    new_offset: Option<u64>,
) -> Option<String> {
    if let Some(offset) = new_offset {
        let text = replacement.as_deref().unwrap_or(record);
        if (text.contains("history_base") || text.contains("\\u"))
            && let Ok(mut row) = serde_json::from_str::<Value>(text)
            && row["type"] == "session_meta"
            && row["payload"]["history_base"]["end_byte_offset"].is_u64()
        {
            row["payload"]["history_base"]["end_byte_offset"] = offset.into();
            return Some(row.to_string());
        }
    }
    replacement
}

/// 调用方传入同一逻辑会话的全部文件。只读到各子片实际继承的前缀，不计被舍弃的尾部。
pub(crate) fn plan_history_offsets(
    paths: &[PathBuf],
    thread_id: &str,
    rewrite: impl Fn(&Path, &str) -> Option<String>,
) -> anyhow::Result<HashMap<PathBuf, u64>> {
    let mut parents = HashSet::new();
    for path in paths {
        if let Some(meta) = rollout::header(path)? {
            ensure!(meta.id == thread_id, "历史分片会话身份不符");
            if let Some(parent) = meta.history_base {
                parents.insert(uuid::Uuid::parse_str(&parent).context("无效的历史分片标识")?);
                if let (Some(ordinal), Some(end)) = (meta.ordinal, meta.end_ordinal) {
                    ensure!(ordinal == end, "续接分片的起始序号与历史截止位置不符");
                }
            } else {
                ensure!(meta.end_byte.is_none(), "续接分片缺少父片标识");
            }
        }
    }
    if parents.is_empty() {
        return Ok(HashMap::new());
    }

    let index = rollout::HistoryIndex::new(paths.iter().cloned());
    let mut offsets = HashMap::new();
    let mut visited = HashSet::new();
    for path in paths {
        if rollout::physical_id(path).is_some_and(|id| parents.contains(&id)) {
            continue;
        }
        let history = index.resolve(thread_id, path)?;
        history.require_complete()?;
        for pair in history.segments.windows(2) {
            let (parent, child) = (&pair[0], &pair[1]);
            visited.insert(parent.path.clone());
            let Some(old) = parent.end_byte else { continue };
            // 父片自己也可能续接上一级；它的截止点变长（如 999 → 1000）也计入子片。
            let inherited = offsets.get(&parent.path).copied();
            let mut next = old;
            let input = rollout::reader(&parent.path)?;
            rollout::visit_segment_lines(parent, thread_id, input, |row, raw| {
                ensure!(
                    row["payload"]["subagent_history_start_ordinal"].is_null(),
                    "无法核实含分叉快照的历史分片截止点"
                );
                let raw = std::str::from_utf8(raw)?;
                let line = raw
                    .strip_suffix("\r\n")
                    .or_else(|| raw.strip_suffix('\n'))
                    .unwrap_or(raw);
                if let Some(updated) = rewrite_line(line, rewrite(&parent.path, line), inherited) {
                    next = next
                        .checked_sub(line.len() as u64)
                        .and_then(|n| n.checked_add(updated.len() as u64))
                        .context("历史分片长度溢出")?;
                }
                Ok(())
            })?;
            if old != next {
                offsets.insert(child.path.clone(), next);
            }
        }
        visited.insert(path.clone());
    }
    ensure!(
        paths.iter().all(|path| visited.contains(path)),
        "历史分片存在循环引用"
    );
    Ok(offsets)
}
