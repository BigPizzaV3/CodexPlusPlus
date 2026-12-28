//! 手动删除按物理库保存备份，只有已提交的库才加入撤销令牌。
use super::*;
use crate::{provider_sync, rollout};
use anyhow::{Context, ensure};
use codex_plus_core::codex_sqlite::{
    codex_thread_history_db_path_from_home, session_db_paths_for_selection,
    writable_session_db_paths_for_candidates,
};
use codex_plus_core::session_retention_guard::GuardDeferReason;
use std::time::Duration;

const WRITER_BUSY_MESSAGE: &str =
    "Codex 还在使用这个会话，未删除。请在 Codex 里删除，或退出 Codex 后再试";

pub(super) fn delete(
    adapter: &SQLiteStorageAdapter,
    session: &SessionRef,
    paths: &[PathBuf],
    selected_db: Option<&Path>,
    allow_index_fallback: bool,
) -> DeleteResult {
    let id = normalize_codex_thread_id(&session.session_id);
    let home = adapter.codex_home.as_deref();
    let mut progress = Progress::default();
    let outcome = (|| -> anyhow::Result<()> {
        if session.host_id.is_some() {
            session.require_local_delete()?;
        }
        let recovery_home = adapter
            .codex_home
            .clone()
            .unwrap_or_else(|| rollout::home_for_db(&adapter.db_path));
        // 直接打开原生库的调用方也要在同一把维护锁下检查中断日志。
        let managed = home.is_some()
            || !writable_session_db_paths_for_candidates(&recovery_home, paths).is_empty();
        let _guard = managed
            .then(|| session_mutation_guard(&recovery_home))
            .transpose()?;
        provider_sync::ensure_no_pending_recovery(&recovery_home)?;
        let mut writers = adapter.writer_locks()?;
        writers.lock_thread(&id)?;
        let mut targets = paths.to_vec();
        let mut references = adapter.allowed_db_paths.clone();
        if let Some(home) = home {
            let discovered = session_db_paths_for_selection(home)?;
            let writable = writable_session_db_paths_for_candidates(home, &discovered);
            // 显式提供的旧格式存储仍受支持，自动发现的非受管副本只参与归属检查。
            let unmanaged = discovered
                .iter()
                .filter(|path| !writable.contains(path))
                .map(|path| canonical_or_raw(path))
                .collect::<HashSet<_>>();
            targets.retain(|path| !unmanaged.contains(&canonical_or_raw(path)));
            if selected_db.is_none()
                && contains_session(unmanaged.iter(), &id)?
                && contains_session(targets.iter(), &id)?
            {
                anyhow::bail!("会话在受管库和只读副本中同时存在，请刷新列表后指定数据库来源。");
            }
            references.extend(discovered);
        }
        ensure!(
            (paths.is_empty() || !targets.is_empty())
                && selected_db.is_none_or(|selected| targets.iter().any(|path| path == selected)),
            "no writable session database"
        );
        references.sort();
        references.dedup();
        let mut sidebar = Map::new();
        adapter.add_thread_sidebar_backups(&mut sidebar, &id)?;
        let batch = Batch {
            adapter,
            id: &id,
            targets: &targets,
            references: &references,
            sidebar: &sidebar,
        };
        let has_thread_copy = targets.len() > 1 && batch.verify_copy_paths()?;
        // 先锁定并试删原生历史，写锁、触发器或行数校验失败时，主记录和正文仍可供重试。
        let history_path = home.map(codex_thread_history_db_path_from_home);
        let mut history_db = match &history_path {
            Some(path) if path.try_exists()? => Some(open_database(path)?),
            _ => None,
        };
        let history = match (&history_path, &mut history_db) {
            (Some(path), Some(db)) => batch.stage_history(path, db)?,
            _ => None,
        };
        for path in &targets {
            if let Err(error) = batch.delete_database(path, session, has_thread_copy, &mut progress)
            {
                progress.failures.push(error.to_string());
            }
        }
        let fallback = progress.tokens.is_empty()
            && progress.failures.is_empty()
            && allow_index_fallback
            && home.is_some()
            && (sidebar.contains_key("__session_index")
                || validate_sidebar_restore_shape(&sidebar["__sidebar"])?);
        if fallback {
            batch.backup_fallback(&mut progress)?;
        }
        if progress.tokens.is_empty() && !fallback {
            if progress.failures.is_empty() {
                if !adapter.db_path.exists() {
                    anyhow::bail!("{}", adapter.database_not_found_message());
                }
                anyhow::bail!("Thread not found in local storage");
            }
            return Ok(());
        }
        if let Some((tx, token)) = history
            && progress.failures.is_empty()
        {
            tx.commit()?;
            progress.paths.push(
                adapter
                    .backup_store
                    .path_for(&token)
                    .to_string_lossy()
                    .into_owned(),
            );
            progress.tokens.push(token);
            progress.fallback_changed = true;
        }
        // 同一文件可能由多个受管库登记。等所有主库尝试结束后，复核还有没有存活引用。
        for file in &progress.files {
            match batch.remove_file(file) {
                Ok(()) => progress.fallback_changed = true,
                Err(error) => progress.failures.push(error.to_string()),
            }
        }
        if let Some(home) = home
            && progress.failures.is_empty()
        {
            crate::session_index_repair::forget_thread(home, &id, &progress.files)?;
            provider_sync::remove_backed_up_index_entries(
                home,
                &id,
                sidebar.get("__session_index"),
            )?;
            progress.fallback_changed |= sidebar.contains_key("__session_index");
            let track_sidebar = fallback && !progress.fallback_changed;
            let had_tombstone =
                track_sidebar && provider_sync::load_thread_tombstones(home).contains(&id);
            let result = provider_sync::remove_backed_up_sidebar_references(
                home,
                &id,
                &sidebar["__sidebar"],
            );
            if track_sidebar {
                // 仅剩目录时，写入墓碑后也可能在某个目录库中途失败。
                progress.fallback_changed = result.is_ok()
                    || (!had_tombstone
                        && provider_sync::load_thread_tombstones(home).contains(&id))
                    || provider_sync::snapshot_thread_sidebar_references(home, &id)
                        .is_ok_and(|current| current != sidebar["__sidebar"]);
            }
            result?;
        }
        Ok(())
    })();
    if let Err(error) = outcome {
        // 写锁在改动任何数据之前取得，这里失败说明会话完好无损。
        if let Some(GuardDeferReason::WriterLockBusy(_)) = error.downcast_ref() {
            let mut busy = failed(&id, WRITER_BUSY_MESSAGE.into());
            busy.status = DeleteStatus::WriterBusy;
            return busy;
        }
        progress.failures.push(error.to_string());
    }
    progress.result(&id)
}

