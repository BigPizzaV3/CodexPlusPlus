import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { RefreshCw } from "lucide-react";
import { AppSelect } from "./AppSelect";
import { CxBadge, CxCard, CxRow, CxSection } from "./cx-layout";
import { Switch } from "./gateway-ui";
import { t, tf } from "./i18n";
import { lastSyncText, syncErrorOf, wslDistroOptions, type WslSyncStatus, type WslText } from "./codex-wsl-sync-model";

// 发行版名原样显示，其余按中文原文翻译。
const show = (value: WslText) =>
  value.text === "{0}" ? (value.args[0] ?? "") : value.args.length ? tf(value.text, value.args) : t(value.text);

/** 「工作位置：WSL」配置同步（#3235）。只在 Windows 上显示：WSL 里的 app-server 读的是另一份 CODEX_HOME，
 *  开启后把 Codex++ 写在 Windows 侧的模型、供应商、插件启用和 hooks 信任同步过去。 */
export function CodexWslSyncSection() {
  const [status, setStatus] = useState<WslSyncStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const request = useCallback(async (action: string, payload?: Record<string, unknown>) => {
    setBusy(true);
    setError("");
    try {
      const next = await invoke<WslSyncStatus>("codex_wsl_sync_request", { action, payload });
      setStatus(next);
      setError(syncErrorOf(next));
    } catch (reason) {
      setError(String(reason));
    } finally {
      setBusy(false);
    }
  }, []);

  useEffect(() => {
    void request("status");
  }, [request]);

  const enabled = Boolean(status?.enabled);
  const warnings = status?.last?.ok ? status.last.report.warnings : [];
  return (
    <CxSection id="codex-settings-wsl-sync" title={t("WSL 工作位置")}>
      <CxCard className="cx-set-switches">
        <CxRow
          detail={t("Codex 选「工作位置：WSL」时，WSL 里读的是另一份 CODEX_HOME；开启后把模型、供应商、插件和 hooks 同步过去")}
          title={t("同步配置到 WSL")}
          tooltip={t("只写 WSL 侧，Windows 侧配置不变；首次覆盖 WSL 侧 config.toml 与 hooks.json 前会各留一份备份。之后 Windows 侧配置有变化时，在发行版运行期间自动同步。")}
        >
          <Switch
            disabled={!status || busy}
            label={t("同步配置到 WSL")}
            on={enabled}
            onToggle={() => void request("save", { enabled: !enabled })}
          />
        </CxRow>
        {enabled ? (
          <>
            <CxRow className="cx-set-sub" detail={t("同步到这个发行版里的 ~/.codex（或其中设置的 CODEX_HOME）")} title={t("发行版")}>
              <AppSelect
                ariaLabel={t("发行版")}
                disabled={busy}
                onChange={(distro) => void request("save", { distro })}
                options={wslDistroOptions(status?.distros ?? [], status?.distro ?? "").map((option) => ({ value: option.value, label: show(option.label) }))}
                value={status?.distro ?? ""}
              />
            </CxRow>
            <CxRow
              badges={status?.last ? <CxBadge>{status.last.ok ? t("已同步") : t("失败")}</CxBadge> : null}
              className="cx-set-sub"
              detail={error || show(lastSyncText(status?.last ?? null, (atMs) => new Date(atMs).toLocaleString()))}
              title={t("同步状态")}
            >
              <button className="cx-secondary" disabled={busy} onClick={() => void request("run")} type="button">
                <RefreshCw />
                {t("立即同步")}
              </button>
            </CxRow>
            {warnings.map((warning) => (
              <CxRow className="cx-set-sub" detail={warning} key={warning} muted title={t("提示")} />
            ))}
          </>
        ) : null}
      </CxCard>
    </CxSection>
  );
}
