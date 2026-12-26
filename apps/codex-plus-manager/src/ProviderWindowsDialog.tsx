/** 供应商的上下文窗口：按模型填，在共享供应商的详情里编辑。
 * 窗口写进 Agent 的模型资料（Agent 按它压缩上下文），路由时请求比窗口还长的成员排到最后。 */
import { useId, useMemo, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { Check, RefreshCw, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { intlLocale, t, tf } from "./i18n";
import { autoCompactPercentToTokenLimit } from "./model-metadata";
import { formatTokens, maskAccountName, parseContextWindow, parseMaxOutputTokens, type GatewayPoolEntry } from "./gateway-model";
import { parseCompactPercent } from "./gateway-auto-compact-model";
import { usePublicModelLookup } from "./ProviderExtrasDialog";
import { Avatar } from "./gateway-ui";
import { ProviderMetaSyncPanel } from "./ProviderMetaSyncPanel";
import { filterModels } from "./provider-sync-model";
import { windowPicks, windowText } from "./provider-meta-sync-model";
import { useModalShell } from "./use-modal-shell";
import "./ProviderFormDialog.css";

/** 「其它模型」那一行的键：没单独写窗口的模型用它。 */
const FALLBACK = "";

/** 与窗口一起提交的同步来源，后端仅给最终值一致的行做标记。 */
export type WindowSyncPick = { model: string; window: number };

/** 模型多到这个数时，表格上方给一个搜索框。 */
const SEARCH_THRESHOLD = 12;

/** 某个模型单独写的自动压缩百分比（忽略大小写）。 */
function ownPercent(entry: GatewayPoolEntry, model: string): number | undefined {
  const percents = entry.autoCompact?.models ?? {};
  const key = Object.keys(percents).find((name) => name.toLowerCase() === model.toLowerCase());
  return key === undefined ? undefined : percents[key];
}

/** 某个模型单独写的窗口（忽略大小写）。 */
function ownWindow(entry: GatewayPoolEntry, model: string): number | undefined {
  const windows = entry.modelWindows ?? {};
  const key = Object.keys(windows).find((name) => name.toLowerCase() === model.toLowerCase());
  return key === undefined ? undefined : windows[key];
}

/** 某个模型单独写的最大输出 tokens（忽略大小写）。 */
function ownMaxOutput(entry: GatewayPoolEntry, model: string): number | undefined {
  const limits = entry.modelMaxOutputTokens ?? {};
  const key = Object.keys(limits).find((name) => name.toLowerCase() === model.toLowerCase());
  return key === undefined ? undefined : limits[key];
}

/** 详情里一行的展示文字：没填时为空。 */
export function windowSummary(entry: GatewayPoolEntry): string {
  const own = entry.models.filter((model) => ownWindow(entry, model)).length;
  const fallback = entry.contextWindow ?? null;
  const parts: string[] = [];
  if (own) {
    const values = [...new Set(entry.models.map((model) => ownWindow(entry, model) ?? fallback).filter((value): value is number => Boolean(value)))].sort((a, b) => a - b);
    const range = values.length > 1 ? `${windowText(values[0])}–${windowText(values[values.length - 1])}` : windowText(values[0]);
    parts.push(tf("{0} / {1} 个模型 · {2}", [entry.models.filter((model) => ownWindow(entry, model) ?? fallback).length, entry.models.length, range]));
  } else if (fallback) {
    parts.push(tf("所有模型 · {0}", [windowText(fallback)]));
  }
  const outputSummary = maxOutputSummary(entry);
  if (outputSummary) parts.push(outputSummary);
  return parts.join(" · ");
}

/** 最大输出 tokens 的摘要文案：都没填时为空。 */
export function maxOutputSummary(entry: GatewayPoolEntry): string {
  const own = entry.models.filter((model) => ownMaxOutput(entry, model)).length;
  const fallback = entry.maxOutputTokens ?? null;
  if (own) {
    const values = [...new Set(entry.models.map((model) => ownMaxOutput(entry, model) ?? fallback).filter((value): value is number => Boolean(value)))].sort((a, b) => a - b);
    const range = values.length > 1 ? `${formatTokens(values[0])}–${formatTokens(values[values.length - 1])}` : formatTokens(values[0]);
    return tf("最大输出 {0}", [range]);
  }
  return fallback ? tf("最大输出 {0}", [formatTokens(fallback)]) : "";
}

/** 弹窗只列了部分模型（编辑弹窗里按编辑中的列表打开）时，没列出的模型原来单独写的窗口照旧带上，
 * 保存是整表替换，不能把它们丢掉。 */
function unlistedValues(values: Record<string, number> | null | undefined, shown: string[]) {
  const names = new Set(shown.map(model => model.toLowerCase()));
  return Object.fromEntries(Object.entries(values ?? {}).filter(([model]) => !names.has(model.toLowerCase())));
}

export function withUnlistedWindows(entry: GatewayPoolEntry, shown: string[], windows: Record<string, number>): Record<string, number> {
  return { ...unlistedValues(entry.modelWindows, shown), ...windows };
}

export function providerWindowSnapshot(entry: GatewayPoolEntry) {
  return {
    models: entry.models,
    windows: entry.modelWindows ?? {},
    fallback: entry.contextWindow ?? null,
    autoCompact: { models: entry.autoCompact?.models ?? {}, fallback: entry.autoCompact?.fallback ?? null },
    maxOutputTokens: { models: entry.modelMaxOutputTokens ?? {}, fallback: entry.maxOutputTokens ?? null },
  };
}

/** 一列只保留有改动的单元格。首次输入时记下看到的值，未改的行始终跟随新快照。 */
function useWindowColumn(models: string[], read: (model: string) => string, parse: (text: string) => number | null) {
  const [edits, setEdits] = useState<Record<string, { original: string; value: string }>>({});
  const current = Object.fromEntries([...models, FALLBACK].map(model => [model, read(model)]));
  const values = { ...current };
  let conflict = false;
  for (const [model, edit] of Object.entries(edits)) {
    if (!Object.hasOwn(current, model) || (current[model] !== edit.original && parse(current[model]) !== parse(edit.value))) {
      conflict = true;
    }
    values[model] = edit.value;
  }
  const update = (patch: Record<string, string>) => setEdits(previous => {
    const next = { ...previous };
    for (const [model, value] of Object.entries(patch)) {
      if (value === current[model]) delete next[model];
      else next[model] = { original: previous[model]?.original ?? current[model], value };
    }
    return next;
  });
  return { values, update, dirty: Object.keys(edits).length > 0, conflict };
}

export function ProviderWindowsDialog({
  entry,
  busy,
  upstreamSync = false,
  syncOnOpen = false,
  onSave,
  onCancel,
  renderTabs,
  noEnterAnimation,
}: {
  entry: GatewayPoolEntry;
  busy: boolean;
  /** 能「从上游同步」（共享供应商详情里打开、不是订阅账号）。编辑弹窗里按编辑中的列表打开时不给。 */
  upstreamSync?: boolean;
  /** 从详情行的「从上游同步」进来：打开就展开同步面板。 */
  syncOnOpen?: boolean;
  onSave: (
    windows: Record<string, number>,
    fallback: number | null,
    autoCompact: { models: Record<string, number>; fallback: number | null },
    synced: WindowSyncPick[],
    maxOutputTokens: { models: Record<string, number>; fallback: number | null },
  ) => void;
  onCancel: () => void;
  renderTabs?: (runIfClean: (action: () => void) => void) => ReactNode;
  noEnterAnimation?: boolean;
}) {
  const titleId = useId();
  const windowColumn = useWindowColumn(entry.models,
    model => windowText(model ? ownWindow(entry, model) : entry.contextWindow), parseContextWindow);
  const outputColumn = useWindowColumn(entry.models,
    model => String((model ? ownMaxOutput(entry, model) : entry.maxOutputTokens) || ""), parseMaxOutputTokens);
  const percentColumn = useWindowColumn(entry.models,
    model => String((model ? ownPercent(entry, model) : entry.autoCompact?.fallback) || ""), parseCompactPercent);
  const { values: rows, update: setRows } = windowColumn;
  const { values: maxOutputs, update: setMaxOutputs } = outputColumn;
  const { values: percents, update: setPercents } = percentColumn;
  const { lookup, fillPublic } = usePublicModelLookup("windows", entry.baseUrl, entry.models, rows, hits => {
    setRows(Object.fromEntries(hits.map(([model, match]) => [model, windowText(match.context)])));
  });
  // 从上游同步：展开同步面板；填进来的值记下来做高亮，保存时还没被改掉的记成同步来的。
  const [syncOpen, setSyncOpen] = useState(upstreamSync && syncOnOpen);
  const [filled, setFilled] = useState<Record<string, number>>({});
  const [query, setQuery] = useState("");
  const shownModels = useMemo(() => filterModels(entry.models, query, (model) => model), [entry.models, query]);
  const dirty = windowColumn.dirty || outputColumn.dirty || percentColumn.dirty;
  const conflict = windowColumn.conflict || outputColumn.conflict || percentColumn.conflict;
  const { backdropProps, dialogProps, requestClose, confirmAction } = useModalShell<HTMLFormElement>({ onClose: onCancel, dirty, labelledBy: titleId });

  // 写错的（不是 128k / 1M / 纯数字，或小于 1000）在保存前标出来。
  const invalid = Object.entries(rows).filter(([, text]) => {
    const value = parseContextWindow(text);
    return value !== null && (!Number.isFinite(value) || value < 1000);
  }).map(([model]) => model);

  // 最大输出 tokens 写错的标出来：不是正整数或 8k / 64k 写法。
  const invalidMaxOutput = Object.entries(maxOutputs).filter(([, text]) => Number.isNaN(parseMaxOutputTokens(text))).map(([model]) => model);

  // 阈值写错的同样标出来：不是 1~100 的数字。
  const invalidPercent = Object.entries(percents).filter(([, text]) => Number.isNaN(parseCompactPercent(text))).map(([model]) => model);

  const fromUpstream = (model: string) => filled[model] !== undefined && parseContextWindow(rows[model] ?? "") === filled[model];
  const compactPreview = (model: string) => {
    const window = parseContextWindow(rows[model] ?? "") ?? parseContextWindow(rows[FALLBACK] ?? "");
    const percent = parseCompactPercent(percents[model] ?? "") ?? parseCompactPercent(percents[FALLBACK] ?? "");
    if (!window || window < 1000 || !percent) return null;
    const limit = autoCompactPercentToTokenLimit(String(window), String(percent));
    return limit === null ? null : <small className="compact-limit-preview">{limit.toLocaleString(intlLocale())} tokens</small>;
  };
  const row = (model: string, label: ReactNode) => (
    <div
      className="pf-price-row pf-window-row"
      data-invalid={invalid.includes(model) || invalidMaxOutput.includes(model) || invalidPercent.includes(model)}
      data-upstream={fromUpstream(model) || undefined}
      key={model || "*"}
      title={fromUpstream(model) ? t("从上游同步填入，保存后生效") : undefined}
    >
      {label}
      <Input
        aria-label={t("上下文窗口")}
        onChange={(event) => {
          const text = event.currentTarget.value;
          setRows({ [model]: text });
        }}
        placeholder={model === FALLBACK ? t("用模型自带资料") : "—"}
        spellCheck={false}
        value={rows[model] ?? ""}
      />
      <Input
        aria-label={t("最大输出 tokens")}
        inputMode="numeric"
        onChange={(event) => {
          const text = event.currentTarget.value;
          setMaxOutputs({ [model]: text });
        }}
        placeholder={model === FALLBACK ? (entry.protocol === "anthropicMessages" ? "8192" : t("默认")) : "—"}
        spellCheck={false}
        title={t("单次回复最大输出 tokens，如 8192、64k；留空沿用默认")}
        value={maxOutputs[model] ?? ""}
      />
      <div>
        <Input
          aria-label={t("自动压缩阈值")}
          onChange={(event) => {
            const text = event.currentTarget.value;
            setPercents({ [model]: text });
          }}
          placeholder={model === FALLBACK ? t("默认") : "—"}
          spellCheck={false}
          title={t("窗口的百分比，如 85；留空用 Codex 默认压缩")}
          value={percents[model] ?? ""}
        />
        {compactPreview(model)}
      </div>
    </div>
  );

  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <form
        {...dialogProps}
        className="pf-modal pf-extras-modal"
        data-no-enter={noEnterAnimation ? "true" : undefined}
        data-tabbed={renderTabs ? "true" : undefined}
        onSubmit={(event) => {
          event.preventDefault();
          if (busy || conflict || invalid.length || invalidMaxOutput.length || invalidPercent.length) return;
          const windows = unlistedValues(entry.modelWindows, entry.models);
          for (const model of entry.models) {
            const value = parseContextWindow(rows[model] ?? "");
            if (value) windows[model] = value;
          }
          const maxOutputModels = unlistedValues(entry.modelMaxOutputTokens, entry.models);
          for (const model of entry.models) {
            const value = parseMaxOutputTokens(maxOutputs[model] ?? "");
            if (value !== null) maxOutputModels[model] = value;
          }
          const models = unlistedValues(entry.autoCompact?.models, entry.models);
          for (const model of entry.models) {
            const value = parseCompactPercent(percents[model] ?? "");
            if (value !== null) models[model] = value;
          }
          const synced = Object.entries(filled)
            .filter(([model, window]) => windows[model] === window)
            .map(([model, window]) => ({ model, window }));
          onSave(windows, parseContextWindow(rows[FALLBACK] ?? "") || null, {
            models,
            fallback: parseCompactPercent(percents[FALLBACK] ?? ""),
          }, synced, {
            models: maxOutputModels,
            fallback: parseMaxOutputTokens(maxOutputs[FALLBACK] ?? ""),
          });
        }}
      >
        <header className="pf-head">
          <Avatar baseUrl={entry.baseUrl} name={entry.name} />
          <div>
            <strong id={titleId}>{tf("{0} 的上下文窗口", [maskAccountName(entry.name)])}</strong>
            <small>{t("Agent 按它压缩上下文；请求比它还长时，路由先试别家")}</small>
          </div>
          <button aria-label={t("关闭")} className="pf-icon" onClick={() => void requestClose()} type="button"><X /></button>
        </header>
        {renderTabs?.((action) => void confirmAction(action))}

        <div className="pf-body">
          <section className="pf-section">
            <h4>
              {t("上下文窗口")}<small>{t("按模型填，如 128k、1M")}</small>
              <button className="pf-action" disabled={!entry.models.length || lookup.state === "loading"} onClick={() => void fillPublic()} type="button">
                <RefreshCw className={lookup.state === "loading" ? "animate-spin" : ""} />{t("按公开资料填写")}
              </button>
              {upstreamSync && !syncOpen ? (
                <button className="pf-action" onClick={() => setSyncOpen(true)} title={t("读取上游 /models 返回的上下文窗口，先列出差异，勾选后填入")} type="button">
                  <RefreshCw />{t("从上游同步")}
                </button>
              ) : null}
            </h4>
            {lookup.state === "done" ? (
              <p className="pf-note" data-tone={lookup.found ? "ok" : undefined}>
                {lookup.found ? <Check /> : null}
                {tf("models.dev 里找到 {0} / {1} 个模型的窗口，其余需要的话手动填写。", [lookup.found, entry.models.length])}
              </p>
            ) : lookup.state === "loading" ? (
              <p className="pf-note">{t("正在查公开资料…")}</p>
            ) : (
              <p className="pf-note">{t("留空的模型用「其它模型」那一行；都不填就用模型自带的资料。最大输出 tokens 和自动压缩阈值均可按模型填写，留空沿用默认。")}</p>
            )}
            {Object.values(percents).some((value) => value.trim()) ? (
              <p className="pf-note">{t("Codex 额外估算历史推理时可能提前压缩。经本地代理的请求可在「会话 → Codex → 修复与维护」开启「按上报用量判断压缩（实验）」。如在一轮结束时提前压缩，请检查 Codex++ 设置里的「回合结束后压缩」。")}</p>
            ) : null}
            {entry.models.length >= SEARCH_THRESHOLD ? (
              <Input aria-label={t("搜索模型")} className="pf-table-search" onChange={(event) => setQuery(event.currentTarget.value)} placeholder={t("搜索模型")} value={query} />
            ) : null}
            <div className="pf-price-table">
              <div className="pf-price-row pf-window-row pf-price-head">
                <span>{t("模型")}</span>
                <span>{t("上下文窗口")}</span>
                <span>{t("最大输出 tokens")}</span>
                <span>{t("自动压缩阈值")}</span>
              </div>
              <div className="pf-price-rows">
                {shownModels.map((model) => row(model, <code title={model}>{model}</code>))}
                {row(FALLBACK, <span className="pf-price-fallback">{t("其它模型")}</span>)}
              </div>
            </div>
          </section>
          {syncOpen ? (
            <ProviderMetaSyncPanel
              entryId={entry.id}
              kind="windows"
              onFill={(preview, picked) => {
                // 填精确数值（不用 128K 这类缩写，免得换算有误差）。
                const picks = windowPicks(preview, picked);
                setRows(Object.fromEntries(picks.map((pick) => [pick.model, String(pick.window)])));
                setFilled((previous) => ({ ...previous, ...Object.fromEntries(picks.map((pick) => [pick.model, pick.window])) }));
              }}
            />
          ) : null}
        </div>

        <footer className="pf-foot">
          <span className="pf-error">
            {conflict ? t("设置版本已变化，草稿无法保存。请重新打开编辑。") : invalid.length
              ? t("窗口要写成 128k、1M 或至少 1000 的数字")
              : invalidMaxOutput.length
                ? t("最大输出 tokens 要写成正整数，或 8k / 64k 这样的写法")
                : invalidPercent.length
                  ? t("自动压缩阈值要写成 1 到 100 之间的数字")
                  : ""}
          </span>
          <Button onClick={() => void requestClose()} size="sm" type="button" variant="secondary">{t("取消")}</Button>
          <Button disabled={busy || conflict || invalid.length > 0 || invalidMaxOutput.length > 0 || invalidPercent.length > 0} size="sm" type="submit">{busy ? t("保存中") : t("保存")}</Button>
        </footer>
      </form>
    </div>,
    document.body,
  );
}
