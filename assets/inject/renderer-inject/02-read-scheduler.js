  // 内置只读轮询共用一只定时器。这里只决定何时取数，不传递数据，也不绕过
  // ctx.call 的路由白名单、实例权限、同参合并与每个调用方自己的超时。
  function createCodexPlusReadScheduler() {
    const jobs = new Set();
    let timer = null;
    let activeUntil = 0;
    let statusVersion = 0;
    let lastBoundary = "";
    let lastBoundaryAt = 0;
    let disposed = false;
    let earliest = 0;
    const now = () => Date.now();
    const active = () => now() < activeUntil;
    const dueAt = (job) => Math.max(job.retryAt, document.hidden ? job.hiddenDue : job.due);
    // 最多两个消费者在途。一个慢路由不会拖住全部状态，两个都慢时等待其中一个完成。
    const saturated = () => {
      let running = 0;
      for (const job of jobs) if (job.busy && ++running >= 2) return true;
      return false;
    };
    const arm = () => {
      clearTimeout(timer);
      timer = null;
      if (disposed || saturated()) return;
      let next = Infinity;
      for (const job of jobs) if (!job.busy) next = Math.min(next, dueAt(job));
      if (Number.isFinite(next)) timer = setTimeout(run, Math.max(0, Math.max(earliest, next) - now()));
    };
    const run = () => {
      if (disposed || saturated()) return;
      const at = now();
      let selected;
      for (const job of jobs) {
        if (!job.busy && dueAt(job) <= at && (!selected || dueAt(job) < dueAt(selected))) selected = job;
      }
      if (!selected) return arm();
      const job = selected;
      // 错开同时到期的任务，不让慢桥接占住其余读数的刷新机会。
      earliest = at + 75;
      job.busy = true;
      job.due = Infinity;
      job.hiddenDue = Infinity;
      const done = (delay, failed = false) => {
        if (!jobs.has(job)) return;
        job.busy = false;
        // 失败退避优先于在途时积累的唤醒，反复切窗口也不能冲掉退避。
        job.retryAt = failed ? now() + delay : 0;
        if (Number.isFinite(delay)) job.due = Math.min(job.due, now() + Math.max(100, delay));
        if (job.hiddenMs) job.hiddenDue = now() + job.hiddenMs;
        arm();
      };
      Promise.resolve().then(() => jobs.has(job) ? job.read(active()) : null)
        .then((result) => Number.isFinite(result?.retryMs)
          ? done(Math.max(100, result.retryMs), true)
          : done(result), () => done(30000, true));
      arm();
    };
    const watch = (read, { initialMs = 0, hiddenMs = 0, onTurn = false } = {}) => {
      const job = { read, onTurn, busy: false, retryAt: 0, due: now() + initialMs, hiddenMs, hiddenDue: hiddenMs ? now() + hiddenMs : Infinity };
      if (!disposed) jobs.add(job);
      arm();
      return {
        schedule(delay) {
          if (!jobs.has(job)) return;
          // 在途时收到唤醒信号，当前请求完成后只补一次。
          job.due = Math.min(job.due, now() + Math.max(0, delay));
          if (!job.busy) arm();
        },
        stop() { jobs.delete(job); arm(); },
      };
    };
    const wake = () => {
      const at = now();
      if (!document.hidden) statusVersion++;
      for (const job of jobs) {
        if (!document.hidden) job.due = at;
        else if (job.hiddenMs) job.hiddenDue = at + job.hiddenMs;
      }
      arm();
    };
    const noteTurn = (method) => {
      const wasActive = active();
      const at = now();
      activeUntil = at + 15000;
      const boundary = method === "turn/started" || method === "turn/completed";
      // 键盘提交、点击和同轮通知可能重复；item 流量只续期，不触发逐条刷新。
      if (boundary && lastBoundary === method && at - lastBoundaryAt < 350) return;
      if (boundary) {
        lastBoundary = method;
        lastBoundaryAt = at;
      }
      if (document.hidden) return;
      if (!wasActive) return wake();
      if (!boundary) return;
      statusVersion++;
      // 给请求留一点进入代理的时间。只补查代理状态，仍走可见性、在途与退避控制。
      for (const job of jobs) {
        if (job.onTurn) job.due = Math.min(job.due, at + (method === "turn/started" ? 150 : 0));
      }
      arm();
    };
    const onSubmit = (event) => {
      if (event.type === "keydown" && (event.key !== "Enter" || event.shiftKey || event.isComposing)) return;
      if (!event.target?.closest?.("[data-codex-composer-root], [data-composer-surface-variant]")) return;
      if (event.type === "click" && !event.target.closest("button[type=submit], [data-testid=send-button]")) return;
      noteTurn("turn/started");
    };
    document.addEventListener("visibilitychange", wake);
    window.addEventListener("keydown", onSubmit, true);
    window.addEventListener("click", onSubmit, true);
    return {
      watch, active, noteTurn, statusVersion: () => statusVersion,
      dispose() {
        disposed = true;
        clearTimeout(timer);
        jobs.clear();
        document.removeEventListener("visibilitychange", wake);
        window.removeEventListener("keydown", onSubmit, true);
        window.removeEventListener("click", onSubmit, true);
      },
    };
  }

  window.__codexPlusReadScheduler?.dispose?.();
  window.__codexPlusReadScheduler = window.__CODEX_PLUS_ADAPTIVE_POLLING__ === false
      || typeof document === "undefined" || typeof document.addEventListener !== "function" || typeof window.addEventListener !== "function"
    ? null
    : createCodexPlusReadScheduler();
