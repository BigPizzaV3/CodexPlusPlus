// 额度恢复后自动继续：状态机、持久化、多实例互斥、错误分类与浮标行为测试。
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";

const fragmentDir = path.resolve(import.meta.dirname, "../../../assets/inject/renderer-inject");

function loadShardExports(overrides: Record<string, unknown> = {}) {
  const source = readFileSync(path.join(fragmentDir, "83-quota-auto-continue.js"), "utf8");
  const timers = new Map<number, { fn: () => void; delay: number }>();
  let nextTimerId = 1;
  const toasts: Array<{ message: string; options: unknown }> = [];
  const win: Record<string, unknown> = {
    setTimeout(fn: () => void, delay: number) {
      const id = nextTimerId++;
      timers.set(id, { fn, delay });
      return id;
    },
    clearTimeout(id: number) {
      timers.delete(id);
    },
    addEventListener() {},
    removeEventListener() {},
  };
  const scope: Record<string, unknown> = {
    window: win,
    globalThis: win,
    document: { body: null, getElementById: () => null, createElement: () => ({ style: {}, setAttribute() {}, appendChild() {}, addEventListener() {}, querySelector: () => null }) },
    navigator: {},
    localStorage: createMemoryStorage(),
    setTimeout: win.setTimeout,
    clearTimeout: win.clearTimeout,
    codexPlusSettings: () => ({ quotaAutoContinue: false }),
    codexPlusL: (zh: string, _en: string) => zh,
    codexPlusInjectionStillCurrent: () => true,
    showToast: (message: string, options: unknown) => {
      toasts.push({ message, options });
    },
    postJson: async () => ({ status: "ok", source: "relay", state: "unknown", observedAtMs: null, resetAtMs: null }),
    ...overrides,
  };
  const exported = new Function(
    "scope",
    `with (scope) {\n${source}\nreturn {
      createQuotaAutoContinueController,
      classifyQuotaFailureTurn,
      evaluateCodexRateLimits,
      quotaAutoContinueChipId,
      quotaAutoContinueStorageKey,
      quotaAutoContinueController,
    };}`,
  )(scope);
  return { ...exported, timers, toasts };
}

function createMemoryStorage() {
  const data = new Map<string, string>();
  return {
    data,
    getItem(key: string) {
      return data.has(key) ? data.get(key)! : null;
    },
    setItem(key: string, value: string) {
      data.set(key, String(value));
    },
    removeItem(key: string) {
      data.delete(key);
    },
  };
}

function createFakeWebLocks() {
  const held = new Set<string>();
  return {
    held,
    async request(name: string, options: { ifAvailable?: boolean }, callback: (lock: unknown) => Promise<unknown>) {
      if (held.has(name)) {
        if (options?.ifAvailable) return callback(null);
        throw new Error("unexpected blocking lock request");
      }
      held.add(name);
      try {
        return await callback({ name });
      } finally {
        held.delete(name);
      }
    },
  };
}

type TurnFixture = {
  id: string;
  status: string;
  error?: unknown;
  completedAtMs?: number;
  startedAtMs?: number;
  madeProgress?: boolean;
};

type ThreadFixture = {
  exists?: boolean;
  archived?: boolean;
  ephemeral?: boolean;
  local?: boolean;
  shared?: boolean;
  canAcceptDirectInput?: boolean;
  running?: boolean;
  hasPendingRequests?: boolean;
  updatedAt?: number | null;
  statusType?: string;
  model?: string;
  title?: string;
  turns: TurnFixture[];
};

function makeHarness(overrides: {
  enabled?: boolean;
  current?: boolean;
  nowMs?: number;
  storage?: ReturnType<typeof createMemoryStorage>;
  locks?: ReturnType<typeof createFakeWebLocks> | null;
  threads?: Record<string, ThreadFixture>;
  quota?: Record<string, { source: string; state: string; observedAtMs: number | null; resetAtMs: number | null }>;
  onSend?: (threadId: string, text: string) => Promise<void> | void;
} = {}) {
  const shard = loadShardExports();
  let enabled = overrides.enabled ?? true;
  let current = overrides.current ?? true;
  let nowMs = overrides.nowMs ?? 1_750_000_000_000;
  const storage = overrides.storage ?? createMemoryStorage();
  const locks = overrides.locks === undefined ? createFakeWebLocks() : overrides.locks;
  const threads: Record<string, ThreadFixture> = overrides.threads ?? {};
  const quotaByModel: Record<string, { source: string; state: string; observedAtMs: number | null; resetAtMs: number | null }> = overrides.quota ?? {};
  const scheduled = new Map<number, { fn: () => void; delay: number }>();
  let timerSeq = 1;
  let metaReads = 0;
  let turnReads = 0;
  let quotaReads = 0;
  const sent: Array<{ threadId: string; text: string }> = [];
  const toasts: Array<{ message: string; options: unknown }> = [];

  const controller = shard.createQuotaAutoContinueController({
    isEnabled: () => enabled,
    isCurrent: () => current,
    now: () => nowMs,
    storage,
    locks,
    setTimeout: (fn: () => void, delay: number) => {
      const id = timerSeq++;
      scheduled.set(id, { fn, delay });
      return id;
    },
    clearTimeout: (id: number) => {
      scheduled.delete(id);
    },
    readThreadMeta: async (threadId: string) => {
      metaReads += 1;
      const t = threads[threadId];
      if (!t || t.exists === false) return { exists: false };
      return {
        exists: true,
        archived: t.archived === true,
        ephemeral: t.ephemeral === true,
        local: t.local !== false,
        shared: t.shared === true,
        canAcceptDirectInput: t.canAcceptDirectInput !== false,
        running: t.running === true,
        hasPendingRequests: t.hasPendingRequests === true,
        updatedAt: t.updatedAt ?? null,
        statusType: t.statusType ?? "idle",
        model: t.model ?? "gpt-5.4",
        title: t.title ?? `会话 ${threadId}`,
      };
    },
    readThreadTurns: async (threadId: string) => {
      turnReads += 1;
      const t = threads[threadId];
      return t ? t.turns.map((turn) => ({ ...turn })) : [];
    },
    checkQuota: async (model: string) => {
      quotaReads += 1;
      return quotaByModel[model] ?? quotaByModel["*"] ?? {
        source: "gateway",
        state: "unknown",
        observedAtMs: null,
        resetAtMs: null,
      };
    },
    sendContinue: async (threadId: string, text: string) => {
      sent.push({ threadId, text });
      if (overrides.onSend) await overrides.onSend(threadId, text);
    },
    continueText: () => "额度已恢复，请从刚才中断的地方继续。",
    onToast: (message: string, options: unknown) => {
      toasts.push({ message, options });
    },
    onStateChange: () => {},
  });

  return {
    shard,
    controller,
    storage,
    locks,
    threads,
    quotaByModel,
    scheduled,
    sent,
    toasts,
    get metaReads() { return metaReads; },
    get turnReads() { return turnReads; },
    get quotaReads() { return quotaReads; },
    setEnabled(value: boolean) { enabled = value; },
    setCurrent(value: boolean) { current = value; },
    advance(ms: number) { nowMs += ms; },
    setNow(ms: number) { nowMs = ms; },
  };
}