fn contains_session<'a>(
    paths: impl IntoIterator<Item = &'a PathBuf>,
    id: &str,
) -> anyhow::Result<bool> {
    let local_id = format!("local:{id}");
    for path in paths {
        if !path.try_exists()? {
            continue;
        }
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        for (table, column) in [
            ("threads", "id"),
            ("sessions", "id"),
            ("automation_runs", "thread_id"),
            ("inbox_items", "thread_id"),
        ] {
            if has_table(&db, table)?
                && db.query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {column} IN (?1, ?2))"),
                    [id, &local_id],
                    |row| row.get::<_, bool>(0),
                )?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn open_database(path: &Path) -> anyhow::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_secs(2))?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    Ok(db)
}

#[derive(Default)]
struct Progress {
    tokens: Vec<String>,
    fallback_token: Option<String>,
    fallback_changed: bool,
    paths: Vec<String>,
    files: Vec<Value>,
    failures: Vec<String>,
}

impl Progress {
    fn result(mut self, id: &str) -> DeleteResult {
        if self.fallback_changed {
            self.tokens.extend(self.fallback_token);
        }
        let count = self.tokens.len();
        let mut result = failed(id, self.failures.join("；"));
        if count > 0 {
            result.undo_token = if count == 1 {
                self.tokens.pop()
            } else {
                Some(json!(self.tokens).to_string())
            };
            if self.failures.is_empty() {
                result.status = DeleteStatus::LocalDeleted;
                result.message = if count == 1 {
                    "已从本地存储删除".into()
                } else {
                    format!("已从 {count} 个本地存储删除")
                };
            } else {
                result.status = DeleteStatus::Partial;
                result.message = format!(
                    "已从 {count} 个本地存储删除；删除未完成：{}",
                    result.message
                );
            }
        }
        if self.paths.len() == 1 {
            result.backup_path = self.paths.first().cloned();
        }
        if self.paths.len() > 1 || (!self.paths.is_empty() && !self.failures.is_empty()) {
            result.message = format!("{}；备份：{}", result.message, self.paths.join("、"));
        }
        result
    }
}

