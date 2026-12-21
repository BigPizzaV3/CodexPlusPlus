//! #3858：同一个 rollout 的读取串行，其他会话各自进行。追加只解析上次完整换行后的内容。
//! 文件身份、长度、时间和抽样不再符合追加特征时重新解析，绝不沿用另一份文件的进度。
use super::parse_rollout_line;
use crate::rollout_read_cache::{RolloutReadCache, change_stamp};
use anyhow::{Context, ensure};
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::Hasher;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

static CACHE: LazyLock<Mutex<RolloutReadCache<CachedEvents, 64>>> = LazyLock::new(Default::default);
// #3362：20 个长会话的订阅首刷就可能留下数百 MiB。按解析后的事件估算缓存占用，
// 图像等不会进入事件的内容不计。仅决定旧缓存何时释放，不截断行、不限制可读取的历史。
const CACHE_BUDGET: u64 = 64 * 1024 * 1024;

fn event_weight(events: &[Value]) -> u64 {
    // 估算两层 JSON 对象、键和固定字段。动态文本、工具输入输出等另计实际字节。
    const PER_EVENT: u64 = 1536;
    events.iter().map(|event| {
        let strings = event["data"].as_object().into_iter().flat_map(|data| data.values())
            .filter_map(Value::as_str)
            .map(|text| text.len() as u64)
            .sum::<u64>();
        PER_EVENT + strings
    }).sum()
}

#[derive(Default, Clone)]
struct Checkpoint {
    offset: u64,
    next_seq: usize,
    turn: String,
}

struct CachedEvents {
    identity: (u64, u64),
    len: u64,
    modified: SystemTime,
    changed: Option<i128>,
    anchors: u64,
    checkpoint: Checkpoint,
    weight: u64,
    events: Arc<Vec<Value>>,
}

