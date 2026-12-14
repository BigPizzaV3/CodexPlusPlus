import type { UserScriptInventory } from "./app-types";

export type LocalExtension = NonNullable<UserScriptInventory["scripts"]>[number];
export type ExtensionListing = {
  id?: string | null;
  repo: string;
  author?: string;
  icon?: string;
  preview?: string;
  screenshots?: string[];
  version?: string | null;
  description: string;
};

// 仓库名不区分大小写；同 id 不同仓库不能共享开关、配置或删除操作。
export function installedExtensions(scripts: LocalExtension[]) {
  const byRepository = new Map<string, LocalExtension[]>();
  const byMarketId = new Map<string, LocalExtension>();
  for (const script of scripts) {
    if (script.source !== "user") continue;
    if (script.market_id) byMarketId.set(script.market_id, script);
    const repo = script.package?.repo?.toLowerCase();
    if (repo && script.key === `user:${script.package!.id}`) byRepository.set(repo, [...(byRepository.get(repo) ?? []), script]);
  }
  return {
    byMarketId,
    forPackage({ id, repo }: Pick<ExtensionListing, "id" | "repo">) {
      const matches = byRepository.get(repo.toLowerCase());
      if (!matches) return;
      return id ? matches.find((script) => script.package!.id === id) : matches.length === 1 ? matches[0] : undefined;
    },
  };
}

export function extensionImages(...sources: Array<{ preview?: string; screenshots?: string[] } | null | undefined>) {
  return [...new Set(sources.flatMap((source) => source ? [source.preview, ...(source.screenshots ?? [])] : [])
    .filter((image): image is string => !!image && /^(codexpp-preview:|https:\/\/|data:image\/(?:png|jpe?g|webp|gif|svg\+xml|avif);base64,)/i.test(image)))];
}

export type SafetyLevel = "appearance" | "readonly" | "standard" | "elevated";

export type SafetyProfile = {
  level: SafetyLevel;
  label: string;
  summary: string;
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

export const AUTO_COVER_PALETTE_COUNT = 8;

/** 根据名称或仓库稳定映射到 0..7 的自动封面配色槽位，保证同一拓展在各处配色一致。 */
export function autoCoverPalette(seed: string): number {
  const input = seed.trim().toLowerCase() || "codex++";
  let hash = 2166136261;
  for (let index = 0; index < input.length; index += 1) {
    hash ^= input.charCodeAt(index);
    hash = Math.imul(hash, 16777619);
  }
  return (hash >>> 0) % AUTO_COVER_PALETTE_COUNT;
}

/** 拆出自动封面展示用的角标（作者/命名空间）与短标识，避免与卡片主体标题重复。 */
export function formatAutoCoverLabels(subtitle: string, name: string): { eyebrow: string; slug: string } {
  const raw = subtitle.trim();
  const normalizedName = name.trim().toLowerCase();
  if (raw && raw.includes("/") && !raw.includes(" ")) {
    const [owner, ...rest] = raw.split("/");
    const repo = rest.join("/").trim();
    if (owner && repo) {
      return { eyebrow: `@${owner}`, slug: repo };
    }
  }
  if (raw && raw.toLowerCase() !== normalizedName) {
    return { eyebrow: "Codex++", slug: raw };
  }
  return { eyebrow: "Codex++", slug: "extension" };
}
