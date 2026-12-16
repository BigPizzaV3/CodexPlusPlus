  function ensureConversationViewRuntime() {
    if (conversationViewState.runtimeStarted) return;
    document.addEventListener("compositionstart", onConversationViewCompositionStart, true);
    document.addEventListener("compositionend", onConversationViewCompositionEnd, true);
    conversationViewState.ro = conversationViewState.ro || new ResizeObserver(() => scheduleConversationViewAlign());
    conversationViewState.mo = conversationViewState.mo || new MutationObserver((records) => {
      // 跳过只发生在 Codex++ 自身节点内的变更，避免自喂排程。
      const touchesHost = records.some((record) => {
        const el = record.target?.nodeType === Node.ELEMENT_NODE ? record.target : record.target?.parentElement;
        return !el?.closest?.("[data-codex-plus-ext]");
      });
      if (touchesHost) scheduleConversationViewAlign();
    });
    if (document.body && !conversationViewState.moObserved) {
      conversationViewState.mo.observe(document.body, {
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ["class", "hidden", "data-state", "aria-hidden"],
      });
      conversationViewState.moObserved = true;
    }
    conversationViewState.runtimeStarted = true;
  }

  function refreshConversationView() {
    if (!codexPlusSettings().conversationView) {
      cleanupConversationView();
      return;
    }
    ensureConversationViewRuntime();
    scheduleConversationViewAlign();
  }


  const officialUsageWindowMarker = "data-codex-plus-official-usage-window";
  // 重新注入会替换局部配置；已有 Query 钩子必须通过同一个运行时读取新策略。
  const officialUsageRuntime = window.__codexPlusOfficialUsageRuntime ||= {
    rawPayloads: new WeakMap(),
    rewriteDepth: 0,
  };
  officialUsageRuntime.pendingPublications ||= new WeakMap();
  officialUsageRuntime.rewrite = rewriteTrackedOfficialUsagePayload;
  window.__codexPlusOfficialUsageWindowCleanup?.();

  function isOfficialLowQuotaSidebarCard(node) {
    if (node?.nodeType !== Node.ELEMENT_NODE || node.getAttribute("role") !== "status") return false;
    const className = typeof node.className === "string" ? node.className : "";
    if (!className.includes("rounded-2xl") || !className.includes("ring-border")) return false;
    const content = node.textContent || "";
    return content.includes("usage remaining")
      || (content.includes("剩余") && content.includes("使用量"))
      || content.includes("重新加入 Plus")
      || content.includes("Rejoin Plus");
  }

  function isOfficialLowQuotaComposerBanner(node) {
    return isOfficialLowQuotaUpsellBanner(node) || isOfficialLowQuotaComposerAside(node);
  }

  function isOfficialLowQuotaUpsellBanner(node) {
    if (node?.nodeType !== Node.ELEMENT_NODE || node.getAttribute("role") !== "status") return false;
    const labelledBy = node.getAttribute("aria-labelledby") || "";
    const describedBy = node.getAttribute("aria-describedby") || "";
    if (!labelledBy.startsWith("upsell-banner-title-") || !describedBy.startsWith("upsell-banner-description-")) return false;
    const content = node.textContent || "";
    return content.includes("Codex 和工作使用额度已用完")
      || content.includes("You’re out of Codex and Work usage")
      || content.includes("You're out of Codex and Work usage")
      || content.includes("立即升级以获取更多使用量")
      || content.includes("Upgrade for more now");
  }

  function isOfficialLowQuotaComposerAside(node) {
    if (node?.nodeType !== Node.ELEMENT_NODE || node.tagName !== "ASIDE") return false;
    const className = typeof node.className === "string" ? node.className : "";
    if (!className.includes("rounded-3xl")) return false;
    const content = node.textContent || "";
    if (content.length > 400) return false;
    return content.includes("Codex 和工作使用额度已用完")
      || content.includes("You’re out of Codex and Work usage")
      || content.includes("You're out of Codex and Work usage");
  }

  function isOfficialLowQuotaWindow(node) {
    return isOfficialLowQuotaSidebarCard(node) || isOfficialLowQuotaComposerBanner(node);
  }

  let officialUsageWindowObserver = null;
  let officialUsageWindowHidden = false;
  let officialUsageWindowStartPending = false;
  let officialUsageWindowActive = true;
  const officialUsageWindowDisplays = new WeakMap();

  function restoreOfficialUsageWindow(node) {
    if (node.getAttribute(officialUsageWindowMarker) !== "hidden") return;
    node.removeAttribute(officialUsageWindowMarker);
    const display = officialUsageWindowDisplays.get(node);
    if (display?.value) node.style.setProperty("display", display.value, display.priority);
    else node.style.removeProperty("display");
    officialUsageWindowDisplays.delete(node);
  }

  function syncOfficialUsageWindow(node) {
    if (!isOfficialLowQuotaWindow(node)) {
      restoreOfficialUsageWindow(node);
      return;
    }
    if (node.getAttribute(officialUsageWindowMarker) !== "hidden") {
      officialUsageWindowDisplays.set(node, {
        value: node.style.getPropertyValue("display"),
        priority: node.style.getPropertyPriority("display"),
      });
      node.setAttribute(officialUsageWindowMarker, "hidden");
      node.style.setProperty("display", "none", "important");
    }
  }

  function hideOfficialUsageWindowsWithin(root) {
    if (typeof Node === "undefined" || !root || root.nodeType !== Node.ELEMENT_NODE) return;
    const nodes = [root, ...root.querySelectorAll(`[role="status"], aside, [${officialUsageWindowMarker}]`)];
    for (const node of nodes) syncOfficialUsageWindow(node);
  }

  function restoreOfficialUsageWindows() {
    for (const node of document.querySelectorAll(`[${officialUsageWindowMarker}="hidden"]`)) {
      restoreOfficialUsageWindow(node);
    }
  }

  function startOfficialUsageWindowBlock() {
    if (officialUsageWindowObserver || typeof MutationObserver !== "function" || !document.body) return;
    officialUsageWindowObserver = new MutationObserver((records) => {
      if (!officialUsageWindowActive || !officialUsageWindowHidden) return;
      const changedContainers = new Set();
      for (const record of records) {
        const target = record.target?.nodeType === Node.ELEMENT_NODE ? record.target : record.target?.parentElement;
        // 跳过自身节点及会话正文流式输出区（官方用量提示位于侧栏/状态区，不在消息正文里），避免打字流期间反复全树遍历。
        if (target?.closest?.("[data-codex-plus-ext], .thread-scroll-container")) continue;
        // React 可只更新已有文本或插入卡片内部节点，因此也检查变更目标的祖先。
        let parent = target;
        for (; parent; parent = parent.parentElement) {
          if (parent.matches?.(`[role="status"], aside, [${officialUsageWindowMarker}]`)) changedContainers.add(parent);
        }
        for (const node of record.addedNodes || []) {
          if (node?.nodeType !== Node.ELEMENT_NODE) continue;
          if (node.hasAttribute?.("data-codex-plus-ext")) continue;
          hideOfficialUsageWindowsWithin(node);
        }
      }
      for (const node of changedContainers) syncOfficialUsageWindow(node);
    });
    officialUsageWindowObserver.observe(document.body, {
      childList: true, subtree: true, characterData: true,
      attributes: true, attributeFilter: ["role", "class", "aria-labelledby", "aria-describedby"],
    });
    hideOfficialUsageWindowsWithin(document.body);
  }

  function stopOfficialUsageWindowBlock() {
    officialUsageWindowObserver?.disconnect();
    officialUsageWindowObserver = null;
    restoreOfficialUsageWindows();
  }

  function startOfficialUsageWindowsAfterReady() {
    officialUsageWindowStartPending = false;
    if (officialUsageWindowActive) syncOfficialUsageWindowMode(officialUsagePolicyKey());
  }

  window.__codexPlusOfficialUsageWindowCleanup = () => {
    officialUsageWindowActive = false;
    officialUsageWindowHidden = false;
    document.removeEventListener("DOMContentLoaded", startOfficialUsageWindowsAfterReady);
    stopOfficialUsageWindowBlock();
  };

  // 卡片不读用量字段。观察器只在开关打开时挂一次；心跳不查页面。
  // 关掉或离开官登时只按标记恢复，不再整页重认。
  function syncOfficialUsageWindowMode(key) {
    if (!officialUsageWindowActive) return;
    const hide = key === "official-hide";
    if (!hide) {
      if (!officialUsageWindowHidden && !officialUsageWindowObserver) return;
      officialUsageWindowHidden = false;
      officialUsageWindowStartPending = false;
      stopOfficialUsageWindowBlock();
      return;
    }
    officialUsageWindowHidden = true;
    if (officialUsageWindowObserver) return;
    if (!document.body) {
      if (officialUsageWindowStartPending) return;
      officialUsageWindowStartPending = true;
      document.addEventListener("DOMContentLoaded", startOfficialUsageWindowsAfterReady, { once: true });
      return;
    }
    startOfficialUsageWindowBlock();
  }

  function scanLightweight() {
    // 轻量扫描里的拓展步骤（轮次回退、滚动位置恢复……），同样经 ctx.onScan 登记。
    runCodexPlusScanSteps("light");
    installStyle();
    installCodexServiceTierDispatcherPatch();
    installCodexAppServerClientPrototypePatch();
    installCodexRemoteSessionRecoveryListener();
    if (window.__codexPlusRemoteSessionRecoveryDispatcher) {
      installCodexRemoteSessionDispatcherSubscription(
        window.__codexPlusRemoteSessionRecoveryDispatcher,
        "existing-renderer"
      );
    }
    // 拓展注册的图标栏入口也在这里补（见 installCodexPlusNavigationEntries）。
    installCodexPlusNavigationEntries();
    // 输入区 footer 会随会话切换、首页与对话页切换而重建，拓展的输入区按钮每轮补一次（按指纹幂等）。
    refreshCodexPlusComposerActions();
    // 消息插槽与侧边面板：消息、顶栏都会重建，按指纹幂等补齐；对话内容变化由插槽自己的观察器跟。
    refreshCodexPlusMessageSlots();
    refreshCodexPlusSidePanels();
    refreshCodexPlusUiSlots();
    installCodexPlusPageNavigationCloseHandler();
    scheduleBackendHeartbeat();
  }

  // 当前供应商是模型聚合时，按成员判断是否等同于「官登混入 Key」（#2704）：
  // 成员里既有官方登录、又至少有一个走 API Key 的成员，官方额度用完时仍能经 API 成员发送。
  // 与后端 active_aggregate_relay_profile 一致：activeAggregateRelayId 为空时取当前供应商 id，
  // 不一致则视为没有生效的聚合。
  function officialUsageAggregateMembers(profile) {
    if (String(profile?.relayMode || "") !== "aggregate") return null;
    const activeId = String(profile.id || "");
    const aggregateId = String(codexPlusBackendSettings.activeAggregateRelayId || "").trim() || activeId;
    if (!aggregateId || aggregateId !== activeId) return null;
    const aggregates = Array.isArray(codexPlusBackendSettings.aggregateRelayProfiles)
      ? codexPlusBackendSettings.aggregateRelayProfiles
      : [];
    const aggregate = aggregates.find((item) => String(item?.id || "") === aggregateId);
    if (!aggregate || !Array.isArray(aggregate.members)) return null;
    const relays = Array.isArray(codexPlusBackendSettings.relayProfiles) ? codexPlusBackendSettings.relayProfiles : [];
    return aggregate.members
      .map((member) => relays.find((item) => String(item?.id || "") === String(member?.relayId || "")))
      .filter((member) => member && String(member.relayMode || "") !== "aggregate");
  }

  function officialUsageAggregateMixed(profile) {
    const members = officialUsageAggregateMembers(profile);
    if (!members) return false;
    const hasOfficialLogin = members.some((member) => String(member.relayMode || "") === "official");
    // 官登混入 Key 的成员本身也带 API Key；其余非官方成员都走 API Key。
    const hasApiKey = members.some((member) => String(member.relayMode || "") !== "official"
      || member.officialMixApiKey === true);
    return hasOfficialLogin && hasApiKey;
  }

  // 供应商配置切换关闭（relayProfilesEnabled=false）时，Codex++ 不接管供应商，
  // 活跃 profile 恒为 null；外部工具管理的第三方 API 不会体现在 profile 上。
  // 此时按 Codex 实际生效的模型目录判断请求路径：目录 status=ok 且 model_provider
  // 指向非官方供应商（外部 config.toml 的 model_provider，见 model_catalog.rs 的
  // read_codex_model_catalog_from_home），说明模型请求不走官方订阅，官方额度
  // 提示/发送锁与真实路径脱节（#3754）——官方额度耗尽会锁住发往外部 API 的新消息。
  // 这种会话按"官登混入 Key"同等待遇：隐藏官方额度告警并解锁发送；外部 API 自己
  // 的限流/鉴权错误照常显示。Codex++ 托管的供应商（profile id / codex_plus_managed /
  // codex-plus-gateway）不算外部，仍由 profile 逻辑决定。
  function officialUsageExternalProviderSession() {
    if (codexRemoteSessionActiveProfile()) return false;
    const catalog = typeof codexModelCatalog === "undefined" ? null : codexModelCatalog;
    if (!catalog || String(catalog.status || "") !== "ok") return false;
    const provider = String(catalog.model_provider || catalog.modelProvider || "").trim();
    if (!provider || provider === "openai" || provider === "codex_plus_managed"
        || provider === "codex-plus-gateway") return false;
    const relays = Array.isArray(codexPlusBackendSettings.relayProfiles)
      ? codexPlusBackendSettings.relayProfiles : [];
    return !relays.some((item) => String(item?.id || "") === provider);
  }

  function officialUsagePolicy() {
    // 新一代设置尚未返回时沿用最后一次真实配置，避免重新注入短暂恢复额度锁。
    if (!codexPlusBackendSettingsLoaded && officialUsageRuntime.lastPolicy) return officialUsageRuntime.lastPolicy;
    const profile = codexRemoteSessionActiveProfile();
    const aggregateMixed = officialUsageAggregateMixed(profile);
    const gateway = String(profile?.id || "") === "codex-plus-gateway";
    const externalProvider = officialUsageExternalProviderSession();
    const official = String(profile?.relayMode || "") === "official" || aggregateMixed || gateway
      || externalProvider;
    const mixed = aggregateMixed || gateway || (official && profile?.officialMixApiKey === true)
      || externalProvider;
    const policy = {
      official,
      hideAlerts: mixed,
      unlockSend: mixed,
    };
    if (codexPlusBackendSettingsLoaded) officialUsageRuntime.lastPolicy = policy;
    return policy;
  }

  function officialUsagePolicyKey(policy = officialUsagePolicy()) {
    if (!policy.hideAlerts && !policy.unlockSend) return "off";
    return "official-hide";
  }

  function isOfficialUsageStatus(value) {
    if (!value || typeof value !== "object" || Array.isArray(value)) return false;
    const rateLimit = value.rate_limit;
    if (!rateLimit || typeof rateLimit !== "object" || typeof rateLimit.allowed !== "boolean") return false;
    return typeof value.plan_type === "string"
      || typeof value.user_id === "string"
      || typeof value.account_id === "string";
  }

  function isImageGenerationUpsell(value) {
    return String(value?.banner_type || "") === "image_generation_limit_reached";
  }

  function isMainRateLimitQueryKey(queryKey) {
    return Array.isArray(queryKey)
      && queryKey[0] === "rate-limit-status"
      && queryKey[1] !== "image-generation";
  }

  // Codex 26.1016 起还会按模型单独限额：additional_rate_limits 里当前模型那一条
  // limit_reached 为 true 或 allowed 为 false 时，同样锁住发送（#2646）。
  // 混入时一并解锁，只改这两个字段，其余额度信息不动。
  function unlockAdditionalRateLimits(limits) {
    if (!Array.isArray(limits)) return null;
    let changed = false;
    const next = limits.map((entry) => {
      const rateLimit = entry?.rate_limit;
      if (!rateLimit || typeof rateLimit !== "object") return entry;
      if (rateLimit.allowed !== false && rateLimit.limit_reached !== true) return entry;
      changed = true;
      return { ...entry, rate_limit: { ...rateLimit, allowed: true, limit_reached: false } };
    });
    return changed ? next : null;
  }

  // 低额度提示和发送锁都只看当前是不是官登混入 Key（含官登 + API 成员的模型聚合）。纯官登不改这份用量。
  // 桌面端发送按钮读 rate_limit.allowed；limit_reached 为 true 也会被当成已用完。
  // 混入时在查询发布前把 allowed 写成 true，并清掉 limit_reached。
  // 百分比、重置时间、账号、积分和消费上限不动。图片额度横幅单独留下。
  function rewriteOfficialUsageStatus(value, policy = officialUsagePolicy()) {
    if (!policy.official || (!policy.hideAlerts && !policy.unlockSend) || !isOfficialUsageStatus(value)) return null;
    const next = { ...value };
    let changed = false;
    if (value.rate_limit_reached_type != null) {
      next.rate_limit_reached_type = null;
      changed = true;
    }
    if (value.model_picker_upsell != null) {
      next.model_picker_upsell = null;
      changed = true;
    }
    const rateLimit = value.rate_limit;
    if (policy.unlockSend && (rateLimit.allowed !== true || rateLimit.limit_reached === true)) {
      next.rate_limit = { ...rateLimit, allowed: true, limit_reached: false };
      changed = true;
    }
    const additionalRateLimits = policy.unlockSend
      ? unlockAdditionalRateLimits(value.additional_rate_limits)
      : null;
    if (additionalRateLimits) {
      next.additional_rate_limits = additionalRateLimits;
      changed = true;
    }
    if (policy.hideAlerts) {
      if (value.sidebar_usage_warnings != null) {
        next.sidebar_usage_warnings = null;
        changed = true;
      }
      if (value.rate_limit_warning != null) {
        next.rate_limit_warning = null;
        changed = true;
      }
      if (value.rate_limit_upsell != null && !isImageGenerationUpsell(value.rate_limit_upsell)) {
        next.rate_limit_upsell = null;
        changed = true;
      }
    }
    return changed ? next : null;
  }

  function rewriteOfficialUsagePayload(value, policy = officialUsagePolicy()) {
    if (!value || typeof value !== "object") return value;
    if (isOfficialUsageStatus(value)) return rewriteOfficialUsageStatus(value, policy) || value;
    if (value.usage && value.usage !== value && isOfficialUsageStatus(value.usage)) {
      const usage = rewriteOfficialUsageStatus(value.usage, policy);
      return usage ? { ...value, usage } : value;
    }
    return value;
  }

  function rewriteTrackedOfficialUsagePayload(value) {
    const raw = officialUsageRuntime.rawPayloads.get(value) || value;
    if (officialUsagePolicyKey() === "off") return raw;
    const next = rewriteOfficialUsagePayload(value);
    if (next !== value) officialUsageRuntime.rawPayloads.set(next, raw);
    return next;
  }

  function looksLikeQueryClient(value) {
    return !!value
      && typeof value.getQueryCache === "function"
      && typeof value.setQueryData === "function";
  }

  // 图片额度使用同一条 /wham/usage，只能靠查询键 image-generation 排除。
  // 这里只在第一次挂上缓存时找客户端，不进每轮 DOM 扫描。
  function queryClientFromFiber(fiber) {
    const seen = new Set();
    const stack = [fiber];
    let visited = 0;
    while (stack.length && visited < 8000) {
      const node = stack.pop();
      if (!node || typeof node !== "object" || seen.has(node)) continue;
      seen.add(node);
      visited += 1;
      const props = node.memoizedProps || node.pendingProps;
      if (looksLikeQueryClient(props?.client)) return props.client;
      if (looksLikeQueryClient(props?.value)) return props.value;
      if (looksLikeQueryClient(node.stateNode)) return node.stateNode;
      const state = node.memoizedState;
      if (state && typeof state === "object" && looksLikeQueryClient(state.memoizedState)) return state.memoizedState;
      if (node.child) stack.push(node.child);
      if (node.sibling) stack.push(node.sibling);
    }
    return null;
  }

  let officialUsageClient = null;

  function findCodexQueryClient() {
    const explicit = window.__REACT_QUERY_CLIENT__ || window.__codexQueryClient;
    if (looksLikeQueryClient(explicit)) return explicit;
    if (looksLikeQueryClient(officialUsageClient)) return officialUsageClient;
    const roots = [document.getElementById?.("root"), document.body, document.documentElement].filter(Boolean);
    for (const root of roots) {
      let key = "";
      try {
        key = Object.keys(root).find((name) => name.startsWith("__reactContainer$") || name.startsWith("__reactFiber$")) || "";
      } catch {
        key = "";
      }
      if (!key) continue;
      let fiber = root[key];
      if (fiber?.stateNode?.current) fiber = fiber.stateNode.current;
      const client = queryClientFromFiber(fiber);
      if (client) {
        officialUsageClient = client;
        return client;
      }
    }
    return null;
  }

  function mainRateLimitQueries(client) {
    const cache = client.getQueryCache?.();
    if (cache && typeof cache.findAll === "function") {
      return cache.findAll({ queryKey: ["rate-limit-status"] }).filter((query) => isMainRateLimitQueryKey(query?.queryKey));
    }
    if (typeof client.getQueriesData === "function") {
      return client.getQueriesData({ queryKey: ["rate-limit-status"] })
        .filter(([queryKey]) => isMainRateLimitQueryKey(queryKey))
        .map(([queryKey, data]) => ({ queryKey, state: { data } }));
    }
    return [];
  }

  // Query.setData 是 GET /wham/usage 和 SSE snapshot 共用的发布点。
  // 在通知订阅者之前改写，RK 第一次读到的 allowed 就是结果。
  function patchOfficialUsageQueryPublication(client) {
    const cache = client.getQueryCache?.();
    if (!cache) return;
    const listed = typeof cache.getAll === "function"
      ? cache.getAll()
      : (typeof cache.findAll === "function" ? cache.findAll({ queryKey: ["rate-limit-status"] }) : []);
    const query = listed.find((item) => typeof Object.getPrototypeOf(item)?.setData === "function");
    if (!query) return;
    const proto = Object.getPrototypeOf(query);
    if (typeof proto.setData !== "function" || proto.setData.__codexPlusUsagePublication) return;
    const original = proto.setData;
    function codexPlusPublishUsageData(data, ...rest) {
      if (!isMainRateLimitQueryKey(this?.queryKey)) return original.call(this, data, ...rest);
      const raw = officialUsageRuntime.rawPayloads.get(data) || data;
      const next = officialUsageRuntime.rewrite(data);
      const previousPublication = officialUsageRuntime.pendingPublications.get(this);
      const publication = { raw };
      officialUsageRuntime.pendingPublications.set(this, publication);
      officialUsageRuntime.rewriteDepth += 1;
      try {
        const stored = original.call(this, next, ...rest);
        // TanStack 结构共享可能返回另一对象；快照绑定实际缓存对象，不绑定输入副本。
        // 若订阅者已嵌套发布更新，沿用它登记的快照，不能用外层旧值覆盖。
        if (publication.raw === raw && stored && typeof stored === "object") {
          if (next !== raw) officialUsageRuntime.rawPayloads.set(stored, raw);
          else officialUsageRuntime.rawPayloads.delete(stored);
        }
        if (previousPublication) previousPublication.raw = publication.raw;
        return stored;
      } finally {
        officialUsageRuntime.rewriteDepth -= 1;
        if (previousPublication) officialUsageRuntime.pendingPublications.set(this, previousPublication);
        else officialUsageRuntime.pendingPublications.delete(this);
      }
    }
    codexPlusPublishUsageData.__codexPlusUsagePublication = true;
    proto.setData = codexPlusPublishUsageData;
  }

  function patchOfficialUsageQueryClient(client) {
    if (!client || typeof client.setQueryData !== "function") return;
    patchOfficialUsageQueryPublication(client);
    if (client.__codexPlusUsageRewrite) return;
    const original = client.setQueryData;
    client.setQueryData = function codexPlusSetUsageQueryData(queryKey, updater, ...rest) {
      if (!isMainRateLimitQueryKey(queryKey)) {
        return original.call(this, queryKey, updater, ...rest);
      }
      const nextUpdater = typeof updater === "function"
        ? (previous) => {
          // setData 的同步订阅者可能马上写回，此时结构共享对象尚未返回。
          const query = this.getQueryCache?.()?.find?.({ queryKey, exact: true });
          const publishing = query && officialUsageRuntime.pendingPublications.get(query);
          const raw = publishing ? publishing.raw : (officialUsageRuntime.rawPayloads.get(previous) || previous);
          return officialUsageRuntime.rewrite(updater(raw));
        }
        : officialUsageRuntime.rewrite(updater);
      officialUsageRuntime.rewriteDepth += 1;
      try {
        return original.call(this, queryKey, nextUpdater, ...rest);
      } finally {
        officialUsageRuntime.rewriteDepth -= 1;
      }
    };
    const cache = client.getQueryCache?.();
    if (cache && typeof cache.subscribe === "function") {
      cache.subscribe((event) => {
        if (officialUsageRuntime.rewriteDepth > 0) return;
        const query = event?.query;
        if (!isMainRateLimitQueryKey(query?.queryKey)) return;
        const current = query.state?.data;
        const next = officialUsageRuntime.rewrite(current);
        if (next === current) return;
        client.setQueryData(query.queryKey, next);
      });
    }
    client.__codexPlusUsageRewrite = true;
  }

  function rewriteCachedOfficialUsage(client) {
    if (!client || !officialUsagePolicy().official) return;
    for (const query of mainRateLimitQueries(client)) {
      const current = query.state?.data;
      const next = officialUsageRuntime.rewrite(current);
      if (next !== current) client.setQueryData(query.queryKey, next);
    }
  }

  function invalidateMainRateLimitQueries(client) {
    if (!client || typeof client.invalidateQueries !== "function") return;
    for (const query of mainRateLimitQueries(client)) {
      try {
        Promise.resolve(client.invalidateQueries({ queryKey: query.queryKey, exact: true })).catch(() => {});
      } catch {
      }
    }
  }

  let officialUsagePolicyApplied = "";
  let officialUsageClientTimer = null;

  function syncOfficialUsagePolicy() {
    const key = officialUsagePolicyKey();
    syncOfficialUsageWindowMode(key);
    const client = findCodexQueryClient();
    if (client) {
      officialUsageClient = client;
      patchOfficialUsageQueryClient(client);
      if (officialUsageClientTimer) {
        clearTimeout(officialUsageClientTimer);
        officialUsageClientTimer = null;
      }
    } else if (!officialUsageClientTimer) {
      let attempts = 0;
      const retry = () => {
        attempts += 1;
        officialUsageClientTimer = null;
        if (findCodexQueryClient()) {
          syncOfficialUsagePolicy();
          return;
        }
        if (attempts < 20) officialUsageClientTimer = setTimeout(retry, 300);
      };
      officialUsageClientTimer = setTimeout(retry, 300);
      return;
    } else {
      return;
    }
    const recoveredHomeReads = window.__codexPlusComposerReadiness?.tick(client, officialUsagePolicy().unlockSend) || 0;
    if (recoveredHomeReads > 0) {
      sendCodexPlusDiagnostic("composer_home_read_retried", { count: recoveredHomeReads });
    }
    if (key === officialUsagePolicyApplied) {
      if (key !== "off") rewriteCachedOfficialUsage(client);
      return;
    }
    const previous = officialUsagePolicyApplied;
    officialUsagePolicyApplied = key;
    if (key === "off") {
      // 先同步恢复真实用量；断网或刷新悬挂时也不能沿用混入模式的解锁结果。
      for (const query of mainRateLimitQueries(client)) {
        const raw = officialUsageRuntime.rawPayloads.get(query.state?.data);
        if (raw) client.setQueryData(query.queryKey, raw);
      }
      if (previous) invalidateMainRateLimitQueries(client);
      return;
    }
    rewriteCachedOfficialUsage(client);
    if (previous) invalidateMainRateLimitQueries(client);
  }

  if (window.__CODEX_PLUS_TEST_RATE_LIMIT_UNLOCK__) {
    window.__codexPlusRateLimitUnlockTest = {
      setBackendSettings: (settings) => {
        codexPlusBackendSettings = { ...codexPlusBackendSettings, ...settings };
        codexPlusBackendSettingsLoaded = true;
      },
      setHideAlerts: (hidden) => {
        window.__CODEX_PLUS_HIDE_OFFICIAL_USAGE_ALERT__ = hidden === true;
      },
      install: () => syncOfficialUsagePolicy(),
      policyKey: () => officialUsagePolicyKey(),
      isRateLimitQueryKey: (queryKey) => isMainRateLimitQueryKey(queryKey),
      rewrite: (value) => rewriteOfficialUsagePayload(value),
    };
  }

  /** 插件市场解锁的补丁（内置拓展「插件市场解锁」登记成扫描步骤；补丁撤不掉，停用后刷新页面才完全恢复）。 */
  function installCodexPluginMarketplacePatches() {
    if (codexPluginMarketplacePatchEnabled()) {
      const pluginUnlockStrategy = codexPluginUnlockStrategy();
      const settings = codexPlusSettings();
      logCodexPluginUnlockStrategy(pluginUnlockStrategy);
      if ((pluginUnlockStrategy === "modern" || pluginUnlockStrategy === "unknown") && settings.pluginMarketplaceUnlock) {
        const marketplaceRequestPatchStrategy = codexPluginMarketplaceRequestPatchStrategy();
        installPluginBuildFlavorFilterPatch();
        if (marketplaceRequestPatchStrategy === "bridge") {
          installPluginMarketplaceBridgePatch();
        } else if (marketplaceRequestPatchStrategy === "client") {
          installPluginMarketplaceRequestPatch();
        } else {
          installPluginMarketplaceWindowEventPatchOnly();
          installPluginMarketplaceBridgePatch();
          installPluginMarketplaceRequestPatch();
        }
      }
    }
  }

  function scanDeferred() {
    // 内置拓展登记的扫描步骤（桌宠与大肥鱼、梦皮、侧聊保存……）：拓展卸下时步骤跟着撤掉，不再由扫描循环直接点名调用。
    // 已删会话的行过滤（会话删除）、对话宽度、滚动位置恢复也都是内置拓展经公开的 ctx.onScan 登记的步骤。
    runCodexPlusScanSteps();
    runScanStep(syncLocalContinuationButton);
    // 会话行的操作按钮组、归档页的行按钮是删除、导出与第三方拓展 rowAction 共用的宿主，留在内核里扫描。
    const layouts = [];
    for (const row of sessionRows()) tryAttachButton(row, layouts);
    syncActionGroupLayouts(layouts);
    updateDeleteButtonOffsets();
    archivedPageRows().forEach(attachArchivedPageDeleteButton);
    removeLegacyCodexServiceTierBadges();
    refreshCodexModelWhitelistFromScan(window.__codexSessionDeleteLastMutations);
  }

  /**
   * 扫描步骤登记处：登记号 → { step, phase, owner }。拓展经公开的 ctx.onScan 登记（内置拓展也一样），卸下时撤销；
   * owner 是登记它的拓展（scriptKey，如 builtin:dictation），runCodexPlusScanStep 按 owner 点名跑。
   */
  function codexPlusScanSteps() {
    globalThis.__codexPlusScanSteps ??= new Map();
    return globalThis.__codexPlusScanSteps;
  }

  /** phase：deferred（默认，跟着完整扫描）或 light（跟着轻量扫描）。返回撤销函数。 */
  function registerCodexPlusScanStep(owner, step, phase = "deferred") {
    const steps = codexPlusScanSteps();
    globalThis.__codexPlusScanStepSeq = (globalThis.__codexPlusScanStepSeq || 0) + 1;
    const id = `${owner}#${globalThis.__codexPlusScanStepSeq}`;
    const entry = { step, phase: phase === "light" ? "light" : "deferred", owner: String(owner) };
    steps.set(id, entry);
    return () => {
      if (steps.get(id) === entry) steps.delete(id);
    };
  }

  function runCodexPlusScanSteps(phase = "deferred") {
    for (const entry of [...codexPlusScanSteps().values()]) if (entry.phase === phase) runScanStep(entry.step);
  }

  /** 只跑某个拓展登记的步骤（它没装上时什么也不做）。 */
  function runCodexPlusScanStep(owner) {
    for (const entry of [...codexPlusScanSteps().values()]) if (entry.owner === owner) runScanStep(entry.step);
  }

  function runScanStep(step) {
    try {
      step();
    } catch (error) {
      window.__codexSessionDeleteScanFailures = window.__codexSessionDeleteScanFailures || [];
      window.__codexSessionDeleteScanFailures.push(String(error?.stack || error));
    }
  }

  function scan() {
    pruneSessionMoreMenus();
    if (document.hidden) {
      window.__codexSessionDeleteScanPending = true;
      return;
    }
    void installDictationSupportPatch();
    runScanStep(scanLightweight);
    scheduleDeferredScan();
  }
