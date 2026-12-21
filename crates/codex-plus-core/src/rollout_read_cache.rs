//! 历史查询和实时用量分别缓存解析结果，共用按路径串行读取的淘汰规则。
use std::collections::{HashMap, VecDeque};
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

type Slot<T> = Mutex<Option<T>>;

pub struct RolloutReadCache<T, const LIMIT: usize> {
    slots: HashMap<PathBuf, Weak<Slot<T>>>,
    recent: VecDeque<(Arc<Slot<T>>, u64)>,
}

impl<T, const LIMIT: usize> Default for RolloutReadCache<T, LIMIT> {
    fn default() -> Self {
        Self { slots: HashMap::new(), recent: VecDeque::new() }
    }
}

impl<T, const LIMIT: usize> RolloutReadCache<T, LIMIT> {
    /// 返回槽后再加槽锁，不能让大文件的读取阻塞其他路径。
    pub fn slot(&mut self, path: &Path) -> Arc<Slot<T>> {
        if let Some(slot) = self.slots.get(path).and_then(Weak::upgrade) {
            // 常读的前台会话不能因为较早建档而先被后台预热挤出。
            if let Some(index) = self.recent.iter().position(|(entry, _)| Arc::ptr_eq(entry, &slot))
                && index + 1 < self.recent.len()
                && let Some(entry) = self.recent.remove(index)
            {
                self.recent.push_back(entry);
            }
            return slot;
        }
        // 只持有 LIMIT 个强引用。被挤出的槽若仍有人在读，仍能找到同一把锁。
        if self.recent.len() >= LIMIT {
            self.recent.pop_front();
        }
        // 按内存淘汰时，强引用队列可能一直未满，弱引用目录仍需清理。
        if self.slots.len() >= LIMIT {
            self.slots.retain(|_, slot| slot.strong_count() > 0);
        }
        let slot = Arc::new(Mutex::new(None));
        self.slots.insert(path.to_path_buf(), Arc::downgrade(&slot));
        if LIMIT != 0 {
            self.recent.push_back((Arc::clone(&slot), 0));
        }
        slot
    }

    /// 只限缓存持有的旧快照。单份超过预算时仍保留最新一份，避免每次轮询重读。
    /// 返回淘汰项，让调用方在释放索引锁后再析构大对象。全程不尝试获取其他槽锁。
    pub(crate) fn account(
        &mut self,
        slot: &Arc<Slot<T>>,
        weight: u64,
        budget: u64,
    ) -> Vec<Arc<Slot<T>>> {
        let Some((_, previous)) = self.recent.iter_mut().find(|(entry, _)| Arc::ptr_eq(entry, slot)) else {
            // 读取期间已被逐出，调用方的快照仍有效。
            return Vec::new();
        };
        *previous = weight;
        let mut remaining = budget;
        let keep = self.recent.iter().rev().take_while(|(_, cost)| {
            if *cost > remaining {
                return false;
            }
            remaining -= *cost;
            true
        }).count().max(1);
        let remove = self.recent.len() - keep;
        self.recent.drain(..remove).map(|(entry, _)| entry).collect()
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
    fn byte_budget_keeps_recent_hits_and_respects_readers_during_eviction() {
        let mut cache = RolloutReadCache::<u64, 4>::default();
        let a = cache.slot(Path::new("active"));
        let b = cache.slot(Path::new("background"));
        assert!(cache.account(&a, 3, 8).is_empty());
        assert!(cache.account(&b, 5, 8).is_empty());
        assert!(Arc::ptr_eq(&a, &cache.slot(Path::new("active"))));
        let c = cache.slot(Path::new("next"));
        let evicted = cache.account(&c, 4, 8);
        assert_eq!(evicted.len(), 1);
        assert!(Arc::ptr_eq(&b, &evicted[0]));
        drop(evicted);
        assert!(Arc::ptr_eq(&b, &cache.slot(Path::new("background"))));
        assert_eq!(cache.recent.len(), 2);
        // 同一快照增长时替换原计量，不叠加。
        assert!(cache.account(&c, 5, 8).is_empty());
        assert_eq!(cache.account(&c, 19, 8).len(), 1);
        assert!(Arc::ptr_eq(&cache.recent[0].0, &c));
        drop((a, b, c));
        for n in 0..30 {
            let entry = cache.slot(Path::new(&n.to_string()));
            drop(cache.account(&entry, 10, 8));
        }
        assert!(cache.slots.len() <= 4);
        assert_eq!(cache.recent.len(), 1);
    }

    #[test]
    fn active_reader_keeps_its_slot_without_pinning_old_entries() {
        let mut cache = RolloutReadCache::<u64, 2>::default();
        let path = Path::new("busy");
        let first = cache.slot(path);
        let weak = Arc::downgrade(&first);
        for n in 0..10 {
            let _other = cache.slot(Path::new(&n.to_string()));
        }
        assert!(Arc::ptr_eq(&first, &cache.slot(path)));
        assert_eq!(cache.recent.len(), 2);
        assert_eq!(cache.slots.len(), 3);
        drop(first);
        assert!(weak.upgrade().is_none());
        let _new = cache.slot(Path::new("new"));
        assert_eq!(cache.slots.len(), 2);
    }
}
