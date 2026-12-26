import assert from "node:assert/strict";
import test from "node:test";
import type { BackendSettings } from "./app-types.ts";
import { action, find, gatewayUI, text } from "./gateway-ui.test-helper.ts";

const tick = () => new Promise<void>(resolve => setImmediate(resolve));

function settingsFixture() {
  const ui = gatewayUI(undefined, { pickDirectory: async () => "fixture.json" });
  const previous: BackendSettings = ui.normalizeSettings({
    ...ui.defaultSettings,
    revision: "before",
    relayProfiles: [{ ...ui.defaultSettings.relayProfiles[0], id: "profile", name: "Local", authContents: "prior" }],
    activeRelayId: "profile",
  });
  const latest: BackendSettings = ui.normalizeSettings({
    ...previous,
    revision: "after",
    relayProfiles: [{ ...previous.relayProfiles[0], authContents: "rotated" }],
  });
  const notices: unknown[][] = [];
  const calls: { name: string; args: any }[] = [];
  const state = { form: previous, saved: previous, appPath: "typed", respond: (_name: string, _args: any): any => ({ status: "ok", settings: latest }) };
  const deps = {
    settings: { status: "ok", settings: previous },
    settingsRef: { current: { settings: previous } },
    settingsForm: previous,
    route: "settings",
    run: (work: () => Promise<unknown>) => work(),
    call: async (name: string, args: unknown) => {
      calls.push({ name, args });
      return state.respond(name, args);
    },
    setSettings: (result: { settings: BackendSettings }) => { state.saved = result.settings; },
    setSettingsForm: (change: any) => { state.form = typeof change === "function" ? change(state.form) : change; },
    setLaunchForm: (change: any) => { state.appPath = change({ appPath: state.appPath }).appPath; },
    showNotice: (...args: unknown[]) => notices.push(args),
    showResultNotice: (...args: unknown[]) => notices.push(args),
    refreshOverview: async () => {},
  };
  return { ui, deps, state, previous, latest, notices, calls };
}

test("导入预览不改自动保存表单，取消、版本冲突和确认分别保留正确的内容", async () => {
  for (const result of ["cancel", "conflict", "ok"]) {
    const { ui, deps, state, previous, latest, calls } = settingsFixture();
    const imported = { ...latest, relayProfiles: [{ ...latest.relayProfiles[0], name: "Imported" }] };
    state.respond = name => {
      if (name === "preview_import_settings") return { status: "ok", settings: imported, revision: "preview" };
      if (result === "conflict") return { status: "failed", message: "settings_revision_conflict" };
      return { status: "ok", settings: imported };
    };
    const save = ui.mount(ui.useSettingsActions, deps)().importSettings();
    await tick();
    assert.deepEqual(calls.map(call => call.name), ["preview_import_settings"]);
    assert.equal(state.form, previous);
    const dialog = ui.mount(ui.mount(ui.AppDialogHost)())();
    assert.match(text(dialog), /覆盖连接凭据/);
    action(dialog, result === "cancel" ? "取消" : "确认导入").onClick();
    await save;
    if (result === "cancel") {
      assert.equal(calls.length, 1);
    } else {
      assert.deepEqual(calls.map(call => call.name), ["preview_import_settings", "save_imported_settings"]);
      assert.equal(calls[1].args.expectedRevision, "preview");
    }
    assert.equal(state.form.relayProfiles[0].name, result === "ok" ? "Imported" : "Local");
    assert.equal(state.saved.relayProfiles[0].name, state.form.relayProfiles[0].name);
  }
});

test("普通、自动、局部保存与跳过更新均保留在途编辑和服务端轮换的登录", async () => {
  for (const operation of ["manual", "auto", "value", "skip"]) {
    const { ui, deps, state, previous, latest } = settingsFixture();
    const actions = ui.mount(ui.useSettingsActions, deps)();
    state.respond = () => ({ status: "ok", settings: { ...latest, updateSkippedVersion: "9.0" } });
    const saved = operation === "manual" ? actions.saveSettings()
      : operation === "auto" ? actions.autoSaveSettings(previous)
        : operation === "value" ? actions.saveSettingsValue(previous)
          : ui.mount(ui.useUpdates, deps)().skipUpdateVersion("9.0");
    state.form = { ...previous, codexAppSkipCloudSession: true };
    await saved;
    assert.equal(state.form.codexAppSkipCloudSession, true, operation);
    assert.equal(state.form.relayProfiles[0].authContents, "rotated", operation);
    assert.equal(state.form.revision, "after", operation);
    assert.equal(state.form.updateSkippedVersion, "9.0", operation);
  }
});

