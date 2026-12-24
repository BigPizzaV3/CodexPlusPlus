import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { maskAccountText, subscriptionBlockReason, type GatewayPoolEntry, type ProviderQuota } from "./gateway-model.ts";
import * as probeModel from "./provider-test.ts";
import * as fpModel from "./model-fingerprint.ts";
import { defaultSubscriptionPolicy, type SubscriptionPolicyInput } from "./subscription-policy.ts";

const source = ts.transpileModule(readFileSync(new URL("./ProviderFingerprintDialog.tsx", import.meta.url), "utf8"), {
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

function findNode(node: any, predicate: (el: Element) => boolean): Element | null {
  if (!node || typeof node !== "object") return null;
  if (Array.isArray(node)) {
    for (const item of node) {
      const hit = findNode(item, predicate);
      if (hit) return hit;
    }
    return null;
  }
  if (typeof node.type === "string" && node.props && predicate(node)) return node;
  return node.props?.children ? findNode(node.props.children, predicate) : null;
}

function harness(options: { policy?: SubscriptionPolicyInput; quota?: ProviderQuota } = {}) {
  const entry: GatewayPoolEntry = {
    id: "provider-fp",
    name: "Fixture Provider",
    baseUrl: "https://fixture.invalid/v1",
    protocol: "responses",
    official: false,
    models: ["gpt-5.4"],
    keyCount: 1,
    keys: [{ id: "k1", name: "Main", masked: "sk-...9876" }],
    subscriptionPolicy: options.policy ?? defaultSubscriptionPolicy(),
    quota: options.quota,
  };
  const hooks: any[] = [];
  const cleanups = new Map<number, () => void>();
  const runRequests: Array<{ args: Record<string, unknown>; result: ReturnType<typeof deferred<unknown>> }> = [];
  let cursor = 0;
  let bankCalls = 0;
  let cancellations = 0;
  let closes = 0;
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
      useId: () => "provider-fp-title",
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
    "@tauri-apps/api/core": {
      invoke: (command: string, args: Record<string, unknown>) => {
        if (command === "get_fingerprint_bank_status") {
          bankCalls += 1;
          return Promise.resolve({
            status: "ok",
            message: "ok",
            ready: true,
            builtAt: "2026-12-01T00:00:00Z",
            modelCount: 42,
            detectorSha256: "abc",
            updatedAtMs: 123,
            source: "https://lm.ikale.io/data/",
          });
        }
        if (command === "cancel_gateway_model_fingerprint") {
          cancellations += 1;
          return Promise.resolve({ status: "ok", message: "cancelled" });
        }
        if (command === "run_gateway_model_fingerprint") {
          const result = deferred<unknown>();
          runRequests.push({ args, result });
          return result.promise;
        }
        throw new Error(`unexpected command ${command}`);
      },
    },
    "lucide-react": Object.fromEntries(
      ["AlertTriangle", "CheckCircle2", "Database", "Fingerprint", "Loader2", "RefreshCw", "X", "XCircle"].map((name) => [name, name]),
    ),
    "@/components/ui/button": { Button: "Button" },
    "./i18n": { t: (value: string) => value, tf: (value: string, args: string[]) => value.replace(/\{(\d+)\}/g, (_, i) => args[Number(i)]) },
    "./AppSelect": { AppSelect: "AppSelect" },
    "./gateway-model": { maskAccountName: (value: string) => value, maskAccountText, subscriptionBlockReason },
    "./gateway-ui": { Avatar: "Avatar" },
    "./use-modal-shell": {
      useModalShell: ({ onClose }: { onClose: () => void }) => ({
        backdropProps: {},
        dialogProps: {},
        requestClose: async () => onClose(),
      }),
    },
    "./provider-test": probeModel,
    "./model-fingerprint": fpModel,
    "./ProviderFormDialog.css": {},
  };

  vm.runInNewContext(source, {
    exports,
    document: { body: {} },
    require: (name: string) => {
      assert.ok(name in modules, `unexpected import ${name}`);
      return modules[name];
    },
  });

  return {
    runRequests,
    bankCalls: () => bankCalls,
    cancellations: () => cancellations,
    closes: () => closes,
    unmount: () => {
      for (const cleanup of cleanups.values()) cleanup();
      cleanups.clear();
    },
    render: () => {
      cursor = 0;
      return exports.ProviderFingerprintDialog({
        entry,
        keyId: "k1",
        initialModel: "gpt-5.4",
        onClose: () => { closes += 1; },
      });
    },
  };
}

test("模型指纹弹窗：仅显式提交时触发，支持取消与卸载中止，并丢弃过期响应", async () => {
  const ui = harness();
  let tree = ui.render();
  await flush();
  assert.equal(ui.bankCalls(), 1, "打开弹窗时查询一次本地参考库状态");
  assert.equal(ui.runRequests.length, 0, "不得自动发送指纹探测请求");

  const form = findNode(tree, (el) => el.type === "form");
  assert.ok(form);
  form.props.onSubmit({ preventDefault: () => {} });
  assert.equal(ui.runRequests.length, 1);
  assert.deepEqual({ ...ui.runRequests[0].args }, {
    id: "provider-fp",
    model: "gpt-5.4",
    keyId: "k1",
    accountId: null,
    rounds: 3,
    reasoningEffort: null,
    autoDownload: true,
  });

  // 运行中取消：通知后端中止，并且旧结果回来时不再展示。
  tree = ui.render();
  const cancelButton = findNode(tree, (el) => el.type === "Button" && el.props.children === "取消测试");
  assert.ok(cancelButton);
  cancelButton.props.onClick();
  assert.equal(ui.cancellations(), 1);

  ui.runRequests[0].result.resolve({
    status: "ok",
    ok: true,
    decision: "scored",
    model: "gpt-5.4",
    wireApi: "responses",
    prediction: "gpt-5.4",
    predictionName: "GPT-5.4",
    familyPrediction: "gpt",
    familyPredictionName: "GPT",
    candidates: [],
    reportedModels: [],
    rounds: [],
    usedOutputs: 3,
    totalInputTokens: 300,
    totalOutputTokens: 1800,
    totalMs: 1000,
    bankBuiltAt: "2026-12-01T00:00:00Z",
    bankModelCount: 42,
    stopped: "",
    error: "",
    category: "",
    keyId: "k1",
    keyName: "Main",
    keyTail: "9876",
  });
  await flush();
  tree = ui.render();
  assert.equal(findNode(tree, (el) => el.props?.className === "pt-result pfp-result"), null, "取消后的旧响应不得覆盖界面");

  // 再次发起并卸载弹窗：也必须通知后端中止。
  const form2 = findNode(tree, (el) => el.type === "form");
  assert.ok(form2);
  form2.props.onSubmit({ preventDefault: () => {} });
  assert.equal(ui.runRequests.length, 2);
  ui.unmount();
  assert.equal(ui.cancellations(), 2);
});

test("模型指纹弹窗：支持选择思考档位并在切换时清空旧结果 (#3935)", async () => {
  const ui = harness();
  let tree = ui.render();
  await flush();

  const effortSelect = findNode(tree, (el) => el.type === "AppSelect" && el.props.ariaLabel === "思考档位");
  assert.ok(effortSelect, "应渲染思考档位选择器");
  assert.equal(effortSelect.props.value, "");
  assert.deepEqual(
    Array.from(effortSelect.props.options, (item: { value: string }) => item.value),
    ["", "none", "minimal", "low", "medium", "high"],
  );

  // 选低档位后提交，应把 reasoningEffort: "low" 传给后端。
  effortSelect.props.onChange("low");
  tree = ui.render();
  const form = findNode(tree, (el) => el.type === "form");
  assert.ok(form);
  form.props.onSubmit({ preventDefault: () => {} });
  assert.equal(ui.runRequests.length, 1);
  assert.equal(ui.runRequests[0].args.reasoningEffort, "low");

  ui.runRequests[0].result.resolve({
    status: "ok",
    ok: true,
    decision: "scored",
    model: "gpt-5.4",
    wireApi: "responses",
    prediction: "gpt-5.4",
    predictionName: "GPT-5.4",
    familyPrediction: "gpt",
    familyPredictionName: "GPT",
    candidates: [],
    reportedModels: [],
    rounds: [],
    usedOutputs: 3,
    totalInputTokens: 300,
    totalOutputTokens: 1800,
    totalMs: 1000,
    bankBuiltAt: "2026-12-01T00:00:00Z",
    bankModelCount: 42,
    stopped: "",
    error: "",
    category: "",
    keyId: "k1",
    keyName: "Main",
    keyTail: "9876",
  });
  await flush();
  tree = ui.render();
  assert.ok(findNode(tree, (el) => el.props?.className === "pt-result pfp-result"));

  // 切换回默认（不指定）后：清空旧结果，且再次提交传 reasoningEffort: null。
  const effortSelectAfter = findNode(tree, (el) => el.type === "AppSelect" && el.props.ariaLabel === "思考档位");
  assert.ok(effortSelectAfter);
  effortSelectAfter.props.onChange("");
  tree = ui.render();
  assert.equal(findNode(tree, (el) => el.props?.className === "pt-result pfp-result"), null);

  const form2 = findNode(tree, (el) => el.type === "form");
  assert.ok(form2);
  form2.props.onSubmit({ preventDefault: () => {} });
  assert.equal(ui.runRequests.length, 2);
  assert.equal(ui.runRequests[1].args.reasoningEffort, null);

  ui.unmount();
});
