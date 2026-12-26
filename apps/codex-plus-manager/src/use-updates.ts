import { type RefObject, useEffect, useRef, useState } from "react";
import type {
  SettingsResult,
  TaskProgress,
  UpdateDownloadState,
  UpdateResult,
} from "./app-types";
import { UPDATE_CHECK_INTERVAL_MS, UpdateNotifications, hasUpdateAsset, updateAssetKey, updatePreferencesFrom } from "./update-notification";
import { t } from "@/i18n";
import { isSuccessStatus, normalizeSettings, stringifyError } from "./app-shared";
import { listen } from "@tauri-apps/api/event";
import type { UpdateProgressEvent } from "./app-support";
import type { AppCore } from "./app-core";
import { rebaseSettingsReceipt } from "./settings-rebase";

export type UpdatesDeps = Pick<AppCore, "settings" | "call" | "showNotice" | "setSettings" | "setSettingsForm" | "run"> & {
  settingsRef: RefObject<SettingsResult | null>;
};

type BackgroundDownload = { done: Promise<void>; state: UpdateDownloadState };
type BackgroundProgress = UpdateProgressEvent & { version: string; assetName: string; assetSha256?: string | null };

/** 应用更新：检查、后台下载、安装与更新提示。 */
export function useUpdates({ settings, settingsRef, call, showNotice, setSettings, setSettingsForm, run }: UpdatesDeps) {
  const [update, setUpdate] = useState<UpdateResult | null>(null);
  const [updatePrompt, setUpdatePrompt] = useState<UpdateResult | null>(null);
  const updateNotifications = useRef(new UpdateNotifications());
  const updateCheckPending = useRef<{ manual: boolean } | null>(null);
  const updateInstallPending = useRef(false);
  const [updateDownload, setUpdateDownload] = useState<UpdateDownloadState | null>(null);
  const visibleDownload = useRef<string | null>(null);
  const updateDownloads = useRef(new Map<string, BackgroundDownload>());
  // 更新提醒偏好以已保存的设置为准；草稿里的开关等自动保存落盘后才生效。
  const savedUpdateChannel = useRef<string | null>(null);
  useEffect(() => {
    if (!settings) return;
    updateNotifications.current.setPreferences(updatePreferencesFrom(settings.settings));
    const channel = settings.settings.updateChannel || "stable";
    // 切换通道后，不再展示、复用或自动下载旧通道的检查结果。
    if (savedUpdateChannel.current !== null && savedUpdateChannel.current !== channel) {
      updateCheckPending.current = null;
      visibleDownload.current = null;
      setUpdateDownload(null);
      setUpdate(null);
      setUpdatePrompt(null);
    }
    savedUpdateChannel.current = channel;
  }, [settings]);
  const [updateInstallProgress, setUpdateInstallProgress] = useState<TaskProgress>({
    active: false,
    percent: 0,
    message: t("尚未运行安装包更新。"),
  });

  // 启动时的后台检查早于设置加载：先单独读一次更新偏好，避免漏掉「跳过此版本」和「关闭自动检查」。
  const ensureUpdatePreferences = async () => {
    try {
      const result = await call<SettingsResult>("load_settings");
      if (!updateNotifications.current.preferencesLoaded) updateNotifications.current.setPreferences(updatePreferencesFrom(result.settings));
    } catch {
      // 读不到设置时按默认（自动检查、不跳过）继续，不打扰用户。
    }
  };

  const checkUpdate = async (silent = false) => {
    if (silent) {
      if (!updateNotifications.current.preferencesLoaded) await ensureUpdatePreferences();
      // 关闭「启动时自动检查更新」后，启动与定时的后台检查都不再联网；手动检查不受影响。
      if (!updateNotifications.current.autoCheckEnabled()) return;
    }
    if (updateInstallPending.current) return;
    if (updateCheckPending.current) {
      // 手动检查复用正在进行的后台请求，但仍按用户主动检查显示结果。
      if (!silent) updateCheckPending.current.manual = true;
      return;
    }
    const request = { manual: !silent };
    updateCheckPending.current = request;
    try {
      const result = await call<UpdateResult>("check_update");
      if (updateCheckPending.current !== request) return;
      // 后台检查失败时保留上次可用的安装包，手动检查仍显示错误。
      if (request.manual || result.status !== "failed") setUpdate(result);
      if (result.status !== "failed") void downloadUpdateInBackground(result);
      // 后台检查到新版本不弹窗：安装包在后台下载，侧栏底部卡片提示「已下载 · 点击安装」，点了再弹窗。
      // 只有用户主动点「检查更新」才直接弹窗。
      if (!request.manual) return;
      if (updateNotifications.current.shouldPrompt(result, true)) {
        setUpdatePrompt(result);
      } else {
        showNotice(t("GitHub Release 检查"), result.message, result.status);
      }
    } catch (error) {
      if (updateCheckPending.current === request && request.manual) showNotice(t("GitHub Release 检查"), stringifyError(error), "failed");
    } finally {
      if (updateCheckPending.current === request) updateCheckPending.current = null;
    }
  };

  const closeUpdatePrompt = () => {
    if (updatePrompt?.latestVersion) updateNotifications.current.dismiss(updatePrompt.latestVersion);
    setUpdatePrompt(null);
  };

  // 「跳过此版本」：本次会话立即生效，并只把这一个键写进 settings.json；
  // 回执可能还包含刚轮换的凭据，保留其它本地编辑。
  const skipUpdateVersion = async (version: string) => {
    updateNotifications.current.skipVersion(version);
    setUpdatePrompt(null);
    try {
      const result = await call<SettingsResult>("skip_update_version", { version });
      if (!isSuccessStatus(result.status)) {
        showNotice(t("跳过此版本"), result.message, "failed");
        return;
      }
      const fresh = normalizeSettings(result.settings);
      const observed = settingsRef.current?.settings;
      const previous = normalizeSettings(settings?.settings ?? observed ?? result.settings);
      setSettings(result);
      setSettingsForm((current) => ({
        ...rebaseSettingsReceipt(normalizeSettings(current), previous, fresh, observed && normalizeSettings(observed)),
        updateSkippedVersion: fresh.updateSkippedVersion,
      }));
    } catch (error) {
      showNotice(t("跳过此版本"), stringifyError(error), "failed");
    }
  };

  const releaseOf = (selected: UpdateResult | null | undefined) =>
    hasUpdateAsset(selected)
      ? {
          version: selected.latestVersion,
          url: "",
          body: selected.releaseSummary ?? "",
          asset_name: selected.assetName,
          asset_url: selected.assetUrl,
          asset_sha256: selected.assetSha256 ?? null,
          checksums_url: selected.checksumsUrl ?? null,
          prerelease: selected.prerelease === true,
        }
      : null;

  /**
   * 「有可用更新时自动下载」：检查到新版本就在后台把安装包下好，只下载、不安装；
   * 用户点「安装」时 perform_update 直接用下好的安装包。失败不打扰用户，点「安装」时会重新下载。
   */
  const downloadUpdateInBackground = async (result: UpdateResult) => {
    const release = releaseOf(result);
    if (!result.updateAvailable || !release) {
      visibleDownload.current = null;
      setUpdateDownload(null);
      return;
    }
    const key = updateAssetKey(result);
    visibleDownload.current = key;
    if (result.downloaded) {
      setUpdateDownload({ version: release.version, state: "ready", percent: 100 });
      return;
    }
    if (!updateNotifications.current.preferencesLoaded) await ensureUpdatePreferences();
    if (visibleDownload.current !== key || updateInstallPending.current) return;
    const jobs = updateDownloads.current;
    const existing = jobs.get(key);
    if (existing) {
      setUpdateDownload(existing.state);
      return existing.done;
    }
    // 窗口重建后重新订阅已有任务；后端会合并下载与安装对同一文件的请求。
    if (!result.downloading && !updateNotifications.current.autoDownloadEnabled()) {
      setUpdateDownload(null);
      return;
    }
    let finish!: () => void;
    const job: BackgroundDownload = {
      done: new Promise<void>((resolve) => { finish = resolve; }),
      state: { version: release.version, state: "downloading", percent: null },
    };
    jobs.set(key, job);
    setUpdateDownload(job.state);
    const publish = (state: UpdateDownloadState) => {
      if (jobs.get(key) !== job) return;
      job.state = state;
      if (visibleDownload.current === key) setUpdateDownload(state);
    };
    let unlisten: (() => void) | null = null;
    try {
      unlisten = await listen<BackgroundProgress>("update-download-progress", (event) => {
        const progress = event.payload;
        if (progress.version !== release.version || progress.assetName !== release.asset_name ||
            (progress.assetSha256 ?? null) !== release.asset_sha256) return;
        publish({ version: release.version, state: "downloading", percent: progress.stage === "downloading" ? progress.percent ?? null : 100 });
      });
      const downloaded = await call<UpdateResult>("download_update", { release, waitOnly: result.downloading === true });
      if (isSuccessStatus(downloaded.status)) {
        publish({ version: release.version, state: "ready", percent: 100 });
        setUpdate((current) => current && updateAssetKey(current) === key ? { ...current, downloaded: true, downloading: false } : current);
      } else {
        publish({ version: release.version, state: "failed", percent: null, message: downloaded.message });
      }
    } catch (error) {
      publish({ version: release.version, state: "failed", percent: null, message: stringifyError(error) });
    } finally {
      if (jobs.get(key) === job) jobs.delete(key);
      finish();
      unlisten?.();
    }
  };

  const performUpdate = async (selectedUpdate = update) => {
    if (updateInstallPending.current) return;
    const release = releaseOf(selectedUpdate);
    if (!release) {
      showNotice(t("更新安装"), t("请先检查更新并选择可下载的 Release asset。"), "failed");
      return;
    }
    updateInstallPending.current = true;
    const background = updateDownloads.current.get(updateAssetKey(selectedUpdate));
    setUpdateInstallProgress({
      active: true,
      percent: 0,
      indeterminate: true,
      message: background ? t("正在等后台下载完成…") : t("正在准备下载安装包…"),
    });
    // 后台还在下这个版本：等它下完，perform_update 会直接用下好的安装包。
    if (background) await background.done;
    const fallbackTimer = window.setTimeout(() => {
      setUpdateInstallProgress((current) =>
        current.active && current.indeterminate
          ? { ...current, message: t("更新包仍在处理中，请保持窗口打开；完成后会自动更新状态。") }
          : current,
      );
    }, 15_000);
    let unlisten: (() => void) | null = null;
    try {
      unlisten = await listen<UpdateProgressEvent>("update-progress", (event) => {
        const progress = event.payload;
        const message =
          progress.stage === "downloading"
            ? t("正在下载安装包…")
            : progress.stage === "writing"
              ? t("正在写入安装包并准备安装…")
              : t("正在启动安装器…");
        setUpdateInstallProgress({
          active: true,
          percent: progress.stage === "downloading" ? (progress.percent ?? 0) : 0,
          indeterminate: progress.stage !== "downloading" || progress.percent == null,
          message,
        });
      });
      const result = await run(() => call<UpdateResult>("perform_update", { release }));
      if (result) {
        setUpdate({ ...selectedUpdate!, ...result });
        setUpdateInstallProgress({
          active: false,
          percent: result.progress ?? 100,
          indeterminate: false,
          message: result.message,
          failed: result.status === "failed",
        });
        showNotice(t("更新安装"), result.message, result.status);
      } else {
        setUpdateInstallProgress({
          active: false,
          percent: 100,
          indeterminate: false,
          message: t("安装包更新失败，请查看错误提示后重试。"),
          failed: true,
        });
      }
    } catch (error) {
      const message = stringifyError(error);
      setUpdateInstallProgress({ active: false, percent: 0, indeterminate: false, message, failed: true });
      showNotice(t("更新安装"), message, "failed");
    } finally {
      updateInstallPending.current = false;
      window.clearTimeout(fallbackTimer);
      unlisten?.();
    }
  };

  useEffect(() => {
    // 长期开着管理器也能发现更新；后台检查失败不打扰当前操作。
    const timer = window.setInterval(() => void checkUpdate(true), UPDATE_CHECK_INTERVAL_MS);
    return () => window.clearInterval(timer);
  }, []);

  return {
    checkUpdate,
    performUpdate,
    update,
    updateNotifications,
    updateDownload,
    setUpdatePrompt,
    updateInstallProgress,
    updatePrompt,
    closeUpdatePrompt,
    skipUpdateVersion,
  };
}
