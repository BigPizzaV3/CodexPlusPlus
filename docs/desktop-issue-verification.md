# 桌面端回归复测

以下步骤用于区分「本地测试通过」和「报告环境已经恢复」。请记录实际系统、客户端版本及本地时间；提交反馈前检查是否包含账号、密钥、请求正文或本机路径。不要公开上传进程转储。

## 注入、重载与 Windows 包启动（#3191、#3559）

macOS 上安装 ChatGPT.app 后，可以在仓库根目录运行下面的隔离测试。

```sh
cargo test --release -p codex-plus-launcher --lib isolated_injection:: -- --ignored --nocapture
```

此用例会新开一个隔离的未登录窗口，调试端口由该实例随机分配，不连接已打开的个人窗口。依次验证主窗口识别、首次注入、刷新后注入、模拟桥接丢失和原窗口恢复。刷新前先给旧文档加标记，再发送 `Page.reload`。只有同一窗口的新文档加载完毕、旧标记消失，页面的拓展对象和脚本启动器已就绪，而且本地服务请求已往返，才会记录刷新耗时。测试结束后退出这个隔离进程。

在 Windows 上验证商店版启动前，可先在当前分支跑以下离线夹具；不需要安装包或账号：

```powershell
cargo test --release -p codex-plus-core --lib -- packaged_launch::tests:: launcher::tests::packaged_cdp cdp::endpoint_tests::
```

Windows 实机仍要分别验证冷启动、窗口已经打开时的接管和管理器中的「重启」。若仍失败，在「日志与诊断」核对 `launcher.packaged_context_main_launch` 的 `activation_elapsed_ms`、`port_ready_in_host`、`listener_confirmed_before_wait`、`cdp_wait_ms` 和 `ready`。只有宿主或监听者已经确认端口时，才适合在启动管理器的进程环境中临时设置 `CODEX_PLUS_PACKAGED_CDP_WAIT_SECS=90`，允许范围 60–120 秒。不需要修改系统环境变量。

如果主窗口已存在但注入失败，记录 `launcher.ensure_injection_retry_failed` 中出错的命令名与时间。不要把收到 `PORT_READY` 当成页面已加载，也不要用强制结束所有同名进程的方式排查。

## Windows 两个进程同时退出（#3362）

```powershell
cargo test --release -p codex-plus-core --test resident_helper -- --nocapture
```

在真实常驻 helper 上并发发送两笔本地合成请求，模拟上游等待 200 ms，再分别返回 JSON 和 SSE。期间必须能通过状态接口同时看到两笔在途请求，随后服务继续可用。测试不访问实际供应商。

若桌面端仍闪退，在下一次启动后进入「设置 → 日志与诊断」，主动生成含近 7 天崩溃摘要的报告。优先核对同一版本、模块、异常码、偏移和故障前 30 秒的统计。`0xc0000409` 本身并不能证明哪一行代码发生了故障；需要匹配版本的符号化调用栈。日志中缺少在途请求数据也不能证明当时没有流量。

## 空闲轮询和展开侧栏（#3858、#3736）

在管理器前端目录运行 `node --test src/read-scheduler.test.ts`。用固定时钟、同一会话和同一批只读路由运行十分钟，分别统计传统轮询和错峰调度的桥接次数。覆盖暂停、恢复、热重载以及桥接请求慢于轮询间隔的情况。只在隔离调试窗口中，可以在重新注入前设置 `window.__CODEX_PLUS_ADAPTIVE_POLLING__ = false` 作为对照。该开关不写入用户配置，不影响写操作和模型转发。

在仓库根目录可用 Node 24 和真实墙钟复测。以下命令各预热 30 秒、采样 600 秒，生成临时家目录、SQLite 会话和含 1,000 条消息的合成日志。测试运行实际的只读调度器、两个状态拓展、会话监听、后端心跳和 Rust 桥接处理器。Node 通过标准输入输出连接测试宿主，跳过 CDP 和界面绘制，不向供应商发请求。

```sh
CODEX_PLUS_IDLE_TEST_LEGACY=1 cargo test --locked -p codex-plus-launcher --lib idle_bridge::idle_bridge_request_budget -- --ignored --exact --nocapture
cargo test --locked -p codex-plus-launcher --lib idle_bridge::idle_bridge_request_budget -- --ignored --exact --nocapture
```

`CODEX_PLUS_IDLE_TEST_SECONDS=10` 可短测路由连通性。仅足十分钟的采样才断言五条路由、六种操作都在计量窗口内实际执行，以及自适应模式不超过 300 次。输出中的 PID 对应 Rust 测试进程，包含同进程 helper，不能把该进程的总 CPU 时间解释成某个线程的耗时。

侧栏渲染有独立对照开关。在隔离窗口注入前设置 `window.__CODEX_PLUS_SIDEBAR_SCROLL_OPTIMIZATION__ = false` 会恢复侧栏滚动的原始事件处理、扫描节拍和透明图标绘制，轮询策略不变。删除该属性或设为 `true` 后重新注入即可恢复优化。键盘聚焦可见、保留拓展挂载的原始按钮等交互修复在两组中都生效。

用同一客户端、相同窗口大小和相同会话数量独立测量滚动。保留主题、缩放和 GPU 设置，记录滚轮事件数、帧间隔 P95、最大值和超过 50 毫秒的次数。合成列表不能代表真实大型会话，桥接次数也不能当成 CPU 百分比。

## CDP 回环探测（#3858、#3191）

```sh
cargo test --locked -p codex-plus-core --lib -- cdp::endpoint_tests::cdp_reuses_the_client cdp::endpoint_tests::cdp_probes_do_not_follow
cargo test --locked -p codex-plus-core --test all cdp_bridge::list_targets_can_query_ipv6_loopback_cdp_endpoint -- --exact
```

两种探测只请求回环地址上的 HTTP 服务。测试连续更换目标和浏览器身份，确认每次读取的是最新一代数据。另一服务返回重定向时，应拒绝跟随。IPv6 用例只在完整收到 `GET /json` 后应答，校验请求次数和完整调试地址。

在 macOS 上比较相同长度的进程采样，按 `cdp::list_targets`、`cdp::browser_identity` 和 `start_bridge_watchdog` 调用栈检查 `load_native_certs`。其他路径的 HTTPS 请求可能需要读取系统证书。进程总 CPU 时间还包括服务转发、历史解析和其他任务，不能据此推算单一路由的耗时。
