export type LaunchStatusSnapshot = {
  status: string;
  message: string;
  phase?: string | null;
  started_at_ms: number;
};

export type LaunchRuntimeHealthSnapshot = {
  codex_app?: { status?: string | null } | null;
  debugger?: { status?: string | null } | null;
  codex_unattached?: boolean;
} | null;

export type CodexExitNoticeKind = "none" | "unexpected_stop" | "updated_handover";

export type CodexExitNoticeDecision = {
  kind: CodexExitNoticeKind;
  nextHandledTerminalKey: string | null;
};

export type LaunchStatusResolution = "pending" | "success" | "failed" | "stale";

const SUCCESS_STATUSES = new Set(["running", "running_degraded"]);
const FAILURE_STATUSES = new Set(["failed", "crashed", "stopped"]);

const UPDATED_HANDOVER_PHASE = "updated_handover";

function terminalEventKey(latest: LaunchStatusSnapshot): string {
  return `${latest.started_at_ms}:${latest.status}:${latest.phase ?? ""}`;
}

export function classifyCodexExitNotice(
  prevStatus: string | null,
  latest: LaunchStatusSnapshot | null,
  runtimeHealth: LaunchRuntimeHealthSnapshot,
  handledTerminalKey: string | null,
): CodexExitNoticeDecision {
  const current = latest?.status;
  if (!latest || !current || !FAILURE_STATUSES.has(current)) {
    return { kind: "none", nextHandledTerminalKey: handledTerminalKey };
  }
  const eventKey = terminalEventKey(latest);
  // 首次水合、非从运行态切入、或该终态事件已被处理过，均不再重复弹窗（#3823）。
  if (!SUCCESS_STATUSES.has(prevStatus ?? "") || eventKey === handledTerminalKey) {
    return { kind: "none", nextHandledTerminalKey: eventKey };
  }
  // 用户在侧栏主动停止，不算意外退出。
  if (latest.phase === "user_stopped") {
    return { kind: "none", nextHandledTerminalKey: eventKey };
  }
  const liveCodexRunning = runtimeHealth?.codex_app?.status === "running";
  const debuggerConnected = runtimeHealth?.debugger?.status === "connected";
  // 启动器已确认自动更新换进程（退出码 0 + 新版本主进程接管），提示重启恢复增强而非报崩溃。
  if (latest.phase === UPDATED_HANDOVER_PHASE) {
    return {
      kind: debuggerConnected ? "none" : "updated_handover",
      nextHandledTerminalKey: eventKey,
    };
  }
  // 即使持久化状态仍是旧周期的 stopped，只要实时检测到新 Codex 进程仍在运行，就不能误报意外停止。
  if (liveCodexRunning) {
    return {
      kind: debuggerConnected ? "none" : "updated_handover",
      nextHandledTerminalKey: eventKey,
    };
  }
  return { kind: "unexpected_stop", nextHandledTerminalKey: eventKey };
}

export function launchCompletionNotice(status: LaunchStatusSnapshot | null, requestStartedAtMs: number) {
  const resolution = resolveLaunchStatus(status, requestStartedAtMs);
  if (resolution === "pending" || resolution === "stale") {
    return { status: "accepted", message: "启动仍在后台进行，可在概览的“最近启动”中查看状态。" };
  }
  if (resolution === "failed") {
    return { status: "failed", message: status?.message || "Codex 启动失败。" };
  }
  if (status?.status === "running_degraded") {
    return { status: "accepted", message: "Codex 已启动，增强功能仍在等待页面连接。" };
  }
  return { status: "ok", message: "Codex 已成功启动。" };
}

export function resolveLaunchStatus(
  status: LaunchStatusSnapshot | null,
  requestStartedAtMs: number,
): LaunchStatusResolution {
  if (!status || status.started_at_ms < requestStartedAtMs) return "stale";
  if (SUCCESS_STATUSES.has(status.status)) return "success";
  if (FAILURE_STATUSES.has(status.status)) return "failed";
  return "pending";
}
