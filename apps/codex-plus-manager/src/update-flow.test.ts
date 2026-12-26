import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";
import { UpdateNotifications, hasUpdateAsset, updateAssetKey } from "./update-notification.ts";
import { readAppSource } from "./app-source.test-helper.ts";

const source = readAppSource();
const file = ts.createSourceFile("App.tsx", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);

function handler(name: string, dependencies: Record<string, unknown>): (...args: any[]) => Promise<void> {
  let expression = "";
  const visit = (node: ts.Node) => {
    if (ts.isVariableDeclaration(node) && node.name.getText(file) === name && node.initializer) expression = node.initializer.getText(file);
    ts.forEachChild(node, visit);
  };
  visit(file);
  assert.ok(expression, `missing ${name}`);
  const javascript = ts.transpileModule(`const handler = ${expression};`, { compilerOptions: { target: ts.ScriptTarget.ES2022 } }).outputText;
  const scope = { hasUpdateAsset, updateAssetKey, ...dependencies };
  return new Function(...Object.keys(scope), `${javascript}; return handler;`)(...Object.values(scope));
}

const release = {
  status: "ok", message: "发现可用更新。", currentVersion: "1.10.0", latestVersion: "v1.11.0",
  releaseSummary: "### 新增\n- **更新弹窗**", updateAvailable: true, assetName: "update.dmg", assetUrl: "https://example.test/update.dmg",
};

test("actual update check keeps About data, never prompts in the background, and allows manual prompts", async () => {
  const notices: unknown[] = [];
  const updates: unknown[] = [];
  const prompts: unknown[] = [];
  const notifications = new UpdateNotifications(() => ({ getItem: () => null, setItem: () => {} }));
  notifications.setPreferences({ autoCheck: true, skippedVersion: "", autoDownload: true });
  const pending = { current: null };
  let response: any = release;
  const check = handler("checkUpdate", {
    // 后台自动下载另有用例；这里只看检查与提示。
    downloadUpdateInBackground: () => {},
    updateCheckPending: pending, updateInstallPending: { current: false },
    call: async () => { if (response instanceof Error) throw response; return response; },
    setUpdate: (value: unknown) => updates.push(value), setUpdatePrompt: (value: unknown) => prompts.push(value),
    updateNotifications: { current: notifications }, showNotice: (...args: unknown[]) => notices.push(args),
    t: (value: string) => value, stringifyError: String, ensureUpdatePreferences: async () => {},
  });
  // 后台检查到新版本不弹窗：只记下结果（侧栏卡片和「版本与更新」据此提示）。
  await check(true);
  assert.deepEqual(prompts, []);
  assert.equal(updates.length, 1);
  notifications.muteToday();
  await check(true);
  assert.equal(prompts.length, 0);
  assert.equal(updates.length, 2, "About remains usable while automatic reminders are muted");
  await check(false);
  assert.equal(prompts.length, 1, "manual checks open the dialog even when muted");
  response = { ...release, status: "failed" };
  await check(true);
  assert.equal(updates.length, 3, "background failures preserve the previous usable release");
  assert.equal(notices.length, 0);
  response = new Error("offline");
  await check(true);
  assert.equal(notices.length, 0);
  await check(false);
  assert.equal(notices.length, 1);
  assert.equal(pending.current, null);
});

test("a manual check reuses an in-flight background request and overrides today's mute", async () => {
  const notifications = new UpdateNotifications(() => ({ getItem: () => null, setItem: () => {} }));
  notifications.setPreferences({ autoCheck: true, skippedVersion: "", autoDownload: true });
  notifications.muteToday();
  const prompts: unknown[] = [];
  let requests = 0;
  let finish!: (value: unknown) => void;
  const response = new Promise((resolve) => { finish = resolve; });
  const check = handler("checkUpdate", {
    // 后台自动下载另有用例；这里只看检查与提示。
    downloadUpdateInBackground: () => {},
    updateCheckPending: { current: null }, updateInstallPending: { current: false },
    call: async () => { requests++; return response; }, setUpdate: () => {},
    setUpdatePrompt: (value: unknown) => prompts.push(value), updateNotifications: { current: notifications },
    showNotice: () => {}, t: (value: string) => value, stringifyError: String, ensureUpdatePreferences: async () => {},
  });
  const background = check(true);
  await check(false);
  finish(release);
  await background;
  assert.equal(requests, 1);
  assert.deepEqual(prompts, [release]);
});

