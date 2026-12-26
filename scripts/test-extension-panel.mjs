// node scripts/test-extension-panel.mjs <打包后的管理器可执行文件>
// 在真实 WebView2 / WKWebView 中打开本地拓展，用后台回执验证内联脚本、桥接和 DOM 更新。
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { copyFile, cp, mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as wait } from "node:timers/promises";

assert.ok(process.argv[2], "请传入打包后的管理器可执行文件路径");
const source = path.resolve(process.argv[2]);
const root = await mkdtemp(path.join(tmpdir(), "cpp-panel-test-"));
const profile = path.join(root, "profile");
const state = path.join(root, "state");
const config = path.join(root, "config");
const panel = path.join(config, "Codex++", "user_scripts", "panel-test");
const bin = path.join(root, "bin");

async function stageManager() {
  // macOS 签名绑定 Info.plist。只复制 .app 中的二进制，系统会在进入 main 前终止进程。
  const bundle = path.resolve(path.dirname(source), "../..");
  const relative = path.relative(bundle, source);
  if (process.platform === "darwin" && bundle.endsWith(".app")
      && relative === path.join("Contents", "MacOS", path.basename(source))) {
    const dest = path.join(bin, path.basename(bundle));
    await cp(bundle, dest, { recursive: true, verbatimSymlinks: true });
    return path.join(dest, relative);
  }

  const executable = path.join(bin, path.basename(source));
  await copyFile(source, executable);
  if (process.platform === "win32") {
    for (const name of await readdir(path.dirname(source))) {
      if (name.toLowerCase().endsWith(".dll")) await copyFile(path.join(path.dirname(source), name), path.join(bin, name));
    }
  }
  return executable;
}

async function port() {
  const server = createServer();
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  await new Promise(resolve => server.close(resolve));
  return String(address.port);
}

let child;
try {
  for (const dir of [bin, profile, state, panel]) await mkdir(dir, { recursive: true });
  const executable = await stageManager();
  // 启动时走管理器现有的页面导航和顶替入口，避免依赖语言、侧栏坐标或调试端口。
  await writeFile(path.join(state, "latest-status.json"), JSON.stringify({
    status: "stopped", message: "Isolated test", started_at_ms: 0,
    debug_port: Number(await port()), helper_port: Number(await port()), codex_app: null, aumid: null,
  }));
  await writeFile(path.join(state, "pending-manager-navigation.json"), JSON.stringify({ page: "weixin" }));
  await writeFile(path.join(panel, "codexpp.json"), JSON.stringify({
    id: "panel-test", name: "Panel Test", backend: { script: "backend.mjs" },
    manager: { page: "panel.html", nav: true, replaces: ["weixin"] },
  }));
  await writeFile(path.join(panel, "backend.mjs"), `
    import { writeFileSync } from "node:fs";
    export default () => ({
      echo() { return "已连接"; },
      report(value) { writeFileSync(new URL("result.json", import.meta.url), JSON.stringify(value)); },
    });
  `);
  await writeFile(path.join(panel, "panel.html"), `
    <p id="status">读取中</p>
    <script>
      (async () => {
        const api = window.codexPlusManager;
        const status = document.getElementById("status");
        status.textContent = await api.backend.call("echo");
        let isolated = false;
        try { void parent.document; } catch { isolated = true; }
        const denied = await api.data("requestLogs").then(() => false, () => true);
        await api.backend.call("report", { text: status.textContent, isolated, denied });
      })();
    </script>
  `);
  const env = {
    PATH: process.env.PATH, SystemRoot: process.env.SystemRoot, WINDIR: process.env.WINDIR,
    CODEX_PLUS_TEST_SANDBOX: root, HOME: profile, USERPROFILE: profile, CFFIXED_USER_HOME: profile, APPDATA: config,
    LOCALAPPDATA: path.join(profile, "local"), XDG_CONFIG_HOME: config,
    XDG_DATA_HOME: path.join(profile, "data"), XDG_CACHE_HOME: path.join(profile, "cache"),
    CODEX_HOME: path.join(profile, ".codex"), CODEX_SQLITE_HOME: path.join(profile, "sqlite"),
    CODEX_ELECTRON_USER_DATA_PATH: path.join(profile, "electron"),
    CLAUDE_CONFIG_DIR: path.join(profile, ".claude"), CODEX_PLUS_STATE_DIR: state,
    WEBVIEW2_USER_DATA_FOLDER: path.join(root, "webview"), CODEX_PLUS_NODE: process.execPath,
    CODEX_PLUS_MANAGER_GUARD_PORT: await port(), CODEX_PLUS_LAUNCHER_GUARD_PORT: await port(),
    CODEX_PLUS_PROTOCOL_PROXY_PORT: await port(), TEMP: root, TMP: root, TMPDIR: root,
  };
  child = spawn(executable, [], { env, cwd: bin, windowsHide: true, stdio: "ignore" });
  await once(child, "spawn");
  let result;
  const deadline = Date.now() + 45_000;
  while (Date.now() < deadline && child.exitCode === null && child.signalCode === null) {
    const text = await readFile(path.join(panel, "result.json"), "utf8").catch(() => "");
    if (text) {
      result = JSON.parse(text);
      break;
    }
    await wait(200);
  }
  if (!result) {
    const exit = child.signalCode ?? child.exitCode;
    throw new Error(exit === null ? "等待面板后台回执超时" : `管理器在面板回执前退出（${exit}）`);
  }
  assert.deepEqual(result, { text: "已连接", isolated: true, denied: true });
  console.log("面板通过后台调用更新了 DOM，沙箱和数据权限检查通过。");
} finally {
  if (child?.pid && child.exitCode === null && child.signalCode === null) {
    const stopped = once(child, "exit");
    child.kill();
    if (!await Promise.race([stopped, wait(5000, null, { ref: false })])) {
      child.kill("SIGKILL");
      await stopped;
    }
  }
  // 只移除本次 mkdtemp 创建的测试目录。
  await rm(root, { recursive: true, force: true, maxRetries: 8, retryDelay: 250 });
}
