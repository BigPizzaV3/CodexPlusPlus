// 网关请求报文检查与一键重放面板（嵌入在请求日志展开详情内）。
import { invoke } from "@tauri-apps/api/core";
import {
  AlertCircle,
  AlertTriangle,
  ArrowLeftRight,
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  Loader2,
  Play,
  RotateCcw,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, type MouseEvent as ReactMouseEvent } from "react";
import { AppSelect, type AppSelectOption } from "./AppSelect";
import { t, tf } from "@/i18n";
import { errorText, tryWriteClipboardText } from "@/lib/utils";
import { appConfirm } from "./app-dialog";
import { maskAccountName } from "./gateway-model";
import { onTabListKeyDown } from "./tablist-keys";
import { CREDENTIAL_MASK, canDisplayRequestHeader, maskRequestText, requestPathLabel } from "./request-log-privacy";
import "./RequestBodyInspector.css";

export type CapturedBody = {
  content: string;
  bytes: number;
  truncated: boolean;
};

export type RequestBodyCapture = {
  id: string;
  timestampMs: number;
  agent: string;
  method: string;
  path: string;
  wireApi: string;
  relayId: string;
  relayName: string;
  model: string;
  upstreamModel: string;
  stream: boolean;
  statusCode?: number | null;
  upstreamStatus?: number | null;
  outboundUrl?: string | null;
  inboundHeaders: Record<string, string>;
  inboundRequest?: CapturedBody | null;
  outboundRequest?: CapturedBody | null;
  upstreamResponse?: CapturedBody | null;
  downstreamResponse?: CapturedBody | null;
};

export type ReplayResult = {
  statusCode: number;
  durationMs: number;
  responseBody: string;
  truncated: boolean;
  targetLabel: string;
  replayedPath: string;
};

export type RequestBodyInspectorPoolItem = {
  id: string;
  name: string;
  models: string[];
};

export type RequestBodyInspectorProps = {
  requestId: string;
  refreshKey?: string;
  pool?: RequestBodyInspectorPoolItem[];
  onReplayed?: () => void;
};

type InspectorTab = "inbound" | "outbound" | "upstream" | "downstream" | "diff" | "replay";
type DiffPair = "request" | "response";
type ReplayMode = "gateway" | "direct";

type GetCaptureResponse = {
  status: string;
  capture?: RequestBodyCapture | null;
};

type ReplayResponse = {
  status: string;
  result: ReplayResult;
};

type FormattedBody = {
  formatted: string;
  raw: string;
  kind: "json" | "sse" | "text";
  parsedJson?: unknown;
};

type KeyDiffEntry = {
  key: string;
  kind: "added" | "removed" | "changed";
  leftPreview?: string;
  rightPreview?: string;
};

type LineDiffRow = {
  kind: "same" | "added" | "removed" | "changed";
  leftNo: number | null;
  leftText: string;
  rightNo: number | null;
  rightText: string;
};

// 同一条日志折叠后重新展开，也不能在等待确认或发送期间重复发起。
const pendingReplays = new Set<string>();
const CUSTOM_MODEL_VALUE = "__custom__";
const MAX_LCS_LINES = 600;
const DIFF_CONTEXT_LINES = 3;

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

function looksLikeSse(text: string): boolean {
  const head = text.slice(0, 600).trimStart();
  return head.startsWith("event:") || head.startsWith("data:") || /\ndata:\s/.test(head);
}

