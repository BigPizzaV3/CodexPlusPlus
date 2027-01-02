/** 网关模式的前端数据模型：与 `codex_plus_core::gateway` 的序列化结构一一对应，外加表单转换。
 *
 * 网关模式与直连模式完全独立：共享供应商、模型组只属于网关；所有接入的 Agent 共用整个池。
 * 模型名三种写法：裸模型名（池里提供它的供应商依次尝试）、`<供应商 id>/<模型>`、`group/<组 id>`。
 */
import { t, tf } from "./i18n.ts";
import { PRESETS, type ProviderPreset } from "./presets.ts";
import { imageCompressionForProtocol } from "./compat-toggle-options.ts";
import { modelSlugFromRowName } from "./model-metadata.ts";
import { normalizeSubscriptionPolicy, type SubscriptionPolicy, type SubscriptionPolicyInput } from "./subscription-policy.ts";
import { providerHeaderInputs, providerHeaderRows, providerHeadersValidationMessage, type ProviderHeaderRow, type ProviderHeaderView } from "./relay-headers.ts";

/** 内置三个之外，通用 Agent 的 id 由后端的规格表决定（如 "opencode"）。 */
export type GatewayAgentId = "codex" | "claude" | "grok" | (string & {});
export type UnknownModelPolicy = "mapToDefault" | "passthrough";
export type KeyRotationMode = "sticky" | "roundRobin";
export type GroupMode = "inOrder" | "rotate" | "weighted" | "usage" | "fast" | "manual";
/** 同一会话在组里固定用哪个成员：缓存有效期内（默认）/ 整个会话 / 不固定。 */
export type GroupSticky = "cache" | "session" | "sessionPersistent" | "sessionPersistentLong" | "off";

export type ClaudeRoleModels = { opus: string; sonnet: string; haiku: string; subagent: string };

export type DefaultModelSelection = { providerId: string; upstreamModel: string; providerSource: string; providerRemoved?: boolean };
export type NativeModelDefault = DefaultModelSelection & { credentialId?: string };

export type MemoryTarget =
  | ({ kind: "provider"; reselect?: boolean } & DefaultModelSelection)
  | { kind: "group" | "auto" };

export type AgentBinding = {
  enabled: boolean;
  officialContextPreset?: number;
  subscriptionResetPriority?: boolean;
  model: string;
  defaultModelSelection?: DefaultModelSelection | null;
  nativeModelDefaults?: Record<string, NativeModelDefault>;
  extraModels: string[];
  claudeRoles: ClaudeRoleModels;
  unknownModel: UnknownModelPolicy;
  /** 审批模型（#2703，Codex 用）：codex-auto-review 改发到这个模型；空或没有是不单独指定（旧版后端没有）。 */
  autoReviewModel?: string;
  /** 起名模型（Codex 用）：Codex 给会话起名的请求改发到这个模型；空或没有是不改（旧版后端没有）。 */
  titleModel?: string;
  /** 压缩模型（#3142，Codex 用）：上下文压缩请求改发到这个模型；空或没有是跟随当前模型（旧版后端没有）。 */
  compactionModel?: string;
  /** 改发到压缩模型时用的推理强度；空或没有是沿用原请求。 */
  compactionReasoningEffort?: string;
  /** 记忆提取模型（#3718，Codex 用）：写入 `[memories].extract_model = "cpx-memory/extract"` 并严格路由到指定供应商/模型；空或没有是不单独指定。 */
  memoryExtractModel?: string;
  memoryExtractTarget?: MemoryTarget;
  /** 记忆整合模型（#3718，Codex 用）：写入 `[memories].consolidation_model = "cpx-memory/consolidation"` 并严格路由到指定供应商/模型；空或没有是不单独指定。 */
  memoryConsolidationModel?: string;
  memoryConsolidationTarget?: MemoryTarget;
  contextWindow?: number | null;
  claudeEnableEffort: boolean;
  claudeModelPicker?: boolean;
  claudeAutoModeModel?: string;
  claudeAutoModeTarget?: MemoryTarget;
  /** 这个 Agent 不用的池内供应商（「挑选」里取消勾选的）。 */
  poolExclude?: string[];
  /** 往池里添加供应商时默认也给它用（旧版后端没有这个字段，视为开）。 */
  autoJoinProviders?: boolean;
  token: string;
  restore?: { claudePreviousProviderId?: string; appliedPort?: number | null };
};

export type GatewaySettings = {
  version: number;
  bindings: Partial<Record<GatewayAgentId, AgentBinding>>;
  keyPolicy: { mode: KeyRotationMode; disableOnAuthError?: boolean };
  restoreOnExit: boolean;
  /** 左键点托盘图标弹出快捷面板（旧版后端没有这个字段，视为开）。 */
  trayPanel?: boolean;
  /** 多家都有的模型额外列一份「自动」（按顺序在各家之间切换）。默认关。 */
  autoModels?: boolean;
  /** 所有 Agent 共用一套路由组，关闭后恢复按 Agent 的独立组。 */
  unifiedRouting?: boolean;
  /** 自动组上已保存的自定义设置（键是小写模型名）；仅在后端有保存记录时出现。 */
  autoGroups?: Record<string, { memberOrder?: string[] }>;
  /** 多家都有的模型在 Codex 里名字后面带不带「（供应商）」（旧版后端没有，视为带）。 */
  modelSuffix?: boolean;
  /** 发现本机已登录的订阅账号，供应商页提示导入（旧版后端没有，视为关）。 */
  localLoginDiscovery?: boolean;
  /** Codex 与 Codex++ 之间用 Responses WebSocket（默认关，走 HTTP/SSE）。 */
  responsesWebsocket?: boolean;
  /** 模型收藏（管理器模型下拉里的星标），Codex 的选择器里也显示。 */
  favoriteModels?: string[];
  /** 各 Agent 的生图模型（键是 Agent id）：没有或空是自动，`off` 是关闭，其余是 `<供应商 id>/<模型>`。 */
  imageModels?: Record<string, string>;
  /** 生图结果只给链接时原样转发、不下载成图片数据的 Agent（默认都转）。 */
  imageKeepUrls?: string[];
  /** 模型下拉里不列自带模型的 Agent（默认都列）。 */
  hideOwnModels?: string[];
  /** 子智能体按 Codex 实际请求的模型发送，不继承父回合身份（默认关）。 */
  subagentModelFollowRequest?: boolean;
  /** 按子请求的模型发送时，优先沿用明确的父供应商（默认关）。 */
  subagentPreferParentProvider?: boolean;
  /** 敏感数据脱敏与还原配置（#3181）。 */
  redaction?: {
    enabled?: boolean;
    builtinPatterns?: boolean;
    rules?: Array<{ id: string; name: string; pattern: string; isRegex?: boolean; enabled?: boolean }>;
  };
  /** 多智能体 Coordinator/Worker/Reviewer 角色模型组，默认关闭。 */
  multiAgentRouting?: {
    enabled: boolean;
    routeCodexCliTasks: boolean;
    coordinatorGroup: string;
    workerGroup: string;
    reviewerGroup: string;
  };
  /** 请求报文抓包与重放开关（默认关闭）。 */
  bodyCapture?: boolean;
  /** 动态路由（规则路由与可选意图分类）。 */
  dynamicRouting?: {
    enabled?: boolean;
    rules?: unknown[];
    intent?: unknown;
  };
  proxyProfiles?: GatewayProxyProfile[];
  showProxyMiddleware?: boolean;
  outboundProxy?: GatewayOutboundProxySettings;
};

export type GatewayProxyProfile = {
  id: string;
  name: string;
  url: string;
  noProxy: string;
};

export type GatewayOutboundProxyPolicy = { profileId?: string };

export type GatewayOutboundProxySettings = {
  dreamSkinCommunity?: GatewayOutboundProxyPolicy;
  pluginGit?: GatewayOutboundProxyPolicy;
  pluginGitToken?: "privateOnly" | "always" | "never";
};

export type GatewayPoolEntry = {
  id: string;
  name: string;
  baseUrl: string;
  protocol: "responses" | "chatCompletions" | "anthropicMessages" | "gemini";
  official: boolean;
  models: string[];
  defaultModel?: string;
  nonNativeModels?: string[];
  keyCount: number;
  /** 后端旧版没有这两个字段（直连模式里挑出来的供应商列表）。 */
  enabled?: boolean;
  source?: string;
  /** 每百万 token 的价格。 */
  price?: ProviderPrice | null;
  /** 按模型的价格（上游模型名 → 价格）；没填的模型用 `price`。 */
  modelPrices?: Record<string, ProviderPrice>;
  /** 能画图的模型（不进聊天模型列表）；ChatGPT 账号是内置的一项。旧版后端没有。 */
  imageModels?: string[];
  /** 按模型的模型资料（思考等级等）JSON，格式同直连模式的「模型配置」。 */
  modelMetadata?: string;
  /** 按模型的上下文窗口（上游模型名 → token）；没写的模型用 `contextWindow`。 */
  modelWindows?: Record<string, number>;
  /** 没单独写窗口的模型用的窗口；都没有就用模型自带资料。 */
  contextWindow?: number | null;
  /** 按模型的最大输出 tokens（上游模型名 → token）；没写的模型用 `maxOutputTokens`。旧版后端没有。 */
  modelMaxOutputTokens?: Record<string, number>;
  /** 没单独写最大输出的模型用的最大输出 tokens；都没填时沿用原有默认行为。旧版后端没有。 */
  maxOutputTokens?: number | null;
  /** 自动压缩阈值（#3100）：窗口的百分比，按模型 + 默认值；没设时为空，用 Codex 默认。旧版后端没有。 */
  autoCompact?: { models?: Record<string, number>; fallback?: number | null } | null;
  /** 网关供应商单独走的 HTTP 代理，空串表示不单独走代理。 */
  proxy?: string;
  /** 应用代理档案之后的地址，不能用作独立代理的编辑值。 */
  effectiveProxy?: string;
  /** 总览代理接线：`direct`、档案 id 或未接管。 */
  proxyProfileId?: string;
  /** 主动限速：每个 Key 每分钟最多请求数；没有或 null 表示不限。旧版后端没有。 */
  keyRpm?: number | null;
  /** 主动限速：每个 Key 同时进行的最多请求数；没有或 null 表示不限。旧版后端没有。 */
  keyConcurrency?: number | null;
  /** 转发前移除托管生图工具（image_generation，#228）。旧版后端没有。 */
  stripImageGenerationTool?: boolean;
  /** 转发前移除 Responses 图片 `detail`（#2870）。旧版后端没有。 */
  stripResponsesImageDetail?: boolean;
  /** 转发前移除 Responses `include` 里的 `output.encrypted_content`。旧版后端没有。 */
  stripResponsesOutputEncryptedContent?: boolean;
  /** 大图压缩：超过阈值的 base64 图片缩放转 JPEG。旧版后端没有。 */
  imageCompress?: import("./compat-toggle-options").ImageCompression;
  /** 上游 Zstd 请求体压缩（#3578）：发往上游前以 Zstd 无损压缩 JSON 请求体。旧版后端没有。 */
  zstdRequestCompression?: boolean;
  /** 供应商专属压缩模型（#3575）：空串沿用全局，"self" 跟随主模型。旧版后端没有。 */
  compactionModel?: string;
  /** 不向该上游发送 `tool_search`（#2868）。旧版后端没有。 */
  disableToolSearch?: boolean;
  localCompactionPromptAtEnd?: boolean;
  /** 供应商级 Multi-Agent 子代理协议默认（"" 自动 / "v1" / "v2"）（#3486）。旧版后端没有。 */
  multiAgent?: string;
  /** 归哪个 Agent 的页面：codex（引用 Codex 直连供应商的）、claude（Claude 页添加或导入的）；本地服务页加的为空。旧版后端没有。 */
  owner?: "codex" | "claude" | null;
  /** 引用的 Codex 直连供应商 id：地址、Key、模型在 Codex「连接与供应商」里改，共享供应商里只读。旧版后端没有。 */
  linkedCodexRelay?: string | null;
  /** 登录得到的账号：chatgpt / copilot / grok；普通供应商为空。 */
  account?: string;
  /** 直连登录时核对点击的主账号。 */
  accountRevision?: string;
  subscriptionPolicy?: SubscriptionPolicyInput | null;
  /** 后端合并同账号所有别名策略后的准入结果。 */
  subscriptionBlockReason?: string | null;
  /** 订阅账号的套餐，如「ChatGPT Pro」「Copilot Pro+」。 */
  plan?: string;
  subscriptionUntilMs?: number | null;
  /** 后台检查时上游有、列表里没有的模型。 */
  upstreamNew?: string[];
  /** 后台检查时列表里有、上游已经没有的模型。 */
  upstreamGone?: string[];
  /** 这个 ChatGPT 账号正借给 Codex 登录。 */
  lentToCodex?: boolean;
  /** 订阅账号（或 OpenCode Go、Command Code 等套餐）的剩余额度；查不到或普通供应商为空。 */
  quota?: ProviderQuota | null;
  /** 有额度可查（订阅账号，或按地址认出的 API Key 套餐，#3084）。旧版后端没有。 */
  quotaApi?: boolean;
  /** ChatGPT 账号手上的额度重置卡；只有订阅账号有，没查过时为空。 */
  resetCredits?: ResetCredits | null;
  /** 已保存的 Key（打码，#2782）：订阅账号等不用 Key 的为空。旧版后端没有。 */
  keys?: ProviderKeyView[];
  /** 有余额接口的厂商（DeepSeek、Kimi 等，#2793）：卡片用「用量」页同一份余额。旧版后端没有。 */
  balanceApi?: boolean;
  /** 当前余额查询目标的进程内版本，地址、账号或实际凭据更改时变化。 */
  balanceRevision?: string;
  /** new-api 访问令牌（打码，#2793）：只用来查账户余额；没配置为空。令牌原文不出后端。 */
  newapiAccess?: NewApiAccessView | null;
  /** 自定义请求头（#3075）：敏感头只有打码后的 `masked`；订阅账号等不开放编辑的为空。旧版后端没有。 */
  responsesFiles?: boolean;
  responsesFilesDefault?: boolean;
  customHeaders?: ProviderHeaderView[];
  /** 这家的全部 Key / 登录账号（打码），各自的设置和额度。旧版后端没有。 */
  credentials?: CredentialView[];
  /** 当前用于计费查询的 Key 标识，原文不在池载荷里。 */
  activeKeyId?: string;
  /** 这家多个 Key / 账号之间怎么分请求；`rotationSet` 为 false 时跟着全局的 Key 策略。旧版后端没有。 */
  rotation?: CredentialRotation;
  rotationSet?: boolean;
};

/** 一家里多个 Key / 账号的分法。 */
export type CredentialRotation = "inOrder" | "rotate" | "weighted" | "usage" | "drain";

export const CREDENTIAL_ROTATIONS: CredentialRotation[] = ["inOrder", "rotate", "weighted", "usage", "drain"];

export function credentialRotationLabel(rotation: CredentialRotation): string {
  switch (rotation) {
    case "rotate": return "轮换";
    case "weighted": return "按权重";
    case "usage": return "额度优先";
    case "drain": return "用完再换";
    default: return "依次";
  }
}

export function credentialRotationDescription(rotation: CredentialRotation): string {
  switch (rotation) {
    case "rotate": return "新对话轮流分给各个 Key / 账号";
    case "weighted": return "新对话按权重比例分配";
    case "usage": return "新对话给剩余额度最多的账号";
    case "drain": return "一直用排在前面的，用完才换下一个；前面的恢复后再回来";
    default: return "新对话总从排在前面的开始，答不了再换下一个";
  }
}

/** 单个 Key / 账号的设置。 */
export type CredentialSettings = {
  disabled?: boolean;
  weight?: number | null;
  models?: string[];
  usedPercentLimit?: number | null;
};

/** 一个 Key 或登录账号（打码）。`id` 是凭据标识：第一个账号是 primary / official。 */
export type CredentialView = {
  id: string;
  /** 后端生成的编辑版本，同一槽位更换凭据或修改设置后失效。 */
  revision?: string;
  kind: "account" | "key";
  label: string;
  /** 用户给 API Key 填写的备注名（#3367）。 */
  note?: string;
  plan: string;
  quota?: ProviderQuota | null;
  settings: CredentialSettings;
};

/** 已保存的 new-api 访问令牌：只有打码后的样子和用户 ID。 */
export type NewApiAccessView = { masked: string; userId: string };

/** 供应商已保存的一个 Key：后端只给标识、自定义备注和打码后的样子，原文不出后端。删除 / 替换按 `id`。 */
export type ProviderKeyView = { id: string; name?: string; masked: string };

/** Key 池健康状态里的 Key 标识换成备注名或打码后的 Key 显示；只剩一个 Key 时 Key 池按 `primary` 记。找不到就原样显示标识。 */
export function keyLabel(keys: ProviderKeyView[] | undefined, keyId: string): string {
  const list = keys ?? [];
  const found = list.find((key) => key.id === keyId) ?? (keyId === "primary" && list.length === 1 ? list[0] : undefined);
  return found ? (found.name?.trim() || found.masked) : keyId;
}

export type ProviderPrice = {
  currency: string;
  input: number;
  cachedInput: number;
  output: number;
  fastMultiplier?: number | null;
  fastInput?: number | null;
  fastCachedInput?: number | null;
  fastOutput?: number | null;
};