test("默认关闭时不轮询、不发送", async () => {
  const h = makeHarness({
    enabled: false,
    threads: {
      t1: {
        updatedAt: 1_750_000_000_000,
        turns: [{ id: "turn-1", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: 1_750_000_000_000 }],
      },
    },
    quota: { "*": { source: "gateway", state: "available", observedAtMs: 1_750_000_010_000, resetAtMs: null } },
  });
  h.controller.setSelected("t1", true, "任务 1");
  h.controller.sync();
  assert.equal(h.scheduled.size, 0, "总开关关闭不能排轮询定时器");
  await h.controller.tick();
  assert.equal(h.metaReads, 0);
  assert.equal(h.sent.length, 0);
});

test("未选中的会话不轮询也不发送", async () => {
  const h = makeHarness({
    enabled: true,
    threads: {
      t1: {
        updatedAt: 1_750_000_000_000,
        turns: [{ id: "turn-1", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: 1_750_000_000_000 }],
      },
    },
    quota: { "*": { source: "gateway", state: "available", observedAtMs: 1_750_000_010_000, resetAtMs: null } },
  });
  h.controller.sync();
  assert.equal(h.scheduled.size, 0, "没有任何选中会话时不排定时器");
  await h.controller.tick();
  assert.equal(h.metaReads, 0);
  assert.equal(h.sent.length, 0);
});

test("usageLimitExceeded 且读数晚于失败只发送一次；读数早于失败 / 只到重置时间 / unknown 均不发", async () => {
  const failedAt = 1_750_000_000_000;
  const h = makeHarness({
    nowMs: failedAt + 5_000,
    threads: {
      t1: {
        updatedAt: failedAt,
        turns: [{ id: "turn-1", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: failedAt }],
      },
    },
    quota: {
      // 读数早于失败时间 → 不发
      "*": { source: "gateway", state: "available", observedAtMs: failedAt - 1_000, resetAtMs: null },
    },
  });
  h.controller.setSelected("t1", true, "任务 1");
  await h.controller.tick();
  assert.equal(h.sent.length, 0, "读数早于失败不能发送");

  // 读数等于失败时间 → 也不发
  h.quotaByModel["*"] = { source: "gateway", state: "available", observedAtMs: failedAt, resetAtMs: null };
  await h.controller.tick();
  assert.equal(h.sent.length, 0, "读数未严格晚于失败不能发送");

  // 只到了预计重置时间（limited 且 resetAtMs 已过，或 unknown）→ 不发
  h.quotaByModel["*"] = { source: "gateway", state: "limited", observedAtMs: failedAt + 1_000, resetAtMs: failedAt + 1_000 };
  h.advance(60_000);
  await h.controller.tick();
  assert.equal(h.sent.length, 0, "仅过预计重置时间不能发送");

  h.quotaByModel["*"] = { source: "gateway", state: "unknown", observedAtMs: null, resetAtMs: null };
  await h.controller.tick();
  assert.equal(h.sent.length, 0, "unknown 读数不能发送");

  // 拿到晚于失败时间的确认可用读数 → 发送一次
  h.quotaByModel["*"] = { source: "gateway", state: "available", observedAtMs: failedAt + 20_000, resetAtMs: null };
  await h.controller.tick();
  assert.equal(h.sent.length, 1);
  assert.equal(h.sent[0].threadId, "t1");
  assert.equal(h.sent[0].text, "额度已恢复，请从刚才中断的地方继续。");
  assert.equal(h.toasts.length, 1);

  // 再次 tick：同一个失败轮次绝不能重发
  await h.controller.tick();
  assert.equal(h.sent.length, 1, "同一失败轮次最多只发一次");
});

test("429 重试耗尽仅在后端同时报 limited 时进入等待，available 或 unknown 时当普通错误忽略", async () => {
  const failedAt = 1_750_000_000_000;
  const error429 = { codexErrorInfo: { responseTooManyFailedAttempts: { httpStatusCode: 429 } } };

  // 情况 1：后端直接报 available → 不算额度失败，绝不发
  const h1 = makeHarness({
    nowMs: failedAt + 10_000,
    threads: { t1: { updatedAt: failedAt, turns: [{ id: "turn-429-a", status: "failed", error: error429, completedAtMs: failedAt }] } },
    quota: { "*": { source: "gateway", state: "available", observedAtMs: failedAt + 5_000, resetAtMs: null } },
  });
  h1.controller.setSelected("t1", true, "任务 A");
  await h1.controller.tick();
  assert.equal(h1.sent.length, 0, "429 在 available 时不得触发自动继续");

  // 情况 2：后端报 unknown → 不进入等待
  const h2 = makeHarness({
    nowMs: failedAt + 10_000,
    threads: { t1: { updatedAt: failedAt, turns: [{ id: "turn-429-u", status: "failed", error: error429, completedAtMs: failedAt }] } },
    quota: { "*": { source: "gateway", state: "unknown", observedAtMs: null, resetAtMs: null } },
  });
  h2.controller.setSelected("t1", true, "任务 U");
  await h2.controller.tick();
  assert.equal(h2.sent.length, 0);
  // 之后变成 available 也不能发，因为从未被 limited 确认为额度失败
  h2.quotaByModel["*"] = { source: "gateway", state: "available", observedAtMs: failedAt + 20_000, resetAtMs: null };
  await h2.controller.tick();
  assert.equal(h2.sent.length, 0, "未被 limited 确认过的 429 后来变成 available 也不得发");

  // 情况 3：先看到 limited（确认是额度冷却导致的 429），之后恢复 available → 发送一次
  const h3 = makeHarness({
    nowMs: failedAt + 10_000,
    threads: { t1: { updatedAt: failedAt, turns: [{ id: "turn-429-l", status: "failed", error: error429, completedAtMs: failedAt }] } },
    quota: { "*": { source: "gateway", state: "limited", observedAtMs: failedAt + 5_000, resetAtMs: failedAt + 60_000 } },
  });
  h3.controller.setSelected("t1", true, "任务 L");
  await h3.controller.tick();
  assert.equal(h3.sent.length, 0);
  assert.equal(h3.controller.getEntry("t1")?.waiting?.confirmed, true);

  h3.quotaByModel["*"] = { source: "gateway", state: "available", observedAtMs: failedAt + 70_000, resetAtMs: null };
  await h3.controller.tick();
  assert.equal(h3.sent.length, 1);
});

