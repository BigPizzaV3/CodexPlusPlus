/** 供应商的模型列表：手动增删、设默认模型，以及「从上游同步」（#2785，原来单独的同步弹窗并进来了）。
 * 同步用存下的凭据（订阅账号也能刷）拉上游、列出差异：上游已没有的默认勾选移除（可取消以保留），
 * 上游新增的默认不勾、可搜索多选。勾选的改动和手动增删一起在保存时写入；后台检查已发现的差异打开时直接带进来。 */
import { useEffect, useId, useMemo, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { RefreshCw, Search, Star, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { t, tf } from "./i18n";
import { errorText } from "@/lib/utils";
import { maskAccountName, splitModels, type GatewayPoolEntry } from "./gateway-model";
import { Avatar } from "./gateway-ui";
import { AppSelect } from "./AppSelect";
import { defaultSyncRemovals, filterModels, refreshSyncSelection, sameModel, upstreamDiff, type ModelSyncPreview, type UpstreamDiff } from "./provider-sync-model";
import { useEscapeLayer } from "./use-escape-layer";
import { useModalShell } from "./use-modal-shell";
import "./ProviderFormDialog.css";

type ModelSyncPicks = { remove: string[]; add: string[] };
export type ModelEditContext = ModelSyncPicks & { originalModels: string[]; originalDefault: string };

type PreviewResult = { status: string; message: string } & Partial<ModelSyncPreview>;
type SyncPreview = { diff: UpstreamDiff; upstreamCount: number | null };

/** 上游新增的勾选列表最多画这么多行，多的靠搜索。 */
const PICKER_LIMIT = 500;

export function ProviderModelsDialog({
  entry,
  busy,
  syncOnOpen = false,
  onSave,
  onCancel,
  renderTabs,
  noEnterAnimation,
}: {
  entry: GatewayPoolEntry;
  busy: boolean;
  /** 从「从上游同步」「+N 新模型」进来：打开就拉上游。 */
  syncOnOpen?: boolean;
  onSave: (models: string[], defaultModel: string, edit: ModelEditContext) => void;
  onCancel: () => void;
  renderTabs?: (runIfClean: (action: () => void) => void) => ReactNode;
  noEnterAnimation?: boolean;
}) {
  const titleId = useId();
  // 后台刷新 entry 时仍使用打开弹窗时的基线，不能给旧草稿套上新版本。
  const [baseline] = useState(() => ({
    originalModels: [...entry.models],
    originalDefault: entry.defaultModel ?? entry.models[0] ?? "",
  }));
  const [models, setModels] = useState<string[]>(baseline.originalModels);
  const [defaultModel, setDefaultModel] = useState(baseline.originalDefault || baseline.originalModels[0] || "");
  const [preview, setPreview] = useState<SyncPreview | null>(() => {
    if (syncOnOpen) return null;
    // 后台检查已经发现的差异直接带进来，不用再拉。
    const added = entry.upstreamNew ?? [];
    const removed = entry.upstreamGone ?? [];
    return added.length || removed.length ? { diff: { added, removed }, upstreamCount: null } : null;
  });
  const [syncing, setSyncing] = useState(syncOnOpen);
  const [syncError, setSyncError] = useState("");
  const diff = preview?.diff;
  const keys = entry.keys ?? [];
  const [keyId, setKeyId] = useState("");
  const [remove, setRemove] = useState<Set<string>>(() => defaultSyncRemovals(syncOnOpen ? [] : entry.upstreamGone ?? [], keys.length));
  const [add, setAdd] = useState<Set<string>>(new Set());
  const [query, setQuery] = useState("");
  const [input, setInput] = useState("");
  const searchInput = useRef<HTMLInputElement>(null);
  const request = useRef(0);

  const failRefresh = (message: string) => {
    setRemove(new Set());
    setSyncError(diff?.removed.length
      ? tf("{0}。上次移除预览已失效，如仍要移除请重新勾选。", [message])
      : message);
  };

  const load = async () => {
    const sequence = ++request.current;
    setSyncing(true);
    setSyncError("");
    try {
      const result = await invoke<PreviewResult>("preview_gateway_provider_models_sync", { id: entry.id, keyId: keyId || null });
      if (sequence !== request.current) return;
      if (result.status !== "ok" || !result.upstream?.length) {
        failRefresh(t(result.message || "读取失败"));
        return;
      }
      // 和对话框里当前的列表比（可能已经手动改过）。
      const next = upstreamDiff(models, result.upstream);
      const defaults = defaultSyncRemovals(next.removed, keys.length);
      setRemove((current) => refreshSyncSelection(diff?.removed ?? [], current, next.removed, defaults));
      setAdd((current) => refreshSyncSelection(diff?.added ?? [], current, next.added));
      setPreview({ diff: next, upstreamCount: result.upstream.length });
    } catch (error) {
      if (sequence === request.current) failRefresh(t(errorText(error) || "读取失败"));
    } finally {
      if (sequence === request.current) setSyncing(false);
    }
  };
  useEffect(() => {
    if (syncOnOpen) void load();
    // 只在打开时拉一次；之后点「从上游同步」再拉。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // 手动增删以后，差异按当前列表重新对一遍：已手动加进来的不算新增，已手动删掉的不算下架。
  const pendingAdded = useMemo(() => (diff?.added ?? []).filter((model) => !models.some((item) => sameModel(item, model))), [diff, models]);
  const pendingRemoved = useMemo(() => models.filter((model) => (diff?.removed ?? []).some((item) => sameModel(item, model))), [diff, models]);
  const picks = useMemo<ModelSyncPicks>(() => ({
    remove: pendingRemoved.filter((model) => remove.has(model)),
    add: pendingAdded.filter((model) => add.has(model)),
  }), [pendingRemoved, pendingAdded, remove, add]);
  const finalModels = useMemo(() => {
    const kept = models.filter((model) => !picks.remove.includes(model));
    for (const model of picks.add) if (!kept.some((item) => sameModel(item, model))) kept.push(model);
    return kept;
  }, [models, picks]);
  const finalDefault = finalModels.find((model) => model === defaultModel) ?? finalModels[0] ?? "";
  const defaultReplaced = Boolean(defaultModel) && picks.remove.includes(defaultModel);
  const visibleAdded = useMemo(() => filterModels(pendingAdded, query, (model) => model), [pendingAdded, query]);
  const dirty = input.trim() !== "" || picks.remove.length > 0 || picks.add.length > 0
    || models.length !== baseline.originalModels.length || models.some((model, index) => model !== baseline.originalModels[index])
    || defaultModel !== (baseline.originalDefault || baseline.originalModels[0] || "");
  const { backdropProps, dialogProps, requestClose, confirmAction } = useModalShell<HTMLFormElement>({ onClose: onCancel, dirty, labelledBy: titleId });
  const clearSearch = () => {
    setQuery("");
    searchInput.current?.focus({ preventScroll: true });
  };
  useEscapeLayer(Boolean(query && pendingAdded.length), clearSearch);
  const changeKey = (next: string) => {
    if (next === keyId) return;
    const resetPreview = () => {
      setKeyId(next);
      setPreview(null);
      setQuery("");
      setSyncError("");
      setAdd(new Set());
      setRemove(new Set());
    };
    if (picks.add.length || picks.remove.length) {
      void confirmAction(resetPreview, t("切换 Key 将清除本次同步的勾选，需要重新获取模型。"));
    } else {
      resetPreview();
    }
  };

  const addModels = (list: string[]) => setModels((previous) => [...previous, ...list.filter((model) => !previous.some((item) => sameModel(item, model)))]);
  const removeModel = (model: string) => setModels((previous) => previous.filter((item) => item !== model));
  const commitInput = () => {
    if (input.trim()) addModels(splitModels(input));
    setInput("");
  };
  const toggle = (set: Set<string>, model: string, update: (next: Set<string>) => void) => {
    const next = new Set(set);
    if (next.has(model)) next.delete(model);
    else next.add(model);
    update(next);
  };

  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <form
        {...dialogProps}
        className="pf-modal pf-sync-modal"
        data-no-enter={noEnterAnimation ? "true" : undefined}
        data-tabbed={renderTabs ? "true" : undefined}
        onSubmit={(event) => {
          event.preventDefault();
          if (busy || syncing || !finalModels.length) return;
          onSave(finalModels, finalDefault, { ...baseline, ...picks });
        }}
      >
        <header className="pf-head">
          <Avatar baseUrl={entry.baseUrl} name={entry.name} />
          <div>
            <strong id={titleId}>{tf("{0} 的模型", [maskAccountName(entry.name)])}</strong>
            <small>{t("Agent 请求这些模型名时会路由到这个供应商")}</small>
          </div>
          <button aria-label={t("关闭")} className="pf-icon" onClick={() => void requestClose()} type="button"><X /></button>
        </header>
        {renderTabs?.((action) => void confirmAction(action))}

        <div className="pf-body">
          <section className="pf-section">
            <h4>
              {t("模型")}<em>{models.length}</em>
              <button
                className="pf-action"
                disabled={busy || syncing}
                onClick={() => void load()}
                title={t("用已保存的 Key 或登录拉取上游模型，先列出差异，勾选后再改列表")}
                type="button"
              >
                <RefreshCw className={syncing ? "animate-spin" : ""} />{syncing ? t("获取中…") : t("从上游同步")}
              </button>
            </h4>
            {keys.length > 1 ? (
              <div className="pf-field">
                <span>{t("获取模型使用的 Key")}</span>
                <AppSelect
                  ariaLabel={t("获取模型使用的 Key")}
                  disabled={syncing}
                  value={keyId}
                  options={[
                    { value: "", label: t("当前选中的 Key") },
                    ...keys.map(item => ({
                      value: item.id,
                      label: item.masked,
                      disabled: entry.credentials?.some(c => c.id === item.id && c.settings.disabled),
                    })),
                  ]}
                  onChange={changeKey}
                />
                <small className="pf-note">{t("只用于本次获取，不会切换默认 Key。不同 Key 的可见模型可能不同，移除需手动勾选。")}</small>
              </div>
            ) : null}
            <div className="pf-chips">
              {models.map((model) => {
                const leaving = picks.remove.includes(model);
                return (
                  <span className="pf-chip" data-default={model === defaultModel} data-gone={leaving} key={model}>
                    <button aria-label={tf("设 {0} 为默认模型", [model])} className="pf-star" onClick={() => setDefaultModel(model)} title={model === defaultModel ? t("默认模型") : t("设为默认模型")} type="button">
                      <Star />
                    </button>
                    <span title={leaving ? t("上游已没有这个模型") : undefined}>{model}</span>
                    <button aria-label={tf("移除 {0}", [model])} className="pf-chip-remove" onClick={() => removeModel(model)} type="button"><X /></button>
                  </span>
                );
              })}
              <input
                aria-label={t("添加模型")}
                className="pf-chip-input"
                onBlur={commitInput}
                onChange={(event) => setInput(event.currentTarget.value)}
                onKeyDown={(event) => {
                  if (event.nativeEvent.isComposing || event.keyCode === 229) return;
                  if (event.key === "Enter" || event.key === ",") {
                    event.preventDefault();
                    commitInput();
                  }
                }}
                placeholder={models.length ? t("添加模型…") : t("输入模型名回车添加，或从上游同步")}
                value={input}
              />
            </div>
            <p className="pf-hint">{t("星标是默认模型。新加的模型保存后会按公开价格表自动填价格。")}</p>
          </section>

          {syncing ? (
            <section className="pf-section">
              <p className="pf-note"><RefreshCw className="animate-spin" />{t("正在用已保存的 Key 或登录获取上游模型…")}</p>
            </section>
          ) : null}
          {syncError ? (
            <section className="pf-section">
              <p className="pf-note" data-tone="error" role="alert">{syncError}</p>
              <button className="pf-link" disabled={busy} onClick={() => void load()} type="button"><RefreshCw />{t("重试")}</button>
            </section>
          ) : null}
          {!syncing && !syncError && preview && !pendingAdded.length && !pendingRemoved.length && preview.upstreamCount !== null ? (
            <section className="pf-section">
              <p className="pf-note" data-tone="ok">{tf("上游有 {0} 个模型，列表已是最新。", [preview.upstreamCount])}</p>
            </section>
          ) : null}

          {!syncing && pendingRemoved.length ? (
            <section className="pf-section">
              <h4>
                {syncError ? t("上次预览的移除项") : t("上游已没有")}<em>{pendingRemoved.length}</em>
                <small>{syncError || keys.length > 1 ? t("默认保留，勾选要移除的") : t("默认移除，取消勾选可保留")}</small>
              </h4>
              <div className="pf-picker">
                <div className="pf-picker-list">
                  {pendingRemoved.map((model) => (
                    <label key={model}>
                      <input checked={remove.has(model)} onChange={() => toggle(remove, model, setRemove)} type="checkbox" />
                      <span>{model}</span>
                      <span className="pf-picker-tag" data-tone={remove.has(model) ? "remove" : undefined}>
                        {remove.has(model) ? t("将移除") : t("保留")}
                      </span>
                    </label>
                  ))}
                </div>
              </div>
              <p className="pf-hint">{t("移除的模型单独填的价格、上下文窗口和思考等级会一并清掉。")}</p>
            </section>
          ) : null}

          {pendingAdded.length ? (
            <section className="pf-section">
              <h4>
                {t("上游新增")}<em>{pendingAdded.length}</em>
                <small>{t("默认不加，勾选要加入的")}</small>
              </h4>
              <div className="pf-picker">
                <div className="pf-picker-head">
                  <Search />
                  <input
                    aria-label={t("搜索上游新增的模型")}
                    ref={searchInput}
                    onChange={(event) => setQuery(event.currentTarget.value)}
                    onKeyDown={(event) => {
                      // 搜索框在表单里：回车只是搜索，不能提交。
                      if (event.nativeEvent.isComposing || event.keyCode === 229) return;
                      if (event.key === "Enter") event.preventDefault();
                    }}
                    placeholder={t("搜索模型")}
                    value={query}
                  />
                  {query ? <button aria-label={t("清除搜索")} className="pf-icon" onClick={clearSearch} type="button"><X /></button> : null}
                  <button className="pf-link" disabled={!visibleAdded.length} onClick={() => setAdd(new Set([...add, ...visibleAdded]))} type="button">{t("全选")}</button>
                  <button className="pf-link" disabled={!visibleAdded.some((model) => add.has(model))} onClick={() => setAdd(new Set([...add].filter((model) => !visibleAdded.includes(model))))} type="button">{t("全不选")}</button>
                </div>
                <div className="pf-picker-list">
                  {visibleAdded.slice(0, PICKER_LIMIT).map((model) => (
                    <label key={model}>
                      <input checked={add.has(model)} onChange={() => toggle(add, model, setAdd)} type="checkbox" />
                      <span>{model}</span>
                    </label>
                  ))}
                  {!visibleAdded.length ? <span className="pf-picker-empty">{t("没有匹配的模型")}</span> : null}
                  {visibleAdded.length > PICKER_LIMIT ? (
                    <span className="pf-picker-empty">{tf("只显示前 {0} 个，共 {1} 个；用搜索缩小范围。", [PICKER_LIMIT, visibleAdded.length])}</span>
                  ) : null}
                </div>
              </div>
            </section>
          ) : null}

          {defaultReplaced && finalDefault ? (
            <section className="pf-section">
              <p className="pf-note">{tf("默认模型 {0} 将被移除，改用 {1}。", [defaultModel, finalDefault])}</p>
            </section>
          ) : null}
        </div>

        <footer className="pf-foot">
          <span className="pf-error">{finalModels.length ? "" : t("至少保留一个模型")}</span>
          {picks.add.length || picks.remove.length ? <span className="pf-sync-summary">{tf("新增 {0} · 移除 {1}", [picks.add.length, picks.remove.length])}</span> : null}
          <Button onClick={() => void requestClose()} size="sm" type="button" variant="secondary">{t("取消")}</Button>
          <Button disabled={busy || syncing || !finalModels.length} size="sm" type="submit">{busy ? t("保存中") : t("保存")}</Button>
        </footer>
      </form>
    </div>,
    document.body,
  );
}
