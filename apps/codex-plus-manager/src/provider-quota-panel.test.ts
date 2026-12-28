import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import * as gateway from "./gateway-model.ts";
import * as timeline from "./quota-timeline.ts";

type Element = { type: string; props: Record<string, any> };
const text = (node: any): string => node == null || typeof node === "boolean" ? "" : Array.isArray(node) ? node.map(text).join("") : typeof node === "object" ? text(node.props?.children) : String(node);
const elements = (node: any): Element[] => node == null || typeof node !== "object" ? [] : Array.isArray(node) ? node.flatMap(elements) : [node, ...elements(node.props?.children)];

function harness(options?: {
  now?: () => number;
  invoke?: (cmd: string, args: unknown) => Promise<unknown>;
}) {
  const hooks: any[] = [];
  let cursor = 0;
  const pendingEffects: Array<{ fn: () => void | (() => void); deps?: unknown[] }> = [];
  const prevDeps: Array<unknown[] | undefined> = [];
  const cleanups: Array<(() => void) | undefined> = [];
  const timeouts: Array<{ id: number; delay: number; fn: () => void; cleared: boolean }> = [];
  let nextTimerId = 1;
  const jsx = (type: unknown, props: unknown) => ({ type, props });
  const modules: Record<string, unknown> = {
    react: {
      useMemo: (fn: () => unknown) => fn(),
      useState: (initial: any) => {
        const index = cursor++;
        if (!(index in hooks)) hooks[index] = typeof initial === "function" ? initial() : initial;
        return [hooks[index], (value: any) => { hooks[index] = typeof value === "function" ? value(hooks[index]) : value; }];
      },
      useEffect: (fn: () => void | (() => void), deps?: unknown[]) => {
        const index = cursor++;
        const previous = prevDeps[index];
        const changed = !previous || !deps || deps.length !== previous.length || deps.some((v, i) => !Object.is(v, previous[i]));
        if (changed) {
          prevDeps[index] = deps;
          pendingEffects.push({ fn, deps });
        }
      },
      useId: () => "quota-tooltip",
    },
    "react/jsx-runtime": { jsx, jsxs: jsx, Fragment: "Fragment" },
    "@tauri-apps/api/core": {
      invoke: options?.invoke ?? (() => assert.fail("collapsed quota details must not read history")),
    },
    "lucide-react": { RefreshCw: "RefreshCw", CalendarDays: "CalendarDays", ChartLine: "ChartLine" },
    "./components/ui/button": { Button: "button" },
    "./i18n": { getLanguage: () => "zh", intlLocale: () => "zh-CN", t: (s: string) => s, tf: (s: string, args: unknown[]) => s.replace(/\{(\d+)\}/g, (_, n) => String(args[Number(n)])) },
    "./gateway-model": gateway,
    "./quota-timeline": timeline,
    "./AppSelect": { AppSelect: "select" },
    "./QuotaHistory": { QuotaHistory: "history" },
    "./QuotaCalendar": { QuotaCalendar: "calendar" },
    "./ProviderQuotaPanel.css": {},
  };
  const exports: Record<string, any> = {};
  const CustomDate = options?.now
    ? class extends Date {
        static override now() { return options.now!(); }
      }
    : Date;
  const context = {
    exports,
    Date: CustomDate,
    setInterval: () => nextTimerId++,
    clearInterval: () => {},
    setTimeout: (fn: () => void, delay = 0) => {
      const id = nextTimerId++;
      timeouts.push({ id, delay, fn, cleared: false });
      return id;
    },
    clearTimeout: (id: number) => {
      const found = timeouts.find(item => item.id === id);
      if (found) found.cleared = true;
    },
    require: (name: string) => { assert.ok(name in modules, `unexpected import ${name}`); return modules[name]; },
  };
  vm.runInNewContext(ts.transpileModule(readFileSync(new URL("./ProviderQuotaPanel.tsx", import.meta.url), "utf8") + "\nexport { QuotaChart, QuotaCard };", {
    compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
  }).outputText, context);
  return {
    render: (name: string, props: unknown) => { cursor = 0; return exports[name](props) as Element; },
    flushEffects: () => {
      while (pendingEffects.length) {
        const effect = pendingEffects.shift()!;
        const cleanup = effect.fn();
        if (typeof cleanup === "function") cleanups.push(cleanup);
      }
    },
    timeouts,
  };
}

