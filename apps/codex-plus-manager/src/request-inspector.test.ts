import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { action, entry, find, gatewayData, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";
import { maskRequestText, requestPathLabel } from "./request-log-privacy.ts";

const settle = () => new Promise<void>(resolve => setImmediate(resolve));
function dialog(ui: ReturnType<typeof gatewayUI>) {
  const host = ui.mount(ui.AppDialogHost)();
  assert.ok(host);
  return ui.mount(host)();
}

test("开启抓包先说明正文、内存上限和清除时机，取消不写，关闭不重复询问", async () => {
  const writes: boolean[] = [];
  const ui = gatewayUI(async (command, args) => {
    assert.equal(command, "request_inspect_request");
    if (args.action === "status") return { status: "ok", enabled: writes.at(-1) ?? false };
    assert.equal(args.action, "setEnabled");
    writes.push(args.payload.enabled);
    return { status: "ok", enabled: args.payload.enabled };
  });
  const render = ui.mount(ui.RequestLogScreen);
  const toggle = () => find(render(), p => p.label === "报文抓包").props;
  toggle().onToggle();
  assert.equal(toggle().disabled, true);
  const prompt = dialog(ui);
  for (const part of ["请求和响应正文", "对话历史", "密钥", "内存", "80 条", "192 KiB", "没有固定过期时间", "进程退出", "关闭只停止新采集"]) {
    assert.ok(text(prompt).includes(part), part);
  }
  action(prompt, "取消").onClick();
  await settle();
  assert.deepEqual(writes, []);
  assert.equal(toggle().on, false);
  toggle().onToggle();
  action(dialog(ui), "开启抓包").onClick();
  await settle();
  assert.equal(toggle().on, true);
  toggle().onToggle();
  await settle();
  assert.deepEqual(writes, [true, false]);
  assert.equal(ui.mount(ui.AppDialogHost)(), null);
});

test("抓包写入跨页共享，旧状态回执无法盖回，手动刷新读取实际开关", async () => {
  let enabled = false;
  let finishWrite!: () => void;
  let finishRead!: (result: object) => void;
  let first = true;
  const ui = gatewayUI(async (command, args) => {
    if (command === "load_request_logs") return { status: "ok", entries: [] };
    assert.equal(command, "request_inspect_request");
    if (args.action === "setEnabled") {
      await new Promise<void>(resolve => { finishWrite = resolve; });
      enabled = args.payload.enabled;
    } else if (first) {
      first = false;
      return new Promise<object>(resolve => { finishRead = resolve; });
    }
    return { status: "ok", enabled };
  });
  const firstView = ui.mount(ui.RequestLogScreen);
  const toggle = (view: () => unknown) => find(view(), p => p.label === "报文抓包").props;
  find(firstView(), p => p.label === "自动刷新").props.onToggle();
  action(firstView(), "刷新").onClick();
  toggle(firstView).onToggle();
  action(dialog(ui), "开启抓包").onClick();
  await settle();
  const second = ui.mount(ui.RequestLogScreen);
  assert.equal(toggle(second).disabled, true);
  finishWrite();
  await settle();
  assert.equal(toggle(second).on, true);
  assert.equal(toggle(second).disabled, false);
  finishRead({ status: "ok", enabled: false });
  await settle();
  assert.equal(toggle(second).on, true);
  enabled = false;
  find(second(), p => p.label === "自动刷新").props.onToggle();
  action(second(), "刷新").onClick();
  await settle();
  assert.equal(toggle(second).on, false);
});

test("未知模型下钻只查缺少模型的记录，移除标签后恢复全部模型", async () => {
  const requests: Array<{ model: string | null; modelUnknown: boolean }> = [];
  const ui = gatewayUI(async (command, args) => {
    if (command === "load_request_logs") requests.push(args);
    return { status: "ok", enabled: false, entries: [] };
  });
  const render = ui.mount(ui.RequestLogScreen, { initialFocus: { model: "" } });
  find(render(), p => p.label === "自动刷新").props.onToggle();
  action(render(), "刷新").onClick();
  await settle();
  action(render(), "模型：未知").onClick();
  action(render(), "刷新").onClick();
  await settle();
  assert.deepEqual(requests.map(({ model, modelUnknown }) => [model, modelUnknown]), [
    [null, true], [null, false],
  ]);
});

const pool = [
  { id: "a", name: "原站", models: ["model-a"] },
  { id: "b", name: "对照站", models: ["model-b"] },
];
const body = (content: string) => ({ content, bytes: content.length, truncated: false });
const capture = {
  id: "fixture", method: "POST", path: "/v1/responses?key=fixture-private", relayId: "a", relayName: "原站",
  model: "alias", upstreamModel: "model-a", inboundRequest: body('{"model":"alias","input":"history-fixture"}'),
  outboundRequest: body('{"model":"model-a","input":"history-fixture"}'),
};

test("展开项运行中和结束后均可刷新，迟到的旧分片不覆盖终态或重放草稿", async () => {
  const reads: Array<(result: object) => void> = [];
  let effect!: import("react").EffectCallback;
  const ui = gatewayUI(async (command, args) => {
    assert.equal(command, "request_inspect_request");
    assert.equal(args.action, "getCapture");
    return new Promise<object>(resolve => reads.push(resolve));
  }, { useEffect: next => { effect = next; } });
  const props = { requestId: capture.id, pool, refreshKey: "running:1" };
  const render = ui.mount(ui.RequestBodyInspector, props);
  let cleanup: ReturnType<typeof effect> = undefined;
  const refresh = (version: string) => {
    props.refreshKey = version;
    render();
    cleanup?.();
    cleanup = effect();
  };
  refresh("running:1");
  reads[0]({ capture: { ...capture, relayId: "", upstreamModel: "" } });
  await settle();
  action(render(), "一键重放").onClick();
  const draft = () => find(render(), p => p["aria-label"] === "重放请求体 JSON").props;
  const edited = '{"input":"edited"}';
  draft().onChange({ target: { value: edited } });
  action(render(), "直连指定供应商对比").onClick();
  const provider = () => find(render(), p => p.ariaLabel === "选择目标供应商").props;
  refresh("running:2");
  reads[1]({ capture });
  await settle();
  assert.equal(provider().value, "a");
  provider().onChange("b");
  refresh("running:3");
  refresh("finished:4");
  reads[3]({ capture: { ...capture, downstreamResponse: body("final-response") } });
  await settle();
  reads[2]({ capture: { ...capture, downstreamResponse: body("old-response") } });
  await settle();
  assert.equal(draft().value, edited);
  assert.equal(provider().value, "b");
  action(render(), "下游响应").onClick();
  action(render(), "查看正文").onClick();
  assert.match(text(render()), /final-response/);
  assert.doesNotMatch(text(render()), /old-response/);
  props.requestId = "another";
  assert.doesNotMatch(text(render()), /final-response/);
});

test("日志刷新仅向已展开的详情传递新的抓包版本", async () => {
  let state = "running";
  const ui = gatewayUI(async (command) => {
    if (command === "request_inspect_request") return { status: "ok", enabled: true };
    return { status: "ok", entries: [{ ...capture, state }, { ...capture, id: "other", state }] };
  });
  const render = ui.mount(ui.RequestLogScreen);
  find(render(), p => p.label === "自动刷新").props.onToggle();
  const refresh = async () => {
    action(render(), "刷新").onClick();
    await settle();
  };
  const row = (id = capture.id) => find(render(), p => p.entry?.id === id);
  await refresh();
  row().props.onToggle(capture.id);
  const key = () => {
    const expanded = ui.mount((row().type as any).type, row().props)();
    return find(expanded, p => p.requestId === capture.id).props.refreshKey;
  };
  const initial = key();
  await refresh();
  assert.notEqual(key(), initial);
  state = "finished";
  await refresh();
  assert.match(key(), /^finished:/);
  assert.equal(row("other").props.captureRevision, 0);
});

async function inspector(patch: Record<string, unknown> = {}) {
  const calls: any[] = [];
  let cleanup: (() => void) | undefined;
  let resolveResult!: (result: object) => void;
  const result = new Promise<object>(resolve => { resolveResult = resolve; });
  const ui = gatewayUI(async (command, args) => {
    assert.equal(command, "request_inspect_request");
    if (args.action === "getCapture") return { capture: { ...capture, ...patch } };
    assert.equal(args.action, "replay");
    calls.push(args.payload);
    return result;
  }, { useEffect: effect => {
    if (!cleanup) cleanup = effect() || undefined;
  } });
  const props = { requestId: capture.id, pool };
  const render = ui.mount(ui.RequestBodyInspector, props);
  render();
  await settle();
  const click = (name: string) => action(render(), name).onClick();
  const finish = () => resolveResult({ result: { statusCode: 200, durationMs: 20, responseBody: '{"token":"fixture-private"}', targetLabel: "ok", replayedPath: capture.path } });
  return { ui, calls, props, render, click, finish, unmount: () => cleanup?.() };
}

test("报文复制不可用时提示检查权限，仍可继续查看或手动复制", async () => {
  const { render, click } = await inspector();
  click("查看正文");
  await click("复制");
  assert.match(text(render()), /复制失败，请检查剪贴板权限/);
  assert.ok(action(render(), "收起正文"));
  assert.ok(action(render(), "复制"));
});

test("再次重放后不沿用上次响应的复制失败提示", async () => {
  const { ui, render, click, finish } = await inspector();
  click("一键重放");
  const replay = click("发送重放");
  action(dialog(ui), "确认发送").onClick();
  finish();
  await replay;
  await click("复制响应");
  assert.match(text(render()), /复制失败，请检查剪贴板权限/);
  const next = click("发送重放");
  action(dialog(ui), "确认发送").onClick();
  await next;
  assert.ok(action(render(), "复制响应"));
  assert.doesNotMatch(text(render()), /复制失败/);
});

test("折叠正文时分别核实入站与出站终端工具，不泄露自定义名称或从对话内容猜测", async () => {
  const { render, click } = await inspector({
    inboundRequest: body(JSON.stringify({ input: "write_stdin", tools: [
      { type: "function", name: "exec_command" }, { type: "namespace", name: "private-name" },
    ] })),
    outboundRequest: body(JSON.stringify({ messages: [], tools: [
      { type: "function", function: { name: "shell_command", description: "private-definition" } },
    ] })),
  });
  assert.match(text(render()), /工具声明 2 项 · 终端工具：exec_command/);
  assert.doesNotMatch(text(render()), /write_stdin|private-name|shell_command/);
  click("出站请求");
  assert.match(text(render()), /工具声明 1 项 · 终端工具：shell_command/);
  assert.doesNotMatch(text(render()), /private-definition|exec_command/);
  const incomplete = await inspector({ inboundRequest: { ...body('{"tools":[]}'), truncated: true } });
  assert.match(text(incomplete.render()), /无法确认工具列表/);
  assert.doesNotMatch(text(incomplete.render()), /未识别到/);
});

test("网关确认区分原上游与当前路由，修改正文后重新确认，双击只发一次模拟命令", async () => {
  const { ui, calls, render, click, finish } = await inspector();
  assert.doesNotMatch(text(render()), /history-fixture/);
  click("一键重放");
  const send = action(render(), "发送重放").onClick;
  const first = send();
  void send();
  const prompt = dialog(ui);
  assert.match(text(prompt), /原站.*model-a[\s\S]*请求模型：alias.*当前路由[\s\S]*原请求正文[\s\S]*对话历史.*费用/);
  assert.doesNotMatch(text(prompt), /history-fixture|fixture-private/);
  assert.deepEqual(calls, []);
  action(prompt, "取消").onClick();
  await first;
  assert.equal(ui.mount(ui.AppDialogHost)(), null);
  const changed = '{"model":"edited","input":"history-fixture"}';
  find(render(), p => p["aria-label"] === "重放请求体 JSON").props.onChange({ target: { value: changed } });
  const replay = click("发送重放");
  assert.match(text(dialog(ui)), /请求模型：edited[\s\S]*修改后的正文/);
  assert.deepEqual(calls, []);
  action(dialog(ui), "确认发送").onClick();
  await settle();
  void send();
  assert.equal(action(render(), "正在发送重放…").disabled, true);
  assert.deepEqual(calls, [{ id: "fixture", mode: "gateway", overrideBody: changed }]);
  finish();
  await replay;
  assert.doesNotMatch(text(render()), /fixture-private/);
  assert.equal(action(render(), "发送重放").disabled, false);
});

test("直连即使目标未变也需确认，换供应商后预览与发送参数一致", async () => {
  const { ui, calls, props, render, click, finish } = await inspector();
  click("一键重放");
  click("直连指定供应商对比");
  const first = click("发送重放");
  assert.match(text(dialog(ui)), /直连目标未更改/);
  action(dialog(ui), "取消").onClick();
  await first;
  find(render(), p => p.ariaLabel === "选择目标供应商").props.onChange("b");
  props.pool = pool.slice();
  const replay = click("发送重放");
  assert.match(text(dialog(ui)), /直连供应商：对照站.*目标模型：model-b[\s\S]*直连目标已更改/);
  assert.deepEqual(calls, []);
  action(dialog(ui), "确认发送").onClick();
  finish();
  await replay;
  assert.deepEqual(calls, [{ id: "fixture", mode: "direct", relayId: "b", upstreamModel: "model-b" }]);
});

test("原供应商消失时不默认直连其他站，确认期间离开详情也不发送", async () => {
  const { ui, calls, render, click, unmount } = await inspector({ relayId: "gone" });
  click("一键重放");
  click("直连指定供应商对比");
  assert.equal(action(render(), "发送重放").disabled, true);
  click("经本地网关重放");
  const pending = click("发送重放");
  unmount();
  action(dialog(ui), "确认发送").onClick();
  await pending;
  assert.deepEqual(calls, []);
});

test("请求头、正文、对比和重放编辑器不显示凭据，脱敏占位符和截断正文不发出", async () => {
  const { render, click, calls } = await inspector({
    inboundHeaders: { Authorization: "fixture-private", Cookie: "fixture-private", Accept: "application/json" },
    inboundRequest: body('{"input":[{"apiKey":"fixture-private"}]}'),
    outboundRequest: body('{"token":"fixture-private"}'),
    outboundUrl: "https://user:fixture-private@example.test/v1?key=fixture-private",
  });
  const check = () => {
    for (const node of nodes(render())) {
      assert.doesNotMatch([text(node), node.props.title, node.props.value].join(" "), /fixture-private/);
    }
  };
  click("查看正文");
  click("入站请求头 (1)");
  check();
  click("出站请求");
  click("查看正文");
  check();
  click("转换对比");
  check();
  assert.ok(find(render(), p => p["data-stage"] === "入站请求"));
  assert.ok(find(render(), p => p["data-stage"] === "出站请求"));
  click("一键重放");
  check();
  assert.equal(action(render(), "发送重放").disabled, true);
  await click("发送重放");
  assert.deepEqual(calls, []);
  const truncated = await inspector({ inboundRequest: { ...body("{}"), truncated: true } });
  truncated.click("一键重放");
  assert.equal(action(truncated.render(), "发送重放").disabled, true);
});

test("文本、截断 JSON、SSE、路径与错误摘要过滤常见凭据，保留用量字段", () => {
  for (const sample of ["Authorization: Bearer fixture-private", "Cookie: id=fixture-private", 'data: {"access_token":"fixture-private"}', '{"api_key":"fixture-private', '{"message":"https://example.test/?token=fixture-private"}']) {
    assert.doesNotMatch(maskRequestText(sample), /fixture-private/);
  }
  assert.equal(requestPathLabel("/v1/chat?other=fixture-private#private"), "/v1/chat");
  assert.equal(maskRequestText('{"input_tokens": 5, "max_tokens": 6}'), '{"input_tokens": 5, "max_tokens": 6}');
});

test("请求日志区分缓存未上报、零值和部分命中，耗时取整时向分钟进位", async () => {
  const ui = gatewayUI(async () => ({ status: "ok", entries: [{ ...capture, success: true }] }));
  const render = ui.mount(ui.RequestLogScreen);
  find(render(), p => p.label === "自动刷新").props.onToggle();
  action(render(), "刷新").onClick();
  await settle();
  const row = find(render(), p => p.entry?.id === capture.id);
  const draw = (cachedTokens: number, cachedTokensKnown?: boolean) => ui.mount((row.type as any).type, {
    ...row.props,
    entry: {
      ...row.props.entry, durationMs: 119_800, firstTokenMs: 59_980,
      usage: { inputTokens: 100_000, outputTokens: 14, cachedTokens, cachedTokensKnown },
    },
  })();
  const cache = (count: number, known?: boolean) => find(draw(count, known), p => p.className === "request-log-cache");
  assert.equal(text(cache(0)), "-");
  assert.equal(text(cache(0, false)), "-");
  assert.equal(text(cache(0, true)), "00%");
  assert.equal(text(cache(1, true)), "1<0.1%");
  assert.equal(text(cache(99_999)), "100.0k>99.9%");
  assert.equal(text(cache(100_000, true)), "100.0k100%");
  assert.equal(cache(99_999).props.title, "99,999");
  const time = find(draw(0), p => p.className === "request-log-duration");
  assert.equal(text(time), "2m0s首字 1m0s");
});

test("展开失败日志优先显示脱敏摘要，错误详情、悬停提示和路径不回显凭据", async () => {
  const ui = gatewayUI(async command => {
    assert.equal(command, "load_request_logs");
    return { status: "ok", entries: [{
      ...capture, statusCode: 401, success: false, attempts: 1, durationMs: 100, autoRetries: 0,
      error: '{"error":{"message":"unauthorized Bearer fixture-private"}}',
      retryReasons: ["token=fixture-private"], attemptDetails: [{ attempt: 1, message: "apiKey=fixture-private" }],
    }] };
  });
  const render = ui.mount(ui.RequestLogScreen);
  find(render(), p => p.label === "自动刷新").props.onToggle();
  action(render(), "刷新").onClick();
  await settle();
  const row = find(render(), p => p.entry?.id === capture.id);
  const expanded = ui.mount((row.type as any).type, { ...row.props, expanded: true })();
  assert.match(text(expanded), /复制脱敏摘要[\s\S]*请求 ID[\s\S]*查看错误详情[\s\S]*复制错误详情/);
  assert.match(text(expanded), /unauthorized/);
  assert.doesNotMatch(text(expanded), /fixture-private/);
  assert.ok(nodes(expanded).every(node => !node.props.title?.includes("fixture-private")));
});

test("清空成功后重读失败也移除旧请求和展开报文，清空被拒绝时保留原记录", async () => {
  let cleared = false;
  let allowClear = false;
  const ui = gatewayUI(async command => {
    if (command === "clear_request_logs") {
      cleared = allowClear;
      return cleared ? { status: "ok" } : { status: "failed", message: "文件正被占用" };
    }
    assert.equal(command, "load_request_logs");
    if (cleared) throw new Error("读取中断");
    return { status: "ok", entries: [{ ...capture, success: true }], more: true };
  });
  const render = ui.mount(ui.RequestLogScreen);
  find(render(), p => p.label === "自动刷新").props.onToggle();
  action(render(), "刷新").onClick();
  await settle();
  const row = () => nodes(render()).find(node => node.props.entry?.id === capture.id);
  row()!.props.onToggle(capture.id);
  for (allowClear of [false, true]) {
    action(render(), "清空日志").onClick();
    action(dialog(ui), "清空").onClick();
    await settle();
    if (!allowClear) assert.equal(row()!.props.expanded, true);
  }
  assert.equal(row(), undefined);
  assert.doesNotMatch(text(render()), /只显示最近/);
  assert.ok(find(render(), p => p.detail === "读取中断"));
});

test("中断请求时阻止重复操作，失败后可重试，复制失败也给出提示", async () => {
  let reads = 0;
  const ui = gatewayUI(async command => {
    if (command === "cancel_request_log_live") return { status: "failed", message: "该请求已结束或不存在。" };
    assert.equal(command, "load_request_logs");
    reads++;
    return { status: "ok", entries: [{ ...capture, state: "running" }] };
  });
  const render = ui.mount(ui.RequestLogScreen);
  find(render(), p => p.label === "自动刷新").props.onToggle();
  action(render(), "刷新").onClick();
  await settle();
  const row = find(render(), p => p.entry?.id === capture.id);
  const draw = ui.mount((row.type as any).type, { ...row.props, expanded: true });
  action(draw(), "取消").onClick({ stopPropagation() {} });
  assert.equal(action(draw(), "正在取消…").disabled, true);
  await settle();
  assert.equal(action(draw(), "取消").disabled, false);
  assert.match(text(render()), /该请求已结束或不存在/);
  assert.equal(reads, 1);
  action(draw(), "复制请求 ID").onClick({ stopPropagation() {} });
  await settle();
  assert.match(text(render()), /检查剪贴板权限/);
});

test("昨天按本地日历标注全天，窄屏筛选可换行，单栏对比标注阶段", () => {
  const ui = gatewayUI();
  const page = ui.mount(ui.RequestLogScreen, { initialFocus: { range: "yesterday" } })();
  const yesterday = new Date();
  yesterday.setDate(yesterday.getDate() - 1);
  assert.ok(text(page).includes(`本地时间 ${yesterday.toLocaleDateString("zh-CN")} 全天`));
  const css = (file: string) => readFileSync(new URL(file, import.meta.url), "utf8");
  assert.match(css("cx-pages-gateway.css"), /\.request-log-page [^{]*\.cx-filters[^{}]*\{[^}]*flex-wrap: wrap/);
  assert.match(css("RequestBodyInspector.css"), /@container[\s\S]*\.rbi-diff-row\s*\{\s*grid-template-columns: minmax\(0, 1fr\);[\s\S]*content: attr\(data-stage\)/);
});

test("供应商改名后，请求日志来源列、筛选标签、详情与搜索均解析当前名称并兼容旧名称与已删除供应商", async () => {
  const renamedEntry = {
    ...capture,
    id: "renamed-1",
    relayId: "old-provider",
    relayName: "旧供应商名",
    statusCode: 200,
    success: true,
    attempts: 1,
    durationMs: 120,
    autoRetries: 0,
  };
  const deletedEntry = {
    ...capture,
    id: "deleted-2",
    relayId: "gone-provider",
    relayName: "已删旧站",
    statusCode: 200,
    success: true,
    attempts: 1,
    durationMs: 90,
    autoRetries: 0,
  };
  const legacyEntry = {
    ...capture,
    id: "legacy-3",
    relayId: "legacy-id",
    relayName: "",
    statusCode: 200,
    success: true,
    attempts: 1,
    durationMs: 80,
    autoRetries: 0,
  };
  const ui = gatewayUI(async command => {
    if (command === "load_request_logs") {
      return { status: "ok", entries: [renamedEntry, deletedEntry, legacyEntry] };
    }
    return { status: "ok" };
  });
  ui.publishGatewayPayload(gatewayData(entry("old-provider", { name: "新供应商名" })));
  const render = ui.mount(ui.RequestLogScreen, {
    initialFocus: { relayId: "old-provider", relayLabel: "旧供应商名" },
  });
  find(render(), p => p.label === "自动刷新").props.onToggle();
  action(render(), "刷新").onClick();
  await settle();

  // 供应商筛选标签应解析当前名称，而不是停留于旧快照
  const chip = find(render(), p => p.className === "request-log-chip");
  assert.match(text(chip), /供应商：新供应商名/);

  // 来源列与展开详情：存在供应商显示新名称，已删除供应商回退快照，无快照回退 ID
  const renamedRow = find(render(), p => p.entry?.id === "renamed-1");
  const renamedRendered = ui.mount((renamedRow.type as any).type, { ...renamedRow.props, expanded: true })();
  assert.match(text(renamedRendered), /新供应商名/);
  assert.doesNotMatch(text(renamedRendered), /旧供应商名/);

  const deletedRow = find(render(), p => p.entry?.id === "deleted-2");
  const deletedRendered = ui.mount((deletedRow.type as any).type, { ...deletedRow.props, expanded: false })();
  assert.match(text(deletedRendered), /已删旧站/);

  const legacyRow = find(render(), p => p.entry?.id === "legacy-3");
  const legacyRendered = ui.mount((legacyRow.type as any).type, { ...legacyRow.props, expanded: false })();
  assert.match(text(legacyRendered), /legacy-id/);

  // 搜索框输入当前名称与旧名称都能命中历史请求
  const toolbar = find(render(), p => typeof p.onQuery === "function");
  toolbar.props.onQuery("新供应商名");
  assert.equal(nodes(render()).filter(node => node.props.entry?.id === "renamed-1").length, 1);
  assert.equal(nodes(render()).filter(node => node.props.entry?.id === "deleted-2").length, 0);

  toolbar.props.onQuery("旧供应商名");
  assert.equal(nodes(render()).filter(node => node.props.entry?.id === "renamed-1").length, 1);

  ui.publishGatewayPayload(gatewayData(entry("old-provider", { name: "新登录账号", source: "login:chatgpt", account: "chatgpt" })));
  const historical = find(render(), p => p.entry?.id === "renamed-1");
  assert.equal(historical.props.provider, "旧供应商名");
});
