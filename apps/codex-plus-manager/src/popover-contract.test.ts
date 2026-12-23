import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import postcss from "postcss";
import ts from "typescript";
import * as registry from "./popover-layer.ts";

const read = (name: string) => readFileSync(new URL(name, import.meta.url), "utf8");
const hook = ts.transpileModule(read("./use-popover-layer.ts"), {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
}).outputText;

// 用真实的布局计算和单开注册表。只替代宿主事件、React 挂载和外层 Esc 栈。
function mount(id: string) {
  const listeners = new Map<string, EventListener>();
  const host = {
    addEventListener(type: string, listener: EventListener, options?: boolean | AddEventListenerOptions) {
      if (type === "pointerdown" || type === "scroll") assert.ok(options === true || (options && options.capture), type);
      listeners.set(type, listener);
    },
    removeEventListener(type: string, listener: EventListener) {
      assert.equal(listeners.get(type), listener);
      listeners.delete(type);
    },
  };
  const frame = new Map<number, () => void>();
  const win = { ...host, innerWidth: 800, innerHeight: 600,
    requestAnimationFrame: (fn: () => void) => { frame.set(1, fn); return 1; },
    cancelAnimationFrame: (key: number) => frame.delete(key),
  };
  const effects: (() => void | (() => void))[] = [];
  let escape!: () => void;
  let focused = false;
  let layout: registry.PopoverLayout | undefined;
  const changes: boolean[] = [];
  const react = {
    useId: () => id, useRef: (current: unknown) => ({ current }), useCallback: (fn: Function) => fn,
    useState: () => [layout, (next: registry.PopoverLayout) => { layout = next; }],
    useLayoutEffect: (fn: () => void) => effects.push(fn),
    useEffect: (fn: () => () => void) => effects.push(fn),
  };
  const modules: Record<string, unknown> = {
    react, "./popover-layer": registry,
    "./use-escape-layer": { useEscapeLayer: (open: boolean, fn: () => void) => { if (open) escape = fn; } },
  };
  const exports: Record<string, any> = {};
  new Function("exports", "require", "window", "document", hook)(exports, (name: string) => modules[name], win, {
    ...host, documentElement: { style: {} },
  });
  const render = () => exports.usePopoverLayer({ open: true, onOpenChange: (open: boolean) => changes.push(open) });
  const { rootRef, menuRef } = render();
  const rect = { top: 30, bottom: 50, left: 10, right: 110, width: 100, height: 20 };
  rootRef.current = { contains: (target: unknown) => target === "trigger", getBoundingClientRect: () => rect,
    querySelector: () => ({ focus: () => { focused = true; } }) };
  menuRef.current = { contains: (target: unknown) => target === "option", offsetHeight: 82, clientHeight: 80, scrollHeight: 80 };
  const cleanup = effects.map((effect) => effect());
  return {
    changes, rect, escape, focused: () => focused, style: () => render().menuStyle,
    send(type: string, target = "outside") {
      const listener = listeners.get(type);
      assert.ok(listener, type);
      listener({ target } as unknown as Event);
    },
    paint() { const callback = frame.get(1); assert.ok(callback); frame.clear(); callback(); },
    unmount() {
      for (const dispose of cleanup) dispose?.();
      assert.equal(listeners.size, 0);
      assert.equal(frame.size, 0);
    },
  };
}

for (const event of ["pointerdown", "focusin"]) {
  test(`${event} 在触发器和菜单内保持打开，移到外面无需 blur 就能关闭`, () => {
    const layer = mount(event);
    layer.send(event, "trigger");
    layer.send(event, "option");
    assert.deepEqual(layer.changes, []);
    layer.send(event);
    assert.deepEqual(layer.changes, [false]);
    layer.unmount();
    assert.equal(registry.openPopoverCount(), 0);
  });
}

test("第二个下拉打开后卸载旧菜单不影响新菜单，Esc 关闭并还焦点", () => {
  const first = mount("first");
  const next = mount("next");
  assert.deepEqual(first.changes, [false]);
  first.unmount();
  assert.equal(registry.openPopoverCount(), 1);
  assert.deepEqual(next.changes, []);
  next.escape();
  assert.deepEqual(next.changes, [false]);
  assert.ok(next.focused());
  next.unmount();
  assert.equal(registry.openPopoverCount(), 0);
});

