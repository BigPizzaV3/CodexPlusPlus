/**
 * 动态路由设置面板：确定性规则路由（按顺序优先匹配）+ 可选轻量模型意图分类 + 规则试跑器。
 * 后端单入口：`dynamic_route_request`（action: `"load"` / `"save"` / `"dryRun"`）。
 */
import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import {
  ArrowRight,
  Brain,
  ChevronDown,
  ChevronUp,
  Image as ImageIcon,
  Layers,
  Loader2,
  Pencil,
  Play,
  Plus,
  Route,
  Save,
  Sparkles,
  Trash2,
  X,
  Zap,
} from "lucide-react";
import { Input } from "@/components/ui/input";
import { appConfirm } from "./app-dialog";
import { AppSelect, type AppSelectOption } from "./AppSelect";
import { CxBadge, CxCard, CxEmpty, CxLoading, CxRow, CxSection } from "./cx-layout";
import { Switch, type Status } from "./gateway-ui";
import { t, tf } from "./i18n";
import { useModalShell } from "./use-modal-shell";
import "./DynamicRoutingPanel.css";

/* —————————————— 导出类型（与 Rust dynamic_route.rs serde 严格对齐） —————————————— */

export type DynamicRouteCondition =
  | { type: "contextTokensOver"; minTokens: number }
  | { type: "thinkingEnabled" }
  | { type: "hasTools"; minTools?: number | null }
  | { type: "hasImages" }
  | { type: "backgroundTask" }
  | { type: "keywordMatch"; keywords: string[]; caseSensitive: boolean };

export type DynamicRouteRule = {
  id: string;
  name: string;
  enabled: boolean;
  agents: string[];
  sourceModels: string[];
  condition: DynamicRouteCondition;
  targetModel: string;
};

export type IntentRouteEntry = {
  intent: string;
  description: string;
  targetModel: string;
};

export type IntentRouterConfig = {
  enabled: boolean;
  classifierModel: string;
  timeoutMs: number;
  maxPromptChars: number;
  agents: string[];
  routes: IntentRouteEntry[];
};

export type DynamicRoutingSettings = {
  enabled: boolean;
  rules: DynamicRouteRule[];
  intent: IntentRouterConfig;
};

export type DynamicRouteMatch = {
  targetModel: string;
  reason: string;
  ruleId?: string | null;
  ruleName: string;
  viaIntent: boolean;
};

export type RequestSignals = {
  estimatedTokens: number;
  thinkingEnabled: boolean;
  toolCount: number;
  hasImages: boolean;
  isBackground: boolean;
  lastUserText: string;
};

export type DynamicRoutingPanelProps = {
  availableModels: Array<{ value: string; label: string }>;
  groupsForAgents?: (scope: string[]) => Array<{ value: string; label: string }>;
  agents: Array<{ id: string; label: string }>;
  notify?: (title: string, message: string, status?: Status) => void | Promise<void>;
  onSaved?: () => void;
};

type LoadResponse = {
  status: string;
  dynamicRouting: DynamicRoutingSettings;
};

type DryRunResponse = {
  status: string;
  matched: DynamicRouteMatch | null;
  signals: RequestSignals;
};

type ConditionKind = DynamicRouteCondition["type"];

const DEFAULT_INTENT_TIMEOUT_MS = 2500;
const MIN_INTENT_TIMEOUT_MS = 500;
const MAX_INTENT_TIMEOUT_MS = 15000;
const DEFAULT_INTENT_MAX_PROMPT_CHARS = 1500;
const MIN_INTENT_MAX_PROMPT_CHARS = 200;
const MAX_INTENT_MAX_PROMPT_CHARS = 8000;

const CUSTOM_MODEL_SENTINEL = "__dr_custom_model__";

const EMPTY_SETTINGS: DynamicRoutingSettings = {
  enabled: false,
  rules: [],
  intent: {
    enabled: false,
    classifierModel: "",
    timeoutMs: DEFAULT_INTENT_TIMEOUT_MS,
    maxPromptChars: DEFAULT_INTENT_MAX_PROMPT_CHARS,
    agents: [],
    routes: [],
  },
};

type PresetTemplate = {
  key: string;
  label: string;
  ruleName: string;
  condition: DynamicRouteCondition;
  hint: string;
};

const PRESET_TEMPLATES: PresetTemplate[] = [
  {
    key: "long-context",
    label: "长上下文切大窗口",
    ruleName: "长上下文切大窗口",
    condition: { type: "contextTokensOver", minTokens: 80_000 },
    hint: "估算上下文超过 80,000 tokens 时改派到大窗口模型",
  },
  {
    key: "thinking",
    label: "思考模式切推理模型",
    ruleName: "思考模式切推理模型",
    condition: { type: "thinkingEnabled" },
    hint: "请求显式开启思考 / 推理时改派到强推理模型",
  },
  {
    key: "background",
    label: "后台/摘要任务切轻量模型",
    ruleName: "后台/摘要任务切轻量模型",
    condition: { type: "backgroundTask" },
    hint: "标题生成、压缩、审批等后台任务改派到轻量便宜模型",
  },
  {
    key: "images",
    label: "含图请求切视觉模型",
    ruleName: "含图请求切视觉模型",
    condition: { type: "hasImages" },
    hint: "上下文携带图片时自动改派到支持视觉输入的模型",
  },
];

function presetIcon(key: string) {
  switch (key) {
    case "long-context":
      return <Layers aria-hidden="true" className="h-3.5 w-3.5" />;
    case "thinking":
      return <Brain aria-hidden="true" className="h-3.5 w-3.5" />;
    case "background":
      return <Zap aria-hidden="true" className="h-3.5 w-3.5" />;
    case "images":
      return <ImageIcon aria-hidden="true" className="h-3.5 w-3.5" />;
    default:
      return <Route aria-hidden="true" className="h-3.5 w-3.5" />;
  }
}

