import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import * as mcp from "./agent-mcp-model.ts";

// 运行真实 hook 和对话框。RPC、窗口焦点与 React 状态均在夹具内，故障可按调用次序重放。
const sources = new Map<string, string>();
function fixture(file: string, invoke?: (command: string, args: any) => Promise<unknown>) {
  if (!sources.has(file)) {
    const source = readFileSync(new URL(file, import.meta.url), "utf8");
    sources.set(file, ts.transpileModule(source, { compilerOptions: {
      jsx: ts.JsxEmit.React, jsxFactory: "jsx", jsxFragmentFactory: "fragment",
      module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022,
    } }).outputText);
  }
  let cursor = 0;
  const slots: any[] = [];
  const nodes: { type: string; props: any; children: any[] }[] = [];
  const exports: Record<string, any> = {};
  const imports: Record<string, any> = {
    react: {
      useId: () => "dialog-title",
      useState: (initial: any) => {
        const index = cursor++;
        if (!(index in slots)) slots[index] = typeof initial === "function" ? initial() : initial;
        return [slots[index], (value: any) => {
          slots[index] = typeof value === "function" ? value(slots[index]) : value;
        }];
      },
      useRef: (current: unknown) => slots[cursor++] ??= { current },
      useEffect: (effect: () => void) => effect(),
    },
    "lucide-react": new Proxy({}, { get: (_, name) => name }),
    "@/components/ui/button": { Button: "button" },
    "./use-modal-shell": { useModalShell: () => ({}) },
    "@/i18n": {
      t: (text: string) => text,
      tf: (text: string, values: unknown[]) => text.replace(/\{(\d+)\}/g, (_, index) => String(values[index])),
    },
    "./app-support": {},
    "./agent-mcp-model": mcp,
    "./app-shared": {
      isSuccessStatus: (status: string) => status === "ok",
      normalizeSettings: (settings: unknown) => settings,
      stringifyError: String,
    },
    "@tauri-apps/api/core": { invoke },
  };
  vm.runInNewContext(sources.get(file)!, {
    exports, fragment: "fragment", require: (name: string) => imports[name],
    jsx: (type: string, props: any, ...children: any[]) => {
      const node = { type, props: props ?? {}, children };
      nodes.push(node);
      return node;
    },
  });
  return {
    nodes,
    render(name: string, props: object) {
      cursor = 0;
      nodes.length = 0;
      return exports[name](props);
    },
  };
}

test("公共内联表使用后端 TOML 列表，实时配置读取失败时保留上次成功的条目", async () => {
  const { render } = fixture("./use-context-entries.ts");
  const commonConfig = "mcp_servers = { one = { command = 'local' } }";
  const common = { mcpServers: [{ id: "one" }], plugins: [], skills: [] };
  const live = { mcpServers: [{ id: "other" }], plugins: [], skills: [] };
  const notices: string[] = [];
  let fail = false;
  const draw = () => render("useContextEntries", {
    commonConfig,
    run: (task: () => Promise<any>) => task(),
    call: async (command: string, args: any) => {
      if (command === "list_context_entries") {
        assert.deepEqual(Object.keys(args.request.settings), ["relayContextConfigContents"]);
        assert.equal(args.request.settings.relayContextConfigContents, commonConfig);
        return { status: "ok", entries: common };
      }
      assert.equal(command, "read_live_context_entries");
      if (fail) return { status: "failed", message: "无法读取 config.toml", entries: {} };
      return { status: "ok", entries: live };
    },
    showResultNotice: (_title: string, result: any) => notices.push(result.message),
  });
  await draw().refreshLiveContextEntries(true);
  assert.equal(draw().commonContextEntries, common);
  assert.equal(draw().liveContextEntries, live);
  fail = true;
  await draw().refreshLiveContextEntries(true);
  assert.equal(draw().liveContextEntries, live);
  assert.deepEqual(notices, ["无法读取 config.toml"]);
});

