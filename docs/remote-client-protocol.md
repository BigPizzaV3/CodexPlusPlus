# 第三方远程客户端接入协议

本文档面向通过 **Codex++ 桌面端现有远程控制公网入口（OpenTunnel / Cloudflare Tunnel）** 或 **局域网自签 HTTPS 入口** 接入的第三方原生客户端（如 Android / iOS / CLI / 桌面端）。

> 协议以 Codex++ 桌面端当前实现为准（核心代码位于 `crates/codex-plus-core/src/remote_control/` 与 `crates/codex-plus-core/assets/remote-control/index.html`）。不开放额外通道，也不放宽任何安全边界。

---

## 1. 入口架构与传输约定

Codex++ 远程控制服务端（`server.rs`）有三种作用域（`Scope`）：

| 作用域 | 监听与传输 | 接受的 `Host` | 接受的令牌 | 适用场景 |
| --- | --- | --- | --- | --- |
| `Scope::Loopback` | 本机 HTTP（默认 `127.0.0.1:57360`） | `127.0.0.1:<port>`、`localhost:<port>`、`[::1]:<port>` | 本机主令牌 + 已配对设备令牌 | 仅本机浏览器 |
| `Scope::Lan` | 局域网自签 HTTPS（默认 `0.0.0.0:57361`） | `<ip>:<port>`、`*.local:<port>`、`*.ts.net:<port>`、`localhost:<port>` | **仅已配对设备令牌**（拒绝主令牌） | 局域网 / Tailscale |
| `Scope::Tunnel` | 独立回环端口（默认 `127.0.0.1:57362`，经 OpenTunnel 或 Cloudflare 暴露公网 HTTPS / WSS） | 仅当前在线的公网隧道域名（忽略大小写与 `:443`） | **仅已配对设备令牌**（拒绝主令牌） | **推荐：公网外出接入** |

### 传输层关键细节（来自 `server.rs`）

- **HTTP/1.1 实现限制**：
  - 服务端按请求头 `Content-Length` 读取请求体，**不支持 `Transfer-Encoding: chunked` 请求体**。客户端发送 JSON 或上传文件时必须提供明确 `Content-Length`（切勿使用未知长度的流式 body）。
  - 服务端所有 HTTP 响应均带 `Connection: close` 与 `Cache-Control: no-store`，不支持 HTTP Keep-Alive 复用。
  - 请求头上限 `16 KiB`（`MAX_HEADER_BYTES`）；常规 JSON 请求体上限 `1 MiB`（`MAX_BODY_BYTES`）；上传接口 `POST /api/uploads` 请求体上限 `30 MiB`（`MAX_UPLOAD_BYTES`）。
  - 服务端在**认证与角色校验通过之后**才读取请求体（`POST /api/pair` 除外）。当大请求被 `401` / `403` / `421` 提前拒绝时，服务端会立即写响应并关闭连接，客户端应正常按响应头的 `Content-Length` 读取错误响应。
- **Query 编解码**：查询参数按 `application/x-www-form-urlencoded` 解码（`+` 解为空格，`%XX` 解为 UTF-8 字节；含非法百分号转义的键值对会被忽略）。所有查询值请使用标准 URL 百分号编码。
- **Host 与 Origin 校验**：
  - `Host` 必须严格匹配当前作用域白名单；隧道离线、切换中或域名不符时返回 `421 Misdirected Request`。
  - **原生客户端可不带 `Origin` 请求头**：`origin_allowed(None, ...)` 返回放行。
  - **若携带 `Origin`**：必须精确等于 `https://<Host>`（`Scope::Loopback` 为 `http://<Host>`，忽略大小写），否则返回 `403 Forbidden`。
- **响应封装**：所有 `/api/*` JSON 接口统一返回：
  - 成功（HTTP `200`）：`{ "ok": true, "data": ... }`
  - 失败（HTTP `400` / `401` / `403` / `404` / `421`）：`{ "ok": false, "error": "人类可读错误说明" }`

---

## 2. 配对链接格式与生命周期

配对二维码由桌面端在「远程控制 → 添加设备 → 生成配对码」生成（代码见 `mod.rs::status`、`devices.rs`）：

### 公网隧道配对链接（OpenTunnel / Cloudflare）

```text
https://<public_host>/#pair=<8位配对码>
```

示例：

```text
https://codex.<tunnel-id>.opentunnel.xyz/#pair=ABCD2345
https://<random>.trycloudflare.com/#pair=ABCD2345
https://codex.example.com/#pair=ABCD2345
```

- `#pair=` 位于 URL fragment，不会被 HTTP 请求发送到服务端。
- 公网隧道由公网 CA 签发有效 TLS 证书，链接中**不含** `fp` 字段。

### 局域网配对链接（可选）

```text
https://<ip>:<lan_port>/#pair=<8位配对码>&fp=<64位hex>[&net=<id>&ticket=<proof>][&cf=<public_host>][&alt=<ip1,ip2,...>]
```

- `fp`：局域网自签证书的 SHA-256 指纹（64 位十六进制，无冒号，当前为大写，比对时请忽略大小写）。**仅用于校验该局域网自签证书，绝不可套用到公网 `cf` 域名上。**
- `alt`：同证书下最多 4 个备用内网 / Tailscale IP（共用同一 `<lan_port>` 与 `fp`）。
- `cf`：若此时公网隧道也在线，附带公网隧道主机名（默认 443 不带端口；固定域名用了其他端口时为 `host:port`。走标准公网 `https://<cf>` 与系统 CA 校验）。
- `net` / `ticket`：内部跨网传输参数，HTTP/WebSocket 第三方客户端应安全忽略，不要记录日志。

