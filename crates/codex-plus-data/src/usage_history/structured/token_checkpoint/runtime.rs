use super::{Checkpoint, SourceStamp, store::Store};
use crate::usage_history::{
    TOKEN_SNAPSHOT_DB,
    structured::{
        FileState, Snapshot,
        index_budget::{Budget, Meter, Usage},
        observed_file_identity,
    },
};
use anyhow::Result;
use chrono::NaiveDate;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

type Committed = (u64, u64, Option<SourceStamp>, bool);
type LiveStamp = (u64, Option<SystemTime>);

struct Cursor {
    path: PathBuf,
    revision: Option<i64>,
    committed: Option<Committed>,
    state: FileState,
}

impl Cursor {
    fn restore(store: &Store, path: PathBuf) -> Result<Self> {
        let saved = store.checkpoint(path.as_os_str().as_encoded_bytes())?;
        let (revision, state) = saved
            .map(|(revision, state)| (Some(revision), state))
            .unwrap_or_default();
        let committed = revision.map(|_| {
            (
                state.offset,
                state.source_generation,
                state.stamp,
                state.resume_pending,
            )
        });
        Ok(Self {
            path,
            revision,
            committed,
            state,
        })
    }

    fn commit(&mut self, store: &mut Store) -> Result<()> {
        let state = &mut self.state;
        // 只有完整的物理输入前缀可以提交；读游标仍留在后台供下轮使用。
        if state.skipping || state.replay_remaining != 0 || state.stamp.is_none() {
            return Ok(());
        }
        let (offset, checkpoint) = Checkpoint::capture(state);
        let committed = (
            offset,
            state.source_generation,
            checkpoint.stamp,
            checkpoint.resume_pending,
        );
        if self.committed != Some(committed) {
            self.revision = Some(store.save(
                self.path.as_os_str().as_encoded_bytes(),
                self.revision,
                state,
            )?);
            self.committed = Some(committed);
            // 不用已提交的所有观察占住下一批读取的内存配额。
            state.events = Vec::new();
            state.terminal_receipt_count = 0;
        }
        Ok(())
    }
}

pub(in super::super) struct Runtime {
    store: Store,
    home: PathBuf,
    source_roots: [PathBuf; 2],
    active: Option<Cursor>,
    history_pending: bool,
    revisiting: Option<Cursor>,
    live: BTreeMap<PathBuf, Option<LiveStamp>>,
    last_revisited: Option<PathBuf>,
    projected: BTreeMap<PathBuf, i64>,
    days: Option<(NaiveDate, Option<NaiveDate>)>,
}

impl Runtime {
    pub(in super::super) fn open(home: &Path, storage: &Path) -> Result<Self> {
        fs::create_dir_all(storage)?;
        let store = Store::open(&storage.join(TOKEN_SNAPSHOT_DB))?;
        Ok(Self {
            store,
            home: home.to_owned(),
            source_roots: [home.join("sessions"), home.join("archived_sessions")],
            active: None,
            history_pending: false,
            revisiting: None,
            live: BTreeMap::new(),
            last_revisited: None,
            projected: BTreeMap::new(),
            days: None,
        })
    }

