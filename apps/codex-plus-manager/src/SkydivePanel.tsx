import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  Activity,
  AlertTriangle,
  AppWindow,
  ArrowLeftRight,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Copy,
  ExternalLink,
  FolderLock,
  Globe,
  KeyRound,
  Link2,
  Loader2,
  Network,
  Radio,
  RefreshCw,
  RotateCw,
  Route,
  Server,
  ShieldCheck,
  SlidersHorizontal,
  Stethoscope,
} from "lucide-react";
import { AppSelect } from "./AppSelect";
import { appConfirm } from "./app-dialog";
import { CxBadge, CxBanner, CxCard, CxRow, CxSection } from "./cx-layout";
import { Switch } from "./gateway-ui";
import { t } from "./i18n";
import { probeSkydive } from "./skydive-probe";
import { keepIfSame, usePolling } from "./use-polling";
import "./SkydivePanel.css";

export type Protocol = "cliProxyApi" | "realtimeSd" | "codexPool" | "openDive" | "skyBridge" | "rawRoute";
type Provider = { id: string; name: string; origin: string };
type SignalActivity = { pending: number; answered: number; failed: number; lastError: string | null };
type Status = { generation: string; signalingUrl: string; provider: Provider; protocol: Protocol; activity: SignalActivity };

const STORAGE_PROVIDER_KEY = "codex-plus-skydive-provider-id";
const STORAGE_PROTOCOL_KEY = "codex-plus-skydive-protocol";

const protocols = [
  { value: "cliProxyApi", label: "CLIProxyAPI", hint: "POST /v1/skydive" },
  { value: "skyBridge", label: "SkyBridge", hint: "POST /realtime/sd · /v1/connect" },
  { value: "codexPool", label: "codex-pool", hint: "POST /realtime/sd" },
  { value: "openDive", label: "OpenDive sd-server", hint: "POST /realtime/sd" },
  { value: "rawRoute", label: "RawRoute", hint: "POST /v1/realtime/calls" },
  { value: "realtimeSd", label: "Realtime SD", hint: "POST /realtime/sd" },
] satisfies { value: Protocol; label: string; hint: string }[];

function readStorage(key: string): string {
  if (typeof window === "undefined") return "";
  try {
    return window.localStorage.getItem(key) ?? "";
  } catch {
    return "";
  }
}

function writeStorage(key: string, value: string) {
  if (typeof window === "undefined") return;
  try {
    if (value) window.localStorage.setItem(key, value);
    else window.localStorage.removeItem(key);
  } catch { /* 存储不可用时忽略 */ }
}

function readInitialProtocol(): Protocol {
  const saved = readStorage(STORAGE_PROTOCOL_KEY);
  return protocols.some(item => item.value === saved) ? (saved as Protocol) : "cliProxyApi";
}

function isBridgeLimitedProtocol(protocol: Protocol): boolean {
  return protocol === "rawRoute" || protocol === "openDive";
}

function protocolDetail(protocol: Protocol) {
  switch (protocol) {
    case "skyBridge": return t("使用兼容 SkyBridge 的服务端和专用 API Key。默认请求 /realtime/sd，也可填写以 /v1/connect 结尾的地址。");
    case "codexPool": return t("将 codex-pool 的池令牌填入供应商 API Key。地址可用站点根路径、/v1 或 /backend-api。");
    case "openDive": return t("使用自建 sd-server 的令牌。仅支持 macOS 视频会话，上下文最多 32 KiB。");
    case "cliProxyApi": return t("需部署已包含 Skydive 转发的 CLIProxyAPI 版本。");
    case "rawRoute": return t("使用 RawRoute 的 API Key，接入器会维护控制连接并释放会话。");
    case "realtimeSd": return t("适用于直接接收 Skydive JSON 的中转，保留供应商的挂载路径。");
  }
}

function splitProxyHostPort(proxyAddr: string): { host: string; port: string } {
  const trimmed = proxyAddr.trim();
  const idx = trimmed.lastIndexOf(":");
  if (idx > 0 && idx < trimmed.length - 1) {
    return { host: trimmed.slice(0, idx), port: trimmed.slice(idx + 1) };
  }
  return { host: "127.0.0.1", port: "18443" };
}

export function buildClashProxySnippet(proxyAddr: string): string {
  const { host, port } = splitProxyHostPort(proxyAddr);
  return [
    "# 1. 添加到 proxies: 列表（仅按 Skydive 进程分流，切勿用 DOMAIN,chatgpt.com 指向本机代理以免触发自环）",
    "proxies:",
    "  - name: CodexSkydive",
    "    type: socks5",
    `    server: ${host}`,
    `    port: ${port}`,
    "",
    "# 2. 添加到 rules: 最顶部（必须位于 chatgpt.com / OpenAI / MATCH 规则之前）",
    "rules:",
    "  - PROCESS-NAME,Skydive,CodexSkydive",
  ].join("\n");
}

export function buildSurgeProxySnippet(proxyAddr: string): string {
  const { host, port } = splitProxyHostPort(proxyAddr);
  return [
    "# 1. 添加到 [Proxy]（仅按 Skydive 进程分流，切勿用 DOMAIN,chatgpt.com 指向本机代理以免触发自环）",
    "[Proxy]",
    `CodexSkydive = socks5, ${host}, ${port}`,
    "",
    "# 2. 添加到 [Rule] 最顶部（必须位于 chatgpt.com / OpenAI / FINAL 规则之前）",
    "[Rule]",
    "PROCESS-NAME,Skydive,CodexSkydive",
  ].join("\n");
}

export function SkydiveProtocolRow({ protocol, disabled, onChange }: {
  protocol: Protocol;
  disabled: boolean;
  onChange: (next: Protocol) => void;
}) {
  const item = protocols.find(p => p.value === protocol);
  const limited = isBridgeLimitedProtocol(protocol);
  return <CxRow
    icon={<ArrowLeftRight />}
    title={t("中转协议")}
    badges={limited ? <CxBadge tone="warn">{t("官方桥接受限")}</CxBadge> : undefined}
    detail={<>
      <code>{item?.hint}</code>
      {" · "}
      {protocolDetail(protocol)}
    </>}>
    <AppSelect<Protocol> ariaLabel={t("中转协议")} value={protocol} options={protocols}
      disabled={disabled} onChange={onChange} />
  </CxRow>;
}

function errorCode(error: unknown) {
  return error instanceof Error ? error.message : String(error ?? "");
}

function failure(error: unknown) {
  switch (errorCode(error)) {
    case "provider_unavailable": return t("供应商已更改或不可用，请刷新后重新选择。");
    case "helper_unavailable": return t("本机服务启动失败，请检查本地端口是否被占用。");
    case "key_unavailable": return t("没有可用于 Skydive 的密钥，请检查凭据限制和冷却状态。");
    case "connector_disabled": return t("接入器已关闭或已重启，请刷新。");
    case "connector_active": return t("本机中转已在运行，请刷新后再切换。");
    case "relay_unauthorized": return t("中转拒绝了供应商密钥（401）。");
    case "relay_forbidden": return t("中转拒绝访问（403），请确认上游有 Skydive 权限。");
    case "relay_unsupported": return t("中转未提供该接口，请核对所选协议。");
    case "relay_rate_limited": return t("中转已限流（429），请稍后再试。");
    case "relay_rejected_offer": return t("中转拒绝了 WebRTC 协商请求，请核对接口版本。");
    case "relay_failed": return t("中转服务返回异常，请检查上游服务状态后重试。");
    case "invalid_offer": return t("连接请求需要有效的视频和数据通道。");
    case "offer_too_large": return t("会话请求过大，请缩短上下文或新建会话。");
    case "unsupported_session": return t("当前协议不支持此会话内容。");
    case "instant_connect_unsupported": return t("当前协议不支持官方应用的预热预约（instant_connect），请改用 SkyBridge、codex-pool、CLIProxyAPI 或 Realtime SD。");
    case "opus_unavailable": return t("此窗口不支持 Opus 音频协商。");
    case "session_timeout": return t("数据通道已打开，但服务端未及时确认会话。");
    case "session_mismatch": return t("服务端确认的会话与信令应答不一致，测试已停止。");
    case "context_too_large": return t("OpenDive 上下文超过 32 KiB，请缩短后重试。");
    case "redirect_blocked": return t("中转要求重定向，已阻止。请使用最终服务地址。");
    case "control_failed": return t("未能建立 RawRoute 控制连接，请检查 WebSocket 支持。");
    case "webrtc_unavailable": case "h264_unavailable": return t("此窗口不支持 WebRTC 或 H.264，可用外部客户端测试。");
    case "invalid_answer": return t("中转返回的连接信息无效。");
    case "relay_timeout": case "relay_unreachable": return t("连接中转失败或超时，请检查网络和供应商代理。");
    case "peer_timeout": case "peer_failed": return t("WebRTC 数据通道未连通，请检查媒体网络。");
    default: return t("Skydive 连接失败，请检查供应商和网络。");
  }
}

