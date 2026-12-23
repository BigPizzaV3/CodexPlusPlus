import { useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ArchiveRestore, ArrowRight, Boxes, CloudDownload, Folder, PackageCheck, RefreshCw } from "lucide-react";
import { ManagementDrawer, PageButton as Button } from "./ManagementPages";
import { appConfirm } from "./app-dialog";
import { t, tf } from "./i18n";
import type { Notify } from "./SkillDrawers";
import { skillAgentLabel, skillBatchRegistry } from "./skill-agent-batch";
import "./SkillInstaller.css";

type InstallerLink = {
  id: string; mcpId?: string | null; package: string; kind: "npm" | "release"; autoCheck: boolean; issue?: string | null;
};
type InstallerInfo = InstallerLink & {
  root: string; version: string; skillVersion: string;
  engineVersion: string | null; entry: string | null; enabled: boolean; aligned: boolean;
  targets: Record<string, string>; independent: string[]; revision: string; previousVersion: string | null;
};
export type InstallerState = {
  info?: InstallerInfo; latest?: string; error?: string; available?: boolean;
  phase: "inspecting" | "checking" | "idle" | "updating" | "rolling-back";
};
export type SkillInstallers = {
  states: Record<string, InstallerState | undefined>;
  byMcp: Map<string, string>;
  open: (id: string) => void;
  close: () => void;
  discover: (force?: boolean) => void;
};

const consentKey = (name: string) => `codex-plus-plus.installer-check.npm.${name}`;
const automaticCheck = (link: InstallerLink) => {
  if (link.autoCheck) return true;
  try {
    return localStorage.getItem(consentKey(link.package)) === "yes";
  } catch {
    return false;
  }
};
function needsUpdate(info: InstallerInfo, latest: string) {
  const comparison = latest.localeCompare(info.version, "en", { numeric: true });
  return comparison > 0 || (comparison === 0 && !info.aligned);
}