for (const formUpdated of [true, false]) {
  test(`后台登录在保存期间轮换，表单${formUpdated ? "已" : "尚未"}收到中间版本时只保留真正的编辑`, async () => {
    for (const operation of ["manual", "auto", "value", "skip"]) {
      const { ui, deps, state, previous, latest } = settingsFixture();
      const actions = ui.mount(ui.useSettingsActions, deps)();
      let release!: () => void;
      const incoming = new Promise<void>(resolve => { release = resolve; });
      state.respond = async () => {
        await incoming;
        return { status: "ok", settings: latest };
      };
      const saved = operation === "manual" ? actions.saveSettings()
        : operation === "auto" ? actions.autoSaveSettings(previous)
          : operation === "value" ? actions.saveSettingsValue(previous)
            : ui.mount(ui.useUpdates, deps)().skipUpdateVersion("9.0");
      const intermediate = {
        ...previous, revision: "intermediate",
        relayProfiles: [{ ...previous.relayProfiles[0], authContents: "previous-rotation" }],
      };
      deps.settingsRef.current = { settings: intermediate };
      state.form = { ...(formUpdated ? intermediate : previous), codexAppSkipCloudSession: true };
      release();
      await saved;
      assert.equal(state.form.relayProfiles[0].authContents, "rotated", operation);
      assert.equal(state.form.codexAppSkipCloudSession, true, operation);
      assert.equal(state.form.revision, "after", operation);
    }
  });
}

test("直连模式和 MCP 保存保留请求期间的新编辑并采用已落盘的登录", async () => {
  for (const operation of ["relay", "pure", "apply", "import"]) {
    const { ui, deps, state, previous, latest } = settingsFixture();
    state.respond = name => {
      if (name === "import_mcp_servers_json") return { status: "ok", settings: previous };
      if (name === "apply_context_entry") return { status: "ok", saved: { settings: latest } };
      return { status: "ok", settings: latest, configured: true };
    };
    const actions = ui.mount(ui.useSettingsActions, deps)();
    const shared = { ...deps, ...actions, settingsRequestSeqRef: { current: 0 }, refreshRelayFiles: async () => {} };
    const modes = ui.mount(ui.useRelayActions, shared)();
    const context = ui.mount(ui.useContextEntries, shared)();
    const saving = operation === "relay" ? modes.applyRelayInjection(true)
      : operation === "pure" ? modes.applyPureApiInjection(true)
        : operation === "apply" ? context.applyContextEntry(previous, "mcp", "fixture", null)
          : context.importMcpServersJson(previous, "{}");
    state.form = { ...previous, codexAppSkipCloudSession: true };
    await saving;
    assert.equal(state.form.codexAppSkipCloudSession, true, operation);
    assert.equal(state.form.relayProfiles[0].authContents, "rotated", operation);
    assert.equal(state.form.revision, "after", operation);
  }
});

test("自动接管提交防抖中的设置，历史会话修复完成时重读最新设置", async () => {
  const { ui, deps, state, previous, latest, calls } = settingsFixture();
  let submitted: BackendSettings | undefined;
  const draft = { ...previous, codexAppSkipCloudSession: true };
  const takeover = ui.mount(ui.useAutoTakeover, {
    ...deps, settingsForm: draft,
    saveSettingsValue: async (value: BackendSettings) => { submitted = value; return value; },
  })();
  await takeover.setAutoTakeover(true);
  assert.equal(submitted?.codexAppAutoTakeover, true);
  assert.equal(submitted?.codexAppSkipCloudSession, true);

  let refreshes = 0;
  state.respond = (name) => {
    if (name === "sync_providers_now") {
      state.form = { ...latest, providerSyncEnabled: false };
      return { status: "ok", syncStatus: "synced", targetProvider: "target" };
    }
    if (name === "preview_session_index_cleanup") return { status: "ok", candidates: [] };
    return { status: "ok", targets: [] };
  };
  const sync = ui.mount(ui.useSessionSync, {
    ...deps, settingsForm: { ...previous, providerSyncEnabled: true },
    syncExternalSettings: async () => {
      refreshes++;
      state.form = { ...state.form, providerSyncLastSelectedProvider: "target" };
    },
  })();
  await sync.syncProvidersNow();
  assert.equal(refreshes, 1);
  assert.equal(state.form.providerSyncEnabled, false);
  assert.equal(state.form.providerSyncLastSelectedProvider, "target");
  assert.ok(!calls.some(call => call.name === "save_settings"));
});

test("路径保存失败或后端清空输入时保留输入框，主动清空时才回填空值", async () => {
  const { ui, deps, state, latest, notices, calls } = settingsFixture();
  const actions = ui.mount(ui.useSettingsActions, deps)();
  for (const status of ["failed", "ok"]) {
    state.respond = () => ({ status, settings: { ...latest, codexAppPath: "" } });
    assert.equal(await actions.saveCodexAppPath("/fixture/missing"), null);
    assert.equal(calls.at(-1)?.args.validateAppPath, true);
    assert.equal(state.appPath, "typed");
    assert.equal(notices.at(-1)?.[2], "failed");
  }
  assert.ok(await actions.saveCodexAppPath(""));
  assert.equal(state.appPath, "");
});

