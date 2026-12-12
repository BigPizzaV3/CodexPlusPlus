export type SkillAgentState = { installed: boolean; bundled: boolean; enabled: boolean; agents?: string[]; conflict?: string | null;
  locations?: Array<{ statusError?: string | null }> };
export type SkillBatchOperation = { groupKey: string; agent: string; enabled: boolean; skillIds: string[] };
export type PendingSkillBatchOperation = SkillBatchOperation & { settledSkillIds: string[]; successfulSkillIds?: string[]; owner: symbol };

const MAX_SKILL_UPDATES = 4;
const MAX_SKILL_UPDATES_PER_REPO = 2;

export class SkillBatchRegistry {
  private failures: { count: number; details: { repoKey: string; id: string; message: string }[] } | null = null;
  private failureListeners = new Set<() => void>();
  subscribeFailures = (listener: () => void) => { this.failureListeners.add(listener); return () => { this.failureListeners.delete(listener); }; };
  getFailures = () => this.failures;
  clearFailures = () => { this.failures = null; for (const listener of this.failureListeners) listener(); };
  private updateSummary = { completed: 0, failed: 0, details: [] as string[] };
  private reportUpdateSummary?: (summary: { completed: number; failed: number; details: string[] }) => void;
  recordUpdateOutcome(id: string, outcome: { success: boolean; message: string }, report: (summary: { completed: number; failed: number; details: string[] }) => void, repoKey = "") {
    this.reportUpdateSummary = report;
    if (outcome.success) { this.updateSummary.completed++; return; }
    this.updateSummary.failed++;
    const detail = `${id}：${outcome.message}`;
    const bounded = detail.length > 240 ? `${detail.slice(0, 239).replace(/[\uD800-\uDBFF]$/, "")}…` : detail;
    const message = outcome.message.length > 240 ? `${outcome.message.slice(0, 239).replace(/[\uD800-\uDBFF]$/, "")}…` : outcome.message;
    const previous = this.failures;
    const details = previous?.details ?? [];
    this.failures = { count: (previous?.count ?? 0) + 1, details: details.some((item) => item.id === id && item.repoKey === repoKey)
      ? details.map((item) => item.id === id && item.repoKey === repoKey ? { repoKey, id, message } : item) : [...details, { repoKey, id, message }] };
    for (const listener of this.failureListeners) listener();
    if (this.updateSummary.details.length < 3) {
      this.updateSummary.details.push(bounded);
    }
  }
  private updates: { id: string; repoKey: string; command: "install_skill" | "update_skill" | "uninstall_skill"; state: "queued" | "running" }[] = [];
  private pendingUpdates: { id: string; repo: string; work: () => Promise<void> }[] = [];
  private runningUpdates = 0;
  private runningByRepo = new Map<string, number>();
  private updateListeners = new Set<() => void>();
  subscribeUpdates = (listener: () => void) => { this.updateListeners.add(listener); return () => { this.updateListeners.delete(listener); }; };
  getUpdates = () => this.updates;
  private publishUpdates(updates: typeof this.updates) { this.updates = updates; for (const listener of this.updateListeners) listener(); }
  reserveUninstall(id: string): boolean {
    if (this.updates.some((item) => item.id === id)) return false;
    this.publishUpdates([...this.updates, { id, repoKey: "", command: "uninstall_skill", state: "queued" }]);
    return true;
  }
  releaseUninstall(id: string) { this.publishUpdates(this.updates.filter((item) => item.id !== id || item.command !== "uninstall_skill")); }
  enqueueUpdate(id: string, command: "install_skill" | "update_skill", work: () => Promise<void>, repoKey = ""): boolean {
    if (this.updates.some((item) => item.id === id)) return false;
    // 同一仓库的不同分支和子目录共享限额；空来源也共享一个限额。
    const repo = repoKey.trim().split("@", 1)[0].toLowerCase();
    this.pendingUpdates.push({ id, repo, work });
    this.publishUpdates([...this.updates, { id, repoKey, command, state: "queued" }]);
    this.drainUpdates();
    return true;
  }
  private drainUpdates() {
    while (this.runningUpdates < MAX_SKILL_UPDATES) {
      const index = this.pendingUpdates.findIndex((task) => (this.runningByRepo.get(task.repo) ?? 0) < MAX_SKILL_UPDATES_PER_REPO);
      if (index < 0) return;
      const task = this.pendingUpdates.splice(index, 1)[0];
      this.runningUpdates++;
      this.runningByRepo.set(task.repo, (this.runningByRepo.get(task.repo) ?? 0) + 1);
      this.publishUpdates(this.updates.map((item) => item.id === task.id ? { ...item, state: "running" } : item));
      void Promise.resolve().then(task.work).catch(() => {}).finally(() => {
        this.runningUpdates--;
        const remaining = this.runningByRepo.get(task.repo)! - 1;
        if (remaining) this.runningByRepo.set(task.repo, remaining);
        else this.runningByRepo.delete(task.repo);
        try {
          this.publishUpdates(this.updates.filter((item) => item.id !== task.id));
          if (!this.updates.some((item) => item.command !== "uninstall_skill") && this.reportUpdateSummary) {
            const report = this.reportUpdateSummary;
            const summary = this.updateSummary;
            this.reportUpdateSummary = undefined;
            this.updateSummary = { completed: 0, failed: 0, details: [] };
            report(summary);
          }
        } finally {
          this.drainUpdates();
        }
      }).catch(() => {});
    }
  }
  private operations: PendingSkillBatchOperation[] = [];
  private listeners = new Set<() => void>();
  private settledListeners = new Set<(owner: symbol, batchProgress: boolean) => void | Promise<void>>();
  private tail: Promise<void> = Promise.resolve();
  subscribe = (listener: () => void) => { this.listeners.add(listener); return () => { this.listeners.delete(listener); }; };
  subscribeSettled = (listener: (owner: symbol, batchProgress: boolean) => void | Promise<void>) => { this.settledListeners.add(listener); return () => { this.settledListeners.delete(listener); }; };
  notifySettled(owner: symbol, batchProgress = false) { for (const listener of this.settledListeners) listener(owner, batchProgress); }
  async notifySettledAndWait(owner: symbol) { await Promise.all([...this.settledListeners].map((listener) => listener(owner, false))); }
  getSnapshot = () => this.operations;
  run<T>(work: () => Promise<T>): Promise<T> {
    const result = this.tail.then(work, work);
    this.tail = result.then(() => undefined, () => undefined);
    return result;
  }
  private publish(operations: PendingSkillBatchOperation[]) {
    this.operations = operations;
    for (const listener of this.listeners) listener();
  }
  add(operation: PendingSkillBatchOperation) { this.publish([...this.operations, operation]); }
  replace(previous: PendingSkillBatchOperation, next: PendingSkillBatchOperation) {
    this.publish(this.operations.map((item) => item === previous ? next : item));
    if (next.settledSkillIds.length > previous.settledSkillIds.length) {
      this.notifySettled(next.owner, true);
    }
  }
  remove(operation: PendingSkillBatchOperation) { this.publish(this.operations.filter((item) => item !== operation)); }
}

