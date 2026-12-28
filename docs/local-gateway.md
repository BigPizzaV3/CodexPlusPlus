# 本地网关模式

## 定位（2026-11-23 起）

网关不再当成一个独立的产品，而是 Codex++ 的后台能力，界面上叫 **「本地服务」**，供应商池叫 **「共享供应商」**。
Codex++ 专注做 Codex 与 Claude 的增强，网关在后台做多 Key、故障转移和协议转换。不追求接入的 Agent 和订阅越多越好。

- **一个入口，入口也跟着 Agent 走**：主侧栏不再有「聚合网关」一整组，只在第一组（和「用量」并排）放一个「本地服务」入口，
  页内四个页签：共享供应商、路由、Agent 接入、设置（`localServiceRoutes`，和「用量」的统计 / 请求同一种做法）。
  Codex「连接与供应商」的连接方式卡片、Agent 概览的「接入本地服务」、首页的「本地服务」一行、Claude Desktop 供应商里的
  「管理共享供应商」也直接跳进来。⌘K 里仍能搜到（「本地服务」一组）。总览（`hub`）不再列入导航，只留给旧深链。
- **范围收窄**：「Agent 接入」里 Codex、Claude Code、Claude Desktop、Grok 之外没接入的通用 Agent 收进折叠的
  「更多 Agent（实验）」，不再新增；已经接入的照常在「已接入」里。添加供应商目录里，私有接口订阅（Cursor、Kiro、Zed 等）
  单独一节「实验订阅」，不再新增。
- **Codex 一份供应商列表**：「连接与供应商」顶部不再有「经本地服务 ⇄ 直连」的切换卡片（只在孤立状态下出现，给「切回直连」）。
  列表的分页多一个「共享」，列本地服务的共享供应商：点「使用」= Codex 经本地服务、默认模型换成那一家的
  （`<供应商 id>/<第一个模型>`，其余接入设置沿用上次的）；经本地服务时那一家标「使用中」，顶部一行可「改回直连」。
  经本地服务时点直连供应商的「使用」，先走「断开并还原」的预览确认，成功后再切到那一家（`switchAfterDisconnect`）。
  托管的「Codex++ 本地服务」条目不再单列在直连分页里。
- **Codex 里的供应商页同样一份**：左侧上面是直连供应商，下面「共享供应商」一节；选中哪一类右侧就是哪一类的详情
  （`codexPlusProviderPageState.tab` 记当前看的是哪一类），「+ 新建」里多一项「共享供应商（经本地服务）」。共享供应商的详情顶部
  可「让 Codex 用这家」（同管理器）；托管的本地服务条目不单列。
- **Claude 的供应商单独一页**：侧栏 Claude 下面「概览 · 供应商 · Desktop 增强」，「供应商」（`claudeProviders`）就是原来
  「Desktop 增强 → 供应商与模型」里那一块（`ClaudeProviders`）；Desktop 增强的那个页签改叫「模型」，只留列模型的两个开关和一行跳转。
- **数据不变**：只是界面合成一份，`gateway.json` 与直连的 `settings.json` 仍是两份（两套引擎：直连切换、官方登录、聚合
  与共享供应商的多 Key 状态、额度、路由组），绑定、路由 id 都没改，已经接入的 Agent 照常工作。
- **Codex 和 Claude 的供应商默认共享，引用不复制**：能共享的 Codex 直连供应商默认就在共享供应商里（见下文「Codex 直连供应商的引用」），
  不用再点「加入共享供应商」。两边的供应商页「供应商 N」标题右侧都有「显示其他 Agent 的供应商」复选框（默认勾上，按页记在
  localStorage）：Claude 页不勾时「无需转换 / 需协议转换」不列 Codex 的（`owner = codex`），Codex 页不勾时「共享」分页不列 Claude 的
  （`owner = claude`）；数目跟着列出来的变。列出来的别人家的行标「来自 Codex」「来自 Claude」；Codex 页「共享」分页里 Codex 自己的
  直连供应商标「来自直连」（就是直连分页里的同一个）。

下文按原来的「网关 / 供应商池」叫法描述实现。

两种模式完全独立、可以随时切换：

- **直连模式**（原来的方式）：每个 Agent 有自己的供应商列表（Codex、Claude、Grok 各管各的），切换时直接改写 Agent 的配置文件。
- **网关模式**：网关有自己的一份供应商池和组，所有接入的 Agent 共用整个池。Agent 的配置指向 Codex++ 本地 helper，
  请求在网关里按模型名选供应商。

网关的数据只存在 `<状态目录>/gateway.json`，不写 `settings.json`。例外是 Codex 的直连供应商：能共享的以引用的方式出现在
共享供应商里，连接资料读取时从 `settings.json` 现取（见下一节）。从 Claude Code / Grok / CC Switch 等「导入」仍是复制一份，
之后两边各改各的。没接入网关的 Agent 不受任何影响。

## Codex 直连供应商的引用

实现在 `gateway/codex_link.rs`。

- **哪些能共享**（`codex_link::rejection` / `linkable`，沿用旧版「加入共享供应商」的规则）：不是聚合供应商（模型聚合 / 故障转移）、
  不是用 Codex 自己 ChatGPT 登录（auth.json）的官方账号、不是本地服务托管的那一条（`codex-plus-gateway`）、地址不指向本地服务（`/gw/`），
  并且有能用的连接（地址 + Key，或不校验 Key 的本机服务）。带 API Key 的官方混合供应商照旧能共享。
- **gateway.json 里只存引用**：`providers[]` 里一条 `linkedCodexRelay: "<直连供应商 id>"`、`source: "codex:<id>"` 的记录，`relay`
  只留 `id`（共享供应商自己的短名）和 `name`；价格、按模型价格、代理、限速、开关、new-api 访问令牌、上游检查结果、Agent 的排除名单
  这些共享供应商自己的设置照常存在这条记录上。地址、协议、Key（含多 Key 和标识）、模型列表、模型资料（思考等级等）、上下文窗口、
  自动压缩阈值归直连供应商所有，写盘时去掉（`codex_link::strip_for_storage`），gateway.json 里没有第二份。
- **读取时现取**：读 gateway.json 只有 `store::read_store` 一个入口（`GatewayStore::load` / `update`），它按 gateway.json 对应的
  settings.json（默认位置用默认设置文件，可被设置路径指针改过；别处的 gateway.json 用同目录的 `settings.json`）调用 `codex_link::sync`：
  1. 引用的直连供应商被删掉了：去掉这一项，模型组成员、图像输入模型、Agent 绑定里的默认 / 附加 / 分档 / 审批 / 起名 / 压缩模型、
     默认选择、排除名单里指向它的一并清掉（和删除供应商共用 `apply::forget_provider_in`），写回后清掉内存里按 id 记的 Key 健康、额度、速度；
  2. 旧版复制品（`source = codex:<id>`、还没有引用）在直连供应商还在、能共享时原地转成引用：id 不变，模型组、绑定里的 `<id>/<模型>` 照常有效，
     价格等设置留着，复制品里的连接资料下次写盘时去掉；
  3. 还没进共享供应商的能共享的直连供应商新建引用：id 同旧版复制时的取法（按名字取不重复的短名），关了「添加供应商时自动加入」的 Agent
     照旧记进排除名单；
  4. 所有引用从直连供应商取连接资料、窗口和压缩阈值。直连供应商还在、只是暂时不能共享（Key 清空、改成聚合或官方登录）的引用留着、
     不填连接资料（没有模型，不会被路由到），模型组和 Agent 默认模型不动，改回来就恢复；这种空引用可以在共享供应商里删掉。
  路由、`/v1/models`、Agent 配置写入、模型目录、测试、额度、管理器的 `load_gateway` 都从这里读，所以在 Codex「连接与供应商」里改了，
  经本地服务的 Agent 下一个请求就用上。settings.json 文件内容没变时复用上次解析的结果（网关每个请求都会读）；文件不在、读不了或解析失败时这次不同步
  （不会因为一次读坏就清掉引用）。结构有变（新引用、转换、去掉）时 `load` 在拿得到写锁时顺手写回，`update` 总会写回；gateway.json 还不存在时
  不为此新建，引用照样现算。