type OfficialStatus = { host: string; version: string | null; running: boolean; setupComplete: boolean };
type OfficialAction = "check" | "launch" | "settings" | "restart";
type OfficialMessage = { text: string; error?: boolean };
export type BridgeActivity = {
  interceptedConnections: number;
  passthroughConnections: number;
  answeredOffers: number;
  failedOffers: number;
  lastError: string | null;
  tlsHandshakeFailed?: number;
  fallbackRequests?: number;
  fallbackFailed?: number;
  instantConnectOffers?: number;
  lastFallbackError?: string | null;
};
export type BridgeStatus = {
  supported: boolean;
  caReady: boolean;
  caTrusted: boolean;
  watchdogInstalled: boolean;
  watchdogReady: boolean;
  watchdogOutdated: boolean;
  active: boolean;
  generation: string | null;
  transparentRouteActive: boolean;
  splitAddr: string | null;
  proxyAddr: string | null;
  vaultProfile: string;
  vaultRestartRecommended: boolean;
  activity: BridgeActivity;
};
export type BridgeDiagnostics = {
  caTrusted: boolean;
  leafDaysRemaining: number | null;
  watchdogInstalled: boolean;
  watchdogReady: boolean;
  watchdogOutdated: boolean;
  pfLo0Skipped: boolean;
  externalProxy: string | null;
  directDnsOk: boolean;
  vaultProfile: string;
  skydiveRunning: boolean;
};

function bridgeFailure(error: unknown) {
  switch (errorCode(error)) {
    case "bridge_unsupported": return t("当前平台暂不支持官方应用桥接。");
    case "bridge_status_failed": return t("获取桥接状态失败，请刷新后重试。");
    case "cert_generate_failed": return t("生成本地桥接证书失败，请检查状态目录权限。");
    case "cert_not_trusted": return t("请先信任本地根证书后再开启桥接。");
    case "cert_trust_failed": return t("信任本地证书失败或已取消，请在系统弹窗中确认后重试。");
    case "cert_untrust_failed": return t("移除本地证书信任失败，可在钥匙串访问中手动删除 Codex++ Skydive Local CA。");
    case "keychain_locked": return t("当前登录钥匙串已锁定，请先在钥匙串访问中解锁后再信任本地根证书。");
    case "route_install_failed": return t("安装透明路由失败或已取消管理员授权。");
    case "route_watchdog_unavailable": return t("透明路由守护进程尚未就绪，请稍后刷新或重新安装。");
    case "route_uninstall_failed": return t("卸载透明路由失败或已取消管理员授权。");
    case "watchdog_outdated": return t("透明路由守护进程版本不兼容，请先点击「更新路由」升级后再开启桥接。");
    case "pf_lo0_skipped": return t("检测到 /etc/pf.conf 包含 set skip on lo0，透明路由会被内核跳过；请移除该配置后重试，或卸载透明路由改用代理模式。");
    case "bridge_start_failed": return t("启动本机桥接代理失败，请检查端口占用。");
    case "route_activate_failed": return t("激活透明路由租约失败，请检查守护进程状态或重新安装。");
    case "auth_cancelled": return t("已取消系统授权。");
    default: return failure(error);
  }
}

function routeStatusLabel(status: BridgeStatus): string {
  if (status.transparentRouteActive) return status.watchdogOutdated ? t("需更新") : t("已激活");
  if (status.watchdogReady) return status.watchdogOutdated ? t("需更新") : t("已就绪");
  if (status.watchdogInstalled) return t("未就绪");
  return t("未安装");
}

function routeStatusTone(status: BridgeStatus): "ok" | "warn" | "neutral" {
  if (status.watchdogOutdated) return "warn";
  if (status.transparentRouteActive || status.watchdogReady) return "ok";
  if (status.watchdogInstalled) return "warn";
  return "neutral";
}

function vaultProfileBadge(profile: string, restartRecommended: boolean) {
  if (restartRecommended) return <CxBadge tone="warn">{t("待重启生效")}</CxBadge>;
  if (profile.startsWith("relay_")) return <CxBadge tone="ok">{t("中转隔离中")}</CxBadge>;
  if (profile === "official") return <CxBadge tone="neutral">{t("官方档案")}</CxBadge>;
  return <CxBadge tone="neutral">{t("默认目录")}</CxBadge>;
}

function hasBridgeAlert(status: BridgeStatus | null, diagnostics: BridgeDiagnostics | null): boolean {
  if (diagnostics && (diagnostics.pfLo0Skipped || !diagnostics.caTrusted || diagnostics.watchdogOutdated)) {
    return true;
  }
  if (!status) return false;
  return Boolean(
    status.activity.lastError
    || (status.activity.tlsHandshakeFailed ?? 0) > 0
    || (status.activity.fallbackFailed ?? 0) > 0
  );
}

