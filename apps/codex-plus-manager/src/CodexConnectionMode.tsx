// Codex「连接与供应商」页的两种连接方式与统一供应商列表：
// - 聚合（多选）：Codex 经 Codex++ 本地服务，打开开关的供应商合在一起，模型都列进 Codex 的模型选择器，不用切换；
// - 直连（单选）：Codex 直接连一家，关掉 Codex++ 也能用（需协议转换的除外），换供应商点「使用」。
// 两种模式共用同一份列表、同一套行样式与菜单；当前模式不支持的条目默认折叠收在列表下方一行，不丢失也不干扰选择。
import { lazy, Suspense, useEffect, useMemo, useState } from "react";
import { localProxyReasons } from "./relay-local-proxy";
import { Cable, ChevronRight, Layers3, Loader2, Waypoints } from "lucide-react";
import { Avatar, MemberStatusLabel, Switch, type Notify, type Run } from "./gateway-ui";
import { AppSelect } from "./AppSelect";
import { ProviderBillingRefresh, ProviderRowReadings, providerResetVoucher, providerRowSubtitle } from "./ProviderRowReadings";
import { GraceBadge, SubscriptionName } from "./SubscriptionExpiry";
import {
  bindingFromDraft,
  draftFromBinding,
  groupModeLabel,
  groupModelId,
  maskAccountName,
  memberStatus,
  nativeModelOptions,
  nativeModelTarget,
  payloadForAgent,
  providerEnabled,
  validateDraft,
  type GatewayPayload,
  type GatewayPoolEntry,
  type NativeModelTarget,
  groupsForAgent,
} from "./gateway-model";
import { Menu, MenuItem, MenuSeparator } from "./ManagementPages";
import { OwnerBadge } from "./ProviderOwner";
import { credentialMenuLabel, hasCredentialSettings } from "./ProviderCredentials";
import { CxBadge, CxBanner, CxCard, CxEmpty, CxLoading, CxRow, CxSection } from "./cx-layout";
import { appAlert, appConfirm } from "./app-dialog";
import { showProviderFiles } from "./ProviderFilesField";
import { canSharePoolProvider, copyProviderImportLink } from "./provider-import-link";
import { confirmRemovePoolProviderMessage, confirmRemoveRelayProfile, gatewayProviderDeleteImpact, multiLaunchSupported, relayProfileConfigBrief, relayProfileModeLabel } from "./app-shared";
import { duplicateRelayProfile, isAggregateRelayProfile } from "./relay-profile-editing";
import type { Actions, BackendSettings, RelayProfile } from "./app-types";
import { buildCodexUnifiedProviders, codexItemSupportsAggregate, codexItemSupportsDirect, poolProviderOn, type CodexUnifiedProvider } from "./codex-unified-providers";
import { reorderProviderSlots } from "./provider-pool-layout";
import { subscriptionResetPreview } from "./subscription-reset-order";
import { SortableRows, type SortableRowProps } from "./SortableRows";
import { invoke } from "@tauri-apps/api/core";
import { t, tf } from "@/i18n";

export type CodexConnectionMode = "aggregate" | "direct";

// 默认模型下拉在 GatewayAgents 里，那是按需加载的大模块：这里也按需引入，不把它打回主包。
const AgentModelPicker = lazy(() => import("./GatewayAgents").then((module) => ({ default: module.AgentModelPicker })));
// 「账号与分配」弹窗连着账号登录，也在大模块里：点开时才加载。
const ProviderCredentialsHost = lazy(() => import("./ProviderCredentialsHost").then((module) => ({ default: module.ProviderCredentialsHost })));
// 共享供应商的就地编辑与测试弹窗：按需加载，避免拖大主包。
import type { PoolProviderDialogState } from "./CodexPoolEditHost";
const PoolProviderEditHost = lazy(() => import("./CodexPoolEditHost").then((module) => ({ default: module.PoolProviderEditHost })));

// 统一列表的合并规则和 Codex 里的供应商页共用一份（codex-unified-providers.ts，经 42 分片打包给注入页）。
export { buildCodexUnifiedProviders, codexItemSupportsAggregate, codexItemSupportsDirect, type CodexUnifiedProvider };

/** 「聚合 / 直连」两段切换：Codex 页和 Claude 页共用。 */
export function ConnectionModeSwitch({
  label,
  mode,
  connecting,
  canAggregate = true,
  aggregateTitle,
  directTitle,
  onAggregate,
  onDirect,
}: {
  label: string;
  mode: CodexConnectionMode;
  /** 保留可选参数以兼容既有调用方；顶部分段按钮只切换视图，不直接改实际连接方式。 */
  actualMode?: CodexConnectionMode;
  connecting: boolean;
  canAggregate?: boolean;
  aggregateTitle: string;
  directTitle: string;
  onAggregate: () => void;
  onDirect: () => void;
}) {
  const aggregate = mode === "aggregate";
  return (
    <div aria-label={label} className="mg-segmented cx-connection-switch" role="radiogroup">
      <button
        aria-checked={aggregate}
        data-active={aggregate}
        disabled={connecting || aggregate || !canAggregate}
        onClick={onAggregate}
        role="radio"
        title={aggregateTitle}
        type="button"
      >
        {connecting ? <Loader2 className="animate-spin" /> : <Waypoints />}
        {t("聚合")}
      </button>
      <button
        aria-checked={!aggregate}
        data-active={!aggregate}
        disabled={connecting || !aggregate}
        onClick={onDirect}
        role="radio"
        title={directTitle}
        type="button"
      >
        <Cable />
        {t("直连")}
      </button>
    </div>
  );
}

