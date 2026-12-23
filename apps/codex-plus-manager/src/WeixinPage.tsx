// 微信连接页。
import { invoke } from "@tauri-apps/api/core";
import { ChevronDown, Copy, ExternalLink, Loader2, Play, MessageCircle, FolderOpen, PowerOff, RefreshCw, RotateCcw, ScanLine, Search, X } from "lucide-react";
import { createPortal } from "react-dom";
import { useEffect, useLayoutEffect, useMemo, useRef, useState, type Dispatch, type ReactNode, type SetStateAction } from "react";
import { Input } from "@/components/ui/input";
import { Switch } from "./gateway-ui";
import { AppSelect } from "./AppSelect";
import { useGatewayPayload } from "./hub-shared";
import { groupDisplayName } from "./gateway-model";
import { remoteControlRequest, type RemoteControlStatus } from "./RemoteControlPage";
import { Menu, MenuItem } from "./ManagementPages";
import { usePopoverLayer } from "./use-popover-layer";
import { displayWeixinWorkDir } from "./weixin-work-dir-display";
import { t, tf } from "@/i18n";
import * as AgentCx from "./cx-layout"; // cx-pages:agents：Agent 页面在函数内解构，避免和别的分组的具名导入重名
import type { BackendSettings, LocalSession, WeixinConnectStatusResult, WeixinQrResult } from "./app-types";
import { formatTime, SettingRow, statusLabel } from "./app-shared";

type WeixinConnectCatalog = {
  status: string;
  message?: string;
  model?: string;
  default_model?: string;
  models: string[];
  modelMetadata?: Record<string, {
    displayName?: string;
    supportedReasoningEfforts?: { reasoningEffort: string; description?: string }[];
  }>;
};

type WeixinConnectProjects = {
  projects: { id: string; name: string; roots?: { path: string }[] }[];
};

