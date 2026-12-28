//! #3858：同一个 rollout 的读取串行，其他会话各自进行。追加只解析上次完整换行后的内容。
//! 文件身份、长度、时间和抽样不再符合追加特征时重新解析，绝不沿用另一份文件的进度。
use super::{native, parse_rollout_event};
use crate::rollout_history::{self, Segment};
use crate::rollout_read_cache::{RolloutReadCache, RolloutStamp, prefix_signature};
use anyhow::{Context, ensure};
use serde_json::Value;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::{Arc, LazyLock};

static CACHE: LazyLock<RolloutReadCache<CachedEvents, 64>> = LazyLock::new(Default::default);
// #3362：20 个长会话的订阅首刷就可能留下数百 MiB。按解析后的事件估算缓存占用，
// 图像等不会进入事件的内容不计。仅决定旧缓存何时释放，不截断行、不限制可读取的历史。
const CACHE_BUDGET: u64 = 64 * 1024 * 1024;
// 订阅回补每页 32 条。即使游标已到末尾，仍可直接回看最近两页。
const TAIL_PAGE: usize = 64;

fn event_weight(events: &[Value]) -> u64 {
    // 按小型 JSON 对象的估算开销计量，嵌套用量的 total、last 各占一份。
    // 额外计算动态字符串和数组，只遍历本次新增或移除的事件。
    fn estimate(value: &Value) -> u64 {
        match value {
            Value::String(text) => text.capacity() as u64,
            Value::Object(map) => 768 + map.iter()
                .map(|(key, value)| key.len() as u64 + estimate(value)).sum::<u64>(),
            Value::Array(items) => {
                (items.capacity() * std::mem::size_of::<Value>()) as u64 + event_weight(items)
            }
            _ => 0,
        }
    }
    events.iter().map(estimate).sum()
}

#[derive(Default, Clone)]
struct Checkpoint {
    offset: u64,
    next_seq: usize,
    state: native::State,
}

struct CachedEvents {
    id: String,
    ancestors: Vec<(Segment, RolloutStamp)>,
    stamp: RolloutStamp,
    anchors: u64,
    checkpoint: Checkpoint,
    first_seq: usize,
    // 全量查询建立的快照后续仍支持前翻；仅订阅尾部的窗口可随游标前移。
    keep_full: bool,
    weight: u64,
    events: Arc<Vec<Value>>,
}

#[cfg(test)]
thread_local! {
    static PARSED_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

struct EventBuffer<'a> {
    id: &'a str,
    first_seq: usize,
    required_from: usize,
    state: native::State,
    events: Vec<Value>,
}

impl EventBuffer<'_> {
    fn accept(&mut self, event: &Value) {
        // 即使只读尾部，也要跨分片确定 turn 和绝对 seq。分批释放请求范围之外的旧事件。
        if self.events.len() >= 2 * TAIL_PAGE && self.required_from.saturating_sub(self.first_seq) >= TAIL_PAGE {
            self.events.drain(..TAIL_PAGE);
            self.first_seq += TAIL_PAGE;
        }
        parse_rollout_event(event, self.id, self.first_seq, &mut self.state, &mut self.events);
    }

    fn checkpoint(&self, offset: u64, state: native::State) -> Checkpoint {
        Checkpoint { offset, next_seq: self.first_seq + self.events.len(), state }
    }

    fn finish(mut self, offset: u64) -> (Checkpoint, usize, Vec<Value>) {
        let state = std::mem::take(&mut self.state);
        (self.checkpoint(offset, state), self.first_seq, self.events)
    }
}

