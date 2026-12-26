import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

function fixture(context, script, mock) {
  const root = mkdtempSync(path.join(tmpdir(), "codex-maintenance-"));
  context.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(path.join(root, "scripts"));
  for (const file of [script, "release-meta.mjs"]) {
    copyFileSync(new URL(`../${file}`, import.meta.url), path.join(root, "scripts", file));
  }
  const preload = path.join(root, "fixture.mjs");
  writeFileSync(preload, `
    import fs from "node:fs";
    import cp from "node:child_process";
    import { syncBuiltinESMExports } from "node:module";
    cp.execFileSync = () => { throw new Error("unexpected command"); };
    globalThis.fetch = () => { throw new Error("unexpected request"); };
    ${mock}
    syncBuiltinESMExports();
  `);
  return {
    read: (file) => readFileSync(path.join(root, file), "utf8"),
    write(file, text) {
      mkdirSync(path.dirname(path.join(root, file)), { recursive: true });
      writeFileSync(path.join(root, file), text);
    },
    run(args, env = {}) {
      return spawnSync(process.execPath, ["--import", pathToFileURL(preload).href, "scripts/" + script, ...args], {
        cwd: root, env: { PATH: "", ...env }, encoding: "utf8",
      });
    },
  };
}

test("校验所有版本文件后才写入，第四个文件替换失败则还原前面三个", (context) => {
  const f = fixture(context, "release.mjs", `
    cp.execFileSync = (command, args) => {
      if (command === "gh") return "[]";
      if (args.includes("--abbrev-ref")) return "main";
      if (args.includes("--verify")) throw new Error("missing tag");
      if (["status", "fetch", "merge-base", "ls-remote"].includes(args[0])) return "";
      throw new Error("unexpected git call");
    };
    const rename = fs.renameSync;
    fs.renameSync = (before, after) => {
      if (after.endsWith("package-lock.json")) throw new Error("simulated rename failure");
      rename(before, after);
    };
  `);
  const app = "apps/codex-plus-manager/";
  const files = {
    "CHANGELOG.md": "## 1.0.1 - 2026-12-26\n\nfixture\n",
    "Cargo.toml": '[workspace.package]\nversion = "1.0.0"\n',
    "Cargo.lock": '[[package]]\r\nname = "codex-plus-core"\r\nversion = "1.0.0"\r\n',
    [app + "package.json"]: '{"name": "fixture", "version": "1.0.0"}',
    [app + "package-lock.json"]: JSON.stringify({
      version: "1.0.0", packages: { "": { name: "fixture", version: "1.0.0" } },
    }, null, 2).replaceAll("\n", "\r\n"),
    [app + "src-tauri/tauri.conf.json"]: '{"version": "1.0.0"}',
    [app + "web-preview/tauri-web-shim.ts"]: 'current_version: "1.0.0"',
  };
  for (const [name, text] of Object.entries(files)) f.write(name, text);
  const dry = f.run(["--dry-run", "1.0.1"]);
  assert.equal(dry.status, 0, dry.stderr);
  const result = f.run(["1.0.1"]);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /simulated rename failure/);
  for (const [name, text] of Object.entries(files)) assert.equal(f.read(name), text, name);
});

