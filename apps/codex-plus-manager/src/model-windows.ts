import { DEFAULT_AUTO_COMPACT_PERCENT, isValidAutoCompactPercent, normalizeAutoCompactPercent } from "./auto-compact.ts";
import type { RelayProfile } from "./app-types.ts";
import { modelMetadataKey, modelSlugFromRowName, parseModelRowName } from "./model-metadata.ts";

/// 把 model_windows JSON map 按 model_list 行顺序转成文本（每行一个窗口，空行表示默认）。
export function modelWindowsMapToText(modelList: string, modelWindows: string): string {
  try {
    const map = JSON.parse(modelWindows || "{}") as Record<string, string>;
    return modelList
      .split("\n")
      .map((line) => map[line.trim()] ?? "")
      .join("\n");
  } catch {
    return "";
  }
}

/// 把左右 textarea 文本组装成 model_windows JSON map。
export function modelWindowsTextToMap(modelList: string, modelWindowsText: string): string {
  const models = modelList.split("\n").map((s) => s.trim()).filter(Boolean);
  const windows = modelWindowsText.split("\n").map((s) => s.trim());
  const map: Record<string, string> = {};
  models.forEach((model, index) => {
    if (windows[index]) {
      map[model] = windows[index];
    }
  });
  return JSON.stringify(map);
}

/// 图片处理模式。
export type ImageHandling = "" | "send-as-is" | "strip" | "vlm";

export type ModelWindowRow = {
  model: string;
  window: string;
  /// 自动压缩百分比；空值在保存时使用 Codex++ 的明确默认值 90%。
  autoCompact: string;
  imageHandling: ImageHandling;
};

export type ModelWindowRowsValidationIssue = {
  code: "duplicateModel" | "invalidWindow" | "invalidAutoCompact";
  model: string;
};

/// 按拖动结果移动模型行，保留行内的窗口、压缩和图片处理配置。
/// 索引无效或指向同一行时返回原数组引用，避免无意义的状态更新。
export function reorderModelWindowRows<T extends ModelWindowRow>(
  rows: T[],
  activeIndex: number,
  overIndex: number,
): T[] {
  if (
    activeIndex < 0
    || activeIndex >= rows.length
    || overIndex < 0
    || overIndex >= rows.length
    || activeIndex === overIndex
  ) {
    return rows;
  }
  const next = [...rows];
  const [moved] = next.splice(activeIndex, 1);
  next.splice(overIndex, 0, moved);
  return next;
}

function asStringMap(value: unknown): Record<string, string> {
  if (!value || typeof value !== "object" || Array.isArray(value)) return {};
  return value as Record<string, string>;
}

/// 归一化模型行名得到的 map key：剥掉 `[1M]` 窗口后缀，**保留原大小写**。
///
/// 运行期优先精确匹配请求里的模型名。大小写不敏感只用于兼容回退，
/// 落盘时要保留上游原始 slug（issue #2345）。
export function modelMapKeyFromRowName(rowName: string): string {
  return modelSlugFromRowName(rowName.trim());
}

/// 按模型查 map：先按归一化 key 查，再依次回退到原始行名、去后缀后的大小写不敏感匹配。
///
/// 回退分支专门吃历史数据——旧版本保存过的 key 可能是带后缀的行名原样，直接
/// 丢掉会让用户已配好的值看起来「被重置」。兼容回退与 Rust lookup_model_map 一致：
/// 已存的 key 也剥掉窗口后缀，并按键排序后取第一个。
export function lookupModelMapEntry<T>(
  map: Record<string, T>,
  modelName: string,
): T | undefined {
  const raw = modelName.trim();
  if (!raw) return undefined;
  const { canonicalSlug, key: lower } = parseModelRowName(raw);
  const direct = map[canonicalSlug] ?? map[raw];
  if (direct !== undefined) return direct;
  for (const key of Object.keys(map).sort()) {
    if (modelMetadataKey(key) === lower) return map[key];
  }
  return undefined;
}

export function isValidModelWindow(value: string): boolean {
  const trimmed = value.trim();
  if (!trimmed) return true;
  const match = trimmed.match(/^(\d+)([KkMm])?$/);
  if (!match) return false;
  const multiplier = match[2]?.toLowerCase() === "m"
    ? 1_000_000n
    : match[2]
      ? 1_000n
      : 1n;
  const tokens = BigInt(match[1]) * multiplier;
  return tokens > 0n && tokens <= 18_446_744_073_709_551_615n;
}

