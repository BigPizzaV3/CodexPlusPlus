// 仅使用已有 Playwright 和 Chromium。应用页、HTTP 及 WebSocket 全部在隔离上下文中提供。
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const path = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");
const { chromium } = require("playwright");

const html = readFileSync(path.join(__dirname, "../crates/codex-plus-core/assets/remote-control/index.html"), "utf8");
const origin = "https://codex.qa.invalid";
const id = "12345678-90ab-cdef-1234-567890abcdef";
const thread = "/api/threads/" + id;
const view = { threadId: id, title: "断网复测", live: true, runtime: "idle", requests: [], turns: [] };
const cursor = "1." + "a".repeat(64);

async function waitFor(check, message, timeout = 5000) {
  for (let i = 0; i < timeout; i += 25) {
    if (check()) return;
    await delay(25);
  }
  assert.fail(message);
}

async function exercise(browser, mobile) {
  const context = await browser.newContext({
    viewport: mobile ? { width: 393, height: 852 } : { width: 1280, height: 850 },
    hasTouch: mobile, isMobile: mobile, serviceWorkers: "block",
  });
  try {
    const page = await context.newPage();
    page.setDefaultTimeout(6000);
    const errors = [], acks = [], sockets = [], sent = [], changes = [];
    let role = "message", snapshots = 0, identityChecks = 0, streamErrors = 0, activeSocket;
    page.on("pageerror", error => errors.push(error.message));
    page.on("dialog", dialog => dialog.type() === "confirm" && dialog.message().includes("5 分钟")
      ? dialog.accept() : dialog.dismiss());
    await page.addInitScript(() => {
      localStorage.setItem("codexPlusRemoteDeviceToken", "offline-fixture");
      const network = Object.assign(new EventTarget(), { type: "wifi" });
      Object.defineProperty(navigator, "connection", { value: network });
    });
    await context.route("**/*", async route => {
      const request = route.request();
      const url = new URL(request.url());
      const p = url.pathname;
      if (url.origin !== origin) return route.abort();
      if (p === "/") return route.fulfill({ contentType: "text/html", body: html });
      if (!p.startsWith("/api/")) return route.fulfill({ status: 204 });
      let data = {};
      if (p === "/api/me") {
        identityChecks++;
        data = { kind: "device", id: "device-fixture", role };
      } else if (p === "/api/threads") {
        data = { threads: [{ ...view, id }] };
      } else if (p === thread) {
        snapshots++;
        data = view;
      } else if (p === thread + "/options") {
        data = { models: [], approvals: [], permissions: [] };
      } else if (p === thread + "/messages") {
        sent.push([request.method(), request.postDataJSON()]);
      } else if (p === "/api/changes") {
        changes.push(url.searchParams.get("since"));
        data = { cursor: "event-1", changed: false };
        if (changes.length > 1) await delay(1200);
        if (page.isClosed()) return;
      }
      await route.fulfill({ json: { ok: true, data } });
    });
    await page.routeWebSocket("**/*", socket => {
      const url = new URL(socket.url());
      if (url.pathname !== thread + "/stream") return;
      sockets.push([url.searchParams.get("resume"), url.searchParams.get("lastSeq")]);
      activeSocket = socket;
      if (streamErrors > 0) {
        --streamErrors;
        socket.send(JSON.stringify({ type: "error", error: "桌面连接暂不可用" }));
        return;
      }
      const seq = Number(url.searchParams.get("lastSeq")) + 1;
      socket.onMessage(raw => {
        const { ack } = JSON.parse(String(raw));
        if (ack) acks.push(ack);
      });
      socket.send(JSON.stringify(seq === 1
        ? { type: "view", view, cursor, seq }
        : { type: "delta", base: seq - 1, keep: 0, meta: view, turns: [], cursor, seq }));
    });

    await page.goto(origin + "/#thread=" + id);
    const input = page.locator(mobile ? "#mInput" : "#input");
    const cancel = page.locator(mobile ? "#mOfflineSend" : "#cxOfflineSend");
    await input.waitFor({ state: "visible" });
    await waitFor(() => acks.includes(1), "未确认首帧");
    for (const [index, action] of ["发送", "修改", "撤销权限"].entries()) {
      await context.setOffline(true);
      await page.waitForFunction(() => !navigator.onLine);
      await input.fill(action);
      if (mobile) await page.locator("#mGo").click();
      else await input.press("Enter");
      await cancel.waitFor({ state: "visible" });
      if (action === "修改") {
        await input.fill("已修改");
        await cancel.waitFor({ state: "hidden" });
      }
      if (action === "撤销权限") role = "view";
      await context.setOffline(false);
      await cancel.waitFor({ state: "hidden" });
      // 切网和前台唤醒可能接连触发，不能把同一份文字发送两次。
      await page.evaluate(() => window.dispatchEvent(new Event("online")));
      await waitFor(() => acks.includes(index + 2), "未确认续传帧");
      if (index === 0) await waitFor(() => sent.length > 0, "确认过的消息没有发送");
      assert.deepEqual(sent, [["POST", { text: "发送", attachments: [] }]]);
    }
    assert.equal(await input.inputValue(), "撤销权限");
    assert.equal(snapshots, 1);
    assert.equal(identityChecks, 3);
    assert.deepEqual(sockets, [["1", null], [cursor, "1"], [cursor, "2"], [cursor, "3"]]);
    assert.deepEqual(acks, [1, 2, 3, 4]);
    // Wi-Fi 与蜂窝网直接切换，没有 offline 事件。取消旧监听后要立即按原游标续听。
    const switchTo = type => page.evaluate(value => {
      navigator.connection.type = value;
      navigator.connection.dispatchEvent(new Event("change"));
    }, type);
    await waitFor(() => changes.at(-1) === "event-1", "缺少事件游标");
    const before = changes.length;
    streamErrors = 1;
    await switchTo("cellular");
    await waitFor(() => changes.length > before, "切网后监听没有立即恢复");
    assert.equal(changes[before], "event-1");
    assert.doesNotMatch(await page.locator("#toast").textContent(), /监听失败|读取会话失败/);
    await waitFor(() => acks.includes(5), "首帧失败后未自动恢复");
    assert.deepEqual(sockets.slice(4), [[cursor, "4"], [cursor, "4"]]);
    assert.equal(snapshots, 1);
    // 连续失败应退到只读刷新；切回 Wi-Fi 后从该快照重新建立基线。
    streamErrors = 2;
    await switchTo("wifi");
    await waitFor(() => snapshots > 1, "连续建连失败后未回退定时刷新", 8500);
    await page.locator("#syncNote").filter({ hasText: "定时刷新中" }).waitFor({ state: "attached" });
    await switchTo("cellular");
    await waitFor(() => acks.length === 6, "回退后未恢复实时连接");
    assert.deepEqual(sockets.at(-1), ["1", null]);
    activeSocket.send(JSON.stringify({ type: "revoked", reason: "设备已移除" }));
    await page.locator("#gate").waitFor({ state: "visible" });
    const count = sockets.length;
    await switchTo("wifi");
    await delay(300);
    assert.equal(sockets.length, count);
    assert.deepEqual(sent, [["POST", { text: "发送", attachments: [] }]]);
    assert.deepEqual(errors, []);
    console.log((mobile ? "触屏聊天" : "桌面会话") + "通过断网续传、待发、切网、建连失败回退与撤权校验");
  } finally {
    await context.close();
  }
}

(async () => {
  const browser = await chromium.launch({ headless: true, executablePath: process.env.CODEX_TEST_BROWSER_PATH });
  try {
    await exercise(browser, true);
    await exercise(browser, false);
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
