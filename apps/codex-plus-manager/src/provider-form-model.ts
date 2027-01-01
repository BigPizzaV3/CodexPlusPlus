/** 「添加 / 编辑供应商」弹窗的草稿操作：模型列表与默认模型、多个 Key、自动价格。 */
import { splitModels, type ProviderDraft, type ProviderPrice } from "./gateway-model.ts";

/** 这些名称只用于解释客户端的计费边界，不是网关的订阅类型。 */
export function modelClientSearch(query: string) {
  const name = query.trim().toLowerCase().replace(/[\s_-]+/g, "");
  if (/^(?:workbuddy(?:ai|code)?|codebuddy)$/.test(name)) return "WorkBuddy";
  if (/^trae(?:cn|ide|cli|solo)?$/.test(name)) return "TRAE";
  return null;
}

/** 用户自己配置的完整 API 地址可转为基础地址。只识别公开协议的路径，不解析配置文件或凭据。 */
export function externalApiEndpoint(address: string): Pick<ProviderDraft, "baseUrl" | "protocol"> | null {
  const raw = address.trim();
  if (!/^https:\/\/[^\s?#\\@]+$/i.test(raw)) return null;
  let url: URL;
  try { url = new URL(raw); } catch { return null; }
  if (url.username || url.password || /^(?:127\.|\[|0\.|localhost\.?$)/i.test(url.hostname)) return null;
  const suffixes = [
    ["/chat/completions", "chatCompletions"], ["/responses", "responses"], ["/messages", "anthropicMessages"],
  ] as const;
  const path = url.pathname.replace(/\/+$/, "");
  const lowerPath = path.toLowerCase();
  for (const [suffix, protocol] of suffixes) {
    if (lowerPath.endsWith(suffix)) return { baseUrl: url.origin + path.slice(0, -suffix.length), protocol };
  }
  // Gemini 完整地址把模型和动作写在路径里，基础地址停在 /models 之前。
  const gemini = /^(.*)\/models\/[^/]+:(?:streamGenerateContent|generateContent)$/i.exec(path);
  if (gemini) return { baseUrl: url.origin + gemini[1], protocol: "gemini" };
  return null;
}

/** 公开价格表的一次匹配（每百万 token，美元），与后端 PriceMatch 对应。 */
export type PriceMatch = {
  providerId: string;
  providerName: string;
  modelId: string;
  currency: string;
  input: number;
  cachedInput: number;
  output: number;
  context?: number | null;
};

export function draftModels(draft: ProviderDraft): string[] {
  return splitModels(draft.modelList);
}

/** 默认模型：显式选的那个在列表里就用它，否则用列表第一个。 */
export function defaultModel(draft: ProviderDraft): string {
  const models = draftModels(draft);
  const chosen = draft.model.trim();
  return chosen && models.includes(chosen) ? chosen : models[0] ?? chosen;
}

/** 换一份模型列表；原来的默认模型还在就保留，不在就清空（等于用第一个）。 */
export function withModels(draft: ProviderDraft, models: string[]): ProviderDraft {
  const unique = [...new Set(models.map((model) => model.trim()).filter(Boolean))];
  const keep = unique.includes(draft.model.trim()) ? draft.model.trim() : "";
  return { ...draft, modelList: unique.join("\n"), model: keep };
}

export function addModel(draft: ProviderDraft, model: string): ProviderDraft {
  return withModels(draft, [...draftModels(draft), ...splitModels(model)]);
}

export function removeModel(draft: ProviderDraft, model: string): ProviderDraft {
  return withModels(draft, draftModels(draft).filter((item) => item !== model));
}

export function draftKeys(draft: ProviderDraft): string[] {
  const keys = draft.keys.split(/\r?\n/);
  return keys.length ? keys : [""];
}

export function withKeys(draft: ProviderDraft, keys: string[]): ProviderDraft {
  return { ...draft, keys: keys.join("\n") };
}

/** 价格数字：最多 4 位小数，去掉末尾的 0。 */
export function formatPrice(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return "0";
  return String(Number(value.toFixed(4)));
}

export function draftWithPrice(draft: ProviderDraft, match: PriceMatch): ProviderDraft {
  return {
    ...draft,
    priceCurrency: match.currency || "USD",
    priceInput: formatPrice(match.input),
    priceCached: formatPrice(match.cachedInput),
    priceOutput: formatPrice(match.output),
  };
}

export function hasPrice(draft: ProviderDraft): boolean {
  return [draft.priceInput, draft.priceCached, draft.priceOutput].some((value) => Number(value) > 0);
}

/** 价格表里一行的输入框文字（每百万 token）；fast 为可选 Fast 档位倍率（如 2）。 */
export type PriceRow = {
  input: string;
  cached: string;
  output: string;
  currency?: string;
  fast?: string;
  fastPrices?: Pick<ProviderPrice, "fastInput" | "fastCachedInput" | "fastOutput">;
};

export const EMPTY_PRICE_ROW: PriceRow = { input: "", cached: "", output: "" };

export function priceRowFrom(price: ProviderPrice | null | undefined): PriceRow {
  if (!price) return EMPTY_PRICE_ROW;
  const row: PriceRow = { input: String(price.input), cached: String(price.cachedInput), output: String(price.output), currency: price.currency };
  if (price.fastMultiplier != null && Number.isFinite(price.fastMultiplier) && price.fastMultiplier > 0) {
    row.fast = String(price.fastMultiplier);
  }
  const { fastInput, fastCachedInput, fastOutput } = price;
  if (fastInput != null || fastCachedInput != null || fastOutput != null) {
    row.fastPrices = { fastInput, fastCachedInput, fastOutput };
  }
  return row;
}

export function priceRowFromMatch(match: PriceMatch, previous?: PriceRow): PriceRow {
  const currency = match.currency || "USD";
  return {
    input: formatPrice(match.input),
    cached: formatPrice(match.cachedInput),
    output: formatPrice(match.output),
    currency,
    ...(previous?.fast ? { fast: previous.fast } : {}),
    ...(previous?.currency === currency && previous.fastPrices ? { fastPrices: previous.fastPrices } : {}),
  };
}

/** 只有手动选择整表币种才统一各行；公开价格匹配只更新命中行。 */
export function priceRowsWithCurrency(rows: Record<string, PriceRow>, currency: string) {
  return Object.fromEntries(Object.entries(rows).map(([model, row]) => [model, { ...row, currency }]));
}

export function applyPublicPrices(rows: Record<string, PriceRow>, hits: Array<[string, PriceMatch]>) {
  const next = { ...rows };
  for (const [model, match] of hits) next[model] = priceRowFromMatch(match, rows[model]);
  return next;
}

function priceValue(text: string): number {
  const value = Number(text.trim());
  return Number.isFinite(value) && value > 0 ? value : 0;
}

/** 一行都没填（或都是 0）时返回 null，表示这个模型不单独计价。 */
export function priceFromRow(row: PriceRow, currency: string): ProviderPrice | null {
  const fastMultiplier = row.fast ? priceValue(row.fast) : 0;
  const price: ProviderPrice = {
    currency: row.currency || currency || "USD",
    input: priceValue(row.input),
    cachedInput: priceValue(row.cached),
    output: priceValue(row.output),
    ...(fastMultiplier > 0 ? { fastMultiplier } : {}),
    ...row.fastPrices,
  };
  return price.input || price.cachedInput || price.output ? price : null;
}

export function priceFromMatch(match: PriceMatch): ProviderPrice {
  return { currency: match.currency || "USD", input: match.input, cachedInput: match.cachedInput, output: match.output };
}

/** 各模型的价格表 → 提交给后端的 `modelPrices`（只留填了的）。 */
export function modelPricesFromRows(rows: Record<string, PriceRow>, currency: string): Record<string, ProviderPrice> {
  const prices: Record<string, ProviderPrice> = {};
  for (const [model, row] of Object.entries(rows)) {
    const price = priceFromRow(row, currency);
    if (price) prices[model] = price;
  }
  return prices;
}

/** 新建供应商填完 Key 后自动拉取上游模型的去重签名：
 * 要求地址是合法 http(s) URL、首个 Key 至少 8 个字符且不是弹窗初始自带的占位 Key（如 ollama）。 */
export function autoFetchModelsKey(options: {
  editing: boolean;
  subscriptionEditing: boolean;
  baseUrl: string;
  protocol: string;
  firstKey: string;
  initialFirstKey: string;
  manualOnly?: boolean;
}): string | null {
  if (options.manualOnly || options.editing || options.subscriptionEditing) return null;
  const baseUrl = options.baseUrl.trim();
  const key = options.firstKey.trim();
  if (!/^https?:\/\/[^/\s]+/i.test(baseUrl)) return null;
  if (key.length < 8 || key === options.initialFirstKey.trim()) return null;
  return `${options.protocol}\0${baseUrl}\0${key}`;
}
