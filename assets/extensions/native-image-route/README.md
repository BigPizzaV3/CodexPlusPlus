# ChatGPT 原生图片路由

独立的 Codex++ 后台扩展包。它只提供原生图片操作的策略决策，不创建额外面板、命令或路由，也不读取、保存或转发 API 密钥。

## 兼容要求

此包必须配合包含 `feature/native-image-route` 宿主实现的 Codex++ 构建。仅安装扩展到官方旧版 Codex++ 不会改变原生图片页行为。

安装整个 `native-image-route` 目录到 `%APPDATA%\Codex++\user_scripts\native-image-route`，再从 Codex++ 的扩展设置启用。包默认处于 `inspect`，不会发送请求。停用扩展即可立即关闭宿主接管；移除时先停用，再删除该目录。

## 模式

- `inspect`：仅检查并拒绝路由。
- `fixture`：通过宿主生成带 `TEST` 标记的本地图片，不访问 API。
- `route`：宿主在每次图片请求前显示单次确认；确认后使用 Codex 当前绑定的 API 图片模型。

模型目录动态读取网关中已启用的自定义纯 API 生图模型，排除官方登录账号和服务端自选模型。已指定模型时使用该绑定；未指定时，仅在 `gpt-image-2` 候选唯一时使用默认值。多个 API 存在同名候选时拒绝隐式选择，请在 Codex++ 的生图设置中明确选择完整模型绑定。

扩展自身不授权付费请求。宿主还须验证原生请求来源、图片意图、模型绑定、资产归属、幂等状态和单次发送限制。拒绝、停用、未知任务结果或上游错误均不得切换 API 或自动重试。

服务仅接收宿主构造的脱敏摘要，不接收原始页面请求、提示词、图片内容、路径、请求头、认证信息或 API 配置。具体服务和输入约定见 `backend/policy.mjs`。

## 离线测试

在仓库根目录运行：

```powershell
node --test assets/extensions/native-image-route/tests/policy.test.mjs
```

该测试不联网、不读取密钥，也不调用生图网关。
