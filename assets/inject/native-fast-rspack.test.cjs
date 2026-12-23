const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { test } = require("node:test");
const rspack = require("./native-fast-rspack.js");

// 独立合成的 Rspack 工厂，保留四处门控结构，不携带官方应用资产。
const fixtures = () => [
  { key: "UI", source: 'UI(e,t,n){function access(arg){let fallback="local",host=arg?.hostId??fallback,identity=(0,n.account)(host),allowed=identity?.authMethod==="chatgpt"||identity?.authMethod==="personalAccessToken"||identity?.authMethod==="amazonBedrock",method=identity?.authMethod??null;let query={authMethod:method,hostId:host};return{serviceTierAccess:allowed?{fast:true}:null}}e.exports=access}' },
  { key: "Request", source: 'Request(e,t,n){async function access(scope,host){let auth=await (0,n.auth)(scope,host);if("chatgpt"!==auth&&"personalAccessToken"!==auth&&"amazonBedrock"!==auth)return null;let requirements=await (0,n.requirements)(scope,host,{priority:"critical"});return scope.query.setData(n.key,{authMethod:auth,hostId:host},requirements),(0,n.parse)(requirements)}e.exports=access}' },
  { key: "Queue", source: 'Queue(e,t,n){const read=n.read;e.exports={defaults:function(manager,{runtime:runtime},before,changed){let pending=null;return{async readServiceTier(model){for(;null!=pending;)await pending.catch(()=>void 0);return before(),read(manager.requestClient,manager.logger,model,async()=>{if("local"===manager.getHostId()&&await runtime.isUsingCopilotInference())return!1;let result=await manager.getAccount({priority:"critical"});return result.account?.type==="chatgpt"||result.account?.type==="amazonBedrock"})},async writeServiceTier(t,a){}}},explicit:function(manager,{settings:settings,storage:storage,filesystem:filesystem,runtime:runtime},readDefault,other,last){return async(conversation,message)=>{let options=message.submissionOptions,work=message.context.workPermissions,hasWork=null!=work,host=options?.executionHostId??manager.getHostId();let readTier=async()=>{if(null==options)return readDefault(conversation?.latestModel||null);if(null==options.serviceTier)return null;let{account:account}=await manager.getAccount({priority:"critical"});return account?.type==="chatgpt"||account?.type==="amazonBedrock"?options.serviceTier:null},[tier,permissions]=await Promise.all([readTier(),options?.usePermissionSelection??settings.readPermissionRefreshEnabled()]);return tier}}}}' },
];

const inlineFixtures = () => fixtures().map(({ key, source }) => {
  if (key === "Request") {
    source = source.replace("async function access(scope,host)", "const access=async function(scope,host)")
      .replace("}e.exports=access}", "};e.exports=access}");
  }
  return {
    key,
    source: source
      .replace("return before(),read(manager.requestClient", 'return before(),async function(client,logger,model,eligible){return await eligible()?"priority":null}(manager.requestClient')
      .replace("let readTier=async()=>{", "let[tier,permissions]=await Promise.all([(async()=>{")
      .replace("},[tier,permissions]=await Promise.all([readTier(),", "})(),"),
  };
});

const providerAwareFixtures = () => inlineFixtures().map(({ key, source }) => ({
  key,
  source: source
    .replace("readServiceTier(model)", "readServiceTier(thread)")
    .replace("function(client,logger,model,eligible)", "function(client,logger,model,eligible,provider)")
    .replace("manager.logger,model,async", "manager.logger,manager.getConversation(thread)?.latestModel||null,async")
    .replace("})},async writeServiceTier", "},manager.getThreadModelProvider(thread))},async writeServiceTier")
    .replace("readDefault(conversation?.latestModel||null)", "readDefault(conversation)")
    .replace(/^(Request|Queue)\(/, "function("),
}));

const interactivePrepFixtures = () => providerAwareFixtures().map(({ key, source }) => ({
  key,
  source: key === "Queue"
    ? source.replace(
      "return async(conversation,message)=>{let options=message.submissionOptions",
      'return async(conversation,message)=>{if((0,n.prep)(message.context))return{status:"paused",reason:"interactive-preparation-required"};let options=message.submissionOptions',
    )
    : source,
}));

// 26.1212+ 结构：UI 将 authMethod 校验抽为独立辅助函数并经 React Compiler 槽位缓存，
// Request 改为直接成员调用（无 `(0, n.fn)` 逗号包装）。
const cachedHelperFixtures = () => [
  {
    key: "UI",
    source: 'UI(e,t,n){function isOfficial(a){return"chatgpt"===a||"personalAccessToken"===a||"amazonBedrock"===a}let cache=[];function access(arg){let cached,query,allowed,fallback="local",host=arg?.hostId??fallback,identity=n.account(host),auth=identity?.authMethod;cache[0]!==auth?(cached=isOfficial(auth),cache[0]=auth,cache[1]=cached):cached=cache[1];let ok=cached,method=identity?.authMethod??null;cache[2]!==host||cache[3]!==method?(query={authMethod:method,hostId:host},cache[2]=host,cache[3]=method,cache[4]=query):query=cache[4];return{serviceTierAccess:ok?{fast:true}:null}}e.exports=access;e.exports.isOfficial=isOfficial}',
  },
  {
    key: "Request",
    source: 'function(e,t,n){const access=async function(scope,host){let auth=await n.auth(scope,host);if("chatgpt"!==auth&&"personalAccessToken"!==auth&&"amazonBedrock"!==auth)return null;let requirements=await n.requirements(scope,host,{priority:"critical"});return scope.query.setData(n.key,{authMethod:auth,hostId:host},requirements),n.parse(requirements)};e.exports=access}',
  },
  interactivePrepFixtures()[2],
];

// 26.1215.61830 结构：UI 缓存分支中 hostId 缺省值由变量内联为字面量 "local"。
const literalLocalHostFixtures = () => cachedHelperFixtures().map((item) => (
  item.key === "UI"
    ? { ...item, source: item.source.replace('fallback="local",host=arg?.hostId??fallback,', 'host=arg?.hostId??"local",') }
    : item
));

function load(source, window, dependency) {
  const factory = source.startsWith("function(")
    ? vm.runInNewContext(`(${source})`, { window })
    : vm.runInNewContext(`({${source}})`, { window })[source.slice(0, source.indexOf("("))];
  const module = { exports: {} };
  factory(module, module.exports, dependency);
  return module.exports;
}

function context(enabled = true, localApi = false) {
  const window = {};
  // 使用生产身份策略，避免测试重复实现后与实际行为脱节。
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, "native-fast-unlock.js"), "utf8"), { window, URL, Error });
  window.__codexPlusNativeFastUnlock.runtime.update({ enhancementsEnabled: enabled, codexAppNativeFastUnlock: true, nativeFastLocalApiConfigured: localApi });
  return window;
}

