/** 本地网关 · 供应商：网关自己的共享供应商（可开关、排序、编辑、删除），右上角「添加供应商」打开目录弹窗。
 *
 * 这里的增删改只动 gateway.json；「导入…」是把 Claude、Grok 等来源的供应商复制一份过来。Codex 的直连供应商不用导：
 * 能共享的默认就以引用的方式在这里（卡片上标「来自 Codex」），地址、Key、模型在 Codex「连接与供应商」里改，这里只读、不能删。
 */
import { useEffect, useId, useMemo, useRef, useState, type ReactNode } from "react";
import { closestCenter, DndContext, KeyboardSensor, PointerSensor, useSensor, useSensors, type DragEndEvent } from "@dnd-kit/core";
import { SortableContext, sortableKeyboardCoordinates, useSortable, verticalListSortingStrategy } from "@dnd-kit/sortable";
import { CSS as DndCSS } from "@dnd-kit/utilities";
import { invoke } from "@tauri-apps/api/core";
import { createPortal } from "react-dom";
import { appConfirm } from "./app-dialog";
import { ProviderFilesField, showProviderFiles } from "./ProviderFilesField";
import { canSharePoolProvider, copyProviderImportLink } from "./provider-import-link";
import {
  abandonResetCardOperation,
  beginResetCardOperation,
  finishResetCardOperation,
  pendingResetCardOperation,
  resetCardUsable,
  resetOutcomeSettled,
  soonestResetCardExpiry,
  usableResetCardCount,
} from "./reset-card-operation";
import { Check, ChevronRight, Copy, GripVertical, Pencil, Plus, RefreshCw, Search, X, Zap } from "lucide-react";
import { intlLocale, t, tf } from "./i18n";
import { providerPoolSections, reorderProviderSlots } from "./provider-pool-layout";
import { RelayBillingRefreshButton, RelayBillingRetry, useProviderBalance, useRelayBillingProbe } from "./RelayBillingLine";
import { relayBillingGatewayCacheKey, type RelayBillingProbe } from "./relay-billing";
import { providerHeadersSummary } from "./relay-headers";
import { authJsonLooksLikeChatGptSubscription } from "./native-auth-model";
import {
  glanceAgents,
  defaultProviderAgents,
  connectedAgents,
  failureLabel,
  formatRemaining,
  gatewayPresets,
  groupModeLabel,
  groupStickyLabel,
  globMatches,
  importCandidates,
  isPattern,
  memberStatus,
  pendingImportCount,
  pendingImports,
  presetAdded,
  presetHost,
  poolExcludeToggle,
  protocolLabel,
  providerEnabled,
  providerInput,
  providerEditArgs,
  skippedAgents,
  withUnlistedMaxOutputTokens,
  quotaSupported,
  subscriptionBlockReason,
  maskAccountText,
  type GatewayAgentId,
  type GatewayPayload,
  type GatewayPoolEntry,
  type GatewayPreset,
  type PresetSection,
  type ProviderDraft,
  type ProviderPrice,
  maskAccountName,
  imageModelLabel,
  isDirectProxy,
  proxyDisplayAddress,
  keyLabel,
  type ImportCandidate,
  type ImportSource,
  type LocalLogin,
  type SubscriptionLoginMethod,
  type SubscriptionLoginStart,
  type SubscriptionView,
  allGroups,
} from "./gateway-model";
import { AgentIcon, Avatar, KeyCount, MemberStatusLabel, QuotaWindows, Switch, type Notify, type Run } from "./gateway-ui";
import { AccountQuotaDetails } from "./ProviderQuotaPanel";
import { modelClientSearch } from "./provider-form-model";
import { ProviderFormDialog, type ProviderFormState } from "./ProviderFormDialog";
import { ProviderExtrasDialog, ProviderLimitsDialog, ProviderNewApiAccessDialog, keyLimitSummary, priceSummary } from "./ProviderExtrasDialog";
import { ProviderWindowsDialog, providerWindowSnapshot, windowSummary, withUnlistedWindows, type WindowSyncPick } from "./ProviderWindowsDialog";
import { withUnlistedAutoCompact } from "./gateway-auto-compact-model";
import { ProviderReasoningDialog, reasoningSummary, type ReasoningSyncPick } from "./ProviderReasoningDialog";
import { ProviderModelsDialog, type ModelEditContext } from "./ProviderModelsDialog";
import { ProviderKeyList } from "./ProviderKeyList";
import { providerRowSubtitle, ProviderRowReadings } from "./ProviderRowReadings";
import { ProviderTestDialog } from "./ProviderTestDialog";
import { takeGatewayJump, useGatewayViewState } from "./gateway-store";
import { useEscapeLayer } from "./use-escape-layer";
import { useModalShell } from "./use-modal-shell";
import { matchesManagementQuery } from "./management-model";
import { onTabListKeyDown } from "./tablist-keys";
import { MAGPIE_UPSTREAM_ID, togglePoolPick } from "./third-party-import-model";
import { useSponsorPresets } from "./sponsor-store";

/** 计算删除共享池供应商时受影响的 Agent 绑定与自定义模型组（无影响时返回空串）。 */
export function poolProviderDeleteImpact(payload: GatewayPayload | null | undefined, entry: GatewayPoolEntry | null | undefined): string {
  if (!payload || !entry) return "";
  const idLower = entry.id.toLowerCase();
  const prefix = `${idLower}/`;
  const entryModelsLower = new Set(entry.models.map((model) => model.toLowerCase()));
  const otherEnabled = (payload.pool ?? []).filter((item) => item.id !== entry.id && item.enabled !== false);
  const refsModel = (model: string | null | undefined, exclude: string[] = []): boolean => {
    const trimmed = (model ?? "").trim();
    if (!trimmed) return false;
    const lower = trimmed.toLowerCase();
    if (lower.startsWith(prefix)) return true;
    if (!entryModelsLower.has(lower)) return false;
    return !otherEnabled.some((item) => !exclude.includes(item.id) && item.models.some((m) => m.toLowerCase() === lower));
  };
  const affectedAgents: string[] = [];
  for (const agent of payload.agents ?? []) {
    const binding = payload.gateway.bindings[agent.agent];
    const exclude = binding?.poolExclude ?? [];
    const imageModel = payload.gateway.imageModels?.[agent.agent] ?? "";
    const directHit = agent.directPoolProvider === entry.id;
    const bindingHit = Boolean(binding && (
      binding.defaultModelSelection?.providerId === entry.id
      || refsModel(binding.model, exclude)
      || refsModel(binding.titleModel, exclude)
      || refsModel(binding.compactionModel, exclude)
      || refsModel(binding.autoReviewModel, exclude)
      || refsModel(binding.memoryExtractModel, exclude)
      || refsModel(binding.memoryConsolidationModel, exclude)
      || refsModel(binding.claudeRoles?.opus, exclude)
      || refsModel(binding.claudeRoles?.sonnet, exclude)
      || refsModel(binding.claudeRoles?.haiku, exclude)
      || refsModel(binding.claudeRoles?.subagent, exclude)
      || refsModel(binding.claudeAutoModeModel, exclude)
    ));
    const imageHit = imageModel.trim().toLowerCase().startsWith(prefix);
    if (directHit || bindingHit || imageHit) affectedAgents.push(agent.name);
  }
  const affectedGroups: string[] = [];
  // 删供应商会从所有 Agent 的路由组里移除它的成员（#2972）。
  for (const group of allGroups(payload)) {
    const memberHit = group.members.some((member) => {
      const text = member.model.trim();
      if (!text) return false;
      const lower = text.toLowerCase();
      if (lower.startsWith(prefix)) return true;
      if (isPattern(text)) {
        return entry.models.some((model) => globMatches(text, `${entry.id}/${model}`) || globMatches(text, model));
      }
      return entryModelsLower.has(lower) && !otherEnabled.some((item) => item.models.some((m) => m.toLowerCase() === lower));
    });
    const imageHit = (group.imageInputModel ?? "").trim().toLowerCase().startsWith(prefix);
    if (memberHit || imageHit) affectedGroups.push(group.name);
  }
  const parts: string[] = [];
  if (affectedAgents.length) parts.push(tf("受影响的 Agent：{0}", [affectedAgents.join("、")]));
  if (affectedGroups.length) parts.push(tf("受影响的模型组：{0}", [affectedGroups.join("、")]));
  return parts.join("；");
}

/** 构造删除共享池供应商的确认文案（附受影响的 Agent 与自定义模型组）。 */
export function poolProviderDeleteConfirmMessage(payload: GatewayPayload | null, entry: GatewayPoolEntry): string {
  const base = tf("从本地服务删除「{0}」？直连模式里的供应商不受影响。", [maskAccountName(entry.name)]);
  const impact = poolProviderDeleteImpact(payload, entry);
  return impact ? `${base}\n\n${impact}` : base;
}

/** 能在网关里直接登录的订阅。 */
export type AccountKind = "chatgpt" | "chatgpt-api" | "copilot" | "grok" | `sub:${string}`;
type DeviceCode = { deviceCode: string; userCode: string; verificationUri: string; interval: number; expiresIn: number; title?: string; hint?: string };

const ACCOUNT_LABELS: Record<string, string> = { chatgpt: "ChatGPT", "chatgpt-api": "ChatGPT API", copilot: "GitHub Copilot", grok: "SuperGrok" };

/** 私有接口订阅（`sub:<id>`）的信息；内置的四种为 null。 */
function subscriptionOf(payload: GatewayPayload | null, kind: AccountKind): SubscriptionView | null {
  if (!kind.startsWith("sub:")) return null;
  return payload?.subscriptions?.find((item) => item.id === kind.slice(4)) ?? null;
}

function accountLabel(payload: GatewayPayload | null, kind: AccountKind): string {
  return ACCOUNT_LABELS[kind] ?? subscriptionOf(payload, kind)?.name ?? kind;
}

const LOGIN_METHOD_LABELS: Record<SubscriptionLoginMethod, string> = {
  browser: "浏览器登录",
  deviceCode: "验证码登录",
  importLocal: "导入本机客户端的登录",
  paste: "粘贴凭据",
};

/** 浏览器登录的订阅各自的命令。 */
const BROWSER_LOGIN_COMMANDS: Record<string, string> = {
  chatgpt: "login_gateway_chatgpt",
  "chatgpt-api": "login_gateway_chatgpt_api",
  grok: "login_gateway_grok",
};

/** 表单弹窗的用途：按预设新建、自定义新建、编辑已有供应商。 */
type FormState = ProviderFormState;

/** 详情里模型超过 MODEL_CHIP_COLLAPSE 个时先只列前 MODEL_CHIP_PREVIEW 个，其余点开再看。 */
const MODEL_CHIP_PREVIEW = 6;
const MODEL_CHIP_COLLAPSE = 8;

/** 共享供应商上次用的视图（切页再回来保持）。 */

