/** 供应商的价格与独立代理：在共享供应商的详情里编辑（添加 / 编辑供应商的弹窗只管连接、Key 与模型）。
 * 价格按模型填：同一家的不同模型价格往往差好几倍。 */
import { useEffect, useId, useMemo, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { Check, Eye, EyeOff, Pencil, Plus, RefreshCw, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { t, tf } from "./i18n";
import { AppSelect } from "./AppSelect";
import { DIRECT_PROXY, isDirectProxy, maskAccountName, parseKeyLimit, proxyAddressError, type GatewayPoolEntry, type ProviderPrice } from "./gateway-model";
import {
  EMPTY_PRICE_ROW,
  applyPublicPrices,
  formatPrice,
  modelPricesFromRows,
  priceFromRow,
  priceRowFrom,
  priceRowsWithCurrency,
  type PriceMatch,
  type PriceRow,
} from "./provider-form-model";
import { Avatar } from "./gateway-ui";
import { filterModels } from "./provider-sync-model";
import { useModalShell } from "./use-modal-shell";
import { useRelayBillingProbe } from "./RelayBillingLine";
import { newApiAccessVisibility, relayBillingGatewayCacheKey, type RelayBillingProbe } from "./relay-billing";
import "./ProviderFormDialog.css";

type Result = { status: string; message: string };
type GatewayProxySelectOption = { id: string; name: string };

/** 按公开价格表（models.dev）查一组模型的价格；查不到的不在结果里，出错返回空。 */
export async function lookupPublicPrices(baseUrl: string, models: string[]): Promise<Record<string, PriceMatch>> {
  if (!models.length) return {};
  try {
    const result = await invoke<Result & { prices?: Array<{ model: string; price?: PriceMatch | null }> }>("lookup_model_prices", { baseUrl, models });
    const found: Record<string, PriceMatch> = {};
    if (result.status === "ok") for (const entry of result.prices ?? []) if (entry.price) found[entry.model] = entry.price;
    return found;
  } catch {
    return {};
  }
}

type PriceState =
  | { state: "idle" }
  | { state: "loading" }
  | { state: "done"; found: number };

/** 公开资料返回时，跳过已经换站、移除或在等待期间又改过的行。 */
export function usePublicModelLookup(
  kind: "price" | "windows",
  baseUrl: string,
  models: string[],
  rows: Record<string, string | PriceRow>,
  apply: (hits: Array<[string, PriceMatch]>) => void,
) {
  const [lookup, setLookup] = useState<PriceState>({ state: "idle" });
  const latest = useRef({ baseUrl, models, rows, apply });
  latest.current = { baseUrl, models, rows, apply };
  const sequence = useRef(0);
  useEffect(() => () => { sequence.current++; }, []);
  const fillPublic = async () => {
    if (!models.length) return;
    const request = ++sequence.current;
    setLookup({ state: "loading" });
    const found = await lookupPublicPrices(baseUrl, models);
    if (request !== sequence.current) return;
    const current = latest.current;
    if (baseUrl !== current.baseUrl) {
      setLookup({ state: "idle" });
      return;
    }
    const visible = new Set(current.models);
    const hits = Object.entries(found).filter(([model, match]) =>
      (kind === "price" || match.context) && visible.has(model)
      && JSON.stringify(current.rows[model]) === JSON.stringify(rows[model]));
    if (hits.length) current.apply(hits);
    setLookup({ state: "done", found: hits.length });
  };
  return { lookup, fillPublic };
}

/** 「其它模型」那一行的键：没单独填价的模型用它。 */
export const PRICE_FALLBACK_KEY = "";
const FALLBACK = PRICE_FALLBACK_KEY;

/** 详情里一行的展示文字：没填价格时为空。 */
/** 模型多到这个数时，价格表上方给一个搜索框。 */
const PRICE_SEARCH_THRESHOLD = 12;

export type GatewayProxyMode = "system" | "custom" | "direct";

export function gatewayProxyModeFromValue(proxy?: string | null): GatewayProxyMode {
  return isDirectProxy(proxy ?? undefined) ? "direct" : (proxy ?? "").trim() ? "custom" : "system";
}

export function gatewayProxyInputFromValue(proxy?: string | null): string {
  return isDirectProxy(proxy ?? undefined) ? "" : proxy ?? "";
}

export function gatewayProxyValueFromState(proxyMode: GatewayProxyMode, proxy: string): string {
  return proxyMode === "direct" ? DIRECT_PROXY : proxyMode === "custom" ? proxy.trim() : "";
}

export function gatewayProxyErrorFromState(mode: GatewayProxyMode, proxy: string): string {
  const problem = mode === "custom" ? proxyAddressError(proxy) : null;
  if (problem) return t(problem);
  if (mode === "custom" && !proxy.trim()) return t("请填写代理地址");
  return "";
}

export function initialPriceRows(entry: Pick<GatewayPoolEntry, "models" | "price" | "modelPrices">, extraModels: string[] = []): Record<string, PriceRow> {
  const initial: Record<string, PriceRow> = { [FALLBACK]: priceRowFrom(entry.price) };
  for (const model of entry.models) initial[model] = priceRowFrom(entry.modelPrices?.[model]);
  for (const model of extraModels) {
    if (model && !(model in initial)) initial[model] = priceRowFrom(entry.modelPrices?.[model]);
  }
  for (const [model, price] of Object.entries(entry.modelPrices ?? {})) {
    if (model && !(model in initial)) initial[model] = priceRowFrom(price);
  }
  return initial;
}

export function initialPriceCurrency(entry: Pick<GatewayPoolEntry, "price" | "modelPrices">): string {
  return Object.values(entry.modelPrices ?? {})[0]?.currency || entry.price?.currency || "USD";
}

export function serializePriceRows(rows: Record<string, PriceRow>, currency: string): {
  price: ProviderPrice | null;
  modelPrices: Record<string, ProviderPrice>;
} {
  const perModel: Record<string, PriceRow> = { ...rows };
  delete perModel[FALLBACK];
  return {
    price: priceFromRow(rows[FALLBACK] ?? EMPTY_PRICE_ROW, currency),
    modelPrices: modelPricesFromRows(perModel, currency),
  };
}

/** 价格编辑表单块：供共享供应商弹窗与直连供应商编辑弹窗共用。 */
export function ProviderPriceFields({
  baseUrl,
  models,
  rows,
  currency,
  onChangeRow,
  onChangeCurrency,
  onApplyMatches,
}: {
  baseUrl: string;
  models: string[];
  rows: Record<string, PriceRow>;
  currency: string;
  onChangeRow: (model: string, patch: Partial<PriceRow>) => void;
  onChangeCurrency: (currency: string) => void;
  onApplyMatches: (hits: Array<[string, PriceMatch]>) => void;
}) {
  const { lookup: price, fillPublic: fillPublicPrices } = usePublicModelLookup("price", baseUrl, models, rows, onApplyMatches);
  const [query, setQuery] = useState("");
  const shownModels = useMemo(() => filterModels(models, query, (model) => model), [models, query]);
  const currencies = [...new Set([...models, FALLBACK].map(model => rows[model]?.currency || currency))];
  const mixed = currencies.length > 1;

  const row = (model: string, label: ReactNode) => {
    const value = rows[model] ?? EMPTY_PRICE_ROW;
    return (
      <div className="pf-price-row pf-price-row-fast" key={model || "*"}>
        {mixed ? <div className="pf-price-model">{label}<small>{value.currency || currency}</small></div> : label}
        <Input aria-label={t("输入")} inputMode="decimal" onChange={(event) => onChangeRow(model, { input: event.currentTarget.value })} placeholder="—" value={value.input} />
        <Input aria-label={t("缓存命中")} inputMode="decimal" onChange={(event) => onChangeRow(model, { cached: event.currentTarget.value })} placeholder="—" value={value.cached} />
        <Input aria-label={t("输出")} inputMode="decimal" onChange={(event) => onChangeRow(model, { output: event.currentTarget.value })} placeholder="—" value={value.output} />
        <Input aria-label={t("Fast 倍率")} inputMode="decimal" onChange={(event) => onChangeRow(model, { fast: event.currentTarget.value })} placeholder="×" title={t("Fast（priority）档位相对标准价的倍率，如 2；留空时不按标准价误算")} value={value.fast ?? ""} />
      </div>
    );
  };

  return (
    <section className="pf-section">
      <h4>
        {t("价格")}<small>{t("每百万 token，按模型计")}</small>
        <AppSelect
          className="pf-currency"
          label={t("币种")}
          menuWidth={140}
          onChange={onChangeCurrency}
          options={[
            ...(mixed ? [{ value: "mixed", label: currencies.join(" / "), disabled: true }] : []),
            { value: "USD", label: "$ USD" },
            { value: "CNY", label: "¥ CNY" },
          ]}
          size="sm"
          value={mixed ? "mixed" : currencies[0]}
        />
        <button className="pf-action" disabled={!models.length || price.state === "loading"} onClick={() => void fillPublicPrices()} type="button">
          <RefreshCw className={price.state === "loading" ? "animate-spin" : ""} />{t("按公开价格填写")}
        </button>
      </h4>
      {price.state === "done" ? (
        <p className="pf-note" data-tone={price.found ? "ok" : undefined}>
          {price.found ? <Check /> : null}
          {tf("models.dev 里找到 {0} / {1} 个模型的价格（美元），其余需要的话手动填写。", [price.found, models.length])}
        </p>
      ) : price.state === "loading" ? (
        <p className="pf-note">{t("正在查公开价格…")}</p>
      ) : (
        <p className="pf-note">{t("留空的模型用「其它模型」那一行；都不填就不估算费用。")}</p>
      )}
      {models.length >= PRICE_SEARCH_THRESHOLD ? (
        <Input aria-label={t("搜索模型")} className="pf-table-search" onChange={(event) => setQuery(event.currentTarget.value)} placeholder={t("搜索模型")} value={query} />
      ) : null}
      <div className="pf-price-table">
        <div className="pf-price-row pf-price-row-fast pf-price-head">
          <span>{t("模型")}</span>
          <span>{t("输入")}</span>
          <span>{t("缓存命中")}</span>
          <span>{t("输出")}</span>
          <span title={t("Fast（priority）档位相对标准价的倍率，如 2；留空时不按标准价误算")}>{t("Fast 倍率")}</span>
        </div>
        <div className="pf-price-rows">
          {shownModels.map((model) => row(model, <code title={model}>{model}</code>))}
          {row(FALLBACK, <span className="pf-price-fallback">{t("其它模型")}</span>)}
        </div>
      </div>
    </section>
  );
}

/** 网关转发代理表单块：沿用系统代理 / 单独代理 / 不使用代理（直连）。 */
export function ProviderGatewayProxyFields({
  mode,
  proxy,
  proxyProfileId = "",
  proxyProfiles = [],
  onChangeMode,
  onChangeProxy,
  onChangeProxyProfile,
  title = t("本地服务代理"),
  subtitle = t("聚合模式下经本地服务转发给这个供应商的代理"),
  autoFocusInput = true,
}: {
  mode: GatewayProxyMode;
  proxy: string;
  proxyProfileId?: string;
  proxyProfiles?: GatewayProxySelectOption[];
  onChangeMode: (mode: GatewayProxyMode) => void;
  onChangeProxy: (proxy: string) => void;
  onChangeProxyProfile?: (profileId: string) => void;
  title?: string;
  subtitle?: string;
  autoFocusInput?: boolean;
}) {
  return (
    <section className="pf-section">
      <h4>{title}<small>{subtitle}</small></h4>
      <div className="pf-seg" role="radiogroup" aria-label={title}>
        {onChangeProxyProfile ? ([
          ["system", t("沿用原设置")],
          ...proxyProfiles.map((profile) => [profile.id, profile.name] as [string, string]),
          ["direct", t("不使用代理（直连）")],
        ] as Array<[string, string]>).map(([itemMode, label]) => (
          <button aria-checked={(proxyProfileId || "system") === itemMode} data-active={(proxyProfileId || "system") === itemMode} key={itemMode} onClick={() => onChangeProxyProfile?.(itemMode === "system" ? "" : itemMode)} role="radio" type="button">
            {label}
          </button>
        )) : ([
          ["system", t("沿用系统代理")],
          ["custom", t("单独代理")],
          ["direct", t("不使用代理（直连）")],
        ] as const).map(([itemMode, label]) => (
          <button aria-checked={mode === itemMode} data-active={mode === itemMode} key={itemMode} onClick={() => onChangeMode(itemMode)} role="radio" type="button">
            {label}
          </button>
        ))}
      </div>
      {!onChangeProxyProfile && mode === "custom" ? (
        <Input
          autoFocus={autoFocusInput}
          className="pf-mono"
          data-autofocus={autoFocusInput || undefined}
          onChange={(event) => onChangeProxy(event.currentTarget.value)}
          placeholder="http://127.0.0.1:7890"
          spellCheck={false}
          value={proxy}
        />
      ) : !onChangeProxyProfile ? (
        <p className="pf-hint">
          {mode === "direct"
            ? t("不走系统代理和代理环境变量，直接连这个供应商；适合国内可直连的中转。")
            : t("跟随系统代理（以及代理环境变量）；没有设置系统代理时就是直连。")}
        </p>
      ) : proxyProfileId === "direct" ? (
        <p className="pf-hint">{t("不走系统代理和代理环境变量，直接连这个供应商。")}</p>
      ) : null}
    </section>
  );
}

/** 限速编辑表单块：供共享供应商弹窗与直连供应商编辑弹窗共用。 */
export function ProviderLimitsFields({
  rpm,
  concurrency,
  onChangeRpm,
  onChangeConcurrency,
}: {
  rpm: string;
  concurrency: string;
  onChangeRpm: (value: string) => void;
  onChangeConcurrency: (value: string) => void;
}) {
  return (
    <section className="pf-section">
      <h4>{t("限速")}<small>{t("上游限制了 RPM 或并发时，在这里主动限住，不用等 429 再冷却")}</small></h4>
      <div className="pf-limits-grid">
        <label className="pf-field">
          <span>{t("每分钟最多请求数")} <small>RPM</small></span>
          <Input inputMode="numeric" onChange={(event) => onChangeRpm(event.currentTarget.value)} placeholder={t("不限")} value={rpm} />
        </label>
        <label className="pf-field">
          <span>{t("同时进行的最多请求数")} <small>{t("并发")}</small></span>
          <Input inputMode="numeric" onChange={(event) => onChangeConcurrency(event.currentTarget.value)} placeholder={t("不限")} value={concurrency} />
        </label>
      </div>
      <p className="pf-note">{t("按每个 Key 计；达到上限时先换别的 Key 或下一家，都满了就排队等待（最多 2 分钟）。")}</p>
    </section>
  );
}

export function priceSummary(entry: GatewayPoolEntry): string {
  const perModel = Object.keys(entry.modelPrices ?? {}).length;
  const price = entry.price;
  if (perModel) {
    const priced = entry.models.filter((model) => entry.modelPrices?.[model] || price).length;
    return tf("{0} / {1} 个模型", [priced, entry.models.length]);
  }
  if (!price) return "";
  const symbol = price.currency === "CNY" ? "¥" : "$";
  return tf("所有模型 · 输入 {0} · 缓存 {1} · 输出 {2}", [
    `${symbol}${formatPrice(price.input)}`,
    `${symbol}${formatPrice(price.cachedInput)}`,
    `${symbol}${formatPrice(price.output)}`,
  ]);
}

export function ProviderExtrasDialog({
  entry,
  busy,
  onSave,
  onCancel,
  section,
  renderTabs,
  noEnterAnimation,
  accessField,
  proxyProfiles = [],
  onSaveProxyProfile,
}: {
  entry: GatewayPoolEntry;
  busy: boolean;
  /** 价格页下面的「访问令牌」一节（没有「常规」页时由宿主传入，自带保存）。 */
  accessField?: ReactNode;
  proxyProfiles?: GatewayProxySelectOption[];
  onSaveProxyProfile?: (profileId: string) => void;
  /** 只编辑价格或只编辑代理；另一项原样保留。 */
  section: "price" | "proxy";
  /** `modelPrices` 为 null 表示不改按模型的价格。 */
  onSave: (price: ProviderPrice | null, modelPrices: Record<string, ProviderPrice> | null, proxy?: string) => void;
  onCancel: () => void;
  renderTabs?: (runIfClean: (action: () => void) => void) => ReactNode;
  noEnterAnimation?: boolean;
}) {
  const [rows, setRows] = useState<Record<string, PriceRow>>(() => initialPriceRows(entry));
  const [currency, setCurrency] = useState(() => initialPriceCurrency(entry));
  // 代理三种：沿用系统代理（留空）、单独代理（填地址）、不使用代理（直连，#2760）。
  const [proxyMode, setProxyMode] = useState<GatewayProxyMode>(() => gatewayProxyModeFromValue(entry.proxy));
  const [proxy, setProxy] = useState(() => gatewayProxyInputFromValue(entry.proxy));
  const [proxyProfileId, setProxyProfileId] = useState(() => entry.proxyProfileId || "");
  const setRow = (model: string, patch: Partial<PriceRow>) => setRows((previous) => ({ ...previous, [model]: { ...(previous[model] ?? EMPTY_PRICE_ROW), ...patch } }));
  const proxyValue = gatewayProxyValueFromState(proxyMode, proxy);
  const useProfile = Boolean(onSaveProxyProfile && (proxyProfiles.length || entry.proxyProfileId));
  const proxyError = useProfile ? "" : gatewayProxyErrorFromState(proxyMode, proxy);

  // 弹窗外壳：Esc 走全局栈（币种下拉开着时 Esc 只关下拉），改过再关会先确认，不丢填了一半的价格。
  const titleId = useId();
  const [initial] = useState(() => JSON.stringify({ rows, currency, proxyMode, proxy, proxyProfileId }));
  const dirty = JSON.stringify({ rows, currency, proxyMode, proxy, proxyProfileId }) !== initial;
  const { backdropProps, dialogProps, requestClose, confirmAction } = useModalShell<HTMLFormElement>({ onClose: onCancel, dirty, labelledBy: titleId });

  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <form
        {...dialogProps}
        className="pf-modal pf-extras-modal"
        data-no-enter={noEnterAnimation ? "true" : undefined}
        data-tabbed={renderTabs ? "true" : undefined}
        onSubmit={(event) => {
          event.preventDefault();
          if (section === "proxy") {
            if (useProfile && onSaveProxyProfile) onSaveProxyProfile(proxyProfileId);
            else if (!proxyError) onSave(entry.price ?? null, null, proxyValue);
            return;
          }
          const { price, modelPrices } = serializePriceRows(rows, currency);
          onSave(price, modelPrices);
        }}
      >
        <header className="pf-head">
          <Avatar baseUrl={entry.baseUrl} name={entry.name} />
          <div>
            <strong id={titleId}>{section === "price" ? tf("{0} 的价格", [maskAccountName(entry.name)]) : tf("{0} 的代理", [maskAccountName(entry.name)])}</strong>
            <small>{section === "price" ? t("用于「用量」里估算费用") : t("只作用于这个供应商")}</small>
          </div>
          <button aria-label={t("关闭")} className="pf-icon" onClick={() => void requestClose()} type="button"><X /></button>
        </header>
        {renderTabs?.((action) => void confirmAction(action))}

        <div className="pf-body">
          {section === "price" ? (
            <ProviderPriceFields
              baseUrl={entry.baseUrl}
              currency={currency}
              models={entry.models}
              onApplyMatches={hits => setRows(previous => applyPublicPrices(previous, hits))}
              onChangeCurrency={value => {
                setCurrency(value);
                setRows(previous => priceRowsWithCurrency(previous, value));
              }}
              onChangeRow={setRow}
              rows={rows}
            />
          ) : null}
          {section === "price" ? accessField : (
            <ProviderGatewayProxyFields
              mode={proxyMode}
              onChangeProxyProfile={useProfile ? setProxyProfileId : undefined}
              onChangeMode={setProxyMode}
              onChangeProxy={setProxy}
              proxy={proxy}
              proxyProfileId={proxyProfileId}
              proxyProfiles={proxyProfiles}
            />
          )}
        </div>

        <footer className="pf-foot">
          <span className="pf-error">{section === "proxy" ? proxyError : ""}</span>
          <Button onClick={() => void requestClose()} size="sm" type="button" variant="secondary">{t("取消")}</Button>
          <Button disabled={busy || (section === "proxy" && Boolean(proxyError))} size="sm" type="submit">{busy ? t("保存中") : t("保存")}</Button>
        </footer>
      </form>
    </div>,
    document.body,
  );
}

/** 详情里「限速」一行的展示文字：没设上限时为空。 */
export function keyLimitSummary(entry: GatewayPoolEntry): string {
  const parts: string[] = [];
  if (entry.keyRpm) parts.push(tf("每分钟 {0} 次", [entry.keyRpm]));
  if (entry.keyConcurrency) parts.push(tf("同时 {0} 个", [entry.keyConcurrency]));
  return parts.length ? tf("每个 Key · {0}", [parts.join(" · ")]) : "";
}

/** 供应商的主动限速（#1130 / #2726）：每个 Key 的 RPM / 并发上限，留空表示不限。 */
export function ProviderLimitsDialog({
  entry,
  busy,
  onSave,
  onCancel,
  renderTabs,
  noEnterAnimation,
}: {
  entry: GatewayPoolEntry;
  busy: boolean;
  onSave: (rpm: number | null, concurrency: number | null) => void;
  onCancel: () => void;
  renderTabs?: (runIfClean: (action: () => void) => void) => ReactNode;
  noEnterAnimation?: boolean;
}) {
  const [rpm, setRpm] = useState(entry.keyRpm ? String(entry.keyRpm) : "");
  const [concurrency, setConcurrency] = useState(entry.keyConcurrency ? String(entry.keyConcurrency) : "");
  const rpmValue = parseKeyLimit(rpm);
  const concurrencyValue = parseKeyLimit(concurrency);
  const invalid = Number.isNaN(rpmValue) || Number.isNaN(concurrencyValue);
  const titleId = useId();
  const dirty = rpm !== (entry.keyRpm ? String(entry.keyRpm) : "") || concurrency !== (entry.keyConcurrency ? String(entry.keyConcurrency) : "");
  const { backdropProps, dialogProps, requestClose, confirmAction } = useModalShell<HTMLFormElement>({ onClose: onCancel, dirty, labelledBy: titleId });

  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <form
        {...dialogProps}
        className="pf-modal pf-extras-modal"
        data-no-enter={noEnterAnimation ? "true" : undefined}
        data-tabbed={renderTabs ? "true" : undefined}
        onSubmit={(event) => {
          event.preventDefault();
          if (!invalid) onSave(rpmValue, concurrencyValue);
        }}
      >
        <header className="pf-head">
          <Avatar baseUrl={entry.baseUrl} name={entry.name} />
          <div>
            <strong id={titleId}>{tf("{0} 的限速", [maskAccountName(entry.name)])}</strong>
            <small>{t("按每个 Key 计，留空表示不限")}</small>
          </div>
          <button aria-label={t("关闭")} className="pf-icon" onClick={() => void requestClose()} type="button"><X /></button>
        </header>
        {renderTabs?.((action) => void confirmAction(action))}

        <div className="pf-body">
          <ProviderLimitsFields
            concurrency={concurrency}
            onChangeConcurrency={setConcurrency}
            onChangeRpm={setRpm}
            rpm={rpm}
          />
        </div>

        <footer className="pf-foot">
          <span className="pf-error">{invalid ? t("上限要填正整数，留空表示不限") : ""}</span>
          <Button onClick={() => void requestClose()} size="sm" type="button" variant="secondary">{t("取消")}</Button>
          <Button disabled={busy || invalid} size="sm" type="submit">{busy ? t("保存中") : t("保存")}</Button>
        </footer>
      </form>
    </div>,
    document.body,
  );
}