/** 高级面板内的桥接环境、代理分流、流量统计与诊断视图。 */
export function SkydiveBridgeCard({
  status,
  relayActive,
  protocol,
  busy,
  diagnostics,
  restartingOfficial,
  onTrustCa,
  onUntrustCa,
  onInstallRoute,
  onUninstallRoute,
  onToggleBridge,
  onCopyProxy,
  onCopyClashRule,
  onCopySurgeRule,
  onDiagnose,
  onRestartOfficial,
  onRefresh,
  embedded = false,
}: {
  status: BridgeStatus;
  relayActive: boolean;
  protocol?: Protocol;
  busy: string;
  diagnostics?: BridgeDiagnostics | null;
  restartingOfficial?: boolean;
  onTrustCa: () => void;
  onUntrustCa: () => void;
  onInstallRoute: () => void;
  onUninstallRoute: () => void;
  onToggleBridge: () => void;
  onCopyProxy: () => void;
  onCopyClashRule?: () => void;
  onCopySurgeRule?: () => void;
  onDiagnose?: () => void;
  onRestartOfficial?: () => void;
  onRefresh: () => void;
  embedded?: boolean;
}) {
  if (!status.supported) {
    const content = (
      <CxCard>
        <CxRow icon={<Network />} title={t("官方应用桥接")}
          badges={<CxBadge tone="neutral">{t("当前系统不支持")}</CxBadge>}
          detail={t("官方 Skydive.app 按进程分流桥接仅支持 macOS 26 或更高版本。当前系统仍可使用上方「本机信令服务」对接兼容的第三方 WebRTC 客户端。")} />
      </CxCard>
    );
    return embedded ? content : <CxSection title={t("官方应用桥接")}>{content}</CxSection>;
  }

  const locked = !!busy;
  const canEnable = status.active || (relayActive && status.caTrusted);
  const tlsFailed = status.activity.tlsHandshakeFailed ?? 0;
  const fallbackRequests = status.activity.fallbackRequests ?? 0;
  const fallbackFailed = status.activity.fallbackFailed ?? 0;
  const instantConnectOffers = status.activity.instantConnectOffers ?? 0;
  const hasWarning = !!status.activity.lastError || tlsFailed > 0 || fallbackFailed > 0;
  const limitedProtocol = protocol ? isBridgeLimitedProtocol(protocol) : false;

  const card = (
    <CxCard>
      <CxRow icon={<ShieldCheck />} title={t("本地根证书")}
        badges={<CxBadge tone={status.caTrusted ? "ok" : "neutral"}>{status.caTrusted ? t("已信任") : t("未信任")}</CxBadge>}
        detail={t("仅写入当前用户的登录钥匙串（无需管理员密码），用于本机 Skydive.app 的 chatgpt.com TLS 终结，可随时撤销。")}>
        {status.caTrusted
          ? <button type="button" className="cx-secondary" disabled={locked} onClick={onUntrustCa}>
              {busy === "bridge-ca" && <Loader2 className="cu-spin" size={14} />}
              {t("移除信任")}
            </button>
          : <button type="button" className="cx-secondary" disabled={locked} onClick={onTrustCa}>
              {busy === "bridge-ca" && <Loader2 className="cu-spin" size={14} />}
              {t("信任证书")}
            </button>}
      </CxRow>
      <CxRow icon={<Route />} title={t("系统透明路由")}
        badges={<CxBadge tone={routeStatusTone(status)}>{routeStatusLabel(status)}</CxBadge>}
        detail={t("安装按需守护进程后，仅在桥接开启期间生效，关闭桥接或退出 Codex++ 会自动清理 /etc/hosts 与 pf 锚点。")}>
        {(status.watchdogInstalled || status.watchdogReady) ? <>
          {(!status.watchdogReady || status.watchdogOutdated) && (
            <button type="button" className="cx-secondary" disabled={locked} onClick={onInstallRoute}>
              {busy === "bridge-route" && <Loader2 className="cu-spin" size={14} />}
              {status.watchdogOutdated ? t("更新路由") : t("重新安装")}
            </button>
          )}
          <button type="button" className="cx-secondary" disabled={locked} onClick={onUninstallRoute}>
            {busy === "bridge-route" && <Loader2 className="cu-spin" size={14} />}
            {t("卸载路由")}
          </button>
        </> : (
          <button type="button" className="cx-secondary" disabled={locked} onClick={onInstallRoute}>
            {busy === "bridge-route" && <Loader2 className="cu-spin" size={14} />}
            {t("安装透明路由")}
          </button>
        )}
      </CxRow>
      {!embedded && (
        <CxRow icon={<Network />} title={t("桥接官方 Skydive.app")}
          badges={<CxBadge tone={status.active ? "ok" : "neutral"}>{status.active ? t("已开启") : t("已关闭")}</CxBadge>}
          detail={status.active
            ? status.transparentRouteActive
              ? t("透明路由已激活，官方 Skydive.app 的信令请求将直接走选定中转；其余路径透明转发至官方 chatgpt.com。")
              : t("代理模式运行中：在 Clash / Surge / Proxifier 中将 Skydive 进程规则指向下方代理端口（SOCKS5 / HTTP），仅 chatgpt.com 走中转。")
            : canEnable
              ? status.watchdogReady && !status.watchdogOutdated
                ? t("前置条件已就绪，开启后将自动启用「透明路由」按进程分流官方 Skydive.app 信令。")
                : status.watchdogInstalled
                  ? t("透明路由守护进程未就绪，开启后将进入「代理模式」，建议先点击「重新安装」。")
                  : t("前置条件已就绪。未安装透明路由时，开启后将进入「代理模式」，需在 Clash / Surge 中配置进程分流规则。")
              : t("请先开启上方「本机信令服务」并完成「本地根证书」信任。")}>
          <Switch on={status.active} disabled={locked || !canEnable} pending={busy === "bridge-toggle"}
            label={t("桥接官方 Skydive.app")} onToggle={onToggleBridge} />
        </CxRow>
      )}
      {(status.active || status.vaultRestartRecommended || status.vaultProfile !== "default") && (
        <CxRow icon={<FolderLock />} title={t("状态隔离")}
          badges={vaultProfileBadge(status.vaultProfile, status.vaultRestartRecommended)}
          detail={<>
            <code>{status.vaultProfile}</code>
            {" · "}
            {status.vaultRestartRecommended
              ? t("检测到 Skydive.app 正在运行，已跳过 SQLite 热切；重启 Skydive 后自动补切至隔离档案。")
              : t("独立保存中转会话任务库（Tasks.vault），不与官方 ChatGPT 本地库混写。")}
          </>}>
          {status.vaultRestartRecommended && onRestartOfficial && (
            <button type="button" className="cx-primary" disabled={locked || restartingOfficial} onClick={onRestartOfficial}>
              {restartingOfficial ? <Loader2 className="cu-spin" size={14} /> : <RotateCw size={14} />}
              {restartingOfficial ? t("正在重启…") : t("重启 Skydive")}
            </button>
          )}
        </CxRow>
      )}
      {status.active && status.proxyAddr && <CxRow icon={<Globe />}
        title={status.transparentRouteActive ? t("备用本机代理（SOCKS5 / HTTP）") : t("本机代理入口（SOCKS5 / HTTP）")}
        detail={<>
          <code>{status.proxyAddr}</code>
          {" · "}
          {t("请使用 PROCESS-NAME,Skydive 置顶分流，切勿按域名 chatgpt.com 指向本机代理以免触发自环。")}
        </>}>
        <button type="button" className="cx-secondary" disabled={locked} onClick={onCopyProxy}>
          <Copy size={14} />{t("复制代理地址")}
        </button>
        {onCopyClashRule && (
          <button type="button" className="cx-secondary" disabled={locked} onClick={onCopyClashRule}>
            <Copy size={14} />{t("复制 Clash 规则")}
          </button>
        )}
        {onCopySurgeRule && (
          <button type="button" className="cx-secondary" disabled={locked} onClick={onCopySurgeRule}>
            <Copy size={14} />{t("复制 Surge 规则")}
          </button>
        )}
      </CxRow>}
      {status.active && <CxRow icon={<Activity />} title={t("桥接流量统计")}
        badges={<CxBadge tone={hasWarning ? "warn" : status.activity.answeredOffers ? "ok" : "neutral"}>
          {status.activity.lastError
            ? t("上次请求失败")
            : tlsFailed > 0 || fallbackFailed > 0
              ? t("检测到异常")
              : status.activity.answeredOffers
                ? t("已收到应答")
                : t("等待客户端")}
        </CxBadge>}
        detail={<>
          {t("已拦截连接")} {status.activity.interceptedConnections} · {t("已透传连接")} {status.activity.passthroughConnections} · {t("官方信令应答")} {status.activity.answeredOffers} · {t("失败")} {status.activity.failedOffers}
          {(fallbackRequests > 0 || instantConnectOffers > 0) && <>
            {fallbackRequests > 0 && <> · {t("回退请求")} {fallbackRequests}</>}
            {instantConnectOffers > 0 && <> · {t("预热预约")} {instantConnectOffers}</>}
          </>}
          {status.activity.lastError && <><br />{failure(status.activity.lastError)}</>}
          {(tlsFailed > 0 || fallbackFailed > 0) && <>
            <br />
            <span className="cu-skydive-warn-text">
              {tlsFailed > 0 && <>{t("TLS 握手失败")} {tlsFailed}</>}
              {tlsFailed > 0 && fallbackFailed > 0 && " · "}
              {fallbackFailed > 0 && <>{t("回退转发失败")} {fallbackFailed}</>}
              {status.activity.lastFallbackError && ` (${status.activity.lastFallbackError})`}
            </span>
          </>}
        </>} />}
      {diagnostics && <CxRow icon={<Stethoscope />} title={t("桥接诊断结果")}
        badges={<CxBadge tone={
          diagnostics.pfLo0Skipped || !diagnostics.caTrusted || diagnostics.watchdogOutdated
            ? "warn"
            : "ok"
        }>
          {diagnostics.pfLo0Skipped || !diagnostics.caTrusted || diagnostics.watchdogOutdated ? t("需检查") : t("正常")}
        </CxBadge>}
        detail={<div className="cu-skydive-diag-grid">
          <div className="cu-skydive-diag-item">
            <span className="cu-skydive-diag-label">{t("本地根证书")}</span>
            <span>
              {diagnostics.caTrusted ? t("已信任") : t("未信任")}
              {" · "}
              {diagnostics.leafDaysRemaining !== null
                ? `${t("叶子剩余")} ${diagnostics.leafDaysRemaining} ${t("天")}`
                : t("未生成叶子证书")}
            </span>
          </div>
          <div className="cu-skydive-diag-item">
            <span className="cu-skydive-diag-label">{t("系统透明路由")}</span>
            <span>
              {diagnostics.watchdogReady
                ? diagnostics.watchdogOutdated ? t("需更新") : t("已就绪")
                : diagnostics.watchdogInstalled ? t("未就绪") : t("未安装")}
            </span>
          </div>
          <div className="cu-skydive-diag-item">
            <span className="cu-skydive-diag-label">{t("PF lo0 检查")}</span>
            <span className={diagnostics.pfLo0Skipped ? "cu-skydive-warn-text" : undefined}>
              {diagnostics.pfLo0Skipped ? t("检测到 set skip on lo0（透明路由将被跳过）") : t("正常")}
            </span>
          </div>
          <div className="cu-skydive-diag-item">
            <span className="cu-skydive-diag-label">{t("外部代理与直连 DNS")}</span>
            <span>
              {t("外部代理")} {diagnostics.externalProxy ?? t("无")}
              {" · "}
              {t("直连 DNS")} {diagnostics.directDnsOk ? t("正常") : t("异常")}
            </span>
          </div>
          <div className="cu-skydive-diag-item">
            <span className="cu-skydive-diag-label">{t("状态隔离与进程")}</span>
            <span>
              <code>{diagnostics.vaultProfile}</code>
              {" · Skydive "}
              {diagnostics.skydiveRunning ? t("运行中") : t("未运行")}
            </span>
          </div>
        </div>} />}
    </CxCard>
  );

  if (embedded) return card;

  return <CxSection title={t("官方应用桥接")} aside={
    <div className="cu-skydive-aside-actions">
      {onDiagnose && (
        <button type="button" className="cx-secondary" disabled={locked} onClick={onDiagnose}>
          {busy === "bridge-diagnose" ? <Loader2 className="cu-spin" size={14} /> : <Stethoscope size={14} />}
          {busy === "bridge-diagnose" ? t("诊断中…") : t("诊断桥接")}
        </button>
      )}
      <button type="button" className="cx-secondary" disabled={locked} onClick={onRefresh}
        aria-label={t("刷新桥接状态")} title={t("刷新桥接状态")}>
        <RefreshCw className={busy === "bridge-load" ? "cu-spin" : ""} size={14} />
      </button>
    </div>
  }>
    {limitedProtocol && (
      <CxBanner
        tone="warn"
        icon={<AlertTriangle />}
        title={protocol === "rawRoute"
          ? t("RawRoute 协议不推荐用于官方 Skydive.app 桥接")
          : t("OpenDive 协议在官方 Skydive.app 桥接下受限")}
        detail={protocol === "rawRoute"
          ? t("官方 Skydive.app 会发送任务快照与恢复字段且不调用 /hangup，使用 RawRoute 易触发 413/422 或占满租约。建议改用 SkyBridge、codex-pool、CLIProxyAPI 或 Realtime SD。")
          : t("OpenDive 限制 32 KiB 上下文且不支持官方任务恢复快照。建议改用 SkyBridge、codex-pool、CLIProxyAPI 或 Realtime SD。")}
      />
    )}
    {card}
  </CxSection>;
}