/** 重置卡的时间只到分钟；缺失时间由调用方分别标注。 */
function creditTime(value: number | null | undefined, missing: string): string {
  if (typeof value !== "number" || !Number.isFinite(value) || value <= 0) return missing;
  return new Date(value).toLocaleString(intlLocale(), { month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", hour12: false });
}

/**
 * ChatGPT 账号的「额度重置卡」，信息口径对齐 CLIProxyAPI 配额页：剩几张、每张什么时候到手、
 * 什么时候过期，按用户确认用掉一张。
 *
 * 未确认的标识由页面存储及后端账号记录共同保留，切页或重启后仍复用同一次操作。
 */
export function ResetCreditsRow({ entry, busy, run }: { entry: GatewayPoolEntry; busy: string | null; run: Run }) {
  const cards = entry.resetCredits ?? null;
  const usable = usableResetCardCount(entry);
  const soonest = soonestResetCardExpiry(entry);
  const [requestId, setRequestId] = useState<string | null>(null);
  const [operationError, setOperationError] = useState("");
  const consuming = useRef(false);
  const [, tick] = useState(0);
  useEffect(() => {
    try { setRequestId(pendingResetCardOperation(localStorage, entry.id)); setOperationError(""); }
    catch { setOperationError(t("无法读取上次重置操作，请先核实结果")); }
    // 只为让「可用 / 到期」随时间翻过去；卡的到期时间只精确到分钟，30 秒足够。
    const timer = setInterval(() => tick((value) => value + 1), 30_000);
    return () => clearInterval(timer);
  }, [entry.id]);
  const asking = useRef(false);
  // 展开详情、还没有读数或读数超过两分钟才真的打上游：这一步只读，不消耗卡。
  // 用户没点，所以走后台：不占全局 busy，失败也不弹窗（界面仍显示「尚未查询」或旧读数）。
  useEffect(() => {
    if (!entry.enabled || asking.current) return;
    if (cards && Date.now() - cards.observedAtMs < 120_000) return;
    asking.current = true;
    void run(`cards:${entry.id}`, "refresh_gateway_reset_credits", { id: entry.id }, t("刷新重置卡"), true, { background: true, quiet: true })
      .finally(() => { asking.current = false; });
  }, [entry.id, entry.enabled, cards?.observedAtMs]);
  const consume = async () => {
    if (consuming.current) return;
    consuming.current = true;
    try {
      const ok = await appConfirm(t("将消耗 1 张重置卡，请确认后重置账号额度。未确认的上次操作会优先核实。"), { title: t("重置 Codex 配额"), confirmText: t("确认重置"), danger: true });
      if (!ok) return;
      const id = beginResetCardOperation(localStorage, entry.id, () => crypto.randomUUID());
      setRequestId(id);
      let outcome: unknown;
      // 不再静默：成功（含「此前已生效」）和没扣卡的确定结果都要明确提示，提示文字由后端按结果给出。
      await run(`consume:${entry.id}`, "consume_gateway_reset_card", { id: entry.id, requestId: id }, t("使用重置卡"), false, {
        onResult: (result) => { outcome = (result as { resetOutcome?: unknown }).resetOutcome; },
      });
      // 确定结果（含无卡、无需重置、被拒绝）才结束操作；结果未知时保留同一标识。
      if (resetOutcomeSettled(outcome)) { finishResetCardOperation(localStorage, entry.id, id); setRequestId(null); }
      setOperationError("");
    } catch { setOperationError(t("重置操作未确认，请保留原操作并稍后重试")); }
    finally { consuming.current = false; }
  };
  // 记录卡住（一直结果未知、或本地记录损坏）时的出口：用户确认后放弃，下次另起新请求。
  const abandon = async () => {
    if (consuming.current) return;
    consuming.current = true;
    try {
      const ok = await appConfirm(t("放弃后，上次未确认的重置操作不再重试，下次使用会发起新的请求。若上次其实已经生效，可能会再扣一张重置卡。建议先刷新额度确认上次是否已重置。"), { title: t("放弃上次重置操作"), confirmText: t("放弃并重新开始"), danger: true });
      if (!ok) return;
      const done = await run(`consume:${entry.id}`, "abandon_gateway_reset_operation", { id: entry.id }, t("放弃上次重置操作"));
      if (!done) return;
      try { abandonResetCardOperation(localStorage, entry.id); } catch { /* 存储不可用时后端记录已清，下次使用会换新标识 */ }
      setRequestId(null);
      setOperationError("");
    } finally { consuming.current = false; }
  };
  const listed = (cards?.credits ?? []).filter((card) => resetCardUsable(card) || card.status !== "redeemed").slice(0, 6);
  return (
    <div className="gw-detail-row gw-reset-row">
      <span className="gw-detail-label">{t("重置券")}</span>
      <div className="gw-detail-value gw-reset-value">
        {cards === null ? (
          <span className="gw-muted">{t("尚未查询")}</span>
        ) : (
          <>
            <span className="gw-reset-count" data-tone={usable ? "ok" : "none"}>
              {usable === null ? t("可用张数未知") : tf("{0} 张可用", [String(usable)])}
            </span>
            {soonest ? <span className="gw-reset-expiry">{tf("最近到期 {0}", [creditTime(soonest, t("未知"))])}</span> : null}
            {listed.length ? (
              <ul className="gw-reset-list">
                {listed.map((card) => (
                  <li data-tone={resetCardUsable(card) ? "ok" : "done"} key={card.id}>
                    <span>{tf("获得 {0}", [creditTime(card.grantedAtMs, t("未知"))])}</span>
                    <span>{tf("到期 {0}", [creditTime(card.expiresAtMs, t("未提供到期时间"))])}</span>
                    {resetCardUsable(card) ? null : <span className="gw-muted">{t("已用、已失效或状态未知")}</span>}
                  </li>
                ))}
              </ul>
            ) : (
              <span className="gw-muted">{usable === null ? t("尚无卡片明细，可用张数未知") : usable > 0 ? t("接口只返回汇总数") : t("这个账号没有可用的重置卡")}</span>
            )}
          </>
        )}
        {requestId ? <span className="gw-reset-pending">{t("上次结果未确认：再点一次会用同一请求标识重试")}</span> : null}
        {operationError ? <span role="alert" className="gw-reset-pending">{operationError}</span> : null}
      </div>
      <span className="gw-detail-actions">
        <button
          className="gw-text-button gw-sync-button"
          disabled={busy !== null}
          onClick={() => void run(`cards:${entry.id}`, "refresh_gateway_reset_credits", { id: entry.id }, t("刷新重置卡"), true)}
          type="button"
        >
          <RefreshCw className={busy === `cards:${entry.id}` ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} />
          {t("刷新")}
        </button>
        <button
          className="gw-text-button"
          disabled={busy !== null || (!usable && !requestId)}
          onClick={() => void consume()}
          title={requestId ? t("核实上次重置操作") : usable ? t("消耗一张重置卡，重置账号额度") : t("没有可用的重置卡")}
          type="button"
        >
          {requestId ? t("核实上次操作") : t("使用一张")}
        </button>
        {requestId || operationError ? (
          <button
            className="gw-text-button"
            disabled={busy !== null}
            onClick={() => void abandon()}
            title={t("放弃上次未确认的重置操作，下次使用发起新的请求")}
            type="button"
          >
            {t("放弃并重新开始")}
          </button>
        ) : null}
      </span>
    </div>
  );
}

export function ProvidersView({
  payload,
  busy,
  run,
  notify,
}: {
  payload: GatewayPayload | null;
  busy: string | null;
  run: Run;
  notify: Notify;
}) {
  const pool = payload?.pool ?? [];
  // 搜索词、展开的那一家、「已关闭」折叠状态在切换页签后保留。
  const [query, setQuery] = useGatewayViewState("providers.query", "");
  // 从别的页跳过来指定了供应商：展开那一家并滚到它。读完就清掉。
  const [jumped] = useState(() => takeGatewayJump("provider"));
  const [expanded, setExpanded] = useGatewayViewState<string | null>("providers.expanded", null, jumped ?? undefined);
  const jumpedTo = useRef(jumped);
  useEffect(() => {
    const id = jumpedTo.current;
    jumpedTo.current = null;
    if (id) document.querySelector(`[data-pool-id="${CSS.escape(id)}"]`)?.scrollIntoView({ block: "center" });
  }, []);
  const [adding, setAdding] = useState<false | "catalog" | "import">(false);
  const pendingImports = pendingImportCount(payload);
  const [dragging, setDragging] = useState<string | null>(null);
  // 拖动用 dnd-kit：行跟手移动、松手时有位移动画；按住把手稍微一动（4px）才算拖，单击照样展开。
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 4 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );
  useEffect(() => {
    document.body.classList.toggle("gw-sorting", dragging !== null);
    return () => document.body.classList.remove("gw-sorting");
  }, [dragging]);
  // 编辑已有供应商的表单；新添加走 ProviderAdder。
  const [form, setForm] = useState<FormState | null>(null);
  const openCatalog = () => setAdding("catalog");
  // 拖动排序中的临时顺序；松手后提交，等新数据回来再清掉。
  const [order, setOrder] = useState<string[] | null>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const needle = query.trim().toLowerCase();
  const ordered = order ? order.map((id) => pool.find((entry) => entry.id === id)).filter((entry): entry is GatewayPoolEntry => Boolean(entry)) : pool;
  // 开启 / 关闭两组只是展示上的分组，不改池里的调度顺序（搜索也匹配地址和模型）。
  const { active: onList, inactive: offList } = providerPoolSections(ordered, query);
  const visible = ordered.filter((entry) => onList.includes(entry) || offList.includes(entry));
  // 关掉的供应商默认折叠在「已关闭」里；搜索时、或者一家都没开时照常全列出来。从别的页跳到某家时先展开，免得它正好藏在折叠里。
  const [offOpen, setOffOpen] = useGatewayViewState("providers.offOpen", false, jumped ? true : undefined);
  const collapseOff = onList.length > 0 && offList.length > 0 && !needle;
  const renderRow = (entry: GatewayPoolEntry) => (
    <PoolRow
      busy={busy}
      dragging={dragging === entry.id}
      entry={entry}
      expanded={expanded === entry.id}
      key={entry.id}
      notify={notify}
      onEdit={(focus) => setForm({ mode: "edit", entry, focus })}
      loggingIn={Boolean(entry.account) && loginPending === entry.account}
      onRelogin={() => void login(entry.account as AccountKind, undefined, entry.id, true)}
      onToggleExpand={() => setExpanded(expanded === entry.id ? null : entry.id)}
      payload={payload}
      run={run}
    />
  );

  /** 组内排序回填到原来的槽位：开启 / 关闭两组交错时，另一组的位置不变，折叠着也不会被挤到队尾。 */
  const finishDrag = (event: DragEndEvent, group: GatewayPoolEntry[]) => {
    setDragging(null);
    const ids = group.map((entry) => entry.id);
    const from = ids.indexOf(String(event.active.id));
    const to = ids.indexOf(String(event.over?.id ?? ""));
    if (from < 0 || to < 0 || from === to) return;
    const initial = pool.map((entry) => entry.id);
    const groupOrder = ids.slice();
    groupOrder.splice(from, 1);
    groupOrder.splice(to, 0, ids[from]);
    const next = reorderProviderSlots(initial, groupOrder);
    if (next.join("\n") === initial.join("\n")) return;
    setOrder(next);
    void run("reorder", "reorder_gateway_providers", { ids: next }, t("调整顺序"), true).finally(() => setOrder(null));
  };
  /** 一组可拖动排序的行：两组各自一个拖动区，只在组内换位置。 */
  const sortableList = (group: GatewayPoolEntry[], className: string, extra?: ReactNode) => (
    <DndContext collisionDetection={closestCenter} onDragCancel={() => setDragging(null)} onDragEnd={(event) => finishDrag(event, group)} onDragStart={(event) => { setExpanded(null); setDragging(String(event.active.id)); }} sensors={sensors}>
      <SortableContext items={group.map((entry) => entry.id)} strategy={verticalListSortingStrategy}>
        <div className={className} data-sorting={dragging !== null || order !== null}>
          {group.map(renderRow)}
          {extra}
        </div>
      </SortableContext>
    </DndContext>
  );

  const { login, importLocal, pending: loginPending, dialog: loginDialog } = useAccountLogin(payload, run, notify);
  const localLogins = useLocalLogins(payload?.gateway.localLoginDiscovery === true, pool.map((entry) => entry.id).join("\n"));
  // 本次打开页面里点过关闭就不再显示（下次进来、或池子变了扫出新的还会提示）。
  const [localDismissed, setLocalDismissed] = useState("");
  const localKey = localLogins.map((item) => `${item.id}:${item.account}`).join("\n");
  // 编辑弹窗里打开的上下文窗口弹窗：按编辑中的模型列表列出（null 表示没打开）。
  const [formWindows, setFormWindows] = useState<string[] | null>(null);
  // 编辑中的供应商取最新数据（窗口刚保存过，弹窗里要显示新的）。
  const editingEntry = form?.mode === "edit" ? pool.find((entry) => entry.id === form.entry.id) ?? form.entry : null;
  const closeForm = () => {
    setForm(null);
    setFormWindows(null);
  };
  const saveEdit = async (draft: ProviderDraft, original?: ProviderDraft) => {
    if (form?.mode !== "edit") return;
    if (await run(`edit:${form.entry.id}`, "update_gateway_provider", providerEditArgs(form.entry.id, draft, original), t("保存供应商"))) closeForm();
  };
  const saveFormWindows = async (
    modelWindows: Record<string, number>,
    fallback: number | null,
    autoCompact: { models: Record<string, number>; fallback: number | null },
    maxOutputTokens: { models: Record<string, number>; fallback: number | null },
  ) => {
    if (!editingEntry || !formWindows) return;
    const windows = withUnlistedWindows(editingEntry, formWindows, modelWindows);
    if (
      await run(
        `windows:${editingEntry.id}`,
        "save_gateway_provider_windows",
        {
          id: editingEntry.id,
          original: providerWindowSnapshot(editingEntry),
          windows,
          fallback,
          autoCompact: withUnlistedAutoCompact(editingEntry, formWindows, autoCompact),
          maxOutputTokens: withUnlistedMaxOutputTokens(editingEntry, formWindows, maxOutputTokens),
        },
        t("保存上下文窗口"),
      )
    ) setFormWindows(null);
  };

  return (
    <>
      <div className="gw-provider-search-row">
        {/* 只有按供应商的列表：每个模型由哪几家提供，在「路由」的自动组里看。 */}
        <label className="gw-sheet-search">
          <Search className="h-4 w-4" />
          <input onChange={(event) => setQuery(event.currentTarget.value)} placeholder={t("查找供应商")} value={query} />
        </label>
        {pool.length ? (
          <button className="cx-primary" onClick={openCatalog} type="button">
            <Plus className="h-4 w-4" />
            {t("添加供应商")}
          </button>
        ) : null}
      </div>
      {pool.length ? (
        // 开启的一组在上面；关掉的收进「已关闭」，两组各自拖动排序。
        <div className="gw-pool-lists" ref={listRef}>
          {sortableList(collapseOff ? onList : visible, "gw-card gw-pool-card", visible.length === 0 ? <div className="gw-empty">{t("没有匹配的供应商")}</div> : null)}
          {collapseOff ? (
            <>
              <button aria-expanded={offOpen} className="gw-pool-off-toggle" onClick={() => setOffOpen(!offOpen)} type="button">
                <ChevronRight className="h-3.5 w-3.5" />
                {t("已关闭")}
                <span className="cx-section-count">{offList.length}</span>
              </button>
              {offOpen ? sortableList(offList, "gw-card gw-pool-card gw-pool-off-card") : null}
            </>
          ) : null}
        </div>
      ) : null}
      {localLogins.length && localDismissed !== localKey ? (
        <LocalLoginsCard busy={busy !== null} found={localLogins} onDismiss={() => setLocalDismissed(localKey)} onImport={importLocal} pending={loginPending} />
      ) : null}
      {payload !== null && pool.length === 0 ? (
        <div className="gw-card gw-pool-empty">
          <strong>{t("共享供应商还是空的")}</strong>
          {pendingImports ? (
            <span>{tf("直连模式里有 {0} 个供应商，可以一次导入本地服务；之后两边各改各的。也可以登录订阅，或添加新的厂商 API、中转站。", [pendingImports])}</span>
          ) : (
            <span>{t("登录订阅，或添加厂商 API、中转站的 Key。所有接入的 Agent 共用这里的供应商。")}</span>
          )}
          <div className="gw-pool-empty-actions">
            {pendingImports ? (
              <button className="cx-primary" onClick={() => setAdding("import")} type="button">
                {tf("从直连模式导入 {0} 个", [pendingImports])}
              </button>
            ) : null}
            <button className={pendingImports ? "cx-secondary" : "cx-primary"} onClick={openCatalog} type="button">
              <Plus className="h-4 w-4" />
              {t("添加供应商")}
            </button>
          </div>
        </div>
      ) : null}
      {adding ? <ProviderAdder busy={busy} notify={notify} onClose={() => setAdding(false)} payload={payload} run={run} startWith={adding === "import" ? "import" : "catalog"} /> : null}
      {loginDialog}
      {form?.mode === "edit" ? (
        <ProviderFormDialog
          agentPicks={<EditAgentPicks busy={busy} entry={editingEntry ?? form.entry} payload={payload} run={run} />}
          busy={busy}
          form={form}
          onCancel={closeForm}
          onEditWindows={(models) => setFormWindows(models)}
          onSubmit={(draft, original) => void saveEdit(draft, original)}
          windowsEntry={editingEntry ?? undefined}
        />
      ) : null}
      {/* 编辑弹窗里的「上下文窗口」：复用详情里的窗口弹窗，叠在编辑弹窗上，存完回到编辑弹窗。 */}
      {editingEntry && formWindows ? (
        <ProviderWindowsDialog
          busy={busy !== null}
          entry={{ ...editingEntry, models: formWindows }}
          onCancel={() => setFormWindows(null)}
          onSave={(modelWindows, fallback, autoCompact, _synced, maxOutputTokens) => void saveFormWindows(modelWindows, fallback, autoCompact, maxOutputTokens)}
        />
      ) : null}
    </>
  );
}

/**
 * 订阅账号登录（新添加和「重新登录」共用）：返回登录函数、进行中的登录和它的弹窗 / 提示条。
 *
 * 登录要等用户在浏览器或 GitHub 上操作，最长 5–15 分钟，所以不占全局 busy（其它按钮照常可用），
 * 只用自己的 `pending`。关掉 Copilot 验证码弹窗、按 Esc 或点「取消登录」都会让后端中止这次登录
 * （释放回调端口、停止轮询）；开始新的登录时后端也会中止上一次。
 */
export function useAccountLogin(payload: GatewayPayload | null, run: Run, notify: Notify) {
  const [pending, setPending] = useState<AccountKind | null>(null);
  const [deviceCode, setDeviceCode] = useState<DeviceCode | null>(null);
  // 私有接口订阅：先选登录方式（或粘贴凭据），确认后才开始。
  // `providerId`：在一家里点「添加账号」，登录的账号加进这一家。
  const [choosing, setChoosing] = useState<{ item: SubscriptionView; skip?: GatewayAgentId[]; providerId?: string; relogin?: boolean } | null>(null);
  // 当前这次登录的序号：取消或开始新的登录后，旧登录的收尾不再改界面。
  const attempt = useRef(0);
  // 私有接口订阅的 `login()` 要等选登录方式 → 登录这一整段结束才返回：调用方（添加供应商）
  // 在返回后就关掉整个界面，提前返回会把选择弹窗一起销毁，登录页根本拉不起来（#2879）。
  const chooserDone = useRef<(() => void) | null>(null);
  const settleChooser = () => {
    const done = chooserDone.current;
    chooserDone.current = null;
    done?.();
  };
  const cancel = () => {
    attempt.current += 1;
    setPending(null);
    setDeviceCode(null);
    setChoosing(null);
    settleChooser();
    void invoke("cancel_gateway_login").catch(() => undefined);
  };
  /** 私有接口订阅的登录：开始 → （验证码弹窗 / 浏览器）→ 等完成后加进池里。 */
  const loginSubscription = async (item: SubscriptionView, method: SubscriptionLoginMethod, input: string, skip?: GatewayAgentId[], providerId?: string, relogin?: boolean) => {
    const kind: AccountKind = `sub:${item.id}`;
    const id = ++attempt.current;
    const current = () => attempt.current === id;
    const title = tf("登录 {0}", [item.name]);
    // 选择弹窗这一步结束了，登录本身结束时再通知 `login()` 的调用方。
    const done = chooserDone.current;
    chooserDone.current = null;
    setChoosing(null);
    setPending(kind);
    setDeviceCode(null);
    try {
      let start: SubscriptionLoginStart;
      try {
        const result = await invoke<{ status: string; message: string; start?: SubscriptionLoginStart | null }>("start_gateway_subscription_login", { kind: item.id, method, input });
        if (result.status !== "ok") {
          await notify(tf("{0}失败", [title]), result.message, "failed");
          return;
        }
        if (!result.start) {
          await notify(tf("{0}失败", [title]), t("登录响应缺少必要状态，请重试。"), "failed");
          return;
        }
        start = result.start;
      } catch (error) {
        await notify(t("调用失败"), String(error), "failed");
        return;
      }
      if (!current()) return;
      if (start.userCode) {
        setDeviceCode({ deviceCode: "", userCode: start.userCode, verificationUri: start.openUrl ?? "", interval: 5, expiresIn: 300, title, hint: start.message });
      } else if (start.openUrl) {
        void notify(title, start.message || t("已在浏览器打开登录页，登录完成后回到这里。5 分钟内有效。"), "info");
      }
      await run(`login:${kind}`, "finish_gateway_subscription_login", { kind: item.id, start, skipAgents: skip, providerId, relogin }, title, false, { background: true });
    } finally {
      if (current()) {
        setPending(null);
        setDeviceCode(null);
      }
      done?.();
    }
  };
  /** 登录订阅账号：ChatGPT / ChatGPT API / SuperGrok 走浏览器登录；Copilot 先显示验证码，再等你在 GitHub 上授权。
   * `skip` 是新添加时取消勾选的 Agent；重新登录已有账号时不传。`providerId` 给了时登录的账号加进这一家。 */
  const login = async (kind: AccountKind, skip?: GatewayAgentId[], providerId?: string, relogin?: boolean) => {
    const subscription = subscriptionOf(payload, kind);
    if (kind.startsWith("sub:")) {
      if (!subscription) {
        await notify(t("登录失败"), t("当前版本不支持这个订阅"), "failed");
        return;
      }
      settleChooser();
      return new Promise<void>((resolve) => {
        chooserDone.current = resolve;
        setChoosing({ item: subscription, skip, providerId, relogin });
      });
    }
    const id = ++attempt.current;
    const current = () => attempt.current === id;
    const title = tf("登录 {0}", [accountLabel(payload, kind)]);
    setPending(kind);
    setDeviceCode(null);
    try {
      if (kind === "copilot") {
        let code: DeviceCode;
        try {
          const result = await invoke<{ status: string; message: string } & Partial<DeviceCode>>("start_gateway_copilot_login");
          if (result.status !== "ok" || !result.userCode || !result.deviceCode) {
            await notify(tf("{0}失败", [title]), result.message, "failed");
            return;
          }
          code = { deviceCode: result.deviceCode, userCode: result.userCode, verificationUri: result.verificationUri ?? "https://github.com/login/device", interval: result.interval ?? 5, expiresIn: result.expiresIn ?? 900 };
        } catch (error) {
          await notify(t("调用失败"), String(error), "failed");
          return;
        }
        // 拿验证码期间已经取消了。
        if (!current()) return;
        setDeviceCode(code);
        await run("login:copilot", "finish_gateway_copilot_login", { code, skipAgents: skip, providerId, relogin }, title, false, { background: true });
        return;
      }
      void notify(title, t("已在浏览器打开登录页，登录完成后回到这里。5 分钟内有效。"), "info");
      await run(`login:${kind}`, BROWSER_LOGIN_COMMANDS[kind], skip || providerId ? { skipAgents: skip, providerId, relogin } : undefined, title, false, { background: true });
    } finally {
      if (current()) {
        setPending(null);
        setDeviceCode(null);
      }
    }
  };

  const dialog = choosing ? (
    <SubscriptionLoginDialog
      item={choosing.item}
      onCancel={() => {
        setChoosing(null);
        settleChooser();
      }}
      onStart={(method, input) => void loginSubscription(choosing.item, method, input, choosing.skip, choosing.providerId, choosing.relogin)}
    />
  ) : deviceCode ? (
    <DeviceCodeDialog code={deviceCode} notify={notify} onCancel={cancel} />
  ) : pending ? (
    <LoginPendingBar label={accountLabel(payload, pending)} onCancel={cancel} />
  ) : null;
  /** 直接导入本机已登录的订阅（供应商页的「发现本机登录」提示用），不再弹登录方式选择。 */
  const importLocal = (id: string) => {
    const item = payload?.subscriptions?.find((entry) => entry.id === id);
    if (item) void loginSubscription(item, "importLocal", "");
  };
  return { login, importLocal, pending, dialog };
}

/** 本机已登录、还没进池的订阅账号：开关开着时扫描一次，池子变了再扫。 */
function useLocalLogins(enabled: boolean, poolKey: string) {
  const [found, setFound] = useState<LocalLogin[]>([]);
  useEffect(() => {
    if (!enabled) {
      setFound([]);
      return;
    }
    let alive = true;
    invoke<{ status: string; logins?: LocalLogin[] }>("scan_gateway_local_logins")
      .then((result) => { if (alive) setFound(result.status === "ok" ? result.logins ?? [] : []); })
      .catch(() => { if (alive) setFound([]); });
    return () => { alive = false; };
  }, [enabled, poolKey]);
  return found;
}

/**
 * 发现本机已登录的订阅账号：列表下面一行小字（「发现 2 个本机已登录的订阅账号：Cursor、Kiro · 导入」），
 * 点开才列出账号逐个导入；不再整块卡片压在供应商列表上面。× 关掉这次的提示，长期不想看到在「网关」页关掉。
 */
function LocalLoginsCard({ found, busy, pending, onImport, onDismiss }: { found: LocalLogin[]; busy: boolean; pending: string | null; onImport: (id: string) => void; onDismiss: () => void }) {
  const [open, setOpen] = useState(false);
  const names = found.map((item) => maskAccountName(item.name)).join("、");
  return (
    <div className="gw-local-logins">
      <div className="gw-local-logins-line">
        <button aria-expanded={open} className="gw-pool-off-toggle gw-local-logins-toggle" onClick={() => setOpen(!open)} title={t("来自这些官方客户端的登录文件，导入时复制一份登录凭据进本地服务。不想看到这条提示，可以在「本地服务设置」里关掉「发现本机已登录的订阅账号」。")} type="button">
          <ChevronRight className="h-3.5 w-3.5" />
          {tf("发现 {0} 个本机已登录的订阅账号：{1}", [found.length, names])}
          <span className="gw-local-logins-action">{t("导入")}</span>
        </button>
        <button aria-label={t("关闭")} className="gw-icon-button gw-local-logins-dismiss" onClick={onDismiss} title={t("这次不再提示")} type="button"><X className="h-3.5 w-3.5" /></button>
      </div>
      {open ? (
        <div className="gw-card gw-local-logins-card">
          {found.map((item) => (
            <div className="gw-setting-row" key={`${item.id}:${item.account}`}>
              <div>
                <strong>{maskAccountName(item.name)}</strong>
                <small>{item.account ? maskAccountName(item.account) : t("本机官方客户端已登录")}</small>
              </div>
              <span />
              <button className="gw-text-button strong" disabled={busy || pending !== null} onClick={() => onImport(item.id)} type="button">
                {pending === `sub:${item.id}` ? t("导入中…") : t("导入")}
              </button>
            </div>
          ))}
        </div>
      ) : null}
    </div>
  );
}

/** 「添加供应商」整套流程：目录弹窗 → 填写表单或订阅登录，顶部可选给哪些 Agent 用。
 * 共享供应商和总览都用它；流程结束（添加成功、取消或登录结束）时调 `onClose`。 */
export function ProviderAdder({
  payload,
  busy,
  run,
  notify,
  onClose,
  startWith = "catalog",
  includeAgents = [],
  owner,
  scope,
  directOnly = false,
  onSubmitDraft,
}: {
  payload: GatewayPayload | null;
  busy: string | null;
  run: Run;
  notify: Notify;
  onClose: () => void;
  /** 「import」：引导卡片点进来，直接打开从直连模式导入；「paste-auth」：直接打开粘贴/选择 auth.json 导入弹窗。 */
  startWith?: "catalog" | "import" | "paste-auth";
  /** 不管「添加供应商时自动加入」怎么设都预先勾上的 Agent（从 Claude 页添加时勾上 Claude Desktop）。 */
  includeAgents?: GatewayAgentId[];
  /** 从哪个 Agent 的页面加的：Claude 页传 `claude`，记进供应商，两边的「显示其他 Agent 的供应商」按它筛。 */
  owner?: "claude";
  /** 当前所在 Agent 视角（codex / claude / claude-desktop）：独立模式下去掉底部全局 Agent 勾选，按当前 Agent 默认归属与协议。 */
  scope?: "codex" | "claude" | "claude-desktop";
  /** 直连模式下打开目录时，不列出只能经本地服务代登录的订阅账号。 */
  directOnly?: boolean;
  /** 可选的自定义提交（例如 Codex 原生协议写进直连列表）：返回 "done" 关闭，"cancel" 保持打开，"fallback" 继续走共享池创建。 */
  onSubmitDraft?: (draft: ProviderDraft) => Promise<"done" | "fallback" | "cancel">;
}) {
  const effectiveScope = scope ?? owner;
  // 独立模式下按所在页只给当前 Agent 打开（其它 Agent 记入 skipAgents，需要时随时在它自己的页面拨开）；
  // 非独立入口（例如旧总览）仍按各 Agent 的「添加供应商时自动加入」预选并允许勾选。
  const [picked, setPicked] = useState<GatewayAgentId[]>(() => {
    if (effectiveScope === "codex") return ["codex"];
    if (effectiveScope === "claude") return includeAgents.length ? [...new Set<GatewayAgentId>(includeAgents)] : ["claude"];
    if (effectiveScope === "claude-desktop") return includeAgents.length ? [...new Set<GatewayAgentId>(includeAgents)] : ["claude-desktop"];
    return [...new Set([...defaultProviderAgents(payload), ...includeAgents])];
  });
  const skipAgents = skippedAgents(payload, picked);
  const [catalogOpen, setCatalogOpen] = useState(startWith === "catalog");
  const [importOnly, setImportOnly] = useState(startWith === "import");
  const [form, setForm] = useState<FormState | null>(null);
  const [pasteAuthOpen, setPasteAuthOpen] = useState(startWith === "paste-auth");
  const [pasteAuthText, setPasteAuthText] = useState("");
  const [loggingIn, setLoggingIn] = useState(false);
  const { login, dialog } = useAccountLogin(payload, run, notify);
  const agentPicks = effectiveScope ? null : <AgentPicks onChange={setPicked} payload={payload} picked={picked} />;
  const defaultProtocol = effectiveScope === "claude" || effectiveScope === "claude-desktop" ? "anthropicMessages" : effectiveScope === "codex" ? "responses" : undefined;
  const submit = async (draft: ProviderDraft) => {
    if (!form || form.mode === "edit") return;
    if (onSubmitDraft) {
      const outcome = await onSubmitDraft(draft);
      if (outcome === "done") {
        onClose();
        return;
      }
      if (outcome === "cancel") return;
    }
    const input = providerInput(draft);
    if (await run("add:create", "create_gateway_provider", { input, source: form.mode === "preset" ? `preset:${form.preset.key}` : "custom", skipAgents, ...(owner ? { owner } : {}) }, t("添加供应商"))) onClose();
  };
  return (
    <>
      {catalogOpen ? (
        <ProviderCatalog
          agentPicks={agentPicks}
          busy={busy}
          directOnly={directOnly}
          notify={notify}
          onClose={onClose}
          onCustom={(client) => { setCatalogOpen(false); setForm({ mode: "custom", client }); }}
          onLogin={(kind) => {
            setCatalogOpen(false);
            setLoggingIn(true);
            void login(kind, skipAgents).finally(onClose);
          }}
          onPasteAuthJson={() => { setCatalogOpen(false); setPasteAuthOpen(true); }}
          onPreset={(preset) => { setCatalogOpen(false); setForm({ mode: "preset", preset }); }}
          owner={owner}
          payload={payload}
          run={run}
          scope={effectiveScope}
          skipAgents={skipAgents}
        />
      ) : null}
      {importOnly ? (
        <ImportDialog
          agentPicks={agentPicks}
          busy={busy}
          onClose={onClose}
          onLogin={() => {
            setImportOnly(false);
            setLoggingIn(true);
            void login("chatgpt", skipAgents).finally(onClose);
          }}
          owner={owner}
          payload={payload}
          run={run}
          skipAgents={skipAgents}
        />
      ) : null}
      {loggingIn ? dialog : null}
      {pasteAuthOpen ? (
        <PasteAuthJsonDialog
          busy={busy}
          value={pasteAuthText}
          onChange={setPasteAuthText}
          onClose={() => { setPasteAuthOpen(false); onClose(); }}
          onSubmit={async () => {
            if (await run("add:paste-auth", "import_gateway_chatgpt_auth_json", { authJson: pasteAuthText, skipAgents }, t("导入 auth.json"))) {
              setPasteAuthText("");
              setPasteAuthOpen(false);
              onClose();
            }
          }}
        />
      ) : null}
      {form ? (
        <ProviderFormDialog
          agentPicks={agentPicks}
          busy={busy}
          defaultProtocol={defaultProtocol}
          codexDirect={effectiveScope === "codex" && directOnly}
          form={form}
          onCancel={() => {
            setForm(null);
            if (startWith === "catalog") setCatalogOpen(true);
            else onClose();
          }}
          onSubmit={(draft) => void submit(draft)}
          submitLabel={effectiveScope ? t("添加供应商") : t("添加到共享供应商")}
        />
      ) : null}
    </>
  );
}

function PoolRow({
  entry,
  payload,
  busy,
  run,
  notify,
  expanded,
  dragging,
  onToggleExpand,
  onEdit,
  onRelogin,
  loggingIn,
}: {
  entry: GatewayPoolEntry;
  payload: GatewayPayload | null;
  busy: string | null;
  run: Run;
  notify: Notify;
  expanded: boolean;
  dragging: boolean;
  onToggleExpand: () => void;
  /** 打开编辑弹窗；「headers」时直接滚到请求头一节。 */
  onEdit: (focus?: "headers") => void;
  onRelogin: () => void;
  /** 这个账号类型正在登录（浏览器 / 设备码），按钮显示进行中。 */
  loggingIn: boolean;
}) {
  const enabled = providerEnabled(entry);
  const effectiveProxy = entry.effectiveProxy ?? entry.proxy;
  // 引用 Codex 直连供应商的：地址、Key、模型、窗口、思考等级、请求头都归直连供应商，这里只读，也不能单独删；
  // 价格、代理、限速、开关是共享供应商自己的，照常能改。
  const linked = Boolean(entry.linkedCodexRelay);
  // 拖动中跟手移动，松手时 200ms 滑到新位置；拖着的那一行本身不加过渡，免得跟不上指针。
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({ id: entry.id });
  const status = memberStatus(payload, entry.id);
  const failures = (payload?.health.keys ?? []).filter((key) => key.relayId === entry.id && key.state !== "ok");
  const breaker = payload?.health.providers.some((item) => item.relayId === entry.id && item.breakerOpen);
  const tone = !enabled ? "off" : status.state === "cooling" ? "error" : "on";
  // 倍率 / 余额显示在名字下面（ProviderRowReadings，同一个缓存键、同一次查询）；这里只用来判断访问令牌、给刷新入口。
  const billing = useRelayBillingProbe(
    relayBillingGatewayCacheKey(entry),
    () => invoke<Partial<RelayBillingProbe> & { status: string }>("probe_gateway_provider_billing", { id: entry.id }),
  );
  // DeepSeek、Kimi 等有余额接口的厂商：卡片余额和「用量」页、托盘面板同一来源（#2793）。
  const vendorBalance = useProviderBalance(entry, enabled && Boolean(entry.balanceApi));
  // new-api 的访问令牌（#2793）：识别成 new-api 或已经配过时，详情里才有这一行。
  const [accessOpen, setAccessOpen] = useState(false);
  const showAccess = !entry.account && (billing.probe?.platform === "newapi" || Boolean(entry.newapiAccess));
  const saveAccess = async (token: string | null, userId: string, clear: boolean) => {
    const title = clear ? t("清除访问令牌") : t("保存访问令牌");
    if (await run(`newapi-access:${entry.id}`, "save_gateway_provider_newapi_access", { id: entry.id, token, userId, clear }, title)) setAccessOpen(false);
  };
  const sub = <>{linked ? `${t("来自 Codex")} · ` : null}{providerRowSubtitle(entry, payload)}</>;
  // 价格、代理各开各的弹窗。
  const [extrasOpen, setExtrasOpen] = useState<"price" | "proxy" | null>(null);
  const [limitsOpen, setLimitsOpen] = useState(false);
  // 模型弹窗：「edit」直接编辑，「sync」打开就从上游同步（「从上游同步」按钮和「+N 新模型」都走这个）。
  const [modelsOpen, setModelsOpen] = useState<"edit" | "sync" | null>(null);
  // 窗口 / 思考等级弹窗：「sync」时打开就展开「从上游同步」。
  const [windowsOpen, setWindowsOpen] = useState<"edit" | "sync" | null>(null);
  // 生图模型单独一行，「模型」里只列能聊天的。
  const imageModels = entry.imageModels ?? [];
  const chatModels = entry.models.filter((model) => !imageModels.some((image) => image.toLowerCase() === model.toLowerCase()));
  const [allModels, setAllModels] = useState(false);
  const modelsCollapsible = chatModels.length > MODEL_CHIP_COLLAPSE;
  const shownModels = modelsCollapsible && !allModels ? chatModels.slice(0, MODEL_CHIP_PREVIEW) : chatModels;
  const [reasoningOpen, setReasoningOpen] = useState<"edit" | "sync" | null>(null);
  // 「测试」弹窗：null 时用当前选中的 Key，给了标识就只用那个 Key；undefined 表示没打开。
  const [testKey, setTestKey] = useState<string | null | undefined>(undefined);
  const reasoning = reasoningSummary(entry);
  // 从上游同步上下文窗口 / 思考等级（#2807）在两个弹窗里：填入后随保存写入；
  // 仍与上游一致的值随保存一起标记来源。订阅账号的模型接口不带这些资料。
  const metaSyncable = !entry.account && entry.models.length > 0;
  const saveReasoning = async (modelMetadata: string, synced: ReasoningSyncPick[], original: string) => {
    if (!(await run(`reasoning:${entry.id}`, "save_gateway_provider_metadata", { id: entry.id, modelMetadata, synced, original }, t("保存思考等级")))) return;
    setReasoningOpen(null);
  };
  const windows = windowSummary(entry);
  const saveWindows = async (
    modelWindows: Record<string, number>,
    fallback: number | null,
    autoCompact: { models: Record<string, number>; fallback: number | null },
    synced: WindowSyncPick[],
    maxOutputTokens: { models: Record<string, number>; fallback: number | null },
  ) => {
    if (!(await run(`windows:${entry.id}`, "save_gateway_provider_windows", {
      id: entry.id, windows: modelWindows, fallback, autoCompact, maxOutputTokens, synced, original: providerWindowSnapshot(entry),
    }, t("保存上下文窗口")))) return;
    setWindowsOpen(null);
  };
  const newModels = entry.upstreamNew?.length ?? 0;
  const saveModels = async (models: string[], defaultModel: string, edit: ModelEditContext) => {
    if (await run(`models:${entry.id}`, "save_gateway_provider_models", { id: entry.id, models, defaultModel, edit }, t("保存模型列表"))) setModelsOpen(null);
  };
  const price = priceSummary(entry);
  // 订阅账号和 OpenCode Go、Command Code 等 API Key 套餐能查额度（#3084）；后端给标志，首次查询前就显示这一行。
  const hasQuota = quotaSupported(entry);
  const testBlocked = subscriptionBlockReason(entry);
  const saveExtras = async (nextPrice: ProviderPrice | null, modelPrices: Record<string, ProviderPrice> | null, proxy?: string) => {
    const title = extrasOpen === "proxy" ? t("保存代理") : t("保存价格");
    const args = { id: entry.id, price: nextPrice, modelPrices, ...(proxy !== undefined ? { proxy } : {}) };
    if (await run(`extras:${entry.id}`, "save_gateway_provider_extras", args, title)) setExtrasOpen(null);
  };
  const saveProxyProfile = async (profileId: string) => {
    if (await run(`proxy-wire:${entry.id}`, "set_gateway_provider_proxy_profile", { id: entry.id, profileId }, t("保存代理接线"))) {
      setExtrasOpen(null);
    }
  };
  const keyLimits = keyLimitSummary(entry);
  const headersSummary = providerHeadersSummary(entry.customHeaders);
  const saveLimits = async (rpm: number | null, concurrency: number | null) => {
    if (await run(`limits:${entry.id}`, "save_gateway_provider_limits", { id: entry.id, rpm, concurrency }, t("保存限速"))) setLimitsOpen(false);
  };
  const remove = async () => {
    const ok = await appConfirm(poolProviderDeleteConfirmMessage(payload, entry), { title: t("删除供应商"), confirmText: t("删除"), danger: true });
    if (ok) await run(`remove:${entry.id}`, "delete_gateway_provider", { id: entry.id }, t("删除供应商"));
  };
  return (
    <div className="gw-pool-item" data-dragging={dragging || isDragging} data-expanded={expanded} data-off={!enabled} data-pool-id={entry.id} ref={setNodeRef} style={{ transform: DndCSS.Translate.toString(transform), transition: isDragging ? "none" : transition ?? "transform 200ms ease" }}>
      {/* 整行点击展开；把手、开关、按钮各管各的。 */}
      <div
        className="gw-pool-row"
        onClick={(event) => {
          if ((event.target as HTMLElement).closest("button, a, input, .gw-grip")) return;
          onToggleExpand();
        }}
      >
        <span
          {...attributes}
          {...listeners}
          aria-label={t("拖动排序")}
          className="gw-grip"
          title={t("拖动排序：同一个模型有多家时按这个顺序尝试")}
        >
          <GripVertical className="h-4 w-4" />
        </span>
        <Avatar baseUrl={entry.baseUrl} name={entry.name} size="lg" />
        <div className="gw-pool-summary">
          <div className="gw-pool-main">
            <strong>{maskAccountName(entry.name)}</strong>
            <small>{sub}{!hasQuota && <ProviderRowReadings entry={entry} />}</small>
          </div>
          {hasQuota && <div className="gw-pool-readings"><ProviderRowReadings entry={entry} /></div>}
        </div>
        <span className="gw-pool-status">
          {newModels && !linked ? (
            <button className="gw-new-models" onClick={() => setModelsOpen("sync")} title={t("后台检查发现上游有新模型，点开查看")} type="button">
              {tf("+{0} 新模型", [newModels])}
            </button>
          ) : null}
          <i className="gw-dot" data-tone={tone} />
          {/* 套餐、倍率、余额都在名字下面那几行（ProviderRowReadings），右边只放状态和刷新入口，不重复。 */}
          {!enabled ? t("已关闭")
            // 只有一个 Key（订阅登录就是一个账号）时「🔑 1」没信息量，写「可用」。
            : status.text === "{0} 个 Key" && Number(status.args[0]) <= 1 ? t("可用") : <MemberStatusLabel status={status} />}
          {enabled && (billing.probe || entry.balanceApi) ? (
            // 和「重新识别」同一种隐形按钮：悬停这一行才出现，不挤动「● 可用」。
            <RelayBillingRefreshButton
              className="relay-billing-retry"
              loading={billing.loading || vendorBalance.loading}
              onRefresh={() => {
                if (billing.probe) billing.refresh();
                if (entry.balanceApi) vendorBalance.refresh();
              }}
            />
          ) : null}
          {enabled && !billing.probe && billing.settled ? (
            <RelayBillingRetry failure={billing.failure} loading={billing.loading} onRefresh={billing.refresh} />
          ) : null}
        </span>
        <span className="gw-pool-actions">
          {/* 普通订阅没有可编辑的连接；ChatGPT 订阅可编辑独立的额度策略。 */}
          {(entry.account && entry.account !== "chatgpt") || linked ? (
            <span aria-hidden="true" className="gw-pool-edit-slot" />
          ) : (
            <button
              aria-label={tf("编辑 {0}", [maskAccountName(entry.name)])}
              className="gw-icon-button gw-pool-edit"
              onClick={() => onEdit()}
              title={entry.account === "chatgpt" ? t("编辑订阅额度策略") : t("编辑名称、地址、协议与模型")}
              type="button"
            >
              <Pencil className="h-4 w-4" />
            </button>
          )}
          <Switch
            pending={busy !== null}
            label={tf("{0} 参与调度", [maskAccountName(entry.name)])}
            on={enabled}
            onToggle={() => void run(`toggle:${entry.id}`, "set_gateway_provider_enabled", { id: entry.id, enabled: !enabled }, t("切换供应商"), true)}
          />
        </span>
        <button aria-expanded={expanded} aria-label={t("详情")} className="gw-chevron" data-open={expanded} onClick={onToggleExpand} type="button">
          <ChevronRight className="h-4 w-4" />
        </button>
      </div>
      {expanded ? (
        <div className="gw-agent-detail gw-pool-detail">
          {linked ? (
            <div className="gw-detail-row">
              <span className="gw-detail-label">{t("来源")}</span>
              <div className="gw-detail-value gw-detail-hint">
                {t("Codex 的直连供应商，默认共享给所有 Agent：地址、Key、模型、上下文窗口和思考等级在 Codex「连接与供应商」里改，这里跟着变；在 Codex 里删掉它，这里也一起去掉")}
              </div>
            </div>
          ) : null}
          {/* 模型单独一块：标题行带数量和操作，下面是模型名标签（Agent 里的完整名「供应商/模型」在悬停提示里）。 */}
          <div className="gw-detail-row gw-detail-models">
            <span className="gw-detail-label">{t("模型")}<span className="gw-detail-count">{chatModels.length}</span></span>
            <div className="gw-detail-value gw-chip-row">
              {shownModels.map((model) => <code className="gw-chip" key={model} title={`${entry.id}/${model}`}>{model}</code>)}
              {chatModels.length === 0 ? <span className="gw-muted">{t("未配置模型")}</span> : null}
              {modelsCollapsible ? (
                <button className="gw-text-button" onClick={() => setAllModels(!allModels)} type="button">
                  {allModels ? t("收起") : tf("显示全部 {0} 个模型", [chatModels.length])}
                </button>
              ) : null}
            </div>
            {linked ? null : <span className="gw-detail-actions">
              <EditIcon disabled={busy !== null} label={t("编辑模型列表")} onClick={() => setModelsOpen("edit")} />
              {/* 从上游同步（#2785）：打开模型弹窗就拉上游、列出差异，勾选要删、要加的再保存；拉取失败不改列表。 */}
              <button
                className="gw-text-button gw-sync-button"
                disabled={busy !== null}
                onClick={() => setModelsOpen("sync")}
                title={t("用已保存的 Key 或登录拉取上游模型，先列出差异，勾选后再改列表")}
                type="button"
              >
                <RefreshCw className={busy === `sync-models:${entry.id}` ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} />
                {t("从上游同步")}
              </button>
            </span>}
          </div>
          {imageModels.length ? (
            <div className="gw-detail-row">
              <span className="gw-detail-label">{t("生图模型")}</span>
              <div className="gw-detail-value gw-chip-row">
                {imageModels.map((model) => <code className="gw-chip" key={model}>{imageModelLabel(model, entry.account === "chatgpt")}</code>)}
              </div>
              <span className="gw-detail-actions gw-detail-hint" title={entry.account === "chatgpt" ? t("ChatGPT 后端自己选生图模型；在「Agent 接入」里选用哪个") : t("Agent 不和它们对话，不在模型列表里；在「Agent 接入」里选用哪个")}>
                {t("在「Agent 接入」里选用")}
              </span>
            </div>
          ) : null}
          <div className="gw-detail-row">
            <span className="gw-detail-label">{entry.account ? t("套餐") : "Key"}</span>
            <div className="gw-detail-value gw-chip-row">
              {entry.account ? <span>{entry.plan || t("未知")}</span> : entry.keys?.length ? <ProviderKeyList busy={busy} entry={entry} healthKeys={payload?.health.keys} onTest={(keyId) => setTestKey(keyId)} readOnly={linked} run={run} /> : <KeyCount count={entry.keyCount} />}
              {failures.map((key) => (
                <span className="gw-key-failure" key={key.keyId}>
                  {key.manuallyDisabled
                    ? `${keyLabel(entry.keys, key.keyId)}${t("：")}${t("已临时停用（重启后自动恢复）")}`
                    : `${keyLabel(entry.keys, key.keyId)}${t("：")}${[t(failureLabel(key.lastFailure)) || t(key.state === "disabled" ? "已停用" : "冷却中"), formatRemaining(key.remainingMs)].filter(Boolean).join(" · ")}`}
                </span>
              ))}
            </div>
            <span className="gw-detail-actions">
              {failures.length || breaker ? (
                <button className="gw-text-button" disabled={busy !== null} onClick={() => void run(`reset:${entry.id}`, "reset_gateway_key_health", { relayId: entry.id }, t("重置 Key 状态"), true)} type="button">
                  {t("重置")}
                </button>
              ) : null}
            </span>
          </div>
          {showAccess ? (
            <div className="gw-detail-row">
              <span className="gw-detail-label">{t("访问令牌")}</span>
              <div className="gw-detail-value gw-chip-row">
                {entry.newapiAccess ? (
                  <code className="gw-chip">{entry.newapiAccess.masked}</code>
                ) : (
                  <span className="gw-muted">{t("未填写：Key 不限额度时查不到账户余额")}</span>
                )}
                {entry.newapiAccess?.userId ? <span className="gw-muted">{tf("用户 ID {0}", [entry.newapiAccess.userId])}</span> : null}
              </div>
              <span className="gw-detail-actions">
                <EditIcon disabled={busy !== null} label={t("编辑访问令牌")} onClick={() => setAccessOpen(true)} />
              </span>
            </div>
          ) : null}
          {hasQuota ? (
            <div className={`gw-detail-row${entry.account === "chatgpt" ? " gw-quota-detail-row" : ""}`}>
              <span className="gw-detail-label">{t("额度")}</span>
              <div className="gw-detail-value gw-chip-row">
                {entry.account === "chatgpt" && entry.quota?.windows.length ? <AccountQuotaDetails entry={entry} /> : entry.quota ? <QuotaWindows maxAgeSeconds={entry.subscriptionPolicy?.maxAgeSeconds} quota={entry.quota} /> : <span className="gw-muted">{entry.account ? t("尚未取得官方用量") : t("尚未取得套餐用量")}</span>}
              </div>
              <span className="gw-detail-actions">
                <button
                  className="gw-text-button gw-sync-button"
                  disabled={busy !== null}
                  onClick={() => void run(`quota:${entry.id}`, "refresh_gateway_quota", { id: entry.id }, t("刷新额度"), true)}
                  type="button"
                >
                  <RefreshCw className={busy === `quota:${entry.id}` ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} />
                  {t("刷新")}
                </button>
              </span>
            </div>
          ) : null}
          {entry.account === "chatgpt" ? <ResetCreditsRow busy={busy} entry={entry} run={run} /> : null}
          {entry.account === "chatgpt" ? (
            <div className="gw-detail-row">
              <span className="gw-detail-label">{t("订阅额度策略")}</span>
              <div className="gw-detail-value">
                {t("按官方窗口限制")}
              </div>
              <span className="gw-detail-actions"><EditIcon disabled={busy !== null} label={t("编辑订阅额度策略")} onClick={() => onEdit()} /></span>
            </div>
          ) : null}
          {/* 价格、窗口、思考等级、代理、限速不常改：收进「更多设置」，展开详情先看到模型、Key、额度。 */}
          <details className="gw-detail-advanced gw-pool-more">
            <summary>
              <ChevronRight aria-hidden="true" className="h-3.5 w-3.5" />
              {t("更多设置")}
              <span className="gw-pool-more-hint">{entry.account ? t("价格、上下文窗口、思考等级、代理、限速") : t("价格、上下文窗口、思考等级、代理、限速、请求头")}</span>
            </summary>
          <div className="gw-detail-row">
            <span className="gw-detail-label">{t("价格")}</span>
            <div className="gw-detail-value gw-chip-row">
              <span className={price ? undefined : "gw-muted"}>{price || t("未填写，不估算费用")}</span>
            </div>
            <span className="gw-detail-actions">
              <EditIcon disabled={busy !== null} label={t("编辑价格")} onClick={() => setExtrasOpen("price")} />
              {/* 一键按公开价格表更新所有模型的价格，不用打开弹窗。 */}
              <button
                className="gw-text-button gw-sync-button"
                disabled={busy !== null || entry.models.length === 0}
                onClick={() => void run(`prices:${entry.id}`, "sync_gateway_provider_prices", { id: entry.id }, t("同步价格"))}
                title={t("按公开价格表（models.dev）更新所有模型的价格")}
                type="button"
              >
                <RefreshCw className={busy === `prices:${entry.id}` ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} />
                {t("同步")}
              </button>
            </span>
          </div>
          <div className="gw-detail-row">
            <span className="gw-detail-label">{t("上下文窗口")}</span>
            <div className="gw-detail-value gw-chip-row">
              <span className={windows ? undefined : "gw-muted"}>{windows || t("未填写，用模型自带资料")}</span>
            </div>
            <span className="gw-detail-actions">
              {linked ? null : <EditIcon disabled={busy !== null || entry.models.length === 0} label={t("编辑上下文窗口")} onClick={() => setWindowsOpen("edit")} />}
              {metaSyncable && !linked ? (
                <MetaSyncButton
                  busy={busy}
                  busyKey={`windows-sync:${entry.id}`}
                  onClick={() => setWindowsOpen("sync")}
                  title={t("读取上游 /models 返回的上下文窗口，先列出差异，勾选后再写入")}
                />
              ) : null}
            </span>
          </div>
          <div className="gw-detail-row">
            <span className="gw-detail-label">{t("思考等级")}</span>
            <div className="gw-detail-value gw-chip-row">
              <span className={reasoning ? undefined : "gw-muted"}>{reasoning || t("按内置资料")}</span>
            </div>
            <span className="gw-detail-actions">
              {linked ? null : <EditIcon disabled={busy !== null || entry.models.length === 0} label={t("编辑思考等级")} onClick={() => setReasoningOpen("edit")} />}
              {metaSyncable && !linked ? (
                <MetaSyncButton
                  busy={busy}
                  busyKey={`reasoning-sync:${entry.id}`}
                  onClick={() => setReasoningOpen("sync")}
                  title={t("读取上游 /models 返回的思考等级，先列出差异，勾选后再写入")}
                />
              ) : null}
            </span>
          </div>
          <div className="gw-detail-row">
            <span className="gw-detail-label">{t("代理")}</span>
            <div className="gw-detail-value gw-chip-row">
              {isDirectProxy(effectiveProxy) ? <span>{t("不使用代理（直连）")}</span> : effectiveProxy ? <code className="gw-chip">{proxyDisplayAddress(effectiveProxy)}</code> : <span className="gw-muted">{t("沿用系统代理")}</span>}
            </div>
            <span className="gw-detail-actions">
              <EditIcon disabled={busy !== null} label={t("编辑代理")} onClick={() => setExtrasOpen("proxy")} />
            </span>
          </div>
          <div className="gw-detail-row">
            <span className="gw-detail-label">{t("限速")}</span>
            <div className="gw-detail-value gw-chip-row">
              <span className={keyLimits ? undefined : "gw-muted"} title={t("按每个 Key 计；达到上限时先换别的 Key 或下一家，都满了就排队等待（最多 2 分钟）。")}>
                {keyLimits || t("不限")}
              </span>
            </div>
            <span className="gw-detail-actions">
              <EditIcon disabled={busy !== null} label={t("编辑限速")} onClick={() => setLimitsOpen(true)} />
            </span>
          </div>
          {/* 自定义请求头（#3075）：只列名称（值可能是凭据），在编辑弹窗里改；订阅账号不开放。 */}
          {!entry.account ? (
            <div className="gw-detail-row">
              <span className="gw-detail-label">{t("请求头")}</span>
              <div className="gw-detail-value gw-chip-row">
                {headersSummary ? <code className="gw-chip" title={t("测试连接、获取模型和实际请求都会带上")}>{headersSummary}</code> : <span className="gw-muted">{t("未设置")}</span>}
              </div>
              <span className="gw-detail-actions">
                {linked ? null : <EditIcon disabled={busy !== null} label={t("编辑自定义请求头")} onClick={() => onEdit("headers")} />}
              </span>
            </div>
          ) : null}
          </details>
          <div className="gw-detail-row gw-detail-foot">
            <span className="gw-detail-label" />
            <div className="gw-detail-value">
              {/* 普通供应商的「编辑」在标题栏；这里是测试和订阅账号的重新登录。 */}
              <span className="gw-detail-foot-actions">
                <button
                  className="gw-text-button gw-sync-button"
                  disabled={busy !== null || Boolean(testBlocked)}
                  onClick={() => setTestKey(null)}
                  title={testBlocked ? t(maskAccountText(testBlocked)) : t("发一条很短的请求，看这家供应商能不能用、多快回复；不计入路由与统计")}
                  type="button"
                >
                  <Zap className="h-3.5 w-3.5" />
                  {t("测试")}
                </button>
                {canSharePoolProvider(entry) ? (
                  <button
                    className="gw-text-button"
                    disabled={busy !== null}
                    onClick={() => void copyProviderImportLink(entry, notify)}
                    title={t("复制 codexplusplus:// 一键导入链接（API Key 已替换为占位符，不含真实密钥）")}
                    type="button"
                  >
                    {t("复制导入链接")}
                  </button>
                ) : null}
                {/* 引用直连供应商的账号由那边管理，在这里登录会被拒绝。 */}
                {entry.account && !linked && entry.source !== "native:external" ? (
                  <button className="gw-text-button" disabled={busy !== null || loggingIn} onClick={onRelogin} type="button">
                    {loggingIn ? t("登录中…") : t("重新登录")}
                    <ChevronRight className="h-3.5 w-3.5" />
                  </button>
                ) : null}
              </span>
              {linked ? null : (
                <button className="gw-danger-link" disabled={busy !== null} onClick={() => void remove()} type="button">
                  {t("删除")}
                </button>
              )}
            </div>
          </div>
        </div>
      ) : null}
      {testKey !== undefined ? <ProviderTestDialog entry={entry} keyId={testKey} onEditSubscription={() => onEdit()} onClose={() => setTestKey(undefined)} /> : null}
      {modelsOpen ? (
        <ProviderModelsDialog
          key={entry.id}
          busy={busy !== null}
          entry={entry}
          onCancel={() => setModelsOpen(null)}
          onSave={saveModels}
          syncOnOpen={modelsOpen === "sync"}
        />
      ) : null}
      {reasoningOpen ? (
        <ProviderReasoningDialog
          busy={busy !== null}
          entry={entry}
          onCancel={() => setReasoningOpen(null)}
          onSave={saveReasoning}
          syncOnOpen={reasoningOpen === "sync"}
          upstreamSync={metaSyncable}
        />
      ) : null}
      {windowsOpen ? (
        <ProviderWindowsDialog
          busy={busy !== null}
          entry={entry}
          onCancel={() => setWindowsOpen(null)}
          onSave={(modelWindows, fallback, autoCompact, synced, maxOutputTokens) => void saveWindows(modelWindows, fallback, autoCompact, synced, maxOutputTokens)}
          syncOnOpen={windowsOpen === "sync"}
          upstreamSync={metaSyncable}
        />
      ) : null}
      {accessOpen ? (
        <ProviderNewApiAccessDialog
          busy={busy !== null}
          entry={entry}
          onCancel={() => setAccessOpen(false)}
          onClear={() => void saveAccess(null, "", true)}
          onSave={(token, userId) => void saveAccess(token, userId, false)}
        />
      ) : null}
      {limitsOpen ? (
        <ProviderLimitsDialog busy={busy !== null} entry={entry} onCancel={() => setLimitsOpen(false)} onSave={(rpm, concurrency) => void saveLimits(rpm, concurrency)} />
      ) : null}
      {extrasOpen ? (
        <ProviderExtrasDialog
          section={extrasOpen}
          busy={busy !== null}
          entry={entry}
          proxyProfiles={(payload?.proxyProfiles ?? payload?.gateway.proxyProfiles ?? []).map((profile) => ({ id: profile.id, name: profile.name }))}
          onCancel={() => setExtrasOpen(null)}
          onSaveProxyProfile={(profileId) => void saveProxyProfile(profileId)}
          onSave={(nextPrice, modelPrices, proxy) => void saveExtras(nextPrice, modelPrices, proxy)}
        />
      ) : null}
    </div>
  );
}

/** 详情里「上下文窗口」「思考等级」的「从上游同步」（#2807）：打开对应弹窗并展开同步面板。 */
function MetaSyncButton({ busy, busyKey, title, onClick }: { busy: string | null; busyKey: string; title: string; onClick: () => void }) {
  return (
    <button className="gw-text-button gw-sync-button" disabled={busy !== null} onClick={onClick} title={title} type="button">
      <RefreshCw className={busy === busyKey ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} />
      {t("从上游同步")}
    </button>
  );
}

/** 详情里各项的「编辑」：铅笔图标按钮，文案放在无障碍名和悬停提示里（#2782）。 */
function EditIcon({ label, disabled, onClick }: { label: string; disabled: boolean; onClick: () => void }) {
  return (
    <button aria-label={label} className="gw-icon-button gw-inline-icon" disabled={disabled} onClick={onClick} title={label} type="button">
      <Pencil className="h-3.5 w-3.5" />
    </button>
  );
}

/** 添加时给哪些 Agent 用：一排可切换的 Agent，默认按各自的「添加供应商时自动加入」。 */
function AgentPicks({ payload, picked, onChange }: { payload: GatewayPayload | null; picked: GatewayAgentId[]; onChange: (next: GatewayAgentId[]) => void }) {
  // 只列内置的三个和已接入的通用 Agent；装了但没接入的不在这里出现。
  const agents = glanceAgents(payload?.agents);
  if (!agents.length) return null;
  return (
    <div className="gw-agent-picks">
      <span>{t("添加后给这些 Agent 用")}</span>
      {agents.map((agent) => {
        const on = picked.includes(agent.agent);
        return (
          <button
            aria-pressed={on}
            data-on={on}
            key={agent.agent}
            onClick={() => onChange(on ? picked.filter((item) => item !== agent.agent) : [...picked, agent.agent])}
            type="button"
          >
            <AgentIcon agent={agent.agent} className="gw-agent-pick-icon" />
            {agent.name}
            {on ? <Check className="h-3.5 w-3.5" /> : null}
          </button>
        );
      })}
      {picked.length === 0 ? <em>{t("都不选也能添加，之后在 Agent 的「挑选」里再打开")}</em> : null}
    </div>
  );
}

type CatalogItem = { key: string; name: string; sub?: string; search?: string; added?: boolean; icon?: ReactNode; onClick: () => void };

/** 编辑时给哪些 Agent 用（#3030）：每个已接入 Agent 一个开关，改的是各自的「挑选」排除列表。 */
function EditAgentPicks({ payload, busy, run, entry }: { payload: GatewayPayload | null; busy: string | null; run: Run; entry: GatewayPoolEntry }) {
  const connected = connectedAgents(payload);
  // 只列已接入的 Agent：没接入的谈不上用不用这家供应商。
  const agents = glanceAgents(payload?.agents).filter((agent) => connected.includes(agent.agent));
  if (!agents.length) return null;
  const toggle = (agent: GatewayAgentId, on: boolean) => {
    const binding = payload?.gateway.bindings[agent];
    if (!binding) return;
    void run(`pool:${agent}:${entry.id}`, "save_gateway_binding", { agent, binding: { ...binding, poolExclude: poolExcludeToggle(binding.poolExclude, entry.id, on) } }, t("保存本地服务绑定"));
  };
  return (
    <div className="gw-agent-picks">
      <span>{t("给这些 Agent 用")}</span>
      {agents.map((agent) => {
        const on = !(payload?.gateway.bindings[agent.agent]?.poolExclude ?? []).includes(entry.id);
        return (
          <button
            aria-pressed={on}
            data-on={on}
            disabled={busy !== null}
            key={agent.agent}
            onClick={() => toggle(agent.agent, !on)}
            type="button"
          >
            <AgentIcon agent={agent.agent} className="gw-agent-pick-icon" />
            {agent.name}
            {on ? <Check className="h-3.5 w-3.5" /> : null}
          </button>
        );
      })}
    </div>
  );
}

/** 「添加供应商」目录：三列微卡片网格、分类胶囊筛选、顶部一键自定义配置；按所在 Agent 页独立归属。 */
function ProviderCatalog({
  payload,
  busy,
  run,
  notify: _notify,
  onClose,
  onPreset,
  onCustom,
  onLogin,
  onPasteAuthJson,
  agentPicks,
  skipAgents,
  owner,
  scope,
  directOnly = false,
}: {
  payload: GatewayPayload | null;
  busy: string | null;
  run: Run;
  notify: Notify;
  onClose: () => void;
  onPreset: (preset: GatewayPreset) => void;
  onCustom: (client?: ReturnType<typeof modelClientSearch>) => void;
  onLogin: (kind: AccountKind) => void;
  onPasteAuthJson?: () => void;
  agentPicks: ReactNode;
  skipAgents: GatewayAgentId[];
  /** 同 ProviderAdder 的 `owner`。 */
  owner?: "claude";
  /** 所在 Agent 页：独立模式下隐藏顶部重复的「导入…」与底部全局 Agent 勾选。 */
  scope?: "codex" | "claude" | "claude-desktop";
  /** 直连模式下不显示只能经本地服务代登录的订阅账号。 */
  directOnly?: boolean;
}) {
  const [query, setQuery] = useState("");
  const [category, setCategory] = useState<string>("all");
  const [importing, setImporting] = useState(false);
  const sponsors = useSponsorPresets();
  const presets = useMemo(() => gatewayPresets(sponsors), [sponsors]);
  const needle = query.trim().toLowerCase();
  const presetItems = (section: PresetSection): CatalogItem[] => presets
    .filter((preset) => preset.section === section)
    .map((preset) => ({
      key: preset.key,
      name: preset.name,
      sub: presetHost(preset.baseUrl),
      search: preset.baseUrl,
      added: presetAdded(payload, preset),
      onClick: () => onPreset(preset),
    }));
  const loggedIn = (kind: AccountKind) => Boolean(payload?.pool.some((entry) => entry.account === kind));
  // 直连模式下保留支持官方直连的 ChatGPT 订阅账号，只隐藏必须经本地服务代登录的订阅（#3475）。
  const subscriptions: CatalogItem[] = (
    [
      { kind: "chatgpt", name: "ChatGPT", sub: t("官方订阅"), supportsDirect: true },
      { kind: "chatgpt-api", name: "ChatGPT API", sub: t("官方账号"), supportsDirect: false },
      { kind: "copilot", name: "GitHub Copilot", sub: t("官方订阅"), supportsDirect: false },
      { kind: "grok", name: "SuperGrok", sub: t("官方订阅"), supportsDirect: false },
    ] as Array<{ kind: AccountKind; name: string; sub: string; supportsDirect: boolean }>
  )
    .filter((item) => !directOnly || item.supportsDirect)
    .map((item) => ({
      key: `login:${item.kind}`,
      name: item.name,
      sub: item.sub,
      added: loggedIn(item.kind),
      onClick: () => onLogin(item.kind),
    }));
  // 与 ChatGPT 官方订阅一致：Codex 直连模式也保留 auth.json 导入（导入后可直接直连或在「Codex 登录身份」切换）；
  // Claude Code 直连模式不展示 ChatGPT auth.json（#3936）。
  const allowPasteAuthJson = Boolean(onPasteAuthJson) && (!directOnly || scope !== "claude");
  if (allowPasteAuthJson) {
    subscriptions.push({
      key: "login:paste-auth-json",
      name: "ChatGPT auth.json",
      sub: t("粘贴 auth.json / Token"),
      search: t("粘贴导入"),
      added: false,
      onClick: onPasteAuthJson!,
    });
  }
  // 私有接口订阅（Cursor、Kiro、Zed 等）单独一节标成实验：冒用官方客户端身份，随时可能失效，不再新增。
  // Antigravity 经官方命令行工具 agy 使用，和官方订阅放在一起。
  const subscriptionItem = (item: SubscriptionView, sub: string): CatalogItem => {
    const kind: AccountKind = `sub:${item.id}`;
    return { key: `login:${kind}`, name: item.name, sub, added: loggedIn(kind), onClick: () => onLogin(kind) };
  };
  const privateSubscriptions = directOnly ? [] : payload?.subscriptions ?? [];
  subscriptions.push(...privateSubscriptions.filter((item) => item.id === "antigravity").map((item) => subscriptionItem(item, t("官方 agy 命令行"))));
  const experimentalSubscriptions = privateSubscriptions.filter((item) => item.id !== "antigravity").map((item) => subscriptionItem(item, t("实验订阅")));
  const allSections: Array<{ key: string; tabLabel: string; title: string; hint: string; items: CatalogItem[] }> = [
    { key: "sponsor", tabLabel: t("赞助商"), title: t("赞助商"), hint: t("支持 Codex++ 的服务商"), items: presetItems("sponsor") },
    { key: "subscription", tabLabel: t("订阅登录"), title: t("订阅"), hint: t("登录即可，无需密钥；与 Codex 自己的登录互不影响"), items: subscriptions },
    { key: "vendor", tabLabel: t("模型厂商"), title: t("模型厂商"), hint: t("模型厂商的 API"), items: presetItems("vendor") },
    { key: "relay", tabLabel: t("中转"), title: t("中转"), hint: t("一个密钥用多家模型"), items: presetItems("relay") },
    { key: "local", tabLabel: t("本机"), title: t("本机"), hint: t("本机运行的模型服务"), items: presetItems("local") },
    { key: "experimental", tabLabel: t("实验订阅"), title: t("实验订阅"), hint: t("冒用官方客户端身份调用未公开的接口，可能随时失效，也有账号被限制的风险；不再新增"), items: experimentalSubscriptions },
  ].map((section) => ({
    ...section,
    items: section.items.filter((item) => matchesManagementQuery([
      section.tabLabel, section.title, item.name, item.sub ?? "", item.search ?? "", item.added ? t("已添加") : "",
    ], needle)),
  })).filter((section) => section.items.length);

  // 有搜索词时跨全部分类匹配，不锁死在某个分页里。
  const activeCategory = needle || !allSections.some((section) => section.key === category) ? "all" : category;
  const client = modelClientSearch(needle);
  const visibleSections = activeCategory === "all" ? allSections : allSections.filter((section) => section.key === activeCategory);
  const scopeLabel = scope === "codex" ? "Codex" : scope === "claude" ? "Claude Code" : scope === "claude-desktop" ? "Claude Desktop" : null;

  // Esc 栈：从这里打开的「导入…」在上面一层，Esc 先关导入，不会把整个添加流程关掉。
  const titleId = useId();
  const { backdropProps, dialogProps } = useModalShell<HTMLDivElement>({ onClose, labelledBy: titleId });
  const searchInput = useRef<HTMLInputElement>(null);
  const clearQuery = () => {
    setQuery("");
    searchInput.current?.focus({ preventScroll: true });
  };
  useEscapeLayer(Boolean(query), clearQuery);

  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <div {...dialogProps} className="gw-modal gw-catalog-modal">
        <header className="gw-catalog-head">
          <div className="gw-catalog-title-row">
            <strong id={titleId}>{t("添加供应商")}</strong>
            {scopeLabel ? <span className="gw-catalog-scope">{scopeLabel}</span> : null}
          </div>
          <div className="gw-catalog-head-actions">
            {!scope ? <button className="gw-text-button" onClick={() => setImporting(true)} type="button">{t("导入…")}</button> : null}
            <button aria-label={t("关闭")} className="gw-icon-button" onClick={onClose} type="button"><X className="h-4 w-4" /></button>
          </div>
        </header>
        <div className="gw-catalog-toolbar">
          <div className="gw-sheet-search gw-catalog-search">
            <Search className="h-4 w-4" />
            <input aria-label={t("查找供应商…")} autoFocus data-autofocus ref={searchInput} onChange={(event) => setQuery(event.currentTarget.value)} placeholder={t("查找供应商…")} value={query} />
            {query ? <button aria-label={t("清除搜索")} className="gw-icon-button" onClick={clearQuery} type="button"><X className="h-4 w-4" /></button> : null}
          </div>
          <button className="gw-catalog-custom-btn" disabled={busy !== null} onClick={() => onCustom(client)} type="button">
            <Plus className="h-3.5 w-3.5" />
            <span>{t("自定义配置")}</span>
          </button>
        </div>
        {allSections.length > 1 ? (
          <div className="gw-catalog-tabs" role="tablist" aria-label={t("供应商分类")} onKeyDown={onTabListKeyDown}>
            <button
              aria-selected={activeCategory === "all"}
              className="gw-catalog-tab"
              data-active={activeCategory === "all"}
              onClick={() => { setQuery(""); setCategory("all"); }}
              role="tab"
              tabIndex={activeCategory === "all" ? 0 : -1}
              type="button"
            >
              {t("全部")}
            </button>
            {allSections.map((section) => (
              <button
                aria-selected={activeCategory === section.key}
                className="gw-catalog-tab"
                data-active={activeCategory === section.key}
                key={section.key}
                onClick={() => { setQuery(""); setCategory(section.key); }}
                role="tab"
                tabIndex={activeCategory === section.key ? 0 : -1}
                type="button"
              >
                {section.tabLabel}
              </button>
            ))}
          </div>
        ) : null}
        <div className="gw-modal-body gw-catalog">
          {visibleSections.map((section) => (
            <section className="gw-catalog-section" key={section.key}>
              <h4>{section.title} <span>{section.hint}</span></h4>
              <div className="gw-catalog-grid">
                {section.items.map((item) => (
                  <button className="gw-catalog-item" disabled={busy !== null} key={item.key} onClick={item.onClick} type="button">
                    <span className="gw-catalog-icon">{item.icon ?? <Avatar name={item.name} size="sm" />}</span>
                    <span className="gw-catalog-copy">
                      <span className="gw-catalog-name">
                        <strong>{maskAccountName(item.name)}</strong>
                        {item.added ? <span className="gw-catalog-added">{t("已添加")}</span> : null}
                      </span>
                      {item.sub ? <small>{item.sub}</small> : null}
                    </span>
                  </button>
                ))}
              </div>
            </section>
          ))}
          {visibleSections.length === 0 ? (
            <div className="gw-empty">
              {client ? <>
                <p>{tf("网关不能转发 {0} 的内置积分。可在「Agent 协作」中启用官方 CLI，直接委派任务。", [client])}</p>
                <p>{t("若你有允许外部调用的独立 API，可用同一供应商接入多个 Agent。费用按 API 服务商的规则结算。")}</p>
              </> : <p>{t("没有匹配的供应商")}</p>}
              {client ? (
                <button className="gw-catalog-custom-btn" disabled={busy !== null} onClick={() => onCustom(client)} type="button">
                  <Plus className="h-3.5 w-3.5" />
                  <span>{t("接入独立 API")}</span>
                </button>
              ) : <button className="gw-text-button" onClick={clearQuery} type="button">{t("清除搜索")}</button>}
            </div>
          ) : null}
        </div>
        {agentPicks ? <footer className="gw-catalog-foot">{agentPicks}</footer> : null}
      </div>
      {importing ? (
        <ImportDialog
          agentPicks={agentPicks}
          busy={busy}
          onClose={() => setImporting(false)}
          onLogin={() => { setImporting(false); onLogin("chatgpt"); }}
          owner={owner}
          payload={payload}
          run={run}
          skipAgents={skipAgents}
        />
      ) : null}
    </div>,
    document.body,
  );
}

