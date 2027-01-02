// 设置页：整体设置、关于与更新、Codex 设置与安装维护、网关共用服务设置。
import { appConfirm } from "./app-dialog";
import { invoke } from "@tauri-apps/api/core";
import { AlertTriangle, Copy, Download, Info, Github, ExternalLink, Play, MessageCircle, RefreshCw, Upload } from "lucide-react";
import { useEffect, useMemo, useState, type Dispatch, type ReactNode, type SetStateAction } from "react";
import { Label } from "@/components/ui/label";
import { webSearchSettingsIssue, type WebSearchSettings } from "./web-search-settings";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { CodexWslSyncSection } from "./CodexWslSyncSection";
import { CloudSyncPanel } from "./CloudSyncPanel";
import { ConfigDoctorPanel } from "./ConfigDoctorPanel";
import { Switch } from "./gateway-ui";
import { AppSelect, type AppSelectOption } from "./AppSelect";
import { DisplaySettings } from "./DisplaySettings";
import { diagnosticFacts, filterLogEntries, formatLogTime, parseLogText } from "./log-view-model";
import { TopbarActions } from "./TopbarActions";
import { ReleaseNotes } from "./ReleaseNotes";
import { hasUpdateAsset } from "./update-notification";
import { Menu, MenuItem } from "./ManagementPages";
import { getLanguage, t, tf } from "@/i18n";
import type { ThemePreference } from "./theme-mode";
import { CxBadge, CxCard, CxEmpty, CxFilters, CxRow, CxSearch, CxSection, CxStatusIcon } from "./cx-layout";
import type {
  Actions,
  AutoTakeoverResult,
  BackendSettings,
  DiagnosticsResult,
  LogsResult,
  OverviewResult,
  SettingsResult,
  TaskProgress,
  Theme,
  UpdateDownloadState,
  UpdateResult,
  WatcherResult,
} from "./app-types";
import {
  APP_LOGO_URL,
  normalizeNetworkProxyNoProxy,
  webSearchSettingsValidationMessage,
  autoTakeoverView,
  enhancementPlatform,
  healthItems,
  normalizeRetryStatusCodes,
  SettingsAutoSave,
  StatusBadge,
  statusLabel,
  stringifyError,
  TaskProgressBox,
} from "./app-shared";
import { numberInputOnChange, numberInputOnCommit } from "./clamped-number-input";
import {
  isUpstreamHeaderTimeoutDisabled,
  toggleUpstreamHeaderTimeoutDisabled,
  UPSTREAM_HEADER_TIMEOUT_DEFAULT_SECS,
  UPSTREAM_HEADER_TIMEOUT_MAX_SECS,
  UPSTREAM_HEADER_TIMEOUT_MIN_SECS,
} from "./upstream-header-timeout";
import {
  normalizeHiddenSidebarAgents,
  toggleSidebarAgentHidden,
  type ToggleableSidebarAgent,
} from "./sidebar-agents";
import { GatewayProxyProfiles } from "./network-proxy-profiles";

