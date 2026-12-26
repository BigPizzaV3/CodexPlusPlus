/**
 * 「全局系统提示词预设」管理页（Feature 5）：
 * 统一维护跨 Agent（Codex / Claude Code / Gemini CLI / OpenCode / Grok）的系统提示词预设，
 * 仅在用户显式点击应用时更新对应文件内的 Codex++ 托管区块，完整保留用户自写内容与拓展指令。
 */
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import {
  Check,
  ChevronDown,
  Copy,
  Download,
  Eye,
  FileText,
  Link2,
  Pencil,
  Plus,
  RefreshCw,
  Sparkles,
  Trash2,
  TriangleAlert,
} from "lucide-react";
import { t, tf } from "./i18n";
import { BACKEND_SETTINGS_CHANGED_EVENT, type BackendSettingsChangedDetail } from "./settings-events";
import { homePath, tryWriteClipboardText } from "./lib/utils";
import { appConfirm } from "./app-dialog";
import { AppSelect, type AppSelectOption } from "./AppSelect";
import { isSelectNavKey, moveActiveOption } from "./app-select-model";
import {
  CxBadge,
  CxBanner,
  CxCard,
  CxEmpty,
  CxLoading,
  CxRow,
  CxSection,
  CxStatusIcon,
  CxToolbar,
} from "./cx-layout";
import { AgentGlyph } from "./hub-shared";
import { matchesManagementQuery } from "./management-model";
import {
  Action,
  Field,
  ManagementDrawer,
  MenuSeparator,
  PageButton,
  PageHeader,
} from "./ManagementPages";
import { onTabListKeyDown } from "./tablist-keys";
import { usePopoverLayer } from "./use-popover-layer";
import "./ManagementPages.css";
import "./PromptsPage.css";

export type PromptTargetAgentId = "codex" | "claude" | "gemini" | "opencode" | "grok";

export type PromptPreset = {
  id: string;
  name: string;
  description: string;
  content: string;
  tags: string[];
  updatedAtMs: number;
};

export type AgentPromptStatus = {
  agent: PromptTargetAgentId | string;
  label: string;
  fileName: string;
  filePath: string;
  fileExists: boolean;
  hasManagedBlock: boolean;
  activePresetId: string | null;
  managedContent: string | null;
  userContentPreview: string;
  fullContent: string;
};

type PromptPresetsResponse = {
  status: string;
  presets?: PromptPreset[];
  agents?: AgentPromptStatus[];
  preset?: PromptPreset;
  agentStatus?: AgentPromptStatus;
  deleted?: boolean;
  url?: string;
};

type EditorDraft = {
  id: string | null;
  original?: PromptPreset;
  name: string;
  description: string;
  tagsText: string;
  content: string;
};

const CLEAR_MANAGED_VALUE = "__codexpp_clear_managed__";
const UNSET_VALUE = "__codexpp_unset__";
const PROMPT_BLOCK_START = "<!-- codexpp-prompt:start -->";
const PROMPT_BLOCK_END = "<!-- codexpp-prompt:end -->";

const STARTER_TEMPLATE = {
  name: "中文严谨工程规范",
  description: "中文沟通、最小变更、显式验证与严守安全边界的通用工程提示词模板",
  tags: ["chinese", "engineering", "default"],
  content: `# 通用工程协作规范

## 沟通与输出
- 默认使用简洁、准确的中文回复；代码与标识符保持原有语言风格。
- 在修改代码前先阅读相关上下文，不要臆测未确认的接口或文件结构。
- 若存在多个合理方案或需求存在歧义，先说明权衡并向用户确认，再动手改动。

## 代码质量与变更边界
- 保持最小、聚焦的改动，不顺手重构与当前任务无关的代码。
- 严格遵循仓库既有架构、命名习惯、类型约束与测试规范。
- 涉及文件写入、配置修改或外部命令时，优先保证可回退性与边界检查。

## 验证与交付
- 完成改动后运行对应的类型检查、构建或单元测试，确保结果真实通过。
- 交付时简明列出改动要点、验证方式及剩余风险，不隐瞒未验证项。`,
};

function agentGlyphKey(agent: string): string {
  return agent === "gemini" ? "gemini-cli" : agent;
}

function parseTagsInput(raw: string): string[] {
  const out: string[] = [];
  for (const part of raw.split(/[,，]/)) {
    const tag = part.trim();
    if (tag && !out.includes(tag)) out.push(tag);
  }
  return out;
}

