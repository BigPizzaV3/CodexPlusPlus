  // 只读已加载的模块和本地登录。保留 accounts-check 原始错误、重试和服务端结果。
  function codexPlusPersonalChatAtoms(runtime) {
    if (!runtime?.c || !runtime.m) return null;
    let auth, local;
    for (const id of Object.keys(runtime.c)) {
      const code = String(runtime.m[id] || "");
      if (code.includes('"accountStructure"') && code.includes('"authenticatedUserId"') &&
          code.includes('"accountLoading"') && code.includes('"hasChatGptToken"')) {
        if (auth) return null;
        auth = runtime.c[id].exports?.P;
      }
      if (code.includes("unverifiedReadId") && code.includes("requiresOpenaiAuth") &&
          code.includes("personalAccessToken") && code.includes(".session")) {
        if (local) return null;
        local = runtime.c[id].exports?.b;
      }
    }
    return auth && local ? { auth, local } : null;
  }

  function codexPlusPersonalChatNetworkError(error) {
    if (!error || error.status > 0 || error.responseStatus > 0 || error.response?.status > 0 ||
        error.errorCode === "cloudflare_challenge") return false;
    return error.errorKind === "network" ||
      /\bERR_(?:CONNECTION_(?:TIMED_OUT|RESET|CLOSED|REFUSED|ABORTED)|PROXY_CONNECTION_FAILED|TUNNEL_CONNECTION_FAILED|NAME_NOT_RESOLVED|INTERNET_DISCONNECTED|ADDRESS_UNREACHABLE|NETWORK_CHANGED|TIMED_OUT)\b/.test(error.message || "");
  }

  function codexPlusPersonalChatEligible(auth, local, query) {
    const [family, kind, version, id, user] = query.queryKey;
    if (family !== "usage-settings" || kind !== "accounts-check" || query.queryKey.length !== 5 ||
        !["v4-2023-04-27", "v5"].includes(version) || !id || !user) return false;
    const { data, status, fetchStatus, error } = query.state;
    if (status !== "error" || fetchStatus !== "idle" || !codexPlusPersonalChatNetworkError(error)) return false;
    if (auth.authMethod !== "chatgpt" || auth.hasChatGptToken !== true || auth.authLoading !== false ||
        auth.accountLoading !== false || auth.authenticatedAccountId !== id || auth.authenticatedUserId !== user ||
        auth.userId !== user || (auth.accountId && auth.accountId !== id) ||
        auth.isFedrampCompliantWorkspace || auth.isHipaaCompliantWorkspace ||
        (auth.plan && !["plus", "pro"].includes(auth.plan))) return false;

    const info = local?.account;
    const profile = info?.account;
    if (local?.authMethod !== "chatgpt" || local.isLoading !== false || local.unverifiedReadId ||
        info?.userId !== user || info?.workspaceRouting?.chatgptAccountId !== id ||
        profile?.type !== "chatgpt" || profile.workspaceName || !["plus", "pro"].includes(profile.planType)) return false;

    // 无缓存时依赖本地 account/read。有记录时必须同时确认个人工作区且未停用。
    if (data === undefined) return true;
    const row = data?.accounts?.[id]?.account;
    return row?.account_id === id && row.structure === "personal" && row.is_deactivated === false &&
      row.can_access_with_session !== false && !row.is_fedramp_compliant_workspace &&
      !row.is_hipaa_compliant_workspace && !!row.account_user_id &&
      (!auth.accountUserId || auth.accountUserId === row.account_user_id);
  }

  function codexPlusOfflinePersonalChatExtension(ctx) {
    const enabled = () => codexPlusBackendSettingsLoaded === true && codexPlusSettings().offlinePersonalChat === true;
    const denied = new Set();
    const identity = (key) => JSON.stringify([key[3], key[4]]);
    let atoms, scannedModules = 0, scope, cache, unsubscribe, applied, pending = false, disposed = false;
    function release() {
      const previous = applied;
      applied = null;
      // 原生刷新或切换账号后不能用旧快照覆盖新状态。
      if (previous && scope.get(atoms.auth) === previous.value) scope.set(atoms.auth, previous.original);
    }
    function detach() {
      unsubscribe?.();
      unsubscribe = null;
      release();
      scope = cache = null;
    }
    function update() {
      if (!enabled() || disposed) return release();
      const auth = scope.get(atoms.auth);
      if (applied && auth !== applied.value) applied = null;
      if (!auth || (auth.accountStructure != null && !applied)) return;
      const queries = cache.findAll({ queryKey: ["usage-settings", "accounts-check"] })
        .filter(({ queryKey: key }) => key[3] === auth.authenticatedAccountId && key[4] === auth.authenticatedUserId);
      const active = queries.filter((q) => q.getObserversCount() > 0);
      if (active.length !== 1 || denied.has(identity(active[0].queryKey)) ||
          !codexPlusPersonalChatEligible(auth, scope.get(atoms.local, "local"), active[0])) return release();
      if (!applied) {
        const value = { ...auth, accountStructure: "personal" };
        applied = { original: auth, value };
        scope.set(atoms.auth, value);
      }
    }
    function record({ query, action }) {
      const key = query.queryKey;
      if (key[0] !== "usage-settings" || key[1] !== "accounts-check") return;
      const error = action?.error ?? query.state.error;
      if (error && !codexPlusPersonalChatNetworkError(error)) denied.add(identity(key));
      if (action?.type === "success" && !action.manual) denied.delete(identity(key));
    }
    function observe(event) {
      if (event.query.queryKey[1] !== "accounts-check") return;
      record(event);
      try { update(); } catch { release(); }
    }
    async function tick() {
      if (disposed || pending) return;
      if (!enabled()) return detach();
      pending = true;
      try {
        if (!atoms) {
          // 扫描要把每个模块转成源码，没有新模块加载时不重复扫。
          const runtime = await codexRspackRuntime();
          const count = Object.keys(runtime?.c || {}).length;
          if (count === scannedModules) return;
          scannedModules = count;
          atoms = codexPlusPersonalChatAtoms(runtime);
        }
        if (!atoms || disposed || !enabled()) return;
        if (!scope) {
          const current = codexPlusFindAppScope();
          const clientCache = current?.queryClient?.getQueryCache?.();
          if (!clientCache || typeof current.set !== "function") return;
          scope = current;
          cache = clientCache;
          unsubscribe = cache.subscribe(observe);
          for (const query of cache.findAll({ queryKey: ["usage-settings", "accounts-check"] })) record({ query });
        }
        update();
      } catch {
        detach();
      } finally {
        pending = false;
      }
    }
    ctx.effect(() => {
      void tick();
      return () => { disposed = true; detach(); };
    });
    ctx.setInterval(tick, 1500);
  }