- **在共享供应商里只读**：引用记录改名称 / 地址 / 协议 / Key、改模型列表或从上游同步模型、改窗口 / 压缩阈值 / 思考等级、删除（没填上连接资料的空引用除外）都会被拒绝，
  提示去 Codex「连接与供应商」（`codex_link::ensure_unlinked` / `ensure_deletable`）；界面上这些按钮不显示，卡片详情顶部说明来源。
  价格、代理、限速、开关、给哪些 Agent 用照常能改。
- **归属**：界面数据的 `owner`（`codex_link::owner_of`）：引用和旧版复制品是 `codex`；Claude 页添加或导入的（`create_gateway_provider` /
  `import_gateway_providers` 带 `owner: "claude"`，存在记录的 `owner` 字段）和来源是 `claude:` / `ccswitch:` / `claudemom:` / `magpie:` 的是
  `claude`；本地服务页加的、登录的订阅账号没有归属。
- **兼容**：`import_gateway_providers` 仍接受 `codex` 来源（已在池里，算跳过）；聚合供应商搬成模型组时成员直接用引用。降级到不认识
  `linkedCodexRelay` 的旧版本时，引用记录在旧版里没有地址和 Key，用不了，需要在旧版里重新导入。

## 从「Agent 接入」编辑配置

点 Agent 行的「编辑配置」可查看实际配置来源，并在编辑框中修改用户偏好。编辑框上方标明输入格式。保存偏好不会接入网关，也不能更改模型、路由、服务地址或凭据。

- **JSON / JSONC**：编辑框可以使用注释和尾逗号。保存时只把键值改动写回原文件，输入区中新写的注释不写回。原文件中未改动的字段和注释保留。重复键或未闭合的注释会报错；要清空可编辑的偏好，显式输入 `{}`。
- **Codex 通用配置**：「编辑通用配置」和供应商详情都能编辑完整的共享 TOML，例如 `[permissions.*]` 和 `[sandbox_workspace_write]`。「编辑通用配置」页保存时，改动或删除的会话调优键会清理使用通用配置的供应商快照中与旧模板值相同的副本。MCP、技能和插件仍按原规则自动迁出。保存不会重新应用供应商；请先重新应用，再切换。否则实时配置里的旧值仍可能被回存。
- **其他 TOML**：例如 JCode 改 `[display]` 表里的主题，在编辑框写 `theme = "light"`，不用再包一层 `[display]`。原文件中的其他表不参与编辑。
- **YAML / YML 和 JSON5**：Hermes、OMP 和 OpenClaw 只显示配置来源。这个入口不写这些文件，也不改变它们原有的接入、刷新或断开行为。
- **其他来源**：VS Code、VS Code Insiders 和 VSCodium 改的是默认用户的 `settings.json`，不跟随具名配置档。此入口不编辑 `.env`、进程环境、数据库或未识别的格式。适配器没有开放字段时，弹窗会把配置来源标为只读。

打开后如果切换了配置档，或者其他程序改了正在编辑的偏好，请重新打开再保存。保存前其他程序已经写入的无关字段会保留。请避免两个程序同时写同一个文件。

## 能做什么

- **共用供应商池**：内置厂商预设（复用 `presets.ts`，另加 Anthropic、xAI、Ollama、LM Studio）、自定义地址，
  从直连模式的 Claude / Grok 供应商复制，Codex 的直连供应商默认以引用的方式在池里。官方登录账号不能共享：refresh token 每用一次就换新，
  刷新结果只写回原来那一条，复制会让两边互相把对方刷失效，订阅账号需要在网关里单独登录（待做）。
- **按模型名路由**：裸模型名发给池里提供它的供应商，多家时按池顺序依次尝试；`<供应商 id>/<模型>` 只发给那一家；
  `group/<组 id>` 按组展开；多家都有的裸模型名按它的自动组展开。
- **Claude Code 用任意协议的上游**：Anthropic Messages 请求在网关里转成 Responses，
  再复用现有代理链路发往 Chat / Responses / Anthropic 上游；上游本身是 Anthropic 协议时原样转发。
- **多 Key 轮换**：供应商填多个 Key（每行一个）时逐个展开成候选。429、额度耗尽和连续 5xx 只影响本次请求使用的供应商、凭据、上游模型和用途。
  自动审批（`codex-auto-review`）即使改发到与普通对话相同的模型，也有独立的冷却和熔断记录。普通订阅额度耗尽不会阻断审批。显式设置的额度限制、凭据停用、认证失败和并发限制仍然生效。
  连续 5xx 熔断对应通道 60 秒，400/413/422 不切换。
  默认「会话粘性」，同一会话固定一个 Key，保护上游 prompt cache。
  在共享供应商「测试」中选定模型和凭据。上游测试成功但仍有本地限流时，可点「复测并恢复此模型」。再次测试可能计费，只有收到完整的文字回复才会解除本次模型及凭据之前的本地 429。不会清除新发生的限流、余额或订阅额度限制、鉴权错误、其它模型及审批通道的冷却。
- **组**：网关自己的组，在「路由」页新建（Agent 里以 `group/<id>` 选）。成员是池里的模型（`<供应商 id>/<模型>` 或裸模型名）、别的组（可嵌套，
  出现环会跳过），或带 `*` 的通配符（按 `<供应商 id>/<模型>` 或模型名匹配池里现有的模型，上游新增的自动算进来）。
  Agent 把组当一个模型来选。
  - 模式：依次、轮换、按权重、额度优先（订阅账号剩余额度多的先试，没有数据的其次，用完的最后）、
    速度优先（按最近成功请求的平均首包耗时，没测过的先试一次）、手动（只发给选中的那个成员，失败也不换）。
  - 隐藏成员：组里的模型不再单独出现在 Agent 的模型列表里，只能通过组来选（直接写名字仍能用）。
