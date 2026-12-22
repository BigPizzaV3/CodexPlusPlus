  // 微信写入与桌面目录使用不同的 app-server；只通知同 home/SQLite 的持久线程。
  // 复用设置心跳，重注入沿用已处理版本，不另起计时器或扫描 DOM。
  const weixinDesktopSync = window.__codexPlusWeixinDesktopSync ||= {
    revisions: new Map(), flight: null, services: null, retryAt: 0,
  };
  weixinDesktopSync.retries ||= new Map();

  let codexPlusWeixinMessageRefresh = null;
  const weixinNoteSelector = "[data-codex-plus-weixin-note]";
  const weixinNoteBodyAttr = "data-codex-plus-weixin-note-body";
  const weixinNoteOwnedIdAttr = "data-codex-plus-weixin-note-owned-id";
  const weixinNotePrefix = "[微信专注回传 WEIXIN_ATTACHMENTS ";
  const weixinNoteSuffix = "[/微信专注回传说明]";
  const weixinNoteSummaryText = "微信附件回传说明";
  const weixinNoteStyleId = "codex-plus-weixin-message-notes";
  const weixinNoteCss = `
    ${weixinNoteSelector} { display: block; margin-top: 6px; }
    ${weixinNoteSelector} > summary {
      display: inline-flex; align-items: center; gap: 6px; cursor: pointer; list-style: none; user-select: none;
      font-size: 12px; line-height: 1.4; padding: 2px 6px 2px 4px; margin-left: -4px; border-radius: 6px;
      color: var(--color-text-tertiary, var(--color-token-text-secondary, currentColor));
      transition: color .15s ease, background-color .15s ease;
    }
    ${weixinNoteSelector} > summary::-webkit-details-marker { display: none; }
    ${weixinNoteSelector} > summary::before {
      content: ""; width: 5px; height: 5px; margin: 0 2px 1px 1px; flex-shrink: 0;
      border-right: 1.5px solid currentColor; border-bottom: 1.5px solid currentColor;
      transform: rotate(-45deg); transition: transform .15s ease;
    }
    ${weixinNoteSelector}[open] > summary::before { transform: rotate(45deg); margin-bottom: 3px; }
    ${weixinNoteSelector} > summary:hover {
      color: var(--color-token-text-primary, var(--color-text-foreground, currentColor));
      background: var(--color-token-list-hover-background, color-mix(in srgb, currentColor 8%, transparent));
    }
    ${weixinNoteSelector} > summary:focus-visible {
      outline: 2px solid var(--color-token-focus-border, var(--color-border-focus, currentColor)); outline-offset: 1px;
      color: var(--color-token-text-primary, var(--color-text-foreground, currentColor));
      background: var(--color-token-list-hover-background, color-mix(in srgb, currentColor 8%, transparent));
    }
    ${weixinNoteSelector}:not([open]) + [${weixinNoteBodyAttr}] { display: none; }
  `;
  let weixinNoteIdSeq = 0;
  let weixinNoteStyle = null;
  let weixinNoteActive = false;

  // 专注的往往是电脑端已有会话，不在 weixinDesktopSync 清单里（那里只有微信新建或直连的），
  // 所以按「开着连接、绑过账号或有同步记录」判断用没用微信；停用连接后旧说明仍保持折叠。
  function codexPlusWeixinInUse() {
    if (typeof codexPlusBackendSettingsLoaded === "undefined" || codexPlusBackendSettingsLoaded !== true) return false;
    const settings = codexPlusBackendSettings;
    return settings?.weixinConnectEnabled === true
      || !!settings?.weixinConnectAccountId
      || (Array.isArray(settings?.weixinDesktopSync) && settings.weixinDesktopSync.length > 0);
  }

  function weixinNoteSummaryLabel() {
    return typeof codexPlusT === "function" ? codexPlusT(weixinNoteSummaryText) : weixinNoteSummaryText;
  }

  // 先做便宜的前缀与结尾判断，未命中时不拷贝长文本也不跑正则；命中后返回配对标记。
  function matchWeixinNoteMarker(raw) {
    if (typeof raw !== "string") return null;
    let start = 0;
    while (start < raw.length && raw.charCodeAt(start) <= 32) start += 1;
    if (!raw.startsWith(weixinNotePrefix, start)) return null;
    let end = raw.length;
    while (end > start && raw.charCodeAt(end - 1) <= 32) end -= 1;
    if (end - start < weixinNotePrefix.length + 33 + weixinNoteSuffix.length) return null;
    if (!raw.endsWith(weixinNoteSuffix, end)) return null;
    const text = start === 0 && end === raw.length ? raw : raw.slice(start, end);
    const header = /^\[微信专注回传 (WEIXIN_ATTACHMENTS [a-f0-9]{32})\]\s*仅当上面的用户请求交付图片或文件时，/.exec(text);
    if (!header || !text.includes(`${header[1]} [`)) return null;
    return header[1];
  }

  function clearWeixinNoteBody(paragraph) {
    if (!paragraph) return;
    paragraph.removeAttribute?.(weixinNoteBodyAttr);
    if (paragraph.hasAttribute?.(weixinNoteOwnedIdAttr) || paragraph.getAttribute?.(weixinNoteOwnedIdAttr) != null) {
      paragraph.removeAttribute?.("id");
      paragraph.removeAttribute?.(weixinNoteOwnedIdAttr);
    }
  }

  function ensureWeixinNoteBody(paragraph, marker) {
    if (paragraph.getAttribute?.(weixinNoteBodyAttr) !== marker) {
      paragraph.setAttribute?.(weixinNoteBodyAttr, marker);
    }
    let bodyId = paragraph.getAttribute?.("id") || "";
    if (!bodyId) {
      bodyId = `codex-plus-weixin-note-${++weixinNoteIdSeq}`;
      paragraph.setAttribute?.("id", bodyId);
      paragraph.setAttribute?.(weixinNoteOwnedIdAttr, "");
    }
    return bodyId;
  }

  // Codex 在 document 捕获阶段把按键截进输入框，summary 的回车 / 空格在 window 捕获阶段先接住。
  function onWeixinNoteKeydown(event) {
    if (event.key !== "Enter" && event.key !== " ") return;
    if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey || event.isComposing) return;
    const rawTarget = event.target?.nodeType === 1 ? event.target : (event.target?.parentElement || document.activeElement);
    const summary = rawTarget?.closest
      ? rawTarget.closest(`${weixinNoteSelector} > summary`)
      : (rawTarget?.tagName === "SUMMARY" ? rawTarget : null);
    if (!summary) return;
    const details = summary.parentElement;
    if (!details || (typeof details.matches === "function" ? !details.matches(weixinNoteSelector) : details.getAttribute?.("data-codex-plus-weixin-note") == null)) return;
    event.preventDefault();
    event.stopPropagation();
    const nextOpen = !details.open;
    details.open = nextOpen;
    if (nextOpen && !details.hasAttribute?.("open")) details.setAttribute?.("open", "");
    else if (!nextOpen && details.hasAttribute?.("open")) details.removeAttribute?.("open");
    summary.setAttribute?.("aria-expanded", nextOpen ? "true" : "false");
  }

  function refreshWeixinMessageNoteLabels() {
    if (!weixinNoteActive || typeof document === "undefined") return;
    const label = weixinNoteSummaryLabel();
    for (const details of document.querySelectorAll(weixinNoteSelector)) {
      const summary = details.querySelector?.(":scope > summary") || details.firstElementChild;
      if (summary && summary.textContent !== label) summary.textContent = label;
    }
  }

  function cleanupWeixinMessageNotes() {
    codexPlusWeixinMessageRefresh = null;
    weixinNoteActive = false;
    window.removeEventListener?.("keydown", onWeixinNoteKeydown, true);
    if (typeof document !== "undefined") {
      document.querySelectorAll(weixinNoteSelector).forEach((node) => node.remove());
      document.querySelectorAll(`[${weixinNoteBodyAttr}]`).forEach((node) => clearWeixinNoteBody(node));
    }
    weixinNoteStyle?.remove?.();
    weixinNoteStyle = null;
  }

  function syncWeixinMessageNotesActive(enabled) {
    const wanted = !!enabled && codexPlusWeixinInUse();
    if (wanted) {
      if (!weixinNoteActive) {
        if (typeof ensureCodexPlusScopedStyle === "function") {
          weixinNoteStyle = ensureCodexPlusScopedStyle(weixinNoteStyleId, weixinNoteCss, "weixin-desktop-sync");
        }
        window.removeEventListener?.("keydown", onWeixinNoteKeydown, true);
        window.addEventListener?.("keydown", onWeixinNoteKeydown, true);
        codexPlusWeixinMessageRefresh = refreshWeixinMessageNotes;
        weixinNoteActive = true;
        if (typeof scheduleCodexPlusMessageSlotsRefresh === "function") scheduleCodexPlusMessageSlotsRefresh();
      } else {
        refreshWeixinMessageNoteLabels();
      }
      return;
    }
    if (!weixinNoteActive) {
      codexPlusWeixinMessageRefresh = null;
      return;
    }
    cleanupWeixinMessageNotes();
    if (typeof scheduleCodexPlusMessageSlotsRefresh === "function") scheduleCodexPlusMessageSlotsRefresh();
  }

  // 微信插话不一定带用户消息锚点。只折叠单独成段、带配对标记的回传说明，不改原文。
  function refreshWeixinMessageNotes() {
    const label = weixinNoteSummaryLabel();
    for (const bubble of document.querySelectorAll("[data-user-message-bubble]")) {
      const note = bubble.querySelector(weixinNoteSelector);
      const paragraph = bubble.querySelector("[data-markdown-text-tone] > p:last-child");
      const marker = matchWeixinNoteMarker(paragraph?.textContent);
      const oldBodies = typeof bubble.querySelectorAll === "function"
        ? bubble.querySelectorAll(`[${weixinNoteBodyAttr}]`)
        : [note?.nextElementSibling, bubble.querySelector?.(`[${weixinNoteBodyAttr}]`)].filter(Boolean);
      if (!marker) {
        for (const body of oldBodies) clearWeixinNoteBody(body);
        clearWeixinNoteBody(paragraph);
        note?.remove();
        continue;
      }
      for (const body of oldBodies) {
        if (body !== paragraph) clearWeixinNoteBody(body);
      }
      const bodyId = ensureWeixinNoteBody(paragraph, marker);
      if (note?.nextElementSibling === paragraph && note.getAttribute?.("data-codex-plus-weixin-note") === marker) {
        const summary = note.querySelector?.(":scope > summary") || note.firstElementChild;
        if (summary) {
          if (summary.textContent !== label) summary.textContent = label;
          if (summary.getAttribute?.("aria-controls") !== bodyId) summary.setAttribute?.("aria-controls", bodyId);
          const expanded = note.open ? "true" : "false";
          if (summary.getAttribute?.("aria-expanded") !== expanded) summary.setAttribute?.("aria-expanded", expanded);
        }
        continue;
      }
      note?.remove();
      const details = document.createElement("details");
      details.setAttribute("data-codex-plus-weixin-note", marker);
      markCodexPlusExtensionNode(details, "weixin-desktop-sync");
      const summary = document.createElement("summary");
      summary.textContent = label;
      summary.setAttribute("aria-expanded", "false");
      summary.setAttribute("aria-controls", bodyId);
      details.addEventListener?.("toggle", () => {
        summary.setAttribute("aria-expanded", details.open ? "true" : "false");
      });
      details.appendChild(summary);
      paragraph.before(details);
    }
  }

  async function syncWeixinThreadProject(services, entry) {
    const project = entry.project;
    if (!project) return;
    if (!Array.isArray(project.rootPaths) || !project.rootPaths.length
        || project.rootPaths.some((root) => typeof root !== "string" || !root)
        || typeof project.name !== "string" || !project.name.trim()
        || typeof project.id !== "string") throw Error("微信项目记录无效");
    const normalize = (root) => {
      const path = root.replace(/\\/g, "/").replace(/^\/\/\?\//, "").replace(/\/+$/, "") || "/";
      return /^(?:[a-z]:|\/\/)/i.test(path) ? path.toLowerCase() : path;
    };
    const home = normalize(await services.executionPaths.readCodexHome("local"));
    const readMappings = async () => {
      const mappings = await weixinDesktopSync.readState(weixinDesktopSync.keys.APP_SERVER_PROJECT_ID_BY_LEGACY_PROJECT_ID_BY_HOST);
      const partitions = Object.entries(mappings || {}).filter(([identity]) =>
        identity.startsWith("local:") && normalize(identity.slice(6)) === home);
      if (partitions.length > 1) throw Error("微信项目的实例归属不唯一");
      return partitions[0]?.[1] || {};
    };
    const projects = await services.projects.getLocalProjects();
    const mappings = await readMappings();
    const matches = Object.entries(mappings).filter(([id, serverId]) =>
      serverId === project.id && Object.hasOwn(projects, id));
    // 新版侧栏可以接收未归属的原生会话。项目未登记时也刷新会话目录。
    if (matches.length === 0 && weixinDesktopSync.rspack) return;
    if (matches.length !== 1) throw Error("微信项目的桌面归属暂不可确认");
    const assignments = await weixinDesktopSync.readState(weixinDesktopSync.keys.THREAD_PROJECT_ASSIGNMENTS);
    if (assignments != null && (typeof assignments !== "object" || Array.isArray(assignments)))
      throw Error("原生线程归属暂不可读");
    if (assignments?.[entry.threadId] != null) return;
    // 部分更新保留并发出现的非空归属；只修复注册前被标为无项目的线程。
    await services.threadProjectAssignments.setProjectless({ threadId: entry.threadId, projectless: false });
    await services.threadProjectAssignments.assignIfUnassigned([{
      threadId: entry.threadId, hostId: "local", projectless: false,
      assignment: { projectKind: "local", projectId: matches[0][0] },
    }]);
  }

  async function discoverWeixinDesktopServices() {
    const hasCatalog = (value) => value && typeof value === "object"
      && Object.hasOwn(value, "localThreadCatalog")
      && typeof value.localThreadCatalog?.notifyThread === "function"
      && typeof value.localThreadCatalog?.readEntries === "function"
      && typeof value.projects?.getLocalProjects === "function"
      && typeof value.executionPaths?.readCodexHome === "function"
      && typeof value.threadProjectAssignments?.setProjectless === "function"
      && typeof value.threadProjectAssignments?.assignIfUnassigned === "function";
    const hasKeys = (value) => value && typeof value === "object"
      && typeof value.APP_SERVER_PROJECT_ID_BY_LEGACY_PROJECT_ID_BY_HOST === "string"
      && typeof value.THREAD_PROJECT_ASSIGNMENTS === "string";
    // Rspack（26.1201+）的服务通过已初始化的模块缓存导出。不运行模块工厂，也不依赖哈希或压缩 ID。
    // 先走这条：模块袋里也有旧版那几样形状，落进下面的旧分支会改用已失效的 vscode:// 状态接口。
    const runtime = await codexRspackRuntime();
    if (runtime) {
      const hosts = codexRspackModuleExports(runtime).filter((module) => {
        try {
          return Object.hasOwn(module, "appServices") && Object.hasOwn(module, "setAppServices") && hasCatalog(module.appServices);
        } catch {
          return false;
        }
      });
      if (hosts.length !== 1) throw Error("原生会话目录暂不可用");
      const services = hosts[0].appServices;
      const keys = {
        APP_SERVER_PROJECT_ID_BY_LEGACY_PROJECT_ID_BY_HOST: "app-server-project-id-by-legacy-project-id-by-host",
        THREAD_PROJECT_ASSIGNMENTS: "thread-project-assignments",
      };
      return {
        services, keys, rspack: true,
        readState: async (key) => {
          if (key === keys.THREAD_PROJECT_ASSIGNMENTS) {
            const memberships = await services.threadProjectAssignments.readMemberships();
            if (!Object.hasOwn(memberships, "assignments")) throw Error("原生会话归属暂不可读");
            return memberships.assignments;
          }
          const state = await services.applicationState.read(key);
          if (!Object.hasOwn(state, "value")) throw Error("原生状态暂不可读");
          return state.value;
        },
      };
    }
    const legacy = Object.values(await loadOptionalCodexAppModule("app-shared-") || {});
    const services = legacy.filter(hasCatalog);
    const keys = legacy.filter(hasKeys);
    const clients = legacy.filter((value) => typeof value === "function"
      && Object.hasOwn(value, "prototype") && Object.hasOwn(value, "getInstance")
      && typeof value.getInstance === "function"
      && ["post", "sendRequest", "onFetchResponse", "cancelStream"]
        .every((method) => typeof value.prototype?.[method] === "function"));
    if (services.length === 1 && keys.length === 1 && clients.length === 1) {
      return {
        services: services[0], keys: keys[0], rspack: false,
        readState: async (key) => {
          const response = await clients[0].getInstance().post("vscode://codex/get-global-state", JSON.stringify({ key }));
          if (!response?.body || !Object.hasOwn(response.body, "value")) throw Error("原生状态暂不可读");
          return response.body.value;
        },
      };
    }
    throw Error("原生会话目录暂不可用");
  }

  async function syncWeixinDesktopThreads() {
    const entries = codexPlusBackendSettings.weixinDesktopSync;
    const now = Date.now();
    if (!codexPlusBackendSettingsLoaded || !Array.isArray(entries)
        || entries.length > 128 || weixinDesktopSync.flight || now < weixinDesktopSync.retryAt) return;
    const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
    const currentIds = new Set(entries.map((entry) => entry?.threadId));
    for (const records of [weixinDesktopSync.revisions, weixinDesktopSync.retries]) {
      for (const id of records.keys()) {
        if (!currentIds.has(id)) records.delete(id);
      }
    }
    const pending = entries.filter((entry) => {
      const retry = weixinDesktopSync.retries.get(entry?.threadId);
      return uuid.test(entry?.threadId) && uuid.test(entry?.revision)
        && weixinDesktopSync.revisions.get(entry.threadId) !== entry.revision
        && (retry?.revision !== entry.revision || now >= retry.retryAt);
    }).map((entry) => ({ ...entry }));
    if (!pending.length) return;
    weixinDesktopSync.flight = (async () => {
      try {
        if (!weixinDesktopSync.services) {
          Object.assign(weixinDesktopSync, await discoverWeixinDesktopServices());
        }
        for (const entry of pending) {
          try {
            await syncWeixinThreadProject(weixinDesktopSync.services, entry);
            await weixinDesktopSync.services.localThreadCatalog.notifyThread({ hostId: "local", threadId: entry.threadId }, "update");
            weixinDesktopSync.revisions.set(entry.threadId, entry.revision);
            weixinDesktopSync.retries.delete(entry.threadId);
          } catch {
            weixinDesktopSync.retries.set(entry.threadId, { revision: entry.revision, retryAt: Date.now() + 30000 });
          }
        }
      } catch {
        // 桌面启动或升级期间可能没有 catalog；下一次心跳退避重试，不重载页面。
        weixinDesktopSync.services = null;
        weixinDesktopSync.retryAt = Date.now() + 30000;
      }
    })();
    try { await weixinDesktopSync.flight; }
    finally { weixinDesktopSync.flight = null; }
  }
