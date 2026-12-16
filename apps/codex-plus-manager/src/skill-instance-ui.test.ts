import assert from "node:assert/strict";
import test from "node:test";
import { collect, drawerFixture, tick, type Element } from "./skill-drawer-fixture.ts";

function row(elements: Element[], path: string) {
  const node = elements.find(item => ["article", "details"].includes(item.type) && collect(item).some(child => child.children.includes(path)));
  assert.ok(node);
  return collect(node);
}

test("independent installations retain their own source and actions", async () => {
  const matched: string[] = [];
  const updates: Array<[string, string]> = [];
  const skill = {
    id: "alpha", name: "Alpha", repoKey: "", description: "", installed: true, bundled: false,
    conflict: "多个独立安装", conflictKind: "equal-independent",
    locations: [
      { manifestPath: "C:/agents/alpha/SKILL.md", originalPath: "C:/agents/alpha", rootKind: "shared", managed: false, enabled: true, selectable: true, repoKey: "one/repo@main", repoPath: "skills/alpha" },
      { manifestPath: "C:/claude/alpha/SKILL.md", originalPath: "C:/claude/alpha", rootKind: "claude", managed: false, enabled: true, selectable: true },
      { manifestPath: "C:/codex/alpha/SKILL.md", rootKind: "codex", managed: true, enabled: true, selectable: false },
      { manifestPath: "C:/legacy/alpha/SKILL.md", originalPath: "C:/legacy/alpha", rootKind: "grok", managed: false, enabled: true, selectable: true, repoKey: "cc-switch" },
    ],
  };
  const elements = await drawerFixture().detail({
    skill, tab: "updates", onMatch: (path: string) => matched.push(path),
    onUpdate: (repo: string, path: string) => updates.push([repo, path]),
  });
  const first = row(elements, "C:/agents/alpha");
  const second = row(elements, "C:/claude/alpha");
  const legacy = row(elements, "C:/legacy/alpha");
  for (const label of ["one/repo", "main", "skills/alpha"]) {
    assert.ok(first.some(item => item.children.filter(child => typeof child === "string").join("") === label), label);
  }
  for (const local of [second, legacy]) {
    assert.ok(local.some(item => item.children.includes("关联 GitHub 仓库")));
    assert.equal(local.some(item => item.children.includes("检查更新") || item.children.includes("预览更新")), false);
  }
  first.find(item => item.children.includes("修改 GitHub 仓库关联"))!.props.onClick();
  second.find(item => item.children.includes("关联 GitHub 仓库"))!.props.onClick();
  first.find(item => item.children.includes("检查更新"))!.props.onClick();
  assert.deepEqual(matched, ["C:/agents/alpha", "C:/claude/alpha"]);
  assert.deepEqual(updates, [["one/repo@main", "C:/agents/alpha"]]);
  assert.equal(elements.filter(item => item.type === "article").length, 3, "没有可选原件的受控副本不能直接关联");
  const split = await drawerFixture().detail({
    skill: { ...skill, repoKey: "two/repo@main", repoPath: "alpha", originalDir: "C:/claude/alpha",
      conflictKind: "independent", locations: [{ ...skill.locations[1], repoKey: "two/repo@main", repoPath: "alpha", updateAvailable: true }] },
    tab: "updates", onUpdate: (repo: string, path: string) => updates.push([repo, path]),
  });
  split.find(item => item.type === "Button" && item.children.includes("预览更新"))!.props.onClick();
  assert.deepEqual(updates[1], ["two/repo@main", "C:/claude/alpha"]);
});