- **自动组**：池里多家都有的模型自动成一个组（`route::auto_groups`，默认开，「自动建组」总开关）。成员是每家固定的那份
  `<供应商 id>/<模型>`，默认按池顺序。Agent 选不带供应商的模型名时走它。「依次」和「轮换」可以拖动成员排序。
  改过的设置存在 `gateway.json` 的 `autoGroups`（键是小写模型名），没改过的跟着池子变。
  - 卡片调用 `save_gateway_auto_group_settings`，传入模型名和需要改动的 `mode`、`sticky`、`hideMembers` 或 `pick`。
    省略的字段沿用保存时的值。拖动排序和启停使用独立命令，「恢复默认」通过 `save_gateway_auto_group` 清除自定义顺序及卡片设置，保留启停状态。
  - 会话固定：记住每个会话上次是哪个上游回答的，下次先试它，保住上游提示词缓存。缓存期内固定（默认，10 分钟）、
    整个会话固定、不固定。记录只在内存（`route::remember_answer`）。
    调整成员排序后，固定在旧首选上的会话回答按临时顶替计，最多 10 分钟回到新排的第一个。
- **从直连模式迁移**：供应商池「添加供应商 → 导入…」（池空时总览和供应商池顶部直接给入口）多选、一次导入：
  直连 Claude Code / Grok 的供应商、OpenCode 保存的 Key 复制进池（已导入的跳过；Codex 直连供应商默认已在池里，算跳过）；
  聚合供应商搬成「成员的引用 + 同名模型组」（故障转移 → 依次，按会话轮换 → 轮换 + 整个会话固定，
  按请求轮换 → 轮换 + 不固定，加权 → 按权重；按模型聚合不建组），模型路由规则没有对应功能、会在结果里列出；
  官方登录账号不能复制，列表里直接「去登录」。命令 `import_gateway_providers`，聚合转换见 `apply::import_codex_aggregate`。
- **订阅额度**：ChatGPT 订阅账号读每次响应的 `x-codex-*` 头，并每 10 分钟查 `wham/usage`；Copilot 查
  `copilot_internal/user` 的本月高级请求。只在内存（`gateway::quota`），供应商池的账号行显示剩余比例和各窗口重置时间。

## VS Code Chat 和客户端内置额度

**在 VS Code 切换框架后找不到模型。** 「VS Code Chat」写入本机的 `chatLanguageModels.json` 与 `chat.defaultModel`。在本地 Copilot 框架下选 `codexplus` 分组，必要时执行 `Developer: Reload Window`。新版使用 `customendpoint` 与 `chat-completions`，旧版 Copilot Chat 可能使用 `customoai`。更改协议字段不会替 Claude 或 Codex 框架完成认证。使用这两个框架时，请按各自的要求登录或配置模型。要接入独立的 Claude Code 或 Codex 客户端，在「Agent 接入」里分别选择对应的 Agent。

**在 VS Code 内置 Claude 中使用网关模型（#3839）。** 在「Agent 接入」启用 VS Code Chat 或 Insiders，保存供应商和模型。展开同一行，在「内置 Claude 框架」选择模型，确认「打开独立窗口」。在新窗口的本机 Agents 会话选择 Claude，并在 Anthropic 组选择该模型。首次使用时按 VS Code 提示安装官方 SDK。到网关查看该 VS Code 绑定的请求可以确认走向。需要版本支持[内置 Claude 的原生模型](https://github.com/microsoft/vscode-docs/blob/main/docs/agents/run/agent-harnesses.md)，且组织允许使用该框架与自带模型。找不到 Claude 时检查 `chat.agentHost.claudeAgent.enabled`。旧版本、仅允许 Copilot 的工作区及远程宿主不适用。

