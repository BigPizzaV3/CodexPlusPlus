# Codex 会话来源分组

## PR 1：只读分组与手动管理

- 管理器按 Codex 原生 Source / Originator 自动分组，并可按组查看、筛选和跨页选择。规则只对原值做精确匹配，不改变非空原值的大小写、空白或编码。每条会话只归一组，优先级为 `originator > source > auto > unknown`。不通过第三方客户端名称、日志、缓存、标题、项目目录或供应商猜测来源，也不扫描 rollout 补来源。
- Rust 将组键序列化为稳定的 JSON 数组：自动组 `["auto", sourceOrNull, originatorOrNull]`，规则组 `["rule", field, exactValue]`，未知组 `["unknown"]`。前端将键视作不透明字符串；改标签不改键，不按显示名合并。分页和整组选择见 [会话分页](session-paging.md)。
- 列表、分组、筛选和规则保存对 Codex 元数据零写入，不回填 `source` / `originator`，不改 rollout。规则只保存到 Codex++ 设置，`sessionSourceRules` 默认 `[]`；`save_session_source_rules` 通过 `SettingsStore.update` 局部更新规则，不走全量保存的供应商和启动设置流程。
- 整组读取只选择当前筛选结果。用户确认后，仍将具体会话交给现有单条或批量删除流程，保留已有保护、备份、撤销和远端确认；组键不是删除指令，也不改变同 ID 本地副本的处理语义。单条 `undo_token` 或批量 `undoToken` 非空时，即使结果为失败或部分成功，也保留撤销入口和原有失败信息。

## 动态设置登记

`sessionSourceRules` 和 `sessionRetentionPolicies` 是动态数组，分别在 `enhancement-settings.json` 的 `dataSettings` 登记管理器专用抽屉及双语文案。`groups`、`items`、`builtins` 和 Codex 注入页的控件契约不变；没有自动清理总开关。

## PR 2：本地会话自动清理

- 管理器的「会话自动清理」与「会话来源分组规则」并列。仅支持本地 Codex，按来源组独立启用，默认关闭、不含归档。未知来源不可配置。至少设置一项条件才能启用：早于指定天数（1–36500）或不在最近 N 个内（1–1000000）。两项同时设置取 AND；保留数量不是硬性上限。候选从本地数据库计算，不受当前搜索、筛选或分页限制。
- 保存策略仅更新 Codex++ 设置，相同版本内由后端登记对当前规则匹配条件的批准。只改规则标签不影响批准；匹配条件变更会停用受影响的策略并移除孤立规则组策略，管理器会提示重新确认。版本冲突时不覆盖已保存设置，保留草稿。
- 后台轮次默认在管理器启动约 2 分钟后开始尝试，随后约每小时尝试一次；无启用策略时不扫描。只在能够验证原生 `thread-writer-locks/.coordination.lock` 协议和候选会话锁、Codex 全局空闲及会话变更互斥时清理。不创建缺失的原生协议锁；探测失败、写入冲突或数据不明时延期或跳过。删除前复查设置版本、来源、归档状态及目标完整性。
- 跨主机和跨库均默认拒绝不明确的目标：远端或未核实主机记录、非本地或不安全路径不处理；同一会话 ID 的跨库副本来源、归档状态或完整性有冲突时跳过，不以列表显示的一份为准。恢复只接受记录关联的可核实 Codex home、数据库及备份，不接受前端提供路径或 token。
- 清理前核实空间与批次预算，并创建可审计的备份和持久操作记录。备份失败不继续对应删除；净磁盘空间不会立即等量释放。重启时核对中断记录，跨库清理或恢复不承诺全局原子，部分结果与状态读取失败会单独显示。撤销只根据实际备份、冲突与目标检查，不根据备份年龄猜测。已恢复会话跨重启保护 7 天；未确认完成的恢复继续受保护。手动删除与原有撤销入口不变。

自动清理只写入会话界面当前目录下的 `state_5.sqlite`、`sqlite/state_5.sqlite` 和 `sqlite/codex-dev.db`。其他候选库仅用于核对引用，同一会话存在未知副本时跳过。单个会话的备份超过整轮 256 MiB 上限时跳过该会话，其余会话继续处理。

导入配置时保留本机清理策略，导入的分组规则按预览时的版本写入。启动清理须明确确认当前版本。每个 Codex 目录独立保存清理记录和撤销保护，回收备份时检查所有目录的未完成记录。

### PR 2 验证命令

从仓库根目录运行（Windows 使用 VS 2026 x64 开发环境）：

```sh
cargo test -p codex-plus-core --test all settings_catalog
cargo test -p codex-plus-core --test all session_retention
cargo test -p codex-plus-data session_retention
cargo test -p codex-plus-manager --lib session_retention
git diff --check
```

在 `apps/codex-plus-manager` 运行：

```sh
node --test --test-isolation=none src/session-management.test.ts src/enhancement-settings.test.ts src/i18n-appended.test.ts src/session-delete-runtime.test.ts
npm run check
npm run vite:build
```

## PR 1 验证命令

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