### 配对码约束（`devices.rs`）

- **字符集与格式**：8 位字符，字符表 `ABCDEFGHJKMNPQRSTUVWXYZ23456789`（去掉易混字符 `I/L/O/0/1`）。服务端核对时忽略大小写、空白和连字符。
- **有效期**：5 分钟（`PAIRING_TTL = 300s`），仅存桌面端内存，重启即失效。
- **一次性与防爆破**：成功兑换后立即作废；连续输错 **5 次**（`PAIRING_MAX_ATTEMPTS = 5`）立即作废，需重新生成。

---

## 3. 从扫码到续传的最小接入流程

```text
1. 扫码解析 URL
   ├─ 公网链接：提取 origin (https://<public_host>) 与 fragment.pair，使用系统 CA 校验 TLS
   └─ 局域网链接：提取 origin、fragment.pair 与 fragment.fp，对自签证书固定校验 fp
2. 兑换设备令牌
   POST /api/pair   {"code":"ABCD2345","name":"My Android"}
   └─ 持久化 64 位十六进制 data.token（系统安全存储）与 data.device
3. 核对身份与权限
   GET  /api/me     Authorization: Bearer <device_token>
   └─ 读取最新 role ("view" | "message" | "full")、host、connection
4. 拉取会话列表并监听索引变化
   GET  /api/threads
   GET  /api/changes?since=<cursor>&idle=1   (长轮询，收到 changed=true 后再刷新列表)
5. 打开单个会话（读最近最多 40 轮，必要时向前翻页）
   GET  /api/threads/<id>?sync=1
   └─ 记录 view.prefix、view.earlierCursor、view.truncatedTurns
   └─ 翻更早历史：GET /api/threads/<id>/earlier?before=<当前最早turnId>[&cursor=<earlierCursor>]
6. 建立单会话实时订阅（WebSocket + 游标续传）
   WSS  /api/threads/<id>/stream?sync=1&have=<prefix>&resume=1
        Header: Authorization: Bearer <device_token>（无需 Origin）
   ├─ 收到 view / delta 后校验并合并，记录最新 prefix / seq / cursor
   ├─ 立刻发送 {"ack": <seq>}（30 秒内未 ack 服务端会主动断开）
   └─ 空闲保活：每 ~10 秒发纯文本 "ping"，期望 {"type":"pong"}
7. 发送消息（需要 message 或 full 权限）
   POST /api/threads/<id>/messages   {"text":"你好"}
   └─ 严禁在超时或网络中断时自动重发；通过实时流或刷新会话确认结果
8. 断网 / 切网重连与撤销处理
   ├─ 重连 WSS 带上 ?sync=1&have=<prefix>&resume=<cursor>&lastSeq=<seq>
   ├─ 收到 {"type":"closed","reconnect":true} 时重新订阅（后端执行源切换）
   └─ 收到 HTTP 401 或 WS {"type":"revoked"} 时立即清除本地令牌并引导重新配对
```

---

## 4. 鉴权、角色与撤销语义

### 令牌携带（`server.rs::provided_token`）

- 服务端优先读取请求头 `Authorization: Bearer <64位设备令牌>`，其次回退查询参数 `?token=<token>`。
- **第三方原生客户端在 HTTP 和 WebSocket 升级请求中都应使用 `Authorization: Bearer` 请求头**，仅在无法设置请求头的媒体加载场景才考虑 `?token=`，避免令牌落入代理或崩溃日志。
- 桌面端不会明文保存设备令牌，仅持久化 `SHA-256` 摘要（`devices.rs::token_digest`）。

### 角色与权限矩阵（`devices.rs::Role`、`server.rs::required_role` / `action_allowed`）

权限从低到高分为三档：`view` < `message` < `full`：

- `view`（只能查看）：身份查询、状态查询、会话列表、索引变更、单会话视图/历史/图片/上传原图、实时订阅、可选模型与选项、排队列表、定时任务列表、加加只读与标已读。
- `message`（可发消息）：包含 `view` 全部能力，加上新建会话、发消息/插话、停止运行、在桌面打开会话、上传附件、浏览工作目录（`/api/fs/dirs`）、更新已读回执、队列新增（`queue` `action="add"`）、分叉会话（`actions` `action="fork"`）。
- `full`（完全控制）：包含 `message` 全部能力，加上审批/提问/权限回复、修改会话设置（模型/推理强度/权限模式/协作模式/Fast 模式）、会话管理（`rename`/`archive`/`unarchive`/`compact`/`revert`）、队列编辑/删除/重排/立即开始、Git 项目只读文件浏览（`/api/threads/:id/files|file`）、定时任务增删改启停、桌面镜像（`/api/mirror`）。

桌面端可随时动态修改某台设备的角色，**无需重新配对**；修改设备角色后会立即唤醒 `GET /api/changes` 长轮询，客户端可在收到变化、启动、重连或收到 `403` 时调用 `GET /api/me`（或读取 `GET /api/threads?index=1` 的 `viewer.role`）刷新 `role`。

### 撤销行为（`devices.rs::revoke`、`server.rs::still_authorized`）

- 设备被桌面端移除后，所有后续 HTTP 与 WebSocket 握手立即返回 **`401 Unauthorized`**。
- 已建立的 WebSocket 连接会在每 **3 秒**（`REVALIDATE_EVERY`）的定时复查或下一次推送事件时检测到撤销，发送：

