// 供应商详情与编辑器（Codex 连接页、多开页共用）：普通 / 聚合供应商编辑、模型窗口、VLM 测试、配置文件编辑、供应商体检。
import {
  closestCenter,
  DndContext,
  KeyboardSensor,
  PointerSensor,
  useSensor,
  useSensors,
  type DragEndEvent,
} from "@dnd-kit/core";
import {
  SortableContext,
  sortableKeyboardCoordinates,
  useSortable,
  verticalListSortingStrategy,
} from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { invoke } from "@tauri-apps/api/core";
import { mergeRelayProfileEdits, rebaseSettingsEdits } from "./settings-rebase";
import {
  Check,
  CheckCircle2,
  ChevronDown,
  Download,
  Eye,
  EyeOff,
  GripVertical,
  Info,
  FileCode2,
  Plus,
  RefreshCw,
  Save,
  ShieldCheck,
  ShieldAlert,
  Stethoscope,
  Trash2,
  X,
  Zap,
} from "lucide-react";
import { createPortal } from "react-dom";
import { useEffect, useId, useMemo, useRef, useState, useSyncExternalStore, type CSSProperties, type ReactNode } from "react";
import { Badge as UiBadge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { selectedContextConfigToml, splitContextConfigText, stripContextEntriesFromConfig, type CodexContextEntries } from "./context-config-text";
import { AppSelect } from "./AppSelect";
import { appConfirm } from "./app-dialog";
import { DIRECT_PROXY, isDirectProxy, parseKeyLimit, proxyAddressError, type GatewayPoolEntry, type GatewayResult } from "./gateway-model";
import { getGatewayState, publishGatewayPayload, refreshGateway, subscribeGatewayState } from "./gateway-store";
import { EMPTY_PRICE_ROW, applyPublicPrices, priceRowsWithCurrency, type PriceMatch, type PriceRow } from "./provider-form-model";
import {
  gatewayProxyErrorFromState,
  gatewayProxyInputFromValue,
  gatewayProxyModeFromValue,
  gatewayProxyValueFromState,
  initialPriceCurrency,
  initialPriceRows,
  ProviderGatewayProxyFields,
  ProviderLimitsFields,
  ProviderNewApiAccessField,
  ProviderPriceFields,
  serializePriceRows,
  type GatewayProxyMode,
} from "./ProviderExtrasDialog";
import { ProviderTestDialog } from "./ProviderTestDialog";
import { ModelReasoningVerify } from "./ModelReasoningVerify";
import { ModelPicker, type PickerState } from "./ProviderFormDialog";
import { pendingPickerModels, pickerRows } from "./provider-sync-model";
import { DEFAULT_AUTO_COMPACT_PERCENT, autoCompactOptions, normalizeAutoCompactPercent } from "./auto-compact";
import {
  autoCompactPercentToTokenLimit,
  builtinEntryToImportDocument,
  builtinRowBackfillValue,
  clearModelMetadataForSlug,
  importDocumentSyncPatch,
  importPanelControls,
  importSaveDecision,
  metadataMatchesBuiltin,
  metadataSourceTags,
  modelSlugFromRowName,
  suffixWindowString,
  normalizeTokenCountInput,
  modelMetadataKey,
  modelFastSupportMode,
  synchronizeModelMetadataImageSupport,
  modelMultiAgentMode,
  modelToolMode,
  synchronizeModelMetadataToolMode,
  type ModelToolMode,
  synchronizeModelMetadataLiteSupport,
  synchronizeModelMetadataFastSupport,
  synchronizeModelMetadataMultiAgentVersion,
  type ModelFastSupportMode,
  type ModelMultiAgentMode,
  parseModelMetadataDocument,
  parseModelMetadataMap,
  remapModelMetadataSlugs,
  replaceModelMetadataForSlug,
  resolveModelMetadataRowKey,
  retainModelMetadataForSlugs,
  serializeModelMetadataDocument,
  synchronizeModelMetadataDocumentLimitsPreview,
  type ActiveImportDraft,
  createActiveImportDraft,
  updateActiveImportDraft,
  cancelActiveImportDraft,
  rematchActiveImportDraft,
  builtinMetadataQueryState,
  type BuiltinMetadataQueryState,
  type BuiltinModelMetadataMatch,
  type ImportedModelMetadata,
} from "./model-metadata";
import { imagePreprocessingEnabled, localCompactionPromptAtEndEnabled, setIndependentProxyConfigured, modelRouteSaveRequiresRestart, normalizeRelayModelRoutes, type RelayModelRoute } from "./model-routes";
import {
  mergeModelWindowRows,
  modelWindowRowsFromProfile,
  modelWindowRowsValidationError,
  serializeModelWindowRows,
  reorderModelWindowRows,
  type ModelWindowRowsValidationIssue,
  type ModelWindowRow,
} from "./model-windows";
import {
  reasoningParameterMode,
  setModelReasoningParameterMode,
  type ReasoningParameterMode,
  formatReasoningLevelsLabel,
  normalizeReasoningLevels,
  REASONING_LEVELS,
  resolveModelReasoningLevels,
  setModelReasoningLevelsForSlug,
} from "./model-reasoning";
import { clampAggregateRoutePriority } from "./aggregate-routes";
import { aggregateMemberCandidates, isOfficialLoginMemberProfile } from "./aggregate-members";
import { relayAuthForLiveDraft } from "./relay-live-files";
import { Avatar } from "./gateway-ui";
import { RelayHeaderRows } from "./RelayHeaderRows";
import { apiKeyPreview, createRelayApiKey, normalizeRelayApiKeys, relayProfileForCatalog, type RelayApiKey } from "./provider-api-keys";
import { relayHeadersValidationMessage, serializeRelayHeaders } from "./relay-headers";
import { CompatToggles } from "./CompatToggles";
import { CxLoading } from "./cx-layout";
import { errorText } from "@/lib/utils";
import { useModalShell } from "./use-modal-shell";
import { usePopoverLayer } from "./use-popover-layer";
import { intlLocale, t, tf } from "@/i18n";
import {
  deriveRelayProfileFromFiles,
  applyRelayProfilePatchToFiles,
  parseModelSuffix,
  codexBaseUrlFromConfig,
  relayModelRoutesSettingsValidation,
  relaySettingsValidationForSave,
  relaySessionProviderValidation,
  relaySettingsWithDraft,
  relayProfileUsesLiveFiles,
  syncLegacyRelayFields,
  updateRelayProfile,
  addRelayProfile,
  aggregateStrategyOptions,
  isAggregateRelayProfile,
  normalizeAggregateRelayProfile,
  aggregateProfileForMode,
  normalizeAggregateConfig,
  clampAggregateWeight,
  aggregateStrategyLabel,
  aggregateStrategyHelp,
  aggregateRelayProfileValidation,
  ensureTrailingNewline,
  joinTomlSections,
  setRootTomlIntKey,
  tomlKeyAssignment,
  tomlKeyPathName,
  tomlSectionName,
  tomlStructureMask,
  normalizeRelaySessionProvider,
  relaySessionProvider,
  normalizeAnthropicMaxTokens,
} from "./relay-profile-editing";
import { authJsonLooksLikeChatGptSubscription } from "./native-auth-model";
import { vlmTestTranslation } from "./vlm-test-translation";
import type {
  Actions,
  AggregateMode,
  BackendSettings,
  ProviderDoctorResult,
  RelayAggregateConfig,
  RelayAggregateRoute,
  RelayContextSelection,
  RelayFilesResult,
  RelayProfile,
  SettingsResult,
} from "./app-types";
import {
  CODEX_GATEWAY_RELAY_ID,
  contextEntriesFromSettings,
  isSuccessStatus,
  joinTomlSectionsRootFirst,
  Metric,
  normalizeSettings,
  relayEditorMode,
  relayProfileConfigBrief,
  relayProfileModeLabel,
  relayProfileTagTone,
  relayProtocolShortLabel,
  ToggleVisual,
  Toolbar,
} from "./app-shared";

function modelWindowRowsValidationMessage(issue: ModelWindowRowsValidationIssue | null): string | null {
  if (!issue) return null;
  if (issue.code === "duplicateModel") return tf("模型名称重复：{0}", [issue.model]);
  if (issue.code === "invalidWindow") {
    return tf("模型 {0} 的上下文窗口无效；请输入正整数，或使用 K/M 整数后缀。", [issue.model]);
  }
  return tf("模型 {0} 的自动压缩百分比无效；请输入 0 到 100 之间、最多 6 位小数的十进制数。", [issue.model]);
}

// 模型行「思考等级」列：多选档位 + 默认档。选择直接写回该模型的
// supported_reasoning_levels，不下发本地草稿，面板与「模型配置」JSON 共用一份数据。
function ModelReasoningLevelsCell({
  levels,
  inherited,
  defaultLevel,
  parameterMode,
  onParameterModeChange,
  onChange,
}: {
  levels: string[];
  parameterMode: ReasoningParameterMode;
  onParameterModeChange: (mode: ReasoningParameterMode) => void;
  /// true = 当前值来自内置声明而非该模型的自定义配置。
  inherited: boolean;
  defaultLevel: string | null;
  onChange: (levels: string[], defaultLevel: string | null) => void;
}) {
  const [open, setOpen] = useState(false);
  const label = parameterMode === "omit" ? t("不发送思考参数") : formatReasoningLevelsLabel(levels);
  const toggleLevel = (level: string) => {
    const picked = levels.includes(level)
      ? levels.filter((item) => item !== level)
      : [...levels, level];
    const next = normalizeReasoningLevels(picked);
    // 默认档必须落在选中集合里，取消勾选时一起清掉。
    onChange(next, defaultLevel && next.includes(defaultLevel) ? defaultLevel : null);
  };
  const triggerTip = levels.length
    ? `${levels.join(", ")}${defaultLevel ? ` · ${t("默认等级")}: ${defaultLevel}` : ""}`
    : t("未设置时沿用内置默认档位");
  const { rootRef, menuRef, menuStyle } = usePopoverLayer({
    open,
    onOpenChange: setOpen,
    align: "end",
    menuWidth: 240,
    minWidth: 240,
    maxHeight: 320,
  });
  return (
    <div
      className={`app-select relay-reasoning ${open ? "open" : ""} ${inherited ? "inherited" : ""}`.trim()}
      ref={rootRef}
    >
      <button
        aria-expanded={open}
        aria-haspopup="listbox"
        className="app-select-trigger"
        onClick={() => setOpen((current) => !current)}
        title={triggerTip}
        type="button"
      >
        <span className={label ? "" : "relay-reasoning-empty"}>{label || t("未设置")}</span>
        <ChevronDown className="h-4 w-4" />
      </button>
      {open ? createPortal(
        <div
          aria-multiselectable="true"
          className="app-select-menu app-select-menu-portal relay-reasoning-menu"
          ref={menuRef}
          role="listbox"
          style={menuStyle}
        >
          <div className="relay-reasoning-default">
            <span>{t("请求参数")}</span>
            <div className="relay-reasoning-chips">
              {([ ["auto", t("自动兼容")], ["passthrough", t("原样传等级（Chat）")], ["omit", t("不发送")] ] as const).map(([mode, text]) =>
                <button key={mode} type="button" className={parameterMode === mode ? "selected" : ""} onClick={() => onParameterModeChange(mode)}>{text}</button>)}
            </div>
          </div>
          {REASONING_LEVELS.map((level) => {
            const selected = levels.includes(level);
            return (
              <button
                aria-selected={selected}
                className={`app-select-option ${selected ? "selected" : ""}`.trim()}
                key={level}
                disabled={parameterMode === "omit"}
                onClick={() => toggleLevel(level)}
                onMouseDown={(event) => event.preventDefault()}
                role="option"
                type="button"
              >
                <span className="app-select-option-label">{level}</span>
                {selected ? <Check aria-hidden className="app-select-check" /> : null}
              </button>
            );
          })}
          <div className="relay-reasoning-default">
            <span>{t("默认等级")}</span>
            <div className="relay-reasoning-chips">
              <button
                className={defaultLevel ? "" : "selected"}
                disabled={parameterMode === "omit"}
                onClick={() => onChange(levels, null)}
                type="button"
              >
                {t("自动")}
              </button>
              {levels.map((level) => (
                <button
                  className={defaultLevel === level ? "selected" : ""}
                  key={level}
                  disabled={parameterMode === "omit"}
                  onClick={() => onChange(levels, level)}
                  type="button"
                >
                  {level}
                </button>
              ))}
            </div>
          </div>
          <p className="relay-reasoning-hint">
            {parameterMode === "omit" ? t("请求不发送思考参数；档位草稿保留，切回自动兼容后可恢复。")
              : parameterMode === "passthrough" ? t("Chat 上游按原值接收 reasoning_effort，不按模型名改写档位。")
              : inherited
              ? t("当前为内置默认，修改后保存为该模型的自定义思考等级。")
              : t("未设置时沿用内置默认；清空全部档位即恢复内置。")}
          </p>
        </div>,
        document.body,
      ) : null}
    </div>
  );
}

// 模型行的拖动 ID 要稳定：原来用行号当 ID，排完序动画会对到别的行上。
type SortableModelWindowRow = ModelWindowRow & { sortId: string };
let nextModelRowSortId = 0;

function withModelRowSortId(row: ModelWindowRow, sortId?: string): SortableModelWindowRow {
  return { ...row, sortId: sortId ?? `model-row-${++nextModelRowSortId}` };
}

/** 把编辑中的模型行写回草稿（保存、诊断、未保存判断共用同一份序列化）。 */
function relayDraftWithModelRows(draft: RelayProfile, rows: ModelWindowRow[]): RelayProfile {
  const serializedRows = serializeModelWindowRows(rows, draft);
  const validSlugs = serializedRows.modelList.split("\n").map((slug) => slug.trim()).filter(Boolean);
  return {
    ...draft,
    modelList: serializedRows.modelList,
    modelWindows: serializedRows.modelWindows,
    modelAutoCompact: serializedRows.modelAutoCompact,
    modelMetadata: retainModelMetadataForSlugs(draft.modelMetadata, validSlugs),
    customHeaders: serializeRelayHeaders(draft.customHeaders || []),
    modelVlm: serializedRows.modelVlm,
  };
}

export function RelayProfileDetail({
  profile,
  poolEntry = null,
  relayFiles,
  form,
  isNew = false,
  initialAggregateMode = null,
  initialSection = null,
  onBack,
  onFormChange,
  onSaved,
  actions,
}: {
  profile: RelayProfile;
  /** 网关池里与该直连供应商对应的引用条目：有它在，弹窗里合并展示价格、限速和本地服务代理。 */
  poolEntry?: GatewayPoolEntry | null;
  relayFiles: RelayFilesResult | null;
  form: BackendSettings;
  isNew?: boolean;
  initialAggregateMode?: AggregateMode | null;
  /** 打开时直接跳到的设置（「Codex 连接 → 高级」里点某个供应商的独立代理进来）。 */
  initialSection?: "proxy" | null;
  onBack: () => void;
  onFormChange: (value: BackendSettings, expectedRevision?: string) => Promise<BackendSettings | null>;
  onSaved?: () => void;
  actions: Actions;
}) {
  const detailBodyRef = useRef<HTMLDivElement>(null);
  const [draft, setDraft] = useState<RelayProfile>(profile);
  const [commonDraft, setCommonDraft] = useState<{
    original: string;
    contents: string;
    context?: { original: string; contents: string };
  } | null>(null);
  const [extracting, setExtracting] = useState(false);
  const previewForm = commonDraft ? {
    ...form,
    relayCommonConfigContents: commonDraft.contents,
    relayContextConfigContents: commonDraft.context?.contents ?? form.relayContextConfigContents,
  } : form;
  const editCommon = (contents: string, extractedContext = "") => {
    if (savingDraft) return;
    const original = commonDraft?.original ?? form.relayCommonConfigContents;
    const context = extractedContext.trim() ? {
      original: commonDraft?.context?.original ?? form.relayContextConfigContents,
      contents: joinTomlSectionsRootFirst([previewForm.relayContextConfigContents, extractedContext]),
    } : commonDraft?.context;
    setCommonDraft(contents === original && !context ? null : { original, contents, context });
  };
  const [modelWindowRows, setModelWindowRows] = useState<SortableModelWindowRow[]>(() =>
    modelWindowRowsFromProfile(profile.modelList, profile.modelWindows || "", profile.modelVlm, profile.modelAutoCompact)
      .map((row) => withModelRowSortId(row)),
  );
  // 供应商独立代理、前缀稳定层按供应商 id 存在设置之外，也算进草稿：改了随「保存供应商」一起写，不再各自立即保存。
  const [proxyUrl, setProxyUrl] = useState("");
  const [savedProxy, setSavedProxy] = useState<{ url: string; configured: boolean }>({ url: "", configured: false });
  const [promptPrefix, setPromptPrefix] = useState(false);
  const [savedPromptPrefix, setSavedPromptPrefix] = useState(false);
  const [extrasLoadError, setExtrasLoadError] = useState("");
  const extrasTouchedRef = useRef({ proxy: false, prefix: false });
  // 网关池侧的价格、限速与本地服务代理：和本弹窗合在一起，随「保存供应商」统一保存。
  const [priceRows, setPriceRows] = useState<Record<string, PriceRow>>(() => (poolEntry ? initialPriceRows(poolEntry) : {}));
  const [priceCurrency, setPriceCurrency] = useState(() => (poolEntry ? initialPriceCurrency(poolEntry) : "USD"));
  const [savedPriceBaseline, setSavedPriceBaseline] = useState(() => (poolEntry
    ? JSON.stringify({ rows: initialPriceRows(poolEntry), currency: initialPriceCurrency(poolEntry) })
    : ""));
  const [gatewayProxyMode, setGatewayProxyMode] = useState<GatewayProxyMode>(() => gatewayProxyModeFromValue(poolEntry?.proxy));
  const [gatewayProxyInput, setGatewayProxyInput] = useState(() => gatewayProxyInputFromValue(poolEntry?.proxy));
  const [savedGatewayProxy, setSavedGatewayProxy] = useState(() => (poolEntry?.proxy ?? ""));
  const [limitRpm, setLimitRpm] = useState(() => (poolEntry?.keyRpm ? String(poolEntry.keyRpm) : ""));
  const [limitConcurrency, setLimitConcurrency] = useState(() => (poolEntry?.keyConcurrency ? String(poolEntry.keyConcurrency) : ""));
  const [savedLimits, setSavedLimits] = useState(() => ({
    rpm: poolEntry?.keyRpm ? String(poolEntry.keyRpm) : "",
    concurrency: poolEntry?.keyConcurrency ? String(poolEntry.keyConcurrency) : "",
  }));
  const gatewayTouchedRef = useRef({ price: false, proxy: false, limits: false });
  const lastPoolEntryIdRef = useRef<string | null>(poolEntry?.id ?? null);
  useEffect(() => {
    const entryId = poolEntry?.id ?? null;
    const switched = lastPoolEntryIdRef.current !== entryId;
    lastPoolEntryIdRef.current = entryId;
    if (switched) gatewayTouchedRef.current = { price: false, proxy: false, limits: false };
    if (!poolEntry) {
      setPriceRows({});
      setPriceCurrency("USD");
      setSavedPriceBaseline("");
      setGatewayProxyMode("system");
      setGatewayProxyInput("");
      setSavedGatewayProxy("");
      setLimitRpm("");
      setLimitConcurrency("");
      setSavedLimits({ rpm: "", concurrency: "" });
      return;
    }
    const nextRows = initialPriceRows(poolEntry);
    const nextCurrency = initialPriceCurrency(poolEntry);
    const nextPriceBaseline = JSON.stringify({ rows: nextRows, currency: nextCurrency });
    setSavedPriceBaseline(nextPriceBaseline);
    if (switched || !gatewayTouchedRef.current.price) {
      setPriceRows(nextRows);
      setPriceCurrency(nextCurrency);
    }
    const nextProxy = poolEntry.proxy ?? "";
    setSavedGatewayProxy(nextProxy);
    if (switched || !gatewayTouchedRef.current.proxy) {
      setGatewayProxyMode(gatewayProxyModeFromValue(nextProxy));
      setGatewayProxyInput(gatewayProxyInputFromValue(nextProxy));
    }
    const nextRpm = poolEntry.keyRpm ? String(poolEntry.keyRpm) : "";
    const nextConcurrency = poolEntry.keyConcurrency ? String(poolEntry.keyConcurrency) : "";
    setSavedLimits({ rpm: nextRpm, concurrency: nextConcurrency });
    if (switched || !gatewayTouchedRef.current.limits) {
      setLimitRpm(nextRpm);
      setLimitConcurrency(nextConcurrency);
    }
  }, [poolEntry]);
  // new-api 访问令牌（#2793 / #3330）：存在网关池里那条引用上，单独保存，不跟「保存供应商」走。
  const [accessSaving, setAccessSaving] = useState(false);
  const saveNewApiAccess = async (token: string | null, userId: string, clear: boolean): Promise<boolean> => {
    if (!poolEntry) return false;
    setAccessSaving(true);
    try {
      const result = await invoke<GatewayResult>("save_gateway_provider_newapi_access", { id: poolEntry.id, token, userId, clear });
      if (result.status !== "ok") {
        void actions.showMessage(clear ? t("清除访问令牌") : t("保存访问令牌"), t(result.message), "failed");
        return false;
      }
      publishGatewayPayload(result);
      return true;
    } catch (error) {
      void actions.showMessage(clear ? t("清除访问令牌") : t("保存访问令牌"), String(error), "failed");
      return false;
    } finally {
      setAccessSaving(false);
    }
  };
  const changePriceRow = (model: string, patch: Partial<PriceRow>) => {
    gatewayTouchedRef.current.price = true;
    setPriceRows((previous) => ({ ...previous, [model]: { ...(previous[model] ?? EMPTY_PRICE_ROW), ...patch } }));
  };
  const changePriceCurrency = (currency: string) => {
    gatewayTouchedRef.current.price = true;
    setPriceCurrency(currency);
    setPriceRows(previous => priceRowsWithCurrency(previous, currency));
  };
  const applyPriceMatches = (hits: Array<[string, PriceMatch]>) => {
    gatewayTouchedRef.current.price = true;
    setPriceRows(previous => applyPublicPrices(previous, hits));
  };
  const changeGatewayProxyMode = (mode: GatewayProxyMode) => {
    gatewayTouchedRef.current.proxy = true;
    setGatewayProxyMode(mode);
  };
  const changeGatewayProxyInput = (value: string) => {
    gatewayTouchedRef.current.proxy = true;
    setGatewayProxyInput(value);
  };
  const changeLimitRpm = (value: string) => {
    gatewayTouchedRef.current.limits = true;
    setLimitRpm(value);
  };
  const changeLimitConcurrency = (value: string) => {
    gatewayTouchedRef.current.limits = true;
    setLimitConcurrency(value);
  };
  useEffect(() => {
    let cancelled = false;
    extrasTouchedRef.current = { proxy: false, prefix: false };
    setProxyUrl("");
    setSavedProxy({ url: "", configured: false });
    setPromptPrefix(false);
    setSavedPromptPrefix(false);
    setExtrasLoadError("");
    if (isAggregateRelayProfile(profile)) return;
    const reportFailure = (error: unknown) => {
      if (!cancelled) setExtrasLoadError(errorText(error));
    };
    void invoke<{ status: string; message: string; proxyUrl?: string; configured?: boolean }>("load_relay_proxy", { profileId: profile.id })
      .then((result) => {
        if (cancelled) return;
        if (result.status !== "ok") return reportFailure(result.message);
        const url = result.proxyUrl || "";
        const configured = result.configured ?? Boolean(url.trim());
        setIndependentProxyConfigured(profile.id, configured);
        setSavedProxy({ url, configured });
        // 读回来之前已经开始改了：不覆盖用户的输入。
        if (!extrasTouchedRef.current.proxy) setProxyUrl(url);
      })
      .catch(reportFailure);
    void invoke<{ status: string; message: string; stabilizePromptPrefix?: boolean }>("load_relay_feature", { profileId: profile.id })
      .then((result) => {
        if (cancelled) return;
        if (result.status !== "ok") return reportFailure(result.message);
        const enabled = result.stabilizePromptPrefix === true;
        setSavedPromptPrefix(enabled);
        if (!extrasTouchedRef.current.prefix) setPromptPrefix(enabled);
      })
      .catch(reportFailure);
    return () => { cancelled = true; };
  }, [profile.id]);
  const changeProxyUrl = (value: string) => {
    extrasTouchedRef.current.proxy = true;
    setProxyUrl(value);
  };
  const changePromptPrefix = (value: boolean) => {
    extrasTouchedRef.current.prefix = true;
    setPromptPrefix(value);
  };
  const proxyChanged = !isAggregateRelayProfile(draft) && proxyUrl.trim() !== savedProxy.url.trim();
  const promptPrefixChanged = !isAggregateRelayProfile(draft) && promptPrefix !== savedPromptPrefix;
  const proxyProblem = isAggregateRelayProfile(draft) ? null : proxyAddressError(proxyUrl);
  const proxyError = proxyProblem ? t(proxyProblem) : null;
  // 从「高级」里的供应商代理列表进来：切到「请求」标签并聚焦代理输入框。
  const [activeTab, setActiveTab] = useState<RelayEditorTabId>(() => (initialSection === "proxy" ? "requests" : "basic"));
  useEffect(() => {
    setActiveTab(initialSection === "proxy" ? "requests" : "basic");
  }, [initialSection, profile.id]);
  useEffect(() => {
    if (initialSection !== "proxy" || activeTab !== "requests") return;
    const frame = requestAnimationFrame(() => detailBodyRef.current?.querySelector<HTMLElement>(".relay-field-proxy input, .relay-field-proxy [role=radio][aria-checked=true]")?.focus());
    return () => cancelAnimationFrame(frame);
  }, [activeTab, initialSection, profile.id]);
  const [doctorResult, setDoctorResult] = useState<ProviderDoctorResult | null>(null);
  const [doctorOpen, setDoctorOpen] = useState(false);
  const [doctorRunning, setDoctorRunning] = useState(false);
  const [testOpen, setTestOpen] = useState(false);
  const [savingDraft, setSavingDraft] = useState(false);
  const locked = savingDraft || extracting;
  const editingLocked = useRef(locked);
  editingLocked.current = locked;
  const changeProfile = (profile: RelayProfile) => {
    if (!editingLocked.current) setDraft(profile);
  };
  const [aggregateMode, setAggregateMode] = useState<AggregateMode | null>(() => {
    if (!isAggregateRelayProfile(profile)) return null;
    if (!isNew) return profile.aggregate?.modelAggregationEnabled === true ? "model" : "provider";
    // 从「故障转移 / 模型聚合」分页进入时类型已确定，不再弹选择器。
    return initialAggregateMode ?? null;
  });
  const isActive = !isNew && profile.id === form.activeRelayId;
  const profileUsesLiveFiles = relayProfileUsesLiveFiles(profile);
  // 最新快照和编辑基线都按保存时的方式序列化，覆盖 Key 列表、激活项和登录内容等所有字段。
  const loaded = useMemo(() => {
    const useLiveFiles = isActive && profileUsesLiveFiles && relayFiles;
    const liveDraft = isAggregateRelayProfile(profile)
      ? normalizeAggregateRelayProfile(profile, form)
      : deriveRelayProfileFromFiles(
          useLiveFiles
            ? {
              ...profile,
              configContents: relayFiles.configContents,
              authContents: relayAuthForLiveDraft(profile, relayFiles.authContents),
            }
            : profile,
        );
    const storedApiKey = useLiveFiles ? profile.apiKey.trim() : "";
    const nextDraft = useLiveFiles && !isAggregateRelayProfile(liveDraft)
      ? applyRelayProfilePatchToFiles(liveDraft, { apiKey: storedApiKey })
      : liveDraft;
    const rows = modelWindowRowsFromProfile(nextDraft.modelList, nextDraft.modelWindows || "", nextDraft.modelVlm, nextDraft.modelAutoCompact);
    const snapshot = relayDraftWithModelRows(nextDraft, rows);
    return { draft: nextDraft, rows, snapshot, serialized: JSON.stringify(snapshot) };
  }, [form, profile, isActive, profileUsesLiveFiles, relayFiles]);
  // 每次按键都会重算：relaySettingsWithDraft 要解析 TOML，模型行要序列化，按依赖缓存。
  const validationSettings = useMemo(() => relaySettingsWithDraft(form, profile.id, draft, isNew), [form, profile.id, draft, isNew]);
  const validationError = useMemo(() => relaySessionProviderValidation(draft)
    ?? (isAggregateRelayProfile(draft)
      ? aggregateRelayProfileValidation(draft)
      : relayModelRoutesSettingsValidation(validationSettings)), [draft, validationSettings]);
  const modelRowsError = useMemo(() => modelWindowRowsValidationMessage(modelWindowRowsValidationError(modelWindowRows)), [modelWindowRows]);
  // 请求头写错（名字非法、值里有换行）也挡住保存，和模型行错误一样就地写出原因。
  const headersError = useMemo(() => relayHeadersValidationMessage(draft.customHeaders || []), [draft.customHeaders]);
  const hasGatewayExtras = !isNew && !isAggregateRelayProfile(draft) && Boolean(poolEntry);
  const gatewayModels = useMemo(() => {
    if (!poolEntry) return [];
    const seen = new Set<string>();
    const list: string[] = [];
    for (const row of modelWindowRows) {
      const slug = modelSlugFromRowName(row.model.trim());
      if (slug && !seen.has(slug)) {
        seen.add(slug);
        list.push(slug);
      }
    }
    for (const model of poolEntry.models) {
      if (model && !seen.has(model)) {
        seen.add(model);
        list.push(model);
      }
    }
    return list;
  }, [modelWindowRows, poolEntry]);
  const gatewayPriceChanged = hasGatewayExtras
    && JSON.stringify({ rows: priceRows, currency: priceCurrency }) !== savedPriceBaseline;
  const gatewayProxyValue = gatewayProxyValueFromState(gatewayProxyMode, gatewayProxyInput);
  const gatewayProxyChanged = hasGatewayExtras && gatewayProxyValue !== savedGatewayProxy;
  const gatewayProxyError = hasGatewayExtras ? gatewayProxyErrorFromState(gatewayProxyMode, gatewayProxyInput) : "";
  const limitRpmValue = parseKeyLimit(limitRpm);
  const limitConcurrencyValue = parseKeyLimit(limitConcurrency);
  const limitsChanged = hasGatewayExtras
    && (limitRpm !== savedLimits.rpm || limitConcurrency !== savedLimits.concurrency);
  const limitsError = hasGatewayExtras && (Number.isNaN(limitRpmValue) || Number.isNaN(limitConcurrencyValue))
    ? t("上限要填正整数，留空表示不限")
    : "";
  const [pendingModelEdit, setPendingModelEdit] = useState(false);
  const [pendingUpstreamModels, setPendingUpstreamModels] = useState<string[] | null>(null);
  const effectiveModelWindowRows = useMemo(() => {
    if (!pendingUpstreamModels) return modelWindowRows;
    const keep = new Set(pendingUpstreamModels);
    const kept = modelWindowRows.filter((row) => !row.model.trim() || keep.has(row.model.trim()));
    const existing = new Set(kept.map((row) => row.model.trim()));
    const addedRows = pendingUpstreamModels
      .filter((model) => !existing.has(model))
      .map((model) => ({ model, window: "", autoCompact: "", imageHandling: "" as const }));
    return mergeModelWindowRows(kept, addedRows);
  }, [modelWindowRows, pendingUpstreamModels]);
  const blockingIssue = extrasLoadError || (pendingModelEdit && t("模型配置尚未保存，请先保存或取消该模型的修改。"))
    || validationError || modelRowsError || headersError || proxyError || gatewayProxyError || limitsError;
  const currentDraft = useMemo(() => relayDraftWithModelRows(draft, effectiveModelWindowRows), [draft, effectiveModelWindowRows]);
  const draftWithModelRows = (refreshProxy = false) => {
    const imageRoutingChanged = imagePreprocessingEnabled(profile) !== imagePreprocessingEnabled(currentDraft);
    return (refreshProxy || imageRoutingChanged) && !isAggregateRelayProfile(currentDraft)
      ? applyRelayProfilePatchToFiles(currentDraft, { baseUrl: currentDraft.baseUrl }, { allowGenerateFiles: isNew })
      : currentDraft;
  };
  // 「有未保存修改」：整份草稿（名称、地址、Key、协议、请求头、文件、网关价格 / 限速 / 代理……）和打开时的基线比，
  // 不只比模型行；基线在载入 / 外部更新草稿时重设。
  const baselineDraftRef = useRef(loaded.snapshot);
  const currentDraftJson = useMemo(() => JSON.stringify(currentDraft), [currentDraft]);
  const profileDraftChanged = currentDraftJson !== JSON.stringify(baselineDraftRef.current) || proxyChanged || promptPrefixChanged || Boolean(commonDraft);
  const hasUnsavedChanges = pendingModelEdit || profileDraftChanged || gatewayPriceChanged || gatewayProxyChanged || limitsChanged;
  const lastLoadedId = useRef<string | null>(null);
  useEffect(() => {
    if (lastLoadedId.current === profile.id && (hasUnsavedChanges || locked)) return;
    lastLoadedId.current = profile.id;
    baselineDraftRef.current = loaded.snapshot;
    setCommonDraft(null);
    setDraft(loaded.draft);
    setModelWindowRows(loaded.rows.map(row => withModelRowSortId(row)));
  }, [profile.id, loaded.serialized, hasUnsavedChanges, locked]);

  const mergedDraftForSave = (refreshProxy = false) => {
    const edited = draftWithModelRows(refreshProxy);
    if (isNew) return edited;
    const merged = mergeRelayProfileEdits(edited, baselineDraftRef.current, loaded.snapshot);
    if (!merged) {
      void actions.showMessage(t("保存供应商"), t("供应商配置已变更。请保留需要的草稿，再返回列表重新打开。"), "failed");
    }
    return merged;
  };
  const extractCommon = async () => {
    if (locked) return;
    const merged = mergedDraftForSave();
    if (!merged) return;
    setExtracting(true);
    try {
      const extracted = await actions.extractRelayCommonConfig(merged.configContents || "");
      if (!extracted) return;
      const split = splitContextConfigText(extracted.commonConfigContents || "");
      if (!split.common.trim() && !split.context.trim()) {
        await actions.showMessage(t("通用配置文件"), t("当前供应商 config.toml 里没有可提取的通用配置。"), "failed");
        return;
      }
      // 提取只改草稿。保留编辑基线，确认保存时再合并最新账号和 Key。
      editCommon(split.common, split.context);
      setDraft(current => ({ ...current, configContents: extracted.profileConfigContents }));
    } finally {
      setExtracting(false);
    }
  };
  const prepareCommonDraft = async (next: BackendSettings) => {
    if (!commonDraft) return next;
    // 独立模板页也用这个命令检查 TOML 并清理跟随旧模板的副本。只接受同一版本的结果。
    const current = normalizeSettings(await invoke<BackendSettings>("read_relay_common_config", { draft: commonDraft.contents }));
    if (current.revision !== form.revision || current.relayCommonConfigContents !== commonDraft.original
      || (commonDraft.context && current.relayContextConfigContents !== commonDraft.context.original)) {
      throw new Error(t("设置版本已变化，草稿无法保存。请重新打开编辑。"));
    }
    return rebaseSettingsEdits(next, form, current);
  };
  const saveDraft = async () => {
    if (locked) return;
    // 配置有误不再静默 return：把原因弹出来（按钮也不再因此禁用，见头部那一行提示）。
    if (isNew && isAggregateRelayProfile(draft) && aggregateMode === null) {
      void actions.showMessage(t("保存供应商"), t("先选择聚合类型（模型聚合 / 故障转移）再保存。"), "failed");
      return;
    }
    if (blockingIssue) {
      void actions.showMessage(t("保存供应商"), blockingIssue, "failed");
      return;
    }
    setSavingDraft(true);
    // 代理决定这个供应商是否经本地代理转发：先按改后的代理重算配置文件，写入失败或取消时还原。
    const proxyConfiguredNow = Boolean(proxyUrl.trim()) || (savedProxy.configured && !savedProxy.url.trim());
    if (proxyChanged) setIndependentProxyConfigured(profile.id, proxyConfiguredNow);
    const linkedProxy = proxyChanged && gatewayProxyChanged && poolEntry
      ? { id: poolEntry.id, proxy: gatewayProxyValue, previousProxy: savedGatewayProxy, previousDirect: savedProxy.url }
      : null;
    let proxySaved = !proxyChanged;
    let writtenProxy: { profileId: string; url: string; configured: boolean } | undefined;
    try {
      const draftWithWindows = mergedDraftForSave(proxyChanged);
      if (!draftWithWindows) return;
      const normalizedDraft = isAggregateRelayProfile(draftWithWindows) ? normalizeAggregateRelayProfile(draftWithWindows, form) : deriveRelayProfileFromFiles(draftWithWindows);
      let next = normalizeSettings(isNew
        ? addRelayProfile(previewForm, normalizedDraft)
        : updateRelayProfile(previewForm, profile.id, normalizedDraft));
      if (commonDraft) next = await prepareCommonDraft(next);
      // 校验的是保存后的整份设置：别的供应商有问题也存不了，弹出原因并点名是哪一个，不再静默不动。
      const settingsValidationError = relaySettingsValidationForSave(next, normalizedDraft.id);
      if (settingsValidationError) {
        void actions.showMessage(t("保存供应商"), settingsValidationError, "failed");
        return;
      }
      const activeLiveBaseUrl = codexBaseUrlFromConfig(
        relayFiles?.configContents ?? profile.configContents,
      );
      const requiresRestart = isActive && modelRouteSaveRequiresRestart(
        normalizeSettings(form),
        next,
        activeLiveBaseUrl,
      );
      if (requiresRestart && !(await appConfirm(t("此请求设置需要启动本地协议代理。保存后将立即重启 Codex，使设置安全生效。是否继续？"), { title: t("需要重启 Codex"), confirmText: t("保存并重启") }))) {
        return;
      }
      if (promptPrefixChanged) {
        const result = await invoke<{ status: string; message: string }>("set_relay_feature", { profileId: normalizedDraft.id, stabilizePromptPrefix: promptPrefix });
        if (result.status !== "ok") {
          void actions.showMessage(t("前缀稳定层"), t(result.message), "failed");
          return;
        }
        setSavedPromptPrefix(promptPrefix);
      }
      // 同时编辑两份代理时，由后端在一次操作中校验和保存。
      if (hasGatewayExtras && poolEntry && (gatewayPriceChanged || (gatewayProxyChanged && !linkedProxy))) {
        const serializedPrice = gatewayPriceChanged ? serializePriceRows(priceRows, priceCurrency) : null;
        const result = await invoke<GatewayResult>("save_gateway_provider_extras", {
          id: poolEntry.id,
          price: serializedPrice ? serializedPrice.price : (poolEntry.price ?? null),
          modelPrices: serializedPrice ? serializedPrice.modelPrices : null,
          proxy: gatewayProxyChanged && !linkedProxy ? gatewayProxyValue : (poolEntry.proxy ?? ""),
        });
        if (result.status !== "ok") {
          void actions.showMessage(gatewayProxyChanged && !gatewayPriceChanged ? t("保存代理") : t("保存价格"), t(result.message), "failed");
          return;
        }
        publishGatewayPayload(result);
        gatewayTouchedRef.current.price = false;
        setSavedPriceBaseline(JSON.stringify({ rows: priceRows, currency: priceCurrency }));
        if (!linkedProxy) {
          gatewayTouchedRef.current.proxy = false;
          setSavedGatewayProxy(gatewayProxyChanged ? gatewayProxyValue : (poolEntry.proxy ?? ""));
        }
      }
      if (hasGatewayExtras && poolEntry && limitsChanged) {
        const result = await invoke<GatewayResult>("save_gateway_provider_limits", {
          id: poolEntry.id,
          rpm: limitRpmValue,
          concurrency: limitConcurrencyValue,
        });
        if (result.status !== "ok") {
          void actions.showMessage(t("保存限速"), t(result.message), "failed");
          return;
        }
        publishGatewayPayload(result);
        gatewayTouchedRef.current.limits = false;
        setSavedLimits({ rpm: limitRpm, concurrency: limitConcurrency });
      }
      if (!isNew && !profileDraftChanged && (gatewayPriceChanged || gatewayProxyChanged || limitsChanged)) {
        onSaved?.();
        return;
      }
      if (proxyChanged) {
        const result = await invoke<{ status: string; message: string; proxyUrl?: string; configured?: boolean }>("set_relay_proxy", {
          profileId: normalizedDraft.id, proxyUrl, linkedProxy, expectedProxy: savedProxy.url,
        });
        if (result.status !== "ok") {
          void actions.showMessage(t("供应商独立代理"), t(result.message), "failed");
          return;
        }
        const url = result.proxyUrl ?? proxyUrl.trim();
        writtenProxy = { profileId: normalizedDraft.id, url, configured: result.configured ?? Boolean(url) };
        setIndependentProxyConfigured(normalizedDraft.id, writtenProxy.configured);
      }
      const savedSettings = await onFormChange(next, commonDraft ? next.revision ?? "" : undefined);
      if (!savedSettings) return;
      if (writtenProxy) {
        proxySaved = true;
        setSavedProxy({ url: writtenProxy.url, configured: writtenProxy.configured });
        if (linkedProxy) {
          gatewayTouchedRef.current.proxy = false;
          setSavedGatewayProxy(gatewayProxyValue);
          void refreshGateway();
        }
      }
      baselineDraftRef.current = normalizedDraft;
      setCommonDraft(null);
      if (requiresRestart) {
        const restarted = await actions.restart(true);
        if (!restarted) return;
        onSaved?.();
        return;
      }
      const savedProfile = savedSettings.relayProfiles.find((candidate) => candidate.id === normalizedDraft.id)
        ?? normalizedDraft;
      if (isActive && savedSettings.relayProfilesEnabled && relayProfileUsesLiveFiles(savedProfile)) {
        await actions.switchRelayProfile(savedSettings, savedSettings.activeRelayId);
      }
      onSaved?.();
    } catch (error) {
      void actions.showMessage(t("保存供应商"), errorText(error), "failed");
    } finally {
      if (!proxySaved && writtenProxy) {
        try {
          const result = await invoke<{ status: string; message: string }>("set_relay_proxy", {
            profileId: writtenProxy.profileId,
            proxyUrl: savedProxy.url,
            expectedProxy: writtenProxy.url,
            linkedProxy: linkedProxy && {
              id: linkedProxy.id, proxy: savedGatewayProxy, previousProxy: gatewayProxyValue, previousDirect: writtenProxy.url,
            },
          });
          if (result.status !== "ok") throw new Error(result.message);
        } catch (error) {
          void actions.showMessage(t("供应商独立代理"), errorText(error), "failed");
        }
        if (linkedProxy) void refreshGateway();
      }
      if (!proxySaved) setIndependentProxyConfigured(profile.id, savedProxy.configured);
      setSavingDraft(false);
    }
  };
  const switchDraft = async () => {
    if (isNew || locked || blockingIssue) return;
    const draftWithWindows = mergedDraftForSave();
    if (!draftWithWindows) return;
    const normalizedDraft = isAggregateRelayProfile(draftWithWindows) ? normalizeAggregateRelayProfile(draftWithWindows, form) : deriveRelayProfileFromFiles(draftWithWindows);
    const previousActiveRelayId = form.activeRelayId;
    const next = syncLegacyRelayFields({
      ...previewForm,
      relayProfiles: form.relayProfiles.map((item) => (item.id === profile.id ? normalizedDraft : item)),
      activeRelayId: profile.id,
    });
    setSavingDraft(true);
    try {
      const prepared = commonDraft ? await prepareCommonDraft(next) : next;
      if (await actions.switchRelayProfile(prepared, previousActiveRelayId)) setCommonDraft(null);
    } catch (error) {
      void actions.showMessage(t("供应商切换"), errorText(error), "failed");
    } finally {
      setSavingDraft(false);
    }
  };
  const runProviderDoctor = async () => {
    setDoctorOpen(true);
    setDoctorRunning(true);
    setDoctorResult(null);
    const draftWithWindows = draftWithModelRows();
    const result = await actions.diagnoseRelayProfile(deriveRelayProfileFromFiles(draftWithWindows));
    setDoctorResult(result);
    setDoctorRunning(false);
  };
  const aggregateProfile = isAggregateRelayProfile(draft);
  const aggregateModeRequired = isNew && aggregateProfile && aggregateMode === null;
  const selectAggregateMode = (mode: AggregateMode) => {
    if (!aggregateProfile) return;
    setAggregateMode(mode);
    setDraft(aggregateProfileForMode(draft, form, mode));
  };
  const showApiFields = relayEditorMode(draft) !== "official";
  const showDoctor = !aggregateProfile && showApiFields;
  const showModelTest = hasGatewayExtras && showApiFields && Boolean(poolEntry?.baseUrl.trim());
  const effectiveTab: RelayEditorTabId = (!showApiFields && activeTab === "requests")
    || (!hasGatewayExtras && (activeTab === "price" || activeTab === "limits"))
    ? "basic"
    : activeTab;
  const modelsTabIssue = Boolean(
    modelRowsError || (!aggregateProfile && relayModelRoutesSettingsValidation(validationSettings)),
  );
  const requestsTabIssue = Boolean(headersError || proxyError || gatewayProxyError || relaySessionProviderValidation(draft));
  const limitsTabIssue = Boolean(limitsError);
  const detailStatus = aggregateProfile
    ? aggregateModeRequired
      ? t("先选择类型")
      : draft.aggregate?.modelAggregationEnabled === true
        ? t("模型聚合：模型固定绑定供应商")
        : t("故障转移：按策略分配请求")
    : relayProfileEditorStatus(draft, form, isNew);
  const modalTitle = draft.name || (aggregateProfile ? t("未命名聚合供应商") : t("未命名供应商"));
  const titleId = useId();
  const { backdropProps, dialogProps, requestClose } = useModalShell<HTMLDivElement>({
    onClose: () => { if (!locked) onBack(); },
    dirty: !locked && hasUnsavedChanges,
    labelledBy: titleId,
    active: !doctorOpen && !testOpen,
  });
  const showTabs = !aggregateModeRequired && !aggregateProfile;
  const tabs = relaySectionLinks(showApiFields, hasGatewayExtras, {
    models: modelsTabIssue,
    requests: requestsTabIssue,
    limits: limitsTabIssue,
  });
  return (
    <>
      {createPortal(
        <div className="gw-modal-backdrop gw-portal" {...backdropProps} inert={locked}>
          <div
            {...dialogProps}
            className="pf-modal relay-edit-modal"
            data-tab={showTabs ? effectiveTab : undefined}
            data-tabbed={showTabs ? "true" : undefined}
            key={profile.id}
          >
            <header className="pf-head">
              <Avatar baseUrl={draft.baseUrl} name={modalTitle} />
              <div>
                <strong id={titleId}>{modalTitle}</strong>
                <small>{hasUnsavedChanges ? `${detailStatus} · ${t("有未保存修改")}` : detailStatus}</small>
              </div>
              <button aria-label={t("关闭")} className="pf-icon" onClick={() => void requestClose()} type="button">
                <X />
              </button>
            </header>
            {showTabs ? (
              <nav aria-label={t("供应商设置分区")} className="pf-tabs" role="tablist">
                {tabs.map((tab) => {
                  const active = effectiveTab === tab.id;
                  return (
                    <button
                      aria-selected={active}
                      data-active={active}
                      data-issue={tab.issue ? "true" : undefined}
                      key={tab.id}
                      onClick={() => {
                        if (pendingModelEdit && !active) {
                          void actions.showMessage(t("保存供应商"), t("模型配置尚未保存，请先保存或取消该模型的修改。"), "failed");
                          return;
                        }
                        setActiveTab(tab.id);
                      }}
                      role="tab"
                      type="button"
                    >
                      {tab.label}
                      {tab.issue ? <span className="relay-tab-issue-dot" aria-label={t("需要检查")} /> : null}
                    </button>
                  );
                })}
              </nav>
            ) : null}
            <div className="pf-body relay-edit-modal-body" ref={detailBodyRef}>
              {aggregateModeRequired ? (
                <AggregateModeChooser onSelect={selectAggregateMode} />
              ) : !aggregateProfile && effectiveTab === "price" && poolEntry ? (
                <>
                  <ProviderPriceFields
                    baseUrl={draft.baseUrl || poolEntry.baseUrl}
                    currency={priceCurrency}
                    models={gatewayModels}
                    onApplyMatches={applyPriceMatches}
                    onChangeCurrency={changePriceCurrency}
                    onChangeRow={changePriceRow}
                    rows={priceRows}
                  />
                  <ProviderNewApiAccessField busy={accessSaving || savingDraft} entry={poolEntry} onSave={saveNewApiAccess} variant="section" />
                </>
              ) : !aggregateProfile && effectiveTab === "limits" && poolEntry ? (
                <ProviderLimitsFields
                  concurrency={limitConcurrency}
                  onChangeConcurrency={changeLimitConcurrency}
                  onChangeRpm={changeLimitRpm}
                  rpm={limitRpm}
                />
              ) : !aggregateProfile && effectiveTab === "config-preview" ? (
                <RelayFileEditors
                  contextProfile={profile}
                  profile={draft}
                  form={previewForm}
                  isActive={isActive}
                  profileId={profile.id}
                  onCommonChange={editCommon}
                  onExtract={extractCommon}
                  onProfileChange={changeProfile}
                />
              ) : (
                <RelayProfileEditor
                  activeTab={effectiveTab === "config-preview" || effectiveTab === "price" || effectiveTab === "limits" ? "basic" : effectiveTab}
                  gatewayProxy={hasGatewayExtras ? {
                    mode: gatewayProxyMode,
                    value: gatewayProxyInput,
                    error: gatewayProxyError,
                    onChangeMode: changeGatewayProxyMode,
                    onChangeValue: changeGatewayProxyInput,
                  } : undefined}
                  profile={draft}
                  form={form}
                  isNew={isNew}
                  locked={locked}
                  proxy={{ value: proxyUrl, error: proxyError, onChange: changeProxyUrl }}
                  promptPrefix={{ value: promptPrefix, onChange: changePromptPrefix }}
                  onProfileChange={changeProfile}
                  actions={actions}
                  modelWindowRows={modelWindowRows}
                  setModelWindowRows={rows => { if (!editingLocked.current) setModelWindowRows(rows); }}
                  onPendingModelEditChange={setPendingModelEdit}
                  onPendingUpstreamModelsChange={setPendingUpstreamModels}
                  gatewayProviderId={poolEntry?.id}
                  gatewayProviderBaseUrl={poolEntry?.baseUrl}
                />
              )}
            </div>
            <footer className="pf-foot relay-edit-modal-foot">
              <div className="relay-edit-modal-foot-left">
                {showModelTest ? (
                  <Button onClick={() => setTestOpen(true)} size="sm" type="button" variant="secondary">
                    <Zap className="h-3.5 w-3.5" />
                    {t("测试")}
                  </Button>
                ) : null}
                {showDoctor ? (
                  <Button disabled={doctorRunning} onClick={() => void runProviderDoctor()} size="sm" type="button" variant="secondary">
                    <Stethoscope className="h-3.5 w-3.5" />
                    {doctorRunning ? t("诊断中") : t("诊断供应商")}
                  </Button>
                ) : null}
                {aggregateProfile ? (
                  <UiBadge variant="secondary">{aggregateModeRequired ? t("聚合")
                    : draft.aggregate?.modelAggregationEnabled === true ? t("模型聚合") : t("故障转移")}</UiBadge>
                ) : isNew || form.activeRelayId === CODEX_GATEWAY_RELAY_ID ? null : (
                  // 网关接管期间（从多开页进来编辑）不给「设为当前」：切走会绕过「断开并还原」（#2801）。
                  <Button
                    disabled={locked || actions.relaySwitching}
                    onClick={switchDraft}
                    size="sm"
                    title={!form.relayProfilesEnabled ? t("供应商配置总开关已关闭，点击后按提示开启") : actions.relaySwitching ? t("供应商切换中") : undefined}
                    type="button"
                    variant="secondary"
                  >
                    {actions.relaySwitching ? t("切换中") : draft.id === form.activeRelayId ? t("使用中") : t("设为当前")}
                  </Button>
                )}
              </div>
              <span className="pf-error" role={blockingIssue ? "alert" : undefined}>
                {blockingIssue || ""}
              </span>
              <Button onClick={() => void requestClose()} size="sm" type="button" variant="secondary">
                {t("取消")}
              </Button>
              <Button
                // 配置有误时也让人点：点一下把原因弹出来，比一个点不动的按钮清楚。
                disabled={locked}
                onClick={() => void saveDraft()}
                size="sm"
                title={aggregateModeRequired ? t("先选择类型") : blockingIssue || t("保存")}
                type="button"
              >
                <Save className="h-3.5 w-3.5" />
                {savingDraft ? t("保存中") : t("保存供应商")}
              </Button>
            </footer>
          </div>
        </div>,
        document.body,
      )}
      {testOpen && poolEntry ? (
        <ProviderTestDialog
          entry={{ ...poolEntry, models: gatewayModels.length ? gatewayModels : poolEntry.models }}
          keyId={null}
          onClose={() => setTestOpen(false)}
        />
      ) : null}
      {doctorOpen ? (
        <ProviderDoctorModal
          result={doctorResult}
          running={doctorRunning}
          onClose={() => {
            if (!doctorRunning) setDoctorOpen(false);
          }}
        />
      ) : null}
    </>
  );
}

type SortableModelWindowEntryProps = {
  id: string;
  children: (sortable: ReturnType<typeof useSortable>) => ReactNode;
};

function SortableModelWindowEntry({ id, children }: SortableModelWindowEntryProps) {
  const sortable = useSortable({ id });
  const style: CSSProperties = {
    transform: CSS.Transform.toString(sortable.transform),
    transition: sortable.isDragging ? "none" : sortable.transition ?? "transform 200ms ease",
  };

  return (
    <div
      className={`relay-model-entry ${sortable.isDragging ? "dragging" : ""}`}
      ref={sortable.setNodeRef}
      style={style}
    >
      {children(sortable)}
    </div>
  );
}

type RelayEditorTabId = "basic" | "models" | "requests" | "price" | "limits" | "advanced" | "config-preview";

/// 编辑弹窗顶部分区标签页。
function relaySectionLinks(
  showApiFields: boolean,
  hasGatewayExtras: boolean,
  issues?: { models?: boolean; requests?: boolean; limits?: boolean },
): Array<{ id: RelayEditorTabId; label: string; issue?: boolean }> {
  const tabs: Array<{ id: RelayEditorTabId; label: string; issue?: boolean }> = [
    { id: "basic", label: t("常规") },
    { id: "models", label: t("模型"), issue: issues?.models },
  ];
  if (showApiFields) {
    tabs.push({ id: "requests", label: t("请求"), issue: issues?.requests });
  }
  if (hasGatewayExtras) {
    tabs.push(
      { id: "price", label: t("价格") },
      { id: "limits", label: t("限速"), issue: issues?.limits },
    );
  }
  tabs.push(
    { id: "advanced", label: t("更多选项") },
    { id: "config-preview", label: t("配置预览") },
  );
  return tabs;
}

function RelayFold({ title, children, className = "", bodyClassName = "", issue, sectionId, defaultOpen = false }: {
  title: string;
  children: ReactNode;
  className?: string;
  bodyClassName?: string;
  issue?: string | null;
  sectionId?: string;
  defaultOpen?: boolean;
}) {
  const preferenceKey = sectionId ? `codex-plus-relay-fold:${sectionId}` : null;
  const [open, setOpen] = useState(() => {
    if (issue) return true;
    try {
      const stored = preferenceKey ? window.localStorage.getItem(preferenceKey) : null;
      if (stored === "true" || stored === "false") return stored === "true";
    } catch {
      // 无法使用本地存储时仍可展开、编辑并保存供应商草稿。
    }
    return defaultOpen;
  });
  const previousIssue = useRef(issue);
  useEffect(() => {
    // 同一项错误更新文字时不抢回用户刚收起的面板，新出现的错误才展开。
    if (issue && !previousIssue.current) setOpen(true);
    previousIssue.current = issue;
  }, [issue]);
  return (
    <details className={`relay-fold ${className}`.trim()} data-section={sectionId} open={open} onToggle={(event) => {
      const next = event.currentTarget.open;
      if (next === open) return;
      setOpen(next);
      if (preferenceKey) {
        try { window.localStorage.setItem(preferenceKey, String(next)); } catch { /* 偏好不可写不影响编辑。 */ }
      }
    }}>
      <summary className="relay-fold-summary">
        <ChevronDown aria-hidden="true" className="relay-fold-chevron h-4 w-4" />
        <strong>{title}</strong>
        {issue ? <span className="relay-fold-issue" title={issue}>{t("需要检查")}</span> : null}
      </summary>
      <div className={`relay-fold-body ${bodyClassName}`.trim()}>{children}</div>
    </details>
  );
}

// 模型行级内置元数据索引：窗口/压缩用于回填，「思考等级」列用作内置初值。
type BuiltinMetadataIndexEntry = {
  source: string;
  context_window: unknown;
  auto_compact_token_limit: unknown;
  supported_reasoning_levels?: unknown;
};

function RelayProfileEditor({
  activeTab,
  gatewayProxy,
  profile,
  form,
  isNew = false,
  locked = false,
  proxy,
  promptPrefix,
  onProfileChange,
  actions,
  modelWindowRows,
  setModelWindowRows: changeModelWindowRows,
  onPendingModelEditChange,
  onPendingUpstreamModelsChange,
  gatewayProviderId,
  gatewayProviderBaseUrl,
}: {
  activeTab: "basic" | "models" | "requests" | "advanced";
  /** 聚合模式下本地服务转发给这家供应商的代理。 */
  gatewayProxy?: {
    mode: GatewayProxyMode;
    value: string;
    error: string;
    onChangeMode: (mode: GatewayProxyMode) => void;
    onChangeValue: (value: string) => void;
  };
  profile: RelayProfile;
  form: BackendSettings;
  isNew?: boolean;
  locked?: boolean;
  /** 供应商独立代理：草稿的一部分，随「保存供应商」写入。 */
  proxy: { value: string; error: string | null; onChange: (value: string) => void };
  /** 前缀稳定层开关：同上。 */
  promptPrefix: { value: boolean; onChange: (value: boolean) => void };
  onProfileChange: (value: RelayProfile) => void;
  actions: Actions;
  modelWindowRows: SortableModelWindowRow[];
  setModelWindowRows: (value: SortableModelWindowRow[]) => void;
  onPendingModelEditChange?: (pending: boolean) => void;
  onPendingUpstreamModelsChange?: (models: string[] | null) => void;
  /** 这家供应商在共享池里的标识：模型「验证档位」用它读已保存的配置；未保存时为空。 */
  gatewayProviderId?: string;
  /** 共享池里的地址：纯直连（官方登录）没有可探测的共享地址，不露验证入口。 */
  gatewayProviderBaseUrl?: string;
}) {
  const [vlmTestOpen, setVlmTestOpen] = useState(false);
  const gatewayState = useSyncExternalStore(subscribeGatewayState, getGatewayState);
  const vlmProviderOptions = useMemo(() => {
    const options: Array<{ value: string; label: string }> = [
      { value: "", label: t("自定义连接（手动填写地址与 Key）") },
    ];
    const seen = new Set<string>();
    for (const entry of gatewayState.payload?.pool ?? []) {
      if (!entry.id || entry.protocol === "gemini" || seen.has(entry.id)) continue;
      seen.add(entry.id);
      options.push({
        value: entry.id,
        label: `${entry.name}（${t("共享")} · ${relayProtocolShortLabel(entry.protocol)}）`,
      });
    }
    for (const item of form.relayProfiles) {
      if (
        !item.id
        || item.id === CODEX_GATEWAY_RELAY_ID
        || isAggregateRelayProfile(item)
        || relayEditorMode(item) === "official"
        || item.protocol === "gemini"
        || seen.has(item.id)
      ) continue;
      seen.add(item.id);
      options.push({
        value: item.id,
        label: `${item.name}（${t("直连")} · ${relayProtocolShortLabel(item.protocol)}）`,
      });
    }
    const currentId = (profile.vlmProviderId || "").trim();
    if (currentId && !seen.has(currentId)) {
      options.push({
        value: currentId,
        label: tf("已选供应商（{0}）", [currentId]),
      });
    }
    return options;
  }, [form.relayProfiles, gatewayState.payload?.pool, profile.vlmProviderId]);
  const vlmUsesProvider = Boolean((profile.vlmProviderId || "").trim());
  // 同一时间只展开一个模型的「验证档位」面板（同时跑两个验证会互相中止）。
  const [verifyModel, setVerifyModel] = useState<string | null>(null);
  const [modelSearch, setModelSearch] = useState("");
  // 「高级兼容选项」分组：null = 用户没手动开合过，按是否有开启项决定。
  const [compatOpen, setCompatOpen] = useState<boolean | null>(null);
  // 只在后端实际生效的协议和模式下显示「本地压缩缓存复用」，切换协议前留下的开启值也不计入。
  const showLocalCompaction = localCompactionPromptAtEndEnabled({ ...profile, localCompactionPromptAtEnd: true });
  const compatEnabledCount = [
    profile.standardOpenaiProtocol,
    promptPrefix.value,
    profile.webSearchHistoryCompat,
    showLocalCompaction && profile.localCompactionPromptAtEnd === true,
    profile.trustUpstreamCatalogLite === true,
    profile.strictResponsesReasoning === true,
    profile.stripImageGenerationTool === true,
    profile.stripResponsesImageDetail === true,
    profile.stripResponsesOutputEncryptedContent === true,
    Boolean(profile.imageCompress),
    profile.zstdRequestCompression === true,
    profile.disableToolSearch === true,
    profile.pureApiImageGeneration === true,
  ].filter(Boolean).length;
  const useCommonConfig = profile.useCommonConfig !== false;
  const [activeImportDraft, setActiveImportDraft] = useState<ActiveImportDraft | null>(null);
  const [metadataImportError, setMetadataImportError] = useState("");
  const [builtinMatch, setBuiltinMatch] = useState<BuiltinModelMetadataMatch | null>(null);
  const [builtinMatchSlug, setBuiltinMatchSlug] = useState("");
  const [builtinQueryState, setBuiltinQueryState] = useState<BuiltinMetadataQueryState | null>(null);
  const [importPrefillSource, setImportPrefillSource] = useState<"builtin" | "existing" | null>(null);
  const [builtinIndex, setBuiltinIndex] = useState<Map<string, BuiltinMetadataIndexEntry>>(new Map());
  const modelSensors = useSensors(
    useSensor(PointerSensor, {
      activationConstraint: { distance: 8 },
    }),
    useSensor(KeyboardSensor, {
      coordinateGetter: sortableKeyboardCoordinates,
    }),
  );
  // 面板内置查询的请求代数：begin/rematch 是命令式调用（没有 effect cleanup
  // 的 cancelled 通道），响应返回时代数不匹配即丢弃全部 setState——防止迟到
  // 响应把已取消的面板重新打开，或覆盖用户改名后的新查询结果。
  const builtinQuerySeqRef = useRef(0);
  const setModelWindowRows = (rows: SortableModelWindowRow[]) => {
    builtinQuerySeqRef.current++;
    changeModelWindowRows(rows);
  };
  useEffect(() => () => { builtinQuerySeqRef.current++; }, [profile.id, modelWindowRows, activeImportDraft, locked]);
  const queryBuiltinCommand = async <T,>(command: string, args?: Record<string, unknown>): Promise<T | null> => {
    try { return await invoke<T>(command, args); } catch (error) {
      // 索引只影响行级标记与便利回填（失败是假阴性、不产错误数据），可诊断即可。
      console.warn(`[Codex++] ${command} 查询失败`, error);
      return null;
    }
  };
  useEffect(() => {
    let cancelled = false;
    void (async () => {
      const result = await queryBuiltinCommand<{ entries: Array<BuiltinMetadataIndexEntry & { slug: string }> }>("builtin_model_metadata_index");
      if (cancelled || !result?.entries) return;
      const map = new Map<string, BuiltinMetadataIndexEntry>();
      for (const entry of result.entries) {
        map.set(modelMetadataKey(entry.slug), {
          source: entry.source,
          context_window: entry.context_window,
          auto_compact_token_limit: entry.auto_compact_token_limit,
          supported_reasoning_levels: entry.supported_reasoning_levels,
        });
      }
      setBuiltinIndex(map);
    })();
    return () => { cancelled = true; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  // 导入区打开期间模型名被修改：标签与内置预填实时跟随新名字（覆盖
  // 「创建模型后改名」「编辑模型名」场景，而不是沿用旧名字的匹配结果）。
  // 面板身份只用 draft.index；行已删除时回退打开面板时的行名兜底。
  const activeImportSlug = activeImportDraft
    ? modelWindowRows[activeImportDraft.index]?.model.trim() ?? activeImportDraft.originalSlug
    : "";
  const pendingModelEdit = Boolean(activeImportDraft && activeImportDraft.document !== activeImportDraft.originalDocument);
  useEffect(() => {
    onPendingModelEditChange?.(pendingModelEdit);
    return () => onPendingModelEditChange?.(false);
  }, [pendingModelEdit, onPendingModelEditChange]);
  const blockPendingModelEdit = () => {
    if (!pendingModelEdit) return false;
    void actions.showMessage(t("保存供应商"), t("模型配置尚未保存，请先保存或取消该模型的修改。"), "failed");
    return true;
  };
  const metadataImportTarget = activeImportDraft;
  const metadataImportDocument = activeImportDraft?.document ?? "";
  const metadataImportPreview = activeImportDraft?.preview ?? null;
  const setMetadataImportDocument = (document: string) =>
    setActiveImportDraft((draft) => draft ? updateActiveImportDraft(draft, { document }) : draft);
  const setMetadataImportPreview = (preview: ImportedModelMetadata | null) =>
    setActiveImportDraft((draft) => draft ? updateActiveImportDraft(draft, { preview }) : draft);
  useEffect(() => {
    if (locked || !metadataImportTarget || !activeImportSlug || activeImportSlug === builtinMatchSlug) return;
    const querySeq = ++builtinQuerySeqRef.current;
    let cancelled = false;
    void (async () => {
      let match: BuiltinModelMetadataMatch | null = null;
      try {
        const result = await invoke<BuiltinModelMetadataMatch>("query_builtin_model_metadata", { slug: activeImportSlug });
        // 迟到响应守卫：改名后旧查询一律丢弃（含错误态），否则旧 error 会把
        // 当前正确匹配的徽标误藏成回退/错误态（cancelled 只由 cleanup 置位，
        // cleanup 跑过必有新 run 接手，不存在「最后一次响应被误丢」）。
        if (cancelled || querySeq !== builtinQuerySeqRef.current) return;
        const state = builtinMetadataQueryState(result);
        setBuiltinQueryState(state);
        match = state.status === "error" ? null : state.value;
      } catch (error) {
        if (cancelled || querySeq !== builtinQuerySeqRef.current) return;
        const state = builtinMetadataQueryState(null, error);
        setBuiltinQueryState(state);
        setMetadataImportError(state.status === "error" ? state.error : "");
      }
      if (cancelled) return;
      setBuiltinMatch(match);
      setBuiltinMatchSlug(activeImportSlug);
      // 内置预填态（用户尚未编辑）跟随新名字重新预填；已编辑/自有内容不动。
      if (importPrefillSource === "builtin" && match?.matched && match.entry) {
        const document = builtinEntryToImportDocument(match.entry, modelSlugFromRowName(activeImportSlug));
        // 文档写的是后端返回的规范 slug，匹配时也要用规范 slug（剥掉 [1M] 后缀），
        // 否则带后缀的行名永远匹配不到，面板一打开就报「找不到 slug」。
        const preview = parseModelMetadataDocument(document, modelSlugFromRowName(activeImportSlug));
        setMetadataImportDocument(document);
        setMetadataImportError("");
        setMetadataImportPreview(preview.ok ? preview.value : null);
        if (preview.ok && preview.value.contextWindow && !suffixWindowString(activeImportSlug)
          && !modelWindowRows[metadataImportTarget.index]?.window.trim()) {
          updateModelWindowRow(metadataImportTarget.index, { window: preview.value.contextWindow });
        }
      }
    })();
    return () => { cancelled = true; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeImportSlug, builtinMatchSlug, metadataImportTarget, importPrefillSource, modelWindowRows, locked]);

  const modelSlugOriginsRef = useRef(modelWindowRows.map((row) => row.model.trim()));
  useEffect(() => {
    modelSlugOriginsRef.current = modelWindowRows.map((row) => row.model.trim());
  }, [profile.id, profile.modelList]);
  const importedModelMetadata = useMemo(
    () => parseModelMetadataMap(profile.modelMetadata),
    [profile.modelMetadata],
  );
  // 当前内置匹配条目的「全字段」基线：用来判断面板里的内容是否只是内置的复刻。
  // 与预填走同一管道（同行名、同 slug 文本），并保留窗口/压缩字段——窗口/
  // 压缩偏离内置值同样是用户编辑，保存应落自定义；写 map 仍走白名单过滤。
  const builtinDocument = useMemo(() => {
    if (!builtinMatch?.matched || !builtinMatch.entry || activeImportSlug !== builtinMatchSlug) return undefined;
    return builtinEntryToImportDocument(builtinMatch.entry, modelSlugFromRowName(activeImportSlug));
  }, [builtinMatch, activeImportSlug, builtinMatchSlug]);
  const builtinMetadata = useMemo(() => {
    if (!builtinDocument) return null;
    const parsed = parseModelMetadataDocument(builtinDocument, modelSlugFromRowName(activeImportSlug));
    return parsed.ok ? parsed.value.documentEntry : null;
  }, [builtinDocument, activeImportSlug]);
  // VLM/Strip 对 Chat Completions 与 Responses 协议均可用(注入块类型已按协议适配)。
  const vlmUnsupportedProtocol = false;
  if (isAggregateRelayProfile(profile)) {
    return (
      <AggregateRelayProfileEditor
        profile={profile}
        form={form}
        onProfileChange={onProfileChange}
      />
    );
  }

  const editorMode = relayEditorMode(profile);
  const showApiFields = editorMode !== "official";
  const sessionProvider = relaySessionProvider(profile);
  const canUseOpenAiSessionProvider = profile.relayMode !== "official" || profile.officialMixApiKey;
  const updateDraft = (patch: Partial<RelayProfile>) => {
    onProfileChange(applyRelayProfilePatchToFiles(profile, patch, { allowGenerateFiles: isNew }));
  };
  const normalizedApiKeys = normalizeRelayApiKeys(profile);
  const updateApiKeys = (apiKeys: RelayApiKey[], activeApiKeyId = normalizedApiKeys.activeApiKeyId) => {
    const selected = apiKeys.find((entry) => entry.id === activeApiKeyId) || apiKeys[0];
    updateDraft({ apiKeys, activeApiKeyId: selected?.id || "", apiKey: selected?.apiKey || "" });
  };
  const modelRoutes = normalizeRelayModelRoutes(profile.modelRoutes);
  const modelRouteTargets = form.relayProfiles.filter(
    (candidate) => candidate.id !== profile.id && !isAggregateRelayProfile(candidate) && candidate.protocol === "responses",
  );
  const updateModelRoute = (index: number, patch: Partial<RelayModelRoute>) => {
    updateDraft({
      modelRoutes: modelRoutes.map((route, routeIndex) => (routeIndex === index ? { ...route, ...patch } : route)),
    });
  };
  const commitModelMetadata = (modelMetadata: string) => {
    updateDraft({ modelMetadata });
  };
  const updateModelWindowRow = (index: number, patch: Partial<ModelWindowRow>) => {
    setModelWindowRows(
      modelWindowRows.map((row, rowIndex) => (rowIndex === index ? { ...row, ...patch } : row)),
    );
  };
  // 表头「全部设为」：十几行模型的压缩比例 / 图片处理通常一样，不必逐行改。
  const updateAllModelWindowRows = (patch: Partial<ModelWindowRow>) => {
    setModelWindowRows(modelWindowRows.map((row) => ({ ...row, ...patch })));
  };
  // 内置命中 → 回填空窗口/压缩列的统一入口：上游获取、手动提交行名、打开导入
  // 面板都走这一条规则，不再只有「重新匹配」才回填（裁决见 builtinRowBackfillValue）。
  const backfillRowFromBuiltin = (index: number, slug: string) => {
    const row = modelWindowRows[index];
    if (!row) return;
    const patch = builtinRowBackfillValue(slug, row.window, row.autoCompact, builtinIndex.get(modelMetadataKey(slug)));
    if (patch.window || patch.autoCompact) {
      updateModelWindowRow(index, {
        ...(patch.window ? { window: patch.window } : {}),
        ...(patch.autoCompact ? { autoCompact: patch.autoCompact } : {}),
      });
    }
  };
  const resolvePendingModelSlugRenames = (
    rows: ModelWindowRow[],
    origins: string[],
    modelMetadata: string,
  ) => {
    const slugs = rows.map((row) => row.model.trim()).filter(Boolean);
    if (new Set(slugs).size !== slugs.length) return { modelMetadata, origins };
    const nextOrigins = rows.map((row, index) => row.model.trim() || origins[index] || "");
    return {
      modelMetadata: remapModelMetadataSlugs(
        modelMetadata,
        rows.map((row, index) => ({
          previousSlug: origins[index] || "",
          nextSlug: row.model,
        })),
      ),
      origins: nextOrigins,
    };
  };
  const commitModelSlug = (index: number) => {
    const nextSlug = modelWindowRows[index]?.model.trim() ?? "";
    if (!nextSlug) return;
    // 面板身份只用 index（activeImportSlug 实时跟随输入框），改名只需在这里
    // 迁移 metadata map 的 key；draft 不再持有 slug 副本，避免双轨漂移。
    const resolved = resolvePendingModelSlugRenames(
      modelWindowRows,
      modelSlugOriginsRef.current,
      profile.modelMetadata,
    );
    modelSlugOriginsRef.current = resolved.origins;
    if (resolved.modelMetadata !== profile.modelMetadata) commitModelMetadata(resolved.modelMetadata);
    // 手动新增/改名提交即同步：内置命中且窗口/压缩列为空时立即回填
    backfillRowFromBuiltin(index, nextSlug);
  };
  const closeModelMetadataImport = () => {
    // 作废所有在飞的命令式内置查询（begin/rematch）：面板已关，迟到响应
    // 不得再把面板重新打开或写入陈旧匹配状态。
    builtinQuerySeqRef.current += 1;
    setActiveImportDraft(null);
    setMetadataImportError("");
  };
  const handleModelRowsDragEnd = (event: DragEndEvent) => {
    const { active, over } = event;
    if (!over || active.id === over.id) return;
    const activeIndex = modelWindowRows.findIndex((row) => row.sortId === active.id);
    const overIndex = modelWindowRows.findIndex((row) => row.sortId === over.id);
    if (activeIndex < 0 || overIndex < 0) return;
    const nextRows = reorderModelWindowRows(modelWindowRows, activeIndex, overIndex);
    if (nextRows === modelWindowRows || blockPendingModelEdit()) return;
    // 导入面板的身份按行索引保存；排序时关闭它，避免面板跟着错误的行移动。
    if (activeImportDraft) closeModelMetadataImport();
    const nextOrigins = [...modelSlugOriginsRef.current];
    const [movedOrigin] = nextOrigins.splice(activeIndex, 1);
    nextOrigins.splice(overIndex, 0, movedOrigin);
    modelSlugOriginsRef.current = nextOrigins;
    setModelWindowRows(nextRows);
  };
  const cancelModelMetadataImport = () => {
    if (activeImportDraft) {
      const cancelled = cancelActiveImportDraft(activeImportDraft);
      updateModelWindowRow(activeImportDraft.index, {
        window: cancelled.rowPatch.window,
        autoCompact: cancelled.rowPatch.autoCompact,
      });
    }
    closeModelMetadataImport();
  };
  const beginModelMetadataImport = async (index: number, slug: string) => {
    if (blockPendingModelEdit()) return;
    // 配置可能还挂在「改名尚未提交」的旧 key 下（resolvePendingModelSlugRenames
    // 的 previousSlug 同源），按行解析而不是按实时名硬查。
    const existingKey = resolveModelMetadataRowKey(importedModelMetadata, {
      current: slug,
      origin: modelSlugOriginsRef.current[index],
    });
    const existingMetadata = existingKey ? importedModelMetadata[existingKey] : undefined;
    const existingDocument = existingMetadata
      ? serializeModelMetadataDocument(
          // 文档 slug 必须与解析目标（剥后缀的行名）一致，否则带 [1M] 的行
          // 现有配置文档永远匹配不上，保存键被解析失败锁死。
          modelSlugFromRowName(slug),
          existingMetadata,
          modelWindowRows[index]?.window ?? "",
          modelWindowRows[index]?.autoCompact ?? "",
        )
      : "";
    // 无论有无已导入配置都查询内置匹配（标签需要准确的匹配状态）；
    // 无已导入配置且命中内置时，把内置条目预填为可编辑底稿（预填 ≠ 导入）。
    let match: BuiltinModelMetadataMatch | null = null;
    let metadataQueryError = "";
    if (slug.trim()) {
      const querySeq = ++builtinQuerySeqRef.current;
      try {
        const result = await invoke<BuiltinModelMetadataMatch>("query_builtin_model_metadata", { slug });
        // 代数守卫：await 期间面板被取消或被另一次 begin/rematch 抢占
        // （seq 已变）时，本次响应整体丢弃——迟到响应不得重开已关闭的面板。
        if (querySeq !== builtinQuerySeqRef.current) return;
        const state = builtinMetadataQueryState(result);
        setBuiltinQueryState(state);
        match = state.status === "error" ? null : state.value;
      } catch (error) {
        if (querySeq !== builtinQuerySeqRef.current) return;
        const state = builtinMetadataQueryState(null, error);
        setBuiltinQueryState(state);
        metadataQueryError = state.status === "error" ? state.error : "";
      }
    }
    let document = existingDocument;
    if (!document && match?.matched && match.entry) {
      document = builtinEntryToImportDocument(match.entry, modelSlugFromRowName(slug));
      setImportPrefillSource("builtin");
      // 打开面板即同步：内置条目的窗口/压缩回填空列（后缀与已填值不覆盖，
      // 与上游获取/手动提交同一规则）
      const backfill = builtinRowBackfillValue(
        slug,
        modelWindowRows[index]?.window ?? "",
        modelWindowRows[index]?.autoCompact ?? "",
        match.entry,
      );
      if (backfill.window || backfill.autoCompact) {
        updateModelWindowRow(index, {
          ...(backfill.window ? { window: backfill.window } : {}),
          ...(backfill.autoCompact ? { autoCompact: backfill.autoCompact } : {}),
        });
      }
    } else {
      setImportPrefillSource(existingMetadata ? "existing" : null);
    }
    setBuiltinMatch(match);
    setBuiltinMatchSlug(slug);
    const existingPreview = document
      ? parseModelMetadataDocument(document, modelSlugFromRowName(slug))
      : null;
    setActiveImportDraft(createActiveImportDraft({
      index,
      rowName: slug,
      window: modelWindowRows[index]?.window ?? "",
      autoCompact: modelWindowRows[index]?.autoCompact ?? "",
      document,
      preview: existingPreview?.ok ? existingPreview.value : null,
    }));
    setMetadataImportError(metadataQueryError);
  };
  const applyModelMetadataImport = () => {
    if (!metadataImportTarget) return;
    // 空文档是合法保存输入（清除 → 保存 = 放弃自定义回退内置）；解析失败才无内容可存。
    const documentBlank = !metadataImportDocument.trim();
    if (!metadataImportPreview && !documentBlank) return;
    // 保存跟当前行名（改名后保存写回新 slug，不存旧名）
    const slug = modelWindowRows[metadataImportTarget.index]?.model.trim()
      || metadataImportPreview?.slug || "";
    const key = modelMetadataKey(slug);
    const decision = importSaveDecision({
      parseOk: true,
      documentBlank,
      imported: Boolean(importedModelMetadata[key]),
      // 内容与内置全字段一致时目标态就是「用内置」，不写自定义覆盖——
      // 否则「重新匹配后保存」会把内置数据复制成一份自定义配置。
      matchesBuiltin: metadataImportPreview && !(importPrefillSource === "existing"
        && modelFastSupportMode(metadataImportPreview.metadata) !== "inherit")
        ? metadataMatchesBuiltin(metadataImportPreview.documentEntry, builtinMetadata)
        : false,
    });
    if (!decision.needsSave) {
      closeModelMetadataImport();
      return;
    }
    if (decision.effect === "builtin") {
      commitModelMetadata(clearModelMetadataForSlug(profile.modelMetadata, slug));
      closeModelMetadataImport();
      return;
    }
    if (!metadataImportPreview) {
      closeModelMetadataImport();
      return;
    }
    commitModelMetadata(replaceModelMetadataForSlug(
      profile.modelMetadata,
      slug,
      metadataImportPreview.metadata,
    ));
    // 保存的窗口/压缩写回与实时同步规则一致：解析有值才写，null 不写，
    // 不再 fallback 回导入前的旧值（保存把用户清空的窗口又写回旧值）。
    const row = modelWindowRows[metadataImportTarget.index];
    if (row) {
      const patch = importDocumentSyncPatch(row, metadataImportPreview);
      if (suffixWindowString(row.model)) delete patch.window;
      if (patch.window !== undefined || patch.autoCompact !== undefined) {
        updateModelWindowRow(metadataImportTarget.index, patch);
      }
    }
    closeModelMetadataImport();
  };
  // 「重新匹配」：按当前模型名重查内置元数据并重填下方内容（含实时写回行窗口）。
  const rematchBuiltinImport = async (slug: string) => {
    if (!slug.trim()) return;
    const querySeq = ++builtinQuerySeqRef.current;
    let match: BuiltinModelMetadataMatch | null = null;
    try {
      const result = await invoke<BuiltinModelMetadataMatch>("query_builtin_model_metadata", { slug });
      // 代数守卫：连点重新匹配或面板已关闭时，旧响应整体丢弃。
      if (querySeq !== builtinQuerySeqRef.current) return;
      const state = builtinMetadataQueryState(result);
      setBuiltinQueryState(state);
      match = state.status === "error" ? null : state.value;
    } catch (error) {
      if (querySeq !== builtinQuerySeqRef.current) return;
      const state = builtinMetadataQueryState(null, error);
      setBuiltinQueryState(state);
      setMetadataImportError(state.status === "error" ? state.error : "");
    }
    setBuiltinMatch(match);
    // 未命中也要同步 slug：否则跟随 effect 的「slug 未变」早退会挡住后续查询，
    // 用户把名字改对后按钮状态不更新。
    setBuiltinMatchSlug(slug);
    if (!match?.matched || !match.entry) return;
    setImportPrefillSource("builtin");
    // 重新匹配只替换当前 draft；窗口后缀是用户显式意图，不能被内置值覆盖。
    const document = builtinEntryToImportDocument(match.entry, modelSlugFromRowName(slug));
    const preview = parseModelMetadataDocument(document, modelSlugFromRowName(slug));
    if (activeImportDraft) {
      setActiveImportDraft(rematchActiveImportDraft(
        activeImportDraft, document, preview.ok ? preview.value : null,
      ));
    }
    setMetadataImportError("");
    if (metadataImportTarget && preview.ok && preview.value.contextWindow
      && !suffixWindowString(slug)) {
      updateModelWindowRow(metadataImportTarget.index, { window: preview.value.contextWindow });
    }
  };
  // 「清除」：只清空面板文档（draft 内容），面板保持打开——不摘已保存配置、
  // 不回滚窗口/压缩列、不关闭面板。回到内置走 清除 → 重新匹配 → 保存（内容=
  // 内置 → 目标态内置）；粘贴最新供应商元数据也以清空后的面板为起点。
  const clearImportDocument = () => {
    setActiveImportDraft((draft) => draft
      ? updateActiveImportDraft(draft, { document: "", preview: null })
      : draft);
    // 内容已被用户接管：后续改名不再自动回填内置预填
    setImportPrefillSource(null);
    setMetadataImportError("");
  };
  const removeModelWindowRow = (index: number) => {
    if (metadataImportTarget?.index === index && blockPendingModelEdit()) return;
    const removedSlug = modelWindowRows[index]?.model.trim() || modelSlugOriginsRef.current[index] || "";
    // 「配置模型」不能被删掉：保存时后端会把 profile.model 合并回 model_list
    // （relay_config::merge_model_into_model_list），删了也会被加回来、看起来像"保存没生效"。
    const configuredSlug = parseModelSuffix(profile.model || "").slug.trim();
    if (removedSlug && configuredSlug && removedSlug === configuredSlug) {
      void actions.showMessage(
        t("配置模型不能从列表里删除"),
        tf("「{0}」是当前「配置模型」：Codex 会始终把它发布在模型列表里，删掉保存后也会被加回来。要减少模型，请先把上方「配置模型」改成要保留的那个，再删这一行。", [removedSlug]),
      );
      return;
    }
    const nextRows = modelWindowRows.filter((_, rowIndex) => rowIndex !== index);
    const nextOrigins = modelSlugOriginsRef.current.filter((_, rowIndex) => rowIndex !== index);
    const resolved = resolvePendingModelSlugRenames(nextRows, nextOrigins, profile.modelMetadata);
    modelSlugOriginsRef.current = resolved.origins;
    // 删到没有模型就保持空列表，不再补一行空行。
    setModelWindowRows(nextRows);
    const slugStillPresent = nextRows.some((row) => modelMetadataKey(row.model) === modelMetadataKey(removedSlug))
      || resolved.origins.some(origin => modelMetadataKey(origin) === modelMetadataKey(removedSlug));
    const nextMetadata = removedSlug && !slugStillPresent
      ? clearModelMetadataForSlug(resolved.modelMetadata, removedSlug)
      : resolved.modelMetadata;
    if (nextMetadata !== profile.modelMetadata) commitModelMetadata(nextMetadata);
    if (metadataImportTarget?.index === index) {
      closeModelMetadataImport();
    } else if (metadataImportTarget && metadataImportTarget.index > index) {
      setActiveImportDraft({ ...activeImportDraft, index: activeImportDraft.index - 1 });
    }
  };
  const addModelWindowRows = (rows: ModelWindowRow[], base: SortableModelWindowRow[] = modelWindowRows) => {
    const merged = mergeModelWindowRows(base, rows);
    modelSlugOriginsRef.current = merged.map((row) => {
      const currentIndex = base.findIndex((current) => current.model.trim() === row.model.trim());
      return currentIndex >= 0 ? modelSlugOriginsRef.current[currentIndex] || row.model.trim() : row.model.trim();
    });
    // 上游获取的行窗口/压缩列一律为空：内置命中时立即回填（同一回填裁决）
    setModelWindowRows(merged.map((row) => {
      const current = base.find((existing) => existing.model.trim() === row.model.trim());
      const sortableRow = withModelRowSortId(row, current?.sortId);
      if (row.window.trim() && row.autoCompact.trim()) return sortableRow;
      const entry = builtinIndex.get(modelMetadataKey(row.model));
      const patch = builtinRowBackfillValue(row.model, row.window, row.autoCompact, entry);
      return patch.window || patch.autoCompact
        ? {
            ...sortableRow,
            ...(patch.window ? { window: patch.window } : {}),
            ...(patch.autoCompact ? { autoCompact: patch.autoCompact } : {}),
          }
        : sortableRow;
    }));
  };
  // 「从上游获取」先列出来勾选（#3338）：已在列表的默认勾上，取消勾选才移除；新增的默认不勾。
  // 留下的行连同窗口、压缩、图片处理原样保留。
  const [upstreamPicker, setUpstreamPicker] = useState<PickerState | null>(null);
  const [catalogKeyId, setCatalogKeyId] = useState("");
  const [catalogBusy, setCatalogBusy] = useState(false);
  const catalogRequest = useRef(0);
  const latestCatalogRows = useRef(modelWindowRows);
  useEffect(() => { latestCatalogRows.current = modelWindowRows; }, [modelWindowRows]);
  const catalogOptions = showApiFields && !profile.noAuth && normalizedApiKeys.apiKeys.length > 1
    ? normalizedApiKeys.apiKeys.flatMap((entry, i) => entry.apiKey.trim()
      ? [{ value: entry.id, label: tf("第 {0} 个 Key", [i + 1]) }] : [])
    : [];
  const lookupKey = catalogOptions.some(option => option.value === catalogKeyId) ? catalogKeyId : "";
  const lookupValue = normalizedApiKeys.apiKeys.find(entry =>
    entry.id === (lookupKey || normalizedApiKeys.activeApiKeyId))?.apiKey;
  useEffect(() => {
    setCatalogKeyId("");
  }, [profile.id, profile.baseUrl, profile.upstreamBaseUrl, profile.protocol, profile.relayMode, profile.noAuth]);
  // 旧站点或旧凭据的迟到结果不能覆盖刚切换的供应商。
  useEffect(() => {
    setUpstreamPicker(null);
    setCatalogBusy(false);
    return () => { catalogRequest.current++; };
  }, [profile.id, profile.baseUrl, profile.upstreamBaseUrl, profile.protocol, profile.relayMode, profile.noAuth,
    lookupKey, lookupValue, profile.customHeaders]);
  const fetchCatalog = async () => {
    if (catalogBusy) return;
    const lookup = relayProfileForCatalog(profile, lookupKey);
    if (!lookup) return;
    const request = ++catalogRequest.current;
    setCatalogBusy(true);
    try {
      const serialized = serializeModelWindowRows(modelWindowRows);
      const models = await actions.fetchRelayProfileModels({
        ...lookup,
        modelList: serialized.modelList,
        modelWindows: serialized.modelWindows,
        modelAutoCompact: serialized.modelAutoCompact,
      });
      if (request !== catalogRequest.current || !models?.length) return;
      const existing = latestCatalogRows.current.map(row => row.model.trim()).filter(Boolean);
      setUpstreamPicker({ rows: pickerRows(existing, models), selected: new Set(existing), query: "", fetched: models.length });
    } finally {
      if (request === catalogRequest.current) setCatalogBusy(false);
    }
  };
  useEffect(() => {
    const current = modelWindowRows.map(row => row.model.trim()).filter(Boolean);
    onPendingUpstreamModelsChange?.(pendingPickerModels(upstreamPicker, current));
    return () => {
      onPendingUpstreamModelsChange?.(null);
    };
  }, [upstreamPicker, modelWindowRows, onPendingUpstreamModelsChange]);
  const [shownApiKeyIds, setShownApiKeyIds] = useState<Record<string, boolean>>({});
  const [showVlmApiKey, setShowVlmApiKey] = useState(false);
  const applyPickedModels = (models: string[]) => {
    const keep = new Set(models);
    const kept = modelWindowRows
      .map((row, index) => ({ row, index }))
      .filter(({ row }) => !row.model.trim() || keep.has(row.model.trim()));
    if (kept.length !== modelWindowRows.length && metadataImportTarget) {
      if (blockPendingModelEdit()) return;
      closeModelMetadataImport();
    }
    const base = kept.map(({ row }) => row);
    modelSlugOriginsRef.current = kept.map(({ index }) => modelSlugOriginsRef.current[index] || "");
    if (kept.length !== modelWindowRows.length) {
      commitModelMetadata(retainModelMetadataForSlugs(profile.modelMetadata, [...base.map(row => row.model), ...modelSlugOriginsRef.current]));
    }
    const existing = new Set(base.map((row) => row.model.trim()));
    addModelWindowRows(
      models.filter((model) => !existing.has(model)).map((model) => ({ model, window: "", autoCompact: "", imageHandling: "" })),
      base,
    );
    setUpstreamPicker(null);
  };
  const appendEmptyModelRow = () => {
    modelSlugOriginsRef.current = [...modelSlugOriginsRef.current, ""];
    setModelWindowRows([...modelWindowRows, withModelRowSortId({ model: "", window: "", autoCompact: "", imageHandling: "" })]);
  };
  const modelRowsError = modelWindowRowsValidationMessage(modelWindowRowsValidationError(modelWindowRows));
  const customHeadersError = relayHeadersValidationMessage(profile.customHeaders || []);
  const localizeMetadataSourceTag = (tag: ReturnType<typeof metadataSourceTags>[number]) => {
    if (tag.kind === "match") {
      return {
        text: tf("匹配：{0}", [tag.source]),
        title: tf("内置元数据：{0}", [tag.source]),
      };
    }
    if (tag.kind === "fallback") {
      return {
        text: tf("回退：{0}", [tag.source]),
        title: tf("无内置元数据，生成时回退 {0} 官方模板", [tag.source]),
      };
    }
    return {
      text: t("自定义"),
      title: tag.source
        ? tf("已导入自定义元数据，生成时覆盖内置（{0}）", [tag.source])
        : t("已导入自定义元数据，生成时以该配置为准"),
    };
  };
  const customHeaderCount = (profile.customHeaders || []).filter((row) => row.key.trim()).length;
  const protocolOptions: Array<{ id: RelayProfile["protocol"]; label: string }> = [
    { id: "responses", label: "Responses" },
    { id: "chatCompletions", label: "Chat" },
    { id: "anthropicMessages", label: "Anthropic" },
    { id: "gemini", label: "Gemini" },
  ];
  return (
    <div className="relay-profile-editor relay-modal-sections">
      {activeTab === "basic" ? (
        <>
          <section className="pf-section relay-basic-section">
            {editorMode === "mixedApi" ? (
              <div className="relay-legacy-mode-banner">
                <div className="relay-legacy-mode-banner-copy">
                  <strong>{t("旧版「官方登录 + API」配置")}</strong>
                  <span>{t("登录身份现已统一由页面下方的「Codex 登录身份」管理；保留此配置照常可用，也可直接转为标准 API。")}</span>
                </div>
                <Button
                  onClick={() => updateDraft({ relayMode: "pureApi", officialMixApiKey: false, officialAccountRef: "" })}
                  size="sm"
                  type="button"
                  variant="secondary"
                >
                  {t("转为标准 API")}
                </Button>
              </div>
            ) : null}
            <h4>{t("连接")}</h4>
            <div className={showApiFields ? "pf-grid" : "relay-single-col"}>
              <label className="pf-field">
                <span>{t("名称")}</span>
                <Input
                  disabled={locked}
                  onChange={(event) => updateDraft({ name: event.currentTarget.value })}
                  value={profile.name}
                />
              </label>
              {showApiFields ? (
                <div className="pf-field">
                  <span>{t("协议")}</span>
                  <div aria-label={t("协议")} className="pf-seg" role="radiogroup">
                    {protocolOptions.map((item) => (
                      <button
                        aria-checked={profile.protocol === item.id}
                        data-active={profile.protocol === item.id}
                        key={item.id}
                        onClick={() => updateDraft({ protocol: item.id })}
                        role="radio"
                        type="button"
                      >
                        {item.label}
                      </button>
                    ))}
                  </div>
                </div>
              ) : null}
            </div>
            {showApiFields ? (
              <>
                <label className="pf-field">
                  <span>{t("地址")}</span>
                  <Input
                    className="pf-mono"
                    onChange={(event) => updateDraft({ baseUrl: event.currentTarget.value })}
                    placeholder="https://api.example.com/v1"
                    value={profile.baseUrl}
                  />
                </label>
                <div className="pf-field">
                  <div className="relay-field-head">
                    <span>
                      API Keys <small>{t("多个可切换使用")}</small>
                    </span>
                    <button
                      className="pf-link"
                      onClick={() => {
                        const key = createRelayApiKey(normalizedApiKeys.apiKeys);
                        updateApiKeys([...normalizedApiKeys.apiKeys, key]);
                      }}
                      type="button"
                    >
                      <Plus />
                      {t("添加 Key")}
                    </button>
                  </div>
                  <div className="relay-key-list">
                    {normalizedApiKeys.apiKeys.map((entry) => {
                      const active = entry.id === normalizedApiKeys.activeApiKeyId;
                      return (
                        <div className={`relay-key-line ${active ? "active" : ""}`} key={entry.id}>
                          <button
                            aria-label={t("设为当前 Key")}
                            aria-pressed={active}
                            className="relay-key-select"
                            onClick={() => updateApiKeys(normalizedApiKeys.apiKeys, entry.id)}
                            title={t("设为当前 Key")}
                            type="button"
                          >
                            <CheckCircle2 className="h-4 w-4" />
                          </button>
                          <Input
                            aria-label={t("Key 名称")}
                            className="relay-key-name"
                            onChange={(event) => updateApiKeys(normalizedApiKeys.apiKeys.map((key) =>
                              key.id === entry.id ? { ...key, name: event.currentTarget.value } : key))}
                            placeholder={t("名称")}
                            value={entry.name}
                          />
                          <Input
                            aria-label={tf("{0} 的 API Key", [entry.name])}
                            className="pf-mono relay-key-secret"
                            onChange={(event) => updateApiKeys(normalizedApiKeys.apiKeys.map((key) =>
                              key.id === entry.id ? { ...key, apiKey: event.currentTarget.value } : key))}
                            placeholder="sk-..."
                            type={shownApiKeyIds[entry.id] ? "text" : "password"}
                            value={entry.apiKey}
                          />
                          <button
                            aria-label={shownApiKeyIds[entry.id] ? t("隐藏 API Key") : t("显示 API Key")}
                            aria-pressed={Boolean(shownApiKeyIds[entry.id])}
                            className="pf-icon"
                            onClick={() => setShownApiKeyIds((previous) => ({ ...previous, [entry.id]: !previous[entry.id] }))}
                            title={shownApiKeyIds[entry.id] ? t("隐藏 API Key") : t("显示 API Key")}
                            type="button"
                          >
                            {shownApiKeyIds[entry.id] ? <EyeOff /> : <Eye />}
                          </button>
                          {apiKeyPreview(entry.apiKey) ? (
                            <span className="relay-key-preview" title={t("Key 首尾预览")}>
                              {apiKeyPreview(entry.apiKey)}
                            </span>
                          ) : null}
                          <button
                            aria-label={t("删除 Key")}
                            className="pf-icon"
                            disabled={normalizedApiKeys.apiKeys.length === 1}
                            onClick={() => updateApiKeys(normalizedApiKeys.apiKeys.filter((key) => key.id !== entry.id))}
                            title={t("删除 Key")}
                            type="button"
                          >
                            <Trash2 />
                          </button>
                        </div>
                      );
                    })}
                  </div>
                  {normalizedApiKeys.apiKeys.length > 1 ? (
                    <small className="pf-note">{t("多账号与多 Key 自动切换/轮换仅在聚合模式生效，直连模式只使用当前选中的单个 Key。")}</small>
                  ) : null}
                </div>
              </>
            ) : (
              <div className="relay-mode-note">
                <ShieldCheck className="h-4 w-4" />
                <span>{t("官方登录账号已整合到供应商列表与页面下方的「Codex 登录身份」，此条目仅保留兼容旧配置。")}</span>
              </div>
            )}
          </section>
          {showApiFields && profile.protocol === "anthropicMessages" ? (
            <section className="pf-section">
              <h4>Anthropic</h4>
              <div className="relay-three-col">
                <label className="pf-field">
                  <span>{t("认证字段")}</span>
                  <AppSelect
                    ariaLabel={t("认证字段")}
                    onChange={(value) => updateDraft({ anthropicAuthHeader: value })}
                    options={[
                      { value: "x-api-key", label: t("x-api-key（Anthropic 原生）") },
                      { value: "authorization", label: t("Authorization: Bearer") },
                    ]}
                    size="sm"
                    value={profile.anthropicAuthHeader || "x-api-key"}
                  />
                </label>
                <label className="pf-field">
                  <span>{t("最大输出 tokens")}</span>
                  <Input
                    inputMode="numeric"
                    onChange={(event) =>
                      updateDraft({ anthropicMaxTokens: normalizeAnthropicMaxTokens(Number(event.currentTarget.value)) })
                    }
                    placeholder="8192"
                    value={profile.anthropicMaxTokens ? String(profile.anthropicMaxTokens) : ""}
                  />
                </label>
                <label className="pf-field">
                  <span>{t("思考模式")}</span>
                  <AppSelect
                    ariaLabel={t("思考模式")}
                    onChange={(value) =>
                      updateDraft({ anthropicThinkingMode: value === "auto" ? "" : value })
                    }
                    options={[
                      { value: "auto", label: t("自动（新代模型透传等级）") },
                      { value: "adaptive", label: t("等级透传（adaptive）") },
                      { value: "budget", label: t("经典预算（budget_tokens）") },
                      { value: "off", label: t("关闭思考") },
                    ]}
                    size="sm"
                    value={profile.anthropicThinkingMode || "auto"}
                  />
                </label>
              </div>
              <label className="switch-row compact relay-switch-row relay-field-anthropic-cache">
                <input
                  checked={profile.anthropicPromptCache !== false}
                  onChange={(event) =>
                    updateDraft({ anthropicPromptCache: event.currentTarget.checked })
                  }
                  type="checkbox"
                />
                <span>
                  <strong>{t("提示缓存")}</strong>
                  <small>
                    {t("给系统提示、工具定义和最新一轮对话打 5 分钟缓存断点（最多 4 个），长对话不会每轮全价重发。")}
                  </small>
                </span>
                <ToggleVisual />
              </label>
              <label className="switch-row compact relay-switch-row relay-field-anthropic-impersonate">
                <input
                  checked={profile.anthropicImpersonateClaudeCode === true}
                  onChange={(event) =>
                    updateDraft({ anthropicImpersonateClaudeCode: event.currentTarget.checked })
                  }
                  type="checkbox"
                />
                <span>
                  <strong>{t("模拟 Claude Code 客户端")}</strong>
                  <small>
                    {t("伪装 User-Agent、anthropic-beta、x-app，并在系统提示首行注入 Claude Code 身份。仅在网关限制「只能通过 Claude Code 使用」时开启。")}
                  </small>
                </span>
                <ToggleVisual />
              </label>
              <p className="pf-hint">
                {t("思考档位跟随 Codex 的 reasoning effort：自动模式下新代模型按等级透传（adaptive + effort），旧代模型折算成 thinking 预算；模型声明 1M 窗口时会自动附上 1m 上下文 beta 头。")}
              </p>
            </section>
          ) : null}
        </>
      ) : null}
      {activeTab === "models" ? (
        <>
          <section className="pf-section">
            <h4>{t("默认模型")}<small>{t("启动 Codex 时默认选中，请勿带窗口后缀")}</small></h4>
            <Input
              className="pf-mono"
              onChange={(event) => updateDraft({ model: event.currentTarget.value })}
              placeholder={t("例如 deepseek-v4-pro")}
              value={profile.model}
            />
          </section>
          {/* 官方登录 profile 同样维护模型列表：按模型聚合与官方模型目录拉取都依赖它。 */}
          <section className="pf-section relay-model-settings relay-field-model-list">
            <h4>
              {t("模型列表")}
              <small>1M / 200K / 1000000</small>
              <span className="relay-section-actions">
                <button className="pf-action" onClick={appendEmptyModelRow} type="button">
                  <Plus />
                  {t("添加模型")}
                </button>
                <button
                  className="pf-action"
                  disabled={catalogBusy}
                  onClick={() => void fetchCatalog()}
                  type="button"
                >
                  <Download />
                  {t("从上游获取")}
                </button>
                <button
                  className="pf-action"
                  disabled={!modelWindowRows.some((row) => row.model.trim())}
                  onClick={() => {
                    if (blockPendingModelEdit()) return;
                    void appConfirm(t("清空后将移除所有已添加的模型及其窗口配置，保存后生效。确认清空吗？"), {
                      title: t("清空模型列表"),
                      confirmText: t("清空"),
                      danger: true,
                    }).then((ok) => {
                      if (!ok) return;
                      closeModelMetadataImport();
                      catalogRequest.current++;
                      setCatalogBusy(false);
                      setUpstreamPicker(null);
                      modelSlugOriginsRef.current = [];
                      commitModelMetadata(retainModelMetadataForSlugs(profile.modelMetadata, []));
                      setModelWindowRows([]);
                    });
                  }}
                  title={t("清空模型")}
                  type="button"
                >
                  <Trash2 />
                  {t("清空")}
                </button>
              </span>
            </h4>
            {catalogOptions.length ? (
              <div className="pf-field">
                <span>{t("获取模型使用的 Key")}</span>
                <AppSelect
                  ariaLabel={t("获取模型使用的 Key")}
                  disabled={catalogBusy || upstreamPicker !== null}
                  options={[{ value: "", label: t("当前选中的 Key") }, ...catalogOptions]}
                  value={lookupKey}
                  onChange={setCatalogKeyId}
                />
              </div>
            ) : null}
            {upstreamPicker ? (
              <ModelPicker currentModels={modelWindowRows.map(row => row.model.trim()).filter(Boolean)}
                onApply={applyPickedModels} picker={upstreamPicker} setPicker={setUpstreamPicker} />
            ) : null}
            {modelWindowRows.length >= 12 ? (
              <Input
                aria-label={t("搜索模型")}
                className="pf-table-search"
                onChange={(event) => setModelSearch(event.currentTarget.value)}
                placeholder={t("搜索模型")}
                value={modelSearch}
              />
            ) : null}
            {modelWindowRows.length ? (
              <div className="relay-model-row-editor">
                <div className="relay-model-row relay-model-row-head">
                  <span aria-hidden="true" />
                  <span>{t("模型名称")}</span>
                  <span>{t("上下文窗口")}</span>
                  <span className="relay-model-head-bulk">
                    {t("自动压缩")}
                    <AppSelect
                      ariaLabel={t("全部模型的自动压缩")}
                      className="relay-model-bulk-select"
                      menuWidth={140}
                      onChange={(next) => {
                        if (next) updateAllModelWindowRows({ autoCompact: next });
                      }}
                      options={autoCompactOptions("").map((value) => ({ value, label: value }))}
                      placeholder={t("全部设为…")}
                      size="sm"
                      title={t("把所有模型设为同一个自动压缩比例")}
                      value=""
                    />
                  </span>
                  <span className="relay-model-head-bulk">
                    {t("发图方式")}
                    <AppSelect
                      ariaLabel={t("全部模型的发图方式")}
                      className="relay-model-bulk-select"
                      disabled={vlmUnsupportedProtocol}
                      menuWidth={160}
                      onChange={(next) => {
                        if (next) updateAllModelWindowRows({ imageHandling: next as ModelWindowRow["imageHandling"] });
                      }}
                      options={[
                        { value: "send-as-is", label: t("原样发送图片") },
                        { value: "strip", label: t("移除图片") },
                        { value: "vlm", label: t("视觉辅助分析") },
                      ]}
                      placeholder={t("全部设为…")}
                      size="sm"
                      title={t("把所有模型设为同一种发图方式")}
                      value=""
                    />
                  </span>
                  <span>{t("思考等级")}</span>
                  <span>{t("配置")}</span>
                  <span aria-hidden="true" />
                </div>
                <DndContext
                  sensors={modelSensors}
                  collisionDetection={closestCenter}
                  onDragEnd={handleModelRowsDragEnd}
                >
                  <SortableContext
                    items={modelWindowRows.map((row) => row.sortId)}
                    strategy={verticalListSortingStrategy}
                  >
                    {modelWindowRows.map((row, index) => {
                      const query = modelSearch.trim().toLowerCase();
                      if (query && !row.model.toLowerCase().includes(query) && metadataImportTarget?.index !== index) {
                        return null;
                      }
                      const slug = row.model.trim();
                      const compactLimit = autoCompactPercentToTokenLimit(
                        suffixWindowString(slug) ?? (row.window.trim() || profile.contextWindow),
                        row.autoCompact.trim() || DEFAULT_AUTO_COMPACT_PERCENT,
                      );
                        // 面板身份只用 index：slug 双轨（draft 副本 vs 实时输入）曾导致
                        // 改名时面板整体卸载、blur 后重挂抢焦点。
                        const importing = metadataImportTarget?.index === index;
                        // 配置可能还挂在「改名尚未提交」的旧 key 下，按行解析而不是按实时名硬查。
                        const rowMetadataKey = resolveModelMetadataRowKey(importedModelMetadata, {
                          current: slug,
                          origin: modelSlugOriginsRef.current[index],
                        });
                        const imported = rowMetadataKey !== null;
                        // 思考等级列：自定义声明优先，其次内置初值；写回沿用到
                        // 改名前尚未提交的 key，blur 迁移时不会丢这次编辑。
                        const reasoning = resolveModelReasoningLevels(
                          rowMetadataKey ? importedModelMetadata[rowMetadataKey] : undefined,
                          builtinIndex.get(modelMetadataKey(slug))?.supported_reasoning_levels,
                        );
                        // 「思考参数」写法：档位单元格与「验证档位」面板共用一份。
                        const reasoningMode = reasoningParameterMode(
                          rowMetadataKey ? importedModelMetadata[rowMetadataKey] : undefined,
                        );
                        // 按钮可用性与状态行都从这一个纯函数出（见 model-metadata.ts）。
                        // 面板关闭时不创建导入控件，避免用一个面板级状态为所有行派生按钮状态。
                        const importControls = importing
                          ? importPanelControls({
                              slug,
                              document: metadataImportDocument,
                              imported,
                              // 空文档（清除后）不算解析失败：保存键保持可用，
                              // 走「放弃自定义回退内置」的保存路径。
                              parseOk: !metadataImportDocument.trim() || Boolean(metadataImportPreview),
                              matched: builtinQueryState?.status === "error" ? false : Boolean(builtinMatch?.matched),
                              // 面板内容与内置条目全字段等价：保存的目标态就是「用内置」。
                              matchesBuiltin: metadataImportPreview
                                ? metadataMatchesBuiltin(metadataImportPreview.documentEntry, builtinMetadata)
                                : false,
                            })
                          : null;

                        return (
                      <SortableModelWindowEntry id={row.sortId} key={row.sortId}>
                        {(sortable) => (
                          <>
                        <div className="relay-model-row">
                          <button
                            aria-label={t("拖动排序")}
                            className="relay-model-drag"
                            title={t("拖动排序")}
                            type="button"
                            {...sortable.attributes}
                            {...sortable.listeners}
                          >
                            <GripVertical className="h-4 w-4" />
                          </button>
                          <div className="relay-model-cell relay-model-cell-name">
                            <span className="relay-model-cell-label">{t("模型名称")}</span>
                            <Input
                              aria-label={t("模型名称")}
                              value={row.model}
                              onChange={(event) => updateModelWindowRow(index, { model: event.currentTarget.value })}
                              onBlur={() => commitModelSlug(index)}
                              placeholder="deepseek/deepseek-v4-flash"
                            />
                          </div>
                          <div className="relay-model-cell relay-model-cell-window">
                            <span className="relay-model-cell-label">{t("上下文窗口")}</span>
                            <Input
                              aria-label={t("上下文窗口")}
                              value={row.window}
                              onChange={(event) => {
                                const window = event.currentTarget.value;
                                updateModelWindowRow(index, { window });
                                // 导入面板尚未粘贴 JSON 时，只编辑模型行；不要把空文档同步失败显示成错误。
                                if (!importing || !metadataImportDocument.trim() || !metadataImportPreview) return;
                                const synchronized = synchronizeModelMetadataDocumentLimitsPreview(
                                  metadataImportDocument,
                                  slug,
                                  window,
                                  metadataImportPreview?.autoCompactCalculationPercent
                                    ?? metadataImportPreview?.autoCompactPercent
                                    ?? row.autoCompact,
                                );
                                if (!synchronized) {
                                  setMetadataImportPreview(null);
                                  setMetadataImportError(t("上下文窗口与自动压缩值无效，无法同步模型配置。"));
                                  return;
                                }
                                setMetadataImportDocument(synchronized.document);
                                setMetadataImportPreview(synchronized.preview);
                                setMetadataImportError("");
                              }}
                              placeholder={t("默认")}
                            />
                          </div>
                          <div className="relay-model-cell relay-model-cell-compact">
                            <span className="relay-model-cell-label">{t("自动压缩")}</span>
                            <AppSelect
                              ariaLabel={t("自动压缩")}
                              className="text-xs"
                              value={normalizeAutoCompactPercent(row.autoCompact) || DEFAULT_AUTO_COMPACT_PERCENT}
                              onChange={(value) => {
                                updateModelWindowRow(index, { autoCompact: value });
                                // 导入面板尚未粘贴 JSON 时，只编辑模型行；不要把空文档同步失败显示成错误。
                                if (!importing || !metadataImportDocument.trim() || !metadataImportPreview) return;
                                const synchronized = synchronizeModelMetadataDocumentLimitsPreview(
                                  metadataImportDocument,
                                  slug,
                                  row.window,
                                  value,
                                );
                                if (!synchronized) {
                                  setMetadataImportPreview(null);
                                  setMetadataImportError(t("上下文窗口与自动压缩值无效，无法同步模型配置。"));
                                  return;
                                }
                                setMetadataImportDocument(synchronized.document);
                                setMetadataImportPreview(synchronized.preview);
                                setMetadataImportError("");
                              }}
                              options={autoCompactOptions(row.autoCompact).map((value) => ({ value, label: value }))}
                              title={t("按该模型的上下文窗口和百分比计算自动压缩阈值。")}
                            />
                            {compactLimit !== null ? <small className="compact-limit-preview">{compactLimit.toLocaleString(intlLocale())} tokens</small> : null}
                          </div>
                          <div className="relay-model-cell relay-model-cell-image">
                            <span className="relay-model-cell-label">{t("发图方式")}</span>
                            <AppSelect
                              ariaLabel={t("发图方式")}
                              className="text-xs"
                              value={row.imageHandling}
                              disabled={vlmUnsupportedProtocol}
                              onChange={(value) => updateModelWindowRow(index, { imageHandling: value })}
                              options={[
                                { value: "", label: t("纯文本模型请配置此项"), disabled: true },
                                { value: "send-as-is", label: t("原样发送图片"), title: t("多模态模型直接接收图片,不经过任何处理") },
                                { value: "strip", label: t("移除图片"), title: t("删掉图片只发文字,避免纯文本模型报错(模型看不到图)") },
                                { value: "vlm", label: t("视觉辅助分析"), title: t("图片先由视觉辅助模型(Qwen)转成文字描述,纯文本模型也能\"看图\"") },
                              ]}
                              title={vlmUnsupportedProtocol ? t("VLM 仅支持 Chat Completions 协议和聚合模式") : t("多模态模型（支持图片输入的模型）请保持 send-as-is。")}
                            />
                          </div>
                          <div className="relay-model-cell relay-model-cell-reasoning">
                            <span className="relay-model-cell-label">{t("思考等级")}</span>
                            <ModelReasoningLevelsCell
                              levels={reasoning.levels}
                              parameterMode={reasoningMode}
                              onParameterModeChange={(mode) => commitModelMetadata(setModelReasoningParameterMode(profile.modelMetadata, rowMetadataKey ?? slug, mode))}
                              inherited={!reasoning.overridden}
                              defaultLevel={reasoning.defaultLevel}
                              onChange={(levels, defaultLevel) => commitModelMetadata(
                                setModelReasoningLevelsForSlug(
                                  profile.modelMetadata,
                                  rowMetadataKey ?? slug,
                                  levels,
                                  defaultLevel,
                                ),
                              )}
                            />
                          </div>
                          <Button
                            className={`relay-model-import-button${imported ? " relay-model-import-custom" : builtinIndex.has(modelMetadataKey(slug)) ? " relay-model-import-builtin" : ""}`}
                            aria-expanded={importing}
                            disabled={!slug}
                            onClick={() => (importing ? cancelModelMetadataImport() : beginModelMetadataImport(index, slug))}
                            size="icon"
                            title={t("模型配置：元数据与 Fast 支持")}
                            type="button"
                            variant="ghost"
                          >
                            <FileCode2 className="h-4 w-4" />
                          </Button>
                          <Button
                            className="relay-model-delete"
                            aria-label={t("删除模型")}
                            onClick={() => removeModelWindowRow(index)}
                            size="icon"
                            title={t("删除模型")}
                            type="button"
                            variant="ghost"
                          >
                            <Trash2 className="h-4 w-4" />
                          </Button>
                        </div>
                        {importing ? (
                          <section className="relay-model-import-workbench">
                            <p className="field-hint relay-model-save-note">{t("先保存此模型，再保存供应商；取消本次模型编辑不会更改已保存的配置。")}</p>
                            <Field label={t("上游是否收图")}>
                              <AppSelect
                                ariaLabel={t("上游是否收图")}
                                value={importPrefillSource === "builtin" || !Array.isArray(metadataImportPreview?.metadata.input_modalities)
                                  ? "inherit" : metadataImportPreview.metadata.input_modalities.includes("image") ? "supported" : "unsupported"}
                                options={[{ value: "inherit", label: t("继承模型默认能力") }, { value: "supported", label: t("支持图像输入") }, { value: "unsupported", label: t("不支持图像输入") }]}
                                onChange={(value) => {
                                  const changed = synchronizeModelMetadataImageSupport(metadataImportDocument, slug, value as ModelFastSupportMode, builtinDocument);
                                  if (!changed) { setMetadataImportError(t("请先修正当前模型的 JSON 配置。")); return; }
                                  setMetadataImportDocument(changed.document);
                                  setMetadataImportPreview(changed.preview);
                                  setImportPrefillSource(changed.document === builtinDocument ? "builtin" : "existing");
                                  setMetadataImportError("");
                                }}
                              />
                              <p className="field-hint">{t("只为能接收图片的上游开启。自动组要求所有成员支持图片，模型组也可单独指定图像输入模型。")}</p>
                            </Field>
                            <Field label={t("Fast（priority）支持")}>
                              <AppSelect
                                ariaLabel={t("Fast（priority）支持")}
                                value={importPrefillSource === "builtin" ? "inherit" : modelFastSupportMode(metadataImportPreview?.metadata)}
                                onChange={(value) => {
                                  const changed = synchronizeModelMetadataFastSupport(metadataImportDocument, slug, value as ModelFastSupportMode);
                                  if (!changed) {
                                    setMetadataImportError(t("请先修正当前模型的 JSON 配置，再设置 Fast 支持。"));
                                    return;
                                  }
                                  setMetadataImportDocument(changed.document);
                                  setMetadataImportPreview(changed.preview);
                                  setImportPrefillSource("existing");
                                  setMetadataImportError("");
                                }}
                                options={[
                                  { value: "inherit", label: t("继承模型默认能力") },
                                  { value: "supported", label: t("明确支持 priority") },
                                  { value: "unsupported", label: t("不支持 priority") },
                                ]}
                              />
                              <p className="field-hint">{t("按当前供应商逐模型声明。仅在上游支持 service_tier=priority 时选择支持；继承会清除自定义声明，取消不会保存修改。")}</p>
                            </Field>
                            {profile.protocol === "responses" ? (
                              <Field label={t("工具模式")}>
                                <AppSelect
                                  ariaLabel={t("工具模式")}
                                  value={modelToolMode(metadataImportPreview?.metadata)}
                                  options={[
                                    { value: "inherit", label: t("默认") },
                                    { value: "direct", label: t("直接调用") },
                                    { value: "code_mode_only", label: "Code Mode" },
                                  ]}
                                  onChange={(value) => {
                                    const changed = synchronizeModelMetadataToolMode(metadataImportDocument, slug, value as ModelToolMode);
                                    if (!changed) { setMetadataImportError(t("请先修正当前模型的 JSON 配置。")); return; }
                                    setMetadataImportDocument(changed.document);
                                    setMetadataImportPreview(changed.preview);
                                    setImportPrefillSource(changed.document === builtinDocument ? "builtin" : "existing");
                                    setMetadataImportError("");
                                  }}
                                />
                                <p className="field-hint">{t("Code Mode 只提供 exec 工具，需原生 Responses 上游支持。不会改动 tool_search 设置。")}</p>
                              </Field>
                            ) : null}
                            <div className="form-row">
                              <Field label={t("Responses Lite 支持")}>
                                <AppSelect value={metadataImportPreview?.metadata.use_responses_lite === true ? "supported" : metadataImportPreview?.metadata.use_responses_lite === false ? "unsupported" : "inherit"}
                                  options={[{ value: "inherit", label: t("继承模型默认能力") }, { value: "supported", label: t("明确支持 Lite") }, { value: "unsupported", label: t("标准 Responses") }]}
                                  onChange={(value) => {
                                    const changed = synchronizeModelMetadataLiteSupport(
                                      metadataImportDocument, slug, value as "inherit" | "supported" | "unsupported",
                                      builtinDocument,
                                    );
                                    if (!changed) { setMetadataImportError(t("请先修正当前模型的 JSON 配置。")); return; }
                                    setMetadataImportDocument(changed.document);
                                    setMetadataImportPreview(changed.preview);
                                    setImportPrefillSource(changed.document === builtinDocument ? "builtin" : "existing");
                                    setMetadataImportError("");
                                  }} />
                                <p className="field-hint">{profile.relayMode === "pureApi" && profile.protocol === "responses"
                                  && metadataImportPreview?.metadata.use_responses_lite == null
                                  ? t("纯 API 供应商的受管目录默认使用标准 Responses。") : t("只为已核实支持 Lite 的上游选择支持。")}</p>
                              </Field>
                              <Field label={t("Multi Agent 协议")}>
                                <AppSelect value={modelMultiAgentMode(metadataImportPreview?.metadata)}
                                  options={[
                                    { value: "inherit", label: t("跟随供应商设置") },
                                    { value: "v1", label: t("v1（经典）") },
                                    { value: "v2", label: t("v2（新版）") },
                                    { value: "disabled", label: t("关闭子代理") },
                                  ]}
                                  onChange={(value) => {
                                    const changed = synchronizeModelMetadataMultiAgentVersion(metadataImportDocument, slug, value as ModelMultiAgentMode);
                                    if (!changed) { setMetadataImportError(t("请先修正当前模型的 JSON 配置。")); return; }
                                    setMetadataImportDocument(changed.document); setMetadataImportPreview(changed.preview); setImportPrefillSource("existing"); setMetadataImportError("");
                                  }} />
                                <p className="field-hint">{t("v2 需上游支持加密子代理载荷，转 Chat 协议的中转请选 v1；仅新会话生效。")}</p>
                              </Field>
                            </div>
                            <Textarea
                              autoFocus
                              value={metadataImportDocument}
                              onChange={(event) => {
                                const document = event.currentTarget.value;
                                setImportPrefillSource("existing");
                                setMetadataImportDocument(document);
                                setMetadataImportError("");
                                const parsed = parseModelMetadataDocument(document, slug);
                                if (!parsed.ok) {
                                  setMetadataImportPreview(null);
                                  setMetadataImportError(t(parsed.error));
                                  return;
                                }
                                setMetadataImportPreview(parsed.value);
                                // 实时替换：JSON 里的窗口/压缩比即时写回模型行输入框（所见即所得）。
                                if (metadataImportTarget) {
                                  const row = modelWindowRows[metadataImportTarget.index];
                                  if (row) {
                                    const patch = importDocumentSyncPatch(row, parsed.value);
                                    if (suffixWindowString(row.model)) delete patch.window;
                                    if (patch.window !== undefined || patch.autoCompact !== undefined) {
                                      updateModelWindowRow(metadataImportTarget.index, patch);
                                    }
                                  }
                                }
                              }}
                              placeholder={t("需要补充供应商模型信息时填写；不填则使用 Codex++ 默认配置（自动压缩 90%、图片原样发送）。从供应商的 models.json 或 model.json 复制，支持多个模型。")}
                              rows={7}
                            />
                            {importPrefillSource === "builtin" && Boolean(metadataImportPreview?.metadata.base_instructions) ? (
                              <p className="field-hint">{t("这里预填了内置模型指令。Codex 会按模板生成请求前缀，建议保留默认值。清空并保存会移除自定义覆盖。")}</p>
                            ) : null}
                            {metadataImportError ? <div className="relay-model-metadata-import-error" role="alert">{metadataImportError}</div> : null}
                            {metadataImportPreview?.contextWindow && row.window.trim() && metadataImportPreview.contextWindow !== row.window.trim() ? (
                              <div className="relay-model-metadata-import-warning" role="status">
                                {tf("文档里的上下文窗口是 {0}，当前列填的是 {1}，已保留当前值；要用文档的值请先清空窗口。", [metadataImportPreview.contextWindow, row.window.trim()])}
                              </div>
                            ) : null}
                            {metadataImportPreview?.ignoredFields.length ? (
                              <div className="relay-model-metadata-import-warning" role="status">
                                {tf("以下字段由 Codex++ 计算或维护，导入不会覆盖：{0}", [metadataImportPreview.ignoredFields.join(", ")])}
                              </div>
                            ) : null}
                            <div className="relay-model-metadata-import-actions">
                              <div className="relay-model-import-copy">
                                <strong>{slug}</strong>
                                {metadataSourceTags({
                                  slug,
                                  imported,
                                  builtinMatch: builtinQueryState?.status === "error" ? null : builtinMatch,
                                  builtinIndexSlug: builtinIndex.get(modelMetadataKey(slug)),
                                  // 回退模板名从后端 fallback 字段实时取，不写死
                                  fallbackSlug: builtinMatch?.fallback?.slug,
                                }).map((tag) => (
                                  (() => {
                                    const localized = localizeMetadataSourceTag(tag);
                                    return (
                                      <span
                                        key={tag.kind}
                                        className={`relay-model-source-badge relay-model-source-${tag.tone}`}
                                        title={localized.title}
                                      >
                                        {localized.text}
                                      </span>
                                    );
                                  })()
                                ))}
                              </div>
                              <div className="relay-model-metadata-import-flow">
                                {/* 四个按钮恒定渲染：只用置灰表达可用性，不再随状态出现/消失 */}
                                <Button
                                  disabled={importControls?.rematch.disabled ?? true}
                                  onClick={() => void rematchBuiltinImport(slug)}
                                  size="sm"
                                  title={t(importControls?.rematch.title ?? "重新匹配")}
                                  type="button"
                                  variant="ghost"
                                >
                                  {t("重新匹配")}
                                </Button>
                                <Button
                                  disabled={importControls?.clear.disabled ?? true}
                                  onClick={() => clearImportDocument()}
                                  size="sm"
                                  title={t(importControls?.clear.title ?? "清除")}
                                  type="button"
                                  variant="ghost"
                                >
                                  {t("清除")}
                                </Button>
                                <Button
                                  disabled={importControls?.cancel.disabled ?? true}
                                  onClick={cancelModelMetadataImport}
                                  size="sm"
                                  title={t(importControls?.cancel.title ?? "取消")}
                                  type="button"
                                  variant="ghost"
                                >
                                  {t("取消")}
                                </Button>
                                <Button
                                  disabled={importControls?.save.disabled ?? true}
                                  onClick={applyModelMetadataImport}
                                  size="sm"
                                  type="button"
                                  title={t(importControls?.save.title ?? "保存此模型")}
                                >
                                  {t(importControls?.save.label ?? "保存此模型")}
                                </Button>
                              </div>
                            </div>
                            {gatewayProviderBaseUrl?.trim() ? (
                              <ModelReasoningVerify
                                levels={reasoning.levels}
                                mode={reasoningMode}
                                model={modelSlugFromRowName(slug)}
                                open={verifyModel === slug}
                                onToggle={() => setVerifyModel(verifyModel === slug ? null : slug)}
                                onApply={(next) => commitModelMetadata(
                                  setModelReasoningLevelsForSlug(
                                    profile.modelMetadata,
                                    rowMetadataKey ?? slug,
                                    next,
                                    reasoning.defaultLevel && next.includes(reasoning.defaultLevel) ? reasoning.defaultLevel : null,
                                  ),
                                )}
                                providerId={gatewayProviderId ?? ""}
                              />
                            ) : null}
                          </section>
                        ) : null}
                          </>
                        )}
                      </SortableModelWindowEntry>
                        );
                      })}
                    </SortableContext>
                  </DndContext>
                </div>
            ) : (
              <p className="pf-note">{t("还没有配置模型；可点上方「添加模型」或「从上游获取」。")}</p>
            )}
                {modelRowsError ? <div className="relay-model-metadata-import-error" role="alert">{modelRowsError}</div> : null}
                <p className="pf-hint">
                  {t("自动压缩留空沿用默认；需要自定义 Fast（priority）或元数据，点对应行右侧的配置图标。")}
                </p>
                {modelWindowRows.some((row) => row.autoCompact.trim()) ? (
                  <p className="pf-hint">
                    {t("Codex 额外估算历史推理时可能提前压缩。经本地代理的请求可在「会话 → Codex → 修复与维护」开启「按上报用量判断压缩（实验）」。如在一轮结束时提前压缩，请检查 Codex++ 设置里的「回合结束后压缩」。")}
                  </p>
                ) : null}
            </section>
            {showApiFields ? (
              <section className="pf-section relay-field-model-routes">
                <h4>
                  {t("单模型协议转换")}
                  <small>{t("精确匹配模型并转发到 Responses 供应商")}</small>
                  <button
                    className="pf-action"
                    disabled={modelRouteTargets.length === 0}
                    onClick={() => updateDraft({ modelRoutes: [...modelRoutes, { model: "", targetRelayId: "", targetModel: "" }] })}
                    title={modelRouteTargets.length === 0 ? t("请先创建一个 Responses API 目标供应商") : t("添加协议转换")}
                    type="button"
                  >
                    <Plus />
                    {t("添加协议转换")}
                  </button>
                </h4>
                {modelRoutes.length ? (
                  <div className="relay-model-route-editor">
                    <div className="relay-model-route-row relay-model-route-head">
                      <span>{t("匹配模型")}</span>
                      <span>{t("目标供应商")}</span>
                      <span>{t("目标模型（可选）")}</span>
                    </div>
                    {modelRoutes.map((route, index) => (
                      <div className="relay-model-route-row" key={`model-route-${index}`}>
                        <Input
                          value={route.model}
                          onChange={(event) => updateModelRoute(index, { model: event.currentTarget.value })}
                          placeholder={t("例：gpt-5.6-luna")}
                        />
                        <AppSelect
                          ariaLabel={t("目标供应商")}
                          value={route.targetRelayId}
                          onChange={(targetRelayId) => updateModelRoute(index, { targetRelayId })}
                          options={[
                            { value: "", label: t("选择 Responses 供应商"), disabled: true },
                            ...modelRouteTargets.map((candidate) => ({ value: candidate.id, label: candidate.name || candidate.id })),
                          ]}
                          size="sm"
                        />
                        <Input
                          value={route.targetModel}
                          onChange={(event) => updateModelRoute(index, { targetModel: event.currentTarget.value })}
                          placeholder={t("留空保持原模型名")}
                        />
                        <button
                          aria-label={t("删除协议转换")}
                          className="pf-icon"
                          onClick={() => updateDraft({ modelRoutes: modelRoutes.filter((_, routeIndex) => routeIndex !== index) })}
                          title={t("删除协议转换")}
                          type="button"
                        >
                          <Trash2 />
                        </button>
                      </div>
                    ))}
                  </div>
                ) : (
                  <p className="pf-hint">
                    {t("仅在当前供应商启用时生效；精确匹配模型名并使用目标供应商的 URL 与 Key。目标必须是 Responses API，且需要从 Codex++ 启动。")}
                  </p>
                )}
              </section>
            ) : null}
            {showApiFields && modelWindowRows.some((row) => row.imageHandling === "vlm") ? (
              <section className="pf-section relay-vlm-section">
                <h4>{t("Vision Analysis Provider")}</h4>
                <div className="relay-three-col">
                  <div className="pf-field">
                    <span>{t("VLM 复用供应商")}</span>
                    <AppSelect
                      ariaLabel={t("VLM 复用供应商")}
                      onChange={(value) => updateDraft({ vlmProviderId: value })}
                      options={vlmProviderOptions}
                      size="sm"
                      value={profile.vlmProviderId || ""}
                    />
                  </div>
                  <div className="pf-field">
                    <span>{t("VLM 协议")}</span>
                    <AppSelect
                      ariaLabel={t("VLM 协议")}
                      onChange={(value) => updateDraft({ vlmProtocol: value })}
                      options={[
                        { value: "", label: t("自动（跟随供应商 / 默认 Chat）") },
                        { value: "chatCompletions", label: "OpenAI Chat Completions" },
                        { value: "anthropicMessages", label: "Anthropic Messages" },
                        { value: "responses", label: "OpenAI Responses" },
                      ]}
                      size="sm"
                      value={profile.vlmProtocol || ""}
                    />
                  </div>
                  <div className="pf-field">
                    <span>{t("VLM 图片编码")}</span>
                    <AppSelect
                      ariaLabel={t("VLM 图片编码")}
                      onChange={(value) => updateDraft({ vlmImageEncoding: value })}
                      options={[
                        { value: "", label: t("自动") },
                        { value: "dataUrl", label: t("Data URL（base64）") },
                        { value: "base64", label: t("Anthropic base64 图片块") },
                        { value: "httpUrl", label: t("仅 HTTP(S) 图片 URL") },
                      ]}
                      size="sm"
                      value={profile.vlmImageEncoding || ""}
                    />
                  </div>
                </div>
                <div className="relay-three-col">
                  <div className="pf-field">
                    <span>{t("VLM API Key")}</span>
                    <div className="pf-key">
                      <Input
                        aria-label={t("VLM API Key")}
                        className="pf-mono"
                        onChange={(event) => updateDraft({ vlmApiKey: event.currentTarget.value })}
                        placeholder={vlmUsesProvider ? t("留空沿用所选供应商 Key") : "sk-..."}
                        type={showVlmApiKey ? "text" : "password"}
                        value={profile.vlmApiKey}
                      />
                      <button
                        aria-label={showVlmApiKey ? t("隐藏 VLM API Key") : t("显示 VLM API Key")}
                        aria-pressed={showVlmApiKey}
                        className="pf-icon"
                        onClick={() => setShowVlmApiKey((value) => !value)}
                        title={showVlmApiKey ? t("隐藏 VLM API Key") : t("显示 VLM API Key")}
                        type="button"
                      >
                        {showVlmApiKey ? <EyeOff /> : <Eye />}
                      </button>
                    </div>
                  </div>
                  <label className="pf-field">
                    <span>{t("VLM Model")}</span>
                    <Input
                      className="pf-mono"
                      onChange={(event) => updateDraft({ vlmModel: event.currentTarget.value })}
                      placeholder={vlmUsesProvider ? t("留空沿用所选供应商默认模型") : "qwen-vl-plus"}
                      value={profile.vlmModel}
                    />
                  </label>
                  <label className="pf-field">
                    <span>{t("VLM Base URL")}</span>
                    <Input
                      className="pf-mono"
                      onChange={(event) => updateDraft({ vlmBaseUrl: event.currentTarget.value })}
                      placeholder={vlmUsesProvider ? t("留空沿用所选供应商地址") : "https://dashscope.aliyuncs.com/compatible-mode/v1"}
                      value={profile.vlmBaseUrl}
                    />
                  </label>
                </div>
                <p className="pf-hint">
                  {t("支持直接复用已配置供应商（继承协议、地址、请求头、Key 与代理），或显式指定 VLM 协议与图片编码（例如 OpenCode Go / OpenGateway 使用 Anthropic Messages + base64）。")}
                </p>
                {modelWindowRows.some((row) => row.imageHandling === "vlm") && !vlmUsesProvider && (!profile.vlmApiKey || !profile.vlmModel || !profile.vlmBaseUrl) ? (
                  <p className="pf-note" data-tone="error">{t("VLM 配置不完整：请选择要复用的供应商，或填写完整的 API Key、Model 和 Base URL，否则 VLM 不会生效。")}</p>
                ) : null}
                <div className="vlm-test-entry">
                  <Button
                    onClick={() => setVlmTestOpen((v) => !v)}
                    size="sm"
                    type="button"
                    variant="secondary"
                  >
                    {vlmTestOpen ? t("收起测试面板") : t("测试 VLM")}
                  </Button>
                </div>
                {vlmTestOpen ? <VlmTestPanel profile={profile} onClose={() => setVlmTestOpen(false)} /> : null}
              </section>
            ) : null}
        </>
      ) : null}
      {activeTab === "requests" && showApiFields ? (
        <>
          <section className="pf-section">
            <h4>{t("请求参数")}</h4>
            <div className="relay-two-col">
              <div className="pf-field relay-field-session-provider">
                <span>{t("Codex 会话身份")}</span>
                <AppSelect
                  ariaLabel={t("Codex 会话身份")}
                  onChange={(value) => updateDraft({ sessionProvider: value })}
                  options={[
                    { value: "custom", label: t("Custom（默认）") },
                    {
                      value: "openai",
                      label: t("OpenAI（兼容 ChatGPT Remote）"),
                      disabled: !canUseOpenAiSessionProvider || profile.protocol !== "responses",
                    },
                  ]}
                  size="sm"
                  value={sessionProvider}
                />
                <p
                  className="pf-hint"
                  title={profile.protocol !== "responses"
                    ? t("OpenAI 会话身份需要 Responses API；Chat Completions 不支持远程压缩。")
                    : canUseOpenAiSessionProvider
                      ? t("选择 OpenAI 后，Codex Remote 会把当前会话识别为 ChatGPT 会话；中转仍使用 custom 表。")
                      : t("官方登录未混入 API 时不写入会话 provider")}
                >
                  {profile.protocol !== "responses"
                    ? t("仅 Responses API 可选 OpenAI 会话身份")
                    : t("兼容 Codex Remote 会话识别")}
                </p>
              </div>
              <div className="pf-field relay-field-multi-agent">
                <span>{t("Multi Agent 协议")}</span>
                <AppSelect
                  ariaLabel={t("Multi Agent 协议")}
                  onChange={(value) => updateDraft({ multiAgent: value === "v1" || value === "v2" ? value : "" })}
                  options={[
                    { value: "auto", label: t("自动（推荐）") },
                    { value: "v1", label: t("v1（经典，转 Chat 中转适用）") },
                    { value: "v2", label: t("v2（新版，需上游支持加密载荷）") },
                  ]}
                  size="sm"
                  value={profile.multiAgent === "v1" || profile.multiAgent === "v2" ? profile.multiAgent : "auto"}
                />
                <p
                  className="pf-hint"
                  title={t("子代理协议的供应商级默认；模型元数据里的 multi_agent_version 声明优先于它。选 v1 会在使用该供应商或聚合目录含 v1 时压下 [features] multi_agent_v2，切走时自动还原。重启 Codex 新会话生效。")}
                >
                  {t("供应商的子代理协议默认版本（重启 Codex 新会话生效）")}
                </p>
              </div>
              <label className="pf-field relay-field-user-agent">
                <span>User-Agent</span>
                <Input
                  onChange={(event) => updateDraft({ userAgent: event.currentTarget.value })}
                  placeholder={t("留空使用默认值")}
                  value={profile.userAgent}
                />
              </label>
              <label className="pf-field relay-field-auto-review-model">
                <span>{t("自动审批模型")}</span>
                <Input
                  className="pf-mono"
                  onChange={(event) => updateDraft({ autoReviewModel: event.currentTarget.value })}
                  placeholder={t("留空则原样转发 codex-auto-review")}
                  value={profile.autoReviewModel ?? ""}
                />
              </label>
            </div>
          </section>
          <section className="pf-section">
            <h4>{t("代理")}<small>{t("直连时这个供应商的请求怎么走代理")}</small></h4>
            <DirectProxyField key={profile.id} proxy={proxy} />
            {gatewayProxy ? (
              <div className="relay-gateway-proxy-inline">
                <ProviderGatewayProxyFields
                  autoFocusInput={false}
                  mode={gatewayProxy.mode}
                  onChangeMode={gatewayProxy.onChangeMode}
                  onChangeProxy={gatewayProxy.onChangeValue}
                  proxy={gatewayProxy.value}
                  subtitle={t("聚合模式下经本地服务转发给这个供应商的代理")}
                  title={t("本地服务代理")}
                />
                {gatewayProxy.error ? <p className="pf-note" data-tone="error">{gatewayProxy.error}</p> : null}
              </div>
            ) : null}
          </section>
          <section className="pf-section">
            <h4>{t("自定义请求头")}{customHeaderCount ? <em>{customHeaderCount}</em> : null}</h4>
            <div className="relay-custom-headers">
              <RelayHeaderRows onChange={(customHeaders) => updateDraft({ customHeaders })} rows={profile.customHeaders || []} />
            </div>
            <p className="pf-hint">
              {t("自定义请求头会同时用于测试连接、模型列表与实际代理请求。")} {t("Host、Content-Length 等传输头由协议层掌控，不能覆盖；配置 Authorization 时以它为准，不再注入 API Key。")}
            </p>
            {customHeadersError ? <p className="pf-note" data-tone="error">{customHeadersError}</p> : null}
          </section>
          <section className="pf-section">
            <details
              className="relay-compat-group"
              open={compatOpen ?? compatEnabledCount > 0}
              onToggle={(event) => setCompatOpen(event.currentTarget.open)}
            >
              <summary>
                <ChevronDown aria-hidden="true" className="relay-fold-chevron h-4 w-4" />
                <strong>{t("高级兼容选项")}</strong>
                <small>{compatEnabledCount ? tf("已开启 {0} 项", [compatEnabledCount]) : t("全部关闭；只在上游明确需要时开启")}</small>
              </summary>
              <div className="relay-compat-body">
                <label
                  className={`switch-row compact relay-switch-row relay-field-standard${profile.protocol === "chatCompletions" ? "" : " is-disabled"}`}
                  title={profile.protocol === "chatCompletions" ? undefined : t("仅在上游协议为 Chat Completions 时可用。Responses API 会原样转发。")}
                >
                  <input
                    checked={profile.standardOpenaiProtocol}
                    disabled={profile.protocol !== "chatCompletions"}
                    onChange={(event) =>
                      updateDraft({ standardOpenaiProtocol: event.currentTarget.checked })
                    }
                    type="checkbox"
                  />
                  <span>
                    <strong>{t("纯标准协议")}</strong>
                    <small>
                      {t("强制走标准 OpenAI 协议，不注入厂商私有 reasoning 参数。面向只认标准 OpenAI 字段、拒绝厂商私有参数的第三方网关。")}
                      {" "}
                      {t("若网关提示 thinking type: adaptive 无效，可启用此项后重试；这会停用厂商私有推理参数。")}
                    </small>
                  </span>
                  <ToggleVisual />
                </label>
                <label className="switch-row compact relay-switch-row">
                  <input
                    checked={promptPrefix.value}
                    onChange={(event) => promptPrefix.onChange(event.currentTarget.checked)}
                    type="checkbox"
                  />
                  <span><strong>{t("前缀稳定层")}</strong><small>{t("仅在转为 Chat Completions 时整理历史块顺序、移除 image_resize_notice。使用原生 Responses 时可保持关闭。")}</small></span>
                  <ToggleVisual />
                </label>
                <label
                  className={`switch-row compact relay-switch-row relay-field-search-history${profile.protocol === "responses" ? "" : " is-disabled"}`}
                  title={profile.protocol === "responses" ? undefined : t("仅限 Responses API。")}
                >
                  <input
                    checked={profile.webSearchHistoryCompat}
                    disabled={profile.protocol !== "responses"}
                    onChange={(event) =>
                      updateDraft({ webSearchHistoryCompat: event.currentTarget.checked })
                    }
                    type="checkbox"
                  />
                  <span>
                    <strong>{t("搜索历史压缩兼容（实验）")}</strong>
                    <small>{t("当上游压缩包含联网搜索记录的对话时报错「response protection is unavailable」，开启此项由本地代理兼容改写历史记录（仅 Responses API）。")}</small>
                  </span>
                  <ToggleVisual />
                </label>
                {showApiFields && showLocalCompaction ? (
                  <label className="switch-row compact relay-switch-row relay-field-local-compaction">
                    <input
                      checked={profile.localCompactionPromptAtEnd === true}
                      onChange={(event) => updateDraft({ localCompactionPromptAtEnd: event.currentTarget.checked })}
                      type="checkbox"
                    />
                    <span>
                      <strong>{t("本地压缩缓存复用（实验）")}</strong>
                      <small>{t("实测可改善压缩请求的缓存命中概率，但不保证每次命中，也不保证后置压缩提示不影响摘要质量。缓存按 Key 隔离，切换或轮换 Key 可能降低命中率。未命中供应商缓存时，补回的工具声明会增加输入 token 开销；上游若忽略禁用工具调用要求，可能返回空摘要。默认关闭。")}</small>
                    </span>
                    <ToggleVisual />
                  </label>
                ) : null}
                {profile.protocol === "responses" ? <>
                  <label className="switch-row compact relay-switch-row">
                    <input type="checkbox" checked={profile.trustUpstreamCatalogLite === true} onChange={(event) => updateDraft({ trustUpstreamCatalogLite: event.currentTarget.checked })} />
                    <span><strong>{t("保留外部目录的 Lite 声明")}</strong><small>{t("仅在已确认上游支持时启用；保留每个模型的显式声明，不会为全部模型开启 Lite。")}</small></span><ToggleVisual />
                  </label>
                  <label className="switch-row compact relay-switch-row">
                    <input type="checkbox" checked={profile.strictResponsesReasoning === true} onChange={(event) => updateDraft({ strictResponsesReasoning: event.currentTarget.checked })} />
                    <span><strong>{t("严格 Responses 推理历史兼容")}</strong><small>{t("仅当目标上游接受当前账号的加密历史时启用。混合推理只发送可识别的加密信封；占位或无效密文会明确报错。本地记录不变。")}</small></span><ToggleVisual />
                  </label>
                </> : null}
                <CompatToggles onChange={(patch) => updateDraft(patch)} values={profile} variant="direct" protocol={profile.protocol} />
                {profile.relayMode === "pureApi" ? (
                  <label className="switch-row compact relay-switch-row relay-field-pure-api-image-generation">
                    <input type="checkbox" checked={profile.pureApiImageGeneration === true} onChange={(event) => updateDraft({ pureApiImageGeneration: event.currentTarget.checked })} />
                    <span><strong>{t("纯 API 启用 Codex 原生生图（实验）")}</strong><small>{t("Codex 默认只在登录 ChatGPT 时注册 image_gen 工具。开启后 Codex++ 在 config.toml 里写入占位请求头让 Codex 注册该工具，生图请求经本地代理发给本供应商的 /images/generations、/images/edits，占位头不会发往上游。上游需支持 OpenAI 图片接口；依赖 Codex 内部判据，Codex 更新后可能失效。默认关闭。")}</small></span><ToggleVisual />
                  </label>
                ) : null}
              </div>
            </details>
            {profile.protocol !== "responses" ? (
              <p className="pf-hint">
                {profile.protocol === "anthropicMessages"
                  ? t("此上游说 Anthropic Messages（/v1/messages）：本地 127.0.0.1:57321 会把请求转成 Anthropic 协议发出，再转回 Responses，需要从 Codex++ 启动 Codex。")
                  : profile.protocol === "gemini"
                    ? t("此上游说 Google Gemini（/v1beta/models/...:streamGenerateContent）：本地 127.0.0.1:57321 会把请求转成 Gemini 原生协议发出，再转回 Responses，需要从 Codex++ 启动 Codex。")
                    : t("此上游会通过本地 127.0.0.1:57321 转成 Responses API，需要从 Codex++ 启动 Codex。")}
              </p>
            ) : null}
          </section>
        </>
      ) : null}
      {activeTab === "advanced" ? (
        <section className="pf-section">
          <h4>{t("上下文默认值")}<small>{t("留空即沿用全局默认值")}</small></h4>
          <div className="relay-two-col">
            <label className="pf-field relay-field-context-window">
              <span>{t("上下文大小")}</span>
              <Input
                className="pf-mono"
                inputMode="numeric"
                onChange={(event) => updateDraft({ contextWindow: normalizeTokenCountInput(event.currentTarget.value) })}
                placeholder={t("留空不改写，例如 200000")}
                value={profile.contextWindow}
              />
            </label>
            <label className="pf-field relay-field-auto-compact">
              <span>{t("压缩上下文大小")}</span>
              <Input
                className="pf-mono"
                inputMode="numeric"
                onChange={(event) => updateDraft({ autoCompactLimit: normalizeTokenCountInput(event.currentTarget.value) })}
                placeholder={t("留空不改写，例如 160000")}
                value={profile.autoCompactLimit}
              />
            </label>
          </div>
        </section>
      ) : null}
    </div>
  );
}

type VlmTestState =
  | { kind: "idle" }
  | { kind: "running" }
  | { kind: "done"; result: TestVlmResult };

type TestVlmResult = {
  status: string;
  message: string;
  vlmStatus: string;
  httpCode: number | null;
  durationMs: number;
  error: string | null;
  description: string | null;
  model: string;
  rawRequest: string | null;
  rawResponse: string | null;
};

const VLM_TEST_MAX_IMAGE_BYTES = 10 * 1024 * 1024;

/// 方向 C：选图即测 + 排障增强（spec §4）。
/// 选完文件自动开跑；失败时给通俗诊断 + 复制错误 + 原始请求/响应折叠。
function VlmTestPanel({
  profile,
  onClose,
}: {
  profile: Pick<
    RelayProfile,
    "vlmProviderId" | "vlmProtocol" | "vlmImageEncoding" | "vlmApiKey" | "vlmModel" | "vlmBaseUrl"
  >;
  onClose: () => void;
}) {
  const [dataUrl, setDataUrl] = useState<string | null>(null);
  const [imageUrlInput, setImageUrlInput] = useState("");
  const [state, setState] = useState<VlmTestState>({ kind: "idle" });
  const [showRaw, setShowRaw] = useState(false);
  const [localError, setLocalError] = useState<string | null>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);
  const tr = (zh: string, params?: string[]) => (params ? tf(zh, params) : t(zh));

  const runTest = async (url: string) => {
    setState({ kind: "running" });
    setLocalError(null);
    try {
      const res = await invoke<TestVlmResult>("test_vlm", {
        request: {
          providerId: profile.vlmProviderId || "",
          protocol: profile.vlmProtocol || "",
          imageEncoding: profile.vlmImageEncoding || "",
          apiKey: profile.vlmApiKey,
          model: profile.vlmModel,
          baseUrl: profile.vlmBaseUrl,
          imageDataUrl: url,
        },
      });
      setState({ kind: "done", result: res });
    } catch (error) {
      const msg = error instanceof Error ? error.message : String(error);
      setState({
        kind: "done",
        result: {
          status: "failed",
          message: msg,
          vlmStatus: "client_error",
          httpCode: null,
          durationMs: 0,
          error: msg,
          description: null,
          model: profile.vlmModel,
          rawRequest: null,
          rawResponse: null,
        },
      });
    }
  };

  // 选图即测：选完文件自动发起，无需二次点击（spec §4）。
  const onFile = (file: File | undefined) => {
    if (!file) return;
    if (!file.type.startsWith("image/")) {
      setLocalError(t("请选择图片文件。"));
      return;
    }
    if (file.size > VLM_TEST_MAX_IMAGE_BYTES) {
      setLocalError(t("图片超过 10MB，请换一张较小的图片。"));
      return;
    }
    const reader = new FileReader();
    reader.onerror = () => setLocalError(t("读取图片失败，请重新选择"));
    reader.onload = () => {
      const url = typeof reader.result === "string" ? reader.result : null;
      if (url) {
        setDataUrl(url);
        void runTest(url);
      }
    };
    reader.readAsDataURL(file);
  };

  const onTestImageUrl = () => {
    const trimmed = imageUrlInput.trim();
    if (!/^https?:\/\//i.test(trimmed)) {
      setLocalError(t("请输入以 http:// 或 https:// 开头的图片 URL。"));
      return;
    }
    setDataUrl(trimmed);
    void runTest(trimmed);
  };

  // 复制完整排障信息（诊断 + 原始报文，无 API Key），可直接贴 issue（spec §3）。
  const copyError = async () => {
    if (state.kind !== "done") return;
    const r = state.result;
    const text = [
      vlmTestTranslation(r.vlmStatus, r.httpCode ?? undefined, r.durationMs, tr),
      `model: ${r.model}`,
      r.httpCode != null ? `HTTP ${r.httpCode}` : null,
      r.error ? `error: ${r.error}` : null,
      r.rawRequest ? `--- request ---\n${r.rawRequest}` : null,
      r.rawResponse ? `--- response ---\n${r.rawResponse}` : null,
    ]
      .filter((x) => x !== null)
      .join("\n");
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      setLocalError(t("复制失败，请从报文中手动复制。"));
    }
  };

  const done = state.kind === "done" ? state.result : null;
  const running = state.kind === "running";
  const formReady = Boolean((profile.vlmProviderId || "").trim())
    || (Boolean(profile.vlmApiKey) && Boolean(profile.vlmModel) && Boolean(profile.vlmBaseUrl));
  const canRun = !!dataUrl && formReady;

  return (
    <div className="vlm-test-panel">
      <div className="modal-head">
        <div>
          <h2>{t("测试 VLM")}</h2>
          <p className="modal-message">
            {t("选一张图片或输入 HTTP(S) 图片 URL 立即验证当前 VLM 配置（使用表单当前值，无需保存）。")}
          </p>
        </div>
        <button className="toast-close" aria-label={t("关闭窗口")} onClick={onClose} type="button">×</button>
      </div>

      <div className="vlm-test-upload">
        <input
          ref={fileInputRef}
          accept="image/*"
          onChange={(e) => {
            onFile(e.currentTarget.files?.[0]);
            e.currentTarget.value = "";
          }}
          type="file"
          style={{ display: "none" }}
        />
        <Button disabled={running || !formReady} onClick={() => fileInputRef.current?.click()} size="sm" type="button" variant="secondary">
          {dataUrl ? t("换图并测试") : t("选择图片并测试")}
        </Button>
        <div className="vlm-test-url-row">
          <Input
            aria-label={t("测试图片 URL")}
            className="pf-mono"
            onChange={(event) => setImageUrlInput(event.currentTarget.value)}
            placeholder="https://example.com/sample.png"
            value={imageUrlInput}
          />
          <Button disabled={running || !formReady || !imageUrlInput.trim()} onClick={onTestImageUrl} size="sm" type="button" variant="secondary">
            {t("测试图片 URL")}
          </Button>
        </div>
        {dataUrl ? <img alt={t("图片预览")} className="vlm-test-preview" src={dataUrl} /> : null}
        {running ? (
          <p className="vlm-test-running">
            <span className="vlm-test-spinner" aria-hidden="true" />
            {t("正在调用 VLM…")}
          </p>
        ) : null}
      </div>

      {localError ? <p className="field-hint warn">{localError}</p> : null}

      {done ? (
        <div className="vlm-test-result">
          <p className="vlm-test-summary" role="status">
            {vlmTestTranslation(done.vlmStatus, done.httpCode ?? undefined, done.durationMs, tr)}
          </p>
          {done.vlmStatus !== "ok" && done.error ? (
            <p className="field-hint warn">{done.error}</p>
          ) : null}
          {done.description ? (
            <pre className="vlm-test-description">{done.description}</pre>
          ) : null}
          {done.vlmStatus !== "ok" ? (
            <button className="vlm-test-detail-toggle" onClick={() => void copyError()} type="button">
              {t("复制错误")}
            </button>
          ) : null}
          <button
            className="vlm-test-detail-toggle"
            aria-expanded={showRaw}
            onClick={() => setShowRaw((v) => !v)}
            type="button"
          >
            {showRaw ? t("隐藏原始报文") : t("显示原始报文")}
          </button>
          {showRaw ? (
            <div className="vlm-test-raw">
              <div className="label">{t("原始请求")}</div>
              <pre className="vlm-test-description">{done.rawRequest ?? "-"}</pre>
              <div className="label">{t("原始响应")}</div>
              <pre className="vlm-test-description">{done.rawResponse ?? "-"}</pre>
            </div>
          ) : null}
        </div>
      ) : null}

      <Toolbar>
        {dataUrl ? (
          <Button disabled={!canRun || running} onClick={() => dataUrl && void runTest(dataUrl)} type="button">
            {t("重测")}
          </Button>
        ) : null}
        <Button onClick={onClose} type="button" variant="secondary">
          {t("收起")}
        </Button>
      </Toolbar>
    </div>
  );
}

function AggregateModeChooser({ onSelect }: { onSelect: (mode: AggregateMode) => void }) {
  return (
    <div className="aggregate-mode-chooser">
      <div className="aggregate-mode-chooser-copy">
        <h2>{t("先选择类型")}</h2>
        <p>{t("故障转移与模型聚合彼此独立；选择后只显示对应的成员和路由表单。")}</p>
      </div>
      <div className="aggregate-mode-choice-grid">
        <button className="mode-option aggregate-mode-choice" onClick={() => onSelect("provider")} type="button">
          <strong>{t("故障转移")}</strong>
          <span>{t("多个供应商组成请求池，支持失败切换、会话轮转、请求轮转和权重。")}</span>
        </button>
        <button className="mode-option aggregate-mode-choice" onClick={() => onSelect("model")} type="button">
          <strong>{t("模型聚合")}</strong>
          <span>{t("把成员模型合并到 Codex 列表，选择模型后固定发送到对应供应商。")}</span>
        </button>
      </div>
    </div>
  );
}

function AggregateRelayProfileEditor({
  profile,
  form,
  onProfileChange,
}: {
  profile: RelayProfile;
  form: BackendSettings;
  onProfileChange: (value: RelayProfile) => void;
}) {
  const candidates = aggregateMemberCandidates(form.relayProfiles, profile.id);
  const aggregate = normalizeAggregateConfig(profile.aggregate, candidates);
  const modelMode = aggregate.modelAggregationEnabled === true;
  const memberIds = new Set(aggregate.members.map((member) => member.profileId));
  const sessionProvider = normalizeRelaySessionProvider(profile.sessionProvider);
  const updateAggregate = (nextAggregate: RelayAggregateConfig) => {
    onProfileChange(normalizeAggregateRelayProfile({ ...profile, aggregate: nextAggregate }, form));
  };
  const toggleMember = (profileId: string, checked: boolean) => {
    const members = checked
      ? [...aggregate.members, { profileId, weight: 1 }]
      : aggregate.members.filter((member) => member.profileId !== profileId);
    updateAggregate({ ...aggregate, members });
  };
  const updateWeight = (profileId: string, weight: number) => {
    updateAggregate({
      ...aggregate,
      members: aggregate.members.map((member) =>
        member.profileId === profileId ? { ...member, weight: clampAggregateWeight(weight) } : member,
      ),
    });
  };
  const totalWeight = aggregate.members.reduce((total, member) => total + clampAggregateWeight(member.weight), 0);
  // 只有"纯官方登录"成员才有 ChatGPT 凭据可同步；带 URL/Key 的官方混入走 API 通道。
  const defaultMemberCandidate = candidates.find((candidate) => candidate.id === aggregate.defaultRelayId);
  const defaultMemberIsOfficialLogin = !!defaultMemberCandidate
    && defaultMemberCandidate.relayMode === "official"
    && !defaultMemberCandidate.officialMixApiKey;
  const routes = aggregate.routes ?? [];
  const routeTargetOptions = aggregate.members
    .map((member) => {
      const candidate = candidates.find((item) => item.id === member.profileId);
      return { value: member.profileId, label: candidate?.name || t("未命名供应商") };
    })
    .filter((option) => option.value.trim() !== "");
  const updateRoute = (index: number, patch: Partial<RelayAggregateRoute>) => {
    updateAggregate({
      ...aggregate,
      routes: routes.map((route, routeIndex) => (routeIndex === index ? { ...route, ...patch } : route)),
    });
  };
  const removeRoute = (index: number) => {
    updateAggregate({ ...aggregate, routes: routes.filter((_, routeIndex) => routeIndex !== index) });
  };
  const addRoute = () => {
    updateAggregate({
      ...aggregate,
      routes: [...routes, { pattern: "", profileId: aggregate.members[0]?.profileId ?? "", priority: 0 }],
    });
  };
  // 模型聚合的最终效果：默认成员的模型以裸名发布，其余成员带 cpx- 前缀。勾选时就告诉用户 Codex 会看到什么。
  const memberModelCount = (candidate: RelayProfile) => new Set([
    ...candidate.modelList.split(/[\r\n,]+/).map((line) => line.trim()).filter(Boolean),
    ...(candidate.model.trim() ? [candidate.model.trim()] : []),
  ]).size;
  const selectedCandidates = candidates.filter((candidate) => memberIds.has(candidate.id));
  const defaultCandidate = selectedCandidates.find((candidate) => candidate.id === aggregate.defaultRelayId);
  const bareModelCount = defaultCandidate ? memberModelCount(defaultCandidate) : 0;
  // 官方登录成员一个模型都没填时，后端按 Codex 缓存的官方模型目录发布（#2763），这里给不出确切数量。
  const defaultUsesOfficialDirectory = !!defaultCandidate
    && isOfficialLoginMemberProfile(defaultCandidate)
    && bareModelCount === 0;
  const prefixedModelCount = selectedCandidates
    .filter((candidate) => candidate.id !== defaultCandidate?.id)
    .reduce((sum, candidate) => sum + memberModelCount(candidate), 0);

  return (
    <div className="relay-profile-editor aggregate-editor" data-aggregate-mode={modelMode ? "model" : "provider"}>
      <div className="relay-fields aggregate-fields">
        <Field className="relay-field-name" label={t("名称")}>
          <Input
            value={profile.name}
            onChange={(event) => onProfileChange({ ...profile, name: event.currentTarget.value })}
            placeholder={t("例如 主力聚合池")}
          />
        </Field>
        {!modelMode ? (
          <Field className="aggregate-strategy-field" label={t("聚合策略")}>
            <AppSelect
              value={aggregate.strategy}
              onChange={(value) => updateAggregate({ ...aggregate, strategy: value })}
              options={aggregateStrategyOptions.map((option) => ({ value: option.value, label: option.label }))}
            />
          </Field>
        ) : null}
        <Field className="relay-field-session-provider" label={t("Codex 会话身份")}>
          <AppSelect
            value={sessionProvider}
            onChange={(value) => onProfileChange(normalizeAggregateRelayProfile({ ...profile, sessionProvider: value }, form))}
            options={[
              { value: "custom", label: t("Custom（默认）") },
              { value: "openai", label: t("OpenAI（兼容 ChatGPT Remote）") },
            ]}
          />
          <p className="field-hint">
            {modelMode
              ? t("模型聚合请求仍由本地 Responses 代理转发；OpenAI 身份用于让 ChatGPT Remote 识别会话。")
              : t("聚合请求仍由本地 Responses 代理轮转成员；OpenAI 身份用于让 ChatGPT Remote 识别会话。")}
          </p>
        </Field>
      </div>
      {!modelMode ? (
        <div className="aggregate-strategy-grid">
          {aggregateStrategyOptions.map((option) => (
            <button
              className={`mode-option aggregate-strategy-option ${aggregate.strategy === option.value ? "active" : ""}`}
              key={option.value}
              onClick={() => updateAggregate({ ...aggregate, strategy: option.value })}
              type="button"
            >
              <strong>{option.label}</strong>
              <span>{option.description}</span>
            </button>
          ))}
        </div>
      ) : (
        null
      )}
      <div className="aggregate-members">
        <div className="aggregate-members-head">
          <div>
            <strong>{t("成员供应商")}</strong>
            <span>
              {modelMode
                ? t("默认成员的模型以裸名发布，其他成员带 cpx- 前缀；悬停已勾选的成员可「设为默认」。本模式不使用轮转策略或通配符路由。")
                : t("可勾选 API 供应商或已完成 ChatGPT 登录的官方账号；聚合供应商不会作为成员。")}
            </span>
            {modelMode && selectedCandidates.length ? (
              <span className="aggregate-model-summary">
                {defaultCandidate && defaultUsesOfficialDirectory
                  ? tf("Codex 将看到 {0} 的官方模型目录（裸名）+ {1} 个 cpx- 前缀模型", [defaultCandidate.name || t("未命名供应商"), prefixedModelCount])
                  : defaultCandidate
                  ? tf("Codex 将看到 {0} 个裸名模型（来自 {1}）+ {2} 个 cpx- 前缀模型", [bareModelCount, defaultCandidate.name || t("未命名供应商"), prefixedModelCount])
                  : tf("Codex 将看到 {0} 个 cpx- 前缀模型；还没指定默认成员，不带前缀的请求会报错", [prefixedModelCount])}
              </span>
            ) : null}
          </div>
          <UiBadge variant="outline">{aggregate.members.length} / {candidates.length}</UiBadge>
        </div>
        {candidates.length ? (
          <div className="aggregate-member-list">
            {candidates.map((candidate) => {
              const member = aggregate.members.find((item) => item.profileId === candidate.id);
              const checked = memberIds.has(candidate.id);
              const isDefaultMember = !!aggregate.defaultRelayId && aggregate.defaultRelayId === candidate.id;
              // 只显示模型数量 + 行内「设为默认」：整串模型名会把每张卡片撑成不同高度。
              // 完整名单放 title；「默认」和勾选在同一行，不再需要下方单独的下拉。
              const memberModelNames = [...new Set([
                ...candidate.modelList.split(/[\r\n,]+/).map((line) => line.trim()).filter(Boolean),
                ...(candidate.model.trim() ? [candidate.model.trim()] : []),
              ])];
              return (
                <label className={`aggregate-member-row ${checked ? "selected" : ""}`} key={candidate.id}>
                  <input
                    checked={checked}
                    onChange={(event) => toggleMember(candidate.id, event.currentTarget.checked)}
                    type="checkbox"
                  />
                  <span className="aggregate-member-summary">
                    {/* 与供应商列表一致：接入方式做成标签，第二行只放地址。 */}
                    <span className="aggregate-member-title">
                      <strong>{candidate.name || t("未命名供应商")}</strong>
                      <span className="relay-tag" data-tone={relayProfileTagTone(candidate)}>{relayProfileModeLabel(candidate)}</span>
                      {candidate.protocol !== "responses" ? (
                        <span className="relay-tag" data-tone="protocol">{relayProtocolShortLabel(candidate.protocol)}</span>
                      ) : null}
                    </span>
                    <small>
                      {isOfficialLoginMemberProfile(candidate)
                        ? t("使用已登录的 ChatGPT 账号凭据")
                        : relayProfileConfigBrief(candidate)}
                    </small>
                  </span>
                  {modelMode ? (
                    <span className="aggregate-member-models">
                      <span
                        className="aggregate-member-models-count"
                        title={memberModelNames.length ? memberModelNames.join("\n") : undefined}
                      >
                        {memberModelNames.length
                          ? tf("{0} 个模型", [memberModelNames.length])
                          : (isOfficialLoginMemberProfile(candidate)
                            ? t("未填写：用 Codex 的官方模型目录")
                            : t("未填写模型"))}
                      </span>
                      {checked ? (isDefaultMember ? (
                        <UiBadge className="aggregate-member-default-badge" variant="secondary">
                          {t("默认")}
                        </UiBadge>
                      ) : (
                        <Button
                          className="aggregate-member-default-action"
                          onClick={(event) => {
                            // 行本身是 <label>：不拦默认行为会顺带切换勾选状态。
                            event.preventDefault();
                            event.stopPropagation();
                            updateAggregate({ ...aggregate, defaultRelayId: candidate.id });
                          }}
                          size="sm"
                          title={t("不带 cpx- 前缀的请求（旧会话、自动压缩带的模型名）会原样交给它")}
                          type="button"
                          variant="ghost"
                        >
                          {t("设为默认")}
                        </Button>
                      )) : null}
                    </span>
                  ) : (
                    <span className="aggregate-weight-box">
                      <span>{t("权重")}</span>
                      <Input
                        disabled={!checked}
                        min={1}
                        onChange={(event) => updateWeight(candidate.id, Number.parseInt(event.currentTarget.value, 10))}
                        type="number"
                        value={String(member?.weight ?? 1)}
                      />
                    </span>
                  )}
                </label>
              );
            })}
          </div>
        ) : (
          <div className="empty">{t("先添加至少 1 个可用的 API 供应商或官方登录账号，再创建聚合供应商。")}</div>
        )}
      </div>
      {modelMode ? (
        <div className="aggregate-default-provider aggregate-default-hint">
          <span>
            {aggregate.defaultRelayId
              ? tf("默认供应商：{0}。不带 cpx- 前缀的请求（旧会话、自动压缩带的模型名等）会原样交给它；带 cpx- 前缀但解析不出来的 ID 一律报错，不回落。", [
                candidates.find((candidate) => candidate.id === aggregate.defaultRelayId)?.name || aggregate.defaultRelayId,
              ])
              : t("还没指定默认供应商：在上方成员行尾点「设为默认」。不带 cpx- 前缀的请求会原样交给它，没设就报错。")}
          </span>
          {defaultMemberIsOfficialLogin ? (
            <label className="aggregate-default-login-sync">
              <input
                checked={aggregate.syncDefaultMemberLogin === true}
                onChange={(event) => updateAggregate({
                  ...aggregate,
                  syncDefaultMemberLogin: event.currentTarget.checked,
                })}
                type="checkbox"
              />
              <span>
                <strong>{t("把默认成员的官方登录同步到 Codex")}</strong>
                <small>{t("开启后切换到本聚合时，会把默认成员的 ChatGPT 凭据一并写进 Codex（代理 Key 保留），账号在 Codex 里就是登录态。默认成员不是官方登录时无效。")}</small>
              </span>
            </label>
          ) : (
            <span className="aggregate-default-login-note">
              {t("当前默认成员不是官方登录账号，无法把登录同步到 Codex；只有「官方登录」类型的成员才有 ChatGPT 凭据。")}
            </span>
          )}
        </div>
      ) : null}
      {routeTargetOptions.length ? (
        <div className="aggregate-default-provider aggregate-auto-review">
          <Field label={t("审批成员")}>
            <AppSelect
              label={t("审批成员")}
              onChange={(value) => updateAggregate({ ...aggregate, autoReviewRelayId: value })}
              options={[
                { value: "", label: t("不单独指定"), hint: t("审批请求跟普通请求一样交给默认成员或轮转选中的成员") },
                ...routeTargetOptions.map((option) => {
                  const candidate = candidates.find((item) => item.id === option.value);
                  const reviewModel = candidate?.autoReviewModel?.trim() || candidate?.model.trim() || "";
                  return {
                    value: option.value,
                    label: option.label,
                    hint: reviewModel ? tf("审批请求发给它，模型 {0}", [reviewModel]) : t("审批请求发给它"),
                  };
                }),
              ]}
              value={aggregate.autoReviewRelayId ?? ""}
            />
            <p className="field-hint">
              {t("Codex「替我审批」的请求（codex-auto-review）只发给这个成员，模型取它的「自动审批模型」，没填用它的默认模型。默认成员是官方登录时，指定一个 API 成员可避免审批消耗官方额度。")}
            </p>
          </Field>
        </div>
      ) : null}
      {routeTargetOptions.length ? (() => {
        const stripModelSuffix = (raw: string) => raw.trim().replace(/\[[^\]]*\]$/, "").trim();
        const memoryRelayId = aggregate.memoryRelayId ?? "";
        const memoryCandidate = memoryRelayId
          ? candidates.find((item) => item.id === memoryRelayId)
          : undefined;
        const memoryDefaultModel = memoryCandidate ? stripModelSuffix(memoryCandidate.model) : "";
        const memoryModels = memoryCandidate
          ? [...new Set([
            ...(memoryDefaultModel ? [memoryDefaultModel] : []),
            ...memoryCandidate.modelList
              .split(/[\r\n,]+/)
              .map(stripModelSuffix)
              .filter(Boolean),
          ])]
          : [];
        const followDefaultLabel = memoryDefaultModel
          ? tf("跟随成员默认模型（{0}）", [memoryDefaultModel])
          : t("跟随成员默认模型");
        const renderStageModelControl = (
          label: string,
          value: string,
          onValueChange: (nextValue: string) => void,
        ) => {
          const trimmed = value.trim();
          const hasCatalogModels = memoryModels.length > 0;
          const options = [
            { value: "", label: followDefaultLabel },
            ...memoryModels.map((modelName) => ({ value: modelName, label: modelName })),
            ...(trimmed && !memoryModels.includes(trimmed)
              ? [{ value: trimmed, label: trimmed }]
              : []),
          ];
          return (
            <Field label={label}>
              {hasCatalogModels ? (
                <AppSelect
                  label={label}
                  onChange={onValueChange}
                  options={options}
                  value={trimmed}
                />
              ) : (
                <Input
                  onChange={(event) => onValueChange(event.currentTarget.value)}
                  placeholder={memoryDefaultModel || t("留空则跟随成员默认模型")}
                  value={value}
                />
              )}
            </Field>
          );
        };
        return (
          <div className="aggregate-default-provider aggregate-memory-member">
            <Field label={t("记忆成员")}>
              <AppSelect
                label={t("记忆成员")}
                onChange={(value) => updateAggregate({
                  ...aggregate,
                  memoryRelayId: value,
                  memoryExtractModel: value === memoryRelayId ? (aggregate.memoryExtractModel ?? "") : "",
                  memoryConsolidationModel: value === memoryRelayId ? (aggregate.memoryConsolidationModel ?? "") : "",
                })}
                options={[
                  { value: "", label: t("不单独指定"), hint: t("记忆提取与整合沿用现有路由，不改写 [memories] 配置") },
                  ...routeTargetOptions.map((option) => {
                    const candidate = candidates.find((item) => item.id === option.value);
                    const defaultModel = candidate ? stripModelSuffix(candidate.model) : "";
                    return {
                      value: option.value,
                      label: option.label,
                      hint: defaultModel ? tf("记忆请求发给它，默认模型 {0}", [defaultModel]) : t("记忆请求发给它"),
                    };
                  }),
                ]}
                value={memoryRelayId}
              />
              {memoryRelayId ? (
                <div className="aggregate-memory-models">
                  {renderStageModelControl(
                    t("记忆提取模型"),
                    aggregate.memoryExtractModel ?? "",
                    (nextValue) => updateAggregate({ ...aggregate, memoryExtractModel: nextValue }),
                  )}
                  {renderStageModelControl(
                    t("记忆整合模型"),
                    aggregate.memoryConsolidationModel ?? "",
                    (nextValue) => updateAggregate({ ...aggregate, memoryConsolidationModel: nextValue }),
                  )}
                </div>
              ) : null}
              <p className="field-hint">
                {t("指定后，Codex++ 会在 config.toml 的 [memories] 中管理 extract_model 与 consolidation_model，并固定发给该成员；若该成员不可用会直接报错，避免静默转给其他成员。")}
              </p>
            </Field>
          </div>
        );
      })() : null}
      {routeTargetOptions.length ? (() => {
        const stripModelSuffix = (raw: string) => raw.trim().replace(/\[[^\]]*\]$/, "").trim();
        const titleRelayId = aggregate.titleRelayId ?? "";
        const titleCandidate = titleRelayId
          ? candidates.find((item) => item.id === titleRelayId)
          : undefined;
        const titleDefaultModel = titleCandidate ? stripModelSuffix(titleCandidate.model) : "";
        const titleModels = titleCandidate
          ? [...new Set([
            ...(titleDefaultModel ? [titleDefaultModel] : []),
            ...titleCandidate.modelList
              .split(/[\r\n,]+/)
              .map(stripModelSuffix)
              .filter(Boolean),
          ])]
          : [];
        const titleModel = (aggregate.titleModel ?? "").trim();
        const updateTitleModel = (nextValue: string) => updateAggregate({ ...aggregate, titleModel: nextValue });
        return (
          <div className="aggregate-default-provider aggregate-memory-member">
            <Field label={t("命名成员")}>
              <AppSelect
                label={t("命名成员")}
                onChange={(value) => updateAggregate({
                  ...aggregate,
                  titleRelayId: value,
                  titleModel: value === titleRelayId ? (aggregate.titleModel ?? "") : "",
                })}
                options={[
                  { value: "", label: t("不单独指定"), hint: t("自动命名跟随普通对话的路由") },
                  ...routeTargetOptions.map((option) => {
                    const candidate = candidates.find((item) => item.id === option.value);
                    const defaultModel = candidate ? stripModelSuffix(candidate.model) : "";
                    return {
                      value: option.value,
                      label: option.label,
                      hint: defaultModel ? tf("命名请求发给它，默认模型 {0}", [defaultModel]) : t("命名请求发给它"),
                    };
                  }),
                ]}
                value={titleRelayId}
              />
              {titleRelayId ? (
                <div className="aggregate-memory-models">
                  <Field label={t("自动命名模型")}>
                    {titleModels.length ? (
                      <AppSelect
                        label={t("自动命名模型")}
                        onChange={updateTitleModel}
                        options={[
                          {
                            value: "",
                            label: titleDefaultModel
                              ? tf("跟随成员默认模型（{0}）", [titleDefaultModel])
                              : t("跟随成员默认模型"),
                          },
                          ...titleModels.map((modelName) => ({ value: modelName, label: modelName })),
                          ...(titleModel && !titleModels.includes(titleModel)
                            ? [{ value: titleModel, label: titleModel }]
                            : []),
                        ]}
                        value={titleModel}
                      />
                    ) : (
                      <Input
                        onChange={(event) => updateTitleModel(event.currentTarget.value)}
                        placeholder={titleDefaultModel || t("留空则跟随成员默认模型")}
                        value={aggregate.titleModel ?? ""}
                      />
                    )}
                  </Field>
                </div>
              ) : null}
              <p className="field-hint">
                {t("指定后，Codex 自动命名、重新命名会话的请求固定发给该成员，普通对话不受影响；若该成员不可用会直接报错，避免静默转给其他成员。")}
              </p>
            </Field>
          </div>
        );
      })() : null}
      {!modelMode ? <div className="aggregate-routes">
        <div className="aggregate-routes-head">
          <div>
            <strong>{t("路由规则")}</strong>
            <span>{t("按模型名自动路由到指定成员；仅支持 * 通配符，chat/completions 协议不走路由。")}</span>
          </div>
          <UiBadge variant="outline">{routes.length}</UiBadge>
        </div>
        {routes.length ? (
          <div className="aggregate-route-list">
            {routes.map((route, index) => (
              <div className="aggregate-route-row" key={index}>
                <Input
                  onChange={(event) => updateRoute(index, { pattern: event.currentTarget.value })}
                  placeholder={t("例如 deepseek-*")}
                  value={route.pattern}
                />
                <AppSelect
                  onChange={(value) => updateRoute(index, { profileId: value })}
                  options={routeTargetOptions}
                  value={route.profileId}
                />
                {!routeTargetOptions.some((option) => option.value === route.profileId) ? (
                  <span className="aggregate-route-target-error">{t("路由目标必须是已勾选的聚合成员，请先在成员供应商中勾选。")}</span>
                ) : null}
                <div className="aggregate-route-priority">
                  <span>{t("优先级")}</span>
                  <Input
                    min={0}
                    onChange={(event) =>
                      updateRoute(index, { priority: clampAggregateRoutePriority(Number.parseInt(event.currentTarget.value, 10)) })
                    }
                    type="number"
                    value={String(route.priority)}
                  />
                </div>
                <button
                  className="aggregate-route-remove"
                  onClick={() => removeRoute(index)}
                  title={t("删除规则")}
                  type="button"
                >
                  <Trash2 className="h-4 w-4" />
                </button>
              </div>
            ))}
          </div>
        ) : (
          <div className="empty">{t("暂无路由规则，未匹配的模型会按聚合策略选择成员。")}</div>
        )}
        <div>
          <Button disabled={!aggregate.members.length} onClick={addRoute} size="sm" variant="secondary">
            <Plus className="h-4 w-4" />
            {t("添加规则")}
          </Button>
        </div>
      </div> : null}
      {!modelMode ? (
        <>
          <div className="relay-grid compact aggregate-preview">
            <Metric label={t("策略")} value={aggregateStrategyLabel(aggregate.strategy)} />
            <Metric label={t("成员数量")} value={tf("{0} 个", [aggregate.members.length])} />
            <Metric label={t("总权重")} value={`${totalWeight}`} />
            <Metric label={t("序列化字段")} value="aggregate.strategy / aggregate.members / aggregate.routes" />
          </div>
          <div className="hint-line relay-protocol-hint">
            <ShieldCheck className="h-4 w-4" />
            <span>{aggregateStrategyHelp(aggregate.strategy)}</span>
          </div>
        </>
      ) : null}
    </div>
  );
}

function SyncedTextarea({
  value,
  displayValue,
  onValueChange,
  className,
  readOnly = false,
}: {
  value: string;
  displayValue?: string;
  onValueChange: (value: string) => void;
  className?: string;
  readOnly?: boolean;
}) {
  const shown = displayValue ?? value;
  const [localValue, setLocalValue] = useState(shown);
  const isFocusedRef = useRef(false);
  const latestExternalValueRef = useRef(shown);

  useEffect(() => {
    latestExternalValueRef.current = shown;
    if (!isFocusedRef.current || readOnly) {
      setLocalValue(shown);
    }
  }, [shown, readOnly]);

  return (
    <Textarea
      className={className}
      readOnly={readOnly}
      value={localValue}
      onBlur={() => {
        isFocusedRef.current = false;
        setLocalValue(latestExternalValueRef.current);
      }}
      onChange={(event) => {
        if (readOnly) return;
        const next = event.currentTarget.value;
        setLocalValue(next);
        onValueChange(next);
      }}
      onFocus={() => {
        isFocusedRef.current = true;
      }}
      spellCheck={false}
    />
  );
}

/** 预览 config.toml / auth.json 时默认掩码凭据值，避免切到「配置预览」或截屏时直接暴露明文密钥。 */
function maskPreviewSecretValue(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed || trimmed.includes("...") || /^•+$/.test(trimmed)) return raw;
  const bearer = /^(\s*Bearer\s+)(.+)$/i.exec(raw);
  if (bearer) return `${bearer[1]}${maskPreviewSecretValue(bearer[2])}`;
  if (trimmed.length >= 12) return `${trimmed.slice(0, 6)}...${trimmed.slice(-4)}`;
  if (trimmed.length >= 5) return `${trimmed.slice(0, 2)}...${trimmed.slice(-2)}`;
  return "••••";
}

