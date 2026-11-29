/**
 * 供应商列表的拖动排序（#3332 跟进）：一组 CxRow 可以按住左侧把手上下拖。
 * 顺序就是本地服务按模型选供应商、自动组依次尝试的顺序；直连列表里是供应商的排列顺序。
 *
 * 拖动用 dnd-kit：按住把手稍微一动（4px）才算拖，单击行照样打开；键盘可用空格 + 方向键。
 * 松手后先按新顺序显示，`onReorder` 提交完（成功或失败）再交回上层的数据。
 */
import { useEffect, useState, type CSSProperties, type ReactNode } from "react";
import { closestCenter, DndContext, KeyboardSensor, PointerSensor, useSensor, useSensors, type DragEndEvent } from "@dnd-kit/core";
import { SortableContext, sortableKeyboardCoordinates, useSortable, verticalListSortingStrategy } from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { GripVertical } from "lucide-react";
import { t } from "@/i18n";

/** 交给每一行的拖动属性：原样传给 CxRow。 */
export type SortableRowProps = {
  handle: ReactNode;
  rowRef: (node: HTMLDivElement | null) => void;
  style: CSSProperties;
  dragging: boolean;
};

function SortableRow({ id, title, render }: { id: string; title: string; render: (props: SortableRowProps) => ReactNode }) {
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({ id });
  const handle = (
    <span {...attributes} {...listeners} aria-label={t("拖动排序")} className="cx-row-grip" title={title}>
      <GripVertical aria-hidden="true" />
    </span>
  );
  return (
    <>
      {render({
        handle,
        rowRef: setNodeRef,
        // 拖着的那一行不加过渡，免得跟不上指针；其余行松手时滑到新位置。
        style: { transform: CSS.Translate.toString(transform), transition: isDragging ? undefined : transition, position: "relative", zIndex: isDragging ? 2 : undefined },
        dragging: isDragging,
      })}
    </>
  );
}

export function SortableRows<T>({
  items,
  getId,
  renderRow,
  onReorder,
  title = t("拖动排序"),
}: {
  items: T[];
  getId: (item: T) => string;
  renderRow: (item: T, props: SortableRowProps) => ReactNode;
  /** 新顺序（只含这一组的 id）。 */
  onReorder: (ids: string[]) => Promise<unknown> | void;
  title?: string;
}) {
  const [pending, setPending] = useState<string[] | null>(null);
  const [dragging, setDragging] = useState(false);
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 4 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );
  useEffect(() => {
    document.body.classList.toggle("gw-sorting", dragging);
    return () => document.body.classList.remove("gw-sorting");
  }, [dragging]);
  const ids = items.map(getId);
  const ordered = pending
    ? pending.map((id) => items.find((item) => getId(item) === id)).filter((item): item is T => item !== undefined)
    : items;
  // 提交中有行增删时（别处改了列表），不再套用旧的临时顺序。
  const shown = pending && ordered.length === items.length ? ordered : items;
  const finish = (event: DragEndEvent) => {
    setDragging(false);
    const current = shown.map(getId);
    const from = current.indexOf(String(event.active.id));
    const to = current.indexOf(String(event.over?.id ?? ""));
    if (from < 0 || to < 0 || from === to) return;
    const next = current.slice();
    next.splice(from, 1);
    next.splice(to, 0, current[from]);
    setPending(next);
    void Promise.resolve(onReorder(next)).finally(() => setPending(null));
  };
  return (
    <DndContext collisionDetection={closestCenter} onDragCancel={() => setDragging(false)} onDragEnd={finish} onDragStart={() => setDragging(true)} sensors={sensors}>
      <SortableContext items={pending ?? ids} strategy={verticalListSortingStrategy}>
        {shown.map((item) => (
          <SortableRow id={getId(item)} key={getId(item)} render={(props) => renderRow(item, props)} title={title} />
        ))}
      </SortableContext>
    </DndContext>
  );
}
