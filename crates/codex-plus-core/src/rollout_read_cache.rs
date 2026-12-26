//! 历史查询和实时用量分别缓存解析结果，共用按路径串行读取的淘汰规则。
use std::collections::{HashMap, VecDeque};
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

type Slot<T> = Mutex<Option<T>>;

/// 路径可能被归档、回填或原地覆盖，读取和复核都以已经打开的文件为准。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RolloutStamp {
    pub identity: (u64, u64),
    pub len: u64,
    pub modified: std::time::SystemTime,
    pub changed: Option<i128>,
}

impl RolloutStamp {
    pub fn read(file: &File) -> std::io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            identity: crate::codex_sqlite::opened_file_identity(file)?,
            len: meta.len(),
            modified: meta.modified()?,
            changed: change_stamp(file, &meta),
        })
    }
}

pub struct RolloutReadCache<T, const LIMIT: usize> {
    index: Mutex<Index<T>>,
}

/// 只保存片段的校验值，不另存原始会话内容。小文件覆盖全文，长文件校验头、中、尾。
/// 同一文件原地截短又长过旧长度时，单看文件身份和长度不足以判断。
pub fn prefix_signature(file: &mut File, len: u64) -> std::io::Result<u64> {
    use std::hash::{DefaultHasher, Hasher};
    use std::io::{Read, Seek, SeekFrom};
    const WINDOW: u64 = 4096;
    let mut bytes = [0u8; WINDOW as usize];
    let mut hash = DefaultHasher::new();
    let last = len.saturating_sub(WINDOW);
    for offset in [0, last / 2, last] {
        let slice = &mut bytes[..len.min(WINDOW) as usize];
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(slice)?;
        hash.write(slice);
        if last == 0 {
            break;
        }
    }
    Ok(hash.finish())
}

struct Index<T> {
    slots: HashMap<PathBuf, Weak<Slot<T>>>,
    recent: VecDeque<(Arc<Slot<T>>, u64)>,
}

impl<T, const LIMIT: usize> Default for RolloutReadCache<T, LIMIT> {
    fn default() -> Self {
        Self {
            index: Mutex::new(Index {
                slots: HashMap::new(),
                recent: VecDeque::new(),
            }),
        }
    }
}

impl<T, const LIMIT: usize> RolloutReadCache<T, LIMIT> {
    /// 状态栏只保存少量数值，按路径数淘汰。
    pub fn slot(&self, path: &Path) -> Arc<Slot<T>> {
        let slot = self.reader(path);
        self.account(&slot, 0, u64::MAX);
        slot
    }

    /// 先取得同一路径的读取锁。未读完或打开失败时，不挤掉命中中的历史快照。
    pub(crate) fn reader(&self, path: &Path) -> Arc<Slot<T>> {
        let mut index = self.index.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(slot) = index.slots.get(path).and_then(Weak::upgrade) {
            return slot;
        }
        if index.slots.len() >= LIMIT {
            index.slots.retain(|_, slot| slot.strong_count() > 0);
        }
        let slot = Arc::new(Mutex::new(None));
        index.slots.insert(path.to_owned(), Arc::downgrade(&slot));
        slot
    }

    /// 命中或发布成功后才取得缓存位置。并发读取期间即使被淘汰，弱引用仍能找到
    /// 原来的锁；最后完成的读者可将它重新放回。这里只拿索引锁，绝不等待某个槽。
    pub(crate) fn account(&self, slot: &Arc<Slot<T>>, weight: u64, budget: u64) {
        if LIMIT == 0 {
            return;
        }
        let mut index = self.index.lock().unwrap_or_else(|err| err.into_inner());
        let recent = &mut index.recent;
        if let Some(i) = recent.iter().position(|(entry, _)| Arc::ptr_eq(entry, slot)) {
            if i + 1 == recent.len() && recent[i].1 == weight {
                return;
            }
            recent.remove(i);
        }
        recent.push_back((Arc::clone(slot), weight));
        // 始终保留刚完成的快照，避免单会话超过预算时每次轮询都全量重读。
        let mut remaining = budget.saturating_sub(weight);
        let mut remove = recent.len() - 1;
        for (_, cost) in recent.iter().rev().skip(1).take(LIMIT - 1) {
            if *cost > remaining {
                break;
            }
            remaining -= *cost;
            remove -= 1;
        }
        let retired = recent.drain(..remove).collect::<Vec<_>>();
        drop(index);
        drop(retired);
    }
}

