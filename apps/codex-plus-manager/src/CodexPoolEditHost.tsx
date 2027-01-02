/**
 * 共享供应商的就地编辑 / 同步 / 价格 / 代理 / 限速 / 测试弹窗宿主（按需加载，不打进主包）。
 * 供 Codex「连接与供应商」和 Claude「供应商」共用，无需在「本地服务」里单辟一个供应商页。
 * 配置类视图通过顶部标签栏统一在一个弹窗内切换，三点菜单只需一个「编辑」或「网关设置」入口。
 */
import { useEffect, useState } from "react";
import { t } from "./i18n";
import { onTabListKeyDown } from "./tablist-keys";
import {
  providerEditArgs,
  withUnlistedMaxOutputTokens,
  type GatewayPayload,
  type ProviderDraft,
  type ProviderPrice,
} from "./gateway-model";
import type { Run } from "./gateway-ui";
import { ResetCreditsRow } from "./GatewayProviders";
import { ManagementDrawer } from "./ManagementPages";
import { ProviderFilesField, showProviderFiles } from "./ProviderFilesField";
import { defaultPoolDialogKind, poolProviderTabs, type PoolProviderTabKind, type PoolProviderTabScope } from "./pool-provider-tabs";
import { ProviderFormDialog } from "./ProviderFormDialog";
import { ProviderKeyList } from "./ProviderKeyList";
import { ProviderTestDialog } from "./ProviderTestDialog";
import { ProviderWindowsDialog, providerWindowSnapshot, withUnlistedWindows, type WindowSyncPick } from "./ProviderWindowsDialog";
import { ProviderModelsDialog, type ModelEditContext } from "./ProviderModelsDialog";
import { ProviderReasoningDialog, type ReasoningSyncPick } from "./ProviderReasoningDialog";
import { ProviderExtrasDialog, ProviderLimitsDialog, ProviderNewApiAccessField } from "./ProviderExtrasDialog";
import { withUnlistedAutoCompact } from "./gateway-auto-compact-model";

export { defaultPoolDialogKind, poolProviderTabs, type PoolProviderTabKind, type PoolProviderTabScope };

export type PoolProviderDialogState =
  | { kind: "files"; id: string }
  | { kind: "edit"; id: string; scope?: PoolProviderTabScope }
  | { kind: "models"; id: string; syncOnOpen?: boolean; scope?: PoolProviderTabScope }
  | { kind: "windows"; id: string; syncOnOpen?: boolean; scope?: PoolProviderTabScope }
  | { kind: "reasoning"; id: string; syncOnOpen?: boolean; scope?: PoolProviderTabScope }
  | { kind: "price"; id: string; scope?: PoolProviderTabScope }
  | { kind: "proxy"; id: string; scope?: PoolProviderTabScope }
  | { kind: "limits"; id: string; scope?: PoolProviderTabScope }
  | { kind: "test"; id: string; keyId?: string | null };

