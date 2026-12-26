export type GroupableSkill = { id: string; repoKey: string; bundled: boolean; instanceKey?: string; conflict?: string | null; conflictKind?: string | null; displayGroupRepoKey?: string | null };
export type GroupableRepository = { owner: string; name: string };
export type SkillGroup<T> = { key: string; label: string; kind: "builtin" | "user" | "repo" | "custom"; items: T[] };
export type SkillGroupSortDirection = "asc" | "desc";
type DisplayableSkill = GroupableSkill & {
  installed: boolean;
  enabled: boolean;
  agents?: string[];
  repoPath?: string;
  updateAvailable?: boolean;
  locations?: Array<{ rootKind: string; updateAvailable?: boolean }>;
  safeDisableAgents?: string[];
};
export type SkillGroupStorage = Record<string, unknown> & {
  names: string[];
  assignments: Record<string, string>;
  assignmentsByIdentity: Record<string, string>;
  order: string[];
  sortDirection: SkillGroupSortDirection | null;
  aliases: Record<string, string>;
};

export const BUILTIN_SKILL_GROUP = "builtin";
export const USER_SKILL_GROUP = "user";
export const customSkillGroupKey = (name: string) => `custom:${name}`;
export const repositorySkillGroupKey = (name: string) => `repo:${name}`;
export const skillIdentityKey = (skill: Pick<GroupableSkill, "repoKey" | "id" | "instanceKey" | "conflict">) =>
  JSON.stringify(skill.instanceKey && skill.instanceKey !== skill.id
    ? ["instance", skill.id, skill.instanceKey] : [skill.repoKey, skill.id]);
export const skillGroupIdentityKey = (skill: GroupableSkill) => skill.conflictKind === "equal-independent"
  ? JSON.stringify(["aggregate", skill.id]) : skillIdentityKey(skill);

/** 同组内不同 Agent 的安装共用一行，仍保留每个物理安装的身份。 */
export function aggregateSkillGroupItems<T extends DisplayableSkill>(skills: T[]): Array<T & { displayInstances?: T[] }> {
  const candidates = new Map<string, T[]>();
  for (const skill of skills) {
    if (!skill.installed || skill.bundled) continue;
    candidates.set(skill.id, [...(candidates.get(skill.id) || []), skill]);
  }
  const merged = new Map<string, T & { displayInstances: T[] }>();
  for (const [id, instances] of candidates) {
    if (instances.length < 2 || instances.some((item) => !item.locations?.length)) continue;
    const owners = new Set<string>();
    let overlaps = false;
    for (const item of instances) {
      const agents = new Set(item.locations!.map((location) => location.rootKind === "shared" ? "codex" : location.rootKind));
      if ([...agents].some((agent) => owners.has(agent))) overlaps = true;
      for (const agent of agents) owners.add(agent);
    }
    const sources = new Set(instances.filter((item) => skillRepositoryName(item.repoKey))
      .map((item) => item.repoKey));
    if (overlaps || sources.size > 1) continue;
    const agents = [...new Set(instances.flatMap((item) => item.agents ?? (item.enabled ? ["codex"] : [])))];
    merged.set(id, {
      ...instances[0], repoKey: "", repoPath: "", originalDir: null, updateOwner: "",
      updateAvailable: instances.some(item => item.updateAvailable || item.locations?.some(location => location.updateAvailable)),
      agents, enabled: agents.includes("codex"), locations: instances.flatMap((item) => item.locations || []),
      safeDisableAgents: [...new Set(instances.flatMap((item) => item.safeDisableAgents || []))],
      displayInstances: instances,
    } as T & { displayInstances: T[] });
  }
  const emitted = new Set<string>();
  return skills.flatMap((skill) => {
    const item = skill.installed && !skill.bundled ? merged.get(skill.id) : undefined;
    if (!item) return [skill];
    if (emitted.has(skill.id)) return [];
    emitted.add(skill.id);
    return [item];
  });
}

function aggregateLegacyAssignment(
  skill: GroupableSkill,
  assignmentsByIdentity: Record<string, string>,
): string | null | undefined {
  const existing = skillIdentityKey(skill);
  if (Object.prototype.hasOwnProperty.call(assignmentsByIdentity, existing)) return assignmentsByIdentity[existing];
  const values = Object.entries(assignmentsByIdentity).filter(([key]) => {
    try {
      const tuple: unknown = JSON.parse(key);
      return Array.isArray(tuple) && tuple.length === 2 && tuple[1] === skill.id && tuple[0] !== "aggregate";
    } catch (error) {
      if (!(error instanceof SyntaxError)) throw error;
      return false;
    }
  }).map(([, value]) => value);
  if (!values.length) return undefined;
  return values.every((value) => value === values[0]) ? values[0] : null;
}