export function skillAgents(skill: SkillAgentState): string[] {
  return skill.agents ?? (skill.enabled ? ["codex"] : []);
}

const SKILL_AGENT_LABELS: Record<string, string> = {
  codex: "Codex",
  claude: "Claude Code",
  grok: "Grok",
  dsh: "DeepSeek Harness",
  opencode: "OpenCode",
  cursor: "Cursor",
  windsurf: "Windsurf",
};

const EXTRA_SKILL_AGENT_ORDER = ["dsh", "opencode", "cursor", "windsurf"] as const;

/** Skills / MCP 胶囊上展示的 Agent 名称（兼容扩展 Agent，如 DeepSeek Harness、OpenCode 等）。 */
export function skillAgentLabel(agent: string): string {
  return SKILL_AGENT_LABELS[agent] ?? agent;
}

/**
 * 合并 Skills 页可见的 Agent 列：
 * - 先保留按通用隐藏设置与 Grok 接入状态过滤后的核心列（`coreColumns`，保持 #3516 行为）；
 * - 再追加后端 `agentSkillsDirs` 探测到的非核心扩展 Agent（如 `dsh` / `opencode` / `cursor` / `windsurf`），
 *   排除属于 `coreAgents` 但已被过滤掉的项，避免未接入本地服务的 Grok 或用户隐藏的核心 Agent 泄漏回行内。
 */
