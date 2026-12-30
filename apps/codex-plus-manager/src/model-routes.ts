export type RelayModelRoute = {
  model: string;
  targetRelayId: string;
  targetModel: string;
};

export type RelayModelRouteProfile = {
  id: string;
  name: string;
  baseUrl: string;
  apiKey: string;
  protocol: "responses" | "chatCompletions" | "anthropicMessages" | "gemini";
  relayMode: "official" | "mixedApi" | "pureApi" | "aggregate";
  officialMixApiKey: boolean;
  noAuth?: boolean;
  webSearchHistoryCompat?: boolean;
  localCompactionPromptAtEnd?: boolean;
  strictResponsesReasoning?: boolean;
  stripImageGenerationTool?: boolean;
  stripResponsesImageDetail?: boolean;
  stripResponsesOutputEncryptedContent?: boolean;
  imageCompress?: import("./compat-toggle-options").ImageCompression;
  zstdRequestCompression?: boolean;
  pureApiImageGeneration?: boolean;
  modelMetadata?: string;
  modelVlm?: string;
  autoReviewModel?: string;
  modelRoutes?: RelayModelRoute[];
};

export type RelayModelRouteSettings = {
  relayProfilesEnabled: boolean;
  enhancementsEnabled: boolean;
  activeRelayId: string;
  relayProfiles: RelayModelRouteProfile[];
};

export const PROTOCOL_PROXY_BASE_URL = "http://127.0.0.1:57321/v1";
export const NO_AUTH_PROXY_BEARER_TOKEN = "codex-plus-no-auth";

// 独立代理保存在后端 sidecar；前端只缓存是否启用，不把地址/凭据写入供应商快照。
const independentProxyProfiles = new Set<string>();

export function setIndependentProxyConfigured(profileId: string, configured: boolean): void {
  if (configured) independentProxyProfiles.add(profileId);
  else independentProxyProfiles.delete(profileId);
}

export function independentProxyEnabled(
  profile: Pick<RelayModelRouteProfile, "relayMode" | "officialMixApiKey"> & { id?: string },
): boolean {
  return !!profile.id && independentProxyProfiles.has(profile.id)
    && (profile.relayMode !== "official" || profile.officialMixApiKey);
}

export type RelayModelRouteIssue = {
  kind: "incomplete" | "duplicate" | "self" | "missingTarget" | "aggregateTarget" | "targetProtocol" | "targetCredentials";
  model: string;
  sourceRelayId: string;
};

export function normalizeRelayModelRoutes(routes: RelayModelRoute[] | undefined): RelayModelRoute[] {
  if (!Array.isArray(routes)) return [];
  return routes.map((route) => ({
    model: typeof route?.model === "string" ? route.model : "",
    targetRelayId: typeof route?.targetRelayId === "string" ? route.targetRelayId : "",
    targetModel: typeof route?.targetModel === "string" ? route.targetModel : "",
  }));
}

export function findRelayModelRouteIssue(
  sources: RelayModelRouteProfile[],
  allProfiles: RelayModelRouteProfile[],
): RelayModelRouteIssue | null {
  for (const source of sources) {
    if (source.relayMode === "aggregate") continue;
    const seenModels = new Set<string>();
    for (const route of normalizeRelayModelRoutes(source.modelRoutes)) {
      const model = route.model.trim();
      const targetRelayId = route.targetRelayId.trim();
      if (!model || !targetRelayId) return { kind: "incomplete", model, sourceRelayId: source.id };
      if (seenModels.has(model)) return { kind: "duplicate", model, sourceRelayId: source.id };
      seenModels.add(model);
      if (targetRelayId === source.id) return { kind: "self", model, sourceRelayId: source.id };
      const target = allProfiles.find((candidate) => candidate.id === targetRelayId);
      if (!target) return { kind: "missingTarget", model, sourceRelayId: source.id };
      if (target.relayMode === "aggregate") return { kind: "aggregateTarget", model, sourceRelayId: source.id };
      if (target.protocol !== "responses") return { kind: "targetProtocol", model, sourceRelayId: source.id };
      const targetHasApiCredentials =
        !(target.relayMode === "official" && !target.officialMixApiKey)
        && Boolean(
          target.baseUrl.trim()
          && (target.apiKey.trim() || (target.relayMode === "pureApi" && target.noAuth)),
        );
      if (!targetHasApiCredentials) return { kind: "targetCredentials", model, sourceRelayId: source.id };
    }
  }
  return null;
}