export type GroupMember = { model: string; weight: number };
export type GatewayGroupEntry = {
  id: string;
  /** 源组显式选中的接收端，不含源 Agent 自己。 */
  sharedWith?: string[];
  name: string;
  disabled?: boolean;
  mode: GroupMode;
  sticky?: GroupSticky;
  members: GroupMember[];
  /** 隐藏成员：组里的模型不再单独出现在 Agent 的模型列表里，只能通过组来选。 */
  hideMembers?: boolean;
  /** 手动模式下选中的成员（成员的模型名）。 */
  pick?: string;
  /** 图像输入模型（#3150）：请求带图片时改发给它；空表示跟随默认（图片能力取各成员交集）。 */
  imageInputModel?: string;
};

type GroupOrder = Pick<GatewayGroupEntry, "mode" | "members">;

/** 路由页上一个 Agent 的路由组（#2972）。 */
export type AgentGroupsView = {
  agent: string;
  name: string;
  /** 已接入本地服务（排在前面）。 */
  connected: boolean;
  /** 单独配置过；否则沿用共用的那份（第一次改时复制过来）。 */
  customized: boolean;
  /** 接收到的组 id → 源 Agent。旧后端没有此字段。 */
  sharedFrom?: Record<string, string>;
  groups: GatewayGroupEntry[];
  /** 组成员（和图像输入模型）→ 对这个 Agent 用不了的原因。成员保留，只是不参与调用。 */
  unavailable: Record<string, string>;
};

export function groupShareConflict(
  views: AgentGroupsView[], owner: string, id: string, name: string, targets: string[],
): { agent: string; group: GatewayGroupEntry } | undefined {
  for (const view of views) {
    if (view.agent !== owner && !targets.includes(view.agent)) continue;
    for (const group of view.groups) {
      // 已经共享过去的这份允许原地改名。旧版复制出的同 ID 组仍算冲突。
      if (id && group.id === id && (view.agent === owner || view.sharedFrom?.[id] === owner)) continue;
      if (view.agent === owner && !targets.length && !group.sharedWith?.length) continue;
      if ((id && group.id.toLowerCase() === id.toLowerCase()) || group.name.trim().toLowerCase() === name.trim().toLowerCase()) {
        return { agent: view.name, group };
      }
    }
  }
}

export function canReorderGroupMembers({ mode, members }: GroupOrder): boolean {
  return (mode === "inOrder" || mode === "rotate") && members.length > 1;
}

/** 成员的稳定标识（React key、拖动 id）：第一次出现用模型名，旧数据里重复的成员加上第几次出现。 */
export function groupMemberKeys(members: readonly { model: string }[]): string[] {
  const seen = new Map<string, number>();
  return members.map(({ model }) => {
    const count = seen.get(model) ?? 0;
    seen.set(model, count + 1);
    return count === 0 ? model : `${model}\n${count + 1}`;
  });
}

/** `active` / `over` 是 {@link groupMemberKeys} 给的标识；返回移位后的成员模型名列表，没有有效移位时返回 null。 */
export function groupMemberDropOrder(group: GroupOrder, active: string, over: string | null): string[] | null {
  if (!canReorderGroupMembers(group) || !over || active === over) return null;
  const keys = groupMemberKeys(group.members);
  const from = keys.indexOf(active);
  const to = keys.indexOf(over);
  if (from < 0 || to < 0) return null;
  const models = group.members.map((member) => member.model);
  models.splice(to, 0, ...models.splice(from, 1));
  return models;
}

/** 按模型名列表排出成员；重复的成员按出现次数逐个对上，对不上（成员已变化）返回 null。 */
export function orderGroupMembers<T extends { model: string }>(members: readonly T[], models: readonly string[]): T[] | null {
  if (members.length !== models.length) return null;
  const remaining = [...members];
  const ordered: T[] = [];
  for (const model of models) {
    const index = remaining.findIndex((member) => member.model === model);
    if (index < 0) return null;
    ordered.push(...remaining.splice(index, 1));
  }
  return ordered;
}

/** 自动组：池里多家都有的模型各一个，`name` 是模型名，`id` 是 `auto:<小写模型名>`。 */
export type AutoGroupEntry = GatewayGroupEntry & { hidden: boolean; customized: boolean; orderCustomized?: boolean };

/**
 * 计算一键「按供应商顺序同步」实际会清空自定义成员顺序的范围（不受搜索框过滤影响）。
 * `visible` 是当前界面显示的自动组中有独立顺序的数量；`inactive` 是后端仍存有 `memberOrder`、
 * 但当前因可用供应商不足两家而未显示的历史模型记录数；`total = visible + inactive`。
 */
export function autoGroupOrderSyncScope(payload: GatewayPayload | null): { visible: number; inactive: number; total: number } {
  if (!payload) return { visible: 0, inactive: 0, total: 0 };
  const visibleKeys = new Set<string>();
  let visible = 0;
  for (const group of payload.autoGroups ?? []) {
    visibleKeys.add(group.name.toLowerCase());
    if (group.orderCustomized) visible += 1;
  }
  let inactive = 0;
  for (const [key, settings] of Object.entries(payload.gateway.autoGroups ?? {})) {
    if (visibleKeys.has(key.toLowerCase())) continue;
    if (Array.isArray(settings?.memberOrder) && settings.memberOrder.length > 0) inactive += 1;
  }
  return { visible, inactive, total: visible + inactive };
}

/** 订阅账号的一个额度窗口：windowMinutes 300 是 5 小时、10080 是每周，null 是按月（Copilot 高级请求）。 */
export type QuotaWindow = { windowMinutes: number | null; usedPercent: number; resetsAtMs: number | null; observedAtMs?: number | null };
export type ProviderQuota = {
  planType?: string | null;
  windows: QuotaWindow[];
  updatedAtMs: number;
  windowsComplete?: boolean;
  officialAllowed?: boolean | null;
  officialLimitReached?: boolean | null;
  creditsAvailable?: boolean | null;
};
/** 一张额度重置卡。 */
export type ResetCredit = {
  id: string;
  /** available / redeemed / expired / redeeming / pending / unknown */
  status: string;
  grantedAtMs?: number | null;
  expiresAtMs?: number | null;
  /** 后端算好的「现在就能用」：状态是 available 且没过期。 */
  usable: boolean;
};

/** 一个账号手上的重置卡与汇总数（汇总数为空表示上游没给，不是 0）。 */
export type ResetCredits = {
  availableCount?: number | null;
  applicableAvailableCount?: number | null;
  totalEarnedCount?: number | null;
  credits: ResetCredit[];
  observedAtMs: number;
};

export type SpeedView = { relayId: string; model: string; ms: number; samples: number };

/** 私有接口订阅的登录方式。 */
export type SubscriptionLoginMethod = "browser" | "deviceCode" | "importLocal" | "paste";
export type SubscriptionView = { id: string; name: string; methods: SubscriptionLoginMethod[]; note: string };
/** 本机官方客户端已登录、还没进池的订阅账号（`scan_gateway_local_logins`）；`account` 登录文件里没有时为空。 */
export type LocalLogin = { id: string; name: string; account: string };
/** 开始登录的结果：要打开的网址、验证码、说明，以及原样传回去的状态。 */
export type SubscriptionLoginStart = { openUrl?: string; userCode?: string; message: string; state: unknown };

export type GatewayAgentDiagnostics = {
  state: "disabled" | "configChanged" | "configMissing" | "configUnreadable" | "configUnverified" | "gatewayStopped" | "awaitingTraffic" | "active" | "upstreamError";
  endpoint: string | null;
  expectedEndpoint: string;
  configEvidence: Array<{ path: string; field: string; code: string; endpoint: string | null; expectedEndpoint: string | null }>;
  requests: number;
  errors: number;
  inFlight: number;
  lastSeenMs: number | null;
  recentError: { kind: string; status: number | null; atMs: number } | null;
};

export type GatewayDisconnectFile = {
  path: string;
  kind: "modify" | "remove" | "create";
  diff: string;
};

export type GatewayDisconnectPreview = {
  agent: string;
  previewToken: string;
  files: GatewayDisconnectFile[];
  warnings: string[];
  canDisconnect: boolean;
  needsDirectProvider?: boolean;
  /** 没法逐项预览时（Codex 接入前没留下实时存档等）：断开会完整切换到这个直连供应商，确认后走「完整切换并断开」。 */
  fullSwitch?: { relayId: string; name: string } | null;
};

/** 搜索不受页面折叠状态影响。保留命令别名，例如 dsh、vscode-insiders。 */
export function matchesGatewayAgent(agent: { agent: string; name: string }, text: string): boolean {
  const normalize = (value: string) => value.toLowerCase().replace(/[\s._-]+/g, "");
  const query = normalize(text);
  return !query || normalize(agent.agent).includes(query) || normalize(agent.name).includes(query);
}

export type GatewayAgentView = {
  agent: GatewayAgentId;
  name: string;
  /** 本机 CLI 版本，后台探测完成前为空。 */
  version?: string | null;
  /** 网关改写的配置文件。 */
  configPath?: string;
  /** 通用 Agent：在 Agent 里怎么切模型、接入后要不要重启等提示。 */
  hint?: string;
  enabled: boolean;
  /** 原生配置可能仍由网关管理，即使绑定记录已经关闭。 */
  requiresDisconnectPreview?: boolean;
  baseUrl: string;
  defaultModel: string;
  defaultSelectionStatus?: "available" | "fallback" | "invalid" | null;
  defaultModelDiffers?: boolean;
  models: string[];
  /** 开着网关、但配置已被别的工具改掉：认得出的工具名与现在连的地址。 */
  drift?: { by?: string | null; endpoint: string } | null;
  /** 配置与最近实际请求的联合诊断；旧版后端没有。 */
  diagnostics?: GatewayAgentDiagnostics | null;
  /** Agent 自带的模型：用它自己的登录或 Key 直连厂商，不经 Codex++；选中即断开网关。 */
  ownModels?: OwnModels | null;
  /** Claude Code 没接入、正直连共享供应商里的一家时，那一家的 id。 */
  directPoolProvider?: string | null;
};

export type OwnModel = { id: string; label: string };
/** `vendor`：直连的对象（OpenAI、Anthropic、直连模式的供应商名）；`current`：没接入时 Agent 现在用的模型。 */
export type OwnModels = { vendor: string; models: OwnModel[]; current: string };

export type KeyHealthView = {
  relayId: string;
  keyId: string;
  state: "ok" | "cooling" | "disabled";
  remainingMs?: number | null;
  lastFailure?: string | null;
  lastFailureAtMs?: number | null;
  manuallyDisabled?: boolean;
};

/** 查找某个供应商下指定 Key 的运行时健康状态（单 Key 供应商兼容 `primary` 标识）。 */
export function findKeyHealth(
  healthKeys: KeyHealthView[] | undefined,
  relayId: string,
  keyId: string,
  totalKeys: number,
): KeyHealthView | undefined {
  if (!healthKeys?.length) return undefined;
  return healthKeys.find(
    (item) => item.relayId === relayId && (item.keyId === keyId || (totalKeys === 1 && item.keyId === "primary")),
  );
}

export type ProviderHealthView = {
  relayId: string;
  breakerOpen: boolean;
  remainingMs?: number | null;
  consecutiveErrors: number;
};

/** 路由动态里的一次尝试。 */
export type RouteStepView = {
  relayId: string;
  relayName: string;
  keyId: string;
  model: string;
  outcome: "answered" | "failed" | "transport" | "skipped";
  attemptMs?: number;
  failure?: string | null;
  status?: number | null;
  elapsedMs: number;
};

export type RouteRecordView = {
  requestedModel: string;
  model: string;
  groupId?: string | null;
  planned: Array<{ relayId: string; relayName: string; model: string }>;
  steps: RouteStepView[];
  result: "answered" | "failed" | "cooling";
  coolingMs?: number | null;
  contextWindow?: number;
  truncated?: boolean;
  finishedAtMs: number;
  elapsedMs: number;
};

export type AgentActivityView = {
  agent: string;
  requests: number;
  rerouted: number;
  errors: number;
  inFlight: string[];
  last?: RouteRecordView | null;
};

export type CodexWebsocketEffectiveState =
  | "off"
  | "notConnected"
  | "ready"
  | "missingConfig"
  | "explicitlyDisabled"
  | "blockedMixedProtocol"
  | "upstreamHttpFallback"
  | "unreadableConfig";

export interface CodexWebsocketStatus {
  gatewayEnabled: boolean;
  codexConnected: boolean;
  activeProvider: string;
  customProviderSupportsWebsockets?: boolean | null;
  customPointsToGateway: boolean;
  blockReason?: string | null;
  effectiveState: CodexWebsocketEffectiveState;
  canSyncConfig: boolean;
}

export type CodexWebsocketPresentation = {
  badgeLabel: string | null;
  badgeTone: "neutral" | "ok" | "warn";
  detail: string;
  summaryAlert: boolean;
  canSync: boolean;
  syncButtonLabel: string | null;
  blockedByRelaySwitch: boolean;
};

/**
 * Codex Responses WebSocket 设置行展示模型（#3881）。
 * 根据网关开关、后端诊断状态与直连供应商切换开关，给出状态标签、详细说明及是否允许一键同步配置。
 */
export function codexWebsocketPresentation(
  gatewayEnabled: boolean,
  status?: CodexWebsocketStatus | null,
  relayProfilesEnabled?: boolean,
): CodexWebsocketPresentation {
  const state: CodexWebsocketEffectiveState | "legacyEnabled" =
    !gatewayEnabled ? "off" : status ? status.effectiveState : "legacyEnabled";
  switch (state) {
    case "off":
      return {
        badgeLabel: null,
        badgeTone: "neutral",
        detail: "Codex 与 Codex++ 之间改用 WebSocket 长连接，延迟更低。只建议上游是 ChatGPT 官方账号或 OpenAI API 时打开；第三方中转常不保留连接内的上下文，会导致工具调用后丢上下文。关着时走 HTTP，与 2.6 一致。新连接生效。",
        summaryAlert: false,
        canSync: false,
        syncButtonLabel: null,
        blockedByRelaySwitch: false,
      };
    case "legacyEnabled":
      return {
        badgeLabel: "网关已开启",
        badgeTone: "neutral",
        detail: "Codex 与 Codex++ 之间已开启 WebSocket 长连接。已在运行中的 Codex 会话需要重启或重新加载后才会切到 WebSocket。",
        summaryAlert: false,
        canSync: false,
        syncButtonLabel: null,
        blockedByRelaySwitch: false,
      };
    case "notConnected":
      return {
        badgeLabel: "网关已开启",
        badgeTone: "neutral",
        detail: "网关已开启 WebSocket 支持，但 Codex 尚未接入本地网关；接入后再重启或重新加载 Codex 会话即可生效。",
        summaryAlert: false,
        canSync: false,
        syncButtonLabel: null,
        blockedByRelaySwitch: false,
      };
    case "ready":
      return {
        badgeLabel: "配置已生效",
        badgeTone: "ok",
        detail: "本地网关与 Codex 配置均已启用 WebSocket。已在运行中的 Codex 会话需要重启或重新加载后才会切到 WebSocket。",
        summaryAlert: false,
        canSync: false,
        syncButtonLabel: null,
        blockedByRelaySwitch: false,
      };
    case "missingConfig": {
      const blockedByRelaySwitch = relayProfilesEnabled === false;
      const canSync = Boolean(status?.canSyncConfig) && !blockedByRelaySwitch;
      return {
        badgeLabel: "未写入配置",
        badgeTone: "warn",
        detail: "~/.codex/config.toml 的 [model_providers.custom] 缺少 supports_websockets = true，同步到 custom 的历史会话或非登录模式会继续走 HTTP POST。",
        summaryAlert: true,
        canSync,
        syncButtonLabel: canSync ? "写入 Codex 配置" : null,
        blockedByRelaySwitch,
      };
    }
    case "explicitlyDisabled": {
      const blockedByRelaySwitch = relayProfilesEnabled === false;
      const canSync = Boolean(status?.canSyncConfig) && !blockedByRelaySwitch;
      return {
        badgeLabel: "配置已禁用",
        badgeTone: "warn",
        detail: "~/.codex/config.toml 的 [model_providers.custom] 中显式设置了 supports_websockets = false，Codex 会继续走 HTTP POST（保留用户选择）。",
        summaryAlert: true,
        canSync,
        syncButtonLabel: canSync ? "改为启用并同步" : null,
        blockedByRelaySwitch,
      };
    }
    case "blockedMixedProtocol":
      return {
        badgeLabel: "协议池受限",
        badgeTone: "warn",
        detail: "当前供应商池包含非 Responses（Chat Completions / Anthropic）协议，WebSocket 握手会回退 426 走 HTTP。",
        summaryAlert: true,
        canSync: false,
        syncButtonLabel: null,
        blockedByRelaySwitch: false,
      };
    case "upstreamHttpFallback":
      return {
        badgeLabel: "已回退 HTTP",
        badgeTone: "warn",
        detail: "近期上游拒绝了 WebSocket，当前处于 30 分钟 HTTP 回退窗口。",
        summaryAlert: false,
        canSync: false,
        syncButtonLabel: null,
        blockedByRelaySwitch: false,
      };
    case "unreadableConfig":
      return {
        badgeLabel: "配置无法读取",
        badgeTone: "warn",
        detail: "无法读取或解析 ~/.codex/config.toml，请手动检查 [model_providers.custom] 的 supports_websockets = true。",
        summaryAlert: true,
        canSync: false,
        syncButtonLabel: null,
        blockedByRelaySwitch: false,
      };
  }
}

