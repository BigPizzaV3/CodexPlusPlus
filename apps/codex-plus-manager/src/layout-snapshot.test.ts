import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import { diagnosticFacts } from "./log-view-model.ts";

const script = readFileSync(new URL("../src-tauri/src/layout_snapshot.js", import.meta.url), "utf8");

function sample() {
  const child = {};
  const element = () => ({
    get textContent() { throw Error("must not read messages or filenames"); },
    closest: (_selector: string): object | null => null,
    getBoundingClientRect: () => ({ left: 20, top: 60, right: 120, bottom: 88, width: 100, height: 28 }),
    checkVisibility: () => true,
    contains: (hit: object) => hit === child,
  });
  const button = element();
  const portal = { closest: (): object | null => null, querySelectorAll: () => [button] };
  const nodes = new Map<string, unknown[]>([["[data-above-composer-portal]", [portal]],
    ["aside.app-shell-left-panel nav:not([data-app-navigation-rail])", [element()]]]);
  const document = {
    querySelectorAll: (selector: string) => nodes.get(selector) ?? [],
    elementFromPoint(x: number, y: number): object { assert.equal(x, 70); assert.equal(y, 74); return child; },
  };
  const inspect = () => vm.runInNewContext(script, { document, innerWidth: 800, innerHeight: 600 });
  return { button, portal, nodes, document, inspect };
}

test("manual layout check distinguishes missing, invisible and obstructed native controls", () => {
  const h = sample();
  assert.equal(h.inspect().shell, "classic");
  assert.equal(h.inspect().changeIndicator, "visible");
  h.nodes.set("nav[data-app-navigation-rail]", [h.button]);
  assert.equal(h.inspect().shell, "rail");
  h.document.elementFromPoint = () => ({});
  assert.equal(h.inspect().changeIndicator, "obstructed");
  h.button.checkVisibility = () => false;
  assert.equal(h.inspect().changeIndicator, "hidden");
  h.portal.querySelectorAll = () => [];
  assert.equal(h.inspect().changeIndicator, "notDetected");
  h.portal.closest = () => ({});
  assert.equal(h.inspect().changeIndicator, "noPortal");
});

test("diagnostics distinguishes a covered composer from an unavailable or inactive window", () => {
  const facts = (codexLayout: unknown) => diagnosticFacts(JSON.stringify({ codexLayout }));
  assert.deepEqual(facts(undefined), []);
  assert.equal(facts({ status: "unavailable" }).length, 1);
  const layout = sample().inspect();
  assert.equal(facts(layout)[0].status, "经典宽侧栏");
  assert.equal(facts(layout)[1].tone, "ok");
  assert.match(facts({ ...layout, settingsOpen: true })[1].status ?? "", /退出/);
  assert.match(facts({ ...layout, changeIndicator: "obstructed" })[1].status ?? "", /遮挡/);
  assert.match(facts({ ...layout, changeIndicator: "notDetected" })[1].status ?? "", /修改文件期间/);
});
