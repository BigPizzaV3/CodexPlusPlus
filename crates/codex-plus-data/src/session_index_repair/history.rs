//! 原生分页修复以当前登记叶片为准。旧库仍登记的父片只提供被继承的前缀。
use super::{PendingObservation, changed_sources};
use crate::rollout::{self, HistoryIndex, Registration, RolloutOwner, Segment};
use anyhow::{Context, ensure};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct RepairHistory {
    pub(super) owners: HashMap<PathBuf, RolloutOwner>,
    pub(super) segments: HashMap<PathBuf, Segment>,
    pub(super) excluded: HashSet<PathBuf>,
    pub(super) blocked: HashSet<String>,
    chains: HashMap<String, Vec<Segment>>,
    registrations: Vec<Registration>,
}

impl RepairHistory {
    pub(super) fn load(
        home: &Path,
        files: &[PathBuf],
        observations: &mut Vec<PendingObservation>,
    ) -> anyhow::Result<Self> {
        let index = HistoryIndex::new(files.iter().cloned());
        let mut view = Self {
            registrations: rollout::registrations(home, None)?,
            ..Self::default()
        };
        let mut disk = HashMap::new();
        let mut by_id = HashMap::<String, Vec<PathBuf>>::new();
        let mut linked = HashSet::new();
        let mut parents = HashSet::new();
        for path in files {
            disk.insert(fs::canonicalize(path)?, path);
            if let Ok(Some(meta)) = rollout::header(path) {
                if meta.invalid_history_base || meta.history_base.is_some() {
                    linked.insert(meta.id.clone());
                }
                if let Some(base) = meta
                    .history_base
                    .and_then(|base| uuid::Uuid::parse_str(&base).ok())
                {
                    parents.insert((meta.id.clone(), base));
                }
                by_id.entry(meta.id).or_default().push(path.clone());
            }
        }

        // 同一逻辑 ID 的登记按更新时间从新到旧排列，缺失的最新登记不能退回旧父片。
        let mut registered = BTreeMap::<String, Vec<Option<PathBuf>>>::new();
        for row in &view.registrations {
            let raw = row.path.to_str().context("无法识别会话文件路径")?;
            let mut path = rollout::recorded_path(Some(home), raw)?;
            if path.is_none() && by_id.contains_key(&row.id) {
                match index.archived_copy(home, &row.id, &row.path) {
                    Ok(found) => path = found,
                    Err(error) => {
                        observations.push(PendingObservation {
                            candidate: None,
                            reason: format!("归档分片归属待核查：{error:#}"),
                            source: row.id.clone(),
                            modified_ms: 0,
                        });
                        view.blocked.insert(row.id.clone());
                    }
                }
            }
            let path = path
                .as_deref()
                .map(fs::canonicalize)
                .transpose()?
                .and_then(|path| disk.get(&path).copied())
                .cloned();
            if let Some(path) = &path {
                let owner = RolloutOwner::Known(row.id.clone());
                view.owners
                    .entry(path.clone())
                    .and_modify(|prior| {
                        if *prior != owner {
                            *prior = RolloutOwner::Ambiguous;
                        }
                    })
                    .or_insert(owner);
            }
            registered.entry(row.id.clone()).or_default().push(path);
        }
        for id in &linked {
            registered.entry(id.clone()).or_default();
        }
        for (id, paths) in registered {
            let Some(found) = by_id.get(&id) else {
                continue;
            };
            if view.blocked.contains(&id) {
                view.excluded.extend(found.iter().cloned());
                continue;
            }
            let distinct = paths.iter().collect::<HashSet<_>>();
            if distinct.len() == 1
                && !linked.contains(&id)
                && paths[0].as_ref().is_some_and(|path| found.contains(path))
            {
                continue;
            }
            match view.select(&index, &id, &paths, &parents) {
                Ok(segments) => {
                    for (position, segment) in segments.iter().enumerate() {
                        view.owners
                            .insert(segment.path.clone(), RolloutOwner::Known(id.clone()));
                        let mut scan = segment.clone();
                        // 只给出字节截止点时，下一片的首条全局序号仍限制原生索引的写入范围。
                        // 保留原始链单独用于提交前复核，不能把推导值当成文件里的登记。
                        if scan.end_byte.is_some() && scan.end_ordinal.is_none() {
                            scan.end_ordinal =
                                segments.get(position + 1).map(|next| next.start_ordinal);
                        }
                        view.segments.insert(segment.path.clone(), scan);
                    }
                    view.chains.insert(id.clone(), segments);
                }
                Err(error) => {
                    observations.push(PendingObservation {
                        candidate: None,
                        reason: format!("续接历史待核查：{error:#}"),
                        source: id.clone(),
                        modified_ms: 0,
                    });
                    view.blocked.insert(id);
                }
            }
            for path in found.iter().chain(paths.iter().flatten()) {
                if !view.segments.contains_key(path) {
                    view.excluded.insert(path.clone());
                }
            }
        }
        Ok(view)
    }