test("运行中 / 有审批 / 最后一轮已变 / 归档 / 共享 / 非本机 / 手动停止 / 普通错误 均不发送", async () => {
  const failedAt = 1_750_000_000_000;
  const quotaFailTurn: TurnFixture = { id: "turn-q", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: failedAt };
  const cases: Array<[string, ThreadFixture]> = [
    ["running", { updatedAt: failedAt, running: true, turns: [quotaFailTurn] }],
    ["pendingRequests", { updatedAt: failedAt, hasPendingRequests: true, turns: [quotaFailTurn] }],
    ["archived", { updatedAt: failedAt, archived: true, turns: [quotaFailTurn] }],
    ["shared", { updatedAt: failedAt, shared: true, turns: [quotaFailTurn] }],
    ["remote", { updatedAt: failedAt, local: false, turns: [quotaFailTurn] }],
    ["missing", { exists: false, turns: [] }],
    ["interrupted", { updatedAt: failedAt, turns: [{ id: "turn-i", status: "interrupted", completedAtMs: failedAt }] }],
    ["otherError", { updatedAt: failedAt, turns: [{ id: "turn-e", status: "failed", error: { codexErrorInfo: "serverOverloaded" }, completedAtMs: failedAt }] }],
    ["completed", { updatedAt: failedAt, turns: [{ id: "turn-c", status: "completed", completedAtMs: failedAt }] }],
  ];
  for (const [label, fixture] of cases) {
    const h = makeHarness({
      nowMs: failedAt + 10_000,
      threads: { t1: fixture },
      quota: { "*": { source: "gateway", state: "available", observedAtMs: failedAt + 5_000, resetAtMs: null } },
    });
    h.controller.setSelected("t1", true, label);
    await h.controller.tick();
    assert.equal(h.sent.length, 0, `${label} 不得发送`);
  }

  // 发送前最后一刻最后一轮已变 → 不发送
  let checkCount = 0;
  const hChanged = makeHarness({
    nowMs: failedAt + 10_000,
    threads: { t1: { updatedAt: failedAt, turns: [quotaFailTurn] } },
    quota: { "*": { source: "gateway", state: "available", observedAtMs: failedAt + 5_000, resetAtMs: null } },
  });
  const origCheck = hChanged.quotaByModel["*"];
  // 模拟查完额度期间用户自己又发了一轮新消息
  const shard = loadShardExports();
  const sentChanged: string[] = [];
  let reads = 0;
  const ctrl = shard.createQuotaAutoContinueController({
    isEnabled: () => true,
    isCurrent: () => true,
    now: () => failedAt + 10_000,
    storage: createMemoryStorage(),
    locks: createFakeWebLocks(),
    setTimeout: () => 1,
    clearTimeout: () => {},
    readThreadMeta: async () => ({
      exists: true, archived: false, ephemeral: false, local: true, shared: false,
      canAcceptDirectInput: true, running: false, hasPendingRequests: false,
      updatedAt: failedAt + (++reads), statusType: "idle", model: "gpt-5.4", title: "变更测试",
    }),
    readThreadTurns: async () => {
      checkCount += 1;
      if (checkCount === 1) return [quotaFailTurn];
      return [quotaFailTurn, { id: "turn-user-new", status: "completed", completedAtMs: failedAt + 9_000 }];
    },
    checkQuota: async () => origCheck,
    sendContinue: async (id: string) => { sentChanged.push(id); },
    continueText: () => "继续",
    onToast: () => {},
    onStateChange: () => {},
  });
  ctrl.setSelected("t1", true, "变更测试");
  await ctrl.tick();
  assert.equal(sentChanged.length, 0, "发送前最后一刻发现最后一轮已变化，绝不能发送");
});

test("发送前先写已处理轮次 id，发送抛错后绝不重发", async () => {
  const failedAt = 1_750_000_000_000;
  const snapshotsBeforeSend: string[] = [];
  let storageRef: ReturnType<typeof createMemoryStorage>;
  const h = makeHarness({
    nowMs: failedAt + 10_000,
    threads: {
      t1: {
        updatedAt: failedAt,
        turns: [{ id: "turn-err", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: failedAt }],
      },
    },
    quota: { "*": { source: "gateway", state: "available", observedAtMs: failedAt + 5_000, resetAtMs: null } },
    onSend: async () => {
      snapshotsBeforeSend.push(storageRef.getItem(h.shard.quotaAutoContinueStorageKey) ?? "");
      throw new Error("network ambiguous error");
    },
  });
  storageRef = h.storage;
  h.controller.setSelected("t1", true, "抛错测试");
  await h.controller.tick();
  assert.equal(h.sent.length, 1);
  assert.ok(snapshotsBeforeSend[0]?.includes("turn-err"), "调用发送前必须先把轮次 id 落盘");

  // 后续再 tick 不重发
  await h.controller.tick();
  assert.equal(h.sent.length, 1, "发送结果不明/抛错后不得重发");
});

test("重启（重建实例共享同一存储）后仍保持选中与等待，且不重复发送", async () => {
  const failedAt = 1_750_000_000_000;
  const sharedStorage = createMemoryStorage();
  const threads: Record<string, ThreadFixture> = {
    t1: {
      updatedAt: failedAt,
      turns: [{ id: "turn-restart", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: failedAt }],
    },
  };

  // 实例 1：选中并进入 limited 等待
  const h1 = makeHarness({
    nowMs: failedAt + 5_000,
    storage: sharedStorage,
    threads,
    quota: { "*": { source: "gateway", state: "limited", observedAtMs: failedAt + 2_000, resetAtMs: failedAt + 60_000 } },
  });
  h1.controller.setSelected("t1", true, "跨重启任务");
  await h1.controller.tick();
  assert.equal(h1.sent.length, 0);

  // 模拟 Codex 重启：创建实例 2，读同一份存储
  const h2 = makeHarness({
    nowMs: failedAt + 70_000,
    storage: sharedStorage,
    threads,
    quota: { "*": { source: "gateway", state: "available", observedAtMs: failedAt + 65_000, resetAtMs: null } },
  });
  assert.equal(h2.controller.isSelected("t1"), true, "重启后选中状态仍在");
  assert.equal(h2.controller.getEntry("t1")?.waiting?.turnId, "turn-restart", "重启后等待状态仍在");
  await h2.controller.tick();
  assert.equal(h2.sent.length, 1, "重启后额度恢复时自动继续一次");

  // 再次重启创建实例 3：不得重复发送
  const h3 = makeHarness({
    nowMs: failedAt + 90_000,
    storage: sharedStorage,
    threads,
    quota: { "*": { source: "gateway", state: "available", observedAtMs: failedAt + 80_000, resetAtMs: null } },
  });
  await h3.controller.tick();
  assert.equal(h3.sent.length, 0, "重启后已处理轮次不能重复发送");
});

test("多实例并发时只有一个执行并发送（Web Locks 与 localStorage 租约兜底均成立）", async () => {
  const failedAt = 1_750_000_000_000;
  for (const useWebLocks of [true, false]) {
    const sharedStorage = createMemoryStorage();
    const sharedLocks = useWebLocks ? createFakeWebLocks() : null;
    const threads: Record<string, ThreadFixture> = {
      t1: {
        updatedAt: failedAt,
        turns: [{ id: `turn-lock-${useWebLocks}`, status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: failedAt }],
      },
    };
    const quota = { "*": { source: "gateway", state: "available", observedAtMs: failedAt + 5_000, resetAtMs: null } };
    const slowSend = async () => {
      await new Promise((r) => setTimeout(r, 15));
    };
    const a = makeHarness({ nowMs: failedAt + 10_000, storage: sharedStorage, locks: sharedLocks, threads, quota, onSend: slowSend });
    const b = makeHarness({ nowMs: failedAt + 10_000, storage: sharedStorage, locks: sharedLocks, threads, quota, onSend: slowSend });
    a.controller.setSelected("t1", true, "并发任务");

    await Promise.all([a.controller.tick(), b.controller.tick()]);
    assert.equal(a.sent.length + b.sent.length, 1, `useWebLocks=${useWebLocks} 两个并发实例只能有一个发送`);
  }
});

