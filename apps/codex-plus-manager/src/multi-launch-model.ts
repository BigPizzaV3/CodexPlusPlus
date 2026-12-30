export type MultiLaunchLaunchResult = {
  instanceId?: string;
  generation?: number;
  status?: string;
  message?: string;
  finishedAtMs?: number;
  debugPort?: number;
  pid?: number;
};

export type MultiLaunchInstance = {
  instanceId: string;
  generation?: number;
  windowId?: string;
  profileId?: string;
  profileName?: string;
  label?: string;
  isMain?: boolean;
  pid?: number | null;
  debugPort?: number;
  helperPort?: number;
  status: string;
  running?: boolean;
  startedAtMs?: number;
  startedAt?: string;
  appPath?: string;
  chatgptCompatEnabled?: boolean;
  /** worker 落盘的启动结果；status 为 failed 时 message 就是失败原因。 */
  launchResult?: MultiLaunchLaunchResult | null;
};

export function multiLaunchInstanceLabel(
  instance: MultiLaunchInstance,
  labels: { main: string; fallback: string } = { main: "主 Codex", fallback: "Codex 实例" },
): string {
  if (instance.isMain) return labels.main;
  return instance.profileName?.trim() || instance.label?.trim() || instance.instanceId?.trim() || labels.fallback;
}

export function multiLaunchInstanceStatus(instance: MultiLaunchInstance): string {
  return instance.status?.trim().toLowerCase() || "unknown";
}

export function multiLaunchInstanceRunning(instance: MultiLaunchInstance): boolean {
  if (typeof instance.running === "boolean") return instance.running;
  return ["running", "running_degraded", "ready", "connected", "ok"].includes(multiLaunchInstanceStatus(instance));
}

/** 停止与重启都绑定点击时看到的 worker，不能只凭可复用的供应商实例 ID。 */
export function multiLaunchInstanceRequest(instance: MultiLaunchInstance) {
  const { instanceId, generation, startedAtMs, pid } = instance;
  if (!instanceId.trim() || multiLaunchInstanceIsMain(instance)
    || !Number.isSafeInteger(generation) || !Number.isSafeInteger(startedAtMs)
    || (pid != null && !Number.isSafeInteger(pid))) return null;
  return { instanceId, generation, startedAtMs, pid: pid ?? null };
}

export function multiLaunchOutcome(instance: MultiLaunchInstance, generation: number) {
  const receipt = instance.launchResult;
  if (instance.generation !== generation || receipt?.instanceId !== instance.instanceId
    || receipt.generation !== generation) return "pending";
  if (["failed", "cleanup_failed", "stopped"].includes(receipt.status ?? "")) return "failed";
  if (multiLaunchInstanceRunning(instance) && ["ready", "ready_degraded"].includes(receipt.status ?? "")) return "ready";
  return "pending";
}

/** 主实例和 worker 的恢复共用列表快照。只传比较字段，不能让客户端指定进程。 */
export function restoreWindowRequest(instance: MultiLaunchInstance) {
  const { instanceId, isMain, generation, startedAtMs, debugPort, windowId } = instance;
  if (!multiLaunchInstanceRunning(instance) || !instanceId || !windowId || !debugPort
    || !Number.isSafeInteger(generation) || !Number.isSafeInteger(startedAtMs)
    || isMain !== (instanceId === "main")) return null;
  return { instanceId, isMain, generation, startedAtMs, debugPort, windowId };
}

export function multiLaunchInstanceVisible(instance: MultiLaunchInstance): boolean {
  return multiLaunchInstanceRunning(instance) || multiLaunchInstanceStatus(instance) !== "stopped";
}

/**
 * The main Codex is not a multi-instance RPC target.
 *
 * Its row always uses instanceId "main", which the backend rejects (#3025).
 * Stop it from the sidebar "停止 Codex" control, and restart it from the
 * top "重启 Codex" control.
 */
export function multiLaunchInstanceIsMain(instance: MultiLaunchInstance): boolean {
  return instance.isMain === true || instance.instanceId.trim() === "main";
}

export function multiLaunchInstanceCanStop(instance: MultiLaunchInstance): boolean {
  if (multiLaunchInstanceIsMain(instance)) return false;
  const status = multiLaunchInstanceStatus(instance);
  return status !== "starting" && (multiLaunchInstanceRunning(instance) || status === "unknown" || status === "failed");
}

export function multiLaunchInstanceCanRestart(instance: MultiLaunchInstance): boolean {
  if (multiLaunchInstanceIsMain(instance)) return false;
  return multiLaunchInstanceStatus(instance) !== "starting";
}

/**
 * 实例启动失败时给用户看的原因，没失败时返回空串。
 *
 * Windows 上「点了多开没窗口」以前是静默的：列表只显示运行中/未运行。
 * worker 现在会把失败原因写进 launchResult，这里把它取出来展示。
 */
export function multiLaunchInstanceFailure(instance: MultiLaunchInstance): string {
  if (multiLaunchInstanceRunning(instance)) return "";
  const result = instance.launchResult;
  if (!result || !["failed", "cleanup_failed"].includes(result.status ?? "")) return "";
  return result.message?.trim() || "Codex 实例启动失败，原因未记录。";
}

/**
 * 正在用某个供应商跑着的多开实例（不含主 Codex）。
 *
 * 多开页删除供应商前用它提醒：实例拿着自己的配置目录在跑，删掉供应商不会结束它，
 * 但之后就不能再从这里用这个供应商启动（#2801）。
 */
export function runningInstancesForProfile(instances: MultiLaunchInstance[], profileId: string): MultiLaunchInstance[] {
  const id = profileId.trim();
  if (!id) return [];
  return instances.filter((instance) => !instance.isMain
    && instance.profileId?.trim() === id
    && multiLaunchInstanceRunning(instance));
}
