# Token 快照存储基线

独立 SQLite 保存 Token 断点、累计基线和观察记录事务。默认仍使用内存读取器；开启本机用量历史后，`/usage/history` 请求可通过 `tokenSnapshot: true` 明确试用新读取器。数据库为设置目录下的 `usage-history/<home-id>/usage-token-snapshot.sqlite`，不接管既有供应商缓存或日归档。只读探测已有数据库，拒绝未知 `user_version` 或带有现有表结构的零版本库，不以读写方式打开这些库。失败时回退原读取路径。

从同一来源的已提交断点继续读，只写该位置之后的新观察。物理位置独立于事件 ID，没有 `ordinal` 的旧日志也不会因为 ID 相同而丢记录。底层读取检测到文件替换或重置后，存储在同一事务中替换该来源的观察和断点；仍被其他来源使用的会话行不受影响。

## 正式列结构与接入范围

原事件 ID 与归并使用的 ID 都以 BLOB 存储。v2 在事务内迁移 v1，增加本地日期、模型、供应商、来源、角色、各项 Token 增量、缓存已知状态、计量边界及原始序号列。保留可选原生回执及解析上下文载荷；同一版本允许增加不改变既有语义的可选字段。字段重命名保留已有序列化键，改变含义或结构时走显式版本迁移。

v3 将通过会话、轮次和计量核验的原生终态回执保存为独立原始观察，沿用物理位置和源事务。旧累计记录保持原有身份，回执只在唯一配对后补全未知缓存分项；竞争证据出现时重新归并并撤回该补全。回执不改变累计基线，也不作为新增消费。日期查询会读取配对窗口可能跨越的相邻日期回执作为证明，不把相邻日期的消费计入查询结果。旧版观察仍可读取；旧断点之前未采集的回执需要后续重读原始来源才能补齐。

本步骤从已提交物理位置继续采集，按来源事务发布原始观察；每轮使用原归并器得到相同格式的日汇总和会话范围。原始观察不是已去重的消费，不能直接按表求和。日期索引用于选择归并范围，仍保留原归并器的资源预算；超出时明确返回部分覆盖。持久归并事件、跨保留期日汇总、范围查询加速及 Skill/MCP 或普通工具记录是后续独立步骤。回退时保留数据库与原始会话，不改已有账务。

### 查阅旧归档

显式指定 `tokenSnapshot: true` 和旧日期起点（`from` 或毫秒时间戳 `startAt` / `endAt`），可查询超过默认一年展示期的 Token 记录。先从 SQLite 取与范围相交的日期，再由原归并器去重、计算增量；`endAt` 本身不计入。日期之外的记录不计入结果，同一天的原始观察仍参与计算。未指定旧范围的查询、默认读取器和工具明细的保留期不变。

如果旧归档已完成索引，原文件离线但 Codex 会话库仍登记为同一份归档，则可从已提交的观察恢复 Token 账目。有可读副本时以现存源为准；已经从会话库删除的会话不从旧缓存恢复。SQLite 不可用时保留原来的回退，并把旧范围标为不完整。此步骤不引入清理策略、不删除观察，也不把存储的原始供应商标签当作长期请求证明。

## 复现

在仓库根目录执行。生成器默认在系统临时目录下创建独立目录，并输出绝对路径；也可传入未创建的目录、会话数和每会话事件数。数据不依赖真实会话或上游模型。

```powershell
$env:CODEX_USAGE_TOKEN_FIXTURE = node scripts/generate-token-snapshot-fixture.mjs
cargo test -p codex-plus-data --lib synthetic_token_snapshot_baseline -- --ignored --nocapture
cargo test -p codex-plus-data --lib token_checkpoint::tests::
$fixture = Join-Path ([System.IO.Path]::GetTempPath()) ("codex-token-snapshot-" + [guid]::NewGuid())
$env:CODEX_USAGE_TOKEN_FIXTURE = node scripts/generate-token-snapshot-fixture.mjs $fixture 2000 50
$env:CODEX_USAGE_TOKEN_FIXTURE_EVENTS = "50"
cargo test -p codex-plus-data --lib synthetic_token_snapshot_baseline -- --ignored --nocapture
```

默认每个合成会话有一条用量记录：输入 10（缓存 4）、输出 2、总量 12。30,000 个会话重开后应读回输入 300,000、缓存 120,000、输出 60,000、总量 360,000；多事件数据集的预期总量为 1,200,000。基线报告逐文件扫描写入、重开读回的耗时，以及 SQLite 主文件和关闭前 WAL 体积。它不含完整的供应商归类或索引汇总，不能单凭这组数决定生产容量或查询延迟。