export function migrateSkillInstanceAssignments(
  assignmentsByIdentity: Record<string, string>,
  assignments: Record<string, string>,
  skills: GroupableSkill[],
  customNames: string[],
): Record<string, string> {
  let migrated = assignmentsByIdentity;
  for (const skill of skills) {
    if (skill.bundled || !skill.instanceKey || skill.instanceKey === skill.id) continue;
    const key = skillGroupIdentityKey(skill);
    if (Object.prototype.hasOwnProperty.call(migrated, key)) continue;
    if (skill.conflictKind === "equal-independent") {
      const value = aggregateLegacyAssignment(skill, migrated);
      if (typeof value === "string") {
        if (migrated === assignmentsByIdentity) migrated = { ...assignmentsByIdentity };
        migrated[key] = value;
      } else if (value === undefined && Object.prototype.hasOwnProperty.call(assignments, skill.id)) {
        const legacy = assignments[skill.id];
        const name = legacySkillCustomGroupName(legacy, customNames);
        if (migrated === assignmentsByIdentity) migrated = { ...assignmentsByIdentity };
        migrated[key] = name === null ? legacy : customSkillGroupKey(name);
      }
      continue;
    }
    const previousKeys = [
      JSON.stringify([skill.repoKey, skill.id, skill.instanceKey]),
      JSON.stringify(["", skill.id, skill.instanceKey]),
      ...(!skill.conflict ? [JSON.stringify([skill.repoKey, skill.id])] : []),
    ];
    const previousKey = previousKeys.find((previous) => Object.prototype.hasOwnProperty.call(migrated, previous));
    let value: string;
    if (previousKey !== undefined) value = migrated[previousKey];
    else if (!skill.conflict && Object.prototype.hasOwnProperty.call(assignments, skill.id)) {
      const legacy = assignments[skill.id];
      const name = legacySkillCustomGroupName(legacy, customNames);
      value = name === null ? legacy : customSkillGroupKey(name);
    } else continue;
    if (migrated === assignmentsByIdentity) migrated = { ...assignmentsByIdentity };
    migrated[key] = value;
  }
  return migrated;
}

export function migrateSkillGroupAssignments(
  assignments: Record<string, string>,
  changes: Array<{ id: string; fromRepoKey: string; toRepoKey: string }>,
): Record<string, string> {
  const migrated = { ...assignments };
  for (const change of changes) {
    const from = skillIdentityKey({ id: change.id, repoKey: change.fromRepoKey });
    const to = skillIdentityKey({ id: change.id, repoKey: change.toRepoKey });
    if (from === to || !Object.prototype.hasOwnProperty.call(migrated, from)) continue;
    // 目标身份可能已有用户设置，保留它，避免覆盖另一项的分组。
    if (!Object.prototype.hasOwnProperty.call(migrated, to)) migrated[to] = migrated[from];
    delete migrated[from];
  }
  return migrated;
}

/** 导入渠道不是仓库；只有明确的 owner/repo@branch 来源才创建仓库分组。 */
export function skillRepositoryName(repoKey: string): string | null {
  const match = /^([^/@:]+\/[^/@:]+)@[^:]+(?::.*)?$/.exec(repoKey);
  return match?.[1] ?? null;
}

export function defaultSkillGroupKey(skill: GroupableSkill): string {
  if (skill.bundled) return BUILTIN_SKILL_GROUP;
  const repository = skillRepositoryName(skill.repoKey) || skillRepositoryName(skill.displayGroupRepoKey || "");
  return repository ? repositorySkillGroupKey(repository) : USER_SKILL_GROUP;
}

export function legacySkillCustomGroupName(value: string, customNames: string[]): string | null {
  if (customNames.includes(value)) return value;
  const name = value.startsWith("custom:") ? value.slice(7) : "";
  return customNames.includes(name) ? name : null;
}

export function skillGroupAssignment(
  skill: GroupableSkill,
  customNames: string[],
  assignments: Record<string, string>,
  assignmentsByIdentity: Record<string, string>,
): string {
  const key = skillGroupIdentityKey(skill);
  // 空字符串表示主动选择按来源，不能再回退到旧的 ID 分配。
  if (Object.prototype.hasOwnProperty.call(assignmentsByIdentity, key)) return assignmentsByIdentity[key];
  if (skill.conflictKind === "equal-independent") {
    const legacy = aggregateLegacyAssignment(skill, assignmentsByIdentity);
    if (legacy !== undefined) return legacy ?? "";
  }
  // 旧设置不能证明属于哪一份冲突内容。
  if (skill.conflict && skill.conflictKind !== "equal-independent") return "";
  const previousKey = JSON.stringify([skill.repoKey, skill.id]);
  if (Object.prototype.hasOwnProperty.call(assignmentsByIdentity, previousKey)) return assignmentsByIdentity[previousKey];
  const legacy = Object.prototype.hasOwnProperty.call(assignments, skill.id) ? assignments[skill.id] : "";
  const customName = legacySkillCustomGroupName(legacy, customNames);
  return customName === null ? legacy : customSkillGroupKey(customName);
}

