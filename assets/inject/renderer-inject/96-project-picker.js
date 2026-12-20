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
    return buttons.find((b) => b.parentElement === local.parentElement && !b.disabled
      && /^(添加|新增|Add|Add folder)$/i.test(b.textContent.trim())) || null;
  }

  function installCodexPlusProjectFolderPicker() {
    if (!codexPlusIsWindowsPlatform) return;
    for (const dialog of document.querySelectorAll('[role="dialog"]')) {
      const add = codexPlusLocalProjectPickerTarget(dialog);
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
      fallback.addEventListener("click", async (event) => {
        event.preventDefault();
        event.stopPropagation();
        if (!event.isTrusted || fallback.disabled || !fallback.isConnected) return;
        const sameForm = () => fallback.isConnected && dialog.isConnected
          && codexPlusInjectionStillCurrent() && codexPlusLocalProjectPickerTarget(dialog) === add;
        if (!sameForm()) return;
        fallback.disabled = true;
        try {
          const result = await postJson("/task-board", { action: "pickLocalFolder" });
          if (!sameForm()) return;
          if (result?.status !== "ok") throw new Error();
          if (result.picked == null) return;
          const root = result.picked;
          if (typeof root !== "string" || !/^(?:[a-z]:[\\/]|\\\\[^\\]+\\[^\\]+)/i.test(root) || /[\0\r\n]/.test(root)) throw new Error();
          // 同原生 desktopWorkspace.pickRoot 的单个结果，不修改输入框，也不触发表单提交。
          window.dispatchEvent(new MessageEvent("message", {
            source: window, origin: location.origin, data: { type: "workspace-root-option-picked", root },
          }));
          setTimeout(() => {
            if (sameForm()) showToast("未能添加文件夹，请将目录拖入源文件夹区域。", null);
          }, 1000);
        } catch {
          if (sameForm()) showToast("未能打开系统选择器，请将目录拖入源文件夹区域。", null);
        } finally {
          fallback.disabled = false;
        }
      });
      add.after(fallback);
    }
  }
