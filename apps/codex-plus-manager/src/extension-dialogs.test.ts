import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");

function functionSource(source: string, name: string) {
  const start = source.indexOf(`function ${name}(`);
  assert.ok(start >= 0, name);
  const end = source.indexOf("\n}\n", start);
  return source.slice(start, end);
}

test("四个拓展弹窗都走 useModalShell：焦点圈在卡片里、Esc 可关、以标题命名，role 在卡片上", () => {
  const dialogs: Array<[string, string]> = [
    ["./CommunityExtensionsPanel.tsx", "InstallDialog"],
    ["./ExtensionCuration.tsx", "CurationReviewDialog"],
    ["./ExtensionPublishDialog.tsx", "ExtensionPublishDialog"],
    ["./MyPublishedPanel.tsx", "DeleteRepoDialog"],
  ];
  for (const [file, name] of dialogs) {
    const body = functionSource(read(file), name);
    assert.match(body, /const titleId = useId\(\);/, name);
    assert.match(body, /useModalShell<HTMLDivElement>\(\{.*labelledBy: titleId \}\);/, name);
    assert.match(body, /<div className="modal-backdrop app-dialog-backdrop" \{\.\.\.backdropProps\}>/, name);
    assert.match(body, /<div className="modal-card[^"]*"[^>]*\{\.\.\.dialogProps\}>/, name);
    assert.match(body, /<h2 id=\{titleId\}>/, name);
    // 遮罩上不再挂 role="dialog"，也不再各自手写 Esc / 遮罩点击。
    assert.doesNotMatch(body, /role="dialog"|useEscapeLayer|onMouseDown=/, name);
  }
});

test("社区拓展不能替换已装的官方 / 精选版本时，安装确认框只给「关闭」", () => {
  const body = functionSource(read("./CommunityExtensionsPanel.tsx"), "InstallDialog");
  // 与后端 extension_discovery.rs 的拒绝条件一致。
  assert.match(body, /const blocked = Boolean\(prepared\.conflict && prepared\.conflict\.source === "github" && prepared\.conflict\.channel\s*&& prepared\.conflict\.channel !== "community" && prepared\.channel === "community"\);/);
  assert.match(body, /\{blocked \? \(\n\s*<Button onClick=\{onCancel\} variant="secondary">\{t\("关闭"\)\}<\/Button>\n\s*\) : \(/);
  const backend = read("../../../crates/codex-plus-core/src/extension_discovery.rs");
  assert.match(backend, /if channel == CHANNEL_COMMUNITY \{\s*if let Some\(existing\) = state\.installs\.get\(&id\)\.filter\(\|record\| record\.channel != CHANNEL_COMMUNITY\)/);
});

test("社区和精选重装保留同源拓展现有开关，首次安装默认启用", () => {
  for (const file of ["./CommunityExtensionsPanel.tsx", "./CuratedPackages.tsx"]) {
    assert.match(read(file), /<InstallDialog key=\{prepared\.token\} initialEnabled=\{installedCards\.find\(prepared\)\?\.enabled\}/);
  }
  const dialog = functionSource(read("./CommunityExtensionsPanel.tsx"), "InstallDialog");
  assert.match(dialog, /initialEnabled = true/);
  assert.match(dialog, /const \[enable, setEnable\] = useState\(initialEnabled\)/);
});

test("「版本已存在」按后端的 errorCode 判断，不匹配中文错误文案", () => {
  const body = functionSource(read("./ExtensionPublishDialog.tsx"), "ExtensionPublishDialog");
  assert.match(body, /if \(result\.errorCode === "version_taken"\) setTaken\(/);
  assert.match(body, /const versionTaken = taken\?\.version === version\.trim\(\) && taken\.repo === repoName\.trim\(\)\.toLowerCase\(\)/);
  assert.match(body, /const canPublish = .*&& !versionTaken && !locked/);
  assert.doesNotMatch(body, /request.*"bump"/);
  assert.doesNotMatch(body, /已经有 v/);
  const backend = read("../../../crates/codex-plus-core/src/extension_publish.rs");
  assert.match(backend, /error\.downcast_ref::<VersionTaken>\(\)\.map\(\|_\| "version_taken"\)/);
});

test("拓展列表的小细节：头像懒加载、提示行带 role、dsh 复制有反馈", () => {
  assert.match(read("./ExtensionCard.tsx"), /<img\s+alt=""\s+className="ext-row-avatar"\s+data-loading=\{status !== "loaded" \? "true" : undefined\}\s+decoding="async"\s+loading="lazy"\s+onError=\{\(\) => setStatus\("failed"\)\}\s+onLoad=\{\(\) => setStatus\("loaded"\)\}\s+referrerPolicy="no-referrer"\s+src=\{src\}\s*\/>/);
  for (const file of ["./CommunityExtensionsPanel.tsx", "./CuratedPackages.tsx", "./MyPublishedPanel.tsx"]) {
    const source = read(file);
    assert.match(source, /className="community-ext-notice is-error" role="alert"/, file);
    assert.match(source, /className="community-ext-notice" role="status"/, file);
  }
  const dsh = functionSource(read("./DshPluginsPanel.tsx"), "DshPluginCard");
  assert.match(dsh, /try \{\n\s*await navigator\.clipboard\.writeText\(plugin\.mcpJson\);\n\s*setCopyState\("copied"\);\n\s*\} catch \{\n\s*setCopyState\("failed"\);/);
  // 筛选数量按插件列表记忆，不随搜索词重算。
  assert.match(read("./PluginMarketScreen.tsx"), /const filterCounts = useMemo\(/);
});

test("拓展详情自己带上基础样式，不依赖先打开过插件页", () => {
  const card = read("./ExtensionCard.tsx");
  assert.match(card, /import "\.\/PluginMarketScreen\.css"/);
});

test("供应商编辑弹窗：内容靠上排，直连编辑宽到能放下模型表格的删除按钮", () => {
  const css = read("./cursor-ui.css");
  assert.match(css, /:root \.pf-modal > \.pf-body \{\s*align-content: start;/);
  assert.match(css, /:root \.gw-portal \.pf-modal\.relay-edit-modal \{\s*width: min\(860px, 100%\);/);
});

test("Agent 协作的示例提示不会被压成零高度", () => {
  const css = read("./cx-pages-settings.css");
  assert.match(css, /\.cx-collab-examples \{\s*flex: none;/);
});

test("整页滚动的页面按内容撑高，滚到最底仍有留白", () => {
  const css = read("./cursor-ui.css");
  assert.match(css, /:root \.shell \.screen:not\(\.management-screen, \.request-log-screen\) > \.cx-page \{\s*min-height: auto;/);
});

test("在线演示里「Codex 插件」页拿得到已安装列表，不会整页报错", () => {
  assert.match(read("../web-preview/tauri-web-shim.ts"), /case "list_native_installed_plugins": return \[\] as T;/);
});