export function webSearchHistoryCompatEnabled(
  profile: Pick<RelayModelRouteProfile, "protocol" | "relayMode" | "officialMixApiKey" | "webSearchHistoryCompat">,
): boolean {
  return profile.webSearchHistoryCompat === true
    && profile.protocol === "responses"
    && profile.relayMode !== "aggregate"
    && (profile.relayMode !== "official" || profile.officialMixApiKey);
}

export function localCompactionPromptAtEndEnabled(
  profile: Pick<RelayModelRouteProfile, "protocol" | "relayMode" | "officialMixApiKey" | "localCompactionPromptAtEnd">,
): boolean {
  return profile.localCompactionPromptAtEnd === true
    && (profile.protocol === "responses" || profile.protocol === "chatCompletions")
    && profile.relayMode !== "aggregate"
    && (profile.relayMode !== "official" || profile.officialMixApiKey);
}

/** #228：转发前移除托管生图工具，只对第三方 Responses 上游生效，且要走本地代理。 */
export function stripImageGenerationToolEnabled(
  profile: Pick<RelayModelRouteProfile, "protocol" | "relayMode" | "officialMixApiKey" | "stripImageGenerationTool">,
): boolean {
  return profile.stripImageGenerationTool === true
    && profile.protocol === "responses"
    && profile.relayMode !== "aggregate"
    && (profile.relayMode !== "official" || profile.officialMixApiKey);
}

/** #2870：转发前移除 Responses 图片 `detail`，只对第三方 Responses 上游生效，且要走本地代理。 */
export function stripResponsesImageDetailEnabled(
  profile: Pick<RelayModelRouteProfile, "protocol" | "relayMode" | "officialMixApiKey" | "stripResponsesImageDetail">,
): boolean {
  return profile.stripResponsesImageDetail === true
    && profile.protocol === "responses"
    && profile.relayMode !== "aggregate"
    && (profile.relayMode !== "official" || profile.officialMixApiKey);
}

/** 转发前移除 Responses 顶层 `include` 里的 `output.encrypted_content`，只对第三方 Responses 上游生效。 */
export function stripResponsesOutputEncryptedContentEnabled(
  profile: Pick<RelayModelRouteProfile, "protocol" | "relayMode" | "officialMixApiKey" | "stripResponsesOutputEncryptedContent">,
): boolean {
  return profile.stripResponsesOutputEncryptedContent === true
    && profile.protocol === "responses"
    && profile.relayMode !== "aggregate"
    && (profile.relayMode !== "official" || profile.officialMixApiKey);
}

/** 任一模型启用剥离或识图，整个供应商都需要经本地代理，以便运行时按模型处理。 */
export function imagePreprocessingEnabled(
  profile: Pick<RelayModelRouteProfile, "relayMode" | "officialMixApiKey" | "modelVlm">,
): boolean {
  if (!profile.modelVlm || profile.relayMode === "aggregate"
    || (profile.relayMode === "official" && !profile.officialMixApiKey)) return false;
  try {
    const modes: unknown = JSON.parse(profile.modelVlm);
    return !!modes && typeof modes === "object" && !Array.isArray(modes)
      && Object.entries(modes).some(([model, mode]) => model.trim() && (mode === "strip" || mode === "vlm"));
  } catch {
    return false;
  }
}

/** 大图压缩：超过阈值的 base64 图片缩放转 JPEG；不限协议，聚合与官方直连不处理。 */
export function imageCompressEnabled(
  profile: Pick<RelayModelRouteProfile, "relayMode" | "officialMixApiKey" | "imageCompress" | "protocol">,
): boolean {
  return (profile.imageCompress === true || (profile.imageCompress === "history" && profile.protocol === "responses"))
    && profile.relayMode !== "aggregate"
    && (profile.relayMode !== "official" || profile.officialMixApiKey);
}

