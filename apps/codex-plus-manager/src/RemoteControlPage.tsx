/** 远程控制：在浏览器 / 手机里查看与操控 Codex 桌面里的会话（发消息、插话、停止、审批、回答提问、改模型与权限）。 */
import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { AlertTriangle, Check, Copy, ExternalLink, KeyRound, QrCode, Smartphone, Trash2, X } from "lucide-react";
import { AppSelect } from "./AppSelect";
import { ChatRobotSettings } from "./ChatRobotSettings";
import { appConfirm } from "./app-dialog";
import { Switch } from "./gateway-ui";
import { CxBadge, CxBanner, CxCard, CxRow, CxSection } from "./cx-layout";
import { t, tf } from "./i18n";
import { errorText } from "./lib/utils";
import { keepIfSame, usePolling } from "./use-polling";
import { isWindowVisible } from "./window-visibility";

export type DeviceRole = "view" | "message" | "full";

export type RemoteDevice = {
  id: string;
  name: string;
  role: DeviceRole;
  createdAt: number;
  lastSeenAt?: number | null;
  lastAddress?: string | null;
};

export type TunnelMode = "quick" | "named" | "opentunnel";

export type RemoteTunnelStatus = {
  enabled: boolean;
  mode: TunnelMode;
  hasToken: boolean;
  configuredUrl: string;
  keepAwake: boolean;
  keepAwakeActive: boolean;
  phase: "off" | "downloading" | "starting" | "online" | "error";
  online: boolean;
  publicUrl?: string | null;
  localUrl?: string | null;
  error?: string | null;
};

export type RemoteControlStatus = {
  enabled: boolean;
  weixinFocusEnabled: boolean;
  running: boolean;
  port: number;
  url?: string | null;
  error?: string | null;
  internet?: { enabled: boolean; online: boolean };
  tunnel?: RemoteTunnelStatus;
  lan?: {
    enabled: boolean;
    running: boolean;
    port: number;
    addresses: { address: string; kind: "lan" | "tailscale"; url: string }[];
    fingerprint?: string | null;
    error?: string | null;
  };
  pairing?: {
    code: string;
    role: DeviceRole;
    expiresAt: number;
    links: { address: string; kind: "lan" | "tailscale" | "cloudflare" | "opentunnel"; url: string; qrSvg?: string | null }[];
  } | null;
  devices?: RemoteDevice[];
};

export type RemoteControlAction =
  | "status"
  | "enable"
  | "disable"
  | "setWeixinFocus"
  | "resetToken"
  | "enableLan"
  | "disableLan"
  | "enableInternet"
  | "disableInternet"
  | "enableTunnel"
  | "disableTunnel"
  | "configureTunnel"
  | "startPairing"
  | "cancelPairing"
  | "setDeviceRole"
  | "revokeDevice";

export function remoteControlRequest(action: RemoteControlAction, args?: Record<string, string | boolean>) {
  return invoke<RemoteControlStatus>("remote_control_request", { action, args });
}

const roleLabels: Record<DeviceRole, () => string> = {
  view: () => t("只能查看"),
  message: () => t("可发消息"),
  full: () => t("完全控制"),
};

const roleHints: Record<DeviceRole, () => string> = {
  view: () => t("仅可查看会话和输出，不能发送消息。"),
  message: () => t("可查看、新建会话、发消息和停止任务，不能审批命令。"),
  full: () => t("还可审批命令、回答提问、更改模型和权限。请仅授予可信设备。"),
};

function RoleSelect({ value, disabled, onChange }: { value: DeviceRole; disabled?: boolean; onChange: (role: DeviceRole) => void }) {
  return (
    <AppSelect<DeviceRole>
      size="sm"
      menuWidth={240}
      value={value}
      disabled={disabled}
      ariaLabel={t("权限")}
      options={(Object.keys(roleLabels) as DeviceRole[]).map((role) => ({ value: role, label: roleLabels[role](), hint: roleHints[role]() }))}
      onChange={onChange}
    />
  );
}