test("Rspack requires all four gates exactly once across factories", () => {
  const result = rspack.planFactories(fixtures());
  assert.equal(result.ok, true);
  assert.deepEqual(Object.values(result.diagnostics.matches), [1, 1, 1, 1]);
  for (const missing of fixtures()) {
    assert.equal(rspack.planFactories(fixtures().filter(f => f.key !== missing.key)).ok, false);
  }
  const duplicate = { key: "Other", source: fixtures()[0].source.replace(/^UI/, "Other") };
  assert.equal(rspack.planFactories([...fixtures(), duplicate]).diagnostics.reason, "ambiguous-gates");
});

test("Rspack supports inlined gates and rejects ambiguity across old and new shapes", () => {
  const result = rspack.planFactories(inlineFixtures());
  assert.equal(result.ok, true, JSON.stringify(result.diagnostics));
  assert.deepEqual(Object.values(result.diagnostics.matches), [1, 1, 1, 1]);
  for (const factory of result.factories) new vm.Script(`({${factory.source}})`);
  for (const key of ["Request", "Queue"]) {
    const extra = inlineFixtures().find(f => f.key === key);
    const duplicate = { key: "Other", source: extra.source.replace(key, "Other") };
    assert.equal(rspack.planFactories([...fixtures(), duplicate]).diagnostics.reason, "ambiguous-gates");
  }
  const changed = inlineFixtures();
  changed[2].source = changed[2].source.replace("})(),options?.usePermissionSelection", "})(),other?.usePermissionSelection");
  assert.equal(rspack.planFactories(changed).diagnostics.reason, "incomplete-gates");
  for (const [before, after] of [
    ["}(manager.requestClient", "}(other.requestClient"],
    ["await runtime.isUsingCopilotInference()", "await other.isUsingCopilotInference()"],
    ["readDefault(conversation?.latestModel||null)", "other(conversation?.latestModel||null)"],
    ["return await eligible()", "/*" + "x".repeat(1800) + "*/return await eligible()"],
  ]) {
    const changed = inlineFixtures();
    changed[2].source = changed[2].source.replace(before, after);
    assert.equal(rspack.planFactories(changed).diagnostics.reason, "incomplete-gates");
  }
});

test("Rspack accepts mixed factory syntax and exact provider-aware queue bindings", () => {
  const current = providerAwareFixtures();
  const result = rspack.planFactories(current);
  assert.equal(result.ok, true, JSON.stringify(result.diagnostics));
  assert.deepEqual(Object.values(result.diagnostics.matches), [1, 1, 1, 1]);
  for (const [before, after] of [
    ["manager.getConversation(thread)", "manager.getConversation(other)"],
    ["manager.getThreadModelProvider(thread)", "manager.getThreadModelProvider(other)"],
    ["readDefault(conversation)", "readDefault(message)"],
  ]) {
    const changed = providerAwareFixtures();
    changed[2].source = changed[2].source.replace(before, after);
    assert.equal(rspack.planFactories(changed).diagnostics.reason, "incomplete-gates");
  }
});

test("Rspack factory discovery keeps originals on re-prepare without executing modules", async () => {
  const source = 'const original=({UI(e,t){throw Error("readServiceTier must not execute")}}).UI;const replacement=({UI(e,t){throw Error("patched factory must not execute")}}).UI;replacement.__codexPlusNativeFastOriginal=original;export const __webpack_require__={m:{UI:replacement,ignored:()=>null}};';
  const found = await rspack.readFactories('data:text/javascript,' + encodeURIComponent(source), 1);
  assert.deepEqual(found, [{ key: "UI", source: 'UI(e,t){throw Error("readServiceTier must not execute")}' }]);
});

test("Rspack picker discovery abandons an absent picker immediately", async () => {
  const source = 'export const __webpack_require__={m:{UI:()=>null}};';
  const started = performance.now();
  const found = await rspack.readFactories('data:text/javascript,' + encodeURIComponent(source), 50, { fast: false, picker: true });
  assert.deepEqual(found, []);
  assert.ok(performance.now() - started < 100);
});

test("Rspack cold-start discovery waits for lazy factories without invoking them", async () => {
  const source = `export const __webpack_require__={m:{}};setTimeout(()=>Object.assign(__webpack_require__.m,{${fixtures().map(f=>f.source).join(",")}}),20);`;
  const found = await rspack.readFactories('data:text/javascript,' + encodeURIComponent(source), 5);
  assert.equal(rspack.planFactories(found).ok, true);
});

test("Rspack rejects invalid, shadowed and already patched factories", () => {
  assert.equal(rspack.planFactories([...fixtures(), fixtures()[0]]).ok, false);
  assert.equal(rspack.planFactories([{ key: "UI", source: "Other(e,t){}" }]).ok, false);
  assert.equal(rspack.planFactories([{ key: "UI", source: "UI(e,t){return import.meta.url}" }]).ok, false);
  for (const makeFixtures of [fixtures, inlineFixtures]) {
    const factories = makeFixtures();
    factories[2].source = factories[2].source.replaceAll("account:account", "account:runtime").replaceAll("account?.type", "runtime?.type");
    assert.equal(rspack.planFactories(factories).diagnostics.reason, "shadowed-bindings");
    assert.equal(rspack.planFactories(rspack.planFactories(makeFixtures()).factories).ok, false);
  }
});

