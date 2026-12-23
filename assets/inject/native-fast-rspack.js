(() => {
  const root = typeof window === "object" ? window : {};
  const id = "[A-Za-z_$][\\w$]*";
  // 26.1212 起 Rspack 将部分 `(0, n.fn)(...)` 优化为直接成员调用 `n.fn(...)`。
  const call = `(?:\\(0,${id}\\.${id}\\)|${id}\\.${id})`;
  const literal = '"[A-Za-z]\\w*"';
  // 26.1215 起 UI 门控中的缺省 hostId 可能由局部变量内联为精确字面量 "local"（#3908），
  // 或保留为模块常量成员访问（如 A.f）。仍拒绝其它字符串字面量。
  const hostFallback = `(?:${id}(?:\\.${id})?|"local")`;
  const allow = (host, auth) => `window.__codexPlusNativeFastUnlock?.runtime?.allow?.(${host},${auth})===true`;
  const gates = [
    {
      kind: "ui-access",
      // 26.1212 起将 authMethod 白名单判断抽成独立辅助函数并经 React Compiler 槽位按 authMethod 缓存；
      // 放行逻辑挂在缓存读取后的局部绑定上，避免 hostId 切换或运行期开关变更被单键缓存污染。
      patterns: [
        [
          `(?<host>${id})=${id}\\?\\.hostId\\?\\?${hostFallback},(?<identity>${id})=${call}\\(\\k<host>\\),`,
          `(?<variable>${id})=(?<gate>\\k<identity>\\?\\.authMethod==="chatgpt"\\|\\|\\k<identity>\\?\\.authMethod==="personalAccessToken"(?:\\|\\|\\k<identity>\\?\\.authMethod===${literal})*),`,
          `(?<method>${id})=\\k<identity>\\?\\.authMethod\\?\\?null;[^{}]{0,300}\\{authMethod:\\k<method>,hostId:\\k<host>\\}`,
          `[^]{0,1500}?serviceTierAccess:`,
        ].join(""),
        [
          `function (?<helper>${id})\\((?<param>${id})\\)\\{return(?:"chatgpt"===\\k<param>\\|\\|"personalAccessToken"===\\k<param>(?:\\|\\|${literal}===\\k<param>)*| \\k<param>==="chatgpt"\\|\\|\\k<param>==="personalAccessToken"(?:\\|\\|\\k<param>===${literal})*)\\}`,
          `[^]{0,500}?`,
          `(?<host>${id})=${id}\\?\\.hostId\\?\\?${hostFallback},(?<identity>${id})=${call}\\(\\k<host>\\),(?<auth>${id})=\\k<identity>\\?\\.authMethod;`,
          // 两个槽位可重排，但各自的读写必须配对，结果不能覆盖身份。
          `(?<cache>${id})\\[(?<authSlot>\\d+)\\]!==\\k<auth>\\?\\((?<cached>${id})=\\k<helper>\\(\\k<auth>\\),`,
          `\\k<cache>\\[\\k<authSlot>\\]=\\k<auth>,\\k<cache>\\[(?!\\k<authSlot>\\])(?<resultSlot>\\d+)\\]=\\k<cached>\\):\\k<cached>=\\k<cache>\\[\\k<resultSlot>\\];`,
          `(?<gate>let (?<variable>${id})=\\k<cached>),(?<method>${id})=\\k<identity>\\?\\.authMethod\\?\\?null;`,
          `[^{}]{0,300}\\{authMethod:\\k<method>,hostId:\\k<host>\\}`,
          `[^]{0,1500}?serviceTierAccess:`,
        ].join(""),
      ],
      distinct: g => (g.cached ? ["host", "identity", "auth", "cached", "variable"] : ["host", "identity"]),
      replacement: g => (g.cached
        ? `let ${g.variable}=(${g.cached}||${allow(g.host, g.auth)})`
        : `(${g.gate}||${allow(g.host, `${g.identity}?.authMethod`)})`),
    },
    {
      kind: "request-access",
      pattern: [
        `async function(?: ${id})?\\((?<scope>${id}),(?<host>${id})\\)\\{let (?<auth>${id})=await ${call}\\(\\k<scope>,\\k<host>\\);`,
        `if\\((?<gate>"chatgpt"!==\\k<auth>&&"personalAccessToken"!==\\k<auth>(?:&&${literal}!==\\k<auth>)*)\\)return null;`,
        `let (?<requirements>${id})=await ${call}\\(\\k<scope>,\\k<host>,\\{priority:"critical"\\}\\);`,
        `return \\k<scope>\\.query\\.setData\\(${id}\\.${id},\\{authMethod:\\k<auth>,hostId:\\k<host>\\},\\k<requirements>\\),${call}\\(\\k<requirements>\\)\\}`,
      ].join(""),
      distinct: ["scope", "host", "auth"],
      replacement: g => `${g.gate}&&!(${allow(g.host, g.auth)})`,
    },
    {
      kind: "queue-default-access",
      patterns: [
        [`(?:${id}|async function\\(${id},${id},${id},${id}\\)\\{[^]{0,1800}?\\})`, "\\k<model>", ""],
        // Newer builds read the model and provider from the queued conversation.
        [`async function\\(${id},${id},${id},${id},${id}\\)\\{[^]{0,1800}?\\}`, "\\k<manager>\\.getConversation\\(\\k<model>\\)\\?\\.latestModel\\|\\|null", ",\\k<manager>\\.getThreadModelProvider\\(\\k<model>\\)"],
      ].map(([reader, model, provider]) => [
        `function\\((?<manager>${id}),\\{runtime:(?<runtime>${id})\\},(?<before>${id}),${id}\\)\\{let (?<pending>${id})=null;`,
        `return\\{async readServiceTier\\((?<model>${id})\\)\\{for\\(;null!=\\k<pending>;\\)await \\k<pending>\\.catch\\(\\(\\)=>void 0\\);`,
        `return \\k<before>\\(\\),${reader}\\(\\k<manager>\\.requestClient,\\k<manager>\\.logger,${model},async\\(\\)=>\\{`,
        `if\\("local"===\\k<manager>\\.getHostId\\(\\)&&await \\k<runtime>\\.isUsingCopilotInference\\(\\)\\)return!1;`,
        `let (?<result>${id})=await \\k<manager>\\.getAccount\\(\\{priority:"critical"\\}\\);`,
        `return (?<gate>\\k<result>\\.account\\?\\.type==="chatgpt"(?:\\|\\|\\k<result>\\.account\\?\\.type===${literal})*)\\}${provider}\\)\\},async writeServiceTier\\(`,
      ].join("")),
      distinct: ["manager", "result"],
      replacement: g => `(${g.gate}||${allow(`${g.manager}.getHostId()`, `${g.result}.account?.type`)})`,
    },
    {
      kind: "queue-explicit-access",
      // 26.1103 将读取档位的闭包内联进 Promise.all；26.1209 在读取 submissionOptions 前增加前置暂停判断；两种结构分别匹配，合并计数。
      patterns: [
        [`let (?<readTier>${id})=async\\(\\)=>\\{`, `\\},\\[${id},${id}\\]=await Promise\\.all\\(\\[\\k<readTier>\\(\\),`, `${id}\\?\\.latestModel\\|\\|null`],
        [`let\\[${id},${id}\\]=await Promise\\.all\\(\\[\\(async\\(\\)=>\\{`, `\\}\\)\\(\\),`, `${id}\\?\\.latestModel\\|\\|null|\\k<conversation>`],
      ].map(([start, end, inherit]) => [
        `function\\((?<manager>${id}),\\{settings:(?<settings>${id}),storage:${id},filesystem:${id},runtime:(?<runtime>${id})\\},(?<readDefault>${id}),${id},${id}\\)\\{`,
        `return async\\((?<conversation>${id}),(?<message>${id})\\)=>\\{(?:if\\([^;{}]{1,200}\\)return\\{status:"paused",reason:(?:"[\\w-]+"|${id}\\.${id})\\};){0,2}let (?<options>${id})=\\k<message>\\.submissionOptions,${id}=\\k<message>\\.context\\.workPermissions,${id}=null!=${id},`,
        `(?<host>${id})=\\k<options>\\?\\.executionHostId\\?\\?\\k<manager>\\.getHostId\\(\\);`,
        `[^]{0,2400}?${start}if\\(null==\\k<options>\\)return \\k<readDefault>\\((?:${inherit})\\);`,
        `if\\(null==\\k<options>\\.serviceTier\\)return null;let\\{account:(?<account>${id})\\}=await \\k<manager>\\.getAccount\\(\\{priority:"critical"\\}\\);`,
        `return (?<gate>\\k<account>\\?\\.type==="chatgpt"(?:\\|\\|\\k<account>\\?\\.type===${literal})*)\\?\\k<options>\\.serviceTier:null${end}\\k<options>\\?\\.usePermissionSelection\\?\\?\\k<settings>\\.readPermissionRefreshEnabled\\(\\)\\]\\)`,
      ].join("")),
      distinct: ["manager", "host", "runtime", "account"],
      replacement: g => `(${g.gate}||${g.host}==="local"&&${allow(`${g.manager}.getHostId()`, `${g.account}?.type`)}&&typeof ${g.runtime}.isUsingCopilotInference==="function"&&!(await ${g.runtime}.isUsingCopilotInference()))`,
    },
    {
      kind: "model-speed-restore",
      optional: true,
      // 26.1212+/26.1215 切换模型时按 composer-speed-by-model-v1 恢复每模型速度档位，
      // 会直接调用 ui-access 导出的纯 authMethod 白名单辅助函数；仅在本机 hostId 且开关开启时放行。
      pattern: [
        `"composer-speed-by-model-v1"[^]{0,1600}?`,
        `if\\(null==${id}\\|\\|(?<gate>!${call}\\((?<auth>${id})\\.authMethod\\))\\)return\\{tier:null,owner:${id}\\};`,
        `let ${id}=\\{hostId:(?<host>${id}),authMethod:\\k<auth>\\.authMethod\\}`,
      ].join(""),
      distinct: ["host", "auth"],
      replacement: g => `(${g.gate}&&!(${allow(g.host, `${g.auth}.authMethod`)}))`,
    },
  ];

  function isRuntime(source) {
    return typeof source === "string" && source.includes("as __webpack_require__")
      && source.includes(".__rspack_esm_ids") && source.includes(".__webpack_modules__");
  }

  function relevant(source) {
    return source.includes("readServiceTier") || source.includes("serviceTierAccess:") && source.includes("authMethod")
      || source.includes("query.setData") && source.includes("personalAccessToken")
      || source.includes("composer-speed-by-model-v1");
  }

  function planPickerFactory(factories) {
    const candidates = factories.filter(({ source }) => source.includes("onSelectDefault:") && source.includes("?.modelHostId??"));
    if (candidates.length !== 1) return null;
    const { key, source } = candidates[0];
    const host = [...source.matchAll(/\b(?<host>[\w$]+)=[\w$]+\?\.modelHostId\?\?(?<conversationHost>[\w$]+)/g)];
    const query = [...source.matchAll(/\{data:(?<data>[\w$]+),status:[\w$]+,isEnabled:[\w$]+,isFetching:[\w$]+,refetch:[\w$]+\}=.{0,80}?,[\w$]+=/g)];
    const slider = [...source.matchAll(/(?<row>[\w$]+)=(?<models>[\w$]+)\?\.find\([\w$]+\),(?<options>[\w$]+)=(?<call>\(0,[\w$]+\.[\w$]+\)\((?<eligible>[\w$]+),\{sliderModelsConfig:[^{}]+,stripGptPrefix:[^{}]+\}\))/g)];
    if (host.length !== 1 || query.length !== 1 || slider.length !== 1 || /\bimport\s*[.(]/.test(source)) return null;
    const { row, models, options, call, eligible } = slider[0].groups;
    const team = query[0].groups.data;
    if (!source.includes(team + "?.isTeamCatalog") || !source.includes("0===" + options + ".length?void 0:()=>{let ") || !source.includes(row + ".defaultReasoningEffort}")) return null;
    const target = "__codexPlusResetSlug";
    const { host: modelHost, conversationHost } = host[0].groups;
    const readSlug = `(window.__codexPlusGatewayPickerDefault ? window.__codexPlusGatewayPickerDefault(${conversationHost},${modelHost},${team}?.isTeamCatalog) : (${conversationHost}==="local"&&${modelHost}==="local"&&!${team}?.isTeamCatalog?"":undefined))`;
    const originalRow = slider[0][0].slice(row.length + 1, slider[0][0].indexOf("," + options + "="));
    const replacement = `${target}=${readSlug},${row}=${target}===undefined?${originalRow}:${eligible}?.find(model=>model.model===${target}),`
      + `${options}=window.__codexPlusNativeFastRspack.pickerOptions(${target},${row},${call})`;
    return { key, source: source.replace(slider[0][0], () => replacement) };
  }

  function pickerOptions(slug, row, options) {
    if (slug === undefined) return options;
    if (!row) return [];
    const effort = row.defaultReasoningEffort;
    if (!row.supportedReasoningEfforts.some(item => item.reasoningEffort === effort)) return [];
    const id = row.model + ":" + effort;
    if (options.some(option => option.id === id)) return options;
    return [...options, { id, model: row.model, modelLabel: row.displayName, reasoningEffort: effort, powerSettingIndex: options.length }];
  }

  async function readFactories(url, attempts = 50, features = { fast: true }) {
    // 只读取当前文档已经执行的入口的模块表，不执行工厂，也不扫描所有懒加载分块。
    const namespace = await import(url);
    const modules = namespace.__webpack_require__?.m;
    if (!modules || typeof modules !== "object") throw new Error("rspack-modules-unavailable");
    for (let attempt = 0; ; attempt++) {
      const factories = Object.entries(modules).flatMap(([key, factory]) => {
        if (typeof factory !== "function") return [];
        const original = factory.__codexPlusNativeFastOriginal ?? factory;
        if (typeof original !== "function") return [];
        const source = Function.prototype.toString.call(original);
        return (features.fast && relevant(source) || features.picker && source.includes("onSelectDefault:") && source.includes("?.modelHostId??")) ? [{ key, source }] : [];
      });
      // 冷启动时入口已经执行，界面分块仍可能在加载；短暂等待，不执行工厂或触发额外请求。
      // 仅在单独准备 picker（未开启 Fast）时才立即放弃缺失的 picker，避免截断 Fast 的冷启动等待。
      if (features.picker && !features.fast && !planPickerFactory(factories)) return factories;
      const planned = features.fast ? planFactories(factories.filter(factory => relevant(factory.source))) : null;
      if (attempt + 1 >= attempts
        || !planned || planned.ok || !["incomplete-gates", "invalid-factories"].includes(planned.diagnostics.reason)) return factories;
      await new Promise(resolve => setTimeout(resolve, 100));
    }
  }

  function planFactories(factories) {
    const diagnostics = { reason: "ready", matches: {} };
    const failed = reason => ({ ok: false, factories: [], diagnostics: { ...diagnostics, reason } });
    if (!Array.isArray(factories) || !factories.length || factories.length > 64) return failed("invalid-factories");
    const keys = new Set();
    let bytes = 0;
    for (const factory of factories) {
      const { key, source } = factory ?? {};
      if (typeof key !== "string" || !new RegExp(`^${id}$`).test(key) || keys.has(key)
        || typeof source !== "string"
        || !(source.startsWith(`${key}(`) || source.startsWith("function("))
        || !new RegExp(`^${id}\\(${id}(?:,${id}){1,2}\\)\\{`).test(source)) return failed("invalid-factories");
      keys.add(key);
      bytes += source.length;
      if (bytes > 24 * 1024 * 1024) return failed("factories-too-large");
    }
    const replacements = new Map();
    for (const gate of gates) {
      const matches = factories.flatMap(factory => (gate.patterns ?? [gate.pattern]).flatMap(pattern =>
        [...factory.source.matchAll(new RegExp(pattern, "g"))].map(match => ({ factory, match }))));
      if (!gate.optional || matches.length > 0) diagnostics.matches[gate.kind] = matches.length;
      if (matches.length !== 1) continue;
      const { factory, match } = matches[0];
      const g = match.groups;
      const distinctNames = typeof gate.distinct === "function" ? gate.distinct(g) : gate.distinct;
      const bindings = distinctNames.map(name => g[name]);
      if (new Set(bindings).size !== bindings.length) return failed("shadowed-bindings");
      const offset = match[0].indexOf(g.gate);
      if (offset < 0 || offset !== match[0].lastIndexOf(g.gate)) return failed("unsupported-shape");
      const edits = replacements.get(factory.key) ?? [];
      edits.push({ start: match.index + offset, end: match.index + offset + g.gate.length, text: gate.replacement(g) });
      replacements.set(factory.key, edits);
    }
    if (Object.values(diagnostics.matches).some(n => n > 1)) return failed("ambiguous-gates");
    if (gates.some(gate => !gate.optional && diagnostics.matches[gate.kind] !== 1)) return failed("incomplete-gates");
    const patched = [];
    for (const factory of factories) {
      const edits = replacements.get(factory.key);
      if (!edits) continue;
      if (/\bimport\s*[.(]/.test(factory.source)) return failed("unsupported-factory-import");
      edits.sort((a, b) => b.start - a.start);
      let source = factory.source;
      for (let i = 0; i < edits.length; i++) {
        const edit = edits[i];
        if (i && edit.end > edits[i - 1].start) return failed("overlapping-gates");
        source = source.slice(0, edit.start) + edit.text + source.slice(edit.end);
      }
      patched.push({ key: factory.key, source });
    }
    return { ok: true, factories: patched, diagnostics };
  }

  function registrationChunk(source, url) {
    if (!isRuntime(source)) return null;
    const register = new RegExp(`(?<chunk>${id})\\.__rspack_esm_ids,(?<modules>${id})=\\k<chunk>\\.__webpack_modules__,${id}=\\k<chunk>\\.__rspack_esm_runtime,${id}=0;for\\((?<key>${id}) in \\k<modules>\\)(?<require>${id})\\.o\\(\\k<modules>,\\k<key>\\)&&\\((?<assignment>\\k<require>\\.m\\[\\k<key>\\]=\\k<modules>\\[\\k<key>\\])\\)`, "g");
    // 26.1103 在注册工厂、执行 runtime 后才读取 chunk ids，保留旧顺序的兼容性。
    const reordered = new RegExp(`(?<chunk>${id})=>\\{var (?<key>${id}),(?<modules>${id})=\\k<chunk>\\.__webpack_modules__,(?<runtime>${id})=\\k<chunk>\\.__rspack_esm_runtime;for\\(\\k<key> in \\k<modules>\\)(?<require>${id})\\.o\\(\\k<modules>,\\k<key>\\)&&\\(\\k<require>\\.m\\[\\k<key>\\]=\\k<modules>\\[\\k<key>\\]\\);\\k<runtime>&&\\k<runtime>\\(\\k<require>\\);for\\(var ${id}=\\k<chunk>\\.__rspack_esm_ids,${id}=0;`, "g");
    const registrations = [...source.matchAll(register), ...source.matchAll(reordered)];
    if (registrations.length !== 1) return null;
    const { groups: g } = registrations[0];
    const requireName = g.require.replace(/\$/g, "\\$");
    const dependency = new RegExp(`import\\*as (?<binding>${id}) from"(?<path>\\./\\d+\\.[a-f\\d]+\\.js)";${requireName}\\.C\\(\\k<binding>\\);`).exec(source);
    return dependency ? new URL(dependency.groups.path, url).href : null;
  }

  function prepare(source, url, factories, rewriteModuleBase, entryModuleSource, features = { fast: true }) {
    const failed = reason => ({ ok: false, modules: [], diagnostics: { reason, rewriters: { fast: reason } } });
    if (typeof source !== "string" || source.length > 24 * 1024 * 1024
      || !/(?:export const __rspack_esm_id=\d+;)?export const __rspack_esm_ids=\[\d+\];export const __webpack_modules__=\{/.test(source)
      || source.includes("__rspack_esm_runtime") || source.includes("__codexPlusFastFactories")) return failed("unsupported-rspack-chunk");
    const fast = features.fast ? planFactories(features.picker ? factories.filter(factory => relevant(factory.source)) : factories) : null;
    const picker = features.picker ? planPickerFactory(factories) : null;
    const rewriters = {};
    if (fast) rewriters.fast = fast.ok ? "patched" : fast.diagnostics.reason;
    if (features.picker) rewriters.gatewayPicker = picker ? "patched" : "unsupported-picker";
    const patched = [...(fast?.ok ? fast.factories : []), ...(picker ? [picker] : [])];
    if (!patched.length) return { ok: false, modules: [], diagnostics: { reason: fast?.diagnostics.reason ?? "unsupported-picker", rewriters, matches: fast?.diagnostics.matches } };
    // script[src] 不走 import map；入口的静态依赖会走。依赖的原生 runtime 回调在入口启动前
    // 安装模块表代理，所有后续分块（包括重复工厂）仍由原生注册器处理，不改加载器或模块缓存。
    // 分块求值时先写下自己的地址：页面超时守护据此区分「没拦截到」和「回填了但补丁没执行」。
    const hook = `\nwindow.__codexPlusNativeFastResponseLoaded=${JSON.stringify(url)};\nexport const __rspack_esm_runtime = (__codexPlusRequire) => {
      const __codexPlusFastFactories={${patched.map(f => f.source.startsWith("function(")
        ? `[${JSON.stringify(f.key)}]:${f.source}` : f.source).join(",")}};
      __codexPlusRequire.m=new Proxy(__codexPlusRequire.m,{
        set(target,key,value,receiver){
          const replacement=Object.prototype.hasOwnProperty.call(__codexPlusFastFactories,key)?__codexPlusFastFactories[key]:null;
          if(replacement){replacement.__codexPlusNativeFastOriginal=value;value=replacement;}
          return Reflect.set(target,key,value,receiver);
        }
      });
      for(const key of Object.keys(__codexPlusFastFactories)){
        if(Object.prototype.hasOwnProperty.call(__codexPlusRequire.m,key)) __codexPlusRequire.m[key]=__codexPlusRequire.m[key];
      }
      ${entryModuleSource("", url)}
    };\n`;
    try {
      const rewritten = rewriteModuleBase(source, url);
      return {
        ok: true,
        modules: [{ url, patchedSource: rewritten.source + hook }],
        diagnostics: { reason: "modules-prepared", format: "rspack", rewriters, matches: fast?.diagnostics.matches, factories: patched.map(f => f.key) },
      };
    } catch (error) {
      return failed(error instanceof Error ? error.message : "unsupported-rspack-syntax");
    }
  }

  const api = { isRuntime, readFactories, planFactories, planPickerFactory, pickerOptions, registrationChunk, prepare };
  if (typeof module === "object" && module.exports) module.exports = api;
  if (typeof window === "object") window.__codexPlusNativeFastRspack = api;
})();
