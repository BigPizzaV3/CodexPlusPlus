type AutoApproveTask = { id: string; status: string; createdAtMs: number; cancelRequested?: boolean; cliModel?: string | null };
type Config = { enabled: boolean };
type Snapshot = { config: Config; tasks: readonly AutoApproveTask[] };

/** 每次开启单独创建。关闭后，即使旧请求返回，也不能重新激活这一轮。 */
export class AutoApproveSession {
  private readonly config: string;
  private ignored: Set<string> | null = null;

  constructor(config: Config) {
    this.config = JSON.stringify(config);
  }

  // 与开启时确认的协作配置绑定。编辑、保存失败或外部修改后均须重新开启。
  matches(config: Config, dirty: boolean): boolean {
    return !dirty && config.enabled && JSON.stringify(config) === this.config;
  }

  // 只使用点击后专门请求的快照。Store::snapshot 在事务内保留所有未结束任务，
  // 按 ID 划界，无需比较前后端时钟，也能区分同一毫秒内先后入库的任务。
  initialize(tasks: readonly AutoApproveTask[]) {
    this.ignored = new Set(tasks.map((task) => task.id));
  }

  takeNext(snapshot: Snapshot, dirty: boolean): string | null {
    if (!this.ignored || !this.matches(snapshot.config, dirty)) return null;
    let next: AutoApproveTask | undefined;
    for (const task of snapshot.tasks) {
      // 单次问答可以覆盖配置里的模型，必须逐次核对账号计费和模型。
      if (task.cliModel != null || task.status !== "awaiting_approval" || task.cancelRequested || this.ignored.has(task.id)) continue;
      if (!next || task.createdAtMs < next.createdAtMs
        || (task.createdAtMs === next.createdAtMs && task.id < next.id)) next = task;
    }
    // 发出前登记，失败也不自动重试。
    if (!next) return null;
    this.ignored.add(next.id);
    return next.id;
  }
}