for (const [shape, makeFixtures] of [["legacy", fixtures], ["inlined", inlineFixtures], ["provider-aware", providerAwareFixtures], ["interactive-prep", interactivePrepFixtures], ["cached-helper-26.1212", cachedHelperFixtures], ["literal-local-host-26.1215", literalLocalHostFixtures]]) {
  test(`Rspack ${shape} UI and request access preserve auth, host and opt-in boundaries`, async () => {
    const factories = rspack.planFactories(makeFixtures()).factories;
    for (const enabled of [true, false]) for (const localApi of [true, false]) {
      const window = context(enabled, localApi);
      for (const host of ["local", "remote"]) for (const auth of ["apikey", "apiKey", "chatgpt", "personalAccessToken", "amazonBedrock", "copilot", null]) {
        const official = ["chatgpt", "personalAccessToken", "amazonBedrock"].includes(auth);
        const expected = official || enabled && host === "local" && (["apikey", "apiKey"].includes(auth) || auth == null && localApi);
        const ui = load(factories.find(f => f.key === "UI").source, window, { account: () => auth == null ? null : { authMethod: auth } });
        assert.equal(!!ui({ hostId: host }).serviceTierAccess, expected);
        let queries = 0;
        const request = load(factories.find(f => f.key === "Request").source, window, {
          auth: async () => auth, requirements: async () => { queries++; return { fast: true }; }, parse: v => v,
        });
        assert.equal(!!await request({ query: { setData() {} } }, host), expected);
        assert.equal(queries, expected ? 1 : 0);
      }
    }
  });

  test(`Rspack ${shape} queue gates preserve Standard, priority, ultrafast, Copilot and remote behavior`, async () => {
    const source = rspack.planFactories(makeFixtures()).factories.find(f => f.key === "Queue").source;
    for (const enabled of [true, false]) for (const copilot of [true, false]) for (const host of ["local", "remote"]) {
      const queue = load(source, context(enabled), { read: async (client, logger, model, eligible) => await eligible() ? "priority" : null, prep: ctx => Boolean(ctx?.needsPrep) });
      let reads = 0;
      const manager = {
        getHostId: () => host,
        getAccount: async () => { reads++; return { account: { type: "apiKey" } }; },
        getConversation: () => ({ latestModel: "model" }),
        getThreadModelProvider: () => "provider",
      };
      const deps = { runtime: { isUsingCopilotInference: async () => copilot }, settings: { readPermissionRefreshEnabled: () => true } };
      const expected = enabled && host === "local" && !copilot;
      assert.equal(await queue.defaults(manager, deps, () => {}).readServiceTier("model"), expected ? "priority" : null);
      assert.equal(reads, host === "local" && copilot ? 0 : 1);
      const submit = queue.explicit(manager, deps, async () => "inherited");
      for (const tier of [null, "default", "priority", "ultrafast"]) {
        reads = 0;
        assert.equal(await submit({}, { submissionOptions: { serviceTier: tier }, context: {} }), expected ? tier : null);
        assert.equal(reads, tier == null ? 0 : 1);
        assert.equal(await submit({}, { submissionOptions: { serviceTier: tier, executionHostId: "remote" }, context: {} }), null);
      }
      assert.equal(await submit({}, { context: {} }), "inherited");
    }
    const queue = load(source, context(true, true), { read: async (client, logger, model, eligible) => await eligible() ? "priority" : null, prep: ctx => Boolean(ctx?.needsPrep) });
    for (const auth of ["chatgpt", "amazonBedrock", null]) {
      const manager = {
        getHostId: () => "local",
        getAccount: async () => ({ account: auth == null ? null : { type: auth } }),
        getConversation: () => null,
        getThreadModelProvider: () => "provider",
      };
      const deps = { runtime: { isUsingCopilotInference: async () => false }, settings: { readPermissionRefreshEnabled: () => true } };
      assert.equal(await queue.defaults(manager, deps, () => {}).readServiceTier("model"), "priority");
      assert.equal(await queue.explicit(manager, deps, () => null)({}, { submissionOptions: { serviceTier: "priority" }, context: {} }), "priority");
      if (auth == null) {
        deps.runtime = {};
        assert.equal(await queue.explicit(manager, deps, () => null)({}, { submissionOptions: { serviceTier: "priority" }, context: {} }), null);
      }
    }
  });
}

const runtimeSource = 'const require={m:{},o:(o,k)=>Object.prototype.hasOwnProperty.call(o,k),O(){}};const register=chunk=>{var key,unused,ids=chunk.__rspack_esm_ids,modules=chunk.__webpack_modules__,run=chunk.__rspack_esm_runtime,i=0;for(key in modules)require.o(modules,key)&&(require.m[key]=modules[key]);for(run&&run(require);i<ids.length;i++){}require.O()};require.C=register;import*as support from"./782259.abcdef.js";require.C(support);export{require as __webpack_require__,register};';
const reorderedRuntimeSource = runtimeSource
  .replace("var key,unused,ids=chunk.__rspack_esm_ids,modules=chunk.__webpack_modules__,run=chunk.__rspack_esm_runtime,i=0;", "var key,modules=chunk.__webpack_modules__,run=chunk.__rspack_esm_runtime;")
  .replace("for(run&&run(require);i<ids.length;i++)", "run&&run(require);for(var ids=chunk.__rspack_esm_ids,i=0;i<ids.length;i++)");
const chunkSource = 'export const __rspack_esm_id=782259;export const __rspack_esm_ids=[782259];export const __webpack_modules__={};';

test("desktop reset uses the bound provider and native model/effort setter with Fast off", async () => {
  const target = "gpt-5.6-sol";
  const managed = ["first/astra", "second/astra"];
  const rows = [...managed, target].map(model => ({ model, displayName: model, defaultReasoningEffort: "high",
    supportedReasoningEfforts: [{ reasoningEffort: "high" }], isDefault: model === target }));
  const factories = [{ key: "Picker", source: "Picker(module,exports,require){module.exports=function(input){const {context,host,query,eligible,original,choose,setMode,setModel,guard}=input;let modelHost=context?.modelHostId??host;let{data:catalog,status:status,isEnabled:enabled,isFetching:fetching,refetch:refetch}=query(),ready=true;let recommended=eligible?.find(original),options=(0,choose.Qv)(eligible,{sliderModelsConfig:ready,stripGptPrefix:true});let reset=0===options.length?void 0:()=>{let choice=(0,choose.Pd)(options,null==recommended?void 0:`${recommended.model}:${recommended.defaultReasoningEffort}`);(null==choice||guard(choice.model))&&(setMode(\"default\"),null!=choice&&setModel(choice.model,choice.reasoningEffort))};return {isTeamCatalog:catalog?.isTeamCatalog,onSelectDefault:reset}}}" }];
  const window = context(false);
  window.__codexPlusGatewayPickerPatchRequested = true;
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, "native-fast-rspack.js"), "utf8"), { window, Error, URL });
  const bundle = fs.readFileSync(path.join(__dirname, "renderer-inject.js"), "utf8");
  const resolver = bundle.match(/^  window\.__codexPlusGatewayPickerDefault = [^]*?^  };$/m);
  assert.ok(resolver);
  const profile = { id: "codex-plus-gateway", model: managed[0] };
  const state = { window, codexPlusBackendSettingsLoaded: true, codexPlusBackendSettings: {}, codexModelCatalogActiveProfile: () => profile };
  vm.runInNewContext(resolver[0], state);
  const prepared = await window.__codexPlusNativeFastUnlock.prepareDocumentModules({
    location: new URL("app://-/index.html"), document: { scripts: [{ src: "app://-/assets/348410.abcdef.js" }] },
    fetchText: async url => url.includes("348410") ? runtimeSource : chunkSource, readRspackFactories: async () => factories,
  });
  assert.equal(prepared.diagnostics.rewriters.gatewayPicker, "patched");
  assert.equal(prepared.diagnostics.rewriters.fast, undefined);
  const sandbox = { window };
  vm.runInNewContext(prepared.modules[0].patchedSource.replaceAll("export const ", "const ") + ";globalThis.install=__rspack_esm_runtime", sandbox);
  const runtime = { m: {} };
  sandbox.install(runtime);
  runtime.m.Picker = () => assert.fail("original factory");
  const module = {};
  runtime.m.Picker(module, {}, null);
  const writes = [];
  const input = { context: {}, host: "local", query: () => ({ data: { isTeamCatalog: false } }), eligible: rows,
    original: row => row.isDefault, guard: () => true, setMode: mode => writes.push(mode),
    setModel: (model, effort) => writes.push([model, effort]), choose: {
      Qv: () => [{ id: target + ":high", model: target, reasoningEffort: "high" }],
      Pd: (options, id) => options.find(option => option.id === id) ?? options[0],
    } };
  const reset = () => { writes.length = 0; module.exports(input).onSelectDefault?.(); return writes.slice(); };
  assert.deepEqual(reset(), ["default", [managed[0], "high"]]);
  profile.model = managed[1];
  assert.deepEqual(reset(), ["default", [managed[1], "high"]]);
  state.codexPlusBackendSettings.codexMultiInstance = true;
  state.codexModelCatalog = { model_provider: profile.id, default_model: managed[0] };
  assert.deepEqual(reset(), ["default", [managed[0], "high"]]);
  state.codexPlusBackendSettings.codexMultiInstance = false;
  input.guard = () => false;
  assert.deepEqual(reset(), []);
  input.guard = () => true;
  input.host = "remote";
  assert.deepEqual(reset(), ["default", [target, "high"]]);
  input.host = "local";
  input.context.modelHostId = "remote";
  assert.deepEqual(reset(), ["default", [target, "high"]]);
  input.context.modelHostId = "local";
  input.query = () => ({ data: { isTeamCatalog: true } });
  assert.deepEqual(reset(), ["default", [target, "high"]]);
  input.query = () => ({ data: {} });
  input.choose.Qv = () => [];
  assert.deepEqual(reset(), ["default", [managed[1], "high"]]);
  profile.model = "absent/astra";
  assert.deepEqual(reset(), []);
});

