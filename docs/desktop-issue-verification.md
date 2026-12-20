# 桌面端回归复测

以下步骤用于区分「本地测试通过」和「报告环境已经恢复」。请记录实际系统、客户端版本及本地时间；提交反馈前检查是否包含账号、密钥、请求正文或本机路径。不要公开上传进程转储。

## 注入、重载与 Windows 包启动（#3191、#3559）

macOS 已安装 ChatGPT.app 时，可在仓库根目录运行：

```sh
cargo test --release -p codex-plus-launcher --lib isolated_injection:: -- --ignored --nocapture
```

此用例会新开一个隔离的未登录窗口，调试端口由该实例随机分配，不连接已打开的个人窗口。依次验证主窗口识别、首次注入、刷新后注入、模拟桥接丢失和原窗口恢复。每一步都会检查页面端拓展对象、脚本启动器和本地服务请求往返，而不是仅看端口能否连接。测试结束后退出这个隔离进程。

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
