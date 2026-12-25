  // 拓展详情页：介绍、拓展设置、功能清单，右侧栏常驻基本信息与资源链接。
  // 头部（图标、名称、开关、卸载）仍在 renderCodexPlusExtensionsDetail 里，这里只管头部下面的部分。

  let codexPlusExtensionsDetailTab = "readme";
  let codexPlusVisibleReadme = null;
  const codexPlusExtensionReadmes = new Map();

  function resetCodexPlusExtensionsDetailTab() {
    codexPlusExtensionsDetailTab = "readme";
  }

  /** 「刷新」时清掉 README 缓存，改过的 README 下次打开重新读。 */
  function clearCodexPlusExtensionReadmes() {
    codexPlusExtensionReadmes.clear();
  }

  function codexPlusExtensionReadmeTarget(local, marketItem) {
    if (local?.package?.readme) {
      return { cacheKey: `${local.key}@${local.package.version}`, key: local.key };
    }
    const repo = marketItem?.repo || local?.package?.repo;
    if (!repo) return null;
    const sha = marketItem?.sha;
    return { cacheKey: `repo:${repo}@${sha || marketItem?.pushedAt || marketItem?.version || ""}`, repo, sha };
  }

  async function loadCodexPlusExtensionReadme(target, { force = false } = {}) {
    const { cacheKey, key, repo, sha } = target;
    if (!force && codexPlusExtensionReadmes.has(cacheKey)) return;
    const loading = { state: "loading" };
    codexPlusExtensionReadmes.set(cacheKey, loading);
    const update = (entry) => document.querySelectorAll("[data-codex-extensions-readme]").forEach((node) => {
      if (node.getAttribute("data-codex-extensions-readme") === cacheKey) node.innerHTML = renderCodexPlusExtensionReadmeBody(entry);
    });
    if (force) update(loading);
    let entry;
    try {
      const result = key
        ? await postJson("/user-scripts/readme", { key })
        : await codexPlusExtensionSourceCall("community", "readme", { repo, sha });
      entry = result?.status === "ok"
        ? { state: "ok", markdown: String(result.markdown || ""), assets: result.assets, baseUrl: result.baseUrl, truncated: !!result.truncated }
        : { state: "failed", message: result?.message || "README 读取失败" };
    } catch (error) {
      entry = { state: "failed", message: String(error?.message || error || "README 读取失败") };
    }
    if (codexPlusExtensionReadmes.get(cacheKey) !== loading) return;
    codexPlusExtensionReadmes.set(cacheKey, entry);
    update(entry);
  }

  function renderCodexPlusExtensionReadmeBody(entry) {
    if (!entry || entry.state === "loading") return '<div class="codex-plus-extensions-readme-hint" role="status">正在读取 README…</div>';
    if (entry.state === "failed") {
      return `<div class="codex-plus-extensions-detail-error">${escapeHtml(entry.message)} <button type="button" class="codex-plus-action-button" data-codex-extensions-readme-retry>重试</button></div>`;
    }
    if (!entry.markdown.trim()) return '<div class="codex-plus-extensions-readme-hint">这个拓展没有提供 README。</div>';
    const truncated = entry.truncated ? '<div class="codex-plus-extensions-readme-hint">README 太长，只显示了前 512 KB。</div>' : "";
    return `<div class="codex-plus-markdown">${renderCodexPlusMarkdown(entry.markdown, { assets: entry.assets, baseUrl: entry.baseUrl })}</div>${truncated}`;
  }

  /** 多语言文本沿用拓展运行时的语言选择。 */
  function codexPlusExtensionText(value) {
    return codexPlusResolveText(value);
  }

  /** 拓展有没有可设置的内容：登记了设置面板、声明了设置页或 config。 */
  function codexPlusExtensionHasSettings(local) {
    if (!local || local.kind !== "package") return false;
    const panel = typeof codexPlusSettingsPanelFor === "function" ? codexPlusSettingsPanelFor(local.key) : null;
    return !!(panel || local.package?.settingsPage || local.package?.configSchema?.length);
  }

  /**
   * 「设置」页签：拓展在运行且登记了设置面板（ctx.registerSettingsPanel）就留挂载点给它画；
   * 否则按清单 config 生成表单（停用的拓展也能改），声明了自己的设置界面的再提示一句启用后能看到。
   */
  function renderCodexPlusExtensionSettingsTab(local) {
    const panel = typeof codexPlusSettingsPanelFor === "function" ? codexPlusSettingsPanelFor(local.key) : null;
    if (panel && local.enabled) {
      return `<div class="codex-plus-extensions-detail-settings-host" data-codex-plus-settings-panel="${escapeHtml(local.key)}" ${codexPlusExtensionConstants.extensionAttribute}="${escapeHtml(local.key)}"></div>`;
    }
    const ownUi = panel || local.package?.settingsPage;
    const hint = ownUi
      ? `<div class="codex-plus-extensions-detail-settings-hint">${local.enabled ? "这个拓展加载后，这里会显示它自己的设置界面。" : "启用这个拓展后，这里会显示它自己的设置界面。"}${local.package?.configSchema?.length ? "下面是按清单生成的通用设置。" : ""}</div>`
      : "";
    return `${hint}${local.package?.configSchema?.length ? renderCodexPlusExtensionConfigForm(local) : ""}`;
  }

  /** 按清单 config 生成的设置表单。改一项就把整份配置存回去（后台按整份覆盖）。 */
  function renderCodexPlusExtensionConfigForm(local) {
    const config = local.package?.config && typeof local.package.config === "object" ? local.package.config : {};
    const rows = (local.package?.configSchema || []).map((field, index) => {
      const id = `codex-plus-ext-config-${index}`;
      const value = config[field.key] !== undefined ? config[field.key] : field.default;
      const attrs = `id="${id}" data-codex-ext-config-field="${escapeHtml(field.key)}" data-codex-ext-config-type="${escapeHtml(field.type)}"`;
      let control;
      if (field.type === "boolean") {
        control = `<button type="button" class="codex-plus-toggle" ${attrs} data-enabled="${String(value === true)}" role="switch" aria-checked="${String(value === true)}"><span></span></button>`;
      } else if (field.type === "select") {
        const optionPairs = (field.options || []).map((option) => [
          JSON.stringify(option?.value ?? null),
          codexPlusExtensionText(option?.label) || String(option?.value ?? ""),
        ]);
        const currentRaw = JSON.stringify(value ?? null);
        const current = optionPairs.find(([raw]) => raw === currentRaw) || optionPairs[0] || [currentRaw, String(value ?? "")];
        const fieldTitle = codexPlusExtensionText(field.title) || field.key;
        const icons = typeof codexPlusMenuIcons === "object" && codexPlusMenuIcons ? codexPlusMenuIcons : { chevron: "" };
        control = `<div class="codex-plus-select-menu codex-plus-ext-config-select"><button type="button" class="codex-plus-menu-trigger" ${attrs} data-codex-ext-config-menu="true" data-value="${escapeHtml(current[0])}" data-options="${escapeHtml(JSON.stringify(optionPairs))}" data-menu-label="${escapeHtml(fieldTitle)}" aria-haspopup="menu" aria-expanded="false" aria-label="${escapeHtml(fieldTitle)}：${escapeHtml(current[1])}"><span class="codex-plus-select-menu-label">${escapeHtml(current[1])}</span>${icons.chevron}</button></div>`;
      } else if (field.type === "number") {
        const min = field.min == null ? "" : ` min="${escapeHtml(field.min)}"`;
        const max = field.max == null ? "" : ` max="${escapeHtml(field.max)}"`;
        control = `<input type="number" step="any" class="codex-plus-ext-config-input codex-plus-ext-config-number" ${attrs}${min}${max} value="${escapeHtml(value ?? "")}" />`;
      } else if (field.type === "text") {
        control = `<textarea class="codex-plus-ext-config-input" rows="4" spellcheck="false" ${attrs}>${escapeHtml(value ?? "")}</textarea>`;
      } else if (field.type === "array" || field.type === "object") {
        control = `<textarea class="codex-plus-ext-config-input codex-plus-ext-config-json" rows="6" spellcheck="false" ${attrs}>${escapeHtml(JSON.stringify(value ?? (field.type === "array" ? [] : {}), null, 2))}</textarea>`;
      } else {
        control = `<input type="${field.secret ? "password" : "text"}" autocomplete="off" spellcheck="false" class="codex-plus-ext-config-input" ${attrs} value="${escapeHtml(value ?? "")}" />`;
      }
      const description = codexPlusExtensionText(field.description);
      const wide = ["text", "array", "object"].includes(field.type);
      return `
        <div class="codex-plus-ext-config-row" data-wide="${String(wide)}">
          <div class="codex-plus-ext-config-label">
            <label for="${id}">${escapeHtml(codexPlusExtensionText(field.title) || field.key)}</label>
            ${description ? `<div class="codex-plus-ext-config-description">${escapeHtml(description)}</div>` : ""}
            ${field.type === "array" || field.type === "object" ? '<div class="codex-plus-ext-config-description">JSON 格式，失焦后保存。</div>' : ""}
          </div>
          <div class="codex-plus-ext-config-control">${control}</div>
        </div>
      `;
    }).join("");
    return `<div class="codex-plus-ext-config" data-codex-ext-config="${escapeHtml(local.key)}">${rows}<div class="codex-plus-ext-config-status" role="status" data-codex-ext-config-status="true"></div></div>`;
  }

  /** 从控件读出新值；读不出（数字不合法、JSON 写错）时抛错给状态行显示。 */
  function codexPlusExtensionConfigValue(control) {
    const type = control.getAttribute("data-codex-ext-config-type");
    if (type === "boolean") return control.getAttribute("data-enabled") !== "true";
    if (type === "select") return JSON.parse(control.dataset?.value ?? control.value);
    if (type === "number") {
      if (control.value.trim() === "" || !Number.isFinite(Number(control.value))) throw new Error("请填一个数字");
      const num = Number(control.value);
      const minAttr = control.getAttribute("min");
      const maxAttr = control.getAttribute("max");
      const min = minAttr !== null && minAttr !== "" ? Number(minAttr) : null;
      const max = maxAttr !== null && maxAttr !== "" ? Number(maxAttr) : null;
      if (min !== null && Number.isFinite(min) && num < min) throw new Error(`不能小于 ${min}`);
      if (max !== null && Number.isFinite(max) && num > max) throw new Error(`不能大于 ${max}`);
      return num;
    }
    if (type === "array" || type === "object") {
      let value;
      try {
        value = JSON.parse(control.value || (type === "array" ? "[]" : "{}"));
      } catch {
        throw new Error("JSON 格式不对");
      }
      if (type === "array" ? !Array.isArray(value) : !value || typeof value !== "object" || Array.isArray(value)) {
        throw new Error(type === "array" ? "要填一个 JSON 数组" : "要填一个 JSON 对象");
      }
      return value;
    }
    return control.value;
  }

  function closeCodexPlusExtConfigMenu(refocus = false) {
    window.removeEventListener("keydown", codexPlusExtConfigMenuKeydown, true);
    window.removeEventListener("pointerdown", codexPlusExtConfigMenuPointerdown, true);
    const menu = document.querySelector(".codex-plus-ext-config-menu-popover");
    if (!menu) return;
    const trigger = menu.previousElementSibling;
    menu.remove();
    trigger?.setAttribute("aria-expanded", "false");
    if (refocus) trigger?.focus({ preventScroll: true });
  }

  function codexPlusExtConfigMenuPointerdown(event) {
    const target = event.target instanceof Element ? event.target : null;
    if (target?.closest(".codex-plus-ext-config-select")) return;
    closeCodexPlusExtConfigMenu();
  }

  function codexPlusExtConfigMenuKeydown(event) {
    const menu = document.querySelector(".codex-plus-ext-config-menu-popover");
    if (!menu) return closeCodexPlusExtConfigMenu();
    const items = Array.from(menu.querySelectorAll(".codex-plus-menu-item:not(:disabled)"));
    if (!items.length) return;
    const index = items.indexOf(document.activeElement);
    let next = null;
    if (event.key === "ArrowDown") next = items[(index + 1) % items.length];
    else if (event.key === "ArrowUp") next = items[(index - 1 + items.length) % items.length];
    else if (event.key === "Home") next = items[0];
    else if (event.key === "End") next = items[items.length - 1];
    else if (event.key === "Enter" || event.key === " ") {
      if (index < 0) return;
      event.preventDefault();
      event.stopPropagation();
      chooseCodexPlusExtConfigMenuItem(items[index]);
      return;
    } else if (event.key === "Escape" || event.key === "Tab") {
      event.preventDefault();
      event.stopPropagation();
      closeCodexPlusExtConfigMenu(event.key === "Escape");
      return;
    } else {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    next?.focus({ preventScroll: true });
  }

  function openCodexPlusExtConfigMenu(trigger) {
    closeCodexPlusExtConfigMenu();
    let options = [];
    try {
      options = JSON.parse(trigger.dataset.options || "[]");
    } catch {}
    const value = trigger.dataset.value ?? "";
    const icons = typeof codexPlusMenuIcons === "object" && codexPlusMenuIcons ? codexPlusMenuIcons : { check: "" };
    trigger.setAttribute("aria-expanded", "true");
    trigger.insertAdjacentHTML("afterend", `<div class="codex-plus-menu-popover codex-plus-select-menu-popover codex-plus-ext-config-menu-popover" data-codex-plus-ext="builtin-ext-config" role="menu" aria-label="${escapeHtml(trigger.dataset.menuLabel || "")}">${options
      .map(([raw, text]) => `<button type="button" class="codex-plus-menu-item" role="menuitemradio" aria-checked="${String(raw === value)}" data-codex-ext-config-menu-value="${escapeHtml(raw)}" title="${escapeHtml(text)}"><span class="codex-plus-menu-item-label">${escapeHtml(text)}</span>${raw === value ? icons.check : ""}</button>`)
      .join("")}</div>`);
    const menu = trigger.nextElementSibling;
    if (typeof codexPlusPositionMenuPopover === "function") codexPlusPositionMenuPopover(trigger, menu);
    window.addEventListener("keydown", codexPlusExtConfigMenuKeydown, true);
    window.addEventListener("pointerdown", codexPlusExtConfigMenuPointerdown, true);
    (menu?.querySelector('[aria-checked="true"]') || menu?.querySelector(".codex-plus-menu-item"))?.focus({ preventScroll: true });
  }

  function chooseCodexPlusExtConfigMenuItem(item) {
    const trigger = item.closest(".codex-plus-ext-config-menu-popover")?.previousElementSibling;
    if (!trigger) return;
    const raw = item.getAttribute("data-codex-ext-config-menu-value") ?? "";
    const text = item.textContent.trim();
    const changed = raw !== (trigger.dataset.value ?? "");
    trigger.dataset.value = raw;
    const label = trigger.querySelector(".codex-plus-select-menu-label");
    if (label) label.textContent = text;
    trigger.setAttribute("aria-label", `${trigger.dataset.menuLabel || ""}：${text}`);
    closeCodexPlusExtConfigMenu(true);
    if (changed) void saveCodexPlusExtensionConfigField(trigger);
  }

  async function saveCodexPlusExtensionConfigField(control) {
    const form = control.closest("[data-codex-ext-config]");
    const key = form?.getAttribute("data-codex-ext-config") || "";
    const local = (codexPlusUserScripts.scripts || []).find((script) => script.key === key);
    const status = form?.querySelector("[data-codex-ext-config-status]");
    if (!local || !status) return;
    const setStatus = (text, kind) => {
      status.textContent = text;
      status.dataset.kind = kind;
    };
    let value;
    try {
      value = codexPlusExtensionConfigValue(control);
    } catch (error) {
      setStatus(error.message, "error");
      return;
    }
    const field = control.getAttribute("data-codex-ext-config-field");
    const isBoolean = control.getAttribute("data-codex-ext-config-type") === "boolean";
    const previousEnabled = isBoolean ? control.getAttribute("data-enabled") : null;
    if (isBoolean) {
      control.setAttribute("data-enabled", String(value));
      control.setAttribute("aria-checked", String(value));
    }
    setStatus("正在保存…", "pending");
    try {
      await saveCodexPlusExtensionConfig(key, { [field]: value }, true);
      setStatus("已保存", "ok");
    } catch (error) {
      if (isBoolean && previousEnabled !== null) {
        control.setAttribute("data-enabled", previousEnabled);
        control.setAttribute("aria-checked", previousEnabled);
      }
      setStatus(String(error?.message || error), "error");
    }
  }

  /** 「功能」页签：拓展清单里声明接管的能力（对应 VS Code 的 Feature Contributions）。 */
  function codexPlusExtensionFeatures(local) {
    const pkg = local?.package;
    if (!pkg) return [];
    const names = (items) => (Array.isArray(items) ? items : []).map((item) => (typeof item === "string" ? item : item?.name || item?.id || "")).filter(Boolean);
    const rows = [];
    const add = (label, value) => {
      if (Array.isArray(value) ? value.length : value) rows.push([label, Array.isArray(value) ? value.join("、") : String(value)]);
    };
    add("页面脚本", pkg.renderer ? `${pkg.renderer} 个文件` : "");
    add("模型工具", names(pkg.tools));
    add("Codex 钩子", names(pkg.hookEvents));
    const pipeline = pkg.toolPipeline || {};
    add("工具调用管线", [
      pipeline.preExecute ? `执行前 ${pipeline.preExecute} 个` : "",
      pipeline.execute ? `接管执行 ${pipeline.execute} 个` : "",
      pipeline.postExecute ? `结果改写 ${pipeline.postExecute} 个` : "",
    ].filter(Boolean));
    add("网关中间件", [
      pkg.gatewayRequest ? `请求 ${pkg.gatewayRequest} 个` : "",
      pkg.gatewayResponse ? `响应流 ${pkg.gatewayResponse} 个` : "",
      pkg.gatewayError ? `失败重试 ${pkg.gatewayError} 个` : "",
    ].filter(Boolean));
    add("关掉的内置网关环节", names(pkg.gatewayReplaces));
    add("模型供应商", (pkg.providers || []).map((provider) => provider?.name || provider?.id).filter(Boolean));
    add("常驻后台", pkg.backend ? [pkg.http ? "后台脚本（处理 HTTP 请求）" : "后台脚本"] : []);
    add("提供的服务", names(pkg.services));
    add("定时任务", (pkg.schedules || []).length ? `${pkg.schedules.length} 个` : "");
    const codex = pkg.codex || {};
    add("Skills", names(codex.skills));
    add("子 Agent", names(codex.agents));
    add("MCP 服务器", names(codex.mcpServers));
    add("提示词", names(codex.prompts));
    add("全局指令", codex.instructions ? "有" : "");
    add("顶替的内置拓展", names(pkg.replaces));
    add("管理器面板", pkg.managerPage ? [pkg.managerPage.title || "面板"] : []);
    add("页面最早期脚本", pkg.preload?.scripts ? `${pkg.preload.scripts} 个` : "");
    add("启动前后", [
      pkg.launch?.before ? "启动前脚本" : "",
      pkg.launch?.after ? "退出后脚本" : "",
      pkg.launch?.args?.length ? `启动参数 ${pkg.launch.args.join(" ")}` : "",
    ].filter(Boolean));
    add("dsh 插件", pkg.dsh ? "有" : "");
    add("设置项", (pkg.configSchema || []).map((field) => codexPlusExtensionText(field.title) || field.key));
    add("可调用的数据路由", names(pkg.routes));
    return rows;
  }

  function renderCodexPlusExtensionFeaturesTab(rows) {
    return `<table class="codex-plus-extensions-features"><tbody>${rows.map(([label, value]) => `<tr><th scope="row">${escapeHtml(label)}</th><td>${escapeHtml(value)}</td></tr>`).join("")}</tbody></table>`;
  }

  function codexPlusExtensionAuthor(local, item) {
    return local?.package?.author || item?.author || (local?.package?.repo || item?.repo)?.split("/")[0]
      || (local?.source === "builtin" || local?.source === "bundled" ? "官方" : "用户");
  }

  function renderCodexPlusExtensionFacts(title, rows) {
    const shown = rows.filter(([, value]) => value);
    return shown.length
      ? `<section><h3>${escapeHtml(title)}</h3><dl>${shown.map(([label, value, modified]) => `<dt>${escapeHtml(label)}</dt><dd>${escapeHtml(value)}${modified ? ' <span class="codex-plus-extension-badge" data-tone="warn">有改动</span>' : ""}</dd>`).join("")}</dl></section>`
      : "";
  }

  // 市场信息异步到达时只更新资料栏，不打断设置表单编辑。
  function refreshCodexPlusExtensionAside() {
    const aside = document.querySelector(".codex-plus-extensions-detail-aside");
    const detail = codexPlusExtensionsSelectionDetail();
    if (aside && detail) aside.innerHTML = renderCodexPlusExtensionAside({ ...detail, sourceLabel: codexPlusScriptSourceLabel(detail.local, detail.marketItem) });
    const action = document.querySelector("[data-codex-detail-reinstall]");
    if (action && detail) action.outerHTML = codexPlusDetailReinstall(detail.local, detail.marketItem);
  }

  function renderCodexPlusExtensionAside({ local, marketItem, sourceLabel, community }) {
    const author = local && codexPlusExtensionAuthor(local, marketItem);
    const publisher = marketItem?.author || marketItem?.repo?.split("/")[0];
    const version = (value) => value ? `v${String(value).replace(/^v/i, "")}` : "暂无";
    const modified = local?.package?.filesModified ?? local?.filesModified;
    const mine = marketItem?.kind === "mine";
    const install = renderCodexPlusExtensionFacts("基本信息", [
      ["状态", local ? userScriptStatusLabel(local.status) : "未安装"],
      ["来源", sourceLabel],
      [mine ? "发布版本" : "市场版本", version(marketItem?.version)],
      ["本地版本", local ? version(local.package?.version || local.version) : "未安装", modified],
      ["作者", author],
      ["标识符", local?.key],
    ]);
    const market = marketItem ? renderCodexPlusExtensionFacts(mine ? "我发布的" : "市场", [
      ["状态", mine ? (marketItem.listed ? "已上架" : "已下架") : ""],
      ["更新时间", String(marketItem.updatedAt || marketItem.updated_at || marketItem.pushedAt || "").slice(0, 10)],
      ["作者", publisher !== author ? publisher : ""],
      ["标识符", marketItem.id || marketItem.repo],
      ["许可", marketItem.license],
      ["星数", marketItem.stars?.toString()],
      ...(marketItem.kind === "package" ? [["锁定提交", String(marketItem.sha || "").slice(0, 7)]] : []),
    ]) : "";
    const list = (title, items) => items?.length
      ? `<section class="codex-plus-extensions-detail-section"><h3>${escapeHtml(title)}</h3><ul>${items.map((item) => `<li>${escapeHtml(item)}</li>`).join("")}</ul></section>`
      : "";
    const safety = community ? `<section>${renderCodexPlusCommunitySafety(community)}</section>` : "";
    const repo = marketItem?.repo || local?.package?.repo;
    const links = [
      [marketItem?.homepage || local?.homepage, "主页"],
      ...(repo ? [[`https://github.com/${repo}`, repo]] : []),
      [local?.source_url || marketItem?.script_url, "源文件"],
    ].filter(([url]) => /^https?:\/\//i.test(String(url || "")));
    const resources = links.length
      ? `<section><h3>资源</h3><ul class="codex-plus-extensions-aside-links">${links.map(([url, label]) => `<li><a href="${escapeHtml(url)}" target="_blank" rel="noreferrer">${escapeHtml(label)}</a></li>`).join("")}</ul></section>`
      : "";
    const tags = marketItem?.tags?.length
      ? `<section><h3>标签</h3><div class="codex-plus-extensions-detail-tags">${marketItem.tags.map((tag) => `<span>${escapeHtml(tag)}</span>`).join("")}</div></section>`
      : "";
    return `${install}${market}${safety}${list("使用要求", marketItem?.requirements)}${list("已知限制", marketItem?.limitations)}${resources}${tags}`;
  }

  /** 头部下面的部分：页签 + 内容 + 右侧栏。 */
  function renderCodexPlusExtensionDetailTabs({ local, marketItem, sourceLabel, community }) {
    const tabs = [{ id: "readme", label: "介绍" }];
    const readme = codexPlusExtensionReadmeTarget(local, marketItem);
    // 市场后台更新不重画详情，读取目标跟随当前显示的版本。
    codexPlusVisibleReadme = readme;
    if (codexPlusExtensionHasSettings(local)) tabs.push({ id: "settings", label: "设置" });
    const features = codexPlusExtensionFeatures(local);
    if (features.length) tabs.push({ id: "features", label: "功能" });
    const active = tabs.some((tab) => tab.id === codexPlusExtensionsDetailTab) ? codexPlusExtensionsDetailTab : "readme";
    const body = (id) => {
      if (id === "settings") return renderCodexPlusExtensionSettingsTab(local);
      if (id === "features") return renderCodexPlusExtensionFeaturesTab(features);
      if (!readme) return renderCodexPlusExtensionReadmeBody({ state: "ok", markdown: "" });
      const entry = codexPlusExtensionReadmes.get(readme.cacheKey);
      if (active === id && !entry) void loadCodexPlusExtensionReadme(readme);
      return `<div data-codex-extensions-readme="${escapeHtml(readme.cacheKey)}">${renderCodexPlusExtensionReadmeBody(entry)}</div>`;
    };
    const aside = renderCodexPlusExtensionAside({ local, marketItem, sourceLabel, community });
    return `
      <div class="codex-plus-extensions-detail-tabs" role="tablist" aria-label="拓展详情">
        ${tabs.map((tab) => `<button type="button" role="tab" id="codex-plus-extensions-tab-${tab.id}" aria-controls="codex-plus-extensions-tabpanel-${tab.id}" aria-selected="${String(tab.id === active)}" data-codex-extensions-tab="${tab.id}">${tab.label}</button>`).join("")}
      </div>
      <div class="codex-plus-extensions-detail-columns">
        <div class="codex-plus-extensions-detail-main">
          ${tabs.map((tab) => `<div class="codex-plus-extensions-detail-tabpanel" role="tabpanel" id="codex-plus-extensions-tabpanel-${tab.id}" aria-labelledby="codex-plus-extensions-tab-${tab.id}" data-codex-extensions-tabpanel="${tab.id}"${tab.id === active ? "" : " hidden"}>${body(tab.id)}</div>`).join("")}
          ${local?.error ? `<div class="codex-plus-extensions-detail-error">${escapeHtml(local.error)}</div>` : ""}
        </div>
        <aside class="codex-plus-extensions-detail-aside">${aside}</aside>
      </div>
    `;
  }

  /** 切页签只改显隐，不重画：设置面板与 README 都留在原地。 */
  function selectCodexPlusExtensionsDetailTab(root, tab) {
    const tabs = Array.from(root?.querySelectorAll?.("[data-codex-extensions-tab]") || []).filter((button) => button.getAttribute("role") === "tab");
    if (!tabs.some((button) => button.getAttribute("data-codex-extensions-tab") === tab)) return false;
    codexPlusExtensionsDetailTab = tab;
    tabs.forEach((button) => button.setAttribute("aria-selected", String(button.getAttribute("data-codex-extensions-tab") === tab)));
    root.querySelectorAll("[data-codex-extensions-tabpanel]").forEach((panel) => {
      panel.hidden = panel.getAttribute("data-codex-extensions-tabpanel") !== tab;
    });
    if (tab === "readme" && codexPlusVisibleReadme) void loadCodexPlusExtensionReadme(codexPlusVisibleReadme);
    return true;
  }

  function codexPlusPreviewKeydown(event) {
    if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey || event.isComposing) return;
    const step = event.key === "ArrowLeft" ? -1 : event.key === "ArrowRight" ? 1 : 0;
    if (!step) return;
    const button = event.target.closest?.("dialog.codex-plus-extension-preview[open]")?.querySelector(`[data-preview-step="${step}"]`);
    if (!button) return;
    event.preventDefault();
    event.stopImmediatePropagation();
    button.click();
  }

  /** 详情里的点击：预览图、页签、头部的「设置」、配置开关、下拉菜单、README 重试与页内锚点。处理了返回 true。 */
  function handleCodexPlusExtensionDetailClick(target, event) {
    const preview = target?.closest?.("[data-codex-extension-preview]");
    if (preview) {
      const image = preview.querySelector("img").cloneNode();
      image.loading = "eager";
      const dialog = document.createElement("dialog");
      dialog.className = "codex-plus-extension-preview";
      dialog.setAttribute("data-codex-plus-ext", "builtin-extension-preview");
      dialog.setAttribute("aria-label", image.alt);
      dialog.innerHTML = `<button type="button" class="codex-plus-discovery-icon-button" aria-label="${codexPlusL("关闭", "Close")}">${codexPlusDiscoveryIcons.close}</button>`;
      dialog.appendChild(image);
      const shots = Array.from(preview.parentElement.querySelectorAll("[data-codex-extension-preview] img"));
      let index = shots.indexOf(preview.querySelector("img"));
      if (shots.length > 1) {
        for (const [step, label] of [[-1, codexPlusL("上一张", "Previous image")], [1, codexPlusL("下一张", "Next image")]]) {
          dialog.insertAdjacentHTML("beforeend", `<button type="button" class="codex-plus-discovery-icon-button" data-preview-step="${step}" aria-label="${label}" title="${label}">${codexPlusDiscoveryIcons.back}</button>`);
        }
        dialog.insertAdjacentHTML("beforeend", `<output aria-live="polite">${index + 1} / ${shots.length}</output>`);
        window.addEventListener("keydown", codexPlusPreviewKeydown, true);
      }
      image.onerror = () => { image.alt = codexPlusL("图片加载失败", "Image failed to load"); };
      dialog.addEventListener("click", (click) => {
        const button = click.target.closest("button");
        if (!button?.dataset.previewStep) {
          if (click.target === dialog || button) dialog.close();
          return;
        }
        index = (index + Number(button.dataset.previewStep) + shots.length) % shots.length;
        const shot = shots[index];
        dialog.querySelector("output").value = `${index + 1} / ${shots.length}`;
        image.alt = shot.alt;
        if (shot.src) {
          image.src = shot.src;
          return;
        }
        // 横向滚动区外的本地缩略图可能尚未进入懒加载范围。
        image.removeAttribute("src");
        image.alt = codexPlusL("正在加载…", "Loading…");
        void loadExtensionPreview(shot.dataset.codexPreviewSrc, (action, payload) => codexPlusExtensionSourceCall("community", action, payload))
          .then((url) => {
            if (dialog.open && shots[index] === shot) {
              image.alt = shot.alt;
              image.src = url;
            }
          }, (error) => {
            if (dialog.open && shots[index] === shot) image.alt = error.message;
          });
      });
      dialog.addEventListener("close", () => {
        window.removeEventListener("keydown", codexPlusPreviewKeydown, true);
        dialog.remove();
      }, { once: true });
      preview.closest("[data-codex-plus-extensions-detail]").appendChild(dialog);
      dialog.showModal();
      return true;
    }
    const menuItem = target?.closest?.(".codex-plus-ext-config-menu-popover .codex-plus-menu-item");
    if (menuItem) {
      chooseCodexPlusExtConfigMenuItem(menuItem);
      return true;
    }
    const menuTrigger = target?.closest?.("[data-codex-ext-config-menu]");
    if (menuTrigger) {
      if (menuTrigger.getAttribute("aria-expanded") === "true") closeCodexPlusExtConfigMenu();
      else openCodexPlusExtConfigMenu(menuTrigger);
      return true;
    }
    const readmeRetry = target?.closest?.("[data-codex-extensions-readme-retry]");
    if (readmeRetry) {
      void loadCodexPlusExtensionReadme(codexPlusVisibleReadme, { force: true });
      return true;
    }
    const tabButton = target?.closest?.("[data-codex-extensions-tab]");
    if (tabButton) {
      const root = tabButton.closest("[data-codex-plus-extensions-detail]");
      selectCodexPlusExtensionsDetailTab(root, tabButton.getAttribute("data-codex-extensions-tab"));
      if (tabButton.getAttribute("role") !== "tab") root?.querySelector(".codex-plus-extensions-detail-tabs")?.scrollIntoView?.({ block: "nearest" });
      return true;
    }
    const toggle = target?.closest?.('[data-codex-ext-config-type="boolean"]');
    if (toggle) {
      void saveCodexPlusExtensionConfigField(toggle);
      return true;
    }
    const anchor = target?.closest?.("[data-codex-plus-md-anchor]");
    if (anchor) {
      // 不能让页内锚点改 Codex 页面的地址，自己滚到 README 里对应的标题。
      event?.preventDefault?.();
      const id = `codex-plus-md-${anchor.getAttribute("data-codex-plus-md-anchor")}`;
      const heading = Array.from(anchor.closest(".codex-plus-markdown")?.querySelectorAll("[id]") || []).find((node) => node.id === id);
      heading?.scrollIntoView?.({ block: "start", behavior: "smooth" });
      return true;
    }
    return false;
  }

  /** 配置表单里输入框 / 下拉 / 文本框的 change（失焦或回车）就保存。 */
  function handleCodexPlusExtensionConfigChange(target) {
    const control = target?.closest?.("[data-codex-ext-config-field]");
    if (!control || control.getAttribute("data-codex-ext-config-type") === "boolean") return false;
    void saveCodexPlusExtensionConfigField(control);
    return true;
  }
