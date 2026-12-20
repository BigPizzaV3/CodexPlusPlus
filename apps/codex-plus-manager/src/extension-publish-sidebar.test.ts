import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { it } from "node:test";
import { setImmediate } from "node:timers/promises";

const renderer = readFileSync(new URL("../../../assets/inject/renderer-inject.js", import.meta.url), "utf8");
function segment(from: string, to: string) {
  const start = renderer.indexOf(from);
  const end = renderer.indexOf(to, start);
  assert.ok(start >= 0 && end > start, `missing renderer segment: ${from}`);
  return renderer.slice(start, end);
}

const report = {
  id: "demo", name: "<Demo>", version: "1.2.3", description: "", suggestedRepoName: "demo", publishedRepo: null,
  gh: { ready: true, account: "dev" }, bytes: 1500, files: 5, errors: [], secrets: [], warnings: [],
  hasPreview: true, hasScreenshots: false, hasReadme: false, hasLicense: false,
};
const success = { ok: true, version: "1.2.4", repo: "dev/demo", steps: [{ step: "推送", ok: true, output: "<ok>" }] };

// 取生成物中的真实菜单入口、桥接分发和发布逻辑；只替换 DOM、时钟及宿主 I/O。
const runtime = new Function("env", `
const { document, window, navigator, postJson, setTimeout, clearTimeout, loadUserScripts, showToast } = env;
let codexPlusExtensionsFilter = "installed", codexPlusExtensionsSelected = null;
let codexPlusInventoryRequest = null, codexPlusUserScriptsLoaded = true;
const codexPlusActiveEntry = () => "extensions", refreshCodexPlusExtensionsView = () => env.events.push("redraw");
const codexPlusUiIsEnglish = () => true, codexPlusL = (_, en) => en;
const codexPlusTranslatePlainText = text => ({ "推送": "Push", "未连接": "Disconnected" }[text] || text);
const codexPlusT = text => ({ "推送": "Push", "未连接": "Disconnected" }[text] || text);
const codexPlusDiscoveryIcons = { close: "" }, clearCodexPlusExtensionReadmes = () => env.events.push("clear");
${segment("  function escapeHtml(value)", "  function confirmDelete(")}
${segment("function codexPlusValidPublishVersion(", "  const codexPlusSidebarPeekEase =")}
${segment("  const codexPlusExtensionSources = {", "  // ── 排序 ──")}
${segment("  async function loadCodexPlusPublished(", "  /** 删除仓库不可恢复")}
${segment("  function handleCodexPlusExtensionSourcesClick(", "  function handleCodexPlusExtensionSourcesInput(")}
${segment("  async function openCodexPlusExtensionPublish(", "  // 生成文件，勿手改：node scripts/assemble-provider-editing.mjs")}
return { click: handleCodexPlusExtensionSourcesClick, mine: codexPlusExtensionSources.mine,
  load: loadCodexPlusPublished, manage: runCodexPlusPublished, loaded: () => codexPlusUserScriptsLoaded };
`);

function fixture(check: unknown = report, publish: unknown = success) {
  const nodes = new Map<string, ReturnType<typeof control>>();
  function control() {
    return {
      value: "", textContent: "", innerHTML: "", disabled: false, hidden: false, dataset: {},
      focus() {}, scrollIntoView() {}, setAttribute() {}, onclick() {}, oninput() {},
    };
  }
  const node = (key: string) => {
    if (!nodes.has(key)) nodes.set(key, control());
    return nodes.get(key)!;
  };
  const querySelector = (selector: string) => node(selector.replace(/^\[data-codex-publish-(.+)\]$/, "$1"));
  const body = Object.assign(node("body"), {
    querySelector,
    querySelectorAll(selector: string) {
      const key = selector.slice("[data-codex-publish-".length, -1);
      const dataKey = `codexPublish${key[0].toUpperCase()}${key.slice(1)}`;
      return Array.from(body.innerHTML.matchAll(new RegExp(`data-codex-publish-${key}="([^"]+)"`, "g")),
        ([, value]) => Object.assign(node(value), { dataset: { [dataKey]: value } }));
    },
  });
  const dialog = {
    open: false, isConnected: false, querySelector, setAttribute() {}, onclose() {}, oncancel(_event: unknown) {},
    showModal() { this.open = true; }, close() { this.open = false; this.onclose(); }, remove() { this.isConnected = false; },
  };
  const page = { appendChild() { dialog.isConnected = true; } };
  const events: string[] = [];
  const calls: { action: string; payload: unknown }[] = [];
  const replies: Record<string, unknown> = { check, publish, mine: { entries: ["new"] } };
  const clock = new Set<() => void>();
  const api = runtime({
    document: { createElement: () => dialog },
    window: { open: (url: string) => events.push(url) },
    navigator: { clipboard: { writeText: (text: string) => events.push(text) } },
    postJson: (path: string, call: typeof calls[number]) => {
      assert.equal(path, "/extension-market/published");
      calls.push(call);
      return replies[call.action];
    },
    setTimeout: (fn: () => void) => { clock.add(fn); return fn; },
    clearTimeout: (fn: () => void) => clock.delete(fn),
    loadUserScripts: () => events.push("local"),
    showToast: (message: string) => events.push(message), events,
  });
  const open = () => api.click({
    closest: (selector: string) => selector === ".codex-plus-extension-menu" ? { hidePopover() {} } : page,
    getAttribute: (key: string) => key === "data-codex-extension-publish" ? "demo" : null,
  });
  node("version").value = report.version;
  node("repo").value = report.suggestedRepoName;
  assert.equal(open(), true);
  return { api, events, calls, replies, open, node, dialog, body, clock, submit: node("submit") };
}

