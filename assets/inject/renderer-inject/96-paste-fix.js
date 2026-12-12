  /**
   * 内置拓展「粘贴修复」：在 document 捕获阶段提取纯文本，避免 Codex 把 Word 复制的内容识别为附件。
   *
   * 监听经 ctx.listen 挂上，拓展停用 / 被顶替时随卸载摘掉；热重注入时旧实例先卸载，不会重复挂。
   * 开关：读到后端设置前按启动时注入的 window.__CODEX_PLUS_PASTE_FIX__（settings.codexAppPasteFix），
   * 读到之后按设置项 pasteFix，所以改设置不必重启 Codex。
   */
  // 超过这个长度就不再拦截，交回 Codex 原生的「超长文本转附件」逻辑。
  // 否则整段长文本会被 insertText 直接塞进输入框，造成渲染层卡死（issue #1931）。
  const codexPlusPasteFixMaxInlineLength = 20000;

  function codexPlusPasteFixEnabled() {
    return codexPlusBackendSettingsLoaded
      ? codexPlusSettings().pasteFix === true
      : window.__CODEX_PLUS_PASTE_FIX__?.enabled === true;
  }

  function codexPlusPasteController(editor) {
    // ProseMirror 节点由编辑器挂载，从最近的 React 宿主向上找当前输入框的控制器。
    let host = editor;
    while (host) {
      const key = Object.keys(host).find(name => name.startsWith("__reactFiber$"));
      if (key) {
        for (let fiber = host[key]; fiber; fiber = fiber.return) {
          const props = fiber.memoizedProps;
          const controller = props?.composerController ?? props?.editor;
          if (controller?.view?.dom === editor && !controller.view.isDestroyed &&
              typeof controller.insertTextAtSelection === "function") return controller;
        }
        break;
      }
      host = host.parentElement;
    }
    return null;
  }

  function codexPlusPasteFixHandler(event) {
    if (!codexPlusPasteFixEnabled()) return;
    const text = event.clipboardData?.getData("text/plain");
    if (typeof text !== "string" || text.length === 0) return;
    // 长文本放行：让 Codex 自己决定是否转成附件
    if (text.length > codexPlusPasteFixMaxInlineLength) {
      console.log("[PasteFix]", `text too long (${text.length} chars); letting Codex handle it`);
      return;
    }
    const editor = event.target?.closest?.('.ProseMirror[contenteditable="true"]');
    if (editor) {
      const controller = codexPlusPasteController(editor);
      // Chromium 的 insertText 会逐行拆分 DOM。新版输入框用一次事务替换选区。
      if (!controller || !controller.view.editable || controller.view.composing) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      controller.insertTextAtSelection(text.replace(/\r\n?/g, "\n"));
      return;
    }
    event.preventDefault();
    event.stopImmediatePropagation();
    let ok = false;
    try {
      ok = document.execCommand("insertText", false, text);
    } catch (error) {
      console.warn("[PasteFix]", "execCommand threw:", error && error.message);
    }
    if (!ok) console.warn("[PasteFix]", "execCommand failed; please paste again");
  }

  function codexPlusPasteFixExtension(ctx) {
    ctx.listen(document, "paste", codexPlusPasteFixHandler, { capture: true });
  }