export function modelWindowRowsValidationError(rows: ModelWindowRow[]): ModelWindowRowsValidationIssue | null {
  // 同样按规范 slug 判重：带后缀与不带后缀的同名行会写进同一组 map key，
  // 静默覆盖比报错更难排查（issue #2345）。
  const seen = new Set<string>();
  for (const row of rows) {
    const model = row.model.trim();
    if (!model) continue;
    const dedupeKey = modelMapKeyFromRowName(model) || model;
    if (seen.has(dedupeKey)) return { code: "duplicateModel", model };
    seen.add(dedupeKey);
    if (!isValidModelWindow(row.window)) return { code: "invalidWindow", model };
    if (!isValidAutoCompactPercent(row.autoCompact ?? "")) {
      return { code: "invalidAutoCompact", model };
    }
  }
  return null;
}

export function mergeModelWindowRows(
  currentRows: ModelWindowRow[],
  incomingRows: ModelWindowRow[],
): ModelWindowRow[] {
  const rows: ModelWindowRow[] = [];
  // 去重按规范 slug：`deepseek-v4-pro[1M]` 与 `deepseek-v4-pro` 是同一个模型的
  // 两种写法，同时存在会在序列化时互相覆盖同一张 map 的同一个 key（issue #2345）。
  const seen = new Set<string>();
  const append = (row: ModelWindowRow) => {
    const model = row.model.trim();
    if (!model) return;
    const dedupeKey = modelMapKeyFromRowName(model) || model;
    if (seen.has(dedupeKey)) return;
    seen.add(dedupeKey);
    rows.push({
      model,
      window: row.window.trim(),
      autoCompact: normalizeAutoCompactPercent(row.autoCompact ?? ""),
      imageHandling: row.imageHandling ?? "send-as-is",
    });
  };
  currentRows.forEach(append);
  incomingRows.forEach(append);
  // 没有模型就返回空列表：调用方据此不渲染任何空行。
  return rows;
}

function parseModelVlm(source?: string) {
  let parsed: unknown;
  try {
    parsed = JSON.parse(source || "{}");
  } catch {
    parsed = null;
  }
  const record = parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : null;
  const rules = new Map<string, unknown>(Object.entries(record ?? {}));
  const exact = new Map<string, ImageHandling>();
  const fallback = new Map<string, ImageHandling>();
  // 与 Rust lookup_model_map 一致：原名、去后缀的精确键、按键排序后的大小写兼容回退。
  for (const model of [...rules.keys()].sort()) {
    const mode = rules.get(model);
    if (mode !== "strip" && mode !== "vlm" && mode !== "send-as-is") continue;
    const key = modelMetadataKey(model);
    if (!key) continue;
    exact.set(model, mode);
    if (!fallback.has(key)) fallback.set(key, mode);
  }
  const lookup = (model: string): ImageHandling => {
    const { canonicalSlug, key } = parseModelRowName(model);
    return exact.get(model.trim()) ?? exact.get(canonicalSlug) ?? fallback.get(key) ?? "send-as-is";
  };
  return { rules, lookup, original: record && source ? source : "{}" };
}

type ModelVlmSource = Pick<RelayProfile, "modelList" | "modelVlm">;

