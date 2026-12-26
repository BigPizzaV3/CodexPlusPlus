import type { SessionAgent } from "./gateway-model";

export type ManagedSession = {
  id: string; title: string; cwd: string; modelProvider: string; archived: boolean;
  updatedAtMs: number | null; rolloutPath: string; dbPath: string; readOnly?: boolean;
  source?: string | null; originator?: string | null; sourceGroupKey?: string | null;
};
/** 会话页的筛选：搜索词在后端全部会话里匹配；archived 为 null 表示归档和未归档都看。 */
export type LocalSessionFilter = { query: string; archived: boolean | null; sourceGroupKey?: string | null };
export type SessionSourceRuleField = "source" | "originator";
export type SessionSourceRule = { field: SessionSourceRuleField; value: string; label: string };
export type SessionSourceGroupKind = "auto" | "rule" | "unknown";
export type SessionSourceGroupSummary = {
  key: string; kind: SessionSourceGroupKind; label: string; count: number;
  source?: string | null; originator?: string | null;
  ruleField?: SessionSourceRuleField | null; ruleValue?: string | null; sourceDisplay?: string | null;
};
export type ListSourceGroupSessionsRequest = {
  sourceGroupKey: string; query: string; cwd: string | null; archived: boolean | null; expectedSourceRulesRevision: string;
};

export function sameLocalSessionFilter(left: LocalSessionFilter, right: LocalSessionFilter): boolean {
  return left.query === right.query && left.archived === right.archived && (left.sourceGroupKey ?? null) === (right.sourceGroupKey ?? null);
}

export function sessionSourceIdentity(summary: SessionSourceGroupSummary): string {
  if (summary.kind === "rule") return `${summary.ruleField} = ${summary.ruleValue}`;
  if (summary.kind === "unknown") return "";
  const { source, sourceDisplay, originator } = summary;
  return [source && `source = ${source}${sourceDisplay && sourceDisplay !== source ? ` (${sourceDisplay})` : ""}`, originator && `originator = ${originator}`].filter(Boolean).join(" · ");
}

type SessionGroup = { key: string; label: string; translatable: boolean; path: string; total?: number; sessions: ManagedSession[]; summary?: SessionSourceGroupSummary };

export function sessionSourceGroups(sessions: ManagedSession[], summaries: SessionSourceGroupSummary[]) {
  const groups = new Map<string, SessionGroup>(summaries.map((summary) => [summary.key, {
    key: summary.key, label: summary.kind === "unknown" ? "未知来源" : summary.label,
    translatable: summary.kind === "unknown", path: "", total: summary.count, sessions: [], summary,
  }]));
  for (const session of sessions) {
    const key = session.sourceGroupKey ?? "";
    let group = groups.get(key);
    if (!group) {
      group = { key, label: "未知来源", translatable: true, path: "", sessions: [] };
      groups.set(key, group);
    }
    group.sessions.push(session);
  }
  return [...groups.values()];
}

export function sessionSourceRuleSeed(summary?: SessionSourceGroupSummary): SessionSourceRule {
  if (summary?.kind === "auto") {
    if (summary.originator) return { field: "originator", value: summary.originator, label: "" };
    if (summary.source) return { field: "source", value: summary.source, label: "" };
  }
  return { field: "originator", value: "", label: "" };
}

/** 摘要只保留自动分组的原值，规则分组未必有另一字段；只统计已知匹配的唯一会话。 */
export function sessionSourceRulePreview(
  rule: SessionSourceRule, otherRules: SessionSourceRule[], summaries: SessionSourceGroupSummary[], sessions: ManagedSession[],
): number {
  if (!rule.value.trim()) return 0;
  const originatorRules = new Set(otherRules.filter((item) => item.field === "originator").map((item) => item.value));
  const matches = (raw: Partial<Record<SessionSourceRuleField, string | null>>) =>
    raw[rule.field] === rule.value && !(rule.field === "source" && raw.originator && originatorRules.has(raw.originator));
  const counted = new Set<string>();
  let count = 0;
  for (const summary of summaries) {
    if ((summary.kind === "auto" && matches(summary)) ||
      (summary.kind === "rule" && summary.ruleField === rule.field && summary.ruleValue === rule.value)) {
      counted.add(summary.key);
      count += summary.count;
    }
  }
  const seen = new Set<string>();
  for (const session of sessions) {
    if (!seen.has(session.id) && !counted.has(session.sourceGroupKey ?? "") && matches(session)) {
      seen.add(session.id);
      count += 1;
    }
  }
  return count;
}

export function sessionSourceSuggestions(field: SessionSourceRuleField, summaries: SessionSourceGroupSummary[], sessions: ManagedSession[]): string[] {
  const values = [...summaries.map((summary) => summary[field]), ...summaries.filter((summary) => summary.ruleField === field).map((summary) => summary.ruleValue), ...sessions.map((session) => session[field])];
  return [...new Set(values.filter((value): value is string => typeof value === "string" && Boolean(value.trim())))];
}