/** 将规则条件格式化为易读的中文摘要，供规则卡片徽章展示。 */
function formatConditionSummary(condition: DynamicRouteCondition): { label: string; title?: string } {
  switch (condition.type) {
    case "contextTokensOver":
      return {
        label: tf("上下文 > {0} tokens", [condition.minTokens.toLocaleString("en-US")]),
      };
    case "thinkingEnabled":
      return { label: t("已开启思考") };
    case "hasTools": {
      const min = Math.max(1, condition.minTools ?? 1);
      return { label: tf("工具数 ≥ {0}", [min]) };
    }
    case "hasImages":
      return { label: t("包含图片") };
    case "backgroundTask":
      return { label: t("后台/摘要任务") };
    case "keywordMatch": {
      const cleaned = condition.keywords.map((kw) => kw.trim()).filter(Boolean);
      const preview = cleaned.slice(0, 3).join(", ");
      const suffix = cleaned.length > 3 ? tf(" 等 {0} 个", [cleaned.length]) : "";
      return {
        label: preview ? tf("包含关键词: {0}", [`${preview}${suffix}`]) : t("包含关键词（未填写）"),
        title: cleaned.length ? `${cleaned.join(", ")}${condition.caseSensitive ? ` (${t("区分大小写")})` : ""}` : undefined,
      };
    }
  }
}

function defaultConditionFor(kind: ConditionKind): DynamicRouteCondition {
  switch (kind) {
    case "contextTokensOver":
      return { type: "contextTokensOver", minTokens: 80_000 };
    case "thinkingEnabled":
      return { type: "thinkingEnabled" };
    case "hasTools":
      return { type: "hasTools", minTools: 1 };
    case "hasImages":
      return { type: "hasImages" };
    case "backgroundTask":
      return { type: "backgroundTask" };
    case "keywordMatch":
      return { type: "keywordMatch", keywords: [], caseSensitive: false };
  }
}

function parseListInput(raw: string): string[] {
  return raw
    .split(/[\n,，]+/)
    .map((item) => item.trim())
    .filter(Boolean);
}

function clampNumber(value: number, min: number, max: number, fallback: number): number {
  if (!Number.isFinite(value)) return fallback;
  return Math.max(min, Math.min(max, Math.round(value)));
}

function normalizeLoadedSettings(raw: Partial<DynamicRoutingSettings> | null | undefined): DynamicRoutingSettings {
  return {
    enabled: Boolean(raw?.enabled),
    rules: Array.isArray(raw?.rules) ? raw.rules : [],
    intent: {
      enabled: Boolean(raw?.intent?.enabled),
      classifierModel: raw?.intent?.classifierModel ?? "",
      timeoutMs: raw?.intent?.timeoutMs ?? DEFAULT_INTENT_TIMEOUT_MS,
      maxPromptChars: raw?.intent?.maxPromptChars ?? DEFAULT_INTENT_MAX_PROMPT_CHARS,
      agents: Array.isArray(raw?.intent?.agents) ? raw.intent.agents : [],
      routes: Array.isArray(raw?.intent?.routes) ? raw.intent.routes : [],
    },
  };
}

/** 目标模型选择器：支持从网关模型 / 模型组下拉点选，也支持切换自定义输入任意模型名。 */
function ModelTargetPicker({
  value,
  onChange,
  availableModels,
  ariaLabel,
  placeholder,
  disabled = false,
  size = "md",
}: {
  value: string;
  onChange: (next: string) => void;
  availableModels: Array<{ value: string; label: string }>;
  ariaLabel: string;
  placeholder?: string;
  disabled?: boolean;
  size?: "sm" | "md";
}) {
  const knownSet = useMemo(() => new Set(availableModels.map((item) => item.value)), [availableModels]);
  const [customInput, setCustomInput] = useState(false);
  const customMode = customInput || (Boolean(value) && !knownSet.has(value));

  const options = useMemo<AppSelectOption<string>[]>(() => {
    const list: AppSelectOption<string>[] = availableModels.map((item) => ({
      value: item.value,
      label: item.label,
      title: item.value,
    }));
    list.push({
      value: CUSTOM_MODEL_SENTINEL,
      label: t("自定义输入模型名…"),
      hint: t("支持 provider/model、group/<id> 或裸模型名"),
    });
    return list;
  }, [availableModels]);

  if (availableModels.length === 0) {
    return (
      <Input
        aria-label={ariaLabel}
        disabled={disabled}
        onChange={(event) => onChange(event.currentTarget.value)}
        placeholder={placeholder ?? t("例如 provider/model 或 group/fast")}
        value={value}
      />
    );
  }

  const selectValue = customMode ? CUSTOM_MODEL_SENTINEL : value;

  return (
    <div className="dr-model-picker">
      <AppSelect
        ariaLabel={ariaLabel}
        className="dr-model-select"
        disabled={disabled}
        menuWidth={300}
        onChange={(picked) => {
          if (picked === CUSTOM_MODEL_SENTINEL) {
            setCustomInput(true);
          } else {
            setCustomInput(false);
            onChange(picked);
          }
        }}
        options={options}
        placeholder={t("选择目标模型或模型组…")}
        size={size}
        value={selectValue}
      />
      {customMode ? (
        <Input
          aria-label={tf("{0}（自定义）", [ariaLabel])}
          disabled={disabled}
          onChange={(event) => onChange(event.currentTarget.value)}
          placeholder={placeholder ?? t("输入 provider/model、group/<id> 或模型名")}
          value={value}
        />
      ) : null}
    </div>
  );
}

/** 多选 Agent 胶囊条；全不选代表「全部 Agent 生效」。 */
function AgentChips({
  agents,
  selected,
  onChange,
  disabled = false,
}: {
  agents: Array<{ id: string; label: string }>;
  selected: string[];
  onChange: (next: string[]) => void;
  disabled?: boolean;
}) {
  const toggle = (id: string) => {
    if (selected.includes(id)) {
      onChange(selected.filter((item) => item !== id));
    } else {
      onChange([...selected, id]);
    }
  };

  return (
    <div className="dr-agent-chips" role="group">
      <button
        aria-pressed={selected.length === 0}
        className="dr-chip"
        data-active={selected.length === 0 || undefined}
        disabled={disabled}
        onClick={() => onChange([])}
        type="button"
      >
        {t("全部 Agent")}
      </button>
      {agents.map((agent) => {
        const active = selected.includes(agent.id);
        return (
          <button
            aria-pressed={active}
            className="dr-chip"
            data-active={active || undefined}
            disabled={disabled}
            key={agent.id}
            onClick={() => toggle(agent.id)}
            type="button"
          >
            {agent.label}
          </button>
        );
      })}
    </div>
  );
}

