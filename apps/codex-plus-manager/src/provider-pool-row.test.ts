import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { PointerSensor, KeyboardSensor } from "@dnd-kit/core";
import { action, entry, find, gatewayData, gatewayUI, nodes } from "./gateway-ui.test-helper.ts";

test("共享供应商支持指针和键盘排序，松手只提交本组变动，保留另一组的槽位", () => {
  const ui = gatewayUI();
  const payload = gatewayData(entry("a"), entry("b", { enabled: false }), entry("c"), entry("d", { enabled: false }));
  const calls: unknown[] = [];
  const run = async (_key: string, command: string, args: unknown) => calls.push([command, args]);
  const view = ui.mount(ui.ProvidersView, { payload, run });
  const groups = () => nodes(view()).filter(n => n.props.onDragEnd).map(n => n.props);
  const drag = (group: any, from: string, to: string) => group.onDragEnd({ active: { id: from }, over: { id: to } });
  const [active] = groups();
  // 桌面 WebView 会拦截原生 HTML 拖放。
  assert.ok(active.sensors.includes(PointerSensor));
  assert.ok(active.sensors.includes(KeyboardSensor));
  drag(active, "a", "b");
  drag(active, "a", "a");
  assert.deepEqual(calls, []);
  drag(active, "a", "c");
  find(view(), p => p["aria-expanded"] === false).props.onClick();
  drag(groups()[1], "b", "d");
  assert.deepEqual(calls, [
    ["reorder_gateway_providers", { ids: ["c", "b", "a", "d"] }],
    ["reorder_gateway_providers", { ids: ["a", "d", "c", "b"] }],
  ]);
});

test("点击供应商行展开详情，操作行内按钮不折叠，添加入口打开同一个目录", () => {
  const ui = gatewayUI();
  const view = ui.mount(ui.ProvidersView, { payload: gatewayData(entry("a")), busy: null });
  const row = () => ui.mount(find(view(), p => p.entry?.id === "a"))();
  const clickRow = (button: boolean) => find(row(), p => p.onClick && !p.type).props.onClick({
    target: { closest: (selector: string) => button && selector.includes("button") },
  });
  assert.equal(action(row(), "详情")["aria-expanded"], false);
  clickRow(false);
  clickRow(true);
  assert.equal(action(row(), "详情")["aria-expanded"], true);
  action(row(), "详情").onClick();
  assert.equal(action(row(), "详情")["aria-expanded"], false);
  action(view(), "添加供应商").onClick();
  assert.equal(find(view(), p => p.startWith === "catalog").type, ui.ProviderAdder);
});

test("正式版样式下明细末行的标签自适应，操作列允许收缩", () => {
  const css = readFileSync(new URL("./GatewayPage.css", import.meta.url), "utf8");
  assert.match(css, /\.shell \.gw-detail-row\.gw-detail-foot \{\s*grid-template-columns: auto minmax\(0, 1fr\);/);
});