test("MCP 批量导入须依次解析、保存、同步，失败不关闭也不误报成功", async () => {
  for (const failure of ["parse", "save", "throw", "sync", "none"]) {
    const { render } = fixture("./use-context-entries.ts");
    const calls: string[] = [];
    const notices: string[] = [];
    const updates: string[] = [];
    const handler = render("useContextEntries", {
      run: async (task: () => Promise<any>) => {
        try { return await task(); } catch { return null; }
      },
      call: async (command: string, args: any) => {
        calls.push(command);
        if (command === "import_mcp_servers_json") {
          return { status: failure === "parse" ? "failed" : "ok", settings: { value: "candidate" } };
        }
        if (command === "save_settings") {
          assert.equal(args.settings.value, "candidate");
          if (failure === "throw") throw new Error("settings_revision_conflict");
          if (failure === "save") return { status: "failed", settings: { value: "old" } };
          return { status: "ok", settings: { value: "persisted" } };
        }
        assert.equal(command, "sync_live_context_entries");
        assert.equal(args.request.settings.value, "persisted");
        return { status: failure === "sync" ? "failed" : "ok", entries: {} };
      },
      acceptSavedSettings: (result: any) => {
        updates.push(result.settings.value);
        return result.settings;
      },
      showResultNotice: (_title: string, result: any) => notices.push(result.status),
    });
    const result = await handler.importMcpServersJson({}, "{}");
    const expected = ["import_mcp_servers_json", "save_settings", "sync_live_context_entries"];
    const count = failure === "parse" ? 1 : ["save", "throw"].includes(failure) ? 2 : 3;
    assert.deepEqual(calls, expected.slice(0, count));
    assert.deepEqual(updates, count === 3 ? ["persisted"] : []);
    assert.deepEqual(notices, failure === "throw" ? [] : [failure === "none" ? "ok" : "failed"]);
    if (failure === "none") assert.equal(result.value, "persisted");
    else assert.equal(result, null);
  }
});

test("Codex 已保存但同步失败，重试只同步已落盘的同一份公共配置", async () => {
  const { render } = fixture("./use-context-entries.ts");
  const calls: string[] = [];
  const persisted = { relayContextConfigContents: "saved" };
  let current = persisted;
  const hook = render("useContextEntries", {
    run: (task: () => unknown) => task(),
    call: async (command: string, args: any) => {
      calls.push(command);
      if (command === "apply_context_entry") return { status: "failed", saved: { settings: persisted } };
      if (command === "load_settings") return { status: "ok", settings: current };
      assert.equal(args.request.settings, persisted);
      return { status: "ok", entries: {} };
    },
    settingsRequestSeqRef: { current: 0 },
    acceptSavedSettings: (result: any) => assert.equal(result.settings, persisted),
    showResultNotice: () => {},
  });
  let retrySyncContents: string | undefined;
  const draft = { relayContextConfigContents: "draft" };
  assert.equal(await hook.applyContextEntry(draft, "mcp", "one", "body", {
    enabled: true, onSyncFailed: (contents: string) => { retrySyncContents = contents; },
  }), false);
  assert.equal(retrySyncContents, "saved");
  const retry = () => hook.applyContextEntry(draft, "mcp", "one", "body", { enabled: true, retrySyncContents });
  assert.equal(await retry(), true);
  current = { relayContextConfigContents: "external" };
  assert.equal(await retry(), false);
  assert.deepEqual(calls, ["apply_context_entry", "load_settings", "sync_live_context_entries", "load_settings"]);
});

test("MCP 回执迟到时重新加载新设置，失败重试仍绑定原来写入的配置", async () => {
  const { render } = fixture("./use-context-entries.ts");
  const settingsRequestSeqRef = { current: 0 };
  let refreshes = 0;
  let retryContents = "";
  const hook = render("useContextEntries", {
    settingsRequestSeqRef,
    run: (task: () => unknown) => task(),
    call: async () => {
      settingsRequestSeqRef.current++;
      return { status: "failed", saved: { settings: { relayContextConfigContents: "saved" } } };
    },
    syncExternalSettings: async () => { refreshes++; },
    acceptSavedSettings: () => assert.fail("旧回执覆盖了新设置"),
    showResultNotice: () => {},
  });
  const applied = await hook.applyContextEntry({}, "mcp", "one", "body", {
    onSyncFailed: (contents: string) => { retryContents = contents; },
  });
  assert.equal(applied, false);
  assert.equal(refreshes, 1);
  assert.equal(retryContents, "saved");
});

const mcpRequest = {
  kind: "mcp", targetAgents: ["codex"],
  targetRevisions: { codex: "codex-preview", claude: "claude-preview" },
  items: [{
    id: "one", command: "fixture", tomlBody: "command = 'fixture'", transport: "stdio",
    args: [], envKeys: [], headerKeys: [], warnings: [], existingAgents: ["codex", "claude"],
  }],
};

function dialog() {
  const { nodes, render } = fixture("./ResourceImportDialog.tsx");
  const confirmations: any[] = [];
  return {
    draw(request: object) {
      render("ResourceImportDialog", {
        pending: { fingerprint: "same", request: structuredClone(request) },
        onConfirm: (options: any) => confirmations.push(options),
      });
    },
    checks: () => nodes.filter(n => n.props.type === "checkbox").map(n => n.props),
    confirm: () => nodes.find(n => n.props["aria-busy"] !== undefined)!.props,
    includes: (text: string) => nodes.some(n => n.children.includes(text)),
    confirmations,
  };
}

