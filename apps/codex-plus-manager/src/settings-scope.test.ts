import assert from "node:assert/strict";
import test from "node:test";
import { action, find, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";

test("完全访问开关表示管理器托管，手写策略另行展示并可接管", async () => {
  for (const [managed, locked, defaultPermissions] of [
    [false, false, ":workspace-write"],
    [false, true, ":danger-full-access"],
    [true, true, ":danger-full-access"],
  ] as const) {
    let mounted = false;
    const ui = gatewayUI(async command => {
      assert.equal(command, "get_full_access_lock_status");
      return { status: "ok", managed, locked, defaultPermissions };
    }, {
      useEffect(effect) {
        if (mounted) return;
        mounted = true;
        effect();
      },
    });
    const render = ui.mount(ui.EnhanceScreen, { form: ui.defaultSettings, settings: null, dirty: false, actions: {} });
    const toggle = () => find(render(), p => p.title === "锁定完全访问权限").props;
    assert.equal(toggle().disabled, true);
    await Promise.resolve();
    assert.equal(toggle().disabled, false);
    assert.equal(toggle().checked, managed);
    assert.equal(toggle().detail.includes(defaultPermissions), !managed);
  }
});

test("从设置分类实际打开配置备份和外观，操作不出现在 Agent 启动参数里", () => {
  const ui = gatewayUI();
  const entries = ui.settingsNavEntries(true);
  const calls: string[] = [];
  const actions = {
    exportSettings: () => calls.push("export"), importSettings: () => calls.push("import"),
    setThemePreference: (theme: string) => calls.push(theme),
  };
  const settings = (key: string) => {
    const { route, sections } = entries.find((item: any) => item.key === key);
    assert.equal(ui.activeSettingsEntry(entries, route, sections), key);
    return ui.mount(ui.GlobalSettingsScreen, { sections, form: {}, actions })();
  };
  const config = settings("config");
  assert.ok(find(config, p => p.title === "配置文件路径"));
  action(config, "导出").onClick();
  action(config, "导入").onClick();
  const general = settings("general");
  find(general, p => p.ariaLabel === "界面主题").props.onChange("dark");
  assert.deepEqual(calls, ["export", "import", "dark"]);
  const agent = ui.mount(ui.AgentSettingsScreen, { form: { codexExtraArgs: ["--example"] }, actions })();
  const args = (tree: any) => nodes(tree).find(n => n.props["aria-label"] === "Codex 启动参数");
  assert.equal(args(agent)?.props.value, "--example");
  assert.equal(args(config) ?? args(general), undefined);
  assert.ok(!nodes(agent).some(n => ["界面主题", "配置备份与迁移", "配置文件路径"].includes(n.props.title)));
});

test("Codex 启动代理失焦时保存，拒绝凭据并支持清空", () => {
  const ui = gatewayUI();
  const writes: string[] = [];
  const props = {
    actions: {}, form: { ...ui.defaultSettings, codexExtraArgs: ["--lang=zh-CN"] },
    onFormChange(next: any) {
      assert.deepEqual(next.codexExtraArgs, ["--lang=zh-CN"]);
      writes.push(next.codexLaunchProxy);
      props.form = next;
    },
  };
  const render = ui.mount(ui.AgentSettingsScreen, props);
  const input = () => find(render(), p => p["aria-label"] === "Codex 启动代理").props;
  const edit = (value: string) => {
    const event = { currentTarget: { value } };
    input().onChange(event);
    input().onBlur(event);
  };
  assert.equal(input().value, "");
  edit(" https://proxy.example:443/ ");
  for (const value of ["http://user:pass@host:80", "http://host:0", "http://host:99999", "http://host:80/path"]) {
    edit(value);
    assert.equal(input()["aria-invalid"], true);
  }
  edit("http://[::1]:8080");
  assert.equal(input()["aria-invalid"], false);
  edit("");
  assert.deepEqual(writes, ["https://proxy.example:443", "http://[::1]:8080", ""]);
});

test("Windows 浏览器工具代理默认关闭，切换不改整个 Codex 的代理", () => {
  const ui = gatewayUI(undefined, { userAgent: "Windows NT 10.0" });
  const props = {
    actions: {}, form: { ...ui.defaultSettings, codexLaunchProxy: "", codexExtraArgs: [] },
    onFormChange(next: any) { props.form = next; },
  };
  const render = ui.mount(ui.AgentSettingsScreen, props);
  const toggle = () => find(render(), p => p.label === "浏览器工具代理增强").props;
  assert.equal(toggle().on, false);
  toggle().onToggle();
  assert.equal(toggle().on, true);
  assert.equal(props.form.codexLaunchProxy, "");
  toggle().onToggle();
  assert.equal(toggle().on, false);
});

test("齿轮中的 Codex 分类随可用性切换，Agent 标签和全局管理互不侵入", () => {
  const ui = gatewayUI();
  const keys = (available: boolean): string[] => ui.settingsNavEntries(available).map((e: any) => e.key);
  assert.ok(keys(true).includes("codex"));
  assert.deepEqual(keys(false), keys(true).filter(key => key !== "codex"));
  assert.ok(!keys(true).includes("computerUse"));
  assert.equal(ui.routeTool("agentSettings"), "codex");
  assert.equal(ui.activeSettingsEntry(ui.settingsNavEntries(true), "agentSettings", []), "codex");
  assert.equal(ui.activeSettingsEntry(ui.settingsNavEntries(true), "settings", ["unknown"]), "general");
  assert.ok(ui.settingsModeRoutes.has("settings") && ui.settingsModeRoutes.has("agentSettings"));
  assert.ok(!ui.settingsModeRoutes.has("computerUse"));
  assert.ok(ui.globalNavigationRoutes.includes("settings") && !ui.globalNavigationRoutes.includes("agentSettings"));
  assert.ok(ui.managementNavigationRoutes.includes("computerUse"));
  assert.deepEqual(ui.gatewayNavigationRoutes, ["hub", "gateway", "gatewayRouting"]);
  for (const tool of ["codex", "claude", "claude-desktop", "grok"]) {
    assert.ok(ui.agentRoutes(tool).every((id: string) => !ui.settingsModeRoutes.has(id) && !ui.globalNavigationRoutes.includes(id)), tool);
  }
});

test("Computer Use 只在 macOS 主侧栏出现，紧跟在「工具与提示词」后面，点击能到达对应页面", () => {
  for (const userAgent of ["Macintosh; Intel Mac OS X", "Windows NT 10.0", "X11; Linux x86_64"]) {
    const ui = gatewayUI(undefined, { userAgent });
    const navigated: string[] = [];
    const tree = ui.mount(ui.AppSidebar, {
      route: "home", activeTool: "codex", tools: [{ id: "codex", name: "Codex", switchable: true }],
      onNavigate: (id: string) => navigated.push(id), codexRun: {}, claudeRun: {},
    })();
    const labels = nodes(tree).filter(n => n.props.onClick).map(n => text(n.props.children));
    if (!userAgent.startsWith("Macintosh")) {
      assert.ok(!labels.includes("Computer Use"), userAgent);
      continue;
    }
    assert.equal(labels.indexOf("Computer Use"), labels.indexOf("工具与提示词") + 1);
    action(tree, "Computer Use").onClick();
    assert.deepEqual(navigated, ["computerUse"]);
  }
});
