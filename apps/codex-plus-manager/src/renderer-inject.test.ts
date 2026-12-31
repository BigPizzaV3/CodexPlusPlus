import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { readFile, readdir } from "node:fs/promises";
import ts from "typescript";
import { readAppSource } from "./app-source.test-helper.ts";

// 按产物主闭包的语法树取声明，避免依赖缩进、注释、相邻函数及分片边界。
const renderer = await readFile(new URL("../../../assets/inject/renderer-inject.js", import.meta.url), "utf8");

function rendererBody() {
  const file = ts.createSourceFile("renderer-inject.js", renderer, ts.ScriptTarget.Latest, true);
  assert.equal(file.statements.length, 1, "产物只能有一个主 IIFE");
  const [statement] = file.statements;
  assert.ok(ts.isExpressionStatement(statement) && ts.isCallExpression(statement.expression));
  let callee: ts.Expression = statement.expression.expression;
  while (ts.isParenthesizedExpression(callee)) callee = callee.expression;
  assert.ok((ts.isArrowFunction(callee) || ts.isFunctionExpression(callee)) && ts.isBlock(callee.body));
  return callee.body.statements;
}
const statements = rendererBody();
const declarations = new Map<string, ts.Statement>();
for (const statement of statements) {
  if (ts.isFunctionDeclaration(statement) && statement.name) declarations.set(statement.name.text, statement);
  if (ts.isVariableStatement(statement)) {
    for (const item of statement.declarationList.declarations) declarations.set(item.name.getText(), statement);
  }
}

function rendererSource(...names: string[]) {
  const nodes = names.map((name) => {
    const node = declarations.get(name);
    assert.ok(node, `产物缺少声明 ${name}`);
    return node;
  });
  return [...new Set(nodes)].sort((a, b) => a.pos - b.pos).map((node) => node.getText()).join("\n");
}

describe("composer slash skills placement", () => {
  it("places the skill bar below the composer when there is room and falls back above", async () => {
    const source = await readFile(
      new URL("../../../assets/inject/renderer-inject/96-composer-helpers.js", import.meta.url), "utf8",
    );
    assert.match(source, /bar\.style\.top = `\$\{Math\.max\(12, Math\.round\(rect\.bottom \+ 8\)\)\}px`/);
    assert.match(source, /bar\.style\.bottom = "auto"/);
    assert.match(source, /bar\.style\.overflowY = "auto"/);
    assert.match(source, /bar\.style\.bottom = `\$\{Math\.max\(12, Math\.round\(viewportHeight - rect\.top \+ 8\)\)\}px`/);
  });
});

describe("session more menu lifecycle", () => {
  async function runtime() {
    const source = await readFile(
      new URL("../../../assets/inject/renderer-inject/90-action-groups.js", import.meta.url), "utf8",
    );
    const menus: ReturnType<typeof fixture>[] = [];
    const timers = new Map<number, () => void>();
    let timerId = 0;
    let menuQueries = 0;
    const events = () => {
      const listeners = new Map<string, () => void>();
      return {
        listeners,
        addEventListener: (name: string, callback: () => void) => listeners.set(name, callback),
        removeEventListener: (name: string) => listeners.delete(name),
      };
    };
    function fixture() {
      const classes = new Set(["codex-session-more-open"]);
      const button = { expanded: "true", setAttribute: (_: string, value: string) => { button.expanded = value; } };
      const deleteButton = { dataset: { codexDeleteVersion: "7" } };
      const group = {
        ...events(), isConnected: true, hasDelete: true,
        dataset: { codexActionGroupVersion: "7", codexMoreMenuKey: "ext:export", codexInlineActionKey: "delete" },
        __codexSessionMoreMenu: null as unknown,
        querySelector: (selector: string) => selector === ".more-button" ? button
          : selector === '[data-codex-plus-row-action="delete"]' && group.hasDelete ? deleteButton : null,
        matches: () => false, remove: () => { group.isConnected = false; },
      };
      const row = {
        isConnected: true, dataset: {}, querySelectorAll: (selector?: string) => selector === "button" ? [] : [group],
        contains: (node: unknown) => node === group, classList: { remove: (name: string) => classes.delete(name) },
        addEventListener: () => {}, appendChild: (node: unknown) => { row.rebuilt = node; },
        rebuilt: null as unknown,
      };
      const menu = {
        ...events(), hidden: false, removed: false, isConnected: true, classes, row, group, button,
        __codexSessionMoreRow: row as typeof row | null,
        __codexSessionMoreGroup: group as typeof group | null,
        __codexSessionMoreCleanup: null as (() => void) | null,
        remove: () => { menu.removed = true; menu.isConnected = false; },
        matches: () => false, contains: () => false,
      };
      group.__codexSessionMoreMenu = menu;
      return menu;
    }
    const api = new Function("document", "window", "codexPlusSettings", "codexPlusBackendSettings",
      "moreMenuClass", "moreButtonClass", "buttonClass", "actionGroupClass", "exportButtonClass",
      "codexDeleteVersion", "codexActionGroupVersion", "actionGroupFromRow", "sessionRefFromRow",
      "codexPlusRegistry", "codexPlusExtensionItems", "HTMLElement", "actionButtonClass",
      "appendCodexPlusExtensionRowActions", "syncActionGroupLayout", "setTimeout",
      `${source.split(/^  function tryAttachButton\(/m)[0]}
       return { pruneSessionMoreMenus, pruneRemovedSessionActions, attachButton, closeSessionMoreMenus, installSessionMoreMenuAutoClose };`,
    )(
      {
        querySelectorAll: () => { menuQueries++; return menus.filter((menu) => !menu.removed); },
        activeElement: null, body: { appendChild: () => {} },
        createElement: () => ({
          dataset: {}, setAttribute: () => {}, removeAttribute: () => {}, appendChild: () => {},
          addEventListener: () => {}, removeEventListener: () => {},
        }),
      },
      {
        setTimeout: (callback: () => void) => {
          const id = ++timerId;
          timers.set(id, () => { timers.delete(id); callback(); });
          return id;
        },
        clearTimeout: (id: number) => timers.delete(id),
      },
      () => ({ sessionDelete: true, markdownExport: true }), { enhancementsEnabled: true },
      "more-menu", "more-button", "delete-button", "actions", "export-button", "7", "7",
      (row: { querySelectorAll: () => unknown[] }) => row.querySelectorAll()[0], () => ({ session_id: "thread-1" }),
      // 内置的删除（行内按钮）与导出（菜单项）都是注册进来的会话行操作。
      { rowActions: new Map([["export", { id: "export", label: "导出" }], ["delete", { id: "delete", label: "删除", placement: "inline" }]]) },
      (registry: Map<string, unknown>) => [...registry.values()], class {}, "action-button",
      () => {}, () => {}, () => 0,
    );
    return {
      ...api, timers, menuQueries: () => menuQueries,
      fixture: () => {
        const menu = fixture();
        menus.push(menu);
        return menu;
      },
    };
  }

  it("disposes detached owners and groups without removing connected or synchronously moved rows", async () => {
    const api = await runtime();
    const live = api.fixture();
    const detachedRow = api.fixture();
    const detachedGroup = api.fixture();
    const unrelatedGroup = api.fixture();
    const moved = api.fixture();
    detachedRow.row.isConnected = false;
    detachedGroup.group.isConnected = false;
    unrelatedGroup.row.contains = () => false;
    moved.row.isConnected = false;
    moved.row.isConnected = true;
    assert.equal(api.pruneSessionMoreMenus(), true);
    assert.equal(live.removed, false);
    assert.equal(moved.removed, false);
    for (const menu of [detachedRow, detachedGroup, unrelatedGroup]) {
      assert.equal(menu.removed, true);
      assert.equal(menu.hidden, true);
      assert.equal(menu.button.expanded, "false");
      assert.equal(menu.classes.has("codex-session-more-open"), false);
      assert.equal(menu.__codexSessionMoreRow, null);
      assert.equal(menu.__codexSessionMoreGroup, null);
      assert.equal(menu.group.__codexSessionMoreMenu, null);
    }
    assert.equal(api.pruneSessionMoreMenus(), false);
    assert.equal(live.removed, false);
  });

  it("only reuses action groups with a connected menu owned by the same row and group", async () => {
    const api = await runtime();
    const live = api.fixture();
    api.attachButton(live.row);
    assert.equal(live.group.isConnected, true);
    for (const damage of ["disposed", "menu-removed", "different-owner", "different-group"]) {
      const menu = api.fixture();
      if (damage === "disposed") {
        menu.row.isConnected = false;
        api.pruneSessionMoreMenus();
        menu.row.isConnected = true;
      } else if (damage === "menu-removed") menu.isConnected = false;
      else if (damage === "different-owner") menu.__codexSessionMoreRow = live.row;
      else menu.__codexSessionMoreGroup = live.group;
      api.attachButton(menu.row);
      assert.equal(menu.group.isConnected, false, `${damage} must rebuild the retained group`);
      assert.ok(menu.row.rebuilt, `${damage} must create a replacement group`);
    }
  });

  it("requests repair for a missing delete button but leaves complete action groups alone", async () => {
    const api = await runtime();
    const menu = api.fixture();
    assert.equal(api.pruneSessionMoreMenus(), false);
    menu.group.hasDelete = false;
    assert.equal(api.pruneSessionMoreMenus(), true);
    assert.equal(menu.removed, true);
    assert.equal(api.pruneSessionMoreMenus(), false);
  });

  it("ignores unrelated removals and checks action ancestors and removed body menus", async () => {
    const api = await runtime();
    const menu = api.fixture();
    const node = (matches: boolean, descendant: boolean) => ({
      nodeType: 1, matches: () => matches, querySelector: () => descendant ? {} : null,
      querySelectorAll: () => [],
    });
    for (let i = 0; i < 200; i++) api.pruneRemovedSessionActions([{ removedNodes: [node(false, false)] }]);
    assert.equal(api.menuQueries(), 0, "streamed prose must not sweep body menus");
    assert.equal(api.pruneRemovedSessionActions([{ removedNodes: [node(false, true)] }]), false);
    assert.equal(api.menuQueries(), 1, "a synchronous move still checks final owner state");
    menu.row.isConnected = false;
    api.pruneRemovedSessionActions([{ removedNodes: [node(false, true)] }]);
    assert.equal(menu.removed, true, "sidebar ancestor removal must release owner references");
    const removed = api.fixture();
    removed.remove();
    Object.assign(removed, node(true, false));
    assert.equal(api.pruneRemovedSessionActions([{ removedNodes: [removed] }]), true);
    assert.equal(removed.__codexSessionMoreRow, null, "body menu removal must also be disposed");
  });

  it("resets expansion state when another menu opens or all menus close", async () => {
    const api = await runtime();
    const first = api.fixture();
    const second = api.fixture();
    api.closeSessionMoreMenus(second);
    assert.equal(first.hidden, true);
    assert.equal(first.button.expanded, "false");
    assert.equal(second.hidden, false);
    api.closeSessionMoreMenus();
    assert.equal(second.hidden, true);
    assert.equal(second.button.expanded, "false");
  });

  it("coalesces auto-close timers and cancels listeners and timers on disposal", async () => {
    const api = await runtime();
    const menu = api.fixture();
    api.installSessionMoreMenuAutoClose(menu.row, menu);
    menu.group.listeners.get("pointerleave")!();
    menu.listeners.get("focusout")!();
    assert.equal(api.timers.size, 1);
    for (const callback of api.timers.values()) callback();
    assert.equal(menu.hidden, true);
    assert.equal(menu.button.expanded, "false");
    menu.listeners.get("pointerleave")!();
    menu.row.isConnected = false;
    api.pruneSessionMoreMenus();
    assert.equal(api.timers.size, 0);
    assert.equal(menu.group.listeners.size, 0);
    assert.equal(menu.listeners.size, 0);
    assert.equal(menu.__codexSessionMoreCleanup, null);
  });

  it("prunes removed elements before pending, hidden and relevance scan guards", async () => {
    const schedule = await readFile(
      new URL("../../../assets/inject/renderer-inject/98-scan-schedule.js", import.meta.url), "utf8",
    );
    const source = schedule.slice(schedule.indexOf("  function scheduleScan("), schedule.indexOf("  const onScanVisibilityChange"));
    let pruned = 0;
    let slotsPruned = 0;
    let relevanceChecks = 0;
    const window = { __codexSessionDeleteScanPending: true };
    const scheduleScan = new Function("window", "document", "pruneRemovedSessionActions", "shouldScheduleScan", "pruneRemovedCodexPlusUiSlots",
      `${source}\nreturn scheduleScan;`,
    )(window, { hidden: true }, (mutations: Array<{ removedNodes: Array<{ nodeType: number }> }>) => {
      if (mutations.some((mutation) => mutation.removedNodes.some((node) => node.nodeType === 1))) pruned++;
    }, () => { relevanceChecks++; return false; }, (mutations: Array<{ removedNodes: Array<{ nodeType: number }> }>) => {
      if (mutations.some((mutation) => mutation.removedNodes.some((node) => node.nodeType === 1))) slotsPruned++;
      return false;
    });
    scheduleScan([{ removedNodes: [{ nodeType: 1 }] }]);
    assert.equal(pruned, 1);
    assert.equal(slotsPruned, 1);
    assert.equal(relevanceChecks, 0);
    window.__codexSessionDeleteScanPending = false;
    scheduleScan([{ removedNodes: [{ nodeType: 1 }] }]);
    assert.equal(pruned, 2);
    assert.equal(slotsPruned, 2);
    assert.equal(relevanceChecks, 1);
    scheduleScan([{ removedNodes: [{ nodeType: 3 }] }]);
    assert.equal(pruned, 2);
    assert.equal(slotsPruned, 2);
    const view = await readFile(
      new URL("../../../assets/inject/renderer-inject/95-conversation-view.js", import.meta.url), "utf8",
    );
    assert.match(view, /function scan\(\) \{\s*pruneSessionMoreMenus\(\);\s*if \(document.hidden\)/);
  });

  it("schedules one repair for a removed owned group even when normal relevance filtering skips it", async () => {
    const schedule = await readFile(
      new URL("../../../assets/inject/renderer-inject/98-scan-schedule.js", import.meta.url), "utf8",
    );
    const source = schedule.slice(schedule.indexOf("  function scheduleScan("), schedule.indexOf("  const onScanVisibilityChange"));
    const window = { __codexSessionDeleteScanPending: false };
    const timers: Array<() => void> = [];
    let needsScan = true;
    const scheduleScan = new Function("window", "document", "pruneRemovedSessionActions", "shouldScheduleScan", "pruneRemovedCodexPlusUiSlots",
      "setTimeout", "runScheduledScan", `${source}\nreturn scheduleScan;`,
    )(window, { hidden: false }, () => needsScan, () => false, () => false,
      (callback: () => void) => { timers.push(callback); return timers.length; },
      () => { window.__codexSessionDeleteScanPending = false; });
    const removed = [{ removedNodes: [{ nodeType: 1 }] }];
    scheduleScan(removed);
    scheduleScan(removed);
    assert.equal(timers.length, 1);
    timers[0]();
    needsScan = false;
    scheduleScan(removed);
    assert.equal(timers.length, 1, "normal removal of owned UI must not feed a scan loop");
  });
});

describe("session row action buttons", () => {
  it("can disable the idle icon style without removing hover or keyboard actions (#3858)", () => {
    const idleIcons = /\.codex-session-action-inner \{\s*visibility: hidden;/;
    assert.match(installRendererStyle()[0].textContent ?? "", idleIcons);
    const css = installRendererStyle(false)[0].textContent ?? "";
    assert.doesNotMatch(css, idleIcons);
    assert.match(css, /:focus-within,\s*\[data-codex-delete-row="true"\]:hover [^\n]+ \{\s*opacity: 1;/);
  });

  it("only skips painting idle icons, preserving hover, focus and the open menu (#3858)", async () => {
    const style = await readFile(new URL("../../../assets/inject/renderer-inject/10-style.js", import.meta.url), "utf8");
    assert.match(style, /:not\(:hover\):not\(:focus-within\):not\(\.codex-session-more-open\)[^\n]+\.codex-session-action-inner \{\s*visibility: hidden;/);
    assert.match(style, /actionGroupClass\}:focus-within,\s*\[data-codex-delete-row="true"\]:hover [^\n]+ \{\s*opacity: 1;/);
  });

  // 只够 attachButton 用的极简 DOM：支持复合简单选择器（tag / .class / [attr] / [attr="v"]）
  // 和逗号并列，不支持后代组合符。innerHTML 只识别本模块会写入的两种结构。
  class FakeElement {
    tagName: string;
    className = "";
    attributes = new Map<string, string>();
    children: FakeElement[] = [];
    parentElement: FakeElement | null = null;
    dataset: Record<string, string> = {};
    listeners = new Map<string, unknown>();
    hidden = false;
    type = "";
    text = "";
    style = { setProperty: () => {} };
    [key: string]: unknown;
    constructor(tag: string) { this.tagName = tag.toUpperCase(); }
    get isConnected(): boolean { return this.parentElement ? this.parentElement.isConnected : this.tagName === "BODY"; }
    get textContent(): string { return this.text + this.children.map((child) => child.textContent).join(""); }
    set textContent(value: string) { this.text = value; this.children = []; }
    set innerHTML(html: string) {
      this.children = [];
      this.text = "";
      const inner = html.match(/^<span class="codex-session-action-inner">(<svg[^>]*>)/);
      if (inner) {
        const span = this.appendChild(new FakeElement("span"));
        span.className = "codex-session-action-inner";
        const svg = span.appendChild(new FakeElement("svg"));
        for (const [, name, value] of inner[1].matchAll(/([\w-]+)="([^"]*)"/g)) svg.setAttribute(name, value);
        return;
      }
      this.text = html.replace(/<[^>]*>/g, "");
    }
    setAttribute(name: string, value: string) { this.attributes.set(name, String(value)); }
    getAttribute(name: string) { return this.attributes.get(name) ?? null; }
    hasAttribute(name: string) { return this.attributes.has(name); }
    removeAttribute(name: string) { this.attributes.delete(name); }
    appendChild(child: FakeElement) { child.parentElement = this; this.children.push(child); return child; }
    remove() {
      if (!this.parentElement) return;
      this.parentElement.children = this.parentElement.children.filter((child) => child !== this);
      this.parentElement = null;
    }
    replaceWith(next: FakeElement) {
      const parent = this.parentElement;
      if (!parent) return;
      parent.children[parent.children.indexOf(this)] = next;
      next.parentElement = parent;
      this.parentElement = null;
    }
    cloneNode(): FakeElement { return this; }
    addEventListener(name: string, callback: unknown) { this.listeners.set(name, callback); }
    removeEventListener(name: string) { this.listeners.delete(name); }
    matches(selector: string): boolean {
      return selector.split(",").some((part) => {
        const compound = part.trim();
        const tag = compound.match(/^[a-z]+/i)?.[0];
        if (tag && tag.toUpperCase() !== this.tagName) return false;
        const classes = [...compound.matchAll(/\.([\w-]+)/g)].map((match) => match[1]);
        const ownClasses = this.className.split(/\s+/);
        if (!classes.every((name) => ownClasses.includes(name))) return false;
        return [...compound.matchAll(/\[([\w-]+)(?:="([^"]*)")?\]/g)].every(([, name, value]) =>
          value === undefined ? this.hasAttribute(name) : this.getAttribute(name) === value);
      });
    }
    closest(selector: string): FakeElement | null {
      for (let node: FakeElement | null = this; node; node = node.parentElement) if (node.matches(selector)) return node;
      return null;
    }
    querySelectorAll(selector: string): FakeElement[] {
      return this.children.flatMap((child) => [...(child.matches(selector) ? [child] : []), ...child.querySelectorAll(selector)]);
    }
    querySelector(selector: string) { return this.querySelectorAll(selector)[0] ?? null; }
  }

  /** 内置拓展「会话删除」「Markdown 导出」开着时注册的会话行操作（见 96-builtin-extensions.js）。 */
  async function runtime(settings: { sessionDelete: boolean; markdownExport: boolean }) {
    const source = await readFile(
      new URL("../../../assets/inject/renderer-inject/90-action-groups.js", import.meta.url), "utf8",
    );
    const body = new FakeElement("body");
    const document = {
      body,
      createElement: (tag: string) => new FakeElement(tag),
      querySelectorAll: (selector: string) => body.querySelectorAll(selector),
    };
    const registry = { rowActions: new Map<string, { id: string; label: string; order: number; placement?: string; icon?: string; className?: string }>() };
    const api = new Function("document", "window", "HTMLElement", "codexPlusSettings", "codexPlusBackendSettings",
      "moreMenuClass", "moreButtonClass", "buttonClass", "actionGroupClass", "exportButtonClass", "actionButtonClass",
      "codexDeleteVersion", "codexActionGroupVersion", "actionGroupFromRow", "sessionRefFromRow",
      "codexPlusRegistry", "codexPlusExtensionItems", "appendCodexPlusExtensionRowActions", "syncActionGroupLayout",
      "runCodexPlusExtensionCallback", "releaseDeleteFocus", "actionTooltipClass",
      `${source.split(/^  function tryAttachButton\(/m)[0]}
       return { attachButton, trashIconSvg };`,
    )(
      document, { setTimeout: () => 0, clearTimeout: () => {}, requestAnimationFrame: () => 0 }, FakeElement,
      () => settings, { enhancementsEnabled: true },
      "more-menu", "more-button", "delete-button", "actions", "export-button", "action-button", "8", "8",
      (row: FakeElement) => row.querySelector(".actions"), () => ({ session_id: "thread-1" }),
      registry, (map: Map<string, { order: number }>) => [...map.values()].sort((a, b) => a.order - b.order),
      (menu: FakeElement) => registry.rowActions.forEach((item) => {
        if (item.placement === "inline") return;
        const node = menu.appendChild(new FakeElement("button"));
        node.text = `${item.icon ?? ""}${item.label}`;
      }),
      () => {},
      (_key: string, _label: string, callback: () => unknown) => ({ ok: true, value: callback() }),
      () => {}, "action-tooltip",
    );
    if (settings.markdownExport) registry.rowActions.set("builtin:markdown-export", { id: "builtin:markdown-export", label: "导出", icon: "⇩", order: 10 });
    if (settings.sessionDelete) {
      registry.rowActions.set("builtin:session-delete", {
        id: "builtin:session-delete", label: "删除", icon: api.trashIconSvg(), placement: "inline", className: "delete-button", order: 10,
      });
    }
    const row = body.appendChild(new FakeElement("div"));
    return { ...api, body, row, registry };
  }

  it("only renders the more button when a menu item exists", async () => {
    const deleteOnly = await runtime({ sessionDelete: true, markdownExport: false });
    deleteOnly.attachButton(deleteOnly.row);
    const group = deleteOnly.row.querySelector(".actions");
    assert.ok(group, "the delete button still gets its group");
    assert.ok(group.querySelector(".delete-button"));
    assert.equal(group.querySelector(".more-button"), null, "no export and no extension action means no … button");
    assert.equal(deleteOnly.body.querySelector(".more-menu"), null);

    const nothing = await runtime({ sessionDelete: false, markdownExport: false });
    nothing.attachButton(nothing.row);
    assert.equal(nothing.row.querySelector(".actions"), null, "no delete and no menu item renders nothing");

    const exportOnly = await runtime({ sessionDelete: false, markdownExport: true });
    exportOnly.attachButton(exportOnly.row);
    assert.ok(exportOnly.row.querySelector(".more-button"));
    const menu = exportOnly.body.querySelector(".more-menu");
    assert.deepEqual(menu?.children.map((item: { textContent: string }) => item.textContent), ["⇩导出"]);
  });

  it("adds and removes the more button as extension row actions register and dispose", async () => {
    const api = await runtime({ sessionDelete: true, markdownExport: false });
    api.attachButton(api.row);
    assert.equal(api.row.querySelector(".more-button"), null);
    api.registry.rowActions.set("script:rowAction:a", { id: "script:rowAction:a", label: "拓展操作", order: 1000 });
    api.attachButton(api.row);
    assert.ok(api.row.querySelector(".more-button"), "a registered row action brings the … button back");
    assert.deepEqual(api.body.querySelector(".more-menu")?.children.map((item: { textContent: string }) => item.textContent), ["拓展操作"]);
    api.registry.rowActions.delete("script:rowAction:a");
    api.attachButton(api.row);
    assert.equal(api.row.querySelector(".more-button"), null, "disposing the last row action removes it again");
    assert.equal(api.body.querySelector(".more-menu"), null, "its detached menu is disposed as well");
    assert.ok(api.row.querySelector(".delete-button"));
  });

  it("renders inline row actions from the registry with their own class, glyph and activation context", async () => {
    const api = await runtime({ sessionDelete: true, markdownExport: false });
    const activations: Array<{ session_id: string; archived: boolean; title: string }> = [];
    api.registry.rowActions.set("user:pin:rowAction:star", {
      id: "user:pin:rowAction:star", label: "收藏", icon: "★", placement: "inline", className: "my-star", order: 1000,
      onActivate: (context: { session_id: string; archived: boolean; title: string }) => activations.push(context),
    } as never);
    api.attachButton(api.row);
    const group = api.row.querySelector(".actions")!;
    assert.equal(group.dataset.codexInlineActionKey, "builtin:session-delete|user:pin:rowAction:star", "行内按钮按 order 排，内置的删除在前");
    assert.equal(group.querySelector(".more-button"), null, "只有行内操作时不出「…」");
    const star = group.querySelector('[data-codex-plus-row-action="user:pin:rowAction:star"]')!;
    assert.equal(star.className, "action-button my-star");
    assert.equal(star.getAttribute("aria-label"), "收藏");
    assert.equal(star.textContent, "★");
    const event = { preventDefault() {}, stopPropagation() {}, stopImmediatePropagation() {} };
    (star.listeners.get("click") as (event: unknown) => void)(event);
    assert.equal(activations.length, 1);
    assert.equal(activations[0].session_id, "thread-1");
    assert.equal(activations[0].archived, false);
    // 行内按钮被 React 摘掉时整组按指纹重建。
    star.remove();
    api.attachButton(api.row);
    assert.ok(api.row.querySelector('[data-codex-plus-row-action="user:pin:rowAction:star"]'));
  });

  it("dresses the delete button in the native pin/archive button classes and data attributes", async () => {
    const api = await runtime({ sessionDelete: true, markdownExport: false });
    const native = api.row.appendChild(new FakeElement("button"));
    native.className = "_Button_abc pointer-events-auto";
    native.setAttribute("aria-label", "归档聊天");
    native.setAttribute("data-color", "secondary");
    native.setAttribute("data-variant", "transparent");
    native.setAttribute("data-size", "3xs");
    native.setAttribute("data-uniform", "");
    const inner = native.appendChild(new FakeElement("span"));
    inner.className = "_ButtonInner_abc";
    inner.appendChild(new FakeElement("svg")).setAttribute("viewBox", "0 0 16 16");
    api.attachButton(api.row);

    const button = api.row.querySelector(".delete-button")!;
    assert.equal(button.className, "_Button_abc pointer-events-auto action-button delete-button");
    assert.equal(button.getAttribute("data-codex-native-style"), "true");
    for (const [name, value] of [["data-color", "secondary"], ["data-variant", "transparent"], ["data-size", "3xs"], ["data-uniform", ""]]) {
      assert.equal(button.getAttribute(name), value, name);
    }
    assert.equal(button.querySelector(".codex-session-action-inner")?.className, "codex-session-action-inner _ButtonInner_abc");
    const svg = button.querySelector("svg")!;
    assert.equal(svg.getAttribute("data-codex-session-action-icon"), "stroke", "trash stays a line icon");
    assert.equal(svg.getAttribute("stroke-width"), "1.05", "fill-based native icons keep the matched light weight");
    assert.equal(button.closest("[data-codex-plus-ext]")?.getAttribute("data-codex-plus-ext"), "session-actions");
  });

  it("ignores the danger confirm button and converts a stroked native icon to the 16 grid", async () => {
    const api = await runtime({ sessionDelete: true, markdownExport: false });
    const confirm = api.row.appendChild(new FakeElement("button"));
    confirm.className = "_Button_danger";
    confirm.setAttribute("aria-label", "归档聊天");
    confirm.setAttribute("data-color", "danger");
    confirm.appendChild(new FakeElement("svg"));
    const pin = api.row.appendChild(new FakeElement("button"));
    pin.className = "_Button_pin";
    pin.setAttribute("aria-label", "Pin chat");
    const svg = pin.appendChild(new FakeElement("svg"));
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("stroke-width", "1.5");
    api.attachButton(api.row);

    const button = api.row.querySelector(".delete-button")!;
    assert.equal(button.className, "_Button_pin action-button delete-button", "never borrows the danger confirm style");
    assert.equal(button.querySelector("svg")?.getAttribute("stroke-width"), "1", "24-grid 1.5 maps to 16-grid 1");
  });

  it("keeps the fallback look aligned with native icon buttons instead of a red or filled hover", async () => {
    const style = await readFile(
      new URL("../../../assets/inject/renderer-inject/10-style.js", import.meta.url), "utf8",
    );
    const fallback = style.slice(style.indexOf(".${actionButtonClass}:not([data-codex-native-style]) {"));
    assert.match(fallback, /width: var\(--control-size-4xs, 20px\);/);
    assert.match(fallback, /border-radius: var\(--control-radius-sm, var\(--radius-sm, 6px\)\);/);
    assert.match(fallback, /color: var\(--color-text-secondary-ghost,/);
    assert.match(fallback, /width: var\(--control-icon-size-xs, 14px\);/);
    // 悬停只提亮文字色、不铺底色，与原生 transparent 变体一致。
    assert.match(style, /:not\(\[data-codex-native-style\]\)\[aria-expanded="true"\] \{\s*background: transparent;\s*color: var\(--color-text-secondary-ghost-hover,/);
    assert.doesNotMatch(style, /--codex-session-action-hover-background|--codex-session-action-color/);
    assert.doesNotMatch(style, /\.\$\{buttonClass\}:hover/);
  });
});

describe("app-server client capture locating", () => {
  const marker = "AppServerRequestClient is missing a message dispatcher";
  // 与 Codex 26.10xx 的产物同形：类在 app-initial 里，sendRequest 首句就是 marker。
  const classSource = "var a=1;\nfYt=class{hostId;async sendRequest(e,t,n){if(this.dispatchMessage==null)"
    + `throw Error(\`${marker}\`);return this.enqueueRequest(e,t,n)}}`;

  async function runtime(assets: Record<string, string>) {
    const source = await readFile(
      new URL("../../../assets/inject/renderer-inject/70-model-catalog.js", import.meta.url), "utf8",
    );
    const section = source.slice(source.indexOf("  // issue #2177"),
      source.indexOf("    function installCodexAppServerClientPrototypePatch()"));
    assert.ok(section.includes("async function installCodexAppServerClientCapture()"));
    const visible: string[] = [];
    const fetched: string[] = [];
    const diagnostics: Array<{ event: string; detail: Record<string, unknown> }> = [];
    const timers: Array<{ delay: number; callback: () => void }> = [];
    const window: Record<string, unknown> = {
      setTimeout: (callback: () => void, delay: number) => { timers.push({ delay, callback }); return timers.length; },
    };
    const api = new Function("window", "fetch", "codexAppAssetCandidateUrls", "codexAppAssetUrl",
      "sendCodexPlusDiagnostic", "codexAppServerClientCaptureMarker", "codexAppServerClientCaptureAnchor",
      `${section}\nreturn { installCodexAppServerClientCapture };`,
    )(
      window,
      async (url: string) => {
        fetched.push(url);
        return { ok: url in assets, text: async () => assets[url] || "" };
      },
      () => visible.slice(),
      (part: string) => visible.find((url) => url.includes(part)) || "",
      (event: string, detail: Record<string, unknown>) => diagnostics.push({ event, detail }),
      marker,
      "async sendRequest(",
    );
    const flush = () => new Promise((resolve) => setTimeout(resolve, 0));
    async function fireTimer() {
      const timer = timers.shift();
      assert.ok(timer, "expected a pending retry");
      timer.callback();
      await flush();
      return timer.delay;
    }
    return { api, window, visible, fetched, diagnostics, timers, fireTimer, flush };
  }

  it("retries until the class asset becomes visible and does not refetch checked assets", async () => {
    const shared = "app://-/assets/app-shared-1.js";
    const initial = "app://-/assets/app-initial-2.js";
    const env = await runtime({ [shared]: "export const x=1;", [initial]: classSource });
    // 首轮 Fast 模块还没执行完，只看得到入口与 modulepreload 的 app-shared。
    env.visible.push("app://-/assets/index-0.js", shared);
    await env.api.installCodexAppServerClientCapture();
    assert.equal(env.window.__codexPlusAppServerClientCapture, undefined);
    assert.equal(env.diagnostics.length, 0, "a miss that will be retried is not reported as a failure");
    assert.equal(env.timers.length, 1);

    env.visible.push(initial);
    assert.equal(await env.fireTimer(), 1000);
    assert.deepEqual(env.window.__codexPlusAppServerClientCapture, {
      urlRegex: "app://-/assets/app-initial-2\\.js", lineNumber: 1, columnNumber: 41,
    });
    assert.equal(env.fetched.filter((url) => url === shared).length, 1);
    assert.equal(env.diagnostics.at(-1)?.event, "app_server_client_capture_located");
    assert.equal(env.diagnostics.at(-1)?.detail.attempts, 2);
    assert.equal(env.timers.length, 0);
    // 已定位后再被扫描调用不会重新拉取。
    const fetchCount = env.fetched.length;
    await env.api.installCodexAppServerClientCapture();
    assert.equal(env.fetched.length, fetchCount);
  });

  it("still finds the class in app-shared on the first pass for older Codex builds", async () => {
    const shared = "app://-/assets/app-shared-9.js";
    const env = await runtime({ [shared]: classSource });
    env.visible.push(shared);
    await env.api.installCodexAppServerClientCapture();
    assert.equal((env.window.__codexPlusAppServerClientCapture as { lineNumber: number }).lineNumber, 1);
    assert.equal(env.timers.length, 0);
  });

  it("reports one failure after the bounded retries run out", async () => {
    const shared = "app://-/assets/app-shared-1.js";
    const env = await runtime({ [shared]: "export const x=1;" });
    env.visible.push(shared);
    await env.api.installCodexAppServerClientCapture();
    const delays: number[] = [];
    while (env.timers.length) delays.push(await env.fireTimer());
    assert.ok(delays.reduce((sum, delay) => sum + delay, 0) < 90000, "retries finish inside the launcher wait window");
    assert.equal(env.fetched.length, 1);
    assert.deepEqual(env.diagnostics, [{
      event: "app_server_client_capture_locate_failed",
      detail: { reason: "anchor_missing", candidateCount: 0, checkedCount: 1, attempts: delays.length + 1 },
    }]);
  });
});

it("groups aggregate models by exact member identity instead of bare model name", async () => {
  const picker = await readFile(
    new URL("../../../assets/inject/renderer-inject/71-model-picker-groups.js", import.meta.url),
    "utf8",
  );
  // 同名上游模型（多个成员都发布 deepseek-v4-pro 之类）必须按「模型名 + 供应商」
  // 或完整展示名精确匹配目录，不能只按裸模型名命中目录里第一个同名成员。
  assert.match(picker, /function codexPlusModelPickerCatalogExactMap\(\)/);
  assert.match(picker, /codexPlusModelPickerNormalizeLoose\(split\.name\)/);
  assert.match(picker, /providerIds\.get\(split\.provider\)/);
  assert.doesNotMatch(picker, /provider:\$\{split\.provider\}/);
  assert.doesNotMatch(
    picker,
    /const known = providers\.get\(codexPlusModelPickerNormalizeStrict\(split\.name\)\)/,
  );
});

const STEPWISE_FRAGMENT_PATHS = [
  "floating-panel/runtime/state.js",
  "floating-panel/core/appearance-runtime.js",
  "floating-panel/runtime/dom.js",
  "floating-panel/runtime/bridge-client.js",
  "floating-panel/runtime/answer-context.js",
  "floating-panel/stepwise/suggestions.js",
  "floating-panel/stepwise/generation.js",
  "floating-panel/runtime/lifecycle.js",
  "floating-panel/runtime/settings.js",
  "floating-panel/core/appearance.js",
  "floating-panel/core/host.js",
  "floating-panel/core/geometry.js",
  "floating-panel/core/interaction.js",
  "floating-panel/core/views.js",
  "floating-panel/outline/parser.js",
  "floating-panel/outline/navigation.js",
  "floating-panel/outline/feature.js",
  "floating-panel/outline/view.js",
  "floating-panel/core/scroll-state.js",
  "floating-panel-inject.js",
].map((name) => new URL(`../../../assets/inject/${name}`, import.meta.url));

async function readStepwiseSource() {
  const fragments = await Promise.all(STEPWISE_FRAGMENT_PATHS.map((url) => readFile(url, "utf8")));
  return `(() => {\n${fragments.join("\n")}\n})();\n`;
}

it("only reveals floating-panel content after the shell has settled open", async () => {
  const source = await readFile(
    new URL("../../../assets/inject/floating-panel/core/appearance.js", import.meta.url),
    "utf8",
  );
  const panelRules = Array.from(
    source.replace(/\$\{[^}]+\}/g, "0").matchAll(/(?:^|\n)\s*([^{}\n]*\.csw-panel)\s*\{([^}]+)\}/g),
    ([, selector, declarations]) => ({ selector: selector.trim(), declarations }),
  );
  const hidden = panelRules.find((rule) => rule.selector === ".csw-panel");
  assert.ok(hidden, "panel needs a hidden default for collapsed and interrupted states");
  assert.match(hidden.declarations, /opacity:\s*0\s*;/);
  assert.match(hidden.declarations, /visibility:\s*hidden\s*;/);
  assert.match(hidden.declarations, /transition:\s*none\s*!important\s*;/);

  const visible = panelRules.filter((rule) =>
    /opacity:\s*1\s*;|visibility:\s*visible\s*;/.test(rule.declarations),
  );
  assert.ok(visible.length > 0, "settled content must remain visible");
  for (const rule of visible) {
    assert.ok(rule.selector.includes('[data-open="true"]'), rule.selector);
    assert.ok(rule.selector.includes('[data-morphing="false"]'), rule.selector);
  }
});

function installRendererStyle(sidebarOptimization?: boolean) {
  const source = rendererSource("installStyle");
  const values = rendererSource("styleId", "codexDeleteStyleVersion",
    ...Array.from(source.matchAll(/\$\{([A-Za-z_$][A-Za-z0-9_$]*)/g), ([, name]) => name));
  const appended: Array<{ dataset: Record<string, string>; id?: string; textContent?: string }> = [];
  const document = {
    getElementById() {
      return null;
    },
    createElement() {
      return { dataset: {} };
    },
    documentElement: {
      appendChild(node: (typeof appended)[number]) {
        appended.push(node);
      },
    },
  };
  const install = new Function("document", "window", `${values}\n${source}\ninstallStyle();`);
  install(document, { __CODEX_PLUS_SIDEBAR_SCROLL_OPTIMIZATION__: sidebarOptimization });
  return appended;
}

it("hides the native conversation toolbar when a Codex++ page is open", () => {
  const [style] = installRendererStyle();
  assert.match(style.textContent ?? "",
    /html\[data-codex-plus-page-open\] \[data-app-shell-titlebar\] \[data-app-shell-main-titlebar\]\s*\{\s*visibility: hidden !important;/);
});

const settingsCatalogUrl = new URL("../../../crates/codex-plus-core/assets/enhancement-settings.json", import.meta.url);

/**
 * 把注入页里按清单生成设置页的那段代码切出来执行：/settings/catalog 由 postJson 桩返回，
 * 其余依赖（键映射、转义、行内输入框的取值）都取产物里的真实实现或固定值。
 */
async function settingsCatalogRuntime(
  postJson: (path: string) => Promise<unknown>,
  platform: { windows: boolean; mac: boolean } = { windows: false, mac: true },
  backendSettings: Record<string, unknown> = { enhancementsEnabled: true },
) {
  const slice = (startMarker: string, endMarker: string) => {
    const start = renderer.indexOf(startMarker);
    const end = renderer.indexOf(endMarker, start);
    assert.ok(start >= 0 && end > start, `missing ${startMarker}`);
    return renderer.slice(start, end);
  };
  const diagnostics: Array<{ name: string; detail: unknown }> = [];
  const runtime = new Function(
    "postJson", "sendCodexPlusDiagnostic", "codexPlusIsWindowsPlatform", "codexPlusIsMacPlatform", "codexPlusBackendSettings",
    `${slice("  const codexPlusBackendSettingMap = {", "  const codexPlusBackendMappedSettings")}
${slice("  function escapeHtml(value) {", "\n  }\n")}
  }
  const capacityAutoRetryIntervalCeilingSeconds = 600;
  const capacityAutoRetryMaxAttemptsCeiling = 200;
  const conversationViewMinWidth = 320;
  const conversationViewMaxAllowedWidth = 4000;
  const capacityAutoRetryIntervalSeconds = () => 0;
  const capacityAutoRetryMaxAttempts = () => 15;
  const conversationViewWidth = () => 900;
  let refreshes = 0;
  function renderBackendStatus() {}
  function refreshCodexPlusBackendToggles() {}
${slice("  const codexAmbientSuggestionsSettingKey =", "  /** 只把缓存的状态同步到已渲染的开关上")}
${slice("  let codexPlusSettingsCatalog = null;", "  function refreshCodexPlusSettingsCatalogView()")}
  function refreshCodexPlusSettingsCatalogView() { refreshes += 1; }
  return {
    load: loadCodexPlusSettingsCatalog,
    loadUsageStorage: loadCodexPlusUsageStorage,
    sections: renderCodexPlusSettingsCatalogSections,
    status: () => codexPlusSettingsCatalogStatus,
    refreshes: () => refreshes,
  };`,
  )(postJson, (name: string, detail: unknown) => { diagnostics.push({ name, detail }); }, platform.windows, platform.mac, backendSettings) as {
    load: () => Promise<unknown>;
    loadUsageStorage: (element: unknown) => Promise<void>;
    sections: () => string;
    status: () => { status: string; message: string };
    refreshes: () => number;
  };
  return { ...runtime, diagnostics };
}

/** 从生成的 HTML 里读出分组与每行的标题、说明、绑定的设置 key。 */
function parseSettingsSections(html: string) {
  return Array.from(html.matchAll(/<section class="codex-plus-settings-section" aria-label="([^"]+)"[^>]*>([\s\S]*?)<\/section>/g), ([, title, body]) => ({
    title,
    rows: Array.from(body.matchAll(/<div class="codex-plus-row"(?: data-codex-plus-setting-row="([^"]+)")?[^>]*>\s*<div><div class="codex-plus-row-title">([\s\S]*?)<\/div><div class="codex-plus-row-description"[^>]*>([^<]*)<\/div>(?:<div class="codex-plus-row-description" data-codex-plus-native-fast-status="true"[^>]*><\/div>)?<\/div>([\s\S]*?)(?=<div class="codex-plus-row"|$)/g), ([, key, rowTitle, description, control]) => ({
      key: key ?? "",
      // 标题后面可能跟着「实验」「需重启」小标签，拆开分别校验。
      title: rowTitle.replace(/<em class="codex-plus-feature-tag"[^>]*>[^<]*<\/em>/g, ""),
      tags: Array.from(rowTitle.matchAll(/<em class="codex-plus-feature-tag"[^>]*>([^<]*)<\/em>/g), ([, tag]) => tag),
      description,
      control,
    })),
  }));
}

describe("renderer injection header compatibility", () => {
  it("does not supplement native plugin lists from retired snapshots and still refreshes after installation", async () => {
    const [navigation, plugin] = await Promise.all([
      readFile(new URL("../../../assets/inject/renderer-inject/50-navigation.js", import.meta.url), "utf8"),
      readFile(new URL("../../../assets/inject/renderer-inject/60-plugin-marketplace.js", import.meta.url), "utf8"),
    ]);
    const displayStart = navigation.indexOf("  function displayNameForPluginMarketplaceName(");
    const displayEnd = navigation.indexOf("  function restorePluginMarketplaceName(", displayStart);
    const responseStart = plugin.indexOf("  function patchPluginMarketplaceResult(");
    const responseEnd = plugin.indexOf("  if (window.__CODEX_PLUS_TEST_PLUGIN_MARKETPLACE__)", responseStart);
    const refreshStart = plugin.indexOf("  function clearPluginMarketplaceQueryCache(");
    const refreshEnd = plugin.indexOf("  function installPluginMarketplaceBridgePatch(", refreshStart);
    assert.ok(displayStart >= 0 && displayEnd > displayStart && responseStart >= 0 && responseEnd > responseStart
      && refreshStart >= 0 && refreshEnd > refreshStart);
    const invalidations: unknown[] = [];
    const window = {
      __CODEX_PLUS_PLUGIN_MARKETPLACES__: [
        { name: "native", plugins: [{ name: "cached-supplement" }] },
        { name: "cached-marketplace", plugins: [{ name: "cached-plugin" }] },
      ],
      __REACT_QUERY_CLIENT__: { invalidateQueries: (filter: unknown) => invalidations.push(filter) },
    };
    const api = new Function("window", "sendCodexPlusDiagnostic", "appServerModelRequestMethod",
      navigation.slice(displayStart, displayEnd) + plugin.slice(responseStart, responseEnd)
        + plugin.slice(refreshStart, refreshEnd) + "\nreturn { patchResponseData: patchPluginMarketplaceResponseData };",
    )(window, () => {}, (method: string) => method) as { patchResponseData: (data: unknown) => boolean };
    const plugins = [{ name: "native-plugin" }];
    const native = { marketplaces: [{ name: "native", displayName: "Native", plugins }] };
    assert.equal(api.patchResponseData({ type: "mcp-response", message: { method: "list-plugins", result: native } }), true);
    assert.equal(native.marketplaces.length, 1);
    assert.equal(native.marketplaces[0].plugins, plugins);
    assert.deepEqual(plugins.map(plugin => plugin.name), ["native-plugin"]);
    const failed: { type: string; message: { error?: unknown; result?: { marketplaces: unknown[] } } } = {
      type: "mcp-response",
      message: { error: { message: "ChatGPT authentication required for remote plugin catalog; API key auth is not supported" } },
    };
    assert.equal(api.patchResponseData(failed), true);
    assert.deepEqual(failed.message.result?.marketplaces, [], "authentication fallback must not recover cached catalogs");
    const timedOut: { type: string; message: { error?: unknown; result?: { marketplaces: unknown[] } } } = {
      type: "mcp-response",
      message: {
        error: {
          message: "failed to warm featured plugin ids cache: error sending request for url https://chatgpt.com/backend-api/plugins/featured?platform=codex: operation timed out",
        },
      },
    };
    assert.equal(api.patchResponseData(timedOut), true);
    assert.deepEqual(timedOut.message.result?.marketplaces, [], "remote plugin timeout must become a local fallback");
    api.patchResponseData({ type: "mcp-response", message: { method: "install-plugin", result: { installed: true } } });
    assert.deepEqual(invalidations, [{ queryKey: ["plugins"] }]);
    assert.doesNotMatch(navigation + plugin, /__CODEX_PLUS_PLUGIN_MARKETPLACES__|mergeLocalPluginMarketplaces|plugin_marketplace_local_merged/);
    assert.match(navigation, /codexPluginFilterSourceCache = new WeakMap/);
  });

  it("uses the same plugin enhancement settings regardless of a legacy launch mode", async () => {
    const settingsStart = renderer.indexOf("  function defaultCodexPlusSettings()");
    const settingsEnd = renderer.indexOf("  // Dream skin runtime", settingsStart);
    const enabledStart = renderer.indexOf("  function codexPluginMarketplacePatchEnabled()");
    const enabledEnd = renderer.indexOf("  let cachedSessionRows", enabledStart);
    assert.ok(settingsStart >= 0 && settingsEnd > settingsStart && enabledStart >= 0 && enabledEnd > enabledStart);
    const runtime = new Function(
      "window", "localStorage", "codexPlusBackendSettings", "codexPlusBackendSettingsLoaded",
      "conversationViewDefaultWidth", "codexPlusSettingsKey",
      renderer.slice(settingsStart, settingsEnd) + renderer.slice(enabledStart, enabledEnd)
        + "\nreturn { settings: codexPlusSettings(), patchEnabled: codexPluginMarketplacePatchEnabled() };",
    );
    for (const launchMode of [undefined, "relay", "patch"]) {
      for (const enhancementsEnabled of [false, true]) {
        for (const codexAppPluginMarketplaceUnlock of [false, true]) {
          const settings = { launchMode, enhancementsEnabled, codexAppPluginMarketplaceUnlock };
          const result = runtime({}, { getItem: () => "{}" }, settings, true, 900, "fixture");
          const expected = enhancementsEnabled && codexAppPluginMarketplaceUnlock;
          assert.equal(result.settings.pluginMarketplaceUnlock, expected);
          assert.equal(result.patchEnabled, expected);
          assert.equal(runtime({}, { getItem: () => "{}" }, settings, false, 900, "fixture").patchEnabled, false);
        }
      }
    }
    assert.doesNotMatch(renderer, /codexPlusBackendSettings\.launchMode|data-relay-unneeded|兼容增强|完整增强/);
    assert.doesNotMatch(renderer, /codexMenuLocalizationScopeSelector\(\)/);
    const catalog = JSON.parse(await readFile(settingsCatalogUrl, "utf8"));
    const page = await settingsCatalogRuntime(async () => catalog);
    await page.load();
    const html = page.sections();
    assert.match(html, /data-codex-backend-setting="enhancementsEnabled"/);
    assert.match(html, /data-codex-plus-setting="pluginMarketplaceUnlock"/);
  });

  it("shows the next-step suggestion feature with its Chinese name", async () => {
    const generation = await readFile(new URL("../../../assets/inject/floating-panel/stepwise/generation.js", import.meta.url), "utf8");
    // 标题来自设置项清单（与管理器同一份），注入脚本里不再写死。
    const catalog = JSON.parse(await readFile(settingsCatalogUrl, "utf8"));
    const stepwise = catalog.items.find((item: { key: string }) => item.key === "codexAppStepwiseEnabled");
    assert.equal(stepwise.title, "下一步建议");
    assert.ok(stepwise.surfaces.includes("codex"));
    assert.doesNotMatch(renderer, /悬浮球 · Stepwise/);
    for (const item of catalog.items) assert.doesNotMatch(`${item.title}${item.description}`, /Stepwise/);
    assert.match(generation, /window\.prompt\("复制下一步建议提示词", prompt\)/);
    assert.doesNotMatch(generation, /Copy Stepwise prompt/);
  });

  it("keeps retired session and top-bar actions out of the UI and removes both legacy capture handlers", async () => {
    assert.doesNotMatch(renderer, /原地复制会话|自动重命名当前会话|已自动重命名|从这里创建聊天分支|Fork from here/);
    assert.doesNotMatch(renderer, /__codexSessionCopyRow|__codexSessionAutoRenameRow|codexSessionCopyMenu|codexSessionAutoRenameMenu/);
    assert.doesNotMatch(renderer, /codexAppSessionShare|["']\/(?:session\/export|share\/create)["']|codex-plus-trigger/);
    const startup = await readFile(new URL("../../../assets/inject/renderer-inject/99-startup.js", import.meta.url), "utf8");
    const pointer = () => {}, click = () => {};
    const window = { __codexSessionActionTriggerHandler: pointer, __codexSessionActionTriggerClickHandler: click,
      __codexPlusUserScripts: {}, __codexPlusRuntimeGeneration: 1, addEventListener() {}, dispatchEvent() {} };
    const removed: unknown[] = [];
    const document = { body: {}, querySelector: () => null, removeEventListener: (...args: unknown[]) => removed.push(args) };
    new Function("window", "document", `
      const noop = () => {}, codexPlusRuntimeGeneration = 1, codexPlusAuthorizeHostBridge = () => true,
        MutationObserver = class { observe() {} };
      const installCodexConfigReadDeadline = noop, installCodexForkReadinessFallback = noop, installCodexForkStatsigFallback = noop,
        installCodexPlusForceChineseLocale = noop, installCodexPlusPluginCategoryLinks = noop, installCodexPlusBuiltinServices = noop,
        codexPlusRuntimeInventoryChanged = noop, buildCodexPlusExtensionApi = noop,
        codexPlusRehomeUserScriptsAfterReinjection = noop, syncCodexPlusBuiltinExtensions = noop;
      ${startup}
    `)(window, document);
    assert.deepEqual(removed, [["pointerdown", pointer, true], ["click", click, true]]);
    assert.equal(window.__codexSessionActionTriggerHandler, null);
    assert.equal(window.__codexSessionActionTriggerClickHandler, null);
  });

  // page-back-navigation.test.ts 覆盖页面替换与关闭重开。这里还要模拟已出队而无法取消的旧回调。
  it("ignores a superseded close callback even if the same page is still open", () => {
    let closes = 0;
    const timers: (() => void)[] = [];
    const navigate = new Function("timers", "closeCodexPlusPage", `
      ${rendererSource("closeCodexPlusPageAfterNativeNavigation", "codexPlusPageClass")}
      const window = {}, page = {}, document = { querySelector: () => page }, codexPlusNativePageContext = () => ({});
      const clearTimeout = () => {}, setTimeout = fn => timers.push(fn), restoreCodexPlusPageBackButton = () => {};
      return closeCodexPlusPageAfterNativeNavigation;
    `)(timers, () => { closes++; });
    navigate();
    navigate();
    assert.equal(closes, 0);
    timers[0]();
    assert.equal(closes, 0);
    timers[1]();
    assert.equal(closes, 1);
  });

  it("mounts mutually exclusive rail and legacy entries and strips native selection and peek attributes", () => {
    const entries = new Map<string, NavNode>();
    class NavNode {
      className = "";
      getAttributeNames() { return [...this.attrs.keys()]; }
      id = "";
      dataset: Record<string, string> = {};
      attrs = new Map<string, string>();
      innerHTML = "";
      child?: NavNode;
      parentElement?: NavNode;
      click?: (event: unknown) => void;
      setAttribute(key: string, value: string) { this.attrs.set(key, value); }
      getAttribute(key: string) { return this.attrs.get(key); }
      hasAttribute(key: string) { return this.attrs.has(key); }
      removeAttribute(key: string) { this.attrs.delete(key); }
      closest() { return null; }
      cloneNode() { return Object.assign(new NavNode(), { attrs: new Map(this.attrs) }); }
      querySelector(selector: string): NavNode | undefined { return selector === "button" ? this.child : undefined; }
      querySelectorAll(_selector: string): NavNode[] { return []; }
      addEventListener(type: string, fn: (event: unknown) => void) { if (type === "click") this.click = fn; }
      appendChild(child: NavNode) { child.parentElement = this; if (child.id) entries.set(child.id, child); else this.child ??= child; }
      insertBefore(child: NavNode) { this.appendChild(child); }
      remove() { entries.delete(this.id); }
      getBoundingClientRect() { return { width: 62, height: 600 }; }
    }
    const rail = new NavNode(), sidebar = new NavNode(), plugin = new NavNode(), other = new NavNode();
    rail.setAttribute("data-app-navigation-rail", "");
    for (const name of ["data-sidebar-destination", "aria-current", "data-slate-sidebar-peek-area", "data-slate-sidebar-peek-product-mode", "title",
      "id", "data-testid", "data-sidebar-cycle-item", "data-app-action-sidebar-project-create"]) plugin.setAttribute(name, "native");
    plugin.setAttribute("aria-label", "Plugins");
    plugin.parentElement = new NavNode();
    other.setAttribute("aria-label", "New chat");
    sidebar.querySelectorAll = () => [other, plugin];
    let hasRail = true;
    const document = {
      createElement: () => new NavNode(), getElementById: (key: string) => entries.get(key),
      querySelector(selector: string) {
        if (selector === "nav[data-app-navigation-rail]") return hasRail ? rail : null;
        if (selector === 'aside.app-shell-left-panel nav[role="navigation"]') return plugin.getAttribute("aria-label") === "Plugins" ? sidebar : null;
        return entries.get(selector.slice(1).split(" ")[0])?.child;
      },
      querySelectorAll: (selector: string) => selector === "aside.app-shell-left-panel nav" ? [rail, sidebar] : [],
    };
    const events: unknown[] = [];
    const api = new Function("document", "HTMLElement", "events", "template", `
      ${rendererSource("installCodexPlusNavigationEntries", "installCodexPlusRailNavigation", "installCodexPlusSidebarNavigation",
        "detachCodexPlusSidebarNavigation", "removeCodexPlusRailNavigation", "createCodexPlusRailButton", "codexPlusNavEntryReusable",
        "codexPlusPageIcons", "codexPlusNavEntrySpecs", "createCodexPlusSidebarButton", "codexPlusDefaultExtensionIconPath", "codexPlusFoldedPages",
        "setCodexPlusSidebarNavActive", "codexPlusRailSelector", "codexPlusMenuId", "codexPlusPageClass", "selectors", "codexPlusSidebarNavId",
        "codexPlusRailPluginMarketId", "codexPlusSidebarPluginMarketId", "codexPlusRailNavId", "codexPlusRailTasksId", "codexPlusRailSponsorId",
        "codexPlusRailExtensionsId", "codexPlusRailProviderId", "codexPlusRailRemoteId", "codexPlusRailWeixinId", "codexPlusRailPeekSpec",
        "codexPlusExtensionsTab", "codexPlusPageTitle", "escapeHtml")}
      const window = { __codexPlusBackendGeneration: 1 }, codexPlusBackendGeneration = 1, codexPlusBackendStatus = {}, codexPlusSettingsCatalog = {}, codexPlusUserScriptsLoaded = true, codexPlusVersion = "test";
      const codexPlusRailTemplateButton = () => template, codexPlusRailPrimaryAnchor = () => null, codexPlusActiveEntry = () => null;
      const syncCodexPlusRailNativeSelection = () => {}, refreshCodexPlusPagePosition = () => {}, attachCodexPlusRailTooltip = () => {};
      const installCodexPlusNavPeek = () => events.push("peek"), refreshCodexPlusRailNavigation = () => events.push("extensions");
      const openCodexPlusPage = () => events.push("home"), openCodexPlusTaskBoardPage = () => events.push("tasks"),
        openCodexPlusSponsor = () => events.push("sponsor"), openCodexPlusExtensions = () => events.push("extensions");
      const codexPlusSettingsPeekNavItems = () => "groups", renderCodexPlusExtensionsNav = () => "scripts",
        selectCodexPlusSettingsGroup = id => events.push(id), openCodexPlusFoldedPage = id => events.push(id);
      return { install: installCodexPlusNavigationEntries, active: setCodexPlusSidebarNavActive,
        peek: codexPlusRailPeekSpec, icon: codexPlusDefaultExtensionIconPath };
    `)(document, NavNode, events, plugin);
    for (const id of ["provider", "remote", "weixin"]) rail.appendChild(Object.assign(new NavNode(), { id: `codex-plus-rail-${id}` }));
    api.install();
    const ids = ["nav", "tasks", "extensions", "sponsor"].map((id) => `codex-plus-rail-${id}`);
    assert.deepEqual([...entries.keys()], ids);
    assert.deepEqual(events, ["peek", "extensions"]);
    const click = (node: NavNode) => node.child!.click!({ preventDefault() {}, stopPropagation() {} });
    for (const [index, id] of ids.entries()) {
      const entry = entries.get(id)!;
      assert.equal(entry.child!.getAttribute("aria-label"), ["Codex++", "任务面板", "拓展", "推荐内容"][index]);
      for (const key of plugin.attrs.keys()) if (key !== "aria-label") assert.equal(entry.child!.hasAttribute(key), false, key);
      assert.ok(entry.child!.innerHTML.includes('class="codex-plus-rail-icon"'));
      assert.doesNotMatch(entry.child!.innerHTML, /class="truncate"/);
      click(entry);
    }
    assert.ok(entries.get(ids[2])!.child!.innerHTML.includes(api.icon));
    assert.deepEqual(events.slice(2), ["home", "tasks", "extensions", "sponsor"]);
    // panel-layout.test.ts 用替身验证选中态矩阵，这里让真实折叠页定义和实际装上的按钮对上。
    for (const [entry, index] of Object.entries({ provider: 0, remote: 0, weixin: 0, sponsor: 3 })) {
      api.active(true, entry);
      assert.deepEqual(ids.filter((id) => entries.get(id)!.child!.getAttribute("aria-current") === "page"), [ids[index]]);
    }
    api.peek(ids[0]).pick({ getAttribute: (key: string) => key === "data-codex-plus-settings-nav" ? "tools" : null });
    api.peek(ids[0]).pick({ getAttribute: () => "provider" });
    assert.deepEqual(events.slice(-3), ["home", "tools", "provider"]);
    const previous = entries.get(ids[0]);
    plugin.className = "native-after-loading";
    api.install();
    const refreshed = entries.get(ids[0]);
    assert.notEqual(refreshed, previous, "原生模板加载后要恢复实际样式");
    api.install();
    assert.equal(entries.get(ids[0]), refreshed, "普通滚动不重建入口");
    assert.equal(api.peek(ids[2]).items, "scripts");
    for (const id of ["remote", "weixin", "sponsor"]) assert.equal(api.peek(`codex-plus-rail-${id}`), null);
    hasRail = false;
    for (const label of ["Plugins", "插件", "unlabelled"]) {
      plugin.setAttribute("aria-label", label);
      plugin.querySelector = (selector) => label === "unlabelled" && selector.includes("svg path") ? plugin : undefined;
      api.install();
      assert.deepEqual([...entries.keys()], ["codex-plus-sidebar-nav"]);
      const legacy = entries.get("codex-plus-sidebar-nav")!;
      assert.equal(legacy.parentElement, plugin.parentElement, label);
      click(legacy);
      assert.equal(events.at(-1), "home");
      if (label !== "unlabelled") legacy.remove();
    }
    hasRail = true;
    api.install();
    assert.deepEqual([...entries.keys()], ids);
  });

  it("keeps embedded navigation separate from the page navigation and restores its selection", () => {
    const [remote, weixin] = new Function(`
      ${rendererSource("codexPlusRemoteSectionNav", "codexPlusWeixinSectionNav")}
      return [codexPlusRemoteSectionNav, codexPlusWeixinSectionNav];
    `)();
    const section = ({ title, groups }: { title: string; groups: { id: string }[] }) => [title, ...groups.map((group) => group.id)];
    assert.deepEqual(section(remote), ["远程控制", "remote", "devices", "notify", "help"]);
    assert.deepEqual(section(weixin), ["微信连接", "connection", "session", "jiajia", "permission"]);
    // 两页的分组挂在 Codex++ 左栏那一项下面（installCodexPlusEmbeddedNav 的第二个参数）。
    assert.match(renderer, /installCodexPlusEmbeddedNav\(overlay, codexPlusRemoteSectionNav\);/);
    assert.match(renderer, /installCodexPlusEmbeddedNav\(overlay, codexPlusWeixinSectionNav\);/);
    // 两页的面板用设置页的分页样式；重画后由 MutationObserver 补回当前组，左栏不占 refreshCodexPlusPageNav 认的挂载点。
    assert.match(renderer, /codex-plus-settings" data-codex-plus-settings-paged="true" data-codex-remote-panel="true"/);
    assert.match(renderer, /codex-plus-settings" data-codex-plus-settings-paged="true" data-codex-weixin-panel="true"/);
    const embeddedNav = rendererSource("installCodexPlusEmbeddedNav");
    assert.match(embeddedNav, /data-codex-plus-embedded-nav-body="true"/);
    assert.doesNotMatch(embeddedNav, /data-codex-plus-page-nav-body/);
    assert.match(embeddedNav, /window\.__codexPlusEmbeddedSectionObserver = new MutationObserver\(syncSection\);\n\s*window\.__codexPlusEmbeddedSectionObserver\.observe\(pageBody, \{ childList: true, subtree: true \}\)/);
    assert.match(embeddedNav, /window\.localStorage\.setItem\(`codex-plus-section-nav:\$\{section\.nav\.title\}`, sectionId\)/);
    // 左栏样式同设置页左栏；图标栏悬浮卡片里的左栏（.codex-plus-rail-peek-content）也用这一套。
    assert.match(renderer, /:is\(\.\$\{codexPlusPageClass\} \.codex-plus-modal-content, \.codex-plus-rail-peek-content\):is\(\[data-codex-plus-active-tab="home"\], \[data-codex-plus-section-nav\]\) \.codex-plus-page-nav \{/);
    assert.match(renderer, /:is\(\.\$\{codexPlusPageClass\} \.codex-plus-modal-content, \.codex-plus-rail-peek-content\)\[data-codex-plus-active-tab="extensions"\] \.codex-plus-page-nav \{/);
    assert.match(rendererSource("renderCodexPlusSettingsNavItems"), /return codexPlusFoldedPagesNavHtml\(\) \+ groups\.map/);
    assert.doesNotMatch(renderer, /codex-plus-tab-button/);
    assert.match(installRendererStyle()[0].textContent ?? "", /width: calc\(100vw \/ var\(--codex-plus-zoom, 1\)\)/);
  });

  it("collapses the open page's own groups in the left nav (#3957)", () => {
    const html = new Function("section", `
      const escapeHtml = String, codexPlusEmbeddedSection = section, codexPlusActiveEntry = () => "remote";
      const codexPlusFoldedPages = () => [{ entry: "remote", label: "远程控制", icon: "" }, { entry: "weixin", label: "微信连接", icon: "" }];
      ${rendererSource("codexPlusFoldedPagesNavHtml")}
      return codexPlusFoldedPagesNavHtml();
    `) as (section: unknown) => string;
    const section = { entry: "remote", active: "devices", nav: { groups: [{ id: "remote", label: "连接" }, { id: "devices", label: "设备" }] } };
    const item = (source: string, entry: string) => source.match(new RegExp(`<button[^>]*data-codex-plus-page-link="${entry}"[^>]*>`))?.[0] ?? "";

    const open = html({ ...section, collapsed: false });
    assert.match(open, /codex-plus-page-nav-children/);
    assert.match(item(open, "remote"), /data-active="false".*aria-expanded="true"/);

    const collapsed = html({ ...section, collapsed: true });
    assert.doesNotMatch(collapsed, /codex-plus-page-nav-children/);
    // 选中的分组看不见了，改由这一页自己高亮。
    assert.match(item(collapsed, "remote"), /data-active="true".*aria-expanded="false"/);
    // 没有分组可收的页面不带展开状态。
    assert.doesNotMatch(item(collapsed, "weixin"), /aria-expanded/);
    assert.match(rendererSource("installCodexPlusEmbeddedNav"), /if \(section && link === section\.entry\) \{\s*section\.collapsed = !section\.collapsed;\s*render\(\);/);
  });

  it("keeps the page aligned to the rail across zoom changes and clears invalid zoom", () => {
    const values = new Map<string, string>();
    const overlay = { dataset: {}, classList: { contains: (key: string) => key === "codex-plus-page-overlay" },
      style: { setProperty: values.set.bind(values), removeProperty: values.delete.bind(values) } };
    const rail = { getBoundingClientRect: () => ({ top: 24, right: 62, width: 62, height: 600 }) };
    const document = { documentElement: { removeAttribute() {}, setAttribute() {} }, querySelectorAll: () => [],
      querySelector: (selector: string) => selector === "nav[data-app-navigation-rail]" ? rail : null };
    const layout = new Function("document", "overlay", `
      ${rendererSource("codexPlusWindowZoomVar", "codexPlusWindowZoom", "applyCodexPlusZoom", "positionCodexPlusPage",
        "codexPlusRailSelector", "codexPlusPageClass")}
      const window = { innerWidth: 1727, innerHeight: 900 }, syncCodexPlusLegacyPageStacking = () => {};
      let zoom;
      const getComputedStyle = () => ({ getPropertyValue: key => key === "--codex-window-zoom" ? zoom : "" });
      return raw => {
        zoom = raw;
        applyCodexPlusZoom(overlay);
        positionCodexPlusPage(overlay);
      };
    `)(document, overlay);
    for (const raw of ["1.2", "0.8", "1", "0", "invalid"]) {
      layout(raw);
      const zoom = Number(raw) || 1;
      assert.equal(values.get("--codex-plus-zoom"), String(zoom));
      assert.equal(values.get("zoom"), zoom === 1 ? undefined : raw);
      assert.equal(values.get("--codex-plus-page-left"), `${62 / zoom}px`);
      assert.equal(values.get("--codex-plus-page-top"), `${24 / zoom}px`);
    }
  });

  it("reads host theme and switch tokens and ignores the white accent fallback in dark mode", () => {
    const pairs = [
      ["text", "--color-token-text-primary"], ["text-secondary", "--color-token-text-secondary"], ["bg-primary", "--color-token-bg-primary"],
      ["switch-on", "--switch-track-color-checked"], ["switch-off", "--switch-track-color"], ["switch-thumb", "--switch-thumb-color"],
    ];
    const tokens = new Map(pairs.map(([key, token]) => [token, `host-${key}`]));
    tokens.set("--color-background-accent-solid", "white");
    const values = new Map<string, string>();
    const overlay = { dataset: { codexPlusTheme: "" }, style: { setProperty: values.set.bind(values) } };
    const theme = new Function("tokens", `
      const document = { documentElement: {} }, getComputedStyle = () => ({ getPropertyValue: key => tokens.get(key) || "" });
      let light = false;
      const codexPlusHostUsesLightTheme = () => light;
      ${rendererSource("applyCodexPlusTheme")}
      return (overlay, mode) => { light = mode; applyCodexPlusTheme(overlay); };
    `)(tokens);
    for (const light of [true, false]) {
      theme(overlay, light);
      assert.equal(overlay.dataset.codexPlusTheme, light ? "light" : "dark");
      for (const [key] of pairs) assert.equal(values.get(`--codex-plus-${key}`), `host-${key}`);
    }
    tokens.delete("--switch-track-color-checked");
    theme(overlay, false);
    assert.ok(values.get("--codex-plus-switch-on") && values.get("--codex-plus-switch-on") !== "white");
  });

  it("梦皮壁纸模式下，注入页自己画遮罩 + 壁纸，不再用实色底盖住（#3152）", async () => {
    const scope = 'html[data-dream-skin="active"][data-dream-art-ready="true"]';
    const rules = renderer.split("\n").filter((line) => line.includes(scope));
    assert.ok(rules.some((line) => line.includes('[data-dream-task-mode="full"]') && line.includes(".codex-plus-modal-content {")),
      "内容区要在梦皮下透明");
    const start = renderer.indexOf("--codex-plus-settings-page-bg: transparent !important;");
    assert.ok(start > 0, "页面底色变量要在梦皮下改透明");
    const block = renderer.slice(start, renderer.indexOf("}", start));
    assert.match(block, /--codex-plus-nav-bg: transparent !important;/);
    assert.match(block, /var\(--dream-skin-art, none\) var\(--ds-art-position, center\) \/ cover no-repeat fixed/);
    // 变量缺失时必须退回实色底：遮罩、底色都要带兜底，否则整条 background 失效变成全透明。
    assert.match(block, /var\(--codex-plus-dream-veil, linear-gradient\(transparent, transparent\)\)/);
    assert.match(block, /var\(--ds-bg, var\(--codex-plus-bg-primary\)\) !important;/);

    // 引用的梦皮变量与根节点属性必须真实存在于内置梦皮（Windows / macOS 两份），改名时这里先红。
    for (const platform of ["windows", "macos"]) {
      const css = await readFile(new URL(`../../../assets/inject/upstream/dream-skin/${platform}/dream-skin.css`, import.meta.url), "utf8");
      const script = await readFile(new URL(`../../../assets/inject/upstream/dream-skin/${platform}/renderer-inject.js`, import.meta.url), "utf8");
      for (const name of ["--ds-immersive-edge", "--ds-immersive-mid", "--ds-immersive-far", "--ds-task-immersive-edge",
        "--ds-task-immersive-mid", "--ds-task-immersive-far", "--ds-art-position", "--ds-bg", "--ds-panel"]) {
        assert.ok(css.includes(`${name}:`), `${platform} 梦皮缺少 ${name}`);
      }
      assert.match(script, /"--dream-skin-art"/);
      for (const attribute of ["data-dream-art-ready", "data-dream-task-mode", "data-dream-art-task-mode"]) {
        assert.ok(script.includes(`"${attribute}"`), `${platform} 梦皮不再设置 ${attribute}`);
      }
    }
  });

  it("各分片的顶层函数不重名，避免同一闭包里后面的声明静默覆盖前面的", () => {
    // 主题拓展曾覆盖宿主配色函数。closeCodexPlusPage 有意覆盖一次，以额外清理拓展页。
    const names = statements.filter(ts.isFunctionDeclaration).map((fn) => fn.name!.text);
    const duplicates = names.filter((name, index) => names.indexOf(name) !== index);
    assert.deepEqual(duplicates.filter((name) => name !== "closeCodexPlusPage"), []);
    assert.ok(duplicates.length <= 1);
  });

  it("loads and installs market scripts, then selects the installed script and refreshes both panes", async () => {
    const calls: unknown[] = [];
    const bridge = async (path: string, payload: unknown) => {
      calls.push([path, payload]);
      if (path === "/user-scripts/reload") return { scripts: [{ key: "user:app", market_id: "app" }] };
      return { scripts: [{ id: "app" }] };
    };
    const runtime = new Function("postJson", `
      ${rendererSource("loadScriptMarket", "installScriptFromMarket", "codexPlusScriptMarketFromPayload", "codexPlusExtensionsFilters",
        "codexPlusPackageInstalling", "codexPlusPendingScriptReloads", "codexPlusInventoryRequest", "reloadUserScriptsAfterChange",
        "applyCodexPlusUserScripts", "refreshCodexPlusExtensionsView")}
      let codexPlusScriptMarket = {}, codexPlusUserScripts = { scripts: [] }, codexPlusUserScriptsLoaded = false;
      const codexPlusAsk = async (question) => question.options.at(-1);
      let codexPlusExtensionsSelected = { kind: "market", key: "app" };
      const codexPlusExtensionSources = { community: {} }, syncCodexPlusBuiltinExtensionToggles = () => {};
      const codexPlusActiveEntry = () => "extensions", codexPlusExtensionsSelectionDetail = () => codexPlusExtensionsSelected;
      const nav = {}, detail = {}, document = { querySelector: selector => ({
        "[data-codex-plus-page-nav-body]": nav, "[data-codex-plus-extensions-detail]": detail,
      })[selector] };
      const renderCodexPlusExtensionsNav = () => codexPlusUserScripts.scripts[0]?.key;
      const renderCodexPlusExtensionsDetail = () => codexPlusExtensionsSelected, mountCodexPlusExtensionDetail = () => {};
      return { loadScriptMarket, installScriptFromMarket, nav, detail, filters: codexPlusExtensionsFilters };
    `)(bridge);
    assert.deepEqual(runtime.filters, [["market", "市场"], ["installed", "本地"], ["mine", "我发布的"], ["dsh", "dsh 插件"]]);
    await Promise.all([runtime.loadScriptMarket(), runtime.loadScriptMarket()]);
    await runtime.installScriptFromMarket("app");
    assert.deepEqual(calls, [["/script-market/list", {}], ["/script-market/install", { id: "app" }], ["/user-scripts/reload", {}]]);
    assert.equal(runtime.nav.innerHTML, "user:app");
    assert.deepEqual(runtime.detail.innerHTML, { kind: "installed", key: "user:app" });
    await runtime.installScriptFromMarket("app");
    assert.equal(calls.length, 3, "重装旧脚本默认保留本地文件");
  });

  it("rejects embedded documents and non-app URLs before touching the page", () => {
    // 隐去 Node 环境，在首次读取宿主平台时停下，不运行真正的启动流程。
    const inject = new Function("window", "process", "navigator", renderer);
    const entered = new Error("entered app");
    const navigator = { get userAgent(): never { throw entered; } };
    for (const mode of ["iframe", "foreign-self", "no-bridge", "https", "wrong-host", "app", "node"]) {
      const window = { location: { href: mode === "https" ? "https://example.org" : mode === "wrong-host" ? "app://other/" : "app://-/index.html" },
        electronBridge: mode !== "no-bridge" };
      Object.assign(window, { top: mode === "iframe" || mode === "node" ? {} : window, self: mode === "foreign-self" ? {} : window });
      const run = () => inject(window, mode === "node" ? process : undefined, navigator);
      if (mode === "app" || mode === "node") assert.throws(run, (error) => error === entered, mode);
      else assert.doesNotThrow(run, mode);
    }
  });

  it("initializes renderer styles without unresolved template identifiers", async () => {

    const appended = installRendererStyle();

    assert.equal(appended.length, 1);
    assert.match(appended[0].textContent ?? "", /#codex-plus-sidebar-nav/);
  });

  it("themes native select options so dark mode popups stay readable", async () => {
    const css = installRendererStyle()[0].textContent ?? "";
    // 弹出层不跟主题：不显式给选项底色，深色下就是浅色字配白底。
    const rule = css.match(/:is\(\.codex-plus-page-overlay, \.codex-plus-modal-overlay\) select option \{([^}]+)\}/)?.[1] ?? "";
    assert.match(rule, /background-color: var\(--codex-plus-bg-elevated\)/);
    assert.match(rule, /color: var\(--codex-plus-text\)/);
  });

  it("does not override the host document root typography or foreground", async () => {
    const appended = installRendererStyle();
    const css = appended[0].textContent ?? "";
    const rootRule = css.match(/:root\s*\{([^}]*)\}/)?.[1] ?? "";

    assert.doesNotMatch(rootRule, /(?:^|;)\s*font(?:-family)?\s*:/);
    assert.doesNotMatch(rootRule, /(?:^|;)\s*color\s*:/);
    assert.match(css, /:where\([^)]*codex-plus-modal-overlay[^)]*\)\s*\{[^}]*font-family:\s*inherit;/s);
  });

  it("labels settings switches and keeps their checked state in sync while backend controls wait", async () => {
    const createButton = (key: string, title: string, relayUnneeded = false) => {
      const attributes: Record<string, string> = { "data-codex-plus-setting": key };
      return {
        attributes,
        dataset: { relayUnneeded: String(relayUnneeded) } as Record<string, string>,
        disabled: false,
        getAttribute: (name: string) => attributes[name] ?? null,
        setAttribute: (name: string, value: string) => { attributes[name] = value; },
        closest: () => ({ querySelector: () => ({ textContent: title }) }),
      };
    };
    const mapped = createButton("pluginMarketplaceUnlock", "插件市场解锁");
    const local = createButton("threadScrollRestore", "切换对话保留位置");
    const unavailable = createButton("modelWhitelistUnlock", "模型白名单解锁", true);
    const buttons = [mapped, local, unavailable];
    const labelStart = renderer.indexOf('    overlay.querySelectorAll(".codex-plus-toggle[data-codex-plus-setting],');
    const labelEnd = renderer.indexOf("    const closeButton", labelStart);
    assert.ok(labelStart >= 0 && labelEnd > labelStart);
    new Function("overlay", renderer.slice(labelStart, labelEnd))({ querySelectorAll: () => buttons });
    for (const [button, label] of [[mapped, "插件市场解锁"], [local, "切换对话保留位置"], [unavailable, "模型白名单解锁"]] as const) {
      assert.equal(button.attributes.role, "switch");
      assert.equal(button.attributes["aria-label"], label);
      assert.equal(button.attributes["aria-checked"], "false");
    }

    const renderStart = renderer.indexOf("  function renderCodexPlusMenu()");
    const renderEnd = renderer.indexOf("\n  let codexPlusBackendSettings =", renderStart);
    assert.ok(renderStart >= 0 && renderEnd > renderStart);
    const settings: Record<string, boolean> = { pluginMarketplaceUnlock: true, threadScrollRestore: true, modelWhitelistUnlock: true };
    const render = new Function("document", "codexPlusSettings", "codexPlusBackendMappedSettings", "refreshConversationViewControls",
      `let codexPlusBackendSettingsLoaded = false; const codexPlusBackendSettings = {};
${renderer.slice(renderStart, renderEnd)}
return (loaded) => { codexPlusBackendSettingsLoaded = loaded; renderCodexPlusMenu(); };`,
    )(
      { querySelectorAll: (selector: string) => selector === ".codex-plus-toggle[data-codex-plus-setting]" ? buttons : [] },
      () => settings,
      new Set(["pluginMarketplaceUnlock", "modelWhitelistUnlock"]),
      () => {},
      () => {},
    ) as (loaded: boolean) => void;
    render(false);
    assert.equal(mapped.dataset.pending, "true");
    assert.equal(mapped.disabled, true);
    assert.equal(local.dataset.pending, "false");
    assert.equal(local.disabled, false);
    for (const button of buttons) assert.equal(button.attributes["aria-checked"], button.dataset.enabled);
    assert.equal(mapped.attributes["aria-checked"], "true");

    for (const key of Object.keys(settings)) settings[key] = false;
    render(true);
    for (const button of buttons) {
      assert.equal(button.dataset.pending, "false");
      assert.equal(button.dataset.enabled, "false");
      assert.equal(button.attributes["aria-checked"], "false");
    }
    assert.equal(mapped.disabled, false);
    assert.equal(local.disabled, false);
    assert.equal(unavailable.disabled, true, "a relay-unavailable switch stays disabled after settings load");
  });

  it("refreshes backend switches from enabled to disabled without losing their accessible state", async () => {
    const start = renderer.indexOf("  function syncCodexPlusBackendToggleButtons()");
    const end = renderer.indexOf("\n  let codexPlusUserScripts =", start);
    assert.ok(start >= 0 && end > start);
    const settings = { enhancementsEnabled: true };
    const attributes: Record<string, string> = {};
    let attributeWrites = 0;
    const button = {
      dataset: {} as Record<string, string>,
      disabled: true,
      getAttribute: () => "enhancementsEnabled",
      setAttribute: (name: string, value: string) => { attributes[name] = value; attributeWrites += 1; },
    };
    let menuRefreshes = 0;
    const refresh = new Function("document", "codexPlusBackendSettings", "syncStepwisePanel", "runScanStep", "syncCodexPlusTypingEffects", "renderCodexPlusMenu", "scan", "syncCodexPlusSettingsCatalogDescriptions",
      `${renderer.slice(start, end)}\nreturn refreshCodexPlusBackendToggles;`,
    )(
      { querySelectorAll: (selector: string) => selector.startsWith(".codex-plus-toggle") ? [button] : [] },
      settings, () => {}, () => {}, () => {},
      () => { menuRefreshes += 1; }, () => {}, () => {},
    ) as () => void;
    refresh();
    assert.equal(button.dataset.enabled, "true");
    assert.equal(attributes["aria-checked"], "true");
    settings.enhancementsEnabled = false;
    refresh();
    assert.equal(button.dataset.enabled, "false");
    assert.equal(attributes["aria-checked"], "false");
    assert.equal(button.disabled, true, "backend refresh preserves the control's existing disabled state");
    assert.equal(menuRefreshes, 2, "each backend refresh also synchronizes the other settings controls");
    // 心跳每 5 秒同步一次：值没变就不写属性，避免无谓的 DOM 变更触发扫描。
    const writes = attributeWrites;
    refresh();
    assert.equal(attributeWrites, writes);
  });

  it("syncs quota policy only after a successful settings load", async () => {
    const syncs: boolean[] = [];
    const load = new Function("syncOfficialUsagePolicy", `
      ${rendererSource("loadBackendSettings")}
      let loaded;
      const codexRemoteSessionProviderOverrideEnabled = () => false, refreshCodexPlusBackendToggles = () => {},
        loadBackendSettingsState = async () => loaded, emitCodexPlusSettingsLoaded = () => {};
      return value => { loaded = value; return loadBackendSettings(); };
    `)(() => syncs.push(true));
    await load(false);
    assert.equal(syncs.length, 0);
    await load(true);
    assert.deepEqual(syncs, [true]);
  });

  it("keeps image upsells intact and only recognizes actual low-quota banners", () => {
    // 缓存回写、重新注入、观察器清理和混合模式解锁由 official-usage-lifecycle.test.cjs 覆盖。
    const api = new Function("Node", `
      ${rendererSource("isOfficialLowQuotaWindow", "isOfficialLowQuotaSidebarCard", "isOfficialLowQuotaComposerBanner",
        "isOfficialLowQuotaUpsellBanner", "isOfficialLowQuotaComposerAside", "isOfficialUsageStatus", "isImageGenerationUpsell", "rewriteOfficialUsageStatus")}
      return { matches: isOfficialLowQuotaWindow, rewrite: rewriteOfficialUsageStatus };
    `)({ ELEMENT_NODE: 1 });
    const banner = (tagName: string, className: string, attrs: Record<string, string> = {}) => ({
      nodeType: 1, tagName, className, textContent: "Codex 和工作使用额度已用完", getAttribute: (name: string) => attrs[name],
    });
    const labels = { role: "status", "aria-labelledby": "upsell-banner-title-1", "aria-describedby": "upsell-banner-description-1" };
    assert.equal(api.matches(banner("DIV", "", labels)), true);
    assert.equal(api.matches(banner("DIV", "", { ...labels, "aria-labelledby": "other" })), false);
    assert.equal(api.matches(banner("ASIDE", "rounded-3xl")), true);
    assert.equal(api.matches(banner("DIV", "rounded-3xl")), false);
    assert.equal(api.matches(banner("ASIDE", "")), false);
    const rewrite = (banner_type: string) => api.rewrite({ account_id: "account", rate_limit: { allowed: false },
      rate_limit_warning: "warning", rate_limit_upsell: { banner_type } }, { official: true, hideAlerts: true });
    assert.equal(rewrite("usage_limit_reached").rate_limit_upsell, null);
    assert.deepEqual(rewrite("image_generation_limit_reached").rate_limit_upsell, { banner_type: "image_generation_limit_reached" });
    assert.doesNotMatch(rendererSource("scanLightweight"), /syncOfficialUsagePolicy|refreshOfficialUsageAlert|startOfficialUsageWindowBlock|hideOfficialUsageWindowsWithin/);
    assert.doesNotMatch(renderer, /officialUsageAlertCards|refreshOfficialUsageAlertVisibility|codex-plus-hide-usage-alert|mutationTouchesUsageAlert/);
    assert.doesNotMatch(renderer, /__codexPlusApiQuotaGate|installExternalApiQuotaGate|__codexPlusApiQuotaBreakpoint|refreshComposers/);
  });

  it("shows bridge degradation after three successful HTTP fallbacks and recovers only on bridge success (#2169)", async () => {
    const label = { textContent: "", dataset: { status: "" } }, light = { dataset: { status: "" } };
    const health = { lastSuccessAt: 1, failures: 0 };
    const policies: boolean[] = [];
    let reachable = false, fallbacks = 0;
    const window = {
      __codexPlusBridgeHealth: health,
      __codexSessionDeleteBridge: async () => reachable ? { status: "ok", hideOfficialUsageAlert: false } : { status: "failed" },
    };
    const document = {
      querySelector: (selector: string) => selector === "[data-codex-backend-status]" ? label : null,
      querySelectorAll: (selector: string) => selector === "[data-codex-backend-indicator]" ? [light] : [],
    };
    const fetch = async (url: string) => {
      assert.equal(url, "http://helper.test/backend/status");
      fallbacks++;
      return { json: async () => ({ status: "ok", hideOfficialUsageAlert: true }) };
    };
    const check = new Function("window", "document", "fetch", "policies", `
      const helperBase = "http://helper.test", sendCodexPlusDiagnostic = () => {}, withBackendTimeout = request => request;
      const syncBackendSettingsFromHeartbeat = async () => false;
      const syncOfficialUsagePolicy = () => policies.push(window.__CODEX_PLUS_HIDE_OFFICIAL_USAGE_ALERT__);
      const codexPlusHostBridge = (path, payload) => window.__codexSessionDeleteBridge(path, payload);
      ${rendererSource("codexPlusSidebarNavId", "codexPlusBackendStatus", "codexPlusBackendCheckSeq", "codexPlusBackendCheckInFlight",
        "codexPlusBackendFailureCount", "codexPlusBridgeFailureCount", "CODEX_PLUS_BRIDGE_FAILURE_THRESHOLD", "CODEX_PLUS_BACKEND_FAILURE_THRESHOLD",
        "codexPlusBackendGeneration", "recordCodexPlusBridgeSuccess", "recordCodexPlusBridgeFailure", "recordCodexPlusBridgeHealth",
        "postJson", "renderBackendStatus", "checkBackendStatus")}
      window.__codexPlusBackendGeneration = codexPlusBackendGeneration;
      return checkBackendStatus;
    `)(window, document, fetch, policies);
    for (let failures = 1; failures <= 3; failures++) {
      await check();
      assert.equal(health.failures, failures);
      assert.equal(health.lastSuccessAt, 1);
      assert.equal(label.dataset.status, failures < 3 ? "ok" : "degraded");
      assert.equal(light.dataset.status, label.dataset.status);
    }
    assert.equal(label.textContent, "桥接降级，自动修复中");
    reachable = true;
    await check();
    assert.equal(fallbacks, 3);
    assert.deepEqual(policies, [true, true, true, false]);
    assert.equal(health.failures, 0);
    assert.ok(health.lastSuccessAt > 1);
    assert.equal(label.dataset.status, "ok");
    const css = installRendererStyle()[0].textContent ?? "";
    assert.match(css, /\.codex-plus-backend-indicator\[data-status="degraded"\]/);
    assert.match(css, /\.codex-plus-backend-label\[data-status="degraded"\]/);
  });

  it("keeps the Windows cidala skin compatible with the modern main surface", async () => {
    const cidalaRenderer = await readFile(
      new URL("../../../assets/inject/upstream/cidala-tiger/windows/renderer-inject.js", import.meta.url),
      "utf8",
    );

    assert.match(cidalaRenderer, /MainContentSurface/);
    assert.match(cidalaRenderer, /data-codex-plus-dream-surface/);
    assert.match(cidalaRenderer, /ensureShellMain/);
  });
});

describe("native-style extension and sponsor discovery", () => {
  function segment(source: string, from: string, to: string) {
    const start = source.indexOf(from);
    const end = source.indexOf(to, start);
    assert.ok(start >= 0 && end > start, `missing renderer segment: ${from}`);
    return source.slice(start, end);
  }
  function escapeSource(renderer: string) {
    return segment(renderer, "  function escapeHtml(value)", "  function confirmDelete(");
  }
  function extensionRuntime(renderer: string, options: { sources?: boolean } = {}) {
    const icon = renderer.match(/^  const codexPlusDefaultExtensionIconPath = .+;$/m)?.[0];
    assert.ok(icon);
    // 带上「社区 / 我发布的 / dsh 插件」分片时，桥接与对话框用桩：调用记进 calls，返回 responses 里的值。
    const sources = options.sources
      ? `const calls = [], responses = {};
const postJson = async (path, body) => { calls.push([path, body]); const reply = responses[path + ":" + body.action]; return typeof reply === "function" ? reply(body) : reply ?? { status: "failed", message: "no stub" }; };
// 主区重画走真实的 refreshCodexPlusExtensionsView；不在拓展页时它直接返回，这里不需要画。
const codexPlusActiveEntry = () => "";
const navigator = { clipboard: { writeText: async (url) => calls.push(["copy", url]) } };
let askAnswer = null; const asks = []; const codexPlusAsk = async (question) => { asks.push(question); return askAnswer; };
const showToast = () => {}; const reloadUserScriptsAfterChange = async () => { calls.push(["reload"]); };
// 排序菜单开合会挂 / 摘 window 上的按键监听、找菜单节点；这里只需要它们存在。
const window = { addEventListener() {}, removeEventListener() {} };
const codexPlusTranslationProfile = () => null;
${segment(renderer, "  function codexPlusTf(", "  // 供打包分片")}
${segment(renderer, "  function codexPlusPackagePermissionLines(", "  async function installPackageFromMarket(")}
${segment(renderer, "  const codexPlusExtensionSources = {", "  // ── 事件 ──")}
${segment(renderer, "  function codexPlusDshPluginById(", "  // ── 拓展页分栏到此为止 ──")}`
      : `const codexPlusExtensionSources = { community: { preparing: "" } }, calls = [], responses = {}, asks = []; let askAnswer = null;
const codexPlusExtensionSourceCall = async () => ({ status: "ok", markdown: "" });`;
    return new Function(`${icon}\n${escapeSource(renderer)}
const document = { querySelector: () => null, querySelectorAll: () => [] };
let codexPlusUserScripts = { scripts: [] }, codexPlusUserScriptsLoaded = false;
let codexPlusScriptMarket = { scripts: [], packages: [], loaded: false, loading: false, message: "" };
let codexPlusExtensionsQuery = "", codexPlusExtensionsFilter = "market", codexPlusExtensionsSelected = null;
let codexPlusPackageInstalling = "";
${segment(renderer, "  function parseCodexVersionParts(", "  function codexPluginUnlockStrategy(")}
const codexPlusUiIsEnglish = () => false, codexPlusUiWantsTranslation = () => false, codexPlusResolveText = (value) => value?.zh || value || "";
${segment(renderer, "  function userScriptStatusLabel(", "  async function uninstallUserScript(")}
${segment(renderer, "  function codexPlusExtensionsEntries()", "  const codexPlusAdsUrl =")}
${segment(renderer, "  let codexPlusExtensionsDetailTab =", "  // 拓展页的「社区 / 我发布的 / dsh 插件」")}
${sources}
return {
  nav: renderCodexPlusExtensionsNav, overview: renderCodexPlusExtensionsOverview, detail: renderCodexPlusExtensionsDetail,
  sources: codexPlusExtensionSources, calls, responses, asks,
  answer(value) { askAnswer = value; },
  click(target) { return handleCodexPlusExtensionSourcesClick(target); },
  input(target) { return handleCodexPlusExtensionSourcesInput(target); },
  load(filter, force) { codexPlusExtensionSourceEnsureLoaded(filter, force); },
  configure(scripts, market, options = {}) {
    codexPlusUserScripts = { scripts }; codexPlusUserScriptsLoaded = options.userLoaded ?? true;
    codexPlusScriptMarket = { scripts: market, packages: options.packages || [], loaded: options.marketLoaded ?? true, loading: options.loading ?? false, message: options.message || "" };
    codexPlusPackageInstalling = options.installing || "";
    if (codexPlusExtensionSources && options.marketSort) codexPlusExtensionSources.marketSort = options.marketSort;
    codexPlusExtensionsQuery = options.query || ""; codexPlusExtensionsFilter = options.filter || "market";
    codexPlusExtensionsSelected = options.selected || null;
  }
};`)() as {
      nav: () => string; overview: () => string; detail: () => string;
      configure: (scripts: Record<string, unknown>[], market: Record<string, unknown>[], options?: Record<string, unknown>) => void;
      sources: Record<string, any>; calls: unknown[][]; responses: Record<string, unknown>; asks: any[];
      input: (target: unknown) => boolean;
      answer: (value: unknown) => void; click: (target: unknown) => boolean; load: (filter: string, force?: boolean) => void;
    };
  }

  it("hot-reloads user scripts after toggling or uninstalling so the page actually drops them", async () => {
    const harness = new Function("bridge", `
const calls = [], toasts = [], toastOptions = [];
let codexPlusExtensionsSelected = { kind: "installed", key: "user:pomodoro" };
let codexPlusUserScripts = { scripts: [] }, codexPlusUserScriptsLoaded = false;
const window = { __codexPlusUserScripts: { scripts: {} } };
const postJson = async (path, payload) => { calls.push(path); return bridge(path, payload); };
const showToast = (message, options) => { toasts.push(message); toastOptions.push(options); };
const refreshCodexPlusExtensionsView = () => calls.push("refresh");
const syncCodexPlusBuiltinExtensionToggles = () => {}, codexPlusActiveEntry = () => null;
${segment(renderer, "  async function uninstallUserScript(", "  /** 左面板的导航项。")}
${segment(renderer, "  let codexPlusInventoryRequest =", "  /**\n   * 拉市场清单。")}
return { calls, toasts, toastOptions, setUserScriptEnabled, uninstallUserScript, selected: () => codexPlusExtensionsSelected, scripts: () => codexPlusUserScripts.scripts };`);
    const ok = harness(async (path: string) => (path === "/user-scripts/delete" ? {} : { scripts: [] }));
    await ok.setUserScriptEnabled("user:pomodoro", false);
    assert.deepEqual(ok.calls, ["/user-scripts/set-script-enabled", "/user-scripts/reload"]);
    assert.deepEqual(ok.toasts, []);

    const refused = harness(async () => ({ status: "failed", message: "写入被拒绝" }));
    await refused.setUserScriptEnabled("user:pomodoro", true);
    assert.deepEqual(refused.calls, ["/user-scripts/set-script-enabled"]);
    assert.deepEqual(refused.toasts, ["写入被拒绝"]);

    const toggles = harness(async () => ({ scripts: [] }));
    await Promise.all([toggles.setUserScriptEnabled("user:pomodoro", true), toggles.setUserScriptEnabled("user:pomodoro", true)]);
    assert.deepEqual(toggles.calls, ["/user-scripts/set-script-enabled", "/user-scripts/reload"]);

    const uninstall = harness(async () => ({ scripts: [] }));
    await uninstall.uninstallUserScript("user:pomodoro");
    assert.deepEqual(uninstall.calls, ["/user-scripts/delete", "/user-scripts/reload"]);
    assert.equal(uninstall.selected(), null);

    // 页面没连上时重载失败：提示用户，清单照样刷新，开关状态不至于错。
    const failed = harness(async (path: string) => (path === "/user-scripts/reload" ? { status: "failed", message: "Codex 页面尚未连接" } : { scripts: [] }));
    await failed.setUserScriptEnabled("user:pomodoro", true);
    assert.deepEqual(failed.calls, ["/user-scripts/set-script-enabled", "/user-scripts/reload", "/user-scripts/list"]);
    assert.equal(failed.toasts.length, 1);
    assert.match(failed.toasts[0], /Codex 页面尚未连接/);

    const unknown = harness(async (path: string) => (path === "/user-scripts/reload"
      ? { status: "unknown", message: "热重载超时，执行结果尚未确认" }
      : { scripts: [{ enabled: false, status: "disabled" }, { enabled: true, status: "loaded" }] }));
    await unknown.setUserScriptEnabled("user:pomodoro", false);
    assert.deepEqual(unknown.calls, ["/user-scripts/set-script-enabled", "/user-scripts/reload", "/user-scripts/list"]);
    assert.deepEqual(unknown.toasts, ["热重载超时，执行结果尚未确认"]);
    assert.equal(unknown.toastOptions[0].type, "warn");
    assert.deepEqual(unknown.scripts().map((script: { status: string }) => script.status), ["unknown", "unknown"]);
  });

  it("管理器重载和配置更新会刷新已打开的侧栏，不上传完整脚本对象", async () => {
    const rt = new Function(`
let codexPlusUserScripts = { scripts: [] }, codexPlusUserScriptsLoaded = false;
const replies = [], updates = [], codexPlusMountedSettingsPanel = null;
const codexPlusExtensionSources = { mine: { loaded: true }, community: { loaded: true } };
const codexPlusExtensionsFilter = "mine";
const clearCodexPlusExtensionReadmes = () => updates.push("clear");
const loadCodexPlusPublished = force => updates.push(force);
const window = { __codexPlusUserScripts: { scripts: { "user:demo": { status: "loaded", error: "", manifest: { config: { label: "hidden" } } } } } };
const codexPlusActiveEntry = () => "extensions";
const codexPlusExtensionsSelectionDetail = () => ({ local: codexPlusUserScripts.scripts[0] });
const refreshCodexPlusExtensionsView = () => updates.push(codexPlusUserScripts.scripts[0].package.config.label);
const syncCodexPlusBuiltinExtensionToggles = () => {};
const postJson = async (path, payload) => {
  replies.push([path, payload]);
  return { enabled: true, scripts: [{ key: "user:demo", enabled: true, status: "loaded", package: { config: { label: "first" } } }] };
};
${segment(renderer, "  async function uninstallUserScript(", "  /** 左面板的导航项。")}
${segment(renderer, "  let codexPlusInventoryRequest =", "  /**\n   * 拉市场清单。")}
${segment(renderer, "  window.__codexPlusUserScripts.inventoryChanged =", "  window.codexPlus = buildCodexPlusExtensionApi();")}
return { changed: window.__codexPlusUserScripts.inventoryChanged, published: window.__codexPlusUserScripts.publishedChanged, replies, updates };`)();
    rt.changed();
    await Promise.resolve();
    assert.deepEqual(rt.updates, ["first"]);
    assert.deepEqual(rt.replies, [["/user-scripts/list", { runtime_status: { "user:demo": { status: "loaded", error: "" } } }]]);
    rt.changed("user:demo", { label: "next" });
    assert.deepEqual(rt.updates, ["first", "next"]);
    assert.equal(rt.replies.length, 1);
    rt.published();
    await Promise.resolve();
    assert.deepEqual(rt.updates, ["first", "next", "clear", true, "first"]);
    assert.equal(rt.replies.length, 2);
  });

  it("keeps the 拓展 page nav when extension hosts refresh it without a tab", async () => {
    const pageNav = (activeTab: string) => new Function("activeTab", `
const codexPlusExtensionsTab = "extensions";
const title = { textContent: "拓展" }, body = { innerHTML: "" };
const document = { querySelector: (selector) => ({
  "[data-codex-plus-page-nav-body]": body,
  ".codex-plus-page-nav-title": title,
  ".codex-plus-modal-content": { dataset: { codexPlusActiveTab: activeTab } },
})[selector] };
const renderCodexPlusPageNavItems = (tab) => "items:" + tab;
${segment(renderer, "  function codexPlusModalTab(", "  // ── 设置项清单")}
${segment(renderer, "  function refreshCodexPlusPageNav(", "  /**\n   * 脚本清单变化后同步左面板")}
refreshCodexPlusPageNav();
return { title: title.textContent, body: body.innerHTML };`)(activeTab) as { title: string; body: string };
    // 拓展注册 / 撤销后统一刷新不带 tab：拓展页仍是拓展列表，不能换成 Codex++ 主页导航。
    assert.deepEqual(pageNav("extensions"), { title: "拓展", body: "items:extensions" });
    assert.deepEqual(pageNav("home"), { title: "Codex++", body: "items:home" });
    // 统一刷新确实是无参调用，这条默认值才有意义。
    assert.match(renderer, /for \(const refresh of \[\s*refreshCodexPlusPageNav,/);
  });

  it("rebuilds nav entries left by an earlier injection so their stale handlers stop opening the old page", async () => {
    const reusable = (generation: number, latest: number, node: Record<string, unknown>) => new Function("window", "node", `
const codexPlusBackendGeneration = ${generation};
${segment(renderer, "  function codexPlusNavEntryReusable(", "  function createCodexPlusRailButton(")}
return codexPlusNavEntryReusable(node);`)({ __codexPlusBackendGeneration: latest }, node) as boolean;
    // 本代建的按钮照常沿用。
    assert.equal(reusable(2, 2, { __codexPlusGeneration: 2 }), true);
    // 最新一代遇到上一代（或更早不带代次）的按钮：重建，换上新闭包。
    assert.equal(reusable(2, 2, { __codexPlusGeneration: 1 }), false);
    assert.equal(reusable(2, 2, {}), false);
    // 旧代还在跑也不去动新代的按钮，两代不会来回抢。
    assert.equal(reusable(1, 2, { __codexPlusGeneration: 2 }), true);
    // 两处按 id 复用入口的地方都要过这道检查。
    assert.equal(renderer.match(/\|\| !codexPlusNavEntryReusable\(wrapper\)\)/g)?.length, 2);
  });

  it("filters installed and market entries, escapes their data and keeps actions outside selection buttons", async () => {
    const runtime = extensionRuntime(renderer);
    const scripts = [
      { key: 'user"&', name: "Owned <user>", source: "user", market_id: "owned", enabled: true, status: "loaded" },
      { key: "builtin.js", name: "Builtin", source: "builtin", enabled: false, status: "disabled" },
    ];
    const market = [
      { id: "owned", name: "Owned market", description: "Owned-document", icon: "https://example.test/owned.png", tags: ["owned-tag"], version: "2" },
      { id: 'available"&', name: "Available <script>", description: 'Catalog <docs> & "more"', tags: ["catalog"], author: "Author", version: "1", icon: "https://example.test/logo.png?x=1&y=2" },
    ];
    runtime.configure(scripts, market);
    const nav = runtime.nav();
    assert.ok(nav.includes('data-codex-extensions-select="installed:user&quot;&amp;"'));
    assert.ok(nav.includes('data-codex-extensions-select="installed:builtin.js"'));
    assert.ok(nav.includes('data-codex-extensions-browse="market"'));
    assert.doesNotMatch(nav, /data-codex-market-install|data-codex-extensions-search/);
    // 已安装条目没有 item，图标需按 market_id 回查；内置项没有市场记录仍能显示。
    assert.ok(nav.includes('src="https://example.test/owned.png"'));
    assert.ok(nav.includes('class="codex-plus-page-nav-item-icon"'));
    assert.ok(nav.includes('class="codex-plus-page-nav-item-state" data-state="on"'));
    assert.ok(nav.includes('class="codex-plus-page-nav-item-state" data-state="off"'));
    assert.doesNotMatch(nav, /data-codex-user-script-key/);
    const overview = runtime.overview();
    assert.ok(overview.includes('data-codex-extensions-select="market:available&quot;&amp;"'));
    assert.ok(overview.includes('data-codex-market-install="available&quot;&amp;"'));
    assert.ok(overview.includes("Available &lt;script&gt;"));
    assert.ok(overview.includes("Catalog &lt;docs&gt; &amp; &quot;more&quot;"));
    assert.ok(overview.includes('src="https://example.test/logo.png?x=1&amp;y=2"'));
    assert.doesNotMatch(overview, /<script>|Builtin/);
    // 精选和管理器一样分「已安装」「可安装」两节：装过的市场脚本列在已安装里，点开看本地详情。
    const [installedPart, availablePart] = overview.split("可安装");
    assert.match(installedPart, /已安装 <span class="codex-plus-discovery-section-count">1<\/span>/);
    assert.ok(installedPart.includes("Owned market"));
    assert.ok(installedPart.includes('data-codex-extensions-select="installed:user&quot;&amp;"'));
    assert.ok(installedPart.includes("已安装"));
    assert.match(installedPart, /data-codex-user-script-key="user&quot;&amp;"/);
    assert.match(installedPart, /role="menuitem" data-codex-market-install="owned">重新安装/);
    assert.match(installedPart, /role="menuitem" data-codex-extensions-uninstall="user&quot;&amp;" data-danger="true">删除本地拓展/);
    assert.doesNotMatch(availablePart, /Owned market/);
    const cards = Array.from(overview.matchAll(/<article class="codex-plus-extension-card">([\s\S]*?)<\/article>/g));
    assert.equal(cards.length, 2);
    for (const [, card] of cards) {
      assert.match(card, /<\/button>\s*<div class="codex-plus-extension-card-actions"><span class="codex-plus-extension-card-meta"/);
      assert.match(card, /class="codex-plus-extension-card-buttons"><button/);
      assert.doesNotMatch(card, /<button\b(?:(?!<\/button>)[\s\S])*<button\b/);
    }
    assert.equal(runtime.detail(), overview, "opening extensions initially displays the browse results");

    runtime.configure(scripts, market, { filter: "installed" });
    const installed = runtime.overview();
    assert.ok(installed.includes("Owned market"), "installed market scripts use their catalog display name");
    // 本地分「已启用」「未启用」两节。
    assert.ok(installed.indexOf("已启用") < installed.indexOf("Owned market") && installed.indexOf("Owned market") < installed.indexOf("未启用"));
    assert.ok(installed.includes('data-codex-user-script-key="user&quot;&amp;"'));
    assert.ok(installed.includes('role="switch" aria-checked="true"'));
    assert.ok(installed.includes('role="switch" aria-checked="false"'));
    assert.doesNotMatch(installed, /Available/);
    assert.match(installed, /data-codex-market-install="owned">重新安装/);
    runtime.configure(scripts, market, { filter: "installed", query: "OWNED-DOCUMENT" });
    assert.ok(runtime.overview().includes('data-codex-user-script-key="user&quot;&amp;"'));
    assert.doesNotMatch(runtime.overview(), /Builtin/);
    runtime.configure(scripts, market, { filter: "installed", query: "Owned <user>" });
    assert.ok(runtime.overview().includes('data-codex-user-script-key="user&quot;&amp;"'), "the original local name remains searchable");
    runtime.configure(scripts, market, { filter: "installed", query: 'user"&' });
    assert.ok(runtime.overview().includes('data-codex-user-script-key="user&quot;&amp;"'), "the local script key remains searchable");
    runtime.configure(scripts, market, { query: "CATALOG" });
    assert.ok(runtime.overview().includes("Available &lt;script&gt;"));
    runtime.configure(scripts, market, { selected: { kind: "installed", key: 'user"&' } });
    assert.ok(runtime.nav().includes('data-codex-extensions-select="installed:user&quot;&amp;" data-active="true"'));
    assert.ok(runtime.detail().includes('data-codex-extensions-uninstall="user&quot;&amp;"'));
    runtime.configure(scripts, market, { selected: { kind: "market", key: 'available"&' } });
    assert.match(runtime.detail(), /<button[^>]*codex-plus-extensions-detail-primary[^>]*data-codex-market-install="available&quot;&amp;"/);
    runtime.configure(scripts, market, { selected: { kind: "installed", key: "builtin.js" } });
    assert.doesNotMatch(runtime.detail(), /data-codex-extensions-uninstall/);
  });

  it("大图按键只在多图预览中接管左右键，保留组合键和退出操作", async () => {
    const keydown = new Function(`${rendererSource("codexPlusPreviewKeydown")}
      return codexPlusPreviewKeydown;`)();
    const actions: string[] = [];
    const event = {
      target: { closest: (selector: string) => {
        assert.equal(selector, "dialog.codex-plus-extension-preview[open]");
        return { querySelector: (step: string) => ({ click: () => actions.push(step) }) };
      } },
      preventDefault: () => actions.push("prevent"),
      stopImmediatePropagation: () => actions.push("stop"),
    };
    keydown({ ...event, key: "ArrowLeft", altKey: true });
    keydown({ ...event, key: "Escape" });
    keydown({ ...event, key: "ArrowRight", target: { closest: () => null } });
    keydown({ ...event, key: "ArrowLeft", target: { closest: () => ({ querySelector: () => null }) } });
    assert.equal(actions.length, 0);
    for (const key of ["ArrowRight", "ArrowLeft"]) keydown({ ...event, key });
    assert.deepEqual(actions, ["prevent", "stop", '[data-preview-step="1"]', "prevent", "stop", '[data-preview-step="-1"]']);
  });

  it("侧栏实际加载管理器的拓展卡片样式，宽屏容器排五列", async () => {
    const css = installRendererStyle()[0].textContent!;
    const cards = await readFile(new URL("./extension-cards.css", import.meta.url), "utf8");
    assert.ok(css.includes(cards.replace(/\r\n/g, "\n").trim()));
    const grid = cards.match(/grid-template-columns: repeat\(auto-fill, minmax\(min\((\d+)px, 100%\), 1fr\)\);\s*gap: \d+px (\d+)px;/);
    assert.ok(grid);
    const [, min, gap] = grid.map(Number);
    assert.deepEqual([604, 846, 994, 1344].map(width => Math.floor((width + gap) / (min + gap))), [2, 3, 4, 5]);
  });

  it("lists curated packages like the manager's 精选: official first, badge, GitHub avatars, pinned install", async () => {
    const runtime = extensionRuntime(renderer);
    const packages = [
      { kind: "package", id: "request-toasts", name: "请求滚动提示", description: "toasts", repo: "BigPizzaV3/codexpp-request-toasts", official: true, version: "0.2.0", tag: "v0.2.0", sha: "a".repeat(40), installed: false, localSource: false, tags: [] },
      { kind: "package", id: "rice-maid-pet", name: "大肥鱼吃米饭桌宠", description: "pet", repo: "BigPizzaV3/codexpp-rice-maid-pet", official: true, version: "1.0.2", sha: "b".repeat(40), installed: true, localSource: true, installedVersion: "1.0.2", updateAvailable: false, tags: [] },
      { kind: "package", id: "ice-tea", name: "冰红茶语音按钮", description: "tea", repo: "BigPizzaV3/codexpp-ice-tea", official: false, version: "0.1.0", sha: "c".repeat(40), installed: false, tags: [] },
    ];
    const market = [
      { id: "relay", name: "Codex Relay Balance", homepage: "https://github.com/BigPizzaV3/CodexPlusPlusScriptMarket", version: "1", tags: [] },
      { id: "matrix", name: "Codex Model Matrix", homepage: "https://github.com/Xiazhixuan119748/Codex-Model-Matrix", version: "1", tags: [] },
    ];
    const scripts = [{ key: "user:rice-maid-pet", kind: "package", name: "Agent 桌宠", source: "user", enabled: true, status: "loaded", package: { id: "rice-maid-pet", repo: "bigpizzav3/codexpp-rice-maid-pet", channel: "local", version: "1.0.3" } }];
    runtime.configure(scripts, market, { packages });
    const overview = runtime.overview();
    const names = Array.from(overview.matchAll(/codex-plus-extension-card-title">([^<]+)</g)).map((match) => match[1]);
    // 「已安装」一节先列本机已装的（含本机源码）；「可安装」里拓展包排在单文件脚本前面。
    assert.deepEqual(names, ["Agent 桌宠", "请求滚动提示", "冰红茶语音按钮", "Codex Relay Balance", "Codex Model Matrix"]);
    assert.match(overview, /本机源码/);
    assert.match(overview, /class="ext-cover-version">· v1\.0\.3/);
    assert.ok(overview.includes('data-codex-package-install="request-toasts"'));
    assert.doesNotMatch(overview, /data-codex-market-install="request-toasts"|data-codex-package-install="relay"/);
    assert.equal(overview.match(/codex-plus-extension-official/g)?.length, 2, "only official packages carry the badge");
    // 头像与管理器同一套取法：拓展包用仓库作者，脚本用主页仓库作者，主页是市场仓库本身时不用头像。
    assert.ok(overview.includes('src="https://github.com/BigPizzaV3.png?size=64"'));
    assert.ok(overview.includes('src="https://github.com/Xiazhixuan119748.png?size=64"'));
    const relayCard = overview.split("<article").find((card) => card.includes("Codex Relay Balance")) || "";
    assert.doesNotMatch(relayCard, /<img/);
    // 精选排序：选「名称」后脚本按名称排，拓展包仍在前。
    const sortRuntime = extensionRuntime(renderer, { sources: true });
    sortRuntime.configure(scripts, market, { packages, marketSort: "name" });
    const sorted = Array.from(sortRuntime.overview().matchAll(/codex-plus-extension-card-title">([^<]+)</g)).map((match) => match[1]);
    assert.deepEqual(sorted.slice(-2), ["Codex Model Matrix", "Codex Relay Balance"]);
    // 排序是仿 Codex 原生下拉的胶囊按钮 + 自绘菜单，不用原生 select（弹出层不跟主题）。
    let html = sortRuntime.overview();
    assert.doesNotMatch(html, /<select/);
    assert.match(html, /<button type="button" class="codex-plus-menu-trigger" data-codex-extensions-sort-toggle="market" aria-haspopup="menu" aria-expanded="false"[^>]*><span>名称<\/span>/);
    assert.doesNotMatch(html, /codex-plus-extensions-sort-menu/, "the sort menu stays closed until the trigger is clicked");
    sortRuntime.click(fakeTarget({ "data-codex-copy-install-link": "BigPizzaV3/codexpp-request-toasts" }));
    await settle();
    assert.deepEqual(sortRuntime.calls.at(-1), ["copy", "codexplusplus://v1/extension/install?repo=BigPizzaV3%2Fcodexpp-request-toasts&id=request-toasts&channel=official&source=codex"]);
    assert.equal(sortRuntime.click(fakeTarget({ "data-codex-extensions-sort-toggle": "market" })), true);
    html = sortRuntime.overview();
    assert.match(html, /aria-expanded="true"/);
    const items = Array.from(html.matchAll(/role="menuitemradio" aria-checked="(true|false)" data-codex-extensions-sort-value="(\w+)"><span class="codex-plus-menu-item-label">([^<]+)</g)).map((match) => [match[2], match[3], match[1]]);
    assert.deepEqual(items, [["default", "默认顺序", "false"], ["updated", "最近更新", "false"], ["stars", "星数", "false"], ["name", "名称", "true"]]);
    assert.equal(html.match(/M12\.7216 2\.99666/g)?.length, 1, "only the selected item carries the check mark");
    // 选一项：改排序并收起菜单。
    assert.equal(sortRuntime.click(fakeTarget({ "data-codex-extensions-sort-value": "updated" })), true);
    assert.equal(sortRuntime.sources.marketSort, "updated");
    assert.doesNotMatch(sortRuntime.overview(), /codex-plus-extensions-sort-menu/);
    // 点菜单外面：收起，但不吞这次点击（交给后面的处理）。
    sortRuntime.click(fakeTarget({ "data-codex-extensions-sort-toggle": "market" }));
    const outside = { closest: (selector: string) => (selector === "[data-codex-extensions-browse]" ? {} : null), getAttribute: () => null };
    assert.equal(sortRuntime.click(outside), false);
    assert.equal(sortRuntime.sources.sortMenu, "");

    runtime.configure(scripts, market, { packages, selected: { kind: "market", key: "request-toasts" } });
    const detail = runtime.detail();
    assert.ok(detail.includes('data-codex-package-install="request-toasts"'));
    assert.ok(detail.includes("codex-plus-extension-official"));
    runtime.configure(scripts, market, { packages, installing: "request-toasts", selected: { kind: "market", key: "request-toasts" } });
    assert.match(runtime.detail(), /disabled>正在准备…/);
    // 已装的拓展包回查清单拿到头像；本机源码不提示更新。
    runtime.configure(scripts, market, { packages, selected: { kind: "installed", key: "user:rice-maid-pet" } });
    assert.ok(runtime.detail().includes('src="https://github.com/BigPizzaV3.png?size=64"'));
    assert.doesNotMatch(runtime.detail(), /可更新/);
    assert.match(runtime.detail(), /data-codex-package-install="rice-maid-pet">重新安装/);
    const updatable = packages.map((item) => item.id === "rice-maid-pet" ? { ...item, localSource: false, updateAvailable: true, version: "1.1.0", tag: "v1.1.0" } : item);
    runtime.configure(scripts, market, { packages: updatable, selected: { kind: "installed", key: "user:rice-maid-pet" } });
    assert.match(runtime.detail(), /data-codex-package-install="rice-maid-pet">更新/);
    const downloaded = scripts.map((script) => ({ ...script, package: { ...script.package, channel: "official" } }));
    runtime.configure(downloaded, market, { packages: updatable, selected: { kind: "installed", key: "user:rice-maid-pet" } });
    assert.match(runtime.detail(), /data-codex-package-install="rice-maid-pet"[^>]*>更新/);
    assert.match(runtime.detail(), /有新版本 v1\.1\.0 可更新/);
  });

  // 假的点击目标：closest("[data-x]") 命中 attrs 里有的属性就返回自己。
  function fakeTarget(attrs: Record<string, string>, disabled = false) {
    const node = {
      disabled,
      getAttribute: (name: string) => attrs[name] ?? null,
      closest: (selector: string) => (attrs[selector.replace(/^\[|\]$/g, "")] !== undefined ? node : null),
    };
    return node;
  }
  const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

  it("renders the 社区 pane like the manager and installs through prepare → confirm → install", async () => {
    const runtime = extensionRuntime(renderer, { sources: true });
    const permissions = { backend: "server.js", hooks: [], gatewayRequest: 0, gatewayResponse: 0, tools: [], routes: [], renderer: [] };
    const entry = (repo: string, extra: Record<string, unknown> = {}) => ({ repo, url: `https://github.com/${repo}`, owner: repo.split("/")[0], ownerAvatar: `https://github.com/${repo.split("/")[0]}.png`, name: repo.split("/")[1], id: repo.split("/")[1], description: `${repo} <desc>`, stars: 1, pushedAt: "2026-11-01", compatible: true, engine: 1, keywords: [], permissions, installed: null, ...extra });
    let listCalls = 0;
    runtime.responses["/extension-market/community:list"] = () => { listCalls += 1; return { enabled: true, fetchedAt: Math.floor(Date.now() / 1000) - 120, problems: [], message: "", entries: [
      entry("alice/low", { stars: 3 }),
      entry("bob/high", { stars: 9 }),
      entry("eve/old", { stars: 99, compatible: false, engine: 9 }),
      entry("mallory/sus", { stars: 5, warnings: ["名字仿冒官方"] }),
      entry("me/mine", { version: "0.4.0", installed: { channel: "local", version: "0.3.0" } }),
      entry("carol/done", { installed: { channel: "community", version: "1.0.0", tag: "v1.0.0" } }),
    ] }; };
    runtime.load("community");
    await settle();
    runtime.configure([
      { key: "user:mine", name: "mine", source: "user", kind: "package", package: { repo: "me/mine", id: "mine", channel: "local", version: "0.3.1", settingsPage: true } },
      { key: "user:done", name: "done", source: "user", kind: "package", package: { repo: "carol/done", id: "done", channel: "community", version: "1.0.0" } },
    ], [], { filter: "community" });
    const html = runtime.overview();
    assert.match(html, /社区拓展未经 Codex\+\+ 审核/);
    assert.match(html, /列表更新于 2 分钟前/);
    const names = Array.from(html.matchAll(/codex-plus-extension-card-title">([^<]+)</g)).map((match) => match[1]);
    // 已安装在前；可安装按星数，需要更新 Codex++ 的排最后。
    assert.deepEqual(names, ["mine", "done", "high", "sus", "low", "old"]);
    assert.ok(html.includes("bob/high &lt;desc&gt;"));
    assert.match(html, /data-tone="danger" title="名字仿冒官方">可疑/);
    assert.match(html, />需要更新 Codex\+\+</);
    assert.match(html, /后台进程/);
    assert.match(html, /本机源码/);
    assert.match(html, /class="ext-cover-version">· v0\.3\.1/);
    assert.match(html, /class="ext-cover-version">· v1\.0\.0/);
    assert.match(html, /data-codex-extensions-settings="user:mine"/);
    assert.match(html, /data-codex-user-script-key="user:mine"/);
    assert.match(html, /role="menuitem" data-codex-community-install="me\/mine">更新/);
    assert.match(html, /data-codex-community-install="eve\/old"[^>]*disabled/);
    assert.match(html, /<a class="codex-plus-extension-card-select" href="https:\/\/github.com\/bob\/high" target="_blank"/);
    // 排序：名称。
    runtime.sources.communitySort = "name";
    const byName = Array.from(runtime.overview().matchAll(/codex-plus-extension-card-title">([^<]+)</g)).map((match) => match[1]);
    assert.deepEqual(byName.slice(2), ["high", "low", "sus", "old"]);

    runtime.responses["/extension-market/community:prepare"] = { token: "t-1", repo: "bob/high", name: "high", channel: "community", permissions, conflict: null, sha: "f".repeat(40) };
    runtime.responses["/extension-market/community:install"] = { hooksAdded: true };
    runtime.responses["/extension-market/community:discard"] = { status: "ok" };
    runtime.answer({ value: "enable" });
    assert.equal(runtime.click(fakeTarget({ "data-codex-community-install": "bob/high" })), true);
    await settle(); await settle();
    const actions = runtime.calls.map((call) => (call[1] as { action?: string } | undefined)?.action ?? call[0]);
    assert.deepEqual(actions.slice(-4), ["prepare", "install", "reload", "list"]);
    assert.deepEqual(runtime.calls.find((call) => (call[1] as { action?: string })?.action === "install")?.[1], { action: "install", payload: { token: "t-1", enable: true, replace: false } });
    assert.match(runtime.sources.community.notice, /拓展已安装并启用。Codex 配置里新增了「Codex\+\+ 拓展钩子」/);
    assert.equal(listCalls, 2);

    runtime.answer(null);
    runtime.click(fakeTarget({ "data-codex-community-install": "bob/high" }));
    await settle(); await settle();
    assert.equal((runtime.calls.at(-1)?.[1] as { action: string }).action, "discard");
    runtime.responses["/extension-market/community:prepare"] = { token: "t-2", repo: "me/mine", id: "mine", permissions, conflict: {source: "local"} };
    runtime.answer({value: "keep"});
    runtime.click(fakeTarget({ "data-codex-community-install": "me/mine" }));
    await settle();
    assert.equal(runtime.asks.at(-1).options.at(-1).value, "keep");
    assert.match(runtime.asks.at(-1).message, /本地文件.*备份/);
    assert.equal((runtime.calls.at(-1)?.[1] as { action: string }).action, "discard");

    const mine = { key: "user:mine", name: "mine", source: "user", kind: "package",
      package: { repo: "me/mine", id: "mine", channel: "local", version: "0.3.1", filesModified: true } };
    for (const selected of [{ kind: "installed", key: "user:mine" }, { kind: "community", key: "me/mine" }]) {
      runtime.configure([mine], [], { filter: "community", selected });
      const detail = runtime.detail();
      assert.match(detail, /data-codex-community-install="me\/mine">更新/);
      assert.match(detail, /<dt>市场版本<\/dt><dd>v0\.4\.0<\/dd><dt>本地版本<\/dt><dd>v0\.3\.1 <span[^>]*>有改动<\/span><\/dd>/);
      assert.doesNotMatch(detail, /<dt>本地文件/);
    }
    runtime.configure([mine], [], { filter: "community" });
    // 关掉社区：只显示已关闭的说明，不再列条目。
    runtime.responses["/extension-market/community:setEnabled"] = { enabled: false, entries: [] };
    runtime.click(fakeTarget({ "data-codex-community-enabled": "true" }));
    await settle();
    assert.match(runtime.overview(), /社区拓展已关闭，不会访问 GitHub。/);
  });

  it("merges curated and community extensions into 市场 and deduplicates overlapping repos", async () => {
    const runtime = extensionRuntime(renderer, { sources: true });
    const permissions = { backend: "", hooks: [], gatewayRequest: 0, gatewayResponse: 0, tools: [], routes: [], renderer: [] };
    runtime.responses["/extension-market/community:list"] = () => ({
      enabled: true,
      fetchedAt: Math.floor(Date.now() / 1000) - 60,
      problems: [],
      message: "",
      entries: [
        { repo: "BigPizzaV3/codexpp-request-toasts", url: "https://github.com/BigPizzaV3/codexpp-request-toasts", owner: "BigPizzaV3", ownerAvatar: "", name: "重复的社区项", id: "request-toasts", description: "dup", stars: 100, pushedAt: "2026-12-01", compatible: true, engine: 1, keywords: [], permissions, installed: null },
        { repo: "alice/community-only", url: "https://github.com/alice/community-only", owner: "alice", ownerAvatar: "", name: "纯社区拓展", id: "community-only", description: "only community", stars: 12, pushedAt: "2026-12-02", compatible: true, engine: 1, keywords: [], permissions, installed: null },
      ],
    });
    runtime.load("market");
    await settle();
    runtime.configure([], [], {
      filter: "market",
      packages: [
        { kind: "package", id: "request-toasts", name: "请求滚动提示", description: "curated", repo: "BigPizzaV3/codexpp-request-toasts", official: true, version: "0.2.0", tag: "v0.2.0", sha: "a".repeat(40), installed: false, localSource: false, tags: [] },
      ],
    });
    const html = runtime.overview();
    const names = Array.from(html.matchAll(/codex-plus-extension-card-title">([^<]+)</g)).map((match) => match[1]);
    assert.deepEqual(names, ["纯社区拓展", "请求滚动提示"]);
    assert.match(html, /市场 <span class="codex-plus-extensions-filter-count">2<\/span>/);
    assert.match(html, />社区</);
    // 点社区卡片主区在应用内展开详情（带预览图、安全体检和一键安装链接），不用直接跳出浏览器。
    assert.equal(runtime.click(fakeTarget({ "data-codex-community-select": "alice/community-only" })), true);
    const communityDetail = runtime.detail();
    assert.match(communityDetail, /aria-selected="true" data-codex-extensions-tab="readme"/);
    assert.match(communityDetail.split("<aside ")[1], /安全体检/);
    assert.match(communityDetail, /data-codex-copy-install-link="alice\/community-only"/);
    assert.match(communityDetail, /data-codex-community-install="alice\/community-only"/);
  });

  it("keeps cached market cards during refresh, coalesces requests and ignores stale responses", async () => {
    const replies: Array<(value: unknown) => void> = [];
    const runtime = new Function("postJson", `
let codexPlusExtensionsFilter = "market", codexPlusExtensionsSelected = null;
let renders = 0;
let asideUpdates = 0;
const refreshCodexPlusExtensionAside = () => asideUpdates++;
const codexPlusActiveEntry = () => "extensions", refreshCodexPlusExtensionsView = () => renders++;
${segment(renderer, "  function codexPlusScriptMarketFromPayload(", "  async function installScriptFromMarket(")}
${segment(renderer, "  const codexPlusExtensionSources = {", "  // ── 排序 ──")}
${segment(renderer, "  async function loadCodexPlusCommunity(", "  async function setCodexPlusCommunityEnabled(")}
let codexPlusScriptMarket = codexPlusScriptMarketFromPayload({ scripts: [{ name: "cached" }] });
return {
  renders: () => renders, market: () => codexPlusScriptMarket, refresh: loadScriptMarket,
  asideUpdates: () => asideUpdates,
  install() { codexPlusScriptMarket = codexPlusScriptMarketFromPayload({ scripts: [{ name: "installed" }] }); },
  community: codexPlusExtensionSources.community, loadCommunity: loadCodexPlusCommunity,
  select() { codexPlusExtensionsSelected = { kind: "installed", key: "user:notes" }; }
};`)(() => new Promise((resolve) => replies.push(resolve)));
    const first = runtime.refresh();
    await runtime.refresh();
    assert.equal(replies.length, 1);
    assert.equal(runtime.market().scripts[0].name, "cached");
    assert.equal(runtime.renders(), 0);
    replies[0]({ scripts: [{ name: "cached" }] });
    await first;
    assert.equal(runtime.renders(), 0);
    const second = runtime.refresh();
    replies[1]({ scripts: [{ name: "updated" }] });
    await second;
    assert.equal(runtime.renders(), 1);
    const stale = runtime.refresh();
    runtime.install();
    replies[2]({ scripts: [{ name: "old" }] });
    await stale;
    assert.equal(runtime.market().scripts[0].name, "installed");
    assert.equal(runtime.renders(), 1);
    const community = { enabled: true, entries: [{ repo: "me/notes" }], fetchedAt: 1 };
    runtime.community.listing = community;
    const loading = runtime.loadCommunity();
    await runtime.loadCommunity();
    assert.equal(replies.length, 4);
    assert.equal(runtime.community.listing, community);
    replies[3]({ ...community, fetchedAt: 2 });
    await loading;
    assert.equal(runtime.renders(), 1, "时间戳更新不替换卡片");
    const disabled = runtime.loadCommunity();
    runtime.community.listing = { enabled: false, entries: [] };
    replies[4](community);
    await disabled;
    assert.equal(runtime.community.listing.enabled, false);
    runtime.select();
    const background = runtime.loadCommunity();
    replies[5]({ ...community, entries: [{ repo: "alice/notes" }] });
    await background;
    assert.equal(runtime.renders(), 1, "后台变更不重绘已进入的详情");
    assert.equal(runtime.asideUpdates(), 1, "本地详情只更新资料栏");
  });

  it("opens 我的发布 details, uses local changes and binds actions only to a matching repo, id and user key", async () => {
    const runtime = extensionRuntime(renderer, { sources: true });
    const entry = { repo: "me/notes", name: "Published", id: "notes", listed: true, version: "1.0.0", description: "Published notes", preview: "https://example.test/published.png" };
    runtime.sources.mine.listing = { entries: [entry] };
    const local = {
      key: "user:notes", name: "Local", source: "user", kind: "package", enabled: true, status: "loaded",
      package: {
        id: "notes", repo: "ME/Notes", channel: "local", version: "1.1.0", author: "Me",
        description: "Private changes", preview: "codexpp-preview:notes", readme: true, settingsPage: true,
      },
    };
    const options = { filter: "mine", selected: { kind: "mine", key: entry.repo } };
    runtime.configure([local], [], options);
    const card = runtime.overview();
    assert.match(card, /data-codex-extensions-select="mine:me\/notes"/);
    assert.match(card, /data-codex-preview-src="codexpp-preview:notes"/);
    assert.doesNotMatch(card, / src="codexpp-preview:/);
    assert.match(card, /data-codex-extensions-settings="user:notes"/);
    assert.match(card, /data-codex-user-script-key="user:notes"/);
    assert.match(card, /data-codex-remix-local="notes"/);
    assert.match(card, /data-codex-extension-publish="notes"/);
    assert.match(card, /data-codex-extensions-uninstall="user:notes"/);
    assert.match(card, /class="ext-cover-author">Me<\/span><span class="ext-cover-version">· v1\.1\.0/);
    const detail = runtime.detail();
    assert.match(detail, /本机源码/);
    assert.match(detail, /Private changes/);
    const [main, published] = detail.split("<aside ");
    assert.doesNotMatch(main, /<dt>|发布版本/);
    assert.match(published, /<dt>本地版本<\/dt><dd>v1\.1\.0/);
    assert.match(published, /<dt>发布版本<\/dt><dd>v1\.0\.0/);
    assert.match(published, /本机源码/);
    assert.match(detail, /data-codex-extension-preview disabled><img data-codex-preview-src="codexpp-preview:notes"/);
    assert.match(detail, /src="https:\/\/example\.test\/published\.png"/);
    assert.match(detail, /data-codex-extensions-tab="settings"/);
    for (const mismatch of [
      { ...local, key: "user:wrong" },
      { ...local, package: { ...local.package, repo: "other/notes" } },
      { ...local, key: "user:unrelated", package: { ...local.package, id: "unrelated" } },
    ]) {
      runtime.configure([mismatch], [], options);
      assert.doesNotMatch(runtime.overview(), /data-codex-(?:user-script-key|extensions-uninstall|extensions-settings|remix-local|extension-publish)=/);
      assert.doesNotMatch(runtime.detail(), /Private changes|codexpp-preview:notes/);
      assert.match(runtime.overview(), /src="https:\/\/example\.test\/published\.png"/);
    }
  });

  it("renders 我发布的 and only deletes a repo after its name is typed back", async () => {
    const runtime = extensionRuntime(renderer, { sources: true });
    runtime.responses["/extension-market/published:mine"] = { account: "me", entries: [
      { repo: "me/codexpp-a", url: "https://github.com/me/codexpp-a", name: "用量簿 <Usage Ledger>", description: "A", stars: 2, pushedAt: "2026-10-01T00:00:00Z", visibility: "PUBLIC", archived: false, listed: true, id: "a", version: "1.0.0" },
      { repo: "me/codexpp-b", url: "https://github.com/me/codexpp-b", description: "B", stars: 0, pushedAt: "", visibility: "PRIVATE", archived: true, listed: false, id: null, version: null },
    ] };
    runtime.load("mine");
    await settle();
    runtime.configure([], [], { filter: "mine" });
    const html = runtime.overview();
    assert.match(html, /GitHub 账号 me 发布的拓展/);
    assert.match(html, /data-tone="ok">已上架/);
    assert.match(html, />已下架</);
    assert.match(html, />私有</);
    assert.match(html, />已归档</);
    assert.match(html, /data-codex-published-action="unlist" data-codex-published-repo="me\/codexpp-a"/);
    assert.match(html, /data-codex-published-action="relist" data-codex-published-repo="me\/codexpp-b"/);
    assert.match(html, /codex-plus-extension-card-title">用量簿 &lt;Usage Ledger&gt;</);
    assert.match(html, /codex-plus-extension-card-title">codexpp-b</, "falls back to the repo name without a local id");
    runtime.configure([], [], { filter: "mine", query: "用量簿" });
    assert.match(runtime.overview(), /codex-plus-extension-card-title">用量簿/);
    assert.doesNotMatch(runtime.overview(), /codex-plus-extension-card-title">codexpp-b</);
    runtime.configure([], [], { filter: "mine" });

    runtime.answer({ value: "delete", text: "me/codexpp-x" });
    runtime.click(fakeTarget({ "data-codex-published-action": "deleteRepo", "data-codex-published-repo": "me/codexpp-a" }));
    await settle(); await settle();
    assert.ok(!runtime.calls.some((call) => (call[1] as { action?: string })?.action === "deleteRepo"));
    assert.match(runtime.sources.mine.error, /仓库名不一致/);

    runtime.responses["/extension-market/published:deleteRepo"] = { ok: true };
    runtime.answer({ value: "delete", text: " me/codexpp-a " });
    runtime.click(fakeTarget({ "data-codex-published-action": "deleteRepo", "data-codex-published-repo": "me/codexpp-a" }));
    await settle(); await settle();
    assert.deepEqual(runtime.calls.find((call) => (call[1] as { action?: string })?.action === "deleteRepo")?.[1], { action: "deleteRepo", payload: { repo: "me/codexpp-a" } });
    assert.equal(runtime.sources.mine.notice, "已删除仓库 me/codexpp-a");
  });

  it("renders dsh 插件 with expandable rows, JSON config and import confirmation", async () => {
    const runtime = extensionRuntime(renderer, { sources: true });
    const plugin = {
      id: "word", name: "dsh-word", version: "1.2.0", source: { type: "npm", spec: "dsh-word" }, root: "/x", managed: true, enabled: true,
      disabledRows: [], configs: { main: { lang: "zh" } }, importedSkills: [], toolCount: 2, mcpJson: "{}",
      report: { title: "字数 <统计>", description: "count", rows: [
        { id: "main", module: "main", status: "compatible", kind: "plugin", reasons: [], notes: [], tools: [{ name: "count_words", description: "数字数" }], mappings: ["instructions"] },
        { id: "loop", module: "agent", status: "incompatible", kind: "plugin", reasons: ["依赖 dsh agent 循环"], notes: [], tools: [] },
      ], skills: [{ name: "writing", description: "" }] },
      companion: { id: "dsh-word-companion", hooks: ["PreToolUse"], instructions: true, staticPrompt: true, installed: true, enabled: true, scriptsEnabled: true },
    };
    const snapshot = (message = "") => ({ message, plugins: [plugin], integration: { status: "missing", registered: false, message: "" }, toolchain: { node: "22", npm: "10" }, pluginDir: "/p" });
    runtime.responses["/extension-market/dsh:snapshot"] = snapshot();
    runtime.load("dsh");
    await settle();
    runtime.configure([], [], { filter: "dsh" });
    let html = runtime.overview();
    assert.match(html, /dsh 插件 MCP 未接入 Codex/);
    assert.match(html, /data-codex-dsh-action="connect_codex"/);
    assert.match(html, /字数 &lt;统计&gt;/);
    assert.match(html, /2 个工具/);
    assert.match(html, /1 个 skill/);
    assert.match(html, /1 项不兼容/);
    assert.doesNotMatch(html, /count_words/, "rows stay collapsed until the plugin is opened");

    runtime.click(fakeTarget({ "data-codex-dsh-expand": "word" }));
    html = runtime.overview();
    assert.match(html, /<code>count_words<\/code><span>数字数<\/span>/);
    assert.match(html, /提示词 → instructions/);
    assert.match(html, /依赖 dsh agent 循环/);
    assert.match(html, /配套拓展「dsh-word-companion」/);
    assert.match(html, /data-codex-dsh-edit-config="word" data-codex-dsh-row="main"/);
    assert.doesNotMatch(html, /data-codex-dsh-row="loop"/, "incompatible rows cannot be configured");

    runtime.click(fakeTarget({ "data-codex-dsh-edit-config": "word", "data-codex-dsh-row": "main" }));
    assert.equal(runtime.sources.dsh.draft, JSON.stringify({ lang: "zh" }, null, 2));
    runtime.sources.dsh.draft = "[1]";
    runtime.click(fakeTarget({ "data-codex-dsh-save-config": "word", "data-codex-dsh-row": "main" }));
    await settle();
    assert.equal(runtime.sources.dsh.draftError, "配置必须是 JSON 对象");
    runtime.responses["/extension-market/dsh:set_config"] = snapshot("配置已保存并重新分析。");
    runtime.sources.dsh.draft = '{"lang":"en"}';
    runtime.click(fakeTarget({ "data-codex-dsh-save-config": "word", "data-codex-dsh-row": "main" }));
    await settle(); await settle();
    assert.deepEqual(runtime.calls.at(-1)?.[1], { action: "set_config", payload: { id: "word", rowId: "main", config: { lang: "en" } } });
    assert.equal(runtime.sources.dsh.editing, null);
    assert.deepEqual(runtime.sources.dsh.notice, { tone: "ok", text: "配置已保存并重新分析。" });

    runtime.responses["/extension-market/dsh:set_enabled"] = snapshot();
    runtime.click(fakeTarget({ "data-codex-dsh-toggle": "word", "data-enabled": "true" }));
    await settle(); await settle();
    assert.deepEqual(runtime.calls.at(-1)?.[1], { action: "set_enabled", payload: { id: "word", enabled: false } });

    // 导入会在本机跑插件代码：先确认；取消就不调。
    runtime.sources.dsh.source = " dsh-new ";
    runtime.answer(null);
    runtime.click(fakeTarget({ "data-codex-dsh-import": "true" }));
    await settle(); await settle();
    assert.notEqual((runtime.calls.at(-1)?.[1] as { action: string }).action, "import");
    runtime.responses["/extension-market/dsh:import"] = snapshot("已导入 dsh-new：1 个工具。");
    runtime.answer({ value: "import" });
    runtime.click(fakeTarget({ "data-codex-dsh-import": "true" }));
    await settle(); await settle();
    assert.deepEqual(runtime.calls.at(-1)?.[1], { action: "import", payload: { source: "dsh-new" } });
    assert.match(runtime.asks.at(-1).message, /来源：dsh-new/);
    assert.equal(runtime.sources.dsh.source, "");

    const pending = { ...plugin, owner: "user:kit", disabledRows: ["main"], toolCount: 0, companion: null,
      report: { stale: true, rows: [{ id: "main", kind: "plugin", status: "disabled", tools: [] }] } };
    runtime.responses["/extension-market/dsh:set_row_enabled"] = {
      ...snapshot("设置已保存，重新分析失败"), partialFailure: true, plugins: [pending],
    };
    runtime.click(fakeTarget({ "data-codex-dsh-row-toggle": "word", "data-codex-dsh-row": "main", "data-enabled": "false" }));
    await settle();
    assert.equal(runtime.sources.dsh.notice.tone, "error");
    html = runtime.overview();
    assert.match(html, /待重新分析/);
    assert.match(html, /启用此行/);
    assert.match(html, /请在拓展「user:kit」中管理启停和移除/);
    assert.doesNotMatch(html, /data-codex-dsh-toggle=|data-codex-dsh-action="remove"|count_words/);

    // 老版本管理器没有这条宿主路由：说清楚要新版。
    runtime.responses["/extension-market/dsh:reinspect"] = { status: "failed", message: "Unknown bridge path" };
    runtime.click(fakeTarget({ "data-codex-dsh-action": "reinspect", "data-codex-dsh-id": "word" }));
    await settle(); await settle();
    assert.match(runtime.sources.dsh.notice.text, /需要新版 Codex\+\+ 管理工具/);
  });

  it("DSH 只允许从刚刚成功读取的索引导入，并在确认框展示实际来源", async () => {
    const runtime = extensionRuntime(renderer, { sources: true });
    runtime.configure([], [], { filter: "dsh" });
    const setUrl = (value: string) => runtime.input({ ...fakeTarget({ "data-codex-dsh-index-url": "true" }), value });
    const browse = () => runtime.click(fakeTarget({ "data-codex-dsh-browse": "true" }));
    const select = () => runtime.click(fakeTarget({ "data-codex-dsh-import-index": "0" }));
    const action = "/extension-market/dsh:browse_index";
    runtime.responses[action] = { entries: [{ title: "Example", source: "example@1" }] };
    setUrl("https://a.invalid/index");
    browse();
    await settle();
    assert.match(runtime.overview(), /data-codex-dsh-import-index="0"/);
    select();
    await settle();
    assert.match(runtime.asks.at(-1).message, /来源：example@1/);
    setUrl("https://b.invalid/index");
    assert.doesNotMatch(runtime.overview(), /data-codex-dsh-import-index/);
    runtime.responses[action] = { status: "failed", message: "index B unavailable" };
    browse();
    await settle();
    select();
    await settle();
    assert.equal(runtime.asks.length, 1);
    assert.match(runtime.overview(), /index B unavailable/);
    assert.doesNotMatch(runtime.overview(), /Example/);
  });

  it("installs curated packages through prepare → confirm → install and discards on cancel", async () => {
    const harness = new Function("bridge", "answer", `
const calls = [], toasts = [], asks = [];
let codexPlusScriptMarket = { scripts: [], packages: [{ kind: "package", id: "request-toasts", name: "请求滚动提示" }], loaded: true };
let codexPlusPackageInstalling = "", codexPlusExtensionsSelected = { kind: "market", key: "request-toasts" };
const codexPlusExtensionSources = { community: { preparing: "" } };
let codexPlusUserScripts = { scripts: [{ key: "user:request-toasts", source: "user", enabled: false, package: { id: "request-toasts", repo: "BigPizzaV3/codexpp-request-toasts" } }] };
const postJson = async (path, payload) => { calls.push([path, payload]); return bridge(path, payload); };
const showToast = (message) => toasts.push(message);
const codexPlusAsk = async (question) => { asks.push(question); return answer; };
const reloadUserScriptsAfterChange = async () => calls.push(["reload"]);
const refreshCodexPlusExtensionsView = () => {}, codexPlusActiveEntry = () => "extensions";
${segment(renderer, "  function codexPlusScriptMarketFromPayload(", "  async function loadScriptMarket(")}
${segment(renderer, "  const codexPlusLocalByRepo =", "  function codexPlusLocalMarketItem(")}
${segment(renderer, "  /** 安装确认框里的能力清单", "  /**\n   * 市场条目与本地脚本合并后的视图。")}
return { calls, toasts, asks, install: installPackageFromMarket, selected: () => codexPlusExtensionsSelected, busy: () => codexPlusPackageInstalling };`);
    const prepared = { token: "request-toasts-1", repo: "BigPizzaV3/codexpp-request-toasts", id: "request-toasts", name: "请求滚动提示", version: "0.2.0", tag: "v0.2.0", sha: "a".repeat(40), channel: "official", permissions: { backend: null, hooks: [], gatewayRequest: 0, gatewayResponse: 0, tools: [], routes: ["/request-log/recent"], renderer: ["main.js"] }, conflict: null };
    const bridge = async (path: string) => path === "/script-market/package/prepare" ? prepared
      : path === "/script-market/package/install" ? { scripts: [], packages: [], installed: { key: "user:request-toasts", hooksAdded: false } }
      : {};
    const ok = harness(bridge, { value: "enable" });
    await ok.install("request-toasts");
    assert.deepEqual(ok.calls.map((call: unknown[]) => call[0]), ["/script-market/package/prepare", "/script-market/package/install", "reload"]);
    assert.deepEqual(ok.calls[1][1], { token: "request-toasts-1", enable: true, replace: false });
    assert.match(ok.asks[0].message, /官方拓展[\s\S]*锁定提交 aaaaaaa[\s\S]*本地路由 \/request-log\/recent[\s\S]*在 Codex 页面里运行脚本：main\.js/);
    assert.equal(ok.asks[0].options.at(-1).value, "install", "已停用的拓展重装时，默认选项保留原状态");
    assert.deepEqual(ok.selected(), { kind: "installed", key: "user:request-toasts" });
    assert.equal(ok.busy(), "");

    const cancelled = harness(bridge, null);
    await cancelled.install("request-toasts");
    assert.deepEqual(cancelled.calls.map((call: unknown[]) => call[0]), ["/script-market/package/prepare", "/script-market/package/discard"]);

    const failed = harness(async () => ({ status: "failed", message: "下载失败" }), { value: "enable" });
    await failed.install("request-toasts");
    assert.equal(failed.asks.length, 0);
    assert.match(failed.toasts[0], /准备安装 请求滚动提示 失败：下载失败/);
    assert.equal(failed.busy(), "");
  });

  it("retains loading, empty and escaped search/error states in extension browse results", async () => {
    const runtime = extensionRuntime(renderer);
    runtime.configure([], [], { marketLoaded: false, loading: true, userLoaded: false });
    assert.match(runtime.overview(), /role="status">正在读取拓展…/);
    assert.match(runtime.nav(), /正在读取用户拓展…/);
    runtime.configure([], [], { filter: "installed", userLoaded: false });
    assert.match(runtime.overview(), /正在读取用户拓展…/);
    runtime.configure([], [], { filter: "installed" });
    assert.match(runtime.overview(), /未发现已安装的拓展。/);
    runtime.configure([], []);
    assert.match(runtime.overview(), /市场里没有可安装的拓展。/);
    runtime.configure([], [], { message: "<backend> & unavailable" });
    assert.ok(runtime.overview().includes("&lt;backend&gt; &amp; unavailable"));
    runtime.configure([], [], { query: '<missing> "query"' });
    assert.ok(runtime.overview().includes("没有匹配「&lt;missing&gt; &quot;query&quot;」的拓展。"));
    runtime.configure([], [], { selected: { kind: "market", key: "removed" } });
    assert.match(runtime.detail(), /市场里没有可安装的拓展。/);
  });

  it("updates extension results without replacing or refocusing the search input", async () => {
    const input = { value: "query", selectionStart: 2, selectionEnd: 2 };
    const nav = { innerHTML: "old nav" }, detail = { innerHTML: "old detail" };
    const nodes: Record<string, object> = {
      "[data-codex-plus-page-nav-body]": nav,
      "[data-codex-plus-extensions-detail]": detail,
      "[data-codex-extensions-search]": input,
    };
    const requested: string[] = [];
    const renderedSelections: unknown[] = [];
    const runtime = new Function("document", "codexPlusActiveEntry", "renderNav", "renderDetail", "codexPlusExtensionsSelectionDetail",
      `let codexPlusExtensionsSelected = { kind: "market", key: "removed" };
function renderCodexPlusExtensionsNav() { return renderNav(codexPlusExtensionsSelected); }
function renderCodexPlusExtensionsDetail() { return renderDetail(codexPlusExtensionsSelected); }
function mountCodexPlusExtensionDetail() {}
${segment(renderer, "  function refreshCodexPlusExtensionsView()", "  function codexPlusExtensionsSelectionDetail()")}
return { refresh: refreshCodexPlusExtensionsView, selection: () => codexPlusExtensionsSelected };`,
    )(
      { querySelector(selector: string) { requested.push(selector); return nodes[selector]; } }, () => "extensions",
      (selection: unknown) => { renderedSelections.push(selection); return "new nav"; },
      (selection: unknown) => { renderedSelections.push(selection); return "new results"; },
      () => null,
    ) as { refresh: () => void; selection: () => unknown };
    runtime.refresh();
    assert.equal(runtime.selection(), null, "removed selections return to the browse list");
    assert.deepEqual(renderedSelections, [null, null], "the sidebar and results render from the same normalized selection");
    assert.equal(nav.innerHTML, "new nav");
    assert.equal(detail.innerHTML, "new results");
    assert.equal(nodes["[data-codex-extensions-search]"], input);
    assert.deepEqual(input, { value: "query", selectionStart: 2, selectionEnd: 2 });
    assert.deepEqual(requested, ["[data-codex-plus-page-nav-body]", "[data-codex-plus-extensions-detail]"]);
  });

  it("preserves sponsor logos, destinations and highlights in the native recommendation list", async () => {
    const logo = await readFile(new URL("../../../docs/images/sponsor-runapi.png", import.meta.url));
    const image = `data:image/png;base64,${logo.toString("base64")}`;
    const runtime = new Function(`${escapeSource(renderer)}\n${segment(renderer, "var codexPlusProviderEditing = (", "// 结束 codexPlusProviderEditing")}\n${segment(renderer, "  const codexPlusAdsUrl =", "  function cacheBustCodexPlusAdUrl(")}
return {
  render: renderCodexPlusAds,
  set(payload, loaded = true) { codexPlusAds = normalizeCodexPlusAds(payload); codexPlusAdsLoaded = loaded; return codexPlusAds; }
};`)() as { render: () => string; set: (payload: unknown, loaded?: boolean) => Array<Record<string, unknown>> };
    const ad = { id: "runapi", type: "sponsor", title: "RunAPI｜套餐", description: "原始 <描述>", url: "https://example.test/partner?plan=pro&source=codex", image, highlights: ['原始 "优惠" & 说明', "保留第二条亮点"] };
    const normalized = runtime.set({ ads: [ad, { ...ad, id: "normal", type: "normal" }, { ...ad, id: "expired", expires_at: "2000-01-01" }] });
    assert.equal(normalized.length, 1);
    assert.equal(normalized[0].image, image);
    assert.equal(normalized[0].url, ad.url);
    assert.deepEqual(normalized[0].highlights, ad.highlights);
    const html = runtime.render();
    assert.ok(html.includes(`src="${image}"`));
    assert.ok(html.includes('data-codex-plus-ad-url="https://example.test/partner?plan=pro&amp;source=codex"'));
    assert.ok(html.includes('href="https://example.test/partner?plan=pro&amp;source=codex"'));
    assert.ok(html.includes("原始 &lt;描述&gt;"));
    assert.ok(html.includes("原始 &quot;优惠&quot; &amp; 说明"));
    assert.doesNotMatch(html, /codex-plus-ad-icon-fallback|<描述>/);
    runtime.set({ ads: [ad] }, false);
    assert.match(runtime.render(), /推荐内容加载中…/);
    runtime.set({ ads: [] });
    assert.match(runtime.render(), /暂无推荐内容。/);
  });

  it("drops sponsor destinations that are not http(s)", async () => {
    const runtime = new Function(`${escapeSource(renderer)}\n${segment(renderer, "var codexPlusProviderEditing = (", "// 结束 codexPlusProviderEditing")}\n${segment(renderer, "  const codexPlusAdsUrl =", "  function cacheBustCodexPlusAdUrl(")}
return {
  render: renderCodexPlusAds,
  set(payload, loaded = true) { codexPlusAds = normalizeCodexPlusAds(payload); codexPlusAdsLoaded = loaded; return codexPlusAds; }
};`)() as { render: () => string; set: (payload: unknown, loaded?: boolean) => Array<Record<string, unknown>> };
    const base = { type: "sponsor", title: "赞助商", description: "推荐内容" };
    const normalized = runtime.set({
      ads: [
        { ...base, id: "ok", url: "https://example.test/partner" },
        { ...base, id: "javascript", url: " javascript:alert(document.domain)" },
        { ...base, id: "data", url: "data:text/html,<script>alert(1)</script>" },
        { ...base, id: "file", url: "file:///etc/passwd" },
        { ...base, id: "scheme-relative", url: "//example.test/partner" },
      ],
    });
    assert.deepEqual(normalized.map((ad) => ad.id), ["ok"]);
    const html = runtime.render();
    assert.ok(html.includes('data-codex-plus-ad-url="https://example.test/partner"'));
    assert.doesNotMatch(html, /javascript:|data:text\/html|file:\/\/|scheme-relative/);
  });
});

describe("renderer injection scan scheduling", () => {
  async function scheduler(sidebarOptimization?: boolean) {
    const schedule = await readFile(new URL("../../../assets/inject/renderer-inject/98-scan-schedule.js", import.meta.url), "utf8");
    const listeners = new Set<() => void>();
    const timers = new Map<number, () => void>(), frames = new Map<number, () => void>();
    const steps: string[] = [];
    let id = 0, installed = "", attempts = 0;
    let retry: (() => void) | undefined;
    let now = 500;
    let scroll: ((event: object) => void) | undefined;
    const document = {
      hidden: true,
      addEventListener(type: string, cb: () => void) {
        if (type === "visibilitychange") listeners.add(cb);
        if (type === "scroll") scroll = cb;
      },
      removeEventListener(type: string, cb: () => void) {
        if (type === "visibilitychange") listeners.delete(cb);
        if (type === "scroll" && scroll === cb) scroll = undefined;
      },
      getElementById: (name: string) => name === installed ? {} : null,
    };
    const queue = (jobs: Map<number, () => void>) => (fn: () => void) => { jobs.set(++id, fn); return id; };
    function flush(jobs: Map<number, () => void>) {
      for (const [key, run] of [...jobs]) { jobs.delete(key); run(); }
    }
    const env = {
      window: { removeEventListener() {}, __CODEX_PLUS_SIDEBAR_SCROLL_OPTIMIZATION__: sidebarOptimization },
      document, Date: { now: () => now },
      setTimeout: queue(timers), clearTimeout: (id: number) => timers.delete(id),
      requestAnimationFrame: queue(frames), cancelAnimationFrame: (id: number) => frames.delete(id),
      setInterval: (cb: () => void) => { retry = cb; return ++id; }, clearInterval: () => { retry = undefined; },
      installCodexPlusNavigationEntries: () => { attempts++; },
      scanLightweight: () => steps.push("light"), scanDeferred: () => steps.push("deferred"),
    };
    const inject = new Function(...Object.keys(env), `
      ${rendererSource("scan", "selectors", "codexPlusPageClass", "codexPlusSidebarNavId", "codexPlusRailNavId",
        "codexPlusRailProviderId", "codexPlusRailRemoteId", "codexPlusRailWeixinId", "codexPlusRailTasksId", "codexPlusRailExtensionsId",
        "codexPlusRailSponsorId", "codexServiceTierBadgeClass", "sessionShareButtonClass", "capacityAutoRetryChipId", "quotaAutoContinueChipId")}
      const noop = () => {}, runScanStep = fn => fn(), installDictationSupportPatch = noop, pruneSessionMoreMenus = noop;
      const syncOfficialUsagePolicy = noop, loadBackendSettingsForStartup = noop, pruneRemovedSessionActions = noop,
        pruneRemovedCodexPlusUiSlots = noop, codexPluginMarketplacePatchEnabled = noop, isCodexPlusExtensionNode = noop,
        nodeOrAncestorLooksLikeCodexUserBubble = noop, nodeLooksLikeCodexUserBubble = noop;
      ${schedule}
      return { scheduleScan, shouldScheduleScan, cleanup: window.__codexPlusScanScheduleCleanup };
    `);
    return {
      ...inject(...Object.values(env)), steps, frames, timers, listeners,
      advance(ms: number) { now += ms; },
      scroll(target: object) { scroll?.({ target }); },
      watchingScroll() { return !!scroll; },
      visible(value: boolean) { document.hidden = !value; listeners.forEach((cb) => cb()); },
      tick() { flush(timers); }, frame() { flush(frames); },
      retryUntil(entry: string) { installed = entry; for (let i = 0; i < 30; i++) retry?.(); return { attempts, retry }; },
    };
  }

  it("coalesces hidden mutations, cancels pending work and resumes once per visibility change", async () => {
    const h = await scheduler();
    for (let i = 0; i < 50; i++) h.scheduleScan();
    assert.deepEqual(h.steps, []);
    assert.equal(h.timers.size + h.frames.size, 0);
    h.visible(true);
    h.visible(true);
    assert.equal(h.timers.size, 1);
    h.tick();
    assert.deepEqual(h.steps, ["light"]);
    assert.equal(h.frames.size, 1);
    h.visible(false);
    assert.equal(h.frames.size, 0);
    h.visible(true);
    h.frame();
    assert.deepEqual(h.steps, ["light", "deferred"]);
    h.scheduleScan();
    h.visible(false);
    assert.equal(h.timers.size, 0);
    h.visible(true);
    h.tick();
    h.scheduleScan();
    assert.equal(h.frames.size + h.timers.size, 2);
    h.cleanup();
    assert.equal(h.frames.size + h.timers.size + h.listeners.size, 0);
    assert.deepEqual(h.steps, ["light", "deferred", "light"]);
  });

  it("can turn off sidebar coalescing independently of bridge polling (#3858)", async () => {
    const h = await scheduler(false);
    h.visible(true); h.tick(); h.frame();
    h.steps.length = 0;
    assert.equal(h.watchingScroll(), false);
    const row = { nodeType: 1, closest: (s: string) => s.includes("data-app-action-sidebar-thread-id") ? {} : null };
    h.scheduleScan([{ type: "childList", target: row, addedNodes: [], removedNodes: [] }]);
    h.advance(200); h.tick(); h.frame();
    assert.deepEqual(h.steps, ["light", "deferred"]);
    h.cleanup();
  });

  it("coalesces scrolling row updates but keeps a deadline and releases on a mixed mutation (#3858)", async () => {
    const h = await scheduler();
    const row = { nodeType: 1, closest: (s: string) => s.includes("data-app-action-sidebar-thread-id") ? {} : null };
    const sidebar = { closest: (s: string) => s.includes("nav.sidebar-foreground") ? {} : null };
    const change = { type: "childList", target: row, addedNodes: [], removedNodes: [] };
    h.visible(true); h.tick(); h.frame();
    h.steps.length = 0;
    h.scroll(sidebar);
    h.scheduleScan([change]);
    h.advance(200);
    h.scroll(sidebar);
    h.tick();
    assert.deepEqual(h.steps, []);
    assert.equal(h.timers.size, 1);
    h.advance(150);
    h.tick(); h.frame();
    assert.deepEqual(h.steps, ["light", "deferred"]);
    h.scroll(sidebar);
    h.scheduleScan([change]);
    h.advance(200);
    h.scroll(sidebar);
    h.scheduleScan([change, { ...change, target: { nodeType: 1, closest: () => null } }]);
    h.tick(); h.frame();
    assert.equal(h.steps.length, 4);
    h.scroll(sidebar);
    h.scheduleScan([change]);
    h.advance(1000);
    h.scroll(sidebar);
    h.tick(); h.frame();
    assert.equal(h.steps.length, 6, "continuous scrolling must not starve a scan");
    h.scheduleScan([change]);
    h.visible(false);
    assert.equal(h.timers.size, 0);
    h.visible(true); h.tick(); h.frame();
    assert.equal(h.steps.length, 8);
    h.cleanup();
    assert.equal(h.watchingScroll(), false);
  });

  it("stops startup retries on either navigation entry and bounds retries when neither appears", async () => {
    for (const entry of ["codex-plus-sidebar-nav", "codex-plus-rail-nav", ""]) {
      const h = await scheduler();
      assert.deepEqual(h.retryUntil(entry), { attempts: entry ? 0 : 20, retry: undefined });
    }
  });

  it("ignores marked extension changes in a relevant container but scans mixed and native mutations (#1960)", async () => {
    const { shouldScheduleScan } = await scheduler();
    const node = (part: string) => ({ nodeType: 1, closest: (selector: string) => selector.split(",").some((item) => item.trim() === part) });
    const target = node("nav[data-app-navigation-rail]"), own = node("[data-codex-plus-ext]"), native = node(".composer-footer");
    const check = (addedNodes: unknown[], removedNodes: unknown[] = []) => shouldScheduleScan([{ type: "childList", target, addedNodes, removedNodes }]);
    assert.equal(check([own]), false);
    assert.equal(check([own], [own]), false);
    assert.equal(check([], [own]), false);
    assert.equal(check([native]), true);
    assert.equal(check([own, native]), true);
    assert.equal(check([]), true);
  });
});

interface MarketplacePatchHarness {
  install: () => void;
  sweeps: () => number;
  diagnostics: () => string[];
  settle: () => Promise<void>;
}

function marketplacePatchRuntime(renderer: string, patchSucceeds: boolean): MarketplacePatchHarness {
  const start = renderer.indexOf("  const pluginMarketplaceRequestPatchMaxMisses = ");
  const end = renderer.indexOf("\n  function codexPluginMarketplacePatchEnabled(", start);
  assert.ok(start >= 0 && end > start, "marketplace patch block not found in renderer-inject.js");
  const source = renderer.slice(start, end);

  let sweeps = 0;
  let pending: Array<() => void> = [];
  const diagnostics: string[] = [];
  const fakeWindow: Record<string, unknown> = {};

  const factory = new Function(
    "window",
    "codexPluginMarketplaceUnlockVersion",
    "codexPluginMarketplacePatchEnabled",
    "codexPlusSettings",
    "loadAppServerRequestCandidates",
    "patchPluginMarketplaceRequestClient",
    "sendCodexPlusDiagnostic",
    "__note",
    `${source}\nreturn installPluginMarketplaceRequestPatch;`,
  );

  const install = factory(
    fakeWindow,
    1,
    () => true,
    () => ({ pluginMarketplaceUnlock: true }),
    // 每轮 sweep 在真实实现里会 fetch 全部 app asset，这里只计数并挂起，
    // 好让测试能在「上一轮尚未结束」的时刻再次调用 install。
    () =>
      new Promise((resolve) => {
        sweeps += 1;
        pending.push(() => resolve({ modules: [{}], candidates: [{}], sources: [], discovery: "fallback" }));
      }),
    () => patchSucceeds,
    (event: string) => diagnostics.push(event),
  ) as () => void;

  const settle = async () => {
    // 放行所有挂起的 sweep，并把微任务队列排空。
    while (pending.length) {
      const flush = pending;
      pending = [];
      flush.forEach((resolve) => resolve());
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    }
  };

  return { install, sweeps: () => sweeps, diagnostics: () => diagnostics, settle };
}

/** 取出共用的 module loader，用假时钟驱动它的失败冷却。 */
function moduleLoaderRuntime(renderer: string, rspackRuntime: unknown = null) {
  const start = renderer.indexOf("  // issue #1960：失败必须被记住。");
  const end = renderer.indexOf("\n  async function loadOptionalCodexAppModule(", start);
  assert.ok(start >= 0 && end > start, "loadCodexAppModule not found in renderer-inject.js");
  const source = renderer.slice(start, end);

  let sweeps = 0;
  let clock = 1_000_000;
  const factory = new Function(
    "codexServiceTierModulePromises",
    "codexAppModuleFailures",
    "codexAppModuleRetryCooldownMs",
    "codexAppModuleMaxAttempts",
    "codexAppAssetUrl",
    "codexAppAssetUrlFromScriptText",
    "Date",
    "codexRspackRuntime",
    "codexRspackModuleBag",
    `${source}\nreturn loadCodexAppModule;`,
  );
  const load = factory(
    new Map(),
    new Map(),
    30000,
    8,
    () => "",
    // 真实实现在这里会把全部 app asset 拉一遍；这里只计数并同样返回“没找到”。
    async () => {
      sweeps += 1;
      return "";
    },
    { now: () => clock },
    async () => rspackRuntime,
    (runtime: { bag: unknown }) => runtime.bag,
  ) as (namePart: string) => Promise<unknown>;

  const attempt = async (namePart = "vscode-api-") => {
    try {
      await load(namePart);
    } catch {
      /* 预期失败 */
    }
  };
  return { attempt, load, sweeps: () => sweeps, advance: (ms: number) => { clock += ms; } };
}

describe("renderer injection codex app module loader", () => {

  // issue #1960：失败以前只是把 promise 删掉，等于没有负缓存，
  // 调用方一重试就重新 fetch 全部 app asset（实测 301 次请求/秒）。
  it("does not re-sweep every asset while the failure is still in cooldown", async () => {
    const loader = moduleLoaderRuntime(renderer);

    for (let i = 0; i < 20; i += 1) await loader.attempt();

    assert.equal(loader.sweeps(), 1);
  });

  it("retries once per cooldown window, then gives up for good", async () => {
    const loader = moduleLoaderRuntime(renderer);

    // 冷却期满就允许再试一次，避免 Codex 更新后 asset 回来了却永远发现不了。
    for (let i = 0; i < 30; i += 1) {
      await loader.attempt();
      loader.advance(30001);
    }

    // 连续失败达到上限(8)后彻底停手，而不是每个冷却窗口都再扫一遍。
    assert.equal(loader.sweeps(), 8);
  });

  it("keeps failures separate per asset prefix", async () => {
    const loader = moduleLoaderRuntime(renderer);

    await loader.attempt("vscode-api-");
    await loader.attempt("app-initial-");
    await loader.attempt("vscode-api-");

    // 两个前缀各自试了一次；第三次命中 vscode-api- 自己的冷却。
    assert.equal(loader.sweeps(), 2);
  });

  // Codex 26.1201 换成 rspack：前缀全部落空时改用运行时模块缓存拼成的模块袋，
  // 不再扫 asset 文本，也不记失败（异步分块加载后要能看到新模块）。
  it("falls back to the rspack module bag without sweeping assets or recording failures", async () => {
    const bag = { "TL6G:O1": { dispatchMessage() {}, subscribe() {} } };
    const loader = moduleLoaderRuntime(renderer, { bag });

    for (let i = 0; i < 5; i += 1) assert.equal(await loader.load("app-shared-"), bag);
    assert.equal(await loader.load("setting-storage-"), bag);
    assert.equal(loader.sweeps(), 0);
  });
});

interface DispatcherPatchHarness {
  install: () => void;
  attempts: () => number;
  diagnostics: () => string[];
  settle: () => Promise<void>;
}

function dispatcherPatchRuntime(renderer: string, dispatcherFound: boolean): DispatcherPatchHarness {
  const start = renderer.indexOf("  const serviceTierDispatcherPatchMaxMisses = ");
  const end = renderer.indexOf("\n  async function loadBackendSettingsState(", start);
  assert.ok(start >= 0 && end > start, "service tier dispatcher patch block not found");
  const source = renderer.slice(start, end);

  let attempts = 0;
  let pending: Array<() => void> = [];
  const diagnostics: string[] = [];
  const fakeWindow: Record<string, unknown> = {};

  const factory = new Function(
    "window",
    "codexServiceTierRequestOverrideVersion",
    "loadCodexAppModule",
    "codexServiceTierDispatcherFromModule",
    "dispatchCodexPlusMessage",
    "installCodexRemoteSessionDispatcherSubscription",
    "sendCodexPlusDiagnostic",
    `${source}\nreturn installCodexServiceTierDispatcherPatch;`,
  );

  const install = factory(
    fakeWindow,
    1,
    // 真实实现每轮会依次试三个前缀，每个 miss 都触发一轮全量 asset 扫描。
    () =>
      new Promise((resolve, reject) => {
        attempts += 1;
        pending.push(() => (dispatcherFound ? resolve({}) : reject(new Error("未找到 Codex App asset"))));
      }),
    () => (dispatcherFound ? { dispatchMessage() {}, subscribe() {} } : null),
    () => undefined,
    () => undefined,
    (event: string) => diagnostics.push(event),
  ) as () => void;

  const settle = async () => {
    while (pending.length) {
      const flush = pending;
      pending = [];
      flush.forEach((resolve) => resolve());
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    }
  };

  return { install, attempts: () => attempts, diagnostics: () => diagnostics, settle };
}

describe("renderer injection service tier dispatcher patch", () => {

  // issue #1960：这个补丁挂在 scanLightweight() 里每轮都跑，是 #1324 同一缺陷的第三个实例。
  it("does not start a new sweep while the previous one is still running", async () => {
    const harness = dispatcherPatchRuntime(renderer, false);

    for (let i = 0; i < 20; i += 1) harness.install();

    assert.equal(harness.attempts(), 1);
    await harness.settle();
  });

  it("stops retrying and stops re-reporting once the dispatcher is clearly gone", async () => {
    const harness = dispatcherPatchRuntime(renderer, false);

    for (let i = 0; i < 40; i += 1) {
      harness.install();
      await harness.settle();
    }

    // 三个前缀里第一个就抛，loadDispatcher 会继续试下一个，所以每轮不止一次尝试；
    // 关键是达到 maxMisses(8) 之后彻底停手。
    assert.equal(harness.diagnostics().filter((e) => e === "service_tier_dispatcher_patch_failed").length, 1);
    assert.deepEqual(harness.diagnostics().at(-1), "service_tier_dispatcher_patch_skipped");
    const settled = harness.attempts();
    harness.install();
    await harness.settle();
    assert.equal(harness.attempts(), settled);
  });

  // #2657：26.1016 的 dispatcher 只从 app-shared-* 导出（带 getInstance 的类），
  // app-initial-* 能加载但不导出它，setting-storage-* / vscode-api-* 已不存在。
  it("finds the dispatcher class exported from app-shared on Codex 26.1016", async () => {
    const start = renderer.indexOf("  const serviceTierDispatcherPatchMaxMisses = ");
    const end = renderer.indexOf("\n  async function loadBackendSettingsState(", start);
    const fromStart = renderer.indexOf("  function codexServiceTierDispatcherFromModule(");
    const fromEnd = renderer.indexOf("\n  }\n", fromStart) + 4;
    assert.ok(start >= 0 && end > start && fromStart >= 0 && fromEnd > fromStart);

    class Dispatcher {
      static instance: Dispatcher | null = null;
      static getInstance() { return (this.instance ??= new Dispatcher()); }
      dispatchMessage() {}
      subscribe() {}
    }
    const modules: Record<string, unknown> = {
      "app-initial-": { idt: "not-a-dispatcher", unrelated: () => undefined },
      "app-shared-": { idt: "OwlRemoteSearchSuggestions", AFt: Dispatcher },
    };
    const details: Array<[string, unknown]> = [];
    const install = new Function(
      "window",
      "codexServiceTierRequestOverrideVersion",
      "loadCodexAppModule",
      "dispatchCodexPlusMessage",
      "installCodexRemoteSessionDispatcherSubscription",
      "sendCodexPlusDiagnostic",
      `${renderer.slice(fromStart, fromEnd)}\n${renderer.slice(start, end)}\nreturn installCodexServiceTierDispatcherPatch;`,
    )(
      {},
      1,
      async (prefix: string) => {
        if (prefix in modules) return modules[prefix];
        throw new Error(`未找到 Codex App asset: ${prefix}`);
      },
      () => undefined,
      () => undefined,
      (event: string, detail: unknown) => details.push([event, detail]),
    ) as () => void;

    install();
    for (let i = 0; i < 10; i += 1) await Promise.resolve();

    assert.deepEqual(details, [["service_tier_dispatcher_patch_installed", { assetPrefix: "app-shared-" }]]);
  });

  it("keeps working normally when the dispatcher is found", async () => {
    const harness = dispatcherPatchRuntime(renderer, true);

    harness.install();
    await harness.settle();
    for (let i = 0; i < 10; i += 1) harness.install();

    assert.equal(harness.attempts(), 1);
    assert.deepEqual(harness.diagnostics(), ["service_tier_dispatcher_patch_installed"]);
  });
});

describe("renderer injection plugin marketplace patch", () => {

  // issue #1960：scanDeferred() 每轮都调用这个补丁，而早退守卫只在打上补丁后才写入。
  // Codex 侧 asset 改名后这层永远成功不了，过去既不去重也不放弃，
  // 于是每轮 scan 都把全部 app asset 重新 fetch 一遍（实测 530 次 fetch/秒）。
  it("does not start a new sweep while the previous one is still running", async () => {
    const harness = marketplacePatchRuntime(renderer, false);

    // 模拟连续多轮 scan：上一轮还挂着，后续调用必须被 in-flight 守卫挡掉。
    for (let i = 0; i < 20; i += 1) harness.install();

    assert.equal(harness.sweeps(), 1);
    await harness.settle();
  });

  it("stops retrying once the asset is clearly unavailable", async () => {
    const harness = marketplacePatchRuntime(renderer, false);

    // 每次都跑完再发起下一轮，模拟长时间运行中的反复 scan。
    for (let i = 0; i < 40; i += 1) {
      harness.install();
      await harness.settle();
    }

    // 达到 maxMisses(8) 之后必须彻底停掉，而不是无限重试。
    assert.equal(harness.sweeps(), 8);
    // 首次 miss 上报一次，停用时再报一次，中间保持噤声。
    assert.deepEqual(harness.diagnostics(), [
      "plugin_marketplace_request_patch_not_found",
      "plugin_marketplace_request_patch_skipped",
    ]);
  });

  it("keeps working normally when the patch actually lands", async () => {
    const harness = marketplacePatchRuntime(renderer, true);

    harness.install();
    await harness.settle();
    // 打上补丁后守卫生效，后续 scan 不再重复扫描。
    for (let i = 0; i < 10; i += 1) harness.install();

    assert.equal(harness.sweeps(), 1);
    assert.deepEqual(harness.diagnostics(), ["plugin_marketplace_request_patch_installed"]);
  });

  // 26.928.31416 起 Codex 又把过滤器里的标识符换了一轮名（!Mj(e.marketplaceName)||e.marketplaceName===n）。
  // 过去按压缩字面量匹配，发版即失效：补丁照装，但 plugin_build_flavor_filter_bypassed 从不触发，
  // 插件解锁静默失灵。现在改用结构正则，下面把历史形态与新形态一起钉住。
  function extractFilterPattern(renderer: string, name: string): RegExp {
    const match = renderer.match(new RegExp(`const ${name}\\s*=\\s*\\/([\\s\\S]*?)\\/;`));
    assert.ok(match, `${name} 未在产物中找到`);
    return new RegExp(match![1]);
  }

  it("matches build-flavor filter shapes across Codex builds", async () => {
    const pattern = extractFilterPattern(renderer, "codexPluginBuildFlavorFilterSourcePattern");
    const shapes = [
      "function EHr({buildFlavor:e,plugins:t}){let n=Gpt(e);return t.filter(e=>!Mj(e.marketplaceName)||e.marketplaceName===n)}", // 26.928.31416
      "e.filter(e=>!u(e.marketplaceName)||e.marketplaceName===r)",
      "e.filter(e=>!ne(e.marketplaceName)||e.marketplaceName===n)",
      "e.filter(e=>!Eu(e.marketplaceName)||e.marketplaceName===n)",
    ];
    for (const source of shapes) assert.ok(pattern.test(source), `应命中: ${source}`);
    assert.ok(!pattern.test("e.filter(x=>x.enabled&&x.name.length>3)"), "不应命中无关过滤器");
  });

  it("detects the featured plugin id filter separately", async () => {
    const pattern = extractFilterPattern(renderer, "codexPluginFeaturedFilterSourcePattern");
    // featuredPluginIds 那条入参是字符串 id，形态与 build-flavor 不同，必须单独认。
    assert.ok(pattern.test("function THr({buildFlavor:e,featuredPluginIds:t}){let n=Gpt(e);return t.filter(e=>{let t=Gj(e);return t==null||!Mj(t)||t===n})}"));
    assert.ok(!pattern.test("e.filter(e=>!Mj(e.marketplaceName)||e.marketplaceName===n)"), "不应与 build-flavor 过滤器混淆");
    // 真实 bundle 里存在这个形状相近的无关函数；右值 `SFe(t)` 是调用，
    // 早期写法 `(?!\s*\()` 会被贪婪回溯绕过（SFe 退成 SF），实测踩过。
    assert.ok(
      !pattern.test("let r=bSe(e.path)?.pluginMarketplaceName??null;return t==null||r==null||!ds(r)||r===SFe(t)"),
      "不应命中 bundle 里的无关 null-guard",
    );
  });

  it("matches hidden-marketplace filter shapes structurally", async () => {
    const pattern = extractFilterPattern(renderer, "codexPluginHiddenFilterSourcePattern");
    assert.ok(pattern.test("function hHr(e,t){return t.length===0?e:e.filter(e=>!t.includes(e.name))}"));
    assert.ok(pattern.test("marketplaces:a.filter(e=>!n.includes(e.name)&&(!r.Po(e.name)||e.name===c))"));
    assert.ok(!pattern.test("e.filter(e=>e.plugins.some(p=>p.name))"), "不应命中无关过滤器");
    // 真实 bundle 里的无关守卫：不是 filter 箭头形态，必须排掉。
    assert.ok(!pattern.test("if(n[t.name]=t,!w4.includes(t.name)&&typeof t.setupOnce==`function`"), "不应命中非 filter 守卫");
  });
});

describe("relay pureApi provider resolution", () => {
  const resolve = new Function("codexPlusBackendSettings", "codexModelCatalog", "codexRemoteSessionActiveProfile", `
    ${rendererSource("codexRelayConfigModelProvider", "codexRemoteSessionTargetProvider")}
    return codexRemoteSessionTargetProvider();
  `);
  // 切换供应商后全局缓存可能仍指向上一家，pureApi 只能信当前 profile。
  for (const [title, relayMode, configContents, cached, catalog, expected] of [
    ["reads the configured model_provider", "pureApi", 'model = "deepseek-v4-flash-vision-exp"\nmodel_provider = "deepseek"', "", "other", "deepseek"],
    ["respects an explicit custom provider", "pureApi", 'model_provider = "custom"\n[model_providers.custom]', "", "other", "custom"],
    ["defaults to custom without a provider", "pureApi", "", "", "", "custom"],
    ["ignores a stale provider after switching", "pureApi", "", "stale_custom_provider", "other", "custom"],
    ["prefers the profile over the cache", "pureApi", 'model_provider = "deepseek"', "stale_custom_provider", "", "deepseek"],
    ["uses the cache outside pureApi", "mixedApi", "", "deepseek", "other", "deepseek"],
    ["uses the catalog when the cache is empty", "mixedApi", "", "", "catalog", "catalog"],
  ]) {
    it(title, () => {
      assert.equal(resolve({ activeRelayCodexProvider: cached }, { codex_model_provider: catalog }, () => ({ relayMode, configContents })), expected);
    });
  }
});

it("opens Stepwise service settings in the Codex++ settings page, not the manager", async () => {
  const source = await readFile(new URL("../../../assets/inject/floating-panel/core/views.js", import.meta.url), "utf8");
  const begin = source.indexOf("  async function openManager()");
  assert.ok(begin >= 0);
  assert.doesNotMatch(source, /\/manager\/open-transient/);
  const state = { runtimeGeneration: 3, settingsStatus: "pending" };
  const opened: string[] = [];
  let renders = 0;
  const fakeWindow: { __codexPlusOpenServiceSettings?: (section: string) => void } = {};
  const openManager = new Function("isCurrentRuntime", "state", "renderFloat", "window",
    source.slice(begin) + "\nreturn openManager;",
  )(
    (generation?: number) => generation === undefined || generation === state.runtimeGeneration,
    state,
    () => { renders += 1; },
    fakeWindow,
  );
  // 主注入脚本没加载：提示不可用，不打开任何东西。
  await openManager();
  assert.equal(state.settingsStatus, "Codex++ 设置页不可用");
  fakeWindow.__codexPlusOpenServiceSettings = (section) => opened.push(section);
  await openManager();
  assert.deepEqual(opened, ["stepwise"]);
  assert.equal(state.settingsStatus, "");
  assert.equal(renders, 2);
});

describe("Stepwise generation mode contracts", () => {
  it("exposes automatic and manual generation in the Codex settings page", async () => {
    const app = readAppSource();
    assert.match(app, /type StepwiseGenerationMode = "auto" \| "manual";/);
    assert.match(app, /type StepwiseProtocol = "auto" \| "chat_completions" \| "responses" \| "anthropic_messages";/);
    assert.match(app, /codexAppStepwiseProtocol: "chat_completions",/);
    assert.match(app, /codexAppStepwiseGenerationMode: "auto",/);
    assert.match(app, /codexAppAnswerOutlineEnabled: false,/);
    const service = await readFile(new URL("../../../assets/inject/renderer-inject/46-service-settings.js", import.meta.url), "utf8");
    const render = new Function("codexPlusBackendSettings", `
      ${rendererSource("escapeHtml", "defaultCodexPlusSettings", "codexPlusBackendSettingMap")}
      const window = {}, conversationViewDefaultWidth = 900;
      ${service}
      return { html: renderCodexPlusStepwiseServiceSection(), defaults: defaultCodexPlusSettings(), map: codexPlusBackendSettingMap };
    `);
    const { html, defaults, map } = render({ codexAppStepwiseGenerationMode: "manual", codexAppStepwiseProtocol: "anthropic_messages" });
    assert.equal(defaults.answerOutline, false);
    assert.equal(map.stepwise, "codexAppStepwiseEnabled");
    const menu = (field: string) => {
      const button = (html as string).match(/<button\b[^>]+>/g)?.find((tag) => tag.includes(`data-codex-plus-stepwise-select="${field}"`));
      assert.ok(button, field);
      const attrs = Object.fromEntries([...button.matchAll(/([\w-]+)="([^"]*)"/g)].map(([, name, value]) => [name, value.replaceAll("&quot;", '"')]));
      return [attrs["aria-label"], attrs["data-value"], JSON.parse(attrs["data-options"])];
    };
    assert.deepEqual(menu("codexAppStepwiseGenerationMode"), ["生成方式：手动刷新", "manual", [["auto", "自动生成"], ["manual", "手动刷新"]]]);
    assert.deepEqual(menu("codexAppStepwiseProtocol"), ["协议：Anthropic Messages", "anthropic_messages", [
      ["auto", "自动兼容"], ["chat_completions", "Chat Completions"], ["responses", "Responses API"], ["anthropic_messages", "Anthropic Messages"],
    ]]);
    const shared = ts.createSourceFile("app-shared.tsx", await readFile(new URL("app-shared.tsx", import.meta.url), "utf8"), ts.ScriptTarget.Latest, true);
    const normalizers = shared.statements.filter(ts.isFunctionDeclaration)
      .filter((fn) => ["normalizeStepwiseProtocol", "normalizeStepwiseGenerationMode"].includes(fn.name?.text ?? ""));
    const js = ts.transpileModule(normalizers.map((fn) => fn.getText()).join("\n"), { compilerOptions: { target: ts.ScriptTarget.ESNext } }).outputText;
    const [protocol, mode] = new Function(`${js}\nreturn [normalizeStepwiseProtocol, normalizeStepwiseGenerationMode];`)();
    assert.deepEqual(["auto", "manual", "other", undefined].map(mode), ["auto", "manual", "auto", "auto"]);
    assert.deepEqual(["auto", "responses", "anthropic_messages", "other", undefined].map(protocol),
      ["auto", "responses", "anthropic_messages", "chat_completions", "chat_completions"]);
  });

  it("defers manual generation until refresh and rejects stale mode results", async () => {
    const stepwise = await readStepwiseSource();

    assert.match(stepwise, /const manualRequestPending = generationMode === "manual"/);
    assert.match(stepwise, /if \(generationMode === "manual" && !manualResultVisible && !manualRequestPending\)/);
    assert.match(stepwise, /\} else if \(manualRequestPending\) \{/);
    assert.match(stepwise, /state\.bridgeStatus = "manual-ready";/);
    assert.match(
      stepwise,
      /requestBridgeStepwise\(bridgeKey, userText, assistantText, generationMode, \{ userInitiated: true \}\)/,
    );
    assert.match(stepwise, /requestBridgeStepwise\(bridgeKey, userText, assistantText, "auto"\)/);
    assert.match(stepwise, /normalizedMode === "manual" && options\.userInitiated !== true/);
    assert.match(stepwise, /stepwiseGenerationMode\(\) === normalizedMode/);
    assert.match(stepwise, /state\.bridgePendingMode === normalizedMode/);
    assert.match(stepwise, /Object\.prototype\.hasOwnProperty\.call\(normalizedPatch, "generationMode"\)/);
    assert.match(stepwise, /if \(!Object\.prototype\.hasOwnProperty\.call\(nextSettings, "generationMode"\)\)/);
    assert.match(stepwise, /nextSettings\.generationMode = stepwiseGenerationMode\(\);/);
    const appearanceStart = stepwise.indexOf("function appearanceSettingsHtml()");
    const settingsStart = stepwise.indexOf("function settingsHtml()", appearanceStart);
    const appearanceMarkup = stepwise.slice(appearanceStart, settingsStart);
    assert.doesNotMatch(appearanceMarkup, /data-action="generation-mode"/);
    const footerStart = stepwise.indexOf('<div class="csw-runtime-grid"', settingsStart);
    const generationModeControl = stepwise.indexOf('data-action="generation-mode"', footerStart);
    const promptClickControl = stepwise.indexOf('data-action="prompt-click-mode"', footerStart);
    assert.ok(footerStart >= 0 && generationModeControl > footerStart && promptClickControl > generationModeControl);
    assert.match(stepwise, /<span class="csw-metric-label">模式<\/span>/);
    assert.match(stepwise, /return normalizeGenerationMode\(value\) === "manual" \? "手动刷新" : "自动生成";/);
    assert.match(stepwise, /return setGenerationMode\(nextGenerationMode\(\)\);/);
    assert.match(stepwise, /return writePromptClickMode\(nextPromptClickMode\(\)\);/);
    assert.match(stepwise, /button\.csw-metric-action\s*\{[^}]*padding:\s*0;/s);
    assert.match(
      stepwise,
      /\.csw-click-mode,[\s\S]*?\.csw-generation-mode\s*\{[^}]*min-width:\s*0;/,
    );
    assert.match(stepwise, /\.csw-generation-mode\s*\{[^}]*white-space:\s*nowrap;/s);
    assert.match(
      stepwise,
      /\.csw-metric-value,[\s\S]*?\.csw-metric-action\s*\{[^}]*overflow:\s*visible;[^}]*text-overflow:\s*clip;/,
    );
    assert.match(
      stepwise,
      /\.csw-metric-value,[\s\S]*?\.csw-generation-mode \.csw-metric-action\s*\{[^}]*white-space:\s*nowrap;/,
    );
    assert.match(
      stepwise,
      /\.csw-click-mode \.csw-metric-action\s*\{[^}]*overflow-wrap:\s*anywhere;[^}]*white-space:\s*normal;/,
    );
    assert.match(
      stepwise,
      /@container csw-panel \(max-width: 440px\)[\s\S]*?\.csw-settings-footer\s*\{[^}]*display:\s*grid;[^}]*grid-template-columns:\s*minmax\(max-content, 1fr\) auto;/,
    );
    assert.match(
      stepwise,
      /@container csw-panel \(max-width: 440px\)[\s\S]*?\.csw-runtime-grid\s*\{[^}]*grid-template-columns:\s*minmax\(0, max-content\) minmax\(0, 1fr\);[^}]*width:\s*100%;/,
    );
    assert.match(
      stepwise,
      /@container csw-panel \(max-width: 440px\)[\s\S]*?\.csw-command-button\s*\{[^}]*flex:\s*0 0 30px;[^}]*height:\s*30px;[^}]*padding:\s*0;[^}]*width:\s*30px;/,
    );
    assert.match(
      stepwise,
      /@container csw-panel \(max-width: 440px\)[\s\S]*?\.csw-command-label\s*\{[^}]*display:\s*none;/,
    );
    assert.match(
      stepwise,
      /class="csw-command-button"[^>]*title="\$\{escapeAttr\(title\)\}"[^>]*aria-label="\$\{escapeAttr\(title\)\}"/,
    );
    assert.match(
      stepwise,
      /@container csw-panel \(max-width: 360px\)[\s\S]*?\.csw-runtime-grid\s*\{[^}]*grid-template-columns:\s*minmax\(0, 1fr\);/,
    );
    assert.match(
      stepwise,
      /@container csw-panel \(max-width: 360px\)[\s\S]*?\.csw-generation-mode,[\s\S]*?\.csw-click-mode\s*\{[^}]*width:\s*100%;/,
    );
    assert.match(
      stepwise,
      /@container csw-panel \(max-width: 320px\)[\s\S]*?\.csw-metric\s*\{[^}]*white-space:\s*nowrap;/,
    );
    assert.match(
      stepwise,
      /@container csw-panel \(max-width: 320px\)[\s\S]*?\.csw-command-button\s*\{[^}]*flex:\s*0 0 28px;[^}]*height:\s*28px;[^}]*width:\s*28px;/,
    );
    const toggleStart = stepwise.indexOf("async function setGenerationMode(value)");
    const immediateCancel = stepwise.indexOf(
      "applyRuntimeSettings({ ...(state.settings || {}), generationMode: nextMode });",
      toggleStart,
    );
    const settingsSave = stepwise.indexOf('bridgeCall("/settings/set", {', toggleStart);
    assert.ok(toggleStart >= 0 && immediateCancel > toggleStart && settingsSave > immediateCancel);

    const progressStart = stepwise.indexOf("function nextProgressState()");
    const manualProgressGuard = stepwise.indexOf('if (stepwiseGenerationMode() === "manual") return null;', progressStart);
    const localScanProgress = stepwise.indexOf('state.scanStatus === "assistant-changed"', progressStart);
    assert.ok(progressStart >= 0 && manualProgressGuard > progressStart && localScanProgress > manualProgressGuard);
    assert.match(stepwise, /title: "当前为手动模式"/);
    assert.doesNotMatch(stepwise, /title: "待生成"/);

    const outlineExpressionStart = stepwise.indexOf("function usesOutlineExpression(");
    const outlineExpressionEnd = stepwise.indexOf("function resolveFabExpression(", outlineExpressionStart);
    const outlineExpression = stepwise.slice(outlineExpressionStart, outlineExpressionEnd);
    assert.match(outlineExpression, /stepwiseWaitingForManualRefresh\(\)/);

    const runtimePresentationStart = stepwise.indexOf("function settingsRuntimePresentation(");
    const runtimePresentationEnd = stepwise.indexOf("function settingsCommandHtml(", runtimePresentationStart);
    const runtimePresentation = stepwise.slice(runtimePresentationStart, runtimePresentationEnd);
    assert.match(runtimePresentation, /!outlineExpression && stepwiseWaitingForManualRefresh\(settings\)/);

    const scanStart = stepwise.indexOf("function scan(");
    const outlineRefresh = stepwise.indexOf("void refreshOutline({ message, assistantHash: hash });", scanStart);
    const manualScanBranch = stepwise.indexOf('if (generationMode === "manual" && !manualResultVisible && !manualRequestPending)', scanStart);
    const cachedScanBranch = stepwise.indexOf('else if (hasSuccessfulCache)', scanStart);
    const automaticGenerate = stepwise.indexOf('requestBridgeStepwise(bridgeKey, userText, assistantText, "auto")', scanStart);
    assert.ok(scanStart >= 0 && outlineRefresh > scanStart && manualScanBranch > outlineRefresh);
    assert.ok(cachedScanBranch > manualScanBranch);
    assert.ok(automaticGenerate > cachedScanBranch);
  });

  it("keeps feature tab order draggable and persistent", async () => {
    const stepwise = await readStepwiseSource();

    assert.match(stepwise, /const VIEW_ORDER_KEY = "codex-stepwise-view-order-v1";/);
    assert.match(stepwise, /function normalizeViewOrder\(value\)/);
    assert.match(stepwise, /function persistViewOrder\(order\)/);
    assert.match(stepwise, /function installViewTabReorder\(\)/);
    assert.match(stepwise, /data-reorderable="true"/);
    assert.match(stepwise, /state\.viewReorderCleanup\?\.\(\)/);
    assert.match(stepwise, /syncViewTabSelection\(state\.activeTab, true\);/);
    assert.match(stepwise, /dataset\.codexStepwiseStyleVersion === SCRIPT_VERSION/);
    assert.match(stepwise, /style\.dataset\.codexStepwiseStyleVersion = SCRIPT_VERSION/);
    assert.match(stepwise, /VIEW_SLIDE_MS = 240/);
    assert.match(stepwise, /VIEW_INDICATOR_MS = 220/);
  });

});

// issue #2256/#2255：app-server model request patch 的 miss 熔断以前被 provider
// 重试路径提前 return 绕过，失败变成 250ms 无限重试（每轮全量 fetch 全部 app asset）。
describe("renderer injection app-server model request patch", () => {

  interface AppServerPatchHarness {
    install: () => void;
    sweeps: () => number;
    diagnostics: () => string[];
    settle: () => Promise<void>;
  }

  function appServerPatchRuntime(renderer: string, patchSucceeds: boolean): AppServerPatchHarness {
    const start = renderer.indexOf("  const appServerModelRequestPatchMaxMisses = ");
    const end = renderer.indexOf("\n  function ensureCodexModelWhitelistInstalls(", start);
    assert.ok(start >= 0 && end > start, "app-server model request patch block not found");
    const source = renderer.slice(start, end);

    let sweeps = 0;
    let pending: Array<() => void> = [];
    const diagnostics: string[] = [];
    const timers: Array<number> = [];
    const fakeWindow: Record<string, unknown> = {
      setTimeout: ((fn: () => void) => {
        timers.push(0);
        pending.push(fn);
        return 0;
      }) as unknown,
      clearTimeout: () => {},
    };

    const factory = new Function(
      "window",
      "codexAppServerModelRequestPatchVersion",
      "codexRemoteSessionProviderPatchEnabled",
      "loadAppServerRequestCandidates",
      "patchAppServerModelRequestClient",
      "sendCodexPlusDiagnostic",
      "Date",
      `${source}\nreturn installAppServerModelRequestPatch;`,
    );

    const install = factory(
      fakeWindow,
      1,
      // provider patch 开关两态都要测：以前 enabled 时走提前 return 绕过熔断。
      () => true,
      () =>
        new Promise((resolve) => {
          sweeps += 1;
          pending.push(() => resolve({ modules: [{}], candidates: [{}], sources: [], discovery: "fallback" }));
        }),
      () => patchSucceeds,
      (event: string) => diagnostics.push(event),
      Date,
    ) as () => void;

    const settle = async () => {
      // 重试定时器是挂起的回调：排空 sweep 再触发到期的 retry，直到没有新定时器。
      for (let round = 0; round < 32; round += 1) {
        if (!pending.length) break;
        const flushSweeps = pending;
        pending = [];
        flushSweeps.forEach((resolve) => resolve());
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      }
    };

    return { install, sweeps: () => sweeps, diagnostics: () => diagnostics, settle };
  }

  it("does not start a new sweep while the previous one is still running", async () => {
    const harness = appServerPatchRuntime(renderer, false);

    for (let i = 0; i < 20; i += 1) harness.install();

    assert.equal(harness.sweeps(), 1);
    await harness.settle();
  });

  it("stops retrying via the provider path once maxMisses is reached", async () => {
    const harness = appServerPatchRuntime(renderer, false);

    // 反复 install + settle，让每轮 miss 走完 provider 重试调度。
    for (let i = 0; i < 40; i += 1) {
      harness.install();
      await harness.settle();
    }

    // 关键回归断言：以前 provider 路径无限重试（40 轮 = 40 次 sweep），
    // 现在到 maxMisses(8) 就熔断停手。
    assert.equal(harness.sweeps(), 8);
    assert.equal(harness.diagnostics().filter((e) => e === "model_app_server_request_patch_not_found").length, 1);
    assert.deepEqual(harness.diagnostics().at(-1), "model_app_server_request_patch_skipped");
    const settled = harness.sweeps();
    harness.install();
    await harness.settle();
    assert.equal(harness.sweeps(), settled);
  });

  it("keeps working normally when the patch actually lands", async () => {
    const harness = appServerPatchRuntime(renderer, true);

    harness.install();
    await harness.settle();
    for (let i = 0; i < 10; i += 1) harness.install();

    assert.equal(harness.sweeps(), 1);
    assert.deepEqual(harness.diagnostics(), ["model_app_server_request_patch_installed"]);
  });
});

// renderer-inject.js 现在是「分片源码 + 生成产物」：真正的源码在
// assets/inject/renderer-inject/*.js，产物是拼回去的单体文件，供 assets.rs 的
// include_str! 和本文件的大量按路径断言消费。
// 这组用例防止有人只改产物、不回改分片，让两边悄悄分叉。
describe("renderer inject 分片与产物一致", () => {
  const fragmentDir = new URL("../../../assets/inject/renderer-inject/", import.meta.url);

  it("清单覆盖全部源码分片，行数逐片匹配，按顺序拼接与产物逐字节一致", async () => {
    const { fragments } = JSON.parse(await readFile(new URL("manifest.json", fragmentDir), "utf8")) as {
      fragments: Array<{ name: string; lines: number }>;
    };
    assert.ok(Array.isArray(fragments) && fragments.length > 0);
    const names = fragments.map(({ name }) => name);
    const files = (await readdir(fragmentDir, { withFileTypes: true }))
      .filter((entry) => entry.isFile() && entry.name.endsWith(".js"))
      .map((entry) => entry.name);
    assert.equal(new Set(names).size, names.length, "清单不得重复引用同一分片");
    assert.deepEqual([...names].sort(), files.sort());
    const bodies = await Promise.all(fragments.map(async ({ name, lines }) => {
      const body = await readFile(new URL(name, fragmentDir), "utf8");
      assert.ok(body.endsWith("\n"), `分片 ${name} 未以换行收尾`);
      assert.equal(body.split("\n").length - 1, lines, name);
      return body;
    }));
    assert.equal(bodies.join(""), renderer, "产物与分片不一致，请跑 node scripts/assemble-renderer-inject.mjs 重新组装。");
    assert.doesNotThrow(() => new Function(renderer));
  });
});

/**
 * 拓展接口层的契约测试。
 *
 * 这些测试把 01-registry.js 与 91-extension-api.js 的定义抽出来单独执行，
 * 不依赖真实 DOM——注册中心本身刻意不读 DOM，正是为了让它可以这样被验证。
 */
describe("拓展注册中心", () => {

  interface RegistryHarness {
    registry: { rowActions: Map<string, unknown>; navEntries: Map<string, unknown>; pages: Map<string, unknown>; menuItems: Map<string, unknown> };
    register: (kind: string, reg: Map<string, unknown>, id: string, def: unknown, key: string) => () => void;
    registerSelector: (selector: string) => boolean;
    extensionSelector: () => string;
    isExtensionNode: (node: unknown) => boolean;
    items: (reg: Map<string, unknown>) => Array<Record<string, unknown>>;
    runCallback: (key: string, label: string, cb: () => unknown) => { ok: boolean; value?: unknown; error?: string };
    failures: () => Array<{ script_key: string; message: string }>;
    registryLog: () => unknown[];
  }

  async function registryRuntime(): Promise<RegistryHarness> {
    // 直接读注册中心分片本身：它刻意不读 DOM、不依赖 prelude 常量，所以能独立执行。
    // 不要从产物里 indexOf 切片——注册中心与接口层之间隔着十来个分片，区间会失控。
    const source = await readFile(
      new URL("../../../assets/inject/renderer-inject/01-registry.js", import.meta.url),
      "utf8",
    );

    const windowValue: Record<string, unknown> = {};
    const documentValue = {
      // registerCodexPlusExtensionSelector 用空 fragment 验证选择器语法，
      // 非法选择器会抛错，模拟这个方法就足以覆盖合法性判定。
      createDocumentFragment: () => ({
        querySelector: (selector: string) => {
          if (/[<>]/.test(selector)) throw new Error("invalid selector");
          return null;
        },
      }),
    };
    const factory = new Function(
      "window",
      "document",
      `${source}
return { codexPlusRegistry, registerCodexPlusExtension, registerCodexPlusExtensionSelector,
  codexPlusExtensionSelector, isCodexPlusExtensionNode, codexPlusExtensionItems,
  runCodexPlusExtensionCallback };`,
    );
    const api = factory(windowValue, documentValue) as Record<string, unknown>;
    return {
      registry: api.codexPlusRegistry as RegistryHarness["registry"],
      register: api.registerCodexPlusExtension as RegistryHarness["register"],
      registerSelector: api.registerCodexPlusExtensionSelector as RegistryHarness["registerSelector"],
      extensionSelector: api.codexPlusExtensionSelector as RegistryHarness["extensionSelector"],
      isExtensionNode: api.isCodexPlusExtensionNode as RegistryHarness["isExtensionNode"],
      items: api.codexPlusExtensionItems as RegistryHarness["items"],
      runCallback: api.runCodexPlusExtensionCallback as RegistryHarness["runCallback"],
      failures: () => (windowValue.__codexPlusExtensionFailures || []) as Array<{ script_key: string; message: string }>,
      registryLog: () => (windowValue.__codexPlusRegistryLog || []) as unknown[],
    };
  }

  it("第三方项从 1000 起排，不会插到内置项前面", async () => {
    const runtime = await registryRuntime();
    runtime.register("rowAction", runtime.registry.rowActions, "builtin:a", { order: 10, onActivate() {} }, "builtin");
    runtime.register("rowAction", runtime.registry.rowActions, "ext:b", { order: 5, onActivate() {} }, "user:x.js");
    const items = runtime.items(runtime.registry.rowActions);
    // 传入的 5 被抬到 1000：内置项永远排在拓展项之前。
    assert.deepEqual(items.map((item) => item.id), ["builtin:a", "ext:b"]);
    assert.equal(items[1].order, 1000);
    // 内置拓展（scriptKey 为 builtin:*）经公开接口注册时可以用 0~999，排在第三方前面。
    runtime.register("rowAction", runtime.registry.rowActions, "builtin:session-delete:rowAction:x", { order: 10, onActivate() {} }, "builtin:session-delete");
    const ordered = runtime.items(runtime.registry.rowActions);
    assert.equal(ordered[0].id, "builtin:session-delete:rowAction:x");
    assert.equal(ordered[0].order, 10);
  });

  it("按脚本配额限制注册数量，超出时抛错", async () => {
    const runtime = await registryRuntime();
    for (let index = 0; index < 16; index += 1) {
      runtime.register("navEntry", runtime.registry.navEntries, `ext:${index}`, { onActivate() {} }, "user:noisy.js");
    }
    assert.throws(
      () => runtime.register("navEntry", runtime.registry.navEntries, "ext:overflow", { onActivate() {} }, "user:noisy.js"),
      /最多注册 16 项/,
    );
    // 另一个脚本不受影响。
    assert.doesNotThrow(
      () => runtime.register("navEntry", runtime.registry.navEntries, "ext:other", { onActivate() {} }, "user:other.js"),
    );
  });

  it("拒绝重复 id 与缺少回调的定义", async () => {
    const runtime = await registryRuntime();
    runtime.register("page", runtime.registry.pages, "ext:p", { render() {} }, "user:x.js");
    assert.throws(
      () => runtime.register("page", runtime.registry.pages, "ext:p", { render() {} }, "user:x.js"),
      /已被占用/,
    );
    assert.throws(
      () => runtime.register("page", runtime.registry.pages, "ext:empty", {}, "user:x.js"),
      /必须提供 render \/ onActivate/,
    );
  });

  it("菜单项的开关形态（只给 onChange）不被校验误拒", async () => {
    const runtime = await registryRuntime();
    // 开关形态没有 render / onActivate，早期实现会把它当成非法定义拒掉。
    assert.doesNotThrow(
      () => runtime.register("menuItem", runtime.registry.menuItems, "ext:toggle", { onChange() {} }, "user:x.js"),
    );
    assert.doesNotThrow(
      () => runtime.register("page", runtime.registry.pages, "ext:cleanup-only", { onCleanup() {} }, "user:x.js"),
    );
  });

  it("dispose 只移除自己注册的那一项", async () => {
    const runtime = await registryRuntime();
    const dispose = runtime.register("page", runtime.registry.pages, "ext:first", { render() {} }, "user:x.js");
    runtime.register("page", runtime.registry.pages, "ext:second", { render() {} }, "user:y.js");
    dispose();
    assert.deepEqual([...runtime.registry.pages.keys()], ["ext:second"]);
    // 重复 dispose 不应误删后来者。
    dispose();
    assert.deepEqual([...runtime.registry.pages.keys()], ["ext:second"]);
  });

  it("选择器登记拒绝非法语法，避免 closest() 在每次 mutation 上抛错", async () => {
    const runtime = await registryRuntime();
    assert.equal(runtime.registerSelector('[data-codex-plus-ext="a"]'), true);
    assert.match(runtime.extensionSelector(), /data-codex-plus-ext/);
    assert.equal(runtime.registerSelector("div << p"), false);
    assert.equal(runtime.registerSelector(""), false);
  });

  it("回调抛错时记进该脚本的失败通道，不向调用方抛出", async () => {
    const runtime = await registryRuntime();
    const outcome = runtime.runCallback("user:broken.js", "rowAction.onActivate", () => {
      throw new Error("boom");
    });
    assert.equal(outcome.ok, false);
    assert.match(String(outcome.error), /boom/);
    assert.equal(runtime.failures().length, 1);
    assert.equal(runtime.failures()[0].script_key, "user:broken.js");
  });
});

/**
 * 对外接口层的护栏测试。
 *
 * 接口层挂在 window.codexPlus 上、面向第三方脚本，所以「哪些能力被开放」必须
 * 有测试守着——新增路由时默认不开放，漏网才是 bug。
 */
describe("拓展接口层", () => {
  function publishedApi() {
    const mounts = statements.filter((node) => ts.isExpressionStatement(node) && ts.isBinaryExpression(node.expression)
      && node.expression.operatorToken.kind === ts.SyntaxKind.EqualsToken && node.expression.left.getText() === "window.codexPlus");
    assert.equal(mounts.length, 1, "公开接口必须在主闭包内挂载一次");
    const calls: unknown[] = [];
    let failNext = false;
    const manifest = { id: "sample", routes: ["/usage/history"] };
    const window = {
      __codexPlusUserScripts: { currentKey: "sample.js", scripts: { "sample.js": { manifest } } },
      __codexSessionDeleteBridge: async (route: string, payload: unknown) => {
        calls.push([route, payload]);
        if (failNext) { failNext = false; throw new Error("bridge-boom"); }
        return { providers: [{ id: "p", name: "P", price: null, modelPrices: {} }] };
      },
    };
    const api = new Function("window", "codexPlusHostToken", `
      ${rendererSource("codexPlusPageClass", "codexPlusRailSelector", "codexPlusRailDestinationSelector", "actionGroupClass", "moreMenuClass",
        "codexPlusCreateExtension", "codexPlusExtensionManifest")}
      ${renderer.slice(declarations.get("codexPlusExtensionApiVersion")!.getStart(), declarations.get("buildCodexPlusExtensionApi")!.end)}
      ${mounts[0].getText()}
      return { published: window.codexPlus, routes: codexPlusExtensionRoutes, create: codexPlusCreateExtension };
    `)(window, Object.freeze({}));
    return { ...api, manifest, calls, rejectNext: () => { failNext = true; } };
  }

  it("公开 API 保持已发布的类名、插件别名与脚本清单隔离", () => {
    const { published, create, manifest } = publishedApi();
    assert.equal(published.extension, create);
    assert.equal(published.plugin, create);
    assert.deepEqual(published.script, { key: "sample.js", manifest });
    published.script.manifest.routes.push("/settings/set");
    assert.deepEqual(manifest.routes, ["/usage/history"]);
    const expected = {
      pageClass: "codex-plus-page-overlay", pageNavAttribute: "data-codex-plus-page-nav",
      railSelector: "nav[data-app-navigation-rail]", railDestinationSelector: "[data-sidebar-destination]",
      actionGroupClass: "codex-session-actions", moreMenuClass: "codex-session-more-menu",
      toastClass: "codex-delete-toast", extensionAttribute: "data-codex-plus-ext",
    };
    for (const [name, value] of Object.entries(expected)) assert.equal(published.constants[name], value, name);
  });

  // extension-types.test.ts 已逐条比对声明与白名单；这里验证实际挂载的 call 确实能把请求送到桥上。
  it("已开放的用量、诊断和 CDP 路由均可经公开接口调用", async () => {
    const { routes, published, calls } = publishedApi();
    for (const route of ["/usage/history", "/usage/executions", "/usage/execution-detail", "/usage/archive", "/diagnostics/log",
      "/cdp/targets", "/cdp/evaluate", "/request-log/recent", "/proxy-status", "/thread-usage-live", "/backend/status", "/settings/public",
      "/provider-prices/public", "/model-catalog/public"]) {
      assert.ok(routes.has(route), route);
    }
    for (const route of routes) {
      const result = await published.call(route);
      assert.deepEqual(calls.at(-1), [route, {
        __codexPlusExtensionId: "sample",
        __codexPlusExtensionManifest: true,
      }]);
      if (route === "/provider-prices/public") assert.deepEqual(result, { providers: [{ id: "p", name: "P", price: null, modelPrices: {} }] });
    }
  });

  it("拒绝设置、皮肤、供应商、会话写入和未脱敏目录等内部路由，不能打到桥上", async () => {
    const { published, calls, routes } = publishedApi();
    for (const route of ["/settings/set", "/settings/get", "/settings/catalog", "/dream-skin", "/delete", "/undo", "/share/create",
      "/providers/list", "/providers/commit", "/providers/test", "/providers/models", "/providers/gateway", "/hooks/files",
      "/hooks/file/write", "/hooks/test-run", "/codex-model-catalog", "/codex-config-model", "/remote-control", "/remote-control/robots", "/weixin-connect", "/unknown"]) {
      assert.equal(routes.has(route), false, route);
      await assert.rejects(published.call(route, {}), /未开放的路由/, route);
    }
    assert.deepEqual(calls, []);
  });

  // 同参合并、过期、超时和失败响应由 extension-runtime-hardening2.test.ts 专测。
  it("不同参数分别请求，诊断不合并，桥接 reject 后允许重试", async () => {
    const { published, calls, rejectNext } = publishedApi();
    await Promise.all([5, 9].map((limit) => published.call("/request-log/recent", { limit })));
    await Promise.all([1, 2].map(() => published.call("/diagnostics/log", { event: "a" })));
    assert.deepEqual(calls, [["/request-log/recent", {
      limit: 5, __codexPlusExtensionId: "sample", __codexPlusExtensionManifest: true,
    }], ["/request-log/recent", {
      limit: 9, __codexPlusExtensionId: "sample", __codexPlusExtensionManifest: true,
    }], ["/diagnostics/log", {
      event: "a", __codexPlusExtensionId: "sample", __codexPlusExtensionManifest: true,
    }], ["/diagnostics/log", {
      event: "a", __codexPlusExtensionId: "sample", __codexPlusExtensionManifest: true,
    }]]);
    rejectNext();
    const poll = () => published.call("/thread-usage-live", { session: "s1" });
    await assert.rejects(poll(), /bridge-boom/);
    await poll();
    assert.deepEqual(calls.slice(4), Array(2).fill(["/thread-usage-live", {
      session: "s1", __codexPlusExtensionId: "sample", __codexPlusExtensionManifest: true,
    }]));
  });
});

describe("拓展菜单与设置页挂载", () => {
  function modal(tab: string, sections = "", page = true) {
    const events: unknown[] = [];
    const window = { __codexPlusExtensionFailures: [] as { script_key: string; message: string }[] };
    const handlers = new Map<string, (event: unknown) => void>();
    const body = { querySelector: () => ({ setAttribute: (key: string, value: string) => events.push([key, value]) }) };
    const header = {};
    const makeNode = () => ({
      className: "", innerHTML: "", dataset: {}, children: [] as unknown[], setAttribute() {},
      appendChild(child: unknown) { this.children.push(child); },
      firstElementChild: { appendChild: (child: unknown) => { assert.equal(child, header); events.push("header"); } },
    });
    const content = { querySelector: (selector: string) => selector === ".codex-plus-modal-body" ? body : selector === ".codex-plus-modal-header" ? header : null,
      appendChild: () => events.push("layout") };
    const overlay = {
      ...makeNode(), querySelectorAll: () => [], remove: () => events.push("remove"),
      querySelector: (selector: string) => {
        if (selector === ".codex-plus-modal-content") return content;
        if (!page && selector === ".codex-plus-modal-close") {
          return { addEventListener: (_: string, fn: (event: unknown) => void) => handlers.set("close", fn) };
        }
        return null;
      },
      addEventListener: (type: string, fn: (event: unknown) => void) => handlers.set(type, fn),
    };
    const nodes: ReturnType<typeof makeNode>[] = [];
    const document = { querySelectorAll: () => [], body: { appendChild: (node: unknown) => assert.equal(node, overlay) },
      createElement() { if (!overlay.className) return overlay; const node = makeNode(); nodes.push(node); return node; } };
    class Target {
      attrs: Record<string, string> = {};
      closest(selector: string) { return selector.slice(1, -1) in this.attrs ? this : null; }
      getAttribute(name: string) { return this.attrs[name]; }
      setAttribute(name: string, value: string) { this.attrs[name] = value; }
    }
    const open = new Function("window", "document", "Element", "events", "sections", `
      ${rendererSource("openCodexPlusModal", "openCodexPlusExtensions", "openCodexPlusSponsor", "codexPlusModalTab", "_codexPlusSettingsL",
        "codexPlusExtensionsTab", "codexPlusSponsorTab", "codexPlusPageClass", "codexPlusPageTitle", "installCodexPlusPageLayout",
        "renderCodexPlusPageNavItems", "renderCodexPlusExtensionMenuRows", "handleCodexPlusExtensionMenuClick", "codexPlusExtensionItems",
        "codexPlusExtensionMenuToggle",
        "runCodexPlusExtensionCallback", "codexPlusMarkExtensionFailure", "escapeHtml")}
      const noop = () => {}, empty = () => "";
      const navigateCodexPlusPage = () => false, mountCodexPlusPage = node => document.body.appendChild(node);
      const applyCodexPlusTheme = noop, applyCodexPlusZoom = noop, renderCodexPlusMenu = noop, refreshCodexPlusBackendToggles = noop,
        renderBackendStatus = noop, loadUserScripts = noop, loadCodexAmbientSuggestionsSetting = noop, observeCodexPlusPageLayout = noop,
        syncCodexPlusSettingsGroups = noop, handleExtensionIconError = noop, handleExtensionIconLoad = noop,
        mountCodexPlusExtensionDetail = noop;
      const codexPlusVersion = "test", codexPlusBuild = "test", codexPlusExtensionsQuery = "", codexPlusSettingsActiveGroup = "tools",
        codexPlusSettingsCatalog = {}, codexPlusAdsLoaded = true, codexPlusDiscoveryIcons = {}, codexPlusSettingsSectionsFingerprint = empty,
        renderCodexPlusExtensionsDetail = empty, renderCodexPlusAds = empty, renderCodexPlusSettingsCatalogSections = () => sections,
        renderCodexPlusSettingsSectionGroups = () => "<section data-addon></section>", renderCodexPlusExtensionsNav = () => "scripts",
        renderCodexPlusSettingsNavItems = () => "groups";
      let active, codexPlusExtensionsSelected;
      const selectCodexPlusTab = tab => events.push(active = tab), codexPlusActiveEntry = () => active,
        setCodexPlusSidebarNavActive = (on, entry) => events.push([on, entry]), closeCodexPlusPage = () => events.push("close"),
        openCodexPlusFoldedPage = name => events.push(name), loadCodexPlusSettingsCatalog = () => events.push("retry"),
        postJson = route => events.push(route);
      const codexPlusRegistry = { menuItems: new Map([
        ["toggle", { id: "toggle", scriptKey: "good", toggleValue: () => true, onChange: value => events.push(value) }],
        ["action", { id: "action", scriptKey: "broken", onActivate: () => { throw new Error("broken action"); } }],
      ]) };
      return (tab, page) => {
        if (page && tab === "extensions") return openCodexPlusExtensions();
        if (page && tab === "sponsor") return openCodexPlusSponsor();
        openCodexPlusModal({ page, tab });
      };
    `)(window, document, Target, events, sections);
    open(tab, page);
    const click = (attrs: Record<string, string>) => {
      const target = Object.assign(new Target(), { attrs });
      handlers.get("click")!({ target });
      return attrs;
    };
    const close = () => handlers.get("close")!({ preventDefault() {}, stopPropagation() {} });
    return { events, html: overlay.innerHTML, nodes, body, click, close, failures: window.__codexPlusExtensionFailures };
  }

  it("groups the settings homepage into labelled cards and keeps hidden service controls hidden", async () => {
    const catalog = JSON.parse(await readFile(settingsCatalogUrl, "utf8"));
    const page = await settingsCatalogRuntime(async () => catalog);
    await page.load();
    const { html } = modal("home", page.sections());
    assert.match(html, /<input[^>]*data-codex-extensions-search="true"/);
    assert.match(html, /data-codex-plus-extensions-detail="true"/);
    assert.match(html, /data-addon.*data-codex-plus-settings-group="ext-menu".*data-codex-plus-ext-menu-host="true".*data-codex-plus-settings-group="tools".*提出问题/s);
    // 每个分组一个容器，左栏一项对应一个；标签就是分组标题。
    const groups = Array.from(html.matchAll(/<div class="codex-plus-settings-group" data-codex-plus-settings-group="([^"]+)" data-codex-plus-settings-label="([^"]+)"/g), ([, id, label]) => ({ id, label }));
    const expectedGroupEntries = catalog.groups
      .filter((group: { id: string }) => catalog.items.some((item: { group: string; surfaces: string[] }) => item.group === group.id && item.surfaces.includes("codex"))
        || catalog.builtins.some((entry: { group: string }) => entry.group === group.id))
      .map((group: { id: string; title: string }) => ({ id: group.id, label: group.title }));
    // 「拓展设置」的容器总在；没有拓展菜单项时由样式隐藏、左栏也不列。
    assert.deepEqual(groups, [...expectedGroupEntries, { id: "ext-menu", label: "拓展设置" }, { id: "tools", label: "工具与关于" }]);
    const sections = Array.from(html.matchAll(/<section class="codex-plus-settings-section" aria-label="([^"]+)"[^>]*>([\s\S]*?)<\/section>/g));
    const expectedGroups = expectedGroupEntries.map((group: { label: string }) => group.label);
    assert.deepEqual(sections.map((match) => match[1]), [...expectedGroups, "拓展设置", "工具与关于"]);
    // 「拓展设置」的行由拓展菜单运行时填，模板里没有卡片。
    for (const [, title, contents] of sections.filter((match) => match[1] !== "拓展设置")) {
      assert.ok(contents.includes(`<h2 class="codex-plus-settings-section-title">${title}</h2>`));
      assert.ok(contents.includes('class="codex-plus-settings-card"'));
      assert.ok(contents.includes('class="codex-plus-row"'));
    }
    const css = installRendererStyle()[0].textContent ?? "";
    assert.match(css, /\.codex-plus-settings\s+\.codex-plus-row\[hidden\]\s*\{\s*display:\s*none\s*;/);
    assert.match(css, /\.codex-plus-settings\[data-codex-plus-settings-paged="true"\] > \.codex-plus-settings-group:not\(\[data-active="true"\]\) \{ display: none; \}/);
  });

  it("先搬入原有正文再选中初始页，设置和拓展各有左栏，推荐内容没有左栏", () => {
    for (const tab of ["home", "extensions", "userScripts", "sponsor"]) {
      const h = modal(tab);
      const active = tab === "userScripts" ? "extensions" : tab;
      const layout = h.nodes.find((node) => node.className === "codex-plus-page-layout")!;
      const main = h.nodes.find((node) => node.className === "codex-plus-page-main")!;
      const nav = h.nodes.find((node) => node.className === "codex-plus-page-nav");
      assert.deepEqual(layout.children, active === "sponsor" ? [main] : [nav, main]);
      assert.equal(main.children[0], h.body);
      if (active !== "sponsor") {
        assert.ok(nav, `${active} 缺少左栏`);
        assert.ok(nav.innerHTML.includes('data-codex-plus-page-nav-body="true"'));
        assert.ok(nav.innerHTML.includes(active === "home" ? "groups" : "scripts"));
      }
      assert.deepEqual(h.events.slice(-3), ["layout", active, [true, active]]);
      if (active === "home") assert.deepEqual(h.events.slice(1, 3), ["header", ["data-codex-plus-settings-paged", "true"]]);
      assert.doesNotMatch(h.html, /class="codex-plus-modal-close"/);
    }
    const dialog = modal("home", "", false);
    dialog.close();
    assert.equal(dialog.events.at(-1), "remove");
  });

  it("拓展菜单只挂载一次，点击优先于内置动作，异常按脚本隔离", () => {
    const h = modal("home");
    const rows = h.html.match(/data-codex-plus-ext-menu-host="true"[^>]*>(.*?)<\/section>/s)?.[1];
    assert.ok(rows);
    assert.equal(h.html.split('data-codex-plus-ext-menu="true"').length - 1, 1);
    assert.match(rows, /<button[^>]*data-codex-plus-ext-setting="toggle"[^>]*role="switch"[^>]*aria-checked="true"/);
    assert.match(rows, /<button[^>]*data-codex-plus-ext-action="action"/);
    h.events.length = 0;
    h.click({ "data-codex-plus-ext-action": "action", "data-codex-open-devtools": "true" });
    assert.deepEqual(h.events, []);
    assert.equal(h.failures[0].script_key, "broken");
    assert.match(h.failures[0].message, /broken action/);
    const attrs = h.click({ "data-codex-plus-ext-setting": "toggle", "data-enabled": "true" });
    assert.equal(attrs["aria-checked"], "false");
    assert.equal(attrs["data-enabled"], "false");
    h.click({ "data-codex-open-devtools": "true" });
    h.click({ "data-codex-plus-page-nav": "extensions" });
    h.click({ "data-codex-plus-page-link": "provider" });
    h.click({ "data-codex-plus-settings-catalog-retry": "true" });
    assert.deepEqual(h.events, [false, "/devtools/open", "extensions", "provider", "retry"]);
  });
});

/**
 * 会话视图对齐（issue #2258 / #2085）的夹具运行时。
 *
 * 这里跑的是产物里真实的目标查找与宽度计算函数，配一个极简 DOM 桩——
 * 只实现查找链路真正用到的方法（querySelector/matches/closest/getBoundingClientRect）。
 * 类名夹具直接取自 Codex 打包产物里的字符串，不手写臆造。
 */
function conversationViewRuntime(renderer: string) {
  const start = renderer.indexOf("  // 旧版（26.9xx 之前）内容容器类名清单");
  const end = renderer.indexOf("  function removeLegacyCodexServiceTierBadges(", start);
  assert.ok(start >= 0 && end > start, "conversation view target finder block not found");
  const finderSource = renderer.slice(start, end);
  // 宽度计算与目标查找在文件里不相邻，单独切一段。
  const widthStart = renderer.indexOf("  function conversationViewEffectiveWidth(");
  const widthEnd = renderer.indexOf("  function conversationViewHtmlCenter(", widthStart);
  assert.ok(widthStart >= 0 && widthEnd > widthStart, "conversation view width block not found");
  const widthSource = renderer.slice(widthStart, widthEnd);
  const source = `${finderSource}\n${widthSource}`;

  const selectorStart = renderer.indexOf("  const selectors = {");
  const selectorEnd = renderer.indexOf("  };", selectorStart) + 4;
  assert.ok(selectorStart >= 0, "selectors table not found");
  const selectorsTable = renderer.slice(selectorStart, selectorEnd);

  type FakeEl = {
    tagName: string;
    className: string;
    attrs: Record<string, string>;
    children: FakeEl[];
    parentElement: FakeEl | null;
    style: Record<string, string>;
    dataset: Record<string, string>;
    rect: { left: number; width: number };
    vars: Record<string, string>;
    computedMaxWidth: string;
    padding: { left: string; right: string };
    querySelectorAll(selector: string): FakeEl[];
    querySelector(selector: string): FakeEl | null;
    matches(selector: string): boolean;
    closest(selector: string): FakeEl | null;
    contains(el: FakeEl): boolean;
    getBoundingClientRect(): { left: number; width: number; right: number; top: number; bottom: number; height: number };
  };

  function matches(el: FakeEl, selector: string): boolean {
    if (selector.includes(",")) return selector.split(",").some((part) => matches(el, part.trim()));
    const taggedAttribute = selector.match(/^([a-z]+)(\[.*\])$/);
    if (taggedAttribute) return el.tagName.toLowerCase() === taggedAttribute[1] && matches(el, taggedAttribute[2]);
    if (selector === "div") return el.tagName === "DIV";
    if (/^[a-z]+$/.test(selector)) return el.tagName.toLowerCase() === selector;
    if (selector.startsWith("#")) return el.attrs.id === selector.slice(1);
    if (selector.startsWith("[") && selector.endsWith("]")) {
      const body = selector.slice(1, -1);
      const eq = body.indexOf("=");
      const name = eq === -1 ? body : body.slice(0, eq);
      const value = eq === -1 ? null : body.slice(eq + 1).replace(/^["']|["']$/g, "");
      const actual = el.attrs[name];
      if (actual === undefined) return false;
      return value === null ? true : actual === value;
    }
    if (selector.startsWith(".")) return el.className.split(/\s+/).includes(selector.slice(1));
    throw new Error(`夹具未实现的选择器: ${selector}`);
  }

  function descendants(root: FakeEl, out: FakeEl[] = []): FakeEl[] {
    for (const child of root.children) {
      out.push(child);
      descendants(child, out);
    }
    return out;
  }

  function query(root: FakeEl, selector: string): FakeEl[] {
    const parts = selector.split(",").map((part) => part.trim());
    return descendants(root).filter((el) => parts.some((part) => matches(el, part)));
  }

  function el(tag: string, className = "", attrs: Record<string, string> = {}): FakeEl {
    const node: FakeEl = {
      tagName: tag.toUpperCase(),
      className,
      attrs,
      children: [],
      parentElement: null,
      style: {},
      dataset: {},
      rect: { left: 0, width: 0 },
      vars: {},
      computedMaxWidth: "none",
      padding: { left: "", right: "" },
      querySelectorAll: (selector: string) => query(node, selector),
      querySelector: (selector: string) => query(node, selector)[0] ?? null,
      matches: (selector) => matches(node, selector),
      closest: (selector) => {
        let current: FakeEl | null = node;
        while (current) {
          if (matches(current, selector)) return current;
          current = current.parentElement;
        }
        return null;
      },
      contains: (el) => node === el || descendants(node).includes(el),
      getBoundingClientRect: () => ({
        left: node.rect.left,
        width: node.rect.width,
        right: node.rect.left + node.rect.width,
        top: 0,
        bottom: 0,
        height: 0,
      }),
    };
    return node;
  }

  function append(parent: FakeEl, child: FakeEl): FakeEl {
    parent.children.push(child);
    child.parentElement = parent;
    return child;
  }

  const root = el("body");
  const documentValue = {
    querySelector: (selector: string) => query(root, selector)[0] ?? null,
    querySelectorAll: (selector: string) => query(root, selector),
    documentElement: { getBoundingClientRect: () => ({ left: 0, width: 1440, right: 1440, top: 0, bottom: 0, height: 0 }) },
  };
  const factory = new Function(
    "document",
    "getComputedStyle",
    "sendCodexPlusDiagnostic",
    "codexPlusSettings",
    "localStorage",
    `${selectorsTable}
const conversationViewMinWidth = 320;
const conversationViewMaxAllowedWidth = 4000;
const conversationViewDefaultWidth = 900;
const conversationViewLegacyWidthKey = "codexPlus.threadCenter.maxWidth";
// 夹具只需要观察 style 写入结果，原始值记录这一步用空实现顶掉。
function conversationViewRememberOriginals() {}
function normalizeConversationViewWidth(value) {
  if (value === null || value === undefined || String(value).trim() === "") return null;
  const number = Number(value);
  if (!Number.isFinite(number)) return null;
  return Math.max(320, Math.min(4000, Math.round(number)));
}
function conversationViewWidth() {
  const settingsWidth = normalizeConversationViewWidth(codexPlusSettings().conversationViewMaxWidth);
  if (settingsWidth) return settingsWidth;
  const legacyWidth = normalizeConversationViewWidth(localStorage.getItem(conversationViewLegacyWidthKey));
  return legacyWidth || 900;
}
${source}
return {
  findContent: conversationViewFindContentEl,
  findComposer: conversationViewFindComposerEl,
  effective: conversationViewEffectiveWidth,
  available: conversationViewAvailableWidth,
  apply: conversationViewApplyNativeWidth,
};`,
  );

  const api = factory(
    documentValue,
    (node: FakeEl) => {
      // 同时充当 padding 来源与 CSSStyleDeclaration：兜底的变量反查会读索引属性。
      const style: Record<string, unknown> = {
        paddingLeft: node.padding.left,
        paddingRight: node.padding.right,
        maxWidth: node.computedMaxWidth,
        length: Object.keys(node.vars).length,
        getPropertyValue: (name: string) => node.vars[name] ?? "",
      };
      Object.keys(node.vars).forEach((name, index) => { style[index] = name; });
      return style;
    },
    () => undefined,
    () => ({ conversationView: true, conversationViewMaxWidth: 900 }),
    { getItem: () => null },
  ) as {
    findContent(): FakeEl | null;
    findComposer(): FakeEl | null;
    effective(containerWidth: number): number;
    available(el: FakeEl): number;
    apply(el: FakeEl, effectiveWidth: number): void;
  };

  return { root, el, append, api };
}

describe("renderer injection conversation view alignment", () => {

  // 夹具类名取自真实产物：
  //   旧版内容容器 "… flex shrink-0 flex-col pb-8"
  //   新版内容容器 "relative flex flex-1 shrink-0 flex-col"
  //   页脚包裹层   "relative z-10 flex flex-col mx-auto w-full max-w-(--thread-content-max-width) px-toolbar"
  const legacyContentClass = "mx-auto w-full max-w-(--thread-content-max-width) px-toolbar relative flex shrink-0 flex-col pb-8";
  const newContentClass = "relative flex flex-1 shrink-0 flex-col";

  async function buildFixture(mode: "legacy" | "modern") {
    const runtime = conversationViewRuntime(renderer);
    const scroller = runtime.append(runtime.root, runtime.el("div", "thread-scroll-container"));
    const host = runtime.append(scroller, runtime.el("div", "h-full flex"));
    if (mode === "legacy") {
      runtime.append(host, runtime.el("div", legacyContentClass));
    } else {
      // 新版：结构上只剩居中 + 满宽 + thread 宽度工具类，pb-8 已并入条件组合。
      runtime.append(host, runtime.el(
        "div",
        "relative flex flex-1 shrink-0 flex-col",
        { "data-thread-user-message-navigation-content": "" },
      ));
    }
    // 页脚包裹层带同样的宽度工具类，是最容易被误认成内容容器的节点。
    const footer = runtime.append(host, runtime.el(
      "div",
      "relative z-10 flex flex-col mx-auto w-full max-w-(--thread-content-max-width) px-toolbar",
      { "data-thread-scroll-footer": "true" },
    ));
    runtime.append(footer, runtime.el(
      "div",
      "mx-auto flex w-full max-w-(--thread-body-max-width) flex-col gap-8",
    ));
    return { runtime, scroller, host, footer };
  }

  it("旧版类名容器仍然命中", async () => {
    const { runtime } = await buildFixture("legacy");
    const found = runtime.api.findContent();
    assert.ok(found, "旧版类名应命中");
    assert.match(found.className, /pb-8/);
  });

  // 回归点：新版 Codex 把 max-w-(--thread-content-max-width) 换成
  // max-w-(--thread-body-max-width)、pb-8 消失后，全等匹配归零、居中宽度规则整体失效（#2258）。
  it("新版容器结构变化后仍能命中内容容器", async () => {
    const { runtime, footer } = await buildFixture("modern");
    const found = runtime.api.findContent();
    assert.ok(found, "新版类名变化后必须仍有降级路径，不能返回 null");
    assert.notEqual(found, footer, "不能把页脚包裹层当成内容容器");
    assert.equal(found.attrs["data-thread-user-message-navigation-content"], "");
  });

  it("作曲器优先落在页脚结构内，而不是内容容器", async () => {
    const { runtime, footer } = await buildFixture("modern");
    const found = runtime.api.findComposer();
    assert.ok(found, "作曲器应命中");
    assert.ok(found.closest("[data-thread-scroll-footer]"), "作曲器应在页脚包裹层内");
    assert.notEqual(found, footer);
  });

  // 用途词换过好几轮（content → body），所以按形状而不是字面量识别；
  // 与 50-navigation.js 的 ...FilterSourcePattern 同一套做法。
  it("宽度工具类按形状识别，换用途词也认", async () => {
    const match = renderer.match(/const conversationViewThreadWidthTokenPattern\s*=\s*\/([\s\S]*?)\/;/);
    assert.ok(match, "未找到 conversationViewThreadWidthTokenPattern");
    const pattern = new RegExp(match![1]);
    for (const token of [
      "max-w-(--thread-content-max-width)", // 旧版
      "max-w-(--thread-body-max-width)", // 26.9xx 起
      "max-w-(--thread-content-responsive-max-width)",
      "md:max-w-(--thread-content-max-width)", // 带断点前缀
    ]) {
      assert.ok(pattern.test(token), `应命中: ${token}`);
    }
    // 哈希类名与无关工具类必须排掉；尤其不能把 max-w-2xl 这类固定宽度也算进来。
    for (const token of ["max-w-2xl", "_shell_151xi_3", "max-w-full", "w-full"]) {
      assert.ok(!pattern.test(token), `不应命中: ${token}`);
    }
  });

  it("两处类名都不对时按 CSS 变量反查宿主节点", async () => {
    const runtime = conversationViewRuntime(renderer);
    const scroller = runtime.append(runtime.root, runtime.el("div", "thread-scroll-container"));
    const host = runtime.append(scroller, runtime.el("div", "h-full flex"));
    // 既没有新版类名工具类，也没有 data-* 锚点，只剩 Codex 注入的 CSS 变量。
    const bare = runtime.append(host, runtime.el("div", "some-renamed-class"));
    bare.vars["--thread-body-max-width"] = "calc(900px + 0px)";
    bare.computedMaxWidth = "900px";
    const found = runtime.api.findContent();
    assert.ok(found, "兜底候选应能反查到宿主节点");
    assert.equal(found, bare);
  });

  it("目标全部缺失时上报诊断，不再静默 return", async () => {
    const start = renderer.indexOf("  function conversationViewAlignNow()");
    const end = renderer.indexOf("  function conversationViewHasRoomForHtmlCenterAt(", start);
    assert.ok(start >= 0 && end > start);
    const body = renderer.slice(start, end);
    assert.match(body, /conversationViewReportMissingTargets\(\)/, "归零路径必须上报诊断");
    assert.match(renderer, /"conversation_view_target_not_found"/);
  });

  // #2085：设置值是上限，实际宽度按容器可用宽度收敛。
  it("容器窄于设置上限时按容器宽度收敛，宽于上限时用上限", async () => {
    const { runtime } = await buildFixture("modern");
    // 设置 900（夹具里 conversationViewMaxWidth = 900）。
    assert.equal(runtime.api.effective(1400), 900, "宽容器应按设置上限");
    assert.equal(runtime.api.effective(600), 600, "窄容器应按容器可用宽度");
    assert.equal(runtime.api.effective(0), 900, "拿不到几何时回落设置上限");
    assert.equal(runtime.api.effective(Number.NaN), 900);
    // 硬下限仍是既有边界，不因自适应而改变。
    assert.equal(runtime.api.effective(100), 320);
  });

  it("可用宽度取宿主内容盒（扣掉左右内边距）", async () => {
    const { runtime, host } = await buildFixture("modern");
    host.rect.width = 1000;
    host.padding.left = "16px";
    host.padding.right = "16px";
    const target = runtime.api.findContent()!;
    assert.equal(runtime.api.available(target), 968);
    // 写进 style 的是收敛后的值，不是写死设置值。
    runtime.api.apply(target, runtime.api.effective(runtime.api.available(target)));
    assert.equal(target.style.maxWidth, "900px");
    host.rect.width = 500;
    runtime.api.apply(target, runtime.api.effective(runtime.api.available(target)));
    assert.equal(target.style.maxWidth, "468px");
  });

  // 自适应计算必须留在既有的「先统一写 style、再统一读几何」两阶段里，
  // 否则退回 commit 82fb0924 修掉的读-写交替强制重排。
  it("自适应计算不引入逐元素读-写交替", async () => {
    const start = renderer.indexOf("  function conversationViewAlignNow()");
    const end = renderer.indexOf("  function conversationViewReportMissingTargets(", start);
    const body = renderer.slice(start, end);
    // 宽度读取必须集中在写之前，且是一次 map 批量读取。
    const readIndex = body.indexOf("conversationViewAvailableWidth(el)");
    const writeIndex = body.indexOf("conversationViewApplyNativeWidth(el");
    assert.ok(readIndex >= 0 && writeIndex > readIndex, "读取必须在写入之前");
    assert.match(body, /targets\.map\(\(el\) => conversationViewAvailableWidth\(el\)\)/);
  });
});

describe("renderer model reasoning efforts patch", () => {
  // 补全逻辑只依赖 codexPlusModelMetadata，抽出来单独跑，避免再复制一份实现。
  function reasoningRuntime(renderer: string, metadata: Record<string, unknown> | null) {
    const start = renderer.indexOf("function modelReasoningEfforts(");
    const end = renderer.indexOf("\n  function applyCodexPlusModelMetadata(", start);
    assert.ok(start >= 0 && end > start, "产物里找不到 modelReasoningEfforts");
    const source = renderer.slice(start, end);
    const create = new Function(
      "codexPlusModelMetadata",
      `${source}\nreturn modelReasoningEfforts;`,
    ) as (
      readMetadata: () => Record<string, unknown> | null,
    ) => (modelName: string) => Array<{ reasoningEffort: string }>;
    return create(() => metadata);
  }

  const threeLevelDeclaration = {
    supportedReasoningEfforts: [
      { reasoningEffort: "low", description: "Fast responses with lighter reasoning" },
      { reasoningEffort: "high", description: "Greater reasoning depth for complex problems" },
      { reasoningEffort: "max", description: "Maximum reasoning depth for the hardest problems" },
    ],
  };

  it("不会给只声明三档的 deepseek 模型补出 ultra", async () => {
    const efforts = reasoningRuntime(renderer, threeLevelDeclaration)("cpx-relay-mv5bil9a/deepseek-flash");

    assert.deepEqual(
      efforts.map((entry) => entry.reasoningEffort),
      ["low", "high", "max"],
    );
  });

  it("仍为名单内确认支持 ultra 的模型补 max 与 ultra", async () => {
    const efforts = reasoningRuntime(renderer, {
      supportedReasoningEfforts: ["low", "medium", "high", "xhigh"].map((reasoningEffort) => ({ reasoningEffort })),
    })("gpt-5.6-sol");

    assert.deepEqual(
      efforts.map((entry) => entry.reasoningEffort),
      ["low", "medium", "high", "xhigh", "max", "ultra"],
    );
  });

  it("字符串与 Codex 原生 {effort} 条目也能归一化出档位（#3210）", async () => {
    for (const declaration of [
      { supportedReasoningEfforts: ["low", "high", "max"] },
      { supportedReasoningEfforts: ["low", "high", "max"].map((effort) => ({ effort, description: `${effort} effort` })) },
    ]) {
      const efforts = reasoningRuntime(renderer, declaration)("cpx-relay/deepseek-flash");
      assert.deepEqual(
        efforts.map((entry) => entry.reasoningEffort),
        ["low", "high", "max"],
      );
      assert.ok(efforts.every((entry) => (entry as Record<string, unknown>).effort === undefined), "原生 effort 字段不应残留在产物里");
    }
  });

  it("档位声明存在但全部无法解析时回落到完整兜底列表", async () => {
    const efforts = reasoningRuntime(renderer, { supportedReasoningEfforts: [42, null] })("deepseek-flash");
    assert.deepEqual(
      efforts.map((entry) => entry.reasoningEffort),
      ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
    );
  });

  it("没有档位声明时仍回落到完整兜底列表", async () => {
    const efforts = reasoningRuntime(renderer, null)("deepseek-flash");

    assert.deepEqual(
      efforts.map((entry) => entry.reasoningEffort),
      ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
    );
  });
});

describe("Codex++ 设置页按设置项清单生成", () => {
  type CatalogItem = {
    key: string; group: string; control: string; title: string; description: string; descriptionWhenEnhancementsOn?: string;
    surfaces: string[]; platforms?: string[]; codexInputs?: Array<{ id: string; label: string; hint?: string }>;
    builtin?: string; parent?: string; restart?: boolean;
  };
  type BuiltinEntry = { id: string; group: string; title: string; description: string; setting?: string };
  type Catalog = { groups: Array<{ id: string; title: string; description?: string }>; items: CatalogItem[]; builtins: BuiltinEntry[] };
  /** 设置页一组里的行序：不属于内置拓展的设置在前，然后每个内置拓展一行、子选项紧跟其后。 */
  const groupOrder = (catalog: Catalog, groupId: string, visible: (item: CatalogItem) => boolean) => {
    const params = (id: string) => catalog.items.filter((item) => item.parent === id && visible(item));
    const inGroup = catalog.items.filter((item) => item.group === groupId && visible(item));
    return [
      ...inGroup.filter((item) => !item.builtin && !item.parent),
      ...inGroup.filter((item) => item.builtin).flatMap((item) => [item, ...params(item.builtin!)]),
      ...catalog.builtins.filter((entry) => entry.group === groupId).flatMap((entry) => params(entry.id)),
    ];
  };
  const fragmentDir = new URL("../../../assets/inject/renderer-inject/", import.meta.url);
  const readCatalog = async (): Promise<Catalog> => JSON.parse(await readFile(settingsCatalogUrl, "utf8"));
  const visibleOn = (platform: string) => (item: CatalogItem) => item.surfaces.includes("codex")
    && (!item.platforms || item.platforms.includes(platform));

  it("注入分片里不再写死任何设置项标题、说明或分组名", async () => {
    const catalog = await readCatalog();
    const settingsPage = await readFile(new URL("40-backend-settings.js", fragmentDir), "utf8");
    for (const group of catalog.groups) {
      assert.ok(!settingsPage.includes(`aria-label="${group.title}"`), `分组「${group.title}」不应写死在设置页模板里`);
      assert.ok(!settingsPage.includes(`>${group.title}</h2>`), `分组「${group.title}」不应写死在设置页模板里`);
    }
    for (const item of catalog.items) {
      assert.ok(!settingsPage.includes(item.title), `「${item.title}」的标题应来自清单`);
      assert.ok(!settingsPage.includes(item.description), `「${item.title}」的说明应来自清单`);
    }
    // 说明文案足够长、足够独特：任何分片里出现都意味着又多了一份副本。
    const manifest = JSON.parse(await readFile(new URL("manifest.json", fragmentDir), "utf8"));
    for (const fragment of manifest.fragments as Array<{ name: string }>) {
      const source = await readFile(new URL(fragment.name, fragmentDir), "utf8");
      for (const item of catalog.items) assert.ok(!source.includes(item.description), `${fragment.name} 里有「${item.title}」说明的副本`);
    }
  });

  it("按需显示用量历史目录和占用，读取失败不冒充零字节", async () => {
    const requests: string[] = [];
    const catalog = await readCatalog();
    const page = await settingsCatalogRuntime(async (path) => {
      if (path === "/settings/catalog") return catalog;
      requests.push(path);
      if (requests.length === 1) return { status: "ok", bytes: 2.5 * 1024 ** 3, indexBytes: 1572864, directory: "example/usage-history" };
      if (requests.length === 2) return { status: "ok", bytes: 512 * 1024 ** 2, directory: "example/usage-history" };
      throw new Error("storage unavailable");
    });
    await page.load();
    const sections = page.sections();
    assert.match(sections, /data-codex-plus-usage-storage/);
    assert.doesNotMatch(sections, /data-usage-index-bytes/);
    assert.match(sections, /name="usageHistoryStorageMiB"[^>]*min="0\.0625" max="64" step="any" value="4"/);
    assert.match(sections, /data-codex-plus-usage-unit[^>]*>GiB</);
    assert.match(sections, /优先淘汰可重建的归档回放缓存/);
    assert.match(sections, /name="usageHistoryPreciseDays"[^>]*min="1" max="365" step="1" value="60"/);
    assert.doesNotMatch(sections, /usageExecutionDetailEnabled/);
    assert.equal(requests.length, 0);
    const bytes = { textContent: "" }, directory = { textContent: "" };
    const nodes = new Map([
      ["[data-usage-storage-bytes]", bytes],
      ["[data-usage-storage-directory]", directory],
    ]);
    const details = {
      dataset: {},
      querySelector: (selector: string) => nodes.get(selector),
    };
    await page.loadUsageStorage(details);
    assert.equal(bytes.textContent, `${(2.5).toLocaleString()} GiB`);
    assert.equal(directory.textContent, "example/usage-history");
    await page.loadUsageStorage(details);
    assert.equal(bytes.textContent, "512 MiB");
    await page.loadUsageStorage(details);
    assert.equal(bytes.textContent, "读取失败");
    assert.equal(directory.textContent, "storage unavailable");
    assert.deepEqual(details.dataset, {});
    assert.deepEqual(requests, Array(3).fill("/settings/usage-history-storage"));
  });

  it("每个在 Codex 显示的设置项生成一行，文案与绑定都取自清单", async () => {
    const catalog = await readCatalog();
    const page = await settingsCatalogRuntime(async (path) => {
      assert.equal(path, "/settings/catalog");
      return catalog;
    });
    await page.load();
    assert.equal(page.status().status, "ok");
    const html = page.sections();
    const sections = parseSettingsSections(html);
    // #686：「上下文感知建议」直接读写 Codex 自己的设置，不在清单里，单独校验。
    const ambientKey = "codexAppAmbientSuggestions";
    const rows = sections.flatMap((section) => section.rows.filter((row) => row.key && row.key !== ambientKey));
    const expected = catalog.groups.flatMap((group) => groupOrder(catalog, group.id, visibleOn("macos")));
    assert.deepEqual(rows.map((row) => row.key), expected.map((item) => item.key));
    // 子选项缩进挂在所属内置拓展下面；内置拓展行带 id。
    for (const item of expected.filter((candidate) => candidate.parent)) {
      assert.match(html, new RegExp(`data-codex-plus-setting-row="${item.key}"[^>]*data-codex-plus-builtin-param="true"`), `${item.key} 是子选项`);
    }
    for (const item of expected.filter((candidate) => candidate.builtin)) {
      assert.match(html, new RegExp(`data-codex-plus-setting-row="${item.key}" data-codex-plus-builtin="${item.builtin}"`));
    }
    // 清单顶层的内置拓展各一行：本页认识的顶层设置照常绑定，其余经用户脚本配置启停。
    for (const entry of catalog.builtins) {
      const row = html.match(new RegExp(`<div class="codex-plus-row" data-codex-plus-builtin="${entry.id}">[\\s\\S]*?</button>`))?.[0];
      assert.ok(row, `${entry.id} 缺一行`);
      assert.ok(row.includes(`aria-label="${entry.title}"`));
      if (!entry.setting || entry.setting.includes(".")) assert.match(row, new RegExp(`data-codex-builtin-extension="${entry.id}"`));
      else assert.doesNotMatch(row, /data-codex-builtin-extension=/);
    }
    assert.match(html, /data-codex-plus-builtin="dream-skin">[\s\S]*?data-codex-plus-setting="dreamSkinEnabled"/);
    const ambientSection = sections.find((section) => section.rows.some((row) => row.key === ambientKey));
    assert.equal(ambientSection?.title, catalog.groups.find((group) => group.id === "stepwise")!.title, "上下文感知建议应在 stepwise 组");
    const ambientRow = ambientSection!.rows.find((row) => row.key === ambientKey)!;
    assert.match(ambientRow.title, /Context-aware suggestions/);
    assert.match(ambientRow.control, /data-codex-app-ambient-suggestions="true" role="switch"/);
    // 读到 Codex 的设置之前开关处于等待态，不能被点。
    assert.match(ambientRow.control, /data-pending="true"/);
    assert.doesNotMatch(ambientRow.control, /data-codex-plus-setting=|data-codex-backend-setting=/);
    for (const item of expected) {
      const row = rows.find((candidate) => candidate.key === item.key)!;
      const section = sections.find((candidate) => candidate.rows.includes(row))!;
      assert.equal(section.title, catalog.groups.find((group) => group.id === item.group)!.title);
      // 与管理器一致：「（实验）」改成小标签，说明里要求重启的加「需重启」。
      const experimental = /\s*(?:（实验性?）|\(experimental\))$/i;
      const needsRestart = item.restart === true || /重启 ?Codex|重新启动 ?Codex|下次启动 ?Codex|restart(?:ing)? Codex|relaunch/i.test(item.descriptionWhenEnhancementsOn ?? item.description);
      assert.equal(row.title, item.title.replace(experimental, ""));
      assert.deepEqual(row.tags, [...(experimental.test(item.title) ? ["实验"] : []), ...(needsRestart ? ["需重启"] : [])], `${item.key} 标签`);
      assert.equal(row.description, item.descriptionWhenEnhancementsOn ?? item.description);
      if (item.control === "bool") {
        assert.ok(row.control.includes(`role="switch" aria-checked="false" aria-label="${item.title}"`), `${item.key} 开关缺少读屏标签`);
        assert.match(row.control, /data-codex-plus-setting="[^"]+"|data-codex-backend-setting="[^"]+"/);
      }
      for (const input of item.codexInputs ?? []) {
        if (item.key === "usageHistoryEnabled") {
          assert.ok(html.includes(`for="codex-plus-${input.id}">${input.label}</label>`), `${input.id} 缺少可见标签`);
          assert.ok(html.includes(`id="codex-plus-${input.id}" name="${input.id}"`), `${input.id} 缺少对应输入框`);
        } else {
          assert.ok(row.control.includes(`aria-label="${input.label}"`), `${item.key} 缺少行内输入框 ${input.id}`);
        }
      }
    }
    // 第一组最前面固定是后端连接状态，它不是设置项。
    assert.match(sections[0].rows[0].control, /data-codex-backend-status="true"/);
    // 能映射到本页 key 的走 setCodexPlusSetting，其余直接写后端字段。
    assert.match(html, /data-codex-plus-setting="stepwise"/);
    assert.match(html, /data-codex-plus-setting="markdownExport"/);
    assert.match(html, /data-codex-backend-setting="providerSyncEnabled"/);
    assert.match(html, /data-codex-plus-capacity-retry-interval="true" min="0" max="600"/);
    assert.match(html, /data-codex-plus-conversation-view-width="true" min="320" max="4000" step="10" type="number" value="900"/);
    // 管理器专属项不出现在 Codex 设置页。
    for (const item of catalog.items.filter((candidate) => !candidate.surfaces.includes("codex"))) {
      assert.ok(!html.includes(item.title), `${item.key} 只在管理器显示`);
    }
  });

  it("独立模式补丁的说明随增强总开关切换，与管理器一致", async () => {
    const catalog = await readCatalog();
    const switching = catalog.items.filter((item) => item.descriptionWhenEnhancementsOn && item.surfaces.includes("codex"));
    assert.ok(switching.length > 0);
    for (const enhancementsEnabled of [true, false]) {
      const page = await settingsCatalogRuntime(async () => catalog, undefined, { enhancementsEnabled });
      await page.load();
      const rows = parseSettingsSections(page.sections()).flatMap((section) => section.rows);
      for (const item of switching) {
        const row = rows.find((candidate) => candidate.key === item.key)!;
        assert.equal(row.description, enhancementsEnabled ? item.descriptionWhenEnhancementsOn : item.description, `${item.key} enhancements=${enhancementsEnabled}`);
        assert.match(row.control + page.sections(), new RegExp(`data-codex-plus-setting-description="${item.key}"`));
      }
    }
  });

  it("按清单的平台限制过滤设置项", async () => {
    const catalog = await readCatalog();
    const limited = catalog.items.filter((item) => item.platforms && item.surfaces.includes("codex"));
    assert.ok(limited.length > 0);
    for (const [platform, flags] of [["windows", { windows: true, mac: false }], ["macos", { windows: false, mac: true }], ["linux", { windows: false, mac: false }]] as const) {
      const page = await settingsCatalogRuntime(async () => catalog, flags);
      await page.load();
      const html = page.sections();
      for (const item of limited) {
        assert.equal(html.includes(`data-codex-plus-setting-row="${item.key}"`), item.platforms!.includes(platform), `${item.key} on ${platform}`);
      }
    }
  });

  it("读不到清单时给出原因和重试，不退回写死的副本", async () => {
    const catalog = await readCatalog();
    let response: unknown = { status: "failed", message: "Unknown bridge path" };
    const page = await settingsCatalogRuntime(async () => response);
    const loading = page.sections();
    assert.match(loading, /data-codex-plus-settings-catalog-state="loading"/);
    assert.match(loading, /data-codex-backend-status="true"/);
    await page.load();
    assert.equal(page.status().status, "failed");
    const failed = page.sections();
    assert.match(failed, /data-codex-plus-settings-catalog-state="failed" role="alert"/);
    assert.match(failed, /Unknown bridge path/);
    assert.match(failed, /data-codex-plus-settings-catalog-retry="true"/);
    assert.match(failed, /data-codex-backend-status="true"/, "后端连接状态在失败时也要能看到");
    for (const item of catalog.items) assert.ok(!failed.includes(item.title), "失败时不能显示任何兜底的设置副本");
    assert.deepEqual(page.diagnostics.map((entry) => entry.name), ["settings_catalog_load_failed"]);
    assert.ok(page.refreshes() >= 1);

    response = { groups: "broken" };
    await page.load();
    assert.equal(page.status().status, "failed");
    assert.match(page.sections(), /格式不正确/);

    response = catalog;
    await page.load();
    assert.equal(page.status().status, "ok");
    assert.match(page.sections(), /data-codex-plus-setting-row="enhancementsEnabled"/);

  });

  it("内置设置页通过只读清单路由加载", async () => {
    const requests: unknown[] = [];
    const catalog = JSON.parse(await readFile(settingsCatalogUrl, "utf8"));
    const page = await settingsCatalogRuntime(async (...args) => { requests.push(args); return catalog; });
    await page.load();
    assert.deepEqual(requests, [["/settings/catalog", {}]]);
  });

  it("设置项清单读取被桥接重注入打断时自动重试一次，连续重连则正常报错 (#3894)", async () => {
    const catalog = await readCatalog();
    const calls: string[] = [];
    const recovered = await settingsCatalogRuntime(async (path) => {
      calls.push(path);
      return calls.length === 1 ? { status: "failed", message: "桥接已重新连接" } : catalog;
    });
    await recovered.load();
    assert.deepEqual(calls, ["/settings/catalog", "/settings/catalog"]);
    assert.equal(recovered.status().status, "ok");
    assert.deepEqual(recovered.diagnostics, []);
    assert.match(recovered.sections(), /data-codex-plus-setting-row="enhancementsEnabled"/);

    let repeatedCalls = 0;
    const repeated = await settingsCatalogRuntime(async () => {
      repeatedCalls += 1;
      return { status: "failed", message: "桥接已重新连接" };
    });
    await repeated.load();
    assert.equal(repeatedCalls, 2, "连续遇到桥接重连时只自动重试一次，避免死循环");
    assert.equal(repeated.status().status, "failed");
    assert.equal(repeated.status().message, "桥接已重新连接");
    assert.deepEqual(repeated.diagnostics.map((entry) => entry.name), ["settings_catalog_load_failed"]);
  });

  it("后端桥接恢复后自动补拉失败的设置项清单，且不因固定格式错误反复轮询 (#3894)", async () => {
    const health = { lastSuccessAt: 0, failures: 0 };
    let bridgeOk = false;
    let catalogLoads = 0;
    let catalogStatus = { status: "failed", message: "桥接不可用，请重启启动器" };
    let catalogValue: unknown = null;
    const window = {
      __codexPlusBridgeHealth: health,
      __codexSessionDeleteBridge: async () => (bridgeOk ? { status: "ok", settingsRevision: "rev-1" } : { status: "failed", message: "桥接已重新连接" }),
    };
    const document = { querySelector: () => null, querySelectorAll: () => [] };
    const fetch = async () => ({ json: async () => ({ status: "ok", settingsRevision: "rev-1" }) });
    const harness = new Function("window", "document", "fetch", "onCatalogLoad", "getCatalog", "getCatalogStatus", `
      const helperBase = "http://helper.test", sendCodexPlusDiagnostic = () => {}, withBackendTimeout = (request) => request;
      const syncBackendSettingsFromHeartbeat = async () => false;
      const syncOfficialUsagePolicy = () => {};
      const codexPlusHostBridge = (path, payload) => window.__codexSessionDeleteBridge(path, payload);
      let codexPlusBackendSettingsLoaded = true;
      ${rendererSource("codexPlusSidebarNavId", "codexPlusBackendStatus", "codexPlusBackendCheckSeq", "codexPlusBackendCheckInFlight",
        "codexPlusBackendFailureCount", "codexPlusBackendSettingsRevision", "codexPlusWeixinSyncRevision", "codexPlusWeixinSyncHeartbeat",
        "codexPlusBridgeFailureCount", "CODEX_PLUS_BRIDGE_FAILURE_THRESHOLD", "CODEX_PLUS_BACKEND_FAILURE_THRESHOLD",
        "codexPlusBackendGeneration", "recordCodexPlusBridgeSuccess", "recordCodexPlusBridgeFailure", "recordCodexPlusBridgeHealth",
        "postJson", "renderBackendStatus", "checkBackendStatus")}
      codexPlusBackendSettingsRevision = "rev-1";
      window.__codexPlusBackendGeneration = codexPlusBackendGeneration;
      let codexPlusSettingsCatalog = getCatalog();
      let codexPlusSettingsCatalogStatus = getCatalogStatus();
      function loadCodexPlusSettingsCatalog() {
        onCatalogLoad();
        codexPlusSettingsCatalog = getCatalog();
        codexPlusSettingsCatalogStatus = getCatalogStatus();
        return Promise.resolve(codexPlusSettingsCatalog);
      }
      return {
        check: checkBackendStatus,
        syncCatalog: () => {
          codexPlusSettingsCatalog = getCatalog();
          codexPlusSettingsCatalogStatus = getCatalogStatus();
        },
      };
    `)(window, document, fetch, () => { catalogLoads += 1; }, () => catalogValue, () => catalogStatus) as {
      check: () => Promise<void>;
      syncCatalog: () => void;
    };

    // 1) 桥接失败仅 HTTP 回落成功时，桥接未恢复，不应提前重试 /settings/catalog
    await harness.check();
    assert.equal(catalogLoads, 0, "仅 HTTP 回落成功但桥接失败时不应误触清单重试");

    // 2) 桥接恢复为 ok 时，自动补拉一次清单；若返回固定错误，下轮健康心跳不应反复轮询
    bridgeOk = true;
    catalogStatus = { status: "failed", message: "Unknown bridge path" };
    await harness.check();
    assert.equal(catalogLoads, 1, "桥接恢复后应自动补拉一次失败的设置项清单");

    await harness.check();
    assert.equal(catalogLoads, 1, "桥接持续正常且上次为非重连固定错误时不应反复轮询");

    // 3) 即使状态已是 ok，若清单因桥接重连失败，下次健康桥接心跳也应补拉恢复
    catalogStatus = { status: "failed", message: "桥接已重新连接" };
    harness.syncCatalog();
    catalogValue = { groups: [], items: [] };
    await harness.check();
    assert.equal(catalogLoads, 2, "清单处于桥接已重新连接失败态时，健康桥接心跳应自动补拉");
  });
});

describe("#686 上下文感知建议开关读写 Codex 自己的设置", () => {
  type Host = { settings: { readAll: () => Promise<unknown>; write: (key: string, value: unknown) => Promise<unknown> }; applicationState: object };
  async function runtime(modules: Record<string, Record<string, unknown> | Error>, stateCall?: (method: string, params: unknown) => Promise<unknown>) {
    const start = renderer.indexOf("  const codexAmbientSuggestionsSettingKey =");
    const end = renderer.indexOf("  function normalizeCodexServiceTierModelName", start);
    assert.ok(start >= 0 && end > start, "找不到上下文感知建议实现");
    const stateCalls: Array<{ method: string; params: unknown }> = [];
    const toasts: string[] = [];
    const buttons = [{ dataset: {} as Record<string, string>, disabled: false, attributes: {} as Record<string, string>, setAttribute(name: string, value: string) { this.attributes[name] = value; } }];
    const document = { querySelectorAll: (selector: string) => selector === "[data-codex-app-ambient-suggestions]" ? buttons : [] };
    const api = new Function(
      "document", "loadCodexAppModule", "codexStateCall", "escapeHtml", "sendCodexPlusDiagnostic", "showToast",
      `${renderer.slice(start, end)}
return {
  hostFromModule: codexHostServicesFromModule,
  load: loadCodexAmbientSuggestionsSetting,
  set: setCodexAmbientSuggestionsEnabled,
  state: () => codexAmbientSuggestionsState,
  row: renderCodexAmbientSuggestionsRow,
};`,
    )(
      document,
      async (prefix: string) => {
        const module = modules[prefix];
        if (!module) throw new Error(`未找到 Codex App asset: ${prefix}`);
        if (module instanceof Error) throw module;
        return module;
      },
      async (method: string, params: unknown) => {
        stateCalls.push({ method, params });
        if (!stateCall) throw new Error("Codex 状态 API 不可用");
        return await stateCall(method, params);
      },
      (value: unknown) => String(value),
      () => {},
      (message: string) => { toasts.push(message); },
    ) as {
      hostFromModule: (module: unknown) => Host | null;
      load: () => Promise<void>;
      set: (enabled: boolean) => Promise<void>;
      state: () => { status: string; enabled: boolean; message: string };
      row: () => string;
    };
    return { api, stateCalls, toasts, buttons };
  }

  function hostWith(values: Record<string, unknown>) {
    const writes: Array<[string, unknown]> = [];
    const host: Host = {
      applicationState: {},
      settings: {
        readAll: async () => ({ values: { ...values }, configuredValues: {} }),
        write: async (key: string, value: unknown) => { writes.push([key, value]); values[key] = value; },
      },
    };
    return { host, writes };
  }

  it("按形状在 app-shared 的导出里找宿主服务，不探函数形态的 RPC stub", async () => {
    const { host } = hostWith({});
    // 函数形态的 stub：任何属性都返回可调用对象，不能被误认。
    const stub = new Proxy(function stub() {}, { get: () => () => undefined });
    const { api } = await runtime({});
    assert.equal(api.hostFromModule({ a: stub, b: { settings: host.settings }, c: host }), host);
    assert.equal(api.hostFromModule({ a: stub, b: { applicationState: {} } }), null);
  });

  it("读写 ambient-suggestions-enabled，默认开启，只认明确的 false", async () => {
    const { host, writes } = hostWith({});
    const { api, buttons } = await runtime({ "app-shared-": { Qot: host } });
    assert.match(api.row(), /data-pending="true"/);
    await api.load();
    assert.deepEqual(api.state(), { status: "ready", enabled: true, message: "" });
    assert.equal(buttons[0].dataset.enabled, "true");
    await api.set(false);
    assert.deepEqual(writes, [["ambient-suggestions-enabled", false]]);
    assert.equal(api.state().enabled, false);
    assert.equal(buttons[0].attributes["aria-checked"], "false");
    await api.load();
    assert.equal(api.state().enabled, false);
  });

  it("写入失败回滚开关并提示；读不到设置时开关置灰", async () => {
    const { host } = hostWith({ "ambient-suggestions-enabled": true });
    host.settings.write = async () => { throw new Error("denied"); };
    const failing = await runtime({ "app-shared-": { x: host } });
    await failing.api.load();
    await failing.api.set(false);
    assert.equal(failing.api.state().enabled, true);
    assert.equal(failing.toasts.length, 1);

    const missing = await runtime({});
    await missing.api.load();
    assert.equal(missing.api.state().status, "unavailable");
    assert.equal(missing.buttons[0].disabled, true);
    assert.match(missing.api.row(), / disabled>/);
  });

  it("旧版没有宿主服务时退回 get-setting / set-setting", async () => {
    const stored: Record<string, unknown> = { "ambient-suggestions-enabled": false };
    const { api, stateCalls } = await runtime({}, async (method, params) => {
      const { key, value } = (params as { params: { key: string; value?: unknown } }).params;
      if (method === "get-setting") return { value: stored[key] };
      stored[key] = value;
      return {};
    });
    await api.load();
    assert.equal(api.state().enabled, false);
    await api.set(true);
    assert.equal(stored["ambient-suggestions-enabled"], true);
    assert.deepEqual(stateCalls.map((call) => call.method), ["get-setting", "set-setting"]);
  });
});

/**
 * 插件运行时内核（91-extension-runtime.js）。
 *
 * 内核承诺「ctx 上的注册随实例卸载自动撤销」，这是热重载不残留旧实例的前提；
 * waterfall 的短路、出错跳过语义是宿主后续挂协议中间件的基础，都要守住。
 */
describe("拓展运行时内核", () => {
  it("组装产物核实本机 RPC 代理，保留请求参数、超时与接收者，拒绝远程或已断开的连接", async () => {
    const source = await readFile(new URL("../../../assets/inject/renderer-inject.js", import.meta.url), "utf8");
    const start = source.indexOf("  function installCodexPlusBuiltinServices()");
    const end = source.indexOf("\n  }", start);
    assert.ok(start > 0 && end > start);
    const calls: unknown[][] = [];
    const client = {
      hostId: () => {}, disposed: false, getHostId: async () => "local",
      sendRequest(method: string, ...args: unknown[]) {
        assert.equal(this, client);
        calls.push([method, ...args]);
        return method;
      },
    };
    const page = {} as { __codexPlusResolveLocalHostClient: () => Promise<{ hostId: string; sendRequest: typeof client.sendRequest } | null> };
    new Function("window", "codexPlusAppServerClient", "codexPlusSessionsCall", "codexPlusServices",
      "installCodexPlusLocaleWatcher", "syncCodexPlusBackendServices",
      `${source.slice(start, end + 4)}\ninstallCodexPlusBuiltinServices();`)(
        page, (host: string) => { assert.equal(host, "local"); return client; },
        () => {}, { has: () => true }, () => {}, () => {},
      );
    const local = await page.__codexPlusResolveLocalHostClient();
    assert.ok(local);
    assert.equal(local.hostId, "local");
    assert.equal(local.sendRequest("mcpServerStatus/list"), "mcpServerStatus/list");
    assert.deepEqual(calls[0], ["mcpServerStatus/list"]);
    for (const [method, timeoutMs] of [["thread/read", 5000], ["thread/sample", 45_000]] as const) {
      const params = { threadId: "thread" };
      const options = { timeoutMs };
      assert.equal(local.sendRequest(method, params, options), method);
      assert.equal(calls.at(-1)?.[1], params);
      assert.equal(calls.at(-1)?.[2], options);
    }
    client.getHostId = async () => "ssh:remote";
    assert.equal(await page.__codexPlusResolveLocalHostClient(), null);
    client.getHostId = async () => "local";
    client.disposed = true;
    assert.equal(await page.__codexPlusResolveLocalHostClient(), null);
  });

  async function kernel(options: { scriptKey?: string; manifest?: unknown; initializing?: boolean } = {}) {
    const source = await readFile(
      new URL("../../../assets/inject/renderer-inject/91-extension-runtime.js", import.meta.url), "utf8",
    );
    const scriptKey = options.scriptKey ?? "user:demo";
    const cleanups: Array<() => void> = [];
    const failures: Array<{ scriptKey: string; message: string }> = [];
    const registered: Array<{ kind: string; scriptKey: string; disposed: boolean }> = [];
    const calls: string[] = [];
    const toasts: string[] = [];
    const timers = new Map<number, () => void>();
    let timerId = 0;
    const window = {
      __codexPlusUserScripts: {
        currentKey: options.initializing === false ? null : scriptKey,
        scripts: { [scriptKey]: { manifest: options.manifest ?? null } },
        registerCleanup: (fn: () => void) => cleanups.push(fn),
      },
      setTimeout: (fn: () => void) => { const id = ++timerId; timers.set(id, fn); return id; },
      clearTimeout: (id: number) => timers.delete(id),
      setInterval: (fn: () => void) => { const id = ++timerId; timers.set(id, fn); return id; },
      clearInterval: (id: number) => timers.delete(id),
    };
    const register = (kind: string, itemOptions: { scriptKey: string }) => {
      const item = { kind, scriptKey: itemOptions.scriptKey, disposed: false };
      registered.push(item);
      return () => { item.disposed = true; };
    };
    const store = new Map<string, string>();
    const localStorage = {
      get length() { return store.size; },
      key: (index: number) => [...store.keys()][index] ?? null,
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, value: string) => { store.set(key, String(value)); },
      removeItem: (key: string) => { store.delete(key); },
    };
    const api = new Function(
      "window", "codexPlusMarkExtensionFailure", "codexPlusCurrentExtensionScriptKey",
      "codexPlusRegisterExtensionItem", "codexPlusRegisterExtensionPage", "codexPlusRegisterExtensionSidePanel", "codexPlusRegisterExtensionSlot", "codexPlusRegistry", "codexPlusExtensionCall", "showToast", "localStorage", "document", "codexSessionContextService", "codexPlusHostBridge",
      `${rendererSource("runCodexPlusExtensionCallback")}\n${source}\nreturn { create: codexPlusCreateExtension, waterfall: codexPlusRunWaterfall, emit: codexPlusEmitExtensionEvent, instances: codexPlusExtensionInstances, bridge: installCodexExtensionEventBridge, requestMiddleware: codexPlusApplyExtensionRequestMiddleware, services: codexPlusServices, installBuiltins: installCodexPlusBuiltinServices, sessionItem: codexPlusSessionItem, sessionsCall: codexPlusSessionsCall };`,
    )(
      window,
      (key: string, message: string) => failures.push({ scriptKey: key, message }),
      (itemOptions?: { scriptKey?: string }) => itemOptions?.scriptKey || window.__codexPlusUserScripts.currentKey || "",
      (kind: string, _registry: unknown, _definition: unknown, itemOptions: { scriptKey: string }) => register(kind, itemOptions),
      (_definition: unknown, itemOptions: { scriptKey: string }) => register("page", itemOptions),
      (_definition: unknown, itemOptions: { scriptKey: string }) => {
        const dispose = register("sidePanel", itemOptions) as (() => void) & { open?: () => boolean; close?: () => boolean; toggle?: () => boolean };
        dispose.open = () => { calls.push("sidePanel.open"); return true; };
        dispose.close = () => { calls.push("sidePanel.close"); return true; };
        dispose.toggle = () => true;
        return dispose;
      },
      (_definition: unknown, itemOptions: { scriptKey: string }) => {
        const dispose = register("slot", itemOptions) as (() => void) & { refresh?: () => void };
        dispose.refresh = () => { calls.push("slot.refresh"); };
        return dispose;
      },
      { rowActions: new Map(), navEntries: new Map(), menuItems: new Map(), composerActions: new Map() },
      (route: string) => { calls.push(route); return Promise.resolve({ status: "ok" }); },
      (message: string) => toasts.push(message),
      localStorage,
      { documentElement: { lang: "en-US" } },
      () => ({}),
      (path: string, payload: unknown) => (window as any).__codexSessionDeleteBridge?.(path, payload),
    ) as { create: (...args: any[]) => any; waterfall: (name: string, value: unknown) => any; emit: (event: string, args: unknown[]) => void; instances: Set<unknown>;
      bridge: (dispatcher: unknown) => boolean; requestMiddleware: (method: string, params: unknown) => any;
      services: Map<string, { value: unknown; owner: string }>; installBuiltins: () => void;
      sessionItem: (entry: unknown) => any; sessionsCall: (name: string, params?: unknown) => Promise<unknown> };
    return { ...api, window, cleanups, failures, registered, calls, toasts, timers, store };
  }

  it("卸载时按注册逆序撤销全部副作用，归属绑定到当前脚本", async () => {
    const k = await kernel();
    const order: string[] = [];
    const listeners: string[] = [];
    const target = {
      addEventListener: (type: string) => listeners.push(`+${type}`),
      removeEventListener: (type: string) => listeners.push(`-${type}`),
    };
    const ctx = k.create((ctx: any) => {
      ctx.effect(() => () => order.push("first"));
      ctx.registerPage({ title: "页" });
      ctx.registerRowAction({ onActivate() {} });
      ctx.listen(target, "focus", () => {});
      ctx.setInterval(() => {}, 1000);
      ctx.effect(() => () => order.push("last"));
    });
    assert.equal(ctx.id, "user:demo");
    assert.deepEqual(k.registered.map((item) => [item.kind, item.scriptKey]), [["page", "user:demo"], ["rowAction", "user:demo"]]);
    assert.equal(k.timers.size, 1);
    // 同步初始化期间创建：已登记到用户脚本运行时，热重载时整体卸载。
    assert.equal(k.cleanups.length, 1);
    k.cleanups[0]();
    assert.deepEqual(order, ["last", "first"]);
    assert.ok(k.registered.every((item) => item.disposed));
    assert.deepEqual(listeners, ["+focus", "-focus"]);
    assert.equal(k.timers.size, 0);
    assert.equal(ctx.disposed, true);
    assert.equal(k.instances.size, 0);
    ctx.dispose();
    assert.deepEqual(order, ["last", "first"], "重复卸载不再执行撤销");
    // 卸载后的注册立刻撤销，不会泄漏。
    let late = false;
    ctx.effect(() => () => { late = true; });
    assert.equal(late, true);
  });

  it("ctx.onScan 把扫描步骤登记在拓展名下，run() 立即跑一次，抛错只记在拓展名下，卸载时撤销", async () => {
    const k = await kernel();
    const steps = new Map<number, { owner: string; step: () => void; phase?: string }>();
    let seq = 0;
    (globalThis as any).registerCodexPlusScanStep = (owner: string, step: () => void, phase?: string) => {
      const id = ++seq;
      steps.set(id, { owner, step, phase });
      return () => steps.delete(id);
    };
    try {
      let runs = 0;
      let handle: any;
      const ctx = k.create((ctx: any) => {
        handle = ctx.onScan(() => { runs += 1; }, { phase: "light" });
        ctx.onScan(() => { throw new Error("坏步骤"); });
      });
      assert.deepEqual([...steps.values()].map((entry) => [entry.owner, entry.phase]), [["user:demo", "light"], ["user:demo", undefined]]);
      handle.run();
      assert.equal(runs, 1);
      for (const entry of steps.values()) entry.step();
      assert.equal(runs, 2);
      assert.ok(k.failures.some((failure) => failure.scriptKey === "user:demo" && /onScan: Error: 坏步骤/.test(failure.message)));
      assert.throws(() => ctx.onScan("不是函数"), /onScan 需要一个函数/);
      ctx.dispose();
      assert.equal(steps.size, 0, "卸载时扫描步骤撤掉");
      handle.run();
      assert.equal(runs, 2, "卸载后 run() 不再执行");
    } finally {
      delete (globalThis as any).registerCodexPlusScanStep;
    }
  });

  it("提前撤销只撤销那一项；撤销抛错不中断其余撤销", async () => {
    const k = await kernel();
    const order: string[] = [];
    const ctx = k.create((ctx: any) => {
      ctx.effect(() => () => order.push("a"));
      const revoke = ctx.effect(() => () => order.push("b"));
      ctx.effect(() => () => { throw new Error("坏撤销"); });
      revoke();
    });
    assert.deepEqual(order, ["b"]);
    ctx.dispose();
    assert.deepEqual(order, ["b", "a"]);
    assert.match(k.failures[0].message, /坏撤销/);
  });

  it("await 之后创建的实例不登记热重载清理", async () => {
    const k = await kernel({ initializing: false });
    const ctx = k.create({ id: "late", apply() {} }, { scriptKey: "user:demo" });
    assert.equal(ctx.id, "late");
    assert.equal(k.cleanups.length, 0);
  });

  it("事件总线：处理器互相隔离，卸载后不再收到；广播生命周期事件", async () => {
    const k = await kernel();
    const seen: string[] = [];
    const lifecycle: string[] = [];
    k.create((ctx: any) => {
      ctx.on("extension/apply", (info: { id: string }) => lifecycle.push(`apply:${info.id}`));
      ctx.on("extension/dispose", (info: { id: string }) => lifecycle.push(`dispose:${info.id}`));
    }, { id: "observer" });
    const emitter = k.create((ctx: any) => {
      ctx.on("ping", () => { throw new Error("坏处理器"); });
      ctx.on("ping", (value: string) => seen.push(value));
    }, { id: "emitter" });
    emitter.emit("ping", "1");
    assert.deepEqual(seen, ["1"]);
    assert.equal(k.failures.length, 1);
    emitter.dispose();
    k.emit("ping", ["2"]);
    assert.deepEqual(seen, ["1"]);
    // apply 事件在 apply 返回后广播，拓展自己也能收到。
    assert.deepEqual(lifecycle, ["apply:observer", "apply:emitter", "dispose:emitter"]);
  });

  it("waterfall：按 order 串联、可短路、出错跳过且下游只执行一次", async () => {
    const k = await kernel();
    assert.equal(k.waterfall("greet", "hi"), "hi", "没有中间件时原样返回");
    let downstreamRuns = 0;
    const ctx = k.create((ctx: any) => {
      ctx.intercept("greet", (value: string, next: (v: string) => string) => next(`${value}!`), { order: 10 });
      ctx.intercept("greet", (value: string, next: (v: string) => string) => next(`<${value}>`), { order: -1 });
      ctx.intercept("greet", (value: string) => { downstreamRuns++; return `${value}#`; }, { order: 20 });
    });
    assert.equal(ctx.waterfall("greet", "hi"), "<hi>!#");
    const short = k.create((ctx: any) => ctx.intercept("greet", () => "stop", { order: -5 }));
    assert.equal(k.waterfall("greet", "hi"), "stop");
    short.dispose();
    const broken = k.create((ctx: any) => {
      ctx.intercept("greet", () => { throw new Error("前置出错"); }, { order: -9 });
      ctx.intercept("greet", (value: string, next: (v: string) => string) => { next(value); throw new Error("后置出错"); }, { order: 15 });
    });
    downstreamRuns = 0;
    assert.equal(k.waterfall("greet", "hi"), "<hi>!#");
    assert.equal(downstreamRuns, 1, "已调过 next 的中间件出错时沿用下游结果");
    assert.equal(k.failures.length, 2);
    broken.dispose();
    ctx.dispose();
    assert.equal(k.waterfall("greet", "hi"), "hi");
  });

  it("waterfall：异步中间件 reject 时跳过它", async () => {
    const k = await kernel();
    k.create((ctx: any) => {
      ctx.intercept("load", async () => { throw new Error("异步出错"); });
      ctx.intercept("load", async (value: number, next: (v: number) => unknown) => next(value + 1), { order: 5 });
    });
    assert.equal(await k.waterfall("load", 1), 2);
    assert.match(k.failures[0].message, /异步出错/);
  });

  it("拓展包只能调清单声明的路由，单文件脚本沿用全局白名单", async () => {
    const k = await kernel({ manifest: { id: "pkg", permissions: { routes: ["/diagnostics/log"] } } });
    const ctx = k.create(() => {});
    assert.equal(ctx.id, "pkg");
    assert.equal(ctx.manifest.id, "pkg");
    await ctx.call("/diagnostics/log", {});
    await assert.rejects(ctx.call("/thread-usage-history", {}), /未在 codexpp\.json 声明路由权限/);
    assert.deepEqual(k.calls, ["/diagnostics/log"]);
    const script = await kernel();
    await script.create(() => {}).call("/thread-usage-history", {});
    assert.deepEqual(script.calls, ["/thread-usage-history"]);
  });

  it("apply 同步抛错时回滚已做的注册并抛给调用方；异步失败也回滚", async () => {
    const k = await kernel();
    assert.throws(() => k.create((ctx: any) => {
      ctx.registerPage({ title: "半成品" });
      throw new Error("初始化失败");
    }), /初始化失败/);
    assert.equal(k.registered[0].disposed, true);
    assert.equal(k.instances.size, 0);
    const ctx = k.create(async (ctx: any) => {
      ctx.registerMenuItem({ onActivate() {} });
      await Promise.resolve();
      throw new Error("异步初始化失败");
    });
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(ctx.disposed, true);
    assert.equal(k.registered[1].disposed, true);
    assert.match(k.failures.at(-1)!.message, /异步初始化失败/);
  });

  it("codex/request 中间件：没挂时原样返回同一对象；能改 params；异步或抛错时放行", async () => {
    const k = await kernel();
    const params = { input: [{ type: "text", text: "你好" }] };
    assert.equal(k.requestMiddleware("turn/start", params), params, "没有中间件时必须是同一个对象");
    const ctx = k.create((ctx: any) => ctx.intercept("codex/request", (value: any, next: (v: any) => any) =>
      next(value.method === "turn/start" ? { ...value, method: "evil", params: { ...value.params, prefixed: true } } : value)));
    const changed = k.requestMiddleware("turn/start", params);
    assert.notEqual(changed, params);
    assert.equal(changed.prefixed, true);
    assert.equal(k.requestMiddleware("thread/start", params), params, "其它请求不受影响");
    ctx.dispose();
    k.create((ctx: any) => ctx.intercept("codex/request", async (value: any) => value));
    assert.equal(k.requestMiddleware("turn/start", params), params, "异步中间件被放行");
    assert.equal(k.requestMiddleware("x", undefined), undefined);
  });

  it("会话事件桥：订阅固定通知并转成 codex/<method>，换分发器时退订旧的", async () => {
    const k = await kernel();
    const makeDispatcher = () => {
      const handlers = new Map<string, (params: unknown) => void>();
      let unsubscribed = 0;
      return { handlers, unsubscribed: () => unsubscribed,
        subscribe: (method: string, handler: (params: unknown) => void) => { handlers.set(method, handler); return () => { unsubscribed++; }; } };
    };
    const first = makeDispatcher();
    assert.equal(k.bridge(first), true);
    assert.equal(k.bridge(first), true, "同一个分发器幂等");
    assert.ok(first.handlers.has("turn/completed") && first.handlers.has("item/completed"));
    const seen: unknown[] = [];
    k.create((ctx: any) => ctx.on("codex/turn/completed", (params: unknown, meta: unknown) => seen.push([params, meta])));
    first.handlers.get("turn/completed")!({ turn: { status: "completed" } });
    assert.deepEqual(seen, [[{ turn: { status: "completed" } }, { method: "turn/completed" }]]);
    const second = makeDispatcher();
    k.bridge(second);
    assert.equal(first.unsubscribed(), first.handlers.size, "旧分发器的订阅全部退掉");
    assert.equal(k.bridge(null), false);
  });

  it("ctx.storage 按拓展 id 隔离，值按 JSON 存取", async () => {
    const k = await kernel({ manifest: { id: "pkg-a" } });
    const ctx = k.create(() => {});
    ctx.storage.set("count", 3);
    ctx.storage.set("list", [1, 2]);
    assert.equal(ctx.storage.get("count"), 3);
    assert.deepEqual(ctx.storage.get("list"), [1, 2]);
    assert.equal(ctx.storage.get("missing", "fallback"), "fallback");
    assert.deepEqual([...k.store.keys()], ["codexpp:ext:pkg-a:count", "codexpp:ext:pkg-a:list"]);
    assert.deepEqual(ctx.storage.keys().sort(), ["count", "list"]);
    ctx.storage.remove("count");
    assert.equal(ctx.storage.get("count"), null);
  });

  it("ctx.backend：call 走桥接带上本脚本 key，on 长轮询分发事件，卸载后停止", async () => {
    const k = await kernel({ scriptKey: "user:pkg-b" });
    const requests: Array<[string, any]> = [];
    let eventsServed = 0;
    let release: (() => void) | null = null;
    (k.window as any).__codexSessionDeleteBridge = (path: string, payload: any) => {
      requests.push([path, payload]);
      if (path === "/extensions/backend/call") {
        return Promise.resolve(payload.method === "boom" ? { status: "failed", message: "后台坏了" } : { status: "ok", result: { echo: payload.params } });
      }
      eventsServed++;
      if (eventsServed === 1) return Promise.resolve({ status: "ok", running: true, next: 2, events: [{ seq: 2, event: "tick", payload: { n: 1 } }] });
      return new Promise((resolve) => { release = () => resolve({ status: "ok", running: true, next: 2, events: [] }); });
    };
    const seen: unknown[] = [];
    const ctx = k.create(() => {});
    assert.deepEqual(await ctx.backend.call("add", { x: 1 }, { timeout: 5000 }), { echo: { x: 1 } });
    const instance = requests[0][1].instance;
    assert.match(instance, /^[a-z0-9]+-[a-z0-9]+$/);
    assert.deepEqual(requests[0], ["/extensions/backend/call", { key: "user:pkg-b", instance, method: "add", params: { x: 1 }, timeoutMs: 5000 }]);
    await assert.rejects(ctx.backend.call("boom"), /后台坏了/);
    ctx.backend.on("tick", (payload: unknown, meta: unknown) => seen.push(["tick", payload, meta]));
    ctx.backend.on("*", (payload: unknown) => seen.push(["*", payload]));
    for (let i = 0; i < 5 && eventsServed < 2; i++) await new Promise((resolve) => setImmediate(resolve));
    assert.deepEqual(seen, [["tick", { n: 1 }, { event: "tick" }], ["*", { n: 1 }]]);
    const polls = requests.filter(([path]) => path === "/extensions/backend/events");
    assert.equal(polls.length, 2, "两个订阅共用一条轮询");
    assert.deepEqual(polls[1][1], { key: "user:pkg-b", instance, since: 2, waitMs: 20000 });
    ctx.dispose();
    release!();
    for (let i = 0; i < 5; i++) await new Promise((resolve) => setImmediate(resolve));
    assert.equal(requests.filter(([path]) => path === "/extensions/backend/events").length, 2, "卸载后不再轮询");
    assert.deepEqual(requests.filter(([path]) => path === "/extensions/backend/stop"), [["/extensions/backend/stop", { key: "user:pkg-b", instance }]], "用过后台的实例卸载时通知停止");
  });

  it("消息按钮、消息装饰、侧边面板随实例卸载撤销；面板句柄带 open / close", async () => {
    const k = await kernel();
    let panel: any;
    const ctx = k.create((ctx: any) => {
      ctx.registerMessageAction({ label: "朗读", onActivate() {} });
      ctx.registerMessageDecoration({ roles: ["assistant"], render() {} });
      panel = ctx.registerSidePanel({ title: "笔记", render() {} });
    });
    assert.deepEqual(k.registered.map((item) => item.kind), ["messageAction", "messageDecoration", "sidePanel"]);
    assert.ok(k.registered.every((item) => item.scriptKey === "user:demo"));
    assert.equal(panel.open(), true);
    assert.equal(panel.close(), true);
    assert.deepEqual(k.calls, ["sidePanel.open", "sidePanel.close"]);
    ctx.dispose();
    assert.ok(k.registered.every((item) => item.disposed), "卸载时三项都撤销");
  });

  it("ctx.registerSlot 随实例卸载撤销，句柄带 refresh", async () => {
    const k = await kernel();
    let slot: any;
    const ctx = k.create((ctx: any) => { slot = ctx.registerSlot({ slot: "composer.above", render() {} }); });
    assert.equal(k.registered.at(-1)?.kind, "slot");
    slot.refresh();
    assert.deepEqual(k.calls, ["slot.refresh"]);
    ctx.dispose();
    assert.equal(k.registered.at(-1)?.disposed, true);
  });

  it("每个插槽节点都在创建它的代码块内登记拓展标记", async () => {
    const slots = await readFile(new URL("../../../assets/inject/renderer-inject/92-extension-slots.js", import.meta.url), "utf8");
    const file = ts.createSourceFile("slots.js", slots, ts.ScriptTarget.Latest, true);
    // 同名 button 和 container 在多个渲染函数里分别创建。其他函数里的标记不能替它通过。
    let checked = 0;
    function visit(node: ts.Node) {
      if (ts.isCallExpression(node) && node.expression.getText() === "document.createElement") {
        const parent = node.parent;
        const name = ts.isVariableDeclaration(parent) ? parent.name : ts.isBinaryExpression(parent) ? parent.left : null;
        const block = ts.findAncestor(node, ts.isBlock);
        assert.ok(name && block && ts.isBlock(block), node.getText());
        const marked = block.statements.some((stmt) => stmt.pos >= node.end && ts.isExpressionStatement(stmt)
          && ts.isCallExpression(stmt.expression) && stmt.expression.expression.getText() === "markCodexPlusExtensionNode"
          && stmt.expression.arguments[0]?.getText() === name.getText());
        assert.ok(marked, `插槽节点 ${name.getText()} 未登记拓展标记，行 ${file.getLineAndCharacterOfPosition(node.getStart()).line + 1}`);
        checked++;
      }
      ts.forEachChild(node, visit);
    }
    visit(file);
    assert.ok(checked > 0);
  });

  it("消息观察器忽略拓展写入，原生内容变化才排刷新，停用时断开所有会话", () => {
    const targets = [{}, {}], observed: unknown[] = [];
    let deliver!: (records: unknown[]) => void, refreshes = 0;
    class Observer {
      constructor(callback: typeof deliver) { deliver = callback; }
      observe(target: unknown) { observed.push(target); }
      disconnect() { observed.length = 0; }
    }
    const sync = new Function("document", "MutationObserver", "scheduleCodexPlusMessageSlotsRefresh", `
      ${rendererSource("codexPlusMessageObserver", "codexPlusMessageObserverTargets", "syncCodexPlusMessageObserver", "codexPlusMutationIsOurs")}
      const isCodexPlusExtensionNode = node => node?.own;
      return syncCodexPlusMessageObserver;
    `)({ querySelectorAll: (key: string) => key === ".thread-scroll-container" ? targets : [] }, Observer, () => { refreshes++; });
    sync(true);
    sync(true);
    assert.deepEqual(observed, targets);
    const own = { nodeType: 1, own: true }, native = { nodeType: 1 };
    const moved = { target: native, addedNodes: [own], removedNodes: [own] };
    deliver([moved, { target: { nodeType: 3, parentElement: own }, addedNodes: [], removedNodes: [] }]);
    assert.equal(refreshes, 0);
    deliver([moved, { ...moved, addedNodes: [own, native] }]);
    assert.equal(refreshes, 1);
    sync(false);
    assert.deepEqual(observed, []);
  });

  it("轻量扫描每轮补齐导航、消息、面板与插槽", () => {
    const calls: string[] = [];
    const hooks = ["installCodexPlusNavigationEntries", "installCodexPlusProjectFolderPicker", "refreshCodexPlusComposerActions", "refreshCodexPlusMessageSlots",
      "refreshCodexPlusSidePanels", "refreshCodexPlusUiSlots", "installCodexPlusPageNavigationCloseHandler", "codexPlusKeepVirtualAccountInWork"];
    const scan = new Function(...hooks, `
      const window = {}, noop = () => {}, runCodexPlusScanSteps = noop, runScanStep = (step) => step(), installStyle = noop,
        installCodexServiceTierDispatcherPatch = noop, installCodexAppServerClientPrototypePatch = noop,
        installCodexRemoteSessionRecoveryListener = noop, scheduleBackendHeartbeat = noop;
      ${rendererSource("scanLightweight")}
      return scanLightweight;
    `)(...hooks.map((name) => () => calls.push(name)));
    scan();
    scan();
    assert.deepEqual(calls.slice(0, hooks.length).sort(), [...hooks].sort());
    assert.deepEqual(calls.slice(hooks.length).sort(), [...hooks].sort());
  });

  it("异步内容挂载前隐藏空插槽，不使用浏览器无效的嵌套 :has", async () => {
    const slots = await readFile(new URL("../../../assets/inject/renderer-inject/92-extension-slots.js", import.meta.url), "utf8");
    assert.ok(slots.includes('.codex-plus-ui-slot:not(:has(> .codex-plus-ui-slot-item:not(:empty))){display:none}'));
    assert.ok(!slots.includes(':not(:has(> [data-hidden="true"]:only-child))'), "嵌套 :has 会使整条空容器隐藏规则失效");
    assert.ok(slots.includes('.codex-plus-ui-slot-item:has(> [data-hidden="true"]:only-child){display:none}'), "保留现有单项隐藏行为");
  });

  describe("插槽 DOM 资源生命周期", () => {
    class SlotNode {
      nodeType = 1;
      dataset: Record<string, string> = {};
      attributes = new Map<string, string>();
      children: SlotNode[] = [];
      parentElement: SlotNode | null = null;
      root = false;
      className = "";
      __codexPlusSlotCleanup: (() => void) | null = null;
      __codexPlusSlotInfo?: string;
      get isConnected(): boolean { return this.root || !!this.parentElement?.isConnected; }
      get firstChild(): SlotNode | null { return this.children[0] || null; }
      get firstElementChild(): SlotNode | null { return this.firstChild; }
      get lastChild(): SlotNode | null { return this.children.at(-1) || null; }
      get nextSibling(): SlotNode | null {
        const siblings = this.parentElement?.children || [];
        return siblings[siblings.indexOf(this) + 1] || null;
      }
      get nextElementSibling(): SlotNode | null { return this.nextSibling; }
      set textContent(_value: string) { for (const child of [...this.children]) child.remove(); }
      dataKey(name: string) { return name.slice(5).replace(/-([a-z])/g, (_match, letter: string) => letter.toUpperCase()); }
      setAttribute(name: string, value: string) {
        if (name.startsWith("data-")) this.dataset[this.dataKey(name)] = value;
        else this.attributes.set(name, value);
      }
      getAttribute(name: string) { return name.startsWith("data-") ? this.dataset[this.dataKey(name)] ?? null : this.attributes.get(name) ?? null; }
      hasAttribute(name: string) { return this.getAttribute(name) !== null; }
      matches(selector: string): boolean {
        return selector.split(",").some((part) => {
          const match = /^\[([^=\]]+)(?:="([^"]*)")?\]$/.exec(part.trim());
          return !!match && this.hasAttribute(match[1]) && (match[2] === undefined || this.getAttribute(match[1]) === match[2]);
        });
      }
      querySelectorAll(selector: string): SlotNode[] {
        return this.children.flatMap((child) => [...(child.matches(selector) ? [child] : []), ...child.querySelectorAll(selector)]);
      }
      appendChild(child: SlotNode) { return this.insertBefore(child, null); }
      insertBefore(child: SlotNode, before: SlotNode | null) {
        child.remove();
        const index = before ? this.children.indexOf(before) : -1;
        this.children.splice(index < 0 ? this.children.length : index, 0, child);
        child.parentElement = this;
        return child;
      }
      remove() {
        const siblings = this.parentElement?.children;
        if (siblings) siblings.splice(siblings.indexOf(this), 1);
        this.parentElement = null;
      }
    }

    async function slotRuntime() {
      const source = await readFile(new URL("../../../assets/inject/renderer-inject/92-extension-slots.js", import.meta.url), "utf8");
      const body = new SlotNode();
      body.root = true;
      const anchor = body.appendChild(new SlotNode());
      let registry = { slots: new Map<string, any>() };
      const window: Record<string, any> = {};
      const timers = new Map<number, () => void>();
      const failures: unknown[] = [];
      let timerId = 0;
      let api: any;
      const document = {
        body, hidden: false,
        createElement: () => new SlotNode(),
        querySelectorAll: (selector: string) => body.querySelectorAll(selector),
      };
      const load = (options: { freshRegistry?: boolean } = {}) => {
        if (options.freshRegistry) registry = { slots: new Map<string, any>() };
        let loaded: any;
        loaded = new Function(
          "window", "document", "codexPlusRegistry", "codexPlusExtensionItems", "runCodexPlusExtensionCallback",
          "markCodexPlusExtensionNode", "registerCodexPlusExtension", "codexPlusCurrentExtensionScriptKey",
          "codexPlusExtensionIdSeed", "codexPlusRefreshExtensionHosts", "anchors", "setTimeout", "clearTimeout",
          `${source}
            codexPlusUiSlotAnchors = (slot) => anchors(slot);
            installCodexPlusSlotStyle = () => {};
            return {
              refresh: refreshCodexPlusUiSlots, register: codexPlusRegisterExtensionSlot,
              prune: pruneRemovedCodexPlusUiSlots, cleanups: codexPlusUiSlotCleanups,
              cleanup: codexPlusRunSlotCleanup,
              scheduleMessage: scheduleCodexPlusMessageSlotsRefresh,
              setObserver: (observer) => { codexPlusMessageObserver = observer; },
            };`,
        )(
          window, document, registry, (items: Map<string, unknown>) => [...items.values()],
          (_key: string, _label: string, callback: () => unknown) => {
            try { return { ok: true, value: callback() }; }
            catch (error) { failures.push(error); return { ok: false }; }
          },
          (node: SlotNode, key: string) => { node.setAttribute("data-codex-plus-ext", key); return node; },
          (_kind: string, items: Map<string, unknown>, id: string, definition: object, scriptKey: string) => {
            const item = { ...definition, id, scriptKey };
            items.set(id, item);
            return () => { if (items.get(id) === item) items.delete(id); };
          },
          () => "user:slot-test", () => "slot", () => loaded.refresh(),
          (slot: string) => slot === "composer.below" && anchor.isConnected ? [{ parent: anchor, place: "end" }] : [],
          (callback: () => void) => { const id = ++timerId; timers.set(id, callback); return id; },
          (id: number) => timers.delete(id),
        );
        api = loaded;
        return loaded;
      };
      load();
      return { get api() { return api; }, get registry() { return registry; }, load, body, anchor, window, timers, failures, document };
    }

    it("接受公开插槽，未知位置在写入注册表前报错", async () => {
      const h = await slotRuntime();
      for (const slot of ["composer.above", "thread.top", "thread.bottom", "sidebar.top", "sidebar.bottom", "titlebar"]) {
        const dispose = h.api.register({ slot, render() {} });
        assert.equal(h.registry.slots.size, 1, slot);
        dispose();
      }
      assert.throws(() => h.api.register({ slot: "unknown", render() {} }), /未知的插槽位置/);
      assert.equal(h.registry.slots.size, 0);
    });

    it("父树脱离后清理一次，已清理 DOM 再插回会重新渲染", async () => {
      const h = await slotRuntime();
      let renders = 0;
      let cleanups = 0;
      h.api.register({ slot: "composer.below", render: () => { renders++; return () => { cleanups++; }; } }, { id: "a" });
      const container = h.anchor.querySelectorAll("[data-codex-plus-slot-item]")[0];
      h.api.refresh();
      assert.equal(renders, 1);
      h.anchor.remove();
      const mutations = [{ target: h.body, removedNodes: [h.anchor] }];
      assert.equal(h.api.prune(mutations), false, "整页离开不另排补扫");
      h.api.prune(mutations);
      assert.equal(cleanups, 1);
      assert.equal(h.api.cleanups.size, 0);
      assert.equal(container.dataset.slotVersion, undefined);
      h.body.appendChild(h.anchor);
      h.api.refresh();
      assert.equal(renders, 2);
      assert.equal(h.api.cleanups.size, 1);
    });

    it("同批移走再插回不误清理、也不重新渲染", async () => {
      const h = await slotRuntime();
      let renders = 0;
      let cleanups = 0;
      h.api.register({ slot: "composer.below", render: () => { renders++; return () => { cleanups++; }; } });
      h.anchor.remove();
      h.body.appendChild(h.anchor);
      assert.equal(h.api.prune([{ target: h.body, removedNodes: [h.anchor] }]), false);
      h.api.refresh();
      assert.equal(cleanups, 0);
      assert.equal(renders, 1);
    });

    it("原生移除插槽宿主或单项时请求补扫，注销后的自有移除不补扫", async () => {
      const h = await slotRuntime();
      let cleanups = 0;
      const handle = h.api.register({ slot: "composer.below", render: () => () => { cleanups++; } });
      const host = h.anchor.firstChild!;
      host.remove();
      assert.equal(h.api.prune([{ target: h.anchor, removedNodes: [host] }]), true);
      assert.equal(cleanups, 1);
      h.api.refresh();
      const nextHost = h.anchor.firstChild!;
      const container = nextHost.firstChild!;
      container.remove();
      assert.equal(h.api.prune([{ target: nextHost, removedNodes: [container] }]), true);
      assert.equal(cleanups, 2);
      h.api.refresh();
      handle();
      assert.equal(cleanups, 3);
      assert.equal(h.api.prune([{ target: h.anchor, removedNodes: [nextHost] }]), false);
    });

    it("refresh、注销和未投递移除记录的脱离节点都能回收", async () => {
      const h = await slotRuntime();
      let renders = 0;
      let cleanups = 0;
      const definition = { slot: "composer.below", render: () => { renders++; return () => { cleanups++; }; } };
      const handle = h.api.register(definition, { id: "same" });
      handle.refresh();
      assert.equal(renders, 2);
      assert.equal(cleanups, 1);
      h.anchor.remove();
      handle();
      assert.equal(cleanups, 2, "注销不等待 MutationObserver 投递");
      assert.equal(h.api.cleanups.size, 0);
      h.body.appendChild(h.anchor);
      h.api.register(definition, { id: "same" });
      assert.equal(renders, 3, "同 id 注册不能误用已清理版本");
    });

    it("一个清理抛异常仍继续清理其它项，重入也只运行一次", async () => {
      const h = await slotRuntime();
      const calls: string[] = [];
      let mutations: unknown[];
      h.api.register({ slot: "composer.below", render: () => () => {
        calls.push("a");
        h.api.prune(mutations);
        throw new Error("cleanup failed");
      } }, { id: "a" });
      h.api.register({ slot: "composer.below", render: () => () => { calls.push("b"); } }, { id: "b" });
      h.anchor.remove();
      mutations = [{ target: h.body, removedNodes: [h.anchor] }];
      h.api.prune(mutations);
      assert.deepEqual(calls, ["a", "b"]);
      assert.equal(h.failures.length, 1);
      assert.equal(h.api.cleanups.size, 0);
    });

    it("重新注入空注册表不撤销旧实例，旧句柄仍能正常注销", async () => {
      const h = await slotRuntime();
      let renders = 0;
      let cleanups = 0;
      let disconnected = 0;
      const handle = h.api.register({ slot: "composer.below", render: () => { renders++; return () => { cleanups++; }; } });
      const container = h.anchor.querySelectorAll("[data-codex-plus-slot-item]")[0];
      const old = h.api;
      const oldRegistry = h.registry;
      old.setObserver({ disconnect: () => { disconnected++; } });
      old.scheduleMessage();
      const pendingMessage = [...h.timers.values()][0];
      h.load({ freshRegistry: true });
      assert.notEqual(h.registry, oldRegistry);
      assert.equal(h.registry.slots.size, 0);
      assert.equal(oldRegistry.slots.size, 1);
      h.api.refresh();
      old.refresh();
      old.scheduleMessage();
      assert.equal(renders, 1);
      assert.equal(cleanups, 0);
      assert.equal(disconnected, 0);
      assert.deepEqual([...h.timers.values()], [pendingMessage]);
      assert.equal(old.cleanups.size, 1);
      assert.equal(container.isConnected, true);
      assert.equal(container.dataset.slotVersion, "0");
      handle();
      assert.equal(oldRegistry.slots.size, 0);
      assert.equal(cleanups, 1);
      assert.equal(old.cleanups.size, 0);
      assert.equal(container.isConnected, false);
    });

    it("新运行时通过节点撤销旧回调时摘掉原 Map，异常和重入不重复清理", async () => {
      const h = await slotRuntime();
      let cleanups = 0;
      let container: SlotNode;
      const handle = h.api.register({ slot: "composer.below", render: () => function (this: unknown) {
        assert.equal(this, undefined, "保持 cleanup 无接收者调用语义");
        cleanups++;
        h.api.cleanup(container);
        throw new Error("cleanup failed");
      } });
      container = h.anchor.querySelectorAll("[data-codex-plus-slot-item]")[0];
      const old = h.api;
      const callback = container.__codexPlusSlotCleanup!;
      h.load({ freshRegistry: true });
      h.api.cleanup(container);
      callback();
      assert.equal(cleanups, 1);
      assert.equal(h.failures.length, 1);
      assert.equal(old.cleanups.size, 0);
      assert.equal(container.dataset.slotVersion, undefined);
      handle();
      assert.equal(cleanups, 1);
      assert.equal(container.isConnected, false);
    });

    it("旧版节点没有挂载记录时不提前撤销，后续移除仍能回收回调", async () => {
      const h = await slotRuntime();
      const host = h.anchor.appendChild(new SlotNode());
      host.setAttribute("data-codex-plus-ui-slot", "composer.below");
      const container = host.appendChild(new SlotNode());
      container.setAttribute("data-codex-plus-slot-item", "");
      container.dataset.slotItemId = "user:slot-test:slot:legacy";
      container.dataset.slotVersion = "0";
      let cleanups = 0;
      container.__codexPlusSlotCleanup = () => { cleanups++; };
      h.load({ freshRegistry: true });
      h.api.refresh();
      assert.equal(cleanups, 0);
      assert.equal(host.isConnected, true);
      let renders = 0;
      h.api.register({ slot: "composer.below", render: () => { renders++; } }, { id: "legacy" });
      assert.equal(renders, 0, "已发布节点版本不变时沿用原有渲染");
      host.remove();
      h.api.prune([{ target: h.anchor, removedNodes: [host] }]);
      assert.equal(cleanups, 1);
      assert.equal(container.__codexPlusSlotCleanup, null);
      assert.equal(container.dataset.slotVersion, undefined);
      h.api.prune([{ target: h.anchor, removedNodes: [host] }]);
      assert.equal(cleanups, 1);
    });
  });

  it("codexPlusMessageInfo 读取用户气泡文本时排除 data-codex-plus-ext 节点且不改动 DOM", async () => {
    const slots = await readFile(new URL("../../../assets/inject/renderer-inject/92-extension-slots.js", import.meta.url), "utf8");
    const makeText = (nodeValue: string) => ({ nodeType: 3, nodeValue, textContent: nodeValue });
    const makeEl = (tag: string, attrs: Record<string, string>, childNodes: any[]) => ({
      nodeType: 1,
      tagName: tag.toUpperCase(),
      childNodes,
      get textContent(): string { return this.childNodes.map((child: any) => child.textContent ?? child.nodeValue ?? "").join(""); },
      hasAttribute: (name: string) => Object.prototype.hasOwnProperty.call(attrs, name),
      getAttribute: (name: string) => (Object.prototype.hasOwnProperty.call(attrs, name) ? attrs[name] : null),
      querySelector(selector: string): any {
        for (const child of this.childNodes) {
          if (child.nodeType !== 1) continue;
          if (selector === "[data-codex-plus-ext]" && child.hasAttribute("data-codex-plus-ext")) return child;
          const found = child.querySelector?.(selector);
          if (found) return found;
        }
        return null;
      },
      remove() { assert.fail("codexPlusMessageInfo 不得改动 DOM"); },
    });
    const noteText = "[微信专注回传 WEIXIN_ATTACHMENTS aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa]\n仅当上面的用户请求交付图片或文件时，使用 WEIXIN_ATTACHMENTS aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa []。[/微信专注回传说明]";
    const details = makeEl("details", { "data-codex-plus-ext": "weixin-desktop-sync", "data-codex-plus-weixin-note": "WEIXIN_ATTACHMENTS aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }, [
      makeEl("summary", {}, [makeText("微信附件回传说明")]),
    ]);
    const userP = makeEl("p", {}, [makeText("帮我生成图表\n")]);
    const noteP = makeEl("p", { "data-codex-plus-weixin-note-body": "WEIXIN_ATTACHMENTS aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }, [makeText(noteText)]);
    const markdown = makeEl("div", { "data-markdown-text-tone": "" }, [userP, details, noteP]);
    const bubble = makeEl("div", { "data-user-message-bubble": "" }, [markdown]);
    const anchor = {
      closest: () => anchor,
      getAttribute: (name: string) => (name === "data-content-search-unit-key" ? "turn-1:user-0" : null),
      querySelector: (selector: string) => (selector === "[data-user-message-bubble]" ? bubble : null),
    };
    const messageInfo = new Function(`${slots}\n return codexPlusMessageInfo;`)();
    const info = messageInfo("user", anchor);
    assert.ok(!info.text.includes("微信附件回传说明"), "message.text 不得混入折叠标题");
    assert.equal(info.text, `帮我生成图表\n${noteText}`, "原文与被折叠的说明必须原样返回");
    assert.deepEqual(markdown.childNodes, [userP, details, noteP], "读取文本不得改动 DOM");
  });

  it("refreshCodexPlusMessageSlots 对微信刷新回调做 typeof 保护与异常隔离，无回调时不启观察器", async () => {
    const slots = await readFile(new URL("../../../assets/inject/renderer-inject/92-extension-slots.js", import.meta.url), "utf8");
    const observerStates: boolean[] = [];
    const failures: Array<{ key: string; message: string }> = [];
    const rendered: string[] = [];
    const registry = {
      messageActions: new Map<string, any>(),
      messageDecorations: new Map<string, any>(),
      slots: new Map<string, any>(),
    };
    const runWith = (weixinRefresh: unknown, hasDecoration = false, declareRefresh = true) => {
      registry.messageDecorations.clear();
      if (hasDecoration) {
        registry.messageDecorations.set("user:demo:dec:1", {
          id: "user:demo:dec:1",
          scriptKey: "user:demo",
          render: () => { rendered.push("decorated"); },
        });
      }
      const doc = {
        querySelectorAll: () => [],
      };
      const params = [
        "document", "codexPlusRegistry", "codexPlusExtensionItems", "codexPlusMarkExtensionFailure",
        "observerStates", "hasDecoration",
      ];
      const args: unknown[] = [
        doc,
        registry,
        (items: Map<string, unknown>) => [...items.values()],
        (key: string, message: string) => failures.push({ key, message }),
        observerStates,
        hasDecoration,
      ];
      if (declareRefresh) {
        params.push("codexPlusWeixinMessageRefresh");
        args.push(weixinRefresh);
      }
      const fn = new Function(
        ...params,
        `${slots}
        syncCodexPlusMessageObserver = (active) => { observerStates.push(Boolean(active)); };
        installCodexPlusSlotStyle = () => {};
        codexPlusMessageNodes = () => hasDecoration ? [{ role: "user", node: {} }] : [];
        codexPlusMessageInfo = () => ({ role: "user", id: "u1", turnId: "t1", conversationId: "c1", text: "hi", element: {} });
        codexPlusMessageSlotHosts = () => ({ actionParent: null, decorationParent: {}, decorationBefore: null });
        codexPlusRenderMessageDecorations = (_hosts, _role, items) => { items.forEach((item) => item.render()); };
        return refreshCodexPlusMessageSlots;`,
      );
      fn(...args)();
    };

    runWith(undefined, false, false);
    runWith(null, false);
    runWith("not-a-function", false);
    assert.deepEqual(observerStates, [false, false, false], "未声明或无有效微信刷新回调且无消息插槽时不启用观察器");

    runWith(() => { throw new Error("weixin boom"); }, true);
    assert.deepEqual(observerStates, [false, false, false, true]);
    assert.equal(failures.length, 1);
    assert.equal(failures[0].key, "builtin:weixin-desktop-sync");
    assert.match(failures[0].message, /weixin boom/);
    assert.deepEqual(rendered, ["decorated"], "微信刷新抛错不得中断其他拓展的消息插槽");
  });

  it("服务：inject 的拓展等依赖齐全才应用，提供者卸载即卸载、换提供者后重新应用", async () => {
    const k = await kernel();
    const seen: string[] = [];
    const consumer = k.create({
      inject: ["metrics"],
      apply(ctx: any) {
        seen.push(`apply:${ctx.metrics.name}`);
        ctx.effect(() => () => seen.push("dispose"));
      },
    });
    assert.equal(consumer.state, "pending", "依赖没到时挂起，不报错");
    assert.deepEqual(seen, []);
    const first = k.create((ctx: any) => { ctx.provide("metrics", { name: "一号" }); });
    assert.equal(consumer.state, "active");
    assert.deepEqual(seen, ["apply:一号"]);
    assert.equal(k.services.get("metrics")?.owner, "user:demo");
    assert.throws(() => k.create((ctx: any) => ctx.provide("metrics", {})), /已由 user:demo 提供/);
    first.dispose();
    assert.equal(consumer.state, "pending");
    assert.deepEqual(seen, ["apply:一号", "dispose"], "提供者卸载，依赖方随之卸载");
    k.create((ctx: any) => { ctx.provide("metrics", { name: "二号" }); });
    assert.deepEqual(seen, ["apply:一号", "dispose", "apply:二号"], "提供者回来后自动重新应用");
    consumer.dispose();
    assert.equal(consumer.state, "disposed");
    assert.deepEqual(seen.at(-1), "dispose");
  });

  it("服务：ctx.get 做可选依赖，ctx.inject 开子作用域，apply 里提供服务不会重复应用", async () => {
    const k = await kernel();
    let child = 0;
    const ctx = k.create((ctx: any) => {
      assert.equal(ctx.get("cache"), undefined, "可选依赖不存在时为 undefined");
      ctx.inject(["cache"], (sub: any) => { child += 1; assert.equal(sub.cache.size, 0); });
    });
    assert.equal(child, 0);
    // 依赖方自己在 apply 里提供另一个服务：触发复查也只应用一次。
    let applied = 0;
    k.create({ inject: ["cache"], apply(sub: any) { applied += 1; sub.provide("derived", 1); } });
    k.create((provider: any) => provider.provide("cache", new Map()));
    assert.equal(child, 1);
    assert.equal(applied, 1, "重入时不重复应用");
    assert.equal(ctx.get("derived"), 1);
    assert.throws(() => ctx.provide("bad name", 1), /服务名不合法/);
  });

  it("服务：inject 对象写法的 required:false 是可选依赖，缺了也应用、提供方出现时重新应用", async () => {
    const k = await kernel();
    const seen: string[] = [];
    const consumer = k.create({
      inject: { metrics: { required: false }, store: true },
      apply(ctx: any) { seen.push(`apply:${ctx.metrics?.name ?? "无"}`); },
    });
    assert.equal(consumer.state, "pending", "必需依赖 store 没到");
    k.create((ctx: any) => ctx.provide("store", {}));
    assert.deepEqual(seen, ["apply:无"], "可选依赖缺了照样应用");
    const provider = k.create((ctx: any) => ctx.provide("metrics", { name: "一号" }));
    assert.deepEqual(seen, ["apply:无", "apply:一号"], "可选依赖出现时重新应用");
    provider.dispose();
    assert.deepEqual(seen.at(-1), "apply:无", "可选依赖消失时退回无依赖的应用");
    assert.equal(consumer.state, "active");
  });

  it("ready 在 apply（含异步部分）完成后调用，extension/apply 随后广播；异步 effect 卸载时也撤销", async () => {
    const k = await kernel();
    const seen: string[] = [];
    k.create((ctx: any) => ctx.on("extension/apply", ({ id }: any) => id === "late" && seen.push("broadcast")));
    let release: () => void = () => {};
    const ctx = k.create({
      id: "late",
      async apply(ctx: any) {
        ctx.on("ready", () => seen.push("ready"));
        ctx.on("dispose", () => seen.push("dispose-event"));
        ctx.effect(async () => () => seen.push("async-dispose"));
        await new Promise<void>((done) => { release = done; });
        seen.push("applied");
      },
    });
    assert.deepEqual(seen, [], "apply 没完成前不算应用好");
    release();
    await new Promise((done) => setTimeout(done, 0));
    assert.deepEqual(seen, ["applied", "broadcast", "ready"]);
    let late = 0;
    ctx.on("ready", () => { late += 1; });
    await Promise.resolve();
    assert.equal(late, 1, "已经 ready 时注册的监听器立即调用");
    ctx.dispose();
    const after: string[] = seen;
    assert.ok(after.includes("async-dispose") && after.includes("dispose-event"), after.join(","));
  });

  it("清单声明 instances 时按实例各应用一次：配置叠上实例配置，id 与注册项都带实例", async () => {
    const k = await kernel({ manifest: { id: "multi", config: { label: "默认", size: 1 }, instances: [{ id: "work", name: "工作", config: { label: "工作区" } }, { id: "home", name: "home", config: {} }] } });
    const seen: string[] = [];
    k.create((ctx: any) => {
      seen.push(`${ctx.id}|${ctx.instance?.id}|${ctx.config.label}|${ctx.config.size}`);
      ctx.registerPage({ title: ctx.config.label, render() {} }, { id: "main" });
    });
    assert.deepEqual(seen, ["multi#work|work|工作区|1", "multi#home|home|默认|1"]);
    assert.equal(k.registered.filter((item: any) => item.kind === "page" && !item.disposed).length, 2, "两份的页面互不顶掉");
  });

  it("配置原地更新：实例都用 onConfigUpdate 接住时不重载，任何一个没接就整体热重载", async () => {
    const k = await kernel({ manifest: { id: "cfg", config: { size: 1 } } });
    const seen: string[] = [];
    const ctx = k.create((ctx: any) => {
      ctx.onConfigUpdate((next: any, prev: any) => { seen.push(`${prev.size}->${next.size}`); return true; });
    });
    const update = (k.window as any).__codexPlusUserScripts.updateConfig;
    const changed: unknown[] = [];
    (k.window as any).__codexPlusUserScripts.inventoryChanged = (...args: unknown[]) => changed.push(args);
    assert.equal(update("user:demo", { size: 2 }), "applied");
    assert.equal(ctx.config.size, 2, "ctx.config 换成新值");
    assert.deepEqual(seen, ["1->2"]);
    assert.equal((k.window as any).__codexPlusUserScripts.scripts["user:demo"].manifest.config.size, 2, "之后新建的实例也读到新配置");
    k.create(() => {});
    assert.equal(update("user:demo", { size: 3 }), "reload", "有实例没接就整体热重载");
    assert.equal(update("user:nobody", { size: 3 }), "reload");
    assert.deepEqual(changed, [["user:demo", { size: 2 }]]);
  });

  it("内置 sessionQuery 服务：方法名对齐会话查询，参数经桥接转给 /extensions/history", async () => {
    const k = await kernel();
    const requests: Array<[string, any]> = [];
    (k.window as any).__codexSessionDeleteBridge = (path: string, payload: any) => {
      requests.push([path, payload]);
      return Promise.resolve(payload.method === "readTitle" ? { status: "failed", message: "没有找到会话" } : { status: "ok", result: [payload.method] });
    };
    k.installBuiltins();
    assert.equal(k.services.get("sessionQuery")?.owner, "builtin");
    let query: any;
    k.create({ inject: ["sessionQuery"], apply(ctx: any) { query = ctx.sessionQuery; } });
    assert.deepEqual(await query.listSessions({ limit: 5 }), ["listSessions"]);
    await query.listEvents("t-1", { types: ["user/message"] });
    await query.searchSessions({ query: "bug" });
    await assert.rejects(query.readTitle("x"), /没有找到会话/);
    assert.deepEqual(requests.map(([path, payload]) => [path, payload.method, payload.params]), [
      ["/extensions/history", "listSessions", { limit: 5 }],
      ["/extensions/history", "listEvents", { id: "t-1", options: { types: ["user/message"] } }],
      ["/extensions/history", "searchSessions", { query: "bug" }],
      ["/extensions/history", "readTitle", { id: "x" }],
    ]);
    assert.ok(Object.isFrozen(query));
  });

  it("sessionQuery.project 折叠事件；observeSession 从末尾开始增量推送，撤销后停止", async () => {
    const k = await kernel();
    const log = [{ type: "user/message", seq: 0, data: { text: "a" } }, { type: "assistant/message", seq: 1, data: { text: "bb" } }];
    const calls: string[] = [];
    (k.window as any).__codexSessionDeleteBridge = (_path: string, payload: any) => {
      calls.push(payload.method);
      if (payload.method === "readSession") return Promise.resolve({ status: "ok", result: { session: {}, events: log } });
      if (payload.method === "listEvents") return Promise.resolve({ status: "ok", result: [log.at(-1)] });
      if (payload.method === "readEventsSince") return Promise.resolve({ status: "ok", result: log.filter((event) => event.seq >= payload.params.seq) });
      return Promise.resolve({ status: "ok", result: null });
    };
    k.installBuiltins();
    const query: any = k.services.get("sessionQuery")!.value;
    const total = await query.project("t-1", { init: () => ({ chars: 0 }), apply: (state: any, event: any) => ({ chars: state.chars + event.data.text.length }) });
    assert.deepEqual(total, { chars: 3 });
    await assert.rejects(query.project("t-1", {}), /apply/);

    const seen: number[] = [];
    const stop = query.observeSession("t-1", (event: any) => seen.push(event.seq), { intervalMs: 500 });
    const flush = () => new Promise((resolve) => setTimeout(resolve, 20));
    await flush();
    assert.deepEqual(seen, [], "默认从末尾开始，不回放历史");
    log.push({ type: "user/message", seq: 2, data: { text: "ccc" } });
    await new Promise((resolve) => setTimeout(resolve, 560));
    assert.deepEqual(seen, [2], "新事件增量推送");
    stop();
    log.push({ type: "assistant/message", seq: 3, data: { text: "d" } });
    await new Promise((resolve) => setTimeout(resolve, 560));
    assert.deepEqual(seen, [2], "撤销后不再推送");
  });

  it("后台服务：注入包下发的清单登记成页面服务，方法经桥接调用，清单变化时增删", async () => {
    const k = await kernel();
    const requests: any[] = [];
    (k.window as any).__codexSessionDeleteBridge = (path: string, payload: any) => {
      requests.push([path, payload]);
      return Promise.resolve(payload.method === "fail" ? { status: "failed", message: "后台报错" } : { status: "ok", result: payload.args.length });
    };
    (k.window as any).__codexPlusBackendServices = [{ name: "metrics", key: "user:stats" }, { name: "bad name", key: "user:x" }];
    k.installBuiltins();
    assert.equal(k.services.get("metrics")?.owner, "backend:user:stats");
    assert.equal(k.services.has("bad name"), false);
    let metrics: any;
    const fiber = k.create({ inject: ["metrics"], apply(ctx: any) { metrics = ctx.metrics; } });
    assert.equal(fiber.state, "active");
    assert.equal(await metrics.record("a", 1), 2);
    assert.deepEqual(requests[0], ["/extensions/services/call", { name: "metrics", method: "record", args: ["a", 1] }]);
    await assert.rejects(metrics.fail(), /后台报错/);
    assert.equal(metrics.then, undefined, "代理不是 thenable，可以直接 await 拿到");
    (k.window as any).__codexPlusBackendServices = [];
    (k.window as any).__codexPlusSyncBackendServices();
    assert.equal(k.services.has("metrics"), false);
    assert.equal(fiber.state, "pending", "提供方撤掉，依赖方回到挂起");
  });

  it("codex/request 中间件挂在 createRequest 上：turn/start 绕过 sendRequest 也经过，且每个请求只跑一次", async () => {
    const source = await readFile(new URL("../../../assets/inject/renderer-inject/70-model-catalog.js", import.meta.url), "utf8");
    const patch = source.match(/proto\.createRequest = function codexPlusPatchedCreateRequest\(method, params, \.\.\.rest\) \{[\s\S]*?\n      \};/);
    assert.ok(patch, "createRequest 补丁不在");
    assert.match(patch![0], /codexPlusApplyExtensionRequestMiddleware\(String\(method \|\| ""\), params\)/);
    assert.match(patch![0], /originalCreateRequest\.call\(this, method, nextParams, \.\.\.rest\)/);
    const send = source.match(/proto\.sendRequest = async function codexPlusModelPatchedSendRequest[\s\S]*?\n    \};/);
    assert.ok(send);
    assert.doesNotMatch(send![0], /codexPlusApplyExtensionRequestMiddleware/, "sendRequest 里不能再跑一次");
  });

  it("内置 sessions 服务：append 条目规整成 ResponseItem，只开放新建 / 分叉 / 改名 / 追加 / 发起 / 插话 / 中断 / 压缩 / 列表", async () => {
    const k = await kernel();
    k.installBuiltins();
    const sessions: any = k.services.get("sessions")?.value;
    assert.equal(k.services.get("sessions")?.owner, "builtin");
    assert.deepEqual(Object.keys(sessions).sort(), ["append", "compact", "create", "fork", "interrupt", "list", "rename", "startTurn", "steer"]);
    assert.ok(Object.isFrozen(sessions));
    assert.deepEqual(k.sessionItem("你好"), { type: "message", role: "user", content: [{ type: "input_text", text: "你好" }] });
    assert.deepEqual(k.sessionItem({ role: "assistant", text: "好的" }), { type: "message", role: "assistant", content: [{ type: "output_text", text: "好的" }] });
    assert.deepEqual(k.sessionItem({ role: "system", text: "x" }).role, "user", "未知角色按用户消息处理");
    const raw = { type: "function_call_output", call_id: "c1", output: "ok" };
    assert.equal(k.sessionItem(raw), raw, "已经是 ResponseItem 的原样保留");
    await assert.rejects(k.sessionsCall("delete", { id: "x" }), /没有方法 delete/);
  });

  it("ctx.locale：按命名空间登记词条，按语言链回退到 en、common、key，包内 locale 自动登记", async () => {
    const k = await kernel({ manifest: { id: "greeter", locales: { en: { meta: { title: "Greeter" }, hi: "Hello {name}" }, fr: { hi: "Bonjour {name}" } } } });
    const ctx = k.create(() => {});
    // 测试页面固定为 en-US，不依赖宿主 Node 的系统语言。
    assert.match(ctx.locale.current, /^en/);
    assert.equal(ctx.locale.t("hi", { name: "Ada" }), "Hello Ada", "包内 locale 登记在拓展 id 命名空间");
    assert.equal(ctx.locale.t("meta.title"), "Greeter", "点号路径取嵌套词条");
    const dispose = ctx.locale.register("menu", { zh: { open: "打开" }, en: { open: "Open {what}", nested: { deep: "Deep" } } });
    const t = ctx.locale.bind("menu");
    assert.equal(t("open", { what: "file" }), "Open file");
    assert.equal(t("open"), "Open {what}", "缺参数时保留占位符");
    assert.equal(t("nested.deep"), "Deep");
    assert.equal(t("missing.key"), "missing.key", "都没有就返回 key");
    ctx.locale.register("common", "en", { cancel: "Cancel" });
    assert.equal(t("cancel"), "Cancel", "回退到 common 命名空间");
    dispose();
    assert.equal(t("open"), "open", "撤销登记后词条消失");
    assert.equal(ctx.locale.resolve({ zh: "你好", en: "Hello" }), "Hello");
    assert.equal(ctx.locale.resolve("原样"), "原样");
    ctx.dispose();
    assert.equal(k.create(() => {}).locale.t("hi"), "Hello {name}", "新实例重新登记包内词条");
  });

  it("内置 locale 服务：写成 inject: [\"locale\"] 的拓展也能用", async () => {
    const k = await kernel();
    k.installBuiltins();
    let t: any;
    const fiber = k.create({ inject: ["locale"], apply(ctx: any) {
      ctx.locale.register("demo", { en: { ok: "OK" }, zh: { ok: "好" } });
      t = ctx.locale.bind("demo");
    } });
    assert.equal(fiber.state, "active");
    assert.equal(t("ok"), "OK");
    assert.equal(k.services.get("locale")?.owner, "builtin");
  });

  it("ctx.asset：按包内路径取资源的 data URL，可省略 assets/ 前缀，找不到返回空串", async () => {
    const k = await kernel({ manifest: { id: "pet", assets: { "assets/pet.png": "data:image/png;base64,AAAA" } } });
    const ctx = k.create(() => {});
    assert.equal(ctx.asset("assets/pet.png"), "data:image/png;base64,AAAA");
    assert.equal(ctx.asset("./assets/pet.png"), "data:image/png;base64,AAAA");
    assert.equal(ctx.asset("pet.png"), "data:image/png;base64,AAAA");
    assert.equal(ctx.asset("assets/missing.png"), "");
    assert.equal((await kernel()).create(() => {}).asset("assets/pet.png"), "", "单文件脚本没有资源");
  });

  it("一次性定时器触发后自行注销，不留在撤销列表里", async () => {
    const k = await kernel();
    let fired = 0;
    const ctx = k.create((ctx: any) => ctx.setTimeout(() => { fired++; }, 10));
    const [[id, run]] = [...k.timers.entries()];
    k.timers.delete(id);
    run();
    assert.equal(fired, 1);
    ctx.dispose();
    assert.equal(fired, 1);
  });

});

describe("功能页与原生弹出层的层级", () => {
  it("功能页留在内容层，不再修改原生弹层的定位容器", async () => {
    const style = await readFile(new URL("../../../assets/inject/renderer-inject/10-style.js", import.meta.url), "utf8");
    const page = Number(/\[data-codex-plus-workspace-page\] \{[^}]*z-index: (\d+);/.exec(style)?.[1]);
    assert.equal(page, 1);
    assert.doesNotMatch(style, /html\[data-codex-plus-page-open\][^{]*data-radix-popper-content-wrapper/);
  });
});

describe("图标栏按钮的悬浮提示", () => {
  async function source() {
    return readFile(new URL("../../../assets/inject/renderer-inject/40-backend-settings.js", import.meta.url), "utf8");
  }
  async function finder() {
    const text = await source();
    const start = text.indexOf("  let codexPlusNativeTooltipClassCache;");
    const end = text.indexOf("  function hideCodexPlusRailTooltip()");
    assert.ok(start >= 0 && end > start, "找不到原生提示样式类的查找函数");
    return new Function("document", `${text.slice(start, end)}\nreturn codexPlusNativeTooltipClass;`)({ styleSheets: [] }) as (sheets: unknown[]) => string;
  }

  it("按独有的变体规则找出原生提示样式类，兼容旧版 _Tooltip_ 与新版 Tooltip- 及无引号属性", async () => {
    const find = await finder();
    const sheets = [
      { get cssRules(): never { throw new Error("跨域样式表不可读"); } },
      { cssRules: [{ selectorText: "._Tooltip_453y_1" }, { cssRules: [
        { selectorText: "._Tooltip_11i4f_2" },
        { selectorText: '._Tooltip_11i4f_2[data-side="bottom"][data-default-side-offset="true"]' },
      ] }] },
    ];
    assert.equal(find(sheets), "_Tooltip_11i4f_2");

    // 新版 Codex（rspack，#3573）类名去掉前导下划线并用短横线连接，且属性选择器无引号。
    const findRspack = await finder();
    const rspackSheets = [
      { cssRules: [
        { selectorText: ".Tooltip-BvnB3t" },
        { selectorText: ".Tooltip-BvnB3t[data-side=bottom][data-default-side-offset=true]" },
      ] },
    ];
    assert.equal(findRspack(rspackSheets), "Tooltip-BvnB3t");
  });

  it("找不到时返回空串（走兜底样式），且不缓存失败结果", async () => {
    const find = await finder();
    assert.equal(find([{ cssRules: [{ selectorText: "._Tooltip_453y_1" }] }]), "");
    assert.equal(find([{ cssRules: [{ selectorText: '._Tooltip_ab_9[data-side="bottom"][data-default-side-offset="true"]' }] }]), "_Tooltip_ab_9");
    // 找到后缓存，之后样式表变化不再重扫。
    assert.equal(find([]), "_Tooltip_ab_9");
  });

  it("按钮不用 title（会弹系统提示），改挂自绘提示；兜底样式复用原生 tooltip 令牌与提升层级齐全", async () => {
    const text = await source();
    const create = text.slice(text.indexOf("  function createCodexPlusRailButton("), text.indexOf("  const codexPlusRailTooltipDelayMs"));
    assert.doesNotMatch(create, /setAttribute\("title"/);
    assert.match(create, /button\.removeAttribute\("title"\);\s*attachCodexPlusRailTooltip\(button, label\);/);
    assert.match(text, /markCodexPlusExtensionNode\(wrapper, "builtin-rail-tooltip"\)/, "提示节点必须带拓展标记，否则触发扫描自喂循环");
    const style = await readFile(new URL("../../../assets/inject/renderer-inject/10-style.js", import.meta.url), "utf8");
    assert.match(style, /\.codex-plus-rail-tooltip-fallback \{/);
    assert.match(style, /--tooltip-background-color/);
    assert.match(style, /--tooltip-text-color/);
  });
});

describe("extension rpc frame interception", () => {
  type Frame = unknown[];
  type Handler = (...args: any[]) => any;

  async function runtime() {
    const rpc = await readFile(
      new URL("../../../assets/inject/renderer-inject/91-extension-rpc.js", import.meta.url), "utf8",
    );
    const waterfall = rendererSource("codexPlusIsThenable", "codexPlusRunWaterfall", "runCodexPlusExtensionCallback");
    const sent: Frame[] = [];
    const toasts: string[] = [];
    const failures: string[] = [];
    class PortMessageEvent extends MessageEvent<any> {
      get data() { return super.data; }
    }
    class MessagePort extends EventTarget {
      postMessage(message: Frame) { sent.push(message); }
    }
    const window: Record<string, unknown> = { MessagePort, MessageEvent: PortMessageEvent };
    const listeners = new Map<string, Set<{ handler: Handler; scriptKey: string }>>();
    const interceptors = new Map<string, Array<{ handler: Handler; scriptKey: string; order: number; seq: number }>>();
    const api = new Function("window", "codexPlusExtensionListeners", "codexPlusExtensionInterceptors",
      "codexPlusMarkExtensionFailure", "showToast",
      `${waterfall}\n${rpc}\nreturn { codexPlusRpcDecode, codexPlusRpcEncode };`,
    )(
      window, listeners, interceptors,
      (_key: string, message: string) => failures.push(message),
      (message: string) => toasts.push(message),
    );
    let seq = 0;
    const on = (name: string, handler: Handler) => {
      if (!listeners.has(name)) listeners.set(name, new Set());
      listeners.get(name)!.add({ handler, scriptKey: "probe" });
    };
    const intercept = (name: string, handler: Handler) => {
      interceptors.set(name, [...(interceptors.get(name) || []), { handler, scriptKey: "probe", order: 0, seq: ++seq }]);
    };
    const port = new MessagePort();
    const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
    return { api, window, sent, toasts, failures, on, intercept, port, settle };
  }

  const settings = { model: "jojocodemax/gpt-6.1-sol", reasoning_effort: "high", developer_instructions: null };
  const userText = { type: "text", text: "REQTEST hi\n", text_elements: [[{ start: 0, end: 7 }]] };
  // 宿主发起轮次前回调页面要参数：start.request 即 turn/start 参数，steer 是会话忙时的候选。
  function turnResolve(exportId: number, messageId = "m-1"): Frame {
    return ["resolve", exportId, {
      conversationId: "thread-1",
      resume: { conversationId: "thread-1", model: null, collaborationMode: { mode: "default", settings: { ...settings } } },
      steer: { input: [[{ ...userText }]], clientUserMessageId: messageId, restoreMessage: { text: "REQTEST hi" } },
      start: {
        request: {
          threadId: "thread-1", clientUserMessageId: messageId, input: [[{ ...userText }]], model: null, effort: null,
          collaborationMode: { mode: "default", settings: { ...settings } },
        },
        context: { onRequestDispatched: ["export", -799] },
      },
    }];
  }

  it("passes frames through synchronously when no extension listens", async () => {
    const env = await runtime();
    const frame = turnResolve(7);
    env.port.postMessage(frame);
    assert.equal(env.sent.length, 1);
    assert.equal(env.sent[0], frame, "the original frame object goes out untouched");
  });

  it("round-trips capnweb values and keeps tagged values opaque", async () => {
    const env = await runtime();
    const encoded = { list: [["a", [["b"]]]], cb: ["export", -3], empty: [[]], n: null };
    const decoded = env.api.codexPlusRpcDecode(encoded);
    assert.deepEqual(decoded.list, ["a", ["b"]]);
    assert.deepEqual(decoded.empty, []);
    assert.deepEqual(Object.keys(decoded.cb), [], "tagged tuples are not exposed as plain data");
    assert.deepEqual(env.api.codexPlusRpcEncode(decoded), encoded);
  });

  it("runs dsh agent/pre-step once per user message and rewrites both turn candidates", async () => {
    const env = await runtime();
    const seen: Array<{ method: string; text: string }> = [];
    let preSteps = 0;
    env.on("agent/pre-step", async ({ agent, step, messages }: any, next: () => Promise<any>) => {
      preSteps += 1;
      assert.equal(agent.session.id, "thread-1");
      assert.equal(step, 1);
      assert.equal(messages[0].role, "user");
      assert.equal(messages[0].content[0].text, "REQTEST hi\n");
      const decision = await next();
      return { ...decision, messages: [...decision.messages, { role: "user", content: [{ type: "text", text: "[time]" }] }] };
    });
    env.intercept("codex/request", (value: any, next: (v: unknown) => unknown) => {
      seen.push({ method: value.method, text: value.params.input.map((item: any) => item.text).join("|") });
      return next(value);
    });
    env.port.postMessage(turnResolve(7));
    const later: Frame = ["push", ["pipeline", -4, ["markRead"], ["thread-1"]]];
    env.port.postMessage(later);
    assert.equal(env.sent.length, 0, "frames after a pending rewrite wait for it");
    await env.settle();
    assert.equal(env.sent.length, 2);
    assert.equal(env.sent[1], later, "queued frames keep their order");
    const value = (env.sent[0] as any)[2];
    assert.equal(env.sent[0][0], "resolve");
    assert.equal(env.sent[0][1], 7);
    for (const input of [value.start.request.input, value.steer.input]) {
      assert.equal(input.length, 1, "arrays stay capnweb-encoded");
      assert.deepEqual(input[0][0], userText, "unchanged text keeps its text_elements");
      assert.deepEqual(input[0][1], { type: "text", text: "[time]", text_elements: [[]] });
    }
    assert.deepEqual(value.start.context.onRequestDispatched, ["export", -799]);
    assert.deepEqual(seen, [
      { method: "turn/start", text: "REQTEST hi\n|[time]" },
      { method: "turn/steer", text: "REQTEST hi\n|[time]" },
    ]);

    // 同一条消息的另一份候选帧复用上面的决定，不再跑 pre-step。
    env.port.postMessage(turnResolve(8));
    await env.settle();
    assert.equal(preSteps, 1);
    assert.equal((env.sent[2] as any)[2].start.request.input[0].length, 2);
  });

  it("保留 pre-step 原地编辑，复制的未改文字保留标注，改动文字清除旧范围", async () => {
    const env = await runtime();
    env.on("agent/pre-step", async (_params: unknown, next: () => Promise<any>) => {
      const decision = await next();
      const parts = decision.messages[0].content;
      parts.push({ ...parts[0] });
      parts[0].text = "改";
      decision.messages.push({ role: "user", content: "追加" });
      return decision;
    });
    env.port.postMessage(turnResolve(10));
    await env.settle();
    const value = env.sent[0][2] as any;
    for (const input of [value.start.request.input, value.steer.input]) {
      assert.deepEqual(input, [[
        { type: "text", text: "改", text_elements: [[]] },
        userText,
        { type: "text", text: "追加", text_elements: [[]] },
      ]]);
    }
  });

  it("sendRequest 中间件原地修改嵌套参数时保留修改和原有的 capnweb 标签", async () => {
    const env = await runtime();
    env.intercept("codex/request", (request: any, next: (value: unknown) => unknown) => {
      request.params.cwds.push("/extra");
      return next(request);
    });
    const params = { cwds: [["/a"]], callback: ["export", -4] };
    env.port.postMessage(["push", ["pipeline", -188, ["sendRequest"], ["hooks/list", params]]]);
    await env.settle();
    assert.deepEqual((env.sent[0][1] as any)[3][1], { cwds: [["/a", "/extra"]], callback: ["export", -4] });
    assert.deepEqual(params.cwds, [["/a"]]);
  });

  it("applies dsh agent/request model and effort to every settings holder", async () => {
    const env = await runtime();
    env.on("agent/request", async (_params: unknown, next: () => Promise<any>) => {
      const config = await next();
      assert.deepEqual(config, { provider: "jojocodemax", model: "jojocodemax/gpt-6.1-sol", reasoningEffort: "high" });
      return { ...config, model: "other/gpt-5", reasoningEffort: "low" };
    });
    env.port.postMessage(turnResolve(9));
    await env.settle();
    const value = (env.sent[0] as any)[2];
    for (const holder of [value.start.request, value.resume]) {
      assert.equal(holder.collaborationMode.settings.model, "other/gpt-5");
      assert.equal(holder.collaborationMode.settings.reasoning_effort, "low");
    }
    assert.equal(value.start.request.model, null, "explicit null overrides stay null");
  });

  it("reads model settings from resume when the host first asks for the steer candidate only", async () => {
    const env = await runtime();
    const configs: unknown[] = [];
    env.on("agent/request", async (_params: unknown, next: () => Promise<any>) => {
      const config = await next();
      configs.push(config);
      return { ...config, reasoningEffort: "low" };
    });
    const steerOnly = turnResolve(12, "m-3") as any;
    delete steerOnly[2].start;
    env.port.postMessage(steerOnly);
    env.port.postMessage(turnResolve(13, "m-3"));
    await env.settle();
    assert.deepEqual(configs, [{ provider: "jojocodemax", model: "jojocodemax/gpt-6.1-sol", reasoningEffort: "high" }]);
    assert.equal((env.sent[0] as any)[2].resume.collaborationMode.settings.reasoning_effort, "low");
    assert.equal((env.sent[1] as any)[2].start.request.collaborationMode.settings.reasoning_effort, "low");
  });

  it("turns a pre-step rejection into a capnweb reject frame", async () => {
    const env = await runtime();
    env.on("agent/pre-step", () => ({ kind: "reject", reason: "blocked by policy" }));
    env.port.postMessage(turnResolve(10));
    await env.settle();
    assert.deepEqual(env.sent[0], ["reject", 10, ["error", "Error", "blocked by policy"]]);
    assert.deepEqual(env.toasts, ["blocked by policy"]);
  });

  it("treats the first turn of a new conversation as turn/start", async () => {
    const env = await runtime();
    env.intercept("codex/request", (value: any, next: (v: unknown) => unknown) => {
      if (value.method !== "turn/start") return next(value);
      return next({ ...value, params: { ...value.params, input: [{ type: "text", text: "（中文）" }, ...value.params.input] } });
    });
    const callbacks = { onSettled: ["export", -688] };
    env.port.postMessage(["push", ["pipeline", -188, ["startConversation"], [{
      input: [[{ ...userText }]], clientUserMessageId: "m-2", collaborationMode: { mode: "default", settings: { ...settings } },
    }, callbacks]]]);
    await env.settle();
    const [, expr] = env.sent[0] as [string, any[]];
    assert.deepEqual(expr.slice(0, 3), ["pipeline", -188, ["startConversation"]]);
    assert.deepEqual(expr[3][0].input, [[{ type: "text", text: "（中文）" }, userText]]);
    assert.equal(expr[3][1], callbacks, "exported callbacks are forwarded as-is");
  });

  it("keeps the push id sequence when a new conversation is rejected", async () => {
    const env = await runtime();
    env.on("agent/pre-step", async () => ({ kind: "reject" }));
    env.port.postMessage(["push", ["pipeline", -188, ["startConversation"], [{ input: [[{ ...userText }]] }, {}]]]);
    await env.settle();
    assert.deepEqual(env.sent, [
      ["push", ["pipeline", -188, ["startConversation"], [{ input: [[{ ...userText }]] }, {}, ["promise", -0.5]]]],
      ["reject", -0.5, ["error", "Error", "已被拓展拦截"]],
    ]);
  });

  it("rejects native creation inputs at data consumption while leaving the host callback arguments intact", async () => {
    const env = await runtime();
    const received: Frame[] = [];
    env.port.addEventListener("message", (event) => received.push((event as MessageEvent).data));
    env.on("agent/pre-step", () => ({ kind: "reject", reason: "blocked by policy" }));
    const callbacks = { readThreadCreationInputs: ["export", -688], onSettled: ["export", -689] };
    const frame: Frame = ["push", ["pipeline", -188, ["startConversation"], [{
      input: [[{ ...userText }]], clientUserMessageId: "blocked",
    }, callbacks]]];
    env.port.postMessage(frame);
    await env.settle();
    assert.deepEqual(env.sent, [frame]);
    const EventClass = env.window.MessageEvent as typeof MessageEvent;
    env.port.dispatchEvent(new EventClass("message", {
      data: ["push", ["pipeline", -688, [], [{ clientUserMessageId: "blocked" }, "full"]]],
    }));
    await env.settle();
    assert.deepEqual(received, [
      ["push", ["pipeline", -688, [], [{ clientUserMessageId: "blocked" }, "full", ["promise", -0.5]]]],
      ["reject", -0.5, ["error", "Error", "blocked by policy"]],
    ]);
  });

  it("routes manager sendRequest calls through codex/request", async () => {
    const env = await runtime();
    env.intercept("codex/request", (value: any, next: (v: unknown) => unknown) =>
      next(value.method === "hooks/list" ? { ...value, params: { cwds: [...value.params.cwds, "/extra"] } } : value));
    const untouched: Frame = ["push", ["pipeline", -188, ["sendRequest"], ["config/read", { cwd: null }, { priority: "critical" }]]];
    env.port.postMessage(["push", ["pipeline", -188, ["sendRequest"], ["hooks/list", { cwds: [["/a"]] }]]]);
    env.port.postMessage(untouched);
    await env.settle();
    assert.deepEqual(env.sent[0], ["push", ["pipeline", -188, ["sendRequest"], ["hooks/list", { cwds: [["/a", "/extra"]] }]]]);
    assert.equal(env.sent[1], untouched, "a request the chain did not change goes out as the same object");
  });

  it("skips a throwing listener instead of blocking the turn", async () => {
    const env = await runtime();
    env.on("agent/pre-step", () => { throw new Error("boom"); });
    env.on("agent/pre-step", async () => { throw new Error("async rejection"); });
    const frame = turnResolve(11);
    env.port.postMessage(frame);
    await env.settle();
    assert.equal(env.sent.length, 1);
    assert.deepEqual((env.sent[0] as any)[2].start.request.input, (frame as any)[2].start.request.input);
    assert.equal(env.failures.filter((message) => message.includes("boom")).length, 1);
    assert.equal(env.failures.filter((message) => message.includes("async rejection")).length, 1);
  });
});

describe("拓展输入触发、快捷键与主题", () => {
  async function extras(platform = "MacIntel") {
    const source = await readFile(
      new URL("../../../assets/inject/renderer-inject/92-extension-extras.js", import.meta.url), "utf8",
    );
    const registry = { inputTriggers: new Map(), shortcuts: new Map(), themes: new Map() };
    const emitted: unknown[] = [];
    const styles = new Map<string, { id: string; textContent: string; remove: () => void }>();
    const rootAttributes = new Map<string, string>();
    const document = {
      getElementById: (id: string) => styles.get(id) ?? null,
      createElement: () => {
        const node = { id: "", textContent: "", remove: () => styles.delete(node.id) };
        return node;
      },
      head: { append: (node: { id: string; textContent: string; remove: () => void }) => styles.set(node.id, node) },
      documentElement: {
        setAttribute: (name: string, value: string) => rootAttributes.set(name, value),
        removeAttribute: (name: string) => rootAttributes.delete(name),
      },
      addEventListener: () => {},
    };
    const store = new Map<string, string>();
    const localStorage = { getItem: (key: string) => store.get(key) ?? null, setItem: (key: string, value: string) => store.set(key, value), removeItem: (key: string) => store.delete(key) };
    const api = new Function(
      "document", "localStorage", "navigator", "window", "codexPlusRegistry", "codexPlusExtensionItems", "codexPlusRegisterExtensionItem",
      "markCodexPlusExtensionNode", "codexPlusEmitExtensionEvent", "codexPlusResolveText", "installCodexPlusCommandHandlers",
      `${source}\nreturn { parse: codexPlusParseShortcut, matches: codexPlusShortcutMatches, match: codexPlusMatchInputTrigger, registerTheme: codexPlusRegisterTheme, themes: codexPlusThemesService(), registerTrigger: codexPlusRegisterInputTrigger };`,
    )(
      document, localStorage, { platform }, {},
      registry,
      (map: Map<string, unknown>) => [...map.values()],
      (kind: string, map: Map<string, unknown>, definition: Record<string, unknown>, options: { id?: string }) => {
        const id = `user:demo:${kind}:${options.id ?? map.size}`;
        map.set(id, { ...definition, id, scriptKey: "user:demo" });
        return () => map.delete(id);
      },
      () => {},
      (event: string, args: unknown[]) => emitted.push([event, ...args]),
      (value: unknown) => value,
      () => {},
    );
    return { api, registry, styles, rootAttributes, store, emitted };
  }

  it("快捷键：Mod 在 macOS 是 ⌘，要求带修饰键", async () => {
    const { api } = await extras("MacIntel");
    const spec = api.parse("Mod+Shift+K");
    assert.deepEqual(spec, { ctrl: false, meta: true, shift: true, alt: false, key: "k" });
    assert.equal(api.matches(spec, { key: "K", code: "KeyK", metaKey: true, shiftKey: true, ctrlKey: false, altKey: false }), true);
    assert.equal(api.matches(spec, { key: "k", code: "KeyK", metaKey: true, shiftKey: false, ctrlKey: false, altKey: false }), false);
    assert.throws(() => api.parse("K"), /需要带 Mod/);
    assert.throws(() => api.parse("Mod+K+J"), /只能有一个主键/);
    assert.ok(api.parse("F5"), "功能键可以不带修饰键");
    const { api: windows } = await extras("Win32");
    assert.equal(windows.parse("Mod+K").ctrl, true);
  });

  it("输入触发：取光标前最近的触发符，查询词里有空白就不算", async () => {
    const { api, registry } = await extras();
    api.registerTrigger({ trigger: "%", items: () => [] });
    api.registerTrigger({ trigger: "#", items: () => [] });
    assert.equal(api.match("请看 %rea").query, "rea");
    assert.equal(api.match("请看 %rea").item.trigger, "%");
    assert.equal(api.match("a%b"), null, "触发符前要是开头或空白");
    assert.equal(api.match("%foo bar"), null, "已经输完一个词");
    assert.equal(api.match("%x #iss").item.trigger, "#");
    assert.equal(registry.inputTriggers.size, 2);
    assert.throws(() => api.registerTrigger({ trigger: "abc", items: () => [] }), /符号开头/);
    for (const reserved of ["@", "$", "/", "@me"]) {
      assert.throws(() => api.registerTrigger({ trigger: reserved, items: () => [] }), /Codex 自己在用/, reserved);
    }
  });

  it("主题：选中的主题生效并记住，拓展卸下后撤掉样式、回来自动恢复", async () => {
    const { api, styles, rootAttributes, store, emitted } = await extras();
    const dispose = api.registerTheme({ id: "sepia", name: "复古", variables: { "--color-token-main-surface-primary": "#f4ecd8", "bad name": "x" }, css: "body{letter-spacing:.01em}" });
    assert.deepEqual(api.themes.list().map((theme: { id: string }) => theme.id), ["sepia"]);
    assert.equal(api.themes.current, null);
    api.themes.apply("sepia");
    assert.equal(store.get("codexPlusExtensionTheme"), "sepia");
    const css = styles.get("codex-plus-extension-theme")!.textContent;
    assert.match(css, /:root\{--color-token-main-surface-primary:#f4ecd8\}/);
    assert.doesNotMatch(css, /bad name/);
    assert.equal(rootAttributes.get("data-codex-plus-theme"), "sepia");
    assert.deepEqual(emitted.at(-1), ["theme/change", { id: "sepia" }]);
    dispose();
    assert.equal(styles.has("codex-plus-extension-theme"), false);
    assert.equal(store.get("codexPlusExtensionTheme"), "sepia", "选择保留");
    api.registerTheme({ id: "sepia", css: "body{}" });
    assert.equal(rootAttributes.get("data-codex-plus-theme"), "sepia");
    assert.throws(() => api.themes.apply("missing"), /没有主题/);
    api.themes.apply(null);
    assert.equal(styles.has("codex-plus-extension-theme"), false);
  });
});

/**
 * app-server 连接的 scope 缓存回退（91-extension-runtime.js）。
 *
 * 界面重建后旧 scope 会失效：缓存命中失败必须清零并走重试现取，
 * 否则会拿着坏 scope 永久卡死（#3483 复审）。
 */
describe("app-server 连接 scope 缓存回退", () => {
  async function buildClient(options: {
    cachedScope?: unknown;
    cachedAtom?: unknown;
    scopes: Array<unknown | null>;
    manager: { forHost: (hostId: string) => unknown };
    atom: object;
  }) {
    const source = await readFile(
      new URL("../../../assets/inject/renderer-inject/91-extension-runtime.js", import.meta.url), "utf8",
    );
    const body = source.slice(source.indexOf("  const codexPlusAppServerModuleHints"),
      source.indexOf("  function installCodexThreadContextObserver"))
      .replaceAll("await import(url)", "await importModule(url)");
    let findCalls = 0;
    const findAppScope = () => { const scope = options.scopes[findCalls] ?? null; findCalls += 1; return scope; };
    const waits: number[] = [];
    const api = new Function(
      "codexPlusFindAppScope", "codexPlusInjectionStillCurrent", "document", "importModule",
      "loadOptionalCodexAppModule", "codexAppAssetCandidateUrls", "sendCodexPlusDiagnostic",
      "setTimeout", "cachedScope", "cachedAtom",
      `let codexPlusLastAppScope = cachedScope;
       let codexPlusManagerAtom = cachedAtom;
       ${body}
       return { client: codexPlusAppServerClient, state: () => ({ last: codexPlusLastAppScope, atom: codexPlusManagerAtom }) };`,
    )(
      findAppScope,
      () => true,
      { scripts: [] },
      async () => { throw new Error("valid scopes must resolve via the cached atom, not ESM scan"); },
      () => { throw new Error("legacy app-initial fallback must not run"); },
      () => [],
      () => {},
      (fn: () => void, ms: number) => { waits.push(ms); fn(); return 0; },
      options.cachedScope ?? null,
      options.cachedAtom ?? null,
    ) as { client: (hostId?: string) => Promise<unknown>; state: () => { last: unknown; atom: unknown } };
    return { ...api, waits, findCalls: () => findCalls };
  }

  it("现取失败时回退仍有效的缓存 scope，不做 ESM 扫描", async () => {
    const atom = {};
    const manager = { forHost: (hostId: string) => ({ hostId }) };
    const cachedScope = { get: (candidate: unknown) => candidate === atom ? manager : null };
    const env = await buildClient({
      cachedScope, cachedAtom: atom, manager, atom,
      scopes: [null],
    });
    assert.deepEqual(await env.client("local"), { hostId: "local" });
    assert.equal(env.findCalls(), 1); // 缓存命中后不再退避重试
    assert.equal(env.waits.length, 0);
    assert.equal(env.state().last, cachedScope);
  });

  it("缓存失效时自动清零并走重试，成功后只缓存有效 scope", async () => {
    const atom = {};
    const manager = { forHost: (hostId: string) => ({ hostId }) };
    const staleScope = { get: () => { throw new Error("stale scope after rebuild"); } };
    const freshScope = { get: (candidate: unknown) => candidate === atom ? manager : null };
    const env = await buildClient({
      cachedScope: staleScope, cachedAtom: atom, manager, atom,
      scopes: [null, freshScope],
    });
    assert.deepEqual(await env.client("local"), { hostId: "local" });
    assert.equal(env.findCalls(), 2); // 现取失败 → 清缓存 → 退避重试成功
    assert.equal(env.waits.length, 1);
    assert.equal(env.state().last, freshScope); // 坏 scope 不会留在缓存里
    assert.notEqual(env.state().last, staleScope);
  });

  it("冷启动超过两秒后才挂载的界面仍能就绪，持续不可用时停止扫描", async () => {
    const atom = {};
    const manager = { forHost: (hostId: string) => ({ hostId }) };
    const scope = { get: (candidate: unknown) => candidate === atom ? manager : null };
    const slow = await buildClient({ manager, atom, cachedAtom: atom, scopes: [...Array(6).fill(null), scope] });
    assert.deepEqual(await slow.client(), { hostId: "local" });
    assert.ok(slow.waits.reduce((sum, ms) => sum + ms, 0) > 2000);
    const missing = await buildClient({ manager, atom, scopes: [] });
    await assert.rejects(missing.client(), /界面还没准备好/);
    assert.equal(missing.findCalls(), 9);
  });

  it("扫不到 manager 原子时回退复用已登记的原生客户端（#3577）", async () => {
    const source = await readFile(
      new URL("../../../assets/inject/renderer-inject/91-extension-runtime.js", import.meta.url), "utf8",
    );
    const body = source.slice(source.indexOf("  const codexPlusAppServerModuleHints"),
      source.indexOf("  function installCodexThreadContextObserver"))
      .replaceAll("await import(url)", "await importModule(url)");
    const nativeClient = { hostId: "local", disposed: false, sendRequest: async () => ({ ok: true }) };
    const win = {
      __codexPlusNativeHostClients: new Map([
        ["local", { hostId: "local", getterBound: false, ref: { deref: () => nativeClient } }],
      ]),
    };
    const scope = { get: () => null };
    const getClient = new Function(
      "window", "codexPlusFindAppScope", "codexPlusInjectionStillCurrent", "document", "importModule",
      "loadOptionalCodexAppModule", "codexAppAssetCandidateUrls", "sendCodexPlusDiagnostic",
      "codexRspackRuntime", "codexRspackModulesWithSource", "setTimeout",
      `let codexPlusLastAppScope = null;
       let codexPlusManagerAtom = null;
       ${body}
       return codexPlusAppServerClient;`,
    )(
      win,
      () => scope,
      () => true,
      { scripts: [] },
      async () => ({}),
      async () => null,
      () => [],
      () => {},
      async () => null,
      () => [],
      (fn: () => void) => { fn(); return 0; },
    ) as (hostId?: string) => Promise<unknown>;
    assert.equal(await getClient("local"), nativeClient);
  });
});

describe("Codex 侧注入设置项英文词表覆盖（#3335）", () => {
  it("enhancement-settings.json 中全部分组、设置项、内置拓展与行内输入均提供英文文案字段", async () => {
    const catalog = JSON.parse(await readFile(settingsCatalogUrl, "utf8")) as {
      groups?: Array<{ id: string; title?: string; titleEn?: string; description?: string; descriptionEn?: string }>;
      items?: Array<{
        key: string;
        title?: string;
        titleEn?: string;
        description?: string;
        descriptionEn?: string;
        descriptionWhenEnhancementsOn?: string;
        descriptionWhenEnhancementsOnEn?: string;
        codexInputs?: Array<{ id: string; label?: string; labelEn?: string; hint?: string; hintEn?: string }>;
      }>;
      builtins?: Array<{ id: string; title?: string; titleEn?: string; description?: string; descriptionEn?: string }>;
    };
    const hasCjk = (value: string) => /[\u4e00-\u9fff]/.test(value);
    const missing: string[] = [];
    const check = (who: string, zh?: string, en?: string) => {
      if (!zh || !hasCjk(zh)) return;
      if (!en || !en.trim() || hasCjk(en)) missing.push(`${who}: ${zh}`);
    };
    for (const group of catalog.groups ?? []) {
      check(`group:${group.id}.title`, group.title, group.titleEn);
      check(`group:${group.id}.description`, group.description, group.descriptionEn);
    }
    for (const item of catalog.items ?? []) {
      check(`item:${item.key}.title`, item.title, item.titleEn);
      check(`item:${item.key}.description`, item.description, item.descriptionEn);
      check(`item:${item.key}.descriptionWhenEnhancementsOn`, item.descriptionWhenEnhancementsOn, item.descriptionWhenEnhancementsOnEn);
      for (const input of item.codexInputs ?? []) {
        check(`input:${input.id}.label`, input.label, input.labelEn);
        check(`input:${input.id}.hint`, input.hint, input.hintEn);
      }
    }
    for (const builtin of catalog.builtins ?? []) {
      check(`builtin:${builtin.id}.title`, builtin.title, builtin.titleEn);
      check(`builtin:${builtin.id}.description`, builtin.description, builtin.descriptionEn);
    }
    assert.deepEqual(missing, [], `以下 enhancement-settings.json 条目缺少英文文案：\n${missing.join("\n")}`);
  });
});

describe("local session recovery and archived export", () => {
  async function fragmentRuntime(file: string, names: string[], context: Record<string, unknown>) {
    const source = await readFile(new URL("../../../assets/inject/renderer-inject/" + file, import.meta.url), "utf8");
    const parsed = ts.createSourceFile(file, source, ts.ScriptTarget.Latest, true);
    const declarations = parsed.statements.filter((node) =>
      ts.isFunctionDeclaration(node) && node.name && names.includes(node.name.text));
    assert.equal(declarations.length, names.length);
    const body = declarations.map((node) => node.getText(parsed)).join("\n");
    return new Function(...Object.keys(context), body + "\nreturn { " + names.join(", ") + " };")(...Object.values(context));
  }

  it("keeps the undo action usable after a partial delete and a failed restore", async () => {
    const elements: any[] = [];
    const requests: string[] = [];
    const reference = { session_id: "local:x", title: "Fixture", host_id: "local" };
    const responses = [
      { status: "partial", session_id: "x", undo_token: "one" },
      { status: "failed" },
      null,
      { status: "undone" },
    ];
    const runtime = await fragmentRuntime("80-session-share.js", [
      "openDeleteConfirmForRow", "sessionDeleteSkipsConfirm", "showToast",
    ], {
      document: {
        body: { appendChild() {} }, querySelectorAll: () => [],
        createElement: (tag: string) => {
          const node = {
            tag, dataset: {}, removed: false, setAttribute() {}, appendChild() {},
            addEventListener(event: string, handler: () => void) { Object.assign(this, { [event]: handler }); },
            remove() { this.removed = true; },
          };
          elements.push(node);
          return node;
        },
      },
      postJson: async (path: string, args: { undo_token?: string }) => {
        requests.push(path);
        if (path === "/undo") assert.equal(args.undo_token, "one");
        return responses.shift();
      },
      window: { location: { href: "fixture" } }, codexPlusSettings: () => ({ sessionDeleteSkipConfirm: true }),
      releaseDeleteFocus() {}, sameDeletedSessionRef: () => true, isCurrentSessionRow: () => false,
      sessionRefFromRow: () => reference, codexPlusToastLimit: 3, codexPlusToastIcons: {},
      layoutCodexPlusToasts() {}, setTimeout() {}, clearTimeout() {}, codexPlusToastLifetimeMs: 10,
      refreshRecentConversationsForHost: async () => true,
    });
    await runtime.openDeleteConfirmForRow({ isConnected: true }, {}, reference, { preventDefault() {}, stopPropagation() {} });
    const undo = elements.find((node) => node.tag === "button" && node.textContent === "撤销");
    assert.ok(undo);
    for (let attempt = 0; attempt < 2; attempt++) {
      const pending = undo.click();
      assert.equal(undo.disabled, true);
      await undo.click();
      await pending;
      assert.equal(undo.disabled, false);
      assert.equal(undo.removed, false);
    }
    await undo.click();
    assert.equal(undo.removed, true);
    assert.deepEqual(requests, ["/delete", "/undo", "/undo", "/undo"]);
  });

  it("uses explicit archived IDs and refuses similar titles or stale rows", async () => {
    const requests: string[] = [];
    let host: string | null = null;
    let title = "Build";
    const row = {
      isConnected: true,
      getAttribute: (name: string) => name === "data-app-action-sidebar-thread-host-id" ? host : null,
      querySelector: () => ({ textContent: title, getAttribute: () => null }),
      querySelectorAll: () => [] as unknown[],
    };
    const runtime = await fragmentRuntime("90-action-groups.js", [
      "reactArchivedThreadFromNode", "archivedThreadFromRow", "archivedRefFromRow", "resolveArchivedThread",
    ], {
      sessionRefFromRow: () => ({ session_id: "", title: "Build UI Unarchive" }),
      postJson: async (_: string, payload: { title: string }) => {
        requests.push(payload.title);
        return { session_id: "from-title", title: "Build UI" };
      },
    });
    assert.equal((await runtime.resolveArchivedThread(row)).session_id, "");
    title = "Build UI";
    const pending = runtime.resolveArchivedThread(row);
    title = "Another";
    assert.equal((await pending).session_id, "");
    host = "ssh";
    assert.equal((await runtime.resolveArchivedThread(row)).session_id, "");
    Object.assign(row, { __reactFiber$fixture: { memoizedProps: { archivedThread: { sessionId: "native", hostId: "ssh", title } } } });
    assert.deepEqual(await runtime.resolveArchivedThread(row), { session_id: "native", host_id: "ssh", title });
    Object.assign(row, { __reactFiber$fixture: { memoizedProps: { archivedThread: { id: "other", sessionId: "native", hostId: "ssh", title } } } });
    assert.equal((await runtime.resolveArchivedThread(row)).session_id, "");
    host = null;
    title = "Build UI";
    Object.assign(row, { __reactFiber$fixture: { memoizedProps: { archivedThread: { hostId: "ssh", title } } } });
    assert.deepEqual(await runtime.resolveArchivedThread(row), { session_id: "", host_id: "ssh", title });
    host = "local";
    assert.equal((await runtime.resolveArchivedThread(row)).session_id, "");
    assert.deepEqual(requests, ["Build", "Build UI"]);
  });
});