export function PoolProviderEditHost({
  payload,
  busy,
  run,
  dialog,
  onClose,
  onOpen,
  codexFiles = false,
}: {
  codexFiles?: boolean;
  payload: GatewayPayload | null;
  busy: string | null;
  run: Run;
  dialog: PoolProviderDialogState | null;
  onClose: () => void;
  onOpen?: (next: PoolProviderDialogState) => void;
}) {
  // 在编辑弹窗里点「编辑上下文窗口」或单个 Key 的「测试」时，叠加在编辑弹窗之上，关掉后回到编辑弹窗。
  const [formWindows, setFormWindows] = useState<string[] | null>(null);
  const [inlineTestKey, setInlineTestKey] = useState<string | null>(null);
  // 同一个供应商在标签页间切换时不再重播入场弹起动画。
  const [tabSwitched, setTabSwitched] = useState(false);
  const dialogId = dialog?.id ?? null;
  useEffect(() => {
    setTabSwitched(false);
  }, [dialogId]);
  const entry = dialog ? payload?.pool.find((item) => item.id === dialog.id) ?? null : null;

  const closeAll = () => {
    setFormWindows(null);
    setInlineTestKey(null);
    setTabSwitched(false);
    onClose();
  };

  if (!dialog || !entry) return null;

  // 引用直连的供应商沿用直连编辑器，Files 只操作聚合条目，菜单可单独打开。
  if (dialog.kind === "files") {
    if (!codexFiles || !showProviderFiles(entry)) return null;
    return (
      <ManagementDrawer modal="confirm" onClose={closeAll} title="Files API">
        <div className="gw-portal">
          <ProviderFilesField busy={busy} entry={entry} key={entry.id} run={run} />
        </div>
      </ManagementDrawer>
    );
  }

  const metaSyncable = !entry.account && entry.models.length > 0;
  const tabScope: PoolProviderTabScope = dialog.kind !== "test" && dialog.scope
    ? dialog.scope
    : entry.linkedCodexRelay ? "gateway" : "full";
  const tabs = dialog.kind === "test" ? [] : poolProviderTabs(entry, tabScope);
  const renderTabs = onOpen && tabs.length > 1
    ? (runIfClean: (action: () => void) => void) => (
      <nav aria-label={t("供应商设置分区")} className="pf-tabs" onKeyDown={onTabListKeyDown} role="tablist">
        {tabs.map((tab) => {
          const active = dialog.kind === tab.kind;
          return (
            <button
              aria-selected={active}
              data-active={active}
              data-autofocus={active && tabSwitched ? true : undefined}
              key={tab.kind}
              onClick={() => {
                if (active) return;
                runIfClean(() => {
                  setFormWindows(null);
                  setInlineTestKey(null);
                  setTabSwitched(true);
                  onOpen({ kind: tab.kind, id: entry.id, scope: tabScope });
                });
              }}
              role="tab"
              tabIndex={active ? 0 : -1}
              type="button"
            >
              {t(tab.label)}
            </button>
          );
        })}
      </nav>
    )
    : undefined;

  const saveEdit = async (draft: ProviderDraft, original?: ProviderDraft) => {
    if (await run(`edit:${entry.id}`, "update_gateway_provider", providerEditArgs(entry.id, draft, original), t("保存供应商"))) {
      closeAll();
    }
  };

  const saveFormWindows = async (
    modelWindows: Record<string, number>,
    fallback: number | null,
    autoCompact: { models: Record<string, number>; fallback: number | null },
    maxOutputTokens: { models: Record<string, number>; fallback: number | null },
  ) => {
    if (!formWindows) return;
    const windows = withUnlistedWindows(entry, formWindows, modelWindows);
    if (
      await run(
        `windows:${entry.id}`,
        "save_gateway_provider_windows",
        {
          id: entry.id,
          original: providerWindowSnapshot(entry),
          windows,
          fallback,
          autoCompact: withUnlistedAutoCompact(entry, formWindows, autoCompact),
          maxOutputTokens: withUnlistedMaxOutputTokens(entry, formWindows, maxOutputTokens),
        },
        t("保存上下文窗口"),
      )
    ) {
      setFormWindows(null);
    }
  };

  const saveModels = async (models: string[], defaultModel: string, edit: ModelEditContext) => {
    if (await run(`models:${entry.id}`, "save_gateway_provider_models", { id: entry.id, models, defaultModel, edit }, t("保存模型列表"))) {
      closeAll();
    }
  };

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
    closeAll();
  };

  const saveReasoning = async (modelMetadata: string, synced: ReasoningSyncPick[], original: string) => {
    if (!(await run(`reasoning:${entry.id}`, "save_gateway_provider_metadata", { id: entry.id, modelMetadata, synced, original }, t("保存思考等级")))) return;
    closeAll();
  };

  const saveExtras = async (nextPrice: ProviderPrice | null, modelPrices: Record<string, ProviderPrice> | null, proxy?: string) => {
    const title = dialog.kind === "proxy" ? t("保存代理") : t("保存价格");
    const args = { id: entry.id, price: nextPrice, modelPrices, ...(proxy !== undefined ? { proxy } : {}) };
    if (await run(`extras:${entry.id}`, "save_gateway_provider_extras", args, title)) {
      closeAll();
    }
  };
  const saveProxyProfile = async (profileId: string) => {
    if (await run(`proxy-wire:${entry.id}`, "set_gateway_provider_proxy_profile", { id: entry.id, profileId }, t("保存代理接线"))) {
      closeAll();
    }
  };

  // new-api 访问令牌（#2793 / #3330）：单独保存，不跟着弹窗的「保存」走；保存后识别缓存键随之变化，行上余额自动重查。
  const saveAccess = (token: string | null, userId: string, clear: boolean) => run(
    `newapi-access:${entry.id}`,
    "save_gateway_provider_newapi_access",
    { id: entry.id, token, userId, clear },
    clear ? t("清除访问令牌") : t("保存访问令牌"),
  );
  const accessField = (variant: "field" | "section") => (
    <ProviderNewApiAccessField busy={busy !== null} entry={entry} onSave={saveAccess} variant={variant} />
  );

  const saveLimits = async (rpm: number | null, concurrency: number | null) => {
    if (await run(`limits:${entry.id}`, "save_gateway_provider_limits", { id: entry.id, rpm, concurrency }, t("保存限速"))) {
      closeAll();
    }
  };

  const hasWindowsTab = Boolean(renderTabs && onOpen && tabs.some((tab) => tab.kind === "windows"));

  return (
    <>
      {dialog.kind === "edit" ? (
        <ProviderFormDialog
          busy={busy}
          accessField={accessField("field")}
          renderFilesField={codexFiles && showProviderFiles(entry)
            ? dirty => <ProviderFilesField busy={busy} dirty={dirty} entry={entry} run={run} />
            : undefined}
          form={{ mode: "edit", entry }}
          keyList={entry.keys?.length ? (
            <ProviderKeyList busy={busy} entry={entry} healthKeys={payload?.health.keys} onTest={(keyId) => setInlineTestKey(keyId)} run={run} />
          ) : undefined}
          noEnterAnimation={tabSwitched}
          onCancel={closeAll}
          onEditWindows={hasWindowsTab
            ? () => {
              setFormWindows(null);
              setInlineTestKey(null);
              setTabSwitched(true);
              onOpen!({ kind: "windows", id: entry.id, scope: tabScope });
            }
            : (models) => setFormWindows(models)}
          onSubmit={(draft, original) => void saveEdit(draft, original)}
          onRefreshQuota={entry.account === "chatgpt" ? () => {
            void run(`quota:${entry.id}`, "refresh_gateway_quota", { id: entry.id }, t("刷新额度"));
          } : undefined}
          renderTabs={renderTabs}
          resetCredits={entry.account === "chatgpt" ? <ResetCreditsRow busy={busy} entry={entry} run={run} /> : undefined}
          windowsEntry={entry}
        />
      ) : null}
      {dialog.kind === "edit" && formWindows ? (
        <ProviderWindowsDialog
          busy={busy !== null}
          entry={{ ...entry, models: formWindows }}
          onCancel={() => setFormWindows(null)}
          onSave={(windows, fallback, autoCompact, _synced, maxOutputTokens) => void saveFormWindows(windows, fallback, autoCompact, maxOutputTokens)}
        />
      ) : null}
      {dialog.kind === "edit" && inlineTestKey ? (
        <ProviderTestDialog
          entry={entry}
          keyId={inlineTestKey}
          onClose={() => setInlineTestKey(null)}
        />
      ) : null}
      {dialog.kind === "models" ? (
        <ProviderModelsDialog
          key={entry.id}
          busy={busy !== null}
          entry={entry}
          noEnterAnimation={tabSwitched}
          onCancel={closeAll}
          onSave={saveModels}
          renderTabs={renderTabs}
          syncOnOpen={dialog.syncOnOpen}
        />
      ) : null}
      {dialog.kind === "windows" ? (
        <ProviderWindowsDialog
          busy={busy !== null}
          entry={entry}
          noEnterAnimation={tabSwitched}
          onCancel={closeAll}
          onSave={(windows, fallback, autoCompact, synced, maxOutputTokens) => void saveWindows(windows, fallback, autoCompact, synced, maxOutputTokens)}
          renderTabs={renderTabs}
          syncOnOpen={dialog.syncOnOpen}
          upstreamSync={metaSyncable}
        />
      ) : null}
      {dialog.kind === "reasoning" ? (
        <ProviderReasoningDialog
          busy={busy !== null}
          entry={entry}
          noEnterAnimation={tabSwitched}
          onCancel={closeAll}
          onSave={saveReasoning}
          renderTabs={renderTabs}
          syncOnOpen={dialog.syncOnOpen}
          upstreamSync={metaSyncable}
        />
      ) : null}
      {dialog.kind === "price" || dialog.kind === "proxy" ? (
        <ProviderExtrasDialog
          // 引用直连的（只有价格 / 代理 / 限速几页）没有「常规」，访问令牌放在价格页下面。
          accessField={dialog.kind === "price" && tabScope === "gateway" ? accessField("section") : undefined}
          busy={busy !== null}
          entry={entry}
          proxyProfiles={(payload?.proxyProfiles ?? payload?.gateway.proxyProfiles ?? []).map((profile) => ({ id: profile.id, name: profile.name }))}
          key={`${entry.id}:${dialog.kind}`}
          noEnterAnimation={tabSwitched}
          onCancel={closeAll}
          onSaveProxyProfile={(profileId) => void saveProxyProfile(profileId)}
          onSave={(nextPrice, modelPrices, proxy) => void saveExtras(nextPrice, modelPrices, proxy)}
          renderTabs={renderTabs}
          section={dialog.kind}
        />
      ) : null}
      {dialog.kind === "limits" ? (
        <ProviderLimitsDialog
          busy={busy !== null}
          entry={entry}
          noEnterAnimation={tabSwitched}
          onCancel={closeAll}
          onSave={(rpm, concurrency) => void saveLimits(rpm, concurrency)}
          renderTabs={renderTabs}
        />
      ) : null}
      {dialog.kind === "test" ? (
        <ProviderTestDialog
          entry={entry}
          keyId={dialog.keyId ?? null}
          onClose={closeAll}
          onEditSubscription={entry.account === "chatgpt" ? () => { if (onOpen) onOpen({ kind: "edit", id: entry.id }); else closeAll(); } : undefined}
        />
      ) : null}
    </>
  );
}

/** 保持已有导入名兼容。 */
export function CodexPoolEditHost(props: {
  payload: GatewayPayload | null;
  busy: string | null;
  run: Run;
  dialog: PoolProviderDialogState | null;
  onClose: () => void;
  onOpen?: (next: PoolProviderDialogState) => void;
}) {
  return <PoolProviderEditHost {...props} codexFiles />;
}
