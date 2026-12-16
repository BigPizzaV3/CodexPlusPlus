import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { action, find, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";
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
