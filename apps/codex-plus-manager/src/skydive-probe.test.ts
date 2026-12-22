import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { build } from "esbuild";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { EN_PLAIN } from "./i18n-en.ts";
import { probeSkydive } from "./skydive-probe.ts";

async function loadPanel() {
  const bundle = await build({
    entryPoints: [fileURLToPath(new URL("./SkydivePanel.tsx", import.meta.url))],
    bundle: true, write: false, platform: "node", format: "cjs", jsx: "automatic",
    external: ["react", "react-dom", "react/jsx-runtime"],
    loader: { ".css": "empty" },
    define: { "import.meta.url": JSON.stringify(import.meta.url) },
  });
  const module = { exports: {} as typeof import("./SkydivePanel") };
  new Function("require", "module", "exports", bundle.outputFiles[0].text)(
    createRequire(import.meta.url), module, module.exports,
  );
  return module.exports;
}

const panel = loadPanel();

test("Skydive 初始渲染不启用接入，首屏简洁且默认折叠高级设置", async () => {
  const html = renderToStaticMarkup(createElement((await panel).SkydivePanel));
  assert.match(html, /官方 Skydive/);
  assert.match(html, /Skydive\.app/);
  assert.match(html, /检测中…/);
  assert.match(html, /中转接入/);
  assert.match(html, /官方 Skydive 走中转/);
  assert.match(html, /CLIProxyAPI/);
  assert.match(html, /高级设置与诊断/);
  assert.match(html, /环境管理、代理规则与第三方客户端/);
  assert.match(html, /aria-checked="false"/);
  assert.match(html, /已关闭/);
  assert.doesNotMatch(html, /复制本机令牌|测试连接|cpx-sd-/);
});

test("官方应用独立显示运行、路由徽标、重启按钮与首次设置状态，运行中不会误报连接成功", async () => {
  const { OfficialSkydiveCard } = await panel;
  const render = (running: boolean, setupComplete: boolean, extra?: { routeMode?: "transparent" | "proxy" | null; restartNeeded?: boolean }) => renderToStaticMarkup(createElement(
    OfficialSkydiveCard,
    { status: { host: "ChatGPT.app", version: "26.1217", running, setupComplete },
      busy: null, message: null, ...extra, onAction: () => assert.fail("渲染时不能执行命令") },
  ));
  const opening = render(true, false);
  assert.match(opening, /ChatGPT\.app · 26\.1217/);
  assert.match(opening, /运行中/);
  assert.match(opening, /首次使用请在 Skydive 中完成设置/);
  assert.match(opening, /打开 Skydive/);
  assert.match(opening, /重启 Skydive/);
  assert.match(opening, /Skydive 设置/);
  assert.doesNotMatch(opening, /已连接|已连通|已登录|已完成首次设置|disabled=""/);

  const ready = render(false, true);
  assert.match(ready, /未运行/);
  assert.match(ready, /已完成首次设置/);
  assert.doesNotMatch(ready, /运行中|重启 Skydive|测试连接|复制本机令牌/);

  const relayed = render(true, true, { routeMode: "transparent" });
  assert.match(relayed, /已走中转/);

  const restartPrimary = render(true, true, { routeMode: "transparent", restartNeeded: true });
  assert.match(restartPrimary, /待重启生效/);
  assert.match(restartPrimary, /class="cx-primary"[^>]*>.*重启 Skydive/);
  assert.doesNotMatch(restartPrimary, /打开 Skydive/);
});

test("未能验证官方应用时禁止打开，仍可重新检测", async () => {
  const { OfficialSkydiveCard } = await panel;
  const html = renderToStaticMarkup(createElement(OfficialSkydiveCard, {
    status: null, busy: null, message: { text: "无法验证签名", error: true },
    onAction: () => assert.fail("渲染时不能执行命令"),
  }));
  assert.match(html, /role="alert">无法验证签名/);
  assert.equal(html.match(/<button /g)?.length, 3);
  assert.equal(html.match(/<button [^>]*disabled=""/g)?.length, 2);
  assert.match(html, /aria-label="刷新官方应用状态"/);
});

