import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import * as gateway from "./gateway-model.ts";
import * as forms from "./provider-form-model.ts";
import * as headers from "./relay-headers.ts";
import * as sync from "./provider-sync-model.ts";
import * as policies from "./subscription-policy.ts";

type Element = { type: string; props: Record<string, any> };

function children(value: any): Element[] {
  if (value == null || typeof value !== "object") return [];
  if (Array.isArray(value)) return value.flatMap(children);
  return [value, ...children(value.props?.children)];
}

function text(value: any): string {
  if (value == null || typeof value === "boolean") return "";
  if (Array.isArray(value)) return value.map(text).join("");
  return typeof value === "object" ? text(value.props?.children) : String(value);
}

function find(tree: Element, predicate: (element: Element) => boolean): Element {
  const found = children(tree).find(predicate);
  assert.ok(found);
  return found;
}

function harness(official = true, configured = true, customHeaders?: Array<{ key: string; value: string; masked?: string | null }>) {
  const secret = "synthetic-refresh-token-not-for-the-form";
  const entry = Object.assign({
    id: "official-account", name: "Account A", baseUrl: official ? "" : "https://api.example.com/v1", protocol: "responses" as const,
    official, account: official ? "chatgpt" : "", models: ["model-a"], keyCount: 0,
    proxy: "", subscriptionPolicy: configured ? { windowUsedPercentLimits: { "43200": 91 } } : undefined,
    quota: { windowsComplete: true, updatedAtMs: Date.now(),
      windows: [{ windowMinutes: 10080, usedPercent: 20, resetsAtMs: null }] },
  }, { authContents: secret, officialAccountRef: "canonical-account" }, customHeaders ? { customHeaders } : {});
  const original = structuredClone(entry);
  const saved: gateway.ProviderDraft[] = [];
  const hooks: any[] = [];
  let cursor = 0;
  const jsx = (type: any, props: Record<string, any>) => typeof type === "function" ? type(props) : { type, props };
  const modules: Record<string, unknown> = {
    react: {
      useState: (initial: unknown) => {
        const index = cursor++;
        if (!(index in hooks)) hooks[index] = typeof initial === "function" ? initial() : initial;
        return [hooks[index], (value: unknown) => {
          hooks[index] = typeof value === "function" ? value(hooks[index]) : value;
        }];
      },
      useRef: (initial: unknown) => {
        const index = cursor++;
        if (!(index in hooks)) hooks[index] = { current: initial };
        return hooks[index];
      },
      useEffect: () => { cursor += 1; },
      useMemo: (compute: () => unknown) => compute(),
      useId: () => "provider-form-title",
    },
    "react/jsx-runtime": { jsx, jsxs: jsx, Fragment: "Fragment" },
    "react-dom": { createPortal: (child: unknown) => child },
    "@tauri-apps/api/core": { invoke: () => { assert.fail("editing must not request credentials or perform network calls"); } },
    "lucide-react": Object.fromEntries(["ChevronDown", "Pencil", "Plus", "RefreshCw", "Search", "Star", "Trash2", "X"].map(name => [name, name])),
    "@/components/ui/button": { Button: "Button" },
    "@/components/ui/input": { Input: "Input" },
    "./i18n": {
      t: (value: string) => value,
      tf: (value: string, args: unknown[]) => value.replace(/\{(\d+)\}/g, (_, index) => String(args[Number(index)])),
    },
    "./gateway-model": gateway,
    "./gateway-ui": { Avatar: "Avatar", QuotaWindows: "QuotaWindows" },
    "./use-escape-layer": { useEscapeLayer: () => {} },
    "./use-modal-shell": { useModalShell: () => ({ backdropProps: {}, dialogProps: {}, requestClose: async () => {} }) },
    "./CompatToggles": { CompatToggles: "CompatToggles" },
    "./ProviderExtrasDialog": { lookupPublicPrices: () => { assert.fail("editing must not fetch prices"); } },
    "./provider-form-model": forms,
    "./ProviderWindowsDialog": { windowSummary: () => "" },
    "./provider-sync-model": sync,
    "./subscription-policy": policies,
    "./SubscriptionExpiry": { SubscriptionExpiry: "SubscriptionExpiry" },
    "./AppSelect": { AppSelect: "AppSelect" },
    "./ProviderFormDialog.css": {},
    "./NativeAuthControls.css": {},
    "./relay-headers": headers,
  };
  const load = (filename: string) => {
    const exports: Record<string, any> = {};
    vm.runInNewContext(ts.transpileModule(readFileSync(new URL(filename, import.meta.url), "utf8"), {
      compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
    }).outputText, {
      exports, document: { body: {} },
      require: (name: string) => {
        assert.ok(name in modules, `unexpected import ${name}`);
        return modules[name];
      },
    });
    return exports;
  };
  modules["./SubscriptionPolicyFields"] = load("./SubscriptionPolicyFields.tsx");
  modules["./RelayHeaderRows"] = load("./RelayHeaderRows.tsx");
  const component = load("./ProviderFormDialog.tsx");
  return {
    entry, original, saved, secret,
    render: () => {
      cursor = 0;
      return component.ProviderFormDialog({
        form: { mode: "edit", entry }, busy: null,
        onSubmit: (draft: gateway.ProviderDraft) => saved.push(draft), onCancel: () => {},
      }) as Element;
    },
  };
}

