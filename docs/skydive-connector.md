# Skydive 官方应用、内置桥接与本机信令接入器

macOS 管理器的 **Computer Use → Skydive** 提供官方应用入口、本机信令服务，以及参考 SkyBridge 架构内置的**官方 Skydive.app 按进程分流桥接**，无需额外安装 SkyBridge。Windows / Linux 或 macOS 26 以下系统不支持官方应用启动与桥接，仍可使用「本机信令服务」对接兼容的第三方 WebRTC 客户端。

## 前置条件

- **官方应用与登录态**：内置桥接只改道 `Skydive.app` 的 WebRTC 信令请求，**不伪造官方账号权限或额度**，也不拦截 `ab.chatgpt.com` 准入检查。本机需为 macOS 26 或更高版本，已安装带内嵌 Skydive 的 ChatGPT 桌面端，且登录账号能够正常启动官方 `Skydive.app`。
- **可用中转供应商**：需要在 Codex++ 中添加至少一个**已启用、配置了 API Key** 的 HTTPS 或本机回环供应商（官方 OAuth、聚合模式与无鉴权供应商不会出现在 Skydive 下拉列表中），且上游中转需支持 Skydive 信令。

## 官方应用桥接（让官方 Skydive.app 直接走 Codex++ 中转）

内置桥接采用按进程识别（macOS `libproc`）+ 本地 CA + 可选按需透明路由的双路径设计：

1. **开启本机信令服务**：在「Skydive 接入器」选择支持 Skydive 的 API Key 供应商及推荐协议（**SkyBridge / codex-pool / CLIProxyAPI / Realtime SD**），开启「本机信令服务」。建议先点「测试连接」确认上游中转能正常返回 WebRTC 应答。
2. **信任本地根证书（无需管理员密码）**：在「官方应用桥接」中点击「信任证书」，将纯 Rust `rcgen` 生成的 `Codex++ Skydive Local CA` 写入当前用户的登录钥匙串（`login.keychain-db`），`chatgpt.com` 叶子证书有效期 90 天并自动续签。可随时一键「移除信任」。
3. **选择路由方式（二选一）**：
   - **系统透明路由（推荐 · 全自动）**：点击「安装透明路由」，经 macOS 原生管理员授权安装按需守护进程（`com.bigpizzav3.codexplusplus.skydive-route`，复用已签名的 Codex++ 主二进制）。
     - 守护进程仅在桥接开启并持有 Unix Socket 租约期间写入 `# codex-plus-skydive-route` 到 `/etc/hosts` 并加载独立 `pf` 锚点（`lo0 :443 -> :8443`），控制 Socket 权限限定为当前用户 `0600` 并校验内核对端 UID/PID；
     - 激活前会自动检测 `/etc/pf.conf` 是否包含 `set skip on lo0`（命中时拒绝写入 `/etc/hosts` 并提示改用代理模式或移除该配置）；
     - 关闭桥接、退出 Codex++ 或进程异常崩溃时，毫秒内自动清理 `/etc/hosts`、刷新 DNS 缓存并归还 `pfctl -E` 引用计数与锚点，绝不残留脏路由；
     - Chrome / Safari / ChatGPT.app / Codex 等所有非 `Skydive` 进程均在 L4 层原始 TCP 透传至真实 `chatgpt.com:443`，完全不解密 TLS；命中 `Skydive` 时额外校验 OpenAI 代码签名。
   - **零提权代理模式**：不安装透明路由也可直接开启桥接，管理器会启动同时兼容 SOCKS5 与 HTTP `CONNECT` 的本机代理（默认 `127.0.0.1:18443`）。在 Clash / Mihomo / Surge / Proxifier 中将 **`PROCESS-NAME,Skydive` 规则置顶**指向该端口即可：仅精确域名 `chatgpt.com:443` 进入中转桥接，`ab.chatgpt.com` 及其他所有域名自动 L4 透传。
4. **开启「桥接官方 Skydive.app」并重启 Skydive**：
   - `Skydive.app` 发出的 `POST /realtime/sd` 与 `POST /v1/connect` WebRTC 信令改道至所选 Codex++ 中转（支持最大 10 MiB 官方快照 offer 与 `OpenAI-Cache-Expires-At` / 恢复字段透传，绝不向第三方中转泄漏官方 ChatGPT 登录凭据）；
   - `GET/HEAD /robots.txt` 与 `POST /ces/v1/rgstr` 本地应答；
   - 其他所有 `chatgpt.com` 路径（含 `/backend-api/wham/usage`、`/backend-api/tbo/primary` 与 SSE 流式响应等）完整透传请求头与响应头至真实 `chatgpt.com`，不伪造官方权限或额度；
   - 在 `Skydive.app` 未运行时自动将 `~/Library/Application Support/com.openai.sky.dive/Tasks` 隔离在 `Tasks.vault/` 下；若开启桥接时 `Skydive.app` 正在运行，管理器会跳过 SQLite 热切并显示「待重启生效」，点击卡片中的**「重启 Skydive」**按钮即可优雅退出旧进程、自动补切 `Tasks.vault` 并重新拉起。
