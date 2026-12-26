#!/usr/bin/env node
/**
 * 市场仓库每小时汇总脚本：扫描 GitHub 上带 `topic:codexpp-extension` 的仓库，
 * 拉取 `codexpp.json`、Release 包下载量、预览图地址、自动安全体检分级与低质量测试包标记，
 * 生成零 API 限额消耗的 `community.json` 供 Codex++ 客户端与 Web 拓展广场读取。
 *
 * 用法：GITHUB_TOKEN=<token> node scripts/build-community-index.mjs [输出路径]
 */
import fs from "node:fs/promises";
import path from "node:path";

const TOPIC = "codexpp-extension";
const TOKEN = (process.env.GITHUB_TOKEN || process.env.GH_TOKEN || "").trim();
const OUTPUT_PATH = process.argv[2] || path.resolve(process.cwd(), "community.json");

function headers(url, accept = "application/vnd.github+json") {
  const result = { Accept: accept, "User-Agent": "CodexPlusPlus-Community-Indexer/1.0" };
  // 令牌只发往 api.github.com，不发给 raw.githubusercontent.com 或其他主机。
  if (TOKEN && url.startsWith("https://api.github.com/")) {
    result.Authorization = `Bearer ${TOKEN}`;
  }
  return result;
}

async function fetchJson(url, accept) {
  const res = await fetch(url, { headers: headers(url, accept) });
  if (!res.ok) throw new Error(`${url} -> HTTP ${res.status}`);
  return res.json();
}

async function fetchManifest(repo, branch) {
  try {
    return await fetchJson(
      `https://api.github.com/repos/${repo}/contents/codexpp.json?ref=${encodeURIComponent(branch)}`,
      "application/vnd.github.raw+json",
    );
  } catch {
    return await fetchJson(
      `https://raw.githubusercontent.com/${repo}/${branch}/codexpp.json`,
      "application/json",
    );
  }
}