test("a selectable physical installation associates its exact path with or without an existing source", async () => {
  const matched: string[] = [];
  for (const [repoKey, label] of [
    ["", "关联 GitHub 仓库"],
    ["owner/repo@main", "修改 GitHub 仓库关联"],
  ]) {
    const elements = await drawerFixture().detail({
      skill: { id: "alpha", name: "Alpha", repoKey, description: "", installed: true, bundled: false,
        repoPath: repoKey ? "skills/alpha" : "", locations: [
          { manifestPath: "C:/agents/alpha/SKILL.md", originalPath: "C:/agents/alpha", rootKind: "shared",
            managed: false, enabled: true, selectable: true, repoKey },
        ] },
      tab: "updates", onMatch: (path: string) => matched.push(path),
    });
    const button = row(elements, "C:/agents/alpha").find(item => item.props["aria-label"] === label);
    assert.ok(button);
    assert.equal(button.props.disabled, false);
    assert.equal(button.props.title, label);
    assert.ok(button.children.some((item: Element) => item.type === "Edit3"));
    assert.equal(elements.filter(item => item.children.includes(label)).length, 1);
    button.props.onClick();
  }
  assert.deepEqual(matched, ["C:/agents/alpha", "C:/agents/alpha"]);
});

test("multiple association targets stay tied to their locations", async () => {
  const matched: string[] = [];
  const queries: string[] = [];
  const elements = await drawerFixture().detail({
    skill: { id: "alpha", name: "Alpha", repoKey: "", description: "", installed: true, bundled: false,
      managedSourceDir: "C:/managed/alpha", locations: [
        { manifestPath: "C:/agents/alpha/SKILL.md", originalPath: "C:/agents/alpha", rootKind: "shared",
          managed: false, enabled: true, selectable: true },
        { manifestPath: "C:/codex/alpha/SKILL.md", associationPath: "C:/managed/alpha", rootKind: "codex",
          managed: true, enabled: true },
      ] },
    tab: "updates", onMatch: (path: string, context: { searchAll?: boolean }) => (context.searchAll ? queries : matched).push(path),
  });
  elements.filter(item => item.type === "Button" && item.children.includes("关联 GitHub 仓库"))
    .forEach((item) => item.props.onClick());
  elements.filter(item => item.type === "Button" && item.children.includes("查询匹配仓库"))
    .forEach((item) => item.props.onClick());
  assert.deepEqual(matched, ["C:/agents/alpha", "C:/managed/alpha"]);
  assert.deepEqual(queries, matched);
});

test("Agent locations that share a source expose one association target", async () => {
  const matched: string[] = [];
  const elements = await drawerFixture().detail({
    skill: { id: "alpha", name: "Alpha", repoKey: "", description: "", installed: true, bundled: false,
      locations: ["shared", "claude"].map((rootKind) => ({
        manifestPath: `C:/${rootKind}/alpha/SKILL.md`, originalPath: "C:/shared/alpha",
        selectable: true, rootKind, managed: false, enabled: true,
      })) },
    tab: "updates", onMatch: (path: string) => matched.push(path),
  });
  assert.equal(elements.filter(item => item.children.includes("此来源由多个安装位置共用")).length, 1);
  assert.equal(elements.filter(item => item.children.includes("查询匹配仓库")).length, 1);
  assert.ok(elements.some(item => item.children.includes("共享 / Claude Code")));
  elements.filter(item => item.props["aria-label"] === "关联 GitHub 仓库").forEach(item => item.props.onClick());
  assert.deepEqual(matched, ["C:/shared/alpha"]);
});

test("a managed Agent copy points to the shared original alongside an independent installation", async () => {
  const matched: string[] = [];
  const shared = { repoKey: "owner/repo@main", repoPath: ".agents/skills/alpha", locations: [
    { manifestPath: "C:/shared/alpha/SKILL.md", originalPath: "C:/shared/alpha", selectable: true,
      rootKind: "shared", managed: false, enabled: true },
    { manifestPath: "C:/codex/alpha/SKILL.md", associationPath: "C:/shared/alpha",
      rootKind: "codex", managed: true, enabled: true },
  ] };
  const independent = { repoKey: "owner/repo@main", repoPath: ".claude/skills/alpha", locations: [
    { manifestPath: "C:/claude/alpha/SKILL.md", originalPath: "C:/claude/alpha", selectable: true,
      rootKind: "claude", managed: false, enabled: true },
  ] };
  const elements = await drawerFixture().detail({
    skill: { id: "alpha", name: "Alpha", repoKey: "", description: "", installed: true, bundled: false,
      locations: [...shared.locations, ...independent.locations], displayInstances: [shared, independent] },
    tab: "updates", onMatch: (path: string) => matched.push(path),
  });
  const origin = row(elements, "C:/shared/alpha");
  assert.ok(origin.some(item => item.children.includes("此来源由多个安装位置共用")));
  assert.ok(origin.some(item => item.children.includes("共享 / Codex")));
  assert.ok(origin.some(item => item.children.includes(shared.repoPath)));
  assert.ok(row(elements, "C:/claude/alpha").some(item => item.children.includes(independent.repoPath)));
  elements.filter(item => item.type === "Button" && item.children.includes("修改 GitHub 仓库关联"))
    .forEach((item) => item.props.onClick());
  assert.deepEqual(matched, ["C:/shared/alpha", "C:/claude/alpha"]);
});

