# 在 Codex 中使用外部子 Agent

Codex++ 最左侧的「Agent 协作」入口提供「子 Agent 设置」。日常任务在 Codex 对话里发起，管理器负责默认 Agent、CLI 路径、模型与接入配置。

## 日常用法

1. 打开「子 Agent 设置」，启用协作及需要使用的 Agent，选择默认 Agent，保存配置。
2. 点击「一键接入并刷新」。配置只管理 `codex_plus_collaboration` 条目，并同步到 Codex++ 的托管 MCP 配置，后续切换供应商仍会保留。
3. 检查独立的运行刷新状态。存在 Codex++ 原生连接时会重载本机 MCP 配置、检查子 Agent 工具并刷新 `/mcp` 的列表缓存；刷新后的工具从下一轮消息起可用。缺少连接时，先用 Codex++ 启动或接管 Codex，再点「刷新 Codex 工具」，也可在 Codex 手动重新加载 MCP。
4. 直接向 Codex 说明任务，例如：

   - 「让 DeepSeek 实现这个功能，你负责检查结果。」
   - 「让 Claude Code 审核刚才的改动。」
   - 「把这项调查交给默认子 Agent，完成后汇总给我。」

明确点名 DeepSeek、Claude Code、另一个 Codex、Google Antigravity（Antigravity/反重力）、WorkBuddy 或 TRAE 时，委派到对应 Agent；未点名时优先使用指定角色的执行器，未配置的角色沿用默认 Agent。目标不可用时不会擅自换成其他 Agent。

Codex 获得异步任务 ID 后可以继续独立工作，再通过等待或查询工具取得终态和答案，在原对话中向用户汇报。仅提交成功不能当作执行成功。

`/mcp` 面板缓存的是全局列表，原生客户端当前会缓存 5 分钟。新聊天的 MCP 就绪不一定会更新这份列表，旧聊天也不一定自动获得新工具。因此「已接入配置」「工具已发现」「列表缓存已刷新」分开显示；刷新入口会重读本机全部 MCP 配置，仅检查本服务，不会发起聊天回合或调用模型。

如果显示「子 Agent 工具已就绪，列表待确认」，委派工具已加载；下方会说明列表检查停在哪一步。尚未打开 `/mcp` 或其查询已被回收时，没有现成列表缓存可刷新，先打开 `/mcp` 再检查即可。刷新只使用拥有本机 MCP 列表查询的缓存对象，不会创建假查询或填入推测状态。

列表查询走 Codex 的后台队列，可能超过管理器的短等待窗口。等待超时会显示「列表仍在后台刷新」，不会当作请求失败，也不会取消或重启正在进行的查询；稍后重新打开 `/mcp` 查看即可，无需重新接入。

## 在管理器和微信发起多模型讨论

先给 Codex 接入本地服务并选择可用模型。在管理器「Agent 协作 → 多模型讨论」中，依次选择提案人、审阅人和裁判使用的模型。三个角色可以分别填写专业方向。讨论只请求文字回答，不创建 CLI 任务，也不需要批准委派。

绑定微信的本人可以发送 `/讨论` 查看可用模型。把下例中的三个模型名换成列表里的标识，再发送整行。

```text
/讨论 模型甲 | 模型乙 | 模型丙 | 先做桌面测试还是先做移动端测试？请说明理由。
```

每轮都会调用一次模型，后面的模型会收到议题和前面各轮的回答。请确认这些模型都可以接收所填内容，三轮可能各自产生费用。微信只接受当前消息中的纯文字，不读取专注会话，不转发附件，每次只能有一个讨论。某一轮失败后停止后续调用。

发送 `/停止讨论` 可中止，已经发出的请求仍可能计费。断开微信连接也会取消讨论。英文命令是 `/discuss` 和 `/stop-discussion`。

## 按角色选择执行器

在「按角色选择执行器」中，可以分别为协调者（`coordinator`）、执行者（`worker`）和审查者（`reviewer`）选择已启用的 CLI。例如，让 DeepSeek Harness 负责实现，Claude Code 负责审查，协调者保持「未设置」。默认三项都未设置，原有委派行为不变。停用已绑定的 CLI 前，管理器会询问是否同时清除相关映射。

