/** 页面结构、尺寸参考 cc-switch v7 (MIT), Jason Young / farion1231。
 * https://github.com/farion1231/cc-switch — Codex 写入使用本仓库的原有后端。
 */
import { useEffect, useLayoutEffect, useMemo, useRef, useState, type ButtonHTMLAttributes, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { CloudDownload, Eye, EyeOff, Globe, ImageIcon, LoaderCircle, MoreHorizontal, Plus, RefreshCw, Server, TriangleAlert, Upload, X } from "lucide-react";
import { t, tf } from "./i18n";
import { CxBadge, CxBanner, CxCard, CxEmpty, CxLoading, CxRow, CxSearch, CxSection, CxStatusIcon, CxToolbar } from "./cx-layout";
import { AppSelect } from "./AppSelect";
import { errorText } from "./lib/utils";
import { matchesManagementQuery } from "./management-model";
import { TopbarActions } from "./TopbarActions";
import { AgentGlyph } from "./hub-shared";
import { AgentColumnScroll, useAgentColumns } from "./AgentColumnSettings";
import { editedEnabledState, mcpOn, mcpPresent, mergeMcpRows, type AgentMcpConfig, type McpAgentId, type McpRow, type McpSaveOptions } from "./agent-mcp-model";
import type { ManagementAgent } from "./agent-columns";
import type { SkillInstallers } from "./SkillInstaller";
import { DEEPSEEK_SERVER_ID, deepseekBodies, deepseekCapabilities, isDeepseekRow, type DeepseekToolsStatus } from "./deepseek-tools-model";
import { IMAGE_RATIO_PRESETS, IMAGE_SERVER_ID, IMAGE_SIZE_PRESETS, imageBodies, imageMcpAgents, isImageMcpAgent, isImageRow, type ImageExtraParam, type ImageMcpAgent, type ImageMcpStatus } from "./image-mcp-model";
import { skillAgentLabel } from "./skill-agent-batch";
import { Switch } from "./gateway-ui";
import { maskAccountName } from "./gateway-model";
import { onTabListKeyDown } from "./tablist-keys";
import "./ManagementPages.css";

type Result = { status: string; message: string };
type Notify = (title: string, message: string, status?: "ok" | "failed" | "pending" | "notFound" | "unsupported" | "notApplicable") => Promise<void>;
type ContextEntry = { kind: "mcp" | "skill" | "plugin"; id: string; title: string; tomlBody: string; enabled: boolean };
const succeeded = (result: Result) => result.status === "ok";

/** 弹窗底部的按钮：`primary` 是主操作，`danger` 是删除这类不可逆操作（红色，不用品牌色）。 */
export function Action({ children, onClick, disabled, primary = false, danger = false, title }: { children: ReactNode; onClick: () => void; disabled?: boolean; primary?: boolean; danger?: boolean; title?: string }) {
  return <button type="button" className={danger ? "cx-secondary mg-danger-button" : primary ? "cx-primary" : "cx-secondary"} onClick={onClick} disabled={disabled} title={title}>{children}</button>;
}
/**
 * 管理页（会话、MCP、Skills）共用的按钮：默认 `cx-secondary`，`primary` 是 `cx-primary`；
 * `className` 整体替换样式；`danger` 加上删除这类操作的红色样式。
 */
export function PageButton({ children, primary, danger, className, ...props }: ButtonHTMLAttributes<HTMLButtonElement> & { primary?: boolean; danger?: boolean }) {
  const base = className ?? (primary ? "cx-primary" : "cx-secondary");
  return <button type="button" className={danger ? `${base} mg-danger-button` : base} {...props}>{children}</button>;
}
/** 抽屉里的小搜索框（页面顶部的搜索用 CxToolbar）；有内容时带清除按钮。 */
export function SearchBox({ value, onChange, placeholder }: { value: string; onChange: (value: string) => void; placeholder: string }) {
  return <CxSearch className="mg-search" onQuery={onChange} placeholder={placeholder} query={value} />;
}
function IconAction({ children, onClick, label, disabled }: { children: ReactNode; onClick: () => void; label: string; disabled?: boolean }) {
  return <button type="button" className="mg-icon-button" onClick={onClick} aria-label={label} title={label} disabled={disabled}>{children}</button>;
}
/**
 * 页面标题已经由外壳顶栏的面包屑显示，这里不再画第二条标题栏；
 * `icon`、`title` 保留给调用方表明页面身份，实际只把 `actions` 送进顶栏。
 */
export function PageHeader({ actions }: { icon?: ReactNode; title?: string; actions?: ReactNode }) {
  return <TopbarActions>{actions}</TopbarActions>;
}
export function Menu({ label = t("更多操作"), showLabel = false, children }: { label?: string; showLabel?: boolean; children: ReactNode }) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const pendingFocusRef = useRef<"first" | "last" | null>(null);
  // 菜单挂到 body 上、按按钮位置定位：放在 overflow: hidden 的卡片里（供应商行、连接方式）也不会被裁掉。
  const [position, setPosition] = useState<{ top: number; right: number; up: boolean } | null>(null);
  const getMenuItems = () =>
    [...(menuRef.current?.querySelectorAll<HTMLElement>('[role="menuitem"]:not(:disabled), [role="menuitemradio"]:not(:disabled)') ?? [])];
  const place = () => {
    const box = ref.current?.getBoundingClientRect();
    if (!box) return;
    const up = window.innerHeight - box.bottom < 260 && box.top > window.innerHeight - box.bottom;
    setPosition({ top: up ? box.top - 4 : box.bottom + 4, right: Math.max(8, window.innerWidth - box.right), up });
  };
  // 绘制前先定好位：没有内联坐标时菜单按 .mg-menu 的 absolute right:0 top:34px 落在窗口右上角，会闪一帧。
  useLayoutEffect(() => {
    if (open) place();
  }, [open]);
  useEffect(() => {
    if (!open) return;
    const items = getMenuItems();
    const target = pendingFocusRef.current === "last" ? items.at(-1) : items[0];
    pendingFocusRef.current = null;
    target?.focus();
    const close = (e: MouseEvent) => {
      const targetNode = e.target as Node;
      if (!ref.current?.contains(targetNode) && !menuRef.current?.contains(targetNode)) setOpen(false);
    };
    const escape = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        setOpen(false);
        triggerRef.current?.focus();
      }
    };
    const reposition = () => place();
    document.addEventListener("mousedown", close); document.addEventListener("keydown", escape);
    window.addEventListener("resize", reposition); document.addEventListener("scroll", reposition, true);
    return () => {
      document.removeEventListener("mousedown", close); document.removeEventListener("keydown", escape);
      window.removeEventListener("resize", reposition); document.removeEventListener("scroll", reposition, true);
    };
  }, [open]);
  const handleMenuKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    const items = getMenuItems();
    if (!items.length) return;
    const currentIndex = items.indexOf(document.activeElement as HTMLElement);
    if (event.key === "ArrowDown") {
      event.preventDefault();
      items[(currentIndex + 1 + items.length) % items.length]?.focus();
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      items[(currentIndex - 1 + items.length) % items.length]?.focus();
    } else if (event.key === "Home") {
      event.preventDefault();
      items[0]?.focus();
    } else if (event.key === "End") {
      event.preventDefault();
      items[items.length - 1]?.focus();
    } else if (event.key === "Tab") {
      setOpen(false);
    }
  };
  const menu = open ? (
    <div
      className="mg-menu mg-menu-floating"
      onClick={(event) => {
        // 仅点击有效菜单项时关闭；点分组标签或禁用项不意外关闭菜单。
        if ((event.target as HTMLElement | null)?.closest('[role="menuitem"]:not(:disabled), [role="menuitemradio"]:not(:disabled)')) {
          setOpen(false);
        }
      }}
      onKeyDown={handleMenuKeyDown}
      ref={menuRef}
      role="menu"
      style={position ? { position: "fixed", top: position.top, right: position.right, transform: position.up ? "translateY(-100%)" : undefined } : undefined}
    >
      {children}
    </div>
  ) : null;
  // 单独渲染组件（测试）时没有 document：退回原地渲染。
  const portal = typeof document !== "undefined" && document.body && typeof createPortal === "function";
  return <div className="mg-menu-wrap" ref={ref}><button ref={triggerRef} type="button" className={showLabel ? "cx-secondary" : "mg-icon-button"} aria-label={label} title={label} aria-expanded={open} aria-haspopup="menu" onClick={(event) => { event.stopPropagation(); pendingFocusRef.current = "first"; setOpen(!open); }} onKeyDown={(event) => {
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      pendingFocusRef.current = event.key === "ArrowUp" ? "last" : "first";
      setOpen(true);
    }
  }}>{showLabel ? label : null}<MoreHorizontal size={showLabel ? 14 : 17} /></button>{menu && portal ? createPortal(<div className="shell-portal">{menu}</div>, document.body) : menu}</div>;
}
/** 菜单项；传了 `checked` 就是单选项（例如 Skill 的分组），选中的项右侧打勾。 */
export function MenuItem({ children, onClick, disabled, danger, checked, title }: { children: ReactNode; onClick: () => void; disabled?: boolean; danger?: boolean; checked?: boolean; title?: string }) {
  return <button type="button" role={checked === undefined ? "menuitem" : "menuitemradio"} aria-checked={checked} className={danger ? "mg-danger" : ""} disabled={disabled} onClick={onClick} title={title}>{children}</button>;
}
/** 菜单里的分组分隔线。 */
export function MenuSeparator() {
  return <div className="mg-menu-sep" role="separator" />;
}
/** 默认从右侧滑出；`modal` 改成居中弹窗：`confirm` 是确认框宽度，`form` 是表单宽度，`workspace` 是带侧栏的大弹窗。 */
export function ManagementDrawer({ title, onClose, children, footer, modal, dismissOnBackdrop = true, closeDisabled = false }: { title: string; onClose: () => void; children: ReactNode; footer?: ReactNode; modal?: "confirm" | "form" | "workspace"; dismissOnBackdrop?: boolean; closeDisabled?: boolean }) {
  const ref = useRef<HTMLElement>(null);
  const closeRef = useRef(onClose); closeRef.current = onClose;
  const closeDisabledRef = useRef(closeDisabled); closeDisabledRef.current = closeDisabled;
  useEffect(() => {
    const previous = document.activeElement as HTMLElement | null;
    const root = ref.current;
    const initial = root?.querySelector<HTMLElement>("[data-autofocus]:not(:disabled)")
      ?? root?.querySelector<HTMLElement>("button:not(:disabled), input:not(:disabled), textarea:not(:disabled), select:not(:disabled), summary, a[href]");
    initial?.focus({ preventScroll: true });
    const keyboard = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.isComposing || e.keyCode === 229) return;
      // 多层抽屉只让最上层处理 Escape/Tab，保留下层页面的状态。
      const layers = document.querySelectorAll(".mg-drawer-backdrop");
      if (layers.item(layers.length - 1) !== root?.parentElement) return;
      if (e.key === "Escape") {
        e.preventDefault();
        if (!closeDisabledRef.current) closeRef.current();
      }
      if (e.key !== "Tab" || !root) return;
      const nodes = [...root.querySelectorAll<HTMLElement>('button:not(:disabled), input:not(:disabled), textarea:not(:disabled), select:not(:disabled), summary, a[href], [tabindex="0"]')];
      const first = nodes[0]; const last = nodes.at(-1);
      if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last?.focus(); }
      else if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); first?.focus(); }
    };
    document.addEventListener("keydown", keyboard);
    return () => { document.removeEventListener("keydown", keyboard); previous?.focus({ preventScroll: true }); };
  }, []);
  return <div className={"mg-drawer-backdrop" + (modal ? " mg-modal-backdrop" : "")} onMouseDown={(e) => { if (dismissOnBackdrop && !closeDisabled && e.target === e.currentTarget) onClose(); }}><section className={"mg-drawer" + (modal ? ` mg-modal mg-modal-${modal}` : "")} role="dialog" aria-modal="true" aria-label={title} ref={ref}><header><h2>{title}</h2><IconAction disabled={closeDisabled} label={t("关闭窗口")} onClick={onClose}><X size={18} /></IconAction></header><div className="mg-drawer-body">{children}</div>{footer && <footer>{footer}</footer>}</section></div>;
}
const agentLabel = (agent: string) => skillAgentLabel(agent);
/** 行内的一个 Agent 开关胶囊：图标 + 名字，开了是实心。悬停显示它的配置文件位置。 */
export function AgentToggle({ name, enabled, disabled, onToggle, agent, title, hint, statusUnknown, pending }: { name: string; enabled: boolean; disabled?: boolean; onToggle: () => void; agent: string; title?: string; hint?: string; statusUnknown?: boolean; pending?: boolean }) {
  return <button className="cx-agent-toggle" type="button" aria-pressed={statusUnknown ? undefined : enabled} aria-busy={pending || undefined}
    aria-label={tf("{0} · {1}：{2}", [name, agentLabel(agent), statusUnknown ? t("状态未知") : enabled ? t("已启用") : t("已停用")])}
    title={hint ? tf("{0}：{1}", [agentLabel(agent), hint]) : title ? `${agentLabel(agent)} · ${title}` : agentLabel(agent)}
    disabled={disabled || pending} onClick={(event) => { event.stopPropagation(); onToggle(); }}>
    {pending ? <LoaderCircle size={13} className="animate-spin" aria-hidden="true" /> : <AgentGlyph agent={agent} />}
    <span>{agentLabel(agent)}</span>
  </button>;
}
async function copyValue(text: string, notify: Notify) {
  try { await navigator.clipboard.writeText(text); await notify(t("复制"), t("已复制。"), "ok"); }
  catch (e) { await notify(t("复制失败"), String(e), "failed"); }
}
async function copyMcpDeepLink(row: McpRow, notify: Notify) {
  try {
    const enabledAgents = mcpPresent(row).filter(agent => mcpOn(row, agent));
    if (!enabledAgents.length || enabledAgents.some(id => !["codex", "claude", "grok"].includes(id))) {
      throw new Error(t("一键导入仅支持已启用的 Codex、Claude Code 和 Grok。请改用复制配置。"));
    }
    const bodies = new Set(enabledAgents.map(id => row.byAgent[id]!.tomlBody));
    if (bodies.size !== 1) throw new Error(t("各 Agent 的同名配置不同，无法合并为一条链接。"));
    const res = await invoke<{ status: string; url?: string; message?: string }>("resource_import_request", {
      action: "buildMcpLink",
      payload: { id: row.id, tomlBody: row.byAgent[enabledAgents[0]]!.tomlBody, agents: enabledAgents },
    });
    if (res.status !== "ok" || !res.url) throw new Error(res.message || t("生成导入链接失败"));
    await navigator.clipboard.writeText(res.url);
    await notify(t("一键导入链接"), t("MCP 一键导入链接已复制。"), "ok");
  } catch (e) {
    await notify(t("复制失败"), String(e), "failed");
  }
}