/**
 * 「供应商」分区标题行右侧的连接方式控件：两段切换，聚合时紧跟 Codex 的默认模型下拉。
 */
export function CodexModeControls({
  mode,
  actualMode = mode,
  connecting,
  canSwitch,
  onAggregate,
  onDirect,
  payload,
  hiddenProviders,
  busy,
  run,
  notify,
}: {
  mode: CodexConnectionMode;
  actualMode?: CodexConnectionMode;
  connecting: boolean;
  /** 配置切换总开关关着时不能切。 */
  canSwitch: boolean;
  onAggregate: () => void;
  onDirect: () => void;
  payload: GatewayPayload | null;
  /** 列表里隐藏了的供应商（别的 Agent 的）：默认模型下拉也不列它们的模型。 */
  hiddenProviders?: string[];
  busy: string | null;
  run: Run;
  notify: Notify;
}) {
  return (
    <>
      <ConnectionModeSwitch
        actualMode={actualMode}
        aggregateTitle={!canSwitch
          ? t("先在页面底部「更多设置」里打开供应商配置切换")
          : actualMode === "direct"
            ? t("查看聚合供应商列表，确认后点「切换到聚合」即可接入本地服务")
            : t("聚合：Codex 经 Codex++ 本地服务，下面打开的供应商合在一起，模型都列进 Codex 的模型选择器，不用切换；需要 Codex++ 在后台运行")}
        canAggregate={canSwitch}
        connecting={connecting}
        directTitle={actualMode === "aggregate"
          ? t("查看直连供应商列表，点任一家「使用」即可直接切换过去")
          : t("直连：Codex 直接连一家供应商，关掉 Codex++ 也能用（需协议转换的除外）；换供应商点「使用」")}
        label={t("Codex 的连接方式")}
        mode={mode}
        onAggregate={onAggregate}
        onDirect={onDirect}
      />
      {mode === "aggregate" && actualMode === "aggregate" ? (
        <Suspense fallback={null}>
          <AgentModelPicker agentId="codex" busy={busy} hiddenProviders={hiddenProviders} notify={notify} payload={payload} run={run} />
        </Suspense>
      ) : null}
    </>
  );
}

/**
 * Codex 统一供应商列表：直连和聚合共用同一份列表与行样式，只切换右侧控件（聚合 = 多选开关，直连 = 单选使用）；
 * 当前模式不支持的条目默认折叠收在列表下方一行，点开仍可查看、编辑和删除。
 */
