// 请求日志页。
import { invoke } from "@tauri-apps/api/core";
import { Check, ChevronRight, Copy, RefreshCw, X } from "lucide-react";
import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Switch } from "./gateway-ui";
import { AppSelect, type AppSelectOption } from "./AppSelect";
import { appConfirm } from "./app-dialog";
import { refreshRequestCapture, setRequestCapture, useRequestCapture } from "./request-capture-confirm";
import { maskRequestText, requestPathLabel } from "./request-log-privacy";
import { AgentGlyph, useGatewayPayload } from "./hub-shared";
import {
  agentName,
  groupDisplayName,
  providerDisplayName,
  formatQueueWait,
  formatRequestCost,
  maskAccountName,
  queueWaitMs,
  QUEUE_REASON_PREFIX,
  foreignCompactionDropped,
  FOREIGN_COMPACTION_DROPPED_REASON,
  compactionNote,
  parseCompactionNote,
  type CompactionNote,
  usageRangeBounds,
  relayFilterFromFocus,
  relayFilterArgs,
  type RelayFilter,
  type UsageRange,
} from "./gateway-model";
import type { RequestLogFocus } from "./UsageTabs";
import { formatUsagePercentValue } from "./usage-visuals-model";
import { usePolling } from "./use-polling";
import { Menu, MenuItem } from "./ManagementPages";
import { errorText, tryWriteClipboardText } from "@/lib/utils";
import { mergeRequestLogDelta, reuseRequestLogEntries, type RequestLogCursor } from "./request-log-merge";
import { intlLocale, t, tf } from "@/i18n";
import { CxBanner, CxCard, CxEmpty, CxFilters, CxLoading, CxToolbar } from "./cx-layout";
import { RequestBodyInspector, type RequestBodyInspectorPoolItem } from "./RequestBodyInspector";
import type { RequestLogEntry, Status } from "./app-types";
import { isAudioProcessingUnavailable, isPayloadTooLarge, requestDiagnostic, requestDispatch, requestErrorSummary, requestPayloadFacts, requestPurpose, requestWasCancelled } from "./request-purpose";
import { requestLogAgent } from "./app-shared";

type RequestLogsResult = {
  status: Status;
  message: string;
  entries: RequestLogEntry[];
  /** 符合条件的不止返回的这些。 */
  more?: boolean;
  /** 日志文件里最早一条的开始时间（日志按大小滚动）。 */
  oldestMs?: number | null;
  /** 文件里最后读到的位置：下一轮带上它只读新写入的记录。 */
  cursor?: RequestLogCursor | null;
  /** 带游标读到的增量：entries 只是新完成的 + 进行中的，要并进已有列表。 */
  incremental?: boolean;
};

function formatRequestLogTime(timestampMs: number) {
  if (!Number.isFinite(timestampMs) || timestampMs <= 0) return "-";
  const date = new Date(timestampMs);
  const now = new Date();
  const sameDay =
    date.getFullYear() === now.getFullYear()
    && date.getMonth() === now.getMonth()
    && date.getDate() === now.getDate();
  const time = date.toLocaleTimeString(intlLocale(), { hour12: false });
  return sameDay ? time : `${date.getMonth() + 1}/${date.getDate()} ${time}`;
}

function formatRequestLogTokens(value?: number | null) {
  if (value == null) return "-";
  if (value >= 1_000_000) return `${(value / 1_000_000).toFixed(2)}M`;
  if (value >= 1_000) return `${(value / 1_000).toFixed(1)}k`;
  return String(value);
}

/** 会话 id 展示：UUIDv7 前缀按时间递增、容易重名，这里取末 8 位区分。 */
function formatRequestLogSession(threadId?: string | null): string {
  const value = (threadId ?? "").trim();
  if (!value) return "-";
  return value.length > 12 ? `…${value.slice(-8)}` : value;
}

function formatRequestLogDuration(durationMs: number) {
  if (!Number.isFinite(durationMs) || durationMs < 0) return "-";
  if (durationMs < 1000) return `${durationMs}ms`;
  const tenths = Math.round(durationMs / 100);
  if (tenths < 600) return `${(tenths / 10).toFixed(1)}s`;
  const seconds = Math.round(durationMs / 1000);
  return `${Math.floor(seconds / 60)}m${seconds % 60}s`;
}

function requestLogRetryLabel(entry: RequestLogEntry) {
  const base = entry.autoRetries > 0
    ? tf("重试 ×{0}", [String(entry.autoRetries)])
    : entry.attempts > 1
      ? tf("切换 ×{0}", [String(entry.attempts)])
      : "";
  // 网关因 Codex++ 本地限速排过队：标出排了多久。
  const queued = queueWaitMs(entry.retryReasons);
  const queue = queued === null ? "" : tf("限速排队 {0}", [formatQueueWait(queued)]);
  // 换上游后去掉了别家签发的压缩上下文：较早的对话内容上游已看不到，必须让用户看得见。
  const compaction = foreignCompactionDropped(entry.retryReasons) ? t("已去掉别家压缩上下文") : "";
  // 压缩请求改发到了压缩模型，或回退到了原模型（#3142）。
  const note = compactionNote(entry.retryReasons);
  const compactModel = note ? (note.kind === "model" ? t("压缩模型") : t("压缩回退原模型")) : "";
  return [base, queue, compaction, compactModel].filter(Boolean).join(" · ") || "-";
}

/** 压缩模型说明的展示文字（#3142）。 */
function compactionNoteText(note: CompactionNote): string {
  if (note.kind === "model") return tf("压缩改用 {0}", [note.model]);
  // 分清「没请求压缩模型」和「请求后失败」（#3965）；这条记录里的供应商和错误都属于原模型。
  if (note.reason === "failed") return tf("已请求压缩模型 {0}，但上游拒绝或出错，改由原模型压缩", [note.model]);
  const reason = note.reason === "unavailable" ? t("压缩模型不可用")
    : note.reason === "checkpoint" ? t("历史里已有上游加密的压缩记录，只有签发它的供应商能读")
    : note.reason === "continuation" ? t("续接请求只带增量，只能回原连接")
    // 旧版本日志里的写法。
    : note.reason === "incompatible" ? t("压缩形态与压缩模型的上游不兼容")
    : note.reason === "window" ? t("压缩模型的窗口装不下待压缩内容")
    : note.reason;
  return tf("没有请求压缩模型 {0}（{1}），由原模型压缩", [note.model, reason]);
}

