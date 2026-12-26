import { flowProviderSlot } from "./flow-provider-colors";
import "./flow-provider-colors.css";
/**
 * 实时请求流：托盘「流量」页签和总览共用的轮询 hook 与请求行。
 * 光点动画画在 HubTopology 上（HubOverview.tsx），这里只读取请求列表。
 */
import { useEffect, useState } from "react";
import { keepIfSame } from "./use-polling";
import { isWindowVisible, subscribeWindowVisibility } from "./window-visibility";
import { invoke } from "@tauri-apps/api/core";
import { t, tf } from "./i18n";
import { agentName, formatElapsed, formatTokens, groupDisplayName, maskAccountName, providerDisplayName, relativeTime, type GatewayPayload } from "./gateway-model";
import { AgentIcon } from "./gateway-ui";
import { clockTime, flowAgent, flowElapsed, flowStatus, returningLinks, type FlowEntry } from "./request-flow-model";
import { isAudioProcessingUnavailable } from "./request-purpose";
import "./RequestFlow.css";

/**
 * 按间隔轮询 `load_request_flow`，窗口不可见时不读。
 * 返回最近的请求（开始时间倒序），动画直接使用当前进行中的状态。
 */
export function useRequestFlow(intervalMs: number, limit = 30, includeThreadTitles = false): { entries: FlowEntry[]; loaded: boolean; failed: boolean } {
  const [entries, setEntries] = useState<FlowEntry[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    let cancelled = false;
    let running = false;
    let timer: number | undefined;
    const clearTimer = () => {
      if (timer !== undefined) {
        window.clearTimeout(timer);
        timer = undefined;
      }
    };
    const schedule = () => {
      clearTimer();
      if (cancelled || !isWindowVisible()) return;
      timer = window.setTimeout(() => {
        timer = undefined;
        void tick();
      }, intervalMs);
    };
    const tick = async () => {
      if (cancelled || running || !isWindowVisible()) return;
      running = true;
      try {
        const result = await invoke<{ status?: string; entries?: FlowEntry[] }>("load_request_flow", includeThreadTitles ? { limit, includeThreadTitles } : { limit });
        if (cancelled) return;
        if (result.status === "failed") { setFailed(true); return; }
        const next = result.entries ?? [];
        // 列表没变（没有新请求、状态也没动）就沿用旧数组，总览不用每 1.5 秒整页重渲染。
        setEntries((previous) => keepIfSame(previous, next));
        setLoaded(true);
        setFailed(false);
      } catch {
        if (!cancelled) setFailed(true);
      } finally {
        running = false;
        if (!cancelled) schedule();
      }
    };
    const unsubscribe = subscribeWindowVisibility((visible) => {
      if (visible) {
        clearTimer();
        void tick();
      } else {
        clearTimer();
      }
    });
    if (isWindowVisible()) void tick();
    return () => {
      cancelled = true;
      clearTimer();
      unsubscribe();
    };
  }, [intervalMs, limit, includeThreadTitles]);

  return { entries, loaded, failed };
}

/**
 * 一条请求（全用 span，总览里它放在可展开的按钮里）。
 * 左边一条状态竖条（进行中闪、成功绿、失败红）；中间上行是实际用的模型，下行 Agent · 供应商 · 输入/输出 token；
 * 右边上行是耗时（进行中的实时走秒），下行是多久以前。
 */
export function FlowRequestRow({ entry, payload, now = Date.now() }: { entry: FlowEntry; payload: GatewayPayload | null; now?: number }) {
  const status = flowStatus(entry);
  const agent = flowAgent(entry);
  const relay = maskAccountName(providerDisplayName(payload, entry.relayId) ?? (entry.relayName || entry.relayId || ""));
  const requested = groupDisplayName(payload, entry.model) ?? entry.model;
  const upstream = groupDisplayName(payload, entry.upstreamModel ?? "") ?? entry.upstreamModel;
  const model = upstream || requested || "—";
  const remapped = Boolean(entry.upstreamModel && entry.model && entry.upstreamModel !== entry.model);
  const when = relativeTime(entry.startedAtMs || entry.timestampMs, now);
  const tokens = entry.usage
    ? `↑${formatTokens(entry.usage.inputTokens)} ↓${formatTokens(entry.usage.outputTokens)}`
    : status === "running" && entry.estimatedOutputTokens
      ? `↓${formatTokens(entry.estimatedOutputTokens)}`
      : "";
  const failure = status === "error" ? entry.error || (entry.statusCode ? `HTTP ${entry.statusCode}` : t("失败")) : "";
  return (
    <span className="rf-row" data-status={status} title={clockTime(entry.startedAtMs || entry.timestampMs)}>
      <span className="rf-rail" />
      <span className="rf-main">
        <span className="rf-model" title={remapped ? `${requested} → ${upstream}` : model}>
          {model}
          {remapped ? <small>{tf("由 {0} 转来", [requested])}</small> : null}
        </span>
        <span className="rf-sub">
          <AgentIcon agent={agent} className="rf-agent-icon" />
          <span>{agentName(agent)}</span>
          {relay ? <><i>/</i><i className="flow-provider-mark" data-flow-provider={flowProviderSlot(entry.relayId ?? "")} aria-hidden="true" /><span title={relay}>{relay}</span></> : null}
          {tokens ? <><i>/</i><span className="rf-tokens">{tokens}</span></> : null}
        </span>
        {failure ? (
          <span className="rf-error" title={failure}>
            {isAudioProcessingUnavailable(failure) ? t("上游音频处理服务暂时不可用，请稍后重试。") : failure}
          </span>
        ) : null}
      </span>
      <span className="rf-side">
        <b>
          {status === "running" ? <i className="rf-live-dot" /> : null}
          {formatElapsed(flowElapsed(entry, now))}
        </b>
        <small>
          {status === "running"
            ? entry.phase === "retrying" ? tf("第 {0} 次尝试", [entry.attempts ?? 1])
              : returningLinks([entry]).size ? `← ${t("响应回流")}` : `→ ${t("等待响应")}`
            : `${status === "error" ? "✕" : "✓"} ${t(status === "error" ? "失败" : "成功")} · ${when.args.length ? tf(when.text, when.args) : t(when.text)}`}
        </small>
      </span>
    </span>
  );
}
