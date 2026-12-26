import { useCallback, useEffect, useState, useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Download, Eye, EyeOff, Loader2, Plug, Save, ShieldCheck, Upload } from "lucide-react";
import { Input } from "@/components/ui/input";
import { AppSelect, type AppSelectOption } from "./AppSelect";
import { appConfirm } from "./app-dialog";
import { CxBadge, CxCard, CxRow, CxSection } from "./cx-layout";
import { refreshGateway } from "./gateway-store";
import { Switch } from "./gateway-ui";
import { addChatLink, chatIdFromLink, currentChatHistory, subscribeChatHistory } from "./chatgpt-history";
import { localResourceChoices, type SyncResource } from "./CloudSyncPanel.resources";
import { t, tf } from "./i18n";
import { announceBackendSettingsChanged } from "./settings-events";
import "./CloudSyncPanel.css";

export type CloudSyncBackendKind = "webDav" | "s3";

export interface WebDavConfig {
  url: string;
  username: string;
  password: string;
  remotePath: string;
}

export interface S3Config {
  endpoint: string;
  region: string;
  bucket: string;
  prefix: string;
  accessKeyId: string;
  secretAccessKey: string;
  forcePathStyle: boolean;
}

export interface CloudSyncScope {
  includeSettings: boolean;
  includeGateway: boolean;
  includeRelaySidecars: boolean;
  includePromptPresets: boolean;
  preserveLocalPaths: boolean;
}

export interface CloudSyncConfig {
  enabled: boolean;
  backend: CloudSyncBackendKind;
  webdav: WebDavConfig;
  s3: S3Config;
  scope: CloudSyncScope;
  deviceId: string;
  deviceName: string;
  lastPushAtMs?: number | null;
  lastPullAtMs?: number | null;
  lastRemoteSha256?: string | null;
  lastRemoteDevice?: string | null;
}

export interface CloudSyncPreview {
  resourceCount: number;
  skippedResourceCount: number;
  schema: number;
  appVersion: string;
  deviceId: string;
  deviceName: string;
  createdAtMs: number;
  remoteSha256: string;
  hasSettings: boolean;
  hasGateway: boolean;
  hasRelaySidecars: boolean;
  hasPromptPresets: boolean;
  providerCount: number;
  gatewayProviderCount: number;
  gatewayGroupCount: number;
  promptPresetCount: number;
  conflict: boolean;
}

interface CloudSyncLoadResponse {
  status: string;
  config: CloudSyncConfig;
  hasWebdavPassword: boolean;
  hasS3Secret: boolean;
}

interface CloudSyncTestResponse {
  status: string;
  result: {
    ok: boolean;
    backend: CloudSyncBackendKind;
    message: string;
  };
}

interface CloudSyncPushResponse {
  status: string;
  result: {
    backend: CloudSyncBackendKind;
    pushedAtMs: number;
    remoteSha256: string;
    bytesUploaded: number;
    preview: CloudSyncPreview;
  };
  config: CloudSyncConfig;
  hasWebdavPassword: boolean;
  hasS3Secret: boolean;
}

interface CloudSyncPreviewResponse {
  status: string;
  preview: CloudSyncPreview | null;
}

interface CloudSyncPullResponse {
  status: string;
  result: {
    backend: CloudSyncBackendKind;
    pulledAtMs: number;
    remoteSha256: string;
    backupDir: string;
    restoredItems: string[];
    resources: SyncResource[];
    preview: CloudSyncPreview;
  };
  config: CloudSyncConfig;
  hasWebdavPassword: boolean;
  hasS3Secret: boolean;
}

const DEFAULT_WEBDAV_REMOTE_PATH = "codex-plus/sync-v1.enc.json";
const DEFAULT_S3_REGION = "auto";
const DEFAULT_S3_PREFIX = "codex-plus";

function defaultConfig(): CloudSyncConfig {
  return {
    enabled: false,
    backend: "webDav",
    webdav: {
      url: "",
      username: "",
      password: "",
      remotePath: DEFAULT_WEBDAV_REMOTE_PATH,
    },
    s3: {
      endpoint: "",
      region: DEFAULT_S3_REGION,
      bucket: "",
      prefix: DEFAULT_S3_PREFIX,
      accessKeyId: "",
      secretAccessKey: "",
      forcePathStyle: true,
    },
    scope: {
      includeSettings: true,
      includeGateway: true,
      includeRelaySidecars: true,
      includePromptPresets: true,
      preserveLocalPaths: true,
    },
    deviceId: "",
    deviceName: "",
    lastPushAtMs: null,
    lastPullAtMs: null,
    lastRemoteSha256: null,
    lastRemoteDevice: null,
  };
}