// 只保存片段的校验值，不另存原始会话内容。小文件覆盖全文，长文件校验头、中、尾。
// 同一文件原地截短又长过旧长度时，单看文件身份和长度不足以判断。
fn anchors(file: &mut File, len: u64) -> std::io::Result<u64> {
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

#[cfg(test)]
thread_local! {
    static PARSED_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn read_delta(
    file: &mut File,
    len: u64,
    start: Checkpoint,
) -> anyhow::Result<(Checkpoint, Vec<Value>)> {
    file.seek(SeekFrom::Start(start.offset))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file.take(len - start.offset));
    let mut line = Vec::new();
    let mut position = start.offset;
    let mut turn = start.turn;
    let mut delta = Vec::new();
    while position < len {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        ensure!(read > 0, "读取会话时文件已截短");
        #[cfg(test)]
        PARSED_BYTES.with(|bytes| bytes.set(bytes.get() + read as u64));
        if line.last() != Some(&b'\n') {
            // 保持原有无末尾换行也能读出完整 JSON 的行为，但不提交这一行的解析位置。
            // 接着写入时从行首重读，连同 turn 和 seq 一起回滚，避免重复和漏计。
            let checkpoint = Checkpoint {
                offset: position,
                next_seq: start.next_seq + delta.len(),
                turn: turn.clone(),
            };
            match std::str::from_utf8(&line) {
                Ok(text) => parse_rollout_line(text, start.next_seq, &mut turn, &mut delta),
                Err(error) if error.error_len().is_none() => {}
                Err(error) => return Err(error.into()),
            }
            return Ok((checkpoint, delta));
        }
        parse_rollout_line(std::str::from_utf8(&line)?, start.next_seq, &mut turn, &mut delta);
        position += read as u64;
    }
    let checkpoint = Checkpoint {
        offset: position,
        next_seq: start.next_seq + delta.len(),
        turn,
    };
    Ok((checkpoint, delta))
}

pub(super) fn cached_rollout_events(path: &Path) -> anyhow::Result<Arc<Vec<Value>>> {
    let slot = CACHE.lock().unwrap_or_else(|err| err.into_inner()).slot(path);
    let mut cached = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut file = File::open(path).with_context(|| format!("无法读取 rollout {}", path.display()))?;
    let metadata = file.metadata()?;
    let len = metadata.len();
    let (Ok(identity), Ok(modified)) = (
        crate::codex_sqlite::opened_file_identity(&file),
        metadata.modified(),
    ) else {
        // 文件系统无法提供可靠标识时也要能读，宁可不复用。
        *cached = None;
        let (_, events) = read_delta(&mut file, len, Checkpoint::default())?;
        return Ok(Arc::new(events));
    };
    let changed = change_stamp(&file, &metadata);
    let mut append = None;
    if let Some(old) = cached.as_ref().filter(|old| old.identity == identity) {
        if old.len == len
            && old.modified == modified
            && old.changed == changed
            && anchors(&mut file, len)? == old.anchors
        {
            return Ok(Arc::clone(&old.events));
        }
        if old.len < len && old.modified <= modified && anchors(&mut file, old.len)? == old.anchors {
            append = Some(old.checkpoint.clone());
        }
    }
    let base = append.as_ref().map(|checkpoint| checkpoint.next_seq);
    let (checkpoint, delta) = read_delta(&mut file, len, append.unwrap_or_default())?;
    let signature = anchors(&mut file, len)?;
    let after = file.metadata()?;
    ensure!(
        after.len() > len
            || (after.len() == len
                && after.modified()? == modified
                && change_stamp(&file, &after) == changed),
        "读取会话时文件已被改写"
    );
    // 上述读取全部成功后才发布。并行查询仍持有旧快照时由 Arc 保留它的完整内容。
    // 追加只计算新事件和上次末尾的未提交行。每次重新统计整份历史会抵消增量读取。
    let mut weight = event_weight(&delta);
    let events = if let Some(base) = base {
        let old = cached.take().expect("追加已有快照");
        weight += old.weight.saturating_sub(event_weight(&old.events[base..]));
        let mut events = old.events;
        let data = Arc::make_mut(&mut events);
        data.truncate(base);
        data.extend(delta);
        events
    } else {
        Arc::new(delta)
    };
    *cached = Some(CachedEvents {
        identity,
        len,
        modified,
        changed,
        anchors: signature,
        checkpoint,
        weight,
        events: Arc::clone(&events),
    });
    let retired = CACHE.lock().unwrap_or_else(|err| err.into_inner())
        .account(&slot, weight, CACHE_BUDGET);
    drop(cached);
    drop(retired);
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn turn(id: &str) -> String {
        json!({"type":"turn_context","payload":{"turn_id":id}}).to_string()
    }

    fn message(text: &str) -> String {
        json!({"type":"response_item","payload":{
            "type":"message","role":"user","content":[{"type":"input_text","text":text}]
        }}).to_string()
    }

    fn append(path: &Path, bytes: &[u8]) {
        std::fs::OpenOptions::new().append(true).open(path).unwrap().write_all(bytes).unwrap();
    }

    #[test]
    fn append_reuses_complete_lines_and_preserves_seq_turn_and_previous_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("append.jsonl");
        let prefix = format!("{}\r\n{}\n", turn("one"), message("x")).repeat(150);
        std::fs::write(&path, &prefix).unwrap();
        let first = cached_rollout_events(&path).unwrap();
        assert_eq!(first.len(), 151);
        PARSED_BYTES.with(|count| count.set(0));
        let delta = format!("{}\n{}\n{}\n{}\n", turn("one"), message("y"), turn("two"), message("z"));
        append(&path, delta.as_bytes());
        let next = cached_rollout_events(&path).unwrap();
        assert_eq!(PARSED_BYTES.with(|count| count.get()), delta.len() as u64);
        assert_eq!(first.len(), 151);
        assert_eq!(next.len(), 154);
        assert_eq!(next[151]["data"]["turn"], "one");
        assert_eq!(next[152]["type"], "turn/start");
        assert_eq!(next[153]["data"]["turn"], "two");
        for (seq, event) in next.iter().enumerate() {
            assert_eq!(event["seq"], seq);
        }
        assert!(Arc::ptr_eq(&next, &cached_rollout_events(&path).unwrap()));
    }

    #[test]
    fn unfinished_utf8_and_json_are_replayed_from_the_previous_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.jsonl");
        std::fs::write(&path, turn("one")).unwrap();
        assert_eq!(cached_rollout_events(&path).unwrap().len(), 1);
        let text = message("中文");
        let split = text.find('中').unwrap() + 1;
        append(&path, b"\ninvalid-json\n");
        append(&path, &text.as_bytes()[..split]);
        assert_eq!(cached_rollout_events(&path).unwrap().len(), 1);
        append(&path, &text.as_bytes()[split..]);
        let snapshot = cached_rollout_events(&path).unwrap();
        assert_eq!(snapshot[1]["data"]["text"], "中文");
        append(&path, b"\n");
        assert_eq!(*snapshot, *cached_rollout_events(&path).unwrap());
        append(&path, b"\xff\n");
        assert!(cached_rollout_events(&path).is_err());
        assert!(cached_rollout_events(&path).is_err());
        std::fs::write(&path, format!("{}\n", message("restored"))).unwrap();
        let restored = cached_rollout_events(&path).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0]["data"]["turn"], "");
    }

    #[test]
    fn replacement_and_truncate_then_growth_reset_the_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rotate.jsonl");
        let record = |label: &str| format!("{}\n{}\n", turn(label), message(label));
        std::fs::write(&path, record("aaa")).unwrap();
        let before = cached_rollout_events(&path).unwrap();
        let original_time = path.metadata().unwrap().modified().unwrap();
        std::fs::rename(&path, dir.path().join("previous.jsonl")).unwrap();
        std::fs::write(&path, record("bbb")).unwrap();
        File::options().write(true).open(&path).unwrap().set_modified(original_time).unwrap();
        assert_eq!(before[1]["data"]["text"], "aaa");
        assert_eq!(cached_rollout_events(&path).unwrap()[1]["data"]["text"], "bbb");
        std::fs::write(&path, record("new-longer")).unwrap();
        let after = cached_rollout_events(&path).unwrap();
        assert_eq!(after.len(), 2);
        assert_eq!(after[1]["data"]["turn"], "new-longer");
        assert_eq!(after[1]["data"]["text"], "new-longer");
        std::fs::write(&path, "").unwrap();
        assert!(cached_rollout_events(&path).unwrap().is_empty());
        append(&path, message("after").as_bytes());
        let last = cached_rollout_events(&path).unwrap();
        assert_eq!(last[0]["seq"], 0);
        assert_eq!(last[0]["data"]["turn"], "");
    }

    #[test]
    fn same_length_rewrite_with_restored_mtime_is_not_a_hit() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rewrite.jsonl");
        std::fs::write(&path, format!("{}\n", message("old")))?;
        let original = path.metadata()?;
        let before = cached_rollout_events(&path)?;
        std::fs::write(&path, format!("{}\n", message("new")))?;
        let file = File::options().write(true).open(&path)?;
        file.set_modified(original.modified()?)?;
        assert_eq!(file.metadata()?.len(), original.len());
        assert_eq!(before[0]["data"]["text"], "old");
        assert_eq!(cached_rollout_events(&path)?[0]["data"]["text"], "new");
        Ok(())
    }

    #[test]
    fn cache_weight_only_counts_the_latest_form_of_an_unterminated_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weights.jsonl");
        std::fs::write(&path, message(&"界".repeat(2048))).unwrap();
        let check = || {
            let events = cached_rollout_events(&path).unwrap();
            let slot = CACHE.lock().unwrap().slot(&path);
            assert_eq!(slot.lock().unwrap().as_ref().unwrap().weight, event_weight(&events));
            events
        };
        let first = check();
        assert!(event_weight(&first) >= 6144);
        append(&path, b"\n");
        assert_eq!(check(), first);
        append(&path, format!("{}\n", message("new")).as_bytes());
        assert_eq!(check().len(), 2);
        std::fs::write(&path, format!("{}\n", message("short"))).unwrap();
        assert!(event_weight(&check()) < event_weight(&first));
    }

    #[test]
    fn readers_of_the_same_path_reuse_one_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.jsonl");
        let content = format!("{}\n", message("a")).repeat(100);
        std::fs::write(&path, &content).unwrap();
        let barrier = std::sync::Barrier::new(6);
        let bytes: u64 = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..6).map(|_| scope.spawn(|| {
                barrier.wait();
                assert_eq!(cached_rollout_events(&path).unwrap().len(), 100);
                PARSED_BYTES.with(|count| count.get())
            })).collect();
            readers.into_iter().map(|reader| reader.join().unwrap()).sum()
        });
        assert_eq!(bytes, content.len() as u64);
    }
}
