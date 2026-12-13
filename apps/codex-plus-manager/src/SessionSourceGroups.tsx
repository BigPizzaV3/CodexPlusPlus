import { Check, Copy, Filter, History, Info, Pencil } from "lucide-react";
import { CxBanner } from "./cx-layout";
import { Menu, MenuItem, MenuSeparator, PageButton } from "./ManagementPages";
import { t, tf } from "./i18n";
import type { SessionSourceGroupSummary } from "./management-model";

export function sessionSourceLabel(summary: SessionSourceGroupSummary): string {
  if (summary.kind === "unknown") return t("未知来源");
  if (summary.kind === "rule" && summary.label !== summary.ruleValue) return summary.label;
  return compactSessionSource(summary.originator || summary.sourceDisplay || summary.label);
}

export function compactSessionSource(value: string): string {
  const shorten = (text: string) => {
    const chars = Array.from(text);
    return chars.length > 48 ? `${chars.slice(0, 47).join("")}…` : text;
  };
  const typeName = (type: string) => {
    switch (type) {
      case "subagent": return t("子代理");
      case "internal": return t("内部来源");
      case "custom": return t("自定义来源");
      default: return t("结构化来源");
    }
  };
  const structuredName = (type: string, child: unknown): string => {
    if (!["subagent", "internal", "custom"].includes(type)) return typeName(type);
    const name: unknown = child && typeof child === "object" && "other" in child && Object.hasOwn(child, "other") ? child.other : child;
    if (typeof name !== "string" || !name.trim() || /^\s*[{[]/.test(name)) return typeName(type);
    return type === "subagent" && name === "guardian" ? "Guardian" : shorten(name);
  };
  const prefixed = /^(subagent|internal|custom):\s*([\s\S]*)$/.exec(value);
  if (prefixed) {
    if (!/^[{[]/.test(prefixed[2])) return structuredName(prefixed[1], prefixed[2]);
    try { return structuredName(prefixed[1], JSON.parse(prefixed[2])); }
    catch { return typeName(prefixed[1]); }
  }
  if (/^\s*[{[]/.test(value)) {
    try {
      const parsed = JSON.parse(value);
      const entries = parsed && !Array.isArray(parsed) ? Object.entries(parsed) : [];
      if (entries.length === 1) return structuredName(entries[0][0], entries[0][1]);
    } catch {
      // 原值仍可在详情中查看，列表只显示简短类型。
    }
    return t("结构化来源");
  }
  return shorten(value);
}

export function sessionSourceType(summary: SessionSourceGroupSummary): string {
  if (summary.kind === "rule") return summary.ruleField === "originator" ? t("发起方规则") : t("来源类型规则");
  const value = summary.sourceDisplay || summary.source;
  return value ? compactSessionSource(value) : t("未记录来源类型");
}

export function sessionSourceSummaryFromKey(key: string): SessionSourceGroupSummary | undefined {
  try {
    const parsed: unknown = JSON.parse(key);
    if (!Array.isArray(parsed) || parsed.length !== 3) return undefined;
    const [kind, first, second] = parsed;
    if (kind === "auto" && (typeof first === "string" || first === null) && (typeof second === "string" || second === null)) {
      return { key, kind, count: 0, label: second || first || "", source: first, originator: second };
    }
    if (kind === "rule" && (first === "source" || first === "originator") && typeof second === "string") {
      return { key, kind, count: 0, label: second, ruleField: first, ruleValue: second };
    }
  } catch {
    // 配置来自后端校验过的键；异常值不显示内部键。
  }
  return undefined;
}

export function sessionSourceCaptions(summaries: SessionSourceGroupSummary[]): Map<string, string> {
  const buckets = new Map<string, SessionSourceGroupSummary[]>();
  for (const summary of summaries) {
    const key = JSON.stringify([sessionSourceLabel(summary), sessionSourceType(summary)]);
    const bucket = buckets.get(key) ?? [];
    bucket.push(summary);
    buckets.set(key, bucket);
  }
  const captions = new Map<string, string>();
  for (const bucket of buckets.values()) {
    bucket.sort((a, b) => a.key.localeCompare(b.key));
    bucket.forEach((summary, index) => {
      const type = sessionSourceType(summary);
      captions.set(summary.key, bucket.length > 1 ? `${type} #${index + 1}` : type);
    });
  }
  return captions;
}

function sourceIdentifiers(summary: SessionSourceGroupSummary): Array<[string, string]> {
  const fields: Array<[string, string]> = [];
  const originator = summary.kind === "rule" && summary.ruleField === "originator" ? summary.ruleValue : summary.originator;
  const source = summary.kind === "rule" && summary.ruleField === "source" ? summary.ruleValue : summary.source;
  if (originator) fields.push(["Originator", originator]);
  if (source) fields.push(["Source", source]);
  return fields;
}

export function sessionSourceCopyText(summary: SessionSourceGroupSummary): string {
  const fields = sourceIdentifiers(summary);
  return fields.length ? fields.map(([field, value]) => `${field} = ${value}`).join("\n") : summary.key;
}

export type SourceGroupActions = {
  onDetails?: () => void;
  onRule?: () => void;
  onRetention?: () => void;
  onFilter?: () => void;
  onCopy: () => void;
};

export function SessionSourceGroupMenu({ group, caption, onDetails, onRule, onRetention, onFilter, onCopy }: SourceGroupActions & {
  group: SessionSourceGroupSummary; caption: string;
}) {
  return <Menu label={tf("管理来源：{0} · {1}", [sessionSourceLabel(group), caption])}>
    {onRule ? <MenuItem onClick={onRule}><Pencil size={14} aria-hidden="true" />{t(group.kind === "rule" ? "编辑分组规则" : "创建分组规则")}</MenuItem> : null}
    {onRetention ? <MenuItem onClick={onRetention}><History size={14} aria-hidden="true" />{t("设置自动清理")}</MenuItem> : null}
    {onDetails ? <MenuItem onClick={onDetails}><Info size={14} aria-hidden="true" />{t("查看来源详情")}</MenuItem> : null}
    {group.kind !== "unknown" ? <MenuItem onClick={onCopy}><Copy size={14} aria-hidden="true" />{t("复制原始标识")}</MenuItem> : null}
    {onFilter ? <><MenuSeparator /><MenuItem onClick={onFilter}><Filter size={14} aria-hidden="true" />{t("仅看此来源")}</MenuItem></> : null}
  </Menu>;
}

export function SessionSourceDetails({ group, onRule, onRetention, onCopy, copied, copyFailed }: Pick<SourceGroupActions, "onRule" | "onRetention"> & {
  group: SessionSourceGroupSummary;
  onCopy: (key: string, value: string) => void;
  copied: string | null;
  copyFailed: string | null;
}) {
  const copyRow = (label: string, value: string) => {
    const key = `${group.key}:${label}`;
    return <div className="mg-session-source-identifier" key={label}>
      <dt>{label}</dt>
      <dd><code className="mg-session-source-value">{value}</code><button type="button" className="mg-icon-button" aria-label={tf("复制 {0}", [label])}
        title={copyFailed === key ? t("复制失败") : copied === key ? t("已复制") : tf("复制 {0}", [label])}
        onClick={() => onCopy(key, value)}>{copied === key ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}</button></dd>
    </div>;
  };
  return <section className="mg-session-source-details">
    <header><h3 className="mg-session-source-value">{sessionSourceLabel(group)}</h3>
      <p className="mg-muted">{sessionSourceType(group)} · {tf("{0} 个匹配会话", [group.count])}</p></header>
    {group.kind === "unknown" ? <p className="mg-muted">{t("未知来源受保护，不会自动清理。")}</p> : <>
      <dl>{sourceIdentifiers(group).map(([field, value]) => copyRow(field, value))}
        {copyRow(t("分组标识"), group.key)}</dl>
      {group.kind === "rule" ? <p className="mg-muted">{t("规则组只记录匹配字段；会话的完整来源原值可在会话详情中查看。")}</p> : null}
    </>}
    {copyFailed?.startsWith(`${group.key}:`) ? <div role="alert"><CxBanner tone="warn" title={t("复制失败")} /></div> : null}
    <div className="mg-session-retention-actions">
      {onRule ? <PageButton onClick={onRule}>{t(group.kind === "rule" ? "编辑分组规则" : "创建分组规则")}</PageButton> : null}
      {onRetention ? <PageButton onClick={onRetention}>{t("设置自动清理")}</PageButton> : null}
    </div>
  </section>;
}