test("the detail view displays the reason for an unknown location status", async () => {
  const elements = await drawerFixture().detail({
    skill: { id: "alpha", name: "Alpha", repoKey: "", description: "", installed: true, bundled: false,
      locations: [{ manifestPath: "C:/agents/alpha/SKILL.md", rootKind: "shared", managed: false,
        enabled: false, statusError: "无法确定名称规则的启用状态" }] },
  });
  const location = row(elements, "C:/agents/alpha/SKILL.md");
  assert.ok(location.some(item => item.children.includes("状态未知")));
  assert.equal(location.some(item => item.children.includes("未启用")), false);
  assert.ok(location.some(item => item.props.role === "alert" && item.children.includes("无法确定名称规则的启用状态")));
});

test("a conflicting unclaimed managed source has a path and file dates without an association action", async () => {
  const skill = { id: "alpha", name: "Alpha", repoKey: "", description: "", installed: true, bundled: false,
    conflict: "内容不同", conflictKind: "independent", managedSourceDir: "C:/managed/alpha",
    locations: [{ manifestPath: "C:/agents/alpha/SKILL.md", rootKind: "shared", managed: false, enabled: true }] };
  const source = row(await drawerFixture().detail({ skill }), "C:/managed/alpha");
  assert.ok(source.some(item => item.type === "SkillFileTimes" && item.props.rootKind === "source"));
  const updates = await drawerFixture().detail({ skill, tab: "updates" });
  assert.equal(updates.some(item => item.type === "article"), false);
});

test("details display a comparison error at its installation without inventing a modification date", async () => {
  const elements = await drawerFixture({ versions: [{ root: "claude", comparisonError: "nested link", revision: null, modifiedAtMs: null }] }).detail({
    skill: { id: "alpha", name: "Alpha", repoKey: "", description: "", installed: true, bundled: false,
      locations: [{ manifestPath: "C:/claude/alpha/SKILL.md", rootKind: "claude", managed: false, enabled: true }] },
  });
  const location = row(elements, "C:/claude/alpha/SKILL.md");
  assert.ok(location.some(item => item.props.role === "alert" && item.children.includes("无法比较：nested link")));
  assert.equal(location.some(item => item.type === "time"), false);
  assert.equal(location.find(item => item.children.includes("备份"))?.props.disabled, true);
});

test("a managed source directory is visible without a conflict", async () => {
  const matched: Array<string | undefined> = [];
  const skill = { id: "alpha", name: "Alpha", repoKey: "", description: "", installed: true, bundled: false,
    managedSourceDir: "C:/managed/alpha", locations: [
      { manifestPath: "C:/codex/alpha/SKILL.md", rootKind: "codex", managed: true, enabled: true, associationPath: "C:/managed/alpha" },
    ] };
  const source = row(await drawerFixture().detail({ skill }), "C:/managed/alpha");
  assert.ok(source.some(item => item.type === "SkillFileTimes" && item.props.rootKind === "source"));
  const elements = await drawerFixture().detail({
    skill, tab: "updates", onMatch: (path: string | undefined) => matched.push(path),
  });
  const icon = elements.find(item => item.props["aria-label"] === "关联 GitHub 仓库");
  assert.ok(icon);
  icon.props.onClick();
  assert.deepEqual(matched, ["C:/managed/alpha"]);
});