function relativeTime(seconds?: number | null) {
  if (!seconds) return t("从未");
  const diff = Date.now() / 1000 - seconds;
  if (diff < 90) return t("刚刚");
  if (diff < 3600) return tf("{0} 分钟前", [Math.floor(diff / 60)]);
  if (diff < 86400) return tf("{0} 小时前", [Math.floor(diff / 3600)]);
  return new Date(seconds * 1000).toLocaleDateString();
}

type SessionBackend = "desktop" | "follower" | "background";

export function RemoteControlPage({ running, pending, onConnect }: {
  running: boolean; pending: boolean; onConnect: () => Promise<boolean>;
}) {
  const [backend, setBackend] = useState<SessionBackend | null>(null);
  const checkBackend = async () => {
    const result = await invoke<SessionBackend | null>("remote_control_request", { action: "sessionBackend" });
    setBackend(result);
  };
  const connect = async () => {
    if (running && !await appConfirm(t("重启会中断正在运行的桌面任务。请先保存工作，再重新连接。"), {
      title: t("重启并连接 Codex？"), confirmText: t("重启并连接"), danger: true,
    })) return;
    setBackend(null);
    if (await onConnect()) await checkBackend();
  };
  const [status, setStatus] = useState<RemoteControlStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const [pairRole, setPairRole] = useState<DeviceRole>("message");
  const [now, setNow] = useState(() => Date.now() / 1000);
  const [notice, setNotice] = useState<string | null>(null);
  const [pairingExpired, setPairingExpired] = useState(false);
  const [tunnelUrlInput, setTunnelUrlInput] = useState("");
  const [tunnelTokenInput, setTunnelTokenInput] = useState("");
  const tunnelUrlSyncedRef = useRef(false);
  const deviceCount = useRef<number | null>(null);
  const hadPairingRef = useRef(false);
  const statusRequest = useRef(0);
  const actionPending = useRef(false);
  const refreshAfterAction = useRef(false);

  const refreshStatus = useCallback(async () => {
    if (actionPending.current) {
      refreshAfterAction.current = true;
      return;
    }
    const request = ++statusRequest.current;
    const next = await remoteControlRequest("status");
    if (request === statusRequest.current) setStatus((current) => keepIfSame(current, next));
  }, []);

  const run = useCallback(async (action: RemoteControlAction, args?: Record<string, string | boolean>) => {
    if (actionPending.current) return;
    actionPending.current = true;
    // 已发出的轮询可能晚于本次操作完成，发起操作时就让旧快照失效。
    statusRequest.current += 1;
    setBusy(true);
    setError(null);
    try {
      setStatus(await remoteControlRequest(action, args));
    } catch (reason) {
      setError(errorText(reason));
      try {
        setStatus(await remoteControlRequest("status"));
      } catch {}
    } finally {
      actionPending.current = false;
      setBusy(false);
      if (refreshAfterAction.current) {
        refreshAfterAction.current = false;
        void refreshStatus().catch(() => {});
      }
    }
  }, [refreshStatus]);

  useEffect(() => {
    void run("status");
    const refreshVisible = () => {
      if (isWindowVisible()) void refreshStatus().catch(() => {});
    };
    const listener = listen("codex-plus-remote-control-changed", refreshVisible, { target: "main" }).catch(() => null);
    window.addEventListener("focus", refreshVisible);
    return () => {
      window.removeEventListener("focus", refreshVisible);
      void listener.then((unlisten) => unlisten?.());
    };
  }, [run, refreshStatus]);

  // 其他窗口也能开关服务，已上线的快速隧道重连后会换地址。可见时持续低频核对，
  // 配对或连接期间加快刷新；usePolling 在窗口恢复可见时立即补读。
  usePolling(checkBackend, 10000, { enabled: !!status?.running && !pending });
  const pairing = status?.pairing ?? null;
  const tunnel = status?.tunnel;
  const openTunnel = tunnel?.mode === "opentunnel";
  const tunnelProvider = openTunnel ? "OpenTunnel" : "Cloudflare";
  const connecting = status?.running && (
    (status.internet?.enabled && !status.internet.online) || (tunnel?.enabled && !tunnel.online)
  );
  usePolling(refreshStatus, pairing || connecting ? 2000 : 10000, { enabled: !busy, immediate: false });
  usePolling(() => setNow(Date.now() / 1000), 1000, { enabled: Boolean(pairing) });

  useEffect(() => {
    if (tunnel && !tunnelUrlSyncedRef.current) {
      tunnelUrlSyncedRef.current = true;
      setTunnelUrlInput(tunnel.configuredUrl || "");
    }
  }, [tunnel]);

  const devices = status?.devices ?? [];
  useEffect(() => {
    if (deviceCount.current != null && devices.length > deviceCount.current) {
      setPairingExpired(false);
      setNotice(tf("已配对：{0}", [devices[devices.length - 1]?.name ?? ""]));
      setTimeout(() => setNotice(null), 4000);
    }
    deviceCount.current = devices.length;
  }, [devices.length]);

  useEffect(() => {
    if (pairing) {
      hadPairingRef.current = true;
      setPairingExpired(pairing.expiresAt <= now);
    } else if (hadPairingRef.current) {
      hadPairingRef.current = false;
    }
  }, [pairing, now]);

  const url = status?.url ?? null;
  const lan = status?.lan;
  const copyValue = async (key: string, text: string) => {
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
    } catch (reason) {
      setError(tf("复制失败：{0}", [errorText(reason)]));
      return;
    }
    setError(null);
    setCopiedKey(key);
    setTimeout(() => setCopiedKey((current) => (current === key ? null : current)), 1500);
  };
  const openInBrowser = async () => {
    if (!url) return;
    try {
      await invoke("open_external_url", { url });
    } catch (reason) {
      setError(errorText(reason));
    }
  };
  // 轮换本机链接的令牌不撤销设备配对。
  const resetToken = async () => {
    const confirmed = await appConfirm(t("本机旧链接会立即失效，已配对设备无需重新配对。"), {
      title: t("更换访问令牌？"),
      confirmText: t("更换"),
      danger: true,
    });
    if (confirmed) void run("resetToken");
  };
  const toggleInternet = async () => {
    const enabled = Boolean(status?.internet?.enabled);
    const confirmed = await appConfirm(enabled
      ? t("关闭后停止跨网连接并废弃本次跨网身份。再次开启需重新扫码；局域网配对不受影响。")
      : t("手机在局域网外也能访问已授权的会话。n0 提供设备发现和中继，可见设备公钥、网络地址和流量信息，不能读取加密的会话。开启后请用手机 App 重新扫码。"), {
        title: enabled ? t("关闭跨网访问？") : t("开启跨网访问？"),
        confirmText: enabled ? t("关闭") : t("启用"),
      });
    if (confirmed) void run(enabled ? "disableInternet" : "enableInternet");
  };
  const toggleTunnel = async () => {
    const enabled = Boolean(tunnel?.enabled);
    if (enabled) {
      void run("disableTunnel");
      return;
    }
    const confirmed = await appConfirm(
      openTunnel
        ? t("使用内置 OpenTunnel 创建公网 HTTPS 入口。域名会出现在公开的证书透明度日志中，任何人都能打开配对页。TLS 在本机终止，只有配对设备能访问会话。关闭后保留本机身份和地址。")
        : t("开启后将通过 Cloudflare Tunnel 创建公网 HTTPS 入口（首次启用会自动下载 cloudflared）。只有配对过的设备才能访问；流量经由 Cloudflare 转发。"),
      { title: t("开启 Web 外出连接？"), confirmText: t("启用") },
    );
    if (confirmed) void run("enableTunnel", { mode: tunnel?.mode ?? "quick" });
  };
  const saveNamedTunnel = async () => {
    const payload: Record<string, string | boolean> = {
      mode: "named",
      publicUrl: tunnelUrlInput.trim(),
    };
    if (tunnelTokenInput.trim()) payload.token = tunnelTokenInput.trim();
    await run("configureTunnel", payload);
    setTunnelTokenInput("");
  };
  const revoke = async (device: RemoteDevice) => {
    const confirmed = await appConfirm(t("移除后这台设备立刻无法访问，要再用需重新配对。"), {
      title: tf("移除设备「{0}」", [device.name]),
      confirmText: t("移除"),
      danger: true,
    });
    if (confirmed) void run("revokeDevice", { id: device.id });
  };
  const secondsLeft = pairing ? Math.max(0, Math.round(pairing.expiresAt - now)) : 0;
  const canPair = Boolean(lan?.running || tunnel?.online);
  const showDevices = () => {
    const section = document.getElementById("remote-device-pairing");
    section?.scrollIntoView({ block: "start" });
    const target = canPair ? ".remote-pair-row [role=combobox]" : "summary";
    section?.querySelector<HTMLElement>(target)?.focus({ preventScroll: true });
  };

  return (
    <div className="remote-control-page cx-page">
      {error || status?.error || lan?.error || tunnel?.error ? (
        <div role="alert"><CxBanner icon={<AlertTriangle />} title={error ?? status?.error ?? lan?.error ?? (tunnel?.error ? t(tunnel.error) : "")} tone="warn" /></div>
      ) : null}
      {notice ? <div role="status"><CxBanner icon={<Smartphone />} title={notice} tone="ok" /></div> : null}
      <CxSection title={t("访问设置")} aside={status?.enabled ? (
        <button type="button" className="cx-secondary" aria-controls="remote-device-pairing" onClick={showDevices}>{t("前往配对")}</button>
      ) : null}>
        <CxCard>
          <CxRow
            title={t("启用远程控制")}
            detail={t("在浏览器里查看 Codex 的会话、发消息、停止，处理命令审批和模型提问，切换模型、权限和计划模式。") + (status?.weixinFocusEnabled && !status.running ? ` ${t("开启远程控制会中断正在独立后台运行的微信专注轮次。")}` : "")}
            badges={status?.running ? <CxBadge tone="ok">{t("运行中")}</CxBadge> : null}
          >
            <Switch
              label={t("启用远程控制")}
              on={Boolean(status?.enabled)}
              pending={busy}
              disabled={busy || !status}
              onToggle={() => void run(status?.enabled ? "disable" : "enable")}
            />
          </CxRow>
          {status?.running && <CxRow
            title={t("会话连接")}
            detail={backend === "desktop" ? t("复用 Codex 桌面连接，远控不会切换当前窗口。")
              : backend === "follower" ? t("旧版桌面使用跟随模式，其余会话由后台执行。")
              : backend === "background" ? t("未接入桌面，当前使用后台进程。通过 Codex++ 启动后将自动重连。")
              : t("正在检测桌面连接…")}
            badges={backend && <CxBadge tone={backend === "background" ? "neutral" : "ok"}>
              {backend === "desktop" ? t("桌面原生") : backend === "follower" ? t("旧版跟随") : t("后台执行")}
            </CxBadge>}
          >
            {backend === "background" && <button className="cx-secondary" type="button" disabled={busy || pending} onClick={() => void connect()}>
              {running ? t("重启并连接") : t("启动 Codex")}
            </button>}
          </CxRow>}
          <CxRow
            title={t("允许微信专注操作桌面会话")}
            detail={t("远程控制关闭时，仅在此项开启后，已扫码绑定的微信用户仍可进入桌面会话、发消息和处理审批。不会开启网页访问。")}
          >
            <Switch
              label={t("允许微信专注操作桌面会话")}
              on={Boolean(status?.weixinFocusEnabled)}
              pending={busy}
              disabled={busy || !status}
              onToggle={() => void run("setWeixinFocus", { enabled: !status?.weixinFocusEnabled })}
            />
          </CxRow>
          {url ? (
            <CxRow
              title={t("本机访问链接")}
              detail={<><code className="remote-control-url">{url.replace(/#token=.*/, "#token=…")}</code>
                <span className="remote-local-only">{t("仅供这台电脑使用。链接含访问令牌，请勿分享。")}</span></>}
              tooltip={t("链接里带着访问令牌，拿到链接就能操控 Codex，不要发给别人。")}
            >
              <button className="cx-secondary" type="button" onClick={() => void copyValue("local", url)}>
                {copiedKey === "local" ? <Check size={14} /> : <Copy size={14} />}{copiedKey === "local" ? t("已复制") : t("复制")}
              </button>
              <button className="cx-secondary" type="button" onClick={() => void openInBrowser()}>
                <ExternalLink size={14} />{t("在浏览器打开")}
              </button>
            </CxRow>
          ) : null}
          {status?.enabled ? (
            <CxRow
              title={t("更换本机令牌")}
              detail={t("本机旧链接会立即失效，已配对设备无需重新配对。")}
            >
              <button className="cx-secondary" type="button" disabled={busy} onClick={() => void resetToken()}>
                <KeyRound size={14} />{t("更换")}
              </button>
            </CxRow>
          ) : null}
        </CxCard>
      </CxSection>
      {status?.enabled ? (
        <CxSection id="remote-device-pairing" title={t("设备配对")}>
          <CxCard>
            <details className="cx-set-disclosure cx-set-disclosure-first" open={lan?.enabled || undefined}>
              <summary>
                {t("同一网络")}
                <span className="cx-set-summary-hint">{t("Wi-Fi 或 Tailscale")}</span>
                {lan?.running && <CxBadge tone="ok">{t("运行中")}</CxBadge>}
              </summary>
              <CxRow
                title={t("允许局域网访问")}
                detail={t("同一 Wi-Fi 或同一 Tailscale 网络里的设备经 HTTPS 访问，只有配对过的设备能用。")}
                badges={lan?.running ? <CxBadge tone="ok">{tf("端口 {0}", [lan.port])}</CxBadge> : null}
              >
                <Switch
                  label={t("允许局域网访问")}
                  on={Boolean(lan?.enabled)}
                  pending={busy}
                  disabled={busy}
                  onToggle={() => void run(lan?.enabled ? "disableLan" : "enableLan")}
                />
              </CxRow>
              {lan?.running ? (
                <>
                  <CxRow
                    title={t("访问地址")}
                    detail={
                      lan.addresses.length ? (
                        <span className="remote-control-addresses" style={{ whiteSpace: "normal" }}>
                          {lan.addresses.map((address) => (
                            <span key={address.url} style={{ display: "inline-flex", alignItems: "center", gap: 6, flexWrap: "wrap" }}>
                              <code>{address.url}</code>
                              <CxBadge tone={address.kind === "tailscale" ? "ok" : "neutral"}>{address.kind === "tailscale" ? "Tailscale" : t("局域网")}</CxBadge>
                              <button
                                aria-label={tf("复制地址 {0}", [address.url])}
                                className="cx-secondary"
                                onClick={() => void copyValue(`addr:${address.url}`, address.url)}
                                style={{ minHeight: 24, padding: "1px 7px", fontSize: 11 }}
                                type="button"
                              >
                                {copiedKey === `addr:${address.url}` ? <Check size={12} /> : <Copy size={12} />}
                                {copiedKey === `addr:${address.url}` ? t("已复制") : t("复制")}
                              </button>
                            </span>
                          ))}
                        </span>
                      ) : t("没有找到可用的网络地址，检查一下是否连着 Wi-Fi。")
                    }
                  />
                  {lan.fingerprint ? (
                    <CxRow
                      title={t("证书指纹")}
                      detail={<code className="remote-control-fingerprint" style={{ whiteSpace: "normal", overflowWrap: "anywhere", wordBreak: "break-all" }}>{lan.fingerprint}</code>}
                      tooltip={t("证书是这台电脑自己签的，手机第一次打开会提示不受信任。可以在浏览器的证书详情里核对这串指纹，一致再继续访问。")}
                    >
                      <button className="cx-secondary" type="button" onClick={() => void copyValue("fingerprint", lan.fingerprint ?? "")}>
                        {copiedKey === "fingerprint" ? <Check size={14} /> : <Copy size={14} />}{copiedKey === "fingerprint" ? t("已复制") : t("复制")}
                      </button>
                    </CxRow>
                  ) : null}
                </>
              ) : lan?.enabled && !busy ? (
                <CxRow title={t("访问地址")} detail={t("局域网监听未启动，请关闭后重新开启。")} />
              ) : null}
            </details>
            <details className="cx-set-disclosure">
              <summary>
                {t("手机 App 跨网")}
                <span className="cx-set-summary-hint">{lan?.running ? t("点对点直连或加密中继") : t("请先开启局域网访问")}</span>
                {status.internet?.enabled && <CxBadge tone={status.internet.online ? "ok" : "warn"}>{status.internet.online ? t("中继已连接") : t("等待中继连接")}</CxBadge>}
              </summary>
              <CxRow
                title={t("手机跨网访问")}
                detail={t("手机 App 优先走局域网，外出时自动尝试点对点直连，直连不通则使用加密中继。关闭局域网访问会同时关闭此项。")}
                badges={status.internet?.enabled ? <CxBadge tone={status.internet.online ? "ok" : "neutral"}>{status.internet.online ? t("中继已连接") : t("等待中继连接")}</CxBadge> : null}
              >
                <Switch label={t("手机跨网访问")} on={Boolean(status.internet?.enabled)} disabled={busy || !lan?.running} pending={busy} onToggle={() => void toggleInternet()} />
              </CxRow>
            </details>
            <details className="cx-set-disclosure" open={tunnel?.enabled || undefined}>
              <summary>
                {t("浏览器跨网")}
                <span className="cx-set-summary-hint">{openTunnel ? "OpenTunnel" : "Cloudflare Tunnel"}</span>
                {tunnel?.enabled && <CxBadge tone={tunnel.online ? "ok" : "warn"}>{tunnel.online ? t("公网已就绪") : t("未连接")}</CxBadge>}
              </summary>
              <CxRow
                title={t("开启公网隧道")}
                detail={openTunnel
                  ? t("内置官方 Rust 客户端，无需下载外部程序。切换隧道服务后需要重新开启。")
                  : t("经 Cloudflare Tunnel 提供公网 HTTPS 入口，手机浏览器切流量也能直接打开、免自签名证书警告。仅允许已配对设备访问。")}
                badges={
                  tunnel?.enabled ? (
                    <CxBadge tone={tunnel.online ? "ok" : tunnel.phase === "error" ? "warn" : "neutral"}>
                      {tunnel.online
                        ? t("公网已就绪")
                        : tunnel.phase === "downloading"
                          ? t("正在下载组件…")
                          : tunnel.phase === "error"
                            ? t("连接异常")
                            : t("正在连接…")}
                    </CxBadge>
                  ) : null
                }
              >
                <Switch
                  label={t("开启公网隧道")}
                  on={Boolean(tunnel?.enabled)}
                  disabled={busy}
                  pending={busy}
                  onToggle={() => void toggleTunnel()}
                />
              </CxRow>
              <CxRow
                title={t("连接方式")}
                detail={openTunnel
                  ? t("使用本机隧道身份，重启后复用同一域名")
                  : tunnel?.mode === "named"
                    ? t("使用自己的 Cloudflare 隧道 Token，重启地址不变")
                    : t("无需账号或域名，每次重连会更换临时地址")}
              >
                <AppSelect<TunnelMode>
                  size="sm"
                  menuWidth={260}
                  value={tunnel?.mode ?? "quick"}
                  disabled={busy}
                  ariaLabel={t("连接方式")}
                  options={[
                    { value: "quick", label: t("快速连接（临时域名）"), hint: t("无需账号或域名，每次重连会更换临时地址") },
                    { value: "named", label: t("固定域名（自备隧道）"), hint: t("使用自己的 Cloudflare 隧道 Token，重启地址不变") },
                    { value: "opentunnel", label: t("OpenTunnel（实验性）"), hint: t("使用本机隧道身份，重启后复用同一域名") },
                  ]}
                  onChange={(mode) => {
                    const changeProvider = (mode === "opentunnel") !== openTunnel;
                    const disable = changeProvider || (mode === "named" && !tunnel?.hasToken);
                    void run("configureTunnel", { mode, ...(disable ? { enabled: false } : {}) });
                  }}
                />
              </CxRow>
              {tunnel?.mode === "named" ? (
                <CxRow
                  title={t("固定域名地址")}
                  detail={
                    <div style={{ display: "flex", flexDirection: "column", gap: 6, marginTop: 4 }}>
                      <span style={{ whiteSpace: "normal" }}>
                        {tf("填写在 Cloudflare 隧道中绑定的 HTTPS 域名；Service URL 指向 {0}。", [tunnel.localUrl || "http://127.0.0.1:57362"])}
                      </span>
                      <div style={{ display: "flex", gap: 8, flexWrap: "wrap", alignItems: "center" }}>
                        <input
                          className="mg-input"
                          type="text"
                          value={tunnelUrlInput}
                          disabled={busy}
                          onChange={(event) => setTunnelUrlInput(event.target.value)}
                          placeholder="https://codex.example.com"
                          style={{ minWidth: 210, flex: "1 1 210px" }}
                        />
                        <input
                          className="mg-input"
                          type="password"
                          value={tunnelTokenInput}
                          disabled={busy}
                          onChange={(event) => setTunnelTokenInput(event.target.value)}
                          placeholder={tunnel.hasToken ? t("已保存，留空保留") : t("粘贴 Cloudflare Tunnel Token 或安装命令")}
                          style={{ minWidth: 240, flex: "1 1 240px" }}
                        />
                        <button className="cx-secondary" type="button" disabled={busy} onClick={() => void saveNamedTunnel()}>
                          {t("保存配置")}
                        </button>
                      </div>
                    </div>
                  }
                />
              ) : null}
              {tunnel?.publicUrl ? (
                <CxRow
                  title={t("公网访问地址")}
                  detail={
                    <span className="remote-control-addresses" style={{ whiteSpace: "normal" }}>
                      <span style={{ display: "inline-flex", alignItems: "center", gap: 6, flexWrap: "wrap" }}>
                        <code>{tunnel.publicUrl}</code>
                        <CxBadge tone="ok">{tunnelProvider}</CxBadge>
                        <button
                          aria-label={tf("复制地址 {0}", [tunnel.publicUrl])}
                          className="cx-secondary"
                          onClick={() => void copyValue(`addr:${tunnel.publicUrl}`, tunnel.publicUrl ?? "")}
                          style={{ minHeight: 24, padding: "1px 7px", fontSize: 11 }}
                          type="button"
                        >
                          {copiedKey === `addr:${tunnel.publicUrl}` ? <Check size={12} /> : <Copy size={12} />}
                          {copiedKey === `addr:${tunnel.publicUrl}` ? t("已复制") : t("复制")}
                        </button>
                      </span>
                    </span>
                  }
                />
              ) : null}
              {tunnel?.enabled ? (
                <CxRow
                  title={t("外出时阻止电脑休眠")}
                  detail={t("隧道开启期间阻止电脑闲置休眠（不影响息屏），合盖或手动休眠仍会断开。")}
                >
                  <Switch
                    label={t("外出时阻止电脑休眠")}
                    on={Boolean(tunnel.keepAwake)}
                    disabled={busy}
                    pending={busy}
                    onToggle={() => void run("configureTunnel", { keepAwake: !tunnel.keepAwake })}
                  />
                </CxRow>
              ) : null}
            </details>
            {canPair ? (
              <>
                <CxRow
                  title={t("添加设备")}
                  className="remote-pair-row"
                  detail={<>{t("配对码 5 分钟内有效。请用手机扫码，核对设备名后确认。")}
                    <span className="remote-role-hint" aria-live="polite">{roleHints[pairRole]()}</span></>}
                >
                  <RoleSelect value={pairRole} disabled={busy} onChange={setPairRole} />
                  <button className="cx-primary remote-pair-button" type="button" disabled={busy} onClick={() => { setPairingExpired(false); void run("startPairing", { role: pairRole }); }}>
                    <QrCode size={14} />{pairing || pairingExpired ? t("重新生成") : t("生成配对码")}
                  </button>
                </CxRow>
                {pairing && secondsLeft > 0 ? (
                  <div className="remote-control-pairing">
                    <div className="remote-control-pairing-head">
                      <span>
                        {t("配对码")} <strong className="remote-control-code">{pairing.code}</strong>
                        {" · "}{roleLabels[pairing.role]()}{" · "}{`${Math.floor(secondsLeft / 60)}:${String(secondsLeft % 60).padStart(2, "0")}`}
                      </span>
                      <button className="cx-secondary" type="button" onClick={() => { setPairingExpired(false); void run("cancelPairing"); }}>
                        <X size={14} />{t("取消")}
                      </button>
                    </div>
                    <div className="remote-control-qrs">
                      {pairing.links.map((link) => (
                        <figure key={link.url}>
                          {link.qrSvg ? (
                            <div className="remote-control-qr">
                              <img
                                alt={tf("{0} 配对二维码", [link.address])}
                                src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(link.qrSvg)}`}
                              />
                            </div>
                          ) : null}
                          <figcaption>
                            {link.kind === "opentunnel" ? "OpenTunnel" : link.kind === "cloudflare" ? "Cloudflare" : link.kind === "tailscale" ? "Tailscale" : t("局域网")} · <code>{link.address}</code>
                          </figcaption>
                          <button className="cx-secondary" type="button" onClick={() => void copyValue(`pair:${link.address}`, link.url)}>
                            {copiedKey === `pair:${link.address}` ? <Check size={14} /> : <Copy size={14} />}
                            {copiedKey === `pair:${link.address}` ? t("已复制") : t("复制一次性配对链接")}
                          </button>
                        </figure>
                      ))}
                    </div>
                    <p className="remote-control-hint">
                      {t("用手机端扫码或粘贴一次性配对链接，请勿分享给他人。浏览器也可打开上面的访问地址，输入配对码。")}
                    </p>
                  </div>
                ) : pairing || pairingExpired ? (
                  <div className="remote-control-pairing" role="status">
                    <div className="remote-control-pairing-head">
                      <span>{t("配对码已过期，请重新生成。")}</span>
                      <span style={{ display: "inline-flex", gap: 6 }}>
                        <button className="cx-primary" disabled={busy} onClick={() => { setPairingExpired(false); void run("startPairing", { role: pairRole }); }} type="button">
                          <QrCode size={14} />{t("重新生成")}
                        </button>
                        <button className="cx-secondary" onClick={() => { setPairingExpired(false); if (pairing) void run("cancelPairing"); }} type="button">
                          <X size={14} />{t("关闭")}
                        </button>
                      </span>
                    </div>
                  </div>
                ) : null}
              </>
            ) : null}
          </CxCard>
        </CxSection>
      ) : null}
      {devices.length ? (
        <CxSection count={devices.length} title={t("已配对设备")}>
          <CxCard>
            {devices.map((device) => (
              <CxRow
                key={device.id}
                icon={<Smartphone size={16} />}
                title={device.name}
                detail={device.lastAddress
                  ? tf("最近活动 {0} · {1}", [relativeTime(device.lastSeenAt), device.lastAddress])
                  : tf("最近活动 {0}", [relativeTime(device.lastSeenAt)])}
              >
                <RoleSelect value={device.role} disabled={busy} onChange={(role) => void run("setDeviceRole", { id: device.id, role })} />
                <button className="cx-secondary" type="button" disabled={busy} onClick={() => void revoke(device)}>
                  <Trash2 size={14} />{t("移除")}
                </button>
              </CxRow>
            ))}
          </CxCard>
        </CxSection>
      ) : null}
      <ChatRobotSettings running={Boolean(status?.running)} lanRunning={Boolean(lan?.running)} />
      <CxSection title={t("使用说明")}>
        <CxCard>
          <CxRow
            title={t("会话在哪里运行")}
            detail={<span style={{ whiteSpace: "normal" }}>{t("远程操作在这台电脑上执行。桌面未连接时，可用的会话由后台进程处理。")}</span>}
          />
          <CxRow
            title={t("审批与提问")}
            detail={<span style={{ whiteSpace: "normal" }}>{t("命令审批、模型提问会同时出现在桌面和网页上，任一端处理即可。")}</span>}
          />
          <CxRow
            title={t("不在同一网络时")}
            detail={<span style={{ whiteSpace: "normal" }}>{t("两台设备可加入同一个 Tailscale 网络，或在 Codex++ 管理器的「远程控制」中选择手机 App 或浏览器跨网连接。")}</span>}
          />
          <CxRow
            title={t("提醒")}
            detail={<span style={{ whiteSpace: "normal" }}>{t("网页开着时，需要审批、模型提问或一轮跑完会用标题、振动和系统通知提醒。网页关掉后收不到：自签证书下浏览器不允许后台推送。")}</span>}
          />
        </CxCard>
      </CxSection>
    </div>
  );
}