```json
{"type":"revoked","reason":"这台设备已被移除"}
```

随后关闭连接。客户端收到 `401` 或 `revoked` 帧后必须立刻清除本地令牌，停止自动重连与后台轮询。

---

## 5. 接口一览与 JSON 示例

以下所有字段均核实自 `server.rs`、`service.rs`、`follower.rs`、`native.rs`、`headless.rs`、`sync.rs`、`changes.rs`、`uploads.rs`、`operations.rs`、`workspace.rs`、`mobile_index.rs`。

### 5.1 核心接口表

| 方法 | 路径 | 最低角色 | 用途与关键参数 |
| --- | --- | --- | --- |
| `POST` | `/api/pair` | 无（公开） | 兑换一次性配对码为 64 位设备令牌 |
| `GET` | `/api/me` | `view` | 获取当前设备身份、角色、主机显示名、接入通道 |
| `GET` | `/api/status` | `view` | 桌面/IPC/侧车状态诊断（`preferredBackend` 等） |
| `GET` | `/api/changes` | `view` | 会话列表索引变更长轮询：`?since=<cursor>&idle=1` |
| `GET` | `/api/threads` | `view` | 列会话/搜索：`?cursor=&query=&archived=true\|1`（普通列表每页最多 50 条，搜索按标题和正文分别分页）；可选 `?index=1&version=` |
| `POST` | `/api/threads` | `message` | 新建会话：`{ cwd, name?, text?, attachments? }` |
| `GET` | `/api/threads/:id` | `view` | 读取会话视图（最近最多 40 轮）：`?sync=1&viewer=1` |
| `GET` | `/api/threads/:id/earlier` | `view` | 向前分页读更早最多 40 轮：`?before=<turnId>[&cursor=<earlierCursor>]` |
| `GET` | `/api/threads/:id/stream` | `view` | **WebSocket** 单会话实时订阅：`?sync=1[&have=<prefix>][&resume=<cursor\|1>][&lastSeq=<seq>]` |
| `POST` | `/api/threads/:id/messages` | `message` | 发消息或运行中插话：`{ text?, attachments? }` |
| `POST` | `/api/threads/:id/interrupt` | `message` | 停止当前正在执行的轮次 |
| `POST` | `/api/threads/:id/open` | `message` | 显式让本机 Codex 桌面窗口导航打开该会话 |
| `GET` | `/api/threads/:id/options` | `view` | 读取可选模型、推理强度、权限预设、协作模式及当前 `controls` |
| `POST` | `/api/threads/:id/settings` | `full` | 修改下一轮起生效的设置（`model`/`effort`/`serviceTier`/`permissionMode`/`collaborationMode`） |
| `POST` | `/api/threads/:id/requests/:requestId` | `full` | 回复待审批命令、文件修改、模型提问、权限申请、MCP elicitation |
| `POST` | `/api/uploads` | `message` | 上传图片/文件（原始二进制，上限 30 MiB，头 `X-File-Name` + `Content-Type`） |
| `GET` | `/api/uploads/raw` | `view` | 读取上传目录中的原图/文件：`?path=<服务端返回path>` |
| `GET` | `/api/threads/:id/image` | `view` | 读取该会话消息中实际引用过的本地图片：`?path=<图片路径>` |
| `GET` | `/api/threads/:id/queue` | `view` | 读取会话排队消息列表 |
| `POST` | `/api/threads/:id/queue` | `message`（仅 `add`）/ `full`（其余） | 管理排队消息（`add`/`update`/`delete`/`start`/`reorder`；需桌面已连接） |
| `POST` | `/api/threads/:id/actions` | `message`（仅 `fork`）/ `full`（其余） | 会话操作（`rename`/`fork`/`archive`/`unarchive`/`compact`/`revert`） |
| `POST` | `/api/threads/:id/read-state` | `message` | 同步已读/未读回执：`{ revision, unread }`（乐观锁） |
| `GET` | `/api/fs/dirs` | `message` | 浏览电脑子目录（新建会话选项目用）：`?path=<绝对路径或~>` |
| `GET` | `/api/threads/:id/files` / `file` | `full` | 只读浏览/预览会话所属 Git 项目内文本文件（≤ 256 KiB）：`?path=<相对路径>` |
| `GET` | `/api/automations` | `view` | 读取桌面定时会话与运行历史 |
| `POST` | `/api/automations` | `full` | 创建/更新/启停/立即运行/删除桌面定时会话 |

> 说明：`:id` 必须是合法 UUID（`server.rs::valid_thread_id`）。`/api/mirror`（`full` 桌面镜像 WebSocket）与 `/api/jiajia/*` 属于 Codex++ 内置辅助能力，第三方最小客户端可不实现。

### 5.2 配对与身份

**`POST /api/pair`**

请求体（`name` 最多保留 40 字符并去除控制字符，留空回退 `"未命名设备"`）：

```json
{
  "code": "ABCD2345",
  "name": "Pixel 9"
}
```

成功响应（`200`）：

```json
{
  "ok": true,
  "data": {
    "token": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    "device": {
      "id": "8e2c7b1e-1a55-4b16-9b5a-3d6d09c45f71",
      "name": "Pixel 9",
      "role": "message",
      "createdAt": 1766390400,
      "lastSeenAt": 1766390400,
      "lastAddress": null
    }
  }
}
```

**`GET /api/me`**

成功响应（`200`）：

