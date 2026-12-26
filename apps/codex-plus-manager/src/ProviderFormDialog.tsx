/** 网关「添加 / 编辑供应商」弹窗：连接（名称、协议、地址、多个 Key）、模型（从上游获取后勾选）、价格（按公开价格表自动填）；
 * 编辑时还能从这里打开上下文窗口弹窗。 */
import { useEffect, useId, useMemo, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { ChevronDown, ExternalLink, Eye, EyeOff, Pencil, Plus, RefreshCw, Search, Star, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { AppSelect } from "./AppSelect";
import { t, tf } from "./i18n";
import {
  maskAccountName,
  parseMaxOutputTokens,
  presetHost,
  providerDraftFromEntry,
  providerDraftFromPreset,
  proxyAddressError,
  validateProviderDraft,
  type GatewayPoolEntry,
  type GatewayPreset,
  type GatewayProtocol,
  type ProviderDraft,
} from "./gateway-model";
import { Avatar } from "./gateway-ui";
import { useEscapeLayer } from "./use-escape-layer";
import { useModalShell } from "./use-modal-shell";
import { CompatToggles } from "./CompatToggles";
import { lookupPublicPrices } from "./ProviderExtrasDialog";
import {
  addModel,
  autoFetchModelsKey,
  externalApiEndpoint,
  type modelClientSearch,
  defaultModel,
  draftKeys,
  draftModels,
  hasPrice,
  priceFromMatch,
  removeModel,
  withKeys,
  withModels,
} from "./provider-form-model";
import { windowSummary } from "./ProviderWindowsDialog";
import { filterModels, pendingPickerModels, pickerOutcome, pickerRows, refreshSyncSelection, type PickerRow } from "./provider-sync-model";
import "./ProviderFormDialog.css";
import { SubscriptionPolicyFields } from "./SubscriptionPolicyFields";
import { SubscriptionExpiry } from "./SubscriptionExpiry";
import { RelayHeaderRows } from "./RelayHeaderRows";
import { providerHeaderInputs } from "./relay-headers";

export type ProviderFormState =
  | { mode: "preset"; preset: GatewayPreset }
  | { mode: "custom"; client?: ReturnType<typeof modelClientSearch> }
  /** focus：从详情里「请求头」的编辑进来时，打开就滚到请求头一节。 */
  | { mode: "edit"; entry: GatewayPoolEntry; focus?: "headers" };

type Result = { status: string; message: string };
const PROTOCOLS: Array<{ id: GatewayProtocol; label: string }> = [
  { id: "chatCompletions", label: "Chat" },
  { id: "responses", label: "Responses" },
  { id: "anthropicMessages", label: "Anthropic" },
  { id: "gemini", label: "Gemini" },
];

export function ProviderFormDialog({
  form,
  busy,
  onSubmit,
  onCancel,
  agentPicks,
  windowsEntry,
  onEditWindows: onEditWindowsProp,
  onRefreshQuota,
  keyList,
  accessField,
  renderFilesField,
  resetCredits,
  submitLabel,
  defaultProtocol,
  codexDirect = false,
  renderTabs,
  noEnterAnimation,
}: {
  form: ProviderFormState;
  busy: string | null;
  onSubmit: (draft: ProviderDraft, original?: ProviderDraft) => void;
  onCancel: () => void;
  /** 新添加时显示「给哪些 Agent 用」，编辑时传「给这些 Agent 用」的开关行。 */
  agentPicks?: ReactNode;
  /** 编辑时：这个供应商的最新数据（显示已填的上下文窗口）。新添加时不传，模型还没保存，不显示窗口入口。 */
  windowsEntry?: GatewayPoolEntry;
  /** 编辑时打开上下文窗口弹窗，按弹窗里正在编辑的模型列表列出。 */
  onEditWindows?: (models: string[]) => void;
  /** 编辑时直接内嵌交互式 Key 列表（可添加、替换、删除、测试单个 Key）。 */
  keyList?: ReactNode;
  /** 编辑时接在 API Key 下面的「访问令牌」一行（new-api 查账户余额用，自带保存）。 */
  accessField?: ReactNode;
  /** Files API 只读已保存的供应商，草稿变更时禁止开启。 */
  renderFilesField?: (dirty: boolean) => ReactNode;
  onRefreshQuota?: () => void;
  resetCredits?: ReactNode;
  /** 自定义提交按钮文案（新建默认按调用方语境显示「添加供应商」或「添加到共享供应商」）。 */
  submitLabel?: string;
  /** 自定义新建时的默认协议（如 Codex 传 responses，Claude 传 anthropicMessages）。 */
  defaultProtocol?: GatewayProtocol;
  codexDirect?: boolean;
  /** 统一配置弹窗的顶部标签栏（切换前经 confirmAction 检查未保存修改）。 */
  renderTabs?: (runIfClean: (action: () => void) => void) => ReactNode;
  /** 在标签之间切换时不重播入场动画。 */
  noEnterAnimation?: boolean;
}) {
  const editing = form.mode === "edit";
  const subscriptionEditing = form.mode === "edit" && form.entry.account === "chatgpt";
  const preset = form.mode === "preset" ? form.preset : null;
  const [draft, setDraft] = useState<ProviderDraft>(() => {
    if (form.mode === "edit") return providerDraftFromEntry(form.entry);
    const initial = providerDraftFromPreset(preset);
    return !preset && defaultProtocol ? { ...initial, protocol: defaultProtocol } : initial;
  });
  const originalDraft = useRef(form.mode === "edit" ? { ...draft, model: form.entry.defaultModel ?? draft.model } : undefined);
  // 价格在共享供应商的详情里按模型编辑；新添加时按公开价格表给每个模型悄悄填上（查不到的不填）。
  const autoPrice = useRef(!editing && !hasPrice(draft));
  const [fetching, setFetching] = useState(false);
  const [fetchNote, setFetchNote] = useState<{ tone: "ok" | "error" | "muted"; text: string } | null>(null);
  const [fetchedPicker, setPicker] = useState<PickerState | null>(null);
  const [pickerAutoFocus, setPickerAutoFocus] = useState(true);
  const [modelInput, setModelInput] = useState("");
  const [attempted, setAttempted] = useState(false);
  const [compatOpen, setCompatOpen] = useState<boolean | null>(null);
  const [headersOpen, setHeadersOpen] = useState<boolean | null>(null);
  // 为每一行 API Key 输入维护稳定 React key 与显隐状态，增删时不因数组 index 错位。
  const nextKeyRowIdRef = useRef(0);
  const makeKeyRowId = () => `pf-key-${++nextKeyRowIdRef.current}`;
  const [keyRowIds, setKeyRowIds] = useState<string[]>(() => draftKeys(draft).map(() => makeKeyRowId()));
  const [shownKeyRows, setShownKeyRows] = useState<Record<string, boolean>>({});
  const update = (patch: Partial<ProviderDraft>) => setDraft((previous) => ({ ...previous, ...patch }));
  const keys = draftKeys(draft);
  const resolvedKeyRowIds = keys.map((_, index) => keyRowIds[index] ?? `pf-key-fallback-${index}`);
  const models = draftModels(draft);
  const chosenModel = defaultModel(draft);
  const savedKeys = form.mode === "edit" ? form.entry.keys ?? [] : [];
  const [catalogKeyId, setCatalogKeyId] = useState("");
  const catalogOptions = savedKeys.length
    ? savedKeys.map(item => ({
        value: item.id,
        label: item.masked,
        disabled: form.mode === "edit" && form.entry.credentials?.some(c => c.id === item.id && c.settings.disabled),
      }))
    : resolvedKeyRowIds.flatMap((value, i) => keys[i].trim() ? [{ value, label: tf("第 {0} 个 Key", [i + 1]) }] : []);
  const pickedKey = catalogOptions.some(item => item.value === catalogKeyId) ? catalogKeyId : "";
  const firstKey = !savedKeys.length && pickedKey
    ? keys[resolvedKeyRowIds.indexOf(pickedKey)].trim()
    : keys.map((key) => key.trim()).find(Boolean) ?? "";
  const catalogSource = JSON.stringify([draft.protocol, draft.baseUrl.trim(), pickedKey, firstKey, draft.customHeaders]);
  const fetchedSource = useRef<string | null>(null);
  const picker = fetchedSource.current === catalogSource ? fetchedPicker : null;
  // 勾选面板还开着时用户直接点底部「保存」，自动合并已勾上的增删，不静默丢弃（#3524）。
  const pendingPicked = pendingPickerModels(picker, models);
  const submitDraft = pendingPicked ? withModels(draft, pendingPicked) : draft;
  const submitChosenModel = defaultModel(submitDraft);
  const validation = subscriptionEditing
    ? (!submitDraft.name.trim() ? t("名称不能为空") : proxyAddressError(submitDraft.proxy))
    : validateProviderDraft(submitDraft, editing);
  const headerCount = (draft.customHeaders ?? []).filter((row) => row.key.trim()).length;
  const showCompactionReuse = draft.protocol === "responses" && !(form.mode === "edit" && form.entry.account);
  const compatEnabledCount =
    Number(draft.stripImageGenerationTool === true)
    + Number(draft.stripResponsesImageDetail === true)
    + Number(draft.stripResponsesOutputEncryptedContent === true)
    + Number(Boolean(draft.imageCompress))
    + Number(draft.zstdRequestCompression === true)
    + Number(draft.disableToolSearch === true)
    + Number(showCompactionReuse && draft.localCompactionPromptAtEnd === true)
    + Number(draft.multiAgent === "v1" || draft.multiAgent === "v2")
    + Number(Boolean(draft.compactionModel?.trim()));
  const canFetch = (subscriptionEditing || (Boolean(draft.baseUrl.trim()) && (Boolean(firstKey) || editing))) && !fetching;

  // 弹窗外壳：Esc 走全局栈（「从上游获取」的勾选列表开着时 Esc 先收起列表）；改过再关先确认，
  // 不丢粘贴好的 Key 和挑好的模型。自动查到的价格不算改动。
  const titleId = useId();
  const initialDraftRef = useRef(JSON.stringify({ ...draft, modelPrices: undefined }));
  const syncedEntryMaxOutputRef = useRef(windowsEntry?.maxOutputTokens ?? null);
  useEffect(() => {
    const nextMaxOutput = windowsEntry?.maxOutputTokens ?? null;
    if (nextMaxOutput === syncedEntryMaxOutputRef.current) return;
    const previousText = String(syncedEntryMaxOutputRef.current || "");
    syncedEntryMaxOutputRef.current = nextMaxOutput;
    const text = nextMaxOutput ? String(nextMaxOutput) : "";
    if (originalDraft.current) originalDraft.current.maxOutputTokens = text;
    setDraft((previous) => {
      if (previous.maxOutputTokens !== previousText) return previous;
      const updated = { ...previous, maxOutputTokens: text };
      if (JSON.stringify({ ...previous, modelPrices: undefined }) === initialDraftRef.current) {
        initialDraftRef.current = JSON.stringify({ ...updated, modelPrices: undefined });
      }
      return updated;
    });
  }, [windowsEntry?.maxOutputTokens]);
  const [initialFirstKey] = useState(() => firstKey);
  const dirty = JSON.stringify({ ...draft, modelPrices: undefined }) !== initialDraftRef.current || picker !== null || modelInput.trim() !== "";
  const { backdropProps, dialogProps, requestClose, confirmAction } = useModalShell<HTMLFormElement>({ onClose: onCancel, dirty, labelledBy: titleId });
  const onEditWindows = onEditWindowsProp
    ? (list: string[]) => {
      if (renderTabs) void confirmAction(() => onEditWindowsProp(list));
      else onEditWindowsProp(list);
    }
    : undefined;
  // 自动拉取与竞态保护：记录挂载状态、最新草稿、请求序号、是否已手动点过及上次自动触发签名。
  const mountedRef = useRef(true);
  const fetchSeqRef = useRef(0);
  const manualFetchedRef = useRef(false);
  const lastAutoFetchRef = useRef<string | null>(null);
  const latestRef = useRef({ draft, models, firstKey, picker, catalogSource });
  latestRef.current = { draft, models, firstKey, picker, catalogSource };
  useEffect(() => {
    setPicker(null);
    setFetchNote(null);
    setFetching(false);
    return () => { fetchSeqRef.current++; };
  }, [catalogSource]);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  // 从详情「请求头」一行进来：先展开再滚到请求头一节并聚焦第一个输入框。
  const headersRef = useRef<HTMLDetailsElement>(null);
  const focusHeaders = form.mode === "edit" && form.focus === "headers";
  useEffect(() => {
    if (!focusHeaders) return;
    const section = headersRef.current;
    if (!section) return;
    section.open = true;
    section.scrollIntoView({ block: "start" });
    section.querySelector<HTMLInputElement>("input")?.focus();
  }, [focusHeaders]);

  const lookupPrices = async (list: string[], baseUrl: string) => {
    const found = await lookupPublicPrices(baseUrl, list);
    const current = latestRef.current;
    if (!mountedRef.current || !autoPrice.current || current.draft.baseUrl.trim() !== baseUrl
      || current.models.join("\n") !== list.join("\n")) return;
    const modelPrices = Object.fromEntries(Object.entries(found).map(([model, match]) => [model, priceFromMatch(match)]));
    setDraft((previous) => ({ ...previous, modelPrices }));
  };

  // 地址或模型列表变了就重新查价（停顿半秒再查，打字时不反复请求）。
  const modelKey = models.join("\n");
  useEffect(() => {
    if (!autoPrice.current || !models.length || !draft.baseUrl.trim()) return;
    const timer = window.setTimeout(() => void lookupPrices(models, draft.baseUrl.trim()), 500);
    return () => window.clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [draft.baseUrl, modelKey]);

  const fetchModels = async (source: "manual" | "auto" = "manual") => {
    if (source === "manual") manualFetchedRef.current = true;
    const seq = ++fetchSeqRef.current;
    const current = latestRef.current;
    setFetching(true);
    if (source === "manual") setFetchNote(null);
    try {
      const result = await invoke<Result & { models?: string[] }>("fetch_provider_models", {
        baseUrl: current.draft.baseUrl.trim(),
        protocol: current.draft.protocol,
        apiKey: current.firstKey,
        keyId: savedKeys.length ? pickedKey || null : null,
        providerId: form.mode === "edit" ? form.entry.id : null,
        // 弹窗里正在编辑的请求头（#3075）：有的中转不带指定头连模型列表都不给。
        customHeaders: subscriptionEditing ? null : providerHeaderInputs(current.draft.customHeaders ?? []),
      });
      if (!mountedRef.current || seq !== fetchSeqRef.current) return;
      const latest = latestRef.current;
      if (latest.catalogSource !== current.catalogSource || (source === "auto" && latest.picker !== null)) return;
      const fetched = result.models ?? [];
      if (result.status !== "ok" || !fetched.length) {
        setPicker(null);
        setFetchNote(
          source === "auto"
            ? { tone: "muted", text: tf("未自动获取到模型：{0}（可手动添加或点右上角重试）", [result.message]) }
            : { tone: "error", text: result.message },
        );
      } else {
        const models = latest.models;
        setPickerAutoFocus(source === "manual");
        // 不论多少都让用户挑（#2785）：已在列表里的默认勾上（取消勾选表示移除），上游新增的默认不勾。
        const rows = pickerRows(models, fetched);
        const previous = latest.picker;
        const selected = previous
          ? refreshSyncSelection(previous.rows.filter(row => row.inList !== previous.selected.has(row.model)).map(row => row.model),
            previous.selected, rows.map(row => row.model), new Set(models))
          : new Set(models);
        fetchedSource.current = current.catalogSource;
        setPicker({ rows, selected, query: previous?.query ?? "", fetched: fetched.length });
        if (source === "auto") setFetchNote(null);
      }
    } catch (error) {
      if (!mountedRef.current || seq !== fetchSeqRef.current) return;
      if (latestRef.current.catalogSource !== current.catalogSource) return;
      setPicker(null);
      setFetchNote(
        source === "auto"
          ? { tone: "muted", text: tf("未自动获取到模型：{0}（可手动添加或点右上角重试）", [String(error)]) }
          : { tone: "error", text: String(error) },
      );
    } finally {
      if (mountedRef.current && seq === fetchSeqRef.current) setFetching(false);
    }
  };

  // 新建供应商填好地址和 Key 后停顿 700ms 自动获取一次模型，同组配置只触发一次且不抢输入焦点。
  const client = form.mode === "custom" ? form.client : null;
  const endpoint = client ? externalApiEndpoint(draft.baseUrl) : null;
  const autoFetchSignature = autoFetchModelsKey({
    manualOnly: Boolean(client),
    editing,
    subscriptionEditing,
    baseUrl: draft.baseUrl,
    protocol: draft.protocol,
    firstKey,
    initialFirstKey,
  });
  useEffect(() => {
    if (!autoFetchSignature || manualFetchedRef.current || picker !== null) return;
    if (lastAutoFetchRef.current === autoFetchSignature) return;
    const timer = window.setTimeout(() => {
      if (manualFetchedRef.current || latestRef.current.picker !== null) return;
      lastAutoFetchRef.current = autoFetchSignature;
      void fetchModels("auto");
    }, 700);
    return () => window.clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [autoFetchSignature, picker]);

  const title = form.mode === "edit" ? tf("编辑 {0}", [maskAccountName(form.entry.name)]) : preset ? tf("添加 {0}", [preset.name]) : t("添加自定义供应商");
  const keyUrl = !subscriptionEditing && preset?.apiKeyUrl && /^https?:\/\/\S+$/i.test(preset.apiKeyUrl.trim()) ? preset.apiKeyUrl.trim() : "";
  const openKeyUrl = () => {
    if (!keyUrl) return;
    void invoke("open_external_url", { url: keyUrl }).catch(() => undefined);
  };
  const subtitle = subscriptionEditing ? t("ChatGPT 订阅账号") : keyUrl ? tf("在 {0} 获取 Key", [presetHost(keyUrl)]) : editing ? tf("现有 {0} 个 Key", [form.entry.keyCount]) : t("任意 OpenAI / Anthropic / Gemini 兼容接口");
  // 编辑时已保存的 Key 只列打码后的样子，增删、替换在共享供应商详情的「Key」一行里单独做（#2782）；
  // 旧版后端没给 Key 列表时仍是「留空表示不改」的输入框。
  const keyHint = editing ? (savedKeys.length ? (keyList ? t("可单独添加、替换、测试或删除 Key") : t("在供应商详情的「Key」一行里单独替换、删除或添加")) : t("留空表示不改")) : preset?.defaultKey ? t("本机服务不校验 Key，保留默认值即可") : t("多个自动轮换");
  const showFieldErrors = editing || dirty || attempted;
  const nameInvalid = showFieldErrors && !draft.name.trim();
  const baseUrlInvalid = showFieldErrors && !subscriptionEditing && !/^https?:\/\/\S+$/i.test(draft.baseUrl.trim());
  const keysInvalid = showFieldErrors && !subscriptionEditing && !editing && !draft.keys.trim();
  const proxyInvalid = showFieldErrors && subscriptionEditing && Boolean(proxyAddressError(draft.proxy));
  const modelsInvalid = showFieldErrors && !subscriptionEditing && !draft.model.trim() && models.length === 0;
  const maxOutputInvalid = showFieldErrors && !subscriptionEditing && Number.isNaN(parseMaxOutputTokens(draft.maxOutputTokens ?? ""));

  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <form
        {...dialogProps}
        className="pf-modal"
        data-no-enter={noEnterAnimation ? "true" : undefined}
        data-tabbed={renderTabs ? "true" : undefined}
        onSubmit={(event) => {
          event.preventDefault();
          setAttempted(true);
          if (!validation) {
            if (pendingPicked) {
              setDraft(submitDraft);
              setPicker(null);
            }
            const original = originalDraft.current;
            const current = form.mode === "edit" ? windowsEntry ?? form.entry : undefined;
            const next = { ...submitDraft, model: submitChosenModel };
            if (original && current && next.modelList === original.modelList && next.model === defaultModel(original)) {
              // 没动模型时沿用当前目录；提交后端后还会在写锁内再取一次。
              const models = { modelList: current.models.join("\n"), model: current.defaultModel ?? current.models[0] ?? "" };
              onSubmit({ ...next, ...models }, { ...original, ...models });
            } else {
              onSubmit(next, original);
            }
          }
        }}
      >
        <header className="pf-head">
          {preset || editing ? <Avatar baseUrl={draft.baseUrl} name={preset?.name ?? draft.name} /> : <span className="gw-avatar gw-avatar-plus"><Plus className="h-4 w-4" /></span>}
          <div>
            <strong id={titleId}>{title}</strong>
            {keyUrl ? (
              <button className="pf-head-link" onClick={openKeyUrl} title={keyUrl} type="button">
                <span>{subtitle}</span>
                <ExternalLink aria-hidden="true" />
              </button>
            ) : (
              <small>{subtitle}</small>
            )}
          </div>
          <button aria-label={t("关闭")} className="pf-icon" onClick={() => void requestClose()} type="button"><X /></button>
        </header>
        {renderTabs?.((action) => void confirmAction(action))}

        <div className="pf-body">
          {subscriptionEditing ? <SubscriptionExpiry entry={form.entry} /> : null}
          {subscriptionEditing ? resetCredits : null}
          <section className="pf-section">
            <h4>{t("连接")}</h4>
            {client ? <p className="pf-note">{tf("请只填写 API 服务商提供的地址和密钥，不要粘贴 {0} 登录凭据。此处按独立 API 计费，需手动获取或填写模型。", [client])}</p> : null}
            <div className="pf-grid">
              <label className="pf-field">
                <span>{t("名称")}</span>
                <Input aria-invalid={nameInvalid || undefined} onChange={(event) => update({ name: event.currentTarget.value })} placeholder={t("例如 DeepSeek / 自建中转")} value={draft.name} />
              </label>
              {!subscriptionEditing ? <div className="pf-field">
                <span>{t("协议")}</span>
                <div className="pf-seg" role="radiogroup" aria-label={t("协议")}>
                  {PROTOCOLS.map((item) => (
                    <button aria-checked={draft.protocol === item.id} data-active={draft.protocol === item.id} key={item.id} onClick={() => update({ protocol: item.id })} role="radio" type="button">
                      {item.label}
                    </button>
                  ))}
                </div>
              </div> : null}
            </div>
            {!subscriptionEditing ? <>
            <label className="pf-field">
              <span>{t("地址")}</span>
              <Input
                aria-invalid={baseUrlInvalid || undefined}
                className="pf-mono"
                onChange={(event) => update({ baseUrl: event.currentTarget.value })}
                placeholder={draft.protocol === "gemini" ? "https://generativelanguage.googleapis.com/v1beta" : "https://api.example.com/v1"}
                value={draft.baseUrl}
              />
            </label>
            {endpoint ? (
              <button className="pf-link" type="button" disabled={fetching} onClick={() => update(endpoint)}>
                {tf("从完整地址提取基础地址，并切换为 {0} 协议", [PROTOCOLS.find((item) => item.id === endpoint.protocol)!.label])}
              </button>
            ) : null}
            <div className="pf-field">
              <div className="pf-field-head">
                <span>{t("API Key")} <small>{keyHint}</small></span>
                {savedKeys.length ? null : (
                  <div className="pf-field-actions">
                    {keyUrl ? (
                      <button
                        className="pf-link"
                        onClick={openKeyUrl}
                        title={keyUrl}
                        type="button"
                      >
                        <ExternalLink aria-hidden="true" />{t("获取 Key")}
                      </button>
                    ) : null}
                    <button
                      className="pf-link"
                      onClick={() => {
                        setKeyRowIds((previous) => [...previous, makeKeyRowId()]);
                        setDraft((previous) => withKeys(previous, [...draftKeys(previous), ""]));
                      }}
                      type="button"
                    >
                      <Plus />{t("再加一个 Key")}
                    </button>
                  </div>
                )}
              </div>
              {savedKeys.length ? (
                keyList ?? (
                  <div className="pf-chips">
                    {savedKeys.map((key) => <span className="pf-chip" key={key.id}><span className="pf-mono">{key.masked}</span></span>)}
                  </div>
                )
              ) : null}
              {savedKeys.length ? null : keys.map((key, index) => {
                const rowId = resolvedKeyRowIds[index];
                const shown = Boolean(shownKeyRows[rowId]);
                return (
                <div className="pf-key" key={rowId}>
                  <Input
                    aria-invalid={keysInvalid || undefined}
                    autoComplete="off"
                    autoFocus={index === 0 && Boolean(preset && !preset.defaultKey)}
                    data-autofocus={index === 0 && Boolean(preset && !preset.defaultKey) ? true : undefined}
                    className="pf-mono"
                    onChange={(event) => {
                      // 先取值再进 updater：updater 延迟执行时 currentTarget 已为 null，会抛错白屏
                      const value = event.currentTarget.value;
                      setDraft((previous) => withKeys(previous, draftKeys(previous).map((item, position) => (position === index ? value : item))));
                    }}
                    placeholder={editing ? t("不改就留空") : "sk-..."}
                    spellCheck={false}
                    type={shown ? "text" : "password"}
                    value={key}
                  />
                  <button
                    aria-label={shown ? t("隐藏 API Key") : t("显示 API Key")}
                    aria-pressed={shown}
                    className="pf-icon"
                    onClick={() => setShownKeyRows((previous) => ({ ...previous, [rowId]: !previous[rowId] }))}
                    title={shown ? t("隐藏 API Key") : t("显示 API Key")}
                    type="button"
                  >
                    {shown ? <EyeOff /> : <Eye />}
                  </button>
                  {keys.length > 1 ? (
                    <button
                      aria-label={t("删除这个 Key")}
                      className="pf-icon"
                      onClick={() => {
                        setKeyRowIds((previous) => previous.filter((_, position) => position !== index));
                        setShownKeyRows((previous) => {
                          const next = { ...previous };
                          delete next[rowId];
                          return next;
                        });
                        setDraft((previous) => withKeys(previous, draftKeys(previous).filter((_, position) => position !== index)));
                      }}
                      type="button"
                    >
                      <X />
                    </button>
                  ) : null}
                </div>
                );
              })}
            </div>
            {editing ? accessField : null}
            {editing ? renderFilesField?.(dirty) : null}
            </> : (
              <label className="pf-field">
                <span>{t("HTTP 代理")}</span>
                <Input aria-invalid={proxyInvalid || undefined} onChange={(event) => update({ proxy: event.currentTarget.value })} placeholder="http://127.0.0.1:7890" value={draft.proxy} />
              </label>
            )}
          </section>

          <section className="pf-section">
            <h4>
              {t("模型")}<em>{models.length}</em>
              <button className="pf-action" disabled={!canFetch} onClick={() => void fetchModels("manual")} title={canFetch ? t("请求供应商的 /v1/models") : t("先填地址和 API Key")} type="button">
                <RefreshCw className={fetching ? "animate-spin" : ""} />{fetching ? t("获取中…") : t("从上游获取")}
              </button>
            </h4>
            {catalogOptions.length > 1 ? (
              <div className="pf-field">
                <span>{t("获取模型使用的 Key")}</span>
                <AppSelect
                  ariaLabel={t("获取模型使用的 Key")}
                  value={pickedKey}
                  disabled={fetching || picker !== null}
                  options={[
                    { value: "", label: savedKeys.length ? t("当前选中的 Key") : t("首个非空 Key") },
                    ...catalogOptions,
                  ]}
                  onChange={next => {
                    manualFetchedRef.current = true;
                    setCatalogKeyId(next);
                    setFetchNote(null);
                  }}
                />
              </div>
            ) : null}
            {fetchNote ? <p className="pf-note" data-tone={fetchNote.tone}>{fetchNote.text}</p> : null}
            {picker ? (
              <ModelPicker
                autoFocusSearch={pickerAutoFocus}
                currentModels={models}
                onApply={(chosen, added, removed) => {
                  setDraft((previous) => withModels(previous, chosen));
                  setPicker(null);
                  setFetchNote({ tone: "ok", text: tf("已选 {0} 个模型（新增 {1}，移除 {2}）", [chosen.length, added, removed]) });
                }}
                picker={picker}
                setPicker={setPicker}
              />
            ) : null}
            <div className="pf-chips">
              {models.map((model) => (
                <span className="pf-chip" data-default={model === chosenModel} key={model}>
                  <button aria-label={tf("设 {0} 为默认模型", [model])} className="pf-star" onClick={() => update({ model })} title={model === chosenModel ? t("默认模型") : t("设为默认模型")} type="button">
                    <Star />
                  </button>
                  <span>{model}</span>
                  <button aria-label={tf("移除 {0}", [model])} className="pf-chip-remove" onClick={() => setDraft((previous) => removeModel(previous, model))} type="button"><X /></button>
                </span>
              ))}
              <input
                aria-invalid={modelsInvalid || undefined}
                aria-label={t("添加模型")}
                className="pf-chip-input"
                onBlur={() => { if (modelInput.trim()) { setDraft((previous) => addModel(previous, modelInput)); setModelInput(""); } }}
                onChange={(event) => setModelInput(event.currentTarget.value)}
                onKeyDown={(event) => {
                  if (event.nativeEvent.isComposing || event.keyCode === 229) return;
                  if (event.key === "Enter" || event.key === ",") {
                    event.preventDefault();
                    if (modelInput.trim()) setDraft((previous) => addModel(previous, modelInput));
                    setModelInput("");
                  }
                }}
                placeholder={models.length ? t("添加模型…") : t("输入模型名回车添加，或从上游获取")}
                value={modelInput}
              />
            </div>
            <p className="pf-hint">{t("星标是默认模型；Agent 请求这些模型名时会路由到这个供应商。")}</p>
            {!subscriptionEditing ? (
              <label className="pf-field">
                <span>{t("最大输出 tokens")} <small>{t("可选，留空沿用默认")}</small></span>
                <Input
                  aria-invalid={maxOutputInvalid || undefined}
                  inputMode="numeric"
                  onChange={(event) => update({ maxOutputTokens: event.currentTarget.value })}
                  placeholder={draft.protocol === "anthropicMessages" ? "8192" : t("留空按默认")}
                  spellCheck={false}
                  title={t("单次回复最大输出 tokens，如 8192、64k；留空沿用默认")}
                  value={draft.maxOutputTokens ?? ""}
                />
                {codexDirect && (draft.protocol === "responses" || draft.protocol === "chatCompletions") ? (
                  <small>{t("直连时由客户端控制最大输出，此值仅在聚合模式生效。")}</small>
                ) : null}
              </label>
            ) : null}
            {/* 编辑时：加完模型顺手设上下文窗口（#2785），复用详情里的窗口弹窗，按这里正在编辑的模型列表列出。 */}
            {windowsEntry && onEditWindows ? (
              <div className="pf-windows-entry">
                <span>{t("上下文窗口")}</span>
                <span className="pf-windows-summary">{windowSummary({ ...windowsEntry, models }) || t("未填写，用模型自带资料")}</span>
                <button className="pf-link" disabled={!models.length || busy !== null} onClick={() => onEditWindows(models)} type="button">
                  <Pencil />{t("编辑上下文窗口")}
                </button>
              </div>
            ) : null}
          </section>

          <section className="pf-section pf-advanced-section">
            <details
              className="pf-fold"
              onToggle={(event) => setCompatOpen(event.currentTarget.open)}
              open={compatOpen ?? compatEnabledCount > 0}
            >
              <summary>
                <ChevronDown aria-hidden="true" className="pf-fold-chevron" />
                <strong>{t("兼容选项")}</strong>
                {compatEnabledCount ? <em>{compatEnabledCount}</em> : null}
                <small>{compatEnabledCount ? tf("已开启 {0} 项", [compatEnabledCount]) : t("默认全部关闭，上游报错时按需开启")}</small>
              </summary>
              <div className="pf-fold-body pf-compat-list">
                <CompatToggles onChange={(patch) => update(patch)} values={draft} variant="gateway" protocol={draft.protocol} />
                {showCompactionReuse ? (
                  <label className="pf-switch">
                    <input
                      checked={draft.localCompactionPromptAtEnd === true}
                      onChange={(event) => update({ localCompactionPromptAtEnd: event.currentTarget.checked })}
                      type="checkbox"
                    />
                    <span>
                      <strong>{t("本地压缩缓存复用（实验）")}</strong>
                      <small>{t("仅在压缩跟随主模型，且会话、供应商、API Key 和模型均相同时补回工具声明。切换线路或密钥后分别记录。可能增加输入费用或影响摘要质量，不保证命中缓存。默认关闭。")}</small>
                    </span>
                    <span aria-hidden="true" className="toggle-switch-visual"><span className="toggle-switch-thumb" /></span>
                  </label>
                ) : null}
                {!subscriptionEditing ? (
                      <>
                        <div className="pf-field">
                          <span>{t("Multi Agent 协议")}</span>
                          <AppSelect
                            ariaLabel={t("Multi Agent 协议")}
                            onChange={(value) => update({ multiAgent: value === "v1" || value === "v2" ? value : "" })}
                            options={[
                              { value: "auto", label: t("自动（推荐）") },
                              { value: "v1", label: t("v1（经典，转 Chat / 不兼容加密子代理的中转适用）") },
                              { value: "v2", label: t("v2（新版，需上游支持加密载荷）") },
                            ]}
                            size="sm"
                            value={draft.multiAgent === "v1" || draft.multiAgent === "v2" ? draft.multiAgent : "auto"}
                          />
                          <p className="pf-hint">
                            {t("子代理协议默认版本；聚合多成员组会自动收敛为 v1，选 v1 时自动压下 [features] multi_agent_v2（重启 Codex 新会话生效）")}
                          </p>
                        </div>
                        <div className="pf-field">
                          <span>{t("专属压缩模型")}</span>
                          {(() => {
                            const current = (draft.compactionModel ?? "").trim();
                            const presetValues = new Set(["", "self", ...models]);
                            const selectValue = presetValues.has(current) ? current : "__custom__";
                            return (
                              <>
                                <AppSelect
                                  ariaLabel={t("专属压缩模型")}
                                  onChange={(value) => {
                                    if (value === "__custom__") {
                                      if (presetValues.has(current)) update({ compactionModel: "" });
                                      return;
                                    }
                                    update({ compactionModel: value });
                                  }}
                                  options={[
                                    { value: "", label: t("沿用全局压缩模型（默认）") },
                                    { value: "self", label: t("跟随当前主模型（不切换）") },
                                    ...models.map((m) => ({ value: m, label: m })),
                                    ...(!presetValues.has(current) ? [{ value: "__custom__", label: tf("自定义：{0}", [current]) }] : []),
                                  ]}
                                  size="sm"
                                  value={selectValue}
                                />
                                <Input
                                  aria-label={t("自定义专属压缩模型")}
                                  className="pf-mono"
                                  onChange={(event) => update({ compactionModel: event.currentTarget.value })}
                                  placeholder={t("可选：留空沿用全局，填本家模型名或 <供应商ID>/<模型>")}
                                  value={draft.compactionModel ?? ""}
                                />
                              </>
                            );
                          })()}
                          <p className="pf-hint">
                            {t("优先于本地服务全局压缩模型；填本家模型名自动绑定本供应商，填 self 表示始终使用主模型本身。")}
                          </p>
                        </div>
                      </>
                    ) : null}
              </div>
            </details>
            {/* 自定义请求头（#3075）：和直连模式「高级兼容选项」里的同一套编辑行与规则；订阅账号的请求头由 Codex++ 自己定，不开放。 */}
            {!subscriptionEditing ? (
              <details
                className="pf-fold"
                onToggle={(event) => setHeadersOpen(event.currentTarget.open)}
                open={headersOpen ?? (headerCount > 0 || focusHeaders)}
                ref={headersRef}
              >
                <summary>
                  <ChevronDown aria-hidden="true" className="pf-fold-chevron" />
                  <strong>{t("自定义请求头")}</strong>
                  {headerCount ? <em>{headerCount}</em> : null}
                  <small>{headerCount ? tf("已配置 {0} 项", [headerCount]) : t("按需附加鉴权或租户请求头")}</small>
                </summary>
                <div className="pf-fold-body">
                  <div className="relay-custom-headers">
                    <RelayHeaderRows onChange={(customHeaders) => update({ customHeaders })} rows={draft.customHeaders ?? []} />
                  </div>
                  <p className="pf-hint">{t("测试连接、获取模型和实际请求都会带上。Host、Content-Length 等传输头不能覆盖；配置 Authorization 时以它为准，不再注入 API Key。")}</p>
                </div>
              </details>
            ) : null}
          </section>
          {subscriptionEditing ? (
            <SubscriptionPolicyFields disabled={busy !== null} onChange={(subscriptionPolicy) => update({ subscriptionPolicy })} onRefreshQuota={onRefreshQuota} quota={form.mode === "edit" ? form.entry.quota : null} value={draft.subscriptionPolicy} />
          ) : null}
        </div>

        {agentPicks ? <div className="pf-agents">{agentPicks}</div> : null}
        <footer className="pf-foot">
          {validation && (editing || dirty || attempted) ? (
            <span className="pf-error">{t(validation)}</span>
          ) : validation && !editing ? (
            <span className="pf-foot-hint">{t("填写名称、地址与 API Key 后即可添加")}</span>
          ) : (
            <span className="pf-error" />
          )}
          <Button onClick={() => void requestClose()} size="sm" type="button" variant="secondary">{t("取消")}</Button>
          <Button disabled={busy !== null || Boolean(validation)} size="sm" type="submit">{busy ? t("保存中") : editing ? t("保存") : (submitLabel ?? t("添加供应商"))}</Button>
        </footer>
      </form>
    </div>,
    document.body,
  );
}

/** 「从上游获取」的勾选列表最多画这么多行，多的靠搜索。 */
const PICKER_LIMIT = 500;

export type PickerState = { rows: PickerRow[]; selected: Set<string>; query: string; fetched: number };

/** 「从上游获取」的勾选列表：先列已在列表里的（默认勾上，取消勾选表示移除；上游没有的标出来），
 * 再列上游新增的（默认不勾）。可搜索，「全选 / 全不选」只作用于搜索结果里的新增模型。 */
export function ModelPicker({
  picker,
  currentModels,
  setPicker,
  onApply,
  autoFocusSearch = true,
}: {
  picker: PickerState;
  currentModels?: string[];
  setPicker: (next: PickerState | null) => void;
  onApply: (models: string[], added: number, removed: number) => void;
  autoFocusSearch?: boolean;
}) {
  const visible = useMemo(() => filterModels(picker.rows, picker.query, (row) => row.model), [picker.rows, picker.query]);
  const visibleNew = visible.filter((row) => !row.inList).map((row) => row.model);
  const outcome = pickerOutcome(picker.rows, picker.selected, currentModels);
  // 勾选列表也是一层：Esc 只收起它，不关掉整个表单。
  useEscapeLayer(true, () => setPicker(null));
  const searchInput = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (autoFocusSearch) searchInput.current?.closest(".pf-picker")?.scrollIntoView({ block: "nearest" });
  }, [autoFocusSearch, picker.rows]);
  const clearSearch = () => {
    setPicker({ ...picker, query: "" });
    searchInput.current?.focus({ preventScroll: true });
  };
  useEscapeLayer(Boolean(picker.query), clearSearch);
  const toggle = (model: string) => {
    const selected = new Set(picker.selected);
    if (selected.has(model)) selected.delete(model);
    else selected.add(model);
    setPicker({ ...picker, selected });
  };
  const tag = (row: PickerRow) => {
    if (row.inList && !picker.selected.has(row.model)) return { text: t("将移除"), tone: "remove" };
    if (row.inList && !row.upstream) return { text: t("上游没有"), tone: "gone" };
    if (row.inList) return { text: t("已在列表"), tone: undefined };
    return picker.selected.has(row.model) ? { text: t("将加入"), tone: "add" } : null;
  };
  return (
    <div className="pf-picker">
      <div className="pf-picker-head">
        <Search />
        <input
          autoFocus={autoFocusSearch}
          ref={searchInput}
          aria-label={t("搜索模型")}
          onChange={(event) => setPicker({ ...picker, query: event.currentTarget.value })}
          onKeyDown={(event) => {
            // 这个搜索框在表单里：回车只是搜索，不能提交整个表单。
            if (event.nativeEvent?.isComposing || event.keyCode === 229) return;
            if (event.key === "Enter") event.preventDefault();
          }}
          placeholder={tf("上游有 {0} 个模型，搜索后勾选", [picker.fetched])}
          value={picker.query}
        />
        {picker.query ? <button aria-label={t("清除搜索")} className="pf-icon" onClick={clearSearch} type="button"><X /></button> : null}
        <button className="pf-link" disabled={!visibleNew.length} onClick={() => setPicker({ ...picker, selected: new Set([...picker.selected, ...visibleNew]) })} title={t("勾选搜索结果里所有新增的模型")} type="button">{t("全选新增")}</button>
        <button className="pf-link" disabled={!visibleNew.some((model) => picker.selected.has(model))} onClick={() => setPicker({ ...picker, selected: new Set([...picker.selected].filter((model) => !visibleNew.includes(model))) })} title={t("取消勾选搜索结果里新增的模型，已在列表里的不动")} type="button">{t("全不选新增")}</button>
      </div>
      <div className="pf-picker-list">
        {visible.slice(0, PICKER_LIMIT).map((row) => {
          const label = tag(row);
          return (
            <label data-in-list={row.inList} key={row.model}>
              <input checked={picker.selected.has(row.model)} onChange={() => toggle(row.model)} type="checkbox" />
              <span>{row.model}</span>
              {label ? <span className="pf-picker-tag" data-tone={label.tone}>{label.text}</span> : null}
            </label>
          );
        })}
        {!visible.length ? <span className="pf-picker-empty">{t("没有匹配的模型")}</span> : null}
        {visible.length > PICKER_LIMIT ? (
          <span className="pf-picker-empty">{tf("只显示前 {0} 个，共 {1} 个；用搜索缩小范围。", [PICKER_LIMIT, visible.length])}</span>
        ) : null}
      </div>
      <div className="pf-picker-foot">
        <span className="pf-sync-summary">{tf("新增 {0} · 移除 {1}", [outcome.added, outcome.removed])}</span>
        <button className="pf-link" onClick={() => setPicker(null)} type="button">{t("取消")}</button>
        <Button disabled={!outcome.models.length} onClick={() => onApply(outcome.models, outcome.added, outcome.removed)} size="sm" type="button">
          {tf("使用选中的 {0} 个", [outcome.models.length])}
        </Button>
      </div>
    </div>
  );
}