export type GatewayPayload = {
  gateway: GatewaySettings;
  /** 仅在 Codex 视角填充，公共路由编辑器和其他 Agent 仍使用各自的规则。 */
  nativeModelDefaults?: Record<string, NativeModelDefault>;
  port: number;
  helperRunning: boolean;
  codexProxyPending?: boolean;
  /** Codex 旧版供应商配置总开关；旧版后端没有这个字段。 */
  relayProfilesEnabled?: boolean;
  /** Codex Responses WebSocket 配置与生效状态（#3881）；旧版后端没有这个字段。 */
  codexWebsocketStatus?: CodexWebsocketStatus | null;
  /** 网关自己的共享供应商（不含 Key）。 */
  pool: GatewayPoolEntry[];
  proxyProfiles?: GatewayProxyProfile[];
  showProxyMiddleware?: boolean;
  outboundProxy?: GatewayOutboundProxySettings;
  /** 共用的那份路由组（还没单独配置的 Agent 沿用它）；换成某个 Agent 的视角后是它自己的（见 `payloadForAgent`）。 */
  groups: GatewayGroupEntry[];
  /** 各 Agent 自己的路由组（#2972），已接入的在前；旧版后端没有。 */
  agentGroups?: AgentGroupsView[];
  agents: GatewayAgentView[];
  health: { keys: KeyHealthView[]; providers: ProviderHealthView[] };
  /** 旧版后端没有这个字段。 */
  activity?: { agents: AgentActivityView[] };
  /** 各（供应商, 模型）最近的平均首包耗时；模型名是小写。 */
  speeds?: SpeedView[];
  /** 可复制进网关的直连模式供应商。 */
  codexProviders: GatewayPoolEntry[];
  /** 能在网关里登录的私有接口订阅（Cursor、Kiro 等）；旧版后端没有。 */
  subscriptions?: SubscriptionView[];
  claudeProviders: Array<{ id: string; name: string }>;
  /** CC Switch 里的 Claude / Claude Desktop 供应商（旧后端没有这一项）。 */
  ccSwitchClaude?: Array<{ id: string; name: string }>;
  /** ClaudeMom 的上游（旧后端没有这一项）。 */
  claudeMomProfiles?: Array<{ id: string; name: string }>;
  /** Magpie 的供应商（旧后端没有这一项）。 */
  magpieProviders?: Array<{ id: string; name: string }>;
  grokProfiles: Array<{ id: string; name: string }>;
  /** OpenCode 里保存的 OpenCode Go / Zen Key。 */
  opencodeKeys?: Array<{ id: string; name: string }>;
  /** 直连模式里能搬成模型组的聚合供应商（按模型聚合、没有成员的不在这里）：成员进池，建同名模型组。 */
  codexAggregates?: Array<{ id: string; name: string; members: number; mode: GroupMode; sticky: GroupSticky; imported: boolean }>;
  /** 直连模式的官方登录账号：不能复制，要在网关里单独登录。名字已打码。 */
  codexOfficial?: Array<{ id: string; name: string }>;
  /** 自动组（旧版后端没有这个字段）。 */
  autoGroups?: AutoGroupEntry[];
  /** 「生图模型」能选的：ChatGPT 订阅账号和各家的生图模型（旧版后端没有）。 */
  imageOptions?: ImageOption[];
  /** 生图选「自动」时先用的那一项。 */
  imageAuto?: ImageOption | null;
};

export type ImageOption = {
  /** 存进 `imageModel` 的值：`<供应商 id>/<模型>`。 */
  id: string;
  providerId: string;
  providerName: string;
  model: string;
  /** ChatGPT 订阅账号：后端自己选生图模型。 */
  vendorPicks: boolean;
};

/**
 * 生图模型的显示名。ChatGPT 订阅账号由后端自己选模型，请求里写哪个名字画出来都一样，
 * 后端存的 `gpt-image-2` 只是个占位；显示成不带版本号的「GPT Image」，
 * 免得被当成只能用旧版（Magpie #1865 同款误会）。只改显示，存的值和请求不变。
 */
export function imageModelLabel(model: string, vendorPicks: boolean): string {
  return vendorPicks ? "GPT Image" : model;
}

export type GatewayResult = { status: string; message: string } & Partial<GatewayPayload>;

/** 编辑表单：多行文本、数字都先当字符串处理，提交时再转。 */
export type BindingDraft = {
  model: string;
  extraModels: string;
  opus: string;
  sonnet: string;
  haiku: string;
  subagent: string;
  unknownModel: UnknownModelPolicy;
  autoReviewModel: string;
  titleModel: string;
  compactionModel: string;
  compactionReasoningEffort: string;
  memoryExtractModel: string;
  memoryExtractTarget?: MemoryTarget;
  memoryConsolidationModel: string;
  memoryConsolidationTarget?: MemoryTarget;
  contextWindow: string;
  claudeEnableEffort: boolean;
  claudeModelPicker: boolean;
  claudeAutoModeModel: string;
  claudeAutoModeTarget?: MemoryTarget;
  poolExclude: string[];
  autoJoinProviders: boolean;
};

export function blankBinding(): AgentBinding {
  return {
    enabled: false,
    model: "",
    extraModels: [],
    claudeRoles: { opus: "", sonnet: "", haiku: "", subagent: "" },
    unknownModel: "mapToDefault",
    contextWindow: null,
    claudeEnableEffort: false,
    token: "",
  };
}

export function draftFromBinding(binding: AgentBinding | undefined): BindingDraft {
  const source = binding ?? blankBinding();
  return {
    model: source.model,
    extraModels: source.extraModels.join("\n"),
    opus: source.claudeRoles.opus,
    sonnet: source.claudeRoles.sonnet,
    haiku: source.claudeRoles.haiku,
    subagent: source.claudeRoles.subagent,
    unknownModel: source.unknownModel,
    autoReviewModel: source.autoReviewModel ?? "",
    titleModel: source.titleModel ?? "",
    compactionModel: source.compactionModel ?? "",
    compactionReasoningEffort: source.compactionReasoningEffort ?? "",
    memoryExtractModel: source.memoryExtractModel ?? "",
    memoryExtractTarget: source.memoryExtractTarget,
    memoryConsolidationModel: source.memoryConsolidationModel ?? "",
    memoryConsolidationTarget: source.memoryConsolidationTarget,
    contextWindow: source.contextWindow ? String(source.contextWindow) : "",
    claudeEnableEffort: source.claudeEnableEffort,
    claudeModelPicker: source.claudeModelPicker === true,
    claudeAutoModeModel: source.claudeAutoModeModel ?? "",
    claudeAutoModeTarget: source.claudeAutoModeTarget,
    poolExclude: [...(source.poolExclude ?? [])],
    autoJoinProviders: source.autoJoinProviders !== false,
  };
}

/** 添加供应商时默认勾选的 Agent：没关掉「添加供应商时自动加入」的。 */
export function defaultProviderAgents(payload: GatewayPayload | null): GatewayAgentId[] {
  return glanceAgents(payload?.agents)
    .map((agent) => agent.agent)
    .filter((agent) => payload?.gateway.bindings[agent]?.autoJoinProviders !== false);
}

/** 添加命令带上的 `skipAgents`：列出来但没勾选的 Agent。没列出来的（装了没接入的）不跳过，以后接入时照常能用。 */
export function skippedAgents(payload: GatewayPayload | null, picked: GatewayAgentId[]): GatewayAgentId[] {
  return glanceAgents(payload?.agents).map((agent) => agent.agent).filter((agent) => !picked.includes(agent));
}

/** 编辑供应商时改某个 Agent 是否用它（#3030）：`on` 是重新用它，从排除列表里去掉；关掉则追加。已存在时不动，返回原数组。 */
export function poolExcludeToggle(previous: string[] | undefined, providerId: string, on: boolean): string[] {
  const exclude = previous ?? [];
  if (on) return exclude.filter((id) => id !== providerId);
  return exclude.includes(providerId) ? exclude : [...exclude, providerId];
}

/** 窗口支持纯数字和 `200k` / `1M` 写法。无效时返回 NaN。 */
export function parseContextWindow(value: string): number | null {
  const text = value.trim().toLowerCase();
  if (!text) return null;
  const match = /^(\d+(?:\.\d+)?)\s*([km]?)$/.exec(text);
  if (!match) return Number.NaN;
  const base = Number(match[1]);
  const scale = match[2] === "m" ? 1_000_000 : match[2] === "k" ? 1_000 : 1;
  return Math.round(base * scale);
}

/** 最大输出 tokens：空串表示未设置（沿用默认）；支持正整数与 `8k` / `64k` / `1M` 写法（上限 2,000,000），无效返回 NaN。 */
export function parseMaxOutputTokens(value: string): number | null {
  const text = value.trim().toLowerCase();
  if (!text) return null;
  const match = /^(\d+(?:\.\d+)?)\s*([km]?)$/.exec(text);
  if (!match) return Number.NaN;
  const base = Number(match[1]);
  const scale = match[2] === "m" ? 1_000_000 : match[2] === "k" ? 1_000 : 1;
  const tokens = Math.round(base * scale);
  return Number.isFinite(tokens) && tokens >= 1 && tokens <= 2_000_000 ? tokens : Number.NaN;
}

/** 弹窗只列了部分模型（编辑弹窗里按编辑中的列表打开）时，没列出的模型原来单独设的最大输出 tokens 照旧带上。 */
export function withUnlistedMaxOutputTokens(
  entry: GatewayPoolEntry,
  shown: string[],
  maxOutputTokens: { models: Record<string, number>; fallback: number | null },
): { models: Record<string, number>; fallback: number | null } {
  const kept = Object.entries(entry.modelMaxOutputTokens ?? {}).filter(
    ([model]) => !shown.some((item) => item.toLowerCase() === model.toLowerCase()),
  );
  return { ...maxOutputTokens, models: { ...Object.fromEntries(kept), ...maxOutputTokens.models } };
}

/** 主动限速的上限：留空是不限（null），正整数是上限；0、小数、负数或别的写法无效（NaN）。 */
export function parseKeyLimit(value: string): number | null {
  const text = value.trim();
  if (!text) return null;
  if (!/^\d+$/.test(text)) return Number.NaN;
  const limit = Number(text);
  return limit > 0 && limit <= 1_000_000 ? limit : Number.NaN;
}

/** 请求日志「重试原因」里网关记的限速排队：`local_rate_limit_wait_ms:<毫秒>`。 */
export const QUEUE_REASON_PREFIX = "local_rate_limit_wait_ms:";

/**
 * 请求日志「重试原因」里的说明：换上游后被拒收，去掉了别家签发的压缩上下文（compaction），
 * 较早的对话内容上游已经看不到。只是说明，不算一次重试。
 */
export const FOREIGN_COMPACTION_DROPPED_REASON = "foreign_compaction_dropped";

/** 请求日志「重试原因」里的说明（#3142）：这次压缩改发到了压缩模型，`compaction_model:<模型>`。 */
export const COMPACTION_MODEL_REASON_PREFIX = "compaction_model:";
/** 请求日志「重试原因」里的说明（#3142）：配了压缩模型但回退到原模型，`compaction_fallback:<原因>:<压缩模型>`。 */
export const COMPACTION_FALLBACK_REASON_PREFIX = "compaction_fallback:";

export type CompactionNote =
  | { kind: "model"; model: string }
  | { kind: "fallback"; reason: string; model: string };

/** 解析压缩模型的说明；不是这类说明返回 null。 */
export function parseCompactionNote(reason: string): CompactionNote | null {
  if (reason.startsWith(COMPACTION_MODEL_REASON_PREFIX)) {
    return { kind: "model", model: reason.slice(COMPACTION_MODEL_REASON_PREFIX.length) };
  }
  if (reason.startsWith(COMPACTION_FALLBACK_REASON_PREFIX)) {
    const rest = reason.slice(COMPACTION_FALLBACK_REASON_PREFIX.length);
    const at = rest.indexOf(":");
    return at < 0 ? { kind: "fallback", reason: rest, model: "" } : { kind: "fallback", reason: rest.slice(0, at), model: rest.slice(at + 1) };
  }
  return null;
}

/** 这次请求的压缩模型说明（没有返回 null）。 */
export function compactionNote(reasons: string[] | null | undefined): CompactionNote | null {
  for (const reason of reasons ?? []) {
    const note = parseCompactionNote(reason);
    if (note) return note;
  }
  return null;
}

/** 这次请求是否去掉过别家签发的压缩上下文。 */
export function foreignCompactionDropped(reasons: string[] | null | undefined): boolean {
  return (reasons ?? []).includes(FOREIGN_COMPACTION_DROPPED_REASON);
}

/** 这次请求因 Codex++ 本地限速排队了多久（毫秒）；没排过队返回 null。 */
export function queueWaitMs(reasons: string[] | null | undefined): number | null {
  const reason = (reasons ?? []).find((item) => item.startsWith(QUEUE_REASON_PREFIX));
  if (reason === undefined) return null;
  const ms = Number(reason.slice(QUEUE_REASON_PREFIX.length));
  return Number.isFinite(ms) && ms >= 0 ? ms : null;
}

/** 排队时长的写法：10 秒内保留一位小数（0.4s、3.2s），再长取整（45s）。 */
export function formatQueueWait(ms: number): string {
  return ms < 10_000 ? `${(ms / 1000).toFixed(1)}s` : `${Math.round(ms / 1000)}s`;
}

export function splitModels(text: string): string[] {
  const seen = new Set<string>();
  return text
    .split(/[\n,]/)
    .map((line) => line.trim())
    .filter((line) => {
      if (!line || seen.has(line)) return false;
      seen.add(line);
      return true;
    });
}

/** 表单 → 提交给后端的绑定。token 与恢复现场由后端维护，这里沿用旧值。 */
export function bindingFromDraft(draft: BindingDraft, previous: AgentBinding | undefined, item?: PickerItem): AgentBinding {
  const base = previous ?? blankBinding();
  const window = parseContextWindow(draft.contextWindow);
  const model = draft.model.trim();
  return {
    ...base,
    model,
    defaultModelSelection: item
      ? item.defaultModelSelection ?? null
      : model.toLowerCase() === base.model.trim().toLowerCase() ? base.defaultModelSelection ?? null : null,
    extraModels: splitModels(draft.extraModels),
    claudeRoles: {
      opus: draft.opus.trim(),
      sonnet: draft.sonnet.trim(),
      haiku: draft.haiku.trim(),
      subagent: draft.subagent.trim(),
    },
    unknownModel: draft.unknownModel,
    autoReviewModel: draft.autoReviewModel.trim(),
    titleModel: draft.titleModel.trim(),
    compactionModel: draft.compactionModel.trim(),
    compactionReasoningEffort: draft.compactionReasoningEffort.trim(),
    memoryExtractModel: draft.memoryExtractModel.trim(),
    memoryExtractTarget: draft.memoryExtractTarget,
    memoryConsolidationModel: draft.memoryConsolidationModel.trim(),
    memoryConsolidationTarget: draft.memoryConsolidationTarget,
    contextWindow: window && Number.isFinite(window) ? window : null,
    claudeEnableEffort: draft.claudeEnableEffort,
    claudeModelPicker: draft.claudeModelPicker,
    claudeAutoModeModel: draft.claudeAutoModeModel.trim(),
    claudeAutoModeTarget: draft.claudeAutoModeTarget,
    poolExclude: [...draft.poolExclude],
    autoJoinProviders: draft.autoJoinProviders,
  };
}

export const GROUP_MODEL_PREFIX = "group/";

export function isVsCodeChat(agent: string) {
  return agent === "vscode" || agent === "vscode-insiders";
}

/** 路由组记在哪个 Agent 名下：Claude Desktop 完整功能模式的内部绑定和 Claude Desktop 共用一份（与后端 `group_owner` 一致）。 */
export function groupOwner(agent: string): string {
  return agent === "claude-desktop-local" ? "claude-desktop" : agent;
}

/** 某个 Agent 的路由组（#2972）：单独配置过就是它自己的，否则沿用共用的那份。 */
export function groupsForAgent(payload: GatewayPayload | null, agent: string): GatewayGroupEntry[] {
  const owner = groupOwner(agent);
  return payload?.agentGroups?.find((view) => view.agent === owner)?.groups ?? payload?.groups ?? [];
}

/** 动态路由仍按同一个 group/id 提交。多个 Agent 共用 ID 时标出各自生效的组。 */
export function dynamicGroupTargets(payload: GatewayPayload | null, scope: string[]) {
  const views = payload?.agentGroups ?? [];
  const agents = scope.length ? [...new Set(scope.map(groupOwner))] : views.map(view => view.agent);
  const targets = new Map<string, string[]>();
  for (const agent of agents.length ? agents : [""]) {
    const owner = views.find(view => view.agent === agent)?.name ?? agent;
    for (const group of groupsForAgent(payload, agent)) {
      if (group.disabled) continue;
      const value = groupModelId(group.id);
      const names = targets.get(value) ?? [];
      names.push(agents.length > 1 ? `${owner} · ${group.name}` : group.name);
      targets.set(value, names);
    }
  }
  return [...targets].map(([value, names]) => ({ value, label: `${names.join(" / ")} (${value})` }));
}

