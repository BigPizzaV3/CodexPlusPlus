/** 供应商「兼容选项」开关表：网关供应商编辑弹窗和直连供应商编辑页共用，文案只写一份。
 *
 * 每个开关声明适用的上游协议：Responses 专属的兼容项不显示在其它协议的供应商上；大图压缩在
 * 后端对 Responses 与 Chat Completions 都生效（压缩发生在协议转换之后，Chat 形态的
 * `image_url.url` 同样会处理），两种协议都显示。Anthropic Messages / Gemini 的上游图片形态
 * （`source.data` / `inlineData`）暂不压缩，不显示。 */
export type ImageCompression = boolean | "history";
export type CompatToggleKey = "stripImageGenerationTool" | "stripResponsesImageDetail" | "stripResponsesOutputEncryptedContent" | "imageCompress" | "zstdRequestCompression" | "disableToolSearch";
export type CompatValues = Partial<Record<Exclude<CompatToggleKey, "imageCompress">, boolean>> & {
  imageCompress?: ImageCompression;
};

export function imageCompressionForProtocol(mode: ImageCompression | undefined, protocol?: string): ImageCompression {
  return mode === "history" && protocol && protocol !== "responses" ? false : mode ?? false;
}

/** 开关适用的上游协议（RelayProtocol 的子集）。 */
export type CompatToggleProtocol = "responses" | "chatCompletions" | "anthropicMessages" | "gemini";

export type CompatToggleOption = {
  key: CompatToggleKey;
  title: string;
  /** 两边都成立的说明。 */
  description: string;
  /** 只对直连供应商成立的补充（走本地代理、需要重启等）。 */
  directNote: string;
  /** 直连编辑页里这一行的定位类名（分区跳转、测试用）。 */
  fieldClass: string;
  /** 允许显示该开关的上游协议；其它协议下不渲染。 */
  protocols: CompatToggleProtocol[];
};

export const COMPAT_TOGGLE_OPTIONS: CompatToggleOption[] = [
  {
    key: "stripImageGenerationTool",
    title: "移除请求里的托管生图工具（image_generation）",
    description: "Codex 每次请求都会带上托管生图工具，不支持生图的中转会整条请求返回 403 或报错。开启后转发前从 tools 里去掉它（及指向它的 tool_choice）。",
    directNote: "请求改走本地代理；Codex 里将无法调用内置生图。",
    fieldClass: "relay-field-strip-image-generation",
    protocols: ["responses"],
  },
  {
    key: "stripResponsesImageDetail",
    title: "移除 Responses 图片 detail 字段",
    description: "部分 Responses 上游不认 OpenAI 的 input_image.detail，只会返回泛化的参数错误。开启后转发前从普通消息和工具输出里的图片块删除 detail。",
    directNote: "请求改走本地代理。",
    fieldClass: "relay-field-strip-responses-image-detail",
    protocols: ["responses"],
  },
  {
    key: "stripResponsesOutputEncryptedContent",
    title: "不发送 output.encrypted_content（上游不支持时开启）",
    description: "部分严格 Responses 上游不接受 Codex 请求 include 里的 output.encrypted_content，会整条返回 400。开启后只删除这一项，保留 reasoning.encrypted_content 和其他项；Kimi 地址或模型名会自动处理。",
    directNote: "请求改走本地代理。",
    fieldClass: "relay-field-strip-responses-output-encrypted-content",
    protocols: ["responses"],
  },
  {
    key: "imageCompress",
    title: "大图压缩",
    description: "长会话或切换供应商后，Codex 自动截图历史可能把请求体撑过上游中转的大小上限，返回 HTTP 413（Request Entity Too Large）。开启后转发前把超过 256KB 的 base64 图片缩放到最长边 1600px 并转成 JPEG（质量 60），压缩失败或非图片时原样放行；不影响外部图片 URL。",
    directNote: "请求改走本地代理。",
    fieldClass: "relay-field-image-compress",
    protocols: ["responses", "chatCompletions"],
  },
  {
    key: "zstdRequestCompression",
    title: "上游 Zstd 请求体压缩",
    description: "转发 HTTP JSON 请求体到上游前以 Zstd（Level 3）无损压缩并附带 Content-Encoding: zstd，可减少长上下文上传流量与耗时，也能缓解长会话、切换供应商后因请求体过大导致的上游 HTTP 413；仅对支持 Zstd 的上游（如 Sub2API）开启。遇上游返回 415 不支持时自动回退未压缩重发，不影响 SSE 流式响应与 WebSocket。",
    directNote: "请求改走本地代理。",
    fieldClass: "relay-field-zstd-request-compression",
    protocols: ["responses", "chatCompletions", "anthropicMessages", "gemini"],
  },
  {
    key: "disableToolSearch",
    title: "不发送 tool_search（上游不支持时开启）",
    description: "部分第三方 Responses 上游不认 Codex 的托管工具 tool_search，供应商测试能通过，但实际聊天会返回 400（tool type \"tool_search\" is not supported）。开启后模型目录关闭 supports_search_tool，Codex 改为直接列出 MCP 工具。",
    directNote: "Kimi 官方地址会自动处理。重启 Codex 后生效。",
    fieldClass: "relay-field-disable-tool-search",
    protocols: ["responses"],
  },
];

/** 按上游协议过滤要显示的开关；不传协议时返回全部（保持旧调用行为）。 */
export function visibleCompatToggleOptions(protocol: string | undefined): CompatToggleOption[] {
  if (!protocol) return COMPAT_TOGGLE_OPTIONS;
  return COMPAT_TOGGLE_OPTIONS.filter((option) => (option.protocols as readonly string[]).includes(protocol));
}
