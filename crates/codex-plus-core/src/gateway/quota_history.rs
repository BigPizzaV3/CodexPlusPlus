//! Local, progressively downsampled observations from existing subscription refreshes.

use std::{path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::settings::RelayProfile;

use super::quota::{ProviderQuota, QuotaWindow};

const MINUTE_MS: u64 = 60 * 1000;
const DAY: u64 = 1440 * MINUTE_MS;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaObservation {
    pub window_minutes: Option<u64>,
    pub resets_at_ms: Option<u64>,
    pub observed_at_ms: u64,
    pub used_percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_reset_at_ms: Option<u64>,
}

fn database_path() -> std::path::PathBuf {
    crate::paths::default_app_state_dir().join("gateway-quota-history.sqlite3")
}

fn scope_parts(relay: &RelayProfile) -> Option<(String, String)> {
    if crate::official_login::member_uses_official_login_transport(relay) {
        return crate::native_auth::account_scope(&relay.auth_contents).map(|scope| ("official".into(), scope));
    }
    if let Some(kind) = super::accounts::relay_account_kind(relay) {
        let field = match kind.as_str() {
            "copilot" => "login",
            "grok" => "email",
            _ => return None,
        };
        let auth: serde_json::Value = serde_json::from_str(&relay.auth_contents).ok()?;
        let identity = auth.get(field)?.as_str()?.trim();
        return (!identity.is_empty()).then(|| (kind, identity.to_ascii_lowercase()));
    }
    super::coding_plan::plan_for_relay(relay)?;
    let secret = relay.api_key.trim();
    (!secret.is_empty()).then(|| (format!("api:{}", relay.base_url.trim()), secret.to_string()))
}

fn fingerprint(salt: &[u8], scope: &(String, String)) -> Vec<u8> {
    let mut digest = Sha256::new();
    for part in [salt, scope.0.as_bytes(), scope.1.as_bytes()] {
        digest.update((part.len() as u64).to_le_bytes());
        digest.update(part);
    }
    digest.finalize().to_vec()
}

fn salt(connection: &Connection) -> rusqlite::Result<Vec<u8>> {
    connection.query_row("SELECT salt FROM history_meta WHERE id = 1", [], |row| {
        row.get(0)
    })
}

fn writable(path: &Path) -> anyhow::Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_millis(250))?;
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS history_meta (id INTEGER PRIMARY KEY, salt BLOB NOT NULL);
         INSERT OR IGNORE INTO history_meta VALUES (1, randomblob(32));
         CREATE TABLE IF NOT EXISTS history_points (
           scope BLOB NOT NULL, minutes INTEGER NOT NULL, bucket INTEGER NOT NULL,
           observed INTEGER NOT NULL, reset INTEGER, used REAL NOT NULL,
           PRIMARY KEY (scope, minutes, bucket)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS history_card_resets (
           scope BLOB NOT NULL, at_ms INTEGER NOT NULL, PRIMARY KEY(scope, at_ms)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS history_compaction (
           scope BLOB PRIMARY KEY, day INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS history_retention ON history_points (observed);",
    )?;
    Ok(connection)
}

fn point(window: &QuotaWindow, updated_at: u64) -> Option<QuotaObservation> {
    let observed = window.observed_at_ms.unwrap_or(updated_at);
    if observed == 0
        || i64::try_from(observed).is_err()
        || window
            .window_minutes
            .is_some_and(|minutes| minutes == 0 || minutes > 525_600)
        || window
            .resets_at_ms
            .is_some_and(|reset| i64::try_from(reset).is_err() || reset <= observed)
        || !(0.0..=100.0).contains(&window.used_percent)
    {
        return None;
    }
    Some(QuotaObservation {
        window_minutes: window.window_minutes,
        resets_at_ms: window.resets_at_ms,
        observed_at_ms: observed,
        used_percent: window.used_percent,
        card_reset_at_ms: None,
    })
}

fn save_card(path: &Path, scope: &(String, String), at: u64) -> anyhow::Result<()> {
    let db = writable(path)?;
    let key = fingerprint(&salt(&db)?, scope);
    db.execute(
        "INSERT OR IGNORE INTO history_card_resets VALUES (?1,?2)",
        params![key, at],
    )?;
    Ok(())
}

pub(super) async fn record_card_reset(relay: &RelayProfile, at: u64) {
    let Some(scope) = scope_parts(relay) else {
        return;
    };
    // Bookkeeping failure must never turn a confirmed redemption into a retry.
    let _ = tokio::task::spawn_blocking(move || save_card(&database_path(), &scope, at)).await;
}

fn write(path: &Path, scope: &(String, String), quota: &ProviderQuota) -> anyhow::Result<()> {
    let mut connection = writable(path)?;
    let scope = fingerprint(&salt(&connection)?, scope);
    let transaction = connection.transaction()?;
    for observation in quota
        .windows
        .iter()
        .filter_map(|window| point(window, quota.updated_at_ms))
    {
        let observed = observation.observed_at_ms;
        let minutes = observation.window_minutes.unwrap_or(0);
        // Keep both sides of a reset even when they fall in one five-minute bucket.
        let base = observed / (5 * MINUTE_MS) * (5 * MINUTE_MS);
        let last = transaction
            .query_row(
                "SELECT bucket, observed, reset, used FROM history_points
             WHERE scope=?1 AND minutes=?2 AND bucket>=?3 ORDER BY bucket DESC LIMIT 1",
                params![scope, minutes, base],
                |row| {
                    Ok((
                        row.get::<_, u64>(0)?,
                        row.get::<_, u64>(1)?,
                        row.get::<_, Option<u64>>(2)?,
                        row.get::<_, f64>(3)?,
                    ))
                },
            )
            .optional()?;
        let bucket = match last {
            Some((_, at, _, _)) if at >= observed => continue,
            Some((_, at, reset, used))
                if reset.is_some_and(|end| end <= observed)
                    || used > observation.used_percent
                    || transaction.query_row(
                        "SELECT EXISTS(SELECT 1 FROM history_card_resets
                         WHERE scope=?1 AND at_ms>?2 AND at_ms<=?3)",
                        params![scope, at, observed],
                        |row| row.get::<_, bool>(0),
                    )? =>
            {
                observed
            }
            // A non-aligned key is the first reading after a refill. Keep it
            // intact even if usage resumes before the next five-minute tick.
            Some((key, ..)) if key != base => observed,
            Some((key, ..)) => key,
            None => base,
        };
        transaction.execute(
            "INSERT INTO history_points VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(scope, minutes, bucket) DO UPDATE SET
               observed = excluded.observed, reset = excluded.reset, used = excluded.used
             WHERE excluded.observed > history_points.observed",
            params![
                scope,
                minutes,
                bucket,
                observed,
                observation.resets_at_ms,
                observation.used_percent
            ],
        )?;
    }
    // Compact once per account per UTC day. Retain daily readings indefinitely,
    // plus observations on either side of an expiry or a refill of more than one point.
    // 滚动窗口会持续小幅回落，按「任何回落都保留」会让它永远压不下来。
    let day = quota.updated_at_ms / DAY;
    if transaction.execute(
        "INSERT INTO history_compaction VALUES (?1,?2)
         ON CONFLICT(scope) DO UPDATE SET day=excluded.day WHERE day<excluded.day",
        params![scope, day],
    )? != 0
    {
        transaction.execute(
            "WITH samples AS (
               SELECT minutes, bucket, observed, reset, used,
                 lag(observed) OVER w AS prev_at, lag(reset) OVER w AS prev_reset, lag(used) OVER w AS prev_used,
                 lead(observed) OVER w AS next_at, lead(used) OVER w AS next_used,
                 CASE WHEN observed < ?2 THEN 86400000
                      WHEN observed < ?3 THEN 7200000 ELSE 1800000 END AS width
               FROM history_points WHERE scope=?1
               WINDOW w AS (PARTITION BY minutes ORDER BY observed)
             )
             DELETE FROM history_points WHERE scope=?1 AND (minutes,bucket) IN (
               SELECT minutes,bucket FROM samples WHERE observed < ?4
                 AND observed / width = next_at / width
                 AND (prev_reset IS NULL OR prev_reset > observed)
                 AND (reset IS NULL OR reset > next_at)
                 AND (prev_used IS NULL OR prev_used - used <= 1)
                 AND used - next_used <= 1
                 AND NOT EXISTS (SELECT 1 FROM history_card_resets c
                    WHERE c.scope=?1 AND c.at_ms>coalesce(prev_at,0) AND c.at_ms<=next_at)
             )",
            params![
                scope,
                day.saturating_sub(365) * DAY,
                day.saturating_sub(90) * DAY,
                day.saturating_sub(7) * DAY
            ],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

#[cfg(not(test))]
pub(super) async fn record_refresh(relay: &RelayProfile, quota: &ProviderQuota) {
    if quota.windows.is_empty() && !quota.windows_complete {
        return;
    }
    let Some(scope) = scope_parts(relay) else {
        return;
    };
    let quota = quota.clone();
    let _ = tokio::task::spawn_blocking(move || write(&database_path(), &scope, &quota)).await;
}

fn read(path: &Path, scope: &(String, String), now: u64) -> anyhow::Result<Vec<QuotaObservation>> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_millis(100))?;
    let scope = fingerprint(&salt(&connection)?, scope);
    let mut statement = connection.prepare(
        "SELECT minutes, observed, reset, used FROM history_points
         WHERE scope = ?1 AND observed <= ?2
         ORDER BY bucket DESC, minutes",
    )?;
    let observations = statement.query_map(params![scope, now], |row| {
        let minutes = row.get::<_, u64>(0)?;
        Ok(QuotaObservation {
            window_minutes: (minutes != 0).then_some(minutes),
            observed_at_ms: row.get(1)?,
            resets_at_ms: row.get(2)?,
            used_percent: row.get(3)?,
            card_reset_at_ms: None,
        })
    })?;
    let mut points = observations.collect::<rusqlite::Result<Vec<_>>>()?;
    // Old installations can be opened read-only before the first new refresh.
    if connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='history_card_resets')",
        [], |row| row.get::<_,bool>(0))? {
        let mut query = connection.prepare(
            "SELECT at_ms FROM history_card_resets WHERE scope=?1 AND at_ms<=?2 ORDER BY at_ms"
        )?;
        let cards = query
            .query_map(params![scope, now], |r| r.get::<_, u64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut previous = std::collections::HashMap::new();
        for point in points.iter_mut().rev() {
            let before = previous
                .insert(point.window_minutes, point.observed_at_ms)
                .unwrap_or(0);
            let count = cards.partition_point(|&at| at <= point.observed_at_ms);
            point.card_reset_at_ms = cards[..count].last().copied().filter(|&at| at > before);
        }
    }
    Ok(points)
}

