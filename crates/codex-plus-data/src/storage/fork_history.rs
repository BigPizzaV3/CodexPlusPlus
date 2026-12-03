use super::{BackupFileSource, Connection, OpenFlags, has_columns, wsl_path_alternative};
use crate::backup::{private_directory, sync_directory};
use anyhow::{Context, ensure};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const DIRECTORY: &str = ".codex-plus-fork-history";
pub(super) const SOURCE: &str = r#"{"custom":"codex-plus-fork-history"}"#;

#[derive(Default)]
pub(super) struct Deletion {
    // 文件系统找到的旧回退段也属于线程，即使 SQLite 只指向当前段。
    unindexed_rollouts: Vec<PathBuf>,
    prefixes: HashMap<PathBuf, u64>,
}

impl Deletion {
    /// 在第一个库写入前收集所有库、活动和归档目录里的引用。
    pub(super) fn plan(
        db_paths: &[PathBuf],
        home: Option<&Path>,
        thread_id: &str,
    ) -> anyhow::Result<Self> {
        let Ok(thread_uuid) = Uuid::parse_str(thread_id) else {
            return Ok(Self::default());
        };
        let mut paths = HashSet::new();
        let mut selected = HashSet::new();
        let mut found_target = false;
        for db_path in db_paths {
            if !db_path.try_exists()? {
                continue;
            }
            let db = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            if !has_columns(&db, "threads", &["id", "rollout_path"])? {
                continue;
            }
            let mut stmt =
                db.prepare("SELECT id, rollout_path FROM threads WHERE id IS NOT NULL")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            for row in rows {
                let (id, raw_path) = row?;
                let is_target = id == thread_id;
                found_target |= is_target;
                if let Some(raw_path) = raw_path.filter(|path| !path.trim().is_empty()) {
                    for view in
                        std::iter::once(raw_path.clone()).chain(wsl_path_alternative(&raw_path))
                    {
                        let path = PathBuf::from(view);
                        if path.is_file() {
                            let path = fs::canonicalize(path)?;
                            if is_target {
                                selected.insert(path.clone());
                            }
                            paths.insert(path);
                            break;
                        }
                    }
                }
            }
        }
        if !found_target {
            return Ok(Self::default());
        }

        let mut unindexed = HashSet::new();
        if let Some(home) = home {
            for root in ["sessions", "archived_sessions"] {
                collect_rollouts(&home.join(root), &mut unindexed)?;
            }
        }
        unindexed.retain(|path| !paths.contains(path));
        paths.extend(unindexed.iter().cloned());
        let mut plan = Self::default();
        let mut owned = HashMap::new();
        let mut references = Vec::new();
        let mut paths: Vec<_> = paths.into_iter().collect();
        paths.sort_by_key(|path| {
            // 原生先找活动段，同名的明文优先于压缩副本。
            let archived = path.ancestors().any(|part| {
                part.file_name()
                    .is_some_and(|name| name == "archived_sessions")
            });
            (
                archived,
                path.extension().is_some_and(|ext| ext == "zst"),
                path.clone(),
            )
        });
        for path in paths {
            let (owner, rollout_id) = rollout_ids(&path).unwrap_or((thread_uuid, thread_uuid));
            let (_, meta) = read_meta(&mut rollout_reader(&path)?)?;
            let meta_owner = meta["payload"]["id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok());
            let base = &meta["payload"]["history_base"];
            let reference = base["thread_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .map(|id| (id, base["end_byte_offset"].as_u64()));
            let unindexed_target = unindexed.contains(&path)
                && owner == thread_uuid
                && meta_owner == Some(thread_uuid);
            if selected.contains(&path) || unindexed_target {
                owned.entry(rollout_id).or_insert((path.clone(), reference));
                if unindexed_target {
                    plan.unindexed_rollouts.push(path);
                }
            } else if let Some(reference) = reference {
                references.push(reference);
            }
        }
        while let Some((rollout_id, end)) = references.pop() {
            if let Some((path, ancestor)) = owned.get(&rollout_id) {
                let end = end.filter(|end| *end > 0).with_context(|| {
                    format!("invalid fork history cutoff for {}", path.display())
                })?;
                let prefix = plan.prefixes.entry(path.clone()).or_insert(0);
                if *prefix == 0 {
                    references.extend(ancestor);
                }
                *prefix = (*prefix).max(end);
            }
        }
        ensure!(
            home.is_some() || plan.prefixes.is_empty(),
            "preserving fork history requires a Codex home"
        );
        Ok(plan)
    }

    pub(super) fn add_rollouts(&self, sources: &mut Vec<BackupFileSource>) -> anyhow::Result<()> {
        for path in &self.unindexed_rollouts {
            if path.try_exists()? {
                sources.push(BackupFileSource {
                    path: path.clone(),
                    original_path: path.to_string_lossy().into_owned(),
                });
            }
        }
        Ok(())
    }

    pub(super) fn preserve(&self, home: Option<&Path>, backup_file: &Value) -> anyhow::Result<()> {
        if self.prefixes.is_empty() {
            return Ok(());
        }
        let source = Path::new(backup_file["path"].as_str().unwrap());
        let canonical = fs::canonicalize(source)?;
        let Some(&end) = self.prefixes.get(&canonical) else {
            return Ok(());
        };
        let (_, rollout_id) =
            rollout_ids(source).context("referenced rollout has no canonical filename")?;
        let folder = home.unwrap().join("archived_sessions").join(DIRECTORY);
        private_directory(&folder, false)?;
        // Windows 原子替换使用 MoveFileExW，多开目录需要规范化后的长路径。
        let folder = fs::canonicalize(folder)?;
        let path = retained_path(&folder, rollout_id)?.unwrap_or_else(|| {
            let owner = Uuid::new_v4();
            let rollout_id = rollout_id.simple();
            folder.join(format!(
                "rollout-2000-01-01T00-00-00-{owner}_{rollout_id}.jsonl.zst"
            ))
        });
        let owner = rollout_ids(&path).unwrap().0.to_string();
        let mut reader = rollout_reader(source)?;
        let (head_len, meta) = read_meta(&mut reader)?;
        let mut payload = json!({
            "id": owner, "session_id": owner, "timestamp": meta["payload"]["timestamp"],
            "cwd": "", "originator": "", "cli_version": "",
            "source": serde_json::from_str::<Value>(SOURCE)?, "history_mode": "paginated"
        });
        if let Some(base) = meta["payload"].get("history_base") {
            payload["history_base"] = base.clone();
        }
        let mut header = serde_json::to_vec(&json!({
            "type": "session_meta",
            "timestamp": meta["timestamp"],
            "ordinal": meta["ordinal"],
            "payload": payload
        }))?;
        ensure!(
            header.len() < head_len && head_len as u64 <= end,
            "invalid retained history header or cutoff for {}",
            source.display()
        );
        header.resize(head_len - 1, b' ');
        header.push(b'\n');

        // 保持原解压长度，让既有投影游标仍然有效。尾部不写换行，否则原生会推进游标，
        // 撤销后跳过恢复的消息。
        codex_plus_core::settings::atomic_write_with(&path, |file| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            let mut encoder = zstd::stream::write::Encoder::new(file, 1)?;
            encoder.write_all(&header)?;
            let count = end - head_len as u64;
            if io::copy(&mut reader.by_ref().take(count), &mut encoder)? != count {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "fork history cutoff exceeds rollout length",
                ));
            }
            let mut discarded = [0; 64 * 1024];
            let padding = [b' '; 64 * 1024];
            loop {
                let size = reader.read(&mut discarded)?;
                if size == 0 {
                    break;
                }
                encoder.write_all(&padding[..size])?;
            }
            encoder.finish()?;
            Ok(())
        })?;
        sync_directory(&folder)?;
        Ok(())
    }
}

