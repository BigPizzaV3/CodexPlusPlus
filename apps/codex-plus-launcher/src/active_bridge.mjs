// 由 idle_bridge.mjs 显式启用。真实发包只到同一沙箱进程启动的回环 helper。
import assert from "node:assert/strict";
import { request } from "node:http";
import { setTimeout as wait } from "node:timers/promises";

async function streamTurn(port, sessionId, turn, window) {
  const id = "call_fixture_" + turn;
  const body = JSON.stringify({
    model: "fixture", stream: true,
    input: [
      { type: "function_call", call_id: id, name: "fixture", arguments: "{}" },
      { type: "function_call_output", call_id: id, output: "x".repeat(1024 * 1024) },
    ],
  });
  const started = performance.now();
  window.__codexPlusReadScheduler?.noteTurn("turn/started");
  return new Promise((resolve, reject) => {
    const socket = request({
      host: "127.0.0.1", port, method: "POST", path: "/v1/responses",
      agent: false, headers: {
        "content-type": "application/json", "thread-id": sessionId,
        "content-length": Buffer.byteLength(body),
      },
    }, (response) => {
      assert.equal(response.statusCode, 200);
      let text = "";
      let first;
      response.setEncoding("utf8");
      response.on("data", (chunk) => {
        text += chunk;
        if (!first && text.includes("ready")) first = performance.now();
      });
      response.on("error", reject);
      response.on("end", () => {
        assert.ok(first && text.includes("response.completed") && text.includes("resp_" + turn));
        const end = performance.now();
        window.__codexPlusReadScheduler?.noteTurn("turn/completed");
        resolve({ started, first, end });
      });
    });
    socket.on("error", reject);
    socket.setTimeout(15000, () => socket.destroy(new Error("回环请求超时")));
    socket.end(body);
  });
}

export async function exerciseTurns({ port, sessionId, adaptive, document, window, observe }) {
  assert.ok(Number.isInteger(port) && port > 0 && port < 65536);
  assert.equal(Boolean(window.__codexPlusReadScheduler), adaptive);
  const results = [];
  const status = [];
  observe((name, result, sent) => {
    if (name !== "/proxy-status") return;
    const busy = result.requests.some((item) => item.threadId === sessionId && item.relayName === "bridge-local");
    status.push({ busy, sent, received: performance.now() });
  });
  for (const turn of [1, 2]) {
    const { started, first, end } = await streamTurn(port, sessionId, turn, window);
    const busy = status.find((read) => read.sent >= started && read.busy);
    assert.ok(busy, "合成轮次期间未观测到真实的请求状态");
    while (performance.now() < end + 4000 && !status.some((r) => r.sent >= end && !r.busy)) {
      await wait(25);
    }
    const idle = status.find((read) => read.sent >= end && !read.busy);
    assert.ok(idle, "请求结束后状态未恢复");
    results.push({
      turn, busyMs: Math.round(busy.received - started), firstDataMs: Math.round(first - started),
      durationMs: Math.round(end - started), idleMs: Math.round(idle.received - end),
    });
    await wait(300);
  }
  document.hidden = true;
  document.dispatchEvent(new Event("visibilitychange"));
  const hidden = performance.now();
  await wait(5500);
  const hiddenReads = status.filter((r) => r.sent >= hidden).length;
  const visible = performance.now();
  for (let n = 0; n < 5; n++) {
    document.hidden = false;
    document.dispatchEvent(new Event("visibilitychange"));
    if (n !== 4) {
      document.hidden = true;
      document.dispatchEvent(new Event("visibilitychange"));
    }
  }
  await wait(900);
  const restored = status.filter((r) => r.sent >= visible);
  console.error("active bridge", JSON.stringify({
    adaptive, results, hiddenReads, restoredReads: restored.length,
    restoredMs: restored.length ? Math.round(restored[0].received - visible) : null,
  }));
  assert.equal(hiddenReads, 0);
  if (adaptive) {
    assert.equal(restored.length, 1);
    for (const turn of results) {
      assert.ok(turn.busyMs < 1500 && turn.idleMs < 1500, "连续轮次未及时更新代理状态");
    }
  }
}
