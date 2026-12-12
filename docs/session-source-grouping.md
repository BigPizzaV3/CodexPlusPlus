# Codex 会话来源分组

## PR 1：只读分组与手动管理

- 管理器按 Codex 原生 Source / Originator 自动分组，并可按组查看、筛选和跨页选择。规则只对原值做精确匹配，不改变非空原值的大小写、空白或编码。每条会话只归一组，优先级为 `originator > source > auto > unknown`。不通过第三方客户端名称、日志、缓存、标题、项目目录或供应商猜测来源，也不扫描 rollout 补来源。
- Rust 将组键序列化为稳定的 JSON 数组：自动组 `["auto", sourceOrNull, originatorOrNull]`，规则组 `["rule", field, exactValue]`，未知组 `["unknown"]`。前端将键视作不透明字符串；改标签不改键，不按显示名合并。分页和整组选择见 [会话分页](session-paging.md)。
- 列表、分组、筛选和规则保存对 Codex 元数据零写入，不回填 `source` / `originator`，不改 rollout。规则只保存到 Codex++ 设置，`sessionSourceRules` 默认 `[]`；`save_session_source_rules` 通过 `SettingsStore.update` 局部更新规则，不走全量保存的供应商和启动设置流程。
- 整组读取只选择当前筛选结果。用户确认后，仍将具体会话交给现有单条或批量删除流程，保留已有保护、备份、撤销和远端确认；组键不是删除指令，也不改变同 ID 本地副本的处理语义。单条 `undo_token` 或批量 `undoToken` 非空时，即使结果为失败或部分成功，也保留撤销入口和原有失败信息。

## 动态设置登记

`sessionSourceRules` 是动态规则数组，不能用 `enhancement-settings.json` 现有 `items[].control` 的布尔或单选控件表达。清单新增可选 `dataSettings`，以 `surface: "manager"` 和 `editor: "sessionSourceRules"` 登记管理器专用的规则抽屉及其文案。`items`、`builtins` 和 Codex 注入页的控件契约不变；不加虚设的总开关，也不引入通用表单引擎。

## PR 2：未来工作，尚未验证

PR 1 不包含任何自动清理、清理定时器、保留配置或后台删除，也不预留开关或运行态。PR 2 在 PR 1 合入后再设计：仅限本地 Codex，每组独立启用且默认关闭；可按时间或数量筛选清理候选，两者同时配置时取 AND；默认不含归档，未知来源默认不自动清理。候选集合不取自当前搜索或当前页；不绕过保护、备份和撤销。

| 待验证阻塞 | PR 2 验收条件 |
|---|---|
| P2-B1 活跃与并发 | 覆盖 Desktop、CLI、exec、App Server、长工具调用、暂停和跨客户端续接；删除前复查，无法确认则跳过或延期。 |
| P2-B2 持久撤销与中断 | 复用 token / `BackupStore`，逐次持久记录实际改动的恢复信息；验证备份发布、数据库删除和状态记录之间的崩溃恢复。 |
| P2-B3 备份与空间 | 按实际字节数和可用空间判断；失败时早停或跳过，不绕过备份，不承诺立即净释放空间。 |
| P2-B4 撤销可用性与部分恢复 | 检查实际 manifest / blob，覆盖合并 token 缺项、恢复冲突和跨库部分恢复；不承诺全局原子。 |
| P2-B5 规则和来源变化 | 执行前重读原值、策略和归档状态；跨库同 ID 来源冲突不能用列表胜出记录授权删除；规则覆盖变化须重新确认或停用。 |
| P2-B6 撤销后再删除 | 为已恢复会话保留跨重启的最小排除或暂停状态，避免下一轮立即再次删除。 |
| P2-B7 生命周期与手动操作竞争 | 验证手动删除、恢复、定时轮次、退出及重入的互斥；候选已不存在时应跳过，不进入侧栏或索引清理路径。 |

## PR 1 验证命令

以下为评审第 5.2 节的待执行命令，本次文档任务未执行，不代表测试通过。从仓库根目录运行：

```sh
cargo test -p codex-plus-core --test all session_sources::
cargo test -p codex-plus-core --test all settings_catalog
cargo test -p codex-plus-data storage::session_paging -- --test-threads=1
cargo test -p codex-plus-manager --lib list_local_sessions
cargo test -p codex-plus-manager --lib list_source_group_sessions
cargo test -p codex-plus-manager --lib save_session_source_rules
cargo test -p codex-plus-data -- --test-threads=1
cargo fmt --all -- --check
```

在 `apps/codex-plus-manager` 运行：

```sh
npm test
npm run check
npm run vite:build
```

集成后按 `CONTRIBUTING` 和 `.github/workflows/pr-build.yml` 跑适用的 workspace / Clippy 检查；过滤命令跑出 `0 tests` 不算通过。最终在隔离 Codex home 和独立应用状态下验收原值和 rollout 不被写入、分面与选择数量、手动删除和恢复，并核对窄窗口、长 Source、深浅主题和异常反馈。不使用真实会话验证删除。
