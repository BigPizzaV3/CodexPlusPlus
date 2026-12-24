import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { CircleHelp, Monitor, MousePointer2 } from "lucide-react";
import { enhancementPlatform } from "./app-shared";
import { CxBadge, CxCard, CxRow } from "./cx-layout";
import { t } from "./i18n";
import "./NativeAuthControls.css";

type SkydiveStatus = "ready" | "alternateAvailable" | "unverified" | "missingDesktop" | "requested" | "requestedViaShell" | "updateApp" | "unsupportedOs" | "elevatedProcess" | "openFailed";
const guide = "https://help.openai.com/en/articles/20001745-using-skydive-on-mac-and-windows";

/** 只接收不含敏感信息的登录状态标记，用来提前提示「为什么 ChatGPT 里看不到 Skydive」。 */
export type SkydiveControlProps = {
  onComputerUse?: () => void;
  /** 纯 API 下开了「解锁更多入口」。 */
  chatgptCompatEnabled?: boolean;
  /** 已开启「跳过云会话连接」。 */
  codexAppSkipCloudSession?: boolean;
  /** 「Codex 登录身份」当前生效的选择：none / account / local。 */
  nativeAuthMode?: string;
};

export function SkydiveControl({ onComputerUse, chatgptCompatEnabled, codexAppSkipCloudSession, nativeAuthMode }: SkydiveControlProps) {
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState<SkydiveStatus | "helpFailed" | null>(null);
  // 用户确认过「打开另一版本 / 仍尝试打开此版本」后记下来，同一次检查结果下再点「打开」不再重复确认。
  const [confirmed, setConfirmed] = useState<"alternate" | "unverified" | null>(null);
  if (enhancementPlatform !== "macos" && enhancementPlatform !== "windows") return null;

  const open = async (action: "check" | "open" | "help" | "openUnverified") => {
    if (busy) return;
    setBusy(true);
    try {
      if (action === "check") {
        // 重新检查后安装情况可能变了，之前的确认作废。
        setConfirmed(null);
        setStatus(await invoke<SkydiveStatus>("check_chatgpt_skydive"));
      } else if (action === "help") {
        const result = await invoke<{ status: string }>("open_external_url", { url: guide });
        if (result.status !== "ok") setStatus("helpFailed");
      } else if (action === "openUnverified" || (status === null || status === "requested" || status === "requestedViaShell" || status === "openFailed" || status === "elevatedProcess") && confirmed === "unverified") {
        // 无法验证组件时必须由用户明确确认，后端才会尝试打开。
        const next = await invoke<SkydiveStatus>("open_chatgpt_skydive", { allowUnverified: true });
        if (next === "requested" || next === "requestedViaShell") setConfirmed("unverified");
        setStatus(next);
      } else {
        const allowAlternate = status === "alternateAvailable"
          || ((status === null || status === "requested" || status === "requestedViaShell" || status === "openFailed" || status === "elevatedProcess") && confirmed === "alternate");
        const next = await invoke<SkydiveStatus>("open_chatgpt_skydive", { allowAlternate });
        if ((next === "requested" || next === "requestedViaShell") && allowAlternate) setConfirmed("alternate");
        setStatus(next);
      }
    } catch {
      setStatus(action === "help" ? "helpFailed" : "openFailed");
    } finally {
      setBusy(false);
    }
  };
  const notices = {
    ready: t("已找到 Skydive 组件。首次使用请在 ChatGPT 中完成设置，并按提示授予权限。此检查不验证账号资格。"),
    alternateAvailable: t("当前桌面端缺少可用组件，另一份安装含有 Skydive。可仅本次打开另一版本，原启动路径保持不变。"),
    unverified: t("系统限制了安装目录的读取，无法确认 Skydive 组件。可尝试从 ChatGPT 内打开。"),
    missingDesktop: t("未找到 ChatGPT 桌面端。请安装新版 ChatGPT 或在设置中检查应用路径。"),
    requested: t("已向 ChatGPT 发送打开请求。若没有窗口，请检查账号资格和工作区设置。"),
    requestedViaShell: t("已检测到 ChatGPT / Skydive，并已通过普通权限外壳打开 Store 版 ChatGPT；请在打开的窗口内进入 Skydive。若希望一键直达 Skydive，请关闭后取消「以管理员身份运行」再重新启动 Codex++。"),
    updateApp: t("未找到含 Skydive 的 ChatGPT 桌面端。请安装或更新 ChatGPT，并检查应用路径。"),
    unsupportedOs: t("Skydive 需要 macOS 26 或更高版本，或受支持的 Windows 系统。"),
    elevatedProcess: t("已检测到 Store 版 ChatGPT / Skydive（无需重装），但当前 Codex++ 以管理员身份运行，Windows 阻止从此窗口直接拉起。请先直接从开始菜单打开 ChatGPT 使用 Skydive，或右键 Codex++ 快捷方式/程序「属性 → 兼容性」取消勾选「以管理员身份运行此程序」后重新打开 Codex++。"),
    openFailed: t("无法打开 Skydive。请先启动 ChatGPT 桌面端再试。"),
    helpFailed: t("无法打开帮助页面。"),
  };
  const mac = enhancementPlatform === "macos";
  const keepRelay = t("第三方中转仍可继续用于模型对话。");
  // 不常用、说明又长：默认只占一行，用不了的时候在这一行直接说。
  const blocked = chatgptCompatEnabled === true || nativeAuthMode === "none" || codexAppSkipCloudSession === true;
  return (
    <CxCard className="native-auth-control">
      <details className="cx-set-disclosure cx-set-disclosure-first">
      <summary>
        Skydive
        {blocked
          ? <CxBadge tone="warn">{t("当前设置下不可用")}</CxBadge>
          : <span className="cx-set-summary-hint">{mac ? t("由 ChatGPT 桌面端提供 · 第三方模型操作电脑") : t("由 ChatGPT 桌面端提供")}</span>}
      </summary>
      {chatgptCompatEnabled === true ? (
        <p className="native-auth-pending native-auth-notice" data-skydive="compat" role="status">
          {t("当前「Codex 登录身份」是「纯 API」并解锁了更多入口，ChatGPT / Codex 仍不会显示或启用 Skydive。请改选真实 ChatGPT 账号并重启 Codex。")}{keepRelay}
        </p>
      ) : null}
      {nativeAuthMode === "none" ? (
        <p className="native-auth-pending native-auth-notice" data-skydive="noLogin" role="status">
          {t("当前「Codex 登录身份」是「纯 API」，Skydive 无法使用。请选择已保存的真实 ChatGPT 账号，应用后重启 Codex。")}{keepRelay}
        </p>
      ) : null}
      {codexAppSkipCloudSession === true ? (
        <p className="native-auth-pending native-auth-notice" data-skydive="skipCloud" role="status">
          {t("已开启「跳过云会话连接」，会阻止 Skydive 连接云端。请在设置中关闭该选项，选择真实 ChatGPT 账号并重启 Codex。")}{keepRelay}
        </p>
      ) : null}
      <CxRow className="native-auth-current" icon={<Monitor />} title="Skydive"
        detail={t("由 ChatGPT 桌面端提供。需要受支持的账号，权限由 ChatGPT 管理，模型中转不适用。")}>
        <button className="cx-secondary native-auth-restart" disabled={busy} onClick={() => void open("check")} type="button">
          {t("检查安装")}
        </button>
        <button className="cx-secondary native-auth-restart" disabled={busy} onClick={() => void open("open")} type="button">
          {status === "alternateAvailable" ? t("打开另一版本") : t("打开 Skydive")}
        </button>
        <button aria-label={t("查看 Skydive 使用条件")} className="native-auth-action" disabled={busy} onClick={() => void open("help")} title={t("查看 Skydive 使用条件")} type="button">
          <CircleHelp />
        </button>
      </CxRow>
      {status ? <p className={["requested", "requestedViaShell", "ready", "alternateAvailable"].includes(status) ? "native-auth-pending native-auth-notice" : "native-auth-error native-auth-notice"} data-skydive="status" role="status">{notices[status]}</p> : null}
      {!mac && status === "unverified" ? (
        <div className="native-auth-notice" data-skydive="confirm">
          <p className="native-auth-pending">{t("仅在确认此版本 ChatGPT 含 Skydive 时使用；打开后是否可用仍由 ChatGPT 决定。")}</p>
          <button className="cx-secondary native-auth-restart" disabled={busy} onClick={() => void open("openUnverified")} type="button">
            {t("仍尝试打开此版本")}
          </button>
        </div>
      ) : null}
      <div className="native-auth-notice" data-skydive="thirdParty">
        <p className="native-auth-pending">{t("Skydive 使用 ChatGPT 自有的实时通道，无法直接连接第三方 Responses / Chat API，macOS 和 Windows 都一样。")}</p>
        <p className="native-auth-pending">{t("方案一：在「Codex 登录身份」保留真实 ChatGPT 账号供 Skydive 使用，同时继续用第三方中转进行模型对话，两者可以并存。")}</p>
        <p className="native-auth-pending">{mac
          ? t("方案二：需要第三方模型操作电脑时，使用 Codex 自带的 Computer Use，或通过下方「设置 Computer Use」为其他 MCP 客户端接入 codex-plus-cu。")
          : t("方案二：需要第三方模型操作电脑时，使用 Codex 自带的 Computer Use。")}</p>
      </div>
      {mac && onComputerUse ? (
        <CxRow className="native-auth-current" icon={<MousePointer2 />} title={t("第三方模型的电脑操作")}
          detail={t("可为支持工具调用的客户端接入 Computer Use。它与 Skydive 分开配置，打开设置不会授权或启动控制。")}>
          <button className="cx-secondary native-auth-restart" onClick={onComputerUse} type="button">
            {t("设置 Computer Use")}
          </button>
        </CxRow>
      ) : null}
      </details>
    </CxCard>
  );
}