/**
 * 导入：把直连模式里 Codex、Claude Code、Grok 的供应商复制一份进网关（之后两边互不影响），或用 OpenCode 里保存的 Key。
 * 多选，默认勾上还没导入的，一次导完；聚合供应商搬成「成员进池 + 同名模型组」；官方登录账号不能复制，直接去登录。
 */
function ImportDialog({
  payload,
  busy,
  run,
  onClose,
  onLogin,
  skipAgents,
  agentPicks,
  owner,
}: {
  payload: GatewayPayload | null;
  busy: string | null;
  run: Run;
  onClose: () => void;
  onLogin: () => void;
  skipAgents: GatewayAgentId[];
  agentPicks?: ReactNode;
  /** 同 ProviderAdder 的 `owner`。 */
  owner?: "claude";
}) {
  const titleId = useId();
  const { backdropProps, dialogProps } = useModalShell<HTMLDivElement>({ onClose, labelledBy: titleId });
  const candidates = importCandidates(payload);
  const keyOf = (item: ImportCandidate) => `${item.source}:${item.id}`;
  // 默认勾上还没导入的。Magpie 的两种导入方式（当作一个上游 / 复制它的供应商）二选一：默认是当作上游，勾了一种会取消另一种。
  const pendingKeys = () => new Set(pendingImports(payload).map(keyOf));
  const [picked, setPicked] = useState<Set<string>>(pendingKeys);
  const toggle = (item: ImportCandidate) => setPicked(togglePoolPick(picked, item, candidates));
  const chosen = candidates.filter((item) => picked.has(keyOf(item)));
  const submit = async () => {
    const items = chosen.map((item) => ({ source: item.source, id: item.id }));
    if (await run("import:batch", "import_gateway_providers", { items, skipAgents, ...(owner ? { owner } : {}) }, t("导入供应商"))) onClose();
  };
  const codexEntry = (id: string) => payload?.codexProviders.find((entry) => entry.id === id);
  const aggregate = (id: string) => payload?.codexAggregates?.find((item) => item.id === id);
  const subOf = (item: ImportCandidate) => {
    switch (item.source) {
      case "codex": {
        const entry = codexEntry(item.id);
        return entry ? `${protocolLabel(entry.protocol)} · ${presetHost(entry.baseUrl)}` : "";
      }
      case "aggregate": {
        const info = aggregate(item.id);
        return info ? tf("{0} 个成员 · {1} · {2}，成员一起导入", [info.members, t(groupModeLabel(info.mode)), t(groupStickyLabel(info.sticky))]) : "";
      }
      case "claude":
        return t("Anthropic 协议，原样转发");
      case "ccswitch":
        return t("CC Switch 里的 Claude 供应商，复制一份进本地服务");
      case "claudemom":
        return t("ClaudeMom 的上游，Anthropic 协议");
      case "magpie":
        // `@gateway` 不是复制某一家，而是把 Magpie 本身当作一个上游（指向它的本地网关）。
        return item.id === MAGPIE_UPSTREAM_ID
          ? t("把 Magpie 当作一个上游：请求经 Magpie 转发，用它里面的账号和路由，Magpie 要开着；和下面的复制二选一")
          : t("Magpie 的供应商，复制一份进本地服务，模型导入后自动获取；和上面的当作上游二选一");
      case "grok":
        return t("Grok 页里配置的供应商");
      default:
        return t("opencode auth login 保存的 Key，按模型自动选协议");
    }
  };
  const sections: Array<{ key: ImportSource; title: string }> = [
    { key: "codex", title: t("Codex 的供应商") },
    { key: "aggregate", title: t("模型组（来自 Codex 的聚合供应商）") },
    { key: "claude", title: t("Claude Code 的供应商") },
    { key: "ccswitch", title: t("CC Switch 里的 Claude 供应商") },
    { key: "claudemom", title: t("ClaudeMom 的上游") },
    { key: "magpie", title: t("Magpie 的供应商") },
    { key: "grok", title: t("Grok 的供应商") },
    { key: "opencode", title: t("OpenCode 里保存的 Key") },
  ];
  const official = payload?.codexOfficial ?? [];
  const chatgptLoggedIn = Boolean(payload?.pool.some((entry) => entry.account === "chatgpt"));
  // 「全选未导入的」就是默认会导的那些：Magpie 只含「当作上游」那一条（它和复制二选一）。
  const pending = pendingImports(payload);
  const allPicked = pending.length > 0 && pending.every((item) => picked.has(keyOf(item)));
  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <div {...dialogProps} className="gw-modal gw-import-modal">
        <header>
          <strong id={titleId}>{t("从直连模式导入")}</strong>
          {pending.length ? (
            <button className="gw-text-button" onClick={() => setPicked(allPicked ? new Set() : pendingKeys())} type="button">
              {allPicked ? t("全不选") : t("全选未导入的")}
            </button>
          ) : null}
          <button aria-label={t("关闭")} className="gw-icon-button" onClick={onClose} type="button"><X className="h-4 w-4" /></button>
        </header>
        <div className="gw-modal-body">
          <p className="gw-muted gw-import-note">{t("复制一份进本地服务，之后两边各改各的，互不影响。")}</p>
          {sections.map((section) => {
            const items = candidates.filter((item) => item.source === section.key);
            if (!items.length) return null;
            return (
              <section key={section.key}>
                <h4 className="gw-import-title">{section.title}</h4>
                {items.map((item) => {
                  const key = keyOf(item);
                  const on = picked.has(key);
                  return (
                    <button aria-pressed={on} className="gw-import-item" data-on={on} disabled={busy !== null} key={key} onClick={() => toggle(item)} type="button">
                      <span className="gw-import-check">{on ? <Check className="h-3.5 w-3.5" /> : null}</span>
                      <Avatar name={item.name} size="sm" />
                      <span>
                        <strong>{maskAccountName(item.name)}</strong>
                        <small>{subOf(item)}</small>
                      </span>
                      {item.imported ? <em className="gw-import-badge">{t("已在池里")}</em> : null}
                    </button>
                  );
                })}
              </section>
            );
          })}
          {official.length ? (
            <section>
              <h4 className="gw-import-title">{t("官方登录账号")}</h4>
              {official.map((item) => (
                <div className="gw-import-item gw-import-login" key={item.id}>
                  <span className="gw-import-check" />
                  <Avatar name={item.name} size="sm" />
                  <span>
                    <strong>{maskAccountName(item.name)}</strong>
                    <small>{t("不能复制：两边共用登录会互相把对方刷失效，需要在本地服务里单独登录一次")}</small>
                  </span>
                  {chatgptLoggedIn ? (
                    <em className="gw-import-badge">{t("本地服务已登录 ChatGPT")}</em>
                  ) : (
                    <button className="gw-text-button strong" disabled={busy !== null} onClick={onLogin} type="button">{t("去登录")}</button>
                  )}
                </div>
              ))}
            </section>
          ) : null}
          {candidates.length === 0 && official.length === 0 ? <p className="gw-muted gw-import-empty">{t("直连模式里没有可导入的供应商")}</p> : null}
        </div>
        <footer className="gw-import-foot">
          {agentPicks}
          <button className="cx-primary" disabled={busy !== null || chosen.length === 0} onClick={() => void submit()} type="button">
            {busy === "import:batch" ? t("导入中…") : tf("导入 {0} 个", [chosen.length])}
          </button>
        </footer>
      </div>
    </div>,
    document.body,
  );
}

