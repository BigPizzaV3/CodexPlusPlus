import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import test from "node:test";
import {
  matchesGatewayAgent,
  compactionNote,
  parseCompactionNote,
  ownPickerSection,
  visibleOwnModels,
  defaultProviderAgents,
  glanceAgents,
  skippedAgents,
  poolExcludeToggle,
  isDirectProxy,
  proxyAddressError,
  agentModels,
  appendGroupMembers,
  batchMemberRows,
  bindingFromDraft,
  blankBinding,
  connectedAgents,
  dispatchStatus,
  draftFromBinding,
  failureLabel,
  findKeyHealth,
  formatRemaining,
  keyLabel,
  gatewayPresets,
  groupModelId,
  groupStickyLabel,
  groupStickyDescription,
  groupDisplayName,
  memberLabel,
  memberStatus,
  modelDispatch,
  modelDisplay,
  qualifiedProvider,
  prettyModelName,
  modelRoutable,
  nativeModelOptions,
  nativeModelTarget,
  payloadForAgent,
  parseContextWindow,
  parseKeyLimit,
  formatQueueWait,
  queueWaitMs,
  foreignCompactionDropped,
  FOREIGN_COMPACTION_DROPPED_REASON,
  pickerSections,
  strictTargetAvailable,
  memoryTargetFromPicker,
  presetAdded,
  presetHost,
  providerDraftFromEntry,
  providerDraftFromPreset,
  providerInput,
  routeNarrative,
  slugify,
  splitModels,
  unlistedModels,
  disabledGroup,
  validateDraft,
  validateProviderDraft,
  imageModelLabel,
  quotaEntries,
  quotaSupported,
  dynamicGroupTargets,
  groupsForAgent,
  groupShareConflict,
  payloadForGroupEditor,
  type AgentGroupsView,
  type GatewayAgentView,
  type GatewayPayload,
} from "./gateway-model.ts";
import type { ProviderPreset } from "./presets.ts";
import { appDeclarationSource, readAppSource } from "./app-source.test-helper.ts";

const app = readAppSource();
const lib = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");

function payload(): GatewayPayload {
  return {
    gateway: { version: 1, bindings: {}, keyPolicy: { mode: "sticky" }, restoreOnExit: false },
    port: 57321,
    helperRunning: true,
    pool: [
      { id: "deepseek", name: "DeepSeek", baseUrl: "https://api.deepseek.com/", protocol: "chatCompletions", official: false, models: ["deepseek-v4-pro", "deepseek-v4-flash"], keyCount: 2, enabled: true, source: "" },
      { id: "glm", name: "GLM", baseUrl: "https://glm.test/v1", protocol: "anthropicMessages", official: false, models: ["glm-5.3"], keyCount: 1, enabled: true, source: "" },
      { id: "bare", name: "Bare", baseUrl: "https://bare.test/v1", protocol: "responses", official: false, models: [], keyCount: 1, enabled: true, source: "" },
    ],
    groups: [{ id: "daily", name: "Daily", mode: "inOrder", members: [{ model: "deepseek/deepseek-v4-flash", weight: 1 }, { model: "glm-5.3", weight: 1 }] }],
    agents: [],
    health: { keys: [], providers: [] },
    codexProviders: [],
    claudeProviders: [],
    grokProfiles: [],
  };
}

const initials = (name: string) => name.slice(0, 2).toUpperCase();

test("上下文窗口支持 k / M 写法", () => {
  assert.equal(parseContextWindow(""), null);
  assert.equal(parseContextWindow("200000"), 200000);
  assert.equal(parseContextWindow("200k"), 200000);
  assert.equal(parseContextWindow("1M"), 1000000);
  assert.ok(Number.isNaN(parseContextWindow("abc") as number));
});

test("Claude 模型选择器只在主动开启后写入绑定", () => {
  const draft = draftFromBinding(blankBinding());
  assert.equal(draft.claudeModelPicker, false);
  const enabled = bindingFromDraft({ ...draft, claudeModelPicker: true }, undefined);
  assert.equal(draftFromBinding(enabled).claudeModelPicker, true);
  assert.equal(bindingFromDraft(draft, enabled).claudeModelPicker, false);
});

test("Claude 本机判定目标与 Codex 审批模型独立保存，默认不指定", () => {
  const draft = draftFromBinding(blankBinding());
  assert.equal(draft.claudeAutoModeModel, "");
  const configured = bindingFromDraft({
    ...draft, claudeAutoModeModel: " group/review ", claudeAutoModeTarget: { kind: "group" },
  }, undefined);
  assert.equal(configured.autoReviewModel, "");
  assert.equal(draftFromBinding(configured).claudeAutoModeModel, "group/review");
  assert.deepEqual(draftFromBinding(configured).claudeAutoModeTarget, { kind: "group" });
});

test("表单与绑定互转：挑选、token 与恢复现场沿用", () => {
  const previous = { ...blankBinding(), enabled: true, token: "cpx-gw-claude-x", restore: { claudePreviousProviderId: "kimi" } };
  const draft = { ...draftFromBinding(previous), model: " group/daily ", haiku: "deepseek-v4-flash", contextWindow: "1M", poolExclude: ["glm"] };
  const binding = bindingFromDraft(draft, previous);
  assert.equal(binding.model, "group/daily");
  assert.equal(binding.claudeRoles.haiku, "deepseek-v4-flash");
  assert.equal(binding.contextWindow, 1000000);
  assert.deepEqual(binding.poolExclude, ["glm"]);
  assert.equal(binding.token, "cpx-gw-claude-x");
  assert.equal(binding.restore?.claudePreviousProviderId, "kimi");
  assert.equal("target" in binding, false, "绑定不再指向某个供应商：所有 Agent 共用整个池");
  assert.deepEqual(splitModels(" a \n\n b,a"), ["a", "b"]);
});

test("Agent 能用的模型：池里打开的供应商的模型 + 有成员的路由组；挑选排除的不算", () => {
  assert.deepEqual(agentModels(payload()), ["deepseek-v4-pro", "deepseek-v4-flash", "glm-5.3", "group/daily"]);
  assert.deepEqual(agentModels(payload(), ["deepseek"]), ["glm-5.3", "group/daily"]);
  const data = payload();
  data.pool[1].enabled = false;
  data.groups.push({ id: "empty", name: "Empty", mode: "rotate", members: [] });
  assert.deepEqual(agentModels(data), ["deepseek-v4-pro", "deepseek-v4-flash", "group/daily"]);
  assert.equal(modelRoutable(payload(), "deepseek/anything-new"), true, "<供应商 id>/<模型> 总能路由");
  assert.equal(modelRoutable(payload(), "unknown/anything"), false);
  assert.equal(modelRoutable(payload(), "nope"), false);
});

test("按 Agent 读取模型组：Codex 独立组优先，共享组作为未单独配置时的回退", () => {
  assert.deepEqual(groupsForAgent(payload(), "codex").map((group) => group.id), ["daily"]);
  const data = payload();
  data.agentGroups = [{
    agent: "codex",
    name: "Codex",
    connected: true,
    customized: true,
    groups: [{ id: "codex-review", name: "Codex Review", mode: "inOrder", members: [{ model: "deepseek/deepseek-v4-pro", weight: 1 }] }],
    unavailable: {},
  }];

  assert.deepEqual(groupsForAgent(data, "codex").map((group) => group.id), ["codex-review"]);
  assert.deepEqual(groupsForAgent(data, "claude").map((group) => group.id), ["daily"]);
});

test("动态路由按 Agent 展示实际组名，忽略禁用组并区分跨 Agent 同名 ID", () => {
  const data = payload();
  const group = { ...data.groups[0], id: "review", name: "代码审查" };
  data.agentGroups = [
    { agent: "codex", name: "Codex", connected: true, customized: true, unavailable: {}, groups: [
      group, { ...group, id: "disabled", disabled: true },
    ] },
    { agent: "claude-desktop", name: "Claude", connected: true, customized: true, unavailable: {}, groups: [
      { ...group, name: "桌面审查" },
    ] },
  ];
  assert.deepEqual(dynamicGroupTargets(data, ["claude-desktop-local"]), [
    { value: "group/review", label: "桌面审查 (group/review)" },
  ]);
  assert.deepEqual(dynamicGroupTargets(data, []), [
    { value: "group/review", label: "Codex · 代码审查 / Claude · 桌面审查 (group/review)" },
  ]);
  assert.deepEqual(dynamicGroupTargets(data, ["grok"]), [
    { value: "group/daily", label: "Daily (group/daily)" },
  ]);
});

test("跨 Agent 共享只使用目标视图，不带入源端的供应商权限或专属组", () => {
  const data = payload();
  const shared = { ...data.groups[0], id: "team", name: "Team", sharedWith: ["claude"] };
  const own = { ...data.groups[0], id: "mine", name: "Mine" };
  data.gateway.bindings.claude = { ...blankBinding(), poolExclude: ["deepseek"] };
  data.agentGroups = [
    { agent: "codex", name: "Codex", connected: true, customized: true, groups: [shared, own], sharedFrom: {}, unavailable: {} },
    { agent: "claude", name: "Claude", connected: true, customized: false, groups: [...data.groups, shared], sharedFrom: { team: "codex" }, unavailable: { "deepseek/deepseek-v4-flash": "未接入该 Agent" } },
  ];
  const editor = payloadForGroupEditor(data, "claude")!;
  assert.deepEqual(editor.groups.map((group) => group.id), ["daily", "team"]);
  assert.deepEqual(editor.pool.map((entry) => entry.id), ["glm", "bare"]);
  assert.deepEqual(groupsForAgent(data, "grok").map((group) => group.id), ["daily"]);
  assert.equal(shared.members.length, 2);
});

