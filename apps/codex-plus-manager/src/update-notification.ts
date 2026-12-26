export const UPDATE_CHECK_INTERVAL_MS = 4 * 60 * 60 * 1000;
export const UPDATE_MUTED_DAY_KEY = "codex-plus-update-muted-day";

type UpdateCandidate = {
  status: string;
  latestVersion?: string | null;
  updateAvailable?: boolean;
};

type UpdateAsset = {
  portableReleaseUrl?: string | null;
  latestVersion?: string | null;
  assetName?: string | null;
  assetUrl?: string | null;
  assetSha256?: string | null;
};

export function hasUpdateAsset(update?: UpdateAsset | null): update is UpdateAsset & {
  latestVersion: string;
  assetName: string;
  assetUrl: string;
} {
  return Boolean(!update?.portableReleaseUrl && update?.latestVersion?.trim() && update.assetName?.trim() && update.assetUrl?.trim());
}

export function updateAssetKey(update?: UpdateAsset | null) {
  return JSON.stringify([update?.latestVersion, update?.assetName, update?.assetSha256]);
}

type ReminderStorage = Pick<Storage, "getItem" | "setItem">;

/** 存在 settings.json 里的更新提醒偏好（#1272）。 */
export type UpdatePreferences = {
  /** 启动时及运行期间自动检查更新；关掉后只有手动检查会联网。 */
  autoCheck: boolean;
  /** 「跳过此版本」记下的版本；该版本及更低版本不再自动提示。空串表示没有跳过。 */
  skippedVersion: string;
  /** 有可用更新时自动下载安装包。 */
  autoDownload: boolean;
};

/** 从后端设置里取出更新提醒偏好；旧设置缺键时按默认（自动检查、不跳过、自动下载）。 */
export function updatePreferencesFrom(settings: { updateAutoCheck?: boolean; updateSkippedVersion?: string; updateAutoDownload?: boolean } | null | undefined): UpdatePreferences {
  return {
    autoCheck: settings?.updateAutoCheck !== false,
    skippedVersion: (settings?.updateSkippedVersion ?? "").trim(),
    autoDownload: settings?.updateAutoDownload !== false,
  };
}

function localDay(now: Date): string {
  return [now.getFullYear(), String(now.getMonth() + 1).padStart(2, "0"), String(now.getDate()).padStart(2, "0")].join("-");
}

/** 与后端 `parse_version_tag` 同规则：去掉前缀 v，取开头的数字段；解析不了返回 null。 */
function versionParts(value: string): bigint[] | null {
  const digits = value.trim().replace(/^[vV]+/, "").match(/^[0-9.]+/)?.[0];
  if (!digits) return null;
  const parts = digits.split(".");
  return parts.includes("") ? null : parts.map(BigInt);
}

/** 与 Rust compare_version_tags 共用排序规则，供客户端更新和扩展市场使用。 */
export function compareVersionTags(candidate: string, current: string): number | null {
  const left = versionParts(candidate);
  const right = versionParts(current);
  if (!left || !right) return null;
  for (let index = 0; index < Math.max(left.length, right.length); index++) {
    const a = left[index] ?? 0n;
    const b = right[index] ?? 0n;
    if (a !== b) return a < b ? -1 : 1;
  }
  // 与 Rust compare_version_tags 一致：同号正式版高于预发布版，忽略构建元数据。
  const prerelease = (value: string) => value.split("+", 1)[0].match(/-(.+)$/)?.[1].trim().toLowerCase();
  const a = prerelease(candidate);
  const b = prerelease(current);
  if (a === b) return 0;
  if (!a) return 1;
  if (!b) return -1;
  const identifiers = (value: string) => value.split(".").map(part => /^\d+$/.test(part) ? BigInt(part) : part);
  const from = identifiers(a);
  const to = identifiers(b);
  for (let index = 0; index < Math.min(from.length, to.length); index++) {
    if (from[index] === to[index]) continue;
    if (typeof from[index] !== typeof to[index]) return typeof from[index] === "bigint" ? -1 : 1;
    return from[index] < to[index] ? -1 : 1;
  }
  return Math.sign(from.length - to.length);
}

/** candidate 不高于 skipped 时返回 true；版本号解析不了就只按字面相同判断。 */
export function isVersionSkipped(candidate: string, skipped: string): boolean {
  if (!skipped.trim()) return false;
  const ordering = compareVersionTags(candidate, skipped);
  return ordering === null ? candidate.trim() === skipped.trim() : ordering <= 0;
}

export class UpdateNotifications {
  private dismissedVersions = new Set<string>();
  private mutedDay: string | null = null;
  private preferences: UpdatePreferences | null = null;
  private storage: () => ReminderStorage;

  constructor(storage: () => ReminderStorage = () => window.localStorage) {
    this.storage = storage;
  }

  /** 后端设置是否已经读到过；没读到前自动检查要先读一次，免得启动时漏掉「跳过」或「关闭自动检查」。 */
  get preferencesLoaded(): boolean {
    return this.preferences !== null;
  }

  setPreferences(preferences: UpdatePreferences): void {
    this.preferences = { autoCheck: preferences.autoCheck, skippedVersion: preferences.skippedVersion.trim(), autoDownload: preferences.autoDownload };
  }

  /** 是否允许后台自动检查；读不到设置时按默认开启。 */
  autoCheckEnabled(): boolean {
    return this.preferences?.autoCheck !== false;
  }

  /** 是否允许后台自动下载安装包；读不到设置时按默认开启。 */
  autoDownloadEnabled(): boolean {
    return this.preferences?.autoDownload !== false;
  }

  shouldPrompt(update: UpdateCandidate, manual = false, now = new Date()): boolean {
    if (update.status !== "ok" || !update.updateAvailable || !update.latestVersion) return false;
    // 用户主动检查始终可查看更新；“关闭”“跳过此版本”“今日不再提示”只影响自动提醒。
    if (manual) return true;
    if (this.dismissedVersions.has(update.latestVersion)) return false;
    return this.shouldRemind(update, now);
  }

  /**
   * 侧栏底部的「新版本」卡片要不要显示。后台检查到新版本不再弹窗，只靠这张卡片提醒；
   * 「跳过此版本」「今日不再提示」会把它藏起来，「关闭提示」只关弹窗、卡片还在。
   */
  shouldRemind(update: UpdateCandidate, now = new Date()): boolean {
    if (update.status !== "ok" || !update.updateAvailable || !update.latestVersion) return false;
    if (this.preferences && isVersionSkipped(update.latestVersion, this.preferences.skippedVersion)) return false;
    const today = localDay(now);
    if (this.mutedDay === today) return false;
    try {
      return this.storage().getItem(UPDATE_MUTED_DAY_KEY) !== today;
    } catch {
      return true;
    }
  }

  dismiss(version: string): void {
    this.dismissedVersions.add(version);
  }

  /** 「跳过此版本」：本次会话立即生效；持久化由调用方写入后端设置。 */
  skipVersion(version: string): void {
    this.preferences = { autoCheck: this.autoCheckEnabled(), skippedVersion: version.trim(), autoDownload: this.autoDownloadEnabled() };
  }

  muteToday(now = new Date()): void {
    this.mutedDay = localDay(now);
    try {
      this.storage().setItem(UPDATE_MUTED_DAY_KEY, this.mutedDay);
    } catch {
      // 存储不可用时，本次会话仍遵守今日静默。
    }
  }
}