/** Copilot 设备码登录：显示验证码，等你在 GitHub 页面里输入并授权。关掉弹窗（含 Esc）就是取消登录。 */
function DeviceCodeDialog({ code, notify, onCancel }: { code: DeviceCode; notify: Notify; onCancel: () => void }) {
  // 点遮罩不关（关掉就是取消登录，误点代价大）；Esc、关闭键照常取消。
  const titleId = useId();
  const { dialogProps } = useModalShell<HTMLDivElement>({ onClose: onCancel, labelledBy: titleId, dismissOnBackdrop: false });
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(code.userCode);
      await notify(t("已复制"), code.userCode, "ok");
    } catch (error) {
      await notify(t("复制失败"), String(error), "failed");
    }
  };
  return createPortal(
    <div className="gw-modal-backdrop gw-portal">
      <div {...dialogProps} className="gw-modal gw-device-modal">
        <header>
          <strong id={titleId}>{code.title ?? t("登录 GitHub Copilot")}</strong>
          <button aria-label={t("取消登录")} className="gw-icon-button" onClick={onCancel} title={t("取消登录")} type="button"><X className="h-4 w-4" /></button>
        </header>
        <div className="gw-modal-body">
          <p className="gw-muted">{tf("已在浏览器打开 {0}，输入下面的验证码并授权。授权完成后这里会自动继续。", [code.verificationUri])}</p>
          <button className="gw-device-code" onClick={() => void copy()} title={t("复制验证码")} type="button">
            <span>{code.userCode}</span>
            <Copy className="h-4 w-4" />
          </button>
          <p className="gw-muted">{code.hint ?? tf("验证码 {0} 分钟内有效。需要这个 GitHub 账号有 Copilot 订阅。", [Math.round(code.expiresIn / 60)])}</p>
        </div>
        <footer>
          <span className="gw-error" />
          <button className="cx-secondary" onClick={onCancel} type="button">{t("取消登录")}</button>
        </footer>
      </div>
    </div>,
    document.body,
  );
}