test("共享模型组校验区分已共享的自身、同名专属组和旧版同 ID 副本", () => {
  const daily = payload().groups[0];
  const views: AgentGroupsView[] = [
    { agent: "codex", name: "Codex", connected: true, customized: true, groups: [daily], sharedFrom: {}, unavailable: {} },
    { agent: "claude", name: "Claude", connected: true, customized: false, groups: [daily], sharedFrom: {}, unavailable: {} },
  ];
  assert.equal(groupShareConflict(views, "codex", "daily", "New name", ["claude"])?.agent, "Claude");
  assert.equal(groupShareConflict(views, "codex", "", " DAILY ", ["claude"])?.agent, "Codex");
  assert.equal(groupShareConflict(views, "codex", "daily", "Daily", []), undefined);
  views[1].sharedFrom = { daily: "codex" };
  views[1].groups = [{ ...daily, sharedWith: ["claude"] }, { ...daily, id: "solo", name: "Solo" }];
  assert.equal(groupShareConflict(views, "codex", "daily", "Daily", ["claude"]), undefined);
  assert.equal(groupShareConflict(views, "codex", "daily", " solo ", ["claude"])?.agent, "Claude");
  assert.equal(groupShareConflict(views, "claude", "solo", "DAILY", [])?.agent, "Claude");
});

test("校验：池里要有能用的供应商，模型要能路由，窗口格式正确", () => {
  const data = payload();
  const base = draftFromBinding(undefined);
  assert.equal(validateDraft(base, data), null, "不填模型时用池里第一个模型");
  assert.equal(validateDraft({ ...base, model: "glm-5.3" }, data), null);
  assert.equal(validateDraft({ ...base, model: "group/daily" }, data), null);
  assert.equal(validateDraft({ ...base, model: "deepseek/deepseek-v5" }, data), null);
  assert.equal(validateDraft({ ...base, model: "nope" }, data), "共享供应商里没有这个模型");
  assert.equal(validateDraft({ ...base, poolExclude: ["deepseek", "glm", "bare"] }, data), "共享供应商是空的，先在「共享供应商」里添加供应商");
  assert.equal(validateDraft({ ...base, contextWindow: "12" }, data), "上下文窗口格式不对，例如 200000、200k 或 1M");
});

test("保留已停用的绑定组时，让后端按新的共享供应商验证回退模型", () => {
  const data = payload();
  data.groups[0].disabled = true;
  const draft = { ...draftFromBinding(undefined), model: "group/daily", poolExclude: ["deepseek"] };
  assert.equal(modelRoutable(data, "deepseek-v4-pro", draft.poolExclude), false, "旧回退模型不在新池里");
  assert.equal(modelRoutable(data, "glm-5.3", draft.poolExclude), true, "新池仍有可用模型");
  assert.equal(validateDraft(draft, data, "group/daily"), null);
  assert.equal(validateDraft(draft, data), "共享供应商里没有这个模型", "新绑定不能选择停用组");
  assert.equal(validateDraft(draft, data, "group/other"), "共享供应商里没有这个模型", "更换成停用组不能绕过校验");
  assert.equal(validateDraft({ ...draft, poolExclude: ["deepseek", "glm", "bare"] }, data, "group/daily"), "共享供应商是空的，先在「共享供应商」里添加供应商");
  assert.equal(validateDraft({ ...draft, contextWindow: "12" }, data, "group/daily"), "上下文窗口格式不对，例如 200000、200k 或 1M");
});

test("保留不可用的默认供应商时允许修改详情，新选择仍需验证", () => {
  const data = payload();
  const selection = { providerId: "deepseek", upstreamModel: "deepseek-v4-pro", providerSource: "" };
  const draft = { ...draftFromBinding(undefined), model: "deepseek/deepseek-v4-pro" };
  data.pool[0].enabled = false;
  assert.equal(validateDraft(draft, data, draft.model, selection), null);
  assert.equal(validateDraft(draft, data), "共享供应商里没有这个模型");
  assert.equal(validateDraft({ ...draft, model: "missing/model" }, data, draft.model, selection), "共享供应商里没有这个模型");
  assert.equal(validateDraft({ ...draft, poolExclude: ["glm", "bare"] }, data, draft.model, selection), "共享供应商是空的，先在「共享供应商」里添加供应商");
  data.pool[0].enabled = true;
  assert.equal(validateDraft({ ...draft, poolExclude: ["deepseek"] }, data, draft.model, selection), null);
});

test("模型选择器：每个供应商一组，路由组作为 group/ 模型在后；未知输入给出 <供应商>/<模型>", () => {
  const all = pickerSections(payload(), "", initials);
  assert.deepEqual(all.map((section) => section.key), ["provider:deepseek", "provider:glm", "group"]);
  assert.deepEqual(all[0].items.map((item) => item.model), ["deepseek-v4-pro", "deepseek-v4-flash"]);
  assert.deepEqual(all[2].items[0], { model: "group/daily", label: "Daily", sub: "group/Daily", avatar: "DA" });
  assert.deepEqual(pickerSections(payload(), "flash", initials)[0].items.map((item) => item.model), ["deepseek-v4-flash"]);
  assert.deepEqual(pickerSections(payload(), "kimi-k3", initials), []);
  assert.equal(pickerSections(payload(), "deepseek-v4-pro", initials).some((section) => section.key === "custom"), false);
  // 编辑路由组时不能选它自己；挑选排除的供应商不出现。
  assert.equal(pickerSections(payload(), "", initials, [], "daily").some((section) => section.key === "group"), false);
  assert.deepEqual(pickerSections(payload(), "", initials, ["deepseek"]).map((section) => section.key), ["provider:glm", "group"]);
});

test("默认模型选择保留供应商身份，旧裸名与共享选择器保留原样", () => {
  const data = payload();
  const item = pickerSections(data, "", initials)[0].items[0];
  assert.equal(item.model, "deepseek-v4-pro");
  assert.equal(item.providerModel, "deepseek/deepseek-v4-pro");
  const saved = bindingFromDraft({ ...draftFromBinding(undefined), model: item.providerModel! }, undefined);
  data.pool[1].models.push("deepseek-v4-pro");
  assert.equal(saved.model, "deepseek/deepseek-v4-pro");
  assert.deepEqual(modelDisplay(data, saved.model), { title: "DeepSeek-V4-Pro", sub: "DeepSeek", group: false });
  assert.equal(modelDisplay(data, "deepseek-v4-pro").auto, true);
  assert.equal(draftFromBinding({ ...blankBinding(), model: "deepseek-v4-pro" }).model, "deepseek-v4-pro");
});

test("原生 ID 只列出已分配模型的账号，并在 Codex 默认模型中保留裸名与前缀入口", () => {
  const data = payload();
  const model = "gpt-6.3-astra";
  data.gateway.autoModels = false;
  data.pool[0].models = [model, "tts-1"];
  data.pool[0].nonNativeModels = ["tts-1"];
  data.pool[1].models = [model.toUpperCase()];
  data.pool[1].account = "chatgpt";
  data.pool[1].credentials = [
    { id: "official", kind: "account", label: "First", plan: "", settings: { models: ["gpt-6.2-sol"] } },
    { id: "second", kind: "account", label: "Second", plan: "", settings: { models: [model] } },
    { id: "third", kind: "account", label: "Third", plan: "", settings: { disabled: true } },
  ];
  const options = nativeModelOptions(data.pool, []);
  assert.deepEqual([...options.keys()], [model]);
  assert.deepEqual(options.get(model)?.targets.map((target) => target.credentialId), [undefined, "second"]);
  assert.equal(nativeModelOptions(data.pool, ["glm"]).get(model)?.targets.length, 1);
  const choice = { providerId: "glm", providerSource: "", credentialId: "second", upstreamModel: model };
  data.gateway.bindings.codex = { ...blankBinding(), nativeModelDefaults: { [model]: choice } };
  const codex = payloadForAgent(data, "codex")!;
  const items = pickerSections(codex, "astra", initials).flatMap((section) => section.items);
  assert.deepEqual(items.map((item) => item.model.toLowerCase()), [`deepseek/${model}`, `glm/${model}`, model]);
  assert.equal(items[2].providerModel, undefined);
  assert.equal(bindingFromDraft({ ...draftFromBinding(undefined), model }, undefined, items[2]).defaultModelSelection, null);
  assert.equal(modelDisplay(codex, model).sub, "Second");
  assert.equal(modelDisplay(payloadForAgent(data, "claude"), model).auto, true);
  assert.equal(modelDisplay(payloadForGroupEditor(data, "codex"), model).auto, true);
  assert.equal(nativeModelTarget(data, choice, ["glm"]), undefined);
  assert.equal(nativeModelTarget(data, { ...choice, providerRemoved: true }, []), undefined);
  data.agents = [{ agent: "codex", models: [`deepseek/${model}`] } as GatewayAgentView];
  assert.equal(nativeModelTarget(data, choice, []), undefined);
  assert.equal(modelDisplay(payloadForAgent({ ...data }, "codex"), model).issue, "unavailable");
});

test("明确选择的供应商模型保存来源，冲突时不显示成其他供应商", () => {
  const data = payload();
  data.pool[0].source = "preset:deepseek";
  const item = pickerSections(data, "", initials)[0].items[0];
  assert.deepEqual(item.defaultModelSelection, {
    providerId: "deepseek",
    upstreamModel: "deepseek-v4-pro",
    providerSource: "preset:deepseek",
  });
  const draft = { ...draftFromBinding(undefined), model: item.providerModel! };
  const saved = bindingFromDraft(draft, undefined, item);
  assert.deepEqual(saved.defaultModelSelection, item.defaultModelSelection);
  data.pool[1].models.push(saved.model);
  const view = modelDisplay(data, saved.model, [], saved.defaultModelSelection);
  assert.equal(view.title, "DeepSeek-V4-Pro");
  assert.equal(view.sub, "DeepSeek");
  assert.equal(view.issue, "conflict");
  assert.equal(modelDisplay(data, saved.model).sub, "GLM", "旧绑定继续按完整原生名称显示");
  assert.equal(bindingFromDraft({ ...draftFromBinding(saved), model: "group/daily" }, saved).defaultModelSelection, null);
  const removed = { ...saved.defaultModelSelection!, providerRemoved: true };
  assert.equal(modelDisplay(data, saved.model, [], removed).issue, "unavailable", "同 ID 供应商重建后仍需重新选择");
  assert.deepEqual(bindingFromDraft(draft, saved, item).defaultModelSelection, item.defaultModelSelection, "重新选择后恢复有效状态");
});