test("切换更新通道后，旧请求的迟到响应不会下载、弹窗或清掉新请求", async () => {
  const notifications = new UpdateNotifications(() => ({ getItem: () => null, setItem: () => {} }));
  const pending = { current: null };
  const finish: Array<(result: unknown) => void> = [];
  const events: unknown[] = [];
  const check = handler("checkUpdate", {
    updateCheckPending: pending, updateInstallPending: { current: false }, updateNotifications: { current: notifications },
    call: () => new Promise(resolve => finish.push(resolve)),
    setUpdate: (value: unknown) => events.push(value), setUpdatePrompt: () => events.push("prompt"),
    downloadUpdateInBackground: () => events.push("download"), showNotice: () => events.push("notice"),
    t: String, stringifyError: String,
  });
  const oldCheck = check();
  // 已保存的通道发生变化，取消对上个通道请求的复用。
  pending.current = null;
  const newCheck = check();
  finish[0]({ ...release, channel: "beta", prerelease: true });
  await oldCheck;
  assert.deepEqual(events, []);
  assert.ok(pending.current);
  finish[1](release);
  await newCheck;
  assert.deepEqual(events, [release, "download", "prompt"]);
  assert.equal(pending.current, null);
});

test("background checks load saved preferences first, honor auto-check off and skipped versions, manual checks still prompt", async () => {
  const notifications = new UpdateNotifications(() => ({ getItem: () => null, setItem: () => {} }));
  const prompts: unknown[] = [];
  const notices: unknown[] = [];
  let requests = 0;
  let loads = 0;
  let saved = { autoCheck: false, skippedVersion: "", autoDownload: true };
  let response: any = release;
  const check = handler("checkUpdate", {
    // 后台自动下载另有用例；这里只看检查与提示。
    downloadUpdateInBackground: () => {},
    updateCheckPending: { current: null }, updateInstallPending: { current: false },
    call: async () => { requests++; return response; }, setUpdate: () => {},
    setUpdatePrompt: (value: unknown) => prompts.push(value), updateNotifications: { current: notifications },
    showNotice: (...args: unknown[]) => notices.push(args), t: (value: string) => value, stringifyError: String,
    // 模拟启动时设置尚未加载：后台检查先读一次已保存的偏好。
    ensureUpdatePreferences: async () => { loads++; notifications.setPreferences(saved); },
  });
  await check(true);
  assert.equal(loads, 1);
  assert.equal(requests, 0, "auto-check off skips the network request entirely");
  await check(true);
  assert.equal(loads, 1, "preferences are read once and then kept in sync by settings updates");
  await check(false);
  assert.equal(requests, 1, "manual checks ignore the auto-check switch");
  assert.deepEqual(prompts, [release]);

  saved = { autoCheck: true, skippedVersion: "v1.11.0", autoDownload: true };
  notifications.setPreferences(saved);
  await check(true);
  assert.equal(requests, 2);
  assert.equal(prompts.length, 1, "background checks never open the dialog");
  assert.equal(notifications.shouldRemind(release), false, "a skipped version hides the sidebar reminder");
  assert.equal(notices.length, 0);
  await check(false);
  assert.equal(prompts.length, 2, "manual checks still show the skipped version");
  response = { ...release, latestVersion: "v1.12.0" };
  await check(true);
  assert.equal(prompts.length, 2);
  assert.equal(notifications.shouldRemind(response), true, "a newer release than the skipped one is reminded again");
});

test("installing the prompted release prevents duplicate downloads and preserves retry data on failure", async () => {
  const states: any[] = [];
  const updates: any[] = [];
  const calls: any[] = [];
  const pending = { current: false };
  let callback: (event: any) => void = () => {};
  let finish!: (result: unknown) => void;
  const result = new Promise((resolve) => { finish = resolve; });
  let unlistened = 0;
  const install = handler("performUpdate", {
    releaseOf: handler("releaseOf", {}), updateDownloads: { current: new Map() },
    update: { ...release, latestVersion: "v1.12.0" }, updateInstallPending: pending,
    setUpdateInstallProgress: (state: unknown) => states.push(state), setUpdate: (state: unknown) => updates.push(state),
    t: (value: string) => value, stringifyError: String, showNotice: () => {},
    window: { setTimeout: () => 1, clearTimeout: () => {} },
    listen: async (_event: string, listener: typeof callback) => { callback = listener; return () => unlistened++; },
    call: async (command: string, args: unknown) => { calls.push({ command, args }); return result; },
    run: async (task: () => unknown) => task(),
  });
  const beta = { ...release, latestVersion: "v1.11.0-beta.1", prerelease: true,
    assetSha256: "a".repeat(64), checksumsUrl: "https://example.test/SHA256SUMS.txt" };
  const task = install(beta);
  await Promise.resolve();
  await install(beta);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].args.release.version, beta.latestVersion);
  assert.equal(calls[0].args.release.prerelease, true);
  assert.equal(calls[0].args.release.asset_sha256, beta.assetSha256);
  assert.equal(calls[0].args.release.checksums_url, beta.checksumsUrl);
  callback({ payload: { stage: "downloading", percent: 68 } });
  assert.equal(states.at(-1).percent, 68);
  finish({ status: "failed", message: "network failure", progress: 0 });
  await task;
  assert.equal(pending.current, false);
  assert.equal(unlistened, 1);
  assert.equal(states.at(-1).failed, true);
  assert.equal(updates[0].assetUrl, release.assetUrl, "failed installs retain their original asset for retry from About");
  await install(release);
  assert.equal(calls.length, 2);
});

