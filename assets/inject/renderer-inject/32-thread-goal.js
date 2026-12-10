  let codexThreadGoalInstallPending = false;
  let codexThreadGoalInstallAt = 0;
  // Codex 26.1201 起（rspack）会话管理器挪到 RPC 另一侧，所有窗口共用同一份，没有 owner / follower 之分：
  // 原生 V(scope, host).setThreadGoal 在哪个窗口调用都直接生效（隔离实例实测：第二个窗口设目标，第一个窗口即时显示）。
  // 旧版靠的 getStreamRole 和「getConversation + find」getter 都已不存在，多窗口转发在新版上退役，不再安装。
  // null：未判定；"pending"：判定中；true：新版，退役；false：旧版，照旧转发。
  let codexThreadGoalNativeShared = null;
  function installCodexThreadGoalForwarding() {
    const runtime = window.__codexPlusNativeThreadGoal;
    if (!runtime || codexThreadGoalNativeShared === true || codexThreadGoalNativeShared === "pending") return;
    if (codexThreadGoalNativeShared === null) {
      if (typeof codexRspackRuntime !== "function") {
        codexThreadGoalNativeShared = false;
      } else {
        codexThreadGoalNativeShared = "pending";
        void codexRspackRuntime().then(found => { codexThreadGoalNativeShared = !!found; },
          () => { codexThreadGoalNativeShared = false; });
        return;
      }
    }
    if (codexThreadGoalInstallPending || Date.now() < codexThreadGoalInstallAt) return;
    const ref = currentSessionRef();
    if (!ref.session_id) return;
    codexThreadGoalInstallPending = true;
    codexThreadGoalInstallAt = Date.now() + 2000;
    void runtime.install(ref.session_id, {
      hostId: ref.host_id || "local",
      loadModule: () => loadOptionalCodexAppModule("app-shared-"),
      enabled: () => codexPlusBackendSettings.enhancementsEnabled !== false,
      forward: request => postJson("/thread-goal/set-in-owner", request),
      report: code => sendCodexPlusDiagnostic("thread_goal_forward_failed", { code }),
    }).catch(() => {}).finally(() => { codexThreadGoalInstallPending = false; });
  }
