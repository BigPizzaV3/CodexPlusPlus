//! rollout 文件名标识物理分片。会话归属取自 session_meta，并与各库登记的路径交叉核验。
use anyhow::{Context, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) fn home_for_db(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if parent
        .file_name()
        .is_some_and(|name| name == "sqlite" || name == "db")
    {
        parent.parent().unwrap_or(parent).to_owned()
    } else {
        parent.to_owned()
    }
}

pub(crate) fn is_rollout(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
}

pub(crate) fn compressed(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "zst")
}

pub(crate) fn alternate_compression_path(path: &Path) -> Option<PathBuf> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("jsonl") => Some(path.with_extension("jsonl.zst")),
        Some("zst") if is_rollout(path) => Some(path.with_extension("")),
        _ => None,
    }
}

pub(crate) fn physical_id(path: &Path) -> Option<uuid::Uuid> {
    let name = path.file_name()?.to_str()?;
    let stem = name
        .strip_suffix(".zst")
        .unwrap_or(name)
        .strip_suffix(".jsonl")?;
    uuid::Uuid::parse_str(stem.get(stem.len().checked_sub(36)?..)?).ok()
}

pub(crate) fn reader(path: &Path) -> io::Result<BufReader<Box<dyn Read>>> {
    let file = File::open(path)?;
    let source: Box<dyn Read> = if compressed(path) {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        Box::new(file)
    };
    Ok(BufReader::new(source))
}

pub(crate) struct Header {
    pub id: String,
    pub cwd: Option<String>,
    pub history_base: Option<String>,
    pub end_ordinal: Option<u64>,
    pub end_byte: Option<u64>,
}

pub(crate) fn header(path: &Path) -> io::Result<Option<Header>> {
    header_from(reader(path)?)
}

pub(crate) fn session_meta_id(record: &Value) -> Option<&str> {
    if record["type"] != "session_meta" {
        return None;
    }
    let id = record["payload"]["id"]
        .as_str()
        .or_else(|| record["payload"]["session_id"].as_str())
        .or_else(|| record["id"].as_str())?
        .trim();
    let id = id.strip_prefix("local:").unwrap_or(id);
    (!id.is_empty()).then_some(id)
}

pub(crate) fn header_from(input: impl BufRead) -> io::Result<Option<Header>> {
    let mut source = input.take(1024 * 1024);
    let mut line = Vec::new();
    while source.read_until(b'\n', &mut line)? != 0 {
        if !line.iter().all(u8::is_ascii_whitespace) {
            break;
        }
        line.clear();
    }
    let Ok(meta) = serde_json::from_slice::<Value>(&line) else {
        return Ok(None);
    };
    let Some(id) = session_meta_id(&meta) else {
        return Ok(None);
    };
    let payload = &meta["payload"];
    let base = &payload["history_base"];
    Ok(Some(Header {
        id: id.to_owned(),
        cwd: payload["cwd"].as_str().map(str::to_owned),
        history_base: base["thread_id"].as_str().map(str::to_owned),
        end_ordinal: base["end_ordinal_exclusive"].as_u64(),
        end_byte: base["end_byte_offset"].as_u64(),
    }))
}

pub(crate) fn verify_recorded(path: &Path, id: &str) -> anyhow::Result<()> {
    ensure!(is_rollout(path), "invalid rollout file type");
    match header(path)? {
        Some(meta) => ensure!(meta.id == id, "rollout belongs to another session"),
        // 旧存储使用非 UUID 主键和没有 session_meta 的独占文件。
        None => ensure!(
            uuid::Uuid::parse_str(id).is_err() && physical_id(path).is_none(),
            "unverified rollout session identity"
        ),
    }
    Ok(())
}