test("Rspack registration replaces duplicate chunk factories without touching other modules", () => {
  const prepared = rspack.prepare(chunkSource, "app://-/assets/782259.abcdef.js", fixtures(), source => ({ source }), source => source);
  assert.equal(prepared.ok, true, JSON.stringify(prepared.diagnostics));
  const source = prepared.modules[0].patchedSource.replaceAll("export const ", "const ") + ";globalThis.install=__rspack_esm_runtime";
  const sandbox = { window: context() };
  vm.runInNewContext(source, sandbox);
  const require = { m: {} };
  const originalMap = require.m;
  sandbox.install(require);
  const register = chunk => { for (const key of Object.keys(chunk.__webpack_modules__)) require.m[key] = chunk.__webpack_modules__[key]; };
  const original = function original() {};
  register({ __rspack_esm_ids: [1], __webpack_modules__: { UI: original, untouched: original } });
  assert.notEqual(require.m.UI, original);
  assert.equal(require.m.UI.__codexPlusNativeFastOriginal, original);
  assert.equal(require.m.untouched, original);
  assert.equal(originalMap.UI, require.m.UI);
  const replacement = require.m.UI;
  register({ __rspack_esm_ids: [2], __webpack_modules__: { UI: original } });
  assert.equal(require.m.UI, replacement);
});

test("Rspack registration compiles and installs anonymous factories by module key", () => {
  const prepared = rspack.prepare(chunkSource, "app://-/assets/782259.abcdef.js",
    providerAwareFixtures(), source => ({ source }), source => source);
  assert.equal(prepared.ok, true, JSON.stringify(prepared.diagnostics));
  const sandbox = { window: context() };
  vm.runInNewContext(prepared.modules[0].patchedSource.replaceAll("export const ", "const ")
    + ";globalThis.install=__rspack_esm_runtime", sandbox);
  const require = { m: {} };
  sandbox.install(require);
  const original = function original() {};
  require.m.Request = original;
  assert.equal(require.m.Request.__codexPlusNativeFastOriginal, original);
  assert.notEqual(require.m.Request, original);
});

test("Rspack response watchdog distinguishes executed, unexecuted and missing fulfilled chunks (#3224)", async () => {
  const runtimeUrl = "app://-/assets/348410.abcdef.js";
  const chunkUrl = "app://-/assets/782259.abcdef.js";
  const page = async () => {
    const window = context();
    const timers = new Map();
    let next = 0;
    let domReady = null;
    window.document = {
      readyState: "loading",
      addEventListener: (type, listener) => { if (type === "DOMContentLoaded") domReady = listener; },
      removeEventListener: (type, listener) => { if (domReady === listener) domReady = null; },
    };
    window.setTimeout = (callback, delay) => { timers.set(++next, { callback, delay }); return next; };
    window.clearTimeout = id => timers.delete(id);
    vm.runInNewContext(fs.readFileSync(path.join(__dirname, "native-fast-rspack.js"), "utf8"), { window, Error, URL });
    const api = window.__codexPlusNativeFastUnlock;
    const prepared = await api.prepareDocumentModules({
      location: new URL("app://-/index.html"), document: { scripts: [{ src: runtimeUrl }] },
      fetchText: async value => value === runtimeUrl ? runtimeSource : chunkSource, readRspackFactories: async () => fixtures(),
    });
    assert.equal(prepared.ok, true, JSON.stringify(prepared.diagnostics));
    // 新文档：bootstrap 置 armed，Rust 登记的脚本再装守护。
    window.__codexPlusNativeFastPatchState = "armed";
    assert.equal(api.armResponseModule({ url: chunkUrl, rewriters: prepared.diagnostics.rewriters }).ok, true);
    const fulfill = () => {
      const sandbox = { window };
      vm.runInNewContext(prepared.modules[0].patchedSource.replaceAll("export const ", "const ")
        + ";globalThis.install=__rspack_esm_runtime", sandbox);
      return sandbox.install;
    };
    const expire = () => { domReady?.(); for (const [id, timer] of [...timers]) { timers.delete(id); timer.callback(); } };
    return { window, timers, fulfill, expire, domReady: () => domReady?.() };
  };

  const patched = await page();
  const install = patched.fulfill();
  assert.equal(patched.window.__codexPlusNativeFastResponseLoaded, chunkUrl, "分块求值即记下回填地址");
  assert.equal(patched.window.__codexPlusNativeFastCompiled, undefined);
  install({ m: {} });
  assert.equal(patched.window.__codexPlusNativeFastCompiled, "v1");
  assert.equal(patched.window.__codexPlusNativeFastPatchState, "patched");
  patched.domReady();
  assert.equal(patched.timers.size, 0, "补丁执行后不再计时");
  patched.expire();
  assert.equal(patched.window.__codexPlusNativeFastPatchState, "patched");

  const unexecuted = await page();
  unexecuted.fulfill();
  unexecuted.domReady();
  assert.equal([...unexecuted.timers.values()][0].delay, 30000);
  unexecuted.expire();
  assert.equal(unexecuted.window.__codexPlusNativeFastPatchState, "failed");
  assert.equal(unexecuted.window.__codexPlusNativeFastFailureReason, "module-execution-timeout");

  const missing = await page();
  missing.expire();
  assert.equal(missing.window.__codexPlusNativeFastPatchState, "failed");
  assert.equal(missing.window.__codexPlusNativeFastFailureReason, "response-not-intercepted");
  assert.equal(missing.window.__codexPlusNativeFastModuleDiagnostics.reason, "response-not-intercepted");
});

