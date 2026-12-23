import { createContext, useContext, useEffect, useId, useState } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { CxLoading } from "./cx-layout";
import { isVsCodeChat } from "./gateway-model";
import { t, tf } from "./i18n";
import { useModalShell } from "./use-modal-shell";

type ConfigView = { source: string; inputFormat: string; contents: string; editable: boolean };

export type ConfigTarget = { agent: string; name: string };
export const OpenAgentConfig = createContext<((target: ConfigTarget) => void) | null>(null);

const copilotByok = "chat.agentHost.byokModels.enabled";
const codexPreferHost = "chat.editor.codex.preferAgentHost";

export function AgentConfigButton({ agent, name }: ConfigTarget) {
  const open = useContext(OpenAgentConfig);
  return (
    <Button size="sm" type="button" variant="ghost" onClick={() => open?.({ agent, name })}>
      {agent === "codex" ? t("编辑通用配置") : isVsCodeChat(agent) ? t("框架设置") : t("编辑配置")}
    </Button>
  );
}

export function AgentConfigDialog({ agent, name, onClose }: ConfigTarget & {
  onClose: () => void;
}) {
  const [view, setView] = useState<ConfigView | null>(null);
  const [draft, setDraft] = useState("");
  const [preset, setPreset] = useState<string | null>(null);
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  const titleId = useId();
  const editorId = useId();
  const { backdropProps, dialogProps, requestClose } = useModalShell<HTMLDivElement>({
    labelledBy: titleId,
    // 改了没保存时，Esc / 点遮罩 / 点「关闭」先确认，和其他编辑弹窗一致。
    dirty: view !== null && draft !== view.contents,
    onClose: () => { if (!saving) onClose(); },
  });
  useEffect(() => {
    let current = true;
    invoke<ConfigView>("read_agent_config", { agent }).then(result => {
      if (current) { setView(result); setDraft(result.contents); setPreset(null); }
    }).catch(reason => { if (current) setError(String(reason)); });
    return () => { current = false; };
  }, [agent]);
  const save = async () => {
    if (!view?.editable || saving) return;
    setSaving(true);
    setError("");
    try {
      await invoke<ConfigView>("save_agent_config", {
        agent,
        original: { source: view.source, contents: view.contents },
        contents: draft,
      });
      onClose();
    } catch (reason) { setError(String(reason)); } finally { setSaving(false); }
  };
  // 只处理后端返回的白名单 JSON 和本组件生成的 JSON。手写草稿可有注释和重复键，交给 Rust 校验。
  const managed = preset ?? view?.contents;
  const manual = draft !== managed;
  const prefs = view?.editable && isVsCodeChat(agent) && managed
    ? JSON.parse(managed) as Record<string, unknown> : null;
  const togglePreference = (key: typeof copilotByok | typeof codexPreferHost, enabled: boolean) => {
    if (!prefs || manual || saving) return;
    const next = { ...prefs };
    if (next[key] === enabled) delete next[key];
    else next[key] = enabled;
    const contents = JSON.stringify(next, null, 2);
    setPreset(contents);
    setDraft(contents);
  };
  const title = tf("编辑 {0} 配置", [name]);
  return createPortal(<div className="gw-modal-backdrop gw-portal" {...backdropProps}>
    <div className="gw-modal" {...dialogProps}>
      <header>
        <strong id={titleId}>{title}</strong>
        <button aria-label={t("关闭")} className="gw-icon-button" disabled={saving} onClick={() => void requestClose()} type="button"><X className="h-4 w-4" /></button>
      </header>
      <div className="gw-modal-body">
        {!view && !error ? <CxLoading /> : null}
        {view ? <>
          <p>{t("配置来源")}：<code>{view.source}</code></p>
          {view.editable ? <>
            {prefs ? <>
              <p>{t("仅编辑默认配置，保存后生效。Copilot 自备模型为实验功能。切换到 Codex 扩展需先安装并启用 OpenAI 扩展，再重启 VS Code。")}</p>
              <div className="flex flex-wrap gap-2">
                <Button size="sm" type="button" variant="outline" disabled={manual || saving}
                  onClick={() => togglePreference(copilotByok, true)}>
                  {prefs[copilotByok] === true ? t("Copilot 自备模型恢复默认") : t("在 Copilot 启用自备模型")}
                </Button>
                <Button size="sm" type="button" variant="outline" disabled={manual || saving}
                  onClick={() => togglePreference(codexPreferHost, false)}>
                  {prefs[codexPreferHost] === false ? t("Codex 框架恢复默认") : t("在 Chat 使用 Codex 扩展")}
                </Button>
              </div>
              {manual ? <p>{t("手动编辑期间已暂停快捷设置，以保留你的草稿。")}</p> : null}
            </> : null}
            <label htmlFor={editorId}>{tf("输入格式：{0}", [view.inputFormat])}</label>
            <textarea id={editorId} className="relay-file-textarea" rows={12} spellCheck={false} disabled={saving}
              value={draft} onChange={event => setDraft(event.currentTarget.value)} />
          </> : <p>{t("配置只读")}</p>}
        </> : null}
        {error ? <p role="alert" className="gw-disconnect-error">{error}</p> : null}
      </div>
      <footer><Button size="sm" type="button" variant="secondary" disabled={saving} onClick={requestClose}>{t("关闭")}</Button>
        {view?.editable ? <Button size="sm" type="button" disabled={saving || draft === view.contents} onClick={() => void save()}>{t("保存")}</Button> : null}
      </footer>
    </div>
  </div>, document.body);
}