function formatTimestamp(ms?: number | null): string {
  if (!ms || !Number.isFinite(ms)) return t("从未");
  const date = new Date(ms);
  if (Number.isNaN(date.getTime())) return t("从未");
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

function formatError(error: unknown): string {
  if (error instanceof Error) return error.message;
  return String(error);
}

/** WebDAV / S3 端到端加密云同步面板。
 *  口令仅在当前会话输入、不落盘；WebDAV 密码与 S3 Secret Key 沿用 `********` 占位哨兵，避免误覆盖已保存凭据。 */
export function CloudSyncPanel({ notify }: { notify?: (message: string) => void }) {
  const [draft, setDraft] = useState<CloudSyncConfig>(defaultConfig);
  const [hasWebdavPassword, setHasWebdavPassword] = useState(false);
  const [hasS3Secret, setHasS3Secret] = useState(false);
  const [passphrase, setPassphrase] = useState("");
  const [showPassphrase, setShowPassphrase] = useState(false);
  const [resourceLink, setResourceLink] = useState("");
  const chats = useSyncExternalStore(subscribeChatHistory, currentChatHistory);
  const [skills, setSkills] = useState<SyncResource[]>([]);
  const [picker, setPicker] = useState<"skills" | "chats" | null>(null);
  const [query, setQuery] = useState("");
  const [limit, setLimit] = useState(12);
  const [outgoing, setOutgoing] = useState<SyncResource[]>([]);
  const [incoming, setIncoming] = useState<SyncResource[]>([]);
  const [busy, setBusy] = useState<"load" | "save" | "test" | "push" | "pull" | "resource" | null>(null);
  const [notice, setNotice] = useState<{ tone: "ok" | "error" | "warn"; text: string } | null>(null);

  const report = useCallback(
    (tone: "ok" | "error" | "warn", text: string) => {
      setNotice({ tone, text });
      notify?.(text);
    },
    [notify],
  );

  const applyServerState = useCallback((res: Pick<CloudSyncLoadResponse, "config" | "hasWebdavPassword" | "hasS3Secret">) => {
    setDraft(res.config);
    setHasWebdavPassword(Boolean(res.hasWebdavPassword));
    setHasS3Secret(Boolean(res.hasS3Secret));
  }, []);

  const load = useCallback(async () => {
    setBusy("load");
    try {
      const res = await invoke<CloudSyncLoadResponse>("cloud_sync_request", { action: "load" });
      applyServerState(res);
    } catch (error) {
      setNotice({ tone: "error", text: formatError(error) });
    } finally {
      setBusy(null);
    }
  }, [applyServerState]);

  useEffect(() => {
    void load();
  }, [load]);

  const updateWebdav = <K extends keyof WebDavConfig>(key: K, value: WebDavConfig[K]) => {
    setDraft((current) => ({ ...current, webdav: { ...current.webdav, [key]: value } }));
  };

  const updateS3 = <K extends keyof S3Config>(key: K, value: S3Config[K]) => {
    setDraft((current) => ({ ...current, s3: { ...current.s3, [key]: value } }));
  };

  const updateScope = <K extends keyof CloudSyncScope>(key: K, value: CloudSyncScope[K]) => {
    setDraft((current) => ({ ...current, scope: { ...current.scope, [key]: value } }));
  };

  const save = useCallback(async () => {
    setBusy("save");
    setNotice(null);
    try {
      const res = await invoke<CloudSyncLoadResponse>("cloud_sync_request", {
        action: "save",
        payload: { config: draft },
      });
      applyServerState(res);
      report("ok", t("云同步配置已保存。"));
    } catch (error) {
      report("error", tf("保存云同步配置失败：{0}", [formatError(error)]));
    } finally {
      setBusy(null);
    }
  }, [applyServerState, draft, report]);

  const testConnection = useCallback(async () => {
    setBusy("test");
    setNotice(null);
    try {
      const res = await invoke<CloudSyncTestResponse>("cloud_sync_request", {
        action: "test",
        payload: { config: draft },
      });
      report("ok", res.result.message || t("连接测试通过。"));
    } catch (error) {
      report("error", tf("连接测试失败：{0}", [formatError(error)]));
    } finally {
      setBusy(null);
    }
  }, [draft, report]);

  const pickLocal = async (kind: "skills" | "chats") => {
    setQuery("");
    setLimit(12);
    setPicker(null);
    if (picker === kind) return;
    if (kind === "skills") {
      setBusy("resource");
      try {
        const res = await invoke<{ resources: SyncResource[] }>("cloud_sync_request", { action: "listSkillResources" });
        setSkills(res.resources);
      } catch (error) {
        report("error", formatError(error));
        return;
      } finally {
        setBusy(null);
      }
    }
    setPicker(kind);
  };

  const handleResource = async (link: string, preview: boolean) => {
    if (!preview && outgoing.length >= 100) {
      report("warn", t("每次最多同步 100 个资源链接。"));
      return;
    }
    if (preview && addChatLink(link)) {
      setIncoming(items => items.filter(item => item.link !== link));
      report("ok", t("已加入会话管理的 ChatGPT 临时索引。"));
      return;
    }
    setBusy("resource");
    try {
      if (preview) {
        await invoke("cloud_sync_request", { action: "previewResource", payload: { link } });
      } else {
        const resource = await invoke<SyncResource>("cloud_sync_request", { action: "checkResource", payload: { link } });
        setOutgoing(items => items.some(item => item.link === resource.link) ? items : [...items, resource]);
        if (link === resourceLink.trim()) setResourceLink("");
      }
      setNotice(null);
    } catch (error) {
      report("error", formatError(error));
    } finally {
      setBusy(null);
    }
  };

  const push = useCallback(async () => {
    if (resourceLink.trim()) {
      report("warn", t("请先添加或清空输入框中的资源链接。"));
      return;
    }
    if (!passphrase) {
      report("warn", t("请先输入同步加密口令再上传。"));
      return;
    }
    const scope = draft.scope;
    const parts = [scope.includeSettings && "settings.json", scope.includeGateway && "gateway.json",
      scope.includeRelaySidecars && t("代理与特性"), scope.includePromptPresets && t("提示词预设")].filter(Boolean);
    if (!parts.length && !outgoing.length) {
      report("warn", t("请先选择要上传的配置或资源。"));
      return;
    }
    setBusy("push");
    setNotice(null);
    try {
      const replacing = Boolean(draft.lastRemoteSha256);
      const confirmed = await appConfirm([
        tf("配置范围：{0}", [parts.join("、") || t("无")]),
        tf("本次选择了 {0} 个资源或会话链接。", [outgoing.length]),
        ...(parts.length ? [t("配置可能包含供应商密钥，将随快照加密上传。")] : []),
        ...(replacing ? [t("将替换整个云端快照，未选中的配置和资源不会保留。需要保留旧链接时，请先单独拉取并重新添加。")] : []),
      ].join("\n"), {
        title: replacing ? t("确认替换云端快照？") : t("确认加密上传？"),
        confirmText: replacing ? t("替换并上传") : t("加密上传"), cancelText: t("取消"), danger: replacing,
      });
      if (!confirmed) return;
      const res = await invoke<CloudSyncPushResponse>("cloud_sync_request", {
        action: "push",
        payload: { passphrase, config: draft, replaceSha256: draft.lastRemoteSha256, resourceLinks: outgoing.map(item => item.link) },
      });
      applyServerState(res);
      setOutgoing([]);
      const { preview, bytesUploaded } = res.result;
      report(
        "ok",
        tf("已加密上传到云端（{0}，含 {1} 个直连供应商、{2} 个共享供应商、{3} 个模型组、{4} 个资源或会话链接）。", [
          formatBytes(bytesUploaded),
          preview.providerCount,
          preview.gatewayProviderCount,
          preview.gatewayGroupCount,
          preview.resourceCount,
        ]),
      );
    } catch (error) {
      report("error", tf("加密上传失败：{0}", [formatError(error)]));
    } finally {
      setBusy(null);
    }
  }, [applyServerState, draft, passphrase, report, outgoing, resourceLink]);

  const pull = useCallback(async (onlyResources = false) => {
    if (!passphrase) {
      report("warn", t("请先输入同步加密口令再拉取。"));
      return;
    }
    setBusy("pull");
    setNotice(null);
    try {
      const previewRes = await invoke<CloudSyncPreviewResponse>("cloud_sync_request", {
        action: "previewPull",
        payload: { passphrase, config: draft },
      });
      const preview = previewRes.preview;
      if (!preview) {
        report("warn", t("云端尚无同步快照，请先在源设备加密上传。"));
        return;
      }

      const skipped = preview.skippedResourceCount ?? 0;
      const available = preview.resourceCount - skipped;
      const warning = tf("已跳过 {0} 个可能含凭据或不受支持的链接。", [skipped]);
      if (onlyResources) {
        if (!available) {
          setIncoming([]);
          report("warn", skipped ? warning : t("该快照没有资源或会话链接。"));
          return;
        }
        const confirmed = await appConfirm([
          tf("来源设备：{0}（{1}）", [preview.deviceName || preview.deviceId, formatTimestamp(preview.createdAtMs)]),
          tf("只读取 {0} 个资源或会话链接，保留在当前页面。不会恢复本机配置，导入需逐项确认。", [available]),
          ...(skipped ? [warning] : []),
        ].join("\n"), { title: t("仅拉取资源与会话链接？"), confirmText: t("读取链接"), cancelText: t("取消") });
        if (!confirmed) return;
        const res = await invoke<{ resources: SyncResource[] }>("cloud_sync_request", {
          action: "readResources", payload: { passphrase, config: draft, previewSha256: preview.remoteSha256 },
        });
        setIncoming(res.resources);
        report("ok", tf("已读取 {0} 个链接，未修改本机配置。", [res.resources.length]));
        return;
      }

      const includedParts: string[] = [];
      if (preview.hasSettings) includedParts.push("settings.json");
      if (preview.hasGateway) includedParts.push("gateway.json");
      if (preview.hasRelaySidecars) includedParts.push(t("供应商代理与特性侧边配置"));
      if (preview.hasPromptPresets) includedParts.push(t("全局提示词预设"));
      if (available) includedParts.push(tf("{0} 个资源或会话链接（需逐项确认）", [available]));
      if (skipped) includedParts.push(warning);

      const lines: string[] = [
        tf("来源设备：{0}（v{1}）", [preview.deviceName || preview.deviceId || "—", preview.appVersion || "—"]),
        tf("快照时间：{0}", [formatTimestamp(preview.createdAtMs)]),
        tf("内容统计：{0} 个直连供应商 · {1} 个本地服务供应商 · {2} 个模型组 · {3} 条提示词预设", [
          preview.providerCount,
          preview.gatewayProviderCount,
          preview.gatewayGroupCount,
          preview.promptPresetCount,
        ]),
        tf("快照包含：{0}", [includedParts.join("、") || t("无")]),
        draft.scope.preserveLocalPaths
          ? t("路径策略：保留本机应用路径与启动参数。")
          : t("路径策略：使用云端路径覆盖本机应用路径。"),
        t("恢复前会自动备份当前本机配置到状态目录的 backups 文件夹。"),
      ];
      if (preview.conflict) {
        lines.unshift(t("⚠ 检测到远端快照自上次同步后已发生变化，继续拉取将覆盖本机对应配置。"));
      }

      const confirmed = await appConfirm(lines.join("\n"), {
        title: preview.conflict ? t("远端配置已更新，确认覆盖拉取？") : t("确认从云端拉取并恢复配置"),
        confirmText: t("备份并拉取恢复"),
        cancelText: t("取消"),
        danger: preview.conflict,
      });
      if (!confirmed) return;

      const pullRes = await invoke<CloudSyncPullResponse>("cloud_sync_request", {
        action: "pull",
        payload: { passphrase, scope: draft.scope, config: draft, previewSha256: preview.remoteSha256 },
      });
      applyServerState(pullRes);
      setIncoming(pullRes.result.resources ?? []);
      announceBackendSettingsChanged({
        replace: pullRes.result.restoredItems.includes("settings.json"),
        promptPresetsChanged: pullRes.result.restoredItems.includes("prompt-presets.json"),
      });
      void invoke("refresh_tray_mode").catch(() => undefined);
      void refreshGateway().catch(() => undefined);

      const items = pullRes.result.restoredItems.join("、") || t("无变更");
      report(
        "ok",
        tf("已从云端恢复（{0}）。恢复前备份已保存至：{1}", [items, pullRes.result.backupDir]),
      );
    } catch (error) {
      report("error", tf("从云端拉取失败：{0}", [formatError(error)]));
    } finally {
      setBusy(null);
    }
  }, [applyServerState, draft, passphrase, report]);

  const backendOptions: AppSelectOption<CloudSyncBackendKind>[] = [
    {
      value: "webDav",
      label: t("WebDAV"),
      hint: t("坚果云、Nextcloud、OwnCloud 等标准 WebDAV 服务"),
    },
    {
      value: "s3",
      label: t("S3 兼容存储 (AWS / R2 / MinIO / OSS)"),
      hint: t("AWS S3、Cloudflare R2、MinIO、阿里云 OSS S3 兼容接口"),
    },
  ];

  const isDisabled = busy !== null;
  const choices = picker ? localResourceChoices(picker === "skills" ? skills : [], picker === "chats" ? chats : [], query, outgoing, limit + 1) : [];
  const hasSynced = Boolean(draft.lastPushAtMs || draft.lastPullAtMs);
  const shortSha = draft.lastRemoteSha256 ? draft.lastRemoteSha256.slice(0, 8) : null;

  return (
    <div className="cloud-sync-panel">
      <CxSection
        aside={
          hasSynced ? (
            <CxBadge tone="ok" title={draft.lastRemoteSha256 ?? undefined}>
              {shortSha ? tf("已同步 · {0}", [shortSha]) : t("已同步")}
            </CxBadge>
          ) : (
            <CxBadge>{t("未同步")}</CxBadge>
          )
        }
        title={t("加密云同步")}
      >
        <CxCard>
          <p className="cloud-sync-caption">{t("手动上传加密快照，不会自动同步。恢复前会显示覆盖范围并备份本机配置。")}</p>
          <div className="cloud-sync-status">
            <div className="cloud-sync-status-item">
              <span>{t("最近上传")}</span>
              <strong>{formatTimestamp(draft.lastPushAtMs)}</strong>
            </div>
            <div className="cloud-sync-status-item">
              <span>{t("最近拉取")}</span>
              <strong>{formatTimestamp(draft.lastPullAtMs)}</strong>
            </div>
            <div className="cloud-sync-status-item">
              <span>{t("最近远端设备")}</span>
              <strong>{draft.lastRemoteDevice || "—"}</strong>
            </div>
            <div className="cloud-sync-status-item">
              <span>{t("本机设备")}</span>
              <strong>{draft.deviceName || "—"}</strong>
            </div>
          </div>
          <details className="cx-set-disclosure" open={!hasSynced || undefined}>
            <summary>{t("存储连接")}<span className="cx-set-summary-hint">{draft.backend === "s3" ? "S3" : "WebDAV"}</span></summary>
            <CxRow
              detail={t("选择用于存放端到端加密快照的云端存储后端。")}
              title={t("存储后端")}
            >
              <AppSelect
                ariaLabel={t("云同步存储后端")}
                className="cloud-sync-select"
                disabled={isDisabled}
                onChange={(backend) => setDraft((current) => ({ ...current, backend }))}
                options={backendOptions}
                size="sm"
                value={draft.backend}
              />
            </CxRow>

            {draft.backend === "webDav" ? (
              <div className="cloud-sync-fields">
                <label className="cloud-sync-field is-full">
                  <span>{t("服务器地址")}</span>
                  <Input
                    aria-label={t("WebDAV 服务器地址")}
                    disabled={isDisabled}
                    onChange={(event) => updateWebdav("url", event.currentTarget.value)}
                    placeholder="https://dav.example.com/dav/"
                    spellCheck={false}
                    value={draft.webdav.url}
                  />
                </label>
                <label className="cloud-sync-field">
                  <span>{t("用户名")}</span>
                  <Input
                    aria-label={t("WebDAV 用户名")}
                    autoComplete="username"
                    disabled={isDisabled}
                    onChange={(event) => updateWebdav("username", event.currentTarget.value)}
                    placeholder={t("账号或邮箱")}
                    spellCheck={false}
                    value={draft.webdav.username}
                  />
                </label>
                <label className="cloud-sync-field">
                  <span>{t("密码")}</span>
                  <Input
                    aria-label={t("WebDAV 密码")}
                    autoComplete="current-password"
                    disabled={isDisabled}
                    onChange={(event) => updateWebdav("password", event.currentTarget.value)}
                    placeholder={hasWebdavPassword ? t("已保存，保持占位不改动") : t("应用专用密码或访问密码")}
                    type="password"
                    value={draft.webdav.password}
                  />
                </label>
                <label className="cloud-sync-field is-full">
                  <span>{t("远端文件路径")}</span>
                  <Input
                    aria-label={t("WebDAV 远端文件路径")}
                    disabled={isDisabled}
                    onChange={(event) => updateWebdav("remotePath", event.currentTarget.value)}
                    placeholder={DEFAULT_WEBDAV_REMOTE_PATH}
                    spellCheck={false}
                    value={draft.webdav.remotePath}
                  />
                </label>
              </div>
            ) : (
              <>
                <div className="cloud-sync-fields">
                  <label className="cloud-sync-field is-full">
                    <span>{t("Endpoint")}</span>
                    <Input
                      aria-label={t("S3 Endpoint")}
                      disabled={isDisabled}
                      onChange={(event) => updateS3("endpoint", event.currentTarget.value)}
                      placeholder="https://<account>.r2.cloudflarestorage.com"
                      spellCheck={false}
                      value={draft.s3.endpoint}
                    />
                  </label>
                  <label className="cloud-sync-field">
                    <span>{t("Region")}</span>
                    <Input
                      aria-label={t("S3 Region")}
                      disabled={isDisabled}
                      onChange={(event) => updateS3("region", event.currentTarget.value)}
                      placeholder={DEFAULT_S3_REGION}
                      spellCheck={false}
                      value={draft.s3.region}
                    />
                  </label>
                  <label className="cloud-sync-field">
                    <span>{t("Bucket")}</span>
                    <Input
                      aria-label={t("S3 Bucket")}
                      disabled={isDisabled}
                      onChange={(event) => updateS3("bucket", event.currentTarget.value)}
                      placeholder="my-codex-sync"
                      spellCheck={false}
                      value={draft.s3.bucket}
                    />
                  </label>
                  <label className="cloud-sync-field is-full">
                    <span>{t("Path Prefix")}</span>
                    <Input
                      aria-label={t("S3 Path Prefix")}
                      disabled={isDisabled}
                      onChange={(event) => updateS3("prefix", event.currentTarget.value)}
                      placeholder={DEFAULT_S3_PREFIX}
                      spellCheck={false}
                      value={draft.s3.prefix}
                    />
                  </label>
                  <label className="cloud-sync-field">
                    <span>{t("Access Key ID")}</span>
                    <Input
                      aria-label={t("S3 Access Key ID")}
                      disabled={isDisabled}
                      onChange={(event) => updateS3("accessKeyId", event.currentTarget.value)}
                      placeholder="AKIA..."
                      spellCheck={false}
                      value={draft.s3.accessKeyId}
                    />
                  </label>
                  <label className="cloud-sync-field">
                    <span>{t("Secret Access Key")}</span>
                    <Input
                      aria-label={t("S3 Secret Access Key")}
                      disabled={isDisabled}
                      onChange={(event) => updateS3("secretAccessKey", event.currentTarget.value)}
                      placeholder={hasS3Secret ? t("已保存，保持占位不改动") : t("粘贴 Secret Access Key")}
                      type="password"
                      value={draft.s3.secretAccessKey}
                    />
                  </label>
                </div>
                <CxRow
                  detail={t("MinIO、Cloudflare R2、自建 S3 兼容服务建议开启。")}
                  title={t("Path-Style 寻址")}
                >
                  <Switch
                    disabled={isDisabled}
                    label={t("Path-Style 寻址")}
                    on={draft.s3.forcePathStyle}
                    onToggle={() => updateS3("forcePathStyle", !draft.s3.forcePathStyle)}
                  />
                </CxRow>
              </>
            )}
            <div className="cloud-sync-actions">
              <div className="cloud-sync-actions-group">
                <button className="cx-secondary" disabled={isDisabled} onClick={() => void testConnection()} type="button">
                  {busy === "test" ? <Loader2 aria-hidden="true" className="animate-spin" /> : <Plug aria-hidden="true" />}
                  {t("测试连接")}
                </button>
              </div>
            </div>
          </details>
          <details className="cx-set-disclosure">
            <summary>
              {t("同步范围")}
              <span className="cx-set-summary-hint">{[
                draft.scope.includeSettings && t("设置"), draft.scope.includeGateway && t("本地服务"),
                draft.scope.includeRelaySidecars && t("供应商代理"), draft.scope.includePromptPresets && t("提示词"),
              ].filter(Boolean).join(" · ") || t("未选择配置")}</span>
            </summary>
            <CxRow
              detail={t("含供应商与 Codex 配置")}
              title="settings.json"
            >
              <Switch
                disabled={isDisabled}
                label={t("同步 settings.json")}
                on={draft.scope.includeSettings}
                onToggle={() => updateScope("includeSettings", !draft.scope.includeSettings)}
              />
            </CxRow>
            <CxRow
              detail={t("本地服务共享供应商与模型组")}
              title="gateway.json"
            >
              <Switch
                disabled={isDisabled}
                label={t("同步 gateway.json")}
                on={draft.scope.includeGateway}
                onToggle={() => updateScope("includeGateway", !draft.scope.includeGateway)}
              />
            </CxRow>
            <CxRow
              detail={t("同步 relay-proxies.json 与 relay-features.json")}
              title={t("供应商代理与特性侧边配置")}
            >
              <Switch
                disabled={isDisabled}
                label={t("同步供应商代理与特性侧边配置")}
                on={draft.scope.includeRelaySidecars}
                onToggle={() => updateScope("includeRelaySidecars", !draft.scope.includeRelaySidecars)}
              />
            </CxRow>
            <CxRow
              detail={t("同步 prompt-presets.json 中的常用提示词")}
              title={t("全局提示词预设")}
            >
              <Switch
                disabled={isDisabled}
                label={t("同步全局提示词预设")}
                on={draft.scope.includePromptPresets}
                onToggle={() => updateScope("includePromptPresets", !draft.scope.includePromptPresets)}
              />
            </CxRow>
            <CxRow
              detail={t("保留本机 Codex 应用路径、数据库路径与启动参数，避免跨设备覆盖。")}
              title={t("拉取时保留本机应用路径")}
            >
              <Switch
                disabled={isDisabled}
                label={t("拉取时保留本机应用路径")}
                on={draft.scope.preserveLocalPaths}
                onToggle={() => updateScope("preserveLocalPaths", !draft.scope.preserveLocalPaths)}
              />
            </CxRow>
          </details>
          <details className="cx-set-disclosure">
            <summary>{t("资源与会话链接")}<span className="cx-set-summary-hint">{tf("待上传 {0} 项 · 已拉取 {1} 项", [outgoing.length, incoming.length])}</span></summary>
            <CxRow className="cloud-sync-resources" title={t("资源与会话链接")} detail={t("可粘贴 Skill、无凭据的 MCP 导入链接或 ChatGPT 会话地址。仅传输来源链接与会话 ID，不上传本地脚本和聊天正文。")}>
              <Input type="password" autoComplete="off" aria-label={t("资源分享链接")} placeholder="codexplusplus://… / https://chatgpt.com/c/…" disabled={isDisabled} value={resourceLink} onChange={event => setResourceLink(event.currentTarget.value)} />
              <button type="button" className="cx-secondary" disabled={isDisabled || !resourceLink.trim()} onClick={() => void handleResource(resourceLink.trim(), false)}>{t("添加")}</button>
            </CxRow>
            <CxRow className="cloud-sync-resources" title={t("从本机选择")} detail={t("只列出来源明确的已安装仓库 Skill 和会话管理中的临时索引。添加后还需手动上传。")}>
              <button type="button" className="cx-secondary" disabled={isDisabled} aria-expanded={picker === "skills"} onClick={() => void pickLocal("skills")}>{t("选择 Skill")}</button>
              <button type="button" className="cx-secondary" disabled={isDisabled} aria-expanded={picker === "chats"} onClick={() => void pickLocal("chats")}>{t("选择会话 ID")}</button>
            </CxRow>
            {picker && <>
              <CxRow className="cloud-sync-resources" title={picker === "skills" ? t("仓库 Skill") : t("临时会话索引")}>
                <Input aria-label={t("筛选本机资源")} autoComplete="off" disabled={isDisabled} placeholder={picker === "skills" ? t("搜索仓库或 Skill") : t("按标题或 ID 搜索")} value={query} onChange={event => { setQuery(event.currentTarget.value); setLimit(12); }} />
                <button type="button" className="cx-secondary" disabled={isDisabled} onClick={() => setPicker(null)}>{t("收起")}</button>
              </CxRow>
              {!choices.length && <div className="cloud-sync-subhead">{t("没有可添加的匹配项")}</div>}
              {choices.slice(0, limit).map(item => <CxRow key={item.link} title={item.label}>
                <button type="button" className="cx-secondary" disabled={isDisabled} onClick={() => void handleResource(item.link, false)}>{t("添加")}</button>
              </CxRow>)}
              {choices.length > limit && <div className="cloud-sync-actions"><button type="button" className="cx-secondary" disabled={isDisabled} onClick={() => setLimit(value => value + 12)}>{t("显示更多")}</button></div>}
            </>}
            {outgoing.map((item, index) => <CxRow key={`send-${index}`} title={item.label} detail={t("随快照加密上传")}>
              <button type="button" className="cx-secondary" disabled={isDisabled} onClick={() => setOutgoing(items => items.filter(entry => entry !== item))}>{t("移除")}</button>
            </CxRow>)}
            <CxRow className="cloud-sync-resources" title={t("云端资源")} detail={t("单独读取链接，不覆盖本机配置。Skill 和 MCP 需预览并确认导入。")}>
              <button type="button" className="cx-secondary" disabled={isDisabled} onClick={() => void pull(true)}>{t("仅拉取资源")}</button>
            </CxRow>
            {incoming.map((item, index) => <CxRow key={`receive-${index}`} title={item.label} detail={t("来自云端快照，仅保留到离开此页")}>
              <button type="button" className="cx-secondary" disabled={isDisabled || outgoing.some(entry => entry.link === item.link)} onClick={() => void handleResource(item.link, false)}>{t("加入本次上传")}</button>
              <button type="button" className="cx-secondary" disabled={isDisabled} onClick={() => void handleResource(item.link, true)}>{chatIdFromLink(item.link) ? t("加入会话索引") : t("预览导入")}</button>
            </CxRow>)}
          </details>
          <div className="cloud-sync-passphrase-box">
            <label className="cloud-sync-field is-full">
              <span>{t("同步加密口令（仅当前会话有效，不落盘）")}</span>
              <div className="cloud-sync-password-wrap">
                <Input
                  aria-label={t("同步加密口令")}
                  autoComplete="off"
                  disabled={isDisabled}
                  onChange={(event) => setPassphrase(event.currentTarget.value)}
                  placeholder={t("输入用于加解密云端快照的口令")}
                  type={showPassphrase ? "text" : "password"}
                  value={passphrase}
                />
                <button
                  aria-label={showPassphrase ? t("隐藏口令") : t("显示口令")}
                  className="cloud-sync-eye"
                  disabled={isDisabled}
                  onClick={() => setShowPassphrase((visible) => !visible)}
                  type="button"
                >
                  {showPassphrase ? <EyeOff aria-hidden="true" /> : <Eye aria-hidden="true" />}
                </button>
              </div>
            </label>
            <div className="cloud-sync-security-note">
              <ShieldCheck aria-hidden="true" />
              <span>{t("本地 AES-256-GCM 端到端加密后上传，云端看不到任何 API Key；忘记口令无法解密")}</span>
            </div>
          </div>

          <div className="cloud-sync-actions">
            <div className="cloud-sync-actions-group">
              <button className="cx-secondary" disabled={isDisabled} onClick={() => void save()} type="button">
                  {busy === "save" ? <Loader2 aria-hidden="true" className="animate-spin" /> : <Save aria-hidden="true" />}
                  {t("保存配置")}
                </button>
            </div>
            <div className="cloud-sync-actions-group">
              <button className="cx-secondary" disabled={isDisabled} onClick={() => void pull()} type="button">
                {busy === "pull" ? <Loader2 aria-hidden="true" className="animate-spin" /> : <Download aria-hidden="true" />}
                {t("从云端拉取")}
              </button>
              <button className="cx-primary" disabled={isDisabled} onClick={() => void push()} type="button">
                {busy === "push" ? <Loader2 aria-hidden="true" className="animate-spin" /> : <Upload aria-hidden="true" />}
                {t("加密上传到云端")}
              </button>
            </div>
          </div>
        </CxCard>

        {notice ? (
          <div
            aria-live={notice.tone === "error" ? "assertive" : "polite"}
            className={`cloud-sync-notice is-${notice.tone}`}
            role="status"
          >
            {notice.text}
          </div>
        ) : null}
      </CxSection>
    </div>
  );
}
