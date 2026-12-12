import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { mergeMcpRows } from "./agent-mcp-model.ts";
import { IMAGE_SERVER_ID, imageBodies, imageMcpAgents, isImageRow } from "./image-mcp-model.ts";

test("按条目 id 认出生图工具行，只收集 Claude Code / Grok 里已有的表体", () => {
  const body = 'command = "/app/CodexPlusPlus"\nargs = ["--codex-plus-image-mcp", "--agent", "claude"]\n';
  const rows = mergeMcpRows([{ id: IMAGE_SERVER_ID, tomlBody: body, enabled: true }], {
    claude: [{ id: IMAGE_SERVER_ID, tomlBody: body, enabled: true }, { id: "fetch", tomlBody: 'command = "uvx"\n', enabled: true }],
  });
  const row = rows.find(isImageRow)!;
  assert.ok(row);
  assert.deepEqual(imageBodies(row), { claude: body });
  assert.deepEqual(imageBodies(undefined), {});
});

test("Codex 自带生图，生图工具只给 Claude Code 和 Grok", () => {
  assert.deepEqual(imageMcpAgents(["codex", "claude", "grok"]), ["claude", "grok"]);
  assert.deepEqual(imageMcpAgents(["codex"]), []);
});

test("后端命令已注册，MCP 页把生图行放在「Codex++ 提供」一节、默认不写进任何 Agent", () => {
  const lib = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  assert.ok(lib.includes("image_mcp_commands::image_mcp_request"));
  const main = readFileSync(new URL("../src-tauri/src/main.rs", import.meta.url), "utf8");
  assert.ok(main.includes("codex_plus_core::image_mcp::MCP_FLAG"), "主程序要能以 MCP 方式启动");
  const page = readFileSync(new URL("./ManagementPages.tsx", import.meta.url), "utf8");
  assert.match(page, /\.filter\(\(row\) => !isImageRow\(row\)\)/, "通用列表里不再出现生图行");
  assert.match(page, /invoke<ImageMcpStatus>\("image_mcp_request"/);
  // 只在用户点开关时写入：写入调用只出现在开关和「更新启动路径」里。
  assert.equal(page.match(/writeAgent\(agent, IMAGE_SERVER_ID/g)?.length, 2);
  const shim = readFileSync(new URL("../web-preview/tauri-web-shim.ts", import.meta.url), "utf8");
  assert.ok(shim.includes('case "image_mcp_request"'), "浏览器预览要模拟这个命令，否则页面空白");
});

test("生图设置抽屉为默认图片保存目录提供原生文件夹选择框", () => {
  const page = readFileSync(new URL("./ManagementPages.tsx", import.meta.url), "utf8");
  assert.match(page, /from "@tauri-apps\/plugin-dialog"/, "ManagementPages 应引入系统对话框插件以选择保存目录");
  assert.match(page, /directory:\s*true,\s*multiple:\s*false[\s\S]{0,160}选择默认图片保存目录/, "生图设置应调用原生目录选择对话框");
  assert.match(page, /pickOutputDir[\s\S]{0,120}t\("选择目录"\)/, "默认图片保存目录输入框旁应提供选择目录按钮");
  const en = readFileSync(new URL("./i18n-en.ts", import.meta.url), "utf8");
  assert.match(en, /"选择默认图片保存目录":/, "新增的目录选择对话框标题应有英文翻译");
});
