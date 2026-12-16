import assert from "node:assert/strict";
import test from "node:test";
import { drawerFixture, tick } from "./skill-drawer-fixture.ts";

const id = "bundle-tool";
const link = { id, package: "project-tools", kind: "npm", mcpId: "local-alias", autoCheck: true };
const info = { ...link, root: "codex", entry: "test/tools.mjs", enabled: true, aligned: true,
  version: "6.9.0", skillVersion: "49", revision: "before", targets: { codex: "home/skills/tool" }, independent: ["custom/tool"] };

test("installer checks share one request and a confirmed job outlives the drawer", async () => {
  const calls: string[] = [];
  let complete!: () => void;
  let refreshed = 0;
  const notices: string[] = [];
  const ui = drawerFixture({ invoke: async (cmd, args) => {
    if (cmd === "list_skill_installers") return [link];
    calls.push(cmd);
    if (cmd === "inspect_skill_installer") return info;
    if (cmd === "check_skill_installer") return "6.10.0";
    assert.equal(cmd, "apply_skill_installer");
    assert.deepEqual({ ...args.request }, { id, root: "codex", revision: "before", version: "6.10.0", rollback: false });
    return new Promise(resolve => { complete = () => resolve({ ...info, revision: "after", version: "6.10.0", previousVersion: "6.9.0" }); });
  } });
  const view = () => ui.installers((...args) => notices.push(args.join(" ")), () => refreshed++);
  await view().installers.discover();
  await view().installers.discover();
  await tick();
  assert.equal(view().installers.byMcp.get("local-alias"), id);
  view().installers.open(id);
  assert.equal(view().drawer.props.state.available, true);
  view().drawer.props.onApply(false);
  await tick();
  view().drawer.props.onClose();
  assert.equal(view().drawer, null);
  assert.equal(view().installers.states[id].phase, "updating");
  complete();
  await tick();
  assert.deepEqual(calls, ["inspect_skill_installer", "check_skill_installer", "apply_skill_installer"]);
  assert.equal(refreshed, 1);
  assert.equal(view().installers.states[id].info.previousVersion, "6.9.0");
  assert.equal(view().installers.states[id].available, false);
  assert.match(notices[0], /6\.10\.0 ok/);
});

test("a missing installer leaves a same-named local skill on its GitHub route", async () => {
  const ui = drawerFixture({ invoke: async cmd => { assert.equal(cmd, "list_skill_installers"); return []; } });
  const view = () => ui.installers(assert.fail, assert.fail);
  await view().installers.discover();
  await tick();
  assert.equal(view().installers.states[id], undefined);
  assert.equal(view().installers.byMcp.size, 0);
});

test("unknown packages need opt-in for background checks and a rebind never inherits consent", async () => {
  let bundle = { ...info, autoCheck: false };
  const requested: string[] = [];
  const ui = drawerFixture({ invoke: async (cmd, args) => {
    if (cmd === "list_skill_installers") return [bundle];
    if (cmd === "inspect_skill_installer") return bundle;
    assert.equal(cmd, "check_skill_installer");
    assert.equal(args.revision, bundle.revision);
    requested.push(bundle.package);
    return "7.0.1";
  } });
  const view = () => ui.installers(assert.fail, assert.fail);
  await view().installers.discover();
  await tick();
  view().installers.open(id);
  assert.deepEqual(requested, []);
  const panel = ui.render("InstallerDrawer", view().drawer.props);
  panel.find(n => n.props.type === "checkbox")!.props.onChange({ currentTarget: { checked: true } });
  await tick();
  assert.equal(view().installers.states[id].available, true);
  await view().installers.discover(true);
  await tick();
  bundle = { ...bundle, package: "different-package", mcpId: "new-alias" };
  await view().installers.discover();
  await tick();
  assert.deepEqual(requested, ["project-tools", "project-tools"]);
  assert.equal(view().installers.byMcp.has("local-alias"), false);
  assert.equal(view().installers.states[id].latest, undefined);
});

test("disappearing associations invalidate late checks; ambiguous matches stay local", async () => {
  let found: object[] = [link];
  let resolve!: (version: string) => void;
  const ui = drawerFixture({ invoke: async cmd => {
    if (cmd === "list_skill_installers") return found;
    if (cmd === "inspect_skill_installer") return info;
    if (cmd === "check_skill_installer") return new Promise(done => { resolve = done; });
    throw new Error(cmd);
  } });
  const view = () => ui.installers(assert.fail, assert.fail);
  await view().installers.discover();
  await tick();
  found = [];
  await view().installers.discover();
  resolve("10.0.0");
  await tick();
  assert.equal(view().installers.states[id], undefined);
  found = [link, { ...link, mcpId: "second" }].map(item => ({ ...item, issue: "ambiguous" }));
  await view().installers.discover();
  assert.equal(view().installers.byMcp.size, 2);
  assert.equal(view().installers.states[id].error, "ambiguous");
});

test("manual check confirms only the package currently displayed", async () => {
  let bundle = { ...info, autoCheck: false };
  const requests: string[] = [];
  const ui = drawerFixture({ invoke: async cmd => {
    if (cmd === "list_skill_installers") return [bundle];
    if (cmd === "inspect_skill_installer") return bundle;
    assert.equal(cmd, "check_skill_installer");
    requests.push(bundle.package);
    return "7.0.0";
  } });
  const view = () => ui.installers(assert.fail, assert.fail);
  await view().installers.discover();
  await tick();
  view().installers.open(id);
  bundle = { ...bundle, package: "new-package", revision: "after" };
  view().drawer.props.onRefresh();
  await tick();
  assert.deepEqual(requests, []);
  assert.equal(view().drawer.props.state.info.package, "new-package");
  view().drawer.props.onRefresh();
  await tick();
  assert.deepEqual(requests, ["new-package"]);
});

test("a late release error cannot overwrite a completed offline rollback", async () => {
  let fail!: () => void;
  const ui = drawerFixture({ invoke: async (cmd, args) => {
    if (cmd === "inspect_skill_installer") return { ...info, previousVersion: "6.8.0" };
    if (cmd === "check_skill_installer") return new Promise((_, reject) => { fail = () => reject(new Error("offline")); });
    assert.equal(args.request.rollback, true);
    return { ...info, version: "6.8.0" };
  } });
  const view = () => ui.installers(() => {}, () => {});
  view().installers.open(id);
  await tick();
  view().drawer.props.onApply(true);
  await tick();
  fail();
  await tick();
  assert.equal(view().drawer.props.state.info.version, "6.8.0");
  assert.equal(view().drawer.props.state.error, undefined);
});