/// 旧回退段没有单独的 threads 行。撤销仍只允许写回对应会话的托管 rollout。
pub(super) fn is_owned_rollout(home: &Path, path: &Path, thread_id: &str) -> bool {
    rollout_ids(path).is_some_and(|(owner, _)| owner.to_string() == thread_id)
        && path
            .parent()
            .and_then(|parent| fs::canonicalize(parent).ok())
            .is_some_and(|parent| {
                ["sessions", "archived_sessions"].iter().any(|root| {
                    fs::canonicalize(home.join(root)).is_ok_and(|root| parent.starts_with(root))
                })
            })
}

pub(super) fn remove_retained(home: &Path, original: &Path) -> anyhow::Result<()> {
    if let Some((_, rollout_id)) = rollout_ids(original) {
        let folder = home.join("archived_sessions").join(DIRECTORY);
        if let Some(path) = retained_path(&folder, rollout_id)? {
            fs::remove_file(path)?;
            sync_directory(&folder)?;
        }
    }
    Ok(())
}

fn retained_path(folder: &Path, rollout_id: Uuid) -> io::Result<Option<PathBuf>> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && rollout_ids(&entry.path()).is_some_and(|(_, id)| id == rollout_id)
        {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

fn collect_rollouts(dir: &Path, files: &mut HashSet<PathBuf>) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            collect_rollouts(&path, files)?;
        } else if kind.is_file() && rollout_ids(&path).is_some() {
            files.insert(fs::canonicalize(path)?);
        }
    }
    Ok(())
}

fn rollout_ids(path: &Path) -> Option<(Uuid, Uuid)> {
    let name = path.file_name()?.to_str()?;
    let name = name.strip_suffix(".zst").unwrap_or(name);
    let stem = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let ids = stem.get(19..)?.strip_prefix('-')?;
    let (owner, rollout) = ids.split_once('_').unwrap_or((ids, ids));
    Some((Uuid::parse_str(owner).ok()?, Uuid::parse_str(rollout).ok()?))
}

fn rollout_reader(path: &Path) -> io::Result<BufReader<Box<dyn Read>>> {
    let file = File::open(path)?;
    let reader: Box<dyn Read> = if path.extension().is_some_and(|ext| ext == "zst") {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        Box::new(file)
    };
    Ok(BufReader::new(reader))
}

fn read_meta(reader: &mut impl BufRead) -> io::Result<(usize, Value)> {
    let mut line = Vec::new();
    reader.take(1024 * 1024).read_until(b'\n', &mut line)?;
    let meta = match serde_json::from_slice::<Value>(&line) {
        Ok(value) if value["type"] == "session_meta" => value,
        // 旧版或残缺的文件可能没有首行 session_meta。
        _ => Value::Null,
    };
    Ok((line.len(), meta))
}
