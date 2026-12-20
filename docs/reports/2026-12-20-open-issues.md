# 2026-12-20 议题处理与复测记录

本次按开始核对时的 33 条开放议题整理。对主线已经合入的修复，本轮核对了实际行为和回归用例。其余项目分别列出改动、使用方法和仍需复测的条件。

## 复测摘要

- 在 macOS arm64 上运行 `cargo test --locked --workspace --all-targets -- --test-threads=4`，汇总每个测试程序的最终结果，共 7,145 项通过，0 项失败，54 项默认忽略。单独补测的项目不重复计入。
- Ubuntu 和 Windows 首轮检查暴露了 IPv6 测试服务器过早应答的问题，Windows 还发现热更新测试仍在匹配旧 JPEG。IPv6 用例改为用 HTTP 模拟服务器接收完整请求，另在本机连续通过 12 次。两类皮肤注入测试都核对实际写入的透明 PNG。
- 管理器 `npm test` 通过 3,101 项，0 项失败，跳过 2 项。两项可选检查分别需要已核对的 Capnweb 分片和三份兼容的原生浏览器服务样本。另用 macOS 服务文件尝试后，结构检查拒绝了不匹配的回调，保留原校验要求。类型检查、Vite 构建、四项分片校验和浏览器检查器打包校验通过。另跑的 31 项原生脚本测试全部通过。
- 官方 OpenTunnel 客户端通过本地中继转发 TLS。错误域名返回 421，跨站请求返回 403，主令牌返回 401。配对只读设备查询返回 200，写入返回 403，撤销后查询返回 401。重新连接时域名不变，身份失效会停止重试。
- 隔离 Chrome 中的触屏和桌面视图各断网三次。每个视图都只读取一次完整会话，之后三次按已确认序号接收增量。经确认的文字只发出一次，编辑和设备降权均取消待发。可用 [完整页面测试](../../scripts/test-remote-reconnect.cjs) 复现。
- 在 Release 配置下用隔离桌面客户端测得主窗口就绪 600 ms，首次注入 624 ms，强制刷新并确认新文档可用 385 ms，修复后 177 ms。常驻服务同时处理两笔约 0.5 MB 和 1 MB 的本地请求后仍可用。详见[桌面复测步骤](../desktop-issue-verification.md)。
- 在同一台 Mac 的固定实例上，优化前后各采样约 40 秒，管理器进程 CPU 时间分别为 5.71 秒和 1.75 秒。两份样本中都有 CDP 查询，后者未观察到查询路径调用 `load_native_certs`。进程有其他后台工作，短时结果不能推算 Windows CPU 或滚动帧率。
- 真实 Codex CLI 在临时目录中的模型目录和会话恢复测试通过 5 项。在 Chrome 中检查了两套平台样式、两种显示模式和三类背景来源，共 12 种组合。Release 管理器构建成功，检查二进制确认包含 OpenTunnel，未发现原两张人物壁纸的原始数据或 Base64 副本。
- 本次未连接付费模型、远端 SSH 主机或真实微信账号，也未在 Windows 和 Android 真机验收。依赖特定系统、账号权限和真实网络的结论以各行说明为准。

## 跨网、会话和协作