test("an unused managed source reports its status without a name conflict", async () => {
  let opened = false;
  const elements = await drawerFixture().detail({
    skill: { id: "alpha", name: "Alpha", repoKey: "", description: "", installed: true, bundled: false,
      managedSourceDir: "C:/managed/alpha", managedSourceStatus: "different",
      locations: [{ manifestPath: "C:/codex/alpha/SKILL.md", rootKind: "codex", managed: true, enabled: true }] },
    onManageSource: () => { opened = true; },
  });
  const source = row(elements, "C:/managed/alpha");
  assert.ok(source.some(item => item.children.includes("未被目录链接引用，内容与安装位置不同；启用到其他 Agent 前需处理")));
  assert.equal(elements.some((item) => item.props.role === "alert"), false);
  assert.equal(source[0].props.open, true);
  source.find(item => item.props["aria-label"] === "管理本地基准")!.props.onClick();
  assert.equal(opened, true);
});

test("different agent variants describe the managed source without hiding real conflicts", async () => {
  const locations = [
    { manifestPath: "C:/codex/alpha/SKILL.md", rootKind: "codex", managed: true, enabled: true },
    { manifestPath: "C:/claude/alpha/SKILL.md", rootKind: "claude", managed: false, enabled: true },
  ];
  for (const conflict of [null, "受控副本已修改"]) {
    const elements = await drawerFixture().detail({
      skill: { id: "alpha", name: "Alpha", repoKey: "", description: "", installed: true, bundled: false,
        managedSourceDir: "C:/managed/alpha", managedSourceStatus: "different", locations,
        displayInstances: locations.map((location) => ({ locations: [location] })), conflict },
    });
    const source = row(elements, "C:/managed/alpha");
    const text = conflict ? "未被目录链接引用，内容与安装位置不同；启用到其他 Agent 前需处理"
      : "本地基准与部分 Agent 的独立安装内容不同";
    const note = source.find(item => item.type === "small" && item.children.includes(text));
    assert.ok(note);
    assert.equal(note.props.className, conflict ? "mg-warning" : undefined);
  }
});

test("manual backup checks the selected revision and switches tabs only after success", async () => {
  const versions = [{ root: "codex", revision: "c1", version: "2.0" }, { root: "source", path: "C:/manager/alpha", revision: "s1" }];
  const skill = { id: "alpha", installed: true, locations: [{ rootKind: "codex", manifestPath: "C:/codex/alpha/SKILL.md" }] };
  for (const success of [false, true]) {
    const actions: unknown[] = [];
    const tabs: string[] = [];
    const elements = await drawerFixture({ versions }).detail({
      skill, onRun: async (action: unknown) => { actions.push(structuredClone(action)); return success; },
      onTab: (tab: string) => tabs.push(tab),
    });
    for (const path of ["C:/codex/alpha/SKILL.md", "C:/manager/alpha"]) {
      const button = row(elements, path).find(node => node.children.includes("备份"))!;
      assert.equal(button.props.disabled, false);
      button.props.onClick(); await tick();
    }
    assert.deepEqual(actions, versions.map(({ root, revision }) => ({ kind: "backup", id: "alpha", root, revision })));
    assert.deepEqual(tabs, success ? ["backups", "backups"] : []);
  }
});