test("Rspack runtime preparation fails closed on missing or ambiguous registration", () => {
  const select = source => rspack.registrationChunk(source, "app://-/assets/123.abc.js");
  assert.equal(select(runtimeSource), "app://-/assets/782259.abcdef.js");
  assert.equal(select(runtimeSource.replace("require.m[key]=modules[key]", "require.m[key]=null")), null);
  assert.equal(select(runtimeSource + runtimeSource), null);
  assert.equal(select(runtimeSource.replace("./782259.abcdef.js", "https://example.com/782259.abcdef.js")), null);
  assert.equal(select(reorderedRuntimeSource), "app://-/assets/782259.abcdef.js");
  for (const changed of [
    reorderedRuntimeSource + reorderedRuntimeSource,
    runtimeSource + reorderedRuntimeSource,
    reorderedRuntimeSource.replace("require.m[key]=modules[key]", "require.m[key]=null"),
    reorderedRuntimeSource.replace("run&&run(require)", "run&&run(other)"),
    reorderedRuntimeSource.replace("ids=chunk.__rspack_esm_ids", "ids=other.__rspack_esm_ids"),
    reorderedRuntimeSource.replace("./782259.abcdef.js", "https://example.com/782259.abcdef.js"),
  ]) assert.equal(select(changed), null);
  const prepare = source => rspack.prepare(source, "app://-/assets/782259.abcdef.js", fixtures(), source => ({ source }), source => source);
  assert.equal(prepare(chunkSource.replace("export const __rspack_esm_id=782259;", "")).ok, true);
  assert.equal(prepare(chunkSource.replace("__rspack_esm_ids=[782259]", "__rspack_esm_ids=[782259,123]")).ok, false);
  assert.equal(prepare(chunkSource + "export const __rspack_esm_runtime=()=>{};").ok, false);
  assert.equal(prepare(chunkSource + "const __codexPlusFastFactories={};").ok, false);
});

test("Rspack document preparation discovers numbered entries and preserves the import base", async () => {
  const window = context();
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, "native-fast-rspack.js"), "utf8"), { window, Error, URL });
  const api = window.__codexPlusNativeFastUnlock;
  const url = "app://-/assets/348410.abcdef.js";
  const support = "app://-/assets/782259.abcdef.js";
  const source = runtimeSource + 'function load(id){return import("../"+require.u(id))}const base=import.meta.url;';
  const options = {
    location: new URL("app://-/index.html"), document: { scripts: [{ src: url }] },
    fetchText: async value => value === url ? source : chunkSource + 'const base=import.meta.url;', readRspackFactories: async () => fixtures(),
  };
  const result = await api.prepareDocumentModules(options);
  assert.equal(result.ok, true, JSON.stringify(result.diagnostics));
  assert.equal(result.modules.length, 1);
  assert.equal(result.modules[0].url, support);
  assert.ok(result.modules[0].patchedSource.includes(`const base="${support}"`));
  assert.ok(result.modules[0].patchedSource.includes('window.__codexPlusNativeFastCompiled="v1"'));

  const inlined = await api.prepareDocumentModules({
    ...options, fetchText: async value => value === url ? reorderedRuntimeSource : chunkSource.replace("export const __rspack_esm_id=782259;", ""),
    readRspackFactories: async () => inlineFixtures(),
  });
  assert.equal(inlined.ok, true, JSON.stringify(inlined.diagnostics));
  assert.equal(inlined.modules[0].url, support);
  assert.deepEqual(Object.values(inlined.diagnostics.matches), [1, 1, 1, 1]);

  for (const expression of ['import("../"+other.u(id))', 'import("../"+require.u(id+1))', 'import(name)', 'import("../../"+require.u(id))']) {
    const result = await api.prepareDocumentModules({ ...options, fetchText: async value => value === url ? runtimeSource : chunkSource + `function load(id){return ${expression}}` });
    assert.equal(result.ok, false, expression);
    assert.equal(result.diagnostics.reason, "nonliteral-dynamic-import");
    assert.equal(result.modules.length, 0);
  }
  const partial = await api.prepareDocumentModules({ ...options, readRspackFactories: async () => fixtures().slice(0, 2) });
  assert.equal(partial.ok, false);
  assert.equal(partial.modules.length, 0);
  const duplicated = await api.prepareDocumentModules({ ...options, fetchText: async () => runtimeSource, document: { scripts: [{ src: url }, { src: "app://-/assets/123.abc.js" }] } });
  assert.equal(duplicated.diagnostics.reason, "ambiguous-rspack-runtime");
  const unavailable = await api.prepareDocumentModules({ ...options, readRspackFactories: async () => { throw Error("unavailable"); } });
  assert.equal(unavailable.diagnostics.reason, "rspack-modules-unavailable");

  for (const bad of ["https://example.com/assets/123.abc.js", "app://other/assets/123.abc.js", "app://-/assets/async/123.abc.js"]) {
    let fetched = false;
    const result = await api.prepareDocumentModules({ ...options, document: { scripts: [{ src: bad }] }, fetchText: async () => { fetched = true; return source; } });
    assert.equal(result.ok, false);
    assert.equal(fetched, false);
  }
  api.runtime.update({ enhancementsEnabled: false, codexAppNativeFastUnlock: true });
  assert.equal((await api.prepareDocumentModules(options)).diagnostics.reason, "disabled");
});

test("Rspack document preparation finds the runtime after four leading entry scripts (issue #3103)", async () => {
  const window = context();
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, "native-fast-rspack.js"), "utf8"), { window, Error, URL });
  const api = window.__codexPlusNativeFastUnlock;
  // 26.1111 起 index.html 有 5 个入口，runtime 排在最后；前面的都是普通分块。
  const runtimeUrl = "app://-/assets/348410.abcdef.js";
  const leading = ["903838.a1", "203305.b2", "727403.c3", "936243.d4"].map(name => `app://-/assets/${name}.js`);
  const fetched = [];
  const result = await api.prepareDocumentModules({
    location: new URL("app://-/index.html"),
    document: { scripts: [...leading, runtimeUrl].map(src => ({ src })) },
    fetchText: async value => { fetched.push(value); return value === runtimeUrl ? reorderedRuntimeSource : chunkSource; },
    readRspackFactories: async () => inlineFixtures(),
  });
  assert.equal(result.ok, true, JSON.stringify(result.diagnostics));
  assert.ok(fetched.includes(runtimeUrl));
  assert.equal(result.modules[0].url, "app://-/assets/782259.abcdef.js");
  assert.deepEqual(Object.values(result.diagnostics.matches), [1, 1, 1, 1]);
});

