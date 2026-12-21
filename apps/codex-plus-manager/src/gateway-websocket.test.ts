/** #3881：Codex Responses WebSocket 配置状态展示、一键同步、折叠区提醒与多语言覆盖测试。 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  codexWebsocketPresentation,
  type CodexWebsocketEffectiveState,
  type CodexWebsocketStatus,
} from "./gateway-model.ts";
import { EN_PLAIN } from "./i18n-en.ts";
import { TW_PLAIN } from "./i18n-zh-tw.ts";
import { action, find, gatewayData, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";

const read = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");
const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

function makeStatus(
  effectiveState: CodexWebsocketEffectiveState,
  patch: Partial<CodexWebsocketStatus> = {},
): CodexWebsocketStatus {
  return {
    gatewayEnabled: effectiveState !== "off",
    codexConnected: effectiveState !== "notConnected" && effectiveState !== "off",
    activeProvider: "custom",
    customProviderSupportsWebsockets:
      effectiveState === "ready" ? true : effectiveState === "explicitlyDisabled" ? false : null,
    customPointsToGateway: effectiveState !== "notConnected" && effectiveState !== "off",
    blockReason: null,
    effectiveState,
    canSyncConfig: effectiveState === "missingConfig" || effectiveState === "explicitlyDisabled",
    ...patch,
  };
}

test("codexWebsocketPresentation 覆盖全部 8 种状态、旧版后端兜底与供应商开关受限", () => {
  // 1. off
  const off = codexWebsocketPresentation(false, makeStatus("off"));
  assert.equal(off.badgeLabel, null);
  assert.equal(off.badgeTone, "neutral");
  assert.equal(off.summaryAlert, false);
  assert.equal(off.canSync, false);
  assert.equal(off.syncButtonLabel, null);
  assert.equal(off.blockedByRelaySwitch, false);
  assert.match(off.detail, /WebSocket/);

  // 2. notConnected
  const notConnected = codexWebsocketPresentation(true, makeStatus("notConnected"));
  assert.equal(notConnected.badgeLabel, "网关已开启");
  assert.equal(notConnected.badgeTone, "neutral");
  assert.equal(notConnected.summaryAlert, false);
  assert.equal(notConnected.canSync, false);
  assert.equal(notConnected.syncButtonLabel, null);
  assert.equal(notConnected.blockedByRelaySwitch, false);
  assert.match(notConnected.detail, /尚未接入/);

  // 3. ready
  const ready = codexWebsocketPresentation(true, makeStatus("ready"));
  assert.equal(ready.badgeLabel, "配置已生效");
  assert.equal(ready.badgeTone, "ok");
  assert.equal(ready.summaryAlert, false);
  assert.equal(ready.canSync, false);
  assert.equal(ready.syncButtonLabel, null);
  assert.equal(ready.blockedByRelaySwitch, false);
  assert.match(ready.detail, /已在运行中的 Codex 会话需要重启或重新加载后才会切到 WebSocket/);

  // 4. missingConfig
  const missing = codexWebsocketPresentation(true, makeStatus("missingConfig"));
  assert.equal(missing.badgeLabel, "未写入配置");
  assert.equal(missing.badgeTone, "warn");
  assert.equal(missing.summaryAlert, true);
  assert.equal(missing.canSync, true);
  assert.equal(missing.syncButtonLabel, "写入 Codex 配置");
  assert.equal(missing.blockedByRelaySwitch, false);
  assert.match(missing.detail, /supports_websockets = true/);
  assert.match(missing.detail, /HTTP POST/);

  // 4b. missingConfig + canSyncConfig=false
  const missingNoSync = codexWebsocketPresentation(true, makeStatus("missingConfig", { canSyncConfig: false }));
  assert.equal(missingNoSync.canSync, false);
  assert.equal(missingNoSync.syncButtonLabel, null);
  assert.equal(missingNoSync.blockedByRelaySwitch, false);

  // 4c. missingConfig + relayProfilesEnabled=false
  const missingBlocked = codexWebsocketPresentation(true, makeStatus("missingConfig"), false);
  assert.equal(missingBlocked.summaryAlert, true);
  assert.equal(missingBlocked.canSync, false);
  assert.equal(missingBlocked.syncButtonLabel, null);
  assert.equal(missingBlocked.blockedByRelaySwitch, true);

  // 5. explicitlyDisabled
  const disabled = codexWebsocketPresentation(true, makeStatus("explicitlyDisabled"));
  assert.equal(disabled.badgeLabel, "配置已禁用");
  assert.equal(disabled.badgeTone, "warn");
  assert.equal(disabled.summaryAlert, true);
  assert.equal(disabled.canSync, true);
  assert.equal(disabled.syncButtonLabel, "改为启用并同步");
  assert.equal(disabled.blockedByRelaySwitch, false);
  assert.match(disabled.detail, /supports_websockets = false/);
  assert.match(disabled.detail, /HTTP POST/);

  // 5b. explicitlyDisabled + relayProfilesEnabled=false
  const disabledBlocked = codexWebsocketPresentation(true, makeStatus("explicitlyDisabled"), false);
  assert.equal(disabledBlocked.summaryAlert, true);
  assert.equal(disabledBlocked.canSync, false);
  assert.equal(disabledBlocked.syncButtonLabel, null);
  assert.equal(disabledBlocked.blockedByRelaySwitch, true);

  // 6. blockedMixedProtocol
  const mixed = codexWebsocketPresentation(true, makeStatus("blockedMixedProtocol"));
  assert.equal(mixed.badgeLabel, "协议池受限");
  assert.equal(mixed.badgeTone, "warn");
  assert.equal(mixed.summaryAlert, true);
  assert.equal(mixed.canSync, false);
  assert.equal(mixed.syncButtonLabel, null);
  assert.equal(mixed.blockedByRelaySwitch, false);
  assert.match(mixed.detail, /426/);

  // 7. upstreamHttpFallback
  const fallback = codexWebsocketPresentation(true, makeStatus("upstreamHttpFallback"));
  assert.equal(fallback.badgeLabel, "已回退 HTTP");
  assert.equal(fallback.badgeTone, "warn");
  assert.equal(fallback.summaryAlert, false);
  assert.equal(fallback.canSync, false);
  assert.equal(fallback.syncButtonLabel, null);
  assert.equal(fallback.blockedByRelaySwitch, false);
  assert.match(fallback.detail, /30 分钟/);

  // 8. unreadableConfig
  const unreadable = codexWebsocketPresentation(true, makeStatus("unreadableConfig"));
  assert.equal(unreadable.badgeLabel, "配置无法读取");
  assert.equal(unreadable.badgeTone, "warn");
  assert.equal(unreadable.summaryAlert, true);
  assert.equal(unreadable.canSync, false);
  assert.equal(unreadable.syncButtonLabel, null);
  assert.equal(unreadable.blockedByRelaySwitch, false);
  assert.match(unreadable.detail, /supports_websockets = true/);

  // 9. legacy fallback (status undefined / null)
  const legacyOff = codexWebsocketPresentation(false, undefined);
  assert.deepEqual(legacyOff, off);
  const legacyOn = codexWebsocketPresentation(true, undefined);
  assert.equal(legacyOn.badgeLabel, "网关已开启");
  assert.equal(legacyOn.badgeTone, "neutral");
  assert.equal(legacyOn.summaryAlert, false);
  assert.equal(legacyOn.canSync, false);
  assert.equal(legacyOn.syncButtonLabel, null);
  assert.equal(legacyOn.blockedByRelaySwitch, false);
  assert.match(legacyOn.detail, /重启或重新加载/);
});

test("GatewayPage 渲染 WebSocket 诊断状态、一键同步配置按钮与折叠区提醒", async () => {
  const calls: Array<[string, unknown]> = [];
  const data = gatewayData();
  data.gateway.responsesWebsocket = true;
  data.codexWebsocketStatus = makeStatus("missingConfig");

  const ui = gatewayUI(async (cmd, args) => {
    calls.push([cmd, args]);
    return { status: "ok", message: "ok", ...data, codexWebsocketStatus: makeStatus("ready") };
  });
  ui.publishGatewayPayload(data);

  // agents 页签下折叠区的 summary 显示「WebSocket 未生效」警告标签
  const agentsPage = ui.mount(ui.GatewayPage, { tab: "agents", notify: async () => {}, onTabChange: () => {} })();
  const agentsGatewayView = ui.mount(find(agentsPage, (p) => "extraSettings" in p && p.payload === data))();
  const summary = find(agentsGatewayView, (p) => typeof p.children !== "undefined" && text(p.children).includes("连接与接入地址"));
  assert.match(text(summary), /WebSocket 未生效/);

  // 行上带有 gw-ws-row 类与「未写入配置」徽章，点击「写入 Codex 配置」调用 sync_codex_websocket_config
  const wsRow = find(agentsGatewayView, (p) => p.className === "gw-ws-row");
  assert.match(text(wsRow.props.badges), /未写入配置/);
  assert.match(text(wsRow.props.detail), /supports_websockets = true/);
  action(wsRow, "写入 Codex 配置").onClick();
  await settle();
  assert.deepEqual(calls, [["sync_codex_websocket_config", undefined]]);

  // 同步后变为 ready：summary 不再显示「WebSocket 未生效」，行上显示「配置已生效」
  const readyPage = ui.mount(ui.GatewayPage, { tab: "agents", notify: async () => {}, onTabChange: () => {} })();
  const readyView = ui.mount(find(readyPage, (p) => "extraSettings" in p && p.payload))();
  const readySummary = find(readyView, (p) => typeof p.children !== "undefined" && text(p.children).includes("连接与接入地址"));
  assert.doesNotMatch(text(readySummary), /WebSocket 未生效/);
  const readyRow = find(readyView, (p) => p.className === "gw-ws-row");
  assert.match(text(readyRow.props.badges), /配置已生效/);
  assert.equal(nodes(readyRow).some((n) => text(n) === "写入 Codex 配置"), false);
});

test("GatewayPage 在供应商切换关闭时隐藏同步按钮并展示「打开供应商页」", () => {
  let opened = 0;
  const data = gatewayData();
  data.gateway.responsesWebsocket = true;
  data.relayProfilesEnabled = false;
  data.codexWebsocketStatus = makeStatus("explicitlyDisabled");

  const ui = gatewayUI();
  ui.publishGatewayPayload(data);
  const page = ui.mount(ui.GatewayPage, {
    tab: "gateway",
    notify: async () => {},
    onTabChange: () => {},
    onOpenCodexProviderSettings: () => {
      opened += 1;
    },
  })();
  const view = ui.mount(find(page, (p) => p.defaultAdvancedOpen))();
  const wsRow = find(view, (p) => p.className === "gw-ws-row");
  assert.match(text(wsRow.props.badges), /配置已禁用/);
  assert.equal(nodes(wsRow).some((n) => text(n) === "改为启用并同步"), false);
  action(wsRow, "打开供应商页").onClick();
  assert.equal(opened, 1);
});

test("CSS 允许 .gw-ws-row .cx-row-detail 自动换行，避免长诊断提示被省略号截断", () => {
  const css = read("cx-pages-gateway.css");
  assert.match(css, /\.gw-ws-row\s+\.cx-row-detail\s*\{[^}]*white-space:\s*normal/);
});

test("WebSocket 诊断与同步文案在英文和繁体词典中均有完整翻译", () => {
  const allStates: Array<[boolean, CodexWebsocketStatus | undefined]> = [
    [false, makeStatus("off")],
    [true, undefined],
    [true, makeStatus("notConnected")],
    [true, makeStatus("ready")],
    [true, makeStatus("missingConfig")],
    [true, makeStatus("explicitlyDisabled")],
    [true, makeStatus("blockedMixedProtocol")],
    [true, makeStatus("upstreamHttpFallback")],
    [true, makeStatus("unreadableConfig")],
  ];
  const keys = new Set<string>([
    "Codex 用 WebSocket 连接",
    "WebSocket 未生效",
    "同步 Codex WebSocket 配置",
    "打开供应商页",
  ]);
  for (const [enabled, status] of allStates) {
    const p = codexWebsocketPresentation(enabled, status, true);
    if (p.badgeLabel) keys.add(p.badgeLabel);
    keys.add(p.detail);
    if (p.syncButtonLabel) keys.add(p.syncButtonLabel);
  }
  for (const key of keys) {
    assert.ok(EN_PLAIN[key], `i18n-en.ts 缺少翻译: ${key}`);
    assert.ok(TW_PLAIN[key], `i18n-zh-tw.ts 缺少翻译: ${key}`);
  }
});
