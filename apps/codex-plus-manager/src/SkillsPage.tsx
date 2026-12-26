/** 「全局管理 · Skills」：已安装 / 发现两个视图，按来源或自定义分组，每行各 Agent 一枚开关。抽屉在 SkillDrawers.tsx。 */
import { memo, startTransition, useDeferredValue, useEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { closestCenter, DndContext, KeyboardSensor, PointerSensor, useSensor, useSensors, type DragEndEvent } from "@dnd-kit/core";
import { SortableContext, sortableKeyboardCoordinates, useSortable, verticalListSortingStrategy } from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { invoke } from "@tauri-apps/api/core";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { ArrowDownAZ, ArrowDownUp, ArrowDownZA, BookOpen, ChevronDown, ChevronsDown, ChevronsUp, CloudDownload, FolderPlus, GripVertical, Link, RefreshCw, X } from "lucide-react";
import { t, tf } from "./i18n";
import { appConfirm, appPrompt } from "./app-dialog";
import { matchesManagementQuery, skillRepoKey } from "./management-model";
import { hasSkillUpdate, mergeScopedSkill, mergeSkillCatalog, skillAttention, skillUpdateRoute, type SkillCatalog } from "./skill-catalog";
import { AgentColumnScroll, useAgentColumns } from "./AgentColumnSettings";
import { AgentToggle, Menu, MenuItem, PageButton as Button, PageHeader } from "./ManagementPages";
import { CxBadge, CxBanner, CxCard, CxEmpty, CxFilters, CxLoading, CxRow, CxStatusIcon, CxToolbar } from "./cx-layout";
import { AgentGlyph } from "./hub-shared";
import type { ManagementAgent } from "./agent-columns";
import "./ManagementPages.css";
import { aggregateSkillGroupItems, applySkillBundleGroups, customSkillGroupKey, groupSkills, legacySkillCustomGroupName, migrateSkillGroupAssignments, migrateSkillInstanceAssignments, moveSkillGroup, nextSkillGroupSortDirection, readSkillGroupStorage, skillBundleExportGroups, skillBundleSelections, skillGroupAssignment, skillGroupIdentityKey, skillIdentityKey, sortSkillGroupKeys, sortSkillGroupsByName, type SkillGroup, type SkillGroupSortDirection } from "./skill-groups";
import { mergeSkillAgentResult, skillAgentLabel, skillAgents, skillBatchHasPending, skillBatchState, skillBatchTargets, skillCodexStatusError, skillBatchRegistry, type SkillBatchRegistry, type PendingSkillBatchOperation, type SkillUpdateTarget } from "./skill-agent-batch";
import type { SkillInstallers } from "./SkillInstaller";
import { SkillSourceMatchDrawer, type SourceSelection } from "./SkillSourceMatchDrawer";
import { SkillDuplicatesDrawer } from "./SkillDuplicatesDrawer";
import { SkillBundleExportDrawer, type SkillBundleChoices } from "./SkillBundleExportDrawer";
import { SkillInPlaceUpdateDrawer, type SkillUpdatePreview } from "./SkillInPlaceUpdateDrawer";
import { SkillVersionPicker, type VersionTask } from "./SkillVersionPicker";
import { ok, sourceLabel, SkillBackupsDrawer, SkillDetailDrawer, SkillRepoDrawer, type DetailTab, type Notify, type Repo, type RepoInspection, type Result, type Skill, type SkillBackup, type SkillBundleImportResult, type SkillMatchContext, type SkillPayload, type SourceApplyResult } from "./SkillDrawers";

const SKILL_GROUP_STORAGE_KEY = "codex-plus-plus.skill-groups.v1";
const skillPageCache: {
  value: SkillPayload | null;
  localStartedAt: number;
  catalogStartedAt: number;
  localPending: Promise<SkillPayload> | null;
  catalogPending: Promise<SkillCatalog> | null;
  mounted: number;
} = { value: null, localStartedAt: 0, catalogStartedAt: 0, localPending: null, catalogPending: null, mounted: 0 };
skillBatchRegistry.subscribeSettled(() => { skillPageCache.localStartedAt = 0; });

export function invalidateSkillBindings() {
  skillPageCache.value = null;
  skillPageCache.localStartedAt = skillPageCache.catalogStartedAt = 0;
  skillPageCache.localPending = skillPageCache.catalogPending = null;
}

export async function preloadSkillOverview() {
  if (skillPageCache.value || skillPageCache.localPending || skillPageCache.mounted) return skillPageCache.value ?? skillPageCache.localPending;
  const pending = invoke<SkillPayload>("list_installed_skills", { initialOnly: true });
  skillPageCache.localPending = pending;
  skillPageCache.localStartedAt = Date.now();
  try {
    const result = await pending;
    if (pending === skillPageCache.localPending && ok(result) && !skillPageCache.mounted && skillPageCache.localStartedAt) skillPageCache.value = result;
    return result;
  } finally {
    if (pending === skillPageCache.localPending) skillPageCache.localPending = null;
  }
}

function SortableSkillGroup({ group, disabled, children }: { group: SkillGroup<Skill>; disabled: boolean; children: (handle: ReactNode) => ReactNode }) {
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({ id: group.key, disabled });
  const handle = disabled ? <span className="mg-skill-drag-placeholder" aria-hidden="true" /> :
    <button type="button" className="mg-icon-button mg-skill-drag" title={t("拖动分组排序")} aria-label={`${t("拖动分组排序")} ${group.label}`} {...attributes} {...listeners}><GripVertical size={15}/></button>;
  return <section className="mg-skill-group" ref={setNodeRef} data-dragging={isDragging}
    style={{ transform: CSS.Transform.toString(transform), transition }}>{children(handle)}</section>;
}
/** 分组标题上的批量开关：和行里的 Agent 胶囊同一列，一组全开是实心、部分开是半实心；点一下全开或全关。 */
function GroupAgentSelect({ group, agent, busy, operations, count, prepareSkill, onChange }: { group: SkillGroup<Skill>; agent: string; busy: boolean; operations: PendingSkillBatchOperation[]; count?: number; prepareSkill: (skill: Skill, agent: string) => Skill; onChange: (enabled: boolean) => void }) {
  const pendingById = new Map<string, boolean>();
  for (const operation of operations) {
    if (operation.agent !== agent) continue;
    const settled = new Set(operation.settledSkillIds);
    const successful = new Set(operation.successfulSkillIds || []);
    for (const id of operation.skillIds) if (!settled.has(id) || successful.has(id)) pendingById.set(id, operation.enabled);
  }
  const prepared = group.items.map((item) => {
    const skill = prepareSkill(item, agent);
    const pending = pendingById.get(skill.id);
    if (pending === undefined) return skill;
    const agents = skillAgents(skill).filter((value) => value !== agent);
    if (pending) agents.push(agent);
    return { ...skill, agents };
  });
  const state = skillBatchState(prepared, agent);
  const checkedCount = prepared.filter((skill) =>
    skill.installed && !skill.bundled && !skill.conflict
    && (agent !== "codex" || !skillCodexStatusError(skill))
    && skillAgents(skill).includes(agent),
  ).length;
  const shownCount = count ?? checkedCount;
  const name = skillAgentLabel(agent);
  const label = tf("{0} · {1} · 全选", [group.label, name]);
  return <button type="button" className="cx-agent-toggle cx-skill-batch" aria-label={label}
    title={tf("{0}（已启用 {1} 个 Skill）", [label, shownCount])}
    aria-pressed={state.mixed ? "mixed" : state.checked} disabled={busy || !state.total}
    onClick={() => onChange(!state.checked)}>
    <AgentGlyph agent={agent} /><span>{name}</span>
  </button>;
}
/** 每组先显示的行数；其余点「再显示」展开，长目录（发现页、搜索结果）不必一次画出全部行。 */
const SKILL_GROUP_PAGE = 50;
const SYNC_COPIES_HINT = "比较各位置的版本，选择保留哪一份。同步前自动备份。";

function previewTarget(skill: Skill): SkillUpdateTarget {
  const localPath = skill.updateOwner === "manager" ? skill.managedSourceDir : skill.originalDir || skill.managedSourceDir;
  return { id: skill.id, repoKey: skill.repoKey, localPath: localPath! };
}

/** 行里的操作；页面传进来的对象引用不变，行组件只在自己的数据变化时重画。 */
type SkillRowActions = {
  openDetails: (skill: Skill, locations?: boolean) => void;
  openRepo: (repoKey: string) => void;
  copyImportLink: (repo: Repo, repoPath: string) => Promise<void>;
  setVersionTask: (task: VersionTask) => void;
  assignGroup: (skill: Skill, group: string) => void;
  install: (skill: Skill) => void;
  update: (skill: Skill, preview: boolean) => void;
  toggle: (skill: Skill, agent: string, enabled: boolean) => Promise<void>;
  run: (command: string, args: Record<string, unknown>) => Promise<boolean>;
};

/**
 * 一个 Skill 一行（参照 MCP 页 / Cursor 的 Customize）：右侧是各 Agent 的开关胶囊；
 * 详情、分组、卸载收进行末的三点菜单。`conflict` / `guarded` / `codexToggleSafe` 由页面按全部数据算好传进来。
 */
function SkillRowView({ skill: s, repo, busy, toggleBusy, update, installer, conflict, guarded, codexToggleSafe, agentColumns, batchOperations, customGroupNames, assignment, agentSkillsDirs, actions }: {
  repo?: Repo;
  installer?: SkillInstallers["states"][string];
  skill: Skill; busy: boolean; toggleBusy: boolean; update?: ReturnType<SkillBatchRegistry["getUpdates"]>[number]; conflict: boolean; guarded: boolean; codexToggleSafe: boolean;
  agentColumns: string[]; batchOperations: PendingSkillBatchOperation[]; customGroupNames: string[]; assignment: string;
  agentSkillsDirs?: Record<string, string>; actions: SkillRowActions;
}) {
  const route = installer ? installer.available ? "installer" : null : skillUpdateRoute(s, guarded);
  const writing = busy || !!update || batchOperations.some(op => op.skillIds.includes(s.id));
  const attention = skillAttention(s, conflict);
  const needsSync = s.managedSourceStatus === "needs-sync";
  const syncCopiesHint = t(SYNC_COPIES_HINT);
  const statusError = skillCodexStatusError(s);
  const repoPath = s.repoPath;
  const detail = conflict && s.locations?.length ? s.locations.map((location) => location.manifestPath).join(" · ") : s.description || t("暂无描述");
  // 共享原件由其他 Agent 共用，受控副本需通过重复预览处理。
  const canUninstall = s.installed && !s.bundled && !guarded && !s.locations?.some((location) => location.rootKind === "shared")
    && (s.managed || skillAgents(s).includes("codex") || s.agents === undefined);
  const on = s.installed && agentColumns.some((agent) => (agent !== "codex" || !statusError) && skillAgents(s).includes(agent));
  return <CxRow className="cx-skill-row"
    icon={<CxStatusIcon tone={attention || statusError ? "warn" : on ? "ok" : "off"}><BookOpen /></CxStatusIcon>}
    title={s.name || s.id}
    badges={<>
      <small className="cx-skill-source" title={s.repoKey === "cc-switch" ? sourceLabel(s) : s.repoKey || sourceLabel(s)}>{sourceLabel(s)}</small>
      {statusError && <CxBadge tone="warn">{t("Codex 状态未知")}</CxBadge>}
      {attention && <CxBadge tone="warn" title={s.managedSourceError || s.conflict || undefined}>{t(attention)}</CxBadge>}
      {installer?.error && <CxBadge tone="warn" title={installer.error}>{t("联合检查失败")}</CxBadge>}
      {(installer ? installer.available : hasSkillUpdate(s)) && <CxBadge tone="ok">{t("可更新")}</CxBadge>}
    </>}
    detail={<span title={detail}>{detail}</span>}
    onClick={() => actions.openDetails(s)}>
    {needsSync && <Button title={syncCopiesHint} disabled={writing} onClick={() => actions.setVersionTask({ id: s.id, mode: "resolve" })}>{t("同步工作副本")}</Button>}
    {update ? <span role="status"><Button disabled onClick={() => {}}>{t(update.command === "local" ? "处理中…" : update.command === "uninstall_skill" ? "卸载排队中" : update.repoKey !== s.repoKey ? "同 ID 操作中" : update.state === "queued" ? "排队中" : update.command === "install_skill" ? "安装中" : "更新中")}</Button></span>
      : !s.installed && !s.bundled ? <Button disabled={guarded || writing} onClick={() => actions.install(s)}>{t("安装")}</Button>
      : route === "installer" ? <Button disabled={writing} onClick={() => actions.update(s, false)}>{t("联合更新")}</Button>
      : route === "review" && !needsSync ? <Button onClick={() => actions.openDetails(s, true)}>{t("查看更新")}</Button>
      : route && route !== "review" ? <Button disabled={writing} onClick={() => actions.update(s, route === "preview")}>{t("更新")}</Button> : null}
    <div className="cx-agent-toggles" role="group" aria-label={t("启用到 Agent")}>
      {agentColumns.map((agent) => {
        const unbound = agent !== "codex" && !agentSkillsDirs?.[agent];
        const safeDisable = guarded && s.conflictKind === "managed-modified"
          && s.safeDisableAgents?.includes(agent) && skillAgents(s).includes(agent);
        const safeCodex = guarded && agent === "codex" && codexToggleSafe;
        const backupModifiedCopy = safeDisable && agent !== "codex";
        const pending = batchOperations.find(op => op.agent === agent && op.skillIds.includes(s.id));
        const optimistic = pending && (!pending.settledSkillIds.includes(s.id) || pending.successfulSkillIds?.includes(s.id));
        return <AgentToggle agent={agent} key={agent} name={s.name || s.id}
          pending={!!pending && !pending.settledSkillIds.includes(s.id)}
          enabled={s.installed && !(agent === "codex" && statusError) && (optimistic ? pending.enabled : skillAgents(s).includes(agent))}
          statusUnknown={agent === "codex" && !!statusError}
          disabled={unbound || toggleBusy || !!update || !s.installed || s.bundled || (agent === "codex" && !!statusError) || (guarded && skillAgents(s).includes(agent) && !safeDisable && !safeCodex) || !!pending}
          title={agentSkillsDirs?.[agent]}
          hint={unbound ? t("未适配此 Agent 的 Skills 目录") : pending ? t(pending.enabled ? "正在启用…" : "正在停用…") : agent === "codex" && statusError ? tf("状态未知：{0}", [statusError]) : backupModifiedCopy ? t("停用并备份已修改的受控副本") : (safeCodex || (safeDisable && agent === "codex")) ? t("只修改 Codex 的技能启用状态") : conflict ? s.conflict || t("同名 Skill 内容存在冲突") : guarded ? t("请按安装位置管理") : !s.installed ? t("未安装") : s.bundled ? t("Codex 自带，只读") : undefined}
          onToggle={async () => {
            if (needsSync && !skillAgents(s).includes(agent)) {
              actions.setVersionTask({ id: s.id, mode: "resolve" });
              return;
            }
            if ((guarded || s.managedSourceStatus === "different") && !safeCodex && !skillAgents(s).includes(agent)) { actions.setVersionTask({ id: s.id, mode: "enable", agent }); return; }
            if (backupModifiedCopy && !(await appConfirm(t("此受控副本已修改，停用时将移入备份。"), {
              title: t("停用并备份"), confirmText: t("停用并备份"),
            }))) return;
            await actions.toggle(s, agent, !skillAgents(s).includes(agent));
          }} />;
      })}
    </div>
    <Menu>
      <MenuItem onClick={() => actions.openDetails(s)}>{t("查看详情")}</MenuItem>
      <MenuItem disabled={!s.installed || s.bundled} onClick={() => actions.openDetails(s, true)}>{t("安装位置与来源")}</MenuItem>
      <MenuItem onClick={() => actions.openRepo(s.repoKey)}>{t("管理仓库")}</MenuItem>
      {repo && repoPath && !s.bundled && !conflict && <MenuItem onClick={() => void actions.copyImportLink(repo, repoPath)}>{t("复制一键导入链接")}</MenuItem>}
      {needsSync && <MenuItem title={syncCopiesHint} disabled={busy} onClick={() => actions.setVersionTask({ id: s.id, mode: "resolve" })}>{t("同步工作副本")}</MenuItem>}
      {!needsSync && s.installed && !s.bundled && (guarded || s.managedSourceStatus === "different") && <MenuItem onClick={() => actions.setVersionTask({ id: s.id, mode: "resolve" })}>{t("解决冲突")}</MenuItem>}
      {!s.bundled && (!s.conflict || s.instanceKey) && customGroupNames.length ? <>
        <div className="mg-menu-label">{t("分组")}</div>
        <MenuItem checked={!assignment} onClick={() => actions.assignGroup(s, "")}>{t("按来源")}</MenuItem>
        {customGroupNames.map((group) => <MenuItem checked={assignment === customSkillGroupKey(group)} key={group} onClick={() => actions.assignGroup(s, group)}>{group}</MenuItem>)}
      </> : null}
      <MenuItem danger disabled={!s.installed || s.bundled || writing} onClick={async () => {
        if (!canUninstall) { actions.setVersionTask({ id: s.id, mode: "archive" }); return; }
        if (await appConfirm(`${t("卸载并备份此 Skill？")}\n${s.name || s.id}`, { title: t("卸载"), danger: true })) await actions.run("uninstall_skill", { id: s.id });
      }}>{t("卸载")}</MenuItem>
    </Menu>
  </CxRow>;
}
const SkillRow = memo(SkillRowView);

/**
 * Skills 数据的读取与缓存：先读本地已安装清单并画出来，再在后台刷新仓库目录（发现）。
 * 离开页面再回来先用上次的结果（skillPageCache），30 秒内不重复扫描本地；后台操作结束后重读本地。
 * 返回的 dataRequest / applyCurrentPayload 供页面上的写操作按请求序号丢弃过期结果。
 */
function useSkillsData(notify: Notify) {
  const [dataState, setDataState] = useState<{ version: number; value: SkillPayload | null }>(() => ({ version: 0, value: skillPageCache.value }));
  const data = dataState.value;
  useEffect(() => { skillPageCache.value = data; }, [data]);
  const batchOwner = useRef(Symbol("skills-page"));
  const mounted = useRef(false);
  const loadingRequests = useRef(0);
  const catalogRequests = useRef(0);
  const dataRequest = useRef(0);
  const scopedRequests = useRef(new Map<string, number>());
  const pendingBackups = useRef(new Set<string>());
  const fullInventory = useRef(0);
  const localReload = useRef<{ pending: Promise<void> | null; dirty: boolean }>({ pending: null, dirty: false });
  const [loading, setLoading] = useState(false);
  const [initialLocalLoaded, setInitialLocalLoaded] = useState(false);
  const [refreshingCatalog, setRefreshingCatalog] = useState(() => !!skillPageCache.catalogPending);
  // 读取失败的原因：手上还没有任何数据时页面显示它和「重试」，不混进「没有匹配的 Skill」。
  const [loadError, setLoadError] = useState("");
  const catalogDuringRead = useRef<{ request: number; result: SkillCatalog } | null>(null);
  const requestLocal = (initialOnly = false) => {
    if (skillPageCache.localPending) return skillPageCache.localPending;
    const startedAt = Date.now();
    skillPageCache.localStartedAt = startedAt;
    const pending = invoke<SkillPayload>("list_installed_skills", initialOnly ? { initialOnly: true } : undefined)
      .finally(() => {
        if (skillPageCache.localPending !== pending) return;
        skillPageCache.localPending = null;
        if (skillPageCache.localStartedAt === startedAt) skillPageCache.localStartedAt = skillPageCache.mounted ? Date.now() : 0;
      });
    skillPageCache.localPending = pending;
    return pending;
  };
  const reloadLocal = () => {
    const state = localReload.current;
    if (state.pending) { state.dirty = true; return state.pending; }
    state.pending = (async () => {
      try {
        do {
          state.dirty = false;
          const pending = skillPageCache.localPending;
          if (pending) {
            try { await pending; }
            catch (error) { if (mounted.current) await notify("Skills", String(error), "failed"); }
            if (!mounted.current) return;
          }
          state.dirty = false;
          const request = ++dataRequest.current;
          try {
            const result = await requestLocal();
            if (!mounted.current) return;
            if (request !== dataRequest.current) continue;
            applyCurrentPayload(request, result);
            setLoadError(ok(result) ? "" : result.message);
            if (!ok(result)) await notify("Skills", result.message, "failed");
          } catch (error) {
            if (mounted.current) { setLoadError(String(error)); await notify("Skills", String(error), "failed"); }
          }
        } while (state.dirty && mounted.current);
      } finally {
        state.pending = null;
      }
    })();
    return state.pending;
  };
  const applyCurrentPayload = (request: number, payload: SkillPayload, reloadIfStale = true) => {
    if (!mounted.current) return;
    if (payload.scopedId) {
      const id = payload.scopedId;
      if (request < (scopedRequests.current.get(id) ?? 0)) return;
      if (request < fullInventory.current) {
        if (reloadIfStale) void reloadSkill(id, true);
        return;
      }
      scopedRequests.current.set(id, request);
      if (payload.backupsOk) pendingBackups.current.delete(id);
      // 仅写入结果使进行中的旧全量读取失效；局部复核不打断较新的扫描。
      if (reloadIfStale) {
        dataRequest.current++;
        if (skillPageCache.localPending) void reloadLocal();
      }
      setDataState(current => current.value ? { version: current.version + 1, value: mergeScopedSkill(current.value, payload) } : current);
      return;
    }
    if (request !== dataRequest.current) { if (reloadIfStale) void reloadLocal(); return; }
    if (payload.inventoryOk) {
      fullInventory.current = request;
      scopedRequests.current.clear();
      if (payload.backupsOk) pendingBackups.current.clear();
    }
    setDataState((current) => {
      const previous = current.value;
      const value = previous ? {
        ...payload,
        ...(!payload.inventoryOk && { overviewOnly: previous.overviewOnly, skills: previous.skills, repos: previous.repos,
          repositorySkills: previous.repositorySkills, repoCounts: previous.repoCounts }),
        ...(!payload.backupsOk && { backups: previous.backups }),
      } : payload;
      const catalog = catalogDuringRead.current;
      return { version: current.version + 1, value: catalog?.request === request ? mergeSkillCatalog(value, catalog.result, value.repos) : value };
    });
  };
  const reloadSkill = async (id: string, includeBackups: boolean) => {
    const request = dataRequest.current;
    scopedRequests.current.set(id, request);
    // 同一 ID 连续切换不同 Agent 时，新请求接手尚未完成的备份复核。
    if (includeBackups) pendingBackups.current.add(id);
    const backups = pendingBackups.current.has(id);
    try {
      const patch = await invoke<SkillPayload>("list_installed_skills", { id, ...(backups && { includeBackups: true }) });
      if (!mounted.current || scopedRequests.current.get(id) !== request) return;
      if (!patch.inventoryOk) throw new Error(patch.repoErrors.join("；") || patch.message);
      applyCurrentPayload(request, patch, false);
      if (backups && !patch.backupsOk) throw new Error(patch.repoErrors.join("；") || patch.message);
    } catch (error) {
      if (mounted.current && scopedRequests.current.get(id) === request) await notify("Skills", `${id} · ${String(error)}`, "failed");
    }
  };
  const load = async (command = "refresh_skill_catalog", automatic = false) => {
    const local = command === "list_installed_skills";
    const pendingKey = local ? "localPending" : "catalogPending";
    const startedKey = local ? "localStartedAt" : "catalogStartedAt";
    if (automatic && local && skillPageCache.value && skillBatchRegistry.getSnapshot().length) return;
    if (automatic && !skillPageCache[pendingKey] && skillPageCache.value
      && (local ? Date.now() - skillPageCache[startedKey] < 30_000 : skillPageCache.catalogStartedAt > 0)) return;
    if (!local) {
      catalogRequests.current++;
      setRefreshingCatalog(true);
      const request = dataRequest.current;
      try {
        const pending: Promise<SkillCatalog> = skillPageCache.catalogPending ??= invoke<SkillCatalog>("refresh_skill_catalog").finally(() => {
          if (skillPageCache.catalogPending !== pending) return;
          skillPageCache.catalogPending = null;
          skillPageCache.catalogStartedAt = skillPageCache.mounted ? Date.now() : 0;
        });
        const result = await skillPageCache.catalogPending;
        if (!mounted.current) return;
        catalogDuringRead.current = { request: dataRequest.current, result };
        startTransition(() => setDataState(current => {
          if (!current.value || catalogDuringRead.current?.result !== result) return current;
          const repos = request === dataRequest.current ? result.repos : current.value.repos;
          return { ...current, value: mergeSkillCatalog(current.value, result, repos) };
        }));
        if (!ok(result) && !automatic) await notify("Skills", result.message, "failed");
      } catch (error) {
        if (mounted.current) await notify("Skills", String(error), "failed");
      } finally {
        catalogRequests.current--;
        if (mounted.current && !catalogRequests.current) setRefreshingCatalog(false);
      }
      return;
    }
    loadingRequests.current++;
    setLoading(true);
    const request = ++dataRequest.current;
    try {
      const r = await requestLocal(automatic && !skillPageCache.value);
      if (!skillPageCache.localStartedAt) {
        if (mounted.current) void reloadLocal();
      } else {
        applyCurrentPayload(request, r, false);
      }
      if (mounted.current) setLoadError(ok(r) ? "" : r.message);
      if (mounted.current && !ok(r)) await notify("Skills", r.message, "failed");
    } catch (e) {
      if (mounted.current) { setLoadError(String(e)); await notify("Skills", String(e), "failed"); }
    } finally {
      loadingRequests.current--;
      if (mounted.current && !loadingRequests.current) setLoading(false);
    }
  };
  useEffect(() => {
    let active = true;
    mounted.current = true;
    skillPageCache.mounted++;
    const catalogPending = skillPageCache.catalogPending;
    if (catalogPending) void load("refresh_skill_catalog", true);
    else setRefreshingCatalog(false);
    void (async () => {
      await load("list_installed_skills", true);
      const pending = skillPageCache.localPending;
      if (active && pending) {
        try { await pending; }
        catch (error) { if (mounted.current) await notify("Skills", String(error), "failed"); }
      }
      if (active) setInitialLocalLoaded(true);
    })();
    return () => { active = false; mounted.current = false; skillPageCache.mounted--; dataRequest.current++; };
  }, []);
  useEffect(() => {
    if (!initialLocalLoaded) return;
    // 本地结果提交并绘制后再启动首次发现，避免新请求使尚未提交的本地结果失效。
    let timer: ReturnType<typeof setTimeout> | undefined;
    const frame = requestAnimationFrame(() => {
      timer = setTimeout(() => {
        if (data?.overviewOnly && data.inventoryOk && !skillPageCache.localPending) void reloadLocal();
        if (!skillPageCache.catalogPending) void load("refresh_skill_catalog", true);
      }, 0);
    });
    return () => { cancelAnimationFrame(frame); clearTimeout(timer); };
  }, [initialLocalLoaded]);
  useEffect(() => skillBatchRegistry.subscribeSettled((owner, batchProgress) => {
    if (mounted.current && owner !== batchOwner.current && !batchProgress) return reloadLocal();
  }), []);
  return { data, localRevision: dataState.version, setDataState, batchOwner, mounted, dataRequest, scopedRequests, loading, refreshingCatalog, loadError, load, reloadLocal, reloadSkill, applyCurrentPayload };
}

export function SkillsPage({ notify, managementAgents, onManagementAgentsChange, connected, installers }: { notify: Notify; managementAgents: ManagementAgent[]; onManagementAgentsChange: (agents: ManagementAgent[]) => void; connected?: readonly string[]; installers?: SkillInstallers }) {
  const { data, localRevision, setDataState, batchOwner, mounted, dataRequest, scopedRequests, loading, refreshingCatalog, loadError, load, reloadLocal, reloadSkill, applyCurrentPayload } = useSkillsData(notify);
  const [tab, setTab] = useState<"discover" | "installed">("installed");
  const [query, setQuery] = useState("");
  const [writing, setBusy] = useState(false);
  const busy = writing || Boolean(data?.overviewOnly);
  const toggleBusy = writing || !data?.inventoryOk;
  const unverifiedToggles = useRef(new Map<string, boolean>());
  const batchOperations = useSyncExternalStore(skillBatchRegistry.subscribe, skillBatchRegistry.getSnapshot, skillBatchRegistry.getSnapshot);
  const updates = useSyncExternalStore(skillBatchRegistry.subscribeUpdates, skillBatchRegistry.getUpdates, skillBatchRegistry.getUpdates);
  const reviews = useSyncExternalStore(skillBatchRegistry.subscribeReviews, skillBatchRegistry.getReviews, skillBatchRegistry.getReviews);
  const updateFailures = useSyncExternalStore(skillBatchRegistry.subscribeFailures, skillBatchRegistry.getFailures, skillBatchRegistry.getFailures);
  const [repoOpen, setRepoOpen] = useState(false);
  const [detail, setDetail] = useState<Skill | null>(null);
  const [detailTab, setDetailTab] = useState<DetailTab>("versions");
  const [versionTask, setVersionTask] = useState<VersionTask | null>(null);
  const openBackup = (mode: "export" | "restore") => (backup: SkillBackup) =>
    setVersionTask({ id: backup.skillId, mode, backup: backup.id, date: backup.backedUpAt, version: backup.version });
  const [matchTarget, setMatchTarget] = useState<({ id?: string; localPath?: string } & SkillMatchContext) | null>(null);
  const [duplicatesOpen, setDuplicatesOpen] = useState(false);
  const [backupsOpen, setBackupsOpen] = useState(false);
  const [bundleExportOpen, setBundleExportOpen] = useState(false);
  const [updateTarget, setUpdateTarget] = useState<SkillUpdateTarget | null>(null);
  const [repoSelection, setRepoSelection] = useState<string | null>(null);
  const { columns: agentColumns, button: agentSettings } = useAgentColumns("skills", managementAgents, connected, !data || loading,
    onManagementAgentsChange);
  // 显式折叠/展开记录：分组数 <= 3 时默认展开，更多分组默认折叠。
  const [groupExpanded, setGroupExpanded] = useState<Map<string, boolean>>(new Map());
  const [collapsedMatches, setCollapsedMatches] = useState<Set<string>>(new Set());
  // 每组展开了多少行（默认 SKILL_GROUP_PAGE）。
  const [rowLimits, setRowLimits] = useState<Record<string, number>>({});
  const [storedGroups] = useState(() => {
    try {
      return readSkillGroupStorage(localStorage.getItem(SKILL_GROUP_STORAGE_KEY));
    } catch {
      return readSkillGroupStorage(null);
    }
  });
  const [customGroupNames, setCustomGroupNames] = useState<string[]>(storedGroups.names);
  const [customGroupAssignments, setCustomGroupAssignments] = useState<Record<string, string>>(storedGroups.assignments);
  const [assignmentsByIdentity, setAssignmentsByIdentity] = useState<Record<string, string>>(storedGroups.assignmentsByIdentity);
  const [groupOrder, setGroupOrder] = useState<string[]>(storedGroups.order);
  const [groupSortDirection, setGroupSortDirection] = useState<SkillGroupSortDirection | null>(storedGroups.sortDirection);
  const [groupAliases, setGroupAliases] = useState<Record<string, string>>(storedGroups.aliases);
  const persistedGroups = useRef(storedGroups);
  useEffect(() => {
    const previous = persistedGroups.current;
    if (previous.names === customGroupNames && previous.assignments === customGroupAssignments
      && previous.assignmentsByIdentity === assignmentsByIdentity && previous.order === groupOrder
      && previous.sortDirection === groupSortDirection) return;
    try {
      const stored = readSkillGroupStorage(localStorage.getItem(SKILL_GROUP_STORAGE_KEY));
      const groups = { ...stored, names: customGroupNames, assignments: customGroupAssignments, assignmentsByIdentity, order: groupOrder, sortDirection: groupSortDirection };
      localStorage.setItem(SKILL_GROUP_STORAGE_KEY, JSON.stringify(groups));
      persistedGroups.current = groups;
    } catch {
      // 受限 WebView / 存储配额满时忽略持久化失败，保留本次会话分组状态。
    }
  }, [customGroupNames, customGroupAssignments, assignmentsByIdentity, groupOrder, groupSortDirection]);
  useEffect(() => {
    const restore = (groups: typeof storedGroups) => {
      persistedGroups.current = groups;
      setCustomGroupNames(groups.names);
      setCustomGroupAssignments(groups.assignments);
      setAssignmentsByIdentity(groups.assignmentsByIdentity);
      setGroupOrder(groups.order);
      setGroupSortDirection(groups.sortDirection);
      setGroupAliases(groups.aliases);
    };
    const unsubscribe = skillBatchRegistry.subscribeBundleGroups(restore);
    // 首次渲染和订阅之间也可能有导入任务完成。
    try {
      const current = readSkillGroupStorage(localStorage.getItem(SKILL_GROUP_STORAGE_KEY));
      if (JSON.stringify(current) !== JSON.stringify(storedGroups)) restore(current);
    } catch {
      // 受限 WebView 可以继续使用会话内的分组。
    }
    return unsubscribe;
  }, []);
  const groupSensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 8 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );
  const openDetails = (skill: Skill, locations = false) => {
    setDetail(skill); setDetailTab(locations ? "updates" : "versions");
  };
  useEffect(() => {
    if (!detail?.installed || detail.bundled || busy || versionTask) return;
    const refresh = () => void reloadLocal();
    window.addEventListener("focus", refresh);
    return () => window.removeEventListener("focus", refresh);
  }, [detail, busy, versionTask]);
  // 从详情打开的子抽屉（关联来源、更新预览、仓库、受控源）关上后回到这个 Skill 的详情，不丢掉用户正在看的东西。
  const [returnDetail, setReturnDetail] = useState<{ skill: Skill; tab: DetailTab } | null>(null);
  const leaveDetail = () => {
    if (detail) setReturnDetail({ skill: detail, tab: detailTab });
    setDetail(null);
  };
  const backToDetail = () => {
    if (!returnDetail) return;
    setDetail(returnDetail.skill); setDetailTab(returnDetail.tab); setReturnDetail(null);
  };
  const run = async (command: string, args: Record<string, unknown>, id = typeof args.id === "string" ? args.id : "") => {
    if (id && !skillBatchRegistry.reserveLocal(id, command === "uninstall_skill" ? command : "local")) {
      await notify("Skills", `${id} · ${t("同 ID 操作中")}`, "failed");
      return false;
    }
    if (!id) setBusy(true);
    try {
      const r = await skillBatchRegistry.run(async () => {
        try {
          const request = ++dataRequest.current;
          const result = await invoke<SkillPayload>(command, args);
          applyCurrentPayload(request, result);
          return result;
        } finally { skillBatchRegistry.notifySettled(batchOwner.current); }
      });
      await notify("Skills", r.message, ok(r) ? "ok" : "failed");
      return ok(r);
    } catch (e) {
      await notify("Skills", String(e), "failed");
      return false;
    } finally {
      if (id) skillBatchRegistry.releaseLocal(id);
      else setBusy(false);
    }
  };
  const queueUpdate = (command: "install_skill" | "update_skill", args: SkillUpdateTarget,
    preview?: { request?: Promise<SkillUpdatePreview>; reviewed?: boolean }) => {
    return skillBatchRegistry.enqueueUpdate(args.id, command, async () => {
      let outcome: { success: boolean; message: string };
      try {
        let execute: { previewId: string; allowLocalChanges: boolean } | undefined;
        if (preview) {
          const result = await (preview.request ?? invoke<SkillUpdatePreview>("preview_skill_in_place_update", { ...args, localPath: args.localPath || null }));
          if (!ok(result)) throw new Error(result.message);
          const reason = result.conflicts[0] || (result.localChanges ? t("本地文件已修改")
            : !result.currentHash ? t("未记录更新基线") : result.localOnlyFiles?.length ? t("含本地独有文件") : "");
          if (result.identical || result.conflicts.length || !preview.reviewed && reason) {
            await invoke("discard_skill_in_place_update_preview", { previewId: result.previewId });
            if (!result.identical || result.conflicts.length) {
              skillBatchRegistry.setReview(args, { ...args, reason, selectLocation: !!result.conflicts.length });
              if (!skillPageCache.mounted) void notify("Skills", `${args.id} · ${t("更新待确认")}：${reason}`, "pending");
            } else {
              skillBatchRegistry.setReview(args);
              void notify("Skills", `${args.id} · ${t("本地文件与仓库一致，无需更新。")}`, "ok");
            }
            return;
          }
          execute = { previewId: result.previewId, allowLocalChanges: !!preview.reviewed && result.localChanges };
        } else if (command === "update_skill") {
          const checkRequest = ++dataRequest.current;
          const current = await invoke<SkillPayload>("list_installed_skills", { id: args.id });
          if (!current.inventoryOk) throw new Error(current.message);
          const installed = current.skills.filter((skill) => skill.id === args.id && skill.installed && !skill.bundled);
          if (installed.length !== 1 || installed[0].conflict) {
            applyCurrentPayload(checkRequest, current);
            throw new Error(t("同名 Skill 内容存在冲突，已跳过更新"));
          }
          if (!current.skills.some((skill) => skill.id === args.id && skill.repoKey === args.repoKey && skill.installed && !skill.bundled)) {
            applyCurrentPayload(checkRequest, current);
            throw new Error(t("Skill 已卸载或来源已变更，已跳过更新"));
          }
        }
        const request = ++dataRequest.current;
        scopedRequests.current.set(args.id, request);
        const result = execute ? await invoke<SkillPayload>("execute_skill_in_place_update", { ...execute, scoped: true }) : await invoke<SkillPayload>(command, { ...args, scoped: true });
        applyCurrentPayload(request, result);
        outcome = { success: ok(result), message: result.message };
        if (outcome.success) skillBatchRegistry.setReview(args);
      } catch (error) {
        outcome = { success: false, message: String(error) };
      } finally {
        skillBatchRegistry.notifySettled(batchOwner.current);
      }
      skillBatchRegistry.recordUpdateOutcome(args.id, outcome, (summary) => {
        const message = tf("已完成 {0} 个 Skill 操作", [summary.completed]);
        void notify("Skills", summary.failed ? tf("{0}；{1}：{2}", [message, tf("{0} 个 Skill 失败", [summary.failed]), summary.details.join(t("；"))]) : message, summary.failed ? "failed" : "ok");
      }, args.repoKey);
    }, args.repoKey);
  };
  const installerFor = (skill: Skill) => {
    const state = installers?.states[skill.id];
    if (!state?.info || !skill.locations?.length) return state;
    const { root, targets } = state.info;
    return skill.locations.some(loc => loc.rootKind === root || Object.hasOwn(targets, loc.rootKind)) ? state : undefined;
  };
  const queueGroupUpdates = (skills: Skill[]) => {
    let skipped = 0;
    for (const skill of skills) {
      const route = skillUpdateRoute(skill, guardedIds.has(skill.id));
      const target = { id: skill.id, repoKey: skill.repoKey };
      if (installerFor(skill)) {
        skillBatchRegistry.setReview(target, { ...target, selectLocation: true, reason: t("请确认联合更新范围") });
      } else if (route === "review") {
        skillBatchRegistry.setReview(target, { ...target, selectLocation: true, reason: t("请按安装位置管理") });
      } else if (route === "preview") {
        if (!queueUpdate("update_skill", previewTarget(skill), {})) skipped++;
      } else if (route === "manager" && !queueUpdate("update_skill", target)) skipped++;
    }
    if (skipped) void notify("Skills", tf("跳过 {0} 个已在操作中的 Skill", [skipped]), "ok");
  };
  const runBatch = async (items: Skill[], agent: string, enabled: boolean, groupKey?: string) => {
    if (skillBatchHasPending(skillBatchRegistry.getSnapshot(), items, agent)) return;
    const targets = (groupKey ? skillBatchTargets(items.map(skill => batchSkill(skill, agent)), agent, enabled) : items)
      .filter(skill => !skillBatchRegistry.getUpdates().some(item => item.id === skill.id));
    if (!targets.length) {
      await notify("Skills", enabled ? t("该组没有可启用的 Skill") : t("该组没有可停用的 Skill"), "ok");
      return;
    }
    // 固定在用户看到并确认的清单上。批次中途改绑时，由后端拒绝剩余写入。
    const expectedSkillsDir = agent === "codex" ? data?.codexSkillsDir : data?.agentSkillsDirs?.[agent];
    let operation: PendingSkillBatchOperation = { groupKey: groupKey ?? "", agent, enabled, skillIds: targets.map((skill) => skill.id), settledSkillIds: [], successfulSkillIds: [], owner: batchOwner.current };
    skillBatchRegistry.add(operation);
    let completed = 0;
    let failed = 0;
    let message = "";
    let acceptedInventory = false;
    const errors: string[] = [];
    const recordFailure = (skill: Skill, reason: string) => {
      failed++;
      if (errors.length >= 3) return;
      const detail = `${skill.name || skill.id}${t("：")}${reason}`;
      errors.push(detail.length > 240 ? `${detail.slice(0, 239).replace(/[\uD800-\uDBFF]$/, "")}…` : detail);
    };
    try {
      for (const [index, skill] of targets.entries()) {
        // 普通单次操作只回传结果；不同副本需要完整清单才能重新判断冲突。
        const last = index === targets.length - 1 && (!!groupKey || guardedIds.has(skill.id));
        let success = false;
        try {
          const { request, result } = await skillBatchRegistry.run(async () => {
            // 首屏只知道开关状态。新建版本或移动受控副本前，先核对这个 ID 的原件。
            if (data?.overviewOnly && (agent !== "codex" || !skill.locations?.length)) {
              const verified = await invoke<SkillPayload>("list_installed_skills", { id: skill.id });
              if (!verified.inventoryOk) throw new Error(verified.repoErrors.join("；") || verified.message);
              const copies = verified.skills.filter(item => item.installed && !item.bundled && item.id === skill.id);
              if (copies.length !== 1 || copies[0].conflict || skillAttention(copies[0], false)) throw new Error(t("请按安装位置管理"));
            }
            const request = ++dataRequest.current;
            scopedRequests.current.set(skill.id, request);
            const result = await invoke<Result & Partial<SkillPayload>>("set_skill_enabled_for", {
              agent, id: skill.id, enabled, expectedSkillsDir, ...(!last && { includeInventory: false }),
            });
            return { request, result };
          });
          if ((last || !groupKey) && mounted.current && request === dataRequest.current && result.skills) {
            applyCurrentPayload(request, result as SkillPayload);
            acceptedInventory = Boolean(result.inventoryOk);
            if (acceptedInventory) unverifiedToggles.current.clear();
          } else if (mounted.current && ok(result)) {
            // 写入期间开始的全量扫描也可能拍到了旧状态。
            dataRequest.current++;
            setDataState((current) => {
              if (!mounted.current || !current.value) return current;
              const skills = result.skills || current.value.skills.filter((item) => item.id === skill.id).map((item) => {
                const agents = skillAgents(item).filter((value) => value !== agent);
                if (enabled) agents.push(agent);
                return { ...item, agents, enabled: agent === "codex" ? enabled : item.enabled };
              });
              return { version: current.version + 1, value: { ...current.value,
                skills: mergeSkillAgentResult(current.value.skills, skills, skill.id, agent),
                repositorySkills: mergeSkillAgentResult(current.value.repositorySkills, skills, skill.id, agent),
              } };
            });
          }
          if (ok(result)) { completed++; success = true; message = result.message; }
          else recordFailure(skill, result.message);
        } catch (error) { recordFailure(skill, String(error)); }
        finally {
          if (!acceptedInventory) unverifiedToggles.current.set(skill.id, agent !== "codex" || !!unverifiedToggles.current.get(skill.id));
          const previous = operation;
          operation = { ...operation, settledSkillIds: [...operation.settledSkillIds, skill.id],
            successfulSkillIds: success ? [...operation.successfulSkillIds!, skill.id] : operation.successfulSkillIds };
          skillBatchRegistry.replace(previous, operation);
        }
      }
    } finally {
      try {
        const more = skillBatchRegistry.getSnapshot().some(item => item !== operation && item.settledSkillIds.length < item.skillIds.length);
        if (!more || !mounted.current) {
          const settled = skillBatchRegistry.notifySettledAndWait(batchOwner.current);
          const pending = unverifiedToggles.current;
          const refresh = mounted.current && pending.size
            ? groupKey || guardedIds.has(targets[0].id) || data?.overviewOnly || skillPageCache.localPending
              ? reloadLocal() : Promise.all([...pending].map(([id, backups]) => reloadSkill(id, backups)))
            : undefined;
          pending.clear();
          // 当前页已合并单个开关的结果，不必等整份清单才能再次操作。
          if (groupKey || guardedIds.has(targets[0].id)) await Promise.all([settled, refresh]);
          else await settled;
          if (mounted.current && acceptedInventory) skillPageCache.localStartedAt = Date.now();
        }
      } finally {
        skillBatchRegistry.remove(operation);
      }
    }
    if (!groupKey) return notify("Skills", failed ? errors[0] : message, failed ? "failed" : "ok");
    message = tf("已批量{0} {1} 个 Skill", [enabled ? t("启用") : t("停用"), completed]);
    await notify("Skills", failed ? tf("{0}；{1}：{2}", [message, tf("{0} 个 Skill 失败", [failed]), errors.join(t("；"))]) : message, failed ? "failed" : "ok");
  };
  const saveRepo = async (repo: Repo, previousKey?: string) => {
    setBusy(true);
    try {
      const result = await skillBatchRegistry.run(async () => {
        try {
          const request = ++dataRequest.current;
          const result = await invoke<SkillPayload>("upsert_skill_repo", { repo, previousKey });
          applyCurrentPayload(request, result);
          return result;
        } finally { skillBatchRegistry.notifySettled(batchOwner.current); }
      });
      if (!ok(result)) { await notify("Skills", result.message, "failed"); return null; }
      const saved = result.repos.find(item => skillRepoKey(item) === skillRepoKey(repo))
        || result.repos.find(item => item.owner === repo.owner && item.name === repo.name && item.subdir === repo.subdir
          && item.branch === (repo.branch === "main" ? "master" : "main"));
      if (!saved) throw new Error(t("仓库未添加，请检查地址和网络。"));
      return saved;
    } catch (error) {
      await notify("Skills", String(error), "failed");
      return null;
    } finally {
      setBusy(false);
    }
  };
  // 从本地目录导入（#511）：可以选单个 Skill 目录（含 SKILL.md），也可以选放了多个 Skill 的父目录。
  const importLocalSkills = async () => {
    let picked: string | string[] | null;
    try {
      picked = await openDialog({ directory: true, multiple: false, title: t("选择 Skill 目录（含 SKILL.md）或其父目录") });
    } catch (error) {
      await notify("Skills", String(error), "failed");
      return;
    }
    const path = Array.isArray(picked) ? picked[0] : picked;
    if (!path) return;
    // 导入的 Skill 是已安装状态，切到「已安装」才能看到。
    if (await run("import_local_skills", { path })) setTab("installed");
  };
  // 迁移包（#2852）：选中的分组连同 Skill 文件、分组、各 Agent 的启用状态导出成一个 zip。
  const exportSkillBundle = async (selected: ReadonlySet<string>, choices: SkillBundleChoices = new Map()) => {
    const request = skillBundleSelections(bundleGroups, selected);
    request.skills = request.skills.filter(({ id }) => choices.get(id) !== null);
    if (!request.skills.length) return;
    const versions = Object.fromEntries(request.skills.flatMap(({ id }) => {
      const version = choices.get(id);
      return version ? [[id, version]] : [];
    }));
    let path: string | null;
    try {
      path = await saveDialog({ title: t("导出 Skill 迁移包"), defaultPath: "codex-plus-skills.zip", filters: [{ name: "ZIP", extensions: ["zip"] }] });
    } catch (error) {
      await notify("Skills", String(error), "failed");
      return;
    }
    if (!path) return;
    setBusy(true);
    try {
      const result = await invoke<Result>("export_skill_bundle", {
        path, ...request, ...(Object.keys(versions).length && { versions }),
      });
      await notify("Skills", result.message, ok(result) ? "ok" : "failed");
      if (ok(result)) setBundleExportOpen(false);
    } catch (error) {
      await notify("Skills", String(error), "failed");
    } finally {
      setBusy(false);
    }
  };
  // 导入迁移包：后端装文件、恢复各 Agent 的启用状态；分组存在本窗口里，按返回的清单写回。
  const importSkillBundle = async () => {
    let picked: string | string[] | null;
    try {
      picked = await openDialog({ directory: false, multiple: false, title: t("选择 Skill 迁移包"), filters: [{ name: "ZIP", extensions: ["zip"] }] });
    } catch (error) {
      await notify("Skills", String(error), "failed");
      return;
    }
    const path = Array.isArray(picked) ? picked[0] : picked;
    if (!path) return;
    setBusy(true);
    try {
      const { result, groupsSaved } = await skillBatchRegistry.run(async () => {
        try {
          const request = ++dataRequest.current;
          const response = await invoke<SkillBundleImportResult>("import_skill_bundle", { path });
          applyCurrentPayload(request, response);
          const bundle = response.bundle;
          if (!bundle?.skills.length) return { result: response, groupsSaved: null };
          // 任务结束时页面可能已经卸载或重新打开。先合并最新布局并持久化，再通知当前页面。
          if (!response.inventoryOk) return { result: response, groupsSaved: false };
          try {
            const current = readSkillGroupStorage(localStorage.getItem(SKILL_GROUP_STORAGE_KEY));
            const groups = { ...current, ...applySkillBundleGroups(bundle, response.skills, current) };
            localStorage.setItem(SKILL_GROUP_STORAGE_KEY, JSON.stringify(groups));
            skillBatchRegistry.notifyBundleGroups(groups);
            return { result: response, groupsSaved: true };
          } catch {
            return { result: response, groupsSaved: false };
          }
        } finally { skillBatchRegistry.notifySettled(batchOwner.current); }
      });
      if (mounted.current && groupsSaved !== null) setTab("installed");
      const layoutMessage = groupsSaved === null ? "" : t(groupsSaved ? "已恢复分组和排序。" : "分组和排序保存失败，请重新导入迁移包。");
      await notify("Skills", [result.message, layoutMessage].filter(Boolean).join("\n"), ok(result) && groupsSaved !== false ? "ok" : "failed");
    } catch (error) {
      await notify("Skills", String(error), "failed");
      if (mounted.current) void reloadLocal();
    } finally {
      if (mounted.current) setBusy(false);
    }
  };
  const deleteRepo = async (repo: Repo) => { await run("delete_skill_repo", { key: skillRepoKey(repo) }); };
  const inspectRepo = async (repo: Repo) => {
    const result = await invoke<RepoInspection>("inspect_skill_repo", { repo });
    if (ok(result)) await reloadLocal();
    return result;
  };
  const applySourceMatches = async (selections: SourceSelection[]): Promise<Result> => {
    setBusy(true);
    try {
      const result = await skillBatchRegistry.run(async () => {
        try {
          const request = ++dataRequest.current;
          const response = await invoke<SourceApplyResult>("apply_skill_repository_matches", { selections });
          if (response.skills) applyCurrentPayload(request, response);
          else void reloadLocal();
          return response;
        } finally { skillBatchRegistry.notifySettled(batchOwner.current); }
      });
      if (result.applied?.length) setAssignmentsByIdentity((old) => {
        const changes = result.applied.map((item) => ({
          ...item, localPath: item.localPath || selections.find((selection) => selection.localId === item.localId)?.localPath,
        }));
        const next = migrateSkillGroupAssignments(old, changes.filter((item) => !item.localPath).map((item) => ({
          id: item.localId, fromRepoKey: item.fromRepoKey, toRepoKey: item.toRepoKey,
        })));
        for (const change of changes) {
          if (!change.localPath) continue;
          const includesPath = (skill: Skill) => skill.id === change.localId
            && skill.locations?.some((location) => location.originalPath === change.localPath || location.associationPath === change.localPath);
          const previous = data?.skills.find(includesPath);
          const current = result.skills?.find(includesPath);
          if (!previous || !current) continue;
          const from = skillGroupIdentityKey(previous);
          const to = skillGroupIdentityKey(current);
          const value = Object.prototype.hasOwnProperty.call(next, from) ? next[from]
            : skillGroupAssignment(previous, customGroupNames, customGroupAssignments, next);
          if (from !== to && (Object.prototype.hasOwnProperty.call(next, from) || value)
            && !Object.prototype.hasOwnProperty.call(next, to)) next[to] = value;
        }
        return next;
      });
      await notify("Skills", result.message, ok(result) ? "ok" : "failed");
      return result;
    } catch (error) {
      const message = String(error);
      await notify("Skills", message, "failed");
      void reloadLocal();
      return { status: "failed", message };
    } finally { setBusy(false); }
  };
  const restoreBackup = async (backup: SkillBackup) => {
    const destination = backup.restorePath ? `\n${backup.restorePath}` : "";
    if (!(await appConfirm(`${t("恢复此备份？")}${destination}`, { title: t("恢复 Skill 备份"), confirmText: t("恢复") }))) return;
    await run("restore_skill_backup", { backupId: backup.id }, backup.skillId);
  };
  const deleteBackup = async (backup: SkillBackup) => {
    const path = backup.backupPath ? `\n${backup.backupPath}` : "";
    const warning = backup.deleteWarning ? `\n\n${backup.deleteWarning}` : "";
    const message = backup.missing
      ? `${tf("清除已丢失备份“{0}”的记录？", [backup.name || backup.skillId])}${path}\n\n${t("此操作不会删除其他文件。")}${warning}`
      : `${tf("删除 Skill 备份“{0}”？", [backup.name || backup.skillId])}${path}${warning}`;
    if (!(await appConfirm(message, { title: t(backup.missing ? "清除备份记录" : "删除 Skill 备份"), confirmText: t(backup.missing ? "清除记录" : "删除"), danger: true }))) return;
    await run("delete_skill_backup", { backupId: backup.id, missingOnly: !!backup.missing }, backup.skillId);
  };
  const openRepo = (key: string) => { setRepoSelection(key); setDetail(null); setRepoOpen(true); void load("list_installed_skills", true); };
  const deferredQuery = useDeferredValue(query);
  const conflictIds = useMemo(() => {
    const result = new Set<string>();
    for (const skill of data?.skills || []) {
      if (skill.conflict) result.add(skill.id);
    }
    return result;
  }, [data]);
  const guardedIds = useMemo(() => {
    const counts = new Map<string, number>();
    const result = new Set(conflictIds);
    for (const skill of data?.skills || []) {
      if (skill.installed && !skill.bundled) counts.set(skill.id, (counts.get(skill.id) || 0) + 1);
    }
    for (const [id, count] of counts) if (count > 1) result.add(id);
    return result;
  }, [data, conflictIds]);
  const knownSkills = useMemo(() => data?.skills || [], [data]);
  const canToggleSharedCodex = (skill: Skill) => Boolean(skill.locations?.some((location) => location.rootKind === "shared")
    && knownSkills.filter((item) => item.id === skill.id && item.installed
      && item.locations?.some((location) => location.rootKind === "codex" || location.rootKind === "shared")).length === 1);
  const canToggleCodex = (skill: Skill) => canToggleSharedCodex(skill)
    || (skill.displayInstances || [skill]).some((instance) => instance.safeToggleAgents?.includes("codex"));
  const batchSkill = (skill: Skill, agent: string): Skill => {
    if (skill.managedSourceStatus === "needs-sync" && !skillAgents(skill).includes(agent)) return {...skill, conflict: t("请先同步工作副本")};
    if (!guardedIds.has(skill.id)) return skill;
    return { ...skill, conflict: agent === "codex" && canToggleCodex(skill) ? null : skill.conflict || t("请按安装位置管理") };
  };
  useEffect(() => {
    if (!data?.overviewOnly) setAssignmentsByIdentity((old) => migrateSkillInstanceAssignments(old, customGroupAssignments, knownSkills, customGroupNames));
  }, [knownSkills, customGroupAssignments, customGroupNames, data?.overviewOnly]);
  const knownRepositories = useMemo(() => data?.repos || [], [data]);
  const reposByKey = useMemo(() => new Map(knownRepositories.map(repo => [skillRepoKey(repo), repo])), [knownRepositories]);
  const builtinGroupLabel = t("内置");
  const userGroupLabel = t("用户");
  const localGroupLabel = t("本地导入");
  const allGroups = useMemo(() => {
    const result = groupSkills(knownSkills, knownSkills, customGroupNames, customGroupAssignments, groupOrder,
      { builtin: builtinGroupLabel, user: userGroupLabel, source: sourceLabel }, true, groupAliases, assignmentsByIdentity, knownRepositories)
      .map((group) => ({ ...group, items: aggregateSkillGroupItems(group.items) }));
    return groupSortDirection ? sortSkillGroupsByName(result, groupSortDirection) : result;
  }, [knownSkills, knownRepositories, customGroupNames, customGroupAssignments, assignmentsByIdentity, groupOrder, groupSortDirection, groupAliases, builtinGroupLabel, userGroupLabel, localGroupLabel]);
  const bundleGroups = useMemo(() => skillBundleExportGroups(allGroups), [allGroups]);
  // 发现按仓库的实际目录展示。分支和子目录先精确匹配，再按 owner/name 合并分组。
  const discoverGroups = useMemo(() => {
    const repos = knownRepositories.filter(repo => repo.enabled);
    const keys = new Set(repos.map(skillRepoKey));
    const items = (data?.repositorySkills || []).filter(skill => !skill.bundled && keys.has(skill.repoKey));
    const result = groupSkills(items, [], [], {}, groupOrder,
      { builtin: builtinGroupLabel, user: userGroupLabel, source: sourceLabel }, true, groupAliases, {}, repos)
      .filter(group => group.kind === "repo");
    return groupSortDirection ? sortSkillGroupsByName(result, groupSortDirection) : result;
  }, [data?.repositorySkills, knownRepositories, groupOrder, groupAliases, groupSortDirection, builtinGroupLabel, userGroupLabel]);
  const groups = useMemo(() => {
    const searching = Boolean(deferredQuery.trim());
    if (tab === "discover") return !searching ? discoverGroups : discoverGroups.map(group => ({
      ...group, items: group.items.filter(item => matchesManagementQuery(
        [item.id, item.name, item.description, item.repoKey, item.repoPath || "", group.label], deferredQuery)),
    })).filter(group => group.items.length);
    return allGroups.map((group) => ({ ...group, items: group.items.filter((skill) => skill.installed
      && (!searching || (skill.displayInstances || [skill]).some((item) => matchesManagementQuery(
        [item.id, item.name, item.description, item.repoKey, group.label, sourceLabel(item), ...(item.locations || []).map((location) => location.manifestPath)], deferredQuery)))) }))
      .filter((group) => group.items.length || (!searching && group.kind !== "repo"));
  }, [allGroups, discoverGroups, deferredQuery, tab]);

  // 新搜索自动展开命中的组，之后尊重用户对这些组的折叠操作。
  const expandGroups = (keys: string[], expanded: boolean) => {
    setGroupExpanded((previous) => {
      const next = new Map(previous);
      for (const key of keys) next.set(key, expanded);
      return next;
    });
    if (deferredQuery.trim()) {
      setCollapsedMatches((previous) => {
        const next = new Set(previous);
        for (const key of keys) {
          if (expanded) next.delete(key);
          else next.add(key);
        }
        return next;
      });
    }
  };
  const openUrl = async (url: string) => {
    try { await invoke("open_external_url", { url }); }
    catch (e) { await notify("Skills", String(e), "failed"); }
  };
  const createCustomGroup = async () => {
    const normalized = (await appPrompt(t("新建 Skill 分组"), { placeholder: t("分组名称") }))?.trim();
    if (!normalized || customGroupNames.includes(normalized)) return;
    setCustomGroupNames((old) => [...old, normalized]);
  };
  const renameCustomGroup = async (oldName: string) => {
    const normalized = (await appPrompt(t("重命名 Skill 分组"), { defaultValue: oldName, placeholder: t("分组名称") }))?.trim();
    if (!normalized || normalized === oldName || customGroupNames.includes(normalized)) return;
    setCustomGroupNames((old) => old.map((item) => item === oldName ? normalized : item));
    setCustomGroupAssignments((old) => Object.fromEntries(Object.entries(old).map(([id, group]) => {
      const name = legacySkillCustomGroupName(group, customGroupNames);
      return [id, name === oldName ? normalized : name ?? group];
    })));
    setAssignmentsByIdentity((old) => Object.fromEntries(Object.entries(old).map(([key, group]) => [key,
      group === customSkillGroupKey(oldName) ? customSkillGroupKey(normalized) : group])));
    setGroupOrder((old) => old.map((key) => key === customSkillGroupKey(oldName) ? customSkillGroupKey(normalized) : key));
    setGroupExpanded((old) => {
      const next = new Map(old);
      const key = customSkillGroupKey(oldName);
      if (next.has(key)) {
        next.set(customSkillGroupKey(normalized), next.get(key)!);
        next.delete(key);
      }
      return next;
    });
  };
  const deleteCustomGroup = async (name: string) => {
    if (!(await appConfirm(tf("删除分组“{0}”？其中的 Skill 将回到来源分组。", [name]), { title: t("删除分组"), confirmText: t("删除"), danger: true }))) return;
    setCustomGroupNames((old) => old.filter((item) => item !== name));
    setCustomGroupAssignments((old) => Object.fromEntries(Object.entries(old).filter(([, group]) =>
      legacySkillCustomGroupName(group, customGroupNames) !== name)));
    setAssignmentsByIdentity((old) => Object.fromEntries(Object.entries(old).map(([key, group]) => [key,
      group === customSkillGroupKey(name) ? "" : group])));
    setGroupOrder((old) => old.filter((key) => key !== customSkillGroupKey(name)));
    setGroupExpanded((old) => { const next = new Map(old); next.delete(customSkillGroupKey(name)); return next; });
  };
  const assignSkillGroup = (skill: Skill, group: string) => {
    setAssignmentsByIdentity((old) => {
      const next = { ...old };
      for (const item of skill.displayInstances || [skill]) next[skillGroupIdentityKey(item)] = group ? customSkillGroupKey(group) : "";
      return next;
    });
  };
  const handleGroupDragEnd = ({ active, over }: DragEndEvent) => {
    if (!over || active.id === over.id || query.trim() || busy) return;
    const movable = new Set(groups.filter((group) => group.kind === "repo" || group.kind === "custom").map((group) => group.key));
    if (!movable.has(String(active.id)) || !movable.has(String(over.id))) return;
    setGroupOrder(moveSkillGroup(allGroups, String(active.id), String(over.id)));
    setGroupSortDirection(null);
  };
  // 行里的操作都经由这个引用调用最新的实现：传给 SkillRow 的 actions 对象本身不变，memo 才能生效。
  const rowActionImpl = useRef<SkillRowActions | null>(null);
  rowActionImpl.current = {
    openDetails,
    openRepo,
    copyImportLink: async ({ owner, name, branch, subdir }, repoPath) => {
      try {
        const result = await invoke<{ url?: string }>("resource_import_request", {
          action: "buildSkillLink", payload: { owner, name, branch, subdir, repoPath },
        });
        if (!result.url) throw new Error(t("无法生成 Skill 导入链接"));
        await navigator.clipboard.writeText(result.url);
        await notify(t("一键导入链接"), t("已复制。"), "ok");
      } catch (error) {
        await notify("Skills", String(error), "failed");
      }
    },
    setVersionTask,
    assignGroup: assignSkillGroup,
    toggle: (skill, agent, enabled) => runBatch([skill], agent, enabled),
    install: (skill) => { queueUpdate("install_skill", { repoKey: skill.repoKey, id: skill.id }); },
    update: (skill, preview) => {
      if (installerFor(skill)) installers!.open(skill.id);
      else if (preview) setUpdateTarget(previewTarget(skill));
      else queueUpdate("update_skill", { repoKey: skill.repoKey, id: skill.id });
    },
    run,
  };
  const rowActions = useMemo<SkillRowActions>(() => ({
    openDetails: (...args) => rowActionImpl.current!.openDetails(...args),
    openRepo: (...args) => rowActionImpl.current!.openRepo(...args),
    copyImportLink: (...args) => rowActionImpl.current!.copyImportLink(...args),
    setVersionTask: (...args) => rowActionImpl.current!.setVersionTask(...args),
    assignGroup: (...args) => rowActionImpl.current!.assignGroup(...args),
    toggle: (...args) => rowActionImpl.current!.toggle(...args),
    install: (...args) => rowActionImpl.current!.install(...args),
    update: (...args) => rowActionImpl.current!.update(...args),
    run: (...args) => rowActionImpl.current!.run(...args),
  }), []);
  const discoverCount = useMemo(() => discoverGroups.reduce((count, group) => count + group.items.length, 0), [discoverGroups]);
  const installedCount = useMemo(() => aggregateSkillGroupItems(knownSkills.filter(s => s.installed)).length, [knownSkills]);
  const pageLoading = tab === "installed" ? loading : refreshingCatalog || (!data && loading);
  const sortLabel = `${t("按名称排序")} (${groupSortDirection === "asc" ? "A-Z" : groupSortDirection === "desc" ? "Z-A" : "A-Z / Z-A"})`;
  // 同一个 ID 的独立安装可能分属不同仓库和分组。详情按实际位置展示，不受列表过滤影响。
  const currentDetail = useMemo(() => {
    if (!detail?.installed || detail.bundled) return detail;
    const instances = knownSkills.filter(s => s.installed && !s.bundled && s.id === detail.id);
    if (instances.length < 2) return instances[0] || null;
    const selected = instances.find(s => skillIdentityKey(s) === skillIdentityKey(detail))
      || instances.find(s => s.originalDir && s.originalDir === detail.originalDir) || instances[0];
    const locations = new Map(instances.flatMap(s => (s.locations || []).map(loc => [loc.manifestPath, loc] as const)));
    const managed = instances.find(s => s.managedSourceDir);
    return { ...selected, displayInstances: instances, locations: [...locations.values()],
      managedSourceDir: managed?.managedSourceDir, managedSourceStatus: managed?.managedSourceStatus, managedSourceError: managed?.managedSourceError };
  }, [detail, knownSkills]);
  // 空状态分开说：读取中、读取失败、搜索无结果、还没有 Skill，各配合适的按钮。
  const visibleCount = groups.reduce((sum, group) => sum + group.items.length, 0);
  const readFailed = !data ? Boolean(loadError) : !data.inventoryOk && !data.skills.length;
  const refreshCommand = tab === "installed" ? "list_installed_skills" : "refresh_skill_catalog";
  const refreshLabel = tab === "installed" ? t(pageLoading ? "刷新中…" : "刷新已安装") : t(pageLoading ? "刷新目录中" : "刷新目录");
  const openRepoWorkspace = () => { setRepoOpen(true); void load("list_installed_skills", true); };
  const emptyState = visibleCount ? null
    : !data && pageLoading ? <CxLoading label={t("正在读取 Skills…")} rows={5} />
    : readFailed ? <CxEmpty title={t("Skills 读取失败")} detail={loadError || data?.message}><Button onClick={() => void load(refreshCommand)} disabled={pageLoading}>{t("重试")}</Button></CxEmpty>
    : deferredQuery.trim() ? <CxEmpty title={t("没有匹配的 Skill")} detail={tab === "installed" ? t("只搜索了已安装的 Skill，可以到「发现」里找。") : undefined}><Button onClick={() => setQuery("")}>{t("清除搜索")}</Button></CxEmpty>
    : pageLoading ? <CxEmpty title={t("正在扫描…")} />
    : tab === "installed"
      ? <CxEmpty title={t("还没有安装 Skill")} detail={t("从仓库安装，或导入本地已有的 Skill 目录。")}><Button primary onClick={openRepoWorkspace}>{t("管理仓库")}</Button><Button onClick={() => void importLocalSkills()} disabled={busy}>{t("从本地目录导入")}</Button></CxEmpty>
      : <CxEmpty title={t("还没有可安装的 Skill")} detail={t("添加 Skill 仓库后，仓库里的 Skill 会出现在这里。")}><Button primary onClick={openRepoWorkspace}>{t("管理仓库")}</Button></CxEmpty>;
  return <div className="mg-page cx-page mg-skills-page">
    <PageHeader icon={<BookOpen size={20}/>} title="Skills" actions={<>
      {data?.overviewOnly && data.inventoryOk && <small role="status">{loadError || t("正在核对本地版本和备份…")}</small>}
      <button type="button" className="mg-icon-button" aria-label={refreshLabel} title={refreshLabel} onClick={() => { if (tab === "installed") installers?.discover(true); void load(refreshCommand); }} disabled={writing || pageLoading}><RefreshCw size={15} className={pageLoading ? "animate-spin" : undefined}/></button>
      {agentSettings}
      <button type="button" className="cx-primary" onClick={openRepoWorkspace}><Link size={14}/>{t("管理仓库")}</button>
      <Menu>
        <MenuItem onClick={() => void importLocalSkills()} disabled={busy}>{t("从本地目录导入")}</MenuItem>
        <MenuItem onClick={() => void run("import_ccs_skills", {})} disabled={busy}>{t("从 cc-switch 导入")}</MenuItem>
        <MenuItem onClick={() => void importSkillBundle()} disabled={busy} title={t("导入另一台电脑导出的迁移包，恢复 Skill、分组和各 Agent 的启用状态")}>{t("导入迁移包")}</MenuItem>
        <MenuItem onClick={() => setBundleExportOpen(true)} disabled={busy || !data?.inventoryOk || data.overviewOnly} title={t("把分组里的 Skill 连同分组、各 Agent 的启用状态导出成一个 zip，便于换电脑")}>{t("导出迁移包")}</MenuItem>
        <MenuItem onClick={() => setMatchTarget({})} disabled={busy || !data} title={t("为本地 Skill 找到对应的 GitHub 仓库来源")}>{t("匹配仓库")}</MenuItem>
        <MenuItem onClick={() => setDuplicatesOpen(true)} disabled={busy}>{t("预览重复副本")}</MenuItem>
        <MenuItem onClick={() => setBackupsOpen(true)} disabled={busy}>{t("查看 Skill 备份")}</MenuItem>
      </Menu>
    </>} />
    <CxFilters label="Skills" value={tab} onChange={(next) => {
      if (tab === next) return;
      setTab(next);
      setCollapsedMatches(new Set());
      if (next === "installed") void load("list_installed_skills", true);
    }}
      items={[{ id: "installed", label: t("已安装"), count: installedCount }, { id: "discover", label: t("发现"), count: discoverCount }]}
      search={<CxToolbar query={query} onQuery={(value) => {
        setQuery(value);
        setCollapsedMatches(new Set());
      }} placeholder={t("搜索 Skills 或仓库")} />}
      trailing={<>
        {tab === "installed" && <button type="button" className="mg-icon-button" title={t("新建分组")} aria-label={t("新建分组")}
          onClick={createCustomGroup}><FolderPlus size={16}/></button>}
        <button type="button" className="mg-icon-button" disabled={busy || !data}
          aria-label={sortLabel}
          title={`${t("按名称排序")} (${groupSortDirection === "asc" ? "Z-A" : "A-Z"})`} onClick={() => {
            const direction = nextSkillGroupSortDirection(groupSortDirection);
            setGroupOrder(sortSkillGroupKeys(allGroups, direction));
            setGroupSortDirection(direction);
          }}>{groupSortDirection === "asc" ? <ArrowDownAZ size={16}/> : groupSortDirection === "desc" ? <ArrowDownZA size={16}/> : <ArrowDownUp size={16}/>}</button>
        {groups.length > 1 ? <>
          <button type="button" className="mg-icon-button" title={t("全部折叠")} aria-label={t("全部折叠")}
            onClick={() => expandGroups(groups.map((group) => group.key), false)}><ChevronsUp size={16}/></button>
          <button type="button" className="mg-icon-button" title={t("全部展开")} aria-label={t("全部展开")}
            onClick={() => expandGroups(groups.map((group) => group.key), true)}><ChevronsDown size={16}/></button>
        </> : null}
      </>} />
    {reviews.length > 0 && <CxBanner tone="warn" icon={<CloudDownload />} title={<span role="status">{tf("{0} 项更新待确认", [reviews.length])}</span>}
      detail={<span className="cx-skill-failures">{reviews.map(item => {
        const skill = knownSkills.find(s => s.installed && s.id === item.id && (s.repoKey === item.repoKey || s.locations?.some(loc => loc.repoKey === item.repoKey)))
          ?? knownSkills.find(s => s.installed && s.id === item.id);
        return <span className="cx-skill-review" key={JSON.stringify([item.id, item.repoKey, item.localPath])}>
          <button type="button" className="cx-secondary" disabled={!skill || skillBatchRegistry.isWriting(item.id)}
            title={item.localPath || item.repoKey} onClick={() => {
              if (skill && installerFor(skill)) {
                skillBatchRegistry.setReview(item);
                installers!.open(item.id);
              } else if (item.selectLocation) openDetails(skill!, true);
              else setUpdateTarget(item);
            }}>{item.id} · {t("查看更新")}</button>
          <span>{item.reason}</span>
          <button type="button" className="mg-icon-button" title={t("忽略本次提醒")} aria-label={`${item.id} · ${t("忽略本次提醒")}`}
            onClick={() => skillBatchRegistry.setReview(item)}><X size={14}/></button>
        </span>;
      })}</span>}/>}
    {updateFailures && <CxBanner tone="warn" icon={<X />} title={<span role="status" aria-live="polite">{tf("{0} 次 Skill 操作失败", [updateFailures.count])}</span>}
      detail={<span className="cx-skill-failures" role="list" tabIndex={0} aria-label={t("失败的 Skill 列表")}>{updateFailures.details.map((detail) => <span role="listitem" key={JSON.stringify([detail.repoKey, detail.id])}><span>{detail.repoKey}</span> · <strong>{detail.id}</strong>{t("：")}{detail.message}</span>)}</span>}>
      <button type="button" className="mg-icon-button" aria-label={t("关闭 Skill 失败摘要")} title={t("关闭 Skill 失败摘要")} onClick={skillBatchRegistry.clearFailures}><X size={16}/></button>
    </CxBanner>}
    {data?.repoErrors?.length ? <CxBanner tone="warn" icon={<Link />} title={t(data.inventoryOk && data.backupsOk ? "部分仓库读取失败" : "Skill 数据读取失败")} detail={<span className="cx-skill-repo-errors">{data.repoErrors.map((e) => <span key={e}>{e}</span>)}</span>} /> : null}
    <div className="cx-skill-groups" aria-busy={pageLoading} data-columns={agentColumns.length}>
      {groups.length > 0 && <AgentColumnScroll/>}
      {emptyState ? <CxCard>{emptyState}</CxCard> : null}
      {groups.length ?
        <DndContext sensors={groupSensors} collisionDetection={closestCenter} onDragEnd={handleGroupDragEnd}>
          <SortableContext items={groups.map((group) => group.key)} strategy={verticalListSortingStrategy}>{groups.map((group) => {
        const defaultExpanded = groups.length <= 3;
        const collapsed = deferredQuery.trim() ? collapsedMatches.has(group.key) : !(groupExpanded.get(group.key) ?? defaultExpanded);
        const shownItems = group.items.slice(0, rowLimits[group.key] ?? SKILL_GROUP_PAGE);
        const hiddenRows = group.items.length - shownItems.length;
        const allGroupItems = (tab === "installed" ? allGroups : discoverGroups).find((item) => item.key === group.key)?.items || group.items;
        const attentionCount = group.items.filter(skill => skill.installed && (skillAttention(skill, conflictIds.has(skill.id)) || skillCodexStatusError(skill) || installerFor(skill)?.error)).length;
        const available = group.items.filter(skill => {
          if (!skill.installed || skill.bundled) return false;
          const installer = installerFor(skill);
          return installer ? installer.available : skillUpdateRoute(skill, guardedIds.has(skill.id));
        });
        const availableCount = available.length;
        const updateTargets = available.filter(skill => !skillBatchRegistry.isWriting(skill.id));
        const pendingUpdates = group.items.filter((skill) => skill.installed && !skill.bundled && updates.some((item) => item.command === "update_skill" && item.id === skill.id && item.repoKey === skill.repoKey)).length;
        const hasUpdates = pendingUpdates > 0 || availableCount > 0;
        const updateLabel = `${group.label} · ${tf("更新组内可更新 Skill（{0}）", [updateTargets.length])}${pendingUpdates ? ` · ${tf("进行中或排队 {0} 项", [pendingUpdates])}` : ""}`;
        const movable = group.kind === "repo" || group.kind === "custom";
        return <SortableSkillGroup group={group} key={group.key} disabled={!movable || !!query.trim() || busy}>{(handle) => <>
          <header className="cx-skill-group-head">
            {handle}
            <button type="button" className="cx-skill-group-toggle" aria-expanded={!collapsed} onClick={() => expandGroups([group.key], collapsed)}>
              <ChevronDown size={14} className={collapsed ? "mg-chevron-collapsed" : ""}/><strong title={group.label}>{group.label}</strong><span className="cx-section-count">{group.items.length}</span>
              {attentionCount > 0 && <CxBadge tone="warn">{tf("{0} 项需留意", [attentionCount])}</CxBadge>}
              {availableCount > 0 && <CxBadge tone="ok">{tf("{0} 项可更新", [availableCount])}</CxBadge>}
            </button>
            <div className="cx-skill-group-aside">
              {pendingUpdates > 0 && <small role="status">{tf("更新中 · {0}", [pendingUpdates])}</small>}
              {hasUpdates && <button type="button" className="mg-icon-button cx-skill-update-group" aria-label={updateLabel} title={updateLabel} disabled={busy || !updateTargets.length}
                onClick={() => queueGroupUpdates(updateTargets)}><CloudDownload size={15}/></button>}
              <div className="cx-agent-toggles" role="group" aria-label={`${group.label} · ${t("全选")}`}>
                {agentColumns.map((agent) => <GroupAgentSelect group={group} agent={agent} key={agent}
                  busy={toggleBusy || (agent !== "codex" && !data?.agentSkillsDirs?.[agent]) || skillBatchHasPending(batchOperations, allGroupItems, agent)} operations={batchOperations}
                  prepareSkill={batchSkill}
                  onChange={(enabled) => { void runBatch(group.items, agent, enabled, group.key).catch((error) => notify("Skills", String(error), "failed")); }}/>)}
              </div>
              {group.kind === "custom" ? <Menu label={tf("{0} 的更多操作", [group.label])}>
                <MenuItem disabled={busy} onClick={() => renameCustomGroup(group.label)}>{t("重命名")}</MenuItem>
                <MenuItem danger disabled={busy} onClick={() => deleteCustomGroup(group.label)}>{t("删除分组")}</MenuItem>
              </Menu> : <span className="cx-skill-menu-spacer" aria-hidden="true" />}
            </div>
          </header>
          {/* 空分组只留标题（数量 0），不再画一张空卡片。 */}
          {!collapsed && group.items.length ? <CxCard>
            {shownItems.map((s) => <SkillRow key={tab === "installed" ? skillIdentityKey(s) : JSON.stringify([s.repoKey, s.repoPath, s.id])} skill={s} repo={reposByKey.get(s.repoKey)} busy={busy} toggleBusy={toggleBusy} actions={rowActions} agentColumns={agentColumns}
              update={s.bundled ? undefined : updates.find((item) => item.id === s.id)}
              installer={s.installed && !s.bundled ? installerFor(s) : undefined}
              conflict={Boolean(s.conflict) || conflictIds.has(s.id)} guarded={Boolean(s.conflict) || conflictIds.has(s.id) || guardedIds.has(s.id)}
              codexToggleSafe={canToggleCodex(s)} batchOperations={batchOperations} customGroupNames={tab === "installed" ? customGroupNames : []}
              assignment={skillGroupAssignment(s, customGroupNames, customGroupAssignments, assignmentsByIdentity)}
              agentSkillsDirs={data?.agentSkillsDirs} />)}
            {hiddenRows > 0 ? <button type="button" className="cx-session-more" onClick={() => setRowLimits((old) => ({ ...old, [group.key]: shownItems.length + SKILL_GROUP_PAGE }))}>{tf("再显示 {0} 个", [hiddenRows])}</button> : null}
          </CxCard> : null}
        </>}</SortableSkillGroup>;
      })}</SortableContext></DndContext> : null}
    </div>
    {repoOpen && <SkillRepoDrawer repos={data?.repos || []} catalog={data?.repositorySkills || []} counts={data?.repoCounts || {}} initialKey={repoSelection} busy={busy} updates={updates} conflictIds={guardedIds} onClose={() => { setRepoOpen(false); backToDetail(); }} onSave={saveRepo} onDelete={(r) => void deleteRepo(r)} onInspect={inspectRepo} onOpenUrl={(url) => void openUrl(url)} onOpenSkill={openDetails} onRun={(command, args) => { queueUpdate(command, args); }} />}
    {currentDetail && <SkillDetailDrawer key={currentDetail.id} skill={currentDetail} localRevision={localRevision} verifying={data?.overviewOnly}
      installer={installerFor(currentDetail)} onInstaller={() => installers?.open(currentDetail.id)}
      tab={detailTab} onTab={setDetailTab} onRefresh={() => void reloadLocal()}
      onResolve={() => setVersionTask({ id: currentDetail.id, mode: "resolve" })}
      onRun={(action) => run("manage_skill_version", { action }, currentDetail.id)}
      onArchive={() => setVersionTask({ id: currentDetail.id, mode: "archive" })} onExport={openBackup("export")} onRestoreTo={openBackup("restore")}
      onLocal={() => setVersionTask({ id: currentDetail.id, mode: "local" })}
      backups={(data?.backups || []).filter((backup) => backup.skillId === currentDetail.id)} busy={writing || skillBatchRegistry.isWriting(currentDetail.id)}
      onClose={() => setDetail(null)} onOpenUrl={(url) => void openUrl(url)}
      onOpenRepo={(key) => { if (repoOpen) setDetail(null); else { leaveDetail(); openRepo(key); } }}
      onManageSource={() => { leaveDetail(); setDuplicatesOpen(true); }}
      onMatch={(localPath, context) => { leaveDetail(); setMatchTarget({ id: currentDetail.id, localPath, ...context }); }}
      onRestore={(backup) => void restoreBackup(backup)}
      onDeleteBackup={(backup) => void deleteBackup(backup)}
      onUpdate={(repoKey, localPath) => { setUpdateTarget({ id: currentDetail.id, repoKey, localPath }); leaveDetail(); }}
      />}
    {matchTarget && <SkillSourceMatchDrawer repos={data?.repos || []} id={matchTarget.id} localPath={matchTarget.localPath} searchAll={matchTarget.searchAll}
      agentLabel={matchTarget.agentLabel} currentRepoKey={matchTarget.currentRepoKey} currentRepoPath={matchTarget.currentRepoPath}
      localSkillIds={knownSkills.filter((skill) => skill.installed && !skill.bundled
        && (!skill.repoPath || !skill.repoKey.includes("/"))).map((skill) => skill.id)}
      onClose={() => { setMatchTarget(null); backToDetail(); }} onAddRepo={saveRepo} onApply={applySourceMatches}/>}
    {duplicatesOpen && <SkillDuplicatesDrawer onClose={() => { setDuplicatesOpen(false); backToDetail(); }} onArchive={(previewId, id, kind) => run("archive_skill_duplicate", { previewId, id, kind })}/>}
    {bundleExportOpen && <SkillBundleExportDrawer groups={bundleGroups} skills={knownSkills} busy={busy}
      onClose={() => setBundleExportOpen(false)} onReload={reloadLocal}
      onExport={(selected, choices) => void exportSkillBundle(selected, choices)}/>}
    {backupsOpen && <SkillBackupsDrawer backups={data?.backups || []} busy={busy} onClose={() => setBackupsOpen(false)} onRestore={(backup) => void restoreBackup(backup)} onRestoreTo={openBackup("restore")} onDelete={(backup) => void deleteBackup(backup)} onExport={openBackup("export")}/>}
    {versionTask && <SkillVersionPicker task={versionTask} roots={{ ...(data?.codexSkillsDir && { codex: data.codexSkillsDir }), ...data?.agentSkillsDirs, ...(data?.sharedSkillsDir && { shared: data.sharedSkillsDir }) }} onClose={() => setVersionTask(current => current === versionTask ? null : current)} onRun={(action) => run("manage_skill_version", { action }, versionTask.id)}/>}
    {updateTarget && <SkillInPlaceUpdateDrawer id={updateTarget.id} repoKey={updateTarget.repoKey} localPath={updateTarget.localPath}
      onClose={() => { setUpdateTarget(null); backToDetail(); }} onQueue={(request, reviewed) => {
        if (!queueUpdate("update_skill", updateTarget, { request, reviewed })) return false;
        setUpdateTarget(null);
        setReturnDetail(null);
        return true;
      }}/>}
  </div>;
}

