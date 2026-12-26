import { readFileSync } from "node:fs";
import vm from "node:vm";
import ts from "typescript";
import { skillAgentLabel, skillAgents, skillCodexStatusError, SkillBatchRegistry } from "./skill-agent-batch.ts";
import { skillBundleSelections } from "./skill-groups.ts";

export type Element = { type: any; props: Record<string, any>; children: any[] };
export const tick = () => new Promise<void>(resolve => setImmediate(resolve));

export function collect(node: any, result: Element[] = []): Element[] {
  if (Array.isArray(node)) node.forEach(value => collect(value, result));
  else if (node && typeof node === "object") {
    result.push(node);
    node.children?.forEach((child: any) => collect(child, result));
    if (node.props?.footer) collect(node.props.footer, result);
  }
  return result;
}

const modules = ["SkillVersionPicker", "SkillDrawers", "SkillInPlaceUpdateDrawer", "SkillInstaller", "SkillBundleExportDrawer"].map(name => {
  const source = readFileSync(new URL(`./${name}.tsx`, import.meta.url), "utf8");
  return ts.transpileModule(source, {
    compilerOptions: { jsx: ts.JsxEmit.React, jsxFactory: "jsx", jsxFragmentFactory: "fragment", module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText;
});

// 每个夹具只挂载一个抽屉，显式渲染两次以等待首次读取版本或更新预览。
export function drawerFixture(options: {
  versions?: object[]; invoke?: (command: string, args: any) => Promise<unknown>;
  confirm?: (message: string) => Promise<boolean>; open?: () => Promise<string | null>;
} = {}) {
  const slots: any[] = [];
  let cursor = 0;
  const effects: Array<() => void> = [];
  const react = {
    useState: (initial: any) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = typeof initial === "function" ? initial() : initial;
      return [slots[index], (value: any) => { slots[index] = typeof value === "function" ? value(slots[index]) : value; }];
    },
    useEffect: (run: () => void, deps: any[]) => {
      const previous = slots[cursor];
      if (!previous || deps.some((value, i) => !Object.is(previous[i], value))) effects.push(run);
      slots[cursor++] = deps;
    },
    useRef: (current: any) => slots[cursor++] ??= { current },
    useMemo: (run: () => unknown) => run(),
  };
  const components: Record<string, any> = {};
  const storage = new Map<string, string>();
  const imports: Record<string, any> = {
    react, "./SkillVersionPicker": components, "./skill-agent-batch": { skillAgentLabel, skillAgents, skillCodexStatusError, skillBatchRegistry: new SkillBatchRegistry() },
    "./ManagementPages": { ManagementDrawer: "ManagementDrawer", PageButton: "Button", SearchBox: "SearchBox" },
    "./hub-shared": { AgentGlyph: "AgentGlyph" }, "./SkillFileTimes": { SkillFileTimes: "SkillFileTimes" },
    "./SkillBackupUsage": { SkillBackupUsage: "SkillBackupUsage" }, "./SkillListViewport": {}, "./skill-groups": { skillBundleSelections },
    "./skill-repository": {}, "./management-model": {}, "lucide-react": new Proxy({}, { get: (_, name) => name }),
    "./i18n": { t: (text: string) => text, tf: (text: string, args: any[]) => text.replace(/\{(\d+)\}/g, (_, i) => String(args[Number(i)])) },
    "./app-dialog": { appConfirm: options.confirm ?? (async () => true) },
    "@tauri-apps/plugin-dialog": { open: options.open ?? (async () => null) },
    "@tauri-apps/api/core": { invoke: options.invoke ?? (async (command: string) => {
      if (command !== "list_skill_versions") throw new Error(`Unexpected command: ${command}`);
      return options.versions ?? [];
    }) },
  };
  for (const code of modules) vm.runInNewContext(code, {
    exports: components, fragment: "fragment",
    localStorage: { getItem: (key: string) => storage.get(key) ?? null, setItem: (key: string, value: string) => storage.set(key, value), removeItem: (key: string) => storage.delete(key) },
    jsx: (type: any, props: any, ...children: any[]) => ({ type, props: props || {}, children }),
    require: (name: string) => {
      if (name.endsWith(".css")) return {};
      if (!(name in imports)) throw new Error(`Unexpected import: ${name}`);
      return imports[name];
    },
  });
  const render = (component: string, props: object) => {
    cursor = 0;
    const elements = collect(components[component](props));
    effects.splice(0).forEach(run => run());
    return elements;
  };
  const mount = async (component: string, props: object) => {
    render(component, props);
    await tick();
    return render(component, props);
  };
  const detail = (props: object) => mount("SkillDetailDrawer", { localRevision: 1, backups: [], busy: false, tab: "versions", ...props });
  const installers = (notify: (...args: string[]) => void, refresh: () => void) => {
    cursor = 0;
    return components.useSkillInstallers(notify, refresh);
  };
  return { components, render, mount, detail, installers };
}