function account(): gateway.GatewayPoolEntry {
  const now = Date.now();
  return { id: "a", name: "GPT account", account: "chatgpt", baseUrl: "", protocol: "responses", official: true, models: [], keyCount: 1, plan: "Plus", quota: {
    updatedAtMs: now, windows: [
      { windowMinutes: 300, usedPercent: 0, resetsAtMs: now + 18_000_000 },
      { windowMinutes: 10080, usedPercent: 100, resetsAtMs: now + 86_400_000 },
    ],
  } };
}

test("原有账号详情显示剩余比例和具体重置日期，未知 Credit 不显示为零", () => {
  const entry = account();
  const ui = harness();
  let tree = ui.render("AccountQuotaDetails", { entry });
  assert.match(text(tree), /剩余 100%/);
  assert.match(text(tree), /剩余 0%/);
  assert.match(text(tree), /Credit 状态：未知/);
  assert.equal(elements(tree).filter(e => e.type === "time").length, 2);
  entry.quota!.updatedAtMs = 0;
  tree = ui.render("AccountQuotaDetails", { entry });
  assert.doesNotMatch(text(tree), /剩余 \d+%/);
  assert.equal(elements(tree).find(e => e.props?.role === "progressbar")!.props["aria-valuenow"], undefined);
});

test("供应商详情按实际时长显示窗口，用量页日历由账号卡片挂载", () => {
  const entry = account();
  entry.quota!.windows = [
    { windowMinutes: 180, usedPercent: 20, resetsAtMs: null },
    { windowMinutes: 2880, usedPercent: 30, resetsAtMs: null },
  ];
  const tree = harness().render("AccountQuotaDetails", { entry });
  assert.match(text(tree), /3 小时/);
  assert.match(text(tree), /2 天/);
  assert.doesNotMatch(text(tree), /5 小时|每周/);
  const providers = readFileSync(new URL("./GatewayProviders.tsx", import.meta.url), "utf8");
  const usage = readFileSync(new URL("./GatewayUsage.tsx", import.meta.url), "utf8");
  assert.doesNotMatch(providers, /QuotaCards|QuotaCalendar|ProviderQuotaTimeline/);
  assert.match(usage, /<QuotaCards entries=\{quotas\}/);
  assert.doesNotMatch(usage, /QuotaCalendar/);
  const panel = readFileSync(new URL("./ProviderQuotaPanel.tsx", import.meta.url), "utf8");
  assert.match(panel, /<QuotaCalendar\s[^>]+entry=\{entry\}\s+minutes=\{calendarWindow.minutes\}/);
});

test("美元折算只显示当前且未过期的额度采样", () => {
  const entry = account();
  const now = entry.quota!.updatedAtMs;
  const values = [{ windowMinutes: 300, toMs: now, usedPercent: 0, deltaPercent: 10,
    observedCostUsd: 5, equivalentFullUsd: 50, remainingUsd: 50, requestCount: 5, confidence: "medium", note: "参考" }];
  const ui = harness();
  const render = (at: number) => text(ui.render("QuotaChart", { entry, windows: entry.quota!.windows, history: [], values, now: at }));
  assert.match(render(now), /剩余约 \$50/);
  assert.doesNotMatch(render(now + 3_600_000), /剩余约 \$/);
  values[0].toMs -= 1;
  assert.doesNotMatch(render(now), /剩余约 \$/);
});