/** 上游 Zstd 请求体压缩（#3578）：转发 HTTP JSON 请求体前以 Zstd 无损压缩；聚合与官方直连不处理。 */
export function zstdRequestCompressionEnabled(
  profile: Pick<RelayModelRouteProfile, "relayMode" | "officialMixApiKey" | "zstdRequestCompression">,
): boolean {
  return profile.zstdRequestCompression === true
    && profile.relayMode !== "aggregate"
    && (profile.relayMode !== "official" || profile.officialMixApiKey);
}

/** #1433：纯 API 下让 Codex 注册原生生图工具，生图请求要经本地代理转给供应商。 */
export function pureApiImageGenerationEnabled(
  profile: Pick<RelayModelRouteProfile, "relayMode" | "pureApiImageGeneration">,
): boolean {
  return profile.pureApiImageGeneration === true && profile.relayMode === "pureApi";
}

/** 生成配置、修改现有配置和判断是否需要启动本地服务时，共用相同的转发开关。 */
export function requiresLocalForwarding(
  profile: Omit<RelayModelRouteProfile, "name" | "baseUrl" | "apiKey">,
): boolean {
  return independentProxyEnabled(profile)
    || webSearchHistoryCompatEnabled(profile)
    || localCompactionPromptAtEndEnabled(profile)
    || requestCompatibilityEnabled(profile)
    || stripImageGenerationToolEnabled(profile)
    || stripResponsesImageDetailEnabled(profile)
    || stripResponsesOutputEncryptedContentEnabled(profile)
    || imagePreprocessingEnabled(profile)
    || imageCompressEnabled(profile)
    || zstdRequestCompressionEnabled(profile)
    || pureApiImageGenerationEnabled(profile);
}

export function settingsRequireLocalHelper(settings: RelayModelRouteSettings): boolean {
  if (settings.enhancementsEnabled) return true;
  const active = settings.relayProfiles.find((profile) => profile.id === settings.activeRelayId)
    ?? settings.relayProfiles[0];
  if (!active) return false;
  return active.relayMode === "aggregate"
    // 与后端 requires_protocol_proxy_conversion 一致：Chat、Anthropic、Gemini 都要经本地代理转换。
    || active.protocol === "chatCompletions"
    || active.protocol === "anthropicMessages"
    || active.protocol === "gemini"
    || (active.relayMode === "pureApi" && active.noAuth === true)
    || (active.relayMode === "official" && active.officialMixApiKey)
    // 与后端 rewrites_auto_review_model 一致：自动审批模型要经本地代理改写。
    || ((active.relayMode !== "official" || active.officialMixApiKey) && Boolean(active.autoReviewModel?.trim()))
    || requiresLocalForwarding(active)
    || normalizeRelayModelRoutes(active.modelRoutes).some(
      (route) => Boolean(route.model.trim() && route.targetRelayId.trim()),
    );
}

export function requestCompatibilityEnabled(profile: Pick<RelayModelRouteProfile, "protocol" | "relayMode" | "officialMixApiKey" | "strictResponsesReasoning" | "modelMetadata">): boolean {
  if (profile.relayMode === "official" && !profile.officialMixApiKey) return false;
  if (profile.protocol === "responses" && profile.strictResponsesReasoning === true) return true;
  if (!profile.modelMetadata?.includes("codex_plus_reasoning_parameters")) return false;
  try {
    const map: unknown = JSON.parse(profile.modelMetadata);
    return !!map && typeof map === "object" && !Array.isArray(map) && Object.values(map).some((entry) =>
      entry && typeof entry === "object" && ["omit", "passthrough"].includes(entry.codex_plus_reasoning_parameters));
  } catch { return false; }
}

export function modelRouteSaveRequiresRestart(
  current: RelayModelRouteSettings,
  proposed: RelayModelRouteSettings,
  activeLiveBaseUrl: string,
): boolean {
  if (!proposed.relayProfilesEnabled) return false;
  if (!settingsRequireLocalHelper(proposed)) return false;
  const currentRequiresHelper = settingsRequireLocalHelper(current);
  // Persisted enhancement/protocol settings do not prove the already-running helper is healthy.
  // The first helper-dependent configuration therefore always uses the restart transaction.
  if (!currentRequiresHelper) return true;
  return activeLiveBaseUrl.trim() !== PROTOCOL_PROXY_BASE_URL;
}