test("连续 3 次自动继续后都又因额度失败就停下并提示；中间成功一轮计数清零", async () => {
  const base = 1_750_000_000_000;
  const h = makeHarness({
    nowMs: base + 10_000,
    threads: {
      t1: {
        updatedAt: base,
        turns: [{ id: "turn-1", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: base }],
      },
    },
    quota: { "*": { source: "gateway", state: "available", observedAtMs: base + 5_000, resetAtMs: null } },
  });
  h.controller.setSelected("t1", true, "连续失败任务");

  // 第 1 次自动继续
  await h.controller.tick();
  assert.equal(h.sent.length, 1);

  // 自动继续 #1 的新轮次又因额度失败 → 第 2 次自动继续
  h.threads.t1.updatedAt = base + 800_000;
  h.threads.t1.turns.push({ id: "turn-2", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: base + 800_000 });
  h.quotaByModel["*"] = { source: "gateway", state: "available", observedAtMs: base + 1_000_000, resetAtMs: null };
  h.setNow(base + 1_200_000);
  await h.controller.tick();
  assert.equal(h.sent.length, 2);

  // 中间成功一轮（turn-3 completed），然后 turn-4 额度失败 → 计数应清零，不该提前停下
  h.threads.t1.updatedAt = base + 1_600_000;
  h.threads.t1.turns.push(
    { id: "turn-3", status: "completed", completedAtMs: base + 1_400_000 },
    { id: "turn-4", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: base + 1_600_000 },
  );
  h.quotaByModel["*"] = { source: "gateway", state: "available", observedAtMs: base + 1_800_000, resetAtMs: null };
  h.setNow(base + 2_000_000);
  await h.controller.tick();
  assert.equal(h.sent.length, 3, "中间成功一轮后计数清零，这是新一轮第 1 次");
  assert.equal(h.controller.getEntry("t1")?.stopped, false);

  // 接下来连续第 2 次、第 3 次自动继续都又因额度失败
  h.threads.t1.updatedAt = base + 2_400_000;
  h.threads.t1.turns.push({ id: "turn-5", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: base + 2_400_000 });
  h.quotaByModel["*"] = { source: "gateway", state: "available", observedAtMs: base + 2_600_000, resetAtMs: null };
  h.setNow(base + 2_800_000);
  await h.controller.tick();
  assert.equal(h.sent.length, 4, "新一轮第 2 次");

  h.threads.t1.updatedAt = base + 3_200_000;
  h.threads.t1.turns.push({ id: "turn-6", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: base + 3_200_000 });
  h.quotaByModel["*"] = { source: "gateway", state: "available", observedAtMs: base + 3_400_000, resetAtMs: null };
  h.setNow(base + 3_600_000);
  await h.controller.tick();
  assert.equal(h.sent.length, 5, "新一轮第 3 次");

  // 第 3 次自动继续后的 turn-7 又因额度失败 → 停下这个会话并提示，不再发第 4 次
  h.threads.t1.updatedAt = base + 4_000_000;
  h.threads.t1.turns.push({ id: "turn-7", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: base + 4_000_000 });
  h.quotaByModel["*"] = { source: "gateway", state: "available", observedAtMs: base + 4_200_000, resetAtMs: null };
  h.setNow(base + 4_400_000);
  await h.controller.tick();
  assert.equal(h.sent.length, 5, "连续 3 次自动继续后都又因额度失败，必须停下");
  assert.equal(h.controller.getEntry("t1")?.stopped, true);
  assert.ok(h.toasts.some((t) => /连续 3 次|暂停/.test(t.message)), "停下时应提示用户");

  // 手动重新开启后恢复工作，可继续 turn-7
  h.controller.reEnable("t1");
  assert.equal(h.controller.getEntry("t1")?.stopped, false);
  await h.controller.tick();
  assert.equal(h.sent.length, 6);
});

test("中途关掉开关、取消选中或注入失效时立即停止发送", async () => {
  const failedAt = 1_750_000_000_000;
  const turn: TurnFixture = { id: "turn-stop", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: failedAt };

  for (const mode of ["disableSwitch", "unselect", "staleInjection"] as const) {
    const shard = loadShardExports();
    let enabled = true;
    let current = true;
    const sent: string[] = [];
    const ctrl = shard.createQuotaAutoContinueController({
      isEnabled: () => enabled,
      isCurrent: () => current,
      now: () => failedAt + 10_000,
      storage: createMemoryStorage(),
      locks: createFakeWebLocks(),
      setTimeout: () => 1,
      clearTimeout: () => {},
      readThreadMeta: async () => ({
        exists: true, archived: false, ephemeral: false, local: true, shared: false,
        canAcceptDirectInput: true, running: false, hasPendingRequests: false,
        updatedAt: failedAt, statusType: "idle", model: "gpt-5.4", title: mode,
      }),
      readThreadTurns: async () => [turn],
      checkQuota: async () => {
        // 查额度期间状态突然变化
        if (mode === "disableSwitch") enabled = false;
        if (mode === "unselect") ctrl.setSelected("t1", false);
        if (mode === "staleInjection") current = false;
        return { source: "gateway", state: "available", observedAtMs: failedAt + 5_000, resetAtMs: null };
      },
      sendContinue: async (id: string) => { sent.push(id); },
      continueText: () => "继续",
      onToast: () => {},
      onStateChange: () => {},
    });
    ctrl.setSelected("t1", true, mode);
    await ctrl.tick();
    assert.equal(sent.length, 0, `${mode} 必须在发送前最后一刻拦住`);
  }
});

test("两个会话互不影响，且 updatedAt 不变时不重复拉整轮内容", async () => {
  const failedAt = 1_750_000_000_000;
  const h = makeHarness({
    nowMs: failedAt + 10_000,
    threads: {
      t1: {
        updatedAt: failedAt,
        model: "model-a",
        turns: [{ id: "t1-turn-1", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: failedAt }],
      },
      t2: {
        updatedAt: failedAt,
        model: "model-b",
        turns: [{ id: "t2-turn-1", status: "completed", completedAtMs: failedAt }],
      },
    },
    quota: {
      "model-a": { source: "gateway", state: "limited", observedAtMs: failedAt + 2_000, resetAtMs: failedAt + 60_000 },
      "model-b": { source: "gateway", state: "available", observedAtMs: failedAt + 2_000, resetAtMs: null },
    },
  });
  h.controller.setSelected("t1", true, "会话一");
  h.controller.setSelected("t2", true, "会话二");

  await h.controller.tick();
  assert.equal(h.sent.length, 0);
  const firstTurnReads = h.turnReads;
  assert.equal(firstTurnReads, 2);

  // 再次 tick，两个会话 updatedAt 都没变：不应再拉整轮内容
  await h.controller.tick();
  assert.equal(h.turnReads, firstTurnReads, "updatedAt 没变时不得重复拉整轮 turns");

  // model-a 恢复，只发 t1，不动 t2
  h.quotaByModel["model-a"] = { source: "gateway", state: "available", observedAtMs: failedAt + 20_000, resetAtMs: null };
  await h.controller.tick();
  assert.equal(h.sent.length, 1);
  assert.equal(h.sent[0].threadId, "t1");
});

