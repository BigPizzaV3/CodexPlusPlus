import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  Activity,
  AppWindow,
  ArrowLeftRight,
  Copy,
  ExternalLink,
  Globe,
  KeyRound,
  Link2,
  Loader2,
  Network,
  Radio,
  RefreshCw,
  Route,
  Server,
  ShieldCheck,
} from "lucide-react";
import { AppSelect } from "./AppSelect";
import { appConfirm } from "./app-dialog";
import { CxBadge, CxCard, CxRow, CxSection } from "./cx-layout";
import { Switch } from "./gateway-ui";
import { t } from "./i18n";
import { probeSkydive } from "./skydive-probe";
import { keepIfSame, usePolling } from "./use-polling";
import "./SkydivePanel.css";

type Protocol = "cliProxyApi" | "realtimeSd" | "codexPool" | "openDive" | "skyBridge" | "rawRoute";
type Provider = { id: string; name: string; origin: string };
type SignalActivity = { pending: number; answered: number; failed: number; lastError: string | null };
type Status = { generation: string; signalingUrl: string; provider: Provider; protocol: Protocol; activity: SignalActivity };
const protocols = [
  { value: "cliProxyApi", label: "CLIProxyAPI", hint: "POST /v1/skydive" },
  { value: "skyBridge", label: "SkyBridge", hint: "POST /realtime/sd · /v1/connect" },
  { value: "codexPool", label: "codex-pool", hint: "POST /realtime/sd" },
  { value: "openDive", label: "OpenDive sd-server", hint: "POST /realtime/sd" },
  { value: "rawRoute", label: "RawRoute", hint: "POST /v1/realtime/calls" },
  { value: "realtimeSd", label: "Realtime SD", hint: "POST /realtime/sd" },
] satisfies { value: Protocol; label: string; hint: string }[];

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