/**
 * new-api 的访问令牌（#2793）：new-api「个人设置 → 安全设置」里生成的访问令牌，区别于 API Key，
 * 只用来查账户余额。已保存的令牌只显示打码后的样子；令牌框留空表示沿用。
 */
export function ProviderNewApiAccessDialog({
  entry,
  busy,
  onSave,
  onClear,
  onCancel,
}: {
  entry: GatewayPoolEntry;
  busy: boolean;
  onSave: (token: string | null, userId: string) => void;
  onClear: () => void;
  onCancel: () => void;
}) {
  const saved = entry.newapiAccess ?? null;
  const [token, setToken] = useState("");
  const [showToken, setShowToken] = useState(false);
  const [userId, setUserId] = useState(saved?.userId ?? "");
  const tokenValue = token.trim();
  const userIdValue = userId.trim();
  // 还没保存过令牌时必须填；空着只是不能保存，不提示错误。
  const missing = !saved && !tokenValue;
  const error = /\s/.test(tokenValue)
    ? t("访问令牌里不能有空格或换行")
    : !/^\d*$/.test(userIdValue)
      ? t("用户 ID 只能是数字")
      : "";
  const titleId = useId();
  const dirty = token !== "" || userId !== (saved?.userId ?? "");
  const { backdropProps, dialogProps, requestClose } = useModalShell<HTMLFormElement>({ onClose: onCancel, dirty, labelledBy: titleId });

  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <form
        {...dialogProps}
        className="pf-modal pf-extras-modal"
        onSubmit={(event) => {
          event.preventDefault();
          // 叠在供应商编辑弹窗（也是 form）上：React 事件会穿过 portal 冒泡，不拦住就会顺带提交外层表单。
          event.stopPropagation();
          if (!error && !missing) onSave(tokenValue || null, userIdValue);
        }}
      >
        <header className="pf-head">
          <Avatar baseUrl={entry.baseUrl} name={entry.name} />
          <div>
            <strong id={titleId}>{tf("{0} 的访问令牌", [maskAccountName(entry.name)])}</strong>
            <small>{t("可选：只用来查 new-api 账户余额，留空不查")}</small>
          </div>
          <button aria-label={t("关闭")} className="pf-icon" onClick={() => void requestClose()} type="button"><X /></button>
        </header>

        <div className="pf-body">
          <section className="pf-section">
            <h4>{t("访问令牌")}<small>{t("在 new-api 的「个人设置 → 安全设置」里生成，不是 API Key")}</small></h4>
            <div className="pf-field">
              <span>{t("访问令牌")}</span>
              <div className="pf-key">
                <Input
                  aria-label={t("访问令牌")}
                  autoComplete="off"
                  onChange={(event) => setToken(event.currentTarget.value)}
                  placeholder={saved ? tf("已保存 {0}，留空不改", [saved.masked]) : t("粘贴访问令牌")}
                  spellCheck={false}
                  type={showToken ? "text" : "password"}
                  value={token}
                />
                <button
                  aria-label={showToken ? t("隐藏访问令牌") : t("显示访问令牌")}
                  aria-pressed={showToken}
                  className="pf-icon"
                  onClick={() => setShowToken((shown) => !shown)}
                  title={showToken ? t("隐藏访问令牌") : t("显示访问令牌")}
                  type="button"
                >
                  {showToken ? <EyeOff /> : <Eye />}
                </button>
              </div>
            </div>
            <label className="pf-field">
              <span>{t("用户 ID")} <small>New-Api-User</small></span>
              <Input inputMode="numeric" onChange={(event) => setUserId(event.currentTarget.value)} placeholder={t("个人设置里显示的 ID")} value={userId} />
            </label>
            <p className="pf-note">{t("按 new-api 文档，查余额要同时带访问令牌和用户 ID（旧版必须填用户 ID）；新版的分权限令牌需要勾选「个人资料 · 查看」。令牌只存在本机，和 Key 一样不显示原文。")}</p>
          </section>
        </div>

        <footer className="pf-foot">
          <span className="pf-error">{error}</span>
          {saved ? (
            <Button disabled={busy} onClick={onClear} size="sm" type="button" variant="ghost">{t("清除令牌")}</Button>
          ) : null}
          <Button onClick={() => void requestClose()} size="sm" type="button" variant="secondary">{t("取消")}</Button>
          <Button disabled={busy || missing || Boolean(error)} size="sm" type="submit">{busy ? t("保存中") : t("保存")}</Button>
        </footer>
      </form>
    </div>,
    document.body,
  );
}