test("相同指纹聚焦刷新保留 MCP 和提示词的手动目标，切换请求按指纹重建", () => {
  const app = readFileSync(new URL("./App.tsx", import.meta.url), "utf8");
  assert.match(app, /<ResourceImportDialog\s+key=\{pendingResourceImport\.fingerprint\}/);
  const mcp = dialog();
  mcp.draw(mcpRequest);
  mcp.checks()[0].onChange({ target: { checked: false } });
  mcp.checks()[1].onChange({ target: { checked: true } });
  mcp.draw(mcpRequest);
  mcp.draw(mcpRequest);
  assert.deepEqual(mcp.checks().map(c => c.checked), [false, true, false]);
  mcp.confirm().onClick();
  assert.deepEqual([...mcp.confirmations[0].agents], ["claude"]);

  const prompt = dialog();
  const request = { kind: "prompt", name: "fixture", targetAgents: ["codex"], tags: [], content: "demo" };
  prompt.draw(request);
  prompt.checks()[0].onChange({ target: { checked: false } });
  prompt.draw(request);
  prompt.draw(request);
  prompt.confirm().onClick();
  assert.deepEqual([...prompt.confirmations[0].agents], []);
  assert.equal(prompt.confirmations[0].applyPrompt, false);
});

test("一键导入展示各目标覆盖、停用和跳过的区别，部分成功锁定原选择", () => {
  const view = dialog();
  const disabled = {
    ...mcpRequest, targetAgents: ["codex", "claude", "grok"],
    items: [{ ...mcpRequest.items[0], tomlBody: "command='fixture'\nenabled=false" }],
  };
  view.draw(disabled);
  assert.ok(view.includes("覆盖并停用"));
  assert.ok(view.includes("跳过停用项，保留本机配置"));
  assert.ok(view.includes("新增为停用项"));
  for (const index of [0, 2]) view.checks()[index].onChange({ target: { checked: false } });
  view.draw(disabled);
  assert.equal(view.confirm().disabled, true);
  view.confirm().onClick();
  assert.equal(view.confirmations.length, 0);
  view.draw({ ...disabled, targetAgents: ["codex", "grok"], completedAgents: ["codex"] });
  assert.ok(view.checks().every(check => check.disabled));
  assert.ok(view.includes("已写入"));
  assert.ok(view.includes("重试导入"));
  view.confirm().onClick();
  assert.deepEqual([...view.confirmations[0].agents], ["codex", "grok"]);

  const modern = dialog();
  modern.draw({
    ...mcpRequest,
    targetAgents: ["codex", "claude"],
    items: [{
      ...mcpRequest.items[0], tomlBody: undefined, enabled: true,
      advancedKeys: ["disabled_tools"], claudeSkipReason: "跳过工具限制项",
    }],
  });
  assert.ok(modern.includes("disabled_tools"));
  assert.ok(modern.includes("覆盖同名配置并启用"));
  assert.ok(modern.includes("跳过此项，无法保留 disabled_tools"));
});

test("SSE 预览显示服务地址，只有不支持协议的目标时禁用确认", () => {
  const view = dialog();
  const request = {
    ...mcpRequest,
    items: [{ ...mcpRequest.items[0], transport: "sse", url: "https://example.invalid/events" }],
  };
  view.draw(request);
  assert.ok(view.includes("https://example.invalid/events"));
  assert.ok(view.includes("跳过此项，目标不支持 SSE"));
  assert.equal(view.confirm().disabled, true);
  view.checks()[1].onChange({ target: { checked: true } });
  view.draw(request);
  assert.equal(view.confirm().disabled, false);
});

test("目标版本变化时先更新预览，用户再次确认后才通知 MCP 页面重读", async () => {
  const versions: string[] = [];
  let refreshes = 0;
  const { render } = fixture("./use-provider-imports.ts", async (_command, args) => {
    if (args.action === "loadPending") return {
      status: "ok", fingerprint: "same",
      pending: { ...mcpRequest, targetRevisions: { claude: versions.length ? "changed" : "initial" } },
    };
    versions.push(args.payload.targetRevisions.claude);
    return versions.length === 1
      ? { status: "error", kind: "mcp", changed: true }
      : { status: "ok", kind: "mcp" };
  });
  const draw = () => render("useProviderImports", {
    showNotice: () => {}, refreshSettings: async () => { refreshes++; },
  });
  await draw().refreshPendingResourceImport();
  await draw().confirmPendingResourceImport({ agents: ["claude"] });
  assert.deepEqual(versions, ["initial"]);
  assert.equal(draw().pendingResourceImport.request.targetRevisions.claude, "changed");
  assert.equal(draw().mcpImportRevision, 0);
  await draw().confirmPendingResourceImport({ agents: ["claude"] });
  assert.deepEqual(versions, ["initial", "changed"]);
  assert.equal(draw().pendingResourceImport, null);
  assert.equal(draw().mcpImportRevision, 1);
  assert.equal(refreshes, 1);
});

