export type SafetyLevel = "appearance" | "readonly" | "standard" | "elevated";

export type SafetyProfile = {
  level: SafetyLevel;
  label: string;
  summary: string;
};

export type StarterPackItem = {
  repo: string;
  label: string;
  note: string;
};

export type StarterPack = {
  id: string;
  title: string;
  tagline: string;
  badge: string;
  items: StarterPackItem[];
};

export type RemixResult = {
  id: string;
  key: string;
  name: string;
  sourceId: string;
  sourceName: string;
  sourceRepo: string;
  directory: string;
  prompt: string;
};

export type SafetyPermissionsLike = {
  backend?: string | null;
  dsh?: string | null;
  launchBefore?: string | null;
  launchAfter?: string | null;
  launchArgs?: string[];
  mcpServers?: string[];
  hooks?: unknown[];
  toolPipeline?: number;
  gatewayRequest?: number;
  gatewayResponse?: number;
  gatewayError?: number;
  gatewayReplaces?: string[];
  providers?: string[];
  tools?: string[];
  skills?: string[];
  agents?: string[];
  prompts?: string[];
  instructions?: boolean;
  replaces?: string[];
  managerReplaces?: string[];
  managerData?: string[];
  routes?: string[];
  preload?: string[];
  renderer?: string[];
};

export const WEB_PLAZA_BASE_URL = "https://codexpp.cc/extensions.html";

/** 构造可分享到社区/群聊的 Web 拓展广场链接。 */
export function extensionWebPlazaUrl(repo: string): string {
  return `${WEB_PLAZA_BASE_URL}?repo=${encodeURIComponent(repo.trim())}`;
}

/** 构造点击直接唤起 Codex++ 弹出权限确认框的一键安装深度链接。 */
export function extensionDeepLinkUrl(repo: string, options?: { id?: string; channel?: string; source?: string }): string {
  const params = new URLSearchParams();
  if (repo.trim()) params.set("repo", repo.trim());
  if (options?.id) params.set("id", options.id);
  if (options?.channel) params.set("channel", options.channel);
  params.set("source", options?.source ?? "share");
  return `codexplusplus://v1/extension/install?${params.toString()}`;
}

/** 构造发帖安利拓展用的 Markdown 卡片文案。 */
export function buildExtensionShareMarkdown(params: { name: string; repo: string; description?: string; version?: string }): string {
  const plazaUrl = extensionWebPlazaUrl(params.repo);
  const installUrl = extensionDeepLinkUrl(params.repo, { source: "markdown" });
  const title = params.version ? `${params.name} v${params.version}` : params.name;
  const desc = params.description?.trim() ? `\n> ${params.description.trim()}\n` : "\n";
  return [
    `### ${title}`,
    desc.trimEnd(),
    `- 拓展广场预览与介绍：${plazaUrl}`,
    `- Codex++ 一键安装：\`${installUrl}\``,
    `- 源码仓库：https://github.com/${params.repo}`,
  ].filter(Boolean).join("\n");
}

/** 结合后端返回的 safetyProfile 或权限清单计算前端安全体检分级（兼容旧缓存）。 */
export function resolveSafetyProfile(permissions?: SafetyPermissionsLike | null, serverProfile?: SafetyProfile | null): SafetyProfile {
  if (serverProfile && serverProfile.level && serverProfile.label) {
    return serverProfile;
  }
  const p = permissions;
  if (!p) {
    return {
      level: "appearance",
      label: "仅改外观",
      summary: "仅在界面运行脚本或样式，不启动后台、不接管模型请求、不调用本地接口",
    };
  }
  const elevated = Boolean(
    p.backend || p.dsh || p.launchBefore || p.launchAfter
    || p.mcpServers?.length || p.hooks?.length || p.toolPipeline
    || p.gatewayRequest || p.gatewayResponse || p.gatewayError
    || p.gatewayReplaces?.length || p.providers?.length,
  );
  if (elevated) {
    return {
      level: "elevated",
      label: "高权限",
      summary: "含后台进程、钩子、MCP 或模型请求改写能力，请确认信任作者后再安装",
    };
  }
  const standard = Boolean(
    p.tools?.length || p.launchArgs?.length || p.instructions
    || p.skills?.length || p.agents?.length || p.prompts?.length
    || p.replaces?.length || p.managerReplaces?.length || p.preload?.length,
  );
  if (standard) {
    return {
      level: "standard",
      label: "工作流增强",
      summary: "扩展 Codex 技能、指令、工具或页面早期脚本，不启动常驻后台或改写网关流量",
    };
  }
  if (p.routes?.length || p.managerData?.length) {
    return {
      level: "readonly",
      label: "只读本地",
      summary: "仅在界面运行并读取 Codex++ 白名单本地只读数据，不改写请求或启动后台进程",
    };
  }
  return {
    level: "appearance",
    label: "仅改外观",
    summary: "仅在界面运行脚本或样式，不启动后台、不接管模型请求、不调用本地接口",
  };
}

