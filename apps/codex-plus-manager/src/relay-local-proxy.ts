// 直连模式「需 Codex++」的判定：与后端写 config.toml 时强制把 base_url 换成本地代理的条件保持一致。
// 后端在 relay_config.rs `complete_relay_profile_config_with_proxy_port` 里，只要供应商开了
// 这些开关（模型路由、Web 搜索兼容、移除生图工具、独立会话模型改写等），就会把请求引到
// 127.0.0.1 的本地网关；界面此前只看协议和模型路由，把这类供应商当纯直连显示（issue #3359），
// 用户以为请求直达上游，实际仍经过 Codex++。
// 这里保持纯函数、不依赖 i18n 等带副作用别名的模块，便于 node --test 直接测。
import { isAggregateProfile } from "./aggregate-members.ts";
import type { RelayProfile } from "./app-types.ts";
import { imagePreprocessingEnabled } from "./model-routes.ts";

type RelayModelRouteLike = { model: string; targetRelayId: string };

/** 有任何一条（模型名 + 目标供应商都非空的）模型路由时，请求要经本地代理分派。 */
export function profileHasModelRoutes(routes: RelayModelRouteLike[] | undefined): boolean {
  return (routes ?? []).some((route) => route.model.trim() !== "" && route.targetRelayId.trim() !== "");
}

export function localProxyReasons(profile: RelayProfile, legacyProxy = false): string[] {
  // 聚合供应商本来就走本地聚合代理。
  if (isAggregateRelayProfile(profile)) return ["聚合供应商"];
  // 纯官方登录不经本地服务。
  if (profile.relayMode === "official" && !profile.officialMixApiKey) return [];
  const reasons: string[] = [];
  if (legacyProxy) reasons.push("旧版独立代理");
  // 即使 custom 表中保留上游地址，OpenAI 会话身份也会通过根级 openai_base_url 转发。
  if (profile.sessionProvider === "openai") reasons.push("OpenAI 会话身份");
  // 非 Responses 上游需要本地协议转换。
  if (profile.protocol !== "responses") reasons.push("协议转换");
  if (profileHasModelRoutes(profile.modelRoutes)) reasons.push("模型路由");
  if (profile.relayMode === "pureApi" && profile.noAuth) reasons.push("免 Key 转发");
  if (profile.webSearchHistoryCompat) reasons.push("联网搜索历史兼容");
  if (profile.localCompactionPromptAtEnd === true) reasons.push("压缩提示词后置");
  if (profile.stripImageGenerationTool === true) reasons.push("移除生图工具");
  if (profile.relayMode === "pureApi" && profile.pureApiImageGeneration === true) reasons.push("纯 API 原生生图");
  if (profile.stripResponsesImageDetail === true) reasons.push("移除图片 detail");
  if (profile.stripResponsesOutputEncryptedContent === true) reasons.push("移除 encrypted_content");
  if (imagePreprocessingEnabled(profile)) reasons.push("图片处理");
  if (profile.imageCompress === true || (profile.imageCompress === "history" && profile.protocol === "responses")) reasons.push("大图压缩");
  if (profile.zstdRequestCompression === true) reasons.push("Zstd 请求体压缩");
  // 后台任务模型改写（auto_review）与严格 Responses 推理兼容都要过本地代理。
  if (profile.autoReviewModel?.trim()) reasons.push("自动审批模型");
  if (profile.strictResponsesReasoning === true) reasons.push("严格推理兼容");
  // modelMetadata 给任一模型配了 codex_plus_reasoning_parameters（omit/passthrough）也要走本地代理。
  if (!profile.modelMetadata?.includes("codex_plus_reasoning_parameters")) return reasons;
  try {
    const metadata = JSON.parse(profile.modelMetadata || "{}") as Record<string, { codex_plus_reasoning_parameters?: unknown }>;
    if (Object.values(metadata).some((entry) => entry?.codex_plus_reasoning_parameters === "omit" || entry?.codex_plus_reasoning_parameters === "passthrough")) reasons.push("逐模型推理参数");
  } catch {
    // modelMetadata 不是合法 JSON 时按未配置处理，后端同样容错。
  }
  return reasons;
}

export function profileRequiresLocalProxy(profile: RelayProfile): boolean {
  return localProxyReasons(profile).length > 0;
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
