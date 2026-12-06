(() => {
  const MARKET_REPO = "BigPizzaV3/CodexPlusPlusScriptMarket";
  const CURATED_INDEX_URL = `https://raw.githubusercontent.com/${MARKET_REPO}/main/index.json`;
  const COMMUNITY_SUMMARY_URL = `https://raw.githubusercontent.com/${MARKET_REPO}/main/community.json`;
  const GITHUB_SEARCH_URL = "https://api.github.com/search/repositories?q=topic:codexpp-extension+archived:false+fork:false&sort=stars&order=desc&per_page=100";
  const CACHE_KEY = "codexpp-web-plaza-cache-v1";
  const CACHE_TTL_MS = 10 * 60 * 1000;

  const STARTER_PACKS = [
    {
      id: "monitor-pack",
      titleZh: "省钱与用量监控包",
      titleEn: "Usage & Cost Monitor Pack",
      taglineZh: "状态栏看解码速度与缓存命中率、各家 Coding Plan 额度直出、自动给历史图片瘦身。",
      taglineEn: "Live throughput/cache statusline, Coding Plan quotas, and history image slimmer.",
      items: [
        { repo: "YOUIMARK/codexpp-usage-statusline", labelZh: "用量状态栏", labelEn: "Usage Statusline" },
        { repo: "sekiwhat/codexpp-glm-coding-quota", labelZh: "GLM 额度条", labelEn: "GLM Quota" },
        { repo: "Bblueye/codexpp-qwen-usage-dashboard", labelZh: "百炼 Qwen 用量", labelEn: "Qwen Dashboard" },
        { repo: "littlewells/codexpp-session-image-slimmer", labelZh: "历史图片瘦身", labelEn: "Image Slimmer" },
      ],
    },
    {
      id: "visual-pack",
      titleZh: "颜控与桌宠氛围包",
      titleEn: "Visual & Desktop Pet Pack",
      taglineZh: "彩虹渐变进度条、流光运行态标题、动态壁纸和每次请求夹一口米饭的桌宠。",
      taglineEn: "Rainbow progress bar, glowing active titles, live wallpaper, and desktop pet.",
      items: [
        { repo: "BigPizzaV3/codexpp-rainbow-context-bar", labelZh: "彩虹上下文条", labelEn: "Rainbow Context" },
        { repo: "BigPizzaV3/codexpp-rainbow-sidebar-active", labelZh: "运行态彩虹标题", labelEn: "Rainbow Sidebar" },
        { repo: "BigPizzaV3/codexpp-rice-maid-pet", labelZh: "干饭桌宠", labelEn: "Rice Maid Pet" },
        { repo: "luojinghao/codex-live-wallpaper", labelZh: "动态壁纸", labelEn: "Live Wallpaper" },
      ],
    },
    {
      id: "workflow-pack",
      titleZh: "高频提效工作流包",
      titleEn: "Workflow Productivity Pack",
      taglineZh: "框选截图直进草稿、快捷选 MCP/Skill、空回复自动续写、请求完成右下角提醒。",
      taglineEn: "Region screen capture, quick MCP/Skill picker, empty-reply guard, and request toasts.",
      items: [
        { repo: "fgyuuang/codexpp-composer-screen-capture", labelZh: "聊天框选截图", labelEn: "Screen Capture" },
        { repo: "MRLEILOVE/codex-quick-picker", labelZh: "MCP / Skill 速选", labelEn: "Quick Picker" },
        { repo: "Benccol062/codex-empty-reply-guard", labelZh: "空回复自动续写", labelEn: "Empty Reply Guard" },
        { repo: "BigPizzaV3/codexpp-request-toasts", labelZh: "请求完成提示", labelEn: "Request Toasts" },
      ],
    },
  ];

  function isGitHubAssetUrl(url) {
    if (typeof url !== "string" || !url.startsWith("https://")) return false;
    const host = url.slice(8).split(/[/?#]/)[0] || "";
    return host === "github.com" || host === "raw.githubusercontent.com" || host.endsWith(".githubusercontent.com");
  }

  function resolveAssetUrl(value, repo, branch = "main") {
    const trimmed = String(value || "").trim();
    if (!trimmed) return "";
    if (isGitHubAssetUrl(trimmed)) return trimmed;
    if (!trimmed.includes("..") && !trimmed.startsWith("/") && !trimmed.includes(":") && !trimmed.includes("\\")) {
      return `https://raw.githubusercontent.com/${repo}/${branch}/${trimmed}`;
    }
    return "";
  }

  function computeSafetyProfile(manifest = {}) {
    const has = (v) => (Array.isArray(v) ? v.length > 0 : Boolean(v));
    const gateway = manifest.gateway || {};
    const launch = manifest.launch || {};
    const pipeline = manifest.toolPipeline || {};
    const elevated = Boolean(
      manifest.backend?.script
      || manifest.dsh
      || launch.before
      || launch.after
      || (manifest.mcpServers && Object.keys(manifest.mcpServers).length > 0)
      || (manifest.hooks && Object.keys(manifest.hooks).length > 0)
      || has(pipeline.preExecute) || has(pipeline.execute) || has(pipeline.postExecute)
      || has(gateway.request) || has(gateway.response) || has(gateway.error) || has(gateway.replaces)
      || has(manifest.providers),
    );
    if (elevated) {
      return {
        level: "elevated",
        labelZh: "高权限",
        labelEn: "Elevated",
        summaryZh: "含后台进程、钩子、MCP 或模型请求改写能力，请确认信任作者后再安装。",
        summaryEn: "Uses background process, hooks, MCP, or gateway hooks. Install only from trusted authors.",
      };
    }
    const standard = Boolean(
      has(manifest.tools) || has(launch.args) || Boolean(manifest.instructions)
      || has(manifest.skills) || has(manifest.agents) || has(manifest.prompts)
      || has(manifest.replaces) || has(manifest.manager?.replaces) || Boolean(manifest.preload),
    );
    if (standard) {
      return {
        level: "standard",
        labelZh: "工作流增强",
        labelEn: "Workflow",
        summaryZh: "扩展技能、指令、工具或页面早期脚本，不启动常驻后台或改写网关流量。",
        summaryEn: "Adds skills, tools, instructions, or preload scripts without background processes or gateway hooks.",
      };
    }
    const readonly = has(manifest.permissions?.routes) || has(manifest.manager?.data);
    if (readonly) {
      return {
        level: "readonly",
        labelZh: "只读本地",
        labelEn: "Read-Only Local",
        summaryZh: "仅在界面运行并读取 Codex++ 白名单本地只读数据，不改写请求。",
        summaryEn: "Runs in UI and reads whitelisted local read-only routes only.",
      };
    }
    return {
      level: "appearance",
      labelZh: "仅改外观",
      labelEn: "Appearance Only",
      summaryZh: "仅在界面运行脚本或样式，不启动后台、不接管模型请求、不调用本地接口。",
      summaryEn: "Pure UI/CSS enhancement with no backend, hooks, gateway access, or local routes.",
    };
  }

  function isLowQualityEntry(entry) {
    const repoName = String(entry.repo || "").split("/")[1]?.toLowerCase() || "";
    const idLower = String(entry.id || "").toLowerCase();
    const descLower = String(entry.description || "").toLowerCase();
    if (repoName.includes("smoke-test") || idLower.includes("smoke-test") || descLower.includes("实测包，可以删除") || descLower.includes("实测包,可以删除")) {
      return true;
    }
    const shortDigits = (s) => /^[0-9]{1,3}$/.test(String(s || "").trim());
    if ((entry.stars || 0) === 0 && !String(entry.description || "").trim() && (shortDigits(repoName) || shortDigits(entry.name))) {
      return true;
    }
    return false;
  }

  function buildInstallDeepLink(entry) {
    const params = new URLSearchParams();
    if (entry.repo) params.set("repo", entry.repo);
    if (entry.channel === "curated" || entry.channel === "official") {
      params.set("id", entry.id);
      params.set("channel", entry.channel);
    }
    params.set("source", "web-plaza");
    return `codexplusplus://v1/extension/install?${params.toString()}`;
  }

  function buildShareLink(repo) {
    const url = new URL("https://codexpp.cc/extensions.html");
    url.searchParams.set("repo", repo);
    return url.toString();
  }

  function escapeHtml(text) {
    return String(text ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  // 供单元测试在 Node 环境直接验证核心逻辑。
  if (typeof module !== "undefined" && module.exports) {
    module.exports = {
      STARTER_PACKS,
      resolveAssetUrl,
      computeSafetyProfile,
      isLowQualityEntry,
      buildInstallDeepLink,
      buildShareLink,
    };
    return;
  }

  const state = {
    entries: [],
    filter: "all",
    sort: "stars",
    query: "",
    showLowQuality: false,
    sourceLabel: "",
    activeDetailRepo: "",
  };

  const lang = () => (document.documentElement.dataset.language === "en" ? "en" : "zh");
  const pick = (zh, en) => (lang() === "en" ? en : zh);

  function showToast(text) {
    const el = document.querySelector("[data-toast]");
    if (!el) return;
    el.textContent = text;
    el.hidden = false;
    window.clearTimeout(showToast._timer);
    showToast._timer = window.setTimeout(() => { el.hidden = true; }, 2400);
  }

  async function copyText(text, label) {
    try {
      await navigator.clipboard.writeText(text);
      showToast(pick(`已复制${label}`, `Copied ${label}`));
    } catch {
      showToast(pick("复制失败，请手动复制", "Copy failed"));
    }
  }

  async function fetchJson(url, accept = "application/json") {
    const res = await fetch(url, { headers: { Accept: accept } });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    return res.json();
  }

  async function fetchMarketFile(fileName) {
    try {
      return await fetchJson(`https://raw.githubusercontent.com/${MARKET_REPO}/main/${fileName}`);
    } catch {
      return await fetchJson(
        `https://api.github.com/repos/${MARKET_REPO}/contents/${fileName}`,
        "application/vnd.github.raw+json",
      );
    }
  }

  async function loadCatalog() {
    try {
      const cached = JSON.parse(localStorage.getItem(CACHE_KEY) || "null");
      if (cached && Date.now() - cached.fetchedAt < CACHE_TTL_MS && Array.isArray(cached.entries) && cached.entries.length) {
        state.entries = cached.entries;
        state.sourceLabel = cached.sourceLabel || "";
        renderAll();
      }
    } catch {
      // 忽略本地缓存解析异常
    }

    let curatedPackages = [];
    let blockedSet = new Set();
    try {
      const curated = await fetchMarketFile("index.json");
      curatedPackages = Array.isArray(curated.packages) ? curated.packages : [];
      blockedSet = new Set((curated.blocked || []).map((r) => String(r).toLowerCase()));
    } catch {
      // 精选清单暂时不可达时仍展示社区列表
    }

    let communityEntries = [];
    let sourceLabel = "";
    try {
      const summary = await fetchMarketFile("community.json");
      if (Array.isArray(summary.entries) && summary.entries.length > 0) {
        communityEntries = summary.entries;
        sourceLabel = pick("数据源：市场每小时汇总", "Source: Hourly market summary");
      } else {
        throw new Error("empty summary");
      }
    } catch {
      // 尚未启用 community.json 工作流时回退 GitHub Search API
      const search = await fetchJson(GITHUB_SEARCH_URL);
      const repos = (search.items || []).filter((item) => !item.archived && !item.fork);
      const resolved = await Promise.all(repos.map(async (item) => {
        const repo = item.full_name;
        const branch = item.default_branch || "main";
        try {
          const manifest = await fetchJson(`https://raw.githubusercontent.com/${repo}/${branch}/codexpp.json`);
          if (!manifest || !manifest.id || !manifest.version) return null;
          const screenshots = (Array.isArray(manifest.screenshots) ? manifest.screenshots : [])
            .map((s) => resolveAssetUrl(s, repo, branch))
            .filter(Boolean)
            .slice(0, 6);
          const preview = resolveAssetUrl(manifest.preview, repo, branch) || screenshots[0] || "";
          return {
            repo,
            url: item.html_url || `https://github.com/${repo}`,
            owner: item.owner?.login || repo.split("/")[0],
            ownerAvatar: item.owner?.avatar_url || `https://github.com/${repo.split("/")[0]}.png?size=64`,
            id: manifest.id,
            name: manifest.name || manifest.id,
            description: manifest.description || item.description || "",
            version: manifest.version,
            author: manifest.author || item.owner?.login || "",
            icon: resolveAssetUrl(manifest.icon, repo, branch),
            preview,
            screenshots,
            keywords: Array.isArray(manifest.keywords) ? manifest.keywords : [],
            stars: item.stargazers_count || 0,
            pushedAt: item.pushed_at || "",
            channel: "community",
            safetyProfile: computeSafetyProfile(manifest),
          };
        } catch {
          return null;
        }
      }));
      communityEntries = resolved.filter(Boolean);
      sourceLabel = pick("数据源：GitHub 实时发现", "Source: Live GitHub discovery");
    }

    const byRepo = new Map();
    for (const pkg of curatedPackages) {
      if (!pkg?.repo) continue;
      const key = pkg.repo.toLowerCase();
      if (blockedSet.has(key)) continue;
      byRepo.set(key, {
        repo: pkg.repo,
        url: `https://github.com/${pkg.repo}`,
        owner: pkg.repo.split("/")[0],
        ownerAvatar: `https://github.com/${pkg.repo.split("/")[0]}.png?size=64`,
        id: pkg.id,
        name: pkg.name || pkg.id,
        description: pkg.description || "",
        version: pkg.version || "",
        author: pkg.author || pkg.repo.split("/")[0],
        icon: pkg.icon || "",
        preview: pkg.preview || (Array.isArray(pkg.screenshots) ? pkg.screenshots[0] || "" : ""),
        screenshots: Array.isArray(pkg.screenshots) ? pkg.screenshots : [],
        keywords: Array.isArray(pkg.tags) ? pkg.tags : [],
        stars: 0,
        pushedAt: pkg.updated_at || pkg.updatedAt || "",
        channel: pkg.official ? "official" : "curated",
        safetyProfile: pkg.safetyProfile || null,
      });
    }

    for (const entry of communityEntries) {
      if (!entry?.repo) continue;
      const key = entry.repo.toLowerCase();
      if (blockedSet.has(key)) continue;
      if (byRepo.has(key)) {
        const curated = byRepo.get(key);
        curated.stars = Math.max(curated.stars || 0, entry.stars || 0);
        if (!curated.preview && entry.preview) curated.preview = entry.preview;
        if (!curated.screenshots.length && entry.screenshots?.length) curated.screenshots = entry.screenshots;
        if (!curated.safetyProfile && entry.safetyProfile) curated.safetyProfile = entry.safetyProfile;
      } else {
        byRepo.set(key, { ...entry, channel: entry.channel || "community" });
      }
    }

    const entries = Array.from(byRepo.values()).map((entry) => ({
      ...entry,
      lowQuality: typeof entry.lowQuality === "boolean" ? entry.lowQuality : isLowQualityEntry(entry),
    }));

    state.entries = entries;
    state.sourceLabel = sourceLabel;
    try {
      localStorage.setItem(CACHE_KEY, JSON.stringify({ fetchedAt: Date.now(), entries, sourceLabel }));
    } catch {
      // 忽略存储配额限制
    }
    renderAll();

    const targetRepo = new URLSearchParams(window.location.search).get("repo");
    if (targetRepo) {
      const found = state.entries.find((e) => e.repo.toLowerCase() === targetRepo.trim().toLowerCase());
      if (found) openDetailModal(found);
    }
  }

  function renderStarterPacks() {
    const container = document.querySelector("[data-starter-packs]");
    if (!container) return;
    container.innerHTML = STARTER_PACKS.map((pack) => `
      <article class="plaza-pack-card">
        <div class="plaza-pack-head">
          <strong>${escapeHtml(pick(pack.titleZh, pack.titleEn))}</strong>
          <span class="plaza-badge">${pack.items.length} ${pick("个拓展", "exts")}</span>
        </div>
        <p class="plaza-pack-tagline">${escapeHtml(pick(pack.taglineZh, pack.taglineEn))}</p>
        <div class="plaza-pack-chips">
          ${pack.items.map((item) => `
            <a class="plaza-pack-chip" href="${escapeHtml(buildInstallDeepLink({ repo: item.repo, channel: "community" }))}" data-pack-repo="${escapeHtml(item.repo)}" title="${escapeHtml(item.repo)}">
              <span>${escapeHtml(pick(item.labelZh, item.labelEn))}</span>
              <span aria-hidden="true">↓</span>
            </a>
          `).join("")}
        </div>
      </article>
    `).join("");
  }

  function filteredEntries() {
    const query = state.query.trim().toLowerCase();
    let hiddenLowQuality = 0;
    const list = state.entries.filter((entry) => {
      const hay = [entry.name, entry.id, entry.repo, entry.description, entry.author, ...(entry.keywords || [])].join(" ").toLowerCase();
      if (query && !hay.includes(query)) return false;
      if (!query && !state.showLowQuality && entry.lowQuality) {
        hiddenLowQuality += 1;
        return false;
      }
      if (state.filter === "curated") return entry.channel === "curated" || entry.channel === "official";
      if (state.filter === "withPreview") return Boolean(entry.preview);
      if (state.filter === "appearance" || state.filter === "readonly") {
        return entry.safetyProfile?.level === state.filter;
      }
      return true;
    });
    const sorted = list.slice();
    if (state.sort === "updated") sorted.sort((a, b) => String(b.pushedAt || "").localeCompare(String(a.pushedAt || "")));
    else if (state.sort === "name") sorted.sort((a, b) => String(a.name || "").localeCompare(String(b.name || "")));
    else sorted.sort((a, b) => (b.stars || 0) - (a.stars || 0));
    return { list: sorted, hiddenLowQuality };
  }

  function safetyBadgeHtml(profile) {
    if (!profile || !profile.level) return "";
    const label = pick(profile.labelZh || profile.label || "", profile.labelEn || profile.label || "");
    const summary = pick(profile.summaryZh || profile.summary || "", profile.summaryEn || profile.summary || "");
    const tone = profile.level === "appearance" || profile.level === "readonly" ? "ok" : profile.level === "elevated" ? "warn" : "";
    return `<span class="plaza-badge" ${tone ? `data-tone="${tone}"` : ""} title="${escapeHtml(summary)}">${escapeHtml(label)}</span>`;
  }

  function renderCatalog() {
    const grid = document.querySelector("[data-extension-grid]");
    const countEl = document.querySelector("[data-catalog-count]");
    const metaEl = document.querySelector("[data-catalog-meta]");
    const hiddenEl = document.querySelector("[data-hidden-note]");
    if (!grid || !countEl) return;

    const { list, hiddenLowQuality } = filteredEntries();
    countEl.textContent = pick(`共 ${list.length} 个拓展`, `${list.length} extensions`);
    if (metaEl) metaEl.textContent = state.sourceLabel;

    if (!list.length) {
      grid.innerHTML = `<p style="color:rgba(235,240,250,0.6)">${escapeHtml(pick("没有找到匹配的拓展。", "No matching extensions found."))}</p>`;
    } else {
      grid.innerHTML = list.map((entry) => {
        const avatar = entry.icon || entry.ownerAvatar;
        const avatarHtml = avatar
          ? `<img class="plaza-avatar" src="${escapeHtml(avatar)}" alt="" loading="lazy" referrerpolicy="no-referrer">`
          : `<span class="plaza-avatar">${escapeHtml((entry.name || "?").slice(0, 1).toUpperCase())}</span>`;
        const channelBadge = entry.channel === "official"
          ? `<span class="plaza-badge" data-tone="curated">${pick("官方", "Official")}</span>`
          : entry.channel === "curated"
          ? `<span class="plaza-badge" data-tone="curated">${pick("精选", "Curated")}</span>`
          : "";
        return `
          <article class="plaza-card" data-repo="${escapeHtml(entry.repo)}">
            ${entry.preview ? `<div class="plaza-card-cover" data-open-detail="${escapeHtml(entry.repo)}"><img src="${escapeHtml(entry.preview)}" alt="${escapeHtml(entry.name)}" loading="lazy" referrerpolicy="no-referrer"></div>` : ""}
            <div class="plaza-card-body">
              <div class="plaza-card-top">
                ${avatarHtml}
                <div class="plaza-card-heading">
                  <h3 class="plaza-card-title">${escapeHtml(entry.name)}</h3>
                  <div class="plaza-card-repo">${escapeHtml(entry.repo)}</div>
                </div>
              </div>
              <div class="plaza-badges">
                ${channelBadge}
                <span class="plaza-badge">★ ${entry.stars || 0}</span>
                ${safetyBadgeHtml(entry.safetyProfile)}
                ${entry.version ? `<span class="plaza-badge">v${escapeHtml(entry.version)}</span>` : ""}
              </div>
              <p class="plaza-card-desc">${escapeHtml(entry.description || pick("暂无描述", "No description"))}</p>
              <div class="plaza-card-actions">
                <a class="plaza-btn plaza-btn-primary" href="${escapeHtml(buildInstallDeepLink(entry))}">${pick("在 Codex++ 中安装", "Install in Codex++")}</a>
                <button type="button" class="plaza-btn" data-open-detail="${escapeHtml(entry.repo)}">${pick("详情", "Details")}</button>
                <button type="button" class="plaza-btn" data-copy-share="${escapeHtml(entry.repo)}">${pick("分享", "Share")}</button>
              </div>
            </div>
          </article>
        `;
      }).join("");
    }

    if (hiddenEl) {
      if (hiddenLowQuality > 0) {
        hiddenEl.hidden = false;
        hiddenEl.innerHTML = `
          <span>${escapeHtml(pick(`已自动折叠 ${hiddenLowQuality} 个测试或无说明的占位仓库。`, `Hidden ${hiddenLowQuality} test/placeholder repositories.`))}</span>
          <button type="button" class="plaza-btn" data-show-low-quality>${escapeHtml(pick("展开查看", "Show anyway"))}</button>
        `;
      } else {
        hiddenEl.hidden = true;
      }
    }
  }

  function openDetailModal(entry) {
    const backdrop = document.querySelector("[data-detail-modal]");
    const titleEl = document.querySelector("[data-modal-title]");
    const badgesEl = document.querySelector("[data-modal-badges]");
    const bodyEl = document.querySelector("[data-modal-body]");
    const footEl = document.querySelector("[data-modal-foot]");
    if (!backdrop || !titleEl || !bodyEl || !footEl) return;

    state.activeDetailRepo = entry.repo;
    titleEl.textContent = `${entry.name}${entry.version ? ` v${entry.version}` : ""}`;
    if (badgesEl) {
      badgesEl.innerHTML = [
        `<span class="plaza-badge">${escapeHtml(entry.repo)}</span>`,
        `<span class="plaza-badge">★ ${entry.stars || 0}</span>`,
        safetyBadgeHtml(entry.safetyProfile),
      ].join("");
    }
    const summary = entry.safetyProfile
      ? pick(entry.safetyProfile.summaryZh || entry.safetyProfile.summary || "", entry.safetyProfile.summaryEn || entry.safetyProfile.summary || "")
      : "";
    bodyEl.innerHTML = `
      ${entry.preview ? `<img class="plaza-modal-preview" src="${escapeHtml(entry.preview)}" alt="${escapeHtml(entry.name)}" referrerpolicy="no-referrer">` : ""}
      <p style="margin:0">${escapeHtml(entry.description || pick("暂无描述", "No description"))}</p>
      ${summary ? `<p style="margin:0;color:#4b5263;font-size:0.86rem">${escapeHtml(summary)}</p>` : ""}
      <p style="margin:0;color:#677085;font-size:0.84rem">${escapeHtml(pick("提示：点击下方「在 Codex++ 中安装」后，本地应用会先下载校验并列出完整权限，由你手动确认安装。", "Note: Clicking Install opens Codex++ and shows full permissions for your confirmation before installing."))}</p>
    `;
    footEl.innerHTML = `
      <a class="plaza-btn" href="${escapeHtml(entry.url)}" target="_blank" rel="noreferrer">GitHub ↗</a>
      <button type="button" class="plaza-btn" data-copy-share="${escapeHtml(entry.repo)}">${escapeHtml(pick("复制分享链接", "Copy Share Link"))}</button>
      <a class="plaza-btn plaza-btn-primary" style="flex:0 0 auto" href="${escapeHtml(buildInstallDeepLink(entry))}">${escapeHtml(pick("在 Codex++ 中安装", "Install in Codex++"))}</a>
    `;
    backdrop.hidden = false;
  }

  function closeDetailModal() {
    const backdrop = document.querySelector("[data-detail-modal]");
    if (backdrop) backdrop.hidden = true;
    state.activeDetailRepo = "";
  }

  function renderAll() {
    document.title = pick("Codex++ 拓展广场 · 万物皆拓展", "Codex++ Extensions Plaza");
    renderStarterPacks();
    renderCatalog();
  }

  function bindEvents() {
    const searchInput = document.querySelector("[data-search-input]");
    if (searchInput) {
      searchInput.addEventListener("input", (event) => {
        state.query = event.currentTarget.value;
        renderCatalog();
      });
    }
    const sortSelect = document.querySelector("[data-sort-select]");
    if (sortSelect) {
      sortSelect.addEventListener("change", (event) => {
        state.sort = event.currentTarget.value;
        renderCatalog();
      });
    }
    document.addEventListener("click", (event) => {
      const target = event.target instanceof Element ? event.target : null;
      if (!target) return;
      const filterBtn = target.closest("[data-filter]");
      if (filterBtn) {
        state.filter = filterBtn.getAttribute("data-filter") || "all";
        document.querySelectorAll("[data-filter]").forEach((btn) => {
          btn.setAttribute("aria-pressed", btn === filterBtn ? "true" : "false");
        });
        renderCatalog();
        return;
      }
      const detailBtn = target.closest("[data-open-detail]");
      if (detailBtn) {
        const repo = detailBtn.getAttribute("data-open-detail");
        const entry = state.entries.find((item) => item.repo === repo);
        if (entry) openDetailModal(entry);
        return;
      }
      const shareBtn = target.closest("[data-copy-share]");
      if (shareBtn) {
        const repo = shareBtn.getAttribute("data-copy-share") || "";
        void copyText(buildShareLink(repo), pick("拓展广场分享链接", "share link"));
        return;
      }
      if (target.closest("[data-show-low-quality]")) {
        state.showLowQuality = true;
        renderCatalog();
        return;
      }
      if (target.closest("[data-modal-close]") || target.matches("[data-detail-modal]")) {
        closeDetailModal();
        return;
      }
      if (target.closest(".language-switch [data-language]")) {
        window.setTimeout(renderAll, 0);
      }
    });
    document.addEventListener("keydown", (event) => {
      if (event.key === "Escape") closeDetailModal();
    });
  }

  bindEvents();
  renderStarterPacks();
  void loadCatalog().catch((error) => {
    const countEl = document.querySelector("[data-catalog-count]");
    if (countEl) countEl.textContent = pick(`加载失败：${error.message}`, `Failed to load: ${error.message}`);
  });
})();
