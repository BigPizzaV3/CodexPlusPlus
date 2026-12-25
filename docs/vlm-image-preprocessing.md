# VLM 图片预处理与多协议支持

当目标模型本身不支持视觉输入（或用户希望先用专门的视觉模型识图再把文字描述交给主模型）时，可以在供应商中按模型配置 `modelVlm`：

- `send-as-is`（默认）：图片原样发给主模型；
- `strip`：剥离图片并替换为 `[图片已省略]`，不调用 VLM；
- `vlm`：在请求发往主模型前，先调用 VLM 分析图片并将文字描述注入对应消息，再剥离原图块。

该能力对 **Chat Completions、Responses、Anthropic Messages** 目标模型均生效，同时适用于直连模式与本地服务（聚合模式）。

## 复用已配置供应商 vs 自定义连接

VLM 辅助请求支持两种配置方式：

1. **复用已配置供应商（推荐，`vlmProviderId`）**
   - 直接指定已在「共享供应商」或「直连供应商」中配置好的供应商 ID；
   - 自动复用该供应商的 **协议、Base URL、API Key（聚合多 Key 池下自动跳过冷却/已临时停用的 Key）、认证头风格、自定义请求头、独立代理与平台专用头（如 OpenCode Go 的 `x-opencode-session`）**；
   - `vlmModel` 填写该供应商提供的视觉模型名（留空时回退该供应商默认模型）；
   - 如需覆盖该供应商的默认协议或图片编码方式，仍可单独指定 `vlmProtocol` / `vlmImageEncoding`；`vlmBaseUrl` 与 `vlmApiKey` 留空即可继承，填写则覆盖。
2. **自定义连接（`vlmProviderId` 留空）**
   - 手动填写 `vlmBaseUrl`、`vlmModel`、`vlmApiKey`（免鉴权本机服务可配合自定义请求头或复用免鉴权供应商）；
   - 配合 `vlmProtocol` 与 `vlmImageEncoding` 适配任意视觉接口。

## 支持的 VLM 协议（`vlmProtocol`）

| 值 | 含义 | 默认端点路径 | 认证与响应解析 |
| --- | --- | --- | --- |
| `""` / `"auto"` | 自动（默认） | 复用供应商时跟随供应商协议；自定义连接默认走 `chatCompletions` | 跟随目标协议 |
| `"chatCompletions"` | OpenAI Chat Completions | `{baseUrl}/chat/completions`（末尾已是 `/chat/completions` 时原样保留） | `Authorization: Bearer`；解析 `choices[0].message.content`（兼容字符串与文本块数组） |
| `"anthropicMessages"` | Anthropic Messages | 按 `anthropic_messages_url` 归一化为 `{baseUrl}/v1/messages` 或 `{baseUrl}/messages`（末尾带 `#` 禁用自动补 `/v1`） | 默认 `x-api-key` + `anthropic-version: 2023-06-01`（复用供应商时遵循 `anthropicAuthHeader`）；解析 `content[].text` |
| `"responses"` | OpenAI Responses API | `{baseUrl}/responses`（末尾已是 `/responses` 时原样保留） | `Authorization: Bearer`；解析 `output_text` 或 `output[].content[].text` |

> **OpenCode Go / Zen 适配说明**：当 `vlmBaseUrl`（或复用的供应商地址）属于 `opencode.ai`（例如 `https://opencode.ai/zen/go/v1`）且最终 VLM 协议为 `anthropicMessages` 时，Codex++ 会自动把请求发往 `https://opencode.ai/inference/go/anthropic/v1/messages` 并附带稳定的 `x-opencode-session` / `x-opencode-session-id` 请求头，无需额外部署本地格式转换代理。

## 支持的图片编码方式（`vlmImageEncoding`）