test("固定菜单跟随触发器，滚出视口关闭，卸载取消待执行的定位", () => {
  const layer = mount("scroll");
  const initial = layer.style();
  assert.equal(initial.position, "fixed");
  assert.equal(initial.left, 10);
  assert.equal(initial.width, 100);
  Object.assign(layer.rect, { top: 40, bottom: 60 });
  layer.send("resize");
  layer.paint();
  assert.equal(layer.style().top, initial.top + 10);
  assert.deepEqual(layer.changes, []);
  Object.assign(layer.rect, { top: -40, bottom: -20 });
  layer.send("scroll");
  layer.paint();
  assert.deepEqual(layer.changes, [false]);
  layer.send("scroll");
  layer.unmount();
});

// 真实模拟 React hook 槽位与同步 useLayoutEffect 重渲染链：
// 若 setLayout 导致无限同步重渲染，超过 50 层直接抛出与 React #185 相同的错误。
function mountSyncCommitHarness(
  id: string,
  measureMenu: (style: Record<string, unknown>) => { offsetHeight: number; clientHeight: number; scrollHeight: number },
) {
  const listeners = new Map<string, EventListener>();
  const host = {
    addEventListener(type: string, listener: EventListener) { listeners.set(type, listener); },
    removeEventListener(type: string) { listeners.delete(type); },
  };
  const frames = new Map<number, () => void>();
  const win = {
    ...host,
    innerWidth: 800,
    innerHeight: 600,
    requestAnimationFrame: (fn: () => void) => { frames.set(1, fn); return 1; },
    cancelAnimationFrame: (key: number) => frames.delete(key),
  };
  const slots: unknown[] = [];
  let cursor = 0;
  let dirty = false;
  let totalRenders = 0;
  let lastLayoutEffect: (() => void) | null = null;
  let lastEffectDeps: unknown[] | undefined;
  let effectCleanup: (() => void) | void;
  const pendingEffects: (() => void)[] = [];
  const depsChanged = (prev: unknown[] | undefined, next: unknown[] | undefined) => {
    if (!prev || !next || prev.length !== next.length) return true;
    return next.some((item, index) => !Object.is(item, prev[index]));
  };
  const react = {
    useId: () => id,
    useRef: (initial: unknown) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = { current: initial };
      return slots[index];
    },
    useCallback: (fn: Function) => {
      cursor++;
      return fn;
    },
    useState: (initial: unknown) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = initial;
      const setState = (next: unknown) => {
        const value = typeof next === "function" ? (next as (prev: unknown) => unknown)(slots[index]) : next;
        if (!Object.is(slots[index], value)) {
          slots[index] = value;
          dirty = true;
        }
      };
      return [slots[index], setState];
    },
    useLayoutEffect: (fn: () => void) => {
      cursor++;
      lastLayoutEffect = fn;
    },
    useEffect: (fn: () => (() => void) | void, deps?: unknown[]) => {
      cursor++;
      if (depsChanged(lastEffectDeps, deps)) {
        lastEffectDeps = deps;
        pendingEffects.push(() => {
          effectCleanup?.();
          effectCleanup = fn();
        });
      }
    },
  };
  const modules: Record<string, unknown> = {
    react,
    "./popover-layer": registry,
    "./use-escape-layer": { useEscapeLayer() {} },
  };
  const exports: Record<string, any> = {};
  new Function("exports", "require", "window", "document", hook)(
    exports,
    (name: string) => modules[name],
    win,
    { ...host, documentElement: { style: {} } },
  );

  const rect = { top: 200, bottom: 230, left: 40, right: 140, width: 100, height: 30 };
  let latestResult: { rootRef: { current: unknown }; menuRef: { current: unknown }; menuStyle: Record<string, unknown> } | null = null;
  const commit = (open: boolean) => {
    let nested = 0;
    dirty = true;
    while (dirty) {
      nested += 1;
      if (nested > 50) throw new Error("Maximum update depth exceeded");
      dirty = false;
      cursor = 0;
      lastLayoutEffect = null;
      totalRenders += 1;
      const result = exports.usePopoverLayer({ open, onOpenChange() {}, minWidth: 180, maxHeight: 300 }) as {
        rootRef: { current: unknown };
        menuRef: { current: unknown };
        menuStyle: Record<string, unknown>;
      };
      latestResult = result;
      result.rootRef.current = {
        contains: () => false,
        getBoundingClientRect: () => rect,
        querySelector: () => null,
      };
      const styleSnapshot = result.menuStyle;
      result.menuRef.current = {
        contains: () => false,
        get offsetHeight() { return measureMenu(styleSnapshot).offsetHeight; },
        get clientHeight() { return measureMenu(styleSnapshot).clientHeight; },
        get scrollHeight() { return measureMenu(styleSnapshot).scrollHeight; },
      };
      const layoutEffect = lastLayoutEffect as (() => void) | null;
      layoutEffect?.();
    }
    while (pendingEffects.length) pendingEffects.shift()?.();
  };

  return {
    commit,
    rect,
    style: () => latestResult?.menuStyle ?? {},
    renders: () => totalRenders,
    send(type: string) { listeners.get(type)?.({} as Event); },
    paint(open: boolean) {
      const callback = frames.get(1);
      assert.ok(callback);
      frames.clear();
      callback();
      if (dirty) commit(open);
    },
    unmount() { effectCleanup?.(); },
  };
}

