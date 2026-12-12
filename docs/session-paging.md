# 会话分页

管理器的 `list_local_sessions` 在后台线程读取本地会话，接口继续返回
`offset`、`limit`、`hasMore` 和 `totalCount`。

`LocalSessionPager` 的 `IndexEntry` 缓存会话 ID、更新时间、项目目录、归档状态
及原始 `source`、`originator`，不缓存规则解析结果或 rollout 内容。跨库同 ID
保留较新的记录，时间相同时保留数据库输入顺序。子会话过滤与
`SQLiteStorageAdapter` 共用查询，不保存常驻数据库连接。

`list_filtered_page_with_rules` 使用本次请求的规则，在跨库去重并应用
`cwd`、`archived`、`query` 后的基础集合 B 上统计分面 `sourceGroups`。
分面不受当前页或 `sourceGroupKey` 影响。再按 `sourceGroupKey` 筛选 B 得到 M，
以 M 计算 `totalCount`、`projects`、`hasMore` 和本页 `sessions`。
无搜索词时只读当前页详情；有搜索词时先读 `cwd`、`archived` 范围内的详情，
按现有侧栏标题和搜索逻辑匹配，再统计和分页。

缓存检查数据库及 WAL/SHM 的文件信息和头部，最多复用 30 秒。每个数据库
使用短读事务；多个数据库之间没有共同快照，因此外部写入期间翻页结果可能变化。
单库读取失败时返回错误和健康库的结果，不把旧缓存当成成功结果。

`list_source_group_sessions` 复用同一 pager，以 `offset=0, limit=usize::MAX`
读取当前筛选下的整组。管理器传入 `expectedSourceRulesRevision`，后端拒绝版本不一致的
请求。数据库或详情读取出现部分错误时，命令标为失败，前端不把部分结果加入选择；
无错误的空组仍是成功。

回归检查覆盖深分页、跨库去重、分面计数、WAL 提交、数据库替换、缓存期限、
部分失败、文件句柄释放、整组读取及规则保存：

```sh
cargo test -p codex-plus-data storage::session_paging -- --test-threads=1
cargo test -p codex-plus-manager --lib list_local_sessions
cargo test -p codex-plus-manager --lib list_source_group_sessions
cargo test -p codex-plus-manager --lib save_session_source_rules
```