test("挂载后 30 秒内刷新额度，用量卡片和详情不因时钟滞后退化为未知或待刷新", () => {
  let clock = 1_797_951_300_000;
  const makeEntry = (at: number, fiveUsed: number, weekUsed: number): gateway.GatewayPoolEntry => ({
    id: "t2",
    name: "T2",
    account: "chatgpt",
    baseUrl: "",
    protocol: "responses",
    official: true,
    models: [],
    keyCount: 1,
    plan: "ChatGPT Team",
    quota: {
      updatedAtMs: at,
      windows: [
        { windowMinutes: 300, usedPercent: fiveUsed, resetsAtMs: at + 5_000_000, observedAtMs: at },
        { windowMinutes: 10080, usedPercent: weekUsed, resetsAtMs: at + 300_000_000, observedAtMs: at },
      ],
    },
  });

  // 1) 账号详情页在 30s 定时刷新前收到新采样，不能退化为「待刷新」。
  const detailsUi = harness({ now: () => clock });
  detailsUi.render("AccountQuotaDetails", { entry: makeEntry(clock - 60_000, 10, 20) });
  clock += 5_000;
  const refreshed = makeEntry(clock, 20, 35);
  const detailsText = text(detailsUi.render("AccountQuotaDetails", { entry: refreshed }));
  assert.match(detailsText, /剩余 80%/);
  assert.match(detailsText, /剩余 65%/);
  assert.doesNotMatch(detailsText, /待刷新/);

  // 2) 用量页配额卡片在 30s 定时刷新前收到新采样，传给 QuotaChart 的 now 不能滞后于采样时间。
  clock = 1_797_951_300_000;
  const cardsUi = harness({ now: () => clock });
  cardsUi.render("QuotaCards", { entries: [makeEntry(clock - 60_000, 10, 20)] });
  clock += 5_000;
  const freshEntry = makeEntry(clock, 20, 35);
  const cardsTree = cardsUi.render("QuotaCards", { entries: [freshEntry] });
  const cardEl = elements(cardsTree).find(e => typeof e.type === "function" && e.props?.entry?.id === "t2");
  assert.ok(cardEl, "应渲染 QuotaCard");
  const chartUi = harness({ now: () => clock });
  const chartText = text(chartUi.render("QuotaChart", {
    entry: freshEntry,
    windows: freshEntry.quota!.windows,
    history: [],
    values: [],
    now: cardEl.props.now,
  }));
  assert.match(chartText, /剩余 80%/);
  assert.match(chartText, /剩余 65%/);
  assert.doesNotMatch(chartText, /未知|未提供重置时间|等待首次额度采样|未报告/);
});

test("新采样比渲染端时钟超前数毫秒时安排短延迟补刷，明显未来读数仍拦截", () => {
  let clock = 1_797_951_300_000;
  const makeEntry = (at: number): gateway.GatewayPoolEntry => ({
    id: "t2",
    name: "T2",
    account: "chatgpt",
    baseUrl: "",
    protocol: "responses",
    official: true,
    models: [],
    keyCount: 1,
    plan: "ChatGPT Team",
    quota: {
      updatedAtMs: at,
      windows: [
        { windowMinutes: 300, usedPercent: 20, resetsAtMs: at + 5_000_000, observedAtMs: at },
      ],
    },
  });

  // 模拟 Windows GetSystemTimePreciseAsFileTime 与 WebView2 Date.now() 25ms 精度差。
  const ui = harness({ now: () => clock });
  const slightlyAhead = makeEntry(clock + 25);
  ui.render("AccountQuotaDetails", { entry: slightlyAhead });
  ui.flushEffects();
  const activeTimeouts = ui.timeouts.filter(item => !item.cleared);
  assert.equal(activeTimeouts.length, 1, "小幅时钟领先应安排短延迟补刷");
  assert.ok(activeTimeouts[0].delay > 0 && activeTimeouts[0].delay <= 200, `补刷延迟应短，实际 ${activeTimeouts[0].delay}ms`);
  clock += 45;
  activeTimeouts[0].fn();
  assert.match(text(ui.render("AccountQuotaDetails", { entry: slightlyAhead })), /剩余 80%/);

  // 明显位于未来（+60s）的异常时间戳不应安排补刷，仍按未知处理。
  const futureUi = harness({ now: () => clock });
  const farFuture = makeEntry(clock + 60_000);
  const futureTree = futureUi.render("AccountQuotaDetails", { entry: farFuture });
  futureUi.flushEffects();
  assert.equal(futureUi.timeouts.filter(item => !item.cleared).length, 0);
  assert.match(text(futureTree), /待刷新/);
});