5. **随时自检**：点击桥接卡片右上角**「诊断桥接」**可一次性核查本地 CA 信任与叶子剩余天数、Watchdog 就绪/版本状态、PF `lo0` 跳过检测、外部代理与直连 DNS、以及当前 `Tasks.vault` 隔离档案。

### 代理模式分流规则示例（Clash / Mihomo 与 Surge）

在代理模式下，也可以在桥接卡片的「本机代理入口」直接点击「复制 Clash 规则」或「复制 Surge 规则」。

> **防自环重要提醒**：必须使用 **`PROCESS-NAME,Skydive`** 按进程分流并放在规则列表**最顶部**（位于 `DOMAIN-SUFFIX,chatgpt.com` / `OpenAI` / `MATCH` / `FINAL` 之前）；**切勿**把 `DOMAIN,chatgpt.com` 指向 `127.0.0.1:18443`，否则本机桥接的官方回退流量会经代理递归打回自身。

**Clash / Mihomo（YAML）**：

```yaml
proxies:
  - name: CodexSkydive
    type: socks5
    server: 127.0.0.1
    port: 18443

rules:
  - PROCESS-NAME,Skydive,CodexSkydive
  # 其余规则保持在下方
```

**Surge（conf）**：

```ini
[Proxy]
CodexSkydive = socks5, 127.0.0.1, 18443

[Rule]
PROCESS-NAME,Skydive,CodexSkydive
# 其余规则保持在下方
```

## 使用官方 Skydive.app

