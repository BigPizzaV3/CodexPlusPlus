//! #3850 仅用于显式开启「重启保留」的组。SQLite 是这类绑定唯一的数据源，
//! 多个管理器和网关进程共享同一截止时间。数据库不可用时仍按现有候选顺序路由。
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use super::{
    FALLBACK_STICKY_TTL, GatewayCandidate, GatewaySettings, GroupMode, GroupSticky, RoutePlan,
    SESSION_STICKY_TTL, STICKY_LIMIT, ToolId,
};
use crate::gateway::store::GatewayStore;
use crate::launcher::current_time_ms;

pub(super) const FILE: &str = "gateway-session-bindings.sqlite3";

fn path() -> PathBuf {
    GatewayStore::default_path().with_file_name(FILE)
}

fn open(file: &Path, create: bool) -> anyhow::Result<Connection> {
    if create {
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
    } else if !file.is_file() {
        anyhow::bail!("没有会话绑定");
    }
    let db = Connection::open(file)?;
    // Concurrent requests can finish or resume together; never discard a binding
    // merely because another short SQLite transaction is completing.
    db.busy_timeout(Duration::from_secs(2))?;
    if create {
        crate::gateway::store::set_private(file)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS bindings (
                agent TEXT NOT NULL, group_id TEXT NOT NULL, session BLOB NOT NULL,
                relay TEXT NOT NULL, model TEXT NOT NULL, fallback INTEGER NOT NULL,
                updated INTEGER NOT NULL, expires INTEGER NOT NULL,
                PRIMARY KEY (agent, group_id, session)
            );
            CREATE TABLE IF NOT EXISTS official_subscription_bindings (
                agent TEXT NOT NULL, group_id TEXT NOT NULL, session BLOB NOT NULL,
                relay TEXT NOT NULL, updated INTEGER NOT NULL,
                PRIMARY KEY (agent, group_id, session)
            );",
        )?;
    }
    Ok(db)
}

fn digest(session: &str) -> [u8; 32] {
    Sha256::digest(session.as_bytes()).into()
}

/// Official subscription identity is deliberately independent of the expiring cache-sticky table.
pub(super) fn official_binding(agent: &ToolId, group: &str, conversation: &str) -> anyhow::Result<Option<String>> {
    let file = path();
    if !file.is_file() { return Ok(None); }
    let db = open(&file, false)?;
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='official_subscription_bindings')",
        [], |row| row.get(0),
    )?;
    if !exists { return Ok(None); }
    Ok(db.query_row(
        "SELECT relay FROM official_subscription_bindings WHERE agent=? AND group_id=? AND session=?",
        params![agent.as_str(), group, digest(conversation)], |row| row.get(0),
    ).optional()?)
}

/// Compare-and-set: concurrent requests cannot overwrite a newer account assignment.
pub(super) fn bind_official(agent: &ToolId, group: &str, conversation: &str, expected: Option<&str>, relay: &str) -> anyhow::Result<String> {
    let mut db = open(&path(), true)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let key = digest(conversation);
    let now = current_time_ms();
    match expected {
        Some(previous) => {
            tx.execute("UPDATE official_subscription_bindings SET relay=?,updated=? WHERE agent=? AND group_id=? AND session=? AND relay=?",
                params![relay, now, agent.as_str(), group, key, previous])?;
        }
        None => {
            tx.execute("INSERT OR IGNORE INTO official_subscription_bindings(agent,group_id,session,relay,updated) VALUES(?,?,?,?,?)",
                params![agent.as_str(), group, key, relay, now])?;
        }
    }
    let chosen = tx.query_row("SELECT relay FROM official_subscription_bindings WHERE agent=? AND group_id=? AND session=?",
        params![agent.as_str(), group, key], |row| row.get::<_, String>(0))?;
    tx.commit()?;
    Ok(chosen)
}

struct Entry {
    relay: String,
    model: String,
    fallback: bool,
    expires: u64,
}

fn get(
    db: &Connection,
    agent: &ToolId,
    group: &str,
    conversation: &str,
    now: u64,
) -> rusqlite::Result<Option<Entry>> {
    db.query_row(
        "SELECT relay,model,fallback,expires FROM bindings
         WHERE agent=? AND group_id=? AND session=? AND updated<=? AND expires>?",
        params![agent.as_str(), group, digest(conversation), now, now],
        |row| {
            Ok(Entry {
                relay: row.get(0)?,
                model: row.get(1)?,
                fallback: row.get(2)?,
                expires: row.get(3)?,
            })
        },
    )
    .optional()
}