function isGitHubAssetUrl(url) {
  if (typeof url !== "string" || !url.startsWith("https://")) return false;
  const host = url.slice(8).split(/[/?#]/)[0] || "";
  return host === "github.com" || host === "raw.githubusercontent.com" || host.endsWith(".githubusercontent.com");
}

function resolveAssetUrl(value, repo, branch) {
  const trimmed = String(value || "").trim();
  if (!trimmed) return "";
  if (isGitHubAssetUrl(trimmed)) return trimmed;
  if (!trimmed.includes("..") && !trimmed.startsWith("/") && !trimmed.includes(":") && !trimmed.includes("\\")) {
    return `https://raw.githubusercontent.com/${repo}/${branch}/${trimmed}`;
  }
  return "";
}

function computeSafetyProfile(manifest = {}) {
  const has = (v) => (Array.isArray(v) ? v.length > 0 : Boolean(v));
  const gateway = manifest.gateway || {};
  const launch = manifest.launch || {};
  const pipeline = manifest.toolPipeline || {};
  const elevated = Boolean(
    manifest.backend?.script
    || manifest.dsh
    || launch.before
    || launch.after
    || (manifest.mcpServers && Object.keys(manifest.mcpServers).length > 0)
    || (manifest.hooks && Object.keys(manifest.hooks).length > 0)
    || has(pipeline.preExecute) || has(pipeline.execute) || has(pipeline.postExecute)
    || has(gateway.request) || has(gateway.response) || has(gateway.error) || has(gateway.replaces)
    || has(manifest.providers),
  );
  if (elevated) {
    return {
      level: "elevated",
      label: "高权限",
      summary: "含后台进程、钩子、MCP 或模型请求改写能力，请确认信任作者后再安装",
    };
  }
  const standard = Boolean(
    has(manifest.tools) || has(launch.args) || Boolean(manifest.instructions)
    || has(manifest.skills) || has(manifest.agents) || has(manifest.prompts)
    || has(manifest.replaces) || has(manifest.manager?.replaces) || Boolean(manifest.preload),
  );
  if (standard) {
    return {
      level: "standard",
      label: "工作流增强",
      summary: "扩展 Codex 技能、指令、工具或页面早期脚本，不启动常驻后台或改写网关流量",
    };
  }
  const readonly = has(manifest.permissions?.routes) || has(manifest.manager?.data);
  if (readonly) {
    return {
      level: "readonly",
      label: "只读本地",
      summary: "仅在界面运行并读取 Codex++ 白名单本地只读数据，不改写请求或启动后台进程",
    };
  }
  return {
    level: "appearance",
    label: "仅改外观",
    summary: "仅在界面运行脚本或样式，不启动后台、不接管模型请求、不调用本地接口",
  };
}

function isLowQuality(entry) {
  const repoName = String(entry.repo || "").split("/")[1]?.toLowerCase() || "";
  const idLower = String(entry.id || "").toLowerCase();
  const descLower = String(entry.description || "").toLowerCase();
  if (repoName.includes("smoke-test") || idLower.includes("smoke-test") || descLower.includes("实测包，可以删除") || descLower.includes("实测包,可以删除")) {
    return true;
  }
  const shortDigits = (s) => /^[0-9]{1,3}$/.test(String(s || "").trim());
  return entry.stars === 0 && !entry.description.trim() && (shortDigits(repoName) || shortDigits(entry.name));
}

async function fetchReleaseDownloads(repo) {
  try {
    const releases = await fetchJson(`https://api.github.com/repos/${repo}/releases?per_page=10`);
    if (!Array.isArray(releases)) return 0;
    let total = 0;
    for (const release of releases) {
      for (const asset of release.assets || []) {
        if (String(asset.name || "").endsWith(".zip")) {
          total += Number(asset.download_count || 0);
        }
      }
    }
    return total;
  } catch {
    return 0;
  }
}

async function main() {
  const repos = [];
  const seen = new Set();
  let expected;
  for (let page = 1; page <= 10; page += 1) {
    const url = `https://api.github.com/search/repositories?q=${encodeURIComponent(`topic:${TOPIC} archived:false fork:false`)}&sort=stars&order=desc&per_page=100&page=${page}`;
    const data = await fetchJson(url);
    expected ??= data.total_count;
    if (data.incomplete_results !== false || !Number.isSafeInteger(expected) || expected < 0
        || expected > 1000 || data.total_count !== expected || !Array.isArray(data.items)
        || data.items.length !== Math.min(100, expected - seen.size)) {
      throw new Error(`仓库搜索第 ${page} 页不完整或总数变化，已保留原索引，请重试。`);
    }
    for (const item of data.items) {
      const name = item.full_name?.toLowerCase();
      if (!name || seen.has(name)) throw new Error("仓库搜索分页缺失或重复，已保留原索引，请重试。");
      seen.add(name);
      if (!item.archived && !item.fork) repos.push(item);
    }
    if (seen.size === expected) break;
  }

  const entries = [];
  for (const item of repos) {
    const repo = item.full_name;
    const branch = item.default_branch || "main";
    try {
      const manifest = await fetchManifest(repo, branch);
      if (!manifest?.id || !manifest?.version) continue;
      const screenshots = (Array.isArray(manifest.screenshots) ? manifest.screenshots : [])
        .map((s) => resolveAssetUrl(s, repo, branch))
        .filter(Boolean)
        .slice(0, 6);
      const preview = resolveAssetUrl(manifest.preview, repo, branch) || screenshots[0] || "";
      const downloads = await fetchReleaseDownloads(repo);
      const entry = {
        repo,
        url: item.html_url || `https://github.com/${repo}`,
        owner: item.owner?.login || repo.split("/")[0],
        ownerAvatar: item.owner?.avatar_url || `https://github.com/${repo.split("/")[0]}.png?size=64`,
        description: manifest.description || item.description || "",
        stars: Number(item.stargazers_count || 0),
        downloads,
        license: item.license?.spdx_id && item.license.spdx_id !== "NOASSERTION" ? item.license.spdx_id : (manifest.license || ""),
        defaultBranch: branch,
        pushedAt: item.pushed_at || "",
        id: manifest.id,
        name: manifest.name || manifest.id,
        version: manifest.version,
        author: manifest.author || item.owner?.login || "",
        homepage: manifest.homepage || "",
        icon: resolveAssetUrl(manifest.icon, repo, branch),
        preview,
        screenshots,
        keywords: Array.isArray(manifest.keywords) ? manifest.keywords : [],
        safetyProfile: computeSafetyProfile(manifest),
      };
      entry.lowQuality = isLowQuality(entry);
      entries.push(entry);
    } catch {
      // 跳过无合法清单的仓库
    }
  }

  if (repos.length > 0 && entries.length === 0) {
    throw new Error(`搜索到 ${repos.length} 个仓库但未能读取任何 codexpp.json，已中止覆盖输出`);
  }

  const payload = {
    version: 1,
    generatedAt: new Date().toISOString(),
    total: entries.length,
    entries,
  };
  await fs.writeFile(OUTPUT_PATH, `${JSON.stringify(payload, null, 2)}\n`, "utf8");
  console.log(`已写入 ${OUTPUT_PATH}，共 ${entries.length} 个社区拓展。`);
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
