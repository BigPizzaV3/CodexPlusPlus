  // 调度状态只由本机任务面板显式创建。任务文件可被外部修改，不从文件读取自动执行开关。
  const verifiedQueueKey = "codex-plus.verified-queue.v1";
  const verifiedQueueLabels = {
    ready: "等待执行", running: "执行中", checking: "验收中", quota: "等待可用额度",
    retry: "等待重试", parked: "挂起，队尾回访", blocked: "需要处理", done: "验收通过",
    sending: "核对发送结果", accepted: "同步验收结果",
  };

  function verifiedQueueRead() {
    const data = JSON.parse(localStorage.getItem(verifiedQueueKey) || "[]");
    if (!Array.isArray(data)) throw new Error("任务队列无法读取");
    return data;
  }

  function verifiedQueueOwns(threadId) {
    try {
      return !!threadId && verifiedQueueRead().some(j => j.thread === threadId && j.state !== "done");
    } catch { return false; }
  }

  function verifiedQueueNext(jobs, now) {
    const active = jobs.find(j => ["sending", "running", "checking", "accepted", "retry"].includes(j.state)
      || (j.state === "quota" && !j.unknownQuota)
      || (j.state === "ready" && j.review));
    if (active) return active;
    const eligible = jobs.filter(j => j.after.every(id => jobs.some(p => p.id === id && p.state === "done")))
      .sort((a, b) => b.priority - a.priority);
    // 无法取得某个模型的读数时，仅让出执行机会，不放行依赖它的任务。
    const next = eligible.find(j => (j.state === "ready" || j.state === "quota") && j.wake <= now);
    if (next) return next;
    return eligible.find(j => j.state === "parked" && j.wake <= now);
  }

  function verifiedQueuePrompt(job) {
    const context = `[T-${job.id}] ${job.title}\n${job.body}\n用户验收要求：${job.criteria || "按任务目标自行制定"}`;
    const instruction = job.review
      ? `现在只做验收。逐项核实目标和测试结果，报告证据。最后单独输出一行 ${job.token}:PASS 或 ${job.token}:FAIL 或 ${job.token}:BLOCKED。缺少证据不得通过。`
      : `请先制定可检查的验收条件，检查已有进度，继续完成任务并测试，列出变更、证据及遗留问题。无需询问是否继续。${job.attempts || job.revisited ? "上次未通过，请分析失败原因，改用不同方法修复，避免重复无效操作。" : ""}`;
    return `${context}\n${instruction}\n只执行任务范围内已获授权的操作，不代替用户审批。需要额外授权时停止，在最后一行输出 ${job.token}:BLOCKED。`
      + (job.checkpoint ? `\n上次交接记录（仅作参考）：\n${job.checkpoint}` : "");
  }

  async function verifiedQueueStep(jobs, io) {
    const now = io.now();
    const job = verifiedQueueNext(jobs, now);
    if (!job || job.wake > now) return;
    const save = (state, reason = "", wake = 0) => {
      Object.assign(job, { state, reason, wake, errors: 0 });
      io.persist(jobs);
      if (["blocked", "parked", "done"].includes(state)) io.notify(`T-${job.id} ${verifiedQueueLabels[state]} ${reason}`);
    };
    const block = reason => save("blocked", reason);
    function waitForQuota(quota) {
      job.unknownQuota = quota.state === "unknown";
      const delay = Math.min(30000, Math.max(1000, (quota.resetAtMs || now + 30000) - now));
      return save("quota", quota.resetAtMs ? new Date(quota.resetAtMs).toLocaleString() : "", now + delay);
    }
    function retry(reason) {
      job.turn = "";
      job.review = false;
      job.attempts++;
      if (job.attempts > job.limit || (job.lastFailure === reason && job.attempts >= 3)) {
        return save(job.revisited ? "blocked" : "parked", reason, now + 60000);
      }
      job.lastFailure = reason;
      save("retry", reason, now + Math.min(300000, 5000 * 2 ** job.attempts));
    }
    if (job.state === "parked") {
      job.revisited = true;
      job.attempts = 0;
      job.lastFailure = "";
      save("ready");
    }
    if (!await io.matches(job)) return block("任务已修改、取消或移除，请核对后重新加入");
    if (job.state === "accepted") {
      await io.complete(job);
      return save("done");
    }
    if (!job.thread) {
      const quota = await io.quota(job.model || "");
      if (quota.state !== "available") return waitForQuota(quota);
      job.thread = await io.create(job);
      if (!job.thread) return block("未取得新会话编号");
      // 首条消息的 [T-N] 由任务面板自动认领；新线程在首轮前还没有可手动关联的记录。
      save("ready");
    }
    const meta = await io.inspect(job.thread);
    if (!meta.exists || !meta.local || meta.shared || meta.archived || meta.ephemeral || !meta.canAcceptDirectInput
        || (job.project && meta.cwd !== job.project)) return block("会话不可用或项目不匹配");
    if (meta.hasPendingRequests) return block("请先在原会话处理待确认请求");
    if (meta.running) {
      if (!job.turn && job.state !== "sending") save("retry", "等待当前轮结束", now + 10000);
      return;
    }
    const last = meta.preparedTurns?.at(-1);
    if (job.state === "sending") return block("发送结果不确定，请核对原会话，避免重复执行");
    if (!job.turn && job.anchor && last?.id !== job.anchor) return block("会话已被其他轮次接管");
    if (job.turn) {
      if (!last || last.id !== job.turn) return block("会话出现其他轮次，请核对");
      if (last.status === "inProgress") return;
      if (last.status === "failed") {
        const error = JSON.stringify(last.error || {});
        if (/contextWindowExceeded|context_length_exceeded|context window exceeded/i.test(error)) {
          if (!meta.cwd || job.handoffs >= job.limit) return block("无法继续接力，请检查上下文");
          job.handoffs++;
          job.project = meta.cwd;
          job.model = meta.model;
          job.checkpoint = (last.reply || job.checkpoint || "").slice(-4000);
          job.thread = job.turn = "";
          job.anchor = "";
          job.review = false;
          return save("ready", "新会话接力");
        }
        const kind = io.classify(last);
        if (kind === "direct" || (kind === "gateway429" && (await io.quota(meta.model)).state === "limited")) {
          job.quotaFailures = (job.quotaFailures || 0) + 1;
          if (job.quotaFailures > 3) return retry("连续恢复后仍无额度");
          job.turn = "";
          job.unknownQuota = false;
          job.failedAt = last.completedAtMs || now;
          return save("quota", "", now + 15000);
        }
        if (/permission|approval|unauthorized|forbidden|authentication/i.test(error)) return block("需要检查授权");
        return retry(error.slice(0, 200));
      }
      if (last.status !== "completed") return block("轮次已停止，等待手动恢复");
      job.quotaFailures = 0;
      const reply = String(last.reply || "").trim();
      const verdict = reply.split(/\r?\n/).at(-1);
      job.checkpoint = reply.slice(-4000);
      if (verdict === `${job.token}:BLOCKED`) return block("请检查会话中的授权或输入请求");
      job.turn = "";
      if (job.review) {
        if (verdict !== `${job.token}:PASS` || reply === verdict) return retry(reply.slice(0, 180) || "缺少验收证据");
        return save("accepted");
      }
      job.review = true;
      return save("ready");
    }
    const quota = await io.quota(meta.model);
    if (quota.state !== "available" || (job.failedAt && !(quota.observedAtMs > job.failedAt))) {
      return waitForQuota(quota);
    }
    const fresh = await io.inspect(job.thread);
    if (!fresh.exists || fresh.running || fresh.hasPendingRequests || fresh.archived || fresh.shared || !fresh.local
        || fresh.ephemeral || !fresh.canAcceptDirectInput || fresh.cwd !== meta.cwd || fresh.model !== meta.model
        || fresh.route !== meta.route || fresh.preparedTurns?.at(-1)?.id !== last?.id || !await io.matches(job)) {
      return block("发送前会话或任务发生变化");
    }
    job.failedAt = 0;
    job.token = io.token();
    // 先落盘再发请求。崩溃或响应丢失时绝不盲重发。
    save("sending");
    const turn = await io.send(job, fresh, verifiedQueuePrompt(job));
    if (!turn) return block("无法确认轮次编号");
    job.turn = turn;
    job.anchor = turn;
    save(job.review ? "checking" : "running");
  }

  function verifiedQueuePanel(task, runs) {
    if (!navigator.locks?.request) return "";
    let job;
    try { job = verifiedQueueRead().find(j => j.id === task.id); }
    catch { return "任务队列无法读取"; }
    if (!job && ["done", "cancelled"].includes(task.status)) return "";
    const button = (action, label, thread = "") => `<button type="button" class="codex-plus-task-plain-button" data-codex-task-action="verifiedQueue" data-operation="${action}" data-target-thread="${escapeHtml(thread)}">${escapeHtml(label)}</button>`;
    const summary = job ? `自动队列 · ${verifiedQueueLabels[job.state]}` : "自动执行与验收";
    const field = (key, label, value = "") => `<label class="codex-plus-task-quick-add">${label}<input data-queue-field="${key}" value="${value}" /></label>`;
    const controls = job
      ? `<div class="codex-plus-task-start-hint">优先级 ${job.priority} · 已重试 ${Math.min(job.limit, job.attempts)}/${job.limit} · 前置 ${job.after.map(id => `T-${id}`).join(", ") || "无"}<br>${escapeHtml(job.reason || job.criteria || "自动制定验收条件")}</div>
        ${["blocked", "parked"].includes(job.state) ? button("resume", "已核对，重新执行") : ""}
        ${button("remove", job.state === "done" ? "清除记录" : "移出队列（不打断当前轮）")}`
      : `${field("criteria", "验收条件（可选）")}${field("priority", "优先级（高者先）", "0")}${field("limit", "每轮最多重试", "3")}${field("after", "前置任务编号，如 1,2")}
        <div class="codex-plus-task-start-hint">加入后自动发送，跨重启继续。AI 验收通过后标记完成。仅选择已授权的项目或会话。</div>
        ${task.project ? button("add", "新会话加入队列") : ""}
        ${runs.map(run => button("add", `继续：${(run.title || run.threadId).slice(0, 32)}`, run.threadId)).join(" ")}
        ${!runs.length && !task.project ? "请先指定项目或关联本机会话" : ""}`;
    return `<details data-verified-job="${task.id}" ${job ? "open" : ""}><summary class="codex-plus-task-select">${summary}</summary>${controls}</details>`;
  }

  function verifiedQueueBadges() {
    if (!document.querySelector("[data-queue-status]")) return;
    let jobs;
    try { jobs = new Map(verifiedQueueRead().map(j => [j.id, j])); }
    catch { return; }
    for (const badge of document.querySelectorAll("[data-queue-status]")) {
      const job = jobs.get(Number(badge.dataset.queueStatus));
      badge.hidden = !job;
      badge.textContent = job ? verifiedQueueLabels[job.state] : "";
    }
  }

  function verifiedQueueRefresh() {
    verifiedQueueBadges();
    const panel = document.querySelector("[data-verified-job]");
    if (!panel || panel.querySelector("input")) return;
    const task = codexPlusTasks().find(t => t.id === Number(panel.dataset.verifiedJob));
    if (task) panel.outerHTML = verifiedQueuePanel(task, codexPlusTaskRunsFor(task.id));
  }

  async function verifiedQueueAction(button) {
    const panel = button.closest("[data-verified-job]");
    const id = Number(panel.dataset.verifiedJob);
    const field = key => panel.querySelector(`[data-queue-field="${key}"]`).value.trim();
    const operation = button.dataset.operation;
    const thread = button.dataset.targetThread;
    try {
      await navigator.locks.request(verifiedQueueKey, async () => {
        const jobs = verifiedQueueRead();
        const job = jobs.find(j => j.id === id);
        if (operation === "remove" && job) {
          if (job.state === "done" && jobs.some(j => j.state !== "done" && j.after.includes(id))) throw new Error("请先移出依赖此任务的未完成任务");
          if (job.state !== "done") {
            for (const dependent of jobs.filter(j => j.after.includes(id) && j.state !== "done")) {
              dependent.state = "blocked";
              dependent.reason = "前置任务已移出，请重新设置依赖";
            }
          }
          jobs.splice(jobs.indexOf(job), 1);
        } else if (operation === "resume" && job && ["blocked", "parked"].includes(job.state)) {
          if (job.after.some(dep => !jobs.some(j => j.id === dep))) throw new Error("请先补齐前置任务");
          Object.assign(job, { state: "ready", wake: 0, attempts: 0, errors: 0, quotaFailures: 0, handoffs: 0, revisited: false, turn: "", anchor: "", review: false, reason: "" });
        } else if (operation === "add" && !job) {
          await codexPlusTaskBoardState.lastWrite;
          const task = codexPlusTasks().find(t => t.id === id);
          if (!task || codexPlusTaskUnsaved(id) || ["done", "cancelled"].includes(task.status)) throw new Error("请先保存并选择未完成任务");
          if (!thread && !task.project) throw new Error("请指定项目");
          if (verifiedQueueOwns(thread)) throw new Error("该会话已在队列中");
          const after = field("after") ? field("after").split(/[,，]/).map(s => Number(s.trim().replace(/^T-/i, ""))) : [];
          if (after.some(dep => !jobs.some(j => j.id === dep))) throw new Error("请先加入所有前置任务");
          const ancestors = new Set(after);
          for (const dep of ancestors) {
            if (dep === id) throw new Error("前置任务不能循环依赖");
            for (const parent of jobs.find(j => j.id === dep)?.after || []) ancestors.add(parent);
          }
          const priority = Number(field("priority"));
          const limit = Number(field("limit"));
          if (!Number.isSafeInteger(priority) || !Number.isInteger(limit) || limit < 0 || limit > 50) throw new Error("优先级须为整数，重试次数须为 0–50");
          jobs.push({ id, thread, priority, limit, after, criteria: field("criteria"), title: task.title, body: task.body,
            createdAt: task.createdAt, project: task.project || "", originalProject: task.project || "",
            state: "ready", wake: 0, attempts: 0, handoffs: 0 });
        } else throw new Error("队列已变化，请重新打开任务");
        localStorage.setItem(verifiedQueueKey, JSON.stringify(jobs));
      });
      renderCodexPlusTaskDetail();
      verifiedQueueBadges();
      void verifiedQueueTick();
    } catch (error) { showToast(error.message); }
  }

  const verifiedQueueIO = {
    now: () => Date.now(),
    token: () => crypto.randomUUID(),
    notify: text => showToast(text),
    persist(jobs) {
      if (!codexPlusInjectionStillCurrent()) throw new Error("页面已更新");
      localStorage.setItem(verifiedQueueKey, JSON.stringify(jobs));
      verifiedQueueRefresh();
    },
    async matches(job) {
      const { tasks } = await codexPlusTaskRequest("taskFiles");
      const t = tasks.find(item => item.id === job.id);
      return t && t.createdAt === job.createdAt && t.title === job.title && t.body === job.body
        && (t.project || "") === job.originalProject && t.status !== "cancelled" && (t.status !== "done" || job.state === "accepted");
    },
    complete: job => codexPlusTaskRequest("update", { id: job.id, patch: { status: "done" } }),
    async create(job) {
      const client = await quotaAutoContinueLocalClient();
      if (!client || !codexPlusInjectionStillCurrent()) throw new Error("会话服务不可用");
      const result = await client.sendRequest("thread/start", { cwd: job.project, ...(job.model ? { model: job.model } : {}) });
      return result?.thread?.id;
    },
    inspect: id => quotaAutoContinueReadThreadMeta(id, true),
    classify: classifyQuotaFailureTurn,
    quota: quotaAutoContinueCheckQuota,
    async send(job, meta, text) {
      const result = await meta.client.sendRequest("turn/start", { threadId: job.thread,
        ...(meta.model ? { model: meta.model } : {}), input: [{ type: "text", text }] });
      return result?.turn?.id || result?.turn?.turnId;
    },
  };

  async function verifiedQueueTick() {
    if (!navigator.locks?.request || !codexPlusInjectionStillCurrent()) return;
    try {
      if (!verifiedQueueNext(verifiedQueueRead(), Date.now())) return;
      await navigator.locks.request(verifiedQueueKey, { ifAvailable: true }, async lock => {
        if (!lock || !codexPlusInjectionStillCurrent()) return;
        const jobs = verifiedQueueRead();
        const job = verifiedQueueNext(jobs, Date.now());
        if (!job || job.wake > Date.now()) return;
        try {
          await verifiedQueueStep(jobs, verifiedQueueIO);
        } catch {
          if (!codexPlusInjectionStillCurrent()) return;
          const saved = verifiedQueueRead();
          const pending = saved.find(j => j.id === job.id);
          if (!pending) return;
          pending.errors = (pending.errors || 0) + 1;
          pending.wake = Date.now() + Math.min(120000, 5000 * 2 ** pending.errors);
          pending.reason = "连接异常，稍后重新核对";
          if (pending.errors > pending.limit || pending.state === "sending") {
            pending.state = "blocked";
            pending.reason = "连接异常，请核对会话后恢复";
            showToast(`T-${job.id} ${pending.reason}`);
          }
          verifiedQueueIO.persist(saved);
        }
      });
    } catch { showToast("自动队列无法读写，请检查本地存储"); }
  }

  if (typeof navigator !== "undefined" && navigator.locks?.request) {
    const refresh = event => {
      if (event.key === verifiedQueueKey && codexPlusInjectionStillCurrent()) verifiedQueueRefresh();
    };
    window.addEventListener?.("storage", refresh);
    const timer = window.setInterval(() => {
      if (!codexPlusInjectionStillCurrent()) {
        window.clearInterval(timer);
        window.removeEventListener?.("storage", refresh);
      }
      else void verifiedQueueTick();
    }, 5000);
  }
