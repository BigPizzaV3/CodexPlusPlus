/**
 * 本地服务扩展控制面板：
 * 1. 工具输出省 Token 压缩（保守白名单、阈值与策略开关、压缩试跑对比）
 * 2. OpenTelemetry (OTLP) 指标与追踪导出（地址、信号开关、脱敏请求头、连通性测试）
 *
 * 后端单入口：`gateway_extras_request`
 * （action: `"load"` / `"saveToolCompression"` / `"previewToolCompression"` / `"saveOtlp"` / `"testOtlp"`）。
 */
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ChevronDown, ChevronRight, FlaskConical, Loader2, Plus, Send, Trash2 } from "lucide-react";
import { Input } from "@/components/ui/input";
import { CxBadge, CxRow } from "./cx-layout";
import { Switch } from "./gateway-ui";
import { t, tf } from "./i18n";
import "./GatewayExtrasPanel.css";

/* —————————————— 导出类型（与 Rust tool_compress.rs / otlp.rs serde 对齐） —————————————— */

export type ToolOutputCompressionSettings = {
  enabled: boolean;
  minChars: number;
  headLines: number;
  tailLines: number;
  stripAnsi: boolean;
  dedupeBlankLines: boolean;
  compactGitDiff: boolean;
  compactTestLogs: boolean;
  compactFileListings: boolean;
  applyToAllTools: boolean;
  allowTools: string[];
};

export type ToolCompressionPreviewResult = {
  status: string;
  skippedByWhitelist: boolean;
  beforeChars: number;
  afterChars: number;
  savedChars: number;
  estimatedTokensSaved: number;
  strategies: string[];
  compressedText: string;
};

export type OtlpHeader = {
  key: string;
  value: string;
};

export type OtlpSettings = {
  enabled: boolean;
  endpoint: string;
  serviceName: string;
  exportTraces: boolean;
  exportMetrics: boolean;
  headers: OtlpHeader[];
  timeoutMs: number;
};

export type OtlpExportStatus = {
  enabled: boolean;
  exportedCount: number;
  failedCount: number;
  droppedCount: number;
  lastExportAtMs: number | null;
  lastError: string | null;
};

export type OtlpTestResult = {
  ok: boolean;
  latencyMs: number;
  tracesSent: boolean;
  metricsSent: boolean;
  message: string;
};

export type GatewayExtrasPanelProps = {
  requestOptions?: ReactNode;
  captureControl?: ReactNode;
  redactionEnabled?: boolean;
  captureEnabled?: boolean;
  busy?: boolean;
  notify: (title: string, message: string, status?: "ok" | "failed") => unknown;
  onChanged?: () => void;
};

type HeaderDraftRow = {
  id: number;
  key: string;
  value: string;
};

type LoadResponse = {
  status: string;
  toolOutputCompression: ToolOutputCompressionSettings;
  defaultAllowTools: string[];
  otlp: OtlpSettings;
  otlpStatus: OtlpExportStatus;
};

type SaveCompressionResponse = {
  status: string;
  toolOutputCompression: ToolOutputCompressionSettings;
};

type SaveOtlpResponse = {
  status: string;
  otlp: OtlpSettings;
  otlpStatus: OtlpExportStatus;
};

type TestOtlpResponse = {
  status: string;
  result: OtlpTestResult;
  otlpStatus: OtlpExportStatus;
};

const DEFAULT_COMPRESSION: ToolOutputCompressionSettings = {
  enabled: false,
  minChars: 4000,
  headLines: 40,
  tailLines: 30,
  stripAnsi: true,
  dedupeBlankLines: true,
  compactGitDiff: true,
  compactTestLogs: true,
  compactFileListings: true,
  applyToAllTools: false,
  allowTools: [],
};

const DEFAULT_OTLP: OtlpSettings = {
  enabled: false,
  endpoint: "",
  serviceName: "codex-plus-gateway",
  exportTraces: true,
  exportMetrics: true,
  headers: [],
  timeoutMs: 5000,
};

const DEFAULT_OTLP_STATUS: OtlpExportStatus = {
  enabled: false,
  exportedCount: 0,
  failedCount: 0,
  droppedCount: 0,
  lastExportAtMs: null,
  lastError: null,
};