test("only unified installations prompt to resolve edits and block updating divergent copies", async () => {
  const skill = { id: "alpha", installed: true, repoKey: "owner/repo@main", locations: ["codex", "claude"].map(rootKind => ({
    rootKind, repoKey: "owner/repo@main", selectable: true, manifestPath: `${rootKind}/alpha/SKILL.md`, originalPath: `${rootKind}/alpha`,
  })) };
  for (const managementMode of ["unified", "independent"]) {
    const versions = skill.locations.map(({ rootKind }, index) => ({ root: rootKind, managementMode, contentId: rootKind,
      baseline: index === 0, modifiedAtMs: 1700000000000 + index * 1000, version: `1.${index}` }));
    const elements = await drawerFixture({ versions }).detail({ skill });
    assert.ok(row(elements, "codex/alpha/SKILL.md").some(item => item.children.includes("上次同步版本")));
    assert.ok(row(elements, "claude/alpha/SKILL.md").some(item => item.type === "time" && item.props["data-latest"]));
    assert.equal(elements.some(item => item.children.includes("选择要保留的版本")), managementMode === "unified");
    const updates = await drawerFixture({ versions }).detail({ skill, tab: "updates" });
    const checks = updates.filter(item => item.children.includes("检查更新"));
    assert.equal(checks.length, 2);
    for (const button of checks) assert.equal(button.props.disabled, managementMode === "unified");
    const links = updates.filter(item => item.children.includes("修改 GitHub 仓库关联"));
    assert.equal(links.length, 2);
    for (const button of links) assert.equal(button.props.disabled, managementMode === "unified");
    const queries = updates.filter(item => item.children.includes("查询匹配仓库"));
    assert.equal(queries.length, 2);
    for (const button of queries) assert.equal(button.props.disabled, managementMode === "unified");
    assert.equal(updates.some(item => item.children.includes("仅本地管理")), managementMode === "independent");
  }
});

test("detail and backup drawers allow closing during an update but keep mutations disabled", async () => {
  const skill = { id: "alpha", installed: true, repoKey: "owner/repo@main", originalDir: "shared/alpha" };
  let closed = 0;
  const onClose = () => closed++;
  const detail = await drawerFixture().detail({ skill, tab: "updates", busy: true, onClose });
  const backups = await drawerFixture().mount("SkillBackupsDrawer", { backups: [], busy: true, onClose });
  for (const drawer of [detail, backups]) {
    assert.ok(!drawer[0].props.closeDisabled);
    drawer[0].props.onClose();
  }
  assert.equal(closed, 2);
  for (const label of ["检查更新", "查询匹配仓库", "修改 GitHub 仓库关联"]) {
    assert.equal(detail.find(item => item.children.includes(label))?.props.disabled, true);
  }
  const actions = drawerFixture().render("SkillBackupList", { backups: [{ id: "alpha", skillId: "alpha", backedUpAt: "2026-01-01" }], busy: true });
  assert.equal(actions.find(item => item.children.includes("恢复到…"))?.props.disabled, true);
  assert.equal(actions.find(item => item.props.title === "删除备份")?.props.disabled, true);
});

test("overview-only detail shows verification instead of reporting empty locations and backups", async () => {
  const skill = { id: "alpha", installed: true };
  for (const tab of ["versions", "updates", "backups"]) {
    let reads = 0;
    const elements = await drawerFixture({ invoke: async () => { reads++; return []; } }).detail({ skill, tab, verifying: true, busy: true });
    assert.equal(reads, 0);
    assert.ok(elements.some(item => item.props.role === "status" && item.children.includes("正在核对安装位置、更新来源和备份…")));
    assert.equal(elements.some(item => item.children.includes("暂无 Skill 备份。") || item.children.includes("没有可单独关联的安装位置。")), false);
    assert.equal(elements.some(item => item.type === "span" && item.children.includes(0)), false);
  }
});

test("the baseline is collapsed when identical and expanded for same-number file edits", async () => {
  const skill = { id: "alpha", installed: true, managedSourceDir: "manager/alpha",
    locations: [{ rootKind: "codex", manifestPath: "codex/alpha/SKILL.md" }] };
  for (const changed of [false, true]) {
    const versions = [{ root: "source", managementMode: "unified", version: "1.0", contentId: "old", baseline: true },
      { root: "codex", managementMode: "unified", version: "1.0", contentId: changed ? "edit" : "old", baseline: !changed }];
    const elements = await drawerFixture({ versions }).detail({ skill });
    const source = row(elements, "manager/alpha");
    assert.equal(source[0].props.open, changed);
    assert.ok(source.some(item => item.type === "summary" && item.children.includes("本地基准")));
    assert.equal(elements.some(item => item.children.includes("版本号相同，文件内容不同")), changed);
    assert.equal(elements.some(item => item.children.includes("选择要保留的版本")), changed);
  }
});

