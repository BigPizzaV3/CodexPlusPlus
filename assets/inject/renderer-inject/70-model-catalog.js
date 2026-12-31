  async function setCodexGlobalState(key, value) {
    return await codexStateCall("set-global-state", { params: { key, value } });
  }

  function dispatchCodexPlusMessage(dispatcher, type, payload) {
    const message = codexServiceTierRequestOverride({ ...(payload || {}), type });
    const nextType = message?.type || type;
    const { type: _type, ...nextPayload } = message || {};
    if (nextType === "browser-use-session-route-capture") {
      observeCodexRemoteSessionNotification({ type: nextType, params: nextPayload });
    }
    return dispatcher.__codexServiceTierOriginalDispatchMessage(nextType, nextPayload);
  }

  function objectGlobalState(value) {
    return value && typeof value === "object" && !Array.isArray(value) ? { ...value } : {};
  }

  function uniqueValues(values) {
    return Array.from(new Set(values.filter((value) => typeof value === "string" && value.trim().length > 0)));
  }

  const previousCodexModelCatalogRuntime = window.__codexPlusModelCatalogRuntime;
  let codexModelCatalog = previousCodexModelCatalogRuntime?.catalog || { status: "loading", model: "", default_model: "", model_provider: "", codex_model_provider: "", provider_name: "", models: [], sources: [], responses_api: { status: "unknown", message: "" } };
  let codexModelCatalogLoadedAt = previousCodexModelCatalogRuntime?.loadedAt || 0;
  let codexModelCatalogPromise = null;
  let codexModelCatalogRevision = 0;
  // 仅交接数据与函数，不交接 DOM；旧闭包的迟到请求不能重新发布目录。
  const codexModelCatalogRuntime = {
    catalog: codexModelCatalog,
    loadedAt: codexModelCatalogLoadedAt,
    source: previousCodexModelCatalogRuntime?.source || "",
    settingsKey: previousCodexModelCatalogRuntime?.settingsKey || "",
    // 当前成功快照是在哪套供应商 / 目录指纹下读到的；判断不出归属时为空。
    catalogIdentity: previousCodexModelCatalogRuntime?.catalogIdentity || "",
    inFlightIdentity: previousCodexModelCatalogRuntime?.inFlightIdentity || "",
    retryAt: previousCodexModelCatalogRuntime?.retryAt || 0,
    failure: previousCodexModelCatalogRuntime?.failure || null,
    modelListRequests: previousCodexModelCatalogRuntime?.modelListRequests || new Map(),
    patchJson: patchModelJsonResponse,
    patchStatsig: patchStatsigModelDynamicConfig,
    recordRequest: recordModelListRequest,
    patchMcp: patchMcpModelResponseData,
    resetAgentDefault: handleGatewayAgentReset,
    refresh: () => loadCodexModelCatalog(true),
    installAppServerClientPrototypePatch: () => installCodexAppServerClientPrototypePatch(),
  };
  window.__codexPlusModelCatalogRuntime = codexModelCatalogRuntime;
  let codexModelWhitelistRefreshTimer = 0;
  let codexModelWhitelistRefreshUntil = 0;
  const codexPlusModelListRequests = codexModelCatalogRuntime.modelListRequests;
  // 跨重注入保留原生数据快照；WeakMap 仅持有模型集合，不缓存 DOM。
  const codexPlusModelCollectionSnapshots = window.__codexPlusModelCollectionSnapshots
    || (window.__codexPlusModelCollectionSnapshots = new WeakMap());
  // 原生客户端翻页会重建数组，但会复用首页描述符。null 表示仅由本地目录补入的项。
  const codexPlusModelDescriptorOrigins = window.__codexPlusModelDescriptorOrigins
    || (window.__codexPlusModelDescriptorOrigins = new WeakMap());
  const codexPlusModelDefaultSnapshots = window.__codexPlusModelDefaultSnapshots
    || (window.__codexPlusModelDefaultSnapshots = new WeakMap());

  if (!window.__codexPlusGatewayAgentResetInstalled) {
    window.__codexPlusGatewayAgentResetInstalled = true;
    window.addEventListener("click", (event) => window.__codexPlusModelCatalogRuntime.resetAgentDefault(event), true);
  }

  if (window.__CODEX_PLUS_TEST_SERVICE_TIER__) {
    window.__codexPlusServiceTierTest = {
      applyServiceTierOverride: (method, params, threadIdHint = "") => applyCodexServiceTierRequestOverride(method, params, threadIdHint),
      applyProviderOverride: (method, params) => applyCodexRemoteSessionProviderOverride(method, params),
      remoteSessionStartedThreadId: (value) => codexRemoteSessionStartedThreadId(value),
      observeRemoteSessionNotification: (value) => observeCodexRemoteSessionNotification(value),
      installRemoteSessionRecoveryListener: () => installCodexRemoteSessionRecoveryListener(),
      installRemoteSessionDispatcherSubscription: (dispatcher, assetPrefix = "test") => installCodexRemoteSessionDispatcherSubscription(dispatcher, assetPrefix),
      dispatchMessage: (dispatcher, type, payload) => dispatchCodexPlusMessage(dispatcher, type, payload),
      requestOverride: (message) => codexServiceTierRequestOverride(message),
      diagnostics: () => [...(window.__codexPlusServiceTierTestDiagnostics || [])],
      currentModelName: () => codexServiceTierCurrentModelName(),
      fastAvailability: (modelName = codexServiceTierCurrentModelName()) => codexServiceTierFastAvailability(modelName),
      modelDescriptor: (modelName) => codexPlusModelDescriptor(modelName),
      setModelCatalog: (catalog = {}) => {
        codexModelCatalog = {
          status: "ok",
          model: "",
          default_model: "",
          model_provider: "",
          codex_model_provider: "",
          provider_name: "",
          models: [],
          sources: [],
          responses_api: { status: "unknown", message: "" },
          ...catalog,
        };
        codexModelCatalogLoadedAt = Date.now();
        codexModelCatalogRuntime.catalog = codexModelCatalog;
        codexModelCatalogRuntime.loadedAt = codexModelCatalogLoadedAt;
        codexModelCatalogPromise = null;
      },
      loadModelCatalog: (force = false) => loadCodexModelCatalog(force),
      patchModelContainer: (value, hostId = "local") => patchModelContainer(value, hostId),
      patchModelArray: (models, allowEmpty = false, hostId = "local") => patchModelArray(models, allowEmpty, hostId),
      patchStatsigModelDynamicConfig: (config, hostId = "local") => patchStatsigModelDynamicConfig(config, hostId),
      patchModelJsonResponse,
      patchMcpModelResponseData,
      recordModelListRequest,
      syncNativeModelQueries: syncCodexPlusGroupModelQueries,
      setBackendSettings: (settings = {}) => {
        codexPlusBackendSettings = { ...codexPlusBackendSettings, ...settings };
        codexPlusBackendSettingsLoaded = true;
      },
      providerPatchEnabled: () => codexRemoteSessionProviderPatchEnabled(),
      providerNormalizationEnabled: () => codexRemoteSessionProviderNormalizationEnabled(),
      settingStorageFromModule: codexSettingStorageFromModule,
      stateApiFromModule: codexStateApiFromModule,
      dispatcherFromModule: codexServiceTierDispatcherFromModule,
      patchAppServerClient: patchAppServerModelRequestClient,
      locateAppServerClientBreakpoint: locateCodexAppServerClientBreakpoint,
      installAppServerClientPrototypePatch: installCodexAppServerClientPrototypePatch,
      appServerClientPrototypeState: () => ({
        hasClass: typeof window.__codexPlusAppServerClientClass === "function",
        installed: window.__codexPlusAppServerClientPrototypePatchInstalled || null,
      }),
    };
    return;
  }

  function codexPlusModelUnlockEnabled() {
    // 被拓展顶替时让位（停用集合由 96-builtin-extensions.js 按下发的顶替状态维护）。
    return !!codexPlusSettings().modelWhitelistUnlock && !globalThis.__codexPlusBuiltinInactive?.has("model-whitelist-unlock");
  }

  function codexPlusModelNames() {
    if (codexPlusBackendSettingsLoaded && codexPlusBackendSettings?.codexMultiInstance === true
        && codexPlusBackendSettings?.relayProfilesEnabled === false) {
      const profile = codexModelCatalogActiveProfile();
      const profiles = Array.isArray(codexPlusBackendSettings.relayProfiles)
        ? codexPlusBackendSettings.relayProfiles : [];
      const active = profiles.filter((entry) => entry?.id === codexPlusBackendSettings.activeRelayId);
      const official = active.length === 1 && active[0]?.relayMode === "official";
      if (!official && (codexModelCatalog.status !== "ok" || !codexModelCatalogBelongsToProfile(profile))) return [];
    }
    return uniqueValues([
      codexModelCatalog.default_model,
      codexModelCatalog.model,
      ...(Array.isArray(codexModelCatalog.models) ? codexModelCatalog.models : []),
    ]);
  }

  function codexModelSettingsSource(settings) {
    const profiles = Array.isArray(settings?.relayProfiles) ? settings.relayProfiles : [];
    const activeProfiles = profiles.filter((entry) => entry?.id === settings?.activeRelayId);
    return JSON.stringify([settings?.relayProfilesEnabled, settings?.activeRelayId,
      settings?.activeAggregateRelayId, settings?.activeRelayCodexProvider, settings?.modelCatalogSourceIdentity,
      activeProfiles.map((entry) => [entry.relayMode, entry.protocol])]);
  }

  function codexModelSettingsKey(settings) {
    // 新后端已经提供不含凭据的目录指纹；旧后端只比较与目录相关的公开字段。
    if (settings?.modelCatalogFingerprint) return String(settings.modelCatalogFingerprint);
    const profiles = Array.isArray(settings?.relayProfiles) ? settings.relayProfiles : [];
    const profile = profiles.find((entry) => entry?.id === settings?.activeRelayId);
    const aggregates = Array.isArray(settings?.aggregateRelayProfiles) ? settings.aggregateRelayProfiles : [];
    const aggregate = aggregates.find((entry) => entry?.id === (settings?.activeAggregateRelayId || profile?.id));
    const fields = (entry) => entry && [entry.id, entry.name, entry.relayMode, entry.model,
      entry.modelList, entry.modelMetadata, entry.modelWindows, entry.modelAutoCompact,
      entry.contextWindow, entry.autoCompactLimit];
    return JSON.stringify([fields(profile), aggregate,
      (aggregate?.members || []).map((member) => fields(profiles.find((entry) => entry?.id === member.relayId)))]);
  }

  function codexModelCatalogIdentity(settings) {
    return JSON.stringify([codexModelSettingsSource(settings), codexModelSettingsKey(settings)]);
  }

  function refreshCodexModelCatalogForSettings(previous, next) {
    if (window.__codexPlusModelCatalogRuntime !== codexModelCatalogRuntime) return;
    const source = codexModelSettingsSource(next);
    const key = codexModelSettingsKey(next);
    const sourceChanged = !!codexModelCatalogRuntime.source && source !== codexModelCatalogRuntime.source;
    const previousKey = codexModelCatalogRuntime.settingsKey || (previous ? codexModelSettingsKey(previous) : "");
    const unknownSourceCoolingDown = !codexModelCatalogRuntime.source && Date.now() < codexModelCatalogRuntime.retryAt;
    const changed = !unknownSourceCoolingDown && (sourceChanged || key !== previousKey);
    codexModelCatalogRuntime.source = source;
    codexModelCatalogRuntime.settingsKey = key;
    if (!changed) {
      if (!codexModelCatalogLoadedAt && !codexModelCatalogPromise) void loadCodexModelCatalog();
      return;
    }
    // 同一来源的短暂错误保留成功快照；换供应商时绝不沿用另一家的目录。
    if (sourceChanged) {
      codexModelCatalog = { status: "loading", model: "", default_model: "", models: [], sources: [] };
      codexModelCatalogRuntime.catalog = codexModelCatalog;
      codexModelCatalogRuntime.catalogIdentity = "";
      window.__codexPlusModelPickerGroupsRuntime?.catalogChanged?.({ sourceChanged: true });
      refreshCodexLocalProviderQueries();
    }
    codexModelCatalogLoadedAt = codexModelCatalogRuntime.loadedAt = 0;
    codexModelCatalogRuntime.retryAt = 0;
    codexModelCatalogRuntime.failure = null;
    void loadCodexModelCatalog(true);
  }

  // 原生查询缓存可能还没初始化。缓存失效是可选刷新，不能使已经成功的供应商读取变成失败。
  function codexModelQueryClient() {
    try {
      return typeof findCodexQueryClient === "function" ? findCodexQueryClient() : null;
    } catch {
      return null;
    }
  }

  // 26.1212 的供应商名称和默认模型分别来自独立查询，重取 models/list 不会刷新它们。
  // 先标记底层配置过期，再让活跃视图重读；不重载页面、不改会话选择，也不触碰 SSH。
  function refreshCodexLocalProviderQueries() {
    const client = codexModelQueryClient();
    if (typeof client?.invalidateQueries !== "function") return;
    const queries = client.getQueryCache?.()?.getAll?.() || [];
    for (const first of [true, false]) {
      for (const { queryKey } of queries) {
        if (!Array.isArray(queryKey)) continue;
        const [scope, action, host] = queryKey;
        const config = scope === "config" && host === "local";
        const match = first ? config && action === "read-response"
          : (config && (action === "user" || action === "effective"))
            || (scope === "user-saved-config" && action === "local")
            // 桌面版身份查询没有 host 段，键为 read / CLI 版本 / 登录类型 / 账号。
            || (scope === "gateway-oauth" && action === "read" && /^\d+\.\d+\./.test(host));
        if (!match) continue;
        try {
          Promise.resolve(client.invalidateQueries({ queryKey, exact: true })).catch(() => {});
        } catch {}
      }
    }
  }

  function refreshCodexNativeModelQueries() {
    const client = codexModelQueryClient();
    if (typeof client?.invalidateQueries !== "function") return;
    for (const query of client.getQueryCache?.()?.getAll?.() || []) {
      const key = query.queryKey;
      if (!Array.isArray(key) || !key.some((part) => typeof part === "string"
          && /^(models|model-list|list-models-for-host|available-models)$/u.test(part))) continue;
      if (!key.some((part) => part === "local" || part?.hostId === "local")) continue;
      if (key[0] === "models" && key[1] === "list" && key[3] === "team") continue;
      try {
        Promise.resolve(client.invalidateQueries({ queryKey: key, exact: true }))
          .catch(() => {});
      }
      catch {}
    }
  }

  function scheduleCodexModelCatalogRetry() {
    const failure = codexModelCatalogRuntime.failure;
    if (!failure) return;
    const retryAt = codexModelCatalogRuntime.retryAt;
    window.setTimeout(() => {
      if (window.__codexPlusModelCatalogRuntime !== codexModelCatalogRuntime
          || codexModelCatalogRuntime.failure !== failure
          || codexModelCatalogRuntime.retryAt !== retryAt) return;
      if (Date.now() < retryAt) {
        scheduleCodexModelCatalogRetry();
        return;
      }
      void loadCodexModelCatalog();
    }, Math.max(0, retryAt - Date.now()));
  }

  scheduleCodexModelCatalogRetry();

  // timeoutMs 不传时按准备读取的默认 2 秒截止：模型列表、白名单解锁等读不到也能降级，桥接卡住时不能拖住原生请求。
  // 只有新建聊天读运行时上下文（读不到就开不了聊天，#3137）才显式放宽到 codexBridgePreparationReadTimeoutMs。
  async function loadCodexModelCatalog(force = false, timeoutMs) {
    if (window.__codexPlusModelCatalogRuntime !== codexModelCatalogRuntime) return codexModelCatalog;
    if (!force && codexModelCatalogPromise) return codexModelCatalogPromise;
    if (!force && Date.now() < codexModelCatalogRuntime.retryAt) return codexModelCatalogRuntime.failure || codexModelCatalog;
    if (!force && codexModelCatalogLoadedAt && Date.now() - codexModelCatalogLoadedAt < 10000) return codexModelCatalog;
    const revision = ++codexModelCatalogRevision;
    const current = () => revision === codexModelCatalogRevision
      && window.__codexPlusModelCatalogRuntime === codexModelCatalogRuntime;
    const latest = () => window.__codexPlusModelCatalogRuntime === codexModelCatalogRuntime
      ? codexModelCatalogPromise || codexModelCatalogRuntime.failure || codexModelCatalog
      : codexModelCatalog;
    let identity = "";
    if (codexPlusBackendSettingsLoaded) {
      codexModelCatalogRuntime.source = codexModelSettingsSource(codexPlusBackendSettings);
      codexModelCatalogRuntime.settingsKey = codexModelSettingsKey(codexPlusBackendSettings);
      identity = codexModelCatalogIdentity(codexPlusBackendSettings);
    }
    codexModelCatalogRuntime.inFlightIdentity = identity;
    let failedCatalog = null;
    const request = readCodexAppServerPreparation("/codex-model-catalog", {}, timeoutMs)
      .then(async (result) => {
        if (!current()) return latest();
        const nextCatalog = result && typeof result === "object" ? result : { status: "failed", models: [] };
        if (!["ok", "not_applied", "not_configured"].includes(nextCatalog.status) || !Array.isArray(nextCatalog.models)) {
          failedCatalog = nextCatalog;
          throw new Error(nextCatalog.message || "Model catalog is temporarily unavailable");
        }
        if (!nextCatalog.models.length && nextCatalog.status === "not_configured") {
          try {
            const settingsResp = await readCodexAppServerPreparation("/settings/get", {}, timeoutMs);
            if (settingsResp && settingsResp.relayProfiles && Array.isArray(settingsResp.relayProfiles)) {
              const activeId = settingsResp.activeRelayId || "";
              const profile = settingsResp.relayProfiles.find(p => p.id === activeId);
              if (profile && profile.modelList) {
                const extraModels = profile.modelList.split(/[\r\n,]+/).map(s => s.trim()).filter(Boolean);
                if (extraModels.length > 0) {
                  nextCatalog.models = extraModels;
                  nextCatalog.default_model = nextCatalog.default_model || extraModels[0];
                  sendCodexPlusDiagnostic("model_catalog_fallback_applied", { count: extraModels.length });
                }
              }
            }
          } catch (fallbackError) {
            sendCodexPlusDiagnostic("model_catalog_fallback_error", { error: String(fallbackError?.message || fallbackError) });
          }
        }
        if (!current()) return latest();
        const previousCatalog = codexModelCatalog;
        const changed = JSON.stringify(previousCatalog) !== JSON.stringify(nextCatalog);
        const previousMetadata = previousCatalog.modelMetadata || previousCatalog.model_metadata || {};
        const nextMetadata = nextCatalog.modelMetadata || nextCatalog.model_metadata || {};
        const groupNamesChanged = Object.entries(nextMetadata).some(([model, metadata]) =>
          codexPlusIsModelGroup(model, metadata?.codex_plus_group_id)
            && metadata?.displayName !== previousMetadata[model]?.displayName);
        // 目录每隔几秒就会重读；内容没变时不通知，否则模型菜单整份重建，正开着的窗口面板和搜索框焦点都会丢。
        if (changed) window.__codexPlusModelPickerGroupsRuntime?.catalogChanged?.(previousCatalog, nextCatalog);
        codexModelCatalog = codexModelCatalogRuntime.catalog = nextCatalog;
        codexModelCatalogRuntime.catalogIdentity = identity;
        codexModelCatalogLoadedAt = codexModelCatalogRuntime.loadedAt = Date.now();
        codexModelCatalogRuntime.retryAt = 0;
        codexModelCatalogRuntime.failure = null;
        if ((previousCatalog.externalApiProvider || nextCatalog.externalApiProvider)
            && typeof syncOfficialUsagePolicy === "function") syncOfficialUsagePolicy();
        if (changed) {
          refreshCodexNativeModelQueries();
          codexPlusEmitExtensionEvent("sessionContext/changed");
        }
        renderCodexPlusMenu();
        syncCodexPlusGroupModelQueries();
        scheduleCodexModelWhitelistRefresh();
        if (groupNamesChanged && codexPlusModelUnlockEnabled()) {
          const client = findCodexQueryClient();
          if (client) {
            // 原生输入框也读取这份查询；让活跃查询重新取数并通知 React，不能只改菜单文字。
            void client.invalidateQueries({
              queryKey: ["models", "list", "local"],
              predicate: (query) => query.queryKey[3] !== "team",
            }).catch((error) => {
              sendCodexPlusDiagnostic("model_catalog_query_refresh_failed", { error: String(error?.message || error) });
            });
          }
        }
        return codexModelCatalog;
      })
      .catch((error) => {
        if (!current()) return latest();
        const failure = { status: "failed", message: String(error?.message || error),
          model: typeof failedCatalog?.model === "string" ? failedCatalog.model : "",
          default_model: typeof failedCatalog?.default_model === "string" ? failedCatalog.default_model : "",
          models: [], sources: [] };
        if (!["ok", "not_applied"].includes(codexModelCatalog.status)) {
          codexModelCatalog = codexModelCatalogRuntime.catalog = failure;
        }
        codexModelCatalogLoadedAt = codexModelCatalogRuntime.loadedAt = 0;
        codexModelCatalogRuntime.retryAt = Date.now() + 10000;
        codexModelCatalogRuntime.failure = failure;
        if (codexModelCatalog.externalApiProvider && typeof syncOfficialUsagePolicy === "function") syncOfficialUsagePolicy();
        scheduleCodexModelCatalogRetry();
        return failure;
      })
      .finally(() => {
        if (codexModelCatalogPromise === request) {
          codexModelCatalogPromise = null;
          codexModelCatalogRuntime.inFlightIdentity = "";
        }
      });
    codexModelCatalogPromise = request;
    return codexModelCatalogPromise;
  }

  function codexPlusModelMetadata(modelName) {
    const metadata = codexModelCatalog.modelMetadata || codexModelCatalog.model_metadata;
    const normalizedName = codexServiceTierModelFromValue(modelName);
    const exact = metadata && typeof metadata === "object" ? metadata[normalizedName] : null;
    const matchedKey = !exact && metadata && typeof metadata === "object"
      ? Object.keys(metadata).find((key) => key.toLowerCase() === normalizedName.toLowerCase())
      : null;
    const value = exact || (matchedKey ? metadata[matchedKey] : null);
    return value && typeof value === "object" ? value : null;
  }

  // 含中文的路由会编码为 cpx-route-*，供应商也可能有这种别名。用目录的组标识区分，兼容旧目录。
  function codexPlusIsModelGroup(slug, groupId) {
    return groupId === "codex-plus-gateway-groups" || slug?.startsWith("group/");
  }

  function syncCodexPlusGroupModelQueries() {
    if (!codexPlusModelUnlockEnabled()) return;
    const client = findCodexQueryClient();
    if (!client) return;
    const queries = client.getQueryCache().findAll({
      queryKey: ["models", "list", "local"],
      predicate: (query) => query.queryKey[3] !== "team",
    });
    for (const query of queries) {
      const response = query.state.data;
      if (!modelArrayLooksPatchable(response?.data, true)) continue;
      const models = [...response.data];
      const previous = codexPlusModelCollectionSnapshots.get(response.data);
      if (previous) codexPlusModelCollectionSnapshots.set(models, { ...previous });
      // 请求包装没装上时（新版 Codex 的 model/list 可能不经 sendRequest），原生查询
      // 拿到的是 app-server 启动时的旧目录（#3038）：在副本上按当前目录补齐 / 剔除，
      // 与包装路径的结果一致。patchModelArray 只替换元素、不改原生对象，重复执行不再变化。
      let changed = patchModelArray(models, true, "local");
      models.forEach((model, index) => {
        const metadata = codexPlusModelMetadata(model.model);
        if (!metadata || !codexPlusIsModelGroup(model.model, metadata.codex_plus_group_id)) return;
        const next = { ...model };
        for (const key of ["displayName", "description"]) {
          if (typeof metadata[key] === "string" && metadata[key]) next[key] = metadata[key];
        }
        if (next.displayName === model.displayName && next.description === model.description) return;
        models[index] = next;
        changed = true;
      });
      if (!changed) continue;
      // 原生悬停和输入框都订阅此缓存；发布新对象，并保留网络请求的更新时间。
      const published = client.setQueryData(query.queryKey, { ...response, data: models }, { updatedAt: query.state.dataUpdatedAt });
      const snapshot = codexPlusModelCollectionSnapshots.get(models);
      if (snapshot && published?.data) {
        codexPlusModelCollectionSnapshots.set(published.data, { ...snapshot });
        finishModelCollection(published.data);
      }
    }
  }

  function modelReasoningEfforts(modelName) {
    const supported = codexPlusModelMetadata(modelName)?.supportedReasoningEfforts;
    if (Array.isArray(supported) && supported.length > 0) {
      // 目录声明存在三种形态：字符串数组（provider 配置）、Codex 原生 {effort} 对象
      // 与前端 {reasoningEffort} 对象。归一化后再消费，避免 {...entry} 把字符串展开
      // 成空对象、或 {effort} 条目因缺少 reasoningEffort 字段被界面过滤掉（#3210）。
      const efforts = supported.flatMap((entry) => {
        if (typeof entry === "string") return entry ? [{ reasoningEffort: entry }] : [];
        if (!entry || typeof entry !== "object") return [];
        const effort = typeof entry.reasoningEffort === "string" && entry.reasoningEffort
          ? entry.reasoningEffort
          : typeof entry.effort === "string" && entry.effort ? entry.effort : "";
        if (!effort) return [];
        const next = { ...entry, reasoningEffort: effort };
        delete next.effort;
        return [next];
      });
      if (!efforts.length) {
        return ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"].map((reasoningEffort) => ({ reasoningEffort, description: `${reasoningEffort} effort` }));
      }
      const hasMax = efforts.some((e) => e.reasoningEffort === "max");
      const hasUltra = efforts.some((e) => e.reasoningEffort === "ultra");
      if (!hasMax) efforts.push({ reasoningEffort: "max", description: "Maximum reasoning depth for the hardest problems" });
      if (!hasUltra) {
        // 名单里的模型确认支持 ultra。不要再把 deepseek 放进来：它的档位上限是 max，
        // 补出来的第四档会让「思考等级」列里只勾了 low/high/max 的模型在客户端多显示一档。
        const shouldAddUltra = /sol|terra|gpt-5\.6|gpt-5\.5|gpt-5\.4/i.test(String(modelName || ""));
        if (shouldAddUltra || efforts.length >= 4) efforts.push({ reasoningEffort: "ultra", description: "Maximum reasoning with automatic task delegation" });
      }
      return efforts;
    }
    return ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"].map((reasoningEffort) => ({ reasoningEffort, description: `${reasoningEffort} effort` }));
  }

  function applyCodexPlusModelMetadata(descriptor, modelName) {
    const metadata = codexPlusModelMetadata(modelName);
    if (!descriptor || !metadata) return false;
    let changed = false;
    for (const key of ["displayName", "description", "defaultReasoningEffort", "contextWindow", "maxContextWindow", "context_window", "max_context_window"]) {
      const valid = typeof metadata[key] === "string" ? !!metadata[key] : Number.isFinite(metadata[key]) && metadata[key] > 0;
      if (valid && descriptor[key] !== metadata[key]) {
        descriptor[key] = metadata[key];
        changed = true;
      }
    }
    for (const [key, value] of Object.entries(codexPlusModelServiceTiers(metadata, descriptor))) {
      if (JSON.stringify(descriptor[key] ?? []) !== JSON.stringify(value)) {
        descriptor[key] = value;
        changed = true;
      }
    }
    // 图片输入能力（#3042）：只在目录/元数据明确声明时覆盖，没声明保留原生描述符的值。
    const modalities = codexPlusModelInputModalities(metadata);
    if (modalities && JSON.stringify(descriptor.inputModalities ?? null) !== JSON.stringify(modalities)) {
      descriptor.inputModalities = modalities;
      changed = true;
    }
    const original = codexPlusModelImageDetailOriginal(metadata);
    if (original !== null && descriptor.supportsImageDetailOriginal !== original) {
      descriptor.supportsImageDetailOriginal = original;
      changed = true;
    }
    if (Array.isArray(metadata.supportedReasoningEfforts) && metadata.supportedReasoningEfforts.length > 0) {
      const nextEfforts = modelReasoningEfforts(modelName);
      if (JSON.stringify(descriptor.supportedReasoningEfforts || []) !== JSON.stringify(nextEfforts)) {
        descriptor.supportedReasoningEfforts = nextEfforts;
        changed = true;
      }
    }
    return changed;
  }

  function codexPlusModelDescriptor(modelName) {
    const metadata = codexPlusModelMetadata(modelName);
    const modalities = codexPlusModelInputModalities(metadata);
    const original = codexPlusModelImageDetailOriginal(metadata);
    return {
      model: modelName,
      id: modelName,
      slug: modelName,
      name: modelName,
      displayName: metadata?.displayName || modelName,
      description: metadata?.description || codexModelCatalog.provider_name || codexModelCatalog.model_provider || modelName,
      hidden: metadata?.hidden === true,
      isDefault: false,
      defaultReasoningEffort: metadata?.defaultReasoningEffort || "medium",
      supportedReasoningEfforts: modelReasoningEfforts(modelName),
      ...codexPlusModelServiceTiers(metadata),
      // 图片输入能力只带目录/元数据里声明过的；没声明不写，不替未知模型宣称收图，
      // 与此前的原生行为一致。
      ...(modalities ? { inputModalities: modalities } : {}),
      ...(original !== null ? { supportsImageDetailOriginal: original } : {}),
    };
  }

  function codexPlusModelServiceTiers(metadata, descriptor) {
    if (!metadata) return {};
    const denyFast = metadata.prioritySupportOverride === false;
    const fields = {};
    // New-chat model queries use these descriptors before a thread exists.
    for (const [key, id] of [["serviceTiers", "priority"], ["additionalSpeedTiers", "fast"]]) {
      const declared = metadata[key];
      if (Array.isArray(declared) && declared.length) {
        fields[key] = structuredClone(declared);
      }
      if (denyFast) {
        const existing = fields[key] ?? descriptor?.[key];
        if (Array.isArray(existing)) {
          fields[key] = existing.filter((tier) => String(typeof tier === "string" ? tier : tier?.id || "").trim().toLowerCase() !== id);
        }
      }
    }
    return fields;
  }

  // 元数据里声明的输入模态（camelCase / snake_case 都认），没声明返回 null。
  function codexPlusModelInputModalities(metadata) {
    const declared = Array.isArray(metadata?.inputModalities) ? metadata.inputModalities
      : Array.isArray(metadata?.input_modalities) ? metadata.input_modalities : null;
    if (!declared) return null;
    return declared.filter((modality) => typeof modality === "string" && modality.trim())
      .map((modality) => modality.trim());
  }

  // 是否支持原图细节（`detail: "original"`），没声明返回 null。
  function codexPlusModelImageDetailOriginal(metadata) {
    if (typeof metadata?.supportsImageDetailOriginal === "boolean") return metadata.supportsImageDetailOriginal;
    if (typeof metadata?.supports_image_detail_original === "boolean") return metadata.supports_image_detail_original;
    return null;
  }

  function modelArrayLooksPatchable(value, allowEmpty = false) {
    return Array.isArray(value)
      && (allowEmpty || value.length > 0)
      && value.every((item) => item && typeof item === "object" && typeof item.model === "string");
  }

  function stringArrayLooksPatchable(value) {
    return Array.isArray(value) && value.every((item) => typeof item === "string");
  }

  function patchModelNameArray(models, hostId) {
    if (!stringArrayLooksPatchable(models)) return false;
    if (hostId && hostId !== "local") return prepareModelCollection(models, null);
    const allowed = codexModelAllowedSet(hostId);
    let changed = prepareModelCollection(models, allowed, hostId);
    const customModels = codexPlusModelNames();
    if (!customModels.length) return changed;
    if (allowed) {
      const retained = models.filter((name) => allowed.has(name));
      if (retained.length !== models.length) {
        models.splice(0, models.length, ...retained);
        changed = true;
      }
    }
    customModels.forEach((modelName) => {
      if (!models.includes(modelName)) {
        models.push(modelName);
        changed = true;
      }
    });
    finishModelCollection(models);
    return changed;
  }

  function codexModelCatalogActiveProfile() {
    const active = codexRemoteSessionActiveProfile();
    if (active || !codexPlusBackendSettingsLoaded || codexPlusBackendSettings?.codexMultiInstance !== true
        || codexPlusBackendSettings?.relayProfilesEnabled !== false) return active;
    const profiles = Array.isArray(codexPlusBackendSettings.relayProfiles)
      ? codexPlusBackendSettings.relayProfiles : [];
    const id = String(codexPlusBackendSettings.activeRelayId || "");
    const matches = profiles.filter((profile) => id && String(profile?.id || "") === id);
    return matches.length === 1 && matches[0]?.relayMode === "pureApi" ? matches[0] : null;
  }

  function gatewayAgentDefaultSlug() {
    if (!codexPlusBackendSettingsLoaded || codexModelCatalogActiveProfile()?.id !== "codex-plus-gateway"
        || codexModelCatalog.status !== "ok" || codexModelCatalog.model_provider !== "codex-plus-gateway") return "";
    const slug = codexModelCatalog.default_model;
    return slug && codexModelCatalog.models.includes(slug) && codexPlusModelMetadata(slug)?.hidden !== true ? slug : "";
  }

  function handleGatewayAgentReset(event) {
    if (event.defaultPrevented || !codexPlusModelUnlockEnabled()
        || codexModelCatalogActiveProfile()?.id !== "codex-plus-gateway") return;
    const reset = event.target?.closest?.('[role="menuitem"][class^="ResetToDefault-"],[role="menuitem"][class*=" ResetToDefault-"]');
    if (!reset?.closest("[data-model-picker-view]") || reset.matches('[aria-disabled="true"],[data-disabled]')) return;
    const fiberKey = Object.keys(reset).find((key) => key.startsWith("__reactFiber$"));
    let fiber = reset[fiberKey];
    if (fiber?.alternate) {
      let root = fiber;
      while (root.return) root = root.return;
      if (root.stateNode?.current === root.alternate) fiber = fiber.alternate;
    }
    for (; fiber; fiber = fiber.return) {
      const picker = fiber.memoizedProps;
      if (typeof picker?.onSelectDefault !== "function" || typeof picker.onSelectModel !== "function"
          || !Array.isArray(picker.models)) continue;
      const memo = fiber.return?.updateQueue?.memoCache?.data?.flat();
      const conversation = memo?.find((entry) => entry?.modelSelection && typeof entry.executionHostId === "string");
      const listing = memo?.find((entry) => entry?.additionalAvailableModels instanceof Set && entry.enabledReasoningEfforts);
      if (conversation?.executionHostId !== "local" || listing?.hostId !== "local" || picker.isTeamCatalog) return;

      if (picker.daybreak?.isSaving || picker.modelOptionsDisabled) return;
      const slug = gatewayAgentDefaultSlug();
      const row = slug && picker.models.find((model) => model.model === slug && !model.hidden);
      const effort = row?.defaultReasoningEffort;
      if (!effort || !row.supportedReasoningEfforts.some((item) => item.reasoningEffort === effort)
          || !picker.modelOptions?.some((option) => option.model.model === slug && option.disabledReason == null)) {
        sendCodexPlusDiagnostic("gateway_agent_default_reset_unavailable", {});
        return;
      }
      event.preventDefault();
      event.stopImmediatePropagation();
      if (picker.onBeforeSelectModel?.(slug) !== false) {
        picker.onSelectModel(slug, effort);
      }
      return;
    }
  }

  window.__codexPlusGatewayPickerDefault = (conversationHost, modelHost, teamCatalog) => {
    if (conversationHost !== "local" || modelHost !== "local" || teamCatalog) return undefined;
    if (!codexPlusBackendSettingsLoaded) return "";
    const profile = codexModelCatalogActiveProfile();
    if (profile?.id !== "codex-plus-gateway") return undefined;
    if (codexPlusBackendSettings.codexMultiInstance && codexModelCatalog.model_provider === profile.id) {
      return codexModelCatalog.default_model;
    }
    return codexPlusBackendSettings.activeRelayProfilePublic?.model ?? profile.model;
  };

  function codexModelCatalogBelongsToProfile(profile) {
    const profileId = String(profile?.id || "").trim();
    return !!profileId && (codexModelCatalog.model_provider === profileId
      || (Array.isArray(codexModelCatalog.sources)
        && codexModelCatalog.sources.some((source) => source?.id === `relay-profile:${profileId}`)));
  }

  function modelFilterPolicy(allowed) {
    return allowed ? JSON.stringify([codexModelCatalogActiveProfile()?.id, codexModelCatalog.model,
      codexModelCatalog.default_model, [...allowed].sort()]) : "";
  }

  function sameModelCollection(left, right) {
    return !!right && left.length === right.length && left.every((item, index) => item === right[index]);
  }

  function prepareModelCollection(collection, allowed, hostId, agentDefault = "") {
    // 同一供应商的模型名不变时，移除 inputModalities 等覆写也要从原始描述符恢复，
    // 否则旧的纯文本能力会一直留在原生查询缓存里（#3723）。
    const filter = modelFilterPolicy(allowed);
    const metadata = codexModelCatalog.modelMetadata || codexModelCatalog.model_metadata;
    const basePolicy = filter || (hostId === "local" && codexPlusModelNames().length
      ? `local:${JSON.stringify(codexPlusModelNames())}` : "");
    // 一次目录读取只序列化一次，避免每次扫描、每个集合反复遍历大型目录。
    if (codexModelCatalogRuntime.metadata !== metadata) {
      codexModelCatalogRuntime.metadata = metadata;
      codexModelCatalogRuntime.metadataKey = JSON.stringify(metadata);
    }
    const metadataKey = codexModelCatalogRuntime.metadataKey;
    const policy = agentDefault ? `${basePolicy}:${agentDefault}` : basePolicy;
    const previous = codexPlusModelCollectionSnapshots.get(collection);
    let current = [...collection];
    let changed = false;
    const policyChanged = previous && (previous.policy !== policy || previous.metadataKey !== metadataKey);
    const reused = previous && sameModelCollection(current, previous.patched);
    let original = policyChanged && reused ? previous.original : null;
    if (!reused && hostId === "local" && current.some((item) => codexPlusModelDescriptorOrigins.has(item))) {
      // 拼页后从各行自己的原生值重新应用当前目录。保留首次出现的顺序，优先取真实原生行。
      const native = new Map();
      for (const item of current) {
        const source = codexPlusModelDescriptorOrigins.get(item);
        if (source !== null || !native.has(item.model)) native.set(item.model, source === undefined ? item : source);
      }
      original = [...native.values()].filter(Boolean);
    }
    if (original && !sameModelCollection(current, original)) {
      if (Array.isArray(collection)) collection.splice(0, collection.length, ...original);
      else { collection.clear(); original.forEach((item) => collection.add(item)); }
      current = [...original];
      changed = true;
    }
    if (!policy) codexPlusModelCollectionSnapshots.delete(collection);
    else if (!reused || policyChanged) {
      codexPlusModelCollectionSnapshots.set(collection, { policy, metadataKey, original: current, patched: null });
    }
    return changed;
  }

  function finishModelCollection(collection) {
    const snapshot = codexPlusModelCollectionSnapshots.get(collection);
    if (!snapshot) return;
    snapshot.patched = [...collection];
    if (!modelArrayLooksPatchable(collection) || sameModelCollection(collection, snapshot.original)) return;
    const native = new Map(snapshot.original.map((item) => [item.model, item]));
    for (const item of collection) {
      const source = native.get(item.model);
      if (item !== source) codexPlusModelDescriptorOrigins.set(item, source || null);
    }
  }

  function patchModelDefaults(value, allowed) {
    const policy = modelFilterPolicy(allowed);
    const previous = codexPlusModelDefaultSnapshots.get(value);
    let changed = false;
    if (previous && previous.policy !== policy) {
      for (const [key, state] of Object.entries(previous.fields)) {
        if (value[key] === state.patched && value[key] !== state.original) {
          value[key] = state.original;
          changed = true;
        }
      }
      codexPlusModelDefaultSnapshots.delete(value);
    }
    if (!allowed) return changed;
    const snapshot = codexPlusModelDefaultSnapshots.get(value) || { policy, fields: {} };
    const writeDefault = (key, patched) => {
      const owned = snapshot.fields[key];
      const original = owned && value[key] === owned.patched ? owned.original : value[key];
      snapshot.fields[key] = { original, patched };
      value[key] = patched;
      changed = true;
    };
    const fallback = [codexModelCatalog.model, codexModelCatalog.default_model, ...allowed]
      .find((name) => typeof name === "string" && allowed.has(name));
    // 选择器「重置为默认」读的是 defaultModelSlug 和 versionOptions 里 id=latest 的版本，
    // 只补 defaultModel/default_model 会让重置落到网关目录之外的模型（#3058）。
    // 网关目录可能同时保留原生默认模型（#3122）：它虽在允许集合内，重置仍应回到
    // 当前有效配置的默认模型，而不是 Statsig 下发的原生默认。
    const configuredDefault = [codexModelCatalog.default_model, codexModelCatalog.model]
      .find((name) => typeof name === "string" && allowed.has(name)) || fallback;
    const replaced = new Set();
    for (const key of ["defaultModel", "default_model", "defaultModelSlug", "default_model_slug"]) {
      const original = value[key];
      const name = typeof original === "string" ? original : original?.model || original?.id || original?.slug;
      if (!name || name === configuredDefault) continue;
      replaced.add(name);
      writeDefault(key, typeof original === "string" ? configuredDefault : codexPlusModelDescriptor(configuredDefault));
    }
    const versionOptions = value.versionOptions;
    if (Array.isArray(versionOptions)) {
      const patched = versionOptions.map((version) => {
        if (!version || typeof version !== "object") return version;
        let next = version;
        const versionName = (key) => {
          const current = next[key];
          return typeof current === "string" && current && current !== configuredDefault ? current : "";
        };
        for (const key of ["defaultModelSlug", "default_model_slug"]) {
          if (versionName(key)) {
            if (next === version) next = { ...version };
            next[key] = configuredDefault;
          }
        }
        const options = next.options;
        if (Array.isArray(options) && options.some((option) => {
          const name = option && typeof option === "object" ? option.model || option.id || option.slug : "";
          return typeof name === "string" && name && (!allowed.has(name) || replaced.has(name));
        })) {
          if (next === version) next = { ...version };
          next.options = options.map((option) => {
            const name = option && typeof option === "object" ? option.model || option.id || option.slug : "";
            return typeof name === "string" && name && (!allowed.has(name) || replaced.has(name))
              ? codexPlusModelDescriptor(configuredDefault) : option;
          });
        }
        return next;
      });
      if (patched.some((version, index) => version !== versionOptions[index])) {
        writeDefault("versionOptions", patched);
      }
    }
    codexPlusModelDefaultSnapshots.set(value, snapshot);
    return changed;
  }

  // 只收窄当前纯 API 供应商的有效目录；名单里的 GPT 也是可用模型，不能按前缀删。
  // 目录失败/未配置/仍属于上一个供应商时继续保留原生列表。
  function modelResponseHostId(...values) {
    let local = false;
    for (const value of values) {
      let candidates;
      try { candidates = typeof value === "string" ? [value] : [value?.hostId, value?.host_id]; }
      catch { return ""; }
      for (const candidate of candidates) {
        if (typeof candidate !== "string" || !candidate.trim()) continue;
        const host = candidate.trim();
        if (host !== "local") return host;
        local = true;
      }
    }
    return local ? "local" : "";
  }

  function codexPureApiAllowedModelSet(hostId) {
    if (hostId !== "local") return null;
    const profile = codexModelCatalogActiveProfile();
    if (!codexPlusModelUnlockEnabled() || !codexPlusBackendSettingsLoaded
        || profile?.relayMode !== "pureApi" || codexModelCatalog.status !== "ok") return null;
    const names = codexPlusModelNames();
    return codexModelCatalogBelongsToProfile(profile) && names.length ? new Set(names) : null;
  }

  function codexAggregateAllowedModelSet(hostId) {
    if (hostId !== "local" || !codexPlusBackendSettingsLoaded
        || !codexPlusModelUnlockEnabled() || codexModelCatalog.status !== "ok") return null;
    const profile = codexRemoteSessionActiveProfile();
    if (profile?.relayMode !== "aggregate") return null;
    const belongsToProfile = Array.isArray(codexModelCatalog.sources)
      && codexModelCatalog.sources.some((source) => source?.id === `aggregate:${profile.id}`
        && ["aggregate_model_catalog", "aggregate_pool_catalog"].includes(source?.type));
    return belongsToProfile ? new Set(codexPlusModelNames()) : null;
  }

  function codexModelAllowedSet(hostId) {
    return codexPureApiAllowedModelSet(hostId) || codexAggregateAllowedModelSet(hostId);
  }

  function patchModelArray(models, allowEmpty = false, hostId) {
    if (!modelArrayLooksPatchable(models, allowEmpty)) return false;
    if (hostId && hostId !== "local") return prepareModelCollection(models, null);
    const allowed = codexModelAllowedSet(hostId);
    const agentDefault = hostId === "local" ? gatewayAgentDefaultSlug() : "";
    let changed = prepareModelCollection(models, allowed, hostId, agentDefault);
    const customModels = codexPlusModelNames();
    if (!customModels.length) return changed;
    const existing = new Map(models.map((item) => [item.model, item]));
    if (allowed || existing.size !== models.length) {
      const retained = [...existing.values()].filter((item) => !allowed || allowed.has(item.model));
      if (retained.length !== models.length) {
        models.splice(0, models.length, ...retained);
        changed = true;
      }
    }
    models.forEach((item, index) => {
      if (customModels.includes(item.model)) {
        const next = { ...item };
        let itemChanged = false;
        const hidden = codexPlusModelMetadata(item.model)?.hidden === true;
        if (["ok", "not_applied"].includes(codexModelCatalog.status) && item.hidden !== hidden) {
          next.hidden = hidden;
          itemChanged = true;
        }
        if (agentDefault && item.isDefault !== (item.model === agentDefault)) {
          next.isDefault = item.model === agentDefault;
          itemChanged = true;
        }
        if (applyCodexPlusModelMetadata(next, item.model)) itemChanged = true;
        if (itemChanged) {
          models[index] = next;
          changed = true;
        }
      }
    });
    customModels.forEach((modelName) => {
      if (!existing.has(modelName)) {
        const descriptor = codexPlusModelDescriptor(modelName);
        descriptor.isDefault = modelName === agentDefault;
        models.push(descriptor);
        changed = true;
      }
    });
    finishModelCollection(models);
    return changed;
  }

  function patchModelContainer(value, hostId) {
    if (!value || typeof value !== "object") return false;
    hostId = modelResponseHostId(hostId, value, value.message, value.result, value.message?.result);
    const remote = hostId && hostId !== "local";
    let changed = false;
    if (patchModelArray(value.models, "defaultModel" in value || "availableModels" in value, hostId)) changed = true;
    if (patchModelNameArray(value.models, hostId)) changed = true;
    if (patchModelArray(value.data, false, hostId)) changed = true;
    if (patchModelArray(value.result, false, hostId)) changed = true;
    if (patchModelArray(value.pages?.[0]?.data, false, hostId)) changed = true;
    if (patchModelArray(value.result?.data, false, hostId)) changed = true;
    if (patchModelArray(value.result?.models, false, hostId)) changed = true;
    if (patchModelArray(value.message?.result?.data, false, hostId)) changed = true;
    if (patchModelArray(value.message?.result?.models, false, hostId)) changed = true;
    const names = remote ? [] : codexPlusModelNames();
    const allowed = codexModelAllowedSet(hostId);
    if (value.availableModels instanceof Set) {
      if (prepareModelCollection(value.availableModels, allowed, hostId)) changed = true;
      if (allowed) for (const name of value.availableModels) {
        if (!allowed.has(name)) { value.availableModels.delete(name); changed = true; }
      }
      names.forEach((name) => {
        if (!value.availableModels.has(name)) {
          value.availableModels.add(name);
          changed = true;
        }
      });
      finishModelCollection(value.availableModels);
    }
    if (value.available_models instanceof Set) {
      if (prepareModelCollection(value.available_models, allowed, hostId)) changed = true;
      if (allowed) for (const name of value.available_models) {
        if (!allowed.has(name)) { value.available_models.delete(name); changed = true; }
      }
      names.forEach((name) => {
        if (!value.available_models.has(name)) {
          value.available_models.add(name);
          changed = true;
        }
      });
      finishModelCollection(value.available_models);
    }
    if (Array.isArray(value.availableModels)) {
      if (patchModelNameArray(value.availableModels, hostId)) changed = true;
    }
    if (Array.isArray(value.available_models)) {
      if (patchModelNameArray(value.available_models, hostId)) changed = true;
    }
    if (!remote && ["ok", "not_applied"].includes(codexModelCatalog.status) && Array.isArray(value.hiddenModels)) {
      const before = value.hiddenModels.length;
      value.hiddenModels = value.hiddenModels.filter((name) => !names.includes(name) || codexPlusModelMetadata(name)?.hidden === true);
      if (value.hiddenModels.length !== before) changed = true;
    }
    if (!remote && ["ok", "not_applied"].includes(codexModelCatalog.status) && Array.isArray(value.hidden_models)) {
      const before = value.hidden_models.length;
      value.hidden_models = value.hidden_models.filter((name) => !names.includes(name) || codexPlusModelMetadata(name)?.hidden === true);
      if (value.hidden_models.length !== before) changed = true;
    }
    if (patchModelDefaults(value, allowed)) changed = true;
    return changed;
  }

  function modelJsonResponseLooksPatchable(payload) {
    if (!payload || typeof payload !== "object") return false;
    // 通用 JSON 包装器没有请求游标，末页的空 nextCursor 不能证明它是完整列表。
    if ([payload, payload.result, payload.message?.result].some(modelResponseHasPagination)
        || Array.isArray(payload.pages)) return false;
    const descriptorArrays = [
      payload.models,
      payload.data,
      payload.result,
      payload.pages?.[0]?.data,
      payload.result?.data,
      payload.result?.models,
      payload.message?.result?.data,
      payload.message?.result?.models,
    ];
    if (descriptorArrays.some((value) => modelArrayLooksPatchable(value))) return true;
    const hasModelContainerSignal = "defaultModel" in payload
      || "default_model" in payload
      || "availableModels" in payload
      || "available_models" in payload
      || "hiddenModels" in payload
      || "hidden_models" in payload
      || "modelMetadata" in payload
      || "model_metadata" in payload;
    return hasModelContainerSignal && Array.isArray(payload.models)
      && payload.models.every((value) => typeof value === "string");
  }

  async function patchModelJsonResponse(payload) {
    if (!codexPlusModelUnlockEnabled()) return payload;
    if (!codexPlusModelNames().length) await loadCodexModelCatalog();
    if (!modelJsonResponseLooksPatchable(payload)) return payload;
    const hostId = modelResponseHostId(payload, payload.result, payload.message);
    try {
      patchModelContainer(payload, hostId || "unknown");
    } catch (error) {
      window.__codexPlusModelPatchFailures = window.__codexPlusModelPatchFailures || [];
      window.__codexPlusModelPatchFailures.push(String(error?.stack || error));
    }
    return payload;
  }

  function installModelJsonResponsePatch() {
    if (window.__codexPlusModelCatalogRuntime !== codexModelCatalogRuntime) return;
    if (window.__codexPlusModelJsonResponsePatchInstalled === "4") return;
    window.__codexPlusModelJsonResponsePatchInstalled = "4";
    window.__codexPlusModelJsonResponseOriginals = window.__codexPlusModelJsonResponseOriginals || {};
    const originals = window.__codexPlusModelJsonResponseOriginals;
    originals.responseJson = originals.responseJson || Response.prototype.json;
    if (typeof originals.responseJson !== "function") return;
    Response.prototype.json = async function codexPlusPatchedResponseJson(...args) {
      const payload = await originals.responseJson.apply(this, args);
      return await window.__codexPlusModelCatalogRuntime.patchJson(payload);
    };
  }

  function patchStatsigModelDynamicConfig(config, hostId) {
    const value = config?.value;
    if (!value || typeof value !== "object") return config;
    hostId = modelResponseHostId(hostId, config, value);
    const remote = hostId && hostId !== "local";
    // 无 host 时只撤回本包装器添加的名字，不能用本机目录收窄原生/远端名单。
    const injections = window.__codexPlusStatsigModelInjections
      || (window.__codexPlusStatsigModelInjections = new WeakMap());
    const owned = injections.get(value.available_models) || new Set();
    const allowed = codexModelAllowedSet(hostId);
    const availableModels = Array.isArray(value.available_models) ? [...value.available_models] : [];
    const collectionSnapshot = codexPlusModelCollectionSnapshots.get(value.available_models);
    const originalNames = new Set([...availableModels, ...(collectionSnapshot?.original || [])]);
    if (collectionSnapshot) codexPlusModelCollectionSnapshots.set(availableModels, { ...collectionSnapshot });
    const nextValue = { ...value, available_models: availableModels };
    const defaultSnapshot = codexPlusModelDefaultSnapshots.get(value);
    if (defaultSnapshot) codexPlusModelDefaultSnapshots.set(nextValue, { ...defaultSnapshot, fields: { ...defaultSnapshot.fields } });
    let listChanged = patchModelNameArray(availableModels, hostId);
    if (!allowed && (remote || ["ok", "not_applied", "not_configured"].includes(codexModelCatalog.status))) {
      const names = new Set(remote ? [] : codexPlusModelNames());
      for (let index = availableModels.length - 1; index >= 0; index--) {
        if (owned.has(availableModels[index]) && !names.has(availableModels[index])) {
          availableModels.splice(index, 1);
          listChanged = true;
        }
      }
    }
    const defaultsChanged = patchModelDefaults(nextValue, allowed);
    if (!listChanged && !defaultsChanged) return config;
    injections.set(availableModels, new Set(availableModels.filter((name) => owned.has(name) || !originalNames.has(name))));
    try {
      config.value = nextValue;
    } catch {
      return { ...config, value: nextValue };
    }
    return config;
  }

  function statsigClients() {
    const root = window.__STATSIG__ || globalThis.__STATSIG__;
    if (!root || typeof root !== "object") return [];
    const clients = [root.firstInstance, typeof root.instance === "function" ? root.instance() : null];
    if (root.instances && typeof root.instances === "object") clients.push(...Object.values(root.instances));
    return clients.filter((client, index, array) => client && typeof client === "object" && array.indexOf(client) === index);
  }

  function patchStatsigModelWhitelist() {
    if (window.__codexPlusModelCatalogRuntime !== codexModelCatalogRuntime) return;
    statsigClients().forEach((client) => {
      if (typeof client.getDynamicConfig !== "function") return;
      if (client.__codexPlusModelWhitelistPatched !== "5") {
        // 旧包装器未公开原始 getter 时无法安全剥离，保留它并等待页面重载。
        if (client.__codexPlusModelWhitelistPatched && typeof client.__codexPlusModelWhitelistOriginalGet !== "function") return;
        const originalGetDynamicConfig = client.__codexPlusModelWhitelistOriginalGet || client.getDynamicConfig;
        client.__codexPlusModelWhitelistOriginalGet = originalGetDynamicConfig;
        client.getDynamicConfig = (name, options) => {
          const result = originalGetDynamicConfig.call(client, name, options);
          return String(name) === "107580212" ? window.__codexPlusModelCatalogRuntime.patchStatsig(result, modelResponseHostId(client)) : result;
        };
        client.__codexPlusModelWhitelistPatched = "5";
      }
      try {
        patchStatsigModelDynamicConfig(client.getDynamicConfig("107580212", { disableExposureLog: true }), modelResponseHostId(client));
      } catch {
      }
    });
  }

  function patchAppServerModelMessages() {
    if (window.__codexPlusModelCatalogRuntime !== codexModelCatalogRuntime) return;
    if (window.__codexPlusModelMessagePatchInstalled === "4") return;
    window.__codexPlusModelMessagePatchInstalled = "4";
    window.addEventListener("codex-message-from-view", (event) => {
      try {
        const detail = event?.detail;
        const request = detail?.request;
        if (detail?.type === "mcp-request" && request?.method === "model/list") {
          const originalParams = request.params;
          request.params = { ...(request.params || {}), includeHidden: true };
          if (request.id != null) {
            const requestId = String(request.id);
            window.__codexPlusModelCatalogRuntime.recordRequest(
              requestId, modelResponseHostId(detail, request, request.params), originalParams);
          }
        }
      } catch (error) {
        window.__codexPlusModelPatchFailures = window.__codexPlusModelPatchFailures || [];
        window.__codexPlusModelPatchFailures.push(String(error?.stack || error));
      }
    }, true);

    window.addEventListener("message", (event) => {
      try {
        window.__codexPlusModelCatalogRuntime.patchMcp(event?.data);
      } catch (error) {
        window.__codexPlusModelPatchFailures = window.__codexPlusModelPatchFailures || [];
        window.__codexPlusModelPatchFailures.push(String(error?.stack || error));
      }
    }, true);
  }

  if (!window.__codexPlusModelSelectionRefreshInstalled) {
    window.__codexPlusModelSelectionRefreshInstalled = true;
    window.addEventListener("click", (event) => {
      if (event.target?.closest?.('[data-model-picker-view] [role="menuitemradio"]')) {
        void window.__codexPlusModelCatalogRuntime.refresh();
      }
    }, true);
  }

  function modelResponseHasPagination(value) {
    return !!value && typeof value === "object"
      && ("nextCursor" in value || "next_cursor" in value);
  }

  function modelRequestCursor(params) {
    if (params?.method) {
      return params.params && typeof params.params === "object"
        ? modelRequestCursor(params.params) : undefined;
    }
    return params && typeof params === "object" && "cursor" in params ? params.cursor : null;
  }

  function modelResponseIsComplete(result, params) {
    if (!params || typeof params !== "object") return false;
    if (modelRequestCursor(params) !== null) return false;
    // 部分 Codex 原生模型菜单只请求首页（cursor=null、limit=100），即使网关目录
    // 超过 100 条带有 nextCursor，也要把本机目录补进这一页，避免后面的
    // 供应商和模型组被整页截掉。分页游标仍由 Codex 自己继续处理。
    return true;
  }

  function recordModelListRequest(requestId, hostId, params) {
    const previous = codexPlusModelListRequests.get(requestId);
    const cursor = modelRequestCursor(params);
    const cursorKnown = !!params && typeof params === "object";
    const record = { hostId, cursor, cursorKnown, ambiguous: !!previous
      && (previous.ambiguous || previous.hostId !== hostId
        || previous.cursor !== cursor || previous.cursorKnown !== cursorKnown) };
    codexPlusModelListRequests.set(requestId, record);
    if (codexPlusModelListRequests.size > 64) {
      codexPlusModelListRequests.delete(codexPlusModelListRequests.keys().next().value);
    }
    window.setTimeout(() => {
      if (codexPlusModelListRequests.get(requestId) === record) codexPlusModelListRequests.delete(requestId);
    }, 30_000);
  }

  function patchMcpModelResponseData(data) {
    if (!codexPlusModelUnlockEnabled()) return false;
    if (data?.type !== "mcp-response") return false;
    const message = data.message || data.response;
    const requestId = message?.id != null ? String(message.id) : "";
    if (!codexPlusModelListRequests.has(requestId)) return false;
    const record = codexPlusModelListRequests.get(requestId);
    codexPlusModelListRequests.delete(requestId);
    if (record.ambiguous || !modelResponseIsComplete(message?.result,
      record.cursorKnown ? { cursor: record.cursor } : null)) return false;
    const hostId = modelResponseHostId(data, message, message?.result, record.hostId);
    let changed = false;
    if (patchModelArray(message?.result?.data, true, hostId || "unknown")) changed = true;
    if (patchModelArray(message?.result?.models, true, hostId || "unknown")) changed = true;
    return changed;
  }

  function appServerModelRequestMethod(method, params) {
    if (method === "send-cli-request-for-host" && params?.method) return appServerModelRequestMethod(String(params.method), params.params);
    if (method === "vscode://codex/list-plugins") return "list-plugins";
    if (method === "vscode://codex/plugin/install") return "install-plugin";
    if (method === "vscode://codex/plugin/uninstall") return "uninstall-plugin";
    if (method === "plugin/list") return "list-plugins";
    if (method === "plugin/install") return "install-plugin";
    if (method === "plugin/read") return "read-plugin";
    if (method === "plugin/installed") return "installed-plugins";
    // 新版 app-server 的服务端插件搜索（#2790）：插件页输入关键词后不再本地过滤 plugin/list。
    if (method === "plugin/search") return "search-plugins";
    if (method === "plugin/uninstall") return "uninstall-plugin";
    return String(method || "");
  }

  function patchAppServerModelResult(method, result, hostId, params) {
    if (!["list-models-for-host", "model/list"].includes(method)) return result;
    if (!modelResponseIsComplete(result, params)) return result;
    hostId = modelResponseHostId(hostId, result) || "unknown";
    try {
      if (Array.isArray(result)) patchModelArray(result, true, hostId);
      if (Array.isArray(result?.data)) patchModelArray(result.data, true, hostId);
      if (Array.isArray(result?.models)) patchModelArray(result.models, true, hostId);
      sendCodexPlusDiagnostic("model_app_server_result_patched", {
        method,
        modelCount: Array.isArray(result?.data) ? result.data.length : Array.isArray(result?.models) ? result.models.length : Array.isArray(result) ? result.length : null,
      });
    } catch (error) {
      window.__codexPlusModelPatchFailures = window.__codexPlusModelPatchFailures || [];
      window.__codexPlusModelPatchFailures.push(String(error?.stack || error));
    }
    return result;
  }

  function codexPerModelContextEnabled() {
    const profile = codexRemoteSessionActiveProfile();
    // 多开 worker 关闭供应商写入开关，但仍使用实例自己的受管目录。
    return !!window.__codexSessionDeleteBridge
      && (!!codexModelCatalog.runtimeContext || ["pureApi", "aggregate"].includes(profile?.relayMode));
  }

  const codexThreadContextOverridePrefix = "codex-plus:thread-context:";
  const codexThreadContextOverrideLifetime = 90 * 24 * 60 * 60 * 1000;
  const codexThreadContextOverrideLimit = 256;
  // 固定上限目录已由 runtimeContext 拒绝；无固定上限也不接受任意大小的会话覆盖。
  const codexThreadContextMin = 8_000;
  const codexThreadContextMax = 2_000_000;

  function codexThreadContextOverrideKey(threadId, model) {
    return codexThreadContextOverridePrefix + JSON.stringify([threadId, model]);
  }

  function codexThreadContextOverrideInRange(tokens) {
    return Number.isInteger(tokens) && tokens >= codexThreadContextMin && tokens <= codexThreadContextMax;
  }

  function codexThreadContextOverrideRecord(raw, now) {
    if (raw === null) return null;
    const parts = raw.split(":");
    if (parts.length !== 2) return null;
    const [tokens, time] = parts.map(Number);
    if (!codexThreadContextOverrideInRange(tokens) || !Number.isSafeInteger(time) || time < 1
        || now - time >= codexThreadContextOverrideLifetime) return null;
    return { tokens, time };
  }

  function pruneCodexThreadContextOverrides(storage, keep, now) {
    const records = [];
    const keys = Array.from({ length: storage.length }, (_, index) => storage.key(index));
    for (const key of keys) {
      if (!key.startsWith(codexThreadContextOverridePrefix) || key === keep) continue;
      const record = codexThreadContextOverrideRecord(storage.getItem(key), now);
      if (!record) storage.removeItem(key);
      else records.push({ key, time: record.time });
    }
    records.sort((a, b) => b.time - a.time);
    for (const { key } of records.slice(codexThreadContextOverrideLimit - (keep ? 1 : 0))) {
      storage.removeItem(key);
    }
  }

  // A home choice belongs to one composer and one successful local start.
  let codexHomeContext = null;
  let codexHomeContextObserver = null;
  const codexHomeContextStarts = new WeakMap();
  const codexDeferredContexts = new Map();

  function codexHomeComposer() {
    return [...document.querySelectorAll("[data-codex-composer-root]")].find((node) =>
      node.getBoundingClientRect().width > 0 && node.getAttribute("data-composer-placement") === "home");
  }

  function codexSetHomeContext(model, tokens) {
    const composer = codexHomeComposer();
    const selected = codexSessionContextSelection();
    if (!composer || selected?.threadId !== "" || selected.model !== model || !codexPerModelContextEnabled()) {
      throw new Error("会话或模型已切换，请重新打开上下文设置");
    }
    if (tokens !== null && !codexThreadContextOverrideInRange(tokens)) throw new Error("请输入 8000 到 2000000 的整数");
    codexHomeContext = tokens === null ? null : { composer, model, tokens };
    watchCodexHomeContext(codexHomeContext);
  }

  // 首页输入框换成了另一个（离开后又回到首页），界面已经显示默认窗口，旧选择必须一起作废。
  function watchCodexHomeContext(choice) {
    codexHomeContextObserver?.disconnect();
    codexHomeContextObserver = null;
    if (!choice || typeof MutationObserver !== "function") return;
    const observer = codexHomeContextObserver = new MutationObserver(() => {
      if (codexHomeContext === choice) {
        // 先用不触发布局的条件挡掉绝大多数变动。
        if (choice.composer.isConnected && choice.composer.getAttribute("data-composer-placement") === "home") return;
        if (!document.querySelector('[data-codex-composer-root][data-composer-placement="home"]')) return;
        const home = codexHomeComposer();
        if (!home || home === choice.composer) return;
        codexHomeContext = null;
      }
      observer.disconnect();
    });
    observer.observe(document.documentElement, {
      childList: true, subtree: true, attributes: true, attributeFilter: ["data-composer-placement"],
    });
  }

  // Codex 点发送后先把首页输入框换成会话页的，再发 startConversation：此时已经没有首页输入框，也还没有会话 ID。
  function codexHomeContextForStart() {
    const home = codexHomeComposer();
    const submitted = home ? home === codexHomeContext?.composer : !codexPlusCurrentSessionId();
    return submitted ? codexHomeContext : null;
  }

  function codexThreadContextFromCatalog(runtime, threadId, model, homeTokens = null) {
    if (runtime?.status !== "ok" || !Object.hasOwn(runtime.models, model)) return null;
    const defaults = runtime.models[model];
    const defaultWindow = defaults.model_context_window;
    const key = threadId && codexThreadContextOverrideKey(threadId, model);
    const override = key ? codexThreadContextOverrideRecord(window.localStorage.getItem(key), Date.now())?.tokens ?? null : homeTokens;
    const config = override === null ? { ...defaults } : {
      model_context_window: override,
      model_auto_compact_token_limit: Math.min(override, Math.max(1,
        Math.floor(override * (defaults.model_auto_compact_token_limit / defaultWindow)))),
    };
    const percent = runtime.effectiveWindowPercents?.[model];
    const effectiveWindow = override === null ? runtime.effectiveWindows?.[model]
      : percent === undefined ? undefined : Math.floor(override * percent / 100);
    return { model, config, defaultWindow, override, effectiveWindow, signature: codexThreadContextSignature(config) };
  }

  function codexSessionContextSelection() {
    const composer = [...document.querySelectorAll("[data-codex-composer-root]")]
      .find((node) => node.getBoundingClientRect().width > 0);
    const trigger = [...(composer?.querySelectorAll('[data-composer-navigation-target="reasoning"]') || [])]
      .find((node) => node.getBoundingClientRect().width > 0);
    const label = trigger?.querySelector('[data-tooltip-overflow-target] span.truncate.whitespace-nowrap')?.textContent.trim();
    const runtime = codexModelCatalog.runtimeContext;
    if (!label || runtime?.status !== "ok") return null;
    const models = Object.keys(runtime.models);
    const exact = models.includes(label) ? [label]
      : models.filter((model) => codexPlusModelMetadata(model)?.displayName === label);
    const labelKey = codexPlusModelPickerNativeLabelKey(label);
    const matches = exact.length ? exact : models.filter((model) =>
      codexPlusModelPickerNativeLabelKey(codexPlusModelMetadata(model)?.displayName || model) === labelKey);
    if (matches.length !== 1) return null;
    const threadId = composer.getAttribute("data-composer-placement") === "home" ? "" : codexPlusCurrentSessionId();
    if (threadId) {
      // 归属只认 currentSessionRef 对同一会话解析出的 host_id。侧栏收起或会话不在列表时它只能从地址取 ID、
      // 没有 host_id，侧栏选中项也可能是别的会话；归属不明一律不当作本机，避免把远端会话按本机目录读写。
      const ref = currentSessionRef();
      const refId = normalizedCodexThreadUuid(ref?.session_id) || String(ref?.session_id || "");
      if (refId !== threadId || ref?.host_id !== "local") return null;
    }
    const home = codexHomeContext?.composer === composer && !threadId && codexHomeContext.model === matches[0];
    const { signature, ...context } = codexThreadContextFromCatalog(runtime, threadId, matches[0],
      home ? codexHomeContext.tokens : null);
    return { ...context, effectiveWindow: context.effectiveWindow ?? context.config.model_context_window, threadId, label };
  }

  function codexSessionContextService() {
    async function refresh() {
      const catalog = await loadCodexModelCatalog(true, codexBridgePreparationReadTimeoutMs);
      if (catalog.status === "failed") throw new Error(catalog.message);
      if (catalog.runtimeContext && catalog.runtimeContext.status !== "ok") {
        throw new Error(catalog.runtimeContext.message);
      }
      return codexSessionContextSelection();
    }

    return Object.freeze({
      read: codexSessionContextSelection,
      refresh,
      async set(threadId, model, value) {
        const selected = codexSessionContextSelection();
        if (!threadId || selected?.threadId !== threadId || selected.model !== model) {
          throw new Error("会话或模型已切换，请重新打开上下文设置");
        }
        if (value !== null && !codexThreadContextOverrideInRange(value)) {
          throw new Error("上下文窗口必须为 8K 至 2M 之间的整数 token 数");
        }
        if (!codexPerModelContextEnabled()) throw new Error("当前宿主未启用会话上下文设置");
        // Save outside the turn queue. Only a new turn may validate and reload the native thread.
        const storage = window.localStorage;
        const key = codexThreadContextOverrideKey(threadId, model);
        const now = Date.now();
        if (value === null) storage.removeItem(key);
        else storage.setItem(key, `${value}:${now}`);
        codexDeferredContexts.delete(threadId);
        pruneCodexThreadContextOverrides(storage, value === null ? null : key, now);
        window.__codexPlusContextRefreshSkipped?.delete(threadId);
        codexPlusEmitExtensionEvent("sessionContext/changed");
        return { status: "deferred" };
      },
    });
  }

  function codexThreadModelRequestState(method, params, result) {
    if (method === "send-cli-request-for-host" && params?.method) {
      return codexThreadModelRequestState(String(params.method), params.params, result);
    }
    const requestMethod = String(method || "");
    // thread/fork 的 params.threadId 是父会话 ID，新分叉会话 ID 只在 result 里（#3615）。
    const threadId = String(
      requestMethod === "thread/fork"
        ? (result?.thread?.id || result?.threadId || "")
        : (params?.threadId || params?.conversationId || result?.thread?.id || result?.threadId || "")
    ).trim();
    const model = String(params?.collaborationMode?.settings?.model
      || params?.model || result?.model || result?.thread?.model || "").trim();
    return { requestMethod, threadId, model };
  }

  function codexThreadContextSignature(config) {
    // 路由别名交给原生 turn/start。热重注入时不能信任旧版未确认卸载就写下的签名。
    return JSON.stringify(["native", config.model_context_window, config.model_auto_compact_token_limit]);
  }

  // 强制刷新失败（如桥接迟回超时，#3137）时，只有成功快照与当前供应商、目录指纹完全一致才退回它；
  // 设置未加载、快照归属不明、换过供应商或改过目录配置，一律返回原失败，绝不混用别家的目录。
  function codexModelCatalogSnapshotAfterFailure(failure) {
    const snapshot = codexModelCatalog;
    if (failure?.status !== "failed" || snapshot === failure || snapshot?.status !== "ok"
        || !codexPlusBackendSettingsLoaded) return failure;
    const identity = codexModelCatalogRuntime.catalogIdentity;
    if (!identity || identity !== codexModelCatalogIdentity(codexPlusBackendSettings)) return failure;
    sendCodexPlusDiagnostic("model_catalog_snapshot_fallback", { message: String(failure.message || "") });
    return snapshot;
  }

  async function codexThreadRuntimeContext(params, useThreadOverride = false, allowFreshCache = false, choice = null) {
    const { threadId, model } = codexThreadModelRequestState("", params);
    let catalog = null;
    // turn/start 热路径：目录 10 秒内已刷新且归属指纹未变、目标模型已在运行时目录中，
    // 直接复用内存快照（或合并同指纹在途请求），避免切模型后发送前再阻塞一次 /codex-model-catalog IPC。
    if (allowFreshCache && typeof codexPlusBackendSettingsLoaded !== "undefined" && codexPlusBackendSettingsLoaded === true) {
      const currentIdentity = typeof codexModelCatalogIdentity === "function"
        ? codexModelCatalogIdentity(codexPlusBackendSettings) : "";
      if (currentIdentity && typeof codexModelCatalogRuntime === "object" && codexModelCatalogRuntime) {
        const freshEnough = typeof codexModelCatalogLoadedAt === "number"
          && codexModelCatalogLoadedAt > 0 && Date.now() - codexModelCatalogLoadedAt < 10000;
        const snapshot = codexModelCatalog;
        const requestedModel = model || snapshot?.model || "";
        if (freshEnough && snapshot?.status === "ok" && snapshot.runtimeContext?.status === "ok"
            && codexModelCatalogRuntime.catalogIdentity === currentIdentity
            && requestedModel && Object.hasOwn(snapshot.runtimeContext.models || {}, requestedModel)) {
          catalog = snapshot;
        } else if (typeof codexModelCatalogPromise !== "undefined" && codexModelCatalogPromise
            && codexModelCatalogRuntime.inFlightIdentity === currentIdentity) {
          catalog = codexModelCatalogSnapshotAfterFailure(await codexModelCatalogPromise);
        }
      }
    }
    if (!catalog) {
      catalog = codexModelCatalogSnapshotAfterFailure(
        await loadCodexModelCatalog(true, codexBridgePreparationReadTimeoutMs));
    }
    const runtime = catalog.runtimeContext;
    if (!runtime && catalog.status === "failed") {
      throw new Error(catalog.message || "读取上下文配置失败，请稍后重新发送");
    }
    if (!runtime) return null;
    if (runtime.status !== "ok") throw new Error(runtime.message || "读取上下文配置失败，请稍后重新发送");
    const homeTokens = choice && choice === codexHomeContext && choice.model === model ? choice.tokens : null;
    return codexThreadContextFromCatalog(runtime, useThreadOverride ? threadId : "", model || catalog.model, homeTokens);
  }

  const codexColdResumeContexts = new WeakMap();

  function codexThreadContextConfig(config, context) {
    // 原生只在加载线程时读取卸载延迟。最后一个订阅退出且线程空闲后即可卸载，
    // 否则下次改窗口要等默认的 60 秒；热 resume 时再传此项已无效。
    return { thread_unload_delay_secs: 0, ...config, ...context.config };
  }

  async function prepareCodexThreadContextStart(method, params, hostId, originalSendRequest = null, composerStart = false) {
    if (hostId !== "local" || !codexPerModelContextEnabled()) return params;
    if (method === "send-cli-request-for-host" && params?.method) {
      const nestedSend = typeof originalSendRequest === "function"
        ? (nestedMethod, nestedParams, nestedOptions) => originalSendRequest(
          method,
          { ...params, method: nestedMethod, params: nestedParams },
          nestedOptions,
        )
        : null;
      const nested = await prepareCodexThreadContextStart(String(params.method), params.params,
        modelResponseHostId(params, hostId), nestedSend);
      return nested === params.params ? params : { ...params, params: nested };
    }
    if (["thread/start", "thread/fork"].includes(method)) {
      // 原生继承分支禁止同时传 config；其父会话已持有上下文快照。
      if (method === "thread/fork" && params?.experimentalPredictionMode === true) return params;
      const choice = composerStart && method === "thread/start" && !params?.ephemeral
        ? codexHomeContextForStart() : null;
      const context = await codexThreadRuntimeContext(params, false, false, choice);
      if (!context) return params;
      const prepared = { ...params, config: codexThreadContextConfig(params.config, context) };
      if (choice && context.override !== null) codexHomeContextStarts.set(prepared, choice);
      return prepared;
    }
    // #3555：重启后用户点开旧会话，原生先发不带 config 的冷 thread/resume 把线程加载成 idle；
    // 若未在冷打开时一并写入上下文配置，随后的首轮发送（尤其在未观测到 tokenUsage 或有会话覆盖时）
    // 会被迫 thread/unsubscribe 并等待 60 秒空闲卸载。这里在确认线程为 notLoaded 时直接随冷 resume 注入。
    if (method === "thread/resume" && typeof originalSendRequest === "function"
        && !params?.excludeTurns && !params?.config?.model_context_window) {
      const { threadId } = codexThreadModelRequestState(method, params);
      if (!threadId) return params;
      try {
        const read = await originalSendRequest(
          "thread/read",
          { threadId, includeTurns: false },
          codexManagedSessionRecoveryOptions(),
        );
        if (read?.thread?.status?.type !== "notLoaded" || read?.thread?.ephemeral === true) return params;
        // 切走后原生线程可能已经卸载，旧签名不能代表本次打开的配置。
        window.__codexPlusThreadContexts?.delete(threadId);
        window.__codexPlusContextRefreshSkipped?.delete(threadId);
        const modelHint = String(params?.model || read?.thread?.model || "").trim();
        const context = await codexThreadRuntimeContext(
          modelHint ? { ...params, threadId, model: modelHint } : { ...params, threadId },
          true,
        );
        if (!context) return params;
        const nextParams = { ...params, config: codexThreadContextConfig(params.config, context) };
        codexColdResumeContexts.set(nextParams, {
          threadId,
          model: context.model,
          signature: context.signature,
        });
        return nextParams;
      } catch {
        return params;
      }
    }
    return params;
  }

  // #3837：Codex 26.1201+ 打开已有会话经 capnweb RPC 走 resumeConversation（外层参数不透传 config），
  // 若不提前以带 context.config + thread_unload_delay_secs: 0 的冷 thread/resume 加载，首轮发送时
  // refreshCodexThreadModelBeforeTurn 会被迫 thread/unsubscribe 并等待 60 秒空闲卸载。
  async function preloadCodexThreadColdContext(params, hostId, originalSendRequest) {
    if (hostId !== "local" || !codexPerModelContextEnabled()
        || typeof originalSendRequest !== "function"
        || params?.excludeTurns || params?.config?.model_context_window) return false;
    const { threadId } = codexThreadModelRequestState("thread/resume", params);
    if (!threadId) return false;
    try {
      const recoveryOptions = codexManagedSessionRecoveryOptions();
      const read = await originalSendRequest(
        "thread/read",
        { threadId, includeTurns: false },
        recoveryOptions,
      );
      if (read?.thread?.status?.type !== "notLoaded" || read?.thread?.ephemeral === true) return false;
      const managed = typeof codexManagedSessionConnection === "function" && !!codexManagedSessionConnection();
      const providerSyncEnabled = typeof codexPlusBackendSettings !== "undefined"
        && !!codexPlusBackendSettings.providerSyncEnabled;
      const targetProvider = typeof codexRemoteSessionTargetProvider === "function"
        ? codexRemoteSessionTargetProvider() : "";
      const sourceProvider = String(read?.thread?.modelProvider || "").trim();
      // 未开供应商同步且线程归属其他供应商时，不越过原生 modelProviderMismatch 提示强行加载。
      if (!providerSyncEnabled && !managed && targetProvider && sourceProvider && sourceProvider !== targetProvider) {
        return false;
      }
      window.__codexPlusThreadContexts?.delete(threadId);
      window.__codexPlusContextRefreshSkipped?.delete(threadId);
      const modelHint = String(params?.model || read?.thread?.model || "").trim();
      const context = await codexThreadRuntimeContext(
        modelHint ? { ...params, threadId, model: modelHint } : { ...params, threadId },
        true,
      );
      if (!context) return false;
      // 不注入 model / modelProvider（受管聚合连接除外），保留 rollout 持久化模型与推理设置。
      let resumeParams = {
        threadId,
        excludeTurns: true,
        config: codexThreadContextConfig(params?.config, context),
      };
      if (managed && typeof applyCodexManagedSessionConnection === "function") {
        resumeParams = applyCodexManagedSessionConnection("thread/resume", resumeParams, hostId);
      }
      codexColdResumeContexts.set(resumeParams, {
        threadId,
        model: context.model,
        signature: context.signature,
      });
      const resumed = await originalSendRequest("thread/resume", resumeParams, recoveryOptions);
      noteCodexThreadRuntimeContext("thread/resume", resumeParams, resumed, hostId);
      return true;
    } catch (error) {
      if (typeof sendCodexPlusDiagnostic === "function") {
        sendCodexPlusDiagnostic("thread_cold_context_preload_failed", {
          threadId,
          errorMessage: String(error?.message || error),
        });
      }
      return false;
    }
  }

  function noteCodexThreadRuntimeContext(method, params, result, hostId) {
    if (hostId !== "local") return;
    if (method === "send-cli-request-for-host" && params?.method) {
      return noteCodexThreadRuntimeContext(String(params.method), params.params, result,
        modelResponseHostId(params, hostId));
    }
    if (method === "thread/resume") {
      const cold = params ? codexColdResumeContexts.get(params) : null;
      if (!cold) return;
      codexColdResumeContexts.delete(params);
      const actualModel = String(result?.model || result?.thread?.model || "").trim();
      if (actualModel && actualModel !== cold.model) return;
      const contexts = window.__codexPlusThreadContexts ||= new Map();
      contexts.set(cold.threadId, cold.signature);
      window.__codexPlusContextRefreshSkipped?.delete(cold.threadId);
      if (contexts.size > 256) contexts.delete(contexts.keys().next().value);
      return;
    }
    const state = codexThreadModelRequestState(method, params, result);
    if (!state.threadId || !["thread/start", "thread/fork"].includes(method)) return;
    const contexts = window.__codexPlusThreadContexts ||= new Map();
    if (method === "thread/fork" && params?.experimentalPredictionMode === true) {
      const parentId = String(params?.threadId || params?.conversationId || "").trim();
      const inherited = parentId ? contexts.get(parentId) : undefined;
      if (!inherited) return;
      contexts.set(state.threadId, inherited);
      window.__codexPlusContextRefreshSkipped?.delete(state.threadId);
      if (contexts.size > 256) contexts.delete(contexts.keys().next().value);
      return;
    }
    if (!params?.config?.model_context_window) return;
    if (method === "thread/start" && result?.thread?.id && state.threadId !== result.thread.id) return;
    const choice = codexHomeContextStarts.get(params);
    if (choice && method === "thread/start" && choice.model === state.model) {
      codexHomeContextStarts.delete(params);
      if (choice === codexHomeContext) codexHomeContext = null;
      try {
        const key = codexThreadContextOverrideKey(state.threadId, choice.model);
        const now = Date.now();
        window.localStorage.setItem(key, `${choice.tokens}:${now}`);
        pruneCodexThreadContextOverrides(window.localStorage, key, now);
        codexPlusEmitExtensionEvent("sessionContext/changed");
      } catch {
        sendCodexPlusDiagnostic("thread_model_context_save_failed", { threadId: state.threadId });
      }
    }
    const config = {
      model_context_window: params.config.model_context_window,
      model_auto_compact_token_limit: params.config.model_auto_compact_token_limit,
    };
    contexts.set(state.threadId, codexThreadContextSignature(config));
    window.__codexPlusContextRefreshSkipped?.delete(state.threadId);
    if (contexts.size > 256) contexts.delete(contexts.keys().next().value);
  }

  // 上下文刷新卸载等待上限：无手动覆盖时刷新仅作优化，快轮询短等即放行；有覆盖时尽快给出准确提示。
  const codexContextUnloadWaitOptions = (hasOverride) => ({
    timeoutMs: window.__codexPlusContextUnloadTimeoutMs ?? (hasOverride ? 5000 : 1200),
    pollMs: window.__codexPlusContextUnloadPollMs ?? 50,
    maxPollMs: window.__codexPlusContextUnloadPollMs ?? 200,
  });
  // 已加载会话一次卸载超时后，说明服务端/桌面端仍持有该会话（如 60s 空闲延迟或其它订阅者），
  // 同一打开期内再切到别的模型也不必重复触发 unsubscribe + 等待，待自然卸载（notLoaded）后自动清除。
  const codexContextUnloadBlockedMarker = "__unload_blocked__";

  // turn/start 省略模型时沿用该会话的选择。已加载会话以只读的热 resume 为准，
  // 未加载会话只读磁盘摘要；无法确认模型就让原生处理，不用目录默认值覆盖它。
  async function readCodexImplicitTurnModel(threadId, send, options) {
    const read = await send("thread/read", { threadId, includeTurns: false }, options);
    const status = read?.thread?.status?.type;
    if (read?.thread?.id && read.thread.id !== threadId) return null;
    if (read?.thread?.ephemeral || !["idle", "systemError", "notLoaded"].includes(status)) return null;
    if (status === "notLoaded") return { read, model: codexThreadModelRequestState("", null, read).model };
    const turns = await send("thread/turns/list", { threadId, limit: 1, itemsView: "notLoaded" }, options);
    if (!turns?.data?.length) return null;
    const current = await send("thread/resume", { threadId, excludeTurns: true }, options);
    if (current?.thread?.id && current.thread.id !== threadId) return null;
    if (!["idle", "systemError"].includes(current?.thread?.status?.type)) return null;
    const model = codexThreadModelRequestState("", null, current).model
      || codexThreadModelRequestState("", null, read).model;
    return { read, turns, current, model };
  }

  async function refreshCodexThreadModelBeforeTurn(client, originalSendRequest, method, params, options) {
    if (method === "send-cli-request-for-host" && params?.method) {
      if ([params.hostId, params.host_id].some((host) => typeof host === "string" && host !== "local")) return null;
      return refreshCodexThreadModelBeforeTurn(client,
        (nestedMethod, nestedParams, nestedOptions) => originalSendRequest(method,
          { ...params, method: nestedMethod, params: nestedParams }, nestedOptions),
        String(params.method), params.params, options);
    }
    if (String(method || "") !== "turn/start" || client.hostId !== "local"
        || !codexPerModelContextEnabled()) return null;
    const { threadId, model } = codexThreadModelRequestState(method, params);
    if (!threadId) return null;
    // 读隐式模型期间也要持有会话锁，避免另一轮刷新先卸载并改掉这份快照的归属。
    const pending = window.__codexPlusContextRefreshPending ||= new Set();
    if (window.__codexPlusConnectionRecoveryPending?.has(threadId) || pending.has(threadId)) {
      throw new Error("此会话正在检查连接，请稍后重新发送");
    }
    pending.add(threadId);
    try {
      return await refreshCodexThreadContextForModel(threadId, model, originalSendRequest, params, options);
    } finally {
      pending.delete(threadId);
    }
  }

  async function refreshCodexThreadContextForModel(threadId, model, originalSendRequest, params, options) {
    const recoveryOptions = codexManagedSessionRecoveryOptions(options);
    let inherited;
    if (!model) {
      try {
        inherited = await readCodexImplicitTurnModel(threadId, originalSendRequest, recoveryOptions);
      } catch (error) {
        sendCodexPlusDiagnostic("thread_model_context_refresh_failed", {
          threadId, continued: true, reason: "read_model", errorName: error?.name || "",
        });
        return false;
      }
      if (!inherited?.model) return null;
    }
    const context = await codexThreadRuntimeContext(inherited ? { ...params, model: inherited.model } : params, true, true);
    if (!context) return null;
    const hasOverride = context.override !== null;
    const contexts = window.__codexPlusThreadContexts ||= new Map();
    const observed = window.__codexPlusObservedContextWindows;
    const observedWindow = observed?.get(threadId);
    const attempts = window.__codexPlusContextRefreshAttempts ||= new Map();
    const skipped = window.__codexPlusContextRefreshSkipped ||= new Map();
    const mismatch = observedWindow !== undefined && context.effectiveWindow !== undefined
      && observedWindow !== context.effectiveWindow;
    const target = mismatch ? JSON.stringify([context.signature, context.effectiveWindow]) : null;
    const skipKey = target || context.signature;
    if (observedWindow === context.effectiveWindow && observedWindow !== undefined) {
      attempts.delete(threadId);
      skipped.delete(threadId);
    }
    // 重启或重注入后内存缓存为空，但已观测到该会话当前有效窗口与目录默认值一致且无会话覆盖时，
    // 无需再触发 thread/unsubscribe 卸载重载（Codex 26.1201+ 空闲卸载会等待 60 秒）。
    if (!hasOverride && !contexts.has(threadId)
        && observedWindow !== undefined && observedWindow === context.effectiveWindow) {
      codexDeferredContexts.delete(threadId);
      contexts.set(threadId, context.signature);
      skipped.delete(threadId);
      if (contexts.size > 256) contexts.delete(contexts.keys().next().value);
      return null;
    }
    // 原生进程可能缓存了旧模型比例。相同目标只为实际差异额外恢复一次。
    const needsRefresh = contexts.get(threadId) !== context.signature
      || (mismatch && attempts.get(threadId) !== target);
    if (!needsRefresh) {
      codexDeferredContexts.delete(threadId);
      return null;
    }
    if (window.__codexPlusConnectionRecoveryPending?.has(threadId)) {
      throw new Error("此会话正在检查连接，请稍后重新发送");
    }
    const _ctxL = (zh, en) => (typeof codexPlusL === "function" ? codexPlusL(zh, en) : zh);
    let needsResubscribe = false;
    let loadedBeforeRefresh = false;
    let resumeParams;
    const restoreSubscription = async () => {
      if (!needsResubscribe) return;
      needsResubscribe = false;
      try {
        const restore = typeof originalSendRequest.restore === "function"
          ? originalSendRequest.restore
          : (request, requestOptions) => originalSendRequest("thread/resume", request, requestOptions);
        // 已加载的会话会忽略这些参数；如果会话已经卸载，必须沿用刚才核对过的供应商和连接，不能退回旧供应商。
        let restoreParams = { threadId, excludeTurns: true };
        if (resumeParams?.modelProvider) restoreParams.modelProvider = resumeParams.modelProvider;
        restoreParams = applyCodexManagedSessionConnection("thread/resume", restoreParams, "local");
        return await restore(restoreParams, recoveryOptions);
      } catch (restoreError) {
        sendCodexPlusDiagnostic("thread_model_context_resubscribe_failed", {
          threadId,
          errorName: restoreError?.name || "",
          errorMessage: restoreError?.message || String(restoreError),
        });
      }
    };
    try {
      const read = inherited?.read || await originalSendRequest("thread/read", { threadId, includeTurns: false }, recoveryOptions);
      // 侧边聊天是 ephemeral 分叉：没有 rollout、不能卸载恢复，上下文已在分叉时写入（#3041）。
      if (read.thread?.ephemeral === true) {
        if (hasOverride) throw new Error("临时会话不能应用自定义上下文窗口，请先恢复默认");
        contexts.set(threadId, context.signature);
        skipped.delete(threadId);
        if (mismatch) attempts.set(threadId, target);
        return null;
      }
      loadedBeforeRefresh = read.thread.status.type !== "notLoaded";
      // 同一已加载会话此前在无手动覆盖下刷新失败或卸载被占用时，后续发送（含再切其它模型）
      // 不再重复卸载等待；会话自然卸载（notLoaded）后清掉标记，走下方冷恢复路径立即用上新配置。
      if (hasOverride && loadedBeforeRefresh && codexDeferredContexts.get(threadId) === context.signature) return false;
      const skippedEntry = skipped.get(threadId);
      if (!hasOverride && loadedBeforeRefresh
          && (skippedEntry === skipKey || skippedEntry === codexContextUnloadBlockedMarker)) {
        return false;
      }
      if (!loadedBeforeRefresh) {
        skipped.delete(threadId);
      }
      if (hasOverride) {
        // The on-disk catalog may be newer than the native process. Its unknown-model fallback
        // has a fixed window ceiling, so even a cold resume cannot apply this override.
        let cursor = null;
        do {
          const page = await originalSendRequest("model/list", { cursor, includeHidden: true }, recoveryOptions);
          const nativeModels = codexPlusModelCollectionSnapshots.get(page.data)?.original ?? page.data;
          if (nativeModels.some((item) => item.model === context.model)) break;
          cursor = page.nextCursor;
          if (!cursor) {
            throw new Error(_ctxL(
              "Codex 当前进程尚未加载此模型的上下文配置。请重启 Codex 后再应用或发送",
              "This Codex process has not loaded the context configuration for this model yet. Please restart Codex before applying or sending.",
            ));
          }
        } while (cursor);
      }
      if (!needsRefresh) return null;
      if (!["idle", "notLoaded", "systemError"].includes(read.thread.status.type)) {
        if (!hasOverride) {
          sendCodexPlusDiagnostic("thread_model_context_refresh_deferred", { threadId, reason: "active" });
          return false;
        }
        throw new Error(_ctxL(
          "请先等待当前回复结束，再应用上下文配置",
          "Please wait for the current response to finish before applying the context configuration",
        ));
      }
      // 新建线程的 rollout 要到首轮才写入；仅路径存在不代表可以卸载恢复。
      const turns = inherited?.turns || await originalSendRequest("thread/turns/list",
        { threadId, limit: 1, itemsView: "notLoaded" }, recoveryOptions);
      // 还没有历史的新线程不能卸载恢复。Codex 26.1106 起侧边聊天用 attachToSource 分叉、不再标 ephemeral（#3062），
      // 拦下发送会让侧聊完全不可用：放行原生首轮，不记签名，等有了历史后的下一次发送再应用上下文配置。
      if (turns.data.length === 0) {
        if (context.override !== null) {
          if (typeof showToast === "function") showToast(_ctxL(
            "首条消息沿用原窗口，下一轮再尝试应用新窗口。",
            "Using the original window for the first message. Will retry on the next turn.",
          ), { type: "warn" });
        }
        sendCodexPlusDiagnostic("thread_model_context_refresh_deferred", { threadId, reason: "no_history" });
        return context.override === null ? null : false;
      }
      if (read.thread.status.type === "notLoaded") {
        // 线程尚未加载：直接带 context.config 冷 resume，避免先无参加载再 thread/unsubscribe 等待 60 秒空闲卸载。
        resumeParams = codexThreadReloadParams(threadId, read.thread, { ...params, model: context.model });
        if (read.thread?.modelProvider) resumeParams.modelProvider = read.thread.modelProvider;
        resumeParams.config = codexThreadContextConfig(resumeParams.config, context);
        resumeParams = applyCodexRemoteSessionProviderOverride("thread/resume", resumeParams);
        resumeParams = applyCodexManagedSessionConnection("thread/resume", resumeParams, "local");
        contexts.delete(threadId);
      } else {
        const current = inherited?.current || await originalSendRequest("thread/resume", { threadId, excludeTurns: true }, recoveryOptions);
        if (current?.thread?.id !== threadId) throw new Error("无法确认当前会话，请稍后重试");
        if (!["idle", "systemError"].includes(current.thread.status.type)) {
          if (!hasOverride) {
            sendCodexPlusDiagnostic("thread_model_context_refresh_deferred", { threadId, reason: "active" });
            return false;
          }
          throw new Error(_ctxL(
            "请先等待当前回复结束，再应用上下文配置",
            "Please wait for the current response to finish before applying the context configuration",
          ));
        }
        resumeParams = codexThreadReloadParams(threadId, current, { ...params, model: context.model });
        resumeParams.modelProvider = current.modelProvider;
        resumeParams.config = codexThreadContextConfig(resumeParams.config, context);
        resumeParams = applyCodexRemoteSessionProviderOverride("thread/resume", resumeParams);
        resumeParams = applyCodexManagedSessionConnection("thread/resume", resumeParams, "local");
        contexts.delete(threadId);
        // 发出 unsubscribe 即标记需恢复订阅；后续任一步失败都必须重新订阅，防止界面卡在「正在发送」。
        needsResubscribe = true;
        await originalSendRequest("thread/unsubscribe", { threadId }, recoveryOptions);
        // Unsubscribe only drops this connection's subscription. A warm resume ignores config overrides.
        const waitOptions = codexContextUnloadWaitOptions(hasOverride);
        const unloadDeadline = Date.now() + waitOptions.timeoutMs;
        let pollDelay = waitOptions.pollMs;
        let unloaded = false;
        for (;;) {
          let cursor = null;
          let stillLoaded = false;
          do {
            const loaded = await originalSendRequest("thread/loaded/list", cursor ? { cursor } : {}, recoveryOptions);
            if (!Array.isArray(loaded?.data)) {
              const invalidListError = new Error(_ctxL(
                "Codex 还没有释放此会话，自定义上下文暂时不能生效。请重启 Codex 后再发送，或把上下文恢复默认",
                "Codex has not released this conversation yet, so the custom context cannot take effect. Restart Codex before sending, or reset the context to default.",
              ));
              invalidListError.code = "INVALID_LOADED_LIST";
              throw invalidListError;
            }
            stillLoaded = loaded.data.includes(threadId);
            cursor = loaded.nextCursor;
          } while (!stillLoaded && cursor && Date.now() < unloadDeadline);
          if (!stillLoaded && !cursor) {
            unloaded = true;
            break;
          }
          if (Date.now() >= unloadDeadline) break;
          await new Promise((resolve) => setTimeout(resolve, pollDelay));
          pollDelay = Math.min(waitOptions.maxPollMs ?? waitOptions.pollMs, pollDelay + 50);
        }
        if (!unloaded) {
          if (hasOverride) {
            const restored = await restoreSubscription();
            if (restored?.thread?.id === threadId && ["idle", "systemError"].includes(restored.thread.status?.type)
                && (!current.modelProvider || current.modelProvider === restored.modelProvider)) {
              codexDeferredContexts.set(threadId, context.signature);
              if (codexDeferredContexts.size > 256) codexDeferredContexts.delete(codexDeferredContexts.keys().next().value);
              sendCodexPlusDiagnostic("thread_model_context_refresh_deferred", { threadId, reason: "CONTEXT_UNLOAD_TIMEOUT" });
              return false;
            }
            throw new Error(_ctxL("无法确认会话已恢复，请稍后重试", "Could not verify the restored subscription. Please retry."));
          }
          const unloadError = new Error(_ctxL(
            "Codex 还没有释放此会话，自定义上下文暂时不能生效。请重启 Codex 后再发送，或把上下文恢复默认",
            "Codex has not released this conversation yet, so the custom context cannot take effect. Restart Codex before sending, or reset the context to default.",
          ));
          unloadError.code = "CONTEXT_UNLOAD_TIMEOUT";
          throw unloadError;
        }
      }
      const resumed = await resumeCodexThreadAfterUnload(originalSendRequest, resumeParams, recoveryOptions, options?.signal);
      needsResubscribe = false;
      if (!["idle", "systemError"].includes(resumed.thread.status.type)) {
        if (!hasOverride) {
          sendCodexPlusDiagnostic("thread_model_context_refresh_failed", {
            threadId,
            hasOverride: false,
            continued: true,
            reason: "resumed_not_idle",
            errorName: "",
            errorMessage: "resumed thread status is not idle",
          });
          return false;
        }
        throw new Error(_ctxL(
          "会话已开始其他回复，请等待结束后重新发送",
          "Another response has started in this conversation. Wait for it to finish before resending",
        ));
      }
      codexDeferredContexts.delete(threadId);
      contexts.set(threadId, context.signature);
      skipped.delete(threadId);
      if (contexts.size > 256) contexts.delete(contexts.keys().next().value);
      if (mismatch) attempts.set(threadId, target);
      else attempts.delete(threadId);
      if (observedWindow !== undefined && observed.get(threadId) === observedWindow) observed.delete(threadId);
      sendCodexPlusDiagnostic("thread_model_context_refreshed", { threadId, model: context.model });
      return true;
    } catch (error) {
      await restoreSubscription();
      if (!hasOverride) {
        // 无手动覆盖时刷新仅作优化：任何步骤失败都放行原生发送，用当前已加载配置继续。
        // 若卸载超时，按线程级标记免去后续再切模型时重复等待，待线程自然卸载后自动恢复。
        if (loadedBeforeRefresh) {
          skipped.set(
            threadId,
            error?.code === "CONTEXT_UNLOAD_TIMEOUT" ? codexContextUnloadBlockedMarker : skipKey,
          );
          if (skipped.size > 256) skipped.delete(skipped.keys().next().value);
        }
        sendCodexPlusDiagnostic("thread_model_context_refresh_failed", {
          threadId,
          hasOverride: false,
          continued: true,
          reason: error?.code || "refresh_error",
          errorName: error?.name || "",
          errorMessage: error?.message || String(error),
        });
        return false;
      }
      sendCodexPlusDiagnostic("thread_model_context_refresh_failed", {
        threadId,
        hasOverride: true,
        continued: false,
        reason: error?.code || "refresh_error",
        errorName: error?.name || "",
        errorMessage: error?.message || String(error),
      });
      throw error;
    } finally {
      if (attempts.size > 256) attempts.delete(attempts.keys().next().value);
      if (skipped.size > 256) skipped.delete(skipped.keys().next().value);
    }
  }

  function patchAppServerModelRequestClient(client) {
    if (!client || typeof client.sendRequest !== "function") return false;
    registerNativeHostClient(client);
    try {
      if (!Object.isExtensible(client)) return false;
      for (const key of [
        "__codexPlusModelRequestPatch",
        "__codexPlusModelOriginalSendRequest",
        "__codexPlusThreadModels",
        "__codexPlusServiceTierOriginalPrewarmThreadStart",
        "sendRequest",
        "prewarmThreadStart",
      ]) {
        const descriptor = Object.getOwnPropertyDescriptor(client, key);
        if (descriptor && descriptor.writable === false && typeof descriptor.set !== "function") return false;
      }
    } catch {
      return false;
    }
    if (client.__codexPlusModelRequestPatch === codexAppServerModelRequestPatchVersion) return true;
    const originalSendRequest = (client.__codexPlusModelOriginalSendRequest || client.sendRequest).bind(client);
    client.__codexPlusModelOriginalSendRequest = originalSendRequest;
    client.__codexPlusThreadModels = client.__codexPlusThreadModels || new Map();
    client.sendRequest = async function codexPlusModelPatchedSendRequest(method, params, options, ...rest) {
      const managed = codexPlusPluginNativeInterceptClient(method, params, options,
        (nextOptions) => originalSendRequest(method, params, nextOptions, ...rest), client.hostId);
      if (managed) return await managed;
      const requestMethod = appServerModelRequestMethod(String(method || ""), params);
      if (requestMethod === "account/logout"
          && typeof codexPlusInterceptManagedLogout === "function"
          && codexPlusInterceptManagedLogout("rpc")) {
        return {};
      }
      let providerRefreshFailed = false;
      const managedAggregateTurn = requestMethod === "turn/start"
        && client.hostId === "local" && !!codexManagedSessionConnection();
      if (codexRemoteSessionProviderRequestMethod(requestMethod)
          && codexRemoteSessionProviderPatchEnabled()
          && window.__codexSessionDeleteBridge
          && !managedAggregateTurn) {
        const settingsLoaded = await loadBackendSettingsState(codexAppServerPreparationTimeoutMs);
        providerRefreshFailed = !settingsLoaded;
        if (providerRefreshFailed) {
          sendCodexPlusDiagnostic("remote_session_provider_refresh_failed", {});
        }
      } else if (codexRemoteSessionProviderRequestMethod(requestMethod)
          && codexRemoteSessionProviderOverrideEnabled()
          && !codexRemoteSessionTargetProvider()) {
        providerRefreshFailed = (await loadCodexModelCatalog())?.status === "failed";
      }
      const providerParams = providerRefreshFailed
        ? params
        : applyCodexRemoteSessionProviderOverride(requestMethod, params);
      const resumeParams = await prepareCodexPureApiResume(String(method || ""), providerParams, client.hostId,
        providerRefreshFailed, originalSendRequest, options?.__codexPlusProviderResume, client);
      const connectionParams = await prepareCodexManagedSessionConnection(String(method || ""),
        resumeParams, client.hostId, originalSendRequest);
      const nextParams = await prepareCodexThreadContextStart(String(method || ""), connectionParams, client.hostId, originalSendRequest);
      const gatewayGeneration = await prepareCodexGatewayReconnect(String(method || ""), nextParams, client.hostId, originalSendRequest);
      const modelContextRefresh = await refreshCodexThreadModelBeforeTurn(
        client,
        originalSendRequest,
        method,
        nextParams,
        options
      );
      const managedTurn = await sendCodexManagedSessionTurn(client, originalSendRequest,
        String(method || ""), nextParams, options, modelContextRefresh);
      if (managedTurn) return managedTurn.result;
      const result = await sendAppServerRequestThroughExchange(client, method, nextParams,
        () => originalSendRequest(method, nextParams, options, ...rest));
      noteCodexGatewayThreadStart(String(method || ""), nextParams, result, client.hostId, gatewayGeneration);
      verifyCodexPureApiResumeResult(String(method || ""), nextParams, result, client.hostId);
      noteCodexManagedSessionStart(String(method || ""), nextParams, result, client.hostId);
      noteCodexThreadRuntimeContext(String(method || ""), nextParams, result, client.hostId);
      const threadState = codexThreadModelRequestState(String(method || ""), nextParams, result);
      if (modelContextRefresh !== false && threadState.threadId && threadState.model
          && ["thread/start", "thread/resume", "turn/start"].includes(threadState.requestMethod)) {
        client.__codexPlusThreadModels.set(threadState.threadId, threadState.model);
      }
      if (!codexPlusModelUnlockEnabled() || !["list-models-for-host", "model/list"].includes(requestMethod)) return result;
      if (!codexPlusModelNames().length) await loadCodexModelCatalog();
      return patchAppServerModelResult(requestMethod, result, modelResponseHostId(params, client), nextParams);
    };
    if (typeof client.prewarmThreadStart === "function") {
      const originalPrewarmThreadStart = (client.__codexPlusServiceTierOriginalPrewarmThreadStart
        || client.prewarmThreadStart).bind(client);
      client.__codexPlusServiceTierOriginalPrewarmThreadStart = originalPrewarmThreadStart;
      client.prewarmThreadStart = async function codexPlusServiceTierPrewarmThreadStart(params, options) {
        return await prewarmCodexManagedSession(client, originalPrewarmThreadStart, params, options);
      };
    }
    // #3036：只记录栈溢出，不改行为。
    if (typeof codexPlusTraceStackOverflow === "function") codexPlusTraceStackOverflow(client, "sendRequest", "client.sendRequest");
    if (typeof codexPlusTraceStackOverflow === "function") codexPlusTraceStackOverflow(client, "prewarmThreadStart", "client.prewarmThreadStart");
    client.__codexPlusModelRequestPatch = codexAppServerModelRequestPatchVersion;
    return true;
  }

  /**
   * `codex/exchange` 中间件链：包住一次发往 app-server 的请求。值是 `{ method, params, hostId, send }`，
   * 中间件用 `next({ ...exchange, send: 新的 send })` 在原请求前后做事（内置拓展「侧聊保存」就挂在这里），
   * 链尾调用最终的 send。没有中间件时直接发，不多一层 Promise。
   * 内核分片还没初始化（页面早期、只抽前面分片的测试）时读中间件表会落进暂时性死区，按没有中间件处理。
   */
  async function sendAppServerRequestThroughExchange(client, method, params, send) {
    let wanted = false;
    try {
      wanted = codexPlusExtensionInterceptors.has("codex/exchange");
    } catch {}
    if (!wanted) return send();
    const exchange = await codexPlusRunWaterfall("codex/exchange", { method, params, hostId: client.hostId, send });
    return typeof exchange?.send === "function" ? exchange.send() : send();
  }

  // issue #2177：Codex 26.908 把 AppServerRequestClient 类藏进模块闭包且不再导出，
  // 渲染层扫描在新版上永远 not_found，直接改写 dispatcher 又会撞上不可写的 RPC stub。
  // 改为两段式接管：这里先用纯文本定位算出 sendRequest 的断点坐标（按 UTF-16 计数，
  // 与 V8 断点坐标语义一致），launcher 侧 bridge.rs 再用 CDP Debugger 按坐标下条件断点，
  // 命中时把类构造器挂到 window.__codexPlusAppServerClientClass，随后对原型套用与
  // 实例版完全一致的请求补丁。断点条件 `!window.__codexPlusAppServerClientClass`
  // 保证页面重载后自动重新捕获，且每次页面生命周期内只暂停一次。
    function locateCodexAppServerClientBreakpoint(text) {
    if (typeof text !== "string" || !text) return null;
    const markerIdx = text.indexOf(codexAppServerClientCaptureMarker);
    if (markerIdx < 0) return null;
    const anchorIdx = text.lastIndexOf(codexAppServerClientCaptureAnchor, markerIdx);
    if (anchorIdx < 0 || markerIdx - anchorIdx > 220) return null;
    const braceIdx = text.indexOf("{", anchorIdx);
    if (braceIdx < 0) return null;
    let lineNumber = 0;
    let lastNewline = -1;
    for (let i = 0; i < braceIdx; i++) {
      if (text.charCodeAt(i) === 10) {
        lineNumber += 1;
        lastNewline = i;
      }
    }
    return { lineNumber, columnNumber: braceIdx - lastNewline - 1 };
  }

  // issue #2399：抓取目标不能再按 asset 文件名前缀写死。Codex 26.930 把
  // AppServerRequestClient 从 `app-initial-*.js` 搬到了 `app-shared-*.js`，
  // 按前缀找资产必然 anchor_missing，模型白名单解锁在整条 app-server 路径上失效。
  // 加一项前缀只治当前这一版，下次改名又会失灵，所以改成**按内容找类定义**：
  // 遍历已加载的 app asset，谁包含 marker 文本谁就是目标，两代产物都能覆盖。
  // 排序只做「可能的更靠前」的启发式，不影响正确性；命中全靠文本匹配。
  const codexAppServerClientBundleHints = ["app-shared-", "app-initial-", "app-main-", "chatg"];
  const codexAppServerClientAssetFetchLimit = 24;

  // 已经拉过全文、确认不含类定义的资产。重试时只看新出现的候选，
  // 不会因为多试几轮就把同一批大文件反复 fetch（#1960 / #2330 的教训）。
  const codexAppServerClientCheckedUrls = new Set();

  function codexAppServerClientAssetCandidateUrls() {
    const urls = codexAppAssetCandidateUrls().filter((url) => !codexAppServerClientCheckedUrls.has(url));
    const rank = (url) => {
      const name = (url.split("/").pop() || "").toLowerCase();
      const hint = codexAppServerClientBundleHints.findIndex((part) => name.includes(part));
      return hint < 0 ? codexAppServerClientBundleHints.length : hint;
    };
    // 按「像主 bundle」在前、体积（URL 长度做代理）大的在前排序，再截断。
    // 全量 fetch 所有 app asset 会重蹈 #1960 的覆辙，所以限制尝试数量。
    return urls
      .slice()
      .sort((left, right) => rank(left) - rank(right) || right.length - left.length)
      .slice(0, codexAppServerClientAssetFetchLimit);
  }

  // 返回 { url, location }；找不到返回 null。diagnostics 由调用方按命中/未命中归类。
  async function locateCodexAppServerClientInAssets() {
    const urls = codexAppServerClientAssetCandidateUrls();
    if (urls.length === 0) return { urls, hit: null };
    // 先走廉价的 asset loader（有 30s 失败冷却与重试上限），脚本里已经内联了
    // asset 名时能直接命中，省掉整轮 fetch；不可用就退回到全量文本匹配。
    const hinted = resolveCodexAppServerClientHintedUrl();
    const ordered = hinted && !codexAppServerClientCheckedUrls.has(hinted)
      ? [hinted, ...urls.filter((url) => url !== hinted)]
      : urls;
    for (const url of ordered) {
      try {
        const text = await fetch(url).then((response) => response.ok ? response.text() : "");
        if (!text) continue;
        const location = locateCodexAppServerClientBreakpoint(text);
        if (location) return { urls, hit: { url, location } };
        codexAppServerClientCheckedUrls.add(url);
      } catch {
        // 单个 asset 拉取失败不影响其余候选，继续下一个；没记成已检查，下一轮还会再试。
      }
    }
    return { urls, hit: null };
  }

  // 兼容旧路径：asset 名确实内联在入口脚本里时，用 loader 的缓存直接拿到 URL，
  // 不必为了它把所有 asset 拉一遍。找不到就返回空串，交给内容匹配兜底。
  function resolveCodexAppServerClientHintedUrl() {
    for (const prefix of codexAppServerClientBundleHints) {
      const url = codexAppAssetUrl(prefix);
      if (url) return url;
    }
    return "";
  }

  // 定位常常跑在类所在的资产「可见」之前：Codex 26.10xx 由 app-main 静态 import app-initial，
  // 开了 Fast 时 import map 又把它指向 Blob，资源记录里没有原 URL（缓冲区 250 条也早就满了），
  // 要等 Fast 模块执行完置上 __codexPlusNativeFastCompiled 才能拿到。之前首轮只看到 5 个候选、
  // 报 anchor_missing 后本页再也不试，launcher 等不到坐标就放弃捕获，依赖原型补丁的功能全部失效。
  // 所以未命中时按退避重试；总时长控制在 launcher 90s 的坐标等待窗口之内。
  const codexAppServerClientCaptureRetryDelaysMs = [1000, 2000, 4000, 8000, 15000, 15000, 15000];
  let codexAppServerClientCaptureStarted = false;
  let codexAppServerClientCaptureAttempts = 0;
  async function installCodexAppServerClientCapture() {
    if (codexAppServerClientCaptureStarted || window.__codexPlusAppServerClientCapture) return;
    codexAppServerClientCaptureStarted = true;
    codexAppServerClientCaptureAttempts += 1;
    try {
      if (typeof fetch !== "function") return;
      const { urls, hit } = await locateCodexAppServerClientInAssets();
      if (!hit) {
        const retryDelay = codexAppServerClientCaptureRetryDelaysMs[codexAppServerClientCaptureAttempts - 1];
        if (retryDelay !== undefined) {
          window.setTimeout(() => {
            codexAppServerClientCaptureStarted = false;
            void installCodexAppServerClientCapture().catch(() => {});
          }, retryDelay);
          return;
        }
        // 区分「一个候选资产都没有」和「有资产但没有类定义」：
        // 前者是页面还没加载完，后者才是 Codex 真的改了产物形状。
        sendCodexPlusDiagnostic("app_server_client_capture_locate_failed", {
          reason: urls.length === 0 && codexAppServerClientCheckedUrls.size === 0 ? "asset_url_missing" : "anchor_missing",
          candidateCount: urls.length,
          checkedCount: codexAppServerClientCheckedUrls.size,
          attempts: codexAppServerClientCaptureAttempts,
        });
        return;
      }
      const urlRegex = hit.url.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
      window.__codexPlusAppServerClientCapture = { urlRegex, ...hit.location };
      sendCodexPlusDiagnostic("app_server_client_capture_located", {
        lineNumber: hit.location.lineNumber,
        columnNumber: hit.location.columnNumber,
        asset: (hit.url.split("/").pop() || "").split("?")[0],
        attempts: codexAppServerClientCaptureAttempts,
      });
    } catch (error) {
      codexAppServerClientCaptureStarted = false;
      sendCodexPlusDiagnostic("app_server_client_capture_locate_failed", {
        errorName: error?.name || "",
        errorMessage: error?.message || String(error),
      });
    }
  }

    function installCodexAppServerClientPrototypePatch() {
    if (window.__codexPlusAppServerClientPrototypePatchInstalled === codexAppServerModelRequestPatchVersion) return true;
    const wanted = codexPlusModelUnlockEnabled()
      || codexPluginMarketplacePatchEnabled()
      || (codexPlusBackendSettingsLoaded
        && (codexRemoteSessionProviderPatchEnabled() || codexPlusBackendSettings.providerSyncEnabled))
      || codexPlusSettings().sessionDelete || codexPlusSettings().sideChatSave
      || (typeof codexPlusExtensionWantsRequestMiddleware === "function" && codexPlusExtensionWantsRequestMiddleware());
    if (!wanted) return false;
    const klass = window.__codexPlusAppServerClientClass;
    if (!klass || typeof klass !== "function" || !klass.prototype) return false;
    const proto = klass.prototype;
    if (proto.__codexPlusModelRequestPatch === codexAppServerModelRequestPatchVersion) {
      window.__codexPlusAppServerClientPrototypePatchInstalled = codexAppServerModelRequestPatchVersion;
      return true;
    }
    try {
      const descriptor = Object.getOwnPropertyDescriptor(proto, "sendRequest");
      if (!descriptor || descriptor.writable === false) {
        sendCodexPlusDiagnostic("app_server_client_prototype_patch_skipped", {});
        window.__codexPlusAppServerClientPrototypePatchInstalled = codexAppServerModelRequestPatchVersion;
        return false;
      }
    } catch {
      window.__codexPlusAppServerClientPrototypePatchInstalled = codexAppServerModelRequestPatchVersion;
      return false;
    }
    const originalSendRequest = proto.__codexPlusModelOriginalSendRequest || proto.sendRequest;
    proto.__codexPlusModelOriginalSendRequest = originalSendRequest;
    proto.__codexPlusThreadModels = proto.__codexPlusThreadModels || new Map();
    proto.sendRequest = async function codexPlusModelPatchedSendRequest(method, params, options, ...rest) {
      const client = this;
      registerNativeHostClient(client);
      const managed = codexPlusPluginNativeInterceptClient(method, params, options,
        (nextOptions) => originalSendRequest.call(client, method, params, nextOptions, ...rest), client.hostId);
      if (managed) return await managed;
      const requestMethod = appServerModelRequestMethod(String(method || ""), params);
      if (requestMethod === "account/logout"
          && typeof codexPlusInterceptManagedLogout === "function"
          && codexPlusInterceptManagedLogout("rpc")) {
        return {};
      }
      let providerRefreshFailed = false;
      const managedAggregateTurn = requestMethod === "turn/start"
        && client.hostId === "local" && !!codexManagedSessionConnection();
      if (codexRemoteSessionProviderRequestMethod(requestMethod)
          && codexRemoteSessionProviderPatchEnabled()
          && window.__codexSessionDeleteBridge
          && !managedAggregateTurn) {
        const settingsLoaded = await loadBackendSettingsState(codexAppServerPreparationTimeoutMs);
        providerRefreshFailed = !settingsLoaded;
        if (providerRefreshFailed) {
          sendCodexPlusDiagnostic("remote_session_provider_refresh_failed", {});
        }
      } else if (codexRemoteSessionProviderRequestMethod(requestMethod)
          && codexRemoteSessionProviderOverrideEnabled()
          && !codexRemoteSessionTargetProvider()) {
        providerRefreshFailed = (await loadCodexModelCatalog())?.status === "failed";
      }
      const providerParams = providerRefreshFailed
        ? params
        : applyCodexRemoteSessionProviderOverride(requestMethod, params);
      const resumeParams = await prepareCodexPureApiResume(String(method || ""), providerParams, client.hostId,
        providerRefreshFailed, originalSendRequest.bind(client), options?.__codexPlusProviderResume, client);
      // 拓展的 codex/request 中间件不在这里跑：新版 Codex 的部分请求（如 turn/start）绕过 sendRequest，
      // 直接 enqueueRequest → createRequest，所以统一挂在下面的 createRequest 上，每个请求只经过一次。
      const connectionParams = await prepareCodexManagedSessionConnection(String(method || ""),
        resumeParams, client.hostId, originalSendRequest.bind(client));
      const nextParams = await prepareCodexThreadContextStart(String(method || ""), connectionParams, client.hostId, originalSendRequest.bind(client));
      const gatewayGeneration = await prepareCodexGatewayReconnect(String(method || ""), nextParams, client.hostId, originalSendRequest.bind(client));
      const modelContextRefresh = await refreshCodexThreadModelBeforeTurn(
        client,
        originalSendRequest.bind(client),
        method,
        nextParams,
        options
      );
      const managedTurn = await sendCodexManagedSessionTurn(client, originalSendRequest.bind(client),
        String(method || ""), nextParams, options, modelContextRefresh);
      if (managedTurn) return managedTurn.result;
      const result = await sendAppServerRequestThroughExchange(client, method, nextParams,
        () => originalSendRequest.call(client, method, nextParams, options, ...rest));
      noteCodexGatewayThreadStart(String(method || ""), nextParams, result, client.hostId, gatewayGeneration);
      verifyCodexPureApiResumeResult(String(method || ""), nextParams, result, client.hostId);
      noteCodexManagedSessionStart(String(method || ""), nextParams, result, client.hostId);
      noteCodexThreadRuntimeContext(String(method || ""), nextParams, result, client.hostId);
      const threadState = codexThreadModelRequestState(String(method || ""), nextParams, result);
      if (modelContextRefresh !== false && threadState.threadId && threadState.model
          && ["thread/start", "thread/resume", "turn/start"].includes(threadState.requestMethod)) {
        client.__codexPlusThreadModels.set(threadState.threadId, threadState.model);
      }
      if (!codexPlusModelUnlockEnabled() || !["list-models-for-host", "model/list"].includes(requestMethod)) return result;
      if (!codexPlusModelNames().length) await loadCodexModelCatalog();
      return patchAppServerModelResult(requestMethod, result, modelResponseHostId(params, client), nextParams);
    };
    // 所有请求最终都经 createRequest(method, params, options) 组装：拓展的 codex/request 中间件挂在这里。
    // createRequest 是同步的，与 codex/request 的契约一致（中间件同步返回，返回 Promise 视为出错并放行）。
    if (typeof proto.createRequest === "function") {
      const originalCreateRequest = proto.__codexPlusOriginalCreateRequest || proto.createRequest;
      proto.__codexPlusOriginalCreateRequest = originalCreateRequest;
      proto.createRequest = function codexPlusPatchedCreateRequest(method, params, ...rest) {
        let nextParams = params;
        if (typeof codexPlusExtensionWantsRequestMiddleware === "function" && codexPlusExtensionWantsRequestMiddleware()
            && typeof codexPlusApplyExtensionRequestMiddleware === "function") {
          nextParams = codexPlusApplyExtensionRequestMiddleware(String(method || ""), params);
        }
        return originalCreateRequest.call(this, method, nextParams, ...rest);
      };
    }
    if (typeof proto.prewarmThreadStart === "function") {
      const originalPrewarmThreadStart = proto.__codexPlusServiceTierOriginalPrewarmThreadStart
        || proto.prewarmThreadStart;
      proto.__codexPlusServiceTierOriginalPrewarmThreadStart = originalPrewarmThreadStart;
      proto.prewarmThreadStart = async function codexPlusServiceTierPrewarmThreadStart(params, options) {
        return await prewarmCodexManagedSession(this, originalPrewarmThreadStart.bind(this), params, options);
      };
    }
    // #3036：只记录栈溢出，不改行为。
    if (typeof codexPlusTraceStackOverflow === "function") codexPlusTraceStackOverflow(proto, "sendRequest", "prototype.sendRequest");
    if (typeof codexPlusTraceStackOverflow === "function") codexPlusTraceStackOverflow(proto, "prewarmThreadStart", "prototype.prewarmThreadStart");
    proto.__codexPlusModelRequestPatch = codexAppServerModelRequestPatchVersion;
    window.__codexPlusAppServerClientPrototypePatchInstalled = codexAppServerModelRequestPatchVersion;
    sendCodexPlusDiagnostic("app_server_client_prototype_patch_installed", {});
    return true;
  }

  const appServerModelRequestPatchMaxMisses = 8;
  const appServerModelRequestPatchMaxRetryDelayMs = 30000;
  let appServerModelRequestPatchMissCount = 0;
  let appServerModelRequestPatchDisabled = false;
  let appServerModelRequestPatchPromise = null;
  let appServerModelRequestPatchRetryTimer = 0;
  let appServerModelRequestPatchRetryDelayMs = 250;

  function scheduleAppServerModelRequestPatchRetry() {
    if (!codexRemoteSessionProviderPatchEnabled()
        && !(codexPlusBackendSettingsLoaded && codexPlusBackendSettings.providerSyncEnabled)) return;
    if (appServerModelRequestPatchRetryTimer) return;
    // issue #2256/#2255：固定 250ms 重试在 Codex 改 asset 命名后变成每秒 4 轮的全量
    // rescan（每轮 fetch 全部 app asset）。改为指数退避， miss 计满后由熔断停掉。
    appServerModelRequestPatchRetryTimer = window.setTimeout(() => {
      appServerModelRequestPatchRetryTimer = 0;
      installAppServerModelRequestPatch();
    }, appServerModelRequestPatchRetryDelayMs);
    appServerModelRequestPatchRetryDelayMs = Math.min(appServerModelRequestPatchRetryDelayMs * 4, appServerModelRequestPatchMaxRetryDelayMs);
  }

  function noteAppServerModelRequestPatchMiss(event, detail) {
    appServerModelRequestPatchMissCount += 1;
    // installAppServerModelRequestPatch() runs on every model-whitelist
    // refresh tick (~120ms). On Codex builds where the app-server module was
    // renamed/removed (e.g. 26.623+, issue #1324) this layer never succeeds
    // and would otherwise emit the same diagnostic on every tick forever.
    // Report the first miss so telemetry still captures the cause, then stay
    // quiet, and finally disable this layer once it is clearly unavailable.
    // This is a graceful fallback: the remaining whitelist layers (Statsig
    // config / React state / response JSON patch) keep injecting the custom
    // models on their own.
    if (appServerModelRequestPatchMissCount === 1) {
      sendCodexPlusDiagnostic(event, detail);
    }
    // issue #2256：provider 重试路径以前在这里提前 return，绕过下面的 maxMisses
    // 熔断，失败变成 250ms 无限重试（每轮全量 rescan 全部 app assets）。
    // 现在两个路径统一计数：先按 maxMisses 熔断，未熔断时再走指数退避重试。
    if (appServerModelRequestPatchMissCount >= appServerModelRequestPatchMaxMisses && !appServerModelRequestPatchDisabled) {
      appServerModelRequestPatchDisabled = true;
      clearTimeout(appServerModelRequestPatchRetryTimer);
      appServerModelRequestPatchRetryTimer = 0;
      sendCodexPlusDiagnostic("model_app_server_request_patch_skipped", {
        misses: appServerModelRequestPatchMissCount,
        lastEvent: event,
      });
      return;
    }
    if (!appServerModelRequestPatchDisabled) {
      scheduleAppServerModelRequestPatchRetry();
    }
  }

  function installAppServerModelRequestPatch() {
    if (window.__codexPlusAppServerModelRequestPatchInstalled === codexAppServerModelRequestPatchVersion) return;
    if (appServerModelRequestPatchDisabled) return;
    if (appServerModelRequestPatchPromise) return;
    const patch = async () => {
      try {
        const { modules, candidates, sources, discovery } = await loadAppServerRequestCandidates();
        if (discovery === "rspack") {
          // rspack 版没有可打补丁的导出实例，由原型补丁接管；只停掉这一层，不算失败、不重试。
          appServerModelRequestPatchDisabled = true;
          sendCodexPlusDiagnostic("model_app_server_request_patch_skipped", { reason: "rspack_prototype_patch_only" });
          return;
        }
        if (modules.length === 0) {
          noteAppServerModelRequestPatchMiss("model_app_server_request_patch_skipped", {
            reason: "app_server_request_assets_missing",
          });
          return;
        }
        let patchedCount = 0;
        for (const candidate of candidates) {
          if (patchAppServerModelRequestClient(candidate)) patchedCount += 1;
        }
        if (patchedCount > 0) {
          clearTimeout(appServerModelRequestPatchRetryTimer);
          appServerModelRequestPatchRetryTimer = 0;
          appServerModelRequestPatchMissCount = 0;
          appServerModelRequestPatchRetryDelayMs = 250;
          window.__codexPlusAppServerModelRequestPatchInstalled = codexAppServerModelRequestPatchVersion;
          sendCodexPlusDiagnostic("model_app_server_request_patch_installed", {
            moduleCount: modules.length,
            candidateCount: candidates.length,
            patchedCount,
            sources,
            discovery,
          });
        } else {
          noteAppServerModelRequestPatchMiss("model_app_server_request_patch_not_found", {
            moduleCount: modules.length,
            candidateCount: candidates.length,
            sources,
            discovery,
          });
        }
      } catch (error) {
        noteAppServerModelRequestPatchMiss("model_app_server_request_patch_failed", {
          errorName: error?.name || "",
          errorMessage: error?.message || String(error),
        });
      }
    };
    appServerModelRequestPatchPromise = patch().finally(() => {
      appServerModelRequestPatchPromise = null;
    });
    void appServerModelRequestPatchPromise;
  }

  function ensureCodexModelWhitelistInstalls() {
    installCodexThreadGoalForwarding();
    if (codexPerModelContextEnabled()) void installCodexThreadContextObserver();
    const extensionWantsRequests = typeof codexPlusExtensionWantsRequestMiddleware === "function"
      && codexPlusExtensionWantsRequestMiddleware();
    const providerSyncEnabled = codexPlusBackendSettingsLoaded && codexPlusBackendSettings.providerSyncEnabled;
    if (codexPlusModelUnlockEnabled()
        || codexPluginMarketplacePatchEnabled()
        || providerSyncEnabled
        || (codexPlusBackendSettingsLoaded && codexRemoteSessionProviderPatchEnabled())
          || codexPlusSettings().sessionDelete || codexPlusSettings().sideChatSave
          || extensionWantsRequests) {
      installAppServerModelRequestPatch();
      void installCodexAppServerClientCapture().catch(() => {});
    }
    // 供应商同步、网关恢复或拓展需要时，请启动器捕获客户端类（每页一次）。
    if ((extensionWantsRequests || providerSyncEnabled || codexGatewayRecoveryEnabled())
        && !window.__codexPlusAppServerClientClass && !window.__codexPlusExtensionRequestCaptureAsked) {
      window.__codexPlusExtensionRequestCaptureAsked = true;
      void postJson("/extensions/request-capture", {}).catch(() => {});
    }
    void installDictationSupportPatch();
    if (!codexPlusModelUnlockEnabled()) return;
    installModelJsonResponsePatch();
    patchAppServerModelMessages();
  }

  function runCodexModelWhitelistRefreshPass() {
    if (!codexPlusModelUnlockEnabled() || !codexPlusModelNames().length) return false;
    try {
      syncCodexPlusGroupModelQueries();
      patchStatsigModelWhitelist();
      installAppServerModelRequestPatch();
    } catch (error) {
      window.__codexPlusModelPatchFailures = window.__codexPlusModelPatchFailures || [];
      window.__codexPlusModelPatchFailures.push(String(error?.stack || error));
    }
    return false;
  }

  function scheduleCodexModelWhitelistRefresh(durationMs = 2500) {
    if (!codexPlusModelUnlockEnabled()) return;
    codexModelWhitelistRefreshUntil = Math.max(codexModelWhitelistRefreshUntil, Date.now() + durationMs);
    if (codexModelWhitelistRefreshTimer) return;
    sendCodexPlusDiagnostic("model_whitelist_refresh_scheduled", { durationMs });
    const tick = () => {
      codexModelWhitelistRefreshTimer = 0;
      runCodexModelWhitelistRefreshPass();
      if (Date.now() < codexModelWhitelistRefreshUntil) {
        codexModelWhitelistRefreshTimer = window.setTimeout(tick, 120);
      }
    };
    tick();
  }

  function refreshCodexModelWhitelistFromScan(mutations) {
    ensureCodexModelWhitelistInstalls();
    if (!codexPlusModelNames().length) {
      loadCodexModelCatalog();
      return;
    }
    runCodexModelWhitelistRefreshPass();
  }

  function threadIdVariants(sessionId) {
    if (typeof sessionId !== "string" || !sessionId.trim()) return [];
    const id = sessionId.trim();
    const bareId = id.startsWith("local:") ? id.slice("local:".length) : id;
    return uniqueValues([id, bareId, `local:${bareId}`]);
  }

  function sessionKey(sessionId) {
    const variants = threadIdVariants(sessionId);
    const bareId = variants.find((id) => !id.startsWith("local:"));
    return bareId || variants[0] || "";
  }

  function uuidV7TimestampMs(sessionId) {
    const id = sessionKey(sessionId).replaceAll("-", "");
    if (!/^[0-9a-fA-F]{12}/.test(id)) return 0;
    const timestamp = Number.parseInt(id.slice(0, 12), 16);
    return Number.isFinite(timestamp) ? timestamp : 0;
  }