function officialFailure(error: unknown) {
  switch (errorCode(error)) {
    case "official_unsupported": return t("官方 Skydive 需要 macOS 26 或更高版本。");
    case "official_missing": return t("未找到内置 Skydive 的桌面应用，请安装或更新 ChatGPT 后刷新。");
    case "official_unverified": return t("未能验证 ChatGPT 或 Skydive 的 OpenAI 签名，已阻止启动。");
    case "official_open_failed": return t("无法通过 ChatGPT 打开，请检查应用是否可用。");
    case "official_not_ready": return t("未检测到已完成首次设置的官方应用，已保留本机中转。");
    case "official_check_failed": return t("无法检查官方应用，请刷新后重试。");
    default: return t("无法检查官方应用，请刷新后重试。");
  }
}

export function SkydiveActivityRow({ activity }: { activity: SignalActivity }) {
  const { pending, answered, failed, lastError } = activity;
  const badge = pending ? t("协商中") : lastError ? t("上次请求失败")
    : answered ? t("已收到应答") : t("等待客户端");
  return <CxRow icon={<Activity />} title={t("本机客户端信令")}
    badges={<CxBadge tone={pending ? "neutral" : lastError ? "warn" : answered ? "ok" : "neutral"}>{badge}</CxBadge>}
    detail={<>
      {t("应答")} {answered} · {t("失败")} {failed}
      <br />{lastError ? failure(lastError) : t("仅统计本次开启后的客户端信令，不含自测。收到应答无法确认媒体已连通。")}
    </>} />;
}

export function OfficialSkydiveCard({
  status,
  busy,
  message,
  onAction,
  onReturn,
  locked,
  routeMode,
  restartNeeded = false,
}: {
  status: OfficialStatus | null;
  busy: OfficialAction | null;
  message: OfficialMessage | null;
  onAction: (action: OfficialAction) => void;
  onReturn?: () => void;
  locked?: boolean;
  routeMode?: "transparent" | "proxy" | null;
  restartNeeded?: boolean;
}) {
  const emphasizeRestart = restartNeeded && !!status?.running && !onReturn;
  return <CxSection title={t("官方 Skydive")} aside={
    <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => onAction("check")}
      aria-label={t("刷新官方应用状态")} title={t("刷新官方应用状态")}>
      <RefreshCw className={busy === "check" ? "cu-spin" : ""} size={14} />
    </button>
  }>
    <CxCard>
      <CxRow icon={<AppWindow />} title="Skydive.app"
        badges={status && <>
          <CxBadge tone={status.running ? "ok" : "neutral"}>{status.running ? t("运行中") : t("未运行")}</CxBadge>
          {restartNeeded
            ? <CxBadge tone="warn">{t("待重启生效")}</CxBadge>
            : routeMode === "transparent"
              ? <CxBadge tone="ok">{t("已走中转")}</CxBadge>
              : routeMode === "proxy"
                ? <CxBadge tone="ok">{t("代理中转")}</CxBadge>
                : null}
        </>}
        detail={status
          ? [status.host, status.version, status.setupComplete ? t("已完成首次设置") : t("首次使用请在 Skydive 中完成设置")].filter(Boolean).join(" · ")
          : busy ? t("检测中…") : <span role="alert">{message?.text}</span>}>
        <button className="cx-secondary" type="button" disabled={!status || !!busy} onClick={() => onAction("settings")}>
          {t("Skydive 设置")}
        </button>
        {emphasizeRestart ? (
          <button className="cx-primary" type="button" disabled={!!busy || locked} onClick={() => onAction("restart")}>
            {busy === "restart" ? <Loader2 className="cu-spin" size={14} /> : <RotateCw size={14} />}
            {busy === "restart" ? t("正在重启…") : t("重启 Skydive")}
          </button>
        ) : <>
          {status?.running && (
            <button className="cx-secondary" type="button" disabled={!!busy || locked} onClick={() => onAction("restart")}>
              {busy === "restart" ? <Loader2 className="cu-spin" size={14} /> : <RotateCw size={14} />}
              {busy === "restart" ? t("正在重启…") : t("重启 Skydive")}
            </button>
          )}
          <button className="cx-primary" type="button" disabled={!status || !!busy || locked}
            onClick={onReturn ?? (() => onAction("launch"))}>
            {busy === "launch" ? <Loader2 className="cu-spin" size={14} />
              : onReturn ? <ArrowLeftRight size={14} /> : <ExternalLink size={14} />}
            {busy === "launch" ? t("正在打开…") : onReturn ? t("切回官方应用") : t("打开 Skydive")}
          </button>
        </>}
      </CxRow>
    </CxCard>
    {status && message && <p className="cx-set-note" role={message.error ? "alert" : "status"}>{message.text}</p>}
  </CxSection>;
}