export function CodexProviderList({
  mode,
  takenOverByGateway,
  switching,
  payload,
  entries,
  profiles,
  activeOfficialDirect,
  activeNativeAccountRef,
  activeOfficialExternalId,
  busy,
  run,
  notify,
  form,
  actions,
  onFormChange,
  onEditLinked,
  onSwitchProfile,
  onConnectGateway,
  onDisconnectGateway,
  onSwitchChatgptDirect,
  onAdd,
  onShowOtherAgents,
}: {
  mode: CodexConnectionMode;
  /** Codex 当前实际是否处于聚合接入状态（直连视图预览时为 true，不把直连项标成「使用中」）。 */
  takenOverByGateway: boolean;
  switching: boolean;
  payload: GatewayPayload | null;
  /** 共享供应商（按「显示其他 Agent 的供应商」筛过）。 */
  entries: GatewayPoolEntry[];
  /** Codex 直连供应商（不含托管的本地服务占位条目）。 */
  profiles: RelayProfile[];
  /** 当前正以纯官方登录直连（非聚合、非混合 API）。 */
  activeOfficialDirect: boolean;
  /** 当前选作 Codex 登录身份的 ChatGPT 账号 id（没有或为本地账号时为 null）。 */
  activeNativeAccountRef: string | null;
  /** 当纯官方直连正在使用非池内外部登录时，保留该 OpenAI Official 条目可见。 */
  activeOfficialExternalId: string | null;
  busy: string | null;
  run: Run;
  notify: Notify;
  form: BackendSettings;
  actions: Actions;
  onFormChange: (next: BackendSettings) => Promise<unknown> | void;
  /** 打开 Codex 直连供应商编辑页。 */
  onEditLinked: (relayId: string) => boolean;
  onConnectGateway?: () => void;
  onDisconnectGateway?: () => void;
  /** 直连模式下选择使用某家直连供应商。 */
  onSwitchProfile: (profileId: string) => void;
  /** 直连模式下选择使用某个 ChatGPT 账号（写入登录态 + 切到官方直连）。 */
  onSwitchChatgptDirect?: (accountRef: string, accountName: string, accountRevision?: string) => void;
  onAdd: () => void;
  /** 空态里一键恢复显示其他 Agent 的供应商。 */
  onShowOtherAgents?: () => void;
}) {
  // 「账号与分配」：打开的是哪一家；打开过就一直挂着，关掉后登录提示照样在。
  const [credentialsId, setCredentialsId] = useState<string | null>(null);
  const [credentialsUsed, setCredentialsUsed] = useState(false);
  const [reloginId, setReloginId] = useState<string | null>(null);
  // 共享供应商的就地编辑 / 同步 / 价格 / 代理 / 限速 / 测试弹窗。
  const [poolDialog, setPoolDialog] = useState<PoolProviderDialogState | null>(null);
  const [editHostUsed, setEditHostUsed] = useState(false);
  // 底部「仅支持另一模式」的折叠状态。
  const [foldedOpen, setFoldedOpen] = useState(false);
  const [inactiveOpen, setInactiveOpen] = useState(false);
  const [legacyProxyIds, setLegacyProxyIds] = useState<Set<string>>(new Set());
  const legacyIds = JSON.stringify(mode === "direct" ? profiles.map(p => p.id) : []);
  useEffect(() => {
    if (legacyIds === "[]") return;
    let active = true;
    void invoke<{ proxies?: Record<string, { configured: boolean }> }>("load_relay_proxies", { profileIds: JSON.parse(legacyIds) })
      .then(reply => {
        if (active) setLegacyProxyIds(new Set(Object.entries(reply.proxies ?? {}).filter(([, p]) => p.configured).map(([id]) => id)));
      }).catch(() => { if (active) setLegacyProxyIds(new Set()); });
    return () => { active = false; };
  }, [legacyIds]);

  const unified = useMemo(
    () => buildCodexUnifiedProviders(profiles, entries, { activeOfficialExternalId }),
    [profiles, entries, activeOfficialExternalId],
  );
  const exclude = payload?.gateway.bindings?.codex?.poolExclude ?? [];
  const resetPriority = payload?.gateway.bindings?.codex?.subscriptionResetPriority === true;
  const showResetPriority = mode === "aggregate" && Boolean(payload) && (resetPriority
    || entries.filter((entry) => entry.account === "chatgpt" && poolProviderOn(entry, exclude)).length > 1);
  const showOfficialSubscriptionGuidance = activeOfficialDirect || entries.some((entry) => entry.account === "chatgpt");
  const [quotaTick, setQuotaTick] = useState(0);
  useEffect(() => {
    if (!showResetPriority || !resetPriority) return;
    const timer = setInterval(() => setQuotaTick((value) => value + 1), 5_000);
    return () => clearInterval(timer);
  }, [showResetPriority, resetPriority]);
  const resetPreview = useMemo(
    () => showResetPriority && payload ? subscriptionResetPreview(payload, Date.now()) : null,
    [showResetPriority, payload, quotaTick],
  );
  const supportedItems = useMemo(
    () => unified.filter((item) => (mode === "aggregate" ? codexItemSupportsAggregate(item) : codexItemSupportsDirect(item))),
    [unified, mode],
  );
  const isGloballyDisabled = (item: CodexUnifiedProvider) => Boolean(item.poolEntry && !providerEnabled(item.poolEntry));
  const inactiveItems = useMemo(
    () => supportedItems.filter((item) => isGloballyDisabled(item)),
    [supportedItems],
  );
  // 列表顺序就是拖动排出来的顺序（聚合即本地服务尝试的顺序）。全局停用项独立折叠，避免混入启用项排序。
  const primaryItems = useMemo(() => {
    const items = supportedItems.filter((item) => !isGloballyDisabled(item));
    if (mode !== "aggregate") return items;
    // 聚合按共享供应商的顺序列：本地服务按这个顺序选供应商，自动组也按它依次尝试。
    const poolOrder = new Map((payload?.pool ?? []).map((entry, index) => [entry.id, index]));
    const rank = (item: CodexUnifiedProvider) => poolOrder.get(item.poolEntry?.id ?? "") ?? Number.MAX_SAFE_INTEGER;
    return items.map((item, index) => ({ item, index })).sort((a, b) => rank(a.item) - rank(b.item) || a.index - b.index).map(({ item }) => item);
  }, [supportedItems, mode, payload]);
  const foldedItems = useMemo(
    () => unified.filter((item) => (mode === "aggregate" ? !codexItemSupportsAggregate(item) : !codexItemSupportsDirect(item))),
    [unified, mode],
  );

  if (mode === "aggregate" && !payload && !profiles.length) {
    return <CxCard><CxLoading label={t("正在读取供应商…")} /></CxCard>;
  }

  if (!unified.length) {
    if (mode === "aggregate" && (payload?.pool.length ?? 0) > 0) {
      return (
        <CxCard>
          <CxEmpty detail={t("其他 Agent 的供应商已隐藏；可以一键显示，或直接添加新的供应商。")} title={t("这里没有 Codex 自己的供应商")}>
            {onShowOtherAgents ? (
              <button className="cx-secondary" onClick={onShowOtherAgents} type="button">{t("显示其他 Agent 的供应商")}</button>
            ) : null}
            <button className="cx-primary" onClick={onAdd} type="button">{t("添加供应商")}</button>
          </CxEmpty>
        </CxCard>
      );
    }
    return (
      <CxCard>
        <CxEmpty detail={t("加进来的供应商直连和聚合两种模式都能用；Claude 等其它 Agent 也能共用。")} title={t("还没有供应商")}>
          <button className="cx-secondary" onClick={onAdd} type="button">{t("添加供应商")}</button>
        </CxEmpty>
      </CxCard>
    );
  }

  // 拖动排序：聚合调整共享供应商的顺序（只换这几家所在的位置，隐藏的其他 Agent 供应商不动）；
  // 直连调整直连供应商的排列顺序。
  const reorderPool = (keys: string[]) => {
    const byKey = new Map(primaryItems.map((item) => [item.key, item.poolEntry?.id]));
    const ids = keys.map((key) => byKey.get(key)).filter((id): id is string => Boolean(id));
    const all = (payload?.pool ?? []).map((entry) => entry.id);
    const next = reorderProviderSlots(all, ids);
    if (next.join("\n") === all.join("\n")) return;
    return run("reorder", "reorder_gateway_providers", { ids: next }, t("调整顺序"), true);
  };
  const reorderProfiles = (keys: string[]) => {
    const ids = keys.map((key) => key.replace(/^relay:/, ""));
    const all = form.relayProfiles.map((profile) => profile.id);
    const next = reorderProviderSlots(all, ids);
    if (next.join("\n") === all.join("\n")) return;
    const byId = new Map(form.relayProfiles.map((profile) => [profile.id, profile]));
    return onFormChange({ ...form, relayProfiles: next.map((id) => byId.get(id)!) });
  };

  const openPoolDialog = (next: PoolProviderDialogState) => {
    setEditHostUsed(true);
    setPoolDialog(next);
  };
  const removePoolProvider = async (entry: GatewayPoolEntry) => {
    const ok = await appConfirm(confirmRemovePoolProviderMessage(payload, entry), {
      title: t("删除供应商"),
      confirmText: t("删除"),
      danger: true,
    });
    if (ok) await run(`remove:${entry.id}`, "delete_gateway_provider", { id: entry.id }, t("删除供应商"));
  };
  const copyPoolToDirect = async (entry: GatewayPoolEntry) => {
    try {
      const result = await invoke<{ status: string; message: string; payload?: { profileId?: string } }>(
        "copy_gateway_provider_to_direct",
        { id: entry.id },
      );
      if (result.status !== "ok") {
        notify(t("复制到直连"), result.message || t("复制失败"), "failed");
        return;
      }
      await actions.refreshSettings();
      notify(t("复制到直连"), result.message, "ok");
    } catch (error) {
      notify(t("复制到直连"), String(error), "failed");
    }
  };

  const renderRow = (item: CodexUnifiedProvider, folded: boolean, sortProps?: SortableRowProps) => {
    const { profile, poolEntry: entry } = item;
    const isChatgptAccount = entry?.account === "chatgpt";
    const enabled = entry ? providerEnabled(entry) : true;
    const aggOn = poolProviderOn(entry, exclude);
    const isDirectActive = profile
      ? !takenOverByGateway && form.activeRelayId === profile.id
      : isChatgptAccount && Boolean(entry) && activeOfficialDirect && activeNativeAccountRef === entry!.id;
    const poolEditKind = entry && (!entry.account || entry.account === "chatgpt") ? "edit" : "models";
    const onRowClick = profile
      ? () => { onEditLinked(profile.id); }
      : entry
        ? () => openPoolDialog({ kind: poolEditKind, id: entry.id, scope: "full" })
        : undefined;

    const reasons = !folded && mode === "direct" && profile ? localProxyReasons(profile, legacyProxyIds.has(profile.id)) : [];
    const reasonText = reasons.map(reason => t(reason)).join(" · ");
    const reasonHint = reasonText ? tf("直连仍需本地转发：{0}。这不是聚合网关残留。", [reasonText]) : "";
    const poolActions = mode === "aggregate" && !folded && entry ? (
      <>
        {showProviderFiles(entry) ? (
          <MenuItem onClick={() => openPoolDialog({ kind: "files", id: entry.id })}>Files API</MenuItem>
        ) : null}
        {canSharePoolProvider(entry) ? (
          <MenuItem
            disabled={busy !== null}
            onClick={() => void copyProviderImportLink(entry, notify)}
            title={t("复制 codexplusplus:// 一键导入链接（API Key 已替换为占位符，不含真实密钥）")}
          >
            {t("复制导入链接")}
          </MenuItem>
        ) : null}
      </>
    ) : null;
    const status = entry && enabled ? memberStatus(payload, entry.id) : null;
    const detail = entry && (entry.account || !entry.linkedCodexRelay || entry.baseUrl.trim())
      ? providerRowSubtitle(entry, payload)
      : profile
        ? [relayProfileModeLabel(profile), relayProfileConfigBrief(profile)].filter(Boolean).join(" · ")
        : "";

    const muted = folded || !enabled || (mode === "aggregate" && !aggOn);
    const toggleAggregate = async () => {
      if (!entry) return;
      if (!enabled) {
        const ok = await run(`toggle:${entry.id}`, "set_gateway_provider_enabled", { id: entry.id, enabled: true }, t("启用供应商"), true);
        if (ok && exclude.includes(entry.id)) {
          await run(`exclude:${entry.id}`, "set_gateway_pool_member", { agents: ["codex"], id: entry.id, used: true }, t("保存供应商开关"), true);
        }
        return;
      }
      await run(`exclude:${entry.id}`, "set_gateway_pool_member", { agents: ["codex"], id: entry.id, used: !aggOn }, t("保存供应商开关"), true);
    };

    const hasHealthIssue = Boolean(entry && (
      (payload?.health.keys ?? []).some((key) => key.relayId === entry.id && key.state !== "ok")
      || (payload?.health.providers ?? []).some((item) => item.relayId === entry.id && item.breakerOpen)
    ));

    return (
      <CxRow
        badges={(
          <>
            {!enabled && (mode === "aggregate" || !isChatgptAccount) ? <CxBadge title={t("全局停用，所有 Agent 都会跳过这家供应商")}>{t("已停用")}</CxBadge> : null}
            {folded ? <CxBadge>{mode === "direct" ? t("仅聚合") : t("仅直连")}</CxBadge> : null}
            {reasons.length > 0 ? (
              <CxBadge title={reasonHint}>{t("需 Codex++")}</CxBadge>
            ) : null}
            {entry ? <OwnerBadge entry={entry} page="codex" /> : null}
            {isChatgptAccount && entry ? <GraceBadge entry={entry} /> : null}
            {status && (status.state !== "idle" || hasHealthIssue) ? <CxBadge tone={status.state === "busy" ? "ok" : status.state === "answered" ? "neutral" : "warn"}><MemberStatusLabel status={status} /></CxBadge> : null}
          </>
        )}
        aside={<ProviderRowReadings entry={entry} profile={profile} separateVoucher={isChatgptAccount} />}
        detail={[reasonText, detail].filter(Boolean).join(" · ")}
        icon={<Avatar baseUrl={item.baseUrl} name={item.name} size="sm" />}
        key={item.key}
        muted={muted}
        onClick={onRowClick}
        title={isChatgptAccount && entry ? <SubscriptionName entry={entry} name={item.name} /> : maskAccountName(item.name)}
        {...sortProps}
      >
        {!entry?.account && enabled ? <ProviderBillingRefresh entry={entry} profile={profile} /> : null}
        {isChatgptAccount && entry && providerResetVoucher(entry, () => openPoolDialog({ kind: "edit", id: entry.id, scope: "full" }))}
        {entry && hasHealthIssue ? (
          <button
            className="cx-secondary"
            disabled={busy !== null}
            onClick={() => void run(`reset:${entry.id}`, "reset_gateway_key_health", { relayId: entry.id }, t("重置 Key 状态"), true)}
            title={t("重置 Key 状态")}
            type="button"
          >
            {t("重置")}
          </button>
        ) : null}
        {folded ? (
          mode === "direct" && !profile && entry && !entry.account
          && (entry.protocol === "responses" || entry.protocol === "chatCompletions") ? (
            <button
              className="cx-secondary"
              disabled={busy !== null}
              onClick={() => void copyPoolToDirect(entry)}
              title={t("复制一份独立配置到直连列表，之后两边互不影响")}
              type="button"
            >
              {t("复制到直连")}
            </button>
          ) : null
        ) : mode === "aggregate" && entry ? (
          <Switch
            label={tf("给 Codex 用 {0}", [maskAccountName(entry.name)])}
            on={aggOn}
            onToggle={() => void toggleAggregate()}
            pending={busy === `exclude:${entry.id}` || busy === `toggle:${entry.id}`}
            title={!enabled ? t("该供应商已停用，点击将重新启用") : undefined}
          />
        ) : profile ? (
          isDirectActive ? (
            <CxBadge tone="ok">{t("使用中")}</CxBadge>
          ) : (
            <button
              className="cx-secondary"
              disabled={switching}
              onClick={() => onSwitchProfile(profile.id)}
              type="button"
            >
              {t("使用")}
            </button>
          )
        ) : isChatgptAccount && entry ? (
          isDirectActive ? (
            <CxBadge tone="ok">{t("使用中")}</CxBadge>
          ) : (
            <button
              className="cx-secondary"
              disabled={switching}
              onClick={() => onSwitchChatgptDirect?.(entry.id, entry.name, entry.accountRevision)}
              title={t("把这个 ChatGPT 账号写入 Codex 登录态并走官方直连，不经本地服务")}
              type="button"
            >
              {t("使用")}
            </button>
          )
        ) : null}
        <Menu label={t("供应商操作")}>
          {profile ? (
            <>
              <MenuItem onClick={() => { onEditLinked(profile.id); }}>{t("编辑")}</MenuItem>
              {reasonHint ? (
                <MenuItem onClick={() => void appAlert(reasonHint, { title: t("需 Codex++") })}>{t("为什么需要 Codex++？")}</MenuItem>
              ) : null}
              {poolActions}
              {entry && hasCredentialSettings(entry) ? (
                <MenuItem onClick={() => { setCredentialsUsed(true); setCredentialsId(entry.id); }}>{credentialMenuLabel(entry)}</MenuItem>
              ) : null}
              {entry && hasHealthIssue ? (
                <MenuItem onClick={() => void run(`reset:${entry.id}`, "reset_gateway_key_health", { relayId: entry.id }, t("重置 Key 状态"), true)}>
                  {t("重置 Key 状态")}
                </MenuItem>
              ) : null}
              <MenuItem
                disabled={isAggregateRelayProfile(profile)}
                onClick={() => {
                  if (isAggregateRelayProfile(profile)) return;
                  if (entry && entry.baseUrl.trim()) {
                    openPoolDialog({ kind: "test", id: entry.id });
                  } else {
                    void actions.testRelayProfile(profile);
                  }
                }}
              >
                {t("测试")}
              </MenuItem>
              <MenuSeparator />
              <MenuItem
                disabled={!multiLaunchSupported(profile) || !!actions.multiLaunchPending}
                onClick={() => { if (multiLaunchSupported(profile)) void actions.launchMultiInstance(profile); }}
              >
                {t("用这个供应商多开")}
              </MenuItem>
              <MenuItem onClick={() => void onFormChange(duplicateRelayProfile(form, profile.id))}>{t("复制")}</MenuItem>
              <MenuSeparator />
              <MenuItem
                danger
                disabled={form.relayProfiles.length <= 1}
                onClick={() => {
                  const affectedSummary = entry ? gatewayProviderDeleteImpact(payload, entry) : "";
                  void confirmRemoveRelayProfile(form, profile, actions, "relay", {
                    sharedWithGateway: Boolean(entry),
                    affectedSummary: affectedSummary || undefined,
                  }).then((next) => {
                    if (next) void onFormChange(next);
                  });
                }}
              >
                {t("删除供应商")}
              </MenuItem>
            </>
          ) : entry ? (
            <>
              <MenuItem onClick={() => openPoolDialog({ kind: poolEditKind, id: entry.id, scope: "full" })}>
                {t("编辑")}
              </MenuItem>
              {poolActions}
              {entry.account && !entry.linkedCodexRelay && entry.source !== "native:external" ? (
                <MenuItem disabled={busy !== null || reloginId !== null} onClick={() => {
                  setCredentialsUsed(true);
                  setReloginId(entry.id);
                }}>{t("重新登录")}</MenuItem>
              ) : null}
              {hasCredentialSettings(entry) ? (
                <MenuItem onClick={() => { setCredentialsUsed(true); setCredentialsId(entry.id); }}>{credentialMenuLabel(entry)}</MenuItem>
              ) : null}
              {hasHealthIssue ? (
                <MenuItem onClick={() => void run(`reset:${entry.id}`, "reset_gateway_key_health", { relayId: entry.id }, t("重置 Key 状态"), true)}>
                  {t("重置 Key 状态")}
                </MenuItem>
              ) : null}
              <MenuItem
                disabled={!enabled}
                onClick={() => openPoolDialog({ kind: "test", id: entry.id })}
                title={!enabled ? t("请先启用供应商再测试") : undefined}
              >
                {t("测试")}
              </MenuItem>
              <MenuSeparator />
              <MenuItem
                onClick={() => void run(`toggle:${entry.id}`, "set_gateway_provider_enabled", { id: entry.id, enabled: !enabled }, t("切换供应商"), true)}
              >
                {enabled ? t("停用") : t("启用")}
              </MenuItem>
              <MenuItem danger onClick={() => void removePoolProvider(entry)}>{t("删除供应商")}</MenuItem>
            </>
          ) : null}
        </Menu>
      </CxRow>
    );
  };

  return (
    <div className="gw-pool-lists">
      {credentialsUsed ? (
        <Suspense fallback={null}>
          <ProviderCredentialsHost notify={notify} onClose={() => setCredentialsId(null)} openId={credentialsId} payload={payload} run={run}
            reloginId={reloginId} onReloginDone={() => setReloginId(null)} />
        </Suspense>
      ) : null}
      {editHostUsed ? (
        <Suspense fallback={null}>
          <PoolProviderEditHost
            codexFiles
            busy={busy}
            dialog={poolDialog}
            onClose={() => setPoolDialog(null)}
            onOpen={setPoolDialog}
            payload={payload}
            run={run}
          />
        </Suspense>
      ) : null}
      {!takenOverByGateway && mode === "aggregate" ? (
        <CxBanner title={t("当前仍处于直连模式，点击右侧按钮即可切换到聚合模式")} tone="info">
          {onConnectGateway ? (
            <button className="cx-primary" disabled={switching || busy !== null} onClick={() => onConnectGateway()} type="button">
              {switching ? t("正在切换…") : t("切换到聚合")}
            </button>
          ) : null}
        </CxBanner>
      ) : null}
      {takenOverByGateway && mode === "direct" ? (
        <CxBanner title={t("当前仍处于聚合模式，点击下方某家「使用」即可切回直连")} tone="info">
          {onDisconnectGateway ? (
            <button className="cx-secondary" disabled={switching || busy !== null} onClick={() => onDisconnectGateway()} type="button">
              {t("预览断开并还原")}
            </button>
          ) : null}
        </CxBanner>
      ) : null}
      {showOfficialSubscriptionGuidance ? (
        <CxBanner
          detail={t("请仅使用你有权使用的 ChatGPT 账号并遵守 OpenAI 使用条款。不要共享 refresh_token，也不要通过多账号自动切换、逐请求轮换或重置额度规避官方限制；额度和接口可能随时变化，出现限制时请停止相关操作。")}
          title={t("官方 ChatGPT 订阅使用提示")}
          tone="warn"
        />
      ) : null}
      {mode === "aggregate" && entries.some((entry) => entry.account === "chatgpt") ? (
        <CxCard>
          <CxRow title={t("官方 GPT 上下文")} detail={t("一键批量覆盖各官方账号「编辑 → 窗口」设置（默认保留各自设置），含自动聚合，重启 Codex 生效；实际窗口上限取决于上游。")}>
            <div className="mg-segmented" role="group" aria-label={t("官方 GPT 上下文")}>
              {([
                [0, t("默认"), t("恢复各模型原设置")],
                [240000, "240K", t("272K 窗口，240K 压缩")],
                [500000, "500K", t("500K 窗口，450K 压缩")],
                [1100000, "1.1M", t("1.1M 窗口，990K 压缩")],
              ] as const).map(([preset, label, hint]) => {
                const active = (payload?.gateway.bindings?.codex?.officialContextPreset ?? 0) === preset;
                return (
                  <button key={preset} type="button" aria-pressed={active} title={hint}
                    disabled={!payload || busy !== null || active}
                    onClick={() => void run("contextPreset", "save_gateway_context_preset", { preset }, t("切换上下文"), true)}
                  >{label}</button>
                );
              })}
            </div>
          </CxRow>
        </CxCard>
      ) : null}
      {mode === "aggregate" && payload ? (
        <NativeModelDefaults busy={busy} entries={entries} payload={payload} run={run} />
      ) : null}
      {showResetPriority ? (
        <CxCard>
          <CxRow
            title={t("新会话优先使用 5h 最早重置的官方订阅")}
            detail={resetPreview
              ? tf("{0} 的预计订阅顺序为 {1}", [resetPreview.model, resetPreview.entries.map((entry) => maskAccountName(entry.name)).join(" → ")])
              : t("适用于按顺序尝试且有至少两个可用官方订阅的自动组")}
            tooltip={t("同一会话尽量沿用已回答的上游。指定供应商、自定义组和其他调度模式沿用原规则。下方列表保留手动顺序。")}
          >
            <Switch
              label={t("官方订阅按 5h 重置时间自动排序")}
              on={resetPriority}
              pending={busy !== null}
              onToggle={() => void run("subscriptionResetPriority", "save_gateway_subscription_reset_priority", { enabled: !resetPriority }, t("保存订阅排序"), true)}
            />
          </CxRow>
        </CxCard>
      ) : null}
      <CxCard>
        {primaryItems.length ? (
          mode === "aggregate" ? (
            <SortableRows
              getId={(item) => item.key}
              items={primaryItems}
              onReorder={reorderPool}
              renderRow={(item, props) => renderRow(item, false, props)}
              title={t("拖动排序：同一个模型有多家时按这个顺序尝试")}
            />
          ) : (
            <>
              <SortableRows
                getId={(item) => item.key}
                items={primaryItems.filter((item) => item.profile)}
                onReorder={reorderProfiles}
                renderRow={(item, props) => renderRow(item, false, props)}
              />
              {primaryItems.filter((item) => !item.profile).map((item) => renderRow(item, false))}
            </>
          )
        ) : (
          <CxEmpty
            detail={mode === "direct"
              ? t("仅支持聚合模式的供应商需经本地服务转发或转换协议，切到「聚合」后即可启用。")
              : t("仅支持直连模式的供应商不会经本地服务转发，切到「直连」后可点「使用」。")}
            title={mode === "direct" ? t("当前没有可直接直连的供应商") : t("当前没有可用于聚合的供应商")}
          >
            <button className="cx-secondary" onClick={onAdd} type="button">{t("添加供应商")}</button>
          </CxEmpty>
        )}
      </CxCard>
      {inactiveItems.length ? (
        <>
          <button
            aria-expanded={inactiveOpen}
            className="gw-pool-off-toggle"
            onClick={() => setInactiveOpen(!inactiveOpen)}
            type="button"
          >
            <ChevronRight aria-hidden="true" className="h-3.5 w-3.5" />
            <span>{tf("{0} 家已停用供应商", [inactiveItems.length])}</span>
          </button>
          {inactiveOpen ? (
            <CxCard>
              {inactiveItems.map((item) => renderRow(item, false))}
            </CxCard>
          ) : null}
        </>
      ) : null}
      {foldedItems.length ? (
        <>
          <button
            aria-expanded={foldedOpen}
            className="gw-pool-off-toggle"
            onClick={() => setFoldedOpen(!foldedOpen)}
            type="button"
          >
            <ChevronRight aria-hidden="true" className="h-3.5 w-3.5" />
            <span>{mode === "direct" ? tf("{0} 家仅支持聚合模式", [foldedItems.length]) : tf("{0} 家仅支持直连模式", [foldedItems.length])}</span>
          </button>
          {foldedOpen ? (
            <CxCard>
              {foldedItems.map((item) => renderRow(item, true))}
            </CxCard>
          ) : null}
        </>
      ) : null}
    </div>
  );
}

