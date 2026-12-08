/** 「工作位置：WSL」配置同步（#3235）的纯逻辑。
 *
 * 后端命令 `codex_wsl_sync_request(action, payload)` 的字段与 Rust 侧一一对应（camelCase）。
 * 这里不直接翻译（便于 node 测试）：文案以「中文原文 + 参数」返回，界面用 `t` / `tf` 显示。 */

export type WslSyncReport = {
  distro: string;
  linuxHome: string;
  configChanged: boolean;
  filesWritten: string[];
  warnings: string[];
};

export type WslSyncLast =
  | { ok: true; atMs: number; report: WslSyncReport }
  | { ok: false; atMs: number; error: string };

export type WslSyncStatus = {
  supported: boolean;
  enabled: boolean;
  distro: string;
  distros: string[];
  target: { distro: string; linuxHome: string } | null;
  last: WslSyncLast | null;
  /** `save`（开着时）/ `run` 这一次同步的结果。 */
  sync?: { ok: true; report: WslSyncReport } | { ok: false; error: string };
};

export type WslText = { text: string; args: string[] };

/** 发行版下拉：空值是 WSL 默认发行版；已保存但这次没列出来的发行版也保留成一项，免得显示成别的。 */
export function wslDistroOptions(distros: string[], saved: string): Array<{ value: string; label: WslText }> {
  const names = saved && !distros.includes(saved) ? [...distros, saved] : distros;
  return [
    { value: "", label: { text: "默认发行版", args: [] } },
    ...names.map((name) => ({ value: name, label: { text: "{0}", args: [name] } })),
  ];
}

/** 上次同步的一行说明。 */
export function lastSyncText(last: WslSyncLast | null, formatTime: (atMs: number) => string): WslText {
  if (!last) return { text: "还没有同步过", args: [] };
  const at = formatTime(last.atMs);
  if (!last.ok) return { text: "{0} 同步失败：{1}", args: [at, last.error] };
  return { text: "{0} 已同步到 {1} 的 {2}", args: [at, last.report.distro, last.report.linuxHome] };
}

/** 这次操作要显示的错误：命令本身失败或同步失败。 */
export function syncErrorOf(status: WslSyncStatus): string {
  return status.sync && !status.sync.ok ? status.sync.error : "";
}