- `delegate_task` 省略 `agentId` 并传入 `role` 时，按该角色选执行器。只要配置了任一映射，就必须提供 `role` 或 `agentId`。服务不会根据提示词猜测执行器。`list_agents` 可查看 `roleAgents` 和 `defaultAgentId`。
- 显式 `agentId`、固定委派工具、`send_task` 和调试表单手动指定的 Agent 优先。续聊仍须匹配原 Agent 和工作目录。目标未启用、CLI 不可用或执行失败都会报错，不改派。
- 调试表单可在「执行 Agent」中选「按角色配置」并核对目标。此模式下角色未配置或预览目标已改变时，需重新选择。所有 MCP 委派和按角色提交的调试任务都进入 `awaiting_approval`。批准前请检查任务内容、执行器和目录，CLI 可能修改文件，审查者角色也不保证只读。
- 「常规」中的「自动批准后续任务」默认关闭。每次开启都会重新读取任务列表，列表中已有的任务仍需手动处理。之后来自任意客户端的新任务仍先进入 `awaiting_approval`，由当前页面通过原有批准入口逐条批准。窗口隐藏时暂停自动批准，恢复可见后重新读取任务列表再继续。修改协作设置、检测到协作配置变化或离开「委派任务」页会关闭开关，需手动重新开启。关闭后不再发送新的批准请求，已发送的请求无法撤回。
- 命中映射的任务保留 `roleMapped: true`、`role` 和 `agentId`，可在任务记录、`get_task` 或 `wait_task` 中核对。修改映射只影响新任务。已有待批准任务如需换人，请拒绝后再明确指定目标。
- 角色映射只选择外部 CLI，不改动 Codex 原生子 Agent。仅启用 Gateway 角色模型路由的 Codex CLI 可使用 `modelGroup`，其他执行器沿用各自的模型设置。

## 子 Agent 配置

- 支持 Codex、DeepSeek Harness、Claude Code 和 Google Antigravity；任务实际在对应 CLI 内执行。
- 保存总开关和各 Agent 的启用状态后才能派任务。
- 默认 Agent 仅影响未明确指定目标的委派。默认目标未启用时会报错，显式点名其他已启用目标仍然可用。
- Codex、Claude Code 可选填模型；留空沿用原生 CLI 默认模型。DeepSeek 可填写 `provider/model` 模型路由，例如 `deepseek-account/deepseek-flash`；账户登录使用 `deepseek-account`，API 密钥使用 `deepseek-official`。模型名称需在对应供应商中可用，留空沿用 DSH headless 的默认路由。
- 可执行文件路径留空时自动发现，填写时必须是绝对路径。检测到文件不代表已登录或模型可用。
- DeepSeek 可选择「复用 DSH 已保存的登录与密钥」，默认关闭。开启后由 dsh 自行读取原生认证，Codex++ 只保存此开关，不读取或保存登录与密钥；此开关不会自动选择 DeepSeek 桌面当前使用的模型。
- 每个 Agent 可在「同时执行任务数」中设置并发上限（1–4，默认 1）。同一 Agent 运行中的任务数小于上限、且前面没有更早的排队任务时，新任务直接启动；达到上限后，新任务不会被拒绝，而是进入该 Agent 的队列：MCP 委派先返回 `taskId`，批准后状态转为 `queued`，`progress` 说明前面还有几个任务要先结束；任一运行中的任务结束（完成、失败、取消或中断）后按提交顺序自动启动下一个。并发和排队是叠加关系：上限为 1 时与只排队、逐个执行的行为完全一致。
- 并发上限对同一 Agent 的所有任务统一生效，不区分来自哪个会话或进程：同一个 Codex 会话连续派发多个互不依赖的任务、多个会话或客户端同时派发，都共用这个上限和同一个队列。是否轮到在同一个数据库写事务里判断并认领，多个进程同时判断也不会超过上限。
- 并发执行的每个任务都有独立的 CLI 进程、原生会话和 `taskId`，`wait_task`、`get_task`、`cancel_task` 只作用于传入的那个任务。CLI 直接在各自的工作目录中修改文件，协作服务不做隔离：可能同时运行的任务应使用不同的工作目录（例如各自的 git worktree）。同一工作目录还有其他任务可能同时运行时不会拒绝，只在委派返回的 `cwdWarning` 和任务启动时的 `progress` 中提示一句。
- 每个 Agent 最多排队 8 个任务（不含正在执行的），超出时明确报错，不写入任务。排队等待的时间不计入单个任务的运行上限。取消排队中的任务会立即把它移出队列，后面的任务顺位前移；取消运行中的任务时，该任务在 CLI 停止前仍占用一个并发名额。
- 不同 Agent 之间始终可以并行，各自的并发上限互不影响。
- 新任务创建独立会话；已完成且记录了原生会话 ID 的任务可选择「继续该任务」，续聊固定原 Agent 与工作目录。
- 提示词经 stdin 传入，不通过 shell 拼接。协作服务不会读取、复制或改写各 CLI 的凭据和供应商配置。
- 任务最长运行 10 分钟；取消会停止本次启动的 CLI，Unix 同时停止其进程组。已发生的文件或外部操作不回滚。
- 任务由发起它的管理器或 MCP 进程托管；正常退出该进程会中断其尚未完成的任务，其他客户端进程的任务不受影响。
- 排队任务同样由提交它的进程托管并定期续租。该进程正常退出时，其排队任务立即标记为 `failed`；进程崩溃或失联时，约 1 分钟租约过期后同样标记为 `failed`；电脑睡眠或进程卡顿导致租约过期时，只要提交它的进程仍在（以该进程持有的文件锁判断），任务继续排队，不会被误判失联。排在队首的任务每秒检查一次是否轮到，其余约 5 秒检查一次，本进程的任务结束时立即重新检查。错误信息会说明任务未启动、没有执行任何操作，可以放心重新提交；失联进程的排队任务不会一直挡住后面的任务，也不会卡在 `queued`。不同进程提交到同一 Agent 的任务共用同一个队列和并发上限，按提交顺序启动。
- 中断、失败或通信结果不确定时不会自动重试；请先检查结果。