export function SkydiveProtocolRow({ protocol, disabled, onChange }: {
  protocol: Protocol;
  disabled: boolean;
  onChange: (next: Protocol) => void;
}) {
  const item = protocols.find(p => p.value === protocol);
  return <CxRow title={t("中转协议")} detail={<><code>{item?.hint}</code><br />{protocolDetail(protocol)}</>}>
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
type OfficialAction = "check" | "launch" | "settings";
type OfficialMessage = { text: string; error?: boolean };
export type BridgeActivity = {
  interceptedConnections: number;
  passthroughConnections: number;
  answeredOffers: number;
  failedOffers: number;
  lastError: string | null;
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

function bridgeFailure(error: unknown) {
  switch (errorCode(error)) {
    case "bridge_unsupported": return t("当前平台暂不支持官方应用桥接。");
    case "bridge_status_failed": return t("获取桥接状态失败，请刷新后重试。");
    case "cert_generate_failed": return t("生成本地桥接证书失败，请检查状态目录权限。");
    case "cert_not_trusted": return t("请先信任本地根证书后再开启桥接。");
    case "cert_trust_failed": return t("信任本地证书失败或已取消，请在系统弹窗中确认后重试。");
    case "cert_untrust_failed": return t("移除本地证书信任失败，可在钥匙串访问中手动删除 Codex++ Skydive Local CA。");
    case "route_install_failed": return t("安装透明路由失败或已取消管理员授权。");
    case "route_watchdog_unavailable": return t("透明路由守护进程尚未就绪，请稍后刷新或重新安装。");
    case "route_uninstall_failed": return t("卸载透明路由失败或已取消管理员授权。");
    case "bridge_start_failed": return t("启动本机桥接代理失败，请检查端口占用。");
    case "route_activate_failed": return t("激活透明路由租约失败，请检查守护进程状态或重新安装。");
    case "auth_cancelled": return t("已取消系统授权。");
    default: return failure(error);
  }
}

export function SkydiveBridgeCard({
  status,
  relayActive,
  busy,
  onTrustCa,
  onUntrustCa,
  onInstallRoute,
  onUninstallRoute,
  onToggleBridge,
  onCopyProxy,
  onRefresh,
}: {
  status: BridgeStatus;
  relayActive: boolean;
  busy: string;
  onTrustCa: () => void;
  onUntrustCa: () => void;
  onInstallRoute: () => void;
  onUninstallRoute: () => void;
  onToggleBridge: () => void;
  onCopyProxy: () => void;
  onRefresh: () => void;
}) {
  const locked = !!busy;
  const canEnable = status.active || (relayActive && status.caTrusted);
  const routeBadge = status.transparentRouteActive
    ? status.watchdogOutdated
      ? <CxBadge tone="warn">{t("需更新")}</CxBadge>
      : <CxBadge tone="ok">{t("已激活")}</CxBadge>
    : status.watchdogReady
      ? status.watchdogOutdated
        ? <CxBadge tone="warn">{t("需更新")}</CxBadge>
        : <CxBadge tone="ok">{t("已就绪")}</CxBadge>
      : status.watchdogInstalled
        ? <CxBadge tone="warn">{t("未就绪")}</CxBadge>
        : <CxBadge tone="neutral">{t("未安装")}</CxBadge>;
  const bridgeDetail = status.active
    ? status.transparentRouteActive
      ? status.vaultRestartRecommended
        ? t("透明路由已激活。检测到 Skydive.app 正在运行，请重启 Skydive 或新建会话以应用新路由与状态隔离。")
        : t("透明路由已激活，官方 Skydive.app 的信令请求将直接走选定中转；其余路径透明转发至官方 chatgpt.com。")
      : t("代理模式运行中：在 Clash / Surge / Proxifier 中将 Skydive 进程规则指向下方代理端口（SOCKS5 / HTTP），仅 chatgpt.com 走中转。")
    : canEnable
      ? t("前置条件已就绪，开启后将按进程分流官方 Skydive.app 信令。")
      : t("请先开启上方「本机信令服务」并完成「本地根证书」信任。");

  return <CxSection title={t("官方应用桥接")} aside={
    <button type="button" className="cx-secondary" disabled={locked} onClick={onRefresh}
      aria-label={t("刷新桥接状态")} title={t("刷新桥接状态")}>
      <RefreshCw className={busy === "bridge-load" ? "cu-spin" : ""} size={14} />
    </button>
  }>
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
        badges={routeBadge}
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
      <CxRow icon={<Network />} title={t("桥接官方 Skydive.app")}
        badges={<CxBadge tone={status.active ? "ok" : "neutral"}>{status.active ? t("已开启") : t("已关闭")}</CxBadge>}
        detail={bridgeDetail}>
        <Switch on={status.active} disabled={locked || !canEnable} pending={busy === "bridge-toggle"}
          label={t("桥接官方 Skydive.app")} onToggle={onToggleBridge} />
      </CxRow>
      {status.active && status.proxyAddr && <CxRow icon={<Globe />}
        title={status.transparentRouteActive ? t("备用本机代理（SOCKS5 / HTTP）") : t("本机代理入口（SOCKS5 / HTTP）")}
        detail={<code>{status.proxyAddr}</code>}>
        <button type="button" className="cx-secondary" disabled={locked} onClick={onCopyProxy}>
          <Copy size={14} />{t("复制代理地址")}
        </button>
      </CxRow>}
      {status.active && <CxRow icon={<Activity />} title={t("桥接流量统计")}
        badges={<CxBadge tone={status.activity.lastError ? "warn" : status.activity.answeredOffers ? "ok" : "neutral"}>
          {status.activity.lastError ? t("上次请求失败") : status.activity.answeredOffers ? t("已收到应答") : t("等待客户端")}
        </CxBadge>}
        detail={<>
          {t("已拦截连接")} {status.activity.interceptedConnections} · {t("已透传连接")} {status.activity.passthroughConnections} · {t("官方信令应答")} {status.activity.answeredOffers} · {t("失败")} {status.activity.failedOffers}
          {status.activity.lastError && <><br />{failure(status.activity.lastError)}</>}
        </>} />}
    </CxCard>
    <p className="cx-set-note">{t("将官方 Skydive.app 的 WebRTC 信令按进程分流至上方已开启的本机中转，其他浏览器与 ChatGPT 流量 L4 原始透传不解密。")}</p>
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

export function OfficialSkydiveCard({ status, busy, message, onAction, onReturn, locked }: {
  status: OfficialStatus | null;
  busy: OfficialAction | null;
  message: OfficialMessage | null;
  onAction: (action: OfficialAction) => void;
  onReturn?: () => void;
  locked?: boolean;
}) {
  return <CxSection title={t("官方 Skydive")} aside={
    <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => onAction("check")}
      aria-label={t("刷新官方应用状态")} title={t("刷新官方应用状态")}>
      <RefreshCw className={busy === "check" ? "cu-spin" : ""} size={14} />
    </button>
  }>
    <CxCard>
      <CxRow icon={<AppWindow />} title="Skydive.app"
        badges={status && <CxBadge tone={status.running ? "ok" : "neutral"}>{status.running ? t("运行中") : t("未运行")}</CxBadge>}
        detail={status
          ? [status.host, status.version, status.setupComplete ? t("已完成首次设置") : t("首次使用请在 Skydive 中完成设置")].filter(Boolean).join(" · ")
          : busy ? t("检测中…") : <span role="alert">{message?.text}</span>}>
        <button className="cx-secondary" type="button" disabled={!status || !!busy} onClick={() => onAction("settings")}>
          {t("Skydive 设置")}
        </button>
        <button className="cx-primary" type="button" disabled={!status || !!busy || locked}
          onClick={onReturn ?? (() => onAction("launch"))}>
          {busy === "launch" ? <Loader2 className="cu-spin" size={14} />
            : onReturn ? <ArrowLeftRight size={14} /> : <ExternalLink size={14} />}
          {busy === "launch" ? t("正在打开…") : onReturn ? t("切回官方应用") : t("打开 Skydive")}
        </button>
      </CxRow>
    </CxCard>
    {status && message && <p className="cx-set-note" role={message.error ? "alert" : "status"}>{message.text}</p>}
    <p className="cx-set-note">{t("官方应用开启桥接后可将信令改道至下方中转；关闭桥接或切回官方应用后立即恢复直连 OpenAI。")}</p>
  </CxSection>;
}

export function SkydivePanel() {
  const [officialStatus, setOfficialStatus] = useState<OfficialStatus | null>(null);
  const [officialBusy, setOfficialBusy] = useState<OfficialAction | null>("check");
  const [officialMessage, setOfficialMessage] = useState<OfficialMessage | null>(null);
  const officialPending = useRef<symbol | null>(null);

  const [providers, setProviders] = useState<Provider[]>([]);
  const [providerId, setProviderId] = useState("");
  const [protocol, setProtocol] = useState<Protocol>("cliProxyApi");
  const [active, setActive] = useState<Status | null>(null);
  const [bridge, setBridge] = useState<BridgeStatus | null>(null);
  const [busy, setBusy] = useState<"load" | "switch" | "probe" | "copy" | "bridge-load" | "bridge-ca" | "bridge-route" | "bridge-toggle" | "">("load");
  const [message, setMessage] = useState<{ text: string; error?: boolean } | null>(null);
  const epoch = useRef(0);
  const probe = useRef<AbortController | null>(null);
  const selected = active?.provider ?? providers.find(p => p.id === providerId);

  const runOfficial = useCallback(async (action: OfficialAction) => {
    if (officialPending.current) return;
    const current = Symbol();
    officialPending.current = current;
    setOfficialBusy(action);
    setOfficialMessage(null);
    try {
      const next = action === "check"
        ? await invoke<OfficialStatus>("skydive_official_status")
        : await invoke<OfficialStatus>("skydive_official_open", { target: action });
      if (officialPending.current !== current) return;
      setOfficialStatus(next);
      if (action === "launch" && !next.running) {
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

  async function refresh() {
    const current = ++epoch.current;
    setBusy("load");
    setMessage(null);
    try {
      const [running, bridgeNext] = await Promise.all([
        invoke<Status | null>("skydive_status"),
        invoke<BridgeStatus>("skydive_bridge_status").catch(() => null),
      ]);
      if (epoch.current !== current) return;
      setActive(running);
      if (bridgeNext) setBridge(bridgeNext);
      if (running) {
        setProtocol(running.protocol);
        setProviderId(running.provider.id);
      }
      const list = await invoke<Provider[]>("skydive_providers");
      if (epoch.current !== current) return;
      setProviders(list);
      if (running && !list.some(item => item.id === running.provider.id)) {
        setMessage({ text: t("供应商已更改或不可用，请刷新后重新选择。"), error: true });
      }
    } catch (error) {
      if (epoch.current === current) setMessage({ text: failure(error), error: true });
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
    const [next, bridgeNext] = await Promise.all([
      invoke<Status | null>("skydive_status"),
      invoke<BridgeStatus>("skydive_bridge_status").catch(() => null),
    ]);
    if (epoch.current !== current) return;
    if (active?.generation !== next?.generation) {
      await refresh();
      return;
    }
    setActive(previous => keepIfSame(previous, next));
    if (bridgeNext) setBridge(previous => keepIfSame(previous, bridgeNext));
  }, 2500, { enabled: (!!active || !!bridge?.active) && !busy, immediate: false });

  async function toggle() {
    if (busy || !selected) return;
    const current = ++epoch.current;
    setBusy("switch");
    setMessage(null);
    try {
      if (active) {
        await invoke("skydive_disable", { generation: active.generation });
        if (epoch.current !== current) return;
        setActive(null);
        await refresh();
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

  async function toggleBridge() {
    if (busy || !bridge) return;
    const current = ++epoch.current;
    setBusy("bridge-toggle");
    setMessage(null);
    try {
      const next = bridge.active
        ? await invoke<BridgeStatus>("skydive_bridge_disable")
        : active
          ? await invoke<BridgeStatus>("skydive_bridge_enable", { generation: active.generation })
          : bridge;
      if (epoch.current !== current) return;
      setBridge(next);
      if (next.active) {
        setMessage({
          text: officialStatus?.running || next.vaultRestartRecommended
            ? t("官方应用桥接已开启。检测到 Skydive.app 正在运行，请重启 Skydive 或新建会话以生效。")
            : t("官方应用桥接已开启。"),
        });
      } else {
        setMessage({
          text: officialStatus?.running
            ? t("官方应用桥接已关闭，系统路由已恢复。请重启 Skydive 或新建会话以恢复直连。")
            : t("官方应用桥接已关闭，系统路由已恢复。"),
        });
      }
    } catch (error) {
      if (epoch.current !== current) return;
      setMessage({ text: bridgeFailure(error), error: true });
      if (errorCode(error) === "connector_disabled") await refresh();
      else await refreshBridge();
    } finally {
      if (epoch.current === current) setBusy("");
    }
  }

  async function copyProxyAddr() {
    if (!bridge?.proxyAddr || busy) return;
    setBusy("copy");
    try {
      await navigator.clipboard.writeText(bridge.proxyAddr);
      setMessage({ text: t("已复制本机代理地址。") });
    } catch {
      setMessage({ text: t("复制失败，请检查剪贴板权限。"), error: true });
    } finally {
      setBusy("");
    }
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

  // 仅在启用了中转且未开启桥接（纯第三方 WebRTC 客户端模式）时将主按钮切换为「切回官方应用」；
  // 开启桥接后保留「打开 Skydive」按钮，避免用户想启动官方应用时误关桥接。
  const showReturnToOfficial = !!active && !bridge?.active;

  return <div className="cu-skydive">
    <OfficialSkydiveCard
      status={officialStatus}
      busy={officialBusy}
      message={officialMessage}
      onAction={action => void runOfficial(action)}
      onReturn={showReturnToOfficial ? () => void returnToOfficial() : undefined}
      locked={!!busy}
    />
    <CxSection title={t("Skydive 接入器")} aside={<CxBadge>{t("实验性")}</CxBadge>}>
      <CxCard>
        <CxRow icon={<Server />} title={t("中转供应商")}
          detail={selected?.origin ?? t("选择支持 Skydive 的 API Key 供应商，可独立于当前模型使用。")}>
          <AppSelect ariaLabel={t("中转供应商")} value={providerId}
            options={providers.map(item => ({ value: item.id, label: item.name, hint: item.origin }))}
            placeholder={active?.provider.name ?? t("请选择供应商")} disabled={!!busy || !!active || !providers.length}
            onChange={id => { setProviderId(id); setMessage(null); }} />
          <button className="cx-secondary" type="button" disabled={!!busy} onClick={() => void refresh()}
            aria-label={t("刷新供应商")} title={t("刷新供应商")}>
            <RefreshCw className={busy === "load" ? "cu-spin" : ""} size={14} />
          </button>
        </CxRow>
        <SkydiveProtocolRow protocol={protocol} disabled={!!busy || !!active}
          onChange={next => { setProtocol(next); setMessage(null); }} />
        <CxRow icon={<Radio />} title={t("本机信令服务")}
          badges={<CxBadge tone={active ? "ok" : "neutral"}>{active ? t("已开启") : t("已关闭")}</CxBadge>}
          detail={t("仅本次运行有效。关闭后令牌失效，已建立的媒体连接需由客户端关闭。")}>
          <Switch on={!!active} disabled={!!busy || !selected} pending={busy === "switch"}
            label={t("本机信令服务")} onToggle={() => void toggle()} />
        </CxRow>
      </CxCard>
      {!busy && !providers.length && !active && !message &&
        <p className="cx-set-note" role="status">{t("请先添加带 API Key 的 HTTPS 或本机中转供应商，再刷新列表。")}</p>}
    </CxSection>

    {bridge?.supported && <SkydiveBridgeCard
      status={bridge}
      relayActive={!!active}
      busy={busy}
      onTrustCa={() => void trustCa(true)}
      onUntrustCa={() => void trustCa(false)}
      onInstallRoute={() => void manageRoute(true)}
      onUninstallRoute={() => void manageRoute(false)}
      onToggleBridge={() => void toggleBridge()}
      onCopyProxy={() => void copyProxyAddr()}
      onRefresh={() => void refreshBridge(true)}
    />}

    {message && <p role={message.error ? "alert" : "status"} className="cx-set-note">{message.text}</p>}

    {active && <CxSection title={t("客户端接入")}>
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
    </CxSection>}
    <p className="cx-set-note">{t("API 模式和虚拟身份均可接入。中转须有上游权限；未开启官方应用桥接时，画面和操作由兼容的 WebRTC 客户端处理。")}</p>
  </div>;
}