1. 在 macOS 26 或更高版本上安装或更新 ChatGPT 桌面应用，登录有 Skydive 权限的账号。
2. 在管理器的「官方 Skydive」区点击「打开 Skydive」（若已在运行，可直接点「重启 Skydive」）。首次使用时在官方引导中选择要授予的权限。键盘输入可以跳过麦克风，代为点击和输入需要另行授权。具体要求见 [OpenAI 的 Skydive 使用说明](https://help.openai.com/zh-hans-cn/articles/20001745-using-skydive-on-mac-and-windows)。
3. 用「Skydive 设置」打开 ChatGPT 内的设置页。切回管理器会重新检测，也可以手动刷新。若启动请求发出后仍显示「未运行」，检查 ChatGPT 侧栏有无 Skydive 入口、所选账号与工作区是否有权限。

「运行中」表示检测到通过 OpenAI 签名校验的 Skydive 进程。「已完成首次设置」来自官方应用的本机设置标志。二者都不能证明账号当前仍有权限或会话已连通。官方会话使用 ChatGPT 的额度，关闭下方中转不会结束它。请在 Skydive 中停止任务或退出应用。

本机验证的 Skydive 26.1217.1002610 由 ChatGPT 管理启动和更新。管理器会验证宿主及内嵌 Skydive 的签名，将固定的 `codex://skydive` 或 `codex://settings/native-companion` 交给该宿主，并识别它启动的独立副本。管理器不修改官方应用二进制或账号凭据；仅在用户主动启用「官方应用桥接」时使用上述本地 CA、按需路由与 `Tasks.vault` 隔离。

### 关闭桥接与切回官方应用

- **已开启官方应用桥接时**：顶部保持「打开 Skydive」与「重启 Skydive」按钮，方便随时拉起或重启官方应用。要恢复直连 OpenAI，只需关闭「桥接官方 Skydive.app」开关（或关闭「本机信令服务」），系统路由与 `Tasks.vault` 会立即恢复，随后点击「重启 Skydive」或新建会话即可直连官方。
- **仅开启本机信令服务（未开启桥接）时**：顶部主按钮变为「切回官方应用」。确认后管理器会请求 ChatGPT 启动官方应用，并在确认进程与首次设置完成后关闭本机中转并撤销令牌。

切换无法将正在进行的 WebRTC 会话转移到另一个服务，关闭桥接或切回后请在官方应用中新建会话。

## 使用兼容的 WebRTC 客户端

在「Skydive 接入器」里选择支持 Skydive 的供应商和协议，开启「本机信令服务」。开启桥接时，底部「第三方 WebRTC 客户端接入」卡片会默认折叠以避免「等待客户端 · 应答 0」计数干扰，需要对接其他客户端时点击右上角「展开」即可。用「测试连接」确认中转返回了可用的 WebRTC 应答，且数据通道可以打开。测试可能消耗上游额度，不会采集屏幕、摄像头、麦克风或执行电脑操作。

API 模式和虚拟身份都可以使用相同的入口。接入器读取已保存的 API Key 供应商，不需要切换当前模型或启用 Codex 网关。使用 ChatGPT 上游的中转需要具备 Skydive 权限的账号。自建的 OpenDive 服务使用自己的后端。仅支持普通 Responses 或语音 Realtime 的网关不能直接接入。

## 选择中转协议

| 管理器选项 | 上游接收的请求 | 官方应用桥接兼容度 | 部署要求 |
| --- | --- | --- | --- |
| SkyBridge | `POST /realtime/sd?dcid=0` 或 `POST /v1/connect?dcid=0`，JSON | **推荐（完整支持）** | 支持 [SkyBridge 服务端信令协议](https://github.com/OpenGCUA/SkyBridge/blob/ed95d22406d1b3d7fb5cba401a78c9769e74bd7a/crates/sky-bridge-protocol/src/bootstrap.rs) 的上游，使用专用服务密钥 |
| codex-pool | `POST /realtime/sd`，JSON | **推荐（完整支持）** | [darvell/codex-pool](https://github.com/darvell/codex-pool/blob/5644d49aae917771d688c4802d0500b969117b35/docs/realtime-voice-agent.md#chatgpt-skydive) 需包含 [a32cd55](https://github.com/darvell/codex-pool/commit/a32cd553a50d4113ff2a5e29108d6324d6d5567c) |
| CLIProxyAPI | `POST /v1/skydive`，JSON | **推荐（完整支持）** | 需包含 [PR #9200](https://github.com/router-for-me/CLIProxyAPI/pull/9200) 的转发实现，不能假设所有发行版都有 |
| Realtime SD | `POST /realtime/sd`，JSON | **推荐（完整支持）** | 兼容该协议的通用中转，按原挂载路径转发 |
| OpenDive sd-server | `POST /realtime/sd`，JSON | **受限（32 KiB 上下文 / 不支持预热）** | [wenfengwang/opendive 的自建服务](https://github.com/wenfengwang/opendive/blob/9bfc924c0b34ac3151d688c4802d05c60a1fa6978/server/README.md#contract)，仅支持 macOS 视频会话 |
| RawRoute | `POST /v1/realtime/calls`，multipart | **不推荐桥接官方应用**（仅 1 MiB、不支持快照/预热、无 `/hangup` 易占满租约） | [RawRoute 实时接口](https://github.com/rasyidrafi/rawroute/tree/2be92d234b62e3df23ef04beed767cd7ef4bf324#realtime-for-external-apps) 需支持控制 WebSocket 和租约释放，适合独立第三方客户端 |

供应商地址可填写 HTTPS 地址或本机回环 HTTP 地址。密钥填在供应商的 API Key 栏，直接填令牌本身，接入器会加上 Bearer 前缀。不会跟随重定向或在失败后尝试其他站点。

### SkyBridge 兼容信令

1. 添加提供 Skydive 会话的 API Key 供应商，选择 **SkyBridge**。填写服务端地址，例如 `https://relay.example/team/v1` 会请求 `https://relay.example/team/realtime/sd?dcid=0`。若服务端使用另一个路径，保存完整的 `https://relay.example/team/v1/connect`。每次只发送一次请求。
2. 打开「本机信令服务」。本机显示的地址以 `/v1/connect` 结尾。兼容客户端也可用 `/realtime/sd`，可以附上 `?dcid=0`。请求必须携带本机令牌。只有本机的 `GET /healthz` 不需要令牌，它只返回服务就绪标志和协议名，不会访问供应商。
3. 用「测试连接」检查 H.264、Opus 和有序数据通道 0。测试会等待 [服务端确认事件](https://github.com/OpenGCUA/SkyBridge/blob/ed95d22406d1b3d7fb5cba401a78c9769e74bd7a/crates/sky-bridge-protocol/src/sim_client.rs#L747-L759) `session.created`，核对会话 ID 与 HTTP 应答一致后断开。任何远端电脑操作指令都不会执行。

所有 JSON 透传协议（SkyBridge / codex-pool / CLIProxyAPI / Realtime SD）均支持 10 MiB 请求上限、8 MiB 会话快照并保留恢复应答中的 `state_revision`、`window_index` 与 `history` 字段。SDP 和上游应答上限各 1 MiB，同时受管理器请求体限制影响。

### codex-pool

使用池管理员签发的池令牌（`POOL_TOKEN`）。上游账号及权限由池管理。选择 **codex-pool** 后，`https://pool.example/team/v1`、`https://pool.example/team/backend-api` 与 `https://pool.example/team/backend-api/codex/v1` 都会请求 `https://pool.example/team/realtime/sd`。只移除一个匹配的服务后缀。若中转实际挂在 `/backend-api` 下，选择通用 **Realtime SD** 可保留这一前缀。

### OpenDive sd-server

给自建服务单独设置供应商，地址例如 `http://127.0.0.1:8080/realtime/sd`，使用服务端配置的令牌。不要填入 ChatGPT 登录凭据。连接前会检查 `session.computer.platform` 为 `macos`、SDP 包含视频和数据通道，且 `session.context` 不超过 32,768 个 UTF-8 字节。服务的 HTTP 200 应答会统一转换成本机的 HTTP 201。服务使用协议测试后端时只能验证连接，无法执行模型任务。

## 常见问题排查（FAQ）

- **开启桥接后「已拦截连接」一直是 `0`**：
  1. 先点击「重启 Skydive」，避免官方应用复用桥接开启前已建立的 HTTP/2 长连接；
  2. 点击「诊断桥接」确认 CA 已信任、Watchdog 已就绪且 `PF lo0 检查` 为「正常」；
  3. 如果同时开启了 **Clash Verge / Mihomo / Surge 的 TUN + Fake-IP 模式**，TUN 虚拟网卡可能抢先劫持 `chatgpt.com` 或返回 `198.18.x.x` Fake-IP，绕过 `/etc/hosts` 透明路由。此时推荐卸载透明路由，改用**零提权代理模式 + 上方 `PROCESS-NAME,Skydive` 置顶规则**。
- **提示 `检测到 /etc/pf.conf 包含 set skip on lo0`**：
  部分自定义防火墙（如 Murus）或 VPN 会在 `/etc/pf.conf` 写入 `set skip on lo0`，导致内核跳过 `lo0` 上的所有透明转发规则。可移除该行并重载 `pf`，或直接卸载透明路由改用代理模式。
- **提示「当前登录钥匙串已锁定」或信任证书失败**：
  打开 macOS「钥匙串访问」解锁「登录」钥匙串后重试；若历史 CA 残留，点击「移除信任」或在钥匙串访问中删除所有 `Codex++ Skydive Local CA`。
- **开启桥接后提示「TLS 握手失败」或「回退转发失败」**：
  先点「诊断桥接」核查 CA 信任、外部代理与直连 DNS；若直连 DNS 异常且身处受限网络，请确认系统 HTTP/HTTPS 或 SOCKS5 代理已开启并可正常访问 `chatgpt.com`。
- **手动清理透明路由（极端情况）**：
  通常在管理器点击「卸载路由」即可彻底清理。若 Codex++ 已被删除前未卸载，可在终端手动移除 `/Library/LaunchDaemons/com.bigpizzav3.codexplusplus.skydive-route.plist`、`/Library/Application Support/CodexPlusPlus/skydive-route-watchdog`、`/var/log/codex-plus-skydive-route.log`，并删除 `/etc/hosts` 中带 `# codex-plus-skydive-route` 标记的行。

## 本机客户端

从管理器复制信令地址和本机令牌。SkyBridge 默认显示 `/v1/connect`，codex-pool、OpenDive 和 Realtime SD 显示 `/realtime/sd`，其余显示 `/v1/skydive`。后两条路径始终接受相同的 JSON POST 请求，并使用管理器选择的上游协议。请求头需包含 `Authorization: Bearer <本机令牌>` 和 `Content-Type: application/json`。只把本机令牌交给信任的本机客户端。携带网页 Origin 的请求会被拒绝。供应商密钥留在 Rust 后端。

「本机客户端信令」只统计本轮开启后通过鉴权的会话请求。健康检查、管理器自测、官方应用桥接和错误令牌不会增加应答数。收到应答只表示上游已返回有效 SDP，无法证明请求来自官方应用或音视频已经连通。关闭服务或常驻 helper 停止时撤销授权，重新开启需使用新令牌。异常退出后不自动恢复中转或沿用令牌。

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
