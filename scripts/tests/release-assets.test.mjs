import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { test } from "node:test";
import { syncReleaseAssets } from "../release-assets.mjs";

const tag = "v3.0.0-beta.1";
const prefix = `CodexPlusPlus-${tag.slice(1)}-`;
const setup = prefix + "windows-x64-setup.exe";
const zip = prefix + "windows-x64.zip";
const arm = prefix + "windows-arm64-setup.exe";
const dmg = prefix + "macos-universal.dmg";
const deb = prefix + "linux-amd64.deb";
const sums = "SHA256SUMS.txt";
const latest = "latest.json";
const hash = (text) => createHash("sha256").update(text).digest("hex");

function fixture(context, incoming, { fail, corrupt, draft, restoreFailure, badDigest } = {}) {
  const workDir = mkdtempSync(path.join(tmpdir(), "codex-release-"));
  context.after(() => rmSync(workDir, { recursive: true, force: true }));
  const stagedDir = path.join(workDir, "staged");
  mkdirSync(stagedDir);
  for (const name of incoming) writeFileSync(path.join(stagedDir, name), `new ${name}`);
  const original = new Map(draft ? [] : [arm, setup, zip, dmg, sums, latest].map((name) => [name, `old ${name}`]));
  const remote = new Map(original);
  const uploads = [];
  function cli(command, action, releaseTag, ...args) {
    assert.equal(command, "release");
    assert.equal(releaseTag, tag);
    assert.deepEqual(args.slice(-2), ["--repo", "fixture/repo"]);
    if (action === "view") return JSON.stringify({
      tagName: tag,
      isDraft: Boolean(draft),
      body: "release notes",
      assets: [...remote].map(([name, text]) => ({
        name, size: Buffer.byteLength(text), digest: "sha256:" + hash(name === badDigest ? "different" : text),
      })),
    });
    if (action === "download") {
      const folder = args[1];
      mkdirSync(folder, { recursive: true });
      for (let i = 2; i < args.length - 2; i += 2) {
        assert.equal(args[i], "--pattern");
        const name = args[i + 1];
        const damaged = path.basename(folder) === "uploaded" && name === corrupt;
        writeFileSync(path.join(folder, name), damaged ? "bad bytes" : remote.get(name));
      }
      return;
    }
    if (action === "upload") {
      const name = path.basename(args[0]);
      uploads.push(name);
      if (args.includes("--clobber")) remote.delete(name);
      if (fail === name) {
        fail = null;
        throw new Error("模拟上传中断");
      }
      if (restoreFailure === name && path.basename(path.dirname(args[0])) === "original") {
        restoreFailure = null;
        throw new Error("模拟恢复时短暂断网");
      }
      remote.set(name, readFileSync(args[0], "utf8"));
      return;
    }
    if (action === "delete-asset") return remote.delete(args[0]);
    assert.fail(`unexpected gh release ${action}`);
  }
  return {
    remote, original, uploads,
    sync: (platform = "all") => syncReleaseAssets({ tag, repo: "fixture/repo", platform, stagedDir, workDir }, cli),
  };
}

test("全部补跑缺少本轮 Windows 安装包时，已公开的附件与摘要保持一致", async (context) => {
  const f = fixture(context, [dmg]);
  await assert.rejects(f.sync(), /windows-x64-setup/);
  assert.deepEqual(f.uploads, []);
  assert.deepEqual(f.remote, f.original);
});

test("原附件备份与服务端摘要不符时在首次覆盖前中止", async (context) => {
  const f = fixture(context, [dmg], { badDigest: dmg });
  await assert.rejects(f.sync("macos"), /备份校验失败/);
  assert.deepEqual(f.uploads, []);
  assert.deepEqual(f.remote, f.original);
});

test("单平台补跑合并其他平台的实际内容，旧客户端仍优先看到 x64", async (context) => {
  const f = fixture(context, [dmg]);
  await f.sync("macos");
  assert.deepEqual(f.uploads, [dmg, sums, latest]);
  const payload = JSON.parse(f.remote.get(latest));
  assert.equal(payload.version, tag);
  assert.equal(payload.prerelease, true);
  assert.equal(payload.assets.find(({ name }) => name.endsWith("setup.exe")).name, setup);
  for (const name of [setup, zip, arm, dmg]) {
    const digest = hash(f.remote.get(name));
    assert.equal(payload.assets.find((asset) => asset.name === name).sha256, digest);
    assert.ok(f.remote.get(sums).includes(`${digest}  ${name}\n`));
  }
});

test("草稿首次发布允许 Linux 缺包", async (context) => {
  const f = fixture(context, [setup, zip, dmg], { draft: true });
  await f.sync();
  assert.deepEqual(new Set(f.remote.keys()), new Set([setup, zip, dmg, sums, latest]));
});

test("新草稿可先存单平台产物，门槛齐备才写更新清单", async (context) => {
  const first = fixture(context, [dmg], { draft: true });
  await first.sync("macos");
  assert.deepEqual(new Set(first.remote.keys()), new Set([dmg, sums]));
  const next = fixture(context, [setup, zip], { draft: true });
  for (const [name, text] of first.remote) next.remote.set(name, text);
  await next.sync("windows");
  assert.deepEqual(new Set(next.remote.keys()), new Set([setup, zip, dmg, sums, latest]));
  const assets = JSON.parse(next.remote.get(latest)).assets;
  assert.equal(assets.find(({ name }) => name === dmg).sha256, hash(first.remote.get(dmg)));
});

for (const fail of [dmg, sums, latest]) {
  test(`覆盖 ${fail} 时中断会恢复原包、原元数据并撤回新增附件`, async (context) => {
    const f = fixture(context, [setup, zip, dmg, deb], { fail });
    await assert.rejects(f.sync(), /模拟上传中断/);
    assert.deepEqual(f.remote, f.original);
  });
}

test("上传后读回内容不一致会还原原有附件", async (context) => {
  const f = fixture(context, [deb], { corrupt: deb });
  await assert.rejects(f.sync("linux"), /上传后校验失败/);
  assert.deepEqual(f.remote, f.original);
});

test("回滚时短暂断网会重新恢复原附件", async (context) => {
  const f = fixture(context, [dmg], { fail: latest, restoreFailure: dmg });
  await assert.rejects(f.sync("macos"), /模拟上传中断/);
  assert.deepEqual(f.remote, f.original);
});