/** 本地服务设置里的数字框：输入中允许空值和未完成数字，失焦后再按区间收口。 */
function ClampedUnitNumberInput({
  ariaLabel,
  value,
  min,
  max,
  unit,
  onCommit,
  step = 1,
}: {
  ariaLabel: string;
  value: number;
  min: number;
  max: number;
  unit: string;
  onCommit: (next: number) => void;
  step?: number;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  return (
    <label className="gw-unit-input">
      <input
        aria-label={ariaLabel}
        max={max}
        min={min}
        onBlur={(event) => {
          const next = numberInputOnCommit(event.currentTarget.value, min, max);
          setDraft(null);
          if (next !== value) onCommit(next);
        }}
        onChange={(event) => {
          const raw = event.currentTarget.value;
          setDraft(raw);
          const next = numberInputOnChange(raw, min, max);
          if (next != null && next !== value) onCommit(next);
        }}
        step={step}
        type="number"
        value={draft ?? String(value)}
      />
      <span>{unit}</span>
    </label>
  );
}

/**
 * 新旧两套共用的本地服务设置：服务状态、请求体上限、首字等待上限。放在「网关 → 网关设置」，
 * 按网关设置的行样式排版；改的是 settings.json（随主窗口的设置一起自动保存）。
 */
export function SharedServiceSettings({
  overview,
  form,
  onFormChange,
  autoSave,
  embedded = false,
}: {
  overview: OverviewResult | null;
  form: BackendSettings;
  onFormChange: (value: BackendSettings) => void;
  /** 自动保存状态，放在第一个分组标题的右侧。 */
  autoSave?: ReactNode;
  /** 嵌在「本地服务选项」折叠区里时直接输出行，不再套外层分区与卡片。 */
  embedded?: boolean;
}) {
  // 本地服务的地址与运行状态在上面「监听地址」已经有了，这里只列协议转换与调试连接。
  const health = healthItems(overview).filter((item) => item.title === t("协议转换") || item.title === t("调试连接状态"));
  const tone = (item: (typeof health)[number]) => (["running", "connected", "ok"].includes(item.status) ? "ok" : item.ok ? undefined : "warning");
  const sharedHint = t("本地服务和旧版本地协议代理共用这些设置");
  const headerTimeoutDisabled = isUpstreamHeaderTimeoutDisabled(form.upstreamStreamHeaderTimeoutSecs);
  const connectTimeoutDisabled = form.upstreamConnectTimeoutSecs === 0;
  const timeoutPreset = form.upstreamStreamHeaderTimeoutSecs == null && form.upstreamConnectTimeoutSecs === 5 && form.upstreamStreamIdleTimeoutSecs === 300
    ? "default" : form.upstreamStreamHeaderTimeoutSecs === 600 && form.upstreamConnectTimeoutSecs === 15 && form.upstreamStreamIdleTimeoutSecs === 600
      ? "slow" : "custom";
  const connectTimeoutDescription = connectTimeoutDisabled
    ? t("协议代理和网关的模型请求 TCP/TLS 建连不设单独时限；等待上游响应头仍受上方设置约束。")
    : tf("协议代理和网关的模型请求 TCP/TLS 建连超时为 {0} 秒；响应头等待上限可在上方单独设置。", [form.upstreamConnectTimeoutSecs]);
  const rows = (
    <>
      {health.map((item) => (
        <CxRow detail={item.detail} key={item.title} title={item.title} tooltip={item.detail}>
          <CxBadge tone={tone(item) === "ok" ? "ok" : tone(item) === "warning" ? "warn" : "neutral"}>{statusLabel(item.status)}</CxBadge>
        </CxRow>
      ))}
      <CxRow
        detail={t("仅限制 Codex++ 本地代理；上游中转返回的 413 与此无关。调大会增加本地服务的内存占用。")}
        title={t("请求体上限")}
        tooltip={t("默认 128 MiB，可填 32~512。长上下文会话（1M 窗口 + 截图历史）的请求体会超过旧的 32 MiB 硬上限并触发 413；调大后本地代理处理单次请求的内存占用也会增加。保存后立即对本地代理生效；环境变量 CODEX_PLUS_MAX_HTTP_BODY_BYTES（字节）优先于本设置。此项只控制 Codex++ 本地代理，不影响上游中转自身的体积限制；若请求日志里是上游中转返回的 413，请在该供应商的「高级兼容选项」中开启「大图压缩」或「上游 Zstd 请求体压缩」，或在 Codex 中执行 /compact。")}
      >
        <ClampedUnitNumberInput
          ariaLabel={t("请求体上限")}
          max={512}
          min={32}
          onCommit={(next) => onFormChange({ ...form, helperMaxRequestBodyMib: next })}
          step={16}
          unit="MiB"
          value={form.helperMaxRequestBodyMib}
        />
      </CxRow>
      <CxRow title={t("超时预设")} detail={t("仅调整建连、响应头和流式空闲时间，不改变重试次数。下方可单独修改。")}>
        <AppSelect size="sm" ariaLabel={t("超时预设")} value={timeoutPreset}
          options={[
            { value: "default", label: t("默认"), hint: t("建连 5 秒，响应头按请求类型，流式空闲 300 秒") },
            { value: "slow", label: t("慢网络"), hint: t("建连 15 秒，响应头和流式空闲 600 秒") },
            ...(timeoutPreset === "custom" ? [{ value: "custom", label: t("自定义") }] : []),
          ]}
          onChange={(value) => {
            if (value === "custom") return;
            const slow = value === "slow";
            onFormChange({ ...form, upstreamConnectTimeoutSecs: slow ? 15 : 5,
              upstreamStreamHeaderTimeoutSecs: slow ? 600 : null, upstreamStreamIdleTimeoutSecs: slow ? 600 : 300 });
          }} />
      </CxRow>
      <CxRow
        detail={headerTimeoutDisabled
          ? connectTimeoutDisabled
            ? t("已关闭流式与非流式模型请求的响应头等待上限，也未设置单独的建连时限。")
            : tf("已关闭流式与非流式模型请求的响应头等待上限；仍保留模型请求 {0} 秒 TCP/TLS 建连超时。", [form.upstreamConnectTimeoutSecs])
          : t("关闭后不再限制流式与非流式模型请求等待上游响应头的时长；默认开启限制（流式 120 秒、非流式与压缩 600 秒）以支持自动换家。")}
        title={t("关闭模型响应头超时")}
        tooltip={connectTimeoutDisabled
          ? t("开启后等价于在 settings.json 中将 upstreamStreamHeaderTimeoutSecs 设为 0：对流式、非流式、压缩及图片模型请求不再施加响应头等待超时。建连阶段也未单独设时限。关闭后恢复内置默认或下方自定义秒数。")
          : tf("开启后等价于在 settings.json 中将 upstreamStreamHeaderTimeoutSecs 设为 0：对流式、非流式、压缩及图片模型请求不再施加响应头等待超时；仍保留协议代理和网关模型请求 {0} 秒 TCP/TLS 建连超时。关闭后恢复内置默认或下方自定义秒数。", [form.upstreamConnectTimeoutSecs])}
      >
        <Switch
          label={t("关闭模型响应头超时")}
          on={headerTimeoutDisabled}
          onToggle={() => onFormChange({
            ...form,
            upstreamStreamHeaderTimeoutSecs: toggleUpstreamHeaderTimeoutDisabled(form.upstreamStreamHeaderTimeoutSecs),
          })}
        />
      </CxRow>
      {!headerTimeoutDisabled ? (
        <CxRow
          detail={t("未修改时沿用内置默认（流式 120 秒、非流式与压缩 600 秒）；设为 120~86400 秒后同时覆盖流式与非流式模型请求，超时仍会先换其他供应商。保存后立即对本地代理生效。")}
          title={t("上游首字等待上限")}
          tooltip={connectTimeoutDisabled
            ? t("模型请求等上游返回响应头的上限（对应 settings.json 的 upstreamStreamHeaderTimeoutSecs），超时后网关报 502。未设置（null）沿用内置默认；填 0 或开启上方开关可关闭超时；正数允许 120~86400 秒。建连阶段也未单独设时限。")
            : tf("模型请求等上游返回响应头的上限（对应 settings.json 的 upstreamStreamHeaderTimeoutSecs），超时后网关报 502。未设置（null）沿用内置默认；填 0 或开启上方开关可关闭超时；正数允许 120~86400 秒。协议代理和网关的模型请求 TCP/TLS 建连超时为 {0} 秒，可在本页单独调整。", [form.upstreamConnectTimeoutSecs])}
        >
          <ClampedUnitNumberInput
            ariaLabel={t("上游首字等待上限")}
            max={UPSTREAM_HEADER_TIMEOUT_MAX_SECS}
            min={UPSTREAM_HEADER_TIMEOUT_MIN_SECS}
            onCommit={(next) => onFormChange({ ...form, upstreamStreamHeaderTimeoutSecs: next })}
            unit={t("秒")}
            value={form.upstreamStreamHeaderTimeoutSecs ?? UPSTREAM_HEADER_TIMEOUT_DEFAULT_SECS}
          />
        </CxRow>
      ) : null}
      <CxRow
        detail={connectTimeoutDescription}
        title={t("上游建连超时")}
        tooltip={t("协议代理和网关转发模型请求时的 TCP/TLS 建连超时（对应 settings.json 的 upstreamConnectTimeoutSecs），默认 5 秒，允许 0~300 秒；0 表示不单独限制建连阶段。超时会由本地代理处理，并可能触发其他供应商接手；不影响模型列表、余额等供应商辅助请求。")}
      >
        <ClampedUnitNumberInput
          ariaLabel={t("上游建连超时")}
          max={300}
          min={0}
          onCommit={(next) => onFormChange({ ...form, upstreamConnectTimeoutSecs: next })}
          unit={t("秒")}
          value={form.upstreamConnectTimeoutSecs}
        />
      </CxRow>
      <CxRow
        detail={t("等待流式响应的下一个数据块；超时后由网关按上游错误处理。默认 300 秒，可设为 30~3600 秒。")}
        title={t("流式响应空闲超时")}
        tooltip={t("流式响应相邻数据块之间允许等待的最长时间（对应 settings.json 的 upstreamStreamIdleTimeoutSecs），默认 300 秒，允许 30~3600 秒。此项只管响应头返回后的流式传输阶段。")}
      >
        <ClampedUnitNumberInput
          ariaLabel={t("流式响应空闲超时")}
          max={3600}
          min={30}
          onCommit={(next) => onFormChange({ ...form, upstreamStreamIdleTimeoutSecs: next })}
          unit={t("秒")}
          value={form.upstreamStreamIdleTimeoutSecs}
        />
      </CxRow>
    </>
  );
  if (embedded) {
    return (
      <>
        {autoSave ? <TopbarActions><span className="cx-set-autosave">{autoSave}</span></TopbarActions> : null}
        {rows}
      </>
    );
  }
  return (
    <div className="gw-shared-settings">
      {autoSave ? <TopbarActions><span className="cx-set-autosave">{autoSave}</span></TopbarActions> : null}
      <CxSection title={<span title={sharedHint}>{t("本地服务")}</span>}>
        <CxCard>{rows}</CxCard>
      </CxSection>
    </div>
  );
}

/**
 * 「请求避震」：上游出错时由 Codex++ 在本地退避重试。放在「本地服务 → 服务与接入」的本地服务选项下面，
 * 改的是 settings.json（随主窗口的设置一起自动保存）。默认关闭（#3336）；开着时只对当前这个模型退避，
 * 让位于单模型冷却（#3229）。参数默认值够用，收进折叠区，摘要里显示当前值。
 */
export function RequestRetrySettings({
  form,
  onFormChange,
}: {
  form: BackendSettings;
  onFormChange: (value: BackendSettings) => void;
}) {
  const [retryStatusInput, setRetryStatusInput] = useState("");
  const [retryStatusError, setRetryStatusError] = useState<{ message: string; common: boolean } | null>(null);
  const setRetryStatusCodes = (codes: number[]) => {
    setRetryStatusError(null);
    onFormChange({ ...form, protocolProxyAutoRetryStatusCodes: codes });
  };
  const addRetryStatusCodes = (common = false) => {
    const update = retryStatusCodeUpdate(form.protocolProxyAutoRetryStatusCodes,
      common ? COMMON_RETRY_STATUS_CODES.join(",") : retryStatusInput);
    if ("error" in update) {
      setRetryStatusError({ message: update.error, common });
      return;
    }
    setRetryStatusCodes(update.codes);
    if (!common) setRetryStatusInput("");
  };
  const retry = form.protocolProxyAutoRetry;
  const nonTransientRetryCodes = nonTransientRetryStatusCodes(form.protocolProxyAutoRetryStatusCodes);
  const retryModeLabel = form.protocolProxyAutoRetryMode === "buffered" ? t("整段缓冲") : form.protocolProxyAutoRetryMode === "streaming-legacy" ? t("流式（旧行为）") : t("流式（推荐）");
  return (
    <CxSection title={<span title={t("本地服务和旧版本地协议代理共用这些设置")}>{t("失败自动重试（请求避震）")}</span>}>
      <CxCard>
        <CxRow
          detail={retry
            ? tf("上游返回所选状态码或在流里报过载时，由 Codex++ 在本地退避后重发当前这个模型；次数用尽或累计等待达到 {0} 秒后把错误交给 Agent。", [form.protocolProxyAutoRetryTotalWaitSeconds])
            : t("默认关闭：上游出错时由 Codex 自己重试（request_max_retries / stream_max_retries）或直接报错。")}
          title={t("启用请求避震")}
          tooltip={t("开启后，经本地服务和旧版本地协议代理的请求遇到所选 HTTP 状态码、或 200 之后在流里报过载时，Codex++ 先在本地退避，再对同一个供应商的同一个模型重发；有 Retry-After 时取它和退避间隔里较长的那个。上游明说额度耗尽或登录失效、要求等待超过 30 秒、这个模型或 Key 已在冷却时不重试；聚合里还有别的候选时先换候选，最后一个才在本地退避。这是在 Codex 自己的重试之外又加的一层：重试用尽后 Codex 还会按 request_max_retries / stream_max_retries 再试，两层次数相乘。开启时建议把 Codex 的这两项保持默认或调低。")}
        >
          <Switch label={t("启用请求避震")} on={retry} onToggle={() => onFormChange({ ...form, protocolProxyAutoRetry: !retry })} />
        </CxRow>
        {retry ? (
          <details className="cx-set-disclosure">
            <summary>
              {t("重试参数")}
              <span className="cx-set-summary-hint">
                {[form.protocolProxyAutoRetryMaxAttempts === 0
                  ? t("不限次数")
                  : tf("最多 {0} 次", [form.protocolProxyAutoRetryMaxAttempts]),
                tf("累计等待上限 {0} 秒", [form.protocolProxyAutoRetryTotalWaitSeconds]),
                tf("间隔 {0} 秒", [form.protocolProxyAutoRetryIntervalSeconds]),
                retryModeLabel].join(" · ")}
              </span>
            </summary>
            <CxRow
              detail={form.protocolProxyAutoRetryMaxAttempts === 0
                ? t("不限制次数；仍受累计等待上限、可重试错误分类和取消操作约束。")
                : t("最多 20 次；次数用尽后把错误交给 Agent。")}
              title={t("最多自动重试次数")}
              tooltip={t("0 表示不限制重试次数。重试仍遵循指数退避、随机抖动、Retry-After、可重试错误分类和用户取消；累计退避等待达到下方上限后会停止。")}
            >
              <ClampedUnitNumberInput
                ariaLabel={t("最多自动重试次数")}
                max={20}
                min={0}
                onCommit={(next) => onFormChange({ ...form, protocolProxyAutoRetryMaxAttempts: next })}
                unit={t("次")}
                value={form.protocolProxyAutoRetryMaxAttempts}
              />
            </CxRow>
            <CxRow
              detail={t("只累计重试之间的退避等待，不含每次上游请求耗时；达到上限后把错误交给 Agent。范围 1～3600 秒。")}
              title={t("累计退避等待上限")}
              tooltip={t("累计计算代理每次重试前的退避等待（包括 Retry-After），不计算请求上游本身的耗时。设置范围为 1～3600 秒。")}
            >
              <ClampedUnitNumberInput
                ariaLabel={t("累计退避等待上限")}
                max={3600}
                min={1}
                onCommit={(next) => onFormChange({ ...form, protocolProxyAutoRetryTotalWaitSeconds: next })}
                unit={t("秒")}
                value={form.protocolProxyAutoRetryTotalWaitSeconds}
              />
            </CxRow>
            <CxRow detail={t("之后按 2 倍指数退避并加入 50%~100% 随机抖动，单次最长 30 秒；Retry-After 更长时按它等，超过 30 秒就不重试。")} title={t("首次重试间隔")}>
              <ClampedUnitNumberInput
                ariaLabel={t("首次重试间隔")}
                max={30}
                min={0}
                onCommit={(next) => onFormChange({ ...form, protocolProxyAutoRetryIntervalSeconds: next })}
                unit={t("秒")}
                value={form.protocolProxyAutoRetryIntervalSeconds}
              />
            </CxRow>
            <CxRow
              detail={form.protocolProxyAutoRetryMode === "buffered"
                ? t("始终由代理重试，但要等整段生成完才显示。")
                : form.protocolProxyAutoRetryMode === "streaming-legacy"
                  ? t("旧版流式行为，仅在新版有问题时使用。")
                  : t("保留实时输出；正文出现前遇到过载由代理重试。")}
              title={t("避震模式")}
              tooltip={t("流式：保留实时输出，正文提交前遇到过载由代理重试，之后交给 Codex；「首字提交延迟」为出现正文后再缓冲的时长，0 表示立即提交。整段缓冲：始终由代理重试，但要等整段生成完才显示。")}
            >
              <AppSelect
                className="cx-set-select"
                label={t("避震模式")}
                onChange={(next) => onFormChange({ ...form, protocolProxyAutoRetryMode: next })}
                options={[
                  { value: "streaming", label: t("流式（推荐）"), hint: t("保留实时输出；正文出现前遇到过载由代理重试。") },
                  { value: "streaming-legacy", label: t("流式（旧行为）"), hint: t("旧版流式行为，仅在新版有问题时使用。") },
                  { value: "buffered", label: t("整段缓冲"), hint: t("始终由代理重试，但要等整段生成完才显示。") },
                ]}
                size="sm"
                value={form.protocolProxyAutoRetryMode}
                menuWidth={300}
              />
            </CxRow>
            {form.protocolProxyAutoRetryMode === "streaming" ? (
              <CxRow detail={t("出现正文后再缓冲的时长，0 表示立即提交。")} title={t("首字提交延迟")}>
                <ClampedUnitNumberInput
                  ariaLabel={t("首字提交延迟")}
                  max={10000}
                  min={0}
                  onCommit={(next) => onFormChange({ ...form, protocolProxyAutoRetryCommitDelayMs: next })}
                  step={100}
                  unit="ms"
                  value={form.protocolProxyAutoRetryCommitDelayMs}
                />
              </CxRow>
            ) : null}
            <CxRow detail={t("命中时退避重发。默认不选；常用 429（限流）和 5xx（服务端故障）。走本地服务时 429 交给单模型冷却，不在这里重发。")} title={t("重试的 HTTP 状态码")} />
            {/* 状态码编辑不能放进 <label>：WebKit 会把点击转发给第一个按钮，一次删掉两个状态码。 */}
            <div className="cx-set-block">
              <div className="gw-retry-codes" role="group" aria-label={t("重试的 HTTP 状态码")}>
                {form.protocolProxyAutoRetryStatusCodes.map((status) => (
                  <button
                    aria-label={tf("移除 {0}", [status])}
                    className="gw-chip gw-retry-code"
                    key={status}
                    onClick={() => setRetryStatusCodes(form.protocolProxyAutoRetryStatusCodes.filter((item) => item !== status))}
                    title={t("点击移除")}
                    type="button"
                  >
                    {status} ×
                  </button>
                ))}
                <input
                  aria-describedby={retryStatusError && !retryStatusError.common ? "gw-retry-error" : undefined}
                  aria-invalid={retryStatusError != null && !retryStatusError.common}
                  aria-label={t("输入状态码后回车")}
                  className="gw-retry-input"
                  inputMode="numeric"
                  onChange={(event) => {
                    setRetryStatusInput(event.currentTarget.value);
                    setRetryStatusError(null);
                  }}
                  onKeyDown={(event) => {
                    if (event.nativeEvent.isComposing || event.keyCode === 229) return;
                    if (event.key === "Enter") {
                      event.preventDefault();
                      addRetryStatusCodes();
                    }
                  }}
                  placeholder={t("加状态码，回车")}
                  value={retryStatusInput}
                />
                <button className="cx-secondary" disabled={!retryStatusInput.trim()} onClick={() => addRetryStatusCodes()} type="button">
                  {t("添加")}
                </button>
                <button
                  className="cx-secondary"
                  disabled={COMMON_RETRY_STATUS_CODES.every((code) => form.protocolProxyAutoRetryStatusCodes.includes(code))}
                  aria-describedby={retryStatusError?.common ? "gw-retry-error" : undefined}
                  onClick={() => addRetryStatusCodes(true)}
                  type="button"
                >
                  {t("填入常用")}
                </button>
                {form.protocolProxyAutoRetryStatusCodes.length > 0 ? (
                  <button
                    className="cx-secondary"
                    onClick={() => setRetryStatusCodes([])}
                    type="button"
                  >
                    {t("清空")}
                  </button>
                ) : null}
              </div>
              {retryStatusError ? <p className="field-hint cx-set-error" id="gw-retry-error" role="alert">{retryStatusError.message}</p> : null}
              {nonTransientRetryCodes.length > 0 ? (
                <div className="hint-line enhance-service-note" data-retry-caution="non-transient-4xx" role="note">
                  <AlertTriangle aria-hidden="true" size={14} />
                  <span>
                    {tf(
                      "已包含 {0}：400/403/404/422 通常属于请求参数、权限或路由错误，重试一般无法恢复，反而会消耗重试预算并导致客户端（如 Codex 自动审批）超时。",
                      [nonTransientRetryCodes.join(", ")],
                    )}
                  </span>
                </div>
              ) : null}
            </div>
          </details>
        ) : null}
        <GatewayRequestPolicyRow />
      </CxCard>
    </CxSection>
  );
}

// 本机授权单独保存，普通设置草稿、导入和云同步不能代替风险确认。
function GatewayRequestPolicyRow() {
  const [enabled, setEnabled] = useState<boolean | null>(null);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    let active = true;
    void invoke<boolean>("gateway_request_policy_mode")
      .then((value) => { if (active) setEnabled(value === true); })
      .catch((reason) => { if (active) setError(stringifyError(reason)); });
    return () => { active = false; };
  }, []);

  async function toggle() {
    if (enabled === null || pending) return;
    setPending(true);
    try {
      const next = !enabled;
      if (next && !(await appConfirm(
        t("当前和以后启用的所有网关请求拓展都能限制并发、缩短等待时间、减少或禁止重试。限制过严可能中断对话，上游仍可能计费。请只启用可信拓展。关闭后从下一次请求起恢复原设置。"),
        { title: t("开启网关拓展开发者模式？"), confirmText: t("了解风险并开启"), danger: true },
      ))) return;
      const saved = await invoke<boolean>("gateway_request_policy_mode", { enabled: next, confirmed: next });
      setEnabled(saved === true);
      setError("");
    } catch (reason) {
      setError(stringifyError(reason));
    } finally {
      setPending(false);
    }
  }

  return (
    <CxRow
      title={t("网关拓展开发者模式")}
      detail={error || t("允许网关请求拓展限制并发、缩短等待时间、减少重试。仅在本机生效，默认关闭。")}
    >
      <Switch
        key={pending ? "confirming" : "ready"}
        label={t("网关拓展开发者模式")}
        disabled={enabled === null || pending}
        on={enabled === true}
        onToggle={() => void toggle()}
      />
    </CxRow>
  );
}