function firstNonEmptyLine(text: string): string {
  for (const line of text.split(/\r?\n/)) {
    const trimmed = line.replace(/^#+\s*/, "").trim();
    if (trimmed) return trimmed;
  }
  return "";
}

async function copyText(text: string): Promise<void> {
  if (typeof navigator.clipboard?.writeText === "function") {
    if (!await tryWriteClipboardText(text)) throw new Error(t("剪贴板不可用"));
    return;
  }
  const focus = document.activeElement;
  const textarea = document.createElement("textarea");
  textarea.value = text;
  textarea.style.position = "fixed";
  textarea.style.opacity = "0";
  document.body.appendChild(textarea);
  textarea.select();
  try {
    if (!document.execCommand?.("copy")) throw new Error(t("剪贴板不可用"));
  } finally {
    document.body.removeChild(textarea);
    if (focus instanceof HTMLElement) focus.focus({ preventScroll: true });
  }
}

function formatError(error: unknown): string {
  if (error instanceof Error) return error.message;
  return String(error);
}

/**
 * 安全的纯 React Markdown 预览渲染器：
 * 不使用 dangerouslySetInnerHTML，不解析原始 HTML，所有文本都以 React 节点安全输出。
 */
function renderInlineMarkdown(text: string, keyPrefix: string): ReactNode[] {
  const nodes: ReactNode[] = [];
  const pattern = /(`[^`\n]+`|\*\*[^*\n]+\*\*|\*[^*\n]+\*|\[([^\]\n]+)\]\(([^)\s]+)\))/g;
  let lastIndex = 0;
  let match: RegExpExecArray | null;
  let index = 0;

  while ((match = pattern.exec(text)) !== null) {
    if (match.index > lastIndex) {
      nodes.push(text.slice(lastIndex, match.index));
    }
    const token = match[0];
    const key = `${keyPrefix}-${index++}`;
    if (token.startsWith("`") && token.endsWith("`")) {
      nodes.push(<code key={key}>{token.slice(1, -1)}</code>);
    } else if (token.startsWith("**") && token.endsWith("**")) {
      nodes.push(<strong key={key}>{token.slice(2, -2)}</strong>);
    } else if (token.startsWith("*") && token.endsWith("*")) {
      nodes.push(<em key={key}>{token.slice(1, -1)}</em>);
    } else if (match[2] !== undefined && match[3] !== undefined) {
      const label = match[2];
      const href = match[3];
      if (/^https?:\/\//i.test(href)) {
        nodes.push(
          <a key={key} href={href} rel="noreferrer noopener" target="_blank">
            {label}
          </a>,
        );
      } else {
        nodes.push(token);
      }
    } else {
      nodes.push(token);
    }
    lastIndex = pattern.lastIndex;
  }

  if (lastIndex < text.length) {
    nodes.push(text.slice(lastIndex));
  }
  return nodes;
}

function SafeMarkdownPreview({ content }: { content: string }) {
  const trimmed = content.trim();
  if (!trimmed) {
    return (
      <div className="cx-prompts-markdown-preview">
        <p className="mg-muted">{t("暂无可预览的提示词内容。")}</p>
      </div>
    );
  }

  const lines = content.replace(/\r\n/g, "\n").split("\n");
  const blocks: ReactNode[] = [];
  let i = 0;
  let blockKey = 0;

  while (i < lines.length) {
    const line = lines[i];

    if (!line.trim()) {
      i++;
      continue;
    }

    // 围栏代码块
    const fence = line.match(/^```(.*)$/);
    if (fence) {
      const codeLines: string[] = [];
      i++;
      while (i < lines.length && !/^```/.test(lines[i])) {
        codeLines.push(lines[i]);
        i++;
      }
      if (i < lines.length) i++;
      blocks.push(
        <pre key={`b-${blockKey++}`}>
          <code>{codeLines.join("\n")}</code>
        </pre>,
      );
      continue;
    }

    // 分隔线
    if (/^\s*(?:---+|\*\*\*+|___+)\s*$/.test(line)) {
      blocks.push(<hr key={`b-${blockKey++}`} />);
      i++;
      continue;
    }

    // 标题
    const heading = line.match(/^(#{1,6})\s+(.+)$/);
    if (heading) {
      const level = heading[1].length;
      const body = renderInlineMarkdown(heading[2].trim(), `h-${blockKey}`);
      const key = `b-${blockKey++}`;
      if (level === 1) blocks.push(<h1 key={key}>{body}</h1>);
      else if (level === 2) blocks.push(<h2 key={key}>{body}</h2>);
      else if (level === 3) blocks.push(<h3 key={key}>{body}</h3>);
      else if (level === 4) blocks.push(<h4 key={key}>{body}</h4>);
      else if (level === 5) blocks.push(<h5 key={key}>{body}</h5>);
      else blocks.push(<h6 key={key}>{body}</h6>);
      i++;
      continue;
    }

    // 引用块
    if (/^\s*>\s?/.test(line)) {
      const quoteLines: string[] = [];
      while (i < lines.length && /^\s*>\s?/.test(lines[i])) {
        quoteLines.push(lines[i].replace(/^\s*>\s?/, ""));
        i++;
      }
      blocks.push(
        <blockquote key={`b-${blockKey++}`}>
          {quoteLines.map((quoteLine, lineIndex) => (
            <p key={lineIndex}>{renderInlineMarkdown(quoteLine, `q-${blockKey}-${lineIndex}`)}</p>
          ))}
        </blockquote>,
      );
      continue;
    }

    // 无序列表
    if (/^\s*[-*+]\s+/.test(line)) {
      const items: string[] = [];
      while (i < lines.length && /^\s*[-*+]\s+/.test(lines[i])) {
        items.push(lines[i].replace(/^\s*[-*+]\s+/, ""));
        i++;
      }
      blocks.push(
        <ul key={`b-${blockKey++}`}>
          {items.map((item, itemIndex) => (
            <li key={itemIndex}>{renderInlineMarkdown(item, `ul-${blockKey}-${itemIndex}`)}</li>
          ))}
        </ul>,
      );
      continue;
    }

    // 有序列表
    if (/^\s*\d+\.\s+/.test(line)) {
      const items: string[] = [];
      while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
        items.push(lines[i].replace(/^\s*\d+\.\s+/, ""));
        i++;
      }
      blocks.push(
        <ol key={`b-${blockKey++}`}>
          {items.map((item, itemIndex) => (
            <li key={itemIndex}>{renderInlineMarkdown(item, `ol-${blockKey}-${itemIndex}`)}</li>
          ))}
        </ol>,
      );
      continue;
    }

    // 普通段落
    const paraLines: string[] = [];
    while (
      i < lines.length &&
      lines[i].trim() !== "" &&
      !/^```/.test(lines[i]) &&
      !/^(#{1,6})\s+/.test(lines[i]) &&
      !/^\s*>\s?/.test(lines[i]) &&
      !/^\s*[-*+]\s+/.test(lines[i]) &&
      !/^\s*\d+\.\s+/.test(lines[i]) &&
      !/^\s*(?:---+|\*\*\*+|___+)\s*$/.test(lines[i])
    ) {
      paraLines.push(lines[i]);
      i++;
    }
    blocks.push(
      <p key={`b-${blockKey++}`}>
        {paraLines.map((paraLine, lineIndex) => (
          <span key={lineIndex}>
            {lineIndex > 0 ? <br /> : null}
            {renderInlineMarkdown(paraLine, `p-${blockKey}-${lineIndex}`)}
          </span>
        ))}
      </p>,
    );
  }

  return <div className="cx-prompts-markdown-preview">{blocks}</div>;
}

/** 高亮标注文件里的 Codex++ 托管区块，便于用户核对手写内容原封不动。 */
function RawPromptFileView({ content }: { content: string }) {
  if (!content) {
    return <pre className="cx-prompts-raw-file mg-muted">{t("（文件尚未创建或当前为空）")}</pre>;
  }
  const startIdx = content.indexOf(PROMPT_BLOCK_START);
  const endIdx = startIdx >= 0 ? content.indexOf(PROMPT_BLOCK_END, startIdx + PROMPT_BLOCK_START.length) : -1;
  if (startIdx < 0 || endIdx < 0) {
    return <pre className="cx-prompts-raw-file">{content}</pre>;
  }
  const afterEnd = endIdx + PROMPT_BLOCK_END.length;
  const before = content.slice(0, startIdx);
  const managed = content.slice(startIdx, afterEnd);
  const after = content.slice(afterEnd);
  return (
    <pre className="cx-prompts-raw-file">
      {before}
      <span className="cx-prompts-raw-managed" title={t("Codex++ 托管区块")}>
        {managed}
      </span>
      {after}
    </pre>
  );
}

/** 预设行上的快捷「应用到…」菜单：点选具体 Agent 才显式落盘写入。 */
function ApplyPresetMenu({
  preset,
  agents,
  disabled,
  onApplyAgent,
}: {
  preset: PromptPreset;
  agents: AgentPromptStatus[];
  disabled: boolean;
  onApplyAgent: (agent: AgentPromptStatus, preset: PromptPreset) => void;
}) {
  const [open, setOpen] = useState(false);
  const openFromEnd = useRef(false);
  const { rootRef, menuRef, menuStyle } = usePopoverLayer({
    open: open && !disabled,
    onOpenChange: setOpen,
    align: "end",
    minWidth: 230,
    maxHeight: 320,
  });

  const canPortal = typeof document !== "undefined" && Boolean(document.body) && typeof createPortal === "function";
  const emptyContent = !preset.content.trim();

  useEffect(() => {
    if (!open) return;
    if (disabled) {
      setOpen(false);
      return;
    }
    if (menuStyle.visibility === "hidden") return;
    const items = menuRef.current?.querySelectorAll<HTMLButtonElement>("button:enabled");
    if (items?.length) items[openFromEnd.current ? items.length - 1 : 0].focus();
  }, [open, disabled, menuRef, menuStyle.visibility]);

  const popover =
    open && !disabled ? (
      <div
        aria-label={tf("将「{0}」应用到目标 Agent", [preset.name])}
        className="cx-prompts-apply-menu"
        onKeyDown={(event) => {
          if (event.key === "Tab") {
            setOpen(false);
            rootRef.current?.querySelector("button")?.focus();
            return;
          }
          if (!isSelectNavKey(event.key)) return;
          event.preventDefault();
          const items = [...event.currentTarget.querySelectorAll("button")];
          const current = items.findIndex((item) => item === document.activeElement);
          items[moveActiveOption(items.map((item) => item.disabled), current, event.key)]?.focus();
        }}
        ref={menuRef}
        role="menu"
        style={menuStyle}
      >
        <div className="mg-menu-label">{t("选择要写入托管区块的 Agent")}</div>
        {agents.map((agent) => {
          const isActive = agent.activePresetId === preset.id;
          return (
            <button
              aria-checked={isActive}
              disabled={emptyContent}
              key={agent.agent}
              onClick={() => {
                setOpen(false);
                onApplyAgent(agent, preset);
              }}
              role="menuitemradio"
              title={emptyContent ? t("该预设正文为空，请先编辑补充内容") : agent.filePath}
              type="button"
            >
              <span className="cx-prompts-apply-menu-item-main">
                <AgentGlyph agent={agentGlyphKey(agent.agent)} />
                <span>{agent.label}</span>
                <span className="cx-prompts-apply-menu-file">{agent.fileName}</span>
              </span>
              {isActive ? <Check aria-hidden="true" className="cx-prompts-apply-menu-check" size={14} /> : null}
            </button>
          );
        })}
        {emptyContent ? (
          <>
            <MenuSeparator />
            <div className="mg-menu-label">{t("预设内容为空，暂不可应用")}</div>
          </>
        ) : null}
      </div>
    ) : null;

  return (
    <div className="cx-prompts-apply-menu-wrap" ref={rootRef}>
      <PageButton
        aria-expanded={open}
        aria-haspopup="menu"
        className="cx-secondary cx-prompts-apply-trigger"
        disabled={disabled || !agents.length}
        onClick={() => {
          openFromEnd.current = false;
          setOpen((prev) => !prev);
        }}
        onKeyDown={(event) => {
          if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
          event.preventDefault();
          openFromEnd.current = event.key === "ArrowUp";
          setOpen(true);
        }}
      >
        <span>{t("应用到…")}</span>
        <ChevronDown aria-hidden="true" size={13} />
      </PageButton>
      {popover && canPortal ? createPortal(<div className="shell-portal">{popover}</div>, document.body) : popover}
    </div>
  );
}

/** 全局系统提示词预设管理页。 */
export function PromptsPage({ notify, onDirtyChange }: {
  notify?: (message: string, status: "ok" | "failed") => void;
  onDirtyChange?: (dirty: boolean, saving: boolean) => void;
}) {
  const [presets, setPresets] = useState<PromptPreset[] | null>(null);
  const [agents, setAgents] = useState<AgentPromptStatus[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState("");
  const [acting, setActing] = useState(false);
  const [query, setQuery] = useState("");

  // 每个 Agent 下拉框的草稿选择：切换下拉选项绝不直接写盘，必须点右侧「应用 / 清除」按钮才落盘。
  const [draftSelections, setDraftSelections] = useState<Record<string, string>>({});

  // 右侧滑出编辑器抽屉状态
  const [editor, setEditor] = useState<(EditorDraft & { initial: EditorDraft }) | null>(null);
  const [editorMode, setEditorMode] = useState<"edit" | "preview">("edit");
  const [editorError, setEditorError] = useState("");
  const [savingPreset, setSavingPreset] = useState(false);
  const pending = loading || acting || savingPreset;
  const busy = pending || presets === null;
  const dirty = editor !== null && (editor.name !== editor.initial.name || editor.description !== editor.initial.description
    || editor.tagsText !== editor.initial.tagsText || editor.content !== editor.initial.content);
  useLayoutEffect(() => {
    onDirtyChange?.(dirty, savingPreset);
    return () => onDirtyChange?.(false, false);
  }, [dirty, savingPreset, onDirtyChange]);

  // Agent 全文预览抽屉状态
  const [previewAgentId, setPreviewAgentId] = useState<string | null>(null);
  const [previewTab, setPreviewTab] = useState<"full" | "managed">("full");

  const lockRef = useRef(false);
  const reloadPending = useRef(false);
  const notifyRef = useRef(notify);
  notifyRef.current = notify;

  const emitNotice = useCallback((message: string, status: "ok" | "failed" = "ok") => {
    notifyRef.current?.(message, status);
  }, []);

  const syncPayload = useCallback((result: PromptPresetsResponse) => {
    if (Array.isArray(result.presets)) {
      setPresets(result.presets);
      // 预设可能已在其他窗口删除或清空，不能让占位文字对应一个仍然可写的旧 ID。
      const available = new Set(result.presets.filter((preset) => preset.content.trim()).map((preset) => preset.id));
      setDraftSelections((prev) => Object.fromEntries(Object.entries(prev).filter(([id, value]) => {
        const agent = result.agents?.find((item) => item.agent === id);
        if (value === CLEAR_MANAGED_VALUE) return agent?.hasManagedBlock;
        return value !== agent?.activePresetId && available.has(value);
      })));
    }
    if (Array.isArray(result.agents)) setAgents(result.agents);
  }, []);

  const loadData = useCallback(async (): Promise<void> => {
    if (lockRef.current) {
      reloadPending.current = true;
      return;
    }
    reloadPending.current = false;
    lockRef.current = true;
    setLoading(true);
    setLoadError("");
    try {
      const result = await invoke<PromptPresetsResponse>("prompt_presets_request", {
        action: "load",
      });
      if (!Array.isArray(result.presets) || !Array.isArray(result.agents)) {
        throw new Error(t("读取系统提示词预设失败"));
      }
      syncPayload(result);
    } catch (error) {
      setLoadError(formatError(error) || t("读取系统提示词预设失败"));
    } finally {
      lockRef.current = false;
      setLoading(false);
      if (reloadPending.current) void loadData();
    }
  }, [syncPayload]);

  useEffect(() => {
    const onRestore = (event: Event) => {
      if (!(event as CustomEvent<BackendSettingsChangedDetail>).detail?.promptPresetsChanged) return;
      setDraftSelections({});
      void loadData();
    };
    window.addEventListener(BACKEND_SETTINGS_CHANGED_EVENT, onRestore);
    void loadData();
    return () => window.removeEventListener(BACKEND_SETTINGS_CHANGED_EVENT, onRestore);
  }, [loadData]);

  const runAction = useCallback(
    async <T,>(task: () => Promise<T>): Promise<T | null> => {
      if (lockRef.current) return null;
      lockRef.current = true;
      setActing(true);
      try {
        return await task();
      } catch (error) {
        emitNotice(formatError(error), "failed");
        reloadPending.current = true;
        return null;
      } finally {
        lockRef.current = false;
        setActing(false);
        if (reloadPending.current) void loadData();
      }
    },
    [emitNotice, loadData],
  );

  const presetById = useMemo(() => {
    const map = new Map<string, PromptPreset>();
    for (const preset of presets ?? []) map.set(preset.id, preset);
    return map;
  }, [presets]);

  const filteredPresets = useMemo(
    () =>
      (presets ?? []).filter((preset) =>
        matchesManagementQuery([preset.name, preset.description, ...preset.tags], query),
      ),
    [presets, query],
  );

  const currentPreset = editor?.id ? presetById.get(editor.id) : undefined;
  const original = editor?.original;
  const presetChanged = original && (
    !currentPreset || currentPreset.updatedAtMs !== original.updatedAtMs ||
    currentPreset.name !== original.name || currentPreset.description !== original.description ||
    currentPreset.content !== original.content || JSON.stringify(currentPreset.tags) !== JSON.stringify(original.tags)
  );

  const previewAgent = useMemo(
    () => (previewAgentId ? agents.find((item) => item.agent === previewAgentId) ?? null : null),
    [agents, previewAgentId],
  );

  const openEditor = (preset?: PromptPreset) => {
    setEditorError("");
    setEditorMode("edit");
    const draft = {
      id: preset?.id ?? null,
      original: preset,
      name: preset?.name ?? "",
      description: preset?.description ?? "",
      tagsText: preset?.tags.join(", ") ?? "",
      content: preset?.content ?? "",
    };
    setEditor({ ...draft, initial: draft });
  };

  const closeEditor = async () => {
    if (!editor || savingPreset) return;
    if (dirty && !(await appConfirm(t("有未保存的修改，关闭后会丢失。"), {
      title: t("放弃修改？"), confirmText: t("放弃修改"), danger: true,
    }))) return;
    setEditor(null);
    setEditorError("");
  };

  const handleSavePreset = async () => {
    if (!editor || lockRef.current || presetChanged) return;
    const trimmedName = editor.name.trim();
    if (!trimmedName) {
      setEditorError(t("请填写预设名称。"));
      return;
    }
    lockRef.current = true;
    setSavingPreset(true);
    setEditorError("");
    try {
      const result = await invoke<PromptPresetsResponse>("prompt_presets_request", {
        action: "upsert",
        payload: {
          id: editor.id ?? undefined,
          expectedPreset: editor.original,
          name: trimmedName,
          description: editor.description.trim(),
          content: editor.content,
          tags: parseTagsInput(editor.tagsText),
        },
      });
      syncPayload(result);
      emitNotice(
        editor.id
          ? tf("已保存预设「{0}」（未改动任何 Agent 文件）", [trimmedName])
          : tf("已新建预设「{0}」", [trimmedName]),
      );
      setEditor(null);
    } catch (error) {
      setEditorError(tf("保存预设失败：{0}", [formatError(error)]));
      reloadPending.current = true;
    } finally {
      lockRef.current = false;
      setSavingPreset(false);
      if (reloadPending.current) void loadData();
    }
  };

  const handleCreateStarterTemplate = () =>
    void runAction(async () => {
      const result = await invoke<PromptPresetsResponse>("prompt_presets_request", {
        action: "upsert",
        payload: {
          name: t(STARTER_TEMPLATE.name),
          description: t(STARTER_TEMPLATE.description),
          content: STARTER_TEMPLATE.content,
          tags: STARTER_TEMPLATE.tags,
        },
      });
      syncPayload(result);
      emitNotice(tf("已创建模板预设「{0}」，可按需编辑并应用到各 Agent", [t(STARTER_TEMPLATE.name)]));
    });

  const handleDeletePreset = async (preset: PromptPreset) => {
    const confirmed = await appConfirm(
      tf("确定删除预设「{0}」吗？仅从预设库移除，不会改动各 Agent 磁盘上已写入的提示词文件。", [
        preset.name,
      ]),
      {
        title: t("删除提示词预设"),
        confirmText: t("确认删除"),
        danger: true,
      },
    );
    if (!confirmed) return;

    await runAction(async () => {
      const result = await invoke<PromptPresetsResponse>("prompt_presets_request", {
        action: "delete",
        payload: { id: preset.id, expectedPreset: preset },
      });
      syncPayload(result);
      emitNotice(tf("已删除预设「{0}」", [preset.name]));
    });
  };

  const handleApplyToAgent = (agent: AgentPromptStatus, presetId: string | null) =>
    void runAction(async () => {
      const result = await invoke<PromptPresetsResponse>("prompt_presets_request", {
        action: "apply",
        payload: {
          agent: agent.agent,
          presetId,
          expectedPreset: presetId ? presetById.get(presetId) : undefined,
        },
      });
      syncPayload(result);
      setDraftSelections((prev) => {
        const next = { ...prev };
        delete next[agent.agent];
        return next;
      });
      if (presetId) {
        const presetName = presetById.get(presetId)?.name ?? presetId;
        emitNotice(tf("已将预设「{0}」写入 {1} ({2}) 的托管区块", [presetName, agent.label, agent.fileName]));
      } else {
        emitNotice(tf("已清除 {0} ({1}) 中的 Codex++ 托管区块", [agent.label, agent.fileName]));
      }
    });

  const handleImportFromAgent = (agent: AgentPromptStatus) =>
    void runAction(async () => {
      const result = await invoke<PromptPresetsResponse>("prompt_presets_request", {
        action: "importFromAgent",
        payload: {
          agent: agent.agent,
        },
      });
      syncPayload(result);
      const importedName = result.preset?.name ?? tf("{0} 导入预设", [agent.label]);
      emitNotice(tf("已从 {0} 导入现有内容为预设「{1}」", [agent.label, importedName]));
    });

  const handleCopyShareLink = (preset: PromptPreset) =>
    void runAction(async () => {
      const activeAgents = agents
        .filter((agent) => agent.activePresetId === preset.id)
        .map((agent) => agent.agent);
      const result = await invoke<PromptPresetsResponse>("prompt_presets_request", {
        action: "buildShareLink",
        payload: {
          id: preset.id,
          expectedPreset: preset,
          agents: activeAgents,
        },
      });
      if (!result.url) {
        throw new Error(t("未能生成一键导入链接"));
      }
      await copyText(result.url);
      emitNotice(tf("已复制「{0}」的一键导入链接", [preset.name]));
    });

  const handleCopyRaw = async (text: string, label: string) => {
    try {
      await copyText(text);
      emitNotice(tf("已复制{0}", [label]));
    } catch (error) {
      emitNotice(tf("复制失败：{0}", [formatError(error)]), "failed");
    }
  };

  const agentSelectOptions = useMemo<AppSelectOption<string>[]>(() =>
    (presets ?? []).map((preset) => ({
      value: preset.id,
      label: preset.name,
      hint: preset.description || undefined,
      disabled: !preset.content.trim(),
      title: !preset.content.trim() ? t("预设内容为空，暂不可应用") : preset.description || preset.name,
    })), [presets]);

  const editorTagPreview = useMemo(
    () => (editor ? parseTagsInput(editor.tagsText) : []),
    [editor],
  );

  return (
    <div className="mg-page cx-page cx-prompts-page">
      <PageHeader
        icon={<FileText size={20} strokeWidth={1.5} />}
        title={t("提示词")}
        actions={<>
          <button aria-label={t("刷新")} className="mg-icon-button" disabled={pending} onClick={() => void loadData()} title={t("刷新")} type="button">
            <RefreshCw className={loading ? "animate-spin" : undefined} size={15} />
          </button>
          <PageButton disabled={busy} onClick={() => openEditor()} primary>
            <Plus size={14} />
            {t("新建提示词预设")}
          </PageButton>
        </>}
      />

      {presets && <CxToolbar
        onQuery={setQuery}
        placeholder={t("搜索预设名称、简介或标签")}
        query={query}
      />}

      {loadError ? (
        <CxBanner
          detail={loadError === t("读取系统提示词预设失败") ? undefined : loadError}
          icon={<TriangleAlert size={16} />}
          title={<span role="alert">{t("读取系统提示词预设失败")}</span>}
          tone="warn"
        >
          <PageButton disabled={pending} onClick={() => void loadData()}>
            {t("重试")}
          </PageButton>
        </CxBanner>
      ) : null}

      {/* 搜索只匹配预设。清空时恢复各 Agent 尚未应用的选择。 */}
      {loading && !presets ? <CxCard><CxLoading label={t("正在读取系统提示词预设库…")} rows={5} /></CxCard> : null}
      {presets && !query.trim() && <CxSection count={agents.length} title={t("各 Agent 当前提示词")}>
        <p className="cx-prompts-subtitle">
          {t("仅更新文件内的 Codex++ 托管区块，保留你手写的全部提示词与拓展指令，改写前自动备份")}
        </p>
        <CxCard>
          {agents.map(
            (agent) => {
              const currentValue = agent.activePresetId ?? UNSET_VALUE;
              const selectedValue = draftSelections[agent.agent] ?? currentValue;
              const hasCustomContent = Boolean(agent.userContentPreview.trim());
              const activePreset = agent.activePresetId ? presetById.get(agent.activePresetId) : undefined;
              const isOutOfSync = Boolean(
                activePreset?.content.trim() &&
                  agent.hasManagedBlock &&
                  activePreset.content.trim() !== (agent.managedContent ?? "").trim(),
              );

              const isSelectingClear = selectedValue === CLEAR_MANAGED_VALUE;
              const hasPendingChange = selectedValue !== currentValue;
              const canCommit = hasPendingChange || isOutOfSync;
              const options = [...agentSelectOptions];
              if (agent.hasManagedBlock) options.push({
                value: CLEAR_MANAGED_VALUE,
                label: t("清除托管段"),
                hint: t("仅移除 Codex++ 托管区块，保留你手写的全部内容"),
              });
              if (hasPendingChange) options.push({ value: UNSET_VALUE, label: t("取消选择") });

              const commitLabel = isSelectingClear
                ? t("清除")
                : !hasPendingChange && isOutOfSync
                  ? t("同步更新")
                  : t("应用");

              return (
                <CxRow
                  badges={
                    <>
                      {!agent.fileExists ? (
                        <CxBadge tone="neutral">{t("尚未创建")}</CxBadge>
                      ) : (
                        <>
                          {agent.hasManagedBlock ? <CxBadge tone="ok">{t("已托管")}</CxBadge> : null}
                          {hasCustomContent || !agent.hasManagedBlock ? (
                            <CxBadge tone="neutral">{t("含自定义内容")}</CxBadge>
                          ) : null}
                        </>
                      )}
                      {isOutOfSync ? (
                        <CxBadge
                          title={t("预设库内容已修改，点击「同步更新」写入该 Agent 托管区块")}
                          tone="warn"
                        >
                          {t("待同步")}
                        </CxBadge>
                      ) : null}
                    </>
                  }
                  detail={
                    <span className="cx-prompts-path" title={agent.filePath}>
                      {homePath(agent.filePath)}
                    </span>
                  }
                  icon={
                    <CxStatusIcon tone={agent.hasManagedBlock ? "ok" : "off"}>
                      <AgentGlyph agent={agentGlyphKey(agent.agent)} />
                    </CxStatusIcon>
                  }
                  key={agent.agent}
                  onClick={busy ? undefined : () => {
                    setPreviewTab("full");
                    setPreviewAgentId(agent.agent);
                  }}
                  title={`${agent.label} · ${agent.fileName}`}
                >
                  <div className="cx-prompts-agent-controls">
                    <AppSelect
                      ariaLabel={tf("为 {0} 选择提示词预设", [agent.label])}
                      className="cx-prompts-agent-select"
                      disabled={busy || !options.length}
                      menuWidth={240}
                      onChange={(nextValue) => {
                        setDraftSelections((prev) => {
                          const next = { ...prev };
                          if (nextValue === UNSET_VALUE || nextValue === currentValue) delete next[agent.agent];
                          else next[agent.agent] = nextValue;
                          return next;
                        });
                      }}
                      options={options}
                      placeholder={
                        agent.hasManagedBlock ? t("已有托管段（未关联预设）") : t("选择提示词预设…")
                      }
                      size="sm"
                      value={selectedValue}
                    />
                    <PageButton
                      className="cx-secondary cx-prompts-apply-btn"
                      data-dirty={canCommit || undefined}
                      disabled={busy || !canCommit}
                      onClick={() => {
                        handleApplyToAgent(agent, isSelectingClear ? null : selectedValue);
                      }}
                      title={
                        canCommit
                          ? isSelectingClear
                            ? t("点击清除该文件的 Codex++ 托管区块（改写前自动备份）")
                            : t("点击将所选预设写入该文件的 Codex++ 托管区块（改写前自动备份）")
                          : agent.hasManagedBlock
                            ? t("先在左侧选择预设或「清除托管段」，再点击应用")
                            : presets.length ? t("选择提示词预设…") : t("还没有提示词预设")
                      }
                    >
                      {commitLabel}
                    </PageButton>
                    <PageButton
                      disabled={busy || !agent.fileExists || !hasCustomContent}
                      onClick={() => handleImportFromAgent(agent)}
                      title={
                        !agent.fileExists
                          ? t("文件尚未创建，没有可导入的内容")
                          : !hasCustomContent
                            ? t("文件中除托管区块外没有可导入的用户自定义内容")
                            : t("剥离托管区块，将你手写的内容导入为一条新预设（不修改原文件）")
                      }
                    >
                      <Download size={14} />
                      {t("导入现有内容")}
                    </PageButton>
                    <PageButton
                      disabled={busy}
                      onClick={() => {
                        setPreviewTab("full");
                        setPreviewAgentId(agent.agent);
                      }}
                    >
                      <Eye size={14} />
                      {t("查看全文")}
                    </PageButton>
                  </div>
                </CxRow>
              );
            }
          )}
        </CxCard>
      </CxSection>}

      {/* 第二节：提示词预设库 */}
      {presets && <CxSection count={filteredPresets.length} title={t("提示词预设库")}>
        <CxCard>
          {!presets.length ? (
            <CxEmpty
              detail={t(
                "创建可复用的全局系统提示词预设，按需写入不同 Agent 的托管区块，并支持一键生成分享导入链接。",
              )}
              title={t("还没有提示词预设")}
            >
              <PageButton disabled={busy} onClick={() => openEditor()} primary>
                <Plus size={15} />
                {t("新建预设")}
              </PageButton>
              <PageButton disabled={busy} onClick={handleCreateStarterTemplate}>
                <Sparkles size={14} />
                {t("使用中文严谨工程规范模板")}
              </PageButton>
            </CxEmpty>
          ) : !filteredPresets.length ? (
            <CxEmpty title={t("没有匹配的提示词预设")}>
              <PageButton onClick={() => setQuery("")}>{t("清除搜索")}</PageButton>
            </CxEmpty>
          ) : (
            filteredPresets.map((preset) => {
              const usedBy = agents.filter((agent) => agent.activePresetId === preset.id);
              const detailText =
                preset.description || firstNonEmptyLine(preset.content) || t("暂无简介");

              return (
                <CxRow
                  badges={
                    <>
                      {preset.tags.map((tag) => (
                        <CxBadge key={tag} tone="neutral">
                          {tag}
                        </CxBadge>
                      ))}
                      {usedBy.map((agent) => (
                        <CxBadge
                          key={agent.agent}
                          title={tf("当前正应用于 {0} ({1})", [agent.label, agent.filePath])}
                          tone="ok"
                        >
                          <span className="cx-prompts-agent-badge">
                            <AgentGlyph agent={agentGlyphKey(agent.agent)} />
                            <span>{agent.label}</span>
                          </span>
                        </CxBadge>
                      ))}
                    </>
                  }
                  detail={<span title={detailText}>{detailText}</span>}
                  icon={
                    <CxStatusIcon tone={usedBy.length ? "ok" : "off"}>
                      <FileText size={16} />
                    </CxStatusIcon>
                  }
                  key={preset.id}
                  onClick={busy ? undefined : () => openEditor(preset)}
                  title={preset.name}
                >
                  <div className="cx-prompts-preset-controls">
                    <ApplyPresetMenu
                      agents={agents}
                      disabled={busy}
                      onApplyAgent={(agent, item) => handleApplyToAgent(agent, item.id)}
                      preset={preset}
                    />
                    <PageButton disabled={busy} onClick={() => openEditor(preset)}>
                      <Pencil size={13} />
                      {t("编辑")}
                    </PageButton>
                    <PageButton
                      disabled={busy || !preset.content.trim()}
                      onClick={() => handleCopyShareLink(preset)}
                      title={
                        preset.content.trim()
                          ? t("复制 codexplusplus://v1/import/prompt 一键导入链接")
                          : t("预设内容为空，无法生成导入链接")
                      }
                    >
                      <Link2 size={13} />
                      {t("复制一键导入链接")}
                    </PageButton>
                    <PageButton
                      danger
                      disabled={busy}
                      onClick={() => void handleDeletePreset(preset)}
                    >
                      <Trash2 size={13} />
                      {t("删除")}
                    </PageButton>
                  </div>
                </CxRow>
              );
            })
          )}
        </CxCard>
      </CxSection>}

      {/* 右侧滑出抽屉：新建 / 编辑预设 */}
      {editor ? (
        <ManagementDrawer
          closeDisabled={savingPreset}
          dismissOnBackdrop={false}
          footer={
            <>
              {editorError ? <p className="cx-prompts-editor-error" role="alert">{editorError}</p> : null}
              <Action disabled={savingPreset} onClick={closeEditor}>
                {t("取消")}
              </Action>
              <Action
                disabled={busy || !!presetChanged || !editor.name.trim()}
                onClick={() => void handleSavePreset()}
                primary
              >
                {savingPreset ? t("保存中…") : t("保存")}
              </Action>
            </>
          }
          onClose={closeEditor}
          title={editor.id ? t("编辑提示词预设") : t("新建提示词预设")}
        >
          <p className="mg-muted">
            {t("保存仅更新 Codex++ 预设库，不会自动改写任何 Agent 磁盘上的提示词文件。")}
          </p>

          {presetChanged && (
            <CxBanner
              title={currentPreset ? t("预设已有新版本，当前草稿已保留。") : t("预设已删除，当前草稿已保留。")}
              tone="warn"
            >
              {currentPreset && (
                <details>
                  <summary>{tf("查看当前版本「{0}」", [currentPreset.name])}</summary>
                  <p>{currentPreset.description}</p>
                  <p>{currentPreset.tags.join(", ")}</p>
                  <RawPromptFileView content={currentPreset.content} />
                </details>
              )}
              <PageButton
                disabled={busy}
                onClick={() => {
                  setEditor({ ...editor, id: null, original: undefined });
                  setEditorError("");
                }}
              >
                {t("将草稿转为新预设")}
              </PageButton>
            </CxBanner>
          )}

          <Field label={t("预设名称")}>
            <input
              data-autofocus=""
              disabled={savingPreset}
              onChange={(event) => setEditor({ ...editor, name: event.target.value })}
              placeholder={t("例如：中文严谨工程规范")}
              required
              value={editor.name}
            />
          </Field>

          <Field label={t("简介（可选）")}>
            <input
              disabled={savingPreset}
              onChange={(event) => setEditor({ ...editor, description: event.target.value })}
              placeholder={t("简述该预设的适用场景或规则重点")}
              value={editor.description}
            />
          </Field>

          <Field hint={t("多个标签用逗号分隔，例如：chinese, engineering, rust")} label={t("标签（可选）")}>
            <input
              disabled={savingPreset}
              onChange={(event) => setEditor({ ...editor, tagsText: event.target.value })}
              placeholder="chinese, engineering"
              value={editor.tagsText}
            />
            {editorTagPreview.length ? (
              <div className="cx-prompts-editor-tags">
                {editorTagPreview.map((tag) => (
                  <CxBadge key={tag} tone="neutral">
                    {tag}
                  </CxBadge>
                ))}
              </div>
            ) : null}
          </Field>

          <section className="mg-field">
            <div className="cx-prompts-editor-header">
              <span>{t("提示词内容（Markdown）")}</span>
              <div
                aria-label={t("编辑或预览")}
                className="mg-segmented"
                onKeyDown={onTabListKeyDown}
                role="tablist"
              >
                <button
                  aria-selected={editorMode === "edit"}
                  data-active={editorMode === "edit"}
                  onClick={() => setEditorMode("edit")}
                  role="tab"
                  tabIndex={editorMode === "edit" ? 0 : -1}
                  type="button"
                >
                  {t("编辑")}
                </button>
                <button
                  aria-selected={editorMode === "preview"}
                  data-active={editorMode === "preview"}
                  onClick={() => setEditorMode("preview")}
                  role="tab"
                  tabIndex={editorMode === "preview" ? 0 : -1}
                  type="button"
                >
                  {t("预览")}
                </button>
              </div>
            </div>

            {editorMode === "edit" ? (
              <textarea
                aria-label={t("提示词内容（Markdown）")}
                className="mg-code cx-prompts-editor-textarea"
                disabled={savingPreset}
                onChange={(event) => setEditor({ ...editor, content: event.target.value })}
                placeholder={t("# 角色与规范\n\n- 默认使用中文回复\n- 改动前先核对上下文…")}
                rows={16}
                spellCheck={false}
                value={editor.content}
              />
            ) : (
              <SafeMarkdownPreview content={editor.content} />
            )}

            <div className="cx-prompts-editor-meta">
              <span>
                {tf("{0} 行 · {1} 字符", [
                  editor.content ? editor.content.split(/\r?\n/).length : 0,
                  editor.content.length,
                ])}
              </span>
              <span>{t("应用时将自动包裹在 Codex++ 托管区块内")}</span>
            </div>
          </section>

        </ManagementDrawer>
      ) : null}

      {/* 右侧滑出抽屉：查看 Agent 实时提示词全文 */}
      {previewAgent ? (
        <ManagementDrawer
          footer={
            <>
              {previewAgent.fileExists && previewAgent.userContentPreview.trim() ? (
                <Action
                  disabled={busy}
                  onClick={() => {
                    handleImportFromAgent(previewAgent);
                  }}
                >
                  <Download size={14} />
                  {t("导入现有内容")}
                </Action>
              ) : null}
              {previewAgent.fullContent ? (
                <Action
                  onClick={() => void handleCopyRaw(previewAgent.fullContent, t("全文内容"))}
                >
                  <Copy size={14} />
                  {t("复制全文")}
                </Action>
              ) : null}
              <Action onClick={() => setPreviewAgentId(null)} primary>
                {t("关闭")}
              </Action>
            </>
          }
          onClose={() => setPreviewAgentId(null)}
          title={`${previewAgent.label} · ${previewAgent.fileName}`}
        >
          <div className="cx-prompts-preview-meta">
            <div className="cx-prompts-preview-meta-row">
              <span className="cx-prompts-preview-path" title={previewAgent.filePath}>{homePath(previewAgent.filePath)}</span>
              <PageButton onClick={() => void handleCopyRaw(previewAgent.filePath, t("文件路径"))}>
                <Copy size={13} />
                {t("复制路径")}
              </PageButton>
            </div>
            <div className="cx-prompts-preview-badges">
              {!previewAgent.fileExists ? (
                <CxBadge tone="neutral">{t("尚未创建")}</CxBadge>
              ) : (
                <>
                  {previewAgent.hasManagedBlock ? <CxBadge tone="ok">{t("已托管")}</CxBadge> : null}
                  {previewAgent.userContentPreview.trim() || !previewAgent.hasManagedBlock ? (
                    <CxBadge tone="neutral">{t("含自定义内容")}</CxBadge>
                  ) : null}
                </>
              )}
              {previewAgent.activePresetId && presetById.get(previewAgent.activePresetId) ? (
                <CxBadge tone="ok">
                  {tf("当前预设：{0}", [presetById.get(previewAgent.activePresetId)!.name])}
                </CxBadge>
              ) : null}
            </div>
          </div>

          {previewAgent.hasManagedBlock ? (
            <div className="cx-prompts-editor-header">
              <span>{t("文件内容")}</span>
              <div
                aria-label={t("查看模式")}
                className="mg-segmented"
                onKeyDown={onTabListKeyDown}
                role="tablist"
              >
                <button
                  aria-selected={previewTab === "full"}
                  data-active={previewTab === "full"}
                  onClick={() => setPreviewTab("full")}
                  role="tab"
                  tabIndex={previewTab === "full" ? 0 : -1}
                  type="button"
                >
                  {t("完整文件")}
                </button>
                <button
                  aria-selected={previewTab === "managed"}
                  data-active={previewTab === "managed"}
                  onClick={() => setPreviewTab("managed")}
                  role="tab"
                  tabIndex={previewTab === "managed" ? 0 : -1}
                  type="button"
                >
                  {t("托管区块预览")}
                </button>
              </div>
            </div>
          ) : null}

          {previewTab === "managed" && previewAgent.managedContent !== null ? (
            <SafeMarkdownPreview content={previewAgent.managedContent} />
          ) : (
            <RawPromptFileView content={previewAgent.fullContent} />
          )}
        </ManagementDrawer>
      ) : null}
    </div>
  );
}