```json
{
  "ok": true,
  "data": {
    "kind": "device",
    "id": "8e2c7b1e-1a55-4b16-9b5a-3d6d09c45f71",
    "name": "Pixel 9",
    "role": "message",
    "host": "My MacBook Pro",
    "connection": "opentunnel"
  }
}
```

`connection` 取值为 `"opentunnel"` | `"cloudflare"` | `"lan"` | `"tailscale"` | `"loopback"`。

### 5.3 会话列表与索引长轮询

**`GET /api/threads?cursor=<nextCursor>&query=<关键词>&archived=false`**

成功响应（`200`）：

```json
{
  "ok": true,
  "data": {
    "threads": [
      {
        "id": "550e8400-e29b-41d4-a716-446655440000",
        "title": "重构远程协议",
        "preview": "帮我看一下 server.rs",
        "cwd": "/Users/alice/workspace/repo",
        "model": "gpt-5.4",
        "updatedAt": 1766390500,
        "status": "active",
        "snippet": null,
        "archived": false,
        "readState": {
          "revision": "rev-42",
          "unread": true
        }
      }
    ],
    "nextCursor": "eyJvZmZzZXQiOjUwfQ=="
  }
}
```

- `status` 来自后端 `thread.status.type`（常见 `"active"`、`"idle"`、`"notLoaded"` 等；判断运行态时网页端兼容 `"active" | "running" | "inProgress"`，但详情以单会话视图的 `runtime == "active"` 为准）。
- `readState` 可能为 `null`（不支持或无回执时）。
- 搜索会合并标题和正文两路命中，标题优先。保持原查询和归档范围，将 `nextCursor` 作为不透明字符串原样传给下一页，直到它为 `null`。合并多页时按会话 ID 去重。
- 可选增量索引模式 `GET /api/threads?index=1[&version=<ver>][&cursor=<cur>][&query=][&archived=]`（`mobile_index.rs`）：返回 `{ threads, removed, base, version, pages, nextCursor, viewer }`，仅传变化行与移除 ID（若服务端缓存窗口已淘汰，会回退为全量或常规分页响应）。

**`GET /api/changes?since=<cursor>&idle=1`**

- 首次可不传 `since`，立即返回当前游标：`{ "ok": true, "data": { "changed": false, "cursor": "<epoch>:<serial>" } }`。
- 后续传入上次的 `cursor`：若无变化则挂起等待（默认最多 `14s`，传 `idle=1` 最多 `40s`），有会话索引事件时立即返回 `changed: true` 与新 `cursor`。
- 客户端请求超时应略大于服务端挂起上限（例如 `idle=1` 时设 `50s`，普通模式设 `20s`）。
- 配对设备还会收到长轮询结束时的 `viewerRole`。即使 `changed` 为 `false`，客户端也应同步权限和操作入口。值为 `null` 表示设备授权已失效。旧服务缺少这个字段时，可通过 `GET /api/me` 刷新身份。

### 5.4 会话详情与历史分页

**`GET /api/threads/:id?sync=1&viewer=1`**

成功响应（`200`）：

```json
{
  "ok": true,
  "data": {
    "threadId": "550e8400-e29b-41d4-a716-446655440000",
    "live": true,
    "desktopManaged": true,
    "revision": null,
    "title": "重构远程协议",
    "cwd": "/Users/alice/workspace/repo",
    "model": "gpt-5.4",
    "runtime": "active",
    "controls": {
      "model": "gpt-5.4",
      "effort": "medium",
      "serviceTier": null,
      "permissionMode": "auto",
      "collaborationMode": "default"
    },
    "truncatedTurns": 12,
    "earlierCursor": "{\"threadId\":\"550e8400-e29b-41d4-a716-446655440000\",\"before\":\"turn-41\",\"token\":\"...\"}",
    "turns": [
      {
        "turnId": "turn-41",
        "status": "completed",
        "error": null,
        "startedAtMs": 1766390100000,
        "items": [
          {
            "type": "userMessage",
            "id": "item-1",
            "text": "帮我看一下 server.rs",
            "content": [{ "type": "text", "text": "帮我看一下 server.rs" }]
          },
          {
            "type": "agentMessage",
            "id": "item-2",
            "text": "我来检查一下。"
          }
        ]
      }
    ],
    "tokenUsage": { "used": 18200, "window": 272000 },
    "requests": [],
    "readState": { "revision": "rev-42", "unread": false },
    "viewerRole": "message",
    "prefix": "8f3c...64位sha256十六进制..."
  }
}
```

关键字段说明：

- `live`：`true` 表示有实时源（新版桌面管理器 `desktopManaged: true`、旧版桌面跟随，或后台侧车 `headless: true`）；`false` 表示仅从磁盘历史读取的离线快照。
- `turns`：只包含最近最多 `40` 轮（`VIEW_TURN_LIMIT = 40`）。
- `prefix`：仅在 `sync=1` 且 `live == true` 时附带；当 `turns.len() <= 1` 时为空字符串 `""`（`sync.rs::prefix_id` 只对已完成的前 `turns.len() - 1` 轮计算 SHA-256）。
- `turns[].error`：成功时为 `null`，失败时为 `{ "message": "...", "details": "...", "kind": "..." }`。
- `turns[].items[]`：常见类型包括 `userMessage`、`steeringUserMessage`、`agentMessage`、`reasoning`、`commandExecution`、`fileChange` 等；`userMessage`/`steeringUserMessage` 由服务端补齐扁平 `text` 与 `attachments`（`[{ "kind": "image"|"file", "name", "path"|"url" }]`）；`commandExecution.aggregatedOutput` 超过 8 KiB 会从头部截断并加 `…`。