export function MaintenanceScreen({
  overview,
  launchPending,
  watcher,
  autoTakeover,
  settings,
  launchForm,
  onLaunchFormChange,
  actions,
  advanced = null,
}: {
  overview: OverviewResult | null;
  launchPending: boolean;
  watcher: WatcherResult | null;
  autoTakeover: AutoTakeoverResult | null;
  settings: SettingsResult | null;
  launchForm: { appPath: string; debugPort: string; helperPort: string };
  onLaunchFormChange: (next: { appPath: string; debugPort: string; helperPort: string }) => void;
  actions: Actions;
  /** 「高级」卡片里排在手动启动前面的内容（额外启动参数）。 */
  advanced?: ReactNode;
}) {
  const savedCodexAppPath = settings?.settings.codexAppPath ?? "";
  const takeoverOn = Boolean(settings?.settings.codexAppAutoTakeover);
  const takeover = autoTakeoverView(autoTakeover);
  return (
    <>
      {/* Codex 应用一行：识别到的路径 + 状态；换路径、清除保存的路径都在它的菜单里（原来「检查与修复」「应用路径」两节显示同一个路径三次）。 */}
      <CxSection
        aside={<button className="cx-secondary" onClick={() => void actions.checkHealth()} type="button"><RefreshCw />{t("检查")}</button>}
        id="codex-settings-check"
        title={t("应用与入口")}
      >
        <CxCard>
          <CxRow
            badges={savedCodexAppPath ? <CxBadge title={savedCodexAppPath}>{t("已手动指定")}</CxBadge> : null}
            detail={<code className="cx-set-path">{overview?.codex_app.path || savedCodexAppPath || t("未记录路径")}</code>}
            title={t("Codex 应用")}
            tooltip={t("免安装版或解包版只需要选择一次，之后从界面启动会自动复用")}
          >
            <StatusBadge status={overview?.codex_app.status} />
            <Menu>
              <MenuItem onClick={() => void actions.chooseCodexAppPath("folder")}>{t("选择应用目录")}</MenuItem>
              <MenuItem onClick={() => void actions.chooseCodexAppPath("file")}>
                {enhancementPlatform === "windows"
                  ? t("选择 Codex.exe")
                  : enhancementPlatform === "macos"
                    ? t("选择 Codex.app")
                    : t("选择可执行文件")}
              </MenuItem>
              <MenuItem danger disabled={!savedCodexAppPath} onClick={() => void actions.clearCodexAppPath()}>{t("清除保存路径")}</MenuItem>
            </Menu>
          </CxRow>
          <CxRow detail={<code className="cx-set-path">{overview?.management_shortcut.path || t("未记录路径")}</code>} title={t("Codex++ 应用入口")}>
            <StatusBadge status={overview?.management_shortcut.status} />
            <Menu>
              <MenuItem onClick={() => void actions.repairShortcuts()}>{t("修复快捷方式")}</MenuItem>
            </Menu>
          </CxRow>
        </CxCard>
      </CxSection>
      <CxSection id="codex-settings-startup" title={t("开机启动")}>
        {/* 「登录时」的两个子选项只在开启登录打开后出现；「打开时启动 Codex」对手动打开也生效，单独一行。 */}
        <CxCard className="cx-set-switches">
          <CxRow
            detail={watcher?.enabled ? t("登录系统后打开 Codex++") : t("开启后可设置登录时自动启动 Codex 或最小化到托盘。")}
            title={t("登录时自动打开")}
            tooltip={t("开启后注册系统登录项，关闭时移除；是否自动启动 Codex 由下面的独立开关决定。")}
          >
            <Switch
              disabled={!watcher}
              label={t("登录时自动打开")}
              on={Boolean(watcher?.enabled)}
              onToggle={() => void actions.setWatcherEnabled(!watcher?.enabled)}
            />
          </CxRow>
          {watcher?.enabled ? (
            <>
              <CxRow
                className="cx-set-sub"
                detail={t("只在开机登录打开时生效")}
                title={t("登录时自动启动 Codex")}
                tooltip={t("仅登录启动 Codex++ 时自动启动 Codex；手动打开 Codex++ 仍不会自动启动。")}
              >
                <Switch
                  disabled={!watcher}
                  label={t("登录时自动启动 Codex")}
                  on={Boolean(watcher?.start_codex)}
                  onToggle={() => void actions.setWatcherStartCodex(!watcher?.start_codex)}
                />
              </CxRow>
              <CxRow
                className="cx-set-sub"
                detail={t("开机登录时只留在托盘")}
                title={t("启动时自动最小化")}
                tooltip={t("仅登录启动时隐藏到托盘；手动打开 Codex++ 仍显示主窗口。")}
              >
                <Switch
                  disabled={!watcher}
                  label={t("启动时自动最小化")}
                  on={Boolean(watcher?.start_minimized)}
                  onToggle={() => void actions.setWatcherStartMinimized(!watcher?.start_minimized)}
                />
              </CxRow>
            </>
          ) : null}
          <CxRow
            detail={t("已有 Codex 会先恢复，不会重复启动")}
            title={t("打开 Codex++ 时自动启动 Codex")}
            tooltip={t("仅手动打开 Codex++ 时生效；已有 Codex 会先恢复，不会重复启动。")}
          >
            <Switch
              disabled={!watcher}
              label={t("打开 Codex++ 时自动启动 Codex")}
              on={Boolean(watcher?.start_codex_on_open)}
              onToggle={() => void actions.setWatcherStartCodexOnOpen(!watcher?.start_codex_on_open)}
            />
          </CxRow>
        </CxCard>
      </CxSection>
      <CxSection id="codex-settings-takeover" title={t("自动接管官方 App")}>
        <CxCard className="cx-set-switches">
          <CxRow
            detail={t("你自己双击启动官方 App 时，Codex++ 自动接管并注入增强")}
            title={t("开启自动接管")}
            tooltip={`${t("开启后，你自己启动官方 App 时 Codex++ 会自动接管。官方 App 已在运行且没有调试端口时，会先退出再带参数重开（可能中断正在进行的操作）。")}\n${t("仅在 Codex++ 正在运行时生效；建议同时开启上面的「开机打开 Codex++」。")}`}
          >
            <Switch
              label={t("开启自动接管")}
              on={takeoverOn}
              onToggle={() => void actions.setAutoTakeover(!takeoverOn)}
            />
          </CxRow>
          {takeoverOn ? (
            <CxRow
              badges={<StatusBadge status={takeover.status} label={takeover.label} />}
              detail={takeover.detail}
              title={t("接管状态")}
              tooltip={t("仅在 Codex++ 正在运行时生效；需要重启官方 App 时会自动重启。")}
            >
              <button className="cx-secondary" onClick={() => void actions.takeOverNow()} type="button">{t("立即接管")}</button>
              <Menu>
                <MenuItem onClick={() => void actions.pauseAutoTakeover()}>{t("本次不接管")}</MenuItem>
                <MenuItem onClick={() => void actions.refreshAutoTakeover()}>{t("刷新状态")}</MenuItem>
              </Menu>
            </CxRow>
          ) : null}
        </CxCard>
      </CxSection>
      {/* WSL 只在 Windows 上有：工作位置选 WSL 时 WSL 侧是另一份 CODEX_HOME（#3235）。 */}
      {enhancementPlatform === "windows" ? <CodexWslSyncSection /> : null}
      <CxSection id="codex-settings-manual-launch" title={t("高级")}>
        <CxCard>
          {advanced}
          {/* 给少数人用：用别的路径或端口启动一次。默认收起。 */}
          <details className={`cx-set-disclosure ${advanced ? "" : "cx-set-disclosure-first"}`.trim()}>
            <summary>{t("手动启动")}<span className="cx-set-summary-hint">{t("应用路径留空时使用已保存路径；没有保存路径时使用自动探测")}</span></summary>
            <CxRow title={t("应用路径覆盖")}>
              <Input
                aria-label={t("应用路径覆盖")}
                className="cx-set-input-wide"
                value={launchForm.appPath}
                onChange={(event) => onLaunchFormChange({ ...launchForm, appPath: event.currentTarget.value })}
                placeholder={savedCodexAppPath || (enhancementPlatform === "windows"
                  ? t("例如 C:\\Program Files\\WindowsApps\\OpenAI.Codex...\\app")
                  : enhancementPlatform === "macos"
                    ? t("例如 /Applications/Codex.app")
                    : t("例如 /usr/lib/chatgpt 或 ~/.nix-profile/bin/chatgpt"))}
              />
            </CxRow>
            <CxRow title={t("Debug 端口")}>
              <Input
                aria-label={t("Debug 端口")}
                className="cx-set-input-port"
                value={launchForm.debugPort}
                onChange={(event) => onLaunchFormChange({ ...launchForm, debugPort: event.currentTarget.value })}
              />
            </CxRow>
            <CxRow title={t("Helper 端口")}>
              <Input
                aria-label={t("Helper 端口")}
                className="cx-set-input-port"
                value={launchForm.helperPort}
                onChange={(event) => onLaunchFormChange({ ...launchForm, helperPort: event.currentTarget.value })}
              />
            </CxRow>
            <div className="cx-set-footer">
              <button className="cx-secondary" onClick={() => void actions.saveManualCodexAppPath()} type="button">{t("保存为默认路径")}</button>
              <button className="cx-primary" disabled={launchPending} onClick={() => void actions.launch()} type="button"><Play />{t("启动 Codex")}</button>
            </div>
          </details>
        </CxCard>
      </CxSection>
    </>
  );
}

