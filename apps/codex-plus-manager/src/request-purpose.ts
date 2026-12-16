import type { RequestLogEntry } from "./app-types";

/** 旧日志也能从托管别名识别用途。普通模型名不能确认用途。 */
export function requestPurpose(entry: Pick<RequestLogEntry, "model" | "purpose">) {
  if (entry.purpose === "memoryExtract" || entry.purpose === "memory_extract" || entry.model === "cpx-memory/extract") return "记忆提取";
  if (entry.purpose === "memoryConsolidation" || entry.purpose === "memory_consolidation" || entry.model === "cpx-memory/consolidation") return "记忆整合";
  if (entry.purpose === "threadTitle" || entry.purpose === "title") return "自动起名";
  return null;
}

type DispatchEntry = Pick<RequestLogEntry, "state" | "attempts" | "locallyRejected" | "upstreamStartedAtMs" | "relayId" | "relayName" | "upstreamModel" | "statusCode" | "route">;

export function requestDispatch(entry: DispatchEntry) {
  if (entry.state === "running") return "进行中";
  const steps = entry.route?.steps ?? [];
  const attempted = steps.some(step => ["answered", "transport", "failed"].includes(step?.outcome));
  const onlySkipped = steps.every(step => step?.outcome === "skipped");
  if (entry.statusCode === 429) {
    // 冷却日志保留候选供应商和模型，仅表示原计划，不能拿它当已发送的证据。
    if (entry.route?.result === "cooling" && !entry.attempts && !steps.length && !entry.route.truncated && entry.upstreamStartedAtMs == null) return "本地冷却，未发送";
    if (entry.locallyRejected) {
      if (entry.attempts || attempted || entry.upstreamStartedAtMs != null) return "尝试上游后本地限速";
      return entry.route && !entry.route.truncated && onlySkipped ? "本地限速，未发送" : "本地限速";
    }
    if ((steps.at(-1)?.status === 429 && steps.at(-1)?.outcome === "failed") || entry.upstreamStartedAtMs != null && entry.attempts > 0) return "上游返回 429";
  }
  if (attempted || entry.upstreamStartedAtMs != null || (entry.attempts > 0 && (entry.relayId || entry.relayName))) return "已尝试上游";
  if (entry.locallyRejected && onlySkipped && !entry.route?.truncated && entry.attempts === 0 && !entry.upstreamModel && !entry.relayId && !entry.relayName) return "本地拒绝，未发送";
  return "未知";
}

/** 针对断连与 429 的反馈摘要。只输出固定枚举与计数，绝不透出原文、URL、身份或请求头。 */
export function requestDiagnostic(entry: RequestLogEntry) {
  const reason = entry.streamOutcome || entry.error || "";
  const failure = entry.success ? "ok"
    : reason.includes("上游响应流空闲超时") ? "stream_idle_timeout"
    : reason.includes("stream ended before completion event") ? "early_eof"
    : reason.includes("请求已在请求日志中手动取消") ? "cancelled"
    : reason.includes("客户端提前断开") ? "client_disconnected"
    : entry.stream ? "stream_failed" : "request_failed";
  const protocol = ["responses", "chatcompletions", "anthropicmessages", "gemini"].find(p => p === entry.wireApi?.toLowerCase());
  return JSON.stringify({
    status: entry.statusCode, dispatch: requestDispatch(entry), failure, protocol: protocol ?? "unknown",
    stream: !!entry.stream, durationMs: entry.durationMs, firstTokenMs: entry.firstTokenMs ?? null,
    attempts: entry.attempts, retries: entry.autoRetries, cooldownMs: entry.route?.coolingMs ?? null,
    upstreamStatuses: (entry.route?.steps ?? []).map(step => step.status).filter(Number.isInteger),
  }, null, 2);
}
