use super::{Checkpoint, SourceStamp, store::Store};
use crate::usage_history::{
    TOKEN_SNAPSHOT_DB,
    structured::{
        FileState, Snapshot,
        index_budget::{Budget, Meter, Usage},
    },
};
use anyhow::Result;
use chrono::NaiveDate;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

type Committed = (u64, u64, Option<SourceStamp>, bool);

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
        }
        Ok(())
    }
}

pub(in super::super) struct Runtime {
    store: Store,
    active: Option<Cursor>,
    projected: BTreeMap<PathBuf, i64>,
    cutoff: Option<NaiveDate>,
}

impl Runtime {
    pub(in super::super) fn open(storage: &Path) -> Result<Self> {
        fs::create_dir_all(storage)?;
        let store = Store::open(&storage.join(TOKEN_SNAPSHOT_DB))?;
        Ok(Self {
            store,
            active: None,
            projected: BTreeMap::new(),
            cutoff: None,
        })
    }

    pub(in super::super) fn refresh(
        &mut self,
        mut paths: Vec<PathBuf>,
        cutoff: NaiveDate,
        files: &mut BTreeMap<PathBuf, FileState>,
        snapshot: &mut Snapshot,
    ) -> Result<HashSet<String>> {
        if self.cutoff != Some(cutoff) {
            files.clear();
            self.projected.clear();
            self.cutoff = Some(cutoff);
        }
        let existing: HashSet<_> = paths.iter().cloned().collect();
        files.retain(|path, _| existing.contains(path));
        self.projected.retain(|path, _| existing.contains(path));
        if let Some(active) = &self.active {
            if let Some(position) = paths.iter().position(|path| path == &active.path) {
                paths[..=position].rotate_right(1);
            } else {
                self.active = None;
            }
        }

        let mut scan_budget = Budget::new(std::iter::empty()).token_only();
        let mut projection_budget = Budget::new(std::iter::empty());
        let mut previous = std::mem::take(files);
        let mut incomplete_sessions = HashSet::new();
        for path in paths {
            snapshot.files += 1;
            snapshot.compressed += usize::from(path.extension().is_some_and(|ext| ext == "zst"));
            let mut cursor = if self
                .active
                .as_ref()
                .is_some_and(|active| active.path == path)
            {
                self.active.take().unwrap()
            } else {
                Cursor::restore(&self.store, path.clone())?
            };
            cursor.state.bytes_read = 0;
            // 持久原始观察不随旧读取器的展示日期滚动淘汰。
            let read = cursor
                .state
                .read_with_budget(&path, NaiveDate::MIN, &mut scan_budget);
            snapshot.bytes_read += cursor.state.bytes_read;
            snapshot.issues += cursor.state.issues;
            let complete = match read {
                Ok(complete) => complete,
                Err(_) => {
                    // 原文件不可读时不发布这个来源的旧版本；已提交的断点留待重试。
                    snapshot.errors += 1;
                    cursor.state.mark_incomplete_scope(&path, &mut incomplete_sessions);
                    self.projected.remove(&path);
                    continue;
                }
            };
            cursor.commit(&mut self.store)?;
            let revision = cursor.revision.filter(|_| {
                cursor.committed.is_some_and(|(_, generation, _, _)| {
                    generation == cursor.state.source_generation
                })
            });
            // 首个接入阶段复用旧读取器的归并器及其内存预算。
            // 持久读取与归并预算独立，所以长来源仍能继续提交后续观察。
            let key = path.as_os_str().as_encoded_bytes();
            let projected = if let Some(revision) = revision {
                if self.projected.get(&path) == Some(&revision) {
                    previous.remove(&path).map(|state| (revision, state))
                } else {
                    self.store.projection_source(
                        key,
                        cutoff,
                        projection_budget.remaining_events(),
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
            if !complete || !included || cursor.state.issues != 0 {
                cursor.state.mark_incomplete_scope(&path, &mut incomplete_sessions);
            }
            if cursor.state.reader.is_some() {
                Meter::new(&cursor.state).refresh(
                    &mut cursor.state,
                    crate::usage_history::structured::index_budget::CURSOR_BYTES,
                );
                scan_budget.replace(Usage::default(), Usage::of(&cursor.state));
                self.active = Some(cursor);
            }
        }
        // 本模式不采集工具元数据，活动查询由旧读取器处理。
        snapshot.activity_truncated = true;
        Ok(incomplete_sessions)
    }
}
