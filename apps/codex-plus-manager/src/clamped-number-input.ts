/**
 * 设置页数字框的提交规则：输入过程中允许空值和暂时越界的草稿，
 * 避免一清空或敲到非数字就被钳到 min；完整落在区间内的数字可以立刻提交，
 * 失焦时再按 min/max 收口（空值 / NaN 落到 min）。
 */
export function numberInputOnChange(raw: string, min: number, max: number): number | null {
  if (raw.trim() === "") return null;
  const parsed = Number(raw);
  if (!Number.isFinite(parsed)) return null;
  const rounded = Math.round(parsed);
  if (rounded < min || rounded > max) return null;
  return rounded;
}

export function numberInputOnCommit(raw: string, min: number, max: number): number {
  const parsed = Number(raw);
  if (!Number.isFinite(parsed)) return min;
  return Math.min(max, Math.max(min, Math.round(parsed)));
}
