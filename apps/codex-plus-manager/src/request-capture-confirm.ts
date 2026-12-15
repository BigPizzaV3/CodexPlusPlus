import { appConfirm } from "./app-dialog";
import { t } from "./i18n";

// 两处开关共用。开关会持久化，但关闭不会清空 capture.rs 的内存缓冲区。
export function confirmEnableBodyCapture(): Promise<boolean> {
  return appConfirm([
    t("将采集经过本地网关的请求和响应正文，包括协议转换前后的内容。正文可能含提示词、对话历史、代码、文件内容和密钥。"),
    t("报文只存内存，最多保留最近 80 条，每阶段最多 192 KiB。没有固定过期时间，超限时替换最早的记录，清空请求日志或进程退出时清除。"),
    t("开关会保存。关闭只停止新采集，不清除已有报文。"),
  ].join("\n\n"), { title: t("开启报文抓包？"), confirmText: t("开启抓包"), danger: true });
}