/** 新建 / 编辑确定性路由规则弹窗，对齐 GatewayPage 中 GroupEditor 样式与交互规范。 */
function RuleEditorModal({
  rule,
  isNew,
  presetHint,
  availableModels,
  groupsForAgents,
  agents,
  busy,
  onSave,
  onCancel,
}: {
  rule: DynamicRouteRule;
  isNew: boolean;
  presetHint?: string;
  availableModels: Array<{ value: string; label: string }>;
  groupsForAgents: DynamicRoutingPanelProps["groupsForAgents"];
  agents: Array<{ id: string; label: string }>;
  busy: boolean;
  onSave: (next: DynamicRouteRule) => void;
  onCancel: () => void;
}) {
  const [name, setName] = useState(rule.name);
  const [enabled, setEnabled] = useState(rule.enabled);
  const [condition, setCondition] = useState<DynamicRouteCondition>(rule.condition);
  const [keywordsText, setKeywordsText] = useState(
    rule.condition.type === "keywordMatch" ? rule.condition.keywords.join(", ") : "",
  );
  const [targetModel, setTargetModel] = useState(rule.targetModel);
  const [selectedAgents, setSelectedAgents] = useState<string[]>(rule.agents);
  const targets = useMemo(() => [...(groupsForAgents?.(selectedAgents) ?? []), ...availableModels], [groupsForAgents, selectedAgents, availableModels]);
  const [sourceModelsText, setSourceModelsText] = useState(rule.sourceModels.join(", "));

  const normalizedCondition = useMemo<DynamicRouteCondition>(() => {
    if (condition.type === "keywordMatch") {
      return {
        type: "keywordMatch",
        keywords: parseListInput(keywordsText),
        caseSensitive: condition.caseSensitive,
      };
    }
    if (condition.type === "contextTokensOver") {
      return {
        type: "contextTokensOver",
        minTokens: Math.max(1, Math.round(condition.minTokens || 0)),
      };
    }
    if (condition.type === "hasTools") {
      return {
        type: "hasTools",
        minTools: Math.max(1, Math.round(condition.minTools ?? 1)),
      };
    }
    return condition;
  }, [condition, keywordsText]);

  const currentSnapshot = JSON.stringify([
    name,
    enabled,
    normalizedCondition,
    targetModel,
    selectedAgents,
    sourceModelsText,
  ]);
  const [initialSnapshot] = useState(() => currentSnapshot);
  const dirty = currentSnapshot !== initialSnapshot;
  const titleId = useId();
  const { requestClose, backdropProps, dialogProps } = useModalShell<HTMLFormElement>({
    onClose: onCancel,
    dirty,
    labelledBy: titleId,
  });

  const conditionOptions = useMemo<AppSelectOption<ConditionKind>[]>(
    () => [
      { value: "contextTokensOver", label: t("上下文 token 超过阈值"), hint: t("估算上下文长度 ≥ 设定值时命中") },
      { value: "thinkingEnabled", label: t("已开启思考 / 推理"), hint: t("请求带有 reasoning / thinking 参数时命中") },
      { value: "hasTools", label: t("请求携带工具"), hint: t("请求声明的工具数量达到下限时命中") },
      { value: "hasImages", label: t("请求包含图片"), hint: t("消息上下文带有图片输入时命中") },
      { value: "backgroundTask", label: t("后台 / 摘要任务"), hint: t("起名、压缩、审批、单轮摘要或极小输出请求") },
      { value: "keywordMatch", label: t("用户消息包含关键词"), hint: t("最新一条用户消息包含任意关键词时命中") },
    ],
    [],
  );

  const validationError = !name.trim()
    ? t("请填写规则名称")
    : !targetModel.trim()
      ? t("请选择或输入目标模型")
      : normalizedCondition.type === "contextTokensOver" && normalizedCondition.minTokens < 1
        ? t("上下文阈值需要大于 0")
        : normalizedCondition.type === "keywordMatch" && normalizedCondition.keywords.length === 0
          ? t("请至少填写一个关键词")
          : "";
  const visibleError = !isNew || dirty ? validationError : "";

  const switchConditionKind = (kind: ConditionKind) => {
    if (kind === condition.type) return;
    setCondition(defaultConditionFor(kind));
    if (kind === "keywordMatch") setKeywordsText("");
  };

  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <form
        {...dialogProps}
        className="gw-modal dr-rule-modal"
        onSubmit={(event) => {
          event.preventDefault();
          if (validationError || busy) return;
          onSave({
            id: rule.id,
            name: name.trim(),
            enabled,
            agents: selectedAgents,
            sourceModels: parseListInput(sourceModelsText),
            condition: normalizedCondition,
            targetModel: targetModel.trim(),
          });
        }}
      >
        <header>
          <span className="gw-avatar gw-avatar-plus">
            <Route className="h-4 w-4" />
          </span>
          <strong id={titleId}>{isNew ? t("新建动态路由规则") : tf("编辑规则 · {0}", [rule.name || rule.id])}</strong>
          <button aria-label={t("关闭")} className="gw-icon-button" onClick={() => void requestClose()} type="button">
            <X className="h-4 w-4" />
          </button>
        </header>

        <div className="gw-modal-body dr-modal-body">
          {presetHint ? <p className="dr-preset-banner">{t(presetHint)}</p> : null}

          <label className="gw-field">
            <span>{t("规则名称")}</span>
            <Input
              autoFocus
              data-autofocus
              onChange={(event) => setName(event.currentTarget.value)}
              placeholder={t("例如 长上下文切大窗口")}
              value={name}
            />
          </label>

          <div className="gw-field">
            <span>{t("匹配条件")}</span>
            <AppSelect
              ariaLabel={t("匹配条件")}
              menuWidth={320}
              onChange={switchConditionKind}
              options={conditionOptions}
              value={condition.type}
            />
          </div>

          {condition.type === "contextTokensOver" ? (
            <label className="gw-field">
              <span>{t("上下文阈值（tokens）")}</span>
              <div className="dr-inline-number">
                <Input
                  min={1}
                  onChange={(event) => {
                    const parsed = Number(event.currentTarget.value);
                    setCondition({
                      type: "contextTokensOver",
                      minTokens: Number.isFinite(parsed) && parsed >= 0 ? Math.round(parsed) : 0,
                    });
                  }}
                  step={1000}
                  type="number"
                  value={String(condition.minTokens)}
                />
                <div className="dr-quick-nums">
                  {[32_000, 80_000, 128_000, 200_000].map((preset) => (
                    <button
                      className="dr-chip"
                      data-active={condition.minTokens === preset || undefined}
                      key={preset}
                      onClick={() => setCondition({ type: "contextTokensOver", minTokens: preset })}
                      type="button"
                    >
                      {`${preset / 1000}k`}
                    </button>
                  ))}
                </div>
              </div>
              <small className="gw-muted">{t("请求估算上下文 token 数达到或超过该值时触发改派。")}</small>
            </label>
          ) : null}

          {condition.type === "hasTools" ? (
            <label className="gw-field">
              <span>{t("最少工具数")}</span>
              <Input
                min={1}
                onChange={(event) => {
                  const parsed = Number(event.currentTarget.value);
                  setCondition({
                    type: "hasTools",
                    minTools: Number.isFinite(parsed) && parsed >= 1 ? Math.round(parsed) : 1,
                  });
                }}
                type="number"
                value={String(condition.minTools ?? 1)}
              />
              <small className="gw-muted">{t("请求声明的工具数量达到下限时命中；tool_choice 为 none 时按 0 计。")}</small>
            </label>
          ) : null}

          {condition.type === "keywordMatch" ? (
            <div className="dr-keyword-fields">
              <label className="gw-field">
                <span>{t("关键词列表")}</span>
                <textarea
                  className="dr-textarea"
                  onChange={(event) => setKeywordsText(event.currentTarget.value)}
                  placeholder={t("用逗号或换行分隔，例如：重构, 架构设计, deep dive")}
                  rows={3}
                  value={keywordsText}
                />
                <small className="gw-muted">{t("最新一条用户消息包含其中任意一个关键词即命中。")}</small>
              </label>
              <div className="dr-inline-switch-row">
                <span>{t("区分大小写")}</span>
                <Switch
                  label={t("区分大小写")}
                  on={condition.caseSensitive}
                  onToggle={() =>
                    setCondition({
                      ...condition,
                      caseSensitive: !condition.caseSensitive,
                    })
                  }
                />
              </div>
            </div>
          ) : null}

          <div className="gw-field">
            <span>{t("目标模型")}</span>
            <ModelTargetPicker
              ariaLabel={t("目标模型")}
              availableModels={targets}
              onChange={setTargetModel}
              placeholder={t("例如 provider/model 或 group/fast")}
              value={targetModel}
            />
            <small className="gw-muted">{t("命中后改派到此模型或模型组；若与来源模型相同会自动跳过以防自环。")}</small>
          </div>

          {agents.length > 0 ? (
            <div className="gw-field">
              <span>{t("生效 Agent（可选）")}</span>
              <AgentChips agents={agents} onChange={setSelectedAgents} selected={selectedAgents} />
            </div>
          ) : null}

          <label className="gw-field">
            <span>{t("来源模型过滤（可选）")}</span>
            <Input
              onChange={(event) => setSourceModelsText(event.currentTarget.value)}
              placeholder={t("例如 claude-*, gpt-5*（留空表示任意模型）")}
              value={sourceModelsText}
            />
            <small className="gw-muted">{t("支持 * 通配符，多个模式用逗号分隔；仅来源模型匹配时本规则才生效。")}</small>
          </label>

          <div className="dr-inline-switch-row">
            <span>{t("启用此规则")}</span>
            <Switch label={t("启用此规则")} on={enabled} onToggle={() => setEnabled((prev) => !prev)} />
          </div>

          {visibleError ? <p className="gw-inline-error dr-form-error">{visibleError}</p> : null}
        </div>

        <footer>
          <span className="dr-footer-spacer" />
          <button className="cx-secondary" disabled={busy} onClick={() => void requestClose()} type="button">
            {t("取消")}
          </button>
          <button className="cx-primary" disabled={Boolean(validationError) || busy} type="submit">
            {busy ? <Loader2 aria-hidden="true" className="h-3.5 w-3.5 animate-spin" /> : null}
            {isNew ? t("添加规则") : t("保存修改")}
          </button>
        </footer>
      </form>
    </div>,
    document.body,
  );
}

