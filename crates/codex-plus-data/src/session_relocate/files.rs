//! 预览绑定实际分片。提交前把各片的内容和继承截止点一起暂存，失败时按反序恢复原文件。
use super::{
    PathMapping, SessionRelocationItem, SessionRelocationReport, SessionRelocationRequest,
    ThreadRow, comparable_path, remap_rollout_event, remap_rollout_record, rollout_backup_path,
    split_line_ending,
};
use crate::provider_sync::write_rollout_stream;
use crate::rollout;
use crate::rollout_rewrite::{plan_history_offsets, rewrite_line};
use anyhow::{Context, ensure};
use codex_plus_core::codex_sqlite::opened_file_identity;
use codex_plus_core::rollout_read_cache::prefix_signature;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tempfile::NamedTempFile;
use uuid::Uuid;

pub(super) struct RolloutDirectory {
    index: rollout::HistoryIndex,
    children: HashMap<Uuid, Vec<PathBuf>>,
}

impl RolloutDirectory {
    pub(super) fn load(home: &Path) -> anyhow::Result<Self> {
        let files = rollout::files(home)?;
        let mut children = HashMap::<Uuid, Vec<PathBuf>>::new();
        for path in &files {
            if let Ok(Some(meta)) = rollout::header(path)
                && let Some(base) = meta.history_base
                && let Ok(id) = Uuid::parse_str(&base)
            {
                children.entry(id).or_default().push(path.clone());
            }
        }
        Ok(Self {
            index: rollout::HistoryIndex::new(files),
            children,
        })
    }

