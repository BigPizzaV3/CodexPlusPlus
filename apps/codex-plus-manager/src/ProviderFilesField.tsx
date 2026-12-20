import { useState } from "react";
import { ToggleVisual } from "./ToggleVisual";
import type { GatewayPoolEntry } from "./gateway-model";
import type { Run } from "./gateway-ui";
import { t } from "./i18n";

export function showProviderFiles(entry: GatewayPoolEntry) {
  // 协议或凭据变更后仍要能关掉旧开关。
  return !!entry.responsesFiles || (!entry.account && !entry.official && entry.protocol === "responses");
}

function filesRestriction(entry: GatewayPoolEntry) {
  if (entry.account || entry.official || entry.protocol !== "responses" || entry.keyCount !== 1
    || entry.keys?.length !== 1 || entry.credentials?.some(item => item.kind === "account") || entry.customHeaders?.length) {
    return t("仅支持已保存一个 API Key、无自定义请求头的 Responses 供应商，不支持登录账号。");
  }
  try {
    const url = new URL(entry.baseUrl.trim().replace(/#+$/, ""));
    const local = ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
    if ((url.protocol === "https:" || (local && url.protocol === "http:")) && !url.username && !url.password
      && !url.href.includes("?") && !url.href.includes("#") && !url.pathname.startsWith("/gw/")) return null;
  } catch { /* 地址尚未配置 */ }
  return t("上游地址须使用 HTTPS，不能含账号、密码、查询参数或片段。本机回环地址可用 HTTP。");
}

/** 开关单独落盘，只依据网关返回的已保存条目显示状态，不提交或重置常规表单。 */
export function ProviderFilesField({ entry, busy, run, dirty = false }: {
  entry: GatewayPoolEntry;
  busy: string | null;
  run: Run;
  dirty?: boolean;
}) {
  const [failed, setFailed] = useState(false);
  if (!showProviderFiles(entry)) return null;
  const enabled = entry.responsesFiles === true;
  const defaultUpload = entry.responsesFilesDefault === true;
  const restriction = filesRestriction(entry);
  const disabled = busy !== null || (!enabled && (dirty || !!restriction));
  const defaultDisabled = busy !== null || !enabled || (!defaultUpload && (dirty || !!restriction));
  const toggle = async (changeDefault = false) => {
    if (changeDefault ? defaultDisabled : disabled) return;
    const args = changeDefault
      ? { id: entry.id, enabled: true, defaultUpload: !defaultUpload }
      : { id: entry.id, enabled: !enabled };
    setFailed(false);
    let confirmed = false;
    const ok = await run(`files:${entry.id}`, "set_gateway_responses_files", args, "Files API", true, {
      quiet: true,
      onResult: result => {
        const saved = result.pool?.find(item => item.id === entry.id);
        confirmed = !!result.gateway && saved?.responsesFiles === args.enabled
          && (!changeDefault || saved.responsesFilesDefault === !defaultUpload);
      },
    });
    setFailed(!ok || !confirmed);
  };
  return (
    <div className="pf-field">
      <label className="pf-switch">
        <input aria-label="Files API" checked={enabled} disabled={disabled} onChange={() => void toggle()} type="checkbox" />
        <span>
          <strong>Files API · {t("开关单独保存")}</strong>
          <small>{t("仅单 Key、无自定义请求头的 Responses 上游。上传时指定供应商，引用和删除使用同一账号。")}</small>
          <small>{t("仅限 Codex HTTP 聚合，请先为 Codex 启用此供应商。上传会将文件内容和文件名发送给上游，请确认其可信且支持 Files API。关闭开关不会删除已上传的文件。")}</small>
        </span>
        <ToggleVisual />
      </label>
      {enabled ? (
        <label className="pf-switch">
          <input
            aria-label={t("设为原生文件上传的默认供应商")}
            checked={defaultUpload}
            disabled={defaultDisabled}
            onChange={() => void toggle(true)}
            type="checkbox"
          />
          <span>
            <strong>{t("设为原生文件上传的默认供应商")}</strong>
            <small>{t("未指定供应商的上传（包括视频）将发送到这里，替换原来的默认目标。更换地址或 Key 后请重新开启。")}</small>
          </span>
          <ToggleVisual />
        </label>
      ) : null}
      <span>{t("上传请求头（值为聚合供应商 ID）")}</span>
      <code className="pf-mono" style={{ overflowWrap: "anywhere", userSelect: "text" }}>X-Codex-Plus-Files-Provider: {entry.id}</code>
      {restriction ? <p className="pf-note" data-tone="error">{restriction}</p> : null}
      {dirty && !enabled ? <p className="pf-hint">{t("请先保存供应商修改，再开启 Files API。")}</p> : null}
      {failed ? <p className="pf-note" data-tone="error" role="alert">{t("未能确认 Files API 设置已保存，请刷新后检查。")}</p> : null}
    </div>
  );
}