export function resolveSkillAgentColumns(
  coreColumns: readonly string[],
  agentSkillsDirs?: Record<string, string> | null,
  coreAgents: readonly string[] = ["codex", "claude", "grok"],
): string[] {
  const coreSet = new Set(coreAgents);
  const seen = new Set(coreColumns);
  const extra = Object.keys(agentSkillsDirs ?? {})
    .filter((agent) => !seen.has(agent) && !coreSet.has(agent))
    .sort((left, right) => {
      const leftRank = EXTRA_SKILL_AGENT_ORDER.indexOf(left as (typeof EXTRA_SKILL_AGENT_ORDER)[number]);
      const rightRank = EXTRA_SKILL_AGENT_ORDER.indexOf(right as (typeof EXTRA_SKILL_AGENT_ORDER)[number]);
      if (leftRank >= 0 && rightRank >= 0) return leftRank - rightRank;
      if (leftRank >= 0) return -1;
      if (rightRank >= 0) return 1;
      return left.localeCompare(right);
    });
  return [...coreColumns, ...extra];
}

export function skillCodexStatusError(skill: SkillAgentState): string | undefined {
  return skill.locations?.find((location) => location.statusError)?.statusError || undefined;
}

export function skillBatchTargets<T extends SkillAgentState>(skills: T[], agent: string, enabled: boolean): T[] {
  return skills.filter((skill) => skill.installed && !skill.bundled && !skill.conflict
    && (agent !== "codex" || !skillCodexStatusError(skill)) && skillAgents(skill).includes(agent) !== enabled);
}

export function skillBatchState(skills: SkillAgentState[], agent: string) {
  const eligible = skills.filter((skill) => skill.installed && !skill.bundled && !skill.conflict
    && (agent !== "codex" || !skillCodexStatusError(skill)));
  const selected = eligible.filter((skill) => skillAgents(skill).includes(agent)).length;
  return { total: eligible.length, checked: eligible.length > 0 && selected === eligible.length, mixed: selected > 0 && selected < eligible.length };
}

export function skillBatchHasPending(operations: SkillBatchOperation[], skills: { id: string }[], agent: string): boolean {
  const ids = new Set(skills.map((skill) => skill.id));
  return operations.some((operation) => operation.agent === agent && operation.skillIds.some((id) => ids.has(id)));
}

// 只合并目标 Agent 的结果，避免覆盖其他操作产生的状态。
export function mergeSkillAgentResult<T extends SkillAgentState & { id: string }>(current: T[], result: T[], id: string, agent: string): T[] {
  const matches = result.filter((skill) => skill.id === id && skill.installed && !skill.bundled);
  const existing = current.filter((skill) => skill.id === id && skill.installed && !skill.bundled);
  if (matches.length !== 1 || existing.length !== 1 || matches[0].conflict || existing[0].conflict) return current;
  const updated = matches[0];
  const enabled = skillAgents(updated).includes(agent);
  return current.map((skill) => {
    if (skill.id !== id || !skill.installed || skill.bundled) return skill;
    const agents = skillAgents(skill).filter((value) => value !== agent);
    if (enabled) agents.push(agent);
    return { ...skill, agents, enabled: agent === "codex" ? enabled : skill.enabled };
  });
}