    fn select(
        &self,
        index: &HistoryIndex,
        id: &str,
        paths: &[Option<PathBuf>],
        parents: &HashSet<(String, uuid::Uuid)>,
    ) -> anyhow::Result<Vec<Segment>> {
        let leaf = paths
            .first()
            .and_then(Option::as_ref)
            .context("未找到当前登记的分片")?;
        if let Some(physical) = rollout::physical_id(leaf) {
            ensure!(
                !parents.contains(&(id.to_owned(), physical)),
                "当前登记仍指向历史父片"
            );
        }
        let history = index.resolve(id, leaf)?;
        history.require_complete()?;
        ensure!(history.segments.len() > 1, "无法确认当前续接分片");
        let members = history
            .segments
            .iter()
            .map(|segment| &segment.path)
            .collect::<HashSet<_>>();
        ensure!(
            paths
                .iter()
                .all(|path| path.as_ref().is_some_and(|path| members.contains(path))),
            "受管库登记的分片不在同一条历史链上"
        );
        for path in members {
            if let Some(owner) = self.owners.get(path) {
                ensure!(
                    matches!(owner, RolloutOwner::Known(owner) if owner == id),
                    "分片登记归属冲突"
                );
            }
        }
        Ok(history.segments)
    }

    pub(super) fn thread_sources(&self) -> HashMap<String, HashSet<PathBuf>> {
        self.chains
            .iter()
            .map(|(id, segments)| {
                (
                    id.clone(),
                    segments
                        .iter()
                        .map(|segment| segment.path.clone())
                        .collect(),
                )
            })
            .collect()
    }

