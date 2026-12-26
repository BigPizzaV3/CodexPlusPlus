/**
 * 一家供应商里的多个 Key / 登录账号：添加、移除账号，分配方式，以及每个 Key / 账号单独的设置
 * （停用、权重、只给哪些模型、额度上限）。从 Codex「连接与供应商」和 Claude「供应商」的行菜单打开。
 *
 * 版式跟「从第三方导入」一样：上面是分配方式的选项卡，下面一行一个账号（额度条、设置摘要、开关），
 * 点行尾的箭头在行内展开它的设置，拖行首的把手调先后，最后一行是「添加账号」。
 */
import { useId, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { closestCenter, DndContext, KeyboardSensor, PointerSensor, useSensor, useSensors, type DragEndEvent } from "@dnd-kit/core";
import { arrayMove, SortableContext, sortableKeyboardCoordinates, useSortable, verticalListSortingStrategy } from "@dnd-kit/sortable";
import { CSS as DndCSS } from "@dnd-kit/utilities";
import { ChevronDown, GripVertical, Plus, Trash2, X } from "lucide-react";
import { Input } from "@/components/ui/input";
import { t, tf } from "./i18n";
import {
  CREDENTIAL_ROTATIONS,
  credentialRotationDescription,
  credentialRotationLabel,
  maskAccountName,
  type CredentialRotation,
  type CredentialSettings,
  type CredentialView,
  type GatewayPoolEntry,
} from "./gateway-model";
import { Avatar, QuotaWindows, Switch } from "./gateway-ui";
import { hasCredentialOverrides } from "./ProviderCredentials";
import { useModalShell } from "./use-modal-shell";

/** 跟全局 Key 策略时的选项值。 */
const FOLLOW_GLOBAL = "global";
type RotationChoice = CredentialRotation | typeof FOLLOW_GLOBAL;

/** 每个凭据在表单里的样子：数字都先当文字编辑。 */
type Draft = { disabled: boolean; weight: string; models: string; cap: string };

/** primary / official 会在移除账号后被复用。旧载荷没有编辑版本时也避免串用不同标签和设置。 */
function draftKey(item: CredentialView): string {
  return item.revision ?? JSON.stringify([item.kind, item.id, item.label, item.settings]);
}

function draftOf(settings: CredentialSettings): Draft {
  return {
    disabled: Boolean(settings.disabled),
    weight: settings.weight ? String(settings.weight) : "",
    models: (settings.models ?? []).join(", "),
    cap: settings.usedPercentLimit ? String(settings.usedPercentLimit) : "",
  };
}

/** 留空是 null；不是 min–max 的整数是 NaN。 */
function parseBounded(text: string, min: number, max: number): number | null {
  const value = text.trim();
  if (!value) return null;
  const number = Number(value);
  return Number.isInteger(number) && number >= min && number <= max ? number : Number.NaN;
}

export function settingsFromDraft(draft: Draft): CredentialSettings {
  return {
    disabled: draft.disabled,
    weight: parseBounded(draft.weight, 1, 1000),
    models: draft.models.split(/[,，\s]+/).map((model) => model.trim()).filter(Boolean),
    usedPercentLimit: parseBounded(draft.cap, 1, 100),
  };
}

function sameSettings(left: CredentialSettings, right: CredentialSettings): boolean {
  return Boolean(left.disabled) === Boolean(right.disabled)
    && (left.weight ?? null) === (right.weight ?? null)
    && (left.usedPercentLimit ?? null) === (right.usedPercentLimit ?? null)
    && (left.models ?? []).join("\n") === (right.models ?? []).join("\n");
}

/** 行上的设置摘要：「权重 3 · 只给 flash · 用到 90% 先不用」。只列和默认不同的。 */
function settingsSummary(settings: CredentialSettings, weighted: boolean): string {
  const weight = settings.weight;
  const cap = settings.usedPercentLimit;
  return [
    weighted && weight && weight !== 1 && !Number.isNaN(weight) ? tf("权重 {0}", [weight]) : "",
    settings.models?.length ? tf("只给 {0}", [settings.models.join("、")]) : "",
    cap && !Number.isNaN(cap) ? tf("用到 {0}% 先不用", [cap]) : "",
  ].filter(Boolean).join(" · ");
}

export type CredentialChanges = {
  /** 编辑前的全部凭据版本，按后端返回的顺序提交。 */
  expected: string[];
  rotation: CredentialRotation | null;
  settings: Record<string, CredentialSettings>;
  /** 拖动后的先后（全部凭据 id）；没拖过为 undefined。 */
  order?: string[];
};

/** 可拖动的一行：把手在行首，拖动时跟手，其余行让位。 */
function SortableRow({ id, draggable, label, off, open, children }: { id: string; draggable: boolean; label: string; off: boolean; open: boolean; children: (handle: ReactNode) => ReactNode }) {
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({ id, disabled: !draggable });
  const handle = draggable ? (
    <span {...attributes} {...listeners} aria-label={tf("拖动调整 {0} 的先后", [label])} className="pcd-grip" title={t("拖动调整先后：排在前面的先用")}>
      <GripVertical className="h-4 w-4" />
    </span>
  ) : null;
  return (
    <div
      className="pcd-row"
      data-dragging={isDragging || undefined}
      data-off={off || undefined}
      data-open={open || undefined}
      ref={setNodeRef}
      style={{ transform: DndCSS.Translate.toString(transform), transition: isDragging ? "none" : transition ?? "transform 200ms ease" }}
    >
      {children(handle)}
    </div>
  );
}

export function ProviderCredentialsDialog({
  entry,
  busy,
  globalRoundRobin,
  directModeNotice,
  loggingIn = false,
  onAddAccount,
  onRemoveAccount,
  onSave,
  onCancel,
}: {
  entry: GatewayPoolEntry;
  busy: boolean;
  /** 全局 Key 策略是「每次轮换」：跟全局时实际是轮换，否则是依次。 */
  globalRoundRobin: boolean;
  /** Codex 处于直连模式时的提示：告知自动切号 / 轮换仅在聚合模式生效。 */
  directModeNotice?: string;
  /** 正在登录要加进来的账号。 */
  loggingIn?: boolean;
  /** 再登录一个账号加进这一家；Key 供应商不给。 */
  onAddAccount?: () => void;
  /** 移除一个账号（只剩一个时不显示）。 */
  onRemoveAccount?: (item: CredentialView) => void;
  onSave: (changes: CredentialChanges) => void;
  onCancel: () => void;
}) {
  const credentials: CredentialView[] = entry.credentials ?? [];
  const accounts = Boolean(entry.account);
  const several = credentials.length > 1;
  const initialRotation: RotationChoice = entry.rotationSet && entry.rotation ? entry.rotation : FOLLOW_GLOBAL;
  const [drafts, setDrafts] = useState<Record<string, Draft>>({});
  const [expanded, setExpanded] = useState<string | null>(null);
  const [allocation, setAllocation] = useState<{ version: string; rotation?: RotationChoice; order?: string[] }>();
  // 分配方式和顺序属于整张列表。增删、晋升、外部改序后只保留未变账号自己的草稿。
  const version = JSON.stringify([initialRotation, credentials.map(draftKey)]);
  const current = allocation?.version === version ? allocation : undefined;
  const rotation = current?.rotation ?? initialRotation;
  const byVersion = new Map(credentials.map((item) => [draftKey(item), item]));
  const ordered = current?.order?.map((key) => byVersion.get(key)!) ?? credentials;
  const orderChanged = ordered.some((item, index) => item.id !== credentials[index].id);
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 4 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );
  const finishDrag = (event: DragEndEvent) => {
    const ids = ordered.map((item) => item.id);
    const from = ids.indexOf(String(event.active.id));
    const to = event.over ? ids.indexOf(String(event.over.id)) : -1;
    if (from >= 0 && to >= 0 && from !== to) {
      setAllocation({ ...current, version, order: arrayMove(ordered.map(draftKey), from, to) });
    }
  };
  const globalRotation: CredentialRotation = globalRoundRobin ? "rotate" : "inOrder";
  const weighted = (rotation === FOLLOW_GLOBAL ? globalRotation : rotation) === "weighted";
  const parsed = ordered.map((item) => {
    const key = draftKey(item);
    const draft = drafts[key] ?? draftOf(item.settings);
    return { item, key, draft, settings: drafts[key] ? settingsFromDraft(draft) : item.settings };
  });
  const invalidWeight = parsed.some(({ settings }) => Number.isNaN(settings.weight));
  const invalidCap = parsed.some(({ settings }) => Number.isNaN(settings.usedPercentLimit));
  const allDisabled = parsed.length > 0 && parsed.every(({ settings }) => settings.disabled);
  const error = invalidWeight ? t("权重要填 1–1000 的整数，留空当 1")
    : invalidCap ? t("额度上限要填 1–100 的整数，留空表示不限")
    : allDisabled ? t("至少要留一个不停用；整家不用请关掉这家供应商") : "";
  const changed = parsed.filter(({ item, settings }) => !sameSettings(item.settings, settings));
  // 从多个删到一个时，保留账号可能还有未提交的修改，需允许恢复启用或清空草稿。
  const editable = several || parsed.some(({ item, key }) => hasCredentialOverrides(item.settings) || drafts[key]);
  const dirty = rotation !== initialRotation || changed.length > 0 || orderChanged;
  const titleId = useId();
  const { backdropProps, dialogProps, requestClose } = useModalShell<HTMLFormElement>({ onClose: onCancel, dirty, labelledBy: titleId });
  const update = (item: CredentialView, patch: Partial<Draft>) => {
    const key = draftKey(item);
    setDrafts((current) => ({ ...current, [key]: { ...(current[key] ?? draftOf(item.settings)), ...patch } }));
  };
  const choices: Array<{ value: RotationChoice; label: string; hint: string }> = [
    { value: FOLLOW_GLOBAL, label: t("跟随全局"), hint: tf("现在是「{0}」，跟本地服务的 Key 策略走", [t(credentialRotationLabel(globalRotation))]) },
    ...CREDENTIAL_ROTATIONS.map((value) => ({ value, label: t(credentialRotationLabel(value)), hint: t(credentialRotationDescription(value)) })),
  ];

  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <form
        {...dialogProps}
        className="gw-modal pcd-modal"
        onSubmit={(event) => {
          event.preventDefault();
          if (busy || error || !dirty) return;
          onSave({
            expected: credentials.map((item) => item.revision ?? ""),
            rotation: rotation === FOLLOW_GLOBAL ? null : rotation,
            settings: Object.fromEntries(changed.map(({ item, settings }) => [item.id, settings])),
            order: orderChanged ? ordered.map((item) => item.id) : undefined,
          });
        }}
      >
        <header>
          <Avatar baseUrl={entry.baseUrl} name={entry.name} />
          <span className="pcd-title">
            <strong id={titleId}>{accounts ? t("账号与分配") : t("Key 分配")}</strong>
            <small>{maskAccountName(entry.name)}</small>
          </span>
          <button aria-label={t("关闭")} className="gw-icon-button" onClick={() => void requestClose()} type="button"><X className="h-4 w-4" /></button>
        </header>

        <div className="gw-modal-body">
          {directModeNotice ? (
            <div className="pcd-direct-note" role="note">{directModeNotice}</div>
          ) : null}
          {several ? (
            <section className="pcd-section">
              <h4>{t("分配方式")}<small>{t("同一个对话固定用一个，它答不了才换下一个")}</small></h4>
              <div aria-label={t("分配方式")} className="pcd-modes" role="radiogroup">
                {choices.map((choice) => (
                  <button aria-checked={rotation === choice.value} className="tpi-mode" disabled={busy} key={choice.value} onClick={() => setAllocation({ ...current, version, rotation: choice.value })} role="radio" type="button">
                    <strong>{choice.label}</strong>
                    <small>{choice.hint}</small>
                  </button>
                ))}
              </div>
            </section>
          ) : null}

          <section className="pcd-section">
            <h4>
              {accounts ? t("账号") : "Key"}
              <span className="pcd-count">{credentials.length}</span>
              {several ? <small>{t("拖动调先后，排在前面的先用；停用的不再分请求，凭据保留")}</small> : null}
            </h4>
            <div className="pcd-list">
              <DndContext collisionDetection={closestCenter} onDragEnd={finishDrag} onDragStart={() => setExpanded(null)} sensors={sensors}>
              <SortableContext items={ordered.map((item) => item.id)} strategy={verticalListSortingStrategy}>
              {parsed.map(({ item, key, draft, settings }, index) => {
                const name = item.kind === "account" ? maskAccountName(item.label) : item.label;
                const note = item.kind === "key" ? (item.note ?? "").trim() : "";
                const displayName = note || name;
                const open = expanded === key;
                const showWeight = weighted || (!several && (item.settings.weight != null || Boolean(draft.weight)));
                const summary = settingsSummary(settings, showWeight);
                return (
                  <SortableRow draggable={several && !busy} id={item.id} key={key} label={displayName} off={draft.disabled} open={open}>
                    {(handle) => (<>
                    <div className="pcd-row-main">
                      {handle}
                      <span className="pcd-index">{index + 1}</span>
                      <span className="pcd-copy">
                        <span className="pcd-name">
                          {item.kind === "key" ? (
                            note ? <><strong>{note}</strong><code>{name}</code></> : <code>{name}</code>
                          ) : <strong>{name}</strong>}
                          {item.plan ? <em className="gw-import-badge">{item.plan}</em> : null}
                          {draft.disabled ? <em className="gw-import-badge">{t("已停用")}</em> : null}
                        </span>
                        {item.quota?.windows.length ? <QuotaWindows compact quota={item.quota} /> : null}
                        {summary ? <small className="pcd-summary">{summary}</small> : null}
                      </span>
                      {several || item.settings.disabled || draft.disabled ? (
                        <Switch disabled={busy} label={tf("使用 {0}", [displayName])} on={!draft.disabled} onToggle={() => update(item, { disabled: !draft.disabled })} />
                      ) : null}
                      {editable ? (
                        <button
                          aria-expanded={open}
                          aria-label={tf("{0} 的设置", [displayName])}
                          className="gw-icon-button pcd-expand"
                          onClick={() => setExpanded(open ? null : key)}
                          title={t("权重、只给哪些模型、额度上限")}
                          type="button"
                        >
                          <ChevronDown className="h-4 w-4" />
                        </button>
                      ) : null}
                    </div>
                    {open ? (
                      <div className="pcd-settings">
                        {showWeight ? (
                          <label className="pcd-field pcd-field-narrow">
                            <span>{t("权重")}</span>
                            <Input disabled={busy} inputMode="numeric" onChange={(event) => update(item, { weight: event.currentTarget.value })} placeholder="1" value={draft.weight} />
                          </label>
                        ) : null}
                        <label className="pcd-field">
                          <span>{t("只给这些模型")}</span>
                          <Input disabled={busy} onChange={(event) => update(item, { models: event.currentTarget.value })} placeholder={t("全部模型")} value={draft.models} />
                        </label>
                        {item.kind === "account" || item.settings.usedPercentLimit != null ? (
                          <label className="pcd-field pcd-field-narrow">
                            <span>{t("额度用到 %")}</span>
                            <Input disabled={busy} inputMode="numeric" onChange={(event) => update(item, { cap: event.currentTarget.value })} placeholder={t("不限")} value={draft.cap} />
                          </label>
                        ) : null}
                        {several && onRemoveAccount && item.kind === "account" ? (
                          <button className="gw-text-button pcd-remove" disabled={busy} onClick={() => onRemoveAccount(item)} type="button">
                            <Trash2 className="h-3.5 w-3.5" />{t("移除这个账号")}
                          </button>
                        ) : null}
                      </div>
                    ) : null}
                    </>)}
                  </SortableRow>
                );
              })}
              </SortableContext>
              </DndContext>
              {onAddAccount ? (
                <button className="pcd-add" disabled={busy || loggingIn} onClick={onAddAccount} type="button">
                  <Plus className="h-4 w-4" />
                  <span>
                    <strong>{loggingIn ? t("登录中…") : t("添加账号")}</strong>
                    <small>{directModeNotice
                      ? t("再登录一个账号加进这一家；切换到聚合模式后可自动轮换额度")
                      : t("再登录一个账号加进这一家，轮着用各个账号的额度")}</small>
                  </span>
                </button>
              ) : null}
            </div>
          </section>
        </div>

        <footer className="gw-import-foot">
          <span className={error ? "pcd-error" : "pcd-hint"}>
            {error || (expanded && byVersion.has(expanded) ? t("模型用逗号分开，留空表示都能用") : "")}
          </span>
          {editable ? (
            <button className="cx-primary" disabled={busy || Boolean(error) || !dirty} type="submit">{busy ? t("保存中") : t("保存")}</button>
          ) : (
            <button className="cx-primary" onClick={() => void requestClose()} type="button">{t("完成")}</button>
          )}
        </footer>
      </form>
    </div>,
    document.body,
  );
}