/** 重试原因的展示：网关记的限速排队换成「限速排队 Xs」，去掉别家压缩上下文换成说明，其它原样。 */
function requestLogRetryReasons(entry: RequestLogEntry): string {
  return (entry.retryReasons ?? [])
    .map((reason) => {
      if (reason === FOREIGN_COMPACTION_DROPPED_REASON) {
        return t("已去掉别家签发的压缩上下文，较早的对话内容不可用");
      }
      const note = parseCompactionNote(reason);
      if (note) return compactionNoteText(note);
      if (!reason.startsWith(QUEUE_REASON_PREFIX)) return reason;
      const queued = queueWaitMs([reason]);
      return queued === null ? reason : tf("限速排队 {0}", [formatQueueWait(queued)]);
    })
    .join(t("、"));
}

/** 生图请求（网关记成 imageGenerations / imageEdits）：列表里标「生图」，运行中显示「生成中」而不是「流式中」。 */
function isImageRequest(entry: { wireApi?: string }): boolean {
  return (entry.wireApi ?? "").startsWith("image");
}

const REQUEST_LOG_LIMIT = 300;
const REQUEST_LOG_POLL_MS = 2000;
// 页签切换会卸载列表，返回时的首次读取要等清空完成。空字符串表示清空成功。
let pendingLogClear: Promise<string> | null = null;

/** 失败请求在列表里直接显示的错误摘要（JSON 取 message、HTML 错误页取标题，逻辑见 request-purpose.ts）。 */
function requestLogErrorSummary(error: string): string {
  if (isAudioProcessingUnavailable(error)) return t("上游音频处理服务暂时不可用，请稍后重试。");
  return requestErrorSummary(error);
}

type RequestLogRowProps = {
  entry: RequestLogEntry;
  /** 模型名、上游模型名与供应商当前展示名，父组件按 entries 缓存好传进来。 */
  model: string;
  upstream: string;
  provider: string;
  expanded: boolean;
  captureRevision: number;
  /** 只有进行中的行用得到（算已用时）；其它行传 0，免得每秒跟着重渲染。 */
  nowMs: number;
  onToggle: (id: string) => void;
  pool: RequestBodyInspectorPoolItem[];
  onRefresh: () => void;
  onError: (message: string) => void;
};