struct Batch<'a> {
    adapter: &'a SQLiteStorageAdapter,
    id: &'a str,
    targets: &'a [PathBuf],
    references: &'a [PathBuf],
    sidebar: &'a Map<String, Value>,
}

impl Batch<'_> {
    // 在第一份主库提交之前检查所有同 ID 副本，避免发现另一份误指正文时已删除部分副本。
    fn verify_copy_paths(&self) -> anyhow::Result<bool> {
        let mut sources = Vec::new();
        let mut has_thread = false;
        for path in self.targets {
            if !path.try_exists()? {
                continue;
            }
            let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            if !has_columns(&db, "threads", &["id", "rollout_path"])? {
                continue;
            }
            let raw: Option<String> = db
                .query_row(
                    "SELECT COALESCE(rollout_path, '') FROM threads WHERE id = ?1",
                    [self.id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(raw) = raw {
                has_thread = true;
                sources.extend(self.rollout_sources(Some(&raw))?);
            }
        }
        if !sources.is_empty() {
            self.verify_references(None, &sources, self.targets)?;
        }
        Ok(has_thread)
    }

    fn stage_history<'db>(
        &self,
        path: &Path,
        db: &'db mut Connection,
    ) -> anyhow::Result<Option<(rusqlite::Transaction<'db>, String)>> {
        let kind = SchemaKind::NativeHistory;
        let tables = snapshot(db, kind, self.id)?;
        if tables
            .values()
            .all(|rows| rows.as_array().is_none_or(Vec::is_empty))
        {
            return Ok(None);
        }
        let tx = db.transaction_with_behavior(TransactionBehavior::Exclusive)?;
        tx.pragma_update(None, "defer_foreign_keys", "ON")?;
        ensure!(
            snapshot(&tx, kind, self.id)? == tables,
            "native history changed"
        );
        delete_rows(&tx, kind, self.id, &tables)?;
        // turn 与 item 可能互相引用。把延期到 COMMIT 的外键错误也提前暴露给主库。
        let broken: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |row| row.get(0),
        )?;
        ensure!(!broken, "native history foreign key conflict");
        let token = self
            .adapter
            .backup_store
            .write_backup(self.id, path, Value::Object(tables))?;
        Ok(Some((tx, token)))
    }

    fn delete_database(
        &self,
        path: &Path,
        session: &SessionRef,
        has_thread_copy: bool,
        progress: &mut Progress,
    ) -> anyhow::Result<()> {
        if !path.try_exists()? {
            return Ok(());
        }
        let mut db = open_database(path)?;
        let kind = match schema_kind(&db)? {
            Some(kind) => kind,
            None if has_columns(&db, "inbox_items", &["thread_id"])? => {
                SchemaKind::CodexAutomationRuns
            }
            None => anyhow::bail!("Unsupported local storage schema"),
        };
        let id = if kind == SchemaKind::GenericSessions {
            &session.session_id
        } else {
            self.id
        };
        let mut tables = snapshot(&db, kind, id)?;
        if tables
            .values()
            .all(|rows| rows.as_array().is_none_or(Vec::is_empty))
        {
            return Ok(());
        }
        let mut sources = Vec::new();
        if kind != SchemaKind::GenericSessions {
            let thread = tables.get("threads").and_then(|rows| rows.get(0));
            if let Some(thread) = thread {
                sources = self
                    .rollout_sources(Some(thread["rollout_path"].as_str().unwrap_or_default()))?;
            } else if !has_thread_copy && progress.files.is_empty() {
                // 仅余自动化/收件箱时也可能有唯一正文；有登记的主记录时只用它指定的分片。
                sources = self.rollout_sources(None)?;
            }
            self.verify_references(Some((&db, path)), &sources, self.targets)?;
            sources.retain(|source| {
                !progress.files.iter().any(|file| {
                    file["path"]
                        .as_str()
                        .is_some_and(|p| Path::new(p) == source.path)
                })
            });
        }
        if progress.tokens.is_empty() && progress.fallback_token.is_none() {
            tables.extend(self.sidebar.clone());
        }
        let store = &self.adapter.backup_store;
        let (token, files) = self.backup_with_files(id, path, &tables, &sources)?;
        progress
            .paths
            .push(store.path_for(&token).to_string_lossy().into_owned());
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = snapshot(&tx, kind, id)?;
        ensure!(
            current
                .iter()
                .eq(tables.iter().filter(|(key, _)| !key.starts_with("__"))),
            "session changed after backup"
        );
        if kind != SchemaKind::GenericSessions {
            self.verify_references(Some((&tx, path)), &sources, self.targets)?;
        }
        for file in &files {
            store.source_file_unchanged(file)?;
        }
        delete_rows(&tx, kind, id, &current)?;
        tx.commit()?;
        progress.tokens.push(token);
        progress.fallback_changed = true;
        progress.files.extend(files);
        Ok(())
    }

    fn backup_with_files(
        &self,
        id: &str,
        path: &Path,
        tables: &Map<String, Value>,
        sources: &[BackupFileSource],
    ) -> anyhow::Result<(String, Vec<Value>)> {
        let store = &self.adapter.backup_store;
        let (token, files) =
            store.write_backup_with_files(id, path, Value::Object(tables.clone()), sources)?;
        verify_backup_file_owners(
            store,
            self.adapter.codex_home.as_deref(),
            &token,
            id,
            tables,
            &files,
        )?;
        Ok((token, files))
    }

    fn backup_fallback(&self, progress: &mut Progress) -> anyhow::Result<()> {
        let sources = self.rollout_sources(None)?;
        if !sources.is_empty() {
            self.verify_references(None, &sources, &[])?;
        }
        let store = &self.adapter.backup_store;
        let (token, files) = self.backup_with_files(
            self.id,
            self.targets.first().unwrap_or(&self.adapter.db_path),
            self.sidebar,
            &sources,
        )?;
        progress
            .paths
            .push(store.path_for(&token).to_string_lossy().into_owned());
        progress.fallback_token = Some(token);
        progress.files.extend(files);
        Ok(())
    }

    fn rollout_sources(&self, raw: Option<&str>) -> anyhow::Result<Vec<BackupFileSource>> {
        let home = self.adapter.codex_home.as_deref();
        let mut path = rollout::recorded_path(home, raw.unwrap_or_default())
            .context("rollout backup unreadable")?;
        if path.is_none()
            && let Some(home) = home
        {
            path = rollout::discover(home, self.id, raw.map(Path::new))?;
        }
        let Some(path) = path else {
            return Ok(Vec::new());
        };
        rollout::verify_recorded(&path, self.id)?;
        Ok(vec![BackupFileSource {
            path,
            original_path: raw.unwrap_or_default().to_owned(),
        }])
    }

    fn verify_references(
        &self,
        current: Option<(&Connection, &Path)>,
        sources: &[BackupFileSource],
        pending: &[PathBuf],
    ) -> anyhow::Result<()> {
        let home = self.adapter.codex_home.as_deref();
        let mut registered = Vec::new();
        for other in self.references {
            if current.is_some_and(|(_, path)| other == path) || !other.try_exists()? {
                continue;
            }
            let other_db = Connection::open_with_flags(other, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            other_db.busy_timeout(Duration::from_millis(500))?;
            if !has_columns(&other_db, "threads", &["id", "rollout_path"])? {
                continue;
            }
            registered.extend(self.other_owners(&other_db, pending.contains(other), sources)?);
        }
        let db = current.map(|(db, _)| db);
        if let Some(dependent) = find_history_base_dependent(
            db,
            home,
            self.id,
            sources,
            DeleteIntent::Manual,
            registered,
        )? {
            let who = db
                .map(|db| dependent_display(db, &dependent))
                .unwrap_or(dependent);
            anyhow::bail!(
                "forked history still references it (referenced by {who})；请先删除该会话，再删除本会话"
            );
        }
        Ok(())
    }

    fn other_owners(
        &self,
        db: &Connection,
        allow_copy: bool,
        sources: &[BackupFileSource],
    ) -> anyhow::Result<Vec<(String, PathBuf)>> {
        let mut owners = Vec::new();
        let mut stmt = db.prepare("SELECT id, COALESCE(rollout_path, '') FROM threads")?;
        for row in stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (id, raw) = row?;
            if allow_copy && id == self.id {
                continue;
            }
            if let Some(other) = manual_reference_path(
                self.adapter.codex_home.as_deref(),
                &id,
                &raw,
                self.id,
                sources,
            )? {
                owners.push((id, other));
            }
        }
        Ok(owners)
    }

    fn remove_file(&self, file: &Value) -> anyhow::Result<()> {
        let path = Path::new(file["path"].as_str().context("missing rollout path")?);
        let source = BackupFileSource {
            path: path.to_owned(),
            original_path: file["source_path"].as_str().unwrap_or_default().to_owned(),
        };
        self.verify_references(None, &[source], &[])?;
        self.adapter.backup_store.source_file_unchanged(file)?;
        fs::remove_file(path)?;
        Ok(())
    }
}

