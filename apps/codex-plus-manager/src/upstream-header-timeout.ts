/**
 * 模型请求等上游响应头的超时配置归一化（对应 settings.json 的 `upstreamStreamHeaderTimeoutSecs`）：
 * - `null` / 缺省：沿用内置默认（流式 120s、非流式与压缩 600s），保持多供应商故障转移；
 * - `0`：关闭流式与非流式模型请求的响应头等待超时；建连阶段由 `upstreamConnectTimeoutSecs` 单独控制（默认 5s，设为 0 可关闭）；
 * - 正数：按 `120~86400` 秒夹取并覆盖流式与非流式模型请求。
 */
export const UPSTREAM_HEADER_TIMEOUT_DEFAULT_SECS = 120;
export const UPSTREAM_HEADER_TIMEOUT_MIN_SECS = 120;
export const UPSTREAM_HEADER_TIMEOUT_MAX_SECS = 86_400;

export function normalizeUpstreamHeaderTimeoutSecs(value: unknown): number | null {
  if (typeof value !== "number" || !Number.isFinite(value)) return null;
  const rounded = Math.round(value);
  if (rounded < 0) return null;
  if (rounded === 0) return 0;
  return Math.min(UPSTREAM_HEADER_TIMEOUT_MAX_SECS, Math.max(UPSTREAM_HEADER_TIMEOUT_MIN_SECS, rounded));
}

export function isUpstreamHeaderTimeoutDisabled(value: number | null | undefined): boolean {
  return value === 0;
}

export function toggleUpstreamHeaderTimeoutDisabled(value: number | null | undefined): number | null {
  return isUpstreamHeaderTimeoutDisabled(value) ? null : 0;
}