/** 请求日志的一行（含展开的明细）。按 props 记忆：自动刷新时只有变了的行（进行中、新来的）才重渲染。 */
const RequestLogRow = memo(function RequestLogRow({ entry, model, upstream, provider, expanded, captureRevision, nowMs, onToggle, pool, onRefresh, onError }: RequestLogRowProps) {
  const running = entry.state === "running";
  const [cancelPending, setCancelPending] = useState(false);
  const cancelling = cancelPending || entry.phase === "cancelling";
  const cancelled = !running && requestWasCancelled(entry);
  const usage = entry.usage;
  const cached = usage?.cachedTokens;
  const cacheKnown = usage != null && cached != null && (cached > 0 || usage.cachedTokensKnown || entry.cacheHitRatio != null);
  const hit = cacheKnown && usage.inputTokens > 0 ? entry.cacheHitRatio ?? cached / usage.inputTokens : null;
  const detailId = `request-log-detail-${entry.id}`;
  const purpose = requestPurpose(entry);
  const safeError = useMemo(() => maskRequestText(entry.error ?? ""), [entry.error]);
  const errorSummary = cancelled ? t("请求已在请求日志中手动取消") : safeError ? requestLogErrorSummary(safeError).slice(0, 180) : "";
  const retryReasons = maskRequestText(requestLogRetryReasons(entry));
  const payloadFacts = requestPayloadFacts(entry);
  const payloadTooLarge = isPayloadTooLarge(entry);
  const [copiedField, setCopiedField] = useState<"id" | "error" | "diagnostic" | null>(null);
  const copyTimerRef = useRef<number | null>(null);
  useEffect(() => () => {
    if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
  }, []);
  const copyText = async (field: "id" | "error" | "diagnostic", text: string) => {
    onError("");
    if (await tryWriteClipboardText(text)) {
      setCopiedField(field);
      if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
      copyTimerRef.current = window.setTimeout(() => setCopiedField(null), 1600);
    } else {
      setCopiedField(null);
      onError(t("复制失败，请检查剪贴板权限。"));
    }
  };
  const cancelRequest = async () => {
    if (cancelling) return;
    setCancelPending(true);
    onError("");
    try {
      const result = await invoke<{ status: Status; message: string }>("cancel_request_log_live", { id: entry.id });
      if (result.status !== "ok") throw new Error(result.message);
      // 后端已发出中断信号，等请求真正结束再解除取消状态。
      onRefresh();
    } catch (cause) {
      setCancelPending(false);
      onError(t(errorText(cause)) || t("取消请求失败"));
    }
  };
  return (
    <>
      <div
        className={`request-log-row request-log-entry ${running ? "running" : entry.success ? "ok" : "bad"}`}
        data-cancelled={cancelled || undefined}
        data-expanded={expanded || undefined}
        onClick={() => {
          // 用户正在选中文本时不触发折叠，避免复制中断。
          if (window.getSelection()?.toString()) return;
          onToggle(entry.id);
        }}
        role="row"
      >
        <span role="cell">
          {/* 展开 / 收起靠第一格的按钮（能用键盘聚焦、带 aria-expanded）；点整行也一样。 */}
          <button
            aria-controls={expanded ? detailId : undefined}
            aria-expanded={expanded}
            className="request-log-toggle"
            onClick={(event) => {
              event.stopPropagation();
              onToggle(entry.id);
            }}
            type="button"
          >
            <ChevronRight aria-hidden="true" />
            <span>{formatRequestLogTime(entry.startedAtMs || entry.timestampMs)}</span>
          </button>
        </span>
        {running ? (
          <span className="request-log-status running" role="cell">
            {t("运行中")}
            <button
              aria-busy={cancelling}
              className="cx-link-button"
              disabled={cancelling}
              onClick={(event) => {
                event.stopPropagation();
                void cancelRequest();
              }}
              title={cancelling ? t("正在取消…") : t("主动中断这条正在等待或流式中的请求")}
              type="button"
            >
              {cancelling ? t("正在取消…") : t("取消")}
            </button>
          </span>
        ) : (
          <span
            className={`request-log-status ${entry.success ? "ok" : "bad"}`}
            role="cell"
            title={errorSummary}
          >
            {entry.statusCode || (entry.success ? "OK" : "ERR")}
            {!entry.success ? (
              <small className="request-log-stream-failed">
                {cancelled ? t("已取消") : entry.stream ? t("流失败") : t("失败")}
              </small>
            ) : null}
          </span>
        )}
        <span className="request-log-ellipsis request-log-source" role="cell" title={`${agentName(requestLogAgent(entry))} · ${provider}`}>
          <AgentGlyph agent={requestLogAgent(entry)} />
          <span className="request-log-ellipsis">{provider || "-"}</span>
        </span>
        <span className="request-log-model" role="cell" title={entry.upstreamModel && entry.upstreamModel !== entry.model ? `${model} → ${upstream}` : model}>
          {purpose && <em className="request-log-kind">{t(purpose)}</em>}
          {isImageRequest(entry) ? <em className="request-log-kind">{t("生图")}</em> : null}
          {entry.usage?.serviceTier === "priority" || entry.usage?.serviceTier === "fast" ? (
            <em className="request-log-kind" title={t("实际按 Fast（priority）档位返回")}>Fast</em>
          ) : null}
          <span className="request-log-ellipsis">{model || "-"}</span>
          {entry.upstreamModel && entry.upstreamModel !== entry.model ? (
            <small className="request-log-ellipsis">→ {upstream}</small>
          ) : null}
        </span>
        <span
          className={entry.autoRetries > 0 || queueWaitMs(entry.retryReasons) !== null || foreignCompactionDropped(entry.retryReasons) || compactionNote(entry.retryReasons)?.kind === "fallback" ? "request-log-retry" : "request-log-muted"}
          role="cell"
          title={retryReasons}
        >
          {requestLogRetryLabel(entry)}
        </span>
        {!running && !entry.success && (entry.error || cancelled) ? (
          // 失败的请求没有 token 和费用：这几列直接显示错误原因。
          <span aria-colspan={4} className="request-log-error-cell" role="cell" title={errorSummary}>{errorSummary}</span>
        ) : (
          <>
            <span className="request-log-muted" role="cell" title={running ? t("token 用量由上游在请求完成时返回，流式过程中无法准确统计") : usage?.inputTokens?.toLocaleString(intlLocale())}>
              {running ? (isImageRequest(entry) ? t("生成中") : t("流式中")) : formatRequestLogTokens(entry.usage?.inputTokens)}
            </span>
            <span
              className="request-log-muted"
              role="cell"
              title={running
                ? t("按流式增量估算，完成后会更新为准确值")
                : usage?.outputTokens?.toLocaleString(intlLocale())}
            >
              {running
                ? entry.estimatedOutputTokens
                  ? `~${formatRequestLogTokens(entry.estimatedOutputTokens)}`
                  : (isImageRequest(entry) ? t("生成中") : t("流式中"))
                : formatRequestLogTokens(entry.usage?.outputTokens)}
            </span>
            <span className="request-log-cache" role="cell" title={!running && cacheKnown ? cached.toLocaleString(intlLocale()) : undefined}>
              {running ? (
                <span className="request-log-muted">{(isImageRequest(entry) ? t("生成中") : t("流式中"))}</span>
              ) : cacheKnown ? (
                <>
                  {formatRequestLogTokens(cached)}
                  <small>{hit == null ? "-" : `${formatUsagePercentValue(hit)}%`}</small>
                </>
              ) : "-"}
            </span>
            <span className="request-log-muted" role="cell">{entry.cost ? formatRequestCost(entry.cost) : "-"}</span>
          </>
        )}
        <span className="request-log-duration" role="cell">
          {formatRequestLogDuration(
            running
              ? Math.max(0, nowMs - entry.startedAtMs)
              : entry.durationMs,
          )}
          {running ? (
            <small>{t("进行中")}</small>
          ) : entry.firstTokenMs != null ? (
            <small>{tf("首字 {0}", [formatRequestLogDuration(entry.firstTokenMs)])}</small>
          ) : null}
        </span>
      </div>
      {expanded ? (
        <div role="row">
          <div aria-colspan={10} className="request-log-detail" id={detailId} role="cell">
            {!running && !entry.success ? (
              <div className="request-log-diagnostic">
                <span>{t(requestDispatch(entry))} · {entry.statusCode || "ERR"} · {formatRequestLogDuration(entry.durationMs)}</span>
                <button className="cx-secondary" type="button"
                  style={{ padding: "2px 8px", fontSize: 11, minHeight: 22 }}
                  title={t("仅复制状态码、协议、失败阶段和耗时，不含账号、会话、模型或错误原文")}
                  onClick={event => { event.stopPropagation(); copyText("diagnostic", requestDiagnostic(entry)); }}>
                  {copiedField === "diagnostic" ? t("已复制") : t("复制脱敏摘要")}
                </button>
              </div>
            ) : null}
            {payloadTooLarge ? (
              <div className="request-log-diagnostic" role="note" style={{ display: "block", lineHeight: 1.6 }}>
                <strong>{t("请求体超过上游大小限制（HTTP 413）")}</strong>
                <div>{t("这是上游中转（如 OpenResty / Nginx 的 client_max_body_size）拒绝了过大的请求，不是 Codex++ 本地代理的上限。")}</div>
                <div>{t("可在供应商「高级兼容选项」中开启「大图压缩」或「上游 Zstd 请求体压缩」，或在 Codex 中执行 /compact、新开会话来缩小请求体。")}</div>
              </div>
            ) : null}
            <dl>
              {payloadFacts ? (
                <div>
                  <dt>{t("请求体")}</dt>
                  <dd>
                    {payloadFacts.bodySize}
                    {payloadFacts.imageCount > 0 ? ` · ${payloadFacts.imageSize ? tf("图片 {0} 张 / {1}", [payloadFacts.imageCount, payloadFacts.imageSize]) : tf("图片 {0} 张", [payloadFacts.imageCount])}` : ""}
                    {payloadFacts.shrunk ? ` · ${t("已自动压缩重试")}` : ""}
                  </dd>
                </div>
              ) : null}
              <div>
                <dt>{t("请求 ID")}</dt>
                <dd>
                  <code>{entry.id}</code>
                  <button
                    className="cx-secondary"
                    onClick={(event) => { event.stopPropagation(); copyText("id", entry.id); }}
                    style={{ marginInlineStart: 8, padding: "2px 8px", fontSize: 11, minHeight: 22 }}
                    type="button"
                  >
                    {copiedField === "id" ? <Check aria-hidden="true" className="h-3 w-3" /> : <Copy aria-hidden="true" className="h-3 w-3" />}
                    {copiedField === "id" ? t("已复制") : t("复制请求 ID")}
                  </button>
                </dd>
              </div>
              <div>
                <dt>{t("会话 ID")}</dt>
                <dd>
                  {entry.threadTitle ? <strong className="request-log-session-title">{maskRequestText(entry.threadTitle)}</strong> : null}
                  <code>{entry.threadId || "-"}</code>
                </dd>
              </div>
              <div><dt>{t("路径")}</dt><dd><code>{entry.method} {requestPathLabel(entry.path)}</code></dd></div>
              <div><dt>{t("请求用途")}</dt><dd>{t(purpose ?? "未知")}</dd></div>
              <div><dt>{t("发送状态")}</dt><dd>{t(requestDispatch(entry))}
                {entry.route?.result === "cooling" && entry.route.coolingMs != null
                  ? ` · ${tf("约 {0} 秒后恢复", [Math.max(1, Math.ceil(entry.route.coolingMs / 1000))])}` : null}
              </dd></div>
              <div><dt>{t("供应商")}</dt><dd>{provider || "-"}</dd></div>
              <div><dt>{t("上游协议")}</dt><dd>{entry.wireApi || "-"}</dd></div>
              <div><dt>{t("上游模型")}</dt><dd>{upstream || "-"}</dd></div>
              <div><dt>{t("首字耗时")}</dt><dd>{entry.firstTokenMs == null ? (running ? t("进行中") : "-") : formatRequestLogDuration(entry.firstTokenMs)}</dd></div>
              {entry.upstreamStartedAtMs != null ? (
                <div>
                  <dt>{t("转发前耗时")}</dt>
                  <dd>
                    {formatRequestLogDuration(Math.max(0, entry.upstreamStartedAtMs - entry.startedAtMs))}
                    {entry.firstTokenMs != null ? tf("（上游首字 {0}）", [formatRequestLogDuration(Math.max(0, entry.firstTokenMs - Math.max(0, entry.upstreamStartedAtMs - entry.startedAtMs)))]) : ""}
                  </dd>
                </div>
              ) : null}
              <div><dt>{t("尝试次数")}</dt><dd>{entry.attempts ?? "-"}</dd></div>
              <div><dt>{t("自动重试")}</dt><dd>{entry.autoRetries}</dd></div>
              <div><dt>{t("重试原因")}</dt><dd>{retryReasons || "-"}</dd></div>
              {entry.attemptDetails?.length ? (
                <div className="request-log-attempts">
                  <dt>{t("尝试明细")}</dt>
                  <dd>
                    <ul>
                      {entry.attemptDetails.map((detail) => (
                        <li key={`${detail.attempt}-${detail.code ?? ""}`}>
                          <strong>{tf("第 {0} 次", [detail.attempt])}</strong>
                          <code>{detail.code || "-"}</code>
                          {detail.delayMs != null ? (
                            <small>{tf("退避 {0}", [formatRequestLogDuration(detail.delayMs)])}</small>
                          ) : null}
                          {detail.message ? <small title={maskRequestText(detail.message)}>{maskRequestText(detail.message)}</small> : null}
                        </li>
                      ))}
                    </ul>
                  </dd>
                </div>
              ) : null}
              <div><dt>{t("流式")}</dt><dd>{entry.stream ? "SSE" : "JSON"}</dd></div>
              <div><dt>{t("流结果")}</dt><dd>{maskRequestText(entry.streamOutcome || "-")}</dd></div>
              <div><dt>{t("推理 tokens")}</dt><dd>{formatRequestLogTokens(entry.usage?.reasoningTokens)}</dd></div>
              <div>
                <dt>{t("错误")}</dt>
                <dd>
                  {safeError ? (
                    <details>
                      <summary>{t("查看错误详情")}</summary>
                      {safeError}
                      <button className="cx-secondary" onClick={() => copyText("error", safeError)} type="button">
                        {copiedField === "error" ? t("已复制") : t("复制错误详情")}
                      </button>
                    </details>
                  ) : "-"}
                </dd>
              </div>
            </dl>
            <RequestBodyInspector
              onReplayed={onRefresh}
              pool={pool}
              requestId={entry.id}
              refreshKey={`${entry.state}:${captureRevision}`}
            />
          </div>
        </div>
      ) : null}
    </>
  );
});

