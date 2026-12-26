// 一键深度链接资源导入确认弹窗（MCP / Skill / Prompt）。
import { Download, Loader2, TriangleAlert } from "lucide-react";
import { useId, useState } from "react";
import { Button } from "@/components/ui/button";
import { t, tf } from "@/i18n";
import { Metric } from "./app-shared";
import { bodyEnabledState } from "./agent-mcp-model";
import { useModalShell } from "./use-modal-shell";

export type McpImportItem = {
  id: string;
  tomlBody?: string;
  transport: "stdio" | "http" | string;
  command?: string | null;
  args: string[];
  url?: string | null;
  envKeys: string[];
  headerKeys: string[];
  warnings: string[];
  enabled?: boolean;
  existingAgents?: string[];
  advancedKeys?: string[];
  claudeSkipReason?: string | null;
};

export type McpImportPayload = {
  kind: "mcp";
  items: McpImportItem[];
  targetAgents: string[];
  unavailableAgents?: string[];
  completedAgents?: string[];
  targetRevisions?: Record<string, string>;
};

export type SkillImportPayload = {
  kind: "skill";
  repo: string;
  owner: string;
  name: string;
  branch: string;
  subdir?: string | null;
  skillId?: string | null;
};

export type PromptImportPayload = {
  kind: "prompt";
  name: string;
  description: string;
  content: string;
  tags: string[];
  targetAgents: string[];
};

export type ResourceImportRequest =
  | McpImportPayload
  | SkillImportPayload
  | PromptImportPayload;

export type PendingResourceImportPayload = {
  request: ResourceImportRequest;
  fingerprint: string;
};

export type ResourceImportConfirmOptions = {
  agents?: string[];
  applyPrompt?: boolean;
};

const MCP_TARGET_AGENTS = [
  { id: "codex", label: "Codex" },
  { id: "claude", label: "Claude Code" },
  { id: "grok", label: "Grok" },
] as const;

const PROMPT_TARGET_AGENTS = [
  { id: "codex", label: "Codex" },
  { id: "claude", label: "Claude Code" },
  { id: "gemini", label: "Gemini CLI" },
  { id: "opencode", label: "OpenCode" },
  { id: "grok", label: "Grok" },
] as const;

function normalizeAllowedAgents(raw: string[] | undefined, allowed: ReadonlyArray<{ id: string }>): string[] {
  const allowedSet = new Set(allowed.map((item) => item.id));
  const out: string[] = [];
  for (const entry of raw ?? []) {
    const id = entry.trim().toLowerCase();
    if (allowedSet.has(id) && !out.includes(id)) out.push(id);
  }
  return out;
}

function initialMcpAgents(request: ResourceImportRequest): string[] {
  if (request.kind !== "mcp") return ["codex"];
  const normalized = normalizeAllowedAgents(request.targetAgents, MCP_TARGET_AGENTS);
  return normalized.length > 0 ? normalized : ["codex"];
}

function initialPromptAgents(request: ResourceImportRequest): string[] {
  if (request.kind !== "prompt") return [];
  return normalizeAllowedAgents(request.targetAgents, PROMPT_TARGET_AGENTS);
}

function toggleAgentInList(list: string[], id: string, checked: boolean): string[] {
  if (checked) return list.includes(id) ? list : [...list, id];
  return list.filter((item) => item !== id);
}

function formatMcpCommand(item: McpImportItem): string {
  const parts = [item.command?.trim() || "", ...(item.args ?? [])].filter((part) => part.length > 0);
  return parts.join(" ");
}

function mcpDisabled(item: McpImportItem): boolean {
  return (item.enabled ?? bodyEnabledState(item.tomlBody)) === false;
}

function mcpSkipReason(item: McpImportItem, agent: string): string | undefined {
  if (item.transport === "sse" && agent !== "claude") return t("跳过此项，目标不支持 SSE");
  if (agent !== "claude") return;
  if (mcpDisabled(item)) return t("跳过停用项，保留本机配置");
  if (item.claudeSkipReason && item.advancedKeys?.length) {
    return tf("跳过此项，无法保留 {0}", [item.advancedKeys.join(t("、"))]);
  }
  return item.claudeSkipReason || undefined;
}

