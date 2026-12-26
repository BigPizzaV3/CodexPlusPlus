#!/usr/bin/env node
/* ============================================================
   官网构建期数据脚本
   从仓库 CHANGELOG.md 提取最近版本条目，写入 site/data/releases.json，
   作为「最新动态」板块的内容（版本权威来源是 GitHub Releases）。
   赞助商不在这里：页面运行时直接读远端清单，没有构建期快照。
   用法：node site/scripts/build-data.mjs
   ============================================================ */

import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const root = join(dirname(fileURLToPath(import.meta.url)), "..", "..");
const outDir = join(root, "site", "data");

/* ---------------- 更新日志提取 ---------------- */

// CHANGELOG 顶部那一节在发版前就会写好；只列 GitHub 上已经公开发布的版本，
// 否则官网会出现一个下载不到的版本（#3291、#3241）。
// Pages 传入 gh release list 的 JSON；兼容原来的 tag 清单，本地不传时不过滤。
function publishedVersions() {
  const raw = process.env.PUBLISHED_VERSIONS;
  if (raw === undefined) return null;
  const entries = raw.trimStart().startsWith("[")
    ? JSON.parse(raw)
    : raw.split(/\s+/).filter(Boolean).map((tagName) => ({ tagName }));
  const published = new Map();
  for (const entry of entries) {
    if (entry.isDraft) continue;
    const version = entry.tagName.replace(/^v/i, "");
    published.set(version, entry);
  }
  return published;
}

function isPrerelease(version, release) {
  return release?.isPrerelease === true || version.split("+", 1)[0].includes("-");
}

function summaryText(text) {
  // 先隔离行内代码，保留通配符和标识符里的星号、下划线。
  const literals = [];
  return text
    .replace(/(`+)(.*?)\1/g, (_, ticks, code) => {
      literals.push(code);
      return "\0" + (literals.length - 1) + "\0";
    })
    .replace(/!?\[([^\]]+)\]\([^)]+\)/g, "$1")
    .replace(/(\*\*|~~)(.+?)\1/g, "$2")
    .replace(/(^|[^\w])(_{1,2}|\*)(\S(?:.*?\S)?)\2(?!\w)/g, "$1$3")
    .replace(/\0(\d+)\0/g, (_, index) => literals[index])
    .replace(/\s+/g, " ")
    .trim();
}

function releaseItems(body) {
  const items = [];
  let inItem = false;
  let fence = "";
  for (const line of body.split(/\r?\n/)) {
    const marker = line.match(/^\s*(`{3,}|~{3,})/)?.[1];
    if (marker) {
      if (!fence) fence = marker;
      else if (marker.startsWith(fence)) fence = "";
      inItem = false;
    } else if (fence || !line.trim() || /^\s*#{1,6}(?:\s|$)/.test(line)) {
      inItem = false;
    } else if (/^[-*+]\s+/.test(line)) {
      if (items.length === 5) break;
      items.push(line.slice(1).trim());
      inItem = true;
    } else if (inItem) {
      // 将续行和缩进子项合入其所属的更新，标题与独立段落到此为止。
      items[items.length - 1] += " " + line.trim().replace(/^[-*+]\s+/, "");
    }
  }
  return items.map(summaryText).filter(Boolean)
    .map((text) => (text.length > 140 ? text.slice(0, 137) + "…" : text));
}

function buildReleases() {
  const raw = readFileSync(join(root, "CHANGELOG.md"), "utf8");
  const blocks = raw.split(/^## /m).slice(1);
  const published = publishedVersions();
  // GitHub 的 Latest 可能排在多条预发布之后，也可能没有对应日志。
  let latest = published && [...published].find(([version, release]) =>
    release.isLatest && !isPrerelease(version, release))?.[0];
  const releases = [];
  for (const block of blocks) {
    if (releases.length >= 4 && latest) break;
    const headerEnd = block.indexOf("\n");
    const header = block.slice(0, headerEnd).trim(); // 如 1.7.7 - 2026-10-13
    const m = header.match(/^([\w.+-]+)\s*-\s*(.+)$/);
    if (!m) continue;
    const version = m[1];
    if (published && !published.has(version)) continue;
    const prerelease = isPrerelease(version, published?.get(version));
    if (!latest && !prerelease) latest = version;
    if (releases.length < 4) {
      const items = releaseItems(block.slice(headerEnd + 1));
      releases.push({ version, date: m[2].trim(), prerelease, items });
    }
  }
  const data = { generated_at: new Date().toISOString(), latest: latest ?? null, releases };
  writeFileSync(join(outDir, "releases.json"), JSON.stringify(data, null, 2));
  console.log(`releases.json: ${releases.length} versions (${releases.map((r) => r.version).join(", ")})`);
}

buildReleases();
