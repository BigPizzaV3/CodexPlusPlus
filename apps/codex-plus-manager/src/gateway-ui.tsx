/** 本地网关页各标签共用的小组件与类型。 */
import { useEffect, useState, type CSSProperties, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { resetProgress } from "./quota-reset-progress";
import { KeyRound, RefreshCw, Shuffle, Waypoints } from "lucide-react";
import { t, tf } from "./i18n";
import {
  agentName,
  formatRemaining,
  maskAccountName,
  maskAccountText,
  quotaRemaining,
  quotaWindowFresh,
  quotaWindowLabel,
  type GatewayResult,
  type MemberStatus,
  type ModelView,
  type ProviderQuota,
} from "./gateway-model";
import { CxCard, CxEmpty } from "./cx-layout";
import { refreshGateway } from "./gateway-store";
import { BRAND_ICON_URLS } from "./provider-brand-icons";
import { brandIconIsColor, brandIconKey } from "./provider-brands";
import { providerAvatarText } from "./provider-name";

export type Status = "ok" | "failed" | "warning" | "info";
export type Notify = (title: string, message: string, status?: Status) => Promise<void>;
/**
 * `background`：不占全局 busy（订阅登录要等用户在浏览器里操作几分钟，不能把其它按钮都锁住）。
 * `quiet`：失败也不弹提示（界面自己发起的后台刷新，用户没点就别打扰）。
 * `onResult`：收到后端结果时回调，用来读命令附带的额外字段。
 */
export type RunOptions = { background?: boolean; quiet?: boolean; onResult?: (result: GatewayResult) => void };
export type Run = (
  key: string,
  command: string,
  args: Record<string, unknown> | undefined,
  title: string,
  silent?: boolean,
  options?: RunOptions,
) => Promise<boolean>;

/**
 * 网关页、总览共用的命令执行：占用 busy（`background` 时不占）、收下新数据、弹结果提示。
 * 提示文字里的账号名、邮箱打码；用户自己取消的（status 为 cancelled）不提示。
 */
export function makeRun(setBusy: (key: string | null) => void, accept: (result: GatewayResult) => void, notify: Notify): Run {
  return async (key, command, args, title, silent = false, options = {}) => {
    if (!options.background) setBusy(key);
    try {
      const result = await invoke<GatewayResult>(command, args);
      accept(result);
      options.onResult?.(result);
      if (result.status === "cancelled") return false;
      if (result.status !== "ok") {
        if (!options.quiet) await notify(tf("{0}失败", [title]), maskAccountText(result.message), "failed");
        return false;
      }
      if (!silent) await notify(title, maskAccountText(result.message), "ok");
      return true;
    } catch (error) {
      if (!options.quiet) await notify(t("调用失败"), maskAccountText(String(error)), "failed");
      return false;
    } finally {
      if (!options.background) setBusy(null);
    }
  };
}

/** 品牌图标随应用打包，来源和许可见 assets/agents/LICENSE.txt。 */
export const AGENT_ICONS: Record<string, string> = {
  claude: new URL("./assets/agents/claude.svg", import.meta.url).href,
  grok: new URL("./assets/agents/grok.svg", import.meta.url).href,
  codex: new URL("./assets/agents/chatgpt.svg", import.meta.url).href,
  codexApp: new URL("./assets/agents/codex.svg", import.meta.url).href,
};

/** 通用 Agent → 打包的品牌图标（assets/providers，来源见该目录的 LICENSE.txt）；没有的用名字首字母。 */
const AGENT_BRANDS: Record<string, string> = {
  opencode: "opencode",
  openchamber: "opencode",
  "mimo-code": "xiaomimimo",
  "deveco-code": "huawei-color",
  stepcode: "stepfun-color",
  goose: "goose",
  "copilot-cli": "githubcopilot",
  "copilot-jetbrains": "githubcopilot",
  dsh: "deepseek-color",
  cursor: "cursor",
  "command-code": "commandcode",
  hermes: "hermesagent",
  "kimi-code": "kimi-color",
  "qwen-code": "qwen-color",
  "minimax-code": "minimax-color",
  cline: "cline",
  qoder: "qoder-color",
  "qoder-cn": "qoder-color",
  "grok-app": "grok",
  zcode: "zai",
  antigravity: "antigravity-color",
  workbuddy: "workbuddy-color",
  "workbuddy-ai": "workbuddy-color",
  codebuddy: "codebuddy-color",
  openclaw: "openclaw-color",
  "claude-desktop": "claude-color",
  "gemini-cli": "geminicli-color",
  zed: "zed",
  // VS Code 蓝、Insiders 绿，两版官方图标（#2970）。
  vscode: "vscode-color",
  "vscode-insiders": "vscode-insiders-color",
  vscodium: "vscodium",
  "jetbrains-air": "jetbrains",
  raycast: "raycast",
};
for (const [agent, key] of Object.entries(AGENT_BRANDS)) {
  if (!AGENT_ICONS[agent] && BRAND_ICON_URLS[key]) AGENT_ICONS[agent] = BRAND_ICON_URLS[key];
}

/** 彩色图标原样显示；单色图标用遮罩跟随文字颜色。 */
export function agentIconIsColor(agent: string): boolean {
  return Boolean(AGENT_BRANDS[agent]?.endsWith("-color"));
}

/**
 * 网关里 Agent 的图标。Codex、Claude Code、Grok 等单色图标用遮罩按当前文字颜色绘制，
 * 深浅主题下都能看清且风格一致；带 -color 后缀的彩色品牌图原样渲染。
 */
export function AgentIcon({ agent, className = "" }: { agent: string; className?: string }) {
  const url = AGENT_ICONS[agent];
  if (url && agentIconIsColor(agent)) return <img alt="" className={className} data-agent-icon={agent} src={url} />;
  // 通用 Agent 没有打包图标：用名字首字母。
  if (!url) return <i aria-hidden="true" className={`${className} gw-agent-letter`.trim()}>{(agentName(agent).trim()[0] ?? "?").toUpperCase()}</i>;
  return <i aria-hidden="true" className={`${className} gw-agent-mono`.trim()} style={url ? ({ "--gw-agent-icon": `url("${url}")` } as CSSProperties) : undefined} />;
}

/** 网关里 Agent 的图标：Codex 用 Codex 应用的图标（`codex` 键是 Hub 用的 OpenAI 单色图标）。 */
export function agentIcon(agent: string): string | undefined {
  return AGENT_ICONS[agent === "codex" ? "codexApp" : agent];
}

export const APP_LOGO_URL = new URL("./assets/codex-plus-logo.png", import.meta.url).href;

export function avatarOf(name: string): string {
  return providerAvatarText(name, "P");
}

/** 已知厂商用打包的图标（按名字、再按地址识别），其它供应商用中性灰的字母头像。
 * 悬停提示里的名字打码（订阅账号名里带邮箱 / 用户名）。 */
export function Avatar({ name, baseUrl = "", size = "md", plain = false }: { name: string; baseUrl?: string; size?: "sm" | "md" | "lg"; plain?: boolean }) {
  const key = plain ? null : brandIconKey(name, baseUrl);
  const url = key ? BRAND_ICON_URLS[key] : undefined;
  if (key && url) {
    return (
      <span className="gw-avatar gw-avatar-brand" data-brand={key} data-size={size} title={maskAccountName(name)}>
        {brandIconIsColor(key) ? <img alt="" src={url} /> : <i className="gw-mono-icon" style={{ "--gw-icon": `url("${url}")` } as CSSProperties} />}
      </span>
    );
  }
  return (
    <span className="gw-avatar" data-size={size} title={maskAccountName(name)}>
      {avatarOf(name)}
    </span>
  );
}

/**
 * `disabled`：长期不可用（灰色）。
 * `pending`：页面上有保存在进行（#2973）。此时只拦点击、不变灰，避免整页开关一起闪；
 * 被点的那个先乐观显示新状态，保存结束后以最新数据为准（失败即回滚）。
 */
export function Switch({ on, disabled, pending, label, title, onToggle }: { on: boolean; disabled?: boolean; pending?: boolean; label: string; title?: string; onToggle: () => void }) {
  const [optimistic, setOptimistic] = useState<boolean | null>(null);
  useEffect(() => {
    if (!pending) setOptimistic(null);
  }, [pending, on]);
  const shown = optimistic ?? on;
  return (
    <button
      aria-checked={shown}
      aria-disabled={pending || undefined}
      aria-label={label}
      className={`gw-switch ${shown ? "is-on" : ""}`}
      data-pending={pending ? "true" : undefined}
      disabled={disabled}
      onClick={() => {
        if (pending) return;
        setOptimistic(!on);
        onToggle();
      }}
      role="switch"
      title={title}
      type="button"
    >
      <span />
    </button>
  );
}

export function SectionLabel({ children, aside }: { children: ReactNode; aside?: ReactNode }) {
  return (
    <div className="gw-section-label">
      <span>{children}</span>
      {aside ? <div className="gw-section-aside">{aside}</div> : null}
    </div>
  );
}

/** 收藏的模型只存在本机浏览器存储里（每个查看者自己的偏好）。 */
const FAVORITES_KEY = "codexpp.gateway.favoriteModels";

export function loadFavorites(): string[] {
  try {
    const value = JSON.parse(window.localStorage.getItem(FAVORITES_KEY) ?? "[]");
    return Array.isArray(value) ? value.filter((item): item is string => typeof item === "string") : [];
  } catch {
    return [];
  }
}

export function saveFavorites(models: string[]) {
  try {
    window.localStorage.setItem(FAVORITES_KEY, JSON.stringify(models));
  } catch {
    // 存不了就只在本次会话里生效。
  }
}

/** Key 数量：钥匙图标 + 数字。 */
export function KeyCount({ count }: { count: number }) {
  return (
    <span className="gw-key-count" title={tf("{0} 个 Key", [count])}>
      <KeyRound aria-hidden="true" />
      {count}
    </span>
  );
}

/** 订阅额度的剩余量：一根细条 + 百分比，取最紧的窗口。 */
export function QuotaBadge({ quota }: { quota: ProviderQuota }) {
  if (quota.officialAllowed === false) return <span className="gw-muted">{t("订阅额度受限")}</span>;
  if (!quota.windows.length) return <span className="gw-muted">{quota.windowsComplete && quota.officialAllowed === true ? t("官方未返回时间窗口") : t("额度待刷新")}</span>;
  if (quota.windows.some(window => !quotaWindowFresh(quota, window, Date.now()))) return <span className="gw-muted">{t("额度待刷新")}</span>;
  const left = Math.round(quotaRemaining(quota, Date.now()) * 100);
  const tone = left <= 10 ? "low" : left <= 30 ? "mid" : "ok";
  return (
    <span className="gw-quota-badge" data-tone={tone} title={t("剩余额度（取最紧的窗口）")}>
      <i style={{ "--gw-quota": `${left}%` } as CSSProperties} />
      {tf("剩 {0}%", [left])}
    </span>
  );
}

/** 额度条的悬停提示：有时间进度时说明白线表示当前周期已过时间比例（#3954）。 */
export function quotaWindowTitle(progress: number | null, reset: string): string | undefined {
  if (progress !== null) {
    const elapsed = Math.max(0, Math.min(100, Math.round(progress)));
    return reset
      ? tf("时间已过 {0}%（白线） · {1} 后重置", [elapsed, reset])
      : tf("时间已过 {0}%（白线）", [elapsed]);
  }
  return reset ? tf("{0} 后重置", [reset]) : undefined;
}

/** 官方实际返回的窗口；卡片与详情共用，未知读数不显示为恢复。 */
export function QuotaWindows({ quota, compact = false, maxAgeSeconds = 600, trailing }: { quota: ProviderQuota; compact?: boolean; maxAgeSeconds?: number; trailing?: ReactNode }) {
  const [, tick] = useState(0);
  useEffect(() => {
    const timer = window.setInterval(() => tick(n => n + 1), 60000);
    return () => window.clearInterval(timer);
  }, []);
  const now = Date.now();
  const fresh = quota.updatedAtMs <= now && now - quota.updatedAtMs <= maxAgeSeconds * 1000;
  if (!quota.windows.length) {
    const message = <span className="gw-muted">{fresh && quota.officialAllowed === false ? t("订阅额度受限") : fresh && quota.windowsComplete && quota.officialAllowed === true ? t("官方未返回时间窗口") : t("额度待刷新")}</span>;
    return trailing ? <span className="gw-provider-quota-tail">{message}{trailing}</span> : message;
  }
  return (
    <span className="gw-quota-windows" data-compact={compact || undefined}>
      {quota.windows.map((window, index) => {
        const reset = window.resetsAtMs !== null && window.resetsAtMs > now ? formatRemaining(window.resetsAtMs - now) : "";
        const label = quotaWindowLabel(window);
        const known = quotaWindowFresh(quota, window, now, maxAgeSeconds);
        const used = Math.round(window.usedPercent);
        const progress = resetProgress(window, now);
        const name = window.windowMinutes === 300 ? "5h" : window.windowMinutes === 10080 ? "7d" : label.args.length ? tf(label.text, label.args) : t(label.text);
        const reading = (
          <span className="gw-quota-window" data-tone={!known ? "unknown" : used >= 90 ? "low" : used >= 70 ? "mid" : "ok"} key={index} title={quotaWindowTitle(progress, reset)}>
            <b>{name}</b>
            <i aria-hidden="true" style={{ "--gw-quota": known ? `${Math.max(0, Math.min(100, used))}%` : "0%" } as CSSProperties}>
              {progress !== null && <span className="quota-time-marker" style={{ left: `${progress}%` }} />}
            </i>
            <span>{known ? tf("已用 {0}%", [used]) : t("待刷新")}</span>
            {!compact && reset ? <small>{tf("{0} 后重置", [reset])}</small> : null}
          </span>
        );
        return trailing && index === quota.windows.length - 1
          ? <span className="gw-provider-quota-tail" key={index}>{reading}{trailing}</span>
          : reading;
      })}
    </span>
  );
}

/** 供应商状态：空闲时只显示 Key 数（图标 + 数字），其它状态显示文字。 */
export function MemberStatusLabel({ status }: { status: MemberStatus }) {
  if (status.text === "{0} 个 Key") return <KeyCount count={Number(status.args[0])} />;
  if (status.text === "{0} 个 Key · {1} 个冷却中") {
    return (
      <>
        <KeyCount count={Number(status.args[0])} />
        {tf("{0} 个冷却中", [status.args[1]])}
      </>
    );
  }
  if (status.text === "{0} 个 Key · {1} 个已停用") {
    return (
      <>
        <KeyCount count={Number(status.args[0])} />
        {tf("{0} 个已停用", [status.args[1]])}
      </>
    );
  }
  if (status.text === "{0} 个 Key · {1} 个已停用 · {2} 个冷却中") {
    return (
      <>
        <KeyCount count={Number(status.args[0])} />
        {tf("{0} 个已停用 · {1} 个冷却中", [status.args[1], status.args[2]])}
      </>
    );
  }
  return <>{status.args.length ? tf(status.text, status.args) : t(status.text)}</>;
}

/** 模型按钮前的小图标：模型组、多家自动切换各有图标，其余用供应商头像。 */
export function ModelViewGlyph({ view }: { view: ModelView }) {
  if (view.group) return <Waypoints className="gw-picker-glyph h-4 w-4" />;
  if (view.auto) return <Shuffle aria-label={t("多家自动切换")} className="gw-picker-glyph h-4 w-4" />;
  return <Avatar name={view.sub || view.title} size="sm" />;
}

/** 模型名后的「自动」小标签：多家自动切换时显示，悬停列出按顺序尝试的几家。 */
export function AutoTag({ view }: { view: ModelView }) {
  if (view.issue) {
    const label = view.issue === "invalid" ? "模型身份不可用" : view.issue === "conflict" ? "模型名冲突" : "供应商不可用";
    return <em className="gw-auto-tag" title={t("请重新选择默认模型")}>{t(label)}</em>;
  }
  return view.auto ? <em className="gw-auto-tag" title={view.sub}>{t("自动")}</em> : null;
}

/** 网关状态读不出来、手里还没有任何数据时的空状态：写明原因、给个重试，不再一直显示「正在读取…」。 */
export function GatewayLoadError({ error }: { error: string }) {
  const [retrying, setRetrying] = useState(false);
  const retry = () => {
    setRetrying(true);
    void refreshGateway()
      .catch(() => undefined)
      .finally(() => setRetrying(false));
  };
  return (
    <CxCard className="gw-load-error">
      <CxEmpty detail={maskAccountText(error)} title={t("读取本地服务状态失败")}>
        <button className="cx-secondary" disabled={retrying} onClick={retry} type="button">
          <RefreshCw className={retrying ? "animate-spin" : undefined} />
          {t("重试")}
        </button>
      </CxEmpty>
    </CxCard>
  );
}

/**
 * 列表框（role="listbox"）里的方向键：上下移到前一个 / 后一个选项，Home / End 到头尾；跳过不可选的。
 * 挂在包住一个或几个列表框的容器上（模型选择器按供应商分段，每段一个列表框，方向键跨段走）。返回是否处理了这个键。
 */
export function moveOptionFocus(container: HTMLElement, key: string): boolean {
  if (key !== "ArrowDown" && key !== "ArrowUp" && key !== "Home" && key !== "End") return false;
  const options = [...container.querySelectorAll<HTMLElement>('[role="option"]:not([aria-disabled="true"])')];
  if (!options.length) return false;
  const index = options.indexOf(document.activeElement as HTMLElement);
  const next = key === "Home" ? 0
    : key === "End" ? options.length - 1
      : key === "ArrowDown" ? (index < 0 ? 0 : Math.min(options.length - 1, index + 1))
        : (index < 0 ? options.length - 1 : Math.max(0, index - 1));
  options[next].focus();
  options[next].scrollIntoView({ block: "nearest" });
  return true;
}
