import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { loadExtensionPreview, renderCodexPlusMarkdown } from "./extension-markdown.js";
import { codexPlusPublishVersion, codexPlusValidPublishVersion, codexPlusValidPublishRepoName, codexPlusPublishPayload } from "./extension-publish.js";

test("发布仓库只接受单个名称，不接受路径或空值", () => {
  assert.ok(codexPlusValidPublishRepoName(" notes-v2.1_demo "));
  for (const invalid of [" ", ".", "..", "user/repo", "a b"]) assert.equal(codexPlusValidPublishRepoName(invalid), false);
});

test("两端共享版本草稿：递增清零、预发布、非法版本及预检基线", () => {
  const report = Object.freeze({ id: "notes", version: "2.1.65", publishedRepo: "me/notes", suggestedRepoName: "notes", hasLicense: true, gh: { account: "me" } });
  for (const [part, value] of [["patch", "2.1.66"], ["minor", "2.2.0"], ["major", "3.0.0"]] as const) {
    assert.equal(codexPlusPublishVersion(report.version, part), value);
  }
  assert.equal(codexPlusPublishVersion("1.0.4-rc.2+local", "minor"), "1.1.0");
  for (const bad of ["", "2.1", "01.0.0", "1.0.0-01", "1.2.3+foo/bar", "2.0.0-alpha..1", "1.2.3-a_b"]) {
    assert.equal(codexPlusValidPublishVersion(bad), false);
  }
  assert.deepEqual(codexPlusPublishPayload(report, { version: " 2.2.0 ", repoName: "other", license: "mit" }), {
    id: "notes", version: "2.2.0", baseVersion: "2.1.65", account: "me", publishedRepo: "me/notes", repoName: "notes", license: "none", generateReadme: true,
  });
});

test("管理器与多开 worker 在启动 helper 前均登记拓展市场和发布路由", () => {
  const lib = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  const commands = readFileSync(new URL("../src-tauri/src/commands.rs", import.meta.url), "utf8");
  const routes = lib.slice(lib.indexOf("fn register_extension_market_routes()"), lib.indexOf("fn register_codex_bridge_routes()"));
  assert.match(routes, /register_host_route\("\/extension-market\/community", community\)/);
  assert.match(routes, /register_host_route\("\/extension-market\/published", published\)/);
  const gui = lib.slice(lib.indexOf("fn register_codex_bridge_routes()"), lib.indexOf("pub fn run()"));
  assert.match(gui, /register_extension_market_routes\(\);/);
  assert.match(lib.slice(lib.indexOf("pub fn run()")), /register_codex_bridge_routes\(\);/);
  const worker = commands.slice(commands.indexOf("fn run_codex_multi_worker("));
  const launch = worker.indexOf("codex_plus_launcher::start_with_receipt(");
  assert.ok(launch > 0);
  assert.match(worker.slice(0, launch), /crate::register_extension_market_routes\(\);/);
});

test("同一图片合并读取，文件版本变化后重新读取，失败可重试", async () => {
  const requests: string[] = [];
  const request = async (action: "preview", { src }: { src: string }) => {
    assert.equal(action, "preview");
    requests.push(src);
    if (requests.length === 2) throw new Error("expired");
    return { url: `image-${requests.length}` };
  };
  const src = "codexpp-preview:user:test:1";
  const next = "codexpp-preview:user:test:2";
  assert.equal(await loadExtensionPreview("https://example.org/img", request), "https://example.org/img");
  assert.deepEqual(await Promise.all([loadExtensionPreview(src, request), loadExtensionPreview(src, request)]), ["image-1", "image-1"]);
  assert.equal(await loadExtensionPreview(src, request), "image-1");
  await assert.rejects(loadExtensionPreview(next, request), /expired/);
  assert.equal(await loadExtensionPreview(next, request), "image-3");
  assert.deepEqual(requests, [src, next, next]);
});

test("README 支持仓库内相对图片与嵌套行内格式，属性里不能还原 HTML", () => {
  const baseUrl = "https://example.org/owner/project/ref/";
  const html = renderCodexPlusMarkdown('[`docs`](https://example.org) ![a](assets/cover.png) ![b](../private.png) ![`x`](https://example.org/y) ![c](https://example.org/`x`)', { baseUrl });
  assert.match(html, /<code>docs<\/code><\/a>/);
  assert.ok(html.includes(`src="${baseUrl}assets/cover.png"`));
  assert.doesNotMatch(html, /private\.png|alt="<code>|\/<code>|\0/);
  assert.equal(renderCodexPlusMarkdown(">".repeat(10000) + "text").match(/<blockquote>/g)?.length, 32);
});