function SearchablePathPicker({
  value,
  options,
  placeholder,
  onChange,
}: {
  value: string;
  options: string[];
  placeholder: string;
  onChange: (value: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const [editing, setEditing] = useState(false);
  const [activeIndex, setActiveIndex] = useState(-1);
  const displayValue = displayWeixinWorkDir(value);
  const filteredOptions = useMemo(() => {
    const query = displayValue.trim().toLowerCase();
    return options.map((path) => ({ path, label: displayWeixinWorkDir(path) }))
      .filter(({ label }) => !query || label.toLowerCase().includes(query)).slice(0, 30);
  }, [options, displayValue]);
  // 外点关闭/滚动跟随/多开约束统一交给 usePopoverLayer；菜单 portal 出去，不被滚动区裁掉。
  const { rootRef, menuRef, menuStyle } = usePopoverLayer({ open, onOpenChange: setOpen, maxHeight: 280 });

  useEffect(() => {
    setActiveIndex(-1);
  }, [value, open]);

  return (
    <div className="weixin-search-picker" ref={rootRef}>
      <div className="weixin-search-input-wrap">
        <Search className="weixin-search-input-icon h-4 w-4" />
        <Input
          aria-autocomplete="list"
          aria-expanded={open}
          aria-label={placeholder}
          autoCapitalize="none"
          autoCorrect="off"
          className="h-10"
          onBlur={() => setEditing(false)}
          onChange={(event) => {
            setEditing(true);
            onChange(event.target.value);
            setOpen(true);
          }}
          onFocus={() => setOpen(true)}
          onKeyDown={(event) => {
            if (event.key === "Escape") {
              setOpen(false);
            } else if (event.key === "ArrowDown") {
              event.preventDefault();
              if (!open) { setOpen(true); setActiveIndex(filteredOptions.length ? 0 : -1); }
              else if (filteredOptions.length) setActiveIndex((current) => (current + 1) % filteredOptions.length);
            } else if (event.key === "ArrowUp") {
              event.preventDefault();
              if (!open) { setOpen(true); setActiveIndex(filteredOptions.length - 1); }
              else if (filteredOptions.length) setActiveIndex((current) => (current <= 0 ? filteredOptions.length - 1 : current - 1));
            } else if (event.key === "Enter" && open && activeIndex >= 0 && filteredOptions[activeIndex]) {
              event.preventDefault();
              onChange(filteredOptions[activeIndex].path);
              setEditing(false);
              setOpen(false);
            }
          }}
          placeholder={placeholder}
          role="combobox"
          spellCheck={false}
          title={displayValue || undefined}
          value={editing ? value : displayValue}
        />
        <ChevronDown className={`weixin-search-input-chevron h-4 w-4${open ? " is-open" : ""}`} />
      </div>
      {open ? createPortal(
        <div className="weixin-search-menu weixin-search-menu-portal" ref={menuRef} role="listbox" style={menuStyle}>
          {filteredOptions.length ? filteredOptions.map(({ path, label }, index) => (
            <button
              aria-selected={path === value}
              className="weixin-search-option"
              data-active={index === activeIndex || undefined}
              key={path}
              onClick={() => {
                onChange(path);
                setEditing(false);
                setOpen(false);
              }}
              onMouseEnter={() => setActiveIndex(index)}
              role="option"
              title={label}
              type="button"
            >
              <span>{label}</span>
            </button>
          )) : (
            <div className="weixin-search-empty">{t("没有匹配的已有目录，可继续直接输入。")}</div>
          )}
        </div>,
        document.body,
      ) : null}
    </div>
  );
}

type WorkDirSource = Pick<LocalSession, "id" | "title" | "cwd"> & { detail: string; projectId?: string };

function SearchableWorkDirSourcePicker({
  projects,
  sessions,
  selectedId,
  onOpen,
  onSelect,
  pending,
  projectNotice,
}: {
  projects: WeixinConnectProjects["projects"];
  sessions: LocalSession[];
  selectedId: string;
  onOpen: () => void;
  onSelect: (source: WorkDirSource | null) => void;
  pending: boolean;
  projectNotice: string;
}) {
  const sources = useMemo<WorkDirSource[]>(() => [
      ...projects.map((project) => ({
        id: `project:${project.id}`, projectId: project.id, title: project.name || project.id,
        cwd: project.roots?.find((root) => root.path.trim())?.path.trim() ?? "",
        detail: t("项目"),
      })),
    ...sessions.filter((session) => session.cwd.trim()).map((session) => ({
      id: `session:${session.id}`,
      title: session.title || t("未命名会话"),
      cwd: session.cwd.trim(),
      detail: `${t("会话")} · ${formatTime(session.updatedAtMs ?? 0)} · ${session.modelProvider || t("provider 未记录")}`,
    })),
  ], [projects, sessions]);
  const selected = sources.find((source) => source.id === selectedId) ?? null;
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [activeIndex, setActiveIndex] = useState(-1);
  const filteredSources = useMemo(() => {
    const normalized = query.trim().toLowerCase();
    return sources
      .filter((source) => !normalized || [source.title, displayWeixinWorkDir(source.cwd), source.id, source.detail].some((value) => value.toLowerCase().includes(normalized)))
      .slice(0, 30);
  }, [query, sources]);
  const { rootRef, menuRef, menuStyle } = usePopoverLayer({ open, onOpenChange: setOpen, maxHeight: 280 });

  useEffect(() => {
    if (selected) setQuery(selected.title || selected.id);
  }, [selected]);

  useEffect(() => {
    setActiveIndex(-1);
  }, [query, open]);

  return (
    <div className="weixin-search-picker" ref={rootRef}>
      <div className="weixin-search-input-wrap">
        <Search className="weixin-search-input-icon h-4 w-4" />
        <Input
          aria-autocomplete="list"
          aria-expanded={open}
          aria-label={t("从已有项目或会话带入")}
          className="h-10"
          disabled={pending}
          onChange={(event) => {
            setQuery(event.target.value);
            if (selectedId) onSelect(null);
            setOpen(true);
          }}
          onFocus={() => {
            onOpen();
            setOpen(true);
          }}
          onKeyDown={(event) => {
            if (event.key === "Escape") {
              setOpen(false);
            } else if (event.key === "ArrowDown") {
              event.preventDefault();
              if (!open) { setOpen(true); setActiveIndex(filteredSources.length ? 0 : -1); }
              else if (filteredSources.length) setActiveIndex((current) => (current + 1) % filteredSources.length);
            } else if (event.key === "ArrowUp") {
              event.preventDefault();
              if (!open) { setOpen(true); setActiveIndex(filteredSources.length - 1); }
              else if (filteredSources.length) setActiveIndex((current) => (current <= 0 ? filteredSources.length - 1 : current - 1));
            } else if (event.key === "Enter" && open && activeIndex >= 0 && filteredSources[activeIndex]) {
              event.preventDefault();
              const chosen = filteredSources[activeIndex];
              onSelect(chosen);
              setOpen(false);
            }
          }}
          placeholder={t("搜索项目或会话")}
          role="combobox"
          value={query}
        />
        <ChevronDown className={`weixin-search-input-chevron h-4 w-4${open ? " is-open" : ""}`} />
      </div>
      {open ? createPortal(
        <div className="weixin-search-menu weixin-search-menu-portal weixin-session-menu" ref={menuRef} role="listbox" style={menuStyle}>
          {projectNotice && <div className="weixin-search-empty" role="status">{projectNotice}</div>}
          {filteredSources.length ? filteredSources.map((source, index) => (
            <button
              aria-selected={source.id === selectedId}
              className="weixin-search-option weixin-session-option"
              data-active={index === activeIndex || undefined}
              key={source.id}
              onClick={() => {
                onSelect(source);
                setOpen(false);
              }}
              onMouseEnter={() => setActiveIndex(index)}
              role="option"
              type="button"
            >
              <strong>{source.title}</strong>
              <span title={displayWeixinWorkDir(source.cwd)}>{displayWeixinWorkDir(source.cwd)}</span>
              <small>{source.detail}</small>
            </button>
          )) : !projectNotice && (
            <div className="weixin-search-empty">{t("没有匹配的项目或会话。")}</div>
          )}
        </div>,
        document.body,
      ) : null}
    </div>
  );
}

export function WeixinConnectScreen({
  form,
  status,
  qr,
  sessions,
  onFormChange,
  autoSave,
  onQrLogin,
  onStart,
  onStop,
  onChooseWorkDir,
  onChooseCodexPath,
  onUseDesktopCodexCli,
  onOpenQr,
  onCopyQr,
}: {
  form: BackendSettings;
  status: WeixinConnectStatusResult | null;
  qr: WeixinQrResult | null;
  sessions: LocalSession[];
  onFormChange: Dispatch<SetStateAction<BackendSettings>>;
  autoSave: ReactNode;
  onQrLogin: () => void;
  onStart: () => void;
  onStop: () => void;
  onChooseWorkDir: () => void;
  onChooseCodexPath: () => void;
  onUseDesktopCodexCli: () => void;
  onOpenQr: (url: string) => void;
  onCopyQr: (url: string) => void;
}) {
  const [selectedSessionId, setSelectedSessionId] = useState("");
  const [importPending, setImportPending] = useState(false);
  const [importError, setImportError] = useState<{ project: boolean; message: string } | null>(null);
  const importRequest = useRef(0);
  const clearImport = () => {
    importRequest.current += 1;
    setSelectedSessionId("");
    setImportPending(false);
    setImportError(null);
  };
  useLayoutEffect(() => {
    setImportPending(false);
    setImportError(null);
    // 切换校验策略或离开页面时，旧请求不能再写入父级表单。
    return () => { importRequest.current += 1; };
  }, [form.weixinConnectWorkDir, form.weixinConnectProjectId, form.weixinConnectAllowFrom, form.weixinConnectAllowOutboundAttachments, form.weixinConnectOutboundScope]);
  const importWorkDir = async (source: Pick<WorkDirSource, "id" | "cwd" | "projectId"> | null) => {
    clearImport();
    if (!source) return;
    const request = importRequest.current;
    if (source.cwd) {
      setImportPending(true);
      try {
        await invoke("weixin_connect_check_import_directory", {
          workDir: source.cwd,
          allowFrom: form.weixinConnectAllowFrom,
          allowOutboundAttachments: form.weixinConnectAllowOutboundAttachments && form.weixinConnectOutboundScope === "workspace",
        });
      } catch (error) {
        if (request === importRequest.current) setImportError({ project: !source.id, message: t(String(error)) });
        return;
      } finally {
        if (request === importRequest.current) setImportPending(false);
      }
      if (request !== importRequest.current) return;
    }
    setSelectedSessionId(source.id);
    onFormChange((current) => {
      if (current.weixinConnectWorkDir !== form.weixinConnectWorkDir
        || current.weixinConnectProjectId !== form.weixinConnectProjectId
        || current.weixinConnectAllowFrom !== form.weixinConnectAllowFrom
        || current.weixinConnectOutboundScope !== form.weixinConnectOutboundScope
        || current.weixinConnectAllowOutboundAttachments !== form.weixinConnectAllowOutboundAttachments) return current;
      return {
        ...current,
        weixinConnectWorkDir: source.cwd || current.weixinConnectWorkDir,
        weixinConnectProjectId: source.projectId ?? current.weixinConnectProjectId,
      };
    });
  };
  const gatewayPayload = useGatewayPayload(10_000);
  const [catalog, setCatalog] = useState<WeixinConnectCatalog | null>(null);
  const [catalogError, setCatalogError] = useState("");
  const [catalogLoading, setCatalogLoading] = useState(true);
  const [catalogRevision, setCatalogRevision] = useState(0);
  const [projects, setProjects] = useState<WeixinConnectProjects | null>(null);
  const [projectsError, setProjectsError] = useState("");
  const [projectsLoading, setProjectsLoading] = useState(false);
  const [projectsRevision, setProjectsRevision] = useState(0);
  const [importProjectsRequested, setImportProjectsRequested] = useState(false);
  const [resetPeerId, setResetPeerId] = useState("");
  const [resetPending, setResetPending] = useState(false);
  const [resetMessage, setResetMessage] = useState("");
  // 加加跑在远程控制里：没开时微信里的加加不可用，这里提示一下（null = 还没读到）。
  const [remoteControlStatus, setRemoteControlStatus] = useState<RemoteControlStatus | null>(null);
  const remoteControlRunning = remoteControlStatus?.running ?? null;
  const [focusPending, setFocusPending] = useState(false);
  const [focusError, setFocusError] = useState("");
  const [qrLoading, setQrLoading] = useState(false);
  const [qrDismissed, setQrDismissed] = useState(false);
  useEffect(() => {
    setQrDismissed(false);
    setQrLoading(false);
  }, [qr?.qrContent, qr?.qrStatus]);
  const triggerQrLogin = () => {
    if (qrLoading) return;
    setQrLoading(true);
    setQrDismissed(false);
    void Promise.resolve(onQrLogin()).finally(() => {
      window.setTimeout(() => setQrLoading(false), 600);
    });
  };

  useEffect(() => {
    let disposed = false;
    remoteControlRequest("status")
      .then((value) => { if (!disposed) setRemoteControlStatus(value); })
      .catch((error) => { if (!disposed) setFocusError(String(error)); });
    return () => {
      disposed = true;
    };
  }, []);

  const toggleFocus = async () => {
    if (!remoteControlStatus) return;
    setFocusPending(true);
    setFocusError("");
    try {
      setRemoteControlStatus(await remoteControlRequest("setWeixinFocus", { enabled: !remoteControlStatus.weixinFocusEnabled }));
    } catch (error) {
      setFocusError(String(error));
    } finally {
      setFocusPending(false);
    }
  };

  useEffect(() => {
    let disposed = false;
    let inFlight = false;
    const refresh = async () => {
      if (inFlight) return;
      inFlight = true;
      setCatalogLoading(true);
      try {
        const result = await invoke<WeixinConnectCatalog>("weixin_connect_catalog");
        if (disposed) return;
        if (result.status === "failed" || !Array.isArray(result.models)) {
          throw new Error(result.message || t("读取模型目录失败。"));
        }
        setCatalog(result);
        setCatalogError("");
      } catch (error) {
        // 只显示原因，不带「Error: 」前缀。
        if (!disposed) setCatalogError(error instanceof Error ? error.message : String(error));
      } finally {
        inFlight = false;
        if (!disposed) setCatalogLoading(false);
      }
    };
    void refresh();
    return () => {
      disposed = true;
    };
  }, [catalogRevision]);

  const projectCodexPath = form.weixinConnectCodexPath.trim();
  const shouldLoadProjects = importProjectsRequested || projectsRevision > 0 || Boolean(form.weixinConnectProjectId);
  useEffect(() => {
    let disposed = false;
    let inFlight = false;
    setProjects(null);
    setProjectsError("");
    if (!shouldLoadProjects) {
      setProjectsLoading(false);
      return;
    }
    const refresh = async () => {
      if (inFlight) return;
      inFlight = true;
      setProjectsLoading(true);
      try {
        const result = await invoke<WeixinConnectProjects>("weixin_connect_projects", {
          codexPath: projectCodexPath,
          workDir: "",
        });
        if (disposed) return;
        if (!Array.isArray(result.projects)) throw new Error(t("读取项目列表失败。"));
        setProjects(result);
        setProjectsError("");
      } catch (error) {
        if (!disposed) setProjectsError(String(error));
      } finally {
        inFlight = false;
        if (!disposed) setProjectsLoading(false);
      }
    };
    // 输入 CLI 路径时稍等，避免每个按键都启动一次项目查询。
    const initialTimer = window.setTimeout(() => void refresh(), 350);
    return () => {
      disposed = true;
      window.clearTimeout(initialTimer);
    };
  }, [projectCodexPath, projectsRevision, shouldLoadProjects]);

  const models = catalog?.models ?? [];
  const inheritedModel = catalog?.model || catalog?.default_model || "";
  const effectiveModel = form.weixinConnectModel || inheritedModel;
  const reasoningEfforts = Array.from(new Set(
    (catalog?.modelMetadata?.[effectiveModel]?.supportedReasoningEfforts ?? [])
      .map((entry) => entry.reasoningEffort)
      .filter(Boolean),
  ));
  const modelUnavailable = Boolean(catalog && !catalogError && form.weixinConnectModel
    && !models.includes(form.weixinConnectModel));
  const reasoningUnavailable = Boolean(catalog && !catalogError && form.weixinConnectReasoningEffort
    && !reasoningEfforts.includes(form.weixinConnectReasoningEffort));
  const projectOptions = projects?.projects ?? [];
  const projectUnavailable = Boolean(projects && !projectsError && form.weixinConnectProjectId
    && !projectOptions.some((project) => project.id === form.weixinConnectProjectId));
  const workDirOptions = useMemo(
    () => Array.from(new Set(sessions.map((session) => session.cwd.trim()).filter(Boolean))).sort(),
    [sessions],
  );
  const runtimeState = status?.state ?? "stopped";
  const running = ["starting", "running", "retrying"].includes(runtimeState);
  const stopping = runtimeState === "stopping";
  const runtimeLabel = {
    starting: t("正在启动"),
    running: t("运行中"),
    retrying: t("正在重试"),
    stopping: t("正在停止"),
    error: t("异常"),
    stopped: t("已停止"),
  }[runtimeState] ?? statusLabel(runtimeState);

  const { CxBadge, CxCard, CxRow, CxSection, CxStatusIcon } = AgentCx;
  const statusTone = runtimeState === "running" ? "ok" : runtimeState === "error" ? "danger" : running ? "warn" : "off";
  const accountLabel = status?.accountId || form.weixinConnectAccountId || t("未登录");
  const loggedIn = Boolean(form.weixinConnectToken);
  const allFiles = form.weixinConnectOutboundScope === "all";
  const outboundBlocked = !form.weixinConnectAllowOutboundAttachments && (
    !form.weixinConnectAllowFrom.split(",").some((peer) => peer.trim())
    || form.weixinConnectAllowFrom.split(",").some((peer) => peer.trim() === "*")
    || (!allFiles && !form.weixinConnectWorkDir.trim())
  );
  const resetSession = async () => {
    setResetPending(true);
    setResetMessage("");
    try {
      await invoke("weixin_connect_reset_session", { peerId: resetPeerId.trim(), accountId: form.weixinConnectAccountId.trim() });
      setResetMessage(t("已保存重置请求，下一条消息开启新会话，原历史保留。"));
    } catch (error) {
      setResetMessage(String(error));
    } finally {
      setResetPending(false);
    }
  };

  return (
    <div className="weixin-connect-page sectioned-page cx-page">
      {/* 状态一行：没登录时唯一的主操作是扫码登录；登录后是启动 / 停止，重新登录收进三点菜单。 */}
      <CxCard className={`weixin-status-panel is-${runtimeState}`}>
        <div id="weixin-section-status">
          <CxRow
            badges={<CxBadge tone={statusTone === "ok" ? "ok" : statusTone === "danger" ? "danger" : statusTone === "warn" ? "warn" : "neutral"}>{runtimeLabel}</CxBadge>}
            detail={(
              <span className="weixin-status-detail">
                <span title={t(status?.message || "微信连接未启动。")}>{t(status?.message || "微信连接未启动。")}</span>
                <span title={accountLabel}>{t("账号")} <code>{accountLabel}</code></span>
                <span>{t("已处理消息")} <b>{status?.processedMessages ?? 0}</b></span>
                {(status?.failedMessages ?? 0) > 0 ? (
                  <span>{t("失败消息")} <b>{status?.failedMessages ?? 0}</b></span>
                ) : null}
                <span title={status?.lastPeerId || t("暂无")}>{t("最近联系人")} <code>{status?.lastPeerId || t("暂无")}</code></span>
              </span>
            )}
            icon={<CxStatusIcon tone={statusTone}><MessageCircle /></CxStatusIcon>}
            title={t("个人微信连接")}
          >
            <span className="weixin-autosave">{autoSave}</span>
            {!loggedIn ? (
              <button className="cx-primary" disabled={qrLoading} onClick={triggerQrLogin} type="button">
                {qrLoading ? <Loader2 className="animate-spin" /> : <ScanLine />}
                {qrLoading ? t("正在获取二维码…") : t("扫码登录")}
              </button>
            ) : running || stopping ? (
              <button className="cx-secondary" disabled={stopping} onClick={onStop} type="button">
                <PowerOff />
                {stopping ? t("正在停止") : t("停止")}
              </button>
            ) : (
              <button className="cx-primary" onClick={onStart} type="button">
                <Play />
                {t("启动")}
              </button>
            )}
            {loggedIn ? (
              <Menu>
                <MenuItem disabled={qrLoading} onClick={triggerQrLogin}>{t("重新登录")}</MenuItem>
              </Menu>
            ) : null}
          </CxRow>
          {(status?.recentFailures?.length ?? 0) > 0 ? (
            <details className="cx-set-disclosure">
              <summary>
                {t("最近失败记录")}
                <span className="cx-set-summary-hint">{tf("累计 {0} 条（仅保留脱敏原因，不含消息正文）", [status?.failedMessages ?? status?.recentFailures?.length ?? 0])}</span>
              </summary>
              {status?.recentFailures?.map((item, index) => (
                <CxRow
                  detail={item.reason}
                  key={`${item.failedAtMs}-${item.peerId}-${index}`}
                  title={item.peerId || t("未知联系人")}
                  tooltip={item.reason}
                >
                  <small>{new Date(item.failedAtMs).toLocaleTimeString()}</small>
                </CxRow>
              ))}
            </details>
          ) : null}
        </div>
      </CxCard>

      {qr && !qrDismissed && (qr.qrContent || qr.qrStatus === "expired" || qr.qrStatus === "error") ? (() => {
        const qrState = qr.qrStatus === "scaned" || qr.qrStatus === "expired" || qr.qrStatus === "error" ? qr.qrStatus : "wait";
        const qrTitle = qrState === "scaned"
          ? t("已扫码，请在手机上确认")
          : qrState === "expired"
            ? t("二维码已过期")
            : qrState === "error"
              ? t("扫码登录异常")
              : t("微信扫码登录");
        return (
          <CxSection
            aside={(
              <button
                aria-label={t("关闭扫码卡片")}
                className="mg-icon-button"
                onClick={() => setQrDismissed(true)}
                title={t("关闭")}
                type="button"
              >
                <X size={15} aria-hidden="true" />
              </button>
            )}
            title={qrTitle}
          >
            <CxCard className="weixin-qr-card">
              {qr.qrSvg ? (
                <div style={{ position: "relative", display: "inline-block" }}>
                  <div
                    className="weixin-qr-image"
                    style={qrState === "expired" || qrState === "error" ? { opacity: 0.25 } : undefined}
                  >
                    <img
                      alt={t("微信登录二维码")}
                      src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(qr.qrSvg)}`}
                    />
                  </div>
                  {qrState === "expired" || qrState === "error" ? (
                    <div
                      style={{
                        position: "absolute",
                        inset: 0,
                        display: "flex",
                        flexDirection: "column",
                        alignItems: "center",
                        justifyContent: "center",
                        gap: 8,
                        padding: 12,
                        textAlign: "center",
                        background: "hsl(var(--card) / 0.72)",
                        borderRadius: 8,
                      }}
                    >
                      <strong style={{ fontSize: 13 }}>{qrState === "expired" ? t("二维码已过期") : t("登录状态异常")}</strong>
                      <button className="cx-primary" disabled={qrLoading} onClick={triggerQrLogin} type="button">
                        <RefreshCw className={qrLoading ? "animate-spin" : undefined} />
                        {t("刷新二维码")}
                      </button>
                    </div>
                  ) : null}
                </div>
              ) : null}
              <div className="weixin-qr-side">
                {qrState === "error" ? (
                  <p role="alert">{qr.message || t("获取或检查登录状态失败，请刷新二维码重试。")}</p>
                ) : qrState === "expired" ? (
                  <p role="status">{t("当前登录二维码已过期，请刷新二维码后重新扫描。")}</p>
                ) : qrState === "scaned" ? (
                  <p role="status">{t("已在手机微信扫码，请在手机端点击确认登录。")}</p>
                ) : (
                  <p>{qr.qrSvg ? t("使用手机微信扫描左侧二维码完成登录，或打开下方登录链接。") : t("在手机微信中打开登录链接，或复制到可生成二维码的设备完成确认。")}</p>
                )}
                {qr.qrContent ? <div className="weixin-qr-content">{qr.qrContent}</div> : null}
                <div className="weixin-qr-actions">
                  {qrState === "expired" || qrState === "error" ? (
                    <button className="cx-primary" disabled={qrLoading} onClick={triggerQrLogin} type="button">
                      <RefreshCw className={qrLoading ? "animate-spin" : undefined} />
                      {t("刷新二维码")}
                    </button>
                  ) : (
                    <>
                      {qr.qrContent ? (
                        <>
                          <button className="cx-primary" onClick={() => onOpenQr(qr.qrContent)} type="button">
                            <ExternalLink />
                            {t("打开登录链接")}
                          </button>
                          <button className="cx-secondary" onClick={() => onCopyQr(qr.qrContent)} type="button">
                            <Copy />
                            {t("复制链接")}
                          </button>
                        </>
                      ) : null}
                      <button className="cx-secondary" disabled={qrLoading} onClick={triggerQrLogin} type="button">
                        <RefreshCw className={qrLoading ? "animate-spin" : undefined} />
                        {t("刷新二维码")}
                      </button>
                    </>
                  )}
                </div>
              </div>
            </CxCard>
          </CxSection>
        );
      })() : null}

      {/* 设置只留每天会碰的两节：对话（谁能用、在哪个目录、用哪个模型）和权限；改动即自动保存。
          扫码后自动填好的凭据、偶尔才用的项目归属与重置会话、连接参数都收进「高级」。 */}
      <CxSection id="weixin-section-session" title={t("对话")}>
        <CxCard className="weixin-settings-card">
          <SettingRow description={t("每个微信联系人会映射到独立的 Codex 会话。")} title={t("允许的微信用户 ID")}>
            <Input
              aria-label={t("允许的微信用户 ID")}
              onChange={(event) => onFormChange({ ...form, weixinConnectAllowFrom: event.target.value })}
              placeholder="user@im.wechat"
              value={form.weixinConnectAllowFrom}
            />
          </SettingRow>
          <SettingRow description={form.weixinConnectAllowOutboundAttachments && !allFiles
            ? t("附件回传需要指定工作目录。关闭回传后可恢复默认。")
            : t("留空时，直连新会话优先使用所选项目的目录，否则使用连接的默认目录。")} title={t("工作目录")}>
            <div className="weixin-path-row">
              <SearchablePathPicker
                onChange={(value) => {
                  clearImport();
                  onFormChange({ ...form, weixinConnectWorkDir: value });
                }}
                options={workDirOptions}
                placeholder={t("默认目录（可输入路径）")}
                value={form.weixinConnectWorkDir}
              />
              <button aria-label={t("选择工作目录")} className="cx-icon-button" onClick={() => {
                clearImport();
                onChooseWorkDir();
              }} title={t("选择工作目录")} type="button">
                <FolderOpen />
              </button>
              <button
                aria-label={t("恢复默认工作目录")}
                className="cx-icon-button"
                disabled={!form.weixinConnectWorkDir || (form.weixinConnectAllowOutboundAttachments && !allFiles)}
                onClick={() => {
                  clearImport();
                  onFormChange({ ...form, weixinConnectWorkDir: "" });
                }}
                title={t("恢复默认工作目录")}
                type="button"
              >
                <RotateCcw aria-hidden="true" />
              </button>
            </div>
          </SettingRow>
          <SettingRow title={t("从已有项目或会话带入")}>
            <div>
              <SearchableWorkDirSourcePicker
                key={form.weixinConnectWorkDir ? "custom" : "default"}
                onOpen={() => setImportProjectsRequested(true)}
                onSelect={importWorkDir}
                pending={importPending}
                projectNotice={projectsError ? t("项目列表不可用，仍可选择会话。") : !projects ? t("正在读取项目…") : ""}
                projects={projectOptions}
                selectedId={selectedSessionId}
                sessions={sessions}
              />
              {importError && !importError.project && <small className="is-error" role="alert">{importError.message}</small>}
            </div>
          </SettingRow>
          {/* 模型和推理强度并成一行：两个下拉并排，推理强度跟着模型走。 */}
          <SettingRow
            description={catalogError
              || (modelUnavailable ? t("当前模型已不在可用模型目录中，请重新选择。") : undefined)
              || (reasoningUnavailable ? t("当前模型不支持已选推理强度，请重新选择或继承。") : undefined)
              || (catalog && !models.length ? t("当前没有可用模型，请检查供应商配置。") : undefined)}
            title={t("模型")}
          >
            <div className="weixin-path-row weixin-model-row">
              <div aria-invalid={modelUnavailable || Boolean(catalogError)} className="weixin-select">
                <AppSelect
                  ariaLabel={t("模型")}
                  onChange={(next) => onFormChange({ ...form, weixinConnectModel: next })}
                  options={[
                    { value: "", label: inheritedModel ? tf("继承 Codex 默认模型（{0}）", [groupDisplayName(gatewayPayload, inheritedModel) ?? catalog?.modelMetadata?.[inheritedModel]?.displayName ?? inheritedModel]) : t("继承 Codex 默认模型") },
                    ...(form.weixinConnectModel && !models.includes(form.weixinConnectModel) ? [{
                      value: form.weixinConnectModel,
                      label: `${groupDisplayName(gatewayPayload, form.weixinConnectModel) ?? form.weixinConnectModel} (${modelUnavailable ? t("不可用") : t("当前值")})`,
                    }] : []),
                    ...models.map((model) => ({ value: model, label: groupDisplayName(gatewayPayload, model) ?? (catalog?.modelMetadata?.[model]?.displayName || model) })),
                  ]}
                  value={form.weixinConnectModel}
                />
              </div>
              <div aria-invalid={reasoningUnavailable} className="weixin-select weixin-effort-select">
                <AppSelect
                  ariaLabel={t("推理强度")}
                  onChange={(next) => onFormChange({ ...form, weixinConnectReasoningEffort: next })}
                  options={[
                    { value: "", label: t("继承推理强度") },
                    ...(form.weixinConnectReasoningEffort && !reasoningEfforts.includes(form.weixinConnectReasoningEffort) ? [{
                      value: form.weixinConnectReasoningEffort,
                      label: `${form.weixinConnectReasoningEffort} (${reasoningUnavailable ? t("不可用") : t("当前值")})`,
                    }] : []),
                    ...reasoningEfforts.map((effort) => ({ value: effort, label: effort })),
                  ]}
                  value={form.weixinConnectReasoningEffort}
                />
              </div>
              <button aria-label={t("刷新模型目录")} className="cx-icon-button" disabled={catalogLoading} onClick={() => setCatalogRevision((value) => value + 1)} title={t("刷新模型目录")} type="button">
                <RefreshCw className={catalogLoading ? "animate-spin" : ""} />
              </button>
            </div>
          </SettingRow>
        </CxCard>
      </CxSection>

      {/* 加加：没自己选过模式的联系人默认交给加加（远程控制没开时自动退回直连）；推送默认关。 */}
      <CxSection
        aside={remoteControlRunning === null ? null : (
          <CxBadge tone={remoteControlRunning ? "ok" : "neutral"}>{remoteControlRunning ? t("远程控制已开") : t("远程控制未开")}</CxBadge>
        )}
        id="weixin-section-jiajia"
        // 第一次看到「加加」不知道是什么：标题里带一句它是谁。
        title={t("加加（远程控制里的聊天助手）")}
      >
        <CxCard className="weixin-settings-card">
          <SettingRow
            description={remoteControlRunning === false
              ? t("加加需要先打开远程控制；没开时消息先按直连处理")
              : t("没单独选过的联系人用这个模式；在微信里发 /加加 或 /直连 可单独切换")}
            title={t("微信默认模式")}
          >
            <AppSelect
              ariaLabel={t("微信默认模式")}
              onChange={(next) => onFormChange({ ...form, weixinConnectDefaultMode: next })}
              options={[
                { value: "jiajia", label: t("加加") },
                { value: "direct", label: t("直连") },
              ]}
              value={form.weixinConnectDefaultMode}
            />
          </SettingRow>
          <SettingRow description={t("加加会主动推送审批卡片和提醒。专注期间仅同步当前会话，退出后恢复推送。")} title={t("推送到微信")}>
            <Switch
              label={t("推送到微信")}
              on={form.weixinConnectPushToWeixin}
              onToggle={() => onFormChange({ ...form, weixinConnectPushToWeixin: !form.weixinConnectPushToWeixin })}
            />
          </SettingRow>
        </CxCard>
      </CxSection>

      <CxSection id="weixin-section-account" title={t("权限")}>
        <CxCard className="weixin-settings-card">
          <SettingRow
            title={t("允许微信专注操作桌面会话")}
            description={focusError || t("远程控制关闭时，仅在此项开启后，已扫码绑定的微信用户仍可进入桌面会话、发消息和处理审批。不会开启网页访问。")}
          >
            <Switch
              label={t("允许微信专注操作桌面会话")}
              on={Boolean(remoteControlStatus?.weixinFocusEnabled)}
              disabled={focusPending || !remoteControlStatus}
              pending={focusPending}
              onToggle={() => void toggleFocus()}
            />
          </SettingRow>
          <SettingRow description={t("Codex 在工作目录里能做什么")} title={t("沙箱权限")}>
            <AppSelect
              ariaLabel={t("沙箱权限")}
              onChange={(next) => onFormChange({ ...form, weixinConnectSandbox: next })}
              options={[
                { value: "read-only", label: t("只读") },
                { value: "workspace-write", label: t("允许修改工作目录") },
                { value: "danger-full-access", label: t("完全访问") },
              ]}
              value={form.weixinConnectSandbox}
            />
          </SettingRow>
          <SettingRow
            description={outboundBlocked ? t("需指定微信用户 ID（不能是 *）。仅工作目录模式还需选择目录。") : t("允许从微信请求 AI 发送文件。电脑端主动添加的附件始终随会话同步。")}
            title={t("AI 附件回传")}
          >
            <Switch
              label={t("AI 附件回传")}
              on={form.weixinConnectAllowOutboundAttachments}
              disabled={outboundBlocked}
              onToggle={() => onFormChange({ ...form, weixinConnectAllowOutboundAttachments: !form.weixinConnectAllowOutboundAttachments })}
            />
          </SettingRow>
          <SettingRow title={t("回传范围")} description={allFiles
            ? t("允许 AI 向指定微信用户发送本机各目录的文件，敏感文件除外。")
            : t("AI 只能回传微信连接工作目录内的文件。")}>
            <AppSelect
              ariaLabel={t("回传范围")}
              value={form.weixinConnectOutboundScope}
              onChange={(next) => onFormChange({ ...form, weixinConnectOutboundScope: next })}
              options={[
                { value: "workspace", label: t("仅工作目录") },
                { value: "all", label: t("所有文件") },
              ]}
            />
          </SettingRow>
        </CxCard>
      </CxSection>

      <details className="weixin-advanced" id="weixin-section-cli">
        <summary>
          <span>{t("高级")}</span>
          <small>{t("新会话项目")} · {t("重置联系人会话")} · {t("登录凭据")} · {t("连接参数")}</small>
        </summary>
        <CxCard className="weixin-settings-card">
          <SettingRow
            description={importError?.project ? <small className="is-error" role="alert">{importError.message}</small>
              : projectsError || (projectUnavailable ? t("当前项目已不在项目列表中，请重新选择。") : t("新会话归到 Codex 里的哪个项目"))}
            title={t("新会话项目")}
          >
            <div aria-invalid={projectUnavailable || Boolean(projectsError)} className="weixin-path-row">
              <AppSelect
                ariaLabel={t("新会话项目")}
                onChange={(id) => {
                  const selected = projectOptions.find((project) => project.id === id);
                  void importWorkDir({
                    id: "", projectId: id,
                    cwd: selected?.roots?.find((root) => root.path.trim())?.path.trim() ?? "",
                  });
                }}
                options={[
                  { value: "", label: t("不归属项目") },
                  ...(form.weixinConnectProjectId && !projectOptions.some((project) => project.id === form.weixinConnectProjectId) ? [{
                    value: form.weixinConnectProjectId,
                    label: `${form.weixinConnectProjectId} (${projectUnavailable ? t("不可用") : t("当前值")})`,
                  }] : []),
                  ...projectOptions.map((project) => ({ value: project.id, label: project.name || project.id })),
                ]}
                value={form.weixinConnectProjectId}
              />
              <button aria-label={t("刷新项目")} className="cx-icon-button" disabled={projectsLoading} onClick={() => setProjectsRevision((value) => value + 1)} title={t("刷新项目")} type="button">
                <RefreshCw className={projectsLoading ? "animate-spin" : ""} />
              </button>
            </div>
          </SettingRow>
          <SettingRow description={resetMessage || t("重置该联系人会话，下一条消息生效并保留原历史")} title={t("重置联系人会话")}>
            <div className="weixin-path-row">
              <Input aria-label={t("需要重置的联系人 ID")} placeholder={status?.lastPeerId || t("联系人 ID")} value={resetPeerId} onChange={(event) => setResetPeerId(event.target.value)} />
              <button aria-label={t("重置该联系人会话")} className="cx-secondary" disabled={resetPending || !resetPeerId.trim()} onClick={() => void resetSession()} title={t("重置该联系人会话，下一条消息生效并保留原历史")} type="button">
                <RefreshCw className={resetPending ? "animate-spin" : ""} />
                {t("重置")}
              </button>
            </div>
          </SettingRow>
          <SettingRow description={t("扫码后自动保存，也可粘贴已有 Bearer token")} title={t("登录凭据")}>
            <Input
              aria-label={t("登录凭据")}
              autoComplete="off"
              onChange={(event) => onFormChange({ ...form, weixinConnectToken: event.target.value })}
              placeholder={t("扫码后自动保存，也可粘贴已有 Bearer token")}
              type="password"
              value={form.weixinConnectToken}
            />
          </SettingRow>
          <SettingRow title={t("iLink API 地址")}>
            <Input
              aria-label={t("iLink API 地址")}
              onChange={(event) => onFormChange({ ...form, weixinConnectBaseUrl: event.target.value })}
              value={form.weixinConnectBaseUrl}
            />
          </SettingRow>
          <SettingRow description={t("扫码后自动填写")} title={t("账号标识")}>
            <Input
              aria-label={t("账号标识")}
              onChange={(event) => onFormChange({ ...form, weixinConnectAccountId: event.target.value })}
              placeholder={t("扫码后自动填写")}
              value={form.weixinConnectAccountId}
            />
          </SettingRow>
          <SettingRow description={t("仅在网关要求时填写")} title={t("SKRouteTag")}>
            <Input
              aria-label={t("SKRouteTag")}
              onChange={(event) => onFormChange({ ...form, weixinConnectRouteTag: event.target.value })}
              placeholder={t("仅在网关要求时填写")}
              value={form.weixinConnectRouteTag}
            />
          </SettingRow>
          <SettingRow description={t("留空时从 PATH 查找 codex")} title={t("Codex CLI 路径")}>
            <div className="weixin-path-row weixin-cli-path-row">
              <Input
                aria-label={t("Codex CLI 路径")}
                onChange={(event) => onFormChange({ ...form, weixinConnectCodexPath: event.target.value })}
                placeholder={t("留空时从 PATH 查找 codex")}
                value={form.weixinConnectCodexPath}
              />
              <button aria-label={t("选择 Codex CLI")} className="cx-icon-button" onClick={onChooseCodexPath} title={t("选择 Codex CLI")} type="button">
                <FolderOpen />
              </button>
              <Menu>
                <MenuItem onClick={onUseDesktopCodexCli}>{t("使用桌面版内置 CLI")}</MenuItem>
              </Menu>
            </div>
          </SettingRow>
        </CxCard>
      </details>
    </div>
  );
}