test("default unification waits for approval, preserves a sole binding, and routes to the primary location", async () => {
  const original = "\\\\?\\C:\\agents\\alpha";
  const skill = { id: "alpha", installed: true, locations: [
    { rootKind: "codex", manifestPath: "C:/codex/alpha/SKILL.md", originalPath: "C:/codex/alpha", selectable: true, repoKey: "owner/repo@main", repoPath: "alpha" },
    { rootKind: "shared", manifestPath: "C:/agents/alpha/SKILL.md", originalPath: original, selectable: true },
  ] };
  const versions = skill.locations.map(({ rootKind, repoKey, repoPath, originalPath }) => ({
    root: rootKind, path: originalPath, revision: `${rootKind}-1`, contentId: "same", repoKey: repoKey || "", repoPath: repoPath || "",
    managementMode: "unified", defaultUnified: true, canSeparate: true,
  }));
  const actions: unknown[] = [];
  const local = await drawerFixture({ versions }).detail({ skill, onRun: async (action: unknown) => {
    actions.push(structuredClone(action)); return true;
  } });
  assert.deepEqual(actions, []);
  local.find(item => item.children.includes("建立同步基准"))!.props.onClick();
  await tick();
  assert.deepEqual(actions, [{ kind: "unify", id: "alpha", root: "codex", revisions: { codex: "codex-1", shared: "shared-1" } }]);
  for (const outcome of ["cancel", "failed", "update", "match", "search"]) {
    const calls: unknown[] = [];
    const elements = await drawerFixture({ versions, confirm: async message => {
      assert.ok(message.includes("owner/repo@main / alpha"));
      calls.push("confirm");
      return outcome !== "cancel";
    } }).detail({
      skill, tab: "updates",
      onRun: async (action: any) => { calls.push(structuredClone(action)); return outcome !== "failed"; },
      onUpdate: (repo: string, path: string) => calls.push([repo, path]),
      onMatch: (path: string, context: any) => calls.push([context.currentRepoKey, path, !!context.searchAll]),
    });
    assert.deepEqual(calls, []);
    assert.equal(elements.filter(node => node.type === "article").length, 1);
    const label = outcome === "match" ? "修改 GitHub 仓库关联" : outcome === "update" ? "检查更新" : "查询匹配仓库";
    elements.find(item => item.children.includes(label))!.props.onClick();
    await tick();
    const expected: unknown[] = ["confirm"];
    if (outcome !== "cancel") expected.push({ kind: "unify", id: "alpha", root: "codex", revisions: { codex: "codex-1", shared: "shared-1" } });
    if (outcome === "update") expected.push(["owner/repo@main", original]);
    if (outcome === "match" || outcome === "search") expected.push(["owner/repo@main", original, outcome === "search"]);
    assert.deepEqual(calls, expected);
  }
});

test("a single default install binds directly and an explicit independent install can opt into unified mode", async () => {
  const skill = { id: "alpha", installed: true, locations: [
    { rootKind: "codex", manifestPath: "codex/alpha/SKILL.md", originalPath: "codex/alpha", selectable: true },
  ] };
  const version = { root: "codex", path: "codex/alpha", contentId: "same", revision: "c1", managementMode: "unified", defaultUnified: true };
  const calls: unknown[] = [];
  const local = await drawerFixture({ versions: [version] }).detail({ skill, onMatch: (path: string) => calls.push(path) });
  assert.equal(local.find(node => node.children.includes("统一管理"))!.props["aria-pressed"], true);
  local.find(node => node.children.includes("关联 GitHub 仓库"))!.props.onClick();
  assert.deepEqual(calls, ["codex/alpha"]);
  const separate = await drawerFixture({ versions: [{ ...version, managementMode: "independent", defaultUnified: false }] })
    .detail({ skill, onRun: async (action: any) => { calls.push(structuredClone(action)); return true; } });
  separate.find(node => node.children.includes("统一管理"))!.props.onClick(); await tick();
  assert.deepEqual(calls[1], { kind: "unify", id: "alpha", root: "codex", revisions: { codex: "c1" } });
});