fn other_tables(kind: SchemaKind) -> &'static [(&'static str, &'static str)] {
    match kind {
        SchemaKind::GenericSessions => &[("messages", "session_id = ?1"), ("sessions", "id = ?1")],
        SchemaKind::CodexThreads | SchemaKind::CodexAutomationRuns => &[
            ("inbox_items", "thread_id = ?1"),
            ("automation_runs", "thread_id = ?1"),
        ],
        SchemaKind::NativeHistory => &[
            ("thread_items", "thread_id = ?1"),
            ("thread_turns", "thread_id = ?1"),
        ],
    }
}

fn snapshot(db: &Connection, kind: SchemaKind, id: &str) -> anyhow::Result<Map<String, Value>> {
    let mut tables = if kind == SchemaKind::CodexThreads {
        codex_thread_backup_rows(db, id, DeleteIntent::Manual)?
    } else {
        Map::new()
    };
    for &(table, clause) in other_tables(kind) {
        backup_related_rows(db, &mut tables, table, clause, &[&id])?;
    }
    if kind == SchemaKind::GenericSessions
        && tables["sessions"].as_array().is_none_or(Vec::is_empty)
    {
        tables.clear();
    }
    Ok(tables)
}

fn delete_rows(
    db: &Connection,
    kind: SchemaKind,
    id: &str,
    tables: &Map<String, Value>,
) -> anyhow::Result<()> {
    let before: usize = db.query_row("SELECT total_changes()", [], |row| row.get(0))?;
    for &(table, clause) in other_tables(kind) {
        if let Some(rows) = tables.get(table).and_then(Value::as_array) {
            let changed = db.execute(&format!("DELETE FROM {table} WHERE {clause}"), [id])?;
            ensure!(changed == rows.len(), "{table} delete conflict");
        }
    }
    if kind == SchemaKind::CodexThreads && tables["threads"].get(0).is_some() {
        delete_codex_thread_related_rows(db, id, Some(tables))?;
        let row = tables["threads"][0]
            .as_object()
            .context("missing thread row")?;
        let conditions = row
            .keys()
            .map(|column| format!("\"{}\" COLLATE BINARY IS ?", column.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" AND ");
        let changed = db.execute(
            &format!("DELETE FROM threads WHERE {conditions}"),
            rusqlite::params_from_iter(row.values().map(json_to_sql_value)),
        )?;
        ensure!(changed == 1, "thread delete conflict");
    }
    let expected: usize = tables
        .values()
        .filter_map(Value::as_array)
        .map(Vec::len)
        .sum();
    let after: usize = db.query_row("SELECT total_changes()", [], |row| row.get(0))?;
    ensure!(
        after - before == expected,
        "unexpected SQLite delete side effects"
    );
    Ok(())
}
