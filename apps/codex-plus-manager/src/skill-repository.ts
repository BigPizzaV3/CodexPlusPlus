import { isGitHubRepositoryHomepage } from "./github-repository.ts";

export type SkillRepository = { owner: string; name: string; branch: string; subdir: string; enabled: boolean };

export function parseSkillRepository(value: string): SkillRepository | null {
  try {
    const input = value.trim().replace(/^git\+/, "");
    if (input.split(/[?#]/, 1)[0].split("/").some(part => [".", ".."].includes(decodeURIComponent(part)))) return null;
    const url = new URL(input.includes("://") ? input : `https://github.com/${input}`);
    if (!["https:", "http:"].includes(url.protocol) || !["github.com", "www.github.com"].includes(url.hostname) || url.username || url.password || url.port) return null;
    const parts = url.pathname.replace(/\/+$/, "").split("/").slice(1).map(decodeURIComponent);
    const [owner, rawName, marker, branch, ...subdir] = parts;
    const name = rawName?.replace(/\.git$/i, "");
    if (!owner || !name || !isGitHubRepositoryHomepage(`https://github.com/${owner}/${name}`)) return null;
    if (marker === "blob" && branch && subdir.at(-1)?.toLowerCase() === "skill.md") subdir.pop();
    else if (parts.length > 2 && (marker !== "tree" || !branch)) return null;
    if (branch && /[:\\\x00-\x1f]/.test(branch)) return null;
    if (subdir.some((part) => !part || /[\\/\x00-\x1f]/.test(part))) return null;
    return { owner, name, branch: branch || "main", subdir: subdir.join("/"), enabled: true };
  } catch (error) {
    if (error instanceof TypeError || error instanceof URIError) return null;
    throw error;
  }
}

/** 同仓库可复用覆盖目标的目录；分支和路径在 Git 中区分大小写。 */
export function resolveSkillSource(value: string, repos: SkillRepository[]) {
  const parsed = parseSkillRepository(value);
  if (!parsed) return null;
  const existing = repos.filter(repo => repo.owner.toLowerCase() === parsed.owner.toLowerCase()
      && repo.name.toLowerCase() === parsed.name.toLowerCase() && repo.branch === parsed.branch
      && (!repo.subdir || repo.subdir === parsed.subdir || parsed.subdir.startsWith(`${repo.subdir}/`)))
    .sort((a, b) => b.subdir.length - a.subdir.length)[0];
  const manifest = /\/blob\/[^/]+\/(?:.*\/)?skill\.md\/?$/i.test(value.trim().split(/[?#]/, 1)[0]);
  return { repo: existing || parsed, existing: !!existing, path: parsed.subdir || (manifest ? "." : ""), manifest };
}