test("a progress listener failure clears the installation lock and shows the error", async () => {
  const pending = { current: false };
  const states: any[] = [];
  const install = handler("performUpdate", {
    releaseOf: handler("releaseOf", {}), updateDownloads: { current: new Map() },
    update: release, updateInstallPending: pending, t: (value: string) => value, stringifyError: String,
    setUpdateInstallProgress: (state: unknown) => states.push(state), showNotice: () => {},
    window: { setTimeout: () => 1, clearTimeout: () => {} },
    listen: async () => { throw new Error("listener unavailable"); },
  });
  await install();
  assert.equal(pending.current, false);
  assert.equal(states.at(-1).failed, true);
  assert.match(states.at(-1).message, /listener unavailable/);
});

test("有可用更新时自动下载：只下载不安装，下好后标记已下载；关掉开关或已下好时不下载", async () => {
  const calls: Array<[string, unknown]> = [];
  const states: unknown[] = [];
  let updateState: any = release;
  const notifications = new UpdateNotifications(() => ({ getItem: () => null, setItem: () => {} }));
  notifications.setPreferences({ autoCheck: true, skippedVersion: "", autoDownload: true });
  const download = handler("downloadUpdateInBackground", {
    releaseOf: handler("releaseOf", {}),
    updateNotifications: { current: notifications },
    ensureUpdatePreferences: async () => { throw new Error("preferences should already be loaded"); },
    visibleDownload: { current: null }, updateInstallPending: { current: false }, updateDownloads: { current: new Map() },
    setUpdateDownload: (value: unknown) => states.push(value),
    setUpdate: (updater: (current: unknown) => unknown) => { updateState = updater(updateState); },
    listen: async () => () => {},
    call: async (command: string, args: unknown) => { calls.push([command, args]); return { status: "ok", message: "", downloaded: true }; },
    isSuccessStatus: (status: string) => status === "ok", stringifyError: String,
  });
  const stable = { ...release, assetSha256: "b".repeat(64), checksumsUrl: "https://example.test/SHA256SUMS.txt" };
  updateState = stable;
  await download(stable);
  // 只调用 download_update，不调用 perform_update（不安装）。
  assert.deepEqual(calls.map(([command]) => command), ["download_update"]);
  const payload = (calls[0][1] as any).release;
  assert.equal(payload.asset_name, "update.dmg");
  assert.equal(payload.prerelease, false);
  assert.equal(payload.asset_sha256, stable.assetSha256);
  assert.equal(payload.checksums_url, stable.checksumsUrl);
  assert.equal(updateState.downloaded, true);
  assert.deepEqual(states.at(-1), { version: "v1.11.0", state: "ready", percent: 100 });

  // 后端说已经下好：直接标记，不再下载。
  calls.length = 0;
  await download({ ...release, downloaded: true });
  assert.equal(calls.length, 0);

  // 便携版即使收到旧窗口的安装包信息，也必须清掉下载状态且不调用安装器下载命令。
  const portable = { ...release, portableReleaseUrl: "https://github.com/BigPizzaV3/CodexPlusPlus/releases/tag/v1.11.0" };
  await download(portable);
  await download({ ...portable, downloaded: true });
  assert.equal(calls.length, 0);
  assert.equal(states.at(-1), null);

  // 关掉「有可用更新时自动下载」：不下载。
  const offNotifications = new UpdateNotifications(() => ({ getItem: () => null, setItem: () => {} }));
  offNotifications.setPreferences({ autoCheck: true, skippedVersion: "", autoDownload: false });
  const off = handler("downloadUpdateInBackground", {
    releaseOf: handler("releaseOf", {}),
    updateNotifications: { current: offNotifications },
    ensureUpdatePreferences: async () => { throw new Error("preferences should already be loaded"); },
    visibleDownload: { current: null }, updateInstallPending: { current: false }, updateDownloads: { current: new Map() },
    setUpdateDownload: () => {}, setUpdate: () => {}, listen: async () => () => {},
    call: async (command: string, args: unknown) => { calls.push([command, args]); return { status: "ok" }; },
    isSuccessStatus: () => true, stringifyError: String,
  });
  await off(release);
  assert.equal(calls.length, 0);
  // 关闭自动下载后重建窗口，只订阅已有任务，任务消失也不能自动重试。
  await off({ ...release, downloading: true });
  assert.equal(calls.length, 1);
  assert.equal((calls[0][1] as any).waitOnly, true);
});

