#!/usr/bin/env node
// 本地构建 + 重启固定开发实例 + 清理旧构建（AGENTS.md「改完即构建启动」的推荐入口）。
//
// 固定使用 dist/local-build/Codex++.app：
//   - 只替换 Contents/MacOS/CodexPlusPlus，保留 bundle 的 Info.plist / LSEnvironment / state，
//     这样每次构建都复用同一个应用身份和测试配置，不会在 Finder / Launchpad 里多出一个 Codex++。
//   - 图标源（src-tauri/icons/icon-macos.png）变了（按内容指纹判断），按打包脚本同样的方式重新生成 .icns，
//     否则换了 logo 之后 Dock 里还是旧图标。只换这一个文件，不动 Info.plist 与 bundle 身份。
//   - 旧的历史构建交给 scripts/prune-local-builds.mjs 移入废纸篓。
//
// 用法：
//   node scripts/relaunch-local.mjs                 # 构建前端 + cargo，替换固定 bundle，重启，清理旧构建
//   node scripts/relaunch-local.mjs --skip-build    # 跳过构建，用现有 target/release 二进制重装并重启
//   node scripts/relaunch-local.mjs --no-open       # 不自动启动（只替换 bundle）
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { chmodSync, cpSync, existsSync, mkdirSync, readFileSync, renameSync, rmSync, statSync, utimesSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { stopOldInstance } from "./local-build-processes.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const distDir = path.join(root, "dist");
const bundleDir = path.join(distDir, "local-build");
const bundle = path.join(bundleDir, "Codex++.app");
const bundleBinary = path.join(bundle, "Contents", "MacOS", "CodexPlusPlus");
const builtBinary = path.join(root, "target", "release", "codex-plus-plus");
const stagingDir = path.join(distDir, ".local-build-staging");
const stagingBundle = path.join(stagingDir, "Codex++.app");
const pruneScript = path.join(root, "scripts", "prune-local-builds.mjs");

/**
 * 图标源内容变了就重新生成 .icns（尺寸与 scripts/installer/macos/package-dmg.sh 一致）。返回是否更新了。
 * 不能比较修改时间：每次构建都会整体复制 bundle，复制出来的 .icns 时间总是比图标源新。
 * 所以在 Resources 里记一份图标源的 sha256，内容不同才重新生成。
 */
function refreshBundleIcon(target) {
  const source = path.join(root, "apps", "codex-plus-manager", "src-tauri", "icons", "icon-macos.png");
  if (!existsSync(source)) return false;
  let iconName = "codex-plus-plus.icns";
  try {
    iconName = execFileSync("/usr/libexec/PlistBuddy", ["-c", "Print :CFBundleIconFile", path.join(target, "Contents", "Info.plist")], { encoding: "utf8" }).trim() || iconName;
  } catch {
    // Info.plist 没写图标名时用默认名
  }
  if (!iconName.endsWith(".icns")) iconName += ".icns";
  const icns = path.join(target, "Contents", "Resources", iconName);
  const marker = path.join(target, "Contents", "Resources", ".icon-source.sha256");
  const digest = createHash("sha256").update(readFileSync(source)).digest("hex");
  if (existsSync(icns) && existsSync(marker) && readFileSync(marker, "utf8").trim() === digest) return false;
  const iconset = path.join(stagingDir, "codex-plus-plus.iconset");
  mkdirSync(iconset, { recursive: true });
  for (const [name, size] of [
    ["icon_16x16", 16], ["icon_16x16@2x", 32], ["icon_32x32", 32], ["icon_32x32@2x", 64],
    ["icon_128x128", 128], ["icon_128x128@2x", 256], ["icon_256x256", 256], ["icon_256x256@2x", 512],
    ["icon_512x512", 512], ["icon_512x512@2x", 1024],
  ]) {
    execFileSync("sips", ["-z", String(size), String(size), source, "--out", path.join(iconset, `${name}.png`)], { stdio: "ignore" });
  }
  mkdirSync(path.dirname(icns), { recursive: true });
  execFileSync("iconutil", ["-c", "icns", iconset, "-o", icns], { stdio: "inherit" });
  writeFileSync(marker, `${digest}\n`);
  console.log(`已更新应用图标：${path.relative(root, icns)}`);
  return true;
}

const args = new Set(process.argv.slice(2));
const skipBuild = args.has("--skip-build");
const noOpen = args.has("--no-open");

const run = (command, argv, options = {}) => {
  console.log(`$ ${command} ${argv.join(" ")}`);
  execFileSync(command, argv, { stdio: "inherit", ...options });
};

if (!existsSync(bundle)) {
  console.error(
    `缺少固定开发实例：${bundle}\n` +
      "按 AGENTS.md「改完即构建启动」从 /Applications/Codex++.app 复制一份并补 LSEnvironment 后再试。",
  );
  process.exit(1);
}

if (!skipBuild) {
  console.log("1/4 构建前端");
  run("npm", ["run", "vite:build"], { cwd: path.join(root, "apps/codex-plus-manager") });
  console.log("2/4 构建 release 二进制");
  run(path.join(process.env.HOME ?? "", ".cargo", "bin", "cargo"), [
    "build",
    "--release",
    "-p",
    "codex-plus-manager",
  ], {
    cwd: root,
    env: {
      ...process.env,
      PATH: `${process.env.HOME}/.cargo/bin:${process.env.PATH}`,
      // 本地实测用的 release 打开增量编译：时间几乎全花在本仓库 crate（core 25 万行）上，
      // 改一处函数体从 2 分半降到 25 秒左右；产物大小基本不变，增量缓存约占 2 GB。
      // 只作用于本脚本，CI 与发版仍是默认的非增量 release。
      CARGO_PROFILE_RELEASE_INCREMENTAL: "true",
    },
  });
}

if (!existsSync(builtBinary)) {
  console.error(`找不到构建产物：${builtBinary}，先执行 cargo build --release -p codex-plus-manager`);
  process.exit(1);
}

console.log(`3/4 原地替换 ${bundle}`);
// 先在 staging 里改好再整体换目录，避免构建/签名中途失败留下半坏的 bundle。
rmSync(stagingDir, { recursive: true, force: true });
mkdirSync(stagingDir, { recursive: true });
cpSync(bundle, stagingBundle, { recursive: true, verbatimSymlinks: true });
cpSync(builtBinary, path.join(stagingBundle, "Contents", "MacOS", "CodexPlusPlus"));
chmodSync(path.join(stagingBundle, "Contents", "MacOS", "CodexPlusPlus"), 0o755);
const iconUpdated = refreshBundleIcon(stagingBundle);
// 签名身份优先级：
//   1. Developer ID Application（按 Team ID 记账，重建后 TCC 授权不失效）；
//   2. 本机专用开发钥匙串 ~/Library/Keychains/codex-local-dev.keychain-db 里的「Codex++ Local Dev」
//      （生成固定 certificate leaf 哈希作为 Designated Requirement，重建后桌面/录屏/辅助功能授权均不失效，且无钥匙串弹窗）；
//   3. 回退 ad-hoc（"-"，每次产生新 cdhash）。
let signingId = "-";
let signingKeychain = null;
try {
  const identities = execFileSync("security", ["find-identity", "-v", "-p", "codesigning"], { encoding: "utf8" });
  const match = identities.match(/"(Developer ID Application:[^"]+)"/);
  if (match) signingId = match[1];
} catch {
  // 找不到 Developer ID 证书，继续检查本机开发钥匙串
}
if (signingId === "-") {
  const devKeychain = path.join(process.env.HOME ?? "", "Library", "Keychains", "codex-local-dev.keychain-db");
  if (existsSync(devKeychain)) {
    try {
      execFileSync(
        "security",
        ["unlock-keychain", "-p", process.env.CODEX_DEV_KEYCHAIN_PASSWORD || "codexdev", devKeychain],
        { stdio: "ignore" },
      );
      const devIds = execFileSync("security", ["find-identity", "-p", "codesigning", devKeychain], { encoding: "utf8" });
      if (devIds.includes('"Codex++ Local Dev"')) {
        signingId = "Codex++ Local Dev";
        signingKeychain = devKeychain;
      }
    } catch {
      // 钥匙串不可用时回退 ad-hoc
    }
  }
}
console.log(
  `签名身份：${
    signingId === "-"
      ? "ad-hoc（TCC 授权在重建后会失效）"
      : signingKeychain
        ? `${signingId}（固定本地开发证书，重建后 TCC 授权保持有效）`
        : signingId
  }`,
);
// 本地实例不公证，不需要苹果的安全时间戳；带上它时苹果时间戳服务一抽风整个重启就失败。
const codesignArgs = ["--force", "--deep", "--timestamp=none"];
if (signingKeychain) codesignArgs.push("--keychain", signingKeychain);
codesignArgs.push("--sign", signingId, stagingBundle);
run("codesign", codesignArgs);