export function safetyTone(level: SafetyLevel): "ok" | "neutral" | "warn" {
  if (level === "appearance" || level === "readonly") return "ok";
  if (level === "elevated") return "warn";
  return "neutral";
}

/**
 * 精选场景装机包（Starter Packs）：让新用户一眼看懂「万物皆拓展」能怎么玩，
 * 点击任意拓展依然走完整 prepare → 权限确认框流程，不绕过安全确认。
 */
export const BUILTIN_STARTER_PACKS: StarterPack[] = [
  {
    id: "monitor-pack",
    title: "省钱与用量监控包",
    tagline: "状态栏看吞吐与缓存、各家 Coding Plan 额度直出、自动给历史图片瘦身",
    badge: "省钱监控",
    items: [
      { repo: "YOUIMARK/codexpp-usage-statusline", label: "用量状态栏", note: "输入框下看速度、缓存命中率与上下文占用" },
      { repo: "sekiwhat/codexpp-glm-coding-quota", label: "GLM 额度条", note: "实时显示 GLM Coding Plan 5h 与周余量" },
      { repo: "Bblueye/codexpp-qwen-usage-dashboard", label: "百炼 Qwen 用量", note: "侧栏直看阿里云百炼 Token Plan 余量与趋势" },
      { repo: "littlewells/codexpp-session-image-slimmer", label: "历史图片瘦身", note: "压缩旧回合图片，降低上下文和请求体积" },
    ],
  },
  {
    id: "visual-pack",
    title: "颜控与桌宠氛围包",
    tagline: "彩虹进度条、流光活动标题、动态壁纸和每次请求夹米饭的桌宠",
    badge: "视觉美学",
    items: [
      { repo: "BigPizzaV3/codexpp-rainbow-context-bar", label: "彩虹上下文条", note: "上下文圆环升级为彩虹渐变进度条" },
      { repo: "BigPizzaV3/codexpp-rainbow-sidebar-active", label: "运行态彩虹标题", note: "正在思考的会话标题自动流光提示" },
      { repo: "BigPizzaV3/codexpp-rice-maid-pet", label: "干饭桌宠", note: "每次模型请求夹一口白米饭，可拖动喂饭" },
      { repo: "luojinghao/codex-live-wallpaper", label: "动态壁纸", note: "支持多源与本地视频的动态背景" },
    ],
  },
  {
    id: "workflow-pack",
    title: "高频提效工作流包",
    tagline: "框选截图直进草稿、快捷选 MCP/Skill、空回复自动续写、完成提醒",
    badge: "效率工作流",
    items: [
      { repo: "fgyuuang/codexpp-composer-screen-capture", label: "聊天框选截图", note: "输入区直接框选桌面截图并插入草稿" },
      { repo: "MRLEILOVE/codex-quick-picker", label: "MCP / Skill 速选", note: "快速切换和检索常用 MCP 与技能" },
      { repo: "Benccol062/codex-empty-reply-guard", label: "空回复自动续写", note: "检测静默空回复并自动补发续写" },
      { repo: "BigPizzaV3/codexpp-request-toasts", label: "请求完成提示", note: "右下角浮层显示模型、耗时、Token 与成败" },
    ],
  },
];
