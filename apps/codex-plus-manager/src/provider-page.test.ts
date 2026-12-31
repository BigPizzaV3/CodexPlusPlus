import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { PROTOCOL_PROXY_BASE_URL } from "./model-routes.ts";

// Codex 页面「供应商」页：42 分片（与管理器共用的编辑函数打包）+ 43 分片（页面）。
const root = new URL("../../../", import.meta.url);
const fragments = new URL("assets/inject/renderer-inject/", root);
const editingSource = await readFile(new URL("42-provider-editing.generated.js", fragments), "utf8");
const pageSource = await readFile(new URL("43-provider-page.js", fragments), "utf8");
const gatewaySource = await readFile(new URL("44-provider-gateway.js", fragments), "utf8");
const renderer = await readFile(new URL("assets/inject/renderer-inject.js", root), "utf8");

function loadEditing(): any {
  return new Function(`${editingSource}\nreturn codexPlusProviderEditing;`)();
}

function pureProfile(id: string, baseUrl: string, key: string) {
  return {
    id, name: id.toUpperCase(), relayMode: "pureApi", protocol: "responses", sessionProvider: "custom",
    officialMixApiKey: false, noAuth: false, modelRoutes: [], customHeaders: [], apiKeys: [{ id: "k", name: "K", apiKey: "", stored: true, preview: "sk-…abcd" }],
    activeApiKeyId: "k", modelList: "", modelWindows: "", useCommonConfig: true,
    configContents: `model_provider = "custom"\n\n[model_providers.custom]\nname = "custom"\nwire_api = "responses"\nrequires_openai_auth = true\nbase_url = "${baseUrl}"\nexperimental_bearer_token = "${key}"\n`,
    authContents: `{"OPENAI_API_KEY":"${key}"}`,
  };
}

describe("供应商编辑函数打包（42 分片）", () => {
  it("与 relay-profile-editing.ts 保持一致", () => {
    // 用 fileURLToPath 而不是 .pathname：Windows 上 pathname 是 /D:/…，node 找不到脚本。
    execFileSync(process.execPath, [fileURLToPath(new URL("scripts/assemble-provider-editing.mjs", root)), "--check"], { stdio: "pipe" });
  });

  it("不挂全局、不访问浏览器存储", () => {
    assert.match(editingSource, /^var codexPlusProviderEditing = \(\(\) => \{/m);
    assert.doesNotMatch(editingSource, /localStorage|document\.|\bwindow\.(?:document|location|addEventListener|__)/);
    // 行首的 `})();` 会被误认成主 IIFE 收尾。
    assert.doesNotMatch(editingSource, /\n\}\)\(\);\n/);
  });

  it("字段改动按管理器的规则同步进 config.toml", () => {
    const api = loadEditing();
    // 与管理器读取时一样先 normalizeRelayProfile（补齐服务端不序列化的派生字段）。
    const draft = api.normalizeRelayProfile(pureProfile("a", "https://a.example/v1", "sk-live-aaaa1111"));
    assert.equal(draft.baseUrl, "https://a.example/v1");
    // 命名 Key 是打码的：派生出的 apiKey 为空，但改地址不能动文件里现有的 bearer（服务端保存时再按真值重写）。
    assert.equal(draft.apiKey, "");
    const next = api.applyRelayProfilePatchToFiles(draft, { baseUrl: "https://a2.example/v1" });
    assert.match(next.configContents, /base_url = "https:\/\/a2\.example\/v1"/);
    assert.match(next.configContents, /experimental_bearer_token = "sk-live-aaaa1111"/);
    assert.deepEqual(api.parseModelSuffix("deepseek-v4-pro[1M]"), { slug: "deepseek-v4-pro", window: 1000000 });
  });

  it("删除守卫与中文文案（i18n 换成原文直出）", () => {
    const api = loadEditing();
    const settings = { activeRelayId: "a", relayProfiles: [pureProfile("a", "https://a", "sk-1"), pureProfile("b", "https://b", "sk-2")].map((profile) => api.normalizeRelayProfile(profile)), aggregateRelayProfiles: [], activeAggregateRelayId: "" };
    assert.match(String(api.relayProfileDeleteIssue(settings, "a")), /当前|使用/);
    assert.equal(api.relayProfileDeleteIssue(settings, "b"), null);
    assert.deepEqual(api.removeRelayProfile(settings, "b").relayProfiles.map((profile: any) => profile.id), ["a"]);
  });

  it("网关接管期间保存直连档案，切回混合模式恢复原来的配置（#3190）", () => {
    const api = loadEditing();
    const gateway = api.normalizeRelayProfile(pureProfile("codex-plus-gateway", "https://gateway.test", "fixture"));
    const mixed = api.normalizeRelayProfile({ ...pureProfile("direct", "https://original.test", "fixture"),
      relayMode: "official", officialMixApiKey: true, authContents: "", modelRoutes: [] });
    const settings = { activeRelayId: gateway.id, relayProfiles: [gateway], aggregateRelayProfiles: [], activeAggregateRelayId: "" };
    const official = api.applyRelayProfilePatchToFiles(mixed, { officialMixApiKey: false });
    assert.equal(official.configContents, "");
    const saved = api.addRelayProfile(settings, official);
    assert.equal(saved.activeRelayId, gateway.id);
    const loaded = saved.relayProfiles.find((profile: any) => profile.id === mixed.id);
    const restored = api.applyRelayProfilePatchToFiles({ ...loaded, upstreamBaseUrl: "", baseUrl: "", apiKey: "" }, { officialMixApiKey: true });
    assert.equal(restored.configContents, mixed.configContents);
    assert.equal(restored.upstreamBaseUrl, "https://original.test");
    assert.equal(restored.inactiveMixedApi, undefined);
  });
});

/**
 * 桩 DOM 元素：带一组 data-* 属性，closest 只认属性选择器（"[data-x]" / "[data-x=\"v\"]"）和 "button"，
 * 足够驱动页面的点击 / 输入分发。
 */
