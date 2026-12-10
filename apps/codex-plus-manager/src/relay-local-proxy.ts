// 直连模式「需 Codex++」的判定：与后端写 config.toml 时强制把 base_url 换成本地代理的条件保持一致。
// 后端在 relay_config.rs `complete_relay_profile_config_with_proxy_port` 里，只要供应商开了
// 这些开关（模型路由、Web 搜索兼容、移除生图工具、独立会话模型改写等），就会把请求引到
// 127.0.0.1 的本地网关；界面此前只看协议和模型路由，把这类供应商当纯直连显示（issue #3359），
// 用户以为请求直达上游，实际仍经过 Codex++。
// 这里保持纯函数、不依赖 i18n 等带副作用别名的模块，便于 node --test 直接测。
import { isAggregateProfile } from "./aggregate-members.ts";
import type { RelayProfile } from "./app-types.ts";

type RelayModelRouteLike = { model: string; targetRelayId: string };

/** 有任何一条（模型名 + 目标供应商都非空的）模型路由时，请求要经本地代理分派。 */
export function profileHasModelRoutes(routes: RelayModelRouteLike[] | undefined): boolean {
  return (routes ?? []).some((route) => route.model.trim() !== "" && route.targetRelayId.trim() !== "");
}

export function profileRequiresLocalProxy(profile: RelayProfile): boolean {
  // 聚合供应商本来就走本地聚合代理。
  if (profile.relayMode === "aggregate" || profile.aggregate) return true;
  // 纯官方登录不经本地服务。
  if (profile.relayMode === "official" && !profile.officialMixApiKey) return false;
  // 非 Responses 上游需要本地协议转换。
  if (profile.protocol !== "responses") return true;
  if (profileHasModelRoutes(profile.modelRoutes)) return true;
  if (profile.relayMode === "pureApi" && profile.noAuth) return true;
  if (profile.webSearchHistoryCompat) return true;
  if (profile.localCompactionPromptAtEnd === true) return true;
  if (profile.stripImageGenerationTool === true) return true;
  if (profile.relayMode === "pureApi" && profile.pureApiImageGeneration === true) return true;
  if (profile.stripResponsesImageDetail === true) return true;
  if (profile.stripResponsesOutputEncryptedContent === true) return true;
  if (profile.imageCompress === true) return true;
  if (profile.zstdRequestCompression === true) return true;
  // 后台任务模型改写（auto_review）与严格 Responses 推理兼容都要过本地代理。
  if (profile.autoReviewModel?.trim()) return true;
  if (profile.strictResponsesReasoning === true) return true;
  // modelMetadata 给任一模型配了 codex_plus_reasoning_parameters（omit/passthrough）也要走本地代理。
  try {
    const metadata = JSON.parse(profile.modelMetadata || "{}") as Record<string, { codex_plus_reasoning_parameters?: unknown }>;
    if (Object.values(metadata).some((entry) => entry?.codex_plus_reasoning_parameters === "omit" || entry?.codex_plus_reasoning_parameters === "passthrough")) return true;
  } catch {
    // modelMetadata 不是合法 JSON 时按未配置处理，后端同样容错。
  }
  return false;
}

/** 聚合供应商判定（纯函数转发，供 relayProviderView 与后端共用）。 */
export function isAggregateRelayProfile(profile: Pick<RelayProfile, "relayMode" | "aggregate">): boolean {
  return isAggregateProfile(profile);
}

export type ProviderViewKind = "direct" | "routing" | "failover" | "modelAggregation";

/** 界面上的供应商视图分类：与 profileRequiresLocalProxy 保持同一套判定。 */
export function relayProviderView(profile: RelayProfile): ProviderViewKind {
  if (isAggregateRelayProfile(profile)) {
    return profile.aggregate?.modelAggregationEnabled === true ? "modelAggregation" : "failover";
  }
  return profileRequiresLocalProxy(profile) ? "routing" : "direct";
}