function maskConfigPreviewSecrets(text: string): string {
  if (!text) return text;
  // JSON 凭据字段（auth.json 等）
  let masked = text.replace(
    /("(?:openai_api_key|api_key|apikey|access_token|refresh_token|id_token|bearer_token|experimental_bearer_token|authorization)"\s*:\s*")([^"\r\n]+)(")/gi,
    (_m, pre: string, val: string, suf: string) => `${pre}${maskPreviewSecretValue(val)}${suf}`,
  );
  // TOML 凭据键值（config.toml 的 experimental_bearer_token / Authorization 等）
  masked = masked.replace(
    /^(\s*(?:["']?)(?:experimental_bearer_token|bearer_token|api_key|openai_api_key|authorization)(?:["']?)\s*=\s*(["']))([^"'\r\n]+)(\2)/gim,
    (_m, pre: string, _q: string, val: string, suf: string) => `${pre}${maskPreviewSecretValue(val)}${suf}`,
  );
  return masked;
}

export function RelayCommonConfigScreen({ onSave, onBack, onDirtyChange }: {
  onSave: (original: string, contents: string) => Promise<SettingsResult | null>;
  onBack: () => void;
  /** 草稿有无变化时告诉外层，侧栏切页时由外层确认是否放弃。 */
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const [contents, setContents] = useState<string | null>(null);
  const [draft, setDraft] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  useEffect(() => { onDirtyChange?.(draft !== null); }, [draft, onDirtyChange]);
  const back = async () => {
    if (draft !== null && !(await appConfirm(t("有未保存的修改，确定放弃吗？"), { title: t("放弃修改"), confirmText: t("放弃"), danger: true }))) return;
    onBack();
  };
  useEffect(() => {
    let cancelled = false;
    void invoke<BackendSettings>("read_relay_common_config").then(settings => {
      if (!cancelled) setContents(settings.relayCommonConfigContents ?? "");
    }).catch(error => { if (!cancelled) setLoadError(errorText(error)); });
    return () => { cancelled = true; };
  }, []);
  const save = async () => {
    if (contents === null || draft === null || saving) return;
    setSaving(true);
    try {
      const result = await onSave(contents, draft);
      if (result) {
        setContents(result.settings.relayCommonConfigContents ?? "");
        setDraft(null);
      }
    } finally {
      setSaving(false);
    }
  };
  return (
    <section className="screen management-screen">
      <header className="cx-page-head" data-tauri-drag-region="deep">
        <div className="cx-page-title"><h1>{t("通用配置文件")}</h1></div>
        <div className="topbar-actions">
          {contents !== null ? <Button type="button" disabled={draft === null || saving} onClick={() => void save()}>
            <Save className="h-4 w-4" />
            {t("保存")}
          </Button> : null}
          <Button variant="ghost" disabled={saving} onClick={() => void back()}>{t("返回列表")}</Button>
        </div>
      </header>
      {contents !== null
        ? <fieldset className="min-w-0" disabled={saving}>
            <SyncedTextarea
              className="relay-file-textarea"
              value={draft ?? contents}
              onValueChange={text => setDraft(text === contents ? null : text)}
            />
          </fieldset>
        : loadError ? <p role="alert">{loadError}</p> : <CxLoading />}
    </section>
  );
}

function RelayFileEditors({
  contextProfile,
  profile,
  form,
  isActive,
  profileId,
  onCommonChange,
  onExtract,
  onProfileChange,
}: {
  contextProfile: RelayProfile;
  profile: RelayProfile;
  form: BackendSettings;
  isActive: boolean;
  profileId: string;
  onCommonChange: (contents: string) => void;
  onExtract: () => Promise<void>;
  onProfileChange: (value: RelayProfile) => void;
}) {
  const [fileTab, setFileTab] = useState<"config-preview" | "common-config" | "auth-preview">("config-preview");
  const [revealSecrets, setRevealSecrets] = useState(false);
  useEffect(() => {
    setRevealSecrets(false);
  }, [profileId]);
  const configPreview = effectiveRelayConfigPreview(profile, form, contextProfile);
  const maskedConfigPreview = useMemo(() => maskConfigPreviewSecrets(configPreview), [configPreview]);
  const maskedAuthContents = useMemo(() => maskConfigPreviewSecrets(profile.authContents), [profile.authContents]);
  const configHasSecrets = maskedConfigPreview !== configPreview;
  const authHasSecrets = maskedAuthContents !== profile.authContents;
  const currentTabHasSecrets = (fileTab === "config-preview" && configHasSecrets)
    || (fileTab === "auth-preview" && authHasSecrets);
  const entries = contextEntriesForProfile(form, contextProfile);
  const fileTabs: Array<{ id: "config-preview" | "common-config" | "auth-preview"; label: string }> = [
    { id: "config-preview", label: t("config.toml 预览") },
    { id: "common-config", label: t("通用配置文件") },
    { id: "auth-preview", label: "auth.json" },
  ];
  return (
    <section className="pf-section relay-file-preview-section">
      <div className="relay-file-toolbar">
        <div aria-label={t("配置预览")} className="pf-seg" role="radiogroup">
          {fileTabs.map((item) => (
            <button
              aria-checked={fileTab === item.id}
              data-active={fileTab === item.id}
              data-section={item.id}
              key={item.id}
              onClick={() => setFileTab(item.id)}
              role="radio"
              type="button"
            >
              {item.label}
            </button>
          ))}
        </div>
        {currentTabHasSecrets ? (
          <button
            className="pf-action"
            onClick={() => setRevealSecrets((value) => !value)}
            type="button"
          >
            {revealSecrets ? <EyeOff /> : <Eye />}
            {revealSecrets ? t("隐藏凭据") : t("显示完整凭据")}
          </button>
        ) : null}
        {fileTab === "common-config" ? (
          <button
            className="pf-action"
            onClick={onExtract}
            type="button"
          >
            <Download />
            {t("提取当前供应商配置")}
          </button>
        ) : null}
      </div>
      {fileTab === "config-preview" ? (
        <>
          <p className="pf-note">
            {isActive ? t("当前供应商切换后会写入的预览；上下文开关变化会立即反映") : t("切换到此供应商时会写入的预览；上下文开关变化会立即反映")}
            {configHasSecrets && !revealSecrets ? ` · ${t("已隐藏凭据，点右上角「显示完整凭据」可查看或编辑")}` : ""}
          </p>
          <SyncedTextarea
            className="relay-file-textarea relay-modal-code-editor"
            displayValue={configHasSecrets && !revealSecrets ? maskedConfigPreview : undefined}
            readOnly={configHasSecrets && !revealSecrets}
            value={configPreview}
            onValueChange={(value) => {
              const withoutCommon = stripCommonConfigTextFallback(
                value,
                profile.useCommonConfig === false ? "" : form.relayCommonConfigContents,
                profile.configContents,
              );
              const configContents = stripContextEntriesFromConfig(withoutCommon, entries);
              onProfileChange(deriveRelayProfileFromFiles({
                ...profile,
                configContents,
              }, "config"));
            }}
          />
        </>
      ) : fileTab === "common-config" ? (
        <>
          <p className="pf-note">
            {t("只保留非 MCP、插件的跨供应商配置；MCP&插件在独立页面管理。")}
          </p>
          <SyncedTextarea
            className="relay-file-textarea relay-modal-code-editor"
            value={form.relayCommonConfigContents}
            onValueChange={onCommonChange}
          />
        </>
      ) : (
        <>
          <p className="pf-note">
            {isActive
              ? profile.relayMode === "pureApi"
                ? t("当前使用中：仅保留此纯 API 供应商的 API Key 存档；不用于导入或恢复 ChatGPT 订阅登录。已有订阅 auth.json 请通过「添加供应商 → ChatGPT auth.json」或「Codex 登录身份 → 导入 auth.json」导入。")
                : t("当前使用中：打开时从 Codex 主目录的 auth.json 回填，保存后会作为此供应商 auth 存档")
              : profile.relayMode === "pureApi"
                ? t("切换到此纯 API 供应商时会写入其 API Key 存档；不用于导入或恢复 ChatGPT 订阅登录。已有订阅 auth.json 请通过「添加供应商 → ChatGPT auth.json」或「Codex 登录身份 → 导入 auth.json」导入。")
                : t("切换到此供应商时会写入 Codex 主目录的 auth.json")}
            {authHasSecrets && !revealSecrets ? ` · ${t("已隐藏凭据，点右上角「显示完整凭据」可查看或编辑")}` : ""}
          </p>
          {profile.relayMode === "pureApi" && authJsonLooksLikeChatGptSubscription(profile.authContents) ? (
            <p className="pf-note pf-note-warn" role="status">
              {t("检测到 ChatGPT 订阅 OAuth 凭据。纯 API 供应商的 auth.json 不会作为订阅登录生效，请通过「添加供应商 → ChatGPT auth.json」或「Codex 登录身份 → 导入 auth.json」导入并切换。")}
            </p>
          ) : null}
          <SyncedTextarea
            className="relay-file-textarea relay-modal-code-editor"
            displayValue={authHasSecrets && !revealSecrets ? maskedAuthContents : undefined}
            readOnly={authHasSecrets && !revealSecrets}
            value={profile.authContents}
            onValueChange={(value) => onProfileChange(deriveRelayProfileFromFiles({ ...profile, authContents: value }, "auth"))}
          />
        </>
      )}
    </section>
  );
}

function ProviderDoctorModal({
  result,
  running,
  onClose,
}: {
  result: ProviderDoctorResult | null;
  running: boolean;
  onClose: () => void;
}) {
  const steps = providerDoctorSteps(result, running);
  const doneCount = steps.filter((step) => step.state === "ok" || step.state === "warning" || step.state === "failed").length;
  const progress = Math.round((doneCount / steps.length) * 100);
  const titleId = useId();
  // Esc、点遮罩关闭（诊断中 onClose 自己不关）；焦点圈在弹窗里。
  const { backdropProps, dialogProps } = useModalShell<HTMLDivElement>({ onClose, labelledBy: titleId });
  return createPortal(
    <div className="modal-backdrop provider-doctor-backdrop" {...backdropProps}>
      <div {...dialogProps} className="modal-card provider-doctor-modal">
        <div className="modal-head">
          <div>
            <h2 id={titleId}>{t("诊断供应商")}</h2>
            <p>{running ? t("正在诊断供应商，请稍候。") : result?.summary ?? t("诊断已完成。")}</p>
          </div>
          <UiBadge variant={result && !isSuccessStatus(result.status) ? "outline" : "secondary"}>
            {running ? t("诊断中") : result && !isSuccessStatus(result.status) ? t("异常") : t("完成")}
          </UiBadge>
        </div>
        <div className="provider-doctor-progress" aria-valuemin={0} aria-valuemax={100} aria-valuenow={progress} role="progressbar">
          <div style={{ width: `${progress}%` }} />
        </div>
        <div className="provider-doctor-step-list">
          {steps.map((step) => (
            <div className={`provider-doctor-step ${step.state}`} key={step.id}>
              <span className="provider-doctor-step-icon">
                {step.state === "running" ? (
                  <RefreshCw className="h-4 w-4" />
                ) : step.state === "ok" ? (
                  <CheckCircle2 className="h-4 w-4" />
                ) : step.state === "warning" ? (
                  <ShieldAlert className="h-4 w-4" />
                ) : step.state === "failed" ? (
                  <Info className="h-4 w-4" />
                ) : (
                  <span />
                )}
              </span>
              <div>
                <strong>{step.title}</strong>
                <small>{step.detail}</small>
              </div>
            </div>
          ))}
        </div>
        {result?.recommendation ? <p className="provider-doctor-recommendation">{result.recommendation}</p> : null}
        <div className="modal-actions">
          <Button disabled={running} onClick={onClose} variant="secondary">
            {running ? t("诊断中") : t("关闭")}
          </Button>
        </div>
      </div>
    </div>,
    document.body,
  );
}

type ProviderDoctorStepState = "pending" | "running" | "ok" | "warning" | "failed";

function providerDoctorSteps(
  result: ProviderDoctorResult | null,
  running: boolean,
): Array<{ id: string; title: string; detail: string; state: ProviderDoctorStepState }> {
  const base = [
    { id: "config", title: t("配置完整性"), pending: t("等待检查 Base URL / API Key。") },
    { id: "models", title: t("模型列表"), pending: t("等待检查 /v1/models。") },
    { id: "request", title: t("真实请求"), pending: t("等待发送一次测试请求。") },
    { id: "recommendation", title: t("处理建议"), pending: t("等待生成建议。") },
  ];
  if (!result) {
    return base.map((step, index) => ({
      id: step.id,
      title: step.title,
      detail: index === 0 && running ? t("正在检查配置完整性…") : step.pending,
      state: index === 0 && running ? "running" : "pending",
    }));
  }
  const checks = new Map(result.checks.map((check) => [check.id, check]));
  return base.map((step) => {
    if (step.id === "recommendation") {
      return {
        id: step.id,
        title: step.title,
        detail: result.recommendation || step.pending,
        state: result.status === "failed" ? "warning" : "ok",
      };
    }
    const check = checks.get(step.id);
    if (!check) {
      return {
        id: step.id,
        title: step.title,
        detail: step.id === "models" || step.id === "request" ? t("该步骤未执行。") : step.pending,
        state: "pending",
      };
    }
    return {
      id: step.id,
      title: check.title || step.title,
      detail: check.detail,
      state: check.status === "ok" ? "ok" : check.status === "warning" ? "warning" : "failed",
    };
  });
}

function Field({ label, children, className = "" }: { label: string; children: React.ReactNode; className?: string }) {
  return (
    <Label className={`field ${className}`}>
      <span>{label}</span>
      {children}
    </Label>
  );
}

function contextEntriesForProfile(settings: BackendSettings, profile: RelayProfile): CodexContextEntries {
  return filterContextEntriesBySelection(contextEntriesFromSettings(settings), profile.contextSelection);
}

function filterContextEntriesBySelection(entries: CodexContextEntries, selection: RelayContextSelection): CodexContextEntries {
  const selected = {
    mcp: new Set(selection.mcpServers.map((id) => id.trim()).filter(Boolean)),
    skill: new Set(selection.skills.map((id) => id.trim()).filter(Boolean)),
    plugin: new Set(selection.plugins.map((id) => id.trim()).filter(Boolean)),
  };
  return {
    mcpServers: entries.mcpServers.filter((entry) => selected.mcp.has(entry.id)),
    skills: entries.skills.filter((entry) => selected.skill.has(entry.id)),
    plugins: entries.plugins.filter((entry) => selected.plugin.has(entry.id)),
  };
}

function effectiveRelayConfigPreview(profile: RelayProfile, settings: BackendSettings, contextProfile = profile): string {
  const entries = contextEntriesForProfile(settings, contextProfile);
  const isolatedConfig = stripContextEntriesFromConfig(profile.configContents, entries);
  const configWithLimits = applyContextLimitPreview(isolatedConfig, profile);
  const profileAndCommon = profile.useCommonConfig === false
    ? configWithLimits
    : mergeCommonForPreview(configWithLimits, settings.relayCommonConfigContents || "");
  return joinTomlSectionsRootFirst([profileAndCommon, selectedContextConfigToml(entries)]);
}

type PreviewTable = { name: string; header: string; entries: { key: string; text: string }[] };

// 保留原始赋值（包含数组和多行字符串的续行）。仅用规范化的表名与键名判定归属。
function previewTables(contents: string): PreviewTable[] {
  const lines = contents.trim().split(/\r?\n/);
  const structural = tomlStructureMask(lines);
  let table: PreviewTable = { name: "", header: "", entries: [] };
  const tables = [table];
  for (let index = 0; index < lines.length; index++) {
    const line = lines[index];
    const name = tomlSectionName(line);
    if (name !== null) {
      table = { name, header: line, entries: [] };
      tables.push(table);
      continue;
    }
    const start = index;
    while (index + 1 < lines.length && !structural[index + 1]) index++;
    const assignment = tomlKeyAssignment(line);
    const key = assignment ? tomlKeyPathName(assignment.path) : "";
    table.entries.push({ key, text: lines.slice(start, index + 1).join("\n") });
  }
  return tables;
}

function previewTableText(table: PreviewTable) {
  return [table.header, ...table.entries.map(entry => entry.text)].join("\n").trim();
}

// TOML 不能同时用 features.x 和 [features] 定义同一张表。只转换模板一侧，保留私有原文。
function commonPreviewTables(commonConfig: string, profile: PreviewTable[]) {
  const tables = previewTables(commonConfig);
  const root = tables[0];
  const isFeature = (entry: { key: string }) => entry.key.startsWith("features.");
  const index = tables.findIndex(table => table.name === "features");
  if (index > 0 && profile[0].entries.some(isFeature)) {
    const [features] = tables.splice(index, 1);
    for (const { key, text } of features.entries) {
      if (key) root.entries.push({ key: "features." + key, text: "features." + text.trimStart() });
    }
  } else if (root.entries.some(isFeature) && profile.some(table => table.name === "features")) {
    const entries = root.entries.filter(isFeature).map(entry => {
      const key = entry.key.slice("features.".length);
      const assignment = tomlKeyAssignment(entry.text)!;
      return { key, text: key + " =" + entry.text.slice(assignment.valueStart) };
    });
    root.entries = root.entries.filter(entry => !isFeature(entry));
    tables.push({ name: "features", header: "[features]", entries });
  }
  return tables;
}

function isProfileGoals(table: string, key: string) {
  return table === "features" && key === "goals" || !table && key === "features.goals";
}

function mergeCommonForPreview(profileConfig: string, commonConfig: string): string {
  if (!commonConfig.trim()) return profileConfig;
  const tables = previewTables(profileConfig);
  for (const common of commonPreviewTables(commonConfig, tables)) {
    const own = !common.name.startsWith("[]") && tables.find(table => table.name === common.name);
    if (!own) {
      tables.push(common);
      continue;
    }
    // 与后端合并顺序一致，供应商显式设定的 features.goals 优先于模板。
    const inherited = new Map(common.entries.filter(entry => entry.key).map(entry => [entry.key, entry]));
    own.entries = own.entries.map(entry => {
      const value = inherited.get(entry.key);
      inherited.delete(entry.key);
      return isProfileGoals(own.name, entry.key) ? entry : value ?? entry;
    });
    own.entries.push(...inherited.values());
  }
  return joinTomlSections(tables.map(previewTableText));
}

/** 直连供应商的独立代理：沿用系统代理（存空）/ 单独代理（存地址）/ 不使用代理（存 `direct`，#3297）。 */
export function DirectProxyField({ proxy }: { proxy: { value: string; error: string | null; onChange: (value: string) => void } }) {
  // 选了「单独代理」但还没填地址时值仍为空，单独记住这个选择，不然会跳回「沿用系统代理」。
  const [pickedCustom, setPickedCustom] = useState(false);
  const mode: GatewayProxyMode = isDirectProxy(proxy.value) ? "direct" : proxy.value.trim() || pickedCustom ? "custom" : "system";
  const pick = (next: GatewayProxyMode) => {
    setPickedCustom(next === "custom");
    if (next === "direct") proxy.onChange(DIRECT_PROXY);
    else if (next === "system") proxy.onChange("");
    else if (mode !== "custom") proxy.onChange("");
  };
  return (
    <div className="pf-field relay-field-proxy">
      <span>{t("直连独立代理")} · {t("仅直连")}</span>
      <div aria-label={t("直连独立代理")} className="pf-seg" role="radiogroup">
        {([
          ["system", t("沿用系统代理")],
          ["custom", t("单独代理")],
          ["direct", t("不使用代理（直连）")],
        ] as const).map(([itemMode, label]) => (
          <button aria-checked={mode === itemMode} data-active={mode === itemMode} key={itemMode} onClick={() => pick(itemMode)} role="radio" type="button">
            {label}
          </button>
        ))}
      </div>
      {mode === "custom" ? (
        <Input
          aria-invalid={proxy.error ? true : undefined}
          className="pf-mono"
          onChange={(event) => proxy.onChange(event.currentTarget.value)}
          placeholder="http://127.0.0.1:7890"
          spellCheck={false}
          value={proxy.value}
        />
      ) : null}
      <p className="pf-hint">
        {mode === "direct"
          ? t("不走系统代理和代理环境变量，直接连这个供应商；请求经本地服务转发，需要从 Codex++ 启动 Codex。随「保存供应商」一起保存。")
          : mode === "custom"
            ? t("只影响当前供应商的模型拉取、测试和请求；请求经本地服务转发。随「保存供应商」一起保存。")
            : t("跟随系统代理（以及代理环境变量）；没有设置系统代理时就是直连。")}
      </p>
      {proxy.error ? <p className="pf-note" data-tone="error">{proxy.error}</p> : null}
    </div>
  );
}

function stripCommonConfigTextFallback(configContents: string, commonConfig: string, profileConfig: string): string {
  if (!commonConfig.trim()) return ensureTrailingNewline(configContents.trimEnd());
  const original = previewTables(profileConfig);
  const inherited = commonPreviewTables(commonConfig, original);
  const kept: string[] = [];
  // 数组表由模板追加，从末尾逐块抵消，不能按同名表头整批剥离。
  for (const table of previewTables(configContents).reverse()) {
    if (table.name.startsWith("[]")) {
      const block = previewTableText(table);
      const index = inherited.findIndex(candidate => previewTableText(candidate) === block);
      if (index < 0) kept.push(block);
      else inherited.splice(index, 1);
      continue;
    }
    const common = inherited.find(candidate => candidate.name === table.name);
    if (common) {
      const own = original.find(candidate => candidate.name === table.name);
      const values = new Map(common.entries.map(entry => [entry.key, entry.text]));
      const before = new Map(own?.entries.map(entry => [entry.key, entry]));
      table.entries = table.entries.flatMap(entry => {
        if (!entry.key) return !own && common.entries.some(item => item.text === entry.text) ? [] : [entry];
        if (entry.text !== values.get(entry.key)) return [entry];
        const previous = before.get(entry.key);
        if (!previous) return [];
        return [isProfileGoals(table.name, entry.key) ? entry : previous];
      });
      if (!own && !table.entries.some(entry => entry.text.trim())) continue;
    }
    kept.push(previewTableText(table));
  }
  return joinTomlSections(kept.reverse());
}

function applyContextLimitPreview(configContents: string, profile: RelayProfile): string {
  let preview = configContents;
  if (profile.contextWindow.trim()) {
    preview = setRootTomlIntKey(preview, "model_context_window", profile.contextWindow);
  }
  if (profile.autoCompactLimit.trim()) {
    preview = setRootTomlIntKey(preview, "model_auto_compact_token_limit", profile.autoCompactLimit);
  }
  return ensureTrailingNewline(preview.trimEnd());
}

function relayProfileEditorStatus(profile: RelayProfile, form: BackendSettings, isNew: boolean) {
  if (isNew) return t("新建供应商需要先保存到列表");
  if (!form.relayProfilesEnabled) return t("供应商配置总开关已关闭；当前只保存配置，不写入 Codex live 文件");
  return profile.id === form.activeRelayId ? t("当前正在使用") : t("编辑后保存列表，再切换模式时会使用新配置");
}

function relayProfileModeHelp(profile: RelayProfile): string {
  if (isAggregateRelayProfile(profile)) {
    const aggregate = normalizeAggregateConfig(profile.aggregate, []);
    if (aggregate.modelAggregationEnabled) {
      return t("此聚合会把成员模型合并到 Codex 列表；带供应商前缀的模型固定发送到对应成员，普通模型仍按策略轮转。");
    }
    return t("聚合供应商只保存成员和策略配置，成员来自已有 API 供应商；切为当前后会通过本地协议代理轮转请求。");
  }
  if (profile.relayMode === "official") {
    if (profile.officialMixApiKey) {
      return t("此供应商会保留官方登录模式，并把请求混入当前 API Key；Codex增强仍使用兼容模式。");
    }
    return t("此供应商会切回官方登录模式，使用 ChatGPT 官方账号，不写入 API Key。");
  }
  if (profile.relayMode === "pureApi") {
    return t("此供应商会同时写入 config.toml 和 auth.json；API Key 也会注入到 provider bearer token。");
  }
  return t("此供应商会保留官方登录模式，并把请求混入当前 API Key；Codex增强仍使用兼容模式。");
}