function NativeModelDefaults({ payload, entries, busy, run }: {
  payload: GatewayPayload;
  entries: GatewayPoolEntry[];
  busy: string | null;
  run: Run;
}) {
  const [expanded, setExpanded] = useState(false);
  const [adding, setAdding] = useState("");
  const binding = payload.gateway.bindings.codex;
  const saved = Object.entries(binding?.nativeModelDefaults ?? {});
  const options = useMemo(
    () => nativeModelOptions(expanded ? entries : [], binding?.poolExclude ?? []),
    [expanded, entries, binding?.poolExclude],
  );
  if (!entries.length && !saved.length) return null;
  const models = [...options].filter(([key]) => !binding?.nativeModelDefaults?.[key])
    .map(([value, { model }]) => ({ value, label: model }));
  const pending = models.find((option) => option.value === adding);
  const save = async (model: string, target?: NativeModelTarget) => {
    const ok = await run("nativeModelDefault", "save_gateway_native_model_default", {
      model, providerId: target?.providerId ?? null, credentialId: target?.credentialId ?? null,
    }, t("保存原生模型设置"), true);
    if (ok) setAdding("");
  };
  const targetSelect = (model: string, current?: NativeModelTarget) => {
    const targets: NativeModelTarget[] = options.get(model.toLowerCase())?.targets ?? [];
    const key = (target: NativeModelTarget) => JSON.stringify([target.providerId, target.credentialId]);
    return (
      <div style={{ width: "min(240px, 34vw)" }}>
        <AppSelect
          ariaLabel={tf("为 {0} 选择供应商或账号", [model])}
          disabled={busy !== null || !targets.length}
          onChange={(value) => {
            const target = targets.find((item) => key(item) === value);
            if (target) void save(model, target);
          }}
          options={targets.map((target) => ({
            value: key(target), label: target.label, hint: maskAccountName(target.providerId),
          }))}
          placeholder={current?.label ?? t("选择供应商或账号")}
          size="sm"
          value={current ? key(current) : ""}
        />
      </div>
    );
  };
  const rows = saved.map(([key, choice]) => ({
    key, choice, current: nativeModelTarget(payload, choice, binding?.poolExclude ?? []),
  }));
  return (
    <CxCard>
      <CxRow
        title={t("原生模型 ID")}
        badges={rows.some((row) => !row.current) ? <CxBadge tone="warn">{t("固定目标不可用")}</CxBadge> : null}
        detail={t("按模型固定供应商或账号，保留带前缀的入口。固定目标不可用时请求会报错。")}
      >
        <button className="cx-secondary" aria-expanded={expanded} onClick={() => setExpanded(!expanded)} type="button">
          {expanded ? t("收起") : t("配置")}
        </button>
      </CxRow>
      {expanded ? (
        <>
          {rows.map(({ key, choice, current }) => (
            <CxRow key={key} title={choice.upstreamModel}
              detail={current ? maskAccountName(current.providerId) : tf("{0} 已不可用，请重新选择或移除绑定", [maskAccountName(choice.providerId)])}>
              {targetSelect(choice.upstreamModel, current)}
              <button className="cx-secondary" disabled={busy !== null} onClick={() => void save(choice.upstreamModel)} type="button">
                {t("移除")}
              </button>
            </CxRow>
          ))}
          {models.length ? (
            <CxRow title={t("添加模型")}>
              <div style={{ width: "min(240px, 34vw)" }}>
                <AppSelect ariaLabel={t("选择模型")} disabled={busy !== null} onChange={setAdding}
                  options={models} placeholder={t("选择模型")} size="sm" value={pending?.value ?? ""} />
              </div>
            </CxRow>
          ) : null}
          {pending ? <CxRow title={pending.label}>{targetSelect(pending.label)}</CxRow> : null}
          {!models.length && !rows.length ? <CxRow title={t("请先为 Codex 启用提供对话模型的供应商")} /> : null}
          <CxRow title={t("子代理模型目录")}
            detail={t("保存后同步本地目录。已打开的会话若仍提示未知模型，请重启 Codex 或使用该目录的 app-server。")} />
        </>
      ) : null}
    </CxCard>
  );
}