    pub(super) fn changed(
        &self,
        home: &Path,
        write_threads: &HashSet<String>,
        sources: &HashMap<PathBuf, String>,
    ) -> anyhow::Result<Vec<PathBuf>> {
        let mut changed = changed_sources(sources);
        if !changed.is_empty() || sources.is_empty() {
            return Ok(changed);
        }
        // 即使扫描时只有单独一片，等待写锁期间也可能发生续接或归档。
        let current = rollout::registrations(home, None)?;
        let relevant = |row: &&Registration| write_threads.contains(&row.id);
        if !self
            .registrations
            .iter()
            .filter(relevant)
            .eq(current.iter().filter(relevant))
        {
            return Ok(sources.keys().cloned().collect());
        }
        let active = self
            .chains
            .iter()
            .filter(|(id, _)| write_threads.contains(*id))
            .collect::<Vec<_>>();
        if active.is_empty() {
            return Ok(changed);
        }
        // 没有候选的叶片也决定了父片的截止点，检查所有链节点、登记和新出现的同名分片。
        let owners = rollout::RegistrationIndex::from_records(current);
        let index = HistoryIndex::new(rollout::files(home)?);
        for (id, segments) in active {
            let leaf = &segments.last().unwrap().path;
            if segments
                .iter()
                .any(|part| owners.verify(home, id, &part.path).is_err())
                || !index.resolve(id, leaf).is_ok_and(|history| {
                    history.missing_base.is_none() && history.segments == *segments
                })
            {
                changed.push(leaf.clone());
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{RepairStage, repair_session_index, repair_session_index_observed};
    use rusqlite::Connection;
    use serde_json::json;
    use std::{fs, path::PathBuf};

    const ID: &str = "a1111111-1111-4111-8111-111111111111";
    const LEAF: &str = "b2222222-2222-4222-8222-222222222222";

    fn turn(name: &str, ordinal: u64) -> String {
        let start = 1000 + ordinal * 10;
        let rows = [
            json!({"type":"event_msg","ordinal":ordinal,"payload":{"type":"task_started","turn_id":name,"started_at":start}}),
            json!({"type":"response_item","ordinal":ordinal+1,"timestamp":"2026-09-14T12:24:30Z",
                "payload":{"type":"message","role":"user","content":[{"type":"input_text","text":name}],
                    "internal_chat_message_metadata_passthrough":{"turn_id":name}}}),
            json!({"type":"event_msg","ordinal":ordinal+2,"payload":{"type":"user_message","turn_id":name,"message":name}}),
            json!({"type":"event_msg","ordinal":ordinal+3,"payload":{"type":"item_completed","thread_id":ID,"turn_id":name,
                "item":{"id":format!("user-{name}"),"type":"UserMessage","content":[{"type":"text","text":name,"text_elements":[]}]}}}),
            json!({"type":"event_msg","ordinal":ordinal+4,"payload":{"type":"task_complete","turn_id":name,
                "started_at":start,"completed_at":start+5,"duration_ms":5000}}),
        ];
        rows.iter().map(|row| format!("{row}\n")).collect()
    }

    struct Fixture {
        home: tempfile::TempDir,
        native: Connection,
        latest: Connection,
        compressed: bool,
        prefix: usize,
    }

    impl Fixture {
        fn new(compressed: bool, register_parent: bool) -> Self {
            let home = tempfile::tempdir().unwrap();
            for dir in ["sessions", "sqlite"] {
                fs::create_dir(home.path().join(dir)).unwrap();
            }
            let native = Connection::open(home.path().join("thread_history_1.sqlite")).unwrap();
            native.execute_batch(
                "CREATE TABLE thread_turns(thread_id TEXT,turn_id TEXT,status TEXT,first_user_item_id TEXT,
                    rollout_ordinal INTEGER,error_json TEXT,started_at INTEGER,completed_at INTEGER,
                    duration_ms INTEGER,rollout_end_ordinal INTEGER,PRIMARY KEY(thread_id,turn_id));
                 CREATE TABLE thread_items(thread_id TEXT,turn_id TEXT,item_id TEXT,rollout_ordinal INTEGER,
                    created_at_ms INTEGER,item_json TEXT,item_type TEXT,updated_at_ordinal INTEGER,
                    PRIMARY KEY(thread_id,turn_id,item_id));
                 CREATE UNIQUE INDEX idx_thread_items_page ON thread_items(thread_id,rollout_ordinal);"
            ).unwrap();
            let latest = Connection::open(home.path().join("state_5.sqlite")).unwrap();
            let head = json!({"type":"session_meta","ordinal":0,"payload":{"id":ID,"history_mode":"paginated"}});
            let prefix = format!("{head}\n{}", turn("FIRST", 1));
            let fixture = Self {
                home,
                native,
                latest,
                compressed,
                prefix: prefix.len(),
            };
            fixture.write(ID, &(prefix + &turn("OUTSIDE", 6)));
            let register = |db: &Connection, name, stamp: i64| {
                db.execute_batch(
                    "CREATE TABLE threads(id TEXT, rollout_path TEXT, updated_at_ms INTEGER);",
                )
                .unwrap();
                db.execute(
                    "INSERT INTO threads VALUES (?1, ?2, ?3)",
                    (ID, fixture.path(name).to_str().unwrap(), stamp),
                )
                .unwrap();
            };
            register(&fixture.latest, LEAF, 20);
            if register_parent {
                let older =
                    Connection::open(fixture.home.path().join("sqlite/codex-dev.db")).unwrap();
                register(&older, ID, 10);
            }
            fixture
        }

        fn path(&self, file: &str) -> PathBuf {
            let suffix = if self.compressed {
                ".jsonl.zst"
            } else {
                ".jsonl"
            };
            self.home
                .path()
                .join(format!("sessions/rollout-{file}{suffix}"))
        }

        fn write(&self, file: &str, text: &str) {
            let data = if self.compressed {
                zstd::encode_all(text.as_bytes(), 1).unwrap()
            } else {
                text.as_bytes().to_vec()
            };
            fs::write(self.path(file), data).unwrap();
        }

        fn leaf(&self, end: u64, bytes: Option<usize>, current: bool) {
            let mut base = json!({"thread_id":ID,"end_ordinal_exclusive":end});
            if let Some(bytes) = bytes {
                base["end_byte_offset"] = json!(bytes);
            }
            let head = json!({"type":"session_meta","ordinal":end,"payload":{"id":ID,"history_mode":"paginated","history_base":base}});
            let tail = if current {
                turn("CURRENT", end + 1)
            } else {
                String::new()
            };
            self.write(LEAF, &format!("{head}\n{tail}"));
        }

        fn turns(&self) -> Vec<String> {
            self.native.prepare(
                "SELECT t.turn_id FROM thread_turns t JOIN thread_items i ON t.thread_id=i.thread_id
                 AND t.turn_id=i.turn_id AND t.first_user_item_id=i.item_id ORDER BY t.rollout_ordinal"
            ).unwrap().query_map([], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
        }
    }

    #[test]
    fn repair_uses_the_active_prefix_with_or_without_an_older_catalog_entry() {
        for compressed in [true, false] {
            for register_parent in [true, false] {
                for current in [true, false] {
                    let f = Fixture::new(compressed, register_parent);
                    f.leaf(6, Some(f.prefix), current);
                    let expected = if current {
                        vec!["FIRST", "CURRENT"]
                    } else {
                        vec!["FIRST"]
                    };
                    for pass in 0..2 {
                        let result = repair_session_index(Some(f.home.path())).unwrap();
                        assert_eq!(f.turns(), expected, "{result:?}");
                        assert_eq!(
                            result.repaired_items,
                            if pass == 0 { expected.len() } else { 0 }
                        );
                        assert_eq!(result.cached_files, pass * 2);
                        assert_eq!(
                            (result.skipped_items, result.deferred_items),
                            (0, 0),
                            "{result:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn byte_only_prefix_cannot_overlap_the_first_ordinal_of_the_current_file() {
        for start in [6, 5] {
            let f = Fixture::new(true, false);
            let header = json!({"type":"session_meta","ordinal":start,"payload":{
                "id":ID,"history_mode":"paginated","history_base":{"thread_id":ID,"end_byte_offset":f.prefix}
            }});
            f.write(LEAF, &format!("{header}\n{}", turn("CURRENT", start + 1)));
            for _ in 0..2 {
                let result = repair_session_index(Some(f.home.path())).unwrap();
                if start == 6 {
                    assert_eq!(f.turns(), ["FIRST", "CURRENT"], "{result:?}");
                } else {
                    assert!(
                        result.skipped_items + result.deferred_items > 0,
                        "{result:?}"
                    );
                    assert!(f.turns().is_empty(), "{result:?}");
                }
            }
        }
    }

    #[test]
    fn changing_only_the_leaf_invalidates_the_cached_parent_range() {
        let f = Fixture::new(true, true);
        f.leaf(11, None, false);
        repair_session_index(Some(f.home.path())).unwrap();
        assert_eq!(f.turns(), ["FIRST", "OUTSIDE"]);
        f.native
            .execute_batch("DELETE FROM thread_items; DELETE FROM thread_turns;")
            .unwrap();
        f.leaf(6, None, true);
        let result = repair_session_index(Some(f.home.path())).unwrap();
        assert_eq!(f.turns(), ["FIRST", "CURRENT"], "{result:?}");
    }

    #[test]
    fn ambiguous_or_broken_prefix_prevents_writing_the_entire_thread() {
        for fault in [
            "ambiguous",
            "byte",
            "missing",
            "parent-only",
            "ordinal",
            "invalid",
        ] {
            let f = Fixture::new(false, true);
            f.leaf(6, Some(f.prefix - usize::from(fault == "byte")), true);
            match fault {
                "ambiguous" => {
                    f.latest
                        .execute(
                            "INSERT INTO threads VALUES ('another',?1,30)",
                            [f.path(ID).to_str().unwrap()],
                        )
                        .unwrap();
                }
                "missing" => fs::remove_file(f.path(ID)).unwrap(),
                "parent-only" => {
                    f.latest
                        .execute(
                            "UPDATE threads SET rollout_path=?1",
                            [f.path(ID).to_str().unwrap()],
                        )
                        .unwrap();
                }
                "ordinal" | "invalid" => {
                    let text = fs::read_to_string(f.path(LEAF)).unwrap();
                    let (head, tail) = text.split_once('\n').unwrap();
                    let mut meta: serde_json::Value = serde_json::from_str(head).unwrap();
                    if fault == "ordinal" {
                        meta["ordinal"] = json!(3);
                    } else {
                        meta["payload"]["history_base"]["end_byte_offset"] = json!("broken");
                    }
                    f.write(LEAF, &format!("{meta}\n{tail}"));
                }
                _ => {}
            }
            let report = repair_session_index(Some(f.home.path())).unwrap();
            assert!(
                report.deferred_items + report.skipped_items > 0,
                "{fault}: {report:?}"
            );
            assert!(f.turns().is_empty(), "{fault}: {report:?}");
        }
    }

    #[test]
    fn repair_rechecks_the_catalog_and_the_empty_leaf_before_commit() {
        for change in ["catalog", "foreign", "cutoff"] {
            let f = Fixture::new(false, false);
            f.leaf(6, Some(f.prefix), false);
            let report = repair_session_index_observed(Some(f.home.path()), |stage| {
                if stage == RepairStage::Applied {
                    match change {
                        "catalog" => {
                            f.latest
                                .execute(
                                    "UPDATE threads SET rollout_path=?1",
                                    [f.path(ID).to_str().unwrap()],
                                )
                                .unwrap();
                        }
                        "foreign" => {
                            f.latest
                                .execute(
                                    "INSERT INTO threads VALUES ('another',?1,30)",
                                    [f.path(ID).to_str().unwrap()],
                                )
                                .unwrap();
                        }
                        _ => f.leaf(1, None, false),
                    }
                }
            })
            .unwrap();
            assert!(report.aborted_reason.is_some(), "{report:?}");
            assert!(f.turns().is_empty());
        }
    }
}