class FakeElement {
  dataset: Record<string, string> = {};
  disabled = false;
  attrs: Record<string, string>;
  value: string;
  constructor(attrs: Record<string, string> = {}, value = "") {
    this.attrs = attrs;
    this.value = value;
    for (const [name, attrValue] of Object.entries(attrs)) {
      if (!name.startsWith("data-")) continue;
      this.dataset[name.slice(5).replace(/-([a-z])/g, (_, letter: string) => letter.toUpperCase())] = attrValue;
    }
  }
  closest(selector: string) {
    if (selector === "button") return this;
    for (const match of selector.matchAll(/\[([a-z-]+)(?:="([^"]*)")?\]/g)) {
      if (match[1] in this.attrs && (match[2] === undefined || this.attrs[match[1]] === match[2])) return this;
    }
    return null;
  }
}

function fake(attrs: Record<string, string>, value = "") {
  return new FakeElement(attrs, value);
}

/** 在桩环境里执行 43 分片，拿到内部函数。 */
function loadPage(stubs: { postJson: (path: string, payload: any) => any; ask?: (question: any) => any; window?: Record<string, any> }) {
  const calls: Array<{ path: string; payload: any }> = [];
  const toasts: string[] = [];
  const toastCalls: Array<{ message: string; options: any }> = [];
  const document = { querySelector: () => null, querySelectorAll: () => [], activeElement: null, hidden: false };
  const windowStub = { addEventListener: () => {}, removeEventListener: () => {}, ...(stubs.window ?? {}) };
  const api = new Function(
    "codexPlusProviderEditing", "postJson", "codexPlusAsk", "showToast", "escapeHtml", "document", "window", "codexPlusMenuIcons", "Element", "HTMLElement", "CSS",
    `${pageSource}\n${gatewaySource}\nreturn { state: codexPlusProviderPageState, applyList: codexPlusProviderApplyList, commit: codexPlusProviderCommit,
      use: codexPlusProviderUse, selectKey: codexPlusProviderSelectKey, applyModelLines: codexPlusProviderApplyModelLines,
      modelLines: codexPlusProviderModelLines, duplicate: codexPlusProviderDuplicate, renderPage: renderCodexPlusProviderPage,
      gw: codexPlusGatewayPageState, gwApply: codexPlusGatewayApplyResult, gwSelect: codexPlusGatewaySelect, gwSave: codexPlusGatewaySave,
      gwEditable: codexPlusGatewayEditable, gwConnect: codexPlusGatewayConnect, gwOpenDisconnect: codexPlusGatewayOpenDisconnect,
      gwApplyDisconnect: codexPlusGatewayApplyDisconnect, gwInput: codexPlusGatewayHandleInput, gwStartNew: codexPlusGatewayStartNew,
      modelEditor: codexPlusProviderModelEditor, windowLabel: codexPlusProviderWindowLabel,
      detail: renderCodexPlusProviderDetail, gwDetail: renderCodexPlusGatewayDetail, menuChanged: codexPlusProviderMenuChanged,
      startNew: codexPlusProviderStartNew, save: codexPlusProviderSave, click: codexPlusProviderHandleClick, input: codexPlusProviderHandleInput,
      unifiedList: renderCodexPlusProviderUnifiedList, listView: renderCodexPlusProviderListView, rowAction: codexPlusProviderRowAction, switchDirect: codexPlusProviderSwitchDirect, switchChatgpt: codexPlusProviderSwitchChatgptDirect, gwClick: codexPlusGatewayHandleClick, modeSwitch: renderCodexPlusProviderModeSwitch, modeInfo: renderCodexPlusProviderModeInfo,
      login: renderCodexPlusLoginIdentity, loginLoad: codexPlusLoginIdentityLoad, loginChoose: codexPlusLoginIdentityChoose, loginPoll: codexPlusLoginIdentityPoll, menuChanged: codexPlusProviderMenuChanged, gwSignature: codexPlusGatewaySignature };`,
  )(
    loadEditing(),
    async (path: string, payload: any) => {
      calls.push({ path, payload: JSON.parse(JSON.stringify(payload)) });
      return stubs.postJson(path, payload);
    },
    async (question: any) => stubs.ask?.(question) ?? null,
    (message: string, options?: any) => {
      toasts.push(message);
      toastCalls.push({ message, options });
    },
    (value: unknown) => String(value ?? ""),
    document,
    windowStub,
    // 41 分片的菜单图标，桩里不加载 41。
    { chevron: "<svg data-icon=\"chevron\"></svg>", check: "<svg data-icon=\"check\"></svg>" },
    FakeElement,
    FakeElement,
    { escape: (value: string) => value },
  );
  return { ...api, calls, toasts, toastCalls, document };
}

function listResult(revision = "r1", activeRelayId = "a") {
  return {
    status: "ok", revision, gatewayRelayId: "codex-plus-gateway",
    settings: {
      activeRelayId, relayProfilesEnabled: true, aggregateRelayProfiles: [], activeAggregateRelayId: "",
      relayProfiles: [pureProfile("a", "https://a.example/v1", "sk-a-live-0000"), pureProfile("b", "https://b.example/v1", "sk-b-live-1111")],
    },
    defaults: { relayBaseUrl: "https://default.example/v1", relayProfiles: [] },
  };
}

describe("供应商页（43 分片）", () => {
  it("保存响应重建详情时恢复仍在编辑的字段和选区", async () => {
    const page = loadPage({ postJson: () => listResult("r2") });
    page.applyList(listResult());
    Object.assign(page.state, { view: "detail", detailKind: "profile" });
    const rename = (value: string) => page.input({ target: fake({ "data-codex-provider-field": "name" }, value) });
    rename("first");
    const saving = page.save();
    rename("later");
    const active = {
      value: "later", selectionStart: 1, selectionEnd: 4, selectionDirection: "backward",
      matches: () => true, attributes: [{ name: "data-codex-provider-field", value: "name" }],
    };
    let focused = false;
    let range: unknown[] = [];
    const next = {
      value: "later", focus() { focused = true; }, setSelectionRange(...args: unknown[]) { range = args; },
    };
    const detail = {
      dataset: { view: "detail" }, scrollTop: 10, contains: (node: unknown) => node === active,
      querySelector: (selector: string) => selector === '[data-codex-provider-field="name"]' ? next : null,
    };
    const panel = { querySelector: () => detail };
    page.document.activeElement = active;
    page.document.querySelector = (selector: string) => selector === "[data-codex-provider-panel]" ? panel : null;
    await saving;
    assert.equal(focused, true);
    assert.deepEqual(range, [1, 4, "backward"]);
  });

  for (const conflict of [false, true]) {
    it(`保存期间继续输入，${conflict ? "冲突重读" : "成功回执"}只推进已确认的基线`, async () => {
      const response = listResult("r2");
      response.settings.relayProfiles[0].name = conflict ? "external" : "first";
      response.settings.relayProfiles[0].modelList = "external-model";
      let finish!: (result: unknown) => void;
      const pending = new Promise((resolve) => { finish = resolve; });
      let commits = 0;
      const page = loadPage({
        postJson: (path) => {
          if (path === "/providers/commit" && ++commits === 1) return pending;
          return response;
        },
      });
      page.applyList(listResult());
      page.gw.payload = { pool: [] };
      const rename = (value: string) => page.input({ target: fake({ "data-codex-provider-field": "name" }, value) });
      rename("first");
      const saving = page.save();
      rename("later");
      finish(conflict ? { status: "failed", message: "settings_revision_conflict" } : response);
      await saving;
      assert.equal(page.state.data.revision, "r2");
      assert.equal(page.state.settings.relayProfiles[0].name, conflict ? "external" : "first");
      assert.equal(page.state.draft.name, "later");
      assert.equal(page.state.draft.modelList, "external-model");
      assert.equal(page.state.dirty, true);
      assert.equal(page.state.statusTone, conflict ? "error" : "ok");
      await page.save();
      const retry = page.calls.at(-1).payload;
      assert.equal(retry.revision, "r2");
      assert.equal(retry.relayProfiles[0].name, "later");
      assert.equal(retry.relayProfiles[0].modelList, "external-model");
      assert.equal(page.state.dirty, false);
    });
  }

  it("新建成功后在原条目上继续编辑，重试不会再次新增", async () => {
    const page = loadPage({ postJson: (_path, payload) => {
      const result = listResult("r2");
      result.settings.relayProfiles = payload.relayProfiles;
      result.settings.aggregateRelayProfiles = payload.aggregateRelayProfiles;
      return result;
    } });
    page.applyList(listResult());
    page.startNew("failover");
    const id = page.state.draft.id;
    const saving = page.save();
    page.input({ target: fake({ "data-codex-provider-field": "name" }, "later") });
    await saving;
    assert.equal(page.state.isNew, false, page.state.status);
    assert.equal(page.state.draft.name, "later");
    assert.equal(page.state.dirty, true);
    await page.save();
    const saved = page.calls.at(-1).payload.relayProfiles.filter((item: any) => item.id === id);
    assert.equal(saved.length, 1);
    assert.equal(saved[0].name, "later");
  });

  it("切换遇到 live 冲突时问用户，再带着选择重提", async () => {
    let commits = 0;
    const page = loadPage({
      postJson: (path) => {
        if (path !== "/providers/commit") return listResult();
        commits += 1;
        return commits === 1
          ? { status: "conflict", liveConflict: { profileId: "a", profileName: "A" }, message: "冲突" }
          : { ...listResult("r2", "b"), switched: true, message: "供应商已切换。" };
      },
      ask: () => ({ value: "discardLiveChanges" }),
    });
    page.applyList(listResult());
    await page.use("b");
    const sent = page.calls.filter((call: { path: string; payload: any }) => call.path === "/providers/commit");
    assert.equal(sent.length, 2);
    assert.equal(sent[0].payload.activate, "b");
    assert.equal(sent[0].payload.revision, "r1");
    assert.equal(sent[0].payload.conflictResolution, "stop");
    assert.equal(sent[1].payload.conflictResolution, "discardLiveChanges");
    assert.equal(page.state.settings.activeRelayId, "b");
    assert.match(page.state.status, /新对话立即生效/);
  });

  it("用户取消冲突弹窗时不再提交", async () => {
    const page = loadPage({
      postJson: (path) => (path === "/providers/commit" ? { status: "conflict", liveConflict: { profileId: "a", profileName: "A" } } : listResult()),
      ask: () => null,
    });
    page.applyList(listResult());
    await page.use("b");
    assert.equal(page.calls.filter((call: { path: string; payload: any }) => call.path === "/providers/commit").length, 1);
    assert.equal(page.state.settings.activeRelayId, "a");
    assert.match(page.state.status, /已取消切换/);
  });

  it("选中打码的已存 Key 不改文件，交给服务端按真值重写", () => {
    const page = loadPage({ postJson: () => listResult() });
    const result = listResult();
    result.settings.relayProfiles[0].apiKeys.push({ id: "k2", name: "K2", apiKey: "", stored: true, preview: "sk-…2222" });
    page.applyList(result);
    const before = page.state.draft.configContents;
    page.selectKey("k2");
    assert.equal(page.state.draft.activeApiKeyId, "k2");
    assert.equal(page.state.draft.configContents, before);
    assert.equal(page.state.dirty, true);
  });

  it("模型列表按 [1M] 后缀拆出窗口，回显时拼回去", () => {
    const page = loadPage({ postJson: () => listResult() });
    page.applyList(listResult());
    page.applyModelLines("deepseek-v4-pro[1M]\nqwen3\nqwen3\n");
    assert.equal(page.state.draft.modelList, "deepseek-v4-pro\nqwen3");
    assert.deepEqual(JSON.parse(page.state.draft.modelWindows), { "deepseek-v4-pro": "1000000" });
    assert.equal(page.modelLines(page.state.draft), "deepseek-v4-pro[1000000]\nqwen3");
  });

  function listWithImageRules(modelList: string, rules: Record<string, unknown>) {
    const result = listResult();
    const profile = result.settings.relayProfiles[0];
    const upstreamBaseUrl = "https://a.example/v1";
    Object.assign(profile, {
      modelList, modelVlm: JSON.stringify(rules), upstreamBaseUrl,
      configContents: profile.configContents.replace(upstreamBaseUrl, PROTOCOL_PROXY_BASE_URL),
    });
    return result;
  }

  it("改名保留列表外图片规则，保存时仅移除最终删掉的模型规则", async () => {
    const rules = { fixture: "strip", "Vision[1M]": "vlm", "legacy[0]": "strip", future: 123 };
    for (const remove of [false, true]) {
      const page = loadPage({ postJson: () => listResult("r2") });
      page.applyList(listWithImageRules("other\nVision[256K]", rules));
      page.input({ target: fake({ "data-codex-provider-field": "name" }, "renamed") });
      if (remove) page.applyModelLines("other");
      await page.save();
      const sent = page.calls.find((call: { path: string }) => call.path === "/providers/commit");
      assert.ok(sent, page.state.status);
      const saved = sent.payload.relayProfiles[0];
      assert.equal(saved.name, "renamed");
      assert.deepEqual(JSON.parse(saved.modelVlm), remove ? { fixture: "strip", "legacy[0]": "strip", future: 123 } : rules);
      assert.equal(loadEditing().codexBaseUrlFromConfig(saved.configContents), PROTOCOL_PROXY_BASE_URL);
    }
  });

  it("编辑期间临时清空模型名不丢规则，切换时移除最后一条图片规则才恢复上游地址", async () => {
    const rules = { "fixture[256K]": "strip", future: 123 };
    for (const remove of [false, true]) {
      const page = loadPage({ postJson: () => listResult("r2") });
      page.applyList(listWithImageRules("Fixture[1M]\nother", rules));
      page.applyModelLines("other");
      if (!remove) page.applyModelLines("other\nFIXTURE[200K]");
      await page.use("a");
      const sent = page.calls.find((call: { path: string }) => call.path === "/providers/commit");
      assert.ok(sent, page.state.status);
      const saved = sent.payload.relayProfiles[0];
      assert.deepEqual(JSON.parse(saved.modelVlm), remove ? { future: 123 } : rules);
      assert.equal(saved.upstreamBaseUrl, "https://a.example/v1");
      assert.equal(loadEditing().codexBaseUrlFromConfig(saved.configContents), remove ? saved.upstreamBaseUrl : PROTOCOL_PROXY_BASE_URL);
    }
  });

  it("模型行编辑器：一行一个，星标跟默认模型，窗口回显成下拉", () => {
    const page = loadPage({ postJson: () => listResult() });
    page.applyList(listResult());
    page.applyModelLines("deepseek-v4-pro[1M]\nqwen3[272000]\nplain");
    const html = page.modelEditor({ ...page.state.draft, model: "qwen3" });
    assert.equal((html.match(/data-codex-provider-model-row/g) || []).length, 3);
    assert.match(html, /data-active="true" data-codex-provider-model-default="qwen3"/);
    assert.match(html, /data-active="false" data-codex-provider-model-default="plain"/);
    // 非预设窗口（272000）也要作为选项保留，否则回显会丢。
    assert.match(html, /data-codex-provider-menu-toggle="model-window" data-value="272000"[^>]*><span class="codex-plus-provider-menu-label">272K<\/span>/);
    assert.match(html, /data-codex-provider-menu-toggle="model-window" data-value="1000000"[^>]*><span class="codex-plus-provider-menu-label">1M<\/span>/);
    assert.match(html, /\["272000","272K"\]/, "非预设窗口也在菜单选项里");
    assert.equal(page.windowLabel("1000000"), "1M");
  });

  it("下拉都用 Codex 原生样式的菜单，不用原生 select；选中后写回草稿", () => {
    const page = loadPage({ postJson: () => listResult() });
    page.applyList(listResult());
    const direct = page.detail();
    assert.doesNotMatch(direct, /<select|<option/);
    assert.match(direct, /class="codex-plus-menu-trigger" data-codex-provider-menu-toggle="mode" data-value="pureApi"/);
    assert.match(direct, /data-codex-provider-menu-toggle="protocol" data-value="responses"/);
    // 有下拉的行是 div 不是 label：label 会把整行的点击转给按钮，点空白处也会弹菜单。
    assert.doesNotMatch(direct, /<label class="codex-plus-provider-line"[^>]*>(?:(?!<\/label>)[\s\S])*data-codex-provider-menu-toggle/);
    page.menuChanged("protocol", "chatCompletions");
    assert.equal(page.state.draft.protocol, "chatCompletions");
    const protocolOptions = JSON.parse(direct.match(/data-codex-provider-menu-toggle="protocol"[^>]*data-options="(.*?)" data-menu-label/)?.[1] || "null");
    assert.deepEqual(protocolOptions.map((option: string[]) => option[0]), ["responses", "chatCompletions", "anthropicMessages", "gemini"]);
    page.state.draft.protocol = "gemini";
    assert.match(page.detail(), /data-codex-provider-menu-toggle="protocol" data-value="gemini"/);
    page.menuChanged("mode", "mixedApi");
    assert.equal(page.state.draft.officialMixApiKey, true);
    assert.equal(page.state.dirty, true);
    page.gwApply(gatewayResult());
    page.gwSelect("gw-a");
    const gateway = page.gwDetail();
    assert.doesNotMatch(gateway, /<select|<option/);
    assert.match(gateway, /data-codex-provider-menu-toggle="gw-test-model" data-value=""[^>]*data-codex-gateway-test-model="true"/);
    page.menuChanged("gw-protocol", "anthropicMessages");
    assert.equal(page.gw.draft.protocol, "anthropicMessages");
    assert.equal(page.gw.dirty, true);
    page.gw.draft.protocol = "gemini";
    assert.match(page.gwDetail(), /data-codex-provider-menu-toggle="gw-protocol" data-value="gemini"/);
  });

  it("复制供应商时让服务端按来源还原 Key", async () => {
    const page = loadPage({ postJson: (path) => (path === "/providers/commit" ? listResult("r2") : listResult()) });
    page.applyList(listResult());
    await page.duplicate("b");
    const sent = page.calls.find((call: { path: string; payload: any }) => call.path === "/providers/commit")!;
    const copy = sent.payload.relayProfiles.find((profile: any) => !["a", "b"].includes(profile.id));
    assert.ok(copy, "应提交复制出的新供应商");
    assert.equal(sent.payload.keySources[copy.id], "b");
  });

  it("没改过的供应商原样回传服务端版本，改过的才提交归一化结果", async () => {
    const page = loadPage({ postJson: (path) => (path === "/providers/commit" ? listResult("r2") : listResult()) });
    const raw = listResult();
    page.applyList(raw);
    await page.duplicate("b");
    const sent = page.calls.find((call: { path: string; payload: any }) => call.path === "/providers/commit")!;
    // a、b 都没改：必须与服务端下发的原始 JSON 完全一致，服务端才不会误判当前供应商变了。
    assert.deepEqual(sent.payload.relayProfiles.find((profile: any) => profile.id === "a"), raw.settings.relayProfiles[0]);
    assert.deepEqual(sent.payload.relayProfiles.find((profile: any) => profile.id === "b"), raw.settings.relayProfiles[1]);
  });

  it("新入口登记进所有写死内置 id 的地方", () => {
    assert.match(renderer, /codexPlusRailProviderId = "codex-plus-rail-provider"/);
    // 图标栏只留 Codex++：供应商收进它左栏的「页面」一节，旧入口摘掉。
    assert.match(renderer, /\{ entry: "provider", label: "供应商", icon: icons\.provider, open: \(\) => openCodexPlusProviderPage\(\) \}/);
    assert.match(renderer, /\[codexPlusRailNavId, \["home", \.\.\.codexPlusFoldedPages\(\)\.map\(\(page\) => page\.entry\)\]\],/, "打开时亮 Codex++ 入口");
    assert.match(pageSource, /mountCodexPlusPage\(overlay, "provider"\);\n(?:\s*\/\/[^\n]*\n)*\s*installCodexPlusEmbeddedNav\(overlay(?:, codexPlus\w+SectionNav)?\);/, "在 Codex++ 页面里面打开：最左边保留 Codex++ 分组栏");
    assert.match(renderer, /if \(tab === codexPlusProviderTab\) return "provider";/);
    assert.match(renderer, /\[codexPlusRailNavId, codexPlusRailProviderId, codexPlusRailRemoteId, codexPlusRailWeixinId, codexPlusRailTasksId, codexPlusRailExtensionsId, codexPlusRailSponsorId, codexPlusRailPluginMarketId\]\.forEach/);
    // 旧外壳的一处共享图标栏监听排除内置入口。
    assert.equal(renderer.split("#${codexPlusRailNavId}, #${codexPlusRailProviderId}, #${codexPlusRailExtensionsId}, #${codexPlusRailSponsorId}").length - 1, 1);
    assert.match(renderer, /for \(const \{ id \} of codexPlusNavEntrySpecs\(\)\) \{[\s\S]{0,250}cursor = node;[\s\S]{0,80}entries\.forEach/, "两种侧栏都将第三方入口排在内置入口之后");
    assert.match(renderer, /#\$\{codexPlusRailProviderId\} > button/);
    assert.match(pageSource, /data-codex-plus-active-tab="\$\{codexPlusProviderTab\}"/);
    assert.match(pageSource, /window\.__codexPlusExtensionPageCleanup = \(\) => \{/);
  });

  function aggregateListResult(revision = "r1") {
    const base = listResult(revision);
    base.settings.relayProfiles.push({ id: "agg", name: "AGG", relayMode: "aggregate", protocol: "responses", sessionProvider: "custom",
      apiKeys: [], modelRoutes: [], customHeaders: [], configContents: "", authContents: "" } as any);
    (base.settings as any).aggregateRelayProfiles = [{ id: "agg", name: "AGG", sessionProvider: "custom", modelAggregationEnabled: false,
      strategy: "failover", members: [{ relayId: "a", weight: 1 }], routes: [], defaultRelayId: "" }];
    return base;
  }

  it("聚合供应商在本页编辑：成员、权重、策略、路由一起提交到 aggregateRelayProfiles", async () => {
    const page = loadPage({ postJson: (path) => (path === "/providers/commit" ? aggregateListResult("r2") : aggregateListResult()) });
    page.applyList(aggregateListResult());
    page.state.selectedId = "agg";
    page.applyList(aggregateListResult());
    const html = page.detail();
    assert.doesNotMatch(html, /管理器里编辑|<select|type="checkbox"/);
    assert.match(html, /data-codex-provider-agg-member="b"/);
    assert.match(html, /data-codex-provider-action="save"/);
    assert.doesNotMatch(html, /data-codex-provider-action="test"/, "聚合没有单独的连接测试");

    await page.click({ target: fake({ "data-codex-provider-agg-member": "b" }) });
    page.input({ target: fake({ "data-codex-provider-agg-weight": "b" }, "3") });
    page.menuChanged("agg-strategy", "weightedRoundRobin");
    await page.click({ target: fake({ "data-codex-provider-action": "agg-route-add" }) });
    page.input({ target: fake({ "data-codex-provider-agg-route-pattern": "0" }, "deepseek-*") });
    page.input({ target: fake({ "data-codex-provider-agg-route-priority": "0" }, "5") });
    page.menuChanged("agg-route-target", "b", fake({ "data-agg-route-index": "0" }));
    assert.equal(page.state.dirty, true);

    await page.save();
    const sent = page.calls.find((call: { path: string; payload: any }) => call.path === "/providers/commit")!;
    assert.ok(sent, page.state.status);
    const aggregate = sent.payload.aggregateRelayProfiles.find((item: any) => item.id === "agg");
    assert.equal(aggregate.strategy, "weightedRoundRobin");
    assert.deepEqual(aggregate.members, [{ relayId: "a", weight: 1 }, { relayId: "b", weight: 3 }]);
    assert.deepEqual(aggregate.routes, [{ pattern: "deepseek-*", relayId: "b", priority: 5 }]);
    assert.equal(sent.payload.activate, undefined, "只保存，不切换");
  });

  it("新建模型聚合：没有默认成员时不提交，设好默认成员后带着新聚合提交", async () => {
    const page = loadPage({ postJson: (path) => (path === "/providers/commit" ? aggregateListResult("r2") : aggregateListResult()) });
    page.applyList(aggregateListResult());
    page.startNew("model");
    const id = page.state.draft.id;
    assert.equal(page.state.isNew, true);
    assert.equal(page.state.draft.aggregate.modelAggregationEnabled, true);
    assert.match(page.detail(), /data-codex-provider-agg-mode="model"/);

    // 去掉唯一的成员：默认成员跟着清空，保存被校验拦下。
    await page.click({ target: fake({ "data-codex-provider-agg-member": "a" }) });
    await page.save();
    assert.equal(page.calls.filter((call: { path: string }) => call.path === "/providers/commit").length, 0);
    assert.match(page.state.status, /至少需要|默认供应商/);

    await page.click({ target: fake({ "data-codex-provider-agg-member": "a" }) });
    await page.click({ target: fake({ "data-codex-provider-agg-member": "b" }) });
    await page.click({ target: fake({ "data-codex-provider-agg-default": "b" }) });
    await page.save();
    const sent = page.calls.find((call: { path: string; payload: any }) => call.path === "/providers/commit")!;
    assert.ok(sent, page.state.status);
    assert.ok(sent.payload.relayProfiles.some((profile: any) => profile.id === id));
    const aggregate = sent.payload.aggregateRelayProfiles.find((item: any) => item.id === id);
    assert.equal(aggregate.modelAggregationEnabled, true);
    assert.equal(aggregate.defaultRelayId, "b");
    assert.deepEqual(aggregate.members.map((member: any) => member.relayId), ["a", "b"]);
    // 判定成员时给打码 Key 填的占位值不能跟着提交。
    assert.doesNotMatch(JSON.stringify(sent.payload), /"apiKey":"stored"/);
  });

});

function poolEntry(id: string, extra: Record<string, unknown> = {}) {
  return {
    id, name: id.toUpperCase(), baseUrl: `https://${id}.example/v1`, protocol: "chatCompletions", official: false,
    models: ["m-1", "m-2"], keyCount: 1, enabled: true, source: "custom", keys: [{ id: "default", masked: "sk-…1111" }],
    price: { currency: "USD", input: 1.5, cachedInput: 0.5, output: 6 }, proxy: "", ...extra,
  };
}

function gatewayResult(pool = [poolEntry("gw-a"), poolEntry("acct", { account: "copilot", plan: "Copilot Pro" })], codexEnabled = true) {
  return {
    status: "ok", message: "", port: 57321, helperRunning: true, relayProfilesEnabled: true, pool, groups: [], agents: [],
    health: { keys: [], providers: [] }, codexProviders: [], claudeProviders: [], grokProfiles: [],
    gateway: { providers: [], groups: [], bindings: { codex: { enabled: codexEnabled, model: "gw-a/m-1", extraModels: [], claudeRoles: { opus: "", sonnet: "", haiku: "", subagent: "" }, unknownModel: "", poolExclude: [] } } },
  };
}

describe("供应商页的网关页签（44 分片）", () => {
  it("账号 / 原生登录 / 拓展条目只读，普通 API Key 供应商可编辑", () => {
    const page = loadPage({ postJson: () => listResult() });
    assert.equal(page.gwEditable(poolEntry("x")), true);
    assert.equal(page.gwEditable(poolEntry("x", { account: "copilot" })), false);
    assert.equal(page.gwEditable(poolEntry("x", { account: "chatgpt" })), false);
    assert.equal(page.gwEditable(poolEntry("x", { official: true })), false);
    assert.equal(page.gwEditable(poolEntry("x", { source: "native:external" })), false);
    assert.equal(page.gwEditable(poolEntry("x", { source: "extension:demo" })), false);
  });

  it("从页面点击临时停用与重新启用会更新 Key 状态并保留未保存的草稿", async () => {
    const result = gatewayResult([poolEntry("gw-a")]);
    const disabled = { relayId: "gw-a", keyId: "primary", state: "disabled", manuallyDisabled: true };
    const page = loadPage({ postJson: (_path, payload) => ({
      ...result,
      health: { providers: [], keys: payload.args.disabled ? [disabled] : [] },
    }) });
    page.gwApply(result);
    page.gwSelect("gw-a");
    page.gwInput({ target: { dataset: { codexGatewayField: "name" }, value: "未保存" } });
    for (const next of [true, false]) {
      await page.click({ target: fake({ "data-codex-gateway-key-temp-toggle": "default", "data-temp-disabled": String(!next) }) });
      assert.deepEqual(page.calls.at(-1)?.payload, {
        command: "set_gateway_key_temporarily_disabled",
        args: { relayId: "gw-a", keyId: "default", disabled: next },
      });
      assert.match(page.gwDetail(), next ? />重新启用<\/button>/ : />临时停用<\/button>/);
      assert.equal(page.gw.dirty, true);
      assert.equal(page.gw.draft.name, "未保存");
    }
    assert.equal(page.calls.length, 2);
  });

  it("编辑保存原样带回价格与代理，Key 留空表示不改", async () => {
    const page = loadPage({ postJson: (path, payload) => (payload?.command === "update_gateway_provider" ? gatewayResult() : listResult()) });
    page.gwApply(gatewayResult());
    page.gwSelect("gw-a");
    page.gwInput({ target: { dataset: { codexGatewayField: "name" }, value: "改名" } });
    await page.gwSave();
    const sent = page.calls.find((call: { path: string; payload: any }) => call.payload?.command === "update_gateway_provider")!;
    assert.equal(sent.path, "/providers/gateway");
    assert.equal(sent.payload.args.id, "gw-a");
    assert.equal(sent.payload.args.input.name, "改名");
    assert.deepEqual(sent.payload.args.input.price, { currency: "USD", input: 1.5, cachedInput: 0.5, output: 6 });
    assert.deepEqual(sent.payload.args.input.keys, []);
    assert.equal(page.gw.dirty, false);
    assert.match(page.gw.status, /下一条请求/);
  });

  it("共享供应商启停的回执只更新池子，保留操作前和等待期间的编辑", async () => {
    const result = gatewayResult([poolEntry("gw-a", { enabled: false, models: ["confirmed"] })]);
    const page = loadPage({ postJson: () => result });
    page.gwApply(gatewayResult());
    page.gwSelect("gw-a");
    page.gwInput({ target: { dataset: { codexGatewayField: "name" }, value: "未保存" } });
    const toggle = page.gwClick(fake({ "data-codex-gateway-action": "toggle" }));
    page.gwInput({ target: { dataset: { codexGatewayField: "baseUrl" }, value: "https://later.test" } });
    await toggle;
    assert.equal(page.gw.payload.pool[0].enabled, false);
    assert.equal(page.gw.draft.name, "未保存");
    assert.equal(page.gw.draft.baseUrl, "https://later.test");
    assert.equal(page.gw.draft.model, "confirmed");
    assert.equal(page.gw.dirty, true);
  });

  it("创建回执缺少共享池时只重读一次，同名条目不明确时保留后续文字并清除已提交的 Key", async () => {
    const entries = [poolEntry("new-a", { name: "first" }), poolEntry("new-b", { name: "first" })];
    const page = loadPage({ postJson: (_path, payload) =>
      payload.command === "load_gateway" ? gatewayResult(entries) : { status: "ok" } });
    page.gwApply(gatewayResult());
    page.gwStartNew();
    const change = (field: string, value: string) => page.gwInput({ target: { dataset: { codexGatewayField: field }, value } });
    change("name", "first");
    change("baseUrl", "https://example.test/v1");
    change("keys", "fixture");
    change("model", "initial");
    const saving = page.gwSave();
    change("name", "later");
    await saving;
    assert.equal(page.gw.selectedId, "");
    assert.equal(page.gw.draft.name, "later");
    assert.equal(page.gw.draft.keys, "");
    assert.equal(page.gw.dirty, true);
    assert.match(page.gw.status, /无法确认新条目/);
    await page.gwSave();
    assert.deepEqual(page.calls.map((call: any) => call.payload.command), ["create_gateway_provider", "load_gateway"]);
  });

  for (const creating of [false, true]) {
    it(`共享供应商${creating ? "新建" : "编辑"}回执保留后续输入，再保存只更新已确认的条目`, async () => {
      const id = creating ? "added" : "gw-a";
      const result = gatewayResult([poolEntry(id, { name: "first", models: ["confirmed"] })]);
      if (creating) result.pool.unshift(poolEntry("other-window"));
      const page = loadPage({ postJson: () => result });
      page.gwApply(gatewayResult());
      const change = (field: string, value: string) => page.gwInput({ target: { dataset: { codexGatewayField: field }, value } });
      if (creating) {
        page.gwStartNew();
        change("baseUrl", "https://example.test/v1");
        change("keys", "fixture");
        change("model", "initial");
      } else page.gwSelect(id);
      change("name", "first");
      const saving = page.gwSave();
      if (creating) assert.match(page.gwDetail(), /data-codex-gateway-field="keys" readonly/);
      change("name", "later");
      await saving;
      assert.equal(page.gw.isNew, false);
      assert.equal(page.gw.selectedId, id);
      assert.equal(page.gw.draft.name, "later");
      assert.equal(page.gw.draft.model, "confirmed");
      assert.equal(page.gw.draft.keys, "");
      assert.equal(page.gw.dirty, true);
      await page.gwSave();
      const { command, args } = page.calls.at(-1).payload;
      assert.equal(command, "update_gateway_provider");
      assert.equal(args.id, id);
      assert.equal(args.input.name, "later");
      assert.deepEqual(args.input.keys, []);
      assert.equal(page.gw.dirty, false);
    });
  }

  it("直连与网关两个页签的详情都用原生设置页的卡片，删除收在底部「危险操作」", () => {
    const page = loadPage({ postJson: () => listResult() });
    page.applyList(listResult("r1", "a"));
    page.state.selectedId = "b";
    page.applyList(listResult("r1", "a"));
    const direct = page.detail();
    assert.doesNotMatch(direct, /codex-plus-provider-section"|codex-plus-provider-field/, "不再用旧的平铺小节");
    assert.match(direct, /codex-plus-provider-card/);
    const directHeader = direct.slice(0, direct.indexOf("</div></div>"));
    assert.doesNotMatch(directHeader, /data-codex-provider-action="delete"/, "删除不放在标题栏");
    assert.match(direct, /危险操作[\s\S]*data-codex-provider-action="delete"/);
    page.gwApply(gatewayResult());
    for (const id of ["gw-a", "acct"]) {
      page.gwSelect(id);
      const html = page.gwDetail();
      assert.doesNotMatch(html, /codex-plus-provider-section"|codex-plus-provider-field/, `${id} 不再用旧的平铺小节`);
      assert.match(html, /codex-plus-provider-card/);
      assert.match(html, /危险操作[\s\S]*data-codex-gateway-action="delete"/);
      assert.match(html, /data-codex-gateway-test-model="true"/, "「测试」读的下拉还在");
    }
  });

  it("新建必须填 Key，提交 create_gateway_provider{source:custom}", async () => {
    const page = loadPage({ postJson: (path, payload) => (payload?.command === "create_gateway_provider" ? gatewayResult([poolEntry("gw-a"), poolEntry("new-one")]) : listResult()) });
    page.gwApply(gatewayResult());
    page.gwStartNew();
    for (const [field, value] of [["name", "新的"], ["baseUrl", "https://new.example/v1"], ["model", "m-x"]]) {
      page.gwInput({ target: { dataset: { codexGatewayField: field }, value } });
    }
    await page.gwSave();
    assert.match(page.gw.status, /API Key/, "没填 Key 不能新建");
    page.gwInput({ target: { dataset: { codexGatewayField: "keys" }, value: "sk-new-key-0001" } });
    await page.gwSave();
    const sent = page.calls.find((call: { path: string; payload: any }) => call.payload?.command === "create_gateway_provider")!;
    assert.equal(sent.payload.args.source, "custom");
    assert.deepEqual(sent.payload.args.input.keys, ["sk-new-key-0001"]);
    assert.equal(page.gw.selectedId, "new-one");
  });

  it("接入网关沿用上次的接入设置并只作用在 Codex 上", async () => {
    const page = loadPage({ postJson: (path, payload) => (payload?.command ? gatewayResult() : listResult()) });
    page.gwApply(gatewayResult(undefined, false));
    await page.gwConnect();
    const sent = page.calls.find((call: { path: string; payload: any }) => call.payload?.command === "save_gateway_binding")!;
    assert.equal(sent.payload.args.agent, "codex");
    assert.equal(sent.payload.args.reconnect, true);
    assert.equal(sent.payload.args.binding.enabled, true);
    assert.equal(sent.payload.args.binding.model, "gw-a/m-1");
  });

  it("断开先取预览，确认时带上预览 token；预览列不出逐项改动时走完整切换", async () => {
    for (const [preview, command] of [
      [{ agent: "codex", previewToken: "tok-1", files: [{ path: "config.toml", kind: "config", diff: "-a\n+b" }], warnings: [], canDisconnect: true }, "disable_gateway_binding"],
      [{ agent: "codex", previewToken: "tok-2", files: [], warnings: [], canDisconnect: false, fullSwitch: { relayId: "a", name: "A" } }, "disable_gateway_binding_full_switch"],
    ] as const) {
      const page = loadPage({ postJson: (path, payload) => (payload?.command === "preview_gateway_disconnect" ? { status: "ok", preview } : payload?.command ? gatewayResult() : listResult()) });
      page.gwApply(gatewayResult());
      await page.gwOpenDisconnect();
      assert.equal(page.gw.disconnect.preview.previewToken, preview.previewToken);
      await page.gwApplyDisconnect();
      const sent = page.calls.find((call: { path: string; payload: any }) => call.payload?.command === command)!;
      assert.ok(sent, command);
      assert.deepEqual(sent.payload.args, { agent: "codex", previewToken: preview.previewToken });
      assert.equal(page.gw.disconnect, null);
    }
  });

  it("聚合时点某家直连供应商的「使用」：和管理器一样直接断开本地服务再切过去，不弹预览框", async () => {
    let gatewayMode = true;
    const page = loadPage({
      postJson: (path, payload) => {
        if (payload?.command === "preview_gateway_disconnect") return { status: "ok", preview: { agent: "codex", previewToken: "tok", files: [], warnings: [], canDisconnect: true } };
        if (payload?.command === "disable_gateway_binding") { gatewayMode = false; return gatewayResult(undefined, false); }
        if (payload?.command) return gatewayResult();
        if (path === "/providers/commit") return { ...listResult("r2", "b"), switched: true, gatewayMode };
        return { ...listResult(), gatewayMode };
      },
    });
    page.applyList({ ...listResult(), gatewayMode: true });
    await page.switchDirect("b");
    assert.equal(page.gw.disconnect, null, "不弹还原预览框");
    const disconnect = page.calls.find((call: { path: string; payload: any }) => call.payload?.command === "disable_gateway_binding")!;
    assert.deepEqual(disconnect.payload.args, { agent: "codex", previewToken: "tok" });
    const commit = page.calls.find((call: { path: string; payload: any }) => call.path === "/providers/commit")!;
    assert.equal(commit.payload.activate, "b");
    assert.ok(page.calls.indexOf(disconnect) < page.calls.indexOf(commit), "先断开再切");
  });

  it("直连某个 ChatGPT 账号：没有纯官方供应商就建一个「OpenAI Official」切过去，再把账号设成登录身份", async () => {
    const page = loadPage({
      postJson: (path, payload) => {
        if (payload?.command === "set_codex_login_identity") return { status: "ok", selection: { mode: "account", accountRef: payload.args.accountRef }, localLogin: false, accounts: [] };
        if (payload?.command) return gatewayResult([poolEntry("chatgpt-1", { account: "chatgpt", baseUrl: "" })]);
        if (path === "/providers/commit") {
          const official = payload.relayProfiles.find((profile: any) => profile.name === "OpenAI Official");
          return { ...listResult("r2", official.id), settings: { ...listResult().settings, relayProfiles: payload.relayProfiles, activeRelayId: official.id }, switched: true };
        }
        return listResult();
      },
    });
    page.applyList(listResult());
    await page.switchChatgpt("chatgpt-1", "工作", "initial-generation");
    const commit = page.calls.find((call: { path: string; payload: any }) => call.path === "/providers/commit")!;
    const official = commit.payload.relayProfiles.find((profile: any) => profile.name === "OpenAI Official");
    assert.equal(official.relayMode, "official");
    assert.equal(official.officialMixApiKey, false);
    assert.equal(commit.payload.activate, official.id);
    const identity = page.calls.find((call: { path: string; payload: any }) => call.payload?.command === "set_codex_login_identity")!;
    assert.deepEqual(identity.payload.args, { kind: "account", accountRef: "chatgpt-1", accountRevision: "initial-generation" });
    assert.ok(page.calls.indexOf(commit) < page.calls.indexOf(identity), "先切供应商再设登录身份");
    assert.match(page.state.status, /官方直连.*重启 Codex 后生效/);
  });

  it("预览说没法自动断开时，退回预览框把原因列出来，不切换", async () => {
    const preview = { agent: "codex", previewToken: "tok", files: [], warnings: ["接入前的配置找不到了"], canDisconnect: false, fullSwitch: null };
    const page = loadPage({ postJson: (path, payload) => (payload?.command === "preview_gateway_disconnect" ? { status: "ok", preview } : payload?.command ? gatewayResult() : { ...listResult(), gatewayMode: true }) });
    page.applyList({ ...listResult(), gatewayMode: true });
    await page.switchDirect("b");
    assert.equal(page.gw.disconnect?.preview?.previewToken, "tok", "预览框打开");
    assert.equal(page.calls.some((call: { path: string; payload: any }) => call.payload?.command === "disable_gateway_binding" || call.path === "/providers/commit"), false);
  });

  it("连接方式和管理器一样：点「直连」或「聚合」都只换视图，不自动切换实际连接方式", async () => {
    const page = loadPage({ postJson: (path, payload) => (payload?.command ? gatewayResult() : { ...listResult(), gatewayMode: true }) });
    page.applyList({ ...listResult(), gatewayMode: true });
    const aggregate = page.modeSwitch(true);
    assert.match(aggregate, /role="radiogroup" aria-label="Codex 的连接方式"/);
    assert.match(aggregate, /aria-checked="true" aria-selected="true" data-codex-gateway-action="mode-aggregate"/);
    assert.match(page.modeSwitch(false, true), /查看直连供应商列表，点任一家「使用」即可直接切换过去/);
    assert.match(page.modeSwitch(false, false), /查看聚合供应商列表，确认后点「切换到聚合」即可接入本地服务/);
    const action = (name: string) => ({ closest: (selector: string) => (selector === "[data-codex-gateway-action]" ? { dataset: { codexGatewayAction: name }, disabled: false } : null) });
    await page.gwClick(action("mode-direct"));
    assert.equal(page.state.viewMode, "direct");
    await page.gwClick(action("mode-aggregate"));
    assert.equal(page.state.viewMode, "aggregate");
    assert.equal(page.calls.some((call: { path: string; payload: any }) => call.payload?.command), false, "只换视图，不调本地服务命令");
    // Codex 实际的连接方式变了：列表回到跟着实际走；直连态下点「聚合」也只换视图，点「切换到聚合」才真正接入。
    page.state.viewMode = "direct";
    page.applyList({ ...listResult(), gatewayMode: false });
    assert.equal(page.state.viewMode, "");
    page.gwApply(gatewayResult());
    await page.gwClick(action("mode-aggregate"));
    assert.equal(page.state.viewMode, "aggregate");
    assert.equal(page.calls.some((call: { path: string; payload: any }) => call.payload?.command === "save_gateway_binding"), false, "直连态点「聚合」只换视图，不接入本地服务");
    assert.match(page.listView(false), /当前仍处于直连模式，点击右侧按钮即可切换到聚合模式/);
    assert.match(page.listView(false), /data-codex-gateway-action="connect"[^>]*>切换到聚合</);
    await page.gwClick(action("connect"));
    assert.equal(page.calls.some((call: { path: string; payload: any }) => call.payload?.command === "save_gateway_binding"), true, "点「切换到聚合」才调用 save_gateway_binding");
  });

  it("聚合时左栏顶部可以选完整的默认模型，候选与管理器一致", async () => {
    const pool = [poolEntry("gw-a"), poolEntry("gw-b", { models: ["b-1"] }), poolEntry("gw-c", { models: ["c-1"] })];
    const result = gatewayResult(pool);
    (result.gateway.bindings.codex as { poolExclude: string[] }).poolExclude = ["gw-c"];
    const page = loadPage({ postJson: (path, payload) => (payload?.command ? result : listResult()) });
    page.gwApply(result);
    assert.doesNotMatch(page.modeSwitch(true), /default-model/, "顶部那行横跨原生面板，只放切换");
    const bar = page.modeInfo(true).replaceAll("&quot;", '"');
    assert.match(bar, /data-codex-provider-menu-toggle="default-model" data-value="gw-a\/m-1"/);
    assert.match(bar, /\["gw-a\/m-1","gw-a\/m-1"\],\["m-1","m-1"\],\["m-2","m-2"\],\["b-1","b-1"\]/);
    assert.doesNotMatch(bar, /c-1/, "排除的供应商不进候选");
    assert.doesNotMatch(bar, /不可用/);
    assert.doesNotMatch(page.modeInfo(false), /default-model/, "直连时不显示");
    page.menuChanged("default-model", "b-1", null);
    await new Promise((resolve) => setTimeout(resolve, 0));
    const sent = page.calls.find((call: { path: string; payload: any }) => call.payload?.command === "save_gateway_binding")!;
    assert.equal(sent.payload.args.binding.model, "b-1");
  });

  it("默认模型候选跟列表一致：别的 Agent 的供应商隐藏时不列它的模型，已选的照常显示", () => {
    const pool = [poolEntry("gw-a"), poolEntry("kimi", { owner: "claude", models: ["k-1"] })];
    const result = gatewayResult(pool);
    const page = loadPage({ postJson: (path, payload) => (payload?.command ? result : listResult()) });
    page.gwApply(result);
    assert.doesNotMatch(page.modeInfo(true), /k-1/, "Claude 的供应商默认不列，模型也不进候选");
    page.gw.showOthers = true;
    assert.match(page.modeInfo(true).replaceAll("&quot;", '"'), /\["k-1","k-1"\]/);
    page.gw.showOthers = false;
    (result.gateway.bindings.codex as { model: string }).model = "k-1";
    page.gwApply(result);
    const bar = page.modeInfo(true).replaceAll("&quot;", '"');
    assert.match(bar, /\["k-1","k-1"\]/, "已选的模型还能路由，照常显示");
    assert.doesNotMatch(bar, /不可用/);
  });

  it("统一列表：直连供应商和共享供应商合成一份，聚合时每家一个开关、直连时「使用」，当前模式用不了的折叠", async () => {
    const pool = [poolEntry("gw-a", { linkedCodexRelay: "a" }), poolEntry("gw-b"), poolEntry("kimi", { owner: "claude" })];
    const result = gatewayResult(pool);
    (result.gateway.bindings.codex as { poolExclude: string[] }).poolExclude = ["gw-b"];
    const page = loadPage({ postJson: (path, payload) => (payload?.command ? result : listResult()) });
    page.applyList({ ...listResult(), gatewayMode: true });
    page.gwApply(result);
    const aggregate = page.unifiedList("aggregate");
    assert.equal(aggregate.match(/data-codex-provider-open="relay:a"/g)?.length, 1, "a 和连着它的 gw-a 只占一行");
    assert.doesNotMatch(aggregate, /pool:gw-a/);
    assert.match(aggregate, /aria-checked="true" data-enabled="true" data-codex-gateway-member="gw-a"/);
    assert.match(aggregate, /aria-checked="false" data-enabled="false" data-codex-gateway-member="gw-b"/);
    assert.doesNotMatch(aggregate, /kimi/i, "Claude 的供应商默认不列");
    assert.match(aggregate, /1 家仅支持直连模式/, "b 没有共享版本，聚合时折叠在底下");
    page.gw.showOthers = true;
    assert.match(page.unifiedList("aggregate"), /来自 Claude[\s\S]*data-codex-gateway-member="kimi"/);
    const direct = page.unifiedList("direct");
    assert.match(direct, /data-codex-provider-use="a"/);
    assert.match(direct, /data-codex-provider-use="b"/);
    assert.match(direct, /2 家仅支持聚合模式/, "只在共享供应商里的折叠起来");
    assert.doesNotMatch(direct, /data-codex-gateway-member=/, "直连时没有聚合开关");
    // 每行同管理器：字母头像 + 行尾「供应商操作」三点菜单（直连供应商能复制，共享供应商能停用）。
    assert.match(direct, /class="codex-plus-provider-avatar" aria-hidden="true">A</);
    const menuOf = (html: string, key: string) => JSON.parse(html.match(new RegExp(`data-row="${key}" data-fixed-label="true" data-value="" data-options="(.*?)" data-menu-label`))?.[1] || "null");
    assert.deepEqual(menuOf(direct, "relay:b").map((option: string[]) => option[0]), ["edit", "test", "duplicate", "delete"]);
    assert.deepEqual(menuOf(aggregate, "pool:gw-b").map((option: string[]) => option[0]), ["edit", "test", "toggle", "delete"]);
    const member = { dataset: { codexGatewayMember: "gw-b" }, disabled: false, getAttribute: () => "false" };
    await page.gwClick({ closest: (selector: string) => (selector === "[data-codex-gateway-member]" ? member : null) });
    const sent = page.calls.find((call: { path: string; payload: any }) => call.payload?.command === "set_gateway_pool_member")!;
    assert.deepEqual(sent.payload.args, { agents: ["codex"], id: "gw-b", used: true });
  });

  it("toggling a provider off keeps its row in place; reopening the page sorts enabled first again", () => {
    const result = gatewayResult([poolEntry("gw-a"), poolEntry("gw-b"), poolEntry("gw-c")]);
    const page = loadPage({ postJson: () => result });
    page.applyList({ ...listResult(), gatewayMode: true });
    page.gwApply(result);
    const order = () => [...page.unifiedList("aggregate").matchAll(/data-codex-provider-open="pool:([^"]+)"/g)].map((match) => match[1]);
    assert.deepEqual(order(), ["gw-a", "gw-b", "gw-c"]);
    (result.gateway.bindings.codex as { poolExclude: string[] }).poolExclude = ["gw-a"];
    page.gwApply(result);
    assert.deepEqual(order(), ["gw-a", "gw-b", "gw-c"], "the switched-off row stays under the pointer");
    page.state.listOrder = null;
    assert.deepEqual(order(), ["gw-b", "gw-c", "gw-a"]);
    // 增删供应商时重新排。
    result.pool.push(poolEntry("gw-d"));
    page.gwApply(result);
    assert.deepEqual(order(), ["gw-b", "gw-c", "gw-d", "gw-a"]);
  });

  it("the poll signature follows what a row shows, not raw cooldown timers or request counters", () => {
    const page = loadPage({ postJson: () => listResult() });
    const base = gatewayResult([poolEntry("gw-a"), poolEntry("gw-b")]);
    const withHealth = (remainingMs: number, requests: number) => ({
      ...base,
      health: { keys: [{ relayId: "gw-b", keyId: "default", state: "cooling", remainingMs, lastFailure: "rate_limited" }], providers: [] },
      activity: { agents: [{ agent: "claude", requests, rerouted: 0, errors: 0, inFlight: [] }] },
    });
    // 剩余时间从 9 分 50 秒走到 9 分 45 秒（都显示「10m」）、别的 Agent 多发了请求：行上看不出变化，不重绘。
    assert.equal(page.gwSignature(withHealth(590_000, 1)), page.gwSignature(withHealth(585_000, 7)));
    // 冷却结束、有一家正在回答：行上的状态变了，要重绘。
    assert.notEqual(page.gwSignature(withHealth(590_000, 1)), page.gwSignature(base));
    const busy = { ...base, activity: { agents: [{ agent: "codex", requests: 1, rerouted: 0, errors: 0, inFlight: ["gw-a"] }] } };
    assert.notEqual(page.gwSignature(busy), page.gwSignature(base));
  });

  it("shows quota windows and reset vouchers together without inventing a 5h window", () => {
    const now = Date.now();
    const result = gatewayResult([
      poolEntry("off", { enabled: false }),
      poolEntry("excluded"),
      poolEntry("full", { account: "chatgpt", plan: "ChatGPT Team", resetCredits: { availableCount: 2, credits: [] }, quota: {
        updatedAtMs: now - 1,
        windows: [
          { windowMinutes: 300, usedPercent: 100, resetsAtMs: now + 60_000 },
          { windowMinutes: 10080, usedPercent: 75, resetsAtMs: now + 600_000 },
        ],
      } }),
      poolEntry("weekly", { account: "chatgpt", plan: "ChatGPT Pro", quota: {
        updatedAtMs: now - 1,
        windows: [{ windowMinutes: 10080, usedPercent: 20, resetsAtMs: now - 1 }],
      } }),
      poolEntry("api", { keys: [{ id: "primary", masked: "sk-…4321" }, { id: "backup", masked: "sk-…8765" }], keyCount: 2 }),
    ]);
    (result.gateway.bindings.codex as { poolExclude: string[] }).poolExclude = ["excluded"];
    const page = loadPage({ postJson: () => result });
    page.applyList({ ...listResult(), gatewayMode: true });
    page.gwApply(result);
    const html = page.unifiedList("aggregate");
    assert.deepEqual([...html.matchAll(/data-codex-provider-open="pool:([^"]+)"/g)].map((match) => match[1]), ["full", "weekly", "api", "off", "excluded"]);
    assert.match(html, /官方订阅 · ChatGPT Team/);
    assert.match(html, /官方订阅 · ChatGPT Pro/);
    assert.match(html, /<progress aria-hidden="true" max="100" value="100">/);
    assert.match(html, /codex-plus-provider-readings"><span class="codex-plus-provider-quota" data-tone="low"[^>]*>5h.*codex-plus-provider-quota-tail"><span class="codex-plus-provider-quota" data-tone="mid"[^>]*>7d.*codex-plus-provider-reset-chip[^>]*>重置券 2<\/span><\/span><\/div>/);
    assert.equal(html.match(/>5h/g)?.length, 1);
    assert.match(html, /data-tone="unknown"[^>]*>7d.*待刷新/);
    assert.doesNotMatch(html, /sk-…4321/);
    assert.match(html, /codex-plus-provider-key-count" title="2 个 Key">.*2<\/span>/);
  });

  it("「Codex 登录身份」和管理器同一个选择：纯 API 下有「解锁更多入口」开关，官方登录下打不开", async () => {
    const login = { status: "ok", managed: true, selection: { mode: "none" }, localLogin: false, accounts: [{ id: "chatgpt-1", name: "工作", accountRevision: "first" }], actualLabel: "", drift: null };
    const page = loadPage({ postJson: (path, payload) => (payload?.command === "set_codex_login_identity" ? { ...login, localLogin: true } : listResult()) });
    page.gw.login = { ...login, localLoginBlockedReason: "当前用的是官方登录" };
    const blocked = page.login();
    assert.match(blocked, /Codex 登录身份/);
    assert.match(blocked, /解锁更多入口[\s\S]*当前用的是官方登录/);
    assert.match(blocked, /data-enabled="false" data-codex-gateway-action="toggle-unlock" disabled/);
    assert.doesNotMatch(blocked, /"local"|&quot;local&quot;|不登录"/);
    page.gw.login = { ...login, localLogin: true, localLoginBlockedReason: "当前用的是官方登录" };
    assert.match(page.login(), /data-enabled="true" data-codex-gateway-action="toggle-unlock">/, "已经开着的仍可以关");
    page.gw.login = { ...login, selection: { mode: "account", accountRef: "chatgpt-1" } };
    assert.doesNotMatch(page.login(), /解锁更多入口/, "ChatGPT 账号下没有这个开关");
    page.gw.login = login;
    assert.match(page.login(), /需要从 Codex\+\+ 启动 Codex/);
    await page.loginChoose("local");
    await page.loginChoose("account:chatgpt-1");
    const sent = page.calls.filter((call: { path: string; payload: any }) => call.payload?.command === "set_codex_login_identity").map((call: any) => call.payload.args);
    assert.deepEqual(sent, [{ kind: "local", accountRef: null }, { kind: "account", accountRef: "chatgpt-1", accountRevision: "first" }]);
    assert.match(page.login(), /data-codex-gateway-action="edit-local-profile"/);
  });

  it("下拉里从账号切回「纯 API」传 api，由后端恢复之前的解锁；已经是纯 API 时再选不动开关", async () => {
    const login = { status: "ok", managed: true, selection: { mode: "account", accountRef: "chatgpt-1" }, localLogin: false, accounts: [{ id: "chatgpt-1", name: "工作" }], actualLabel: "", drift: null };
    const unlocked = { ...login, selection: { mode: "none" }, localLogin: true };
    const page = loadPage({ postJson: (_path, payload) => (payload?.command === "set_codex_login_identity" ? unlocked : listResult()) });
    const sent = () => page.calls.filter((call: { path: string; payload: any }) => call.payload?.command === "set_codex_login_identity").map((call: any) => call.payload.args);
    page.gw.login = login;
    page.menuChanged("login-identity", "none", null);
    await new Promise((resolve) => setImmediate(resolve));
    assert.deepEqual(sent(), [{ kind: "api", accountRef: null }]);
    for (const current of [unlocked, { ...unlocked, localLogin: false }]) {
      page.gw.login = current;
      page.menuChanged("login-identity", "none", null);
    }
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(sent().length, 1);
  });

  it("Key 冷却 / 熔断时，直连关联行与纯共享行的三点菜单都提供「重置 Key 状态」并走网关重置", async () => {
    const linked = poolEntry("gw-linked", { name: "A", linkedCodexRelay: "a" });
    const shared = poolEntry("gw-shared", { name: "Shared" });
    const healthy = poolEntry("gw-ok", { name: "Healthy" });
    const cleared = gatewayResult([linked, shared, healthy]);
    const withIssues = {
      ...cleared,
      health: {
        keys: [
          { relayId: "gw-linked", keyId: "k1", state: "cooling", remainingMs: 120_000, lastFailure: "quota_exhausted" },
        ],
        providers: [
          { relayId: "gw-shared", breakerOpen: true },
        ],
      },
    };
    const page = loadPage({
      postJson: (_path, payload) => (payload?.command === "reset_gateway_key_health" ? cleared : listResult()),
    });
    page.applyList({ ...listResult(), gatewayMode: true });
    page.gwApply(withIssues);
    const html = page.unifiedList("aggregate").replaceAll("&quot;", '"');
    assert.match(html, /data-row="relay:a"[^>]*\["reset-health","重置 Key 状态"\]/);
    assert.match(html, /data-row="pool:gw-shared"[^>]*\["reset-health","重置 Key 状态"\]/);
    assert.doesNotMatch(html, /data-row="pool:gw-ok"[^>]*reset-health/);

    await page.rowAction("relay:a", "reset-health");
    await page.rowAction("pool:gw-shared", "reset-health");
    const sent = page.calls
      .filter((call: { path: string; payload: any }) => call.path === "/providers/gateway" && call.payload?.command === "reset_gateway_key_health")
      .map((call: any) => call.payload.args);
    assert.deepEqual(sent, [{ relayId: "gw-linked" }, { relayId: "gw-shared" }]);
    assert.doesNotMatch(page.unifiedList("aggregate"), /reset-health/);
  });

  it("「Codex 登录身份」未改动时不显示重启按钮，切换成功后显示并防重复点击，切回原身份后隐藏", async (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const base = { status: "ok", managed: true, selection: { mode: "none" } as { mode: string; accountRef?: string }, localLogin: false, accounts: [{ id: "chatgpt-1", name: "工作" }], actualLabel: "", drift: null as string | null, restartBlockedReason: null as string | null };
    let current = { ...base };
    let failSave = true;
    let resolveRestart: ((value: any) => void) | null = null;
    const page = loadPage({
      postJson: (path, payload) => {
        if (path === "/dream-skin" && payload?.action === "restart") {
          return new Promise((resolve) => { resolveRestart = resolve; });
        }
        if (payload?.command === "get_native_auth_state") return { ...current };
        if (payload?.command === "set_codex_login_identity") {
          if (failSave) return { status: "failed", message: "保存失败" };
          if (payload.args.kind === "local") current = { ...base, localLogin: true, selection: { mode: "none" } };
          else if (payload.args.kind === "account") current = { ...base, localLogin: false, selection: { mode: "account", accountRef: payload.args.accountRef } };
          else current = { ...base, localLogin: false, selection: { mode: "none" } };
          return { ...current };
        }
        return listResult();
      },
    });
    await page.loginLoad();
    assert.doesNotMatch(page.login(), /data-codex-gateway-action="restart-codex"/);

    await page.loginChoose("local");
    assert.doesNotMatch(page.login(), /data-codex-gateway-action="restart-codex"/);

    failSave = false;
    await page.loginChoose("local");
    const afterChange = page.login();
    assert.match(afterChange, /class="codex-plus-action-button[^"]*"[^>]*data-codex-gateway-action="restart-codex"/);
    assert.match(afterChange, />重启 Codex<\/button>/);
    assert.doesNotMatch(afterChange, /data-codex-gateway-action="restart-codex"[^>]*disabled/);

    // 切回最初身份：没有待生效改动，按钮消失。
    await page.loginChoose("none");
    assert.doesNotMatch(page.login(), /data-codex-gateway-action="restart-codex"/);

    // 再切到账号并触发重启：请求未返回前按钮禁用且二次点击不重复发请求。
    await page.loginChoose("account:chatgpt-1");
    const firstClick = page.gwClick(fake({ "data-codex-gateway-action": "restart-codex" }));
    const inFlight = page.login();
    assert.match(inFlight, /data-codex-gateway-action="restart-codex"[^>]*disabled/);
    assert.match(inFlight, />正在重启…<\/button>/);
    await page.gwClick(fake({ "data-codex-gateway-action": "restart-codex" }));
    assert.equal(page.calls.filter((call: { path: string; payload: any }) => call.path === "/dream-skin" && call.payload?.action === "restart").length, 1);

    resolveRestart!({ status: "accepted", message: "Codex 已请求重启" });
    await firstClick;
    assert.match(page.login(), /data-codex-gateway-action="restart-codex"[^>]*disabled/);
    assert.ok(page.toasts.includes("正在重启 Codex…"));

    // Codex 没退出成功：页面还在，过一会儿放开按钮让用户重试。
    t.mock.timers.tick(30000);
    assert.match(page.login(), />重启 Codex<\/button>/);
    assert.doesNotMatch(page.login(), /data-codex-gateway-action="restart-codex"[^>]*disabled/);
  });

  it("「Codex 登录身份」重启失败或抛错时展示错误并恢复按钮，允许重试", async (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const base = { status: "ok", managed: true, selection: { mode: "none" }, localLogin: false, accounts: [{ id: "chatgpt-1", name: "工作" }], actualLabel: "", drift: null, restartBlockedReason: null };
    let restartAttempts = 0;
    const page = loadPage({
      postJson: (path, payload) => {
        if (path === "/dream-skin" && payload?.action === "restart") {
          restartAttempts += 1;
          if (restartAttempts === 1) return { status: "failed", message: "停止旧进程失败" };
          if (restartAttempts === 2) return Promise.reject(new Error("桥接断开"));
          return { status: "accepted", message: "Codex 已请求重启" };
        }
        if (payload?.command === "get_native_auth_state") return { ...base };
        if (payload?.command === "set_codex_login_identity") return { ...base, localLogin: true };
        return listResult();
      },
    });
    await page.loginLoad();
    await page.loginChoose("local");
    await page.gwClick(fake({ "data-codex-gateway-action": "restart-codex" }));
    const failedHtml = page.login();
    assert.match(failedHtml, /role="alert"[^>]*>停止旧进程失败/);
    assert.doesNotMatch(failedHtml, /data-codex-gateway-action="restart-codex"[^>]*disabled/);
    assert.ok(page.toasts.includes("停止旧进程失败"));

    await page.gwClick(fake({ "data-codex-gateway-action": "restart-codex" }));
    assert.match(page.login(), /role="alert"[^>]*>桥接断开/);
    assert.doesNotMatch(page.login(), /data-codex-gateway-action="restart-codex"[^>]*disabled/);

    await page.gwClick(fake({ "data-codex-gateway-action": "restart-codex" }));
    assert.equal(restartAttempts, 3);
    assert.doesNotMatch(page.login(), /桥接断开/);
  });

  it("「Codex 登录身份」存在 restartBlockedReason 或 drift 时禁止重启并显示原因", async () => {
    const base = { status: "ok", managed: true, selection: { mode: "none" }, localLogin: false, accounts: [{ id: "chatgpt-1", name: "工作" }], actualLabel: "", drift: null, restartBlockedReason: null };
    const reason = "Codex 本地服务连接未启用；登录选择已保存，接入后再应用";
    const page = loadPage({
      postJson: (path, payload) => {
        if (payload?.command === "get_native_auth_state") return { ...base };
        if (payload?.command === "set_codex_login_identity") {
          return { ...base, selection: { mode: "account", accountRef: "chatgpt-1" }, restartBlockedReason: reason };
        }
        return listResult();
      },
    });
    await page.loginLoad();
    await page.loginChoose("account:chatgpt-1");
    const blockedHtml = page.login();
    assert.match(blockedHtml, new RegExp(reason));
    assert.match(blockedHtml, /data-codex-gateway-action="restart-codex"[^>]*disabled/);
    await page.gwClick(fake({ "data-codex-gateway-action": "restart-codex" }));
    assert.equal(page.calls.filter((call: { path: string }) => call.path === "/dream-skin").length, 0);

    // 即使切换到 local 且后端返回 drift，也显示原因并阻止重启。
    page.gw.login = { ...base, localLogin: true, drift: "当前 auth 与显式选择不一致" };
    const driftHtml = page.login();
    assert.match(driftHtml, /当前 auth 与显式选择不一致/);
    assert.match(driftHtml, /data-codex-gateway-action="restart-codex"[^>]*disabled/);
    await page.gwClick(fake({ "data-codex-gateway-action": "restart-codex" }));
    assert.equal(page.calls.filter((call: { path: string }) => call.path === "/dream-skin").length, 0);
  });

  it("多开实例下「Codex 登录身份」切换后不显示重启按钮、保留文字提示且不触发主实例重启", async () => {
    const base = { status: "ok", managed: true, selection: { mode: "none" }, localLogin: false, accounts: [{ id: "chatgpt-1", name: "工作" }], actualLabel: "", drift: null, restartBlockedReason: null };
    for (const marker of [{ __CODEX_PLUS_INSTANCE_LABEL__: "工作实例" }, { __CODEX_PLUS_INSTANCE_ID__: "inst-2" }]) {
      const page = loadPage({
        window: marker,
        postJson: (_path, payload) => {
          if (payload?.command === "get_native_auth_state") return { ...base };
          if (payload?.command === "set_codex_login_identity") return { ...base, localLogin: true };
          return listResult();
        },
      });
      await page.loginLoad();
      await page.loginChoose("local");
      const html = page.login();
      assert.doesNotMatch(html, /data-codex-gateway-action="restart-codex"/);
      assert.match(html, /改完重启 Codex 后生效。/);
      await page.gwClick(fake({ "data-codex-gateway-action": "restart-codex" }));
      assert.equal(page.calls.filter((call: { path: string }) => call.path === "/dream-skin").length, 0);
    }
  });

  it("「Codex 登录身份」在别处改动被轮询到时显示重启按钮，改回原值后隐藏", async () => {
    const base = { status: "ok", managed: true, selection: { mode: "none" }, localLogin: false, accounts: [{ id: "chatgpt-1", name: "工作" }], actualLabel: "", drift: null, restartBlockedReason: null };
    let remote = { ...base };
    const page = loadPage({
      postJson: (_path, payload) => (payload?.command === "get_native_auth_state" ? { ...remote } : listResult()),
    });
    await page.loginLoad();
    assert.doesNotMatch(page.login(), /data-codex-gateway-action="restart-codex"/);

    remote = { ...base, localLogin: true };
    page.loginPoll();
    await new Promise((resolve) => setTimeout(resolve, 0));
    assert.match(page.login(), /data-codex-gateway-action="restart-codex"/);

    remote = { ...base };
    page.loginPoll();
    await new Promise((resolve) => setTimeout(resolve, 0));
    assert.doesNotMatch(page.login(), /data-codex-gateway-action="restart-codex"/);
  });

  it("「Codex 登录身份」保存成功提示内附「重启 Codex」按钮，切回原身份提示已恢复，受阻/多开时不附 (#3904)", async (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const base = { status: "ok", managed: true, selection: { mode: "none" } as { mode: string; accountRef?: string }, localLogin: false, accounts: [{ id: "chatgpt-1", name: "工作" }], actualLabel: "", drift: null as string | null, restartBlockedReason: null as string | null };
    let current = { ...base };
    let blockedReason: string | null = null;
    const page = loadPage({
      postJson: (path, payload) => {
        if (path === "/dream-skin" && payload?.action === "restart") {
          return { status: "accepted", message: "Codex 已请求重启" };
        }
        if (payload?.command === "get_native_auth_state") return { ...current };
        if (payload?.command === "set_codex_login_identity") {
          if (payload.args.kind === "local") current = { ...base, localLogin: true, selection: { mode: "none" }, restartBlockedReason: blockedReason };
          else if (payload.args.kind === "account") current = { ...base, localLogin: false, selection: { mode: "account", accountRef: payload.args.accountRef }, restartBlockedReason: blockedReason };
          else current = { ...base, localLogin: false, selection: { mode: "none" }, restartBlockedReason: blockedReason };
          return { ...current };
        }
        return listResult();
      },
    });
    await page.loginLoad();
    await page.loginChoose("local");
    const savedToast = page.toastCalls.at(-1);
    assert.equal(savedToast?.message, "登录身份已保存，重启 Codex 后生效");
    assert.equal(savedToast?.options?.type, "success");
    assert.equal(savedToast?.options?.actionLabel, "重启 Codex", "切换登录身份后的提示条应附带「重启 Codex」操作按钮");
    assert.equal(typeof savedToast?.options?.onAction, "function");
    assert.ok((savedToast?.options?.durationMs ?? 0) >= 10000, "带重启按钮的提示应留出足够停留时长");

    // 直接从提示条点击「重启 Codex」应触发主实例重启通道。
    await savedToast.options.onAction();
    assert.equal(page.calls.filter((call: { path: string; payload: any }) => call.path === "/dream-skin" && call.payload?.action === "restart").length, 1);

    // 切回最初身份（无需重启）时，提示「已恢复原来的登录身份」且不附带重启按钮。
    page.gw.loginRestarting = false;
    await page.loginChoose("none");
    const revertedToast = page.toastCalls.at(-1);
    assert.equal(revertedToast?.message, "已恢复原来的登录身份", "未重启切回最初身份时不应提示重启，应提示已恢复原来的登录身份");
    assert.equal(revertedToast?.options?.type, "success");
    assert.equal(revertedToast?.options?.actionLabel, undefined, "切回原身份无需重启时不应附带重启按钮");

    // 官方账号 -> 纯 API -> 切回官方账号：同样提示「已恢复原来的登录身份」且不附带重启按钮。
    let officialCurrent = { ...base, selection: { mode: "account", accountRef: "chatgpt-1" } as { mode: string; accountRef?: string }, localLogin: false };
    const officialPage = loadPage({
      postJson: (_path, payload) => {
        if (payload?.command === "get_native_auth_state") return { ...officialCurrent };
        if (payload?.command === "set_codex_login_identity") {
          if (payload.args.kind === "account") officialCurrent = { ...base, selection: { mode: "account", accountRef: payload.args.accountRef }, localLogin: false };
          else officialCurrent = { ...base, selection: { mode: "none" }, localLogin: false };
          return { ...officialCurrent };
        }
        return listResult();
      },
    });
    await officialPage.loginLoad();
    await officialPage.loginChoose("api");
    assert.equal(officialPage.toastCalls.at(-1)?.message, "登录身份已保存，重启 Codex 后生效");
    assert.equal(officialPage.toastCalls.at(-1)?.options?.actionLabel, "重启 Codex");
    await officialPage.loginChoose("account:chatgpt-1");
    assert.equal(officialPage.toastCalls.at(-1)?.message, "已恢复原来的登录身份");
    assert.equal(officialPage.toastCalls.at(-1)?.options?.actionLabel, undefined);

    // 存在 restartBlockedReason 时，仍提示重启生效但不附带重启按钮。
    blockedReason = "Codex 本地服务连接未启用";
    await page.loginChoose("account:chatgpt-1");
    const blockedToast = page.toastCalls.at(-1);
    assert.equal(blockedToast?.message, "登录身份已保存，重启 Codex 后生效");
    assert.equal(blockedToast?.options?.actionLabel, undefined, "重启受阻时提示条不应附带重启按钮");

    // 多开实例下提示重启生效但不附带重启按钮。
    const multiPage = loadPage({
      window: { __CODEX_PLUS_INSTANCE_LABEL__: "工作实例" },
      postJson: (_path, payload) => {
        if (payload?.command === "get_native_auth_state") return { ...base };
        if (payload?.command === "set_codex_login_identity") return { ...base, localLogin: true };
        return listResult();
      },
    });
    await multiPage.loginLoad();
    await multiPage.loginChoose("local");
    const multiToast = multiPage.toastCalls.at(-1);
    assert.equal(multiToast?.message, "登录身份已保存，重启 Codex 后生效");
    assert.equal(multiToast?.options?.actionLabel, undefined, "多开实例下提示条不应附带重启按钮");
  });

  it("带操作按钮的 toast 标记 data-toast-has-action 并放宽宽度与禁按钮折行 (#3904)", async () => {
    const [styleSource, shareSource] = await Promise.all([
      readFile(new URL("10-style.js", fragments), "utf8"),
      readFile(new URL("80-session-share.js", fragments), "utf8"),
    ]);
    assert.match(
      styleSource,
      /\.codex-delete-toast\[data-toast-has-action="true"\]\s*\{\s*max-width:\s*min\(520px,\s*calc\(100vw - 32px\)\);\s*\}/,
      "带操作按钮的提示条应放宽最大宽度以保持单行排版",
    );
    assert.match(
      styleSource,
      /\.codex-delete-toast button\s*\{[^}]*white-space:\s*nowrap;/,
      "提示条操作按钮应禁止文字折行",
    );

    const createdToasts: Array<{ dataset: Record<string, string>; className: string }> = [];
    const makeNode = (tag: string) => {
      const children: any[] = [];
      const attrs: Record<string, string> = {};
      const node: any = {
        tagName: tag.toUpperCase(),
        className: "",
        dataset: {} as Record<string, string>,
        style: {} as Record<string, string>,
        textContent: "",
        innerHTML: "",
        offsetHeight: 38,
        children,
        setAttribute(name: string, value: string) { attrs[name] = value; },
        addEventListener() {},
        appendChild(child: any) { children.push(child); return child; },
        remove() {
          const idx = createdToasts.indexOf(node);
          if (idx >= 0) createdToasts.splice(idx, 1);
        },
      };
      return node;
    };
    const fakeDocument = {
      createElement: makeNode,
      querySelectorAll: (selector: string) => (selector === ".codex-delete-toast" ? [...createdToasts] : []),
      body: {
        appendChild(node: any) { createdToasts.push(node); return node; },
      },
    };
    const showToast = new Function("document", "window", "setTimeout", `${shareSource}\nreturn showToast;`)(fakeDocument, {}, () => 0);

    showToast("已恢复原来的登录身份", { type: "success" });
    assert.equal(createdToasts.at(-1)?.dataset.toastHasAction, undefined, "普通提示不应标记 data-toast-has-action");

    showToast("登录身份已保存，重启 Codex 后生效", { type: "success", actionLabel: "重启 Codex", onAction: () => {} });
    assert.equal(createdToasts.at(-1)?.dataset.toastHasAction, "true", "带操作按钮的提示应标记 data-toast-has-action");

    showToast("已删除会话", { undoToken: "tok-1" });
    assert.equal(createdToasts.at(-1)?.dataset.toastHasAction, "true", "带撤销按钮的提示也应标记 data-toast-has-action");
  });

  it("网关路由不开放给拓展、Codex 页面用 /providers/gateway", () => {
    assert.match(gatewaySource, /postJson\("\/providers\/gateway", \{ command, args \}\)/);
    assert.match(renderer, /"\/providers\/gateway" =>|providers\/gateway/);
  });
});
