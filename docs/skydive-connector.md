# Skydive 官方应用、内置桥接与本机信令接入器

macOS 管理器的 **Computer Use → Skydive** 提供官方应用入口、本机信令服务，以及参考 SkyBridge 架构内置的**官方 Skydive.app 按进程分流桥接**，无需额外安装 SkyBridge。

## 官方应用桥接（让官方 Skydive.app 直接走 Codex++ 中转）

内置桥接采用按进程识别（macOS `libproc`）+ 本地 CA + 可选按需透明路由的双路径设计：

1. **开启本机信令服务**：在「Skydive 接入器」选择支持 Skydive 的 API Key 供应商及协议（CLIProxyAPI / SkyBridge / codex-pool / OpenDive / RawRoute / Realtime SD），开启「本机信令服务」。
2. **信任本地根证书（无需管理员密码）**：在「官方应用桥接」中点击「信任证书」，将纯 Rust `rcgen` 生成的 `Codex++ Skydive Local CA` 写入当前用户的登录钥匙串（`login.keychain-db`），`chatgpt.com` 叶子证书有效期 90 天并自动续签。可随时一键「移除信任」。
3. **选择路由方式（二选一）**：
   - **系统透明路由（推荐，全自动）**：点击「安装透明路由」，经 macOS 原生管理员授权安装按需守护进程（`com.bigpizzav3.codexplusplus.skydive-route`，复用已签名的 Codex++ 主二进制）。
     - 守护进程仅在桥接开启并持有 Unix Socket 租约期间写入 `# codex-plus-skydive-route` 到 `/etc/hosts` 并加载独立 `pf` 锚点（`lo0 :443 -> :8443`），控制 Socket 权限限定为当前用户 `0600` 并校验内核对端 UID/PID；
     - 关闭桥接、切回官方应用、退出 Codex++ 或进程异常崩溃时，毫秒内自动清理 `/etc/hosts`、刷新 DNS 缓存并归还 `pfctl -E` 引用计数与锚点，绝不残留脏路由；
     - Chrome / Safari / ChatGPT.app / Codex 等所有非 `Skydive` 进程均在 L4 层原始 TCP 透传至真实 `chatgpt.com:443`，完全不解密 TLS；命中 `Skydive` 时额外校验 OpenAI 代码签名。
   - **零提权代理模式**：不安装透明路由也可直接开启桥接，管理器会启动同时兼容 SOCKS5 与 HTTP `CONNECT` 的本机代理（默认 `127.0.0.1:18443`）。在 Clash / Surge / Proxifier 中将 `PROCESS-NAME,Skydive` 规则指向该端口即可：仅精确域名 `chatgpt.com:443` 进入中转桥接，`ab.chatgpt.com` 及其他所有域名自动 L4 透传。
4. **开启「桥接官方 Skydive.app」**：
   - `Skydive.app` 发出的 `POST /realtime/sd` 与 `POST /v1/connect` WebRTC 信令改道至所选 Codex++ 中转（支持最大 10 MiB 官方快照 offer，绝不向第三方中转泄漏官方 ChatGPT 登录凭据）；
   - `GET/HEAD /robots.txt` 与 `POST /ces/v1/rgstr` 本地应答；
   - 其他所有 `chatgpt.com` 路径（含 `/backend-api/wham/usage`、`/backend-api/tbo/primary` 等）完整透传请求头与响应头至真实 `chatgpt.com`，不伪造官方权限或额度；
   - 在 `Skydive.app` 未运行时自动将 `~/Library/Application Support/com.openai.sky.dive/Tasks` 隔离在 `Tasks.vault/` 下（若应用正在运行则避免热切损坏 SQLite，提示重启 Skydive 后生效）。

## 使用官方 Skydive.app