it("checks via the card menu, validates the draft and cancels without a write", async () => {
  const { node, body, submit, dialog, calls } = fixture();
  await setImmediate();
  assert.ok(dialog.open);
  assert.match(body.innerHTML, /&lt;Demo&gt;/);
  assert.match(body.innerHTML, /Cover.*Included.*Screenshots.*Missing.*README.*Generated on publish.*LICENSE.*Missing/);
  assert.match(body.innerHTML, /data-codex-publish-license="none" aria-pressed="true"/);
  node("version").value = "1.0";
  node("version").oninput();
  assert.ok(submit.disabled && node("patch").disabled);
  node("version").value = "1.2.3";
  node("repo").value = "..";
  node("repo").oninput();
  assert.ok(submit.disabled);
  node("repo").value = "demo";
  node("minor").onclick();
  assert.equal(node("version").value, "1.3.0");
  assert.equal(submit.disabled, false);
  node("cancel").onclick();
  assert.equal(dialog.isConnected, false);
  assert.deepEqual(calls, [{ action: "check", payload: { id: "demo" } }]);
});

it("blocks publishing when signed out or flagged and ignores checks after close", async () => {
  for (const issue of [{ gh: { ready: false, message: "offline" } }, { secrets: [{ file: "a", line: 1, kind: "token", value: "NOT_SHOWN" }] }]) {
    const { submit, body, calls } = fixture({ ...report, ...issue });
    await setImmediate();
    assert.match(body.innerHTML, /data-codex-publish-recheck/);
    assert.doesNotMatch(body.innerHTML, /NOT_SHOWN/);
    assert.ok(submit.disabled);
    await submit.onclick();
    assert.equal(calls.length, 1);
  }
  const pending = fixture();
  pending.node("close").onclick();
  await setImmediate();
  assert.doesNotMatch(pending.body.innerHTML, /data-codex-publish-repo/);
});

it("requires a new version for an existing tag, sends one checked draft and refreshes after publishing", async () => {
  const { node, body, calls, replies, submit, events, api, clock } = fixture(report, { ok: false, errorCode: "version_taken", error: "taken", steps: [] });
  await setImmediate();
  await submit.onclick();
  assert.ok(submit.disabled);
  assert.equal(api.mine.busy, "");
  node("patch").onclick();
  node("apache-2.0").onclick();
  replies.publish = success;
  const first = submit.onclick();
  await submit.onclick();
  await first;
  assert.deepEqual(calls.map(call => call.action), ["check", "publish", "publish", "mine"]);
  assert.deepEqual(calls[2].payload, {
    id: "demo", repoName: "demo", version: "1.2.4", baseVersion: "1.2.3", account: "dev",
    publishedRepo: null, license: "apache-2.0", generateReadme: true,
  });
  assert.equal(clock.size, 0);
  assert.deepEqual(events, ["clear", "local"]);
  assert.deepEqual(api.mine.listing.entries, ["new"]);
  assert.match(body.innerHTML, /Push.*&lt;ok&gt;/);
  node("open").onclick();
  await node("install").onclick();
  assert.deepEqual(events.slice(-2), ["https://github.com/dev/demo", "codexplusplus://v1/extension/install?repo=dev%2Fdemo&source=publish"]);
});

it("preserves an existing repository and LICENSE, locks retries on an uncertain result", async () => {
  const { body, node, submit, calls } = fixture({ ...report, hasLicense: true, publishedRepo: "dev/demo" }, { status: "failed", message: "未连接" });
  await setImmediate();
  assert.match(body.innerHTML, /data-codex-publish-repo[^>]+readonly/);
  assert.doesNotMatch(body.innerHTML, /data-codex-publish-license=/);
  node("repo").value = "different";
  await submit.onclick();
  const payload = calls[1].payload as Record<string, unknown>;
  assert.equal(payload.repoName, "demo");
  assert.equal(payload.publishedRepo, "dev/demo");
  assert.equal(payload.license, "none");
  assert.match(node("result").innerHTML, /Disconnected.*Check the GitHub repository/);
  assert.ok(submit.hidden && submit.disabled);
});

it("keeps the repository locked after dismissing a long publish and discards an older listing", async () => {
  let resolve!: (value: unknown) => void;
  const { api, calls, clock, events, dialog, node, open, submit, replies } = fixture(report, new Promise(done => { resolve = done; }));
  await setImmediate();
  const pending = submit.onclick();
  let prevented = false;
  dialog.oncancel({ preventDefault: () => { prevented = true; } });
  assert.ok(prevented);
  clock.forEach(fn => fn());
  assert.equal(node("cancel").disabled, false);
  node("cancel").onclick();
  open();
  await api.manage("dev/demo", "unlist");
  assert.equal(calls.length, 2);
  resolve(success);
  await pending;
  assert.equal(api.loaded(), false);
  assert.equal(api.mine.loaded, false);
  assert.equal(api.mine.busy, "");
  assert.equal(events.includes("redraw"), false);
  replies.mine = new Promise(done => { resolve = done; });
  const old = api.load();
  replies.mine = { entries: ["fresh"] };
  await api.load(true);
  resolve({ entries: ["old"] });
  await old;
  assert.deepEqual(api.mine.listing.entries, ["fresh"]);
});