test("已启用中转时可以切回官方，显示的客户端状态不冒充官方会话", async () => {
  const { OfficialSkydiveCard, SkydiveActivityRow } = await panel;
  const card = renderToStaticMarkup(createElement(OfficialSkydiveCard, {
    status: { host: "ChatGPT.app", version: "26.1217", running: true, setupComplete: true },
    busy: null, message: null, onAction: () => assert.fail(), onReturn: () => assert.fail(),
  }));
  assert.match(card, /切回官方应用/);
  assert.match(card, /重启 Skydive/);
  assert.doesNotMatch(card, /已连接|已连通|已登录/);
  for (const [pending, answered, failed, lastError, label] of [
    [0, 0, 0, null, "等待客户端"],
    [1, 0, 0, null, "协商中"],
    [0, 1, 0, null, "已收到应答"],
    [0, 1, 1, "relay_forbidden", "上次请求失败"],
  ] as const) {
    const activity = { pending, answered, failed, lastError };
    const html = renderToStaticMarkup(createElement(SkydiveActivityRow, { activity }));
    assert.ok(html.includes(label));
    assert.ok(html.includes(lastError ? "403" : "不含自测"));
    assert.doesNotMatch(html, /官方已|数据通道已连通|cpx-sd-|relay_forbidden/);
  }
});

test("Skydive 页签全部提示都有英文翻译，且已清理历史废弃词条", () => {
  const panelSource = readFileSync(new URL("./SkydivePanel.tsx", import.meta.url), "utf8");
  for (const match of panelSource.matchAll(/\bt\("([^"]+)"\)/g)) {
    assert.ok(EN_PLAIN[match[1]], match[1]);
  }
  for (const obsolete of [
    "官方应用使用 ChatGPT 账号和套餐额度，需要账号有 Skydive 权限。它不会使用下方中转、API Key 或虚拟身份。",
    "API 模式和虚拟身份均可接入。中转须有上游权限，画面和操作由兼容的 WebRTC 客户端处理。此开关不会启动官方 Skydive 应用。",
    "代理模式运行中：未安装透明路由时，可将代理工具（Clash / Surge 等）规则指向下方本机代理端口。",
  ]) {
    assert.equal(EN_PLAIN[obsolete], undefined, `废弃词条应已清理: ${obsolete}`);
  }
});

test("Skydive 协议选择提示正确的地址、凭据与受限提醒，开启后锁定选择", async () => {
  const { SkydiveProtocolRow } = await panel;
  for (const [protocol, label, route, guidance, limited] of [
    ["cliProxyApi", "CLIProxyAPI", "/v1/skydive", "Skydive 转发", false],
    ["skyBridge", "SkyBridge", "/realtime/sd", "/v1/connect", false],
    ["codexPool", "codex-pool", "/realtime/sd", "池令牌", false],
    ["openDive", "OpenDive sd-server", "/realtime/sd", "32 KiB", true],
    ["realtimeSd", "Realtime SD", "/realtime/sd", "挂载路径", false],
    ["rawRoute", "RawRoute", "/v1/realtime/calls", "控制连接", true],
  ] as const) {
    const html = renderToStaticMarkup(createElement(SkydiveProtocolRow, {
      protocol, disabled: true, onChange: () => assert.fail("渲染时不切换协议"),
    }));
    assert.ok(html.includes(label), protocol);
    assert.ok(html.includes("POST " + route), protocol);
    assert.ok(html.includes(guidance), protocol);
    assert.equal(html.includes("官方桥接受限"), limited, protocol);
    assert.match(html, /<button [^>]*disabled=""/);
  }
});