// 停掉固定目录里的旧实例（只匹配固定路径，不要误杀 /Applications 里的正式版）。
//
// 同一路径下还有各客户端（Claude Code 等）拉起的 MCP 服务与钩子进程，它们不属于管理器：
// 一并结束会让开着的 Claude 会话里 codex-plus-cu / codex-plus-browser 断开、只能手动 /mcp 重连。
// 这些进程继续跑旧二进制没有问题（替换 bundle 不影响已经在跑的进程），新会话会用上新二进制。
stopOldInstance(bundleBinary);

// 只换 .app，保留 bundle 目录下的 state / 日志，测试配置不丢。
const previousBundle = path.join(bundleDir, ".Codex++.app.previous");
rmSync(previousBundle, { recursive: true, force: true });
renameSync(bundle, previousBundle);
try {
  renameSync(stagingBundle, bundle);
} catch (error) {
  renameSync(previousBundle, bundle);
  throw error;
}
rmSync(previousBundle, { recursive: true, force: true });
rmSync(stagingDir, { recursive: true, force: true });
if (iconUpdated) {
  // 换了图标：更新 bundle 时间戳并重新登记，Finder / Dock 才会丢掉缓存的旧图标。
  const now = new Date();
  utimesSync(bundle, now, now);
  try {
    execFileSync("/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister", ["-f", bundle], { stdio: "ignore" });
  } catch {
    // 登记失败不影响启动，最多 Dock 晚一点刷新
  }
}

