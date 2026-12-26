#[cfg(test)]
use super::UsageEvent;
use super::{Checkpoint, Counter, FileState, Observation};
use crate::usage_history::structured::append_guard::{AppendGuard, SAMPLE_BYTES};
use crate::usage_history::structured::segments::rollout_id;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Local, NaiveDate};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(super) mod archive;
pub(super) mod executions;
pub(super) mod observation_encoding;
pub(super) mod projection;
pub(super) mod replicas;

#[cfg(unix)]
fn encode_path(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(unix)]
fn decode_path(bytes: Vec<u8>) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(bytes).into())
}

#[cfg(windows)]
fn encode_path(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect()
}

#[cfg(windows)]
fn decode_path(bytes: Vec<u8>) -> Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let chunks = bytes.chunks_exact(2);
    ensure!(
        chunks.remainder().is_empty(),
        "invalid encoded Token source path"
    );
    let wide: Vec<_> = chunks
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    Ok(OsString::from_wide(&wide).into())
}

/// 一次文件盘点的结果。副本只能证明原件已核实的范围，仍需保留原有的逐来源核对。
pub(super) struct SourceInventory {
    pub(super) sealed: BTreeMap<PathBuf, super::SourceStamp>,
    pub(super) gaps: BTreeSet<PathBuf>,
    pub(super) growing: BTreeMap<PathBuf, u64>,
    pub(super) unchecked: BTreeMap<PathBuf, super::SourceStamp>,
    pub(super) scoped_prefixes: BTreeMap<PathBuf, (super::SourceStamp, bool)>,
    pub(super) has_copies: bool,
}

// 只复用已完整解码且无缺口的检查点。字节、偏移或磁盘身份改变都要重新校验。
// 缓存按字节计费，不限制可以入账的来源或记录数量；写者关闭时一起释放。
struct VerifiedCheckpoint {
    bytes: Box<[u8]>,
    offset: u64,
    stamp: super::SourceStamp,
}

const VERIFIED_BYTES: usize = 4 << 20;
const ENTRY_BYTES: usize = 2 * std::mem::size_of::<(i64, VerifiedCheckpoint)>();

