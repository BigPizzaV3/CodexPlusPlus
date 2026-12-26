import { managementAgentName } from "./agent-columns.ts";
import type { SkillGroupStorage } from "./skill-groups.ts";

export type SkillAgentState = { installed: boolean; bundled: boolean; enabled: boolean; agents?: string[]; conflict?: string | null;
  locations?: Array<{ statusError?: string | null }> };
export type SkillBatchOperation = { groupKey: string; agent: string; enabled: boolean; skillIds: string[] };
export type PendingSkillBatchOperation = SkillBatchOperation & { settledSkillIds: string[]; successfulSkillIds?: string[]; owner: symbol };
export type SkillUpdateTarget = { id: string; repoKey: string; localPath?: string };
type SkillReview = SkillUpdateTarget & { reason: string; selectLocation?: boolean };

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
  // 只保存待确认的位置，不保留仓库压缩包；打开时重新核对本地文件和远端。
  private reviews: SkillReview[] = [];
  private reviewListeners = new Set<() => void>();
  subscribeReviews = (listener: () => void) => { this.reviewListeners.add(listener); return () => { this.reviewListeners.delete(listener); }; };
  getReviews = () => this.reviews;
  setReview(target: SkillUpdateTarget, review?: SkillReview) {
    const next = this.reviews.filter(item => {
      if (item.id !== target.id || item.repoKey !== target.repoKey) return true;
      // 处理指定位置后，同时撤下本组的“请选择安装位置”，保留其他位置各自的提醒。
      if (!review && !item.localPath) return false;
      return item.localPath !== target.localPath;
    });
    if (!review && next.length === this.reviews.length) return;
    if (review) next.push(review);
    this.reviews = next;
    for (const listener of this.reviewListeners) listener();
  }
  private updates: { id: string; repoKey: string; command: "install_skill" | "update_skill" | "uninstall_skill" | "local"; state: "queued" | "running" }[] = [];
  private pendingUpdates: { id: string; repo: string; work: () => Promise<void> }[] = [];
  private runningUpdates = 0;
  private runningByRepo = new Map<string, number>();
  private updateListeners = new Set<() => void>();
  subscribeUpdates = (listener: () => void) => { this.updateListeners.add(listener); return () => { this.updateListeners.delete(listener); }; };
  getUpdates = () => this.updates;
  private publishUpdates(updates: typeof this.updates) { this.updates = updates; for (const listener of this.updateListeners) listener(); }
  isWriting(id: string) {
    return this.updates.some(item => item.id === id) || this.operations.some(item => item.skillIds.includes(id));
  }
  reserveLocal(id: string, command: "uninstall_skill" | "local"): boolean {
    if (this.isWriting(id)) return false;
    this.publishUpdates([...this.updates, { id, repoKey: "", command, state: "queued" }]);
    return true;
  }
  releaseLocal(id: string) { this.publishUpdates(this.updates.filter((item) => item.id !== id)); }
  enqueueUpdate(id: string, command: "install_skill" | "update_skill", work: () => Promise<void>, repoKey = ""): boolean {
    if (this.isWriting(id)) return false;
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
      void Promise.resolve().then(task.work).catch(error => console.error("Skill 更新任务异常", task.id, error)).finally(() => {
        this.runningUpdates--;
        const remaining = this.runningByRepo.get(task.repo)! - 1;
        if (remaining) this.runningByRepo.set(task.repo, remaining);
        else this.runningByRepo.delete(task.repo);
        try {
          this.publishUpdates(this.updates.filter((item) => item.id !== task.id));
          if (!this.updates.some((item) => item.command === "install_skill" || item.command === "update_skill") && this.reportUpdateSummary) {
            const report = this.reportUpdateSummary;
            const summary = this.updateSummary;
            this.reportUpdateSummary = undefined;
            this.updateSummary = { completed: 0, failed: 0, details: [] };
            report(summary);
          }
        } finally {
          this.drainUpdates();
        }
      }).catch(error => console.error("Skill 更新任务收尾失败", task.id, error));
    }
  }
  private operations: PendingSkillBatchOperation[] = [];
  private listeners = new Set<() => void>();
  private settledListeners = new Set<(owner: symbol, batchProgress: boolean) => void | Promise<void>>();
  private bundleListeners = new Set<(groups: SkillGroupStorage) => void>();
  subscribeBundleGroups = (listener: (groups: SkillGroupStorage) => void) => {
    this.bundleListeners.add(listener);
    return () => { this.bundleListeners.delete(listener); };
  };
  notifyBundleGroups(groups: SkillGroupStorage) {
    for (const listener of this.bundleListeners) listener(groups);
  }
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

export const skillBatchRegistry = new SkillBatchRegistry();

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

/** Skills / MCP 胶囊上展示的 Agent 名称（兼容扩展 Agent，如 DeepSeek Harness、OpenCode 等）。 */
export function skillAgentLabel(agent: string): string {
  return SKILL_AGENT_LABELS[agent] ?? managementAgentName(agent);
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
