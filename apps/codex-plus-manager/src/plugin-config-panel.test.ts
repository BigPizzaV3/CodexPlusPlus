import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { contextEntryEnabled } from "./context-config-text.ts";
import * as market from "./plugin-market-model.ts";
import type { McpSaveOptions } from "./agent-mcp-model.ts";

// 运行面板本身，记录每行绑定的开关、详情和更新回调，不访问真实配置。
const source = readFileSync(new URL("./PluginConfigPanel.tsx", import.meta.url), "utf8");
const panel = ts.transpileModule(source + "\nexport { PluginConfigEditor };", {
  compilerOptions: {
    jsx: ts.JsxEmit.React, jsxFactory: "jsx", jsxFragmentFactory: "fragment",
    module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022,
  },
}).outputText;

function fixture() {
  const exports: Record<string, any> = {};
  const nodes: { type: string; props: any; children: any[] }[] = [];
  const slots: any[] = [];
  let cursor = 0;
  const modules: Record<string, unknown> = {
    react: {
      useState(initial: unknown) {
        const index = cursor++;
        if (!(index in slots)) slots[index] = initial;
        return [slots[index], (value: unknown) => { slots[index] = value; }];
      },
    },
    "./context-config-text": { contextEntryEnabled },
    "./plugin-market-model": market,
    "./i18n": { t: (text: string) => text, tf: (text: string) => text },
  };
  const components = new Proxy({}, { get: (_, key) => key });
  vm.runInNewContext(panel, {
    exports, fragment: "fragment",
    require: (key: string) => modules[key] ?? components,
    jsx(type: string | Function, props: any, ...children: any[]) {
      const node = { type: typeof type === "function" ? type.name : type, props: props ?? {}, children };
      nodes.push(node);
      return node;
    },
  });
  return {
    nodes,
    count: exports.installedPluginCount,
    renderEditor(props: object) {
      cursor = 0;
      nodes.length = 0;
      exports.PluginConfigEditor(props);
    },
    render(props: object) {
      cursor = 0;
      nodes.length = 0;
      exports.PluginConfigPanel({ nativePlugins: new Map(), nativeOnly: [], plugins: [], ...props });
    },
  };
}

test("插件配置提交期间锁定配置键、TOML 和关闭操作，失败后保留可重试草稿", async () => {
  const page = fixture();
  const editor = fixture();
  let resolve!: (saved: boolean) => void;
  const draw = () => {
    page.render({ entries: [], onSave: () => new Promise<boolean>(done => { resolve = done; }) });
    const panel = page.nodes.find(node => node.type === "PluginConfigEditor");
    if (panel) editor.renderEditor(panel.props);
  };
  const field = (type: string) => editor.nodes.find(node => node.type === type)!.props;
  draw();
  page.nodes.find(node => node.type === "CxAddRow")!.props.onClick();
  draw();
  field("input").onChange({ target: { value: "notes@market" } });
  field("textarea").onChange({ target: { value: "enabled = false" } });
  draw();
  editor.nodes.find(node => node.props.primary)!.props.onClick();
  draw();
  assert.equal(field("input").disabled, true);
  assert.equal(field("textarea").disabled, true);
  assert.equal(field("ManagementDrawer").closeDisabled, true);
  assert.equal(editor.nodes.find(node => node.props.primary)!.props.disabled, true);
  resolve(false);
  await new Promise<void>(done => setImmediate(done));
  draw();
  assert.equal(field("input").disabled, false);
  assert.equal(field("textarea").disabled, false);
  assert.equal(field("textarea").value, "enabled = false");
});

test("按完整键搜索同名变体时，详情、更新及缺失配置的计数都指向对应市场", () => {
  const { render, nodes, count } = fixture();
  const plugins = ["a", "b"].map(id => ({
    id, marketplaceName: "market-" + id, name: "notes", installed: true, updateAvailable: true,
  }));
  const entries = plugins.map(plugin => ({
    id: "notes@" + plugin.marketplaceName, enabled: true, tomlBody: "enabled = true",
  }));
  const opened: string[] = [];
  const select = (plugin: market.MarketPlugin) => opened.push(plugin.id);
  render({ entries, plugins, query: entries[1].id, onOpenDetails: select, onUpdate: select });
  assert.equal(nodes.filter(node => node.type === "li").length, 1);
  nodes.find(node => node.props.title === "更新插件")!.props.onClick();
  nodes.find(node => node.props.className === "plugin-market-row-main")!.props.onClick({});
  assert.deepEqual(opened, ["b", "b"]);
  assert.equal(count(entries.slice(0, 1), plugins), 2);
});

test("开关按实时值取反，只提交开关意图，不改写子表或多行文字", () => {
  const body = 'enabled = true\nnotes = """\nenabled = false\n"""\n[tools.search]\nenabled = false # keep\n';
  for (const enabled of [true, false]) {
    const { render, nodes } = fixture();
    const entry = { id: "notes@market", tomlBody: body, enabled };
    let submitted: McpSaveOptions | undefined;
    render({
      entries: [entry],
      onSave(id: string, text: string, options: McpSaveOptions) {
        assert.equal(id, entry.id);
        assert.equal(text, body);
        submitted = options;
        return true;
      },
    });
    const toggle = nodes.find(node => node.type === "Switch")!.props;
    assert.equal(toggle.on, enabled);
    assert.equal(nodes.some(node => node.children.includes("启停状态与公共配置不同")), !enabled);
    toggle.onToggle();
    assert.equal(submitted?.toggleOnly, true);
    assert.equal(submitted?.enabled, !enabled);
  }
});

test("新建已保存但同步失败后转入编辑，原文可只重试同步，改过的正文按已有项保存", async () => {
  for (const changed of [true, false]) {
    const { render, nodes } = fixture();
    const id = "notes@market";
    const body = "enabled = true";
    const calls: McpSaveOptions[] = [];
    const entries: object[] = [];
    const draw = () => render({
      entries,
      async onSave(key: string, text: string, options: McpSaveOptions) {
        calls.push(options);
        if (calls.length === 1) {
          entries.push({ id: key, tomlBody: text, enabled: true });
          options.onSyncFailed!("saved");
          return false;
        }
        return true;
      },
    });
    const editor = () => nodes.find(node => node.type === "PluginConfigEditor")?.props;
    draw();
    nodes.find(node => node.type === "CxAddRow")!.props.onClick();
    draw();
    assert.equal(await editor().onSave(id, body), false);
    draw();
    assert.equal(editor().entry.id, id);
    assert.equal(editor().syncPending, true);
    assert.equal(await editor().onSave(id, changed ? "enabled = false" : body), true);
    assert.equal(calls[0].createOnly, true);
    assert.equal(calls[1].createOnly, false);
    assert.equal(calls[1].retrySyncContents, changed ? undefined : "saved");
    draw();
    assert.equal(editor(), undefined);
  }
});