pub(super) struct Store {
    pub(super) db: Connection,
    verified: HashMap<i64, VerifiedCheckpoint>,
    verified_bytes: usize,
    #[cfg(test)]
    pub(super) inventory_decodes: usize,
    pub(super) classification_rechecks: BTreeSet<String>,
    // Earliest resolved day changed by this writer since the historical overlay was built.
    pub(super) historical_dirty_from: NaiveDate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct Coverage {
    pub(in super::super) pending_sources: usize,
    pub(in super::super) issues: usize,
    pub(in super::super) maintenance_blocked: bool,
}

impl Store {
    pub(super) fn checked_version(db: &Connection) -> Result<i64> {
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(matches!(version, 0..=2), "unsupported usage index version {version}");
        let has_objects: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master)",
            [],
            |row| row.get(0),
        )?;
        if version > 0 || has_objects {
            let has_revision: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'token_revision')",
                [],
                |row| row.get(0),
            )?;
            ensure!(
                has_revision,
                "unrelated SQLite database at usage index path"
            );
        }
        Ok(version)
    }

    pub(super) fn open(mut db: Connection) -> Result<Self> {
        // journal_mode 会持久写入文件头，未知版本必须在切换 WAL 之前拒绝。
        Self::checked_version(&db)?;
        db.pragma_update(None, "foreign_keys", true)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        let compactable_metadata = executions::COMPACTABLE_METADATA;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // 获得写锁后再次核对，避免并发升级期间按旧格式迁移。
        let version = Self::checked_version(&tx)?;
        tx.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS token_revision (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                revision INTEGER NOT NULL,
                precise_from TEXT NOT NULL,
                updated_at INTEGER NOT NULL DEFAULT 0
             ) STRICT;
             INSERT OR IGNORE INTO token_revision (singleton, revision, precise_from) VALUES (1, 0, '');
             CREATE TABLE IF NOT EXISTS token_coverage (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                revision INTEGER NOT NULL,
                pending_sources INTEGER NOT NULL,
                issues INTEGER NOT NULL,
                maintenance_blocked INTEGER NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS token_attribution_coverage (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                revision INTEGER NOT NULL,
                blocked_sessions TEXT NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS token_sources (
                id INTEGER PRIMARY KEY,
                source BLOB NOT NULL UNIQUE,
                revision INTEGER NOT NULL,
                offset INTEGER NOT NULL,
                checkpoint BLOB NOT NULL,
                activity_truncated INTEGER NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS token_append_guards (
                source_id INTEGER PRIMARY KEY REFERENCES token_sources(id) ON DELETE CASCADE,
                revision INTEGER NOT NULL,
                offset INTEGER NOT NULL,
                digest BLOB NOT NULL CHECK(length(digest) = 32),
                version INTEGER NOT NULL DEFAULT 1 CHECK(version IN (1, 2))
             ) STRICT;
             CREATE TABLE IF NOT EXISTS token_sessions (
                id INTEGER PRIMARY KEY,
                session TEXT NOT NULL UNIQUE
             ) STRICT;
             CREATE TABLE IF NOT EXISTS token_observations (
                source_id INTEGER NOT NULL REFERENCES token_sources(id),
                revision INTEGER NOT NULL,
                position INTEGER NOT NULL,
                session_id INTEGER NOT NULL REFERENCES token_sessions(id),
                event_id BLOB NOT NULL,
                payload BLOB NOT NULL,
                is_terminal INTEGER NOT NULL DEFAULT 0 CHECK (is_terminal IN (0, 1)),
                PRIMARY KEY (source_id, revision, position)
             ) WITHOUT ROWID, STRICT;
             CREATE TABLE IF NOT EXISTS token_observation_encoding (
                source_id INTEGER PRIMARY KEY REFERENCES token_sources(id) ON DELETE CASCADE,
                revision INTEGER NOT NULL, position INTEGER NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS token_source_links (
                source_id INTEGER NOT NULL REFERENCES token_sources(id),
                link TEXT NOT NULL,
                PRIMARY KEY (source_id, link)
             ) WITHOUT ROWID, STRICT;
             CREATE INDEX IF NOT EXISTS token_link_sources ON token_source_links(link);
             CREATE TABLE IF NOT EXISTS token_linear_sources (
                source_id INTEGER PRIMARY KEY REFERENCES token_sources(id),
                revision INTEGER NOT NULL,
                cutoff TEXT NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS token_source_copies (
                source BLOB PRIMARY KEY,
                owner_id INTEGER NOT NULL REFERENCES token_sources(id) ON DELETE CASCADE,
                stamp BLOB NOT NULL
             ) WITHOUT ROWID, STRICT;
             CREATE INDEX IF NOT EXISTS token_copy_owner ON token_source_copies(owner_id);
             CREATE TABLE IF NOT EXISTS token_collisions (
                id BLOB PRIMARY KEY
             ) WITHOUT ROWID, STRICT;
             CREATE TABLE IF NOT EXISTS token_resolved (
                event_id BLOB PRIMARY KEY,
                session_id INTEGER NOT NULL REFERENCES token_sessions(id),
                timestamp_ms INTEGER NOT NULL,
                day TEXT NOT NULL,
                payload BLOB NOT NULL
             ) WITHOUT ROWID, STRICT;
             CREATE INDEX IF NOT EXISTS token_resolved_time ON token_resolved(timestamp_ms);
             CREATE INDEX IF NOT EXISTS token_resolved_session_time ON token_resolved(session_id, timestamp_ms);
             CREATE INDEX IF NOT EXISTS token_resolved_session_day ON token_resolved(session_id, day);
             CREATE INDEX IF NOT EXISTS token_resolved_count_gaps ON token_resolved(session_id, day)
                WHERE json_extract(CAST(payload AS TEXT), '$.count_incomplete') = 1
                   OR json_extract(CAST(payload AS TEXT), '$.delta.k') = 0;
             DROP INDEX IF EXISTS token_resolved_session;
             CREATE INDEX IF NOT EXISTS token_resolved_open_receipt
                ON token_resolved(session_id, day)
                WHERE json_type(CAST(payload AS TEXT), '$.terminal_response') = 'text';
             CREATE INDEX IF NOT EXISTS token_classified_time
                ON token_resolved(session_id, timestamp_ms)
                WHERE json_type(CAST(payload AS TEXT), '$.classification_origin') = 'object';
             CREATE TABLE IF NOT EXISTS token_days (
                session_id INTEGER NOT NULL REFERENCES token_sessions(id),
                day TEXT NOT NULL,
                groups BLOB NOT NULL,
                PRIMARY KEY (session_id, day)
             ) WITHOUT ROWID, STRICT;
             CREATE INDEX IF NOT EXISTS token_days_date ON token_days(day);
             CREATE TABLE IF NOT EXISTS token_activity (
                source_id INTEGER NOT NULL REFERENCES token_sources(id) ON DELETE CASCADE,
                session_id INTEGER NOT NULL REFERENCES token_sessions(id),
                call_id TEXT NOT NULL,
                timestamp_ms INTEGER NOT NULL,
                day TEXT NOT NULL,
                payload BLOB NOT NULL,
                PRIMARY KEY (source_id, session_id, call_id)
             ) WITHOUT ROWID, STRICT;
             CREATE INDEX IF NOT EXISTS token_activity_time ON token_activity(timestamp_ms);
             CREATE INDEX IF NOT EXISTS token_activity_call ON token_activity(session_id, call_id);
             CREATE TABLE IF NOT EXISTS execution_observations (
                source_id INTEGER NOT NULL REFERENCES token_sources(id) ON DELETE CASCADE,
                session_id INTEGER NOT NULL REFERENCES token_sessions(id),
                position INTEGER NOT NULL,
                timestamp_ms INTEGER NOT NULL,
                call_id TEXT NOT NULL,
                end INTEGER,
                is_output INTEGER NOT NULL,
                name TEXT,
                namespace TEXT,
                PRIMARY KEY (source_id, position)
             ) WITHOUT ROWID, STRICT;
             CREATE INDEX IF NOT EXISTS execution_by_time
                ON execution_observations (timestamp_ms, session_id, call_id) WHERE is_output = 0;
             CREATE INDEX IF NOT EXISTS execution_by_call
                ON execution_observations (session_id, call_id);
             CREATE INDEX IF NOT EXISTS execution_locator_expiry
                ON execution_observations (is_output, timestamp_ms) WHERE end IS NOT NULL;
             CREATE INDEX IF NOT EXISTS execution_output_time
                ON execution_observations (timestamp_ms) WHERE is_output = 1;
             CREATE INDEX IF NOT EXISTS execution_metadata_expiry
                ON execution_observations (timestamp_ms)
                WHERE is_output = 0 AND {compactable_metadata};
             CREATE TABLE IF NOT EXISTS execution_process (
                source_id INTEGER NOT NULL,
                position INTEGER NOT NULL,
                process TEXT NOT NULL,
                PRIMARY KEY(source_id, position),
                FOREIGN KEY(source_id, position)
                    REFERENCES execution_observations(source_id, position) ON DELETE CASCADE
             ) WITHOUT ROWID, STRICT;
             CREATE INDEX IF NOT EXISTS execution_process_by_id ON execution_process(process);
             CREATE TABLE IF NOT EXISTS execution_outcome (
                source_id INTEGER NOT NULL,
                position INTEGER NOT NULL,
                status TEXT NOT NULL,
                PRIMARY KEY(source_id, position),
                FOREIGN KEY(source_id, position)
                    REFERENCES execution_observations(source_id, position) ON DELETE CASCADE
             ) WITHOUT ROWID, STRICT;
             CREATE TABLE IF NOT EXISTS execution_daily (
                day TEXT NOT NULL,
                session_id INTEGER NOT NULL REFERENCES token_sessions(id),
                count INTEGER NOT NULL,
                skill INTEGER NOT NULL,
                mcp INTEGER NOT NULL,
                tool INTEGER NOT NULL,
                partial INTEGER NOT NULL,
                PRIMARY KEY(day, session_id)
             ) WITHOUT ROWID, STRICT;
             CREATE TABLE IF NOT EXISTS execution_coverage_start (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                started_at INTEGER
             ) STRICT;
             CREATE TABLE IF NOT EXISTS execution_evicted (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                through_day TEXT NOT NULL
             ) STRICT;
             INSERT OR IGNORE INTO execution_coverage_start
                SELECT 1, CASE WHEN EXISTS (SELECT 1 FROM token_sources)
                    THEN CAST(unixepoch('subsec') * 1000 AS INTEGER) END;",
        ))?;
        let has_guard_version: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('token_append_guards')
                WHERE name = 'version')",
            [],
            |row| row.get(0),
        )?;
        if !has_guard_version {
            tx.execute_batch(
                "ALTER TABLE token_append_guards
                    ADD COLUMN version INTEGER NOT NULL DEFAULT 1 CHECK(version IN (1, 2));",
            )?;
        }
        if version == 0 {
            // 已标记截断的旧来源需要重查活动，保留原检查点格式供旧版读取。
            tx.execute(
                "UPDATE token_sources SET checkpoint=CAST(json_remove(checkpoint,
                 '$.large_tools_checked') AS BLOB) WHERE activity_truncated AND offset > ?1
                 AND json_extract(checkpoint, '$.large_tools_checked') = 1",
                [super::super::LEGACY_LINE_LIMIT],
            )?;
        }
        if version < 2 {
            // 已使用旧持久索引的用户升级后保留原始回执和累计记录。
            let has_column: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('token_observations')
                    WHERE name = 'is_terminal')",
                [],
                |row| row.get(0),
            )?;
            if !has_column {
                tx.execute_batch(
                    "ALTER TABLE token_observations ADD COLUMN is_terminal INTEGER NOT NULL DEFAULT 0
                       CHECK (is_terminal IN (0, 1));
                     UPDATE token_observations SET is_terminal = 1
                       WHERE json_type(CAST(payload AS TEXT), '$.terminal_response') = 'text';",
                )?;
            }
            tx.execute_batch(
                "DROP INDEX IF EXISTS token_terminal_response_identity;
                 DROP INDEX IF EXISTS token_terminal_claim;",
            )?;
            tx.pragma_update(None, "user_version", 2)?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS token_terminal_response_identity
                ON token_observations(event_id) WHERE is_terminal = 1;
             CREATE INDEX IF NOT EXISTS token_terminal_claim
                ON token_observations(session_id,
                   json_extract(CAST(payload AS TEXT), '$.turn'),
                   CAST(payload AS TEXT) -> '$.total.i', CAST(payload AS TEXT) -> '$.total.o')
                WHERE is_terminal = 1;",
        )?;
        tx.commit()?;
        Ok(Self::from_initialized(db))
    }

    pub(super) fn from_initialized(db: Connection) -> Self {
        Self {
            db,
            verified: HashMap::new(),
            verified_bytes: 0,
            #[cfg(test)]
            inventory_decodes: 0,
            classification_rechecks: BTreeSet::new(),
            historical_dirty_from: NaiveDate::MAX,
        }
    }

    pub(super) fn record_scoped_coverage(
        &mut self,
        coverage: Coverage,
        invalidated_sources: &BTreeSet<PathBuf>,
        rechecking_sources: &BTreeSet<PathBuf>,
        publish_scope: bool,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        let affected_sessions = |sources: &BTreeSet<PathBuf>| -> Result<String> {
            if sources.is_empty() {
                return Ok("[]".to_owned());
            }
            let mut lookup = tx.prepare_cached("SELECT id FROM token_sources WHERE source=?1")?;
            let sources = sources
                .iter()
                .map(|path| {
                    lookup
                        .query_row([encode_path(path)], |row| row.get::<_, i64>(0))
                        .optional()
                })
                .collect::<rusqlite::Result<Vec<_>>>()?;
            // Both physical rollout aliases and canonical sessions participate in the closure.
            Ok(tx.query_row(
                "WITH RECURSIVE component(id,link) AS (
                    SELECT value,NULL FROM json_each(?1) WHERE value IS NOT NULL
                    UNION SELECT NULL,l.link FROM component c JOIN token_source_links l ON l.source_id=c.id
                    UNION SELECT l.source_id,NULL FROM component c JOIN token_source_links l ON l.link=c.link
                 )
                 SELECT json_group_array(s.id ORDER BY s.id) FROM component c
                 JOIN token_sessions s ON s.session=substr(c.link,3) WHERE c.link GLOB 's:*'",
                [serde_json::to_string(&sources)?],
                |row| row.get::<_, String>(0),
            )?)
        };
        let mut rechecks = if invalidated_sources.is_empty() {
            BTreeSet::new()
        } else {
            projection::retract_attribution(&tx, &affected_sessions(invalidated_sources)?)?
        };
        let retracted = !rechecks.is_empty();
        // 对未变更的旧前缀暂停新归属；只有回读实际改变计数或竞争关系时才撤回旧证明。
        let blocked = invalidated_sources
            .union(rechecking_sources)
            .cloned()
            .collect();
        let blocked = affected_sessions(&blocked)?;
        rechecks.extend(Self::unblocked_sessions(
            &tx,
            if publish_scope { &blocked } else { "[]" },
        )?);
        if publish_scope {
            tx.execute(
                "INSERT INTO token_attribution_coverage
                 SELECT 1,revision,?1 FROM token_revision WHERE singleton=1
                 ON CONFLICT(singleton) DO UPDATE SET revision=excluded.revision,
                    blocked_sessions=excluded.blocked_sessions
                 WHERE (revision,blocked_sessions) != (excluded.revision,excluded.blocked_sessions)",
                [blocked],
            )?;
        } else {
            // 未知来源只让覆盖状态变成待确认，不能撤回其他来源已提交的证据。
            tx.execute("DELETE FROM token_attribution_coverage", [])?;
        }
        Self::write_coverage(&tx, coverage)?;
        tx.commit()?;
        if retracted {
            self.historical_dirty_from = NaiveDate::MIN;
        }
        self.classification_rechecks.extend(rechecks);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn record_coverage(&mut self, coverage: Coverage) -> Result<()> {
        self.record_scoped_coverage(coverage, &BTreeSet::new(), &BTreeSet::new(), false)
    }

    fn unblocked_sessions(tx: &Connection, blocked: &str) -> Result<BTreeSet<String>> {
        let mut statement = tx.prepare_cached(
            "SELECT s.session FROM token_attribution_coverage a
             JOIN json_each(a.blocked_sessions) b JOIN token_sessions s ON s.id=b.value
             WHERE b.value NOT IN (SELECT value FROM json_each(?1))",
        )?;
        Ok(statement
            .query_map([blocked], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn write_coverage(tx: &Connection, coverage: Coverage) -> Result<()> {
        tx.execute(
            "INSERT INTO token_coverage
             SELECT 1, revision, ?1, ?2, ?3 FROM token_revision WHERE singleton = 1
             ON CONFLICT(singleton) DO UPDATE SET revision = excluded.revision,
                 pending_sources = excluded.pending_sources, issues = excluded.issues,
                 maintenance_blocked = excluded.maintenance_blocked
             WHERE (token_coverage.revision, token_coverage.pending_sources, token_coverage.issues,
                    token_coverage.maintenance_blocked) IS DISTINCT FROM
                   (excluded.revision, excluded.pending_sources, excluded.issues,
                    excluded.maintenance_blocked)",
            params![
                coverage.pending_sources,
                coverage.issues,
                coverage.maintenance_blocked
            ],
        )?;
        Ok(())
    }

    pub(super) fn expire_execution_locators(&mut self, now_ms: i64, batch: u32) -> Result<()> {
        let tx = self.db.transaction()?;
        let cutoff = now_ms - super::super::execution_observations::DETAIL_MS;
        let list_cutoff = now_ms - super::super::execution_observations::LIST_MS;
        tx.execute(
            "DELETE FROM execution_observations WHERE (source_id, position) IN (
                 SELECT source_id, position FROM execution_observations
                 WHERE timestamp_ms <= ?1 AND is_output = 1
                 ORDER BY timestamp_ms LIMIT ?2
             )",
            params![list_cutoff, batch],
        )?;
        tx.execute(
            "DELETE FROM execution_process WHERE (source_id, position) IN (
                SELECT source_id, position FROM execution_observations JOIN execution_process USING(source_id,position)
                WHERE timestamp_ms <= ?1 AND is_output = 0
                ORDER BY timestamp_ms LIMIT ?2
             )",
            params![list_cutoff, batch],
        )?;
        tx.execute(
            "UPDATE execution_observations SET end = NULL WHERE (source_id, position) IN (
                 SELECT source_id, position FROM execution_observations
                 WHERE end IS NOT NULL AND timestamp_ms <= ?1
                 ORDER BY timestamp_ms LIMIT ?2
             )",
            params![cutoff, batch],
        )?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn save(
        &mut self,
        source: &Path,
        expected_revision: Option<i64>,
        state: &FileState,
        replace: bool,
    ) -> Result<i64> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let revision = Self::stage(&tx, source, expected_revision, state, replace)?;
        tx.commit()?;
        Ok(revision)
    }

    pub(super) fn stage(
        tx: &Transaction<'_>,
        source: &Path,
        expected_revision: Option<i64>,
        state: &FileState,
        replace: bool,
    ) -> Result<i64> {
        ensure!(!state.skipping, "cannot checkpoint within a skipped line");
        let (offset, mut checkpoint) = Checkpoint::capture(state);
        let path = encode_path(source);
        let previous: Option<(i64, i64, u64)> = tx
            .query_row(
                "SELECT id, revision, offset FROM token_sources WHERE source = ?1",
                [&path],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        ensure!(
            previous.map(|row| row.1) == expected_revision,
            "Token source changed before commit"
        );
        if replace && let Some((id, _, _)) = previous {
            ensure!(
                !tx.prepare_cached(
                    "SELECT 1 FROM token_source_copies WHERE owner_id = ?1 LIMIT 1"
                )?
                .exists([id])?,
                "Token source was replaced while a verified copy still needs reconciliation"
            );
        }
        if !replace && let Some((_, _, old_offset)) = previous {
            ensure!(
                offset > old_offset || offset == old_offset && state.events.is_empty(),
                "Token source offset did not advance"
            );
            let (prior, cursors): (Option<String>, Option<String>) = tx.query_row(
                "SELECT json_extract(CAST(checkpoint AS TEXT), '$.expired_count'),
                        json_extract(CAST(checkpoint AS TEXT), '$.committed_cursors')
                 FROM token_sources WHERE source = ?1",
                [&path],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if let Some(prior) = prior {
                let prior: ((u64, u64, u64), super::Counter) = serde_json::from_str(&prior)?;
                if checkpoint
                    .expired_count
                    .as_ref()
                    .is_none_or(|(current, _)| prior.0 > *current)
                {
                    checkpoint.expired_count = Some(prior);
                }
            }
            if let Some(cursors) = cursors {
                for (session, older) in
                    serde_json::from_str::<BTreeMap<String, (String, Counter)>>(&cursors)?
                {
                    let current = checkpoint
                        .committed_cursors
                        .entry(session)
                        .or_insert_with(|| older.clone());
                    if older.0 > current.0 {
                        *current = older;
                    }
                }
            }
        }
        let revision = tx.query_row(
            "UPDATE token_revision SET revision = revision + 1,
                updated_at = max(updated_at + 1, ?1) RETURNING revision",
            [Local::now().timestamp_millis()],
            |row| row.get::<_, i64>(0),
        )?;
        let source_id = tx.query_row(
            "INSERT INTO token_sources (source, revision, offset, checkpoint, activity_truncated)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (source) DO UPDATE SET revision = excluded.revision, offset = excluded.offset,
                checkpoint = excluded.checkpoint, activity_truncated = excluded.activity_truncated
             RETURNING id",
            params![path, revision, offset, serde_json::to_vec(&checkpoint)?, state.activity_truncated],
            |row| row.get::<_, i64>(0),
        )?;
        // 与来源及其观测在同一事务发布。检查点 JSON 禁止未知字段，故用独立附表兼容旧客户端。
        if offset != 0
            && let Some(guard) = &state.append_guard
            && let Some((_, _, Some(id))) = state.stamp
            && let Some((digest, version)) = guard.digest(id, offset)
        {
            tx.execute(
                "INSERT OR REPLACE INTO token_append_guards (source_id, revision, offset, digest, version)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![source_id, revision, offset, digest.as_slice(), version],
            )?;
        } else if previous.is_some() {
            tx.execute("DELETE FROM token_append_guards WHERE source_id = ?1", [source_id])?;
        }
        if previous.is_none() {
            tx.execute("DELETE FROM token_source_copies WHERE source = ?1", [&path])?;
        }
        if replace {
            tx.execute(
                "DELETE FROM token_observations WHERE source_id = ?1",
                [source_id],
            )?;
            tx.execute(
                "DELETE FROM token_source_links WHERE source_id = ?1",
                [source_id],
            )?;
            tx.execute(
                "DELETE FROM token_activity WHERE source_id = ?1",
                [source_id],
            )?;
            tx.execute(
                "DELETE FROM execution_observations WHERE source_id = ?1",
                [source_id],
            )?;
        }
        {
            let mut insert = tx.prepare(
                "INSERT OR IGNORE INTO token_source_links (source_id, link) VALUES (?1, ?2)",
            )?;
            for link in projection::links(source, state, true) {
                insert.execute(params![source_id, link])?;
            }
        }
        {
            let mut add_session =
                tx.prepare("INSERT OR IGNORE INTO token_sessions (session) VALUES (?1)")?;
            let mut insert = tx.prepare(
                "INSERT INTO token_observations
                    (source_id, revision, position, session_id, event_id, payload, is_terminal)
                 SELECT ?1, ?2, ?3, id, ?5, ?6, ?7 FROM token_sessions WHERE session = ?4",
            )?;
            for (index, event) in state.events.iter().enumerate() {
                add_session.execute([&event.session])?;
                insert.execute(params![
                    source_id,
                    revision,
                    index,
                    event.session,
                    event.id.as_slice(),
                    serde_json::to_vec(&Observation::capture(event))?,
                    event.terminal_response.is_some(),
                ])?;
            }
        }
        Self::write_activity(tx, source_id, state, false)?;
        Ok(revision)
    }

    fn write_activity(
        tx: &Connection,
        source_id: i64,
        state: &FileState,
        repair: bool,
    ) -> Result<()> {
        if state.identity_conflict {
            return Ok(());
        }
        let mut add_session =
            tx.prepare("INSERT OR IGNORE INTO token_sessions (session) VALUES (?1)")?;
        let mut activity = tx.prepare(
            "INSERT INTO token_activity
             SELECT ?1, id, ?3, ?4, ?5, ?6 FROM token_sessions WHERE session = ?2
             ON CONFLICT(source_id, session_id, call_id) DO UPDATE SET
                timestamp_ms = excluded.timestamp_ms, day = excluded.day, payload = excluded.payload",
        )?;
        for tool in &state.tools {
            add_session.execute([&tool.call.session])?;
            activity.execute(params![
                source_id,
                tool.call.session,
                tool.id,
                DateTime::parse_from_rfc3339(&tool.call.timestamp)?.timestamp_millis(),
                tool.date.to_string(),
                serde_json::to_vec(&serde_json::json!({
                    "conversationKey":tool.call.session,
                    "timestamp":tool.call.timestamp,
                    "call":tool.call.payload,
                    "output":tool.output,
                }))?,
            ])?;
        }
        if let Some(batch) = &state.executions
            && !batch.rows.is_empty()
        {
            add_session.execute([&state.session])?;
            let conflict = if repair {
                " ON CONFLICT(source_id,position) DO NOTHING"
            } else {
                ""
            };
            let mut insert = tx.prepare(&format!(
                "INSERT INTO execution_observations
                 SELECT ?1,id,?3,?4,?5,?6,?7,?8,?9 FROM token_sessions WHERE session=?2{conflict}",
            ))?;
            let mut process = tx.prepare(&format!(
                "INSERT INTO execution_process VALUES(?1,?2,?3){conflict}"
            ))?;
            let mut outcome =
                tx.prepare("INSERT OR IGNORE INTO execution_outcome VALUES(?1,?2,?3)")?;
            for row in &batch.rows {
                insert.execute(params![
                    source_id,
                    state.session,
                    row.position,
                    row.timestamp_ms,
                    row.call_id,
                    row.end,
                    row.is_output,
                    row.name,
                    row.namespace,
                ])?;
                if let Some(key) = &row.process {
                    process.execute(params![source_id, row.position, key])?;
                }
                if let Some(status) = row.outcome {
                    outcome.execute(params![source_id, row.position, status])?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn repair_tool_batch(
        &mut self,
        source: &Path,
        revision: i64,
        replay: &FileState,
        complete: bool,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        let id: i64 = tx
            .query_row(
                "SELECT id FROM token_sources WHERE source=? AND revision=?",
                params![encode_path(source), revision],
                |row| row.get(0),
            )
            .context("source changed during tool repair")?;
        Self::write_activity(&tx, id, replay, true)?;
        if complete {
            tx.execute(
                "UPDATE token_sources SET activity_truncated=?2, checkpoint=CAST(json_set(CAST(checkpoint AS TEXT),
                 '$.large_tools_checked',json('true'),'$.activity_truncated',json(?3),
                 '$.calls',json(?4),'$.exec_skills',json(?5),'$.exec_polls',json(?6)) AS BLOB) WHERE id=?1",
                params![id, replay.activity_truncated, serde_json::to_string(&replay.activity_truncated)?,
                    serde_json::to_string(&replay.calls)?, serde_json::to_string(&replay.exec_skills)?,
                    serde_json::to_string(&replay.exec_polls)?],
            )?;
        }
        tx.execute(
            "UPDATE token_revision SET revision=revision+1,updated_at=max(updated_at+1,?1)",
            [Local::now().timestamp_millis()],
        )?;
        tx.commit()?;
        Ok(())
    }

    // 仅写者读取附表。存量无护栏断点缺少样本时保持不启用护栏（沿用原有增量续读），直到自然替换或重建时安装 v2 护栏。
    pub(super) fn writer_checkpoint(&self, source: &Path) -> Result<(Option<i64>, FileState)> {
        let (revision, mut state) = match self.checkpoint(source)? {
            Some((revision, state)) => (Some(revision), state),
            None => (None, FileState::default()),
        };
        if source.extension().is_some_and(|ext| ext == "jsonl") {
            state.append_guard = match revision {
                Some(revision) if state.offset != 0 => self
                    .append_digest(source, revision, state.offset)?
                    .map(|(digest, version)| Box::new(AppendGuard::restore(digest, version))),
                _ => Some(Box::default()),
            };
        }
        Ok((revision, state))
    }

    // 旧客户端续写导致版本或偏移变化后，不能沿用旧样本。
    pub(super) fn append_digest(
        &self,
        source: &Path,
        revision: i64,
        offset: u64,
    ) -> Result<Option<([u8; 32], u8)>> {
        let row: Option<(Vec<u8>, i64)> = self
            .db
            .prepare_cached(
                "SELECT g.digest, g.version FROM token_append_guards g JOIN token_sources s ON s.id = g.source_id
                    AND s.revision = g.revision AND s.offset = g.offset
                 WHERE s.source = ?1 AND s.revision = ?2 AND s.offset = ?3",
            )?
            .query_row(params![encode_path(source), revision, offset], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        row.map(|(bytes, version)| {
            let digest: [u8; 32] = bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid rollout digest"))?;
            let version = u8::try_from(version)
                .ok()
                .filter(|v| matches!(v, 1 | 2))
                .ok_or_else(|| anyhow::anyhow!("invalid rollout guard version {version}"))?;
            Ok((digest, version))
        })
        .transpose()
    }

    pub(super) fn checkpoint(&self, source: &Path) -> Result<Option<(i64, FileState)>> {
        let row: Option<(i64, u64, Vec<u8>)> = self
            .db
            .query_row(
                "SELECT revision, offset, checkpoint FROM token_sources WHERE source = ?1",
                [encode_path(source)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        row.map(|(revision, offset, payload)| {
            Ok((
                revision,
                serde_json::from_slice::<Checkpoint>(&payload)?.restore(offset),
            ))
        })
        .transpose()
    }

    pub(super) fn missing_sources(
        &mut self,
        home: &Path,
        discovered: &[PathBuf],
        limit: usize,
    ) -> Result<(VecDeque<(PathBuf, i64)>, bool)> {
        let present: HashSet<_> = discovered.iter().map(PathBuf::as_path).collect();
        self.remove_missing_copies(&present)?;
        let mut missing = VecDeque::new();
        let mut retained = Vec::new();
        let mut more = false;
        {
            let mut statement = self
                .db
                .prepare("SELECT source, revision FROM token_sources ORDER BY id")?;
            let mut rows = statement.query([])?;
            let mut native = None;
            while let Some(row) = rows.next()? {
                let source = decode_path(row.get(0)?)?;
                if present.contains(source.as_path()) {
                    continue;
                }
                let revision = row.get(1)?;
                if let Some(rollout) = rollout_id(&source)
                    && self.checkpoint(&source)?.is_some_and(|(_, state)| {
                        !state.session.is_empty()
                            && !state.resume_pending
                            && !state.skipping
                            && !state.identity_conflict
                            && !state.invalid_counts
                            && state.issues == 0
                            && (state.legacy_identity_prefix == 0 || state.legacy_tools_only)
                    })
                {
                    if native.is_none() {
                        native = Some(native_catalogs(home)?);
                    }
                    let id = rollout.to_string();
                    let mut exists = false;
                    for catalog in native.as_ref().unwrap() {
                        if catalog
                            .prepare_cached("SELECT 1 FROM threads WHERE id=?")?
                            .exists([&id])?
                        {
                            exists = true;
                            break;
                        }
                    }
                    if exists {
                        retained.push((source, revision, rollout));
                        continue;
                    }
                }
                if missing.len() == limit {
                    more = true;
                    break;
                }
                missing.push_back((source, revision));
            }
        }
        if retained.is_empty() {
            return Ok((missing, more));
        }
        let mut candidates: BTreeMap<_, Vec<&Path>> = retained
            .iter()
            .map(|&(_, _, rollout)| (rollout, Vec::new()))
            .collect();
        for path in discovered {
            if let Some(rollout) = rollout_id(path)
                && let Some(copies) = candidates.get_mut(&rollout)
            {
                copies.push(path);
            }
        }
        for (source, revision, rollout) in retained {
            // 原生会话仍存在时保留已提交的观测，只清理有完整副本的缺失路径。
            for candidate in &candidates[&rollout] {
                if self.retire_indexed_copy(&source, revision, candidate)? {
                    break;
                }
            }
        }
        Ok((missing, more))
    }

    pub(super) fn prioritize_queue(
        &self,
        growing: &BTreeMap<PathBuf, u64>,
        recent_since: Option<i64>,
        queue: &mut VecDeque<PathBuf>,
    ) -> Result<()> {
        let mut source_id = self
            .db
            .prepare_cached("SELECT id FROM token_sources WHERE source=?")?;
        let seeds: Vec<i64> = growing
            .keys()
            .map(|path| source_id.query_row([encode_path(path)], |r| r.get(0)))
            .collect::<rusqlite::Result<_>>()?;
        let recent: Vec<_> = match recent_since {
            Some(since) => self
                .recent_sessions(since)?
                .into_iter()
                .map(|(session, _)| session)
                .collect(),
            None => Vec::new(),
        };
        let mut statement = self.db.prepare_cached(
            "WITH RECURSIVE component(id,link) AS (
                 SELECT value,NULL FROM json_each(?1)
                 UNION SELECT NULL,'s:'||value FROM json_each(?2)
                 UNION SELECT NULL,l.link FROM component c JOIN token_source_links l ON l.source_id=c.id
                 UNION SELECT l.source_id,NULL FROM component c JOIN token_source_links l ON l.link=c.link
             )
             SELECT s.source FROM component c JOIN token_sources s ON s.id=c.id
             WHERE COALESCE(json_extract(CAST(s.checkpoint AS TEXT),'$.legacy_identity_prefix'),s.offset)>0",
        )?;
        let mut rows = statement.query([
            serde_json::to_string(&seeds)?,
            serde_json::to_string(&recent)?,
        ])?;
        let mut linked = HashSet::new();
        while let Some(row) = rows.next()? {
            linked.insert(decode_path(row.get(0)?)?);
        }
        let (new_tails, history): (VecDeque<_>, VecDeque<_>) = std::mem::take(queue)
            .into_iter()
            .partition(|path| growing.contains_key(path));
        let (mut linked, mut other): (VecDeque<_>, VecDeque<_>) =
            history.into_iter().partition(|path| linked.contains(path));
        *queue = new_tails;
        while !linked.is_empty() && !other.is_empty() {
            queue.extend(linked.pop_front());
            queue.extend(other.pop_front());
        }
        queue.extend(linked);
        queue.extend(other);
        Ok(())
    }

    pub(super) fn finish_identity_probe(&self, source: &Path, revision: i64) -> Result<()> {
        let changed = self.db.execute(
            "UPDATE token_sources SET checkpoint = CAST(json_set(CAST(checkpoint AS TEXT),
               '$.legacy_identity_prefix', 0, '$.large_tools_checked', json('true')) AS BLOB) WHERE source = ?1 AND revision = ?2",
            params![encode_path(source), revision],
        )?;
        anyhow::ensure!(changed == 1, "source changed during identity check");
        Ok(())
    }

    pub(super) fn sealed_queued_sources(&mut self, discovered: &[PathBuf]) -> Result<SourceInventory> {
        let present: HashSet<_> = discovered.iter().map(PathBuf::as_path).collect();
        let current = |source: &Path| -> Result<Option<super::SourceStamp>> {
            match FileState::source_stamp(source) {
                Ok(actual) => Ok(Some(actual)),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error.into()),
            }
        };
        let mut sealed = BTreeMap::new();
        let mut gaps = BTreeSet::new();
        let mut growing = BTreeMap::new();
        let mut unchecked = BTreeMap::new();
        let mut scoped_prefixes = BTreeMap::new();
        let mut owners = HashSet::new();
        let mut sources = self
            .db
            .prepare_cached("SELECT id, source, offset, checkpoint FROM token_sources")?;
        let mut rows = sources.query([])?;
        while let Some(row) = rows.next()? {
            let path = decode_path(row.get(1)?)?;
            if !present.contains(path.as_path()) {
                continue;
            }
            let id = row.get::<_, i64>(0)?;
            let offset = row.get::<_, u64>(2)?;
            let bytes = row.get_ref(3)?.as_blob()?;
            let compressed = path.extension().is_some_and(|ext| ext == "zst");
            if let Some(hit) = self.verified.get(&id)
                && hit.offset == offset
                && hit.bytes.as_ref() == bytes
                && (compressed || hit.stamp.0 == offset)
                && current(&path)? == Some(hit.stamp)
            {
                owners.insert(id);
                sealed.insert(path, hit.stamp);
                continue;
            }
            if let Some(previous) = self.verified.remove(&id) {
                self.verified_bytes -= previous.bytes.len() + ENTRY_BYTES;
            }
            // 不能只比较来源修订号，旧格式迁移或损坏可能原地修改检查点。
            #[cfg(test)]
            {
                self.inventory_decodes += 1;
            }
            let saved: Checkpoint = serde_json::from_slice(bytes)?;
            let Some(stamp @ (size, Some(_), Some(_))) = saved.stamp else {
                continue;
            };
            // 调度时先为增长源预留追加核对输入。旧库缺少样本时只扣实际读取量。
            let growth = |length: u64| (length - size).saturating_add(offset.min(SAMPLE_BYTES));
            let scoped_gap = !saved.session.is_empty()
                && saved.issues != 0
                && saved.issues == saved.malformed_token_counts;
            if super::recheck_prefix(
                offset,
                saved.legacy_identity_prefix,
                saved.large_tools_checked,
                saved.activity_truncated,
            ) != 0
            {
                let actual = current(&path)?;
                if actual == Some(stamp)
                    && !saved.session.is_empty()
                    && !saved.resume_pending
                    && !saved.skipping
                    && !saved.identity_conflict
                    && saved.issues == saved.malformed_token_counts
                    && (!saved.invalid_counts || scoped_gap)
                    && (size == offset || path.extension().is_some_and(|ext| ext == "zst"))
                {
                    scoped_prefixes.insert(
                        path.clone(),
                        (stamp, saved.legacy_identity_prefix != Some(0)),
                    );
                    if scoped_gap {
                        gaps.insert(path.clone());
                    }
                }
                if path.extension().is_some_and(|ext| ext == "jsonl") {
                    if let Some((length, _, identity)) = actual
                        && length > size
                        && identity == stamp.2
                    {
                        growing.insert(path.clone(), growth(length));
                    }
                    unchecked.insert(path, stamp);
                }
                continue;
            }
            if saved.resume_pending
                || saved.skipping
                || saved.identity_conflict
                || (saved.issues != 0 || saved.invalid_counts) && !scoped_gap
                || !compressed && size != offset
            {
                continue;
            }
            let actual = current(&path)?;
            if actual != Some(stamp) {
                if !saved.invalid_counts
                    && path.extension().is_some_and(|ext| ext == "jsonl")
                    && stamp.2.is_some()
                    && let Some((length, _, id)) = actual
                    && length > size
                    && id == stamp.2
                {
                    growing.insert(path, growth(length));
                }
                continue;
            }
            if scoped_gap {
                gaps.insert(path.clone());
            } else {
                owners.insert(id);
                let charge = bytes.len() + ENTRY_BYTES;
                if charge <= VERIFIED_BYTES - self.verified_bytes {
                    self.verified_bytes += charge;
                    self.verified.insert(id, VerifiedCheckpoint {
                        bytes: bytes.into(),
                        offset,
                        stamp,
                    });
                }
            }
            sealed.insert(path, stamp);
        }
        let mut has_copies = false;
        // A verified replica only covers the bytes certified for its unchanged owner.
        let mut copies = self
            .db
            .prepare_cached("SELECT source, owner_id, stamp FROM token_source_copies")?;
        let mut rows = copies.query([])?;
        while let Some(row) = rows.next()? {
            if owners.contains(&row.get::<_, i64>(1)?) {
                let path = decode_path(row.get(0)?)?;
                let stamp = serde_json::from_slice(row.get_ref(2)?.as_blob()?)?;
                if present.contains(path.as_path()) && current(&path)? == Some(stamp) {
                    has_copies = true;
                    sealed.insert(path, stamp);
                }
            }
        }
        // 来源移走或失去有效断点后归还占用，常驻写者不能永久缓存已消失的来源。
        let used = &mut self.verified_bytes;
        self.verified.retain(|id, entry| {
            if owners.contains(id) {
                return true;
            }
            *used -= entry.bytes.len() + ENTRY_BYTES;
            false
        });
        Ok(SourceInventory { sealed, gaps, growing, unchecked, scoped_prefixes, has_copies })
    }

    pub(super) fn relocate_source(
        &mut self,
        old: &Path,
        expected_revision: i64,
        new: &Path,
    ) -> Result<bool> {
        if old.file_name() != new.file_name() || self.checkpoint(new)?.is_some() {
            return Ok(false);
        }
        let Some((revision, state)) = self.checkpoint(old)? else {
            return Ok(false);
        };
        if revision != expected_revision {
            return Ok(false);
        }
        let Some(stamp @ (_, Some(_), Some(_))) = state.stamp else {
            return Ok(false);
        };
        match std::fs::symlink_metadata(old) {
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        // 文件名保留物理 rollout 标识；句柄身份、长度和写入时间均须匹配。
        if FileState::source_stamp(new)? != stamp {
            return Ok(false);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE token_sources SET source = ?1 WHERE source = ?2 AND revision = ?3
             AND NOT EXISTS (SELECT 1 FROM token_sources WHERE source = ?1)",
            params![encode_path(new), encode_path(old), revision],
        )?;
        if changed == 1 {
            tx.execute(
                "DELETE FROM token_source_copies WHERE source = ?1",
                [encode_path(new)],
            )?;
            // 内容与计数未变，但必须让旧路径上的异步回读判定过期。
            tx.execute(
                "UPDATE token_revision SET revision = revision + 1,
                    updated_at = max(updated_at + 1, ?1)",
                [Local::now().timestamp_millis()],
            )?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    #[cfg(test)]
    pub(super) fn observations(&self, source: &Path) -> Result<Vec<UsageEvent>> {
        let mut stmt = self.db.prepare(
            "SELECT o.event_id, s.session, o.payload FROM token_observations o
             JOIN token_sources t ON t.id = o.source_id
             JOIN token_sessions s ON s.id = o.session_id
             WHERE t.source = ?1 ORDER BY o.revision, o.position",
        )?;
        let mut rows = stmt.query([encode_path(source)])?;
        let mut observations = Vec::new();
        while let Some(row) = rows.next()? {
            let id = row.get_ref(0)?.as_blob()?.try_into()?;
            let observation: Observation = serde_json::from_slice(row.get_ref(2)?.as_blob()?)?;
            observations.push(observation.into_event(id, row.get(1)?)?);
        }
        Ok(observations)
    }
}

fn native_catalogs(home: &Path) -> Result<Vec<Connection>> {
    let mut catalogs = Vec::new();
    for path in codex_plus_core::codex_sqlite::codex_session_db_paths_from_home(home) {
        if !path.try_exists()? {
            continue;
        }
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if db
            .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='threads'")?
            .exists([])?
        {
            catalogs.push(db);
        }
    }
    Ok(catalogs)
}