fn read_delta(
    file: &mut File,
    len: u64,
    id: &str,
    segments: &[Segment],
    append: Option<Checkpoint>,
    required_from: usize,
) -> anyhow::Result<(Checkpoint, usize, Vec<Value>)> {
    let (leaf, parents) = segments.split_last().context("会话缺少当前分片")?;
    let rebuild = append.is_none();
    let start = append.unwrap_or_default();
    let mut buffer = EventBuffer {
        id,
        first_seq: start.next_seq,
        required_from,
        state: start.state,
        events: Vec::new(),
    };
    if rebuild {
        for parent in parents {
            rollout_history::visit_segment(parent, id, |event| {
                buffer.accept(event);
                Ok(())
            })?;
        }
    }
    file.seek(SeekFrom::Start(start.offset))?;
    let compressed = rollout_history::compressed(&leaf.path);
    let source = file.take(len - start.offset);
    let input: Box<dyn Read + '_> = if compressed {
        Box::new(zstd::stream::read::Decoder::new(source)?)
    } else {
        Box::new(source)
    };
    let mut reader = BufReader::with_capacity(64 * 1024, input);
    if leaf.has_inherited_snapshot {
        rollout_history::visit_segment_lines(leaf, id, reader, |event, _| {
            buffer.accept(event);
            Ok(())
        })?;
        return Ok(buffer.finish(len));
    }
    let mut line = Vec::new();
    let mut position = start.offset;
    while compressed || position < len {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if compressed && read == 0 {
            break;
        }
        ensure!(read > 0, "读取会话时文件已截短");
        #[cfg(test)]
        PARSED_BYTES.with(|bytes| bytes.set(bytes.get() + read as u64));
        // 只有未换行的末行需复制解析状态，下一次追加从这一行前的调用关联和 seq 重新开始。
        let pending = (line.last() != Some(&b'\n')).then(|| buffer.checkpoint(position, buffer.state.clone()));
        match std::str::from_utf8(&line) {
            Ok(text) => {
                if let Ok(event) = serde_json::from_str::<Value>(text) {
                    if let Some(owner) = rollout_history::session_meta_id(&event) {
                        ensure!(owner == id, "rollout belongs to another session");
                    }
                    buffer.accept(&event);
                }
            }
            Err(error) if pending.is_some() && error.error_len().is_none() => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(checkpoint) = pending {
            return Ok((checkpoint, buffer.first_seq, buffer.events));
        }
        position += read as u64;
    }
    Ok(buffer.finish(position))
}

fn ancestor_stamps(parents: &[Segment]) -> std::io::Result<Vec<(Segment, RolloutStamp)>> {
    parents.iter().map(|parent| {
        let file = File::open(&parent.path)?;
        Ok((parent.clone(), RolloutStamp::read(&file)?))
    }).collect()
}

