import assert from "node:assert/strict";
import test from "node:test";
import { mergeRequestLogDelta, reuseRequestLogEntries } from "./request-log-merge.ts";

type Entry = { id: string; startedAtMs: number; timestampMs?: number; state?: string | null; note?: string };

const entry = (id: string, startedAtMs: number, extra: Partial<Entry> = {}): Entry => ({ id, startedAtMs, state: "success", ...extra });

test("没有新记录、进行中的也没变：原样返回旧数组，不触发重渲染", () => {
  const running = entry("r", 300, { state: "running", note: "phase-1" });
  const previous = [running, entry("b", 200), entry("a", 100)];
  const result = mergeRequestLogDelta(previous, [{ ...running }], 300, null);
  assert.equal(result.entries, previous);
  assert.equal(result.truncated, false);
});

test("新完成的记录替换同 id 的进行中记录，已消失的进行中记录被去掉，未变的沿用旧对象", () => {
  const a = entry("a", 100);
  const previous = [entry("gone", 400, { state: "running" }), entry("r", 300, { state: "running" }), a];
  const finished = entry("r", 300, { state: "success" });
  const fresh = entry("c", 500, { state: "running" });
  const result = mergeRequestLogDelta(previous, [fresh, finished], 300, null);
  assert.deepEqual(result.entries.map((item) => item.id), ["c", "r", "a"]);
  assert.equal(result.entries[1].state, "success");
  assert.equal(result.entries[2], a, "没变的记录保持同一个对象");
});

test("开始得早、结束得晚的请求按开始时间插到中间；超过上限截掉并标记", () => {
  const previous = [entry("c", 300), entry("b", 200), entry("a", 100)];
  const result = mergeRequestLogDelta(previous, [entry("late", 250), entry("d", 400)], 4, null);
  assert.deepEqual(result.entries.map((item) => item.id), ["d", "c", "late", "b"]);
  assert.equal(result.truncated, true);
});

test("滚动时间段：落到时间段以外的旧记录被去掉", () => {
  const previous = [entry("b", 200), entry("a", 100)];
  const result = mergeRequestLogDelta(previous, [entry("c", 300)], 300, 150);
  assert.deepEqual(result.entries.map((item) => item.id), ["c", "b"]);
});

test("跨午夜的增量按完成日期筛选，运行中的记录沿用开始日期，列表仍按开始时间倒序", () => {
  const slow = entry("slow", 90, { timestampMs: 120 });
  const running = entry("running", 90, { timestampMs: 120, state: "running" });
  const previous = [entry("fast", 110, { timestampMs: 115 })];
  const delta = [slow, running, entry("legacy", 0, { timestampMs: 105 })];
  const today = mergeRequestLogDelta(previous, delta, 300, 100);
  assert.deepEqual(today.entries.map((item) => item.id), ["fast", "legacy", "slow"]);
  const yesterday = mergeRequestLogDelta(previous, delta, 300, 0, 100);
  assert.deepEqual(yesterday.entries.map((item) => item.id), ["running"]);
});

test("整页重读：内容没变时沿用旧数组和旧对象", () => {
  const previous = [entry("b", 200), entry("a", 100)];
  assert.equal(reuseRequestLogEntries(previous, previous.map((item) => ({ ...item }))), previous);
  const next = reuseRequestLogEntries(previous, [entry("c", 300), { ...previous[0] }, { ...previous[1] }]);
  assert.notEqual(next, previous);
  assert.equal(next[1], previous[0]);
  assert.equal(next[2], previous[1]);
});
