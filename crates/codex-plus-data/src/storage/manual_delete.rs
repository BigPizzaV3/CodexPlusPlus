//! 手动删除按物理库保存备份，只有已提交的库才加入撤销令牌。
use super::*;
use crate::{provider_sync, rollout};
use anyhow::{Context, ensure};
use codex_plus_core::codex_sqlite::{
    codex_thread_history_db_path_from_home, session_db_paths_for_selection,
    writable_session_db_paths_from_home,
};
use std::time::Duration;

pub(super) fn delete(
    adapter: &SQLiteStorageAdapter,
    session: &SessionRef,
    paths: &[PathBuf],
    allow_index_fallback: bool,
) -> DeleteResult {
    let id = normalize_codex_thread_id(&session.session_id);
    let home = adapter.codex_home.as_deref();
    let mut progress = Progress::default();
    let outcome = (|| -> anyhow::Result<()> {
        if session.host_id.is_some() {
            session.require_local_delete()?;
        }
        let _guard = home.map(session_mutation_guard).transpose()?;
        let mut targets = paths.to_vec();
        let mut references = adapter.allowed_db_paths.clone();
        if let Some(home) = home {
            let discovered = session_db_paths_for_selection(home)?;
            let writable = writable_session_db_paths_from_home(home);
            // 显式提供的旧格式存储仍受支持，自动发现的非受管副本只参与归属检查。
            let unmanaged = discovered
                .iter()
                .filter(|path| !writable.contains(path))
                .map(|path| canonical_or_raw(path))
                .collect::<HashSet<_>>();
            targets.retain(|path| !unmanaged.contains(&canonical_or_raw(path)));
            references.extend(discovered);
        }
        ensure!(
            paths.is_empty() || !targets.is_empty(),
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
        if targets.len() > 1 {
            batch.verify_copy_paths()?;
        }
        for path in &targets {
            if let Err(error) = batch.delete_database(path, session, false, &mut progress) {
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
            let history = codex_thread_history_db_path_from_home(home);
            if let Err(error) = batch.delete_database(&history, session, true, &mut progress) {
                progress.failures.push(error.to_string());
            }
            crate::session_index_repair::forget_thread(home, &id, &progress.files)?;
            if !progress.failures.is_empty() {
                return Ok(());
            }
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
        progress.failures.push(error.to_string());
    }
    progress.result(&id)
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
    fn verify_copy_paths(&self) -> anyhow::Result<()> {
        let mut sources = Vec::new();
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
                sources.extend(self.rollout_sources(Some(&raw))?);
            }
        }
        if !sources.is_empty() {
            self.verify_references(None, &sources, self.targets)?;
        }
        Ok(())
    }

    fn delete_database(
        &self,
        path: &Path,
        session: &SessionRef,
        history: bool,
        progress: &mut Progress,
    ) -> anyhow::Result<()> {
        if !path.try_exists()? {
            return Ok(());
        }
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        let kind = if history {
            SchemaKind::NativeHistory
        } else {
            schema_kind(&db)?.context("Unsupported local storage schema")?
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
        if kind == SchemaKind::CodexThreads {
            let raw = tables["threads"][0]["rollout_path"]
                .as_str()
                .unwrap_or_default();
            sources = self.rollout_sources(Some(raw))?;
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
        let (token, files) =
            store.write_backup_with_files(id, path, Value::Object(tables.clone()), &sources)?;
        progress
            .paths
            .push(store.path_for(&token).to_string_lossy().into_owned());
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if history {
            tx.pragma_update(None, "defer_foreign_keys", "ON")?;
        }
        let current = snapshot(&tx, kind, id)?;
        ensure!(
            current
                .iter()
                .eq(tables.iter().filter(|(key, _)| !key.starts_with("__"))),
            "session changed after backup"
        );
        if kind == SchemaKind::CodexThreads {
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

    fn backup_fallback(&self, progress: &mut Progress) -> anyhow::Result<()> {
        let sources = self.rollout_sources(None)?;
        if !sources.is_empty() {
            self.verify_references(None, &sources, &[])?;
        }
        let store = &self.adapter.backup_store;
        let (token, files) = store.write_backup_with_files(
            self.id,
            self.targets.first().unwrap_or(&self.adapter.db_path),
            Value::Object(self.sidebar.clone()),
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
            registered.extend(self.other_owners(&other_db, pending.contains(other))?);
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
    ) -> anyhow::Result<Vec<(String, PathBuf)>> {
        let mut owners = Vec::new();
        let mut stmt =
            db.prepare("SELECT id, rollout_path FROM threads WHERE rollout_path IS NOT NULL")?;
        for row in stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (id, raw) = row?;
            if allow_copy && id == self.id {
                continue;
            }
            if let Some(other) = rollout::recorded_path(self.adapter.codex_home.as_deref(), &raw)? {
                owners.push((id, other));
            }
        }
        Ok(owners)
    }

    fn remove_file(&self, file: &Value) -> anyhow::Result<()> {
        let path = Path::new(file["path"].as_str().context("missing rollout path")?);
        let source = BackupFileSource {
            path: path.to_owned(),
            original_path: file["original_path"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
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
        SchemaKind::CodexAutomationRuns => &[
            ("inbox_items", "thread_id = ?1"),
            ("automation_runs", "thread_id = ?1"),
        ],
        SchemaKind::NativeHistory => &[
            ("thread_items", "thread_id = ?1"),
            ("thread_turns", "thread_id = ?1"),
        ],
        SchemaKind::CodexThreads => unreachable!(),
    }
}

fn snapshot(db: &Connection, kind: SchemaKind, id: &str) -> anyhow::Result<Map<String, Value>> {
    if kind == SchemaKind::CodexThreads {
        return codex_thread_backup_rows(db, id, DeleteIntent::Manual);
    }
    let mut tables = Map::new();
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
    if kind == SchemaKind::CodexThreads {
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
    } else {
        for &(table, clause) in other_tables(kind) {
            if let Some(rows) = tables.get(table).and_then(Value::as_array) {
                let changed = db.execute(&format!("DELETE FROM {table} WHERE {clause}"), [id])?;
                ensure!(changed == rows.len(), "{table} delete conflict");
            }
        }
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