test("滚动条出现与消失导致高度乒乓振荡时不会触发无限重渲染 (#3716)", () => {
  // 模拟 Windows 下带长说明文字的下拉框：
  // - 首次未限宽时内容自然撑宽，scrollHeight 较小（140）；
  // - 限宽到 180 且 maxHeight <= 195 时出现垂直滚动条挤窄内容、文本多折一行，scrollHeight 涨到 216；
  // - maxHeight 放宽到 >= 216 后滚动条消失、文本缩回少一行，scrollHeight 落回 190；
  // 若无振荡守卫，192 ↔ 218 会在同步 useLayoutEffect 中无限乒乓触发 React #185。
  const harness = mountSyncCommitHarness("oscillate-scrollbar", (style) => {
    if (style.width === undefined) {
      return { offsetHeight: 142, clientHeight: 140, scrollHeight: 140 };
    }
    const maxHeight = typeof style.maxHeight === "number" ? style.maxHeight : 0;
    if (maxHeight <= 195) {
      return { offsetHeight: maxHeight, clientHeight: Math.max(0, maxHeight - 2), scrollHeight: 216 };
    }
    return { offsetHeight: 192, clientHeight: 190, scrollHeight: 190 };
  });
  harness.commit(true);
  assert.ok(harness.renders() <= 6, `渲染次数应快速收敛，实际 ${harness.renders()}`);
  assert.equal(harness.style().maxHeight, 218);
  harness.unmount();
  assert.equal(registry.openPopoverCount(), 0);
});

test("DPI 缩放或亚像素持续微幅抖动时达到同步测量上限即收敛 (#3716)", () => {
  let height = 160;
  const harness = mountSyncCommitHarness("drift-subpixel", () => {
    height += 1;
    return { offsetHeight: height + 2, clientHeight: height, scrollHeight: height };
  });
  harness.commit(true);
  assert.ok(harness.renders() <= 6, `持续漂移时应在上限内收敛，实际 ${harness.renders()}`);
  assert.equal(harness.style().position, "fixed");
  harness.unmount();
});

test("收敛后外部筛选渲染与窗口 resize 仍能正常重测高度与坐标 (#3716)", () => {
  let filtered = false;
  const harness = mountSyncCommitHarness("reopen-after-oscillate", (style) => {
    if (filtered) {
      return { offsetHeight: 90, clientHeight: 88, scrollHeight: 88 };
    }
    const maxHeight = typeof style.maxHeight === "number" ? style.maxHeight : 0;
    if (style.width === undefined || maxHeight <= 195) {
      return { offsetHeight: 182, clientHeight: 180, scrollHeight: 216 };
    }
    return { offsetHeight: 192, clientHeight: 190, scrollHeight: 190 };
  });
  harness.commit(true);
  assert.equal(harness.style().maxHeight, 218);
  const topBefore = harness.style().top as number;

  // 外部渲染（如筛选后选项变少）必须允许重新测量并收缩高度。
  filtered = true;
  harness.commit(true);
  assert.equal(harness.style().maxHeight, 90);

  // 窗口 resize 触发异步跟随也必须正常更新坐标。
  Object.assign(harness.rect, { top: 240, bottom: 270 });
  harness.send("resize");
  harness.paint(true);
  assert.equal(harness.style().top, topBefore + 40);
  harness.unmount();
});