function field(tree: Element, label: string): Element {
  const container = find(tree, element => element.type === "label" && text(element).startsWith(label));
  return find(container, element => element.type === "Input");
}

function submit(tree: Element) {
  find(tree, element => element.type === "form").props.onSubmit({ preventDefault() {} });
}

test("官方账号真实表单保留名称模型代理和额度编辑，不暴露API连接或登录凭据", () => {
  const f = harness();
  let tree = f.render();
  assert.equal(find(tree, element => element.type === "SubscriptionExpiry").props.entry, f.entry);
  assert.equal(find(tree, element => element.type === "Button" && element.props.type === "submit").props.disabled, false, "官方空URL不妨碍保存");
  assert.doesNotMatch(text(tree), /API Key|授权|synthetic-refresh-token/);
  assert.equal(children(tree).some(element => element.props?.role === "radiogroup"), false);
  assert.equal(children(tree).some(element => element.props?.type === "password" || element.props?.placeholder === "https://api.example.com/v1"), false);
  const quotaSection = find(tree, element => element.type === "section" && text(element).startsWith("ChatGPT 订阅额度"));
  assert.equal(children(quotaSection).some(element => element.props?.type === "checkbox"), false);
  assert.equal(children(tree).some(element => element.props?.value === f.secret), false);

  field(tree, "名称").props.onChange({ currentTarget: { value: "Renamed account" } });
  tree = f.render();
  field(tree, "HTTP 代理").props.onChange({ currentTarget: { value: "socks5://127.0.0.1:1080" } });
  tree = f.render();
  find(tree, element => element.props?.["aria-label"] === "添加模型").props.onChange({ currentTarget: { value: "model-b" } });
  tree = f.render();
  const modelInput = find(tree, element => element.props?.["aria-label"] === "添加模型");
  modelInput.props.onKeyDown({ key: "Enter", nativeEvent: { isComposing: true }, preventDefault: () => assert.fail("输入法回车仍在组字") });
  modelInput.props.onKeyDown({ key: ",", keyCode: 229, nativeEvent: {}, preventDefault: () => assert.fail("输入法逗号仍在组字") });
  modelInput.props.onKeyDown({ key: "Enter", nativeEvent: { isComposing: false }, preventDefault() {} });
  tree = f.render();
  find(tree, element => element.props?.["aria-label"] === "设 model-b 为默认模型").props.onClick();
  tree = f.render();
  find(tree, element => element.props?.["aria-label"] === "10080 分钟已用上限（%）").props.onChange({ currentTarget: { value: "80" } });
  tree = f.render();
  find(tree, element => element.type === "AppSelect" && element.props.ariaLabel === "达到上限后").props.onChange("nextPermitted");
  tree = f.render();
  find(tree, element => element.type === "AppSelect" && element.props.ariaLabel === "用量未知或过期时").props.onChange("block");
  submit(f.render());

  assert.equal(f.saved.length, 1);
  const input = gateway.providerInput(f.saved[0]);
  assert.equal(input.name, "Renamed account");
  assert.equal(input.model, "model-b");
  assert.equal(input.modelList, "model-a\nmodel-b");
  assert.equal(input.proxy, "socks5://127.0.0.1:1080");
  assert.deepEqual(input.keys, []);
  assert.deepEqual(structuredClone(input.subscriptionPolicy), {
    ...policies.defaultSubscriptionPolicy(), windowUsedPercentLimits: { "43200": 91, "10080": 80 },
    onLimit: "nextPermitted", unknownUsage: "block",
  });
  assert.equal("permitted" in input.subscriptionPolicy!, false);
  assert.equal("authContents" in input, false);
  assert.equal("officialAccountRef" in input, false);
  assert.doesNotMatch(JSON.stringify(input), /synthetic-refresh-token/);
  assert.deepEqual(f.entry, f.original, "编辑草稿不改变原账号快照或凭据引用");
});