const agentPayloads = new WeakMap<GatewayPayload, Map<string, GatewayPayload>>();

/**
 * 换成某个 Agent 的视角：`groups` 换成它的路由组，模型列表、模型下拉、默认模型显示都按这一份算
 * （与后端 `GatewaySettings::for_agent` 一致）。同一份数据同一个 Agent 返回同一个对象，可直接当依赖。
 */
export function payloadForAgent(payload: GatewayPayload | null, agent: string): GatewayPayload | null {
  if (!payload) return payload;
  const groups = groupsForAgent(payload, agent);
  const nativeModelDefaults = agent === "codex" ? payload.gateway.bindings.codex?.nativeModelDefaults : undefined;
  if (groups === payload.groups && nativeModelDefaults === payload.nativeModelDefaults) return payload;
  let cache = agentPayloads.get(payload);
  if (!cache) agentPayloads.set(payload, (cache = new Map()));
  let scoped = cache.get(agent);
  if (!scoped) cache.set(agent, (scoped = { ...payload, groups, nativeModelDefaults }));
  return scoped;
}

/** 所有路由组（共用的和各 Agent 的，按 id 去重，先到先得）：只按 id 找组名时用。 */
export function allGroups(payload: GatewayPayload | null): GatewayGroupEntry[] {
  const seen = new Set<string>();
  const groups: GatewayGroupEntry[] = [];
  for (const group of [...(payload?.groups ?? []), ...(payload?.agentGroups ?? []).flatMap((view) => view.groups)]) {
    if (seen.has(group.id)) continue;
    seen.add(group.id);
    groups.push(group);
  }
  return groups;
}

/**
 * 编辑某个 Agent 的路由组时用的数据：成员候选只来自这个 Agent 已接入、已打开的供应商（#2972），
 * 其余供应商从池里拿掉；`groups` 是它自己的路由组。
 */
export function payloadForGroupEditor(payload: GatewayPayload | null, agent: string): GatewayPayload | null {
  const scoped = payloadForAgent(payload, agent);
  if (!scoped) return scoped;
  const exclude = scoped.gateway.bindings[groupOwner(agent)]?.poolExclude ?? [];
  return { ...scoped, nativeModelDefaults: undefined, pool: agentPoolProviders(scoped, exclude) };
}

/** 模型组当作模型时的名字：`group/<组 id>`。 */
export function groupModelId(id: string): string {
  return `${GROUP_MODEL_PREFIX}${id}`;
}

export function disabledGroup(payload: GatewayPayload | null, model: string, selection?: DefaultModelSelection | null): GatewayGroupEntry | undefined {
  const key = modelSlugFromRowName(model).toLowerCase();
  if (selection && key === `${selection.providerId}/${modelSlugFromRowName(selection.upstreamModel)}`.toLowerCase()) return undefined;
  return payload?.groups.find((group) => group.disabled && groupModelId(group.id).toLowerCase() === key);
}

/** 名字 → 短名，与后端 `slugify` 一致（只用于预览，真正的 id 由后端生成）。 */
export function slugify(name: string): string {
  const slug = name.trim().toLowerCase().replace(/[\s_/]+/g, "-").replace(/^-+|-+$/g, "");
  return slug || "unnamed";
}

/** 池里这个供应商是否打开。 */
export function providerEnabled(entry: GatewayPoolEntry): boolean {
  return entry.enabled !== false;
}

/** Agent 能用的池内供应商：打开的，再去掉它「挑选」里排除的。 */
export function agentPoolProviders(payload: GatewayPayload | null, exclude: string[] = []): GatewayPoolEntry[] {
  return (payload?.pool ?? []).filter((entry) => providerEnabled(entry) && !exclude.includes(entry.id));
}

export type NativeModelTarget = { providerId: string; credentialId?: string; label: string };

function nativeTargets(entry: GatewayPoolEntry, model: string): NativeModelTarget[] {
  const credentials = entry.credentials ?? [];
  const usable = credentials.filter(({ settings }) => !settings.disabled &&
    (!settings.models?.length || settings.models.some((name) => name.trim().toLowerCase() === model.toLowerCase())));
  const name = maskAccountName(entry.name || entry.id);
  if (entry.account || entry.official || credentials.some((credential) => credential.kind === "account")) {
    return usable.filter((credential) => credential.kind === "account").map((credential) => ({
      providerId: entry.id,
      credentialId: credential.id,
      label: maskAccountName(credential.label || name),
    }));
  }
  return credentials.length && !usable.length ? [] : [{ providerId: entry.id, label: name }];
}

/** 按上游原生名去重。登录账号逐个列出，同一 API 供应商的 Key 池只列一项。 */
export function nativeModelOptions(entries: GatewayPoolEntry[], exclude: string[]) {
  const options = new Map<string, { model: string; targets: NativeModelTarget[] }>();
  for (const entry of entries) {
    if (!providerEnabled(entry) || exclude.includes(entry.id)) continue;
    const skip = new Set([...(entry.nonNativeModels ?? []), ...(entry.imageModels ?? [])].map((model) => model.toLowerCase()));
    for (const model of entry.models) {
      const key = model.toLowerCase();
      if (skip.has(key)) continue;
      skip.add(key);
      const targets = nativeTargets(entry, model);
      if (!targets.length) continue;
      const existing = options.get(key);
      if (existing) existing.targets.push(...targets);
      else options.set(key, { model, targets });
    }
  }
  return options;
}

export function nativeModelTarget(payload: GatewayPayload, choice: NativeModelDefault, exclude: string[]) {
  const model = choice.upstreamModel;
  const provider = servingProviders(payload, model, exclude).find((entry) => entry.id === choice.providerId);
  if (choice.providerRemoved || !provider || (provider.source ?? "") !== choice.providerSource) return;
  // 账号被替换但槽位没变时，由后端根据身份摘要核对。失效的裸名不会出现在实际目录中。
  const codex = payload.agents.find((agent) => agent.agent === "codex");
  if (codex && !codex.models.some((slug) => slug.toLowerCase() === model.toLowerCase())) return;
  return nativeTargets(provider, model).find((target) => target.credentialId === choice.credentialId);
}

/** Agent 能用的全部模型：池内供应商的模型（去重，按池顺序）+ 有成员的模型组。与后端 `pool_models` 一致。 */
export function agentModels(payload: GatewayPayload | null, exclude: string[] = []): string[] {
  const models: string[] = [];
  // 按小写去重；用 Set 查重，池大时轮询刷新也不会 O(n²)。
  const seen = new Set<string>();
  for (const entry of agentPoolProviders(payload, exclude)) {
    for (const listed of entry.models) {
      const model = disabledGroup(payload, listed) ? `${entry.id}/${listed}` : listed;
      const key = model.toLowerCase();
      if (seen.has(key)) continue;
      seen.add(key);
      models.push(model);
    }
  }
  for (const group of payload?.groups ?? []) {
    if (!group.disabled && group.members.length) models.push(groupModelId(group.id));
  }
  return models;
}

/** `<供应商 id>/<模型>` 里的供应商（必须是 Agent 能用的）。 */
export function qualifiedProvider(payload: GatewayPayload | null, model: string, exclude: string[] = []): { entry: GatewayPoolEntry; model: string } | null {
  if (model.startsWith(GROUP_MODEL_PREFIX)) return null;
  if (servingProviders(payload, model, exclude).length) return null;
  const index = model.indexOf("/");
  if (index <= 0 || !model.slice(index + 1).trim()) return null;
  const prefix = model.slice(0, index).toLowerCase();
  const entry = agentPoolProviders(payload, exclude).find((item) => item.id.toLowerCase() === prefix);
  return entry ? { entry, model: model.slice(index + 1).trim() } : null;
}

/** 模型名能否在池里路由。 */
export function modelRoutable(payload: GatewayPayload | null, model: string, exclude: string[] = []): boolean {
  if (disabledGroup(payload, model)) return false;
  const lower = model.trim().toLowerCase();
  const native = payload?.nativeModelDefaults?.[lower];
  if (payload && native) return Boolean(nativeModelTarget(payload, native, exclude));
  return agentModels(payload, exclude).some((known) => known.toLowerCase() === lower) || qualifiedProvider(payload, model.trim(), exclude) !== null;
}

/** 从实际点选的条目记录身份，不能用当前池里的模型名反推供应商。 */
export function memoryTargetFromPicker(item: PickerItem, previous?: MemoryTarget): MemoryTarget {
  if (item.defaultModelSelection) {
    const reselect = previous?.kind === "provider" && previous.providerRemoved;
    return { kind: "provider", ...item.defaultModelSelection, ...(reselect ? { reselect: true } : {}) };
  }
  return { kind: item.model.startsWith(GROUP_MODEL_PREFIX) ? "group" : "auto" };
}

/** 与记忆请求的严格路由一致，失效的固定目标即使短名被复用也不能恢复。 */
export function strictTargetAvailable(payload: GatewayPayload | null, model: string, exclude: string[], target?: MemoryTarget): boolean {
  const slug = modelSlugFromRowName(model.trim());
  if (!slug || !payload) return true;
  if (target?.kind === "provider") {
    const upstream = modelSlugFromRowName(target.upstreamModel);
    return !target.providerRemoved && slug === `${target.providerId}/${upstream}` &&
      servingProviders(payload, upstream, exclude).some((entry) => entry.id === target.providerId && (entry.source ?? "") === target.providerSource);
  }
  if (target?.kind === "group") {
    return payload.groups.some((group) => !group.disabled && groupModelId(group.id).toLowerCase() === slug.toLowerCase() && group.members.length > 0);
  }
  return target?.kind === "auto" && servingProviders(payload, slug, exclude).length > 0;
}

/** 表单校验：返回错误文案（中文原文，界面再翻译），没问题返回 null。 */
export function validateDraft(draft: BindingDraft, payload: GatewayPayload | null, retainedModel?: string, retainedSelection?: DefaultModelSelection | null): string | null {
  if (payload) {
    if (!agentPoolProviders(payload, draft.poolExclude).length) return "共享供应商是空的，先在「共享供应商」里添加供应商";
    const model = draft.model.trim();
    const retainedDisabledModel = draft.model === retainedModel && disabledGroup(payload, model);
    const retainedProvider = retainedSelection && payload.pool.find((entry) => entry.id === retainedSelection.providerId);
    const retainedUnavailableModel = draft.model === retainedModel && retainedSelection
      && modelSlugFromRowName(model).toLowerCase() === `${retainedSelection.providerId}/${modelSlugFromRowName(retainedSelection.upstreamModel)}`.toLowerCase()
      && (retainedSelection.providerRemoved || !retainedProvider || !providerEnabled(retainedProvider) || draft.poolExclude.includes(retainedProvider.id));
    if (model && !retainedDisabledModel && !retainedUnavailableModel && !modelRoutable(payload, model, draft.poolExclude)) return "共享供应商里没有这个模型";
  }
  const window = parseContextWindow(draft.contextWindow);
  if (window !== null && (!Number.isFinite(window) || window < 1_000)) return "上下文窗口格式不对，例如 200000、200k 或 1M";
  return null;
}

export function protocolLabel(protocol: GatewayPoolEntry["protocol"]): string {
  switch (protocol) {
    case "chatCompletions":
      return "Chat";
    case "anthropicMessages":
      return "Anthropic";
    case "gemini":
      return "Gemini";
    default:
      return "Responses";
  }
}

/** Key 健康状态里的失败分类 → 中文说明。 */
export function failureLabel(value: string | null | undefined): string {
  switch (value) {
    case "manually_disabled":
      return "临时停用";
    case "rate_limited":
      return "被限流";
    case "quota_exhausted":
      return "额度耗尽";
    case "auth_invalid":
      return "Key 无效";
    case "server_error":
      return "上游出错";
    case "failover":
      return "已切换";
    case "client_error":
      return "请求被拒";
    default:
      return "";
  }
}

