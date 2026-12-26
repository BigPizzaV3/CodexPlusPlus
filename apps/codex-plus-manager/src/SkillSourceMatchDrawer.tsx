import { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Pause, Play, Plus, RefreshCw, Search } from "lucide-react";
import { AppSelect } from "./AppSelect";
import { CxSearch } from "./cx-layout";
import { ManagementDrawer } from "./ManagementPages";
import { SkillRepoUrlInput } from "./SkillDrawers";
import { t, tf } from "./i18n";
import { parseSkillRepository, resolveSkillSource, type SkillRepository } from "./skill-repository";
import { discardSkillSourceScan, getSkillSourceScan, skillSourceRepoKey as keyOfRepo, type SkillSourceMatch as Match } from "./skill-source-scan";
import "./SkillSourceMatchDrawer.css";

export type SourceSelection = Pick<Match, "previewId" | "localId" | "repoKey" | "repoPath"> & { manual?: boolean; localPath?: string };
type ApplyResult = { status: string; message: string; applied?: { localId: string }[] };
const keyOfCandidate = (candidate: Match) => JSON.stringify([candidate.repoKey, candidate.repoPath]);
const evidenceLabel = (kind: string) => {
  const labels: Record<string, string> = {
    "manifest-link": t("说明中的链接"),
    "script-link": t("脚本中的链接"),
    package: t("包元数据"),
    receipt: t("安装收据"),
    lock: t("锁文件"),
    "git-remote": "Git remote",
  };
  return labels[kind] || kind;
};