export function AboutScreen({
  sections,
  overview,
  update,
  updateSettingsPending,
  updateDownload = null,
  updateInstallProgress,
  logs,
  diagnostics,
  actions,
  form,
  onFormChange,
}: {
  /** 当前显示的设置分类里的卡片 id；其余卡片不渲染。 */
  sections: string[];
  form: BackendSettings;
  onFormChange: (value: BackendSettings) => void;
  overview: OverviewResult | null;
  update: UpdateResult | null;
  /** 后端从磁盘读取通道和下载源，自动保存完成后才能按新偏好检查和安装。 */
  updateSettingsPending: boolean;
  /** 后台下载更新的状态（「有可用更新时自动下载」）。 */
  updateDownload?: UpdateDownloadState | null;
  updateInstallProgress: TaskProgress;
  logs: LogsResult | null;
  diagnostics: DiagnosticsResult | null;
  actions: Actions;
}) {
  const version = overview?.current_version ?? update?.currentVersion ?? "-";
  const portableUrl = update?.portableReleaseUrl;
  const openUrl = (url: string) => void actions.openExternalUrl(url);
  const shown = (id: string) => sections.includes(id);
  return (
    <>
      {shown("app-settings-update") ? <div className="cx-set-group" id="app-settings-update">
        <CxSection>
          <CxCard>
            {/* 一行摘要 + 一个操作：有新版本时主按钮是「安装」（已在后台下好）或「下载并安装」，检查更新退到旁边。 */}
            {(() => {
              const latest = update?.updateAvailable ? update.latestVersion ?? "" : "";
              const installable = Boolean(latest) && hasUpdateAsset(update);
              const download = installable && updateDownload?.version === latest ? updateDownload : null;
              const ready = installable && (update?.downloaded === true || download?.state === "ready");
              const downloading = !ready && download?.state === "downloading";
              const detail = () => {
                if (!latest) return update?.latestVersion ? t("已是最新版本") : t("尚未检查更新");
                if (portableUrl) return t("当前为 Windows 便携版。请下载对应架构的 ZIP，退出 Codex++ 后解压覆盖当前目录。");
                if (!installable) return t("此版本暂未提供适用于当前系统的安装包。");
                if (ready) return update?.autoRestart
                  ? t("新版本已下载，点「安装」更新；安装时 Codex++ 会关闭并自动重启")
                  : t("新版本已下载，点「安装」后 Codex++ 会关闭。请完成安装后重新打开 Codex++。");
                if (downloading) return download?.percent != null
                  ? tf("正在后台下载 {0}%，下完不会自动安装", [Math.round(download.percent)])
                  : t("正在后台下载，下完不会自动安装");
                return download?.state === "failed"
                  ? t("后台下载没成功，点「下载并安装」重试")
                  : t("从 GitHub Release 下载安装包更新");
              };
              return (
                <CxRow
                  badges={latest ? <><CxBadge tone="ok">{ready ? tf("{0} 已下载", [latest]) : tf("有新版本 {0}", [latest])}</CxBadge>{update?.prerelease ? <CxBadge tone="warn">Beta</CxBadge> : null}</> : null}
                  detail={<>{detail()}{installable && update?.assetName ? ` · ${update.assetName}` : ""}</>}
                  icon={<img alt="" src={APP_LOGO_URL} />}
                  title={`Codex++ ${version}`}
                  tooltip={download?.state === "failed" ? download.message : undefined}
                >
                  <button className="cx-secondary" disabled={updateSettingsPending || updateInstallProgress.active} onClick={() => void actions.checkUpdate()} type="button"><RefreshCw />{t("检查更新")}</button>
                  {latest && portableUrl ? (
                    <button className="cx-primary" disabled={updateSettingsPending} onClick={() => openUrl(portableUrl)} type="button">
                      <Download />{t("前往发布页")}
                    </button>
                  ) : latest ? (
                    <button className="cx-primary" disabled={!installable || updateSettingsPending || updateInstallProgress.active} onClick={() => void actions.performUpdate()} type="button">
                      <Download />
                      {updateInstallProgress.active ? t("正在安装…") : ready ? t("安装") : t("下载并安装")}
                    </button>
                  ) : null}
                </CxRow>
              );
            })()}
            {/* 改的是设置草稿，由同页 GlobalSettingsScreen 的自动保存落盘（#1272）。 */}
            <CxRow
              detail={t("打开时及运行期间每隔几小时检查一次")}
              title={t("启动时自动检查更新")}
              tooltip={t("打开 Codex++ 时及运行期间每隔几小时在后台检查新版本并提示。关闭后不再自动检查，仍可随时点「检查更新」。")}
            >
              <Switch label={t("启动时自动检查更新")} on={form.updateAutoCheck !== false} onToggle={() => onFormChange({ ...form, updateAutoCheck: form.updateAutoCheck === false })} />
            </CxRow>
            {!portableUrl ? <CxRow
              detail={t("在后台把安装包下好，但不安装；点「安装」才更新")}
              title={t("有可用更新时自动下载")}
              tooltip={t("检查到新版本后，在后台下载安装包并校验，下好后这里和侧栏会提示「安装」。不会自动安装，也不会重启 Codex++。")}
            >
              <Switch label={t("有可用更新时自动下载")} on={form.updateAutoDownload !== false} onToggle={() => onFormChange({ ...form, updateAutoDownload: form.updateAutoDownload === false })} />
            </CxRow> : null}
            <CxRow
              detail={t("稳定通道仅推送正式版本；预发布通道可提前体验 Beta / RC 测试版")}
              title={t("更新通道")}
            >
              <AppSelect
                ariaLabel={t("更新通道")}
                disabled={updateInstallProgress.active}
                onChange={(value) => onFormChange({ ...form, updateChannel: value === "beta" ? "beta" : "" })}
                options={[
                  { value: "stable", label: t("稳定通道（推荐）") },
                  { value: "beta", label: t("预发布通道（Beta）") },
                ]}
                size="sm"
                value={form.updateChannel === "beta" ? "beta" : "stable"}
              />
            </CxRow>
            {!portableUrl ? <CxRow
              detail={t("留空使用 GitHub 官方直连；填 https:// 镜像前缀或含 {url} 模板可加速下载。安装包始终对照官方 SHA256SUMS.txt 校验，不通过将拒绝安装")}
              title={t("安装包下载源（可选）")}
            >
              <Input
                aria-label={t("安装包下载源（可选）")}
                className="cx-set-input"
                disabled={updateInstallProgress.active}
                onChange={(event) => onFormChange({ ...form, updateDownloadMirror: event.currentTarget.value })}
                placeholder="https://gh-proxy.com/"
                spellCheck={false}
                value={form.updateDownloadMirror ?? ""}
              />
            </CxRow> : null}
            {update?.updateAvailable && update.releaseSummary ? (
              <details className="app-update-notes cx-set-disclosure">
                <summary>{tf("{0} 更新说明", [update.latestVersion ?? ""])}</summary>
                <div className="cx-set-block"><ReleaseNotes markdown={update.releaseSummary} onOpenUrl={openUrl} /></div>
              </details>
            ) : null}
          </CxCard>
          {!portableUrl ? <TaskProgressBox completedTitle={t("上次更新结果")} progress={updateInstallProgress} title={t("安装包更新进度")} /> : null}
        </CxSection>
      </div> : null}
      {shown("app-settings-about") ? <div className="cx-set-group" id="app-settings-about">
        <CxSection>
          <CxCard>
            <CxRow detail={t("本地 Codex 增强、管理工具和安装包维护")} icon={<img alt="" src={APP_LOGO_URL} />} title={`Codex++ ${version}`} />
            <CxRow title={t("Codex 版本")}>
              <span className="cx-set-value">{overview?.codex_version ?? t("未检测到")}</span>
            </CxRow>
            <CxRow detail="github.com/BigPizzaV3/CodexPlusPlus" onClick={() => openUrl("https://github.com/BigPizzaV3/CodexPlusPlus")} title={t("项目地址")}>
              <ExternalLink aria-hidden="true" className="cx-set-chevron" />
            </CxRow>
          </CxCard>
        </CxSection>
        <CxSection title={t("反馈与社区")}>
          <CxCard>
            <CxRow detail={t("在 GitHub Issues 报告问题或提建议")} icon={<Github />} onClick={() => openUrl("https://github.com/BigPizzaV3/CodexPlusPlus/issues")} title={t("反馈问题")}>
              <ExternalLink aria-hidden="true" className="cx-set-chevron" />
            </CxRow>
            <CxRow detail="discord.gg/y96kX7A76v" icon={<MessageCircle />} onClick={() => openUrl("https://discord.gg/y96kX7A76v")} title="Discord">
              <ExternalLink aria-hidden="true" className="cx-set-chevron" />
            </CxRow>
            <CxRow detail="t.me/CodexPlusPlus" icon={<MessageCircle />} onClick={() => openUrl("https://t.me/CodexPlusPlus")} title="Telegram">
              <ExternalLink aria-hidden="true" className="cx-set-chevron" />
            </CxRow>
          </CxCard>
        </CxSection>
      </div> : null}
      {shown("app-settings-logs") ? <div className="cx-set-group" id="app-settings-logs"><LogsPanel logs={logs} actions={actions} /></div> : null}
      {shown("app-settings-diagnostics") ? <div className="cx-set-group" id="app-settings-diagnostics"><DiagnosticsPanel diagnostics={diagnostics} actions={actions} /></div> : null}
    </>
  );
}

