//! 同步补偿日志：只恢复本操作改过且仍等于本操作后值的行/列，不恢复整份数据库。
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use rusqlite::{
    Connection, OptionalExtension, Transaction, params_from_iter,
    types::{Value, ValueRef},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;

const TABLES: &[&str] = &[
    "threads",
    "local_thread_catalog",
    "local_thread_catalog_metadata",
    "local_thread_catalog_sync_state",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum Cell {
    Null,
    Integer(i64),
    Real(u64),
    Text(String),
    Blob(Vec<u8>),
}
impl Cell {
    fn read(value: ValueRef<'_>) -> anyhow::Result<Self> {
        Ok(match value {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(v) => Self::Integer(v),
            ValueRef::Real(v) => Self::Real(v.to_bits()),
            ValueRef::Text(v) => Self::Text(std::str::from_utf8(v)?.to_string()),
            ValueRef::Blob(v) => Self::Blob(v.to_vec()),
        })
    }
    pub(crate) fn sql(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Integer(v) => Value::Integer(*v),
            Self::Real(v) => Value::Real(f64::from_bits(*v)),
            Self::Text(v) => Value::Text(v.clone()),
            Self::Blob(v) => Value::Blob(v.clone()),
        }
    }
}
type Row = BTreeMap<String, Cell>;
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Image {
    keys: Row,
    values: Row,
}
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Snapshot(BTreeMap<String, BTreeMap<String, Image>>);

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl Snapshot {
    pub(crate) fn thread_ids(&self) -> impl Iterator<Item = &str> {
        [("threads", "id"), ("local_thread_catalog", "thread_id")]
            .into_iter()
            .flat_map(|(table, column)| {
                self.0
                    .get(table)
                    .into_iter()
                    .flat_map(|rows| rows.values())
                    .filter_map(move |row| match row.values.get(column)? {
                        Cell::Text(id) => Some(id.as_str()),
                        _ => None,
                    })
            })
    }

    pub(crate) fn registered_rollouts(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .get("threads")
            .into_iter()
            .flat_map(|rows| rows.values())
            .filter_map(|image| {
                let Cell::Text(id) = image.values.get("id")? else {
                    return None;
                };
                let Cell::Text(path) = image.values.get("rollout_path")? else {
                    return None;
                };
                (!path.is_empty()).then_some((id.as_str(), path.as_str()))
            })
    }

    pub(crate) fn changed_threads(&self, current: &Self) -> std::collections::HashSet<String> {
        let mut changed = std::collections::HashSet::new();
        for (table, column) in [("threads", "id"), ("local_thread_catalog", "thread_id")] {
            for (a, b) in [(self, current), (current, self)] {
                if let Some(rows) = a.0.get(table) {
                    for (key, image) in rows {
                        if b.0.get(table).and_then(|other| other.get(key)) != Some(image)
                            && let Some(Cell::Text(id)) = image.values.get(column)
                        {
                            changed.insert(id.clone());
                        }
                    }
                }
            }
        }
        changed
    }

    pub(crate) fn capture(db: &Connection) -> anyhow::Result<Self> {
        let mut tables = BTreeMap::new();
        for &table in TABLES {
            let mut info = db.prepare(&format!("PRAGMA table_info({})", quote(table)))?;
            let columns = info
                .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(5)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if columns.is_empty() {
                continue;
            }
            let mut keys = columns
                .iter()
                .filter(|(_, pk)| *pk > 0)
                .cloned()
                .collect::<Vec<_>>();
            keys.sort_by_key(|(_, pk)| *pk);
            let mut names = columns
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>();
            let key_names = if keys.is_empty() {
                // 无主键的本机元数据表使用 SQLite rowid；不猜测可重复的业务列。
                let alias = ["rowid", "_rowid_", "oid"]
                    .into_iter()
                    .find(|alias| !names.iter().any(|name| name.eq_ignore_ascii_case(alias)))
                    .ok_or_else(|| anyhow::anyhow!("table has no stable row identity: {table}"))?;
                names.push(alias.to_string());
                vec![alias.to_string()]
            } else {
                keys.into_iter().map(|(name, _)| name).collect()
            };
            let mut stmt = db.prepare(&format!(
                "SELECT {} FROM {}",
                names.iter().map(|n| quote(n)).collect::<Vec<_>>().join(","),
                quote(table)
            ))?;
            let mut rows = stmt.query([])?;
            let mut images = BTreeMap::new();
            while let Some(row) = rows.next()? {
                let mut values = Row::new();
                for (index, name) in names.iter().enumerate() {
                    values.insert(name.clone(), Cell::read(row.get_ref(index)?)?);
                }
                let keys: Row = key_names
                    .iter()
                    .map(|name| (name.clone(), values[name].clone()))
                    .collect();
                let identity = serde_json::to_string(&keys)?;
                if images.insert(identity, Image { keys, values }).is_some() {
                    anyhow::bail!("ambiguous row identity in {table}");
                }
            }
            tables.insert(table.to_string(), images);
        }
        Ok(Self(tables))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Change {
    table: String,
    keys: Row,
    before: Option<Row>,
    after: Option<Row>,
    #[serde(default)]
    restored: bool,
}
#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    database: PathBuf,
    state: String,
    changes: Vec<Change>,
}
#[derive(Debug, Serialize, Deserialize)]
struct FileChange {
    path: PathBuf,
    before_file: PathBuf,
    before_sha256: String,
    after_sha256: String,
    existed_before: bool,
    restored: bool,
}
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct JournalRollout {
    pub path: PathBuf,
    #[serde(skip)]
    pub recovery_path: Option<PathBuf>,
    pub before_sha256: String,
    pub after_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_offset: Option<u64>,
    pub original_meta_lines: Vec<String>,
    pub original_mtime: Option<std::time::SystemTime>,
    pub applied: Option<bool>,
    pub restored: bool,
}
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SyncJournal {
    version: u32,
    state: String,
    entries: Vec<Entry>,
    #[serde(default)]
    files: Vec<FileChange>,
    #[serde(default)]
    rollouts: Vec<JournalRollout>,
    #[serde(skip)]
    path: PathBuf,
    /// 全量同步的瞬时写入前置条件。重试恢复仍以持久化的逐行日志为准。
    #[serde(skip)]
    expected: BTreeMap<PathBuf, Snapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSyncDatabaseOutcome {
    pub database: PathBuf,
    pub attempted_rows: usize,
    pub restored_rows: usize,
    pub remaining_rows: usize,
}

fn rollout_meta_thread_id(rollout: &JournalRollout) -> Option<String> {
    if rollout.original_meta_lines.is_empty() {
        return None;
    }
    let mut resolved: Option<String> = None;
    for line in &rollout.original_meta_lines {
        let meta = serde_json::from_str::<serde_json::Value>(line).ok()?;
        let id = crate::rollout::session_meta_id(&meta)?;
        match &resolved {
            Some(existing) if existing != id => return None,
            None => resolved = Some(id.to_string()),
            Some(_) => {}
        }
    }
    resolved
}

fn managed_session_roots(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let home = std::fs::canonicalize(home)?;
    let mut roots = Vec::new();
    for name in ["sessions", "archived_sessions"] {
        let root = home.join(name);
        match std::fs::symlink_metadata(&root) {
            Ok(meta) if meta.is_dir() => roots.push(root),
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => roots.push(root),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(roots)
}

impl SyncJournal {
    /// 显式恢复需要在第一项补偿前取得全部相关写锁；回退本轮失败时沿用正在持有的锁。
    pub(crate) fn lock_recovery_threads(
        &self,
        home: &Path,
    ) -> anyhow::Result<codex_plus_core::session_retention_guard::SessionWriterLocks> {
        let mut locks = codex_plus_core::session_retention_guard::SessionWriterLocks::acquire(home)?;
        for rollout in &self.rollouts {
            if !rollout.restored && rollout.applied != Some(false) {
                let id = rollout_meta_thread_id(rollout).unwrap_or_default();
                locks.lock_thread(&id)?;
            }
        }
        for change in self.entries.iter().flat_map(|entry| &entry.changes) {
            if change.restored {
                continue;
            }
            let column = match change.table.as_str() {
                "threads" => "id",
                "local_thread_catalog" => "thread_id",
                _ => continue,
            };
            for row in std::iter::once(&change.keys)
                .chain(&change.before)
                .chain(&change.after)
            {
                if let Some(Cell::Text(id)) = row.get(column) {
                    locks.lock_thread(id)?;
                }
            }
        }
        Ok(locks)
    }

    pub(crate) fn permits_thread_prepare(&self, thread_id: &str) -> bool {
        // 只放行能确认范围的会话文件作业；不要让续接写入干扰待补偿的数据库或全局状态。
        matches!(self.state.as_str(), "prepared" | "partial_failure")
            && self.entries.is_empty()
            && self.files.is_empty()
            && !self.rollouts.is_empty()
            && self.rollouts.iter().all(|rollout| {
                rollout.restored
                    || rollout.applied == Some(false)
                    || rollout_meta_thread_id(rollout)
                        .as_deref()
                        .is_some_and(|id| id != thread_id)
            })
    }

    pub(crate) fn can_resolve_thread_rollouts_for_prepare(&self, thread_id: &str) -> bool {
        // 仅当 journal 不含数据库/全局状态待补偿，且所有未恢复 rollout 均有明确会话身份并命中当前会话时，
        // 才允许在发送前按会话执行安全恢复。
        matches!(self.state.as_str(), "prepared" | "partial_failure")
            && self.entries.is_empty()
            && self.files.is_empty()
            && !self.rollouts.is_empty()
            && self.rollouts.iter().all(|rollout| {
                rollout.restored
                    || rollout.applied == Some(false)
                    || rollout_meta_thread_id(rollout).is_some()
            })
            && self.rollouts.iter().any(|rollout| {
                !rollout.restored
                    && rollout.applied != Some(false)
                    && rollout_meta_thread_id(rollout).as_deref() == Some(thread_id)
            })
    }

    pub(crate) fn load_for_thread_prepare_recovery(
        path: &Path,
        home: &Path,
        thread_id: &str,
    ) -> anyhow::Result<Self> {
        let mut journal: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        if journal.version != 1 || !journal.can_resolve_thread_rollouts_for_prepare(thread_id) {
            anyhow::bail!("journal cannot be resolved per-thread");
        }
        let roots = managed_session_roots(home)?;
        let mut resolved = std::collections::HashSet::new();
        for rollout in &mut journal.rollouts {
            if rollout.restored
                || rollout.applied == Some(false)
                || rollout_meta_thread_id(rollout).as_deref() != Some(thread_id)
            {
                continue;
            }
            let path = recovery_rollout_path(&rollout.path, &roots)?;
            anyhow::ensure!(resolved.insert(path.clone()), "duplicate journal rollout path");
            rollout.recovery_path = Some(path);
        }
        journal.path = path.to_path_buf();
        Ok(journal)
    }

    pub(crate) fn inspect_thread_rollouts_for_prepare(&self, thread_id: &str) -> anyhow::Result<()> {
        for rollout in &self.rollouts {
            if rollout.restored
                || rollout.applied == Some(false)
                || rollout_meta_thread_id(rollout).as_deref() != Some(thread_id)
            {
                continue;
            }
            crate::provider_sync::inspect_recovery_rollout(rollout)?;
        }
        Ok(())
    }

    pub(crate) fn resolve_thread_rollouts_for_prepare(
        &mut self,
        thread_id: &str,
    ) -> anyhow::Result<()> {
        let mut changed = false;
        let mut failed: Option<anyhow::Error> = None;
        for rollout in self.rollouts.iter_mut().rev() {
            if rollout.restored
                || rollout.applied == Some(false)
                || rollout_meta_thread_id(rollout).as_deref() != Some(thread_id)
            {
                continue;
            }
            match crate::provider_sync::restore_recovery_rollout(rollout) {
                Ok(()) => {
                    rollout.restored = true;
                    changed = true;
                }
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            }
        }
        if changed {
            self.state = if self.remaining_rollouts() == 0
                && self.entries.is_empty()
                && self.files.is_empty()
            {
                "rolled_back"
            } else {
                "partial_failure"
            }
            .into();
            self.persist()?;
        }
        if let Some(error) = failed {
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn load_for_recovery(
        path: &Path,
        home: &Path,
        allowed_databases: &[PathBuf],
    ) -> anyhow::Result<Self> {
        let mut journal: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        if journal.version != 1 || journal.state == "complete" {
            anyhow::bail!("journal is unsupported or belongs to a completed sync");
        }
        let allowed = allowed_databases
            .iter()
            .filter_map(|path| std::fs::canonicalize(path).ok())
            .collect::<Vec<_>>();
        for entry in &journal.entries {
            if !allowed.contains(&std::fs::canonicalize(&entry.database)?) {
                anyhow::bail!("journal database is outside current allowed candidates");
            }
            for change in &entry.changes {
                if !TABLES.contains(&change.table.as_str())
                    || change.keys.is_empty()
                    || (change.before.is_none() && change.after.is_none())
                {
                    anyhow::bail!("journal contains an unsupported row mutation");
                }
            }
        }
        let home = std::fs::canonicalize(home)?;
        for file in &journal.files {
            let name = file.path.file_name().and_then(|name| name.to_str());
            if !matches!(
                name,
                Some(".codex-global-state.json" | ".codex-global-state.json.bak")
            ) || file
                .path
                .parent()
                .map(std::fs::canonicalize)
                .transpose()?
                .as_deref()
                != Some(home.as_path())
            {
                anyhow::bail!("journal file is outside managed app state");
            }
            if !file
                .before_file
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
                || file.before_file.components().count() != 1
            {
                anyhow::bail!("journal recovery file escapes backup");
            }
            if std::fs::symlink_metadata(&file.path).is_ok_and(|meta| meta.file_type().is_symlink())
            {
                anyhow::bail!("journal source file is a symlink");
            }
            if file.existed_before {
                let source = path.parent().unwrap().join(&file.before_file);
                if std::fs::symlink_metadata(&source)?.file_type().is_symlink()
                    || std::fs::canonicalize(&source)?.parent()
                        != Some(std::fs::canonicalize(path.parent().unwrap())?.as_path())
                {
                    anyhow::bail!("journal recovery data escapes backup");
                }
            }
        }
        let roots = managed_session_roots(&home)?;
        let mut resolved = std::collections::HashSet::new();
        let mut invalid = Vec::new();
        for rollout in &mut journal.rollouts {
            if rollout.restored || rollout.applied == Some(false) {
                continue;
            }
            match recovery_rollout_path(&rollout.path, &roots) {
                Ok(path) if resolved.insert(path.clone()) => rollout.recovery_path = Some(path),
                Ok(path) => invalid.push(format!("duplicate journal rollout path: {}", path.display())),
                Err(error) => invalid.push(format!("{}: {error:#}", rollout.path.display())),
            }
        }
        if !invalid.is_empty() {
            anyhow::bail!("{}", invalid.join("\n"));
        }
        journal.path = path.to_path_buf();
        Ok(journal)
    }
    pub(crate) fn new(backup: &Path) -> anyhow::Result<Self> {
        let journal = Self {
            version: 1,
            state: "prepared".into(),
            entries: Vec::new(),
            files: Vec::new(),
            rollouts: Vec::new(),
            path: backup.join("recovery-journal.json"),
            expected: BTreeMap::new(),
        };
        journal.persist()?;
        Ok(journal)
    }
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    pub(crate) fn persist(&self) -> anyhow::Result<()> {
        crate::backup::private_atomic_write(&self.path, &serde_json::to_vec(self)?)?;
        crate::backup::sync_file(&self.path)?;
        Ok(())
    }
    pub(crate) fn expect_database(&mut self, database: PathBuf, snapshot: Snapshot) {
        self.expected.insert(database, snapshot);
    }

    pub(crate) fn commit(
        &mut self,
        tx: Transaction<'_>,
        before: Snapshot,
        database: &Path,
    ) -> anyhow::Result<()> {
        if let Some(expected) = self.expected.get(database) {
            anyhow::ensure!(expected == &before, "SQLite changed after provider sync planning");
        }
        let after = Snapshot::capture(&tx)?;
        let mut changes = Vec::new();
        for table in before
            .0
            .keys()
            .chain(after.0.keys())
            .collect::<BTreeSet<_>>()
        {
            let old = before.0.get(table);
            let new = after.0.get(table);
            let ids = old
                .into_iter()
                .flat_map(|v| v.keys())
                .chain(new.into_iter().flat_map(|v| v.keys()))
                .collect::<BTreeSet<_>>();
            for id in ids {
                let a = old.and_then(|v| v.get(id));
                let b = new.and_then(|v| v.get(id));
                if a != b {
                    changes.push(Change {
                        table: table.clone(),
                        keys: a.or(b).unwrap().keys.clone(),
                        before: a.map(|v| v.values.clone()),
                        after: b.map(|v| v.values.clone()),
                        restored: false,
                    });
                }
            }
        }
        if changes.is_empty() {
            tx.commit()?;
            return Ok(());
        }
        let index = self.entries.len();
        self.entries.push(Entry {
            database: database.to_path_buf(),
            state: "commit_intent".into(),
            changes,
        });
        // 意图和前后镜像先落盘；即便 commit 后写状态失败，也可按当前值判定并补偿。
        self.persist()?;
        tx.commit()?;
        if self.expected.contains_key(database) {
            self.expected.insert(database.to_owned(), after);
        }
        self.entries[index].state = "committed".into();
        self.persist()
    }
    pub(crate) fn complete(&mut self) -> anyhow::Result<()> {
        self.state = "complete".into();
        self.persist()
    }
    pub(crate) fn prepare_rollouts(
        &mut self,
        rollouts: Vec<JournalRollout>,
    ) -> anyhow::Result<&[JournalRollout]> {
        self.rollouts = rollouts;
        self.persist()?;
        Ok(&self.rollouts)
    }
    pub(crate) fn mark_rollouts_applied<'a>(
        &mut self,
        applied: impl IntoIterator<Item = &'a PathBuf>,
    ) -> anyhow::Result<()> {
        let applied = applied
            .into_iter()
            .collect::<std::collections::HashSet<_>>();
        for rollout in &mut self.rollouts {
            rollout.applied = Some(applied.contains(&rollout.path));
        }
        self.persist()
    }

    pub(crate) fn restore_skipped_rollouts(
        &mut self,
        paths: &std::collections::HashSet<PathBuf>,
    ) -> anyhow::Result<()> {
        for rollout in self.rollouts.iter_mut().rev() {
            if paths.contains(&rollout.path) && rollout.applied == Some(true) && !rollout.restored {
                crate::provider_sync::restore_recovery_rollout(rollout)?;
                rollout.restored = true;
            }
        }
        self.persist()
    }
    pub(crate) fn remaining_rollouts(&self) -> usize {
        self.rollouts
            .iter()
            .filter(|r| !r.restored && r.applied != Some(false))
            .count()
    }
    pub(crate) fn prepare_file(
        &mut self,
        path: &Path,
        before: Option<&[u8]>,
        after: &[u8],
    ) -> anyhow::Result<()> {
        let relative = PathBuf::from(format!("recovery-file-{}.before", self.files.len()));
        if let Some(before) = before {
            let mut file =
                crate::backup::new_private_file(&self.path.parent().unwrap().join(&relative))?;
            file.write_all(before)?;
            file.sync_all()?;
        }
        self.files.push(FileChange {
            path: path.to_path_buf(),
            before_file: relative,
            before_sha256: format!("{:x}", Sha256::digest(before.unwrap_or_default())),
            after_sha256: format!("{:x}", Sha256::digest(after)),
            existed_before: before.is_some(),
            restored: false,
        });
        self.persist()
    }
    pub(crate) fn outcomes(&self) -> Vec<ProviderSyncDatabaseOutcome> {
        let mut outcomes = BTreeMap::<PathBuf, ProviderSyncDatabaseOutcome>::new();
        for entry in &self.entries {
            let out = outcomes.entry(entry.database.clone()).or_insert_with(|| {
                ProviderSyncDatabaseOutcome {
                    database: entry.database.clone(),
                    attempted_rows: 0,
                    restored_rows: 0,
                    remaining_rows: 0,
                }
            });
            out.attempted_rows += entry.changes.len();
            out.restored_rows += entry.changes.iter().filter(|c| c.restored).count();
            out.remaining_rows += entry.changes.iter().filter(|c| !c.restored).count();
        }
        outcomes.into_values().collect()
    }
    pub(crate) fn rollback(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        for index in (0..self.entries.len()).rev() {
            let entry = &mut self.entries[index];
            let applied = (|| -> anyhow::Result<()> {
                let mut db = Connection::open_with_flags(
                    &entry.database,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
                )?;
                db.busy_timeout(std::time::Duration::from_millis(250))?;
                let mut tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let mut restored = Vec::new();
                for (row_index, change) in entry.changes.iter().enumerate().rev() {
                    if change.restored {
                        continue;
                    }
                    let savepoint = tx.savepoint()?;
                    match restore_change(&savepoint, change) {
                        Ok(()) => {
                            savepoint.commit()?;
                            restored.push(row_index);
                        }
                        Err(error) => errors.push(format!(
                            "{} / {}: {error:#}",
                            entry.database.display(),
                            change.table
                        )),
                    }
                }
                tx.commit()?;
                for row_index in restored {
                    entry.changes[row_index].restored = true;
                }
                entry.state = if entry.changes.iter().all(|c| c.restored) {
                    "rolled_back"
                } else {
                    "partial_failure"
                }
                .into();
                Ok(())
            })();
            if let Err(error) = applied {
                errors.push(format!("{}: {error:#}", entry.database.display()));
            }
            if let Err(error) = self.persist() {
                errors.push(format!("journal update: {error:#}"));
            }
        }
        for file in self.files.iter_mut().rev() {
            if file.restored {
                continue;
            }
            let restored = (|| -> anyhow::Result<()> {
                let current = match std::fs::read(&file.path) {
                    Ok(bytes) => bytes,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound && !file.existed_before =>
                    {
                        return Ok(());
                    }
                    Err(error) => return Err(error.into()),
                };
                let hash = format!("{:x}", Sha256::digest(&current));
                if file.existed_before && hash == file.before_sha256 {
                    return Ok(());
                }
                if hash != file.after_sha256 {
                    anyhow::bail!("file changed after sync, refused rollback");
                }
                if !file.existed_before {
                    std::fs::remove_file(&file.path)?;
                    return Ok(());
                }
                let before = std::fs::read(self.path.parent().unwrap().join(&file.before_file))?;
                if format!("{:x}", Sha256::digest(&before)) != file.before_sha256 {
                    anyhow::bail!("recovery file hash mismatch");
                }
                codex_plus_core::settings::atomic_write_with(&file.path, |target| {
                    if std::fs::read(&file.path)? != current {
                        return Err(std::io::Error::other("file changed before rollback"));
                    }
                    target.write_all(&before)
                })?;
                Ok(())
            })();
            match restored {
                Ok(()) => file.restored = true,
                Err(error) => errors.push(format!("{}: {error:#}", file.path.display())),
            }
        }
        for rollout in self.rollouts.iter_mut().rev() {
            if rollout.restored || rollout.applied == Some(false) {
                rollout.restored = true;
                continue;
            }
            match crate::provider_sync::restore_recovery_rollout(rollout) {
                Ok(()) => rollout.restored = true,
                Err(error) => errors.push(format!("{}: {error:#}", rollout.path.display())),
            }
        }
        self.state = if errors.is_empty() {
            "rolled_back"
        } else {
            "partial_failure"
        }
        .into();
        if let Err(error) = self.persist() {
            errors.push(format!("journal update: {error:#}"));
        }
        errors
    }
}

fn recovery_rollout_path(path: &Path, roots: &[PathBuf]) -> anyhow::Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| name.starts_with("rollout-") && crate::rollout::is_rollout(path))
        .ok_or_else(|| anyhow::anyhow!("unsupported journal rollout filename"))?;
    // 归档时旧的日期目录也可能已经被移除。只允许补全已确认的受管根下的普通路径分量。
    let parent = path.parent().unwrap();
    let mut ancestor = parent;
    let parent = loop {
        match std::fs::canonicalize(ancestor) {
            Ok(existing) => {
                let missing = parent.strip_prefix(ancestor)?;
                anyhow::ensure!(
                    missing
                        .components()
                        .all(|part| matches!(part, std::path::Component::Normal(_))),
                    "unsafe journal rollout directory"
                );
                break existing.join(missing);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ancestor = ancestor.parent().ok_or(error)?;
            }
            Err(error) => return Err(error.into()),
        }
    };
    anyhow::ensure!(
        roots.iter().any(|root| parent.starts_with(root)),
        "journal rollout is outside managed session directories"
    );
    let original = parent.join(name);
    let alternate = crate::rollout::alternate_compression_path(&original)
        .ok_or_else(|| anyhow::anyhow!("unsupported journal rollout filename"))?;
    let mut found = None;
    for candidate in [&original, &alternate] {
        match std::fs::symlink_metadata(candidate) {
            Ok(metadata) if metadata.is_file() => {
                anyhow::ensure!(found.is_none(), "ambiguous journal rollout compression");
                found = Some(candidate.to_owned());
            }
            Ok(_) => anyhow::bail!(
                "journal rollout is not a regular file: {}",
                candidate.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(path) = found {
        return Ok(path);
    }
    // 只在已验证的根内找同名、同物理分片，保留压缩格式。实际写入前还要在写锁下
    // 复核会话身份、未压缩内容的前后镜像哈希和追加边界，不能按逻辑 ID 猜测当前叶片。
    for root in roots {
        let mut files = Vec::new();
        crate::rollout::collect_files(root, &mut files)?;
        for file in files {
            if file.file_name() != original.file_name() && file.file_name() != alternate.file_name()
            {
                continue;
            }
            anyhow::ensure!(
                std::fs::canonicalize(&file)?.starts_with(root),
                "archived journal rollout escapes managed session directories"
            );
            if found.replace(file).is_some() {
                anyhow::bail!("ambiguous archived journal rollout");
            }
        }
    }
    Ok(found.unwrap_or(original))
}

fn where_clause(keys: &Row) -> (String, Vec<Value>) {
    (
        keys.keys()
            .map(|key| format!("{} IS ?", quote(key)))
            .collect::<Vec<_>>()
            .join(" AND "),
        keys.values().map(Cell::sql).collect(),
    )
}
fn current_row(db: &Connection, change: &Change) -> anyhow::Result<Option<Row>> {
    let (key_sql, key_values) = where_clause(&change.keys);
    let columns = change
        .after
        .as_ref()
        .or(change.before.as_ref())
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    let mut stmt = db.prepare(&format!(
        "SELECT {} FROM {} WHERE {key_sql}",
        columns
            .iter()
            .map(|n| quote(n))
            .collect::<Vec<_>>()
            .join(","),
        quote(&change.table)
    ))?;
    let current = stmt
        .query_row(params_from_iter(key_values.iter()), |row| {
            let mut values = Row::new();
            for (index, name) in columns.iter().enumerate() {
                values.insert(
                    name.clone(),
                    Cell::read(row.get_ref(index)?)
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?,
                );
            }
            Ok(values)
        })
        .optional()?;
    Ok(current)
}

fn restore_change(db: &Connection, change: &Change) -> anyhow::Result<()> {
    let current = current_row(db, change)?;
    match (&change.before, &change.after) {
        (Some(before), Some(after)) => {
            let (key_sql, key_values) = where_clause(&change.keys);
            let changed = after
                .iter()
                .filter(|(name, value)| before.get(*name) != Some(*value))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect::<Row>();
            let old = changed
                .keys()
                .map(|name| (name.clone(), before[name].clone()))
                .collect::<Row>();
            let current =
                current.ok_or_else(|| anyhow::anyhow!("rollback conflict: row was deleted"))?;
            if old
                .iter()
                .all(|(name, value)| current.get(name) == Some(value))
            {
                return Ok(());
            }
            if !changed
                .iter()
                .all(|(name, value)| current.get(name) == Some(value))
            {
                anyhow::bail!("rollback conflict: row was modified after sync");
            }
            let (after_sql, after_values) = where_clause(&changed);
            let mut values = old.values().map(Cell::sql).collect::<Vec<_>>();
            values.extend(key_values);
            values.extend(after_values);
            let count = db.execute(
                &format!(
                    "UPDATE {} SET {} WHERE {key_sql} AND {after_sql}",
                    quote(&change.table),
                    old.keys()
                        .map(|n| format!("{} = ?", quote(n)))
                        .collect::<Vec<_>>()
                        .join(",")
                ),
                params_from_iter(values),
            )?;
            if count != 1 {
                anyhow::bail!("rollback conflict: conditional update did not match");
            }
            let mut expected = current;
            expected.extend(old);
            anyhow::ensure!(
                current_row(db, change)? == Some(expected),
                "rollback update verification failed"
            );
        }
        (None, Some(after)) => {
            if current.is_none() {
                return Ok(());
            }
            if current.as_ref() != Some(after) {
                anyhow::bail!("rollback conflict: inserted row changed");
            }
            let (sql, values) = where_clause(after);
            let deleted = db.execute(
                &format!("DELETE FROM {} WHERE {sql}", quote(&change.table)),
                params_from_iter(values),
            )?;
            anyhow::ensure!(
                deleted == 1 && current_row(db, change)?.is_none(),
                "rollback delete verification failed"
            );
        }
        (Some(before), None) => {
            if current.as_ref() == Some(before) {
                return Ok(());
            }
            if current.is_some() {
                anyhow::bail!("rollback conflict: deleted identity was reused");
            }
            let inserted = db.execute(
                &format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    quote(&change.table),
                    before
                        .keys()
                        .map(|n| quote(n))
                        .collect::<Vec<_>>()
                        .join(","),
                    vec!["?"; before.len()].join(",")
                ),
                params_from_iter(before.values().map(Cell::sql)),
            )?;
            anyhow::ensure!(
                inserted == 1 && current_row(db, change)?.as_ref() == Some(before),
                "rollback insert verification failed"
            );
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn database(path: &Path) -> Connection {
        let db = Connection::open(path).unwrap();
        db.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, model_provider TEXT, title TEXT, payload BLOB); INSERT INTO threads VALUES('t','old','original',X'0001ff');").unwrap();
        db
    }
    #[test]
    fn conditional_rollback_preserves_unrelated_concurrent_column_and_blobs() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.db");
        let mut db = database(&path);
        let mut journal = SyncJournal::new(temp.path()).unwrap();
        let tx = db.transaction().unwrap();
        let before = Snapshot::capture(&tx).unwrap();
        tx.execute("UPDATE threads SET model_provider='new'", [])
            .unwrap();
        journal.commit(tx, before, &path).unwrap();
        db.execute("UPDATE threads SET title='concurrent'", [])
            .unwrap();
        assert!(journal.rollback().is_empty());
        let row: (String, String, Vec<u8>) = db
            .query_row(
                "SELECT model_provider,title,payload FROM threads",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, ("old".into(), "concurrent".into(), vec![0, 1, 255]));
        assert_eq!(journal.outcomes()[0].remaining_rows, 0);
        assert!(journal.rollback().is_empty());
    }
    #[test]
    fn changed_owned_column_is_a_partial_failure_not_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.db");
        let mut db = database(&path);
        let mut journal = SyncJournal::new(temp.path()).unwrap();
        let tx = db.transaction().unwrap();
        let before = Snapshot::capture(&tx).unwrap();
        tx.execute("UPDATE threads SET model_provider='new'", [])
            .unwrap();
        journal.commit(tx, before, &path).unwrap();
        db.execute("UPDATE threads SET model_provider='concurrent'", [])
            .unwrap();
        assert!(!journal.rollback().is_empty());
        assert_eq!(
            db.query_row("SELECT model_provider FROM threads", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "concurrent"
        );
        assert_eq!(journal.outcomes()[0].remaining_rows, 1);
    }
    #[test]
    fn commit_intent_can_be_loaded_and_compensates_insert_delete_and_update() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.db");
        let mut db = database(&path);
        let mut journal = SyncJournal::new(temp.path()).unwrap();
        let tx = db.transaction().unwrap();
        let before = Snapshot::capture(&tx).unwrap();
        tx.execute("DELETE FROM threads WHERE id='t'", []).unwrap();
        tx.execute(
            "INSERT INTO threads VALUES('new','new','created',X'02')",
            [],
        )
        .unwrap();
        journal.commit(tx, before, &path).unwrap();
        let mut recovered: SyncJournal =
            serde_json::from_slice(&std::fs::read(journal.path()).unwrap()).unwrap();
        recovered.path = journal.path().to_path_buf();
        recovered.entries[0].state = "commit_intent".into();
        assert!(recovered.rollback().is_empty());
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM threads WHERE id='t' AND payload=X'0001ff'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM threads WHERE id='new'", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    #[test]
    fn ignored_rollback_changes_remain_pending_and_retry_after_the_trigger_is_removed() {
        for operation in ["INSERT", "DELETE"] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("state.db");
            let mut db = database(&path);
            let mut journal = SyncJournal::new(temp.path()).unwrap();
            let tx = db.transaction().unwrap();
            let before = Snapshot::capture(&tx).unwrap();
            if operation == "INSERT" {
                tx.execute("DELETE FROM threads", []).unwrap();
            } else {
                tx.execute("INSERT INTO threads(id) VALUES ('new')", [])
                    .unwrap();
            }
            journal.commit(tx, before, &path).unwrap();
            db.execute_batch(&format!(
                "CREATE TRIGGER stop_restore BEFORE {operation} ON threads BEGIN SELECT RAISE(IGNORE); END;"
            )).unwrap();
            assert!(!journal.rollback().is_empty());
            assert_eq!(journal.outcomes()[0].remaining_rows, 1);
            db.execute_batch("DROP TRIGGER stop_restore").unwrap();
            assert!(journal.rollback().is_empty());
            assert_eq!(journal.outcomes()[0].remaining_rows, 0);
            assert_eq!(
                db.query_row("SELECT group_concat(id) FROM threads", [], |r| r
                    .get::<_, String>(0))
                    .unwrap(),
                "t"
            );
        }
    }

    #[test]
    fn global_file_rollback_refuses_concurrent_changes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.json");
        let mut journal = SyncJournal::new(temp.path()).unwrap();
        std::fs::write(&path, b"old").unwrap();
        journal.prepare_file(&path, Some(b"old"), b"new").unwrap();
        std::fs::write(&path, b"other").unwrap();
        assert!(!journal.rollback().is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"other");
    }
    #[cfg(unix)]
    #[test]
    fn file_journal_accepts_canonical_home_alias_and_keeps_recovery_images_private() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let alias = temp.path().join("alias");
        symlink(&home, &alias).unwrap();
        let backup = home.join("backup");
        crate::backup::private_directory(&backup, true).unwrap();
        let path = alias.join(".codex-global-state.json");
        std::fs::write(&path, b"before").unwrap();
        let mut journal = SyncJournal::new(&backup).unwrap();
        journal
            .prepare_file(&path, Some(b"before"), b"after")
            .unwrap();
        std::fs::write(&path, b"after").unwrap();
        assert_eq!(
            std::fs::metadata(journal.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(backup.join("recovery-file-0.before"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let mut loaded = SyncJournal::load_for_recovery(journal.path(), &home, &[]).unwrap();
        assert!(loaded.rollback().is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"before");
    }
}