if (!noOpen) {
  console.log("4/4 启动");
  // 正式版可同时运行且 bundle id 相同；强制启动这个路径，避免仅激活正式版。
  // open 会把调用方的环境变量带给应用：从 Claude Code / 终端里跑本脚本时，
  // 会话变量（CLAUDE_CODE_*、ANTHROPIC_*）和代理变量会一路漏进 Codex++ 拉起的 Claude，
  // 让完整功能模式的 Claude Code 绕过本地服务直连官方而 401。按访达启动的干净环境来。
  const launchEnv = Object.fromEntries(
    Object.entries(process.env).filter(([name]) => !/^(CLAUDE_CODE_|CLAUDECODE$|ANTHROPIC_|(HTTPS?|ALL|NO)_PROXY$)/i.test(name)),
  );
  // open 不带 -W，只等 LaunchServices 接受请求。启动失败就不要继续清理旧构建。
  run("open", ["-n", bundle], { env: launchEnv });
} else {
  console.log("4/4 已跳过启动（--no-open）");
}

console.log("清理历史本地构建");
run(process.execPath, [pruneScript, "--apply"]);

const stat = statSync(bundleBinary);
console.log(`完成：${bundleBinary}（${(stat.size / 1024 / 1024).toFixed(1)} MB）`);