/** 只更新编辑器实际改过的图片规则。列表外的模型也可能在请求中出现，未知值原样保留。 */
export function serializeModelVlm(
  rows: readonly { model: string; imageHandling?: ImageHandling }[],
  previous?: ModelVlmSource,
): string {
  const { rules, lookup, original } = parseModelVlm(previous?.modelVlm);
  // 单行改大小写或窗口后缀仍是同一模型；列表里同时有 GLM 和 glm 时，两行可以分别删除。
  const previousSlugs = new Set((previous?.modelList || "").split("\n").map(modelMapKeyFromRowName).filter(Boolean));
  const previousCounts = new Map<string, number>();
  for (const slug of previousSlugs) {
    const key = slug.toLowerCase();
    previousCounts.set(key, (previousCounts.get(key) ?? 0) + 1);
  }
  const current = new Map<string, Map<string, ImageHandling>>();
  const changed = new Set<string>();
  for (const row of rows) {
    const { canonicalSlug, key } = parseModelRowName(row.model);
    if (!key) continue;
    // 上游新加的行和 Codex 注入页没有选择发图方式，沿用已存规则。
    const before = lookup(row.model);
    const mode = row.imageHandling || before;
    if (mode !== before) changed.add(key);
    const variants = current.get(key) ?? new Map<string, ImageHandling>();
    variants.set(canonicalSlug, mode);
    current.set(key, variants);
  }
  for (const [key, count] of previousCounts) {
    if ((current.get(key)?.size ?? 0) < count) changed.add(key);
  }
  if (!changed.size) return original;
  for (const model of rules.keys()) {
    if (changed.has(modelMetadataKey(model))) rules.delete(model);
  }
  for (const key of changed) {
    const variants = current.get(key);
    // 仅当同组还有其它大小写变体启用图片处理时，才需要显式写出 send-as-is 阻止兼容回退。
    if (!variants || ![...variants.values()].some((mode) => mode !== "send-as-is")) continue;
    for (const [slug, mode] of variants) rules.set(slug, mode);
  }
  return JSON.stringify(Object.fromEntries(rules));
}

export function modelWindowRowsFromProfile(
  modelList: string,
  modelWindows: string,
  modelVlm?: string,
  modelAutoCompact?: string,
): ModelWindowRow[] {
  let map: Record<string, string> = {};
  try {
    map = asStringMap(JSON.parse(modelWindows || "{}"));
  } catch {
    map = {};
  }
  let autoCompactMap: Record<string, string> = {};
  try {
    autoCompactMap = asStringMap(JSON.parse(modelAutoCompact || "{}"));
  } catch {
    autoCompactMap = {};
  }
  const vlm = parseModelVlm(modelVlm);
  const rows = modelList
    .split("\n")
    .map((model) => model.trim())
    .filter(Boolean)
    .map((model) => {
      const window = lookupModelMapEntry(map, model);
      const autoCompact = lookupModelMapEntry(autoCompactMap, model);
      return {
        model,
        window: typeof window === "string" ? window : "",
        autoCompact: normalizeAutoCompactPercent(
          typeof autoCompact === "string" ? autoCompact : DEFAULT_AUTO_COMPACT_PERCENT,
        ),
        imageHandling: vlm.lookup(model),
      };
    });
  // 没有模型就返回空列表：编辑器不显示空行，用户用「添加模型」显式加行。
  return rows;
}

export function serializeModelWindowRows(rows: ModelWindowRow[], previous?: ModelVlmSource): {
  modelList: string;
  modelWindows: string;
  modelVlm: string;
  modelAutoCompact: string;
} {
  const modelList: string[] = [];
  const modelWindows: Record<string, string> = {};
  const modelAutoCompact: Record<string, string> = {};
  const merged = mergeModelWindowRows(rows, []);
  merged.forEach((row) => {
    const model = row.model.trim();
    if (!model) return;
    // model_list 保留原样行名（含 `[1M]` 后缀），新写入的配置键使用去掉后缀的 slug（issue #2345）。
    const key = modelMapKeyFromRowName(model) || model;
    modelList.push(model);
    const window = row.window.trim();
    if (window) {
      modelWindows[key] = window;
    }
    const autoCompact = normalizeAutoCompactPercent(
      row.autoCompact?.trim() || DEFAULT_AUTO_COMPACT_PERCENT,
    );
    modelAutoCompact[key] = autoCompact;
  });
  return {
    modelList: modelList.join("\n"),
    modelWindows: JSON.stringify(modelWindows),
    modelVlm: serializeModelVlm(merged, previous),
    modelAutoCompact: JSON.stringify(modelAutoCompact),
  };
}

export type BuildModelWindowsResult =
  | { ok: true; modelWindows: string }
  | { ok: false; error: string };

/// 校验模型列表与窗口文本行数一致，并组装成 model_windows JSON。
export function buildModelWindows(modelList: string, modelWindowsText: string): BuildModelWindowsResult {
  const models = modelList.split("\n").map((s) => s.trim()).filter(Boolean);
  const windows = modelWindowsText.split("\n").map((s) => s.trim());
  if (models.length !== windows.length) {
    return {
      ok: false,
      error: `模型名称有 ${models.length} 行，上下文窗口有 ${windows.length} 行，请保持行数一致。`,
    };
  }
  return { ok: true, modelWindows: modelWindowsTextToMap(modelList, modelWindowsText) };
}