function validLaunchProxy(value: string) {
  if (!value) return true;
  const match = /^https?:\/\/[a-zA-Z0-9._:[\]-]+:(\d+)$/.exec(value);
  if (!match || Number(match[1]) < 1) return false;
  return URL.canParse(value);
}

export function validNetworkProxy(value: string) {
  if (!value.trim()) return false;
  try {
    const url = new URL(value);
    if (!["http:", "https:", "socks4:", "socks4a:", "socks5:", "socks5h:"].includes(url.protocol)) return false;
    if (!url.hostname || (url.pathname && url.pathname !== "/") || url.search || url.hash) return false;
    return true;
  } catch {
    return false;
  }
}

export function validNetworkProxyExclusions(value: string) {
  return normalizeNetworkProxyNoProxy(value)
    .split(",")
    .filter(Boolean)
    .every((entry) => entry.length <= 512 && !/[\s\u0000-\u001f]/.test(entry));
}

/// Codex++ 自身网络请求的全局代理。供应商独立代理与「Codex 启动代理」不在这里改。
export function NetworkProxySettings({ form, onFormChange }: {
  form: BackendSettings;
  onFormChange: Dispatch<SetStateAction<BackendSettings>>;
}) {
  const [urlDraft, setUrlDraft] = useState<string | null>(null);
  const [noProxyDraft, setNoProxyDraft] = useState<string | null>(null);
  const [modeDraft, setModeDraft] = useState<"system" | "direct" | "custom" | null>(null);
  const [urlError, setUrlError] = useState(false);
  const [noProxyError, setNoProxyError] = useState(false);
  const savedMode = form.networkProxyMode ?? "system";
  const mode = modeDraft ?? savedMode;
  const url = form.networkProxyUrl ?? "";
  const noProxy = form.networkProxyNoProxy ?? "";
  return (
    <>
      <CxSection title={t("代理模式")}>
        <CxCard>
          <CxRow
            detail={t("Codex++ 更新、市场、Skills 与远程控制等自身联网请求使用此设置。供应商独立代理和 Codex 启动代理仍优先。")}
            title={t("网络代理")}
            tooltip={t("跟随系统会沿用系统代理及代理环境变量；直连会忽略所有这些设置；自定义代理对 Codex++ 的公共 HTTP 请求生效，保存后下一次请求即使用新配置。")}
          >
            <AppSelect
              ariaLabel={t("代理模式")}
              className="cx-set-select"
              onChange={(next) => {
                if (next === "custom" && !url) {
                  setModeDraft("custom");
                  return;
                }
                setModeDraft(null);
                setUrlError(false);
                onFormChange((current) => ({ ...current, networkProxyMode: next }));
              }}
              options={[
                { value: "system", label: t("跟随系统") },
                { value: "direct", label: t("直连") },
                { value: "custom", label: t("自定义代理") },
              ]}
              size="sm"
              value={mode}
            />
          </CxRow>
          {mode === "custom" ? (
            <>
              <div className="cx-set-block">
                <Label className="field">
                  <span>{t("代理地址")}</span>
                  <Input
                    aria-label={t("代理地址")}
                    aria-invalid={urlError}
                    autoComplete="off"
                    placeholder="http://127.0.0.1:7890 / socks5h://127.0.0.1:1080"
                    spellCheck={false}
                    value={urlDraft ?? url}
                    onChange={(event) => {
                      setUrlDraft(event.currentTarget.value);
                      setUrlError(false);
                    }}
                    onBlur={(event) => {
                      const value = event.currentTarget.value.trim();
                      if (!validNetworkProxy(value)) {
                        setUrlError(true);
                        return;
                      }
                      setUrlDraft(null);
                      setModeDraft(null);
                      onFormChange((current) => ({
                        ...current,
                        networkProxyMode: current.networkProxyMode === "custom" ? "custom" : mode === "custom" ? "custom" : current.networkProxyMode,
                        networkProxyUrl: value,
                      }));
                    }}
                    onKeyDown={(event) => {
                      if (event.key === "Enter") event.currentTarget.blur();
                    }}
                  />
                </Label>
                <p className="field-hint">
                  {t("支持 http://、https://、socks4://、socks4a://、socks5:// 与 socks5h://。socks5h 会让代理解析域名；可包含用户名和密码。")}
                </p>
                {urlError ? <p className="field-hint cx-set-error" role="alert">
                  {t("代理地址未保存。请填写受支持协议、主机名（或 IP）和端口，不要带路径或查询参数。")}
                </p> : null}
              </div>
              <div className="cx-set-block">
                <Label className="field">
                  <span>{t("不使用代理的地址")}</span>
                  <Input
                    aria-label={t("不使用代理的地址")}
                    aria-invalid={noProxyError}
                    autoComplete="off"
                    placeholder="localhost,127.0.0.1,.internal.example,10.0.0.0/8"
                    spellCheck={false}
                    value={noProxyDraft ?? noProxy}
                    onChange={(event) => {
                      setNoProxyDraft(event.currentTarget.value);
                      setNoProxyError(false);
                    }}
                    onBlur={(event) => {
                      const raw = event.currentTarget.value;
                      if (!validNetworkProxyExclusions(raw)) {
                        setNoProxyError(true);
                        return;
                      }
                      const value = normalizeNetworkProxyNoProxy(raw);
                      setNoProxyDraft(null);
                      if (value !== noProxy) onFormChange((current) => ({ ...current, networkProxyNoProxy: value }));
                    }}
                    onKeyDown={(event) => {
                      if (event.key === "Enter") event.currentTarget.blur();
                    }}
                  />
                </Label>
                <p className="field-hint">
                  {t("逗号分隔；支持主机名、域名、IP 与 CIDR。回环地址始终直连，无需重复填写。")}
                </p>
                {noProxyError ? <p className="field-hint cx-set-error" role="alert">
                  {t("排除列表未保存。请用逗号分隔，每项不能含空格或控制字符。")}
                </p> : null}
              </div>
            </>
          ) : null}
        </CxCard>
      </CxSection>
    </>
  );
}