/**
 * 共享供应商编辑弹窗里的「访问令牌」一行（#2793，2.9.0 改版后丢了入口，#3330 补回）：
 * 显示已保存的令牌（打码）和用户 ID，点编辑叠一层 ProviderNewApiAccessDialog。识别成 new-api 或配过时照常显示；
 * 还没识别出类型时也显示，标明「仅 new-api 站点」，供识别不出来的站点手动填写。识别结果和行上读数共用一份缓存，不多发请求。
 * `variant`：field 嵌在「常规」的连接一节里（和 API Key 同一种字段），section 在「价格」页单独成一节。
 */
export function ProviderNewApiAccessField({
  entry,
  busy,
  onSave,
  variant = "field",
}: {
  entry: GatewayPoolEntry;
  busy: boolean;
  /** 保存（clear 为 true 时清除）；成功返回 true，弹窗随之关闭。 */
  onSave: (token: string | null, userId: string, clear: boolean) => Promise<boolean>;
  variant?: "field" | "section";
}) {
  const { probe } = useRelayBillingProbe(
    relayBillingGatewayCacheKey(entry),
    () => invoke<Partial<RelayBillingProbe> & { status: string }>("probe_gateway_provider_billing", { id: entry.id }),
  );
  const [open, setOpen] = useState(false);
  const visibility = newApiAccessVisibility(entry, probe?.platform);
  if (visibility === "hidden") return null;
  const saved = entry.newapiAccess ?? null;
  const subtitle = visibility === "newapi"
    ? t("Key 不限额度时用它查 new-api 账户余额")
    : t("仅 new-api 站点：没自动识别出来也可以手动填写，用来查账户余额");
  const value = (
    <div className="gw-key-list">
      {saved ? (
        <span className="gw-key-item">
          <code className="gw-chip">{saved.masked}</code>
          {saved.userId ? <span className="gw-muted">{tf("用户 ID {0}", [saved.userId])}</span> : null}
          <button
            aria-label={t("编辑访问令牌")}
            className="gw-icon-button gw-inline-icon"
            disabled={busy}
            onClick={() => setOpen(true)}
            title={t("编辑访问令牌")}
            type="button"
          >
            <Pencil className="h-3.5 w-3.5" />
          </button>
        </span>
      ) : (
        <button className="gw-text-button" disabled={busy} onClick={() => setOpen(true)} type="button">
          <Plus className="h-3.5 w-3.5" />
          {t("填写访问令牌")}
        </button>
      )}
    </div>
  );
  const dialog = open ? (
    <ProviderNewApiAccessDialog
      busy={busy}
      entry={entry}
      onCancel={() => setOpen(false)}
      onClear={() => void onSave(null, "", true).then((ok) => { if (ok) setOpen(false); })}
      onSave={(token, userId) => void onSave(token, userId, false).then((ok) => { if (ok) setOpen(false); })}
    />
  ) : null;
  if (variant === "section") {
    return (
      <section className="pf-section" data-newapi-access={visibility}>
        <h4>{t("访问令牌")}<small>{subtitle}</small></h4>
        {value}
        {dialog}
      </section>
    );
  }
  return (
    <div className="pf-field" data-newapi-access={visibility}>
      <div className="pf-field-head">
        <span>{t("访问令牌")} <small>{subtitle}</small></span>
      </div>
      {value}
      {dialog}
    </div>
  );
}