test("官方账号真实表单拒绝空名称和无协议代理，程序化提交同样不会保存", () => {
  const f = harness();
  let tree = f.render();
  field(tree, "名称").props.onChange({ currentTarget: { value: " " } });
  tree = f.render();
  assert.equal(find(tree, element => element.type === "Button" && element.props.type === "submit").props.disabled, true);
  submit(tree);
  assert.equal(f.saved.length, 0);
  field(tree, "名称").props.onChange({ currentTarget: { value: "Account A" } });
  tree = f.render();
  field(tree, "HTTP 代理").props.onChange({ currentTarget: { value: "127.0.0.1:7890" } });
  tree = f.render();
  assert.equal(find(tree, element => element.type === "Button" && element.props.type === "submit").props.disabled, true);
  submit(tree);
  assert.equal(f.saved.length, 0);
  field(tree, "HTTP 代理").props.onChange({ currentTarget: { value: "direct" } });
  tree = f.render();
  assert.equal(find(tree, element => element.type === "Button" && element.props.type === "submit").props.disabled, false);
  submit(tree);
  assert.equal(f.saved.length, 1);
});

test("旧官方账号仅改名不会自动创建订阅拦截策略", () => {
  const f = harness(true, false);
  let tree = f.render();
  field(tree, "名称").props.onChange({ currentTarget: { value: "Renamed legacy account" } });
  tree = f.render();
  submit(tree);
  assert.equal(f.saved.length, 1);
  assert.equal("subscriptionPolicy" in gateway.providerInput(f.saved[0]), false);
});

test("普通API供应商真实表单保持连接和Key编辑，不加入代理或订阅额度字段", () => {
  const f = harness(false);
  const tree = f.render();
  assert.equal(children(tree).some(element => element.type === "SubscriptionExpiry"), false);
  assert.match(text(tree), /API Key/);
  assert.doesNotMatch(text(tree), /HTTP 代理|ChatGPT 订阅额度/);
  assert.equal(children(tree).some(element => element.props?.role === "radiogroup"), true);
  assert.equal(children(tree).some(element => element.props?.type === "password"), true);
  assert.equal(children(tree).some(element => element.props?.placeholder === "https://api.example.com/v1"), true);
  submit(tree);
  assert.equal(f.saved.length, 1);
});

