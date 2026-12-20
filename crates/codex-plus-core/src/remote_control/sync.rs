//! 普通会话的增量推送。只在客户端声明支持时启用；旧网页仍收完整 view。
//! 一次只允许一个待确认的更新，慢设备落后时由 watch 保留最新状态，不堆积中间帧。

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct ViewStream {
    previous: Vec<Value>,
    prefix: String,
    seq: u64,
    pending: Option<Instant>,
}

// 只为已完成的前缀生成摘要。最后一轮通常还在流式输出，重连时重新下发它。
pub(super) fn prefix_id(view: &Value) -> String {
    let Some(turns) = view["turns"].as_array().filter(|t| t.len() > 1) else {
        return String::new();
    };
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &(&view["threadId"], &turns[..turns.len() - 1])).unwrap();
    format!("{:x}", hash.finalize())
}

impl ViewStream {
    pub fn ready(&self) -> bool {
        self.pending.is_none()
    }

    pub fn stalled(&self) -> bool {
        self.pending.is_some_and(|since| since.elapsed() > Duration::from_secs(30))
    }

    pub fn ack(&mut self, seq: u64) {
        if self.seq == seq {
            self.pending = None;
        }
    }

    /// 只在新连接第一帧使用客户端游标。用当前数据重建旧正文并核对摘要，
    /// 通过后沿用原序号和已有的增量算法。服务器不跨连接留存会话副本。
    pub fn resumable_frame(
        &mut self,
        view: Value,
        have: Option<&str>,
        cursor: &str,
        last_seq: Option<&str>,
    ) -> Value {
        if self.seq == 0
            && let Some(seq) = last_seq.and_then(|raw| raw.parse::<u32>().ok()).filter(|n| *n > 0)
            && let Some(turns) = view["turns"].as_array()
            && let Some(last) = turns.last()
            && let Some((bytes, _)) = cursor.split_once('.')
            && let Ok(bytes) = bytes.parse::<usize>()
            && let Some((index, text)) = last_text(last)
            && let Some(prior) = text.get(..bytes)
        {
            let prefix = prefix_id(&view);
            let mut previous = last.clone();
            previous["items"][index]["text"] = json!(prior);
            if have.unwrap_or_default() == prefix
                && resume_cursor(&view["threadId"], &prefix, &previous, seq.into()).as_deref() == Some(cursor)
            {
                self.seq = seq.into();
                self.prefix = prefix;
                self.previous = turns[..turns.len() - 1].to_vec();
                self.previous.push(previous);
            }
        }
        let thread = view["threadId"].clone();
        let mut frame = self.frame(view, have);
        if let Some(last) = self.previous.last()
            && let Some(next) = resume_cursor(&thread, &self.prefix, last, self.seq)
        {
            frame["cursor"] = json!(next);
        }
        frame
    }

    pub fn frame(&mut self, mut view: Value, have: Option<&str>) -> Value {
        let turns = view["turns"].as_array().map(Vec::as_slice).unwrap_or_default();
        let base = self.seq;
        let mut keep = turns.iter().zip(&self.previous).take_while(|(a, b)| a == b).count();
        if base == 0 || turns.len() != self.previous.len() || keep < turns.len().saturating_sub(1) {
            self.prefix = prefix_id(&view);
        }
        self.seq += 1;
        self.pending = Some(Instant::now());
        let seq = self.seq;
        if base == 0 && (self.prefix.is_empty() || have != Some(&self.prefix)) {
            self.previous = turns.to_vec();
            return json!({"type":"view", "seq":seq, "prefix":self.prefix, "view":view});
        }
        if base == 0 {
            keep = turns.len() - 1;
        }
        let Value::Array(turns) = view["turns"].take() else { unreachable!("会话视图必须包含 turns") };
        view.as_object_mut().unwrap().remove("turns");
        let mut frame = json!({"type":"delta", "base":base, "seq":seq, "prefix":self.prefix, "keep":keep, "meta":view});
        if let (Some(before), Some(after)) = (self.previous.get(keep), turns.get(keep)) {
            if let Some(append) = append_patch(before, after) {
                frame["append"] = append;
                keep += 1;
            }
        }
        frame["turns"] = json!(&turns[keep..]);
        self.previous = turns;
        frame
    }
}