/** 通过粘贴或选择本地 JSON 文件导入已有 ChatGPT 订阅凭据（#2757、#1478、#3936）。 */
export function PasteAuthJsonDialog({
  busy,
  value,
  onChange,
  onClose,
  onSubmit,
}: {
  busy: string | null;
  value: string;
  onChange: (value: string) => void;
  onClose: () => void;
  onSubmit: () => void;
}) {
  const titleId = useId();
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const readSequence = useRef(0);
  const [reading, setReading] = useState(false);
  const [fileError, setFileError] = useState("");
  const valid = useMemo(() => authJsonLooksLikeChatGptSubscription(value, true), [value]);
  const canSubmit = busy === null && !reading && !fileError && valid;
  useEffect(() => () => { readSequence.current += 1; }, []);
  const { backdropProps, dialogProps } = useModalShell<HTMLDivElement>({ onClose, labelledBy: titleId });
  const handleFileChange = async (file: File | undefined) => {
    if (!file) return;
    const request = ++readSequence.current;
    onChange("");
    setFileError("");
    if (file.size > 1024 * 1024) {
      setReading(false);
      setFileError(t("文件超过 1 MB，请选择单个 auth.json 凭据文件。"));
      return;
    }
    setReading(true);
    try {
      const content = await file.text();
      if (request === readSequence.current) onChange(content);
    } catch (error) {
      if (request === readSequence.current) setFileError(tf("读取文件失败：{0}", [String(error)]));
    } finally {
      if (request === readSequence.current) setReading(false);
    }
  };
  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <div {...dialogProps} className="gw-modal" style={{ maxWidth: 520 }}>
        <header className="pf-head">
          <div>
            <strong id={titleId}>{t("粘贴 auth.json 导入 ChatGPT 账号")}</strong>
            <small>{t("支持标准 auth.json 或顶层含 access_token / refresh_token / id_token / account_id 的 JSON")}</small>
          </div>
          <button aria-label={t("关闭")} className="gw-icon-button" onClick={onClose} type="button"><X className="h-4 w-4" /></button>
        </header>
        <div className="pf-body" style={{ display: "grid", gap: 10 }}>
          <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 8, flexWrap: "wrap" }}>
            <p className="pf-note" style={{ margin: 0, flex: "1 1 240px" }}>
              {t("提示：不要与另一处同时使用同一份 refresh_token 刷新，否则其中一边可能失效。")}
            </p>
            <input
              ref={fileInputRef}
              accept=".json,application/json"
              hidden
              onChange={(event) => {
                const file = event.currentTarget.files?.[0];
                event.currentTarget.value = "";
                void handleFileChange(file);
              }}
              type="file"
            />
            <button
              className="cx-secondary"
              disabled={busy !== null}
              onClick={() => fileInputRef.current?.click()}
              type="button"
            >
              {reading ? t("正在读取…") : t("从文件读取…")}
            </button>
          </div>
          {fileError ? <p className="gw-error" role="alert" style={{ margin: 0 }}>{fileError}</p> : null}
          {!reading && !fileError && value.trim() && !valid ? (
            <p className="gw-error" role="alert" style={{ margin: 0 }}>{t("支持完整 auth.json 或含 access_token / refresh_token 的 JSON")}</p>
          ) : null}
          <textarea
            disabled={busy !== null}
            rows={8}
            className="pf-mono"
            style={{ width: "100%", padding: 10, borderRadius: 8, border: "1px solid var(--border, #d4d4d8)", background: "var(--surface, transparent)", fontSize: 12 }}
            placeholder={'{\n  "auth_mode": "chatgpt",\n  "tokens": {\n    "access_token": "...",\n    "refresh_token": "...",\n    "id_token": "..."\n  }\n}'}
            spellCheck={false}
            value={value}
            onChange={(event) => {
              readSequence.current += 1;
              setReading(false);
              if (fileError) setFileError("");
              onChange(event.currentTarget.value);
            }}
          />
        </div>
        <footer className="pf-foot">
          <button className="cx-secondary" onClick={onClose} type="button">{t("取消")}</button>
          <button className="cx-primary" disabled={!canSubmit} onClick={() => { if (canSubmit) onSubmit(); }} type="button">
            {busy === "add:paste-auth" ? t("导入中…") : t("导入账号")}
          </button>
        </footer>
      </div>
    </div>,
    document.body,
  );
}