test("完整含斜杠的模型名优先于供应商前缀", () => {
  const data = payload();
  data.pool[1].models.push("deepseek/deepseek-v4-pro");
  assert.equal(qualifiedProvider(data, "deepseek/deepseek-v4-pro"), null);
  assert.equal(modelDisplay(data, "deepseek/deepseek-v4-pro").sub, "GLM");
  assert.equal(qualifiedProvider(data, "DEEPSEEK/DEEPSEEK-V4-PRO"), null);
  assert.equal(qualifiedProvider(data, "deepseek/deepseek-v4-pro", ["glm"])?.entry.id, "deepseek");
  data.pool[1].enabled = false;
  assert.equal(qualifiedProvider(data, "DEEPSEEK/deepseek-v4-pro")?.entry.id, "deepseek");
  assert.equal(qualifiedProvider(data, "group/daily"), null);
});

test("已保存的限定模型带窗口后缀时，显示仍识别供应商可用状态", () => {
  const data = payload();
  data.pool[1].source = "preset:glm";
  const selection = { providerId: "glm", upstreamModel: "vendor/new[1M]", providerSource: "preset:glm" };
  data.pool[1].enabled = false;
  assert.equal(modelDisplay(data, "glm/vendor/new[1M]", [], selection).issue, "unavailable");
});

test("供应商 ID 与模型组前缀同名时显示冲突，不把供应商选择当停用组", () => {
  const data = payload();
  data.groups[0].disabled = true;
  data.pool.push({ ...data.pool[0], id: "GROUP", name: "Group provider", source: "extension:group" });
  const selection = { providerId: "GROUP", upstreamModel: "daily", providerSource: "extension:group" };
  assert.equal(disabledGroup(data, "GROUP/daily", selection), undefined);
  assert.equal(disabledGroup(data, "GROUP/daily[1M]", selection), undefined);
  assert.equal(disabledGroup(data, "GROUP/daily")?.id, "daily");
  assert.equal(disabledGroup(data, "GROUP/daily", { ...selection, upstreamModel: "other" })?.id, "daily");
  assert.equal(modelDisplay(data, "GROUP/daily", [], selection).issue, "conflict");
  assert.equal(modelDisplay(data, "GROUP/daily[1M]", [], selection).issue, "conflict");
});

test("停用组退出选择器、释放隐藏成员，重新启用后恢复；同名上游仍可按供应商选择", () => {
  const data = payload();
  data.groups[0].hideMembers = true;
  assert.ok(unlistedModels(data).has("glm-5.3"));
  data.groups[0].disabled = true;
  assert.equal(disabledGroup(data, " GROUP/DAILY[ 1M ] ")?.id, "daily");
  assert.equal(modelRoutable(data, "GROUP/DAILY[ 1M ]"), false);
  assert.ok(!agentModels(data).includes("group/daily"));
  assert.ok(!unlistedModels(data).has("glm-5.3"));
  assert.ok(!pickerSections(data, "", initials).some((section) => section.key === "group"));
  assert.ok(!pickerSections(data, "group/daily", initials).some((section) => section.key === "custom"));

  data.pool[0].models.push("group/daily");
  assert.ok(agentModels(data).includes("deepseek/group/daily"));
  assert.ok(pickerSections(data, "", initials).flatMap((section) => section.items)
    .some((item) => item.model === "deepseek/group/daily"));
  data.groups[0].disabled = false;
  assert.ok(agentModels(data).includes("group/daily"));
  assert.ok(unlistedModels(data).has("glm-5.3"));
  assert.ok(pickerSections(data, "", initials).some((section) => section.key === "group"));
});

test("关闭自动组后不再列出自动组入口，同名供应商模型仍可选择", () => {
  const data = payload();
  data.pool[1].models.push("deepseek-v4-pro");
  data.autoGroups = [{
    id: "auto:deepseek-v4-pro", name: "deepseek-v4-pro", mode: "inOrder",
    members: [{ model: "deepseek/deepseek-v4-pro", weight: 1 }, { model: "glm/deepseek-v4-pro", weight: 1 }],
    hidden: false, customized: false,
  }];
  assert.ok(pickerSections(data, "", initials).some((section) => section.key === "auto"));
  data.autoGroups[0].hidden = true;
  assert.ok(!pickerSections(data, "", initials).some((section) => section.key === "auto"));
  assert.ok(agentModels(data).includes("deepseek-v4-pro"));
  assert.ok(pickerSections(data, "", initials).flatMap((section) => section.items)
    .some((item) => item.model === "deepseek/deepseek-v4-pro"));
  data.autoGroups[0].hidden = false;
  assert.ok(pickerSections(data, "", initials).some((section) => section.key === "auto"));
});

test("模型显示：模型名 + 提供它的供应商；<供应商>/<模型> 拆开；路由组显示组名", () => {
  assert.deepEqual(modelDisplay(payload(), ""), { title: "DeepSeek-V4-Pro", sub: "DeepSeek", group: false });
  assert.deepEqual(modelDisplay(payload(), "glm-5.3"), { title: "GLM-5.3", sub: "GLM", group: false });
  assert.deepEqual(modelDisplay(payload(), "deepseek/deepseek-v4-flash"), { title: "DeepSeek-V4-Flash", sub: "DeepSeek", group: false });
  assert.deepEqual(modelDisplay(payload(), "group/daily"), { title: "Daily", sub: "group/Daily", group: true });
  assert.equal(memberLabel(payload(), "deepseek/deepseek-v4-flash"), "DeepSeek · DeepSeek-V4-Flash");
  assert.equal(memberLabel(payload(), "group/daily"), "Daily");
  assert.equal(groupModelId("daily"), "group/daily");
  assert.equal(slugify(" 系统 默认 "), "系统-默认");
});

test("模型组改名：显示与选择器副标签跟随当前名称，路由 ID 保持不变", () => {
  const data = payload();
  data.groups[0].id = "聚合供应商-1";
  data.groups[0].name = "6.1 Sol";
  const model = "group/聚合供应商-1";
  assert.deepEqual(modelDisplay(data, model), { title: "6.1 Sol", sub: "group/6.1 Sol", group: true });
  const item = pickerSections(data, "6.1 Sol", initials).find((section) => section.key === "group")?.items[0];
  assert.deepEqual(item, { model, label: "6.1 Sol", sub: "group/6.1 Sol", avatar: "6." });
  assert.ok(agentModels(data).includes(model));
  assert.equal(memberLabel(data, model), "6.1 Sol");
  data.groups[0].name = "工作模型";
  assert.deepEqual(modelDisplay(data, model), { title: "工作模型", sub: "group/工作模型", group: true });
  assert.equal(pickerSections(data, "工作模型", initials).find((section) => section.key === "group")?.items[0].model, model);
});

test("多个组连续改名及复用旧名：显示按稳定 ID 解析，历史记录不被改写", () => {
  const data = withActivity();
  data.groups.push({ ...data.groups[0], id: "second", name: "Second" });
  const record = data.activity!.agents[0].last!;
  record.requestedModel = "group/daily";
  const before = JSON.stringify(record);
  for (const names of [["First renamed", "Second renamed"], ["Second", "First renamed"], ["相同名称", "相同名称"]]) {
    data.groups.forEach((group, index) => { group.name = names[index]; });
    data.groups.forEach((group, index) => {
      const id = groupModelId(group.id);
      assert.equal(groupDisplayName(data, id), names[index]);
      assert.equal(groupDisplayName(data, id.toUpperCase()), names[index]);
      assert.equal(modelDisplay(data, id).title, names[index]);
      assert.equal(memberLabel(data, id), names[index]);
      const item = pickerSections(data, "", initials).find((section) => section.key === "group")!.items.find((item) => item.model === id)!;
      assert.equal(item.label, names[index]);
      assert.equal(item.sub, `group/${names[index]}`);
    });
    const narrative = routeNarrative("claude", record, data);
    assert.equal(narrative[0].args[1], names[0]);
    assert.equal(narrative[0].args[2], names[0]);
    assert.equal(JSON.stringify(record), before);
  }
  assert.equal(groupDisplayName(data, "deepseek-v4-pro"), undefined);
  assert.equal(groupDisplayName(data, "group/deleted"), undefined);
  assert.equal(groupDisplayName(null, "group/daily"), undefined);
});

test("模型名显示成正式写法，只影响显示", () => {
  assert.equal(prettyModelName("gpt-6.1-sol"), "GPT-6.1-Sol");
  assert.equal(prettyModelName("kimi-k2-turbo"), "Kimi-K2-Turbo");
  assert.equal(prettyModelName("qwen3-235b-a22b"), "Qwen3-235B-A22B");
  assert.equal(prettyModelName("o3-mini"), "o3-Mini");
  assert.equal(prettyModelName("anthropic/claude-sonnet-5[1M]"), "anthropic/Claude-Sonnet-5[1M]");
  assert.equal(prettyModelName("MiniMax-M2"), "MiniMax-M2", "本来就带大写的原样保留");
});

function withActivity(): GatewayPayload {
  const data = payload();
  data.gateway.bindings = {
    claude: { ...blankBinding(), enabled: true },
    grok: { ...blankBinding(), enabled: true },
  };
  data.agents = [
    { agent: "claude", name: "Claude Code", enabled: true, baseUrl: "", defaultModel: "", models: [] },
    { agent: "grok", name: "Grok", enabled: false, baseUrl: "", defaultModel: "", models: [] },
  ];
  data.activity = {
    agents: [{
      agent: "claude",
      requests: 3,
      rerouted: 1,
      errors: 0,
      inFlight: [],
      last: {
        requestedModel: "claude-sonnet-5",
        model: "group/daily",
        groupId: "daily",
        planned: [{ relayId: "deepseek", relayName: "DeepSeek", model: "deepseek-v4-flash" }, { relayId: "glm", relayName: "GLM", model: "glm-5.3" }],
        steps: [
          { relayId: "deepseek", relayName: "DeepSeek", keyId: "key-1", model: "deepseek-v4-flash", outcome: "failed", failure: "rate_limited", status: 429, elapsedMs: 100 },
          { relayId: "glm", relayName: "GLM", keyId: "default", model: "glm-5.3", outcome: "answered", status: 200, elapsedMs: 900 },
        ],
        result: "answered",
        finishedAtMs: 1,
        elapsedMs: 1200,
      },
    }],
  };
  return data;
}