function formatBodyContent(content: string): FormattedBody {
  const raw = maskRequestText(content);
  const trimmed = raw.trim();
  if (trimmed.startsWith("{") || trimmed.startsWith("[")) {
    try {
      const parsed: unknown = JSON.parse(trimmed);
      return {
        formatted: JSON.stringify(parsed, null, 2),
        raw,
        kind: "json",
        parsedJson: parsed,
      };
    } catch {
      // 截断或非合法 JSON 时回落原文。
    }
  }
  return {
    formatted: raw,
    raw,
    kind: looksLikeSse(raw) ? "sse" : "text",
  };
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

// 在正文折叠时只显示工具数量和已知终端工具名；不把自定义名称、参数、历史消息带出来。
const terminalTools = new Set(["exec_command", "write_stdin", "shell_command", "shell", "local_shell"]);

function toolSummary(body: FormattedBody, truncated: boolean) {
  if (truncated) return t("报文已截断，无法确认工具列表");
  const parsed = body.parsedJson;
  if (!isPlainObject(parsed)) return null;
  const tools = parsed.tools;
  if (tools != null && !Array.isArray(tools)) return null;
  if (!tools && !("messages" in parsed || "input" in parsed)) return null;
  const names = new Set<string>();
  for (const tool of tools ?? []) {
    if (!isPlainObject(tool)) continue;
    const name = tool.type === "local_shell" ? tool.type
      : tool.type === "function" && isPlainObject(tool.function) ? tool.function.name
      : tool.type === "function" || tool.type === "custom" ? tool.name : null;
    if (typeof name === "string" && terminalTools.has(name)) names.add(name);
  }
  return tf("工具声明 {0} 项 · 终端工具：{1}", [tools?.length ?? 0, [...names].join(", ") || t("未识别到")]);
}

function compactValuePreview(value: unknown): string {
  if (value === undefined) return "";
  if (typeof value === "string") {
    return value.length > 48 ? `"${value.slice(0, 48)}…"` : `"${value}"`;
  }
  if (typeof value === "number" || typeof value === "boolean" || value === null) {
    return String(value);
  }
  if (Array.isArray(value)) {
    return tf("[{0} 项]", [value.length]);
  }
  if (isPlainObject(value)) {
    return tf("{{0} 键}", [Object.keys(value).length]);
  }
  return String(value);
}

function computeTopLevelKeyDiff(leftJson: unknown, rightJson: unknown): {
  entries: KeyDiffEntry[];
  unchangedCount: number;
} | null {
  if (!isPlainObject(leftJson) || !isPlainObject(rightJson)) {
    return null;
  }
  const allKeys = Array.from(new Set([...Object.keys(leftJson), ...Object.keys(rightJson)]));
  const entries: KeyDiffEntry[] = [];
  let unchangedCount = 0;

  for (const key of allKeys) {
    const inLeft = Object.prototype.hasOwnProperty.call(leftJson, key);
    const inRight = Object.prototype.hasOwnProperty.call(rightJson, key);
    if (!inLeft && inRight) {
      entries.push({ key, kind: "added", rightPreview: compactValuePreview(rightJson[key]) });
    } else if (inLeft && !inRight) {
      entries.push({ key, kind: "removed", leftPreview: compactValuePreview(leftJson[key]) });
    } else {
      const leftStr = JSON.stringify(leftJson[key]);
      const rightStr = JSON.stringify(rightJson[key]);
      if (leftStr !== rightStr) {
        entries.push({
          key,
          kind: "changed",
          leftPreview: compactValuePreview(leftJson[key]),
          rightPreview: compactValuePreview(rightJson[key]),
        });
      } else {
        unchangedCount += 1;
      }
    }
  }
  return { entries, unchangedCount };
}

/** 计算左右文本的行级并排差异（超长文本自动退化为逐行对照，避免大报文阻塞渲染）。 */
function computeLineDiff(leftText: string, rightText: string): {
  rows: LineDiffRow[];
  approximated: boolean;
  addedLines: number;
  removedLines: number;
} {
  const leftLines = leftText ? leftText.split("\n") : [];
  const rightLines = rightText ? rightText.split("\n") : [];

  if (leftLines.length === 0 && rightLines.length === 0) {
    return { rows: [], approximated: false, addedLines: 0, removedLines: 0 };
  }

  // 去掉首尾完全相同的行以缩小 DP 规模。
  let prefix = 0;
  while (
    prefix < leftLines.length &&
    prefix < rightLines.length &&
    leftLines[prefix] === rightLines[prefix]
  ) {
    prefix += 1;
  }
  let suffix = 0;
  while (
    suffix < leftLines.length - prefix &&
    suffix < rightLines.length - prefix &&
    leftLines[leftLines.length - 1 - suffix] === rightLines[rightLines.length - 1 - suffix]
  ) {
    suffix += 1;
  }

  const midLeft = leftLines.slice(prefix, leftLines.length - suffix);
  const midRight = rightLines.slice(prefix, rightLines.length - suffix);

  const rows: LineDiffRow[] = [];
  for (let i = 0; i < prefix; i += 1) {
    rows.push({
      kind: "same",
      leftNo: i + 1,
      leftText: leftLines[i],
      rightNo: i + 1,
      rightText: rightLines[i],
    });
  }

  let addedLines = 0;
  let removedLines = 0;
  let approximated = false;

  if (midLeft.length > MAX_LCS_LINES || midRight.length > MAX_LCS_LINES) {
    approximated = true;
    const len = Math.max(midLeft.length, midRight.length);
    for (let i = 0; i < len; i += 1) {
      const hasL = i < midLeft.length;
      const hasR = i < midRight.length;
      if (hasL && hasR) {
        const same = midLeft[i] === midRight[i];
        if (!same) {
          removedLines += 1;
          addedLines += 1;
        }
        rows.push({
          kind: same ? "same" : "changed",
          leftNo: prefix + i + 1,
          leftText: midLeft[i],
          rightNo: prefix + i + 1,
          rightText: midRight[i],
        });
      } else if (hasL) {
        removedLines += 1;
        rows.push({
          kind: "removed",
          leftNo: prefix + i + 1,
          leftText: midLeft[i],
          rightNo: null,
          rightText: "",
        });
      } else {
        addedLines += 1;
        rows.push({
          kind: "added",
          leftNo: null,
          leftText: "",
          rightNo: prefix + i + 1,
          rightText: midRight[i],
        });
      }
    }
  } else {
    const m = midLeft.length;
    const n = midRight.length;
    const stride = n + 1;
    const dp = new Int32Array((m + 1) * stride);

    for (let i = m - 1; i >= 0; i -= 1) {
      const rowOffset = i * stride;
      const nextOffset = (i + 1) * stride;
      for (let j = n - 1; j >= 0; j -= 1) {
        if (midLeft[i] === midRight[j]) {
          dp[rowOffset + j] = dp[nextOffset + j + 1] + 1;
        } else {
          const down = dp[nextOffset + j];
          const right = dp[rowOffset + j + 1];
          dp[rowOffset + j] = down >= right ? down : right;
        }
      }
    }

    type RawOp = { kind: "same" | "removed" | "added"; leftIdx?: number; rightIdx?: number };
    const ops: RawOp[] = [];
    let i = 0;
    let j = 0;
    while (i < m && j < n) {
      if (midLeft[i] === midRight[j]) {
        ops.push({ kind: "same", leftIdx: i, rightIdx: j });
        i += 1;
        j += 1;
      } else if (dp[(i + 1) * stride + j] >= dp[i * stride + j + 1]) {
        ops.push({ kind: "removed", leftIdx: i });
        i += 1;
      } else {
        ops.push({ kind: "added", rightIdx: j });
        j += 1;
      }
    }
    while (i < m) {
      ops.push({ kind: "removed", leftIdx: i });
      i += 1;
    }
    while (j < n) {
      ops.push({ kind: "added", rightIdx: j });
      j += 1;
    }

    // 将连续的 removed + added 块配对为并排行，便于左右直观看改动。
    let k = 0;
    while (k < ops.length) {
      if (ops[k].kind === "same") {
        const li = ops[k].leftIdx!;
        const ri = ops[k].rightIdx!;
        rows.push({
          kind: "same",
          leftNo: prefix + li + 1,
          leftText: midLeft[li],
          rightNo: prefix + ri + 1,
          rightText: midRight[ri],
        });
        k += 1;
        continue;
      }
      const removedBatch: number[] = [];
      const addedBatch: number[] = [];
      while (k < ops.length && ops[k].kind !== "same") {
        if (ops[k].kind === "removed") removedBatch.push(ops[k].leftIdx!);
        else addedBatch.push(ops[k].rightIdx!);
        k += 1;
      }
      removedLines += removedBatch.length;
      addedLines += addedBatch.length;
      const pairLen = Math.max(removedBatch.length, addedBatch.length);
      for (let p = 0; p < pairLen; p += 1) {
        const hasL = p < removedBatch.length;
        const hasR = p < addedBatch.length;
        rows.push({
          kind: hasL && hasR ? "changed" : hasL ? "removed" : "added",
          leftNo: hasL ? prefix + removedBatch[p] + 1 : null,
          leftText: hasL ? midLeft[removedBatch[p]] : "",
          rightNo: hasR ? prefix + addedBatch[p] + 1 : null,
          rightText: hasR ? midRight[addedBatch[p]] : "",
        });
      }
    }
  }

  for (let i = 0; i < suffix; i += 1) {
    const li = leftLines.length - suffix + i;
    const ri = rightLines.length - suffix + i;
    rows.push({
      kind: "same",
      leftNo: li + 1,
      leftText: leftLines[li],
      rightNo: ri + 1,
      rightText: rightLines[ri],
    });
  }

  return { rows, approximated, addedLines, removedLines };
}

function filterChangedWithContext(rows: LineDiffRow[]): Array<LineDiffRow | { kind: "gap"; hidden: number }> {
  const keep = new Uint8Array(rows.length);
  for (let i = 0; i < rows.length; i += 1) {
    if (rows[i].kind !== "same") {
      const start = Math.max(0, i - DIFF_CONTEXT_LINES);
      const end = Math.min(rows.length - 1, i + DIFF_CONTEXT_LINES);
      for (let j = start; j <= end; j += 1) {
        keep[j] = 1;
      }
    }
  }
  const output: Array<LineDiffRow | { kind: "gap"; hidden: number }> = [];
  let hidden = 0;
  for (let i = 0; i < rows.length; i += 1) {
    if (keep[i]) {
      if (hidden > 0) {
        output.push({ kind: "gap", hidden });
        hidden = 0;
      }
      output.push(rows[i]);
    } else {
      hidden += 1;
    }
  }
  if (hidden > 0) {
    output.push({ kind: "gap", hidden });
  }
  return output;
}

function statusTone(status: number | null | undefined): "ok" | "warn" | "error" | "neutral" {
  if (status == null) return "neutral";
  if (status >= 200 && status < 300) return "ok";
  if (status >= 300 && status < 500) return "warn";
  return "error";
}

function initialDraftFromCapture(capture: RequestBodyCapture | null): string {
  const raw = capture?.inboundRequest?.content ?? "";
  if (!raw) return "";
  return formatBodyContent(raw).formatted;
}

export function RequestBodyInspector({
  requestId,
  refreshKey,
  pool,
  onReplayed,
}: RequestBodyInspectorProps) {
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState("");
  const [capture, setCapture] = useState<RequestBodyCapture | null>(null);
  const [activeTab, setActiveTab] = useState<InspectorTab>("inbound");
  const [rawMode, setRawMode] = useState(false);
  const [showBody, setShowBody] = useState(false);
  const [headersOpen, setHeadersOpen] = useState(false);
  const [copyResult, setCopyResult] = useState<{ key: string; ok: boolean } | null>(null);
  const copyAttempt = useRef(0);
  const copiedKey = copyResult?.ok ? copyResult.key : null;

  // 转换对比状态
  const [diffPair, setDiffPair] = useState<DiffPair>("request");
  const [onlyChanges, setOnlyChanges] = useState(true);

  // 一键重放状态
  const [replayMode, setReplayMode] = useState<ReplayMode>("gateway");
  const [selectedRelayId, setSelectedRelayId] = useState("");
  const [selectedModelOption, setSelectedModelOption] = useState("");
  const [customModel, setCustomModel] = useState("");
  const [bodyDraft, setBodyDraft] = useState("");
  const [initialBodyText, setInitialBodyText] = useState("");
  const activeRequest = useRef<string | null>(null);
  const loadedRequest = useRef<string | null>(null);
  const draftReady = useRef(false);
  const targetReady = useRef(false);
  const [replayState, setReplayState] = useState<"idle" | "confirming" | "sending">("idle");
  const replaying = replayState !== "idle";
  const [replayError, setReplayError] = useState("");
  const [replayResult, setReplayResult] = useState<ReplayResult | null>(null);

  useEffect(() => {
    let cancelled = false;
    activeRequest.current = requestId;
    if (loadedRequest.current !== requestId) {
      loadedRequest.current = requestId;
      draftReady.current = false;
      targetReady.current = false;
      setCapture(null);
      setReplayState("idle");
      setActiveTab("inbound");
      setShowBody(false);
      copyAttempt.current++;
      setCopyResult(null);
      setReplayMode("gateway");
      setLoading(true);
      setLoadError("");
      setReplayError("");
      setReplayResult(null);
    }

    invoke<GetCaptureResponse>("request_inspect_request", {
      action: "getCapture",
      payload: { id: requestId },
    })
      .then((res) => {
        if (cancelled) return;
        const next = res?.capture ?? null;
        if (next && next.id !== requestId) return;
        setLoadError("");
        setCapture(next);
        // 分片追加、请求结束或手动刷新只更新快照，保留重放草稿、目标和当前页签。
        if (!next) return;
        // 入站阶段尚未选出上游，收到首次路由后再补齐。用户已选的对照站优先。
        if (!targetReady.current) {
          targetReady.current = Boolean(next.relayId);
          setSelectedRelayId(next.relayId || "");
          setSelectedModelOption(next.upstreamModel || next.model || CUSTOM_MODEL_VALUE);
          setCustomModel("");
        }
        if (draftReady.current) return;
        draftReady.current = true;
        const draft = initialDraftFromCapture(next);
        setBodyDraft(draft);
        setInitialBodyText(draft);
      })
      .catch((error) => {
        if (cancelled) return;
        setCapture(null);
        setLoadError(maskRequestText(errorText(error)));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });

    return () => {
      cancelled = true;
      activeRequest.current = null;
    };
  }, [requestId, refreshKey]);

  const copyText = useCallback(async (key: string, text: string) => {
    if (!text) return;
    const attempt = ++copyAttempt.current;
    const result = { key, ok: await tryWriteClipboardText(text) };
    if (activeRequest.current !== requestId || attempt !== copyAttempt.current) return;
    setCopyResult(result);
    if (result.ok) {
      window.setTimeout(() => setCopyResult((current) => current === result ? null : current), 1600);
    }
  }, [requestId]);
  const copyFailure = (key: string) => copyResult?.key === key && !copyResult.ok
    ? <span className="rbi-badge rbi-badge-warn" role="alert">{t("复制失败，请检查剪贴板权限。")}</span>
    : null;

  const stageBody = useMemo((): CapturedBody | null => {
    if (!capture) return null;
    switch (activeTab) {
      case "inbound":
        return capture.inboundRequest ?? null;
      case "outbound":
        return capture.outboundRequest ?? null;
      case "upstream":
        return capture.upstreamResponse ?? null;
      case "downstream":
        return capture.downstreamResponse ?? null;
      default:
        return null;
    }
  }, [activeTab, capture]);

  const stageFormatted = useMemo(
    () => (stageBody ? formatBodyContent(stageBody.content) : null),
    [stageBody],
  );

  const stageStatus = useMemo(() => {
    if (!capture) return null;
    if (activeTab === "upstream") return capture.upstreamStatus ?? null;
    if (activeTab === "downstream") return capture.statusCode ?? null;
    return null;
  }, [activeTab, capture]);

  const diffComputation = useMemo(() => {
    if (!capture || activeTab !== "diff") return null;
    const leftBody =
      diffPair === "request" ? capture.inboundRequest ?? null : capture.upstreamResponse ?? null;
    const rightBody =
      diffPair === "request"
        ? capture.outboundRequest ?? null
        : capture.downstreamResponse ?? null;
    const leftLabel = diffPair === "request" ? t("入站请求") : t("上游响应");
    const rightLabel = diffPair === "request" ? t("出站请求") : t("下游响应");

    if (!leftBody && !rightBody) {
      return { leftLabel, rightLabel, leftBody, rightBody, keyDiff: null, lineDiff: null };
    }
    const leftFmt = formatBodyContent(leftBody?.content ?? "");
    const rightFmt = formatBodyContent(rightBody?.content ?? "");
    const keyDiff =
      leftFmt.kind === "json" && rightFmt.kind === "json"
        ? computeTopLevelKeyDiff(leftFmt.parsedJson, rightFmt.parsedJson)
        : null;
    const lineDiff = computeLineDiff(leftFmt.formatted, rightFmt.formatted);
    return { leftLabel, rightLabel, leftBody, rightBody, keyDiff, lineDiff };
  }, [activeTab, capture, diffPair]);

  const visibleDiffRows = useMemo(() => {
    if (!diffComputation?.lineDiff) return [];
    const { rows } = diffComputation.lineDiff;
    return onlyChanges ? filterChangedWithContext(rows) : rows;
  }, [diffComputation, onlyChanges]);

  const selectedProvider = useMemo(
    () => (pool ?? []).find((item) => item.id === selectedRelayId) ?? null,
    [pool, selectedRelayId],
  );

  const providerOptions = useMemo<AppSelectOption<string>[]>(
    () =>
      (pool ?? []).map((item) => ({
        value: item.id,
        label: maskAccountName(maskRequestText(item.name || item.id)),
        hint: item.models.length > 0 ? tf("{0} 个模型", [item.models.length]) : maskRequestText(item.id),
      })),
    [pool],
  );

  const modelOptions = useMemo<AppSelectOption<string>[]>(() => {
    const models = selectedProvider?.models ?? [];
    const options: AppSelectOption<string>[] = models.map((model) => ({
      value: model,
      label: maskRequestText(model),
    }));
    options.push({
      value: CUSTOM_MODEL_VALUE,
      label: t("自定义模型…"),
    });
    return options;
  }, [selectedProvider]);

  const customSelected = selectedModelOption === CUSTOM_MODEL_VALUE || !selectedProvider?.models.includes(selectedModelOption);
  const modelInput = selectedModelOption === CUSTOM_MODEL_VALUE ? customModel : selectedModelOption;
  const effectiveDirectModel = modelInput.trim() || capture?.upstreamModel?.trim() || "";
  const modified = bodyDraft !== initialBodyText;
  const { draftJsonError, draftModel } = useMemo(() => {
    if (!bodyDraft.trim()) return { draftJsonError: t("请求体不能为空") };
    if (bodyDraft.includes(CREDENTIAL_MASK) || maskRequestText(bodyDraft) !== bodyDraft) {
      return { draftJsonError: t("正文中检测到疑似凭据，请移除敏感字段和脱敏占位符后再重放。") };
    }
    if (capture?.inboundRequest?.truncated && !modified) {
      return { draftJsonError: t("请先补全截断的请求体。") };
    }
    try {
      const parsed: unknown = JSON.parse(bodyDraft);
      const model = isPlainObject(parsed) && typeof parsed.model === "string" ? parsed.model.trim() : "";
      return { draftJsonError: "", draftModel: model };
    } catch {
      // 语法错误可能回显请求片段。
      return { draftJsonError: t("请求体不是有效的 JSON。") };
    }
  }, [bodyDraft, capture, modified]);

  const direct = replayMode === "direct";
  const relayId = selectedRelayId.trim();
  const missingProvider = !relayId || (providerOptions.length > 0 && !selectedProvider);
  const hiddenTarget = maskRequestText(relayId) !== relayId || maskRequestText(effectiveDirectModel) !== effectiveDirectModel;
  const replayBlocked = Boolean(draftJsonError) || (direct && (missingProvider || !effectiveDirectModel || hiddenTarget));
  const unknown = t("未知");
  const previousProvider = maskAccountName(maskRequestText(capture?.relayName || capture?.relayId || unknown));
  const previousModel = maskRequestText(capture?.upstreamModel || unknown);
  const targetProvider = missingProvider ? t("选择目标供应商") : maskAccountName(maskRequestText(selectedProvider?.name || relayId));
  // Gemini 的请求模型来自路径，网关的实际供应商和上游模型直到路由时才能确定。
  const pathModel = capture?.path.split(/[?#]/, 1)[0].match(/\/models\/([^/:]+):(?:streamGenerateContent|generateContent)$/i)?.[1];
  const requestedModel = pathModel || draftModel || (!modified && capture?.model) || unknown;
  const targetChanged = relayId !== capture?.relayId || effectiveDirectModel !== capture?.upstreamModel;
  const modelChanged = !direct && modified && requestedModel !== capture?.model;
  const replaySummary = [
    tf("原供应商：{0} · 原上游模型：{1}", [previousProvider, previousModel]),
    direct
      ? tf("直连供应商：{0} · 目标模型：{1}", [targetProvider, maskRequestText(effectiveDirectModel || unknown)])
      : tf("经本地网关 · 请求模型：{0}。供应商和上游模型按当前路由选择，可能与原请求不同。", [maskRequestText(requestedModel)]),
    direct ? (targetChanged ? t("直连目标已更改") : t("直连目标未更改")) : "",
    modelChanged ? tf("原请求模型：{0}", [maskRequestText(capture?.model || unknown)]) : "",
    modified ? t("将发送修改后的正文") : t("将发送原请求正文"),
    t("正文可能含对话历史、代码和文件内容。重放会再次发送请求，可能产生费用。"),
  ].filter(Boolean).join("\n");

  const replayResultFormatted = useMemo(
    () => (replayResult ? formatBodyContent(replayResult.responseBody) : null),
    [replayResult],
  );

  const handleProviderChange = (relayId: string) => {
    targetReady.current = true;
    setSelectedRelayId(relayId);
    const provider = (pool ?? []).find((item) => item.id === relayId);
    if (!provider) return;
    const current = effectiveDirectModel;
    if (current && provider.models.includes(current)) {
      setSelectedModelOption(current);
    } else if (capture?.upstreamModel && provider.models.includes(capture.upstreamModel)) {
      setSelectedModelOption(capture.upstreamModel);
    } else if (provider.models.length > 0) {
      setSelectedModelOption(provider.models[0]);
    } else {
      setSelectedModelOption(CUSTOM_MODEL_VALUE);
      setCustomModel(current);
    }
  };

  const handleResetDraft = () => {
    setBodyDraft(initialBodyText);
  };

  const handleFormatDraft = () => {
    const trimmed = bodyDraft.trim();
    if (!trimmed) return;
    try {
      const parsed: unknown = JSON.parse(trimmed);
      setBodyDraft(JSON.stringify(parsed, null, 2));
    } catch {
      // 无效 JSON 时保持原样，下方已有错误提示。
    }
  };

  const handleReplay = async () => {
    if (!capture || replaying || replayBlocked || pendingReplays.has(requestId)) return;
    pendingReplays.add(requestId);
    setReplayState("confirming");
    try {
      const confirmed = await appConfirm(replaySummary, {
        title: t("确认重放请求？"), confirmText: t("确认发送"), danger: true,
      });
      if (!confirmed || activeRequest.current !== requestId) return;
      setReplayState("sending");
      setReplayError("");
      copyAttempt.current++;
      setCopyResult(null);
      setReplayResult(null);
      const res = await invoke<ReplayResponse>("request_inspect_request", {
        action: "replay",
        payload: {
          id: requestId, mode: replayMode,
          ...(direct ? { relayId, upstreamModel: effectiveDirectModel } : {}),
          ...(modified ? { overrideBody: bodyDraft } : {}),
        },
      });
      if (activeRequest.current !== requestId) return;
      setReplayResult(res.result);
      onReplayed?.();
    } catch (error) {
      if (activeRequest.current === requestId) setReplayError(maskRequestText(errorText(error)));
    } finally {
      pendingReplays.delete(requestId);
      if (activeRequest.current === requestId) setReplayState("idle");
    }
  };

  const stopBubble = (event: ReactMouseEvent) => {
    event.stopPropagation();
  };

  if (loading || (capture && capture.id !== requestId)) {
    return (
      <div aria-busy="true" className="rbi-root rbi-empty" onClick={stopBubble}>
        <Loader2 aria-hidden="true" className="rbi-spin h-3.5 w-3.5" />
        <span>{t("正在读取抓包报文…")}</span>
      </div>
    );
  }

  if (loadError) {
    return (
      <div className="rbi-root rbi-empty rbi-empty-error" onClick={stopBubble}>
        <AlertCircle aria-hidden="true" className="h-3.5 w-3.5" />
        <span>{tf("读取抓包报文失败：{0}", [loadError])}</span>
      </div>
    );
  }

  if (!capture) {
    return (
      <div className="rbi-root rbi-empty" onClick={stopBubble}>
        <span>{t("未采集此请求的报文（可在工具栏开启「报文抓包」后重新发起请求）")}</span>
      </div>
    );
  }

  const headerEntries = Object.entries(capture.inboundHeaders ?? {}).filter(([key]) => canDisplayRequestHeader(key));
  const outboundUrl = requestPathLabel(capture.outboundUrl ?? "");
  const tabs: Array<{ id: InspectorTab; label: string; present?: boolean }> = [
    { id: "inbound", label: t("入站请求"), present: Boolean(capture.inboundRequest) },
    { id: "outbound", label: t("出站请求"), present: Boolean(capture.outboundRequest) },
    { id: "upstream", label: t("上游响应"), present: Boolean(capture.upstreamResponse) },
    { id: "downstream", label: t("下游响应"), present: Boolean(capture.downstreamResponse) },
    { id: "diff", label: t("转换对比") },
    { id: "replay", label: t("一键重放") },
  ];

  const tools = (activeTab === "inbound" || activeTab === "outbound") && stageBody && stageFormatted
    ? toolSummary(stageFormatted, stageBody.truncated) : null;
  const isBodyTab =
    activeTab === "inbound" ||
    activeTab === "outbound" ||
    activeTab === "upstream" ||
    activeTab === "downstream";

  return (
    <section
      aria-label={t("请求报文检查与重放")}
      className="rbi-root"
      onClick={stopBubble}
    >
      <div className="rbi-header">
        <div aria-label={t("请求报文检查与重放")} className="rbi-tabs" onKeyDown={onTabListKeyDown} role="tablist">
          {tabs.map((tab) => (
            <button
              aria-selected={activeTab === tab.id}
              className={`rbi-tab ${tab.present === false ? "is-missing" : ""}`.trim()}
              data-active={activeTab === tab.id}
              key={tab.id}
              onClick={() => { setActiveTab(tab.id); setShowBody(false); setRawMode(false); }}
              role="tab"
              tabIndex={activeTab === tab.id ? 0 : -1}
              type="button"
            >
              <span>{tab.label}</span>
              {tab.present === true ? <i aria-hidden="true" className="rbi-dot" /> : null}
            </button>
          ))}
        </div>
      </div>

      {isBodyTab ? (
        <div className="rbi-panel" role="tabpanel">
          <div className="rbi-meta-bar">
            <div className="rbi-meta-left">
              {stageStatus != null ? (
                <span className={`rbi-badge rbi-status-${statusTone(stageStatus)}`}>
                  HTTP {stageStatus}
                </span>
              ) : null}
              {stageFormatted ? (
                <span className="rbi-badge">{stageFormatted.kind.toUpperCase()}</span>
              ) : null}
              {stageBody ? (
                <span className="rbi-meta-stat">{formatBytes(stageBody.bytes)}</span>
              ) : null}
              {stageBody?.truncated ? (
                <span
                  className="rbi-badge rbi-badge-warn"
                  title={t("超过单阶段缓存上限，已按 UTF-8 字符边界安全截断")}
                >
                  <AlertTriangle aria-hidden="true" className="h-3 w-3" />
                  {t("已截断")}
                </span>
              ) : null}
              {activeTab === "outbound" && outboundUrl ? (
                <code className="rbi-url" title={outboundUrl}>
                  {outboundUrl}
                </code>
              ) : null}
            </div>

            <div className="rbi-meta-actions">
              {activeTab === "inbound" && headerEntries.length > 0 ? (
                <button
                  className="cx-secondary rbi-mini-btn"
                  onClick={() => setHeadersOpen((open) => !open)}
                  type="button"
                >
                  {headersOpen ? (
                    <ChevronDown aria-hidden="true" className="h-3 w-3" />
                  ) : (
                    <ChevronRight aria-hidden="true" className="h-3 w-3" />
                  )}
                  {tf("入站请求头 ({0})", [headerEntries.length])}
                </button>
              ) : null}
              {stageBody ? (
                <button aria-expanded={showBody} className="cx-secondary rbi-mini-btn" onClick={() => setShowBody(!showBody)} type="button">
                  {showBody ? t("收起正文") : t("查看正文")}
                </button>
              ) : null}
              {showBody && stageFormatted?.kind === "json" ? (
                <button
                  className="cx-secondary rbi-mini-btn"
                  onClick={() => setRawMode((current) => !current)}
                  type="button"
                >
                  {rawMode ? t("格式化") : t("原文")}
                </button>
              ) : null}
              {showBody && stageBody && stageFormatted ? (
                <button
                  className="cx-secondary rbi-mini-btn"
                  onClick={() =>
                    copyText(
                      `body-${activeTab}`,
                      rawMode ? stageFormatted.raw : stageFormatted.formatted,
                    )
                  }
                  type="button"
                >
                  {copiedKey === `body-${activeTab}` ? (
                    <Check aria-hidden="true" className="h-3 w-3" />
                  ) : (
                    <Copy aria-hidden="true" className="h-3 w-3" />
                  )}
                  {copiedKey === `body-${activeTab}` ? t("已复制") : t("复制")}
                </button>
              ) : null}
              {showBody && copyFailure(`body-${activeTab}`)}
            </div>
          </div>

          {activeTab === "inbound" && headersOpen && headerEntries.length > 0 ? (
            <div className="rbi-headers-box">
              <div className="rbi-headers-note">
                {t("仅展示白名单中的请求头，不展示鉴权头和 Cookie。")}
              </div>
              <dl className="rbi-headers-list">
                {headerEntries.map(([name, value]) => (
                  <div key={name}>
                    <dt>{name}</dt>
                    <dd>
                      <code>{maskRequestText(value)}</code>
                    </dd>
                  </div>
                ))}
              </dl>
            </div>
          ) : null}

          {tools && <div className="rbi-inline-note">{tools}</div>}
          {stageBody && stageFormatted ? (
            showBody ? (
              <pre className="rbi-code">
                <code>{rawMode ? stageFormatted.raw : stageFormatted.formatted}</code>
              </pre>
            ) : (
              <div className="rbi-inline-note">{t("正文可能含敏感信息。分享失败请求时，请优先复制脱敏摘要。")}</div>
            )
          ) : (
            <div className="rbi-stage-empty">
              {activeTab === "outbound"
                ? t("该请求未产生出站报文（可能在路由或转发前已中止）")
                : activeTab === "upstream"
                  ? t("未采集到上游响应报文")
                  : activeTab === "downstream"
                    ? t("未采集到下游响应报文")
                    : t("未采集到入站请求报文")}
            </div>
          )}
        </div>
      ) : null}

      {activeTab === "diff" && diffComputation ? (
        <div className="rbi-panel" role="tabpanel">
          <div className="rbi-meta-bar">
            <div className="rbi-meta-left">
              <div className="rbi-segment" role="group" aria-label={t("对比阶段")}>
                <button
                  data-active={diffPair === "request"}
                  onClick={() => setDiffPair("request")}
                  type="button"
                >
                  <ArrowLeftRight aria-hidden="true" className="h-3 w-3" />
                  {t("请求：入站 vs 出站")}
                </button>
                <button
                  data-active={diffPair === "response"}
                  onClick={() => setDiffPair("response")}
                  type="button"
                >
                  <ArrowLeftRight aria-hidden="true" className="h-3 w-3" />
                  {t("响应：上游 vs 下游")}
                </button>
              </div>
              {diffComputation.lineDiff ? (
                <span className="rbi-diff-stats">
                  <em className="is-add">+{diffComputation.lineDiff.addedLines}</em>
                  <em className="is-del">-{diffComputation.lineDiff.removedLines}</em>
                </span>
              ) : null}
            </div>
            <div className="rbi-meta-actions">
              <label className="rbi-checkbox">
                <input
                  checked={onlyChanges}
                  onChange={(event) => setOnlyChanges(event.target.checked)}
                  type="checkbox"
                />
                <span>{t("仅看变更行")}</span>
              </label>
            </div>
          </div>

          {!diffComputation.leftBody && !diffComputation.rightBody ? (
            <div className="rbi-stage-empty">{t("当前阶段两端均无采集报文，无法对比")}</div>
          ) : (
            <>
              {diffComputation.keyDiff ? (
                <div className="rbi-key-diff">
                  <div className="rbi-key-diff-head">
                    <span>{t("顶层 JSON 字段变化")}</span>
                    <small>
                      {tf("未变 {0} 项", [diffComputation.keyDiff.unchangedCount])}
                    </small>
                  </div>
                  {diffComputation.keyDiff.entries.length === 0 ? (
                    <div className="rbi-key-diff-none">{t("顶层字段完全一致")}</div>
                  ) : (
                    <div className="rbi-key-chips">
                      {diffComputation.keyDiff.entries.map((item) => (
                        <span
                          className={`rbi-key-chip is-${item.kind}`}
                          key={item.key}
                          title={
                            item.kind === "changed"
                              ? `${item.leftPreview ?? ""} → ${item.rightPreview ?? ""}`
                              : item.rightPreview ?? item.leftPreview ?? ""
                          }
                        >
                          <strong className="rbi-key-op">
                            {item.kind === "added" ? "+" : item.kind === "removed" ? "-" : "~"}
                          </strong>
                          <code>{item.key}</code>
                          {item.kind === "changed" && item.leftPreview && item.rightPreview ? (
                            <small>
                              {item.leftPreview} → {item.rightPreview}
                            </small>
                          ) : item.kind === "added" && item.rightPreview ? (
                            <small>{item.rightPreview}</small>
                          ) : item.kind === "removed" && item.leftPreview ? (
                            <small>{item.leftPreview}</small>
                          ) : null}
                        </span>
                      ))}
                    </div>
                  )}
                </div>
              ) : null}

              {diffComputation.lineDiff?.approximated ? (
                <div className="rbi-inline-note">
                  {t("报文行数较多，已切换为快速逐行对照模式。")}
                </div>
              ) : null}

              {diffComputation.lineDiff &&
              diffComputation.lineDiff.addedLines === 0 &&
              diffComputation.lineDiff.removedLines === 0 ? (
                <div className="rbi-stage-empty">{t("两端报文内容完全一致，无行级差异")}</div>
              ) : (
                <div className="rbi-diff-table-wrap">
                  <div className="rbi-diff-colheads">
                    <span>{diffComputation.leftLabel}</span>
                    <span>{diffComputation.rightLabel}</span>
                  </div>
                  <div className="rbi-diff-rows">
                    {visibleDiffRows.map((row, idx) => {
                      if (row.kind === "gap") {
                        return (
                          <div className="rbi-diff-gap" key={`gap-${idx}`}>
                            {tf("… 已折叠 {0} 行未变更内容 …", [row.hidden])}
                          </div>
                        );
                      }
                      const leftClass =
                        row.kind === "removed" || row.kind === "changed" ? "is-del" : "";
                      const rightClass =
                        row.kind === "added" || row.kind === "changed" ? "is-add" : "";
                      return (
                        <div className={`rbi-diff-row is-${row.kind}`} key={`row-${idx}`}>
                          <div className={`rbi-diff-cell ${leftClass}`.trim()} data-stage={diffComputation.leftLabel} data-empty={row.leftNo === null}>
                            <span className="rbi-diff-lineno">{row.leftNo ?? ""}</span>
                            <span className="rbi-diff-text">{row.leftText}</span>
                          </div>
                          <div className={`rbi-diff-cell ${rightClass}`.trim()} data-stage={diffComputation.rightLabel} data-empty={row.rightNo === null}>
                            <span className="rbi-diff-lineno">{row.rightNo ?? ""}</span>
                            <span className="rbi-diff-text">{row.rightText}</span>
                          </div>
                        </div>
                      );
                    })}
                  </div>
                </div>
              )}
            </>
          )}
        </div>
      ) : null}

      {activeTab === "replay" ? (
        <div className="rbi-panel rbi-replay-panel" role="tabpanel">
          <fieldset className="rbi-replay-controls" disabled={replaying}>
            <div className="rbi-segment" role="group" aria-label={t("重放模式")}>
              <button
                data-active={replayMode === "gateway"}
                onClick={() => setReplayMode("gateway")}
                type="button"
              >
                {t("经本地网关重放")}
              </button>
              <button
                data-active={replayMode === "direct"}
                onClick={() => setReplayMode("direct")}
                type="button"
              >
                {t("直连指定供应商对比")}
              </button>
            </div>

            {replayMode === "gateway" ? (
              <div className="rbi-replay-hint">
                <span>
                  {tf("走完整路由、协议转换与重试链路，请求目标：{0} {1}", [
                    capture.method || "POST",
                    requestPathLabel(capture.path),
                  ])}
                </span>
              </div>
            ) : (
              <div className="rbi-direct-grid">
                <div className="rbi-field">
                  <label>{t("目标供应商")}</label>
                  {providerOptions.length > 0 ? (
                    <AppSelect
                      ariaLabel={t("选择目标供应商")}
                      disabled={replaying}
                      placeholder={t("选择目标供应商")}
                      onChange={handleProviderChange}
                      options={providerOptions}
                      size="sm"
                      value={selectedRelayId}
                    />
                  ) : (
                    <input
                      className="rbi-input"
                      onChange={(event) => handleProviderChange(event.target.value)}
                      placeholder={t("输入供应商 ID")}
                      type="text"
                      value={maskRequestText(selectedRelayId)}
                    />
                  )}
                </div>

                <div className="rbi-field">
                  <label>{t("上游模型")}</label>
                  <div className="rbi-model-picker">
                    {selectedProvider && selectedProvider.models.length > 0 ? (
                      <AppSelect
                        ariaLabel={t("选择上游模型")}
                        disabled={replaying}
                        onChange={setSelectedModelOption}
                        options={modelOptions}
                        size="sm"
                        value={customSelected ? CUSTOM_MODEL_VALUE : selectedModelOption}
                      />
                    ) : null}
                    {customSelected ? (
                      <input
                        className="rbi-input"
                        onChange={(event) => { targetReady.current = true; setSelectedModelOption(CUSTOM_MODEL_VALUE); setCustomModel(event.target.value); }}
                        placeholder={maskRequestText(capture.upstreamModel || t("上游模型"))}
                        type="text"
                        value={maskRequestText(modelInput)}
                      />
                    ) : null}
                  </div>
                </div>
              </div>
            )}
          </fieldset>

          {capture.inboundRequest?.truncated ? (
            <div className="rbi-inline-warn">
              <AlertTriangle aria-hidden="true" className="h-3.5 w-3.5" />
              <span>
                {t("原始入站请求体超出缓存上限已被截断，请先补全为合法 JSON 再发送重放。")}
              </span>
            </div>
          ) : null}

          <div className="rbi-editor-wrap">
            <div className="rbi-editor-bar">
              <span>{t("请求体 JSON（可按需修改后重放）")}</span>
              <div className="rbi-meta-actions">
                <button
                  className="cx-secondary rbi-mini-btn"
                  disabled={replaying || !bodyDraft.trim() || Boolean(draftJsonError)}
                  onClick={handleFormatDraft}
                  type="button"
                >
                  {t("格式化")}
                </button>
                <button
                  className="cx-secondary rbi-mini-btn"
                  disabled={replaying || bodyDraft === initialBodyText}
                  onClick={handleResetDraft}
                  type="button"
                >
                  <RotateCcw aria-hidden="true" className="h-3 w-3" />
                  {t("重置原文")}
                </button>
              </div>
            </div>
            <textarea
              aria-label={t("重放请求体 JSON")}
              className={`rbi-textarea ${draftJsonError ? "is-invalid" : ""}`.trim()}
              onChange={(event) => setBodyDraft(maskRequestText(event.target.value))}
              readOnly={replaying}
              rows={9}
              spellCheck={false}
              value={bodyDraft}
            />
            {draftJsonError ? (
              <div className="rbi-field-error">
                <AlertCircle aria-hidden="true" className="h-3 w-3" />
                <span>{draftJsonError}</span>
              </div>
            ) : null}
          </div>

          <div className="rbi-replay-summary">{replaySummary}</div>
          <div className="rbi-replay-actions">
            <button
              className="cx-primary rbi-send-btn"
              disabled={replaying || replayBlocked}
              onClick={handleReplay}
              type="button"
            >
              {replaying ? (
                <Loader2 aria-hidden="true" className="rbi-spin h-3.5 w-3.5" />
              ) : (
                <Play aria-hidden="true" className="h-3.5 w-3.5" />
              )}
              {replayState === "sending" ? t("正在发送重放…") : t("发送重放")}
            </button>
            {replayMode === "direct" ? (
              <span className="rbi-replay-footnote">
                {t("直连重放不计入限速、Key 冷却或会话固定，仅用于对照排查。")}
              </span>
            ) : null}
          </div>

          {replayError ? (
            <div className="rbi-replay-error">
              <AlertCircle aria-hidden="true" className="h-3.5 w-3.5" />
              <span>{replayError}</span>
            </div>
          ) : null}

          {replayResult && replayResultFormatted ? (
            <div className="rbi-replay-result">
              <div className="rbi-meta-bar">
                <div className="rbi-meta-left">
                  <span
                    className={`rbi-badge rbi-status-${statusTone(replayResult.statusCode)}`}
                  >
                    HTTP {replayResult.statusCode}
                  </span>
                  <span className="rbi-meta-stat">{replayResult.durationMs} ms</span>
                  <span className="rbi-target-label">{maskAccountName(maskRequestText(replayResult.targetLabel))}</span>
                  <code className="rbi-url">{requestPathLabel(replayResult.replayedPath)}</code>
                  {replayResult.truncated ? (
                    <span className="rbi-badge rbi-badge-warn">{t("响应已截断")}</span>
                  ) : null}
                </div>
                <div className="rbi-meta-actions">
                  <button
                    className="cx-secondary rbi-mini-btn"
                    onClick={() => copyText("replay-res", replayResultFormatted.formatted)}
                    type="button"
                  >
                    {copiedKey === "replay-res" ? (
                      <Check aria-hidden="true" className="h-3 w-3" />
                    ) : (
                      <Copy aria-hidden="true" className="h-3 w-3" />
                    )}
                    {copiedKey === "replay-res" ? t("已复制") : t("复制响应")}
                  </button>
                  {copyFailure("replay-res")}
                </div>
              </div>
              <pre className="rbi-code rbi-code-replay">
                <code>{replayResultFormatted.formatted || t("（空响应体）")}</code>
              </pre>
            </div>
          ) : null}
        </div>
      ) : null}
    </section>
  );
}
