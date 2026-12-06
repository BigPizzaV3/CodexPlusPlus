export type UsageViewport = { start: number; end: number };

export function clampUsageViewport(total: number, viewport: UsageViewport): UsageViewport {
  if (total === 0) return { start: 0, end: 0 };
  const end = Math.max(1, Math.min(total, viewport.end));
  const start = Math.max(0, Math.min(end - 1, viewport.start));
  return { start, end };
}

export function dragUsageViewport(total: number, viewport: UsageViewport, distance: number, width: number): UsageViewport {
  const current = clampUsageViewport(total, viewport);
  const size = current.end - current.start;
  if (size === total || width <= 0) return current;
  const shift = Math.round(distance / width * size);
  const start = Math.max(0, Math.min(total - size, current.start + shift));
  return { start, end: start + size };
}