test("成员状态：正在回答 > 熔断 / Key 全部冷却 > 10 分钟内哪个 Agent 用过 > Key 数", () => {
  const data = withActivity();
  assert.deepEqual(memberStatus(data, "glm", 60_000), { state: "answered", text: "{0} 刚用过", args: ["Claude Code"] });
  assert.equal(memberStatus(data, "glm", 11 * 60_000).state, "idle", "超过 10 分钟不再显示，回到 Key 数");
  assert.deepEqual(memberStatus(data, "deepseek"), { state: "idle", text: "{0} 个 Key", args: [2] });
  data.health.keys = [{ relayId: "deepseek", keyId: "key-1", state: "cooling", remainingMs: 35_000, lastFailure: "rate_limited" }];
  assert.deepEqual(memberStatus(data, "deepseek"), { state: "idle", text: "{0} 个 Key · {1} 个冷却中", args: [2, 1] });
  data.health.keys = [{ relayId: "deepseek", keyId: "key-1", state: "disabled", remainingMs: null, lastFailure: "auth" }];
  assert.deepEqual(memberStatus(data, "deepseek"), { state: "idle", text: "{0} 个 Key · {1} 个已停用", args: [2, 1] });
  data.health.keys = [{ relayId: "deepseek", keyId: "key-1", state: "cooling", remainingMs: 35_000, lastFailure: "rate_limited" }];
  data.health.keys.push({ relayId: "deepseek", keyId: "key-2", state: "cooling", remainingMs: 20_000, lastFailure: "rate_limited" });
  assert.deepEqual(memberStatus(data, "deepseek"), { state: "cooling", text: "被限流 · {0} 后恢复", args: ["20s"] });
  data.health.providers = [{ relayId: "glm", breakerOpen: true, remainingMs: 60_000, consecutiveErrors: 3 }];
  assert.equal(memberStatus(data, "glm").state, "cooling");
  data.activity!.agents[0].inFlight = ["glm"];
  assert.deepEqual(memberStatus(data, "glm"), { state: "busy", text: "正在回答…", args: [] });
  assert.deepEqual(memberStatus(payload(), "bare"), { state: "idle", text: "{0} 个 Key", args: [1] });
});

test("「模型」页矩阵：每个模型列出提供它的供应商，按池顺序；有备用的排前面，关掉的不算，标出排除它的 Agent", () => {
  const data = withActivity();
  assert.deepEqual(connectedAgents(data), ["claude"]);
  data.pool[2].models = ["glm-5.3", "GLM-5.3", "bare-1"];
  data.pool.push({ id: "off", name: "Off", baseUrl: "https://off.test/v1", protocol: "responses", official: false, models: ["glm-5.3"], keyCount: 1, enabled: false, source: "" });
  data.gateway.bindings.claude = { ...data.gateway.bindings.claude!, poolExclude: ["bare"] };
  const rows = modelDispatch(data);
  assert.deepEqual(rows.map((row) => row.model), ["glm-5.3", "deepseek-v4-pro", "deepseek-v4-flash", "bare-1"]);
  assert.deepEqual(rows[0].providers.map((provider) => provider.id), ["glm", "bare"], "大小写不同算同一个模型；关掉的供应商不在里面");
  assert.deepEqual(rows[0].providers[1].excludedBy, ["claude"]);
  assert.deepEqual(rows[0].providers[0].excludedBy, []);
});

test("按模型批量添加（#2823）：多家都有的模型每家一份固定写法，已在组里的标出来，追加时不重复", () => {
  const data = payload();
  data.pool[2].models = ["glm-5.3", "bare-1"];
  data.pool.push({ id: "off", name: "Off", baseUrl: "https://off.test/v1", protocol: "responses", official: false, models: ["glm-5.3"], keyCount: 1, enabled: false, source: "" });
  // 组里已有：deepseek 的固定写法，以及当时只有一家时加的裸名 bare-1。
  const members = [{ model: "deepseek/deepseek-v4-flash", weight: 3 }, { model: "bare-1", weight: 1 }];
  const rows = batchMemberRows(data, members);
  const row = (model: string) => rows.find((item) => item.model === model)!;
  assert.deepEqual(
    row("glm-5.3").candidates.map((candidate) => [candidate.providerId, candidate.member, candidate.added]),
    [["glm", "glm/glm-5.3", false], ["bare", "bare/glm-5.3", false]],
    "多家都有：写成 <供应商 id>/<模型>；关掉的供应商不列",
  );
  assert.deepEqual(
    row("deepseek-v4-pro").candidates.map((candidate) => [candidate.member, candidate.added]),
    [["deepseek-v4-pro", false]],
    "只有一家：用裸名，与模型选择器一致",
  );
  assert.equal(row("deepseek-v4-flash").candidates[0].added, true, "固定写法指向这一家");
  assert.equal(row("bare-1").candidates[0].added, true, "只有一家的裸名也算已在组里");

  const next = appendGroupMembers(members, ["glm/glm-5.3", "BARE-1", "bare/glm-5.3", "glm/glm-5.3"]);
  assert.deepEqual(next, [
    { model: "deepseek/deepseek-v4-flash", weight: 3 },
    { model: "bare-1", weight: 1 },
    { model: "glm/glm-5.3", weight: 1 },
    { model: "bare/glm-5.3", weight: 1 },
  ]);
  assert.equal(members.length, 2, "不改原数组");
  assert.deepEqual(batchMemberRows(null, []), []);
});

test("上一个请求的路由说明：先列计划，再逐个尝试，最后谁回答", () => {
  const data = withActivity();
  const lines = routeNarrative("claude", data.activity!.agents[0].last!, data);
  assert.deepEqual(lines.map((line) => line.tone), ["muted", "step", "step", "ok"]);
  assert.deepEqual(lines[0].args, ["Claude Code", "claude-sonnet-5", "Daily", "DeepSeek/deepseek-v4-flash, GLM/glm-5.3"]);
  // 失败原因是界面文案，标成 { zh } 交给界面翻译；供应商名、Key id 原样显示。
  assert.deepEqual(lines[2].args, ["DeepSeek", "key-1", { zh: "被限流" }, " · HTTP 429"]);
  assert.deepEqual(lines[3].args, ["GLM", "glm-5.3", "1.2 s"]);
});

test("调度表的状态按模型：「刚用过」只标在真正被请求的模型上，冷却按整家供应商", () => {
  const data = withActivity();
  data.pool[1].models = ["glm-5.3", "glm-5.3-air"];
  assert.deepEqual(dispatchStatus(data, "glm", "GLM-5.3", 60_000), { state: "answered", text: "{0} 刚用过", args: ["Claude Code"] });
  assert.equal(dispatchStatus(data, "glm", "glm-5.3-air", 60_000), null, "同一家的其它模型不标");
  assert.equal(dispatchStatus(data, "glm", "glm-5.3", 11 * 60_000), null, "超过 10 分钟不标");
  data.health.providers = [{ relayId: "glm", breakerOpen: true, remainingMs: 30_000 } as GatewayPayload["health"]["providers"][number]];
  assert.equal(dispatchStatus(data, "glm", "glm-5.3-air", 60_000)?.state, "cooling");
});

test("冷却剩余时间显示", () => {
  assert.equal(formatRemaining(0), "");
  assert.equal(formatRemaining(1500), "2s");
  assert.equal(formatRemaining(90_000), "2m");
  assert.equal(formatRemaining(3_900_000), "1h5m");
});

test("内置预设：厂商在前、中转其次、本机最后；来源或地址相同的标记为已添加", () => {
  const presets = gatewayPresets();
  const sections = presets.map((preset) => preset.section);
  assert.equal(sections.indexOf("relay") > sections.lastIndexOf("vendor"), true);
  assert.equal(sections.indexOf("local") > sections.lastIndexOf("relay"), true);
  const anthropic = presets.find((preset) => preset.key === "anthropic")!;
  assert.equal(anthropic.protocol, "anthropicMessages");
  const deepseek = presets.find((preset) => preset.key === "deepseek")!;
  assert.equal(deepseek.section, "vendor");
  assert.equal(presetAdded(payload(), deepseek), true, "末尾斜杠和大小写不影响判断");
  assert.equal(presetAdded(payload(), anthropic), false);
  const data = payload();
  data.pool[2].source = "preset:anthropic";
  assert.equal(presetAdded(data, anthropic), true, "按来源判断");
  assert.equal(new Set(presets.map((preset) => preset.key)).size, presets.length, "预设 key 不重复");
  assert.equal(presetHost("https://api.deepseek.com/"), "api.deepseek.com");
  assert.equal(presetHost("http://127.0.0.1:11434/v1"), "localhost:11434");
});

