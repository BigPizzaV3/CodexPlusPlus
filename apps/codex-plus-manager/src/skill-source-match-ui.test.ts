import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { discardSkillSourceScan, getSkillSourceScan, skillSourceRepoKey as keyOfRepo } from "./skill-source-scan.ts";
import { resolveSkillSource } from "./skill-repository.ts";

type Element = { type: any; props: Record<string, any>; children: any[] };

const source = readFileSync(new URL("./SkillSourceMatchDrawer.tsx", import.meta.url), "utf8");
const file = ts.createSourceFile("SkillSourceMatchDrawer.tsx", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
const nodes = file.statements.filter((node) =>
  ts.isFunctionDeclaration(node) && node.name?.text === "SkillSourceMatchDrawer"
  || ts.isVariableStatement(node) && node.declarationList.declarations.some((item) =>
    ts.isIdentifier(item.name) && ["keyOfRepo", "keyOfCandidate", "evidenceLabel"].includes(item.name.text)));
const code = ts.transpileModule(nodes.map((node) => node.getText(file)).join("\n"), {
  compilerOptions: { jsx: ts.JsxEmit.React, jsxFactory: "jsx", jsxFragmentFactory: "fragment", module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
}).outputText;
const tick = () => new Promise<void>((resolve) => setImmediate(resolve));

test("batch discovery exposes local evidence and submits only preview-bound choices", async () => {
  const slots: any[] = [];
  const effects: Array<() => void> = [];
  const calls: Array<{ command: string; args: any }> = [];
  const selections: any[] = [];
  let cursor = 0;
  let elements: Element[] = [];
  let closed = false;
  const context: Record<string, any> = {
    exports: {}, jsx: (type: any, props: any, ...children: any[]) => ({ type, props: props || {}, children }),
    fragment: "fragment",
    useState: (initial: any) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = typeof initial === "function" ? initial() : initial;
      return [slots[index], (value: any) => { slots[index] = typeof value === "function" ? value(slots[index]) : value; }];
    },
    useEffect: (run: () => void, deps: any[]) => {
      const index = cursor++;
      const previous = slots[index] as any[] | undefined;
      if (!previous || deps.some((value, position) => !Object.is(value, previous[position]))) effects.push(run);
      slots[index] = deps;
    },
    useMemo: (run: () => any) => run(),
    useRef: (value: any) => { const index = cursor++; return slots[index] ??= { current: value }; },
    t: (value: string) => value,
    tf: (value: string, args: any[]) => value.replace(/\{(\d+)\}/g, (_, index) => String(args[Number(index)])),
    invoke: async (command: string, args: any) => {
      calls.push({ command, args });
      if (command === "discover_skill_source_evidence") return {
        status: "ok", message: "", evidence: args.id === "alpha"
          ? [{ repo: "owner/alpha", kind: "lock", path: "skills-lock.json" }]
          : [{ repo: "owner/beta", kind: "script-link", path: "start.ps1" }],
      };
      assert.equal(command, "find_skill_repository_matches");
      return { status: "ok", message: "", previewId: "preview-one", warnings: [], manualCandidates: [],
        matches: [{ localId: "alpha", localName: "Alpha", repoKey: "owner/alpha@main",
          repoPath: "skills/alpha", remoteName: "Alpha", exact: true, localHash: "hidden-local",
          snapshot: "hidden-snapshot", remoteHash: "hidden-remote" }] };
    },
    CxSearch: "CxSearch",
    AppSelect: "AppSelect", SkillRepoUrlInput: "SkillRepoUrlInput", ManagementDrawer: "ManagementDrawer", Pause: "Pause", Play: "Play", Plus: "Plus", RefreshCw: "RefreshCw", Search: "Search",
    discardSkillSourceScan, getSkillSourceScan, keyOfRepo,
  };
  vm.createContext(context);
  vm.runInContext(code, context);
  const collect = (node: any) => {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) { node.forEach(collect); return; }
    elements.push(node);
    node.children?.forEach(collect);
    if (node.props?.footer) collect(node.props.footer);
  };
  const props = {
    repos: [{ owner: "owner", name: "alpha", branch: "main", subdir: "", enabled: true }],
    localSkillIds: ["alpha", "beta", "alpha"],
    onClose: () => { closed = true; },
    onAddRepo: async () => null,
    onApply: async (items: any[]) => { selections.push(...items); return { status: "ok", message: "" }; },
  };
  const render = () => {
    cursor = 0; elements = []; effects.length = 0;
    collect(context.exports.SkillSourceMatchDrawer(props));
    effects.splice(0).forEach((run) => run());
  };
  render();
  await tick();
  await tick();
  render();
  assert.deepEqual(calls.filter((call) => call.command === "discover_skill_source_evidence").map((call) => call.args.id),
    ["alpha", "beta"]);
  assert.ok(elements.some((node) => node.type === "small" && node.children.includes("alpha · 锁文件")));
  assert.ok(elements.some((node) => node.type === "small" && node.children.includes("beta · 脚本中的链接")));

  const search = (value: string) => {
    const field = elements.find((node) => node.type === "CxSearch");
    assert.ok(field);
    field.props.onQuery(value);
    render();
  };
  search("unknown");
  assert.ok(elements.some((node) => node.props.role === "status" && node.children.includes("没有匹配的来源")));
  search("alpha");
  const checkbox = elements.find((node) => node.type === "input" && node.props.type === "checkbox");
  assert.ok(checkbox);
  checkbox.props.onChange({ currentTarget: { checked: true } });
  render();
  search("unknown");
  assert.ok(elements.some((node) => node.type === "input" && node.props.type === "checkbox" && node.props.checked));
  const confirm = elements.find((node) => node.type === "button" && node.children.includes("关联所选 1 项"));
  assert.ok(confirm);
  assert.equal(confirm.props.disabled, false);
  await confirm.props.onClick();
  await tick();
  assert.deepEqual(JSON.parse(JSON.stringify(selections)), [{
    previewId: "preview-one", localId: "alpha", repoKey: "owner/alpha@main", repoPath: "skills/alpha",
  }]);
  assert.equal(closed, true);
});