1. 在 macOS 26 或更高版本上安装或更新 ChatGPT 桌面应用，登录有 Skydive 权限的账号。
2. 在管理器的「官方 Skydive」区点击「打开 Skydive」。首次使用时在官方引导中选择要授予的权限。键盘输入可以跳过麦克风，代为点击和输入需要另行授权。具体要求见 [OpenAI 的 Skydive 使用说明](https://help.openai.com/zh-hans-cn/articles/20001745-using-skydive-on-mac-and-windows)。
3. 用「Skydive 设置」打开 ChatGPT 内的设置页。切回管理器会重新检测，也可以手动刷新。若启动请求发出后仍显示「未运行」，检查 ChatGPT 侧栏有无 Skydive 入口、所选账号与工作区是否有权限。

「运行中」表示检测到通过 OpenAI 签名校验的 Skydive 进程。「已完成首次设置」来自官方应用的本机设置标志。二者都不能证明账号当前仍有权限或会话已连通。官方会话使用 ChatGPT 的额度，关闭下方中转不会结束它。请在 Skydive 中停止任务或退出应用。

本机验证的 Skydive 26.1217.1002610 由 ChatGPT 管理启动和更新。管理器会验证宿主及内嵌 Skydive 的签名，将固定的 `codex://skydive` 或 `codex://settings/native-companion` 交给该宿主，并识别它启动的独立副本。管理器不修改官方应用二进制或账号凭据；仅在用户主动启用「官方应用桥接」时使用上述本地 CA、按需路由与 `Tasks.vault` 隔离。

### 切回官方应用

仅开启本机中转（未开启桥接）时，「打开 Skydive」变为「切回官方应用」；开启桥接时顶部保持「打开 Skydive」以便随时拉起官方应用。执行切回时，管理器先优雅释放桥接与透明路由租约，再请求 ChatGPT 启动官方应用；确认进程和首次设置完成后关闭本机中转并撤销令牌。

此切换无法将正在进行的 WebRTC 会话转移到另一个服务，关闭桥接或切回后请在官方应用中新建会话。

## 使用兼容的 WebRTC 客户端

在「Skydive 接入器」里选择支持 Skydive 的供应商和协议，开启「本机信令服务」。用「测试连接」确认中转返回了可用的 WebRTC 应答，且数据通道可以打开。测试可能消耗上游额度，不会采集屏幕、摄像头、麦克风或执行电脑操作。

API 模式和虚拟身份都可以使用相同的入口。接入器读取已保存的 API Key 供应商，不需要切换当前模型或启用 Codex 网关。使用 ChatGPT 上游的中转需要具备 Skydive 权限的账号。自建的 OpenDive 服务使用自己的后端。仅支持普通 Responses 或语音 Realtime 的网关不能直接接入。

## 选择中转协议

| 管理器选项 | 上游接收的请求 | 部署要求 |
| --- | --- | --- |
| CLIProxyAPI | `POST /v1/skydive`，JSON | 需包含 [PR #9200](https://github.com/router-for-me/CLIProxyAPI/pull/9200) 的转发实现，不能假设所有发行版都有 |
| SkyBridge | `POST /realtime/sd?dcid=0` 或 `POST /v1/connect?dcid=0`，JSON | 支持 [SkyBridge 服务端信令协议](https://github.com/OpenGCUA/SkyBridge/blob/ed95d22406d1b3d7fb5cba401a78c9769e74bd7a/crates/sky-bridge-protocol/src/bootstrap.rs) 的上游，使用专用服务密钥 |
| codex-pool | `POST /realtime/sd`，JSON | [darvell/codex-pool](https://github.com/darvell/codex-pool/blob/5644d49aae917771d688c4802d0500b969117b35/docs/realtime-voice-agent.md#chatgpt-skydive) 需包含 [a32cd55](https://github.com/darvell/codex-pool/commit/a32cd553a50d4113ff2a5e29108d6324d6d5567c) |
| OpenDive sd-server | `POST /realtime/sd`，JSON | [wenfengwang/opendive 的自建服务](https://github.com/wenfengwang/opendive/blob/9bfc924c0b34ac3151d83397ba105c60a1fa6978/server/README.md#contract)，仅支持 macOS 视频会话 |
| RawRoute | `POST /v1/realtime/calls`，multipart | [RawRoute 实时接口](https://github.com/rasyidrafi/rawroute/tree/2be92d234b62e3df23ef04beed767cd7ef4bf324#realtime-for-external-apps) 需支持控制 WebSocket 和租约释放 |
| Realtime SD | `POST /realtime/sd`，JSON | 兼容该协议的通用中转，按原挂载路径转发 |

供应商地址可填写 HTTPS 地址或本机回环 HTTP 地址。密钥填在供应商的 API Key 栏，直接填令牌本身，接入器会加上 Bearer 前缀。不会跟随重定向或在失败后尝试其他站点。

### SkyBridge 兼容信令

1. 添加提供 Skydive 会话的 API Key 供应商，选择 **SkyBridge**。填写服务端地址，例如 `https://relay.example/team/v1` 会请求 `https://relay.example/team/realtime/sd?dcid=0`。若服务端使用另一个路径，保存完整的 `https://relay.example/team/v1/connect`。每次只发送一次请求。
2. 打开「本机信令服务」。本机显示的地址以 `/v1/connect` 结尾。兼容客户端也可用 `/realtime/sd`，可以附上 `?dcid=0`。请求必须携带本机令牌。只有本机的 `GET /healthz` 不需要令牌，它只返回服务就绪标志和协议名，不会访问供应商。
3. 用「测试连接」检查 H.264、Opus 和有序数据通道 0。测试会等待 [服务端确认事件](https://github.com/OpenGCUA/SkyBridge/blob/ed95d22406d1b3d7fb5cba401a78c9769e74bd7a/crates/sky-bridge-protocol/src/sim_client.rs#L747-L759) `session.created`，核对会话 ID 与 HTTP 应答一致后断开。任何远端电脑操作指令都不会执行。

本协议允许省略 `session.type`，显式设置时必须为 `skydive`。请求上限 10 MiB，会话对象上限 8 MiB，SDP 和上游应答上限各 1 MiB，同时受管理器请求体限制影响。恢复会话时保留应答中的 `state_revision`、`window_index` 和历史标识等必要字段。其他协议仍使用各自的原有校验。

本实现兼容公开的 SkyBridge 服务端信令协议，并内置按进程分流桥接与按需透明路由守护进程，无需另装 SkyBridge。外部客户端通过本机 HTTP 端口接入仍必须携带本机 Bearer 令牌；普通文本模型接口不能直接作为 Skydive 服务端。

### codex-pool

使用池管理员签发的池令牌（`POOL_TOKEN`）。上游账号及权限由池管理。选择 **codex-pool** 后，`https://pool.example/team/v1` 和 `https://pool.example/team/backend-api` 都会请求 `https://pool.example/team/realtime/sd`。只移除一个匹配的服务后缀。若中转实际挂在 `/backend-api` 下，选择通用 **Realtime SD** 可保留这一前缀。

### OpenDive sd-server

给自建服务单独设置供应商，地址例如 `http://127.0.0.1:8080/realtime/sd`，使用服务端配置的令牌。不要填入 ChatGPT 登录凭据。连接前会检查 `session.computer.platform` 为 `macos`、SDP 包含视频和数据通道，且 `session.context` 不超过 32,768 个 UTF-8 字节。服务的 HTTP 200 应答会统一转换成本机的 HTTP 201。服务使用协议测试后端时只能验证连接，无法执行模型任务。

## 本机客户端

从管理器复制信令地址和本机令牌。SkyBridge 默认显示 `/v1/connect`，codex-pool、OpenDive 和 Realtime SD 显示 `/realtime/sd`，其余显示 `/v1/skydive`。后两条路径始终接受相同的 JSON POST 请求，并使用管理器选择的上游协议。请求头需包含 `Authorization: Bearer <本机令牌>` 和 `Content-Type: application/json`。只把本机令牌交给信任的本机客户端。携带网页 Origin 的请求会被拒绝。供应商密钥留在 Rust 后端。

「本机客户端信令」只统计本轮开启后通过鉴权的会话请求。健康检查、管理器自测和错误令牌不会增加应答数。收到应答只表示上游已返回有效 SDP，无法证明请求来自官方应用或音视频已经连通。关闭服务或常驻 helper 停止时撤销授权，重新开启需使用新令牌。异常退出后不自动恢复中转或沿用令牌。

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
