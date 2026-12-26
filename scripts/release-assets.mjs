// 只在各平台构建结束后更新 Release。先在本地准备完整校验信息，再逐项替换，出错则恢复原附件。
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { createReadStream, lstatSync, mkdirSync, readdirSync, statSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { VERSION_PATTERN } from "./release-meta.mjs";

const sums = "SHA256SUMS.txt";
const latest = "latest.json";
const assetName = /^[a-zA-Z0-9+._-]+$/;

async function sha256(file) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(file)) hash.update(chunk);
  return hash.digest("hex");
}

function prepareMetadata(release, repo, hashes, directory, complete) {
  const manifest = [...hashes.keys()].sort().map((name) => `${hashes.get(name)}  ${name}\n`).join("");
  writeFileSync(path.join(directory, sums), manifest);
  if (!complete) return [sums];
  const tag = release.tagName;
  const names = new Set(release.assets.map((asset) => asset.name));
  for (const name of hashes.keys()) names.add(name);
  names.add(sums);
  names.delete(latest);
  // 2.9.0 以前的客户端选第一个 setup.exe，x64 必须排在 arm64 前。
  const isArm64 = (name) => /-arm64[-.]/i.test(name);
  const assets = [...names]
    .sort((a, b) => Number(isArm64(a)) - Number(isArm64(b)))
    .map((name) => ({
      name,
      url: `https://github.com/${repo}/releases/download/${tag}/${encodeURIComponent(name)}`,
      ...(hashes.has(name) ? { sha256: hashes.get(name) } : {}),
    }));
  const payload = {
    version: tag,
    prerelease: tag.includes("-"),
    url: `https://github.com/${repo}/releases/tag/${tag}`,
    body: release.body || "",
    assets,
  };
  writeFileSync(path.join(directory, latest), `${JSON.stringify(payload, null, 2)}\n`);
  return [sums, latest];
}

function validateBuilds(staged, tag, platform, existing, isDraft) {
  const prefix = `CodexPlusPlus-${tag.slice(1)}-`;
  const required = [
    `${prefix}windows-x64-setup.exe`,
    `${prefix}windows-x64.zip`,
    `${prefix}macos-universal.dmg`,
  ];
  if (!staged.size) throw new Error("本轮没有可上传的安装包");
  for (const [name, file] of staged) {
    const stat = lstatSync(file);
    if (!assetName.test(name) || !name.startsWith(prefix)
        || (platform !== "all" && !name.startsWith(`${prefix}${platform}-`))
        || !stat.isFile() || !stat.size) {
      throw new Error(`本轮发布附件无效：${name}`);
    }
  }
  let complete = true;
  for (const name of required) {
    if (staged.has(name)) continue;
    const rebuilding = platform === "all" || name.startsWith(`${prefix}${platform}-`);
    if (!rebuilding && existing.get(name)?.size > 0) continue;
    // 新草稿允许分平台累积产物。已公开版本和已有更新清单的草稿都必须保持完整。
    if (rebuilding || !isDraft || existing.has(latest)) throw new Error(`发布附件缺失或为空：${name}`);
    complete = false;
  }
  return complete;
}

function gh(...args) {
  return execFileSync("gh", args, { encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] });
}

export async function syncReleaseAssets({ tag, repo, platform, stagedDir, workDir }, run = gh) {
  if (!tag?.startsWith("v") || !VERSION_PATTERN.test(tag.slice(1)) || !repo
      || !["all", "windows", "macos", "linux"].includes(platform)) throw new Error("无效的发布参数");
  const command = (action, ...args) => run("release", action, tag, ...args, "--repo", repo);
  const view = () => JSON.parse(command("view", "--json", "assets,body,tagName,isDraft"));
  const release = view();
  if (release.tagName !== tag) throw new Error("Release 与请求的标签不一致");
  const existing = new Map(release.assets.map((asset) => [asset.name, asset]));
  const staged = new Map(readdirSync(stagedDir).sort().map((name) => [name, path.join(stagedDir, name)]));
  const complete = validateBuilds(staged, tag, platform, existing, release.isDraft);

  const original = path.join(workDir, "original");
  const next = path.join(workDir, "next");
  mkdirSync(original, { recursive: true });
  mkdirSync(next, { recursive: true });
  const previous = [...existing.keys()].filter((name) => name.startsWith("CodexPlusPlus-") || name === sums || name === latest);
  const download = (names, directory) => {
    if (!names.length) return;
    if (names.some((name) => !assetName.test(name))) throw new Error("发布附件名称不合法");
    command("download", "--dir", directory, ...names.flatMap((name) => ["--pattern", name]));
  };
  download(previous, original);
  const oldHashes = new Map();
  for (const name of previous) {
    const file = path.join(original, name);
    if (statSync(file).size !== existing.get(name).size) throw new Error(`原附件备份不完整：${name}`);
    const hash = await sha256(file);
    const digest = existing.get(name).digest;
    if (digest?.startsWith("sha256:") && digest !== `sha256:${hash}`) throw new Error(`原附件备份校验失败：${name}`);
    oldHashes.set(name, hash);
  }
  const hashes = new Map(oldHashes);
  hashes.delete(sums);
  hashes.delete(latest);
  for (const [name, file] of staged) hashes.set(name, await sha256(file));
  const metadata = prepareMetadata(release, repo, hashes, next, complete);
  for (const name of metadata) {
    const file = path.join(next, name);
    staged.set(name, file);
    hashes.set(name, await sha256(file));
  }

  const verifyRemote = async (names, expected, folder) => {
    const directory = path.join(workDir, folder);
    download(names, directory);
    for (const name of names) {
      if (await sha256(path.join(directory, name)) !== expected.get(name)) throw new Error(`上传后校验失败：${name}`);
    }
  };

  // gh --clobber 可能先删除旧文件再报错，因此调用前就要登记回滚项。
  const changed = [];
  try {
    for (const [name, file] of staged) {
      if (oldHashes.get(name) === hashes.get(name)) continue;
      changed.push(name);
      command("upload", file, ...(existing.has(name) ? ["--clobber"] : []));
    }
    await verifyRemote(changed, hashes, "uploaded");
    if (!complete) console.log("草稿已保存本轮产物，Windows x64 和 macOS 齐备后再生成 latest.json。");
  } catch (error) {
    const failures = [];
    for (const name of changed.reverse()) {
      // 恢复操作可重复执行，避免一次临时网络错误使已删除的原附件缺失。
      for (const attempt of [1, 2]) {
        try {
          if (existing.has(name)) command("upload", path.join(original, name), "--clobber");
          else if (view().assets.some((asset) => asset.name === name)) command("delete-asset", name, "--yes");
          break;
        } catch (rollbackError) {
          if (attempt === 2) failures.push(rollbackError);
        }
      }
    }
    try {
      await verifyRemote(changed.filter((name) => existing.has(name)), oldHashes, "restored");
      const added = new Set(changed.filter((name) => !existing.has(name)));
      if (added.size && view().assets.some((asset) => added.has(asset.name))) {
        throw new Error("恢复原附件时未能撤回本轮新增文件");
      }
    } catch (verificationError) {
      failures.push(verificationError);
    }
    if (failures.length) throw new AggregateError([error, ...failures], `恢复原附件失败，备份目录：${original}`);
    throw error;
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await syncReleaseAssets({
    tag: process.env.RELEASE_TAG,
    repo: process.env.GITHUB_REPOSITORY,
    platform: process.env.RELEASE_PLATFORM,
    stagedDir: path.resolve("staged"),
    workDir: path.join(process.env.RUNNER_TEMP, "release-assets"),
  });
}