test("claude-local 升级失败恢复原文件，旧锁即使与清单只差精确提交也要修复", (context) => {
  const f = fixture(context, "bump-claude-local.mjs", `
    cp.execFileSync = (command, args) => {
      if (command === "git") {
        if (args.includes("ls-remote")) return "2".repeat(40);
        if (args.includes("log")) return "2222222 fixture";
        return "";
      }
      if (command !== "cargo") throw new Error("unexpected command");
      fs.writeFileSync("Cargo.lock", process.env.NEW_LOCK);
      if (process.env.FAIL) throw new Error("simulated cargo failure");
    };
  `);
  const manifest = "crates/codex-plus-core/Cargo.toml";
  const old = "1".repeat(40);
  const next = "2".repeat(40);
  const pin = (rev) => `claude-local = { git = "mock://fixture", rev = "${rev}" }\r\n`;
  const lock = (rev, sha = rev) => `[[package]]\r\nname = "claude-local"\r\nsource = "git+mock://fixture?rev=${rev}#${sha}"\r\n`;
  f.write(manifest, pin(old));
  f.write("Cargo.lock", lock(old));
  assert.match(f.run([], { FAIL: "1", NEW_LOCK: "broken" }).stderr, /simulated cargo failure/);
  assert.equal(f.read(manifest), pin(old));
  assert.equal(f.read("Cargo.lock"), lock(old));
  f.write(manifest, pin(next));
  f.write("Cargo.lock", lock(next, old));
  assert.equal(f.run(["--check"]).status, 1);
  assert.equal(f.run([], { NEW_LOCK: lock(next) }).status, 0);
  assert.equal(f.read("Cargo.lock"), lock(next));
  assert.equal(f.run(["--check"]).status, 0);
});

test("卸载钩子只为明确的普通用户恢复，并传递失败状态", { skip: process.platform === "win32" }, (context) => {
  const bin = mkdtempSync(path.join(tmpdir(), "codex-uninstall-"));
  context.after(() => rmSync(bin, { recursive: true, force: true }));
  // PATH 只含替身。记录 env 的参数就退出，禁止执行真实 runuser 或应用。
  writeFileSync(path.join(bin, "id"), '#!/bin/sh\nif [ "$1" = -nu ]; then echo fixture; else echo 1234; fi\n', { mode: 0o755 });
  writeFileSync(path.join(bin, "env"), '#!/bin/sh\necho "$@"\nexit "${RESULT:-0}"\n', { mode: 0o755 });
  const script = fileURLToPath(new URL("../installer/linux/pre-uninstall.sh", import.meta.url));
  const run = (env) => spawnSync("/bin/sh", [script], { env: { PATH: bin, ...env }, encoding: "utf8" });
  for (const input of [{}, { SUDO_UID: "0" }, { PKEXEC_UID: "unknown" }]) {
    const result = run(input);
    assert.equal(result.status, 0);
    assert.match(result.stderr, /--codex-plus-uninstall-cleanup/);
    assert.equal(result.stdout, "");
  }
  for (const input of [{ SUDO_UID: "1234" }, { PKEXEC_UID: "1234" }]) {
    const result = run(input);
    assert.equal(result.status, 0);
    assert.match(result.stdout, /^-i PATH=\S+ runuser -u fixture -- \/usr\/bin\/codex-plus-plus --codex-plus-uninstall-cleanup/);
  }
  assert.equal(run({ SUDO_UID: "9876" }).status, 1);
  assert.equal(run({ SUDO_UID: "1234", RESULT: "7" }).status, 7);
});

test("社区搜索不完整、短页、重复翻页都保留上一份快照", (context) => {
  const f = fixture(context, "build-community-index.mjs", `
    const pages = JSON.parse(process.env.PAGES);
    globalThis.fetch = async (url) => ({
      ok: true,
      json: async () => url.includes("/search/repositories") ? pages.shift()
        : url.includes("/releases") ? [] : { id: "demo", version: "1.0.0" },
    });
  `);
  const page = (total, items, incomplete = false) => ({ total_count: total, items, incomplete_results: incomplete });
  const items = Array.from({ length: 100 }, (_, i) => ({ full_name: `owner/repo-${i}` }));
  f.write("community.json", "previous");
  for (const pages of [
    [page(0, [], true)], [page(2, items.slice(0, 1), true)], [page(2, items.slice(0, 1))],
    [page(101, items), page(101, items.slice(0, 1))], [page(1001, items)],
  ]) {
    const result = f.run([], { PAGES: JSON.stringify(pages) });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /已保留原索引/);
    assert.equal(f.read("community.json"), "previous");
  }
  const pages = [page(101, items), page(101, [{ full_name: "owner/last" }])];
  assert.equal(f.run([], { PAGES: JSON.stringify(pages) }).status, 0);
  assert.equal(JSON.parse(f.read("community.json")).total, 101);
});