export function validateSessionSourceRules(rules: SessionSourceRule[]) {
  const seen = new Set<string>();
  for (const [index, rule] of rules.entries()) {
    if (!rule.value.trim()) return { index, reason: "blank" } as const;
    const key = JSON.stringify([rule.field, rule.value]);
    if (seen.has(key)) return { index, reason: "duplicate" } as const;
    seen.add(key);
  }
  return null;
}
export type SessionProjectCount = { path: string; count: number };
export type SessionArchiveView = "active" | "archived" | "all";
export function sessionArchiveFilter(view: SessionArchiveView): boolean | null {
  return view === "active" ? false : view === "archived" ? true : null;
}
export function sessionArchiveView(archived: boolean | null | undefined): SessionArchiveView {
  return archived === false ? "active" : archived === true ? "archived" : "all";
}
/** 所有会话列表共用的搜索：每个词都要出现在任一字段里，不区分大小写。 */
export function matchesManagementQuery(values: string[], query: string): boolean {
  const terms = query.trim().toLocaleLowerCase().split(/\s+/).filter(Boolean);
  const text = values.join(" ").toLocaleLowerCase();
  return terms.every((term) => text.includes(term));
}

/** 与 gateway::sessions 的终端恢复命令一致。目录是字面量，不能让 shell 展开变量或通配符。 */
export function sessionResumeCommand(
  agent: SessionAgent,
  id: string,
  cwd: string,
  windows = typeof navigator !== "undefined" && /^Win/i.test(navigator.platform),
): string {
  const quote = (value: string) => windows
    ? `'${value.replaceAll("'", "''")}'`
    : `'${value.replaceAll("'", "'\\''")}'`;
  const argument = /^[A-Za-z0-9_-]+$/.test(id) ? id : quote(id);
  const command = agent === "codex" ? `codex resume ${argument}`
    : agent === "opencode" ? `opencode --session ${argument}`
    : `${agent} --resume ${argument}`;
  if (!cwd) return command;
  return windows
    ? `if (Set-Location -LiteralPath ${quote(cwd)} -PassThru) { ${command} }`
    : `cd -- ${quote(cwd)} && ${command}`;
}

/**
 * 项目路径的分组 / 展示形式：统一分隔符、去掉末尾斜杠，保留大小写与空格。
 * Windows 上 Codex 记录的 cwd 可能带长路径前缀（`\\?\C:\...`、`\\?\UNC\srv\share`），
 * 直接换斜杠会显示成 `//?/C:/...`，还会和不带前缀的同一目录分成两组（#2791）。
 * 这里去掉前缀；后端 normalized_project_path 用同一规则按项目查询会话。
 */
export function normalizeProjectPath(cwd: string): string {
  const path = cwd.replace(/\\/g, "/").replace(/\/+$/, "");
  if (/^\/\/[?.]\/UNC\//i.test(path)) return `//${path.slice(8)}`;
  const plain = /^\/\/[?.]\/[A-Za-z]:(?:\/|$)/.test(path) ? path.slice(4) : path;
  // 盘符统一大写：VS Code 里起的 Claude Code 等会把 cwd 记成 `c:\…`，和 Codex 的 `C:\…` 是同一个目录（#2937）。
  return /^[a-z]:(?:\/|$)/.test(plain) ? plain[0].toUpperCase() + plain.slice(1) : plain;
}
/**
 * 按项目或按时间分组。`label` 在按时间分组和「未知目录」时是待翻译的中文文案（`translatable` 为 true），
 * 项目名原样显示；`total` 是整个项目在筛选结果里的会话数（传了 `projects` 才有），分页只截当前页。
 */
export function sessionGroups(sessions: ManagedSession[], mode: "project" | "time", now = Date.now(), projects: SessionProjectCount[] = []) {
  const sorted = [...sessions].sort((a, b) => (b.updatedAtMs ?? 0) - (a.updatedAtMs ?? 0));
  const today = new Date(now); today.setHours(0, 0, 0, 0);
  const yesterday = new Date(today); yesterday.setDate(yesterday.getDate() - 1);
  const week = new Date(today); week.setDate(week.getDate() - ((week.getDay() + 6) % 7));
  const totals = new Map(projects.map((project) => [project.path, project.count]));
  const groups = new Map<string, SessionGroup>();
  for (const session of sorted) {
    const path = normalizeProjectPath(session.cwd);
    const timestamp = session.updatedAtMs ?? 0;
    const key = mode === "project" ? path : timestamp >= +today ? "today" : timestamp >= +yesterday ? "yesterday" : timestamp >= +week ? "week" : "earlier";
    if (!groups.has(key)) {
      const name = mode === "project" ? path.split("/").at(-1) || "" : "";
      groups.set(key, {
        key,
        label: mode === "project" ? name || "未知目录" : ({ today: "今天", yesterday: "昨天", week: "本周", earlier: "更早" }[key] || "更早"),
        translatable: mode !== "project" || !name,
        path: mode === "project" ? path : "",
        total: mode === "project" ? totals.get(path) : undefined,
        sessions: [],
      });
    }
    groups.get(key)!.sessions.push(session);
  }
  return [...groups.values()];
}
export function skillRepoKey(repo: { owner: string; name: string; branch: string; subdir: string }): string {
  return `${repo.owner}/${repo.name}@${repo.branch}${repo.subdir ? `:${repo.subdir}` : ""}`;
}