/// Codex 的启动选项：设置模式「Codex」分类（agentSettings）里，维护页最后「高级」卡片的内容。
/// 应用级选项在整体设置里，见 [GlobalSettingsScreen]。
export function AgentSettingsScreen({
  dirty,
  form,
  onFormChange,
  actions,
}: {
  dirty: boolean;
  form: BackendSettings;
  onFormChange: (value: BackendSettings) => void;
  actions: Actions;
}) {
  const count = form.codexExtraArgs.length;
  // 编辑中不触发自动保存，避免暂时不完整的地址覆盖上次设置。
  const [proxyDraft, setProxyDraft] = useState<string | null>(null);
  const [proxyError, setProxyError] = useState(false);
  return (
    <>
      <TopbarActions><SettingsAutoSave className="cx-set-autosave" dirty={dirty} form={form} actions={actions} /></TopbarActions>
      <CxRow
        detail={t("启动 Codex 时跳过云端会话连接（设置 CODEX_APP_SERVER_FORCE_CLI=1），解决纯 API / 未登录 ChatGPT 模式下打开设置触发高频重连卡死。重启 Codex 后生效。")}
        title={t("跳过云会话连接")}
      >
        <Switch
          label={t("跳过云会话连接")}
          on={Boolean(form.codexAppSkipCloudSession)}
          onToggle={() => onFormChange({ ...form, codexAppSkipCloudSession: !form.codexAppSkipCloudSession })}
        />
      </CxRow>
      <CxRow
        title={t("Codex 启动代理")}
        detail={t("仅用于从 Codex++ 启动的 Codex 及其子进程。填写可用的 HTTP(S) 代理地址，留空沿用原网络设置。完全退出并重新启动 Codex 后生效。")}
      >
        <Input
          aria-label={t("Codex 启动代理")}
          aria-invalid={proxyError}
          className="cx-set-input"
          placeholder="http://proxy.example:8080"
          spellCheck={false}
          value={proxyDraft ?? form.codexLaunchProxy ?? ""}
          onChange={event => {
            setProxyDraft(event.currentTarget.value);
            setProxyError(false);
          }}
          onKeyDown={event => {
            if (event.key === "Enter") event.currentTarget.blur();
          }}
          onBlur={event => {
            const value = event.currentTarget.value.trim().replace(/\/$/, "");
            if (!validLaunchProxy(value)) {
              setProxyError(true);
              return;
            }
            setProxyDraft(null);
            if (value !== form.codexLaunchProxy) onFormChange({ ...form, codexLaunchProxy: value });
          }}
        />
      </CxRow>
      {proxyError ? <p className="field-hint cx-set-error" role="alert">
        {t("代理未保存。请填写 http://主机:端口 或 https://主机:端口，不含账号、密码或路径。")}
      </p> : null}
      {enhancementPlatform === "windows" && (
        <CxRow
          title={t("浏览器工具代理增强")}
          detail={t("让浏览器工具优先使用 Codex 启动代理，未填写时沿用环境或系统代理。完全退出 Codex 后从 Codex++ 重新启动生效。")}
        >
          <Switch
            label={t("浏览器工具代理增强")}
            on={Boolean(form.codexBrowserProxyEnabled)}
            onToggle={() => onFormChange({ ...form, codexBrowserProxyEnabled: !form.codexBrowserProxyEnabled })}
          />
        </CxRow>
      )}
      {/* 放在「高级」卡片里，默认收起；填了参数时标题旁显示条数，不用展开也知道有没有设。 */}
      <details className="cx-set-disclosure" open={count > 0 || undefined}>
        <summary>
          {t("额外启动参数")}
          <span className="cx-set-summary-hint">{count ? tf("已设 {0} 个", [count]) : t("启动 Codex App 时追加的命令行参数")}</span>
        </summary>
        <CxRow detail={t("每行一个参数，例如 --force_high_performance_gpu。不需要填写 open 或 --args。")} title={t("额外参数")} tooltip={t("启动 Codex App 时追加到默认 CDP 参数后。留空则保持默认启动行为。")} />
        <div className="cx-set-block">
          <Textarea
              aria-label={t("Codex 启动参数")}
              className="launch-args-input"
              placeholder="--force_high_performance_gpu"
              spellCheck={false}
              value={codexExtraArgsToInput(form.codexExtraArgs)}
              onChange={(event) =>
                onFormChange({
                  ...form,
                  codexExtraArgs: inputToCodexExtraArgs(event.currentTarget.value),
                })
              }
            />
        </div>
      </details>
    </>
  );
}

/// 托盘快捷面板开关。值仍存在 gateway.json 的 `trayPanel`（老版本在网关设置里改过的选择照样有效），
/// 由后端命令读写，后端同时更新托盘行为和内存缓存。
/** 设置页里直接读写后端的一个开关（托盘快捷面板、轻量模式）：读不到时按默认值回退并报错。 */
function useBackendToggle(readCommand: string, writeCommand: string, defaultValue: boolean) {
  const [enabled, setEnabled] = useState<boolean | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    let cancelled = false;
    void invoke<boolean>(readCommand)
      .then((value) => { if (!cancelled) setEnabled(Boolean(value)); })
      .catch((failure) => {
        if (!cancelled) {
          setEnabled(defaultValue);
          setError(stringifyError(failure));
        }
      });
    return () => { cancelled = true; };
  }, [readCommand, defaultValue]);
  const toggle = async () => {
    if (enabled === null || saving) return;
    setSaving(true);
    setError("");
    try {
      setEnabled(await invoke<boolean>(writeCommand, { enabled: !enabled }));
    } catch (failure) {
      setError(stringifyError(failure));
    } finally {
      setSaving(false);
    }
  };
  return { enabled, saving, error, toggle };
}