/* —————————————— 主面板组件 —————————————— */

export function DynamicRoutingPanel({ availableModels, groupsForAgents, agents, notify, onSaved }: DynamicRoutingPanelProps) {
  const [settings, setSettings] = useState<DynamicRoutingSettings | null>(null);
  const [intentDraft, setIntentDraft] = useState<IntentRouterConfig>(EMPTY_SETTINGS.intent);
  const [busy, setBusy] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);

  // 规则弹窗状态：null 表示关闭
  const [editorState, setEditorState] = useState<{
    rule: DynamicRouteRule;
    isNew: boolean;
    presetHint?: string;
  } | null>(null);

  const dryRunPanel = useRef<HTMLDetailsElement>(null);
  const showDryRun = () => {
    const panel = dryRunPanel.current;
    if (!panel) return;
    panel.open = true;
    panel.scrollIntoView({ block: "nearest" });
    panel.querySelector("textarea")?.focus({ preventScroll: true });
  };
  // 规则试跑器表单状态
  const [dryPrompt, setDryPrompt] = useState("");
  const [dryAgent, setDryAgent] = useState("");
  const [drySourceModel, setDrySourceModel] = useState("");
  const [dryTokens, setDryTokens] = useState("0");
  const [dryToolCount, setDryToolCount] = useState("0");
  const [dryThinking, setDryThinking] = useState(false);
  const [dryImages, setDryImages] = useState(false);
  const [dryBackground, setDryBackground] = useState(false);
  // 结果只对应发起时的输入和规则，编辑期间晚到的旧结果不再展示。
  const dryInputs = useMemo(() => ({ settings, dryAgent, drySourceModel, dryPrompt, dryTokens, dryThinking, dryToolCount, dryImages, dryBackground }),
    [settings, dryAgent, drySourceModel, dryPrompt, dryTokens, dryThinking, dryToolCount, dryImages, dryBackground]);
  const [lastDryRun, setLastDryRun] = useState<{ inputs: typeof dryInputs; response: DryRunResponse } | null>(null);
  const dryResult = lastDryRun?.inputs === dryInputs ? lastDryRun.response : null;

  const modelLabelMap = useMemo(() => {
    const map = new Map<string, string>();
    for (const item of availableModels) map.set(item.value, item.label);
    return map;
  }, [availableModels]);
  const targetLabelFor = (model: string, scope: string[]) =>
    modelLabelMap.get(model) ?? groupsForAgents?.(scope).find(option => option.value === model)?.label ?? model;
  const intentTargets = useMemo(() => [...(groupsForAgents?.(intentDraft.agents) ?? []), ...availableModels], [groupsForAgents, intentDraft.agents, availableModels]);

  const agentLabelMap = useMemo(() => {
    const map = new Map<string, string>();
    for (const item of agents) map.set(item.id, item.label);
    return map;
  }, [agents]);

  const load = useCallback(async () => {
    setBusy("load");
    setLoadError(null);
    try {
      const response = await invoke<LoadResponse>("dynamic_route_request", { action: "load" });
      const normalized = normalizeLoadedSettings(response?.dynamicRouting);
      setSettings(normalized);
      setIntentDraft(normalized.intent);
    } catch (error) {
      setLoadError(String(error));
    } finally {
      setBusy(null);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const persist = useCallback(
    async (next: DynamicRoutingSettings, key: string, successTitle?: string, submittedIntent?: IntentRouterConfig) => {
      setBusy(key);
      try {
        const response = await invoke<LoadResponse>("dynamic_route_request", {
          action: "save",
          payload: { dynamicRouting: next },
        });
        const saved = normalizeLoadedSettings(response?.dynamicRouting ?? next);
        setSettings(saved);
        // 规则和主开关只提交已保存的意图配置。意图提交期间的后续编辑也应保留。
        if (submittedIntent) {
          setIntentDraft((current) => current === submittedIntent ? saved.intent : current);
        }
        onSaved?.();
        if (successTitle) await notify?.(successTitle, t("动态路由配置已保存"), "ok");
        return true;
      } catch (error) {
        await notify?.(t("保存动态路由失败"), String(error), "failed");
        return false;
      } finally {
        setBusy(null);
      }
    },
    [notify, onSaved],
  );

  const currentSettings = settings ?? EMPTY_SETTINGS;
  const intentDirty = useMemo(
    () => settings !== null && JSON.stringify(intentDraft) !== JSON.stringify(settings.intent),
    [intentDraft, settings],
  );

  const toggleMaster = () => {
    if (!settings || busy !== null) return;
    void persist({ ...settings, enabled: !settings.enabled }, "master");
  };

  const openNewRule = (preset?: PresetTemplate) => {
    setEditorState({
      isNew: true,
      presetHint: preset?.hint,
      rule: {
        id: "",
        name: preset ? t(preset.ruleName) : "",
        enabled: true,
        agents: [],
        sourceModels: [],
        condition: preset ? preset.condition : { type: "contextTokensOver", minTokens: 80_000 },
        targetModel: "",
      },
    });
  };

  const saveRule = async (draft: DynamicRouteRule) => {
    if (!settings) return;
    const exists = settings.rules.some((item) => item.id === draft.id && draft.id !== "");
    const nextRules = exists
      ? settings.rules.map((item) => (item.id === draft.id ? draft : item))
      : [...settings.rules, draft];
    const ok = await persist({ ...settings, rules: nextRules }, "rule-save", exists ? t("已更新规则") : t("已添加规则"));
    if (ok) setEditorState(null);
  };

  const moveRule = (index: number, delta: number) => {
    if (!settings || busy !== null) return;
    const targetIndex = index + delta;
    if (targetIndex < 0 || targetIndex >= settings.rules.length) return;
    const nextRules = [...settings.rules];
    const [moved] = nextRules.splice(index, 1);
    nextRules.splice(targetIndex, 0, moved);
    void persist({ ...settings, rules: nextRules }, `move:${moved.id}`);
  };

  const toggleRule = (rule: DynamicRouteRule) => {
    if (!settings || busy !== null) return;
    const nextRules = settings.rules.map((item) =>
      item.id === rule.id ? { ...item, enabled: !item.enabled } : item,
    );
    void persist({ ...settings, rules: nextRules }, `toggle:${rule.id}`);
  };

  const deleteRule = async (rule: DynamicRouteRule) => {
    if (!settings || busy !== null) return;
    const ok = await appConfirm(tf("删除规则「{0}」？", [rule.name || rule.id]), {
      title: t("删除动态路由规则"),
      confirmText: t("删除"),
      danger: true,
    });
    if (!ok) return;
    const nextRules = settings.rules.filter((item) => item.id !== rule.id);
    await persist({ ...settings, rules: nextRules }, `delete:${rule.id}`, t("已删除规则"));
  };

  const toggleIntentEnabled = () => {
    if (!settings || busy !== null) return;
    const nextIntent: IntentRouterConfig = {
      ...intentDraft,
      enabled: !intentDraft.enabled,
      timeoutMs: clampNumber(intentDraft.timeoutMs, MIN_INTENT_TIMEOUT_MS, MAX_INTENT_TIMEOUT_MS, DEFAULT_INTENT_TIMEOUT_MS),
      maxPromptChars: clampNumber(
        intentDraft.maxPromptChars,
        MIN_INTENT_MAX_PROMPT_CHARS,
        MAX_INTENT_MAX_PROMPT_CHARS,
        DEFAULT_INTENT_MAX_PROMPT_CHARS,
      ),
    };
    setIntentDraft(nextIntent);
    void persist({ ...settings, intent: nextIntent }, "intent-toggle", undefined, nextIntent);
  };

  const saveIntentConfig = () => {
    if (!settings || busy !== null) return;
    const cleaned: IntentRouterConfig = {
      ...intentDraft,
      classifierModel: intentDraft.classifierModel.trim(),
      timeoutMs: clampNumber(intentDraft.timeoutMs, MIN_INTENT_TIMEOUT_MS, MAX_INTENT_TIMEOUT_MS, DEFAULT_INTENT_TIMEOUT_MS),
      maxPromptChars: clampNumber(
        intentDraft.maxPromptChars,
        MIN_INTENT_MAX_PROMPT_CHARS,
        MAX_INTENT_MAX_PROMPT_CHARS,
        DEFAULT_INTENT_MAX_PROMPT_CHARS,
      ),
      routes: intentDraft.routes
        .map((entry) => ({
          intent: entry.intent.trim(),
          description: entry.description.trim(),
          targetModel: entry.targetModel.trim(),
        }))
        .filter((entry) => entry.intent || entry.description || entry.targetModel),
    };
    void persist({ ...settings, intent: cleaned }, "intent-save", t("已保存意图分类配置"), intentDraft);
  };

  const addIntentRoute = () => {
    setIntentDraft((prev) => ({
      ...prev,
      routes: [...prev.routes, { intent: "", description: "", targetModel: "" }],
    }));
  };

  const updateIntentRoute = (index: number, patch: Partial<IntentRouteEntry>) => {
    setIntentDraft((prev) => ({
      ...prev,
      routes: prev.routes.map((entry, idx) => (idx === index ? { ...entry, ...patch } : entry)),
    }));
  };

  const removeIntentRoute = (index: number) => {
    setIntentDraft((prev) => ({
      ...prev,
      routes: prev.routes.filter((_, idx) => idx !== index),
    }));
  };

  const runDryRun = async () => {
    setLastDryRun(null);
    setBusy("dryRun");
    try {
      const response = await invoke<DryRunResponse>("dynamic_route_request", {
        action: "dryRun",
        payload: {
          dynamicRouting: currentSettings,
          agent: dryAgent,
          sourceModel: drySourceModel.trim(),
          prompt: dryPrompt,
          estimatedTokens: Math.max(0, Math.round(Number(dryTokens) || 0)),
          thinkingEnabled: dryThinking,
          toolCount: Math.max(0, Math.round(Number(dryToolCount) || 0)),
          hasImages: dryImages,
          isBackground: dryBackground,
        },
      });
      setLastDryRun({ inputs: dryInputs, response });
    } catch (error) {
      await notify?.(t("规则试跑失败"), String(error), "failed");
    } finally {
      setBusy(null);
    }
  };

  const dryAgentOptions = useMemo<AppSelectOption<string>[]>(
    () => [{ value: "", label: t("任意 / 未指定") }, ...agents.map((item) => ({ value: item.id, label: item.label }))],
    [agents],
  );

  if (settings === null && !loadError) {
    return (
      <CxSection title={t("动态路由")}>
        <CxCard>
          <CxLoading rows={2} />
        </CxCard>
      </CxSection>
    );
  }

  if (loadError && settings === null) {
    return (
      <CxSection title={t("动态路由")}>
        <CxCard>
          <CxEmpty detail={loadError} title={t("读取动态路由配置失败")}>
            <button className="cx-secondary" onClick={() => void load()} type="button">
              {t("重试")}
            </button>
          </CxEmpty>
        </CxCard>
      </CxSection>
    );
  }

  return (
    <div className="dr-panel">
      {/* 1. 总开关 + 快捷模板条 */}
      <CxSection title={t("动态路由")}>
        <CxCard>
          <CxRow
            detail={t("按规则优先匹配，命中时自动将请求改派到目标模型或模型组；未命中则沿用默认路由")}
            icon={<Route aria-hidden="true" className="h-4 w-4" />}
            title={t("启用动态路由")}
          >
            <Switch
              label={t("启用动态路由")}
              on={currentSettings.enabled}
              onToggle={toggleMaster}
              pending={busy === "master"}
            />
          </CxRow>

          <div className="dr-presets-bar">
            <span className="dr-presets-label">{t("快捷模板")}</span>
            <div className="dr-presets-list">
              {PRESET_TEMPLATES.map((preset) => (
                <button
                  className="dr-preset-btn"
                  disabled={busy !== null}
                  key={preset.key}
                  onClick={() => openNewRule(preset)}
                  title={t(preset.hint)}
                  type="button"
                >
                  {presetIcon(preset.key)}
                  <span>{t(preset.label)}</span>
                </button>
              ))}
            </div>
          </div>
        </CxCard>
      </CxSection>

      {/* 2. 确定性规则列表 */}
      <CxSection
        aside={
          <>
            <button type="button" className="cx-secondary" onClick={showDryRun}>
              <Play aria-hidden="true" />{t("试跑规则")}
            </button>
            <button
              className="cx-primary"
              disabled={busy !== null}
              onClick={() => openNewRule()}
              type="button"
            >
              <Plus aria-hidden="true" />
              {t("新建规则")}
            </button>
          </>
        }
        count={currentSettings.rules.length}
        title={t("确定性规则")}
      >
        <CxCard>
          {currentSettings.rules.length === 0 ? (
            <CxEmpty
              detail={t("按列表从上到下优先匹配第一条命中的规则；点击上方快捷模板或「新建规则」开始配置。")}
              title={t("还没有确定性路由规则")}
            >
              <button className="cx-secondary" disabled={busy !== null} onClick={() => openNewRule()} type="button">
                <Plus aria-hidden="true" />
                {t("新建规则")}
              </button>
            </CxEmpty>
          ) : (
            currentSettings.rules.map((rule, index) => {
              const summary = formatConditionSummary(rule.condition);
              const targetLabel = targetLabelFor(rule.targetModel, rule.agents);
              const agentScopeText =
                rule.agents.length === 0
                  ? t("全部 Agent")
                  : rule.agents.map((id) => agentLabelMap.get(id) ?? id).join(" · ");

              return (
                <CxRow
                  badges={
                    <>
                      <CxBadge title={summary.title} tone="neutral">
                        {summary.label}
                      </CxBadge>
                      <span className="dr-target-pill" title={rule.targetModel}>
                        <ArrowRight aria-hidden="true" className="h-3 w-3" />
                        <span>{targetLabel || t("未设置目标")}</span>
                      </span>
                      <CxBadge tone={rule.agents.length === 0 ? "neutral" : "ok"}>{agentScopeText}</CxBadge>
                    </>
                  }
                  className="dr-rule-row"
                  detail={
                    rule.sourceModels.length > 0
                      ? tf("仅来源模型匹配：{0}", [rule.sourceModels.join(", ")])
                      : undefined
                  }
                  icon={<span className="dr-rule-index">{index + 1}</span>}
                  key={rule.id || `rule-${index}`}
                  muted={!rule.enabled || !currentSettings.enabled}
                  title={rule.name || t("未命名规则")}
                >
                  <div className="dr-rule-actions">
                    <button
                      aria-label={t("上移")}
                      className="gw-icon-button"
                      disabled={index === 0 || busy !== null}
                      onClick={() => moveRule(index, -1)}
                      title={t("上移优先级")}
                      type="button"
                    >
                      <ChevronUp className="h-4 w-4" />
                    </button>
                    <button
                      aria-label={t("下移")}
                      className="gw-icon-button"
                      disabled={index === currentSettings.rules.length - 1 || busy !== null}
                      onClick={() => moveRule(index, 1)}
                      title={t("下移优先级")}
                      type="button"
                    >
                      <ChevronDown className="h-4 w-4" />
                    </button>
                    <button
                      aria-label={t("编辑规则")}
                      className="gw-icon-button"
                      disabled={busy !== null}
                      onClick={() => setEditorState({ rule, isNew: false })}
                      title={t("编辑规则")}
                      type="button"
                    >
                      <Pencil className="h-3.5 w-3.5" />
                    </button>
                    <button
                      aria-label={t("删除规则")}
                      className="gw-icon-button dr-delete-btn"
                      disabled={busy !== null}
                      onClick={() => void deleteRule(rule)}
                      title={t("删除规则")}
                      type="button"
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                    </button>
                    <Switch
                      label={tf("启用规则 {0}", [rule.name || rule.id])}
                      on={rule.enabled}
                      onToggle={() => toggleRule(rule)}
                      pending={busy === `toggle:${rule.id}`}
                    />
                  </div>
                </CxRow>
              );
            })
          )}
        </CxCard>
      </CxSection>

      {/* 3. 规则试跑器（折叠区） */}
      <CxSection>
        <CxCard>
          <details ref={dryRunPanel} className="cx-set-disclosure cx-set-disclosure-first dr-dry-run">
            <summary>
              <span>{t("规则试跑器")}</span>
              <span className="cx-set-summary-hint">{t("只验证确定性规则，不含意图分类，不发送请求")}</span>
            </summary>

            <div className="cx-set-block dr-dry-run-body">
              <label className="dr-field">
                <span>{t("模拟用户消息")}</span>
                <textarea
                  className="dr-textarea"
                  onChange={(event) => setDryPrompt(event.currentTarget.value)}
                  placeholder={t("输入测试提示词（用于验证关键词匹配等条件）")}
                  rows={3}
                  value={dryPrompt}
                />
              </label>

              <div className="dr-dry-grid">
                <div className="dr-field">
                  <span>{t("模拟 Agent")}</span>
                  <AppSelect
                    ariaLabel={t("模拟 Agent")}
                    onChange={setDryAgent}
                    options={dryAgentOptions}
                    size="sm"
                    value={dryAgent}
                  />
                </div>
                <label className="dr-field">
                  <span>{t("来源模型")}</span>
                  <Input
                    onChange={(event) => setDrySourceModel(event.currentTarget.value)}
                    placeholder={t("例如 claude-sonnet-4-5")}
                    value={drySourceModel}
                  />
                </label>
                <label className="dr-field">
                  <span>{t("估算上下文 tokens")}</span>
                  <Input
                    min={0}
                    onChange={(event) => setDryTokens(event.currentTarget.value)}
                    step={1000}
                    type="number"
                    value={dryTokens}
                  />
                </label>
                <label className="dr-field">
                  <span>{t("携带工具数")}</span>
                  <Input
                    min={0}
                    onChange={(event) => setDryToolCount(event.currentTarget.value)}
                    type="number"
                    value={dryToolCount}
                  />
                </label>
              </div>

              <div className="dr-dry-toggles">
                <label className="dr-toggle-pill">
                  <span>{t("已开启思考")}</span>
                  <Switch label={t("已开启思考")} on={dryThinking} onToggle={() => setDryThinking((prev) => !prev)} />
                </label>
                <label className="dr-toggle-pill">
                  <span>{t("包含图片")}</span>
                  <Switch label={t("包含图片")} on={dryImages} onToggle={() => setDryImages((prev) => !prev)} />
                </label>
                <label className="dr-toggle-pill">
                  <span>{t("后台 / 摘要任务")}</span>
                  <Switch
                    label={t("后台 / 摘要任务")}
                    on={dryBackground}
                    onToggle={() => setDryBackground((prev) => !prev)}
                  />
                </label>
                <button
                  className="cx-primary dr-dry-run-btn"
                  disabled={busy !== null}
                  onClick={() => void runDryRun()}
                  type="button"
                >
                  {busy === "dryRun" ? (
                    <Loader2 aria-hidden="true" className="h-3.5 w-3.5 animate-spin" />
                  ) : (
                    <Play aria-hidden="true" className="h-3.5 w-3.5" />
                  )}
                  {t("试跑匹配")}
                </button>
              </div>

              {dryResult ? (
                <div className="dr-dry-result" data-matched={Boolean(dryResult.matched) || undefined}>
                  {dryResult.matched ? (
                    <>
                      <div className="dr-dry-result-head">
                        <CxBadge tone="ok">{t("命中规则")}</CxBadge>
                        <strong>{dryResult.matched.ruleName || dryResult.matched.ruleId}</strong>
                        <span className="dr-target-pill">
                          <ArrowRight aria-hidden="true" className="h-3 w-3" />
                          <span>{targetLabelFor(dryResult.matched.targetModel, dryAgent ? [dryAgent] : [])}</span>
                        </span>
                      </div>
                      <small className="gw-muted">{tf("路由原因：{0}", [dryResult.matched.reason])}</small>
                    </>
                  ) : (
                    <>
                      <div className="dr-dry-result-head">
                        <CxBadge tone="neutral">{t("未命中")}</CxBadge>
                        <strong>{t("未命中确定性规则，实际请求仍可能走意图分类")}</strong>
                      </div>
                      {!currentSettings.enabled ? (
                        <small className="dr-dry-warn">{t("提示：动态路由总开关当前未开启，开启后规则才会参与匹配。")}</small>
                      ) : null}
                    </>
                  )}
                </div>
              ) : null}
            </div>
          </details>
        </CxCard>
      </CxSection>

      {/* 4. 意图分类路由（可选） */}
      <CxSection title={t("意图分类路由（可选）")}>
        <CxCard>
          <CxRow
            detail={t("仅当上面确定性规则均未命中时，用轻量模型快速判定本轮意图并分流；超时或失败自动无感回退原模型")}
            icon={<Sparkles aria-hidden="true" className="h-4 w-4" />}
            title={t("轻量模型意图分类")}
          >
            <Switch
              label={t("轻量模型意图分类")}
              on={intentDraft.enabled}
              onToggle={toggleIntentEnabled}
              pending={busy === "intent-toggle"}
            />
          </CxRow>

          <div className="dr-intent-body" data-muted={!intentDraft.enabled || undefined}>
            <div className="dr-intent-grid">
              <div className="dr-field">
                <span>{t("分类器模型")}</span>
                <ModelTargetPicker
                  ariaLabel={t("分类器模型")}
                  availableModels={intentTargets}
                  disabled={busy !== null}
                  onChange={(classifierModel) => setIntentDraft((prev) => ({ ...prev, classifierModel }))}
                  placeholder={t("推荐使用低延迟轻量模型")}
                  size="sm"
                  value={intentDraft.classifierModel}
                />
              </div>

              <label className="dr-field">
                <span>{t("超时上限（ms）")}</span>
                <Input
                  disabled={busy !== null}
                  max={MAX_INTENT_TIMEOUT_MS}
                  min={MIN_INTENT_TIMEOUT_MS}
                  onChange={(event) => {
                    const parsed = Number(event.currentTarget.value);
                    setIntentDraft((prev) => ({
                      ...prev,
                      timeoutMs: Number.isFinite(parsed) ? parsed : DEFAULT_INTENT_TIMEOUT_MS,
                    }));
                  }}
                  step={100}
                  type="number"
                  value={String(intentDraft.timeoutMs)}
                />
              </label>

              <label className="dr-field">
                <span>{t("最大提示词字符数")}</span>
                <Input
                  disabled={busy !== null}
                  max={MAX_INTENT_MAX_PROMPT_CHARS}
                  min={MIN_INTENT_MAX_PROMPT_CHARS}
                  onChange={(event) => {
                    const parsed = Number(event.currentTarget.value);
                    setIntentDraft((prev) => ({
                      ...prev,
                      maxPromptChars: Number.isFinite(parsed) ? parsed : DEFAULT_INTENT_MAX_PROMPT_CHARS,
                    }));
                  }}
                  step={100}
                  type="number"
                  value={String(intentDraft.maxPromptChars)}
                />
              </label>
            </div>

            {agents.length > 0 ? (
              <div className="dr-field">
                <span>{t("生效 Agent（可选）")}</span>
                <AgentChips
                  agents={agents}
                  disabled={busy !== null}
                  onChange={(nextAgents) => setIntentDraft((prev) => ({ ...prev, agents: nextAgents }))}
                  selected={intentDraft.agents}
                />
              </div>
            ) : null}

            <div className="dr-intent-routes">
              <div className="dr-intent-routes-head">
                <span>{t("意图路由表")}</span>
                <button
                  className="cx-secondary"
                  disabled={busy !== null}
                  onClick={addIntentRoute}
                  type="button"
                >
                  <Plus aria-hidden="true" />
                  {t("添加意图")}
                </button>
              </div>

              {intentDraft.routes.length === 0 ? (
                <p className="dr-empty-hint">{t("尚未配置意图映射，例如 simple_qa → 轻量模型、deep_coding → 编程模型。")}</p>
              ) : (
                <div className="dr-intent-routes-list">
                  {intentDraft.routes.map((entry, index) => (
                    <div className="dr-intent-route-row" key={`intent-route-${index}`}>
                      <Input
                        aria-label={t("意图键")}
                        disabled={busy !== null}
                        onChange={(event) => updateIntentRoute(index, { intent: event.currentTarget.value })}
                        placeholder={t("意图键（如 simple_qa）")}
                        value={entry.intent}
                      />
                      <Input
                        aria-label={t("意图说明")}
                        disabled={busy !== null}
                        onChange={(event) => updateIntentRoute(index, { description: event.currentTarget.value })}
                        placeholder={t("说明（如：日常闲聊或简短事实问答）")}
                        value={entry.description}
                      />
                      <ModelTargetPicker
                        ariaLabel={t("意图目标模型")}
                        availableModels={intentTargets}
                        disabled={busy !== null}
                        onChange={(targetModel) => updateIntentRoute(index, { targetModel })}
                        placeholder={t("目标模型")}
                        size="sm"
                        value={entry.targetModel}
                      />
                      <button
                        aria-label={t("移除意图")}
                        className="gw-icon-button dr-delete-btn"
                        disabled={busy !== null}
                        onClick={() => removeIntentRoute(index)}
                        type="button"
                      >
                        <Trash2 className="h-3.5 w-3.5" />
                      </button>
                    </div>
                  ))}
                </div>
              )}
            </div>

            <div className="dr-intent-footer">
              <span className="gw-muted">
                {intentDirty ? t("意图分类配置有未保存修改") : t("超时范围为 500–15000 ms，字符上限为 200–8000")}
              </span>
              <div className="dr-intent-footer-actions">
                {intentDirty && settings ? (
                  <button
                    className="cx-secondary"
                    disabled={busy !== null}
                    onClick={() => setIntentDraft(settings.intent)}
                    type="button"
                  >
                    {t("还原")}
                  </button>
                ) : null}
                <button
                  className="cx-primary"
                  disabled={!intentDirty || busy !== null}
                  onClick={saveIntentConfig}
                  type="button"
                >
                  {busy === "intent-save" ? (
                    <Loader2 aria-hidden="true" className="h-3.5 w-3.5 animate-spin" />
                  ) : (
                    <Save aria-hidden="true" className="h-3.5 w-3.5" />
                  )}
                  {t("保存意图配置")}
                </button>
              </div>
            </div>
          </div>
        </CxCard>
      </CxSection>

      {/* 规则编辑器弹窗 */}
      {editorState ? (
        <RuleEditorModal
          agents={agents}
          availableModels={availableModels}
          groupsForAgents={groupsForAgents}
          busy={busy === "rule-save"}
          isNew={editorState.isNew}
          onCancel={() => setEditorState(null)}
          onSave={(nextRule) => void saveRule(nextRule)}
          presetHint={editorState.presetHint}
          rule={editorState.rule}
        />
      ) : null}
    </div>
  );
}
