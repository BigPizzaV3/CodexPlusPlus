import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { CircleHelp, Monitor, MousePointer2 } from "lucide-react";
import { enhancementPlatform } from "./app-shared";
import { CxCard, CxRow } from "./cx-layout";
import { t } from "./i18n";
import "./NativeAuthControls.css";

type SkydiveStatus = "ready" | "alternateAvailable" | "unverified" | "missingDesktop" | "requested" | "updateApp" | "unsupportedOs" | "openFailed";
const guide = "https://help.openai.com/en/articles/20001745-using-skydive-on-mac-and-windows";

export function SkydiveControl({ onComputerUse }: { onComputerUse?: () => void }) {
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState<SkydiveStatus | "helpFailed" | null>(null);
  if (enhancementPlatform !== "macos" && enhancementPlatform !== "windows") return null;

  const open = async (action: "check" | "open" | "help") => {
    if (busy) return;
    setBusy(true);
    try {
      if (action === "check") {
        setStatus(await invoke<SkydiveStatus>("check_chatgpt_skydive"));
      } else if (action === "help") {
        const result = await invoke<{ status: string }>("open_external_url", { url: guide });
        if (result.status !== "ok") setStatus("helpFailed");
      } else {
        setStatus(await invoke<SkydiveStatus>("open_chatgpt_skydive", {
          allowAlternate: status === "alternateAvailable",
        }));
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
    updateApp: t("未找到含 Skydive 的 ChatGPT 桌面端。请安装或更新 ChatGPT，并检查应用路径。"),
    unsupportedOs: t("Skydive 需要 macOS 26 或更高版本，或受支持的 Windows 系统。"),
    openFailed: t("无法打开 Skydive。请先启动 ChatGPT 桌面端再试。"),
    helpFailed: t("无法打开帮助页面。"),
  };
  return (
    <CxCard className="native-auth-control">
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
      {status ? <p className={["requested", "ready", "alternateAvailable"].includes(status) ? "native-auth-pending native-auth-notice" : "native-auth-error native-auth-notice"} role="status">{notices[status]}</p> : null}
      {enhancementPlatform === "macos" && onComputerUse ? (
        <CxRow className="native-auth-current" icon={<MousePointer2 />} title={t("第三方模型的电脑操作")}
          detail={t("可为支持工具调用的客户端接入 Computer Use。它与 Skydive 分开配置，打开设置不会授权或启动控制。")}>
          <button className="cx-secondary native-auth-restart" onClick={onComputerUse} type="button">
            {t("设置 Computer Use")}
          </button>
        </CxRow>
      ) : null}
    </CxCard>
  );
}
