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

/** 兼容流式日志的 code=… 和上游 JSON 错误。模型不支持音频时另有错误码。 */
export function isAudioProcessingUnavailable(error: string): boolean {
  return /(?:^|[\s，,：:])code\s*=\s*audio_processing_unavailable(?=$|[\s，,；;])/i.test(error)
    || /"code"\s*:\s*"audio_processing_unavailable"/i.test(error);
}

/** 手动中断沿用失败日志格式，流式请求可能只在 streamOutcome 里标记。 */
export function requestWasCancelled(entry: Pick<RequestLogEntry, "success" | "streamOutcome" | "error">): boolean {
  return !entry.success && (entry.streamOutcome || entry.error || "").includes("请求已在请求日志中手动取消");
}

/** 针对断连与 429 的反馈摘要。只输出固定枚举与计数，绝不透出原文、URL、身份或请求头。 */
export function requestDiagnostic(entry: RequestLogEntry) {
  const reason = entry.streamOutcome || entry.error || "";
  const failure = entry.success ? "ok"
    : reason.includes("上游响应流空闲超时") ? "stream_idle_timeout"
    : reason.includes("stream ended before completion event") ? "early_eof"
    : requestWasCancelled(entry) ? "cancelled"
    : reason.includes("客户端提前断开") ? "client_disconnected"
    : isPayloadTooLarge(entry) ? "payload_too_large"
    : isAudioProcessingUnavailable(entry.error || reason) ? "audio_processing_unavailable"
    : entry.stream ? "stream_failed" : "request_failed";
  const protocol = ["responses", "chatcompletions", "anthropicmessages", "gemini"].find(p => p === entry.wireApi?.toLowerCase());
  return JSON.stringify({
    status: entry.statusCode, dispatch: requestDispatch(entry), failure, protocol: protocol ?? "unknown",
    stream: !!entry.stream, durationMs: entry.durationMs, firstTokenMs: entry.firstTokenMs ?? null,
    attempts: entry.attempts, retries: entry.autoRetries, cooldownMs: entry.route?.coolingMs ?? null,
    upstreamStatuses: (entry.route?.steps ?? []).map(step => step.status).filter(Number.isInteger),
    // 只输出体积类数字，不含任何内容；旧日志没有这些字段时不输出。
    bodyBytes: nonNegativeInt(entry.requestBodyBytes),
    imageCount: nonNegativeInt(entry.inlineImageCount),
    imageBytes: nonNegativeInt(entry.inlineImageBytes),
    payloadShrunk: entry.payloadShrunk === true ? true : undefined,
  }, null, 2);
}

function nonNegativeInt(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? Math.round(value) : undefined;
}

/** HTTP 413：请求体超过上游（或本地代理）的体积上限。 */
export function isPayloadTooLarge(entry: Pick<RequestLogEntry, "statusCode" | "success">): boolean {
  return !entry.success && entry.statusCode === 413;
}

/** 字节数格式化为 B / KiB / MiB / GiB（保留一位小数）。 */
export function formatByteSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "-";
  if (bytes < 1024) return `${Math.round(bytes)} B`;
  const units = ["KiB", "MiB", "GiB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(1)} ${units[unit]}`;
}

export type RequestPayloadFacts = {
  bodySize: string;
  imageCount: number;
  imageSize: string | null;
  shrunk: boolean;
};

/** 展开明细里的请求体体积信息；没有 requestBodyBytes（旧日志）时返回 null，不显示。 */
export function requestPayloadFacts(entry: Pick<RequestLogEntry, "requestBodyBytes" | "inlineImageCount" | "inlineImageBytes" | "payloadShrunk">): RequestPayloadFacts | null {
  const body = nonNegativeInt(entry.requestBodyBytes);
  if (body === undefined) return null;
  const imageCount = nonNegativeInt(entry.inlineImageCount) ?? 0;
  const imageBytes = nonNegativeInt(entry.inlineImageBytes);
  return {
    bodySize: formatByteSize(body),
    imageCount,
    imageSize: imageCount > 0 && imageBytes !== undefined ? formatByteSize(imageBytes) : null,
    shrunk: entry.payloadShrunk === true,
  };
}

function htmlText(fragment: string): string {
  return fragment
    .replace(/<[^>]*>/g, " ")
    .replace(/&nbsp;/gi, " ")
    .replace(/&amp;/gi, "&")
    .replace(/&lt;/gi, "<")
    .replace(/&gt;/gi, ">")
    .replace(/&quot;/gi, "\"")
    .replace(/&#39;/gi, "'")
    .replace(/\s+/g, " ")
    .trim();
}

/**
 * 失败请求在列表里直接显示的错误摘要：上游返回 JSON 时取里面的 message；
 * 返回 nginx / OpenResty 等 HTML 错误页时取 title（或 h1）加服务端标识；否则取第一行。
 */
export function requestErrorSummary(error: string): string {
  const text = error.trim();
  try {
    const value = JSON.parse(text) as { error?: { message?: unknown } | string; message?: unknown };
    const message = typeof value.error === "string" ? value.error : value.error?.message ?? value.message;
    if (typeof message === "string" && message.trim()) return message.trim();
  } catch {
    // 不是 JSON，按原文处理。
  }
  const htmlStart = text.search(/<!doctype\s+html|<html[\s>]/i);
  if (htmlStart >= 0) {
    const prefix = text.slice(0, htmlStart).replace(/\s+/g, " ").trim();
    const html = text.slice(htmlStart);
    const title = htmlText(/<title[^>]*>([\s\S]*?)<\/title>/i.exec(html)?.[1] ?? "")
      || htmlText(/<h1[^>]*>([\s\S]*?)<\/h1>/i.exec(html)?.[1] ?? "");
    // nginx / OpenResty 错误页的服务端标识在最后一个不含 h1 的 <center> 里。
    const centers = [...html.matchAll(/<center[^>]*>([\s\S]*?)<\/center>/gi)]
      .filter((match) => !/<h1/i.test(match[1]))
      .map((match) => htmlText(match[1]))
      .filter(Boolean);
    const server = centers.at(-1);
    const detail = title || htmlText(html);
    const summary = server && server !== title ? `${detail}（${server}）` : detail;
    if (summary) return prefix ? `${prefix}${/[：:]$/.test(prefix) ? "" : " "}${summary}` : summary;
  }
  return text.split("\n")[0] ?? text;
}