export function formatRemaining(ms: number | null | undefined): string {
  if (!ms || ms <= 0) return "";
  const seconds = Math.ceil(ms / 1000);
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.ceil(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  // 一天以上（每周额度的重置时间）只写到小时。
  if (hours >= 24) return `${Math.floor(hours / 24)}d${hours % 24 ? `${hours % 24}h` : ""}`;
  return `${hours}h${minutes % 60 ? `${minutes % 60}m` : ""}`;
}


/** Claude 供应商列表里网关托管的那一条。 */
export const GATEWAY_CLAUDE_PROVIDER_ID = "codex-plus-gateway";

export const GATEWAY_AGENT_NAMES: Record<string, string> = { claude: "Claude Code", grok: "Grok", codex: "Codex", opencode: "OpenCode" };

/** 内置的三个 Agent：总览、托盘里总是列出。 */
export const BUILTIN_GATEWAY_AGENTS = ["codex", "claude", "grok"];

let agentDisplayOrder = new Map<string, number>();

export function rememberGatewayAgentOrder(ids: string[]) {
  agentDisplayOrder = new Map(ids.map((id, index) => [id, index]));
}

/** 只调整已接入的展示顺序，不改变后端返回的绑定顺序。新接入的排在已排序的后面。 */
export function orderGatewayAgents<T extends { agent: string } & ({ enabled: boolean } | { connected: boolean })>(agents: T[]): T[] {
  if (!agentDisplayOrder.size) return agents;
  const rank = (item: T) => ("enabled" in item ? item.enabled : item.connected)
    ? agentDisplayOrder.get(item.agent) ?? agentDisplayOrder.size
    : agentDisplayOrder.size + 1;
  return [...agents].sort((a, b) => rank(a) - rank(b));
}

/** 总览、托盘这类一屏看全的地方：内置的三个，加上已经接入网关的通用 Agent；
 * 本机装了但没接入的只在「Agent 接入」页里列出。 */
export function glanceAgents<T extends { agent: string; enabled: boolean }>(agents: T[] | undefined): T[] {
  return orderGatewayAgents((agents ?? []).filter((agent) => agent.enabled || BUILTIN_GATEWAY_AGENTS.includes(agent.agent)));
}

export function agentName(agent: string): string {
  return GATEWAY_AGENT_NAMES[agent] ?? agent;
}

/** 记下后端给的 Agent 名字（通用 Agent 的名字只在网关数据里有），会话、用量等页面按 id 取名时用。 */
export function rememberAgentNames(agents: Array<{ agent: string; name: string }> | undefined) {
  for (const item of agents ?? []) {
    if (item.name && !GATEWAY_AGENT_NAMES[item.agent]) GATEWAY_AGENT_NAMES[item.agent] = item.name;
  }
}

export type PickerItem = {
  /** 选中后写进绑定的模型名。 */
  model: string;
  /** 从供应商名下选默认模型时用于保留供应商身份。 */
  providerModel?: string;
  defaultModelSelection?: DefaultModelSelection;
  label: string;
  sub: string;
  avatar: string;
  custom?: boolean;
  /** Agent 自带的模型：直连的对象（不经 Codex++）。 */
  direct?: string;
};

export type PickerSection = { key: string; title: string; avatar: string; items: PickerItem[] };

function matches(query: string, ...values: string[]): boolean {
  if (!query) return true;
  return values.some((value) => value.toLowerCase().includes(query));
}

/**
 * 模型选择器的分组：每个能用的池内供应商一组列出它的模型，模型组（`group/<id>`）排在后面。
 * `skipGroup` 用来在编辑模型组时排除它自己。`avatar` 由调用方算（避免这里依赖界面工具函数）。
 */
export function pickerSections(
  payload: GatewayPayload | null,
  rawQuery: string,
  avatar: (name: string) => string,
  exclude: string[] = [],
  skipGroup?: string,
  sectionOnly: string | null = null,
  _hasOwnMatch = false,
): PickerSection[] {
  if (!payload) return [];
  const query = rawQuery.trim().toLowerCase();
  const sections: PickerSection[] = [];
  const providers = agentPoolProviders(payload, exclude);
  // 多家都有的模型：每家名下那份固定发给这一家（`<供应商 id>/<模型>`）；它的自动组生效时另列一份裸名，
  // 选它按自动组的方式走。只有一家的模型用裸名。隐藏了成员的组，成员不单独列出。与写给 Codex 的模型列表一致。
  const unlisted = unlistedModels(payload);
  const shared: string[] = [];
  for (const entry of providers) {
    const providerHit = matches(query, entry.name, entry.id);
    const items = entry.models
      .filter((model) => providerHit || matches(query, model, `${entry.id}/${model}`))
      .flatMap((model) => {
        const groupDisabled = Boolean(disabledGroup(payload, model));
        const native = payload.nativeModelDefaults?.[model.toLowerCase()];
        const multi = servingProviders(payload, model, exclude).length > 1;
        if (multi && !native && !groupDisabled && !shared.some((known) => known.toLowerCase() === model.toLowerCase())) shared.push(model);
        const value = native || multi || groupDisabled ? `${entry.id}/${model}` : model;
        if (unlisted.has(value.toLowerCase())) return [];
        return [{
          model: value,
          providerModel: `${entry.id}/${model}`,
          defaultModelSelection: { providerId: entry.id, upstreamModel: model, providerSource: entry.source ?? "" },
          label: prettyModelName(model), sub: maskAccountName(entry.name), avatar: avatar(entry.name),
        }];
      });
    if (items.length) sections.push({ key: `provider:${entry.id}`, title: maskAccountName(entry.name), avatar: avatar(entry.name), items });
  }
  const nativeItems = Object.values(payload.nativeModelDefaults ?? {}).flatMap((choice) => {
    const target = nativeModelTarget(payload, choice, exclude);
    const model = choice.upstreamModel;
    if (!target || !matches(query, model, target.label, target.providerId)) return [];
    return [{ model, label: prettyModelName(model), sub: target.label, avatar: avatar(target.label) }];
  });
  if (nativeItems.length) sections.push({ key: "native", title: "原生模型 ID", avatar: "", items: nativeItems });
  const autoItems = shared
    .filter((model) => activeAutoGroup(payload, model))
    .map((model) => ({
      model,
      label: prettyModelName(model),
      sub: servingProviders(payload, model, exclude).map((entry) => maskAccountName(entry.name)).join(" → "),
      avatar: "",
    }));
  if (autoItems.length) sections.push({ key: "auto", title: "自动组", avatar: "", items: autoItems });
  const groups = payload.groups
    .filter((group) => !group.disabled && group.id !== skipGroup && group.members.length && matches(query, group.name, groupModelId(group.id)))
    .map((group) => ({ model: groupModelId(group.id), label: group.name, sub: `${GROUP_MODEL_PREFIX}${group.name}`, avatar: avatar(group.name) }));
  if (groups.length) sections.push({ key: "group", title: "我的组", avatar: "", items: groups });
  void sectionOnly;
  return sections;
}

/** 下拉里要列的自带模型：关掉开关后只留 Agent 现在用着的那一个（没有就不列）。 */
export function visibleOwnModels(agent: GatewayAgentView, payload: GatewayPayload | null): OwnModels | null {
  const own = agent.ownModels;
  if (!own) return null;
  if (!(payload?.gateway.hideOwnModels ?? []).includes(agent.agent)) return own;
  const current = own.current.trim().toLowerCase();
  const models = current ? own.models.filter((model) => model.id.toLowerCase() === current) : [];
  return models.length ? { ...own, models } : null;
}

/** 模型下拉里 Agent 自带模型那一组（排在池里的模型后面）：按查询词筛，没有时为 null。 */
export function ownPickerSection(own: OwnModels | null | undefined, rawQuery: string, avatar: (name: string) => string): PickerSection | null {
  if (!own || !own.models.length) return null;
  const query = rawQuery.trim().toLowerCase();
  const vendorHit = matches(query, own.vendor);
  const items = own.models
    .filter((model) => vendorHit || matches(query, model.id, model.label))
    .map((model) => ({ model: model.id, label: model.label, sub: model.label === model.id ? "" : model.id, avatar: avatar(own.vendor), direct: own.vendor }));
  return items.length ? { key: "own", title: own.vendor, avatar: avatar(own.vendor), items } : null;
}

/** `auto`：多家都有的模型的裸名，按池顺序在这几家之间自动切换（`sub` 是这几家，按尝试顺序）。 */
export type ModelView = { title: string; sub: string; group: boolean; auto?: boolean; issue?: "conflict" | "unavailable" | "invalid" };

/** 提供这个模型的供应商（Agent 能用的、按池顺序）。 */
export function servingProviders(payload: GatewayPayload | null, model: string, exclude: string[] = []): GatewayPoolEntry[] {
  const name = model.trim().toLowerCase();
  return agentPoolProviders(payload, exclude).filter((entry) => entry.models.some((known) => known.toLowerCase() === name));
}

/** 仅解析模型组的当前名称；未找到时由显示入口保留原始值。 */
export function groupDisplayName(payload: GatewayPayload | null, model: string): string | undefined {
  const key = model.trim().toLowerCase();
  const found = (groups: GatewayGroupEntry[]) => groups.find((group) => groupModelId(group.id).toLowerCase() === key)?.name;
  // 先看当前视角（换成某个 Agent 时是它的组），再看所有 Agent 的。
  return found(payload?.groups ?? []) ?? found(allGroups(payload));
}

/** 仅解析供应商池中仍存在供应商的当前显示名；已删除或缺少 ID 时由调用方回退日志快照。 */
export function providerDisplayName(payload: GatewayPayload | null, relayId?: string | null): string | undefined {
  const id = relayId?.trim();
  if (!id) return undefined;
  const provider = payload?.pool.find((entry) => entry.id === id);
  // 登录账号的短 ID 在删除后可能复用，历史记录沿用请求时的快照。
  if (provider?.account || provider?.source?.startsWith("login:")) return undefined;
  return provider?.name?.trim() || undefined;
}

/** 一个模型名在按钮上的显示：模型名 + 提供它的供应商；模型组显示组名。空串用池里第一个模型。 */
export function modelDisplay(payload: GatewayPayload | null, model: string, exclude: string[] = [], selection?: DefaultModelSelection | null): ModelView {
  const title = model.trim() || agentModels(payload, exclude)[0] || "";
  const selectedModel = modelSlugFromRowName(title);
  const native = payload?.nativeModelDefaults?.[selectedModel.toLowerCase()];
  if (payload && native) {
    const target = nativeModelTarget(payload, native, exclude);
    return {
      title: prettyModelName(native.upstreamModel), sub: target?.label ?? native.providerId, group: false,
      ...(!target ? { issue: "unavailable" as const } : {}),
    };
  }
  if (selection && selectedModel.toLowerCase() === `${selection.providerId}/${modelSlugFromRowName(selection.upstreamModel)}`.toLowerCase()) {
    const provider = payload?.pool.find((entry) => entry.id === selection.providerId);
    const unavailable = selection.providerRemoved || !provider || !providerEnabled(provider) || exclude.includes(provider.id)
      || (provider.source ?? "") !== selection.providerSource;
    const conflict = selectedModel.toLowerCase().startsWith(GROUP_MODEL_PREFIX) || selectedModel.includes("*") || servingProviders(payload, selectedModel, exclude).length > 0;
    if (unavailable || conflict) {
      return {
        title: prettyModelName(selection.upstreamModel),
        sub: provider ? maskAccountName(provider.name) : selection.providerId,
        group: false,
        issue: unavailable ? "unavailable" : "conflict",
      };
    }
  }
  if (title.startsWith(GROUP_MODEL_PREFIX)) {
    const name = groupDisplayName(payload, title);
    return { title: name ?? title, sub: name === undefined ? title : `${GROUP_MODEL_PREFIX}${name}`, group: true };
  }
  const qualified = qualifiedProvider(payload, title, exclude);
  if (qualified) return { title: prettyModelName(qualified.model), sub: maskAccountName(qualified.entry.name), group: false };
  const serving = servingProviders(payload, title, exclude);
  if (serving.length > 1) {
    return { title: prettyModelName(title), sub: serving.map((entry) => maskAccountName(entry.name)).join(" → "), group: false, auto: true };
  }
  const entry = serving[0];
  return { title: prettyModelName(title), sub: entry ? maskAccountName(entry.name) : "", group: false };
}

/** 品牌词的正式写法。 */
const MODEL_WORDS: Record<string, string> = {
  gpt: "GPT",
  glm: "GLM",
  deepseek: "DeepSeek",
  minimax: "MiniMax",
  qwen: "Qwen",
  qwq: "QwQ",
  kimi: "Kimi",
  grok: "Grok",
  claude: "Claude",
  gemini: "Gemini",
  gemma: "Gemma",
  llama: "Llama",
  mistral: "Mistral",
  codestral: "Codestral",
  doubao: "Doubao",
  ernie: "ERNIE",
  hunyuan: "Hunyuan",
  step: "Step",
  mimo: "MiMo",
  longcat: "LongCat",
};

/** 一段模型名：品牌词按正式写法；`v4`、`k2`、`r1` 这类字母 + 数字大写；`235b` → `235B`；`o3` 这类 OpenAI 推理模型保持小写；其余首字母大写。 */
function prettyModelToken(token: string): string {
  const lower = token.toLowerCase();
  if (MODEL_WORDS[lower]) return MODEL_WORDS[lower];
  if (/^o\d/.test(lower)) return lower;
  if (/^[a-z]\d+(\.\d+)?[a-z]?$/.test(lower)) return lower.toUpperCase();
  if (/^\d+(\.\d+)?[bkm]$/.test(lower)) return lower.toUpperCase();
  if (/^\d/.test(lower)) return lower;
  const word = /^([a-z]+)(.*)$/.exec(lower);
  if (!word) return token;
  const head = MODEL_WORDS[word[1]] ?? word[1].charAt(0).toUpperCase() + word[1].slice(1);
  return head + word[2];
}

/** 模型 ID 的显示写法，如 `gpt-6.1-sol` → `GPT-6.1-Sol`、`deepseek-v4-pro` → `DeepSeek-V4-Pro`。
 * 只用于显示，请求和配置里仍用原始 ID；`vendor/` 前缀和 `[1M]` 后缀原样保留。 */
export function prettyModelName(model: string): string {
  const match = /^(.*\/)?([^/[]+)(\[.*\])?$/.exec(model.trim());
  if (!match) return model;
  const [, prefix = "", name, suffix = ""] = match;
  if (/[A-Z]/.test(name)) return model.trim();
  return prefix + name.split(/([-_])/).map((part) => (part === "-" || part === "_" ? part : prettyModelToken(part))).join("") + suffix;
}

export function groupModeLabel(mode: string): string {
  switch (mode) {
    case "rotate":
      return "轮换";
    case "weighted":
      return "按权重";
    case "usage":
      return "额度优先";
    case "fast":
      return "速度优先";
    case "manual":
      return "手动";
    default:
      return "依次";
  }
}

export function groupModeDescription(mode: string): string {
  switch (mode) {
    case "rotate":
      return "轮换：每个新会话从下一个成员开始；成员答不了时换下一个，每个成员再按自己的 Key 轮换。";
    case "weighted":
      return "按权重：按成员权重决定先试谁；成员答不了时换下一个，每个成员再按自己的 Key 轮换。";
    case "usage":
      return "额度优先：订阅账号里剩余额度最多的先试；没有额度数据的排在后面，额度用完的排最后。";
    case "fast":
      return "速度优先：最近响应最快的先试；还没测过的先试一次，之后按实测速度排。";
    case "manual":
      return "手动：只发给选中的那个成员，它答不了也不换；在成员列表里点一下就换成它。";
    default:
      return "依次：按成员顺序，前一个答不了才换下一个，每个成员再按自己的 Key 轮换。";
  }
}

export function groupStickyLabel(sticky: string | undefined): string {
  switch (sticky) {
    case "sessionPersistentLong":
      return "整个会话固定（长期保留）";
    case "sessionPersistent":
      return "整个会话固定（重启保留）";
    case "session":
      return "整个会话固定";
    case "off":
      return "不固定";
    default:
      return "缓存期内固定";
  }
}

export function groupStickyDescription(sticky: string | undefined): string {
  switch (sticky) {
    case "sessionPersistentLong":
      return "重启后仍优先使用同一成员。上次回答后 30 天过期，临时顶替最多 10 分钟。仅在本机保存会话摘要标识、组和成员信息，不保存密钥。";
    case "sessionPersistent":
      return "重启后仍优先使用同一成员。上次回答后 24 小时过期，临时顶替最多 10 分钟。仅在本机保存会话摘要标识、组和成员信息，不保存密钥。";
    case "session":
      return "同一会话一直先试上次回答的成员，它答不了才换，最省缓存。";
    case "off":
      return "每个请求都按模式重新排，会话中途可能换成员，上游的提示词缓存会失效。";
    default:
      return "同一会话 10 分钟内继续先试上次回答的成员，保住上游的提示词缓存；空闲超过 10 分钟再按模式重新排。";
  }
}

/** 权重输入框的文字 → 权重：空串、读不成数时返回 null（保留原值），否则取 ≥ 1 的整数。 */
export function parseWeight(text: string): number | null {
  const trimmed = text.trim();
  if (!trimmed) return null;
  const value = Number(trimmed);
  if (!Number.isFinite(value)) return null;
  return Math.max(1, Math.floor(value));
}

/** 「本地网关端口」（#3082）：与后端 `load_gateway_port` / `save_gateway_port` 的返回一致。 */
export type GatewayPortInfo = {
  configuredPort: number;
  defaultPort: number;
  envPort?: number | null;
  runningPort?: number | null;
  restartRequired: boolean;
};

export const MIN_GATEWAY_PORT = 1024;
export const MAX_GATEWAY_PORT = 65535;

/** 界面填的端口：只接受 1024–65535 的整数，其它返回 null（后端会再校验一次并检测占用）。 */
export function parseGatewayPort(text: string): number | null {
  const trimmed = text.trim();
  if (!/^\d{1,5}$/.test(trimmed)) return null;
  const value = Number(trimmed);
  return value >= MIN_GATEWAY_PORT && value <= MAX_GATEWAY_PORT ? value : null;
}

/** 通配符成员：带 `*`，按 `<供应商 id>/<模型>` 或裸模型名匹配池里现有的模型。 */
export function isPattern(model: string): boolean {
  return model.includes("*");
}

/** 与后端 `route::glob_matches` 一致：`*` 匹配任意一段字符（包括 `/`），不区分大小写。 */
export function globMatches(pattern: string, text: string): boolean {
  const escaped = pattern.toLowerCase().split("*").map((part) => part.replace(/[.+?^${}()|[\]\\]/g, "\\$&"));
  return new RegExp(`^${escaped.join(".*")}$`, "s").test(text.toLowerCase());
}

/** 通配符现在匹配到的 `<供应商 id>/<模型>`：打开的供应商，按池顺序。 */
export function patternMatches(payload: GatewayPayload | null, pattern: string): string[] {
  const matches: string[] = [];
  for (const entry of agentPoolProviders(payload)) {
    for (const model of entry.models) {
      const qualified = `${entry.id}/${model}`;
      if (globMatches(pattern, qualified) || globMatches(pattern, model)) matches.push(qualified);
    }
  }
  return matches;
}

/** 某个上游最近的平均首包耗时（毫秒），没测过为 null。 */
export function speedOf(payload: GatewayPayload | null, relayId: string, model: string): number | null {
  const found = payload?.speeds?.find((item) => item.relayId === relayId && item.model === model.toLowerCase());
  return found ? found.ms : null;
}

/** 额度窗口的名字（中文模板 + 参数，界面再翻译）：5 小时 / 每周 / 本月，其它按时长写。 */
export function quotaWindowLabel(window: QuotaWindow): { text: string; args: number[] } {
  const minutes = window.windowMinutes;
  if (minutes === null) return { text: "本月", args: [] };
  if (minutes === 300) return { text: "5 小时", args: [] };
  if (minutes === 10080) return { text: "每周", args: [] };
  if (minutes % 1440 === 0) return { text: "{0} 天", args: [minutes / 1440] };
  if (minutes % 60 === 0) return { text: "{0} 小时", args: [minutes / 60] };
  return { text: "{0} 分钟", args: [minutes] };
}

/** 这家供应商有没有额度可查：后端按账号类型和地址判断（OpenCode Go、Command Code 等套餐也算，#3084）；
 * 旧版后端没给标志时按账号类型：ChatGPT 订阅、Copilot、SuperGrok（ChatGPT API 账号按量计费，没有额度窗口）。 */
export function quotaSupported(entry: GatewayPoolEntry): boolean {
  return entry.quotaApi ?? (entry.account === "chatgpt" || entry.account === "copilot" || entry.account === "grok");
}

/** 「用量」页的额度一节：打开的、有额度可查的供应商（和共享供应商卡片同一份缓存）。 */
export function quotaEntries(pool: GatewayPoolEntry[] | undefined): GatewayPoolEntry[] {
  return (pool ?? []).filter((entry) => entry.enabled !== false && quotaSupported(entry));
}

/** 已重置但未重新查询的窗口不假定恢复。 */
export function quotaRemaining(quota: ProviderQuota, nowMs: number): number {
  if (quota.officialAllowed === false) return 0;
  return quota.windows.reduce((least, window) => {
    const left = window.resetsAtMs !== null && window.resetsAtMs <= nowMs ? 0 : Math.min(1, Math.max(0, 1 - window.usedPercent / 100));
    return Math.min(least, left);
  }, 1);
}

export function quotaWindowFresh(quota: ProviderQuota, window: QuotaWindow, nowMs: number, maxAgeSeconds = 600): boolean {
  const observed = window.observedAtMs ?? quota.updatedAtMs;
  return observed <= nowMs && nowMs - observed <= maxAgeSeconds * 1000
    && Number.isFinite(window.usedPercent) && window.usedPercent >= 0 && window.usedPercent <= 100
    && (window.resetsAtMs === null || window.resetsAtMs > nowMs);
}

/** 与后端相同的本地预检；后端返回值还包含同账号别名的更严格策略。 */
export function subscriptionBlockReason(entry: GatewayPoolEntry, nowMs = Date.now()): string | null {
  if (entry.account !== "chatgpt" || !entry.subscriptionPolicy) return null;
  const policy = normalizeSubscriptionPolicy(entry.subscriptionPolicy);
  if (policy.defaultUsedPercentLimit === 0) return t("订阅额度已用上限设为 0%，已停止新请求");
  const unknown = (text: string) => policy.unknownUsage === "allow" ? null : text;
  const quota = entry.quota;
  if (!quota) return entry.subscriptionBlockReason || unknown(t("官方额度未知，请刷新额度"));
  const fresh = quota.updatedAtMs <= nowMs && nowMs - quota.updatedAtMs <= policy.maxAgeSeconds * 1000;
  if (fresh && (quota.officialAllowed === false || (quota.officialLimitReached === true && quota.officialAllowed !== true))) return t("官方订阅额度受限，请等待重置或刷新额度");
  let uncertain = !fresh || (!quota.windowsComplete && Object.keys(policy.windowUsedPercentLimits).some(key => !quota.windows.some(window => String(window.windowMinutes) === key)))
    || (!quota.windows.length && !(quota.windowsComplete && quota.officialAllowed === true));
  for (const window of quota.windows) {
    if (!quotaWindowFresh(quota, window, nowMs, policy.maxAgeSeconds)) {
      uncertain = true;
      continue;
    }
    const cap = policy.windowUsedPercentLimits[String(window.windowMinutes)] ?? policy.defaultUsedPercentLimit ?? 100;
    if (window.usedPercent >= cap) {
      const label = window.windowMinutes === 300 ? "5h" : window.windowMinutes === 10080 ? "7d" : tf("{0} 分钟", [window.windowMinutes ?? ""]);
      return tf("{0} 已用 {1}%，达到 {2}% 上限", [label, window.usedPercent, cap]);
    }
  }
  return entry.subscriptionBlockReason || (uncertain ? unknown(t("官方额度待刷新，请先刷新额度")) : null);
}

/** 模型组成员在列表里的显示：「供应商 · 模型」「组名」，通配符原样显示。 */
export function memberLabel(payload: GatewayPayload | null, model: string): string {
  if (isPattern(model)) return model;
  const view = modelDisplay(payload, model);
  if (view.group) return view.title;
  // 多家自动切换：模型名在前，后面是按顺序尝试的几家。
  if (view.auto) return `${view.title} · ${view.sub}`;
  return view.sub ? `${view.sub} · ${view.title}` : view.title;
}

export type MemberStatus = { state: "busy" | "answered" | "cooling" | "idle"; text: string; args: Array<string | number> };

/** 供应商在调度表、总览里的状态：正在回答 / 熔断或 Key 全部冷却 / 10 分钟内哪个 Agent 用过 / Key 数。文案是中文原文，界面再翻译。 */
/** 「某 Agent 刚用过」只显示这么久，之后回到套餐 / Key 数。 */
export const RECENT_USE_MS = 10 * 60 * 1000;

export function memberStatus(payload: GatewayPayload | null, relayId: string, nowMs: number = Date.now()): MemberStatus {
  const activity = payload?.activity?.agents ?? [];
  if (activity.some((agent) => agent.inFlight.includes(relayId))) {
    return { state: "busy", text: "正在回答…", args: [] };
  }
  const breaker = payload?.health.providers.find((item) => item.relayId === relayId && item.breakerOpen);
  if (breaker) {
    const left = formatRemaining(breaker.remainingMs);
    return left ? { state: "cooling", text: "连续出错 · {0} 后恢复", args: [left] } : { state: "cooling", text: "连续出错", args: [] };
  }
  const entry = payload?.pool.find((item) => item.id === relayId);
  const keyCount = entry?.keyCount ?? 1;
  const unhealthy = (payload?.health.keys ?? []).filter((key) => key.relayId === relayId && key.state !== "ok");
  if (unhealthy.length >= keyCount && unhealthy.length > 0) {
    const cooling = unhealthy.filter((key) => key.state === "cooling");
    if (!cooling.length) {
      const allManual = unhealthy.every((key) => key.manuallyDisabled);
      return { state: "cooling", text: allManual ? "Key 已全部临时停用" : "Key 都已停用", args: [] };
    }
    // 只看还有剩余时间的 Key：剩余时间为 null / 0 的不该把「最快恢复」拉成 0。
    const waits = cooling.map((key) => key.remainingMs ?? 0).filter((ms) => ms > 0);
    const left = waits.length ? formatRemaining(Math.min(...waits)) : "";
    const quota = cooling.some((key) => key.lastFailure === "quota_exhausted");
    if (!left) return { state: "cooling", text: quota ? "额度耗尽" : "被限流", args: [] };
    return { state: "cooling", text: quota ? "额度耗尽 · {0} 后恢复" : "被限流 · {0} 后恢复", args: [left] };
  }
  // 冷却记录随进程消失；重新查到的官方窗口仍须参与状态，不能退回绿色套餐名。
  if (entry?.account && entry.quota) {
    const quota = entry.quota;
    const maxAge = entry.subscriptionPolicy?.maxAgeSeconds ?? 600;
    const exhausted = quota.windows.filter(window =>
      quotaWindowFresh(quota, window, nowMs, maxAge) && window.usedPercent >= 100);
    if (exhausted.length) {
      const resets = exhausted.map(window => window.resetsAtMs).filter((reset): reset is number => reset !== null);
      const left = resets.length === exhausted.length ? formatRemaining(Math.max(...resets) - nowMs) : "";
      return left
        ? { state: "cooling", text: "额度耗尽 · {0} 后恢复", args: [left] }
        : { state: "cooling", text: "额度耗尽", args: [] };
    }
    const fresh = quota.updatedAtMs <= nowMs && nowMs - quota.updatedAtMs <= maxAge * 1000;
    if (fresh && (quota.officialAllowed === false
      || (quota.officialLimitReached === true && quota.officialAllowed !== true))) {
      return { state: "cooling", text: "订阅额度受限", args: [] };
    }
  }
  // 最近 10 分钟内由它回答过的 Agent 请求：显示「Codex 刚用过」。
  const answered = activity
    .filter((agent) => agent.last?.result === "answered" && agent.last.steps.at(-1)?.relayId === relayId && nowMs - agent.last.finishedAtMs < RECENT_USE_MS)
    .sort((left, right) => (right.last?.finishedAtMs ?? 0) - (left.last?.finishedAtMs ?? 0))[0];
  if (answered) return { state: "answered", text: "{0} 刚用过", args: [agentName(answered.agent)] };
  if (unhealthy.length) {
    const disabledKeys = unhealthy.filter((key) => key.state === "disabled");
    const disabled = disabledKeys.length;
    const cooling = unhealthy.length - disabled;
    const allManualDisabled = disabled > 0 && disabledKeys.every((key) => key.manuallyDisabled);
    if (disabled && !cooling) {
      return {
        state: "idle",
        text: allManualDisabled ? "{0} 个 Key · {1} 个临时停用" : "{0} 个 Key · {1} 个已停用",
        args: [keyCount, disabled],
      };
    }
    if (disabled && cooling) {
      return {
        state: "idle",
        text: allManualDisabled ? "{0} 个 Key · {1} 个临时停用 · {2} 个冷却中" : "{0} 个 Key · {1} 个已停用 · {2} 个冷却中",
        args: [keyCount, disabled, cooling],
      };
    }
    return { state: "idle", text: "{0} 个 Key · {1} 个冷却中", args: [keyCount, unhealthy.length] };
  }
  return { state: "idle", text: "{0} 个 Key", args: [Math.max(keyCount, 1)] };
}

/**
 * 共享供应商「按模型」矩阵、路由页组成员里一格（供应商 × 模型）的状态：冷却、熔断按整家供应商算；「刚用过」只标在真正被请求的那个模型上。
 * 其它情况不显示（返回 null）。
 */
export function dispatchStatus(payload: GatewayPayload | null, relayId: string, model: string, nowMs: number = Date.now()): MemberStatus | null {
  const status = memberStatus(payload, relayId, nowMs);
  if (status.state === "cooling") return status;
  const used = (payload?.activity?.agents ?? [])
    .filter((agent) => {
      const step = agent.last?.result === "answered" ? agent.last.steps.at(-1) : undefined;
      return step?.relayId === relayId && step.model.toLowerCase() === model.toLowerCase() && nowMs - (agent.last?.finishedAtMs ?? 0) < RECENT_USE_MS;
    })
    .sort((left, right) => (right.last?.finishedAtMs ?? 0) - (left.last?.finishedAtMs ?? 0))[0];
  return used ? { state: "answered", text: "{0} 刚用过", args: [agentName(used.agent)] } : null;
}

export function formatElapsed(ms: number): string {
  if (ms < 10_000) return `${(ms / 1000).toFixed(1)} s`;
  return `${Math.round(ms / 1000)} s`;
}

/** 路由说明的参数：`{ zh }` 是界面文案（失败原因等），显示前要翻译；其它（供应商名、模型名、Key id）原样显示。 */
export type NarrativeArg = string | number | { zh: string };
export type NarrativeLine = { tone: "muted" | "step" | "ok" | "fail"; text: string; args: NarrativeArg[] };

/** 总览「最近请求」展开后的路由经过：按记录逐条生成。文案是中文模板，界面用 tf 翻译。 */
export function routeNarrative(agent: string, record: RouteRecordView, payload: GatewayPayload | null): NarrativeLine[] {
  const lines: NarrativeLine[] = [];
  const who = agentName(agent);
  const requested = groupDisplayName(payload, record.requestedModel || record.model) ?? (record.requestedModel || record.model);
  const plan = record.planned.map((member) => `${maskAccountName(member.relayName)}/${groupDisplayName(payload, member.model) ?? member.model}`).join(", ");
  if (record.groupId) {
    const group = groupsForAgent(payload, agent).find((item) => item.id === record.groupId)
      ?? allGroups(payload).find((item) => item.id === record.groupId);
    lines.push({ tone: "muted", text: "{0} 请求 {1}，交给模型组「{2}」：{3}", args: [who, requested, group?.name ?? record.groupId, plan] });
    if (record.planned[0]) lines.push({ tone: "step", text: "{0} 排在第一个。", args: [maskAccountName(record.planned[0].relayName)] });
  } else {
    lines.push({ tone: "muted", text: "{0} 请求 {1}，转发到 {2}", args: [who, requested, plan] });
  }
  record.steps.forEach((step, index) => {
    const last = index === record.steps.length - 1;
    if (step.outcome === "answered") {
      lines.push({ tone: "ok", text: "{0}（{1}）回答，用时 {2}。", args: [maskAccountName(step.relayName), groupDisplayName(payload, step.model) ?? step.model, formatElapsed(record.elapsedMs)] });
      return;
    }
    const reason = { zh: step.outcome === "transport" ? "连不上" : failureLabel(step.failure) || "出错" };
    const status = step.status ? ` · HTTP ${step.status}` : "";
    lines.push({
      tone: last ? "fail" : "step",
      text: last ? "{0} 的 Key {1} {2}{3}，错误交回给 {4}。" : "{0} 的 Key {1} {2}{3}，换下一个。",
      args: last ? [maskAccountName(step.relayName), step.keyId, reason, status, who] : [maskAccountName(step.relayName), step.keyId, reason, status],
    });
  });
  if (record.result === "cooling") {
    lines.push({ tone: "fail", text: "所有 Key 都在冷却，约 {0} 后恢复。", args: [formatRemaining(record.coolingMs ?? 0) || "1s"] });
  }
  return lines;
}


/** 已接入网关的 Agent（它们共用整个池）。 */
export function connectedAgents(payload: GatewayPayload | null): GatewayAgentId[] {
  return orderGatewayAgents((payload?.agents ?? []).filter((view) => view.enabled)).map((view) => view.agent);
}

export type DispatchProvider = { id: string; name: string; baseUrl: string; excludedBy: GatewayAgentId[] };
export type DispatchRow = { model: string; providers: DispatchProvider[] };

/**
 * 共享供应商「按模型」矩阵：每个模型名列出池里提供它的供应商，顺序就是网关的尝试顺序（与后端 `expand_model` 一致：
 * 打开的供应商按池顺序）。有备用的模型排前面；`excludedBy` 是在「挑选」里排除了这家的已接入 Agent。
 */
export function modelDispatch(payload: GatewayPayload | null): DispatchRow[] {
  const connected = connectedAgents(payload);
  const rows: DispatchRow[] = [];
  // 模型名（小写）→ 行；每行再记已列出的供应商 id。池大时轮询刷新也不会 O(n²)。
  const byModel = new Map<string, { row: DispatchRow; ids: Set<string> }>();
  for (const entry of agentPoolProviders(payload)) {
    const excludedBy = connected.filter((agent) => payload?.gateway.bindings[agent]?.poolExclude?.includes(entry.id));
    for (const model of entry.models) {
      const key = model.toLowerCase();
      let slot = byModel.get(key);
      if (!slot) {
        slot = { row: { model, providers: [] }, ids: new Set() };
        byModel.set(key, slot);
        rows.push(slot.row);
      }
      if (!slot.ids.has(entry.id)) {
        slot.ids.add(entry.id);
        slot.row.providers.push({ id: entry.id, name: maskAccountName(entry.name), baseUrl: entry.baseUrl, excludedBy });
      }
    }
  }
  // sort 是稳定的：同样家数的模型保持池里的先后。
  return rows.sort((left, right) => Number(right.providers.length > 1) - Number(left.providers.length > 1));
}

/* —————————————— 内置厂商预设 —————————————— */

export type GatewayProtocol = GatewayPoolEntry["protocol"];
export type PresetSection = "sponsor" | "vendor" | "relay" | "local";

export type GatewayPreset = {
  key: string;
  name: string;
  baseUrl: string;
  protocol: GatewayProtocol;
  model: string;
  modelList: string[];
  section: PresetSection;
  /** 本机服务不校验 Key，预填一个占位值。 */
  defaultKey?: string;
  apiKeyUrl?: string;
};

/** 应用里通用预设之外、网关额外提供的几个：Anthropic 原生协议、xAI 和本机服务。 */
const GATEWAY_EXTRA_PRESETS: GatewayPreset[] = [
  {
    key: "anthropic",
    name: "Anthropic",
    baseUrl: "https://api.anthropic.com",
    protocol: "anthropicMessages",
    model: "claude-sonnet-5-5",
    modelList: ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"],
    section: "vendor",
    apiKeyUrl: "https://console.anthropic.com/settings/keys",
  },
  {
    key: "google-gemini",
    name: "Google Gemini",
    baseUrl: "https://generativelanguage.googleapis.com/v1beta",
    protocol: "gemini",
    model: "gemini-2.5-pro",
    modelList: ["gemini-2.5-pro", "gemini-2.5-flash"],
    section: "vendor",
    apiKeyUrl: "https://aistudio.google.com/apikey",
  },
  {
    key: "xai",
    name: "xAI",
    baseUrl: "https://api.x.ai/v1",
    protocol: "chatCompletions",
    model: "",
    modelList: [],
    section: "vendor",
    apiKeyUrl: "https://console.x.ai",
  },
  // Go 按月订阅，Zen 按量计费。网关按目录逐模型选协议，OpenAI 兼容模型会保留用户选定的 Responses。
  {
    key: "opencode-go",
    name: "OpenCode Go",
    baseUrl: "https://opencode.ai/zen/go/v1",
    protocol: "chatCompletions",
    model: "",
    modelList: [],
    section: "relay",
    apiKeyUrl: "https://opencode.ai/auth",
  },
  {
    key: "opencode-zen",
    name: "OpenCode Zen",
    baseUrl: "https://opencode.ai/zen/v1",
    protocol: "chatCompletions",
    model: "",
    modelList: [],
    section: "relay",
    apiKeyUrl: "https://opencode.ai/auth",
  },
  {
    key: "ollama",
    name: "Ollama",
    baseUrl: "http://127.0.0.1:11434/v1",
    protocol: "chatCompletions",
    model: "",
    modelList: [],
    section: "local",
    defaultKey: "ollama",
  },
  {
    key: "lm-studio",
    name: "LM Studio",
    baseUrl: "http://127.0.0.1:1234/v1",
    protocol: "chatCompletions",
    model: "",
    modelList: [],
    section: "local",
    defaultKey: "lm-studio",
  },
];

export function toGatewayPreset(preset: ProviderPreset, section: PresetSection): GatewayPreset {
  return {
    key: preset.id,
    name: preset.name,
    baseUrl: preset.baseUrl,
    protocol: preset.protocol,
    model: preset.model,
    modelList: preset.modelList ?? (preset.model ? [preset.model] : []),
    section,
    apiKeyUrl: preset.apiKeyUrl || preset.websiteUrl,
  };
}

/**
 * 「添加供应商」里的全部预设：赞助商单独一组放在最前（来自远端推荐清单，见 sponsorPresets），
 * 然后是厂商（官方 / 国内官方）、中转、本机。
 */
export function gatewayPresets(sponsors: ProviderPreset[] = []): GatewayPreset[] {
  const sponsorIds = new Set(sponsors.map((preset) => preset.id));
  const shared = PRESETS.filter((preset) => !sponsorIds.has(preset.id)).map((preset) =>
    toGatewayPreset(preset, preset.category === "official" || preset.category === "cn_official" ? "vendor" : "relay"));
  const vendors = [...GATEWAY_EXTRA_PRESETS.filter((preset) => preset.section === "vendor"), ...shared.filter((preset) => preset.section === "vendor")];
  const relays = [...GATEWAY_EXTRA_PRESETS.filter((preset) => preset.section === "relay"), ...shared.filter((preset) => preset.section === "relay")];
  return [
    ...sponsors.map((preset) => toGatewayPreset(preset, "sponsor")),
    ...vendors,
    ...relays,
    ...GATEWAY_EXTRA_PRESETS.filter((preset) => preset.section === "local"),
  ];
}

function normalizeUrl(url: string): string {
  return url.trim().replace(/\/+$/, "").toLowerCase();
}

/** 预设卡片上的副标题：地址的主机名（本机服务显示端口）。 */
export function presetHost(baseUrl: string): string {
  try {
    const url = new URL(baseUrl);
    return url.hostname === "127.0.0.1" || url.hostname === "localhost" ? `localhost:${url.port}` : url.hostname;
  } catch {
    return baseUrl;
  }
}

/** 已从这个预设添加过（看来源），或池里已有同一地址：卡片显示为已添加（仍可再加一个，比如第二个账号）。 */
export function presetAdded(payload: GatewayPayload | null, preset: GatewayPreset): boolean {
  const target = normalizeUrl(preset.baseUrl);
  return Boolean(payload?.pool.some((entry) => entry.source === `preset:${preset.key}` || normalizeUrl(entry.baseUrl) === target));
}

/** 新建 / 编辑供应商的表单。`keys` 每行一个，多个 Key 自动轮换；编辑时留空表示不改。 */
export type ProviderDraft = {
  name: string;
  baseUrl: string;
  keys: string;
  protocol: GatewayProtocol;
  model: string;
  modelList: string;
  /** 每百万 token 价格，空串表示不填。 */
  priceCurrency: string;
  priceInput: string;
  priceCached: string;
  priceOutput: string;
  fastPrice?: Pick<ProviderPrice, "fastMultiplier" | "fastInput" | "fastCachedInput" | "fastOutput">;
  /** 单独走的 HTTP 代理，空串表示不单独走代理（沿用系统代理）。 */
  proxy: string;
  /** 按模型的价格：新添加时按公开价格表自动查；不带表示不改。 */
  modelPrices?: Record<string, ProviderPrice> | null;
  /** 转发前移除托管生图工具（image_generation）：不支持生图的 Responses 中转用（#228）。 */
  stripImageGenerationTool?: boolean;
  subscriptionPolicy?: SubscriptionPolicy | null;
  /** 转发前移除 Responses 图片 `detail`：不认 OpenAI detail 扩展的上游用（#2870）。 */
  stripResponsesImageDetail?: boolean;
  /** 转发前移除 Responses `include` 里的 `output.encrypted_content`。 */
  stripResponsesOutputEncryptedContent?: boolean;
  /** 大图压缩：超过阈值的 base64 图片缩放转 JPEG。 */
  imageCompress?: import("./compat-toggle-options").ImageCompression;
  /** 上游 Zstd 请求体压缩（#3578）。 */
  zstdRequestCompression?: boolean;
  /** 供应商专属压缩模型（#3575）：空串沿用全局，"self" 跟随主模型。 */
  compactionModel?: string;
  /** 不向上游发送 `tool_search`：上游 400 时开启（#2868）。 */
  disableToolSearch?: boolean;
  localCompactionPromptAtEnd?: boolean;
  /** 供应商级 Multi-Agent 子代理协议默认（"" 自动 / "v1" / "v2"）（#3486）。 */
  multiAgent?: string;
  /** 供应商默认最大输出 tokens（空串表示未设置，沿用默认行为）。 */
  maxOutputTokens?: string;
  /** 自定义请求头（#3075）：测试、拉模型、实际请求都带上；不带表示不改。 */
  customHeaders?: ProviderHeaderRow[];
};

const NO_PRICE = { priceCurrency: "CNY", priceInput: "", priceCached: "", priceOutput: "", proxy: "", stripImageGenerationTool: false, stripResponsesImageDetail: false, stripResponsesOutputEncryptedContent: false, imageCompress: false, zstdRequestCompression: false, disableToolSearch: false, localCompactionPromptAtEnd: false, multiAgent: "", compactionModel: "", maxOutputTokens: "" };

export function providerDraftFromPreset(preset: GatewayPreset | null): ProviderDraft {
  if (!preset) return { name: "", baseUrl: "", keys: "", protocol: "chatCompletions", model: "", modelList: "", ...NO_PRICE };
  return {
    name: preset.name,
    baseUrl: preset.baseUrl,
    keys: preset.defaultKey ?? "",
    protocol: preset.protocol,
    model: preset.model,
    modelList: preset.modelList.join("\n"),
    ...NO_PRICE,
  };
}

/** 编辑已有供应商：Key 不回显（留空表示不改）。 */
export function providerDraftFromEntry(entry: GatewayPoolEntry): ProviderDraft {
  const { currency, input, cachedInput, output, ...fastPrice } = entry.price ?? {};
  return {
    name: entry.name,
    baseUrl: entry.baseUrl,
    keys: "",
    protocol: entry.protocol,
    model: entry.defaultModel || entry.models[0] || "",
    modelList: entry.models.join("\n"),
    priceCurrency: currency || "CNY",
    priceInput: String(input ?? ""),
    priceCached: String(cachedInput ?? ""),
    priceOutput: String(output ?? ""),
    fastPrice,
    proxy: entry.proxy ?? "",
    stripImageGenerationTool: entry.stripImageGenerationTool === true,
    subscriptionPolicy: entry.subscriptionPolicy == null ? entry.subscriptionPolicy : normalizeSubscriptionPolicy(entry.subscriptionPolicy),
    stripResponsesImageDetail: entry.stripResponsesImageDetail === true,
    stripResponsesOutputEncryptedContent: entry.stripResponsesOutputEncryptedContent === true,
    imageCompress: entry.imageCompress ?? false,
    zstdRequestCompression: entry.zstdRequestCompression === true,
    disableToolSearch: entry.disableToolSearch === true,
    localCompactionPromptAtEnd: entry.localCompactionPromptAtEnd === true,
    multiAgent: entry.multiAgent === "v1" || entry.multiAgent === "v2" ? entry.multiAgent : "",
    compactionModel: entry.compactionModel?.trim() ?? "",
    maxOutputTokens: entry.maxOutputTokens ? String(entry.maxOutputTokens) : "",
    customHeaders: providerHeaderRows(entry.customHeaders),
  };
}

/** 提交给后端的 `ProviderInput`。 */
export function providerInput(draft: ProviderDraft) {
  const parsedMaxOutput = draft.maxOutputTokens === undefined ? undefined : parseMaxOutputTokens(draft.maxOutputTokens);
  return {
    name: draft.name.trim(),
    baseUrl: draft.baseUrl.trim(),
    protocol: draft.protocol,
    keys: draft.keys.split(/\n/).map((line) => line.trim()).filter(Boolean),
    model: draft.model.trim(),
    modelList: splitModels(draft.modelList).join("\n"),
    price: priceFromDraft(draft),
    modelPrices: draft.modelPrices ?? null,
    proxy: draft.proxy.trim(),
    ...(draft.subscriptionPolicy !== undefined ? { subscriptionPolicy: draft.subscriptionPolicy } : {}),
    ...providerRelayOptions(draft),
    ...(draft.maxOutputTokens !== undefined
      ? { maxOutputTokens: parsedMaxOutput && Number.isFinite(parsedMaxOutput) ? parsedMaxOutput : 0 }
      : {}),
    ...(draft.customHeaders !== undefined ? { customHeaders: providerHeaderInputs(draft.customHeaders) } : {}),
  };
}

/** 常规编辑只提交改过的可选项。必填字段和默认价由后端在写锁内与打开时的值比较。 */
export function providerEditArgs(id: string, draft: ProviderDraft, original?: ProviderDraft) {
  const input = providerInput(draft);
  if (!original) return { id, input };
  const before = providerInput(original);
  const { name, baseUrl, protocol, modelList, model, price } = before;
  const baseline = { name, baseUrl, protocol, modelList, model, price };
  const changed = Object.entries(input).filter(([key, value]) => {
    if (key in baseline || (key === "customHeaders" && input.baseUrl !== baseUrl)) return true;
    return JSON.stringify(value) !== JSON.stringify(before[key as keyof typeof before]);
  });
  return { id, input: Object.fromEntries(changed), original: baseline };
}

/** 直连和共享池从同一表单创建供应商时使用相同的协议选项。 */
export function providerRelayOptions(draft: ProviderDraft) {
  return {
    stripImageGenerationTool: draft.stripImageGenerationTool === true,
    stripResponsesImageDetail: draft.stripResponsesImageDetail === true,
    stripResponsesOutputEncryptedContent: draft.stripResponsesOutputEncryptedContent === true,
    imageCompress: imageCompressionForProtocol(draft.imageCompress, draft.protocol),
    zstdRequestCompression: draft.zstdRequestCompression === true,
    disableToolSearch: draft.disableToolSearch === true,
    localCompactionPromptAtEnd: draft.localCompactionPromptAtEnd === true,
    multiAgent: draft.multiAgent === "v1" || draft.multiAgent === "v2" ? draft.multiAgent : "",
    compactionModel: draft.compactionModel?.trim() ?? "",
  };
}

function priceNumber(text: string): number {
  const value = Number(text.trim());
  return Number.isFinite(value) && value > 0 ? value : 0;
}

/** 三个价格都没填（或都是 0）时不带价格。 */
export function priceFromDraft(draft: ProviderDraft): ProviderPrice | null {
  const price = { currency: draft.priceCurrency || "CNY", input: priceNumber(draft.priceInput), cachedInput: priceNumber(draft.priceCached), output: priceNumber(draft.priceOutput) };
  if (!price.input && !price.cachedInput && !price.output) return null;
  return { ...price, ...draft.fastPrice };
}

/** 供应商代理设成这个值：不走任何代理，直接连上游（与后端 `relay_proxy::DIRECT_PROXY` 一致，#2760）。 */
export const DIRECT_PROXY = "direct";

export function isDirectProxy(proxy: string | undefined): boolean {
  return (proxy ?? "").trim().toLowerCase() === DIRECT_PROXY;
}

/** 只显示地址，无法解析的旧配置也不能把认证信息带到界面。 */
export function proxyDisplayAddress(value: string): string {
  try {
    const url = new URL(value);
    if (url.host && /^(https?|socks4a?|socks5h?):$/.test(url.protocol)) {
      return `${url.protocol}//${url.host}`;
    }
  } catch {
    // 无效地址不回显。
  }
  return "—";
}

/** 代理地址格式错误时返回中文错误原文；留空或直连都合法。 */
export function proxyAddressError(proxy: string): string | null {
  const value = proxy.trim();
  if (!value || isDirectProxy(value)) return null;
  const error = "代理地址要写成 http://主机:端口（也支持 https://、SOCKS4/4A 与 SOCKS5/5H）";
  if (!/^(https?|socks4a?|socks5h?):\/\/\S+$/i.test(value)) return error;
  try {
    return new URL(value).hostname ? null : error;
  } catch {
    return error;
  }
}

/** 表单校验：返回中文错误原文，没问题返回 null。编辑时可以不填 Key。 */
export function validateProviderDraft(draft: ProviderDraft, editing = false): string | null {
  if (!draft.name.trim()) return "请填写名称";
  if (!/^https?:\/\/\S+$/i.test(draft.baseUrl.trim())) return "地址要以 http:// 或 https:// 开头";
  if (!editing && !draft.keys.trim()) return "请填写 API Key";
  if (!draft.model.trim() && splitModels(draft.modelList).length === 0) return "至少填一个模型";
  if (draft.maxOutputTokens !== undefined && Number.isNaN(parseMaxOutputTokens(draft.maxOutputTokens))) {
    return "最大输出 tokens 要写成正整数，或 8k / 64k 这样的写法";
  }
  return proxyAddressError(draft.proxy) ?? providerHeadersValidationMessage(draft.customHeaders ?? []);
}

/* —————————————— 用量 —————————————— */

export type UsageCounts = {
  tokenMeteredCalls?: number;
  calls: number;
  errors: number;
  inputTokens: number;
  outputTokens: number;
  cachedTokens: number;
  cacheWriteTokens?: number;
  /** Newer backends use these to distinguish an unreported cache field from zero. */
  cachedTokensKnownCalls?: number;
  /** Input tokens from requests that reported cache-read fields, used as the hit-rate denominator. */
  cachedTokensKnownInputTokens?: number;
  cacheWriteKnownCalls?: number;
  reasoningTokens: number;
  /** 记了耗时的请求的总耗时；旧版后端和旧数据没有。 */
  durationMs?: number;
  timedCalls?: number;
  /** 其中成功的生图请求；旧版后端没有，没有时也不写（视为 0）。 */
  images?: number;
};
export type UsageCost = { currency: string; amount: number };
export type UsageDay = UsageCounts & { date: string };
/** `costs` 只含填了价格的部分，旧版后端没有。 */
export type UsageGroup = UsageCounts & { key: string; label: string; activeProviderId?: string; costs?: UsageCost[] };

/** 账号摘要仅作明细筛选键，旧记录没有名字时显示供应商短名。 */
export function usageProviderLabel(key: string, label?: string) {
  return maskAccountName(label?.trim() || key.split("~identity:", 1)[0]);
}

export type UsageHour = UsageCounts & { hour: number };
export type UsageRouteDay = UsageCounts & { date: string; agent: string; providerId: string; provider: string; model: string };
export type UsageSummary = {
  hours?: UsageHour[];
  dailyRoutes?: UsageRouteDay[];
  observedDateRange?: { first: string; last: string };
  totals: UsageCounts;
  days: UsageDay[];
  byAgent: UsageGroup[];
  byProvider: UsageGroup[];
  byModel: UsageGroup[];
  costs: UsageCost[];
};
export type ProviderBalance = { providerId: string; provider: string; baseUrl: string; balanceRevision?: string; amount?: number | null; currency: string; error?: string | null; note?: string | null };
export type UsageRange = "today" | "yesterday" | "7d" | "30d" | "all";

/** 本地日历范围，含起点、不含终点。昨天可能有 23 或 25 小时。 */
export function usageRangeBounds(range: UsageRange, now: Date = new Date()) {
  const days = { today: 1, yesterday: 2, "7d": 7, "30d": 30, all: 0 }[range];
  const midnight = (offset: number) => new Date(now.getFullYear(), now.getMonth(), now.getDate() + offset).getTime();
  return { sinceMs: days ? midnight(1 - days) : null, untilMs: range === "yesterday" ? midnight(0) : null };
}

/** 请求页的供应商筛选：`unknown` 为真表示「未知」（没有供应商归属的请求），和 null（全部供应商）是两种状态。 */
export type RelayFilter = { id: string; label: string; unknown?: boolean };

/** 统计表点一行带进来的供应商筛选：空 id 是「未知」行，不能当成没有筛选。 */
export function relayFilterFromFocus(focus: { relayId?: string; relayLabel?: string; relayUnknown?: boolean }): RelayFilter | null {
  if (focus.relayUnknown) return { id: "", label: focus.relayLabel || "", unknown: true };
  return focus.relayId ? { id: focus.relayId, label: usageProviderLabel(focus.relayId, focus.relayLabel) } : null;
}

/** 读请求日志时的供应商参数：「未知」单独传 relayUnknown，普通供应商仍按 id 精确筛。 */
export function relayFilterArgs(filter: RelayFilter | null): { relayId: string | null; relayUnknown: boolean } {
  return filter?.unknown ? { relayId: null, relayUnknown: true } : { relayId: filter?.id || null, relayUnknown: false };
}

/** 一条请求的费用：不到一分钱时多留几位，免得都显示成 0.00。 */
export function formatRequestCost(cost: UsageCost): string {
  if (cost.amount <= 0) return "—";
  if (cost.amount >= 0.01) return formatMoney(cost.amount, cost.currency);
  return `${currencySymbol(cost.currency)}${cost.amount.toPrecision(2)}`;
}

/** 23M / 2.2M / 158K / 940。 */
export function formatTokens(value: number): string {
  if (value >= 1_000_000_000) return `${trimNumber(value / 1_000_000_000)}B`;
  if (value >= 1_000_000) return `${trimNumber(value / 1_000_000)}M`;
  if (value >= 1_000) return `${trimNumber(value / 1_000)}K`;
  return String(value);
}

function trimNumber(value: number): string {
  return value >= 100 ? value.toFixed(0) : value >= 10 ? value.toFixed(0) : value.toFixed(1).replace(/\.0$/, "");
}

export function currencySymbol(currency: string): string {
  switch (currency.toUpperCase()) {
    case "CNY":
      return "¥";
    case "USD":
      return "$";
    case "EUR":
      return "€";
    default:
      return `${currency.toUpperCase()} `;
  }
}

export function formatMoney(amount: number, currency: string): string {
  const formatted = Number.isFinite(amount)
    ? amount.toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 })
    : amount.toFixed(2);
  return `${currencySymbol(currency)}${formatted}`;
}