export function readSkillGroupStorage(value: string | null): SkillGroupStorage {
  let stored: Record<string, unknown> = {};
  try {
    const parsed = JSON.parse(value || "{}");
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) stored = parsed;
  } catch {}
  const stringRecord = (input: unknown): Record<string, string> => input && typeof input === "object" && !Array.isArray(input)
    ? Object.fromEntries(Object.entries(input).filter((entry): entry is [string, string] => typeof entry[1] === "string")) : {};
  const sortDirection: SkillGroupSortDirection | null = stored.sortDirection === "asc" || stored.sortDirection === "desc" ? stored.sortDirection : null;
  return {
    ...stored,
    names: Array.isArray(stored.names) ? stored.names.filter((name): name is string => typeof name === "string" && name.trim().length > 0) : [],
    assignments: stringRecord(stored.assignments),
    assignmentsByIdentity: stringRecord(stored.assignmentsByIdentity),
    order: Array.isArray(stored.order) ? stored.order.filter((key): key is string => typeof key === "string") : [],
    sortDirection,
    aliases: stringRecord(stored.aliases),
  };
}

export function groupSkills<T extends GroupableSkill>(
  visible: T[],
  known: T[],
  customNames: string[],
  assignments: Record<string, string>,
  order: string[],
  labels: { builtin: string; user: string; source: (skill: T) => string },
  includeEmpty = true,
  aliases: Record<string, string> = {},
  assignmentsByIdentity: Record<string, string> = {},
  knownRepositories: GroupableRepository[] = [],
): SkillGroup<T>[] {
  const groups = new Map<string, SkillGroup<T>>();
  const sourceLabels = new Map(known.map((skill) => [defaultSkillGroupKey(skill),
    skillRepositoryName(skill.repoKey) ? labels.source(skill)
      : skillRepositoryName(skill.displayGroupRepoKey || "") || labels.source(skill)]));
  const add = (key: string, label: string, kind: SkillGroup<T>["kind"]) => {
    if (!groups.has(key)) groups.set(key, { key, label, kind, items: [] });
  };
  if (includeEmpty) {
    add(BUILTIN_SKILL_GROUP, labels.builtin, "builtin");
    add(USER_SKILL_GROUP, labels.user, "user");
    for (const name of customNames) add(customSkillGroupKey(name), name, "custom");
    for (const skill of known) {
      const name = !skill.bundled && (skillRepositoryName(skill.repoKey) || skillRepositoryName(skill.displayGroupRepoKey || ""));
      if (name) {
        const key = repositorySkillGroupKey(name);
        add(key, aliases[key] || (skillRepositoryName(skill.repoKey) ? labels.source(skill) : name) || name, "repo");
      }
    }
    // 与后端仓库配置的 owner/name 规则一致，导入渠道本身不创建仓库组。
    for (const repo of knownRepositories) {
      if (!/^[A-Za-z0-9._-]+$/.test(repo.owner) || !/^[A-Za-z0-9._-]+$/.test(repo.name)) continue;
      const name = `${repo.owner}/${repo.name}`;
      const key = repositorySkillGroupKey(name);
      add(key, aliases[key] || name, "repo");
    }
  }
  for (const skill of visible) {
    const assignment = skillGroupAssignment(skill, customNames, assignments, assignmentsByIdentity);
    let key = defaultSkillGroupKey(skill);
    if (!skill.bundled && assignment === USER_SKILL_GROUP) key = USER_SKILL_GROUP;
    else if (!skill.bundled && assignment.startsWith("custom:") && customNames.includes(assignment.slice(7))) key = assignment;
    else if (!skill.bundled && assignment.startsWith("repo:") && assignment.length > 5) key = assignment;
    if (key === BUILTIN_SKILL_GROUP) add(key, labels.builtin, "builtin");
    else if (key === USER_SKILL_GROUP) add(key, labels.user, "user");
    else if (key.startsWith("custom:")) add(key, key.slice(7), "custom");
    else add(key, aliases[key] || sourceLabels.get(key) || key.slice(5), "repo");
    groups.get(key)!.items.push(skill);
  }
  const position = new Map(order.map((key, index) => [key, index]));
  return [...groups.values()].sort((first, second) => {
    const pinned = (group: SkillGroup<T>) => group.kind === "builtin" ? 0 : group.kind === "user" ? 1 : 2;
    const rank = pinned(first) - pinned(second);
    if (rank) return rank;
    const firstPosition = position.get(first.key) ?? Number.MAX_SAFE_INTEGER;
    const secondPosition = position.get(second.key) ?? Number.MAX_SAFE_INTEGER;
    return firstPosition - secondPosition || first.label.localeCompare(second.label);
  });
}

