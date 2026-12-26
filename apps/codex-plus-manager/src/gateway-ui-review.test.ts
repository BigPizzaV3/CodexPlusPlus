/** 网关界面审查问题的回归测试：账号打码、加载中状态、冷却时间、权重输入、登录取消、过期响应等。 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  agentModels,
  blankBinding,
  dispatchStatus,
  maskAccountText,
  memberLabel,
  memberStatus,
  modelDispatch,
  modelDisplay,
  type GatewayPayload,
} from "./gateway-model.ts";
import { hubAgents, hubFeed, hubPoolState } from "./hub-overview-model.ts";
import { action, entry, find, gatewayData, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";
import { readAppComponentSource } from "./app-source.test-helper.ts";

const read = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");
const settle = () => new Promise<void>(resolve => setImmediate(resolve));

function dialogTitle(tree: unknown) {
  const label = find(tree, p => p.role === "dialog" && p["aria-modal"]).props["aria-labelledby"];
  assert.ok(label);
  return text(find(tree, p => p.id === label));
}

function payload(): GatewayPayload {
  return gatewayData(
    entry("chatgpt-1", { name: "ChatGPT Pro · 1000000001@example.com", baseUrl: "", official: true, models: ["gpt-5.5"], source: "login:chatgpt", account: "chatgpt" }),
    entry("copilot-1", { name: "Copilot · BigPizzaV3", baseUrl: "", protocol: "chatCompletions", official: true, models: ["claude-sonnet-5", "GPT-5.5"], source: "login:copilot", account: "copilot" }),
  );
}

test("重启清空冷却记录后，已查到的耗尽窗口仍显示红色并同步到模型矩阵", () => {
  const data = payload();
  const now = 1_000_000;
  data.pool[0].quota = { updatedAtMs: now, windows: [
    { windowMinutes: 300, usedPercent: 100, resetsAtMs: now + 3 * 3_600_000 },
    { windowMinutes: 10080, usedPercent: 71, resetsAtMs: now + 86_400_000 },
  ] };
  const expected = { state: "cooling", text: "额度耗尽 · {0} 后恢复", args: ["3h"] };
  assert.deepEqual(memberStatus(data, "chatgpt-1", now), expected);
  assert.deepEqual(dispatchStatus(data, "chatgpt-1", "gpt-5.5", now), expected);
  data.health.keys = [{ relayId: "chatgpt-1", keyId: "login", state: "ok", remainingMs: null }];
  assert.deepEqual(memberStatus(data, "chatgpt-1", now), expected, "旧的健康 Key 记录不能遮住官方耗尽读数");
});

test("仅有7d窗口的账号按实际窗口判断，重新查到可用读数才恢复空闲", () => {
  const data = payload();
  const now = 1_000_000;
  const entry = data.pool[0];
  entry.quota = { updatedAtMs: now, windows: [
    { windowMinutes: 10080, usedPercent: 100, resetsAtMs: now + 86_400_000 },
  ] };
  for (const plan of ["ChatGPT Plus", "ChatGPT Pro", "Team"]) {
    entry.plan = plan;
    assert.equal(memberStatus(data, entry.id, now).state, "cooling");
    entry.quota.windows[0].usedPercent = 30;
    assert.equal(memberStatus(data, entry.id, now).state, "idle");
    entry.quota.windows[0].usedPercent = 100;
  }
});

test("多个窗口耗尽要等最晚一个恢复，未知重置时间不编造倒计时", () => {
  const data = payload();
  const now = 1_000_000;
  data.pool[0].quota = { updatedAtMs: now, windows: [
    { windowMinutes: 300, usedPercent: 100, resetsAtMs: now + 3_600_000 },
    { windowMinutes: 10080, usedPercent: 100, resetsAtMs: now + 86_400_000 },
  ] };
  assert.deepEqual(memberStatus(data, "chatgpt-1", now),
    { state: "cooling", text: "额度耗尽 · {0} 后恢复", args: ["1d"] });
  data.pool[0].quota.windows[1].resetsAtMs = null;
  assert.deepEqual(memberStatus(data, "chatgpt-1", now),
    { state: "cooling", text: "额度耗尽", args: [] });
});

test("过期、未来、已重置和无效窗口不永久锁红，新响应头按窗口观测时间生效", () => {
  const data = payload();
  const now = 1_000_000;
  data.pool[0].quota = { updatedAtMs: now, windows: [
    { windowMinutes: 300, usedPercent: 100, resetsAtMs: now + 3_600_000 },
  ] };
  const quota = data.pool[0].quota;
  for (const observedAtMs of [now - 600_001, now + 1]) {
    quota.windows[0].observedAtMs = observedAtMs;
    assert.equal(memberStatus(data, "chatgpt-1", now).state, "idle");
  }
  quota.updatedAtMs = now - 600_001;
  quota.windows[0].observedAtMs = now;
  assert.equal(memberStatus(data, "chatgpt-1", now).state, "cooling");
  quota.windows[0].resetsAtMs = now;
  assert.equal(memberStatus(data, "chatgpt-1", now).state, "idle");
  quota.windows[0].resetsAtMs = now + 3_600_000;
  for (const usedPercent of [NaN, Infinity, 101, -1]) {
    quota.windows[0].usedPercent = usedPercent;
    assert.equal(memberStatus(data, "chatgpt-1", now).state, "idle");
  }
});

test("官方明确受限时即使未返回窗口也不显示绿色套餐名", () => {
  const data = payload();
  const now = 1_000_000;
  data.pool[0].quota = { updatedAtMs: now, officialAllowed: false, windows: [] };
  assert.deepEqual(memberStatus(data, "chatgpt-1", now),
    { state: "cooling", text: "订阅额度受限", args: [] });
  data.pool[0].quota.updatedAtMs = now - 600_001;
  assert.equal(memberStatus(data, "chatgpt-1", now).state, "idle");
});

test("裸模型名的显示、模型组成员标签里的账号名打码", () => {
  const data = payload();
  // 两家都有的 gpt-5.5：裸名是「多家自动切换」，列出按顺序尝试的几家（都打码）；带前缀的固定一家。
  assert.deepEqual(modelDisplay(data, "gpt-5.5"), { title: "GPT-5.5", sub: "ChatGPT Pro · 10****01@example.com → Copilot · Bi****V3", group: false, auto: true });
  assert.equal(memberLabel(data, "gpt-5.5"), "GPT-5.5 · ChatGPT Pro · 10****01@example.com → Copilot · Bi****V3");
  assert.equal(memberLabel(data, "claude-sonnet-5"), "Copilot · Bi****V3 · Claude-Sonnet-5");
  assert.equal(memberLabel(data, "copilot-1/claude-sonnet-5"), "Copilot · Bi****V3 · Claude-Sonnet-5");
  // 调度表里的供应商名也打码；大小写不同的同名模型算一行。
  const rows = modelDispatch(data);
  assert.equal(rows[0].model, "gpt-5.5");
  assert.deepEqual(rows[0].providers.map((provider) => provider.name), ["ChatGPT Pro · 10****01@example.com", "Copilot · Bi****V3"]);
  assert.deepEqual(agentModels(data), ["gpt-5.5", "claude-sonnet-5"]);
});

test("后端提示文字里的账号打码：「」里的名字和裸邮箱，已打码的不再打一次", () => {
  assert.equal(maskAccountText("已添加「ChatGPT Pro · 1000000001@example.com」，3 个模型。"), "已添加「ChatGPT Pro · 10****01@example.com」，3 个模型。");
  assert.equal(maskAccountText("已更新「Copilot · BigPizzaV3」的登录。"), "已更新「Copilot · Bi****V3」的登录。");
  assert.equal(maskAccountText("登录失败：me@example.com 没有订阅"), "登录失败：m***@example.com 没有订阅");
  assert.equal(maskAccountText("10****01@example.com"), "10****01@example.com");
  assert.equal(maskAccountText("已添加「DeepSeek」。"), "已添加「DeepSeek」。");
});

test("供应商名在头像悬停、调度开关、编辑按钮和价格弹窗标题里都脱敏", () => {
  const ui = gatewayUI();
  const data = payload();
  const account = data.pool[0];
  const masked = "ChatGPT Pro · 10****01@example.com";
  for (const plain of [true, false]) {
    assert.equal(ui.mount(ui.Avatar, { name: account.name, plain })().props.title, masked);
  }
  const pool = ui.mount(ui.ProvidersView, { payload: data, busy: null });
  const row = () => find(pool(), p => p.entry === account);
  row().props.onToggleExpand();
  const render = ui.mount(row());
  assert.equal(find(render(), p => p.onToggle).props.label, `${masked} 参与调度`);
  assert.ok(!text(render()).includes(account.name));
  action(render(), `编辑 ${masked}`).onClick();
  const edit = ui.mount(find(pool(), p => p.form))();
  assert.equal(dialogTitle(edit), `编辑 ${masked}`);
  action(render(), "编辑价格").onClick();
  const dialog = ui.mount(find(render(), p => p.section === "price"))();
  assert.ok(dialogTitle(dialog).includes(masked));
  assert.ok(!text(dialog).includes(account.name));
  assert.match(read("GatewayUsage.tsx"), /title=\{maskAccountName\(balance\.provider\)\}/);
});

test("成功、失败和异常提示均对后端消息脱敏，成功响应立即更新共享快照", async () => {
  const message = "me@example.com";
  const notices: string[] = [];
  const ui = gatewayUI(async status => {
    if (status === "throw") throw Error(message);
    return { status, message, ...(status === "ok" ? payload() : {}) };
  });
  const run = ui.makeRun(() => {}, ui.publishGatewayPayload, (_title: string, msg: string) => notices.push(msg));
  for (const status of ["ok", "failed", "throw"]) assert.equal(await run("k", status, {}, "test"), status === "ok");
  assert.equal(ui.getGatewayState().payload.pool[0].id, "chatgpt-1");
  assert.equal(notices.length, 3);
  for (const notice of notices) assert.ok(notice.includes("m***@example.com") && !notice.includes(message));
});

test("冷却 / 熔断没有剩余时间时不显示空的「 ·  后恢复」；剩余时间取有值的最小值", () => {
  const data = payload();
  data.health.keys = [{ relayId: "copilot-1", keyId: "k1", state: "cooling", remainingMs: null, lastFailure: "rate_limited" }];
  assert.deepEqual(memberStatus(data, "copilot-1"), { state: "cooling", text: "被限流", args: [] });
  data.health.keys = [
    { relayId: "copilot-1", keyId: "k1", state: "cooling", remainingMs: 0, lastFailure: "quota_exhausted" },
  ];
  assert.deepEqual(memberStatus(data, "copilot-1"), { state: "cooling", text: "额度耗尽", args: [] });
  data.pool[1].keyCount = 2;
  data.health.keys = [
    { relayId: "copilot-1", keyId: "k1", state: "cooling", remainingMs: null, lastFailure: "rate_limited" },
    { relayId: "copilot-1", keyId: "k2", state: "cooling", remainingMs: 30_000, lastFailure: "rate_limited" },
  ];
  assert.deepEqual(memberStatus(data, "copilot-1"), { state: "cooling", text: "被限流 · {0} 后恢复", args: ["30s"] });
  data.health.providers = [{ relayId: "chatgpt-1", breakerOpen: true, remainingMs: null, consecutiveErrors: 3 }];
  assert.deepEqual(memberStatus(data, "chatgpt-1"), { state: "cooling", text: "连续出错", args: [] });
});

test("总览：读取中、空池、全部关闭分开显示；最近请求没记请求模型时退回实际模型；直连供应商名打码", () => {
  assert.equal(hubPoolState(null), "loading");
  const data = payload();
  assert.equal(hubPoolState(data), "ready");
  data.pool.forEach((entry) => (entry.enabled = false));
  assert.equal(hubPoolState(data), "allOff");
  data.pool = [];
  assert.equal(hubPoolState(data), "empty");

  data.activity = {
    agents: [{
      agent: "claude", requests: 1, rerouted: 0, errors: 0, inFlight: [],
      last: { requestedModel: "", model: "gpt-5.5", planned: [], steps: [], result: "answered", finishedAtMs: 1, elapsedMs: 1 },
    }],
  };
  assert.equal(hubFeed(data)[0].requested, "gpt-5.5");
  assert.equal(hubAgents(null, { running: true, providerName: "ChatGPT · me@example.com" })[0].detail, "ChatGPT · m***@example.com");
});

test("总览初次读取失败可重试，错误详情脱敏，恢复后显示共享池", async () => {
  let failed = true;
  const ui = gatewayUI(async () => failed ? { status: "failed", message: "me@example.com" } : payload());
  const hub = ui.mount(ui.HubOverview, { codex: {} });
  assert.match(text(hub()), /读取中/);
  await ui.refreshGateway();
  const error = ui.mount(find(hub(), p => p.error))();
  assert.equal(find(error, p => p.detail).props.detail, "m***@example.com");
  failed = false;
  action(error, "重试").onClick();
  await settle();
  assert.ok(!nodes(hub()).some(n => n.props.error));
  assert.match(text(hub()), /10\*{4}01@example.com/);
});

test("路由搜索支持组 ID 与供应商名，回显已收起的自动组，空结果只提示一次", () => {
  const ui = gatewayUI();
  const data = gatewayData(entry("primary", { name: "主供应商" }));
  data.groups = [{ id: "coding", name: "编程", mode: "inOrder", members: [{ model: "primary/m", weight: 1 }] }];
  data.autoGroups = [{ id: "auto:other", name: "other", mode: "inOrder", hidden: false, customized: false, members: [] }];
  ui.publishGatewayPayload(data);
  const page = ui.mount(ui.GatewayPage, { tab: "routing" })();
  const settings = ui.mount(ui.mount(find(page, p => p.view === "settings"))());
  const search = (query: string) => {
    find(settings(), p => p.placeholder === "搜索组或模型").props.onQuery(query);
    return nodes(settings()).filter(n => n.props.group).map(n => n.props.group.id);
  };
  action(settings(), "自动组").onClick();
  action(settings(), "自动组").onClick();
  assert.deepEqual(search("GROUP/coding 主供应商"), ["coding"]);
  assert.deepEqual(search("other"), ["auto:other"]);
  assert.deepEqual(search("unknown"), []);
  assert.equal(nodes(settings()).filter(n => n.props.title === "没有匹配的组").length, 1);
  action(settings(), "清除搜索").onClick();
  assert.equal(action(settings(), "自动组")["aria-expanded"], false);
});

function groupEditor() {
  const ui = gatewayUI();
  ui.publishGatewayPayload(payload());
  const page = ui.mount(ui.GatewayPage, { tab: "routing" })();
  const routing = ui.mount(find(page, p => p.view === "settings"))();
  const settings = ui.mount(routing);
  action(settings(), "新建组").onClick();
  const editor = ui.mount(find(settings(), p => p.onSave));
  return { ui, settings, editor };
}

test("模型组编辑器的模式和会话固定分别只让已选项进入 Tab 顺序", () => {
  const { editor } = groupEditor();
  for (const label of ["模式", "会话固定"]) {
    const group = () => find(editor(), p => p.role === "radiogroup" && p["aria-label"] === label);
    const options = () => nodes(group()).filter(node => node.props.role === "radio");
    assert.equal(typeof group().props.onKeyDown, "function");
    const next = options()[1];
    assert.equal(next.props.tabIndex, -1);
    next.props.onClick();
    assert.deepEqual(options().filter(node => node.props.tabIndex === 0).map(text), [text(next)]);
    assert.equal(options()[1].props["aria-checked"], true);
  }
});

test("模型组编辑器默认专属，勾选客户端后提示同名冲突，只提交已选客户端", async () => {
  const data = payload();
  const saved: string[][] = [];
  data.agentGroups = [
    { agent: "codex", name: "Codex", connected: true, customized: false, sharedFrom: {}, groups: [], unavailable: {} },
    { agent: "claude", name: "Claude", connected: true, customized: true, sharedFrom: {}, groups: [
      { id: "daily", name: "Daily", mode: "inOrder", members: [{ model: "gpt-5.5", weight: 1 }] },
    ], unavailable: {} },
    { agent: "grok", name: "Grok", connected: false, customized: false, sharedFrom: {}, groups: [], unavailable: {} },
  ];
  const ui = gatewayUI(async (command, args) => {
    assert.equal(command, "save_gateway_group");
    assert.equal(args.agent, "codex");
    saved.push(args.group.sharedWith);
    return { status: "ok", message: "", ...data };
  });
  ui.publishGatewayPayload(data);
  const page = ui.mount(ui.GatewayPage, { tab: "routing", notify: () => {} })();
  const settings = ui.mount(ui.mount(find(page, p => p.view === "settings"))());
  action(settings(), "新建组").onClick();
  const editor = ui.mount(find(settings(), p => p.onSave));
  find(editor(), p => p.autoFocus).props.onChange({ currentTarget: { value: "Daily" } });
  find(editor(), p => p.onAdd && p.members).props.onAdd(["gpt-5.5"]);
  assert.equal(action(editor(), "Claude")["aria-pressed"], false);
  action(editor(), "Claude").onClick();
  assert.match(text(editor()), /Claude 已有同名或同 ID/);
  assert.equal(find(editor(), p => p.type === "submit").props.disabled, true);
  action(editor(), "Grok").onClick();
  action(editor(), "Claude").onClick();
  assert.equal(find(editor(), p => p.type === "submit").props.disabled, false);
  find(editor(), p => p.onSubmit).props.onSubmit({ preventDefault() {} });
  await settle();
  assert.deepEqual(saved, [["grok"]]);
});

test("权重输入编辑时保留原文，失焦时回退到有效值并规范为正整数", () => {
  const { editor } = groupEditor();
  action(editor(), "按权重").onClick();
  find(editor(), p => p.onAdd && p.members).props.onAdd(["gpt-5.5"]);
  const weight = () => find(editor(), p => p.type === "number" && p.onBlur).props;
  for (const [value, expected] of [["15", "15"], ["", "15"], ["  ", "15"], ["abc", "15"], ["0", "1"], ["2.7", "2"]]) {
    weight().onChange({ currentTarget: { value } });
    assert.equal(weight().value, value);
    weight().onBlur();
    assert.equal(weight().value, expected);
  }
});

test("上游模型搜索拦截回车，但不拦截普通输入", () => {
  const ui = gatewayUI();
  const picker = ui.mount(ui.ModelPicker, { picker: { query: "", rows: [], selected: new Set(), fetched: 0 } })();
  const search = find(picker, p => p.onKeyDown && p.onChange);
  const prevented: string[] = [];
  for (const key of ["Enter", "a"]) search.props.onKeyDown({ key, preventDefault: () => prevented.push(key) });
  assert.deepEqual(prevented, ["Enter"]);
});

test("设备码和浏览器登录不占全局忙状态，取消通知后端，旧登录结束不清除新登录", async () => {
  const commands: string[] = [], busy: unknown[] = [], statuses: string[] = [];
  const finishes: Array<(value: object) => void> = [];
  const ui = gatewayUI(async command => {
    commands.push(command);
    if (command === "start_gateway_copilot_login") return { status: "ok", userCode: "ABCD", deviceCode: "device" };
    if (command === "cancel_gateway_login") return { status: "ok" };
    return new Promise(resolve => finishes.push(resolve));
  });
  const notify = (_title: string, _message: string, status: string) => statuses.push(status);
  const run = ui.makeRun((key: unknown) => busy.push(key), ui.publishGatewayPayload, notify);
  const account = ui.mount(() => ui.useAccountLogin(payload(), run, notify));
  const first = account().login("copilot");
  await settle();
  const dialog = ui.mount(account().dialog)();
  assert.match(text(dialog), /ABCD/);
  action(dialog, "取消登录").onClick();
  assert.equal(account().pending, null);
  const second = account().login("chatgpt");
  finishes[0]({ status: "cancelled" });
  await first;
  assert.equal(account().pending, "chatgpt");
  action(ui.mount(account().dialog)(), "取消登录").onClick();
  finishes[1]({ status: "cancelled" });
  await second;
  assert.deepEqual(commands, ["start_gateway_copilot_login", "finish_gateway_copilot_login", "cancel_gateway_login", "login_gateway_chatgpt", "cancel_gateway_login"]);
  assert.deepEqual(busy, []);
  assert.deepEqual(statuses, ["info"]);
});

test("取消命令已注册，所有登录入口均接入后端可取消任务", () => {
  assert.match(read("../src-tauri/src/lib.rs"), /gateway_commands::cancel_gateway_login,/);
  const commands = read("../src-tauri/src/gateway_commands.rs").replaceAll("\r\n", "\n");
  for (const name of ["login_gateway_chatgpt", "finish_gateway_copilot_login", "login_gateway_grok", "login_gateway_chatgpt_api", "finish_gateway_subscription_login"]) {
    const start = commands.indexOf(`pub async fn ${name}(`);
    assert.notEqual(start, -1, name);
    const body = commands.slice(start, commands.indexOf("\n}\n", start));
    assert.match(body, /cancellable_login\(/, name);
    assert.match(body, /login_response\(/, name);
  }
});

test("本机订阅导入只接受成功响应的具名 start，保留登录状态原样传回", async () => {
  const data = gatewayData();
  data.subscriptions = [{ id: "sample", name: "Sample", methods: ["importLocal"], note: "" }];
  const start = { state: { nonce: "sample" }, message: "" };
  for (const result of [{ status: "ok", start }, { status: "failed", start }, { status: "ok", payload: start }]) {
    const calls: any[] = [], failures: string[] = [];
    const ui = gatewayUI(async (command, args) => { calls.push([command, args]); return result; });
    const notify = (_title: string, _msg: string, status: string) => failures.push(status);
    const run = (...args: any[]) => calls.push(args.slice(1, 3));
    ui.mount(() => ui.useAccountLogin(data, run, notify))().importLocal("sample");
    await settle();
    assert.deepEqual(calls[0], ["start_gateway_subscription_login", { kind: "sample", method: "importLocal", input: "" }]);
    if (result.status === "ok" && result.start) {
      assert.equal(calls[1][0], "finish_gateway_subscription_login");
      assert.equal(calls[1][1].start, start);
      assert.equal(calls[1][1].kind, "sample");
    } else {
      assert.equal(calls.length, 1);
      assert.deepEqual(failures, ["failed"]);
    }
  }
});

test("共享供应商按公开资料填写窗口，只更新命中模型，保留其他模型、默认窗口和压缩阈值", async () => {
  const ui = gatewayUI(async () => ({ status: "ok", prices: [{ model: "m", price: { context: 128000 } }] }));
  const provider = entry("a", { models: ["m", "other"], modelWindows: { other: 64000 }, contextWindow: 32000,
    autoCompact: { models: { m: 80 }, fallback: 75 } });
  const calls: unknown[] = [];
  const run = async (_key: string, command: string, args: unknown) => calls.push([command, args]);
  const pool = ui.mount(ui.ProvidersView, { payload: gatewayData(provider), busy: null, run });
  const row = () => find(pool(), p => p.entry === provider);
  row().props.onToggleExpand();
  const details = ui.mount(row());
  action(details(), "编辑上下文窗口").onClick();
  const dialog = ui.mount(find(details(), p => p.onSave && p.entry));
  action(dialog(), "按公开资料填写").onClick();
  await settle();
  find(dialog(), p => p.onSubmit).props.onSubmit({ preventDefault() {} });
  assert.deepEqual(calls, [["save_gateway_provider_windows", {
    id: "a", windows: { m: 128000, other: 64000 }, fallback: 32000, autoCompact: provider.autoCompact,
    maxOutputTokens: { models: {}, fallback: null },
    synced: [],
    original: {
      models: ["m", "other"], windows: { other: 64000 }, fallback: 32000, autoCompact: provider.autoCompact,
      maxOutputTokens: { models: {}, fallback: null },
    },
  }]]);
});

test("Agent 接入只保留生图设置跳转，统一管理生图模型，独立保存思考等级", () => {
  const agents = read("GatewayAgents.tsx");
  assert.doesNotMatch(agents, /save_gateway_image_model|save_gateway_image_inline|<ImageModelRow/);
  assert.match(agents, /onClick=\{openImageSettings\}/);
  const image = read("ManagementPages.tsx");
  assert.match(image, /options=\{imageModelOptions\(agentModels\[agent\]\)\}/);
  assert.match(image, /value=\{agentModels\[agent\]\}/);
  assert.match(image, /<Switch label=\{t\("图片链接转成图片数据"\)\} on=\{inlineUrls\}/);
  assert.match(image, /Object\.entries\(agentModels\)\.filter\(\(\[, model\]\) => model !== "off"\)/);
  assert.doesNotMatch(image, /value: "off", label: t\("关闭生图"/);
  assert.equal(agents.match(/使用 Codex 原生设置或默认模型，不一定跟随主对话供应商/g)?.length, 2);
  assert.doesNotMatch(read("GatewayPage.tsx"), /save_gateway_image_model/, "本地服务设置里不再有全局的生图模型");
  assert.match(read("GatewayProviders.tsx"), /const chatModels = entry\.models\.filter/, "供应商详情里生图模型单独一行");
  const dialog = read("ProviderReasoningDialog.tsx");
  assert.match(dialog, /setModelReasoningLevelsForSlug\(current, model, levels, defaultLevel\)/);
  assert.match(dialog, /invoke<ReasoningResult>\("gateway_provider_reasoning", \{ id: entry\.id \}\)/);
  assert.match(dialog, /onSave\(metadata, filled\.filter\(stillUpstream\), original\)/);
  assert.match(read("GatewayProviders.tsx"), /"save_gateway_provider_metadata", \{ id: entry\.id, modelMetadata, synced, original \}/);
});

test("用量快速切换只接纳最后一次结果，点明细按时间和准确的供应商、模型或 Agent 查日志", async t => {
  const pending = new Map<string, (value: object) => void>();
  const requests: any[] = [];
  const ui = gatewayUI(async (command, args) => {
    if (command === "load_gateway_usage") return new Promise(resolve => pending.set(args.range, resolve));
    if (command === "load_request_logs") requests.push(args);
    return { status: "ok", entries: [] };
  });
  // 两个页面实际通过 window 事件传递筛选条件；不用真实浏览器或桌面命令。
  const original = Object.getOwnPropertyDescriptor(globalThis, "window");
  Object.defineProperty(globalThis, "window", { configurable: true, value: new EventTarget() });
  let unsubscribe: (() => void) | undefined;
  t.after(() => {
    unsubscribe?.();
    if (original) Object.defineProperty(globalThis, "window", original);
    else Reflect.deleteProperty(globalThis, "window");
  });
  const page = ui.mount(ui.GatewayPage, { tab: "usage" })();
  const usage = ui.mount(find(page, p => p.run && "payload" in p));
  const counts = { inputTokens: 5, outputTokens: 1, cachedTokens: 0, calls: 1, errors: 0 };
  const group = (key: string, label = key) => ({ ...counts, key, label });
  const oldLogin = "sub~identity:" + "a".repeat(64);
  const newLogin = "sub~identity:" + "b".repeat(64);
  const summary = { status: "ok", totals: counts, byProvider: [
    group("relay-a", "ChatGPT · me@example.com"), group(""),
    group(oldLogin, "ChatGPT · a@example.com"), { ...group(newLogin, ""), activeProviderId: "sub" },
  ],
    byModel: [group("model-a")], byAgent: [group("claude")] };
  action(usage(), "7 天").onClick();
  action(usage(), "30 天").onClick();
  pending.get("30d")!(summary);
  await settle();
  pending.get("7d")!({ ...summary, byProvider: [group("old")] });
  await settle();
  const rows = () => nodes(usage()).filter(n => n.props.role === "button" && n.props.onClick);
  const log = (initialFocus: object) => {
    const screen = ui.mount(ui.RequestLogScreen, { initialFocus });
    find(screen(), p => p.label === "自动刷新").props.onToggle();
    action(screen(), "刷新").onClick();
  };
  const focuses: any[] = [];
  unsubscribe = ui.onOpenRequestLog((focus: object) => { focuses.push(focus); log(focus); });
  assert.equal(rows().length, 4);
  assert.doesNotMatch(text(rows()[3]), /identity:/);
  assert.match(text(rows()[0]), /ChatGPT · m\*{3}@example.com/);
  assert.ok(!nodes(rows()[0]).some(n => n.props.title?.includes("me@example.com")));
  for (const row of rows()) row.props.onClick();
  for (const tab of ["按模型", "按 Agent"]) {
    action(usage(), tab).onClick();
    rows()[0].props.onClick();
  }
  assert.deepEqual(focuses, [
    { range: "30d", relayId: "relay-a", relayLabel: "ChatGPT · m***@example.com" },
    { range: "30d", relayUnknown: true, relayLabel: "未知" },
    { range: "30d", relayId: oldLogin, relayLabel: "ChatGPT · a***@example.com" },
    { range: "30d", relayId: newLogin, relayLabel: "sub" },
    { range: "30d", model: "model-a" }, { range: "30d", agent: "claude" },
  ]);
  assert.ok(requests.every(args => args.sinceMs > 0));
  log({});
  log({ relayId: "", relayUnknown: true });
  assert.deepEqual(requests.map(r => [r.relayId, r.relayUnknown, r.model, r.agent]), [
    ["relay-a", false, null, null], [null, true, null, null],
    [oldLogin, false, null, null], [newLogin, false, null, null], [null, false, "model-a", null],
    [null, false, null, "claude"], [null, false, null, null], [null, true, null, null],
  ]);
});

test("用量未读到与真实零用量分别显示，失败可重试，首页指定的今天不覆盖侧栏偏好", async () => {
  let failed = true;
  const ui = gatewayUI(async (cmd, args) => {
    if (cmd === "load_gateway_balances") return { status: "ok", balances: [] };
    assert.equal(cmd, "load_gateway_usage");
    assert.equal(args.range, "today");
    if (failed) return { status: "failed", message: "offline 100001@example.com" };
    return { status: "ok", totals: { calls: 0, errors: 0, inputTokens: 0, outputTokens: 0 }, byAgent: [], byProvider: [], byModel: [] };
  });
  const view = (initialUsageRange?: string) => {
    const page = ui.mount(ui.GatewayPage, { tab: "usage", initialUsageRange, notify: async () => {} })();
    return ui.mount(find(page, p => p.run && "payload" in p));
  };
  const usage = view("today");
  const values = () => find(usage(), p => p.items?.[0]?.label === "估算费用").props.items.map((item: any) => item.value);
  assert.equal(action(usage(), "今天")["aria-checked"], true);
  const fromSidebar = view();
  assert.equal(action(fromSidebar(), "30 天")["aria-checked"], true);
  assert.deepEqual(values(), Array(5).fill("—"));
  action(usage(), "刷新").onClick();
  await settle();
  assert.deepEqual(values(), Array(5).fill("—"));
  assert.ok(find(usage(), p => p.detail === "offline 10****01@example.com"));
  failed = false;
  action(usage(), "重试").onClick();
  await settle();
  assert.equal(values()[3], 0);
  assert.ok(find(usage(), p => p.title === "这段时间还没有请求。"));
  assert.ok(!nodes(usage()).some(n => n.props.className === "gw-chart-card"));
  assert.ok(!nodes(usage()).some(n => n.props.role === "tablist" && n.props["aria-label"] === "明细"));
  assert.ok(action(usage(), "清空统计"));
});

test("后端筛选为空时能清除筛选，日志加载失败时可重试，只有真正的空日志才引导接入", async () => {
  let failed = false;
  const ui = gatewayUI(async () => failed ? { status: "failed", message: "offline" } : { status: "ok", entries: [] });
  const screen = ui.mount(ui.RequestLogScreen, { initialFocus: { range: "today", relayId: "primary", model: "m" } });
  find(screen(), p => p.label === "自动刷新").props.onToggle();
  action(screen(), "刷新").onClick();
  await settle();
  assert.ok(find(screen(), p => p.title === "没有匹配当前筛选条件的请求。"));
  action(screen(), "清除筛选").onClick();
  failed = true;
  action(screen(), "刷新").onClick();
  await settle();
  assert.ok(!nodes(screen()).some(n => n.props.title === "还没有请求日志"));
  failed = false;
  action(screen(), "重试").onClick();
  await settle();
  assert.ok(find(screen(), p => p.title === "还没有请求日志"));
});

test("启动默认落在首页，统计与请求日志共用用量入口和页签", () => {
  const app = `${readAppComponentSource()}\n${read("app-support.ts")}`;
  const start = app.indexOf("function loadInitialRoute()");
  assert.notEqual(start, -1);
  assert.match(app.slice(start, app.indexOf("\n}", start)).trimEnd(), /return "home";$/);
  assert.match(app, /route === "gatewayUsage" \|\| route === "requestLog" \? <UsageTabs/);
  assert.match(read("AppSidebar.tsx"), /match: \["gatewayUsage", "requestLog"\]/);
});

test("更换 token 必须先确认，取消不发送命令；成功后只有目标 Agent 可复制新 token", async () => {
  const calls: unknown[] = [];
  const ui = gatewayUI(async (cmd, args) => { calls.push([cmd, args]); return { status: "ok", message: "" }; });
  const data = gatewayData();
  for (const agent of ["codex", "claude"]) {
    data.agents.push({ agent, name: agent, enabled: true, baseUrl: "", models: [], defaultModel: "" });
    data.gateway.bindings[agent] = { ...blankBinding(), token: `fake-${agent}` };
  }
  ui.publishGatewayPayload(data);
  const page = ui.mount(ui.GatewayPage, { tab: "gateway", notify: async () => {} })();
  const view = ui.mount(find(page, p => p.defaultAdvancedOpen));
  const rotate = () => {
    action(view(), "更换 token").onClick();
    const dialog = ui.mount(ui.mount(ui.AppDialogHost)())();
    assert.ok(find(dialog, p => p["data-danger"]));
    assert.match(text(dialog), /手动填过旧 token/);
    return dialog;
  };
  action(rotate(), "取消").onClick();
  await settle();
  assert.deepEqual(calls, []);
  const dialog = rotate();
  assert.deepEqual(calls, []);
  action(dialog, "更换 token").onClick();
  await settle();
  assert.deepEqual(calls, [["rotate_gateway_token", { agent: "codex" }]]);
  assert.equal(text(view()).match(/复制新 token/g)?.length, 1);
  assert.doesNotMatch(text(view()), /fake-/);
});

test("组编辑器以标题命名，修改后取消先确认；拒绝丢弃则保留输入", async () => {
  const { ui, settings, editor } = groupEditor();
  assert.match(dialogTitle(editor()), /新建模型组/);
  const name = () => find(editor(), p => p.autoFocus && p.onChange).props;
  name().onChange({ currentTarget: { value: "未保存" } });
  action(editor(), "取消").onClick();
  const dialog = ui.mount(ui.mount(ui.AppDialogHost)())();
  action(dialog, "取消").onClick();
  await settle();
  assert.ok(find(settings(), p => p.onSave));
  assert.equal(name().value, "未保存");
});

test("列表键盘导航跨段移动，跳过停用项并在首尾停止，不吞掉其他按键", () => {
  const { ui, editor } = groupEditor();
  action(editor(), "按模型批量添加").onClick();
  const batch = ui.mount(find(editor(), p => p.onAdd && p.members))();
  const listbox = find(batch, p => p.role === "listbox");
  assert.ok(nodes(listbox).some(n => n.props.role === "option"));
  const visited: number[] = [];
  const options = [0, 1, 2].map(index => ({
    focus() { ui.document.activeElement = this; },
    scrollIntoView() { visited.push(index); },
  }));
  const list = { querySelectorAll: (selector: string) => selector.includes(':not([aria-disabled="true"])') ? [options[0], options[2]] : options };
  for (const key of ["ArrowDown", "ArrowDown", "ArrowDown", "ArrowUp", "ArrowUp", "End", "Home", "Enter"]) {
    let prevented = false;
    listbox.props.onKeyDown({ key, currentTarget: list, preventDefault() { prevented = true; } });
    assert.equal(prevented, key !== "Enter");
  }
  assert.equal(ui.moveOptionFocus({ querySelectorAll: () => [] }, "End"), false);
  assert.deepEqual(visited, [0, 2, 2, 0, 0, 2, 0]);
});