/** 缓存命中率（命中的输入 / 全部输入），没有输入时为 null。 */
export function cacheHitRate(counts: UsageCounts): number | null {
  const ratio = (input: number) => input > 0
    ? Math.min(1, Math.max(0, counts.cachedTokens / input))
    : null;
  if (counts.cachedTokensKnownCalls !== undefined) {
    if (counts.cachedTokensKnownCalls === 0 && counts.calls > 0) return null;
    if (counts.cachedTokensKnownCalls > 0) {
      const input = counts.cachedTokensKnownInputTokens ?? 0;
      return ratio(input);
    }
  }
  return ratio(counts.inputTokens);
}

/** 输入中没有缓存的部分。缓存写入已经包含在 inputTokens 里。 */
export function uncachedInputTokens(counts: UsageCounts): number {
  const cacheWrite = cacheWriteKnown(counts) ? counts.cacheWriteTokens ?? 0 : 0;
  return Math.max(0, counts.inputTokens - counts.cachedTokens - cacheWrite);
}

/** 缓存写入是否由上游明确上报。旧版后端没有该字段时沿用旧的可见性。 */
export function cacheWriteKnown(counts: UsageCounts): boolean {
  return counts.cacheWriteKnownCalls === undefined
    ? (counts.cacheWriteTokens ?? 0) > 0
    : counts.calls > 0 && counts.cacheWriteKnownCalls === counts.calls;
}