pub fn for_relay(relay: &RelayProfile) -> anyhow::Result<Vec<QuotaObservation>> {
    let Some(scope) = scope_parts(relay) else {
        return Ok(Vec::new());
    };
    let path = database_path();
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    read(&path, &scope, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_card_is_scoped_and_only_marks_the_first_following_sample() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("card");
        let scope = ("test".into(), "first".into());
        save_card(&path, &scope, 2000).unwrap();
        save_card(&path, &("test".into(), "other".into()), 4000).unwrap();
        for (at, used) in [(1000, 10.), (3000, 12.), (600_000, 11.), (400 * DAY, 15.)] {
            write(
                &path,
                &scope,
                &ProviderQuota {
                    updated_at_ms: at,
                    windows: vec![QuotaWindow {
                        window_minutes: Some(300),
                        observed_at_ms: None,
                        resets_at_ms: None,
                        used_percent: used,
                    }],
                    ..ProviderQuota::default()
                },
            )
            .unwrap();
        }
        let points = read(&path, &scope, 401 * DAY).unwrap();
        assert_eq!(
            points
                .iter()
                .map(|p| p.card_reset_at_ms)
                .collect::<Vec<_>>(),
            [None, None, Some(2000), None]
        );
    }

    #[test]
    fn dense_history_keeps_each_tier_and_exceeds_the_old_read_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dense");
        let scope = ("test".into(), "dense".into());
        let mut db = writable(&path).unwrap();
        let key = fingerprint(&salt(&db).unwrap(), &scope);
        let tx = db.transaction().unwrap();
        let today = 500 * DAY;
        for age in [1, 2, 3, 4, 5, 6, 30, 120, 400] {
            for slot in 0..288 {
                let at = today - age * DAY + slot * 5 * MINUTE_MS;
                tx.execute(
                    "INSERT INTO history_points VALUES (?1, 10080, ?2, ?2, NULL, 12)",
                    params![key, at],
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();
        write(
            &path,
            &scope,
            &ProviderQuota {
                updated_at_ms: today,
                ..ProviderQuota::default()
            },
        )
        .unwrap();
        let points = read(&path, &scope, today).unwrap();
        let count = |age: u64| {
            points
                .iter()
                .filter(|p| p.observed_at_ms / DAY == 500 - age)
                .count()
        };
        assert_eq!(points.len(), 6 * 288 + 48 + 12 + 1);
        assert_eq!(
            [count(1), count(30), count(120), count(400)],
            [288, 48, 12, 1]
        );
    }

    #[test]
    fn small_rolling_declines_are_still_downsampled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rolling");
        let scope = ("test".into(), "rolling".into());
        let mut db = writable(&path).unwrap();
        let key = fingerprint(&salt(&db).unwrap(), &scope);
        let tx = db.transaction().unwrap();
        for slot in 0..288u64 {
            let at = 100 * DAY + slot * 5 * MINUTE_MS;
            tx.execute(
                "INSERT INTO history_points VALUES (?1, 300, ?2, ?2, NULL, ?3)",
                params![key, at, 90.0 - slot as f64 * 0.25],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let quota = ProviderQuota { updated_at_ms: 130 * DAY, ..ProviderQuota::default() };
        write(&path, &scope, &quota).unwrap();
        assert_eq!(read(&path, &scope, 130 * DAY).unwrap().len(), 48);
    }

    #[test]
    fn reset_inside_bucket_survives_daily_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let scope = ("test".into(), "one".into());
        for (at, used, end) in [
            (1000, 90., 2000),
            (3000, 1., DAY),
            (4000, 2., DAY),
            (600_000, 3., DAY),
            (401 * DAY, 4., 402 * DAY),
        ] {
            write(
                &path,
                &scope,
                &ProviderQuota {
                    updated_at_ms: at,
                    windows: vec![QuotaWindow {
                        window_minutes: Some(300),
                        used_percent: used,
                        resets_at_ms: Some(end),
                        observed_at_ms: None,
                    }],
                    ..ProviderQuota::default()
                },
            )
            .unwrap();
        }
        let points = read(&path, &scope, 402 * DAY).unwrap();
        assert_eq!(
            points.iter().map(|p| p.used_percent).collect::<Vec<_>>(),
            [4., 3., 1., 90.]
        );
    }

    #[test]
    fn samples_survive_reopen_and_are_scoped_to_the_credential() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("quota.sqlite3");
        let first = ("test".into(), "first".into());
        let other = ("test".into(), "other".into());
        let mut quota = ProviderQuota {
            updated_at_ms: 1000,
            windows: vec![QuotaWindow {
                window_minutes: Some(300),
                used_percent: 10.0,
                resets_at_ms: Some(9_000_000),
                observed_at_ms: None,
            }],
            ..ProviderQuota::default()
        };
        write(&path, &first, &quota).unwrap();
        quota.updated_at_ms = 2000;
        quota.windows[0].used_percent = 11.0;
        write(&path, &first, &quota).unwrap();
        quota.updated_at_ms = 1500;
        quota.windows[0].used_percent = 9.0;
        write(&path, &first, &quota).unwrap();
        assert!(read(&path, &other, 3000).unwrap().is_empty());
        let points = read(&path, &first, 3000).unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].used_percent, 11.0);
        assert_eq!(read(&path, &first, 400 * DAY).unwrap().len(), 1);
    }
}