pub(in crate::gateway) fn recall(
    agent: &ToolId,
    group: &str,
    conversation: &str,
) -> Option<(String, String)> {
    let db = open(&path(), false).ok()?;
    let entry = get(&db, agent, group, conversation, current_time_ms()).ok()??;
    Some((entry.relay, entry.model))
}

pub(in crate::gateway) fn remember(
    plan: &RoutePlan,
    candidate: &GatewayCandidate,
    group: &str,
    conversation: &str,
) {
    let _ = save(plan, candidate, group, conversation, current_time_ms());
}

fn save(
    plan: &RoutePlan,
    candidate: &GatewayCandidate,
    group: &str,
    conversation: &str,
    now: u64,
) -> anyhow::Result<()> {
    let mut db = open(&path(), true)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let held_until = get(&tx, &plan.agent, group, conversation, now)?
        .filter(|entry| {
            entry.fallback
                && entry.relay == candidate.relay.id
                && entry.model == candidate.upstream_model
        })
        .map(|entry| entry.expires);
    let fallback = super::is_temporary_fallback(plan, candidate, held_until.is_some());
    let expires = if fallback {
        held_until.unwrap_or_else(|| now.saturating_add(FALLBACK_STICKY_TTL.as_millis() as u64))
    } else {
        now.saturating_add(SESSION_STICKY_TTL.as_millis() as u64)
    };
    tx.execute("DELETE FROM bindings WHERE expires<=?", [now])?;
    tx.execute("INSERT OR REPLACE INTO bindings(agent,group_id,session,relay,model,fallback,updated,expires)
                VALUES(?,?,?,?,?,?,?,?)",
        params![plan.agent.as_str(),group,digest(conversation),candidate.relay.id,
                candidate.upstream_model,fallback,now,expires])?;
    tx.execute(
        "DELETE FROM bindings WHERE rowid IN
               (SELECT rowid FROM bindings ORDER BY updated DESC,rowid DESC LIMIT -1 OFFSET ?)",
        [STICKY_LIMIT],
    )?;
    tx.commit()?;
    Ok(())
}

/// 撤回断流成员时带上身份条件，不能误删同一会话随后已成功的其他成员。
pub(in crate::gateway) fn forget(
    agent: &ToolId,
    group: &str,
    conversation: &str,
    relay: &str,
    model: &str,
) {
    if let Ok(db) = open(&path(), false) {
        let _ = db.execute("DELETE FROM bindings WHERE agent=? AND group_id=? AND session=? AND relay=? AND model=?",
            params![agent.as_str(),group,digest(conversation),relay,model]);
    }
}

pub(in crate::gateway) fn prune(settings_path: &Path, gateway: &GatewaySettings) {
    let file = settings_path.with_file_name(FILE);
    if file.is_file() {
        let _ = prune_invalid(&file, gateway);
    }
}

fn prune_invalid(file: &Path, gateway: &GatewaySettings) -> anyhow::Result<()> {
    let mut db = open(file, false)?;
    let now = current_time_ms();
    let mut members = HashMap::new();
    // 每个组只展开一次，预览模式不推进轮换。不要在网关保存锁内重新读 gateway.json。
    let mut stmt = db.prepare("SELECT DISTINCT agent,group_id,relay,model FROM bindings")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut invalid = Vec::new();
    for row in rows {
        let (agent, group, relay, model) = row?;
        let allowed = members
            .entry((agent.clone(), group.clone()))
            .or_insert_with(|| live_members(gateway, &ToolId::parse(&agent), &group));
        if !allowed.contains(&(relay.clone(), model.clone())) {
            invalid.push((agent, group, relay, model));
        }
    }
    drop(stmt);
    let tx = db.transaction()?;
    tx.execute("DELETE FROM bindings WHERE expires<=?", [now])?;
    for (agent, group, relay, model) in invalid {
        tx.execute(
            "DELETE FROM bindings WHERE agent=? AND group_id=? AND relay=? AND model=?",
            params![agent, group, relay, model],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn live_members(gateway: &GatewaySettings, agent: &ToolId, id: &str) -> HashSet<(String, String)> {
    let scoped = gateway.for_agent(agent);
    let Some(binding) = scoped.binding(agent) else {
        return HashSet::new();
    };
    let group = if let Some(model) = id.strip_prefix(super::AUTO_GROUP_PREFIX) {
        super::active_auto_group(&scoped, model)
    } else {
        scoped.groups.iter().find(|group| group.id == id).cloned()
    };
    let Some(group) = group.filter(|g| {
        !g.disabled && g.sticky == GroupSticky::SessionPersistent && g.mode != GroupMode::Manual
    }) else {
        return HashSet::new();
    };
    super::expand_group(&scoped, binding, &group, 0, &mut Vec::new(), false)
        .into_iter()
        .map(|(relay, model)| (relay.id, model))
        .collect()
}