test("Rspack queue-explicit-access supports leading interactive-preparation guard and preserves pause behavior", async () => {
  const result = rspack.planFactories(interactivePrepFixtures());
  assert.equal(result.ok, true, JSON.stringify(result.diagnostics));
  assert.deepEqual(result.diagnostics.matches, {
    "ui-access": 1,
    "request-access": 1,
    "queue-default-access": 1,
    "queue-explicit-access": 1,
  });

  const queueSource = result.factories.find(f => f.key === "Queue").source;
  let accountReads = 0;
  const queue = load(queueSource, context(true), {
    read: async (client, logger, model, eligible) => await eligible() ? "priority" : null,
    prep: ctx => Boolean(ctx?.needsPrep),
  });
  const manager = {
    getHostId: () => "local",
    getAccount: async () => { accountReads++; return { account: { type: "apiKey" } }; },
    getConversation: () => ({ latestModel: "model" }),
    getThreadModelProvider: () => "provider",
  };
  const deps = { runtime: { isUsingCopilotInference: async () => false }, settings: { readPermissionRefreshEnabled: () => true } };
  const submit = queue.explicit(manager, deps, async () => "inherited");

  assert.deepEqual(
    { ...(await submit({}, { submissionOptions: { serviceTier: "priority" }, context: { needsPrep: true } })) },
    { status: "paused", reason: "interactive-preparation-required" },
  );
  assert.equal(accountReads, 0, "前置暂停守卫必须保留且短路后续读取");
  assert.equal(await submit({}, { submissionOptions: { serviceTier: "priority" }, context: {} }), "priority");
  assert.equal(accountReads, 1);

  // 非暂停声明语句（例如可能遮蔽变量的 let）仍安全拒绝。
  const shadowed = providerAwareFixtures();
  shadowed[2].source = shadowed[2].source.replace(
    "return async(conversation,message)=>{let options=message.submissionOptions",
    "return async(conversation,message)=>{let message={};let options=message.submissionOptions",
  );
  const shadowedPlan = rspack.planFactories(shadowed);
  assert.equal(shadowedPlan.ok, false);
  assert.equal(shadowedPlan.diagnostics.reason, "incomplete-gates");
  assert.equal(shadowedPlan.diagnostics.matches["queue-explicit-access"], 0);

  // 同时命中旧版与新版队列工厂时必须判为 ambiguous-gates。
  const duplicated = [...providerAwareFixtures(), { key: "Queue2", source: interactivePrepFixtures()[2].source }];
  const duplicatedPlan = rspack.planFactories(duplicated);
  assert.equal(duplicatedPlan.ok, false);
  assert.equal(duplicatedPlan.diagnostics.reason, "ambiguous-gates");
  assert.equal(duplicatedPlan.diagnostics.matches["queue-explicit-access"], 2);
});

test("Rspack prepare preserves gate match counts on incomplete-gates and ambiguous-gates failures", async () => {
  const missingExplicit = providerAwareFixtures();
  missingExplicit[2].source = missingExplicit[2].source.replace(
    "settings.readPermissionRefreshEnabled()",
    "settings.otherRefreshEnabled()",
  );
  const incomplete = rspack.prepare(
    chunkSource,
    "app://-/assets/782259.abcdef.js",
    missingExplicit,
    source => ({ source }),
    source => source,
  );
  assert.equal(incomplete.ok, false);
  assert.deepEqual(incomplete.modules, []);
  assert.equal(incomplete.diagnostics.reason, "incomplete-gates");
  assert.equal(incomplete.diagnostics.rewriters.fast, "incomplete-gates");
  assert.deepEqual(incomplete.diagnostics.matches, {
    "ui-access": 1,
    "request-access": 1,
    "queue-default-access": 1,
    "queue-explicit-access": 0,
  });

  const duplicateUi = [...providerAwareFixtures(), { key: "UI2", source: providerAwareFixtures()[0].source.replace(/^UI/, "UI2") }];
  const ambiguous = rspack.prepare(
    chunkSource,
    "app://-/assets/782259.abcdef.js",
    duplicateUi,
    source => ({ source }),
    source => source,
  );
  assert.equal(ambiguous.ok, false);
  assert.deepEqual(ambiguous.modules, []);
  assert.equal(ambiguous.diagnostics.reason, "ambiguous-gates");
  assert.equal(ambiguous.diagnostics.rewriters.fast, "ambiguous-gates");
  assert.deepEqual(ambiguous.diagnostics.matches, {
    "ui-access": 2,
    "request-access": 1,
    "queue-default-access": 1,
    "queue-explicit-access": 1,
  });

  // 验证端到端 prepareDocumentModules 失败分支也保留 matches 计数，便于桥接诊断日志输出。
  const window = context();
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, "native-fast-rspack.js"), "utf8"), { window, Error, URL });
  const api = window.__codexPlusNativeFastUnlock;
  const runtimeUrl = "app://-/assets/348410.abcdef.js";
  const docFailed = await api.prepareDocumentModules({
    location: new URL("app://-/index.html"),
    document: { scripts: [{ src: runtimeUrl }] },
    fetchText: async value => value === runtimeUrl ? reorderedRuntimeSource : chunkSource,
    readRspackFactories: async () => missingExplicit,
  });
  assert.equal(docFailed.ok, false);
  assert.equal(docFailed.diagnostics.reason, "incomplete-gates");
  assert.deepEqual({ ...docFailed.diagnostics.matches }, {
    "ui-access": 1,
    "request-access": 1,
    "queue-default-access": 1,
    "queue-explicit-access": 0,
  });
});

test("Rspack 26.1212 accepts relocated cache slots and indirect calls with the same bindings", () => {
  const factories = cachedHelperFixtures();
  factories[0].source = factories[0].source
    .replace('return"chatgpt"===a||"personalAccessToken"===a||"amazonBedrock"===a', 'return a==="chatgpt"||a==="personalAccessToken"||a==="amazonBedrock"')
    .replace("let cache=[]", " ".repeat(350) + "let cache=[]")
    .replaceAll("cache[0]", "cache[10]").replaceAll("cache[1]", "cache[11]")
    .replace("n.account(host)", "(0,n.account)(host)");
  const plan = rspack.planFactories(factories);
  assert.equal(plan.ok, true, JSON.stringify(plan.diagnostics));
  const ui = load(plan.factories.find(f => f.key === "UI").source, context(true), { account: () => ({ authMethod: "apikey" }) });
  assert.equal(ui({ hostId: "local" }).serviceTierAccess.fast, true);
  assert.equal(ui({ hostId: "remote" }).serviceTierAccess, null);
});