// 检查同一个 portal 的目标和菜单属性，避免匹配到同文件其它弹层。
for (const [file, name, menu] of [
  ["AppSelect", "AppSelect", "app-select-menu-portal"],
  ["RelayEditor", "ModelReasoningLevelsCell", "relay-reasoning-menu"],
  ["WeixinPage", "SearchablePathPicker", "weixin-search-menu-portal"],
  ["WeixinPage", "SearchableWorkDirSourcePicker", "weixin-search-menu-portal"],
]) {
  test(`${name} 的列表挂在 body，使用统一的外点处理和定位`, () => {
    const source = ts.createSourceFile(`${file}.tsx`, read(`./${file}.tsx`), ts.ScriptTarget.Latest, true);
    const component = source.statements.find((node) => ts.isFunctionDeclaration(node) && node.name?.text === name);
    assert.ok(component);
    const calls: ts.CallExpression[] = [];
    const refs: string[] = [];
    function visit(node: ts.Node) {
      if (ts.isCallExpression(node)) calls.push(node);
      if (ts.isJsxAttribute(node) && node.name.getText() === "ref" && node.initializer) refs.push(node.initializer.getText());
      if (ts.isPropertyAccessExpression(node)) assert.notEqual(node.name.text, "relatedTarget");
      ts.forEachChild(node, visit);
    }
    visit(component);
    const hooks = calls.filter((call) => call.expression.getText() === "usePopoverLayer");
    assert.equal(hooks.length, 1);
    const binding = hooks[0].parent;
    assert.ok(ts.isVariableDeclaration(binding) && ts.isObjectBindingPattern(binding.name));
    const fields = new Map(binding.name.elements.map((item) => [(item.propertyName ?? item.name).getText(), item.name.getText()]));
    assert.ok(refs.includes(`{${fields.get("rootRef")}}`));
    assert.ok(!calls.some((call) => call.expression.getText() === "document.addEventListener" && ts.isStringLiteral(call.arguments[0]) && call.arguments[0].text === "pointerdown"));
    const portal = calls.find((call) => call.expression.getText() === "createPortal");
    assert.equal(portal?.arguments[1].getText(), "document.body");
    const list = portal?.arguments[0];
    assert.ok(list && ts.isJsxElement(list));
    const attrs = new Map(list.openingElement.attributes.properties.filter(ts.isJsxAttribute).map((attr) => [attr.name.getText(), attr.initializer?.getText()]));
    assert.ok(attrs.get("className")?.includes(menu));
    if (name === "ModelReasoningLevelsCell") assert.ok(attrs.get("className")?.includes("app-select-menu-portal"));
    assert.equal(attrs.get("ref"), `{${fields.get("menuRef")}}`);
    assert.equal(attrs.get("style"), `{${fields.get("menuStyle")}}`);
  });
}

test("两种 Portal 都限制在视口内，字号脱离原单元格仍然生效", () => {
  const styles = postcss.parse(read("./styles.css"));
  function value(selector: string, property: string) {
    let result: string | undefined;
    styles.walkRules((rule) => {
      if (rule.selectors.includes(selector)) rule.walkDecls(property, (decl) => { result = decl.value; });
    });
    return result;
  }
  for (const selector of [".app-select-menu-portal", ".weixin-search-menu-portal"]) {
    assert.equal(value(selector, "z-index"), "240");
    assert.equal(value(selector, "max-width"), "calc(100vw - 16px)");
  }
  for (const selector of [".relay-reasoning-menu", ".app-select-menu.text-xs"]) {
    assert.equal(value(`${selector} .app-select-option`, "font-size"), "var(--fs-small)");
  }
});