test("Clash 与 Surge 代理分流规则片段包含置顶进程规则与防自环说明", async () => {
  const { buildClashProxySnippet, buildSurgeProxySnippet } = await panel;
  const clash = buildClashProxySnippet("127.0.0.1:18443");
  assert.match(clash, /type: socks5/);
  assert.match(clash, /server: 127\.0\.0\.1/);
  assert.match(clash, /port: 18443/);
  assert.match(clash, /PROCESS-NAME,Skydive,CodexSkydive/);
  assert.match(clash, /自环/);

  const surge = buildSurgeProxySnippet("127.0.0.1:19443");
  assert.match(surge, /CodexSkydive = socks5, 127\.0\.0\.1, 19443/);
  assert.match(surge, /PROCESS-NAME,Skydive,CodexSkydive/);
  assert.match(surge, /自环/);
});

test("信令地址展示和复制都采用后端按协议返回的本机 URL", () => {
  const source = readFileSync(new URL("./SkydivePanel.tsx", import.meta.url), "utf8");
  assert.ok(source.includes("navigator.clipboard.writeText(active.signalingUrl)"));
  assert.ok(source.includes("<code>{active.signalingUrl}</code>"));
  assert.doesNotMatch(source, /active\.baseUrl/);
});

const sdp = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=rtpmap:102 H264/90000\r\n";
const answer = { session: { id: "test-session" }, transport: { sdp: "test-answer" } };

function fixture(verifySession = false) {
  const log: string[] = [];
  const offer = verifySession ? sdp + "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\n" : sdp;
  const channel = {
    readyState: "connecting",
    onopen: null as (() => void) | null,
    onmessage: null as ((event: { data: unknown }) => void) | null,
    close() { log.push("channel closed"); },
  };
  const peer = {
    iceGatheringState: "complete",
    localDescription: { sdp: offer + "a=candidate:local\r\n" },
    addTransceiver(kind: string, options: RTCRtpTransceiverInit) {
      if (kind === "audio") {
        assert.ok(verifySession);
        assert.deepEqual(options, { direction: "sendrecv" });
        return {};
      }
      assert.equal(kind, "video");
      assert.deepEqual(options, { direction: "sendonly" });
      return {};
    },
    createDataChannel(_label: string, options: RTCDataChannelInit) {
      assert.equal(_label, verifySession ? "skydive-events" : "oai-events");
      assert.deepEqual(options, { ordered: true, negotiated: true, id: 0 });
      return channel;
    },
    async createOffer() { return { type: "offer", sdp: offer }; },
    async setLocalDescription() { log.push("local"); },
    async setRemoteDescription(value: RTCSessionDescriptionInit) {
      assert.deepEqual(value, { type: "answer", sdp: "test-answer" });
      log.push("remote");
    },
    close() { log.push("peer closed"); },
  };
  const transport = {
    verifySession,
    async signal(value: string) {
      log.push("signal");
      assert.equal(value, peer.localDescription.sdp);
      return answer;
    },
    async hangup(id: string) { log.push("hangup " + id); },
  };
  const controller = new AbortController();
  const run = () => probeSkydive(transport, controller.signal, () => peer as unknown as RTCPeerConnection);
  return { channel, peer, transport, controller, run, log };
}

const tick = () => new Promise<void>(resolve => setImmediate(resolve));

test("Skydive 测试只协商通道 0，收到 SDP 应答还不能报成功", async () => {
  const f = fixture();
  const result = f.run();
  await tick();
  assert.deepEqual(f.log, ["local", "signal", "remote"]);
  assert.ok(f.channel.onopen);
  f.channel.onopen();
  await result;
  assert.deepEqual(f.log.slice(3), ["channel closed", "peer closed", "hangup test-session"]);
});

test("取消后立即关闭本机连接，晚到的中转租约也只释放一次", async () => {
  const f = fixture();
  let respond!: (value: typeof answer) => void;
  f.transport.signal = () => new Promise(resolve => { respond = resolve; });
  const result = f.run();
  await tick();
  f.controller.abort();
  await assert.rejects(result, /cancelled/);
  assert.deepEqual(f.log, ["local", "channel closed", "peer closed"]);
  respond(answer);
  await tick();
  assert.deepEqual(f.log.slice(3), ["hangup test-session"]);
});

