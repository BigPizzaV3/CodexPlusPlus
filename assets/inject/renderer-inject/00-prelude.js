(() => {
  // The launcher targets the Codex app page, but keep a renderer-side guard
  // so this bundle cannot create UI in embedded browser documents.
  const codexPlusIsNodeTestHarness = typeof process === "object" && !!process.versions?.node;
  if (!codexPlusIsNodeTestHarness && (window.top !== window || window.self !== window || !window.electronBridge || !/^app:\/\/\-\//i.test(window.location.href))) return;
  const codexPlusIsWindowsPlatform = /\bWindows\b/i.test(navigator.userAgent || "");
  const codexPlusIsMacPlatform = /\bMacintosh\b/i.test(navigator.userAgent || "");
  // 每个注入实例的代际。重新注入会带一整套新的闭包，但旧实例留在页面上的定时器、
  // 订阅循环还活着，且它们只认自己闭包里的标志位——每注入一次就多叠一套轮询
  // （实测三份叠起来把 /extensions/history 顶到 544 次/分钟）。所有常驻循环都拿它自检。
  const codexPlusRuntimeGeneration = (window.__codexPlusRuntimeGeneration || 0) + 1;
  window.__codexPlusRuntimeGeneration = codexPlusRuntimeGeneration;

  function codexPlusStatsigClients() {
    const root = window.__STATSIG__ || globalThis.__STATSIG__;
    if (!root || typeof root !== "object") return [];
    const clients = [root.firstInstance, typeof root.instance === "function" ? root.instance() : null];
    if (root.instances && typeof root.instances === "object") clients.push(...Object.values(root.instances));
    return clients.filter((client, index, array) => client && typeof client === "object" && array.indexOf(client) === index);
  }

  /**
   * User-triggered Statsig refresh. SDK versions expose different refresh
   * methods, so only invoke methods proven to exist on the live client and
   * report unsupported when none is available.
   */
  window.__codexPlusRefreshStatsigUiConfig = async () => {
    const clients = codexPlusStatsigClients();
    const methods = [];
    const errors = [];
    for (const client of clients) {
      try {
        if (typeof client.updateUserAsync === "function") {
          const user = typeof client.getUser === "function" ? client.getUser() : client.user;
          await client.updateUserAsync(user);
          methods.push("updateUserAsync");
        } else if (typeof client.initializeAsync === "function") {
          await client.initializeAsync();
          methods.push("initializeAsync");
        } else if (typeof client.fetchValues === "function") {
          await client.fetchValues();
          methods.push("fetchValues");
        }
      } catch (error) {
        errors.push(String(error?.message || error));
      }
    }
    const current = clients[0];
    let enableI18n = null;
    try {
      const layer = typeof current?.getLayer === "function" ? current.getLayer("72216192") : null;
      if (layer && typeof layer.get === "function") enableI18n = layer.get("enable_i18n", null);
      if (enableI18n === null && typeof current?.getDynamicConfig === "function") {
        enableI18n = current.getDynamicConfig("72216192", { disableExposureLog: true })?.get?.("enable_i18n", null) ?? null;
      }
    } catch (error) {
      errors.push(String(error?.message || error));
    }
    const result = {
      status: methods.length ? (errors.length ? "partial" : "ok") : "unsupported",
      methods: Array.from(new Set(methods)),
      clientCount: clients.length,
      enable_i18n: typeof enableI18n === "boolean" ? enableI18n : null,
      errors,
    };
    window.dispatchEvent(new CustomEvent("codex-plus-statsig-refreshed", { detail: result }));
    return result;
  };

  function installCodexPlusForceChineseLocale() {
    const config = window.__CODEX_PLUS_FORCE_CHINESE_LOCALE__;
    if (!config) return;
    const enabled = config.enabled === true;
    const locale = typeof config.locale === "string" && config.locale ? config.locale : "zh-CN";
    const installationKey = `2:${enabled ? "on" : "off"}:${locale}`;
    if (window.__codexPlusForceChineseLocaleInstalled === installationKey) return;
    window.__codexPlusForceChineseLocaleInstalled = installationKey;
    const languages = [locale, "zh", "en-US", "en"];
    const managedLocaleStorageKey = "codexPlus.forceChineseLocale.managed.v1";
    const localeReloadStorageKey = "codexPlus.forceChineseLocale.reload.v1";
    const latePatchReloadStorageKey = "codexPlus.forceChineseLocale.latePatchReload.v1";

    const readManagedLocale = () => {
      try {
        const value = JSON.parse(window.localStorage.getItem(managedLocaleStorageKey) || "null");
        if (!value || typeof value !== "object") return null;
        // 兼容旧版受管记录键名 `applied`（#3523）。
        const appliedLocale = typeof value.appliedLocale === "string"
          ? value.appliedLocale
          : (typeof value.applied === "string" ? value.applied : null);
        if (!appliedLocale) return null;
        return {
          appliedLocale,
          previousValue: value.previousValue ?? null,
        };
      } catch {
        return null;
      }
    };

    const writeManagedLocale = (value) => {
      try {
        if (value) {
          window.localStorage.setItem(managedLocaleStorageKey, JSON.stringify(value));
        } else {
          window.localStorage.removeItem(managedLocaleStorageKey);
        }
      } catch {
      }
    };

    const statsigClients = () => {
      const root = window.__STATSIG__ || globalThis.__STATSIG__;
      if (!root || typeof root !== "object") return [];
      const clients = [root.firstInstance, typeof root.instance === "function" ? root.instance() : null];
      if (root.instances && typeof root.instances === "object") clients.push(...Object.values(root.instances));
      return clients.filter((client, index, array) => client && typeof client === "object" && array.indexOf(client) === index);
    };

    // 采样注入时刻 Statsig 是否已初始化且尚未开启 enable_i18n（#3514 / #3523）：
    // Codex 26.1201 首帧会把 useLayer("72216192").get("enable_i18n", false) 按引用 memo 住；
    // 若补丁晚于首帧落地，即使之后改成 true 也不会加载语言包，需要受控重载一次。
    const prePatchClients = enabled ? statsigClients() : [];
    const i18nGateWasOnAtInstall = prePatchClients.some((client) => {
      try {
        return client?.getLayer?.("72216192", { disableExposureLog: true })?.get?.("enable_i18n", false) === true;
      } catch {
        return false;
      }
    });
    const needsLatePatchReload = enabled && prePatchClients.length > 0 && !i18nGateWasOnAtInstall;

    // 读写走 readCodexAppSetting / writeCodexAppSetting（20-menu.js）：先找宿主服务的
    // settings.readAll / settings.write，找不到再退回 codexStateCall 的 get-setting /
    // set-setting。issue #2755：Codex 26.10 起设置改由宿主服务读写，产物里已没有
    // get-setting / set-setting / set-global-state，只走 state API 时 localeOverride
    // 永远写不进去、也不会触发刷新，界面就一直是英文。
    //
    // 两条通道都依赖 App 的 asset：模块 promise 会被缓存，asset 加载失败还会留下
    // 30 秒冷却（见 20-menu.js 的 codexAppModuleRetryCooldownMs）。注入发生在 asset
    // 就绪之前时第一次调用必然失败，所以这里必须有界重试，不能一次不成就算了。
    const localeSyncRetryDelaysMs = [500, 1500, 3000, 6000, 12000, 20000];
    const withLocaleSyncRetry = async (operation) => {
      let lastError;
      for (let attempt = 0; attempt <= localeSyncRetryDelaysMs.length; attempt += 1) {
        try {
          return await operation();
        } catch (error) {
          lastError = error;
          const delay = localeSyncRetryDelaysMs[attempt];
          if (delay === undefined) break;
          await new Promise((resolve) => window.setTimeout(resolve, delay));
        }
      }
      throw lastError;
    };
    // 未写过时宿主服务里没有这个键，按 Codex 的默认值 null 处理。
    const readLocaleOverride = () => withLocaleSyncRetry(async () => (await readCodexAppSetting("localeOverride")) ?? null);
    const writeLocaleOverride = (value) => withLocaleSyncRetry(() => writeCodexAppSetting("localeOverride", value));
    const reloadWithSessionMarker = (storageKey, value) => {
      const marker = JSON.stringify(value);
      try {
        if (window.sessionStorage.getItem(storageKey) === marker) return;
        window.sessionStorage.setItem(storageKey, marker);
        // 标记写不进去就不要刷新，否则下次加载读不到标记，会再次刷新。
        if (window.sessionStorage.getItem(storageKey) !== marker) return;
      } catch {
        return;
      }
      window.location.reload();
    };
    const reloadAfterLocaleChange = (value) => reloadWithSessionMarker(localeReloadStorageKey, value);
    const reloadAfterLateLocalePatch = (value) => reloadWithSessionMarker(latePatchReloadStorageKey, value);

    const clearLocaleReloadMarker = () => {
      try {
        window.sessionStorage.removeItem(localeReloadStorageKey);
      } catch {
      }
    };
    const clearLateLocalePatchReload = () => {
      try {
        window.sessionStorage.removeItem(latePatchReloadStorageKey);
      } catch {
      }
    };

    // 检测 Codex 原生界面是否仍卡在英文首帧（#3514 / #3523 真机实测）：
    // 26.1201 首帧若在 Statsig 初始化完成或补丁落地前按 enable_i18n=false 渲染，
    // 后续即使 gate 变成 true，React memo 也不会重算拉取中文语言包，界面仍停留在英文壳。
    const isCodexUiStuckInEnglish = () => {
      try {
        if (!/^zh(?:\b|[-_])/i.test(locale)) return false;
        const text = String(document?.body?.innerText || "");
        if (!text) return false;
        if (text.includes("新聊天") || text.includes("跳转到内容") || text.includes("我们要构建什么")) {
          return false;
        }
        return (
          text.includes("Skip to content")
          || text.includes("What should we build?")
          || (text.includes("New chat") && (text.includes("Projects") || text.includes("Recents")))
        );
      } catch {
        return false;
      }
    };

    if (!enabled) {
      clearLateLocalePatchReload();
    }

    const syncOfficialLocaleSetting = async () => {
      const managed = readManagedLocale();
      if (!enabled && !managed) return;
      const currentValue = await readLocaleOverride();

      if (enabled) {
        if (currentValue === locale) {
          clearLocaleReloadMarker();
          if (needsLatePatchReload || isCodexUiStuckInEnglish()) {
            reloadAfterLateLocalePatch(locale);
          } else {
            clearLateLocalePatchReload();
          }
          return;
        }
        if (!managed) {
          writeManagedLocale({ appliedLocale: locale, previousValue: currentValue });
        }
        await writeLocaleOverride(locale);
        reloadAfterLocaleChange(locale);
        return;
      }

      if (currentValue !== managed.appliedLocale) {
        writeManagedLocale(null);
        clearLocaleReloadMarker();
        clearLateLocalePatchReload();
        return;
      }
      const previousValue = managed.previousValue ?? null;
      await writeLocaleOverride(previousValue);
      writeManagedLocale(null);
      clearLateLocalePatchReload();
      reloadAfterLocaleChange(previousValue);
    };

    syncOfficialLocaleSetting().catch(() => {});
    if (!enabled) return;

    const defineNavigatorGetter = (name, value) => {
      try {
        Object.defineProperty(Navigator.prototype, name, {
          configurable: true,
          get: () => value,
        });
      } catch {
        try {
          Object.defineProperty(navigator, name, {
            configurable: true,
            get: () => value,
          });
        } catch {
        }
      }
    };

    defineNavigatorGetter("language", locale);
    defineNavigatorGetter("languages", languages);

    const patchI18nConfig = (dynamicConfig) => {
      if (!dynamicConfig || typeof dynamicConfig !== "object") return dynamicConfig;
      const value = dynamicConfig.value && typeof dynamicConfig.value === "object" ? dynamicConfig.value : {};
      const nextValue = {
        ...value,
        enable_i18n: true,
        locale_source: "SYSTEM",
      };
      try {
        dynamicConfig.value = nextValue;
      } catch {
      }
      if (typeof dynamicConfig.get === "function" && !dynamicConfig.__codexPlusForceChineseLocaleGetPatched) {
        const originalGet = dynamicConfig.get.bind(dynamicConfig);
        dynamicConfig.get = (key, fallback) => {
          if (key === "enable_i18n") return true;
          if (key === "locale_source") return "SYSTEM";
          return originalGet(key, fallback);
        };
        dynamicConfig.__codexPlusForceChineseLocaleGetPatched = true;
      }
      return dynamicConfig;
    };

    // 语言包的加载 gate 读的是 Layer 而不是 DynamicConfig（issue #2329 根因 a）：
    // 应用用 useLayer('72216192').get('enable_i18n', false) 取开关，Layer 的 memo
    // 缓存键恒为 NoValues，于是即使 DynamicConfig 被补成 enable_i18n:true 也不生效。
    // 这里给 layer 对象补上同样的取值覆盖；__value 是 Statsig 存原始值的字段，
    // 一并 assign，避免应用直接从 __value 读时绕过 get。
    const patchI18nLayer = (layer) => {
      if (!layer || typeof layer !== "object") return layer;
      const value = layer.__value && typeof layer.__value === "object" ? layer.__value : {};
      const nextValue = {
        ...value,
        enable_i18n: true,
        locale_source: "SYSTEM",
      };
      try {
        layer.__value = nextValue;
      } catch {
      }
      try {
        layer.value = nextValue;
      } catch {
      }
      if (typeof layer.get === "function" && !layer.__codexPlusForceChineseLocaleLayerPatched) {
        const originalGet = layer.get.bind(layer);
        layer.get = (key, fallback) => {
          if (key === "enable_i18n") return true;
          if (key === "locale_source") return "SYSTEM";
          return originalGet(key, fallback);
        };
        layer.__codexPlusForceChineseLocaleLayerPatched = true;
      }
      return layer;
    };

    const patchStatsigClient = (client) => {
      if (!client || typeof client !== "object") return;
      if (typeof client.getLayer === "function" && !client.__codexPlusForceChineseLocaleLayerChannelPatched) {
        const originalGetLayer = client.getLayer.bind(client);
        client.getLayer = (name, options) => {
          const result = originalGetLayer(name, options);
          return name === "72216192" ? patchI18nLayer(result) : result;
        };
        client.__codexPlusForceChineseLocaleLayerChannelPatched = true;
      }
      if (typeof client._getLayerImpl === "function" && !client.__codexPlusForceChineseLocaleLayerImplPatched) {
        const originalGetLayerImpl = client._getLayerImpl.bind(client);
        client._getLayerImpl = function (name, ...rest) {
          const result = originalGetLayerImpl(name, ...rest);
          return name === "72216192" ? patchI18nLayer(result) : result;
        };
        client.__codexPlusForceChineseLocaleLayerImplPatched = true;
      }
      if (typeof client.getDynamicConfig !== "function") return;
      if (!client.__codexPlusForceChineseLocalePatched) {
        const originalGetDynamicConfig = client.getDynamicConfig.bind(client);
        client.getDynamicConfig = (name, options) => {
          const result = originalGetDynamicConfig(name, options);
          return name === "72216192" ? patchI18nConfig(result) : result;
        };
        client.__codexPlusForceChineseLocalePatched = true;
      }
      try {
        patchI18nConfig(client.getDynamicConfig("72216192", { disableExposureLog: true }));
      } catch {
      }
      try {
        if (typeof client.getLayer === "function") {
          patchI18nLayer(client.getLayer("72216192", { disableExposureLog: true }));
        }
      } catch {
      }
    };

    const patchStatsigRoot = (root) => {
      if (!root || typeof root !== "object" || root.__codexPlusForceChineseLocaleRootPatched) return;
      root.__codexPlusForceChineseLocaleRootPatched = true;
      ["firstInstance", "instance"].forEach((key) => {
        let current;
        try {
          current = root[key];
        } catch {
          return;
        }
        patchStatsigClient(typeof current === "function" && key === "instance" ? current.call(root) : current);
        try {
          Object.defineProperty(root, key, {
            configurable: true,
            get: () => current,
            set: (next) => {
              current = next;
              patchStatsigClient(typeof next === "function" && key === "instance" ? next.call(root) : next);
            },
          });
        } catch {
        }
      });
    };

    const installStatsigRootSetter = () => {
      const descriptor = Object.getOwnPropertyDescriptor(window, "__STATSIG__");
      if (descriptor && descriptor.configurable === false) return;
      let currentRoot = window.__STATSIG__;
      patchStatsigRoot(currentRoot);
      try {
        Object.defineProperty(window, "__STATSIG__", {
          configurable: true,
          get: () => currentRoot,
          set: (next) => {
            currentRoot = next;
            patchStatsigRoot(next);
            statsigClients().forEach(patchStatsigClient);
          },
        });
      } catch {
      }
    };

    const patchStatsigI18nConfig = () => {
      installStatsigRootSetter();
      const root = window.__STATSIG__ || globalThis.__STATSIG__;
      patchStatsigRoot(root);
      statsigClients().forEach((client) => {
        if (typeof client.getDynamicConfig !== "function") return;
        patchStatsigClient(client);
      });
    };

    patchStatsigI18nConfig();
    const startedAt = Date.now();
    const timer = window.setInterval(() => {
      patchStatsigI18nConfig();
      if (Date.now() - startedAt > 5000) window.clearInterval(timer);
    }, 50);
  }

  const helperBase = window.__CODEX_SESSION_DELETE_HELPER__ || "http://127.0.0.1:57321";
  const buttonClass = "codex-delete-button";
  const exportButtonClass = "codex-export-button";
  const actionButtonClass = "codex-session-action-button";
  const actionGroupClass = "codex-session-actions";
  const moreButtonClass = "codex-session-more-button";
  const moreMenuClass = "codex-session-more-menu";
  const actionTooltipClass = "codex-session-action-tooltip";
  const threadIdBadgeClass = "codex-thread-id-badge";
  const conversationViewMinWidth = 320;
  const conversationViewMaxAllowedWidth = 4000;
  const conversationViewDefaultWidth = 900;
  const conversationViewLegacyWidthKey = "codexPlus.threadCenter.maxWidth";
  // 模型容量错误自动重试的次数上下限。放在 prelude 是因为默认设置
  // （10-style.js 的 defaultCodexPlusSettings）和运行逻辑（81-capacity-auto-retry.js）
  // 都要用，而后者的 const 在 IIFE 里初始化得更晚。
  const capacityAutoRetryDefaultMaxAttempts = 15;
  const capacityAutoRetryMaxAttemptsCeiling = 200;
  // 默认 0 秒 = 上一轮失败后立刻重试（与手动点击的手感一致），
  // 运行逻辑里另有 1 秒地板值防热循环。
  const capacityAutoRetryDefaultIntervalSeconds = 0;
  const capacityAutoRetryIntervalCeilingSeconds = 600;
  // 已发布的旧类名保留兼容；对应功能不再安装。
  const zedRemoteButtonClass = "codex-zed-remote-button";
  const zedRemoteOpenInMenuItemClass = "codex-zed-open-in-menu-item";
  const sessionShareButtonClass = "codex-session-share-button";
  const zedRemoteToastClass = "codex-zed-remote-toast";
  const upstreamWorktreeDialogClass = "codex-upstream-worktree-dialog";
  const upstreamBranchOptionAttribute = "data-codex-upstream-branch-option";
  const styleId = "codex-delete-style";
  // 样式表版本的前缀。installStyle 会再拼上样式全文的哈希，改 CSS 不用再手动 +1；
  // 只有样式表结构本身要强制换新（与内容无关）时才动它。
  const codexDeleteStyleVersion = "41";
  const codexPlusMenuId = "codex-plus-menu";
  const codexPlusMenuFloatingClass = "codex-plus-menu-floating";
  const codexPlusSidebarNavId = "codex-plus-sidebar-nav";
  const codexPlusPageClass = "codex-plus-page-overlay";
  // 新版 Codex 在最左侧多出一条导航图标栏（navigation rail）。
  // 三个入口分别挂进去：Codex++ 主页、「拓展」（原用户脚本）和「推荐内容」。
  // 三者各自是一个独立页面，不再作为弹窗里的二级 tab。
  const codexPlusRailNavId = "codex-plus-rail-nav";
  const codexPlusRailExtensionsId = "codex-plus-rail-extensions";
  const codexPlusRailSponsorId = "codex-plus-rail-sponsor";
  // 「供应商」：在 Codex 里直接增删改切 Codex 的供应商（43-provider-page.js）。
  const codexPlusRailProviderId = "codex-plus-rail-provider";
  // 「远程控制」：在 Codex 里开关远程控制、给手机配对、管理设备（45-remote-control-page.js）。
  const codexPlusRailRemoteId = "codex-plus-rail-remote";
  // 「微信连接」：在 Codex 里扫码登录、启停微信连接、改常用设置（45-weixin-connect-page.js）。
  const codexPlusRailWeixinId = "codex-plus-rail-weixin";
  // 「任务面板」：记下要做什么、看清每件事到了哪一步（47-task-board-page.js）。
  const codexPlusRailTasksId = "codex-plus-rail-tasks";
  const codexPlusRailPluginMarketId = "codex-plus-rail-plugin-market";
  const codexPlusSidebarPluginMarketId = "codex-plus-sidebar-plugin-market";
  const codexPlusRailSelector = "nav[data-app-navigation-rail]";
  const codexPlusRailDestinationSelector = "[data-sidebar-destination]";
  const codexPlusExtensionsTab = "extensions";
  const codexPlusSponsorTab = "sponsor";
  const codexPlusProviderTab = "provider";
  const codexPlusRemoteControlTab = "remote-control";
  const codexPlusWeixinConnectTab = "weixin-connect";
  const codexPlusTaskBoardTab = "task-board";
  // Codex 的界面缩放是给内层布局节点设 CSS zoom，不是改 documentElement。
  // 我们的 overlay 挂在 body 下、落在那棵缩放子树之外，只能自己读这个变量跟随。
  const codexPlusWindowZoomVar = "--codex-window-zoom";
  const codexDeleteVersion = "7";
  const codexExportVersion = "1";
  const codexActionGroupVersion = "8";
  const codexArchiveRowActionsVersion = "1";
  const codexArchiveDeleteAllVersion = "2";
  const codexConversationViewVersion = "1";
  const codexThreadScrollVersion = "1";
  const codexThreadIdBadgeVersion = "1";
  const codexServiceTierBadgeClass = "codex-service-tier-badge";
  const codexServiceTierBadgeVersion = "3";
  let codexPlusVersion = window.__CODEX_PLUS_VERSION__ || "unknown";
  const codexPlusBuild = window.__CODEX_PLUS_BUILD__ || "unknown";
  const codexPlusSettingsKey = "codexPlusSettings";
  const codexThreadScrollKey = "codexThreadScroll";
  const codexServiceTierRequestOverrideVersion = "10";
  const codexAppServerModelRequestPatchVersion = "51";
  const codexAppServerClientCaptureMarker = "AppServerRequestClient is missing a message dispatcher";
  const codexAppServerClientCaptureAnchor = "async sendRequest(";
  const codexRemoteSessionRecoveryVersion = "8";
  const codexPluginMarketplaceUnlockVersion = "17";
  const codexThreadScrollMaxEntries = 120;
  const codexThreadScrollAnchorBlocks = "p, pre, li, h1, h2, h3, h4, h5, h6, table, blockquote";
  const codexThreadScrollSaveThrottleMs = 120;
  const codexThreadScrollRestoreWindowMs = 3200;
  const codexThreadScrollRestoreDelaysMs = [0, 80, 220, 500, 1000, 1800, 2800];
  const codexThreadScrollUserIntentWindowMs = 1200;
  const codexThreadScrollProgrammaticGuardVersion = "dispatcher:3";
  const codexThreadScrollRouteHooksVersion = "dispatcher:3";
  const codexThreadScrollListenerVersion = "6";
  const codexThreadScrollUserIntentVersion = "dispatcher:2";
  const codexPlusDreamSkinStyleId = "codex-dream-skin-style";
  const codexPlusDreamSkinPlatform = String(window.__CODEX_PLUS_DREAM_SKIN_PLATFORM__ || "macos");
  const codexPlusDreamSkinRevision = String(window.__CODEX_PLUS_DREAM_SKIN_REVISION__ || "1");
  clearTimeout(window.__codexThreadScrollSaveTimer);
  window.__codexThreadScrollSaveTimer = null;
  (window.__codexThreadScrollRestoreTimers || []).forEach((timer) => clearTimeout(timer));
  window.__codexThreadScrollRestoreTimers = [];
  (window.__codexThreadScrollSyncTimers || []).forEach((timer) => clearTimeout(timer));
  window.__codexThreadScrollSyncTimers = [];
  window.__codexThreadScrollRestoreRevision = (window.__codexThreadScrollRestoreRevision || 0) + 1;

  window.__codexThreadScrollSyncRevision = (window.__codexThreadScrollSyncRevision || 0) + 1;
  ["__codexPlusHtmlCenteredThreadWidth", "__codexPlusViewportCenteredThreadWidth", "__codexPlusBoundedThreadCenter"].forEach((key) => {
    try {
      window[key]?.cleanup?.();
    } catch (_) {}
  });
  try {
    window.__codexPlusConversationViewCleanup?.();
  } catch (_) {}
  window.__codexPlusConversationViewCleanup = null;
  const selectors = {
    sidebarThread: "[data-app-action-sidebar-thread-id]",
    threadTitle: "[data-thread-title]",
    appHeader: '[class*="ApplicationMenuTopBar"], .app-header-tint',
    archiveNav: 'button[aria-label="已归档对话"], button[aria-label="Archived conversations"]',
    disabledInstallButton: 'button:disabled, button[aria-disabled="true"], [role="button"][aria-disabled="true"], button[data-disabled], [role="button"][data-disabled], button.cursor-not-allowed, [role="button"].cursor-not-allowed, button.pointer-events-none, [role="button"].pointer-events-none',
    pluginNavButton: 'nav[role="navigation"] button.h-token-nav-row.w-full',
    pluginSvgPath: 'svg path[d^="M7.94562 14.0277"]',
    // 会话视图对齐的目标锚点。全部走 data-* / 结构性写法，不绑 Codex 的哈希类名，
    // 见 90-action-groups.js 的候选链说明（issue #2258）。
    conversationViewScrollContainer: ".thread-scroll-container",
    conversationViewContentAnchor: "[data-thread-user-message-navigation-content]",
    conversationViewFooter: "[data-thread-scroll-footer]",
  };

  // #3036 / #3078：经 Codex++ 启动后新建对话报「Maximum call stack size exceeded」。页面里的异常不进日志，
  // 定位不到是哪一段在递归。这里只做记录：发往 app-server 的几处包装捕获到栈溢出时，把栈的前几十行写进
  // codex-plus.log（renderer stack_overflow），然后原样抛出；返回值、this 和原函数上的标记属性都不变。
  const codexPlusStackOverflowSeen = window.__codexPlusStackOverflowSeen || (window.__codexPlusStackOverflowSeen = new Set());

  function codexPlusIsStackOverflow(error) {
    return error?.name === "RangeError" && /maximum call stack/i.test(String(error?.message || ""));
  }

  function codexPlusNoteStackOverflow(where, method, error) {
    try {
      if (!codexPlusIsStackOverflow(error)) return;
      const key = `${where}|${method || ""}`;
      // 每个入口只记一次，同一页面最多 16 条，避免反复重试刷屏。
      if (codexPlusStackOverflowSeen.has(key) || codexPlusStackOverflowSeen.size >= 16) return;
      codexPlusStackOverflowSeen.add(key);
      sendCodexPlusDiagnostic("stack_overflow", {
        where,
        method: String(method || "").slice(0, 120),
        stack: String(error?.stack || "").split("\n").slice(0, 40).join("\n").slice(0, 6000),
      });
    } catch (_) {}
  }

  /** 给 target[key] 上已经装好的函数套一层只记录栈溢出的外壳；已经套过就不再套。 */
  function codexPlusTraceStackOverflow(target, key, where) {
    try {
      const fn = target?.[key];
      if (typeof fn !== "function" || fn.__codexPlusStackOverflowTraced) return false;
      const traced = function codexPlusStackOverflowTraced(...args) {
        const method = typeof args[0] === "string" ? args[0] : "";
        let result;
        try {
          result = fn.apply(this, args);
        } catch (error) {
          codexPlusNoteStackOverflow(where, method, error);
          throw error;
        }
        // 只旁听失败，不替换返回的 Promise（调用方可能依赖它本身）。
        if (result && typeof result.then === "function") {
          try {
            result.then(undefined, (error) => codexPlusNoteStackOverflow(where, method, error));
          } catch (_) {}
        }
        return result;
      };
      Object.assign(traced, fn);
      traced.__codexPlusStackOverflowTraced = fn;
      target[key] = traced;
      // 不可写的对象在非严格模式下赋值会静默失败，回读确认。
      return target[key] === traced;
    } catch (_) {
      return false;
    }
  }

  // 没被 Codex 自己接住的栈溢出（事件回调、未处理的 Promise）也记一笔。
  try {
    if (window.__codexPlusStackOverflowListeners) {
      window.removeEventListener("error", window.__codexPlusStackOverflowListeners.error, true);
      window.removeEventListener("unhandledrejection", window.__codexPlusStackOverflowListeners.rejection, true);
    }
    window.__codexPlusStackOverflowListeners = {
      error: (event) => codexPlusNoteStackOverflow("window.error", "", event?.error),
      rejection: (event) => codexPlusNoteStackOverflow("unhandledrejection", "", event?.reason),
    };
    window.addEventListener("error", window.__codexPlusStackOverflowListeners.error, true);
    window.addEventListener("unhandledrejection", window.__codexPlusStackOverflowListeners.rejection, true);
  } catch (_) {}

  /**
   * 注入端界面语言判断：仅在 Codex 宿主显式声明英文（<html lang="en...">）时返回 true；
   * 中文界面及未声明 lang 的单测环境默认走中文，避免影响既有断言。
   */
  function codexPlusUiIsEnglish() {
    try {
      const lang = String(document?.documentElement?.lang || "").trim();
      return /^en(?:\b|[-_])/i.test(lang);
    } catch (_) {
      return false;
    }
  }

  /** 注入端轻量双语文本选择：英文 Codex 下显示英文，中文下显示中文。 */
  function codexPlusL(zh, en) {
    return codexPlusUiIsEnglish() && en ? en : zh;
  }

  /**
   * 各功能分片共用的样式安装器：按样式全文 FNV-1a 哈希自动热更新，不再需要手写版本号；
   * 同时自动加 data-codex-plus-ext 归属标记，避免触发自喂扫描。
   */
  function ensureCodexPlusScopedStyle(id, css, owner = "scoped-style") {
    const text = String(css || "");
    let hash = 0x811c9dc5;
    for (let index = 0; index < text.length; index += 1) {
      hash ^= text.charCodeAt(index);
      hash = Math.imul(hash, 0x01000193);
    }
    const version = `h-${text.length}-${(hash >>> 0).toString(36)}`;
    const existing = document.getElementById(id);
    if (existing?.dataset?.codexPlusStyleHash === version) return existing;
    existing?.remove();
    const style = document.createElement("style");
    style.id = id;
    style.setAttribute?.("data-codex-plus-ext", owner);
    if (style.dataset) style.dataset.codexPlusStyleHash = version;
    style.textContent = text;
    (document.head || document.documentElement).appendChild(style);
    return style;
  }

  /**
   * 注入页通用英文词表（涵盖导航、标题、页签、按钮、表单标签与常见状态）。
   * 仅当 Codex 宿主为英文（<html lang="en...">）时启用，中文界面零开销。
   */
  const codexPlusInjectEnDict = {
    "删除": "Delete",
    "取消": "Cancel",
    "安装": "Install",
    "移除": "Remove",
    "重试": "Retry",
    "保存": "Save",
    "拓展": "Extensions",
    "关闭": "Close",
    "供应商": "Providers",
    "远程控制": "Remote Control",
    "与本地服务配置一致": "Matches local service config",
    "模型": "Model",
    "全平台": "All platforms",
    "未连接": "Disconnected",
    "已停用": "Disabled",
    "未命名供应商": "Unnamed provider",
    "编辑": "Edit",
    "协议": "Protocol",
    "已启用": "Enabled",
    "已安装": "Installed",
    "未知错误": "Unknown error",
    "通用": "General",
    "常规": "General",
    "功能": "Features",
    "启用": "Enable",
    "停用": "Disable",
    "名称": "Name",
    "默认": "Default",
    "默认模型": "Default model",
    "连接": "Connect",
    "清除": "Clear",
    "市场": "Directory",
    "更新": "Update",
    "官方": "Official",
    "内置": "Built-in",
    "设置": "Settings",
    "返回拓展列表": "Back to extensions",
    "拓展设置": "Extension settings",
    "工具与关于": "Tools & About",
    "读取失败": "Failed to load",
    "状态": "Status",
    "测试": "Test",
    "更多设置": "More settings",
    "放弃修改": "Discard changes",
    "权限": "Permissions",
    "运行中": "Running",
    "工作目录": "Working directory",
    "刷新": "Refresh",
    "重新读取": "Reload",
    "后端已连接": "Backend connected",
    "正在检查后端": "Checking backend",
    "后端检查超时": "Backend check timed out",
    "未知": "Unknown",
    "浏览拓展": "Browse extensions",
    "可安装": "Available",
    "用户": "User",
    "推荐内容": "Recommended",
    "实验": "Labs",
    "刷新 UI 配置": "Refresh UI config",
    "微信连接": "WeChat Connect",
    "星数": "Stars",
    "社区": "Community",
    "重新安装": "Reinstall",
    "导入": "Import",
    "复制失败": "Copy failed",
    "额度耗尽": "Quota exhausted",
    "刚刚": "Just now",
    "上游请求失败": "Upstream request failed",
    "文件不存在": "File not found",
    "无法读取": "Unable to read",
    "模型聚合": "Model aggregation",
    "故障转移": "Failover",
    "删除供应商": "Delete provider",
    "模型列表": "Model list",
    "使用": "Use",
    "复制": "Copy",
    "在 Codex++ 中打开": "Open in Codex++",
    "上下文窗口": "Context window",
    "直连": "Direct",
    "局域网": "LAN",
    "钉钉与飞书通知": "DingTalk & Feishu notifications",
    "启用远程控制": "Enable Remote Control",
    "手机与其它设备": "Phone & other devices",
    "使用说明": "Usage guide",
    "不可用": "Unavailable",
    "当前值": "Current value",
    "对话": "Chat",
    "新建任务": "New task",
    "打开": "Open",
    "模型与推理": "Models & Reasoning",
    "失败": "Failed",
    "已禁用": "Disabled",
    "未加载": "Not loaded",
    "状态待确认": "Status pending",
    "可更新": "Update available",
    "准备中": "Preparing",
    "精选": "Featured",
    "未启用": "Disabled",
    "使用要求": "Requirements",
    "已知限制": "Known limitations",
    "未知作者": "Unknown author",
    "保存目录": "Save directory",
    "打开管理工具": "Open Manager",
    "打开 DevTools": "Open DevTools",
    "提出问题": "Report an issue",
    "搜索拓展": "Search extensions",
    "刷新拓展": "Refresh extensions",
    "任务面板": "Task Board",
    "已保存": "Saved",
    "模型工具": "Model tools",
    "版本": "Version",
    "标签": "Tags",
    "最近更新": "Recently updated",
    "显示社区拓展": "Show community extensions",
    "Codex 实验开关": "Codex Feature Flags",
    "Statsig 开关": "Statsig Gates",
    "客户端隐藏设置": "Hidden Client Settings",
    "内置插件套件": "Bundled Plugins",
    "只看常用": "Common only",
    "一键解锁全部套件": "Unlock all bundles",
    "搜索名称或说明": "Search name or description",
    "梦幻皮肤": "Dream Skin",
    "壁纸透出": "Wallpaper transparency",
    "壁纸模糊": "Wallpaper blur",
    "壁纸缩放": "Wallpaper scale",
    "水平偏移": "Horizontal offset",
    "垂直偏移": "Vertical offset",
    "重置调节": "Reset adjustments",
    "跟随主题": "Follow theme",
    "外观模式": "Appearance",
    "自动": "Auto",
    "亮色": "Light",
    "暗色": "Dark",
    "强调色": "Accent color",
    "钩子编辑器": "Hooks Editor",
    "上下文微调": "Context Tuning",
    "语音输入服务": "Dictation Service",
    "下一步建议服务": "Reply Suggestions Service",
  };

  /**
   * 英文 Codex 下，把注入页容器里的常见中文标签、占位符和无障碍标签按精确词表翻译成英文。
   * 使用轻量单遍遍历，跳过 code/pre/textarea，避免改写用户输入或代码片段。
   */
  function codexPlusTranslateInjectedSubtree(root) {
    if (!codexPlusUiIsEnglish() || !root || typeof document === "undefined") return;
    const translateValue = (value) => {
      if (typeof value !== "string") return null;
      const trimmed = value.trim();
      if (!trimmed) return null;
      const mapped = codexPlusInjectEnDict[trimmed];
      if (!mapped) return null;
      return value.replace(trimmed, mapped);
    };
    const attrs = ["placeholder", "aria-label", "title"];
    const visitElement = (el) => {
      if (!el || el.nodeType !== 1) return;
      const tag = el.tagName;
      if (tag === "SCRIPT" || tag === "STYLE" || tag === "CODE" || tag === "PRE" || tag === "TEXTAREA") return;
      for (const attr of attrs) {
        const cur = el.getAttribute(attr);
        const next = cur ? translateValue(cur) : null;
        if (next && next !== cur) el.setAttribute(attr, next);
      }
      for (const child of el.childNodes) {
        if (child.nodeType === 3) {
          const next = translateValue(child.nodeValue);
          if (next && next !== child.nodeValue) child.nodeValue = next;
        } else if (child.nodeType === 1) {
          visitElement(child);
        }
      }
    };
    visitElement(root);
  }
