import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Activity, AppWindow, ArrowLeftRight, Copy, ExternalLink, KeyRound, Loader2, Radio, RefreshCw, Server } from "lucide-react";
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

function failure(error: unknown) {
  switch (error instanceof Error ? error.message : error) {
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

function officialFailure(error: unknown) {
  switch (error instanceof Error ? error.message : error) {
    case "official_unsupported": return t("官方 Skydive 需要 macOS 26 或更高版本。");
    case "official_missing": return t("未找到内置 Skydive 的桌面应用，请安装或更新 ChatGPT 后刷新。");
    case "official_unverified": return t("未能验证 ChatGPT 或 Skydive 的 OpenAI 签名，已阻止启动。");
    case "official_open_failed": return t("无法通过 ChatGPT 打开，请检查应用是否可用。");
    case "official_not_ready": return t("未检测到已完成首次设置的官方应用，已保留本机中转。");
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
    <p className="cx-set-note">{t("官方应用使用 ChatGPT 账号和套餐额度，需要账号有 Skydive 权限。它不会使用下方中转、API Key 或虚拟身份。")}</p>
  </CxSection>;
}

function OfficialSkydive({ onReturn, locked }: { onReturn?: () => void; locked: boolean }) {
  const [status, setStatus] = useState<OfficialStatus | null>(null);
  const [busy, setBusy] = useState<OfficialAction | null>("check");
  const [message, setMessage] = useState<OfficialMessage | null>(null);
  const pending = useRef<symbol | null>(null);

  const run = useCallback(async (action: OfficialAction) => {
    if (pending.current) return;
    const current = Symbol();
    pending.current = current;
    setBusy(action);
    setMessage(null);
    try {
      const next = action === "check"
        ? await invoke<OfficialStatus>("skydive_official_status")
        : await invoke<OfficialStatus>("skydive_official_open", { target: action });
      if (pending.current !== current) return;
      setStatus(next);
      if (action === "launch" && !next.running) {
        setMessage({ text: t("已请求 ChatGPT 打开 Skydive，暂未检测到进程。请确认账号权限，稍后刷新。") });
      } else if (action === "settings") {
        setMessage({ text: t("已请求 ChatGPT 打开 Skydive 设置。") });
      }
    } catch (error) {
      if (pending.current !== current) return;
      if (error !== "official_open_failed") setStatus(null);
      setMessage({ text: officialFailure(error), error: true });
    } finally {
      if (pending.current === current) {
        pending.current = null;
        setBusy(null);
      }
    }
  }, []);

  useEffect(() => {
    const check = () => void run("check");
    check();
    window.addEventListener("focus", check);
    return () => {
      pending.current = null;
      window.removeEventListener("focus", check);
    };
  }, [run]);

  return <OfficialSkydiveCard status={status} busy={busy} message={message} onAction={run}
    onReturn={onReturn} locked={locked} />;
}

export function SkydivePanel() {
  const [providers, setProviders] = useState<Provider[]>([]);
  const [providerId, setProviderId] = useState("");
  const [protocol, setProtocol] = useState<Protocol>("cliProxyApi");
  const [active, setActive] = useState<Status | null>(null);
  const [busy, setBusy] = useState<"load" | "switch" | "probe" | "copy" | "">("load");
  const [message, setMessage] = useState<{ text: string; error?: boolean } | null>(null);
  const epoch = useRef(0);
  const probe = useRef<AbortController | null>(null);
  const selected = active?.provider ?? providers.find(p => p.id === providerId);

  async function refresh() {
    const current = ++epoch.current;
    setBusy("load");
    setMessage(null);
    try {
      const running = await invoke<Status | null>("skydive_status");
      if (epoch.current !== current) return;
      setActive(running);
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
    const next = await invoke<Status | null>("skydive_status");
    if (epoch.current !== current) return;
    if (active?.generation !== next?.generation) {
      await refresh();
      return;
    }
    setActive(previous => keepIfSame(previous, next));
  }, 2500, { enabled: !!active && !busy, immediate: false });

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
      await invoke("skydive_official_open", { target: "launch", generation: active.generation });
      if (epoch.current !== current) return;
      setActive(null);
      setMessage({ text: t("官方应用正在运行，本机中转已关闭。请在官方应用中确认账号和会话状态。") });
    } catch (error) {
      if (epoch.current !== current) return;
      setMessage({ text: error === "connector_disabled" ? failure(error) : officialFailure(error), error: true });
    } finally {
      if (epoch.current === current) setBusy("");
    }
  }

  async function copy(token: boolean) {
    if (!active || busy) return;
    setBusy("copy");
    try {
      if (token) {
        // WebKit 要求从用户点击同步发起剪贴板写入，值本身可以异步取得。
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
    } catch {
      setMessage({ text: t("复制失败，请检查剪贴板权限。"), error: true });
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

  return <div className="cu-skydive">
    <OfficialSkydive key={active?.generation ?? "official"} locked={!!busy}
      onReturn={active ? () => void returnToOfficial() : undefined} />
    <CxSection title={t("Skydive 接入器")} aside={<CxBadge>{t("实验性")}</CxBadge>}>
      <CxCard>
        <CxRow icon={<Server />} title={t("中转供应商")}
          detail={selected?.origin ?? t("选择支持 Skydive 的 API Key 供应商，可独立于当前模型使用。")}>
          <AppSelect ariaLabel={t("中转供应商")} value={providerId}
            options={providers.map(item => ({ value: item.id, label: item.name, hint: item.origin }))}
            placeholder={active?.provider.name ?? t("请选择供应商")} disabled={!!busy || !!active || !providers.length}
            onChange={id => { setProviderId(id); setMessage(null); }} />
          <button className="cx-secondary" type="button" disabled={!!busy} onClick={() => void refresh()}
            aria-label={t("刷新供应商")} title={t("刷新供应商")}><RefreshCw size={14} /></button>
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

    {active && <CxSection title={t("客户端接入")}>
      <CxCard>
        <SkydiveActivityRow activity={active.activity} />
        <CxRow title={t("信令地址")} detail={<code>{active.signalingUrl}</code>}>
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
    {message && <p role={message.error ? "alert" : "status"} className="cx-set-note">{message.text}</p>}
    <p className="cx-set-note">{t("API 模式和虚拟身份均可接入。中转须有上游权限，画面和操作由兼容的 WebRTC 客户端处理。此开关不会启动官方 Skydive 应用。")}</p>
  </div>;
}