test("Skydive 无 H.264 不请求中转，拒绝连接也不重发", async () => {
  const a = fixture();
  a.peer.createOffer = async () => ({ type: "offer", sdp: "v=0" });
  await assert.rejects(a.run(), /h264_unavailable/);
  assert.deepEqual(a.log, ["channel closed", "peer closed"]);
  const b = fixture();
  b.transport.signal = async () => { b.log.push("rejected"); throw Error("relay_forbidden"); };
  await assert.rejects(b.run(), /relay_forbidden/);
  assert.deepEqual(b.log, ["local", "rejected", "channel closed", "peer closed"]);
});

test("应用远端描述失败或用户取消，及时释放 RawRoute 租约", async () => {
  const a = fixture();
  a.peer.setRemoteDescription = async () => { throw Error("bad-answer"); };
  await assert.rejects(a.run(), /bad-answer/);
  assert.deepEqual(a.log.slice(-3), ["channel closed", "peer closed", "hangup test-session"]);
  const b = fixture();
  const result = b.run();
  await tick();
  b.controller.abort();
  await assert.rejects(result, /cancelled/);
  assert.deepEqual(b.log.slice(-3), ["channel closed", "peer closed", "hangup test-session"]);
});

test("SkyBridge 必须收到对应的 session.created，忽略指令、无效帧和超大帧", async () => {
  const f = fixture(true);
  const result = f.run();
  await tick();
  f.channel.onopen!();
  for (const data of ["{", "null", '{"type":"computer.commands"}',
    " ".repeat(256 * 1024) + '{"type":"session.created","session":{"id":"test-session"}}']) {
    f.channel.onmessage!({ data });
  }
  await tick();
  assert.deepEqual(f.log, ["local", "signal", "remote"]);
  f.channel.onmessage!({ data: new TextEncoder().encode('{"type":"session.created","session":{"id":"test-session"}}').buffer });
  await result;
  assert.equal(f.channel.onmessage, null);
  assert.deepEqual(f.log.slice(-3), ["channel closed", "peer closed", "hangup test-session"]);
});

test("SkyBridge 处理早到确认、会话不匹配和取消，始终只释放信令应答里的会话", async () => {
  const early = fixture(true);
  early.peer.setRemoteDescription = async () => {
    early.channel.onmessage!({ data: '{"type":"session.created","session":{"id":"test-session"}}' });
    early.channel.readyState = "open";
  };
  await early.run();
  for (const cancelled of [true, false]) {
    const f = fixture(true);
    const result = f.run();
    await tick();
    f.channel.onopen!();
    await tick();
    if (cancelled) f.controller.abort();
    else f.channel.onmessage!({ data: '{"type":"session.created","session":{"id":"wrong"}}' });
    await assert.rejects(result, cancelled ? /cancelled/ : /session_mismatch/);
    assert.equal(f.channel.onmessage, null);
    assert.deepEqual(f.log.slice(-3), ["channel closed", "peer closed", "hangup test-session"]);
  }
});

test("SkyBridge 确认超时与数据通道失败分开报告，不支持 Opus 时不消耗上游额度", async context => {
  const noAudio = fixture(true);
  noAudio.peer.createOffer = async () => ({ type: "offer", sdp });
  await assert.rejects(noAudio.run(), /opus_unavailable/);
  assert.ok(!noAudio.log.includes("signal"));
  context.mock.timers.enable({ apis: ["setTimeout"] });
  const f = fixture(true);
  const result = f.run();
  await tick();
  f.channel.onopen!();
  await tick();
  context.mock.timers.tick(45_001);
  await assert.rejects(result, /session_timeout/);
  assert.equal(f.channel.onmessage, null);
  assert.equal(f.log.at(-1), "hangup test-session");
});