**`GET /api/threads/:id/earlier?before=<turnId>[&cursor=<earlierCursor>]`**

成功响应（`200`）：

```json
{
  "ok": true,
  "data": {
    "truncatedTurns": 0,
    "earlierCursor": null,
    "turns": [
      {
        "turnId": "turn-1",
        "status": "completed",
        "error": null,
        "startedAtMs": 1766389000000,
        "items": []
      }
    ]
  }
}
```

**分页游标正确用法（关键）**：

- 新版桌面开启历史分页时，每一页返回的 `earlierCursor` 都**严格绑定当前返回页最早一轮的 `turnId`**（`91-remote-events.js::codexPlusRemoteTurns`：`bound.before === before`）。
- 因此下一次请求更早历史时，**`before` 必须传当前已加载历史里最早那一轮的 `turnId`（即上一页 `turns[0].turnId`）**，并把上一页返回的新 `earlierCursor` 原样作为 `cursor` 传回；切勿把更早之前那一页的旧 `before` 搭配新的 `earlierCursor`，否则服务端会拒绝（HTTP `400` `"历史游标与当前会话不匹配"`）。
- `earlierCursor` 为 `null` 且 `truncatedTurns == 0` 时表示已到最早一页。
- 旧路径或按字节预算裁掉最早轮次的页面会省略 `earlierCursor`，此时按本页的 `before` 与 `truncatedTurns` 向前翻页。

### 5.5 WebSocket 实时订阅与游标续传

连接地址：`GET /api/threads/:id/stream`（`Upgrade: websocket`），推荐携带 `Authorization: Bearer <device_token>`，查询参数：

- 不带 `sync=1`：兼容模式，每次变更发送完整 `{"type":"view","view":{...}}`，无背压 ack。
- **推荐模式**：`?sync=1[&have=<prefix>][&resume=<cursor|1>][&lastSeq=<seq>]`
  - `have`：客户端当前会话视图的 `prefix`（仅非空时携带）。
  - `resume`：首次订阅可传 `resume=1` 以要求服务端在每帧附带续传游标 `cursor`；断线重连时传上次确认帧的 `cursor`（格式 `<utf8_bytes>.<64位hex>`）。
  - `lastSeq`：断线重连时传上次确认帧的正整数 `seq`（`u32` 范围且 `> 0`）。

#### 服务端下发帧格式（`server.rs::stream_updates`、`sync.rs::ViewStream`）

1. **全量视图帧 `view`**（首次无匹配基线、或已完成前缀变化、或游标校验未通过时）：

```json
{
  "type": "view",
  "seq": 1,
  "prefix": "8f3c...64位hex...",
  "cursor": "128.a1b2...64位hex...",
  "view": { "threadId": "...", "turns": [ ] }
}
```

2. **增量帧 `delta`**（`keep` 与 `append` 语义务必严格遵守）：

```json
{
  "type": "delta",
  "base": 1,
  "seq": 2,
  "prefix": "8f3c...64位hex...",
  "cursor": "140.c3d4...64位hex...",
  "keep": 1,
  "meta": { "threadId": "...", "live": true, "runtime": "active", "requests": [] },
  "append": { "index": 1, "text": "追加的正文片段" },
  "turns": []
}
```

**合并算法（必须与 `sync.rs::ViewStream::frame` 和 `index.html::mergeFrame` 完全一致）**：

- 校验 `meta.threadId === previous.threadId`、`base === expectedSeq`、`seq === expectedSeq + 1`、`0 <= keep <= previous.turns.length`。
  - 特殊情况：重连首帧若服务端校验通过游标续传，会直接下发 `base === lastSeq`、`seq === lastSeq + 1`；若校验未通过，会安全回退为 `seq === 1`（`type: "view"` 或 `base: 0` 的 `delta`）。
  - 当 `base === 0` 时，必须验证 `previous.prefix` 非空且等于 `frame.prefix`。
  - 只有 0 或 1 轮的会话没有已完成前缀，`view` 帧和 `base > 0` 的 `delta` 帧里 `prefix` 都是空字符串，属于正常情况，不要因此拒收。
- **`keep` 不包含 `append` 所在的轮次**（`sync.rs:94-99` 先写入 `frame["keep"] = keep`，再处理 `append` 后才做 `keep += 1` 切片 `turns[keep..]`）：
  1. 先保留前 `keep` 轮：`nextTurns = previous.turns.slice(0, keep)`。
  2. 如果存在 `append`：取 `previous.turns[keep]`（注意下标是 **`keep`**，不是 `keep - 1`！），将 `items[append.index].text` 追加 `append.text`，把修改后的该轮 push 进 `nextTurns`。
  3. 再将 `frame.turns` 追加到 `nextTurns` 末尾。
  4. 新视图为 `{ ...meta, turns: nextTurns, prefix: frame.prefix }`。
- 任意校验失败时丢弃本地增量基线，立即重新建立不带 `have`/`resume` 的新连接（或重拉 `GET /api/threads/:id?sync=1`），切勿强行拼接。

3. **其他控制帧**：
   - `{"type":"pong"}`：对客户端纯文本 `"ping"` 的心跳响应。
   - `{"type":"closed","reason":"...","reconnect":true}`：会话执行源切换（例如从后台转到桌面），客户端应短延迟后重新订阅。
   - `{"type":"revoked","reason":"这台设备已被移除"}`：设备已撤销，立即清令牌退出。
   - `{"type":"error","error":"..."}`：订阅初始化失败（如会话不存在）。