// 生命周期跟随管理器，而不是抽屉。关闭抽屉或切换页面后下载仍由同一个任务持有。
export function useSkillInstallers(notify: Notify, refreshMcp: () => void) {
  const [selected, setSelected] = useState("");
  const [byMcp, setByMcp] = useState(new Map<string, string>());
  const links = useRef(new Map<string, InstallerLink>());
  const generation = useRef(0);
  const [states, setStates] = useState<SkillInstallers["states"]>({});
  const current = useRef<SkillInstallers["states"]>({});
  const checked = useRef(new Map<string, number>());
  const publish = (id: string, state?: InstallerState) => {
    current.current = { ...current.current, [id]: state };
    setStates(current.current);
  };
  const inspect = async (id: string, explicit = false, force = false) => {
    const previous = current.current[id];
    if (previous && (previous.phase === "updating" || previous.phase === "rolling-back" || (!force && previous.phase !== "idle"))) return;
    if (!explicit && !force && Date.now() - (checked.current.get(id) ?? 0) < 300_000) return;
    checked.current.set(id, Date.now());
    let pending: InstallerState = { phase: "inspecting", info: previous?.info };
    publish(id, pending);
    let info: InstallerInfo | null = null;
    try {
      info = await invoke<InstallerInfo | null>("inspect_skill_installer", { id });
      if (current.current[id] !== pending) return;
      if (!info) { publish(id); return; }
      const confirmed = explicit && previous?.info?.package === info.package;
      if (!confirmed && !automaticCheck(info)) {
        publish(id, { phase: "idle", info });
        return;
      }
      pending = { phase: "checking", info };
      publish(id, pending);
      const latest = await invoke<string>("check_skill_installer", { id, revision: info.revision });
      if (current.current[id] !== pending) return;
      publish(id, { phase: "idle", info, latest, available: needsUpdate(info, latest) });
    } catch (error) {
      if (current.current[id] !== pending) return;
      publish(id, { phase: "idle", info: info ?? undefined, error: String(error) });
    }
  };
  const discover = async (force = false) => {
    const ticket = ++generation.current;
    try {
      const found = await invoke<InstallerLink[]>("list_skill_installers");
      if (ticket !== generation.current) return;
      const next = new Map(found.map(link => [link.id, link]));
      setByMcp(new Map(found.flatMap(link => link.mcpId ? [[link.mcpId, link.id] as const] : [])));
      for (const id of links.current.keys()) {
        const phase = current.current[id]?.phase;
        if (!next.has(id) && phase !== "updating" && phase !== "rolling-back") {
          checked.current.delete(id);
          publish(id);
        }
      }
      for (const [id, link] of next) {
        const old = links.current.get(id);
        const phase = current.current[id]?.phase;
        if (phase === "updating" || phase === "rolling-back") continue;
        if (link.issue) {
          publish(id, { phase: "idle", error: link.issue });
        } else {
          void inspect(id, false, force || !old || old.package !== link.package || old.mcpId !== link.mcpId || !!old.issue);
        }
      }
      links.current = next;
    } catch (error) {
      if (ticket === generation.current) void notify(t("联合检查失败"), String(error), "failed");
    }
  };
  const open = (id: string) => {
    setSelected(id);
    if (!links.current.get(id)?.issue) void inspect(id);
  };
  const apply = async (state: InstallerState, rollback: boolean) => {
    const info = state.info!;
    const { id, revision, root } = info;
    const version = rollback ? info.previousVersion! : state.latest!;
    const action = t(rollback ? "联合回退" : info.version === version ? "修复配套文件" : "联合更新");
    const paths = Object.values(info.targets);
    if (!await appConfirm([`${info.package}  ${info.version} → ${version}`,
      tf("将先备份以下 {0} 个位置，再切换配套组件。", [paths.length]), ...paths,
      info.entry ? t("Codex MCP 将在下次启动该服务时使用新入口。") : t("同时替换当前平台的引擎。")].join("\n"),
      { title: action, confirmText: action, danger: rollback || !info.aligned })) return;
    if (current.current[id]?.info !== info || !skillBatchRegistry.reserveLocal(id, "local")) {
      void notify(action, t("安装状态已变化或正在操作，请重新检查。"), "failed");
      return;
    }
    publish(id, { ...state, error: undefined, phase: rollback ? "rolling-back" : "updating" });
    try {
      const result = await invoke<InstallerInfo>("apply_skill_installer", { request: { id, revision, root, version, rollback } });
      publish(id, { phase: "idle", info: result, latest: state.latest,
        available: !!state.latest && needsUpdate(result, state.latest) });
      if (info.entry) refreshMcp();
      void notify(action, `${result.package} · ${result.version}`, "ok");
    } catch (error) {
      publish(id, { phase: "idle", info, error: String(error) });
      void notify(action, String(error), "failed");
    } finally {
      skillBatchRegistry.releaseLocal(id);
      skillBatchRegistry.notifySettled(Symbol(id));
    }
  };
  const state: InstallerState = states[selected] ?? { phase: "idle", error: t("未识别到配套的本地安装。请核对安装位置与 MCP 配置。") };
  const close = () => setSelected("");
  return {
    installers: { states, byMcp, open, close, discover },
    drawer: selected ? <InstallerDrawer id={selected} state={state} onClose={close}
      onRefresh={() => links.current.get(selected)?.issue ? void discover(true) : void inspect(selected, true)}
      onApply={rollback => void apply(state, rollback)} /> : null,
  };
}

