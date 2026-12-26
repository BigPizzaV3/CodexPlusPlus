//! 以 session_meta 核对逻辑会话，沿 history_base 的物理 UUID 读取每个分片的有效前缀。
use anyhow::{Context, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

mod owners;
pub use owners::{RegistrationIndex, RolloutOwner, recorded_owners_in};

pub fn is_rollout(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
}

pub fn compressed(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "zst")
}

pub fn alternate_compression_path(path: &Path) -> Option<PathBuf> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("jsonl") => Some(path.with_extension("jsonl.zst")),
        Some("zst") if is_rollout(path) => Some(path.with_extension("")),
        _ => None,
    }
}

pub fn physical_id(path: &Path) -> Option<uuid::Uuid> {
    let name = path.file_name()?.to_str()?;
    let stem = name
        .strip_suffix(".zst")
        .unwrap_or(name)
        .strip_suffix(".jsonl")?;
    uuid::Uuid::parse_str(stem.get(stem.len().checked_sub(36)?..)?).ok()
}

pub fn reader(path: &Path) -> io::Result<BufReader<Box<dyn Read>>> {
    reader_from(path, File::open(path)?)
}

pub fn reader_from<'a>(
    path: &Path,
    file: impl Read + 'a,
) -> io::Result<BufReader<Box<dyn Read + 'a>>> {
    let source: Box<dyn Read + 'a> = if compressed(path) {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        Box::new(file)
    };
    Ok(BufReader::new(source))
}

#[derive(Clone, Debug)]
pub struct Header {
    pub ordinal: Option<u64>,
    pub subagent_history_start_ordinal: Option<u64>,
    pub id: String,
    pub cwd: Option<String>,
    pub history_base: Option<String>,
    pub end_ordinal: Option<u64>,
    pub end_byte: Option<u64>,
    /// 删除保护仍需识别被引用的物理 ID，即使该引用的截止字段无法用于读取。
    pub invalid_history_base: bool,
}

pub fn header(path: &Path) -> io::Result<Option<Header>> {
    header_from(reader(path)?)
}

pub fn session_meta_id(record: &Value) -> Option<&str> {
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

pub fn header_from(input: impl BufRead) -> io::Result<Option<Header>> {
    // 原生首行可携带很长的指令。超限必须报告错误，不能被视为无头旧文件。
    const HEADER_LIMIT: u64 = 16 * 1024 * 1024;
    let mut source = input.take(HEADER_LIMIT + 1);
    let mut line = Vec::new();
    while source.read_until(b'\n', &mut line)? != 0 {
        if !line.iter().all(u8::is_ascii_whitespace) {
            break;
        }
        line.clear();
    }
    if source.limit() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "rollout header too large",
        ));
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
        ordinal: meta["ordinal"].as_u64(),
        subagent_history_start_ordinal: payload["subagent_history_start_ordinal"].as_u64(),
        id: id.to_owned(),
        cwd: payload["cwd"].as_str().map(str::to_owned),
        history_base: base["thread_id"].as_str().map(str::to_owned),
        end_ordinal: base["end_ordinal_exclusive"].as_u64(),
        end_byte: base["end_byte_offset"].as_u64(),
        invalid_history_base: !base.is_null()
            && (!base["thread_id"].is_string()
                || ["end_ordinal_exclusive", "end_byte_offset"]
                    .iter()
                    .any(|key| !base[*key].is_null() && !base[*key].is_u64())),
    }))
}

pub fn verify_recorded(path: &Path, id: &str) -> anyhow::Result<()> {
    checked_header(path, id).map(|_| ())
}

fn checked_header(path: &Path, id: &str) -> anyhow::Result<Option<Header>> {
    checked_file_header(path, id, &mut File::open(path)?)
}

/// 校验和正文读取使用同一个句柄，归档或替换路径时不能串到另一个会话。
pub fn checked_file_header(
    path: &Path,
    id: &str,
    file: &mut File,
) -> anyhow::Result<Option<Header>> {
    ensure!(is_rollout(path), "invalid rollout file type");
    file.rewind()?;
    let meta = header_from(reader_from(path, &*file)?)?;
    match &meta {
        Some(meta) => ensure!(meta.id == id, "rollout belongs to another session"),
        // 旧存储使用非 UUID 主键和没有 session_meta 的独占文件。
        None => ensure!(
            uuid::Uuid::parse_str(id).is_err() && physical_id(path).is_none(),
            "unverified rollout session identity"
        ),
    }
    file.rewind()?;
    Ok(meta)
}