test("供应商表单：多 Key 每行一个；本机服务预填 Key；编辑时 Key 可以留空", () => {
  const ollama = gatewayPresets().find((preset) => preset.key === "ollama")!;
  const draft = providerDraftFromPreset(ollama);
  assert.equal(draft.keys, "ollama");
  assert.equal(validateProviderDraft(draft), "至少填一个模型");
  assert.equal(validateProviderDraft({ ...draft, model: "qwen3" }), null);
  assert.equal(validateProviderDraft({ ...draft, model: "qwen3", baseUrl: "api.x" }), "地址要以 http:// 或 https:// 开头");
  assert.equal(validateProviderDraft({ ...draft, model: "qwen3", keys: " " }), "请填写 API Key");
  assert.equal(validateProviderDraft(providerDraftFromPreset(null)), "请填写名称");
  const editing = providerDraftFromEntry(payload().pool[0]);
  assert.equal(editing.keys, "", "编辑时不回显 Key");
  assert.equal(validateProviderDraft(editing, true), null);
  assert.deepEqual(providerInput({ ...editing, keys: " sk-a \n\nsk-b ", modelList: "a\na, b" }), {
    name: "DeepSeek",
    baseUrl: "https://api.deepseek.com/",
    protocol: "chatCompletions",
    keys: ["sk-a", "sk-b"],
    model: "deepseek-v4-pro",
    modelList: "a\nb",
    price: null,
    modelPrices: null,
    proxy: "",
    stripImageGenerationTool: false,
    stripResponsesImageDetail: false,
    stripResponsesOutputEncryptedContent: false,
    imageCompress: false,
    zstdRequestCompression: false,
    disableToolSearch: false,
    localCompactionPromptAtEnd: false,
    multiAgent: "",
    compactionModel: "",
    maxOutputTokens: 0,
    customHeaders: [],
  });
  // #228：「移除托管生图工具」从池条目读回、原样提交。
  assert.equal(providerDraftFromEntry({ ...payload().pool[0], stripImageGenerationTool: true }).stripImageGenerationTool, true);
  assert.equal(providerInput({ ...editing, stripImageGenerationTool: true }).stripImageGenerationTool, true);
  assert.equal(providerDraftFromEntry({ ...payload().pool[0], stripResponsesImageDetail: true }).stripResponsesImageDetail, true);
  assert.equal(providerInput({ ...editing, stripResponsesImageDetail: true }).stripResponsesImageDetail, true);
  // 严格 Responses 上游：额外 include 项的开关也能读回、原样提交。
  assert.equal(providerDraftFromEntry({ ...payload().pool[0], stripResponsesOutputEncryptedContent: true }).stripResponsesOutputEncryptedContent, true);
  assert.equal(providerInput({ ...editing, stripResponsesOutputEncryptedContent: true }).stripResponsesOutputEncryptedContent, true);
  assert.equal(providerInput({ ...editing, stripResponsesOutputEncryptedContent: false }).stripResponsesOutputEncryptedContent, false);
  // 大图压缩开关也能从池条目读回、原样提交。
  assert.equal(providerDraftFromEntry({ ...payload().pool[0], imageCompress: true }).imageCompress, true);
  assert.equal(providerInput({ ...editing, imageCompress: true }).imageCompress, true);
  assert.equal(providerInput({ ...editing, imageCompress: false }).imageCompress, false);
  const smart = providerDraftFromEntry({ ...payload().pool[0], protocol: "responses", imageCompress: "history" });
  assert.equal(providerInput(smart).imageCompress, "history");
  assert.equal(providerInput({ ...smart, protocol: "chatCompletions" }).imageCompress, false);
  // #3578：上游 Zstd 请求体压缩开关从池条目读回、原样提交。
  assert.equal(providerDraftFromEntry({ ...payload().pool[0], zstdRequestCompression: true }).zstdRequestCompression, true);
  assert.equal(providerInput({ ...editing, zstdRequestCompression: true }).zstdRequestCompression, true);
  assert.equal(providerInput({ ...editing, zstdRequestCompression: false }).zstdRequestCompression, false);
  // #3575：供应商专属压缩模型从池条目读回、去空白提交。
  assert.equal(providerDraftFromEntry({ ...payload().pool[0], compactionModel: " gpt-5-mini " }).compactionModel, "gpt-5-mini");
  assert.equal(providerInput({ ...editing, compactionModel: " self " }).compactionModel, "self");
  // #2868：「不发送 tool_search」从池条目读回、原样提交。
  assert.equal(providerDraftFromEntry({ ...payload().pool[0], disableToolSearch: true }).disableToolSearch, true);
  assert.equal(providerInput({ ...editing, disableToolSearch: true }).disableToolSearch, true);
  assert.equal(providerDraftFromEntry(payload().pool[0]).localCompactionPromptAtEnd, false);
  const reuse = providerDraftFromEntry({ ...payload().pool[0], localCompactionPromptAtEnd: true });
  assert.equal(providerInput(reuse).localCompactionPromptAtEnd, true);
  assert.equal(providerInput({ ...reuse, localCompactionPromptAtEnd: false }).localCompactionPromptAtEnd, false);
  // #3486：Multi Agent 协议从池条目读回、原样提交。
  assert.equal(providerDraftFromEntry({ ...payload().pool[0], multiAgent: "v1" }).multiAgent, "v1");
  assert.equal(providerInput({ ...editing, multiAgent: "v1" }).multiAgent, "v1");
  assert.equal(providerInput({ ...editing, multiAgent: "invalid" }).multiAgent, "");
  assert.equal(validateProviderDraft({ ...editing, proxy: "127.0.0.1:7890" }, true), "代理地址要写成 http://主机:端口（也支持 https://、SOCKS4/4A 与 SOCKS5/5H）");
  for (const scheme of ["http", "https", "socks4", "socks4a", "socks5", "socks5h"]) {
    assert.equal(validateProviderDraft({ ...editing, proxy: `${scheme}://127.0.0.1:1080` }, true), null);
  }
  const managed = providerDraftFromEntry({ ...payload().pool[0], proxy: "direct", effectiveProxy: "https://b.test", proxyProfileId: "b" });
  assert.equal(managed.proxy, "direct");
  assert.deepEqual(providerInput({ ...editing, priceInput: "2", priceCached: "0.5", priceOutput: "abc" }).price, { currency: "CNY", input: 2, cachedInput: 0.5, output: 0 });
});

test("供应商表单：自定义请求头读回、敏感头不回显，没改就沿用（#3075）", () => {
  const entry = {
    ...payload().pool[0],
    customHeaders: [
      { key: "X-Tenant", value: "acme", masked: null },
      { key: "X-Relay-Key", value: "", masked: "relay-…cdef" },
    ],
  };
  const draft = providerDraftFromEntry(entry);
  assert.deepEqual(draft.customHeaders, [
    { key: "X-Tenant", value: "acme" },
    { key: "X-Relay-Key", value: "", masked: "relay-…cdef", savedKey: "X-Relay-Key" },
  ]);
  // 没改：敏感头回传 keep，不带值。
  assert.deepEqual(providerInput(draft).customHeaders, [
    { key: "X-Tenant", value: "acme", keep: false },
    { key: "X-Relay-Key", value: "", keep: true },
  ]);
  // 重新填了值：按新值保存。
  const rows = draft.customHeaders!.map((row) => (row.masked ? { ...row, value: " new-secret " } : row));
  assert.deepEqual(providerInput({ ...draft, customHeaders: rows }).customHeaders?.[1], { key: "X-Relay-Key", value: "new-secret", keep: false });
  // 改了敏感头的名字又没填值：要求重填；传输头照直连模式的规则拒绝。
  const renamed = draft.customHeaders!.map((row) => (row.masked ? { ...row, key: "X-Other-Key" } : row));
  assert.match(validateProviderDraft({ ...draft, customHeaders: renamed }, true) ?? "", /X-Other-Key/);
  assert.match(validateProviderDraft({ ...draft, customHeaders: [{ key: "Host", value: "evil" }] }, true) ?? "", /Host/);
  assert.equal(validateProviderDraft(draft, true), null);
  // 新添加时没碰请求头就不带这个字段（后端按空处理）。
  assert.equal("customHeaders" in providerInput(providerDraftFromPreset(null)), false);
});

test("额度：后端标志优先，OpenCode Go / Command Code 首次查询前就显示；旧后端按账号类型（#3084）", () => {
  const base = payload().pool[0];
  assert.equal(quotaSupported({ ...base, quotaApi: true }), true);
  assert.equal(quotaSupported({ ...base, quotaApi: false, account: "" }), false);
  // 旧版后端没有标志：只有订阅账号算。
  assert.equal(quotaSupported({ ...base, account: "copilot" }), true);
  assert.equal(quotaSupported({ ...base, account: "chatgpt-api" }), false);
  assert.equal(quotaSupported({ ...base, account: "" }), false);
  const pool = [
    { ...base, id: "go", quotaApi: true },
    { ...base, id: "off", quotaApi: true, enabled: false },
    { ...base, id: "plain", quotaApi: false },
  ];
  assert.deepEqual(quotaEntries(pool).map((entry) => entry.id), ["go"]);
  assert.deepEqual(quotaEntries(undefined), []);
});

