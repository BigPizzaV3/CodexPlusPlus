  /**
   * 额度恢复后自动继续选中的会话。
   *
   * 仅在总开关打开、内置拓展未停用/顶替、增强总开关未关闭时生效，且只对用户在会话「…」菜单
   * 或浮标里逐个选中的本机会话工作。发送前必须满足：
   *   1. 会话最后一轮因额度用完而失败（usageLimitExceeded；或 HTTP 429 重试耗尽且后端同时报 limited）；
   *   2. 拿到确认可用的额度读数，且观测时间严格晚于本次失败；
   *   3. 发送前最后一刻复核会话未运行、无待审批/待回答、最后一轮未变、未归档、非共享、开关与选中仍有效；
   *   4. 先把已处理轮次 id 写入持久存储再调 turn/start（绝不 turn/steer），发送结果不明也不重发；
   *   5. 同一会话连续 3 次自动继续后都马上又因额度失败（没有任何进展）即停下并提示用户，
   *      两次自动继续至少隔 10 分钟。跨多个额度周期的长任务每次都有进展，不受次数限制。
   */
  const quotaAutoContinueChipId = "codex-plus-quota-auto-continue";
  const quotaAutoContinueStorageKey = "codex-plus-quota-auto-continue:v1";
  const quotaAutoContinueLeaseKey = "codex-plus-quota-auto-continue:lease:v1";
  const quotaAutoContinueLockName = "codex-plus-quota-auto-continue-runner";
  const quotaAutoContinuePollIntervalMs = 30000;
  const quotaAutoContinueMaxBackoffMs = 300000;
  const quotaAutoContinueLeaseTtlMs = 90000;
  const quotaAutoContinueMaxConsecutiveFailures = 3;
  const quotaAutoContinueMinGapMs = 600000;
  // 后端可能要现查几个账号的额度，给足时间。
  const quotaAutoContinueQuotaTimeoutMs = 45000;
  const quotaAutoContinueMaxHandledTurnIds = 200;

  const _quotaAutoL = (zh, en) => (typeof codexPlusL === "function" ? codexPlusL(zh, en) : zh);
  function _quotaAutoTf(zhTemplate, enTemplate, args) {
    const format = (tpl) => tpl.replace(/\{(\d+)\}/g, (_, i) => String(args[Number(i)] ?? ""));
    if (typeof codexPlusUiLanguage === "function" && codexPlusUiLanguage() === "en") {
      return format(enTemplate);
    }
    if (typeof codexPlusTf === "function") return codexPlusTf(zhTemplate, args);
    return format(zhTemplate);
  }

  function quotaAutoContinueToMs(value) {
    if (typeof value === "number" && Number.isFinite(value) && value > 0) {
      return value < 1e12 ? Math.round(value * 1000) : Math.round(value);
    }
    if (typeof value === "string" && value.trim()) {
      const numeric = Number(value.trim());
      if (Number.isFinite(numeric) && numeric > 0) {
        return numeric < 1e12 ? Math.round(numeric * 1000) : Math.round(numeric);
      }
      const parsed = Date.parse(value);
      if (Number.isFinite(parsed) && parsed > 0) return parsed;
    }
    return null;
  }

  /**
   * 判定某一轮是否属于额度失败：
   *   - "direct"：`status === "failed"` 且 `codexErrorInfo` 为 `usageLimitExceeded`；
   *   - "gateway429"：`status === "failed"` 且 `codexErrorInfo` 为含 HTTP 429 的重试耗尽
   *     （本地网关全部凭据冷却时回 429），须后端同时报告 `state === "limited"` 才确认为额度失败；
   *   - "none"：用户手动停止、正常完成或其它错误。
   */
  function classifyQuotaFailureTurn(turn) {
    if (!turn || turn.status !== "failed") return "none";
    const info = turn.error?.codexErrorInfo;
    if (info === "usageLimitExceeded") return "direct";
    if (info && typeof info === "object") {
      if (Object.prototype.hasOwnProperty.call(info, "usageLimitExceeded")) return "direct";
      const retry = info.responseTooManyFailedAttempts || info.tooManyFailedAttempts;
      if (retry && typeof retry === "object") {
        const code = Number(retry.httpStatusCode ?? retry.http_status_code);
        if (code === 429) return "gateway429";
      }
    }
    return "none";
  }

  function extractQuotaFailureTimeMs(turn, threadUpdatedAt, fallbackNowMs) {
    const candidates = [
      quotaAutoContinueToMs(turn?.completedAtMs ?? turn?.completedAt),
      quotaAutoContinueToMs(turn?.startedAtMs ?? turn?.turnStartedAtMs ?? turn?.startedAt),
      quotaAutoContinueToMs(threadUpdatedAt),
    ].filter((value) => typeof value === "number" && Number.isFinite(value) && value > 0);
    if (candidates.length) return Math.max(...candidates);
    return fallbackNowMs;
  }

  /**
   * 解析 Codex app-server `account/rateLimits/read` 返回值（仅在纯官方直连模式下使用）。
   * 字段：`usedPercent` / `resetsAt`（秒）/ `windowDurationMins`。
   * 所有窗口都 `< 100%` 且未过重置时间才算 `available`。
   */
  function evaluateCodexRateLimits(response, nowMs, model = "") {
    const buckets = [];
    if (response?.rateLimits && typeof response.rateLimits === "object") {
      buckets.push(response.rateLimits);
    } else if (response && typeof response === "object" && (response.primary || response.secondary)) {
      buckets.push(response);
    }
    const byId = response?.rateLimitsByLimitId;
    if (byId && typeof byId === "object") {
      const normalizedModel = String(model || "").trim().toLowerCase();
      for (const [key, bucket] of Object.entries(byId)) {
        if (!bucket || typeof bucket !== "object") continue;
        const lowerKey = String(key).toLowerCase();
        if (lowerKey === "codex" || (normalizedModel && (lowerKey === normalizedModel || normalizedModel.includes(lowerKey)))) {
          buckets.push(bucket);
        }
      }
    }

    const windows = [];
    let flaggedLimited = false;
    let anyUnreadable = false;
    for (const bucket of buckets) {
      if (bucket.rateLimitReachedType || bucket.spendControlReached === true) flaggedLimited = true;
      for (const slot of ["primary", "secondary"]) {
        const win = bucket?.[slot];
        if (!win || typeof win !== "object") continue;
        const used = Number(win.usedPercent ?? win.used_percent);
        if (win.usedPercent == null && win.used_percent == null || !Number.isFinite(used) || used < 0) {
          anyUnreadable = true;
          continue;
        }
        const resetsAtMs = quotaAutoContinueToMs(win.resetsAt ?? win.resets_at ?? win.resetAt ?? win.resetsAtMs);
        windows.push({ usedPercent: used, resetsAtMs });
      }
    }

    if (!windows.length && !flaggedLimited) {
      return { source: "codex", state: "unknown", observedAtMs: null, resetAtMs: null };
    }

    let anyLimited = flaggedLimited;
    let latestLimitedResetMs = null;
    let anyExpiredReset = false;

    for (const win of windows) {
      if (win.usedPercent >= 100 && (win.resetsAtMs === null || win.resetsAtMs > nowMs)) {
        anyLimited = true;
        if (win.resetsAtMs !== null) {
          latestLimitedResetMs = latestLimitedResetMs === null
            ? win.resetsAtMs
            : Math.max(latestLimitedResetMs, win.resetsAtMs);
        }
      } else if (win.resetsAtMs !== null && win.resetsAtMs <= nowMs) {
        anyExpiredReset = true;
      }
    }

    if (anyLimited) {
      return { source: "codex", state: "limited", observedAtMs: nowMs, resetAtMs: latestLimitedResetMs };
    }
    if (anyExpiredReset || anyUnreadable) {
      return { source: "codex", state: "unknown", observedAtMs: null, resetAtMs: null };
    }
    return { source: "codex", state: "available", observedAtMs: nowMs, resetAtMs: null };
  }

  function quotaAutoContinueFormatTime(ms) {
    if (typeof ms !== "number" || !Number.isFinite(ms) || ms <= 0) return "";
    const date = new Date(ms);
    if (Number.isNaN(date.getTime())) return "";
    return `${String(date.getHours()).padStart(2, "0")}:${String(date.getMinutes()).padStart(2, "0")}`;
  }

  function quotaAutoContinueEmptyState() {
    return { version: 1, selected: {}, handledTurnIds: [] };
  }

  function normalizeQuotaAutoContinueState(raw) {
    if (!raw || typeof raw !== "object") return quotaAutoContinueEmptyState();
    const selected = {};
    if (raw.selected && typeof raw.selected === "object") {
      for (const [id, entry] of Object.entries(raw.selected)) {
        if (!id || !entry || typeof entry !== "object") continue;
        if (entry.hostId != null && entry.hostId !== "local") continue;
        selected[id] = {
          hostId: "local",
          selectionId: typeof entry.selectionId === "string" && entry.selectionId
            ? entry.selectionId : `legacy-${Number(entry.selectedAtMs) || 0}`,
          selectedAtMs: Number(entry.selectedAtMs) || 0,
          waiting: entry.waiting && typeof entry.waiting === "object" && typeof entry.waiting.turnId === "string"
            ? {
                turnId: entry.waiting.turnId,
                failedAtMs: Number(entry.waiting.failedAtMs) || 0,
                kind: entry.waiting.kind === "gateway429" ? "gateway429" : "direct",
                confirmed: entry.waiting.confirmed === true,
                model: typeof entry.waiting.model === "string" ? entry.waiting.model : "",
                route: typeof entry.waiting.route === "string" ? entry.waiting.route : "",
                lastAvailabilityState: typeof entry.waiting.lastAvailabilityState === "string" ? entry.waiting.lastAvailabilityState : "unknown",
                lastSource: typeof entry.waiting.lastSource === "string" ? entry.waiting.lastSource : null,
                resetAtMs: typeof entry.waiting.resetAtMs === "number" && Number.isFinite(entry.waiting.resetAtMs) ? entry.waiting.resetAtMs : null,
                checked: entry.waiting.checked === true,
              }
            : null,
          consecutiveAutoContinues: Math.max(0, Number(entry.consecutiveAutoContinues) || 0),
          lastAutoContinuedTurnId: typeof entry.lastAutoContinuedTurnId === "string" ? entry.lastAutoContinuedTurnId : null,
          lastAutoContinuedAtMs: Number(entry.lastAutoContinuedAtMs) || 0,
          stopped: entry.stopped === true,
          stoppedReason: typeof entry.stoppedReason === "string" ? entry.stoppedReason : null,
          title: typeof entry.title === "string" ? entry.title : "",
        };
      }
    }
    const handledTurnIds = Array.isArray(raw.handledTurnIds)
      ? raw.handledTurnIds.filter((id) => typeof id === "string" && id).slice(-quotaAutoContinueMaxHandledTurnIds)
      : [];
    return { version: 1, selected, handledTurnIds };
  }

  /**
   * 可单测的核心状态机：所有外部依赖通过参数注入。
   */
  function createQuotaAutoContinueController(deps) {
    const storageKey = deps.storageKey || quotaAutoContinueStorageKey;
    const leaseKey = deps.leaseKey || quotaAutoContinueLeaseKey;
    const lockName = deps.lockName || quotaAutoContinueLockName;
    const pollIntervalMs = deps.pollIntervalMs || quotaAutoContinuePollIntervalMs;
    const maxBackoffMs = deps.maxBackoffMs || quotaAutoContinueMaxBackoffMs;
    const leaseTtlMs = deps.leaseTtlMs || quotaAutoContinueLeaseTtlMs;
    const minGapMs = deps.minGapMs ?? quotaAutoContinueMinGapMs;
    const maxConsecutive = deps.maxConsecutiveFailures || quotaAutoContinueMaxConsecutiveFailures;
    const ownerId = `qac-${Math.random().toString(36).slice(2, 10)}-${Date.now().toString(36)}`;

    let selectionSeq = 0;
    let timer = null;
    let consecutivePollErrors = 0;
    let tickInFlight = false;
    const inspectCache = new Map();

    function loadState() {
      try {
        const text = deps.storage?.getItem?.(storageKey);
        if (!text) return quotaAutoContinueEmptyState();
        return normalizeQuotaAutoContinueState(JSON.parse(text));
      } catch {
        return quotaAutoContinueEmptyState();
      }
    }

    /** 返回是否真的写进去了：发送前必须确认，否则下次轮询会当成没处理过而重发。 */
    function saveState(state) {
      try {
        const trimmed = {
          version: 1,
          selected: state.selected || {},
          handledTurnIds: Array.isArray(state.handledTurnIds)
            ? state.handledTurnIds.slice(-quotaAutoContinueMaxHandledTurnIds)
            : [],
        };
        const text = JSON.stringify(trimmed);
        deps.storage?.setItem?.(storageKey, text);
        return deps.storage?.getItem?.(storageKey) === text;
      } catch {
        // 存储不可用时不抛错打断页面。
        return false;
      }
    }

    function readLease() {
      try {
        const text = deps.storage?.getItem?.(leaseKey);
        if (!text) return null;
        const parsed = JSON.parse(text);
        if (!parsed || typeof parsed.ownerId !== "string") return null;
        return parsed;
      } catch {
        return null;
      }
    }

    async function withExecutionLock(fn) {
      if (deps.locks && typeof deps.locks.request === "function") {
        return deps.locks.request(lockName, { ifAvailable: true }, async (lock) => {
          if (!lock) return { skipped: true, reason: "lock_busy" };
          return await fn();
        });
      }
      // 无 Web Locks 接口时用带过期时间的 localStorage 租约兜底。
      const now = deps.now();
      const existing = readLease();
      if (existing && existing.ownerId !== ownerId && Number(existing.expiresAtMs) > now) {
        return { skipped: true, reason: "lease_busy" };
      }
      const nextLease = { ownerId, expiresAtMs: now + leaseTtlMs };
      try {
        deps.storage?.setItem?.(leaseKey, JSON.stringify(nextLease));
      } catch {
        return { skipped: true, reason: "lease_write_failed" };
      }
      const verified = readLease();
      if (!verified || verified.ownerId !== ownerId) {
        return { skipped: true, reason: "lease_lost" };
      }
      try {
        return await fn();
      } finally {
        const latest = readLease();
        if (latest && latest.ownerId === ownerId) {
          try {
            if (typeof deps.storage?.removeItem === "function") deps.storage.removeItem(leaseKey);
            else deps.storage?.setItem?.(leaseKey, JSON.stringify({ ownerId, expiresAtMs: 0 }));
          } catch {}
        }
      }
    }

    function activeSelectedIds(state) {
      return Object.entries(state.selected)
        .filter(([, entry]) => entry && !entry.stopped)
        .map(([id]) => id);
    }

    function isSelected(threadId) {
      if (!threadId) return false;
      return Boolean(loadState().selected[threadId]);
    }

    function getEntry(threadId) {
      if (!threadId) return null;
      return loadState().selected[threadId] || null;
    }

    function setSelected(threadId, selected, title = "") {
      if (!threadId) return false;
      const state = loadState();
      if (selected) {
        const existing = state.selected[threadId];
        if (!existing) {
          state.selected[threadId] = {
            hostId: "local",
            selectionId: `${ownerId}-${++selectionSeq}`,
            selectedAtMs: deps.now(),
            waiting: null,
            consecutiveAutoContinues: 0,
            lastAutoContinuedTurnId: null,
            lastAutoContinuedAtMs: 0,
            stopped: false,
            stoppedReason: null,
            title: String(title || "").trim(),
          };
        } else {
          if (title) existing.title = String(title).trim();
          if (existing.stopped) {
            existing.selectionId = `${ownerId}-${++selectionSeq}`;
            existing.stopped = false;
            existing.stoppedReason = null;
            existing.consecutiveAutoContinues = 0;
            existing.lastAutoContinuedTurnId = null;
            existing.lastAutoContinuedAtMs = 0;
          }
        }
      } else {
        delete state.selected[threadId];
        inspectCache.delete(threadId);
      }
      saveState(state);
      deps.onStateChange?.();
      sync();
      return Boolean(state.selected[threadId]);
    }

    function reEnable(threadId) {
      if (!threadId) return;
      const state = loadState();
      const existing = state.selected[threadId];
      if (!existing) {
        setSelected(threadId, true);
        return;
      }
      existing.selectionId = `${ownerId}-${++selectionSeq}`;
      existing.stopped = false;
      existing.stoppedReason = null;
      existing.consecutiveAutoContinues = 0;
      existing.lastAutoContinuedTurnId = null;
      existing.lastAutoContinuedAtMs = 0;
      saveState(state);
      inspectCache.delete(threadId);
      deps.onStateChange?.();
      sync();
    }

    async function inspectThread(threadId, { forceTurns = false, prepareSend = false, checkedModel = "" } = {}) {
      const meta = await deps.readThreadMeta(threadId, prepareSend, checkedModel);
      if (!meta || meta.exists === false) {
        inspectCache.delete(threadId);
        return { eligible: false, exists: false, meta: null, turns: null, lastTurn: null, failureKind: "none" };
      }
      if (meta.archived || meta.ephemeral || meta.local === false || meta.shared || meta.canAcceptDirectInput === false) {
        inspectCache.delete(threadId);
        return { eligible: false, exists: true, meta, turns: null, lastTurn: null, failureKind: "none" };
      }
      const busy = meta.running === true || meta.hasPendingRequests === true;
      const cached = inspectCache.get(threadId);
      let turns;
      if (!forceTurns && !busy && cached && cached.updatedAt !== null && meta.updatedAt !== null && cached.updatedAt === meta.updatedAt) {
        turns = cached.turns;
      } else {
        turns = meta.preparedTurns || await deps.readThreadTurns(threadId, meta.client);
        if (!Array.isArray(turns)) turns = [];
        // updatedAt 只精确到秒，运行中的一轮可能在同一秒内失败；只缓存已经结束的结果。
        const settled = turns.length && ["completed", "failed", "interrupted"].includes(turns[turns.length - 1]?.status);
        if (!busy && settled) inspectCache.set(threadId, { updatedAt: meta.updatedAt ?? null, turns });
        else inspectCache.delete(threadId);
      }
      const lastTurn = turns.length ? turns[turns.length - 1] : null;
      const failureKind = classifyQuotaFailureTurn(lastTurn);
      return {
        eligible: !busy,
        exists: true,
        meta,
        turns,
        lastTurn,
        failureKind,
      };
    }

    /** 上次自动继续之后有没有真的往前走：有一轮完成，或额度再次用完前已经有过输出。 */
    function anyProgressAfter(turns, previousTurnId) {
      if (!Array.isArray(turns) || !turns.length) return false;
      const last = turns[turns.length - 1];
      if (last?.status === "completed") return true;
      if (!previousTurnId) return false;
      const idx = turns.findIndex((turn) => turn?.id === previousTurnId);
      if (idx >= 0) {
        for (let i = idx + 1; i < turns.length; i += 1) {
          if (turns[i]?.status === "completed" || turns[i]?.madeProgress === true) return true;
        }
        return false;
      }
      // 旧轮次已滑出读取范围：读到的都是它之后的轮次。
      return turns.some((turn) => turn?.status === "completed" || turn?.madeProgress === true);
    }

    async function processThread(threadId, rechecked = null) {
      if (typeof verifiedQueueOwns === "function" && verifiedQueueOwns(threadId)) return;
      if (!deps.isEnabled() || !deps.isCurrent()) return;
      let state = loadState();
      let entry = state.selected[threadId];
      if (!entry || entry.stopped) return;
      const { selectionId } = entry;

      const info = rechecked || await inspectThread(threadId, { forceTurns: false });
      if (!deps.isEnabled() || !deps.isCurrent()) return;

      // 重新读取存储避免覆盖用户同时做的取消操作。
      state = loadState();
      entry = state.selected[threadId];
      if (entry?.selectionId !== selectionId || entry.stopped) return;

      if (info.meta?.title) entry.title = info.meta.title;

      // 找不到会话时不动等待状态：可能只是还没加载好，下次再看。
      if (!info.exists) return;
      if (!info.meta || info.meta.archived || info.meta.ephemeral
          || info.meta.local === false || info.meta.shared || info.meta.canAcceptDirectInput === false) {
        if (entry.waiting) {
          entry.waiting = null;
          saveState(state);
          deps.onStateChange?.();
        }
        return;
      }

      if (!info.eligible) {
        // 运行中或有待审批/待回答，不发送也不丢弃已有状态。
        return;
      }

      // 检查自上次自动继续之后是否有任意一轮成功：有则清零连续失败计数。
      if (entry.lastAutoContinuedTurnId && anyProgressAfter(info.turns, entry.lastAutoContinuedTurnId)) {
        entry.consecutiveAutoContinues = 0;
        entry.lastAutoContinuedTurnId = null;
        saveState(state);
      } else if (info.lastTurn?.status === "completed" && entry.consecutiveAutoContinues > 0) {
        entry.consecutiveAutoContinues = 0;
        entry.lastAutoContinuedTurnId = null;
        saveState(state);
      }

      const lastTurn = info.lastTurn;
      const turnId = lastTurn?.id || "";
      if (info.failureKind === "none" || !turnId) {
        if (entry.waiting) {
          entry.waiting = null;
          saveState(state);
          deps.onStateChange?.();
        }
        return;
      }

      if (state.handledTurnIds.includes(turnId)) {
        if (entry.waiting) {
          entry.waiting = null;
          saveState(state);
          deps.onStateChange?.();
        }
        return;
      }

      const model = info.meta.model || "";
      const route = info.meta.route || "";
      const existingWaiting = entry.waiting?.turnId === turnId && entry.waiting.kind === info.failureKind
        && entry.waiting.model === model && entry.waiting.route === route ? entry.waiting : null;
      const rawQuota = await deps.checkQuota(model);
      if (!deps.isEnabled() || !deps.isCurrent()) return;

      const quota = {
        source: typeof rawQuota?.source === "string" ? rawQuota.source : null,
        state: rawQuota?.state === "available" || rawQuota?.state === "limited" ? rawQuota.state : "unknown",
        observedAtMs: typeof rawQuota?.observedAtMs === "number" && Number.isFinite(rawQuota.observedAtMs) ? rawQuota.observedAtMs : null,
        resetAtMs: typeof rawQuota?.resetAtMs === "number" && Number.isFinite(rawQuota.resetAtMs) ? rawQuota.resetAtMs : null,
      };

      state = loadState();
      entry = state.selected[threadId];
      if (entry?.selectionId !== selectionId || entry.stopped || state.handledTurnIds.includes(turnId)) return;

      // 429 重试耗尽只有在后端同时报 limited（或本轮此前已被 limited 确认过）时才算额度失败。
      const confirmed = info.failureKind === "direct"
        || Boolean(existingWaiting?.confirmed)
        || quota.state === "limited";
      if (!confirmed) {
        if (entry.waiting) {
          entry.waiting = null;
          saveState(state);
          deps.onStateChange?.();
        }
        return;
      }

      // 连续 3 次自动继续后又因额度失败（中间没有任何一轮成功）→ 停下并提示用户。
      if (entry.lastAutoContinuedTurnId && turnId !== entry.lastAutoContinuedTurnId
          && entry.consecutiveAutoContinues >= maxConsecutive) {
        entry.stopped = true;
        entry.stoppedReason = "consecutive_limit";
        entry.waiting = null;
        saveState(state);
        deps.onStateChange?.();
        const displayTitle = entry.title || `#${threadId.slice(-8)}`;
        deps.onToast?.(
          _quotaAutoTf(
            "「{0}」连续 3 次继续后额度仍不够，已暂停自动继续",
            "\"{0}\" hit the quota limit 3 times in a row after auto-continue; paused",
            [displayTitle],
          ),
          { type: "warn" },
        );
        return;
      }

      const failedAtMs = existingWaiting?.failedAtMs
        ?? extractQuotaFailureTimeMs(lastTurn, info.meta.updatedAt, deps.now());

      entry.waiting = {
        turnId,
        failedAtMs,
        kind: info.failureKind,
        confirmed: true,
        model,
        route,
        lastAvailabilityState: quota.state,
        lastSource: quota.source,
        resetAtMs: quota.resetAtMs,
        checked: true,
      };
      saveState(state);
      deps.onStateChange?.();

      // 只有拿到「确认可用」的读数，且观测时间严格晚于本次失败，才继续。
      if (quota.state !== "available" || quota.observedAtMs === null || !(quota.observedAtMs > failedAtMs)) {
        return;
      }

      // 刚自动继续过又失败，说明读数不可靠或只是部分模型受限：隔一段时间再试。
      if (entry.lastAutoContinuedAtMs && deps.now() - entry.lastAutoContinuedAtMs < minGapMs) return;

      // 先恢复未加载会话、检查执行状态，再读最后一轮。落盘到发起请求之间不再等待。
      const verify = await inspectThread(threadId, { forceTurns: true, prepareSend: true, checkedModel: model });
      if (!deps.isEnabled() || !deps.isCurrent()) return;
      if (!verify.eligible || !verify.exists || !verify.meta) return;
      if (verify.meta.archived || verify.meta.ephemeral || verify.meta.local === false
          || verify.meta.shared || verify.meta.canAcceptDirectInput === false) return;
      if (verify.lastTurn?.id !== turnId || verify.failureKind !== info.failureKind) return;

      const freshState = loadState();
      const freshEntry = freshState.selected[threadId];
      if (freshEntry?.selectionId !== selectionId || freshEntry.stopped || freshState.handledTurnIds.includes(turnId)) return;
      // 恢复未加载会话或用户改模型后，旧读数和之前的 429 确认都不能跨路由沿用。
      // 在同一把执行锁内仅补查一次，若仍在变化就留给下次轮询。
      if ((verify.meta.model || "") !== model || (verify.meta.route || "") !== route) {
        if (!rechecked && (!model || verify.meta.model)) return processThread(threadId, verify);
        return;
      }

      // 发送前先把已处理的轮次 id 落盘：发送结果不明或抛错也绝不重发。
      freshState.handledTurnIds.push(turnId);
      freshEntry.consecutiveAutoContinues = (freshEntry.consecutiveAutoContinues || 0) + 1;
      freshEntry.lastAutoContinuedTurnId = turnId;
      freshEntry.lastAutoContinuedAtMs = deps.now();
      freshEntry.waiting = null;
      if (verify.meta.title) freshEntry.title = verify.meta.title;
      if (!saveState(freshState)) return;
      inspectCache.delete(threadId);
      deps.onStateChange?.();

      const text = deps.continueText();
      try {
        await deps.sendContinue(threadId, text, { client: verify.meta.client, selectionId, turnId, model });
        const latest = getEntry(threadId);
        if (!deps.isEnabled() || !deps.isCurrent() || latest?.selectionId !== selectionId || latest.stopped) return;
        const displayTitle = freshEntry.title || `#${threadId.slice(-8)}`;
        deps.onToast?.(
          _quotaAutoTf(
            "额度已恢复，已自动继续「{0}」",
            "Quota recovered; auto-continued \"{0}\"",
            [displayTitle],
          ),
          null,
        );
      } catch {
        // 发送异常或结果不明：已处理轮次 id 保持已落盘，绝不重试。
      }
    }

    function nextDelayMs() {
      const factor = 2 ** Math.min(consecutivePollErrors, 4);
      return Math.min(maxBackoffMs, pollIntervalMs * factor);
    }

    function scheduleNext() {
      deps.clearTimeout(timer);
      timer = null;
      if (!deps.isEnabled() || !deps.isCurrent()) return;
      const state = loadState();
      if (!activeSelectedIds(state).length) return;
      timer = deps.setTimeout(() => {
        timer = null;
        void tick().finally(() => scheduleNext());
      }, nextDelayMs());
    }

    async function tick() {
      if (tickInFlight) return { skipped: true, reason: "in_flight" };
      if (!deps.isEnabled() || !deps.isCurrent()) return { skipped: true, reason: "disabled" };
      const initial = loadState();
      if (!activeSelectedIds(initial).length) return { skipped: true, reason: "no_selection" };
      tickInFlight = true;
      try {
        return await withExecutionLock(async () => {
          if (!deps.isEnabled() || !deps.isCurrent()) return { skipped: true, reason: "disabled" };
          const state = loadState();
          const ids = activeSelectedIds(state);
          if (!ids.length) return { skipped: true, reason: "no_selection" };
          let anyError = false;
          for (const threadId of ids) {
            if (!deps.isEnabled() || !deps.isCurrent()) break;
            try {
              await processThread(threadId);
            } catch {
              anyError = true;
            }
          }
          consecutivePollErrors = anyError ? consecutivePollErrors + 1 : 0;
          return { skipped: false, checked: ids.length, anyError };
        });
      } catch {
        consecutivePollErrors += 1;
        return { skipped: false, error: true };
      } finally {
        tickInFlight = false;
      }
    }

    function sync() {
      deps.clearTimeout(timer);
      timer = null;
      if (!deps.isEnabled() || !deps.isCurrent()) {
        consecutivePollErrors = 0;
        inspectCache.clear();
        deps.onStateChange?.();
        return;
      }
      scheduleNext();
    }

    function dispose() {
      deps.clearTimeout(timer);
      timer = null;
      inspectCache.clear();
    }

    return {
      loadState,
      isSelected,
      getEntry,
      setSelected,
      reEnable,
      inspectThread,
      tick,
      sync,
      dispose,
      getConsecutiveErrors: () => consecutivePollErrors,
      hasScheduledTimer: () => timer !== null,
    };
  }

  // ── 页面运行时接线（app-server / 桥接 / 浮标 / 菜单）──────────────────────────

  function quotaAutoContinueSettings() {
    try {
      return codexPlusSettings() || {};
    } catch {
      return {};
    }
  }

  function quotaAutoContinueEnabled() {
    return quotaAutoContinueSettings().quotaAutoContinue === true
      && !globalThis.__codexPlusBuiltinInactive?.has("quota-auto-continue");
  }

  function quotaAutoContinueMessageText() {
    return _quotaAutoL(
      "额度已恢复，请从刚才中断的地方继续。",
      "Quota has recovered. Please continue from where you left off.",
    );
  }

  async function quotaAutoContinueLocalClient() {
    if (typeof codexPlusAppServerClient !== "function") return null;
    const client = await codexPlusAppServerClient("local");
    if (!client || typeof client.getHostId !== "function" || (await client.getHostId()) !== "local") return null;
    return client;
  }

  // app-server 的会话头没有归档标记，归档后文件会移到 archived_sessions 目录。
  function quotaAutoContinueArchived(thread) {
    return thread?.archived === true || thread?.archivedAt != null
      || /[\\/]archived_sessions[\\/]/.test(String(thread?.path || ""));
  }

  function quotaAutoContinueThreadFlags(thread, state) {
    const requests = [
      ...(Array.isArray(state?.requests) ? state.requests : []),
      ...(Array.isArray(thread.requests) ? thread.requests : []),
    ];
    return {
      archived: quotaAutoContinueArchived(thread) || state?.archived === true || state?.isArchived === true,
      shared: state?.threadAccess === "shared" || thread.threadAccess === "shared",
      local: (state?.hostId == null || state.hostId === "local") && (thread.hostId == null || thread.hostId === "local"),
      running: state?.threadRuntimeStatus?.type === "active" || thread.status?.type === "active",
      hasPendingRequests: requests.some((req) => req && req.completed !== true)
        || [thread.status, state?.threadRuntimeStatus].some(status => status?.activeFlags?.some(
          flag => flag === "waitingOnApproval" || flag === "waitingOnUserInput")),
    };
  }

  // 临时读不到（刚启动、连接断开）一律抛出，由轮询退避重试；只有确实没有这个会话才返回 exists: false。
  async function quotaAutoContinueReadThreadMeta(threadId, prepareSend = false, checkedModel = "", resumed = null) {
    const client = await quotaAutoContinueLocalClient();
    if (!client) throw new Error("本机会话服务不可用");
    let state = null;
    try {
      state = await codexPlusRemoteConversation(client, threadId);
    } catch (error) {
      if (/不是本机可操作的会话/.test(String(error))) {
        return { exists: true, local: false, shared: true };
      }
      throw error;
    }
    let thread = null;
    try {
      thread = await codexPlusRemoteReadThread(client, threadId, false);
    } catch (error) {
      if (/thread not loaded|thread not found|no rollout found/i.test(String(error?.message ?? error))) return { exists: false };
      throw error;
    }
    if (!thread || thread.id !== threadId) return { exists: false };
    let flags = quotaAutoContinueThreadFlags(thread, state);
    const prepare = prepareSend && flags.local && !flags.shared && !flags.archived
      && !thread.ephemeral && thread.canAcceptDirectInput !== false && !flags.running && !flags.hasPendingRequests;
    if (prepare && !resumed && thread.status?.type === "notLoaded") {
      const result = await client.sendRequest("thread/resume", { threadId, excludeTurns: true });
      if (result?.thread?.id && result.thread.id !== threadId) return { exists: false };
      return quotaAutoContinueReadThreadMeta(threadId, true, checkedModel, result || {});
    }
    let execution = null;
    if (typeof client.getThreadExecutionState === "function") {
      try {
        execution = await client.getThreadExecutionState(threadId);
      } catch (error) {
        if (prepareSend) throw error;
      }
    }
    const executing = Boolean(execution?.activeTurnId) || execution?.inProgress === true;
    let preparedTurns = null;
    if (prepare && !executing) {
      // 读执行状态和历史时也能切换模型，最后取一次原生会话选择，复用本次已读取的失败轮。
      preparedTurns = await quotaAutoContinueReadThreadTurns(threadId, client);
      state = await codexPlusRemoteConversation(client, threadId);
      flags = quotaAutoContinueThreadFlags(thread, state);
    }
    const settings = state?.latestThreadSettings;
    // 恢复结果可补全旧的内存记录，但不能覆盖查额期间用户新选的模型。
    const selected = settings?.model || state?.latestModel || "";
    const restored = selected && selected !== checkedModel ? null : resumed;
    const model = restored?.model || restored?.thread?.model || selected || thread.model || "";
    const backend = typeof codexPlusBackendSettings === "object" ? codexPlusBackendSettings : null;
    const route = JSON.stringify([
      settings?.modelProvider || state?.modelProvider || "",
      restored?.modelProvider || restored?.thread?.modelProvider || thread.modelProvider || "",
      backend?.relayProfilesEnabled, backend?.activeRelayId, backend?.activeAggregateRelayId,
      backend?.activeRelayCodexProvider, backend?.modelCatalogSourceIdentity, backend?.modelCatalogFingerprint,
    ]);
    const title = String(thread.name || state?.title || thread.preview || "").trim();
    return {
      client: prepareSend ? client : null,
      cwd: thread.cwd,
      preparedTurns,
      exists: true,
      ...flags,
      ephemeral: thread.ephemeral === true,
      canAcceptDirectInput: thread.canAcceptDirectInput !== false,
      running: flags.running || executing,
      updatedAt: thread.updatedAt ?? state?.updatedAt ?? null,
      statusType: thread.status?.type || state?.threadRuntimeStatus?.type || "idle",
      historyMode: thread.historyMode || null,
      model: String(model).trim(),
      route,
      title,
    };
  }

  async function quotaAutoContinueReadThreadTurns(threadId, preparedClient) {
    const client = preparedClient || await quotaAutoContinueLocalClient();
    if (!client) throw new Error("本机会话服务不可用");
    const header = await codexPlusRemoteReadThread(client, threadId, false);
    let turns;
    if (header?.historyMode === "paginated") {
      // 只看最近几轮。读取失败要抛出：当成「没有轮次」会丢掉等待状态。
      let page;
      try {
        page = await client.sendRequest("thread/turns/list", { threadId, limit: 5, sortDirection: "desc", itemsView: "full" });
      } catch (error) {
        // 新建的分页会话在首条消息前没有历史文件；只有这个明确的响应等价于空列表。
        if (/thread\/turns\/list is unavailable before first user message/i.test(String(error?.message ?? error))) return [];
        throw error;
      }
      if (!Array.isArray(page?.data)) throw new Error("会话历史读取失败");
      turns = page.data.slice().reverse();
    } else {
      turns = ((await codexPlusRemoteReadThread(client, threadId, true))?.turns ?? []).slice(-5);
    }
    return turns.map((turn) => ({
      id: turn?.turnId ?? turn?.id ?? "",
      status: turn?.status ?? "",
      reply: (turn?.items ?? []).filter(item => item?.type === "agentMessage").at(-1)?.text || "",
      error: turn?.error ?? null,
      completedAtMs: quotaAutoContinueToMs(turn?.completedAtMs ?? turn?.completedAt),
      startedAtMs: quotaAutoContinueToMs(turn?.turnStartedAtMs ?? turn?.startedAt),
      madeProgress: (turn?.items ?? []).some((item) => !["userMessage", "steeringUserMessage"].includes(item?.type)),
    }));
  }

  async function quotaAutoContinueCheckQuota(model) {
    let response = null;
    try {
      const payload = { model: String(model || "") };
      if (typeof readCodexAppServerPreparation === "function") {
        response = await readCodexAppServerPreparation("/quota/availability", payload, quotaAutoContinueQuotaTimeoutMs);
      } else if (typeof postJson === "function") {
        response = await postJson("/quota/availability", payload);
      }
    } catch {
      return { source: "relay", state: "unknown", observedAtMs: null, resetAtMs: null };
    }
    if (!response || response.status !== "ok") {
      return { source: "relay", state: "unknown", observedAtMs: null, resetAtMs: null };
    }
    if (response.source === "codex") {
      try {
        const client = await quotaAutoContinueLocalClient();
        if (!client) return { source: "codex", state: "unknown", observedAtMs: null, resetAtMs: null };
        const limits = await client.sendRequest("account/rateLimits/read", {});
        return evaluateCodexRateLimits(limits, Date.now(), model);
      } catch {
        return { source: "codex", state: "unknown", observedAtMs: null, resetAtMs: null };
      }
    }
    return {
      source: response.source || "relay",
      state: response.state || "unknown",
      observedAtMs: typeof response.observedAtMs === "number" && Number.isFinite(response.observedAtMs) ? response.observedAtMs : null,
      resetAtMs: typeof response.resetAtMs === "number" && Number.isFinite(response.resetAtMs) ? response.resetAtMs : null,
    };
  }

  async function quotaAutoContinueSendContinue(threadId, text, { client, selectionId, turnId, model }) {
    const entry = quotaAutoContinueController.getEntry(threadId);
    if (!quotaAutoContinueEnabled() || !codexPlusInjectionStillCurrent()
        || (typeof verifiedQueueOwns === "function" && verifiedQueueOwns(threadId))
        || entry?.selectionId !== selectionId || entry.stopped || entry.lastAutoContinuedTurnId !== turnId) {
      throw new Error("自动继续已停用");
    }
    await client.sendRequest("turn/start", {
      threadId,
      ...(model ? { model } : {}),
      input: [{ type: "text", text }],
    });
    // 这一轮已经开始，撤掉「等待额度恢复」的浮标。
    if (threadId === quotaAutoContinueCurrentThreadId()) quotaAutoContinueClearCurrentFailure();
  }

  const quotaAutoContinueMenuListeners = new Set();
  let quotaAutoContinueCurrentView = { threadId: "", status: "none", resetAtMs: null, title: "" };
  let quotaAutoContinueInspectSeq = 0;

  function quotaAutoContinueNotifyMenuItems() {
    for (const listener of [...quotaAutoContinueMenuListeners]) {
      try {
        listener();
      } catch {}
    }
  }

  const quotaAutoContinueController = createQuotaAutoContinueController({
    isEnabled: quotaAutoContinueEnabled,
    isCurrent: () => (typeof codexPlusInjectionStillCurrent === "function" ? codexPlusInjectionStillCurrent() : true),
    now: () => Date.now(),
    storage: typeof localStorage !== "undefined" ? localStorage : null,
    locks: typeof navigator !== "undefined" ? navigator.locks : null,
    setTimeout: (fn, delay) => window.setTimeout(fn, delay),
    clearTimeout: (id) => window.clearTimeout(id),
    readThreadMeta: quotaAutoContinueReadThreadMeta,
    readThreadTurns: quotaAutoContinueReadThreadTurns,
    checkQuota: quotaAutoContinueCheckQuota,
    sendContinue: quotaAutoContinueSendContinue,
    continueText: quotaAutoContinueMessageText,
    onToast: (message, options) => {
      if (typeof showToast === "function") showToast(message, options);
    },
    onStateChange: () => {
      quotaAutoContinueNotifyMenuItems();
      quotaAutoContinueRenderChip();
    },
  });

  /** 当前会话又开始运行：失败状态已过时，先收起浮标，等这一轮结束再重新判断。 */
  function quotaAutoContinueClearCurrentFailure() {
    if (quotaAutoContinueCurrentView.status === "none") return;
    quotaAutoContinueInspectSeq += 1;
    quotaAutoContinueCurrentView = { ...quotaAutoContinueCurrentView, status: "none", resetAtMs: null };
    quotaAutoContinueRenderChip();
  }

  function quotaAutoContinueCurrentThreadId() {
    const ref = typeof currentSessionRef === "function" ? currentSessionRef() : null;
    const id = ref?.session_id || (typeof locationThreadId === "function" ? locationThreadId() : "");
    if (!id) return "";
    if (ref && "host_id" in ref) return ref.host_id === "local" ? String(id) : "";
    return window.location?.pathname === `/local/${id}` ? String(id) : "";
  }

  /** 确保不与 81-capacity-auto-retry.js 的浮标重叠。 */
  function quotaAutoContinueChipBottomPx() {
    const capChip = typeof capacityAutoRetryChipId === "string"
      ? document.getElementById(capacityAutoRetryChipId)
      : document.getElementById("codex-plus-capacity-auto-retry");
    if (capChip && capChip.style?.display && capChip.style.display !== "none") {
      return 192;
    }
    return 148;
  }

  function quotaAutoContinueChip() {
    let chip = document.getElementById(quotaAutoContinueChipId);
    if (chip) return chip;
    if (!document.body) return null;
    chip = document.createElement("div");
    chip.id = quotaAutoContinueChipId;
    chip.setAttribute("data-codex-plus-ext", "quota-auto-continue");
    chip.setAttribute("role", "status");
    chip.style.cssText = [
      "position:fixed",
      "z-index:2147483600",
      "inset-inline-end:24px",
      "bottom:148px",
      "display:none",
      "align-items:center",
      "gap:8px",
      "max-width:min(64vw,460px)",
      "padding:6px 10px",
      "border:1px solid color-mix(in srgb,currentColor 22%,transparent)",
      "border-radius:999px",
      "background:color-mix(in srgb,var(--color-surface-elevated-secondary,var(--color-token-bg-primary,#202020)) 92%,transparent)",
      "color:var(--color-token-text-secondary,rgba(210,210,220,.9))",
      "font:12px/16px ui-sans-serif,system-ui,-apple-system,'PingFang SC',sans-serif",
      "box-shadow:var(--shadow-dropdown-overlay,0 4px 16px rgba(0,0,0,.28))",
      "user-select:none",
    ].join(";");
    const text = document.createElement("span");
    text.setAttribute("data-codex-plus-quota-continue-text", "true");
    const action = document.createElement("button");
    action.type = "button";
    action.setAttribute("data-codex-plus-quota-continue-action", "true");
    action.style.cssText = "display:none;cursor:pointer;color:inherit;background:transparent;border:0;font:inherit;text-decoration:underline;padding:0;white-space:nowrap";
    action.addEventListener("click", () => {
      const kind = action.dataset.actionKind || "";
      const threadId = action.dataset.threadId;
      if (!threadId || !quotaAutoContinueEnabled() || threadId !== quotaAutoContinueCurrentThreadId()
          || threadId !== quotaAutoContinueCurrentView.threadId) return;
      if (kind === "enable") {
        quotaAutoContinueController.setSelected(threadId, true, quotaAutoContinueCurrentView.title);
        void quotaAutoContinueController.tick();
      } else if (kind === "cancel") {
        quotaAutoContinueController.setSelected(threadId, false);
      } else if (kind === "reenable") {
        quotaAutoContinueController.reEnable(threadId);
        void quotaAutoContinueController.tick();
      }
      quotaAutoContinueRenderChip();
    });
    for (const child of [text, action]) chip.appendChild(child);
    document.body.appendChild(chip);
    return chip;
  }

  function quotaAutoContinueRenderChip() {
    const chip = quotaAutoContinueChip();
    if (!chip) return;
    if (!quotaAutoContinueEnabled()) {
      chip.style.display = "none";
      return;
    }
    const threadId = quotaAutoContinueCurrentThreadId();
    if (!threadId || quotaAutoContinueCurrentView.threadId !== threadId) {
      chip.style.display = "none";
      return;
    }
    const entry = quotaAutoContinueController.getEntry(threadId);
    const failed = quotaAutoContinueCurrentView.status === "quota_failed";
    if (!failed && !entry?.stopped) {
      chip.style.display = "none";
      return;
    }
    const textNode = chip.querySelector("[data-codex-plus-quota-continue-text]");
    const actionBtn = chip.querySelector("[data-codex-plus-quota-continue-action]");
    if (!textNode || !actionBtn) {
      chip.style.display = "none";
      return;
    }

    let label = "";
    let actionLabel = "";
    let actionKind = "";

    if (entry?.stopped) {
      label = _quotaAutoL(
        "连续 3 次继续后额度仍不够，已暂停",
        "Paused after 3 consecutive quota failures",
      );
      actionLabel = _quotaAutoL("重新开启", "Re-enable");
      actionKind = "reenable";
    } else if (!entry) {
      label = _quotaAutoL("额度已用完", "Quota reached");
      actionLabel = _quotaAutoL("恢复后自动继续", "Auto-continue when recovered");
      actionKind = "enable";
    } else if (entry.waiting?.checked && entry.waiting.lastAvailabilityState === "unknown") {
      label = _quotaAutoL(
        "暂时查不到额度，确认恢复后才会自动继续",
        "Quota can't be read right now; will continue only once recovery is confirmed",
      );
      actionLabel = _quotaAutoL("取消", "Cancel");
      actionKind = "cancel";
    } else {
      const resetAtMs = entry.waiting?.resetAtMs ?? quotaAutoContinueCurrentView.resetAtMs ?? null;
      const clock = resetAtMs && resetAtMs > Date.now() ? quotaAutoContinueFormatTime(resetAtMs) : "";
      label = clock
        ? _quotaAutoTf(
            "等待额度恢复，之后自动继续（预计 {0}）",
            "Waiting for quota to recover, then auto-continuing (est. {0})",
            [clock],
          )
        : _quotaAutoL(
            "等待额度恢复，之后自动继续",
            "Waiting for quota to recover, then auto-continuing",
          );
      actionLabel = _quotaAutoL("取消", "Cancel");
      actionKind = "cancel";
    }

    textNode.textContent = label;
    actionBtn.textContent = actionLabel;
    actionBtn.dataset.actionKind = actionKind;
    actionBtn.dataset.threadId = threadId;
    actionBtn.style.display = actionLabel ? "inline" : "none";
    chip.style.bottom = `${quotaAutoContinueChipBottomPx()}px`;
    chip.style.display = "inline-flex";
  }

  async function refreshQuotaAutoContinueCurrentThread({ force = false } = {}) {
    if (!quotaAutoContinueEnabled()) {
      quotaAutoContinueCurrentView = { threadId: "", status: "none", resetAtMs: null, title: "" };
      quotaAutoContinueRenderChip();
      return;
    }
    const threadId = quotaAutoContinueCurrentThreadId();
    if (!threadId) {
      quotaAutoContinueCurrentView = { threadId: "", status: "none", resetAtMs: null, title: "" };
      quotaAutoContinueRenderChip();
      return;
    }
    if (!force && quotaAutoContinueCurrentView.threadId === threadId && quotaAutoContinueCurrentView.checkedAt) {
      quotaAutoContinueRenderChip();
      return;
    }
    const seq = ++quotaAutoContinueInspectSeq;
    try {
      const info = await quotaAutoContinueController.inspectThread(threadId, { forceTurns: force });
      if (seq !== quotaAutoContinueInspectSeq || !quotaAutoContinueEnabled()) return;
      let isQuotaFailed = false;
      let resetAtMs = null;
      if (info.eligible && info.lastTurn && info.failureKind === "direct") {
        isQuotaFailed = true;
      } else if (info.eligible && info.lastTurn && info.failureKind === "gateway429") {
        const entry = quotaAutoContinueController.getEntry(threadId);
        if (entry?.waiting?.turnId === info.lastTurn.id && entry.waiting.confirmed
            && entry.waiting.model === info.meta?.model && entry.waiting.route === info.meta?.route) {
          isQuotaFailed = true;
          resetAtMs = entry.waiting.resetAtMs ?? null;
        } else {
          const quota = await quotaAutoContinueCheckQuota(info.meta?.model || "");
          if (seq !== quotaAutoContinueInspectSeq || !quotaAutoContinueEnabled()) return;
          if (quota.state === "limited") {
            isQuotaFailed = true;
            resetAtMs = quota.resetAtMs ?? null;
          }
        }
      }
      quotaAutoContinueCurrentView = {
        threadId,
        status: isQuotaFailed ? "quota_failed" : "none",
        resetAtMs,
        title: info.meta?.title || "",
        checkedAt: Date.now(),
      };
      quotaAutoContinueRenderChip();
    } catch {
      // 探测失败不抛错打断扫描。
    }
  }

  /**
   * 会话行「…」菜单自绘项：显示是否已选中，点一下切换；通过订阅集实时刷新，避免缓存菜单打勾状态过期。
   */
  function renderQuotaAutoContinueRowAction({ container, row, session_id, host_id, title, close }) {
    if (!row || !session_id || host_id !== "local") { container.hidden = true; return; }
    const button = document.createElement("button");
    button.type = "button";
    button.setAttribute("role", "menuitemcheckbox");
    button.className = "codex-session-more-menu-item";
    button.style.cssText = "justify-content:space-between;gap:8px";

    const left = document.createElement("span");
    left.style.cssText = "display:inline-flex;align-items:center;gap:8px;min-width:0";
    const icon = document.createElement("span");
    icon.className = "codex-session-more-menu-icon";
    icon.textContent = "↻";
    const label = document.createElement("span");
    left.appendChild(icon);
    left.appendChild(label);

    const check = document.createElement("span");
    check.setAttribute("aria-hidden", "true");
    check.style.cssText = "font-size:12px;opacity:.9;min-width:12px;text-align:center";

    button.appendChild(left);
    button.appendChild(check);

    const update = () => {
      const selected = quotaAutoContinueController.isSelected(session_id);
      label.textContent = _quotaAutoL("额度恢复后自动继续", "Auto-continue after quota recovers");
      button.setAttribute("aria-checked", String(selected));
      check.textContent = selected ? "✓" : "";
    };

    button.addEventListener("click", (event) => {
      event.preventDefault();
      event.stopPropagation();
      const current = row.isConnected && sessionRefFromRow(row);
      if (!quotaAutoContinueEnabled() || current?.host_id !== host_id || current?.session_id !== session_id) {
        close?.();
        return;
      }
      const next = !quotaAutoContinueController.isSelected(session_id);
      quotaAutoContinueController.setSelected(session_id, next, current.title || title);
      update();
      if (next) void quotaAutoContinueController.tick();
      close?.();
    }, true);

    update();
    container.appendChild(button);
    quotaAutoContinueMenuListeners.add(update);
    return () => {
      quotaAutoContinueMenuListeners.delete(update);
    };
  }

  function syncCodexPlusQuotaAutoContinue() {
    quotaAutoContinueController.sync();
    quotaAutoContinueNotifyMenuItems();
    if (!quotaAutoContinueEnabled()) {
      quotaAutoContinueCurrentView = { threadId: "", status: "none", resetAtMs: null, title: "" };
      quotaAutoContinueRenderChip();
      return;
    }
    void refreshQuotaAutoContinueCurrentThread({ force: false });
  }

  // 跨窗口同步：别的窗口改了选中列表或状态时刷新本页菜单打勾与浮标。
  const quotaAutoContinueStorageHandler = (event) => {
    if (event?.key === quotaAutoContinueStorageKey) {
      quotaAutoContinueNotifyMenuItems();
      quotaAutoContinueController.sync();
      quotaAutoContinueRenderChip();
    }
  };
  if (typeof window !== "undefined" && typeof window.addEventListener === "function") {
    if (window.__codexPlusQuotaAutoContinueStorageHandler) {
      window.removeEventListener("storage", window.__codexPlusQuotaAutoContinueStorageHandler);
    }
    window.__codexPlusQuotaAutoContinueStorageHandler = quotaAutoContinueStorageHandler;
    window.addEventListener("storage", quotaAutoContinueStorageHandler);
  }

  window.__codexPlusQuotaAutoContinue = {
    controller: quotaAutoContinueController,
    sync: syncCodexPlusQuotaAutoContinue,
    refreshCurrent: refreshQuotaAutoContinueCurrentThread,
    classifyFailure: classifyQuotaFailureTurn,
    evaluateCodexRateLimits,
  };