test("Rspack 26.1212 cached helper ui-access and direct-call request-access preserve host/runtime boundaries (#3741)", async () => {
  const plan = rspack.planFactories(cachedHelperFixtures());
  assert.equal(plan.ok, true, JSON.stringify(plan.diagnostics));
  assert.deepEqual(plan.diagnostics.matches, {
    "ui-access": 1,
    "request-access": 1,
    "queue-default-access": 1,
    "queue-explicit-access": 1,
  });
  for (const factory of plan.factories) {
    new vm.Script(factory.source.startsWith("function(") ? `(${factory.source})` : `({${factory.source}})`);
  }

  // 验证 React Compiler 槽位按 authMethod 单键缓存时，同实例从 remote 切回 local 仍能实时放行，
  // 且动态关闭 runtime 开关后立即收紧；原始导出的 isOfficial 辅助函数本身不被改写。
  const window = context(true, false);
  const ui = load(plan.factories.find(f => f.key === "UI").source, window, {
    account: () => ({ authMethod: "apiKey" }),
  });
  assert.equal(ui.isOfficial("apiKey"), false);
  assert.equal(ui.isOfficial("chatgpt"), true);
  const request = load(plan.factories.find(f => f.key === "Request").source, window, {
    auth: async () => "apikey", requirements: async () => "ok", parse: value => value,
  });
  const scope = { query: { setData() {} } };
  for (const hostId of ["local", "remote", "local"]) {
    const access = ui({ hostId }).serviceTierAccess;
    if (hostId === "local") assert.deepEqual({ ...access }, { fast: true });
    else assert.equal(access, null);
    assert.equal(await request(scope, hostId), hostId === "local" ? "ok" : null);
  }
  window.__codexPlusNativeFastUnlock.runtime.update({ enhancementsEnabled: false, codexAppNativeFastUnlock: true });
  assert.equal(ui({ hostId: "local" }).serviceTierAccess, null);
  assert.equal(await request(scope, "local"), null);

  // 新旧 UI 或 Request 同时出现时必须判为 ambiguous-gates。
  const duplicateUi = [...cachedHelperFixtures(), { key: "LegacyUI", source: fixtures()[0].source.replace(/^UI/, "LegacyUI") }];
  const duplicateUiPlan = rspack.planFactories(duplicateUi);
  assert.equal(duplicateUiPlan.ok, false);
  assert.equal(duplicateUiPlan.diagnostics.reason, "ambiguous-gates");
  assert.equal(duplicateUiPlan.diagnostics.matches["ui-access"], 2);

  const duplicateReq = [...cachedHelperFixtures(), { key: "LegacyReq", source: fixtures()[1].source.replace(/^Request/, "LegacyReq") }];
  const duplicateReqPlan = rspack.planFactories(duplicateReq);
  assert.equal(duplicateReqPlan.ok, false);
  assert.equal(duplicateReqPlan.diagnostics.reason, "ambiguous-gates");
  assert.equal(duplicateReqPlan.diagnostics.matches["request-access"], 2);

  // 辅助函数名不匹配或缓存槽位被改写时安全拒绝。
  for (const [before, after] of [
    ["cached=isOfficial(auth)", "cached=otherHelper(auth)"],
    ['return"chatgpt"===a||"personalAccessToken"===a', 'return"other"===a||"personalAccessToken"===a'],
    ["let ok=cached", "let ok=otherVar"],
    ["hostId:host", "hostId:other"],
    ["cache[1]=cached", "cache[1]=other"],
    ["cache[0]=auth", "cache[7]=auth"],
    ["cached=cache[1]", "cached=cache[7]"],
    ["cache[1]=cached):cached=cache[1]", "cache[0]=cached):cached=cache[0]"],
  ]) {
    const mutated = cachedHelperFixtures();
    mutated[0].source = mutated[0].source.replace(before, after);
    const failed = rspack.planFactories(mutated);
    assert.equal(failed.ok, false, before);
    assert.equal(failed.diagnostics.reason, "incomplete-gates", before);
    assert.equal(failed.diagnostics.matches["ui-access"], 0, before);
  }
});

