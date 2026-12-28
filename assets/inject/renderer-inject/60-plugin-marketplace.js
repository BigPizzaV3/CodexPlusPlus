  // 结构式匹配 `<arr>.filter(p => !<list>.includes(p.name))`：
  // list 标识符每版都换名，写死会失效（历史写死过 "!t.includes(e.name)"）。
  // 必须锚定 filter 箭头形态且箭头参数与 `.name` 的宿主同名，
  // 否则会误伤 bundle 里 `!w4.includes(t.name)` 这类与插件无关的守卫（实测存在）。
  const codexPluginHiddenFilterSourcePattern =
    /filter\s*\(\s*([A-Za-z_$][\w$]*)\s*=>\s*!\s*[A-Za-z_$][\w$]*\s*\.includes\s*\(\s*\1\s*\.name\s*\)/;

  function isCodexPluginMarketplaceHiddenFilter(callback, sample, filtered = null) {
    if (!Array.isArray(sample) || sample.length === 0 || typeof callback !== "function") return false;
    if (!sample.some((marketplace) => codexPluginOfficialMarketplaceName(marketplace?.name))) return false;
    const source = codexPluginFilterCallbackSource(callback);
    if (!source) return false;
    if (!codexPluginHiddenFilterSourcePattern.test(source)) return false;
    return sample.some((marketplace) => codexPluginOfficialMarketplaceName(marketplace?.name)
      && (Array.isArray(filtered) ? !filtered.includes(marketplace) : !callback(marketplace)));
  }

  function installPluginBuildFlavorFilterPatch() {
    if (window.__codexPluginBuildFlavorFilterPatch === codexPluginMarketplaceUnlockVersion) return;
    if (!codexPluginMarketplacePatchEnabled()) return;
    const originalFilter = Array.prototype.__codexPluginBuildFlavorOriginalFilter || Array.prototype.filter;
    if (!Array.prototype.__codexPluginBuildFlavorOriginalFilter) {
      Object.defineProperty(Array.prototype, "__codexPluginBuildFlavorOriginalFilter", {
        value: originalFilter,
        configurable: true,
        writable: true,
      });
    }
    if (Array.prototype.filter.__codexPluginBuildFlavorPatched === codexPluginMarketplaceUnlockVersion) {
      window.__codexPluginBuildFlavorFilterPatch = codexPluginMarketplaceUnlockVersion;
      return;
    }
    const patchedFilter = function codexPluginBuildFlavorFilterPatch(callback, thisArg) {
      const filtered = originalFilter.call(this, callback, thisArg);
      if (filtered.length === this.length) return filtered;
      if (isCodexPluginBuildFlavorFilter(callback, this, filtered)) {
        sendCodexPlusDiagnostic("plugin_build_flavor_filter_bypassed", { pluginCount: this.length });
        return Array.from(this);
      }
      if (isCodexPluginMarketplaceHiddenFilter(callback, this, filtered)) {
        sendCodexPlusDiagnostic("plugin_marketplace_hidden_filter_bypassed", { marketplaceCount: this.length });
        return Array.from(this);
      }
      if (isCodexPluginFeaturedFilter(callback, this, filtered)) {
        sendCodexPlusDiagnostic("plugin_featured_filter_bypassed", { featuredCount: this.length });
        return Array.from(this);
      }
      return filtered;
    };
    patchedFilter.__codexPluginBuildFlavorPatched = codexPluginMarketplaceUnlockVersion;
    Array.prototype.filter = patchedFilter;
    window.__codexPluginBuildFlavorFilterPatch = codexPluginMarketplaceUnlockVersion;
    sendCodexPlusDiagnostic("plugin_build_flavor_filter_patch_installed", {});
  }

  function restorePluginMarketplaceRequestParams(params, method = "") {
    if (!params || typeof params !== "object") return params;
    let next = params;
    if (Array.isArray(params.marketplaceKinds)) {
      const nextKinds = params.marketplaceKinds.map((kind) => {
        if (kind === "remote:openai-curated") return "openai-curated";
        return restorePluginMarketplaceName(kind);
      });
      next = { ...next, marketplaceKinds: Array.from(new Set(nextKinds)) };
    }
    if (method === "install-plugin") {
      next = next === params ? { ...params } : { ...next };
      if (next.remoteMarketplaceName) next.remoteMarketplaceName = restorePluginMarketplaceName(next.remoteMarketplaceName);
      if (typeof next.marketplacePath === "string" && next.marketplacePath.startsWith("remote:")) {
        const remoteMarketplaceName = next.marketplacePath.slice("remote:".length);
        delete next.marketplacePath;
        next.remoteMarketplaceName = restorePluginMarketplaceName(remoteMarketplaceName);
      }
    }
    return next;
  }

  function patchPluginMarketplaceResult(method, result) {
    if (method !== "list-plugins") return result;
    let patchedCount = 0;
    try {
      const pluginMarketplaceCounts = {};
      if (Array.isArray(result?.marketplaces)) {
        result.marketplaces.forEach((marketplace) => {
          if (Array.isArray(marketplace?.plugins)) {
            marketplace.plugins.forEach((plugin) => {
              const name = plugin?.marketplaceName || marketplace?.name || "";
              if (name) pluginMarketplaceCounts[name] = (pluginMarketplaceCounts[name] || 0) + 1;
            });
          }
          if (patchPluginMarketplaceObject(marketplace)) patchedCount += 1;
        });
        sendCodexPlusDiagnostic("plugin_marketplace_response_debug", {
          marketplaces: result.marketplaces.map((marketplace) => ({
            name: marketplace?.name || "",
            path: marketplace?.path || null,
            displayName: marketplace?.displayName || marketplace?.interface?.displayName || null,
            pluginCount: Array.isArray(marketplace?.plugins) ? marketplace.plugins.length : null,
            remoteMarketplaceName: marketplace?.remoteMarketplaceName || null,
          })),
          pluginMarketplaceCounts,
        });
      }
      if (patchedCount > 0) {
        sendCodexPlusDiagnostic("plugin_marketplace_response_expanded", { patchedCount });
      }
    } catch (error) {
      sendCodexPlusDiagnostic("plugin_marketplace_response_patch_failed", {
        errorName: error?.name || "",
        errorMessage: error?.message || String(error),
      });
    }
    return result;
  }

  function pluginMarketplaceErrorText(value, visited = new WeakSet(), depth = 0) {
    if (typeof value === "string") return value;
    if (!value || typeof value !== "object" || depth > 4 || visited.has(value)) return "";
    visited.add(value);
    const parts = [];
    for (const key of ["message", "error", "detail", "cause", "data", "response"]) {
      const text = pluginMarketplaceErrorText(value[key], visited, depth + 1);
      if (text) parts.push(text);
    }
    return parts.join(" ");
  }

  function pluginMarketplaceRemoteAuthError(value) {
    const text = pluginMarketplaceErrorText(value).toLowerCase();
    return text.includes("chatgpt authentication required for remote plugin catalog") && text.includes("api key auth is not supported");
  }

  function pluginMarketplaceRemoteUnavailableError(value) {
    const text = pluginMarketplaceErrorText(value).toLowerCase();
    if (!text) return false;
    if (pluginMarketplaceRemoteAuthError(value)) return true;
    // 纯 API 模式没有 ChatGPT 会话时，Codex 仍会预热 featured 插件目录。
    // 该远程请求超时会被上游错误提升为全局 connection-failed；插件目录应局部降级，
    // 不能阻断已经连通的本地 helper、供应商和主模型请求（issue #2598）。
    const isFeaturedWarmup = text.includes("failed to warm featured plugin ids cache")
      || text.includes("/backend-api/plugins/featured");
    const isRemotePluginSync = text.includes("remote installed plugin bundle sync")
      || text.includes("remote plugin catalog");
    const isNetworkFailure = text.includes("timeout")
      || text.includes("timed out")
      || text.includes("error sending request")
      || text.includes("network")
      || text.includes("connection");
    return (isFeaturedWarmup || isRemotePluginSync) && isNetworkFailure;
  }

  const codexPluginRemoteAuthRetryMs = 60_000;

  function clearPluginMarketplaceRemoteCatalogUnavailable() {
    delete window.__codexPluginMarketplaceRemoteCatalogUnavailable;
    delete window.__codexPluginMarketplaceRemoteCatalogRejectedAt;
  }

  function pluginMarketplaceRemoteCatalogUnavailable() {
    if (window.__codexPluginMarketplaceRemoteCatalogUnavailable !== true) return false;
    const now = Date.now();
    const rejectedAt = window.__codexPluginMarketplaceRemoteCatalogRejectedAt;
    // 兼容旧注入留下的标记；只暂时降级，下次浏览可重新验证登录态。
    if (!Number.isFinite(rejectedAt)) {
      window.__codexPluginMarketplaceRemoteCatalogRejectedAt = now;
      return true;
    }
    if (now < rejectedAt || now - rejectedAt >= codexPluginRemoteAuthRetryMs) {
      clearPluginMarketplaceRemoteCatalogUnavailable();
      return false;
    }
    return true;
  }

  function markPluginMarketplaceRemoteCatalogUnavailable(error) {
    window.__codexPluginMarketplaceRemoteCatalogUnavailable = true;
    window.__codexPluginMarketplaceRemoteCatalogRejectedAt = Date.now();
    sendCodexPlusDiagnostic("plugin_marketplace_remote_auth_fallback", {
      errorMessage: pluginMarketplaceErrorText(error),
      rememberedCwdCount: Array.isArray(window.__codexPluginMarketplaceLastCwds)
        ? window.__codexPluginMarketplaceLastCwds.length
        : 0,
    });
  }

  function pluginMarketplaceFallbackResult() {
    return patchPluginMarketplaceResult("list-plugins", {
      marketplaces: [],
      marketplaceLoadErrors: [],
      featuredPluginIds: [],
    });
  }

  function localPluginMarketplaceFallbackResult() {
    return pluginMarketplaceFallbackResult();
  }

  function remoteOnlyPluginMarketplaceFallbackResult() {
    return pluginMarketplaceFallbackResult();
  }

  function patchPluginMarketplaceRequestClient(client) {
    if (!client || typeof client.sendRequest !== "function") return false;
    if (client.__codexPluginMarketplaceUnlockPatch === codexPluginMarketplaceUnlockVersion) return true;
    const originalSendRequest = client.__codexPluginMarketplaceOriginalSendRequest || client.sendRequest.bind(client);
    client.__codexPluginMarketplaceOriginalSendRequest = originalSendRequest;
    client.sendRequest = async function codexPluginMarketplacePatchedSendRequest(method, params, options) {
      const managed = codexPlusPluginNativeInterceptClient(method, params, options,
        (nextOptions) => originalSendRequest(method, params, nextOptions), client.hostId);
      if (managed) return await managed;
      const requestMethod = appServerModelRequestMethod(String(method || ""), params);
      const restoredRequestParams = restorePluginMarketplaceRequestParams(params, requestMethod);
      const requestProfile = pluginMarketplaceRequestProfile(restoredRequestParams);
      const requestParams = patchPluginMarketplaceRequestParams(requestMethod, restoredRequestParams);
      if (requestMethod === "install-plugin") {
        sendCodexPlusDiagnostic("plugin_install_request_debug", {
          method: String(method || ""),
          requestMethod,
          originalMarketplacePath: params?.marketplacePath || null,
          originalRemoteMarketplaceName: params?.remoteMarketplaceName || null,
          originalPluginName: params?.pluginName || null,
          requestMarketplacePath: requestParams?.marketplacePath || null,
          requestRemoteMarketplaceName: requestParams?.remoteMarketplaceName || null,
          requestPluginName: requestParams?.pluginName || null,
        });
      }
      try {
        const result = await originalSendRequest(method, requestParams, options);
        return patchPluginMarketplaceResult(requestMethod, result);
      } catch (error) {
        if (requestMethod === "list-plugins" && pluginMarketplaceRemoteUnavailableError(error)) {
          markPluginMarketplaceRemoteCatalogUnavailable(error);
          return requestProfile.remoteOnly
            ? remoteOnlyPluginMarketplaceFallbackResult()
            : localPluginMarketplaceFallbackResult();
        }
        if (requestMethod === "install-plugin") {
          sendCodexPlusDiagnostic("plugin_install_request_failed", {
            method: String(method || ""),
            requestMethod,
            requestMarketplacePath: requestParams?.marketplacePath || null,
            requestRemoteMarketplaceName: requestParams?.remoteMarketplaceName || null,
            requestPluginName: requestParams?.pluginName || null,
            errorName: error?.name || "",
            errorMessage: error?.message || String(error),
          });
        }
        throw error;
      }
    };
    if (typeof codexPlusTraceStackOverflow === "function") codexPlusTraceStackOverflow(client, "sendRequest", "plugin.sendRequest");
    client.__codexPluginMarketplaceUnlockPatch = codexPluginMarketplaceUnlockVersion;
    return true;
  }

  function patchPluginMarketplaceRequestMessage(message) {
    if (!message || typeof message !== "object") return message;
    if (message.type === "fetch" && typeof message.url === "string") {
      const requestMethod = appServerModelRequestMethod(message.url, message.body);
      if (requestMethod !== "list-plugins" && requestMethod !== "install-plugin") return message;
      let requestBody = message.body;
      let params = null;
      if (typeof requestBody === "string" && requestBody.trim()) {
        try {
          params = JSON.parse(requestBody);
        } catch {
          params = null;
        }
      } else if (requestBody && typeof requestBody === "object") {
        params = requestBody;
      }
      const restoredRequestParams = restorePluginMarketplaceRequestParams(params, requestMethod);
      const requestProfile = pluginMarketplaceRequestProfile(restoredRequestParams);
      const requestParams = patchPluginMarketplaceRequestParams(requestMethod, restoredRequestParams);
      if (requestMethod === "list-plugins" && message.requestId != null) {
        window.__codexPluginMarketplaceFetchRequestIds = window.__codexPluginMarketplaceFetchRequestIds || new Set();
        const requestId = String(message.requestId);
        window.__codexPluginMarketplaceFetchRequestIds.add(requestId);
        window.__codexPluginMarketplaceFetchRequestProfiles = window.__codexPluginMarketplaceFetchRequestProfiles || new Map();
        window.__codexPluginMarketplaceFetchRequestProfiles.set(requestId, requestProfile);
      }
      if (requestParams === params) return message;
      if (requestMethod === "install-plugin") {
        sendCodexPlusDiagnostic("plugin_install_request_debug", {
          method: message.url,
          requestMethod,
          originalMarketplacePath: params?.marketplacePath || null,
          originalRemoteMarketplaceName: params?.remoteMarketplaceName || null,
          originalPluginName: params?.pluginName || null,
          requestMarketplacePath: requestParams?.marketplacePath || null,
          requestRemoteMarketplaceName: requestParams?.remoteMarketplaceName || null,
          requestPluginName: requestParams?.pluginName || null,
        });
      }
      return {
        ...message,
        body: typeof requestBody === "string" ? JSON.stringify(requestParams) : requestParams,
      };
    }
    if (message.type === "mcp-request" && message.request && typeof message.request === "object") {
      const requestMethod = appServerModelRequestMethod(String(message.request.method || ""), message.request.params);
      if (requestMethod !== "list-plugins" && requestMethod !== "install-plugin") return message;
      const restoredRequestParams = restorePluginMarketplaceRequestParams(message.request.params, requestMethod);
      const requestProfile = pluginMarketplaceRequestProfile(restoredRequestParams);
      const requestParams = patchPluginMarketplaceRequestParams(requestMethod, restoredRequestParams);
      if (requestMethod === "list-plugins" && message.request.id != null) {
        window.__codexPluginMarketplaceRequestIds = window.__codexPluginMarketplaceRequestIds || new Set();
        const requestId = String(message.request.id);
        window.__codexPluginMarketplaceRequestIds.add(requestId);
        window.__codexPluginMarketplaceRequestProfiles = window.__codexPluginMarketplaceRequestProfiles || new Map();
        window.__codexPluginMarketplaceRequestProfiles.set(requestId, requestProfile);
      }
      if (requestParams === message.request.params) return message;
      if (requestMethod === "install-plugin") {
        sendCodexPlusDiagnostic("plugin_install_request_debug", {
          method: String(message.request.method || ""),
          requestMethod,
          originalMarketplacePath: message.request.params?.marketplacePath || null,
          originalRemoteMarketplaceName: message.request.params?.remoteMarketplaceName || null,
          originalPluginName: message.request.params?.pluginName || null,
          requestMarketplacePath: requestParams?.marketplacePath || null,
          requestRemoteMarketplaceName: requestParams?.remoteMarketplaceName || null,
          requestPluginName: requestParams?.pluginName || null,
        });
      }
      return { ...message, request: { ...message.request, params: requestParams } };
    }
    return message;
  }

  function patchPluginMarketplaceResponseData(data) {
    if (data?.type === "fetch-response") {
      const requestId = data.requestId != null ? String(data.requestId) : "";
      const requestIds = window.__codexPluginMarketplaceFetchRequestIds;
      const requestProfiles = window.__codexPluginMarketplaceFetchRequestProfiles;
      const requestProfile = requestProfiles instanceof Map ? requestProfiles.get(requestId) : null;
      if (requestIds instanceof Set && requestIds.size > 0) {
        if (!requestIds.has(requestId)) return false;
        requestIds.delete(requestId);
      }
      if (requestProfiles instanceof Map) requestProfiles.delete(requestId);
      if (typeof data.bodyJsonString !== "string" || !data.bodyJsonString.trim()) return false;
      try {
        let result = JSON.parse(data.bodyJsonString);
        if (pluginMarketplaceRemoteUnavailableError(result?.error || result)) {
          markPluginMarketplaceRemoteCatalogUnavailable(result?.error || result);
          const fallback = requestProfile?.remoteOnly
            ? remoteOnlyPluginMarketplaceFallbackResult()
            : localPluginMarketplaceFallbackResult();
          if (result && typeof result === "object" && Object.prototype.hasOwnProperty.call(result, "id")) {
            delete result.error;
            result.result = fallback;
          } else {
            result = fallback;
          }
        } else if (result && typeof result === "object") {
          patchPluginMarketplaceResult("list-plugins", result);
          patchPluginMarketplaceResult("list-plugins", result.data);
        }
        data.bodyJsonString = JSON.stringify(result);
        return true;
      } catch (error) {
        sendCodexPlusDiagnostic("plugin_marketplace_fetch_response_patch_failed", {
          errorName: error?.name || "",
          errorMessage: error?.message || String(error),
        });
      }
      return false;
    }
    if (data?.type !== "mcp-response") return false;
    const message = data.message || data.response;
    const method = String(message?.method || data.method || "");
    if (appServerModelRequestMethod(method) === "install-plugin") {
      clearPluginMarketplaceQueryCache();
    }
    const requestId = message?.id != null ? String(message.id) : "";
    const requestIds = window.__codexPluginMarketplaceRequestIds;
    const requestProfiles = window.__codexPluginMarketplaceRequestProfiles;
    const requestProfile = requestProfiles instanceof Map ? requestProfiles.get(requestId) : null;
    if (requestIds instanceof Set && requestIds.size > 0) {
      if (!requestIds.has(requestId)) return false;
      requestIds.delete(requestId);
    }
    if (requestProfiles instanceof Map) requestProfiles.delete(requestId);
    if (pluginMarketplaceRemoteUnavailableError(message?.error)) {
      markPluginMarketplaceRemoteCatalogUnavailable(message.error);
      delete message.error;
      message.result = requestProfile?.remoteOnly
        ? remoteOnlyPluginMarketplaceFallbackResult()
        : localPluginMarketplaceFallbackResult();
      return true;
    }
    const result = message?.result;
    if (!result || typeof result !== "object") return false;
    patchPluginMarketplaceResult("list-plugins", result);
    patchPluginMarketplaceResult("list-plugins", result.data);
    return true;
  }

  if (window.__CODEX_PLUS_TEST_PLUGIN_MARKETPLACE__) {
    window.__codexPlusPluginMarketplaceTest = {
      patchRequestParams: patchPluginMarketplaceRequestParams,
      patchRequestMessage: patchPluginMarketplaceRequestMessage,
      patchResponseData: patchPluginMarketplaceResponseData,
      remoteAuthError: pluginMarketplaceRemoteAuthError,
      remoteUnavailableError: pluginMarketplaceRemoteUnavailableError,
      localFallback: localPluginMarketplaceFallbackResult,
      remoteOnlyFallback: remoteOnlyPluginMarketplaceFallbackResult,
      requestProfile: pluginMarketplaceRequestProfile,
      isBuildFlavorFilter: isCodexPluginBuildFlavorFilter,
      isHiddenMarketplaceFilter: isCodexPluginMarketplaceHiddenFilter,
      setCodexAppVersion: (version) => {
        codexPlusBackendSettings.codexAppVersion = String(version || "");
      },
      remoteCatalogUnavailable: pluginMarketplaceRemoteCatalogUnavailable,
      reset: () => {
        delete window.__codexPluginMarketplaceLastCwds;
        clearPluginMarketplaceRemoteCatalogUnavailable();
        window.__codexPluginMarketplaceRequestIds = new Set();
        window.__codexPluginMarketplaceFetchRequestIds = new Set();
        window.__codexPluginMarketplaceRequestProfiles = new Map();
        window.__codexPluginMarketplaceFetchRequestProfiles = new Map();
      },
    };
    return;
  }

  function clearPluginMarketplaceQueryCache() {
    clearPluginMarketplaceRemoteCatalogUnavailable();
    try {
      // 新版 Codex 不再把 queryClient 挂到 window 上：从 React 树里找（与官方用量共用，找到后缓存）。
      // 插件列表、搜索、详情的查询键都以 `plugins` 开头，按前缀一起失效。
      const explicit = window.__REACT_QUERY_CLIENT__ || window.__codexQueryClient;
      const queryClient = explicit && typeof explicit.invalidateQueries === "function" ? explicit : findCodexQueryClient();
      if (queryClient && typeof queryClient.invalidateQueries === "function") {
        Promise.resolve(queryClient.invalidateQueries({ queryKey: ["plugins"] })).catch(() => {});
      } else if (!window.__codexPlusPluginQueryClientMissingReported) {
        window.__codexPlusPluginQueryClientMissingReported = true;
        sendCodexPlusDiagnostic("plugin_marketplace_query_client_missing", {});
      }
    } catch {
    }
  }

  function installPluginMarketplaceBridgePatch() {
    ensureCodexPlusPluginNativeTransportReinjection();
    if (window.__codexPluginMarketplaceBridgePatch === codexPluginMarketplaceUnlockVersion) return;
    if (!codexPluginMarketplacePatchEnabled()) return;
    installCodexPlusPluginNativeTransportListener();
    installPluginMarketplaceWindowEventPatchOnly();
    const bridge = window.electronBridge;
    if (!bridge || typeof bridge.sendMessageFromView !== "function") {
      sendCodexPlusDiagnostic("plugin_marketplace_bridge_patch_not_found", {});
      return;
    }
    if (!bridge.__codexPluginMarketplaceOriginalSendMessageFromView) {
      bridge.__codexPluginMarketplaceOriginalSendMessageFromView = bridge.sendMessageFromView.bind(bridge);
      bridge.sendMessageFromView = function codexPluginMarketplacePatchedSendMessageFromView(message) {
        if (codexPlusPluginNativeInterceptOutgoing(message)) return Promise.resolve();
        let nextMessage = message;
        try {
          nextMessage = patchPluginMarketplaceRequestMessage(message);
        } catch (error) {
          sendCodexPlusDiagnostic("plugin_marketplace_bridge_request_patch_failed", {
            errorName: error?.name || "",
            errorMessage: error?.message || String(error),
          });
        }
        return bridge.__codexPluginMarketplaceOriginalSendMessageFromView(nextMessage);
      };
    }
    if (typeof codexPlusTraceStackOverflow === "function") codexPlusTraceStackOverflow(bridge, "sendMessageFromView", "bridge.sendMessageFromView");
    bridge.__codexPluginMarketplaceBridgePatch = codexPluginMarketplaceUnlockVersion;
    window.__codexPluginMarketplaceBridgePatch = codexPluginMarketplaceUnlockVersion;
    sendCodexPlusDiagnostic("plugin_marketplace_bridge_patch_installed", {});
  }

  function installPluginMarketplaceWindowEventPatchOnly() {
    if (window.__codexPluginMarketplaceWindowEventPatch === codexPluginMarketplaceUnlockVersion) return;
    if (!codexPluginMarketplacePatchEnabled()) return;
    const originalDispatchEvent = window.__codexPluginMarketplaceOriginalDispatchEvent || window.dispatchEvent;
    if (!window.__codexPluginMarketplaceOriginalDispatchEvent) {
      window.__codexPluginMarketplaceOriginalDispatchEvent = originalDispatchEvent;
      window.dispatchEvent = function patchedCodexPluginMarketplaceDispatchEvent(event) {
        try {
          const detail = event?.detail;
          if (event?.type === "codex-message-from-view" && event.__codexForwardedViaBridge
              && codexPlusPluginNativeSuppressForwarded(detail)) return true;
          if (event?.type === "codex-message-from-view" && !event.__codexForwardedViaBridge
              && codexPlusPluginNativeInterceptOutgoing(detail)) return true;
          if (event?.type === "message" && codexPlusPluginNativeInterceptIncoming(event.data)) return true;
          if (event?.type === "codex-message-from-view" && detail?.type === "mcp-request") {
            const patched = patchPluginMarketplaceRequestMessage(detail);
            if (patched !== detail) {
              Object.keys(detail).forEach((key) => delete detail[key]);
              Object.assign(detail, patched);
            }
          }
          if (event?.type === "message") patchPluginMarketplaceResponseData(event.data);
        } catch (error) {
          sendCodexPlusDiagnostic("plugin_marketplace_dispatch_event_patch_failed", {
            errorName: error?.name || "",
            errorMessage: error?.message || String(error),
          });
        }
        return originalDispatchEvent.call(this, event);
      };
    }
    if (!window.__codexPluginMarketplaceResponseListenerInstalled) {
      window.__codexPluginMarketplaceResponseListenerInstalled = true;
      window.addEventListener("message", (event) => {
        try {
          patchPluginMarketplaceResponseData(event?.data);
        } catch (error) {
          sendCodexPlusDiagnostic("plugin_marketplace_response_message_patch_failed", {
            errorName: error?.name || "",
            errorMessage: error?.message || String(error),
          });
        }
      }, true);
    }
    window.__codexPluginMarketplaceWindowEventPatch = codexPluginMarketplaceUnlockVersion;
  }

  const pluginMarketplaceRequestPatchMaxMisses = 8;
  let pluginMarketplaceRequestPatchMissCount = 0;
  let pluginMarketplaceRequestPatchDisabled = false;
  let pluginMarketplaceRequestPatchPromise = null;

  function notePluginMarketplaceRequestPatchMiss(event, detail) {
    pluginMarketplaceRequestPatchMissCount += 1;
    // 和 installAppServerModelRequestPatch 里那段(issue #1324)是同一类问题,当时只修了 model 那一层。
    // 这个补丁在 scanDeferred() 里每轮都会跑,而早退守卫 __codexPluginMarketplaceUnlockInstalled
    // 只在 patchedCount > 0 时才写入。Codex 侧改名/移除对应 asset 后这层永远成功不了,
    // 守卫就永远不设,于是每轮 scan 都重新把全部 app asset fetch 一遍再跑正则匹配,
    // 而且没有 in-flight 去重,尝试之间还会并发堆叠。
    // 实测空闲状态下 530 次 fetch/秒(单个 asset 最高 265 次/秒),渲染进程 CPU 40%~60% 且持续爬升(issue #1960)。
    // 首次 miss 仍然上报,保证 telemetry 能定位原因,之后噤声;连续失败够多次就停掉这一层。
    // 这是优雅降级:插件市场解锁还有 bridge / window-event 两层补丁各自独立工作。
    if (pluginMarketplaceRequestPatchMissCount === 1) {
      sendCodexPlusDiagnostic(event, detail);
    }
    if (
      pluginMarketplaceRequestPatchMissCount >= pluginMarketplaceRequestPatchMaxMisses
      && !pluginMarketplaceRequestPatchDisabled
    ) {
      pluginMarketplaceRequestPatchDisabled = true;
      sendCodexPlusDiagnostic("plugin_marketplace_request_patch_skipped", {
        misses: pluginMarketplaceRequestPatchMissCount,
        lastEvent: event,
      });
    }
  }

  function installPluginMarketplaceRequestPatch() {
    if (window.__codexPluginMarketplaceUnlockInstalled === codexPluginMarketplaceUnlockVersion) return;
    if (!codexPluginMarketplacePatchEnabled()) return;
    if (pluginMarketplaceRequestPatchDisabled) return;
    // 上一轮还没跑完就不要再起一轮:loadAppServerRequestCandidates() 会把所有 app asset 拉一遍,
    // 没有这道去重时 scan 的频率直接变成并发 fetch 的频率。
    if (pluginMarketplaceRequestPatchPromise) return;
    const patch = async () => {
      try {
        const { modules, candidates, sources, discovery } = await loadAppServerRequestCandidates();
        if (discovery === "rspack") {
          // rspack 版没有可打补丁的导出实例；插件请求改写在原型补丁的 sendRequest 里一并处理。
          pluginMarketplaceRequestPatchDisabled = true;
          return;
        }
        let patchedCount = 0;
        for (const candidate of candidates) {
          if (patchPluginMarketplaceRequestClient(candidate)) patchedCount += 1;
        }
        if (patchedCount > 0) {
          window.__codexPluginMarketplaceUnlockInstalled = codexPluginMarketplaceUnlockVersion;
          pluginMarketplaceRequestPatchMissCount = 0;
          sendCodexPlusDiagnostic("plugin_marketplace_request_patch_installed", {
            moduleCount: modules.length,
            candidateCount: candidates.length,
            patchedCount,
            sources,
            discovery,
          });
        } else {
          notePluginMarketplaceRequestPatchMiss("plugin_marketplace_request_patch_not_found", {
            moduleCount: modules.length,
            candidateCount: candidates.length,
            sources,
            discovery,
          });
        }
      } catch (error) {
        notePluginMarketplaceRequestPatchMiss("plugin_marketplace_request_patch_failed", {
          errorName: error?.name || "",
          errorMessage: error?.message || String(error),
        });
      } finally {
        pluginMarketplaceRequestPatchPromise = null;
      }
    };
    pluginMarketplaceRequestPatchPromise = patch();
  }

  function codexPluginMarketplacePatchEnabled() {
    return codexPlusBackendSettingsLoaded && !!codexPlusSettings().pluginMarketplaceUnlock
      && !globalThis.__codexPlusBuiltinInactive?.has("plugin-market-unlock");
  }

  let cachedSessionRows = [];
  let cachedSessionRowsAt = 0;
  let threadIdBadgeActive = false;

  function sessionRows(forceRefresh = false) {
    const now = Date.now();
    if (!forceRefresh && now - cachedSessionRowsAt < 150) {
      cachedSessionRows = cachedSessionRows.filter((row) => row.isConnected);
      if (cachedSessionRows.length > 0) return cachedSessionRows;
    }

    cachedSessionRows = Array.from(document.querySelectorAll(selectors.sidebarThread));
    cachedSessionRowsAt = now;
    return cachedSessionRows;
  }

  function archivePageHintVisible() {
    if (window.location.href.includes("archive")) return true;
    if (document.querySelector('[data-codex-archive-page-row="true"], [data-codex-archive-delete-all]')) return true;
    const archiveNav = document.querySelector(selectors.archiveNav);
    if (archiveNav?.className?.includes?.("bg-token-list-hover-background")) return true;
    return !!Array.from(document.querySelectorAll("h1, h2, h3")).find((element) => /^(?:已归档对话|Archived threads?)$/i.test((element.textContent || "").trim()));
  }

  function archiveRowFromUnarchiveButton(button) {
    return button.closest('[data-codex-archive-page-row="true"]')
      || button.closest('[role="listitem"], [role="row"]')
      || button.closest(".flex.w-full.items-center.justify-between")
      || button.parentElement;
  }

  function archivedPageRows() {
    if (!archivePageHintVisible()) return [];
    const rows = Array.from(document.querySelectorAll("button")).filter((button) => /^(?:取消归档|Unarchive)$/i.test((button.textContent || "").trim())).map(archiveRowFromUnarchiveButton).filter(Boolean);
    rows.forEach((row) => {
      row.dataset.codexArchivePageRow = "true";
      row.setAttribute("data-codex-archive-page-row", "true");
    });
    return rows;
  }

  function archivedSessionRows() {
    if (!archivePageHintVisible()) return [];
    return sessionRows().filter((row) => row.querySelector('button[aria-label="取消归档对话"], button[aria-label="Unarchive thread" i], button[aria-label="Unarchive" i]') || /取消归档|unarchive/i.test(row.outerHTML));
  }

  function archivedRows() {
    if (!archivePageHintVisible()) return [];
    return [...archivedSessionRows(), ...archivedPageRows()];
  }

  function archivedPageVisible() {
    return archivePageHintVisible() && archivedRows().length > 0;
  }

  function isClientNewThreadId(value) {
    return /^(?:local:)?client-new-thread:/i.test(String(value || "").trim());
  }

  // 26.1215 的侧栏正式行套了 ~20 层 Radix Popover/Slot 包装才到达行组件（y/S/e6/e5/t2/em），
  // 上限放到 36 层并配列表容器边界保护，既覆盖新版组件树，又绝不跨出单行进入列表祖先（#3900）。
  const sidebarRowFiberMaxDepth = 36;

  function isSidebarListContainerProps(props) {
    if (!props || typeof props !== "object") return false;
    return "data-sidebar-archive-list" in props
      || "data-sidebar-nav-list" in props
      || "archiveListId" in props
      || "orderedItemIds" in props
      || "displayedRecentKeys" in props
      || "conversationByKey" in props
      || Array.isArray(props.keys);
  }

  function sidebarRowFiberBindingState(props, rawId) {
    if (!props || typeof props !== "object" || !rawId) return "unscoped";
    const keys = [
      props.dataAttributes?.["data-app-action-sidebar-thread-id"],
      props.sidebarThreadKey,
      props.threadKey,
      props.entry?.key,
    ].filter((value) => typeof value === "string" && value.trim());
    if (!keys.length) return "unscoped";
    return keys.every((value) => value.trim() === rawId) ? "matched" : "mismatch";
  }

  function normalizedCodexThreadUuid(value) {
    const id = String(value || "").trim().replace(/^local:/i, "");
    return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(id) ? id : "";
  }

  function reactConversationIdFromRow(row) {
    const rawId = row.getAttribute("data-app-action-sidebar-thread-id") || "";
    const candidates = new Map();
    let conflict = false;
    let hasPending = false;
    const recordCandidate = (value) => {
      const id = normalizedCodexThreadUuid(value);
      if (!id) return;
      const key = id.toLowerCase();
      if (!candidates.has(key)) candidates.set(key, id);
    };
    // 26.1215 新建成功后行 ID 仍保持 local:client-new-thread:<clientUuid>，但原生 Z.E 会把
    // 真实 conversationId 写入行自身的 data-sidebar-archive-thread-id 属性。
    recordCandidate(row.getAttribute("data-sidebar-archive-thread-id"));

    const fiberKey = Object.getOwnPropertyNames(row).find((key) => key.startsWith("__reactFiber$"));
    let fiber = fiberKey ? row[fiberKey] : null;
    for (let fiberDepth = 0; fiber && fiberDepth < sidebarRowFiberMaxDepth; fiberDepth += 1, fiber = fiber.return) {
      const props = fiber.memoizedProps || fiber.pendingProps;
      if (!props || typeof props !== "object") continue;
      if (isSidebarListContainerProps(props)) break;
      const binding = sidebarRowFiberBindingState(props, rawId);
      if (binding === "mismatch") {
        conflict = true;
        break;
      }
      if (props.pending || (props.entry?.pendingThreadStart && !props.entry?.conversationId)) {
        hasPending = true;
      }
      // 深层（>=16）只接受明确绑定到当前行 rawId 的组件；浅层（<16）继续兼容旧版 Codex 行结构。
      if (fiberDepth >= 16 && binding !== "matched") continue;
      recordCandidate(props.conversationId);
      recordCandidate(props.children?.props?.conversationId);
      recordCandidate(props.dataAttributes?.["data-sidebar-archive-thread-id"]);
      if (props.entry && (!props.entry.key || !rawId || props.entry.key === rawId)) {
        recordCandidate(props.entry.conversationId);
      }
      if (binding === "matched" && typeof props.href === "string"
          && !isClientNewThreadId(props.href)
          && !/(?:^|[=/])(?:local:)?client-new-thread:/i.test(props.href)) {
        const hrefMatch = props.href.match(/\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})(?:[/?#]|$)/i);
        if (hrefMatch) recordCandidate(hrefMatch[1]);
      }
    }
    if (conflict || (hasPending && candidates.size > 0) || candidates.size !== 1) return "";
    return [...candidates.values()][0];
  }

  function sessionRefFromRow(row) {
    const href = row.getAttribute("href") || row.querySelector("a")?.getAttribute("href") || "";
    const idMatch = href.match(/(?:session|conversation|thread)[=/:-]([A-Za-z0-9_.-]+)/i) || href.match(/([A-Za-z0-9_-]{8,})$/);
    const codexThreadId = row.getAttribute("data-app-action-sidebar-thread-id") || "";
    const scopedThread = codexThreadId.match(/^(.+):([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/i);
    const fallbackId = row.getAttribute("data-session-id") || row.getAttribute("data-testid") || "";
    const placeholderThreadId = isClientNewThreadId(codexThreadId);
    const hrefId = idMatch && idMatch[1];
    const canonicalHrefId = normalizedCodexThreadUuid(hrefId);
    const hrefIsTemporary = isClientNewThreadId(href)
      || isClientNewThreadId(hrefId)
      || /(?:^|[=/])(?:local:)?client-new-thread:/i.test(href);
    const resolvedPlaceholderId = placeholderThreadId && !hrefIsTemporary
      ? reactConversationIdFromRow(row)
      : "";
    const placeholderConflict = !!(canonicalHrefId && resolvedPlaceholderId
      && canonicalHrefId.toLowerCase() !== resolvedPlaceholderId.toLowerCase());
    const sessionId = placeholderThreadId
      ? (hrefIsTemporary || placeholderConflict ? "" : canonicalHrefId || resolvedPlaceholderId)
      : normalizedCodexThreadUuid(codexThreadId)
        || (scopedThread ? scopedThread[2] : "")
        || canonicalHrefId
        || codexThreadId
        || hrefId
        || fallbackId;
    const titleNode = row.querySelector(`${selectors.threadTitle}, .truncate.select-none, .truncate.text-base`);
    const rawTitle = (titleNode?.textContent || (titleNode ? "" : (row.textContent || "Untitled session")));
    const title = (titleNode ? rawTitle : rawTitle.replace(/\s*(导出|删除|移动|移出项目)(\s*(导出|删除|移动|移出项目))*$/g, "")).trim().slice(0, 160);
    return { session_id: sessionId, title, host_id: sessionHostIdFromRow(row, sessionId, scopedThread?.[1]) };
  }

  function sessionHostIdFromRow(row, sessionId, scopedHost) {
    return sessionHostEvidenceFromRow(row, sessionId, scopedHost).hostId;
  }

  function sessionHostEvidenceFromRow(row, sessionId, scopedHost) {
    const hosts = new Set();
    let matchingMetadata = 0;
    let identityConflict = false;
    const add = (value) => {
      if (typeof value === "string" && value.trim()) hosts.add(value.trim());
    };
    const identity = (value) => {
      if (typeof value !== "string" || !value.trim()) return null;
      const raw = value.trim();
      if (isClientNewThreadId(raw)) return null;
      const scoped = raw.match(/^(.+):([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/i);
      const id = normalizedCodexThreadUuid(raw) || scoped?.[2];
      return id ? { id: id.toLowerCase(), host: scoped?.[1] } : raw === sessionId ? { id: raw, host: null } : null;
    };
    const canonicalWanted = normalizedCodexThreadUuid(sessionId);
    const wanted = canonicalWanted ? canonicalWanted.toLowerCase() : sessionId || "";
    const identities = (record) => [
      record?.conversationId,
      record?.threadId,
      record?.id,
      record?.dataAttributes?.["data-sidebar-archive-thread-id"],
    ].map(identity).filter(Boolean);
    const collect = (record) => {
      if (!record || typeof record !== "object") return;
      const ownIds = identities(record);
      const matched = ownIds.some((candidate) => candidate.id === wanted);
      const nested = [record.threadSummary, record.thread, record.target, record.entry].filter((value) => value && typeof value === "object");
      const allIds = [...ownIds, ...nested.flatMap(identities)];
      if (allIds.some((candidate) => candidate.id === wanted) && allIds.some((candidate) => candidate.id !== wanted)) {
        identityConflict = true;
        return;
      }
      if (matched) {
        matchingMetadata += 1;
        add(record.hostId);
        ownIds.forEach((candidate) => add(candidate.host));
        // 26.930 原生 sidebar 行的 {conversationId,hostId,threadSummary}：
        // hostId ?? threadSummary?.hostId。summary 没有自己的 id 时仍属于这条会话。
        if (record.threadSummary && !["conversationId", "threadId", "id"].some((key) => typeof record.threadSummary[key] === "string" && record.threadSummary[key].trim())) add(record.threadSummary.hostId);
      }
      for (const child of nested) {
        const childIds = identities(child);
        if (!childIds.some((candidate) => candidate.id === wanted)) continue;
        matchingMetadata += 1;
        add(child.hostId);
        childIds.forEach((candidate) => add(candidate.host));
      }
    };
    const rawRowId = row.getAttribute("data-app-action-sidebar-thread-id") || "";
    add(row.getAttribute("data-app-action-sidebar-thread-host-id"));
    const rowIdentity = identity(rawRowId);
    if (rowIdentity?.id === wanted) add(scopedHost || rowIdentity.host);
    // 只接受同一条会话的成对身份。原生 locator 为 {hostId,threadId}，
    // sidebarThreadRow 为 {hostId,id}；bare UUID 或不相关祖先的 hostId 都不说明归属。
    const fiberKey = Object.getOwnPropertyNames(row).find((key) => key.startsWith("__reactFiber$"));
    let fiber = fiberKey ? row[fiberKey] : null;
    for (let depth = 0; fiber && depth < sidebarRowFiberMaxDepth; depth += 1, fiber = fiber.return) {
      if (isSidebarListContainerProps(fiber.memoizedProps || fiber.pendingProps)) break;
      for (const props of [fiber.pendingProps, fiber.memoizedProps, fiber.pendingProps?.children?.props, fiber.memoizedProps?.children?.props]) {
        if (sidebarRowFiberBindingState(props, rawRowId) === "mismatch") continue;
        collect(props);
      }
    }
    const conflict = identityConflict || hosts.size > 1;
    return {
      hostId: !conflict && hosts.size === 1 ? [...hosts][0] : null,
      reason: conflict ? "conflicting" : hosts.size === 1 ? "resolved" : "unknown",
      hostCount: hosts.size,
      matchingMetadata,
    };
  }

  if (window.__CODEX_PLUS_TEST_SESSION_REF__) {
    window.__codexPlusSessionRefTest = {
      fromRow: sessionRefFromRow,
    };
  }

  // 注册数据跨重注入保留；只存弱引用，不缓存会重建的 sidebar DOM。
  const codexNativeHostClients = window.__codexPlusNativeHostClients instanceof Map
    ? window.__codexPlusNativeHostClients
    : (window.__codexPlusNativeHostClients = new Map());
  const codexNativeHostClientLimit = 32;

  function bindNativeHostClient(hostId, client, getterBound = false) {
    if (typeof hostId !== "string" || !hostId.trim() || !client || typeof client.sendRequest !== "function") return false;
    hostId = hostId.trim();
    if (typeof client.hostId === "string" && client.hostId !== hostId) return false;
    if (!getterBound && client.hostId !== hostId) return false;
    codexNativeHostClients.delete(hostId);
    codexNativeHostClients.set(hostId, {
      hostId, getterBound,
      ref: typeof WeakRef === "function" ? new WeakRef(client) : { deref: () => client },
    });
    while (codexNativeHostClients.size > codexNativeHostClientLimit) {
      codexNativeHostClients.delete(codexNativeHostClients.keys().next().value);
    }
    return true;
  }

  function registerNativeHostClient(client) {
    try {
      // 已安装客户端的 RequestClient 构造器把 hostId 绑定到 dispatcher。
      // 普通 HTTP/IPC duck-type sendRequest 对象不能充当这个删除客户端。
      if (!Function.prototype.toString.call(client?.constructor).includes(codexAppServerClientCaptureMarker)) return false;
      return bindNativeHostClient(client.hostId, client);
    } catch { return false; }
  }

  function nativeHostClient(hostId) {
    const entry = codexNativeHostClients.get(hostId);
    const client = entry?.ref?.deref();
    // AppScope 的 forHost RPC proxy 每次操作现取，避免跨账号/树重建复用旧 scope。
    if (entry?.getterBound) return null;
    if (!client || client.disposed === true || (typeof client.hostId === "string" && client.hostId !== hostId)
        || (!entry.getterBound && client.hostId !== hostId)) {
      codexNativeHostClients.delete(hostId);
      return null;
    }
    return client;
  }

  async function discoverNativeHostClient(ref) {
    // 原生 DeleteThreadDialog 的实装：getter(scope, hostId).sendRequest("thread/delete", {threadId})。
    // getter 读取 AppScope 的 manager RPC，再 forHost(hostId)。只接受这个已验证的签名。
    const module = await loadOptionalCodexAppModule("app-shared-");
    const values = Object.values(module || {});
    const getters = values.filter((value) => {
      if (typeof value !== "function") return false;
      let source = "";
      try {
        source = Function.prototype.toString.call(value);
      } catch {
        return false;
      }
      if (!/\.forHost\(/.test(source)) return false;
      if (source.includes("AppServerManager RPC is not connected")) return true;
      // 26.1201（rspack）：getter(scope, hostId) 先 forHost，失败时报 unavailable for hostId，返回跨进程 RPC stub。
      // 模块袋里还有别的大函数带这句报错，按参数个数和体量收窄，避免盲调。
      return value.length === 2 && source.length < 4000
        && source.includes("AppServerManager RPC is unavailable for hostId:");
    });
    if (!getters.length) return null;
    for (const row of sessionRows(true)) {
      const rowRef = sessionRefFromRow(row);
      if (rowRef.session_id !== ref.session_id || rowRef.host_id !== ref.host_id) continue;
      const fiberKey = Object.getOwnPropertyNames(row).find((key) => key.startsWith("__reactFiber$"));
      let fiber = fiberKey ? row[fiberKey] : null;
      for (let depth = 0; fiber && depth < sidebarRowFiberMaxDepth; depth += 1, fiber = fiber.return) {
        let hook = fiber.memoizedState;
        for (let index = 0; hook && index < 64; index += 1, hook = hook.next) {
          const scope = Array.isArray(hook.memoizedState) ? hook.memoizedState[0] : hook.memoizedState?.current;
          if (!scope || typeof scope.get !== "function" || !values.includes(scope.scope)) continue;
          for (const getter of getters) {
            try {
              const client = getter(scope, ref.host_id);
              if (bindNativeHostClient(ref.host_id, client, true)) return client;
            } catch {}
          }
        }
      }
    }
    return null;
  }

  function deletePayloadHost(payload) {
    if (!payload || typeof payload !== "object") return null;
    const parse = (value) => typeof value === "string" && value.trim() ? value.trim() : null;
    const snake = parse(payload?.host_id);
    const camel = parse(payload?.hostId);
    if (payload && "host_id" in payload && "hostId" in payload && snake !== camel) return null;
    return snake || camel;
  }

  async function deleteRemoteSession(ref) {
    const failed = (message) => ({ status: "failed", session_id: ref.session_id, message, undo_token: null, backup_path: null });
    if (!ref.host_id || ref.host_id === "local" || !normalizedCodexThreadUuid(ref.session_id)) {
      return failed("无法安全确定远端会话归属，未进行本地删除");
    }
    try {
      let client = null;
      try { client = await discoverNativeHostClient(ref); } catch {}
      client = client || nativeHostClient(ref.host_id);
      if (!client) return failed("当前未找到对应主机的原生删除客户端；请使用 Codex 原生删除，未进行本地回退");
      const result = await client.sendRequest("thread/delete", { threadId: ref.session_id });
      if (result?.error || result?.status === "failed") throw new Error("native deletion failed");
      // 原生 thread/deleted 通知由同 host manager 清理缓存；这里不碰本地库或伪造 undo。
      return { status: "server_deleted", session_id: ref.session_id, message: "远端任务及子任务已永久删除，无法撤销", undo_token: null, backup_path: null };
    } catch {
      return failed("远端删除结果未确认，未进行本地回退；请先刷新远端状态再决定是否重试");
    }
  }

  /**
   * 会话被 Codex 加载后会一直占着写锁，本地删除只能拒绝（#4012）。改由 Codex 自己停掉写入再删。
   * 这样删没有备份，调用前必须让用户确认过。
   */
  async function deleteLoadedLocalSession(ref) {
    const threadId = normalizedCodexThreadUuid(ref.session_id);
    const failed = (message) => ({ status: "failed", session_id: ref.session_id, message, undo_token: null, backup_path: null });
    if (ref.host_id !== "local" || !threadId) return failed("无法确定会话主机归属，未删除");
    let client = null;
    try { client = await discoverNativeHostClient(ref); } catch {}
    client = client || nativeHostClient("local");
    if (!client) return failed("没有找到 Codex 的删除接口，未删除。请在 Codex 的聊天菜单里删除");
    try {
      const result = await client.sendRequest("thread/delete", { threadId });
      if (result?.error || result?.status === "failed") throw new Error(result.error?.message || "");
      return { status: "server_deleted", session_id: ref.session_id, message: "已由 Codex 永久删除，无法撤销", undo_token: null, backup_path: null };
    } catch (error) {
      const reason = typeof error?.message === "string" ? error.message.trim() : "";
      return failed(reason ? `Codex 未能删除这个会话：${reason}` : "Codex 未能删除这个会话");
    }
  }

  if (window.__CODEX_PLUS_TEST_SESSION_REF__) {
    Object.assign(window.__codexPlusSessionRefTest, {
      registerNativeHostClient, deleteRemoteSession, deleteLoadedLocalSession, deletePayloadHost,
    });
  }

  function threadIdBadgeTitleNode(row) {
    return row.querySelector(`${selectors.threadTitle}, .truncate.select-none, .truncate.text-base`);
  }

  function padThreadIdBadgePart(value) {
    return String(value).padStart(2, "0");
  }

  function threadIdBadgeCreatedAt(sessionId) {
    const timestampMs = uuidV7TimestampMs(sessionId);
    const minReasonableMs = Date.UTC(2020, 0, 1);
    const maxReasonableMs = Date.now() + 366 * 24 * 60 * 60 * 1000;
    if (!timestampMs || timestampMs < minReasonableMs || timestampMs > maxReasonableMs) return null;
    return new Date(timestampMs);
  }

  function formatThreadIdBadgeCreatedAt(date) {
    if (!(date instanceof Date) || Number.isNaN(date.getTime())) return "";
    return `${padThreadIdBadgePart(date.getMonth() + 1)}-${padThreadIdBadgePart(date.getDate())} ${padThreadIdBadgePart(date.getHours())}:${padThreadIdBadgePart(date.getMinutes())}`;
  }

  function threadIdBadgeMeta(sessionId) {
    const id = sessionKey(sessionId);
    const compact = id.replaceAll("-", "");
    const shortId = compact.slice(0, 8);
    const createdAt = threadIdBadgeCreatedAt(sessionId);
    const createdLabel = formatThreadIdBadgeCreatedAt(createdAt);
    return {
      id,
      shortId,
      createdAt,
      label: shortId ? `[${shortId}${createdLabel ? ` ${createdLabel}` : ""}]` : "",
    };
  }

  // issue #2180：过去这里把官方 React 管理的标题节点塞进自建的 wrapper 里
  // （parent.insertBefore(wrapper, titleNode) + wrapper.appendChild(titleNode)）。
  // 标题节点一旦被搬走，React 的移除链路就会对着自己记录的旧父节点做
  // removeChild，抛 `NotFoundError: The node to be removed is not a child of this node`。
  // 新建对话几分钟后标题从临时名转正式名、侧栏重排时正好命中，页面直接进错误页。
  // 现在不搬动任何 React 节点：徽章作为 titleNode 的**兄弟**插在它前面，
  // 行的 flex 布局本来就按顺序排（徽章自带 flex:0 0 auto + margin-right）。
  function threadIdBadgeInsertBefore(titleNode) {
    return titleNode?.parentElement || titleNode?.parentNode || null;
  }

  // 存量数据清理：旧版留下的 wrapper 需要还原一次，否则标题会一直被困在里面。
  // 只做还原，不再新建任何 wrapper。
  function unwrapThreadIdBadgeWrappers(root = document) {
    root.querySelectorAll?.('[data-codex-thread-id-badge-wrap="true"]').forEach((wrapper) => {
      const parent = wrapper.parentElement;
      if (!parent) return;
      while (wrapper.firstChild) parent.insertBefore(wrapper.firstChild, wrapper);
      wrapper.remove();
    });
  }

  function removeThreadIdBadges(root = document) {
    root.querySelectorAll?.(`.${threadIdBadgeClass}`).forEach((badge) => badge.remove());
    unwrapThreadIdBadgeWrappers(root);
    const rows = root.matches?.(selectors.sidebarThread) ? [root] : Array.from(root.querySelectorAll?.(selectors.sidebarThread) || []);
    rows.forEach((row) => {
      delete row.dataset.codexThreadIdBadge;
      delete row.dataset.codexThreadIdBadgeVersion;
    });
  }

  function installThreadIdBadge(row) {
    const ref = sessionRefFromRow(row);
    if (!ref.session_id) {
      removeThreadIdBadges(row);
      return;
    }
    const meta = threadIdBadgeMeta(ref.session_id);
    const titleNode = threadIdBadgeTitleNode(row);
    if (!meta.label || !titleNode) {
      removeThreadIdBadges(row);
      return;
    }

    // 旧 wrapper 先还原，保证 badge 与 titleNode 在同一个父节点下做兄弟。
    unwrapThreadIdBadgeWrappers(row);

    const parent = threadIdBadgeInsertBefore(titleNode);
    if (!parent) return;

    let badge = row.querySelector(`.${threadIdBadgeClass}`);
    if (!badge || badge.parentElement !== parent) {
      badge?.remove();
      badge = document.createElement("span");
      badge.className = threadIdBadgeClass;
      badge.setAttribute("data-codex-plus-ext", "builtin-thread-id-badge");
      // 只插自己的节点，不碰官方节点。
      parent.insertBefore(badge, titleNode);
    }

    badge.dataset.codexThreadIdBadgeVersion = codexThreadIdBadgeVersion;
    if (badge.textContent !== meta.label) badge.textContent = meta.label;
    const fullTitle = meta.createdAt
      ? `${meta.label}\nSession ID: ${meta.id}\nCreated: ${meta.createdAt.toLocaleString()}`
      : `${meta.label}\nSession ID: ${meta.id}`;
    badge.setAttribute("title", fullTitle);
    badge.setAttribute("aria-label", fullTitle);
    row.dataset.codexThreadIdBadge = meta.label;
    row.dataset.codexThreadIdBadgeVersion = codexThreadIdBadgeVersion;
  }

  function refreshThreadIdBadges() {
    if (!codexPlusSettings().threadIdBadge) {
      if (threadIdBadgeActive) {
        removeThreadIdBadges();
        threadIdBadgeActive = false;
      }
      return;
    }
    threadIdBadgeActive = true;
    sessionRows().forEach(installThreadIdBadge);
  }

  function codexPlusDiagnosticPayload(event, detail) {
    return {
      event,
      detail: detail || {},
      helperBase,
      hasBridge: !!window.__codexSessionDeleteBridge,
      location: window.location?.href || "",
      userAgent: navigator.userAgent || "",
      timestamp: new Date().toISOString(),
    };
  }

  async function sendCodexPlusDiagnostic(event, detail) {
    const payload = codexPlusDiagnosticPayload(event, detail);
    if (window.__CODEX_PLUS_TEST_SERVICE_TIER__) {
      window.__codexPlusServiceTierTestDiagnostics = window.__codexPlusServiceTierTestDiagnostics || [];
      window.__codexPlusServiceTierTestDiagnostics.push(payload);
      return;
    }
    if (window.__codexSessionDeleteBridge) {
      try {
        const response = await window.__codexSessionDeleteBridge("/diagnostics/log", payload);
        if (response?.status === "ok") return;
      } catch (_) {}
    }
    const body = JSON.stringify(payload);
    try {
      if (navigator.sendBeacon) {
        const blob = new Blob([body], { type: "application/json" });
        if (navigator.sendBeacon(`${helperBase}/diagnostics/log`, blob)) return;
      }
    } catch (_) {}
    fetch(`${helperBase}/diagnostics/log`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body,
      keepalive: true,
    }).catch(() => {});
  }

  sendCodexPlusDiagnostic("script_loaded", {
    version: codexPlusVersion,
    build: codexPlusBuild,
  });

  function locationThreadId() {
    const source = `${window.location.pathname}${window.location.search}${window.location.hash}`;
    const match = source.match(/(?:session|conversation|thread)(?:\/|=|:|-)([A-Za-z0-9_.-]+)/i)
      || source.match(/\/([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})(?:[/?#]|$)/)
      || source.match(/\/([A-Za-z0-9_-]{24,})(?:[/?#]|$)/);
    return match ? decodeURIComponent(match[1]) : "";
  }

  function threadScrollRestoreEnabled() {
    return codexPlusBackendSettingsLoaded
      && codexPlusBackendSettings.codexAppThreadScrollRestore === true
      && codexPlusSettings().threadScrollRestore;
  }

  function finiteNonNegativeNumber(value) {
    const numeric = Number(value);
    return Number.isFinite(numeric) && numeric >= 0 ? numeric : 0;
  }

  function finiteScrollNumber(value) {
    const numeric = Number(value);
    return Number.isFinite(numeric) ? numeric : 0;
  }

  function validThreadScrollSessionKey(sessionId) {
    const key = sessionKey(sessionId);
    if (!key || key === "__proto__" || key === "prototype" || key === "constructor") return "";
    return /^[A-Za-z0-9_.-]{8,128}$/.test(key) ? key : "";
  }

  function currentSessionRef() {
    const currentId = locationThreadId();
    const currentIdentity = normalizedCodexThreadUuid(currentId) || currentId;
    for (const row of sessionRows()) {
      // 只跳过 isCurrentSessionRow 一定拒绝的行，避免读整列标题和 React 主机元数据。
      // 远端、草稿及旧版无 id 行仍走完整解析，不能仅凭路由推断主机。
      const active = row.getAttribute("data-app-action-sidebar-thread-active");
      if (active === "false") continue;
      if (!currentIdentity && active !== "true") {
        const aria = row.getAttribute("aria-current");
        if (aria !== "page" && aria !== "true") continue;
      }
      if (currentIdentity) {
        const id = normalizedCodexThreadUuid(row.getAttribute("data-app-action-sidebar-thread-id"));
        if (id && id !== currentIdentity) continue;
      }
      const ref = sessionRefFromRow(row);
      if (ref.session_id && isCurrentSessionRow(row, ref)) return ref;
    }
    return { session_id: currentId, title: "" };
  }

  function currentThreadScrollSessionId() {
    // 侧栏选中项可能晚于历史挂载更新，只读取当前滚动容器内的会话标记。
    const marked = currentThreadScroller()?.querySelector("[data-above-composer-conversation-id]");
    const mountedId = normalizedCodexThreadUuid(marked?.getAttribute("data-above-composer-conversation-id"));
    if (mountedId) return mountedId;
    return validThreadScrollSessionKey(currentSessionRef().session_id)
      || validThreadScrollSessionKey(codexPlusCurrentSessionId());
  }

  function readThreadScrollEntries() {
    if (window.__codexThreadScrollEntries && typeof window.__codexThreadScrollEntries === "object") {
      return Object.fromEntries(Object.entries(window.__codexThreadScrollEntries)
        .filter(([, value]) => finiteNonNegativeNumber(value?.scrollHeight) > 0 && finiteNonNegativeNumber(value?.clientHeight) > 0));
    }
    try {
      const parsed = JSON.parse(localStorage.getItem(codexThreadScrollKey) || "{}");
      const rawEntries = parsed?.version === codexThreadScrollVersion && parsed?.entries && typeof parsed.entries === "object"
        ? parsed.entries
        : parsed && typeof parsed === "object"
          ? parsed
          : {};
      const entries = Object.create(null);
      Object.entries(rawEntries).forEach(([key, value]) => {
        const safeKey = validThreadScrollSessionKey(key);
        if (!safeKey || !value || typeof value !== "object") return;
        if (!finiteNonNegativeNumber(value.scrollHeight) || !finiteNonNegativeNumber(value.clientHeight)) return;
        entries[safeKey] = {
          top: finiteScrollNumber(value.top),
          scrollHeight: finiteNonNegativeNumber(value.scrollHeight),
          clientHeight: finiteNonNegativeNumber(value.clientHeight),
          at: finiteNonNegativeNumber(value.at),
        };
        if (typeof value.atBottom === "boolean") entries[safeKey].atBottom = value.atBottom;
        const anchor = value.anchor;
        if (anchor && typeof anchor.key === "string" && anchor.key.length > 0 && anchor.key.length <= 512
            && Number.isInteger(anchor.block) && anchor.block >= -1 && Number.isFinite(anchor.offset)) {
          entries[safeKey].anchor = { key: anchor.key, block: anchor.block, offset: anchor.offset };
        }
      });
      window.__codexThreadScrollEntries = entries;
      return { ...entries };
    } catch {
      window.__codexThreadScrollEntries = Object.create(null);
      return {};
    }
  }

  function writeThreadScrollEntries(entries) {
    const pruned = Object.create(null);
    Object.entries(entries || {})
      .sort((left, right) => finiteNonNegativeNumber(right[1]?.at) - finiteNonNegativeNumber(left[1]?.at))
      .slice(0, codexThreadScrollMaxEntries)
      .forEach(([key, value]) => {
        const safeKey = validThreadScrollSessionKey(key);
        if (safeKey) pruned[safeKey] = value;
      });
    window.__codexThreadScrollEntries = pruned;
    const payload = JSON.stringify({ version: codexThreadScrollVersion, entries: pruned });
    try {
      localStorage.setItem(codexThreadScrollKey, payload);
    } catch {
      // 本地存储配额已满时不能把异常抛到页面全局，否则滚动保存会把渲染进程打进刷新循环。
      try {
        const newestKey = Object.keys(pruned)[0];
        const emergency = Object.create(null);
        if (newestKey) emergency[newestKey] = pruned[newestKey];
        window.__codexThreadScrollEntries = emergency;
        localStorage.removeItem(codexThreadScrollKey);
        localStorage.setItem(codexThreadScrollKey, JSON.stringify({ version: codexThreadScrollVersion, entries: emergency }));
      } catch {
        try { localStorage.removeItem(codexThreadScrollKey); } catch { /* 放弃持久化，内存副本仍可用 */ }
      }
    }
  }

  function currentThreadScroller() {
    const explicit = [...document.querySelectorAll(".thread-scroll-container")];
    if (explicit.length) {
      return explicit.find((node) => node.isConnected && node.clientWidth > 0 && node.clientHeight > 0) || null;
    }
    const root = conversationRoot();
    if (!root?.isConnected) return document.scrollingElement || document.documentElement;
    const style = getComputedStyle(root);
    if (/(auto|scroll)/.test(style.overflowY) && root.scrollHeight > root.clientHeight) return root;
    return nearestScrollableAncestor(root);
  }

  function threadScrollRuntime() {
    if (!window.__codexThreadScrollRuntime || typeof window.__codexThreadScrollRuntime !== "object") {
      window.__codexThreadScrollRuntime = {
        activeSessionId: "",
        activeScroller: null,
        scrollListener: null,
        scrollListenerUsesWindow: false,
        lastSavedTop: -1,
        lastSavedHeight: -1,
        lastSavedClientHeight: -1,
        restoreLock: null,
        applyingRestore: false,
        pendingNavigation: null,
        resumeSessionId: "",
        userScrollIntentUntil: 0,
        userCancelledRestoreSessionId: "",
        turnActive: Object.create(null),
      };
    }
    return window.__codexThreadScrollRuntime;
  }

  function clearThreadScrollRestoreTimers() {
    (window.__codexThreadScrollRestoreTimers || []).forEach((timer) => clearTimeout(timer));
    window.__codexThreadScrollRestoreTimers = [];
  }

  function clearThreadScrollSyncTimers() {
    (window.__codexThreadScrollSyncTimers || []).forEach((timer) => clearTimeout(timer));
    window.__codexThreadScrollSyncTimers = [];
  }

  function clearThreadScrollRestoreLock() {
    threadScrollRuntime().restoreLock = null;
  }

  function cancelThreadScrollRestoreForUserIntent(sessionId) {
    const runtime = threadScrollRuntime();
    const cancelledSessionId = validThreadScrollSessionKey(sessionId)
      || validThreadScrollSessionKey(runtime.restoreLock?.sessionId)
      || currentThreadScrollSessionId()
      || validThreadScrollSessionKey(runtime.activeSessionId);
    runtime.userScrollIntentUntil = Date.now() + codexThreadScrollUserIntentWindowMs;
    runtime.userCancelledRestoreSessionId = cancelledSessionId;
    runtime.pendingNavigation = null;
    runtime.resumeSessionId = "";
    window.__codexThreadScrollRestoreRevision = (window.__codexThreadScrollRestoreRevision || 0) + 1;
    window.__codexThreadScrollSyncRevision = (window.__codexThreadScrollSyncRevision || 0) + 1;
    clearThreadScrollRestoreTimers();
    clearThreadScrollSyncTimers();
    clearThreadScrollRestoreLock();
  }

  function userScrollIntentActive() {
    return finiteNonNegativeNumber(threadScrollRuntime().userScrollIntentUntil) > Date.now();
  }

  function codexEventThreadKey(params) {
    const raw = params?.threadId ?? params?.conversationId ?? params?.thread_id ?? params?.conversation_id;
    return typeof raw === "string" || typeof raw === "number" ? validThreadScrollSessionKey(String(raw)) : "";
  }

  function markThreadScrollTurnActive(key) {
    const k = validThreadScrollSessionKey(key) || currentThreadScrollSessionId();
    if (!k) return;
    const runtime = threadScrollRuntime();
    runtime.turnActive = runtime.turnActive || Object.create(null);
    runtime.turnActive[k] = Date.now() + codexThreadScrollStreamGraceMs;
  }

  function clearThreadScrollTurnActive(key) {
    const k = validThreadScrollSessionKey(key) || currentThreadScrollSessionId();
    if (!k) return;
    const runtime = threadScrollRuntime();
    if (runtime.turnActive) runtime.turnActive[k] = 0;
  }

  function threadScrollTurnActive(key) {
    const k = validThreadScrollSessionKey(key) || currentThreadScrollSessionId();
    const expiry = k ? threadScrollRuntime().turnActive?.[k] : 0;
    return finiteNonNegativeNumber(expiry) > Date.now();
  }

  // 新 turn 开始时清掉该会话残留的恢复定时器与恢复锁：短回合内结束的上一轮回复
  // 可能还挂着未触发的延迟恢复，若不清会在新 turn 中途把页面拽回旧位置。
  function clearThreadScrollRestoreForTurnStart(key) {
    const k = validThreadScrollSessionKey(key);
    if (!k) return;
    if (window.__codexThreadScrollRestoreTimersKey === k) {
      window.__codexThreadScrollRestoreRevision = (window.__codexThreadScrollRestoreRevision || 0) + 1;
      clearThreadScrollRestoreTimers();
    }
    if (threadScrollRuntime().restoreLock?.sessionId === k) clearThreadScrollRestoreLock();
    // captureThreadScrollNavigation 排队的 syncTimers 带 forceRestore，会在新 turn 中途重建恢复锁；
    // 递增版本号让未触发的定时器失效，并直接清掉排队队列。
    window.__codexThreadScrollSyncRevision = (window.__codexThreadScrollSyncRevision || 0) + 1;
    clearThreadScrollSyncTimers();
  }

  function threadScrollRestoreCancelledForSession(sessionId = threadScrollRuntime().activeSessionId) {
    const key = validThreadScrollSessionKey(sessionId);
    return !!key && threadScrollRuntime().userCancelledRestoreSessionId === key;
  }

  function activeThreadScrollRestoreLock(sessionId = threadScrollRuntime().activeSessionId) {
    const runtime = threadScrollRuntime();
    const key = validThreadScrollSessionKey(sessionId);
    const lock = runtime.restoreLock;
    if (!lock || !key || lock.sessionId !== key) return null;
    if (lock.expiresAt <= Date.now()) {
      clearThreadScrollRestoreLock();
      return null;
    }
    return lock;
  }

  function currentThreadScrollRestoreLock() {
    const sessionId = threadScrollRuntime().restoreLock?.sessionId;
    return sessionId ? activeThreadScrollRestoreLock(sessionId) : null;
  }

  function threadScrollIsReversed(scroller) {
    return getComputedStyle(scroller).flexDirection === "column-reverse";
  }

  function threadScrollRange(scroller) {
    const extent = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
    return threadScrollIsReversed(scroller)
      ? { min: -extent, max: 0, bottom: 0 }
      : { min: 0, max: extent, bottom: extent };
  }

  function startThreadScrollRestoreLock(sessionId, entry) {
    const key = validThreadScrollSessionKey(sessionId);
    if (!key || !entry) {
      clearThreadScrollRestoreLock();
      return null;
    }
    const runtime = threadScrollRuntime();
    runtime.restoreLock = {
      sessionId: key,
      targetTop: finiteScrollNumber(entry.top),
      scrollHeight: entry.scrollHeight,
      clientHeight: entry.clientHeight,
      atBottom: entry.atBottom,
      anchor: entry.anchor,
      expiresAt: Date.now() + codexThreadScrollRestoreWindowMs,
    };
    return runtime.restoreLock;
  }

  function prepareThreadScrollRestoreLock(sessionId) {
    const key = validThreadScrollSessionKey(sessionId);
    const entry = key ? readThreadScrollEntries()[key] : null;
    if (entry) startThreadScrollRestoreLock(key, entry);
  }

  function threadScrollTargetTop(scroller, entry) {
    const range = threadScrollRange(scroller);
    let targetTop = finiteScrollNumber(entry.targetTop ?? entry.top);
    const savedBottom = threadScrollIsReversed(scroller) ? 0 : Math.max(0, entry.scrollHeight - entry.clientHeight);
    const atBottom = typeof entry.atBottom === "boolean" ? entry.atBottom : Math.abs(targetTop - savedBottom) <= 2;
    if (atBottom) return range.bottom;
    if (entry.anchor) {
      const unit = scroller.querySelector(`[data-content-search-unit-key="${CSS.escape(entry.anchor.key)}"]`);
      const block = entry.anchor.block === -1 ? unit : unit?.querySelectorAll(codexThreadScrollAnchorBlocks)[entry.anchor.block];
      if (block) {
        const rect = scroller.getBoundingClientRect();
        const blockRect = block.getBoundingClientRect();
        // rect 使用缩放后的坐标，scrollTop 使用布局坐标。
        if (rect.height > 0 && blockRect.height > 0) {
          targetTop = scroller.scrollTop + (blockRect.top - rect.top) * scroller.offsetHeight / rect.height - entry.anchor.offset;
        }
      }
    }
    return Math.max(range.min, Math.min(range.max, targetTop));
  }

  function captureThreadScrollAnchor(scroller) {
    const rect = scroller.getBoundingClientRect();
    if (rect.height <= 0 || rect.width <= 0) return null;
    // 只命中视口内的消息，避免逐个测量长会话中的历史节点。
    for (const y of [0.1, 0.3, 0.5]) {
      for (const x of [0.5, 0.25, 0.75]) {
        const hit = document.elementFromPoint(rect.left + rect.width * x, rect.top + rect.height * y);
        const unit = hit?.closest("[data-content-search-unit-key]");
        if (!unit || !scroller.contains(unit)) continue;
        const candidate = hit.closest(codexThreadScrollAnchorBlocks);
        const block = candidate && unit.contains(candidate) ? candidate : unit;
        return {
          key: unit.getAttribute("data-content-search-unit-key"),
          block: block === unit ? -1 : [...unit.querySelectorAll(codexThreadScrollAnchorBlocks)].indexOf(block),
          offset: (block.getBoundingClientRect().top - rect.top) * scroller.offsetHeight / rect.height,
        };
      }
    }
    return null;
  }

  function threadScrollNearBottom(scroller, top) {
    const range = threadScrollRange(scroller);
    return Math.abs(range.bottom - finiteScrollNumber(top)) <= Math.max(24, scroller.clientHeight * 0.15);
  }

  function threadScrollGuardScroller(scroller) {
    if (!scroller) return null;
    const runtime = threadScrollRuntime();
    const rootScroller = document.scrollingElement || document.documentElement || document.body;
    const normalizedScroller = scroller === document.body || scroller === document.documentElement ? rootScroller : scroller;
    if (normalizedScroller === runtime.activeScroller) return normalizedScroller;
    const currentScroller = currentThreadScroller();
    if (normalizedScroller === currentScroller) return normalizedScroller;
    return null;
  }

  function shouldBlockThreadScrollAutobottom(scroller, top) {
    const runtime = threadScrollRuntime();
    const lock = currentThreadScrollRestoreLock();
    if (!lock || !threadScrollRestoreEnabled()) return false;
    // 模型回答期间放行原生“跟随输出滚到底部”，避免恢复定位与流式输出互相拉扯（issue #3611）。
    // 用 lock.sessionId 查询，避免切会话瞬间 DOM 未切换时查到旧会话的 turn 状态。
    if (threadScrollTurnActive(lock.sessionId)) return false;
    const guardScroller = threadScrollGuardScroller(scroller);
    if (runtime.applyingRestore || !guardScroller) return false;
    const targetTop = threadScrollTargetTop(guardScroller, lock);
    return Math.abs(finiteScrollNumber(top) - targetTop) > 8 && threadScrollNearBottom(guardScroller, top);
  }

  function scrollToRequestedTop(args, scroller) {
    if (!args.length) return null;
    const first = args[0];
    if (typeof first === "object" && first !== null) return first.top == null ? null : finiteScrollNumber(first.top);
    if (args.length >= 2) return finiteScrollNumber(args[1]);
    return scroller?.scrollTop ?? null;
  }

  function scrollByRequestedTop(args, scroller) {
    if (!args.length || !scroller) return null;
    const first = args[0];
    let delta = null;
    if (typeof first === "object" && first !== null) {
      delta = first.top == null ? null : Number(first.top);
    } else if (args.length >= 2) {
      delta = Number(args[1]);
    }
    return Number.isFinite(delta) ? finiteScrollNumber(scroller.scrollTop + delta) : null;
  }

  function shouldBlockThreadScrollIntoView(element) {
    const runtime = threadScrollRuntime();
    const lock = currentThreadScrollRestoreLock();
    if (runtime.applyingRestore || !lock || !element) return false;
    // 模型回答期间不拦截原生的 scrollIntoView（流式输出依赖它跟随新内容，issue #3611）。
    // 用 lock.sessionId 查询，避免切会话瞬间 DOM 未切换时查到旧会话的 turn 状态。
    if (threadScrollTurnActive(lock.sessionId)) return false;
    const activeScroller = threadScrollGuardScroller(runtime.activeScroller) || threadScrollGuardScroller(currentThreadScroller());
    if (!activeScroller || element === activeScroller || !activeScroller.contains?.(element)) return false;
    if (threadScrollIsReversed(activeScroller) && shouldBlockThreadScrollAutobottom(activeScroller, 0)) return true;
    const elementRect = element.getBoundingClientRect?.();
    if (!elementRect) return false;
    const elementBottomTop = activeScroller.scrollTop + elementRect.bottom - scrollerViewportTop(activeScroller) - activeScroller.clientHeight;
    return shouldBlockThreadScrollAutobottom(activeScroller, elementBottomTop);
  }

  function installThreadScrollProgrammaticScrollGuard() {
    if (window.__codexThreadScrollProgrammaticGuardInstalled === codexThreadScrollProgrammaticGuardVersion) return;
    window.__codexThreadScrollProgrammaticGuardInstalled = codexThreadScrollProgrammaticGuardVersion;
    window.__codexThreadScrollOriginals = window.__codexThreadScrollOriginals || {};
    const originals = window.__codexThreadScrollOriginals;
    originals.elementScrollTo = originals.elementScrollTo || Element.prototype.scrollTo;
    if (typeof originals.elementScrollTo === "function") {
      Element.prototype.scrollTo = function codexThreadScrollGuardedScrollTo(...args) {
        const top = scrollToRequestedTop(args, this);
        if (top != null && window.__codexThreadScrollHandlers?.shouldBlockAutobottom?.(this, top)) return;
        const result = originals.elementScrollTo.apply(this, args);
        if (top != null) window.__codexThreadScrollHandlers?.didScroll?.(this);
        return result;
      };
    }
    originals.elementScroll = originals.elementScroll || Element.prototype.scroll;
    if (typeof originals.elementScroll === "function") {
      Element.prototype.scroll = function codexThreadScrollGuardedScroll(...args) {
        const top = scrollToRequestedTop(args, this);
        if (top != null && window.__codexThreadScrollHandlers?.shouldBlockAutobottom?.(this, top)) return;
        return originals.elementScroll.apply(this, args);
      };
    }
    originals.elementScrollBy = originals.elementScrollBy || Element.prototype.scrollBy;
    if (typeof originals.elementScrollBy === "function") {
      Element.prototype.scrollBy = function codexThreadScrollGuardedScrollBy(...args) {
        const top = scrollByRequestedTop(args, this);
        if (top != null && window.__codexThreadScrollHandlers?.shouldBlockAutobottom?.(this, top)) return;
        return originals.elementScrollBy.apply(this, args);
      };
    }
    originals.scrollIntoView = originals.scrollIntoView || Element.prototype.scrollIntoView;
    if (typeof originals.scrollIntoView === "function") {
      Element.prototype.scrollIntoView = function codexThreadScrollGuardedScrollIntoView(...args) {
        if (window.__codexThreadScrollHandlers?.shouldBlockIntoView?.(this)) return;
        return originals.scrollIntoView.apply(this, args);
      };
    }
    originals.windowScrollTo = originals.windowScrollTo || window.scrollTo;
    if (typeof originals.windowScrollTo === "function") {
      window.scrollTo = function codexThreadScrollGuardedWindowScrollTo(...args) {
        const scroller = document.scrollingElement || document.documentElement || document.body;
        const top = scrollToRequestedTop(args, scroller);
        if (top != null && window.__codexThreadScrollHandlers?.shouldBlockAutobottom?.(scroller, top)) return;
        return originals.windowScrollTo.apply(this, args);
      };
    }
    originals.windowScroll = originals.windowScroll || window.scroll;
    if (typeof originals.windowScroll === "function") {
      window.scroll = function codexThreadScrollGuardedWindowScroll(...args) {
        const scroller = document.scrollingElement || document.documentElement || document.body;
        const top = scrollToRequestedTop(args, scroller);
        if (top != null && window.__codexThreadScrollHandlers?.shouldBlockAutobottom?.(scroller, top)) return;
        return originals.windowScroll.apply(this, args);
      };
    }
    originals.windowScrollBy = originals.windowScrollBy || window.scrollBy;
    if (typeof originals.windowScrollBy === "function") {
      window.scrollBy = function codexThreadScrollGuardedWindowScrollBy(...args) {
        const scroller = document.scrollingElement || document.documentElement || document.body;
        const top = scrollByRequestedTop(args, scroller);
        if (top != null && window.__codexThreadScrollHandlers?.shouldBlockAutobottom?.(scroller, top)) return;
        return originals.windowScrollBy.apply(this, args);
      };
    }
  }

  function restoreThreadScrollAfterProgrammaticScroll(scroller) {
    const runtime = threadScrollRuntime();
    if (runtime.applyingRestore || runtime.resumeSessionId || document.visibilityState === "hidden"
        || !activeThreadScrollRestoreLock() || scroller !== runtime.activeScroller) return;
    // ResizeObserver 内的原生补偿晚于本帧 scroll 事件，直接在原调用返回前恢复锚点。
    restoreThreadScrollPosition(runtime.activeSessionId);
  }

  function bindThreadScrollListener(scroller) {
    const runtime = threadScrollRuntime();
    const currentUsesWindow = !runtime.activeScroller || runtime.activeScroller === document.scrollingElement || runtime.activeScroller === document.documentElement || runtime.activeScroller === document.body;
    const nextUsesWindow = !scroller || scroller === document.scrollingElement || scroller === document.documentElement || scroller === document.body;
    let listenerReplaced = false;
    if (runtime.scrollListener && runtime.scrollListenerVersion !== codexThreadScrollListenerVersion) {
      const currentTarget = currentUsesWindow ? window : runtime.activeScroller;
      currentTarget?.removeEventListener?.("scroll", runtime.scrollListener, true);
      runtime.scrollListener = null;
      runtime.scrollListenerVersion = "";
      listenerReplaced = true;
    }
    runtime.scrollListener = runtime.scrollListener || ((event) => {
      // 捕获阶段也会收到侧栏、代码块等嵌套滚动，只有正文自身位移才需要恢复或保存。
      if (window.__CODEX_PLUS_SIDEBAR_SCROLL_OPTIMIZATION__ !== false
          && event?.target && event.target !== runtime.activeScroller
          && !(runtime.scrollListenerUsesWindow && (event.target === document || event.target === window))) return;
      // 原生 footer 的补偿在绘制前触发 scroll，不能等下一轮定时恢复才校正。
      if (document.visibilityState !== "hidden" && !runtime.resumeSessionId && activeThreadScrollRestoreLock()) {
        restoreThreadScrollPosition(runtime.activeSessionId);
      }
      scheduleThreadScrollSave();
    });
    runtime.scrollListenerVersion = codexThreadScrollListenerVersion;
    if (!listenerReplaced && runtime.activeScroller === scroller && runtime.scrollListenerUsesWindow === nextUsesWindow) return;
    if (runtime.activeScroller) {
      const target = currentUsesWindow ? window : runtime.activeScroller;
      target.removeEventListener("scroll", runtime.scrollListener, true);
    }
    runtime.activeScroller = scroller;
    runtime.scrollListenerUsesWindow = nextUsesWindow;
    if (!scroller || !threadScrollRestoreEnabled()) return;
    const target = nextUsesWindow ? window : scroller;
    target.addEventListener("scroll", runtime.scrollListener, true);
  }

  function saveThreadScrollPositionNow(sessionId = threadScrollRuntime().activeSessionId, scroller = threadScrollRuntime().activeScroller) {
    if (!threadScrollRestoreEnabled()) return;
    const runtime = threadScrollRuntime();
    const key = validThreadScrollSessionKey(sessionId);
    if (!key || !scroller) return;
    if (runtime.resumeSessionId || scroller.clientWidth === 0) return;
    if (activeThreadScrollRestoreLock(key)) return;
    const snapshot = {
      top: finiteScrollNumber(scroller.scrollTop),
      scrollHeight: finiteNonNegativeNumber(scroller.scrollHeight),
      clientHeight: finiteNonNegativeNumber(scroller.clientHeight),
      at: Date.now(),
    };
    if (!snapshot.scrollHeight || !snapshot.clientHeight) return;
    // 会话加载时的空容器不能覆盖之前的阅读位置。
    if (snapshot.scrollHeight <= snapshot.clientHeight && !scroller.querySelector("[data-turn-key]")) return;
    snapshot.atBottom = Math.abs(threadScrollRange(scroller).bottom - snapshot.top) <= 2;
    const entries = readThreadScrollEntries();
    const anchor = snapshot.atBottom ? null : captureThreadScrollAnchor(scroller);
    if (Math.abs(runtime.lastSavedTop - snapshot.top) < 2 && runtime.lastSavedHeight === snapshot.scrollHeight && runtime.lastSavedClientHeight === snapshot.clientHeight
        && (!anchor || JSON.stringify(entries[key]?.anchor) === JSON.stringify(anchor))) return;
    if (anchor) snapshot.anchor = anchor;
    entries[key] = snapshot;
    writeThreadScrollEntries(entries);
    runtime.lastSavedTop = snapshot.top;
    runtime.lastSavedHeight = snapshot.scrollHeight;
    runtime.lastSavedClientHeight = snapshot.clientHeight;
  }

  function scheduleThreadScrollSave() {
    if (!threadScrollRestoreEnabled() || window.__codexThreadScrollSaveTimer) return;
    window.__codexThreadScrollSaveTimer = setTimeout(() => {
      window.__codexThreadScrollSaveTimer = null;
      saveThreadScrollPositionNow();
    }, codexThreadScrollSaveThrottleMs);
  }

  function restoreThreadScrollPosition(sessionId) {
    const runtime = threadScrollRuntime();
    const key = validThreadScrollSessionKey(sessionId);
    if (!threadScrollRestoreEnabled() || !key || runtime.activeSessionId !== key
        || currentThreadScrollSessionId() !== key || userScrollIntentActive() || threadScrollRestoreCancelledForSession(key)) return;
    const lock = activeThreadScrollRestoreLock(key);
    const entry = lock || readThreadScrollEntries()[key];
    if (!entry) return;
    // 模型正在回答期间对该会话彻底放手（含 atBottom 旧格式记录）：
    // 无论记录是否“在底部”，插件都不与原生流式输出滚动抢控制权（issue #3611）。
    if (threadScrollTurnActive(key)) return;
    const scroller = currentThreadScroller();
    if (!scroller) return;
    bindThreadScrollListener(scroller);
    const targetTop = threadScrollTargetTop(scroller, entry);
    if (Math.abs(scroller.scrollTop - targetTop) <= 1) return;
    runtime.applyingRestore = true;
    try {
      if (typeof scroller.scrollTo === "function") {
        scroller.scrollTo({ top: targetTop, behavior: "auto" });
      } else {
        scroller.scrollTop = targetTop;
      }
    } finally {
      runtime.applyingRestore = false;
    }
    runtime.lastSavedTop = targetTop;
    runtime.lastSavedHeight = finiteNonNegativeNumber(scroller.scrollHeight);
    runtime.lastSavedClientHeight = finiteNonNegativeNumber(scroller.clientHeight);
  }

  function scheduleThreadScrollRestore(sessionId) {
    clearThreadScrollRestoreTimers();
    const key = validThreadScrollSessionKey(sessionId);
    if (!threadScrollRestoreEnabled() || !key || userScrollIntentActive() || threadScrollRestoreCancelledForSession(key)) return;
    // 模型回答期间直接清锁返回，避免延迟同步在流式输出中途重建 3.2s 恢复锁（issue #3611）。
    if (threadScrollTurnActive(key)) {
      clearThreadScrollRestoreLock();
      return;
    }
    const entry = readThreadScrollEntries()[key];
    if (!entry) {
      clearThreadScrollRestoreLock();
      return;
    }
    startThreadScrollRestoreLock(key, entry);
    const restoreRevision = (window.__codexThreadScrollRestoreRevision || 0) + 1;
    window.__codexThreadScrollRestoreRevision = restoreRevision;
    window.__codexThreadScrollRestoreTimersKey = key;
    window.__codexThreadScrollRestoreTimers = codexThreadScrollRestoreDelaysMs.map((delay) => setTimeout(() => {
      if (window.__codexThreadScrollRestoreRevision !== restoreRevision) return;
      restoreThreadScrollPosition(key);
    }, delay));
  }

  function syncThreadScrollState(forceRestore = false) {
    const runtime = threadScrollRuntime();
    const nextSessionId = currentThreadScrollSessionId();
    if (!nextSessionId) return;
    if (!threadScrollRestoreEnabled()) {
      runtime.resumeSessionId = "";
      bindThreadScrollListener(null);
      clearThreadScrollRestoreTimers();
      clearThreadScrollRestoreLock();
      runtime.activeSessionId = nextSessionId;
      return;
    }
    if (document.visibilityState === "hidden") return;
    if (runtime.resumeSessionId && runtime.resumeSessionId !== nextSessionId) runtime.resumeSessionId = "";
    const nextScroller = currentThreadScroller();
    bindThreadScrollListener(nextScroller);
    // 页面仍在挂载时保留导航待处理状态，容器出现后的补扫再恢复一次。
    if (!nextScroller) return;
    if (runtime.resumeSessionId === nextSessionId) {
      runtime.resumeSessionId = "";
      // 先建立恢复锁，再允许后续 scroll 事件保存重新展开后的布局。
      scheduleThreadScrollRestore(nextSessionId);
      restoreThreadScrollPosition(nextSessionId);
    }
    if (runtime.activeSessionId !== nextSessionId) prepareThreadScrollRestoreLock(nextSessionId);
    if (runtime.activeSessionId !== nextSessionId) {
      runtime.lastSavedTop = -1;
      runtime.lastSavedHeight = -1;
      runtime.lastSavedClientHeight = -1;
      clearThreadScrollRestoreLock();
      runtime.activeSessionId = nextSessionId;
      runtime.pendingNavigation = null;
      runtime.userScrollIntentUntil = 0;
      if (runtime.userCancelledRestoreSessionId !== nextSessionId) runtime.userCancelledRestoreSessionId = "";
      scheduleThreadScrollRestore(nextSessionId);
      restoreThreadScrollPosition(nextSessionId);
      return;
    }
    runtime.activeSessionId = nextSessionId;
    if (forceRestore && !userScrollIntentActive() && !threadScrollRestoreCancelledForSession(nextSessionId)) scheduleThreadScrollRestore(nextSessionId);
    if (activeThreadScrollRestoreLock(nextSessionId)) restoreThreadScrollPosition(nextSessionId);
  }

  function scheduleThreadScrollSyncAttempts(forceRestore = true) {
    const currentKey = currentThreadScrollSessionId() || validThreadScrollSessionKey(threadScrollRuntime().activeSessionId);
    if (userScrollIntentActive() || threadScrollRestoreCancelledForSession(currentKey)) return;
    clearThreadScrollSyncTimers();
    const syncRevision = (window.__codexThreadScrollSyncRevision || 0) + 1;
    window.__codexThreadScrollSyncRevision = syncRevision;
    window.__codexThreadScrollSyncTimers = codexThreadScrollRestoreDelaysMs.map((delay) => setTimeout(() => {
      if (window.__codexThreadScrollSyncRevision !== syncRevision) return;
      scheduleThreadScrollSync(forceRestore);
    }, delay));
  }

  function captureThreadScrollNavigation(targetSessionId) {
    if (!threadScrollRestoreEnabled()) return;
    const runtime = threadScrollRuntime();
    const targetKey = validThreadScrollSessionKey(targetSessionId);
    const sessionChanged = !!targetKey && targetKey !== runtime.activeSessionId;
    if (sessionChanged) {
      runtime.userScrollIntentUntil = 0;
      runtime.userCancelledRestoreSessionId = "";
    }
    const pending = runtime.pendingNavigation;
    const duplicatePendingTarget = !!targetKey && pending?.targetSessionId === targetKey && Date.now() - finiteNonNegativeNumber(pending.at) < 5000;
    if (!duplicatePendingTarget) saveThreadScrollPositionNow();
    if (targetKey) {
      runtime.pendingNavigation = { fromSessionId: runtime.activeSessionId, targetSessionId: targetKey, at: Date.now() };
      prepareThreadScrollRestoreLock(targetKey);
    }
    scheduleThreadScrollSyncAttempts(true);
  }

  function editableThreadScrollTarget(element) {
    return !!element?.closest?.("input, textarea, select, [contenteditable='true'], [contenteditable='']");
  }

  function eventTargetsActiveThreadScroller(event) {
    // 焦点可能仍在正文里。先排除侧栏，避免每个滚轮事件都遍历全部会话并撤销正文恢复（#3858）。
    if (window.__CODEX_PLUS_SIDEBAR_SCROLL_OPTIMIZATION__ !== false
        && (event?.type === "wheel" || event?.type === "touchmove")
        && event.target?.closest?.(selectors.sidebarScrollRoot)) return false;
    if (event?.type === "click") {
      const button = event.target?.closest?.("button");
      const root = currentThreadScroller()?.closest?.("[data-request-input-activity-root]");
      return !!root && !!button?.classList?.contains("group/scroll-to-bottom")
        && !!button.closest("[data-thread-scroll-footer], .conversation-footer")
        && button.closest("[data-request-input-activity-root]") === root
        && !button.closest("dialog, [role='dialog']");
    }
    const runtime = threadScrollRuntime();
    const scroller = threadScrollGuardScroller(runtime.activeScroller) || threadScrollGuardScroller(currentThreadScroller());
    if (!scroller) return false;
    const target = event?.target;
    if (!target || target === document || target === window) return true;
    return target === scroller || scroller.contains?.(target) || scroller.contains?.(document.activeElement);
  }

  function markThreadScrollUserIntent(event) {
    const waitingForSettings = (!codexPlusBackendSettingsLoaded
      || typeof codexPlusBackendSettings.codexAppThreadScrollRestore !== "boolean")
      && codexPlusBackendSettings.enhancementsEnabled !== false
      && !globalThis.__codexPlusBuiltinInactive?.has("thread-scroll-restore");
    if ((!threadScrollRestoreEnabled() && !waitingForSettings) || !eventTargetsActiveThreadScroller(event)) return;
    cancelThreadScrollRestoreForUserIntent(event?.type === "click" ? currentThreadScrollSessionId() : null);
  }

  function markThreadScrollKeyboardIntent(event) {
    if (editableThreadScrollTarget(event.target)) return;
    if (!["ArrowUp", "ArrowDown", "PageUp", "PageDown", "Home", "End", " ", "Spacebar"].includes(event.key)) return;
    markThreadScrollUserIntent(event);
  }

  function markThreadScrollPointerIntent(event) {
    const scroller = threadScrollGuardScroller(threadScrollRuntime().activeScroller) || threadScrollGuardScroller(currentThreadScroller());
    if (event.target === scroller) markThreadScrollUserIntent(event);
  }

  function updateThreadScrollHandlers() {
    window.__codexThreadScrollHandlers = {
      shouldBlockAutobottom: shouldBlockThreadScrollAutobottom,
      shouldBlockIntoView: shouldBlockThreadScrollIntoView,
      didScroll: restoreThreadScrollAfterProgrammaticScroll,
      markUserIntent: markThreadScrollUserIntent,
      markKeyboardIntent: markThreadScrollKeyboardIntent,
      markPointerIntent: markThreadScrollPointerIntent,
      captureNavigation: captureThreadScrollNavigation,
      saveNow: saveThreadScrollPositionNow,
      prepareRestoreLock: prepareThreadScrollRestoreLock,
      scheduleSyncAttempts: scheduleThreadScrollSyncAttempts,
      visibilityChanged: handleThreadScrollVisibilityChange,
    };
  }

  function installThreadScrollUserIntentCapture() {
    if (window.__codexThreadScrollUserIntentInstalled === codexThreadScrollUserIntentVersion) return;
    const keyTarget = typeof window?.addEventListener === "function" && typeof window?.removeEventListener === "function" ? window : document;
    document.removeEventListener("wheel", window.__codexThreadScrollWheelIntentHandler, true);
    document.removeEventListener("touchmove", window.__codexThreadScrollTouchIntentHandler, true);
    if (typeof window?.removeEventListener === "function") window.removeEventListener("keydown", window.__codexThreadScrollKeyIntentHandler, true);
    document.removeEventListener("keydown", window.__codexThreadScrollKeyIntentHandler, true);
    document.removeEventListener("pointerdown", window.__codexThreadScrollPointerIntentHandler, true);
    window.__codexThreadScrollWheelIntentHandler = (event) => window.__codexThreadScrollHandlers?.markUserIntent?.(event);
    window.__codexThreadScrollTouchIntentHandler = (event) => window.__codexThreadScrollHandlers?.markUserIntent?.(event);
    window.__codexThreadScrollKeyIntentHandler = (event) => window.__codexThreadScrollHandlers?.markKeyboardIntent?.(event);
    window.__codexThreadScrollPointerIntentHandler = (event) => window.__codexThreadScrollHandlers?.markPointerIntent?.(event);
    document.addEventListener("wheel", window.__codexThreadScrollWheelIntentHandler, { capture: true, passive: true });
    document.addEventListener("touchmove", window.__codexThreadScrollTouchIntentHandler, { capture: true, passive: true });
    keyTarget.addEventListener("keydown", window.__codexThreadScrollKeyIntentHandler, true);
    document.addEventListener("pointerdown", window.__codexThreadScrollPointerIntentHandler, true);
    window.__codexThreadScrollUserIntentInstalled = codexThreadScrollUserIntentVersion;
  }

  function installThreadScrollNavigationCapture() {
    const keyTarget = typeof window?.addEventListener === "function" && typeof window?.removeEventListener === "function" ? window : document;
    document.removeEventListener("pointerdown", window.__codexThreadScrollNavigationHandler, true);
    document.removeEventListener("click", window.__codexThreadScrollClickNavigationHandler, true);
    if (typeof window?.removeEventListener === "function") window.removeEventListener("keydown", window.__codexThreadScrollKeyboardHandler, true);
    document.removeEventListener("keydown", window.__codexThreadScrollKeyboardHandler, true);
    const navigationHandler = (event) => {
      if (!threadScrollRestoreEnabled()) return;
      const row = event.target?.closest?.(selectors.sidebarThread);
      if (!row) return;
      window.__codexThreadScrollHandlers?.captureNavigation?.(sessionRefFromRow(row).session_id);
    };
    const clickHandler = (event) => {
      window.__codexThreadScrollHandlers?.markUserIntent?.(event);
      if (!threadScrollRestoreEnabled()) return;
      const row = event.target?.closest?.(selectors.sidebarThread);
      if (!row) return;
      window.__codexThreadScrollHandlers?.captureNavigation?.(sessionRefFromRow(row).session_id);
    };
    const keyboardHandler = (event) => {
      if (!threadScrollRestoreEnabled()) return;
      if (event.key !== "Enter" && event.key !== " ") return;
      const row = event.target?.closest?.(selectors.sidebarThread);
      if (!row) return;
      window.__codexThreadScrollHandlers?.captureNavigation?.(sessionRefFromRow(row).session_id);
    };
    window.__codexThreadScrollNavigationHandler = navigationHandler;
    window.__codexThreadScrollClickNavigationHandler = clickHandler;
    window.__codexThreadScrollKeyboardHandler = keyboardHandler;
    document.addEventListener("pointerdown", navigationHandler, true);
    document.addEventListener("click", clickHandler, true);
    keyTarget.addEventListener("keydown", keyboardHandler, true);
  }

  function scheduleThreadScrollSync(forceRestore = false) {
    if (window.__codexThreadScrollSyncPending) return;
    window.__codexThreadScrollSyncPending = true;
    setTimeout(() => {
      window.__codexThreadScrollSyncPending = false;
      syncThreadScrollState(forceRestore);
    }, 0);
  }

  function installThreadScrollRouteHooks() {
    if (window.__codexThreadScrollRouteHooksInstalled === codexThreadScrollRouteHooksVersion) return;
    window.__codexThreadScrollRouteHooksInstalled = codexThreadScrollRouteHooksVersion;
    window.__codexThreadScrollOriginals = window.__codexThreadScrollOriginals || {};
    const originals = window.__codexThreadScrollOriginals;
    ["pushState", "replaceState"].forEach((method) => {
      const currentMethod = history[method];
      const original = originals[`history_${method}`] || currentMethod;
      originals[`history_${method}`] = original;
      if (typeof original !== "function") return;
      history[method] = function codexThreadScrollPatchedHistory(...args) {
        window.__codexThreadScrollHandlers?.saveNow?.();
        const result = original.apply(this, args);
        window.__codexThreadScrollHandlers?.captureNavigation?.(locationThreadId());
        return result;
      };
    });
    window.removeEventListener("popstate", window.__codexThreadScrollPopStateHandler, true);
    window.removeEventListener("hashchange", window.__codexThreadScrollHashChangeHandler, true);
    document.removeEventListener("visibilitychange", window.__codexThreadScrollVisibilityHandler, true);
    window.__codexThreadScrollPopStateHandler = () => {
      window.__codexThreadScrollHandlers?.saveNow?.();
      window.__codexThreadScrollHandlers?.captureNavigation?.(locationThreadId());
    };
    window.__codexThreadScrollHashChangeHandler = () => {
      window.__codexThreadScrollHandlers?.saveNow?.();
      window.__codexThreadScrollHandlers?.captureNavigation?.(locationThreadId());
    };
    window.__codexThreadScrollVisibilityHandler = () => {
      window.__codexThreadScrollHandlers?.visibilityChanged?.();
    };
    window.addEventListener("popstate", window.__codexThreadScrollPopStateHandler, true);
    window.addEventListener("hashchange", window.__codexThreadScrollHashChangeHandler, true);
    document.addEventListener("visibilitychange", window.__codexThreadScrollVisibilityHandler, true);
  }

  function handleThreadScrollVisibilityChange() {
    if (!threadScrollRestoreEnabled()) return;
    const runtime = threadScrollRuntime();
    if (document.visibilityState === "hidden") {
      saveThreadScrollPositionNow();
      runtime.resumeSessionId = runtime.activeSessionId;
      clearThreadScrollRestoreTimers();
      clearThreadScrollSyncTimers();
      return;
    }
    if (!runtime.resumeSessionId) return;
    // 隐藏前的手动滚动取消的是旧导航，不应阻止恢复刚保存的当前位置。
    runtime.userScrollIntentUntil = 0;
    runtime.userCancelledRestoreSessionId = "";
    syncThreadScrollState();
    scheduleThreadScrollSyncAttempts(false);
  }

  async function postJson(path, payload) {
    if (path === "/delete") {
      const hostId = deletePayloadHost(payload);
      if (!hostId) return { status: "failed", message: "无法确定会话主机归属，未删除", session_id: payload?.session_id || "" };
      if (hostId !== "local") return deleteRemoteSession({ ...payload, host_id: hostId });
    }
    async function fetchBackendStatusFromHelper(path, payload) {
      const controller = typeof AbortController === "function" ? new AbortController() : null;
      const timeoutId = setTimeout(() => controller?.abort(), 2000);
      try {
        const response = await fetch(`${helperBase}${path}`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(payload || {}),
          ...(controller ? { signal: controller.signal } : {}),
        });
        return await response.json();
      } catch (error) {
        return {
          status: "failed",
          message: error?.name === "AbortError" ? "后端检查超时" : "未连接",
          timeout: error?.name === "AbortError",
        };
      } finally {
        clearTimeout(timeoutId);
      }
    }
    if (!window.__codexSessionDeleteBridge) {
      recordCodexPlusBridgeFailure();
      if (path === "/backend/status") {
        return await fetchBackendStatusFromHelper(path, payload);
      }
      sendCodexPlusDiagnostic("bridge_missing_for_route", { path });
      return { status: "failed", message: "桥接不可用，请重启启动器" };
    }
    function bridgeWithBackendTimeout(path, payload) {
      let request;
      try {
        request = window.__codexSessionDeleteBridge(path, payload);
      } catch (error) {
        recordCodexPlusBridgeFailure();
        return Promise.resolve({ status: "failed", message: error?.message || "未连接" });
      }
      return withBackendTimeout(request);
    }
    try {
      if (path === "/backend/status") {
        const result = await bridgeWithBackendTimeout(path, payload);
        if (result?.status === "ok") {
          recordCodexPlusBridgeSuccess();
          return result;
        }
        recordCodexPlusBridgeFailure();
        if (result?.timeout) {
          // 超时也要记 lastAttemptAt：15 秒内的尝试视为桥还活着，
          // 避免页面忙碌时被看门狗误判为桥已死而重复注入整份脚本（issue #2169 / #2274）。
          recordCodexPlusBridgeAttempt();
          sendCodexPlusDiagnostic("backend_bridge_timeout", { path });
        }
        const fallback = await fetchBackendStatusFromHelper(path, payload);
        if (fallback?.status === "ok") {
          sendCodexPlusDiagnostic("backend_status_bridge_failed_http_fallback_ok", {
            path,
            httpStatus: 200,
            responseStatus: fallback.status || "",
          });
          return fallback;
        }
        sendCodexPlusDiagnostic("backend_status_bridge_and_http_failed", {
          path,
          errorName: "",
          errorMessage: "",
        });
        return fallback;
      }
      const bridgeResult = await window.__codexSessionDeleteBridge(path, payload);
      recordCodexPlusBridgeSuccess();
      return bridgeResult;
    } catch (error) {
      recordCodexPlusBridgeFailure();
      sendCodexPlusDiagnostic("bridge_call_failed", {
        path,
        errorName: error?.name || "",
        errorMessage: error?.message || String(error),
      });
      if (path === "/backend/status") {
        const fallback = await fetchBackendStatusFromHelper(path, payload);
        if (fallback?.status === "ok") {
          sendCodexPlusDiagnostic("backend_status_bridge_failed_http_fallback_ok", {
            path,
            httpStatus: 200,
            responseStatus: fallback.status || "",
          });
          return fallback;
        }
        sendCodexPlusDiagnostic("backend_status_bridge_and_http_failed", {
          path,
          errorName: error?.name || "",
          errorMessage: error?.message || String(error),
        });
        return fallback;
      }
      throw error;
    }
  }

  function downloadMarkdownFallback(filename, markdown) {
    if (!filename || typeof markdown !== "string") {
      throw new Error("导出结果不完整");
    }
    const blob = new Blob([markdown], { type: "text/markdown;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = filename;
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  async function saveMarkdown(filename, markdown) {
    if (!filename || typeof markdown !== "string") {
      throw new Error("导出结果不完整");
    }
    if (typeof window.showSaveFilePicker !== "function") {
      downloadMarkdownFallback(filename, markdown);
      return { status: "saved" };
    }
    try {
      const handle = await window.showSaveFilePicker({
        suggestedName: filename,
        types: [{
          description: "Markdown",
          accept: { "text/markdown": [".md", ".markdown"] },
        }],
      });
      const writable = await handle.createWritable();
      await writable.write(markdown);
      await writable.close();
      return { status: "saved" };
    } catch (error) {
      if (error?.name === "AbortError") {
        return { status: "cancelled", message: "导出已取消" };
      }
      throw error;
    }
  }

  let codexStateApiPromise = null;
  let chatsSortInFlight = false;
  let chatsSortSignature = "";
  let chatsSortLastFetchAt = 0;

  function codexStateApiFromModule(module, assetPrefix = "") {
    if (assetPrefix.startsWith("vscode-api-")) {
      return typeof module?.n === "function" ? module.n : null;
    }
    if (assetPrefix.startsWith("app-initial-")) {
      return typeof module?.qut === "function" ? module.qut : null;
    }
    if (assetPrefix.startsWith("app-shared-")) {
      return codexStateCallByCapability(module);
    }
    return null;
  }

  // issue #2399：26.930 起 state API 随 AppServerRequestClient 一起搬进 app-shared-*，
  // 而这批产物每次构建都会重排压缩导出名（旧版是 qut），按字面量取必然落空。
  // 改成按能力找：函数源码里带 get-global-state / set-global-state 的就是它。
  function codexStateCallByCapability(module) {
    const values = module && typeof module === "object" ? Object.values(module) : [];
    return values.find((candidate) => {
      if (typeof candidate !== "function") return false;
      let source = "";
      try {
        source = String(candidate);
      } catch {
        return false;
      }
      return source.includes("get-global-state")
        && source.includes("set-global-state")
        && source.includes("params");
    }) || null;
  }

  // 把宿主服务包成旧版状态 API 的调用形状：call(method, { params: { key, value } })。
  // 宿主服务的成员是 RPC stub，返回的操作对象可能带 Symbol.dispose，用完释放。
  function codexStateCallFromHostServices(host) {
    const state = host?.applicationState;
    const settings = host?.settings;
    if (typeof state?.read !== "function" || typeof state?.write !== "function") return null;
    const settle = async (operation) => {
      try {
        return await operation;
      } finally {
        try { operation?.[Symbol.dispose]?.(); } catch {}
      }
    };
    return async (method, request) => {
      const key = request?.params?.key;
      const value = request?.params?.value;
      switch (method) {
        case "get-global-state":
          return await settle(state.read(key));
        case "set-global-state":
          return await settle(state.write(key, value));
        case "get-setting": {
          const all = await settle(settings.readAll());
          return { value: all?.values?.[key] };
        }
        case "set-setting":
          return await settle(settings.write(key, value));
        default:
          throw new Error(`Codex 宿主服务不支持状态方法 ${method}`);
      }
    };
  }

  async function codexStateApi() {
    codexStateApiPromise = codexStateApiPromise || (async () => {
      const errors = [];
      // 前三项是历史前缀（列表字面量本身是契约的一部分，不要改写）；
      // app-shared- 是 26.930+ 的新位置，靠内容识别，不依赖压缩导出名。
      for (const assetPrefix of [...["vscode-api-", "app-initial-"], "app-shared-"]) {
        try {
          const api = await loadCodexAppModule(assetPrefix);
          const call = codexStateApiFromModule(api, assetPrefix);
          if (typeof call === "function") return call;
          errors.push(`${assetPrefix}: state export unavailable`);
        } catch (error) {
          errors.push(`${assetPrefix}: ${error?.message || String(error)}`);
        }
      }
      // rspack 版（26.1201+）不再有 get-global-state 状态函数，全局状态改由宿主服务
      // applicationState 读写（原生同样是 read(key) -> { value }、write(key, value) -> { success }）。
      try {
        const call = codexStateCallFromHostServices(await codexHostServices());
        if (call) return call;
        errors.push("host services: applicationState unavailable");
      } catch (error) {
        errors.push(`host services: ${error?.message || String(error)}`);
      }
      throw new Error(`Codex 状态 API 不可用 (${errors.join("; ")})`);
    })();
    return await codexStateApiPromise;
  }

  async function codexStateCall(method, params) {
    const call = await codexStateApi();
    return await call(method, params);
  }

  async function getCodexGlobalState(key) {
    const result = await codexStateCall("get-global-state", { params: { key } });
    return result && Object.prototype.hasOwnProperty.call(result, "value") ? result.value : result;
  }