/// 两次打开之间仅比较是否相同，不作为日历时间使用。
pub fn change_stamp(_file: &File, _metadata: &Metadata) -> Option<i128> {
    #[cfg(unix)]
    let changed = {
        use std::os::unix::fs::MetadataExt;
        i128::from(_metadata.ctime()) * 1_000_000_000 + i128::from(_metadata.ctime_nsec())
    };
    #[cfg(windows)]
    let changed = {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
        };
        let mut info = FILE_BASIC_INFO::default();
        // SAFETY: 只查询已打开文件，输出缓冲与 FileBasicInfo 的类型和长度一致。
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(_file.as_raw_handle()),
                FileBasicInfo,
                (&raw mut info).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
            .ok()?;
        }
        i128::from(info.ChangeTime) * 100
    };
    #[cfg(not(any(unix, windows)))]
    let changed = 0i128;
    // 只提供整秒时间的文件系统不足以分辨快速原地改写，按原路径重读。
    if changed % 1_000_000_000 == 0 {
        return None;
    }
    Some(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_publication_supersedes_concurrent_hits_and_ignores_failed_opens() {
        let cache = RolloutReadCache::<u64, 4>::default();
        let slow = cache.reader(Path::new("slow"));
        let fast = cache.reader(Path::new("fast"));
        let fast_weak = Arc::downgrade(&fast);
        cache.account(&fast, 5, 8);
        drop(fast);
        // 模拟 A 先开始，B 完成后又有一次未成功的打开，最后才发布 A。
        drop(cache.reader(Path::new("missing")));
        cache.account(&slow, 10, 8);
        let weak = Arc::downgrade(&slow);
        drop(slow);
        assert!(fast_weak.upgrade().is_none());
        assert!(weak.upgrade().is_some());
        assert!(Arc::ptr_eq(&weak.upgrade().unwrap(), &cache.reader(Path::new("slow"))));
        let index = cache.index.lock().unwrap();
        assert_eq!(index.recent.len(), 1);
    }

    #[test]
    fn byte_budget_keeps_recent_hits_and_readmits_a_live_reader_after_eviction() {
        let cache = RolloutReadCache::<u64, 4>::default();
        let a = cache.reader(Path::new("active"));
        let b = cache.reader(Path::new("background"));
        cache.account(&a, 3, 8);
        cache.account(&b, 5, 8);
        cache.account(&a, 3, 8);
        let c = cache.reader(Path::new("next"));
        cache.account(&c, 4, 8);
        let retained = |slot| cache.index.lock().unwrap().recent.iter()
            .any(|(entry, _)| Arc::ptr_eq(entry, slot));
        assert!(retained(&a));
        assert!(!retained(&b));
        let hit = cache.reader(Path::new("background"));
        assert!(Arc::ptr_eq(&b, &hit));
        cache.account(&hit, 4, 8);
        assert!(retained(&b));
        assert!(retained(&c));
        assert!(!retained(&a));
        // 同一快照增长时替换原计量，不叠加。
        cache.account(&hit, 5, 8);
        assert_eq!(cache.index.lock().unwrap().recent.len(), 1);
        drop((a, b, c, hit));
        for n in 0..30 {
            let entry = cache.reader(Path::new(&n.to_string()));
            cache.account(&entry, 10, 8);
        }
        let index = cache.index.lock().unwrap();
        assert!(index.slots.len() <= 4);
        assert_eq!(index.recent.len(), 1);
    }

    #[test]
    fn active_reader_keeps_its_slot_without_pinning_old_entries() {
        let cache = RolloutReadCache::<u64, 2>::default();
        let path = Path::new("busy");
        let first = cache.slot(path);
        let weak = Arc::downgrade(&first);
        for n in 0..10 {
            let _other = cache.slot(Path::new(&n.to_string()));
        }
        assert!(Arc::ptr_eq(&first, &cache.reader(path)));
        assert_eq!(cache.index.lock().unwrap().recent.len(), 2);
        drop(first);
        assert!(weak.upgrade().is_none());
        let _new = cache.slot(Path::new("new"));
        assert_eq!(cache.index.lock().unwrap().recent.len(), 2);
    }
}
