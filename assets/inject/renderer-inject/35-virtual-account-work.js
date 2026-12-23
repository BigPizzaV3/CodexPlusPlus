  /**
   * 虚拟账号（「解锁更多入口」）下收起「聊天」入口，固定用「工作」（#3904）。
   *
   * 「聊天」要真实 ChatGPT 账号，虚拟账号一发消息就报错。Codex 没有能单独关掉聊天的开关：
   * 关掉聊天能力会连带收起「图像」等入口，「只用工作模式」的权限只认团队套餐。所以这里藏掉首页的
   * 「聊天 / 工作」切换和右上角的「临时聊天」按钮，用快捷键进了聊天时替用户退回「工作」。
   * （Dot 入口由兼容服务的账号信息关掉，不在这里。）
   *
   * 只对身份为 acc-local 的客户端生效；关掉「解锁更多入口」或换成真实账号后原样回来。
   */
  const codexPlusVirtualAccountAttribute = "data-codex-plus-virtual-account";
  const codexPlusTemporaryChatAttribute = "data-codex-plus-temporary-chat";
  // 首页顶部的切换：一条底色 + 滑块 + 两个带 aria-pressed 的按钮。类名是 Codex 的主题变量名，不是每次构建都变的哈希。
  const codexPlusHomeModeToggleSelector = '[role="group"]:has(> .bg-background-mode-toggle-track):has(> button[aria-pressed] + button[aria-pressed])';
  const codexPlusPageActionsSelector = "[data-app-shell-floating-page-actions]";
  const codexPlusChatEntryWatched = new WeakSet();

  /** 沿 React 组件往上找第一个满足条件的，返回它的属性；不靠按钮文字（界面语言会变）。认不出来返回 null。 */
  function codexPlusReactOwnerProps(element, maxDepth, matches) {
    const key = Object.keys(element).find((name) => name.startsWith("__reactFiber$"));
    let fiber = key ? element[key] : null;
    for (let depth = 0; fiber && depth < maxDepth; depth += 1, fiber = fiber.return) {
      const props = fiber.memoizedProps;
      if (props && matches(props, fiber.type)) return props;
    }
    return null;
  }

  function codexPlusHomeModeControl(group) {
    return codexPlusReactOwnerProps(group, 6, (props) =>
      (props.value === "chat" || props.value === "work") && typeof props.onValueChange === "function");
  }

  /** 「临时聊天」按钮的组件：只收 active / onClick，源码里引用 turnOffTemporaryChat 这条文案。 */
  function codexPlusTemporaryChatControl(button) {
    return codexPlusReactOwnerProps(button, 12, (props, type) =>
      typeof type === "function" && typeof props.onClick === "function" &&
      Function.prototype.toString.call(type).includes("turnOffTemporaryChat"));
  }

  // 入口藏了，快捷键仍能进「聊天」：盯着按钮的状态，进去就换回来。
  function codexPlusWatchChatEntry(element, attribute) {
    if (codexPlusChatEntryWatched.has(element) || typeof MutationObserver !== "function") return;
    codexPlusChatEntryWatched.add(element);
    new MutationObserver(() => runScanStep(codexPlusKeepVirtualAccountInWork))
      .observe(element, { subtree: true, attributes: true, attributeFilter: [attribute] });
  }

  function codexPlusKeepVirtualAccountInWork() {
    const active = codexPlusStatsigVirtualAccountWorkLocalActive();
    document.documentElement?.toggleAttribute(codexPlusVirtualAccountAttribute, active);
    if (!active) return;
    for (const button of document.querySelectorAll(`${codexPlusPageActionsSelector} button[aria-label]`)) {
      const control = codexPlusTemporaryChatControl(button);
      if (!control) continue;
      button.setAttribute(codexPlusTemporaryChatAttribute, "");
      codexPlusWatchChatEntry(button, "aria-label");
      if (control.active === true) control.onClick();
    }
    for (const group of document.querySelectorAll(codexPlusHomeModeToggleSelector)) {
      codexPlusWatchChatEntry(group, "aria-pressed");
      const control = codexPlusHomeModeControl(group);
      if (control?.value === "chat" && control.disabled !== true) control.onValueChange("work");
    }
  }
