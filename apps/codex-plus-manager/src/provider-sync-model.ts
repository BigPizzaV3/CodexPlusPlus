/** 模型「从上游同步 / 获取」的勾选口径（#2785）：上游新增的默认不勾，列表里已有的默认留着，
 * 勾选结果算出改完的列表和默认模型。供应商详情的同步预览和编辑弹窗的勾选列表共用。 */

/** 后端 `ModelSyncPreview`，随状态一起摊平在结果里。 */
export type ModelSyncPreview = {
  /** 上游现在的全部模型。 */
  upstream: string[];
  /** 现在的列表（默认模型在最前）。 */
  current: string[];
  defaultModel: string;
  /** 上游有、列表里没有的。 */
  added: string[];
  /** 列表里有、上游已经没有的。 */
  removed: string[];
};

/** 比较用的模型名：忽略大小写和 `[1M]` 这类窗口后缀（与后端一致）。 */
export function modelSlug(model: string): string {
  return model.trim().replace(/\[[^\]]*\]$/, "").trim().toLowerCase();
}

export function sameModel(left: string, right: string): boolean {
  return modelSlug(left) === modelSlug(right);
}

/** 模型列表和上游的差异：上游有、列表里没有的（added），列表里有、上游已没有的（removed）。 */
export type UpstreamDiff = { added: string[]; removed: string[] };

/** 按当前列表（可能已在弹窗里手动改过）和上游的全部模型算差异，比对口径同 {@link sameModel}。 */
export function upstreamDiff(models: string[], upstream: string[]): UpstreamDiff {
  return {
    added: upstream.filter((model, index) => !models.some((item) => sameModel(item, model))
      && upstream.findIndex((item) => sameModel(item, model)) === index),
    removed: models.filter((model) => !upstream.some((item) => sameModel(item, model))),
  };
}

/** 编辑弹窗「从上游获取」勾选列表的一行。 */
export type PickerRow = {
  model: string;
  /** 已在当前列表里（默认勾上，取消勾选表示移除）。 */
  inList: boolean;
  /** 上游有这个模型。 */
  upstream: boolean;
};

/** 勾选列表：先列现有的（按原顺序，标出上游有没有），再列上游新增的（默认不勾）。 */
export function pickerRows(existing: string[], fetched: string[]): PickerRow[] {
  const rows: PickerRow[] = existing.map((model) => ({ model, inList: true, upstream: fetched.some((item) => sameModel(item, model)) }));
  for (const model of fetched) {
    if (!rows.some((row) => sameModel(row.model, model))) rows.push({ model, inList: false, upstream: true });
  }
  return rows;
}

/** 只应用相对拉取时的勾选差异，保留之后的手工增删、顺序和同名窗口变体。 */
export function pickerOutcome(rows: PickerRow[], selected: ReadonlySet<string>, currentModels?: string[]) {
  const current = currentModels ?? rows.filter(row => row.inList).map(row => row.model);
  const removedNames = new Set(rows.filter(row => row.inList && !selected.has(row.model)).map(row => row.model));
  const models = current.filter(model => !removedNames.has(model));
  const removed = current.length - models.length;
  const existing = new Set(models.map(modelSlug));
  let added = 0;
  for (const row of rows) {
    if (row.inList || !selected.has(row.model) || existing.has(modelSlug(row.model))) continue;
    models.push(row.model);
    existing.add(modelSlug(row.model));
    added++;
  }
  return { models, added, removed };
}

/** 勾选面板仍打开且用户改动了勾选（新增或移除）时，返回待合并的最终模型列表；
 * 避免用户勾完新增模型后直接点底部「保存」忘记点「使用选中的 N 个」导致新增丢失（#3524）。 */
export function pendingPickerModels(
  picker: { rows: PickerRow[]; selected: ReadonlySet<string> } | null,
  currentModels?: string[],
): string[] | null {
  if (!picker) return null;
  const outcome = pickerOutcome(picker.rows, picker.selected, currentModels);
  if ((outcome.added === 0 && outcome.removed === 0) || outcome.models.length === 0) return null;
  return outcome.models;
}

/** 按搜索词筛：忽略大小写的子串匹配。 */
export function filterModels<T>(items: T[], query: string, name: (item: T) => string): T[] {
  const needle = query.trim().toLowerCase();
  return needle ? items.filter((item) => name(item).toLowerCase().includes(needle)) : items;
}


/** 每把 Key 可见的目录可能不同。多 Key 供应商只提示差异，留给用户逐项确认移除。 */
export function defaultSyncRemovals(removed: string[], keyCount: number) {
  return new Set(keyCount > 1 ? [] : removed);
}

/** 重取同一份上游目录时保留勾选和手动取消的选项，只有首次出现的差异才用默认值。 */
export function refreshSyncSelection(previous: string[], selected: Set<string>, next: string[], defaults = new Set<string>()) {
  const known = new Set(previous.map(modelSlug));
  const checked = new Set([...selected].map(modelSlug));
  return new Set(next.filter((model) => {
    const slug = modelSlug(model);
    return known.has(slug) ? checked.has(slug) : defaults.has(model);
  }));
}