    pub(in super::super) fn refresh(
        &mut self,
        paths: Vec<PathBuf>,
        days: (NaiveDate, Option<NaiveDate>),
        files: &mut BTreeMap<PathBuf, FileState>,
        snapshot: &mut Snapshot,
    ) -> Result<HashSet<String>> {
        let cold_start = self.days.is_none();
        if self.days != Some(days) {
            files.clear();
            self.projected.clear();
            self.days = Some(days);
        }
        let existing: HashSet<_> = paths.iter().cloned().collect();
        let mut missing_sources = None;
        if self
            .active
            .as_ref()
            .is_some_and(|cursor| !existing.contains(&cursor.path))
        {
            self.active = None;
        }
        if self
            .revisiting
            .as_ref()
            .is_some_and(|cursor| !existing.contains(&cursor.path))
        {
            self.revisiting = None;
        }
        let (retained, unavailable_archives) = if let Some(to) = days.1.filter(|to| *to >= days.0) {
            self.store
                .retained_archives(&self.home, &existing, days.0, to)?
        } else {
            Default::default()
        };
        snapshot.files += unavailable_archives;
        snapshot.errors += unavailable_archives;
        files.retain(|path, _| existing.contains(path) || retained.contains(path));
        self.projected
            .retain(|path, _| existing.contains(path) || retained.contains(path));

        self.live.retain(|path, _| existing.contains(path));
        let mut live = Vec::new();
        let mut history = Vec::new();
        for path in paths.into_iter().chain(retained.iter().cloned()) {
            let mut revisit = false;
            if path.starts_with(&self.source_roots[0])
                && path.extension().is_some_and(|ext| ext == "jsonl")
            {
                let observed = fs::symlink_metadata(&path)
                    .ok()
                    .filter(|m| m.is_file())
                    .map(|m| (m.len(), m.modified().ok()));
                let previous = self.live.entry(path.clone()).or_insert(if cold_start {
                    observed
                } else {
                    None
                });
                revisit = !cold_start && (previous.is_none() || *previous != observed);
            }
            if self
                .revisiting
                .as_ref()
                .is_some_and(|cursor| cursor.path == path)
                || revisit
                    && !self
                        .active
                        .as_ref()
                        .is_some_and(|cursor| cursor.path == path)
            {
                live.push(path);
            } else {
                history.push(path);
            }
        }
        live.sort_unstable();
        if let Some(last) = &self.last_revisited {
            let next = live.partition_point(|path| path <= last);
            live.rotate_left(next);
        }
        if let Some(cursor) = &self.revisiting {
            let position = live.iter().position(|path| path == &cursor.path).unwrap();
            live[..=position].rotate_right(1);
        }
        if let Some(cursor) = &self.active {
            let position = history
                .iter()
                .position(|path| path == &cursor.path)
                .unwrap();
            history[..=position].rotate_right(1);
        }

        let mut scan_budget = Budget::new(std::iter::empty()).token_only();
        // 已知有历史积压时才保留份额，平时的追加仍可使用整轮预算。
        let divisor = if self.history_pending && !history.is_empty() {
            2
        } else {
            1
        };
        self.history_pending = false;
        let mut live_bytes = scan_budget.read_left / divisor;
        let mut live_source_bytes = scan_budget.source_left / divisor;
        let mut projection_budget = Budget::new(std::iter::empty());
        let mut previous = std::mem::take(files);
        let mut incomplete_sessions = HashSet::new();
        for (path, revisit) in live
            .into_iter()
            .map(|path| (path, true))
            .chain(history.into_iter().map(|path| (path, false)))
        {
            snapshot.files += 1;
            snapshot.compressed += usize::from(path.extension().is_some_and(|ext| ext == "zst"));
            let parked = if revisit {
                &mut self.revisiting
            } else {
                &mut self.active
            };
            let mut cursor = if parked.as_ref().is_some_and(|cursor| cursor.path == path) {
                parked.take().unwrap()
            } else {
                Cursor::restore(&self.store, path.clone())?
            };
            let occupied = parked.is_some();
            if cursor.revision.is_none() {
                if missing_sources.is_none() {
                    let mut by_name = HashMap::<OsString, Vec<PathBuf>>::new();
                    for old in self.store.source_paths()? {
                        if !existing.contains(&old)
                            && self.source_roots.iter().any(|root| old.starts_with(root))
                            && let Some(name) = old.file_name()
                        {
                            by_name.entry(name.to_owned()).or_default().push(old);
                        }
                    }
                    missing_sources = Some(by_name);
                }
                // 仅接续同名、原路径已消失且文件身份、长度和写入时间不变的搬移。
                if let Some(candidates) = missing_sources
                    .as_ref()
                    .and_then(|sources| path.file_name().and_then(|name| sources.get(name)))
                    && let Ok(metadata) = fs::symlink_metadata(&path)
                    && metadata.is_file()
                    && let Ok(modified) = metadata.modified()
                    && let Ok(Some(identity)) = observed_file_identity(&path, &metadata)
                {
                    let stamp = Some((metadata.len(), Some(modified), Some(identity)));
                    for old in candidates {
                        if !matches!(
                            fs::symlink_metadata(old),
                            Err(error) if error.kind() == io::ErrorKind::NotFound
                        ) {
                            continue;
                        }
                        let saved = Cursor::restore(&self.store, old.clone())?;
                        if let Some(expected_revision) = saved.revision
                            && saved.state.stamp == stamp
                        {
                            let revision =
                                self.store.relocate_source(old, &path, expected_revision)?;
                            cursor = Cursor {
                                path: path.clone(),
                                revision: Some(revision),
                                ..saved
                            };
                            break;
                        }
                    }
                }
            }
            let key = path.as_os_str().as_encoded_bytes();
            let generation = cursor.state.source_generation;
            let committed_before = cursor.committed;
            cursor.state.bytes_read = 0;
            let mut slot = scan_budget.checkpoint_slot(
                self.active
                    .iter()
                    .chain(&self.revisiting)
                    .map(|cursor| &cursor.state),
            );
            if occupied {
                slot.read_left = 0;
                slot.source_left = 0;
            } else if revisit {
                slot.read_left = slot.read_left.min(live_bytes);
                slot.source_left = slot.source_left.min(live_source_bytes);
                if slot.read_left != 0 && slot.source_left != 0 {
                    self.last_revisited = Some(path.clone());
                }
            }
            let allowance = (slot.read_left, slot.source_left);
            // 持久原始观察不随旧读取器的展示日期滚动淘汰。
            let read = if retained.contains(&path) {
                Ok(true)
            } else {
                cursor
                    .state
                    .read_with_budget(&path, NaiveDate::MIN, &mut slot)
            };
            let consumed = (allowance.0 - slot.read_left, allowance.1 - slot.source_left);
            scan_budget.read_left -= consumed.0;
            scan_budget.source_left -= consumed.1;
            if revisit {
                live_bytes -= consumed.0;
                live_source_bytes -= consumed.1;
            }
            snapshot.bytes_read += cursor.state.bytes_read;
            snapshot.issues += cursor.state.issues;
            if !matches!(&read, Ok(true)) || cursor.state.issues != 0 {
                cursor
                    .state
                    .mark_incomplete_scope(&path, &mut incomplete_sessions);
                // 损坏的替换文件可能还没读到头；使用此前提交的范围约束可读副本。
                if cursor.state.source_generation != generation
                    && let Some((_, previous)) = self.store.checkpoint(key)?
                {
                    previous.mark_incomplete_scope(&path, &mut incomplete_sessions);
                }
            }
            let complete = match read {
                Ok(complete) => complete,
                Err(_) => {
                    // 原文件不可读时不发布这个来源的旧版本；已提交的断点留待重试。
                    snapshot.errors += 1;
                    self.projected.remove(&path);
                    continue;
                }
            };
            // A damaged replacement without a session ID must not erase the previous scope.
            if cursor.state.source_generation != generation
                && cursor.state.issues != 0
                && cursor.state.session.is_empty()
                && cursor.revision.is_some()
            {
                snapshot.errors += 1;
                self.projected.remove(&path);
                continue;
            }
            cursor.commit(&mut self.store)?;
            let waiting_for_append = cursor.state.reader.is_none()
                && (cursor.state.committed_offset() != cursor.state.offset || cursor.state.skipping)
                && cursor
                    .state
                    .stamp
                    .is_some_and(|stamp| stamp.0 == cursor.state.offset);
            if !revisit && !complete && !waiting_for_append {
                self.history_pending = true;
            }
            if (complete || waiting_for_append)
                && let Some(stamp) = cursor.state.stamp
                && let Some(previous) = self.live.get_mut(&path)
            {
                *previous = Some((stamp.0, stamp.1));
            } else if !revisit
                && let Some((_, _, Some(stamp), _)) = committed_before
                && let Some(previous) = self.live.get_mut(&path)
            {
                // 冷启动尚未读到已登记日志时，保留持久断点的时间，避免遗漏停机期间的追加。
                *previous = Some((stamp.0, stamp.1));
            }
            let revision = cursor.revision.filter(|_| {
                cursor.committed.is_some_and(|(_, generation, _, _)| {
                    generation == cursor.state.source_generation
                })
            });
            // 首个接入阶段复用旧读取器的归并器及其内存预算。
            // 持久读取与归并预算独立，所以长来源仍能继续提交后续观察。
            let projected = if let Some(revision) = revision {
                if self.projected.get(&path) == Some(&revision) {
                    previous.remove(&path).map(|state| (revision, state))
                } else {
                    self.store.projection_source(
                        key,
                        days,
                        projection_budget.remaining_events(),
                        projection_budget.remaining_terminal_receipts(),
                    )?
                }
            } else {
                None
            };
            let mut included = false;
            if let Some((revision, mut state)) = projected {
                Meter::new(&state).refresh(&mut state, 0);
                if projection_budget.can_restore(&state) {
                    projection_budget.replace(Usage::default(), Usage::of(&state));
                    self.projected.insert(path.clone(), revision);
                    files.insert(path.clone(), state);
                    included = true;
                }
            }
            if !included {
                self.projected.remove(&path);
            }
            if complete && included {
                snapshot.indexed += 1;
            } else {
                snapshot.errors += 1;
            }
            if !included {
                cursor
                    .state
                    .mark_incomplete_scope(&path, &mut incomplete_sessions);
            }
            if cursor.state.reader.is_some() {
                // 普通日志已提交的新前缀可以直接 seek；让下一轮的实时名额轮转。
                if revisit
                    && !cursor.state.skipping
                    && cursor.committed.is_some_and(|(offset, _, _, _)| {
                        offset > committed_before.map_or(0, |previous| previous.0)
                    })
                {
                    continue;
                }
                Meter::new(&cursor.state).refresh(
                    &mut cursor.state,
                    crate::usage_history::structured::index_budget::CURSOR_BYTES,
                );
                if revisit {
                    self.revisiting = Some(cursor);
                } else {
                    self.active = Some(cursor);
                }
            }
        }
        // 本模式不采集工具元数据，活动查询由旧读取器处理。
        snapshot.activity_truncated = true;
        Ok(incomplete_sessions)
    }
}
