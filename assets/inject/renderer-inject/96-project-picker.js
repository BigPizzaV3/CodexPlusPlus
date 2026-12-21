  // Windows 的桌面文件夹选择器偶尔确认后没有回传目录（#3795）。
  // 只在本机新建项目的空白来源区提供备选项，仍由 Codex 自己展示、确认和创建。
  function codexPlusLocalProjectPickerTarget(dialog) {
    const input = dialog.querySelector("input[aria-label]");
    const name = input?.getAttribute("aria-label")?.trim();
    if (!/^(项目名称|專案名稱|項目名稱|Project name)$/i.test(name || "")) return null;
    const buttons = Array.from(dialog.querySelectorAll("button"));
    if (!buttons.some((b) => b.type === "submit" && /^(创建项目|建立專案|建立項目|Create project)$/i.test(b.textContent.trim()))) return null;
    const local = buttons.find((b) => /^(在此电脑上添加文件夹|在這台電腦上新增資料夾|在此電腦上新增資料夾|Add (?:a )?folders? on this computer)$/i.test(b.textContent.trim()));
    if (!local || local.disabled) return null;
    const add = buttons.find((b) => b.parentElement === local.parentElement && !b.disabled
      && /^(添加|新增|Add|Add folder)$/i.test(b.textContent.trim()));
    return add ? { input, add } : null;
  }

  const codexPlusSystemProjectPicks = new WeakSet();
  function codexPlusProjectFormCurrent(dialog, input) {
    return dialog.isConnected && codexPlusInjectionStillCurrent()
      && codexPlusLocalProjectPickerTarget(dialog)?.input === input;
  }

  function codexPlusWindowsProjectRoot(root) {
    return typeof root === "string" && !/[\0\r\n]/.test(root)
      && /^(?:[a-z]:[\\/]|\\\\(?![.?]\\|wsl(?:\$|\.localhost)\\)[^\\/]+\\[^\\/]+)/i.test(root);
  }

  function dispatchCodexPlusProjectRoot(root) {
    // 与 desktopWorkspace.pickRoot 相同，只通知原生来源列表，不修改项目名、提交表单或确认信任。
    window.dispatchEvent(new MessageEvent("message", {
      source: window, origin: location.origin, data: { type: "workspace-root-option-picked", root },
    }));
  }

  // 用户点过原生「添加」才短暂观察其回包。正常回填会卸载空列表，此时绝不重发。
  // 选取时 React 可能重挂按钮，按弹窗和项目名输入框核对同一张表单，不能只比较旧按钮。
  window.__codexPlusProjectPickerCleanup?.();
  if (codexPlusIsWindowsPlatform) {
    let stopWaiting;
    const watchNativePick = (event) => {
      if (!event.isTrusted) return;
      stopWaiting?.();
      const button = event.target?.closest?.("button");
      const dialog = button && event.target.closest('[role="dialog"]');
      const target = dialog && codexPlusLocalProjectPickerTarget(dialog);
      if (!target || button !== target.add || codexPlusSystemProjectPicks.has(dialog)) return;
      const roots = new Set();
      let timer;
      const stop = () => {
        clearTimeout(timer);
        window.removeEventListener("message", onPicked, true);
        stopWaiting = null;
      };
      const onPicked = (message) => {
        if (message.source !== window || message.origin !== location.origin
            || message.data?.type !== "workspace-root-option-picked") return;
        const root = message.data.root;
        if (!codexPlusWindowsProjectRoot(root) || !codexPlusProjectFormCurrent(dialog, target.input)) return stop();
        roots.add(root);
        clearTimeout(timer);
        timer = setTimeout(() => {
          stop();
          if (codexPlusProjectFormCurrent(dialog, target.input)) roots.forEach(dispatchCodexPlusProjectRoot);
        }, 400);
      };
      stopWaiting = stop;
      window.addEventListener("message", onPicked, true);
      timer = setTimeout(stop, 120000);
    };
    window.addEventListener("click", watchNativePick, true);
    window.__codexPlusProjectPickerCleanup = () => {
      stopWaiting?.();
      window.removeEventListener("click", watchNativePick, true);
    };
  }

  function installCodexPlusProjectFolderPicker() {
    if (!codexPlusIsWindowsPlatform) return;
    for (const dialog of document.querySelectorAll('[role="dialog"]')) {
      const target = codexPlusLocalProjectPickerTarget(dialog);
      const add = target?.add;
      // 只让当前本机项目对话框参与来源区重建扫描，其他对话框不扩大扫描范围。
      dialog.toggleAttribute("data-codex-plus-project-form", !!add);
      const old = dialog.querySelector("[data-codex-plus-project-picker]");
      if (old && old.__codexPlusGeneration === codexPlusRuntimeGeneration && add && old.parentElement === add.parentElement) continue;
      old?.remove();
      if (!add) continue;
      const fallback = document.createElement("button");
      fallback.type = "button";
      fallback.className = add.className;
      fallback.__codexPlusGeneration = codexPlusRuntimeGeneration;
      fallback.dataset.codexPlusExt = "project-picker";
      fallback.dataset.codexPlusProjectPicker = "true";
      fallback.textContent = "使用系统选择器";
      fallback.disabled = codexPlusSystemProjectPicks.has(dialog);
      fallback.addEventListener("click", async (event) => {
        event.preventDefault();
        event.stopPropagation();
        if (!event.isTrusted || fallback.disabled || !fallback.isConnected || codexPlusSystemProjectPicks.has(dialog)) return;
        const input = codexPlusLocalProjectPickerTarget(dialog)?.input;
        const sameForm = () => codexPlusProjectFormCurrent(dialog, input);
        if (!input || !sameForm()) return;
        codexPlusSystemProjectPicks.add(dialog);
        fallback.disabled = true;
        try {
          const result = await postJson("/task-board", { action: "pickLocalFolder" });
          if (!sameForm()) return;
          if (result?.status !== "ok") throw new Error();
          if (result.picked == null) return;
          const root = result.picked;
          if (!codexPlusWindowsProjectRoot(root)) throw new Error();
          dispatchCodexPlusProjectRoot(root);
          setTimeout(() => {
            if (sameForm()) showToast("未能添加文件夹，请将目录拖入源文件夹区域。", null);
          }, 1000);
        } catch {
          if (sameForm()) showToast("未能打开系统选择器，请将目录拖入源文件夹区域。", null);
        } finally {
          codexPlusSystemProjectPicks.delete(dialog);
          const current = dialog.querySelector("[data-codex-plus-project-picker]");
          if (current?.__codexPlusGeneration === codexPlusRuntimeGeneration) current.disabled = false;
        }
      });
      add.after(fallback);
    }
  }