fn last_text(turn: &Value) -> Option<(usize, &str)> {
    turn["items"].as_array()?.iter().enumerate().rev().find_map(|(index, item)| {
        item["text"].as_str().map(|text| (index, text))
    })
}

/// 游标只含 UTF-8 字节数和摘要，不含对话正文。序号、会话、历史前缀和最后一轮须全部一致。
fn resume_cursor(thread: &Value, prefix: &str, turn: &Value, seq: u64) -> Option<String> {
    let (_, text) = last_text(turn)?;
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &(thread, prefix, turn, seq)).ok()?;
    Some(format!("{}.{:x}", text.len(), hash.finalize()))
}

// 只有一项的正文纯追加时才发后缀；状态、工具卡片或其他任意字段也变了就替换该轮。
fn append_patch(before: &Value, after: &Value) -> Option<Value> {
    fn same_except(a: &Value, b: &Value, except: &str) -> Option<bool> {
        let (a, b) = (a.as_object()?, b.as_object()?);
        Some(a.len() == b.len() && a.iter().all(|(k, v)| k == except || b.get(k) == Some(v)))
    }
    let (old, new) = (before["items"].as_array()?, after["items"].as_array()?);
    if old.len() != new.len() || !same_except(before, after, "items")? {
        return None;
    }
    let mut changes = old.iter().zip(new).enumerate().filter(|(_, (a, b))| a != b);
    let (index, (a, b)) = changes.next()?;
    if changes.next().is_some() || !same_except(a, b, "text")? {
        return None;
    }
    let text = b["text"].as_str()?.strip_prefix(a["text"].as_str()?)?;
    Some(json!({"index":index, "text":text}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(text: &str) -> Value {
        json!({"threadId":"t", "turns":[{"turnId":"1","items":[{"text":"旧消息"}]},
            {"turnId":"2","items":[{"type":"agentMessage", "text":text}]}], "requests":[]})
    }

    #[test]
    fn only_appended_text_crosses_the_wire_and_wrong_acks_do_not_unblock() {
        let mut stream = ViewStream::default();
        let text = "已有正文".repeat(8000);
        let first = stream.frame(view(&text), None);
        assert_eq!(first["type"], "view");
        stream.ack(2);
        assert!(!stream.ready());
        stream.ack(1);
        assert!(stream.ready());
        let delta = stream.frame(view(&(text + "增量🍕")), None);
        assert_eq!(delta["append"], json!({"index":0,"text":"增量🍕"}));
        assert_eq!(delta["keep"], 1);
        assert_eq!(delta["turns"], json!([]));
        assert!(delta.to_string().len() < 400);
        stream.ack(1);
        assert!(!stream.ready());
        stream.pending = Some(Instant::now() - Duration::from_secs(31));
        assert!(stream.stalled());
    }

    #[test]
    fn web_decoder_reconstructs_server_frames_and_rejects_gaps() {
        let mut stream = ViewStream::default();
        let first = stream.frame(view("A"), None);
        let second = stream.frame(view("AB"), None);
        let third = stream.frame(view("替换"), None);
        let resumed = ViewStream::default().frame(view("重连"), third["prefix"].as_str());
        let html = include_str!("../../assets/remote-control/index.html");
        let decoder = &html[html.find("function mergeFrame(").unwrap()..html.find("let socketFailures").unwrap()];
        let script = format!("{}\nconst frames = {};", decoder, json!([first, second, third, resumed]));
        let checks = r#"
            const assert = require('node:assert/strict');
            const a = mergeFrame(null, 0, frames[0]);
            const b = mergeFrame(a, 1, frames[1]);
            assert.equal(b.turns[0], a.turns[0]);
            assert.equal(a.turns[1].items[0].text, 'A');
            assert.equal(b.turns[1].items[0].text, 'AB');
            assert.throws(() => mergeFrame(a, 1, frames[2]));
            assert.throws(() => mergeFrame({...a, threadId:'other'}, 1, frames[1]));
            const c = mergeFrame(b, 2, frames[2]);
            assert.equal(c.turns[1].items[0].text, '替换');
            assert.equal(mergeFrame(c, 0, frames[3]).turns[1].items[0].text, '重连');
            assert.throws(() => mergeFrame({...c, prefix:'bad'}, 0, frames[3]));
        "#;
        let result = std::process::Command::new("node").arg("-e").arg(script + checks).output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    }

    #[test]
    fn history_uses_a_stable_anchor_across_new_turns() {
        use super::super::follower::{earlier_page, turns_of};
        for id in ["id", "turnId"] {
            let thread = json!({"turns": (0..90).map(|n| json!({(id):n.to_string(),"startedAt":n})).collect::<Vec<_>>()});
            let turns = turns_of(&thread);
            let page = earlier_page(&turns, "48").unwrap();
            assert_eq!(page["truncatedTurns"], 8);
            assert_eq!(page["turns"][0]["turnId"], "8");
            assert_eq!(page["turns"][39]["startedAtMs"], 47000);
            assert_eq!(earlier_page(&turns, "8").unwrap()["turns"].as_array().unwrap().len(), 8);
            assert!(earlier_page(&turns, "gone").is_err());
        }
    }

    #[test]
    fn reconnect_keeps_only_verified_text_including_a_single_live_turn() {
        for single in [true, false] {
            let make = |text: &str| {
                let mut v = view(text);
                if single { v["turns"].as_array_mut().unwrap().remove(0); }
                v
            };
            let long = "已完成🍕".repeat(10_000);
            let first = ViewStream::default().resumable_frame(make(&long), None, "1", None);
            let cursor = first["cursor"].as_str().unwrap();
            let have = first["prefix"].as_str();
            let new = make(&format!("{long}接着写"));
            let mut next = ViewStream::default();
            let resumed = next.resumable_frame(new.clone(), have, cursor, Some("1"));
            assert_eq!(resumed["base"], 1);
            assert_eq!(resumed["seq"], 2);
            assert_eq!(resumed["append"], json!({"index":0,"text":"接着写"}));
            assert_eq!(resumed["turns"], json!([]));
            assert!(resumed.to_string().len() < 500);
            next.ack(1);
            assert!(!next.ready());
            next.ack(2);
            assert!(next.ready());
            let same = ViewStream::default().resumable_frame(
                new.clone(), have, resumed["cursor"].as_str().unwrap(), Some("2"),
            );
            assert_eq!(same["base"], 2);
            assert_eq!(same["turns"], json!([]));
            assert!(same.get("append").is_none());
            let mut changed = new.clone();
            changed["turns"].as_array_mut().unwrap().last_mut().unwrap()["status"] = json!("done");
            for (bad, seq, hint) in [
                (changed, "1", cursor),
                (make("变短"), "1", cursor),
                (new.clone(), "2", cursor),
                (new.clone(), "18446744073709551615", cursor),
                (new.clone(), "1", "1.no"),
                (new.clone(), "1", "0.invalid"),
            ] {
                let frame = ViewStream::default().resumable_frame(bad, have, hint, Some(seq));
                assert_eq!(frame["seq"], 1);
                assert!(frame.get("append").is_none());
            }
            let mut foreign = new;
            foreign["threadId"] = json!("other");
            let frame = ViewStream::default().resumable_frame(foreign, have, cursor, Some("1"));
            assert_eq!(frame["type"], "view");
        }
    }

    #[test]
    fn reconnect_checks_prefix_and_changed_metadata_forces_replacement() {
        let have = prefix_id(&view("旧"));
        let mut stream = ViewStream::default();
        let resumed = stream.frame(view("新"), Some(&have));
        assert_eq!(resumed["base"], 0);
        assert_eq!(resumed["keep"], 1);
        assert_eq!(resumed["turns"][0]["items"][0]["text"], "新");
        let mut changed = view("新的");
        changed["turns"][1]["status"] = json!("completed");
        let delta = stream.frame(changed.clone(), None);
        assert!(delta.get("append").is_none());
        assert_eq!(delta["turns"][0]["status"], "completed");
        changed["turns"][0]["turnId"] = json!("other");
        assert_eq!(ViewStream::default().frame(changed, Some(&have))["type"], "view");
        assert_eq!(ViewStream::default().frame(json!({"turns":[]}), Some(""))["type"], "view");
    }
}