export function SkydivePanel() {
  const [officialStatus, setOfficialStatus] = useState<OfficialStatus | null>(null);
  const [officialBusy, setOfficialBusy] = useState<OfficialAction | null>("check");
  const [officialMessage, setOfficialMessage] = useState<OfficialMessage | null>(null);
  const officialPending = useRef<symbol | null>(null);

  const [providers, setProviders] = useState<Provider[]>([]);
  const [providerId, setProviderId] = useState(() => readStorage(STORAGE_PROVIDER_KEY));
  const [protocol, setProtocol] = useState<Protocol>(readInitialProtocol);
  const [active, setActive] = useState<Status | null>(null);
  const [bridge, setBridge] = useState<BridgeStatus | null>(null);
  const [bridgeDiagnostics, setBridgeDiagnostics] = useState<BridgeDiagnostics | null>(null);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [busy, setBusy] = useState<"load" | "switch" | "probe" | "copy" | "bridge-load" | "bridge-ca" | "bridge-route" | "bridge-toggle" | "bridge-diagnose" | "">("load");
  const [message, setMessage] = useState<{ text: string; error?: boolean } | null>(null);
  const epoch = useRef(0);
  const probe = useRef<AbortController | null>(null);
  const selected = active?.provider ?? providers.find(p => p.id === providerId);

  const selectProvider = useCallback((id: string) => {
    setProviderId(id);
    writeStorage(STORAGE_PROVIDER_KEY, id);
  }, []);

  const selectProtocol = useCallback((next: Protocol) => {
    setProtocol(next);
    writeStorage(STORAGE_PROTOCOL_KEY, next);
  }, []);

  async function refreshBridge(withSpinner = false) {
    if (withSpinner && busy) return;
    const current = ++epoch.current;
    if (withSpinner) setBusy("bridge-load");
    try {
      const next = await invoke<BridgeStatus>("skydive_bridge_status");
      if (epoch.current !== current) return;
      setBridge(previous => keepIfSame(previous, next));
    } catch (error) {
      if (withSpinner && epoch.current === current) {
        setMessage({ text: bridgeFailure(error), error: true });
      }
    } finally {
      if (withSpinner && epoch.current === current) setBusy("");
    }
  }

  const runOfficial = useCallback(async (action: OfficialAction) => {
    if (officialPending.current) return;
    const current = Symbol();
    officialPending.current = current;
    setOfficialBusy(action);
    setOfficialMessage(null);
    try {
      const next = action === "check"
        ? await invoke<OfficialStatus>("skydive_official_status")
        : action === "restart"
          ? await invoke<OfficialStatus>("skydive_official_restart")
          : await invoke<OfficialStatus>("skydive_official_open", { target: action });
      if (officialPending.current !== current) return;
      setOfficialStatus(next);
      if (action === "restart") {
        setOfficialMessage({
          text: next.running
            ? t("已重启官方 Skydive，最新路由与状态隔离已生效。")
            : t("已关闭旧进程并请求重启 Skydive，暂未检测到新进程。请确认账号权限，稍后刷新。"),
        });
        const bridgeNext = await invoke<BridgeStatus>("skydive_bridge_status").catch(() => null);
        if (bridgeNext && officialPending.current === current) {
          setBridge(previous => keepIfSame(previous, bridgeNext));
        }
      } else if (action === "launch" && !next.running) {
        setOfficialMessage({ text: t("已请求 ChatGPT 打开 Skydive，暂未检测到进程。请确认账号权限，稍后刷新。") });
      } else if (action === "settings") {
        setOfficialMessage({ text: t("已请求 ChatGPT 打开 Skydive 设置。") });
      }
    } catch (error) {
      if (officialPending.current !== current) return;
      if (error !== "official_open_failed") setOfficialStatus(null);
      setOfficialMessage({ text: officialFailure(error), error: true });
    } finally {
      if (officialPending.current === current) {
        officialPending.current = null;
        setOfficialBusy(null);
      }
    }
  }, []);

  useEffect(() => {
    const check = () => void runOfficial("check");
    check();
    window.addEventListener("focus", check);
    return () => {
      officialPending.current = null;
      window.removeEventListener("focus", check);
    };
  }, [runOfficial]);

  async function refresh(): Promise<{ fresh: boolean; bridge: BridgeStatus | null }> {
    const current = ++epoch.current;
    setBusy("load");
    setMessage(null);
    let latestBridge: BridgeStatus | null = null;
    try {
      const [running, bridgeNext] = await Promise.all([
        invoke<Status | null>("skydive_status"),
        invoke<BridgeStatus>("skydive_bridge_status").catch(() => null),
      ]);
      if (epoch.current !== current) return { fresh: false, bridge: null };
      latestBridge = bridgeNext;
      setActive(running);
      if (bridgeNext) setBridge(bridgeNext);
      if (running) {
        selectProtocol(running.protocol);
        selectProvider(running.provider.id);
      }
      const list = await invoke<Provider[]>("skydive_providers");
      if (epoch.current !== current) return { fresh: false, bridge: latestBridge };
      setProviders(list);
      if (running) {
        if (!list.some(item => item.id === running.provider.id)) {
          setMessage({ text: t("供应商已更改或不可用，请刷新后重新选择。"), error: true });
        }
      } else {
        const currentId = readStorage(STORAGE_PROVIDER_KEY);
        if (currentId && list.some(item => item.id === currentId)) {
          selectProvider(currentId);
        } else if (list.length === 1) {
          selectProvider(list[0].id);
        } else if (!list.some(item => item.id === providerId)) {
          selectProvider("");
        }
      }
      return { fresh: epoch.current === current, bridge: latestBridge };
    } catch (error) {
      if (epoch.current === current) setMessage({ text: failure(error), error: true });
      return { fresh: false, bridge: latestBridge };
    } finally {
      if (epoch.current === current) setBusy("");
    }
  }

  useEffect(() => {
    void refresh();
    return () => { epoch.current++; probe.current?.abort(); };
  }, []);

  usePolling(async () => {
    const current = epoch.current;
    const [next, bridgeNext, officialNext] = await Promise.all([
      invoke<Status | null>("skydive_status"),
      invoke<BridgeStatus>("skydive_bridge_status").catch(() => null),
      officialPending.current ? Promise.resolve(null) : invoke<OfficialStatus>("skydive_official_status").catch(() => null),
    ]);
    if (epoch.current !== current) return;
    if (active?.generation !== next?.generation) {
      await refresh();
      return;
    }
    setActive(previous => keepIfSame(previous, next));
    if (bridgeNext) setBridge(previous => keepIfSame(previous, bridgeNext));
    if (officialNext && !officialPending.current) {
      setOfficialStatus(previous => keepIfSame(previous, officialNext));
    }
  }, 2500, { enabled: (!!active || !!bridge?.active) && !busy, immediate: false });

  /** 主开关：在支持官方桥接的系统上一键联动「本机信令 + 官方应用桥接」。 */
  async function toggleUnifiedRelay() {
    if (busy) return;
    const current = ++epoch.current;
    setBusy("bridge-toggle");
    setMessage(null);
    let createdRelayGeneration: string | null = null;
    try {
      if (bridge?.active) {
        if (active) {
          await invoke("skydive_disable", { generation: active.generation });
        } else {
          await invoke<BridgeStatus>("skydive_bridge_disable");
        }
        if (epoch.current !== current) return;
        setActive(null);
        const refreshed = await refresh();
        if (refreshed.fresh) {
          setMessage({
            text: officialStatus?.running || refreshed.bridge?.vaultRestartRecommended
              ? t("已关闭中转并恢复直连。请重启 Skydive 或新建会话以生效。")
              : t("已关闭中转，系统路由已恢复直连。"),
          });
        }
      } else {
        if (!selected) return;
        let currentStatus = active;
        if (!currentStatus) {
          currentStatus = await invoke<Status>("skydive_enable", { protocol, providerId: selected.id });
          createdRelayGeneration = currentStatus.generation;
          if (epoch.current !== current) return;
          setActive(currentStatus);
        }
        const nextBridge = await invoke<BridgeStatus>("skydive_bridge_enable", { generation: currentStatus.generation });
        if (epoch.current !== current) return;
        setBridge(nextBridge);
        setMessage({
          text: officialStatus?.running || nextBridge.vaultRestartRecommended
            ? t("官方应用桥接已开启。检测到 Skydive.app 正在运行，请重启 Skydive 或新建会话以生效。")
            : t("官方应用桥接已开启。"),
        });
      }
    } catch (error) {
      // 若本次新拉起了本机信令但桥接开启失败，自动回滚，避免留下半开启状态
      if (createdRelayGeneration) {
        await invoke("skydive_disable", { generation: createdRelayGeneration }).catch(() => {});
        if (epoch.current === current) setActive(null);
      }
      if (epoch.current !== current) return;
      setMessage({ text: bridgeFailure(error), error: true });
      if (errorCode(error) === "connector_disabled") await refresh();
      else await refreshBridge();
    } finally {
      if (epoch.current === current) setBusy("");
    }
  }

  /** 独立开关本机信令服务（供不支持官方桥接的平台，或在高级设置里单独给第三方客户端使用）。 */
  async function toggleLocalSignaling() {
    if (busy || !selected) return;
    const current = ++epoch.current;
    setBusy("switch");
    setMessage(null);
    try {
      if (active) {
        const hadBridge = !!bridge?.active;
        if (hadBridge) {
          const accepted = await appConfirm(
            t("官方应用桥接正在运行，关闭本机信令服务会同时停止桥接并恢复系统路由。确认继续？"),
            { title: t("关闭本机信令服务？"), confirmText: t("关闭服务") },
          );
          if (!accepted || epoch.current !== current) return;
        }
        await invoke("skydive_disable", { generation: active.generation });
        if (epoch.current !== current) return;
        setActive(null);
        const refreshed = await refresh();
        if (hadBridge && refreshed.fresh) {
          setMessage({
            text: officialStatus?.running || refreshed.bridge?.vaultRestartRecommended
              ? t("本机信令服务与官方应用桥接已关闭，系统路由已恢复。请重启 Skydive 或新建会话以恢复直连。")
              : t("本机信令服务与官方应用桥接已关闭，系统路由已恢复。"),
          });
        }
      } else {
        const status = await invoke<Status>("skydive_enable", { protocol, providerId: selected.id });
        if (epoch.current === current) setActive(status);
      }
    } catch (error) {
      if (epoch.current === current) setMessage({ text: failure(error), error: true });
    } finally {
      if (epoch.current === current) setBusy("");
    }
  }

  async function returnToOfficial() {
    if (busy || !active) return;
    const current = ++epoch.current;
    setBusy("switch");
    setMessage(null);
    try {
      const accepted = await appConfirm(t("将打开官方 Skydive。确认进程和首次设置后关闭本机中转，旧令牌失效。已建立的媒体连接请在客户端停止。"), {
        title: t("切回官方应用？"), confirmText: t("切回官方应用"),
      });
      if (!accepted || epoch.current !== current) return;
      const nextOfficial = await invoke<OfficialStatus>("skydive_official_open", { target: "launch", generation: active.generation });
      if (epoch.current !== current) return;
      setOfficialStatus(nextOfficial);
      setActive(null);
      await refreshBridge();
      setMessage({ text: t("官方应用正在运行，本机中转已关闭。请在官方应用中确认账号和会话状态。") });
    } catch (error) {
      if (epoch.current !== current) return;
      await refreshBridge();
      setMessage({ text: error === "connector_disabled" ? failure(error) : officialFailure(error), error: true });
    } finally {
      if (epoch.current === current) setBusy("");
    }
  }

  async function trustCa(trust: boolean) {
    if (busy) return;
    const current = ++epoch.current;
    setBusy("bridge-ca");
    setMessage(null);
    try {
      const accepted = await appConfirm(
        trust
          ? t("将把 Codex++ 本地根证书添加到当前用户的登录钥匙串，仅用于本机 Skydive.app 桥接。之后可随时在此一键移除。")
          : bridge?.active
            ? t("移除本地根证书信任会先关闭当前正在运行的官方应用桥接。确认继续？")
            : t("将从当前用户的登录钥匙串移除 Codex++ 本地根证书信任。"),
        {
          title: trust ? t("信任本地证书？") : t("移除本地证书信任？"),
          confirmText: trust ? t("信任证书") : t("移除信任"),
        },
      );
      if (!accepted || epoch.current !== current) return;
      const next = await invoke<BridgeStatus>(trust ? "skydive_bridge_trust_ca" : "skydive_bridge_untrust_ca");
      if (epoch.current !== current) return;
      setBridge(next);
      setMessage({ text: trust ? t("本地根证书已信任。") : t("已移除本地根证书信任。") });
    } catch (error) {
      if (epoch.current !== current) return;
      const cancelled = errorCode(error) === "auth_cancelled";
      setMessage({ text: bridgeFailure(error), error: !cancelled });
      if (!trust) await refreshBridge();
    } finally {
      if (epoch.current === current) setBusy("");
    }
  }

  async function manageRoute(install: boolean) {
    if (busy) return;
    const current = ++epoch.current;
    setBusy("bridge-route");
    setMessage(null);
    try {
      const accepted = await appConfirm(
        install
          ? t("将通过 macOS 系统管理员弹窗安装按需透明路由守护进程。仅在开启桥接时映射 chatgpt.com，关闭或退出 Codex++ 时自动清理。")
          : bridge?.active
            ? t("卸载透明路由会先关闭当前桥接，并通过 macOS 管理员弹窗清理守护进程、/etc/hosts 与 pf 锚点。")
            : t("将通过 macOS 系统管理员弹窗卸载透明路由守护进程，并彻底清理 /etc/hosts 与 pf 锚点。"),
        {
          title: install ? t("安装系统透明路由？") : t("卸载系统透明路由？"),
          confirmText: install ? t("安装透明路由") : t("卸载路由"),
        },
      );
      if (!accepted || epoch.current !== current) return;
      const next = await invoke<BridgeStatus>(install ? "skydive_bridge_install_route" : "skydive_bridge_uninstall_route");
      if (epoch.current !== current) return;
      setBridge(next);
      setMessage({ text: install ? t("按需透明路由已安装并就绪。") : t("按需透明路由已卸载，系统路由已恢复干净。") });
    } catch (error) {
      if (epoch.current !== current) return;
      const cancelled = errorCode(error) === "auth_cancelled";
      setMessage({ text: bridgeFailure(error), error: !cancelled });
      await refreshBridge();
    } finally {
      if (epoch.current === current) setBusy("");
    }
  }

  async function diagnoseBridge() {
    if (busy) return;
    const current = ++epoch.current;
    setBusy("bridge-diagnose");
    setMessage(null);
    setAdvancedOpen(true);
    try {
      const [diag, next] = await Promise.all([
        invoke<BridgeDiagnostics>("skydive_bridge_diagnose"),
        invoke<BridgeStatus>("skydive_bridge_status").catch(() => null),
      ]);
      if (epoch.current !== current) return;
      setBridgeDiagnostics(diag);
      if (next) setBridge(previous => keepIfSame(previous, next));
      if (diag.pfLo0Skipped) {
        setMessage({
          text: t("检测到 /etc/pf.conf 包含 set skip on lo0，透明路由会被内核跳过；请移除该配置后重试，或卸载透明路由改用代理模式。"),
          error: true,
        });
      } else if (!diag.caTrusted) {
        setMessage({ text: t("桥接诊断完成：本地根证书尚未信任。"), error: true });
      } else if (diag.watchdogOutdated) {
        setMessage({ text: t("桥接诊断完成：透明路由守护进程版本较旧，请先点击「更新路由」。"), error: true });
      } else if (!diag.directDnsOk && !diag.externalProxy) {
        setMessage({ text: t("桥接诊断完成：直连 DNS 解析异常且未检测到外部代理，官方回退路径可能受影响。"), error: true });
      } else {
        setMessage({ text: t("桥接诊断完成，各项关键检查正常。") });
      }
    } catch (error) {
      if (epoch.current === current) setMessage({ text: bridgeFailure(error), error: true });
    } finally {
      if (epoch.current === current) setBusy("");
    }
  }

  async function copyText(text: string, successMessage: string) {
    if (busy) return;
    setBusy("copy");
    try {
      await navigator.clipboard.writeText(text);
      setMessage({ text: successMessage });
    } catch {
      setMessage({ text: t("复制失败，请检查剪贴板权限。"), error: true });
    } finally {
      setBusy("");
    }
  }

  async function copyProxyAddr() {
    if (!bridge?.proxyAddr) return;
    await copyText(bridge.proxyAddr, t("已复制本机代理地址。"));
  }

  async function copyClashRule() {
    if (!bridge?.proxyAddr) return;
    await copyText(buildClashProxySnippet(bridge.proxyAddr), t("已复制 Clash / Mihomo 分流规则，请粘贴到配置并将 PROCESS-NAME 规则置顶。"));
  }

  async function copySurgeRule() {
    if (!bridge?.proxyAddr) return;
    await copyText(buildSurgeProxySnippet(bridge.proxyAddr), t("已复制 Surge 分流规则，请粘贴到配置并将 PROCESS-NAME 规则置顶。"));
  }

  async function copy(token: boolean) {
    if (!active || busy) return;
    setBusy("copy");
    try {
      if (token) {
        const value = invoke<string>("skydive_local_token", { generation: active.generation });
        if (typeof ClipboardItem !== "undefined" && navigator.clipboard?.write) {
          await navigator.clipboard.write([new ClipboardItem({
            "text/plain": value.then(text => new Blob([text], { type: "text/plain" })),
          })]);
        } else {
          await navigator.clipboard.writeText(await value);
        }
      } else {
        await navigator.clipboard.writeText(active.signalingUrl);
      }
      setMessage({ text: token ? t("本机令牌已复制，仅交给信任的本机客户端。") : t("已复制接口地址。") });
    } catch (error) {
      const code = errorCode(error);
      setMessage({
        text: code === "connector_disabled" ? failure(error) : t("复制失败，请检查剪贴板权限。"),
        error: true,
      });
    } finally {
      setBusy("");
    }
  }

  async function testConnection() {
    if (!active || busy) return;
    const generation = active.generation;
    const controller = new AbortController();
    probe.current = controller;
    setBusy("probe");
    setMessage(null);
    try {
      if (!await appConfirm(t("将向选定中转发起一次真实连接，可能消耗额度。会交换网络连接信息，不采集屏幕、摄像头或麦克风，不执行电脑操作。"), {
        title: t("测试 Skydive 连接？"), confirmText: t("测试连接"),
      }) || controller.signal.aborted) return;
      await probeSkydive({
        verifySession: active.protocol === "skyBridge",
        signal: sdp => invoke("skydive_probe", { generation, sdp }),
        hangup: id => invoke("skydive_hangup", { generation, id }),
      }, controller.signal);
      setMessage({ text: active.protocol === "skyBridge"
        ? t("SkyBridge 已确认同一会话，测试连接已关闭。")
        : t("WebRTC 数据通道已连通，测试连接已关闭。") });
    } catch (error) {
      if (!controller.signal.aborted) setMessage({ text: failure(error), error: true });
    } finally {
      probe.current = null;
      setBusy("");
    }
  }

  const bridgeSupported = bridge?.supported ?? true;
  const bridgeActive = !!bridge?.active;
  const showReturnToOfficial = !!active && !bridgeActive;
  const activeProtocol = active?.protocol ?? protocol;
  const limitedProtocol = bridgeSupported && isBridgeLimitedProtocol(activeProtocol);
  const canToggleUnified = bridgeActive || (!!selected && !!bridge?.caTrusted);
  const needsCaSetup = !!bridge?.supported && !bridge.caTrusted;
  const needsRouteSetup = !!bridge?.supported && (!bridge.watchdogReady || bridge.watchdogOutdated);
  const proxyModeActive = bridgeActive && !bridge?.transparentRouteActive && !!bridge?.proxyAddr;
  const alertActive = hasBridgeAlert(bridge, bridgeDiagnostics);

  const mainSwitchDetail = bridgeActive
    ? bridge?.transparentRouteActive
      ? bridge.vaultRestartRecommended
        ? t("已开启，请点击上方「重启 Skydive」使路由与状态隔离生效。")
        : t("官方 Skydive 信令已自动走选定中转，其他流量保持直连。")
      : t("代理模式运行中，请使用下方规则将 Skydive 进程流量指向本机代理。")
    : !selected
      ? t("请先在上方选择中转供应商。")
      : !bridge?.caTrusted
        ? t("请先在下方信任本地根证书后再开启。")
        : bridge.watchdogOutdated
          ? t("透明路由守护进程版本较旧，请先点击下方「更新路由」，或卸载后改用代理模式。")
          : bridge.watchdogReady
            ? t("开启后自动接管官方 Skydive 信令，关闭即恢复直连。")
            : bridge.watchdogInstalled
              ? t("透明路由守护进程未就绪，开启后将以代理模式运行，建议先重新安装。")
              : t("未安装透明路由，开启后将以代理模式运行（支持 Clash / Surge）。");

  const advancedSummary = bridge?.supported
    ? [
        `${t("本地根证书")}${bridge.caTrusted ? t("已信任") : t("未信任")}`,
        `${t("透明路由")}${routeStatusLabel(bridge)}`,
        bridge.active ? `${t("官方信令应答")} ${bridge.activity.answeredOffers}` : null,
      ].filter(Boolean).join(" · ")
    : t("查看第三方 WebRTC 客户端接入与连接测试");

  return <div className="cu-skydive">
    {message && (
      <div role={message.error ? "alert" : "status"}>
        <CxBanner
          tone={message.error ? "warn" : "ok"}
          icon={message.error ? <AlertTriangle /> : <CheckCircle2 />}
          title={message.text}
        />
      </div>
    )}

    <OfficialSkydiveCard
      status={officialStatus}
      busy={officialBusy}
      message={officialMessage}
      onAction={action => void runOfficial(action)}
      onReturn={showReturnToOfficial ? () => void returnToOfficial() : undefined}
      locked={!!busy}
      routeMode={bridgeActive ? (bridge?.transparentRouteActive ? "transparent" : "proxy") : null}
      restartNeeded={!!bridge?.vaultRestartRecommended}
    />

    <CxSection title={t("中转接入")} aside={
      <div className="cu-skydive-aside-actions">
        <CxBadge>{t("实验性")}</CxBadge>
        <button className="cx-secondary" type="button" disabled={!!busy} onClick={() => void refresh()}
          aria-label={t("刷新供应商")} title={t("刷新供应商")}>
          <RefreshCw className={busy === "load" ? "cu-spin" : ""} size={14} />
        </button>
      </div>
    }>
      {limitedProtocol && (
        <CxBanner
          tone="warn"
          icon={<AlertTriangle />}
          title={activeProtocol === "rawRoute"
            ? t("RawRoute 协议不推荐用于官方 Skydive.app 桥接")
            : t("OpenDive 协议在官方 Skydive.app 桥接下受限")}
          detail={activeProtocol === "rawRoute"
            ? t("官方 Skydive.app 会发送任务快照与恢复字段且不调用 /hangup，使用 RawRoute 易触发 413/422 或占满租约。建议改用 SkyBridge、codex-pool、CLIProxyAPI 或 Realtime SD。")
            : t("OpenDive 限制 32 KiB 上下文且不支持官方任务恢复快照。建议改用 SkyBridge、codex-pool、CLIProxyAPI 或 Realtime SD。")}
        />
      )}
      <CxCard>
        <CxRow icon={<Server />} title={t("中转供应商")}
          detail={selected?.origin ?? t("选择支持 Skydive 的 API Key 供应商，可独立于当前模型使用。")}>
          <AppSelect ariaLabel={t("中转供应商")} value={providerId}
            options={providers.map(item => ({ value: item.id, label: item.name, hint: item.origin }))}
            placeholder={active?.provider.name ?? t("请选择供应商")} disabled={!!busy || !!active || !providers.length}
            onChange={id => { selectProvider(id); setMessage(null); }} />
        </CxRow>

        <SkydiveProtocolRow protocol={protocol} disabled={!!busy || !!active}
          onChange={next => { selectProtocol(next); setMessage(null); }} />

        {bridgeSupported ? (
          <CxRow icon={<Network />} title={t("官方 Skydive 走中转")}
            badges={bridgeActive
              ? <CxBadge tone="ok">{bridge?.transparentRouteActive ? t("透明路由") : t("代理模式")}</CxBadge>
              : active
                ? <CxBadge tone="neutral">{t("仅本机服务")}</CxBadge>
                : <CxBadge tone="neutral">{t("已关闭")}</CxBadge>}
            detail={mainSwitchDetail}>
            <Switch
              on={bridgeActive}
              disabled={!!busy || !canToggleUnified}
              pending={busy === "bridge-toggle"}
              label={t("官方 Skydive 走中转")}
              onToggle={() => void toggleUnifiedRelay()}
            />
          </CxRow>
        ) : (
          <CxRow icon={<Radio />} title={t("本机信令服务")}
            badges={<CxBadge tone={active ? "ok" : "neutral"}>{active ? t("已开启") : t("已关闭")}</CxBadge>}
            detail={t("当前系统仅支持第三方 WebRTC 客户端接入；开启后在下方获取信令地址与令牌。")}>
            <Switch on={!!active} disabled={!!busy || !selected} pending={busy === "switch"}
              label={t("本机信令服务")} onToggle={() => void toggleLocalSignaling()} />
          </CxRow>
        )}

        {needsCaSetup && (
          <CxRow icon={<ShieldCheck />} title={t("本地根证书")}
            badges={<CxBadge tone="warn">{t("需准备")}</CxBadge>}
            detail={t("仅写入当前用户的登录钥匙串（无需管理员密码），用于本机 Skydive.app 的 chatgpt.com TLS 终结，可随时撤销。")}>
            <button type="button" className="cx-primary" disabled={!!busy} onClick={() => void trustCa(true)}>
              {busy === "bridge-ca" && <Loader2 className="cu-spin" size={14} />}
              {t("信任证书")}
            </button>
          </CxRow>
        )}

        {needsRouteSetup && (
          <CxRow icon={<Route />} title={t("系统透明路由")}
            badges={<CxBadge tone={bridge.watchdogOutdated || bridge.watchdogInstalled ? "warn" : "neutral"}>
              {bridge.watchdogOutdated ? t("需更新") : bridge.watchdogInstalled ? t("未就绪") : t("推荐 · 全自动")}
            </CxBadge>}
            detail={t("安装按需守护进程后，仅在桥接开启期间生效，关闭桥接或退出 Codex++ 会自动清理 /etc/hosts 与 pf 锚点。")}>
            <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void manageRoute(true)}>
              {busy === "bridge-route" && <Loader2 className="cu-spin" size={14} />}
              {bridge.watchdogOutdated ? t("更新路由") : bridge.watchdogInstalled ? t("重新安装") : t("安装透明路由")}
            </button>
          </CxRow>
        )}

        {proxyModeActive && (
          <CxRow icon={<Globe />} title={t("代理分流配置")}
            detail={<>
              <code>{bridge.proxyAddr}</code>
              {" · "}
              {t("请使用 PROCESS-NAME,Skydive 置顶分流，切勿按域名 chatgpt.com 指向本机代理以免触发自环。")}
            </>}>
            <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void copyClashRule()}>
              <Copy size={14} />{t("复制 Clash 规则")}
            </button>
            <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void copySurgeRule()}>
              <Copy size={14} />{t("复制 Surge 规则")}
            </button>
            <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void copyProxyAddr()}>
              <Copy size={14} />{t("复制代理地址")}
            </button>
          </CxRow>
        )}
      </CxCard>
      {!busy && !providers.length && !active && (
        <p className="cx-set-note" role="status">
          {t("请先添加带 API Key 的 HTTPS 或本机中转供应商，再刷新列表。仅显示已启用且非官方 OAuth、非聚合、非无鉴权的供应商。")}
        </p>
      )}
    </CxSection>

    {!bridgeSupported && active && (
      <CxSection title={t("客户端接入")}>
        <CxCard>
          <SkydiveActivityRow activity={active.activity} />
          <CxRow icon={<Link2 />} title={t("信令地址")} detail={<code>{active.signalingUrl}</code>}>
            <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void copy(false)}>
              <Copy size={14} />{t("复制地址")}
            </button>
          </CxRow>
          <CxRow icon={<KeyRound />} title={t("本机令牌")} detail={t("客户端使用 Bearer 认证。持有令牌的本机程序可消耗所选中转的额度。")}>
            <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void copy(true)}>
              <Copy size={14} />{t("复制本机令牌")}
            </button>
          </CxRow>
          <CxRow icon={<Activity />} title={t("连接测试")} detail={active.protocol === "skyBridge"
            ? t("协商 H.264 和 Opus，核对数据通道 0 上的 session.created。测试不采集音视频。")
            : t("协商 H.264 视频并检查数据通道 0，完成后自动断开。")}>
            {busy === "probe"
              ? <button type="button" className="cx-secondary" onClick={() => probe.current?.abort()}>
                  <Loader2 className="cu-spin" size={14} />{t("取消测试")}
                </button>
              : <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void testConnection()}>{t("测试连接")}</button>}
          </CxRow>
        </CxCard>
      </CxSection>
    )}

    {bridgeSupported && (
      <CxSection title={t("高级设置与诊断")} aside={
        <div className="cu-skydive-aside-actions">
          {bridge && (
            <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void diagnoseBridge()}>
              {busy === "bridge-diagnose" ? <Loader2 className="cu-spin" size={14} /> : <Stethoscope size={14} />}
              {busy === "bridge-diagnose" ? t("诊断中…") : t("诊断桥接")}
            </button>
          )}
          <button type="button" className="cx-secondary" onClick={() => setAdvancedOpen(prev => !prev)}>
            {advancedOpen ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
            {advancedOpen ? t("收起") : t("展开")}
          </button>
        </div>
      }>
        {!advancedOpen ? (
          <CxCard>
            <CxRow
              icon={<SlidersHorizontal />}
              title={t("环境管理、代理规则与第三方客户端")}
              badges={alertActive
                ? <CxBadge tone="warn">{t("需排查")}</CxBadge>
                : bridge?.active && bridge.activity.answeredOffers > 0
                  ? <CxBadge tone="ok">{t("已收到应答")}</CxBadge>
                  : undefined}
              detail={advancedSummary}
              onClick={() => setAdvancedOpen(true)}
            >
              <ChevronRight size={15} className="cu-skydive-chevron" />
            </CxRow>
          </CxCard>
        ) : (
          <div className="cu-skydive-advanced">
            {bridge && (
              <SkydiveBridgeCard
                embedded
                status={bridge}
                relayActive={!!active}
                protocol={activeProtocol}
                busy={busy}
                diagnostics={bridgeDiagnostics}
                restartingOfficial={officialBusy === "restart"}
                onTrustCa={() => void trustCa(true)}
                onUntrustCa={() => void trustCa(false)}
                onInstallRoute={() => void manageRoute(true)}
                onUninstallRoute={() => void manageRoute(false)}
                onToggleBridge={() => void toggleUnifiedRelay()}
                onCopyProxy={() => void copyProxyAddr()}
                onCopyClashRule={() => void copyClashRule()}
                onCopySurgeRule={() => void copySurgeRule()}
                onDiagnose={() => void diagnoseBridge()}
                onRestartOfficial={() => void runOfficial("restart")}
                onRefresh={() => void refreshBridge(true)}
              />
            )}

            <CxCard>
              <CxRow icon={<Radio />} title={t("本机信令服务（第三方客户端）")}
                badges={<CxBadge tone={active ? "ok" : "neutral"}>{active ? t("已开启") : t("已关闭")}</CxBadge>}
                detail={t("仅本次运行有效。关闭后令牌失效，已建立的媒体连接需由客户端关闭。")}>
                <Switch on={!!active} disabled={!!busy || !selected} pending={busy === "switch"}
                  label={t("本机信令服务")} onToggle={() => void toggleLocalSignaling()} />
              </CxRow>
              {active && <>
                <SkydiveActivityRow activity={active.activity} />
                <CxRow icon={<Link2 />} title={t("信令地址")} detail={<code>{active.signalingUrl}</code>}>
                  <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void copy(false)}>
                    <Copy size={14} />{t("复制地址")}
                  </button>
                </CxRow>
                <CxRow icon={<KeyRound />} title={t("本机令牌")} detail={t("客户端使用 Bearer 认证。持有令牌的本机程序可消耗所选中转的额度。")}>
                  <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void copy(true)}>
                    <Copy size={14} />{t("复制本机令牌")}
                  </button>
                </CxRow>
                <CxRow icon={<Activity />} title={t("连接测试")} detail={active.protocol === "skyBridge"
                  ? t("协商 H.264 和 Opus，核对数据通道 0 上的 session.created。测试不采集音视频。")
                  : t("协商 H.264 视频并检查数据通道 0，完成后自动断开。")}>
                  {busy === "probe"
                    ? <button type="button" className="cx-secondary" onClick={() => probe.current?.abort()}>
                        <Loader2 className="cu-spin" size={14} />{t("取消测试")}
                      </button>
                    : <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void testConnection()}>{t("测试连接")}</button>}
                </CxRow>
              </>}
            </CxCard>
          </div>
        )}
      </CxSection>
    )}
  </div>;
}