#### 客户端上行帧（`server.rs:795-805`）

- 仅在 `sync=1` 且文本帧长度 `< 80` 字节时生效：
  - **确认帧**：每处理完一帧 `view` / `delta` 后立即发送 `{"ack": <seq>}`。服务端一次只允许 1 帧在途（`pending`），超过 **30 秒**未收到对应 `seq` 的确认会主动关闭连接。
  - **心跳帧**：发送纯文本 `ping`（不是 JSON），服务端回 `{"type":"pong"}`。

### 5.6 发送消息、新建会话与停止

**`POST /api/threads`**（新建会话，`message`）

```json
{
  "cwd": "/Users/alice/workspace/repo",
  "name": "新任务",
  "text": "先检查测试状态",
  "attachments": []
}
```

- `cwd` 必须是桌面端已存在的绝对目录路径；若提供 `text` 或 `attachments`，创建后会直接发第一条消息。
- **默认标题与自动命名规则**：
  - 客户端显式传了非空 `name` 时按原样固定命名，后续不会自动改写。
  - 未传 `name` 且同时带 `text` 或 `attachments` 时，桌面端直接以首条消息摘要落盘并在桌面连接可用时异步尝试 Codex 原生标题生成。
  - 未传 `name` 且为空会话时，先以占位标题 `"远程会话"` 落盘以便空会话立刻出现在列表中；用户发出第一条消息后，桌面端会自动将其替换为首条消息摘要，并在桌面连接可用时异步尝试 Codex 原生标题生成（若用户在此前或生成期间已手动改名，绝不覆盖；已有旧 `"远程会话"` 不会被批量或被动改名）。标题变更后会同步反映到 `GET /api/threads`、`GET /api/threads/:id` 并唤醒 `GET /api/changes`。
- 响应：`{ "ok": true, "data": { "threadId": "<uuid>" } }`。
- 会话已创建、首条消息未确认时返回 HTTP `400` 和 `{ "ok": false, "error": "...", "data": { "threadId": "<uuid>", "firstMessage": "rejected" } }`。`rejected` 表示执行端明确拒绝，`unknown` 表示结果待核实。保留原草稿并打开该会话，核对后由用户决定是否通过下方消息接口补发。

**`POST /api/threads/:id/messages`**（发送或运行中插话，`message`）

```json
{
  "text": "请顺便补一条单元测试",
  "attachments": [
    { "path": "/.../remote-uploads/2026-12-22/abcd1234-shot.png", "name": "shot.png", "kind": "image" }
  ]
}
```

- 服务端会对 `text` 执行 `.trim()`；`text` 与 `attachments` 不可同时为空。
- 成功响应示例：

```json
{
  "ok": true,
  "data": {
    "kind": "start",
    "result": { "turn": { "id": "turn-42" } }
  }
}
```

- 会话正在运行时 `kind` 为 `"steer"`（插话），否则为 `"start"`（开新一轮）；走后台侧车执行时还会带 `"background": true`。
- **注意异步落地**：`POST /api/threads/:id/messages` 返回 `200` 表示执行器已受理，但对应的 `userMessage` 项可能在随后几百毫秒才出现在会话视图快照或 WebSocket 推送中，**客户端不应把“发完瞬间读一次视图没看到消息”判定为发送失败**。

**`POST /api/threads/:id/interrupt`**（停止当前轮次，`message`）

- 无请求体；空闲会话调用会返回 `400`（`"会话没有在运行"`）。

### 5.7 审批、提问与会话设置

**`GET /api/threads/:id/options`**（`view`）

返回 `{ models, permissionModes, collaborationModes, current }`：
- `models[]`：`{ id, label, description, efforts, defaultEffort, isDefault, serviceTiers }`
- `permissionModes[]`：`read-only` / `auto` / `guardian-approvals` / `full-access`
- `collaborationModes[]`：`default` / `plan`

**`POST /api/threads/:id/settings`**（`full`，下一轮起生效）

可传任意子集（`effort: null` 恢复模型默认档位；`serviceTier: null | "standard"` 恢复标准速度，`"fast" | "priority"` 启用 Fast 模式）：

```json
{
  "model": "gpt-5.4",
  "effort": "high",
  "serviceTier": "fast",
  "permissionMode": "auto",
  "collaborationMode": "default"
}
```

- `model` 必须传 `options.models[].id` 原值，不要自行添加 `provider/` 前缀。
- 成功返回更新后的会话视图。注意：后台侧车模式不支持 `collaborationMode: "plan"`。

**`POST /api/threads/:id/requests/:requestId`**（`full`）

待处理请求位于会话视图的 `requests[]`（每项含 `id`, `method`, `params`）。按 `method` 构造请求体：

| `request.method` | 请求体示例 |
| --- | --- |
| `item/commandExecution/requestApproval` | `{ "decision": "accept" }`（可选值见 `params.availableDecisions`，常见 `"accept"` / `"acceptForSession"` / `"decline"` / `"cancel"`） |
| `item/fileChange/requestApproval` | `{ "decision": "accept" }` 或 `{ "decision": "decline" }` |
| `item/tool/requestUserInput` | `{ "answers": { "<questionId>": { "answers": ["选项或文本"] } } }` |
| `item/permissions/requestApproval` | `{ "response": { "permissions": { ... }, "scope": "turn" } }`（拒绝时 `permissions: {}`） |
| `mcpServer/elicitation/request` | 同意：`{ "response": { "action": "accept", "content": {}, "_meta": { "persist": "session" } } }`；拒绝：`{ "response": { "action": "decline", "content": null } }` |

