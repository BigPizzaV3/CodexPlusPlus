import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { AlertTriangle, ArrowRightLeft, Check, CheckCircle2, ChevronDown, ChevronRight, Copy, FolderOpen, Loader2, Play, RefreshCw, Square, Trash2, X } from "lucide-react";
import { appConfirm } from "./app-dialog";
import { TopbarActions } from "./TopbarActions";
import { AgentDiscussion } from "./AgentDiscussion";
import { AppSelect } from "./AppSelect";
import { Switch } from "./gateway-ui";
import { CxBadge, CxBanner, CxCard, CxRow, CxSection } from "./cx-layout";
import { AutoApproveSession } from "./agent-collaboration-auto-approve";
import { agentQueueState, DEFAULT_MAX_CONCURRENT_TASKS_LIMIT, normalizeConcurrency } from "./agent-collaboration-queue";
import { groupDisplayName, groupsForAgent, type GatewayResult } from "./gateway-model";
import { publishGatewayPayload, useGatewayPayload } from "./gateway-store";
import { intlLocale, t, tf } from "./i18n";
import { errorText, homePath } from "./lib/utils";
import { usePolling } from "./use-polling";
import { isWindowVisible } from "./window-visibility";
import "./AgentCollaborationPage.css";

// maxConcurrentTasks：同一 Agent 最多同时运行的任务数（1–4，默认 1），超出时排队（#2800）。
type AgentRole = "coordinator" | "worker" | "reviewer";
type Agent = { id: string; name: string; executable: string; enabled: boolean; model: string; reuseSavedAuth: boolean; maxConcurrentTasks: number };
type CollaborationConfig = { enabled: boolean; defaultAgentId: string; roleAgents?: Partial<Record<AgentRole, string>>; agents: Agent[]; maxRuntimeMinutes: number };
const defaultMaxRuntimeMinutes = 10;
const maxRuntimeMinutesLimit = 240;
type Integration = { status: "connected" | "not_connected" | "conflict"; message: string; home?: string; configPath?: string };
type CodexRuntime = {
  status: "ready" | "partial" | "unavailable" | "error";
  message: string;
  reloadSucceeded: boolean;
  toolsReady: boolean;
  toolCount: number;
  threadVerified: boolean;
  cacheRefreshed: boolean;
};
type TaskStatus = "awaiting_approval" | "queued" | "running" | "completed" | "failed" | "cancelled" | "interrupted";
type TaskRecord = {
  id: string;
  agentId: string;
  prompt: string;
  cwd: string;
  status: TaskStatus;
  answer: string;
  error: string;
  sessionId: string;
  parentTaskId?: string | null;
  createdAtMs: number;
  updatedAtMs: number;
  cancelRequested: boolean;
  progress: string;
  role?: AgentRole | null;
  roleMapped?: boolean;
  modelGroup?: string | null;
  cliModel?: string | null;
  requiresApproval?: boolean;
};
type Snapshot = {
  config: CollaborationConfig;
  tasks: TaskRecord[];
  submittedTaskId?: string;
  /** configuredMissing：已保存的路径不存在；recovered：已改用自动找到的 CLI（桌面版更新后哈希目录变化，#2751）。 */
  availability?: { id: string; available: boolean; path?: string | null; configuredMissing?: boolean; recovered?: boolean }[];
  integration?: Integration;
  runtime?: CodexRuntime;
  /** maxQueuedPerAgent：每个 Agent 最多排队的任务数（#2772）；maxConcurrentTasksLimit：并发上限的可选上界（#2800）。 */
  capabilities?: { maxQueuedPerAgent?: number; maxConcurrentTasksLimit?: number };
};
type RolePreview = { role: AgentRole; agent: Agent; path?: string | null };
const previewRole = (snapshot: Snapshot | null, role: AgentRole): RolePreview | null => {
  const id = snapshot?.config.roleAgents?.[role];
  const agent = snapshot?.config.agents.find((item) => item.id === id);
  return agent ? { role, agent, path: snapshot?.availability?.find((item) => item.id === id)?.path } : null;
};
type McpConfig = { codexToml: string; claudeJson: string; command: string; args: string[] };

const defaultConfig = (): CollaborationConfig => ({
  enabled: false,
  defaultAgentId: "deepseek",
  agents: [
    { id: "codex", name: "Codex", executable: "", enabled: false, model: "", reuseSavedAuth: false, maxConcurrentTasks: 1 },
    { id: "deepseek", name: "DeepSeek Harness", executable: "", enabled: false, model: "", reuseSavedAuth: false, maxConcurrentTasks: 1 },
    { id: "claude", name: "Claude Code", executable: "", enabled: false, model: "", reuseSavedAuth: false, maxConcurrentTasks: 1 },
    { id: "antigravity", name: "Google Antigravity", executable: "", enabled: false, model: "", reuseSavedAuth: false, maxConcurrentTasks: 1 },
    { id: "workbuddy", name: "WorkBuddy Code", executable: "", enabled: false, model: "", reuseSavedAuth: false, maxConcurrentTasks: 1 },
    { id: "trae", name: "TRAE CLI", executable: "", enabled: false, model: "", reuseSavedAuth: false, maxConcurrentTasks: 1 },
  ],
  maxRuntimeMinutes: defaultMaxRuntimeMinutes,
});
const statusLabels: Record<TaskStatus, string> = {
  get awaiting_approval() { return t("待批准"); },
  get queued() { return t("排队中"); },
  get running() { return t("执行中"); },
  get completed() { return t("已完成"); },
  get failed() { return t("失败"); },
  get cancelled() { return t("已取消"); },
  get interrupted() { return t("已中断"); },
};
const statusLabel = (status: TaskStatus) => statusLabels[status] ?? status;
const unfinished = (task: TaskRecord) => task.status === "awaiting_approval" || task.status === "queued" || task.status === "running";
const roleLabels: Record<AgentRole, string> = {
  get coordinator() { return t("协调者"); },
  get worker() { return t("执行者"); },
  get reviewer() { return t("审查者"); },
};
const absolutePath = (value: string) => /^(?:\/|[a-zA-Z]:[\\/]|\\\\)/.test(value.trim());
const runtimeReady = (runtime?: CodexRuntime | null) => runtime?.status === "ready"
  && runtime.reloadSucceeded === true && runtime.toolsReady === true && runtime.cacheRefreshed === true;
