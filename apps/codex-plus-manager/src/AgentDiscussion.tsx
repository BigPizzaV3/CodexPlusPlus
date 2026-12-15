import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Input } from "@/components/ui/input";
import { AppSelect } from "./AppSelect";
import { CxBanner, CxCard, CxRow, CxSection } from "./cx-layout";
import { t } from "./i18n";
import { errorText } from "./lib/utils";

export function AgentDiscussion({ models }: { models: string[] }) {
  const roles = [t("提案人"), t("审阅人"), t("裁判")];
  const [choices, setChoices] = useState<string[]>([]);
  const [specialties, setSpecialties] = useState(["", "", ""]);
  const [topic, setTopic] = useState("");
  const [turns, setTurns] = useState<{ role: string; model: string; answer: string }[]>([]);
  const [running, setRunning] = useState(false);
  const [stopping, setStopping] = useState(false);
  const [error, setError] = useState("");
  const active = useRef<AbortController | null>(null);
  useEffect(() => () => active.current?.abort(), []);
  const selected = roles.map((_, i) => choices[i] ?? models[i % models.length]);
  const start = async () => {
    if (active.current || !topic.trim() || !selected.every(model => models.includes(model))) return;
    const controller = new AbortController();
    active.current = controller;
    setRunning(true);
    setError("");
    setTurns([]);
    const answers: string[] = [];
    try {
      for (const [index, model] of selected.entries()) {
        const specialty = specialties[index].trim();
        if (controller.signal.aborted) break;
        const answer = await invoke<string>("agent_collaboration_request", {
          action: "discuss", payload: { model, topic: topic.trim(), answers, specialty },
        });
        if (typeof answer !== "string" || !answer.trim()) throw new Error(t("本轮没有返回文本"));
        answers.push(answer);
        setTurns(previous => [...previous, { role: specialty || roles[index], model, answer }]);
      }
    } catch (cause) {
      setError(errorText(cause));
    } finally {
      active.current = null;
      setRunning(false);
      setStopping(false);
    }
  };
  return <CxSection title={t("多模型讨论")}>
    <CxCard>
      {!models.length && !turns.length && !running ? <CxRow title={t("请先为 Codex 接入本地服务并选择模型")} /> : <>
        {roles.map((role, i) => <CxRow title={role} key={i}>
          <Input aria-label={`${role} · ${t("自定义角色")}`} maxLength={48} disabled={running}
            className="agent-discussion-specialty" value={specialties[i]} placeholder={t("自定义角色（可选）")}
            onChange={event => setSpecialties(specialties.map((value, n) => n === i ? event.target.value : value))} />
          <AppSelect ariaLabel={role} className="cx-set-select" options={models.map(model => ({ value: model, label: model }))} value={selected[i] ?? ""} disabled={running} onChange={value => setChoices(selected.map((model, n) => n === i ? value : model))} />
        </CxRow>)}
        <div className="agent-collaboration-form cx-set-block">
          <label className="mg-field"><span>{t("讨论议题")}</span><textarea rows={3} value={topic} disabled={running} onChange={event => setTopic(event.target.value)} /></label>
          <div className="agent-collaboration-form-footer">
            <p className="agent-collaboration-hint">{t("后续模型会收到议题和前面各轮的回答。切换到委派任务不会中断讨论；离开协作页会停止后续轮次。")}</p>
            {running ? <button type="button" className="cx-secondary" disabled={stopping} onClick={() => { active.current?.abort(); setStopping(true); }}>{stopping ? t("正在等待本轮结束") : t("本轮后停止")}</button>
              : <button type="button" className="cx-primary" disabled={!topic.trim() || !selected.every(model => models.includes(model))} onClick={() => void start()}>{t("开始讨论 · 3 次请求")}</button>}
          </div>
          {turns.map(({ role, model, answer }, i) => <div key={i} className="agent-collaboration-output"><strong>{role} · {model}</strong><pre>{answer}</pre></div>)}
          {running && <span role="status">{specialties[turns.length]?.trim() || roles[turns.length]} · {t("正在回答…")}</span>}
          {error && <CxBanner tone="warn" title={error} />}
        </div>
      </>}
    </CxCard>
  </CxSection>;
}
