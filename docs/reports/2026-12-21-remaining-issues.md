# 2026-12-21 十五条议题的处理与验收

范围按本轮开始时的清单固定。下面列出已在代码中处理的行为、复现方式和仍缺少的证据。合入主线与客户端发版是两个步骤。

## 验收环境和结果

- 在 macOS arm64 上执行 `cargo test --locked --workspace --no-fail-fast -- --skip macos_update_real_native_dmg`，按每个测试程序最后一条结果汇总，7,204 项通过，55 项默认忽略。另串行执行两项真实 DMG 安装和失败回滚测试，两项通过。定向复测和压力测试不重复计入。
- 管理器 `npm run test` 通过 3,126 项，跳过 2 项。`npm run check`、Vite 构建、供应商编辑分片、英文和繁体注入词典以及渲染产物一致性检查均通过。
- `node tools/i18n-verify.mjs` 仍报告英文词典已有的缺项和失效项。普通文案分别为 538 和 1,173 条，模板分别为 70 和 226 条。排除总数行后，问题清单与改动前逐行一致。繁体词典未新增缺项。
- 已构建 Release 管理器，核对签名、运行二进制标识和本地监听。固定开发实例的状态目录和启动配置保持不变。未发版，未调用付费模型，未在 Windows 实机上检验桌面行为。

## 网关与会话