// 旧版本快照和默认关闭的认证字段可能省略，读取后补齐，保存时发送完整配置。
const copyConfig = (config: CollaborationConfig): CollaborationConfig => ({
  ...config,
  defaultAgentId: config.defaultAgentId || "deepseek",
  maxRuntimeMinutes: Number.isInteger(config.maxRuntimeMinutes) && config.maxRuntimeMinutes > 0
    ? config.maxRuntimeMinutes : defaultMaxRuntimeMinutes,
  agents: config.agents.map((agent) => ({ ...agent, model: agent.model || "", reuseSavedAuth: agent.reuseSavedAuth === true, maxConcurrentTasks: normalizeConcurrency(agent.maxConcurrentTasks) })),
});
const formatTime = (value: number) => Number.isFinite(value) && value > 0
  ? new Date(value).toLocaleString(intlLocale(), { month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", hour12: false })
  : "—";

export function AgentCollaborationPage({ defaultCwd = "" }: { defaultCwd?: string } = {}) {
  // 只用来把模型组 id 显示成组名：读侧栏共用的网关数据，不另起快速轮询（60 秒只是兜底）。
  const payload = useGatewayPayload(60_000);
  /** 子 Agent 列表里展开的那一个（空 = 全部收起）。 */
  const [discussion, setDiscussion] = useState(false);
  const [openAgentId, setOpenAgentId] = useState("");
  const [snapshot, setSnapshot] = useState<Snapshot | null>(null);
  const [runtime, setRuntime] = useState<CodexRuntime | null>(null);
  const [draft, setDraft] = useState<CollaborationConfig>(defaultConfig);
  // 运行上限输入框保留原始文本：输入过程中的空值或「1」→「15」这类中间态不能立刻钳制，
  // 否则删掉一位就跳回 10 或 1，无法正常改数。合法时才写进草稿，失焦时还原成草稿值。
  const [runtimeText, setRuntimeText] = useState(String(defaultMaxRuntimeMinutes));
  const [dirty, setDirty] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [busy, setBusy] = useState("");
  const [autoApprove, setAutoApprove] = useState<"off" | "starting" | "on">("off");
  const [readError, setReadError] = useState("");
  const [actionError, setActionError] = useState("");
  const [notice, setNotice] = useState("");
  const [agentId, setAgentId] = useState("");
  const [cwd, setCwd] = useState(defaultCwd);
  const [prompt, setPrompt] = useState("");
  const [selectedId, setSelectedId] = useState("");
  const [batchMode, setBatchMode] = useState(false);
  const [checkedIds, setCheckedIds] = useState<string[]>([]);
  const [continuation, setContinuation] = useState<TaskRecord | null>(null);
  const pinnedTaskId = useRef<string | null>(null);
  const selectContinuation = (task: TaskRecord | null) => {
    pinnedTaskId.current = task?.id ?? null;
    setContinuation(task);
  };
  const [taskRole, setTaskRole] = useState<AgentRole>("worker");
  const [rolePreview, setRolePreview] = useState<RolePreview | null>(null);
  const [taskModelGroup, setTaskModelGroup] = useState("");
  const [routingBusy, setRoutingBusy] = useState(false);
  const [mcpConfig, setMcpConfig] = useState<McpConfig | null>(null);
  const [mcpLoading, setMcpLoading] = useState(false);
  const [mcpError, setMcpError] = useState("");
  const [copied, setCopied] = useState("");
  const [debugOpen, setDebugOpen] = useState(false);
  const promptRef = useRef<HTMLTextAreaElement>(null);
  const mounted = useRef(false);
  const lifecycle = useRef(0);
  const requestSequence = useRef(0);
  const readInFlight = useRef(false);
  const busyRef = useRef(false);
  const dirtyRef = useRef(false);
  const mcpInFlight = useRef(false);
  const approval = useRef<AutoApproveSession | null>(null);
  const stopAutoApprove = useCallback(() => {
    if (!approval.current) return;
    approval.current = null;
    setAutoApprove("off");
    setNotice("");
  }, []);

  const applySnapshot = useCallback((next: Snapshot, saved = false) => {
    const normalized = { ...next, config: copyConfig(next.config) };
    if (approval.current && !approval.current.matches(normalized.config, dirtyRef.current)) stopAutoApprove();
    setSnapshot(normalized);
    // 轮询可以撤销已过期的选择，只有用户重新选择才能确认新的执行器。
    setRolePreview((current) => current && JSON.stringify(current) === JSON.stringify(previewRole(normalized, current.role)) ? current : null);
    // 普通快照不触发运行时检查，也不能抹掉用户最近一次显式刷新的结果。
    if (saved) setRuntime(null);
    else if (next.runtime) setRuntime(next.runtime);
    // 后台轮询只更新执行状态，保留用户尚未保存的配置。
    if (saved || !dirtyRef.current) {
      setDraft(copyConfig(normalized.config));
      dirtyRef.current = false;
      setDirty(false);
    }
    setSelectedId((current) => next.tasks.some((task) => task.id === current)
      ? current : [...next.tasks].sort((a, b) => b.createdAtMs - a.createdAtMs)[0]?.id ?? "");
    const deletableSet = new Set(next.tasks.filter((task) => !unfinished(task)).map((task) => task.id));
    setCheckedIds((current) => current.filter((id) => deletableSet.has(id)));
  }, [stopAutoApprove]);

  const refresh = useCallback(async () => {
    if (!mounted.current || readInFlight.current || busyRef.current) return;
    const epoch = lifecycle.current;
    const sequence = ++requestSequence.current;
    readInFlight.current = true;
    setRefreshing(true);
    try {
      const next = await invoke<Snapshot>("agent_collaboration_request", {
        action: "snapshot", payload: {}, pinnedTaskId: pinnedTaskId.current,
      });
      if (!mounted.current || lifecycle.current !== epoch || sequence !== requestSequence.current) return;
      applySnapshot(next);
      setReadError("");
    } catch (error) {
      if (mounted.current && lifecycle.current === epoch && sequence === requestSequence.current) setReadError(errorText(error));
    } finally {
      if (mounted.current && lifecycle.current === epoch) {
        readInFlight.current = false;
        setRefreshing(false);
      }
    }
  }, [applySnapshot]);

  useEffect(() => {
    mounted.current = true;
    lifecycle.current += 1;
    readInFlight.current = false;
    busyRef.current = false;
    mcpInFlight.current = false;
    void refresh();
    return () => {
      approval.current = null;
      mounted.current = false;
      lifecycle.current += 1;
      requestSequence.current += 1;
    };
  }, [refresh]);

  const hasUnfinishedTasks = snapshot?.tasks.some(unfinished) ?? false;
  const hasRunnableTasks = snapshot?.tasks.some((task) => task.status === "queued" || task.status === "running") ?? false;
  const hasApprovalPending = snapshot?.tasks.some((task) => task.status === "awaiting_approval") ?? false;
  const autoApproveActive = autoApprove === "on";
  useEffect(() => {
    if (hasUnfinishedTasks) setDebugOpen(true);
  }, [hasUnfinishedTasks]);
  // 空闲时也接收其他 MCP 客户端提交的任务，发现活跃任务后缩短刷新间隔；窗口不可见时暂停，重新可见时补一轮。
  usePolling(refresh, hasUnfinishedTasks || autoApproveActive ? 2000 : 10000, { immediate: false });

  const mutate = async (action: string, payload: unknown, onSuccess?: (next: Snapshot) => void, session?: AutoApproveSession): Promise<boolean> => {
    if (!mounted.current || busyRef.current) return false;
    busyRef.current = true;
    const epoch = lifecycle.current;
    // 写操作开始后，之前的只读响应即使较晚到达也不能覆盖新状态。
    const sequence = ++requestSequence.current;
    setBusy(action);
    setActionError("");
    setNotice("");
    const refreshesCodex = action === "connect_codex" || action === "refresh_codex";
    if (refreshesCodex) setRuntime(null);
    try {
      const next = await invoke<Snapshot>("agent_collaboration_request", {
        action, payload, pinnedTaskId: pinnedTaskId.current,
        ...(action === "submit_by_role" && rolePreview ? { rolePreview } : {}),
      });
      if (!mounted.current || lifecycle.current !== epoch || sequence !== requestSequence.current) return false;
      if (session && session !== approval.current) return false;
      applySnapshot(next, action === "save_config");
      setReadError("");
      // 应用快照时如果发现配置变化，会关闭本轮自动批准。
      if (!session || session === approval.current) onSuccess?.(next);
      return true;
    } catch (error) {
      if (mounted.current && lifecycle.current === epoch && (!session || session === approval.current)) {
        setActionError(errorText(error));
        if (refreshesCodex) setRuntime({ status: "error", message: errorText(error), reloadSucceeded: false, toolsReady: false, toolCount: 0, threadVerified: false, cacheRefreshed: false });
      }
      return false;
    } finally {
      if (mounted.current && lifecycle.current === epoch) {
        busyRef.current = false;
        setBusy("");
      }
    }
  };

  const markConfigDirty = () => {
    stopAutoApprove();
    dirtyRef.current = true;
    setDirty(true);
    setNotice("");
  };
  const editConfig = (next: CollaborationConfig) => {
    markConfigDirty();
    setDraft(next);
  };
  useEffect(() => { setRuntimeText(String(draft.maxRuntimeMinutes)); }, [draft.maxRuntimeMinutes]);
  const parsedRuntimeMinutes = (text: string) => {
    const trimmed = text.trim();
    if (!/^\d+$/.test(trimmed)) return null;
    const value = Number(trimmed);
    return value >= 1 && value <= maxRuntimeMinutesLimit ? value : null;
  };
  const editRuntimeText = (text: string) => {
    setRuntimeText(text);
    const value = parsedRuntimeMinutes(text);
    if (value === null) {
      markConfigDirty();
      return;
    }
    if (value !== draft.maxRuntimeMinutes) editConfig({ ...draft, maxRuntimeMinutes: value });
  };
  const editAgent = (id: string, patch: Partial<Agent>, save = false) => {
    const roleAgents = patch.enabled === false
      ? Object.fromEntries(Object.entries(draft.roleAgents ?? {}).filter(([, target]) => target !== id))
      : draft.roleAgents;
    editConfig({ ...draft, roleAgents, agents: draft.agents.map((agent) => agent.id === id ? { ...agent, ...patch } : agent) });
    if (save) requestSave();
  };
  const setRoleAgent = (role: AgentRole, id: string) => {
    const roleAgents = { ...draft.roleAgents };
    if (id) roleAgents[role] = id;
    else delete roleAgents[role];
    editConfig({ ...draft, roleAgents });
    requestSave();
  };
  const toggleAgent = async (agent: Agent) => {
    if (agent.enabled && Object.values(draft.roleAgents ?? {}).includes(agent.id)) {
      if (!(await appConfirm(tf("停用 {0} 会同时清除指向它的角色映射。继续吗？", [agent.name]), {
        title: t("停用执行器"), confirmText: t("停用"),
      }))) return;
    }
    if (!agent.enabled) setOpenAgentId(agent.id);
    editAgent(agent.id, { enabled: !agent.enabled }, true);
  };
  const roleRouting = payload?.gateway.multiAgentRouting ?? {
    enabled: false, routeCodexCliTasks: false, coordinatorGroup: "", workerGroup: "", reviewerGroup: "",
  };
  const roleGroupOptions = [
    { value: "", label: t("未设置") },
    ...groupsForAgent(payload, "codex").filter((group) => !group.disabled)
      .map((group) => ({ value: group.id, label: group.name || group.id })),
  ];
  const saveRoleRouting = async (routing: typeof roleRouting) => {
    if (!payload || routingBusy) return;
    stopAutoApprove();
    setRoutingBusy(true);
    setActionError("");
    setNotice("");
    try {
      const result = await invoke<GatewayResult>("save_gateway_multi_agent_routing", { routing });
      if (result.status !== "ok") throw new Error(result.message || "保存角色模型路由失败");
      publishGatewayPayload(result);
      setNotice("角色模型路由已保存；重启 Codex Desktop 后加载角色 agent_type。");
    } catch (error) {
      setActionError(errorText(error));
    } finally {
      setRoutingBusy(false);
    }
  };
  // 即改即存：开关和下拉改完立刻保存，文本框在失焦时保存；正在保存时排到保存结束后再存一次。
  const saveRequested = useRef(false);
  const [saveTick, setSaveTick] = useState(0);
  const requestSave = () => { saveRequested.current = true; setSaveTick((tick) => tick + 1); };
  const saveConfig = async (silent = false): Promise<boolean> => {
    const invalid = draft.agents.find((agent) => agent.executable.trim() && !absolutePath(agent.executable));
    if (invalid) { setActionError(tf("请填写 {0} 可执行文件的绝对路径。", [invalid.name])); return false; }
    if (parsedRuntimeMinutes(runtimeText) === null) {
      setActionError(tf("单个任务运行上限需填写 1 到 {0} 之间的整数分钟。", [maxRuntimeMinutesLimit]));
      return false;
    }
    return mutate("save_config", { ...draft, agents: draft.agents.map((agent) => ({ ...agent, executable: agent.executable.trim(), model: agent.model.trim() })) }, () => {
      if (!silent) setNotice(t("子 Agent 设置已保存。"));
      setMcpConfig(null);
      setCopied("");
    });
  };

  useEffect(() => {
    if (!saveRequested.current || busyRef.current || !snapshot) return;
    saveRequested.current = false;
    if (dirtyRef.current) void saveConfig(true);
    // saveConfig 每次渲染都是新的，只在请求保存或忙碌结束时触发。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [saveTick, busy, snapshot]);
  const saveOnBlur = () => { if (dirtyRef.current) requestSave(); };

  const tasks = [...(snapshot?.tasks ?? [])].sort((a, b) => b.createdAtMs - a.createdAtMs);
  const selected = tasks.find((task) => task.id === selectedId);
  const parent = continuation && tasks.find((task) => task.id === continuation.id);
  const canStartAutoApprove = snapshot?.config.enabled && draft.enabled && !dirty && !busy && !routingBusy;
  const toggleAutoApprove = async () => {
    if (approval.current) {
      stopAutoApprove();
      setNotice(t("已关闭自动批准。"));
      return;
    }
    if (!canStartAutoApprove || !snapshot || dirtyRef.current || busyRef.current) return;
    const session = new AutoApproveSession(snapshot.config);
    approval.current = session;
    setAutoApprove("starting");
    // 与写操作串行，淘汰点击前已在途的轮询。基线读取失败时保持关闭。
    const ok = await mutate("snapshot", {}, (next) => {
      session.initialize(next.tasks);
      setAutoApprove("on");
      setNotice(t("已开启自动批准。已有待批准任务仍需手动处理。"));
    }, session);
    if (!ok && approval.current === session) stopAutoApprove();
  };
  useEffect(() => {
    const session = approval.current;
    // 隐藏时轮询会暂停，已经发出的快照或批准请求仍可能返回。恢复可见后再按新快照领取。
    if (!session || !autoApproveActive || busy || busyRef.current || !snapshot || !isWindowVisible()) return;
    const id = session.takeNext(snapshot, dirtyRef.current);
    if (!id) return;
    void mutate("approve", { id }, () => setNotice(t("已自动批准任务，正在排队启动。")), session);
    // mutate 每次渲染都是新函数，这里只由活动状态、快照或忙碌状态变化触发。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [autoApproveActive, snapshot, busy]);
  const enabledAgents = snapshot?.config.agents.filter((agent) => agent.enabled) ?? [];
  const byRole = !continuation && agentId === "byRole";
  const mappedId = snapshot?.config.roleAgents?.[taskRole];
  const manualId = agentId || enabledAgents.find((agent) => agent.id === snapshot?.config.defaultAgentId)?.id || enabledAgents[0]?.id || "";
  const targetId = continuation?.agentId ?? (byRole ? rolePreview?.agent.id ?? "" : manualId);
  const submitting = busy === "submit" || busy === "submit_by_role";
  const targetAgent = enabledAgents.find((agent) => agent.id === targetId);
  const targetUnavailable = snapshot?.availability?.find((item) => item.id === targetId)?.available === false;
  // 同一 Agent 运行中的任务未达并发上限时直接启动，达到上限时排队、任一结束后按提交顺序启动；
  // 只有排队已满才禁止提交（#2772、#2800）。
  const reportedConcurrencyMax = snapshot?.capabilities?.maxConcurrentTasksLimit;
  const concurrencyMax = Number.isInteger(reportedConcurrencyMax) && (reportedConcurrencyMax as number) > 0
    ? reportedConcurrencyMax as number : DEFAULT_MAX_CONCURRENT_TASKS_LIMIT;
  const concurrencyLimit = (id: string) => normalizeConcurrency(snapshot?.config.agents.find((agent) => agent.id === id)?.maxConcurrentTasks);
  const targetQueue = agentQueueState(tasks, targetId, snapshot?.capabilities?.maxQueuedPerAgent, concurrencyLimit(targetId));
  const targetCwd = continuation?.cwd ?? cwd;
  // 并发任务共用工作目录时只提示、不阻止（#2800）。
  const trimmedCwd = (value: string) => value.trim().replace(/[\\/]+$/, "");
  const sameCwdRunning = targetCwd.trim() ? tasks.filter((task) => task.status === "running" && trimmedCwd(task.cwd) === trimmedCwd(targetCwd)).length : 0;
  const formDisabledReason = !snapshot ? t("正在读取协作配置。")
    : !snapshot.config.enabled ? t("请先启用外部子 Agent 并保存设置。")
    : byRole && dirty ? t("请先保存角色执行器设置。")
    : byRole && !mappedId ? t("该角色未配置执行器，请先配置或手动选择。")
    : byRole && (!rolePreview || rolePreview.role !== taskRole) ? t("角色执行器未设置或已变化，请刷新后重新确认")
    : continuation && (!parent || parent.status !== "completed" || !parent.sessionId || parent.sessionId !== continuation.sessionId
      || parent.agentId !== continuation.agentId || parent.cwd !== continuation.cwd) ? t("该任务目前无法续聊，请创建新任务。")
    : targetId && !targetAgent ? t("所选执行器未启用，请重新选择。")
    : !targetAgent ? t("请先启用至少一个 CLI 并保存配置。")
    : targetUnavailable ? t("目标 CLI 的可执行文件不可用，请检查路径并保存。")
    : targetQueue.full ? tf("此 Agent 的排队任务已达上限（{0} 个），请等待前面的任务结束或取消部分排队任务。", [targetQueue.limit])
    : "";
  const agentName = (id: string) => snapshot?.config.agents.find((agent) => agent.id === id)?.name ?? id;
  // 任务列表顶部按 Agent 汇总并发与排队情况（#2800）：只列出有未结束任务的 Agent。
  const agentLoads = (snapshot?.config.agents ?? [])
    .map((agent) => ({ agent, state: agentQueueState(tasks, agent.id, snapshot?.capabilities?.maxQueuedPerAgent, concurrencyLimit(agent.id)) }))
    .filter(({ state }) => state.active > 0);
  const runtimeRefreshing = busy === "connect_codex" || busy === "refresh_codex";
  const runtimeSucceeded = runtimeReady(runtime);
  const connectCodex = async () => {
    if (dirtyRef.current && !(await saveConfig(true))) return;
    await mutate("connect_codex", {}, (next) => {
      if (next.integration?.status === "connected") {
        setNotice(runtimeReady(next.runtime)
          ? t("已接入配置，Codex 工具已刷新。刷新后的工具从下一轮消息起可用。")
          : t("已接入配置；运行中的 Codex 工具是否已刷新，请查看下方运行状态。"));
      } else {
        setActionError(next.integration?.message || t("尚未完成 Codex 接入，请检查配置后重试。"));
      }
    });
  };
  const refreshCodex = async () => {
    if (dirtyRef.current && !(await saveConfig(true))) return;
    await mutate("refresh_codex", {}, (next) => {
      if (runtimeReady(next.runtime)) setNotice(t("Codex 工具已刷新。刷新后的工具从下一轮消息起可用。"));
      else if (!next.runtime) setActionError(t("未取得 Codex 工具刷新结果，请重试或手动重新加载 MCP。"));
    });
  };
  const pickWorkDir = async () => {
    try {
      const picked = await openDialog({ directory: true, multiple: false, title: t("选择工作目录") });
      const selectedPath = Array.isArray(picked) ? picked[0] : picked;
      if (typeof selectedPath === "string" && mounted.current) setCwd(selectedPath);
    } catch (error) {
      if (mounted.current) setActionError(errorText(error));
    }
  };

  const submitTask = (event: FormEvent) => {
    event.preventDefault();
    if (busyRef.current || formDisabledReason) return;
    if (!absolutePath(targetCwd)) { setActionError(t("请填写工作目录的绝对路径。")); return; }
    if (!prompt.trim()) { setActionError(t("请填写要交给 Agent 的任务。")); return; }
    void mutate(byRole ? "submit_by_role" : "submit", {
      agentId: targetId,
      prompt: prompt.trim(),
      cwd: targetCwd.trim(),
      role: taskRole,
      ...(targetAgent?.id === "codex" && roleRouting.routeCodexCliTasks && taskModelGroup ? { modelGroup: taskModelGroup } : {}),
      requiresApproval: byRole,
      ...(continuation ? { continueTaskId: continuation.id } : {}),
    }, (next) => {
      setSelectedId(next.submittedTaskId ?? "");
      setPrompt("");
      selectContinuation(null);
      setCwd(targetCwd);
      setNotice(byRole ? t("任务已提交，等待批准。") : targetQueue.willQueue ? t("任务已提交并进入排队，前面的任务结束后自动启动。") : t("任务已提交，可在下方查看执行状态。"));
    });
  };
  const approveSelected = async (task: TaskRecord) => {
    const approved = () => setNotice(t("任务已批准，正在排队启动。"));
    if (task.cliModel == null) {
      await mutate("approve", { id: task.id }, approved);
      return;
    }
    const accepted = await appConfirm(
      tf("将问题发送给 {0} 的 {1}。使用该 CLI 的本机登录，可能消耗积分或产生费用。仅发送已核对的内容。", [agentName(task.agentId), task.cliModel]),
      { title: t("单次模型问答"), confirmText: t("批准并启动") },
    );
    if (accepted) {
      await mutate("approve_model", { id: task.id, agentId: task.agentId, model: task.cliModel }, approved);
    }
  };

  const continueTask = (task: TaskRecord) => {
    selectContinuation(task);
    setRolePreview(null);
    setAgentId(task.agentId);
    setCwd(task.cwd);
    setPrompt("");
    setTaskRole(task.role ?? "worker");
    setTaskModelGroup(task.modelGroup ?? "");
    setActionError("");
    setNotice("");
    promptRef.current?.focus();
  };
  const loadMcpConfig = async () => {
    if (mcpInFlight.current) return;
    mcpInFlight.current = true;
    const epoch = lifecycle.current;
    setMcpLoading(true);
    setMcpError("");
    setCopied("");
    try {
      const result = await invoke<McpConfig>("agent_collaboration_request", { action: "mcp_config", payload: {} });
      if (mounted.current && lifecycle.current === epoch) setMcpConfig(result);
    } catch (error) {
      if (mounted.current && lifecycle.current === epoch) setMcpError(errorText(error));
    } finally {
      if (mounted.current && lifecycle.current === epoch) {
        mcpInFlight.current = false;
        setMcpLoading(false);
      }
    }
  };
  const copyText = async (value: string, label: string) => {
    const epoch = lifecycle.current;
    try {
      await navigator.clipboard.writeText(value);
      if (mounted.current && lifecycle.current === epoch) { setCopied(label); setMcpError(""); }
    } catch (error) {
      if (mounted.current && lifecycle.current === epoch) setMcpError(tf("复制失败：{0}", [errorText(error)]));
    }
  };

  const saveState = busy === "save_config" ? t("正在保存…") : dirty ? t("未保存的修改会在失焦后保存") : t("改动会自动保存");
  const integrationStatus = snapshot?.integration?.status;
  const runtimeTitle = runtimeRefreshing ? t("正在刷新 Codex 工具…") : runtimeSucceeded ? t("Codex 工具已刷新") : runtime?.status === "unavailable" ? t("暂未连接到 Codex 运行时") : runtime?.status === "error" ? t("工具刷新失败") : runtime?.toolsReady ? t("子 Agent 工具已就绪，列表待确认") : runtime ? t("工具刷新尚未完成") : t("尚未检查运行中的 Codex 工具");
  const runtimeTone = runtimeRefreshing ? "neutral" : runtimeSucceeded ? "ok" : runtime?.status === "error" ? "danger" : runtime ? "warn" : "neutral";
  const draftEnabledAgents = draft.agents.filter((agent) => agent.enabled);
  const defaultUnavailable = draft.enabled && !draftEnabledAgents.some((agent) => agent.id === draft.defaultAgentId);
  const banner = readError ? tf("读取协作状态失败：{0}", [readError]) : actionError ? tf("操作失败：{0}", [actionError]) : "";

  // 参照 Cursor 设置页：一排示例提示（胶囊）→ 常规设置一张卡 → 每个子 Agent 一张卡 → 接入 Codex 一张卡 → 调试与任务记录（收起）。
  // 设置即改即存，不再有「保存配置」按钮。
  return <div className="mg-page agent-collaboration-page cx-collab-page">
    <TopbarActions>
      <button className="cx-secondary" type="button" onClick={() => void refresh()} disabled={refreshing || Boolean(busy)}>
        <RefreshCw size={14} className={refreshing ? "agent-collaboration-spin" : ""} />{refreshing ? t("刷新中…") : t("刷新")}
      </button>
    </TopbarActions>
    <div className="tp-tabs collaboration-mode" role="group" aria-label={t("协作方式")}>
      <button type="button" aria-pressed={!discussion} data-active={!discussion} onClick={() => setDiscussion(false)}>
        {t("委派任务")}{hasUnfinishedTasks ? ` · ${t("执行中")}` : ""}
      </button>
      <button type="button" aria-pressed={discussion} data-active={discussion} onClick={() => { stopAutoApprove(); setDiscussion(true); }}>{t("多模型讨论")}</button>
    </div>
    {/* 两个面板保持挂载，切换时不丢任务草稿或已经收到的回答。 */}
    <div className="agent-collaboration-content" hidden={!discussion}>
      <AgentDiscussion models={payload?.agents.find(agent => agent.agent === "codex" && agent.enabled)?.models ?? []} />
    </div>
    <div className="agent-collaboration-content" hidden={discussion} aria-busy={!snapshot && refreshing}>
      <div className="agent-collaboration-examples cx-collab-examples" aria-label={t("在 Codex 对话中的用法")}
        title={`${t("在 Codex 对话里调用外部子 Agent，结果由 Codex 在原对话中汇总。")}\n${t("外部 CLI 子 Agent，不接管已经打开的桌面会话。")}`}>
        <span>{t("“让 DeepSeek 实现这个功能”")}</span><span>{t("“让 Claude Code 审核这次改动”")}</span><span>{t("“交给默认子 Agent 调查这个报错”")}</span>
      </div>

      {/* 顶部最多一条提示：出错优先，其次是刚完成的操作。 */}
      {banner ? <div role="alert"><CxBanner icon={<AlertTriangle />} title={banner} tone="warn" /></div>
        : notice ? <p className="cx-set-notice" role="status"><CheckCircle2 size={14} />{notice}</p> : null}
      {!snapshot && refreshing && <p className="agent-collaboration-loading" role="status"><Loader2 size={15} className="agent-collaboration-spin" />{t("正在读取协作配置…")}</p>}

      <CxSection aside={<span role="status">{saveState}</span>} title={t("常规")}>
        <CxCard>
          <CxRow detail={t("在 Codex 对话中把任务交给外部 CLI。默认关闭。")} title={t("启用外部子 Agent")}>
            <Switch disabled={!snapshot || busy === "save_config"} label={t("启用外部子 Agent")} on={draft.enabled} onToggle={() => { editConfig({ ...draft, enabled: !draft.enabled }); requestSave(); }} />
          </CxRow>
          <CxRow
            badges={defaultUnavailable ? <CxBadge tone="warn" title={t("所选默认子 Agent 尚未启用，默认分派不可用；仍可点名调用其他已启用的子 Agent。")}>{t("未启用")}</CxBadge> : null}
            detail={t("说“交给默认子 Agent”时使用")}
            title={t("默认子 Agent")}
            tooltip={t("说“交给默认子 Agent”时使用此选择；直接说“让 DeepSeek”或“让 Claude Code”时使用指定的子 Agent。")}
          >
            <AppSelect ariaLabel={t("默认子 Agent")} className="cx-set-select" disabled={!snapshot || busy === "save_config"} id="agent-collaboration-default" onChange={(next) => { editConfig({ ...draft, defaultAgentId: next }); requestSave(); }} options={draft.agents.map((agent) => ({ value: agent.id, label: agent.enabled ? agent.name : tf("{0}（未启用）", [agent.name]) }))} size="sm" value={draft.defaultAgentId} />
          </CxRow>
          <CxRow detail={tf("超过上限的任务会被终止（1–{0} 分钟，默认 {1}）", [maxRuntimeMinutesLimit, defaultMaxRuntimeMinutes])} title={t("单个任务运行上限")}>
            <label className="gw-unit-input" htmlFor="agent-collaboration-runtime">
              <input id="agent-collaboration-runtime" type="number" min={1} max={maxRuntimeMinutesLimit} step={1} value={runtimeText} disabled={!snapshot || busy === "save_config"} aria-invalid={parsedRuntimeMinutes(runtimeText) === null} onChange={(event) => editRuntimeText(event.target.value)} onBlur={() => { if (parsedRuntimeMinutes(runtimeText) === null) setRuntimeText(String(draft.maxRuntimeMinutes)); saveOnBlur(); }} />
              <span>{t("分钟")}</span>
            </label>
          </CxRow>
          <CxRow
            badges={autoApprove !== "off" ? <CxBadge tone="warn">{autoApproveActive ? t("仅本页有效") : t("正在读取任务…")}</CxBadge> : null}
            detail={t("默认关闭。仅自动批准开启后新到的任务，已有任务仍需手动处理。修改协作设置或离开委派任务页会关闭此开关。")}
            title={t("自动批准后续任务")}
            tooltip={t("适用于所有客户端的委派任务。跳过逐条检查后，任务可能修改文件并消耗模型额度。关闭开关不会撤回已发出的批准请求。")}
          >
            <Switch
              disabled={autoApprove === "off" && !canStartAutoApprove}
              label={t("自动批准后续任务")}
              on={autoApprove !== "off"}
              onToggle={toggleAutoApprove}
            />
          </CxRow>
        </CxCard>
      </CxSection>

      <CxSection title={t("按角色选择执行器")}>
        <CxCard>
          {(Object.keys(roleLabels) as AgentRole[]).map((role) => {
            const id = draft.roleAgents?.[role] ?? "";
            const unavailable = id && (!draftEnabledAgents.some((agent) => agent.id === id)
              || snapshot?.availability?.find((item) => item.id === id)?.available === false);
            return <CxRow key={role} title={roleLabels[role]}
              badges={unavailable ? <CxBadge tone="warn">{t("执行器不可用")}</CxBadge> : null}>
              <AppSelect
                ariaLabel={tf("{0}执行器", [roleLabels[role]])}
                className="cx-set-select"
                disabled={!snapshot || busy === "save_config" || (!draftEnabledAgents.length && !id)}
                onChange={(next) => setRoleAgent(role, next)}
                options={[{ value: "", label: t("未设置") }, ...draftEnabledAgents.map((agent) => ({ value: agent.id, label: agent.name }))]}
                placeholder={id}
                size="sm"
                value={id}
              />
            </CxRow>;
          })}
          <p className="agent-collaboration-hint">{t("未点名的委派按指定角色选择已启用的 CLI，未设置的角色沿用默认子 Agent。点名和手动选择优先，按角色选择的任务需批准后才会启动。")}</p>
        </CxCard>
      </CxSection>

      <CxSection title={t("模型分工")}>
        <CxCard>
          <CxRow
            detail={t("为 Codex Desktop 注册协调、执行和审查 agent_type；新建的原生子 agent 按角色组路由。")}
            title={t("启用角色模型路由")}
          >
            <Switch
              disabled={!payload || routingBusy}
              label={t("启用角色模型路由")}
              on={roleRouting.enabled}
              onToggle={() => void saveRoleRouting({ ...roleRouting, enabled: !roleRouting.enabled })}
            />
          </CxRow>
          <CxRow
            detail={t("只影响经 Codex++ 委派工具启动的 Codex CLI 任务；按下方角色组选择模型。")}
            title={t("Codex CLI 子任务经 Gateway 路由")}
          >
            <Switch
              disabled={!payload || routingBusy}
              label={t("Codex CLI 子任务经 Gateway 路由")}
              on={roleRouting.routeCodexCliTasks}
              onToggle={() => void saveRoleRouting({ ...roleRouting, routeCodexCliTasks: !roleRouting.routeCodexCliTasks })}
            />
          </CxRow>
          {([
            ["coordinatorGroup", t("协调者模型组"), t("协调与综合任务；主对话仍尊重当前会话显式选择。")],
            ["workerGroup", t("执行者模型组"), t("常规实现和明确的执行任务。")],
            ["reviewerGroup", t("审查者模型组"), t("代码审查、安全审计和高风险变更复核。")],
          ] as const).map(([key, title, detail]) => (
            <CxRow key={key} detail={detail} title={title}>
              <AppSelect
                ariaLabel={title}
                className="cx-set-select"
                disabled={!payload || routingBusy}
                onChange={(value) => void saveRoleRouting({ ...roleRouting, [key]: value })}
                options={roleGroupOptions}
                size="sm"
                value={roleRouting[key]}
              />
            </CxRow>
          ))}
          <p className="agent-collaboration-hint">{t("启用前需给三种角色都选有效模型组并接入 Codex Gateway。保存后重启 Codex Desktop；未标角色的旧子线程沿用父回合模型。")}</p>
        </CxCard>
      </CxSection>

      {/* 所有子 Agent 在一张卡里，一行一个：开关就地启用；点行展开它的路径、模型和并发（只有启用的能展开，一次展开一个）。 */}
      <CxSection count={draftEnabledAgents.length} title={<span title={t("选择可调用的 CLI 与默认模型。CLI 路径留空时自动查找已安装的程序。路径检测只确认 CLI 文件存在，登录状态在执行任务时验证。")}>{t("子 Agent")}</span>}>
        <CxCard className="cx-collab-agents">
        {draft.agents.map((agent) => {
          const savedAgent = snapshot?.config.agents.find((item) => item.id === agent.id);
          const savedPath = savedAgent?.executable === agent.executable.trim();
          const availability = savedPath ? snapshot?.availability?.find((item) => item.id === agent.id) : undefined;
          const available = availability?.available;
          const stateText = !savedPath ? t("路径尚未保存") : availability?.recovered ? t("已保存的路径已失效（桌面版更新后版本目录会变化），本次自动使用当前 CLI；清空路径保存可一直自动查找") : available === true ? t("已找到 CLI 文件") : availability?.configuredMissing ? t("已保存的路径不存在；清空路径保存可自动查找，或重新填写") : available === false ? t("未找到 CLI 文件") : agent.executable.trim() ? t("已配置，执行任务时验证") : t("留空自动查找已安装的 CLI");
          const stateTone = available === false || availability?.configuredMissing ? "warn" : available === true && !availability?.recovered ? "ok" : availability?.recovered ? "warn" : "neutral";
          const expanded = agent.enabled && openAgentId === agent.id;
          const clientHint = agent.id === "workbuddy"
            ? t("用 codebuddy 在指定目录回答问题，禁用内置工具。任务交给该 CLI，按其登录账户和模型计费。")
            : agent.id === "trae"
              ? t("用 traecli 在指定目录做只读分析。任务交给该 CLI，按其登录账户和模型计费。")
              : null;
          const summary = [groupDisplayName(payload, agent.model) ?? (agent.model.trim() || (agent.id === "deepseek" ? "" : t("默认模型"))), agent.maxConcurrentTasks > 1 ? tf("同时 {0} 个", [agent.maxConcurrentTasks]) : ""].filter(Boolean).join(" · ");
          return <div className="cx-collab-agent" data-open={expanded || undefined} key={agent.id}>
            <CxRow
              badges={agent.enabled || available === false ? <CxBadge tone={stateTone} title={stateText}>{available === true && !availability?.recovered ? t("已找到 CLI") : available === false ? t("未找到 CLI") : availability?.recovered ? t("已自动改用当前 CLI") : !savedPath ? t("未保存") : t("待验证")}</CxBadge> : null}
              detail={!agent.enabled && clientHint ? clientHint : <>{availability?.path ? <code className="cx-set-path" title={availability.path}>{homePath(availability.path)}</code> : stateText}{agent.enabled && summary && !expanded ? <span className="cx-collab-summary"> · {summary}</span> : null}</>}
              muted={!agent.enabled}
              onClick={agent.enabled ? () => setOpenAgentId(expanded ? "" : agent.id) : undefined}
              title={agent.name}
            >
              <Switch disabled={!snapshot || busy === "save_config"} label={tf("启用 {0}", [agent.name])} on={agent.enabled} onToggle={() => void toggleAgent(agent)} />
              {agent.enabled ? (
                <button
                  aria-expanded={expanded}
                  aria-label={expanded ? tf("收起 {0} 设置", [agent.name]) : tf("展开 {0} 设置", [agent.name])}
                  className="mg-icon-button"
                  onClick={(event) => { event.stopPropagation(); setOpenAgentId(expanded ? "" : agent.id); }}
                  type="button"
                >
                  {expanded ? <ChevronDown aria-hidden="true" className="cx-set-chevron" /> : <ChevronRight aria-hidden="true" className="cx-set-chevron" />}
                </button>
              ) : <span className="cx-collab-chevron-space" />}
            </CxRow>
            {/* 关着的子 Agent 只留标题行；打开并展开后再显示它的路径、模型和并发。 */}
            {expanded ? <div className="cx-collab-agent-body">
              <CxRow
                detail={clientHint ? <>{clientHint} {t("其他 Agent 还可用 ask_model 指定模型单次提问。每次须手动批准，使用独立临时目录。")}</> : (agent.id === "antigravity" ? t("官方 agy CLI；协议在任务启动前检查，不是桌面快捷方式") : t("留空自动查找已安装的 CLI"))}
                title={t("可执行文件路径")}
              >
                <input className="cx-collab-input" id={`agent-collaboration-path-${agent.id}`} aria-label={tf("{0} 可执行文件路径", [agent.name])} value={agent.executable} disabled={!snapshot || busy === "save_config"} placeholder={availability?.path || t("自动查找")} spellCheck={false} autoCapitalize="off" autoCorrect="off" onChange={(event) => editAgent(agent.id, { executable: event.target.value })} onBlur={saveOnBlur} />
              </CxRow>
              <CxRow
                detail={agent.id === "deepseek" ? t("provider/model 格式；留空沿用默认模型") : t("留空沿用该 CLI 默认模型")}
                title={agent.id === "deepseek" ? t("模型路由") : t("模型")}
                tooltip={agent.id === "deepseek" ? t("使用 provider/model 格式。账户登录用 deepseek-account，API 密钥用 deepseek-official；留空沿用 headless 默认模型。") : undefined}
              >
                <input className="cx-collab-input" id={`agent-collaboration-model-${agent.id}`} aria-label={tf("{0} 模型", [agent.name])} value={agent.model} disabled={!snapshot || busy === "save_config"} placeholder={agent.id === "deepseek" ? "deepseek-account/deepseek-flash" : t("默认模型")} spellCheck={false} autoCapitalize="off" autoCorrect="off" onChange={(event) => editAgent(agent.id, { model: event.target.value })} onBlur={saveOnBlur} />
              </CxRow>
              <CxRow
                detail={t("超出时排队，按提交顺序启动")}
                title={t("同时执行任务数")}
                tooltip={t("同一 Agent 最多同时运行的任务数。超出时排队，任一任务结束后按提交顺序启动下一个；并发任务请使用不同的工作目录，避免互相修改相同文件。")}
              >
                <AppSelect ariaLabel={tf("{0} 同时执行任务数", [agent.name])} className="cx-set-select" disabled={!snapshot || busy === "save_config"} id={`agent-collaboration-concurrency-${agent.id}`} onChange={(next) => editAgent(agent.id, { maxConcurrentTasks: normalizeConcurrency(Number(next), concurrencyMax) }, true)} options={Array.from({ length: concurrencyMax }, (_, index) => ({ value: String(index + 1), label: index === 0 ? t("1（逐个执行，其余排队）") : String(index + 1) }))} size="sm" value={String(agent.maxConcurrentTasks)} />
              </CxRow>
              {agent.id === "deepseek" && <CxRow
                detail={t("由 dsh 自行读取，Codex++ 不读取或保存")}
                title={t("复用 DSH 已保存的登录与密钥")}
                tooltip={t("默认关闭。开启后由 dsh 自行读取已保存的认证，Codex++ 不读取或保存登录与密钥；不会自动选择桌面当前使用的模型。")}
              >
                <Switch disabled={!snapshot || busy === "save_config"} label={t("复用 DSH 已保存的登录与密钥")} on={agent.reuseSavedAuth} onToggle={() => editAgent(agent.id, { reuseSavedAuth: !agent.reuseSavedAuth }, true)} />
              </CxRow>}
            </div> : null}
          </div>;
        })}
        </CxCard>
      </CxSection>

      <CxSection title={<span title={t("接入会登记子 Agent 工具，并尝试在本机 Codex 中刷新。已登记配置可单独刷新工具。")}>{t("在 Codex 对话中使用")}</span>}>
        <CxCard className="agent-collaboration-integration">
          {(() => {
            const integrationBadge = !snapshot ? t("读取中") : integrationStatus === "connected" ? t("已接入配置") : integrationStatus === "conflict" ? t("接入配置有冲突") : t("尚未接入 Codex");
            const integrationMessage = snapshot?.integration?.message?.trim();
            return (
              <CxRow
                badges={<CxBadge tone={integrationStatus === "connected" ? "ok" : integrationStatus === "conflict" ? "warn" : "neutral"}>{integrationBadge}</CxBadge>}
                detail={integrationMessage && integrationMessage !== integrationBadge ? integrationMessage : t("保存子 Agent 设置后，点击“一键接入并刷新”。")}
                title={t("接入 Codex")}
                tooltip={snapshot?.integration?.home ? tf("Codex 配置目录：{0}", [snapshot.integration.home]) : snapshot?.integration?.configPath ? tf("Codex 配置文件：{0}", [snapshot.integration.configPath]) : undefined}
              >
            <button
              type="button"
              className="cx-primary"
              disabled={!snapshot || Boolean(busy)}
              onClick={() => void connectCodex()}
              title={!snapshot ? t("正在读取协作配置。") : busy ? t("正在执行其他操作，请稍候") : dirty ? t("将先自动保存当前设置，再接入并刷新 Codex 工具") : undefined}
            >
              {busy === "connect_codex" || busy === "save_config" ? <Loader2 size={15} className="agent-collaboration-spin" /> : <ArrowRightLeft size={15} />}
              {busy === "connect_codex" ? t("接入并刷新中…") : t("一键接入并刷新")}
            </button>
              </CxRow>
            );
          })()}
          <CxRow
            badges={<CxBadge tone={runtimeTone}>{runtimeTitle}</CxBadge>}
            detail={runtimeRefreshing ? t("正在重新加载本机 MCP 配置、检查子 Agent 工具并刷新列表缓存。") : runtime?.status === "unavailable" ? t("请用 Codex++ 启动或接管 Codex 后重试，也可在 Codex 中手动重新加载 MCP。") : runtime?.message || t("检查子 Agent 工具是否已在本机 Codex 中加载")}
            title={t("运行中的 Codex")}
            tooltip={[
              runtime && !runtimeRefreshing ? [
                runtime.reloadSucceeded ? t("MCP 已重载") : t("MCP 重载未确认"),
                runtime.toolsReady ? (runtime.toolCount > 0 ? tf("已找到子 Agent 工具（{0} 个）", [runtime.toolCount]) : t("已找到子 Agent 工具")) : t("子 Agent 工具未确认"),
                runtime.cacheRefreshed ? t("工具列表缓存已刷新") : t("工具列表刷新待确认"),
              ].join(" · ") : "",
              t("Codex 的 MCP 工具列表可能缓存约 5 分钟，刷新会重新加载配置并更新列表缓存。"),
              t("刷新后的工具从下一轮消息起可用，当前正在进行的回合不会中途增加工具。也可手动重新加载 MCP 或开启新对话。"),
            ].filter(Boolean).join("\n")}
          >
            <button
              type="button"
              className="cx-secondary"
              disabled={!snapshot || Boolean(busy)}
              onClick={() => void refreshCodex()}
              title={!snapshot ? t("正在读取协作配置。") : busy ? t("正在执行其他操作，请稍候") : dirty ? t("将先自动保存当前设置，再刷新 Codex 工具") : undefined}
            >
              {busy === "refresh_codex" ? <Loader2 size={14} className="agent-collaboration-spin" /> : <RefreshCw size={14} />}
              {busy === "refresh_codex" ? t("刷新中…") : t("刷新工具")}
            </button>
          </CxRow>
          <details className="cx-set-disclosure agent-collaboration-manual"><summary>{t("手动接入与配置导出")}<span className="cx-set-summary-hint">{t("也可以复制配置，合并到对应客户端的 MCP 设置后重新连接。")}</span></summary><div className="cx-set-block agent-collaboration-manual-body">
            <button type="button" className="cx-secondary" disabled={mcpLoading || !snapshot || Boolean(busy)} onClick={() => void loadMcpConfig()}>{mcpLoading ? <Loader2 size={14} className="agent-collaboration-spin" /> : <Copy size={14} />}{mcpLoading ? t("读取中…") : mcpConfig ? t("重新生成配置") : t("生成手动配置")}</button>
            {mcpError && <p className="agent-collaboration-error" role="alert">{mcpError}</p>}
            {copied && <p className="cx-set-notice" role="status"><CheckCircle2 size={14} />{tf("{0}已复制。", [copied])}</p>}
            {mcpConfig && <div className="agent-collaboration-mcp-configs">
              {[{ label: t("Codex 配置"), value: mcpConfig.codexToml }, { label: t("Claude 配置"), value: mcpConfig.claudeJson }].map((item) => <div className="agent-collaboration-mcp-code" key={item.label}><div><h3>{item.label}</h3><button type="button" className="cx-secondary" onClick={() => void copyText(item.value, item.label)}>{copied === item.label ? <Check size={14} /> : <Copy size={14} />}{t("复制")}</button></div><pre tabIndex={0} aria-label={item.label}>{item.value}</pre></div>)}
              <details className="agent-collaboration-mcp-command">
                <summary>{t("其他 MCP 客户端的启动参数")}</summary>
                <div className="agent-collaboration-mcp-code">
                  <div>
                    <span />
                    <button type="button" className="cx-secondary" onClick={() => void copyText(JSON.stringify({ command: mcpConfig.command, args: mcpConfig.args }, null, 2), t("启动参数"))}>
                      {copied === t("启动参数") ? <Check size={14} /> : <Copy size={14} />}{t("复制")}
                    </button>
                  </div>
                  <pre tabIndex={0} aria-label={t("其他 MCP 客户端的启动参数")}>{JSON.stringify({ command: mcpConfig.command, args: mcpConfig.args }, null, 2)}</pre>
                </div>
              </details>
            </div>}
          </div></details>
        </CxCard>
      </CxSection>

      <CxSection count={tasks.length} title={<span title={t("日常任务直接在 Codex 对话中交给子 Agent。这里用于检查执行情况，或单独发送调试任务。")}>{t("调试与任务记录")}</span>}>
      <details
        className="agent-collaboration-debug cx-collab-debug"
        open={debugOpen}
        onToggle={(event) => setDebugOpen(event.currentTarget.open)}
      ><summary>{hasRunnableTasks
        ? <span className="agent-collaboration-status" data-status="running">{t("有任务执行中")}</span>
        : hasApprovalPending
          ? <span className="agent-collaboration-status" data-status="awaiting_approval">{t("有任务待批准")}</span>
          : t("发送调试任务、查看任务结果")}</summary><div className="agent-collaboration-debug-body">
      <section className="agent-collaboration-section" aria-labelledby="agent-collaboration-create-title">
        <div className="agent-collaboration-section-head"><div><h2 id="agent-collaboration-create-title">{continuation ? t("继续调试对话") : t("发送调试任务")}</h2><p>{t("任务可以访问所选工作目录，请先完成目标 CLI 的登录。")}</p></div></div>
        {continuation && <div className="agent-collaboration-continuation"><div><strong>{tf("续聊 {0} 的任务", [agentName(continuation.agentId)])}</strong><span>{continuation.prompt}</span><small>{tf("任务 {0} · 沿用原会话与工作目录", [continuation.id])}</small></div><button type="button" className="cx-secondary" disabled={submitting} onClick={() => { selectContinuation(null); setPrompt(""); }}>{t("返回新任务")}</button></div>}
        <form className="agent-collaboration-form" onSubmit={submitTask}>
          <div className="agent-collaboration-form-row">
            <div className="mg-field"><span>{t("执行 Agent")}</span><AppSelect
              ariaLabel={t("执行 Agent")}
              disabled={Boolean(continuation) || submitting || !enabledAgents.length}
              id="agent-collaboration-target"
              onChange={(next) => {
                setAgentId(next);
                setRolePreview(next === "byRole" ? previewRole(snapshot, taskRole) : null);
              }}
              options={continuation ? [{ value: continuation.agentId, label: agentName(continuation.agentId) }] : [
                ...(byRole || Object.keys(snapshot?.config.roleAgents ?? {}).length ? [{
                  value: "byRole", label: mappedId ? tf("按角色配置 · {0}", [agentName(mappedId)]) : t("按角色配置"),
                }] : []),
                ...enabledAgents.map((agent) => ({ value: agent.id, label: agent.name })),
              ]}
              placeholder={targetId ? agentName(targetId) : t("请先启用一个 CLI")}
              value={byRole ? "byRole" : targetId}
            /></div>
            <label className="mg-field" htmlFor="agent-collaboration-cwd">
              <span>{t("工作目录")}</span>
              <div className="mg-input-action">
                <input id="agent-collaboration-cwd" value={targetCwd} disabled={Boolean(continuation) || submitting} placeholder="/absolute/path/to/project" spellCheck={false} autoCapitalize="off" autoCorrect="off" onChange={(event) => setCwd(event.target.value)} />
                <button type="button" className="cx-secondary" disabled={Boolean(continuation) || submitting} onClick={() => void pickWorkDir()} title={t("选择工作目录")} aria-label={t("选择工作目录")}>
                  <FolderOpen size={14} aria-hidden="true" />{t("选择目录")}
                </button>
              </div>
            </label>
          </div>
          <div className="agent-collaboration-form-row">
            <div className="mg-field"><span>{t("任务角色")}</span><AppSelect
              ariaLabel={t("任务角色")}
              disabled={submitting}
              id="agent-collaboration-role"
              onChange={(next) => {
                setTaskRole(next as AgentRole);
                if (byRole) setRolePreview(previewRole(snapshot, next as AgentRole));
              }}
              options={Object.entries(roleLabels).map(([value, label]) => ({ value, label }))}
              value={taskRole}
            /></div>
            {targetAgent?.id === "codex" && roleRouting.routeCodexCliTasks && <div className="mg-field"><span>{t("模型组覆盖")}</span><AppSelect
              ariaLabel={t("模型组覆盖")}
              disabled={submitting}
              id="agent-collaboration-model-group"
              onChange={setTaskModelGroup}
              options={[{ value: "", label: t("按角色配置") }, ...roleGroupOptions.slice(1)]}
              value={taskModelGroup}
            /></div>}
          </div>
          <label className="mg-field" htmlFor="agent-collaboration-prompt"><span>{continuation ? t("追加任务或问题") : t("任务内容")}</span><textarea id="agent-collaboration-prompt" ref={promptRef} rows={4} value={prompt} disabled={submitting} placeholder={continuation ? t("基于刚才的结果，继续…") : t("描述目标、需要检查的文件，以及希望返回的结果…")} onChange={(event) => setPrompt(event.target.value)} /></label>
          <div className="agent-collaboration-form-footer"><p className="agent-collaboration-hint" id="agent-collaboration-submit-hint">{formDisabledReason || (byRole ? t("请在任务记录中核对执行器和工作目录，批准后才会启动 CLI。") : targetQueue.willQueue ? tf("此 Agent 还有 {0} 个任务未结束，新任务会排队，前面的结束后按提交顺序自动启动。", [targetQueue.active]) : targetQueue.running ? tf("此 Agent 正在执行 {0} 个任务（同时最多 {1} 个），新任务会直接并发启动。", [targetQueue.running, targetQueue.concurrency]) : t("新任务会创建 CLI 会话。已有任务可在结果区选择“继续该任务”。"))}{!formDisabledReason && sameCwdRunning > 0 ? ` ${tf("同一工作目录已有 {0} 个任务在运行，并发执行可能互相修改相同文件，建议使用不同的工作目录。", [sameCwdRunning])}` : null}</p><button type="submit" className="cx-primary" aria-describedby="agent-collaboration-submit-hint" disabled={Boolean(busy) || Boolean(formDisabledReason) || !prompt.trim() || !targetCwd.trim()}>{submitting ? <Loader2 size={15} className="agent-collaboration-spin" /> : <Play size={15} />}{submitting ? t("提交中…") : continuation ? t("发送并续聊") : byRole ? t("提交审批") : t("提交任务")}</button></div>
        </form>
      </section>

      <section className="agent-collaboration-section" aria-labelledby="agent-collaboration-tasks-title">
        <div className="agent-collaboration-section-head">
          <div>
            <h2 id="agent-collaboration-tasks-title">{t("任务与结果")} <span className="agent-collaboration-count">{tasks.length}</span></h2>
            <p role="status">{autoApproveActive ? t("自动批准已开启，每 2 秒检查新任务。") : hasRunnableTasks ? t("任务执行期间每 2 秒更新状态。") : hasApprovalPending ? t("待批准任务每 2 秒更新状态。") : t("每 10 秒检查新任务，可接收其他客户端派发的任务。")}</p>
            {agentLoads.length > 0 && <p className="agent-collaboration-hint" aria-label={t("各 Agent 并发情况")}>{agentLoads.map(({ agent, state }) => tf("{0}：执行中 {1}/{2}，待批准 {3}，排队 {4}", [agent.name, state.running, state.concurrency, state.awaitingApproval, state.queued])).join(t("；"))}</p>}
          </div>
          {tasks.some((task) => !unfinished(task)) ? (
            <div className="agent-collaboration-batch-bar">
              {batchMode ? (
                <>
                  <button
                    type="button"
                    className="cx-secondary"
                    disabled={Boolean(busy)}
                    onClick={() => {
                      const finishedIds = tasks.filter((task) => !unfinished(task)).map((task) => task.id);
                      setCheckedIds(checkedIds.length === finishedIds.length ? [] : finishedIds);
                    }}
                  >
                    {checkedIds.length === tasks.filter((task) => !unfinished(task)).length ? t("取消全选") : t("全选已结束")}
                  </button>
                  <button
                    type="button"
                    className="cx-secondary agent-collaboration-danger-btn"
                    disabled={Boolean(busy) || checkedIds.length === 0}
                    onClick={() => {
                      void appConfirm(tf("确认删除选中的 {0} 条历史任务记录吗？此操作不可撤销。", [checkedIds.length]), {
                        title: t("批量删除任务记录"),
                        confirmText: t("删除"),
                        danger: true,
                      }).then((ok) => {
                        if (!ok) return;
                        const count = checkedIds.length;
                        void mutate("delete_tasks", { ids: checkedIds }, () => {
                          setCheckedIds([]);
                          setBatchMode(false);
                          setNotice(tf("已删除 {0} 条任务记录。", [count]));
                        });
                      });
                    }}
                  >
                    <Trash2 size={13} />{tf("删除所选（{0}）", [checkedIds.length])}
                  </button>
                  <button type="button" className="cx-secondary" disabled={Boolean(busy)} onClick={() => { setBatchMode(false); setCheckedIds([]); }}>
                    {t("完成")}
                  </button>
                </>
              ) : (
                <button type="button" className="cx-secondary" disabled={Boolean(busy)} onClick={() => setBatchMode(true)}>
                  <Trash2 size={13} />{t("批量删除")}
                </button>
              )}
            </div>
          ) : null}
        </div>
        {!tasks.length ? <div className="agent-collaboration-empty">{t("还没有子 Agent 任务。接入后，在 Codex 对话中分派第一个任务。")}</div> : <div className="agent-collaboration-task-workspace">
          <ul className="agent-collaboration-task-list" aria-label={t("协作任务")}>
            {tasks.map((task) => {
              const active = unfinished(task);
              const checked = checkedIds.includes(task.id);
              const toggleCheck = () => {
                if (active) return;
                setCheckedIds((current) => current.includes(task.id) ? current.filter((id) => id !== task.id) : [...current, task.id]);
              };
              return (
                <li key={task.id} className={batchMode ? "agent-collaboration-task-row-batch" : undefined}>
                  {batchMode ? (
                    <input
                      type="checkbox"
                      className="agent-collaboration-task-check"
                      checked={checked}
                      disabled={active || Boolean(busy)}
                      title={active ? t("运行中或排队中的任务不可删除") : t("选择此任务")}
                      aria-label={tf("选择任务 {0}", [task.prompt.slice(0, 24)])}
                      onChange={toggleCheck}
                    />
                  ) : null}
                  <button
                    type="button"
                    className="agent-collaboration-task-select"
                    aria-pressed={task.id === selectedId}
                    onClick={() => {
                      if (batchMode) toggleCheck();
                      setSelectedId(task.id);
                    }}
                  >
                    <span className="agent-collaboration-task-title"><strong>{agentName(task.agentId)}</strong><span className="agent-collaboration-status" data-status={task.status}>{statusLabel(task.status)}</span></span>
                    <span className="agent-collaboration-task-prompt">{task.prompt}</span>
                    <small>{formatTime(task.createdAtMs)}{task.cliModel ? ` · ${task.cliModel}` : ""}{task.role ? ` · ${roleLabels[task.role]}` : ""}{task.roleMapped ? ` · ${t("角色映射")}` : ""}{task.modelGroup ? ` · group/${task.modelGroup}` : ""}{task.parentTaskId ? ` · ${t("续聊")}` : ""}</small>
                  </button>
                </li>
              );
            })}
          </ul>
          {selected && <div className="agent-collaboration-task-detail" key={selected.id}>
            <div className="agent-collaboration-detail-head"><div><h3>{agentName(selected.agentId)}</h3><span className="agent-collaboration-status" data-status={selected.status} role="status">{selected.cancelRequested && unfinished(selected) ? t("正在取消…") : statusLabel(selected.status)}</span></div><div className="agent-collaboration-detail-actions">
              {selected.status === "awaiting_approval" ? (
                <>
                  <button type="button" className="cx-primary" disabled={Boolean(busy)} onClick={() => void approveSelected(selected)}><Check size={13} />{busy === "approve" || busy === "approve_model" ? t("批准中…") : t("批准并启动")}</button>
                  <button type="button" className="cx-secondary" disabled={Boolean(busy)} onClick={() => void mutate("reject", { id: selected.id }, () => setNotice(t("任务已拒绝，未启动。")))}><X size={13} />{t("拒绝")}</button>
                </>
              ) : unfinished(selected) ? (
                <button type="button" className="cx-secondary" disabled={Boolean(busy) || selected.cancelRequested} onClick={() => void mutate("cancel", { id: selected.id }, () => setNotice(t("已请求取消任务，状态将在任务停止后更新。")))}><Square size={13} />{busy === "cancel" || selected.cancelRequested ? t("正在取消…") : t("取消任务")}</button>
              ) : (
                <>
                  {selected.status === "completed" && Boolean(selected.sessionId) ? (
                    <button type="button" className="cx-secondary" disabled={Boolean(busy)} onClick={() => continueTask(selected)}>{t("继续该任务")}</button>
                  ) : null}
                  <button
                    type="button"
                    className="cx-secondary"
                    disabled={Boolean(busy)}
                    onClick={() => {
                      void appConfirm(t("确认删除这条历史任务记录吗？此操作不可撤销。"), {
                        title: t("删除任务记录"),
                        confirmText: t("删除"),
                        danger: true,
                      }).then((ok) => {
                        if (!ok) return;
                        void mutate("delete_tasks", { ids: [selected.id] }, () => setNotice(t("已删除任务记录。")));
                      });
                    }}
                  >
                    <Trash2 size={13} />{t("删除记录")}
                  </button>
                </>
              )}
            </div></div>
            <dl className="agent-collaboration-task-meta">
              {selected.cliModel ? (
                <><dt>{t("单次模型问答")}</dt><dd>{selected.cliModel} · {t("在临时目录运行，须手动批准")}</dd></>
              ) : <><dt>{t("工作目录")}</dt><dd>{selected.cwd}</dd></>}
              {selected.role && <><dt>{t("角色")}</dt><dd>{roleLabels[selected.role]}</dd></>}
              {selected.roleMapped && selected.role && <><dt>{t("角色映射")}</dt><dd>{roleLabels[selected.role]} → {agentName(selected.agentId)} ({selected.agentId})</dd></>}
              {selected.modelGroup && <><dt>{t("模型组快照")}</dt><dd>group/{selected.modelGroup}</dd></>}
              <dt>{t("任务 ID")}</dt><dd>{selected.id}</dd>
              <dt>{t("更新时间")}</dt><dd>{formatTime(selected.updatedAtMs)}</dd>
              {selected.sessionId && <><dt>{t("会话 ID")}</dt><dd>{selected.sessionId}</dd></>}
              {selected.parentTaskId && <><dt>{t("接续任务")}</dt><dd>{selected.parentTaskId}</dd></>}
            </dl>
            <div className="agent-collaboration-output">
              <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 8 }}>
                <h4>{t("任务内容")}</h4>
                <button type="button" className="cx-secondary" style={{ minHeight: 24, padding: "2px 8px", fontSize: 11 }} onClick={() => void copyText(selected.prompt, `prompt:${selected.id}`)}>
                  {copied === `prompt:${selected.id}` ? <Check size={12} /> : <Copy size={12} />}{copied === `prompt:${selected.id}` ? t("已复制") : t("复制")}
                </button>
              </div>
              <pre tabIndex={0} aria-label={t("任务内容")}>{selected.prompt}</pre>
            </div>
            {selected.progress && <div className="agent-collaboration-output">
              <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 8 }}>
                <h4>{t("执行进度")}</h4>
                <button type="button" className="cx-secondary" style={{ minHeight: 24, padding: "2px 8px", fontSize: 11 }} onClick={() => void copyText(selected.progress, `progress:${selected.id}`)}>
                  {copied === `progress:${selected.id}` ? <Check size={12} /> : <Copy size={12} />}{copied === `progress:${selected.id}` ? t("已复制") : t("复制")}
                </button>
              </div>
              <pre tabIndex={0} aria-label={t("执行进度")}>{selected.progress}</pre>
            </div>}
            {selected.answer && <div className="agent-collaboration-output">
              <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 8 }}>
                <h4>{t("结果")}</h4>
                <button type="button" className="cx-secondary" style={{ minHeight: 24, padding: "2px 8px", fontSize: 11 }} onClick={() => void copyText(selected.answer, `answer:${selected.id}`)}>
                  {copied === `answer:${selected.id}` ? <Check size={12} /> : <Copy size={12} />}{copied === `answer:${selected.id}` ? t("已复制") : t("复制")}
                </button>
              </div>
              <pre tabIndex={0} aria-label={t("任务结果")}>{selected.answer}</pre>
            </div>}
            {selected.error && <div className="agent-collaboration-output agent-collaboration-output-error">
              <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 8 }}>
                <h4>{t("错误信息")}</h4>
                <button type="button" className="cx-secondary" style={{ minHeight: 24, padding: "2px 8px", fontSize: 11 }} onClick={() => void copyText(selected.error, `error:${selected.id}`)}>
                  {copied === `error:${selected.id}` ? <Check size={12} /> : <Copy size={12} />}{copied === `error:${selected.id}` ? t("已复制") : t("复制")}
                </button>
              </div>
              <pre tabIndex={0} aria-label={t("任务错误")}>{selected.error}</pre>
            </div>}
            {!selected.progress && !selected.answer && !selected.error && <p className="agent-collaboration-hint">{unfinished(selected) ? t("等待 CLI 返回输出…") : t("该任务没有返回文本输出。")}</p>}
            {!unfinished(selected) && (selected.status !== "completed" || !selected.sessionId) && <p className="agent-collaboration-hint">{t("只有已完成且有会话 ID 的任务可以续聊。可创建新任务继续处理。")}</p>}
          </div>}
        </div>}
      </section>

      </div></details>
      </CxSection>
    </div>
  </div>;
}