function SubscriptionLoginDialog({
  item,
  onCancel,
  onStart,
}: {
  item: SubscriptionView;
  onCancel: () => void;
  onStart: (method: SubscriptionLoginMethod, input: string) => void;
}) {
  const [method, setMethod] = useState<SubscriptionLoginMethod>(item.methods[0] ?? "browser");
  const [input, setInput] = useState("");
  const ready = method !== "paste" || input.trim().length > 0;
  const titleId = useId();
  // 粘贴了 token / Cookie 再误点遮罩或 Esc：先确认，不丢。
  const { backdropProps, dialogProps, requestClose } = useModalShell<HTMLDivElement>({ onClose: onCancel, dirty: input.trim() !== "", labelledBy: titleId });
  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <div {...dialogProps} className="gw-modal gw-device-modal">
        <header>
          <strong id={titleId}>{tf("登录 {0}", [item.name])}</strong>
          <button aria-label={t("关闭")} className="gw-icon-button" onClick={() => void requestClose()} type="button"><X className="h-4 w-4" /></button>
        </header>
        <div className="gw-modal-body">
          {item.note ? <p className="gw-muted">{t(item.note)}</p> : null}
          <p className="gw-muted">{t("通过模拟官方客户端调用未公开的接口，可能随时失效，也有账号被限制的风险。")}</p>
          {item.methods.length > 1 ? (
            <div className="gw-chip-row" role="radiogroup">
              {item.methods.map((value) => (
                <label className="gw-inline-field gw-inline-check" key={value}>
                  <input checked={method === value} name="sub-login-method" onChange={() => setMethod(value)} type="radio" />
                  <span>{t(LOGIN_METHOD_LABELS[value])}</span>
                </label>
              ))}
            </div>
          ) : null}
          {method === "paste" ? (
            <textarea autoFocus className="gw-textarea" data-autofocus onChange={(event) => setInput(event.currentTarget.value)} placeholder={t("粘贴 token、Cookie 或导出的登录文件内容")} rows={4} value={input} />
          ) : null}
        </div>
        <footer>
          <span className="gw-error" />
          <button className="cx-secondary" onClick={() => void requestClose()} type="button">{t("取消")}</button>
          <button className="cx-primary" disabled={!ready} onClick={() => onStart(method, input.trim())} type="button">{t("开始登录")}</button>
        </footer>
      </div>
    </div>,
    document.body,
  );
}