test("Rspack 26.1215 discovers runtime at 24th entry and matches literal local host fallback (#3908)", async () => {
  const window = context(true, false);
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, "native-fast-rspack.js"), "utf8"), { window, Error, URL });
  const api = window.__codexPlusNativeFastUnlock;
  const runtimeUrl = "app://-/assets/348410.56251b834d.js";
  const leading = Array.from({ length: 23 }, (_, index) => `app://-/assets/${100000 + index}.a${index.toString(16).padStart(4, "0")}.js`);
  const fetched = [];
  const prepared = await api.prepareDocumentModules({
    location: new URL("app://-/index.html"),
    document: { scripts: [...leading, runtimeUrl].map(src => ({ src })) },
    fetchText: async value => {
      fetched.push(value);
      return value === runtimeUrl ? reorderedRuntimeSource : chunkSource;
    },
    readRspackFactories: async () => literalLocalHostFixtures(),
  });
  assert.equal(prepared.ok, true, JSON.stringify(prepared.diagnostics));
  assert.equal(prepared.diagnostics.rewriters.fast, "patched");
  assert.deepEqual({ ...prepared.diagnostics.matches }, {
    "ui-access": 1,
    "request-access": 1,
    "queue-default-access": 1,
    "queue-explicit-access": 1,
  });
  assert.ok(fetched.includes(runtimeUrl), "第 24 个入口脚本必须进入扫描");
  assert.equal(prepared.modules[0].url, "app://-/assets/782259.abcdef.js");

  // 超过扫描预算的异常页面仍覆盖尾部 runtime，并保持同源与扫描上限约束。
  const overflowLeading = Array.from({ length: 79 }, (_, index) => `app://-/assets/${200000 + index}.b${index.toString(16).padStart(4, "0")}.js`);
  const overflowFetched = [];
  const overflowPrepared = await api.prepareDocumentModules({
    location: new URL("app://-/index.html"),
    document: { scripts: [...overflowLeading, runtimeUrl].map(src => ({ src })) },
    fetchText: async value => {
      overflowFetched.push(value);
      return value === runtimeUrl ? reorderedRuntimeSource : chunkSource;
    },
    readRspackFactories: async () => literalLocalHostFixtures(),
  });
  assert.equal(overflowPrepared.ok, true, JSON.stringify(overflowPrepared.diagnostics));
  assert.ok(overflowFetched.includes(runtimeUrl), "尾部 runtime 在超限页面也应被扫描");
  assert.ok(overflowFetched.length <= 65, `应保持扫描上限，实际读取 ${overflowFetched.length} 次`);

  // 缺省 hostId 走 "local" 字面量时放行本机 apiKey，remote 与关闭开关仍严格拒绝。
  const plan = rspack.planFactories(literalLocalHostFixtures());
  assert.equal(plan.ok, true, JSON.stringify(plan.diagnostics));
  for (const factory of plan.factories) {
    new vm.Script(factory.source.startsWith("function(") ? `(${factory.source})` : `({${factory.source}})`);
  }
  const ui = load(plan.factories.find(f => f.key === "UI").source, window, {
    account: () => ({ authMethod: "apiKey" }),
  });
  assert.deepEqual({ ...ui({}).serviceTierAccess }, { fast: true });
  assert.deepEqual({ ...ui({ hostId: "local" }).serviceTierAccess }, { fast: true });
  assert.equal(ui({ hostId: "remote" }).serviceTierAccess, null);
  window.__codexPlusNativeFastUnlock.runtime.update({ enhancementsEnabled: false, codexAppNativeFastUnlock: true });
  assert.equal(ui({}).serviceTierAccess, null);

  // 非 "local" 的其他字符串字面量兜底仍安全拒绝。
  const nonLocal = literalLocalHostFixtures();
  nonLocal[0].source = nonLocal[0].source.replace('arg?.hostId??"local"', 'arg?.hostId??"remote"');
  const rejected = rspack.planFactories(nonLocal);
  assert.equal(rejected.ok, false);
  assert.equal(rejected.diagnostics.reason, "incomplete-gates");
  assert.equal(rejected.diagnostics.matches["ui-access"], 0);

  // 旧版非缓存 UI 形态出现 "local" 字面量兜底同样兼容，且与新版并存时判为 ambiguous-gates。
  const legacyLiteral = fixtures().map((item) => (
    item.key === "UI"
      ? { ...item, source: item.source.replace('fallback="local",host=arg?.hostId??fallback,', 'host=arg?.hostId??"local",') }
      : item
  ));
  assert.equal(rspack.planFactories(legacyLiteral).ok, true);
  const duplicated = [...literalLocalHostFixtures(), { key: "LegacyLiteralUI", source: legacyLiteral[0].source.replace(/^UI/, "LegacyLiteralUI") }];
  const dupPlan = rspack.planFactories(duplicated);
  assert.equal(dupPlan.ok, false);
  assert.equal(dupPlan.diagnostics.reason, "ambiguous-gates");
  assert.equal(dupPlan.diagnostics.matches["ui-access"], 2);
});

test("Rspack 26.1215 patches optional model-speed-restore gate, member host fallback, and keeps Fast waiting when picker is absent", async () => {
  const modelSpeedFactory = {
    key: "ModelSpeed",
    source: 'ModelSpeed(e,t,n){const tierHelper=n.tierHelper,ui=n.ui,reqKey=n.reqKey;let storageKey="composer-speed-by-model-v1";e.exports={restore:function(scope,auth,host,profile,model,localSpeeds){let owner={model:model.model,key:storageKey};if(null==owner||null==auth)return;let saved=localSpeeds?.get(model.model)??"priority";if(null==saved)return;let tier=tierHelper.resolve(model,saved);if(null==tier||!ui.isOfficial(auth.authMethod))return{tier:null,owner:owner};let query={hostId:host,authMethod:auth.authMethod},state=scope.get(reqKey,query),check=data=>data?.fast?tier:null;return state.isLoading?{tier:null,owner:owner,pending:Promise.resolve(check(state.data))}:{tier:check(state.data),owner:owner}}}}',
  };
  const withMemberHost = literalLocalHostFixtures().map((item) => (
    item.key === "UI"
      ? { ...item, source: item.source.replace('arg?.hostId??"local"', 'arg?.hostId??n.defaultHost') }
      : item
  ));
  const plan = rspack.planFactories([...withMemberHost, modelSpeedFactory]);
  assert.equal(plan.ok, true, JSON.stringify(plan.diagnostics));
  assert.deepEqual(plan.diagnostics.matches, {
    "ui-access": 1,
    "request-access": 1,
    "queue-default-access": 1,
    "queue-explicit-access": 1,
    "model-speed-restore": 1,
  });

  const window = context(true, false);
  const ui = load(plan.factories.find(f => f.key === "UI").source, window, {
    defaultHost: "local",
    account: () => ({ authMethod: "apikey" }),
  });
  assert.deepEqual({ ...ui({}).serviceTierAccess }, { fast: true });
  assert.equal(ui({ hostId: "remote" }).serviceTierAccess, null);

  const modelSpeed = load(plan.factories.find(f => f.key === "ModelSpeed").source, window, {
    tierHelper: { resolve: (_m, s) => s },
    ui: { isOfficial: auth => auth === "chatgpt" },
    reqKey: "req",
  });
  const scope = { get: () => ({ isLoading: false, data: { fast: true } }) };
  const model = { model: "gpt-6.3-astra" };
  assert.equal(modelSpeed.restore(scope, { authMethod: "apikey" }, "local", null, model).tier, "priority");
  assert.equal(modelSpeed.restore(scope, { authMethod: "apikey" }, "remote", null, model).tier, null);
  assert.equal(modelSpeed.restore(scope, { authMethod: "copilot" }, "local", null, model).tier, null);
  window.__codexPlusNativeFastUnlock.runtime.update({ enhancementsEnabled: false, codexAppNativeFastUnlock: true });
  assert.equal(modelSpeed.restore(scope, { authMethod: "apikey" }, "local", null, model).tier, null);
  assert.equal(modelSpeed.restore(scope, { authMethod: "chatgpt" }, "local", null, model).tier, "priority");

  // 重复出现 model-speed-restore 门控时仍安全拒绝（ambiguous-gates）。
  const dupSpeed = rspack.planFactories([
    ...withMemberHost,
    modelSpeedFactory,
    { key: "ModelSpeed2", source: modelSpeedFactory.source.replace(/^ModelSpeed/, "ModelSpeed2") },
  ]);
  assert.equal(dupSpeed.ok, false);
  assert.equal(dupSpeed.diagnostics.reason, "ambiguous-gates");
  assert.equal(dupSpeed.diagnostics.matches["model-speed-restore"], 2);

  // 同时开启 fast 与 picker 时，picker 缺失不得截断 fast 的冷启动等待。
  const delayedSource = `export const __webpack_require__={m:{}};setTimeout(()=>Object.assign(__webpack_require__.m,{${fixtures().map(f => f.source).join(",")}}),20);`;
  const waited = await rspack.readFactories("data:text/javascript," + encodeURIComponent(delayedSource), 5, { fast: true, picker: true });
  assert.equal(rspack.planFactories(waited).ok, true);
});
