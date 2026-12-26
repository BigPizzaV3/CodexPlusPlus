//! 拓展只读访问会话历史：线程表列表、搜索、rollout 整理与分页。

use codex_plus_core::extension_history::{call, route_at};
use serde_json::{Value, json};
use std::fs;

#[tokio::test]
async fn observe_all_drains_full_pages_and_retries_failed_sessions_with_the_same_timestamp() {
    use codex_plus_core::extension_node::{run_runner, with_host_client};
    let Some(node) = codex_plus_core::dsh_plugins::locate_node() else { return };
    let runner = with_host_client(r#"
/*HOST_CLIENT*/
let tick;
globalThis.setTimeout = callback => { tick = callback; return 0; };
let round = 0;
const reads = { fourth: [], fifth: [] };
const received = { fourth: [], fifth: [] };
const output = process.stdout.write.bind(process.stdout);
process.stdout.write = line => {
  const { host, method, params } = JSON.parse(line);
  let result = [];
  if (method === 'listSessions') {
    result = ['a', 'b', 'c', 'fourth', 'fifth'].map(id => ({ id, updatedAt: round === 0 ? 1 : 2 }));
  }
  if (method === 'readEventsSince' && reads[params.sessionId]) {
    const { sessionId, seq, limit } = params;
    reads[sessionId].push(seq);
    if (sessionId === 'fifth' && round === 1) {
      handleHostReply({ hostReply: host, error: 'temporary failure' });
      return true;
    }
    const count = sessionId === 'fourth' ? 203 : 1;
    result = Array.from({ length: Math.min(limit, count - seq) }, (_, i) => ({ seq: seq + i }));
  }
  handleHostReply({ hostReply: host, result });
  return true;
};
const stop = sessionQuery.observeAll((event, { sessionId }) => received[sessionId].push(event.seq));
await new Promise(resolve => setImmediate(resolve));
for (round = 1; round <= 3; round++) await tick();
stop();
output(JSON.stringify({ reads, received }));
"#);
    let result = run_runner(&node, &runner, &Value::Null, std::time::Duration::from_secs(5)).await.unwrap();
    assert_eq!(result["reads"], json!({"fourth": [0, 200], "fifth": [0, 0]}));
    assert_eq!(result["received"]["fourth"], json!((0..203).collect::<Vec<_>>()));
    assert_eq!(result["received"]["fifth"], json!([0]));
}

#[tokio::test]
async fn node_observers_resume_at_subscription_time_after_a_history_change() {
    use codex_plus_core::extension_node::{run_runner, with_host_client};
    let Some(node) = codex_plus_core::dsh_plugins::locate_node() else { return };
    let runner = with_host_client(r#"
/*HOST_CLIENT*/
let tick;
globalThis.setTimeout = callback => { tick = callback; return 0; };
const recent = Array.from({ length: 21 }, (_, i) => ({ id: "s" + i, createdAt: 100, updatedAt: 200 }));
const old = { seq: 0, type: "turn/aborted", time: new Date(100000).toISOString() };
let events = [old];
const output = process.stdout.write.bind(process.stdout);
process.stdout.write = line => {
  const { host, method, params } = JSON.parse(line);
  const history = (params.id || params.sessionId) === "s20" ? events : [old];
  let result;
  if (method === "listSessions") result = recent.slice(0, params.limit);
  if (method === "listEvents") {
    const { fromEnd, offset, limit } = params.options;
    result = fromEnd ? history.slice(-limit) : history.slice(offset, offset + limit);
  }
  if (method === "readEventsSince") result = history.slice(params.seq, params.seq + params.limit);
  handleHostReply({ hostReply: host, result });
  return true;
};
const all = [], single = [], resets = [];
const settle = () => new Promise(resolve => setImmediate(resolve));
const stopAll = sessionQuery.observeAll((event, { sessionId }) => all.push([sessionId, event.seq]));
await settle();
recent.unshift(recent.pop());
events.push({ seq: 1, type: "user/message", time: new Date().toISOString() });
await tick();
stopAll();
events = Array.from({ length: 100 }, (_, seq) => ({ ...old, seq }));
const stop = sessionQuery.observeSession("s20", event => single.push(event.seq), { onReset: reset => resets.push(reset) });
await settle();
events = [old, { seq: 1, type: "user/message", time: new Date().toISOString() }];
await tick();
await tick();
events.push({ seq: 2, type: "assistant/message", time: new Date().toISOString() });
await tick();
stop();
output(JSON.stringify({ all, single, resets }));
"#);
    let result = run_runner(&node, &runner, &Value::Null, std::time::Duration::from_secs(5)).await.unwrap();
    assert_eq!(result["all"], json!([["s20", 1]]));
    assert_eq!(result["single"], json!([1, 2]));
    assert_eq!(result["resets"], json!([{ "sessionId": "s20", "fromSeq": 100, "nextSeq": 1 }]));
}

fn home_with_threads() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let rollout = temp.path().join("rollout-a.jsonl");
    let lines = [
        json!({"type": "session_meta", "payload": {"id": "t-a"}}),
        json!({"type": "turn_context", "payload": {"turn_id": "turn-1"}}),
        json!({"type": "response_item", "timestamp": "2026-10-30T01:00:00Z", "payload": {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "系统说明"}]}}),
        json!({"type": "response_item", "payload": {"type": "message", "role": "user", "id": "u1", "content": [
            {"type": "input_text", "text": "<environment_context>cwd</environment_context>"},
            {"type": "input_text", "text": "帮我画图"}]}}),
        json!({"type": "response_item", "payload": {"type": "reasoning", "summary": [{"type": "summary_text", "text": "先想想"}], "encrypted_content": "密文"}}),
        json!({"type": "response_item", "payload": {"type": "function_call", "name": "shell", "arguments": "{\"cmd\":\"ls\"}", "call_id": "c1"}}),
        json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": "c1", "output": "a.txt"}}),
        json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "id": "m1", "phase": "final_answer", "content": [{"type": "output_text", "text": "画好了"}]}}),
        json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": {"total_tokens": 120}, "last_token_usage": {"total_tokens": 20}, "model_context_window": 1000}}}),
        json!({"type": "event_msg", "payload": {"type": "task_complete", "turn_id": "turn-1", "duration_ms": 1500, "last_agent_message": "画好了"}}),
        json!({"type": "event_msg", "payload": {"type": "task_started", "turn_id": "turn-2"}}),
        json!({"type": "response_item", "payload": {"type": "message", "role": "user", "id": "u2", "content": [{"type": "input_text", "text": "再改改"}]}}),
        json!({"type": "event_msg", "payload": {"type": "turn_aborted", "turn_id": "turn-2", "reason": "interrupted"}}),
    ];
    fs::write(&rollout, lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\nnot json\n").unwrap();
    let db = rusqlite::Connection::open(temp.path().join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT, cwd TEXT, model TEXT, created_at INTEGER, updated_at INTEGER, archived INTEGER, first_user_message TEXT);",
    )
    .unwrap();
    for (id, title, updated, archived, rollout) in [
        ("t-a", "画曲线图", 30, 0, rollout.to_string_lossy().to_string()),
        ("t-b", "修 100% 的 bug", 20, 0, String::new()),
        ("t-c", "旧会话", 10, 1, String::new()),
    ] {
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, ?3, '/work', 'gpt', 1, ?4, ?5, ?3)",
            rusqlite::params![id, rollout, title, updated, archived],
        )
        .unwrap();
    }
    temp
}

