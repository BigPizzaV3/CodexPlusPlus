use super::{Checkpoint, FileState, Observation, UsageEvent};
use crate::usage_history::structured::segments::rollout_id;
use anyhow::{Result, ensure};
use chrono::NaiveDate;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::time::Duration;
use std::{
    collections::{BTreeSet, HashSet},
    io::ErrorKind,
    path::{Path, PathBuf},
};

const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

fn checked_version(db: &Connection) -> Result<i64> {
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        matches!(version, 0..=4),
        "unsupported Token snapshot version {version}"
    );
    if version == 0 {
        let nonempty: bool =
            db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master)", [], |row| {
                row.get(0)
            })?;
        ensure!(!nonempty, "unversioned Token snapshot is not empty");
    }
    Ok(version)
}

pub(super) struct Store {
    pub(super) db: Connection,
}

impl Store {
    pub(super) fn open(path: &Path) -> Result<Self> {
        if path.try_exists()? {
            // 读写连接关闭时可能回写 WAL，即使没有执行任何 SQL 写入。
            let probe = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            probe.busy_timeout(BUSY_TIMEOUT)?;
            checked_version(&probe)?;
        }
        let mut db = Connection::open(path)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        db.pragma_update(None, "foreign_keys", true)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = checked_version(&tx)?;
        if version == 0 {
            tx.execute_batch(
                "CREATE TABLE token_revision (
                    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                    revision INTEGER NOT NULL
                 ) STRICT;
                 INSERT INTO token_revision VALUES (1, 0);
                 CREATE TABLE token_sources (
                    id INTEGER PRIMARY KEY,
                    source BLOB NOT NULL UNIQUE,
                    revision INTEGER NOT NULL,
                    offset INTEGER NOT NULL,
                    generation INTEGER NOT NULL,
                    checkpoint BLOB NOT NULL
                 ) STRICT;
                 CREATE TABLE token_sessions (
                    id INTEGER PRIMARY KEY,
                    session TEXT NOT NULL UNIQUE
                 ) STRICT;
                 CREATE TABLE token_observations (
                    source_id INTEGER NOT NULL REFERENCES token_sources(id) ON DELETE CASCADE,
                    revision INTEGER NOT NULL,
                    position INTEGER NOT NULL,
                    session_id INTEGER NOT NULL REFERENCES token_sessions(id),
                    event_id BLOB NOT NULL,
                    original_id BLOB NOT NULL,
                    payload BLOB NOT NULL,
                    PRIMARY KEY (source_id, position)
                 ) WITHOUT ROWID, STRICT;
                 CREATE INDEX token_observation_sessions ON token_observations (session_id);
                 CREATE TRIGGER token_remove_orphan_session AFTER DELETE ON token_observations
                 BEGIN
                    DELETE FROM token_sessions WHERE id = OLD.session_id
                        AND NOT EXISTS (
                            SELECT 1 FROM token_observations WHERE session_id = OLD.session_id
                        );
                 END;
                 PRAGMA user_version = 1;",
            )?;
        }
        if version < 2 {
            // 原始身份、物理位置和可选回执载荷保持 v1 格式；
            // 独立列用于选择范围，不把原始观察误当作已归并的消费。
            tx.execute_batch(
                "ALTER TABLE token_observations ADD COLUMN day TEXT NOT NULL DEFAULT '';
                 ALTER TABLE token_observations ADD COLUMN model TEXT NOT NULL DEFAULT '';
                 ALTER TABLE token_observations ADD COLUMN provider TEXT NOT NULL DEFAULT '';
                 ALTER TABLE token_observations ADD COLUMN provider_source TEXT;
                 ALTER TABLE token_observations ADD COLUMN role TEXT NOT NULL DEFAULT '';
                 ALTER TABLE token_observations ADD COLUMN input_tokens INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE token_observations ADD COLUMN cached_input_tokens INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE token_observations ADD COLUMN output_tokens INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE token_observations ADD COLUMN total_tokens INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE token_observations ADD COLUMN reasoning_output_tokens INTEGER;
                 ALTER TABLE token_observations ADD COLUMN cached_known INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE token_observations ADD COLUMN count_uncertain INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE token_observations ADD COLUMN count_incomplete INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE token_observations ADD COLUMN count_pending INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE token_observations ADD COLUMN rollout_ordinal INTEGER;
                 UPDATE token_observations SET
                    day = json_extract(CAST(payload AS TEXT), '$.date'),
                    model = json_extract(CAST(payload AS TEXT), '$.model'),
                    provider = json_extract(CAST(payload AS TEXT), '$.provider'),
                    provider_source = json_extract(CAST(payload AS TEXT), '$.provider_source'),
                    role = json_extract(CAST(payload AS TEXT), '$.role'),
                    input_tokens = json_extract(CAST(payload AS TEXT), '$.delta.i'),
                    cached_input_tokens = json_extract(CAST(payload AS TEXT), '$.delta.c'),
                    output_tokens = json_extract(CAST(payload AS TEXT), '$.delta.o'),
                    total_tokens = json_extract(CAST(payload AS TEXT), '$.delta.t'),
                    reasoning_output_tokens = json_extract(CAST(payload AS TEXT), '$.delta.r'),
                    cached_known = json_extract(CAST(payload AS TEXT), '$.delta.k'),
                    count_uncertain = json_extract(CAST(payload AS TEXT), '$.count_uncertain'),
                    count_incomplete = json_extract(CAST(payload AS TEXT), '$.count_incomplete'),
                    count_pending = json_extract(CAST(payload AS TEXT), '$.count_pending'),
                    rollout_ordinal = json_extract(CAST(payload AS TEXT), '$.rollout_position[0]');
                 CREATE INDEX token_observation_days ON token_observations (day, session_id);
                 PRAGMA user_version = 2;",
            )?;
        }
        if version < 4 {
            // 将原生终态的类型持久化，范围查询无需反复解析载荷。
            tx.execute_batch(
                "ALTER TABLE token_observations ADD COLUMN is_terminal INTEGER NOT NULL DEFAULT 0
                    CHECK (is_terminal IN (0, 1));",
            )?;
            if version == 3 {
                tx.execute(
                    "UPDATE token_observations SET is_terminal = 1
                     WHERE json_type(CAST(payload AS TEXT), '$.terminal_response') = 'text'",
                    [],
                )?;
            }
            // 旧读取器无法识别独立终态，不能把新观察当作累计记录读取。
            tx.pragma_update(None, "user_version", 4)?;
        }
        tx.commit()?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        Ok(Self { db })
    }

    pub(super) fn save(
        &mut self,
        source: &[u8],
        expected_revision: Option<i64>,
        state: &FileState,
    ) -> Result<i64> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let revision = Self::stage(&tx, source, expected_revision, state)?;
        tx.commit()?;
        Ok(revision)
    }

    pub(super) fn stage(
        tx: &Transaction<'_>,
        source: &[u8],
        expected_revision: Option<i64>,
        state: &FileState,
    ) -> Result<i64> {
        ensure!(!state.skipping, "cannot checkpoint within a skipped line");
        let (offset, checkpoint) = Checkpoint::capture(state);
        let previous: Option<(i64, u64, u64)> = tx
            .query_row(
                "SELECT revision, offset, generation FROM token_sources WHERE source = ?1",
                [source],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        ensure!(
            previous.map(|row| row.0) == expected_revision,
            "Token source changed before commit"
        );
        let replace = previous.is_some_and(|row| row.2 != state.source_generation);
        let committed_offset = previous.filter(|_| !replace).map_or(0, |row| row.1);
        ensure!(
            offset >= committed_offset,
            "Token source offset moved backwards"
        );
        let revision = tx.query_row(
            "UPDATE token_revision SET revision = revision + 1 RETURNING revision",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        let source_id = tx.query_row(
            "INSERT INTO token_sources (source, revision, offset, generation, checkpoint)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (source) DO UPDATE SET revision = excluded.revision,
                offset = excluded.offset, generation = excluded.generation,
                checkpoint = excluded.checkpoint
             RETURNING id",
            params![
                source,
                revision,
                offset,
                state.source_generation,
                serde_json::to_vec(&checkpoint)?
            ],
            |row| row.get::<_, i64>(0),
        )?;
        if replace {
            tx.execute(
                "DELETE FROM token_observations WHERE source_id = ?1",
                [source_id],
            )?;
        }
        {
            let mut add_session =
                tx.prepare("INSERT OR IGNORE INTO token_sessions (session) VALUES (?1)")?;
            let mut insert = tx.prepare(
                "INSERT INTO token_observations (
                    source_id, revision, position, session_id, event_id, original_id, payload,
                    day, model, provider, provider_source, role, input_tokens, cached_input_tokens,
                    output_tokens, total_tokens, reasoning_output_tokens, cached_known,
                    count_uncertain, count_incomplete, count_pending, rollout_ordinal, is_terminal
                 )
                 SELECT ?1, ?2, ?3, id, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                    ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23
                 FROM token_sessions WHERE session = ?4",
            )?;
            // 观察按原文件位置追加，旧日志即使没有 ordinal 也能区分两条同 ID 的记录。
            let first = state
                .events
                .partition_point(|event| event.source_end <= committed_offset);
            for event in &state.events[first..] {
                add_session.execute([&event.session])?;
                insert.execute(params![
                    source_id,
                    revision,
                    event.source_end,
                    event.session,
                    event.id.as_slice(),
                    event.original_id.as_slice(),
                    serde_json::to_vec(&Observation::capture(event))?,
                    event.date.to_string(),
                    event.model,
                    event.provider,
                    event.provider_source,
                    event.role,
                    event.delta.input_tokens,
                    event.delta.cached_input_tokens,
                    event.delta.output_tokens,
                    event.delta.total_tokens,
                    event.delta.reasoning_output_tokens,
                    event.delta.cached_known,
                    event.count_uncertain,
                    event.count_incomplete,
                    event.count_pending,
                    event.rollout_position.map(|position| position.0),
                    event.terminal_response.is_some(),
                ])?;
            }
        }
        Ok(revision)
    }

    pub(super) fn checkpoint(&self, source: &[u8]) -> Result<Option<(i64, FileState)>> {
        let row: Option<(i64, u64, u64, Vec<u8>)> = self
            .db
            .query_row(
                "SELECT revision, offset, generation, checkpoint FROM token_sources WHERE source = ?1",
                [source],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        row.map(|(revision, offset, generation, payload)| {
            Ok((
                revision,
                serde_json::from_slice::<Checkpoint>(&payload)?.restore(offset, generation),
            ))
        })
        .transpose()
    }

    pub(super) fn source_paths(&self) -> Result<Vec<PathBuf>> {
        let mut stmt = self.db.prepare("SELECT source FROM token_sources")?;
        let mut rows = stmt.query([])?;
        let mut paths = Vec::new();
        while let Some(row) = rows.next()? {
            // 非 UTF-8 路径仍按普通扫描读取，不改变已经存储的键格式。
            if let Ok(path) = std::str::from_utf8(row.get_ref(0)?.as_blob()?) {
                paths.push(PathBuf::from(path));
            }
        }
        Ok(paths)
    }

    pub(super) fn relocate_source(
        &mut self,
        old: &Path,
        new: &Path,
        expected_revision: i64,
    ) -> Result<i64> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let revision = tx.query_row(
            "UPDATE token_revision SET revision = revision + 1 RETURNING revision",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        ensure!(
            tx.execute(
                "UPDATE token_sources SET source = ?1, revision = ?2
                 WHERE source = ?3 AND revision = ?4",
                params![
                    new.as_os_str().as_encoded_bytes(),
                    revision,
                    old.as_os_str().as_encoded_bytes(),
                    expected_revision
                ],
            )? == 1,
            "Token source changed before relocation"
        );
        tx.commit()?;
        Ok(revision)
    }

    #[cfg(test)]
    pub(super) fn observations(&self, source: &[u8]) -> Result<Vec<UsageEvent>> {
        self.read_observations(source, None, None)
    }

    fn read_observations(
        &self,
        source: &[u8],
        from: Option<NaiveDate>,
        to: Option<NaiveDate>,
    ) -> Result<Vec<UsageEvent>> {
        let before = from
            .and_then(|day| day.pred_opt())
            .map(|day| day.to_string());
        let after = to.and_then(|day| day.succ_opt()).map(|day| day.to_string());
        let mut stmt = self.db.prepare(
            "SELECT o.event_id, s.session, o.payload, o.original_id, o.position FROM token_observations o
             JOIN token_sources t ON t.id = o.source_id
             JOIN token_sessions s ON s.id = o.session_id
             WHERE t.source = ?1 AND (?4 IS NULL OR o.day >= ?4)
                 AND (?5 IS NULL OR o.day <= ?5)
                 AND (((?2 IS NULL OR o.day >= ?2) AND (?3 IS NULL OR o.day <= ?3))
                    OR o.is_terminal = 1)
             ORDER BY o.position",
        )?;
        let mut rows = stmt.query(params![
            source,
            from.map(|day| day.to_string()),
            to.map(|day| day.to_string()),
            before,
            after
        ])?;
        let mut observations = Vec::new();
        while let Some(row) = rows.next()? {
            let id = row.get_ref(0)?.as_blob()?.try_into()?;
            let observation: Observation = serde_json::from_slice(row.get_ref(2)?.as_blob()?)?;
            let original_id = row.get_ref(3)?.as_blob()?.try_into()?;
            observations.push(observation.into_event(id, original_id, row.get(1)?, row.get(4)?)?);
        }
        Ok(observations)
    }

    pub(super) fn projection_source(
        &self,
        source: &[u8],
        days: (NaiveDate, Option<NaiveDate>),
        remaining_events: usize,
        remaining_terminal_receipts: usize,
    ) -> Result<Option<(i64, FileState)>> {
        let read = self.db.unchecked_transaction()?;
        let Some((revision, mut state)) = self.checkpoint(source)? else {
            return Ok(None);
        };
        let day = days.0.to_string();
        let to = days.1.map(|day| day.to_string());
        // 两分钟配对窗口可跨本地零点；相邻日期的回执仅作证明，不计入查询日。
        let before = days.0.pred_opt().map(|day| day.to_string());
        let after = days
            .1
            .and_then(|day| day.succ_opt())
            .map(|day| day.to_string());
        let (count, receipts): (usize, usize) = self.db.query_row(
            "SELECT COUNT(*) - COALESCE(SUM(o.is_terminal), 0),
                    COALESCE(SUM(o.is_terminal), 0)
             FROM token_observations o
             JOIN token_sources t ON t.id = o.source_id
             WHERE t.source = ?1 AND (?4 IS NULL OR o.day >= ?4)
                 AND (?5 IS NULL OR o.day <= ?5)
                 AND ((o.day >= ?2 AND (?3 IS NULL OR o.day <= ?3))
                    OR o.is_terminal = 1)",
            params![source, day, to, before, after],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if count > remaining_events || receipts > remaining_terminal_receipts {
            return Ok(None);
        }
        state.events = self.read_observations(source, Some(days.0), days.1)?;
        state.terminal_receipt_count = receipts;
        // 逐日跨越保留边界时，持久观察的旧累计水位仍参与分段前缀解析。
        let expired: Option<Vec<u8>> = self
            .db
            .query_row(
                "SELECT o.payload FROM token_observations o
                 JOIN token_sources t ON t.id = o.source_id
                 WHERE t.source = ?1 AND o.day < ?2 AND o.rollout_ordinal IS NOT NULL
                 AND o.is_terminal = 0
                 ORDER BY o.rollout_ordinal DESC, o.position DESC LIMIT 1",
                params![source, day],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(payload) = expired {
            let observation: Observation = serde_json::from_slice(&payload)?;
            if let Some(position) = observation.rollout_position
                && state
                    .expired_count
                    .is_none_or(|(previous, _)| position > previous)
            {
                state.expired_count = Some((position, observation.total.0));
            }
        }
        read.commit()?;
        Ok(Some((revision, state)))
    }

    pub(super) fn retained_archives(
        &self,
        home: &Path,
        present: &HashSet<PathBuf>,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<(BTreeSet<PathBuf>, usize)> {
        let root = home.join("archived_sessions");
        let prefix = root.join("_");
        let prefix = prefix
            .as_os_str()
            .as_encoded_bytes()
            .strip_suffix(b"_")
            .unwrap();
        let mut statement = self.db.prepare(
            "SELECT source FROM token_sources
             WHERE substr(source, 1, ?1) = ?2 AND id IN (
                 SELECT source_id FROM token_observations WHERE day >= ?3 AND day <= ?4
             )",
        )?;
        let mut rows = statement.query(params![
            prefix.len(),
            prefix,
            from.to_string(),
            to.to_string()
        ])?;
        let mut result = BTreeSet::new();
        let mut unavailable = 0;
        let active_ids = present
            .iter()
            .filter_map(|path| rollout_id(path))
            .collect::<HashSet<_>>();
        let mut catalogs = None;
        while let Some(row) = rows.next()? {
            let source = row.get_ref(0)?.as_blob()?;
            let Ok(filename) = std::str::from_utf8(&source[prefix.len()..]) else {
                continue;
            };
            let path = root.join(filename);
            if path.parent() != Some(&root) || path.as_os_str().as_encoded_bytes() != source {
                continue;
            }
            let Some(id) = rollout_id(&path).filter(|id| !active_ids.contains(id)) else {
                continue;
            };
            match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
                Ok(_) => continue,
            }
            if catalogs.is_none() {
                let mut databases = Vec::new();
                for db_path in codex_plus_core::codex_sqlite::codex_session_db_paths_from_home(home)
                {
                    if !db_path.try_exists()? {
                        continue;
                    }
                    let db =
                        Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                    db.busy_timeout(BUSY_TIMEOUT)?;
                    if db
                        .prepare(
                            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='threads'",
                        )?
                        .exists([])?
                    {
                        databases.push(db);
                    }
                }
                catalogs = Some(databases);
            }
            // 原生目录仍明确登记同一归档时才使用已提交的观察；删除或任何已发现的副本优先。
            // 按原生目录优先顺序识别线程，已移回的线程不能被旧目录中的归档记录覆盖。
            let mut recorded: Option<String> = None;
            let id = id.to_string();
            for db in catalogs.as_ref().unwrap() {
                let mut lookup = db.prepare_cached(
                    "SELECT CASE WHEN archived = 1 THEN rollout_path END FROM threads WHERE id = ?1",
                )?;
                if let Some(archived_path) = lookup.query_row([&id], |r| r.get(0)).optional()? {
                    recorded = archived_path;
                    break;
                }
            }
            if recorded
                .as_deref()
                .and_then(|name| Path::new(name).file_name())
                == path.file_name()
            {
                if self.checkpoint(source)?.is_some_and(|(_, state)| {
                    state.stamp.is_some()
                        && !state.session.is_empty()
                        && !state.resume_pending
                        && !state.skipping
                        && !state.invalid_counts
                        && !state.identity_conflict
                        && !state.rollout_out_of_order
                        && state.issues == 0
                }) {
                    result.insert(path);
                } else {
                    unavailable += 1;
                }
            }
        }
        Ok((result, unavailable))
    }
}
