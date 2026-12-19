  async function openCodexPlusExtensionPublish(page, id) {
    const t = codexPlusL;
    // codexPlusT 按当前界面语言（en / zh-TW / zh）翻译，简中原样返回。
    const message = (text) => escapeHtml(codexPlusT(text));
    const mine = codexPlusExtensionSources.mine;
    if (mine.busy) {
      showToast(t("GitHub 操作仍在进行中。", "A GitHub operation is still in progress."), { type: "warn" });
      return;
    }
    const dialog = document.createElement("dialog");
    dialog.className = "codex-plus-extension-publish";
    dialog.setAttribute("data-codex-plus-ext", "builtin-extension-publish");
    dialog.setAttribute("closedby", "any");
    dialog.setAttribute("aria-labelledby", "codex-plus-publish-title");
    dialog.innerHTML = `
      <header><h2 id="codex-plus-publish-title">${t("发布到 GitHub", "Publish to GitHub")}</h2>
        <button type="button" class="codex-plus-discovery-icon-button" data-codex-publish-close aria-label="${t("关闭", "Close")}">${codexPlusDiscoveryIcons.close}</button></header>
      <section data-codex-publish-body></section>
      <footer><button type="button" class="codex-plus-extensions-detail-button" data-codex-publish-cancel>${t("取消", "Cancel")}</button>
        <button type="button" class="codex-plus-extensions-detail-button codex-plus-extensions-detail-primary" data-codex-publish-submit disabled>${t("发布", "Publish")}</button></footer>`;
    const body = dialog.querySelector("[data-codex-publish-body]");
    const close = dialog.querySelector("[data-codex-publish-close]");
    const cancel = dialog.querySelector("[data-codex-publish-cancel]");
    const submit = dialog.querySelector("[data-codex-publish-submit]");
    close.onclick = cancel.onclick = () => dialog.close();
    dialog.oncancel = (event) => { if (cancel.disabled) event.preventDefault(); };
    dialog.onclose = () => dialog.remove();
    page.appendChild(dialog);
    dialog.showModal();

    const check = async () => {
      submit.disabled = true;
      body.innerHTML = `<p role="status">${t("正在检查…", "Checking…")}</p>`;
      let report;
      try {
        report = await codexPlusExtensionSourceCall("mine", "check", { id });
      } catch (error) {
        if (!dialog.open || !dialog.isConnected) return;
        body.innerHTML = `<p role="alert">${message(error.message)}</p><button type="button" class="codex-plus-extensions-detail-button" data-codex-publish-recheck>${t("重试", "Retry")}</button>`;
        return;
      }
      if (!dialog.open || !dialog.isConnected) return;
      const { gh, files, bytes, errors, secrets, warnings, publishedRepo } = report;
      dialog.querySelector("h2").textContent = publishedRepo ? t("发布新版本", "Publish a new version") : t("发布到 GitHub", "Publish to GitHub");
      const assets = [
        [t("封面图", "Cover"), report.hasPreview], [t("预览图", "Screenshots"), report.hasScreenshots],
        ["README", report.hasReadme], ["LICENSE", report.hasLicense],
      ];
      const issues = [
        ...(!gh.ready ? [gh.message] : []),
        ...errors,
        ...secrets.map(({ file, line, kind }) => `${file}${line ? `:${line}` : ""} · ${kind}`),
      ];
      const bumps = [["patch", t("补丁号 +1", "Patch +1")], ["minor", t("次版本号 +1", "Minor +1")], ["major", t("主版本号 +1", "Major +1")]];
      const licenses = [["mit", "MIT"], ["apache-2.0", "Apache-2.0"], ["none", t("不加", "None")]];
      body.innerHTML = `
        <div class="codex-plus-publish-package"><strong>${escapeHtml(report.name)}</strong>
          <span>v${escapeHtml(report.version)} · ${t(`${files} 个文件`, `${files} files`)} · ${Math.ceil(bytes / 1024)} KB</span></div>
        <dl>${assets.map(([label, present]) => `<div><dt>${label}</dt><dd>${present ? t("已包含", "Included") : label === "README" ? t("发布时生成", "Generated on publish") : t("未提供", "Missing")}</dd></div>`).join("")}</dl>
        ${issues.length ? `<div role="alert">${issues.length === 1 ? message(issues[0]) : `<ul>${issues.map((text) => `<li>${message(text)}</li>`).join("")}</ul>`}
          ${gh.detail ? `<details><summary>${t("查看检查详情", "View check details")}</summary><pre>${escapeHtml(gh.detail)}</pre></details>` : ""}</div>
          <button type="button" class="codex-plus-extensions-detail-button" data-codex-publish-recheck>${t("重新检查", "Check again")}</button>` : ""}
        ${warnings.length ? `<ul data-codex-publish-warnings>${warnings.map((text) => `<li>${message(text)}</li>`).join("")}</ul>` : ""}
        <fieldset>
          <label for="codex-plus-publish-repo">${t("仓库名", "Repository name")}</label>
          <div class="codex-plus-publish-repo">${gh.ready ? `<span>${escapeHtml(gh.account)}/</span>` : ""}
            <input id="codex-plus-publish-repo" data-codex-publish-repo spellcheck="false" autocomplete="off" value="${escapeHtml(report.suggestedRepoName)}"${publishedRepo ? " readonly" : ""} /></div>
          <label for="codex-plus-publish-version">${t("发布版本", "Release version")}</label>
          <div class="codex-plus-publish-line"><input id="codex-plus-publish-version" data-codex-publish-version spellcheck="false" autocomplete="off" value="${escapeHtml(report.version)}" />
            <div class="codex-plus-publish-options">${bumps.map(([part, label]) => `<button type="button" data-codex-publish-bump="${part}">${label}</button>`).join("")}</div></div>
          <span id="codex-plus-publish-license">${t("许可证", "License")}</span>
          ${report.hasLicense ? `<span>${t("保留现有 LICENSE", "Keep existing LICENSE")}</span>` : `
            <div class="codex-plus-publish-options" role="group" aria-labelledby="codex-plus-publish-license">${licenses.map(([key, label]) => `<button type="button" data-codex-publish-license="${key}" aria-pressed="${key === "none"}">${label}</button>`).join("")}</div>`}
        </fieldset>
        ${gh.ready ? `<p>${publishedRepo
          ? t("将更新当前来源仓库，并在 GitHub 发布新版本。", "This will update the source repository and publish a new GitHub release.")
          : t("将创建公开的 GitHub 仓库，并发布到社区拓展市场。", "This will create a public GitHub repository and list the extension in the community marketplace.")}</p>` : ""}
        <p data-codex-publish-validation role="alert"></p><div data-codex-publish-result aria-live="polite"></div>`;
      const repo = body.querySelector("[data-codex-publish-repo]");
      const version = body.querySelector("[data-codex-publish-version]");
      const fieldset = body.querySelector("fieldset");
      const validation = body.querySelector("[data-codex-publish-validation]");
      const output = body.querySelector("[data-codex-publish-result]");
      const licenseButtons = body.querySelectorAll("[data-codex-publish-license]");
      const bumpButtons = body.querySelectorAll("[data-codex-publish-bump]");
      let license = "none";
      let taken;
      const validate = () => {
        const valid = codexPlusValidPublishVersion(version.value.trim());
        const repoName = repo.value.trim();
        const repoValid = codexPlusValidPublishRepoName(repoName);
        const conflict = taken?.version === version.value.trim() && taken.repoName.toLowerCase() === repoName.toLowerCase();
        bumpButtons.forEach((button) => { button.disabled = !valid; });
        version.setAttribute("aria-invalid", String(!valid || conflict));
        repo.setAttribute("aria-invalid", String(!repoValid));
        validation.textContent = !repoValid
          ? t("仓库名只能包含字母、数字、-、_ 和 .", "Use only letters, numbers, -, _ and . in the repository name.")
          : !valid ? t("请输入有效版本号，例如 1.2.3。", "Enter a valid version, such as 1.2.3.")
          : conflict ? t("这个版本已发布，请换一个版本号。", "This version is already published. Choose another version.") : "";
        submit.disabled = issues.length > 0 || !!validation.textContent || fieldset.disabled;
      };
      repo.oninput = version.oninput = validate;
      bumpButtons.forEach((button) => {
        button.onclick = () => {
          version.value = codexPlusPublishVersion(version.value.trim(), button.dataset.codexPublishBump);
          validate();
        };
      });
      licenseButtons.forEach((button) => {
        button.onclick = () => {
          license = button.dataset.codexPublishLicense;
          licenseButtons.forEach((item) => item.setAttribute("aria-pressed", String(item === button)));
        };
      });
      validate();
      submit.onclick = async () => {
        if (submit.disabled || mine.busy) return;
        const payload = codexPlusPublishPayload(report, { version: version.value, repoName: repo.value, license });
        // 关闭等待窗口不会取消发布，结果返回前不能再次提交或修改远端仓库。
        mine.busy = `publish:${id}`;
        submit.disabled = fieldset.disabled = close.disabled = cancel.disabled = true;
        submit.textContent = t("正在发布…", "Publishing…");
        output.innerHTML = `<progress aria-label="${submit.textContent}"></progress>`;
        output.scrollIntoView({ block: "nearest" });
        const waiting = setTimeout(() => {
          if (!dialog.open || !dialog.isConnected) return;
          close.disabled = cancel.disabled = false;
          cancel.textContent = t("关闭", "Close");
          output.textContent = t("GitHub 仍在处理。关闭窗口不会取消发布，请勿重复提交。", "GitHub is still processing. Closing this dialog won't cancel the release. Do not submit it again.");
        }, 60000);
        let result;
        try {
          result = await codexPlusExtensionSourceCall("mine", "publish", payload);
        } catch (error) {
          if (dialog.open && dialog.isConnected) {
            output.innerHTML = `<p role="alert">${message(error.message)}<br>${t("未能确认发布结果，请先检查 GitHub 仓库。", "The release could not be confirmed. Check the GitHub repository before retrying.")}</p>`;
            output.scrollIntoView({ block: "nearest" });
            submit.hidden = true;
          }
          return;
        } finally {
          clearTimeout(waiting);
          mine.busy = "";
          if (dialog.open && dialog.isConnected) {
            close.disabled = cancel.disabled = false;
            cancel.textContent = t("关闭", "Close");
          }
        }
        if (result.ok) {
          clearCodexPlusExtensionReadmes();
          mine.loading = false;
          mine.loaded = codexPlusExtensionSources.community.loaded = false;
          codexPlusInventoryRequest = null;
          if (!dialog.open || !dialog.isConnected) codexPlusUserScriptsLoaded = false;
        }
        if (!dialog.open || !dialog.isConnected) return;
        const steps = result.steps.map((step) => `<li data-ok="${step.ok}"><strong>${message(step.step)}</strong>${step.output ? `<pre>${message(step.output)}</pre>` : ""}</li>`).join("");
        const log = steps ? `<details><summary>${t("发布记录", "Release log")}</summary><ol>${steps}</ol></details>` : "";
        if (!result.ok) {
          if (result.errorCode === "version_taken") taken = payload;
          output.innerHTML = taken === payload ? log : `<p role="alert">${message(result.error)}</p>${log}`;
          fieldset.disabled = false;
          submit.textContent = t("发布", "Publish");
          cancel.textContent = t("取消", "Cancel");
          validate();
          if (taken === payload) version.focus();
          else output.scrollIntoView({ block: "nearest" });
          return;
        }
        submit.hidden = true;
        cancel.textContent = t("完成", "Done");
        dialog.querySelector("h2").textContent = t("发布成功", "Published");
        body.innerHTML = `
          <strong>${escapeHtml(report.name)} v${escapeHtml(result.version)}</strong>
          <button type="button" class="codex-plus-extensions-detail-button" data-codex-publish-open>${escapeHtml(result.repo)}</button>
          <p>${t("社区市场可能需要最多 10 分钟显示新版本。", "It may take up to 10 minutes for the release to appear in the community marketplace.")}</p>
          <div class="codex-plus-publish-line">
            <button type="button" class="codex-plus-extensions-detail-button" data-codex-publish-copy="plaza">${t("复制拓展广场链接", "Copy marketplace link")}</button>
            <button type="button" class="codex-plus-extensions-detail-button" data-codex-publish-copy="install">${t("复制一键安装链接", "Copy install link")}</button>
            <button type="button" class="codex-plus-extensions-detail-button" data-codex-publish-copy="post">${t("复制发帖介绍", "Copy post")}</button>
          </div><p data-codex-publish-feedback role="status"></p>${log}`;
        body.querySelector("[data-codex-publish-open]").onclick = () => window.open(`https://github.com/${result.repo}`, "_blank", "noopener,noreferrer");
        const plaza = extensionWebPlazaUrl(result.repo);
        const install = extensionDeepLinkUrl(result.repo, { source: "publish" });
        const post = buildExtensionShareMarkdown({ ...report, repo: result.repo, version: result.version }, codexPlusUiIsEnglish());
        body.querySelectorAll("[data-codex-publish-copy]").forEach((button) => {
          button.onclick = async () => {
            const feedback = body.querySelector("[data-codex-publish-feedback]");
            try {
              await navigator.clipboard.writeText({ plaza, install, post }[button.dataset.codexPublishCopy]);
              feedback.textContent = t("已复制", "Copied");
            } catch (error) {
              feedback.textContent = error.message;
            }
          };
        });
        cancel.focus();
        await Promise.all([loadUserScripts(), loadCodexPlusPublished(true)]);
      };
    };
    body.onclick = (event) => {
      if (event.target.closest("[data-codex-publish-recheck]")) void check();
    };
    await check();
  }