/// 原生库可以保存相对路径、WSL 路径，归档也可能将文件原地压缩。
pub fn recorded_path(home: Option<&Path>, raw: &str) -> anyhow::Result<Option<PathBuf>> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    for value in std::iter::once(raw.to_owned()).chain(wsl_path_alternative(raw)) {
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

pub fn collect_files(dir: &Path, files: &mut Vec<PathBuf>) -> anyhow::Result<()> {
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

pub fn files(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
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
pub fn discover(home: &Path, id: &str, recorded: Option<&Path>) -> anyhow::Result<Option<PathBuf>> {
    let mut found = Vec::new();
    let physical = recorded.and_then(physical_id);
    let name = recorded.and_then(Path::file_name);
    let alternate = recorded.and_then(alternate_compression_path);
    for path in files(home)? {
        let file_name = path.file_name().context("missing rollout filename")?;
        let same_fragment = Some(file_name) == name
            || Some(file_name) == alternate.as_deref().and_then(Path::file_name)
            || physical.is_some() && physical_id(&path) == physical;
        if physical.is_some() && !same_fragment {
            continue;
        }
        let named = file_name.to_string_lossy().contains(id);
        let meta = match header(&path) {
            Ok(Some(meta)) if meta.id == id => meta,
            Ok(_) if same_fragment => anyhow::bail!("unverified archived rollout identity"),
            Err(error) if named || same_fragment => return Err(error.into()),
            _ => continue,
        };
        found.push((same_fragment, path, meta.history_base));
    }
    if physical.is_some() || found.iter().any(|(same, _, _)| *same) {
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

/// `/mnt/<盘符>/...` 与 `<盘符>:/...` 两种路径视角互转（issue #162）。
///
/// WSL 把 Windows 盘符挂载在 `/mnt/<盘符>` 下：同一文件在 WSL 侧写作
/// `/mnt/c/Users/a.jsonl`，在 Windows 侧写作 `C:/Users/a.jsonl`（或反斜杠）。
/// 只做字符串形式转换，不保证目标存在；路径不属于这两种形式时返回 None。
pub fn wsl_path_alternative(path: &str) -> Option<String> {
    let normalized = path.replace('\\', "/");
    if let Some(rest) = normalized.strip_prefix("/mnt/") {
        let rest_bytes = rest.as_bytes();
        if rest_bytes.len() > 1
            && rest_bytes[0].is_ascii_alphabetic()
            && rest_bytes[1] == b'/'
            && rest.len() > 2
        {
            // 前两个字节是 ASCII，切片安全
            let tail = &rest[2..];
            let drive = rest_bytes[0].to_ascii_uppercase() as char;
            return Some(format!("{drive}:/{tail}"));
        }
        return None;
    }
    let bytes = normalized.as_bytes();
    if bytes.len() > 3 && bytes[1] == b':' && bytes[2] == b'/' && bytes[0].is_ascii_alphabetic() {
        let drive = bytes[0].to_ascii_lowercase() as char;
        let tail = &normalized[3..];
        return Some(format!("/mnt/{drive}/{tail}"));
    }
    None
}

/// 同一逻辑线程可在不同原生库登记不同分片。排序与本地会话列表一致。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registration {
    pub id: String,
    pub path: PathBuf,
    pub updated_at_ms: Option<i64>,
}

pub fn registrations(home: &Path, id: Option<&str>) -> anyhow::Result<Vec<Registration>> {
    registrations_in(
        crate::codex_sqlite::writable_session_db_paths_from_home(home),
        id,
    )
}

fn registrations_in(
    paths: impl IntoIterator<Item = PathBuf>,
    id: Option<&str>,
) -> anyhow::Result<Vec<Registration>> {
    let mut records = Vec::new();
    for path in paths {
        if !path.try_exists()? {
            continue;
        }
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_millis(500))?;
        let columns = db
            .prepare("PRAGMA table_info(threads)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        if !columns.contains("id") || !columns.contains("rollout_path") {
            continue;
        }
        let updated = crate::codex_sqlite::thread_updated_at_expression(&columns);
        let filter = if id.is_some() { " AND id = ?1" } else { "" };
        let mut stmt = db.prepare(&format!(
            "SELECT id, rollout_path, {updated} FROM threads WHERE rollout_path IS NOT NULL{filter}"
        ))?;
        for row in stmt.query_map(rusqlite::params_from_iter(id), |row| {
            Ok(Registration {
                id: row.get(0)?,
                path: PathBuf::from(row.get::<_, String>(1)?),
                updated_at_ms: row.get(2)?,
            })
        })? {
            let row = row?;
            if !row.path.as_os_str().is_empty() {
                records.push(row);
            }
        }
    }
    records.sort_by_key(|row| std::cmp::Reverse(row.updated_at_ms));
    Ok(records)
}

/// 优先定位最新登记的物理分片，包含移入归档目录和切换压缩形式的情况。
pub fn locate_leaf(home: &Path, id: &str) -> anyhow::Result<PathBuf> {
    let records = registrations(home, Some(id))?;
    let recorded = records.first().map(|row| row.path.as_path());
    if let Some(path) = recorded
        && let Some(path) =
            recorded_path(Some(home), path.to_str().context("invalid rollout path")?)?
    {
        verify_recorded(&path, id)?;
        return Ok(path);
    }
    discover(home, id, recorded)?.context("找不到原生会话文件")
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Segment {
    pub path: PathBuf,
    pub start_ordinal: u64,
    pub end_ordinal: Option<u64>,
    pub end_byte: Option<u64>,
    pub has_inherited_snapshot: bool,
}

#[derive(Clone, Debug)]
pub struct History {
    /// 按父片到当前片排列，截止位置由直接子片给出。
    pub segments: Vec<Segment>,
    pub missing_base: Option<String>,
}

impl History {
    pub fn require_complete(&self) -> anyhow::Result<()> {
        if let Some(base) = &self.missing_base {
            anyhow::bail!("历史不完整，缺少前序分片 {base}");
        }
        Ok(())
    }
}

/// 批量查询只遍历一次目录。文件名只用于定位，实际归属仍逐片核对。
#[derive(Default)]
pub struct HistoryIndex {
    by_physical_id: HashMap<Uuid, Vec<PathBuf>>,
}

impl HistoryIndex {
    pub fn new(files: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut index = Self::default();
        for path in files {
            if let Some(id) = physical_id(&path) {
                index.by_physical_id.entry(id).or_default().push(path);
            }
        }
        index
    }

    pub fn resolve(&self, id: &str, leaf: &Path) -> anyhow::Result<History> {
        self.resolve_from_header(id, leaf, checked_header(leaf, id)?)
    }

    /// 登记路径已失效时，在本次遍历中按同一物理分片找归档或压缩替名。
    pub fn archived_copy(
        &self,
        home: &Path,
        id: &str,
        recorded: &Path,
    ) -> anyhow::Result<Option<PathBuf>> {
        let Some(physical) = physical_id(recorded) else {
            return discover(home, id, Some(recorded));
        };
        let Some(paths) = self.by_physical_id.get(&physical) else {
            return Ok(None);
        };
        ensure!(paths.len() == 1, "ambiguous archived rollout");
        verify_recorded(&paths[0], id)?;
        Ok(Some(paths[0].clone()))
    }

    pub(crate) fn resolve_from_header(
        &self,
        id: &str,
        leaf: &Path,
        mut meta: Option<Header>,
    ) -> anyhow::Result<History> {
        let mut path = leaf.to_owned();
        let mut visited = HashSet::new();
        let mut segments = Vec::new();
        let mut missing_base = None;
        let mut end_ordinal = None;
        let mut end_byte = None;
        loop {
            let start_ordinal = meta
                .as_ref()
                .and_then(|header| header.end_ordinal.or(header.ordinal))
                .unwrap_or_default();
            ensure!(
                end_ordinal.is_none_or(|end| start_ordinal <= end),
                "历史分片的截止序号早于起始序号"
            );
            let has_inherited_snapshot = meta
                .as_ref()
                .is_some_and(|header| header.subagent_history_start_ordinal.is_some());
            segments.push(Segment {
                path,
                start_ordinal,
                end_ordinal,
                end_byte,
                has_inherited_snapshot,
            });
            let Some(current) = meta else { break };
            ensure!(!current.invalid_history_base, "无效的历史分片引用");
            let Some(base) = current.history_base else {
                break;
            };
            // 一些旧版叶片会从 0 重排序号。没有子片截取它时可以完整读取。
            if (end_ordinal.is_some() || end_byte.is_some())
                && let (Some(ordinal), Some(end)) = (current.ordinal, current.end_ordinal)
            {
                ensure!(ordinal == end, "续接分片的起始序号与历史截止位置不符");
            }
            let physical = Uuid::parse_str(&base).context("无效的历史分片标识")?;
            ensure!(visited.insert(physical), "cyclic rollout history");
            ensure!(
                current.end_ordinal.is_some() || current.end_byte.is_some(),
                "历史分片缺少截止位置"
            );
            let Some(paths) = self.by_physical_id.get(&physical) else {
                missing_base = Some(base);
                break;
            };
            ensure!(paths.len() == 1, "ambiguous history base");
            path = paths[0].clone();
            meta = checked_header(&path, id)?;
            end_ordinal = current.end_ordinal;
            end_byte = current.end_byte;
        }
        segments.reverse();
        Ok(History {
            segments,
            missing_base,
        })
    }
}

pub fn resolve_history(home: &Path, id: &str, leaf: &Path) -> anyhow::Result<History> {
    let meta = checked_header(leaf, id)?;
    let index = if meta
        .as_ref()
        .is_some_and(|meta| meta.history_base.is_some())
    {
        HistoryIndex::new(files(home)?)
    } else {
        HistoryIndex::default()
    };
    index.resolve_from_header(id, leaf, meta)
}

/// 共用未压缩字节位置与全局序号。旧版缺少 ordinal 时从分片的起始序号顺延。
pub struct SegmentPrefix {
    end_byte: Option<u64>,
    end_ordinal: Option<u64>,
    bytes: u64,
    next_ordinal: u64,
    first: bool,
    own_start: Option<u64>,
    parents: HashSet<String>,
}

impl Segment {
    pub fn prefix(&self) -> SegmentPrefix {
        SegmentPrefix {
            end_byte: self.end_byte,
            end_ordinal: self.end_ordinal,
            bytes: 0,
            next_ordinal: self.start_ordinal,
            first: true,
            own_start: None,
            parents: HashSet::new(),
        }
    }
}

impl SegmentPrefix {
    pub fn complete(&self) -> bool {
        self.end_byte == Some(self.bytes)
            || self
                .end_ordinal
                .is_some_and(|limit| self.next_ordinal >= limit)
    }

    pub fn include(&mut self, row: &Value, bytes: usize) -> anyhow::Result<bool> {
        let ordinal = match row.get("ordinal") {
            Some(value) if !value.is_null() => value.as_u64().context("无效的历史记录序号")?,
            _ => self.next_ordinal,
        };
        if self.end_ordinal.is_some_and(|limit| ordinal >= limit) {
            self.next_ordinal = ordinal;
            return Ok(false);
        }
        self.next_ordinal = ordinal.saturating_add(1);
        self.advance_bytes(bytes)?;
        Ok(true)
    }

    pub fn advance_bytes(&mut self, bytes: usize) -> anyhow::Result<()> {
        self.bytes += bytes as u64;
        ensure!(
            self.end_byte.is_none_or(|limit| self.bytes <= limit),
            "历史分片的字节截止点不在完整记录边界"
        );
        Ok(())
    }

    /// 支持分批读取的消费者也沿用完整遍历的分叉快照与归属校验。
    pub fn include_event(&mut self, id: &str, row: &Value, bytes: usize) -> anyhow::Result<bool> {
        if !self.include(row, bytes)? {
            return Ok(false);
        }
        let payload = &row["payload"];
        if self.first {
            self.first = false;
            if row["type"] == "session_meta" {
                self.own_start = payload["subagent_history_start_ordinal"].as_u64();
                for field in ["parent_thread_id", "forked_from_id"] {
                    if let Some(parent) = payload[field].as_str() {
                        self.parents.insert(parent.to_owned());
                    }
                }
            }
        } else if let Some(start) = self.own_start {
            let ordinal = row["ordinal"]
                .as_u64()
                .context("分叉记录缺少序号，无法确认历史边界")?;
            if ordinal < start {
                if let Some(owner) = session_meta_id(row) {
                    ensure!(
                        owner == id || self.parents.contains(owner),
                        "rollout belongs to another session"
                    );
                }
                return Ok(false);
            }
        }
        if let Some(owner) = session_meta_id(row) {
            ensure!(owner == id, "rollout belongs to another session");
        }
        if self.own_start.is_some() {
            for field in ["thread_id", "threadId"] {
                if let Some(owner) = payload[field].as_str() {
                    ensure!(owner == id, "rollout belongs to another session");
                }
            }
        }
        Ok(true)
    }

    pub fn finish(&self) -> anyhow::Result<()> {
        ensure!(
            self.end_byte.is_none_or(|limit| limit == self.bytes)
                && self
                    .end_ordinal
                    .is_none_or(|limit| self.next_ordinal >= limit),
            "历史分片未覆盖指定的截止位置"
        );
        Ok(())
    }
}

pub fn visit_segment(
    segment: &Segment,
    id: &str,
    mut visitor: impl FnMut(&Value) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    visit_segment_lines(segment, id, reader(&segment.path)?, |row, _| visitor(row))
}

/// 回调同时取得完整原始行，包含确实存在的 LF 或 CRLF，便于换算字节位置。
pub fn visit_segment_lines(
    segment: &Segment,
    id: &str,
    mut input: impl BufRead,
    mut visitor: impl FnMut(&Value, &[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut prefix = segment.prefix();
    let mut line = Vec::new();
    while !prefix.complete() {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            prefix.advance_bytes(line.len())?;
            continue;
        }
        let row: Value = serde_json::from_slice(&line).context("会话记录包含无效 JSON 行")?;
        if prefix.include_event(id, &row, line.len())? {
            visitor(&row, &line)?;
        }
    }
    prefix.finish()
}