/// 整体设置页（最左侧齿轮）。
///
/// 只放与当前 Agent 无关的应用级选项，内容不随 Agent 切换而变。
/// Agent 专属选项放在各 Agent 菜单的「设置」里，见 [AgentSettingsScreen]。
export function GlobalSettingsScreen({
  sections,
  dirty,
  form,
  onFormChange,
  settings,
  theme,
  themePreference,
  actions,
  onOpenSetup,
  onOpenTour,
}: {
  /** 当前显示的设置分类里的卡片 id；其余卡片不渲染。 */
  sections: string[];
  /** 重新走一遍启动引导（三步向导）。 */
  onOpenSetup: () => void;
  /** 只看侧栏各入口的导览。 */
  onOpenTour: () => void;
  dirty: boolean;
  form: BackendSettings;
  onFormChange: Dispatch<SetStateAction<BackendSettings>>;
  settings: SettingsResult | null;
  theme: Theme;
  themePreference: ThemePreference;
  actions: Actions;
  onOpenAgentSettings: () => void;
}) {
  const settingsPath = settings?.settings_path ?? "";
  const shown = (id: string) => sections.includes(id);
  const trayPanel = useBackendToggle("tray_panel_enabled", "set_tray_panel_enabled", true);
  const lightweight = useBackendToggle("lightweight_mode_enabled", "set_lightweight_mode_enabled", false);
  const hiddenAgentSet = useMemo(
    () => new Set(normalizeHiddenSidebarAgents(form.hiddenSidebarAgents)),
    [form.hiddenSidebarAgents],
  );
  const sidebarAgentOptions: Array<{ id: ToggleableSidebarAgent; label: string; detail: string }> = [
    { id: "codex", label: "Codex", detail: t("连接与供应商、拓展、插件、微信连接与多开") },
    { id: "claude", label: "Claude Code", detail: t("命令行版供应商配置与本地服务接入") },
    { id: "claude-desktop", label: "Claude Desktop", detail: t("桌面版供应商配置、Desktop 增强与拓展") },
  ];
  const visibleAgentCount = sidebarAgentOptions.filter((item) => !hiddenAgentSet.has(item.id)).length;
  const themeOptions: AppSelectOption<ThemePreference>[] = [
    { value: "system", label: t("跟随系统") },
    { value: "light", label: t("浅色") },
    { value: "dark", label: t("深色") },
  ];
  // 参照 Cursor 设置页：页面标题就是分类名，每节一个卡片外的小标题 + 一张行卡片；
  // 说明只写一行，长说明放悬停提示。自动保存状态挂到标题栏，只在保存中 / 出错时出现。
  return (
    <>
      <TopbarActions><SettingsAutoSave className="cx-set-autosave" dirty={dirty} form={form} actions={actions} /></TopbarActions>
      {shown("app-settings-general") ? <div className="cx-set-group" id="app-settings-general">
        <CxSection title={t("外观")}>
          <CxCard>
            <CxRow
              title={t("界面主题")}
              detail={themePreference === "system"
                ? tf("跟随系统外观，当前为{0}模式。", [theme === "dark" ? t("深色") : t("浅色")])
                : tf("当前为{0}模式。", [theme === "dark" ? t("深色") : t("浅色")])}
            >
              <AppSelect ariaLabel={t("界面主题")} className="cx-set-select" onChange={(value) => actions.setThemePreference(value)} options={themeOptions} size="sm" value={themePreference} />
            </CxRow>
            <DisplaySettings />
          </CxCard>
        </CxSection>
        <CxSection title={t("显示的 Agent")}>
          <CxCard>
            {sidebarAgentOptions.map((agent) => {
              const visible = !hiddenAgentSet.has(agent.id);
              const isLastVisible = visible && visibleAgentCount <= 1;
              return (
                <CxRow
                  detail={isLastVisible ? t("至少保留一个显示的 Agent") : agent.detail}
                  key={agent.id}
                  title={agent.label}
                >
                  <Switch
                    disabled={isLastVisible}
                    label={tf("显示 {0}", [agent.label])}
                    on={visible}
                    onToggle={() => {
                      onFormChange((current) => {
                        const currentlyHidden = normalizeHiddenSidebarAgents(current.hiddenSidebarAgents).includes(agent.id);
                        const next = toggleSidebarAgentHidden(current.hiddenSidebarAgents, agent.id, currentlyHidden);
                        return next ? { ...current, hiddenSidebarAgents: next } : current;
                      });
                    }}
                  />
                </CxRow>
              );
            })}
          </CxCard>
        </CxSection>
        <CxSection title={t("窗口与托盘")}>
          <CxCard>
            <CxRow
              detail={trayPanel.error
                ? <span className="cx-set-error" role="alert">{trayPanel.error}</span>
                : t("单击托盘图标查看状态、启动 Codex、切换供应商")}
              title={t("点击托盘图标弹出快捷面板")}
              tooltip={t("面板里能看 Codex 状态、一键启动或重启、切换供应商、看用量，本地服务用户还能给各 Agent 换模型。右键仍是原来的菜单，双击打开主窗口；关掉恢复原来的点击行为。")}
            >
              <Switch disabled={trayPanel.enabled === null || trayPanel.saving} label={t("点击托盘图标弹出快捷面板")} on={trayPanel.enabled ?? true} onToggle={() => void trayPanel.toggle()} />
            </CxRow>
            <CxRow
              detail={lightweight.error
                ? <span className="cx-set-error" role="alert">{lightweight.error}</span>
                : t("后台服务照常运行，再次打开时重新加载界面")}
              title={t("关闭窗口后释放界面内存")}
              tooltip={t("关闭主窗口时连同界面一起释放，后台服务、本地服务和托盘照常运行，从托盘再打开时重新加载界面。未保存的编辑内容会丢失；关掉则关闭窗口时只隐藏。")}
            >
              <Switch disabled={lightweight.enabled === null || lightweight.saving} label={t("关闭窗口后释放界面内存")} on={lightweight.enabled ?? false} onToggle={() => void lightweight.toggle()} />
            </CxRow>
          </CxCard>
        </CxSection>
        <CxSection title={t("入门")}>
          <CxCard>
            <CxRow detail={t("重新走一遍：连接模型、启动 Codex。")} title={t("启动引导")}>
              <button className="cx-secondary" onClick={onOpenSetup} type="button">{t("重新打开引导")}</button>
            </CxRow>
            <CxRow detail={t("半分钟认识侧栏上的各个入口。")} title={t("界面导览")}>
              <button className="cx-secondary" onClick={onOpenTour} type="button">{t("开始导览")}</button>
            </CxRow>
          </CxCard>
        </CxSection>
      </div> : null}
      {shown("app-settings-proxy") ? <div className="cx-set-group" id="app-settings-proxy">
        <NetworkProxySettings form={form} onFormChange={onFormChange} />
        <GatewayProxyProfiles notify={(title, message, status) => actions.showMessage(title, message, status)} />
      </div> : null}
      {shown("app-settings-doctor") ? <ConfigDoctorPanel /> : null}
      {shown("app-settings-config") ? <div className="cx-set-group" id="app-settings-config">
        <CxSection title={t("配置备份与迁移")}>
          <CxCard>
            <CxRow detail={t("包含供应商 API Key 等敏感信息，请妥善保管")} title={t("导出完整配置")}>
              <button className="cx-secondary" onClick={() => void actions.exportSettings()} type="button"><Upload />{t("导出")}</button>
            </CxRow>
            <CxRow detail={t("预览替换范围，确认后导入")} title={t("导入配置备份")}>
              <button className="cx-secondary" onClick={() => void actions.importSettings()} type="button"><Download />{t("导入")}</button>
            </CxRow>
          </CxCard>
        </CxSection>
        <CxSection title={t("存放位置")}>
          <CxCard>
            <CxRow
              detail={<code className="cx-set-path" title={settingsPath}>{settingsPath ? settingsPath.replace(/^\/Users\/[^/]+(?=\/|$)/, "~").replace(/^\/home\/[^/]+(?=\/|$)/, "~").replace(/^[A-Za-z]:\\Users\\[^\\]+(?=\\|$)/, "~") : "—"}</code>}
              title={t("配置文件路径")}
              tooltip={t("只迁移 settings.json；日志、备份、Skills 和运行状态仍留在原状态目录。更换后建议重新打开管理器。")}
            >
              <button className="cx-secondary" onClick={() => void actions.chooseSettingsPath()} type="button">{t("更改…")}</button>
              <Menu>
                <MenuItem onClick={() => void actions.resetSettingsPath()}>{t("恢复默认路径")}</MenuItem>
              </Menu>
            </CxRow>
          </CxCard>
        </CxSection>
        <CloudSyncPanel notify={(message) => void actions.showMessage(t("加密云同步"), message, "ok")} />
      </div> : null}
    </>
  );
}

function LogsPanel({ logs, actions }: { logs: LogsResult | null; actions: Actions }) {
  // 每行一条结构化日志：时间、事件名、一行摘要；点开看完整明细。最新的在前，可搜索、可只看出错。
  const entries = useMemo(() => parseLogText(logs?.text ?? "", logs?.truncated === true), [logs?.text, logs?.truncated]);
  const [query, setQuery] = useState("");
  const [errorsOnly, setErrorsOnly] = useState(false);
  const [limit, setLimit] = useState(200);
  const shown = useMemo(() => filterLogEntries(entries, query, errorsOnly), [entries, query, errorsOnly]);
  const errorCount = useMemo(() => entries.filter((entry) => entry.tone === "error").length, [entries]);
  const logDetail = logs
    ? logs.truncated
      ? tf("日志大小 {0}，仅显示末尾 {1} 行", [formatBytes(logs.fileSize), logs.lines])
      : tf("日志大小 {0}", [formatBytes(logs.fileSize)])
    : "";
  const now = Date.now();
  return (
    <CxSection
      aside={
        <>
          {logDetail ? <span title={logs?.path ?? ""}>{logDetail}</span> : null}
          <button className="cx-secondary" onClick={() => void actions.copyLogs()} type="button"><Copy />{t("复制")}</button>
          <Menu label={t("日志操作")} showLabel>
            <MenuItem onClick={() => void actions.refreshLogs()}>{t("刷新")}</MenuItem>
            <MenuItem onClick={() => void actions.revealDiagnosticLog()}>{t("显示诊断日志文件")}</MenuItem>
            <MenuItem danger onClick={() => void actions.clearLogs()}>{t("清理日志")}</MenuItem>
          </Menu>
        </>
      }
      title={t("最近日志")}
    >
      <div className="cx-log-toolbar">
        <CxFilters
          items={[
            { id: "all", label: t("全部"), count: entries.length },
            { id: "errors", label: t("出错"), count: errorCount },
          ]}
          label={t("日志筛选")}
          onChange={(value) => setErrorsOnly(value === "errors")}
          value={errorsOnly ? "errors" : "all"}
        />
        <CxSearch ariaLabel={t("搜索日志")} className="cx-search cx-log-search" onQuery={setQuery} placeholder={t("搜索事件名或内容")} query={query} />
      </div>
      <CxCard className="cx-log-card">
        {shown.slice(0, limit).map((entry) => (
          <details className="cx-log-row" data-tone={entry.tone} key={entry.index}>
            <summary title={entry.pid ? tf("第 {0} 行 · 进程 {1}", [entry.index, entry.pid]) : tf("第 {0} 行", [entry.index])}>
              <i aria-hidden="true" className="cx-log-dot" />
              <span className="cx-log-time">{formatLogTime(entry.timestampMs, now)}</span>
              {entry.event ? <span className="cx-log-event">{entry.event}</span> : null}
              <span className="cx-log-summary">{entry.summary}</span>
            </summary>
            <pre className="cx-log-body">{entry.body}</pre>
          </details>
        ))}
        {shown.length > limit ? (
          <button className="cx-log-more" onClick={() => setLimit((current) => current + 300)} type="button">
            {tf("再显示 {0} 条", [Math.min(300, shown.length - limit)])}
          </button>
        ) : null}
        {!shown.length ? <CxEmpty title={entries.length ? t("没有匹配的日志") : t("暂无日志。")} /> : null}
      </CxCard>
      {logs?.path ? <code className="cx-set-caption" title={logs.path}>{logs.path.replace(/^\/Users\/[^/]+(?=\/|$)/, "~").replace(/^\/home\/[^/]+(?=\/|$)/, "~").replace(/^[A-Za-z]:\\Users\\[^\\]+(?=\\|$)/, "~")}</code> : null}
    </CxSection>
  );
}

