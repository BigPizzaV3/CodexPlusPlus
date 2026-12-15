import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject/80-session-share.js", import.meta.url), "utf8");
const start = source.indexOf("  function missingLocalProvider(");
const end = source.indexOf("  async function refreshRecentConversationsForHost(", start);
assert.ok(start >= 0 && end > start);

function fixture() {
  const state = {
    id: "source", host: "local", rpcHost: "local", target: "lab", source: "custom", active: false,
    error: "This chat uses model provider “custom”, which is no longer configured.",
    present: false, accept: true, selected: 0, refresh: 0, calls: [] as string[],
    onAsk: () => {}, onFork: () => {},
  };
  const client = {
    getHostId: () => state.rpcHost,
    sendRequest(method: string, params: any) {
      state.calls.push(method);
      if (method === "thread/read") return { thread: { id: "source", modelProvider: state.source, status: { type: state.active ? "active" : "idle" } } };
      if (method === "config/read") return { config: {
        model_provider: state.target, model: "fixture", model_providers: { [state.target]: { name: "Lab" }, ...(state.present ? { custom: {} } : {}) },
      } };
      if (method === "thread/fork") {
        assert.deepEqual(params, { threadId: "source", modelProvider: "lab", model: "fixture", deferGoalContinuation: true });
        state.onFork();
        return { thread: { id: "copy", modelProvider: "lab" } };
      }
      throw Error("Unexpected call");
    },
  };
  const button = { offsetWidth: 120, isConnected: true, disabled: false };
  const row = { querySelector: () => ({ offsetWidth: 90, click: () => state.selected++ }) };
  const env = {
    codexModelQueryClient: () => ({ getQueryCache: () => ({ findAll: () => [{
      queryKey: ["models", "list", "local", null, null, null, { modelProvider: "custom" }],
      state: { status: "error", error: { message: state.error } }, getObserversCount: () => 1,
    }] }) }),
    codexPlusAppServerClient: () => client, codexPlusInjectionStillCurrent: () => true,
    codexPlusBackendSettings: {}, codexModelSettingsSource: () => "fixture",
    currentSessionRef: () => ({ session_id: state.id, host_id: state.host }),
    codexPlusL: (zh: string) => zh, normalizedCodexThreadUuid: (id: string) => id,
    codexPlusAsk: (q: any) => { assert.match(q.message, /Lab.*lab.*fixture/); state.onAsk(); return state.accept ? { value: "fork" } : null; },
    refreshRecentConversationsForHost: () => state.refresh++, showToast() {},
    document: { querySelector: (selector: string) => selector.includes('"local:copy"') ? row : null },
    sessionRefFromRow: () => ({ host_id: "local" }),
  };
  const api = new Function(...Object.keys(env), `${source.slice(start, end)}\nreturn { continueLocalChat, missingLocalProvider };`)(...Object.values(env));
  return { state, button, run: () => api.continueLocalChat(button, "source"), missing: api.missingLocalProvider };
}

test("旧网关会话仅在确认后建立一个保留历史的分支，不改原会话、不启动 turn", async () => {
  const f = fixture();
  await Promise.all([f.run(), f.run()]);
  assert.deepEqual(f.state.calls, ["thread/read", "config/read", "thread/read", "config/read", "thread/fork"]);
  assert.equal(f.state.selected, 1);
  assert.equal(f.state.refresh, 1);
  assert.equal(f.button.disabled, false);
});

test("取消、远端、未知主机、活动会话、已有供应商和确认期间变化都不分支", async () => {
  for (const mode of ["cancel", "ssh", "unknown", "otherClient", "busy", "exists", "wrongSource", "switchChat", "switchProvider", "otherError"]) {
    const f = fixture();
    const s = f.state;
    if (mode === "cancel") s.accept = false;
    if (mode === "ssh") s.host = "ssh:demo";
    if (mode === "unknown") s.host = "";
    if (mode === "otherClient") s.rpcHost = "ssh:demo";
    if (mode === "busy") s.active = true;
    if (mode === "exists") s.present = true;
    if (mode === "wrongSource") s.source = "other";
    if (mode === "switchChat") s.onAsk = () => { s.id = "different"; };
    if (mode === "switchProvider") s.onAsk = () => { s.target = "different"; };
    if (mode === "otherError") s.error = "HTTP 429";
    await f.run();
    assert.ok(!s.calls.includes("thread/fork"), mode);
    assert.equal(s.selected, 0, mode);
  }
});

test("原生不可用卡片先于查询失败也能识别，创建中切走不会抢回焦点", async () => {
  const f = fixture();
  f.state.error = "";
  assert.equal(f.missing({ closest: () => ({ textContent: "模型提供商不可用 此聊天使用的是 custom" }) }), "custom");
  assert.equal(f.missing({ closest: () => ({ textContent: "Model provider unavailable: custom2" }) }), "");
  f.state.error = "This chat uses model provider “custom”, which is no longer configured.";
  f.state.onFork = () => { f.state.id = "elsewhere"; };
  await f.run();
  assert.equal(f.state.refresh, 1);
  assert.equal(f.state.selected, 0);
});