test("single-skill matching queries the requested repositories and binds only the selected installation", async () => {
  for (const { localPath, currentRepoKey, currentRepoPath, single, searchAll, empty } of [
    { localPath: "C:/agents/alpha", currentRepoKey: undefined, currentRepoPath: undefined, single: false },
    { localPath: undefined, currentRepoKey: undefined, currentRepoPath: undefined, single: false },
    { localPath: "C:/claude/alpha", currentRepoKey: "owner/repo@main", currentRepoPath: ".codex/skills/alpha", single: false },
    { localPath: "C:/grok/alpha", currentRepoKey: undefined, currentRepoPath: undefined, single: true },
    { localPath: "C:/codex/alpha", currentRepoKey: "owner/first@dev", currentRepoPath: "old/alpha", single: false, searchAll: true },
    { localPath: "C:/shared/alpha", currentRepoKey: undefined, currentRepoPath: undefined, single: true, searchAll: true },
    { localPath: "C:/empty/alpha", currentRepoKey: undefined, currentRepoPath: undefined, single: true, searchAll: true, empty: true },
  ]) {
  const slots: any[] = [];
  const effects: Array<() => void> = [];
  const calls: Array<{ command: string; args: any }> = [];
  const selections: any[] = [];
  let cursor = 0;
  let elements: Element[] = [];
  const context: Record<string, any> = {
    exports: {}, jsx: (type: any, props: any, ...children: any[]) => ({ type, props: props || {}, children }),
    fragment: "fragment",
    useState: (initial: any) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = typeof initial === "function" ? initial() : initial;
      return [slots[index], (value: any) => { slots[index] = typeof value === "function" ? value(slots[index]) : value; }];
    },
    useEffect: (run: () => void, deps: any[]) => {
      const index = cursor++;
      const previous = slots[index] as any[] | undefined;
      if (!previous || deps.some((value, position) => !Object.is(value, previous[position]))) effects.push(run);
      slots[index] = deps;
    },
    useMemo: (run: () => any) => run(),
    useRef: (value: any) => { const index = cursor++; return slots[index] ??= { current: value }; },
    t: (value: string) => value,
    tf: (value: string, args: any[]) => value.replace(/\{(\d+)\}/g, (_, index) => String(args[Number(index)])),
    invoke: async (command: string, args: any) => {
      calls.push({ command, args });
      if (command === "discover_skill_source_evidence") return { status: "ok", message: "", evidence: [] };
      if (args.repoKey === "owner/first@dev") return { status: "ok", message: "", previewId: "old-preview", warnings: [],
        matches: [{ localId: "alpha", localName: "alpha", repoKey: args.repoKey, repoPath: "old/alpha", remoteName: "alpha", exact: false }] };
      return { status: "ok", message: "", previewId: "instance-preview", warnings: [],
        manualCandidates: [{ localId: "alpha", localName: "alpha", repoKey: "owner/aaa@main",
          repoPath: "skills/unrelated", remoteName: "unrelated", exact: false, localPaths: ["C:/agents/other"] }],
        matches: [
          ...single ? [] : [{ localId: "alpha", localName: "alpha", repoKey: "owner/repo@main",
            repoPath: ".agents/skills/alpha", remoteName: "alpha", exact: true, localPaths: ["C:/agents/other"] }],
          { localId: "alpha", localName: "alpha", repoKey: "owner/repo@main",
            repoPath: ".codex/skills/alpha", remoteName: "alpha", exact: false, localPaths: ["C:/agents/other"] }] };
    },
    CxSearch: "CxSearch",
    AppSelect: "AppSelect", SkillRepoUrlInput: "SkillRepoUrlInput", ManagementDrawer: "ManagementDrawer", Pause: "Pause", Play: "Play", Plus: "Plus", RefreshCw: "RefreshCw", Search: "Search",
    discardSkillSourceScan, getSkillSourceScan, keyOfRepo, resolveSkillSource,
  };
  vm.createContext(context);
  vm.runInContext(code, context);
  const collect = (node: any) => {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) { node.forEach(collect); return; }
    elements.push(node);
    node.children?.forEach(collect);
    if (node.props?.footer) collect(node.props.footer);
  };
  const props = {
    id: "alpha", localPath, agentLabel: "Agent", currentRepoKey, currentRepoPath, searchAll,
    repos: empty ? [] : [...searchAll ? [{ owner: "owner", name: "first", branch: "dev", subdir: "", enabled: true }] : [],
      { owner: "owner", name: "repo", branch: "main", subdir: "", enabled: true }],
    localSkillIds: ["unrelated"], onClose: () => {}, onAddRepo: async (repo: any) => repo,
    onApply: async (items: any[]) => { selections.push(...items); return { status: "ok", message: "" }; },
  };
  const render = () => {
    cursor = 0; elements = []; effects.length = 0;
    collect(context.exports.SkillSourceMatchDrawer(props));
    effects.splice(0).forEach((run) => run());
  };
  render(); await tick(); await tick(); render();
  assert.deepEqual(calls.map(request => request.command), ["discover_skill_source_evidence", ...props.repos.map(() => "find_skill_repository_matches")]);
  assert.deepEqual(calls.slice(1).map(request => request.args.repoKey), props.repos.map(keyOfRepo));
  for (const request of calls) {
    assert.equal(request.args.id, props.id);
    assert.equal(request.args.localPath, props.localPath || null);
  }
  assert.equal(selections.length, 0);
  if (empty) {
    assert.ok(elements.some(node => node.children.includes("尚未添加仓库，可输入 GitHub 地址进行匹配。")));
    elements.find(node => node.type === "SkillRepoUrlInput")!.props.onChange("https://github.com/owner/repo");
    render();
    elements.find(node => node.type === "SkillRepoUrlInput")!.props.onSubmit();
    await tick(); render();
    assert.equal(calls.at(-1)?.args.repoKey, "owner/repo@main");
    assert.equal(calls.at(-1)?.args.localPath, localPath);
  }
  const radios = elements.filter(node => node.type === "input" && node.props.type === "radio");
  assert.deepEqual(radios.map(node => JSON.parse(node.props.value)), [
    ...single ? [] : [["owner/repo@main", ".agents/skills/alpha"]],
    ...searchAll && !empty ? [["owner/first@dev", "old/alpha"]] : [],
    ["owner/repo@main", ".codex/skills/alpha"],
  ]);
  assert.ok(radios.every(node => !node.props.checked));
  assert.ok(elements.some(node => node.type === "code" && node.children.includes(".codex/skills/alpha")));
  assert.ok(elements.some(node => node.type === "button" && node.children.includes("关联所选 0 项") && node.props.disabled));
  const select = elements.find((node) => node.type === "AppSelect" && node.props.ariaLabel.startsWith("选择仓库来源"));
  if (searchAll && !empty) {
    assert.equal(elements[0].props.title, "查询匹配仓库");
    assert.equal(select, undefined, "全仓库匹配不能把无关 Skill 当作候选");
    assert.ok(elements.some(node => node.children.includes(`已检查 2 个仓库，找到 ${radios.length} 个匹配来源`)));
    assert.ok(elements.some(node => node.type === "SkillRepoUrlInput" && !node.props.disabled));
  } else {
    assert.ok(select);
    assert.deepEqual(Array.from(select.props.options, (option: any) => option.label), ["owner/aaa@main / skills/unrelated"]);
    assert.equal(select.props.value, "");
  }
  const wanted = JSON.stringify(["owner/repo@main", ".codex/skills/alpha"]);
  if (currentRepoKey) assert.ok(elements.some(node => node.type === "dd" && node.children.includes(currentRepoPath)));
  if (localPath) {
    assert.ok(elements.some((node) => node.type === "dd" && node.children.includes(`Agent · ${localPath}`)));
    assert.ok(!elements.some((node) => node.type === "small" && node.children.includes("C:/agents/other")));
  } else {
    assert.ok(elements.some((node) => node.type === "small" && node.children.includes("C:/agents/other")));
  }
  radios.find(node => node.props.value === wanted)!.props.onChange();
  render();
  assert.equal(elements.filter(node => node.type === "input" && node.props.checked).length, 1);
  const confirm = elements.find((node) => node.type === "button" && node.children.includes("关联所选 1 项"));
  assert.ok(confirm);
  assert.equal(confirm.props.disabled, false);
  await confirm.props.onClick(); await tick();
  assert.equal(selections[0].localPath, props.localPath);
  assert.equal(selections[0].previewId, "instance-preview");
  assert.equal(selections[0].localId, props.id);
  assert.equal(selections[0].repoKey, "owner/repo@main");
  assert.equal(selections[0].repoPath, ".codex/skills/alpha");
  }
});