test("官方登录 account/rateLimits/read 解析：所有窗口 < 100% 且未过重置时间才算可用", () => {
  const shard = loadShardExports();
  const now = 1_750_000_000_000;
  const futureSec = Math.floor((now + 3_600_000) / 1000);
  const pastSec = Math.floor((now - 60_000) / 1000);

  const avail = shard.evaluateCodexRateLimits({
    rateLimits: {
      primary: { usedPercent: 40, resetsAt: futureSec, windowDurationMins: 300 },
      secondary: { usedPercent: 75, resetsAt: futureSec + 86400, windowDurationMins: 10080 },
    },
  }, now);
  assert.equal(avail.source, "codex");
  assert.equal(avail.state, "available");
  assert.equal(avail.observedAtMs, now);

  const limited = shard.evaluateCodexRateLimits({
    rateLimits: {
      primary: { usedPercent: 100, resetsAt: futureSec, windowDurationMins: 300 },
      secondary: { usedPercent: 40, resetsAt: futureSec + 86400, windowDurationMins: 10080 },
    },
  }, now);
  assert.equal(limited.state, "limited");
  assert.equal(limited.resetAtMs, futureSec * 1000);

  // 已过重置时间但未刷新 → unknown，不能误判可用
  const stale = shard.evaluateCodexRateLimits({
    rateLimits: {
      primary: { usedPercent: 0, resetsAt: pastSec, windowDurationMins: 300 },
    },
  }, now);
  assert.equal(stale.state, "unknown");
});

test("轮询出错时退避且不抛出异常打断调用方", async () => {
  const shard = loadShardExports();
  const delays: number[] = [];
  let shouldThrow = true;
  const ctrl = shard.createQuotaAutoContinueController({
    isEnabled: () => true,
    isCurrent: () => true,
    now: () => 1_750_000_000_000,
    storage: createMemoryStorage(),
    locks: createFakeWebLocks(),
    setTimeout: (_fn: () => void, delay: number) => {
      delays.push(delay);
      return delays.length;
    },
    clearTimeout: () => {},
    readThreadMeta: async () => {
      if (shouldThrow) throw new Error("bridge offline");
      return {
        exists: true, archived: false, ephemeral: false, local: true, shared: false,
        canAcceptDirectInput: true, running: false, hasPendingRequests: false,
        updatedAt: 1, statusType: "idle", model: "gpt-5.4", title: "恢复测试",
      };
    },
    readThreadTurns: async () => [],
    checkQuota: async () => ({ source: "gateway", state: "unknown", observedAtMs: null, resetAtMs: null }),
    sendContinue: async () => {},
    continueText: () => "继续",
    onToast: () => {},
    onStateChange: () => {},
  });
  ctrl.setSelected("t1", true, "退避测试");
  assert.equal(delays.at(-1), 30000);

  await ctrl.tick();
  assert.equal(ctrl.getConsecutiveErrors(), 1);
  ctrl.sync();
  assert.equal(delays.at(-1), 60000, "出错后轮询间隔应指数退避");

  await ctrl.tick();
  assert.equal(ctrl.getConsecutiveErrors(), 2);
  ctrl.sync();
  assert.equal(delays.at(-1), 120000);

  shouldThrow = false;
  await ctrl.tick();
  assert.equal(ctrl.getConsecutiveErrors(), 0, "恢复成功后退避计数应归零");
  ctrl.sync();
  assert.equal(delays.at(-1), 30000);
});

for (const mode of ["resume", "running", "cancel", "reselect", "pause", "newTurn", "errorChanged"] as const) {
  test(`发送通道在执行状态返回后重新核对选中记录与失败轮次：${mode}`, async () => {
    const failedAt = 1_750_000_000_000;
    const turn = { id: "failed-turn", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: failedAt };
    const rpcCalls: string[] = [];
    const storage = createMemoryStorage();
    let executionChecks = 0;
    let release!: () => void;
    const blocked = new Promise<void>((resolve) => { release = resolve; });
    let checking!: () => void;
    const ready = new Promise<void>((resolve) => { checking = resolve; });
    const fakeClient = {
      getHostId: async () => "local",
      sendRequest: async (method: string) => {
        rpcCalls.push(method);
        return { ok: true };
      },
      getThreadExecutionState: async () => {
        executionChecks += 1;
        if (executionChecks === 2) {
          checking();
          await blocked;
          if (mode === "running") return { activeTurnId: "busy", inProgress: true };
        }
        return {};
      },
    };
    const shard = loadShardExports({
      localStorage: storage,
      codexPlusSettings: () => ({ quotaAutoContinue: true }),
      codexPlusAppServerClient: async () => fakeClient,
      codexPlusRemoteConversation: async () => ({ id: "t1", hostId: "local", threadAccess: "owner", requests: [] }),
      codexPlusRemoteReadThread: async () => ({
        id: "t1", status: { type: mode === "resume" ? "notLoaded" : "idle" },
        canAcceptDirectInput: true, updatedAt: failedAt, turns: [turn],
      }),
      postJson: async () => ({ status: "ok", source: "relay", state: "available", observedAtMs: failedAt + 1 }),
    });
    const controller = shard.quotaAutoContinueController;
    controller.setSelected("t1", true);
    const original = controller.getEntry("t1");
    const tick = controller.tick();
    await ready;
    if (mode === "cancel" || mode === "reselect") controller.setSelected("t1", false);
    if (mode === "reselect") {
      controller.setSelected("t1", true);
      assert.notEqual(controller.getEntry("t1").selectionId, original.selectionId);
    }
    if (mode === "pause") {
      const state = controller.loadState();
      state.selected.t1.stopped = true;
      storage.setItem(shard.quotaAutoContinueStorageKey, JSON.stringify(state));
    }
    if (mode === "newTurn") turn.id = "later-turn";
    if (mode === "errorChanged") turn.error.codexErrorInfo = "internalServerError";
    release();
    await tick;
    assert.deepEqual(rpcCalls, mode === "resume" ? ["thread/resume", "turn/start"] : []);
    assert.deepEqual(controller.loadState().handledTurnIds, mode === "resume" ? ["failed-turn"] : []);
    assert.equal(shard.toasts.length, mode === "resume" ? 1 : 0);
  });
}

