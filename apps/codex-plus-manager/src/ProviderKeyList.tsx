/** 共享供应商详情里的「Key」一行（#2782）：列出已保存的 Key（只显示头尾），每个可单独临时停用、替换、删除，也能再加一个。
 *
 * Key 原文从不发到界面：后端只给标识和打码后的样子，临时停用 / 替换 / 删除 / 测试按标识操作；新填的 Key 只在提交时发给后端。
 */
import { useCallback, useState } from "react";
import { Eye, EyeOff, PauseCircle, Pencil, PlayCircle, Plus, Trash2, Zap } from "lucide-react";
import { appConfirm } from "./app-dialog";
import { t, tf } from "./i18n";
import { findKeyHealth, type GatewayPoolEntry, type KeyHealthView } from "./gateway-model";
import type { Run } from "./gateway-ui";
import { useEscapeLayer } from "./use-escape-layer";

/** 正在填写的 Key：替换某个已保存的 Key，或新加一个。 */
type Editing = { mode: "replace"; keyId: string; masked: string } | { mode: "add" };

export function ProviderKeyList({
  entry,
  busy,
  run,
  onTest,
  healthKeys,
  readOnly = false,
}: {
  entry: GatewayPoolEntry;
  busy: string | null;
  run: Run;
  onTest: (keyId: string) => void;
  healthKeys?: KeyHealthView[];
  /** 关联 Codex 直连的供应商在此页只读 Key 列表，仍允许内存态临时停用 / 启用与单 Key 测试。 */
  readOnly?: boolean;
}) {
  const keys = entry.keys ?? [];
  const [editing, setEditing] = useState<Editing | null>(null);
  const [value, setValue] = useState("");
  const [showKey, setShowKey] = useState(false);
  const open = (next: Editing) => {
    setValue("");
    setShowKey(false);
    setEditing(next);
  };
  const close = useCallback(() => {
    setValue("");
    setShowKey(false);
    setEditing(null);
  }, []);
  // 内联编辑框挂入全局 Esc 栈，按 Esc 仅关闭此处编辑而不穿透关闭外层供应商弹窗。
  useEscapeLayer(Boolean(editing), close);
  const submit = async () => {
    const key = value.trim();
    if (!editing || !key) return;
    const ok = editing.mode === "add"
      ? await run(`key-add:${entry.id}`, "add_gateway_provider_key", { id: entry.id, key }, t("添加 Key"))
      : await run(`key-replace:${entry.id}`, "replace_gateway_provider_key", { id: entry.id, keyId: editing.keyId, key }, t("替换 Key"));
    if (ok) close();
  };
  const remove = async (keyId: string, masked: string) => {
    const ok = await appConfirm(tf("删除 Key「{0}」？删除后它不再参与轮换，用它的会话会换用别的 Key。", [masked]), { title: t("删除 Key"), confirmText: t("删除"), danger: true });
    if (ok) await run(`key-delete:${entry.id}`, "delete_gateway_provider_key", { id: entry.id, keyId }, t("删除 Key"));
  };
  const toggleTempDisabled = (keyId: string, disabled: boolean) =>
    void run(
      `key-temp:${entry.id}:${keyId}`,
      "set_gateway_key_temporarily_disabled",
      { relayId: entry.id, keyId, disabled },
      disabled ? t("临时停用 Key") : t("重新启用 Key"),
      true,
    );
  const last = keys.length < 2;
  return (
    <div className="gw-key-list">
      {keys.map((key) => {
        const health = findKeyHealth(healthKeys, entry.id, key.id, keys.length);
        const tempDisabled = Boolean(health?.manuallyDisabled);
        return (
        <span
          className="gw-key-item"
          data-editing={editing?.mode === "replace" && editing.keyId === key.id}
          data-temp-disabled={tempDisabled || undefined}
          key={key.id}
        >
          <code className="gw-chip">{key.masked}</code>
          {tempDisabled ? (
            <span className="gw-key-temp-badge" title={t("仅保存在内存中，重启后自动恢复")}>
              {t("临时停用")}
            </span>
          ) : null}
          {/* 临时停用 / 重新启用：仅保存在内存中，重启后自动恢复，不修改 Key 配置。 */}
          <button
            aria-label={tempDisabled ? tf("重新启用 Key {0}", [key.masked]) : tf("临时停用 Key {0}", [key.masked])}
            aria-pressed={tempDisabled}
            className={`gw-icon-button gw-inline-icon${tempDisabled ? " gw-inline-resume" : ""}`}
            disabled={busy !== null}
            onClick={() => toggleTempDisabled(key.id, !tempDisabled)}
            title={tempDisabled ? t("重新启用这个 Key，恢复参与选择") : t("临时停用这个 Key（仅存内存，重启后自动恢复）")}
            type="button"
          >
            {tempDisabled ? <PlayCircle className="h-3.5 w-3.5" /> : <PauseCircle className="h-3.5 w-3.5" />}
          </button>
          {/* 只用这个 Key 发一条测试请求（按标识选，Key 原文不经过界面）。 */}
          <button
            aria-label={tf("测试 Key {0}", [key.masked])}
            className="gw-icon-button gw-inline-icon"
            disabled={busy !== null}
            onClick={() => onTest(key.id)}
            title={t("只用这个 Key 发一条测试请求")}
            type="button"
          >
            <Zap className="h-3.5 w-3.5" />
          </button>
          {readOnly ? null : (
            <>
              <button
                aria-label={tf("替换 Key {0}", [key.masked])}
                className="gw-icon-button gw-inline-icon"
                disabled={busy !== null}
                onClick={() => open({ mode: "replace", keyId: key.id, masked: key.masked })}
                title={t("替换这个 Key")}
                type="button"
              >
                <Pencil className="h-3.5 w-3.5" />
              </button>
              <button
                aria-label={tf("删除 Key {0}", [key.masked])}
                className="gw-icon-button gw-inline-icon gw-inline-danger"
                disabled={busy !== null || last}
                onClick={() => void remove(key.id, key.masked)}
                title={last ? t("至少要保留一个 Key，要换掉它请用替换") : t("删除这个 Key")}
                type="button"
              >
                <Trash2 className="h-3.5 w-3.5" />
              </button>
            </>
          )}
        </span>
        );
      })}
      {readOnly ? null : editing ? (() => {
        const keyInputProps = {
          "aria-label": editing.mode === "add" ? t("新的 API Key") : tf("替换 Key {0}", [editing.masked]),
          autoComplete: "off",
          autoFocus: true,
          className: "gw-inline-input gw-key-input",
          onChange: (event: React.ChangeEvent<HTMLInputElement>) => setValue(event.currentTarget.value),
          onKeyDown: (event: React.KeyboardEvent<HTMLInputElement>) => {
            if (event.key === "Enter") {
              event.preventDefault();
              event.stopPropagation();
              void submit();
            }
          },
          placeholder: editing.mode === "add" ? "sk-..." : tf("替换 {0} 的新 Key", [editing.masked]),
          spellCheck: false,
          value,
        };
        return (
        <div className="gw-key-editor">
          {showKey ? <input {...keyInputProps} type="text" /> : <input {...keyInputProps} type="password" />}
          <button
            aria-label={showKey ? t("隐藏 API Key") : t("显示 API Key")}
            aria-pressed={showKey}
            className="gw-icon-button gw-inline-icon"
            onClick={() => setShowKey((shown) => !shown)}
            title={showKey ? t("隐藏 API Key") : t("显示 API Key")}
            type="button"
          >
            {showKey ? <EyeOff className="h-3.5 w-3.5" /> : <Eye className="h-3.5 w-3.5" />}
          </button>
          <button className="gw-text-button strong" disabled={busy !== null || !value.trim()} onClick={() => void submit()} type="button">{t("保存")}</button>
          <button className="gw-text-button" onClick={close} type="button">{t("取消")}</button>
        </div>
        );
      })() : (
        <button className="gw-text-button" disabled={busy !== null} onClick={() => open({ mode: "add" })} type="button">
          <Plus className="h-3.5 w-3.5" />
          {t("添加 Key")}
        </button>
      )}
    </div>
  );
}