export function RequestLogScreen({ initialAgent = "all", initialFocus = {}, onConsumeInitialAgent }: { initialAgent?: string; initialFocus?: RequestLogFocus; onConsumeInitialAgent?: () => void }) {
  const payload = useGatewayPayload(10_000);
  const [entries, setEntries] = useState<RequestLogEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState("");
  const [error, setError] = useState("");
  const [query, setQuery] = useState("");
  // 时间段、供应商、模型在后端筛：日志只读最近 REQUEST_LOG_LIMIT 条，先截再筛会漏。
  const [range, setRange] = useState<UsageRange>(initialFocus.range ?? "all");
  const [relayFilter, setRelayFilter] = useState<RelayFilter | null>(() => relayFilterFromFocus(initialFocus));
  // 未传模型表示全部；用量明细里空模型名对应「未知」。
  const [modelFilter, setModelFilter] = useState(initialFocus.model?.trim() ?? null);
  const [more, setMore] = useState(false);
  const [oldestMs, setOldestMs] = useState<number | null>(null);
  const [filter, setFilter] = useState<"all" | "running" | "success" | "failed" | "retried">("all");
  const [sessionFilter, setSessionFilter] = useState("all");
  const [agentFilter, setAgentFilter] = useState<string>(() => initialFocus.agent?.trim() || initialAgent || "all");
  const agentScope = agentFilter;
  // 初始过滤只用一次：之后从侧栏进来仍是「全部」。
  useEffect(() => { if (initialAgent !== "all" || Object.keys(initialFocus).length) onConsumeInitialAgent?.(); }, []); // eslint-disable-line react-hooks/exhaustive-deps
  const [autoRefresh, setAutoRefresh] = useState(true);
  const { enabled: bodyCapture, pending: bodyCaptureBusy } = useRequestCapture(payload?.gateway.bodyCapture);
  const [expanded, setExpanded] = useState<string | null>(null);
  const [captureRevision, setCaptureRevision] = useState(0);
  const tableRef = useRef<HTMLDivElement>(null);
  const [clearing, setClearing] = useState(false);
  const [nowMs, setNowMs] = useState(() => Date.now());

  // 换本地筛选条件从第一条结果开始看，自动刷新保留阅读位置。
  useLayoutEffect(() => {
    setExpanded(null);
    if (tableRef.current) tableRef.current.scrollTop = 0;
  }, [query, filter, sessionFilter]);

  // 只在用户展开时滚动表格。长详情优先保留表头下的来源行，轮询更新不抢滚动位置。
  useLayoutEffect(() => {
    const table = tableRef.current;
    if (!expanded || !table) return;
    const row = table.querySelector(".request-log-entry[data-expanded]");
    const detail = table.querySelector(".request-log-detail");
    const head = table.querySelector(".request-log-head");
    if (!row || !detail || !head) return;
    const reveal = () => {
      const above = row.getBoundingClientRect().top - head.getBoundingClientRect().bottom;
      const overflow = detail.getBoundingClientRect().bottom - table.getBoundingClientRect().bottom;
      table.scrollTop += Math.min(above, Math.max(0, overflow));
    };
    reveal();
    // 报文异步到达后可能撑高详情。用户已经滚动过，就尊重其当前位置。
    const loading = detail.querySelector('[aria-busy="true"]');
    if (!loading || typeof MutationObserver === "undefined") return;
    const position = table.scrollTop;
    const pending = () => loading.isConnected && loading.getAttribute("aria-busy") === "true";
    const onScroll = () => {
      // WebKit 替换加载占位时会短暂缩小滚动区，只有加载期间的滚动才是用户主动移开。
      if (pending() && table.scrollTop !== position) stop();
    };
    const stop = () => {
      observer.disconnect();
      table.removeEventListener("scroll", onScroll);
    };
    const observer = new MutationObserver(() => {
      if (pending()) return;
      stop();
      reveal();
    });
    table.addEventListener("scroll", onScroll);
    observer.observe(detail, { subtree: true, childList: true, attributeFilter: ["aria-busy"] });
    return stop;
  }, [expanded]);

  const toggleBodyCapture = async () => {
    setError("");
    try {
      await setRequestCapture(!bodyCapture);
    } catch (err) {
      setError(errorText(err));
    }
  };

  const inspectorPool = useMemo<RequestBodyInspectorPoolItem[]>(
    () => (payload?.pool ?? []).map((p) => ({ id: p.id, name: p.name, models: p.models })),
    [payload?.pool],
  );

  const hasRunning = entries.some((entry) => entry.state === "running");
  useEffect(() => {
    if (!hasRunning) return;
    const timer = window.setInterval(() => setNowMs(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [hasRunning]);

  const { sinceMs, untilMs } = usageRangeBounds(range);
  const localDate = (ms: number) => new Date(ms).toLocaleDateString(intlLocale());
  const rangeLabel = sinceMs === null ? t("全部时间") : untilMs === null
    ? tf("本地时间 {0} 00:00 至今", [localDate(sinceMs)])
    : tf("本地时间 {0} 全天", [localDate(sinceMs)]);
  const filterArgs = {
    limit: REQUEST_LOG_LIMIT,
    agent: agentScope === "all" ? null : agentScope,
    ...relayFilterArgs(relayFilter),
    model: modelFilter || null,
    modelUnknown: modelFilter === "",
  };
  // 自动刷新的定时器拿最新的筛选条件；序号保证只认最后一次读取。
  const filterRef = useRef(filterArgs);
  filterRef.current = filterArgs;
  const latestLoad = useRef(0);
  // 自动刷新只读上次之后新写入的记录（后端按游标增量读），不再每轮把整个日志读一遍、整表重渲染。
  const cursorRef = useRef<RequestLogCursor | null>(null);
  const entriesRef = useRef(entries);
  entriesRef.current = entries;
  const cursorStart = useRef(sinceMs);
  const load = async (silent = false) => {
    const id = ++latestLoad.current;
    // 午夜后自动刷新也要整页重读，不能把昨天的旧游标套在新的一天上。
    const bounds = usageRangeBounds(range);
    if (bounds.sinceMs !== cursorStart.current) cursorRef.current = null;
    cursorStart.current = bounds.sinceMs;
    // 手动刷新、换筛选条件时整页重读：旧游标对应的是旧条件下的列表。
    if (!silent) {
      setLoading(true);
      setLoadError("");
      setError("");
      cursorRef.current = null;
    }
    const args = { ...filterRef.current, ...bounds, ...(silent && cursorRef.current ? { cursor: cursorRef.current } : {}) };
    try {
      if (pendingLogClear) {
        const clearError = await pendingLogClear;
        if (id !== latestLoad.current) return;
        setError(clearError);
        if (!clearError) resetAfterClear();
      }
      const result = await invoke<RequestLogsResult>("load_request_logs", args);
      if (id !== latestLoad.current) return;
      if (result.status === "ok") {
        cursorRef.current = result.cursor ?? null;
        if (expanded && (!silent || entriesRef.current.some((entry) => entry.id === expanded && entry.state === "running"))) {
          setCaptureRevision(id);
        }
        if (result.incremental) {
          const merged = mergeRequestLogDelta(entriesRef.current, result.entries ?? [], REQUEST_LOG_LIMIT, bounds.sinceMs, bounds.untilMs);
          if (merged.entries !== entriesRef.current) setEntries(merged.entries);
          if (merged.truncated) setMore(true);
          const oldest = result.oldestMs;
          if (oldest != null) setOldestMs((previous) => Math.min(previous ?? oldest, oldest));
        } else {
          setEntries((prev) => reuseRequestLogEntries(prev, result.entries ?? []));
          setMore(Boolean(result.more));
          setOldestMs(result.oldestMs ?? null);
        }
        setLoadError("");
      } else {
        setLoadError(result.message ? t(result.message) : t("读取请求日志失败。"));
      }
    } catch (cause) {
      if (id !== latestLoad.current) return;
      setLoadError(t(errorText(cause)) || t("读取请求日志失败。"));
    } finally {
      if (id === latestLoad.current) setLoading(false);
    }
  };
  const loadRef = useRef(load);
  loadRef.current = load;
  const refreshLogs = useCallback(() => {
    void refreshRequestCapture();
    void loadRef.current(false);
  }, []);

  const resetEntries = () => {
    cursorRef.current = null;
    setEntries([]);
    setExpanded(null);
    setMore(false);
    setOldestMs(null);
  };
  const resetAfterClear = () => {
    resetEntries();
    setSessionFilter("all");
  };
  useEffect(() => {
    // 换后端筛选条件时，上一组结果和游标都不再适用。
    resetEntries();
    void load();
    return () => { latestLoad.current += 1; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [range, agentScope, filterArgs.relayId, filterArgs.relayUnknown, modelFilter]);

  // 取消命令只确认信号已发送。手动刷新模式也要等中断完成，读失败时交给用户重试。
  const cancelling = entries.some((entry) => entry.state === "running" && entry.phase === "cancelling");
  usePolling(() => {
    void refreshRequestCapture();
    return load(true);
  }, REQUEST_LOG_POLL_MS, {
    enabled: !loading && !clearing && (autoRefresh || (cancelling && !loadError)),
    immediate: false,
  });

  const clearLogs = async () => {
    if (!(await appConfirm(t("清空全部请求日志？此操作不可撤销。"), { title: t("清空请求日志"), confirmText: t("清空"), danger: true }))) return;
    if (pendingLogClear) return;
    const id = ++latestLoad.current;
    setClearing(true);
    try {
      pendingLogClear = invoke<{ status: Status; message: string }>("clear_request_logs")
        .then((result) => result.status === "ok" ? "" : t(result.message) || t("操作失败"))
        .catch((cause) => t(errorText(cause)) || t("操作失败"))
        .finally(() => { pendingLogClear = null; });
      const clearError = await pendingLogClear;
      if (id !== latestLoad.current) return;
      if (clearError) {
        setError(clearError);
        return;
      }
      // 清空已经生效，即使重读失败也不能再展示删除前的报文和计数。
      resetAfterClear();
      await loadRef.current(false);
    } finally {
      setClearing(false);
    }
  };

  // 报问题要附日志片段：直接在文件管理器里显示日志文件（#3567）。
  const revealLog = async (kind: "request" | "diagnostic") => {
    setError("");
    try {
      const result = await invoke<{ status: Status; message: string }>("reveal_log_file", { kind });
      if (result.status !== "ok") setError(t(result.message));
    } catch (cause) {
      setError(t(errorText(cause)));
    }
  };

  const sessions = useMemo(() => {
    const found = new Map<string, { id: string; title: string; count: number }>();
    for (const entry of entries) {
      const id = (entry.threadId ?? "").trim();
      if (!id) continue;
      const title = (entry.threadTitle ?? "").trim();
      const session = found.get(id);
      if (session) {
        session.count += 1;
        if (!session.title && title) session.title = title;
      } else {
        found.set(id, { id, title, count: 1 });
      }
    }
    // entries 本身按时间倒序，Map 的插入顺序即「最近活跃的会话优先」。
    return [...found.values()];
  }, [entries]);

  const hasUnknownSession = useMemo(
    () => entries.some((entry) => !(entry.threadId ?? "").trim()),
    [entries],
  );

  // 日志被清空/切换后，避免筛选项停留在已不存在的会话上。
  useEffect(() => {
    if (loading || loadError || sessionFilter === "all") return;
    const available = sessionFilter === "__none__" ? hasUnknownSession : sessions.some((session) => session.id === sessionFilter);
    if (!available) setSessionFilter("all");
  }, [sessionFilter, sessions, hasUnknownSession, loading, loadError]);

  // 筛的时间段（或点进来的那一项）比日志里最早的一条还早：日志里看到的比统计少。
  const partial = oldestMs !== null && (sinceMs ?? 0) < oldestMs && (range !== "all" || relayFilter !== null || modelFilter !== null);

  // 模型展示名（分组别名）与供应商当前展示名按 entries 和网关数据算一次，行组件和搜索都用它，不再每行每次渲染线性查找。
  const displayNames = useMemo(() => {
    const names = new Map<string, { agent: string; model: string; upstream: string; provider: string; rawProvider: string }>();
    for (const entry of entries) {
      const currentProvider = entry.accountIdentity ? undefined : providerDisplayName(payload, entry.relayId);
      const resolvedProvider = currentProvider ?? (entry.relayName || entry.relayId || "");
      names.set(entry.id, {
        agent: agentName(requestLogAgent(entry)),
        model: maskRequestText(groupDisplayName(payload, entry.model) ?? entry.model),
        upstream: maskRequestText(groupDisplayName(payload, entry.upstreamModel) ?? entry.upstreamModel),
        provider: maskAccountName(maskRequestText(resolvedProvider)),
        rawProvider: currentProvider ?? "",
      });
    }
    return names;
  }, [entries, payload]);
  const toggleExpanded = useCallback((id: string) => setExpanded((current) => (current === id ? null : id)), []);

  const agentOptions = useMemo<AppSelectOption<string>[]>(() => {
    const builtin = ["codex", "claude", "grok"];
    const seen = new Set<string>(builtin);
    const extras: string[] = [];
    for (const entry of entries) {
      const id = requestLogAgent(entry);
      if (id && !seen.has(id)) {
        seen.add(id);
        extras.push(id);
      }
    }
    if (agentFilter !== "all" && !seen.has(agentFilter)) {
      seen.add(agentFilter);
      extras.push(agentFilter);
    }
    extras.sort((a, b) => agentName(a).localeCompare(agentName(b)));
    return [
      { value: "all", label: t("全部 Agent") },
      { value: "codex", label: "Codex" },
      { value: "claude", label: "Claude Code" },
      { value: "grok", label: "Grok" },
      ...extras.map((id) => ({ value: id, label: agentName(id) })),
    ];
  }, [entries, agentFilter]);

  const hasFilters = Boolean(query.trim() || relayFilter) || modelFilter !== null
    || filter !== "all" || agentScope !== "all" || range !== "all" || sessionFilter !== "all";
  const resetAllFilters = () => {
    setQuery("");
    setFilter("all");
    setAgentFilter("all");
    setRange("all");
    setSessionFilter("all");
    setRelayFilter(null);
    setModelFilter(null);
  };

  const filtered = useMemo(() => {
    const terms = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
    return entries.filter((entry) => {
      const running = entry.state === "running";
      if (filter === "running" && !running) return false;
      if (filter === "success" && (running || !entry.success)) return false;
      if (filter === "failed" && (running || entry.success)) return false;
      if (filter === "retried" && entry.autoRetries === 0 && entry.attempts <= 1) return false;
      if (agentScope !== "all" && requestLogAgent(entry) !== agentScope) return false;
      const threadId = (entry.threadId ?? "").trim();
      if (sessionFilter === "__none__") {
        if (threadId) return false;
      } else if (sessionFilter !== "all" && threadId !== sessionFilter) {
        return false;
      }
      if (!terms.length) return true;
      const names = displayNames.get(entry.id);
      const text = [
        requestLogAgent(entry),
        names?.agent,
        entry.method,
        running ? t("进行中") : entry.success ? t("成功") : t("失败"),
        running ? t("运行中") : requestWasCancelled(entry) ? t("已取消") : !entry.success && entry.stream ? t("流失败") : "",
        running && entry.phase === "cancelling" ? t("正在取消…") : "",
        entry.attempts > 1 || entry.autoRetries > 0 ? t("含重试") : "",
        entry.model,
        entry.upstreamModel,
        t(requestPurpose(entry) ?? "未知"),
        t(requestDispatch(entry)),
        names?.model,
        names?.upstream,
        names?.provider,
        names?.rawProvider,
        entry.relayName,
        entry.relayId,
        entry.path,
        entry.threadId ?? "",
        entry.threadTitle ?? "",
        entry.error ?? "",
        entry.wireApi,
        entry.statusCode || "",
      ].join(" ").toLowerCase();
      // 复制来的请求 ID 可精确定位；只输三位状态码时避免命中 ID 中的数字。
      return terms.every((term) => text.includes(term) || term === entry.id?.toLowerCase());
    });
  }, [entries, filter, query, sessionFilter, agentScope, displayNames]);

  // 工具条：搜索、抓包、自动刷新开关与日志菜单。
  // 下面一行：状态胶囊在左，Agent / 时间 / 会话三个下拉在右；表格一张卡，占满剩下的高度。
  const statusItems: Array<{ id: typeof filter; label: string }> = [
    { id: "all", label: t("全部") },
    { id: "running", label: t("进行中") },
    { id: "success", label: t("成功") },
    { id: "failed", label: t("失败") },
    { id: "retried", label: t("含重试") },
  ];
  return (
    <div className="request-log-panel request-log-page cx-page">
      <CxToolbar onQuery={setQuery} placeholder={t("搜索模型 / 供应商 / 路径 / 错误 / 状态码")} query={query}>
        <span className="request-log-auto" title={t("开启后在内存中记录协议转换前后报文，展开请求可对比与一键重放")}>
          <Switch disabled={bodyCaptureBusy} pending={bodyCaptureBusy} label={t("报文抓包")} on={bodyCapture} onToggle={() => void toggleBodyCapture()} />
          <span>{t("报文抓包")}</span>
        </span>
        <span className="request-log-auto" title={t("每 2 秒读取一次新请求")}>
          <Switch label={t("自动刷新")} on={autoRefresh} onToggle={() => setAutoRefresh(!autoRefresh)} />
          <span>{t("自动刷新")}</span>
        </span>
        {autoRefresh ? null : (
          <button aria-label={t("刷新")} className="cx-secondary request-log-refresh" disabled={loading || clearing} onClick={refreshLogs} title={t("刷新")} type="button">
            <RefreshCw className={loading ? "animate-spin" : undefined} />
          </button>
        )}
        <Menu>
          <MenuItem onClick={() => void revealLog("request")}>{t("显示请求日志文件")}</MenuItem>
          <MenuItem onClick={() => void revealLog("diagnostic")}>{t("显示诊断日志文件")}</MenuItem>
          <MenuItem danger disabled={loading || clearing || entries.length === 0} onClick={() => void clearLogs()}>{t("清空日志")}</MenuItem>
        </Menu>
      </CxToolbar>

      <CxFilters
        items={statusItems}
        label={t("状态筛选")}
        onChange={setFilter}
        trailing={
          <>
            <AppSelect
              ariaLabel={t("按 Agent 筛选")}
              className="request-log-select"
              menuWidth={160}
              onChange={(next) => setAgentFilter(next)}
              options={agentOptions}
              size="sm"
              value={agentFilter}
            />
            <AppSelect
              ariaLabel={t("时间段")}
              title={rangeLabel}
              className="request-log-select"
              menuWidth={140}
              onChange={(next) => setRange(next)}
              options={[
                { value: "all", label: t("全部时间") },
                { value: "today", label: t("今天") },
                { value: "yesterday", label: t("昨天") },
                { value: "7d", label: t("近 7 天") },
                { value: "30d", label: t("近 30 天") },
              ] as AppSelectOption<UsageRange>[]}
              size="sm"
              value={range}
            />
            <AppSelect
              ariaLabel={t("按会话筛选")}
              className="request-log-select request-log-session-select"
              menuWidth={280}
              onChange={(next) => setSessionFilter(next)}
              options={[
                { value: "all", label: t("全部会话") },
                ...(hasUnknownSession || sessionFilter === "__none__" ? [{ value: "__none__", label: t("无会话") }] : []),
                ...sessions.map((session) => ({
                  value: session.id,
                  label: tf("{0}（{1} 条）", [
                    maskRequestText(session.title) || tf("会话 {0}", [formatRequestLogSession(session.id)]),
                    String(session.count),
                  ]),
                })),
              ]}
              size="sm"
              title={t("按会话筛选")}
              value={sessionFilter}
            />
          </>
        }
        value={filter}
      />

      {relayFilter || modelFilter !== null ? (
        <div className="request-log-chips">
          {relayFilter ? (
            <button className="request-log-chip" onClick={() => setRelayFilter(null)} title={t("去掉这个筛选")} type="button">
              {tf("供应商：{0}", [relayFilter.unknown ? t("未知") : maskAccountName(maskRequestText(providerDisplayName(payload, relayFilter.id) ?? relayFilter.label))])}
              <X aria-hidden="true" className="h-3 w-3" />
            </button>
          ) : null}
          {modelFilter !== null ? (
            <button className="request-log-chip" onClick={() => setModelFilter(null)} title={t("去掉这个筛选")} type="button">
              {tf("模型：{0}", [modelFilter ? maskRequestText(groupDisplayName(payload, modelFilter) ?? modelFilter) : t("未知")])}
              <X aria-hidden="true" className="h-3 w-3" />
            </button>
          ) : null}
        </div>
      ) : null}

      {error ? (
        <p className="field-hint request-log-error" role="alert">{maskRequestText(error)}</p>
      ) : null}
      {loadError ? (
        <CxBanner
          detail={loadError === t("读取请求日志失败。") ? undefined : maskRequestText(loadError)}
          title={<span role="alert">{t("读取请求日志失败。")}</span>}
          tone="warn"
        >
          <button className="cx-secondary" disabled={loading || clearing} onClick={refreshLogs} type="button">{t("重试")}</button>
        </CxBanner>
      ) : null}

      {!loadError || filtered.length ? <CxCard className="request-log-card">
        {loading && entries.length === 0 ? (
          <CxLoading label={t("正在读取请求日志…")} rows={6} />
        ) : filtered.length ? (
            <div className="request-log-table" ref={tableRef} role="table" aria-label={t("请求日志")}>
              <div className="request-log-row request-log-head" role="row">
                <span role="columnheader">{t("时间")}</span>
                <span role="columnheader">{t("状态")}</span>
                <span role="columnheader">{t("来源")}</span>
                <span role="columnheader">{t("模型")}</span>
                <span role="columnheader">{t("重试")}</span>
                <span role="columnheader">{t("输入")}</span>
                <span role="columnheader">{t("输出")}</span>
                <span role="columnheader">{t("缓存")}</span>
                <span role="columnheader">{t("费用")}</span>
                <span role="columnheader">{t("耗时")}</span>
              </div>
              {filtered.map((entry) => {
                const names = displayNames.get(entry.id);
                return (
                  <RequestLogRow
                    captureRevision={expanded === entry.id ? captureRevision : 0}
                    entry={entry}
                    expanded={expanded === entry.id}
                    key={entry.id}
                    model={names?.model ?? entry.model}
                    nowMs={entry.state === "running" ? nowMs : 0}
                    onError={setError}
                    onRefresh={refreshLogs}
                    onToggle={toggleExpanded}
                    pool={inspectorPool}
                    provider={names?.provider ?? maskAccountName(maskRequestText(entry.relayName || entry.relayId || ""))}
                    upstream={names?.upstream ?? entry.upstreamModel}
                  />
                );
              })}
            </div>
        ) : hasFilters ? (
          <CxEmpty
            detail={more ? tf("仅检索最近 {0} 条", [REQUEST_LOG_LIMIT]) : undefined}
            title={t("没有匹配当前筛选条件的请求。")}
          >
            <button className="cx-secondary" onClick={resetAllFilters} type="button">
              {t("清除筛选")}
            </button>
          </CxEmpty>
        ) : (
          <CxEmpty title={t("还没有请求日志")} detail={t("直连上游、未经过本地服务的请求没有日志。将连接方式切换为「聚合」后，经过本地服务的新请求会显示在这里。")} />
        )}
      </CxCard> : null}
      {sinceMs !== null || more || partial ? (
        <p className="field-hint request-log-note">
          {rangeLabel}{more || partial ? " · " : ""}
          {more ? tf("只显示最近 {0} 条。", [REQUEST_LOG_LIMIT]) : ""}
          {partial && oldestMs ? tf("请求日志按大小滚动，最早只到 {0}；更早的请求只计入统计。", [new Date(oldestMs).toLocaleString(intlLocale(), { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit" })]) : ""}
        </p>
      ) : null}
    </div>
  );
}