test("background scanning can be paused for a manual association and restarted after an expired preview", async () => {
  let slots: any[] = [];
  let effects: Array<() => void> = [];
  let cleanups: Array<() => void> = [];
  let cursor = 0;
  let elements: Element[] = [];
  const started: string[] = [];
  const pending: Array<(value: unknown) => void> = [];
  const selections: any[][] = [];
  let closed = false;
  const repos = ["one", "two"].map((name) => ({ owner: "owner", name, branch: "main", subdir: "", enabled: true }));
  const context: Record<string, any> = {
    exports: {}, jsx: (type: any, props: any, ...children: any[]) => ({ type, props: props || {}, children }),
    fragment: "fragment",
    useState: (initial: any) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = typeof initial === "function" ? initial() : initial;
      return [slots[index], (value: any) => { slots[index] = typeof value === "function" ? value(slots[index]) : value; }];
    },
    useEffect: (run: () => void | (() => void), deps: any[]) => {
      const index = cursor++;
      const previous = slots[index] as any[] | undefined;
      if (!previous || deps.some((value, position) => !Object.is(value, previous[position]))) {
        effects.push(() => { const cleanup = run(); if (cleanup) cleanups.push(cleanup); });
      }
      slots[index] = deps;
    },
    useMemo: (run: () => any) => run(),
    useRef: (value: any) => { const index = cursor++; return slots[index] ??= { current: value }; },
    t: (value: string) => value,
    tf: (value: string, args: any[]) => value.replace(/\{(\d+)\}/g, (_, index) => String(args[Number(index)])),
    invoke: async (command: string, args: any) => {
      if (command === "discover_skill_source_evidence") return { status: "ok", message: "", evidence: [] };
      assert.equal(command, "find_skill_repository_matches");
      started.push(args.repoKey);
      return new Promise((resolve) => pending.push(resolve));
    },
    CxSearch: "CxSearch",
    AppSelect: "AppSelect", SkillRepoUrlInput: "SkillRepoUrlInput", ManagementDrawer: "ManagementDrawer", Pause: "Pause", Play: "Play", Plus: "Plus", RefreshCw: "RefreshCw", Search: "Search",
    discardSkillSourceScan, getSkillSourceScan, keyOfRepo, resolveSkillSource,
  };
  vm.createContext(context);
  vm.runInContext(code, context);
  const collect = (node: any) => {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) { node.forEach(collect); return; }
    elements.push(node);
    node.children?.forEach(collect);
    if (node.props?.footer) collect(node.props.footer);
  };
  const props = {
    id: "manual-background-fixture", localPath: "C:/fixture/manual-background",
    repos, localSkillIds: [], onClose: () => { closed = true; }, onAddRepo: async () => null,
    onApply: async (items: any[]) => {
      selections.push(JSON.parse(JSON.stringify(items)));
      return selections.length === 1
        ? { status: "failed", message: "来源匹配预览已失效，请重新匹配" }
        : { status: "ok", message: "" };
    },
  };
  const render = () => {
    cursor = 0; elements = []; effects = [];
    collect(context.exports.SkillSourceMatchDrawer(props));
    effects.splice(0).forEach((run) => run());
  };
  const unmount = () => {
    cleanups.splice(0).forEach((cleanup) => cleanup());
    slots = [];
  };
  const button = (label: string) => {
    const found = elements.find((node) => node.type === "button" && node.children.includes(label));
    assert.ok(found, `missing button: ${label}`);
    return found;
  };
  const candidate = (previewId: string) => ({
    status: "ok", message: "", previewId, warnings: [], matches: [],
    manualCandidates: [{
      localId: props.id, localName: props.id, repoKey: "owner/one@main",
      repoPath: "skills/chosen", remoteName: "chosen", exact: false,
    }],
  });
  const selectManualCandidate = () => {
    const select = elements.find((node) => node.type === "AppSelect" && node.props.ariaLabel.startsWith("选择仓库来源"));
    assert.ok(select);
    assert.equal(select.props.disabled, false);
    assert.equal(select.props.options[0].hint, "手动选择，内容不同");
    select.props.onChange(JSON.stringify(["owner/one@main", "skills/chosen"]));
    render();
  };

  render();
  assert.deepEqual(started, []);
  button("扫描全部仓库").props.onClick();
  render();
  assert.deepEqual(started, ["owner/one@main"]);
  button("关闭").props.onClick();
  assert.equal(closed, true);
  unmount();
  pending[0](candidate("old-preview"));
  await tick();
  assert.deepEqual(started, ["owner/one@main", "owner/two@main"]);

  closed = false;
  render();
  assert.ok(elements.some((node) => node.props.role === "status"
    && node.children.some((child: unknown) => typeof child === "string" && child.includes("owner/two@main"))));
  button("暂停扫描").props.onClick();
  render();
  assert.ok(button("继续扫描"));
  selectManualCandidate();
  const confirm = button("关联所选 1 项");
  assert.equal(confirm.props.disabled, false);
  confirm.props.onClick();
  await tick();
  render();
  assert.ok(elements.some((node) => node.props.role === "alert" && node.children.includes("来源匹配预览已失效，请重新匹配")));
  assert.equal(closed, false);
  assert.equal(selections[0][0].previewId, "old-preview");
  assert.equal(selections[0][0].manual, true);
  assert.equal(selections[0][0].localPath, props.localPath);

  const retry = elements.find((node) => node.type === "button" && node.props["aria-label"] === "重新匹配");
  assert.ok(retry);
  retry.props.onClick();
  render();
  assert.ok(!elements.some((node) => node.props.role === "alert"
    && node.children.includes("来源匹配预览已失效，请重新匹配")));
  pending[1](candidate("discarded-preview"));
  await tick();
  assert.deepEqual(started, ["owner/one@main", "owner/two@main", "owner/one@main"]);
  pending[2](candidate("new-preview"));
  await tick();
  render();
  button("暂停扫描").props.onClick();
  render();
  selectManualCandidate();
  button("关联所选 1 项").props.onClick();
  await tick();
  assert.equal(closed, true);
  assert.equal(selections[1][0].previewId, "new-preview");
  assert.equal(selections[1][0].manual, true);
  unmount();
  pending[3](candidate("finished-after-close"));
  await tick();

  props.id = "reverse-engineer-anything";
  props.localPath = `C:/test/.codex/skills/${props.id}`;
  props.repos.push({ owner: "morluto", name: "rea", branch: "main", subdir: "", enabled: true });
  render(); await tick(); render();
  const matchInput = () => elements.find(node => node.type === "SkillRepoUrlInput")!;
  matchInput().props.onChange("https://github.com/morluto/rea");
  render();
  matchInput().props.onSubmit();
  const path = `.agents/skills/${props.id}`;
  const cursorPath = `.cursor-plugin/skills/${props.id}`;
  const response = {
    status: "ok", message: "", previewId: "rea-preview", warnings: [], manualCandidates: [],
    matches: [cursorPath, path].map(repoPath => ({
      localId: props.id, localName: props.id, repoKey: "morluto/rea@main", repoPath, remoteName: props.id, exact: false,
    })),
  };
  pending[4](response);
  await tick(); render();
  assert.deepEqual(started.slice(4), ["morluto/rea@main"]);
  const radios = () => elements.filter(node => node.type === "input" && node.props.type === "radio");
  assert.deepEqual(radios().map(node => JSON.parse(node.props.value)), [["morluto/rea@main", path]]);
  assert.equal(radios()[0].props.checked, false);
  assert.ok(elements.some(node => node.type === "AppSelect" && node.props.options[0].label.includes(cursorPath)));
  radios()[0].props.onChange();
  matchInput().props.onChange(`https://github.com/morluto/rea/blob/main/${cursorPath}/SKILL.md`);
  render();
  assert.equal(radios().length, 0);
  assert.equal(button("关联所选 0 项").props.disabled, true);
  matchInput().props.onSubmit();
  pending[5]({ ...response, previewId: "cursor-path" });
  await tick(); render();
  assert.deepEqual(radios().map(node => JSON.parse(node.props.value)), [["morluto/rea@main", cursorPath]]);
  assert.ok(elements.some(node => node.type === "small" && node.children.includes("其他平台，请核对安装位置")));
  matchInput().props.onChange(`https://github.com/morluto/rea/blob/main/${path}/SKILL.md`);
  render();
  matchInput().props.onSubmit();
  pending[6]({ ...response, previewId: "exact-path" });
  await tick(); render();
  assert.ok(!elements.some(node => node.type === "AppSelect" && node.props.options[0].label.includes(cursorPath)));
  radios()[0].props.onChange();
  render();
  button("关联所选 1 项").props.onClick();
  await tick();
  assert.deepEqual(selections.at(-1), [{
    localId: props.id, localPath: props.localPath, repoKey: "morluto/rea@main", repoPath: path, previewId: "exact-path",
  }]);
  unmount();
});