test("浮标带 data-codex-plus-ext 且不与 81 浮标重叠；缓存菜单项的打勾状态实时同步", () => {
  const source = readFileSync(path.join(fragmentDir, "83-quota-auto-continue.js"), "utf8");
  const storage = createMemoryStorage();
  const makeNode = (tag: string) => {
    const attrs: Record<string, string> = {};
    const children: any[] = [];
    const listeners: Record<string, Array<(e: any) => void>> = {};
    const node: any = {
      tagName: tag.toUpperCase(),
      id: "",
      className: "",
      style: {} as Record<string, string>,
      dataset: {} as Record<string, string>,
      textContent: "",
      children,
      attrs,
      setAttribute(k: string, v: string) { attrs[k] = String(v); if (k === "id") node.id = String(v); },
      getAttribute(k: string) { return k in attrs ? attrs[k] : null; },
      appendChild(child: any) { children.push(child); return child; },
      addEventListener(type: string, fn: (e: any) => void) { (listeners[type] ||= []).push(fn); },
      querySelector(sel: string): any {
        const attr = sel.match(/^\[([^\]]+)\]$/)?.[1];
        for (const c of children) {
          if (attr && attr in c.attrs) return c;
          const nested = c.querySelector?.(sel);
          if (nested) return nested;
        }
        return null;
      },
      click() {
        for (const fn of listeners.click || []) fn({ preventDefault() {}, stopPropagation() {} });
      },
    };
    return node;
  };
  const body = makeNode("body");
  const capChip = makeNode("div");
  capChip.id = "codex-plus-capacity-auto-retry";
  capChip.style.display = "inline-flex";
  body.appendChild(capChip);

  const byId = (id: string) => body.children.find((c: any) => c.id === id) || null;
  const win: Record<string, unknown> = {
    setTimeout: () => 1,
    clearTimeout: () => {},
    addEventListener() {},
    removeEventListener() {},
  };
  const scope: Record<string, unknown> = {
    window: win,
    globalThis: win,
    document: { body, getElementById: byId, createElement: makeNode },
    navigator: {},
    localStorage: storage,
    setTimeout: win.setTimeout,
    clearTimeout: win.clearTimeout,
    capacityAutoRetryChipId: "codex-plus-capacity-auto-retry",
    codexPlusSettings: () => ({ quotaAutoContinue: true }),
    codexPlusL: (zh: string) => zh,
    codexPlusInjectionStillCurrent: () => true,
    currentSessionRef: () => ({ session_id: "t-ui", host_id: "local", title: "演示会话" }),
    sessionRefFromRow: (row: any) => row.ref,
  };
  const api = new Function("scope", `with (scope) {\n${source}\nreturn {
    controller: quotaAutoContinueController,
    renderRow: renderQuotaAutoContinueRowAction,
    renderChip: quotaAutoContinueRenderChip,
    setView: (v) => { quotaAutoContinueCurrentView = v; },
    chipId: quotaAutoContinueChipId,
  };}`)(scope);

  // 1. 缓存的菜单项在外部切换选中态后打勾同步刷新
  const menuContainer = makeNode("div");
  const row = { isConnected: true, ref: { session_id: "t-ui", host_id: "local" } };
  const cleanup = api.renderRow({ container: menuContainer, row, ...row.ref, title: "演示会话", close() {} });
  const menuButton = menuContainer.children[0];
  assert.equal(menuButton.getAttribute("aria-checked"), "false");
  api.controller.setSelected("t-ui", true, "演示会话");
  assert.equal(menuButton.getAttribute("aria-checked"), "true", "菜单元素缓存后外部改选中态也必须同步打勾");
  row.ref.host_id = "remote";
  menuButton.click();
  assert.equal(api.controller.isSelected("t-ui"), true, "复用为同 ID 的远程行后不得改变本机勾选");
  const remoteMenu = makeNode("div");
  api.renderRow({ container: remoteMenu, row, ...row.ref });
  assert.equal(remoteMenu.hidden, true);
  row.ref = { host_id: "local", session_id: "another" };
  menuButton.click();
  assert.equal(api.controller.isSelected("t-ui"), true, "旧菜单不可改动原会话");
  assert.equal(api.controller.isSelected("another"), false, "新会话需要重新打开菜单");
  cleanup();

  // 2. 浮标存在 81 浮标时自动抬高避免重叠，并携带 data-codex-plus-ext
  api.setView({ threadId: "t-ui", status: "quota_failed", resetAtMs: null, title: "演示会话" });
  api.renderChip();
  const chip = byId(api.chipId);
  assert.ok(chip);
  assert.equal(chip.getAttribute("data-codex-plus-ext"), "quota-auto-continue");
  assert.equal(chip.style.display, "inline-flex");
  assert.equal(chip.style.bottom, "192px", "81 浮标显示时必须抬高避免重叠");
  scope.currentSessionRef = () => ({ session_id: "t-ui", host_id: "remote" });
  chip.querySelector("[data-codex-plus-quota-continue-action]").click();
  api.renderChip();
  assert.equal(api.controller.isSelected("t-ui"), true);
  assert.equal(chip.style.display, "none");
});

test("额度查询期间改模型、切路由或恢复会话才确认模型时，重新查额并绑定发送模型", async () => {
  for (const mode of ["changed", "resumed", "staleAfterResume", "rerouted", "available", "unstable",
    "duringExecution", "duringHistory", "changedBeforeResume", "changedAfterResume"]) {
    let model = mode === "resumed" ? "" : "model-a";
    let loaded = !["resumed", "staleAfterResume", "changedBeforeResume", "changedAfterResume"].includes(mode);
    const backend = { activeRelayId: "first" };
    const checked: string[] = [];
    const sent: string[] = [];
    const failedAt = 1_750_000_000_000;
    const client = {
      getHostId: () => "local",
      getThreadExecutionState: async () => {
        if (checked.length && mode === "duringExecution") model = "model-b";
        return {};
      },
      sendRequest: async (method: string, params: { model?: string }) => {
        if (method === "thread/resume") {
          loaded = true;
          if (mode === "changedBeforeResume" || mode === "changedAfterResume") return { model: "model-a" };
          if (mode !== "staleAfterResume") model = "model-b";
          return { model: "model-b" };
        }
        if (method === "turn/start") sent.push(params.model || "");
        return {};
      },
    };
    const { quotaAutoContinueController: controller } = loadShardExports({
      codexPlusSettings: () => ({ quotaAutoContinue: true }),
      codexPlusBackendSettings: backend,
      codexPlusAppServerClient: async () => client,
      codexPlusRemoteConversation: async () => ({ hostId: "local", latestThreadSettings: { model } }),
      codexPlusRemoteReadThread: async (_client: unknown, _id: string, includeTurns: boolean) => {
        if (includeTurns && checked.length && ["duringHistory", "changedAfterResume"].includes(mode)) model = "model-b";
        return {
          id: "t1", status: { type: loaded ? "idle" : "notLoaded" }, updatedAt: failedAt,
          turns: [{ id: "failed", status: "failed", error: { codexErrorInfo: "usageLimitExceeded" }, completedAtMs: failedAt }],
        };
      },
      postJson: async (_route: string, payload: { model: string }) => {
        checked.push(payload.model);
        if (mode === "rerouted") backend.activeRelayId = "second";
        else if (["changed", "available", "unstable", "changedBeforeResume"].includes(mode)) model = mode === "unstable" && checked.length > 1 ? "model-c" : "model-b";
        const available = checked.length === 1 || mode === "available" || mode === "unstable";
        return { status: "ok", source: "gateway", state: available ? "available" : "limited", observedAtMs: failedAt + 1 };
      },
    });
    controller.setSelected("t1", true);
    await controller.tick();
    assert.deepEqual(checked, [mode === "resumed" ? "" : "model-a", mode === "rerouted" ? "model-a" : "model-b"], mode);
    assert.deepEqual(sent, mode === "available" ? ["model-b"] : [], mode);
    assert.deepEqual(controller.loadState().handledTurnIds, mode === "available" ? ["failed"] : [], mode);
    assert.equal(controller.getEntry("t1").consecutiveAutoContinues, mode === "available" ? 1 : 0, mode);
  }
});

