  /**
   * Codex++ 设置页里的「皮肤」分区（内置拓展「梦皮主题」注册，见 96-builtin-extensions.js）。
   *
   * 皮肤只在 Codex App 里有意义，所以界面只放这里；管理器只留「恢复默认皮肤」急救入口。
   * 数据与动作经 bridge 路由 /dream-skin（管理器 dream_skin_bridge.rs），跑的是管理器原来那组命令函数：
   * 主题库、主题市场、DreamSkin 社区、激活（同「应用所选主题」：先存开关再激活）、恢复原始外观。
   *
   * 页面拿不到也不提交本地路径：预览图按 key 由服务端读成 data URL；新建主题、导入主题包、
   * 换素材都是把选中的文件内容传过去，由服务端落到自己的上传目录再交给核心函数校验。
   * 换成不同主题时皮肤样式要重启 Codex 才完整切换（与管理器一致），这时给出「重启 Codex」。
   *
   * 「壁纸透出」（#3233）是本机偏好，存在 Codex++ 设置里、不写进主题包；服务端注入时作为
   * userTransparency 并进主题配置交给上游渲染器，皮肤开着就当场实时重应用。
   */
  const codexPlusSkinState = {
    data: null,
    busy: "",
    status: "",
    tone: "",
    tab: "local",
    previews: {},
    market: null,
    community: null,
    editing: null,
    pendingRestart: false,
    checks: null,
    root: null,
    statusTimer: null,
    // 「壁纸透出」提交中 / 提交中又改了的下一个值（{ value }）：松手才提交，连按方向键只发最后一个。
    transparencyBusy: false,
    transparencyQueued: null,
  };
  /** 「跟随主题」时滑块停的位置：上游渲染器给没写透明度的主题的默认透出。 */
  const codexPlusSkinTransparencyFallback = 30;

  const codexPlusSkinColorFields = [
    ["background", "背景色"], ["panel", "面板色"], ["panelAlt", "次级面板色"], ["accent", "强调色"], ["accentAlt", "次级强调色"],
    ["secondary", "辅助色"], ["highlight", "高亮色"], ["text", "文字色"], ["muted", "弱化文字色"], ["line", "边线色"],
  ];
  const codexPlusSkinTextFields = [
    ["name", "主题名称"], ["brandSubtitle", "品牌副标题"], ["tagline", "主题标语"], ["projectPrefix", "项目前缀"],
    ["projectLabel", "项目按钮文字"], ["statusText", "状态文字"], ["quote", "引用文字"],
  ];
  const codexPlusSkinCompanionLimit = 240000;
  const codexPlusSkinMediaAccept = codexPlusDreamSkinPlatform === "windows"
    ? ".png,.jpg,.jpeg,.webp,.gif,.bmp,.mp4,.webm"
    : ".png,.jpg,.jpeg,.heic,.tif,.tiff,.webp,.mp4,.webm";

  function codexPlusSkinRequest(action, payload = {}) {
    return postJson("/dream-skin", { action, ...payload });
  }

  function codexPlusSkinClearStatusTimer() {
    if (codexPlusSkinState.statusTimer != null) {
      clearTimeout(codexPlusSkinState.statusTimer);
      codexPlusSkinState.statusTimer = null;
    }
  }

  function codexPlusSkinDismissStatus() {
    codexPlusSkinClearStatusTimer();
    codexPlusSkinState.status = "";
    codexPlusSkinState.tone = "";
    codexPlusSkinState.pendingRestart = false;
    codexPlusSkinRender();
  }

  function codexPlusSkinSetStatus(message, tone = "") {
    codexPlusSkinClearStatusTimer();
    const text = String(message || "");
    codexPlusSkinState.status = text;
    codexPlusSkinState.tone = tone;
    // 非重启的成功提示 2.5 秒后自动收起，避免一直留在皮肤页顶部；需重启或警告/错误保留至用户手动关闭。
    if (text && tone === "ok") {
      codexPlusSkinState.statusTimer = setTimeout(() => {
        codexPlusSkinState.statusTimer = null;
        if (codexPlusSkinState.pendingRestart || codexPlusSkinState.status !== text) return;
        codexPlusSkinState.status = "";
        codexPlusSkinState.tone = "";
        codexPlusSkinRender();
      }, 2500);
    }
  }

  function codexPlusSkinTone(result) {
    if (result?.status === "ok") return "ok";
    if (result?.status === "pending_restart" || result?.status === "not_checked") return "warn";
    return "error";
  }

  /** 命令结果里带回的开关与主题库直接并进状态，页面一次刷新完。 */
  function codexPlusSkinMerge(result) {
    if (!result || !Array.isArray(result.themes)) return;
    const state = codexPlusSkinState;
    if (result.moduleInstalled === false) {
      // 不把卸载前的预览、编辑草稿和市场内容留在页面里，迟到的缩略图也不能写回来。
      Object.assign(state, {
        data: result, previews: {}, tab: "local", editing: null, market: null, community: null,
        checks: null, pendingRestart: false, transparencyQueued: null,
      });
      if (typeof detachCodexPlusDreamSkinRuntime === "function") detachCodexPlusDreamSkinRuntime();
      return;
    }
    state.data = { ...(state.data || {}), ...result };
  }

  async function codexPlusSkinLoad() {
    const result = await codexPlusSkinRequest("overview");
    if (result?.status !== "ok" && !Array.isArray(result?.themes)) {
      codexPlusSkinSetStatus(result?.message || "读取皮肤失败", "error");
    } else {
      codexPlusSkinMerge(result);
      if (result.message) codexPlusSkinSetStatus(result.message, "error");
    }
    codexPlusSkinRender();
    void codexPlusSkinLoadPreviews();
  }

  /** 预览图逐个取（有的主题图很大，不并发）；取到就地换进卡片，不重绘整页。 */
  async function codexPlusSkinLoadPreviews() {
    const state = codexPlusSkinState;
    const previews = state.previews;
    for (const theme of state.data?.themes || []) {
      if (!(theme.hasPreview || (theme.builtin && state.data?.sampleInstalled)) || theme.key in previews) continue;
      state.previews[theme.key] = "";
      const result = await codexPlusSkinRequest("preview", { key: theme.key });
      // 卸载、换图或关闭页面后，不允许迟到的旧预览重新展示。
      if (previews !== state.previews || !state.root?.isConnected) return;
      const safeUrl = codexPlusSkinSafePreviewUrl(result?.url);
      state.previews[theme.key] = safeUrl;
      if (!safeUrl) continue;
      state.root?.querySelectorAll(`[data-skin-preview="${CSS.escape(theme.key)}"]`).forEach((node) => {
        node.style.backgroundImage = `url("${safeUrl}")`;
        node.dataset.loaded = "true";
      });
    }
  }

  async function codexPlusSkinRun(busy, action, payload, { reloadPreviews = false } = {}) {
    const state = codexPlusSkinState;
    state.busy = busy;
    codexPlusSkinRender();
    const result = await codexPlusSkinRequest(action, payload);
    state.busy = "";
    codexPlusSkinMerge(result);
    codexPlusSkinSetStatus(result?.message || (result?.status === "ok" ? "" : "操作失败"), codexPlusSkinTone(result));
    if (reloadPreviews) state.previews = {};
    codexPlusSkinRender();
    void codexPlusSkinLoadPreviews();
    return result;
  }

  async function codexPlusSkinActivate(key) {
    const result = await codexPlusSkinRun(`activate:${key}`, "activate", { key });
    if (result?.status === "ok" || result?.status === "pending_restart") {
      codexPlusSkinState.pendingRestart = result.status === "pending_restart" || result.savedForNextLaunch === true;
      if (codexPlusSkinState.pendingRestart) codexPlusSkinClearStatusTimer();
      codexPlusSkinRender();
    }
  }

  async function codexPlusSkinRestore() {
    const result = await codexPlusSkinRun("restore", "restore", {});
    if (result?.status === "pending_restart" || result?.status === "ok") {
      codexPlusSkinState.pendingRestart = result.status === "pending_restart" || result.restartRequired === true;
      if (codexPlusSkinState.pendingRestart) codexPlusSkinClearStatusTimer();
      codexPlusSkinRender();
    }
  }

  /** 设置里的「壁纸透出」：0–100 的整数，其它（含未设）都是跟随主题（null）。 */
  function codexPlusSkinTransparencyValue(value) {
    return typeof value === "number" && Number.isFinite(value) ? Math.max(0, Math.min(100, Math.round(value))) : null;
  }

  function codexPlusSkinTransparencyText(value) {
    return value === null ? "跟随主题" : `${value}%`;
  }

  /** 读取当前壁纸模糊 / 缩放 / 偏移偏好（#3234）。 */
  function codexPlusSkinWallpaperAdjust(data) {
    const raw = (data && typeof data.wallpaperAdjust === "object" && data.wallpaperAdjust) || {};
    const clamp = (val, min, max, fallback) => (typeof val === "number" && Number.isFinite(val)
      ? Math.max(min, Math.min(max, Math.round(val)))
      : fallback);
    return {
      blur: clamp(raw.blur, 0, 24, 0),
      scale: clamp(raw.scale, 100, 200, 100),
      offsetX: clamp(raw.offsetX, 0, 100, 50),
      offsetY: clamp(raw.offsetY, 0, 100, 50),
      customized: (raw.blur != null && Number(raw.blur) > 0)
        || (raw.scale != null && Number(raw.scale) !== 100)
        || raw.offsetX != null
        || raw.offsetY != null,
    };
  }

  /** 按当前壁纸调节参数实时更新预览缩略图样式，拖动滑块时无需重启即可看到变化（#3234）。 */
  function codexPlusSkinPreviewAdjustStyle(adjust) {
    if (!adjust || !adjust.customized) return "";
    const parts = [
      `background-position:${adjust.offsetX}% ${adjust.offsetY}%`,
      adjust.blur > 0 ? `filter:blur(${Math.max(1, Math.round(adjust.blur / 3))}px)` : "",
      adjust.scale > 100 ? `background-size:${adjust.scale}% auto` : "",
    ].filter(Boolean);
    return parts.join(";");
  }

  function codexPlusSkinApplyLivePreviewAdjust(adjust) {
    const root = codexPlusSkinState.root;
    if (!root) return;
    const activeTheme = (codexPlusSkinState.data?.themes || []).find((item) => item.active);
    if (!activeTheme) return;
    const thumb = root.querySelector(`[data-skin-preview="${CSS.escape(activeTheme.key)}"]`);
    if (!(thumb instanceof HTMLElement)) return;
    thumb.style.backgroundPosition = `${adjust.offsetX}% ${adjust.offsetY}%`;
    thumb.style.filter = adjust.blur > 0 ? `blur(${Math.max(1, Math.round(adjust.blur / 3))}px)` : "";
    thumb.style.backgroundSize = adjust.scale > 100 ? `${adjust.scale}% auto` : "";
  }

  async function codexPlusSkinSetWallpaperAdjust(next) {
    const state = codexPlusSkinState;
    state.wallpaperAdjustQueued = next;
    if (state.wallpaperAdjustBusy) return;
    state.wallpaperAdjustBusy = true;
    let result = null;
    while (state.wallpaperAdjustQueued) {
      const payload = state.wallpaperAdjustQueued;
      state.wallpaperAdjustQueued = null;
      result = await codexPlusSkinRequest("wallpaperAdjust", payload);
    }
    state.wallpaperAdjustBusy = false;
    codexPlusSkinMerge(result);
    if (result?.status === "pending_restart") state.pendingRestart = true;
    codexPlusSkinSetStatus(result?.message || (result?.status === "ok" ? "" : "保存壁纸调节失败"), codexPlusSkinTone(result));
    codexPlusSkinRender();
  }

  /** 提交「壁纸透出」（null = 跟随主题）。提交中再改只记下最新值，这一次回来后接着发。 */
  async function codexPlusSkinSetTransparency(value) {
    const state = codexPlusSkinState;
    state.transparencyQueued = { value: codexPlusSkinTransparencyValue(value) };
    if (state.transparencyBusy) return;
    state.transparencyBusy = true;
    let result = null;
    while (state.transparencyQueued) {
      const next = state.transparencyQueued.value;
      state.transparencyQueued = null;
      result = await codexPlusSkinRequest("transparency", { value: next });
    }
    state.transparencyBusy = false;
    codexPlusSkinMerge(result);
    if (result?.status === "pending_restart") state.pendingRestart = true;
    codexPlusSkinSetStatus(result?.message || (result?.status === "ok" ? "" : "保存壁纸透出失败"), codexPlusSkinTone(result));
    codexPlusSkinRender();
  }

  async function codexPlusSkinLoadCatalog(kind) {
    const state = codexPlusSkinState;
    state.busy = `catalog:${kind}`;
    codexPlusSkinRender();
    const result = await codexPlusSkinRequest(kind, {});
    state.busy = "";
    state[kind] = result || { status: "failed", message: "读取失败" };
    if (result?.status !== "ok") codexPlusSkinSetStatus(result?.message || "读取失败", "error");
    codexPlusSkinRender();
  }

  async function codexPlusSkinInstall(kind, id) {
    const state = codexPlusSkinState;
    state.busy = `install:${id}`;
    codexPlusSkinRender();
    const result = await codexPlusSkinRequest(kind === "market" ? "installMarket" : "installCommunity", { id });
    state.busy = "";
    if (result && (Array.isArray(result.themes) || Array.isArray(result.items))) state[kind] = result;
    codexPlusSkinSetStatus(result?.message || "安装失败", codexPlusSkinTone(result));
    await codexPlusSkinLoad();
  }

  /** 读选中的文件成 { name, data(base64) }。 */
  function codexPlusSkinReadFile(file) {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve({ name: file.name, data: String(reader.result || "").replace(/^data:[^,]*,/, "") });
      reader.onerror = () => reject(new Error("读取文件失败"));
      reader.readAsDataURL(file);
    });
  }

  async function codexPlusSkinUpload(kind, file) {
    if (!file) return;
    if (file.size > 50 * 1024 * 1024) {
      codexPlusSkinSetStatus("文件超过 50 MiB。", "error");
      return codexPlusSkinRender();
    }
    const media = await codexPlusSkinReadFile(file).catch(() => null);
    if (!media) {
      codexPlusSkinSetStatus("读取文件失败，请重新选择。", "error");
      return codexPlusSkinRender();
    }
    if (kind === "media") {
      codexPlusSkinState.editing.media = media;
      return codexPlusSkinRender();
    }
    await codexPlusSkinRun(kind, kind, { media }, { reloadPreviews: true });
  }

  function codexPlusSkinChooseCompanion(file) {
    const editing = codexPlusSkinState.editing;
    if (!file || !editing) return;
    if (!["image/png", "image/jpeg", "image/webp", "image/gif"].includes(file.type)) {
      editing.companionError = "仅支持 PNG、JPEG、WebP 或 GIF 图片";
      return codexPlusSkinRender();
    }
    const reader = new FileReader();
    reader.onload = () => {
      const dataUrl = typeof reader.result === "string" ? reader.result : "";
      if (!dataUrl || dataUrl.length > codexPlusSkinCompanionLimit) {
        editing.companionError = "图片过大，请选择 180 KB 以内的图片";
      } else {
        editing.companionError = "";
        codexPlusSkinUpdateCompanion({ dataUrl });
      }
      codexPlusSkinRender();
    };
    reader.onerror = () => {
      editing.companionError = "读取图片失败，请重新选择";
      codexPlusSkinRender();
    };
    reader.readAsDataURL(file);
  }

  /** 与管理器 updateCompanion 一致：缺省宽 96、靠右、偏移 (0, 4)。 */
  function codexPlusSkinUpdateCompanion(patch) {
    const config = codexPlusSkinState.editing.config;
    const companion = config.companion || {};
    config.companion = {
      dataUrl: companion.dataUrl || "",
      enabled: companion.enabled ?? true,
      width: companion.width ?? 96,
      side: companion.side ?? "right",
      offsetX: companion.offsetX ?? 0,
      offsetY: companion.offsetY ?? 4,
      ...patch,
    };
    codexPlusSkinState.editing.dirty = true;
  }

  async function codexPlusSkinEdit(theme) {
    const result = await codexPlusSkinRequest("load", { key: theme.key });
    if (result?.status !== "ok" || !result.config) {
      codexPlusSkinSetStatus(result?.message || "读取主题失败", "error");
      return codexPlusSkinRender();
    }
    const config = JSON.parse(JSON.stringify(result.config));
    // 编辑内置主题保持原名与原配置；真正点保存时由后端就地落成 stored 主题并隐藏内置项（#3888）。
    codexPlusSkinState.editing = { key: theme.key, config, media: null, dirty: false, companionError: "", builtin: result.builtin === true };
    codexPlusSkinRender();
    codexPlusSkinState.root?.querySelector(".codex-plus-skin-editor")?.scrollIntoView({ block: "start", behavior: "smooth" });
  }

  async function codexPlusSkinSave(apply) {
    const editing = codexPlusSkinState.editing;
    if (!editing) return;
    if (!String(editing.config.name || "").trim()) {
      codexPlusSkinSetStatus("请填写主题名称。", "error");
      return codexPlusSkinRender();
    }
    const payload = editing.builtin
      ? { config: editing.config, media: editing.media, replaceBuiltin: true }
      : { config: editing.config, media: editing.media };
    const result = await codexPlusSkinRun("save", "save", payload, { reloadPreviews: true });
    if (result?.status !== "ok") return;
    const key = result.savedKey || (result.savedId ? `stored:${result.savedId}` : `stored:${editing.config.id}`);
    codexPlusSkinState.editing = null;
    codexPlusSkinRender();
    if (apply) await codexPlusSkinActivate(key);
  }

  async function codexPlusSkinRename(theme) {
    const answer = await codexPlusAsk({ title: "重命名主题", input: { default: theme.name, placeholder: "输入新的主题名称" }, options: [{ value: "ok", label: "重命名" }] });
    const name = String(answer?.text || "").trim();
    if (!answer || !name || name === theme.name) return;
    if (codexPlusSkinState.editing?.key === theme.key) codexPlusSkinState.editing = null;
    await codexPlusSkinRun(`rename:${theme.key}`, "rename", { id: theme.id, name }, { reloadPreviews: theme.builtin === true });
  }

  async function codexPlusSkinDelete(theme) {
    const answer = await codexPlusAsk({ title: "删除主题", message: `删除主题「${theme.name}」？此操作无法撤销。`, options: [{ value: "delete", label: "删除" }] });
    if (!answer) return;
    if (codexPlusSkinState.editing?.key === theme.key) codexPlusSkinState.editing = null;
    await codexPlusSkinRun(`delete:${theme.key}`, "delete", { id: theme.id });
  }

  async function codexPlusSkinRestoreBuiltin() {
    await codexPlusSkinRun("restore-builtin", "restoreBuiltin", {}, { reloadPreviews: true });
  }

  async function codexPlusSkinChangeModule() {
    const state = codexPlusSkinState;
    const install = state.data?.moduleInstalled === false;
    const action = install ? "installModule" : "uninstallModule";
    const answer = await codexPlusAsk({
      title: install ? "安装皮肤拓展" : "卸载皮肤拓展",
      message: install
        ? "安装后仍保持 Codex 原始外观。你可以再选择启用皮肤，人物壁纸需单独安装。"
        : "恢复 Codex 原始外观，卸载皮肤拓展及已安装的旧版示例壁纸。个人主题和素材会保留。",
      options: [{ value: action, label: install ? "安装" : "卸载" }],
    });
    if (answer?.value !== action || state.busy || !state.root?.isConnected) return;
    if ((state.data?.moduleInstalled === false) !== install) return;
    await codexPlusSkinRun("module", action, { confirmed: true }, { reloadPreviews: true });
  }

  async function codexPlusSkinChangeSample() {
    const state = codexPlusSkinState;
    const installed = state.data?.sampleInstalled === true;
    const action = installed ? "uninstallSample" : "installSample";
    const answer = await codexPlusAsk({
      title: installed ? "卸载旧版示例壁纸" : "安装旧版示例壁纸",
      message: installed
        ? "移除旧版人物壁纸，保留自定义主题及图片。"
        : "从 GitHub 下载旧版人物壁纸并校验。安装不会自动开启皮肤，已启用的默认主题会使用这张壁纸。",
      options: [{ value: action, label: installed ? "卸载" : "安装" }],
    });
    if (answer?.value !== action || state.busy || !state.root?.isConnected) return;
    const result = await codexPlusSkinRun("sample", action, { confirmed: true }, { reloadPreviews: true });
    if (result?.savedForNextLaunch) {
      state.pendingRestart = true;
      codexPlusSkinRender();
    }
  }

  async function codexPlusSkinCheck() {
    const state = codexPlusSkinState;
    state.busy = "status";
    codexPlusSkinRender();
    const result = await codexPlusSkinRequest("status", {});
    state.busy = "";
    state.checks = result;
    codexPlusSkinRender();
  }

  function codexPlusSkinSafePreviewUrl(raw) {
    const value = String(raw || "").trim();
    if (!value || /[\r\n"'()\\<>]/.test(value)) return "";
    if (/^(?:https?:\/\/|blob:|data:image\/[a-z0-9.+-]+;base64,[a-z0-9+/=]+$)/i.test(value)) return value;
    return "";
  }

  function codexPlusSkinThemeSwatch(theme, label) {
    const url = codexPlusSkinSafePreviewUrl(codexPlusSkinState.previews[theme.key]);
    const initial = escapeHtml(String(label || "?").trim().slice(0, 1) || "?");
    const adjustStyle = theme.active ? codexPlusSkinPreviewAdjustStyle(codexPlusSkinWallpaperAdjust(codexPlusSkinState.data)) : "";
    const style = [url ? `background-image:url(&quot;${escapeHtml(url)}&quot;)` : "", adjustStyle].filter(Boolean).join(";");
    return `<div class="codex-plus-skin-thumb" data-skin-preview="${escapeHtml(theme.key)}" data-loaded="${String(Boolean(url))}"${style ? ` style="${style}"` : ""}><span>${initial}</span></div>`;
  }

  function codexPlusSkinRemoteThumb(url, label) {
    const initial = escapeHtml(String(label || "?").trim().slice(0, 1) || "?");
    // 只认不带引号、括号、空白的 https 地址：它要放进 style 的 url("…") 里。
    const safe = /^https:\/\/[^\s"'()\\]+$/i.test(String(url || "")) ? String(url) : "";
    return `<div class="codex-plus-skin-thumb" data-loaded="${String(Boolean(safe))}"${safe ? ` style="background-image:url(&quot;${escapeHtml(safe)}&quot;)"` : ""}><span>${initial}</span></div>`;
  }

  function codexPlusSkinButton(action, label, attrs = "", busyKey = "") {
    const state = codexPlusSkinState;
    const busy = busyKey && state.busy === busyKey;
    return `<button type="button" class="codex-plus-action-button" data-skin-action="${action}" ${attrs} ${state.busy ? "disabled" : ""}>${escapeHtml(busy ? `${label}中…` : label)}</button>`;
  }

  function codexPlusSkinLocalCards() {
    const state = codexPlusSkinState;
    const data = state.data || {};
    const enabled = data.enabled === true && data.paused !== true;
    const themes = data.themes || [];
    if (!themes.length) return '<div class="codex-plus-skin-empty">主题库是空的。</div>';
    return `<div class="codex-plus-skin-grid">${themes.map((theme) => {
      const using = theme.active && enabled;
      const badges = [
        using ? '<span class="codex-plus-skin-badge" data-tone="active">使用中</span>' : theme.active ? '<span class="codex-plus-skin-badge">当前主题</span>' : "",
        theme.builtin ? '<span class="codex-plus-skin-badge">内置</span>' : "",
        theme.kind === "activeUnsaved" ? '<span class="codex-plus-skin-badge" data-tone="warn">未存进主题库</span>' : "",
        theme.modified ? '<span class="codex-plus-skin-badge" data-tone="warn">已修改</span>' : "",
      ].join("");
      const manageable = theme.kind === "stored" || theme.builtin;
      return `<div class="codex-plus-skin-card" data-active="${String(using)}">
        ${codexPlusSkinThemeSwatch(theme, theme.name)}
        <div class="codex-plus-skin-card-body">
          <div class="codex-plus-skin-card-title" title="${escapeHtml(theme.name)}">${escapeHtml(theme.name)}</div>
          <div class="codex-plus-skin-card-badges">${badges}</div>
          <div class="codex-plus-skin-card-actions">
            ${using && !theme.modified ? "" : codexPlusSkinButton("activate", "应用", `data-key="${escapeHtml(theme.key)}" data-primary="true"`, `activate:${theme.key}`)}
            ${codexPlusSkinButton("edit", "编辑", `data-key="${escapeHtml(theme.key)}"`)}
            ${manageable ? codexPlusSkinButton("rename", "重命名", `data-key="${escapeHtml(theme.key)}"`) : ""}
            ${manageable && !using ? codexPlusSkinButton("delete", "删除", `data-key="${escapeHtml(theme.key)}" data-danger="true"`) : ""}
          </div>
        </div>
      </div>`;
    }).join("")}</div>`;
  }

  function codexPlusSkinCatalogCards(kind) {
    const state = codexPlusSkinState;
    const catalog = state[kind];
    if (!catalog) return `<div class="codex-plus-skin-empty">${state.busy === `catalog:${kind}` ? "正在读取…" : "还没有读取。"}</div>`;
    const items = kind === "market" ? catalog.themes || [] : catalog.items || [];
    const warning = catalog.warning ? `<div class="codex-plus-skin-note">${escapeHtml(catalog.warning)}</div>` : "";
    if (!items.length) return `${warning}<div class="codex-plus-skin-empty">${escapeHtml(catalog.status === "ok" ? "这里还没有主题。" : catalog.message || "读取失败")}</div>`;
    return `${warning}<div class="codex-plus-skin-grid">${items.map((item) => {
      const author = kind === "market" ? item.author : item.authorDisplayName;
      const meta = [author ? `作者 ${author}` : "", item.version ? `v${item.version}` : "", kind === "community" && item.downloadCount ? `${item.downloadCount} 次下载` : ""].filter(Boolean).join(" · ");
      const blocked = kind === "community" && item.applyCompatible === false;
      const action = item.updateAvailable ? "更新" : item.installed ? "" : "安装";
      return `<div class="codex-plus-skin-card">
        ${codexPlusSkinRemoteThumb(item.previewUrl, item.name)}
        <div class="codex-plus-skin-card-body">
          <div class="codex-plus-skin-card-title" title="${escapeHtml(item.name)}">${escapeHtml(item.name)}</div>
          <div class="codex-plus-skin-card-meta">${escapeHtml(meta)}</div>
          ${kind === "market" && item.description ? `<div class="codex-plus-skin-card-meta" title="${escapeHtml(item.description)}">${escapeHtml(item.description)}</div>` : ""}
          <div class="codex-plus-skin-card-actions">
            ${item.installed && !item.updateAvailable ? '<span class="codex-plus-skin-badge" data-tone="active">已安装</span>' : ""}
            ${blocked ? '<span class="codex-plus-skin-badge" data-tone="warn">当前版本不兼容</span>'
              : action ? codexPlusSkinButton("install", action, `data-kind="${kind}" data-id="${escapeHtml(item.id)}" data-primary="true"`, `install:${item.id}`) : ""}
          </div>
        </div>
      </div>`;
    }).join("")}</div>`;
  }

  function codexPlusSkinRow(title, description, control) {
    return `<div class="codex-plus-row"><div><div class="codex-plus-row-title">${escapeHtml(title)}</div>${description ? `<div class="codex-plus-row-description">${description}</div>` : ""}</div>${control || ""}</div>`;
  }

  function codexPlusSkinSegmented(field, value, options, label) {
    return `<div class="codex-plus-provider-segmented" role="radiogroup" aria-label="${escapeHtml(label)}">${options.map(([id, text]) =>
      `<button type="button" role="radio" aria-checked="${String(id === value)}" data-skin-choice="${field}" data-value="${escapeHtml(id)}">${escapeHtml(text)}</button>`).join("")}</div>`;
  }

  /** 「壁纸透出」行：滑块 + 当前值 + 「跟随主题」。当前主题的引擎不认这个偏好时禁用。 */
  function codexPlusSkinTransparencyRow() {
    const data = codexPlusSkinState.data || {};
    const value = codexPlusSkinTransparencyValue(data.userTransparency);
    const follow = value === null;
    const supported = data.transparencySupported !== false;
    const text = codexPlusSkinTransparencyText(value);
    const description = supported
      ? "侧栏、主区和输入框的底色透出多少壁纸（0% 不透，100% 全透）。「跟随主题」用主题配色自带的透明度，没写的透出 30%。只存在本机设置里，不写进主题包。"
      : "当前主题使用的皮肤引擎不支持调节壁纸透出。";
    return codexPlusSkinRow("壁纸透出", escapeHtml(description), `<span class="codex-plus-skin-inline">
        <input type="range" class="codex-plus-skin-range" min="0" max="100" step="1" value="${follow ? codexPlusSkinTransparencyFallback : value}" data-skin-transparency data-follow="${String(follow)}" aria-label="壁纸透出" aria-valuetext="${escapeHtml(text)}" ${supported ? "" : "disabled"}>
        <span class="codex-plus-skin-range-value" data-skin-transparency-value>${escapeHtml(text)}</span>
        ${follow || !supported ? "" : '<button type="button" class="codex-plus-action-button" data-skin-action="transparency-follow">跟随主题</button>'}
      </span>`);
  }

  /** 「壁纸模糊 / 缩放 / 偏移」调节行（#3234）：拖动时当前主题缩略图实时预览，松手即热更新，不写进主题包。 */
  function codexPlusSkinWallpaperAdjustRows() {
    const adjust = codexPlusSkinWallpaperAdjust(codexPlusSkinState.data);
    const sliderRow = (key, title, desc, min, max, value, unit, extraButton = "") => codexPlusSkinRow(
      title,
      escapeHtml(desc),
      `<span class="codex-plus-skin-inline">
        <input type="range" class="codex-plus-skin-range" min="${min}" max="${max}" step="1" value="${value}" data-skin-wallpaper-adjust="${key}" aria-label="${escapeHtml(title)}" aria-valuetext="${value}${unit}">
        <span class="codex-plus-skin-range-value" data-skin-wallpaper-adjust-value="${key}">${value}${unit}</span>
        ${extraButton}
      </span>`,
    );
    const resetBtn = adjust.customized
      ? '<button type="button" class="codex-plus-action-button" data-skin-action="wallpaper-adjust-reset">重置调节</button>'
      : "";
    return sliderRow("blur", "壁纸模糊", "柔和背景壁纸，减少对代码阅读的干扰（0–24px），仅作用于壁纸层不影响文字。", 0, 24, adjust.blur, "px", resetBtn)
      + sliderRow("scale", "壁纸缩放", "放大壁纸显示区域（100%–200%）。", 100, 200, adjust.scale, "%")
      + sliderRow("offsetX", "水平偏移", "调整壁纸在窗口内的水平焦点位置（0% 最左，50% 居中，100% 最右）。", 0, 100, adjust.offsetX, "%")
      + sliderRow("offsetY", "垂直偏移", "调整壁纸在窗口内的垂直焦点位置（0% 顶部，50% 居中，100% 底部）。", 0, 100, adjust.offsetY, "%");
  }

  /** 仅允许合法 CSS 颜色（hex / rgb(a) / hsl(a) / var(--*) / ASCII 颜色关键字），防止内联样式注入。 */
  function safeCssColor(value) {
    const text = typeof value === "string" ? value.trim() : "";
    if (!text || text.length > 128 || /[;"'\\{}<>\r\n]/.test(text) || /url\s*\(/i.test(text)) {
      return "transparent";
    }
    if (/^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$/.test(text)) return text;
    if (/^var\(\s*--[a-zA-Z0-9_-]{1,64}\s*\)$/.test(text)) return text;
    if (/^[a-zA-Z]{1,32}$/.test(text)) return text;
    if (/^(?:rgba?|hsla?)\(\s*(?:\d+(?:\.\d+)?%?(?:deg|rad|grad|turn)?|\.\d+%?)(?:(?:\s*[,/]\s*|\s+)(?:\d+(?:\.\d+)?%?(?:deg|rad|grad|turn)?|\.\d+%?)){2,3}\s*\)$/i.test(text)) {
      return text;
    }
    return "transparent";
  }

  function codexPlusSkinEditor() {
    const editing = codexPlusSkinState.editing;
    if (!editing) return "";
    const config = editing.config;
    const colors = config.colors || {};
    const companion = config.companion || null;
    const windows = codexPlusDreamSkinPlatform === "windows";
    const input = (field, value, attrs = "") => `<input type="text" class="codex-plus-skin-input" data-skin-field="${field}" value="${escapeHtml(value ?? "")}" spellcheck="false" ${attrs}>`;
    const textRows = codexPlusSkinTextFields.map(([field, label]) => codexPlusSkinRow(label, "", input(field, config[field]))).join("");
    const colorRows = windows
      ? codexPlusSkinRow("外观模式", "亮暗模式直接控制 Codex 外观。", codexPlusSkinSegmented("appearance", ["light", "dark"].includes(config.appearance) ? config.appearance : "auto", [["auto", "自动"], ["light", "亮色"], ["dark", "暗色"]], "外观模式"))
        + codexPlusSkinRow("强调色", "留空时自动从主题图片提取。", `<span class="codex-plus-skin-color"><span class="codex-plus-skin-swatch" style="background:${escapeHtml(safeCssColor(config.palette?.accent))}"></span>${input("palette.accent", config.palette?.accent || "", 'placeholder="跟随图片配色"')}</span>`)
      : codexPlusSkinColorFields.map(([key, label]) => codexPlusSkinRow(label, "",
        `<span class="codex-plus-skin-color"><span class="codex-plus-skin-swatch" style="background:${escapeHtml(safeCssColor(colors[key]))}"></span>${input(`colors.${key}`, colors[key] || "", 'placeholder="#RRGGBB"')}</span>`)).join("");
    const mediaName = editing.media ? editing.media.name : "沿用主题现在的图片或视频";
    const companionRows = [
      codexPlusSkinRow("输入框旁照片", editing.companionError ? `<span class="codex-plus-skin-error">${escapeHtml(editing.companionError)}</span>` : "显示在 Codex 输入框的左侧或右侧；180 KB 以内的 PNG、JPEG、WebP 或 GIF。",
        `<span class="codex-plus-skin-inline">${companion?.dataUrl ? `<img class="codex-plus-skin-companion" alt="" src="${escapeHtml(companion.dataUrl)}">` : ""}
          <label class="codex-plus-action-button codex-plus-skin-file">${companion?.dataUrl ? "更换照片" : "选择照片"}<input type="file" accept="image/png,image/jpeg,image/webp,image/gif" data-skin-file="companion" hidden></label>
          ${companion?.dataUrl ? '<button type="button" class="codex-plus-action-button" data-skin-action="companion-clear">清除</button>' : ""}</span>`),
      companion?.dataUrl ? codexPlusSkinRow("显示照片", "", `<button type="button" class="codex-plus-toggle" role="switch" aria-label="显示照片" aria-checked="${String(companion.enabled !== false)}" data-enabled="${String(companion.enabled !== false)}" data-skin-action="companion-toggle"><span></span></button>`) : "",
      companion?.dataUrl ? codexPlusSkinRow("显示位置", "", codexPlusSkinSegmented("companion.side", companion.side || "right", [["auto", "自动"], ["left", "左侧"], ["right", "右侧"]], "显示位置")) : "",
      companion?.dataUrl ? codexPlusSkinRow("照片宽度 / 水平偏移 / 垂直偏移", "单位像素。", `<span class="codex-plus-skin-inline">${["width", "offsetX", "offsetY"].map((key) =>
        `<input type="text" inputmode="numeric" class="codex-plus-skin-input codex-plus-skin-number" data-skin-field="companion.${key}" value="${escapeHtml(String(companion[key] ?? (key === "width" ? 96 : key === "offsetY" ? 4 : 0)))}" aria-label="${key === "width" ? "照片宽度" : key === "offsetX" ? "水平偏移" : "垂直偏移"}">`).join("")}</span>`) : "",
    ].join("");
    return `<section class="codex-plus-skin-editor">
      <div class="codex-plus-skin-section-head"><span>编辑主题：${escapeHtml(config.name || config.id)}</span>${editing.dirty ? '<span class="codex-plus-skin-badge" data-tone="warn">有未保存修改</span>' : ""}</div>
      <div class="codex-plus-settings-card">
        ${codexPlusSkinRow("图片或视频", escapeHtml(mediaName), `<label class="codex-plus-action-button codex-plus-skin-file">选择文件<input type="file" accept="${codexPlusSkinMediaAccept}" data-skin-file="media" hidden></label>`)}
        ${textRows}
      </div>
      <div class="codex-plus-skin-section-head"><span>${windows ? "外观" : "主题配色"}</span></div>
      <div class="codex-plus-settings-card">${colorRows}</div>
      <div class="codex-plus-skin-section-head"><span>输入框旁照片</span></div>
      <div class="codex-plus-settings-card">${companionRows}</div>
      <div class="codex-plus-skin-editor-actions">
        ${codexPlusSkinButton("save", "保存", 'data-primary="true"', "save")}
        ${codexPlusSkinButton("save-apply", "保存并应用")}
        <button type="button" class="codex-plus-action-button" data-skin-action="edit-cancel">取消</button>
      </div>
    </section>`;
  }

  function codexPlusSkinRender() {
    const state = codexPlusSkinState;
    const root = state.root;
    if (!root?.isConnected) return;
    const data = state.data;
    if (!data) {
      root.innerHTML = `<div class="codex-plus-settings-card">${codexPlusSkinRow(state.status || "正在读取皮肤…", "", state.status ? '<button type="button" class="codex-plus-action-button" data-skin-action="reload">重试</button>' : "")}</div>`;
      return;
    }
    const enabled = data.enabled === true && data.paused !== true;
    const activeTheme = (data.themes || []).find((theme) => theme.active);
    const stateText = data.enhancementsEnabled === false
      ? "Codex 增强总开关已关闭，皮肤不会生效；先在上面的「增强」里打开。"
      : enabled ? `正在使用「${escapeHtml(activeTheme?.name || data.activeName || "未命名主题")}」。` : "皮肤已关闭，Codex 显示原始外观。";
    const banner = state.status || state.pendingRestart
      ? `<div class="codex-plus-skin-banner" data-tone="${escapeHtml(state.pendingRestart && !state.status ? "warn" : state.tone || "info")}" role="${state.tone === "error" ? "alert" : "status"}">
          <span>${escapeHtml(state.status || "皮肤设置已保存，重启 Codex 后完整生效。")}</span>
          <span class="codex-plus-skin-banner-actions">
            ${state.pendingRestart ? codexPlusSkinButton("restart", "重启 Codex", "", "restart") : ""}
            <button type="button" class="codex-plus-skin-banner-close" data-skin-action="dismiss-status" aria-label="关闭提示" title="关闭提示">×</button>
          </span>
        </div>`
      : "";
    if (data.moduleInstalled === false) {
      root.innerHTML = `<div class="codex-plus-skin">
        ${banner}
        <div class="codex-plus-settings-card">
          ${codexPlusSkinRow("皮肤拓展", "按需安装，可自定义壁纸和窗口外观。安装后需手动启用。", codexPlusSkinButton("module", "安装", "", "module"))}
        </div>
      </div>`;
      return;
    }
    const checks = state.checks
      ? (state.checks.checks || []).map((check) => `<div class="codex-plus-skin-check" data-level="${escapeHtml(check.level)}"><strong>${escapeHtml(check.label)}</strong>${escapeHtml(check.message)}</div>`).join("") || escapeHtml(state.checks.message || "")
      : "确认 Codex 里的皮肤有没有装上、素材有没有加载。";
    const counts = { local: (data.themes || []).length, community: state.community?.items?.length, market: state.market?.themes?.length };
    const tabs = `<div class="codex-plus-skin-toolbar">
      <div class="codex-plus-provider-segmented" role="tablist" aria-label="主题来源">${[["local", "我的主题"], ["community", "DreamSkin 社区"], ["market", "主题市场"]].map(([id, text]) =>
        `<button type="button" role="tab" aria-checked="${String(state.tab === id)}" aria-selected="${String(state.tab === id)}" data-skin-tab="${id}">${text}${counts[id] != null ? ` · ${counts[id]}` : ""}</button>`).join("")}</div>
      <div class="codex-plus-skin-toolbar-actions">${state.tab === "local"
        ? `${data.builtinHidden === true ? codexPlusSkinButton("restore-builtin", "恢复内置主题", "", "restore-builtin") : ""}
           <label class="codex-plus-action-button codex-plus-skin-file">从图片或视频新建<input type="file" accept="${codexPlusSkinMediaAccept}" data-skin-file="create" hidden></label>
           <label class="codex-plus-action-button codex-plus-skin-file">导入主题包<input type="file" accept=".zip" data-skin-file="import" hidden></label>`
        : codexPlusSkinButton("catalog-refresh", "刷新", `data-kind="${state.tab}"`, `catalog:${state.tab}`)}</div>
    </div>`;
    const body = state.tab === "local" ? codexPlusSkinLocalCards() : codexPlusSkinCatalogCards(state.tab);
    const scroll = root.closest(".codex-plus-modal-body")?.scrollTop;
    root.innerHTML = `<div class="codex-plus-skin">
      ${banner}
      <div class="codex-plus-settings-card">
        ${codexPlusSkinRow("启用皮肤", stateText, `<button type="button" class="codex-plus-toggle" role="switch" aria-label="启用皮肤" aria-checked="${String(enabled)}" data-enabled="${String(enabled)}" data-pending="${String(Boolean(state.busy))}" data-skin-action="toggle" ${state.busy ? "disabled" : ""}><span></span></button>`)}
        ${codexPlusSkinTransparencyRow()}
        ${codexPlusSkinWallpaperAdjustRows()}
        ${codexPlusSkinRow("旧版示例壁纸", data.sampleInstalled ? "已安装人物壁纸，可单独卸载。" : "未安装。也可以使用自己的图片或视频。", codexPlusSkinButton("sample", data.sampleInstalled ? "卸载" : "安装", "", "sample"))}
        ${codexPlusSkinRow("恢复 Codex 原始外观", "关掉皮肤并清掉当前窗口里的皮肤，主题库不受影响。", codexPlusSkinButton("restore", "恢复", "", "restore"))}
        ${codexPlusSkinRow("检查运行状态", checks, codexPlusSkinButton("check", "检查", "", "status"))}
        ${codexPlusSkinRow("皮肤拓展", "卸载后保留个人主题和素材。", codexPlusSkinButton("module", "卸载", "", "module"))}
      </div>
      ${tabs}
      ${body}
      ${codexPlusSkinEditor()}
    </div>`;
    if (scroll != null) root.closest(".codex-plus-modal-body").scrollTop = scroll;
  }

  /** 编辑区的输入：就地写回草稿不重绘（重绘会丢焦点），色块跟着变。 */
  function codexPlusSkinHandleInput(event) {
    const target = event.target;
    // 拖动「壁纸透出」只改旁边的数字，不重绘（重绘会打断拖动）；松手的 change 才提交。
    if (target?.dataset && "skinTransparency" in target.dataset) {
      const text = codexPlusSkinTransparencyText(codexPlusSkinTransparencyValue(Number(target.value)));
      target.dataset.follow = "false";
      target.setAttribute("aria-valuetext", text);
      const label = target.parentElement?.querySelector("[data-skin-transparency-value]");
      if (label) label.textContent = text;
      return;
    }
    if (target?.dataset?.skinWallpaperAdjust) {
      const key = target.dataset.skinWallpaperAdjust;
      const num = Math.round(Number(target.value));
      const unit = key === "blur" ? "px" : "%";
      const text = `${num}${unit}`;
      target.setAttribute("aria-valuetext", text);
      const label = target.parentElement?.querySelector(`[data-skin-wallpaper-adjust-value="${key}"]`);
      if (label) label.textContent = text;
      const current = codexPlusSkinWallpaperAdjust(codexPlusSkinState.data);
      const next = { ...current, [key]: num, customized: true };
      codexPlusSkinApplyLivePreviewAdjust(next);
      return;
    }
    const editing = codexPlusSkinState.editing;
    const field = target?.dataset?.skinField;
    if (!editing || !field) return;
    const value = target.value;
    const config = editing.config;
    if (field.startsWith("colors.")) {
      config.colors = { ...(config.colors || {}), [field.slice(7)]: value };
    } else if (field === "palette.accent") {
      const palette = { ...(config.palette || {}) };
      if (value.trim()) palette.accent = value;
      else delete palette.accent;
      if (Object.keys(palette).length) config.palette = palette;
      else delete config.palette;
    } else if (field.startsWith("companion.")) {
      const number = Number.parseInt(value, 10);
      if (!Number.isFinite(number)) return;
      // 范围与皮肤运行时一致：宽 48–160，水平偏移 ±48，垂直偏移 ±160。
      const key = field.slice(10);
      const [min, max] = { width: [48, 160], offsetX: [-48, 48], offsetY: [-160, 160] }[key] || [number, number];
      codexPlusSkinUpdateCompanion({ [key]: Math.max(min, Math.min(max, number)) });
    } else {
      config[field] = value;
    }
    editing.dirty = true;
    const swatch = target.closest(".codex-plus-skin-color")?.querySelector(".codex-plus-skin-swatch");
    if (swatch) swatch.style.background = safeCssColor(value);
  }

  async function codexPlusSkinHandleChange(event) {
    const target = event.target;
    if (target?.dataset && "skinTransparency" in target.dataset) return codexPlusSkinSetTransparency(Number(target.value));
    if (target?.dataset?.skinWallpaperAdjust) {
      const key = target.dataset.skinWallpaperAdjust;
      const current = codexPlusSkinWallpaperAdjust(codexPlusSkinState.data);
      const num = Math.round(Number(target.value));
      return codexPlusSkinSetWallpaperAdjust({
        blur: key === "blur" ? num : current.blur,
        scale: key === "scale" ? num : current.scale,
        offsetX: key === "offsetX" ? num : current.offsetX,
        offsetY: key === "offsetY" ? num : current.offsetY,
      });
    }
    const kind = target?.dataset?.skinFile;
    if (!kind) return;
    const file = target.files?.[0];
    target.value = "";
    if (kind === "companion") return codexPlusSkinChooseCompanion(file);
    await codexPlusSkinUpload(kind, file);
  }

  async function codexPlusSkinHandleClick(event) {
    const target = event.target instanceof Element ? event.target : null;
    const state = codexPlusSkinState;
    if (!target) return;
    const tab = target.closest("[data-skin-tab]");
    if (tab) {
      state.tab = tab.dataset.skinTab;
      codexPlusSkinRender();
      if (state.tab !== "local" && !state[state.tab] && !state.busy) void codexPlusSkinLoadCatalog(state.tab);
      return;
    }
    const choice = target.closest("[data-skin-choice]");
    if (choice && state.editing) {
      const field = choice.dataset.skinChoice;
      if (field === "appearance") state.editing.config.appearance = choice.dataset.value;
      else if (field === "companion.side") codexPlusSkinUpdateCompanion({ side: choice.dataset.value });
      state.editing.dirty = true;
      return codexPlusSkinRender();
    }
    const button = target.closest("[data-skin-action]");
    if (!button || button.disabled) return;
    const theme = (state.data?.themes || []).find((item) => item.key === button.dataset.key);
    switch (button.dataset.skinAction) {
      case "reload": return codexPlusSkinLoad();
      case "dismiss-status": return codexPlusSkinDismissStatus();
      case "toggle": {
        if (state.data?.enabled === true && state.data?.paused !== true) return codexPlusSkinRestore();
        const active = (state.data?.themes || []).find((item) => item.active) || state.data?.themes?.[0];
        if (!active) {
          codexPlusSkinSetStatus("当前没有可用主题，请先安装主题或恢复内置主题。", "warn");
          return codexPlusSkinRender();
        }
        return codexPlusSkinActivate(active.key);
      }
      case "restore": return codexPlusSkinRestore();
      case "restore-builtin": return codexPlusSkinRestoreBuiltin();
      case "module": return event.isTrusted ? codexPlusSkinChangeModule() : undefined;
      case "sample": return event.isTrusted ? codexPlusSkinChangeSample() : undefined;
      case "check": return codexPlusSkinCheck();
      case "transparency-follow": return codexPlusSkinSetTransparency(null);
      case "wallpaper-adjust-reset":
        return codexPlusSkinSetWallpaperAdjust({ blur: null, scale: null, offsetX: null, offsetY: null });
      case "restart": {
        const result = await codexPlusSkinRun("restart", "restart", {});
        if (result?.status === "accepted" || result?.status === "ok") codexPlusSkinSetStatus("正在重启 Codex…", "ok");
        return codexPlusSkinRender();
      }
      case "activate": return theme ? codexPlusSkinActivate(theme.key) : undefined;
      case "edit": return theme ? codexPlusSkinEdit(theme) : undefined;
      case "rename": return theme ? codexPlusSkinRename(theme) : undefined;
      case "delete": return theme ? codexPlusSkinDelete(theme) : undefined;
      case "install": return codexPlusSkinInstall(button.dataset.kind, button.dataset.id);
      case "catalog-refresh": return codexPlusSkinLoadCatalog(button.dataset.kind);
      case "save": return codexPlusSkinSave(false);
      case "save-apply": return codexPlusSkinSave(true);
      case "edit-cancel":
        state.editing = null;
        return codexPlusSkinRender();
      case "companion-clear":
        delete state.editing.config.companion;
        state.editing.dirty = true;
        return codexPlusSkinRender();
      case "companion-toggle":
        codexPlusSkinUpdateCompanion({ enabled: state.editing.config.companion?.enabled === false });
        return codexPlusSkinRender();
      default:
        return undefined;
    }
  }

  function codexPlusDreamSkinPageRender({ container }) {
    const state = codexPlusSkinState;
    state.root = container;
    state.editing = null;
    const onClick = (event) => { void codexPlusSkinHandleClick(event); };
    const onChange = (event) => { void codexPlusSkinHandleChange(event); };
    container.addEventListener("click", onClick);
    container.addEventListener("input", codexPlusSkinHandleInput);
    container.addEventListener("change", onChange);
    codexPlusSkinRender();
    void codexPlusSkinLoad();
    return () => {
      container.removeEventListener("click", onClick);
      container.removeEventListener("input", codexPlusSkinHandleInput);
      container.removeEventListener("change", onChange);
      codexPlusSkinClearStatusTimer();
      if (state.root === container) state.root = null;
    };
  }