/// 返回缓存起始序号和事件。要求更早的序号时从原文重建，不能把缓存首项当成 seq 0。
pub(super) fn history_window(
    mut file: File,
    id: &str,
    segments: &[Segment],
    required_from: usize,
) -> anyhow::Result<(usize, Arc<Vec<Value>>)> {
    let (leaf, parents) = segments.split_last().context("会话缺少当前分片")?;
    let path = &leaf.path;
    let slot = CACHE.reader(path);
    let mut cached = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (Ok(stamp), Ok(ancestors)) = (RolloutStamp::read(&file), ancestor_stamps(parents)) else {
        // 文件系统无法提供可靠标识时也要能读，宁可不复用。
        *cached = None;
        CACHE.account(&slot, 0, CACHE_BUDGET);
        let len = file.metadata()?.len();
        let (_, first, events) = read_delta(&mut file, len, id, segments, None, required_from)?;
        return Ok((first, Arc::new(events)));
    };
    let len = stamp.len;
    let mut append = None;
    let mut keep_full = required_from == 0;
    if let Some(old) = cached.as_mut().filter(|old| {
        old.id == id && old.ancestors == ancestors && old.stamp.identity == stamp.identity
            && old.first_seq <= required_from
    }) {
        if old.stamp == stamp && prefix_signature(&mut file, len)? == old.anchors {
            old.keep_full |= keep_full;
            CACHE.account(&slot, old.weight, CACHE_BUDGET);
            return Ok((old.first_seq, Arc::clone(&old.events)));
        }
        if !rollout_history::compressed(path) && !leaf.has_inherited_snapshot
            && old.stamp.len < len && old.stamp.modified <= stamp.modified
            && prefix_signature(&mut file, old.stamp.len)? == old.anchors
        {
            keep_full |= old.keep_full;
            append = Some(old.checkpoint.clone());
        }
    }
    let base = append.as_ref().map(|checkpoint| checkpoint.next_seq);
    let trim_before = if keep_full { 0 } else { required_from };
    let (checkpoint, mut first_seq, delta) = read_delta(
        &mut file, len, id, segments, append, trim_before,
    )?;
    let signature = prefix_signature(&mut file, len)?;
    let after = RolloutStamp::read(&file)?;
    ensure!(
        (after.len > len || after == stamp) && ancestor_stamps(parents)? == ancestors,
        "读取会话时文件已被改写"
    );
    // 上述读取全部成功后才发布。并行查询仍持有旧快照时由 Arc 保留它的完整内容。
    // 追加只计算新事件和上次末尾的未提交行。每次重新统计整份历史会抵消增量读取。
    let mut weight = event_weight(&delta);
    let events = if base == Some(first_seq) {
        // 续读起点正好衔接上次已提交的位置。仅保留当前查询和后续回补需要的旧前缀。
        let old = cached.take().expect("追加已有快照");
        let committed = first_seq - old.first_seq;
        let removable = committed.saturating_sub(TAIL_PAGE).min(trim_before.saturating_sub(old.first_seq));
        let drop_count = removable / TAIL_PAGE * TAIL_PAGE;
        first_seq = old.first_seq + drop_count;
        let removed = event_weight(&old.events[..drop_count]) + event_weight(&old.events[committed..]);
        weight += old.weight.saturating_sub(removed);
        let mut events = old.events;
        if let Some(data) = Arc::get_mut(&mut events) {
            data.truncate(committed);
            data.drain(..drop_count);
            data.extend(delta);
            events
        } else {
            // 仍有并行读者时只复制还需保留的区间，避开整份历史的临时副本。
            let mut next = events[drop_count..committed].to_vec();
            next.extend(delta);
            Arc::new(next)
        }
    } else {
        // 整份重建，或一次追加已足够覆盖请求且流式读取已跳过更早的事件。
        Arc::new(delta)
    };
    *cached = Some(CachedEvents {
        id: id.to_owned(),
        ancestors,
        stamp,
        anchors: signature,
        checkpoint,
        first_seq,
        keep_full,
        weight,
        events: Arc::clone(&events),
    });
    CACHE.account(&slot, weight, CACHE_BUDGET);
    Ok((first_seq, events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::path::Path;

    fn cached_rollout_window(path: &Path, required_from: usize) -> anyhow::Result<(usize, Arc<Vec<Value>>)> {
        let history = rollout_history::HistoryIndex::default().resolve("test", path)?;
        history_window(File::open(path)?, "test", &history.segments, required_from)
    }

    fn cached_rollout_events(path: &Path) -> anyhow::Result<Arc<Vec<Value>>> {
        Ok(cached_rollout_window(path, 0)?.1)
    }

    fn cached_rollout_tail(path: &Path) -> anyhow::Result<Arc<Vec<Value>>> {
        Ok(cached_rollout_window(path, usize::MAX)?.1)
    }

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
    fn cold_tail_keeps_absolute_sequences_on_append_and_can_expand_to_an_older_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tail.jsonl");
        let content = format!("{}\n{}{}", turn("first"), format!("{}\n", message("old")).repeat(600), message("last"));
        std::fs::write(&path, &content).unwrap();
        let tail = cached_rollout_tail(&path).unwrap();
        assert!(tail.len() <= 128);
        assert_eq!(tail.last().unwrap()["seq"], 601);
        let unfinished = message("last").len() as u64;
        PARSED_BYTES.with(|bytes| bytes.set(0));
        let (first, events) = cached_rollout_window(&path, 602).unwrap();
        assert_eq!(first + events.len(), 602);
        assert!(Arc::ptr_eq(&tail, &events));
        assert_eq!(PARSED_BYTES.with(|bytes| bytes.get()), 0);
        let extra = format!("\n{}\n{}\n{}\n", message("continued"), turn("second"), message("new"));
        append(&path, extra.as_bytes());
        let (start, more) = cached_rollout_window(&path, 602).unwrap();
        assert_eq!(PARSED_BYTES.with(|bytes| bytes.get()), unfinished + extra.len() as u64);
        assert_eq!(start, first);
        assert_eq!(more[602 - start]["data"]["turn"], "first");
        assert_eq!(more[604 - start]["data"]["turn"], "second");
        let (early, older) = cached_rollout_window(&path, 130).unwrap();
        assert!(early <= 130);
        assert_eq!(older[130 - early]["seq"], 130);
        let all = cached_rollout_events(&path).unwrap();
        assert_eq!(all.len(), 605);
        assert_eq!(all[0]["type"], "turn/start");
        assert_eq!(all[start..], more[..]);
        assert!(Arc::ptr_eq(&all, &cached_rollout_tail(&path).unwrap()));
        assert_eq!(tail.last().unwrap()["seq"], 601);
    }

    #[test]
    fn repeated_watch_and_large_bursts_can_reread_earlier_events_without_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("growth.jsonl");
        std::fs::write(&path, format!("{}\n", turn("t"))).unwrap();
        assert_eq!(cached_rollout_tail(&path).unwrap().len(), 1);
        let mut next = 1;
        for count in [64, 80, 16, 700, 1, 7] {
            let extra: String = (next..next + count).map(|n| format!("{}\n", message(&n.to_string()))).collect();
            append(&path, extra.as_bytes());
            let (first, fresh) = cached_rollout_window(&path, next).unwrap();
            assert_eq!(fresh[next - first..].len(), count);
            for (index, row) in fresh[next - first..].iter().enumerate() {
                assert_eq!(row["seq"], next + index);
                assert_eq!(row["data"]["text"], (next + index).to_string());
                assert_eq!(row["data"]["turn"], "t");
            }
            next += count;
        }
        PARSED_BYTES.with(|bytes| bytes.set(0));
        let tail = cached_rollout_tail(&path).unwrap();
        assert!(tail.len() <= 2 * TAIL_PAGE);
        assert_eq!(tail.last().unwrap()["seq"], next - 1);
        assert_eq!(PARSED_BYTES.with(|bytes| bytes.get()), 0);
        append(&path, format!("{}\n", message("bulk")).repeat(500).as_bytes());
        let final_tail = cached_rollout_tail(&path).unwrap();
        assert!(final_tail.len() <= 2 * TAIL_PAGE);
        assert_eq!(final_tail.last().unwrap()["seq"], next + 499);
        assert_eq!(cached_rollout_events(&path).unwrap().len(), next + 500);
        // 全量读取后，订阅追加不再挤掉仍可回看的历史。
        let one = format!("{}\n", message("final"));
        append(&path, one.as_bytes());
        PARSED_BYTES.with(|bytes| bytes.set(0));
        assert_eq!(cached_rollout_tail(&path).unwrap().last().unwrap()["seq"], next + 500);
        assert_eq!(cached_rollout_events(&path).unwrap().len(), next + 501);
        assert_eq!(PARSED_BYTES.with(|bytes| bytes.get()), one.len() as u64);
    }

    #[test]
    fn nested_token_usage_counts_towards_the_budget() {
        let simple = json!({"type":"token/usage","data":{"turn":"t"}});
        let nested = json!({"type":"token/usage","data":{
            "turn":"t", "last":{"input":12}, "total":{"input":47}
        }});
        assert!(event_weight(&[nested]) >= event_weight(&[simple]) + 2 * 768);
    }

    #[test]
    fn cache_weight_only_counts_the_latest_form_of_an_unterminated_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weights.jsonl");
        std::fs::write(&path, message(&"界".repeat(2048))).unwrap();
        let check = || {
            let events = cached_rollout_events(&path).unwrap();
            let slot = CACHE.reader(&path);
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
