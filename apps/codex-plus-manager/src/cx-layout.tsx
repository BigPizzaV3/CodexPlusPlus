/**
 * 页面骨架（参照 Cursor 的 Customize / 设置页）。所有页面都用这几块拼，不再各写各的卡片和表格。
 *
 * - `CxToolbar`：搜索框 + 右侧主操作；可选一排筛选胶囊（`CxFilters`）。
 * - `CxSection`：卡片外面的小标题（「已连接 2」），右侧可放次要操作。
 * - `CxCard` + `CxRow`：一张卡片里一行一项，行间细线；左边图标、标题（+ 小标签）、一行说明，右边控件。
 * - `CxAddRow`：卡片样式的「+ 新建…」一行，放在列表末尾。
 * - `CxBanner`：顶部一条提示（带图标、说明、两个按钮），用来替代大段警告。
 * - `CxStats`：一排数字（调用、成功率…），不再用彩色仪表板。
 * - `CxEmpty`：卡片里的空状态。
 *
 * 样式在 cursor-ui.css 的「页面骨架」一节。
 */
import type { CSSProperties, ReactNode } from "react";
import { Plus, Search, X } from "lucide-react";
import { t } from "./i18n";

export function CxToolbar({ query, onQuery, placeholder, searchActions, children }: {
  query?: string;
  onQuery?: (value: string) => void;
  placeholder?: string;
  searchActions?: ReactNode;
  /** 右侧操作（主按钮放最后）。 */
  children?: ReactNode;
}) {
  const search = onQuery ? (
        <label className="cx-search">
          <Search aria-hidden="true" />
          <input aria-label={placeholder} onChange={(event) => onQuery(event.currentTarget.value)} placeholder={placeholder} value={query ?? ""} />
          {query ? (
            <button aria-label={t("清除搜索")} className="cx-search-clear" onClick={() => onQuery("")} type="button">
              <X aria-hidden="true" />
            </button>
          ) : null}
        </label>
  ) : <span className="cx-toolbar-spacer" />;
  return (
    <div className="cx-toolbar">
      {searchActions ? <div className="cx-toolbar-search">{search}{searchActions}</div> : search}
      {children ? <div className="cx-toolbar-actions">{children}</div> : null}
    </div>
  );
}

/** 列表页的一行筛选：左边分段、中间搜索（可选）、右边小工具；`value` 为当前选中项。 */
export function CxFilters<T extends string>({ items, value, onChange, label, search, trailing }: {
  items: Array<{ id: T; label: ReactNode; count?: number; icon?: ReactNode }>;
  value: T;
  onChange: (value: T) => void;
  label: string;
  search?: ReactNode;
  trailing?: ReactNode;
}) {
  return (
    <div className="cx-filters">
      <nav aria-label={label} className="tp-tabs cx-pills" role="tablist">
        {items.map((item) => (
          <button aria-selected={item.id === value} data-active={item.id === value} key={item.id} onClick={() => onChange(item.id)} role="tab" type="button">
            {item.icon}
            {item.label}
            {item.count !== undefined ? <span className="cx-pill-count">{item.count}</span> : null}
          </button>
        ))}
      </nav>
      {search ? <div className="cx-filters-search">{search}</div> : null}
      {trailing ? <div className="cx-filters-trailing">{trailing}</div> : null}
    </div>
  );
}

export function CxSection({ title, count, aside, children, id, className = "" }: {
  title?: ReactNode;
  count?: number;
  aside?: ReactNode;
  children: ReactNode;
  id?: string;
  className?: string;
}) {
  return (
    <section className={`cx-section ${className}`.trim()} id={id}>
      {title || aside ? (
        <header className="cx-section-head">
          {title ? <h2>{title}{count !== undefined ? <span className="cx-section-count">{count}</span> : null}</h2> : <span />}
          {aside ? <div className="cx-section-aside">{aside}</div> : null}
        </header>
      ) : null}
      {children}
    </section>
  );
}

export function CxCard({ children, className = "" }: { children: ReactNode; className?: string }) {
  return <div className={`cx-card ${className}`.trim()}>{children}</div>;
}

export function CxRow({ icon, title, badges, detail, aside, children, onClick, muted = false, selected = false, className = "", tooltip, handle, rowRef, style, dragging }: {
  icon?: ReactNode;
  title: ReactNode;
  badges?: ReactNode;
  detail?: ReactNode;
  /** 右侧辅助读数（额度、Key 预览、倍率、余额等），右对齐排在右侧控件左边，仍属于整行可点区。 */
  aside?: ReactNode;
  /** 右侧控件：开关、按钮、下拉、箭头。 */
  children?: ReactNode;
  /** 整行可点（打开详情）；右侧控件自己的点击要 stopPropagation。 */
  onClick?: () => void;
  muted?: boolean;
  selected?: boolean;
  className?: string;
  tooltip?: string;
  /** 拖动排序的把手（见 SortableRows），悬停时出现在行最左边。 */
  handle?: ReactNode;
  rowRef?: (node: HTMLDivElement | null) => void;
  style?: CSSProperties;
  dragging?: boolean;
}) {
  const body = (
    <>
      {icon ? <span className="cx-row-icon">{icon}</span> : null}
      <span className="cx-row-copy">
        <span className="cx-row-title">
          <strong>{title}</strong>
          {badges}
        </span>
        {detail ? <span className="cx-row-detail">{detail}</span> : null}
      </span>
      {aside ? <span className="cx-row-aside">{aside}</span> : null}
    </>
  );
  return (
    <div className={`cx-row ${onClick ? "cx-row-clickable" : ""} ${className}`.trim()} data-dragging={dragging || undefined} data-muted={muted || undefined} data-selected={selected || undefined} ref={rowRef} style={style} title={tooltip}>
      {handle}
      {onClick ? (
        <button className="cx-row-main" onClick={onClick} type="button">{body}</button>
      ) : (
        <div className="cx-row-main">{body}</div>
      )}
      {children ? <div className="cx-row-controls">{children}</div> : null}
    </div>
  );
}

