  /**
   * 内置拓展「Statsig 界面增强」。
   *
   * Codex 界面里的不少行为由 Statsig 远程开关决定（升级推销、网络/流式超时、记忆开关、
   * 消息队列、时间线、侧聊 attach 等）。这一层只补「纯客户端」的几项；服务端校验的能力
   * （云端任务、真实配额）不受影响，也改不动。
   *
   * 做法：包一层 getFeatureGate / checkGate / getExperiment / getLayer / getDynamicConfig，
   * 只在开关打开时按配置覆盖返回值。注意 Statsig 的真实实现是
   * `checkGate(name) { return this.getFeatureGate(name).value }`，所以只包 checkGate 会漏掉
   * 页面里直接读 `getFeatureGate(...).value` 的执行配置；四个读口都要包。
   *
   * 配置由 Rust 侧经 window.__CODEX_PLUS_STATSIG_OVERRIDES__ 下发，关闭开关即恢复。
   *
   *   gates:          { "<gate id>": true }
   *   experiments:    { "<experiment id>": { "<key>": value } }
   *   layers:         { "<layer id>": { "<key>": value } }
   *   dynamicConfigs: { "<config id>": { "<key>": value } }
   *   gateCatalog:    [{ id, title, description, defaultOverride, risk, note? }]（Feature Lab 用）
   *
   * 逐项覆盖：后端设置 codexAppStatsigGateOverrides = { "<gate id>": "on" | "off" | "native" }，
   * 叠加在 gates 上（native = 不覆盖）。它从后端设置实时读，Feature Lab 改了不用重新注入。
   *
   * 通知：Codex 渲染进程只在 Statsig 派发 values_updated 时，把执行配置（权限刷新、时间线、
   * 排队追问、git 上下文、统一项目等）重新发布给主进程；主进程和读主进程副本的界面都以那份为准。
   * 接管往往晚于首次发布，所以接管后、以及生效覆盖变化时（含关掉总开关），要补派发一次
   * values_updated，否则这些开关只在渲染进程里变、主进程仍用远端值。Codex 只在值真的变了
   * 才重新发布，没变时派发是空操作。个别只在挂载时读一次的界面仍要重载页面。
   *
   * 记录：Feature Lab 打开「记录」后，即使总开关关着也会包一层（只透传），把页面查询过的
   * 开关 ID 与原值记下来，方便找新开关。
   */
  const codexPlusStatsigOverridesConfig = window.__CODEX_PLUS_STATSIG_OVERRIDES__ || null;
  const codexPlusStatsigGateIdPattern = /^\d{1,12}$/;
  const codexPlusStatsigGateChoices = new Set(["on", "off", "native"]);
  const codexPlusStatsigUltraSliderGateId = "1186680773";
  const codexPlusStatsigUltraSliderSettingKey = "show-ultra-in-model-picker-slider";
  const codexPlusStatsigUltraSliderStorageKey = "codex-plus-ultra-slider-gate";
  const codexPlusStatsigPersistentSliderSettingKey = "show-persistent-in-model-picker-slider";
  const codexPlusStatsigPersistentSliderStorageKey = "codex-plus-persistent-slider-gate";
  const codexPlusStatsigUltraSliderSyncRetryDelays = [800, 2000, 5000];
  /**
   * 虚拟账号（acc-local）下固定关闭的两个云端 Work 开关（#3904）：
   * - 1625797156：个人付费套餐的云端 Work。关掉后 Work 走本地，和不登录时一样用用户自己的供应商和模型；
   * - 1315865107：把本机注册成云端 Work 的执行器。虚拟账号没有对应的云端，注册必然失败并报错。
   * 只对身份为 acc-local 的客户端生效，真实账号和不登录都不受影响。
   */
  const codexPlusStatsigVirtualAccountId = "acc-local";
  const codexPlusStatsigVirtualAccountWorkLocalGates = Object.freeze({
    "1625797156": false,
    "1315865107": false,
  });
  let codexPlusStatsigUltraSliderEpoch = 0;
  /** 页面查询过的开关：id → { id, native, count, lastAt }。挂在 window 上，重注入不丢。 */
  const codexPlusStatsigGateLog = window.__codexPlusStatsigGateLog instanceof Map
    ? window.__codexPlusStatsigGateLog
    : (window.__codexPlusStatsigGateLog = new Map());
  const codexPlusStatsigGateLogLimit = 500;

  function codexPlusStatsigOverridesEnabled() {
    return (
      codexPlusBackendSettingsLoaded === true
      && codexPlusSettings().statsigOverrides === true
      && codexPlusStatsigOverridesConfig?.enabled === true
    );
  }

  /**
   * 「模型滑块显示 Ultra 档位」（show-ultra-in-model-picker-slider）的本地缓存状态：
   * 启动早期先用 localStorage 上次值抢占覆盖 1186680773，等宿主异步真值回来后以真值为准。
   */
  function codexPlusStatsigUltraSliderEnabled() {
    if (typeof window.__codexPlusStatsigUltraSliderEnabled === "boolean") {
      return window.__codexPlusStatsigUltraSliderEnabled;
    }
    let cached = false;
    try {
      cached = window.localStorage?.getItem?.(codexPlusStatsigUltraSliderStorageKey) === "1";
    } catch {}
    window.__codexPlusStatsigUltraSliderEnabled = cached;
    return cached;
  }

  /** 更新 Ultra 滑块开关状态并写入 localStorage 缓存；默认立即执行一次 tick 补派发 values_updated。 */
  function codexPlusStatsigSetUltraSliderEnabled(next, { notify = true } = {}) {
    const enabled = next === true;
    codexPlusStatsigUltraSliderEpoch += 1;
    window.__codexPlusStatsigUltraSliderEnabled = enabled;
    try {
      if (enabled) window.localStorage?.setItem?.(codexPlusStatsigUltraSliderStorageKey, "1");
      else window.localStorage?.removeItem?.(codexPlusStatsigUltraSliderStorageKey);
    } catch {}
    if (notify) codexPlusStatsigOverridesTick();
    return enabled;
  }

  function codexPlusStatsigPersistentSliderEnabled() {
    if (typeof window.__codexPlusStatsigPersistentSliderEnabled === "boolean") {
      return window.__codexPlusStatsigPersistentSliderEnabled;
    }
    let cached = false;
    try {
      cached = window.localStorage?.getItem?.(codexPlusStatsigPersistentSliderStorageKey) === "1";
    } catch {}
    window.__codexPlusStatsigPersistentSliderEnabled = cached;
    return cached;
  }

  function codexPlusStatsigSetPersistentSliderEnabled(next, { notify = true } = {}) {
    const enabled = next === true;
    window.__codexPlusStatsigPersistentSliderEnabled = enabled;
    try {
      if (enabled) window.localStorage?.setItem?.(codexPlusStatsigPersistentSliderStorageKey, "1");
      else window.localStorage?.removeItem?.(codexPlusStatsigPersistentSliderStorageKey);
    } catch {}
    if (notify) codexPlusStatsigOverridesTick();
    return enabled;
  }

  /** Ultra 滑块自动联动是否生效（不依赖 statsigOverrides 总开关，但受全局增强总开关约束）。 */
  function codexPlusStatsigUltraSliderActive() {
    if (typeof codexPlusBackendSettings === "object" && codexPlusBackendSettings && codexPlusBackendSettings.enhancementsEnabled === false) {
      return false;
    }
    return codexPlusStatsigUltraSliderEnabled() === true;
  }

  function codexPlusStatsigPersistentSliderActive() {
    if (typeof codexPlusBackendSettings === "object" && codexPlusBackendSettings && codexPlusBackendSettings.enhancementsEnabled === false) {
      return false;
    }
    return codexPlusStatsigPersistentSliderEnabled() === true;
  }

  function codexPlusStatsigOverrideClients() {
    const root = window.__STATSIG__ || globalThis.__STATSIG__;
    if (!root || typeof root !== "object") return [];
    const clients = [root.firstInstance, typeof root.instance === "function" ? root.instance() : null];
    if (root.instances && typeof root.instances === "object") clients.push(...Object.values(root.instances));
    return clients.filter((client, index, array) => client && typeof client === "object" && array.indexOf(client) === index);
  }

  function codexPlusStatsigOverrideSection(name) {
    const section = codexPlusStatsigOverridesConfig?.[name];
    return section && typeof section === "object" ? section : {};
  }

  /** 已知开关清单（Rust 侧从 assets/statsig-gates.json 下发）。 */
  function codexPlusStatsigGateCatalog() {
    const catalog = codexPlusStatsigOverridesConfig?.gateCatalog;
    return Array.isArray(catalog)
      ? catalog.filter((entry) => entry && typeof entry === "object" && codexPlusStatsigGateIdPattern.test(String(entry.id || "")))
      : [];
  }

  /** 后端设置里的逐项覆盖，只认「纯数字 ID → on/off/native」。 */
  function codexPlusStatsigUserGateOverrides() {
    const settings = typeof codexPlusBackendSettings === "object" && codexPlusBackendSettings ? codexPlusBackendSettings : null;
    const raw = settings?.codexAppStatsigGateOverrides;
    if (!raw || typeof raw !== "object" || Array.isArray(raw)) return {};
    const result = {};
    for (const [id, choice] of Object.entries(raw)) {
      if (codexPlusStatsigGateIdPattern.test(id) && codexPlusStatsigGateChoices.has(choice)) result[id] = choice;
    }
    return result;
  }

  /** 生效的闸门覆盖：默认 gates 叠加逐项覆盖。on → true，off → false，native → 不覆盖。 */
  function codexPlusStatsigEffectiveGates(defaults, user) {
    const effective = { ...(defaults && typeof defaults === "object" ? defaults : {}) };
    for (const [id, choice] of Object.entries(user || {})) {
      if (choice === "on") effective[id] = true;
      else if (choice === "off") effective[id] = false;
      else if (choice === "native") delete effective[id];
    }
    return effective;
  }

  function codexPlusStatsigGateOverrides() {
    const user = codexPlusStatsigUserGateOverrides();
    const effective = codexPlusStatsigEffectiveGates(codexPlusStatsigOverrideSection("gates"), user);
    // 总开关开着时，若用户在 Statsig 开关清单对 1186680773 明确选过 on/off/native，以清单选择为准。
    if (
      codexPlusStatsigUltraSliderActive()
      && !Object.prototype.hasOwnProperty.call(user, codexPlusStatsigUltraSliderGateId)
    ) {
      effective[codexPlusStatsigUltraSliderGateId] = true;
    }
    return effective;
  }

  /** 读取某个 Statsig 客户端上下文里的 account_id；无法确认时返回 null。 */
  function codexPlusStatsigClientAccountId(client) {
    if (!client || typeof client.getContext !== "function") return null;
    try {
      const accountId = client.getContext()?.user?.customIDs?.account_id;
      return typeof accountId === "string" && accountId.trim() ? accountId.trim() : null;
    } catch {
      return null;
    }
  }

  /**
   * 虚拟账号 Work 本地路径守护是否对该客户端生效（不依赖 statsigOverrides 总开关）：
   * 必须同时满足后端已启用虚拟账号（chatgptCompatEnabled === true）且该客户端身份确为 acc-local，
   * 避免任何情况下误伤真实 ChatGPT 账号或不登录态。
   */
  function codexPlusStatsigVirtualAccountWorkLocalActive(client) {
    const settings = typeof codexPlusBackendSettings === "object" && codexPlusBackendSettings ? codexPlusBackendSettings : null;
    if (!settings || settings.chatgptCompatEnabled !== true) return false;
    if (client) {
      return codexPlusStatsigClientAccountId(client) === codexPlusStatsigVirtualAccountId;
    }
    return codexPlusStatsigOverrideClients().some(
      (item) => codexPlusStatsigClientAccountId(item) === codexPlusStatsigVirtualAccountId,
    );
  }

  /**
   * 当前页面实际生效的闸门覆盖表：
   * - 总开关开着：使用默认闸门叠加逐项覆盖（未显式覆写 1186680773 时叠加 Ultra 滑块联动）；
   * - 总开关关着：其它默认与逐项覆盖一律不生效，仅在 Ultra 滑块设置开启时覆盖 1186680773；
   * - 虚拟账号生效且该客户端为 acc-local：额外将 1625797156 / 1315865107 锁定为 false（总开关开且清单显式指定时以清单为准）。
   * gateName 给了就只保证这一项准确，不给则返回完整的表。
   */
  function codexPlusStatsigActiveGateOverrides(client, gateName) {
    let active;
    if (codexPlusStatsigOverridesEnabled()) {
      active = { ...codexPlusStatsigGateOverrides() };
    } else if (codexPlusStatsigUltraSliderActive() || codexPlusStatsigPersistentSliderEnabled()) {
      active = { [codexPlusStatsigUltraSliderGateId]: true };
    } else {
      active = {};
    }
    // 判断身份要读客户端上下文（SDK 会深拷贝用户并续会话），查别的开关时不做，避免拖慢高频路径。
    const concernsWorkLocal = gateName === undefined
      || Object.prototype.hasOwnProperty.call(codexPlusStatsigVirtualAccountWorkLocalGates, String(gateName));
    if (concernsWorkLocal && codexPlusStatsigVirtualAccountWorkLocalActive(client)) {
      const user = codexPlusStatsigOverridesEnabled() ? codexPlusStatsigUserGateOverrides() : {};
      for (const [id, value] of Object.entries(codexPlusStatsigVirtualAccountWorkLocalGates)) {
        if (!Object.prototype.hasOwnProperty.call(user, id)) active[id] = value;
      }
    }
    return active;
  }

  const codexPlusStatsigRecordingStorageKey = "codex-plus-statsig-recording";

  function codexPlusStatsigRecording() {
    if (typeof window.__codexPlusStatsigRecording === "boolean") {
      return window.__codexPlusStatsigRecording;
    }
    let persisted = false;
    try {
      persisted = window.sessionStorage?.getItem?.(codexPlusStatsigRecordingStorageKey) === "1";
    } catch {}
    window.__codexPlusStatsigRecording = persisted;
    return persisted;
  }

  function codexPlusStatsigSetRecording(next) {
    const enabled = next === true;
    window.__codexPlusStatsigRecording = enabled;
    try {
      if (enabled) window.sessionStorage?.setItem?.(codexPlusStatsigRecordingStorageKey, "1");
      else window.sessionStorage?.removeItem?.(codexPlusStatsigRecordingStorageKey);
    } catch {}
    return enabled;
  }

  /** 记录一次开关查询（原值）。只在记录打开时写，超上限丢最早的。 */
  function codexPlusStatsigRecordGate(name, nativeValue) {
    if (!codexPlusStatsigRecording()) return;
    const id = String(name);
    if (!codexPlusStatsigGateIdPattern.test(id)) return;
    const entry = codexPlusStatsigGateLog.get(id) || { id, native: null, count: 0, lastAt: 0 };
    entry.native = typeof nativeValue === "boolean" ? nativeValue : entry.native;
    entry.count += 1;
    entry.lastAt = Date.now();
    codexPlusStatsigGateLog.delete(id);
    codexPlusStatsigGateLog.set(id, entry);
    while (codexPlusStatsigGateLog.size > codexPlusStatsigGateLogLimit) {
      codexPlusStatsigGateLog.delete(codexPlusStatsigGateLog.keys().next().value);
    }
  }

  /** 读开关的远端原值（绕过覆盖，不打曝光日志）。拿不到客户端时返回 null。 */
  function codexPlusStatsigNativeGateValue(name) {
    for (const client of codexPlusStatsigOverrideClients()) {
      const read = typeof client.__codexPlusStatsigOriginalGetFeatureGate === "function"
        ? client.__codexPlusStatsigOriginalGetFeatureGate
        : typeof client.getFeatureGate === "function" ? client.getFeatureGate.bind(client) : null;
      if (!read) continue;
      try {
        const result = read(String(name), { disableExposureLog: true });
        if (result && typeof result === "object" && typeof result.value === "boolean") return result.value;
        if (typeof result === "boolean") return result;
      } catch {}
    }
    return null;
  }

  function codexPlusStatsigExperimentOverrides() {
    return codexPlusStatsigOverrideSection("experiments");
  }

  function codexPlusStatsigLayerOverrides() {
    return codexPlusStatsigOverrideSection("layers");
  }

  function codexPlusStatsigDynamicConfigOverrides() {
    return codexPlusStatsigOverrideSection("dynamicConfigs");
  }

  /** 把覆盖值合进 dynamic config / experiment / layer 的 value 与 get()，返回同一个对象。 */
  function codexPlusStatsigMergeObjectValue(target, overrides) {
    if (!target || typeof target !== "object" || !overrides || typeof overrides !== "object") return target;
    const value = target.value && typeof target.value === "object" && !Array.isArray(target.value)
      ? target.value
      : target.__value && typeof target.__value === "object" && !Array.isArray(target.__value)
        ? target.__value
        : null;
    if (!value) return target;
    const next = { ...value };
    Object.entries(overrides).forEach(([key, override]) => {
      const current = next[key];
      next[key] =
        override && typeof override === "object" && !Array.isArray(override)
          && current && typeof current === "object" && !Array.isArray(current)
          ? { ...current, ...override }
          : override;
    });
    try {
      target.value = next;
    } catch {
      return target;
    }
    // Layer 用 __value 存原始参数；experiment 的 __evaluation.value 也可能被调用方直接读。
    try {
      if ("__value" in target) target.__value = next;
      if (target.__evaluation && typeof target.__evaluation === "object") {
        target.__evaluation = {
          ...target.__evaluation,
          value: next,
          is_user_in_experiment: true,
          is_experiment_active: true,
        };
      }
    } catch {}
    if (typeof target.get === "function" && !target.__codexPlusStatsigMerged) {
      const originalGet = target.get.bind(target);
      target.get = (key, fallback) => (key in next ? next[key] : originalGet(key, fallback));
      target.__codexPlusStatsigMerged = true;
    }
    return target;
  }

  function codexPlusStatsigPatchClient(client) {
    if (!client || typeof client !== "object") return false;
    let changed = false;

    if (typeof client.getFeatureGate === "function" && !client.__codexPlusStatsigFeatureGatePatched) {
      const originalGetFeatureGate = client.getFeatureGate.bind(client);
      client.__codexPlusStatsigOriginalGetFeatureGate = originalGetFeatureGate;
      client.getFeatureGate = (gateName, options) => {
        const result = originalGetFeatureGate(gateName, options);
        codexPlusStatsigRecordGate(gateName, result && typeof result === "object" ? result.value : undefined);
        const overrides = codexPlusStatsigActiveGateOverrides(client, gateName);
        const key = String(gateName);
        if (!Object.prototype.hasOwnProperty.call(overrides, key)) return result;
        // getFeatureGate 是 memoized，同一个对象会被界面和 SDK 共享，不能就地改 value 或 details；
        // 同时将 details.reason 标为 LocalOverride，满足 Codex 26.1212+ 的 Recognized/LocalOverride 判定。
        const details = result && typeof result === "object" && result.details && typeof result.details === "object"
          ? { ...result.details, reason: "LocalOverride" }
          : { reason: "LocalOverride" };
        return { ...(result && typeof result === "object" ? result : {}), value: overrides[key] === true, details };
      };
      client.__codexPlusStatsigFeatureGatePatched = true;
      changed = true;
    }

    if (typeof client.checkGate === "function" && !client.__codexPlusStatsigGatePatched) {
      const originalCheckGate = client.checkGate.bind(client);
      // 不在这里记录：Statsig 的 checkGate 内部就是调 getFeatureGate，记录已在那一层发生。
      client.checkGate = (gateName, options) => {
        const overrides = codexPlusStatsigActiveGateOverrides(client, gateName);
        const key = String(gateName);
        if (Object.prototype.hasOwnProperty.call(overrides, key)) return overrides[key] === true;
        return originalCheckGate(gateName, options);
      };
      client.__codexPlusStatsigGatePatched = true;
      changed = true;
    }

    if (typeof client.getDynamicConfig === "function" && !client.__codexPlusStatsigConfigPatched) {
      const originalGetDynamicConfig = client.getDynamicConfig.bind(client);
      client.getDynamicConfig = (name, options) => {
        const result = originalGetDynamicConfig(name, options);
        if (!codexPlusStatsigOverridesEnabled()) return result;
        const overrides = codexPlusStatsigDynamicConfigOverrides();
        const key = String(name);
        return Object.prototype.hasOwnProperty.call(overrides, key)
          ? codexPlusStatsigMergeObjectValue(result, overrides[key])
          : result;
      };
      client.__codexPlusStatsigConfigPatched = true;
      changed = true;
    }

    if (typeof client.getExperiment === "function" && !client.__codexPlusStatsigExperimentPatched) {
      const originalGetExperiment = client.getExperiment.bind(client);
      client.getExperiment = (name, options) => {
        const result = originalGetExperiment(name, options);
        if (!codexPlusStatsigOverridesEnabled()) return result;
        const overrides = codexPlusStatsigExperimentOverrides();
        const key = String(name);
        return Object.prototype.hasOwnProperty.call(overrides, key)
          ? codexPlusStatsigMergeObjectValue(result, overrides[key])
          : result;
      };
      client.__codexPlusStatsigExperimentPatched = true;
      changed = true;
    }

    if (typeof client.getLayer === "function" && !client.__codexPlusStatsigLayerPatched) {
      const originalGetLayer = client.getLayer.bind(client);
      client.getLayer = (name, options) => {
        const result = originalGetLayer(name, options);
        if (!codexPlusStatsigOverridesEnabled()) return result;
        const overrides = codexPlusStatsigLayerOverrides();
        const key = String(name);
        return Object.prototype.hasOwnProperty.call(overrides, key)
          ? codexPlusStatsigMergeObjectValue(result, overrides[key])
          : result;
      };
      client.__codexPlusStatsigLayerPatched = true;
      changed = true;
    }

    // 已经取过的对象可能被界面持有引用：装上开关后先就地合并一次。
    if (changed && codexPlusStatsigOverridesEnabled()) {
      const mergeAlreadyFetched = (method, overrides) => {
        if (typeof client[method] !== "function") return;
        Object.entries(overrides).forEach(([name, entries]) => {
          try {
            codexPlusStatsigMergeObjectValue(client[method](name, { disableExposureLog: true }), entries);
          } catch {
            // 远端还没下发这条配置时拿不到对象，等下一次调用再合并。
          }
        });
      };
      mergeAlreadyFetched("getDynamicConfig", codexPlusStatsigDynamicConfigOverrides());
      mergeAlreadyFetched("getExperiment", codexPlusStatsigExperimentOverrides());
      mergeAlreadyFetched("getLayer", codexPlusStatsigLayerOverrides());
    }

    return changed;
  }

  /** 当前生效的覆盖签名；总开关关着且没有独立联动覆盖时为空串（= 远端原值）。 */
  function codexPlusStatsigOverridesSignature(client) {
    const masterEnabled = codexPlusStatsigOverridesEnabled();
    const gates = codexPlusStatsigActiveGateOverrides(client);
    if (!masterEnabled && Object.keys(gates).length === 0) return "";
    const sorted = (object) => Object.keys(object).sort().map((key) => [key, object[key]]);
    return JSON.stringify([
      sorted(gates),
      masterEnabled ? sorted(codexPlusStatsigDynamicConfigOverrides()) : [],
      masterEnabled ? sorted(codexPlusStatsigExperimentOverrides()) : [],
      masterEnabled ? sorted(codexPlusStatsigLayerOverrides()) : [],
    ]);
  }

  /**
   * 覆盖变了就补派发 values_updated，让 Codex 重读开关并把执行配置重新发布给主进程。
   * 客户端还没 Ready 时不派发：它就绪时 SDK 自己会派发，那时包装已经在了。
   */
  function codexPlusStatsigNotifyIfChanged(client) {
    if (!client.__codexPlusStatsigFeatureGatePatched) return false;
    const signature = codexPlusStatsigOverridesSignature(client);
    const notified = typeof client.__codexPlusStatsigNotifiedSignature === "string"
      ? client.__codexPlusStatsigNotifiedSignature
      : "";
    if (signature === notified) return false;
    if (client.loadingStatus !== "Ready" || typeof client.$emt !== "function") return false;
    // 与 SDK 自己的 _setStatus 一致：先清 memo，再派发。
    try {
      if (client._memoCache && typeof client._memoCache === "object") client._memoCache = {};
    } catch {}
    let values;
    try {
      values = typeof client.getContext === "function" ? client.getContext()?.values : undefined;
    } catch {}
    client.__codexPlusStatsigNotifiedSignature = signature;
    client.$emt({ name: "values_updated", status: client.loadingStatus, values });
    return true;
  }

  /**
   * 异步从宿主读取 show-ultra-in-model-picker-slider 的真值（复用 Feature Lab 的多代兼容读取函数）。
   * 失败安静降级、不抛异常，避免注入阶段异常触发桥接回滚。
   */
  function codexPlusStatsigSyncUltraSliderFromHost() {
    if (typeof codexPlusFeatureLabReadPersistedAtoms !== "function") {
      return Promise.resolve(false);
    }
    const epoch = codexPlusStatsigUltraSliderEpoch;
    let pending;
    try {
      pending = Promise.resolve(codexPlusFeatureLabReadPersistedAtoms());
    } catch {
      return Promise.resolve(false);
    }
    return pending.then(
      (atoms) => {
        const readOk = typeof codexPlusFeatureLabLastPersistedAtomsReadOk === "boolean"
          ? codexPlusFeatureLabLastPersistedAtomsReadOk
          : Boolean(atoms && typeof atoms === "object" && !Array.isArray(atoms));
        if (!readOk || !atoms || typeof atoms !== "object") return false;
        // 若异步读取期间用户已手动拨动过开关，以较新的用户操作为准。
        if (epoch !== codexPlusStatsigUltraSliderEpoch) return true;
        codexPlusStatsigSetUltraSliderEnabled(atoms[codexPlusStatsigUltraSliderSettingKey] === true, { notify: false });
        codexPlusStatsigSetPersistentSliderEnabled(atoms[codexPlusStatsigPersistentSliderSettingKey] === true);
        return true;
      },
      () => false,
    );
  }

  /**
   * 启动时从宿主拉一次 Ultra 滑块设置真值；若早期宿主服务尚未就绪则有限次退避重试，
   * 读到真值或重试耗尽即停，绝不在 3 秒 tick 里反复读宿主。
   */
  function codexPlusStatsigStartUltraSliderSync(ctx) {
    if (typeof codexPlusFeatureLabReadPersistedAtoms !== "function") return;
    let disposed = false;
    let retryTimer = null;
    if (typeof ctx?.effect === "function") {
      ctx.effect(() => () => {
        disposed = true;
        if (retryTimer) {
          clearTimeout(retryTimer);
          retryTimer = null;
        }
      });
    }
    const schedule = (fn, ms) => {
      const handle = typeof ctx?.setTimeout === "function" ? ctx.setTimeout(fn, ms) : setTimeout(fn, ms);
      if (handle && typeof handle.unref === "function") handle.unref();
      return handle;
    };
    const attempt = (index) => {
      if (disposed) return;
      void codexPlusStatsigSyncUltraSliderFromHost().then((ok) => {
        if (disposed || ok) return;
        if (index >= codexPlusStatsigUltraSliderSyncRetryDelays.length) return;
        retryTimer = schedule(() => {
          retryTimer = null;
          attempt(index + 1);
        }, codexPlusStatsigUltraSliderSyncRetryDelays[index]);
      });
    };
    attempt(0);
  }

  function codexPlusStatsigOverridesTick() {
    const globalActive = codexPlusStatsigOverridesEnabled() || codexPlusStatsigUltraSliderActive() || codexPlusStatsigRecording();
    for (const client of codexPlusStatsigOverrideClients()) {
      try {
        const active = globalActive || codexPlusStatsigVirtualAccountWorkLocalActive(client);
        if (active && codexPlusStatsigPatchClient(client)) {
          console.log("[StatsigOverrides]", "已接管 Statsig 开关覆盖");
        }
        // 关掉总开关、Ultra 联动或虚拟账号后也走这里：签名回到空串，派发一次让 Codex 回到远端值。
        if (codexPlusStatsigNotifyIfChanged(client)) {
          console.log("[StatsigOverrides]", "已通知 Codex 重读开关");
        }
      } catch (error) {
        console.warn("[StatsigOverrides]", "覆盖失败：", error && error.message);
      }
    }
  }

  function codexPlusStatsigOverridesExtension(ctx) {
    codexPlusStatsigOverridesTick();
    codexPlusStatsigStartUltraSliderSync(ctx);
    if (typeof ctx?.on === "function") {
      ctx.on("settings/loaded", codexPlusStatsigOverridesTick);
      ctx.on("settings/changed", codexPlusStatsigOverridesTick);
    }
    if (typeof window.addEventListener === "function") {
      window.addEventListener("codex-plus-statsig-refreshed", codexPlusStatsigOverridesTick);
      if (typeof ctx?.effect === "function") {
        ctx.effect(() => () => {
          window.removeEventListener?.("codex-plus-statsig-refreshed", codexPlusStatsigOverridesTick);
        });
      }
    }
    // 后端设置与 Statsig 客户端都可能晚于注入就绪：低频复查，已经接管过时是空操作。
    ctx.setInterval(codexPlusStatsigOverridesTick, 3000);
  }
