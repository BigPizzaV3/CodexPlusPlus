import type { QuotaWindow } from "./gateway-model";

export function resetProgress(window: QuotaWindow, now: number) {
  const { windowMinutes, resetsAtMs } = window;
  if (!windowMinutes || windowMinutes <= 0 || !resetsAtMs || resetsAtMs <= now) return null;
  const elapsed = 1 - (resetsAtMs - now) / (windowMinutes * 60000);
  return elapsed >= 0 ? elapsed * 100 : null;
}
