import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject/40-backend-settings.js", import.meta.url), "utf8");
const sort = source.slice(source.indexOf("  function installCodexPlusSidebarSort("), source.indexOf("  function syncCodexPlusSidebarCustomization("));

test("旧排序保留原生顺序，混排后隐藏、重现或新加入的入口不挤走其他项", () => {
  const order = new Function(`${sort}\nreturn codexPlusSidebarOrder;`)();
  const native = ["scheduled", "plugins"], extra = ["home", "tasks", "extensions", "sponsor"];
  assert.deepEqual(order(["extensions", "tasks", "home"], native, extra), [...native, "extensions", "tasks", "home", "sponsor"]);
  const mixed = ["tasks", "plugins", "home", "scheduled", "sponsor", "extensions"];
  assert.deepEqual(order(mixed, ["plugins"], extra), mixed);
  assert.deepEqual(order(mixed, [...native, "library"], extra), [...mixed, "library"]);
});

test("双向跨组拖动只在放下时保存；取消和键盘排序保持隐藏入口的位置", () => {
  let frame: () => void, cancel: (event: unknown) => void;
  const context = vm.createContext({
    document: { body: { append() {} } },
    window: { addEventListener(key: string, cb: typeof cancel) { if (key === "keydown") cancel = cb; }, removeEventListener() {} },
    requestAnimationFrame(cb: () => void) { frame = cb; return 1; }, cancelAnimationFrame() {},
    getComputedStyle: () => ({ rowGap: "1px" }),
  });
  vm.runInContext(sort, context);
  const order = ["plugins", "unavailable", "tasks", "scheduled", "home"];
  const rows = new Map(order.filter(id => id !== "unavailable").map(id => {
    const grip = { setPointerCapture() {}, setAttribute() {}, removeAttribute() {} };
    const style = { order: "" };
    return [id, { style, grip, querySelector: () => grip, offsetHeight: 30, dataset: {}, scrollIntoView() {},
      getBoundingClientRect: () => ({ top: Number(style.order) * 31, height: 30 }),
      classList: { add() {}, remove() {} }, removeAttribute() {},
      cloneNode: () => ({ removeAttribute() {}, querySelectorAll: () => [], dataset: {}, style: {}, remove() {} }),
    }];
  }));
  let writes = 0;
  context.installCodexPlusSidebarSort({ scrollTop: 0, getBoundingClientRect: () => ({ top: 0, bottom: 124 }) }, rows, order, () => writes++);
  const drag = (id: string, start: number, end: number, abort = false) => {
    const grip = rows.get(id)!.grip as Record<string, (event: unknown) => void>;
    const event = { button: 0, isPrimary: true, clientX: 220, clientY: start, stopPropagation() {}, stopImmediatePropagation() {}, preventDefault() {} };
    const before = writes;
    grip.onpointerdown(event);
    grip.onpointermove({ ...event, clientY: end });
    frame();
    assert.equal(writes, before);
    if (abort) cancel({ ...event, key: "Escape" });
    else grip.onpointerup({ ...event, clientY: end });
  };
  drag("plugins", 15, 108);
  assert.deepEqual(order, ["tasks", "unavailable", "scheduled", "home", "plugins"]);
  drag("home", 77, 15);
  drag("scheduled", 77, 15, true);
  assert.equal(writes, 2);
  assert.deepEqual(order, ["home", "unavailable", "tasks", "scheduled", "plugins"]);
  context.window.__codexPlusSidebarReorderKey({ target: rows.get("plugins")!.grip, key: "ArrowUp", preventDefault() {}, stopImmediatePropagation() {} });
  assert.deepEqual(order, ["home", "unavailable", "tasks", "plugins", "scheduled"]);
  assert.equal(writes, 3);
});