test("an unbound copy never borrows a different path's update source", async () => {
  const skill = { id: "alpha", installed: true, repoKey: "owner/repo@main", originalDir: "codex/alpha",
    updateAvailable: true, locations: ["codex", "claude"].map(rootKind => ({
      rootKind, selectable: true, manifestPath: `${rootKind}/alpha/SKILL.md`, originalPath: `${rootKind}/alpha`,
    })) };
  const updates = await drawerFixture().detail({ skill, tab: "updates" });
  assert.ok(row(updates, "codex/alpha").some(item => item.children.includes("预览更新")));
  assert.ok(row(updates, "claude/alpha").some(item => item.children.includes("关联 GitHub 仓库")));
  assert.equal(row(updates, "claude/alpha").some(item => item.children.includes("预览更新")), false);
});

test("update preview separates managed copies, following paths and skipped locations", async () => {
  const calls: Array<{ command: string; args: any }> = [];
  const executions: [string, boolean][] = [];
  const prompts: string[] = [];
  const fixture = drawerFixture({
    confirm: async message => { prompts.push(message); return prompts.length > 1; },
    invoke: async (command: string, args: any) => {
      calls.push({ command, args });
      return { status: "ok", message: "", previewId: "confirmed-preview", repoKey: args.repoKey, repoPath: "alpha",
        targetPath: args.localPath, currentHash: "old", nextHash: "new", currentVersion: "1.0", nextVersion: "2.0", localChanges: true, conflicts: [],
        managedPaths: ["C:/codex/alpha"], followedPaths: ["C:/gemini/alpha"], skippedPaths: ["C:/claude/alpha"] };
    },
  });
  const props = { id: "alpha", repoKey: "one/repo@main", localPath: "C:/agents/alpha", onClose: () => {},
    onQueue: (request: Promise<{ previewId: string }>, reviewed: boolean) => {
      void request.then(result => executions.push([result.previewId, reviewed]));
      return true;
    } };
  const elements = await fixture.mount("SkillInPlaceUpdateDrawer", props);
  assert.equal(elements[0].props.title, "预览更新");
  for (const label of ["1.0", "2.0"]) assert.ok(elements.some(item => item.type === "strong" && item.children.includes(label)));
  assert.equal(calls[0].command, "preview_skill_in_place_update");
  assert.equal(calls[0].args.localPath, "C:/agents/alpha");
  assert.ok(elements.some((item) => item.type === "strong" && item.children.includes("将同步的受控副本")));
  assert.ok(elements.some((item) => item.type === "strong" && item.children.includes("将随原件或受控副本更新的路径")));
  assert.ok(elements.some((item) => item.type === "li" && item.children.includes("C:/gemini/alpha")));
  assert.ok(elements.some((item) => item.type === "strong" && item.children.includes("独立或归属未确认的安装，保持不变")));
  const confirm = elements.find(item => item.type === "button" && item.children.includes("备份并更新"));
  assert.ok(confirm);
  assert.equal(confirm.props.disabled, false);
  confirm.props.onClick(); await tick();
  assert.ok(prompts[0].includes(props.localPath));
  assert.equal(executions.length, 0);
  confirm.props.onClick(); await tick();
  assert.deepEqual(executions, [["confirmed-preview", true]]);
  assert.equal(calls.length, 1);
});

test("identical and conflicting previews cannot execute an update", async () => {
  for (const identical of [true, false]) {
    const fixture = drawerFixture({ invoke: async () => ({ status: "ok", identical, conflicts: identical ? [] : ["conflict"] }) });
    const elements = await fixture.mount("SkillInPlaceUpdateDrawer", { id: "alpha" });
    assert.equal(elements.some(item => item.children.includes("备份并更新") && !item.props.disabled), false);
    assert.ok(elements.some(item => item.children.includes(identical ? "本地文件与仓库一致，无需更新。" : "存在冲突，无法更新")));
  }
});
