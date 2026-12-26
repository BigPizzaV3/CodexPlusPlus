type IdentifiedRow = { id: string; [key: string]: unknown };
type ConflictHandler = () => void;

function same(left: unknown, right: unknown) {
  return left === right || JSON.stringify(left) === JSON.stringify(right);
}

// 供应商和 Key 列表都有稳定 ID。先处理删改冲突，再按 ID 合并两端独立的字段编辑。
// 本地未调序时跟随外部顺序，否则沿用本地顺序，把外部新增项附到末尾。
function mergeRows(
  local: IdentifiedRow[],
  base: IdentifiedRow[],
  fresh: IdentifiedRow[],
  onConflict?: ConflictHandler,
): IdentifiedRow[] {
  const before = new Map(base.map(row => [row.id, row]));
  const edits = new Map(local.map(row => [row.id, row]));
  const latest = new Map(fresh.map(row => [row.id, row]));
  const ordered = same([...edits.keys()], [...before.keys()])
    ? new Set([...latest.keys(), ...edits.keys()])
    : new Set([...edits.keys(), ...latest.keys()]);
  const merged: IdentifiedRow[] = [];
  for (const id of ordered) {
    const original = before.get(id);
    const edited = edits.get(id);
    const current = latest.get(id);
    if (!original) {
      if (edited && current && !same(edited, current)) onConflict?.();
      const addition = edited ?? current;
      if (addition) merged.push(addition);
    } else if (!edited || !current) {
      const remaining = edited ?? current;
      if (remaining && !same(remaining, original)) onConflict?.();
    } else {
      merged.push(mergeFields(edited, original, current, onConflict, true));
    }
  }
  return merged;
}

function mergeFields<T extends object>(
  local: T, base: T, fresh: T, onConflict?: ConflictHandler, profile = false,
): T {
  const merged = { ...fresh } as Record<string, unknown>;
  const original = base as Record<string, unknown>;
  for (const [key, value] of Object.entries(local)) {
    if (key === "revision" || key === "nativeAuthSelection") continue;
    const before = original[key];
    const current = merged[key];
    if (same(value, before) || same(value, current)) continue;
    if (same(current, before)) {
      merged[key] = value;
    } else if ((key === "relayProfiles" || key === "apiKeys")
      && Array.isArray(value) && Array.isArray(before) && Array.isArray(current)) {
      merged[key] = mergeRows(value, before, current, onConflict);
    } else {
      if (profile) onConflict?.();
      merged[key] = value;
    }
  }
  if (profile && !merged.noAuth && merged.activeApiKeyId && Array.isArray(merged.apiKeys)
    && !same(merged.apiKeys, original.apiKeys)) {
    const selected = merged.apiKeys.find(key => key.id === merged.activeApiKeyId);
    if (!selected || selected.apiKey !== merged.apiKey) onConflict?.();
  }
  return merged as T;
}

/** 调用方使用同一套规范化。回执是新的基线，只叠加相对于 previous 的本地编辑。 */
export function rebaseSettingsEdits<T extends object>(
  form: T, previous: T, latest: T, onProfileConflict?: ConflictHandler,
): T {
  return mergeFields(form, previous, latest, onProfileConflict);
}

// 后台刷新可能只更新了设置快照。只有表单也已跟随该版本，才能拿它判断哪些字段是新编辑。
export function rebaseSettingsReceipt<T extends { revision?: string }>(
  form: T, submitted: T, saved: T, observed?: T,
): T {
  const baseline = observed && observed.revision === form.revision && observed.revision !== submitted.revision
    ? observed
    : submitted;
  return rebaseSettingsEdits(form, baseline, saved);
}

/** 详情与其他窗口同时改到同一字段时，保留编辑器中的草稿，交给用户处理。 */
export function mergeRelayProfileEdits<T extends { id: string }>(draft: T, previous: T, latest: T): T | null {
  if (draft.id !== previous.id || draft.id !== latest.id) return null;
  if (same(previous, latest)) return draft;
  if (same(previous, draft)) return latest;
  let conflict = false;
  const merged = mergeFields(draft, previous, latest, () => { conflict = true; }, true);
  return conflict ? null : merged;
}
