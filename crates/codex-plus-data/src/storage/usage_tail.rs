//! 状态栏只缓存提取出的数字、时间和轮次。每次先由适配器重新确认会话和日志路径。
use super::{
    USAGE_TAIL_EVENT_LIMIT, USAGE_TAIL_INITIAL_BYTES, USAGE_TAIL_MAX_BYTES,
    parse_rollout_usage_window,
};
use serde_json::Value;
use std::collections::VecDeque;
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

#[derive(PartialEq)]
struct Stamp {
    identity: (u64, u64),
    modified: SystemTime,
    changed: i128,
    len: u64,
}

impl Stamp {
    fn read(file: &File, metadata: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt;
            i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec())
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
                    HANDLE(file.as_raw_handle()),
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
        Some(Self {
            identity: codex_plus_core::codex_sqlite::opened_file_identity(file).ok()?,
            modified: metadata.modified().ok()?,
            changed,
            len: metadata.len(),
        })
    }
}

const PROBE: usize = 4096;

struct Recent {
    stamp: Stamp,
    saved: Instant,
    checksum: u64,
    events: Vec<Value>,
}

type Slot = Arc<Mutex<Option<Recent>>>;
static SLOTS: Mutex<VecDeque<(PathBuf, Slot)>> = Mutex::new(VecDeque::new());
static HASHER: LazyLock<RandomState> = LazyLock::new(RandomState::new);

fn slot(path: &Path) -> Slot {
    let mut entries = SLOTS.lock().unwrap_or_else(|err| err.into_inner());
    if let Some((_, entry)) = entries.iter().find(|(key, _)| key == path) {
        return Arc::clone(entry);
    }
    if entries.len() >= 8 {
        entries.pop_front();
    }
    let new = Slot::default();
    entries.push_back((path.to_owned(), Arc::clone(&new)));
    new
}

fn read_window(file: &mut File, start: u64, len: u64) -> std::io::Result<Vec<u8>> {
    // 按打开时的长度取一个确定的截面。写者仍在追加也不能越过窗口上限。
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0; (len - start) as usize];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn read_rollout_usage_tail(path: &Path) -> anyhow::Result<Vec<Value>> {
    let slot = slot(path);
    let mut recent = slot.lock().unwrap_or_else(|err| err.into_inner());
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    let len = metadata.len();
    let stamp = Stamp::read(&file, &metadata);
    if let Some(hit) = recent.as_ref()
        && hit.saved.elapsed() < Duration::from_secs(30)
        && Some(&hit.stamp) == stamp.as_ref()
    {
        // 活跃写者可能尚未刷新写入时间，额外核对最新一段字节。命中不延长有效期。
        let tail = read_window(&mut file, len.saturating_sub(PROBE as u64), len)?;
        if HASHER.hash_one(&tail[..]) == hit.checksum {
            return Ok(hit.events.clone());
        }
    }
    *recent = None;
    let mut window = USAGE_TAIL_INITIAL_BYTES;
    loop {
        let start = len.saturating_sub(window);
        let bytes = read_window(&mut file, start, len)?;
        let events = parse_rollout_usage_window(&bytes, start, USAGE_TAIL_EVENT_LIMIT);
        // 至少两条事件和真实轮次边界才能计算输出吞吐。累计量不能代替轮次。
        let latest_turn_known = events
            .last()
            .and_then(|event| event["turn_id"].as_str())
            .is_some();
        if events.len() >= 2 && latest_turn_known || start == 0 || window >= USAGE_TAIL_MAX_BYTES {
            if let Some(stamp) = stamp
                && events.iter().all(|event| ["t", "turn_id"].iter().all(|key| {
                    event[*key].as_str().is_none_or(|text| text.len() <= 256)
                }))
            {
                *recent = Some(Recent {
                    stamp,
                    saved: Instant::now(),
                    checksum: HASHER.hash_one(&bytes[bytes.len().saturating_sub(PROBE)..]),
                    events: events.clone(),
                });
            }
            return Ok(events);
        }
        window = (window * 4).min(USAGE_TAIL_MAX_BYTES);
    }
}
