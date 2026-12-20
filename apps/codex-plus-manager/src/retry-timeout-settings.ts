/** Normalize retry and upstream timeout inputs before they enter the settings form. */
export const PROXY_RETRY_ATTEMPTS_DEFAULT = 5;
export const PROXY_RETRY_ATTEMPTS_MAX = 20;
export const PROXY_RETRY_INTERVAL_DEFAULT_SECS = 2;
export const PROXY_RETRY_INTERVAL_MAX_SECS = 30;
export const PROXY_RETRY_TOTAL_WAIT_DEFAULT_SECS = 120;
export const PROXY_RETRY_TOTAL_WAIT_MAX_SECS = 3_600;
export const UPSTREAM_CONNECT_TIMEOUT_DEFAULT_SECS = 5;
export const UPSTREAM_CONNECT_TIMEOUT_MAX_SECS = 300;
export const UPSTREAM_STREAM_IDLE_TIMEOUT_DEFAULT_SECS = 300;
export const UPSTREAM_STREAM_IDLE_TIMEOUT_MIN_SECS = 30;
export const UPSTREAM_STREAM_IDLE_TIMEOUT_MAX_SECS = 3_600;

function normalizeInteger(value: unknown, fallback: number, min: number, max: number): number {
  if (typeof value !== "number" || !Number.isFinite(value)) return fallback;
  return Math.min(max, Math.max(min, Math.round(value)));
}

export function normalizeRetryTimeoutSettings(value: {
  protocolProxyAutoRetryMaxAttempts?: unknown;
  protocolProxyAutoRetryIntervalSeconds?: unknown;
  protocolProxyAutoRetryTotalWaitSeconds?: unknown;
  upstreamConnectTimeoutSecs?: unknown;
  upstreamStreamIdleTimeoutSecs?: unknown;
}) {
  return {
    protocolProxyAutoRetryMaxAttempts: normalizeInteger(
      value.protocolProxyAutoRetryMaxAttempts,
      PROXY_RETRY_ATTEMPTS_DEFAULT,
      0,
      PROXY_RETRY_ATTEMPTS_MAX,
    ),
    protocolProxyAutoRetryIntervalSeconds: normalizeInteger(
      value.protocolProxyAutoRetryIntervalSeconds,
      PROXY_RETRY_INTERVAL_DEFAULT_SECS,
      0,
      PROXY_RETRY_INTERVAL_MAX_SECS,
    ),
    protocolProxyAutoRetryTotalWaitSeconds: normalizeInteger(
      value.protocolProxyAutoRetryTotalWaitSeconds,
      PROXY_RETRY_TOTAL_WAIT_DEFAULT_SECS,
      1,
      PROXY_RETRY_TOTAL_WAIT_MAX_SECS,
    ),
    upstreamConnectTimeoutSecs: normalizeInteger(
      value.upstreamConnectTimeoutSecs,
      UPSTREAM_CONNECT_TIMEOUT_DEFAULT_SECS,
      0,
      UPSTREAM_CONNECT_TIMEOUT_MAX_SECS,
    ),
    upstreamStreamIdleTimeoutSecs: normalizeInteger(
      value.upstreamStreamIdleTimeoutSecs,
      UPSTREAM_STREAM_IDLE_TIMEOUT_DEFAULT_SECS,
      UPSTREAM_STREAM_IDLE_TIMEOUT_MIN_SECS,
      UPSTREAM_STREAM_IDLE_TIMEOUT_MAX_SECS,
    ),
  };
}
