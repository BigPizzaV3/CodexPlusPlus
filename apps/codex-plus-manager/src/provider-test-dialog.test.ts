import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { maskAccountText, subscriptionBlockReason, type GatewayPoolEntry, type ProviderQuota } from "./gateway-model.ts";
import * as probeModel from "./provider-test.ts";
import { defaultSubscriptionPolicy, type SubscriptionPolicyInput } from "./subscription-policy.ts";

const source = ts.transpileModule(readFileSync(new URL("./ProviderTestDialog.tsx", import.meta.url), "utf8"), {
  compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
}).outputText;

type Element = { type: string; props: Record<string, any> };

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (cause: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

const flush = () => new Promise<void>((resolve) => setImmediate(resolve));

function response(ok = true) {
  return {
    status: "ok", message: "fixture", ok, category: ok ? "" : "auth",
    httpStatus: ok ? 200 : 401, model: "custom-model", wireApi: "responses",
    firstTokenMs: 100, totalMs: 200, reply: ok ? "ok" : "", replyTruncated: false,
    error: ok ? "" : "fixture authentication error", keyId: "", keyName: "", keyTail: "",
  };
}

function harness(options: { initialModel?: string; lockModel?: boolean; models?: string[]; account?: string; credentials?: GatewayPoolEntry["credentials"]; permitted?: boolean; policy?: SubscriptionPolicyInput; quota?: ProviderQuota } = {}) {
  const legacyPolicy = options.permitted === undefined ? undefined : { ...defaultSubscriptionPolicy(), permitted: options.permitted };
  const entry: GatewayPoolEntry = {
    id: "provider", name: "Fixture provider", baseUrl: "https://fixture.invalid/v1",
    protocol: "responses", official: false, models: options.models ?? ["listed-model"], keyCount: 0,
    account: options.account,
    credentials: options.credentials,
    subscriptionPolicy: options.policy ?? legacyPolicy,
    quota: options.quota ?? { updatedAtMs: Date.now(), windowsComplete: true, officialAllowed: true,
      windows: [{ windowMinutes: 300, usedPercent: 20, resetsAtMs: null }] },
  };
  const hooks: any[] = [];
  const cleanups = new Map<number, () => void>();
  const requests: Array<{ args: Record<string, unknown>; result: ReturnType<typeof deferred<unknown>> }> = [];
  const results: probeModel.ProviderProbeResult[] = [];
  let cursor = 0;
  let starts = 0;
  let cancellations = 0;
  let closes = 0;
  let policyEdits = 0;
  let verified = false;
  let escape = () => {};
  const exports: Record<string, any> = {};
  const jsx = (type: string, props: Record<string, any>) => ({ type, props });
  const modules: Record<string, unknown> = {
    react: {
      useState: (initialValue: unknown) => {
        const index = cursor++;
        if (!(index in hooks)) hooks[index] = initialValue;
        return [hooks[index], (value: unknown) => {
          hooks[index] = typeof value === "function" ? (value as (current: unknown) => unknown)(hooks[index]) : value;
        }];
      },
      useRef: (initialValue: unknown) => {
        const index = cursor++;
        if (!(index in hooks)) hooks[index] = { current: initialValue };
        return hooks[index];
      },
      useId: () => "provider-test-title",
      useEffect: (effect: () => void | (() => void), deps: unknown[]) => {
        const index = cursor++;
        if (hooks[index]?.length === deps.length && hooks[index].every((value: unknown, i: number) => Object.is(value, deps[i]))) return;
        cleanups.get(index)?.();
        cleanups.delete(index);
        hooks[index] = deps.slice();
        const cleanup = effect();
        if (typeof cleanup === "function") cleanups.set(index, cleanup);
      },
    },
    "react/jsx-runtime": { jsx, jsxs: jsx, Fragment: "Fragment" },
    "react-dom": { createPortal: (child: unknown) => child },
    "@tauri-apps/api/core": { invoke: (command: string, args: Record<string, unknown>) => {
      if (command === "cancel_gateway_provider_test") {
        cancellations += 1;
        return Promise.resolve({ status: "cancelled" });
      }
      assert.equal(command, "test_gateway_provider");
      assert.equal(verified, false, "发送新请求前必须清除父组件的旧验证结果");
      const result = deferred<unknown>();
      requests.push({ args, result });
      return result.promise;
    } },
    "lucide-react": Object.fromEntries(["CheckCircle2", "Fingerprint", "Loader2", "X", "XCircle", "Zap"].map((name) => [name, name])),
    "@/components/ui/button": { Button: "Button" },
    "./i18n": { t: (value: string) => value, tf: (value: string, args: string[]) => value.replace(/\{(\d+)\}/g, (_, index) => args[Number(index)]) },
    "./AppSelect": { AppSelect: "AppSelect" },
    "./gateway-model": { maskAccountName: (value: string) => value, maskAccountText, subscriptionBlockReason },
    "./gateway-ui": { Avatar: "Avatar" },
    // 弹窗外壳：Esc 走 useModalShell 的 onClose。
    "./use-modal-shell": { useModalShell: ({ onClose }: { onClose: () => void }) => {
      escape = onClose;
      return { backdropProps: {}, dialogProps: {}, requestClose: async () => onClose() };
    } },
    "./provider-test": probeModel,
    "./ProviderFingerprintDialog": { ProviderFingerprintDialog: "ProviderFingerprintDialog" },
    "./ProviderFormDialog.css": {},
  };
  vm.runInNewContext(source, {
    exports, document: { body: {} },
    require: (name: string) => {
      assert.ok(name in modules, `unexpected import ${name}`);
      return modules[name];
    },
  });
  return {
    requests, results,
    render: () => {
      cursor = 0;
      return exports.ProviderTestDialog({
        entry, keyId: null, initialModel: options.initialModel, lockModel: options.lockModel,
        onStart: () => { starts += 1; verified = false; },
        onResult: (result: probeModel.ProviderProbeResult) => { results.push(result); verified = result.ok === true; },
        onClose: () => { closes += 1; },
        onEditSubscription: () => { policyEdits += 1; },
      }) as Element;
    },
    starts: () => starts,
    verified: () => verified,
    cancellations: () => cancellations,
    closes: () => closes,
    policyEdits: () => policyEdits,
    escape: () => escape(),
    unmount: () => { cleanups.forEach((cleanup) => cleanup()); cleanups.clear(); },
  };
}

function children(element: any): Element[] {
  if (element == null || typeof element !== "object") return [];
  if (Array.isArray(element)) return element.flatMap(children);
  return [element, ...children(element.props?.children)];
}

function text(element: any): string {
  if (element == null || typeof element === "boolean") return "";
  if (Array.isArray(element)) return element.map(text).join("");
  return typeof element === "object" ? text(element.props?.children) : String(element);
}

function find(tree: Element, predicate: (element: Element) => boolean): Element {
  const found = children(tree).find(predicate);
  assert.ok(found);
  return found;
}

function start(tree: Element) {
  find(tree, (element) => element.type === "form").props.onSubmit({ preventDefault() {} });
}

function cancel(tree: Element) {
  find(tree, (element) => element.type === "Button" && text(element) === "取消测试").props.onClick();
}

test("音频测试只发给所选订阅，完整显示返回标识，不复用另一个账号的结果", async () => {
  const f = harness({ account: "chatgpt", models: ["gpt-6.3-astra", "other"],
    credentials: ["secondary", "official"].map(id => ({ id, kind: "account", label: id, settings: {}, plan: "Plus" })) });
  const select = (label: string, value: string) => find(f.render(), e => e.props?.ariaLabel === label).props.onChange(value);
  assert.equal(f.requests.length, 0);
  start(f.render());
  assert.equal(f.requests[0].args.audio, false);
  assert.equal(f.requests[0].args.accountId, "official");
  f.requests[0].result.resolve(response());
  await flush();
  select("测试用的账号", "secondary");
  select("测试类型", "audio");
  start(f.render());
  assert.equal(f.requests[1].args.audio, true);
  assert.equal(f.requests[1].args.accountId, "secondary");
  f.requests[1].result.resolve({ ...response(), audio: true, reportedModels: [
    { source: "openai-model", model: "fixture-pro1-exp" },
    { source: "response.model", model: "fixture" },
  ] });
  await flush();
  assert.match(text(f.render()), /openai-model: fixture-pro1-exp\nresponse.model: fixture/);
  select("测试用的账号", "official");
  assert.doesNotMatch(text(f.render()), /fixture-pro1-exp/);
  select("测试用的模型", "other");
  assert.doesNotMatch(text(f.render()), /测试类型/);
  start(f.render());
  assert.equal(f.requests[2].args.audio, false);
  f.unmount();
});

test("限定供应商的自定义模型即使不在已列模型中，显示与实际请求仍保持一致", async () => {
  for (const models of [["listed-model"], []]) {
    const f = harness({ initialModel: "custom-model", lockModel: true, models });
    const tree = f.render();
    const select = find(tree, (element) => element.type === "AppSelect" && element.props.ariaLabel === "测试用的模型");
    assert.equal(select.props.value, "custom-model");
    assert.equal(select.props.disabled, true, "锁定模型时不能通过下拉改成别的模型");
    assert.ok(select.props.options.some((item: { value: string; label: string }) => item.value === "custom-model" && item.label === "custom-model"));
    assert.doesNotMatch(text(tree), /还没有模型/);
    start(tree);
    assert.equal(f.starts(), 1);
    assert.equal(f.requests[0].args.model, "custom-model");
    assert.equal(f.requests[0].args.id, "provider");
    f.requests[0].result.resolve(response());
    await flush();
    assert.equal(f.verified(), true);
    f.unmount();
  }
});

test("普通供应商测试仍可选择模型，进行中的重复提交不会重复触发回调或后台请求", async () => {
  const f = harness({ models: ["first", "second"] });
  let tree = f.render();
  const select = find(tree, (element) => element.type === "AppSelect");
  assert.equal(select.props.disabled, false);
  select.props.onChange("second");
  tree = f.render();
  start(tree);
  start(tree);
  assert.equal(f.requests.length, 1);
  assert.equal(f.starts(), 1);
  assert.equal(f.requests[0].args.model, "second");
  assert.equal(find(f.render(), (element) => element.type === "AppSelect").props.disabled, true);
  f.requests[0].result.resolve(response());
  await flush();
  f.unmount();
});

test("ChatGPT账号无策略或旧授权为false时均可直接测试，不显示额外授权入口", async () => {
  for (const permitted of [undefined, false, true]) {
    const f = harness({ account: "chatgpt", permitted });
    const tree = f.render();
    assert.doesNotMatch(text(tree), /授权|设置订阅消费/);
    assert.equal(find(tree, (element) => element.type === "Button" && element.props.type === "submit").props.disabled, false);
    start(tree);
    assert.equal(f.requests.length, 1);
    assert.equal(f.starts(), 1);
    assert.equal(f.policyEdits(), 0);
    f.requests[0].result.resolve(response());
    await flush();
    assert.equal(f.verified(), true);
    f.unmount();
  }
});

test("ChatGPT和其他订阅账号不需要消费授权开关", async () => {
  for (const account of ["chatgpt", "copilot"]) {
    const f = harness({ account });
    const tree = f.render();
    assert.doesNotMatch(text(tree), /此账号尚未授权网关使用/);
    start(tree);
    assert.equal(f.requests.length, 1);
    f.requests[0].result.resolve(response());
    await flush();
    assert.equal(f.verified(), true);
    f.unmount();
  }
});

test("显式配置策略后5h或7d用尽时禁用测试，程序化提交也不发请求", () => {
  for (const windowMinutes of [300, 10080]) {
    const f = harness({ account: "chatgpt", policy: defaultSubscriptionPolicy(), quota: {
      updatedAtMs: Date.now(), windowsComplete: true, officialAllowed: true,
      windows: [{ windowMinutes, usedPercent: 100, resetsAtMs: null }],
    } });
    const tree = f.render();
    assert.equal(find(tree, element => element.type === "Button" && element.props.type === "submit").props.disabled, true);
    start(tree);
    assert.equal(f.requests.length, 0);
    assert.equal(f.starts(), 0);
    find(tree, (element) => element.type === "Button" && text(element) === "设置订阅额度").props.onClick();
    assert.equal(f.closes(), 1);
    assert.equal(f.policyEdits(), 1);
    f.unmount();
  }
});

test("未知或过期用量默认允许测试，显式block才禁用且程序化提交也被拦截", async () => {
  for (const unknownUsage of [undefined, "allow", "block"] as const) {
    const f = harness({ account: "chatgpt", policy: unknownUsage ? { unknownUsage } : undefined, quota: {
      updatedAtMs: 1, windowsComplete: true, officialAllowed: true,
      windows: [{ windowMinutes: 300, usedPercent: 100, resetsAtMs: 2 }],
    } });
    const tree = f.render();
    const blocked = unknownUsage === "block";
    assert.equal(find(tree, element => element.type === "Button" && element.props.type === "submit").props.disabled, blocked);
    start(tree);
    assert.equal(f.requests.length, blocked ? 0 : 1);
    assert.equal(f.starts(), blocked ? 0 : 1);
    if (!blocked) {
      f.requests[0].result.resolve(response());
      await flush();
      assert.equal(f.verified(), true);
    }
    f.unmount();
  }
});

test("成功后每次重测同步清除父级验证，失败状态、异常和后台取消均不会复用旧成功", async () => {
  for (const outcome of ["failed", "throw", "cancelled", "probe-failed"] as const) {
    const f = harness({ initialModel: "custom-model" });
    start(f.render());
    f.requests[0].result.resolve(response());
    await flush();
    assert.equal(f.verified(), true);
    start(f.render());
    assert.equal(f.starts(), 2);
    assert.equal(f.verified(), false, "重测的响应到达前即失效");
    if (outcome === "throw") f.requests[1].result.reject(new Error("fixture network error"));
    else if (outcome === "probe-failed") f.requests[1].result.resolve(response(false));
    else f.requests[1].result.resolve({ status: outcome, message: "fixture command failed" });
    await flush();
    assert.equal(f.verified(), false, outcome);
    assert.equal(f.results.length, outcome === "probe-failed" ? 2 : 1);
    f.unmount();
  }
});

test("手动取消重测后，旧成功响应迟到也不会恢复父级验证", async () => {
  const f = harness({ initialModel: "custom-model" });
  start(f.render());
  f.requests[0].result.resolve(response());
  await flush();
  start(f.render());
  cancel(f.render());
  assert.equal(f.cancellations(), 1);
  assert.equal(f.verified(), false);
  f.requests[1].result.resolve(response());
  await flush();
  assert.equal(f.results.length, 1);
  assert.equal(f.verified(), false);
  f.unmount();
});

test("关闭或卸载时取消进行中的请求，迟到响应不再触发结果回调", async () => {
  for (const action of ["close", "unmount"] as const) {
    const f = harness({ initialModel: "custom-model" });
    start(f.render());
    if (action === "close") {
      f.escape();
      assert.equal(f.closes(), 1);
    } else f.unmount();
    assert.equal(f.cancellations(), 1);
    f.requests[0].result.resolve(response());
    await flush();
    assert.equal(f.results.length, 0);
    assert.equal(f.verified(), false);
    if (action === "close") f.unmount();
  }
});
