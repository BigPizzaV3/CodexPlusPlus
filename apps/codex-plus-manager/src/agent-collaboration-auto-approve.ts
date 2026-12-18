// 网页端自动批准只处理开启之后新到达的任务；已有待审批任务不连带放行。
export type AutoApproveTask = { id: string; status: string; createdAtMs: number };

/** 记录开启开关时已存在的待审批任务，它们仍由用户手动决定。 */
export function autoApproveBaselineIds(tasks: readonly AutoApproveTask[]): Set<string> {
  return new Set(tasks.filter((task) => task.status === "awaiting_approval").map((task) => task.id));
}

/**
 * 选出下一条可自动批准的新任务。ignored 同时保存开启前已有和处理失败的任务，
 * 防止旧任务被连带放行，也防止失败后反复提交。
 */
export function nextAutoApproveTask(tasks: readonly AutoApproveTask[], ignored: ReadonlySet<string>): string | null {
  let next: AutoApproveTask | undefined;
  for (const task of tasks) {
    if (task.status !== "awaiting_approval" || ignored.has(task.id)) continue;
    if (!next
      || task.createdAtMs < next.createdAtMs
      || (task.createdAtMs === next.createdAtMs && task.id < next.id)) {
      next = task;
    }
  }
  return next?.id ?? null;
}
