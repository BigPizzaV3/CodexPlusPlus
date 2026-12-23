import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import type ts from "typescript";

/**
 * 管理器主界面原来全在 App.tsx 里，现在按页面拆成了多个文件（App 只管外壳和路由分发）。
 * 按源码断言主界面的测试读这些文件拼起来的全文，不用关心某段代码具体落在哪个文件。
 * 新拆出页面文件时登记到这里。
 */
export const APP_SOURCE_FILES = [
  "App.tsx",
  "app-support.ts",
  "app-core.ts",
  "use-launch.ts",
  "use-multi-launch.ts",
  "use-session-management.ts",
  "use-session-sync.ts",
  "use-extension-actions.ts",
  "use-provider-imports.ts",
  "use-updates.ts",
  "use-settings-actions.ts",
  "use-auto-takeover.ts",
  "use-weixin.ts",
  "use-relay-actions.ts",
  "use-context-entries.ts",
  "use-window-theme.ts",
  "app-types.ts",
  "app-shared.tsx",
  "routes.ts",
  "RelayEditor.tsx",
  "RequestLogScreen.tsx",
  "MultiLaunchScreen.tsx",
  "ClaudeDesktopPage.tsx",
  "WeixinPage.tsx",
  "ExtensionsPage.tsx",
  "SessionRepairPanel.tsx",
  "SettingsScreens.tsx",
  "HomeScreen.tsx",
  "AppDialogs.tsx",
  "RelayScreen.tsx",
  "CodexConnectionMode.tsx",
  "AppSidebar.tsx",
] as const;

// node --test 默认每个文件使用独立进程。仅在本测试进程内复用只读源码和声明索引。
const files = new Map<string, string>();
function sourceText(name: string) {
  const cached = files.get(name);
  if (cached !== undefined) return cached;
  const text = readFileSync(new URL(`./${name}`, import.meta.url), "utf8");
  files.set(name, text);
  return text;
}

/**
 * App 组件的完整源码：各 `use-*.ts` 的函数体放回 App 里调用它的位置。
 * 按函数名在 App() 里取实现的用例用它，不用关心某个操作拆到了哪个 hook。
 */
let component: string | undefined;
export function readAppComponentSource(): string {
  if (component !== undefined) return component;
  let app = sourceText("App.tsx");
  for (const name of APP_SOURCE_FILES.filter((file) => file.startsWith("use-"))) {
    const text = sourceText(name);
    const [, hook, body] = /export function (use\w+)\([\s\S]*?\n?\}: \w+Deps\) \{\n([\s\S]*?)\n\n  return \{\n[^}]*\};\n\}\n/.exec(text) ?? [];
    if (!hook) throw new Error(`${name} 里没找到 hook`);
    const call = new RegExp(`  const \\{[^}]*\\} = ${hook}\\([^;]*\\);`);
    if (!call.test(app)) throw new Error(`App.tsx 没有调用 ${hook}`);
    app = app.replace(call, () => body);
  }
  return component = app;
}

/** 拼全文时 App.tsx 用放回 hook 之后的版本。 */
const appSourceText = (file: string) => file === "App.tsx" ? readAppComponentSource() : sourceText(file);

let combined: string | undefined;
export function readAppSource(): string {
  return combined ??= APP_SOURCE_FILES.filter((file) => !file.startsWith("use-")).map(appSourceText).join("\n");
}

// 绝大多数引用此模块的用例只用 readAppSource，不应为它们启动 TypeScript 编译器。
const declarations = new Map<string, string>();
const variables = new Map<string, string>();
let nextFile = 0;

/**
 * 按名字取主界面某个顶层声明（函数、变量、类型）的源码，不管它拆到了哪个文件；找不到时返回空串。
 * 函数 / 类型声明优先：按需加载的页面在 App.tsx 里还有一个同名的 `const X = lazyNamed(...)`，要取的是页面本身。
 */
export function appDeclarationSource(name: string): string {
  const compiler: typeof ts = createRequire(import.meta.url)("typescript");
  while (!declarations.has(name) && nextFile < APP_SOURCE_FILES.length) {
    const file = APP_SOURCE_FILES[nextFile++];
    const source = compiler.createSourceFile(file, appSourceText(file), compiler.ScriptTarget.Latest, false, compiler.ScriptKind.TSX);
    for (const statement of source.statements) {
      if (compiler.isVariableStatement(statement)) {
        for (const declaration of statement.declarationList.declarations) {
          const key = declaration.name.getText(source);
          if (!variables.has(key)) variables.set(key, statement.getText(source));
        }
      } else if ("name" in statement && statement.name && compiler.isIdentifier(statement.name as ts.Node)) {
        const key = (statement.name as ts.Identifier).text;
        if (!declarations.has(key)) declarations.set(key, statement.getText(source));
      }
    }
  }
  return declarations.get(name) ?? variables.get(name) ?? "";
}
