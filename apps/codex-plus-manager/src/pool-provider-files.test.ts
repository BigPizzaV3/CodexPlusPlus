import assert from "node:assert/strict";
import test from "node:test";
import type { GatewayPoolEntry } from "./gateway-model.ts";
import { action, entry, find, gatewayData, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";

const settle = () => new Promise<void>(resolve => setImmediate(resolve));
const saved = entry("pool-id", { keys: [{ id: "single", name: "", masked: "masked-key" }], responsesFiles: false });
function list(ui: ReturnType<typeof gatewayUI>, provider = saved, mode = "aggregate") {
  const notices: unknown[][] = [];
  const notify = async (...args: unknown[]) => { notices.push(args); };
  const profiles = provider.linkedCodexRelay ? [{
    id: provider.linkedCodexRelay, name: "直连", apiKey: "fake-private", protocol: "chatCompletions", relayMode: "pureApi", imageCompress: true,
  }] : [];
  const view = ui.mount(ui.CodexProviderList, {
    mode, entries: [provider], profiles, payload: gatewayData(provider), form: { relayProfiles: profiles }, actions: {}, busy: null,
    run: ui.makeRun(() => {}, ui.publishGatewayPayload, notify), notify,
  });
  const { items, renderRow } = find(view(), p => p.renderRow).props;
  const row = renderRow(items[0]);
  const host = () => ui.mount(ui.PoolProviderEditHost, find(view(), p => p.dialog && p.onOpen).props)();
  return { notices, row, host };
}

function filesSwitch(tree: any) {
  return find(tree, p => p["aria-label"] === "Files API").props;
}

test("聚合常规表单独立保存 Files API，未确认时不报成功，草稿不会随开关提交或被清掉", async () => {
  const calls: unknown[] = [];
  const ui = gatewayUI(async (command, args) => {
    calls.push([command, args]);
    return { status: "ok", message: "", ...gatewayData(saved) };
  });
  const { row, host, notices } = list(ui);
  action(row, "编辑").onClick();
  const form = ui.mount(find(host(), p => p.form));
  const field = () => find(form(), p => p.entry === saved && p.dirty !== undefined);
  const render = ui.mount(field());
  assert.match(text(render()), /X-Codex-Plus-Files-Provider: pool-id/);
  assert.match(text(render()), /文件内容和文件名/);
  assert.doesNotMatch(text(render()), /masked-key/);
  filesSwitch(render()).onChange();
  find(form(), p => p.value === saved.name).props.onChange({ currentTarget: { value: "编辑中" } });
  await settle();
  assert.deepEqual(calls, [["set_gateway_responses_files", { id: saved.id, enabled: true }]]);
  assert.equal(filesSwitch(render()).checked, false);
  assert.match(text(render()), /未能确认/);
  assert.deepEqual(notices, []);
  assert.ok(find(form(), p => p.value === "编辑中"));
  const dirtySwitch = filesSwitch(ui.mount(field())());
  assert.equal(dirtySwitch.disabled, true);
  dirtySwitch.onChange();
  assert.equal(calls.length, 1);
});

test("后端拒绝时保持已保存的开关状态，隐藏错误中的敏感内容，允许重试", async () => {
  const ui = gatewayUI(async () => ({ status: "failed", message: "private-diagnostic", ...gatewayData(saved) }));
  const { row, host, notices } = list(ui);
  action(row, "Files API").onClick();
  const field = ui.mount(find(host(), p => p.entry === saved));
  filesSwitch(field()).onChange();
  await settle();
  assert.equal(filesSwitch(field()).checked, false);
  assert.equal(filesSwitch(field()).disabled, false);
  assert.match(text(field()), /未能确认/);
  assert.doesNotMatch(text(field()), /private-diagnostic/);
  assert.deepEqual(notices, []);
});

test("直连引用的聚合行用池 ID 开关，成功以返回的池状态为准，失配后仍能关闭", async () => {
  const calls: unknown[] = [];
  const linked = { ...saved, linkedCodexRelay: "direct-id" };
  const ui = gatewayUI(async (command, args) => {
    calls.push([command, args]);
    return { status: "ok", message: "", ...gatewayData({ ...linked, responsesFiles: args.enabled }) };
  });
  for (const current of [linked, { ...linked, protocol: "chatCompletions" as const, responsesFiles: true, keyCount: 2 }]) {
    const { row, host } = list(ui, current);
    action(row, "Files API").onClick();
    const field = ui.mount(find(host(), p => p.entry === current));
    const toggle = filesSwitch(field());
    assert.equal(toggle.disabled, false);
    assert.equal(toggle.checked, current.responsesFiles);
    toggle.onChange();
    await settle();
    assert.equal(ui.getGatewayState().payload.pool[0].responsesFiles, !current.responsesFiles);
    assert.doesNotMatch(text(field()), /未能确认/);
  }
  assert.deepEqual(calls, [true, false].map(enabled => ["set_gateway_responses_files", { id: "pool-id", enabled }]));
});

test("不向账号开放导入或 Files，拒绝多 Key、空 Key、请求头与不安全上游，允许本机回环测试", () => {
  const ui = gatewayUI();
  for (const patch of [{ account: "chatgpt" }, { official: true }]) {
    assert.doesNotMatch(text(list(ui, { ...saved, ...patch }).row), /Files API|复制导入链接/);
  }
  assert.doesNotMatch(text(list(ui, { ...saved, protocol: "gemini" }).row), /Files API/);
  function disabled(patch: Partial<GatewayPoolEntry>) {
    const current = { ...saved, ...patch };
    const { row, host } = list(ui, current);
    action(row, "Files API").onClick();
    return filesSwitch(ui.mount(find(host(), p => p.entry === current))()).disabled;
  }
  assert.ok(disabled({ keyCount: 2 }));
  assert.ok(disabled({ keys: [] }));
  assert.ok(disabled({ customHeaders: [{ key: "Authorization", masked: "masked", value: "" }] }));
  assert.ok(disabled({ baseUrl: "http://example.test" }));
  assert.ok(disabled({ baseUrl: "https://example.test/v1?key=fake" }));
  assert.equal(disabled({ baseUrl: "http://127.0.0.1:4321/v1" }), false);
});

const link = "codexplusplus://v1/import/provider?name=pool-id&baseUrl=https%3A%2F%2Fexample.test&apiKey=YOUR_API_KEY&wireApi=responses&target=pool&model=m&models=m";
test("聚合两类菜单只发送公开字段和占位符，剪贴板写入完成才提示成功", async () => {
  for (const linkedCodexRelay of [null, "direct-id"]) {
    const commands: unknown[] = [], writes: string[] = [];
    const ui = gatewayUI(async (command, args) => {
      commands.push([command, args]);
      return { status: "ok", url: link };
    }, { writeClipboard: async value => { writes.push(value); } });
    const { row, notices } = list(ui, { ...saved, linkedCodexRelay, proxy: "private-proxy" });
    action(row, "复制导入链接").onClick();
    assert.deepEqual(notices, []);
    await settle();
    assert.deepEqual(commands, [["resource_import_request", { action: "buildProviderLink", payload: {
      name: "pool-id", baseUrl: saved.baseUrl, apiKey: "YOUR_API_KEY", wireApi: "responses", targetPool: true, model: "m", modelList: "m",
    } }]]);
    assert.deepEqual(writes, [link]);
    assert.equal(notices[0][2], "ok");
  }
});

test("地址携带凭据、链接生成异常、附带额外凭据或剪贴板拒绝时，不泄露信息也不报成功", async () => {
  let invoked = 0, writes = 0;
  const ui = gatewayUI(async () => {
    invoked++;
    if (invoked === 1) throw Error("private-diagnostic");
    return { status: "ok", url: invoked === 2 ? `${link}&apiKey=private-diagnostic` : link };
  }, { writeClipboard: async () => { writes++; throw Error("private-diagnostic"); } });
  for (const baseUrl of ["https://user:private@example.test", "https://example.test/v1?token=private", "https://example.test/sk-fake", "https://example.test/#private", saved.baseUrl, saved.baseUrl, saved.baseUrl]) {
    const { row, notices } = list(ui, { ...saved, baseUrl });
    action(row, "复制导入链接").onClick();
    await settle();
    assert.equal(notices[0][2], "failed");
    assert.doesNotMatch(JSON.stringify(notices), /private|sk-fake/);
  }
  assert.equal(invoked, 3);
  assert.equal(writes, 1);
});

test("直连行显示具体依赖，菜单可读完整原因，两类代理标明作用域", () => {
  const ui = gatewayUI();
  const { row } = list(ui, { ...saved, linkedCodexRelay: "direct-id" }, "direct");
  assert.match(row.props.detail, /协议转换 · 大图压缩/);
  assert.doesNotMatch(text(row), /Files API|复制导入链接/);
  action(row, "为什么需要 Codex++？").onClick();
  assert.match(ui.mount(ui.AppDialogHost)().props.request.message, /协议转换 · 大图压缩/);
  const direct = ui.mount(ui.DirectProxyField, { proxy: { value: "", error: null, onChange() {} } })();
  assert.match(text(direct), /仅直连/);
  const aggregate = ui.mount(ui.ProviderGatewayProxyFields, { mode: "system", proxy: "" })();
  assert.match(text(aggregate), /聚合模式下经本地服务/);
  assert.equal(nodes(aggregate).filter(n => n.props.role === "radio").length, 3);
});

test("原生上传目标单独确认，不跟随 Files API 自动开启", async () => {
  const calls: unknown[] = [];
  const provider = { ...saved, responsesFiles: true };
  const ui = gatewayUI(async (command, args) => {
    calls.push([command, args]);
    return { status: "ok", message: "", ...gatewayData({ ...provider, responsesFilesDefault: true }) };
  });
  const { row, host } = list(ui, provider);
  action(row, "Files API").onClick();
  const field = ui.mount(find(host(), p => p.entry === provider));
  const toggle = find(field(), p => p["aria-label"] === "设为原生文件上传的默认供应商").props;
  assert.equal(toggle.checked, false);
  assert.match(text(field()), /包括视频/);
  toggle.onChange();
  await settle();
  assert.deepEqual(calls, [["set_gateway_responses_files", { id: saved.id, enabled: true, defaultUpload: true }]]);
  assert.doesNotMatch(text(field()), /未能确认/);
});