export function SkillSourceMatchDrawer({ repos, id, localPath, agentLabel, currentRepoKey, currentRepoPath, searchAll, localSkillIds, onClose, onAddRepo, onApply }: {
  repos: SkillRepository[];
  id?: string;
  localPath?: string;
  agentLabel?: string;
  currentRepoKey?: string;
  currentRepoPath?: string;
  searchAll?: boolean;
  localSkillIds: string[];
  onClose: () => void;
  onAddRepo: (repo: SkillRepository) => Promise<SkillRepository | null>;
  onApply: (selections: SourceSelection[]) => Promise<ApplyResult>;
}) {
  const scan = useMemo(() => getSkillSourceScan((command, args) => invoke(command, args), id, localPath), [id, localPath]);
  const [snapshot, setSnapshot] = useState(scan.getSnapshot);
  const [action, setAction] = useState<"add" | "apply" | null>(null);
  const [selected, setSelected] = useState<Record<string, string>>({});
  const [input, setInput] = useState("");
  const [query, setQuery] = useState("");
  const [feedback, setFeedback] = useState("");
  const pending = useRef(false);
  const searchOnOpen = useRef(searchAll);
  const evidenceIds = (id ? [id] : [...new Set(localSkillIds)].sort()).join("\0");
  const repoKeys = repos.map(keyOfRepo).join("\0");
  const { status, candidates, warnings, progress, currentRepo, evidence, evidenceErrors, evidenceScanning } = snapshot;
  const knownRepos = snapshot.repos;
  const editingSource = !!id && !!input.trim();
  const showResults = !editingSource && (!id || knownRepos.length > 0);
  const matchingOnly = !!searchAll && snapshot.selectedPath === undefined;
  const scanning = status === "scanning" || status === "idle";
  const busy = action !== null;
  const shortenHomePath = (value: string) => value
    .replace(/^\\\\\?\\UNC\\/i, "\\\\").replace(/^\\\\\?\\(?=[A-Za-z]:\\)/, "")
    .replace(/^\/(?:Users|home)\/[^/]+(?=\/|$)/, "~")
    .replace(/^[A-Za-z]:\\Users\\[^\\]+(?=\\|$)/, "~");

  useEffect(() => {
    const unsubscribe = scan.subscribe(() => setSnapshot(scan.getSnapshot()));
    setSnapshot(scan.getSnapshot());
    if (id) {
      const previous = scan.getSnapshot();
      if (searchOnOpen.current) {
        searchOnOpen.current = false;
        // 重新打开时接续同一安装位置的后台查询，手动指定过的路径或旧结果则重新匹配。
        if (previous.selectedPath !== undefined || previous.status === "idle" || previous.status === "complete"
          || previous.repos.map(keyOfRepo).join("\0") !== repoKeys) scan.restart(repos, [id]);
      } else if (previous.status === "idle") {
        scan.focus(repos.find(repo => keyOfRepo(repo) === currentRepoKey) || (repos.length === 1 ? repos[0] : undefined));
      }
    } else scan.ensure(repos, evidenceIds ? evidenceIds.split("\0") : []);
    return unsubscribe;
  }, [scan, repoKeys, evidenceIds, currentRepoKey, id]);

  const groups = useMemo(() => {
    const result = new Map<string, typeof candidates>();
    if (editingSource) return result;
    for (const candidate of candidates) {
      if (matchingOnly && candidate.manual) continue;
      const group = result.get(candidate.localId) || [];
      if (!group.some((item) => keyOfCandidate(item) === keyOfCandidate(candidate))) group.push(candidate);
      result.set(candidate.localId, group);
    }
    for (const group of result.values()) group.sort((a, b) => Number(b.exact) - Number(a.exact)
      || Number(a.manual) - Number(b.manual) || keyOfCandidate(a).localeCompare(keyOfCandidate(b)));
    return result;
  }, [candidates, editingSource, matchingOnly]);
  const choices = Object.entries(selected).map(([localId, key]) => groups.get(localId)?.find((item) => keyOfCandidate(item) === key));
  const complete = choices.length > 0 && choices.every((item) => item && !item.conflict) && new Set(choices.map((item) => keyOfCandidate(item!))).size === choices.length;
  const needle = query.trim().toLowerCase();
  // 按名称命中整个 Skill 时列出它的全部来源；已勾选的来源始终保留，便于核对本次关联。
  const rows = [...groups].flatMap(([localId, options]) => {
    const matchesSkill = !id && `${localId} ${options[0]?.localName || ""}`.toLowerCase().includes(needle);
    const filtered = !needle || matchesSkill ? options
      : options.filter(item => `${item.repoKey} ${item.repoPath} ${item.remoteName}`.toLowerCase().includes(needle));
    const choice = options.find(item => keyOfCandidate(item) === selected[localId]);
    if (!id && !filtered.length && !choice) return [];
    const visible = choice && !filtered.includes(choice) ? [choice, ...filtered] : filtered;
    return [{ localId, options, choice, visible }];
  });

  const add = async (value = input) => {
    const source = id ? resolveSkillSource(value, repos) : null;
    const parsed = id ? source?.repo : parseSkillRepository(value);
    if (!parsed) {
      setFeedback(t("无法识别仓库地址，请输入 GitHub 链接或 owner/repo。"));
      return;
    }
    if (!id && knownRepos.some((repo) => keyOfRepo(repo).toLowerCase() === keyOfRepo(parsed).toLowerCase())) {
      setFeedback(t("该仓库已添加。"));
      return;
    }
    if (pending.current) return;
    pending.current = true; setAction("add"); setFeedback("");
    try {
      if (id) { setSelected({}); setQuery(""); }
      const added = source?.existing ? parsed : await onAddRepo(parsed);
      if (added) {
        if (source) scan.focus(added, source.path, source.manifest, !source.existing);
        else scan.addRepo(added);
        setInput("");
      }
      else setFeedback(t("仓库未添加，请检查地址和网络。"));
    } catch (error) { setFeedback(String(error)); }
    finally { pending.current = false; setAction(null); }
  };
  const apply = async () => {
    if (!complete || scanning || pending.current) return;
    pending.current = true; setAction("apply"); setFeedback("");
    try {
      const selections = choices.map((choice) => {
        const { previewId, localId, repoKey, repoPath, manual } = choice!;
        return { previewId, localId, repoKey, repoPath, ...(manual ? { manual: true } : {}), ...(localPath ? { localPath } : {}) };
      });
      const result = await onApply(selections);
      if (result.status === "ok") {
        discardSkillSourceScan(scan, id, localPath);
        onClose();
      } else {
        if (result.applied?.length) {
          const applied = result.applied.map((item) => item.localId);
          scan.consume(applied);
          setSelected((old) => Object.fromEntries(Object.entries(old).filter(([localId]) => !applied.includes(localId))));
        }
        setFeedback(result.message);
      }
    } catch (error) { setFeedback(String(error)); }
    finally { pending.current = false; setAction(null); }
  };

  return <ManagementDrawer title={searchAll ? t("查询匹配仓库") : id ? t(currentRepoKey?.includes("/") ? "重新关联仓库来源" : "关联 GitHub 仓库") : t("匹配仓库来源")} closeDisabled={busy} dismissOnBackdrop={false} onClose={busy ? () => {} : onClose}
    footer={<>
      {!scanning && !editingSource && <button type="button" className="mg-icon-button" title={t("重新匹配")} aria-label={t("重新匹配")} disabled={busy}
        onClick={() => { setSelected({}); setFeedback(""); scan.restart(knownRepos, evidenceIds ? evidenceIds.split("\0") : [], snapshot.selectedPath, snapshot.manifest); }}><RefreshCw size={14}/></button>}
      {status === "paused" && <button type="button" className="cx-secondary" disabled={busy} onClick={() => scan.resume()}><Play size={14}/>{t("继续扫描")}</button>}
      <button type="button" className="cx-secondary" disabled={busy} onClick={onClose}>{t("关闭")}</button>
      {scanning ? <button type="button" className="cx-primary" disabled={busy || status === "idle"} onClick={() => scan.pause()}><Pause size={14}/>{t("暂停扫描")}</button>
        : <button type="button" className="cx-primary" disabled={busy || !complete} onClick={() => void apply()}>{action === "apply" ? t("正在关联来源…") : tf("关联所选 {0} 项", [choices.length])}</button>}
    </>}>
    {id && <dl className="mg-detail">
      <dt>Skill</dt><dd><strong>{id}</strong></dd>
      {localPath && <><dt>{t("所选安装位置")}</dt><dd title={localPath}>{agentLabel ? `${agentLabel} · ${shortenHomePath(localPath)}` : shortenHomePath(localPath)}</dd></>}
      {currentRepoKey?.includes("/") && <><dt>{t("当前来源")}</dt><dd>{currentRepoKey.split(":", 1)[0]} / {currentRepoPath || "/"}</dd></>}
    </dl>}
    {searchAll && !repos.length && <p className="mg-muted">{t("尚未添加仓库，可输入 GitHub 地址进行匹配。")}</p>}
    <SkillRepoUrlInput className="mg-source-add" label={t("GitHub 仓库地址")} value={input} disabled={busy} busy={action === "add"}
      onChange={(value) => { setInput(value); setFeedback(""); if (id) setSelected({}); }} onSubmit={() => void add()}
      icon={id ? <Search size={14}/> : <Plus size={14}/>} buttonLabel={t(id ? "匹配此仓库" : "检查并添加")} busyLabel={t("正在检查仓库…")} />
    {id && repos.length > 0 && <div className="mg-source-scope">
      <AppSelect ariaLabel={t("已添加的仓库")} placeholder={t("已添加的仓库")}
        value={showResults && snapshot.selectedPath !== undefined ? keyOfRepo(knownRepos[0]) : ""}
        options={repos.map(repo => ({ value: keyOfRepo(repo), label: keyOfRepo(repo) }))} disabled={busy}
        onChange={key => {
          setSelected({}); setFeedback(""); setInput(""); setQuery("");
          scan.focus(repos.find(repo => keyOfRepo(repo) === key));
        }}/>
      {repos.length > 1 && !matchingOnly && <button type="button" disabled={busy} className="cx-secondary" onClick={() => {
        setSelected({}); setFeedback(""); setInput(""); setQuery(""); scan.restart(repos, [id]);
      }}><Search size={14}/>{t("扫描全部仓库")}</button>}
    </div>}
    {feedback && <p className="mg-warning" role="alert">{feedback}</p>}
    {evidenceErrors.length > 0 && <p className="mg-warning" role="alert">{evidenceErrors.join(t("；"))}</p>}
    {evidenceScanning && <p className="mg-muted" role="status">{t(status === "paused" ? "正在完成当前线索" : "正在检查本地来源线索")}</p>}
    {evidence.length > 0 && <section><strong>{t("本地发现的仓库候选")}</strong>{[...evidence].sort((a, b) =>
      Number(["manifest-link", "script-link"].includes(a.kind)) - Number(["manifest-link", "script-link"].includes(b.kind))
      || a.localId.localeCompare(b.localId) || a.repo.localeCompare(b.repo)).map((item, index) => <div className="mg-source-row" key={`${item.localId}:${item.repo}:${item.path}:${index}`}>
      <div><strong>{item.repo}</strong><small>{id ? evidenceLabel(item.kind) : `${item.localId} · ${evidenceLabel(item.kind)}`}</small></div>
      <div><small title={item.path}>{shortenHomePath(item.path)}</small><button type="button" className="cx-secondary" disabled={busy}
        onClick={() => id ? void add(item.repo) : setInput(`https://github.com/${item.repo}`)}>{t(id ? "匹配此仓库" : "填入仓库地址")}</button></div>
    </div>)}</section>}
    {showResults && snapshot.selectedPath && <code className="mg-source-path">{snapshot.selectedPath}</code>}
    {showResults && <p className="mg-muted" role="status">{scanning
      ? `${tf("正在检查仓库 {0}/{1}", [progress, knownRepos.length])}${currentRepo ? `${t("：")}${currentRepo}` : ""}`
      : status === "paused"
        ? `${tf("已暂停，已检查 {0}/{1} 个仓库", [progress, knownRepos.length])}${currentRepo ? ` · ${tf("正在完成当前仓库：{0}", [currentRepo])}` : ""}`
        : matchingOnly ? tf("已检查 {0} 个仓库，找到 {1} 个匹配来源", [progress, groups.get(id!)?.length || 0])
        : tf("已检查 {0} 个仓库，{1} 个 Skill 有候选来源", [progress, groups.size])}</p>}
    {groups.size > 0 && <CxSearch className="mg-search mg-source-search" placeholder={t("搜索候选来源")} query={query} onQuery={setQuery} />}
    {showResults && !!warnings.length && <details className="mg-source-warnings"><summary>{tf("{0} 项检查提示", [warnings.length])}</summary>{warnings.map((warning, index) => <p key={`${index}:${warning}`}>{warning}</p>)}</details>}
    {!scanning && !groups.size && showResults && <p className="mg-muted">{status === "paused" && progress < knownRepos.length
      ? t("已检查的仓库中没有候选来源，可继续扫描。") : t("没有找到候选来源，可添加 GitHub 仓库后重试。")}</p>}
    {groups.size > 0 && !rows.length && <p className="mg-muted" role="status">{t("没有匹配的来源")}</p>}
    {rows.length > 0 && <div className="mg-source-list">{rows.map(({ localId, options, choice, visible }) => {
      if (id) {
        const agent = localPath?.replaceAll("\\", "/").match(/\/\.(codex|cursor|claude|agents|grok)\/skills\//i)?.[1].toLowerCase()
          || agentLabel?.toLowerCase().match(/\b(codex|cursor|claude|grok)\b/)?.[1];
        const otherPlatform = (item: Match) => {
          const platform = item.repoPath.match(/(?:^|\/)\.(cursor|claude|codex|grok)(?:-plugin)?\/skills\//i)?.[1].toLowerCase();
          return agent && platform && agent !== platform;
        };
        const matches = visible.filter(item => item.repoPath === snapshot.selectedPath || !item.manual && !otherPlatform(item));
        const other = visible.filter(item => !matches.includes(item));
        return <div className="sk-candidates" key={localId}>
          {!localPath && options[0].localPaths?.map(path => <small key={path}>{path}</small>)}
          {matches.map(item => <label key={keyOfCandidate(item)}>
            <input type="radio" name="skill-source" value={keyOfCandidate(item)} checked={item === choice} disabled={busy || scanning || !!item.conflict}
              onChange={() => setSelected({ [localId]: keyOfCandidate(item) })}/>
            <span><strong>{item.repoKey}</strong><code>{item.repoPath || "/"}</code>
              <small>{item.conflict || t(item.exact ? "内容一致" : item.manual ? "手动选择，内容不同" : "名称相似，内容不同")}</small>
              {otherPlatform(item) && <small className="mg-warning">{t("其他平台，请核对安装位置")}</small>}</span>
          </label>)}
          {!!other.length && <AppSelect ariaLabel={`${t("选择仓库来源")} ${localId}`} placeholder={t("其他平台或路径")}
            value={choice && other.includes(choice) ? keyOfCandidate(choice) : ""} disabled={busy || scanning} menuWidth={400}
            options={other.map(item => ({ value: keyOfCandidate(item), label: `${item.repoKey} / ${item.repoPath}`, disabled: !!item.conflict, hint: item.conflict || t(otherPlatform(item) ? "其他平台，请核对安装位置" : "手动选择，内容不同") }))}
            onChange={value => setSelected({ [localId]: value })}/>}
          {choice && other.includes(choice) && <code>{choice.repoKey} / {choice.repoPath}</code>}
          {choice && otherPlatform(choice) && <small className="mg-warning">{t("其他平台，请核对安装位置")}</small>}
          {!visible.length && <p className="mg-muted">{t("没有匹配的来源")}</p>}
        </div>;
      }
      return <div className="mg-source-row" key={localId}>
        <label><input type="checkbox" checked={Object.prototype.hasOwnProperty.call(selected, localId)} disabled={busy || scanning}
          onChange={(event) => {
            const checked = event.currentTarget.checked;
            setSelected((old) => {
              const next = { ...old };
              if (!checked) delete next[localId];
              else {
                const matches = options.filter((item) => !item.manual && !item.conflict);
                next[localId] = matches.length === 1 ? keyOfCandidate(matches[0]) : "";
              }
              return next;
            });
          }}/><span><strong>{options[0].localName || localId}</strong><small>{localId}</small></span></label>
        <div><AppSelect value={selected[localId] || ""} ariaLabel={`${t("选择仓库来源")} ${localId}`} placeholder={t("选择仓库来源")}
          disabled={busy || scanning} menuWidth={400}
          options={visible.map((item) => ({ value: keyOfCandidate(item), label: `${item.repoKey} / ${item.repoPath}`, disabled: !!item.conflict, hint: item.conflict || (item.exact ? t("内容一致") : item.manual ? t("手动选择，内容不同") : t("名称相似，内容不同")) }))}
          onChange={(value) => setSelected((old) => ({ ...old, [localId]: value }))}/>
          {choice && <small>{choice.exact ? t("内容一致") : choice.manual ? t("手动选择，内容不同") : t("名称相似，内容不同")}</small>}
          {(localPath ? [localPath] : options[0].localPaths)?.map((path) => <small key={path}>{path}</small>)}
          {options.some((item) => item.conflict) && <small className="mg-warning">{options.find((item) => item.conflict)?.conflict}</small>}
        </div>
      </div>;
    })}</div>}
    {choices.length > 0 && !complete && <p className="mg-warning" role="alert">{t(choices.some((item) => !item || item.conflict)
      ? "请选择有效的仓库路径。" : "同一个仓库路径不能关联不同 Skill。")}</p>}
  </ManagementDrawer>;
}