test("窗口聚焦的旧响应不能覆盖新指纹，提交失败后读回进度，重复确认只提交一次", async () => {
  const loads: ((data: object) => void)[] = [];
  const confirmed: any[] = [];
  let refreshed = 0;
  const { render } = fixture("./use-provider-imports.ts", async (_command, args) => {
    if (args.action === "loadPending") return new Promise(resolve => loads.push(resolve));
    confirmed.push(args.payload);
    return { status: "error", kind: "mcp" };
  });
  const draw = () => render("useProviderImports", {
    showNotice: () => {}, refreshSettings: async () => { refreshed++; },
  });
  const first = draw().refreshPendingResourceImport();
  const second = draw().refreshPendingResourceImport();
  const response = { status: "ok", fingerprint: "new", pending: mcpRequest };
  loads[1](response);
  await second;
  loads[0]({ ...response, fingerprint: "old" });
  await first;
  const hook = draw();
  assert.equal(hook.pendingResourceImport.fingerprint, "new");
  const agents = ["codex", "claude"];
  const action = hook.confirmPendingResourceImport({ agents });
  await hook.confirmPendingResourceImport({ agents });
  assert.equal(confirmed.length, 1);
  assert.equal(confirmed[0].fingerprint, "new");
  assert.equal(confirmed[0].targetRevisions, mcpRequest.targetRevisions);
  loads[2]({ ...response, pending: { ...mcpRequest, targetAgents: agents, completedAgents: ["codex"] } });
  await action;
  assert.equal(refreshed, 1);
  assert.equal(draw().mcpImportRevision, 1);
  assert.deepEqual(draw().pendingResourceImport.request.completedAgents, ["codex"]);
  assert.equal(draw().resourceImportBusy, false);
});

test("确认或取消的回执晚于窗口聚焦刷新时，保留最新的一键导入请求", async () => {
  for (const action of ["confirmPending", "dismissPending"]) {
    let fingerprint = "first";
    let complete!: (response: object) => void;
    const { render } = fixture("./use-provider-imports.ts", async (_command, args) => {
      if (args.action === "loadPending") return { status: "ok", fingerprint, pending: mcpRequest };
      assert.equal(args.action, action);
      assert.equal(args.payload.fingerprint, "first");
      return new Promise(resolve => { complete = resolve; });
    });
    const draw = () => render("useProviderImports", {
      showNotice: () => {}, refreshSettings: async () => null,
    });
    await draw().refreshPendingResourceImport();
    const first = draw();
    const pending = action === "confirmPending"
      ? first.confirmPendingResourceImport({ agents: ["codex"] })
      : first.dismissPendingResourceImport();
    fingerprint = "next";
    await draw().refreshPendingResourceImport();
    assert.equal(draw().pendingResourceImport.fingerprint, "next");
    complete({ status: "ok", kind: "mcp", pending: null });
    await pending;
    assert.equal(draw().pendingResourceImport.fingerprint, "next");
    assert.equal(draw().resourceImportBusy, false);
  }
});

test("cc-switch 用当前预览确认，迟到的旧库列表和失败设置回执都不能覆盖当前状态", async () => {
  const { render } = fixture("./use-provider-imports.ts");
  let resolveOld!: (value: any) => void;
  const old = new Promise(resolve => { resolveOld = resolve; });
  const fresh = { status: "ok", previewRevision: "new", providers: [] };
  const loads = [old, Promise.resolve(fresh), Promise.resolve({ ...fresh, previewRevision: "changed" })];
  const submitted: any[] = [];
  const draw = () => render("useProviderImports", {
    run: (task: () => Promise<unknown>) => task(),
    call: async (command: string, args: unknown) => {
      if (command === "load_ccs_providers") return loads.shift();
      assert.equal(command, "import_ccs_providers");
      submitted.push(args);
      return { status: "failed", settings: {} };
    },
    showResultNotice() {},
    setSettings: () => assert.fail("失败回执不能覆盖当前设置"),
    setSettingsForm: () => assert.fail("失败回执不能覆盖草稿"),
    refreshSettings: () => assert.fail("失败时只需重读预览"),
  });
  const stale = draw().refreshCcsProviders(true);
  await draw().refreshCcsProviders(true);
  resolveOld({ status: "ok", previewRevision: "old", providers: [] });
  await stale;
  assert.equal(draw().ccsProviders.previewRevision, "new");
  assert.equal(await draw().importCcsProviders({}, ["one"], "new"), false);
  assert.deepEqual(JSON.parse(JSON.stringify(submitted)), [{ bindings: {}, only: ["one"], previewRevision: "new" }]);
  assert.equal(draw().ccsProviders.previewRevision, "changed");
});