/** 行标题旁的小标签（「User」「HTTP」「已过期」）；tone 只有中性、成功、警告、危险四种。 */
export function CxBadge({ children, tone = "neutral", title }: { children: ReactNode; tone?: "neutral" | "ok" | "warn" | "danger"; title?: string }) {
  return <span className="cx-badge" data-tone={tone} title={title}>{children}</span>;
}

/** 图标右下角的状态点（已连接 = 绿）。 */
export function CxStatusIcon({ children, tone }: { children: ReactNode; tone?: "ok" | "warn" | "danger" | "off" }) {
  return (
    <span className="cx-status-icon">
      {children}
      {tone ? <i data-tone={tone} /> : null}
    </span>
  );
}

export function CxAddRow({ title, detail, onClick, disabled }: { title: ReactNode; detail?: ReactNode; onClick: () => void; disabled?: boolean }) {
  return (
    <button className="cx-add-row" disabled={disabled} onClick={onClick} type="button">
      <span className="cx-add-row-icon"><Plus aria-hidden="true" /></span>
      <span className="cx-row-copy">
        <span className="cx-row-title"><strong>{title}</strong></span>
        {detail ? <span className="cx-row-detail">{detail}</span> : null}
      </span>
    </button>
  );
}

export function CxBanner({ icon, title, detail, children, tone = "info" }: {
  icon?: ReactNode;
  title: ReactNode;
  detail?: ReactNode;
  children?: ReactNode;
  tone?: "info" | "ok" | "warn";
}) {
  return (
    <div className="cx-banner" data-tone={tone}>
      {icon ? <span className="cx-banner-icon">{icon}</span> : null}
      <span className="cx-row-copy">
        <span className="cx-row-title"><strong>{title}</strong></span>
        {detail ? <span className="cx-row-detail">{detail}</span> : null}
      </span>
      {children ? <div className="cx-banner-actions">{children}</div> : null}
    </div>
  );
}

export function CxStats({ items }: { items: Array<{ label: ReactNode; value: ReactNode; hint?: ReactNode; hintTitle?: string; tone?: "ok" | "warn" | "danger" }> }) {
  return (
    <div className="cx-stats" style={{ gridTemplateColumns: `repeat(${Math.max(items.length, 1)}, minmax(0, 1fr))` }}>
      {items.map((item, index) => {
        const hintTitle = item.hintTitle ?? (typeof item.hint === "string" ? item.hint : undefined);
        return (
          <div className="cx-stat" key={index}>
            <span className="cx-stat-label">{item.label}</span>
            <strong className="cx-stat-value" data-tone={item.tone}>{item.value}</strong>
            {item.hint ? <span className="cx-stat-hint" title={hintTitle}>{item.hint}</span> : null}
          </div>
        );
      })}
    </div>
  );
}

/** 占位用的几行：和真实的行（CxRow）一样高，图标格 + 标题条 + 说明条。只是形状，不给读屏。 */
function SkeletonRows({ rows }: { rows: number }) {
  return (
    <>
      {Array.from({ length: rows }, (_, index) => (
        <div aria-hidden="true" className="cx-row cx-loading-row" key={index}>
          <div className="cx-row-main">
            <span className="cx-row-icon cx-skeleton" />
            <span className="cx-row-copy">
              <span className="cx-skeleton cx-skeleton-title" />
              <span className="cx-skeleton cx-skeleton-detail" />
            </span>
          </div>
        </div>
      ))}
    </>
  );
}

/**
 * 数据还没到时的占位，放在卡片里：几行和真实的行一样高的灰色条块，内容到了高度不跳。
 * 以前这种地方是一行「正在读取…」，数据一到整块突然撑开。`label` 只给读屏用，不显示。
 */
export function CxLoading({ label, rows = 3 }: { label?: string; rows?: number }) {
  return (
    <div aria-busy="true" aria-label={label ?? t("读取中…")} className="cx-loading" role="status">
      <SkeletonRows rows={rows} />
    </div>
  );
}

/**
 * 整页的占位（页面代码还在加载，见 lazy-page.tsx）：一张单行卡片，下面一个带标题的分区、三行，
 * 和多数页面「顶部一张卡 + 列表」的形状接近。
 */
export function CxPageSkeleton() {
  return (
    <div aria-busy="true" aria-label={t("读取中…")} className="cx-page cx-page-skeleton" role="status">
      <section className="cx-section">
        <div className="cx-card"><SkeletonRows rows={1} /></div>
      </section>
      <section className="cx-section">
        <header aria-hidden="true" className="cx-section-head"><span className="cx-skeleton cx-skeleton-heading" /></header>
        <div className="cx-card"><SkeletonRows rows={3} /></div>
      </section>
    </div>
  );
}

export function CxEmpty({ title, detail, children }: { title: ReactNode; detail?: ReactNode; children?: ReactNode }) {
  return (
    <div className="cx-empty">
      <strong>{title}</strong>
      {detail ? <span>{detail}</span> : null}
      {children ? <div className="cx-empty-actions">{children}</div> : null}
    </div>
  );
}
