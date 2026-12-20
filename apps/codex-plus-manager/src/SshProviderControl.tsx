import { invoke } from "@tauri-apps/api/core";
import { useEffect, useRef, useState } from "react";
import { appConfirm } from "./app-dialog";
import { CxCard, CxRow } from "./cx-layout";
import { t, tf } from "./i18n";
import { Menu, MenuItem } from "./ManagementPages";
import { usePolling } from "./use-polling";

type Target = { destination: string; port: number | null };
type Status = { targets: Target[]; active: Target | null; message: string };

function display(target: Target) {
  return target.port ? target.destination + " · " + target.port : target.destination;
}

export function SshProviderControl({ enabled }: { enabled: boolean }) {
  const [current, setCurrent] = useState<Status | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const generation = useRef(0);
  const readStatus = async () => {
    const started = generation.current;
    const status = await invoke<Status>("ssh_provider_session", { action: "status" });
    if (started === generation.current) setCurrent(status);
  };
  useEffect(() => { void readStatus().catch(() => undefined); }, []);
  usePolling(readStatus, 10_000, { enabled: Boolean(current?.active) && !busy, immediate: false });
  const update = async (target: Target | null) => {
    if (busy) return;
    if (target && !(await appConfirm(tf("将临时修改 {0} 上的 ~/.codex/config.toml 并在远端备份。连接期间，能读取远端配置的人可使用本机模型额度。只连接可信的独享服务器。本机 Key 和登录信息不会复制过去。首次使用或断开后可能需要重新连接 Codex。", [display(target)]), {
      title: t("允许 SSH 远端跟随本机供应商？"),
      confirmText: t("连接并跟随"),
    }))) return;
    generation.current++;
    setBusy(true);
    setError("");
    try {
      const status = await invoke<Status>("ssh_provider_session", target
        ? { action: "start", destination: target.destination, port: target.port }
        : { action: "stop" });
      generation.current++;
      setCurrent(status);
    } catch (reason) {
      setError(t(String(reason)));
      await readStatus().catch(() => undefined);
    } finally {
      setBusy(false);
    }
  };
  if (!current || (!current.targets.length && !current.active && !current.message)) return null;
  const { active } = current;
  const description = active
    ? enabled
      ? tf("{0} 的新请求跟随本机当前供应商和默认模型。请保持管理器运行。", [display(active)])
      : t("本机配置切换已关闭，远端请求已暂停。断开可还原远端配置。")
    : enabled
      ? t("让已登记的 Linux 远端通过本机请求模型。需要免交互 SSH、已保存的主机指纹和 Python 3.11+。")
      : t("请先启用本机供应商配置切换并选择可用的供应商。");
  return (
    <CxCard>
      <CxRow
        title={t("SSH 远端跟随供应商（实验）")}
        detail={<>{description}{error || current.message ? <span role="status"> {error || t(current.message)}</span> : null}</>}
      >
        {active ? (
          <button className="cx-secondary" disabled={busy} onClick={() => void update(null)} type="button">
            {busy ? t("正在断开…") : t("断开并还原")}
          </button>
        ) : busy || !enabled ? (
          <button className="cx-secondary" disabled type="button">{busy ? t("正在连接…") : t("选择远端")}</button>
        ) : (
          <Menu label={t("选择远端")} showLabel>
            {current.targets.map((target) => (
              <MenuItem key={display(target)} onClick={() => void update(target)}>{display(target)}</MenuItem>
            ))}
            <MenuItem onClick={() => void readStatus().catch(() => undefined)}>{t("刷新")}</MenuItem>
          </Menu>
        )}
      </CxRow>
    </CxCard>
  );
}