type McpEditorResult = {
  id: string;
  body: string;
  path?: string;
  retrySyncContents?: string;
  state: "saved" | "failed" | "syncFailed";
};
type McpEditorState = { row?: McpRow; results?: Record<string, McpEditorResult> };

/** Codex 走公共配置；其它 Agent 由后端根据注册的配置路径转换格式并在写前备份。 */
export function McpPage({ imageSettingsRequested, onImageRequestHandled, entries, onSave, onDelete, onRefresh, onImport, notify, managementAgents, onManagementAgentsChange, connected: connectedAgents, installers, mcpImportRevision }: {
  mcpImportRevision?: number;
  imageSettingsRequested?: boolean; onImageRequestHandled?: () => void;
  entries: ContextEntry[]; onSave: (kind: "mcp" | "plugin", id: string, body: string, options?: McpSaveOptions) => Promise<boolean>;
  onDelete: (entry: ContextEntry) => Promise<boolean>; onRefresh: () => Promise<void>;
  onImport: (json: string) => Promise<boolean>; notify: Notify; connected: readonly string[];
  managementAgents: ManagementAgent[]; onManagementAgentsChange: (agents: ManagementAgent[]) => void; installers?: SkillInstallers;
}) {
  const [query, setQuery] = useState("");
  const [busy, setBusy] = useState(false); const lock = useRef(false);
  // 插件配置挪到了「Codex 插件」页的「本机配置」；这一页只管 MCP。
  const kind = "mcp" as const;
  const { columns: agents, button: agentSettings } = useAgentColumns("mcp", managementAgents, connectedAgents, busy, onManagementAgentsChange);
  const canImport = agents.includes("codex");
  // 本页的列偏好不改变读取范围：调整顺序无需重读，也能提示隐藏的同名服务器。
  const remoteAgents = useMemo(
    () => managementAgents.filter(agent => agent.id !== "codex" && agent.mcp).map(agent => agent.id),
    [managementAgents],
  );
  const [editor, setEditor] = useState<McpEditorState | null>(null);
  const [chooseTarget, setChooseTarget] = useState<McpRow | null>(null);
  const [copyTarget, setCopyTarget] = useState<{ row: McpRow; agent: McpAgentId } | null>(null);
  const [pauseClaude, setPauseClaude] = useState<McpRow | null>(null);
  const editServer = (row: McpRow) => {
    // 同名服务可能使用不同的地址和凭据，不能用第一份表体覆盖其他 Agent。
    if (mcpPresent(row).some(agent => row.byAgent[agent]!.tomlBody !== row.body)) setChooseTarget(row);
    else setEditor({ row });
  };
  const [importing, setImporting] = useState(false);
  const [deleteTarget, setDeleteTarget] = useState<McpRow | null>(null);
  const [agentConfigs, setAgentConfigs] = useState<Record<string, AgentMcpConfig>>({});
  // 各 Agent 配置读取中 / 读取失败的：读完之前不显示「还没有 MCP 服务器」，失败的在页面上给重试。
  const [agentsLoading, setAgentsLoading] = useState(true);
  const [agentErrors, setAgentErrors] = useState<Record<string, string>>({});
  const loadRequest = useRef(0);
  const loadAgents = async (targets: readonly string[] = remoteAgents) => {
    const request = ++loadRequest.current;
    if (!targets.length) {
      setAgentConfigs({});
      setAgentErrors({});
      setAgentsLoading(false);
      return;
    }
    setAgentsLoading(true);
    // 几个 Agent 的配置文件互不相干，并行读。
    const results = await Promise.all(targets.map(async (agent) => {
      try {
        const result = await invoke<Result & { config?: AgentMcpConfig }>("load_agent_mcp", { agent });
        return succeeded(result) && result.config ? { agent, config: result.config } : { agent, error: result.message };
      } catch (e) { return { agent, error: errorText(e) }; }
    }));
    if (request !== loadRequest.current) return;
    const next: Record<string, AgentMcpConfig> = {};
    const errors: Record<string, string> = {};
    for (const result of results) {
      if ("config" in result && result.config) next[result.agent] = result.config;
      else errors[result.agent] = result.error || t("读取失败");
    }
    setAgentConfigs(next);
    setAgentErrors(errors);
    setAgentsLoading(false);
  };
  useEffect(() => { void loadAgents(remoteAgents); }, [remoteAgents, mcpImportRevision]);
  const writable = agents.filter(id => id === "codex" || (!agentsLoading && remoteAgents.includes(id)
    && agentConfigs[id]?.configPath === managementAgents.find(agent => agent.id === id)?.mcp));
  const unavailable = (id: string) => !writable.includes(id) ? agentErrors[id] || (remoteAgents.includes(id)
    ? t("读取中…") : t("未适配此 Agent 的 MCP 配置")) : undefined;
  const failedAgents = remoteAgents.filter((agent) => agents.includes(agent) && agentErrors[agent]);
  const codexEntries = entries.filter((entry) => entry.kind === kind);
  const visibleCodexEntries = agents.includes("codex")
    ? codexEntries.map((entry) => ({ id: entry.id, tomlBody: entry.tomlBody, enabled: entry.enabled }))
    : [];
  const allRows = mergeMcpRows(visibleCodexEntries, Object.fromEntries(
    writable.filter(id => id !== "codex").map(id => [id, agentConfigs[id].entries]),
  ));
  // Codex++ 自带的 DeepSeek 工具、生图工具单独成一节（DeepSeek 的 Key 与能力在它自己的抽屉里设置），不混进通用列表。
  const rows = allRows.filter((row) => !isDeepseekRow(row)).filter((row) => !isImageRow(row));
  const deepseekRow: McpRow = allRows.find(isDeepseekRow) ?? { id: DEEPSEEK_SERVER_ID, body: "", byAgent: {} };
  const [deepseek, setDeepseek] = useState<DeepseekToolsStatus | null>(null);
  const [deepseekOpen, setDeepseekOpen] = useState(false);
  const deepseekBodiesKey = JSON.stringify(deepseekBodies(deepseekRow));
  useEffect(() => {
    let active = true;
    invoke<DeepseekToolsStatus>("deepseek_tools_request", { action: "status", bodies: JSON.parse(deepseekBodiesKey) })
      .then((status) => { if (active) setDeepseek(status); })
      .catch(() => { if (active) setDeepseek(null); });
    return () => { active = false; };
  }, [deepseekBodiesKey]);
  // 生图工具：默认不写进任何 Agent，用户在行里按 Agent 打开；点击整行可统一配置模型、尺寸、自定义参数与保存目录。
  const imageRow: McpRow = allRows.find(isImageRow) ?? { id: IMAGE_SERVER_ID, body: "", byAgent: {} };
  const [image, setImage] = useState<ImageMcpStatus | null>(null);
  const [imageOpen, setImageOpen] = useState(false);
  const [imageError, setImageError] = useState("");
  useEffect(() => {
    if (!imageSettingsRequested) return;
    setImageOpen(true);
    onImageRequestHandled?.();
  }, [imageSettingsRequested, onImageRequestHandled]);
  const imageBodiesKey = JSON.stringify(imageBodies(imageRow));
  useEffect(() => {
    let active = true;
    setImageError("");
    invoke<ImageMcpStatus>("image_mcp_request", { bodies: JSON.parse(imageBodiesKey) })
      .then((status) => { if (active) setImage(status); })
      .catch((error) => { if (active) { setImage(null); setImageError(String(error)); } });
    return () => { active = false; };
  }, [imageBodiesKey]);
  useEffect(() => {
    if (!imageOpen || !imageError) return;
    setImageOpen(false);
    void notify(t("生图设置"), imageError, "failed");
  }, [imageOpen, imageError, notify]);
  // 同名服务器在各 Agent 下的命令、地址可能不同，搜索时只展示实际命中的那一份。
  const matches = new Map<string, McpAgentId>();
  const visible = rows.filter((row) => {
    if (!query.trim() || matchesManagementQuery([row.id, row.body], query)) return true;
    const source = mcpPresent(row).find((agent) =>
      matchesManagementQuery([row.id, agentLabel(agent), row.byAgent[agent]!.tomlBody], query));
    if (!source) return false;
    matches.set(row.id, source);
    return true;
  });
  const write = async (task: () => Promise<boolean>) => {
    if (lock.current) return false; lock.current = true; setBusy(true);
    try { return await task(); } catch (e) { await notify("MCP", String(e), "failed"); return false; } finally { lock.current = false; setBusy(false); }
  };
  /** body 为 null 表示移除。仅对当前可见且已成功读取的路径写入。 */
  const writeAgent = async (agent: McpAgentId, id: string, body: string | null, options?: McpSaveOptions): Promise<boolean> => {
    if (!writable.includes(agent)) throw new Error(unavailable(agent));
    if (agent === "codex") {
      if (body !== null) return onSave(kind, id, body, options);
      const entry = codexEntries.find((item) => item.id === id);
      return entry ? onDelete(entry) : true;
    }
    const result = await invoke<Result & { config?: AgentMcpConfig; backupPath?: string }>("save_agent_mcp", {
      agent, id, tomlBody: body, configPath: agentConfigs[agent].configPath,
      enabled: options?.enabled, toggleOnly: options?.toggleOnly, createOnly: options?.createOnly,
    });
    const config = result.config;
    if (config) setAgentConfigs((old) => ({ ...old, [agent]: config }));
    if (!succeeded(result)) { await notify("MCP", result.message, "failed"); return false; }
    return true;
  };
  const toggle = (row: McpRow, agent: McpAgentId) => {
    const entry = row.byAgent[agent];
    if (!entry) {
      setCopyTarget({ row, agent });
      return;
    }
    if (agent === "claude" && entry.enabled) {
      setPauseClaude(row);
      return;
    }
    void write(() => writeAgent(agent, row.id, entry.tomlBody, { enabled: !entry.enabled, toggleOnly: true }));
  };
  const saveEditor = (id: string, body: string, targets: McpAgentId[], newEnabled?: boolean) => write(async () => {
    if (!editor || !targets.length) return false;
    const edited = editedEnabledState(editor.row?.body, body);
    const initialEnabled = newEnabled ?? edited ?? true;
    if (!editor.row && !initialEnabled && targets.includes("claude")) {
      await notify("Claude Code", t("跳过停用项，保留本机配置"), "unsupported");
      targets = targets.filter(agent => agent !== "claude");
      if (!targets.length) return false;
    }
    // 只复用这个弹窗中、同一目标和同一份草稿的写入结果。改过内容仍须走同名检查。
    const targetPath = (agent: McpAgentId) => managementAgents.find(item => item.id === agent)?.mcp;
    const previousResult = (agent: McpAgentId) => {
      const result = editor.results?.[agent];
      if (result?.id === id && result.body === body && result.path === targetPath(agent)) return result;
    };
    if (!editor.row) {
      const existing = allRows.find(row => row.id === id);
      for (const agent of targets) {
        const prior = previousResult(agent);
        if (existing?.byAgent[agent] && (!prior || prior.state === "failed")) {
          throw new Error(t("目标 Agent 已有同名服务器，请从列表中编辑。"));
        }
      }
    }
    for (const agent of targets) {
      const prior = previousResult(agent);
      if (prior?.state === "saved") continue;
      // 新建时各目标都遵循表体的启停设置。编辑已有服务器时保留各自的开关（#3115）。
      const previous = editor.row?.byAgent[agent];
      const enabled = !editor.row
        ? initialEnabled
        : agent === "codex" && edited !== undefined ? edited : previous?.enabled ?? true;
      const result: McpEditorResult = prior ? { ...prior } : { id, body, path: targetPath(agent), state: "failed" };
      try {
        const saved = await writeAgent(agent, id, body, {
          enabled,
          createOnly: !editor.row,
          retrySyncContents: prior?.retrySyncContents,
          onSyncFailed: (contents) => {
            result.state = "syncFailed";
            result.retrySyncContents = contents;
          },
        });
        if (!saved) return false;
        result.state = "saved";
      } finally {
        setEditor(current => current && { ...current, results: { ...current.results, [agent]: result } });
      }
    }
    setEditor(null);
    return true;
  });
  const toggleDeepseek = (agent: McpAgentId) => {
    if (!deepseek) return;
    const on = mcpOn(deepseekRow, agent);
    // 还没有 Key 时先去填 Key：写进去的条目调用必定失败。
    if (!on && !deepseek.config.configured) { setDeepseekOpen(true); return; }
    void write(async () => {
      // 打开时总用最新的表体，顺带修好挪过位置的启动路径。
      if (agent === "codex") return writeAgent("codex", DEEPSEEK_SERVER_ID, deepseek.tomlBody, { enabled: !on });
      return writeAgent(agent, DEEPSEEK_SERVER_ID, on ? null : deepseek.tomlBody, { enabled: true });
    });
  };
  /** 应用挪了位置后，把各 Agent 里的条目改成当前程序；启停状态不变。 */
  const updateDeepseekEntries = () => void write(async () => {
    if (!deepseek) return false;
    for (const agent of deepseek.staleAgents) {
      const entry = deepseekRow.byAgent[agent];
      if (!entry || !agents.includes(agent)) continue;
      if (!(await writeAgent(agent, DEEPSEEK_SERVER_ID, deepseek.tomlBody, { enabled: entry.enabled }))) return false;
    }
    return true;
  });
  // 原生生图只改网关开关，绝不向 Codex 写 generate_image MCP。
  const toggleCodexImage = () => void write(async () => {
    if (!image) return false;
    setImage(await invoke<ImageMcpStatus>("image_mcp_request", {
      action: "save", bodies: JSON.parse(imageBodiesKey), codexEnabled: image.codexEnabled === false,
    }));
    return true;
  });
  const toggleImage = (agent: ImageMcpAgent) => {
    const body = image?.tomlBodies[agent];
    if (!body) return;
    const on = mcpOn(imageRow, agent) && image?.agentModels?.[agent] !== "off";
    // 打开时总用最新的表体，顺带修好挪过位置的启动路径；关掉就是从这个 Agent 的配置里移除。
    void write(async () => {
      const saved = await writeAgent(agent, IMAGE_SERVER_ID, on ? null : body, { enabled: true });
      if (saved && !on && image?.agentModels?.[agent] === "off") {
        setImage(await invoke<ImageMcpStatus>("image_mcp_request", {
          action: "save", bodies: { ...JSON.parse(imageBodiesKey), [agent]: body }, agentModels: { [agent]: "" },
        }));
      }
      if (saved && !on) await notify(t("生图工具"), image?.gatewayReady ? tf("已接入 {0}，新开会话后可用。", [agentLabel(agent)]) : t("已接入。生图要经过 Codex++ 本地服务：请在「Agent 接入」里为任一 Agent 打开本地服务模式。"), "ok");
      return saved;
    });
  };
  const updateImageEntries = () => void write(async () => {
    if (!image) return false;
    for (const agent of image.staleAgents) {
      const entry = imageRow.byAgent[agent];
      const body = image.tomlBodies[agent];
      if (!entry || !body || !agents.includes(agent)) continue;
      if (!(await writeAgent(agent, IMAGE_SERVER_ID, body, { enabled: true }))) return false;
    }
    return true;
  });
  const imageAgents = imageMcpAgents(writable);
  const imageVisible = kind === "mcp" && Boolean(image) && (agents.includes("codex") || imageAgents.length > 0) && matchesManagementQuery([IMAGE_SERVER_ID, "image", t("生图工具"), t("生成图片"), ...(image?.imageModels ?? [])], query);
  const renderImageRow = (status: ImageMcpStatus) => {
    const on = imageAgents.filter((agent) => mcpOn(imageRow, agent) && status.agentModels?.[agent] !== "off");
    const nativeOn = agents.includes("codex") && status.codexEnabled !== false;
    const stale = status.staleAgents.filter((agent) => imageAgents.includes(agent));
    const models = status.imageModels.length
      ? tf("可用模型：{0}", [status.imageModels.join(" · ")])
      : t("本地服务里还没有生图模型：给供应商加上生图模型，或登录 ChatGPT 账号");
    return <CxRow
      icon={<CxStatusIcon tone={nativeOn || on.length ? "ok" : "off"}><ImageIcon size={16} /></CxStatusIcon>}
      title={t("生图工具")}
      badges={<>{!status.gatewayReady ? <CxBadge tone="warn" title={t("生图要经过 Codex++ 本地服务：请在「Agent 接入」里为任一 Agent 打开本地服务模式")}>{t("本地服务未开启")}</CxBadge> : null}{stale.length ? <CxBadge tone="warn" title={t("Codex++ 的位置变了，这些 Agent 里的启动路径需要更新")}>{t("需更新")}</CxBadge> : null}</>}
      detail={[t("Codex 使用原生生图，其他 Agent 通过 MCP 调用"), models, ...(status.config?.defaultSize ? [tf("默认尺寸 {0}", [status.config.defaultSize])] : []), ...(status.config?.defaultAspectRatio ? [tf("比例 {0}", [status.config.defaultAspectRatio])] : []), tf("图片默认保存到 {0}", [status.outputDir])].join(" · ")}
      onClick={busy ? undefined : () => setImageOpen(true)}
    >
      <div className="cx-agent-toggles" role="group" aria-label={t("启用到 Agent")}>
        {agents.map((agent) => {
          if (agent === "codex") return <AgentToggle key={agent} agent="codex" name={t("生图工具")} enabled={nativeOn} disabled={busy} onToggle={toggleCodexImage} hint={t("仅控制经本地服务转发的 Codex 原生生图")} />;
          if (!isImageMcpAgent(agent) || !writable.includes(agent)) return <span key={agent} className="cx-agent-toggle mg-agent-unavailable" title={unavailable(agent) ?? t("不支持")}><AgentGlyph agent={agent}/><span>{agentLabel(agent)}</span></span>;
          return <AgentToggle agent={agent} disabled={busy || !status.tomlBodies[agent]} enabled={on.includes(agent)} key={agent} name={IMAGE_SERVER_ID} title={agentConfigs[agent]?.configPath} onToggle={() => toggleImage(agent)} />;
        })}
      </div>
      <Menu><MenuItem onClick={() => setImageOpen(true)}>{t("生图设置（模型、尺寸与目录）")}</MenuItem><MenuItem onClick={() => void copyValue(status.outputDir, notify)}>{t("复制保存目录")}</MenuItem>{stale.length ? <MenuItem onClick={updateImageEntries}>{t("更新启动路径")}</MenuItem> : null}</Menu>
    </CxRow>;
  };
  const deepseekVisible = kind === "mcp" && agents.length > 0 && Boolean(deepseek) && matchesManagementQuery([DEEPSEEK_SERVER_ID, "DeepSeek", t("DeepSeek 搜索与网页读取"), t("联网搜索"), t("网页读取")], query);
  const renderDeepseekRow = (status: DeepseekToolsStatus) => {
    const on = agents.filter((agent) => mcpOn(deepseekRow, agent));
    const stale = status.staleAgents.filter((agent) => agents.includes(agent));
    const capabilities = deepseekCapabilities(status.config).map((capability) => capability === "search" ? t("联网搜索") : t("网页读取"));
    const detail = !status.config.configured
      ? t("填写 DeepSeek API Key 后，把联网搜索和网页读取作为工具交给 Agent")
      : [capabilities.length ? capabilities.join(" · ") : t("没有开放任何能力"), tf("Key {0}", [status.config.keyHint])].join(" · ");
    return <CxRow
      icon={<CxStatusIcon tone={on.length ? "ok" : "off"}><Globe size={16} /></CxStatusIcon>}
      title={t("DeepSeek 搜索与网页读取")}
      badges={<>{!status.config.configured ? <CxBadge tone="warn">{t("未设置 Key")}</CxBadge> : null}{stale.length ? <CxBadge tone="warn" title={t("Codex++ 的位置变了，这些 Agent 里的启动路径需要更新")}>{t("需更新")}</CxBadge> : null}</>}
      detail={detail}
      onClick={busy ? undefined : () => setDeepseekOpen(true)}
    >
      <div className="cx-agent-toggles" role="group" aria-label={t("启用到 Agent")}>
        {agents.map((agent) => <AgentToggle agent={agent} disabled={busy || !writable.includes(agent)} statusUnknown={!writable.includes(agent)} hint={unavailable(agent)} enabled={mcpOn(deepseekRow, agent)} key={agent} name={DEEPSEEK_SERVER_ID} title={agentConfigs[agent]?.configPath} onToggle={() => toggleDeepseek(agent)} />)}
      </div>
      <Menu><MenuItem onClick={() => setDeepseekOpen(true)}>{t("设置 Key 与能力")}</MenuItem>{stale.length ? <MenuItem onClick={updateDeepseekEntries}>{t("更新启动路径")}</MenuItem> : null}</Menu>
    </CxRow>;
  };
  const refreshAll = async () => {
    installers?.discover(true);
    await Promise.all([onRefresh(), loadAgents()]);
  };
  // 参照 Cursor 的 Customize · MCPs：搜索 + 主按钮一行；「已连接」「未启用」两节，每个服务器一行，
  // 右侧是各 Agent 的开关胶囊（替代原来的多列勾选矩阵）；列表末尾一行「新建服务器」。
  const connected = visible.filter((row) => agents.some((agent) => mcpOn(row, agent)));
  const idle = visible.filter((row) => !agents.some((agent) => mcpOn(row, agent)));
  const noun = kind === "mcp" ? t("服务器") : t("插件");
  const hiddenAgentsForRow = (row: McpRow): McpAgentId[] => {
    const hidden = ["codex", ...remoteAgents].filter((agent) => !agents.includes(agent));
    return hidden.filter((agent) => {
      if (row.byAgent[agent]) return true;
      if (agent === "codex") return codexEntries.some((item) => item.id === row.id);
      return Boolean(agentConfigs[agent]?.entries?.some((item) => item.id === row.id));
    });
  };
  const installerId = (row: McpRow) => row.byAgent.codex && installers?.byMcp.get(row.id);
  const updateCount = (rows: McpRow[]) => {
    const count = rows.filter(row => {
      const id = installerId(row);
      return id && installers!.states[id]?.available && installers!.states[id]?.phase === "idle";
    }).length;
    return count ? <CxBadge tone="ok">{tf("{0} 项可更新", [count])}</CxBadge> : null;
  };
  const renderRow = (row: McpRow) => {
    const on = agents.filter((agent) => mcpOn(row, agent));
    const source = matches.get(row.id);
    const body = source ? row.byAgent[source]!.tomlBody : row.body;
    const id = installerId(row);
    const state = id ? installers!.states[id] : undefined;
    const running = state?.phase === "updating" || state?.phase === "rolling-back";
    const label = running ? t("更新中") : state?.error ? t("联合检查失败")
      : state?.available ? t(state.latest === state.info?.version ? "可修复" : "可更新")
      : !state?.latest && state?.phase === "idle" ? t("检查更新") : "";
    return <CxRow
      key={`${kind}-${row.id}`}
      icon={<CxStatusIcon tone={on.length ? "ok" : "off"}><Server size={16} /></CxStatusIcon>}
      title={row.id}
      badges={<CxBadge>{/^url\s*=/m.test(body) ? "HTTP" : kind === "mcp" ? "stdio" : "plugin"}</CxBadge>}
      detail={source ? `${agentLabel(source)} · ${mcpSummary(body)}` : mcpSummary(body)}
      onClick={busy ? undefined : () => editServer(row)}
    >
      {id && label && <button type="button" className="si-mcp-update cx-badge" data-tone={state?.error ? "warn" : state?.available ? "ok" : "neutral"}
        title={state?.error || (state?.latest ? `${state.info!.version} → ${state.latest}` : t("管理联合更新"))}
        aria-label={`${row.id} · ${label}`} onClick={() => installers!.open(id)}>
        {running ? <LoaderCircle size={14} className="animate-spin"/> : state?.error ? <TriangleAlert size={14}/> : <CloudDownload size={14}/>}
        <span>{label}</span>
      </button>}
      <div className="cx-agent-toggles" role="group" aria-label={t("启用到 Agent")}>
        {agents.map((agent) => {
          const localOnly = managementAgents.find(item => item.id === agent)?.localOnly;
          const incompatible = localOnly && !row.byAgent[agent] && mcpPresent(row).every(source => /^url\s*=/m.test(row.byAgent[source]!.tomlBody));
          return <AgentToggle agent={agent} disabled={busy || !writable.includes(agent) || incompatible} statusUnknown={!writable.includes(agent)}
            hint={unavailable(agent) ?? (incompatible ? t("仅支持本地命令") : undefined)} enabled={mcpOn(row, agent)} key={agent} name={row.id} title={agentConfigs[agent]?.configPath} onToggle={() => toggle(row, agent)} />;
        })}
      </div>
      <Menu>
        {id && <MenuItem onClick={() => installers!.open(id)}>{t("管理联合更新")}</MenuItem>}
        <MenuItem onClick={() => editServer(row)}>{t("编辑")}</MenuItem>
        <MenuItem onClick={() => void copyValue(body, notify)}>{t("复制配置")}</MenuItem>
        <MenuItem onClick={() => void copyMcpDeepLink(row, notify)}>{t("复制一键导入链接")}</MenuItem>
        <MenuItem onClick={() => setDeleteTarget(row)} danger>{t("删除")}</MenuItem>
      </Menu>
    </CxRow>;
  };
  return <div className="mg-page cx-page mg-mcp-page"><PageHeader icon={<Server size={20} strokeWidth={1.5} />} title={kind === "mcp" ? "MCP" : t("插件配置")} actions={<>
    <button aria-label={t("刷新本机配置")} className="mg-icon-button" type="button" onClick={() => void refreshAll()} disabled={busy || agentsLoading} title={t("刷新本机配置")}><RefreshCw className={agentsLoading ? "animate-spin" : undefined} size={15} /></button>
    {agentSettings}
    <button className="cx-primary" type="button" onClick={() => setEditor({})} disabled={busy || !writable.length || agentsLoading}><Plus size={14} />{kind === "mcp" ? t("添加服务器") : t("添加插件")}</button>
    {canImport && <Menu><MenuItem onClick={() => setImporting(true)} disabled={busy}>{t("导入 JSON")}</MenuItem></Menu>}
  </>} />
    <CxToolbar query={query} onQuery={setQuery} placeholder={kind === "mcp" ? t("搜索名称、命令或 URL") : t("搜索插件")} />
    {!agentsLoading && failedAgents.length ? <CxBanner
      tone="warn" icon={<TriangleAlert size={16} />}
      title={<span role="alert">{t("部分 Agent 的 MCP 配置读取失败")}</span>}
      detail={failedAgents.map((agent) => <span className="block" key={agent}>{agentLabel(agent)} · {t(agentErrors[agent])}</span>)}>
      <button className="cx-secondary" type="button" disabled={busy} onClick={() => void loadAgents()}>{t("重试")}</button>
    </CxBanner> : null}
    {visible.length || deepseekVisible || imageVisible ? <div className="cx-mcp-groups">
      <AgentColumnScroll />
      {(deepseekVisible && deepseek) || (imageVisible && image) ? <CxSection title={t("Codex++ 提供")}><CxCard>{deepseekVisible && deepseek ? renderDeepseekRow(deepseek) : null}{imageVisible && image ? renderImageRow(image) : null}</CxCard></CxSection> : null}
      {connected.length ? <CxSection title={t("已连接")} count={connected.length} aside={updateCount(connected)}><CxCard>{connected.map(renderRow)}</CxCard></CxSection> : null}
      {idle.length ? <CxSection title={t("未启用")} count={idle.length} aside={updateCount(idle)}><CxCard>{idle.map(renderRow)}</CxCard></CxSection> : null}
    </div> : !agentsLoading && failedAgents.length ? null : <CxCard>{!agents.length ? <CxEmpty title={t("没有可显示的 Agent")} />
      : kind === "mcp" && agentsLoading
        ? <CxLoading label={t("正在读取各 Agent 的 MCP 配置…")} />
        : query.trim()
          ? <CxEmpty title={tf("没有匹配的{0}", [noun])}><button className="cx-secondary" type="button" onClick={() => setQuery("")}>{t("清除搜索")}</button></CxEmpty>
        : <CxEmpty title={kind === "mcp" ? t("还没有 MCP 服务器") : t("还没有插件")} detail={kind === "mcp" ? canImport && t("添加一个服务器，或粘贴现有的 mcpServers JSON 导入。") : t("添加一个 Codex 插件配置。")}>
          <button className="cx-primary" type="button" disabled={busy || !writable.length} onClick={() => setEditor({})}><Plus size={15} />{kind === "mcp" ? t("添加服务器") : t("添加插件")}</button>
          {kind === "mcp" && canImport ? <button className="cx-secondary" type="button" disabled={busy} onClick={() => setImporting(true)}><Upload size={15} />{t("导入 JSON")}</button> : null}
        </CxEmpty>}</CxCard>}
    {/* 添加入口只留搜索框旁的「添加服务器」（列表为空时空状态里也有一个），列表末尾不再重复一行。 */}
    {chooseTarget && <ManagementDrawer modal="confirm" title={t("选择要编辑的 Agent")} onClose={() => setChooseTarget(null)}
      footer={<Action onClick={() => setChooseTarget(null)}>{t("取消")}</Action>}>
      <strong className="mg-confirm-target">{chooseTarget.id}</strong>
      <p className="mg-confirm-text">{t("同名服务的配置不同。本次只修改选中的 Agent。")}</p>
      <div className="mg-target-list">{mcpPresent(chooseTarget, writable).map(agent => <Action key={agent} onClick={() => {
        const entry = chooseTarget.byAgent[agent]!;
        setEditor({ row: { id: chooseTarget.id, body: entry.tomlBody, byAgent: { [agent]: entry } } });
        setChooseTarget(null);
      }}>{agentLabel(agent)}</Action>)}</div>
    </ManagementDrawer>}
    {pauseClaude && <ManagementDrawer modal="confirm" closeDisabled={busy} title={t("停用 Claude Code 的 MCP 服务器")} onClose={() => setPauseClaude(null)}
      footer={<>
        <Action disabled={busy} onClick={() => setPauseClaude(null)}>{t("取消")}</Action>
        <Action primary disabled={busy} onClick={() => void write(async () => {
          const saved = await writeAgent("claude", pauseClaude.id, pauseClaude.byAgent.claude!.tomlBody, { enabled: false, toggleOnly: true });
          if (saved) setPauseClaude(null);
          return saved;
        })}>{t("确认停用")}</Action>
      </>}>
      <strong className="mg-confirm-target">{pauseClaude.id}</strong>
      <p className="mg-confirm-text">{t("Claude Code 的配置文件不支持停用。Codex++ 会在本机保存原配置，再从 Claude Code 移除此项。重新启用时将恢复原配置。")}</p>
    </ManagementDrawer>}
    {copyTarget && <ManagementDrawer modal="confirm" closeDisabled={busy} title={t("选择要复制的配置")} onClose={() => setCopyTarget(null)}
      footer={<Action disabled={busy} onClick={() => setCopyTarget(null)}>{t("取消")}</Action>}>
      <strong className="mg-confirm-target">{copyTarget.row.id}</strong>
      <p className="mg-confirm-text">{tf("选择来源 Agent，将其配置（包括环境变量和请求头）复制到 {0} 并启用。", [agentLabel(copyTarget.agent)])}</p>
      <div className="mg-target-list">{mcpPresent(copyTarget.row, writable).map(source => {
        const body = copyTarget.row.byAgent[source]!.tomlBody;
        const incompatible = managementAgents.find(item => item.id === copyTarget.agent)?.localOnly && /^url\s*=/m.test(body);
        return <Action key={source} disabled={busy || incompatible} title={incompatible ? t("仅支持本地命令") : undefined} onClick={() => void write(async () => {
          const saved = await writeAgent(copyTarget.agent, copyTarget.row.id, body, { enabled: true, createOnly: true });
          if (saved) setCopyTarget(null);
          return saved;
        })}>{agentLabel(source)}</Action>;
      })}</div>
    </ManagementDrawer>}
    {editor && <McpEditor
      entry={editor.row ? { kind, id: editor.row.id, title: editor.row.id, tomlBody: editor.row.body, enabled: true } : undefined}
      kind={kind}
      present={editor.row ? mcpPresent(editor.row, writable) : null}
      hiddenAffected={editor.row ? hiddenAgentsForRow(editor.row) : []}
      agents={writable}
      localOnly={managementAgents.filter(agent => agent.localOnly).map(agent => agent.id)}
      onClose={() => { if (!busy) setEditor(null); }}
      results={editor.results}
      onSave={saveEditor}
      notify={notify} busy={busy} />}
    {deepseekOpen && deepseek && <DeepseekToolsDrawer status={deepseek} onClose={() => setDeepseekOpen(false)} onSaved={setDeepseek} notify={notify} bodies={JSON.parse(deepseekBodiesKey)} />}
    {imageOpen && image && <ImageToolsDrawer status={image} onClose={() => setImageOpen(false)} onSaved={setImage} notify={notify} bodies={JSON.parse(imageBodiesKey)} />}
    {importing && canImport && <McpImport onClose={() => { if (!busy) setImporting(false); }} onImport={(json) => write(async () => { const saved = await onImport(json); if (saved) setImporting(false); return saved; })} busy={busy} />}
    {deleteTarget && (() => {
      const targets = mcpPresent(deleteTarget, writable);
      const hiddenUntouched = hiddenAgentsForRow(deleteTarget);
      return <ManagementDrawer modal="confirm" closeDisabled={busy} title={t("删除服务器")} onClose={() => { if (!busy) setDeleteTarget(null); }} footer={<>
        <Action onClick={() => setDeleteTarget(null)} disabled={busy}>{t("取消")}</Action>
        {targets.length > 0 && <Action danger disabled={busy} onClick={() => void write(async () => {
          for (const agent of targets) { if (!(await writeAgent(agent, deleteTarget.id, null))) return false; }
          setDeleteTarget(null);
          return true;
        })}>{t("确认删除")}</Action>}
      </>}>
        <strong className="mg-confirm-target">{deleteTarget.id}</strong>
        {targets.length > 0 && <p className="mg-confirm-text">{t("删除后会从这些 Agent 的配置中移除：")}{targets.map(agentLabel).join(t("、"))}</p>}
        {hiddenUntouched.length ? <p className="mg-muted">{tf("已隐藏的 Agent（{0}）也配置了同名服务器，本次不会改动。", [hiddenUntouched.map(agentLabel).join(t("、"))])}</p> : null}
      </ManagementDrawer>;
    })()}
  </div>;
}
/** DeepSeek 工具的 Key 与开放的能力。Key 只存在本机 Codex++ 状态目录，界面只拿得到末四位。 */
function DeepseekToolsDrawer({ status, bodies, onClose, onSaved, notify }: { status: DeepseekToolsStatus; bodies: Record<string, string>; onClose: () => void; onSaved: (status: DeepseekToolsStatus) => void; notify: Notify }) {
  const [apiKey, setApiKey] = useState("");
  const [showKey, setShowKey] = useState(false);
  const [search, setSearch] = useState(status.config.search);
  const [fetchPage, setFetchPage] = useState(status.config.fetch);
  const [busy, setBusy] = useState<"save" | "verify" | "clear" | null>(null);
  const [error, setError] = useState("");
  const [verified, setVerified] = useState("");
  const request = (action: string, extra: Record<string, unknown> = {}) =>
    invoke<DeepseekToolsStatus>("deepseek_tools_request", { action, bodies, ...extra });
  const run = async (kind: "save" | "verify" | "clear", task: () => Promise<void>) => {
    if (busy) return;
    setBusy(kind); setError(""); setVerified("");
    try { await task(); } catch (e) { setError(String(e)); } finally { setBusy(null); }
  };
  const save = () => run("save", async () => {
    const next = await request("save", { apiKey: apiKey.trim() || null, search, fetch: fetchPage });
    onSaved(next);
    await notify("DeepSeek", t("已保存。Agent 新开会话后生效。"), "ok");
    onClose();
  });
  const verify = () => run("verify", async () => {
    const next = await request("verify", { apiKey: apiKey.trim() || null });
    setVerified(tf("Key 可用，测试搜索返回 {0} 条结果。", [String(next.verified?.results ?? 0)]));
  });
  const clear = () => run("clear", async () => {
    const next = await request("save", { apiKey: "" });
    onSaved(next);
    setApiKey("");
  });
  const canVerify = Boolean(apiKey.trim() || status.config.configured);
  return <ManagementDrawer modal="form" closeDisabled={Boolean(busy)} dismissOnBackdrop={false} title={t("DeepSeek 搜索与网页读取")} onClose={() => { if (!busy) onClose(); }} footer={<>
    <Action onClick={() => void verify()} disabled={Boolean(busy) || !canVerify} title={t("实际搜索一次，按次计费")}>{busy === "verify" ? t("正在测试…") : t("测试 Key")}</Action>
    <Action onClick={onClose} disabled={Boolean(busy)}>{t("取消")}</Action>
    <Action primary onClick={() => void save()} disabled={Boolean(busy)}>{busy === "save" ? t("保存中…") : t("保存")}</Action>
  </>}>
    <p className="mg-muted">{t("把 DeepSeek 的联网搜索和网页读取作为 MCP 工具交给 Agent，和客户端自带的搜索并存。保存后在列表行里按 Agent 打开。")}</p>
    <Field label="DeepSeek API Key" hint={t("在 platform.deepseek.com 创建。Key 只保存在本机 Codex++，不写进各 Agent 的配置，也不会出现在对话里。")}>
      <div className="mg-input-action">
        <input type={showKey ? "text" : "password"} autoComplete="off" spellCheck={false} value={apiKey} onChange={(e) => setApiKey(e.target.value)} placeholder={status.config.configured ? tf("已保存 {0}，留空则不修改", [status.config.keyHint]) : "sk-…"} />
        <IconAction label={showKey ? t("隐藏 Key") : t("显示 Key")} onClick={() => setShowKey((old) => !old)}>{showKey ? <EyeOff size={15} /> : <Eye size={15} />}</IconAction>
        {status.config.configured ? <Action danger onClick={() => void clear()} disabled={Boolean(busy)}>{t("清除 Key")}</Action> : null}
      </div>
    </Field>
    <section className="mg-field"><span>{t("开放的能力")}</span>
      <div className="mg-deepseek-capability"><div><strong>{t("联网搜索")}</strong><small>{t("deepseek_search：查最新信息、中文资料和出处链接，返回标题、链接与摘要。")}</small></div><Switch label={t("联网搜索")} on={search} disabled={Boolean(busy)} onToggle={() => setSearch((old) => !old)} /></div>
      <div className="mg-deepseek-capability"><div><strong>{t("网页读取")}</strong><small>{t("deepseek_fetch：读取网址正文，返回 Markdown；长页面分段续读。")}</small></div><Switch label={t("网页读取")} on={fetchPage} disabled={Boolean(busy)} onToggle={() => setFetchPage((old) => !old)} /></div>
    </section>
    <p className="mg-muted">{t("两项都按成功调用次数计费（各 5 元 / 千次），失败和空结果不计费。改了开放的能力后，Agent 新开会话才会看到。")}</p>
    {verified ? <p role="status" className="mg-notice">{verified}</p> : null}
    {error ? <p role="alert" className="mg-error">{error}</p> : null}
  </ManagementDrawer>;
}
/** 生图统一设置抽屉（#3620）：在一个地方管理 Codex / Claude / Grok 生图模型、第三方默认尺寸与比例、自定义扩展参数和默认保存目录。 */
function ImageToolsDrawer({ status, bodies, onClose, onSaved, notify }: { status: ImageMcpStatus; bodies: Record<string, string>; onClose: () => void; onSaved: (status: ImageMcpStatus) => void; notify: Notify }) {
  const [defaultSize, setDefaultSize] = useState(status.config?.defaultSize ?? "");
  const [defaultAspectRatio, setDefaultAspectRatio] = useState(status.config?.defaultAspectRatio ?? "");
  const [inlineUrls, setInlineUrls] = useState(status.inlineUrls !== false);
  const [outputDir, setOutputDir] = useState(status.config?.outputDir ?? "");
  const [extraParams, setExtraParams] = useState<ImageExtraParam[]>(() => (status.config?.extraParams ?? []).map((item) => ({ ...item })));
  const [agentModels, setAgentModels] = useState<Record<"codex" | "claude" | "grok", string>>({
    codex: status.agentModels?.codex ?? "",
    claude: status.agentModels?.claude ?? "",
    grok: status.agentModels?.grok ?? "",
  });
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  const pickOutputDir = async () => {
    try {
      const selected = await openDialog({
        directory: true,
        multiple: false,
        defaultPath: outputDir.trim() || status.defaultOutputDir || status.outputDir || undefined,
        title: t("选择默认图片保存目录"),
      });
      if (typeof selected === "string" && selected.trim()) {
        setOutputDir(selected.trim());
      }
    } catch (e) {
      setError(String(e));
    }
  };
  const modelOptions = [
    { value: "", label: status.autoChoice ? tf("自动（{0}）", [maskAccountName(status.autoChoice)]) : t("自动") },
    ...(status.imageOptions ?? []).map((opt) => ({
      value: opt.id,
      label: opt.vendorPicks ? tf("{0}（订阅默认）", [maskAccountName(opt.providerName)]) : `${maskAccountName(opt.providerName)} / ${opt.model}`,
    })),
  ];
  const imageModelOptions = (value: string) => {
    if (modelOptions.some(option => option.value === value)) return modelOptions;
    // 旧设置或已移除的供应商不能显示成「自动」，保存目录时也不应改掉原选择。
    const label = value === "off" ? t("已关闭") : tf("{0}（已不可用）", [maskAccountName(value)]);
    return [...modelOptions, { value, label, disabled: true }];
  };
  const sizeOptions = IMAGE_SIZE_PRESETS.map((val) => ({ value: val, label: val || t("自动（第三方默认 1024x1024）") }));
  const ratioOptions = IMAGE_RATIO_PRESETS.map((val) => ({ value: val, label: val || t("不指定（由模型决定）") }));
  const sizeSelectValue = (IMAGE_SIZE_PRESETS as readonly string[]).includes(defaultSize.trim()) ? defaultSize.trim() : "__custom__";
  const ratioSelectValue = (IMAGE_RATIO_PRESETS as readonly string[]).includes(defaultAspectRatio.trim()) ? defaultAspectRatio.trim() : "__custom__";
  const save = async () => {
    if (saving) return;
    setSaving(true);
    setError("");
    try {
      const next = await invoke<ImageMcpStatus>("image_mcp_request", {
        action: "save",
        bodies,
        config: {
          defaultSize: defaultSize.trim(),
          defaultAspectRatio: defaultAspectRatio.trim(),
          outputDir: outputDir.trim(),
          extraParams: extraParams
            .filter((item) => item.key.trim())
            .map((item) => ({ key: item.key.trim(), value: item.value.trim(), enabled: item.enabled })),
        },
        // 旧版关闭状态只能通过行开关恢复，保存目录等操作不能顺带开启。
        agentModels: Object.fromEntries(Object.entries(agentModels).filter(([, model]) => model !== "off")),
        inlineUrls,
      });
      onSaved(next);
      await notify(t("生图工具"), t("已保存生图设置，下一次生图立即生效。"), "ok");
      onClose();
    } catch (e) {
      setError(String(e));
    } finally {
      setSaving(false);
    }
  };
  return <ManagementDrawer modal="form" closeDisabled={saving} dismissOnBackdrop={false} title={t("生图设置")} onClose={() => { if (!saving) onClose(); }} footer={<>
    <Action onClick={onClose} disabled={saving}>{t("取消")}</Action>
    <Action primary onClick={() => void save()} disabled={saving}>{saving ? t("保存中…") : t("保存")}</Action>
  </>}>
    {([["codex"], ["claude", "grok"]] as const).map(group => (
      <section className="mg-field" key={group[0]}>
        <span>{group[0] === "codex" ? t("Codex 原生生图") : t("MCP 生图工具")}</span>
        {group.map((agent) => (
          <div className="mg-deepseek-capability" key={agent}>
            <div>
              <strong>{agentLabel(agent)}</strong>
              <small>{agentModels[agent] === "off" || (agent === "codex" && status.codexEnabled === false) ? t("已停用，请在生图工具行启用") : agent === "codex" ? t("用于 Codex 原生生图请求") : t("用于 MCP generate_image 工具")}</small>
            </div>
            <AppSelect
              disabled={agentModels[agent] === "off"}
              ariaLabel={tf("{0} 生图模型", [agentLabel(agent)])}
              onChange={(value) => setAgentModels((old) => ({ ...old, [agent]: value }))}
              options={imageModelOptions(agentModels[agent])}
              size="sm"
              value={agentModels[agent]}
            />
          </div>
        ))}
      </section>
    ))}
    <div className="mg-mcp-row">
      <section className="mg-field">
        <span>{t("默认尺寸 / 分辨率")}</span>
        <AppSelect
          ariaLabel={t("默认尺寸 / 分辨率")}
          onChange={(value) => { if (value !== "__custom__") setDefaultSize(value); }}
          options={[...sizeOptions, ...(sizeSelectValue === "__custom__" ? [{ value: "__custom__", label: tf("自定义：{0}", [defaultSize.trim()]) }] : [])]}
          size="sm"
          value={sizeSelectValue}
        />
        <input
          aria-label={t("自定义默认尺寸")}
          placeholder={t("如 2K、4K、1536x1024，留空自动")}
          value={defaultSize}
          onChange={(e) => setDefaultSize(e.target.value)}
        />
        <small>{t("Codex 发来 size=auto 或未指定尺寸时生效；单次请求显式指定的尺寸优先。")}</small>
      </section>
      <section className="mg-field">
        <span>{t("默认画面比例")}</span>
        <AppSelect
          ariaLabel={t("默认画面比例")}
          onChange={(value) => { if (value !== "__custom__") setDefaultAspectRatio(value); }}
          options={[...ratioOptions, ...(ratioSelectValue === "__custom__" ? [{ value: "__custom__", label: tf("自定义：{0}", [defaultAspectRatio.trim()]) }] : [])]}
          size="sm"
          value={ratioSelectValue}
        />
        <input
          aria-label={t("自定义默认比例")}
          placeholder={t("如 16:9、9:16、1:1，留空不注入")}
          value={defaultAspectRatio}
          onChange={(e) => setDefaultAspectRatio(e.target.value)}
        />
        <small>{t("转发给第三方生图模型时自动附带 aspect_ratio（若上游拒收会自动回退）。")}</small>
      </section>
    </div>
    <section className="mg-field">
      <div className="mg-field-heading">
        <span>{t("自定义扩展参数")}</span>
        <IconAction label={t("添加参数")} onClick={() => setExtraParams((old) => [...old, { key: "", value: "", enabled: true }])}><Plus size={15} /></IconAction>
      </div>
      {extraParams.length === 0 ? <small>{t("可按第三方模型要求自由添加参数（如 resolution、watermark、steps），支持字符串、数字、布尔与 JSON。")}</small> : null}
      {extraParams.map((item, index) => (
        <div className="mg-pair mg-pair-switch" key={index}>
          <Switch label={item.key || tf("参数 {0}", [String(index + 1)])} on={item.enabled} disabled={saving} onToggle={() => setExtraParams((old) => old.map((p, i) => i === index ? { ...p, enabled: !p.enabled } : p))} />
          <input aria-label={`${t("参数名")} ${index + 1}`} placeholder={t("参数名（如 quality / watermark）")} value={item.key} onChange={(e) => { const nextKey = e.target.value; setExtraParams((old) => old.map((p, i) => i === index ? { ...p, key: nextKey } : p)); }} />
          <input aria-label={`${t("参数值")} ${index + 1}`} placeholder={t("值（如 2K / false / 30）")} value={item.value} onChange={(e) => { const nextValue = e.target.value; setExtraParams((old) => old.map((p, i) => i === index ? { ...p, value: nextValue } : p)); }} />
          <IconAction label={t("移除参数")} onClick={() => setExtraParams((old) => old.filter((_, i) => i !== index))}><X size={14} /></IconAction>
        </div>
      ))}
    </section>
    <div className="mg-deepseek-capability">
      <div><strong>{t("图片链接转成图片数据")}</strong><small>{t("上游只返回图片链接时，本地服务把图下载下来转成图片数据再交给 Agent（Codex 只认图片数据）。关掉后原样转发链接。")}</small></div>
      <Switch label={t("图片链接转成图片数据")} on={inlineUrls} onToggle={() => setInlineUrls(!inlineUrls)} />
    </div>
    <Field label={t("默认图片保存目录")} hint={tf("MCP 生图未指定 output_dir 时写入此处；留空使用系统默认：{0}", [status.defaultOutputDir ?? status.outputDir])}>
      <div className="mg-input-action">
        <input spellCheck={false} value={outputDir} onChange={(e) => setOutputDir(e.target.value)} placeholder={status.defaultOutputDir ?? status.outputDir} />
        <Action disabled={saving} onClick={() => void pickOutputDir()}>{t("选择目录")}</Action>
        {outputDir.trim() ? <Action disabled={saving} onClick={() => setOutputDir("")}>{t("恢复默认")}</Action> : null}
      </div>
    </Field>
    {error ? <p role="alert" className="mg-error">{error}</p> : null}
  </ManagementDrawer>;
}
function mcpSummary(body: string) {
  const raw = body.split("\n").filter((line) => /^(command|args|url)\s*=/.test(line)).join(" · ");
  if (!raw) return t("自定义配置");
  return raw
    .replace(/\/Users\/[^/"'\s]+(?=\/)/g, "~")
    .replace(/\/home\/[^/"'\s]+(?=\/)/g, "~")
    .replace(/[A-Za-z]:\\\\Users\\\\[^\\"'\s]+(?=\\\\)/g, "~")
    .replace(/[A-Za-z]:\\Users\\[^\\"'\s]+(?=\\)/g, "~");
}
type Pair = { key: string; value: string };
type McpForm = { transport: "stdio" | "http"; command: string; args: string[]; env: Pair[]; cwd: string; url: string; httpHeaders: Pair[]; bearerToken: string; startupTimeoutSec: string; enabled: boolean; extraToml: string };
const emptyMcp = (): McpForm => ({ transport: "stdio", command: "", args: [], env: [], cwd: "", url: "", httpHeaders: [], bearerToken: "", startupTimeoutSec: "", enabled: true, extraToml: "" });
export function Field({ label, children, hint }: { label: string; children: ReactNode; hint?: string }) { return <label className="mg-field"><span>{label}</span>{children}{hint && <small>{hint}</small>}</label>; }
function PairEditor({ label, pairs, disabled, onChange }: { label: string; pairs: Pair[]; disabled: boolean; onChange: (pairs: Pair[]) => void }) {
  return <section className="mg-field"><div className="mg-field-heading"><span>{label}</span><IconAction disabled={disabled} label={t("添加字段")} onClick={() => onChange([...pairs, { key: "", value: "" }])}><Plus size={15} /></IconAction></div>{pairs.map((pair, index) => <div className="mg-pair" key={index}><input disabled={disabled} aria-label={`${label} ${t("键名")} ${index + 1}`} placeholder="KEY" value={pair.key} onChange={(e) => onChange(pairs.map((p, i) => i === index ? { ...p, key: e.target.value } : p))} /><input disabled={disabled} aria-label={`${label} ${t("值")} ${index + 1}`} placeholder={t("值")} value={pair.value} onChange={(e) => onChange(pairs.map((p, i) => i === index ? { ...p, value: e.target.value } : p))} /><IconAction disabled={disabled} label={t("移除字段")} onClick={() => onChange(pairs.filter((_, i) => i !== index))}><X size={14} /></IconAction></div>)}</section>;
}
/** `present` 为 null 表示新建：可勾选写入哪些 Agent；编辑时只同步到已有这台服务器的可见 Agent。 */
function McpEditor({ entry, kind, present, hiddenAffected = [], agents, localOnly = [], results, onClose, onSave, notify, busy }: { entry?: ContextEntry; kind: "mcp" | "plugin"; present: McpAgentId[] | null; hiddenAffected?: McpAgentId[]; agents: McpAgentId[]; localOnly?: string[]; results?: McpEditorState["results"]; onClose: () => void; onSave: (id: string, body: string, targets: McpAgentId[], newEnabled?: boolean) => Promise<boolean>; notify: Notify; busy: boolean }) {
  const [id, setId] = useState(entry?.id || ""); const [form, setForm] = useState<McpForm>(emptyMcp);
  const [selected, setSelected] = useState<McpAgentId[]>(() => agents.slice(0, 1));
  const targets = present ?? agents.filter(agent => selected.includes(agent));
  const [body, setBody] = useState(entry?.tomlBody || ""); const [mode, setMode] = useState<"form" | "toml">(kind === "plugin" ? "toml" : "form");
  const [showToken, setShowToken] = useState(false);
  const [error, setError] = useState(""); const [loading, setLoading] = useState(Boolean(entry && kind === "mcp")); const [saving, setSaving] = useState(false);
  const [converting, setConverting] = useState(false);
  const operation = useRef(false);
  const editLocked = busy || loading || saving || converting;
  const loadBody = async (value: string) => {
    const result = await invoke<Result & { form: McpForm }>("parse_mcp_entry", { tomlBody: value });
    if (!succeeded(result) || !result.form) throw new Error(result.message || t("无法解析这个 MCP 配置")); setForm(result.form); setBody(value);
  };
  useEffect(() => { if (!entry || kind !== "mcp") return; let active = true; void invoke<Result & { form: McpForm }>("parse_mcp_entry", { tomlBody: entry.tomlBody }).then((result) => { if (!active) return; if (succeeded(result) && result.form) setForm(result.form); else { setError(result.message); setMode("toml"); } }).catch((e) => { if (active) { setError(String(e)); setMode("toml"); } }).finally(() => { if (active) setLoading(false); }); return () => { active = false; }; }, []);
  const [commandCheck, setCommandCheck] = useState<{ code: string; message: string; replacementCommand: string | null } | null>(null);
  const [checkingCommand, setCheckingCommand] = useState(false);
  const commandSequence = useRef(0);
  useEffect(() => { commandSequence.current++; setCommandCheck(null); setCheckingCommand(false); }, [form]);
  useEffect(() => () => { commandSequence.current++; }, []);
  const update = (patch: Partial<McpForm>) => {
    if (operation.current || editLocked) return;
    commandSequence.current++;
    setCheckingCommand(false);
    setCommandCheck(null);
    setForm((old) => ({ ...old, ...patch }));
  };
  const checkCommand = async () => {
    const sequence = ++commandSequence.current; setCheckingCommand(true); setCommandCheck(null);
    try {
      const result = await invoke<Result & { code: string; replacementCommand: string | null }>("inspect_mcp_startup", { form });
      if (sequence !== commandSequence.current) return;
      if (succeeded(result)) setCommandCheck(result); else setError(result.message);
    } catch (e) { if (sequence === commandSequence.current) setError(String(e)); }
    finally { if (sequence === commandSequence.current) setCheckingCommand(false); }
  };
  const switchMode = async (next: "form" | "toml") => {
    if (next === mode || editLocked || operation.current) return;
    operation.current = true;
    setConverting(true);
    try {
      if (next === "form") await loadBody(body);
      else { const result = await invoke<Result & { tomlBody: string }>("build_mcp_entry", { form }); if (!succeeded(result)) throw new Error(result.message); setBody(result.tomlBody); }
      setMode(next); setError("");
    } catch (e) { setError(String(e)); }
    finally { operation.current = false; setConverting(false); }
  };
  const save = async () => {
    if (editLocked || operation.current || !targets.length) return;
    if (mode === "form") {
      if (form.transport === "stdio" && !form.command.trim()) {
        setError(t("请填写启动命令。"));
        return;
      }
      if (form.transport === "http" && !form.url.trim()) {
        setError(t("请填写服务器 URL。"));
        return;
      }
    }
    operation.current = true;
    setSaving(true); setError("");
    try {
      let next = body;
      if (mode === "form") { const result = await invoke<Result & { tomlBody: string }>("build_mcp_entry", { form }); if (!succeeded(result)) throw new Error(result.message); next = result.tomlBody; }
      const limited = targets.filter(agent => localOnly.includes(agent));
      // 新建时由后端解析根级开关，保留带转义的键及旧版 disabled 的语义。
      let parsed = form;
      if (kind === "mcp" && mode === "toml" && (!entry || limited.length)) {
        const result = await invoke<Result & { form: McpForm }>("parse_mcp_entry", { tomlBody: next });
        if (!succeeded(result) || !result.form) throw new Error(result.message);
        parsed = result.form;
      }
      if (limited.length && parsed.transport === "http") {
        setError(`${limited.map(agentLabel).join(t("、"))}: ${t("仅支持本地命令")}`);
        return;
      }
      await onSave(id.trim(), next, targets, entry ? undefined : parsed.enabled);
    } catch (e) { setError(String(e)); await notify("MCP", String(e), "failed"); }
    finally { operation.current = false; setSaving(false); }
  };
  return <ManagementDrawer modal="form" closeDisabled={editLocked} dismissOnBackdrop={false} title={entry ? t("编辑 MCP 服务器") : t("添加 MCP 服务器")} onClose={() => { if (!editLocked) onClose(); }} footer={<><Action onClick={onClose} disabled={editLocked}>{t("取消")}</Action><Action primary disabled={!id.trim() || !targets.length || editLocked} onClick={() => void save()}>{saving || busy ? t("保存中…") : t("保存")}</Action></>}>
    <div className="mg-mcp-head"><Field label={t("服务器 ID")} hint={t("唯一标识，添加后不可更改。") }><input data-autofocus="" value={id} disabled={editLocked || Boolean(entry)} onChange={(e) => setId(e.target.value)} placeholder="context7" /></Field>
      {kind === "mcp" && <div aria-label={t("编辑模式")} className="mg-tabs" onKeyDown={onTabListKeyDown} role="tablist"><button aria-selected={mode === "form"} data-active={mode === "form"} disabled={editLocked} onClick={() => void switchMode("form")} role="tab" tabIndex={mode === "form" ? 0 : -1} type="button">{t("表单")}</button><button aria-selected={mode === "toml"} data-active={mode === "toml"} disabled={editLocked} onClick={() => void switchMode("toml")} role="tab" tabIndex={mode === "toml" ? 0 : -1} type="button">TOML</button></div>}</div>
    {loading ? <p role="status">{t("正在读取配置…")}</p> : mode === "toml" ? <Field label={t("配置内容")} hint={t("保留自定义字段，保存时由 Codex 配置解析器校验。") }><textarea disabled={editLocked} className="mg-code" value={body} onChange={(e) => { if (!operation.current && !editLocked) setBody(e.target.value); }} spellCheck={false} rows={16} /></Field> : <>
      <div className="mg-mcp-row mg-mcp-transport"><section className="mg-field"><span>{t("传输类型")}</span><AppSelect disabled={editLocked} ariaLabel={t("传输类型")} onChange={(next) => update({ transport: next })} options={[{ value: "stdio", label: "stdio" }, { value: "http", label: "HTTP / SSE" }] as { value: McpForm["transport"]; label: string }[]} value={form.transport} /></section>
        {form.transport === "stdio" ? <Field label={t("启动命令")}><div className="mg-input-action"><input disabled={editLocked} required value={form.command} onChange={(e) => update({ command: e.target.value })} placeholder="npx" /><Action disabled={checkingCommand || editLocked || !form.command.trim()} onClick={() => void checkCommand()}>{checkingCommand ? t("正在检查…") : t("检查启动路径")}</Action></div></Field> : <Field label="URL"><input disabled={editLocked} required value={form.url} onChange={(e) => update({ url: e.target.value })} placeholder="https://example.com/mcp" /></Field>}</div>
      {form.transport === "stdio" ? <>
        {commandCheck && <div role="status" className="mg-notice"><p>{t(commandCheck.message)}</p>{commandCheck.replacementCommand && <><code>{commandCheck.replacementCommand}</code><Action disabled={editLocked} onClick={() => update({ command: commandCheck.replacementCommand! })}>{t("将新入口放入草稿")}</Action><small>{t("检查不会重启 MCP；确认草稿后再保存。")}</small></>}</div>}
        <Field label={t("命令参数")} hint={t("每行一个参数。") }><textarea disabled={editLocked} className="mg-code" rows={3} value={form.args.join("\n")} onChange={(e) => update({ args: e.target.value === "" ? [] : e.target.value.split("\n") })} placeholder={'-y\n@upstash/context7-mcp'} /></Field>
        <PairEditor disabled={editLocked} label={t("环境变量")} pairs={form.env} onChange={(env) => update({ env })} />
        <div className="mg-mcp-row"><Field label={t("工作目录")}><input disabled={editLocked} value={form.cwd} onChange={(e) => update({ cwd: e.target.value })} placeholder={t("可选")} /></Field><Field label={t("启动超时（秒）")}><input disabled={editLocked} inputMode="decimal" value={form.startupTimeoutSec} onChange={(e) => update({ startupTimeoutSec: e.target.value })} placeholder={t("默认")} /></Field></div>
      </> : <>
        <PairEditor disabled={editLocked} label="HTTP Headers" pairs={form.httpHeaders} onChange={(httpHeaders) => update({ httpHeaders })} />
        <div className="mg-mcp-row"><Field label="Bearer Token"><div className="mg-input-action"><input disabled={editLocked} type={showToken ? "text" : "password"} value={form.bearerToken} onChange={(e) => update({ bearerToken: e.target.value })} /><IconAction disabled={editLocked} label={showToken ? t("隐藏 Token") : t("显示 Token")} onClick={() => setShowToken((old) => !old)}>{showToken ? <EyeOff size={15} /> : <Eye size={15} />}</IconAction></div></Field><Field label={t("启动超时（秒）")}><input disabled={editLocked} inputMode="decimal" value={form.startupTimeoutSec} onChange={(e) => update({ startupTimeoutSec: e.target.value })} placeholder={t("默认")} /></Field></div>
      </>}
      {form.extraToml && <details><summary>{t("其他配置字段")}</summary><textarea disabled={editLocked} className="mg-code" value={form.extraToml} onChange={(e) => update({ extraToml: e.target.value })} rows={5} /></details>}
    </>}
    <div className="mg-write-to"><span>{t("保存目标")}</span>
      {present ? <strong>{present.map(agentLabel).join(t("、")) || t("没有可显示的 Agent")}</strong> : <div className="mg-target-list">{agents.map((agent) => <label className="mg-check-line" key={agent}>
        <input type="checkbox" disabled={editLocked} checked={targets.includes(agent)} onChange={(event) => {
          const checked = event.currentTarget.checked;
          setSelected(old => checked ? [...old, agent] : old.filter(item => item !== agent));
        }} /><AgentGlyph agent={agent} />{agentLabel(agent)}{localOnly.includes(agent) && <small>{t("仅支持本地命令")}</small>}
      </label>)}</div>}
      <small>{present ? t("仅同步到上述可见 Agent，隐藏的 Agent 不会改动。") : t("保存后立即写入勾选的 Agent，写前自动备份原配置。")}</small>
      {results && <small role="status">{t("上次保存结果")} · {targets.map(agent => {
        const result = results[agent];
        const state = result?.id === id.trim() ? result.state : undefined;
        const label = state === "saved" ? t("已写入") : state === "syncFailed" ? t("已保存，待同步") : state === "failed" ? t("写入失败") : t("待写入");
        return `${agentLabel(agent)} · ${label}`;
      }).join(t("、"))}</small>}
      {hiddenAffected.length ? <small>{tf("已隐藏的 Agent（{0}）也配置了同名服务器，本次不会改动。", [hiddenAffected.map(agentLabel).join(t("、"))])}</small> : null}
    </div>
    {error && <p role="alert" className="mg-error">{error}</p>}
  </ManagementDrawer>;
}
function McpImport({ onClose, onImport, busy }: { onClose: () => void; onImport: (json: string) => Promise<boolean>; busy: boolean }) {
  type Preview = Result & { entries: { id: string; tomlBody: string }[]; warnings: string[] };
  const [json, setJson] = useState("");
  const [preview, setPreview] = useState<{ json: string; sequence: number; result: Preview } | null>(null);
  const [checking, setChecking] = useState(false);
  const [error, setError] = useState("");
  const request = useRef(0);

  const edit = (value: string) => {
    // 从 A 改成 B 又改回 A 也要重新预览，旧请求的结果和错误都不能回填。
    request.current += 1;
    setJson(value);
    setPreview(null);
    setChecking(false);
    setError("");
  };
  const check = async () => {
    const sequence = ++request.current;
    setChecking(true);
    setPreview(null);
    setError("");
    try {
      const result = await invoke<Preview>("preview_mcp_servers_json", { json });
      if (sequence !== request.current) return;
      if (!succeeded(result) || !result.entries.length) {
        setError(result.message);
        return;
      }
      setPreview({ json, sequence, result });
    } catch (e) {
      if (sequence === request.current) setError(String(e));
    } finally {
      if (sequence === request.current) setChecking(false);
    }
  };
  const confirm = () => {
    if (busy || checking || !preview || preview.sequence !== request.current || preview.json !== json) return;
    void onImport(preview.json);
  };
  return <ManagementDrawer modal="form" closeDisabled={busy} dismissOnBackdrop={false} title={t("导入 MCP JSON")} onClose={onClose} footer={<>
    <Action onClick={() => void check()} disabled={!json.trim() || checking || busy}>{checking ? t("正在解析…") : t("预览")}</Action>
    <Action onClick={confirm} disabled={busy || checking || !preview || preview.json !== json} primary>{t("确认导入")}</Action>
  </>}>
    <p className="mg-muted">{t("粘贴 mcpServers、servers 或单个服务器配置。")}</p>
    <Field label={t("MCP 配置 JSON")}>
      <textarea rows={18} className="mg-code" spellCheck={false} value={json} disabled={busy} onChange={(e) => edit(e.target.value)}
        placeholder={'{\n  "mcpServers": {\n    "context7": {\n      "command": "npx",\n      "args": ["-y", "@upstash/context7-mcp"]\n    }\n  }\n}'} />
    </Field>
    {preview && <div className="mg-notice">
      <strong>{t("将导入：")}{preview.result.entries.map((entry) => entry.id).join(t("、"))}</strong>
      {preview.result.warnings.map((warning) => <p key={warning}>{warning}</p>)}
    </div>}
    {error && <p role="alert" className="mg-error">{error}</p>}
  </ManagementDrawer>;
}