fn ids(value: &Value) -> Vec<String> {
    value.as_array().unwrap().iter().map(|session| session["id"].as_str().unwrap().to_string()).collect()
}

fn message(text: &str) -> Value {
    json!({"type":"response_item","payload":{"type":"message","role":"user",
        "content":[{"type":"input_text","text":text}]}})
}

#[test]
fn active_database_and_precise_timestamps_drive_lists_and_exact_lookups() -> anyhow::Result<()> {
    let _guard = crate::common::global_state_lock();
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    fs::create_dir(home.join("sqlite"))?;
    let old = rusqlite::Connection::open(home.join("sqlite/codex-dev.db"))?;
    old.execute_batch("CREATE TABLE threads(id TEXT,rollout_path TEXT,updated_at INTEGER)")?;
    let active = rusqlite::Connection::open(home.join("state_5.sqlite"))?;
    active.execute_batch("CREATE TABLE threads(id TEXT,rollout_path TEXT,updated_at_ms INTEGER,created_at_ms INTEGER);
        INSERT INTO threads VALUES ('a','a.jsonl',1766600000001,1500), ('b','b.jsonl',1766600000002,1000)")?;
    for id in ["a", "b", "older", "latest"] {
        fs::write(home.join(format!("{id}.jsonl")), format!("{}\n", message(id)))?;
    }
    let list = || call(home, "listSessions", &json!({}));
    let sessions = list()?;
    assert_eq!(ids(&sessions), ["b", "a"]);
    assert_eq!(sessions[0]["updatedAt"], json!(1766600000.002));
    assert_eq!(sessions[1]["createdAt"], 1.5);
    assert_eq!(ids(&call(home, "filterSessions", &json!({"createdAfter":1.5}))?), ["a"]);
    assert_eq!(call(home, "listEvents", &json!({"id":"a"}))?[0]["data"]["text"], "a");
    assert_eq!(call(home, "searchEvents", &json!({"query":"b"}))?["items"][0]["sessionId"], "b");
    old.execute_batch("INSERT INTO threads VALUES ('older','older.jsonl',1)")?;
    assert_eq!(ids(&list()?), ["b", "a"], "旧库的孤立记录不重新进入订阅范围");
    assert_eq!(ids(&call(home, "filterSessions", &json!({"id":"older"}))?), ["older"]);
    assert_eq!(call(home, "readSession", &json!("older"))?["events"][0]["data"]["text"], "older");
    old.execute_batch("INSERT INTO threads VALUES ('a','latest.jsonl',1766600001)")?;
    assert_eq!(call(home, "readEventsSince", &json!({"sessionId":"a","seq":0}))?[0]["data"]["text"], "latest");
    assert_eq!(call(home, "readSession", &json!("a"))?["session"]["updatedAt"], 1766600001);
    active.execute_batch("UPDATE threads SET updated_at_ms=1766600001001 WHERE id='a'")?;
    assert_eq!(ids(&list()?), ["a", "b"]);
    assert_eq!(call(home, "readSession", &json!("a"))?["events"][0]["data"]["text"], "a");
    active.execute_batch("UPDATE threads SET updated_at_ms=NULL, created_at_ms=1766600002000 WHERE id='a'")?;
    let exact = call(home, "readSession", &json!("a"))?;
    assert_eq!(exact["session"]["updatedAt"], 1766600001);
    assert_eq!(exact["events"][0]["data"]["text"], "latest");
    active.execute_batch("UPDATE threads SET updated_at_ms=NULL WHERE id='b'")?;
    assert_eq!(ids(&call(home, "filterSessions", &json!({"id":"b"}))?), ["b"]);
    Ok(())
}

#[test]
fn events_verify_metadata_and_conflicting_registrations_even_on_cache_hits() -> anyhow::Result<()> {
    let _guard = crate::common::global_state_lock();
    let temp = home_with_threads();
    let home = temp.path();
    let db = rusqlite::Connection::open(home.join("state_5.sqlite"))?;
    let foreign = format!("{}\n{}\n", json!({"type":"session_meta","payload":{"id":"t-b"}}), message("foreign"));
    fs::write(home.join("b.jsonl.zst"), zstd::encode_all(foreign.as_bytes(), 1)?)?;
    db.execute_batch("UPDATE threads SET rollout_path='b.jsonl.zst' WHERE id='t-b'")?;
    assert_eq!(call(home, "readSession", &json!("t-b"))?["events"][0]["data"]["text"], "foreign");
    let reject = |id| -> anyhow::Result<()> {
        for method in ["readSession", "readEventsSince", "listEvents", "filterEvents", "readEvent"] {
            assert!(call(home, method, &json!({"sessionId":id,"seq":0})).is_err(), "{method}");
        }
        let found = call(home, "searchEvents", &json!({"query":"foreign", "sessionId":id}))?;
        assert_eq!(found["items"], json!([]));
        assert_eq!(found["incomplete"], true);
        Ok(())
    };
    db.execute_batch("UPDATE threads SET rollout_path='b.jsonl' WHERE id='t-a'")?;
    reject("t-a")?;
    reject("t-b")?;
    db.execute_batch("DELETE FROM threads WHERE id='t-b'")?;
    reject("t-a")?;
    Ok(())
}

#[test]
fn continued_events_use_only_verified_prefixes_and_keep_sequence_across_compression() -> anyhow::Result<()> {
    use std::io::Write;
    let _guard = crate::common::global_state_lock();
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    fs::create_dir(home.join("sessions"))?;
    let id = "019e1f2a-aaaa-7bbb-8ccc-0123456789ab";
    let parent = home.join(format!("sessions/rollout-{id}.jsonl.zst"));
    let leaf = "sessions/rollout-019e1f2a-bbbb-7bbb-8ccc-0123456789ab.jsonl";
    let db = rusqlite::Connection::open(home.join("state_5.sqlite"))?;
    db.execute_batch("CREATE TABLE threads(id TEXT,rollout_path TEXT)")?;
    db.execute("INSERT INTO threads VALUES (?1,?2)", [id, leaf])?;
    let prefix = format!("{}\r\n{}\r\n{}\r\n",
        json!({"type":"session_meta","payload":{"id":id}}),
        json!({"type":"turn_context","payload":{"turn_id":"first"}}), message("source"));
    let write_parent = |content: &str| -> anyhow::Result<()> {
        let full = format!("{content}{}\n", message("discarded"));
        fs::write(&parent, zstd::encode_all(full.as_bytes(), 1)?)?;
        Ok(())
    };
    write_parent(&prefix)?;
    let meta = json!({"type":"session_meta","payload":{"id":id,"history_base":{
        "thread_id":id,"end_byte_offset":prefix.len(),"end_ordinal_exclusive":3
    }}});
    let current = format!("{meta}\n{}\n", message("current"));
    let compressed_leaf = home.join(format!("{leaf}.zst"));
    fs::write(&compressed_leaf, zstd::encode_all(current.as_bytes(), 1)?)?;
    let read = || call(home, "readSession", &json!(id));
    let events = read()?["events"].take();
    assert_eq!(events.as_array().unwrap().len(), 3);
    assert_eq!(events[1]["data"]["text"], "source");
    assert_eq!(events[2]["data"]["turn"], "first");
    assert_eq!(events[2]["seq"], 2);
    assert_eq!(call(home, "listEvents", &json!({"id":id,"fromEnd":true,"limit":1}))?[0]["seq"], 2);
    assert_eq!(call(home, "searchEvents", &json!({"query":"source"}))?["items"][0]["event"]["seq"], 1);
    assert_eq!(call(home, "searchEvents", &json!({"query":"discarded"}))?["items"], json!([]));
    fs::write(home.join(leaf), &current)?;
    fs::remove_file(&compressed_leaf)?;
    assert_eq!(read()?["events"], events);
    let mut output = fs::OpenOptions::new().append(true).open(home.join(leaf))?;
    writeln!(output, "{}", message("appended"))?;
    let next = call(home, "readEventsSince", &json!({"sessionId":id,"seq":3}))?;
    assert_eq!(next[0]["data"]["text"], "appended");
    assert_eq!(next[0]["data"]["turn"], "first");
    write_parent(&prefix.replace("source", "edited"))?;
    assert_eq!(read()?["events"][1]["data"]["text"], "edited");
    let missing = format!("archived_sessions/old-{id}.jsonl");
    db.execute("INSERT INTO threads VALUES ('other',?1)", [missing])?;
    assert!(read().is_err(), "失效登记仍引用同一个物理分片，不能跳过归属冲突");
    db.execute("DELETE FROM threads WHERE id='other'", [])?;
    assert_eq!(read()?["events"][1]["data"]["text"], "edited");
    write_parent(&prefix.replace("source", "longer source"))?;
    assert!(read().is_err(), "字节和序号边界不一致时不能发布部分历史");
    fs::remove_file(parent)?;
    assert!(read().is_err(), "前序分片删除后缓存也应失效");
    Ok(())
}

#[test]
fn session_queries_list_filter_and_search_read_only() {
    let _guard = crate::common::global_state_lock();
    let home = home_with_threads();
    let home = home.path();
    assert_eq!(ids(&call(home, "listSessions", &json!({})).unwrap()), ["t-a", "t-b"], "新到旧，默认不含归档");
    assert_eq!(ids(&call(home, "listSessions", &json!({"archived": true})).unwrap()), ["t-c"]);
    assert_eq!(ids(&call(home, "filterSessions", &json!({"cwd": "/wo", "createdAfter": 1})).unwrap()), ["t-a", "t-b"]);
    assert_eq!(ids(&call(home, "filterSessions", &json!({"id": "t-b"})).unwrap()), ["t-b"]);
    assert_eq!(ids(&call(home, "filterSessions", &json!({"id": "t-c"})).unwrap()), ["t-c"], "按 id 查不受归档状态限制");
    assert_eq!(ids(&call(home, "filterSessions", &json!({"cwd": "/work", "archived": true})).unwrap()), ["t-c"]);
    assert_eq!(call(home, "readTitle", &json!("t-a")).unwrap(), "画曲线图");

    // % 按字面量匹配，不当通配符；游标分页。
    let found = call(home, "searchSessions", &json!({"query": "100%"})).unwrap();
    assert_eq!(ids(&found["items"]), ["t-b"]);
    assert!(found["nextCursor"].is_null());
    let first = call(home, "searchSessions", &json!({"query": "", "limit": 1})).unwrap();
    assert_eq!(ids(&first["items"]), ["t-a"]);
    let second = call(home, "searchSessions", &json!({"query": "", "limit": 1, "cursor": first["nextCursor"]})).unwrap();
    assert_eq!(ids(&second["items"]), ["t-b"]);

    // 路由包一层 { status, result }；未知方法、缺 id 报错。
    let routed = route_at(home, &json!({"method": "readTitle", "params": {"id": "t-b"}})).unwrap();
    assert_eq!(routed["result"], "修 100% 的 bug");
    assert!(call(home, "deleteSession", &json!("t-a")).unwrap_err().to_string().contains("没有方法"));
    assert!(call(home, "readSession", &json!({})).unwrap_err().to_string().contains("缺少会话 id"));
    assert!(call(home, "readSession", &json!("t-b")).unwrap_err().to_string().contains("没有 rollout"));
}

#[test]
fn read_title_uses_latest_sidebar_name_and_refreshes_after_changes() {
    let _guard = crate::common::global_state_lock();
    let home = home_with_threads();
    let home = home.path();
    let index = home.join("session_index.jsonl");

    assert_eq!(call(home, "readTitle", &json!("t-a")).unwrap(), "画曲线图");
    fs::write(
        &index,
        concat!(
            "{\"id\":\"t-a\",\"thread_name\":\"旧名\"}\n",
            "not json\n",
            "{\"id\":\"t-a\",\"thread_name\":\" 新名 \"}\r\n",
            "{\"id\":\"t-a\",\"thread_name\":\"  \"}\n",
            "{\"id\":\"ghost\",\"thread_name\":\"不存在的会话\"}\n",
        ),
    )
    .unwrap();
    assert_eq!(call(home, "readTitle", &json!("t-a")).unwrap(), "新名");
    assert_eq!(call(home, "readTitle", &json!("t-b")).unwrap(), "修 100% 的 bug");
    assert!(call(home, "readTitle", &json!("ghost")).unwrap_err().to_string().contains("没有找到会话"));

    // 文件指纹不变时复用缓存；超过最大缓存时间后仍会重新读取。
    let modified = fs::metadata(&index).unwrap().modified().unwrap();
    let text = fs::read_to_string(&index).unwrap().replace(" 新名 ", " 缓存 ");
    fs::write(&index, text).unwrap();
    fs::OpenOptions::new().write(true).open(&index).unwrap()
        .set_times(fs::FileTimes::new().set_modified(modified)).unwrap();
    assert_eq!(call(home, "readTitle", &json!("t-a")).unwrap(), "新名");

    use std::io::Write;
    let mut file = fs::OpenOptions::new().append(true).open(&index).unwrap();
    writeln!(file, "{{\"id\":\"t-a\",\"thread_name\":\"再次改名\"}}").unwrap();
    drop(file);
    assert_eq!(call(home, "readTitle", &json!("t-a")).unwrap(), "再次改名");

    fs::remove_file(&index).unwrap();
    assert_eq!(call(home, "readTitle", &json!("t-a")).unwrap(), "画曲线图");
}

#[test]
fn read_title_keeps_names_separate_between_homes() {
    let _guard = crate::common::global_state_lock();
    let first = home_with_threads();
    let second = home_with_threads();
    fs::write(first.path().join("session_index.jsonl"), "{\"id\":\"t-a\",\"thread_name\":\"第一处\"}\n").unwrap();
    fs::write(second.path().join("session_index.jsonl"), "{\"id\":\"t-a\",\"thread_name\":\"第二处\"}\n").unwrap();
    assert_eq!(call(first.path(), "readTitle", &json!("t-a")).unwrap(), "第一处");
    assert_eq!(call(second.path(), "readTitle", &json!("t-a")).unwrap(), "第二处");
    assert_eq!(call(first.path(), "readTitle", &json!("t-a")).unwrap(), "第一处");
    let second_index = second.path().join("session_index.jsonl");
    fs::remove_file(&second_index).unwrap();
    fs::create_dir(&second_index).unwrap();
    assert_eq!(call(second.path(), "readTitle", &json!("t-a")).unwrap(), "画曲线图");
}

#[test]
fn subscription_cursor_detects_shrink_and_replacement_but_accepts_appends() {
    use std::io::Write;
    let _guard = crate::common::global_state_lock();
    let temp = home_with_threads();
    let home = temp.path();
    let path = home.join("rollout-a.jsonl");
    let tail = call(home, "listEvents", &json!({"id":"t-a","options":{"fromEnd":true,"limit":1,"withCursor":true}})).unwrap();
    assert_eq!(tail["tail"], 11);
    assert!(tail["anchor"].is_string());
    let read = || call(home, "readEventsSince", &json!({
        "sessionId":"t-a", "seq":11, "withCursor":true, "anchor":tail["anchor"],
    })).unwrap();
    let idle = read();
    assert_eq!(idle["anchor"], tail["anchor"]);
    assert_eq!(idle["reset"], false);
    assert_eq!(idle["events"], json!([]));
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", json!({"type":"compacted","payload":{}})).unwrap();
    drop(file);
    let updated = read();
    assert_eq!(updated["reset"], false);
    assert_eq!(updated["tail"], 12);
    assert_eq!(updated["events"][0]["type"], "session/compacted");
    assert_ne!(updated["anchor"], tail["anchor"]);
    let replaced = fs::read_to_string(&path).unwrap().replace("interrupted", "replacement");
    fs::write(&path, replaced).unwrap();
    assert_eq!(read()["reset"], true);
    fs::write(&path, "").unwrap();
    let truncated = read();
    assert_eq!(truncated["tail"], 0);
    assert_eq!(truncated["reset"], true);
    assert_eq!(truncated["events"], json!([]));
    assert_eq!(call(home, "readEventsSince", &json!({"sessionId":"t-a","seq":11})).unwrap(), json!([]));
}

#[test]
fn session_events_follow_the_event_log_shape() {
    let _guard = crate::common::global_state_lock();
    let home = home_with_threads();
    let home = home.path();
    let read = call(home, "readSession", &json!("t-a")).unwrap();
    assert_eq!(read["session"]["title"], "画曲线图");
    let events = read["events"].as_array().unwrap();
    let kinds = events.iter().map(|event| event["type"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(kinds, [
        "turn/start", "user/message", "assistant/reasoning", "tool/call", "tool/result", "assistant/message",
        "token/usage", "turn/complete",
        "turn/start", "user/message", "turn/aborted",
    ]);
    assert!(events.iter().enumerate().all(|(index, event)| event["seq"] == index), "seq 连续");
    assert_eq!(events[1]["data"]["text"], "帮我画图", "去掉开发者消息与环境上下文");
    assert_eq!(events[1]["data"]["turn"], "turn-1");
    assert_eq!(events[3]["data"]["name"], "shell");
    assert_eq!(events[4]["data"]["output"], "a.txt");
    assert_eq!(events[5]["data"]["phase"], "final_answer");
    assert_eq!(events[6]["data"]["contextWindow"], 1000);
    assert_eq!(events[7]["data"], json!({"turn": "turn-1", "durationMs": 1500, "lastMessage": "画好了"}));
    assert_eq!(events[9]["data"]["turn"], "turn-2");
    assert_eq!(events[10]["data"]["reason"], "interrupted");
    assert!(!read.to_string().contains("密文"), "不返回加密推理");

    let messages = call(home, "listEvents", &json!({"id": "t-a", "types": ["user/message", "assistant/message"], "fromEnd": true, "limit": 2})).unwrap();
    let texts = messages.as_array().unwrap().iter().map(|event| event["data"]["text"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(texts, ["画好了", "再改改"]);
    let filtered = call(home, "filterEvents", &json!({"id": "t-a", "text": "A.TXT"})).unwrap();
    assert_eq!(filtered[0]["type"], "tool/result", "文本检索不分大小写");
    let window = call(home, "readEvent", &json!({"sessionId": "t-a", "seq": 3, "before": 1, "after": 1})).unwrap();
    assert_eq!(window.as_array().unwrap().iter().map(|event| event["seq"].as_u64().unwrap()).collect::<Vec<_>>(), [2, 3, 4]);
    let hits = call(home, "searchEvents", &json!({"query": "再改"})).unwrap();
    assert_eq!(hits["items"][0]["sessionId"], "t-a");
    assert_eq!(hits["items"][0]["event"]["seq"], 9);
}

#[test]
fn cached_events_refresh_when_the_rollout_grows() {
    let _guard = crate::common::global_state_lock();
    let home = home_with_threads();
    let home = home.path();
    let before = call(home, "readEventsSince", &json!({"sessionId": "t-a", "seq": 9})).unwrap();
    assert_eq!(before.as_array().unwrap().len(), 2, "seq 9、10");
    // 往 rollout 追加一条助手消息：缓存按修改时间与大小失效，增量读取能拿到新事件。
    let rollout = home.join("rollout-a.jsonl");
    let mut content = std::fs::read_to_string(&rollout).unwrap();
    content.push_str(&json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "id": "m2", "content": [{"type": "output_text", "text": "改好了"}]}}).to_string());
    content.push('\n');
    std::fs::write(&rollout, content).unwrap();
    let after = call(home, "readEventsSince", &json!({"sessionId": "t-a", "seq": 11})).unwrap();
    assert_eq!(after[0]["type"], "assistant/message");
    assert_eq!(after[0]["data"]["text"], "改好了");
    assert_eq!(after[0]["seq"], 11);
    let all = call(home, "searchEvents", &json!({"query": "改好"})).unwrap();
    assert_eq!(all["items"][0]["event"]["seq"], 11, "全量搜索看到新内容");
}