/** 浏览器登录进行中的提示条：不挡操作（固定在窗口底部），可随时取消。 */
function LoginPendingBar({ label, onCancel }: { label: string; onCancel: () => void }) {
  const [copied, setCopied] = useState<"idle" | "copied" | "failed">("idle");
  // 复制登录链接（#2823）：想用无痕窗口或别的浏览器登录时，不用抢在默认浏览器打开的瞬间去地址栏复制。
  const copyLink = async () => {
    try {
      const result = await invoke<{ status: string; url?: string | null }>("gateway_login_url");
      if (!result.url) throw new Error("no url");
      await navigator.clipboard.writeText(result.url);
      setCopied("copied");
    } catch {
      setCopied("failed");
    }
  };
  return createPortal(
    <div aria-live="polite" className="gw-portal gw-login-pending" role="status">
      <RefreshCw aria-hidden="true" className="h-3.5 w-3.5 animate-spin" />
      <span>{tf("正在等待 {0} 登录，在浏览器里完成后会自动继续", [label])}</span>
      <button className="gw-text-button" onClick={() => void copyLink()} title={t("复制后可以在无痕窗口或其他浏览器里打开")} type="button">
        {copied === "copied" ? t("已复制") : copied === "failed" ? t("复制失败") : t("复制登录链接")}
      </button>
      <button className="gw-text-button strong" onClick={onCancel} type="button">{t("取消登录")}</button>
    </div>,
    document.body,
  );
}