const quotaError = { codexErrorInfo: "usageLimitExceeded" };

test("已处理轮次写不进存储时绝不发送，避免每次轮询都重发", async () => {
  const failedAt = 1_750_000_000_000;
  const storage = createMemoryStorage();
  const h = makeHarness({
    nowMs: failedAt + 10_000,
    storage,
    threads: { t1: { updatedAt: failedAt, turns: [{ id: "turn-full", status: "failed", error: quotaError, completedAtMs: failedAt }] } },
    quota: { "*": { source: "gateway", state: "available", observedAtMs: failedAt + 5_000, resetAtMs: null } },
  });
  h.controller.setSelected("t1", true, "存储已满");
  storage.setItem = () => { throw new Error("QuotaExceededError"); };
  await h.controller.tick();
  await h.controller.tick();
  assert.equal(h.sent.length, 0);
});

test("临时读不到会话时保留等待状态，恢复后照常继续", async () => {
  const failedAt = 1_750_000_000_000;
  const error429 = { codexErrorInfo: { responseTooManyFailedAttempts: { httpStatusCode: 429 } } };
  const h = makeHarness({
    nowMs: failedAt + 10_000,
    threads: { t1: { updatedAt: failedAt, turns: [{ id: "turn-w", status: "failed", error: error429, completedAtMs: failedAt }] } },
    quota: { "*": { source: "gateway", state: "limited", observedAtMs: null, resetAtMs: failedAt + 60_000 } },
  });
  h.controller.setSelected("t1", true, "临时读不到");
  await h.controller.tick();
  h.threads.t1.exists = false;
  await h.controller.tick();
  assert.equal(h.controller.getEntry("t1")?.waiting?.turnId, "turn-w");
  h.threads.t1.exists = true;
  h.quotaByModel["*"] = { source: "gateway", state: "available", observedAtMs: failedAt + 70_000, resetAtMs: null };
  await h.controller.tick();
  assert.equal(h.sent.length, 1);
});

test("更新时间只精确到秒：同一秒内从运行变成额度失败也能发现", async () => {
  const failedAt = 1_750_000_000_000;
  for (const busyFlag of [true, false]) {
    const h = makeHarness({
      nowMs: failedAt + 10_000,
      threads: { t1: { updatedAt: 1_750_000_000, running: busyFlag, turns: [{ id: "turn-s", status: "inProgress" }] } },
      quota: { "*": { source: "gateway", state: "available", observedAtMs: failedAt + 5_000, resetAtMs: null } },
    });
    h.controller.setSelected("t1", true, "同一秒");
    await h.controller.tick();
    h.threads.t1.running = false;
    h.threads.t1.turns = [{ id: "turn-s", status: "failed", error: quotaError, completedAtMs: failedAt }];
    await h.controller.tick();
    assert.equal(h.sent.length, 1, `running=${busyFlag}`);
  }
});

test("同一会话两次自动继续至少隔 10 分钟，不会几分钟内把 3 次机会用完", async () => {
  const base = 1_750_000_000_000;
  const h = makeHarness({
    nowMs: base + 10_000,
    threads: { t1: { updatedAt: 1, turns: [{ id: "turn-1", status: "failed", error: quotaError, completedAtMs: base }] } },
    quota: { "*": { source: "codex", state: "available", observedAtMs: base + 9_000, resetAtMs: null } },
  });
  h.controller.setSelected("t1", true, "间隔");
  await h.controller.tick();
  assert.equal(h.sent.length, 1);
  h.threads.t1.updatedAt = 2;
  h.threads.t1.turns.push({ id: "turn-2", status: "failed", error: quotaError, completedAtMs: base + 11_000 });
  h.setNow(base + 60_000);
  h.quotaByModel["*"].observedAtMs = base + 59_000;
  await h.controller.tick();
  assert.equal(h.sent.length, 1, "刚继续完又失败，先等一等");
  h.setNow(base + 11 * 60_000);
  h.quotaByModel["*"].observedAtMs = base + 11 * 60_000 - 1_000;
  await h.controller.tick();
  assert.equal(h.sent.length, 2);
});

test("长任务跨很多个额度周期：每次继续后都有实际进展就不算连续失败", async () => {
  const base = 1_750_000_000_000;
  const h = makeHarness({
    nowMs: base + 10_000,
    threads: { t1: { updatedAt: 1, turns: [{ id: "turn-0", status: "failed", error: quotaError, completedAtMs: base }] } },
    quota: { "*": { source: "gateway", state: "available", observedAtMs: base + 5_000, resetAtMs: null } },
  });
  h.controller.setSelected("t1", true, "长任务");
  await h.controller.tick();
  for (let i = 1; i <= 6; i += 1) {
    const at = base + i * 5 * 3_600_000;
    h.threads.t1.updatedAt = 1 + i;
    h.threads.t1.turns.push({ id: `turn-${i}`, status: "failed", error: quotaError, completedAtMs: at, madeProgress: true });
    h.setNow(at + 60_000);
    h.quotaByModel["*"].observedAtMs = at + 30_000;
    await h.controller.tick();
    assert.equal(h.sent.length, i + 1, `第 ${i} 个周期`);
  }
  assert.equal(h.controller.getEntry("t1")?.stopped, false);
});

test("官方额度：用量超过 100% 或已标记受限时不能算可用", () => {
  const { evaluateCodexRateLimits } = loadShardExports();
  const now = 1_750_000_000_000;
  const future = Math.floor(now / 1000) + 3600;
  const primary = { usedPercent: 30, resetsAt: future };
  assert.equal(evaluateCodexRateLimits({ rateLimits: { primary, secondary: { usedPercent: 101, resetsAt: future } } }, now).state, "limited");
  assert.equal(evaluateCodexRateLimits({ rateLimits: { primary, rateLimitReachedType: "rate_limit_reached" } }, now).state, "limited");
  assert.equal(evaluateCodexRateLimits({ rateLimits: { primary, spendControlReached: true } }, now).state, "limited");
  assert.equal(evaluateCodexRateLimits({ rateLimits: { primary, secondary: { usedPercent: null, resetsAt: future } } }, now).state, "unknown");
  assert.equal(evaluateCodexRateLimits({ rateLimits: { primary, rateLimitReachedType: null, spendControlReached: false } }, now).state, "available");
});

