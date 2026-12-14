// 两端只编辑草稿，发布时带回预检基线，交由后端复核。
export function codexPlusValidPublishVersion(version) {
  const match = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/.exec(version);
  return !!match && !match[4]?.split(".").some(part => /^0\d+$/.test(part));
}

export function codexPlusValidPublishRepoName(value) {
  const name = value.trim();
  return name !== "." && name !== ".." && /^[A-Za-z0-9_.-]+$/.test(name);
}

export function codexPlusPublishVersion(version, part) {
  if (!codexPlusValidPublishVersion(version)) return "";
  const parts = version.split(/[-+]/, 1)[0].split(".");
  const index = ["major", "minor", "patch"].indexOf(part);
  parts[index] = String(BigInt(parts[index]) + 1n);
  return parts.fill("0", index + 1).join(".");
}

export function codexPlusPublishPayload(report, { version, repoName, license }) {
  return {
    id: report.id, version: version.trim(), baseVersion: report.version,
    account: report.gh.account, publishedRepo: report.publishedRepo,
    repoName: report.publishedRepo ? report.suggestedRepoName : repoName.trim(),
    license: report.hasLicense ? "none" : license, generateReadme: true,
  };
}

export const WEB_PLAZA_BASE_URL = "https://codexpp.cc/extensions.html";

export function extensionWebPlazaUrl(repo) {
  return `${WEB_PLAZA_BASE_URL}?repo=${encodeURIComponent(repo.trim())}`;
}

export function extensionDeepLinkUrl(repo, options) {
  const params = new URLSearchParams();
  if (repo.trim()) params.set("repo", repo.trim());
  if (options?.id) params.set("id", options.id);
  if (options?.channel) params.set("channel", options.channel);
  params.set("source", options?.source ?? "share");
  return `codexplusplus://v1/extension/install?${params.toString()}`;
}

export function buildExtensionShareMarkdown({ name, repo, description, version }, english = false) {
  const install = extensionDeepLinkUrl(repo, { source: "markdown" });
  return [
    `### ${version ? `${name} v${version}` : name}`,
    description?.trim() && `\n> ${description.trim()}`,
    `- ${english ? "Marketplace: " : "拓展广场预览与介绍："}${extensionWebPlazaUrl(repo)}`,
    `- ${english ? "Install in Codex++: " : "Codex++ 一键安装："}\`${install}\``,
    `- ${english ? "GitHub: " : "源码仓库："}https://github.com/${repo}`,
  ].filter(Boolean).join("\n");
}