/** 平均耗时（毫秒）；没有计时数据时为 null。 */
export function averageDuration(counts: UsageCounts): number | null {
  return counts.timedCalls ? (counts.durationMs ?? 0) / counts.timedCalls : null;
}

/** 多币种费用连起来：`$3.22 + ¥1.50`；没有费用为空串。 */
export function costText(costs: UsageCost[] | undefined): string {
  return (costs ?? []).filter((cost) => cost.amount > 0).map((cost) => formatMoney(cost.amount, cost.currency)).join(" + ");
}

/** 柱状图的纵轴上限：取 1 / 2 / 5 × 10ⁿ 里不小于最大值的那个，刻度好读。 */
export function niceCeiling(value: number): number {
  if (value <= 0) return 1;
  const power = 10 ** Math.floor(Math.log10(value));
  for (const step of [1, 2, 5, 10]) {
    if (step * power >= value) return step * power;
  }
  return 10 * power;
}

/** 这段时间里的用量概况：有请求的天数、单日峰值（按 token）、有请求的日子的日均 token。 */
export function usageDayStats(days: UsageDay[]): { activeDays: number; peak: UsageDay | null; dailyAverage: number } {
  const active = days.filter((day) => day.calls > 0);
  const total = (day: UsageDay) => day.inputTokens + day.outputTokens;
  const peak = active.reduce<UsageDay | null>((best, day) => (!best || total(day) > total(best) ? day : best), null);
  const sum = active.reduce((acc, day) => acc + total(day), 0);
  return { activeDays: active.length, peak, dailyAverage: active.length ? sum / active.length : 0 };
}