test("测试从不采集媒体或执行远程操作，入口仅管理器主窗口可用", () => {
  const source = readFileSync(new URL("./skydive-probe.ts", import.meta.url), "utf8");
  assert.doesNotMatch(source, /getUserMedia|getDisplayMedia|addTrack|\.send\(|computer\.commands|eval\(|invoke\(/);
  const commands = readFileSync(new URL("../src-tauri/src/skydive_commands.rs", import.meta.url), "utf8");
  assert.match(commands, /window.label\(\) != crate::MAIN_WINDOW_LABEL/);
  const registry = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  for (const command of [
    "skydive_official_status",
    "skydive_official_open",
    "skydive_official_restart",
    "skydive_bridge_status",
    "skydive_bridge_diagnose",
    "skydive_bridge_trust_ca",
    "skydive_bridge_untrust_ca",
    "skydive_bridge_install_route",
    "skydive_bridge_uninstall_route",
    "skydive_bridge_enable",
    "skydive_bridge_disable",
  ]) {
    assert.ok(commands.includes(`fn ${command}(`), `missing command ${command}`);
    assert.ok(registry.includes(`skydive_commands::${command},`), `unregistered command ${command}`);
  }
  assert.match(commands, /official::inspect_or_open\(None\)/);
  assert.match(commands, /official::inspect_or_open\(Some\(target\)\)/);
  assert.match(commands, /skydive::switch_to_official\(&id\)/);
  assert.match(commands, /skydive::disable_generation\(&generation\)/);
  const handlers = commands.split("#[tauri::command]").slice(1);
  assert.ok(handlers.length >= 14);
  for (const handler of handlers) assert.match(handler, /main_window\(&window\)\?/);
});

test("官方应用桥接卡片按平台、证书、路由、协议兼容、隔离、诊断和代理模式准确呈现", async () => {
  const { SkydiveBridgeCard } = await panel;
  const base = {
    supported: true,
    caReady: false,
    caTrusted: false,
    watchdogInstalled: false,
    watchdogReady: false,
    watchdogOutdated: false,
    active: false,
    generation: null,
    transparentRouteActive: false,
    splitAddr: null,
    proxyAddr: null,
    vaultProfile: "default",
    vaultRestartRecommended: false,
    activity: {
      interceptedConnections: 0,
      passthroughConnections: 0,
      answeredOffers: 0,
      failedOffers: 0,
      lastError: null,
    },
  };
  const noop = () => {};

  // 不支持平台（非 macOS 26+）：展示清晰说明卡片，不暴露证书/路由开关
  const unsupported = renderToStaticMarkup(createElement(SkydiveBridgeCard, {
    status: { ...base, supported: false }, relayActive: false, busy: "",
    onTrustCa: noop, onUntrustCa: noop, onInstallRoute: noop,
    onUninstallRoute: noop, onToggleBridge: noop, onCopyProxy: noop, onRefresh: noop,
  }));
  assert.match(unsupported, /当前系统不支持/);
  assert.match(unsupported, /macOS 26/);
  assert.doesNotMatch(unsupported, /安装透明路由|信任证书/);

  const unready = renderToStaticMarkup(createElement(SkydiveBridgeCard, {
    status: base, relayActive: false, busy: "",
    onTrustCa: noop, onUntrustCa: noop, onInstallRoute: noop,
    onUninstallRoute: noop, onToggleBridge: noop, onCopyProxy: noop, onRefresh: noop,
  }));
  assert.match(unready, /官方应用桥接/);
  assert.match(unready, /未信任/);
  assert.match(unready, /未安装/);
  assert.match(unready, /信任证书/);
  assert.match(unready, /安装透明路由/);
  assert.match(unready, /刷新桥接状态/);
  assert.match(unready, /请先开启上方「本机信令服务」并完成「本地根证书」信任/);

  // 已装守护进程但未就绪：明确提示开启后将进入代理模式，并提供重新安装与卸载入口
  const readyIdle = renderToStaticMarkup(createElement(SkydiveBridgeCard, {
    status: { ...base, caReady: true, caTrusted: true, watchdogInstalled: true, watchdogReady: false },
    relayActive: true, busy: "",
    onTrustCa: noop, onUntrustCa: noop, onInstallRoute: noop,
    onUninstallRoute: noop, onToggleBridge: noop, onCopyProxy: noop, onRefresh: noop,
  }));
  assert.match(readyIdle, /未就绪/);
  assert.match(readyIdle, /重新安装/);
  assert.match(readyIdle, /卸载路由/);
  assert.match(readyIdle, /进入「代理模式」/);
  assert.doesNotMatch(readyIdle, /未安装/);

  // 透明路由已就绪但未开启桥接：明确告知将启用透明路由
  const transparentReady = renderToStaticMarkup(createElement(SkydiveBridgeCard, {
    status: { ...base, caReady: true, caTrusted: true, watchdogInstalled: true, watchdogReady: true },
    relayActive: true, busy: "", protocol: "rawRoute",
    onTrustCa: noop, onUntrustCa: noop, onInstallRoute: noop,
    onUninstallRoute: noop, onToggleBridge: noop, onCopyProxy: noop, onRefresh: noop,
  }));
  assert.match(transparentReady, /自动启用「透明路由」/);
  assert.match(transparentReady, /RawRoute 协议不推荐用于官方 Skydive\.app 桥接/);

  // 守护进程版本过期：显示「需更新」并提供「更新路由」入口
  const outdated = renderToStaticMarkup(createElement(SkydiveBridgeCard, {
    status: { ...base, caReady: true, caTrusted: true, watchdogInstalled: true, watchdogReady: true, watchdogOutdated: true },
    relayActive: true, busy: "",
    onTrustCa: noop, onUntrustCa: noop, onInstallRoute: noop,
    onUninstallRoute: noop, onToggleBridge: noop, onCopyProxy: noop, onRefresh: noop,
  }));
  assert.match(outdated, /需更新/);
  assert.match(outdated, /更新路由/);

  // 代理模式 + 扩展统计字段 + 规则复制按钮 + 诊断结果
  const proxyMode = renderToStaticMarkup(createElement(SkydiveBridgeCard, {
    status: {
      ...base,
      caReady: true,
      caTrusted: true,
      active: true,
      generation: "gen-1",
      splitAddr: "127.0.0.1:8443",
      proxyAddr: "127.0.0.1:18443",
      vaultProfile: "relay_12345678",
      activity: {
        interceptedConnections: 2,
        passthroughConnections: 5,
        answeredOffers: 1,
        failedOffers: 1,
        lastError: "relay_failed",
        tlsHandshakeFailed: 2,
        fallbackRequests: 4,
        fallbackFailed: 1,
        instantConnectOffers: 1,
        lastFallbackError: "upstream_502",
      },
    },
    relayActive: true,
    busy: "",
    diagnostics: {
      caTrusted: true,
      leafDaysRemaining: 88,
      watchdogInstalled: true,
      watchdogReady: true,
      watchdogOutdated: false,
      pfLo0Skipped: true,
      externalProxy: "http://127.0.0.1:7897",
      directDnsOk: true,
      vaultProfile: "relay_12345678",
      skydiveRunning: true,
    },
    onTrustCa: noop, onUntrustCa: noop, onInstallRoute: noop,
    onUninstallRoute: noop, onToggleBridge: noop, onCopyProxy: noop,
    onCopyClashRule: noop, onCopySurgeRule: noop, onDiagnose: noop, onRefresh: noop,
  }));
  assert.match(proxyMode, /已信任/);
  assert.match(proxyMode, /移除信任/);
  assert.match(proxyMode, /代理模式运行中/);
  assert.match(proxyMode, /本机代理入口（SOCKS5 \/ HTTP）/);
  assert.match(proxyMode, /127\.0\.0\.1:18443/);
  assert.match(proxyMode, /复制 Clash 规则/);
  assert.match(proxyMode, /复制 Surge 规则/);
  assert.match(proxyMode, /中转隔离中/);
  assert.match(proxyMode, /relay_12345678/);
  assert.match(proxyMode, /已拦截连接 2/);
  assert.match(proxyMode, /已透传连接 5/);
  assert.match(proxyMode, /官方信令应答 1/);
  assert.match(proxyMode, /回退请求 4/);
  assert.match(proxyMode, /预热预约 1/);
  assert.match(proxyMode, /TLS 握手失败 2/);
  assert.match(proxyMode, /回退转发失败 1/);
  assert.match(proxyMode, /中转服务返回异常/);
  assert.match(proxyMode, /诊断桥接/);
  assert.match(proxyMode, /桥接诊断结果/);
  assert.match(proxyMode, /叶子剩余 88 天/);
  assert.match(proxyMode, /检测到 set skip on lo0/);
  assert.match(proxyMode, /http:\/\/127\.0\.0\.1:7897/);

  // 透明路由激活且 Skydive 运行中待重启：显示状态隔离待重启与「重启 Skydive」快捷按钮
  const transparentMode = renderToStaticMarkup(createElement(SkydiveBridgeCard, {
    status: {
      ...base,
      caReady: true,
      caTrusted: true,
      watchdogInstalled: true,
      watchdogReady: true,
      active: true,
      generation: "gen-1",
      transparentRouteActive: true,
      vaultProfile: "official",
      vaultRestartRecommended: true,
      splitAddr: "127.0.0.1:8443",
      proxyAddr: "127.0.0.1:18443",
    },
    relayActive: true,
    busy: "",
    onTrustCa: noop, onUntrustCa: noop, onInstallRoute: noop,
    onUninstallRoute: noop, onToggleBridge: noop, onCopyProxy: noop,
    onRestartOfficial: noop, onRefresh: noop,
  }));
  assert.match(transparentMode, /已激活/);
  assert.match(transparentMode, /卸载路由/);
  assert.match(transparentMode, /备用本机代理（SOCKS5 \/ HTTP）/);
  assert.match(transparentMode, /待重启生效/);
  assert.match(transparentMode, /重启 Skydive/);
  assert.match(transparentMode, /检测到 Skydive\.app 正在运行/);
});

test("Rust 后端返回的全部 Skydive 与桥接错误码均在前端显式映射", () => {
  const panelSource = readFileSync(new URL("./SkydivePanel.tsx", import.meta.url), "utf8");
  const expectedCodes = [
    "provider_unavailable", "helper_unavailable", "key_unavailable",
    "connector_disabled", "connector_active", "relay_unauthorized",
    "relay_forbidden", "relay_unsupported", "relay_rate_limited",
    "relay_rejected_offer", "relay_failed", "invalid_offer",
    "offer_too_large", "unsupported_session", "instant_connect_unsupported",
    "context_too_large", "redirect_blocked", "control_failed",
    "invalid_answer", "relay_timeout", "relay_unreachable",
    "official_unsupported", "official_missing", "official_unverified",
    "official_open_failed", "official_not_ready", "official_check_failed",
    "bridge_unsupported", "bridge_status_failed", "cert_generate_failed",
    "cert_not_trusted", "cert_trust_failed", "cert_untrust_failed",
    "keychain_locked", "route_install_failed", "route_watchdog_unavailable",
    "route_uninstall_failed", "watchdog_outdated", "pf_lo0_skipped",
    "bridge_start_failed", "route_activate_failed", "auth_cancelled",
  ];
  for (const code of expectedCodes) {
    assert.ok(panelSource.includes(`case "${code}":`), `前端缺失错误码映射: ${code}`);
  }
});