| 议题 | 使用方式或变更 | 验证结果与限制 |
| --- | --- | --- |
| [#3819](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3819) | 管理器内置 [OpenTunnel 0.7.0](https://docs.rs/opentunnel/0.7.0/opentunnel/)，在「远程控制 → 浏览器跨网 → 连接方式」选择后单独确认。设备专用端口保留配对和权限分级，身份按服务保存。 | [远控说明](../remote-control.md)。本机中继用真实 SDK 和 TLS 验证域名、来源、设备权限、撤销和同域重连。未开公网，未测 Android 蜂窝切网。现有 PWA 支持此入口，未适配其他客户端的私有协议。 |
| [#3852](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3852) | 主线已补齐真实 ChatGPT 登录态的 `auth_mode` 和 `last_refresh`，修复聚合模式下登录信息不完整的问题。 | 已覆盖登录信息合并。仍需核对桌面和 Codex 的登录账号是否一致，以及所属工作区是否允许远程控制。 |
| [#3770](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3770) | 为已登记的 Linux SSH 主机提供临时跟随本机供应商的入口。确认后建立反向转发，下一次请求读取当前选择，退出时校验并还原。 | [SSH 步骤](../local-gateway.md#ssh-远端临时跟随本机供应商实验)。沙箱验证了切换、异常退出和配置冲突。未连接真实服务器，不迁移历史和模型目录。 |
| [#3442](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3442) | 「会话管理」可按账号导入桌面侧栏的 ChatGPT 标题和链接，也支持导出包、分卷 JSON 和批量链接。可搜索、另存或移除本地索引。 | 只取当前主窗口已加载且可见的条目，最多 500 条。用隔离客户端和合成条目验证筛选，未登录读取云端历史。移除本地条目不改云端。 |
| [#2833](https://github.com/BigPizzaV3/CodexPlusPlus/issues/2833) | 「Agent 协作 → 多模型讨论」支持提案、审阅、裁判和自定义专业方向。绑定微信的本人可发 `/讨论` 查看模型，发 `/停止讨论` 取消。 | [用法](../agent-collaboration.md#在管理器和微信发起多模型讨论)。模拟微信网关验证权限、附件拒绝、三轮回传、故障停止和断开取消。未发送真实微信消息。 |
| [#3828](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3828) | 主线已有「自动批准后续任务」，默认关闭。已有任务须人工批准，窗口不可见时暂停，离开委派页或配置变化后关闭。 | 已核对前端审批队列和开关生命周期。该议题在本轮核验期间已由上游关闭。 |
| [#3306](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3306) | 沿用按本机授权开启的 SQLite Token 索引，补充重开后读数的断言和可复现步骤。 | [持久索引](../usage-token-snapshot.md)。另跑 2,000 会话的重开测试和 500,001 条记录的分批处理测试。 |

## 模型、供应商和网关

| 议题 | 使用方式或变更 | 验证结果与限制 |
| --- | --- | --- |
| [#3850](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3850) | 可选「整个会话固定（重启保留）」。按 Agent、模型组和会话摘要保存成员及模型，24 小时后过期。 | 覆盖重启、成员禁用或移除、临时顶替和到期。既有策略保持原行为。 |
| [#3816](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3816) | 在 Claude Code 高级设置里选择将当前绑定的模型和模型组追加到 `/model`，保留内置角色。 | 验证开关和还原。客户端需支持 [`modelPicker.options`](https://code.claude.com/docs/en/settings-reference#modelpicker)。 |
| [#3781](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3781) | 可选用 Claude Code 的[本地分类器](https://code.claude.com/docs/en/permission-modes#choose-the-classifier-model)为自动模式指定判定模型与目标。目标不再可用时停止改派。 | 验证独立路由、设置回滚和失效处理。依赖客户端支持，服务端强制判定仍可能要求人工审批。 |
| [#3810](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3810) | 导入 CC Switch 目录时读取逐模型 `tool_mode`，直连和网关可指定 `direct` 或 `code_mode_only`。 | 只在原生 Responses 路径和组内候选兼容时发布。覆盖旧目录、混合组和原有手写配置。 |
| [#3803](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3803) | 本地服务可选[本地压缩缓存复用](../local-compaction-cache.md)，适用于兼容的纯 API Responses 上游。 | 按模型、供应商、密钥和会话隔离。换专用压缩模型不复用，实际命中取决于上游。 |
| [#3799](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3799) | 可单独确认原生视频上传的默认 Files 目标。锁定上游地址和凭据，变更后需要重选。 | 覆盖上传、引用、删除和错误目标拒绝。需要上游本身支持 Files 和视频输入，未用付费模型实测。 |
| [#3698](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3698) | 保留 Student 身份。没有独立模型时，按账号授权显示自动标准档或对应的 Fusion 自动入口，每次调用前向上游申请选模。 | 覆盖模拟授权、限流回退和拒绝。只覆盖 HTTP 自动标准档，未验证真 Student 账号、完整[多模型 Fusion](https://docs.github.com/en/copilot/concepts/models/copilot-fusion)、高档位或 WebSocket。 |
| [#3348](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3348) | 测试结果显示实际模型和凭据对应的本地冷却时间，帮助排查探测成功后真实请求仍收到 429。 | 核对不同密钥的冷却隔离。探测不会清除限流，也无法保证后续有额度。 |
| [#3748](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3748) | 区分上游余额不足的 403 与模型列表解析错误，提示检查余额或手动添加，清理错误里的凭据回显。 | 覆盖模拟响应和脱敏。手动添加不能消除上游账户限制。 |
| [#3625](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3625) | 内联压缩读等待的下限调整为 600 秒，保留显式禁用超时的设置。识别紧贴结束标记的完整成功帧。 | 验证超时分流、黏连帧和失败终态。普通请求沿用原设置。 |
| [#3716](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3716) | 保留窗口过长等真实错误，断开时记录残帧长度，不记录正文。 | 上游未发送完整终态时仍报告断流，不能推断回答已经完成。 |
| [#3817](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3817) | 在「连接与供应商」预览还原并选择自行管理 Codex。停止接管后才可另行确认解除受管模型目录。 | 修改前校验文件与目录指针。保留用户设置，冲突时停止写入。 |
| [#3220](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3220) | 从网关回到直连时支持预览和还原。Windows 按目标协议选择代理，尊重 PAC 明确返回的直连结果。 | [恢复步骤](../local-gateway.md#恢复直连或自行管理-codex)。用真实 CLI 和临时目录验证恢复。Windows 系统代理行为仍需真机核对。 |
| [#3840](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3840) | 主线已拦截证书参数与虚拟账号不一致的 Windows 主进程。启动时提示重启，重启流程重新拉起客户端。 | 已验证同调试端口下证书参数不匹配的判定和工作空间设置响应。未在 Windows 26.1215 客户端复现 432。 |

## 桌面、注入和外观

| 议题 | 使用方式或变更 | 验证结果与限制 |
| --- | --- | --- |
| [#3858](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3858) | 合并只读调度，空闲降频，前台或新一轮任务开始时唤醒，热重载停用旧调度器。本机 CDP 探测复用客户端，目标和浏览器身份仍逐次读取。 | 十分钟仿真桥接请求从 1,110 次降到 280 次。macOS 隔离窗口两组都无超过 50 ms 的长帧，不能据此认定 Windows 卡顿已消失。 |
| [#3843](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3843) | Windows 托盘和快捷面板增加「Codex 窗口」，从多开列表可恢复指定窗口。 | 按监听进程、创建时间、端口、代次和应用路径核对目标。已验证列表与路由，需 Windows 真机最小化后复测。 |
| [#3795](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3795) | Windows 本机新建项目增加「使用系统选择器」，只回填目录，仍由使用者确认创建。 | 在隔离客户端模拟 Windows 验证回填和取消。原生选择器失效原因尚未确认。 |
| [#3736](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3736) | 侧栏跟随实际宽窄模板，等待迟到的图标，避免反复移位和复制原生项目操作标记。 | 对比原生图标与隔离窗口中晚到的窄栏模板。不修改客户端远程分发的布局。 |
| [#3559](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3559) | Windows 包启动在确认监听进程后等待主窗口调试通道，重新核对进程身份，分别记录端口与页面就绪。 | 覆盖超时和恢复逻辑。仍需在 Windows 应用包环境验证。 |
| [#3191](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3191) | 冷启动和已有窗口使用同一套主页面判定，仅看到后台工作线程时继续等待，断线可重新注入。 | macOS 隔离客户端实测冷启动、刷新和恢复。未在报告问题的旧版客户端复测。 |
| [#3362](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3362) | 崩溃摘要按进程关联故障前 30 秒的脱敏统计。为常驻服务增加大请求并发回归。 | 两个不同大小的请求同时在途后服务可用。未复现原始 Windows 闪退，仍需同版本故障模块、偏移和调用栈。 |
| [#3825](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3825) | 默认保留原生外观。旧版两张人物壁纸从内嵌模板移出，需要使用者确认下载，校验后可单独卸载。 | 保留主题引擎、原有标识和用户自备素材。验证了校验值、拒绝跳转以及取消时不下载。 |

## 外部 Agent 和扩展

| 议题 | 使用方式或变更 | 验证结果与限制 |
| --- | --- | --- |
| [#3782](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3782) | Linux 补齐 DeepSeek Harness 的 pnpm、npm、mise、asdf 等搜索位置，刷新立即重扫，折叠组也能搜 `dsh`。同时降低网页搜索上下文的线程栈占用。 | 覆盖 Linux 路径模拟、刷新和默认栈回归。Ubuntu 桌面未实测。 |
| [#3839](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3839) | 接入页解释 [VS Code Chat 的框架和远程限制](../local-gateway.md#vs-code-chat-和客户端内置额度)。 | 本机 Copilot 中配置的模型不会自动注册给独立 Claude 或 Codex 框架。 |
| [#3779](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3779) | 接入页说明通过服务商允许外部调用的 API 共享模型的方法。 | 不读取 WorkBuddy 或 Trae 私有凭据，不转用客户端专属积分。 |
| [#3667](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3667) | 经本机授权后，Node 请求扩展可用 `context.limitRequest` 收紧重试、等待时间和并发连接数。 | [扩展文档](../../EXTENSIONS.md)。覆盖并发排队、退出释放、取消退避和后端复核。未放开任意配置写入。 |
