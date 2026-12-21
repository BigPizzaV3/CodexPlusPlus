import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { CircleHelp, Monitor } from "lucide-react";
import { enhancementPlatform } from "./app-shared";
import { CxCard, CxRow } from "./cx-layout";
import { t } from "./i18n";
import "./NativeAuthControls.css";

type SkydiveStatus = "requested" | "updateApp" | "unsupportedOs" | "openFailed";
const guide = "https://help.openai.com/en/articles/20001745-using-skydive-on-mac-and-windows";

export function SkydiveControl() {
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState<SkydiveStatus | "helpFailed" | null>(null);
  if (enhancementPlatform !== "macos" && enhancementPlatform !== "windows") return null;

  const open = async (help: boolean) => {
    if (busy) return;
    setBusy(true);
    try {
      if (help) {
        const result = await invoke<{ status: string }>("open_external_url", { url: guide });
        if (result.status !== "ok") setStatus("helpFailed");
      } else {
        setStatus(await invoke<SkydiveStatus>("open_chatgpt_skydive"));
      }
    } catch {
      setStatus(help ? "helpFailed" : "openFailed");
    } finally {
      setBusy(false);
    }
  };
  const notices = {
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
        <button className="cx-secondary native-auth-restart" disabled={busy} onClick={() => void open(false)} type="button">
          {t("打开 Skydive")}
        </button>
        <button aria-label={t("查看 Skydive 使用条件")} className="native-auth-action" disabled={busy} onClick={() => void open(true)} title={t("查看 Skydive 使用条件")} type="button">
          <CircleHelp />
        </button>
      </CxRow>
      {status ? <p className={status === "requested" ? "native-auth-pending native-auth-notice" : "native-auth-error native-auth-notice"} role="status">{notices[status]}</p> : null}
    </CxCard>
  );
}