/**
 * 聚合模式下的「模型组」列表：在 Codex「连接与供应商」页直接列出在「本地服务 → 路由」里建好的模型组，
 * 可直接启停或在三点菜单里设为 Codex 默认模型，不用切去本地服务里选。
 */
export function CodexModelGroupsSection({
  payload,
  busy,
  run,
  notify,
  onManageGroups,
}: {
  payload: GatewayPayload | null;
  busy: string | null;
  run: Run;
  notify: Notify;
  onManageGroups?: () => void;
}) {
  const groups = groupsForAgent(payload, "codex").filter((group) => group.members.length > 0);
  if (!groups.length) return null;

  const codexAgent = payload?.agents.find((item) => item.agent === "codex");
  const codexBinding = payload?.gateway.bindings.codex;
  const currentModel = (codexAgent?.enabled ? codexAgent.defaultModel : codexBinding?.model ?? "").trim().toLowerCase();

  const useGroup = async (groupId: string) => {
    const scopedPayload = payloadForAgent(payload, "codex");
    const connected = codexAgent?.enabled ?? false;
    const next = { ...draftFromBinding(codexBinding), model: groupModelId(groupId) };
    const error = validateDraft(next, scopedPayload, connected ? codexBinding?.model : undefined, null);
    if (error) {
      void notify(t("还不能接入"), t(error), "warning");
      return;
    }
    await run(
      `group:codex:${groupId}`,
      "save_gateway_binding",
      { agent: "codex", binding: { ...bindingFromDraft(next, codexBinding), enabled: true }, reconnect: true },
      t("保存本地服务绑定"),
      connected,
    );
  };

  return (
    <CxSection
      aside={onManageGroups ? (
        <button className="cx-secondary" onClick={onManageGroups} type="button">{t("在「路由」里管理")}</button>
      ) : undefined}
      count={groups.length}
      title={t("模型组")}
    >
      <CxCard>
        {groups.map((group) => {
          const isCurrent = Boolean(codexAgent?.enabled) && currentModel === groupModelId(group.id).toLowerCase();
          return (
            <CxRow
              badges={(
                <>
                  {isCurrent ? <CxBadge tone="ok">{t("当前默认")}</CxBadge> : null}
                  {group.disabled ? <CxBadge>{t("已停用")}</CxBadge> : null}
                </>
              )}
              detail={[t(groupModeLabel(group.mode)), tf("{0} 个成员", [group.members.length])].join(" · ")}
              icon={<Layers3 />}
              key={group.id}
              muted={group.disabled}
              title={group.name}
            >
              <Switch
                label={tf("启用模型组 {0}", [group.name])}
                on={!group.disabled}
                onToggle={() => void run(`group:${group.id}`, "set_gateway_group_enabled", { id: group.id, enabled: Boolean(group.disabled), agent: "codex" }, t("保存组"), true)}
                pending={busy === `group:${group.id}`}
              />
              <Menu label={t("模型组操作")}>
                <MenuItem disabled={group.disabled || isCurrent || busy !== null} onClick={() => void useGroup(group.id)}>
                  {t("设为 Codex 默认模型")}
                </MenuItem>
                {onManageGroups ? <MenuItem onClick={onManageGroups}>{t("在「路由」里管理")}</MenuItem> : null}
              </Menu>
            </CxRow>
          );
        })}
      </CxCard>
    </CxSection>
  );
}