/// 原生库可以保存相对路径、WSL 路径，归档也可能将文件原地压缩。
pub(crate) fn recorded_path(home: Option<&Path>, raw: &str) -> anyhow::Result<Option<PathBuf>> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    for value in std::iter::once(raw.to_owned()).chain(crate::storage::wsl_path_alternative(raw)) {
        let path = match home {
            Some(home) => home.join(value),
            None => PathBuf::from(value),
        };
        let alternate = alternate_compression_path(&path);
        for candidate in std::iter::once(path).chain(alternate) {
            match fs::symlink_metadata(&candidate) {
                Ok(meta) => {
                    ensure!(
                        meta.is_file(),
                        "rollout is not a regular file: {}",
                        candidate.display()
                    );
                    return Ok(Some(candidate));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(None)
}

pub(crate) fn collect_files(dir: &Path, files: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_files(&entry.path(), files)?;
        } else if kind.is_file() && is_rollout(&entry.path()) {
            files.push(entry.path());
        }
    }
    Ok(())
}

pub(crate) fn files(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for dir in ["sessions", "archived_sessions"] {
        let root = home.join(dir);
        if !root.is_symlink() {
            collect_files(&root, &mut files)?;
        }
    }
    files.sort();
    Ok(files)
}

/// 只接受元数据与逻辑会话相符的文件。优先保留原分片身份，多个候选不能按修改时间猜测。
pub(crate) fn discover(
    home: &Path,
    id: &str,
    recorded: Option<&Path>,
) -> anyhow::Result<Option<PathBuf>> {
    let mut found = Vec::new();
    let physical = recorded.and_then(physical_id);
    let name = recorded.and_then(Path::file_name);
    let alternate = recorded.and_then(alternate_compression_path);
    for path in files(home)? {
        let file_name = path.file_name().context("missing rollout filename")?;
        let same_fragment = Some(file_name) == name
            || Some(file_name) == alternate.as_deref().and_then(Path::file_name)
            || physical.is_some() && physical_id(&path) == physical;
        let named = file_name.to_string_lossy().contains(id);
        let meta = match header(&path) {
            Ok(Some(meta)) if meta.id == id => meta,
            Ok(_) if same_fragment => anyhow::bail!("unverified archived rollout identity"),
            Err(error) if named || same_fragment => return Err(error.into()),
            _ => continue,
        };
        found.push((same_fragment, path, meta.history_base));
    }
    if found.iter().any(|(same, _, _)| *same) {
        found.retain(|(same, _, _)| *same);
    } else if found.len() > 1 {
        let parents = found
            .iter()
            .filter_map(|(_, _, base)| base.clone())
            .collect::<std::collections::HashSet<_>>();
        found.retain(|(_, path, _)| {
            physical_id(path).is_none_or(|id| !parents.contains(&id.to_string()))
        });
        ensure!(!found.is_empty(), "cyclic rollout history");
    }
    ensure!(found.len() <= 1, "ambiguous rollout ownership");
    Ok(found.pop().map(|(_, path, _)| path))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RolloutOwner {
    Known(String),
    Absent,
    Ambiguous,
}

pub(crate) fn recorded_owners(home: &Path) -> anyhow::Result<HashMap<PathBuf, RolloutOwner>> {
    recorded_owners_in(
        home,
        codex_plus_core::codex_sqlite::writable_session_db_paths_from_home(home),
    )
}

pub(crate) fn recorded_owners_in(
    home: &Path,
    paths: impl IntoIterator<Item = PathBuf>,
) -> anyhow::Result<HashMap<PathBuf, RolloutOwner>> {
    let mut owners = HashMap::new();
    for path in paths {
        if !path.try_exists()? {
            continue;
        }
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(Duration::from_millis(500))?;
        if !crate::storage::has_columns(&db, "threads", &["id", "rollout_path"])? {
            continue;
        }
        let mut stmt =
            db.prepare("SELECT id, rollout_path FROM threads WHERE rollout_path IS NOT NULL")?;
        for row in stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (id, raw) = row?;
            let Some(path) = recorded_path(Some(home), &raw)? else {
                continue;
            };
            let owner = RolloutOwner::Known(id);
            owners
                .entry(fs::canonicalize(path)?)
                .and_modify(|old| {
                    if *old != owner {
                        *old = RolloutOwner::Ambiguous;
                    }
                })
                .or_insert(owner);
        }
    }
    Ok(owners)
}
