/** 网关界面审查问题的回归测试：账号打码、加载中状态、冷却时间、权重输入、登录取消、过期响应等。 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  agentModels,
  dispatchStatus,
  maskAccountText,
  memberLabel,
  memberStatus,
  modelDispatch,
  modelDisplay,
  parseWeight,
  relayFilterArgs,
  relayFilterFromFocus,
  type GatewayPayload,
} from "./gateway-model.ts";
import { hubAgents, hubFeed, hubPoolState } from "./hub-overview-model.ts";
import { readAppSource } from "./app-source.test-helper.ts";

const read = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");

function payload(): GatewayPayload {
  return {
    gateway: { version: 1, bindings: {}, keyPolicy: { mode: "sticky" }, restoreOnExit: false },
    port: 57321,
    helperRunning: true,
    pool: [
      { id: "chatgpt-1", name: "ChatGPT Pro · 1000000001@example.com", baseUrl: "", protocol: "responses", official: true, models: ["gpt-5.5"], keyCount: 1, enabled: true, source: "login:chatgpt", account: "chatgpt" },
      { id: "copilot-1", name: "Copilot · BigPizzaV3", baseUrl: "", protocol: "chatCompletions", official: true, models: ["claude-sonnet-5", "GPT-5.5"], keyCount: 1, enabled: true, source: "login:copilot", account: "copilot" },
    ],
    groups: [],
    agents: [],
    health: { keys: [], providers: [] },
    codexProviders: [],
    claudeProviders: [],
    grokProfiles: [],
  } as GatewayPayload;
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
  assert.equal(maskAccountText("已添加「DeepSeek」。"), "已添加「DeepSeek」。");
});

test("界面上显示供应商名的地方都打码（含悬停提示、无障碍名）", () => {
  assert.match(read("gateway-ui.tsx"), /title=\{maskAccountName\(name\)\}/);
  assert.doesNotMatch(read("gateway-ui.tsx"), /title=\{name\}/);
  assert.match(read("ProviderExtrasDialog.tsx"), /tf\("\{0\} 的价格", \[maskAccountName\(entry\.name\)\]\)/);
  assert.match(read("ProviderFormDialog.tsx"), /tf\("编辑 \{0\}", \[maskAccountName\(form\.entry\.name\)\]\)/);
  const providers = read("GatewayProviders.tsx");
  assert.match(providers, /tf\("\{0\} 参与调度", \[maskAccountName\(entry\.name\)\]\)/);
  assert.match(providers, /<strong>\{maskAccountName\(item\.name\)\}<\/strong>/);
  assert.doesNotMatch(providers, /<strong>\{item\.name\}<\/strong>/);
  const usage = read("GatewayUsage.tsx");
  assert.match(usage, /title=\{maskAccountName\(balance\.provider\)\}/);
  assert.doesNotMatch(usage, /title=\{group\.label\}/);
  // 提示（toast）里的后端文案统一过 maskAccountText。
  assert.match(read("gateway-ui.tsx"), /notify\(title, maskAccountText\(result\.message\), "ok"\)/);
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

  const hub = read("HubOverview.tsx");
  assert.match(hub, /poolState === "loading" \? <p className="hub-empty">\{error \? t\("读取失败"\) : t\("读取中…"\)\}<\/p>/);
  assert.match(hub, /\{!payload && error \? <GatewayLoadError error=\{error\} \/> : null\}/, "读不到本地服务状态时给重试，不再一直读取中");
  assert.match(hub, /poolState === "allOff"/);
  assert.match(hub, /\? t\("正在读取本地服务状态…"\)/);
  assert.match(read("GatewayPage.tsx"), /\{!payload \? <CxCard><CxLoading \/><\/CxCard> : null\}/);
});

test("路由说明的失败原因按标记翻译，不再按「是不是汉字开头」猜", () => {
  const hub = read("HubOverview.tsx");
  assert.doesNotMatch(hub, /一-龥/);
  assert.match(hub, /typeof arg === "object" \? t\(arg\.zh\) : arg/);
  assert.match(read("GatewayProviders.tsx"), /\$\{keyLabel\(entry\.keys, key\.keyId\)\}\$\{t\("："\)\}/);
});

test("权重输入：删空、输入到一半不改值，失焦后规范成 ≥ 1 的整数", () => {
  assert.equal(parseWeight(""), null);
  assert.equal(parseWeight("  "), null);
  assert.equal(parseWeight("abc"), null);
  assert.equal(parseWeight("15"), 15);
  assert.equal(parseWeight("0"), 1);
  assert.equal(parseWeight("2.7"), 2);
  const page = read("GatewayPage.tsx");
  assert.match(page, /value=\{weightText\[index\] \?\? String\(member\.weight\)\}/);
  assert.match(page, /onBlur=\{\(\) => \{\s*setWeightText/);
});

test("「从上游获取」的勾选列表里按回车不提交表单", () => {
  const form = read("ProviderFormDialog.tsx");
  const picker = form.slice(form.indexOf("function ModelPicker("));
  assert.match(picker, /if \(event\.key === "Enter"\) event\.preventDefault\(\);/);
});

test("用量页快速切换范围：只认最后一次读取的结果", () => {
  const usage = read("GatewayUsage.tsx");
  assert.match(usage, /const id = \+\+latest\.current;/);
  assert.match(usage, /if \(id !== latest\.current\) return;/);
});

test("网关页改了数据立刻推给侧栏和总览", () => {
  const page = read("GatewayPage.tsx");
  assert.match(page, /makeRun\(setBusy, publishGatewayPayload, notify\)/);
  assert.match(read("HubOverview.tsx"), /export \{ useGatewayPayload \};/);
  assert.match(read("gateway-store.ts"), /export function publishGatewayPayload/);
});

test("轮询时不重复算：筛选条 useMemo、组编辑器的空排除列表是常量", () => {
  const page = read("GatewayPage.tsx");
  assert.match(page, /exclude=\{NO_EXCLUDE\}/);
  assert.doesNotMatch(page, /exclude=\{\[\]\}/);
  assert.match(read("GatewayAgents.tsx"), /const filters = useMemo\(/);
});

test("订阅登录不占全局 busy，可取消：关掉验证码弹窗即取消，后端能中止登录任务", () => {
  const providers = read("GatewayProviders.tsx");
  assert.match(providers, /"finish_gateway_copilot_login", \{ code, skipAgents: skip, providerId \}, title, false, \{ background: true \}\)/);
  assert.match(providers, /BROWSER_LOGIN_COMMANDS\[kind\], skip \|\| providerId \? \{ skipAgents: skip, providerId \} : undefined, title, false, \{ background: true \}\)/);
  assert.match(providers, /invoke\("cancel_gateway_login"\)/);
  assert.match(providers, /<DeviceCodeDialog code=\{deviceCode\} notify=\{notify\} onCancel=\{cancel\} \/>/);
  assert.match(providers, /<LoginPendingBar /);
  const ui = read("gateway-ui.tsx");
  assert.match(ui, /if \(!options\.background\) setBusy\(key\);/);
  assert.match(ui, /if \(result\.status === "cancelled"\) return false;/);
  const lib = read("../src-tauri/src/lib.rs");
  assert.match(lib, /gateway_commands::cancel_gateway_login,/);
  const commands = read("../src-tauri/src/gateway_commands.rs");
  assert.match(commands, /pub fn cancel_gateway_login\(\)/);
  for (const name of ["login_gateway_chatgpt", "finish_gateway_copilot_login", "login_gateway_grok", "login_gateway_chatgpt_api"]) {
    const start = commands.indexOf(`pub async fn ${name}(`);
    const body = commands.slice(start, commands.indexOf("\n}\n", start));
    assert.match(body, /cancellable_login\(async move \{/, name);
    assert.match(body, /login_response\(outcome, &before\)\.await/, name);
  }
});

test("本机订阅导入读取具名 start，再将原始登录状态交给完成命令", () => {
  const providers = read("GatewayProviders.tsx");
  const login = providers.slice(providers.indexOf("const loginSubscription = async"), providers.indexOf("/** 登录订阅账号："));
  assert.match(login, /"start_gateway_subscription_login", \{ kind: item\.id, method, input \}/);
  assert.match(login, /if \(result\.status !== "ok"\)/);
  assert.match(login, /if \(!result\.start\)/);
  assert.match(login, /start = result\.start;/);
  assert.doesNotMatch(login, /result\.payload/, "CommandResult 把结果摊平，不能再从 payload 取登录状态");
  assert.match(login, /"finish_gateway_subscription_login", \{ kind: item\.id, start, skipAgents: skip, providerId \}/);
  const preview = read("../web-preview/tauri-web-shim.ts");
  const shimStart = preview.slice(preview.indexOf('case "start_gateway_subscription_login":'), preview.indexOf('case "finish_gateway_subscription_login":'));
  assert.match(shimStart, /return ok\(\{ start: \{/);
  assert.doesNotMatch(shimStart, /payload:/);
});

test("「挑选」弹层挂在 body 上，紧凑规则用 .gw-portal 前缀", () => {
  assert.match(read("GatewayPage.css"), /\.gw-portal \.gw-select-item \{/);
  assert.doesNotMatch(read("styles.css"), /\.shell \.gw-select-item/);
});

test("模型选择器顶部的供应商按钮是筛选，不是滚动到那一段", () => {
  const source = read("GatewayAgents.tsx");
  assert.match(source, /onClick=\{\(\) => pickScope\(\{ section: section\.key \}\)\}/);
  assert.match(source, /pickerSections\(payload, query, avatarOf, exclude, skipGroup, sectionOnly,/);
  assert.match(source, /if \(sectionOnly\) return all\.filter\(\(section\) => section\.key === sectionOnly \|\| section\.key === "custom"\)/, "自定义组由 pickerSections 按供应商限定");
  assert.doesNotMatch(source, /scrollTop = node\.offsetTop/);
});

test("上下文窗口按模型在共享供应商里填，Agent 页只留兜底的默认窗口", () => {
  const providers = read("GatewayProviders.tsx");
  assert.match(providers, /"save_gateway_provider_windows", \{ id: entry\.id, windows: modelWindows, fallback, autoCompact \}/);
  const dialog = read("ProviderWindowsDialog.tsx");
  assert.match(dialog, /next\[model\] = windowText\(match\.context\)/, "按公开资料填写用 models.dev 的 limit.context");
  assert.match(read("GatewayAgents.tsx"), /title=\{t\("默认窗口"\)\}/);
});

test("生图模型在 Agent 接入里按 Agent 选；共享供应商按模型改思考等级，存的是和直连模式同格式的模型资料", () => {
  const agents = read("GatewayAgents.tsx");
  assert.match(agents, /"save_gateway_image_model", \{ agent, model: next \}/);
  assert.match(agents, /"save_gateway_image_inline", \{ agent, enabled: !inlineUrls \}/, "生图链接转数据可以按 Agent 关掉");
  assert.match(agents, /\{ value: "off", label: t\("关闭"\)/);
  assert.match(agents, /agent\.agent === "codex" \? <ImageModelRow/, "目前只有 Codex 会发生图请求");
  assert.doesNotMatch(read("GatewayPage.tsx"), /save_gateway_image_model/, "本地服务设置里不再有全局的生图模型");
  assert.match(read("GatewayProviders.tsx"), /const chatModels = entry\.models\.filter/, "供应商详情里生图模型单独一行");
  const dialog = read("ProviderReasoningDialog.tsx");
  assert.match(dialog, /setModelReasoningLevelsForSlug\(current, model, levels, defaultLevel\)/);
  assert.match(dialog, /invoke<ReasoningResult>\("gateway_provider_reasoning", \{ id: entry\.id \}\)/);
  assert.match(read("GatewayProviders.tsx"), /"save_gateway_provider_metadata", \{ id: entry\.id, modelMetadata \}/);
});

test("用量与请求日志并成一页：两个页签各是一条路由，统计表点一行跳到请求并筛选", () => {
  const app = readAppSource();
  assert.match(app, /route === "gatewayUsage" \|\| route === "requestLog" \? <UsageTabs onChange=\{\(next\) => void navigate\(next\)\} value=\{route\} \/> : null/);
  assert.match(app, /match: \["gatewayUsage", "requestLog"\]/, "在请求页签时侧栏「用量」也是选中");
  assert.match(app, /useEffect\(\(\) => onOpenRequestLog\(\(focus\) => \{/);
  assert.match(read("GatewayUsage.tsx"), /onClick=\{\(\) => openRequestLog\(split === "agent"/);
  assert.match(read("GatewayUsage.tsx"), /\{ relayId: group\.key, relayLabel: maskAccountName\(group\.label\), range \}/, "按供应商 id 精确筛，时间段跟着统计页");
  assert.match(read("GatewayUsage.tsx"), /\{ model: group\.key, range \}/);
  assert.match(app, /const args = silent && cursorRef\.current \? \{ \.\.\.filterRef\.current, cursor: cursorRef\.current \} : filterRef\.current;/, "时间段、供应商、模型在后端筛，先截 300 条再筛会漏；自动刷新带游标只读新增");
  assert.match(app, /invoke<RequestLogsResult>\("load_request_logs", args\)/);
  assert.match(app, /entry\.statusCode \|\| \(entry\.success \? "OK" : "ERR"\)/);
  assert.match(read("GatewayPage.tsx"), /<TopbarActions>\{tab === "usage" \? null : refreshButton\}<\/TopbarActions>/, "用量页签只留一个刷新");
});

test("统计里点「未知」供应商：请求页按「无供应商」筛，不退化成不筛（null）", () => {
  // 「全部供应商」：没有筛选，后端不收到任何供应商条件。
  assert.equal(relayFilterFromFocus({}), null);
  assert.deepEqual(relayFilterArgs(null), { relayId: null, relayUnknown: false });

  // 「未知」行的 relayId 是空串：必须得到一个筛选状态，而不是 null。
  const unknown = relayFilterFromFocus({ relayUnknown: true, relayLabel: "未知" });
  assert.notEqual(unknown, null, "「未知」和「全部供应商」是两种筛选状态");
  assert.equal(unknown?.unknown, true);
  assert.deepEqual(relayFilterArgs(unknown), { relayId: null, relayUnknown: true });
  assert.notDeepEqual(relayFilterArgs(unknown), relayFilterArgs(null));
  // 即使带着空 relayId 进来也一样，不能被 `relayId ? … : null` 吞掉。
  assert.notEqual(relayFilterFromFocus({ relayId: "", relayUnknown: true }), null);

  // 普通供应商仍按 id 精确筛，不带「未知」标记。
  const named = relayFilterFromFocus({ relayId: "relay-a", relayLabel: "供应商 A" });
  assert.deepEqual(named, { id: "relay-a", label: "供应商 A" });
  assert.deepEqual(relayFilterArgs(named), { relayId: "relay-a", relayUnknown: false });

  const usage = read("GatewayUsage.tsx");
  assert.match(usage, /\{ relayUnknown: true, relayLabel: t\("未知"\), range \}/, "空 key 的供应商行点击带「未知」标记");
  const app = readAppSource();
  assert.match(app, /useState<RelayFilter \| null>\(\(\) => relayFilterFromFocus\(initialFocus\)\)/);
  assert.match(app, /\.\.\.relayFilterArgs\(relayFilter\),/, "「未知」要把 relayUnknown 传给 load_request_logs");
  assert.doesNotMatch(app, /relayId: relayFilter\?\.id \?\? null/, "不能再用 relayFilter?.id 拼参数，空 id 会变成不筛");
});

test("启动落在首页（赞助商推荐），不落在上次那个 Agent 的概览", () => {
  const app = readAppSource();
  const body = app.slice(app.indexOf("function loadInitialRoute(): Route {"), app.indexOf("function initialTourOpen"));
  assert.match(body, /return "home";\r?\n\}/);
  assert.doesNotMatch(body, /return "overview"/);
});

test("保存之后才回来的轮询结果作废；新手引导的 Esc 走 Esc 栈", () => {
  const store = read("gateway-store.ts");
  assert.match(store, /generation \+= 1;/, "推新数据时版本加一");
  assert.match(store, /if \(started === generation\) \{/, "共享数据的轮询丢掉旧答复");
  const page = read("GatewayPage.tsx");
  assert.doesNotMatch(page, /invoke<GatewayResult>\("load_gateway"\)/, "本地服务页不再自己读：回前台刷新和路由页轮询都走共享存储（丢旧答复见 gateway-store.test.ts）");
  assert.match(page, /refreshGateway\(\)/);
  const tour = read("OnboardingTour.tsx");
  assert.match(tour, /useEscapeLayer\(true, \(\) => onClose\(false\)\)/);
  assert.doesNotMatch(tour, /event\.key === "Escape"/, "不再自己监听 Esc");
});


test("更换 token 先确认（危险操作），写明谁要跟着改；换完给「复制新 token」", () => {
  const page = read("GatewayPage.tsx");
  const rotate = page.slice(page.indexOf("const rotate = async"), page.indexOf("const keyRotationHint"));
  assert.match(rotate, /await appConfirm\(/);
  assert.match(rotate, /danger: true/);
  assert.match(rotate, /手动填过旧 token 的地方/);
  assert.ok(rotate.indexOf("if (!ok) return;") < rotate.indexOf("\"rotate_gateway_token\""), "确认之后才调用");
  assert.match(page, /onClick=\{\(\) => void rotate\(agent\.agent, agent\.name\)\}/);
  assert.match(page, /rotated === agent\.agent && binding\?\.token/);
});

test("网关弹窗走 useModalShell：标题作无障碍名称，组编辑器改过后关闭先确认；挂在 body 上的浮层不被外层焦点圈拉走", () => {
  const page = read("GatewayPage.tsx");
  const editor = page.slice(page.indexOf("function GroupEditor("));
  assert.match(editor, /const dirty = pattern\.trim\(\) !== "" \|\| JSON\.stringify\(\[name, mode, sticky, members, imageInputModel\]\) !== initial;/);
  assert.match(editor, /<strong id=\{titleId\}>/);
  assert.match(editor, /onClick=\{\(\) => void requestClose\(\)\} size="sm" type="button" variant="ghost">\{t\("取消"\)\}/);
  assert.match(editor, /<Input autoFocus data-autofocus /, "焦点圈先落到名称输入框，不是右上角的关闭");
  const providers = read("GatewayProviders.tsx");
  for (const name of ["function ProviderCatalog(", "function ImportDialog(", "function DeviceCodeDialog("]) {
    const body = providers.slice(providers.indexOf(name), providers.indexOf("\n}\n", providers.indexOf(name)));
    assert.match(body, /<strong id=\{titleId\}>/, name);
    assert.match(body, /\{\.\.\.dialogProps\}/, name);
  }
  assert.match(read("GatewayAgents.tsx"), /<div aria-modal="true" className=\{`gw-popover gw-portal \$\{className\}`\} ref=\{panelRef\} role="dialog"/);
});

test("路由页成员状态按数据算一次，组卡片按内容判断重渲染；请求流没变不换新数组", () => {
  const page = read("GatewayPage.tsx");
  assert.match(page, /const views = useMemo\(\s*\(\) => memberViews\(payload,/);
  assert.match(page, /const GroupCard = memo\(function GroupCard\(/);
  assert.match(page, /\}, sameGroupCard\);/);
  const member = page.slice(page.indexOf("function RouteMember("), page.indexOf("const body = ("));
  assert.doesNotMatch(member, /memberTarget\(|dispatchStatus\(|speedOf\(/, "成员行不再自己扫池子");
  assert.match(read("RequestFlow.tsx"), /setEntries\(\(previous\) => keepIfSame\(previous, next\)\);/);
});

test("网关设置不再把说明原样再放一份悬停提示；模型选择器、批量添加是真正的列表框，方向键能走", () => {
  const page = read("GatewayPage.tsx");
  for (const hint of ["keyRotationHint", "restoreHint", "suffixHint", "websocketHint", "discoveryHint"]) {
    assert.doesNotMatch(page, new RegExp(`tooltip=\\{${hint}\\}`), hint);
  }
  assert.equal(page.match(/默认让子智能体继承父回合的模型和供应商/g)?.length, 1);
  assert.match(read("i18n-en.ts"), /"添加直连供应商": "Add direct provider",/);
  const ui = read("gateway-ui.tsx");
  assert.match(ui, /export function moveOptionFocus\(container: HTMLElement, key: string\): boolean/);
  const agents = read("GatewayAgents.tsx");
  assert.match(agents, /role="listbox">\{section\.items\.map/);
  assert.match(agents, /className="gw-mp-list" onKeyDown=\{\(event\) => \{ if \(moveOptionFocus\(event\.currentTarget, event\.key\)\) event\.preventDefault\(\); \}\}/);
  const batch = page.slice(page.indexOf("function BatchMemberPicker("), page.indexOf("function GroupEditor("));
  assert.match(batch, /role="listbox"/);
  assert.match(batch, /moveOptionFocus\(listRef\.current, "Home"\)/);
});