test("启动时设置未加载：后台下载先读偏好，关掉自动下载就不下载", async () => {
  const calls: string[] = [];
  const notifications = new UpdateNotifications(() => ({ getItem: () => null, setItem: () => {} }));
  let loads = 0;
  const download = handler("downloadUpdateInBackground", {
    releaseOf: handler("releaseOf", {}),
    updateNotifications: { current: notifications },
    ensureUpdatePreferences: async () => {
      loads++;
      notifications.setPreferences({ autoCheck: true, skippedVersion: "", autoDownload: false });
    },
    visibleDownload: { current: null }, updateInstallPending: { current: false }, updateDownloads: { current: new Map() },
    setUpdateDownload: () => {}, setUpdate: () => {}, listen: async () => () => {},
    call: async (command: string) => { calls.push(command); return { status: "ok" }; },
    isSuccessStatus: () => true, stringifyError: String,
  });
  await download(release);
  assert.equal(loads, 1, "未读到偏好时先读一次设置");
  assert.equal(calls.length, 0, "关掉自动下载后启动检查不再下载");
});

test("跨通道下载按安装包隔离进度和等待任务，旧下载结束后仍复用新下载", async () => {
  const beta = { ...release, latestVersion: "v1.12.0-beta.1", assetName: "beta.dmg", assetUrl: "https://example.test/beta.dmg", assetSha256: "b".repeat(64) };
  const pending: Array<(value: unknown) => void> = [];
  const listeners = new Set<(event: unknown) => void>();
  const installs: string[] = [];
  const states: any[] = [];
  let current: any = beta;
  const notifications = new UpdateNotifications();
  notifications.setPreferences({ autoCheck: true, skippedVersion: "", autoDownload: true });
  const deps = {
    releaseOf: handler("releaseOf", {}), updateNotifications: { current: notifications },
    visibleDownload: { current: null }, updateDownloads: { current: new Map() }, updateInstallPending: { current: false },
    setUpdate: (value: any) => { current = typeof value === "function" ? value(current) : value; },
    setUpdateDownload: (state: unknown) => states.push(state), setUpdateInstallProgress: () => {},
    t: String, stringifyError: String, isSuccessStatus: (status: string) => status === "ok", showNotice: () => {},
    window: { setTimeout: () => 1, clearTimeout: () => {} }, run: (task: () => unknown) => task(),
    listen: async (name: string, fn: (event: unknown) => void) => {
      if (name === "update-download-progress") listeners.add(fn);
      return () => listeners.delete(fn);
    },
    call: async (name: string, args: any) => {
      if (name === "download_update") return new Promise((resolve) => pending.push(resolve));
      assert.equal(name, "perform_update");
      installs.push(args.release.version);
      return { status: "ok", message: "ok" };
    },
  };
  const download = handler("downloadUpdateInBackground", deps);
  const install = handler("performUpdate", deps);
  const old = download(release);
  const fresh = download(beta);
  await Promise.resolve();
  assert.equal(pending.length, 2);
  for (const candidate of [beta, release, { ...beta, assetName: "other.dmg" }, { ...beta, assetSha256: "c".repeat(64) }]) {
    const payload = {
      stage: "downloading", version: candidate.latestVersion, assetName: candidate.assetName,
      assetSha256: "assetSha256" in candidate ? candidate.assetSha256 : null,
      percent: candidate === beta ? 36 : 98,
    };
    for (const listener of listeners) listener({ payload });
  }
  pending[0]({ status: "ok" });
  await old;
  assert.deepEqual(states.at(-1), { version: beta.latestVersion, state: "downloading", percent: 36 });
  assert.equal(current.downloaded, undefined);
  const repeated = download(beta);
  const installing = install(beta);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(pending.length, 2, "Beta 的重复检查应复用原下载");
  assert.deepEqual(installs, [], "安装必须等待 Beta 完成");
  pending[1]({ status: "ok" });
  await Promise.all([fresh, repeated, installing]);
  assert.deepEqual(installs, [beta.latestVersion]);
  assert.equal(deps.updateDownloads.current.size, 0);
  assert.equal(listeners.size, 0);
});

test("downloadUpdateInBackground 只依据已加载的更新偏好，不再直接读设置草稿", () => {
  const start = source.indexOf("const downloadUpdateInBackground");
  const finish = source.indexOf("const performUpdate", start);
  assert.ok(start >= 0 && finish > start);
  const body = source.slice(start, finish);
  assert.ok(body.includes("autoDownloadEnabled()"));
  assert.ok(!body.includes("settingsRef.current?.settings.updateAutoDownload"));
});