DSH headless 默认使用环境凭据。若已在 DeepSeek Harness 中登录或保存密钥，可在子 Agent 设置中开启「复用 DSH 已保存的登录与密钥」，并明确选择与认证方式匹配的模型路由。协作服务通过本次任务专用的 `--patch` 文件启用 DSH 原生保存认证能力及可选的模型路由，不修改 DSH 的持久配置。只有显式选择 `deepseek-account` 路由时才启用账户服务，API 密钥路由不初始化账户登录。生成的无凭据 JSON 保存在协作状态目录的 `agent-collaboration-overlays/<taskId>.json`，用于排查本次参数。

复用认证不会导入 desktop profile 的其他设置。自定义账户服务地址需先在 DSH headless profile 中配置正确；思考强度等参数沿用 headless 配置。更改模型路由用于新任务，继续已有原生会话时仍由 DSH 使用该会话的模型。若仍报告认证失败，请检查 DSH 原生登录是否有效以及所选模型使用的供应商路由。Codex 和 Claude Code 同样需要可用的原生登录与模型设置。Google Antigravity 使用自己的 `agy` CLI 登录与模型设置；Codex++ 不读取其凭据。

升级后若 Codex 仍连接旧版 MCP 进程，请在新版管理器中点击「一键接入并刷新」，让后续委派使用新版执行器及配置。

## WorkBuddy Code 和 TRAE CLI

两项默认关闭，适合把问题交给已安装并登录的官方命令行客户端处理。先在「子 Agent」里启用目标，路径留空时自动查找，模型留空沿用该客户端设置。使用当前版本的官方 CLI，桌面程序的快捷方式无法收发任务。