| 值 | 含义 | 适用场景 |
| --- | --- | --- |
| `""` / `"auto"` | 自动（默认） | `chatCompletions` / `responses` 原样发送 `data:` URL 或 `http(s)://` URL；`anthropicMessages` 将 `data:` URL 转为 `{type:"image", source:{type:"base64", media_type, data}}`，将 `http(s)://` URL 转为 `{type:"image", source:{type:"url", url}}` |
| `"dataUrl"` | Data URL (`data:<mime>;base64,...`) | 强制使用内嵌 base64 data URL；若会话中的原图是 `http(s)://` 链接，自动下载后转为 data URL（Anthropic 协议下同步解出 `base64` 源） |
| `"base64"` | Base64 图片块 | 适合 Anthropic Messages 上游（即使会话原图是 `http(s)://` 链接，也先拉取并转为 Anthropic `source.type = "base64"`，不依赖上游访问外网图片）；在 Chat / Responses 下以标准 base64 data URL 发送 |
| `"httpUrl"` | HTTP(S) 图片 URL | 适合明确拒绝 `data:` base64、仅接受 `http(s)://` 图片链接的 Chat Completions / Responses / Anthropic 上游；遇到本地截图等 `data:` 图片时不会盲发触发上游 400，而是直接提示图片编码不兼容 |

## 典型配置示例

### 1. OpenCode Go `deepseek-v4.1-flash`（Anthropic Messages + base64）

OpenCode Go 的 `deepseek-v4.1-flash` 在 OpenAI `/chat/completions` 上拒绝 base64 `image_url` data URL，但在 `/anthropic/v1/messages` 上支持 base64 图片块：

- **复用已配置的 OpenCode Go 供应商**：
  - `vlmProviderId`: `"opencode-go"`（填你自己的共享/直连供应商 ID）
  - `vlmModel`: `"deepseek-v4.1-flash"`
  - `vlmProtocol`: `"anthropicMessages"`
  - `vlmImageEncoding`: `"auto"` 或 `"base64"`
- **或手动填写连接**：
  - `vlmBaseUrl`: `"https://opencode.ai/inference/go/anthropic/v1"`
  - `vlmApiKey`: `"<你的 OpenCode Go Key>"`
  - `vlmModel`: `"deepseek-v4.1-flash"`
  - `vlmProtocol`: `"anthropicMessages"`
  - `vlmImageEncoding`: `"base64"`

### 2. OpenGateway `deepseek/deepseek-v4.1-flash-eco`

OpenGateway 的 `deepseek/deepseek-v4.1-flash-eco` 在 Chat Completions 上拒绝 base64 data URL 但接受 HTTP(S) URL，在 Anthropic `/messages` 上接受 base64 图片块：

- **通用方案（本地截图与远程图均可用）**：设置 `vlmProtocol: "anthropicMessages"`、`vlmImageEncoding: "base64"`（或 `"auto"`），复用已配置的 OpenGateway 供应商或填写其 Anthropic 地址。
- **仅远程 HTTP 图片 URL 场景**：设置 `vlmProtocol: "chatCompletions"`、`vlmImageEncoding: "httpUrl"`，直接把 `https://...` 图片 URL 发送给 Chat Completions 接口。

## 失败诊断区分

当 VLM 请求被上游拒绝时，Codex++ 会基于状态码与错误正文区分常见原因（同时体现在真实对话报错、诊断日志与「测试 VLM」面板中）：

- **上游拒绝图片编码/格式（`image_format_error` / `vlm_image_format_rejected`）**：例如 `Unsupported image_url format`、`invalid media_type`、或配置了 `httpUrl` 但收到了本地 `data:` 截图。说明模型本身可能支持视觉，但当前协议或图片编码方式不被该上游接受，应切换 `vlmProtocol`（如改用 `anthropicMessages`）或调整 `vlmImageEncoding`。
- **模型不支持图片输入（`vision_unsupported` / `vlm_vision_unsupported`）**：例如 `does not support image`、`No endpoints found that support image input`、`multimodal is not supported`。说明所选 `vlmModel` 本身不具备视觉能力，需要更换支持识图的模型。
- **配置不完整（`vlm_configuration_missing`）**：缺少模型名、地址/凭据或引用的 `vlmProviderId` 不存在。

## 跨协议转发的图片保留

当客户端通过本地服务在 Chat Completions、Responses 与 Anthropic Messages 之间互转时，图片块会被完整保留：

- Chat Completions `image_url`（含 data URL 与 HTTP(S) URL）→ Responses `input_image` → Anthropic Messages `image`（`base64` / `url` 源）；
- Anthropic Messages `image` → Responses `input_image` → Chat Completions `image_url`；
- 在 OpenCode Go 供应商中显式配置 `anthropicMessages` 协议时，本地服务会尊重该协议并路由到 `/anthropic/v1/messages`，不会再强制回落到 `/openai/v1/chat/completions`。
