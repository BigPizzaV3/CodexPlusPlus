import assert from "node:assert/strict";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { pageVisibleForTool } from "./page-groups.ts";
import { readAppSource } from "./app-source.test-helper.ts";
import { rebaseSettingsReceipt } from "./settings-rebase.ts";

const text = readAppSource();
const app = ts.createSourceFile("App.tsx", text, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);

function declaration(name: string): ts.VariableDeclaration {
  let result: ts.VariableDeclaration | undefined;
  const visit = (node: ts.Node) => {
    if (ts.isVariableDeclaration(node) && node.name.getText(app) === name) result = node;
    ts.forEachChild(node, visit);
  };
  visit(app);
  assert.ok(result, name);
  return result;
}

const transpile = (source: string) =>
  ts.transpileModule(source, {
    compilerOptions: { target: ts.ScriptTarget.ES2022 },
  }).outputText;

function runSwitchToolHarness(options: {
  initialTool: string;
  initialRoute: string;
  dirtyPage?: string;
  confirmDiscard?: () => boolean;
  pendingEdits?: Record<string, unknown>;
  callImpl: (command: string, args?: Record<string, unknown>) => Promise<unknown>;
}) {
  let activeTool = options.initialTool;
  let route = options.initialRoute;
  let settingsForm: Record<string, unknown> = {
    activeTool: options.initialTool,
    revision: "rev-1",
    relayProfiles: [{ id: "relay-legacy-gw", name: "系统默认" }],
  };
  const settings = { settings: settingsForm };
  settingsForm = { ...settingsForm, ...options.pendingEdits };
  const calls: Array<{ command: string; args: Record<string, unknown> | undefined }> = [];
  const navigations: Array<{ target: string; opts?: unknown }> = [];
  const notices: Array<{ title: string; detail: unknown; tone?: string }> = [];
  const resultNotices: Array<{ title: string; result: unknown }> = [];
  let refreshed = 0;
  const navigationSequence = { current: 0 };

  const switchToolSource = declaration("switchTool").getText(app);
  const code = transpile(`
    const ${switchToolSource};
    globalThis.__switchTool = switchTool;
  `);

  const context = vm.createContext({
    activeTool,
    route,
    navigationSequence,
    latestToolSwitch: { current: 0 },
    dirtyPage: { current: options.dirtyPage ?? null },
    confirmDiscard: options.confirmDiscard,
    settings,
    settingsForm,
    toolEntries: [
      { id: "codex", name: "Codex", switchable: true },
      { id: "claude-desktop", name: "Claude Desktop", switchable: true },
    ],
    routes: [
      { id: "claude", tools: ["claude-desktop"] },
      { id: "relay", tools: ["codex"] },
      { id: "home" },
    ],
    globalNavigationRoutes: ["home"],
    agentHomeRoute: { codex: "relay", "claude-desktop": "claude" },
    agentEntryRoute: (toolId: string) => (toolId === "codex" ? "relay" : "claude"),
    pageVisibleForTool,
    isSuccessStatus: (status?: string) => status === "ok" || status === "accepted",
    normalizeSettings: (value: unknown) => value,
    setActiveTool: (next: string) => { activeTool = next; },
    setRoute: (next: string) => { route = next; },
    setSettingsForm: (next: Record<string, unknown> | ((current: Record<string, unknown>) => Record<string, unknown>)) => {
      settingsForm = typeof next === "function" ? next(settingsForm) : next;
    },
    acceptSavedSettings: (result: { settings: typeof settingsForm }, before: typeof settingsForm) => {
      settingsForm = rebaseSettingsReceipt(settingsForm, before, result.settings);
    },
    navigate: async (target: string, opts?: unknown) => {
      navigations.push({ target, opts });
      route = target;
    },
    run: async <T,>(task: () => Promise<T>): Promise<T | null> => {
      try {
        return await task();
      } catch (error) {
        notices.push({ title: "调用失败", detail: String(error), tone: "failed" });
        return null;
      }
    },
    call: async (command: string, args?: Record<string, unknown>) => {
      calls.push({ command, args });
      return options.callImpl(command, args);
    },
    showNotice: (title: string, detail: unknown, tone?: string) => {
      notices.push({ title, detail, tone });
    },
    showResultNotice: (title: string, result: unknown) => {
      resultNotices.push({ title, result });
    },
    refreshSettings: async () => { refreshed += 1; },
    t: (value: string) => value,
    tf: (value: string, args: unknown[]) =>
      value.replace(/\{(\d+)\}/g, (_, index) => String(args[Number(index)])),
  });

  vm.runInContext(code, context);
  return {
    switchTool: context.__switchTool as (toolId: string, destination?: string) => Promise<void>,
    openPage: (next: string) => { navigationSequence.current++; route = next; },
    edit: (edits: Record<string, unknown>) => { settingsForm = { ...settingsForm, ...edits }; },
    state: () => ({ activeTool, route, settingsForm, calls, navigations, notices, resultNotices, refreshed }),
  };
}