export function InstallerDrawer({ id, state, onClose, onRefresh, onApply }: {
  id: string; state: InstallerState; onClose: () => void; onRefresh: () => void; onApply: (rollback: boolean) => void;
}) {
  const { info, phase, latest, error, available } = state;
  const running = phase === "updating" || phase === "rolling-back";
  const label = phase === "updating" ? t("正在后台联合更新…") : phase === "rolling-back" ? t("正在后台回退…")
    : phase === "inspecting" ? t("正在核对本地安装…") : phase === "checking" ? t("正在查询发布版本…") : "";
  return <ManagementDrawer title={t("安装器联合管理")} onClose={onClose} dismissOnBackdrop={false}
    footer={info && (running || available || info.previousVersion) && <div className="si-actions">
      {running ? <Button primary onClick={onClose}>{t("在后台继续")}</Button> : <>
        {info.previousVersion && <Button onClick={() => onApply(true)}>
          <ArchiveRestore size={15}/>{tf("联合回退到 {0}", [info.previousVersion])}</Button>}
        {available && <Button primary onClick={() => onApply(false)}>
          <CloudDownload size={15}/>{t(info.version === latest ? "修复配套文件" : "备份并联合更新")}</Button>}
      </>}
    </div>}>
    <div className="sk-installer">
      <div className="si-heading">
        <PackageCheck size={22} aria-hidden="true" />
        <div><strong>{info?.package || id}</strong>
          {info && <small>{info.kind === "release" ? t("发布归档与平台引擎") : t("npm 项目运行时")}</small>}
        </div>
        <Button disabled={phase !== "idle"} onClick={onRefresh}>
          <RefreshCw size={14} className={phase === "checking" ? "animate-spin" : undefined}/>{t("检查更新")}
        </Button>
      </div>
      {label && <div role="status">{label}</div>}
      {error && <div role="alert">{error}</div>}
      {info && <>
        <div className="si-versions" data-available={!!available}>
          <div><small>{t("当前版本")}</small><strong>{info.version}</strong></div>
          <ArrowRight size={17} aria-hidden="true" />
          <div><small>{t("发布版本")}</small><strong>{latest ?? "..."}</strong></div>
          {latest && <span>{t(available ? info.version === latest ? "可修复" : "可更新" : "无需更新")}</span>}
        </div>
        {!info.autoCheck && <label key={info.package} className="si-consent">
          <input type="checkbox" defaultChecked={automaticCheck(info)} disabled={running} onChange={event => {
            if (event.currentTarget.checked) {
              try {
                localStorage.setItem(consentKey(info.package), "yes");
              } catch {
                // 受限存储环境下忽略持久化错误。
              }
              if (!latest && phase === "idle") onRefresh();
            } else {
              try {
                localStorage.removeItem(consentKey(info.package));
              } catch {
                // 受限存储环境下忽略持久化错误。
              }
            }
          }}/>
          {t("自动向 npm 公共仓库检查此包的更新")}
        </label>}
        {info.kind === "npm" && !info.autoCheck && <small>{t("安装更新需要 npm 11.17 或更高版本。检查版本和回退不受影响。")}</small>}
        {!info.aligned && <div className="si-warning">{t(info.entry ? "本地 Skill 与运行时附带的版本不同，联合更新会替换本地修改。" : "引擎缺失或校验不一致。")}</div>}
        <section>
          <h3><Boxes size={15}/>{t("配套组件")}</h3>
          <dl>
            <dt>Skill</dt><dd>{id} · {info.skillVersion}</dd>
            {info.entry ? <><dt>Codex MCP</dt><dd>{info.mcpId} · {t(info.enabled ? "已启用" : "已停用")}<code>{info.entry}</code></dd></>
              : <><dt>{t("配套引擎")}</dt><dd>{info.engineVersion}</dd></>}
          </dl>
        </section>
        <section>
          <h3><Folder size={15}/>{t("更新范围")} <small>{Object.keys(info.targets).length}</small></h3>
          {Object.entries(info.targets).map(([root, path]) => <div key={root} className="si-location">
            <strong>{root === "shared" ? t("共享目录") : root === "source" ? t("本地基准") : skillAgentLabel(root)}</strong>
            <code>{path}</code></div>)}
        </section>
        {!!info.independent.length && <section><h3>{t("保持独立，不会修改")}</h3>
          {info.independent.map(path => <code key={path}>{path}</code>)}</section>}
        {info.entry && <small>{t("Codex MCP 将在下次启动该服务时使用新入口。")}</small>}
      </>}
    </div>
  </ManagementDrawer>;
}