test("读取会话：临时出错要抛出，不存在才算不存在，归档按文件路径识别", async () => {
  const source = readFileSync(path.join(fragmentDir, "83-quota-auto-continue.js"), "utf8");
  let readThread: () => unknown = () => ({ id: "t1", status: { type: "notLoaded" }, path: "/h/sessions/a.jsonl" });
  let turnsPage: () => unknown = () => ({ data: [] });
  const calls: string[] = [];
  const client = {
    getHostId: async () => "local",
    getThreadExecutionState: async () => null,
    sendRequest: async (method: string) => { calls.push(method); return turnsPage(); },
  };
  let hasClient = true;
  const win: Record<string, unknown> = { setTimeout: () => 1, clearTimeout() {}, addEventListener() {}, removeEventListener() {} };
  const scope: Record<string, unknown> = {
    window: win, globalThis: win, document: { body: null, getElementById: () => null }, navigator: {}, localStorage: createMemoryStorage(),
    codexPlusSettings: () => ({ quotaAutoContinue: true }), codexPlusL: (zh: string) => zh, codexPlusInjectionStillCurrent: () => true,
    codexPlusAppServerClient: async () => (hasClient ? client : null),
    codexPlusRemoteConversation: async () => null,
    codexPlusRemoteReadThread: async () => readThread(),
  };
  const api = new Function("scope", `with (scope) {\n${source}\nreturn { meta: quotaAutoContinueReadThreadMeta, turns: quotaAutoContinueReadThreadTurns };}`)(scope);

  assert.equal((await api.meta("t1")).archived, false);
  readThread = () => ({ id: "t1", status: { type: "notLoaded" }, path: "C:\\h\\archived_sessions\\a.jsonl" });
  assert.equal((await api.meta("t1")).archived, true);
  readThread = () => { throw new Error("thread not loaded: t1"); };
  assert.equal((await api.meta("t1")).exists, false);
  readThread = () => { throw new Error("app-server disconnected"); };
  await assert.rejects(() => api.meta("t1"));
  hasClient = false;
  await assert.rejects(() => api.meta("t1"));
  await assert.rejects(() => api.turns("t1"));
  hasClient = true;

  readThread = () => ({ id: "t1", historyMode: "paginated" });
  turnsPage = () => { throw new Error("busy"); };
  await assert.rejects(() => api.turns("t1"), /busy/);
  turnsPage = () => ({ data: [
    { id: "b", status: "failed", error: quotaError, completedAt: 1_750_000_000, items: [{ type: "userMessage" }, { type: "agentMessage" }] },
    { id: "a", status: "failed", error: quotaError, completedAt: 1_740_000_000, items: [{ type: "userMessage" }] },
  ] });
  const turns = await api.turns("t1");
  assert.deepEqual(turns.map((t: TurnFixture) => [t.id, t.madeProgress]), [["a", false], ["b", true]]);
});

test("额度恢复自动继续：经 quotaAutoContinueReadThreadTurns 规范化的 startedAtMs 正确判定失败时间", async () => {
  const source = readFileSync(path.join(fragmentDir, "83-quota-auto-continue.js"), "utf8");
  const rawTurn = {
    turnId: "turn-quota-1",
    status: "failed",
    error: quotaError,
    turnStartedAtMs: 1_700_000_500_000,
    completedAtMs: null,
    items: [{ type: "userMessage" }],
  };
  const win: Record<string, unknown> = { setTimeout: () => 1, clearTimeout() {}, addEventListener() {}, removeEventListener() {} };
  const scope: Record<string, unknown> = {
    window: win, globalThis: win, document: { body: null, getElementById: () => null }, navigator: {}, localStorage: createMemoryStorage(),
    codexPlusSettings: () => ({ quotaAutoContinue: true }), codexPlusL: (zh: string) => zh, codexPlusInjectionStillCurrent: () => true,
    codexPlusAppServerClient: async () => ({
      getHostId: async () => "local",
      sendRequest: async () => ({ data: [rawTurn] }),
    }),
    codexPlusRemoteConversation: async () => null,
    codexPlusRemoteReadThread: async () => ({ id: "t1", historyMode: "paginated" }),
  };
  const api = new Function(
    "scope",
    `with (scope) {\n${source}\nreturn { readTurns: quotaAutoContinueReadThreadTurns, createController: createQuotaAutoContinueController, extractFailureTime: extractQuotaFailureTimeMs };}`,
  )(scope);

  const normalizedTurns: TurnFixture[] = await api.readTurns("t1");
  assert.equal(normalizedTurns.length, 1);
  assert.equal(normalizedTurns[0].startedAtMs, 1_700_000_500_000);
  assert.equal(normalizedTurns[0].completedAtMs, null);

  // Case A：thread.updatedAt 落后于失败轮次开始时间，且额度读数是失败前的旧缓存 → 不应提前误发。
  const sentA: string[] = [];
  const ctrlA = api.createController({
    isEnabled: () => true,
    isCurrent: () => true,
    now: () => 1_700_000_600_000,
    storage: createMemoryStorage(),
    locks: createFakeWebLocks(),
    setTimeout: () => 1,
    clearTimeout: () => {},
    readThreadMeta: async () => ({
      exists: true, archived: false, ephemeral: false, local: true, shared: false,
      canAcceptDirectInput: true, running: false, hasPendingRequests: false,
      updatedAt: 1_700_000_100, statusType: "idle", model: "gpt-5.4", title: "Case A",
    }),
    readThreadTurns: async () => normalizedTurns,
    checkQuota: async () => ({ source: "gateway", state: "available", observedAtMs: 1_700_000_300_000, resetAtMs: null }),
    sendContinue: async (id: string) => { sentA.push(id); },
    continueText: () => "继续",
    onToast: () => {},
    onStateChange: () => {},
  });
  ctrlA.setSelected("t1", true, "Case A");
  await ctrlA.tick();
  assert.equal(sentA.length, 0, "Case A 失败前的旧额度缓存不得触发继续发送");
  assert.equal(ctrlA.getEntry("t1")?.waiting?.failedAtMs, 1_700_000_500_000, "Case A 应使用规范化后的 startedAtMs 作为失败时间");

  // Case B：thread.updatedAt 缺失，额度在失败之后恢复（observedAtMs=1700000550000 < now=1700000600000）→ 应正常继续。
  const sentB: string[] = [];
  const ctrlB = api.createController({
    isEnabled: () => true,
    isCurrent: () => true,
    now: () => 1_700_000_600_000,
    storage: createMemoryStorage(),
    locks: createFakeWebLocks(),
    setTimeout: () => 1,
    clearTimeout: () => {},
    readThreadMeta: async () => ({
      exists: true, archived: false, ephemeral: false, local: true, shared: false,
      canAcceptDirectInput: true, running: false, hasPendingRequests: false,
      updatedAt: null, statusType: "idle", model: "gpt-5.4", title: "Case B",
    }),
    readThreadTurns: async () => normalizedTurns,
    checkQuota: async () => ({ source: "gateway", state: "available", observedAtMs: 1_700_000_550_000, resetAtMs: null }),
    sendContinue: async (id: string) => { sentB.push(id); },
    continueText: () => "继续",
    onToast: () => {},
    onStateChange: () => {},
  });
  ctrlB.setSelected("t1", true, "Case B");
  await ctrlB.tick();
  assert.equal(api.extractFailureTime(normalizedTurns[0], null, 1_700_000_600_000), 1_700_000_500_000, "Case B 应使用规范化后的 startedAtMs 而非 fallbackNowMs");
  assert.equal(sentB.length, 1, "Case B 失败后合法的恢复读数应触发继续发送");
});