/** 横轴标签：最多 `count` 个，均匀分布，总是包含第一天和最后一天。 */
export function axisLabelIndexes(length: number, count = 7): number[] {
  if (length <= 0) return [];
  if (length <= count) return Array.from({ length }, (_, index) => index);
  const step = (length - 1) / (count - 1);
  return Array.from(new Set(Array.from({ length: count }, (_, index) => Math.round(index * step))));
}

/** `2026-09-01` → `9月1日` / `Sep 1`（界面按语言选）。 */
export function shortDate(date: string, english = false): string {
  const [, month, day] = date.split("-").map(Number);
  if (!month || !day) return date;
  if (english) return `${["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][month - 1]} ${day}`;
  return `${month}月${day}日`;
}

/* —————————————— 会话 —————————————— */

export const SESSION_AGENTS = ["codex", "claude", "opencode", "grok"] as const;
export type SessionAgent = (typeof SESSION_AGENTS)[number];
/** `surface: "desktop"` 是 Claude Desktop 里的会话；`resumeId` 是在终端恢复时用的 id（Desktop 会话与列表 id 不同）。 */
export type AgentSessionView = {
  agent: SessionAgent; id: string; title: string; cwd: string; updatedAtMs: number;
  surface?: "desktop"; archived?: boolean; resumeId?: string; path?: string; dbPath?: string; readOnly?: boolean;
};

/** 合并各 Agent 的会话：按更新时间倒序，按 Agent 和关键词（标题、目录、id）过滤。 */
export function filterSessions(sessions: AgentSessionView[], agent: SessionAgent | "all", query: string): AgentSessionView[] {
  const needle = query.trim().toLowerCase();
  return sessions
    .filter((session) => agent === "all" || session.agent === agent)
    .filter((session) => !needle || [session.title, session.cwd, session.id].some((value) => value.toLowerCase().includes(needle)))
    .sort((left, right) => right.updatedAtMs - left.updatedAtMs);
}

/** `/Users/me/code/app` → `~/code/app`；太长时只留最后两级。 */
export function shortPath(path: string, home = ""): string {
  // Windows 上 Codex 记录的 cwd 带 `\\?\` 长路径前缀（#3030），显示时去掉。
  let text = path.trim().replace(/^\\\\\?\\UNC\\/, "\\\\").replace(/^\\\\\?\\(?=[A-Za-z]:)/, "");
  if (home && text.startsWith(home)) text = `~${text.slice(home.length)}`;
  else text = text.replace(/^\/Users\/[^/]+/, "~").replace(/^\/home\/[^/]+/, "~");
  const separator = !text.includes("/") && text.includes("\\") ? "\\" : "/";
  const parts = text.split(/[\\/]/).filter(Boolean);
  return parts.length > 4 ? `…${separator}${parts.slice(-2).join(separator)}` : text;
}

/** 相对时间：刚刚 / N 分钟前 / N 小时前 / N 天前 / 日期。返回中文模板与参数，界面再翻译。 */
export function relativeTime(ms: number, now: number): { text: string; args: Array<string | number> } {
  const diff = Math.max(0, now - ms);
  const minute = 60_000;
  if (diff < minute) return { text: "刚刚", args: [] };
  if (diff < 60 * minute) return { text: "{0} 分钟前", args: [Math.floor(diff / minute)] };
  if (diff < 24 * 60 * minute) return { text: "{0} 小时前", args: [Math.floor(diff / (60 * minute))] };
  if (diff < 30 * 24 * 60 * minute) return { text: "{0} 天前", args: [Math.floor(diff / (24 * 60 * minute))] };
  const date = new Date(ms);
  return { text: "{0}", args: [`${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, "0")}-${String(date.getDate()).padStart(2, "0")}`] };
}

/**
 * 名字里的邮箱。前面紧挨着 `*` 等字符的不算（那是已经打过码的邮箱尾巴），保证打码可以重复调用。
 * 不用后行断言 `(?<!…)`：旧版系统 WebKit（16.4 以前的版本）不支持，模块一加载就抛 SyntaxError，
 * 整个管理器白屏 / 黑屏（#2753）。改成把前一个字符（或行首）捕获进第 1 组，替换时原样放回。
 */
const EMAIL_PATTERN = /(^|[^A-Za-z0-9._%+*-])([A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,})/g;

function maskEmailsIn(text: string): string {
  return text.replace(EMAIL_PATTERN, (_match, lead: string, email: string) => lead + maskEmail(email));
}

/** 供应商名的短写法：`·` 前那段（「ChatGPT Pro · 邮箱」→「ChatGPT Pro」），完整名放在悬停提示里。 */
export function shortProviderName(name: string): string {
  return name.split("·")[0].trim() || name;
}

/**
 * 订阅账号的显示名打码：「ChatGPT Pro · me@example.com」「Copilot · octocat」这类名字里的账号部分只露头尾，
 * 名字里出现的邮箱也一样。只在显示时处理，存储的名字不变；普通供应商名不受影响。
 */
export function maskAccountName(name: string): string {
  const masked = maskEmailsIn(name);
  const match = /^((?:ChatGPT|Copilot|SuperGrok|GitHub Copilot)[^·]*·\s*)(.+)$/.exec(masked);
  // 已经打过码的（带 *）原样返回：名字可能先打码再传给头像等组件，再打一次会变形。
  if (!match || match[2].includes("@") || match[2].includes("*")) return masked;
  return match[1] + maskToken(match[2].trim());
}

/**
 * 一段提示文字里的账号打码：邮箱一律打码，「」里的供应商名按 `maskAccountName` 处理。
 * 后端的提示（如「已添加「ChatGPT Pro · me@example.com」」）原样弹 toast 前用它过一遍。
 */
export function maskAccountText(text: string): string {
  // 按「」切开分别处理，避免已经打过码的邮箱被再打一次。
  return text
    .split(/(「[^」]+」)/)
    .map((part) => (part.startsWith("「") && part.endsWith("」")
      ? `「${maskAccountName(part.slice(1, -1))}」`
      : maskEmailsIn(part)))
    .join("");
}

function maskEmail(email: string): string {
  const at = email.indexOf("@");
  return `${maskToken(email.slice(0, at))}${email.slice(at)}`;
}

/** 4 个字符以内只留第一个；更长的留头两个、尾两个，中间固定 4 个星号（不暴露长度）。 */
function maskToken(value: string): string {
  const chars = [...value];
  if (chars.length <= 4) return `${chars[0] ?? ""}***`;
  return `${chars.slice(0, 2).join("")}****${chars.slice(-2).join("")}`;
}

/* —————————————— 从直连模式导入 —————————————— */

export type ImportSource = "codex" | "claude" | "ccswitch" | "claudemom" | "magpie" | "grok" | "opencode" | "aggregate";
export type ImportCandidate = { source: ImportSource; id: string; name: string; imported: boolean };

/** 能导入网关的供应商（不含官方登录账号）：已导入过的标 `imported`。 */
export function importCandidates(payload: GatewayPayload | null): ImportCandidate[] {
  const pooled = (source: string, id: string) => Boolean(payload?.pool.some((entry) => entry.source === `${source}:${id}`));
  const plain = (source: ImportSource, items: Array<{ id: string; name: string }> | undefined) =>
    (items ?? []).map((item) => ({ source, id: item.id, name: item.name, imported: pooled(source, item.id) }));
  return [
    ...plain("codex", payload?.codexProviders),
    ...(payload?.codexAggregates ?? []).map((item) => ({ source: "aggregate" as const, id: item.id, name: item.name, imported: item.imported })),
    ...plain("claude", payload?.claudeProviders),
    ...plain("ccswitch", payload?.ccSwitchClaude),
    ...plain("claudemom", payload?.claudeMomProfiles),
    ...plain("magpie", payload?.magpieProviders),
    ...plain("grok", payload?.grokProfiles),
    ...plain("opencode", payload?.opencodeKeys),
  ];
}

/** 「把 Magpie 当作一个上游」那一条在后端的 id（`magpie_import::GATEWAY_ID`）。 */
export const MAGPIE_UPSTREAM_ID = "@gateway";

/**
 * 还没导入、默认会去导的那些。别的来源就是没导入的条目；Magpie 的两种方式二选一，默认是当作一个上游：
 * Magpie 里已经有任何一条导入过（不管哪种方式）就不再算；否则只算「当作上游」那一条，
 * 没有那一条（旧版后端）才算可复制的各家。导入弹窗的默认勾选、各处的「还有 N 个没导」都按这个来。
 */
export function pendingImports(payload: GatewayPayload | null): ImportCandidate[] {
  const candidates = importCandidates(payload);
  const magpie = candidates.filter((item) => item.source === "magpie");
  const magpieDone = magpie.some((item) => item.imported);
  const upstream = magpie.find((item) => item.id === MAGPIE_UPSTREAM_ID);
  return candidates.filter((item) => {
    if (item.imported) return false;
    if (item.source !== "magpie") return true;
    if (magpieDone) return false;
    return upstream ? item === upstream : true;
  });
}

/** 还没导入网关的供应商数（引导卡片用）。 */
export function pendingImportCount(payload: GatewayPayload | null): number {
  return pendingImports(payload).length;
}

/* —————————————— 模型收藏 —————————————— */

/** `<供应商 id>/<模型>` 是哪个模型的固定那份：返回裸模型名；不是固定写法返回 null。 */
function pinnedBare(payload: GatewayPayload | null, model: string): string | null {
  const slash = model.indexOf("/");
  if (slash <= 0) return null;
  const id = model.slice(0, slash).toLowerCase();
  const rest = model.slice(slash + 1);
  const entry = agentPoolProviders(payload).find((item) => item.id.toLowerCase() === id);
  return entry && entry.models.some((known) => known.toLowerCase() === rest.toLowerCase()) ? rest : null;
}

/** 这个模型在各家名下固定的那几份。 */
function pinnedCopies(payload: GatewayPayload | null, bare: string): string[] {
  const serving = servingProviders(payload, bare);
  return serving.length > 1 ? serving.map((entry) => `${entry.id}/${bare}`) : [];
}

/**
 * 收藏按模型名存。旧版本收藏的是裸名，那时多家都有的模型只有一份；现在每家名下各一份 `<供应商 id>/<模型>`。
 * 兼容：某个模型还没有任何「固定那份」被单独收藏过时，裸名收藏同时点亮它在各家名下的那几份（和「自动」那份）。
 */
export function isFavoriteModel(favorites: string[], model: string, payload: GatewayPayload | null): boolean {
  if (favorites.includes(model)) return true;
  const bare = pinnedBare(payload, model);
  if (!bare || !favorites.some((item) => item.toLowerCase() === bare.toLowerCase())) return false;
  return !pinnedCopies(payload, bare).some((copy) => favorites.includes(copy));
}

/** 切换收藏。取消一份时只取消这一份：裸名兼容点亮的那几份先展开成各自的收藏再去掉这一份。 */
export function toggleFavoriteModel(favorites: string[], model: string, payload: GatewayPayload | null): string[] {
  if (!isFavoriteModel(favorites, model, payload)) return [...favorites, model];
  const bare = pinnedBare(payload, model);
  if (bare && !favorites.includes(model)) {
    // 这一份是被旧的裸名收藏点亮的：其余几家的那份改成单独收藏，「自动」那份（裸名）保留。
    const others = pinnedCopies(payload, bare).filter((copy) => copy !== model && !favorites.includes(copy));
    return [...favorites, ...others];
  }
  const next = favorites.filter((item) => item !== model);
  // 取消的是裸名（「自动」那份或旧收藏）：之前靠它点亮的各家那几份，改成单独收藏留着。
  const copies = pinnedCopies(payload, model);
  if (copies.length && !copies.some((copy) => favorites.includes(copy))) return [...next, ...copies];
  return next;
}

/* —————————————— 路由：自动组、隐藏成员 —————————————— */

/** 这个裸模型名现在走不走自动组：自动建组开着、这个自动组没被隐藏（与后端 `active_auto_group` 一致）。 */
export function activeAutoGroup(payload: GatewayPayload | null, model: string): AutoGroupEntry | null {
  if (!payload || payload.gateway.autoModels === false) return null;
  const found = payload.autoGroups?.find((group) => group.name.toLowerCase() === model.toLowerCase());
  return found && !found.hidden ? found : null;
}

/** 隐藏了成员的组（自建的、生效中的自动组）里，不再单独出现在模型列表里的模型（小写）。 */
export function unlistedModels(payload: GatewayPayload | null): Set<string> {
  const hidden = new Set<string>();
  const add = (group: GatewayGroupEntry) => {
    for (const member of group.members) {
      const model = member.model.trim();
      if (model && !model.includes("*") && !model.startsWith(GROUP_MODEL_PREFIX)) hidden.add(model.toLowerCase());
    }
  };
  for (const group of payload?.groups ?? []) if (!group.disabled && group.hideMembers) add(group);
  if (payload?.gateway.autoModels !== false) {
    for (const group of payload?.autoGroups ?? []) {
      if (group.hideMembers && !group.hidden && !payload?.nativeModelDefaults?.[group.name.toLowerCase()]) add(group);
    }
  }
  return hidden;
}

/** 组成员指向的具体上游：`<供应商 id>/<模型>` 或只有一家的裸模型名才有；多家的裸名、组、通配符返回 null。 */
export function memberTarget(payload: GatewayPayload | null, model: string): { entry: GatewayPoolEntry; model: string } | null {
  const qualified = qualifiedProvider(payload, model.trim());
  if (qualified) return qualified;
  const serving = servingProviders(payload, model);
  return serving.length === 1 ? { entry: serving[0], model: model.trim() } : null;
}

/** 「按模型批量添加」里一个模型下的一家供应商：`member` 是加进组里的成员值，`added` 表示组里已经有它。 */
export type BatchMemberCandidate = { providerId: string; name: string; baseUrl: string; member: string; added: boolean };
export type BatchMemberRow = { model: string; candidates: BatchMemberCandidate[] };

/**
 * 「按模型批量添加」（#2823）：每个模型列出池里提供它的供应商，勾选后一次加成组成员。
 * 成员值与模型选择器一致：多家都有的模型写成 `<供应商 id>/<模型>` 固定到这一家，只有一家的用裸名。
 */
export function batchMemberRows(payload: GatewayPayload | null, members: GroupMember[]): BatchMemberRow[] {
  const taken = new Set<string>();
  for (const member of members) {
    const target = memberTarget(payload, member.model);
    if (target) taken.add(`${target.entry.id}/${target.model}`.toLowerCase());
  }
  return modelDispatch(payload).map((row) => {
    const pinned = row.providers.length > 1 || Boolean(disabledGroup(payload, row.model));
    return {
      model: row.model,
      candidates: row.providers.map((provider) => ({
        providerId: provider.id,
        name: provider.name,
        baseUrl: provider.baseUrl,
        member: pinned ? `${provider.id}/${row.model}` : row.model,
        added: taken.has(`${provider.id}/${row.model}`.toLowerCase()),
      })),
    };
  });
}

/** 把勾选的成员追加到组里：已有的（按成员值，不分大小写）跳过，新成员权重为 1。 */
export function appendGroupMembers(members: GroupMember[], models: string[]): GroupMember[] {
  const seen = new Set(members.map((member) => member.model.toLowerCase()));
  const next = [...members];
  for (const model of models) {
    const key = model.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    next.push({ model, weight: 1 });
  }
  return next;
}

export type QuotaObservation = { cardResetAtMs?: number; windowMinutes: number | null; usedPercent: number; resetsAtMs: number | null; observedAtMs: number };