> 实现注意（`server.rs:617`）：服务端对路径段 `:requestId` 直接做 `serde_json::from_str`（数字如 `3` 解析为 JSON 数字），解析失败则按原始路径段字符串处理，**目前不对路径段做 URL percent-decode**。因此数字 ID 直接放路径段（如 `/requests/3`），简单字符串 ID 直接放原值（如 `/requests/req-1`）。

### 5.8 附件上传与读取

- **`POST /api/uploads`**（`message`）：
  - 请求体为文件**原始二进制字节**（非 multipart，上限 `30 MiB`，不可为空，必须带 `Content-Length`）。
  - 请求头：`Authorization: Bearer <token>`、`Content-Type: <mime>`、`X-File-Name: <percent-encoded 文件名>`。
  - 返回：`{ "ok": true, "data": { "name": "shot.png", "path": "/.../remote-uploads/2026-12-22/abcd1234-shot.png", "kind": "image", "size": 12345 } }`。
  - 随后在 `POST /api/threads/:id/messages` 的 `attachments` 中原样带回 `{ path, name, kind }`（单条消息最多 9 个附件，仅接受上传目录内的绝对路径）。
- **`GET /api/uploads/raw?path=<path>`**（`view`）：读取已上传文件原字节。
- **`GET /api/threads/:id/image?path=<path>`**（`view`）：读取该会话消息中实际引用过的本地位图图片（上限 `30 MiB`，与上传上限一致；助手 Markdown 图片严格限定在会话工作目录或上传目录内，桌面用户结构化图片附件放行其实际附带的非敏感路径）。

### 5.9 队列、会话操作、已读与目录

- **`GET /api/threads/:id/queue`**（`view`）→ `{ items: [{ id, text, editable }] }`。
- **`POST /api/threads/:id/queue`**（仅新版桌面已连接时可用，`operations.rs`）：
  - `add`（`message`）：`{ "action": "add", "text": "..." }`（注意：会话空闲时入队可能立即开始执行，队列随即变空）。
  - `update` / `delete` / `start` / `reorder`（`full`）。
- **`POST /api/threads/:id/actions`**：
  - `fork`（`message`）：`{ "action": "fork" }` → `{ "threadId": "<新UUID>" }`。
  - `rename`（`full`）：`{ "action": "rename", "name": "..." }`（≤ 200 字符）。
  - `archive` / `unarchive` / `compact`（`full`，运行中禁止）。
  - `revert`（`full`，运行中禁止）：`{ "action": "revert", "beforeTurnId": "...", "expectedLastTurnId": "..." }`。
- **`POST /api/threads/:id/read-state`**（`message`）：`{ "revision": "...", "unread": false }` → 返回更新后的 `readState`（版本冲突直接报错，客户端不得盲目重读覆盖）。
- **`GET /api/fs/dirs?path=<dir>`**（`message`）：列出非隐藏子文件夹及 `git` 标记。

---

## 6. HTTP 状态码与错误处理

| HTTP 状态码 | 含义 | 客户端建议动作 |
| --- | --- | --- |
| `200` | `ok: true` 成功（注意业务错误不走 200） | 解析 `data` |
| `400` | 参数无效、配对码错误/过期/作废、业务前置条件不满足、或未知 `/api/*` 路由 | 展示错误说明；**不要自动重试**；配对失败时停止继续尝试其他地址 |
| `401` | 未带令牌、令牌无效、在公网/局域网误用本机主令牌、或设备已被撤销 | 立即清除本地设备令牌、关闭长连接与轮询、引导重新扫码配对 |
| `403` | 携带了跨域 `Origin` 或设备当前角色权限不足 | 原生客户端检查是否误带 `Origin`；权限不足时调 `GET /api/me` 同步最新角色并提示用户 |
| `404` | 非 `/api/*` 路径、或图片/上传文件不存在 | 按资源不存在处理 |
| `421` | `Host` 不在允许范围（典型原因：公网隧道已关闭、重连中、或 Quick Tunnel 重启后换了新域名） | 提示用户检查桌面端隧道状态或重新扫码，避免高频重试 |

---

## 7. 重连、切网与严禁自动重发的操作

### 重连与切网（Wi-Fi ↔ 蜂窝 / 前后台切换）

1. **网络切换或回到前台时**：
   - 中断旧的 `/api/changes` 长轮询与旧的 WebSocket 连接，避免在已失效的 TCP 句柄上干等超时。
   - 重新发起 `/api/changes` 监听并按需刷新会话列表。
   - 对当前打开的活跃会话，用内存中保存的 `(prefix, cursor, lastSeq)` 重新连接 `/api/threads/:id/stream?sync=1&have=...&resume=...&lastSeq=...`；若服务端退回 `seq=1` 的完整 `view` 帧，说明基线已变化，直接以新全量视图替换。
   - 连续连接失败采用指数退避（例如 `1s → 2s → 4s … ≤ 30s`）；如遇极端代理不支持 WebSocket，可降级单飞轮询 `GET /api/threads/:id?sync=1` 并在稍后恢复尝试 WebSocket。