test("网关页接入导航，命令已注册", () => {
  assert.match(app, /id: "gateway"/);
  // 网关各页签由侧栏直接选中：路由 → 页签一一对应，页内不再显示标签条。
  assert.match(app, /gatewayTabByRoute\[route\] \? \(\s*<GatewayPage[\s\S]*?tab=\{gatewayTabByRoute\[route\]\}/);
  // 网关的「会话」已并进全局管理的「会话」页（sessions 路由），这里不再有单独的 gatewaySessions。
  for (const [route, tab] of [["gateway", "agents"], ["gatewayProviders", "providers"], ["gatewayRouting", "routing"], ["gatewayUsage", "usage"], ["gatewaySettings", "gateway"]]) {
    assert.match(app, new RegExp(`${route}: "${tab}"`));
  }
  for (const command of [
    "load_gateway",
    "start_configured_helper",
    "save_gateway_binding",
    "disable_gateway_binding",
    "rotate_gateway_token",
    "save_gateway_options",
    "reset_gateway_key_health",
    "reset_all_gateway_key_health",
    "set_gateway_key_temporarily_disabled",
    "create_gateway_provider",
    "update_gateway_provider",
    "add_gateway_provider_key",
    "replace_gateway_provider_key",
    "delete_gateway_provider_key",
    "delete_gateway_provider",
    "set_gateway_provider_enabled",
    "reorder_gateway_providers",
    "import_gateway_providers",
    "save_gateway_group",
    "save_gateway_group_settings",
    "save_gateway_auto_group_settings",
    "reorder_gateway_group_members",
    "reorder_gateway_auto_group_members",
    "sync_gateway_auto_groups_to_provider_order",
    "set_gateway_group_enabled",
    "set_gateway_auto_group_enabled",
    "delete_gateway_group",
    "reveal_gateway_agent_config",
  ]) {
    assert.match(lib, new RegExp(`gateway_commands::${command},`));
  }
});

test("用量格式：token 缩写、货币、命中率、横轴标签", async () => {
  const { axisLabelIndexes, cacheHitRate, formatMoney, formatTokens, shortDate, uncachedInputTokens } = await import("./gateway-model.ts");
  assert.equal(formatTokens(940), "940");
  assert.equal(formatTokens(158_000), "158K");
  assert.equal(formatTokens(2_200_000), "2.2M");
  assert.equal(formatTokens(23_000_000), "23M");
  assert.equal(formatMoney(86.4, "CNY"), "¥86.40");
  assert.equal(formatMoney(23.75, "usd"), "$23.75");
  assert.equal(formatMoney(97_227_740.18, "USD"), "$97,227,740.18");
  assert.equal(cacheHitRate({ calls: 1, errors: 0, inputTokens: 100, outputTokens: 0, cachedTokens: 88, reasoningTokens: 0 }), 0.88);
  assert.equal(cacheHitRate({
    calls: 3, errors: 0, inputTokens: 300, outputTokens: 0, cachedTokens: 80,
    cachedTokensKnownCalls: 2, cachedTokensKnownInputTokens: 100, reasoningTokens: 0,
  }), 0.8);
  assert.equal(cacheHitRate({
    calls: 2, errors: 0, inputTokens: 200, outputTokens: 0, cachedTokens: 300,
    cachedTokensKnownCalls: 2, cachedTokensKnownInputTokens: 100, reasoningTokens: 0,
  }), 1, "异常历史数据也不能显示超过 100%");
  assert.equal(uncachedInputTokens({ calls: 1, errors: 0, inputTokens: 100, outputTokens: 0, cachedTokens: 80, cacheWriteTokens: 10, reasoningTokens: 0 }), 10);
  assert.equal(uncachedInputTokens({
    calls: 2, errors: 0, inputTokens: 200, outputTokens: 0, cachedTokens: 80,
    cacheWriteTokens: 10, cacheWriteKnownCalls: 1, reasoningTokens: 0,
  }), 120, "未知 cache write 不从未缓存输入中扣除");
  assert.equal(cacheHitRate({ calls: 1, errors: 0, inputTokens: 100, outputTokens: 0, cachedTokens: 0, cacheWriteTokens: 0, cachedTokensKnownCalls: 0, reasoningTokens: 0 }), null);
  assert.equal(cacheHitRate({ calls: 0, errors: 0, inputTokens: 0, outputTokens: 0, cachedTokens: 0, reasoningTokens: 0 }), null);
  assert.deepEqual(axisLabelIndexes(30, 7), [0, 5, 10, 15, 19, 24, 29]);
  assert.deepEqual(axisLabelIndexes(3, 7), [0, 1, 2]);
  assert.equal(shortDate("2026-09-01"), "9月1日");
  assert.equal(shortDate("2026-09-01", true), "Sep 1");
});

test("会话：合并排序、按 Agent 与关键词过滤；路径与相对时间", async () => {
  const { filterSessions, relativeTime, shortPath } = await import("./gateway-model.ts");
  const sessions = [
    { agent: "codex" as const, id: "c1", title: "修复登录", cwd: "/Users/me/app", updatedAtMs: 10 },
    { agent: "claude" as const, id: "k1", title: "重构网关", cwd: "/Users/me/gw", updatedAtMs: 30 },
    { agent: "grok" as const, id: "g1", title: "写测试", cwd: "/Users/me/app", updatedAtMs: 20 },
  ];
  assert.deepEqual(filterSessions(sessions, "all", "").map((session) => session.id), ["k1", "g1", "c1"]);
  assert.deepEqual(filterSessions(sessions, "grok", "").map((session) => session.id), ["g1"]);
  assert.deepEqual(filterSessions(sessions, "all", "app").map((session) => session.id), ["g1", "c1"]);
  assert.equal(shortPath("/Users/me/code/app"), "~/code/app");
  assert.equal(shortPath("/Users/me/a/b/c/d/e"), "…/d/e");
  // #3030：Windows 的 `\\?\` 长路径前缀不显示，反斜杠路径也能缩短。
  assert.equal(shortPath("\\\\?\\D:\\work\\app"), "D:\\work\\app");
  assert.equal(shortPath("\\\\?\\C:\\Users\\me\\a\\b\\c\\d"), "…\\c\\d");
  assert.equal(shortPath("\\\\?\\UNC\\server\\share\\app"), "\\\\server\\share\\app");
  const now = 1_000_000_000;
  assert.deepEqual(relativeTime(now - 5_000, now), { text: "刚刚", args: [] });
  assert.deepEqual(relativeTime(now - 5 * 60_000, now), { text: "{0} 分钟前", args: [5] });
  assert.deepEqual(relativeTime(now - 3 * 3_600_000, now), { text: "{0} 小时前", args: [3] });
  assert.deepEqual(relativeTime(now - 2 * 86_400_000, now), { text: "{0} 天前", args: [2] });
});

test("全应用不用原生下拉框，统一用 AppSelect", () => {
  const dir = new URL("./", import.meta.url);
  for (const file of readdirSync(dir)) {
    if (!file.endsWith(".tsx")) continue;
    const source = readFileSync(new URL(file, dir), "utf8");
    assert.doesNotMatch(source, /<select[\s>]/, file);
  }
  // 设置页的下拉（界面主题）、「请求避震」的模式也用 AppSelect。
  const settings = appDeclarationSource("GlobalSettingsScreen");
  assert.match(settings, /<AppSelect/);
  const retry = appDeclarationSource("RequestRetrySettings");
  assert.match(retry, /<AppSelect/);
});

test("全应用不用系统原生的确认 / 提示 / 输入框，统一用 app-dialog", () => {
  const dir = new URL("./", import.meta.url);
  for (const file of readdirSync(dir)) {
    if (!/\.tsx?$/.test(file) || file.includes(".test.") || file === "app-dialog.tsx") continue;
    const source = readFileSync(new URL(file, dir), "utf8");
    assert.doesNotMatch(source, /window\.(confirm|alert|prompt)\(/, file);
    assert.doesNotMatch(source, /import \{[^}]*\b(confirm|ask|message)\b[^}]*\} from "@tauri-apps\/plugin-dialog"/, file);
  }
  assert.match(app, /<AppDialogHost \/>/);
});

test("普通供应商的价格与代理在详情里编辑，官方账号可在编辑弹窗设置代理", () => {
  const form = readFileSync(new URL("./ProviderFormDialog.tsx", import.meta.url), "utf8");
  assert.doesNotMatch(form, /t\("价格"\)|t\("代理"\)|priceInput: event/);
  assert.match(form, /subscriptionEditing[\s\S]*t\("HTTP 代理"\)/);
  const providers = readFileSync(new URL("./GatewayProviders.tsx", import.meta.url), "utf8");
  assert.match(providers, /"save_gateway_provider_extras"/);
  assert.match(providers, /<ProviderExtrasDialog/);
  const extras = readFileSync(new URL("./ProviderExtrasDialog.tsx", import.meta.url), "utf8");
  assert.match(extras, /t\("按公开价格填写"\)/);
  assert.match(extras, /placeholder="http:\/\/127\.0\.0\.1:7890"/);
});

test("赞助商只来自远端推荐清单，单独一组放在「添加供应商」最前面", () => {
  // 没拉到清单时没有赞助商，内置预设里也不再有赞助商。
  assert.ok(!gatewayPresets().some((preset) => preset.section === "sponsor"));
  for (const gone of ["jojocode-max", "runapi", "apikeyfun", "cccccc-api", "tokenmy", "vegaapi", "pateway", "therouter", "shengsuanyun", "ccsub"]) {
    assert.ok(!gatewayPresets().some((preset) => preset.key === gone), gone);
  }
  const sponsor = (id: string, baseUrl: string): ProviderPreset => ({ id, name: id, category: "aggregator", baseUrl, protocol: "responses", model: "" });
  // 与内置预设同 id 的赞助商只出现一次，放在赞助商组。
  const presets = gatewayPresets([sponsor("vegaapi", "https://vegaapi.com/v1"), sponsor("openrouter", "https://openrouter.ai/api/v1")]);
  assert.deepEqual(presets.filter((preset) => preset.section === "sponsor").map((preset) => preset.key), ["vegaapi", "openrouter"]);
  assert.equal(presets[0].section, "sponsor");
  assert.equal(presets.filter((preset) => preset.key === "openrouter").length, 1);
  const relays = presets.filter((preset) => preset.section === "relay").map((preset) => preset.key);
  assert.ok(relays.includes("siliconflow") && relays.includes("opencode-go"));
  const catalog = readFileSync(new URL("./GatewayProviders.tsx", import.meta.url), "utf8");
  assert.ok(catalog.indexOf('key: "sponsor"') < catalog.indexOf('key: "subscription"'));
  assert.match(catalog, /gatewayPresets\(sponsors\)/);
});

test("起名模型随绑定草稿往返，空值和旧版后端缺字段都当成不指定", () => {
  const legacy = { ...blankBinding(), enabled: true, model: "deepseek-v4-pro" };
  assert.equal(draftFromBinding(legacy).titleModel, "");
  const draft = { ...draftFromBinding(legacy), titleModel: " kimi/kimi-k3 " };
  const binding = bindingFromDraft(draft, legacy);
  assert.equal(binding.titleModel, "kimi/kimi-k3");
  assert.equal(draftFromBinding(binding).titleModel, "kimi/kimi-k3");
  assert.equal(bindingFromDraft({ ...draft, titleModel: "  " }, binding).titleModel, "");
});