- [专用用户目录](https://code.visualstudio.com/docs/configure/command-line#_isolating-vs-code-instances)按版本复用，扩展目录和 Claude 配置目录也独立。切换模型或轮换令牌后先退出此前的专用窗口，再从这里启动。普通窗口、独立 Claude Code 配置和网关默认模型保持原样。支持标准安装路径。
- 启动环境传给[原生 SDK](https://github.com/microsoft/vscode/blob/main/src/vs/platform/agentHost/node/claude/claudeSdkOptions.ts)的是对应 VS Code 的回环地址、本机绑定令牌和[所选模型](https://code.claude.com/docs/en/model-config)，并开启[网关模型发现](https://code.claude.com/docs/en/llm-gateway)。网关处理 Messages 和 Chat Completions 的转换。选择支持工具调用的模型。窗口、扩展和集成终端可能继承令牌，请只打开受信任的项目。断开接入会停用该绑定。

- 独立窗口通过 `ANTHROPIC_CUSTOM_HEADERS` 标识[网关模型发现](https://code.claude.com/docs/en/llm-gateway-protocol#model-discovery)请求，通过 `ANTHROPIC_AUTH_TOKEN` 传递[本机绑定令牌](https://code.claude.com/docs/en/authentication)。VS Code 的原生 SDK 会关闭非必要流量，完整的网关发现需要其内置的 Claude Code 至少为 2.1.257。列表受组织策略和 SDK 本地缓存影响，请在 Anthropic 分组核对实际选择。网关将模型名映射为稳定的 Claude 传输名，避免 [VS Code 规范化点号、日期后缀](https://github.com/microsoft/vscode/blob/main/src/vs/platform/agentHost/node/claude/claudeModelId.ts)后指向其他模型。模型组显示当前 Agent 的组名，普通 Copilot 仍用原名。消息和 Token 计数都按调用方绑定选择上游，并在向外发送时遵守已启用的脱敏规则。已从该绑定移除的传输名会被拒绝，请刷新模型列表后重选。

按 [VS Code 的模型提供方说明](https://code.visualstudio.com/docs/agent-customization/model-providers)，Copilot Agent Host 支持自带模型的实验开关 `chat.agentHost.byokModels.enabled`。即使另行启用远程直连端点，远程宿主也只会收到它能访问的公网 HTTPS 地址。本机的回环端点仅适用于本地会话。Codex++ 不会自动开启这些选项或把本地服务暴露到公网。

**让其他 Agent 按次指定模型。** 从已接入协作 MCP 的 Codex 或 Claude Code 调用 [`ask_model`](agent-collaboration.md#从另一个-agent-指定模型提问3779)，传入目标 CLI、模型 ID 和文字。每次在管理器核对问题、目标及计费后批准。此操作不会更改默认模型，也不会把当前项目作为工作目录。

**在其他 Agent 中委派给 WorkBuddy 或 TRAE。** 在「Agent 协作 → 子 Agent」中按需启用 WorkBuddy Code 或 TRAE CLI。先在本机安装并登录对应的官方 CLI，路径留空时查找 `codebuddy` 或 `traecli`，也可以指定可信的可执行文件绝对路径。模型留空使用该 CLI 的默认值。两项默认关闭，升级不会更改已选的默认子 Agent。

- 在已接入协作 MCP 的 Codex、Claude Code 等客户端使用 `delegate_task`，传入 `agentId` 为 `workbuddy` 或 `trae`、完整的 `prompt` 和受信任的绝对目录 `cwd`。先在管理器确认任务，再用 `get_task` 或 `wait_task` 获取结果。续聊使用原任务的 `continueTaskId`，执行器和目录要相同。
- [WorkBuddy Code](https://www.workbuddy.ai/docs/zh/cli/headless) 使用非交互问答，禁用内置工具并限制 MCP 加载。[TRAE CLI](https://docs.trae.cn/cli_non-interactive-execution?lang=zh) 使用只读沙箱分析，可以读取工作区。提示词由标准输入交给目标 CLI，可能随工作区上下文发往它配置的服务。请先确认目录、内容和所用账号。费用与积分由该 CLI 的登录、模型和服务规则决定。
- 网关不提取桌面登录凭据，不把内置积分转成通用 API。要用同一个模型接入多个客户端，需另行取得服务商允许外部使用的 API 地址和 Key，在「供应商」中添加，再为各 Agent 选择该供应商或模型组。

## 获取模型时返回 403 或余额不足

在「共享供应商 → 模型」选择「获取模型使用的 Key」，再点「从上游同步」。添加供应商时也可以从多行 Key 中指定本次查询使用的那一行。仅发给当前供应商，选择本身不发送请求，不改动默认 Key 或轮换顺序。多 Key 可见的模型可能不同，移除现有模型需要单独勾选。仅有一把 Key 的供应商沿用原来的同步规则。

在纯 API 直连编辑器的「模型」页，配置了多把 Key 时，同样可以按序号选择这次拉取目录的 Key，再点「从上游获取」。不切换对话使用的活动 Key，也不会自动尝试其他 Key。

上游明确返回余额不足时，需要检查该 Key 所属账户的余额或令牌额度。若只有模型列表接口受限、已知该 Key 能调用对话接口，可手动输入准确的模型标识并回车，再到「测试」核对。手动添加不能解除账户限制。

## 恢复直连或自行管理 Codex

「连接与供应商」里的「直连」先显示可选项。点某家「使用」才切到这家。要回到接入之前的配置，点「预览断开并还原」，逐项检查差异后再确认。只有仍需协议转换、模型路由、独立代理或请求改写等功能的直连供应商才需要本地转发。可在「需 Codex++」上查看原因。切换或还原后，已运行的 Codex 可能需要重启才能读到新设置。

如果只希望使用增强功能，先确认当前已经直连，再在「更多供应商操作」选择「自行管理 Codex 配置」。这会关闭供应商配置切换，保留现有文件。关闭不会自动还原旧地址，也不会让依赖本地转发的供应商变成原生直连。

若重启后仍缺少原生模型，点页顶的「检查模型目录」。它只尝试识别当前供应商在当前 Codex 主目录下的受管文件。确认后只在根级 `model_catalog_json` 原行开头加 `# `，文件、当前 `model`、登录信息和其他设置都保留。重启 Codex 再查看模型列表。取消该行注释即可恢复。外部目录、软链接、其他供应商的目录和预览后变更的文件不会被改写。实际可用的模型仍取决于账号权限和上游。

## SSH 远端临时跟随本机供应商（实验）

在「Codex → 连接与供应商 → SSH 远端跟随供应商」选择已登记的服务器。列表只取自 Codex 的 SSH 连接记录。启动前会显示目标和授权范围，平时读取状态不连服务器。首次启用或还原后，已在运行的远端 Codex 可能需要断开再连接才能重读配置。

- 需要本机系统 OpenSSH，已在本机验证并保存的远端主机指纹，非交互式登录和允许反向转发的可信 Linux 服务器。远端需有 Python 3.11+、私有且可写的 `$HOME/.codex` 目录及可读的 `/proc/net/tcp`。程序不安装软件、不接受未知主机指纹，不转发 SSH Agent。详见 [OpenSSH 反向转发](https://man.openbsd.org/ssh.1#R) 和 [OpenSSH 客户端选项](https://man.openbsd.org/ssh_config.5)。
- 确认后通过 SSH 建立单独的回环转发。远端会检查实际监听地址，只在远端备份 `config.toml` 并临时选择 `codex_plus_ssh`。远端配置内容不传回本机，不读写远端 `auth.json`，不复制本机的 API Key 和登录令牌。为避免歧义，使用顶层 `profile`、目录或配置文件是软链接、配置异常和同名供应商冲突时会拒绝接入。
- 只有带本次连接临时令牌的 HTTP POST `/v1/responses` 与 `/v1/responses/compact` 可用。临时令牌在远端配置文件内，能读取该文件的人在连接期间可以使用本机额度。只在可信独享服务器启用。请保持管理器运行，单次只支持一个远端。
- 新请求使用本机当前直连供应商的默认模型或网关绑定的默认模型。直连未设默认模型时优先取模型列表首项，没有列表时沿用远端请求名。本机切换后下一次请求就会重新选择，不需要重新写入远端。远端模型选择器、历史会话数据库和原有模型目录不改动。无法保证客户端能跨不同供应商恢复所有历史会话或复用加密推理状态。
- 点「断开并还原」或关闭管理器会结束授权。远端脚本在输入流关闭或 45 秒没有心跳时尝试还原；下次连接也会检查未完成的还原。未改动时按原始字节恢复，原先没有配置文件时还原为空文件。其他项目设置变化时仅移除本次受管段。如果连受管段也被改动，程序会保留文件并报冲突，请在远端对照 `config.toml.codex-plus-ssh.bak` 恢复；最后一份备份留在远端，权限为 0600。

## 在 Linux 上查找 DeepSeek Harness

在「本地服务 → Agent 接入」搜索 `dsh`，结果包含折叠的实验 Agent。刚安装时点右上角刷新，立即重新探测。检测不会执行命令，也不会为了显示入口创建配置。

桌面启动器可能没有加载终端的 PATH。除了 PATH 和 `~/.local/bin` 等常用路径，Linux 还会检查 `~/bin`、pnpm 的目录（含 `PNPM_HOME`）、npm 自定义前缀的 `bin`、mise 和 asdf 的 shims。自定义位置可先运行一次 dsh，让它生成 `~/.dsh`，或给启动管理器的进程设置正确的 `DSH_HOME` 后重新打开。

## Onlook 等以 Codex 为内核的客户端（#3903）

有些桌面应用自己启动 `codex app-server`，并读取同一份 `CODEX_HOME`（默认 `~/.codex`），例如 [Onlook](https://github.com/onlook-dev/onlook)。
它们用的就是 Codex 的配置，不是新的 Agent：

- 在「Agent 接入」里接入 Codex 即可，不需要也不提供单独的绑定或 `/gw/onlook` 地址，不要把供应商 Key 再复制到这些应用里。
- 供应商、模型组、故障转移和用量都沿用 Codex 的绑定；断开 Codex，这些客户端也会一起断开。
- 没登录 ChatGPT 时，Codex++ 写入的供应商带 `requires_openai_auth = false`。能不能用取决于客户端是否接受这种免登录配置。
- **Onlook 目前会拦截**：它启动前只认 ChatGPT 或 API Key 登录，免登录的本地供应商会被判为未登录，需要 Onlook 上游放行。
  在此之前需要先在 Codex 里登录 ChatGPT。不要为了绕过检查往 `auth.json` 写假的 Key，会影响 Codex 自己的登录状态。

## 通用 Agent

Codex / Claude Code / Grok 之外的 Agent 由规格表接入（`gateway/agents/`，`catalog_*.rs` 各一批）：每条规格写明怎么
探测本机装了、主配置文件在哪、接入时往配置里写什么（供应商统一叫 `codexplus`，地址是 `/gw/<id>`，Key 是这个 Agent
的网关 token）。写入只在内存文档上改（JSON 容忍注释、TOML、YAML 按顶层键、`.env`、整份文件），由框架统一落盘：
接入前把每个文件的原文和改到的键存到 `backups/agent-<id>-before-gateway.json`，断开时只把这些键改回去；
配置里找不到 `/gw/<id>` 时算被别的工具改掉。网关对通用 Agent 同时接受 Chat Completions、Responses、
Anthropic Messages 与 Gemini（`/v1beta/models/<模型>:streamGenerateContent`，Key 可放 `x-goog-api-key` 或 `?key=`）。

只能用环境变量、数据库或运行中的本地 API 配置的应用（Claude Science、Cursor Private Inference、NewMax、
OpenHanako、Alma、Cindy、AionUi、Lody），以及不支持自定义地址的（Cursor CLI、Devin CLI）没有接入。

## 结构

```
Claude Code ──POST /gw/claude/v1/messages──┐
Grok ─────────POST /gw/grok/v1/responses───┤  helper（常驻，默认 127.0.0.1:57321）
                                           │
                     gateway::server ──────┤ 鉴权（每个 Agent 一个本地 token）
                     gateway::route  ──────┤ 绑定 → 模型 → 候选（供应商 × Key）
                     gateway::pipeline ────┤ 逐个尝试；分类失败、冷却、切换
                                           │
             Anthropic 上游：原样转发 ◄────┤
             其它上游：protocol_proxy（ForcedRelay）◄─ Responses 中间格式
                                           │
             Responses SSE ──anthropic_outbound──► Anthropic SSE（Claude）
                           └─────────────────────► 原样（Grok）
```

- 状态文件：`<状态目录>/gateway.json`（接入设置、token、选项、供应商池、模型组），新建时权限 0600。
- Codex：开启时在直连模式的供应商列表里放一个托管供应商 `codex-plus-gateway`（地址 `/gw/codex/v1`，Responses），
  用直连模式自己的切换流程写进 `~/.codex`（回填、冲突检测、模型目录照旧）；关闭时切回开启前的供应商并删掉托管供应商。
  被网关接管时，Codex 供应商页里别的供应商不能直接选（前端按钮置灰，后端 `switch_relay_profile` 也会拦下），
  要先「断开并还原」；断开后「Codex++ 网关」那一项还在时，选回它等于重新接入。
  Codex 用 ChatGPT 账号登录着时，托管供应商带 openai 会话身份（`model_provider = "openai"`，传输在
  `[model_providers.custom]`）：Codex 保留官方登录（会话、额度、远程控制照旧），`openai_base_url` 指向本地代理，
  本地代理这一跳转给网关、不另记请求日志。Codex 自己没登录、池里有网关登录的 ChatGPT 账号时，接入时把它
  「借给」Codex：token 写进 Codex 的 auth.json，网关里标记 `codex_plus_lent_to_codex`；借出期间同一账号以 Codex
  那份为准，网关刷新后也写回 auth.json（始终一条 token 链，不会互相刷失效）。断开时把最新一代收回 gateway.json、
  从 auth.json 拿掉登录；删除借出的账号前也会先收回。都没有时才是普通自定义供应商。启动时若登录状态与
  托管供应商的身份不一致会重写一次。
  实时配置被别的工具改过、与直连模式的记录对不上时，接入前把 `config.toml` / `auth.json` 原样存到
  `backups/codex-before-gateway.json`（0600），不往上一个供应商回填；断开时切回原供应商后原样写回。改完设置会通知主窗口重新读取，避免旧设置整份写回。
- Claude Code：开启时写入托管供应商 `codex-plus-gateway`（`ANTHROPIC_BASE_URL` 指向网关），
  复用「关键字段」切换逻辑，hooks / permissions 等用户键不动；关闭时切回开启前的供应商。
- Grok：写入一个指向网关的 Responses 供应商；关闭时重新应用 Grok 页当前选中的供应商。
- Codex++ 不再提供 Claude Code / Grok 的供应商配置页：不接入网关时，它们照自己的配置文件直连；「断开并还原」恢复接入前的配置。

## 接入方式

Agent 打开「接入」后，池里所有打开的供应商的模型和所有模型组都会出现在 Agent 自己的模型列表里
（Grok 写进 `config.toml` 的模型列表，Claude Code 通过 opus / sonnet / haiku 档位映射）。每个 Agent 可在「挑选」里
排除某些供应商。池或模型组变化后自动重写开着的 Agent 配置。

## 界面

「本地服务」一页的四个页签（2026-11-23 前是主侧栏的「聚合网关」一组）：

- **智能体**：已接入的 Agent 在上，「未设置」的在下。每行：图标、名字和本机 CLI 版本、状态、档位 / 模型入口、模型下拉、接入开关。
  模型下拉顶部是「默认（不经 Codex++）」和「断开 Codex++（还原配置）」，左侧可切到全部 / 收藏 / 某个供应商；
  未接入时选一个模型即接入。池里的模型之后是一组 Agent 自带的模型，标「直连，不经 Codex++」（`gateway/own_models.rs`）：
  Codex 列断开后会回到的直连供应商的模型（官方登录读 `models_cache.json`，记为 OpenAI；聚合供应商列它发布给 Codex 的模型目录；别的供应商读它的模型列表），
  Claude Code 列 opus / sonnet / haiku 等别名（直连 Anthropic，或用户自己配的 `ANTHROPIC_BASE_URL`）。
  选中 = 断开并还原，再把模型写进 Agent 自己的配置（Codex `config.toml` 根上的 `model`，Claude Code `settings.json`
  的 `model`，供应商写了 `ANTHROPIC_MODEL` 时一起改）；接入着时先确认。托盘面板的下拉同样列出。
  展开后的「自带模型」开关可以不列这一组（存在 gateway.json 的 `hideOwnModels`），Agent 现在用着的那个照样显示。展开后逐行显示：在 Agent 里怎么切模型、模型列表（可挑选供应商）、Claude 档位、其它选项、
  改动的配置文件（可在访达中查看）和「断开并还原」。
- **供应商**：网关池里的供应商一行一个，可拖动排序、开关、展开看模型和 Key 状态、编辑、删除；下面是「添加供应商」目录：
  订阅、供应商（厂商 API）、中转、本机四组内置预设，「导入…」从直连模式复制。
- **供应商池「按模型」**：供应商 × 模型矩阵，每个模型一行、每家供应商一列，带各家当前状态和平均耗时；点列头回到列表展开那一家。
- **路由**：「我的组」和「自动组」两段卡片。卡片上直接改路由方式、会话固定、隐藏成员；成员显示状态、额度、平均耗时，
  手动模式下点成员锁定。自动组可隐藏 / 恢复 / 恢复默认，顶部是「自动建组」总开关。页面每 2.5 秒刷新状态。
- **总览「最近请求」**：每个 Agent 最近一次请求，点开逐条说明这次怎么走的（计划、每次尝试、谁回答）。
  数据来自 `gateway::activity`（只在内存，重启清零）。
- **会话**：Codex（现有会话库）、Claude Code（`~/.claude/projects/*/*.jsonl`）、Grok（`~/.grok/sessions/session_search.sqlite`）
  的本地会话放在一起，按 Agent 筛选、搜索，一键在终端执行 Agent 自己的恢复命令。只读。
- **用量**：请求结束时按「日期 × Agent × 供应商 × 模型」累加到 `<状态目录>/gateway-usage.json`（不受请求日志裁剪影响）；
  显示 token / 缓存读取 / 推理 / 调用、按天柱状图、按供应商 / 模型 / Agent 明细。供应商填了每百万 token 价格才估算费用；
  余额只查有公开接口的 DeepSeek、Kimi / Moonshot、OpenRouter、SiliconFlow。
- **网关**：监听地址、各 Agent 的接入地址与 token、多 Key 轮换方式、退出时恢复直连、托盘快捷面板开关。

托盘快捷面板（默认开）：左键点托盘图标弹出，能给各 Agent 换模型、看最近的请求；右键仍是原菜单、双击打开主窗口。
关掉开关时托盘恢复原来的点击行为。

## 代理设置（新旧两套）

Windows 上，供应商显式指定的代理或直连优先。未指定时按上游实际地址求系统代理。回环请求保留在本机，系统返回一组代理时按目标协议取首个适用的地址。PAC 明确要求直连时，不会再被外层代理环境变量覆盖。转发路径只处理明确配置的 PAC，不主动探测 WPAD。PAC 结果按上游源缓存至多 30 秒。参见 [WinHTTP 的代理结果格式](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/ns-winhttp-winhttp_proxy_info)。

- **新旧共用**（「本地服务 → 服务与接入」的「本地服务选项」和下面的「请求避震」）：本地服务状态、请求体上限、请求避震。网关与旧版
  本地协议代理跑在同一个本地服务里，这些设置对两套同时生效；Claude Code 经网关的请求也走请求避震。
- **请求避震**（`protocolProxyAutoRetry*` 六个键，**默认关闭**；2.9.0 移除、之后按 #3336 恢复）：打开后，上游返回所选
  HTTP 状态码、或 200 之后在流里报过载（`server_is_overloaded`、at capacity 等）时，本地代理先退避再对**同一个候选**
  （同一个供应商、同一个 Key、同一个模型）重发，不换 Key、不换供应商，用尽后才把最后一个错误交给 Agent。
  - Responses 流在创建或排队阶段返回 `audio_processing_unavailable` 时，开启请求避震后会在已有预算内向原候选
    退避重试一次。流式和整段缓冲都适用。已产生输出或出现工具调用时直接交回原始错误，避免重复执行。
  - 退避：首次间隔按设置（0–30 秒，最低 250ms），之后翻倍，单次最长 30 秒、一个请求最多等 120 秒；有 Retry-After
    时取它和本次退避里较长的那个，Retry-After 超过 30 秒就不重试（提前重发只会再挨一次）。
  - 与单模型冷却（#3229）配合：网关模式下 429 不在本地重发，交给网关冷却这个模型 / 换候选；每次退避前后都查
    这个 Key 和模型是否已在冷却（多半是别的并发请求刚打进去的）、Key 是否已停用、供应商是否熔断，是就不再重发，
    错误照原样交回网关处理。上游明说额度耗尽或登录失效（402、带 `insufficient_quota` 等提示的 429 / 403、401）不重试。
  - 网关候选里后面还有别的候选时，HTTP 错误不在本地等，交回网关立即换下一个；只有最后一个候选才在本地退避。
    流内过载网关不会换候选，照常本地退避。旧版聚合供应商同理：先换成员，最后一个成员才退避。
  - 与 Codex 原生重试的分工：本地重试发生在 Codex 看到错误之前；用尽后 Codex 还会按自己的 `request_max_retries` /
    `stream_max_retries` 再重试，两层次数相乘。Codex++ 不改 config.toml 里这两项（是用户自己的配置，且只在打开请求避震时
    才有叠加），界面说明里建议打开时把它们保持默认或调低。关掉时上游错误照旧交给 Codex 自己重试或直接报错。
  - 模式：流式（推荐，正文提交前遇到过载由代理重试，「首字提交延迟」内仍可重试）、流式（旧行为）、整段缓冲（收完整段
    再转发，任何时点的过载都能重试，但失去流式）。
  - 请求状态条显示「正在重试 ×N」和上次失败原因，请求日志的 `autoRetries` 记重试次数。拓展可以用
    `gateway.replaces: ["builtin:auto-retry"]` 关掉它，自己在 `gateway.error` 里决定要不要重试。
- **旧版专用**（Codex「旧版代理设置」）：目录外模型映射（接入网关的 Agent 用网关自己的规则：没有的模型改写成主模型）、
  旧版供应商的独立代理。Codex 被网关接管时这页的旧版专用内容隐藏。
- **网关供应商的独立代理**：编辑供应商时的「代理」一栏，存在 gateway.json 的 `proxy` 字段；载入时放进
  `RelayProfile.gateway_proxy`，发请求时只用它（`relay_proxy::proxy_for_relay`），不按 id 查旧版代理表——
  两套的供应商 id 各自独立，按 id 查会误用同名旧版供应商的代理。

## 被别的工具接管

开着网关的 Agent，每次读网关状态时都会检查它的配置还指不指向网关（`gateway/drift.rs`）：
- Codex：`model_provider` 为 openai 时看 `openai_base_url` 是否指向本地代理，否则看该供应商的 `base_url` 是否是 `/gw/codex`；
- Claude Code：`settings.json` 的 `env.ANTHROPIC_BASE_URL` 是否是 `/gw/claude`；
- Grok：`config.toml` 里是否还有 `/gw/grok`。

被改掉时 Agent 卡片不再显示「已接入」，改成「配置被 X 改了，Agent 现在不经过 Codex++」并给「重新接入」；
能按地址或文件名认出 CC Switch（`:15721`、`cc-switch-*`）。窗口回到前台时会静默重读。

## 订阅登录

- **ChatGPT**：在网关里走与 Codex CLI 相同的浏览器 PKCE 登录（本机 1455 端口接回调）。token 只存在 gateway.json，
  凭据带 `codex_plus_gateway` 标记，刷新结果写回网关、不采纳 Codex 的 live 登录——与 Codex 自己的登录是两次独立的登录。
- **ChatGPT API**：OpenAI 给本机开源应用开放的「用 ChatGPT 登录」。首次登录以 `dynamic_agent_client` 注册，回调带回
  OpenAI 签发的 client_id（每个账号各存一份），本机标识 `urn:uuid:` 存在状态目录的 `chatgpt-api-host`。授权范围必须包含
  `chatgpt.tokens.use.direct`，否则账号不符合条件。请求直接发 `api.openai.com/v1/responses`，保留 Agent 自己的指令；
  去掉接口不收的字段（采样参数、`previous_response_id` 等）和 OpenAI 托管工具，`system` 改 `developer`，`store:false`、
  只流式（非流式客户端由网关拼回完整响应）。用量与 ChatGPT 本身共享 5 小时额度，超出时按额度用尽冷却。
  删除供应商时会让 OpenAI 吊销它的 refresh token。与上面的 ChatGPT（Codex 订阅）是两种独立的登录。
- **GitHub Copilot**：GitHub 设备码登录（VS Code Copilot 的 OAuth App），用 GitHub token 换 Copilot 的短期 token
  （约 30 分钟），请求前快过期时自动换新并写回 gateway.json；Chat Completions 协议，带 VS Code Copilot Chat 的请求头。
- **SuperGrok**：auth.x.ai 浏览器 PKCE 登录（Grok CLI 的公开客户端），推理走订阅额度的 `cli-chat-proxy.grok.com/v1`
  （Responses 协议，带 Grok CLI 的客户端标识头，版本号被 xAI 提高时会回 426，需要跟着改）；access token 快过期时用
  refresh token 换新。部分 SuperGrok 账号会被 xAI 的白名单拒绝（403），这时只能用 API Key。
- 账号类凭据都带 `codex_plus_account` / `codex_plus_gateway` 标记，与各 Agent 自己的登录互不影响。
- 不接入：Claude 订阅（Anthropic 条款只允许官方客户端使用订阅凭据，且不做绕过其第三方流量识别的处理）。
- **OpenCode Go / Zen**（预设，用 OpenCode 控制台的 Key；也可在「导入…」里用 `opencode auth login` 保存在
  `~/.local/share/opencode/auth.json` 的 Key）：网关按 models.dev 目录逐个模型选择协议和地址，缺项按模型名推断。
  GPT / Grok / Muse 走 Responses，Claude、MiniMax、部分 Qwen 走 Anthropic。目录标记为 Chat 的 OpenAI 兼容模型
  可以显式选用 Responses。每个请求带 `x-opencode-session`（按对话保持不变，缺了上游回 400）。
  Gemini 模型只走 Google 接口、免费模型只对 OpenCode 自己开放，都不列出。
- **私有接口订阅**（`gateway/subscriptions/`）：Cursor、Kiro、Zed、Command Code、Devin、Factory、
  Gemini Code Assist、Antigravity。每家实现 `Subscription`（登录、刷新、列模型、发对话），在池里是一个普通的
  Chat Completions 供应商：请求前地址指到 helper 的 `/sub/<供应商 id>/v1`，适配入口读 gateway.json 里的凭据、
  快过期时刷新并写回，再按各家协议（protobuf、AWS 事件流、Code Assist、各家 JSON）发出去，答复统一转成
  Chat SSE；失败按状态码回给管道（401 停用到重新登录、429 冷却）。登录方式按家而定：浏览器、验证码、导入本机
  官方客户端的登录、粘贴凭据。Gemini Code Assist 只支持 Standard / Enterprise（需要 Google Cloud 项目 id，
  可在粘贴框里填）。
- **Antigravity** 不直连 Google 接口，也不读、不存 Google 令牌：经官方命令行工具 `agy`（1.5.26 以上）的 ACP 接口
  （`agy acp`）使用本机登录的账号。
  - 登录可以导入 `agy` 里已有的，或让 `agy` 打开浏览器登录；`agy` 同时只有一个账号，重复登录更新同一条供应商。
    以前用 Google 登录直连添加的账号已停用（会导致封号），需要重新登录。
  - `agy` 跑在状态目录的 `antigravity/` 下，和平时用的 `agy` 会话、规则、MCP 配置分开；它自带的读写文件、终端、
    访问网页都用权限规则关掉，模型只能用 Codex 等调用方的工具，沙箱和审批照常生效。自带的联网搜索仍可用。
  - `agy` 有自己的系统提示，Codex、Claude Code 自己的系统提示不会转过去；用户的指令、AGENTS.md 等照转。
  - 同一个工具调用等结果超过约 3 分钟（比如一直没点审批）时，这一轮会重开会话并带上之前的对话，多花一次输入。
- 国内厂商的编码套餐（Qoder、WorkBuddy、ZCode、Xiaomi MiMo 等）不内置。
- 除 ChatGPT API 和 Antigravity 外，以上登录都是冒用官方客户端身份调用未公开的接口，可能随时失效，也有账号被限制的风险。

## OpenCode Go 聚合接入 DeepSeek-V4.1-Flash

在 Codex 的「聚合」模式下使用 `deepseek-v4.1-flash`，可从下面这组设置开始。

| 位置 | 建议 | 对请求的影响 |
|---|---|---|
| 供应商地址与协议 | 使用支持 Responses 的入口，例如 `https://opencode.ai/inference/go/openai/v1`，在供应商设置中选 Responses API | Go 预设默认选 Chat Completions。导入配置中的逐模型协议优先于供应商默认值。 |
| Codex++ 设置 → 会话 | 只勾选「不发送环境信息里的当前时间」 | 减少每轮变化的时间文本。需要准确时间时可在任务里明确给出。保留工作目录、沙箱与审批、应用和协作模式说明。 |
| 供应商 → 请求 | 原生 Responses 下关闭「前缀稳定层」 | 只有在 Codex++ 将请求转为 Chat Completions 时，这一层才会整理历史块和移除图片缩放提示。 |
| 其余高级兼容选项 | 纯标准协议、搜索历史压缩兼容、本地压缩缓存复用、保留外部目录的 Lite 声明、严格 Responses 推理历史兼容、移除托管生图工具均先关闭 | 遇到对应的协议或工具兼容问题时，逐项开启并复测。 |
| 模型配置 → 元数据 | 保留「匹配：DeepSeek」的内置值 | 原样保存沿用内置模板。清空并保存会撤销自定义覆盖，生成目录时仍可匹配到内置指令。 |

`base_instructions` 是兼容字段，`model_messages.instructions_template` 是指令模板。用本机 Codex CLI 和模拟 Responses 上游验证时，
内置条目的两段文字相同，请求的 `input` 里只有一份开发者指令。把两段文字设成不同内容后，请求采用了指令模板。
最终内容取决于 Codex 版本和实际生效的模型目录。发送的指令占用上下文，固定前缀可以参与缓存，命中的 Token 仍占窗口。

保存供应商并应用后，新建一条本地 Codex 会话。在「用量 → 请求」检查实际的**上游**路径。
带有 [#3933 修复](https://github.com/BigPizzaV3/CodexPlusPlus/commit/2095c5b66) 的版本会保留选定的 `/responses`。
如果仍是 `/chat/completions`，先核对运行版本、实际命中的供应商和逐模型协议。再在同一会话中连续发送几轮消息，
比较输入 Token 和缓存读取量。上游的缓存策略及其回传的计数也会影响观察结果。

## 限制

- 网关只在 Codex++ 运行时可用。可在「本地网关 → 网关」标签打开「退出时恢复直连」。
- 上游是 OpenAI 协议时，Anthropic 独有能力会有损失：`cache_control` 被忽略、
  服务端工具（web_search 等）只有原生 Responses 上游支持、PDF 附件取决于上游、
  思考块签名由网关隧道保存（`cpxgw1.` 前缀），换回 Anthropic 上游时会被剔除。
- ChatGPT 订阅作为 Claude Code 的上游依赖官方后端对请求的限制，需自行评估。

## 代码位置

| 模块 | 说明 |
|---|---|
| `crates/codex-plus-core/src/gateway/` | 网关全部逻辑 |
| `protocol_proxy.rs` 的 `ForcedRelay` | 让代理只发往网关指定的上游 |
| `launcher.rs` 的 `SseSink` / `ProxyOpener` | 复用 Responses 归一化链路 |
| `apps/codex-plus-manager/src-tauri/src/gateway_commands.rs` | 管理器命令 |
| `apps/codex-plus-manager/src/GatewayPage.tsx` | 「本地网关」页 |

测试：`tests/gateway_e2e.rs`（真实 helper + 模拟上游）、`tests/gateway_apply.rs`、
`tests/gateway_forced_relay.rs`，以及各模块内单元测试。

### 在管理器里打开 Skydive（#3869）

在 macOS 或 Windows 的管理器中进入「供应商」，找到 Skydive。点「检查安装」只检查系统和本机安装位置，不启动桌面端，也不判断账号资格。找不到桌面端、安装缺少组件和目录读取受限会分别提示。旧版 Codex 与新版 ChatGPT 同时安装时，若原路径缺少 Skydive，可另点「打开另一版本」临时使用含组件的安装，原启动路径保留。

点「打开 Skydive」后由 ChatGPT 处理请求。初次使用请在官方窗口完成设置。管理器不会申请屏幕、麦克风或辅助功能权限。macOS 用户也可从下方的「设置 Computer Use」进入独立的工具接入页，让支持工具调用的第三方模型通过客户端使用电脑操作。进入设置不会自动授权或开启控制。
Skydive 属于 ChatGPT 桌面功能，不能通过模型同步或中转 Key 开通。Mac 需要 macOS 26 或更高版本。
如果没有窗口，请确认安装的是新版 ChatGPT，检查应用路径、登录身份和工作区权限。
支持范围见 [OpenAI 使用说明](https://help.openai.com/en/articles/20001745-using-skydive-on-mac-and-windows)。

### DeepSeek 回复里的思考标签（#3870）

原生 Responses（含 WebSocket）即使使用模型别名，也会识别助手消息开头连续成对的
`<think>…</think>`，Chat Completions 兼容转换也支持多段与工具边界。
思考进入独立 reasoning 项，普通正文仍可边生成边显示。正文中的同名标签、缩进或围栏代码、工具参数保持原样。
为避免大段未闭合文本占满内存，探测限制在前缀 4 MiB、256 段之内。
仅收到推理、断流、单独的 `[DONE]` 都不能代替原生 Responses 的完整成功事件。

### 自定义直连供应商保留桌面登录（#3716、#3852）

如果已经在桌面端登录 ChatGPT，管理器的「供应商 → Codex 登录身份」会列出已保存账号。
未收录的真实账号可选择「保存并使用当前 ChatGPT 登录」，点击「应用」才保存到本机，并保留现有中转 Key。
若桌面登录在确认期间变化，请刷新后重新选择。仅有 API Key、虚拟账号或无法识别的登录不提供此选项。
直连供应商须自带请求凭据。聚合模式下旧版写入的真实账号元数据缺失时，可选择「修复登录标记」。
应用后退出所有 Codex 实例并重新启动。Dot 等云端能力仍受官方账号、工作区权限和云会话设置限制。

### 反复要求登录与切换聚合后续聊（#3975）

旧版 Codex Live Token Cost（已确认 0.7.9）刷新用量时会把模拟账号写进桌面端的登录缓存。
Codex++ 加载该脚本时会跳过这次写入，保留用量统计。请完全退出 Codex 后从管理器重新启动，让桌面端重新读取登录状态。
仍在使用旧版管理器时，可以先停用该拓展，再重启 Codex。

如果官方登录时建立的本地会话在切换聚合后提示供应商不一致，可在管理器「会话 → Codex → 修复与维护」
开启「切换供应商时同步会话归属」并重启 Codex。启动时只同步未压缩的会话。
如果会话包含压缩分片，退出 Codex 后在同一面板运行「修复历史会话」即可全量同步。
仅需查看原会话时，可切回原供应商打开。

### 登录 ChatGPT 后用聚合模型新建对话（#3947）

ChatGPT 的 Work 新对话可能只列出云端模型。已应用「聚合」并使用账号登录时，在管理器的「连接与供应商 → Codex 登录身份」下，
找到「本地 Codex 对话」，点「选择项目并新建」。选定目录后，在 Codex 的本地项目对话里选择供应商、模型组和该模型支持的思考强度。
如果目录超过 100 条且在菜单里搜不到某个组，请检查 Codex++ 的「模型白名单解锁」是否开启。部分客户端只请求首页，需要此功能补齐后续模型。

### 为原生模型 ID 固定账号（#3974）

在「连接与供应商 → 聚合 → 原生模型 ID」点「配置」，选择模型，再选供应商或登录账号。
例如，指定某个 ChatGPT 账号接收 `gpt-6.3-astra` 后，主对话和本地子代理都能使用这个原生 ID，
目录也保留 `chatgpt/gpt-6.3-astra`、`openapi/gpt-6.3-astra` 等带前缀的入口。
原生 ID 的窗口、思考档位和工具能力取自选定供应商的模型资料。

这项选择独立于「多家自动切换」。登录账号只用指定的那一个，API 供应商沿用本家的 Key 分配。
目标被停用、移出 Codex 或失去模型权限时，请求会报错。重新选择可更换目标，点「移除」恢复原路由策略。

保存时会刷新已接入的本地模型目录并通知运行中的 Codex 页面。若已打开的子代理仍提示 `Unknown model`，
请重启 Codex 或使用同一目录的 app-server。使用独立模型目录的客户端需要在各自的运行时确认支持情况。

### 配置的压缩阈值与实际触发时机（#3960）

模型窗口填 `288K`、自动压缩填 `90%` 时，编辑器预览和目录中的阈值都是 259,200 tokens。Codex 在下一轮开始时还会计算新消息的占用，
所以上一轮显示的用量略低于阈值时也可能触发压缩。

- 若长推理对话在 165K 左右就压缩，Codex 可能额外估算了历史推理的占用。请求经本地代理时，可在管理器「会话 → Codex → 修复与维护」
  开启「按上报用量判断压缩（实验）」。默认关闭，开启后从下一次代理响应起生效。旧会话在收到这次响应前仍可能按原来的估算压缩。
- 若每次回复结束就压缩，请另查 Codex++ 设置里的「回合结束后压缩」。例如，288K 窗口的 55% 是 158,400 tokens，165K 已超过该值。

### 临时停用单个 API Key 与一键恢复（#3972）

在共享供应商详情的「Key」列表（以及 Codex 内注入的供应商详情页）里，每个 Key 行都提供「临时停用 / 重新启用」按钮：

- **仅保存在内存中**：临时停用不改动已保存的 Key 配置，重启 Codex++ 后自动恢复，界面会明确标注「临时停用」。
- **立即生效**：停用后该 Key 不再参与 Key 选择与重试，绑定到它的会话粘性会同步解除，请求立刻交给同供应商下其他可用 Key（或同模型组中的下一家）。
- **一键恢复**：单家供应商可点「重置」恢复，也可以在「本地服务 → 选项」中的「Key 运行状态」一行点「恢复全部 Key」，一次性清除所有供应商的临时停用、冷却与熔断状态。

### VLM 图片预处理协议感知与复用供应商（#3973）

内置 VLM 图片预处理支持按需选择协议（`chatCompletions`、`anthropicMessages`、`responses`）、图片编码方式（`auto`、`dataUrl`、`base64`、`httpUrl`）以及直接复用已配置供应商（`vlmProviderId`），并在失败时区分「上游拒绝图片编码/格式」与「模型不支持图片输入」。详见 [VLM 图片预处理与多协议支持](vlm-image-preprocessing.md)。