test("切 Agent 回执到达前进入会话页，成功和失败都保留新页面及编辑", async () => {
  for (const status of ["ok", "failed"]) {
    const harness = runSwitchToolHarness({
      initialTool: "claude-desktop", initialRoute: "claude",
      callImpl: async () => ({ status, settings: { activeTool: "codex", revision: "rev-2" } }),
    });
    const switching = harness.switchTool("codex", "relay");
    harness.openPage("sessions");
    harness.edit({ preference: "changed" });
    await switching;
    const state = harness.state();
    assert.equal(state.route, "sessions");
    assert.deepEqual(state.navigations, []);
    assert.equal(state.activeTool, status === "ok" ? "codex" : "claude-desktop");
    assert.equal(state.settingsForm.preference, "changed");
  }
});

test("从提示词草稿跳到其他 Agent，取消放弃时不写入工具选择也不切页", async () => {
  const harness = runSwitchToolHarness({
    initialTool: "codex", initialRoute: "prompts", dirtyPage: "prompts",
    confirmDiscard: () => false,
    callImpl: async () => ({ status: "ok" }),
  });
  await harness.switchTool("claude-desktop", "claude");
  const state = harness.state();
  assert.equal(state.activeTool, "codex");
  assert.equal(state.route, "prompts");
  assert.deepEqual(state.calls, []);
  assert.deepEqual(state.navigations, []);
});

test("switchTool 使用独立 set_active_tool 命令，避免携带无关旧供应商快照导致切 Agent 被拒 (#3930)", async () => {
  const harness = runSwitchToolHarness({
    initialTool: "claude-desktop",
    initialRoute: "claude",
    callImpl: async () => ({
      status: "ok",
      message: "已切换工具。",
      settings: { activeTool: "codex", revision: "rev-2" },
    }),
  });

  await harness.switchTool("codex", "relay");
  const state = harness.state();
  assert.equal(state.calls.length, 1);
  assert.equal(state.calls[0].command, "set_active_tool");
  assert.deepEqual({ ...state.calls[0].args }, { toolId: "codex" });
  assert.equal(state.activeTool, "codex");
  assert.equal(state.route, "relay");
});

test("工具切换返回时保留等待期间的编辑，跟随服务器更新的供应商", async () => {
  const harness = runSwitchToolHarness({
    initialTool: "claude-desktop", initialRoute: "claude",
    pendingEdits: { pending: true },
    callImpl: async () => ({
      status: "ok",
      settings: { activeTool: "codex", revision: "rev-2", relayProfiles: [{ id: "updated" }] },
    }),
  });
  const saving = harness.switchTool("codex", "relay");
  harness.edit({ preference: "changed" });
  await saving;
  assert.deepEqual(harness.state().settingsForm, {
    activeTool: "codex", revision: "rev-2", relayProfiles: [{ id: "updated" }], pending: true, preference: "changed",
  });
});

test("switchTool 后端返回 status=failed 时同时回滚 activeTool 与 route，不继续导航并提示失败原因 (#3930)", async () => {
  const harness = runSwitchToolHarness({
    initialTool: "claude-desktop",
    initialRoute: "claude",
    callImpl: async () => ({
      status: "failed",
      message: "切换工具失败：磁盘只读",
      settings: { activeTool: "claude-desktop", revision: "rev-1" },
    }),
  });

  await harness.switchTool("codex", "relay");
  const state = harness.state();
  assert.equal(state.activeTool, "claude-desktop", "失败时应回滚侧栏 activeTool");
  assert.equal(state.route, "claude", "失败时应同步回滚右侧 route，避免左右状态不一致");
  assert.equal(state.navigations.length, 0, "失败时不应继续 navigate 到目标页");
  assert.equal(state.resultNotices.length, 1, "后端返回 failed 时应向用户提示失败原因");
  assert.equal(state.refreshed, 1);
});

test("switchTool 调用抛错时同样同步回滚 activeTool 与 route (#3930)", async () => {
  const harness = runSwitchToolHarness({
    initialTool: "claude-desktop",
    initialRoute: "claude",
    callImpl: async () => {
      throw new Error("ipc failed");
    },
  });

  await harness.switchTool("codex", "relay");
  const state = harness.state();
  assert.equal(state.activeTool, "claude-desktop");
  assert.equal(state.route, "claude", "IPC 抛错时也应回滚已乐观修改的 route");
  assert.equal(state.navigations.length, 0);
  assert.equal(state.notices.length, 1);
  assert.equal(state.refreshed, 1);
});

test("uiLanguage 静默同步失败时不把 failed 响应回写进 settings (#3930)", () => {
  const start = text.indexOf("const syncedUiLanguageRef");
  assert.ok(start >= 0);
  const block = text.slice(start, start + 900);
  assert.match(
    block,
    /if\s*\(!result\?\.settings\s*\|\|\s*!isSuccessStatus\(result\.status\)\)\s*return;/,
    "uiLanguage 同步遇到 failed 响应时必须直接返回，不能覆盖状态引发循环重试",
  );
});