const HEADER_SECRET_MASK = "********";

function clampInt(raw: string, min: number, max: number, fallback: number): number {
  const parsed = Number.parseInt(raw.trim(), 10);
  if (!Number.isFinite(parsed)) return fallback;
  return Math.max(min, Math.min(max, parsed));
}

function parseAllowTools(raw: string): string[] {
  return raw
    .split(/[\n,，]+/)
    .map((item) => item.trim())
    .filter(Boolean);
}

function formatAllowTools(tools: string[]): string {
  return tools.join(", ");
}

function strategyLabel(strategy: string): string {
  switch (strategy) {
    case "strip_ansi":
      return t("清理 ANSI/进度条");
    case "dedupe_blank_lines":
      return t("合并空行");
    case "compact_git_diff":
      return t("压缩 Git Diff");
    case "compact_test_logs":
      return t("折叠测试通过行");
    case "compact_file_listings":
      return t("折叠依赖目录");
    case "head_tail_truncate":
      return t("首尾截断");
    default:
      return strategy;
  }
}

function formatExportTime(timestampMs: number | null): string {
  if (!timestampMs) return t("暂无");
  try {
    return new Date(timestampMs).toLocaleTimeString();
  } catch {
    return String(timestampMs);
  }
}

export function GatewayExtrasPanel({ busy = false, notify, onChanged, requestOptions, captureControl, redactionEnabled, captureEnabled }: GatewayExtrasPanelProps) {
  const notifyRef = useRef(notify);
  notifyRef.current = notify;

  const nextHeaderIdRef = useRef(1);
  const toHeaderRows = useCallback((headers: OtlpHeader[]): HeaderDraftRow[] => {
    return headers.map((item) => ({
      id: nextHeaderIdRef.current++,
      key: item.key,
      value: item.value,
    }));
  }, []);

  const [loading, setLoading] = useState(true);
  const [savingCompression, setSavingCompression] = useState(false);
  const [previewing, setPreviewing] = useState(false);
  const [savingOtlp, setSavingOtlp] = useState(false);
  const [testingOtlp, setTestingOtlp] = useState(false);

  // 工具输出压缩状态
  const [compression, setCompression] = useState<ToolOutputCompressionSettings>(DEFAULT_COMPRESSION);
  const [defaultAllowTools, setDefaultAllowTools] = useState<string[]>([]);
  const [minCharsText, setMinCharsText] = useState(String(DEFAULT_COMPRESSION.minChars));
  const [headLinesText, setHeadLinesText] = useState(String(DEFAULT_COMPRESSION.headLines));
  const [tailLinesText, setTailLinesText] = useState(String(DEFAULT_COMPRESSION.tailLines));
  const [allowToolsText, setAllowToolsText] = useState("");

  // 压缩试跑对比状态
  const [previewOpen, setPreviewOpen] = useState(false);
  const [previewToolName, setPreviewToolName] = useState("bash");
  const [previewInput, setPreviewInput] = useState("");
  const [previewResult, setPreviewResult] = useState<ToolCompressionPreviewResult | null>(null);

  // OTLP 导出状态
  const [otlp, setOtlp] = useState<OtlpSettings>(DEFAULT_OTLP);
  const [otlpTimeoutText, setOtlpTimeoutText] = useState(String(DEFAULT_OTLP.timeoutMs));
  const [headerRows, setHeaderRows] = useState<HeaderDraftRow[]>([]);
  const [otlpStatus, setOtlpStatus] = useState<OtlpExportStatus>(DEFAULT_OTLP_STATUS);
  const [otlpTestResult, setOtlpTestResult] = useState<OtlpTestResult | null>(null);

  const applyLoadedCompression = useCallback((next: ToolOutputCompressionSettings) => {
    setCompression(next);
    setMinCharsText(String(next.minChars));
    setHeadLinesText(String(next.headLines));
    setTailLinesText(String(next.tailLines));
    setAllowToolsText(formatAllowTools(next.allowTools));
  }, []);

  const applyLoadedOtlp = useCallback(
    (next: OtlpSettings, status?: OtlpExportStatus) => {
      setOtlp(next);
      setOtlpTimeoutText(String(next.timeoutMs));
      setHeaderRows(toHeaderRows(Array.isArray(next.headers) ? next.headers : []));
      if (status) setOtlpStatus(status);
    },
    [toHeaderRows],
  );

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    void invoke<LoadResponse>("gateway_extras_request", { action: "load" })
      .then((res) => {
        if (cancelled) return;
        applyLoadedCompression({ ...DEFAULT_COMPRESSION, ...(res.toolOutputCompression ?? {}) });
        setDefaultAllowTools(Array.isArray(res.defaultAllowTools) ? res.defaultAllowTools : []);
        applyLoadedOtlp(
          { ...DEFAULT_OTLP, ...(res.otlp ?? {}) },
          res.otlpStatus ? { ...DEFAULT_OTLP_STATUS, ...res.otlpStatus } : DEFAULT_OTLP_STATUS,
        );
      })
      .catch((error) => {
        if (!cancelled) {
          void notifyRef.current(t("读取本地服务扩展配置"), String(error), "failed");
        }
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [applyLoadedCompression, applyLoadedOtlp]);

  const buildCompressionPayload = useCallback(
    (overrides?: Partial<ToolOutputCompressionSettings>): ToolOutputCompressionSettings => ({
      ...compression,
      minChars: clampInt(minCharsText, 500, 200_000, compression.minChars),
      headLines: clampInt(headLinesText, 5, 300, compression.headLines),
      tailLines: clampInt(tailLinesText, 5, 300, compression.tailLines),
      allowTools: parseAllowTools(allowToolsText),
      ...(overrides ?? {}),
    }),
    [allowToolsText, compression, headLinesText, minCharsText, tailLinesText],
  );

  const buildOtlpPayload = useCallback(
    (overrides?: Partial<OtlpSettings>): OtlpSettings => ({
      ...otlp,
      endpoint: otlp.endpoint.trim(),
      serviceName: otlp.serviceName.trim() || DEFAULT_OTLP.serviceName,
      timeoutMs: clampInt(otlpTimeoutText, 1000, 30_000, otlp.timeoutMs),
      headers: headerRows
        .map((row) => ({ key: row.key.trim(), value: row.value }))
        .filter((row) => row.key.length > 0),
      ...(overrides ?? {}),
    }),
    [headerRows, otlp, otlpTimeoutText],
  );

  const saveCompression = async (
    nextSettings: ToolOutputCompressionSettings,
    successMessage: string,
  ) => {
    setSavingCompression(true);
    try {
      const res = await invoke<SaveCompressionResponse>("gateway_extras_request", {
        action: "saveToolCompression",
        payload: { toolOutputCompression: nextSettings },
      });
      applyLoadedCompression({ ...DEFAULT_COMPRESSION, ...(res.toolOutputCompression ?? nextSettings) });
      onChanged?.();
      await notify(t("工具输出省 Token 压缩"), successMessage, "ok");
    } catch (error) {
      await notify(t("工具输出省 Token 压缩"), String(error), "failed");
    } finally {
      setSavingCompression(false);
    }
  };

  const handleToggleCompression = () => {
    const nextEnabled = !compression.enabled;
    const next = buildCompressionPayload({ enabled: nextEnabled });
    void saveCompression(
      next,
      nextEnabled ? t("已开启工具输出省 Token 压缩。") : t("已关闭工具输出省 Token 压缩。"),
    );
  };

  const handleSaveCompression = () => {
    const next = buildCompressionPayload();
    void saveCompression(next, t("压缩配置已保存。"));
  };

  const handlePreviewCompression = async () => {
    if (!previewInput.trim()) {
      await notify(t("压缩试跑对比"), t("请先粘贴一段待测试的工具输出文本。"), "failed");
      return;
    }
    setPreviewing(true);
    try {
      const effectiveSettings = buildCompressionPayload();
      const res = await invoke<ToolCompressionPreviewResult>("gateway_extras_request", {
        action: "previewToolCompression",
        payload: {
          text: previewInput,
          toolName: previewToolName.trim() || undefined,
          settings: effectiveSettings,
        },
      });
      setPreviewResult(res);
    } catch (error) {
      await notify(t("压缩试跑对比"), String(error), "failed");
    } finally {
      setPreviewing(false);
    }
  };

  const saveOtlp = async (nextSettings: OtlpSettings, successMessage: string) => {
    setSavingOtlp(true);
    try {
      const res = await invoke<SaveOtlpResponse>("gateway_extras_request", {
        action: "saveOtlp",
        payload: { otlp: nextSettings },
      });
      applyLoadedOtlp(
        { ...DEFAULT_OTLP, ...(res.otlp ?? nextSettings) },
        res.otlpStatus ? { ...DEFAULT_OTLP_STATUS, ...res.otlpStatus } : undefined,
      );
      onChanged?.();
      await notify(t("OpenTelemetry (OTLP) 导出"), successMessage, "ok");
    } catch (error) {
      await notify(t("OpenTelemetry (OTLP) 导出"), String(error), "failed");
    } finally {
      setSavingOtlp(false);
    }
  };

  const handleToggleOtlp = () => {
    const nextEnabled = !otlp.enabled;
    const next = buildOtlpPayload({ enabled: nextEnabled });
    void saveOtlp(
      next,
      nextEnabled ? t("已开启 OpenTelemetry (OTLP) 导出。") : t("已关闭 OpenTelemetry (OTLP) 导出。"),
    );
  };

  const handleSaveOtlp = () => {
    const next = buildOtlpPayload();
    void saveOtlp(next, t("OTLP 导出配置已保存。"));
  };

  const handleTestOtlp = async () => {
    const draft = buildOtlpPayload({ enabled: true });
    if (!draft.endpoint) {
      await notify(t("OTLP 连接测试"), t("请先填写 OTLP Endpoint 地址。"), "failed");
      return;
    }
    setTestingOtlp(true);
    setOtlpTestResult(null);
    try {
      const res = await invoke<TestOtlpResponse>("gateway_extras_request", {
        action: "testOtlp",
        payload: { otlp: draft },
      });
      if (res.otlpStatus) {
        setOtlpStatus({ ...DEFAULT_OTLP_STATUS, ...res.otlpStatus });
      }
      setOtlpTestResult(res.result);
      await notify(
        t("OTLP 连接测试"),
        res.result.message,
        res.result.ok ? "ok" : "failed",
      );
    } catch (error) {
      const message = String(error);
      setOtlpTestResult({
        ok: false,
        latencyMs: 0,
        tracesSent: false,
        metricsSent: false,
        message,
      });
      await notify(t("OTLP 连接测试"), message, "failed");
    } finally {
      setTestingOtlp(false);
    }
  };

  const addHeaderRow = () => {
    const id = nextHeaderIdRef.current++;
    setHeaderRows((prev) => [...prev, { id, key: "", value: "" }]);
  };

  const updateHeaderRow = (id: number, field: "key" | "value", value: string) => {
    setHeaderRows((prev) => prev.map((row) => (row.id === id ? { ...row, [field]: value } : row)));
  };

  const removeHeaderRow = (id: number) => {
    setHeaderRows((prev) => prev.filter((row) => row.id !== id));
  };

  const compressionBusy = busy || loading || savingCompression;
  const otlpBusy = busy || loading || savingOtlp;
  const otlpActive = otlp.enabled && otlp.endpoint.trim().length > 0 && (otlp.exportTraces || otlp.exportMetrics);
  const otlpDetail = otlpActive && (otlpStatus.exportedCount > 0 || otlpStatus.failedCount > 0 || otlpStatus.droppedCount > 0)
    ? tf("通过 OTLP/HTTP JSON 异步导出 Traces 与 Metrics · 已导出 {0} · 失败 {1}", [
      otlpStatus.exportedCount,
      otlpStatus.failedCount,
    ])
    : t("将网关请求追踪（Traces）与指标（Metrics）以 OTLP/HTTP JSON 异步导出到本机或远程 Collector；默认关闭。");

  const savedPercent = previewResult && previewResult.beforeChars > 0
    ? Math.round((previewResult.savedChars / previewResult.beforeChars) * 100)
    : 0;

  return (
    <>
      <details className="cx-set-disclosure">
        <summary>
          {t("请求处理")}
          <span className="cx-set-summary-hint">{t("子智能体 · 脱敏 · 工具输出压缩")}</span>
          {redactionEnabled && <CxBadge tone="ok">{t("脱敏已开")}</CxBadge>}
          {compression.enabled && <CxBadge tone="ok">{t("压缩已开")}</CxBadge>}
        </summary>
        {requestOptions}
        {/* 1. 工具输出省 Token 压缩 */}
        <CxRow
          badges={
            compression.enabled ? (
              <CxBadge tone={compression.applyToAllTools ? "warn" : "ok"}>
                {compression.applyToAllTools ? t("全部工具") : t("保守白名单")}
              </CxBadge>
            ) : null
          }
          detail={t("请求发往上游前对 bash / grep / 测试日志 / git diff 等冗长工具输出做结构保留式压缩，默认按保守白名单运行以保护文件读取内容。")}
          title={t("工具输出省 Token 压缩")}
        >
          <Switch
            label={t("工具输出省 Token 压缩")}
            on={compression.enabled}
            onToggle={handleToggleCompression}
            pending={compressionBusy}
          />
        </CxRow>

        {compression.enabled ? (
          <div className="gw-extras-box">
            <div className="gw-extras-grid gw-extras-grid-3">
              <label className="gw-extras-field">
                <span>{t("触发阈值（字符）")}</span>
                <Input
                  disabled={compressionBusy}
                  max={200000}
                  min={500}
                  onChange={(event) => {
                    const nextValue = event.currentTarget.value;
                    setMinCharsText(nextValue);
                  }}
                  placeholder="4000"
                  type="number"
                  value={minCharsText}
                />
              </label>
              <label className="gw-extras-field">
                <span>{t("保留首部行数")}</span>
                <Input
                  disabled={compressionBusy}
                  max={300}
                  min={5}
                  onChange={(event) => {
                    const nextValue = event.currentTarget.value;
                    setHeadLinesText(nextValue);
                  }}
                  placeholder="40"
                  type="number"
                  value={headLinesText}
                />
              </label>
              <label className="gw-extras-field">
                <span>{t("保留尾部行数")}</span>
                <Input
                  disabled={compressionBusy}
                  max={300}
                  min={5}
                  onChange={(event) => {
                    const nextValue = event.currentTarget.value;
                    setTailLinesText(nextValue);
                  }}
                  placeholder="30"
                  type="number"
                  value={tailLinesText}
                />
              </label>
            </div>

            <label className="gw-extras-field">
              <span>{t("自定义工具白名单（逗号分隔）")}</span>
              <Input
                disabled={compressionBusy || compression.applyToAllTools}
                onChange={(event) => {
                  const nextValue = event.currentTarget.value;
                  setAllowToolsText(nextValue);
                }}
                placeholder={t("留空使用内置保守白名单，例如 bash, grep, run_command")}
                value={allowToolsText}
              />
              {defaultAllowTools.length > 0 ? (
                <span className="gw-extras-hint">
                  {tf("内置白名单：{0}", [defaultAllowTools.join(", ")])}
                </span>
              ) : null}
            </label>

            <div className="gw-extras-switch-grid">
              <div className="gw-extras-switch-item">
                <span>{t("清理 ANSI 颜色与进度条")}</span>
                <Switch
                  label={t("清理 ANSI 颜色与进度条")}
                  on={compression.stripAnsi}
                  onToggle={() => setCompression((prev) => ({ ...prev, stripAnsi: !prev.stripAnsi }))}
                  pending={compressionBusy}
                />
              </div>
              <div className="gw-extras-switch-item">
                <span>{t("压缩 Git Diff 冗余上下文")}</span>
                <Switch
                  label={t("压缩 Git Diff 冗余上下文")}
                  on={compression.compactGitDiff}
                  onToggle={() => setCompression((prev) => ({ ...prev, compactGitDiff: !prev.compactGitDiff }))}
                  pending={compressionBusy}
                />
              </div>
              <div className="gw-extras-switch-item">
                <span>{t("折叠测试通过日志")}</span>
                <Switch
                  label={t("折叠测试通过日志")}
                  on={compression.compactTestLogs}
                  onToggle={() => setCompression((prev) => ({ ...prev, compactTestLogs: !prev.compactTestLogs }))}
                  pending={compressionBusy}
                />
              </div>
              <div className="gw-extras-switch-item">
                <span>{t("折叠依赖与构建目录路径")}</span>
                <Switch
                  label={t("折叠依赖与构建目录路径")}
                  on={compression.compactFileListings}
                  onToggle={() => setCompression((prev) => ({ ...prev, compactFileListings: !prev.compactFileListings }))}
                  pending={compressionBusy}
                />
              </div>
              <div className="gw-extras-switch-item">
                <span>{t("合并连续空行")}</span>
                <Switch
                  label={t("合并连续空行")}
                  on={compression.dedupeBlankLines}
                  onToggle={() => setCompression((prev) => ({ ...prev, dedupeBlankLines: !prev.dedupeBlankLines }))}
                  pending={compressionBusy}
                />
              </div>
              <div className="gw-extras-switch-item gw-extras-switch-item-caution" data-warn={compression.applyToAllTools || undefined}>
                <div className="gw-extras-switch-copy">
                  <span>{t("对所有工具生效")}</span>
                  <small>{t("建议保持关闭，以保护 read_file / Read 等文件读取内容不被截断")}</small>
                </div>
                <Switch
                  label={t("对所有工具生效")}
                  on={compression.applyToAllTools}
                  onToggle={() => setCompression((prev) => ({ ...prev, applyToAllTools: !prev.applyToAllTools }))}
                  pending={compressionBusy}
                />
              </div>
            </div>

            <div className="gw-extras-actions">
              <button
                aria-expanded={previewOpen}
                className="cx-secondary"
                disabled={busy || loading}
                onClick={() => setPreviewOpen((prev) => !prev)}
                type="button"
              >
                {previewOpen ? <ChevronDown aria-hidden="true" /> : <ChevronRight aria-hidden="true" />}
                <FlaskConical aria-hidden="true" />
                {t("压缩试跑对比")}
              </button>
              <button
                className="cx-primary"
                disabled={compressionBusy}
                onClick={handleSaveCompression}
                type="button"
              >
                {savingCompression ? <Loader2 aria-hidden="true" className="animate-spin" /> : null}
                {t("保存压缩配置")}
              </button>
            </div>

            {previewOpen ? (
              <div className="gw-extras-preview">
                <div className="gw-extras-preview-bar">
                  <label className="gw-extras-field gw-extras-preview-tool">
                    <span>{t("工具名（可选，用于校验白名单）")}</span>
                    <Input
                      disabled={previewing}
                      onChange={(event) => {
                        const nextValue = event.currentTarget.value;
                        setPreviewToolName(nextValue);
                      }}
                      placeholder="bash / grep / read_file"
                      value={previewToolName}
                    />
                  </label>
                  <button
                    className="cx-secondary gw-extras-preview-run"
                    disabled={previewing || loading}
                    onClick={() => void handlePreviewCompression()}
                    type="button"
                  >
                    {previewing ? <Loader2 aria-hidden="true" className="animate-spin" /> : null}
                    {t("预览压缩效果")}
                  </button>
                </div>

                <textarea
                  aria-label={t("待压缩的工具输出样本")}
                  className="gw-extras-textarea"
                  disabled={previewing}
                  onChange={(event) => {
                    const nextValue = event.currentTarget.value;
                    setPreviewInput(nextValue);
                  }}
                  placeholder={t("粘贴一段终端命令输出、测试日志或 git diff，按当前表单参数试跑压缩效果…")}
                  rows={5}
                  value={previewInput}
                />

                {previewResult ? (
                  <div className="gw-extras-preview-result">
                    {previewResult.skippedByWhitelist ? (
                      <div className="gw-extras-notice" data-tone="warn">
                        {t("当前工具名未命中白名单：实际请求将跳过压缩以保护原输出（下方仅展示若命中时的压缩模拟效果）。")}
                      </div>
                    ) : null}

                    <div className="gw-extras-preview-stats">
                      <CxBadge tone={previewResult.savedChars > 0 ? "ok" : "neutral"}>
                        {tf("{0} → {1} 字符（省 {2} / {3}%）", [
                          previewResult.beforeChars,
                          previewResult.afterChars,
                          previewResult.savedChars,
                          savedPercent,
                        ])}
                      </CxBadge>
                      <CxBadge tone={previewResult.estimatedTokensSaved > 0 ? "ok" : "neutral"}>
                        {tf("预计省 ≈ {0} tokens", [previewResult.estimatedTokensSaved])}
                      </CxBadge>
                      {previewResult.strategies.length > 0 ? (
                        previewResult.strategies.map((item) => (
                          <CxBadge key={item} title={item} tone="neutral">
                            {strategyLabel(item)}
                          </CxBadge>
                        ))
                      ) : (
                        <CxBadge tone="neutral">{t("未触发压缩（长度未达阈值或无可压缩内容）")}</CxBadge>
                      )}
                    </div>

                    <pre className="gw-extras-preview-output">{previewResult.compressedText}</pre>
                  </div>
                ) : null}
              </div>
            ) : null}
          </div>
        ) : null}
      </details>
      <details className="cx-set-disclosure">
        <summary>
          {t("诊断与导出")}
          <span className="cx-set-summary-hint">{t("报文抓包 · OpenTelemetry")}</span>
          {captureEnabled && <CxBadge tone="warn">{t("正在抓包")}</CxBadge>}
          {otlpActive && <CxBadge tone="ok">{t("导出已开")}</CxBadge>}
        </summary>
        {captureControl}
        {/* 2. OpenTelemetry (OTLP) 指标与追踪导出 */}
        <CxRow
          badges={
            otlp.enabled ? (
              !otlp.endpoint.trim() ? (
                <CxBadge tone="warn">{t("待填地址")}</CxBadge>
              ) : otlpStatus.failedCount > 0 ? (
                <CxBadge tone="warn">{tf("失败 {0}", [otlpStatus.failedCount])}</CxBadge>
              ) : (
                <CxBadge tone="ok">{t("已启用")}</CxBadge>
              )
            ) : null
          }
          detail={otlpDetail}
          title={t("OpenTelemetry (OTLP) 导出")}
        >
          <Switch
            label={t("OpenTelemetry (OTLP) 导出")}
            on={otlp.enabled}
            onToggle={handleToggleOtlp}
            pending={otlpBusy}
          />
        </CxRow>

        {otlp.enabled ? (
          <div className="gw-extras-box">
            <div className="gw-extras-grid gw-extras-grid-otlp">
              <label className="gw-extras-field">
                <span>{t("Endpoint 地址")}</span>
                <Input
                  disabled={otlpBusy}
                  onChange={(event) => {
                    const nextValue = event.currentTarget.value;
                    setOtlp((prev) => ({ ...prev, endpoint: nextValue }));
                  }}
                  placeholder="http://127.0.0.1:4318"
                  value={otlp.endpoint}
                />
              </label>
              <label className="gw-extras-field">
                <span>{t("服务名（service.name）")}</span>
                <Input
                  disabled={otlpBusy}
                  onChange={(event) => {
                    const nextValue = event.currentTarget.value;
                    setOtlp((prev) => ({ ...prev, serviceName: nextValue }));
                  }}
                  placeholder="codex-plus-gateway"
                  value={otlp.serviceName}
                />
              </label>
              <label className="gw-extras-field">
                <span>{t("超时（毫秒）")}</span>
                <Input
                  disabled={otlpBusy}
                  max={30000}
                  min={1000}
                  onChange={(event) => {
                    const nextValue = event.currentTarget.value;
                    setOtlpTimeoutText(nextValue);
                  }}
                  placeholder="5000"
                  type="number"
                  value={otlpTimeoutText}
                />
              </label>
            </div>

            <div className="gw-extras-switch-grid">
              <div className="gw-extras-switch-item">
                <span>{t("导出 Traces（请求追踪）")}</span>
                <Switch
                  label={t("导出 Traces（请求追踪）")}
                  on={otlp.exportTraces}
                  onToggle={() => setOtlp((prev) => ({ ...prev, exportTraces: !prev.exportTraces }))}
                  pending={otlpBusy}
                />
              </div>
              <div className="gw-extras-switch-item">
                <span>{t("导出 Metrics（耗时 / Token / 费用）")}</span>
                <Switch
                  label={t("导出 Metrics（耗时 / Token / 费用）")}
                  on={otlp.exportMetrics}
                  onToggle={() => setOtlp((prev) => ({ ...prev, exportMetrics: !prev.exportMetrics }))}
                  pending={otlpBusy}
                />
              </div>
            </div>

            <div className="gw-extras-headers">
              <div className="gw-extras-headers-head">
                <div className="gw-extras-headers-title">
                  <span>{t("自定义请求头")}</span>
                  <small>{t("同一地址可用 ******** 保留原凭据。更改地址后，请重新填写或删除已脱敏的请求头。")}</small>
                </div>
                <button
                  className="cx-secondary"
                  disabled={otlpBusy}
                  onClick={addHeaderRow}
                  type="button"
                >
                  <Plus aria-hidden="true" />
                  {t("添加请求头")}
                </button>
              </div>

              {headerRows.length > 0 ? (
                <div className="gw-extras-headers-list">
                  {headerRows.map((row) => (
                    <div className="gw-extras-header-row" key={row.id}>
                      <Input
                        aria-label={t("请求头名称")}
                        disabled={otlpBusy}
                        onChange={(event) => {
                          const nextValue = event.currentTarget.value;
                          updateHeaderRow(row.id, "key", nextValue);
                        }}
                        placeholder="Authorization"
                        value={row.key}
                      />
                      <Input
                        aria-label={t("请求头值")}
                        disabled={otlpBusy}
                        onChange={(event) => {
                          const nextValue = event.currentTarget.value;
                          updateHeaderRow(row.id, "value", nextValue);
                        }}
                        placeholder={row.value === HEADER_SECRET_MASK ? HEADER_SECRET_MASK : "Bearer ..."}
                        value={row.value}
                      />
                      <button
                        aria-label={t("删除请求头")}
                        className="gw-extras-icon-btn"
                        disabled={otlpBusy}
                        onClick={() => removeHeaderRow(row.id)}
                        title={t("删除请求头")}
                        type="button"
                      >
                        <Trash2 aria-hidden="true" />
                      </button>
                    </div>
                  ))}
                </div>
              ) : (
                <p className="gw-extras-empty-hint">{t("暂无自定义请求头，可按需添加 Authorization、X-API-Key 等认证头。")}</p>
              )}
            </div>

            <div className="gw-extras-otlp-meta">
              <span>
                {tf("已导出 {0} · 失败 {1} · 丢弃 {2}", [
                  otlpStatus.exportedCount,
                  otlpStatus.failedCount,
                  otlpStatus.droppedCount,
                ])}
              </span>
              <span>{tf("最近导出：{0}", [formatExportTime(otlpStatus.lastExportAtMs)])}</span>
            </div>

            {otlpStatus.lastError ? (
              <div className="gw-extras-notice" data-tone="error">
                {tf("最近错误：{0}", [otlpStatus.lastError])}
              </div>
            ) : null}

            {otlpTestResult ? (
              <div className="gw-extras-notice" data-tone={otlpTestResult.ok ? "ok" : "error"}>
                {otlpTestResult.message}
              </div>
            ) : null}

            <div className="gw-extras-actions gw-extras-actions-end">
              <button
                className="cx-secondary"
                disabled={otlpBusy || testingOtlp || !otlp.endpoint.trim()}
                onClick={() => void handleTestOtlp()}
                type="button"
              >
                {testingOtlp ? <Loader2 aria-hidden="true" className="animate-spin" /> : <Send aria-hidden="true" />}
                {t("测试发送")}
              </button>
              <button
                className="cx-primary"
                disabled={otlpBusy || testingOtlp}
                onClick={handleSaveOtlp}
                type="button"
              >
                {savingOtlp ? <Loader2 aria-hidden="true" className="animate-spin" /> : null}
                {t("保存 OTLP 配置")}
              </button>
            </div>
          </div>
        ) : null}
      </details>
    </>
  );
}