test("普通API供应商可编辑自定义请求头：敏感头不回显、没改就沿用；官方账号没有这一块（#3075）", () => {
  assert.equal(children(harness().render()).some(element => element.props?.["aria-label"] === "请求头名称"), false);
  const f = harness(false, true, [
    { key: "X-Tenant", value: "acme", masked: null },
    { key: "X-Relay-Key", value: "", masked: "relay-…cdef" },
  ]);
  let tree = f.render();
  const values = () => children(f.render()).filter(element => element.props?.["aria-label"] === "请求头值");
  assert.deepEqual(structuredClone(values().map(element => element.props.value)), ["acme", ""]);
  assert.equal(values()[1].props.placeholder, "已保存 relay-…cdef，留空不改");
  values()[0].props.onChange({ currentTarget: { value: "acme2" } });
  find(f.render(), element => element.type === "Button" && text(element).includes("添加请求头")).props.onClick();
  const names = children(f.render()).filter(element => element.props?.["aria-label"] === "请求头名称");
  names[2].props.onChange({ currentTarget: { value: "X-Extra" } });
  values()[2].props.onChange({ currentTarget: { value: "1" } });
  tree = f.render();
  submit(tree);
  assert.equal(f.saved.length, 1);
  assert.deepEqual(structuredClone(gateway.providerInput(f.saved[0]).customHeaders), [
    { key: "X-Tenant", value: "acme2", keep: false },
    { key: "X-Relay-Key", value: "", keep: true },
    { key: "X-Extra", value: "1", keep: false },
  ]);
  // 传输头被拒：保存按钮不可用。
  names[2].props.onChange({ currentTarget: { value: "Host" } });
  assert.equal(find(f.render(), element => element.type === "Button" && element.props.type === "submit").props.disabled, true);
});

test("新建自定义供应商初始不弹红字报错，兼容选项和自定义请求头默认折叠", () => {
  const hooks: any[] = [];
  let cursor = 0;
  const jsx = (type: any, props: Record<string, any>) => typeof type === "function" ? type(props) : { type, props };
  const modules: Record<string, unknown> = {
    react: {
      useState: (initial: unknown) => {
        const index = cursor++;
        if (!(index in hooks)) hooks[index] = typeof initial === "function" ? initial() : initial;
        return [hooks[index], (value: unknown) => {
          hooks[index] = typeof value === "function" ? value(hooks[index]) : value;
        }];
      },
      useRef: (initial: unknown) => {
        const index = cursor++;
        if (!(index in hooks)) hooks[index] = { current: initial };
        return hooks[index];
      },
      useEffect: () => { cursor += 1; },
      useMemo: (compute: () => unknown) => compute(),
      useId: () => "custom-provider-form-title",
    },
    "react/jsx-runtime": { jsx, jsxs: jsx, Fragment: "Fragment" },
    "react-dom": { createPortal: (child: unknown) => child },
    "@tauri-apps/api/core": { invoke: () => { assert.fail("no invoke"); } },
    "lucide-react": Object.fromEntries(["ChevronDown", "Pencil", "Plus", "RefreshCw", "Search", "Star", "Trash2", "X"].map(name => [name, name])),
    "@/components/ui/button": { Button: "Button" },
    "@/components/ui/input": { Input: "Input" },
    "./i18n": {
      t: (value: string) => value,
      tf: (value: string, args: unknown[]) => value.replace(/\{(\d+)\}/g, (_, index) => String(args[Number(index)])),
    },
    "./gateway-model": gateway,
    "./gateway-ui": { Avatar: "Avatar", QuotaWindows: "QuotaWindows" },
    "./use-escape-layer": { useEscapeLayer: () => {} },
    "./use-modal-shell": { useModalShell: () => ({ backdropProps: {}, dialogProps: {}, requestClose: async () => {} }) },
    "./CompatToggles": { CompatToggles: "CompatToggles" },
    "./ProviderExtrasDialog": { lookupPublicPrices: () => { assert.fail("no price fetch"); } },
    "./provider-form-model": forms,
    "./ProviderWindowsDialog": { windowSummary: () => "" },
    "./provider-sync-model": sync,
    "./subscription-policy": policies,
    "./SubscriptionExpiry": { SubscriptionExpiry: "SubscriptionExpiry" },
    "./AppSelect": { AppSelect: "AppSelect" },
    "./ProviderFormDialog.css": {},
    "./NativeAuthControls.css": {},
    "./relay-headers": headers,
  };
  const load = (filename: string) => {
    const exports: Record<string, any> = {};
    vm.runInNewContext(ts.transpileModule(readFileSync(new URL(filename, import.meta.url), "utf8"), {
      compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
    }).outputText, {
      exports, document: { body: {} },
      require: (name: string) => {
        assert.ok(name in modules, `unexpected import ${name}`);
        return modules[name];
      },
    });
    return exports;
  };
  modules["./SubscriptionPolicyFields"] = load("./SubscriptionPolicyFields.tsx");
  modules["./RelayHeaderRows"] = load("./RelayHeaderRows.tsx");
  const component = load("./ProviderFormDialog.tsx");
  const render = () => {
    cursor = 0;
    return component.ProviderFormDialog({
      form: { mode: "custom" }, busy: null, defaultProtocol: "responses",
      onSubmit: () => {}, onCancel: () => {},
    }) as Element;
  };
  let tree = render();
  // 空白新建态只显示引导提示，不闪刺眼红字；两个高级区默认折叠。
  assert.equal(children(tree).some(element => element.props?.className === "pf-error" && text(element).trim() !== ""), false);
  assert.equal(children(tree).some(element => element.props?.className === "pf-foot-hint"), true);
  const folds = children(tree).filter(element => element.type === "details" && element.props?.className === "pf-fold");
  assert.equal(folds.length, 2);
  assert.deepEqual(folds.map(fold => fold.props.open), [false, false]);
  // 用户开始编辑后才展示校验错误。
  field(tree, "名称").props.onChange({ currentTarget: { value: "My Relay" } });
  tree = render();
  assert.match(text(find(tree, element => element.props?.className === "pf-error")), /地址/);
});

