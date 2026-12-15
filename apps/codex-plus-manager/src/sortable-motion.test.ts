import assert from "node:assert/strict";
import test from "node:test";
import { transformSync } from "esbuild";
import { CSS } from "@dnd-kit/utilities";
import { createElement } from "react";
import { appDeclarationSource } from "./app-source.test-helper.ts";
import { find, gatewayUI } from "./gateway-ui.test-helper.ts";

const transform = { x: 6, y: 18, scaleX: 1, scaleY: 1 };
const transition = "transform 180ms linear";

test("直连页使用的 SortableRows 在拖动时跟手，松手后恢复过渡", () => {
  const state = { transform, transition, isDragging: true };
  const ui = gatewayUI(undefined, { sortable: ({ id }) => { assert.equal(id, "provider"); return state; } });
  const list = ui.mount(ui.SortableRows, {
    items: [{ id: "provider" }], getId: (item: { id: string }) => item.id,
    renderRow: (_item: unknown, props: any) => createElement("div", { style: props.style }),
  });
  const row = ui.mount(find(list(), p => p.id === "provider" && p.render));
  const style = () => find(row(), p => p.style).props.style;
  assert.equal(style().transform, CSS.Translate.toString(transform));
  assert.equal(style().transition, undefined);
  state.isDragging = false;
  assert.equal(style().transition, transition);
});

test("模型行绑定稳定 ID，拖动禁用过渡，落位优先使用排序器的过渡", () => {
  // 组件没有对外导出；执行其 TSX，不要求源码使用特定变量名和三元表达式。
  const source = appDeclarationSource("SortableModelWindowEntry");
  const { code } = transformSync(source, { loader: "tsx", jsxFactory: "createElement" });
  const state = { transform, isDragging: true, transition: undefined as string | undefined };
  const useSortable = ({ id }: { id: string }) => { assert.equal(id, "row-1"); return state; };
  const render = new Function("CSS", "createElement", "useSortable", `${code}\nreturn SortableModelWindowEntry;`)(CSS, createElement, useSortable);
  const style = () => render({ id: "row-1", children: () => null }).props.style;
  assert.equal(style().transform, CSS.Transform.toString(transform));
  assert.equal(style().transition, "none");
  state.isDragging = false;
  assert.equal(style().transition, "transform 200ms ease");
  state.transition = transition;
  assert.equal(style().transition, transition);
});