test("压缩模型（#3142）随绑定草稿往返，旧版后端缺字段当成跟随当前模型", () => {
  const legacy = { ...blankBinding(), enabled: true, model: "gpt-5.5" };
  assert.equal(draftFromBinding(legacy).compactionModel, "");
  assert.equal(draftFromBinding(legacy).compactionReasoningEffort, "");
  const draft = { ...draftFromBinding(legacy), compactionModel: " deepseek/deepseek-v4-flash ", compactionReasoningEffort: "low" };
  const binding = bindingFromDraft(draft, legacy);
  assert.equal(binding.compactionModel, "deepseek/deepseek-v4-flash");
  assert.equal(binding.compactionReasoningEffort, "low");
  assert.equal(draftFromBinding(binding).compactionModel, "deepseek/deepseek-v4-flash");
  assert.equal(bindingFromDraft({ ...draft, compactionModel: "  " }, binding).compactionModel, "");
});

test("请求日志里的压缩模型说明（#3142）", () => {
  assert.deepEqual(parseCompactionNote("compaction_model:deepseek/deepseek-v4-flash"), { kind: "model", model: "deepseek/deepseek-v4-flash" });
  assert.deepEqual(parseCompactionNote("compaction_fallback:window:kimi/k3:mini"), { kind: "fallback", reason: "window", model: "kimi/k3:mini" });
  assert.equal(parseCompactionNote("local_rate_limit_wait_ms:300"), null);
  assert.deepEqual(compactionNote(["upstream_5xx", "compaction_fallback:failed:m"]), { kind: "fallback", reason: "failed", model: "m" });
  assert.equal(compactionNote(undefined), null);
});

test("主动限速：留空不限，只认正整数", () => {
  assert.equal(parseKeyLimit(""), null);
  assert.equal(parseKeyLimit("  "), null);
  assert.equal(parseKeyLimit("20"), 20);
  assert.equal(parseKeyLimit(" 5 "), 5);
  for (const bad of ["0", "-1", "1.5", "abc", "10k"]) assert.ok(Number.isNaN(parseKeyLimit(bad)), bad);
});

test("请求日志认出网关记的限速排队", () => {
  assert.equal(queueWaitMs(undefined), null);
  assert.equal(queueWaitMs(["upstream_stream_failed:server_is_overloaded"]), null);
  assert.equal(queueWaitMs(["upstream_stream_failed:x", "local_rate_limit_wait_ms:3200"]), 3200);
  assert.equal(formatQueueWait(3200), "3.2s");
  assert.equal(formatQueueWait(400), "0.4s");
  assert.equal(formatQueueWait(45_400), "45s");
  assert.match(app, /tf\("限速排队 \{0\}", \[formatQueueWait\(queued\)\]\)/);
});

test("请求日志认出去掉别家签发的压缩上下文，并显示成说明文字", () => {
  assert.equal(FOREIGN_COMPACTION_DROPPED_REASON, "foreign_compaction_dropped");
  assert.equal(foreignCompactionDropped(undefined), false);
  assert.equal(foreignCompactionDropped(["invalid_encrypted_content"]), false);
  assert.equal(foreignCompactionDropped(["invalid_encrypted_content", "foreign_compaction_dropped"]), true);
  assert.match(app, /t\("已去掉别家签发的压缩上下文，较早的对话内容不可用"\)/);
  assert.match(app, /t\("已去掉别家压缩上下文"\)/);
});

test("共享供应商详情能编辑每个 Key 的限速", () => {
  const providers = readFileSync(new URL("./GatewayProviders.tsx", import.meta.url), "utf8");
  assert.match(providers, /"save_gateway_provider_limits", \{ id: entry\.id, rpm, concurrency \}/);
  assert.match(lib, /gateway_commands::save_gateway_provider_limits,/);
});

test("共享供应商：编辑在标题栏、各处编辑是图标按钮；已保存的 Key 打码列出，按标识单独替换、删除（#2782）", () => {
  const providers = readFileSync(new URL("./GatewayProviders.tsx", import.meta.url), "utf8");
  // 详情里不再有「编辑」文字按钮，底部也没有「编辑 >」；标题栏有铅笔按钮，悬停与无障碍名保留文案。
  assert.doesNotMatch(providers, /\{t\("编辑"\)\}/);
  assert.match(providers, /aria-label=\{tf\("编辑 \{0\}", \[maskAccountName\(entry\.name\)\]\)\}\s+className="gw-icon-button gw-pool-edit"/);
  assert.match(providers, /<button aria-label=\{label\} className="gw-icon-button gw-inline-icon"[^>]*title=\{label\}/);
  for (const label of ["编辑模型列表", "编辑价格", "编辑上下文窗口", "编辑思考等级", "编辑代理", "编辑限速"]) {
    assert.match(providers, new RegExp(`<EditIcon [^>]*label=\\{t\\("${label}"\\)\\}`), label);
  }
  assert.match(providers, /<ProviderKeyList busy=\{busy\} entry=\{entry\} healthKeys=\{payload\?\.health\.keys\} onTest=\{\(keyId\) => setTestKey\(keyId\)\} readOnly=\{linked\} run=\{run\} \/>/);
  const keys = readFileSync(new URL("./ProviderKeyList.tsx", import.meta.url), "utf8");
  assert.match(keys, /"add_gateway_provider_key", \{ id: entry\.id, key \}/);
  assert.match(keys, /"replace_gateway_provider_key", \{ id: entry\.id, keyId: editing\.keyId, key \}/);
  assert.match(keys, /"delete_gateway_provider_key", \{ id: entry\.id, keyId \}/);
  assert.match(keys, /"set_gateway_key_temporarily_disabled",/);
  assert.match(keys, /type="password"/, "新填的 Key 不明文显示");
  assert.match(keys, /disabled=\{busy !== null \|\| last\}/, "只剩一个 Key 时不能删");
  const gatewayPage = readFileSync(new URL("./GatewayPage.tsx", import.meta.url), "utf8");
  assert.match(gatewayPage, /"reset_all_gateway_key_health"/);
  // 临时停用 Key 的健康状态查找与摘要文案（#3972）。
  const tempKeys = [
    { relayId: "deepseek", keyId: "key-1", state: "disabled" as const, lastFailure: "manually_disabled", manuallyDisabled: true },
    { relayId: "solo", keyId: "primary", state: "disabled" as const, lastFailure: "manually_disabled", manuallyDisabled: true },
  ];
  assert.equal(findKeyHealth(tempKeys, "deepseek", "key-1", 2)?.manuallyDisabled, true);
  assert.equal(findKeyHealth(tempKeys, "deepseek", "key-2", 2), undefined);
  assert.equal(findKeyHealth(tempKeys, "solo", "default", 1)?.manuallyDisabled, true);
  assert.equal(failureLabel("manually_disabled"), "临时停用");
  const tempPayload = payload();
  tempPayload.health.keys = [
    { relayId: "deepseek", keyId: "key-1", state: "disabled", lastFailure: "manually_disabled", manuallyDisabled: true },
  ];
  assert.deepEqual(memberStatus(tempPayload, "deepseek"), { state: "idle", text: "{0} 个 Key · {1} 个临时停用", args: [2, 1] });
  tempPayload.health.keys.push({ relayId: "deepseek", keyId: "key-2", state: "disabled", lastFailure: "manually_disabled", manuallyDisabled: true });
  assert.deepEqual(memberStatus(tempPayload, "deepseek"), { state: "cooling", text: "Key 已全部临时停用", args: [] });
  // 编辑弹窗里已保存的 Key 只列打码后的样子，不再是「留空表示不改」的空输入框。
  const form = readFileSync(new URL("./ProviderFormDialog.tsx", import.meta.url), "utf8");
  assert.match(form, /savedKeys\.map\(\(key\) => <span className="pf-chip" key=\{key\.id\}><span className="pf-mono">\{key\.masked\}<\/span><\/span>\)/);
  // Key 池健康状态里的 Key 标识换成打码后的 Key；单 Key 时 Key 池记作 primary。
  const saved = [{ id: "key-1", masked: "sk-alp…AAAA" }, { id: "key-2", name: "146", masked: "sk-bra…BBBB" }];
  assert.equal(keyLabel(saved, "key-2"), "146");
  assert.equal(keyLabel([{ id: "key-2", masked: "sk-bra…BBBB" }], "key-2"), "sk-bra…BBBB");
  assert.equal(keyLabel(saved, "primary"), "primary");
  assert.equal(keyLabel([saved[0]], "primary"), "sk-alp…AAAA");
  assert.equal(keyLabel(undefined, "key-9"), "key-9");
});

test("供应商代理：留空和直连都合法，直连不分大小写（#2760）", () => {
  assert.equal(proxyAddressError(""), null);
  assert.equal(proxyAddressError(" direct "), null);
  assert.equal(proxyAddressError("DIRECT"), null);
  assert.equal(proxyAddressError("socks5://127.0.0.1:1080"), null);
  assert.equal(proxyAddressError("socks5h://[::1]:65535"), null);
  for (const invalid of ["http://localhost:65536", "https://localhost:oops", "socks5://:123", "socks5h://[::1"]) {
    assert.match(proxyAddressError(invalid) ?? "", /代理地址要写成/);
  }
  assert.match(proxyAddressError("127.0.0.1:7890") ?? "", /代理地址要写成/);
  assert.equal(isDirectProxy("Direct"), true);
  assert.equal(isDirectProxy(""), false);
  assert.equal(isDirectProxy("http://direct.example:8080"), false);
});

test("添加供应商：只给内置和已接入的 Agent 勾选，装了没接入的既不列出也不跳过", () => {
  const view = (agent: string, enabled: boolean) => ({ agent, name: agent, enabled, baseUrl: "", defaultModel: "", models: [] });
  const payload = {
    agents: [view("codex", true), view("claude", false), view("grok", false), view("opencode", true), view("hermes", false)],
    gateway: { bindings: {} },
  } as unknown as GatewayPayload;
  assert.deepEqual(glanceAgents(payload.agents).map((agent) => agent.agent), ["codex", "claude", "grok", "opencode"]);
  assert.deepEqual(defaultProviderAgents(payload), ["codex", "claude", "grok", "opencode"]);
  assert.deepEqual(skippedAgents(payload, ["codex"]), ["claude", "grok", "opencode"]);
});