test("新建供应商填完 Key 自动触发上游模型拉取的判定规则", () => {
  const base = {
    editing: false,
    subscriptionEditing: false,
    baseUrl: "https://api.example.com/v1",
    protocol: "responses",
    firstKey: "sk-12345678",
    initialFirstKey: "",
  };
  assert.equal(forms.autoFetchModelsKey(base), "responses\0https://api.example.com/v1\0sk-12345678");
  // 编辑已有供应商、订阅账号、短 Key、无效地址、未改动的初始占位 Key 都不触发。
  assert.equal(forms.autoFetchModelsKey({ ...base, editing: true }), null);
  assert.equal(forms.autoFetchModelsKey({ ...base, subscriptionEditing: true }), null);
  assert.equal(forms.autoFetchModelsKey({ ...base, firstKey: "sk-123" }), null);
  assert.equal(forms.autoFetchModelsKey({ ...base, baseUrl: "not-a-url" }), null);
  assert.equal(forms.autoFetchModelsKey({ ...base, firstKey: "ollama-default", initialFirstKey: "ollama-default" }), null);
});

test("普通API供应商表单支持编辑、校验和清空最大输出 tokens，官方订阅账号不展示该项", () => {
  const official = harness(true, false);
  assert.doesNotMatch(text(official.render()), /最大输出 tokens/);

  const api = harness(false, false);
  let tree = api.render();
  const maxOutputInput = field(tree, "最大输出 tokens");
  assert.equal(maxOutputInput.props.value, "");

  // 填非法值时禁用保存并拦截提交。
  maxOutputInput.props.onChange({ currentTarget: { value: "0" } });
  tree = api.render();
  assert.equal(find(tree, element => element.type === "Button" && element.props.type === "submit").props.disabled, true);
  submit(tree);
  assert.equal(api.saved.length, 0);

  // 填合法数字后保存提交对应数值。
  field(tree, "最大输出 tokens").props.onChange({ currentTarget: { value: "32768" } });
  tree = api.render();
  assert.equal(find(tree, element => element.type === "Button" && element.props.type === "submit").props.disabled, false);
  submit(tree);
  assert.equal(api.saved.length, 1);
  assert.equal(gateway.providerInput(api.saved[0]).maxOutputTokens, 32768);

  // 清空输入框保存提交 0（告知后端清除）。
  field(tree, "最大输出 tokens").props.onChange({ currentTarget: { value: "" } });
  tree = api.render();
  submit(tree);
  assert.equal(api.saved.length, 2);
  assert.equal(gateway.providerInput(api.saved[1]).maxOutputTokens, 0);
});
