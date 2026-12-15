import assert from "node:assert/strict";
import test from "node:test";
import { collect, drawerFixture, tick } from "./skill-drawer-fixture.ts";

const healthy = { root: "codex", path: "C:/codex/alpha", revision: "current", modifiedAtMs: 1_700_000_000_000, comparisonError: null, linked: false, managed: true };
const broken = { root: "claude", path: "C:/claude/alpha", revision: null, modifiedAtMs: null, comparisonError: "nested link", linked: false, managed: false };
const roots = { codex: "C:/codex", claude: "C:/claude", grok: "C:\\grok", shared: "C:/agents" };

async function picker(mode: string, versions: object[] = [healthy, broken], accept = true, success = true) {
  const actions: any[] = [];
  const prompts: string[] = [];
  let closed = false;
  const fixture = drawerFixture({ versions, confirm: async message => { prompts.push(message); return accept; } });
  const elements = await fixture.mount("SkillVersionPicker", {
    task: { id: "alpha", mode, agent: "grok", backup: "snapshot", date: "today", version: "v1" },
    roots, onClose: () => { closed = true; },
    onRun: async (action: any) => { actions.push(structuredClone(action)); return success; },
  });
  const byPath = (path: string) => elements.find(node => node.type === "button" && collect(node).some(child => child.children.includes(path)))!;
  return { elements, actions, prompts, byPath, closed: () => closed };
}

test("a comparison error stays visible while another version can be enabled", async () => {
  const { byPath, actions } = await picker("enable");
  const bad = byPath(broken.path);
  assert.equal(bad.props.disabled, true);
  assert.ok(collect(bad).some(node => node.props.role === "alert" && node.children.includes("无法比较：nested link")));
  assert.equal(collect(bad).some(node => node.type === "time"), false);
  const good = byPath(healthy.path);
  assert.equal(good.props.disabled, false);
  await good.props.onClick();
  assert.equal(actions[0].revision, "current");
  assert.equal(actions[0].root, "codex");
});

test("conflict resolution stays blocked when any version cannot be compared", async () => {
  for (const versions of [[healthy, broken], [healthy, { ...broken, root: "source" }]]) {
    const { elements, actions } = await picker("resolve", versions);
    assert.ok(elements.filter(node => node.type === "button").every(node => node.props.disabled));
    assert.ok(elements.some(node => node.props.role === "alert" && node.children.includes("部分安装位置无法比较，请先处理后重试。")));
    assert.equal(actions.length, 0);
  }
});

test("a healthy local version can be retained without hiding an unrelated comparison error", async () => {
  const { byPath, actions } = await picker("local");
  const good = byPath(healthy.path);
  assert.equal(good.props.disabled, false);
  await good.props.onClick();
  await tick();
  assert.equal(actions[0].kind, "keepLocal");
  assert.equal(actions[0].revisions.codex, "current");
});

test("resolution shows the saved baseline, dates and source and checks every revision before unifying", async () => {
  const versions = [{ ...healthy, version: "2.0", repoKey: "owner/repo@main", repoPath: "skills/alpha", canSeparate: true },
    { ...healthy, root: "source", path: "C:/manager/alpha", revision: "old", baseline: true, modifiedAtMs: healthy.modifiedAtMs - 10000 }];
  const ui = await picker("resolve", versions);
  assert.ok(collect(ui.byPath(versions[1].path)).some(node => node.children.includes("上次同步版本")));
  assert.deepEqual(ui.elements.filter(node => node.type === "time").map(node => node.children[0]),
    versions.map(row => new Date(row.modifiedAtMs).toLocaleString()));
  assert.deepEqual(ui.elements.filter(node => node.type === "SkillFileTimes").map(node => node.props.rootKind), ["codex", "source"]);
  ui.byPath(healthy.path).props.onClick(); await tick();
  assert.match(ui.prompts[0], /覆盖前自动备份/);
  assert.ok(ui.prompts[0].includes("owner/repo@main / skills/alpha"));
  assert.ok(ui.prompts[0].includes(versions[1].path));
  const revisions = { codex: "current", source: "old" };
  assert.deepEqual(ui.actions, [{ kind: "unify", id: "alpha", root: "codex", revisions }]);
  assert.equal(ui.closed(), true);
  const independent = await picker("resolve", versions);
  independent.elements.find(node => node.children.includes("保留各位置的版本"))!.props.onClick(); await tick();
  assert.deepEqual(independent.actions, [{ kind: "separate", id: "alpha", revisions }]);
});

