import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { action, find, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";
import { readAppComponentSource } from "./app-source.test-helper.ts";

const ui = gatewayUI();
const overview = {
  codex_app: { status: "found", path: "/fixture/app" },
  management_shortcut: { path: "/fixture/shortcut" },
  runtime_health: {
    codex_app: { status: "stopped" },
    local_server: { status: "running", address: "127.0.0.1:57321", message: "" },
    debugger: { status: "failed", message: "offline" },
    protocol_conversion_enabled: false,
  },
};

test("本地服务可运行而无需转换协议，未启动的调试器不报故障", () => {
  const items = ui.healthItems(overview);
  assert.deepEqual(items.map(({ title, status, ok }: any) => [title, status, ok]), [
    ["Codex 应用", "found", true], ["本地服务器状态", "running", true],
    ["协议转换", "off", true], ["调试连接状态", "waiting", true],
  ]);
  const settings = ui.mount(ui.SharedServiceSettings, { overview, form: {} })();
  const titles = nodes(settings).map(n => n.props.title).filter(t => items.some((item: any) => item.title === t));
  assert.deepEqual(titles, ["协议转换", "调试连接状态"]);
});

test("超时预设只在主动选择后调整三项时间，保留重试策略与其他自定义值", () => {
  const form = { upstreamStreamHeaderTimeoutSecs: 0, upstreamConnectTimeoutSecs: 0,
    upstreamStreamIdleTimeoutSecs: 480, protocolProxyAutoRetryMaxAttempts: 7, helperMaxRequestBodyMib: 128 };
  const changes: unknown[] = [];
  const render = (draft: unknown) => ui.mount(ui.SharedServiceSettings, {
    overview, form: draft, onFormChange: (next: unknown) => changes.push(next),
  })();
  const preset = (draft: unknown) => find(render(draft), p => p.ariaLabel === "超时预设").props;
  const initial = preset(form);
  assert.equal(initial.value, "custom");
  initial.onChange("custom");
  assert.deepEqual(changes, []);
  initial.onChange("slow");
  assert.deepEqual(changes[0], { ...form, upstreamStreamHeaderTimeoutSecs: 600,
    upstreamConnectTimeoutSecs: 15, upstreamStreamIdleTimeoutSecs: 600 });
  assert.equal(preset(changes[0]).value, "slow");
  preset(changes[0]).onChange("default");
  assert.deepEqual(changes[1], { ...form, upstreamStreamHeaderTimeoutSecs: null,
    upstreamConnectTimeoutSecs: 5, upstreamStreamIdleTimeoutSecs: 300 });
  assert.equal(preset(changes[1]).value, "default");
});

test("仅在检测到未挂载的桌面时提供重启操作", () => {
  for (const unattached of [true, false]) {
    const items = ui.healthItems({ ...overview, runtime_health: {
      ...overview.runtime_health, codex_app: { status: "running" },
      protocol_conversion_enabled: true, codex_unattached: unattached,
    } });
    assert.equal(items.find((item: any) => item.title === "协议转换").status, "ok");
    const debug = items.find((item: any) => item.title === "调试连接状态");
    assert.equal(debug.ok, false);
    assert.equal(debug.action, unattached ? "restart" : undefined);
  }
});

test("维护页检查与修复操作独立，开关把当前状态取反后传给对应动作", () => {
  const calls: unknown[] = [];
  const actions = new Proxy({}, { get: (_, key) => (...args: unknown[]) => calls.push([key, ...args]) });
  const render = (enabled: boolean) => ui.mount(ui.MaintenanceScreen, {
    actions, overview, launchForm: {}, settings: { settings: { codexAppAutoTakeover: enabled } },
    watcher: { enabled, start_codex: false, start_minimized: true, start_codex_on_open: false },
  })();
  const tree = render(true);
  action(tree, "检查").onClick();
  action(tree, "修复快捷方式").onClick();
  assert.deepEqual(calls, [["checkHealth"], ["repairShortcuts"]]);
  assert.ok(!nodes(tree).some(node => /安装入口|卸载入口|卸载时移除/.test(text(node.props.children))));
  for (const [label, key, current] of [
    ["登录时自动打开", "setWatcherEnabled", true],
    ["登录时自动启动 Codex", "setWatcherStartCodex", false],
    ["启动时自动最小化", "setWatcherStartMinimized", true],
    ["打开 Codex++ 时自动启动 Codex", "setWatcherStartCodexOnOpen", false],
    ["开启自动接管", "setAutoTakeover", true],
  ] as const) {
    const toggle = find(tree, p => p.label === label).props;
    assert.equal(toggle.on, current);
    toggle.onToggle();
    assert.deepEqual(calls.at(-1), [key, !current]);
  }
  assert.ok(!nodes(render(false)).some(n => n.props.label === "登录时自动启动 Codex"));
});

// 这部分不能由浅渲染验证：命令名跨越 Tauri 边界，尤其配置导入必须走预览，不能直接覆盖。
test("设置和开机启动的前端命令均注册到管理器", () => {
  const read = (name: string) => readFileSync(new URL(name, import.meta.url), "utf8");
  const app = readAppComponentSource();
  const handlers = read("../src-tauri/src/lib.rs");
  for (const command of ["export_settings", "preview_import_settings", "set_settings_path", "reset_settings_path",
    "set_watcher_enabled", "set_watcher_start_codex", "set_watcher_start_codex_on_open"]) {
    assert.ok(app.includes(`"${command}"`), command);
    assert.ok(handlers.includes(`commands::${command},`), command);
  }
  assert.doesNotMatch(app, /"(?:install_entrypoints|uninstall_entrypoints)"/);
});