test("模型增量按当前可见性判断，恢复旧模型时保留本地元数据", { skip: process.platform === "win32" }, (context) => {
  const root = mkdtempSync(path.join(tmpdir(), "codex-models-"));
  context.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(path.join(root, "scripts"));
  mkdirSync(path.join(root, "assets"));
  const sync = "scripts/sync_official_models.py";
  copyFileSync(new URL("../../" + sync, import.meta.url), path.join(root, sync));
  const file = path.join(root, "assets", "codex-models.json");
  const before = JSON.stringify({ models: [{ slug: "gpt-reserve", visibility: "hide", custom: true }] });
  writeFileSync(file, before);
  const mock = `
import io, runpy, urllib.request
urllib.request.urlopen = lambda *args, **kwargs: io.BytesIO(b'''{"models":[
    {"slug":"future-hidden","visibility":"hide"},
    {"slug":"gpt-reserve","visibility":"list"},
    {"slug":"codex-auto-review","visibility":"list","comp_hash":"unused"}
]}''')
runpy.run_path("scripts/sync_official_models.py", run_name="__main__")
`;
  const run = (...args) => spawnSync("python3", ["-I", "-B", "-c", mock, ...args], {
    cwd: root, env: { PATH: process.env.PATH }, encoding: "utf8",
  });
  assert.equal(run("--check").status, 1);
  assert.equal(readFileSync(file, "utf8"), before);
  const applied = run();
  assert.equal(applied.status, 0, applied.stderr);
  assert.deepEqual(JSON.parse(readFileSync(file, "utf8")).models, [
    { slug: "gpt-reserve", visibility: "list", custom: true },
    { slug: "codex-auto-review", visibility: "list" },
  ]);
  assert.equal(run("--check").status, 0);
});

test("市场目录、布局、技能和包大小全部取自固定 Git 版本，保留中文及制表符路径", (context) => {
  const f = fixture(context, "build-plugin-market-index.mjs", `
    import assert from "node:assert/strict";
    const revision = "1".repeat(40);
    const plugin = "markets/source/plugins/0123456789abcdef";
    cp.execFileSync = (command, args) => {
      assert.equal(command, "git");
      if (args.includes("rev-parse")) return revision;
      if (args.includes("ls-tree")) {
        assert.ok(args.includes("-z"));
        assert.equal(args.at(-1), revision);
        if (args.includes("-d")) return "040000 tree " + revision + "\\t" + plugin + "\\0";
        return ["directory.json", "directory-layout.json", plugin + "/plugin.json", plugin + "/skills/翻\\t译/SKILL.md"]
          .map((name) => "100644 blob " + revision + "    123\\t" + name + "\\0").join("");
      }
      assert.ok(args.includes("show"));
      assert.ok(args.at(-1).startsWith(revision + ":"));
      if (args.at(-1).endsWith(":directory.json")) return JSON.stringify({ entries: [{
        marketState: "ready", marketplaceRoot: "source", archiveFile: "0123456789abcdef.zip", manifestName: "demo",
      }] });
      if (args.at(-1).endsWith(":directory-layout.json")) return JSON.stringify({
        sections: [{ slug: "demo", title: { en: "Saved" }, plugins: ["demo"] }],
      });
      return JSON.stringify({ name: "demo" });
    };
  `);
  f.write("directory.json", '{"entries":[]}');
  f.write("directory-layout.json", '{"sections":[]}');
  const result = f.run([".", "out.json"]);
  assert.equal(result.status, 0, result.stderr);
  const index = JSON.parse(f.read("out.json"));
  assert.equal(index.revision, "1".repeat(40));
  assert.equal(index.sections[0].title.en, "Saved");
  assert.equal(index.plugins[0].skills, 1);
  assert.equal(index.plugins[0].bytes, 246);
});
