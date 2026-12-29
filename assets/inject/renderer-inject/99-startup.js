  window.__codexPlusHostBridgeReady = typeof codexPlusAuthorizeHostBridge === "function"
    ? codexPlusAuthorizeHostBridge()
    : false;
  window.addEventListener("codex-plus-load-user-scripts", () => {
    codexPlusHostBridge("/user-scripts/load", {}).then((result) => {
      if (result?.status === "failed") console.warn("[Codex++] user scripts:", result.message);
    }).catch((error) => console.warn("[Codex++] user scripts:", error));
  });
  installCodexConfigReadDeadline();
  void installCodexForkReadinessFallback();
  installCodexForkStatsigFallback();
  installCodexPlusForceChineseLocale();
  installCodexPlusPluginCategoryLinks();
  // 打字特效、桌宠（含大肥鱼）由各自的内置拓展装上（syncCodexPlusBuiltinExtensions），这里不再直接调用。
  let codexPlusResizeRafId = 0;
  window.__codexPlusResizeHandler = () => {
    cancelAnimationFrame(codexPlusResizeRafId);
    codexPlusResizeRafId = requestAnimationFrame(() => {
      syncActionGroupsLayout(true);
    });
  };
  window.addEventListener("resize", window.__codexPlusResizeHandler);
  window.__codexSessionDeleteObserver?.disconnect();
  window.__codexSessionDeleteObserver = new MutationObserver((mutations) => {
    // 工作区被直接卸载时可能没有下一页的路由标记。
    if (window.__codexPlusPageLayoutTargets?.overlay?.isConnected === false) runScanStep(closeCodexPlusPage);
    // 原生工作区也可能整块替换；新节点的初始属性不会产生属性变更事件。
    if (mutations.some(({ attributeName, addedNodes }) =>
      attributeName === "data-rail-home-visit" || attributeName === "data-app-shell-active-page" ||
      Array.from(addedNodes).some((node) => node.nodeType === 1 &&
        (node.matches(codexPlusNativeActivePage) ||
          (node.childElementCount > 0 && node.querySelector(codexPlusNativeActivePage)))))) {
      runScanStep(installCodexPlusPageNavigationCloseHandler);
    }
    // 先同步藏起已删会话的重建行（首帧前生效，#2791），再按原规则排扫描。
    runScanStep(() => hideDeletedSessionRowsInMutations(mutations));
    // 挂载后的微任务内对齐阅读位置，避免等待轻量扫描期间先绘制原生恢复位置。
    if (!sidebarRowContentOnly(mutations)) {
      runScanStep(() => { if (threadScrollRestoreEnabled()) syncThreadScrollState(); });
    }
    scheduleScan(mutations);
  });
  const startSessionDeleteObserver = () => {
    if (window.__codexPlusRuntimeGeneration !== codexPlusRuntimeGeneration) return;
    const observeTarget = document.body || document.documentElement;
    if (!observeTarget) {
      document.addEventListener("DOMContentLoaded", startSessionDeleteObserver, { once: true });
      return;
    }
    window.__codexSessionDeleteObserver?.observe(observeTarget, {
      childList: true,
      subtree: true,
      // Codex may promote a newly-created row from a temporary client ID to its
      // persisted UUID without replacing the DOM node. Re-scan those rows so the
      // action button and its delete reference are rebuilt from the canonical ID.
      attributes: true,
      attributeFilter: ["data-app-action-sidebar-thread-id", "data-app-action-sidebar-thread-host-id", "data-sidebar-archive-thread-id", "href",
        "data-above-composer-conversation-id", "data-rail-home-visit", "data-app-shell-active-page", "data-tab-id"],
    });
  };
  startSessionDeleteObserver();
  // 会话复制 / 自动命名两项已下线；同页重复注入时摘掉旧脚本留下的触发器监听。
  document.removeEventListener("pointerdown", window.__codexSessionActionTriggerHandler, true);
  document.removeEventListener("click", window.__codexSessionActionTriggerClickHandler, true);
  window.__codexSessionActionTriggerHandler = null;
  window.__codexSessionActionTriggerClickHandler = null;
  // 对外接口层在此刻挂载：此时所有分片都已执行完毕，闭包里的函数全部就绪。
  // 放在 99-tail 收尾之前，确保 IIFE 结束前 window.codexPlus 已经可用——
  // 用户脚本的注入晚于本脚本，不会撞上这个时间点。
  installCodexPlusBuiltinServices();
  window.__codexPlusUserScripts.inventoryChanged = codexPlusRuntimeInventoryChanged;
  window.__codexPlusUserScripts.publishedChanged = () => {
    const { mine, community } = codexPlusExtensionSources;
    mine.loading = mine.loaded = community.loaded = false;
    clearCodexPlusExtensionReadmes();
    codexPlusRuntimeInventoryChanged();
    if (codexPlusActiveEntry() === "extensions" && codexPlusExtensionsFilter === "mine") {
      void loadCodexPlusPublished(true);
    }
  };
  window.codexPlus = buildCodexPlusExtensionApi();
  window.dispatchEvent(new Event("codex-plus-extension-api-ready"));
  // 同页重复注入：已经在跑的用户脚本还挂在上一代内核上，请求一次重载把它们搬过来（只在不会整页刷新时才做，
  // 见 91-extension-runtime.js 的 codexPlusRehomeUserScriptsAfterReinjection）。请求是异步发的，这里不等。
  codexPlusRehomeUserScriptsAfterReinjection();
  // 内置功能挂到拓展内核上（见 96-builtin-extensions.js）。旧版直接挂在 body 上的多开身份提示先摘掉，
  // 现在由内置拓展经 overlay 插槽画。用户脚本注入包下发停用 / 顶替状态后会再调一次。
  document.querySelector('body > #codex-plus-instance-identity[data-codex-plus-ext="instance-identity"]')?.remove();
  window.__codexPlusSyncBuiltinExtensions = syncCodexPlusBuiltinExtensions;
  syncCodexPlusBuiltinExtensions();
