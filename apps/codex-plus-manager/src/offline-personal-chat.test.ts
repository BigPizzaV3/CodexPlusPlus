import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const read = (path: string) => readFileSync(new URL("../../../" + path, import.meta.url), "utf8");
const shard = read("assets/inject/renderer-inject/35-offline-personal-chat.js");
const network = { message: "net::ERR_PROXY_CONNECTION_FAILED" };
type State = Record<string, unknown>;

async function install(enabled = true, loaded = true) {
  const initial: State = {
    accountStructure: null, authMethod: "chatgpt", hasChatGptToken: true, authLoading: false,
    accountLoading: false, authenticatedAccountId: "A", authenticatedUserId: "U", userId: "U",
  };
  const profile = { type: "chatgpt", planType: "plus", workspaceName: "" };
  const info = { userId: "U", workspaceRouting: { chatgptAccountId: "A" }, account: profile };
  const local = { authMethod: "chatgpt", isLoading: false, account: info };
  const state: State = { status: "error", error: network, fetchStatus: "idle" };
  const query = { queryKey: ["usage-settings", "accounts-check", "v5", "A", "U"], state, getObserversCount: () => 1 };
  const queries = [query];
  let observe: ((event: State) => void) | undefined;
  const cache = {
    subscribe(fn: (event: State) => void) { observe = fn; return () => { observe = undefined; }; },
    findAll: () => queries,
  };
  const scope = {
    auth: initial,
    queryClient: { getQueryCache: () => cache },
    get(key: string, host?: string) {
      if (key === "auth") return this.auth;
      if (key === "local" && host === "local") return local;
      throw new Error("unexpected atom");
    },
    set(key: string, value: State) { assert.equal(key, "auth"); this.auth = value; },
  };
  const runtime = {
    m: { x: '"accountStructure" "accountLoading" "authenticatedUserId" "hasChatGptToken"',
      y: "personalAccessToken requiresOpenaiAuth unverifiedReadId .session" },
    c: { x: { exports: { P: "auth" } }, y: { exports: { b: "local" } } },
  };
  const settings = { offlinePersonalChat: enabled };
  let tick!: () => Promise<void>, dispose!: () => void;
  const ctx = {
    effect(fn: () => () => void) { dispose = fn(); },
    setInterval(fn: typeof tick) { tick = fn; },
  };
  const context = {
    ctx, codexPlusBackendSettingsLoaded: loaded, codexPlusSettings: () => settings,
    codexRspackRuntime: async () => runtime, codexPlusFindAppScope: () => scope,
  };
  runInNewContext(shard.slice(shard.indexOf("function codexPlusPersonalChatAtoms")) +
    "\ncodexPlusOfflinePersonalChatExtension(ctx);", context);
  await new Promise<void>((resolve) => setImmediate(resolve));
  return { initial, scope, profile, info, local, state, query, queries, settings, tick, dispose, context, runtime,
    event: (action: State) => observe?.({ query, action }), subscribed: () => !!observe };
}

test("registry exposes the opt-in built-in", () => {
  const registry = JSON.parse(read("crates/codex-plus-core/assets/enhancement-settings.json"));
  const item = registry.items.find((entry: State) => entry.key === "codexAppOfflinePersonalChat");
  assert.equal(item?.builtin, "offline-personal-chat");
  assert.match(read("assets/inject/renderer-inject/96-builtin-extensions.js"), /id: "offline-personal-chat".*apply: codexPlusOfflinePersonalChatExtension/);
});

test("cold account read works without query data and preserves the network error", async () => {
  const app = await install(true, false);
  assert.equal(app.scope.auth, app.initial);
  app.context.codexPlusBackendSettingsLoaded = true;
  await app.tick();
  assert.deepEqual({ ...app.scope.auth }, { ...app.initial, accountStructure: "personal" });
  assert.equal(app.state.error, network);
  assert.equal(app.state.data, undefined);
  app.settings.offlinePersonalChat = false;
  await app.tick();
  assert.equal(app.scope.auth, app.initial);
  assert.equal(app.subscribed(), false);
  app.settings.offlinePersonalChat = true;
  await app.tick();
  app.dispose();
  assert.equal(app.scope.auth, app.initial);
  assert.equal(app.subscribed(), false);
});

test("explicit refusals remain authoritative across retry until native success", async () => {
  for (const error of [{ status: 401 }, { responseStatus: 403 }, { response: { status: 432 } },
    { status: 500 }, { errorCode: "cloudflare_challenge" }]) {
    const app = await install();
    app.state.error = { ...error, errorKind: "network" };
    app.event({ type: "error" });
    assert.equal(app.scope.auth, app.initial);
    app.state.error = network;
    await app.tick();
    assert.equal(app.scope.auth, app.initial);
    app.state.status = "success";
    app.state.error = null;
    app.event({ type: "success" });
    assert.equal(app.scope.auth, app.initial);
    app.state.status = "error";
    app.state.error = network;
    await app.tick();
    assert.equal(app.scope.auth.accountStructure, "personal");
  }
});

test("ineligible identities, managed workspaces and ambiguous queries fail closed", async () => {
  type App = Awaited<ReturnType<typeof install>>;
  const changes: ((app: App) => void)[] = [
    a => { a.initial.hasChatGptToken = false; }, a => { a.initial.authLoading = true; },
    a => { a.initial.userId = "another"; }, a => { a.initial.isHipaaCompliantWorkspace = true; },
    a => { a.initial.accountStructure = "workspace"; }, a => { a.initial.plan = "team"; },
    a => { a.profile.planType = "enterprise"; }, a => { a.profile.workspaceName = "org"; },
    a => { a.info.workspaceRouting.chatgptAccountId = "B"; }, a => { a.info.userId = "another"; },
    a => { a.local.isLoading = true; }, a => { a.local.authMethod = "apikey"; },
    a => { a.query.queryKey[2] = "v6"; }, a => { a.query.getObserversCount = () => 0; },
    a => { a.queries.push(a.query); }, a => { a.state.fetchStatus = "fetching"; },
    a => { a.state.error = new Error("unknown"); }, a => { a.runtime.m.y = ""; },
    a => { a.state.data = { accounts: {} }; },
  ];
  for (const change of changes) {
    const app = await install(false);
    change(app);
    app.settings.offlinePersonalChat = true;
    await app.tick();
    assert.equal(app.scope.auth, app.initial, String(change));
  }
});

test("cached workspace must corroborate local identity and native updates win", async () => {
  const app = await install(false);
  app.profile.planType = "pro";
  app.query.queryKey[2] = "v4-2023-04-27";
  const account = { account_id: "A", account_user_id: "AU", structure: "personal", is_deactivated: false };
  app.state.data = { accounts: { A: { account } } };
  app.settings.offlinePersonalChat = true;
  await app.tick();
  assert.equal(app.scope.auth.accountStructure, "personal");
  account.is_deactivated = true;
  await app.tick();
  assert.equal(app.scope.auth, app.initial);
  account.is_deactivated = false;
  account.structure = "workspace";
  await app.tick();
  assert.equal(app.scope.auth, app.initial);
  account.structure = "personal";
  await app.tick();
  const native = { accountStructure: "workspace", authenticatedAccountId: "B" };
  app.scope.auth = native;
  app.dispose();
  assert.equal(app.scope.auth, native);
});
