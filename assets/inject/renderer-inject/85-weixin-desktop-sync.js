  // 微信写入与桌面目录使用不同的 app-server；只通知同 home/SQLite 的持久线程。
  // 复用设置心跳，重注入沿用已处理版本，不另起计时器或扫描 DOM。
  const weixinDesktopSync = window.__codexPlusWeixinDesktopSync ||= {
    revisions: new Map(), flight: null, services: null, retryAt: 0,
  };
  weixinDesktopSync.retries ||= new Map();

  let codexPlusWeixinMessageRefresh = null;
  const weixinNoteSelector = "[data-codex-plus-weixin-note]";

  // 微信插话不一定带用户消息锚点。只折叠单独成段、带配对标记的回传说明，不改原文。
  function refreshWeixinMessageNotes() {
    for (const bubble of document.querySelectorAll("[data-user-message-bubble]")) {
      const note = bubble.querySelector(weixinNoteSelector);
      const paragraph = bubble.querySelector("[data-markdown-text-tone] > p:last-child");
      const text = paragraph?.textContent.trim() || "";
      const header = /^\[微信专注回传 (WEIXIN_ATTACHMENTS [a-f0-9]{32})\]\s*仅当上面的用户请求交付图片或文件时，/.exec(text);
      if (!header || !text.includes(`${header[1]} [`) || !text.endsWith("[/微信专注回传说明]")) {
        note?.remove();
        continue;
      }
      if (note?.nextElementSibling === paragraph) continue;
      note?.remove();
      const details = document.createElement("details");
      details.setAttribute("data-codex-plus-weixin-note", "");
      markCodexPlusExtensionNode(details, "weixin-desktop-sync");
      const summary = document.createElement("summary");
      summary.textContent = "微信附件回传说明";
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
