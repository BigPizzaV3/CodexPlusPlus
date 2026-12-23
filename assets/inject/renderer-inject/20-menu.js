  function renderCodexPlusMenu() {
    const settings = codexPlusSettings({ ignoreBuiltins: true });
    document.querySelectorAll(".codex-plus-toggle[data-codex-plus-setting]").forEach((button) => {
      const key = button.getAttribute("data-codex-plus-setting");
      const waitsForBackend = codexPlusBackendMappedSettings.has(key) && !codexPlusBackendSettingsLoaded;
      button.dataset.enabled = String(!!settings[key]);
      button.setAttribute("aria-checked", button.dataset.enabled);
      button.dataset.pending = String(waitsForBackend);
      button.disabled = waitsForBackend || button.dataset.relayUnneeded === "true";
    });
    refreshConversationViewControls();
    if (typeof syncCodexAmbientSuggestionsToggles === "function") syncCodexAmbientSuggestionsToggles();
  }

  let codexPlusBackendSettings = { providerSyncEnabled: false, enhancementsEnabled: true, codexAppVersion: "" };
  let codexPlusBackendSettingsSeq = 0;
  const codexPluginLegacyEntryUnlockBeforeVersion = "26.601.2237";
  const codexPluginBridgeRequestUnlockFromVersion = "26.616.0";
  const codexPluginBroadCatalogKindsFromVersion = "26.803.0";

  function parseCodexVersionParts(version) {
    const raw = String(version || "").trim();
    if (!raw) return null;
    const match = raw.match(/\d+(?:\.\d+)*/);
    if (!match) return null;
    const parts = match[0].split(".").map((part) => Number(part));
    if (!parts.length || parts.some((part) => !Number.isInteger(part) || part < 0)) return null;
    return parts;
  }

  function compareCodexVersions(left, right) {
    const leftParts = parseCodexVersionParts(left);
    const rightParts = parseCodexVersionParts(right);
    if (!leftParts || !rightParts) return null;
    const length = Math.max(leftParts.length, rightParts.length);
    for (let index = 0; index < length; index += 1) {
      const leftPart = leftParts[index] || 0;
      const rightPart = rightParts[index] || 0;
      if (leftPart !== rightPart) return leftPart < rightPart ? -1 : 1;
    }
    return 0;
  }

  function codexPluginUnlockStrategy() {
    const version = String(codexPlusBackendSettings.codexAppVersion || "").trim();
    const comparison = compareCodexVersions(version, codexPluginLegacyEntryUnlockBeforeVersion);
    if (comparison == null) return "unknown";
    return comparison < 0 ? "legacy" : "modern";
  }

  function logCodexPluginUnlockStrategy(strategy) {
    const codexAppVersion = String(codexPlusBackendSettings.codexAppVersion || "").trim();
    const signature = `${strategy}:${codexAppVersion || "unknown"}`;
    if (window.__codexPluginUnlockStrategyLogged === signature) return;
    window.__codexPluginUnlockStrategyLogged = signature;
    sendCodexPlusDiagnostic("plugin_unlock_strategy_selected", {
      strategy,
      codexAppVersion,
      cutoff: codexPluginLegacyEntryUnlockBeforeVersion,
    });
  }

  function codexPluginMarketplaceRequestPatchStrategy() {
    const pluginStrategy = codexPluginUnlockStrategy();
    if (pluginStrategy === "legacy") return "none";
    const version = String(codexPlusBackendSettings.codexAppVersion || "").trim();
    const comparison = compareCodexVersions(version, codexPluginBridgeRequestUnlockFromVersion);
    if (comparison == null) return "unknown";
    return comparison >= 0 ? "bridge" : "client";
  }

  function codexPluginUsesBroadCatalogKinds() {
    const version = String(codexPlusBackendSettings.codexAppVersion || "").trim();
    const comparison = compareCodexVersions(version, codexPluginBroadCatalogKindsFromVersion);
    return comparison != null && comparison >= 0;
  }

  let codexPlusBackendSettingsLoaded = false;
  const codexServiceTierModulePromises = new Map();
  // namePart -> { at, attempts, error }，见 loadCodexAppModule 里的说明。
  // 挂在 window 上跨重注入保留：否则每次重注入都会清空失败记录，重新全量 fetch asset
  // （issue #2330 / #2169：桥接看门狗重注入后 asset rescan 被重新跑满）。
  const codexAppModuleFailures = window.__codexPlusAppModuleFailures || (window.__codexPlusAppModuleFailures = new Map());
  // namePart -> { at, url }：codexAppAssetUrlFromScriptText 的查找结果，未命中也缓存，
  // 同样跨重注入保留（有调用方会绕过 asset loader 直接调它）。
  const codexAppAssetUrlLookups = window.__codexPlusAssetUrlLookups || (window.__codexPlusAssetUrlLookups = new Map());
  const codexAppModuleRetryCooldownMs = 30000;
  const codexAppModuleMaxAttempts = 8;
  const codexServiceTierSupportedFastModels = new Set(["gpt-5.4", "gpt-5.5"]);
  // 这里只放确认支持 priority service tier 的官方模型——这个集合同时用于生成
  // 「Fast 仅支持 …」的提示文案，塞进没验证过的模型等于对用户做出错误承诺。
  // 第三方模型（deepseek 等）走下面 codexServiceTierFastSupportedForModel 里的
  // 模型元数据判定：上游自己声明了 priority 才认。
  [
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-6.1-sol",
    "gpt-6.1-terra",
    "gpt-6.2-astra",
    "gpt-6.2-sol",
    "gpt-6.3-astra",
  ].forEach((model) => codexServiceTierSupportedFastModels.add(model));

  function uniqueCodexAppAssetUrls(urls) {
    return Array.from(new Set((urls || []).filter((url) => typeof url === "string" && url.includes("/assets/") && url.split("?")[0].endsWith(".js"))));
  }

  function codexAppAssetCandidateUrls() {
    return uniqueCodexAppAssetUrls([
      // Fast 的 import map 让实际加载记录指向 Blob；定位原生类仍需要原资产 URL。
      window.__codexPlusNativeFastCompiled === "v1" ? window.__codexPlusNativeFastModuleDiagnostics?.url : null,
      ...Array.from(document.scripts || []).map((script) => script.src),
      ...Array.from(document.querySelectorAll("link[href]") || []).map((link) => link.href),
      ...performance.getEntriesByType("resource").map((entry) => entry.name),
    ]);
  }

  function codexAppAssetUrl(namePart) {
    if (!namePart) return "";
    return codexAppAssetCandidateUrls().find((url) => url.includes(namePart)) || "";
  }

  async function codexAppAssetUrlFromScriptText(namePart) {
    if (!namePart) return "";
    // 有调用方会绕过 asset loader 直接调这里，
    // 没有缓存时每次注入都要把全部 app asset fetch 一遍（issue #2330）。
    // 未命中同样缓存：冷却期内不重复扫描。
    const cached = codexAppAssetUrlLookups.get(namePart);
    if (cached && (cached.url || Date.now() - cached.at < codexAppModuleRetryCooldownMs)) {
      return cached.url;
    }
    const url = await scanCodexAppAssetUrlFromScriptText(namePart);
    codexAppAssetUrlLookups.set(namePart, { at: Date.now(), url });
    return url;
  }

  async function scanCodexAppAssetUrlFromScriptText(namePart) {
    const scripts = codexAppAssetCandidateUrls();
    const escaped = String(namePart).replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    const patterns = [
      new RegExp(`["'](\\./(?:assets/)?${escaped}[^"']+\\.js)["']`),
      new RegExp(`["'](\\.?/assets/${escaped}[^"']+\\.js)["']`),
      new RegExp(`["']([^"']*/assets/${escaped}[^"']+\\.js)["']`),
    ];
    for (const src of scripts) {
      try {
        const text = await fetch(src).then((response) => response.ok ? response.text() : "");
        if (!text) continue;
        for (const pattern of patterns) {
          const match = text.match(pattern);
          if (!match) continue;
          return new URL(match[1], src).href;
        }
      } catch {
      }
    }
    return "";
  }

  // Codex 26.1201 起前端从 Vite 换成 rspack：分块名变成纯数字（assets/<id>.<hash>.js、
  // assets/async/<id>.<hash>.js），每个分块只导出 __rspack_esm_ids / __webpack_modules__，
  // 不再有具名导出，上面按前缀找 asset 全部落空。入口里的运行时脚本导出 __webpack_require__，
  // 它的 c 是已初始化的模块缓存（id -> { id, exports }）。前缀找不到时改从这里取模块。
  // 只读已初始化的缓存，从不调用 __webpack_require__ 去运行还没跑过的模块工厂：
  // 那样会提前触发 Codex 自己的初始化副作用。
  let codexRspackRuntimeFound = null;
  async function codexRspackRuntime() {
    if (codexRspackRuntimeFound) return codexRspackRuntimeFound;
    for (const { src } of document.querySelectorAll('script[type="module"][src]')) {
      if (!/^app:\/\/-\/assets\/\d+\.[a-f\d]+\.js$/.test(src)) continue;
      try {
        const runtime = (await import(src)).__webpack_require__;
        if (runtime && typeof runtime.c === "object" && typeof runtime.m === "object") {
          codexRspackRuntimeFound = runtime;
          return runtime;
        }
      } catch {
      }
    }
    return null;
  }

  // 已初始化模块的 exports 列表。exports 上的导出是活绑定 getter，模块还在求值时读会落进暂时性死区，
  // 由读取方逐个 try。
  function codexRspackModuleExports(runtime) {
    const list = [];
    for (const record of Object.values(runtime?.c || {})) {
      const exports = record?.exports;
      if (exports && (typeof exports === "object" || typeof exports === "function")) list.push(exports);
    }
    return list;
  }

  // 已初始化、且工厂源码满足 test 的模块：[{ id, exports, source }]。源码只做识别，不执行。
  function codexRspackModulesWithSource(runtime, test) {
    const found = [];
    for (const [id, record] of Object.entries(runtime?.c || {})) {
      const factory = runtime.m?.[id];
      if (typeof factory !== "function" || !record?.exports) continue;
      let source = "";
      try {
        source = Function.prototype.toString.call(factory);
      } catch {
        continue;
      }
      if (test(source)) found.push({ id, exports: record.exports, source });
    }
    return found;
  }

  // RPC stub（如 appHost）这类代理对任何属性都返回值，会冒充调用方要找的每一种能力；
  // 有的连 Function.prototype.toString 都会抛错。用一个不存在的属性名试一下，有值就是代理，不放进模块袋。
  function codexRspackLooksLikeRpcStub(value) {
    try {
      return value.__codexPlusRpcStubProbe__ !== undefined;
    } catch {
      return true;
    }
  }

  // 「模块袋」：把全部已初始化模块的导出摊平成一个对象，代替旧版的 app-shared-* / app-initial-* 等大分块。
  // 调用方本来就按形状 / 源码特征识别（导出名每次构建都会重排），所以只需要 Object.values 能遍历到同样的值。
  // 同一个值被多个模块重新导出时只保留一份：有调用方要求候选唯一。
  // 异步分块加载后缓存里的模块会变多，所以按模块数判断要不要重建。读到暂时性死区的导出（模块还在求值，
  // 或求值失败后永远停在死区）时最多每 5 秒重建一次，不让每轮扫描都重新摊平几万个导出。
  const codexRspackModuleBagCache = new WeakMap();
  const codexRspackIncompleteBagTtlMs = 5000;
  function codexRspackModuleBag(runtime) {
    const size = Object.keys(runtime.c).length;
    const cached = codexRspackModuleBagCache.get(runtime);
    if (cached && cached.size === size
        && (cached.complete || Date.now() - cached.at < codexRspackIncompleteBagTtlMs)) return cached.bag;
    const bag = Object.create(null);
    const seen = new Set();
    let complete = true;
    for (const [id, record] of Object.entries(runtime.c)) {
      const exports = record?.exports;
      if (!exports || (typeof exports !== "object" && typeof exports !== "function")) continue;
      let keys = [];
      try {
        keys = Object.keys(exports);
      } catch {
        continue;
      }
      for (const key of keys) {
        let value;
        try {
          value = exports[key];
        } catch {
          complete = false;
          continue;
        }
        if (!value || (typeof value !== "object" && typeof value !== "function") || seen.has(value)) continue;
        seen.add(value);
        if (codexRspackLooksLikeRpcStub(value)) continue;
        bag[`${id}:${key}`] = value;
      }
    }
    codexRspackModuleBagCache.set(runtime, { size, complete, at: Date.now(), bag });
    return bag;
  }

  // issue #1960：失败必须被记住。之前失败只是把 promise 从 map 里删掉，
  // 于是任何调用方下一次重试都会重新走 codexAppAssetUrlFromScriptText()，
  // 把全部 app asset（实测 121 个）重新 fetch 一遍再跑三条正则。
  // 这个 loader 有四个调用方，其中 installCodexServiceTierDispatcherPatch()
  // 挂在 scanLightweight() 里、每轮 scan 都试三个前缀，Codex 侧改名后就成了永不停止的重扫：
  // 实测空闲时 301 次请求/秒，主线程 TaskOtherDuration 占满一半 CPU，JS 堆每秒涨约 1MB，
  // Sentry 又给每个请求记一条 breadcrumb 并回同步一次 scope，把量再翻一倍推给 browser 进程。
  // 记住失败 + 冷却重试，让下游即便还在轮询也只会周期性地试一次。
  // 「这个 asset 找不到」是可预期的、会随 Codex 版本变化的情形，
  // 不是异常。用结构化标记而不是靠 message 字符串比对来区分：字符串比对让
  // loadOptionalCodexAppModule 的「可选」语义只对精确复刻了那段 message 的调用方生效，
  // 任何一个自己抛错或包了一层的调用方都会漏判，把可选依赖的缺失当成硬失败中断整条流程
  // （issue #1316 的「未找到 Codex App asset: vscode-api-」就是这么冒到用户面前的）。
  function codexAppAssetMissingError(namePart) {
    const error = new Error(`未找到 Codex App asset: ${namePart}`);
    error.code = "CODEX_PLUS_ASSET_MISSING";
    error.assetNamePart = namePart;
    return error;
  }

  function isCodexAppAssetMissingError(error) {
    return !!error && (error.code === "CODEX_PLUS_ASSET_MISSING" || error.name === "CodexPlusAssetMissingError");
  }

  async function loadCodexAppModule(namePart) {
    // 旧版按前缀能直接找到 asset 时照旧；新版 rspack 上前缀全部落空，改用模块袋。
    // 模块袋不进下面的 promise 缓存（异步分块加载后要能看到新模块），也不记失败。
    if (!codexServiceTierModulePromises.has(namePart) && !codexAppAssetUrl(namePart)) {
      const runtime = await codexRspackRuntime();
      if (runtime) return codexRspackModuleBag(runtime);
    }
    if (!codexServiceTierModulePromises.has(namePart)) {
      const failure = codexAppModuleFailures.get(namePart);
      if (failure
          && (failure.attempts >= codexAppModuleMaxAttempts
            || Date.now() - failure.at < codexAppModuleRetryCooldownMs)) {
        throw failure.error;
      }
      const promise = Promise.resolve().then(async () => {
        const url = codexAppAssetUrl(namePart) || await codexAppAssetUrlFromScriptText(namePart);
        if (!url) throw codexAppAssetMissingError(namePart);
        return await import(url);
      }).then((module) => {
        // Codex 更新后 asset 可能又出现，成功时把失败记录清掉，冷却计数重新开始。
        codexAppModuleFailures.delete(namePart);
        return module;
      }).catch((error) => {
        codexServiceTierModulePromises.delete(namePart);
        codexAppModuleFailures.set(namePart, {
          at: Date.now(),
          attempts: (codexAppModuleFailures.get(namePart)?.attempts || 0) + 1,
          error,
        });
        throw error;
      });
      codexServiceTierModulePromises.set(namePart, promise);
    }
    return await codexServiceTierModulePromises.get(namePart);
  }

  async function loadOptionalCodexAppModule(namePart) {
    try {
      return await loadCodexAppModule(namePart);
    } catch (error) {
      // 结构化标记优先；保留字符串兜底以便老缓存里的 Error 也能被认出来。
      if (isCodexAppAssetMissingError(error)) return null;
      if (String(error?.message || error).includes(`未找到 Codex App asset: ${namePart}`)) return null;
      throw error;
    }
  }

  function appServerFallbackAssetUrls() {
    const urls = codexAppAssetCandidateUrls();
    const preferred = urls.filter((url) => {
      const name = (url.split("/").pop() || "").toLowerCase();
      return /use-host-config|app-server-manager-signals|app-initial|app-main|page-|chatg|signals|server-manager/.test(name);
    });
    // Prefer known request-client modules, then the larger application bundles.
    preferred.sort((left, right) => {
      const score = (url) => {
        const name = (url.split("/").pop() || "").toLowerCase();
        if (name.includes("use-host-config")) return 0;
        if (name.includes("app-server-manager-signals")) return 1;
        if (name.includes("app-initial") && name.includes("app-main")) return 3;
        if (name.includes("app-main")) return 4;
        return 5;
      };
      return score(left) - score(right) || right.length - left.length;
    });
    return preferred.slice(0, 16);
  }

  function collectAppServerRequestCandidatesFromModule(module) {
    const candidates = [];
    const seen = new Set();
    const push = (value) => {
      if (!value || typeof value !== "object" || seen.has(value)) return;
      seen.add(value);
      candidates.push(value);
    };
    for (const value of Object.values(module || {})) {
      push(value);
      if (!value || typeof value !== "object") continue;
      if (typeof value.get === "function") {
        try { push(value.get()); } catch {}
        try { push(value.get("local")); } catch {}
      }
      try {
        for (const nested of Object.values(value).slice(0, 100)) push(nested);
      } catch {}
    }
    return candidates;
  }

  async function loadAppServerRequestModules() {
    const modules = [];
    const sources = [];
    const seenModules = new Set();
    const seenUrls = new Set();
    const pushModule = (module, source) => {
      if (!module || typeof module !== "object" || seenModules.has(module)) return;
      seenModules.add(module);
      modules.push(module);
      sources.push(source);
    };
    for (const assetPrefix of ["use-host-config-", "app-server-manager-signals-"]) {
      try {
        const module = await loadOptionalCodexAppModule(assetPrefix);
        if (module) pushModule(module, assetPrefix);
      } catch {
      }
    }
    for (const url of appServerFallbackAssetUrls()) {
      if (seenUrls.has(url)) continue;
      seenUrls.add(url);
      try {
        pushModule(await import(url), url);
      } catch {
      }
    }
    return { modules, sources };
  }

  async function loadAppServerRequestCandidates() {
    // rspack 版（26.1201+）的 AppServerRequestClient 类和实例都不导出，模块袋里找不到；
    // 这里也不能拿整袋导出去试（下面会对每个带 get 的对象调用 get()）。
    // 新版的请求补丁全靠启动器断点捕获类后挂在原型上（installCodexAppServerClientPrototypePatch）。
    if (await codexRspackRuntime()) return { modules: [], candidates: [], sources: [], discovery: "rspack" };
    const { modules, sources } = await loadAppServerRequestModules();
    const candidates = [];
    const seen = new Set();
    for (const module of modules) {
      for (const candidate of collectAppServerRequestCandidatesFromModule(module)) {
        if (seen.has(candidate)) continue;
        seen.add(candidate);
        candidates.push(candidate);
      }
    }
    const usedFallback = sources.some((source) => !source.endsWith("-"));
    return { modules, candidates, sources, discovery: usedFallback ? "fallback" : "named-assets" };
  }

  function codexSettingStorageFromModule(module, assetPrefix = "") {
    const values = module && typeof module === "object" ? Object.values(module) : [];
    const functionSource = (candidate) => {
      if (typeof candidate !== "function") return "";
      try {
        return String(candidate);
      } catch (_) {
        return "";
      }
    };
    const getSettingByCapability = () => values.find((candidate) => {
      const source = functionSource(candidate);
      return source.includes("get-setting") && source.includes("params") && source.includes("key");
    });
    const setSettingByCapability = () => values.find((candidate) => {
      const source = functionSource(candidate);
      return source.includes("set-setting") && source.includes("params") && source.includes("key");
    });
    let getSetting = null;
    let setSetting = null;
    if (assetPrefix.startsWith("setting-storage-")) {
      getSetting = typeof module?.n === "function" ? module.n : getSettingByCapability();
      setSetting = typeof module?.s === "function" ? module.s : setSettingByCapability();
    } else if (assetPrefix.startsWith("app-initial-")) {
      getSetting = typeof module?.jut === "function" ? module.jut : getSettingByCapability();
      setSetting = typeof module?.Put === "function" ? module.Put : setSettingByCapability();
    } else {
      getSetting = getSettingByCapability();
      setSetting = setSettingByCapability();
    }
    return typeof getSetting === "function" && typeof setSetting === "function"
      ? { n: getSetting, s: setSetting, assetPrefix }
      : null;
  }

  async function codexSettingStorageModule() {
    const errors = [];
    for (const assetPrefix of ["setting-storage-", "app-initial-"]) {
      try {
        const module = await loadCodexAppModule(assetPrefix);
        const settingStorage = codexSettingStorageFromModule(module, assetPrefix);
        if (settingStorage) return settingStorage;
        errors.push(`${assetPrefix}: setting exports unavailable`);
      } catch (error) {
        errors.push(`${assetPrefix}: ${error?.message || String(error)}`);
      }
    }
    throw new Error(`Codex setting-storage 接口不可用 (${errors.join("; ")})`);
  }

  // issue #686：Codex 设置页「主页建议」（旧名 Context-aware suggestions）只对 ChatGPT 订阅 /
  // API Key 登录显示，中转模式下整行隐藏，用户关不掉，后台仍按这个设置持续生成建议、耗 token。
  // 设置键是 `ambient-suggestions-enabled`（默认开启）：Codex 自己的开关、首页取建议、主进程的
  // 后台刷新都按它门控。26.10 起 Codex 设置改由宿主服务读写：app-shared-* 导出一个活绑定，
  // 指向 { settings, applicationState, ... } 宿主服务对象，Codex 的开关就是
  // settings.write(key, value)，读取是 settings.readAll().values。导出名每次构建都会重排，
  // 只能按形状找。找不到宿主服务（旧版）时退回 get-setting / set-setting 状态 API。
  const codexAmbientSuggestionsSettingKey = "ambient-suggestions-enabled";
  let codexAmbientSuggestionsState = { status: "idle", enabled: true, message: "" };
  let codexAmbientSuggestionsLoadPromise = null;

  function codexHostServicesFromModule(module) {
    const values = module && typeof module === "object" ? Object.values(module) : [];
    for (const candidate of values) {
      // 宿主服务对象本身是普通对象，成员才是 RPC stub（函数形态的 Proxy）：
      // 只认 own key，不去探 stub 上的任意属性（stub 对任何属性都会返回一个可调用对象）。
      if (!candidate || typeof candidate !== "object") continue;
      try {
        const own = (key) => Object.prototype.hasOwnProperty.call(candidate, key);
        if (!own("settings") || !own("applicationState")) continue;
        const settings = candidate.settings;
        if (settings && typeof settings.write === "function" && typeof settings.readAll === "function") return candidate;
      } catch {
        // 26.908 起的 RPC stub 被检查时也可能抛错，跳过即可。
      }
    }
    return null;
  }

  async function codexHostServices() {
    const errors = [];
    for (const assetPrefix of ["app-shared-", "app-initial-"]) {
      try {
        const module = await loadCodexAppModule(assetPrefix);
        const host = codexHostServicesFromModule(module);
        if (host) return host;
        errors.push(`${assetPrefix}: host services unavailable`);
      } catch (error) {
        errors.push(`${assetPrefix}: ${error?.message || String(error)}`);
      }
    }
    // rspack 版（26.1201+）由上面的模块袋覆盖：宿主服务是 appServices 导出。
    throw new Error(`Codex 宿主服务不可用 (${errors.join("; ")})`);
  }

  async function readCodexAppSetting(key) {
    let hostError = null;
    try {
      const host = await codexHostServices();
      const all = await host.settings.readAll();
      return all?.values?.[key];
    } catch (error) {
      hostError = error;
    }
    try {
      const response = await codexStateCall("get-setting", { params: { key } });
      return response && Object.prototype.hasOwnProperty.call(response, "value") ? response.value : response;
    } catch (error) {
      throw hostError || error;
    }
  }

  async function writeCodexAppSetting(key, value) {
    let host = null;
    try {
      host = await codexHostServices();
    } catch {
      host = null;
    }
    if (host) {
      await host.settings.write(key, value);
      return;
    }
    await codexStateCall("set-setting", { params: { key, value } });
  }

  function codexAmbientSuggestionsDescription() {
    const state = codexAmbientSuggestionsState;
    if (state.status === "unavailable") {
      return `当前 Codex 版本读不到这项设置${state.message ? `：${state.message}` : ""}。`;
    }
    return "Codex 首页会根据项目文件和已连接应用生成「下一步做什么」的建议，会在后台持续调用模型、消耗 token。中转模式下 Codex 设置页隐藏了这个开关，可以在这里关闭。";
  }

  /** 增强面板里的一行：直接读写 Codex 自己的设置，不经过 Codex++ 后端。 */
  function renderCodexAmbientSuggestionsRow() {
    const state = codexAmbientSuggestionsState;
    const pending = state.status === "idle" || state.status === "loading" || state.status === "saving";
    const title = "上下文感知建议（Context-aware suggestions）";
    return `
                <div class="codex-plus-row" data-codex-plus-setting-row="codexAppAmbientSuggestions">
                  <div><div class="codex-plus-row-title">${escapeHtml(title)}</div><div class="codex-plus-row-description" data-codex-app-ambient-suggestions-description="true">${escapeHtml(codexAmbientSuggestionsDescription())}</div></div>
                  <button type="button" class="codex-plus-toggle" data-codex-app-ambient-suggestions="true" role="switch" aria-checked="${String(!!state.enabled)}" aria-label="${escapeHtml(title)}" data-enabled="${String(!!state.enabled)}" data-pending="${String(pending)}"${state.status === "unavailable" ? " disabled" : ""}><span></span></button>
                </div>`;
  }

  /** 只把缓存的状态同步到已渲染的开关上，不发请求；renderCodexPlusMenu 每次都会调。 */
  function syncCodexAmbientSuggestionsToggles() {
    const state = codexAmbientSuggestionsState;
    const pending = state.status === "idle" || state.status === "loading" || state.status === "saving";
    document.querySelectorAll("[data-codex-app-ambient-suggestions]").forEach((button) => {
      button.dataset.enabled = String(!!state.enabled);
      button.setAttribute("aria-checked", button.dataset.enabled);
      button.dataset.pending = String(pending);
      button.disabled = state.status === "unavailable";
    });
    const description = codexAmbientSuggestionsDescription();
    document.querySelectorAll("[data-codex-app-ambient-suggestions-description]").forEach((node) => {
      if (node.textContent !== description) node.textContent = description;
    });
  }

  /** 打开增强面板时读一次；读不到（宿主服务尚未就绪）时下次打开再试。 */
  function loadCodexAmbientSuggestionsSetting() {
    if (codexAmbientSuggestionsLoadPromise) return codexAmbientSuggestionsLoadPromise;
    if (codexAmbientSuggestionsState.status === "saving") return Promise.resolve();
    codexAmbientSuggestionsState = { ...codexAmbientSuggestionsState, status: "loading", message: "" };
    syncCodexAmbientSuggestionsToggles();
    codexAmbientSuggestionsLoadPromise = readCodexAppSetting(codexAmbientSuggestionsSettingKey)
      .then((value) => {
        // 未写过时 Codex 按默认值（开启）处理，只有明确的 false 才算关闭。
        codexAmbientSuggestionsState = { status: "ready", enabled: value !== false, message: "" };
      })
      .catch((error) => {
        codexAmbientSuggestionsState = { status: "unavailable", enabled: true, message: error?.message || String(error) };
        sendCodexPlusDiagnostic("ambient_suggestions_setting_unavailable", { errorMessage: codexAmbientSuggestionsState.message });
      })
      .finally(() => {
        codexAmbientSuggestionsLoadPromise = null;
        syncCodexAmbientSuggestionsToggles();
      });
    return codexAmbientSuggestionsLoadPromise;
  }

  async function setCodexAmbientSuggestionsEnabled(enabled) {
    const previous = codexAmbientSuggestionsState.enabled;
    codexAmbientSuggestionsState = { status: "saving", enabled: !!enabled, message: "" };
    syncCodexAmbientSuggestionsToggles();
    try {
      await writeCodexAppSetting(codexAmbientSuggestionsSettingKey, !!enabled);
      codexAmbientSuggestionsState = { status: "ready", enabled: !!enabled, message: "" };
      sendCodexPlusDiagnostic("ambient_suggestions_setting_saved", { enabled: !!enabled });
    } catch (error) {
      codexAmbientSuggestionsState = { status: "ready", enabled: previous, message: "" };
      showToast(`上下文感知建议保存失败：${error?.message || String(error)}`, { type: "error" });
    } finally {
      syncCodexAmbientSuggestionsToggles();
    }
  }

  function normalizeCodexServiceTierModelName(model) {
    return String(model || "").trim().toLowerCase();
  }

  function codexServiceTierModelFromValue(value, visited = new WeakSet(), depth = 0) {
    if (typeof value === "string") return value.trim();
    if (!value || typeof value !== "object" || visited.has(value) || depth > 3) return "";
    visited.add(value);
    for (const key of ["model", "modelId", "model_id", "selectedModel", "selected_model", "defaultModel", "default_model"]) {
      const model = codexServiceTierModelFromValue(value[key], visited, depth + 1);
      if (model) return model;
    }
    for (const key of ["params", "request", "payload", "body", "config", "options"]) {
      const model = codexServiceTierModelFromValue(value[key], visited, depth + 1);
      if (model) return model;
    }
    return "";
  }

  function codexServiceTierCurrentModelName() {
    return codexServiceTierModelFromValue(codexModelCatalog.model) || codexServiceTierModelFromValue(codexModelCatalog.default_model);
  }

  // threadId -> 模型名。挂在 window 上跨重注入保留（重注入不该丢掉已知的线程模型）。
  // 只在请求路径观测到模型时写入，用于让界面判定跟上线程当前模型（issue #1463）。
  const codexServiceTierThreadModels = window.__codexPlusServiceTierThreadModels
    || (window.__codexPlusServiceTierThreadModels = new Map());

  // 线程中途换模型后，全局 catalog 的 model 字段往往还没更新，直接拿它判 Fast 可用性
  // 会落后一拍。因此界面优先读「当前线程最近一次实际请求用的模型」，读不到才回落全局。
  function codexServiceTierUiModelName(threadId = "") {
    const key = typeof validThreadScrollSessionKey === "function"
      ? validThreadScrollSessionKey(threadId)
      : String(threadId || "");
    if (key) {
      const cached = codexServiceTierThreadModels.get(key);
      if (cached) return cached;
    }
    return codexServiceTierCurrentModelName();
  }

  function codexServiceTierRememberThreadModel(threadId, modelName) {
    const key = typeof validThreadScrollSessionKey === "function"
      ? validThreadScrollSessionKey(threadId)
      : String(threadId || "");
    const model = codexServiceTierModelFromValue(modelName);
    if (!key || !model) return;
    codexServiceTierThreadModels.set(key, model);
    // 简易上界，避免长会话里 Map 无限增长；Map 的插入序即写入序，删最旧的即可。
    while (codexServiceTierThreadModels.size > 64) {
      const oldest = codexServiceTierThreadModels.keys().next().value;
      if (oldest === undefined) break;
      codexServiceTierThreadModels.delete(oldest);
    }
  }

  function codexServiceTierModelForRequest(params, modelHint = "") {
    return codexServiceTierModelFromValue(params) || codexServiceTierModelFromValue(modelHint) || codexServiceTierCurrentModelName();
  }

  function codexServiceTierFastSupportedForModel(modelName) {
    const normalized = normalizeCodexServiceTierModelName(modelName);
    if (!normalized) return false;
    // 不按名字猜：模型叫 deepseek 不代表它的中转站支持 priority tier。
    // 只认上游模型元数据里明确声明的 priority / fast。
    try {
      const metadata = typeof codexPlusModelMetadata === "function" ? codexPlusModelMetadata(modelName) : null;
      if (typeof metadata?.prioritySupportOverride === "boolean") return metadata.prioritySupportOverride;
      const explicitSupport = typeof metadata?.codex_plus_fast_support === "string"
        ? metadata.codex_plus_fast_support.trim().toLowerCase()
        : "";
      if (explicitSupport === "supported") return true;
      if (explicitSupport === "unsupported") return false;
      const serviceTiers = Array.isArray(metadata?.serviceTiers)
        ? metadata.serviceTiers
        : Array.isArray(metadata?.service_tiers) ? metadata.service_tiers : null;
      const speedTiers = Array.isArray(metadata?.additionalSpeedTiers)
        ? metadata.additionalSpeedTiers
        : Array.isArray(metadata?.additional_speed_tiers) ? metadata.additional_speed_tiers : null;
      const isFastServiceTier = (tier) => {
        const id = String(typeof tier === "string" ? tier : tier?.id || "").trim().toLowerCase();
        const name = String(typeof tier === "object" && tier ? tier.name || "" : "").trim().toLowerCase();
        return id === "priority" || id === "fast" || name === "fast";
      };
      const isFastSpeedTier = (tier) => {
        const id = String(typeof tier === "string" ? tier : tier?.id || "").trim().toLowerCase();
        return id === "fast" || id === "priority";
      };
      if (serviceTiers && serviceTiers.some(isFastServiceTier)) return true;
      if (speedTiers && speedTiers.some(isFastSpeedTier)) return true;
    } catch {}
    // 未声明仍沿用已验证的内置模型（兼容带窗口后缀如 gpt-6.3-astra[1M]）；第三方模型不能因名字含 fast 就自动放行。
    const baseNormalized = normalized.replace(/\[[^\]]+\]$/, "").trim();
    return codexServiceTierSupportedFastModels.has(normalized)
      || (baseNormalized !== normalized && codexServiceTierSupportedFastModels.has(baseNormalized));
  }

  // UI 侧「Fast 是否可用」的唯一判据。这里必须复用 codexServiceTierFastSupportedForModel，
  // 不能再自己对照 codexServiceTierSupportedFastModels：那套只认内置名单，中转场景下
  // 模型名带前缀（或仅靠上游元数据声明 priority）时，界面会判「不支持/未读取」，而真正
  // 发请求的路径却按同一模型放了 service_tier=priority——两条判据不一致就会自相矛盾
  // （issue #772）。
  //
  // 默认模型名优先取最近一次在线程里观测到的模型（见 codexServiceTierRememberThreadModel），
  // 只有完全没观测过时才回落到全局 catalog——否则线程中途换模型后 UI 会落后一拍
  // （issue #1463）。
  function codexServiceTierFastAvailability(modelName = codexServiceTierUiModelName()) {
    const normalizedModel = normalizeCodexServiceTierModelName(modelName);
    return {
      modelName: modelName || "",
      supported: !!normalizedModel && codexServiceTierFastSupportedForModel(modelName),
    };
  }