test("identical choices skip selection without losing a binding, but unification still requires consent", async () => {
  const versions = [{ ...healthy, contentId: "same", repoKey: "", repoPath: "" },
    { ...healthy, root: "claude", path: "C:/claude/alpha", revision: "other", contentId: "same", repoKey: "owner/repo@main", repoPath: "alpha" }];
  const enable = await picker("enable", versions);
  assert.deepEqual(enable.actions, [{ kind: "enable", id: "alpha", root: "claude", revision: "other", agent: "grok" }]);
  assert.equal(enable.closed(), true);
  const cancel = await picker("resolve", versions, false);
  assert.equal(cancel.prompts.length, 1);
  assert.deepEqual(cancel.actions, []);
  assert.equal(cancel.closed(), true);
  const confirmed = await picker("resolve", versions);
  assert.deepEqual(confirmed.actions, [{ kind: "unify", id: "alpha", root: "claude", revisions: { codex: "current", claude: "other" } }]);
});

test("same labels do not conceal divergent files or distinct repository paths", async () => {
  const current = { ...healthy, version: "1.0", contentId: "new", repoKey: "owner/repo@main", repoPath: "alpha" };
  for (const [other, warning] of [
    [{ ...current, root: "source", contentId: "old", baseline: true }, "版本号相同，文件内容不同"],
    [{ ...current, root: "claude", repoPath: "other/alpha" }, "内容一致，更新来源不同"],
  ] as const) {
    const ui = await picker("resolve", [current, other]);
    assert.equal(ui.prompts.length, 0);
    assert.equal(ui.actions.length, 0);
    assert.ok(ui.elements.some(node => node.children.includes(warning)));
    assert.equal(ui.elements.filter(node => node.type === "button").length, 2);
  }
});

test("targeted restore checks the chosen revision and never overwrites a link or unreadable directory", async () => {
  const ui = await picker("restore", [healthy, broken, { ...healthy, root: "shared", path: "C:/agents/alpha", linked: true }]);
  assert.equal(ui.byPath("C:/agents/alpha").props.disabled, true);
  assert.equal(ui.byPath(broken.path).props.disabled, true);
  assert.equal(ui.byPath(healthy.path).props.disabled, false);
  await ui.byPath(healthy.path).props.onClick();
  assert.match(ui.prompts[0], /先备份.*保留当前位置的更新来源/);
  assert.ok(ui.prompts[0].includes(healthy.path));
  assert.deepEqual(ui.actions, [{ kind: "restoreTo", backup: "snapshot", root: "codex", revision: "current" }]);
  assert.equal(ui.closed(), true);
  const fresh = await picker("restore", []);
  await fresh.byPath("C:\\grok\\alpha").props.onClick();
  assert.match(fresh.prompts[0], /创建一份本地副本/);
  assert.deepEqual(fresh.actions, [{ kind: "restoreTo", backup: "snapshot", root: "grok", revision: null }]);
});

test("a cancelled or failed restore leaves the picker open and a failed scan cannot offer new targets", async () => {
  for (const accept of [false, true]) {
    const ui = await picker("restore", [healthy], accept, false);
    await ui.byPath(healthy.path).props.onClick();
    assert.equal(ui.actions.length, accept ? 1 : 0);
    assert.equal(ui.closed(), false);
  }
  const fixture = drawerFixture({ invoke: async () => { throw new Error("scan failed"); } });
  const elements = await fixture.mount("SkillVersionPicker", { task: { id: "alpha", mode: "restore", date: "today" }, roots });
  assert.ok(elements.some(node => node.props.role === "alert" && node.children.includes("Error: scan failed")));
  assert.equal(elements.some(node => node.children.includes("新建副本")), false);
});
