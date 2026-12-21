# Skydive 官方应用与本机信令接入器

macOS 管理器的 **Computer Use → Skydive** 提供两个独立入口。打开官方应用无需开启本机服务，开启本机服务也不会启动 Skydive.app。

## 使用官方 Skydive.app

1. 在 macOS 26 或更高版本上安装或更新 ChatGPT 桌面应用，登录有 Skydive 权限的账号。
2. 在管理器的「官方 Skydive」区点击「打开 Skydive」。首次使用时在官方引导中选择要授予的权限。键盘输入可以跳过麦克风，代为点击和输入需要另行授权。具体要求见 [OpenAI 的 Skydive 使用说明](https://help.openai.com/zh-hans-cn/articles/20001745-using-skydive-on-mac-and-windows)。
3. 用「Skydive 设置」打开 ChatGPT 内的设置页。切回管理器会重新检测，也可以手动刷新。若启动请求发出后仍显示「未运行」，检查 ChatGPT 侧栏有无 Skydive 入口、所选账号与工作区是否有权限。

「运行中」表示检测到通过 OpenAI 签名校验的 Skydive 进程。「已完成首次设置」来自官方应用的本机设置标志。二者都不能证明账号当前仍有权限或会话已连通。官方会话使用 ChatGPT 的额度，关闭下方中转不会结束它。请在 Skydive 中停止任务或退出应用。

本机验证的 Skydive 26.1217.1002610 由 ChatGPT 管理启动和更新。管理器会验证宿主及内嵌 Skydive 的签名，将固定的 `codex://skydive` 或 `codex://settings/native-companion` 交给该宿主，并识别它启动的独立副本。未发现通过这两个入口传入中转地址和本机令牌的方式。管理器不修改官方程序、账号或系统权限，不会把下方供应商、API Key 或虚拟身份交给官方应用。

## 使用兼容的 WebRTC 客户端

在「Skydive 接入器」里选择支持 Skydive 的供应商和协议，开启「本机信令服务」。用「测试连接」确认中转返回了可用的 WebRTC 应答，且数据通道可以打开。测试可能消耗上游额度，不会采集屏幕、摄像头、麦克风或执行电脑操作。

API 模式和虚拟身份都可以使用相同的入口。接入器读取已保存的 API Key 供应商，不需要切换当前模型或启用 Codex 网关。使用 ChatGPT 上游的中转需要具备 Skydive 权限的账号。自建的 OpenDive 服务使用自己的后端。仅支持普通 Responses 或语音 Realtime 的网关不能直接接入。

## 选择中转协议

| 管理器选项 | 上游接收的请求 | 部署要求 |
| --- | --- | --- |
| CLIProxyAPI | `POST /v1/skydive`，JSON | 需包含 [PR #9200](https://github.com/router-for-me/CLIProxyAPI/pull/9200) 的转发实现，不能假设所有发行版都有 |
| codex-pool | `POST /realtime/sd`，JSON | [darvell/codex-pool](https://github.com/darvell/codex-pool/blob/5644d49aae917771d688c4802d0500b969117b35/docs/realtime-voice-agent.md#chatgpt-skydive) 需包含 [a32cd55](https://github.com/darvell/codex-pool/commit/a32cd553a50d4113ff2a5e29108d6324d6d5567c) |
| OpenDive sd-server | `POST /realtime/sd`，JSON | [wenfengwang/opendive 的自建服务](https://github.com/wenfengwang/opendive/blob/9bfc924c0b34ac3151d83397ba105c60a1fa6978/server/README.md#contract)，仅支持 macOS 视频会话 |
| RawRoute | `POST /v1/realtime/calls`，multipart | [RawRoute 实时接口](https://github.com/rasyidrafi/rawroute/tree/2be92d234b62e3df23ef04beed767cd7ef4bf324#realtime-for-external-apps) 需支持控制 WebSocket 和租约释放 |
| Realtime SD | `POST /realtime/sd`，JSON | 兼容该协议的通用中转，按原挂载路径转发 |

供应商地址可填写 HTTPS 地址或本机回环 HTTP 地址。密钥填在供应商的 API Key 栏，直接填令牌本身，接入器会加上 Bearer 前缀。不会跟随重定向或在失败后尝试其他站点。

### codex-pool

使用池管理员签发的池令牌（`POOL_TOKEN`）。上游账号及权限由池管理。选择 **codex-pool** 后，`https://pool.example/team/v1` 和 `https://pool.example/team/backend-api` 都会请求 `https://pool.example/team/realtime/sd`。只移除一个匹配的服务后缀。若中转实际挂在 `/backend-api` 下，选择通用 **Realtime SD** 可保留这一前缀。

### OpenDive sd-server

给自建服务单独设置供应商，地址例如 `http://127.0.0.1:8080/realtime/sd`，使用服务端配置的令牌。不要填入 ChatGPT 登录凭据。连接前会检查 `session.computer.platform` 为 `macos`、SDP 包含视频和数据通道，且 `session.context` 不超过 32,768 个 UTF-8 字节。服务的 HTTP 200 应答会统一转换成本机的 HTTP 201。服务使用协议测试后端时只能验证连接，无法执行模型任务。

## 本机客户端

从管理器复制信令地址和本机令牌。codex-pool、OpenDive 和 Realtime SD 默认显示 `/realtime/sd`，其余显示 `/v1/skydive`。两条本机路径始终接受相同的 JSON POST 请求，并使用管理器选择的上游协议。请求头需包含 `Authorization: Bearer <本机令牌>` 和 `Content-Type: application/json`。只把本机令牌交给信任的本机客户端。携带网页 Origin 的请求会被拒绝。供应商密钥留在 Rust 后端。

先创建 H.264 视频收发器及有序、协商式数据通道 0（`ordered: true, negotiated: true, id: 0`），等 ICE 候选收集完成，再用实际的本地 SDP 替换下面的占位符。

```json
{
  "session": {
    "type": "skydive",
    "computer": { "platform": "macos" },
    "context": ""
  },
  "transport": { "type": "webrtc", "dcid": 0, "sdp": "<local SDP offer>" }
}
```

成功返回 HTTP 201。把 `transport.sdp` 作为 WebRTC 的 answer 设置到客户端，等待数据通道打开。

```json
{
  "session": { "id": "<session id>" },
  "transport": { "type": "webrtc", "dcid": 0, "sdp": "<remote SDP answer>" }
}
```

- 信令包含网络候选信息和客户端提供的上下文。视频和数据通道由客户端直接连到应答指定的媒体服务。客户端负责获取采集授权、审批操作、处理断线及停止媒体轨道。
- RawRoute 支持 `session.context`、单条用户文本 `session.input`、`computer.reasoning_effort` 和绘图能力。不可转换的多条输入或图片会收到 422。客户端结束时先关闭本地 peer，再用同一本机令牌向本机服务发送 `POST /v1/realtime/calls/{session.id}/hangup`，收到 202 表示已接受释放请求。控制连接断开、关闭接入器或租约达到一小时也会触发释放。关闭控制连接不能替代停止客户端媒体。
- 令牌仅本次开启有效。关闭服务或退出管理器后失效。供应商更改地址后需重新选择。连接失败时查看 `error.code`，例如 `invalid_local_token`、`relay_unauthorized`、`relay_forbidden`、`relay_unsupported`、`control_failed`。中转错误正文、会话上下文和 SDP 不写入本机请求日志。
