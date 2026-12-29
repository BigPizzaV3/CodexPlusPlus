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
    // locale 語義：字串＝強制該語種；null＝跟隨系統（localeOverride 寫回預設 null、
    // 不覆寫 navigator）；缺陣列／舊版無此鍵＝"zh-CN" 相容舊配置。
    const locale = typeof config.locale === "string" && config.locale
      ? config.locale
      : (config.locale === null ? null : "zh-CN");
    // key 升版：locale 可能是字串或 null，模式變更（含 off→system）都要觸發重裝。
    const installationKey = `3:${enabled ? "on" : "off"}:${locale === null ? "null" : locale}`;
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
        // `appliedLocale` 键存在即为受管记录：值可为 null（跟随系统模式写回
        // 默认值），回滚只还原自己写过的值。
        if ("appliedLocale" in value) {
          return {
            appliedLocale: typeof value.appliedLocale === "string" ? value.appliedLocale : null,
            previousValue: value.previousValue ?? null,
          };
        }
        if (typeof value.applied === "string") {
          return {
            appliedLocale: value.applied,
            previousValue: value.previousValue ?? null,
          };
        }
        return null;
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
        // 跟随系统模式 locale 为 null，读真实系统语种（navigator 未被覆写）。
        const effectiveLocale = locale || navigator.language || "";
        if (!/^zh(?:\b|[-_])/i.test(effectiveLocale)) return false;
        const text = String(document?.body?.innerText || "");
        if (!text) return false;
        // 前三个是简中语言包标记，后三个是繁中（zh-TW.json）标记：界面已渲染
        // 任一中文即不算卡英文。
        if (text.includes("新聊天") || text.includes("跳转到内容") || text.includes("我们要构建什么")
          || text.includes("新對話") || text.includes("跳至內容") || text.includes("我們要打造什麼")) {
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
        // 受管记录描述的模式与本次要应用的 locale 不一致（例如上一轮是别的
        // 模式写的）时要刷新：当前值正是上次自己写的就保留原始回滚值，否则
        // 把当前值当作新的回滚目标。
        if (!managed || managed.appliedLocale !== locale) {
          const previousValue = managed && currentValue === managed.appliedLocale
            ? (managed.previousValue ?? null)
            : currentValue;
          writeManagedLocale({ appliedLocale: locale, previousValue });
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
      if (currentValue === previousValue) {
        // 当前值已等于要还原的值（例如用户自己改回了默认）：只清受管记录，
        // 不写不刷新。
        writeManagedLocale(null);
        clearLocaleReloadMarker();
        clearLateLocalePatchReload();
        return;
      }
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

    // 跟随系统模式（locale 为 null）：Statsig gate 照常补（语言包仍要加载），
    // 但不覆写 navigator.language / languages，让 App 按真实系统语种渲染。
    if (locale !== null) {
      defineNavigatorGetter("language", locale);
      defineNavigatorGetter("languages", languages);
    }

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
  const codexActionGroupVersion = "9";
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
  // 该对象只存在于这一份注入闭包。桥接函数把它登记到自己的闭包后，第三方脚本
  // 即使能直接拿到 window.__codexSessionDeleteBridge，也没有 renderer 调用所需的授权值。
  // 放在最前面的分片，避免早期启动的设置读取在 extension-api 分片执行前遇到 TDZ。
  const codexPlusHostToken = Object.freeze({});
  // 请求捕获可能在拓展运行时分片完成前由早期异步任务触发，先初始化最近的 app scope。
  let codexPlusLastAppScope = null;
  const codexThreadScrollKey = "codexThreadScroll";
  const codexServiceTierRequestOverrideVersion = "10";
  const codexAppServerModelRequestPatchVersion = "53";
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
  // 模型回答期间不与原生输出滚动对抗：最后一次流式增量后的宽限期，超过即认为本轮已结束（issue #3611）。
  const codexThreadScrollStreamGraceMs = 12000;
  const codexThreadScrollProgrammaticGuardVersion = "dispatcher:3";
  const codexThreadScrollRouteHooksVersion = "dispatcher:3";
  const codexThreadScrollListenerVersion = "7";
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
    sidebarScrollRoot: 'aside.app-shell-left-panel, nav.sidebar-foreground, nav[aria-label="聊天历史记录"], nav[aria-label="Chat history"], [data-app-action-sidebar-thread-id]',
    threadTitle: "[data-thread-title]",
    appHeader: '[data-app-shell-titlebar], [class*="ApplicationMenuTopBar"], .app-header-tint',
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
   * 注入端界面语言判断（三态）：
   * 1. 管理器显式把 uiLanguage 切到 "en" / "zh-TW" 时跟随；
   * 2. Codex 宿主显式声明 <html lang="en..."> 或 "zh-TW"/"zh-Hant..." 时跟随；
   * 3. 中文界面及未声明 lang 的单测环境默认走简体中文，避免影响既有断言。
   */
  function codexPlusUiLanguage() {
    try {
      const pref = typeof codexPlusBackendSettings === "object" && codexPlusBackendSettings
        ? String(codexPlusBackendSettings.uiLanguage || "").trim().toLowerCase()
        : "";
      if (pref === "en") return "en";
      if (pref === "zh-tw" || pref === "zh-hant") return "zh-tw";
      const lang = String(document?.documentElement?.lang || "").trim();
      if (/^en(?:\b|[-_])/i.test(lang)) return "en";
      if (/^zh(?:[-_](?:tw|hant))(?:$|[-_])/i.test(lang)) return "zh-tw";
      return "zh";
    } catch (_) {
      return "zh";
    }
  }

  /** 兼容入口：界面是否英文（既有分片与测试依赖这个语义）。 */
  function codexPlusUiIsEnglish() {
    return codexPlusUiLanguage() === "en";
  }

  /** 是否需要走词典翻译：英文与繁中都翻译，简中零开销。 */
  function codexPlusUiWantsTranslation() {
    return codexPlusUiLanguage() !== "zh";
  }

  /** 注入端轻量双语文本选择：英文界面显示英文，繁中界面按词典转换，简中显示原文。 */
  function codexPlusL(zh, en) {
    const language = codexPlusUiLanguage();
    if (language === "en" && en) return en;
    if (language === "zh-tw") return codexPlusT(zh);
    return zh;
  }

  const codexPlusHasChineseRe = /[\u4e00-\u9fff]/;

  /**
   * 当前语言的翻译剖面：词典、后缀拼接表、正则模式表、模板表与复合标签分隔符。
   * EN 机制最全；TW 只有词典与模板（正则与后缀拼接无法机械转换，未命中回退简中原文）；简中返回 null。
   */
  function codexPlusTranslationProfile() {
    const language = codexPlusUiLanguage();
    if (language === "en") {
      return {
        dict: typeof codexPlusInjectEnDict === "object" && codexPlusInjectEnDict ? codexPlusInjectEnDict : null,
        appended: typeof codexPlusInjectEnAppended === "object" && codexPlusInjectEnAppended ? codexPlusInjectEnAppended : null,
        patterns: typeof codexPlusInjectEnPatterns !== "undefined" && Array.isArray(codexPlusInjectEnPatterns) ? codexPlusInjectEnPatterns : null,
        templates: typeof codexPlusInjectEnTemplates === "object" && codexPlusInjectEnTemplates ? codexPlusInjectEnTemplates : null,
        separators: [[" · ", " · "], ["：", ": "], [" / ", " / "], ["，", ", "]],
      };
    }
    if (language === "zh-tw") {
      return {
        dict: typeof codexPlusInjectTwDict === "object" && codexPlusInjectTwDict ? codexPlusInjectTwDict : null,
        appended: null,
        patterns: null,
        templates: typeof codexPlusInjectTwTemplates === "object" && codexPlusInjectTwTemplates ? codexPlusInjectTwTemplates : null,
        separators: [[" · ", " · "], ["：", "："], [" / ", " / "], ["，", "，"]],
      };
    }
    return null;
  }

  function codexPlusLookupPlainDict(text) {
    const profile = codexPlusTranslationProfile();
    if (!profile) return null;
    if (profile.dict && typeof profile.dict[text] === "string") return profile.dict[text];
    // EN 的后缀拼接表同时充当精确匹配词典（历史行为，保持不变）。
    if (profile.appended && typeof profile.appended[text] === "string") return profile.appended[text];
    return null;
  }

  /** 按当前语言的词典、后缀拼接表和正则模式表把一段中文翻译过去（含递归翻译捕获组与复合短语）。 */
  function codexPlusTranslatePlainText(raw, depth = 0) {
    if (typeof raw !== "string" || !raw || depth > 4) return raw;
    if (!codexPlusHasChineseRe.test(raw)) return raw;
    const profile = codexPlusTranslationProfile();
    if (!profile) return raw;
    const trimmed = raw.trim();
    if (!trimmed) return raw;
    const preserveWrap = (translated) => (translated === trimmed ? raw : raw.replace(trimmed, translated));

    const direct = codexPlusLookupPlainDict(trimmed);
    if (direct !== null) return preserveWrap(direct);

    if (profile.appended) {
      for (const [suffix, translated] of Object.entries(profile.appended)) {
        if (trimmed.length > suffix.length && trimmed.endsWith(suffix)) {
          const head = codexPlusTranslatePlainText(trimmed.slice(0, -suffix.length), depth + 1);
          return preserveWrap(`${head} ${translated}`);
        }
      }
    }

    if (profile.patterns) {
      for (const [pattern, replacement] of profile.patterns) {
        if (!pattern.test(trimmed)) continue;
        const replaced = trimmed.replace(pattern, (...args) => {
          const captures = args.slice(1, -2);
          return replacement.replace(/\$\$|\$(\d+)/g, (token, idxText) => {
            if (token === "$$") return "$";
            const idx = Number(idxText) - 1;
            if (idx < 0 || idx >= captures.length) return token;
            const part = captures[idx] ?? "";
            return codexPlusHasChineseRe.test(part) ? codexPlusTranslatePlainText(part, depth + 1) : part;
          });
        });
        if (replaced !== trimmed) return preserveWrap(replaced);
      }
    }

    // 复合标签兜底（如 "状态：已启用"、"模型 · 已保存"、"启用 / 停用"）
    for (const [sep, outSep] of profile.separators) {
      if (!trimmed.includes(sep)) continue;
      const parts = trimmed.split(sep);
      if (parts.length < 2 || parts.length > 6) continue;
      let changed = false;
      const mapped = parts.map((part) => {
        if (!codexPlusHasChineseRe.test(part)) return part;
        const next = codexPlusTranslatePlainText(part, depth + 1);
        if (next !== part) changed = true;
        return next;
      });
      if (changed) return preserveWrap(mapped.join(outSep));
    }

    return raw;
  }

  /** 注入页文本翻译入口：简中界面零开销原样返回，英文 / 繁中界面按词典与模式表翻译。 */
  function codexPlusT(zh) {
    if (typeof zh !== "string") return zh;
    if (!codexPlusUiWantsTranslation()) return zh;
    return codexPlusTranslatePlainText(zh, 0);
  }

  /** 注入页模板翻译入口（对齐管理器 tf(key, args) 签名）。 */
  function codexPlusTf(key, args = []) {
    const list = Array.isArray(args) ? args : [];
    const profile = codexPlusTranslationProfile();
    const template = profile && profile.templates && typeof profile.templates[key] === "string"
      ? profile.templates[key]
      : String(key);
    const rendered = template.replace(/\{(\d+)\}/g, (match, index) => {
      const value = list[Number(index)];
      return value === undefined || value === null ? match : String(value);
    });
    if (!profile) return rendered;
    return template === String(key) && codexPlusHasChineseRe.test(rendered)
      ? codexPlusTranslatePlainText(rendered, 0)
      : rendered;
  }

  // 供打包分片（如 42-provider-editing.generated.js 的 i18n shim）复用同一翻译内核。
  globalThis.__codexPlusTranslateText = codexPlusT;
  globalThis.__codexPlusTranslateTemplate = codexPlusTf;

  /** 按词表与模式表把单条中文文案翻成目标语言；简中界面或未命中时原样返回。 */
  function codexPlusTr(text) {
    return codexPlusT(text);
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

  // 只在当前值仍是上次译文时复用原文。宿主复用节点显示新数据后，旧记录立即失效。
  const codexPlusOriginTextMap = new WeakMap();
  const codexPlusOriginAttrMap = new WeakMap();
  const codexPlusObservedTranslateContainers = new WeakMap();

  /**
   * 同步注入页容器的界面语言。简繁同形或词典缺词时也要恢复原文，
   * 避免切换语言后保留上一种译文。跳过用户输入和代码片段。
   */
  function codexPlusTranslateInjectedSubtree(root) {
    if (!root || typeof document === "undefined") return;
    const translating = codexPlusUiWantsTranslation();
    const attrs = ["placeholder", "aria-label", "title"];
    const sourceText = (cur, saved) => saved && cur === saved.out ? saved.zh : cur;
    const translate = (zh) => translating && zh ? codexPlusTranslatePlainText(zh, 0) || zh : zh;
    const visitElement = (el) => {
      if (!el || el.nodeType !== 1) return;
      const tag = el.tagName;
      if (tag === "SCRIPT" || tag === "STYLE" || tag === "CODE" || tag === "PRE" || tag === "TEXTAREA") return;
      let attrRecord = codexPlusOriginAttrMap.get(el);
      for (const attr of attrs) {
        const saved = attrRecord?.[attr];
        if (!translating && !saved) continue;
        const cur = el.getAttribute(attr);
        const zh = sourceText(cur, saved);
        const next = translate(zh);
        if (next !== zh) {
          if (!attrRecord) {
            attrRecord = {};
            codexPlusOriginAttrMap.set(el, attrRecord);
          }
          if (!saved || saved.zh !== zh || saved.out !== next) attrRecord[attr] = { zh, out: next };
        } else if (saved) {
          delete attrRecord[attr];
        }
        if (cur !== next) el.setAttribute(attr, next);
      }
      for (const child of el.childNodes) {
        if (child.nodeType === 3) {
          const saved = codexPlusOriginTextMap.get(child);
          if (!translating && !saved) continue;
          const cur = child.nodeValue || "";
          const zh = sourceText(cur, saved);
          const next = translate(zh);
          if (next !== zh) {
            if (!saved || saved.zh !== zh || saved.out !== next) codexPlusOriginTextMap.set(child, { zh, out: next });
          } else if (saved) {
            codexPlusOriginTextMap.delete(child);
          }
          if (cur !== next) child.nodeValue = next;
        } else if (child.nodeType === 1) {
          visitElement(child);
        }
      }
    };
    visitElement(root);
  }

  /** 对动态重绘的注入容器挂轻量微任务合并观察器，仅英文 / 繁中模式激活，简中零开销。 */
  function codexPlusObserveInjectedContainer(root) {
    if (!root || typeof MutationObserver !== "function") return;
    if (codexPlusObservedTranslateContainers.has(root)) return;
    let scheduled = false;
    const observer = new MutationObserver(() => {
      if (!codexPlusUiWantsTranslation() || scheduled) return;
      scheduled = true;
      queueMicrotask(() => {
        scheduled = false;
        if (root.isConnected && codexPlusUiWantsTranslation()) {
          codexPlusTranslateInjectedSubtree(root);
        }
      });
    });
    observer.observe(root, { childList: true, subtree: true, characterData: true });
    codexPlusObservedTranslateContainers.set(root, observer);
  }

  /** 刷新页面上所有 Codex++ 注入容器的语言（简中↔英↔繁中即时切换，无需重启）。 */
  function codexPlusRefreshInjectedLocale() {
    if (typeof document === "undefined") return;
    const selector = [
      typeof codexPlusPageClass === "string" ? `.${codexPlusPageClass}` : ".codex-plus-page",
      ".codex-plus-modal-overlay",
      ".codex-plus-ask-overlay",
      ".codex-plus-menu-popover",
      ".codex-delete-toast",
      ".codex-delete-confirm-overlay",
      "[data-codex-plus-dialog=\"true\"]",
      "[data-codex-plus-ext]",
      "#codex-plus-menu",
      typeof codexPlusSidebarNavId === "string" ? `#${codexPlusSidebarNavId}` : null,
      typeof codexPlusRailNavId === "string" ? `#${codexPlusRailNavId}` : null,
      typeof codexPlusRailExtensionsId === "string" ? `#${codexPlusRailExtensionsId}` : null,
      typeof codexPlusRailSponsorId === "string" ? `#${codexPlusRailSponsorId}` : null,
      typeof codexPlusRailProviderId === "string" ? `#${codexPlusRailProviderId}` : null,
      typeof codexPlusRailRemoteId === "string" ? `#${codexPlusRailRemoteId}` : null,
      typeof codexPlusRailWeixinId === "string" ? `#${codexPlusRailWeixinId}` : null,
      typeof codexPlusRailTasksId === "string" ? `#${codexPlusRailTasksId}` : null,
      typeof capacityAutoRetryChipId === "string" ? `#${capacityAutoRetryChipId}` : null,
      typeof quotaAutoContinueChipId === "string" ? `#${quotaAutoContinueChipId}` : null,
    ].filter(Boolean).join(", ");
    document.querySelectorAll(selector).forEach((node) => {
      codexPlusTranslateInjectedSubtree(node);
    });
  }