| 目标 | 执行方式 | 续聊标识 |
| --- | --- | --- |
| [WorkBuddy Code](https://www.workbuddy.ai/docs/zh/cli/cli-reference) | `codebuddy` 以 plan 模式接收标准输入，禁用内置工具并限制 MCP 加载。请把要分析的材料直接写进提示词。 | 根任务 `session_id` |
| [TRAE CLI](https://docs.trae.cn/cli_non-interactive-execution?lang=zh) | `traecli exec` 在只读沙箱中执行，允许读取工作区。 | `thread.started` 返回的 `thread_id` |

例如在已接入 MCP 的 Codex 或 Claude Code 里说「请让 TRAE 只读检查这个项目的构建说明」。客户端使用 `delegate_task` 并传入 `agentId: "trae"`、完整提示词和绝对工作目录。指定 WorkBuddy 时使用 `agentId: "workbuddy"`。批准任务前核对所选目录、内容与目标账号，CLI 可能把相关内容发给它配置的服务。收到明确的成功事件、非空答案及有效会话标识并正常退出后才报告成功。继续会话时使用原任务 ID，返回不同会话或结果不完整时不自动重发。

### 从另一个 Agent 指定模型提问（#3779）

接入协作 MCP 的客户端可以调用 `ask_model`。举例，在 Codex 或 Claude Code 中说「请用 TRAE 的某某模型单次回答以下问题，只发送引号里的文字」，把“某某模型”换成目标 CLI 中可用的模型 ID。MCP 只接受以下三个字段，示例的模型 ID 需要替换。

```json
{"agentId":"trae","model":"your-model-id","prompt":"请比较这两种实现的边界条件……"}
```

- 目标仅限 `workbuddy` 或 `trae`，均须先启用。管理器列出本次模型和问题，需逐次手动确认。自动批准及普通任务的批准不会放行。按返回的 `taskId` 用 `wait_task` 或 `get_task` 取答案。切勿因等候超时重复提交。
- 模型随问题一同保存，以 `--model` 交给对应 CLI，不改其他任务的默认值。问答使用新建的空目录，不接受工作区或续聊参数。WorkBuddy 禁用内置工具，限一轮。TRAE 使用只读沙箱及 `--ephemeral`。空目录减少项目上下文，不能限制 CLI 自身的全部读取行为。管理器仍保留任务历史，CLI 配置、插件、授权及数据处理规则仍然适用。
- [WorkBuddy CLI 参数](https://www.workbuddy.ai/docs/zh/cli/cli-reference)和 [TRAE CLI 非交互执行](https://docs.trae.cn/cli_non-interactive-execution?lang=zh)说明了相应入口。仅在账号与组织允许时使用。此方式可在当前对话里询问另一模型，不提供会员账号转发服务，也不会把对方模型加入主 Agent 的原生模型列表。

模型可用性、积分和费用取决于目标 CLI 的登录和模型。此入口不导出客户端凭据，也不把积分转成其它 Agent 的 API Key。

## Google Antigravity

Google Antigravity 的任务使用 `agy --input-format stream-json --output-format stream-json`；提示词通过 stdin 的 `{"event":"user","message":{"content":"…"}}` 输入。CLI 返回的根 `conversation_id` 用于续聊，只有 `result.status=SUCCESS` 且有 `result.response` 才会标记任务完成。

Google Antigravity 需要单独安装官方 `agy` CLI 并完成原生登录；桌面 IDE 的快捷方式和 Gemini CLI 都不能代替它。Windows 默认探测 `%LOCALAPPDATA%\agy\bin\agy.exe`，其他环境检查 `~/.local/bin/agy` 与 PATH。模型字段留空沿用原生设置；需要指定时使用 `agy models` 中的名称。

界面的“已找到 CLI”只说明文件存在。执行器在发送任务前对该文件执行有 5 秒超时的 `--help` 检查，确认支持 `--input-format`、`--output-format`、`stream-json` 与 `--conversation`；不兼容时任务失败，不发送提示词，不改派其他 CLI。协议检查不验证登录或额度。

权限沿用 CLI 原生设置，不强制 `--mode auto`、`--mode plan` 或跳过权限。需要交互授权而无法完成时应检查原生 CLI 返回的错误；不会静默扩大权限。`step_update` 只显示公开的 `agent_response` 文本，其他步骤的文本不会作为进度展示。

取消和超时在 Windows 通过任务专属 Job Object 停止本次 CLI 及其加入组的后代，Unix 沿用独立进程组；不按程序名称结束现有 IDE。CLI 本地退出不代表已确认远端模型计算停止，也不会回滚已发生的工作区操作。

本适配器基于 Windows CLI 1.5.3 的真实 JSONL 记录，并提供不调用模型的可控 CLI 测试。真实账户验收可在有可用原生认证的环境手动运行（会消耗额度）：

```powershell
$env:CODEX_PLUS_ANTIGRAVITY_LIVE_EXE = 'C:\path\to\agy.exe'
cargo test -p codex-plus-core --lib antigravity_live_adapter_round_trip_and_continuation -- --ignored --nocapture
```

## 手动接入及其他客户端

「手动接入与配置导出」中保留 MCP 配置。Codex 使用 TOML 片段，Claude Code 及兼容客户端可使用 `mcpServers` JSON；DSH 按其 MCP 配置格式填写同一 command/args。只有显式点击「一键接入并刷新」才会修改 Codex 的接入配置，保存子 Agent 参数不会自动改外部客户端；单独的「刷新 Codex 工具」不写配置文件。

配置指向当前运行的 Codex++ 可执行文件，参数为：

```text
--codex-plus-agent-mcp --state-dir <Codex++ 状态目录的绝对路径>
```

该模式在 GUI 与单实例检查之前启动，只在 stdout 输出 MCP JSONL。所有客户端使用同一状态目录时共享协作开关、任务和结果。移动或删除本地构建后，需要重新生成指向有效可执行文件的配置。

工具：

| 工具 | 用途 |
| --- | --- |
| `list_agents` | 查看启用状态及 CLI 文件可用性 |
| `delegate_to_deepseek` | 用户点名 DeepSeek 时委派 |
| `delegate_to_claude_code` | 用户点名 Claude Code 时委派 |
| `delegate_to_codex` | 委派给另一个 Codex CLI |
| `delegate_to_antigravity` | 委派给 Google Antigravity 官方 `agy` CLI |
| `ask_model` | 显式指定 WorkBuddy Code 或 TRAE CLI 模型单次问答，每次手动批准 |
| `delegate_task` | 可传 `agentId` 点名（含 `workbuddy`、`trae`），未点名时按 `role` 选择执行器或沿用默认子 Agent |
| `send_task` | 异步派发，返回 `taskId` |
| `wait_task` | 每次最多等待 30 秒，返回终态或仍在执行的状态 |
| `get_task` | 按 `taskId` 查询进度、最终答案和原生会话 ID |
| `list_tasks` | 查看最近任务及活跃任务 |
| `cancel_task` | 请求停止指定任务；排队中的任务立即取消并移出队列 |

`send_task` 参数示例：

```json
{
  "agentId": "deepseek",
  "prompt": "检查当前仓库的测试失败原因，返回证据与建议。",
  "cwd": "/absolute/path/to/project"
}
```

MCP 任务提交成功仅表示待批准。用户批准后，同一 Agent 运行中的任务未达并发上限时立即启动 CLI，达到上限时先排队，轮到后才启动。需要并发的多个任务请分别传入不同的 `cwd`。调用方继续独立工作，随后使用 `get_task` 查询同一个 `taskId`；只有 `completed` 表示成功。追加任务时传入 `continueTaskId`，其值为已完成的协作任务 ID，不能填任意桌面聊天 ID。

## 存储和边界

任务与配置保存在 Codex++ 状态目录下的 `agent-collaboration.sqlite3`，独立于现有 `settings.json` 与原生会话数据库。任务记录上限 1000 条，单条提示词最多 64 KiB，最终答案最多 256 KiB；超限明确报错。界面展示活跃任务及最近历史，最多 50 条。记录不会自动删除。

当前通过 MCP 把原生 CLI 作为外部子 Agent 调用，不属于 Codex 原生 `spawn_agent` 子树；不会接管已打开的其他桌面会话。MCP 会如实返回 `desktopSessionWake: false`。这些边界不影响在 Codex 对话中委派并收取结果。

后续桌面接入层应使用明确的 host/session 身份、保留原生权限和会话状态；新增协作写能力不应直接开放到现有第三方拓展路由白名单。
