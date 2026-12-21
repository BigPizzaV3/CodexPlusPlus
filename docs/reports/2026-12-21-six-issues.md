# 六项跨客户端与稳定性改动的复测记录

2026-12-21，macOS arm64。本轮使用隔离源码、临时用户目录、本机模拟上游和合成会话。最终复测基于 [0f73839cd](https://github.com/BigPizzaV3/CodexPlusPlus/commit/0f73839cd6cbd03d7237d0e5400413cae3dd0047)。未调用真实付费模型，未替换已有的本地测试实例。下列数据用于复测，不代表每台 Windows 电脑上的耗时或资源上限。

## 接入与操作

| 议题 | 操作 | 已检查的边界 |
| --- | --- | --- |
| [#3839](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3839) | 在「Agent 接入」启用 VS Code Chat 或 Insiders，保存供应商和模型。在「内置 Claude 框架」选择模型并确认「打开独立窗口」。本地 Agents 选择 Claude。 | [两套 VS Code 绑定](../local-gateway.md)各用自己的令牌和模型列表。实测回环 HTTP 请求及流式响应。用两个不同上游核对含点号和日期的模型及旧别名。切换绑定的上游后，普通计数请求和 zstd 压缩请求均按配置脱敏，格式错误不转发。VS Code、Insiders 和 DSH 不再把待计数的上下文发往独立 Claude 的绑定。本机没有安装这两个编辑器及其 Claude SDK，仍需在实际窗口验收。 |
| [#3779](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3779) | 登录官方 CLI 并启用对应的子 Agent。在协作 MCP 调用 [`ask_model`](../agent-collaboration.md#从另一个-agent-指定模型提问3779)，传入 `agentId`、`model`、`prompt`，核对问题、模型和计费再手动批准。 | 用模拟 CLI 验证按次审批、模型参数、临时目录、结果读取和拒绝路径。不会改默认模型或接受项目目录。目标 CLI 仍能使用其本机权限和登录，积分、模型可用性和费用由该服务决定。没有导出私有凭据或提供积分转发 API。 |
| [#3869](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3869) | 供应商页 → Skydive → 检查安装。找到另一份带组件的安装后，可明确选择仅本次打开另一版本。 | 检查不启动桌面端。已核对本机 ChatGPT 26.1215.41732 的组件和 Windows 安装布局夹具。打开请求由[官方桌面端](https://help.openai.com/en/articles/20001745-using-skydive-on-mac-and-windows)处理，不验证账号资格。普通第三方 API 没有因此接入实时信令。macOS 的「设置 Computer Use」仅导航到独立的工具设置。 |

切换 VS Code 绑定后先退出先前的专用窗口再重开。独立窗口中的扩展和终端可能继承本机网关访问令牌，只用于可信工作区。请参见 [VS Code 的框架说明](https://github.com/microsoft/vscode-docs/blob/main/docs/agents/run/agent-harnesses.md)、[Claude 网关模型发现](https://code.claude.com/docs/en/llm-gateway-protocol#model-discovery)、[WorkBuddy CLI](https://www.workbuddy.ai/docs/zh/cli/cli-reference) 和 [TRAE CLI](https://docs.trae.cn/cli_non-interactive-execution?lang=zh)。

## [#3858](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3858) 只读轮询与滚动

### 空闲会话

同一版 Rust 读取端，两个独立沙箱在本机同时运行，20 个会话，预热 30 秒后记录 600 秒。使用真实桥接调度代码、SQLite 线程表和本地 helper。每 250 ms 读取一次各自的测试宿主进程 CPU 时间，2,400 个样本，单核满载按 100% 计。进程指标含测试服务，不含 Node 驱动和桌面渲染。

| 桥方法或指标 | 固定轮询 | 自适应轮询 |
| --- | ---: | ---: |
| `/backend/status` | 120 | 60 |
| `listSessions` | 100 | 30 |
| `readEventsSince` | 400 | 60 |
| `/thread-usage-live` | 120 | 40 |
| `/request-log/recent` | 120 | 40 |
| `/proxy-status` | 250 | 50 |
| 10 分钟合计 | 1,110 | 280 |
| 每分钟 | 111 | 28 |
| 平均 CPU | 0.130% | 0.063% |
| 单次采样峰值 | 8.22% | 8.00% |
| 首次 20 份尾读的起止跨度 | 216 ms | 3,116 ms |
| 首刷 250 ms 内最大请求数 | 23 | 5 |

空闲请求减少约 75%。基于最新主线的独立复测中，两组每条路由的请求次数均与上表一致。两次有效对照的峰值有波动，不能得出峰值也下降的结论。

| 基于最新主线复测 | 固定轮询 | 自适应轮询 |
| --- | ---: | ---: |
| 10 分钟请求总数 | 1,110 | 280 |
| 进程 CPU 时间，秒 | 0.77 | 0.36 |
| 平均 CPU | 0.128% | 0.060% |
| 单次采样峰值 | 4.18% | 7.92% |
| 首次 20 份尾读的起止跨度 | 254 ms | 3,468 ms |
| 首刷 250 ms 内最大请求数 | 22 | 5 |

另有一轮与本机编译同时进行，固定组 986 次，自适应组 262 次。固定组没有达到测试预设的 1,000 次以上基线，这轮对照未通过，未将其计入独立复测。上表记录的是没有并行编译时重新完整测量的结果。

首刷优先当前会话，其他会话分批预热。真实时间戳可用时，回补订阅后、预热完成前写入的新事件。缺少时间的历史不会从头回放。慢桥同时最多运行两个调度任务，失败冷却期间反复切换可见性不重发。

### 活动与恢复

连续两轮 `/v1/responses`，每轮带 1 MiB 工具结果。回环上游收齐正文后延迟 500 ms 发首段，再等 2 秒发完成事件。计时终点为驱动收到代理状态或流式数据，未包含桌面绘制。两轮间隔 300 ms。

| 调度 | 忙碌可见，毫秒 | 首段正文，毫秒 | 结束后空闲可见，毫秒 |
| --- | ---: | ---: | ---: |
| 固定轮询 | 580 / 2,080 | 657 / 545 | 329 / 1,939 |
| 自适应，修复状态复用前 | 158 / 2,078 | 762 / 571 | 2,199 / 1,908 |
| 自适应，按轮次刷新 | 155 / 152 | 643 / 540 | 70 / 2 |
| 自适应，基于最新主线复测 | 157 / 151 | 692 / 570 | 19 / 60 |

此前 1.2 秒的状态轮询会重复使用 2 秒内的旧结果。轮次变更后现在只淘汰已完成的旧状态，同参在途请求仍合并。隐藏 5.5 秒期间没有代理状态请求。连续切回 5 次后 900 ms 内只补一次，约 155 ms 取得结果。两轮数据只能说明本地样本表现，无法预测模型服务端首响。

### 文件读取

- 通过历史路由读取 12,000 条记录，共 10,632,000 字节，随后逐次追加 40 行。首次解析 92.3 → 95.8 ms，单次追加中位 76.4 ms → 58 µs，p95 90.0 ms → 81 µs。保留未结束行、事件序号和上轮上下文。
- 状态栏对 1,048,122 / 8,908,122 字节样本各取 20 次空闲读。中位从 2.26 / 15.91 ms 降至 14.46 / 14.08 µs。追加写入时各取 10 次，读取中位 809 / 819 µs 和 823 / 832 µs。首次读取和活跃写入仍需解析实际窗口。
- 文件身份、变更时间和有限字节抽样用于发现常见替换、截断、回长和原地修改。抽样无法证明未覆盖的中段完全没改。历史与用量各有独立容量，同一路径正在解析时遭淘汰仍能找到原来的锁。状态栏事件的 30 秒有效期不会因命中而顺延。

### 20 个长会话的预热与缓存

把每个会话放大到 12,000 条合成消息，共 240,000 条。让订阅者对每个会话请求最后一条，继续观察前台会话。预热 1 秒后计时 20 秒，约每 50 ms 采一次 Rust 测试宿主的 RSS，不含 Node 进程。每种实现都实际完成了 20 次末条读取。短测试里的增量请求次数较少，延迟用于定位整份重读。

| 同样的 20 个会话 | 最后 3 秒 RSS 中位，KiB | 最大 RSS，KiB | `readEventsSince` p95，毫秒 |
| --- | ---: | ---: | ---: |
| 只按 64 个路径保留历史 | 609,904 | 609,968 | 0.83 |
| 额外限制旧快照的估算字节数 | 123,424 | 125,184 | 175.45 |
| 分批释放尾读之前的历史，按读取完成顺序保留 | 53,440 | 53,440 | 2.58 |
| 同一方案，基于最新主线复测 | 39,920 | 49,696 | 3.08 |

只限制总量时，预热后面的会话会把当前会话挤掉，导致下一次增量查询重新解析历史。现在首次订阅仍从头流式计算绝对事件序号和轮次，但只需保留最近的事件。无变化时从原游标续读，较早的页、筛选和完整会话可按需向前重建。单次写入 700 条后继续追加、未换行的尾行、跨轮次、旧快照并发读取和回看早期事件都有回归断言。

历史缓存的 64 MiB 是估算预算，按 JSON 对象、数组和文本计量。单份大于预算时仍保留最近完成的一份，使用中的快照直到读者释放才会回收。这项预算不限定进程总 RSS，也不改变可查询的历史范围。对上面 12,000 条历史逐次追加 40 行的复测结果为首读 167.5 ms、追加中位 64 µs、p95 85 µs。

### 展开与折叠侧栏

在隔离 macOS 桌面窗口对照原生行高、按钮、悬停和焦点。按同一宽度构造 340 行侧栏和 340 篇含工具输出的正文，合成正文约 13.6 MB。正文宽 704 px，可视区域 760 × 644 px。通过桌面调试协议向实际渲染器发送滚轮事件，折叠用原生按钮。每组均收到 106 次滚轮和滚动事件。

| 场景 | 帧间隔 p95 / 最大，毫秒 | 超过 50 ms 的帧 / LoAF | 最大图层数 | Paint / RasterTask / Layerize 累计，毫秒 |
| --- | ---: | ---: | ---: | ---: |
| 展开，滚动侧栏 | 18.5 / 18.8 | 0 / 0 | 40 | 81 / 3 / 88 |
| 展开，滚动正文 | 18.7 / 31.3 | 0 / 0 | 39 | 2 / 1 / 1 |
| 折叠，滚动正文 | 16.8 / 18.7 | 0 / 0 | 22 | 2 / 1 / 0 |

当前会话在末行时，100 次定位累计约 55.7 → 1.6 ms。无关行 90 次标识变化触发的状态检查从 90 降为 0，同帧选择态变更 50 次合为一次。已检查 Enter、Esc、关闭后焦点恢复和随后主动点击。未测 Windows 原机 GPU、鼠标及主题组合。

可在注入前分别设置 `window.__CODEX_PLUS_ADAPTIVE_POLLING__ = false` 或 `window.__CODEX_PLUS_SIDEBAR_SCROLL_OPTIMIZATION__ = false`，重新加载后做对照。复测命令如下。

```sh
cargo test --locked -p codex-plus-core --lib history_append_latency -- --ignored --nocapture
cargo test --locked -p codex-plus-data --lib repeated_live_usage_tail_resource_benchmark -- --ignored --nocapture
CODEX_PLUS_IDLE_TEST_SESSIONS=20 cargo test --locked -p codex-plus-launcher --lib idle_bridge::idle_bridge_request_budget -- --ignored --exact --nocapture
CODEX_PLUS_IDLE_TEST_MESSAGES=12000 CODEX_PLUS_IDLE_TEST_SECONDS=20 CODEX_PLUS_IDLE_TEST_SESSIONS=20 cargo test --locked -p codex-plus-launcher --lib idle_bridge::idle_bridge_request_budget -- --ignored --exact --nocapture
CODEX_PLUS_IDLE_TEST_ACTIVE=1 CODEX_PLUS_IDLE_TEST_SECONDS=8 CODEX_PLUS_IDLE_TEST_SESSIONS=20 cargo test --locked -p codex-plus-launcher --lib idle_bridge::idle_bridge_request_budget -- --ignored --exact --nocapture
```

加 `CODEX_PLUS_IDLE_TEST_LEGACY=1` 可复测固定轮询。测试不会调用外部模型。

## [#3362](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3362) Windows 管理器退出

### 如何定位

只读比对两份已发布的 Windows x64 压缩包。核对下载摘要和可执行文件版本，记录发布包的 PE 标记，再按故障偏移反汇编附近的路径。原反馈提供版本和偏移，未提供模块标记。未运行下载的程序。下表的 SHA-256 是压缩包摘要，偏移是相对模块加载基址的地址。

| 发布包 | 模块标记 | 偏移 | SHA-256 |
| --- | --- | --- | --- |
| [2.9.5](https://github.com/BigPizzaV3/CodexPlusPlus/releases/tag/v2.9.5) | `6B12C8C7` | `0435A3F1` | `bb41904a94755e883991b761cb5aa49b613ee52cc15a9b9f13728c9634442ae9` |
| [2.9.7](https://github.com/BigPizzaV3/CodexPlusPlus/releases/tag/v2.9.7) | `6B1477F2` | `04498461` | `f8b99093c4f9a7ba2a2c7465972683f7917fff222e85bea2d4f675bbe604d3b2` |

把报告的偏移应用到对应的官方发布包，两个地址都落在管理器的默认分配失败处理路径。定位依据包括分配失败提示字符串、处理函数调用和随后 `mov ecx, 7`、`int 29h` 的终止序列，参见 [Rust 标准库的分配错误处理](https://doc.rust-lang.org/stable/src/std/alloc.rs.html)与 [Windows 快速失败机制](https://learn.microsoft.com/en-us/cpp/intrinsics/fastfail)。只有进程、模块、版本、标记、异常码和偏移全部匹配，报告才标为 `rust_allocation_failure_x64`。仅凭 `0xC0000409` 无法判断原因。现有证据也无法指明失败的那一次分配或解释另一个 `codex.exe` 的退出。

### 降低开销及复核方法

- 接收缓冲按已到达的字节申请，分块正文原地解码。重试优先借用原文，工具结果替换或请求中间件改写后保留必要快照。在等待长请求返回时，响应上下文释放已不再需要的历史内容，保留最后一条用户文本、工具命名空间、条目数和压缩标记。出站请求仍从完整原文生成。
- 用两个并发请求经过本机常驻 helper，分别为 JSON 525,411 字节和流式 1,046,520 字节。普通验收延迟 200 ms 返回响应头，压力验收正文放大 8 倍至合计 12,575,448 字节，等待 1 秒。每约 12 ms 采一次宿主 RSS，统计等待区间第 200–900 ms 的中位数。进程也包含模拟客户端和上游，RSS 和 Windows 系统提交额度是不同指标。

| Release 同一压力场景，KiB | 基线 | 首轮缓冲复用 | 再释放响应侧历史正文 |
| --- | ---: | ---: | ---: |
| 等待期间中位，测量 1 / 2 | 179,360 / 181,824 | 146,256 / 132,272 | 90,912 / 96,240 |
| 全程最大，测量 1 / 2 | 181,136 / 183,552 | 148,000 / 141,408 | 128,928 / 131,040 |

最终构建完成后，单独连续启动五个测试进程，正文大小相同。下表按执行顺序列出全部结果。

| 最终构建，KiB | 1 | 2 | 3 | 4 | 5 | 五次的中位数 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 等待期间中位 | 135,776 | 132,240 | 133,200 | 133,232 | 133,168 | 133,200 |
| 全程最大 | 137,376 | 133,856 | 134,896 | 134,896 | 134,832 | 134,896 |

最终构建的五次峰值均低于最初基线。等待期间的 RSS 高于前一轮的两次测量，接近首轮缓冲复用的低值，未稳定重现约 91,000–96,000 KiB 的结果。这里以最后五次作为复测依据，不把前一轮的较低读数视为可保证的收益。

- Windows 对至少 512 KiB 的 Responses 正文读取[系统提交额度](https://learn.microsoft.com/en-us/windows/win32/api/psapi/ns-psapi-performance_information)和[本进程专用字节](https://learn.microsoft.com/en-us/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex)。提交余量连续两次低于两份正文、间隔约 80 ms 时，本次尚未转发就返回 503，错误码 `local_memory_pressure`。小请求不采样，读取失败时不拦截，空闲时没有额外轮询。回环双跳测试中，托管网关返回该错误只收到一次请求。普通上游的 503 按测试配置重试一次。保护无法保证后续所有分配都会成功。
- 若仍发生退出，在设置的诊断报告菜单选择「生成含近 7 天崩溃摘要的报告」。有记录时可看到最近管理器错误之前 30 秒内同一 PID 的可用提交余量和进程专用字节样本。按需检查 `windowsCrashes.events`，仅分享脱敏后的进程版本、模块、异常码、偏移、模块标记（`moduleTimestamp`）和相关数值。客户端版本显示为 `0.0.0.0` 时，模块标记有助于进一步核对构建。避免公开提交进程转储、密钥、会话及完整报告。

```sh
cargo test --locked -p codex-plus-core --lib launcher::proxy_memory::
cargo test --locked -p codex-plus-manager --lib windows_crash_summary::
cargo test --locked --release -p codex-plus-core --test resident_helper --test gateway_e2e
CODEX_PLUS_TEST_RESIDENT_PRESSURE=1 cargo test --locked --release -p codex-plus-core --test resident_helper -- --nocapture
```

## [#3306](https://github.com/BigPizzaV3/CodexPlusPlus/issues/3306) 持久 Token 快照

[存储、接入、固定样本计量和复现命令](../usage-token-snapshot.md)包含旧内存读取器、持久索引、重开、增长和归档对照。重点看已提交版本、实际读取字节数和累计计数。首次建库包含持久写入，不能将旧读取器与完整索引的差距全部归为这次优化。

单独的路由验收让四个隔离进程依次走授权、建库、重开、追加及归档。关闭记录后保留索引，新旧读取器对同一截止时间和父子会话核对指纹。另复现了保留同一文件身份、清空再写到超过旧偏移时沿用旧计量的情形。用新建库的来源将输入计数从 100 改写为 900，再附一行无关事件，重开后应只保留一笔 900。

## 回归范围

- Rust 工作区和文档测试共通过 7,254 项，失败 0 项。该数字包含在隔离目录中单独串行执行的两项 macOS DMG 安装与回滚测试。常规测试有 59 项标为忽略，其中单独执行的压力和耗时测量在上文列出，未重复计入通过数。
- Release 模式下，网关端到端和常驻服务生命周期测试均通过。macOS arm64 管理器构建成功，独立可执行文件通过 `codesign --verify`。本轮没有替换或重启固定测试实例，未验证应用包的分发签名与公证。
- 管理器前端通过 3,143 项，跳过 2 项。TypeScript 检查和 Vite 生产构建均通过。另有 33 项脚本测试通过，注入产物与分片一致。
- `node tools/i18n-verify.mjs` 仍报告原有英文词典差异。逐项比对改动前后，缺失的 538 条普通文案和 70 条模板相同。无引用的普通文案从 1,173 条减到 1,166 条，无引用模板维持 226 条。繁体中文没有缺项。
