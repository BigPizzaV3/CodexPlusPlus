import type { Repo, Result, Skill, SkillLocation, SkillPayload } from "./SkillDrawers";
import { skillRepoKey } from "./management-model.ts";

type CatalogItem = Pick<Skill, "id" | "name" | "description" | "repoKey"> & { repoPath: string; contentHash: string };
export type SkillCatalog = Result & {
  catalog: CatalogItem[]; repos: Repo[]; repoCounts: Record<string, number>; repoErrors: string[];
};

function catalogInstallation(item: Pick<Skill, "name" | "description" | "repoKey" | "repoPath">, existing: Skill): Skill {
  return { ...existing, name: item.name, description: item.description, repoKey: item.repoKey, repoPath: item.repoPath, displayGroupRepoKey: null };
}

// 只覆盖仓库字段。安装位置、开关、备份和冲突始终取自当前本地清单。
export function mergeSkillCatalog(local: SkillPayload, remote: SkillCatalog, repos = remote.repos): SkillPayload {
  const enabled = new Map(repos.map(repo => [skillRepoKey(repo), repo.enabled]));
  const key = (s: { repoKey?: string; repoPath?: string }) => JSON.stringify([s.repoKey, s.repoPath]);
  const items = remote.catalog.filter(item => enabled.has(item.repoKey));
  const hashes = new Map(items.map(item => [key(item), item.contentHash]));
  const installed = new Map<string, Skill>();
  function withUpdate<T extends Skill | SkillLocation>(target: T): T {
    if (!target.repoKey || !target.repoPath || !enabled.get(target.repoKey)) return target;
    const remoteHash = hashes.get(key(target)) || "";
    const updateAvailable = Boolean(target.contentHash && remoteHash && target.contentHash !== remoteHash);
    return remoteHash === target.remoteHash && updateAvailable === target.updateAvailable
      ? target : { ...target, remoteHash, updateAvailable };
  }
  const skills = local.skills.filter(skill => skill.installed).map(skill => {
    const updated = withUpdate(skill);
    const locations = updated.locations?.map(withUpdate);
    const entry = locations?.some((loc, i) => loc !== skill.locations![i]) ? { ...updated, locations } : updated;
    if (entry.repoKey && entry.repoPath) installed.set(key(entry), entry);
    for (const loc of entry.locations || []) {
      if (loc.repoPath && loc.repoKey && !installed.has(key(loc))) installed.set(key(loc), entry);
    }
    return entry;
  });
  const repositorySkills = items.map(item => {
    const existing = installed.get(key(item));
    if (existing) return catalogInstallation(item, existing);
    const candidate: Skill = { ...item, instanceKey: item.id, installed: false, bundled: false,
      enabled: false, updateAvailable: false, remoteHash: item.contentHash, contentHash: "" };
    if (enabled.get(item.repoKey)) skills.push(candidate);
    return candidate;
  });
  return { ...local, skills, repos, repositorySkills, repoCounts: remote.repoCounts,
    repoErrors: [...(!local.inventoryOk || (!local.overviewOnly && !local.backupsOk) ? local.repoErrors : []), ...remote.repoErrors] };
}

/** 局部写回只替换同 ID 的本地安装，保留其他仓库同名项和正在使用的发现目录。 */
export function mergeScopedSkill(current: SkillPayload, patch: SkillPayload): SkillPayload {
  const id = patch.scopedId;
  if (!patch.inventoryOk) return current;
  const local = patch.skills.filter(item => item.installed && !item.bundled && item.id === id);
  const replacement = (item: Skill) => item.repoKey && item.repoPath && local.find(s => (s.repoKey === item.repoKey && s.repoPath === item.repoPath)
    || s.locations?.some(loc => loc.repoKey === item.repoKey && loc.repoPath === item.repoPath));
  const skills: Skill[] = [];
  let inserted = false;
  for (const item of current.skills) {
    if (!item.bundled && (item.installed ? item.id === id : replacement(item))) {
      if (!inserted) skills.push(...local);
      inserted = true;
    } else skills.push(item);
  }
  if (!inserted) skills.push(...local);
  const repositorySkills = current.repositorySkills.map(item => {
    const match = (!item.installed || item.id === id) && replacement(item);
    return match ? catalogInstallation(item, match) : item;
  });
  const backups = patch.backupsOk
    ? [...(patch.backups || []), ...(current.backups || []).filter(b => b.skillId !== id)]
    : current.backups;
  return { ...current, skills, repositorySkills, backups };
}

export function skillAttention(skill: Skill, conflict: boolean) {
  if (skill.managedSourceStatus === "unknown") return "无法核对";
  if (skill.managedSourceStatus === "needs-sync" || skill.conflictKind === "managed-modified") return "待同步";
  if (skill.managedSourceStatus === "different" || skill.conflictKind === "different-copies") return "副本不同";
  if (conflict) return skill.conflictKind === "equal-independent" ? "多个独立安装" : "同名冲突";
  return "";
}

export function hasSkillUpdate(skill: Skill) {
  return skill.updateAvailable || Boolean(skill.locations?.some(location => location.updateAvailable));
}

// 行操作和分组操作使用同一条路径；多来源不可按 ID 猜测要覆盖的安装。
export function skillUpdateRoute(skill: Skill, guarded: boolean) {
  if (!skill.installed || skill.bundled || !hasSkillUpdate(skill)) return null;
  if (guarded || skillAttention(skill, !!skill.conflict) || !skill.updateAvailable) return "review";
  if (skill.originalDir && skill.updateOwner !== "manager") return "preview";
  if (skill.updateOwner === "" && skill.installChannel || skill.locations?.some(location => location.rootKind === "shared")) return "review";
  return skill.managedSourceDir ? "preview" : "manager";
}