export function sortSkillGroupsByName<T>(groups: SkillGroup<T>[], direction: SkillGroupSortDirection): SkillGroup<T>[] {
  const pinned = groups.filter((group) => group.kind === "builtin" || group.kind === "user");
  const movable = groups.filter((group) => group.kind === "repo" || group.kind === "custom")
    .sort((first, second) => (direction === "asc" ? 1 : -1) * first.label.localeCompare(second.label));
  return [...pinned, ...movable];
}

export function sortSkillGroupKeys<T>(groups: SkillGroup<T>[], direction: SkillGroupSortDirection): string[] {
  return sortSkillGroupsByName(groups, direction)
    .filter((group) => group.kind === "repo" || group.kind === "custom").map((group) => group.key);
}

export function nextSkillGroupSortDirection(direction: SkillGroupSortDirection | null): SkillGroupSortDirection {
  return direction === "asc" ? "desc" : "asc";
}

/* —— 迁移包（#2852）：分组存在本窗口里，导出时把分组键写进包，导入后按包写回 —— */

/** 迁移包里的一个 Skill：`group` 是分组键（`custom:<名称>` / `repo:<owner/name>`），空串表示按来源。 */
export type SkillBundleSkill = { id: string; group: string };
export type SkillBundleExportGroup = { key: string; label: string; bundleGroup: string; ids: string[] };

/** 能导出的分组：每组里已安装、非内置的 Skill（同一 id 只列一次）；没有可导出 Skill 的分组不列。 */
export function skillBundleExportGroups<T extends GroupableSkill & { installed: boolean }>(groups: SkillGroup<T>[]): SkillBundleExportGroup[] {
  return groups.flatMap((group) => {
    if (group.kind === "builtin") return [];
    const ids = [...new Set(group.items.filter((skill) => skill.installed && !skill.bundled).map((skill) => skill.id))];
    // 「用户」分组就是按来源的默认位置，包里不记分组。
    return ids.length ? [{ key: group.key, label: group.label, bundleGroup: group.kind === "user" ? "" : group.key, ids }] : [];
  });
}

/** 选中的分组 → 导出请求。一个 Skill 出现在多个分组里时（同名冲突的几份）算进最前面的那个。 */
export function skillBundleSelections(groups: SkillBundleExportGroup[], selected: ReadonlySet<string>): { skills: SkillBundleSkill[]; groups: string[] } {
  const seen = new Set<string>();
  const skills: SkillBundleSkill[] = [];
  const keys: string[] = [];
  for (const group of groups) {
    if (!selected.has(group.key)) continue;
    if (group.bundleGroup) keys.push(group.bundleGroup);
    for (const id of group.ids) {
      if (seen.has(id)) continue;
      seen.add(id);
      skills.push({ id, group: group.bundleGroup });
    }
  }
  return { skills, groups: keys };
}

/**
 * 导入迁移包后恢复分组：补上包里的自建分组名，把包里的 Skill 指回各自的分组，包里的分组顺序接在已有顺序后面。
 * 包里按来源（空串）的 Skill 不动本机已有的分组设置。
 */
export function applySkillBundleGroups<T extends GroupableSkill & { installed: boolean }>(
  bundle: { groups: string[]; skills: SkillBundleSkill[] },
  known: T[],
  current: { names: string[]; assignmentsByIdentity: Record<string, string>; order: string[] },
): { names: string[]; assignmentsByIdentity: Record<string, string>; order: string[] } {
  const names = [...current.names];
  const assignmentsByIdentity = { ...current.assignmentsByIdentity };
  for (const skill of bundle.skills) {
    const group = skill.group.trim();
    const custom = group.startsWith("custom:") ? group.slice(7).trim() : "";
    if (!custom && !(group.startsWith("repo:") && group.length > 5)) continue;
    if (custom && !names.includes(custom)) names.push(custom);
    const key = custom ? customSkillGroupKey(custom) : group;
    for (const item of known) {
      if (item.id === skill.id && item.installed && !item.bundled) assignmentsByIdentity[skillGroupIdentityKey(item)] = key;
    }
  }
  const order = [...current.order];
  for (const key of bundle.groups) if (key && !order.includes(key)) order.push(key);
  return { names, assignmentsByIdentity, order };
}

export function moveSkillGroup<T>(groups: SkillGroup<T>[], from: string, to: string): string[] {
  const movable = groups.filter((group) => group.kind === "repo" || group.kind === "custom").map((group) => group.key);
  const source = movable.indexOf(from);
  const destination = movable.indexOf(to);
  if (source < 0 || destination < 0 || source === destination) return movable;
  movable.splice(destination, 0, ...movable.splice(source, 1));
  return movable;
}
