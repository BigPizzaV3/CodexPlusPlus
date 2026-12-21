//! 历史查询和实时用量分别缓存解析结果，共用按路径串行读取的淘汰规则。
use std::collections::{HashMap, VecDeque};
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

type Slot<T> = Mutex<Option<T>>;

pub struct RolloutReadCache<T, const LIMIT: usize> {
    slots: HashMap<PathBuf, Weak<Slot<T>>>,
    recent: VecDeque<Arc<Slot<T>>>,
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
            return slot;
        }
        // 只持有 LIMIT 个强引用。被挤出的槽若仍有人在读，仍能找到同一把锁。
        if self.recent.len() >= LIMIT {
            self.recent.pop_front();
            self.slots.retain(|_, slot| slot.strong_count() > 0);
        }
        let slot = Arc::new(Mutex::new(None));
        self.slots.insert(path.to_path_buf(), Arc::downgrade(&slot));
        if LIMIT != 0 {
            self.recent.push_back(Arc::clone(&slot));
        }
        slot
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