test("编辑供应商：poolExcludeToggle 改某个 Agent 是否用它（#3030）", () => {
  const binding = { poolExclude: ["p1", "p2"] };
  assert.deepEqual(poolExcludeToggle(binding.poolExclude, "p1", false), ["p1", "p2"], "已排除的再关一次不变");
  assert.deepEqual(poolExcludeToggle(binding.poolExclude, "p1", true), ["p2"], "重新用它就从排除列表去掉");
  assert.deepEqual(poolExcludeToggle(binding.poolExclude, "p3", false), ["p1", "p2", "p3"], "没用就加进排除列表");
  assert.deepEqual(poolExcludeToggle(undefined, "p1", false), ["p1"], "没有排除列表时按空处理");
  assert.deepEqual(poolExcludeToggle(undefined, "p1", true), [], "没有排除列表时重新用它不新增");
});

test("Agent 自带的模型：单独一组、标出直连对象，按名字或厂商筛", () => {
  const own = { vendor: "OpenAI", current: "gpt-6-sol", models: [{ id: "gpt-6-sol", label: "GPT-6-Sol" }, { id: "gpt-6-luna", label: "gpt-6-luna" }] };
  const section = ownPickerSection(own, "", (name) => name);
  assert.equal(section?.key, "own");
  assert.equal(section?.title, "OpenAI");
  assert.deepEqual(section?.items.map((item) => [item.model, item.label, item.sub, item.direct]), [
    ["gpt-6-sol", "GPT-6-Sol", "gpt-6-sol", "OpenAI"],
    ["gpt-6-luna", "gpt-6-luna", "", "OpenAI"],
  ]);
  assert.deepEqual(ownPickerSection(own, "luna", (name) => name)?.items.map((item) => item.model), ["gpt-6-luna"]);
  assert.equal(ownPickerSection(own, "openai", (name) => name)?.items.length, 2, "搜厂商名列出整组");
  assert.equal(ownPickerSection(own, "deepseek", (name) => name), null);
  assert.equal(ownPickerSection(null, "", (name) => name), null);
});

test("模型下拉：接入着选自带模型先预览还原，主窗口和托盘确认后才带token切换", () => {
  const agents = readFileSync(new URL("./GatewayAgents.tsx", import.meta.url), "utf8");
  assert.match(agents, /"use_gateway_own_model"/);
  assert.match(agents, /if \(connected \|\| agent\.requiresDisconnectPreview\) \{\s*setDisconnectTarget\(item\)/);
  assert.match(agents, /<AgentDisconnectDialog/);
  assert.match(agents, /model: disconnectTarget\.model, previewToken/);
  const tray = readFileSync(new URL("./TrayPanel.tsx", import.meta.url), "utf8");
  assert.match(tray, /onPickOwn=\{/);
  assert.match(tray, /"use_gateway_own_model"/);
  assert.match(tray, /if \(agent\.enabled \|\| agent\.requiresDisconnectPreview\) setDisconnectTarget\(item\)/);
  assert.match(tray, /model: disconnectTarget\.model, previewToken/);
});

test("自带模型开关：关掉后只留 Agent 现在用着的那一个，没用着就整组不列", () => {
  const own = { vendor: "OpenAI", current: "", models: [{ id: "gpt-6-sol", label: "GPT-6-Sol" }, { id: "gpt-6-luna", label: "gpt-6-luna" }] };
  const agent = { agent: "codex", name: "Codex", enabled: true, baseUrl: "", defaultModel: "", models: [], ownModels: own } as GatewayAgentView;
  const payload = (hide: string[]) => ({ gateway: { bindings: {}, hideOwnModels: hide } }) as unknown as GatewayPayload;
  assert.equal(visibleOwnModels(agent, payload([]))?.models.length, 2);
  assert.equal(visibleOwnModels(agent, payload(["claude"]))?.models.length, 2, "只看自己的开关");
  assert.equal(visibleOwnModels(agent, payload(["codex"])), null);
  const onLuna = { ...agent, ownModels: { ...own, current: "GPT-6-LUNA" } };
  assert.deepEqual(visibleOwnModels(onLuna, payload(["codex"]))?.models.map((model) => model.id), ["gpt-6-luna"]);
  assert.equal(visibleOwnModels({ ...agent, ownModels: null }, payload([])), null);
});

test("ChatGPT 账号的生图模型显示成不带版本号的 GPT Image，其余照原名", () => {
  // 后端自己选模型，gpt-image-2 只是占位，显示版本号会被当成只能用旧版
  assert.equal(imageModelLabel("gpt-image-2", true), "GPT Image");
  assert.equal(imageModelLabel("gpt-image-2", false), "gpt-image-2");
  assert.equal(imageModelLabel("flux-kontext-pro", false), "flux-kontext-pro");
});

test("全局聚合记忆提取与整合模型（#3718）随绑定草稿往返，并在高级设置中固定供应商", () => {
  const legacy = { ...blankBinding(), enabled: true, model: "gpt-6.1-sol" };
  const initial = draftFromBinding(legacy) as Record<string, unknown>;
  assert.equal(initial.memoryExtractModel, "");
  assert.equal(initial.memoryConsolidationModel, "");
  const draft = {
    ...draftFromBinding(legacy),
    memoryExtractModel: " workbuddy/deepseek-v4.1-flash ",
    memoryConsolidationModel: " backup/deepseek-v4-pro ",
  } as Parameters<typeof bindingFromDraft>[0];
  const saved = bindingFromDraft(draft, legacy) as Record<string, unknown>;
  assert.equal(saved.memoryExtractModel, "workbuddy/deepseek-v4.1-flash");
  assert.equal(saved.memoryConsolidationModel, "backup/deepseek-v4-pro");
  const roundtripped = draftFromBinding(saved as unknown as typeof legacy) as Record<string, unknown>;
  assert.equal(roundtripped.memoryExtractModel, "workbuddy/deepseek-v4.1-flash");
  assert.equal(roundtripped.memoryConsolidationModel, "backup/deepseek-v4-pro");
  const data = payload();
  const [first, second] = pickerSections(data, "", initials).map((section) => section.items[0]);
  const picked = bindingFromDraft({
    ...draftFromBinding(legacy),
    memoryExtractModel: first.providerModel!,
    memoryExtractTarget: memoryTargetFromPicker(first),
    memoryConsolidationModel: second.providerModel!,
    memoryConsolidationTarget: memoryTargetFromPicker(second),
  }, legacy);
  const restored = draftFromBinding(JSON.parse(JSON.stringify(picked)));
  assert.deepEqual(restored.memoryExtractTarget, { kind: "provider", ...first.defaultModelSelection });
  assert.deepEqual(restored.memoryConsolidationTarget, { kind: "provider", ...second.defaultModelSelection });
  const target = restored.memoryExtractTarget!;
  const slug = restored.memoryExtractModel;
  data.pool[1].models.push(slug);
  assert.equal(strictTargetAvailable(data, slug, [], target), true);
  assert.equal(strictTargetAvailable(data, slug, [data.pool[0].id], target), false);
  assert.equal(strictTargetAvailable(data, slug, [data.pool[0].id], { kind: "auto" }), true);
  assert.equal(strictTargetAvailable(data, slug, [], { ...first.defaultModelSelection!, kind: "provider", providerSource: "changed" }), false);
  const removed = { ...first.defaultModelSelection!, kind: "provider" as const, providerRemoved: true };
  assert.equal(strictTargetAvailable(data, slug, [], removed), false);
  assert.deepEqual(memoryTargetFromPicker(first, removed), { ...target, reselect: true });
  data.pool[0].models = [];
  assert.equal(strictTargetAvailable(data, slug, [], target), false);
  const agents = readFileSync(new URL("./GatewayAgents.tsx", import.meta.url), "utf8");
  assert.match(agents, /title=\{t\("记忆提取模型"\)\}/);
  assert.match(agents, /title=\{t\("记忆整合模型"\)\}/);
});

test("跨重启固定须显式选择，普通会话与缓存固定仍独立", () => {
  assert.equal(groupStickyLabel(undefined), "缓存期内固定");
  assert.equal(groupStickyLabel("session"), "整个会话固定");
  assert.match(groupStickyLabel("sessionPersistent"), /重启保留/);
  assert.match(groupStickyDescription("sessionPersistent"), /24 小时.*10 分钟.*不保存密钥/);
  assert.match(groupStickyDescription("sessionPersistentLong"), /30 天.*10 分钟.*不保存密钥/);
});

test("接入页跨折叠分组查找 Agent，支持命令 ID 与显示名称", () => {
  const dsh = { agent: "dsh", name: "DeepSeek Harness" };
  for (const query of ["DSH", "deep seek", "deepseek-harness", "harness", " dsh "]) {
    assert.equal(matchesGatewayAgent(dsh, query), true);
  }
  assert.equal(matchesGatewayAgent(dsh, "claude"), false);
  assert.equal(matchesGatewayAgent({ agent: "vscode-insiders", name: "VS Code Insiders Chat" }, "vs code"), true);
});

test("代理恢复入口不重写首个 Agent 的供应商或凭据（#3625）", () => {
  for (const file of ["GatewayPage.tsx", "RelayScreen.tsx"]) {
    const page = readFileSync(new URL("./" + file, import.meta.url), "utf8");
    assert.match(page, /"start-helper", "start_configured_helper", \{\}/);
    assert.doesNotMatch(page, /"start-helper", "save_gateway_binding"/);
  }
  const source = readFileSync(new URL("../src-tauri/src/gateway_commands.rs", import.meta.url), "utf8");
  const handler = source.slice(source.indexOf("pub async fn start_configured_helper("),source.indexOf("fn load_gateway_blocking("));
  assert.match(handler, /sync_resident_helper\(\)/);
  assert.doesNotMatch(handler, /save_gateway_binding|reconnect|apply::|rotate_gateway_token/);
});
