/** 推荐清单（ads.json）的本地存储兜底缓存：启动先显示未过期缓存，弱网拉取失败时避免列表与赞助商预设变空。 */
import type { AdItem, AdsResult } from "./app-types";

export const ADS_CACHE_STORAGE_KEY = "codex-plus.ads-cache.v1";

type StorageLike = Pick<Storage, "getItem" | "setItem" | "removeItem">;

function defaultStorage(): StorageLike | null {
  try {
    return typeof localStorage === "undefined" ? null : localStorage;
  } catch {
    return null;
  }
}

function localDay(now: Date): string {
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** 日期型清单项保留到本地当天结束。带时间的值按其对应的时刻到期。 */
export function isAdExpired(value: unknown, now: Date = new Date()): boolean {
  const expires = typeof value === "string" ? value.trim() : "";
  if (!expires) return false;
  if (/^\d{4}-\d{2}-\d{2}$/.test(expires)) return expires < localDay(now);
  const timestamp = Date.parse(expires);
  return Number.isFinite(timestamp) && timestamp <= now.getTime();
}

function isActiveCachedAd(value: unknown, now: Date): value is AdItem {
  return isRecord(value) && typeof value.title === "string" && typeof value.url === "string"
    && !isAdExpired(value.expires_at, now);
}

/** 从本地存储读取上次成功拉取的推荐清单，按本地日期过滤已过期条目；无有效数据时返回 null。 */
export function loadCachedAds(storage: StorageLike | null = defaultStorage(), now: Date = new Date()): AdsResult | null {
  if (!storage) return null;
  let raw: string | null = null;
  try {
    raw = storage.getItem(ADS_CACHE_STORAGE_KEY);
  } catch {
    return null;
  }
  if (!raw) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!isRecord(parsed)) return null;
  const ads = Array.isArray(parsed.ads) ? parsed.ads.filter((item): item is AdItem => isActiveCachedAd(item, now)) : [];
  const topAds = Array.isArray(parsed.topAds) ? parsed.topAds.filter((item): item is AdItem => isActiveCachedAd(item, now)) : [];
  const topAd = isActiveCachedAd(parsed.topAd, now) ? parsed.topAd : topAds[0];
  if (!ads.length && !topAds.length && !topAd) return null;
  return {
    status: "ok",
    message: typeof parsed.message === "string" ? parsed.message : "",
    version: typeof parsed.version === "number" && Number.isFinite(parsed.version) ? parsed.version : 1,
    ads,
    ...(topAd ? { topAd } : {}),
    ...(topAds.length ? { topAds } : topAd ? { topAds: [topAd] } : {}),
  };
}

/** 仅缓存远端成功返回的推荐清单；若远端明确返回空清单则清掉旧缓存，避免已下线赞助商滞留。 */
export function saveCachedAds(result: AdsResult, storage: StorageLike | null = defaultStorage()): void {
  if (!storage || result.status !== "ok") return;
  const ads = Array.isArray(result.ads) ? result.ads : [];
  const topAds = Array.isArray(result.topAds) ? result.topAds : [];
  const topAd = result.topAd;
  try {
    if (!ads.length && !topAds.length && !topAd) {
      storage.removeItem(ADS_CACHE_STORAGE_KEY);
      return;
    }
    storage.setItem(
      ADS_CACHE_STORAGE_KEY,
      JSON.stringify({
        version: result.version,
        ads,
        ...(topAd ? { topAd } : {}),
        ...(topAds.length ? { topAds } : {}),
      }),
    );
  } catch {
    // 忽略配额或隐私模式写入失败
  }
}