    pub(super) fn plan(
        &self,
        home: &Path,
        thread_id: &str,
        copies: &[ThreadRow],
    ) -> anyhow::Result<RolloutPlan> {
        let mut plan = RolloutPlan::default();
        let mut queue = VecDeque::new();
        for row in copies {
            let recorded = Path::new(&row.rollout_path);
            let path = if let Some(path) = rollout::recorded_path(Some(home), &row.rollout_path)? {
                path
            } else if let Some(path) = self.index.archived_copy(home, &row.id, recorded)? {
                if !row.rollout_path.is_empty() {
                    let stored = if recorded.is_relative() {
                        path.strip_prefix(home).unwrap_or(&path)
                    } else {
                        &path
                    };
                    plan.path_updates.insert(
                        row.db_path.clone(),
                        stored.to_str().context("无法记录归档路径")?.to_owned(),
                    );
                }
                path
            } else {
                ensure!(
                    rollout::physical_id(recorded).is_none(),
                    "找不到登记的会话分片：{}",
                    recorded.display()
                );
                plan.missing = true;
                continue;
            };
            queue.push_back(path);
        }
        // 未单独登记的父片、夹在两个登记之间的分片和引用它们的后代都要换算。
        // 归属不同的分叉由 resolve 拒绝，不能只改它依赖的父片。
        let mut seen = HashSet::new();
        while let Some(path) = queue.pop_front() {
            if seen.contains(&fs::canonicalize(&path)?) {
                continue;
            }
            let history = self.index.resolve(thread_id, &path)?;
            history.require_complete()?;
            for segment in history.segments {
                let path = &segment.path;
                if !seen.insert(fs::canonicalize(path)?) {
                    continue;
                }
                if let Some(id) = rollout::physical_id(path)
                    && let Some(children) = self.children.get(&id)
                {
                    queue.extend(children.iter().cloned());
                }
                plan.files.push(Source {
                    stamp: Stamp::read(path)?,
                    segment,
                });
            }
        }
        Ok(plan)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Stamp {
    identity: (u64, u64),
    len: u64,
    modified: SystemTime,
    signature: u64,
}

impl Stamp {
    fn read(path: &Path) -> anyhow::Result<Self> {
        ensure!(fs::symlink_metadata(path)?.is_file(), "会话文件已被替换");
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        Ok(Self {
            identity: opened_file_identity(&file)?,
            len: meta.len(),
            modified: meta.modified()?,
            // 其它维护任务可能在原地改写等长的元数据后还原修改时间。
            signature: prefix_signature(&mut file, meta.len())?,
        })
    }

    fn verify(&self, path: &Path) -> anyhow::Result<()> {
        ensure!(
            *self == Self::read(path)?,
            "会话文件已变化：{}",
            path.display()
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Source {
    pub(super) segment: rollout::Segment,
    stamp: Stamp,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize)]
pub(super) struct RolloutPlan {
    pub(super) files: Vec<Source>,
    pub(super) path_updates: BTreeMap<PathBuf, String>,
    pub(super) missing: bool,
}

impl RolloutPlan {
    pub(super) fn stage(
        &self,
        home: &Path,
        request: &SessionRelocationRequest,
        item: &SessionRelocationItem,
        owners: &rollout::RegistrationIndex,
        backup_dir: &Path,
    ) -> anyhow::Result<Vec<Staged>> {
        let mut mappings = HashMap::new();
        let mut paths = Vec::new();
        for file in &self.files {
            let path = &file.segment.path;
            file.stamp.verify(path)?;
            owners.verify(home, &item.thread_id, path)?;
            rollout::verify_recorded(path, &item.thread_id)?;
            paths.push(path.clone());
            let mapping = match request {
                SessionRelocationRequest::Move { .. } => {
                    let old = rollout::header(path)?
                        .and_then(|meta| meta.cwd)
                        .filter(|cwd| !cwd.is_empty())
                        .unwrap_or_else(|| item.old_cwd.clone());
                    if comparable_path(&old) == comparable_path(&item.new_cwd) {
                        continue;
                    }
                    PathMapping::new(&old, &item.new_cwd)
                }
                SessionRelocationRequest::Remap { .. } => item.mapping.clone(),
            };
            mappings.insert(path.clone(), mapping);
        }
        let rewrite = |path: &Path, line: &str| {
            mappings
                .get(path)
                .and_then(|mapping| remap_rollout_record(line, mapping))
        };
        let offsets = plan_history_offsets(&paths, &item.thread_id, rewrite)?;
        let mut staged = Vec::new();
        for (index, file) in self.files.iter().enumerate() {
            let backup = backup_dir.join(rollout_backup_path(&item.thread_id, index));
            let path = &file.segment.path;
            let offset = offsets.get(path).copied();
            if let Some(change) = file
                .stage(&backup, &item.thread_id, mappings.get(path), offset)
                .with_context(|| format!("无法准备会话文件 {}", path.display()))?
            {
                staged.push(change);
            }
        }
        Ok(staged)
    }

    pub(super) fn publish(
        &self,
        staged: Vec<Staged>,
        tx: rusqlite::Transaction<'_>,
        report: &mut SessionRelocationReport,
    ) -> anyhow::Result<()> {
        for file in &self.files {
            file.stamp.verify(&file.segment.path)?;
        }
        let mut published = Vec::new();
        let result = (|| -> anyhow::Result<()> {
            for change in staged {
                let path = change.source.segment.path;
                change.source.stamp.verify(&path)?;
                let written = Stamp::read(change.next.path())?;
                change.next.persist(&path)?;
                published.push((path, written, change.original));
            }
            tx.commit()?;
            Ok(())
        })();
        if let Err(error) = result {
            let mut failures = Vec::new();
            for (path, written, original) in published.into_iter().rev() {
                let restore = written.verify(&path).and_then(|()| {
                    original.persist(&path)?;
                    Ok(())
                });
                if let Err(reason) = restore {
                    report.rollouts_rewritten += 1;
                    failures.push(format!("{}：{reason:#}", path.display()));
                }
            }
            ensure!(
                failures.is_empty(),
                "{error:#}；以下文件未能回滚：{}",
                failures.join("；")
            );
            return Err(error);
        }
        report.rollouts_rewritten += published.len();
        Ok(())
    }
}

pub(super) struct Staged {
    source: Source,
    original: NamedTempFile,
    next: NamedTempFile,
}

impl Source {
    fn stage(
        &self,
        backup: &Path,
        thread_id: &str,
        mapping: Option<&PathMapping>,
        offset: Option<u64>,
    ) -> anyhow::Result<Option<Staged>> {
        let path = &self.segment.path;
        let dir = path.parent().context("会话文件缺少父目录")?;
        let mut next = NamedTempFile::new_in(dir)?;
        fs::create_dir_all(backup.parent().context("缺少备份目录")?)?;
        let mut originals = BufWriter::new(File::create_new(backup)?);
        // 同一父片可有不同子片。这里保留整份原始日志，只有截止点换算读取有效前缀。
        let mut all = rollout::Segment {
            end_ordinal: None,
            end_byte: None,
            ..self.segment.clone()
        }
        .prefix();
        let changed = write_rollout_stream(path, next.as_file_mut(), |output| {
            let mut reader = rollout::reader(path)?;
            let mut writer = BufWriter::new(output);
            let mut line = String::new();
            let mut number = 0usize;
            let mut first = true;
            let mut changed = false;
            loop {
                line.clear();
                if reader.read_line(&mut line)? == 0 {
                    break;
                }
                number += 1;
                let (record, ending) = split_line_ending(&line);
                if record.trim().is_empty() {
                    writer.write_all(line.as_bytes())?;
                    continue;
                }
                let event: Value = serde_json::from_str(record)?;
                if !first
                    && event["type"] == "session_meta"
                    && !event["payload"]["history_base"].is_null()
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "续接引用只能出现在首条元数据",
                    ));
                }
                first = false;
                if !all
                    .include_event(thread_id, &event, line.len())
                    .map_err(std::io::Error::other)?
                {
                    writer.write_all(line.as_bytes())?;
                    continue;
                }
                let replacement = mapping.and_then(|mapping| remap_rollout_event(event, mapping));
                if let Some(replacement) = rewrite_line(record, replacement, offset) {
                    serde_json::to_writer(
                        &mut originals,
                        &json!({ "line": number, "text": record }),
                    )?;
                    originals.write_all(b"\n")?;
                    writer.write_all(replacement.as_bytes())?;
                    writer.write_all(ending.as_bytes())?;
                    changed = true;
                } else {
                    writer.write_all(line.as_bytes())?;
                }
            }
            writer.flush()?;
            Ok(changed)
        })?;
        originals.flush()?;
        if !changed {
            return Ok(None);
        }
        originals.get_ref().sync_all()?;
        // 逐片保存实际压缩字节；提交失败时无需再解析或重新压缩才可恢复。
        let mut original = NamedTempFile::new_in(dir)?;
        std::io::copy(&mut File::open(path)?, &mut original)?;
        let meta = fs::metadata(path)?;
        for file in [&original, &next] {
            file.as_file().set_permissions(meta.permissions())?;
            file.as_file()
                .set_times(fs::FileTimes::new().set_modified(self.stamp.modified))?;
            file.as_file().sync_all()?;
        }
        self.stamp.verify(path)?;
        Ok(Some(Staged {
            source: self.clone(),
            original,
            next,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deferred_commit_error_restores_every_published_file_and_timestamp() {
        let home = tempfile::tempdir().unwrap();
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE parents(id INTEGER PRIMARY KEY);
             CREATE TABLE children(parent_id INTEGER REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED);"
        ).unwrap();
        let mut plan = RolloutPlan::default();
        let mut staged = Vec::new();
        let mut originals = Vec::new();
        for (index, suffix) in ["jsonl", "jsonl.zst"].iter().enumerate() {
            let path = home.path().join(format!("rollout-a-{index}.{suffix}"));
            let content = format!(
                "{}\r\n",
                json!({"type":"session_meta","payload":{"id":"a","cwd":"/old"}})
            );
            let bytes = if suffix.ends_with(".zst") {
                zstd::encode_all(content.as_bytes(), 1).unwrap()
            } else {
                content.into_bytes()
            };
            fs::write(&path, &bytes).unwrap();
            let history = rollout::HistoryIndex::default()
                .resolve("a", &path)
                .unwrap();
            let source = Source {
                stamp: Stamp::read(&path).unwrap(),
                segment: history.segments.into_iter().next().unwrap(),
            };
            let backup = home.path().join(format!("original-{index}"));
            let change = source
                .stage(&backup, "a", Some(&PathMapping::new("/old", "/new")), None)
                .unwrap()
                .unwrap();
            assert_ne!(fs::read(change.next.path()).unwrap(), bytes);
            originals.push((path, bytes, source.stamp.modified));
            staged.push(change);
            plan.files.push(source);
        }
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO children VALUES(1)", []).unwrap();
        let mut report = SessionRelocationReport::default();
        let error = plan.publish(staged, tx, &mut report).unwrap_err();
        assert!(error.to_string().contains("FOREIGN KEY"), "{error:#}");
        assert_eq!(report.rollouts_rewritten, 0);
        let count: i64 = db
            .query_row("SELECT count(*) FROM children", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        for (path, bytes, timestamp) in originals {
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), timestamp);
        }
    }
}