async function relayEditorFixture(failedCommand?: string) {
  const effects: (() => unknown)[] = [];
  const ui = gatewayUI(async command => command === failedCommand
    ? { status: "failed", message: "读取配置失败" }
    : { status: "ok" }, { useEffect: effect => { effects.push(effect); } });
  const profile = {
    ...ui.createRelayProfile(ui.defaultSettings), id: "edited", name: "Provider", protocol: "responses",
    baseUrl: "https://example.invalid/v1", model: "model", modelList: "model", apiKey: "fixture-a",
    upstreamBaseUrl: "https://example.invalid/v1", authContents: JSON.stringify({ OPENAI_API_KEY: "fixture-a" }),
    configContents: 'model = "model"\nmodel_provider = "custom"\n[model_providers.custom]\nbase_url = "https://example.invalid/v1"\n',
    relayMode: "pureApi", activeApiKeyId: "a",
    apiKeys: [{ id: "a", name: "A", apiKey: "fixture-a" }, { id: "b", name: "B", apiKey: "fixture-b" }],
  };
  const saved: BackendSettings[] = [];
  const messages: string[] = [];
  const props = {
    profile, relayFiles: null,
    form: ui.normalizeSettings({ ...ui.defaultSettings, relayProfiles: [...ui.defaultSettings.relayProfiles, profile] }),
    onBack() {},
    onFormChange: async (value: BackendSettings) => { saved.push(value); return value; },
    actions: {
      switchRelayProfile: (value: BackendSettings) => saved.push(value),
      showMessage: (_title: string, message: string) => messages.push(message),
    },
  };
  const render = ui.mount(ui.RelayProfileDetail, props);
  const editor = () => find(render(), p => p.onProfileChange).props;
  const updateExternalProfile = (next: typeof profile) => {
    props.profile = next;
    props.form = { ...props.form, revision: "new", relayProfiles: [...ui.defaultSettings.relayProfiles, next] };
  };
  const refresh = async () => {
    effects.length = 0;
    render();
    effects.splice(0).forEach(run => run());
    await tick();
  };
  await refresh();
  return { render, editor, refresh, profile, updateExternalProfile, saved, messages };
}

test("供应商编辑期间在别处删掉非活动 Key，改名保存和切换均不会恢复旧 Key", async () => {
  const { editor, profile, updateExternalProfile, render, saved, messages } = await relayEditorFixture();
  const current = editor();
  assert.equal(current.profile.apiKeys.length, 2);
  current.onProfileChange({ ...current.profile, name: "Renamed" });
  updateExternalProfile({ ...profile, apiKeys: profile.apiKeys.slice(0, 1) });
  action(render(), "设为当前").onClick();
  action(render(), "保存供应商").onClick();
  await tick();
  assert.deepEqual(messages, []);
  assert.equal(saved.length, 2);
  for (const value of saved) {
    const updated = value.relayProfiles.find(item => item.id === "edited");
    assert.equal(updated?.name, "Renamed");
    assert.deepEqual(updated?.apiKeys?.map(key => key.id), ["a"]);
    assert.equal(value.revision, "new");
  }
});

test("供应商详情未编辑时跟随外部配置，同字段冲突时保留草稿并阻止保存和切换", async () => {
  const { editor, refresh, profile, updateExternalProfile, render, saved, messages } = await relayEditorFixture();
  const updated = { ...profile, apiKeys: profile.apiKeys.slice(0, 1) };
  updateExternalProfile(updated);
  await refresh();
  const current = editor();
  assert.equal(current.profile.apiKeys.length, 1);
  current.onProfileChange({ ...current.profile, name: "Draft" });
  updateExternalProfile({ ...updated, name: "Changed elsewhere" });
  await refresh();
  action(render(), "保存供应商").onClick();
  action(render(), "设为当前").onClick();
  await tick();
  assert.equal(editor().profile.name, "Draft");
  assert.equal(saved.length, 0);
  assert.equal(messages.length, 2);
  assert.ok(messages.every(message => message.includes("供应商配置已变更")));
});

test("代理或前缀读取失败时，供应商编辑器提示保存失败并保留输入", async () => {
  for (const command of ["load_relay_proxy", "load_relay_feature"]) {
    const { editor, render, saved, messages } = await relayEditorFixture(command);
    const current = editor();
    current.onProfileChange({ ...current.profile, name: "Draft" });
    action(render(), "保存供应商").onClick();
    await tick();
    assert.deepEqual(messages, ["读取配置失败"]);
    assert.equal(saved.length, 0);
    assert.equal(editor().profile.name, "Draft");
  }
});
