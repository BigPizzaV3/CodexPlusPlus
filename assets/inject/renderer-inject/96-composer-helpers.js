  /**
   * 提示词增强快捷键（Mod+Shift+E，#3381）与斜杠命令触发 Skills（#3232）。
   * 全部 UI 节点带 data-codex-plus-ext 归属标记，避免触发自喂扫描循环（#1960）。
   */
  const codexPlusComposerSlashPanelId = "codex-plus-slash-skills-bar";
  let codexPlusQuickSkillsCache = { loadedAt: 0, items: [] };
  let codexPlusEnhancePending = false;
  let codexPlusSlashBarSyncToken = 0;
  let codexPlusSlashBarEditor = null;
  let codexPlusSlashBarHref = "";
  // 命中缓存时，Codex 可能稍后才把原生 / 菜单关联到编辑器。
  const codexPlusSlashMenuObserver = typeof MutationObserver === "undefined" ? null : new MutationObserver(() => {
    const editor = codexPlusSlashBarEditor;
    if (!editor) return;
    const listId = editor.getAttribute("aria-controls");
    const list = listId ? document.getElementById(listId) : null;
    const inline = list?.getAttribute("data-mention-list-scroll-area") != null;
    const host = inline ? list : document.body;
    const bar = document.getElementById(codexPlusComposerSlashPanelId);
    if (host && bar?.parentElement === host && bar.isConnected) return;
    void codexPlusSyncSlashSkillsBar(editor);
  });

  const _composerHelperL = (zh, en) => (typeof codexPlusL === "function" ? codexPlusL(zh, en) : zh);

  function codexPlusSlashSkillsBarEnabled() {
    if (typeof codexPlusBackendSettings === "object" && codexPlusBackendSettings) {
      if (codexPlusBackendSettings.enhancementsEnabled === false) return false;
      if (codexPlusBackendSettings.codexAppSlashSkillsBar === false) return false;
    }
    if (typeof codexPlusSettings === "function") {
      try {
        if (codexPlusSettings().slashSkillsBar === false) return false;
      } catch (_) {}
    }
    return true;
  }

  function codexPlusFindComposerEditor(target) {
    const el = target && target.nodeType === 1 ? target : target?.parentElement;
    if (!el) return null;
    const editable = el.closest?.('[contenteditable="true"], textarea');
    if (!editable) return null;
    if (editable.closest?.("[data-codex-plus-ext], #codex-plus-settings-overlay")) return null;
    return editable;
  }

  function codexPlusReadComposerText(editor) {
    if (!editor) return "";
    if (editor.tagName === "TEXTAREA" || editor.tagName === "INPUT") return String(editor.value || "");
    return String(editor.innerText || editor.textContent || "");
  }

  function codexPlusReplaceComposerText(editor, nextText, { allowFallback = true } = {}) {
    if (!editor) return false;
    editor.focus();
    if (document.activeElement !== editor && !editor.contains?.(document.activeElement)) return false;
    if (editor.tagName === "TEXTAREA" || editor.tagName === "INPUT") {
      editor.select?.();
      if (typeof document.execCommand === "function" && document.execCommand("insertText", false, nextText)) {
        return true;
      }
      if (!allowFallback) return false;
      editor.value = nextText;
      editor.dispatchEvent(new Event("input", { bubbles: true }));
      return true;
    }
    const selection = window.getSelection?.();
    if (selection && typeof document.createRange === "function") {
      const range = document.createRange();
      range.selectNodeContents(editor);
      selection.removeAllRanges();
      selection.addRange(range);
      if (typeof document.execCommand === "function" && document.execCommand("insertText", false, nextText)) {
        return true;
      }
    }
    if (!allowFallback) return false;
    editor.textContent = nextText;
    editor.dispatchEvent(new Event("input", { bubbles: true }));
    return true;
  }

  function codexPlusPromptComposerTarget(editor) {
    if (!editor?.isConnected || (document.activeElement !== editor && !editor.contains?.(document.activeElement))
        || !visibleElement(editor) || typeof codexPlusComposerTarget !== "function") return null;
    const target = codexPlusComposerTarget(editor);
    if (!target || (target.threadId && !target.hostId)) return null;
    if (typeof codexPlusDictationEditor === "function" && codexPlusDictationEditor(target.root) !== editor) return null;
    return target;
  }

  async function codexPlusEnhanceCurrentComposerPrompt(editor) {
    if (codexPlusEnhancePending) return;
    const target = codexPlusPromptComposerTarget(editor);
    if (!target) return;
    const original = codexPlusReadComposerText(editor);
    const draft = original.trim();
    if (!draft) {
      if (typeof showToast === "function") {
        showToast(_composerHelperL("请先在输入框中填写提示词", "Type a prompt first before enhancing"));
      }
      return;
    }
    const href = window.location.href;
    const owner = window.__codexPlusComposerHelpersCleanup;
    codexPlusEnhancePending = true;
    if (typeof showToast === "function") {
      showToast(_composerHelperL("正在增强提示词…", "Enhancing prompt…"));
    }
    try {
      const locale = (typeof codexPlusUiIsEnglish === "function" && codexPlusUiIsEnglish()) ? "en" : "zh";
      const result = await postJson("/prompt/enhance", { prompt: draft, locale });
      if (result?.status !== "ok" || !result?.enhanced) {
        throw new Error(result?.message || _composerHelperL("提示词增强失败", "Failed to enhance prompt"));
      }
      if (owner !== window.__codexPlusComposerHelpersCleanup) return;
      const enhanced = String(result.enhanced);
      const current = codexPlusPromptComposerTarget(editor);
      if (!current || current.root !== target.root || current.threadId !== target.threadId
        || current.hostId !== target.hostId || window.location.href !== href
        || codexPlusReadComposerText(editor) !== original) {
        showToast(_composerHelperL("输入框已变化，可复制增强后的提示词", "The composer changed. Copy the enhanced prompt instead."), {
          actionLabel: _composerHelperL("复制", "Copy"),
          durationMs: 15000,
          onAction: () => navigator.clipboard.writeText(enhanced),
        });
        return;
      }
      codexPlusReplaceComposerText(editor, enhanced);
      if (typeof showToast === "function") {
        showToast(_composerHelperL("提示词已增强（可按撤销键恢复原文）", "Prompt enhanced (Undo restores original)"));
      }
    } catch (error) {
      if (typeof showToast === "function") {
        showToast(String(error?.message || error || _composerHelperL("提示词增强失败", "Failed to enhance prompt")), { type: "error" });
      }
    } finally {
      codexPlusEnhancePending = false;
    }
  }

  async function codexPlusLoadQuickSkills() {
    const now = Date.now();
    if (codexPlusQuickSkillsCache.loadedAt && now - codexPlusQuickSkillsCache.loadedAt < 60_000) {
      return codexPlusQuickSkillsCache.items;
    }
    try {
      const result = await postJson("/skills/quick-list", {});
      if (result?.status === "ok" && Array.isArray(result.skills)) {
        codexPlusQuickSkillsCache = { loadedAt: now, items: result.skills };
      }
    } catch (_) {}
    return codexPlusQuickSkillsCache.items;
  }

  function codexPlusHideSlashSkillsBar() {
    codexPlusSlashMenuObserver?.disconnect();
    codexPlusSlashBarSyncToken += 1;
    codexPlusSlashBarEditor = null;
    codexPlusSlashBarHref = "";
    document.getElementById(codexPlusComposerSlashPanelId)?.remove();
  }

  function codexPlusSlashQueryBeforeCaret(editor) {
    const selection = window.getSelection?.();
    if (!selection || !selection.rangeCount || !selection.isCollapsed) return null;
    const node = selection.anchorNode;
    if (!node || !editor.contains(node) || node.nodeType !== 3) return null;
    const before = String(node.textContent || "").slice(0, selection.anchorOffset);
    const match = before.match(/(?:^|\s)\/([a-zA-Z0-9._-]{0,48})$/);
    if (!match) return null;
    return { query: match[1], node, from: selection.anchorOffset - match[1].length - 1, to: selection.anchorOffset };
  }

  function codexPlusInsertSkillTrigger(editor, skillId, expected, token) {
    if (token !== codexPlusSlashBarSyncToken) return;
    const active = codexPlusFindComposerEditor(document.activeElement);
    const current = active === editor && editor.isConnected && codexPlusSlashSkillsBarEnabled()
      && String(window.location?.href || "") === codexPlusSlashBarHref && codexPlusSlashQueryBeforeCaret(editor);
    codexPlusHideSlashSkillsBar();
    if (!current || current.node !== expected.node || current.from !== expected.from
        || current.to !== expected.to || current.query !== expected.query) return;
    const selection = window.getSelection?.();
    if (typeof selection?.setBaseAndExtent !== "function") return;
    selection.setBaseAndExtent(current.node, current.from, current.node, current.to);
    if (!document.execCommand?.("insertText", false, `$${skillId} `)) {
      selection.collapse(current.node, current.to);
    }
  }

  async function codexPlusSyncSlashSkillsBar(editor) {
    if (!codexPlusSlashSkillsBarEnabled()) {
      codexPlusHideSlashSkillsBar();
      return;
    }
    const found = codexPlusSlashQueryBeforeCaret(editor);
    if (!found) {
      codexPlusHideSlashSkillsBar();
      return;
    }
    const token = ++codexPlusSlashBarSyncToken;
    const startHref = String(window.location?.href || "");
    const skills = await codexPlusLoadQuickSkills();
    if (token !== codexPlusSlashBarSyncToken) {
      return;
    }
    if (!codexPlusSlashSkillsBarEnabled() || !editor?.isConnected || String(window.location?.href || "") !== startHref) {
      codexPlusHideSlashSkillsBar();
      return;
    }
    const activeEl = document.activeElement;
    if (activeEl && activeEl !== document.body && codexPlusFindComposerEditor(activeEl) !== editor) {
      codexPlusHideSlashSkillsBar();
      return;
    }
    const latestFound = codexPlusSlashQueryBeforeCaret(editor);
    if (!latestFound || !skills.length) {
      codexPlusHideSlashSkillsBar();
      return;
    }
    const q = latestFound.query.toLowerCase();
    const matches = skills
      .filter((s) => !q || String(s.id || "").toLowerCase().includes(q) || String(s.name || "").toLowerCase().includes(q))
      .slice(0, 6);
    if (!matches.length) {
      codexPlusHideSlashSkillsBar();
      return;
    }
    if (codexPlusSlashBarEditor !== editor) {
      codexPlusSlashMenuObserver?.disconnect();
      const root = document.body || document.documentElement;
      if (root) codexPlusSlashMenuObserver?.observe(root, {
        attributes: true,
        attributeFilter: ["aria-controls", "data-mention-list-scroll-area"],
        childList: true,
        subtree: true,
      });
    }
    codexPlusSlashBarEditor = editor;
    codexPlusSlashBarHref = startHref;
    // Skills 跟在原生命令后面一起滚动，避免浮条向上展开时盖住 Codex 的 / 菜单。
    const listId = editor.getAttribute("aria-controls");
    const list = listId ? document.getElementById(listId) : null;
    const inline = list?.getAttribute("data-mention-list-scroll-area") != null;
    const host = inline ? list : document.body;
    const minBarHeight = 34; // 一行按钮高 22px，上下内边距各 6px。
    let bar = document.getElementById(codexPlusComposerSlashPanelId);
    if (bar?.parentElement !== host) {
      bar?.remove();
      bar = document.createElement("div");
      bar.id = codexPlusComposerSlashPanelId;
      bar.setAttribute("data-codex-plus-ext", "composer-slash-skills");
      bar.style.cssText = [
        ...(inline ? ["flex-shrink:0"] : [
          "position:fixed",
          "z-index:2147483590",
          "background:var(--color-surface-elevated-secondary,#242428)",
          "box-shadow:var(--shadow-dropdown-overlay,0 8px 24px rgba(0,0,0,.35))",
        ]),
        "box-sizing:border-box",
        "display:flex",
        "align-items:center",
        "flex-wrap:wrap",
        "gap:6px",
        "padding:6px 10px",
        "border-radius:10px",
        "color:var(--color-text-primary,#f2f2f2)",
        "font:12px/16px ui-sans-serif,system-ui,-apple-system,sans-serif",
      ].join(";");
      host.appendChild(bar);
    }
    if (inline && bar.nextElementSibling) host.appendChild(bar);
    bar.textContent = "";
    const tag = document.createElement("span");
    tag.style.cssText = "color:var(--color-text-tertiary,#9aa0a6);font-size:11px;margin-right:2px";
    tag.textContent = _composerHelperL("Skills：", "Skills:");
    bar.appendChild(tag);
    for (const skill of matches) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.textContent = `$${skill.id}`;
      btn.title = skill.description || skill.name || skill.id;
      btn.style.cssText = "cursor:pointer;border:0;border-radius:6px;padding:3px 8px;background:var(--color-token-list-hover-background,rgba(255,255,255,.08));color:inherit;font:inherit";
      btn.addEventListener("mousedown", (event) => {
        event.preventDefault();
        codexPlusInsertSkillTrigger(editor, skill.id, latestFound, token);
      });
      bar.appendChild(btn);
    }
    if (inline) return;
    const rect = editor.getBoundingClientRect?.();
    if (rect && rect.width > 0) {
      const viewportWidth = Math.max(0, Number(window.innerWidth) || 0);
      const viewportHeight = Math.max(0, Number(window.innerHeight) || 0);
      const width = Math.min(viewportWidth - 24, 560, Math.max(260, Math.round(rect.width)));
      const left = Math.min(Math.max(12, Math.round(rect.left)), Math.max(12, viewportWidth - width - 12));
      bar.style.left = `${left}px`;
      bar.style.maxWidth = `${width}px`;
      bar.style.overflowY = "auto";
      // 清除上次筛选的高度限制，按当前候选换行后的高度判断能否放在输入框下方。
      bar.style.maxHeight = "none";
      const top = Math.max(12, Math.round(rect.bottom + 8));
      const bottom = Math.max(12, Math.round(viewportHeight - rect.top + 8));
      const spaceBelow = Math.max(0, viewportHeight - top - 12);
      const spaceAbove = Math.max(0, viewportHeight - bottom - 12);
      if (Math.max(spaceAbove, spaceBelow) < minBarHeight) {
        codexPlusHideSlashSkillsBar();
        return;
      }
      const placeAbove = bar.getBoundingClientRect().height > spaceBelow && spaceAbove > spaceBelow;
      bar.style.top = placeAbove ? "auto" : `${top}px`;
      bar.style.bottom = placeAbove ? `${bottom}px` : "auto";
      bar.style.maxHeight = `${placeAbove ? spaceAbove : spaceBelow}px`;
    }
  }

  function codexPlusSubscribeComposerEvent(event, handler) {
    if (typeof codexPlusExtensionListeners === "undefined" || !codexPlusExtensionListeners) return () => {};
    let bucket = codexPlusExtensionListeners.get(event);
    if (!bucket) {
      bucket = new Set();
      codexPlusExtensionListeners.set(event, bucket);
    }
    const entry = { scriptKey: "builtin:composer-helpers", handler };
    bucket.add(entry);
    return () => {
      bucket.delete(entry);
      if (!bucket.size) codexPlusExtensionListeners.delete(event);
    };
  }

  function installCodexPlusComposerHelpers() {
    try {
      window.__codexPlusComposerHelpersCleanup?.();
    } catch {}
    let focusOutTimer = null;
    // 在 window 捕获阶段拦截 Mod+Shift+E，避免 Codex 在 document 捕获阶段截走按键。
    const onKeyDown = (event) => {
      if (event.key === "Escape" || (event.key === "Enter" && !event.shiftKey && !event.altKey && !event.ctrlKey && !event.metaKey)) {
        codexPlusHideSlashSkillsBar();
        if (event.key === "Escape") return;
      }
      const mod = (typeof codexPlusIsMacPlatform !== "undefined" && codexPlusIsMacPlatform)
        ? (event.metaKey && !event.ctrlKey)
        : (event.ctrlKey && !event.metaKey);
      if (mod && event.shiftKey && !event.altKey && String(event.key || "").toLowerCase() === "e") {
        const editor = codexPlusFindComposerEditor(event.target || document.activeElement);
        if (!codexPlusPromptComposerTarget(editor)) return;
        event.preventDefault();
        event.stopPropagation();
        void codexPlusEnhanceCurrentComposerPrompt(editor);
      }
    };
    const onInput = (event) => {
      if (!codexPlusSlashSkillsBarEnabled()) {
        codexPlusHideSlashSkillsBar();
        return;
      }
      const editor = codexPlusFindComposerEditor(event.target);
      if (!editor) {
        codexPlusHideSlashSkillsBar();
        return;
      }
      void codexPlusSyncSlashSkillsBar(editor);
    };
    // 内嵌时移除 Skills 会改变列表高度，原生命令在按下和抬起之间不能移位。
    const slashMenu = () => {
      const bar = document.getElementById(codexPlusComposerSlashPanelId);
      return bar?.parentElement === document.body ? bar : bar?.parentElement;
    };
    const onFocusIn = (event) => {
      if (!codexPlusSlashBarEditor || slashMenu()?.contains(event.target)) return;
      if (codexPlusFindComposerEditor(event.target) !== codexPlusSlashBarEditor) {
        codexPlusHideSlashSkillsBar();
      }
    };
    const onFocusOut = () => {
      if (focusOutTimer !== null) {
        window.clearTimeout(focusOutTimer);
        focusOutTimer = null;
      }
      if (!codexPlusSlashBarEditor) return;
      if (!codexPlusSlashBarEditor.isConnected) {
        codexPlusHideSlashSkillsBar();
        return;
      }
      focusOutTimer = window.setTimeout(() => {
        focusOutTimer = null;
        const menu = slashMenu();
        if (menu?.contains(document.activeElement) || menu?.matches?.(":active")) return;
        const stillSameEditor = !!codexPlusSlashBarEditor
          && codexPlusSlashBarEditor.isConnected
          && String(window.location?.href || "") === codexPlusSlashBarHref
          && codexPlusFindComposerEditor(document.activeElement) === codexPlusSlashBarEditor
          && !!codexPlusSlashQueryBeforeCaret(codexPlusSlashBarEditor);
        if (!stillSameEditor) {
          codexPlusHideSlashSkillsBar();
        }
      }, 150);
    };
    const onPointerDown = (event) => {
      if (!codexPlusSlashBarEditor) return;
      if (!codexPlusSlashBarEditor.contains(event.target) && !slashMenu()?.contains(event.target)) {
        codexPlusHideSlashSkillsBar();
      }
    };
    window.addEventListener("keydown", onKeyDown, true);
    document.addEventListener("input", onInput, true);
    document.addEventListener("focusin", onFocusIn, true);
    document.addEventListener("focusout", onFocusOut, true);
    window.addEventListener("pointerdown", onPointerDown, true);
    window.addEventListener("popstate", codexPlusHideSlashSkillsBar);
    window.addEventListener("hashchange", codexPlusHideSlashSkillsBar);

    const historyPatches = [];
    window.__codexPlusComposerHistoryCallback = codexPlusHideSlashSkillsBar;
    if (window.history && !window.__codexPlusComposerHistoryPatched) {
      window.__codexPlusComposerHistoryPatched = true;
      for (const method of ["pushState", "replaceState"]) {
        const original = window.history[method];
        if (typeof original !== "function") continue;
        const wrapper = function (...args) {
          const result = original.apply(this, args);
          try {
            window.__codexPlusComposerHistoryCallback?.();
          } catch {}
          return result;
        };
        window.history[method] = wrapper;
        historyPatches.push({ method, original, wrapper });
      }
    }

    const syncSettings = () => {
      if (!codexPlusSlashSkillsBarEnabled()) codexPlusHideSlashSkillsBar();
    };
    const unsubscribers = [
      codexPlusSubscribeComposerEvent("sessionContext/changed", () => codexPlusHideSlashSkillsBar()),
      codexPlusSubscribeComposerEvent("settings/changed", syncSettings),
      codexPlusSubscribeComposerEvent("settings/loaded", syncSettings),
    ];

    const cleanup = () => {
      if (focusOutTimer !== null) {
        window.clearTimeout(focusOutTimer);
        focusOutTimer = null;
      }
      window.removeEventListener("keydown", onKeyDown, true);
      document.removeEventListener("input", onInput, true);
      document.removeEventListener("focusin", onFocusIn, true);
      document.removeEventListener("focusout", onFocusOut, true);
      window.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("popstate", codexPlusHideSlashSkillsBar);
      window.removeEventListener("hashchange", codexPlusHideSlashSkillsBar);
      for (const unsubscribe of unsubscribers.splice(0)) {
        try { unsubscribe(); } catch {}
      }
      if (window.__codexPlusComposerHistoryCallback === codexPlusHideSlashSkillsBar) {
        window.__codexPlusComposerHistoryCallback = null;
      }
      if (historyPatches.length) {
        let allRestored = true;
        for (const { method, original, wrapper } of historyPatches) {
          if (window.history && window.history[method] === wrapper) {
            window.history[method] = original;
          } else {
            allRestored = false;
          }
        }
        if (allRestored) {
          window.__codexPlusComposerHistoryPatched = false;
        }
      }
      codexPlusHideSlashSkillsBar();
      if (window.__codexPlusComposerHelpersCleanup === cleanup) {
        window.__codexPlusComposerHelpersCleanup = null;
      }
    };
    window.__codexPlusComposerHelpersCleanup = cleanup;
  }
  installCodexPlusComposerHelpers();
