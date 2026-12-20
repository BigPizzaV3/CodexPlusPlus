export type ManagerNavigationIntent = {
  page: "settings" | "enhance" | "pluginMarket" | "weixin" | "sessions" | "multiLaunch" | "userScripts";
  /** 旧版悬浮球 / Codex 设置页发出的分节（stepwise / dictation）；管理器忽略它，服务配置在 Codex 里编辑。 */
  section?: string;
};

export function managerNavigationDestination(intent: ManagerNavigationIntent): {
  route: ManagerNavigationIntent["page"] | "gateway";
  publishId?: string;
} {
  if ((intent.page === "settings" || intent.page === "enhance") && intent.section === "webSearch") return { route: "gateway" };
  if (intent.page === "userScripts") {
    return intent.section?.startsWith("publish:")
      ? { route: "userScripts", publishId: intent.section.slice("publish:".length) }
      : { route: "userScripts" };
  }
  if (intent.page === "pluginMarket") return { route: "pluginMarket" };
  // Codex 里「微信连接」页的「在 Codex++ 管理工具里打开更多设置」。
  if (intent.page === "weixin") return { route: "weixin" };
  // 旧版悬浮球发出的 settings + section 仍落到增强页（那里提示服务配置在 Codex 里改）。
  return { route: intent.section ? "enhance" : intent.page };
}