function mcpEffect(request: McpImportPayload, item: McpImportItem, agent: string): string {
  const reason = mcpSkipReason(item, agent);
  if (reason) return reason;
  if (request.completedAgents?.includes(agent)) return t("已写入");
  if (request.unavailableAgents?.includes(agent)) return t("无法读取配置，确认时将重新检查");
  const existing = item.existingAgents?.includes(agent);
  if (mcpDisabled(item)) return existing ? t("覆盖并停用") : t("新增为停用项");
  return existing ? t("覆盖同名配置并启用") : t("新增并启用");
}

export function ResourceImportDialog({
  pending,
  busy = false,
  onConfirm,
  onDismiss,
}: {
  pending: PendingResourceImportPayload;
  busy?: boolean;
  onConfirm: (options: ResourceImportConfirmOptions) => void;
  onDismiss: () => void;
}) {
  const { request } = pending;
  const titleId = useId();
  const close = () => {
    if (!busy) onDismiss();
  };
  const { backdropProps, dialogProps } = useModalShell<HTMLDivElement>({
    onClose: close,
    labelledBy: titleId,
    dismissOnBackdrop: !busy,
  });

  // 父组件用指纹作 key。窗口聚焦时同一请求会被重新读取，保留用户当前的选择。
  const [selectedMcpAgents, setMcpAgents] = useState<string[]>(() => initialMcpAgents(request));
  const [promptAgents, setPromptAgents] = useState<string[]>(() => initialPromptAgents(request));
  const retry = request.kind === "mcp" && Boolean(request.completedAgents?.length);
  const mcpAgents = retry ? initialMcpAgents(request) : selectedMcpAgents;

  const title =
    request.kind === "mcp"
      ? t("导入 MCP 服务器")
      : request.kind === "skill"
        ? t("导入 Skill 仓库")
        : t("导入系统提示词预设");

  const subtitle =
    request.kind === "mcp"
      ? tf("检测到来自外部链接的 MCP 导入请求（共 {0} 项），请核对命令或地址并选择要写入的 Agent。", [request.items.length])
      : request.kind === "skill"
        ? request.skillId
          ? t("检测到来自外部链接的 Skill 导入请求，确认后会添加仓库源并尝试安装指定 Skill。")
          : t("检测到来自外部链接的 Skill 仓库导入请求，确认后会添加到本地 Skill 仓库源列表。")
        : t("检测到来自外部链接的系统提示词导入请求，确认后会保存到本地提示词预设库。");

  const noMcpWrites = request.kind === "mcp" && !request.items.some(item =>
    mcpAgents.some(agent => !mcpSkipReason(item, agent)),
  );
  const confirmDisabled = busy || noMcpWrites;

  const handleConfirm = () => {
    if (confirmDisabled) return;
    if (request.kind === "mcp") {
      onConfirm({ agents: mcpAgents });
      return;
    }
    if (request.kind === "prompt") {
      onConfirm({
        agents: promptAgents,
        applyPrompt: promptAgents.length > 0,
      });
      return;
    }
    onConfirm({});
  };

  return (
    <div className="modal-backdrop" {...backdropProps}>
      <div className="modal-card provider-import-modal confirm-modal" {...dialogProps}>
        <div className="modal-head">
          <div>
            <h2 id={titleId}>{title}</h2>
            <p>{subtitle}</p>
          </div>
          <button
            aria-label={t("关闭")}
            className="toast-close"
            disabled={busy}
            onClick={close}
            type="button"
          >
            ×
          </button>
        </div>

        <div className="confirm-modal-body space-y-3">
          {request.kind === "mcp" ? (
            <>
              <div className="space-y-2">
                {request.items.map((item) => {
                  const isHttp = item.transport === "http" || item.transport === "sse";
                  const endpoint = isHttp ? item.url || t("未填写") : formatMcpCommand(item) || t("未填写");
                  return (
                    <div
                      className="rounded-lg border border-border bg-secondary/40 p-3 space-y-2"
                      key={item.id}
                    >
                      <div className="flex items-center justify-between gap-2">
                        <strong className="text-[13px] font-semibold text-foreground break-all">
                          {item.id}
                        </strong>
                        <span className="shrink-0 rounded-md border border-border bg-card px-2 py-0.5 font-mono text-[11px] uppercase text-muted-foreground">
                          {item.transport || (isHttp ? "http" : "stdio")}
                        </span>
                      </div>

                      <div className="space-y-1">
                        <div className="text-[11px] text-muted-foreground">
                          {isHttp ? t("服务地址") : t("启动命令")}
                        </div>
                        <code className="block select-text break-all rounded-md border border-border/70 bg-background/70 px-2.5 py-1.5 font-mono text-[12px] text-foreground">
                          {endpoint}
                        </code>
                      </div>

                      {item.envKeys.length > 0 ? (
                        <div className="flex flex-wrap items-center gap-1.5 text-[11.5px] text-muted-foreground">
                          <span>{t("环境变量（仅展示键名）：")}</span>
                          {item.envKeys.map((key) => (
                            <code
                              className="rounded border border-border bg-card px-1.5 py-0.5 font-mono text-[11px] text-foreground"
                              key={key}
                            >
                              {key}
                            </code>
                          ))}
                        </div>
                      ) : null}

                      {item.headerKeys.length > 0 ? (
                        <div className="flex flex-wrap items-center gap-1.5 text-[11.5px] text-muted-foreground">
                          <span>{t("HTTP 请求头（仅展示键名）：")}</span>
                          {item.headerKeys.map((key) => (
                            <code
                              className="rounded border border-border bg-card px-1.5 py-0.5 font-mono text-[11px] text-foreground"
                              key={key}
                            >
                              {key}
                            </code>
                          ))}
                        </div>
                      ) : null}

                      {item.advancedKeys?.length ? (
                        <div className="break-words text-[12px] text-muted-foreground">
                          {t("其他配置字段")} · {item.advancedKeys.join(t("、"))}
                        </div>
                      ) : null}

                      {MCP_TARGET_AGENTS.filter(agent => mcpAgents.includes(agent.id)).map(agent => (
                        <div className="text-[12px] text-foreground" key={agent.id}>
                          <strong>{agent.label}</strong> · {mcpEffect(request, item, agent.id)}
                        </div>
                      ))}

                      {item.warnings.length > 0 ? (
                        <div
                          className="rounded-md border border-border bg-card/80 px-2.5 py-2 space-y-1"
                          role="note"
                        >
                          {item.warnings.map((warning, index) => (
                            <div
                              className="flex items-start gap-1.5 text-[12px] text-muted-foreground"
                              key={`${item.id}-warn-${index}`}
                            >
                              <TriangleAlert
                                aria-hidden="true"
                                className="mt-0.5 h-3.5 w-3.5 shrink-0"
                                style={{ color: "hsl(var(--status-warning))" }}
                              />
                              <span className="break-words">{t(warning)}</span>
                            </div>
                          ))}
                        </div>
                      ) : null}
                    </div>
                  );
                })}
              </div>

              <div className="rounded-lg border border-border bg-secondary/30 p-3 space-y-2">
                <div className="text-[12.5px] font-medium text-foreground">
                  {t("导入到以下 Agent")}
                </div>
                <div className="flex flex-wrap gap-3">
                  {MCP_TARGET_AGENTS.map((agent) => {
                    const checked = mcpAgents.includes(agent.id);
                    return (
                      <label
                        className="inline-flex cursor-pointer items-center gap-1.5 text-[12.5px] text-foreground"
                        key={agent.id}
                      >
                        <input
                          checked={checked}
                          disabled={busy || retry}
                          onChange={(event) => {
                            const nextChecked = event.target.checked;
                            setMcpAgents((current) =>
                              toggleAgentInList(current, agent.id, nextChecked),
                            );
                          }}
                          type="checkbox"
                        />
                        <span>{agent.label}</span>
                      </label>
                    );
                  })}
                </div>
                {noMcpWrites ? (
                  <p className="m-0 text-[12px]" style={{ color: "hsl(var(--status-warning))" }}>
                    {mcpAgents.length === 0 ? t("请至少选择一个目标 Agent。") : t("所选 Agent 没有可导入的 MCP 配置，请更换目标。")}
                  </p>
                ) : null}
                {retry && <p className="m-0 text-[12px] text-muted-foreground">
                  {t("重试只写入未完成的目标。取消将放弃剩余导入，保留已写入的配置。")}
                </p>}
              </div>

              <div className="hint-line" role="note">
                {t("安全提示：本地 stdio MCP 会以本机权限运行上方命令，远程 HTTP MCP 会向目标地址发送上下文。请确认来源可信后再导入，敏感环境变量与请求头值不会在此明文展示。")}
              </div>
            </>
          ) : null}

          {request.kind === "skill" ? (
            <>
              <div className="metric-list">
                <Metric label={t("GitHub 仓库")} value={request.repo || `${request.owner}/${request.name}`} />
                <Metric label={t("分支")} value={request.branch || "main"} />
                {request.subdir ? <Metric label={t("子目录")} value={request.subdir} /> : null}
                {request.skillId ? <Metric label={t("指定 Skill")} value={request.skillId} /> : null}
              </div>
              <div className="hint-line" role="note">
                {t("安全提示：Skill 内容会在对话中作为指令或脚本提供给 AI 执行。请确认该 GitHub 仓库来源可信后再添加；导入不会自动修改已安装的其他 Skill。")}
              </div>
            </>
          ) : null}

          {request.kind === "prompt" ? (
            <>
              <div className="metric-list">
                <Metric label={t("预设名称")} value={request.name || t("未命名预设")} />
                {request.description ? <Metric label={t("简介")} value={request.description} /> : null}
                {request.tags.length > 0 ? (
                  <Metric label={t("标签")} value={request.tags.join("、")} />
                ) : null}
              </div>

              <div className="space-y-1.5">
                <div className="text-[12px] font-medium text-muted-foreground">
                  {t("提示词内容预览")}
                </div>
                <pre className="m-0 max-h-48 overflow-y-auto whitespace-pre-wrap break-words select-text rounded-lg border border-border bg-secondary/40 p-3 font-mono text-[12px] leading-relaxed text-foreground">
                  {request.content}
                </pre>
              </div>

              <div className="rounded-lg border border-border bg-secondary/30 p-3 space-y-2">
                <div className="text-[12.5px] font-medium text-foreground">
                  {t("保存后同时应用到以下 Agent")}
                </div>
                <div className="flex flex-wrap gap-3">
                  {PROMPT_TARGET_AGENTS.map((agent) => {
                    const checked = promptAgents.includes(agent.id);
                    return (
                      <label
                        className="inline-flex cursor-pointer items-center gap-1.5 text-[12.5px] text-foreground"
                        key={agent.id}
                      >
                        <input
                          checked={checked}
                          disabled={busy}
                          onChange={(event) => {
                            const nextChecked = event.target.checked;
                            setPromptAgents((current) =>
                              toggleAgentInList(current, agent.id, nextChecked),
                            );
                          }}
                          type="checkbox"
                        />
                        <span>{agent.label}</span>
                      </label>
                    );
                  })}
                </div>
                <p className="m-0 text-[12px] text-muted-foreground">
                  {t("不勾选时仅保存到本地预设库，不会修改任何 Agent 的提示词文件。")}
                </p>
              </div>

              <div className="hint-line" role="note">
                {t("安全提示：应用到目标 Agent 时只会更新 Codex++ 托管段落，并自动备份原文件，保留你自写的提示词内容。")}
              </div>
            </>
          ) : null}
        </div>

        <div className="app-dialog-actions">
          <Button disabled={busy} onClick={close} variant="secondary">{t("取消")}</Button>
          <Button aria-busy={busy} disabled={confirmDisabled} onClick={handleConfirm}>
            {busy ? (
              <Loader2 aria-hidden="true" className="h-4 w-4 animate-spin" />
            ) : (
              <Download className="h-4 w-4" />
            )}
            {busy ? t("正在导入…") : retry ? t("重试导入") : t("确认导入")}
          </Button>
        </div>
      </div>
    </div>
  );
}