function DiagnosticsPanel({ diagnostics, actions }: { diagnostics: DiagnosticsResult | null; actions: Actions }) {
  // 先列关键信息，完整报告（反馈问题时复制给开发者）收在下面。
  const report = diagnostics?.report ?? "";
  const language = getLanguage();
  const facts = useMemo(() => diagnosticFacts(report, t), [report, language]);
  return (
    <CxSection
      aside={
        <>
          <button className="cx-secondary" onClick={() => void actions.copyDiagnostics()} type="button"><Copy />{t("复制报告")}</button>
          <Menu label={t("生成诊断")} showLabel>
            <MenuItem onClick={() => void actions.refreshDiagnostics()}>{t("重新生成")}</MenuItem>
            <MenuItem onClick={() => void actions.refreshDiagnostics("layout")}>{t("检查 Codex 侧栏和改动提示")}</MenuItem>
            {enhancementPlatform === "windows" && (
              <MenuItem onClick={() => void actions.refreshDiagnostics("windowsCrashes")}>{t("生成含近 7 天崩溃摘要的报告")}</MenuItem>
            )}
          </Menu>
        </>
      }
      title={<span title={t("包含版本、路径、设置和平台信息；反馈问题时点「复制报告」附上即可")}>{t("诊断报告")}</span>}
    >
      <CxCard className="cx-set-mono-card cx-diagnostic-card">
        {facts.map((fact) => (
          <CxRow key={fact.label} title={fact.label}>
            <span className="cx-diagnostic-value" data-tone={fact.tone} title={fact.value}>
              {[fact.status, fact.value].filter(Boolean).join(" · ")}
            </span>
          </CxRow>
        ))}
        <details className="cx-set-disclosure" open={facts.length ? undefined : true}>
          <summary>{t("完整报告")}</summary>
          <Textarea aria-label={t("诊断报告")} className="log-view" readOnly title={t("包含版本、路径、设置和平台信息")} value={report || t("尚未生成诊断报告。")} />
        </details>
      </CxCard>
    </CxSection>
  );
}

/** 深链按分组 id 定位，搜索则按当前语言的设置项名称定位。 */
export function AppSettingsFocus({ focus, onDone, watcherReady }: {
  focus: string | { label: string } | null;
  onDone: () => void;
  watcherReady: boolean;
}) {
  useEffect(() => {
    if (!focus) return;
    const startupOption = typeof focus !== "string"
      && (focus.label === t("登录时自动启动 Codex") || focus.label === t("启动时自动最小化"));
    if (startupOption && !watcherReady) return;
    const frame = window.requestAnimationFrame(() => {
      if (typeof focus === "string") {
        document.getElementById(focus)?.scrollIntoView({ block: "start" });
      } else if (focus.label === t("界面语言")) {
        // 语言控件在设置侧栏底部，直接打开选单，仍由用户选择语言。
        const language = document.querySelector<HTMLButtonElement>(".cx-side-lang .app-select-trigger");
        language?.focus({ preventScroll: true });
        if (language?.getAttribute("aria-expanded") === "false") language.click();
      } else {
        const titles = [...document.querySelectorAll<HTMLElement>('.screen[data-settings-mode] :is(.cx-row-title > strong, .cx-section-head h2, .cx-set-disclosure > summary)')];
        const findTitle = (label: string) => titles.find(node => node.firstChild?.textContent?.trim() === label);
        // 登录项未启用时子选项尚未渲染，定位到说明如何启用它们的开关。
        const title = findTitle(focus.label) ?? (startupOption ? findTitle(t("登录时自动打开")) : undefined);
        if (title) {
          const disclosure = title.closest("details");
          if (disclosure) disclosure.open = true;
          const target = title.closest<HTMLElement>(".cx-row") ?? title;
          target.scrollIntoView({ block: "center" });
          const control = target.querySelector<HTMLElement>("input:enabled, button:enabled, textarea:enabled")
            ?? disclosure?.querySelector<HTMLTextAreaElement>("textarea:enabled");
          control?.focus({ preventScroll: true });
          const highlight = { backgroundColor: "hsl(var(--foreground) / 0.09)" };
          target.animate([highlight, { ...highlight, offset: 0.7 }, { backgroundColor: "transparent" }], 1600);
        }
      }
      onDone();
    });
    return () => window.cancelAnimationFrame(frame);
  }, [focus, onDone, watcherReady]);
  return null;
}

function formatBytes(bytes: number) {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let index = 0;
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024;
    index += 1;
  }
  return `${value >= 10 || index === 0 ? value.toFixed(0) : value.toFixed(1)} ${units[index]}`;
}

/** 「填入常用」：限流与常见的服务端/网关瞬时错误。 */
const COMMON_RETRY_STATUS_CODES = [429, 500, 502, 503, 504];

/** 自动保存前整批校验。超出上限时直接排序截断，会把已有的较大状态码挤掉。 */
export function retryStatusCodeUpdate(current: number[], input: string): { codes: number[] } | { error: string } {
  const parts = input.split(/[,，\s]+/).filter(Boolean);
  if (!parts.length || parts.some((part) => !/^[45]\d{2}$/.test(part))) {
    return { error: t("请输入 400 到 599 的三位状态码，多个用逗号或空格分隔。") };
  }
  const merged = new Set([...current, ...parts.map(Number)]);
  if (merged.size === current.length) return { error: t("这些状态码已添加。") };
  const codes = normalizeRetryStatusCodes([...merged]);
  if (codes.length < merged.size) return { error: t("最多可添加 20 个状态码，请先移除部分已有项。") };
  return { codes };
}

/** 非瞬时 4xx 状态码：重试通常无法恢复，容易消耗预算并导致客户端超时（#3952）。 */
export const NON_TRANSIENT_RETRY_STATUS_CODES = [400, 403, 404, 422] as const;

export function nonTransientRetryStatusCodes(codes: readonly number[]): number[] {
  const caution = new Set<number>(NON_TRANSIENT_RETRY_STATUS_CODES);
  return [...new Set(codes.filter((code) => caution.has(code)))].sort((a, b) => a - b);
}

function codexExtraArgsToInput(args: string[] | undefined) {
  return (args ?? []).join("\n");
}

function inputToCodexExtraArgs(value: string) {
  return value === "" ? [] : value.split(/\r?\n/);
}

export function WebSearchSettingsPanel({ form, onFormChange, focusRequested, onFocused }: {
  focusRequested: boolean;
  onFocused: () => void;
  form: BackendSettings;
  onFormChange: (value: BackendSettings) => void;
}) {
  useEffect(() => {
    if (!focusRequested) return;
    const panel = document.getElementById("gateway-web-search");
    panel?.scrollIntoView({ block: "start" });
    panel?.querySelector("button")?.focus({ preventScroll: true });
    onFocused();
  }, [focusRequested, onFocused]);
  const updateWebSearch = (patch: Partial<WebSearchSettings>) => onFormChange({
    ...form,
    webSearch: { ...form.webSearch, ...patch },
  });
  const issue = webSearchSettingsValidationMessage(webSearchSettingsIssue(form.webSearch));
  const providerKey = form.webSearch.provider === "exa" ? form.webSearch.exaApiKey : form.webSearch.tavilyApiKey;
  const providerKeyEnv = form.webSearch.provider === "exa" ? form.webSearch.exaApiKeyEnv : form.webSearch.tavilyApiKeyEnv;
  const number = (value: unknown, fallback: number, min: number, max: number) => {
    const parsed = Number(value);
    return Number.isFinite(parsed) ? Math.min(max, Math.max(min, Math.round(parsed))) : fallback;
  };
  return (
    <CxSection id="gateway-web-search" title={t("Web 搜索")}>
      <CxCard>
        <CxRow title={t("启用服务端 Web 搜索")} detail={t("模型请求 web_search 时，由 Codex++ 调用搜索服务并把结果回填给模型。")}>
          <Switch label={t("启用服务端 Web 搜索")} on={form.webSearch.enabled} disabled={!form.enhancementsEnabled}
            onToggle={() => updateWebSearch({ enabled: !form.webSearch.enabled })} />
        </CxRow>
        <div className="cx-set-block">
          <div className="form-row">
            <Label className="field">
              <span>{t("搜索提供商")}</span>
              <AppSelect
                ariaLabel={t("搜索提供商")}
                onChange={(provider) => updateWebSearch({ provider })}
                options={[
                  { value: "exa", label: "Exa" },
                  { value: "tavily", label: "Tavily" },
                ]}
                value={form.webSearch.provider}
              />
            </Label>
            <Label className="field">
              <span>{t("结果数量")}</span>
              <Input
                max={20}
                min={1}
                onChange={(event) => updateWebSearch({ resultLimit: number(event.currentTarget.value, 5, 1, 20) })}
                type="number"
                value={form.webSearch.resultLimit}
              />
            </Label>
          </div>
          <Label className="field">
            <span>API Key</span>
            <Input
              autoComplete="off"
              onChange={(event) => updateWebSearch(
                form.webSearch.provider === "exa"
                  ? { exaApiKey: event.currentTarget.value }
                  : { tavilyApiKey: event.currentTarget.value },
              )}
              spellCheck={false}
              type="password"
              value={providerKey}
            />
          </Label>
          <details className="stepwise-advanced enhance-service-advanced">
            <summary>{t("高级参数")}</summary>
            <div className="form-row">
              <Label className="field">
                <span>{t("API Key 环境变量")}</span>
                <Input
                  onChange={(event) => updateWebSearch(
                    form.webSearch.provider === "exa"
                      ? { exaApiKeyEnv: event.currentTarget.value }
                      : { tavilyApiKeyEnv: event.currentTarget.value },
                  )}
                  placeholder={form.webSearch.provider === "exa" ? "EXA_API_KEY" : "TAVILY_API_KEY"}
                  spellCheck={false}
                  value={providerKeyEnv}
                />
              </Label>
              <Label className="field">
                <span>{t("搜索超时（秒）")}</span>
                <Input
                  max={60}
                  min={1}
                  onChange={(event) => updateWebSearch({ timeoutSeconds: number(event.currentTarget.value, 20, 1, 60) })}
                  type="number"
                  value={form.webSearch.timeoutSeconds}
                />
              </Label>
              <Label className="field">
                <span>{t("最大搜索轮数")}</span>
                <Input
                  max={10}
                  min={1}
                  onChange={(event) => updateWebSearch({ maxRounds: number(event.currentTarget.value, 3, 1, 10) })}
                  type="number"
                  value={form.webSearch.maxRounds}
                />
              </Label>
            </div>
          </details>
          {issue ? <p className="field-hint" role="alert">{issue}</p> : null}
          <div className="hint-line enhance-service-note">
            <Info aria-hidden="true" size={14} />
            <span>{t("仅 Chat Completions 供应商会使用此能力；Responses 原生搜索仍由上游执行。查询词会发送到所选搜索服务。")}</span>
          </div>
        </div>
      </CxCard>
    </CxSection>
  );
}