| 议题 | 改动与使用方式 | 实测和边界 |
| --- | --- | --- |
| [#3871](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3871) | 按凭据、实际模型和请求用途隔离限流、熔断、订阅耗尽。先识别自动审批，再改写模型。HTTP 和 WebSocket 报告当前通道及其等待时间。 | 同一凭据的普通模型、另一模型、审批及改写后的审批双向隔离。独立供应商仍可用，4,694 秒和 611 秒两组等待互不覆盖。认证失效、用户明确设置的额度上限以及并发限制仍然生效。 |
| [#3348](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3348) | 在模型测试中点「复测并恢复此模型」。普通探测不解除冷却。 | 完整文本复测成功后只清除本次凭据、配置和模型在复测前的本地限流。复测期间新出现的错误、其他模型和上游真实限额均保留。 |
| [#3748](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3748) | 「获取模型使用的 Key」可单独指定一次目录请求使用的凭据。添加、编辑和纯 API 直连都可切换。 | 同一模拟站点用 A 得到 403 余额不足，用户改用 B 后成功。不会自动遍历密钥、把旧密钥发往新站点、切换运行凭据或用局部结果覆盖原目录。余额需由上游处理。 |
| [#3870](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3870) | 处理助手消息开头连续的配对思考段。适配原生 Responses、WebSocket、Chat 转换和非流式 JSON。 | 覆盖跨字节分片、模型别名、连续工具调用、多个内容块、拒答和终态对齐。已发布的思考不会被空结束帧重放为正文，下一响应重新编号。普通正文和代码中的标签原样保留。 |
| [#3716](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3716) | 修复长会话压缩和续聊中合并帧、缺最后空行的完整终态。自定义直连可在「Codex 当前登录」中选择「保存并使用当前 ChatGPT 登录」。 | 见下方三条路径的连续压缩回归。登录复用需要已有的真实桌面登录，由用户确认后在本机保存。独立直连的上游 502、503 或缺失终态仍会报告失败。 |
| [#3625](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3625) | 管理器升级时短暂等待固定端口交接，支持 HTTP 的 `Expect: 100-continue`。代理未运行时可点「启动本地服务」。 | 覆盖延迟让出端口、显式停止取消等待、正文发送握手和 DeepSeek 续聊。重新启动监听保留已有绑定和凭据，不重放可能已计费的请求。 |

### 连续压缩回归

[网关端到端测试](../../crates/codex-plus-core/tests/gateway_e2e.rs) 使用回环 HTTP 服务和合成历史，分别经过直连、显式网关和本地代理转网关。每条路径连续压缩并续聊 3 次，检查 9 个压缩断点、9 个终态、用量、思考项与正文。上游一共收到 18 次请求，没有额外重发。另在 Release 下运行网关和常驻 helper 两项端到端测试。此场景验证代理对真实 HTTP 字节流的处理，不能保证第三方站点的可用性。

## 桌面与稳定性

| 议题 | 改动与使用方式 | 实测和边界 |
| --- | --- | --- |
| [#3852](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3852) | 聚合登录出现旧的身份标记时，可在管理器点「修复登录标记」。仅匹配当前账号时原子修复，保留实时令牌与 API Key。 | 在断网沙箱内用合成凭据和本机 app-server 复现。仅补时间戳仍识别为 API Key，仅修正模式仍无身份，两者正确才识别为 ChatGPT。没有代开远程控制，账号、工作区授权仍由官方服务决定。 |
| [#3795](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3795) | Windows 新建项目时允许原目录选择按钮被重建。只有本次选择对应的同窗口、同源、未修改输入框可以接收一次漏送的目录。 | 隔离桌面实例的原生表单配合模拟的 Windows 事件复现，覆盖重建、消息漏送、取消和用户已编辑。排除远程与 WSL 路径，不自动提交。未在 Windows 真机运行。 |
| [#3825](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3825) | 在「拓展 → 皮肤」分别安装、启用或卸载 Dream Skin。首次使用保持原生外观，升级保留原选择。 | 从默认注入移出皮肤运行代码。卸载撤下样式、接口和扫描逻辑，保留个人素材。旧版示例壁纸单独下载、可卸载。可信模块仍随程序离线提供。已在隔离实例核对安装、取消和卸载。 |
| [#3858](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3858) | 侧栏滚动避开正文扫描，合并行更新，减少图标图层合成。轮询与滚动优化可分别关闭。 | 见下方采样。Windows GPU 的帧间隔和机器负载仍待同环境实测。 |
| [#3362](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3362) | 减小每连接的异步任务，修复 DSH 托管补丁缺少尾标记时的边界判断。先核对整组，再还原凭据，保留其他手写配置。 | 两笔 525,411 和 1,046,520 字节的合成请求并发等待响应头，常驻服务仍可用。无法据此确定 Windows 快速终止 `0xc0000409` 的故障栈。建议保留进程版本、故障模块和偏移，不要在公开评论上传完整转储。 |

### 侧栏和空闲轮询

- macOS 隔离桌面实例使用 340 行合成侧栏和滚轮事件。对照追踪均有 106 个 wheel 事件，Chromium 事件分派累计耗时约 992 → 38 ms，Layerize 累计耗时约 941 → 287 ms。追踪引入额外开销，累计耗时不能直接换算帧率。
- [空闲桥接测试](../../apps/codex-plus-launcher/src/idle_bridge.rs) 使用沙箱、1,000 条合成消息和真实 Rust 只读路由。两组先预热 30 秒再同时运行 600 秒，桥接次数从 1,110 降至 280。约每 250 ms 采样，2,399 个间隔内 Rust 测试宿主平均 CPU 为 0.360% → 0.123%，峰值为 8.30% → 8.06%。采样不含真实桌面渲染和 Windows 整机开销。
- 在隔离实例注入前可分别设置 `window.__CODEX_PLUS_SIDEBAR_SCROLL_OPTIMIZATION__ = false` 或 `window.__CODEX_PLUS_ADAPTIVE_POLLING__ = false` 做对照。重新载入并移除覆盖值恢复默认行为。

## 客户端接入与统计

| 议题 | 改动与使用方式 | 实测和边界 |
| --- | --- | --- |
| [#3869](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3869) | 供应商页增加[官方 Skydive](https://help.openai.com/en/articles/20001745-using-skydive-on-mac-and-windows)入口，仅主窗口可以请求打开固定地址。 | 检查本机桌面端入口、系统版本和 Windows 安装布局。账号资格、工作区授权和实际连接由 ChatGPT 管理。普通第三方模型路由不会自动获得此能力。 |
| [#3839](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3839) | VS Code Chat 可以在草稿中设置 Copilot 自备模型开关和 Codex 扩展偏好。显式保存后生效。Claude Code 和 Codex 有各自的接入与模型选择。 | 覆盖保存、回读、重置和保留其他设置。内置 Claude 框架仍由 [VS Code 的框架机制](https://code.visualstudio.com/docs/agents/run/agent-harnesses)控制，[Copilot 自备模型](https://code.visualstudio.com/docs/agent-customization/model-providers)不会自动出现在所有框架。 |
| [#3779](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3779) | [Agent 协作](../agent-collaboration.md#workbuddy-code-和-trae-cli)可按需启用 WorkBuddy Code 和 TRAE CLI，使用已有 MCP 委派、审批和续聊流程。 | 本地模拟进程覆盖标准输入、身份校验、失败、截断、非零退出和诊断隔离。未登录真实账号或消费积分。使用目标 CLI 的账号和计费方式，不提供桌面私有凭据或额度转发。 |
| [#3306](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3306) | 已核实且未变化的来源跳过重复入队。打开新版索引前校验版本并拒绝不兼容的写入。 | [合成数据压力测试](../usage-token-snapshot.md)用 2,000 个来源、100,000 条记录测量盘点，另用 500,001 条记录验证分批提交。重开后盘点从 8 轮约 218 ms 降至 1 轮约 59 ms。原始日志仍是计数来源，原查询入口和迁移策略保留。 |
