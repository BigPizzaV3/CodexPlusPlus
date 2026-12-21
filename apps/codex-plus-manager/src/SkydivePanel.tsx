import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Activity, Copy, KeyRound, Loader2, Radio, RefreshCw, Server } from "lucide-react";
import { AppSelect } from "./AppSelect";
import { appConfirm } from "./app-dialog";
import { CxBadge, CxCard, CxRow, CxSection } from "./cx-layout";
import { Switch } from "./gateway-ui";
import { t } from "./i18n";
import { probeSkydive } from "./skydive-probe";
import "./SkydivePanel.css";

type Protocol = "cliProxyApi" | "realtimeSd" | "rawRoute";
type Provider = { id: string; name: string; origin: string };
type Status = { generation: string; baseUrl: string; provider: Provider; protocol: Protocol };
const protocols = [
  { value: "cliProxyApi", label: "CLIProxyAPI", hint: "POST /v1/skydive" },
  { value: "realtimeSd", label: "Realtime SD", hint: "POST /realtime/sd" },
  { value: "rawRoute", label: "RawRoute", hint: "POST /v1/realtime/calls" },
] satisfies { value: Protocol; label: string; hint: string }[];

function failure(error: unknown) {
  switch (error instanceof Error ? error.message : error) {
    case "provider_unavailable": return t("供应商已更改或不可用，请刷新后重新选择。");
    case "helper_unavailable": return t("本机服务启动失败，请检查本地端口是否被占用。");
    case "key_unavailable": return t("没有可用于 Skydive 的密钥，请检查凭据限制和冷却状态。");
    case "connector_disabled": return t("接入器已关闭或已重启，请刷新。");
    case "relay_unauthorized": return t("中转拒绝了供应商密钥（401）。");
    case "relay_forbidden": return t("中转拒绝访问（403），请确认上游有 Skydive 权限。");
    case "relay_unsupported": return t("中转未提供该接口，请核对所选协议。");
    case "relay_rate_limited": return t("中转已限流（429），请稍后再试。");
    case "relay_rejected_offer": return t("中转拒绝了 WebRTC 协商请求，请核对接口版本。");
    case "redirect_blocked": return t("中转要求重定向，已阻止。请使用最终服务地址。");
    case "control_failed": return t("未能建立 RawRoute 控制连接，请检查 WebSocket 支持。");
    case "webrtc_unavailable": case "h264_unavailable": return t("此窗口不支持 WebRTC 或 H.264，可用外部客户端测试。");
    case "invalid_answer": return t("中转返回的连接信息无效。");
    case "relay_timeout": case "relay_unreachable": return t("连接中转失败或超时，请检查网络和供应商代理。");
    case "peer_timeout": case "peer_failed": return t("WebRTC 数据通道未连通，请检查媒体网络。");
    default: return t("Skydive 连接失败，请检查供应商和网络。");
  }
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

  async function toggle() {
    if (busy || !selected) return;
    setBusy("switch");
    setMessage(null);
    try {
      if (active) {
        await invoke("skydive_disable");
        setActive(null);
        await refresh();
      } else {
        const status = await invoke<Status>("skydive_enable", { protocol, providerId: selected.id });
        setActive(status);
      }
    } catch (error) {
      setMessage({ text: failure(error), error: true });
    } finally {
      setBusy("");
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
        await navigator.clipboard.writeText(active.baseUrl + "/v1/skydive");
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
        signal: sdp => invoke("skydive_probe", { generation, sdp }),
        hangup: id => invoke("skydive_hangup", { generation, id }),
      }, controller.signal);
      setMessage({ text: t("WebRTC 数据通道已连通，测试连接已关闭。") });
    } catch (error) {
      if (!controller.signal.aborted) setMessage({ text: failure(error), error: true });
    } finally {
      probe.current = null;
      setBusy("");
    }
  }

  return <div className="cu-skydive">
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
        <CxRow title={t("中转协议")} detail={<code>{protocols.find(p => p.value === protocol)?.hint}</code>}>
          <AppSelect<Protocol> ariaLabel={t("中转协议")} value={protocol} options={protocols}
            disabled={!!busy || !!active} onChange={next => { setProtocol(next); setMessage(null); }} />
        </CxRow>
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
        <CxRow title={t("信令地址")} detail={<code>{active.baseUrl}/v1/skydive</code>}>
          <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void copy(false)}>
            <Copy size={14} />{t("复制地址")}
          </button>
        </CxRow>
        <CxRow icon={<KeyRound />} title={t("本机令牌")} detail={t("客户端使用 Bearer 认证。持有令牌的本机程序可消耗所选中转的额度。")}>
          <button type="button" className="cx-secondary" disabled={!!busy} onClick={() => void copy(true)}>
            <Copy size={14} />{t("复制本机令牌")}
          </button>
        </CxRow>
        <CxRow icon={<Activity />} title={t("连接测试")} detail={t("协商 H.264 视频并检查数据通道 0，完成后自动断开。")}>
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