2. **公网与局域网切换时的 TLS 边界**：
   - 局域网自签入口依赖 `fp` 指纹固定；公网隧道入口（OpenTunnel / Cloudflare）必须使用系统 CA 校验。
   - 若客户端同时保存了局域网地址和公网地址，**必须按每个地址独立绑定信任策略**，绝不能拿局域网自签 `fp` 去校验公网域名，也不能在无 `fp` 时关闭证书校验。

### 严禁自动重发的操作

Codex++ 远程控制服务端**不接收客户端幂等键**（例如 `send` / `queue add` 都是在桌面端内部临时生成 `clientUserMessageId`）。以下写操作一旦发出且遇到超时、断网、TLS 中断等**结果未知**的情况，**严禁自动重发**，必须先刷新会话状态由用户核对后再决定是否手动重发：

- `POST /api/threads/:id/messages`（重复发送会导致同一条提示被执行两次或插话两次）
- `POST /api/threads`（会创建重复会话）
- `POST /api/threads/:id/requests/:requestId`（审批、权限授予、回答提问具有不可逆副作用）
- `POST /api/threads/:id/interrupt`（延迟重发可能误停后续新开始的轮次）
- `POST /api/threads/:id/queue`（所有变更操作；特别是 `add` 在空闲时会直接触发执行）
- `POST /api/threads/:id/actions`（`fork`/`compact`/`revert`/`archive`/`unarchive`/`rename`）
- `POST /api/threads/:id/settings`、`POST /api/threads/:id/read-state`、`POST /api/automations`

> 若希望支持离线暂存草稿（参考内置网页端做法）：只允许在**发出请求之前已明确离线**的情况下，经用户明确确认暂存**单条纯文本草稿**，且恢复联网回到前台后必须先调 `GET /api/me` 复核设备与权限，并在编辑/加附件/切会话/过期时撤销暂存；**绝不可对已发出但未收到响应的请求执行自动补发**。

---

## 8. 安全要求（第三方客户端实现红线）

1. **绝不使用本机主令牌**：公网与局域网入口在服务端已硬性拒绝主令牌；客户端只应通过 `/api/pair` 换取可独立撤销的设备令牌，不提示用户粘贴 `#token=` 主令牌。
2. **严格 TLS 证书校验**：
   - 公网入口（OpenTunnel / Cloudflare）：始终使用系统根证书与标准主机名校验，**禁止**信任任意证书或跳过 HostnameVerifier。
   - 局域网入口：仅在用户扫描含 `fp` 的配对码时，针对该局域网地址固定校验叶子证书 SHA-256 指纹。
3. **凭据安全存储与脱敏**：
   - 设备令牌必须存放在平台加密存储（Android Keystore / EncryptedSharedPreferences、iOS Keychain 等）。
   - 配对码、完整配对 URL、`Authorization` 头、设备令牌不得写入日志、崩溃上报、Analytics 或明文剪贴板历史。
4. **最低权限原则**：引导用户在桌面端按需选择 `view` / `message` / `full` 中的最低权限；对设备无权的操作在 UI 上提前禁用，并尊重服务端 `403` 响应。
5. **不依赖未公开内部接口**：第三方客户端只应调用本文档列出的设备鉴权接口，不得尝试访问或依赖 `/api/jiajia/tool`、CDP 调试端口或桌面内部 IPC。

---

## 9. 稳定性与版本兼容性说明

当前远程控制 HTTP/WebSocket API **没有显式的 `/api/v1` 路径版本号**（`versions.rs` 仅管理 Codex 桌面内部 IPC 协议版本）。本文描述的是当前实现，不构成兼容性承诺，升级 Codex++ 后请重新验证。下面按变动的可能性分两档，方便安排防御性处理：

### 变动可能性较低（内置网页端也依赖）

- 鉴权模型：`/api/pair`、`Authorization: Bearer <64位设备令牌>`、`Scope::Tunnel` Host / Origin 校验、`view` / `message` / `full` 角色分级、撤销后 HTTP `401` 与 WS `revoked` 帧。
- 统一 JSON 封装：`{ "ok": true, "data": ... }` / `{ "ok": false, "error": "..." }`。
- 核心会话路由：`/api/me`、`/api/threads`（标准分页与搜索）、`/api/threads/:id`、`/api/threads/:id/earlier`、`/api/threads/:id/stream`（含 `sync=1` / `have` / `resume` / `lastSeq` / `ack` / `ping`）、`/api/threads/:id/messages`、`/api/threads/:id/interrupt`、`/api/threads/:id/options`、`/api/threads/:id/settings`、`/api/threads/:id/requests/:requestId`、`/api/changes`、`/api/uploads`。

### 更可能变化（请宽容解析，不要写死）

- **`turns[].items[]` 结构**：直接透传自 Codex 上游协议（并由桌面端补充少量便捷字段），未来可能新增 `type` 或字段；客户端遇到未知 `item.type` 应安全跳过或降级展示，切勿解析失败报错。
- **`earlierCursor` 内部格式**：视为不透明字符串（opaque token），仅在请求 `/earlier` 时原样与对应 `before` 一起回传，不要解析或构造其内容。
- **可选扩展路由**：`GET /api/threads?index=1` 增量索引、`/api/threads/:id/queue`、`/api/threads/:id/actions`、`/api/threads/:id/files|file`、`/api/automations`、`/api/jiajia/*`、`/api/mirror` 依赖桌面端具体版本能力，可能按需新增字段或调整行为。
- **错误文案**：`error` 字段为面向用户的中文提示，可能随版本润色，客户端逻辑应依据 HTTP 状态码与结构化字段判断，不要强依赖 `error` 字符串精确匹配。
