  /**
   * 内置拓展「Feature Lab」。
   *
   * 汇总 Codex Desktop（26.1201 / app-server 0.174+）四个维度的底层能力控制：
   *   1. Codex 实验开关：全量 experimentalFeature/list + 写 features.<name> + 回读校验。
   *   2. Statsig 开关：已知客户端/本地能力开关清单、逐项覆盖、一键解锁预设与查询记录器。
   *   3. 客户端隐藏设置：读写 electron-persisted-atom-state（含 ultra/persistent 推理档位、
   *      LSP 代码导航、Toys 频谱/彩带、Worktree 清理、LaTeX 自动编译、内置浏览器高级项）
   *      及 Mini / 刘海浮窗（avatar-overlay-open / close / hide）实时控制。
   *   4. 内置插件套件：管理随包内置的 openai-bundled 插件（Record & Replay、Computer History、
   *      Visualize、LaTeX、Deep Research、内置浏览器、Chrome、Computer Use、Plan、Messages、
   *      Codex App Tools），支持一键解锁前置 Statsig + feature 开关并触发主进程重载。
   */
  const codexPlusFeatureLabStageMeta = {
    stable: { label: "稳定", tone: "stable", order: 0 },
    beta: { label: "Beta", tone: "beta", order: 1 },
    underDevelopment: { label: "开发中", tone: "dev", order: 2 },
    deprecated: { label: "已弃用", tone: "deprecated", order: 3 },
    removed: { label: "已移除", tone: "removed", order: 4 },
  };
  const codexPlusFeatureLabStageOrder = ["stable", "beta", "underDevelopment", "deprecated", "removed"];
  const codexPlusFeatureLabRiskyStages = new Set(["underDevelopment", "deprecated", "removed"]);
  const codexPlusFeatureLabNamePattern = /^[A-Za-z][A-Za-z0-9_]*$/;

  /**
   * Codex 应用启动时经 experimentalFeature/enablement/set 或 defaultEnableFeatures 推送的 feature
   * （同步自 26.1201 应用包 lx63 / x9i8 推送清单）。
   * 推送值来自 Statsig，只改 app-server 进程内的默认；config.toml 里写了 features.<name> 的以 config 为准。
   */
  const codexPlusFeatureLabPushedByApp = new Set([
    "api_key_cyber_access_programs",
    "api_key_model_discovery",
    "apps",
    "auth_elicitation",
    "background_paginated_rollout_migration",
    "codex_apps_mcp_2026_07_28",
    "codex_git_commit",
    "code_mode_buffered_exec",
    "code_mode_interrupt",
    "code_mode_mcp_result_dedup",
    "collaboration_modes",
    "compact_filesystem_context",
    "compaction_image_budget",
    "concurrent_reasoning_summaries",
    "daybreak_program_propagation",
    "deferred_tool_world_state",
    "enable_mcp_apps",
    "executed_tool_call_metadata",
    "guardian_approval",
    "guardian_native_multi_agent_history",
    "guardian_reuse_parent_compaction",
    "image_detail_original",
    "image_generation",
    "incremental_tools",
    "instant_interrupt",
    "item_ids",
    "local_work_search_mcp",
    "mcp_2026_07_28",
    "mcp_connection_sharing",
    "mcp_lazy_stdio_startup",
    "mcp_shared_repl_cwd",
    "memories",
    "mentions_v2",
    "output_token_replay",
    "plugins",
    "reasoning_effort_override",
    "recommended_plugins",
    "remote_control",
    "remote_models",
    "remote_plugin",
    "request_rule",
    "responses_websockets_v2",
    "shell_snapshot",
    "shell_snapshot_v2",
    "skill_catalog_deltas",
    "standalone_web_search",
    "tool_call_mcp_elicitation",
    "tool_search_always_defer_mcp_tools",
    "tool_suggest",
    "unified_exec",
    "windows_sandbox_service",
    "write_stdin_approval",
    "writing_blocks",
  ]);

  /** 被 Codex 启动时推送的 feature 的提示；不在白名单里返回空串。 */
  function codexPlusFeatureLabPushNote(name) {
    if (!codexPlusFeatureLabPushedByApp.has(name)) return "";
    if (name === "memories") {
      return "Codex 启动时总是把它推成关闭；要开必须在这里写入（写进 config.toml 的值优先）。";
    }
    return "Codex 启动时会按远程开关推送默认值，没写过时以推送为准；在这里写入后以 config.toml 为准。";
  }

  /**
   * 内置说明表（同步自 codex-cli 0.174.0-alpha.17 / ChatGPT.app 26.1201）。
   *
   * `experimentalFeature/list` 只给极少数 feature 带 displayName / description，
   * 其余在界面上只有裸英文 key。这里按 key 补中文标题与说明，服务端下发了描述时以服务端为准。
   */
  const codexPlusFeatureLabCatalog = {
    // —— 模型与工具调用 ——
    code_mode: { title: "Code mode", description: "让模型写一段 JS 编排多次工具调用，而不是一次只发一个工具调用。宿主进程 codex-code-mode-host 已随应用提供。" },
    code_mode_only: { title: "Code mode（仅此模式）", description: "只保留 code mode，不再暴露逐个工具调用。需先开 code_mode。" },
    code_mode_only_strict_3p_tools: { title: "Code mode 严格约束第三方工具", description: "第三方 MCP 工具也必须在 code mode 内调用。" },
    code_mode_host: { title: "Code mode 独立宿主", description: "使用随应用自带的 codex-code-mode-host 独立进程运行 Code mode。" },
    code_mode_host_output_truncation: { title: "Code mode 输出截断保护", description: "限制 Code mode 宿主返回的单次输出体积，避免撑爆上下文。" },
    code_mode_interrupt: { title: "Code mode 支持中断", description: "允许在 Code mode 脚本执行中途即时打断。" },
    code_mode_buffered_exec: { title: "Code mode 缓冲执行", description: "对 Code mode 内的命令输出做缓冲批处理。" },
    code_mode_all_tools_schema: { title: "Code mode 暴露全部工具 Schema", description: "在 Code mode 中向模型下发完整工具参数 Schema。" },
    code_mode_mcp_result_dedup: { title: "Code mode MCP 结果去重", description: "对 Code mode 中重复的 MCP 工具返回做去重，省 token。" },
    code_mode_prewarm: { title: "Code mode 预热", description: "提前启动 code mode 宿主，减少首次调用的等待。" },
    code_mode_tool_search: { title: "Code mode 工具检索", description: "工具多时先检索再调用，压缩提示词里的工具清单。" },
    deferred_executor: { title: "延迟执行器", description: "把工具执行推迟到批次末尾统一调度。" },
    deferred_tool_world_state: { title: "延迟工具的世界状态", description: "延迟执行的工具按同一份环境快照运行。" },
    tool_search: { title: "工具检索", description: "工具数量超过阈值时改为按需检索，而不是全部塞进上下文。" },
    tool_search_always_defer_mcp_tools: { title: "MCP 工具一律延迟暴露", description: "MCP 工具不预先注入，始终走检索。" },
    search_tool: { title: "搜索工具", description: "独立的搜索工具入口（removed 阶段，写入不一定生效，见面板提示）。" },
    standalone_web_search: { title: "独立网页搜索", description: "网页搜索作为独立能力，不依附于特定工具面。" },
    web_search_cached: { title: "网页搜索走缓存", description: "搜索引擎结果优先命中缓存，省流量、更快。" },
    web_search_request: { title: "网页搜索请求开关", description: "允许模型主动发起网页搜索请求。" },
    web_search_indexed_default: { title: "网页搜索默认走索引", description: "网页搜索默认优先查询索引源而非实时抓取。" },
    unified_exec: { title: "统一 exec 工具", description: "把命令执行收敛到一个工具里。" },
    unified_exec_tty: { title: "统一 exec 支持 TTY", description: "统一 exec 工具可开交互式终端。" },
    shell_tool: { title: "shell 工具", description: "内置 shell 命令工具。" },
    sleep_tool: { title: "sleep 工具", description: "允许模型主动等待一小段时间再继续。" },
    view_image: { title: "看图工具", description: "内置读取图片的工具。" },
    apply_patch_streaming_events: { title: "补丁流式事件", description: "应用代码补丁时边执行边推送流式进度事件。" },
    cwd_relative_turn_diffs: { title: "按工作目录相对路径输出 Diff", description: "每轮代码变更 Diff 按当前工作目录相对路径整理。" },
    executed_tool_call_metadata: { title: "记录已执行工具元数据", description: "在工具结果中附带执行耗时与来源元数据。" },
    untrusted_as_tool_output: { title: "不可信内容隔离为工具输出", description: "外部抓取或不可信文本按工具输出边界封装，降低提示注入风险。" },
    item_ids: { title: "给条目分配 id", description: "会话条目带稳定 id，便于撤销、去重与前端定位。" },
    content_item_kinds: { title: "条目类型细分", description: "内容条目区分更多类型，前端可按类型渲染。" },
    incremental_tools: { title: "增量工具流", description: "工具清单与结果按增量下发，减少整包重传。" },
    incremental_exec_tools: { title: "增量 exec 工具", description: "执行类工具的增量下发。" },
    instant_interrupt: { title: "立即中断", description: "中断指令不排队，立刻打断正在进行的回合。" },
    interrupt_on_cancel: { title: "取消即中断", description: "取消请求直接触发中断，不再等当前步骤跑完。" },

    // —— 多代理 / 子代理 ——
    multi_agent: { title: "多代理", description: "主会话可以派生子代理并行干活。" },
    multi_agent_v2: { title: "多代理 v2", description: "新版多代理编排。" },
    multi_agent_v2_dynamic_tools: { title: "多代理 v2 动态工具", description: "多代理 v2 支持按子任务动态装配工具集。" },
    multi_agent_mode: { title: "多代理模式", description: "多代理的回合模式切换。" },
    enable_fanout: { title: "扇出", description: "一次任务扇出到多个代理。" },
    agent_message_board: { title: "代理留言板", description: "多个代理之间通过留言板交换消息。" },
    agent_message_board_mcp: { title: "代理留言板（MCP）", description: "把留言板以 MCP 工具的形式暴露给代理。" },
    wake_on_agent_messages: { title: "有消息即唤醒", description: "代理收到消息时唤醒休眠中的会话。" },
    defer_mailbox_preemption: { title: "延迟邮箱抢占", description: "子代理邮箱消息不立刻打断正在进行的步骤。" },
    send_message_to_user_async: { title: "异步给用户发消息", description: "代理可在回合之外主动给用户发消息。" },
    subagent_default_context_limits: { title: "子代理默认上下文上限", description: "给子代理设置默认的上下文窗口上限。" },
    subagent_thread_environments: { title: "子代理独立环境", description: "每个子代理拥有自己的运行环境。" },
    runtime_agent_instances: { title: "代理运行实例", description: "按实例管理运行中的代理。" },
    use_agent_identity: { title: "启用代理独立身份", description: "为代理分配独立身份上下文以便追踪权限与来源。" },

    // —— 记忆 / 上下文 / 压缩 ——
    memories: { title: "记忆", description: "跨会话记忆：会话结束后提炼要点，下次带回来。" },
    external_agent_memory_import: { title: "导入外部 Agent 的记忆", description: "把别的 Agent（如 Claude Code）的记忆导进来。" },
    context_management: { title: "上下文管理", description: "按策略主动整理上下文，而不是只在超限时压缩。" },
    compact_filesystem_context: { title: "精简文件系统上下文", description: "自动压缩上下文中冗长的目录树与文件列表。" },
    current_time_reminder: { title: "当前时间提醒", description: "在上下文里注入当前时间提示，避免模型日期漂移。" },
    utc_environment_date: { title: "环境日期统一用 UTC", description: "环境日期提示统一使用 UTC 时区，减少缓存失效。" },
    restored_history_prewarm: { title: "恢复历史会话预热", description: "打开历史会话时提前预热上下文与缓存，降低首轮等待。" },
    token_budget: { title: "token 预算", description: "给回合设定 token 预算，超出时按预算策略处理。" },
    rollout_budget: { title: "rollout 预算", description: "限制整段会话轨迹的预算。" },
    async_compaction: { title: "异步压缩", description: "长上下文压缩不阻塞下一轮，边压边跑。" },
    async_compaction_root_only: { title: "异步压缩仅根会话", description: "只有根会话做异步压缩，子会话不单独压。" },
    compaction_image_budget: { title: "压缩时保留图片预算", description: "压缩时给图片留出额度，避免图片被清空。" },
    remote_compaction_v2: { title: "远程压缩 v2", description: "压缩放到服务端做的新版实现。" },
    transcript_v2: { title: "会话记录 v2", description: "新版会话记录格式。" },
    local_thread_store_compression: { title: "本地会话库压缩", description: "压缩本地会话存储，长期使用后体积不至于失控。" },
    local_thread_store_shared_compression: { title: "本地会话库共享压缩", description: "多实例共享同一份压缩后的会话库。" },
    background_paginated_rollout_migration: { title: "后台分页迁移会话记录", description: "在后台分批迁移旧格式 rollout，避免启动卡顿。" },
    model_catalog_in_context: { title: "模型目录进上下文", description: "把模型目录随上下文一起下发，模型按目录选型。" },
    step_model_switching: { title: "按步骤切模型", description: "同一回合里按步骤切换模型。" },
    reasoning_effort_override: { title: "覆盖推理强度", description: "允许按会话覆盖默认推理强度。" },
    suppress_model_change_announcements: { title: "屏蔽模型切换提示", description: "切换模型时不再在会话中插入模型变更公告。" },

    // —— 网络、守护进程与凭据 ——
    daemon_auto_start: { title: "本地守护进程自动启动", description: "自动拉起本地 Codex 常驻守护进程（daemon），加快客户端连接。" },
    daemon_updates: { title: "守护进程自动更新", description: "版本升级时自动同步更新本地守护进程。" },
    bedrock_setup_wizard: { title: "Bedrock 配置向导", description: "启用 AWS Bedrock 供应商原生接入向导。" },
    gcp_setup_wizard: { title: "GCP 配置向导", description: "启用 Google Cloud / Vertex AI 原生接入向导。" },
    gateway_setup_wizard: { title: "Gateway 配置向导", description: "启用自定义网关 OAuth 原生接入向导。" },
    network_proxy: { title: "网络代理限制", description: "对已开放网络的沙箱会话施加代理限制。" },
    respect_system_proxy: { title: "跟随系统代理", description: "Codex 请求使用 macOS / Windows 的系统代理设置。" },
    system_proxy_fallback: { title: "系统代理回退", description: "系统代理不可用时回退到直连或环境变量。" },
    enable_request_compression: { title: "请求压缩", description: "上行请求体压缩，弱网下更省带宽。" },
    unbounded_connection_retries: { title: "无限重连", description: "连接断开时不再限制重试次数。" },
    credential_masking: { title: "凭据打码", description: "日志与界面里的密钥自动打码。" },
    secret_auth_storage: { title: "密钥库存储", description: "密钥改存系统密钥库，而不是明文配置文件。" },
    cli_resume_account_check: { title: "CLI 恢复会话校验账号", description: "CLI 恢复历史会话前检查当前登录账号是否一致。" },

    // —— 权限与审批 ——
    guardian_approval: { title: "替我审批", description: "越界操作交给审批助手判断，只在检测到风险时才问你。" },
    guardian_include_additional_context: { title: "审批时附带更多上下文", description: "审批助手能看到更多会话上下文再作判断。" },
    guardian_reuse_parent_compaction: { title: "审批复用父会话压缩", description: "审批助手复用父会话的压缩结果，省 token。" },
    guardian_conversation_history_tools: { title: "审批助手可查对话历史", description: "审批助手可按需查阅历史工具调用记录辅助判断。" },
    guardian_denial_reconsideration: { title: "审批拒绝后可复议", description: "允许模型补充理由让审批助手重新评估被拒操作。" },
    guardian_native_multi_agent_history: { title: "审批读取多代理历史", description: "审批助手可直接读取原生多代理子会话上下文。" },
    guardian_nested_approval_context: { title: "嵌套审批上下文", description: "子任务触发审批时携带外层调用链上下文。" },
    guardian_root_handoff_context: { title: "审批附带根任务交接上下文", description: "跨会话交接后仍向审批助手传递根会话目标。" },
    guardian_trust_orchestrator_connectors: { title: "审批信任编排器连接器", description: "审批助手放行来自受信任编排器的内置连接器调用。" },
    guardianv2: { title: "审批助手 v2", description: "新版审批助手。" },
    guardianv2_decisions_comparison: { title: "审批决策对比", description: "对比新旧审批助手的判断，用于调优。" },
    guardianv3: { title: "审批助手 v3", description: "实验中的审批助手第三代实现。" },
    exec_permission_approvals: { title: "命令执行走审批", description: "命令执行前先走权限审批流程。" },
    request_permissions_tool: { title: "权限申请工具", description: "模型可主动申请额外权限的工具。" },
    write_stdin_approval: { title: "写 stdin 需审批", description: "向运行中的进程写输入需要审批。" },

    // —— 会话、TUI 与界面 ——
    tui_extensions_statusline: { title: "TUI 自定义状态栏", description: "在 TUI 中支持 /statusline 自定义底部状态栏（Beta，需重启 TUI）。" },
    tui_workspace: { title: "TUI 工作区模式", description: "在 TUI 中启用完整工作区视图与项目导航。" },
    tui_multi_backend: { title: "TUI 多后端切换", description: "允许 TUI 同时连接并切换多个后端实例。" },
    terminal_visualization_instructions: { title: "终端可视化提示指令", description: "引导模型在输出中使用更清晰的终端排版与可视化结构。" },
    goals: { title: "会话目标", description: "给会话设置长期目标，配合预算与提醒。" },
    hooks: { title: "Hooks", description: "在工具调用、会话开始结束等节点挂脚本。" },
    worktrees: { title: "Worktree", description: "为会话创建独立 git worktree。" },
    undo: { title: "撤销", description: "撤销上一步操作。" },
    steer: { title: "运行中纠偏", description: "会话运行中改方向，不打断当前回合。" },
    chronicle: { title: "Computer history", description: "按应用与网站记录活动，供记忆与技能生成使用（可设排除名单）。" },
    artifact: { title: "Artifact", description: "生成可预览、可导出的文档 / 表格 / 幻灯片。" },
    image_generation: { title: "生成图片", description: "模型直接出图。" },
    defer_image_generation: { title: "延迟生图工具暴露", description: "生图工具按需检索加载，不默认塞进工具列表。" },
    image_generation_animation: { title: "图片生成动画", description: "生成过程的动态预览。" },
    image_resize_notice: { title: "图片缩放提示", description: "图片被缩放时告知模型。" },
    resize_all_images: { title: "统一缩放图片", description: "所有图片按统一规则缩放。" },
    safe_image_decoder: { title: "安全图片解码器", description: "使用更严格隔离的图片解码管线处理用户与工具图片。" },
    unified_image_budget: { title: "统一图片预算", description: "图片共用一份额度。" },
    file_backed_tool_audio: { title: "文件型工具音频传递", description: "工具产出的音频通过本地临时文件传递而非内联 base64。" },
    realtime_frames_local: { title: "本地实时帧采集", description: "在本地实时语音/视觉会话中推送本地画面帧。" },
    mentions_v2: { title: "提及 v2", description: "输入框 @ 提及文件/会话的新版实现。" },
    skill_search: { title: "技能检索", description: "技能多时按需检索。" },
    skill_catalog_deltas: { title: "技能目录增量", description: "技能清单按增量下发。" },
    skill_mcp_dependency_install: { title: "自动装技能依赖", description: "技能声明了 MCP 依赖时自动安装。" },
    skip_host_skill_discovery: { title: "跳过宿主技能扫描", description: "不扫描宿主机全局技能目录，加快启动或隔离环境。" },
    plugins: { title: "插件", description: "插件系统。" },
    plugin_sharing: { title: "插件分享", description: "把插件分享给他人（plugin/share/*）。" },
    plugin_hooks: { title: "插件 hooks", description: "插件可以挂 hooks。" },
    recommended_plugins: { title: "推荐插件", description: "在界面里推荐插件。" },
    remote_plugin: { title: "远程插件", description: "从远端目录加载插件。" },
    apps: { title: "连接器", description: "ChatGPT 侧的连接器（Gmail、Drive 等）。" },
    enable_mcp_apps: { title: "启用 MCP Apps", description: "允许 MCP 服务提供内嵌交互式 App 界面。" },
    apps_early_resource_discovery: { title: "连接器资源提前发现", description: "会话启动阶段提前发现连接器暴露的资源清单。" },
    catalog_apps_instructions: { title: "连接器目录使用指令", description: "在系统提示中注入已安装连接器的使用指引。" },
    connector_tool_result_passthrough: { title: "连接器结果透传", description: "连接器工具返回结果直接透传给模型，减少二次包装。" },
    in_app_browser: { title: "应用内浏览器", description: "内置浏览器面板。" },
    in_app_chat: { title: "应用内对话", description: "应用内嵌的对话视图。" },
    in_app_voice: { title: "应用内语音", description: "语音通话界面。" },
    in_app_dictation: { title: "应用内听写", description: "按住说话的语音转文字。" },
    in_app_local_automation: { title: "本地定时任务", description: "在本机按计划起会话。" },
    in_app_updates: { title: "应用内更新", description: "应用内检查并安装更新。" },
    computer_use: { title: "电脑操控", description: "让模型操作本机界面。" },
    browser_use: { title: "浏览器操控", description: "让模型驱动浏览器。" },
    browser_use_full_cdp_access: { title: "浏览器完整 CDP 权限", description: "允许走完整 CDP 协议控制浏览器。" },
    browser_use_external: { title: "外部浏览器", description: "操控本机已安装的 Chrome 等外部浏览器。" },
    browser_annotation_api: { title: "浏览器标注 API", description: "在页面上圈选批注并回传给模型。" },
    realtime_conversation: { title: "实时语音对话", description: "走 Realtime 后端的语音对话，需要官方登录。" },

    // —— 环境与沙箱 ——
    terminal_resize_reflow: { title: "终端缩放重排", description: "窗口尺寸变化时终端输出重新折行。" },
    shell_snapshot: { title: "shell 快照", description: "会话开始前给 shell 环境拍快照，加速后续命令。" },
    shell_snapshot_v2: { title: "shell 快照 v2", description: "新版 shell 快照实现。" },
    shell_zsh_fork: { title: "zsh fork 优化", description: "用 fork 方式起 zsh，减少启动开销。" },
    unified_exec_zsh_fork: { title: "统一 exec 用 zsh fork", description: "统一 exec 也走 zsh fork。" },
    login_shell_package_path: { title: "保留登录 shell 的工具", description: "登录 shell 重置 PATH 时仍保留 ripgrep 等内置工具。" },
    powershell_shell_version: { title: "检测 PowerShell 版本", description: "Windows 上精准探测 PowerShell 版本以适配命令语法。" },
    use_linux_sandbox_bwrap: { title: "Linux 用 bwrap 沙箱", description: "Linux 上改用 bubblewrap 做沙箱。" },
    use_legacy_landlock: { title: "旧版 Landlock", description: "回退旧的 Landlock 沙箱实现。" },
    windows_sandbox_service: { title: "Windows 沙箱服务", description: "Windows 上的沙箱服务。" },
    psp: { title: "PSP", description: "实验中的权限策略包。" },
    workspace_dependencies: { title: "工作区依赖", description: "按工作区解析与安装依赖。" },
    workspace_owner_usage_nudge: { title: "工作区用量提醒", description: "接近配额时提示工作区管理员。" },
    multi_env_copy_file: { title: "跨环境复制文件", description: "在多个运行环境之间复制文件。" },
    per_environment_context: { title: "按环境隔离上下文", description: "每个运行环境独立维护自己的环境描述上下文。" },
    stable_environment_tools: { title: "稳定的环境工具", description: "环境相关工具使用稳定实现。" },
    executor_capability_discovery: { title: "执行器能力探测", description: "动态探测当前运行环境支持的工具与能力。" },
    executor_capability_discovery_v2: { title: "执行器能力探测 v2", description: "新版执行器能力探测协议。" },

    // —— 性能与诊断 ——
    fast_mode: { title: "Fast 模式", description: "优先速度的模型与服务档位。" },
    ultrafast_mode: { title: "Ultrafast 模式", description: "更激进的提速档位。" },
    prevent_idle_sleep: { title: "运行时不休眠", description: "Codex 跑任务时让电脑不进入睡眠。" },
    analytics_plan_history: { title: "额度历史", description: "在 /analytics 里看五小时与每周额度历史。" },
    critical_path_timing: { title: "关键路径计时", description: "记录启动与回合各阶段的耗时。" },
    runtime_metrics: { title: "运行时指标", description: "采集运行时性能指标。" },
    concurrent_reasoning_summaries: { title: "并发推理摘要", description: "多段推理摘要并行生成。" },
    output_token_replay: { title: "输出 token 回放", description: "记录输出 token 便于回放与排查。" },
    app_server_websocket_compression: { title: "app-server 帧压缩", description: "app-server 的 WebSocket 帧压缩。" },
    omit_app_server_notification_media: { title: "通知里不带媒体", description: "通知消息省略图片等大字段。" },
    omit_skill_descriptions: { title: "省略技能描述", description: "下发技能清单时不带描述，省 token。" },
    statsig_gates: { title: "CLI 侧 Statsig 开关", description: "在 app-server / CLI 侧读取 Statsig 开关评估。" },

    // —— 会话组织与 MCP ——
    personality: { title: "人格", description: "给助手设定人格风格。" },
    collaboration_modes: { title: "协作模式", description: "Plan 等协作模式。" },
    default_mode_request_user_input: { title: "默认模式可主动提问", description: "非 Plan 模式下也能主动向你提问。" },
    prediction_preserve_parent_tools: { title: "预测保留父会话工具", description: "生成下一条预测时沿用父会话的工具集。" },
    retain_client_tool_outputs: { title: "保留客户端工具输出", description: "客户端工具的输出保留在上下文里。" },
    retain_client_developer_messages: { title: "保留开发者消息", description: "保留开发者角色消息不被裁剪。" },
    tool_suggest: { title: "工具建议", description: "根据当前任务建议可用的工具。" },
    tool_call_mcp_elicitation: { title: "工具调用触发追问", description: "MCP 工具可在调用中向你追问。" },
    mcp_connection_sharing: { title: "共享 MCP 连接", description: "多个会话共用同一条 MCP 连接。" },
    mcp_shared_repl_cwd: { title: "MCP 共享 REPL 工作目录", description: "让共享 MCP REPL 跟随当前会话工作目录。" },
    mcp_tool_list_changed: { title: "响应 MCP 工具列表变更", description: "MCP 服务动态增删工具时即时刷新工具清单。" },
    multi_environment_mcp: { title: "多环境 MCP 支持", description: "允许按不同运行环境分别挂载与路由 MCP 服务。" },
    non_prefixed_mcp_tool_names: { title: "无前缀 MCP 工具名", description: "不强行给 MCP 工具名加服务器前缀，工具调用更简洁。" },
    mcp_lazy_stdio_startup: { title: "MCP 懒启动", description: "stdio 型 MCP 按需启动，不占启动时间。" },
    mcp_oauth_refresh_coordination: { title: "MCP OAuth 刷新协调", description: "多进程协调 MCP 的 OAuth 刷新，避免互相顶掉。" },
    auth_elicitation: { title: "鉴权追问", description: "需要重新登录时在会话里直接追问。" },
    api_key_model_discovery: { title: "API Key 模式发现模型", description: "纯 API Key 也能从上游拉模型清单。" },
  };

  /** 推理强度全部原生档位（26.1201 enabled-reasoning-efforts 默认列表）。 */
  const codexPlusFeatureLabReasoningEfforts = [
    { id: "low", label: "Low" },
    { id: "medium", label: "Medium" },
    { id: "high", label: "High" },
    { id: "xhigh", label: "XHigh" },
    { id: "ultra", label: "Ultra" },
    { id: "persistent", label: "Persistent" },
  ];

  /**
   * 26.1201 实测确认的高价值客户端隐藏设置（persisted-atom，写 electron-persisted-atom-state）。
   * 优先通过宿主服务 applicationState.updatePersistedAtom 热写入，即时同步到所有窗口并落盘；
   * 旧版回退 persisted-atom-update 桥接消息，兜底读改写 electron-persisted-atom-state。
   */
  const codexPlusFeatureLabHiddenSettingSpecs = [
    // —— 模型与推理 ——
    {
      group: "模型与推理",
      key: "show-ultra-in-model-picker-slider",
      title: "模型滑块显示 Ultra 档位",
      description: "在输入框模型推理滑块里露出 Ultra 档位选项。",
      kind: "boolean",
      defaultValue: false,
      hint: "开启后自动覆写 Statsig 开关 1186680773（无需打开 Statsig 总开关），并在已自定义「可用推理强度档位」时自动补入 Ultra；模型本身需支持 ultra 档位。",
    },
    {
      group: "模型与推理",
      key: "show-persistent-in-model-picker-slider",
      title: "模型滑块显示 Persistent 档位",
      description: "在输入框模型推理滑块里露出 Persistent 档位选项。",
      kind: "boolean",
      defaultValue: false,
      hint: "开启后与 Ultra 使用同一模型选择器闸门，并在可用推理强度列表中保留 Persistent；模型目录仍需声明支持该档位。",
    },
    {
      group: "模型与推理",
      key: "enabled-reasoning-efforts",
      title: "可用推理强度档位",
      description: "控制模型选择器里开放的推理强度列表（26.1201 新增 ultra 与 persistent 两档）。",
      kind: "efforts",
      defaultValue: ["low", "medium", "high", "xhigh", "ultra", "persistent"],
      hint: "Codex 原生「设置 → 常规」中的推理档位菜单受 Statsig 开关 3693343337 控制，API Key 模式下可直接在此配置。模型支持 Persistent 时，它不在滑块刻度上：把滑块拖过最右端并停住约 1 秒即可选中。",
    },
    {
      group: "模型与推理",
      key: "default-mode-request-user-input-enabled",
      title: "非 Plan 模式允许主动提问",
      description: "普通对话模式下模型也可以弹选项卡片向你确认细节。",
      kind: "boolean",
      defaultValue: true,
    },
    // —— Mini 浮窗、刘海与画中画 ——
    {
      group: "Mini 浮窗与画中画",
      key: "pet-visibility",
      title: "Mini 浮窗常驻策略",
      description: "决定点击其他应用时，Mini 浮窗是始终保持可见还是按需自动隐身。",
      kind: "enum",
      defaultValue: "always-visible",
      options: [
        ["always-visible", "始终可见（always-visible）"],
        ["on-demand", "按需显示（on-demand）"],
      ],
    },
    {
      group: "Mini 浮窗与画中画",
      key: "avatar-overlay-pet-visible",
      title: "Mini 控制栏显示智能伙伴",
      description: "在 Mini 浮窗控制条上方展示原生智能伙伴形象。",
      kind: "boolean",
      defaultValue: true,
    },
    {
      group: "Mini 浮窗与画中画",
      key: "appshotAlwaysSendToMini",
      title: "全局截图优先发给 Mini",
      description: "Mini 浮窗可见时，全局快捷键截屏自动附着到 Mini 会话。",
      kind: "boolean",
      defaultValue: false,
    },
    {
      group: "Mini 浮窗与画中画",
      key: "computerUseAlwaysHidePictureInPicture",
      title: "始终隐藏电脑操控画中画",
      description: "运行电脑操控时不弹出画中画监控浮窗。",
      kind: "boolean",
      defaultValue: false,
    },
    // —— Toys 与界面体验 ——
    {
      group: "Toys 与界面体验",
      key: "toys-audio-visualizer-enabled",
      title: "侧边栏音频频谱动效",
      description: "让会话导航轨随系统播放音乐跳动频谱（走内置 system-audio-spectrum）。",
      kind: "boolean",
      defaultValue: false,
      hint: "需在「Statsig 开关」开启 Toys 彩蛋套件（1485025891）后生效。",
    },
    {
      group: "Toys 与界面体验",
      key: "toys-confetti-enabled",
      title: "彩带炮庆祝特效",
      description: "PR 合并或触发彩蛋时在窗口内播放彩带炮动效。",
      kind: "boolean",
      defaultValue: false,
      hint: "需在「Statsig 开关」开启 Toys 彩蛋套件（1485025891）后生效。",
    },
    {
      group: "Toys 与界面体验",
      key: "default-workspace-full-view",
      title: "新会话默认工作区全视图",
      description: "新建任务时默认以工作区完整视图展开。",
      kind: "boolean",
      defaultValue: false,
    },
    {
      group: "Toys 与界面体验",
      key: "sidebar-show-projects-in-recents",
      title: "最近列表同时显示项目会话",
      description: "按项目分组时，仍把项目内的会话同步展示在「最近」列表里。",
      kind: "boolean",
      defaultValue: false,
    },
    // —— 代码导航与 Worktree ——
    {
      group: "代码导航与 Worktree",
      key: "code-navigation-enabled",
      title: "内置 LSP 代码导航",
      description: "允许 Codex 启动语言服务器提供符号跳转、诊断、引用与代码导航。",
      kind: "boolean",
      defaultValue: true,
    },
    {
      group: "代码导航与 Worktree",
      key: "worktree-auto-cleanup-enabled",
      title: "自动清理旧 Worktree",
      description: "自动清理超过保留数量上限的托管 git worktree。",
      kind: "boolean",
      defaultValue: true,
    },
    {
      group: "代码导航与 Worktree",
      key: "worktree-keep-count",
      title: "保留最近 Worktree 数量",
      description: "自动清理触发时最多保留多少个近期托管 worktree。",
      kind: "number-enum",
      defaultValue: 10,
      options: [
        ["5", "保留 5 个"],
        ["10", "保留 10 个"],
        ["20", "保留 20 个"],
        ["50", "保留 50 个"],
      ],
    },
    {
      group: "代码导航与 Worktree",
      key: "autoArchiveAfterDays",
      title: "本地会话自动归档天数",
      description: "闲置超过指定天后自动归档本地会话（0 表示关闭自动归档）。",
      kind: "number-enum",
      defaultValue: 0,
      options: [
        ["0", "关闭（0 天）"],
        ["7", "7 天"],
        ["14", "14 天"],
        ["30", "30 天"],
        ["90", "90 天"],
      ],
    },
    // —— LaTeX、阅读辅助与内置浏览器 ——
    {
      group: "LaTeX、阅读与内置浏览器",
      key: "latex-auto-compile",
      title: "LaTeX 编辑时自动编译",
      description: "编辑 LaTeX 文档时自动调用内置 Tectonic 引擎实时编译预览。",
      kind: "boolean",
      defaultValue: true,
    },
    {
      group: "LaTeX、阅读与内置浏览器",
      key: "learningModeEnabled",
      title: "阅读辅助模式（Learning Mode）",
      description: "在助手回复里启用阅读辅助与学习模式排版。",
      kind: "boolean",
      defaultValue: false,
    },
    {
      group: "LaTeX、阅读与内置浏览器",
      key: "learningModeReadingGuide",
      title: "段落阅读引导线",
      description: "为助手长回复提供逐段聚焦的阅读引导。",
      kind: "boolean",
      defaultValue: false,
    },
    {
      group: "LaTeX、阅读与内置浏览器",
      key: "replyExplainSelection",
      title: "回复划词解释",
      description: "在助手回复里选中文本时，弹出快速解释浮钮。",
      kind: "boolean",
      defaultValue: false,
    },
    {
      group: "LaTeX、阅读与内置浏览器",
      key: "browser-show-device-toolbar-in-new-tabs",
      title: "内置浏览器新标签页显示设备栏",
      description: "在内置浏览器打开新标签页时默认展示移动端/响应式设备模拟栏。",
      kind: "boolean",
      defaultValue: false,
    },
    {
      group: "LaTeX、阅读与内置浏览器",
      key: "browser-bookmarks-bar-visibility",
      title: "内置浏览器书签栏显示",
      description: "控制内置浏览器顶部书签栏的显示方式。",
      kind: "enum",
      defaultValue: "new-tab",
      options: [
        ["always", "始终显示（always）"],
        ["new-tab", "仅新标签页（new-tab）"],
        ["never", "隐藏（never）"],
      ],
    },
    {
      group: "LaTeX、阅读与内置浏览器",
      key: "browser-extensions-toolbar-visible",
      title: "内置浏览器固定扩展按钮",
      description: "在内置浏览器工具栏固定拼图扩展入口图标。",
      kind: "boolean",
      defaultValue: false,
    },
    {
      group: "LaTeX、阅读与内置浏览器",
      key: "browser-annotation-markers-visible",
      title: "显示网页批注标记",
      description: "在内置浏览器页面上展示已保存的圈选批注锚点。",
      kind: "boolean",
      defaultValue: true,
    },
    {
      group: "LaTeX、阅读与内置浏览器",
      key: "browser-annotation-screenshots-mode",
      title: "网页批注附带截图策略",
      description: "决定将网页批注发给模型时何时自动附带对应区域截图。",
      kind: "enum",
      defaultValue: "auto",
      options: [
        ["auto", "自动（auto）"],
        ["always", "始终附带（always）"],
        ["never", "不附带（never）"],
      ],
    },
  ];

  /**
   * 26.1201 随包内置官方插件套件清单（Resources/plugins/openai-bundled）。
   * gates：让主进程物化该内置插件所需的 Statsig 闸门；features：config.toml 中所需的实验开关。
   */
  const codexPlusFeatureLabBundledPluginSpecs = [
    {
      name: "record-and-replay",
      title: "Record & Replay（录屏生成 Skill）",
      description: "录制你在 Mac 上的鼠标点击、输入和窗口交互（最长 30 分钟），自动提炼成可复用 Skill。纯本地 stdio MCP。",
      platform: "macOS",
      gates: ["1506311413", "2791276931"],
      features: ["computer_use"],
    },
    {
      name: "computer-history",
      title: "Computer History / Chronicle（电脑活动历史）",
      description: "私密本地记录近期应用与网页活动，回答「刚才在做什么 / 从哪停下」，并支持从活动记录一键生成 Skill。",
      platform: "macOS",
      gates: ["3488289778"],
      features: ["chronicle"],
    },
    {
      name: "visualize",
      title: "Visualize（交互式图表与 3D 可视化）",
      description: "在对话内直接生成可交互图表（折线/柱状/热力/桑基/火焰图/瀑布图）、地图、3D 模型与 UI 预览。",
      platform: "全平台",
      gates: [],
      features: [],
    },
    {
      name: "latex",
      title: "LaTeX（内置 Tectonic 编译）",
      description: "调用随包内置的 Tectonic 引擎本地编译 LaTeX/PDF，自动回退系统 TeX Live / MacTeX。",
      platform: "全平台",
      gates: [],
      features: [],
    },
    {
      name: "deep-research",
      title: "Deep Research（多轮深度研究报告）",
      description: "派生研究子代理执行多轮检索与证据核对，交付带引用且经视觉校验的 DOCX 研究报告。",
      platform: "全平台",
      gates: ["1529702798"],
      features: [],
    },
    {
      name: "browser",
      title: "Browser（内置浏览器操控 + 网页批注）",
      description: "操控应用内置持久化浏览器标签页，配合网页批注模式直接在页面圈选问题回传模型。",
      platform: "全平台",
      gates: ["410262010", "1126370259", "4131705479", "1256703444"],
      features: ["in_app_browser", "browser_use", "browser_annotation_api"],
    },
    {
      name: "chrome",
      title: "Chrome（操控本机 Chrome 浏览器）",
      description: "直接复用本机已登录状态的 Chrome 标签页、Cookie 与扩展执行网页任务。",
      platform: "全平台",
      gates: ["410065390"],
      features: ["browser_use_external"],
    },
    {
      name: "computer-use",
      title: "Computer Use（原生桌面操控）",
      description: "通过原生桌面操控服务操作本机应用窗口，也是 Record & Replay 与 Messages 的前置能力。",
      platform: "macOS / Windows",
      gates: ["1506311413", "188145323"],
      features: ["computer_use"],
    },
    {
      name: "plan",
      title: "Plan（官方规划技能）",
      description: "提供官方内置 Plan 技能，强化复杂任务的拆解与分步验收。",
      platform: "全平台",
      gates: ["876710843"],
      features: ["collaboration_modes"],
    },
    {
      name: "messages",
      title: "Messages（macOS 信息集成）",
      description: "授权后读取和发送本机 macOS 信息（需要电脑操控前置开关）。",
      platform: "macOS",
      gates: ["1506311413", "419294242"],
      features: ["computer_use"],
    },
    {
      name: "codex-app-tools",
      title: "Codex App Tools（跨会话操控 MCP）",
      description: "向模型暴露操控 Codex 桌面端自身的工具（新建/分叉/交接/删除/移动会话、发消息、改定时任务）。",
      platform: "全平台",
      gates: ["3917895912"],
      features: [],
    },
  ];

  /** Statsig 页签快捷预设：不改动原有默认，只在用户点击时批量写入逐项覆盖并打开总开关。 */
  const codexPlusStatsigLabPresets = {
    ui: {
      label: "解锁界面与导航增强",
      undoLabel: "恢复界面与导航增强",
      gates: ["2631421850", "1485025891", "505458", "183803860", "2635985366"],
    },
    bundled: {
      label: "一键解锁内置插件套件",
      undoLabel: "恢复内置插件套件",
      gates: [
        "1506311413",
        "2791276931",
        "3488289778",
        "1529702798",
        "876710843",
        "410262010",
        "410065390",
        "1126370259",
        "4131705479",
        "1256703444",
        "188145323",
      ],
    },
  };

  /** 合并一批要强制打开的 Statsig 开关 ID，返回新的覆盖表。不改入参。 */
  function codexPlusFeatureLabMergeGateIdsOn(overrides, gateIds) {
    let next = {};
    for (const [key, value] of Object.entries(overrides && typeof overrides === "object" ? overrides : {})) {
      if (/^\d{1,12}$/.test(key) && (value === "on" || value === "off" || value === "native")) next[key] = value;
    }
    for (const rawId of gateIds || []) {
      const id = String(rawId || "").trim();
      if (/^\d{1,12}$/.test(id)) next[id] = "on";
    }
    return next;
  }

  /** 一批开关是否都已强制打开（预设按钮据此在「解锁」和「恢复」之间切换）。 */
  function codexPlusFeatureLabGateIdsAllOn(overrides, gateIds) {
    const ids = (gateIds || []).map((id) => String(id));
    return ids.length > 0 && ids.every((id) => overrides?.[id] === "on");
  }

  /** 把一批被强制打开的开关恢复成「跟随默认」，返回新的覆盖表。手动选的「强制关闭 / 不覆盖」保留。不改入参。 */
  function codexPlusFeatureLabRemoveGateIdsOn(overrides, gateIds) {
    const next = codexPlusFeatureLabMergeGateIdsOn(overrides, []);
    for (const id of gateIds || []) {
      if (next[String(id)] === "on") delete next[String(id)];
    }
    return next;
  }

  /** 计算更新后的推理强度数组（保持官方档位顺序，至少保留一个档位）。 */
  function codexPlusFeatureLabNextReasoningEfforts(current, effortId, enabled) {
    const order = codexPlusFeatureLabReasoningEfforts.map((item) => item.id);
    const base = Array.isArray(current) && current.length
      ? current.filter((item) => order.includes(item))
      : [...order];
    const set = new Set(base);
    if (enabled) set.add(effortId);
    else if (set.size > 1) set.delete(effortId);
    return order.filter((id) => set.has(id));
  }

  /**
   * 打开「模型滑块显示 Ultra 档位」时，如 enabled-reasoning-efforts 已被用户存成不含 ultra 的列表，
   * 把 ultra 补入（插在 persistent 之前或末尾，并保留其它已有档位）；未存过或已含 ultra 返回 null。
   */
  function codexPlusFeatureLabEnsureUltraInReasoningEfforts(current) {
    if (!Array.isArray(current)) return null;
    if (current.includes("ultra")) return null;
    const next = [...current];
    const persistentIndex = next.indexOf("persistent");
    if (persistentIndex >= 0) next.splice(persistentIndex, 0, "ultra");
    else next.push("ultra");
    return next;
  }

  /** 打开 Persistent 滑块开关时，把它补进用户已保存的可用档位列表。 */
  function codexPlusFeatureLabEnsurePersistentInReasoningEfforts(current) {
    if (!Array.isArray(current) || current.includes("persistent")) return null;
    return [...current, "persistent"];
  }

  /** 根据已打开的滑块开关修复旧版本地档位列表，避免开关和列表在升级后分裂。 */
  function codexPlusFeatureLabRepairLocalReasoningEfforts(atoms) {
    if (!atoms || typeof atoms !== "object") return null;
    let next = atoms["enabled-reasoning-efforts"];
    if (!Array.isArray(next)) return null;
    if (atoms["show-ultra-in-model-picker-slider"] === true) {
      next = codexPlusFeatureLabEnsureUltraInReasoningEfforts(next) || next;
    }
    if (atoms["show-persistent-in-model-picker-slider"] === true) {
      next = codexPlusFeatureLabEnsurePersistentInReasoningEfforts(next) || next;
    }
    return next === atoms["enabled-reasoning-efforts"] ? null : next;
  }

  /** 虚拟账号使用账号级可见性。旧的 migrated/default 基线缺少新档位时按已打开的开关补齐。 */
  async function codexPlusFeatureLabRepairAccountReasoningEfforts(atoms, accountVisibility) {
    if (
      accountVisibility?.active !== true
      || !accountVisibility.visibility
      || accountVisibility.visibility.source === "user"
    ) return accountVisibility;
    const enabled = Array.isArray(accountVisibility.visibility.enabled)
      ? accountVisibility.visibility.enabled
      : [];
    const patch = {};
    if (atoms?.["show-ultra-in-model-picker-slider"] === true && !enabled.includes("ultra")) {
      patch.ultra = true;
    }
    if (atoms?.["show-persistent-in-model-picker-slider"] === true && !enabled.includes("persistent")) {
      patch.persistent = true;
    }
    if (!Object.keys(patch).length) return accountVisibility;
    try {
      const visibility = await codexPlusFeatureLabUpdateAccountReasoningEffortVisibility({ patch });
      return { active: true, visibility };
    } catch {
      return accountVisibility;
    }
  }

  /** 从 plugin/list 与 plugin/installed 汇总 openai-bundled 市场里的插件状态。 */
  function codexPlusFeatureLabIndexBundledPlugins(listResult, installedResult) {
    const map = new Map();
    let marketplacePath = "";
    const collect = (result, markInstalled) => {
      const markets = Array.isArray(result?.marketplaces) ? result.marketplaces : [];
      for (const market of markets) {
        const name = String(market?.name || "");
        if (name !== "openai-bundled" && !name.startsWith("openai-bundled-")) continue;
        if (!marketplacePath && typeof market?.path === "string" && market.path) {
          marketplacePath = market.path;
        }
        const plugins = Array.isArray(market?.plugins) ? market.plugins : [];
        for (const plugin of plugins) {
          if (!plugin || typeof plugin.name !== "string") continue;
          const prev = map.get(plugin.name) || {};
          map.set(plugin.name, {
            name: plugin.name,
            id: typeof plugin.id === "string" && plugin.id ? plugin.id : `${plugin.name}@${name}`,
            marketplaceName: name,
            marketplacePath: typeof market?.path === "string" && market.path ? market.path : prev.marketplacePath || "",
            installed: Boolean(plugin.installed || markInstalled || prev.installed),
            enabled: typeof plugin.enabled === "boolean" ? plugin.enabled : Boolean(prev.enabled),
            inMarketplace: true,
          });
        }
      }
    };
    collect(listResult, false);
    collect(installedResult, true);
    return { marketplacePath, plugins: map };
  }

  /** 按搜索词与风险等级过滤 Statsig 已知开关清单。 */
  function codexPlusStatsigLabFilterCatalog(entries, query, risk) {
    const q = String(query || "").trim().toLowerCase();
    const r = String(risk || "all");
    return (entries || []).filter((entry) => {
      if (!entry || typeof entry !== "object") return false;
      if (r !== "all" && String(entry.risk || "low") !== r) return false;
      if (!q) return true;
      return `${entry.id || ""} ${entry.title || ""} ${entry.description || ""} ${entry.note || ""}`.toLowerCase().includes(q);
    });
  }

  /** 内置说明表命中的 feature：界面上标「常用」，也可只看这些。 */
  function codexPlusFeatureLabCatalogEntry(name) {
    return Object.prototype.hasOwnProperty.call(codexPlusFeatureLabCatalog, name)
      ? codexPlusFeatureLabCatalog[name]
      : null;
  }

  function codexPlusFeatureLabStage(raw) {
    const stage = String(raw || "");
    return Object.prototype.hasOwnProperty.call(codexPlusFeatureLabStageMeta, stage) ? stage : "underDevelopment";
  }

  /**
   * 把 app-server 的 ExperimentalFeature 归一化；字段以后可能增加，缺的给空值。
   *
   * 标题/说明的优先级：服务端 displayName/description > 内置说明表 > 裸 key。
   * `known` 表示内置表里有这一项（界面标「常用」）。
   */
  function codexPlusFeatureLabNormalizeFeature(raw) {
    if (!raw || typeof raw !== "object" || typeof raw.name !== "string") return null;
    const name = raw.name.trim();
    if (!codexPlusFeatureLabNamePattern.test(name)) return null;
    const stage = codexPlusFeatureLabStage(raw.stage);
    const known = codexPlusFeatureLabCatalogEntry(name);
    const serverTitle = typeof raw.displayName === "string" && raw.displayName.trim()
      ? raw.displayName.trim()
      : typeof raw.title === "string" && raw.title.trim()
        ? raw.title.trim()
        : "";
    const serverDescription = typeof raw.description === "string" && raw.description.trim()
      ? raw.description.trim()
      : typeof raw.announcement === "string" ? raw.announcement.trim() : "";
    const title = serverTitle || known?.title || name;
    const description = serverDescription || known?.description || "";
    return {
      name,
      title,
      stage,
      description,
      known: Boolean(known),
      pushNote: codexPlusFeatureLabPushNote(name),
      enabled: raw.enabled === true,
      defaultEnabled: raw.defaultEnabled === true,
      // removed 阶段不能直接判定为不可写：实测 search_tool 写了会生效，js_repl / remote_control 不会。
      // 所以不做静态锁定，交给写入后的回读校验（codexPlusFeatureLabWrite 后对比 enabled）。
      risky: codexPlusFeatureLabRiskyStages.has(stage),
      locked: false,
    };
  }

  function codexPlusFeatureLabCompare(left, right) {
    const stage = codexPlusFeatureLabStageOrder.indexOf(left.stage) - codexPlusFeatureLabStageOrder.indexOf(right.stage);
    if (stage) return stage;
    return left.title.localeCompare(right.title) || left.name.localeCompare(right.name);
  }

  /** 拉全量 feature（分页），按 stage / 名称排序。同一个客户端可以重复调用。 */
  async function codexPlusFeatureLabFetch(client) {
    if (!client || typeof client.sendRequest !== "function") {
      throw new Error("还没有连上 Codex 的 app-server");
    }
    const features = new Map();
    let cursor = null;
    for (let page = 0; page < 20; page += 1) {
      const result = await client.sendRequest("experimentalFeature/list", { cursor, limit: 100 });
      const data = Array.isArray(result?.data) ? result.data : Array.isArray(result) ? result : [];
      for (const raw of data) {
        const feature = codexPlusFeatureLabNormalizeFeature(raw);
        // 已移除的开关只保留在 app-server 的历史列表里，不再出现在 Feature Lab。
        if (feature && feature.stage !== "removed" && !features.has(feature.name)) {
          features.set(feature.name, feature);
        }
      }
      const next = typeof result?.nextCursor === "string" && result.nextCursor ? result.nextCursor : null;
      if (!next || next === cursor) break;
      cursor = next;
    }
    return [...features.values()].sort(codexPlusFeatureLabCompare);
  }

  /** 写入 `features.<name>`。原生 Fast 补丁用同一条 config/batchWrite 路径。 */
  async function codexPlusFeatureLabWrite(client, feature, enabled) {
    const name = typeof feature === "string" ? feature : feature?.name;
    if (!codexPlusFeatureLabNamePattern.test(String(name || ""))) {
      throw new Error("feature 名称不合法");
    }
    return client.sendRequest("config/batchWrite", {
      edits: [{
        keyPath: `features.${name}`,
        value: enabled === true,
        mergeStrategy: "upsert",
      }],
      filePath: null,
      expectedVersion: null,
      reloadUserConfig: true,
    });
  }

  /** 批量写入多个 `features.<name> = true`。 */
  async function codexPlusFeatureLabWriteMany(client, names) {
    const valid = [...new Set((names || []).map((item) => String(item || "").trim()).filter((n) => codexPlusFeatureLabNamePattern.test(n)))];
    if (!valid.length) return null;
    return client.sendRequest("config/batchWrite", {
      edits: valid.map((name) => ({
        keyPath: `features.${name}`,
        value: true,
        mergeStrategy: "upsert",
      })),
      filePath: null,
      expectedVersion: null,
      reloadUserConfig: true,
    });
  }

  /**
   * 写入后回读一个 feature 当前是否真的生效。
   * 返回 true / false / null（列表里没有这一项，无从判断）。
   */
  async function codexPlusFeatureLabVerify(client, name) {
    if (!client || typeof client.sendRequest !== "function") return null;
    let cursor = null;
    for (let page = 0; page < 20; page += 1) {
      const result = await client.sendRequest("experimentalFeature/list", { cursor, limit: 100 });
      const data = Array.isArray(result?.data) ? result.data : Array.isArray(result) ? result : [];
      const hit = data.find((raw) => raw && raw.name === name);
      if (hit) return hit.enabled === true;
      const next = typeof result?.nextCursor === "string" && result.nextCursor ? result.nextCursor : null;
      if (!next || next === cursor) break;
      cursor = next;
    }
    return null;
  }

  /** 通过原生 Electron bridge 发送主进程消息。 */
  async function codexPlusFeatureLabSendHostMessage(message) {
    const bridge = window.electronBridge;
    if (!bridge || typeof bridge.sendMessageFromView !== "function") {
      throw new Error("当前页面未连接到 Codex 桌面桥接（electronBridge 不可用）");
    }
    return await bridge.sendMessageFromView(message);
  }

  /** 释放宿主服务 RPC 操作对象（Cap'n Web stub 返回值带 Symbol.dispose）。 */
  async function codexPlusFeatureLabSettleRpc(operation) {
    try {
      return await operation;
    } finally {
      try {
        const disposeKey = typeof Symbol === "function" ? Symbol.dispose : undefined;
        if (disposeKey && typeof operation?.[disposeKey] === "function") {
          operation[disposeKey]();
        }
      } catch {}
    }
  }

  /** 获取 Codex 宿主服务对象（26.1201+ Electron 原生 RPC，含 settings 与 applicationState）。 */
  async function codexPlusFeatureLabHostServices() {
    if (typeof codexHostServices !== "function") return null;
    try {
      return (await codexHostServices()) || null;
    } catch {
      return null;
    }
  }

  /** 判断两个隐藏设置值是否等价（用于判断恢复默认后是否仍属于自定义覆盖）。 */
  function codexPlusFeatureLabValueEquals(left, right) {
    if (Object.is(left, right)) return true;
    if (Array.isArray(left) && Array.isArray(right)) {
      if (left.length !== right.length) return false;
      for (let i = 0; i < left.length; i += 1) {
        if (!codexPlusFeatureLabValueEquals(left[i], right[i])) return false;
      }
      return true;
    }
    return false;
  }

  /** 查找已知隐藏设置的默认值（供 host.settings 恢复默认时通过 schema 校验）。 */
  function codexPlusFeatureLabDefaultForKey(key) {
    const spec = codexPlusFeatureLabHiddenSettingSpecs.find((item) => item.key === key);
    return spec ? spec.defaultValue : undefined;
  }

  /** 释放订阅句柄（先 unsubscribe 再调用 Symbol.dispose）。 */
  function codexPlusFeatureLabReleaseSubscription(sub) {
    if (!sub) return;
    try {
      if (typeof sub.unsubscribe === "function") sub.unsubscribe();
    } catch {}
    try {
      const disposeKey = typeof Symbol === "function" ? Symbol.dispose : undefined;
      if (disposeKey && typeof sub[disposeKey] === "function") sub[disposeKey]();
    } catch {}
  }

  /** 通过 applicationState.subscribePersistedAtoms 拉取一次持久化原子快照并立即退订。 */
  async function codexPlusFeatureLabReadSubscribedPersistedAtoms(appState) {
    if (!appState || typeof appState.subscribePersistedAtoms !== "function") return null;
    let snapshot = null;
    let settleSnapshot = null;
    const waitSnapshot = new Promise((resolve) => {
      settleSnapshot = resolve;
    });
    let sub = null;
    let timer = null;
    try {
      const onEvent = (payload) => {
        if (payload && payload.state && typeof payload.state === "object" && !Array.isArray(payload.state)) {
          snapshot = { ...payload.state };
          settleSnapshot(snapshot);
        }
      };
      sub = await appState.subscribePersistedAtoms(onEvent);
      if (snapshot) return snapshot;
      return await Promise.race([
        waitSnapshot,
        new Promise((resolve) => {
          timer = setTimeout(() => resolve(null), 900);
        }),
      ]);
    } catch {
      return snapshot;
    } finally {
      if (timer) clearTimeout(timer);
      codexPlusFeatureLabReleaseSubscription(sub);
    }
  }

  /** 最近一次 codexPlusFeatureLabReadPersistedAtoms 是否真正从宿主/桥接/全局状态拿到有效快照。 */
  let codexPlusFeatureLabLastPersistedAtomsReadOk = false;

  /**
   * 读取 Codex 客户端隐藏设置与持久化原子状态。
   * Codex Desktop 26.1209/26.1212 起将客户端隐藏设置统一迁入宿主服务 settings（config.toml [desktop]），
   * 且 applicationState.read("electron-persisted-atom-state") 因不在全局状态白名单内固定返回 null；
   * 因此优先合并 host.settings.readAll() 与 applicationState.subscribePersistedAtoms() 快照，
   * 均不可用时再回退 applicationState.read、旧版 persisted-atom-sync-request 与 getCodexGlobalState。
   */
  async function codexPlusFeatureLabReadPersistedAtoms() {
    codexPlusFeatureLabLastPersistedAtomsReadOk = false;
    const host = await codexPlusFeatureLabHostServices();
    const settingsSvc = host?.settings || null;
    const appState = host?.applicationState || null;

    let merged = null;
    if (appState && typeof appState.subscribePersistedAtoms === "function") {
      const subscribed = await codexPlusFeatureLabReadSubscribedPersistedAtoms(appState);
      if (subscribed) merged = { ...subscribed };
    }

    if (settingsSvc && typeof settingsSvc.readAll === "function") {
      try {
        const all = await codexPlusFeatureLabSettleRpc(settingsSvc.readAll());
        const configured = all?.configuredValues;
        if (configured && typeof configured === "object" && !Array.isArray(configured)) {
          if (!merged) merged = {};
          for (const [k, v] of Object.entries(configured)) {
            if (v !== undefined) merged[k] = v;
          }
        } else if (all?.values && typeof all.values === "object" && !Array.isArray(all.values)) {
          if (!merged) merged = {};
          for (const [k, v] of Object.entries(all.values)) {
            if (v !== undefined) merged[k] = v;
          }
        }
      } catch {
        // 宿主 settings 读取失败时继续走 persisted-atom 回退链。
      }
    }

    if (merged) {
      codexPlusFeatureLabLastPersistedAtomsReadOk = true;
      return merged;
    }

    if (appState && typeof appState.read === "function") {
      try {
        const result = await codexPlusFeatureLabSettleRpc(appState.read("electron-persisted-atom-state"));
        const raw = result && Object.prototype.hasOwnProperty.call(result, "value") ? result.value : result;
        if (raw && typeof raw === "object" && !Array.isArray(raw)) {
          codexPlusFeatureLabLastPersistedAtomsReadOk = true;
          return { ...raw };
        }
      } catch {
        // 宿主服务读取异常时继续走旧桥接与全局状态回退。
      }
    }
    const bridge = window.electronBridge;
    if (bridge && typeof bridge.sendMessageFromView === "function" && typeof window.addEventListener === "function") {
      const fromSync = await new Promise((resolve) => {
        let settled = false;
        const finish = (state) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          window.removeEventListener("message", onMessage);
          resolve(state);
        };
        const onMessage = (event) => {
          const data = event?.data;
          if (data && data.type === "persisted-atom-sync" && data.state && typeof data.state === "object") {
            finish({ ...data.state });
          }
        };
        const timer = setTimeout(() => finish(null), 900);
        window.addEventListener("message", onMessage);
        Promise.resolve(bridge.sendMessageFromView({ type: "persisted-atom-sync-request" })).catch(() => finish(null));
      });
      if (fromSync) {
        codexPlusFeatureLabLastPersistedAtomsReadOk = true;
        return fromSync;
      }
    }
    if (typeof getCodexGlobalState === "function") {
      const raw = await getCodexGlobalState("electron-persisted-atom-state");
      if (raw && typeof raw === "object" && !Array.isArray(raw)) {
        codexPlusFeatureLabLastPersistedAtomsReadOk = true;
        return { ...raw };
      }
    }
    return {};
  }

  /**
   * 热写入单个客户端隐藏设置；deleted=true 时重置为默认值。
   * 优先走 26.1209/26.1212 宿主服务 settings.write(key, value)（持久化到 [desktop] 并推送所有窗口；
   * 恢复默认时传入对应默认值以满足主进程 schema 校验），不可用或主进程不识别该键时再依次回退
   * applicationState.updatePersistedAtom、旧版桥接消息与全局状态读改写。
   */
  async function codexPlusFeatureLabWritePersistedAtom(key, value, { deleted = false, defaultValue } = {}) {
    if (!key || typeof key !== "string") throw new Error("配置键不合法");
    const clone = (input) => (typeof structuredClone === "function" ? structuredClone(input) : input);
    const nextValue = deleted ? undefined : clone(value);
    const errors = [];

    const host = await codexPlusFeatureLabHostServices();
    const settingsSvc = host?.settings || null;
    const appState = host?.applicationState || null;

    if (settingsSvc && typeof settingsSvc.write === "function") {
      const fallbackDefault = defaultValue !== undefined ? defaultValue : codexPlusFeatureLabDefaultForKey(key);
      const settingsValue = deleted ? (fallbackDefault !== undefined ? clone(fallbackDefault) : undefined) : nextValue;
      try {
        await codexPlusFeatureLabSettleRpc(settingsSvc.write(key, settingsValue));
        return;
      } catch (error) {
        errors.push(error);
      }
    }

    if (appState && typeof appState.updatePersistedAtom === "function") {
      try {
        await codexPlusFeatureLabSettleRpc(appState.updatePersistedAtom(key, nextValue));
        return;
      } catch (error) {
        errors.push(error);
      }
    }

    const bridge = window.electronBridge;
    if (bridge && typeof bridge.sendMessageFromView === "function") {
      const payload = deleted
        ? { type: "persisted-atom-update", key, deleted: true }
        : { type: "persisted-atom-update", key, value };
      try {
        await bridge.sendMessageFromView(payload);
        return;
      } catch (error) {
        errors.push(error);
      }
    }

    const canWriteViaAppState = appState && typeof appState.read === "function" && typeof appState.write === "function";
    const canWriteViaGlobalState = typeof setCodexGlobalState === "function";
    if (canWriteViaAppState || canWriteViaGlobalState) {
      try {
        let current = null;
        if (canWriteViaAppState) {
          const readRes = await codexPlusFeatureLabSettleRpc(appState.read("electron-persisted-atom-state"));
          current = readRes && Object.prototype.hasOwnProperty.call(readRes, "value") ? readRes.value : readRes;
        } else if (typeof getCodexGlobalState === "function") {
          current = await getCodexGlobalState("electron-persisted-atom-state");
        }
        const nextAtoms = current && typeof current === "object" && !Array.isArray(current) ? { ...current } : {};
        if (deleted) delete nextAtoms[key];
        else nextAtoms[key] = nextValue;
        const writeRes = canWriteViaAppState
          ? await codexPlusFeatureLabSettleRpc(appState.write("electron-persisted-atom-state", nextAtoms))
          : await setCodexGlobalState("electron-persisted-atom-state", nextAtoms);
        if (writeRes && writeRes.success === false) {
          throw new Error("Codex 全局状态拒绝写入 electron-persisted-atom-state");
        }
        return;
      } catch (error) {
        errors.push(error);
      }
    }

    if (errors.length) throw errors[0];
    throw new Error("当前页面未连接到 Codex 桌面桥接（settings / applicationState / electronBridge 均不可用）");
  }

  /** 从 Statsig 上下文识别当前窗口是否处于账号登录态（含虚拟账号 acc-local 与真实 ChatGPT 账号）。 */
  function codexPlusFeatureLabDetectAccountId() {
    const root = (typeof window !== "undefined" && window.__STATSIG__) || (typeof globalThis !== "undefined" && globalThis.__STATSIG__) || null;
    if (!root || typeof root !== "object") return null;
    const clients = [root.firstInstance, typeof root.instance === "function" ? root.instance() : null];
    if (root.instances && typeof root.instances === "object") clients.push(...Object.values(root.instances));
    for (const client of clients) {
      if (!client || typeof client.getContext !== "function") continue;
      try {
        const accountId = client.getContext()?.user?.customIDs?.account_id;
        if (typeof accountId === "string" && accountId.trim()) return accountId.trim();
      } catch {}
    }
    return null;
  }

  /** 读取虚拟账号兼容后端当前实际生效的 model_picker_reasoning_effort_visibility。 */
  async function codexPlusFeatureLabReadAccountReasoningEffortVisibility() {
    if (typeof postJson !== "function") return null;
    try {
      const result = await postJson("/chatgpt-compat/reasoning-effort-visibility/get", {});
      if (!result || result.status !== "ok") return null;
      return {
        active: result.active === true,
        visibility: result.visibility && typeof result.visibility === "object" ? result.visibility : null,
      };
    } catch {
      return null;
    }
  }

  /** 局部更新或重置虚拟账号兼容后端的 model_picker_reasoning_effort_visibility 并返回回读结果。 */
  async function codexPlusFeatureLabUpdateAccountReasoningEffortVisibility({ patch = null, reset = false } = {}) {
    if (typeof postJson !== "function") {
      throw new Error("当前页面未连接到 Codex++ 桥接（无法更新兼容账号推理偏好）");
    }
    const body = reset ? { reset: true } : { patch };
    const result = await postJson("/chatgpt-compat/reasoning-effort-visibility/set", body);
    if (!result || result.status !== "ok" || !Array.isArray(result.visibility?.enabled)) {
      throw new Error(result?.message || "写入兼容账号推理偏好失败");
    }
    return result.visibility;
  }

  /**
   * 判定「可用推理强度档位」实际受哪份存储控制：
   * 1. 虚拟账号生效时：读写兼容账号偏好（model_picker_reasoning_effort_visibility），不写无效的本地 atom；
   * 2. 真实 ChatGPT 登录态：新会话同样走账号偏好而非本地 atom，禁用此处本地开关并引导至原生设置；
   * 3. 纯 API Key / 非登录态：沿用本地 persisted-atom / host.settings。
   */
  function codexPlusFeatureLabResolveReasoningEffortControl({ atoms, spec, accountVisibility, accountId }) {
    const hasLocal = atoms && Object.prototype.hasOwnProperty.call(atoms, spec.key) && atoms[spec.key] !== undefined;
    const localValue = hasLocal ? atoms[spec.key] : spec.defaultValue;
    if (accountVisibility?.active === true && Array.isArray(accountVisibility.visibility?.enabled)) {
      return {
        mode: "virtual-account",
        value: accountVisibility.visibility.enabled,
        custom: accountVisibility.visibility.source === "user",
        disabled: false,
        badge: "解锁入口偏好",
        hint: "当前已开启「解锁更多入口」：新会话模型选择器读取账号偏好（model_picker_reasoning_effort_visibility），此处仅读写该偏好；如当前窗口未立即生效，可重新加载 Codex 页面或使用原生「设置 → 常规 → 持续模式」。",
      };
    }
    if (accountId && accountId !== "acc-local") {
      return {
        mode: "real-account",
        value: localValue,
        custom: false,
        disabled: true,
        badge: "账号偏好控制",
        hint: "当前已登录 ChatGPT 账号：新会话模型选择器采用账号级偏好而非本地隐藏设置，请前往 Codex 原生「设置 → 常规 → 持续模式」或推理档位菜单调整。",
      };
    }
    if (codexPlusStatsigLabBackendSettings().chatgptCompatEnabled === true && accountId === "acc-local") {
      return {
        mode: "virtual-account-unavailable",
        value: localValue,
        custom: false,
        disabled: true,
        badge: "账号偏好控制",
        hint: "当前已开启「解锁更多入口」，但未能读取账号偏好；请前往 Codex 原生「设置 → 常规 → 持续模式」调整，避免修改无效的本地隐藏设置。",
      };
    }
    return {
      mode: "local",
      value: localValue,
      custom: hasLocal,
      disabled: false,
      badge: "",
      hint: spec.hint || "",
    };
  }

  /** 查询 Mini / 刘海浮窗当前是否打开。 */
  async function codexPlusFeatureLabQueryMiniState() {
    const bridge = window.electronBridge;
    if (!bridge || typeof bridge.sendMessageFromView !== "function" || typeof window.addEventListener !== "function") {
      return null;
    }
    return await new Promise((resolve) => {
      let settled = false;
      const finish = (val) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        window.removeEventListener("message", onMessage);
        resolve(val);
      };
      const onMessage = (event) => {
        const data = event?.data;
        if (data && data.type === "avatar-overlay-open-state-changed" && typeof data.isOpen === "boolean") {
          finish(data.isOpen);
        }
      };
      const timer = setTimeout(() => finish(null), 600);
      window.addEventListener("message", onMessage);
      Promise.resolve(bridge.sendMessageFromView({ type: "avatar-overlay-open-state-request" })).catch(() => finish(null));
    });
  }

  // 配色、圆角、开关全部复用 Codex++ 设置页（10-style.js :root）的变量，
  // 而它们又落到 Codex 原生 token 上——这样分区和左栏其它分组看起来是同一套。
  function codexPlusFeatureLabStyles() {
    return `
      .codex-plus-feature-lab {
        display: flex; flex-direction: column; gap: 12px;
        /* 标题与外边距由 Codex++ 设置页的分组外壳给（registerSettingsSection）。 */
        box-sizing: border-box; width: 100%;
        padding: 0;
        color: var(--codex-plus-text);
        background: transparent;
        font-size: 13px; line-height: 18px;
      }
      .codex-plus-feature-lab * { box-sizing: border-box; }
      .codex-plus-feature-lab h3 { margin: 12px 0 0; font-size: 13px; font-weight: 500; line-height: calc(1.25 / .875); }
      .codex-plus-feature-lab .cpl-panel { display: flex; flex-direction: column; gap: 12px; }
      /* 与兄弟「皮肤」页一致的胶囊分段页签，取代旧下划线页签。 */
      .codex-plus-feature-lab .cpl-tabs {
        display: inline-flex; flex-wrap: wrap; align-self: flex-start; gap: 2px; padding: 2px;
        border: 1px solid var(--codex-plus-control-border);
        border-radius: var(--codex-plus-control-radius);
        background: var(--codex-plus-button-bg);
      }
      .codex-plus-feature-lab .cpl-tab {
        height: 26px !important; padding: 0 11px !important; border: 0 !important;
        border-radius: calc(var(--codex-plus-control-radius) - 2px) !important;
        background: transparent !important; color: var(--codex-plus-text-secondary);
        font-size: 12.5px;
      }
      .codex-plus-feature-lab .cpl-tab:hover { color: var(--codex-plus-text); }
      .codex-plus-feature-lab .cpl-tab[aria-selected="true"] {
        background: var(--codex-plus-settings-card-bg) !important;
        color: var(--codex-plus-text); font-weight: 500;
        box-shadow: 0 1px 2px rgba(0, 0, 0, .14);
      }
      .codex-plus-feature-lab .cpl-hint { color: var(--codex-plus-text-tertiary); font-size: 12px; line-height: 16px; }
      .codex-plus-feature-lab .cpl-warn { color: var(--codex-plus-warning); font-size: 12px; line-height: 16px; }
      .codex-plus-feature-lab .cpl-push-note { color: var(--codex-plus-warning); }
      .codex-plus-feature-lab .cpl-row .codex-plus-select-menu { flex: 0 0 auto; }
      .codex-plus-feature-lab .cpl-actions { display: flex; flex-wrap: wrap; gap: 6px; align-items: center; flex: 0 0 auto; }
      .codex-plus-feature-lab .cpl-chips { display: flex; flex-wrap: wrap; gap: 6px; margin-top: 6px; }
      .codex-plus-feature-lab .cpl-chip {
        height: 24px !important; padding: 0 9px !important; font-size: 12px !important;
        border: 1px solid var(--codex-plus-control-border) !important;
        background: transparent !important; color: var(--codex-plus-text-secondary) !important;
      }
      .codex-plus-feature-lab .cpl-chip[aria-pressed="true"] {
        border-color: var(--codex-plus-switch-on) !important;
        background: color-mix(in srgb, var(--codex-plus-switch-on) 14%, transparent) !important;
        color: var(--codex-plus-text) !important; font-weight: 500;
      }
      .codex-plus-feature-lab .cpl-chip:disabled {
        opacity: .48; cursor: not-allowed;
      }
      .codex-plus-feature-lab p { margin: 0; }
      .codex-plus-feature-lab .cpl-sub { color: var(--codex-plus-text-secondary); }
      .codex-plus-feature-lab code { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; }
      .codex-plus-feature-lab .cpl-toolbar { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
      .codex-plus-feature-lab input[type="search"] {
        height: 28px; padding: 0 10px; border-radius: var(--codex-plus-control-radius);
        border: 1px solid var(--codex-plus-control-border);
        background: var(--codex-plus-control-bg);
        color: inherit; font: inherit; outline: none;
      }
      .codex-plus-feature-lab input[type="search"]:focus { border-color: var(--codex-plus-focus); }
      .codex-plus-feature-lab input[type="search"] { flex: 1 1 220px; min-width: 150px; }
      .codex-plus-feature-lab button:not(.codex-plus-menu-trigger):not(.codex-plus-menu-item):not(.cpl-switch) {
        height: 28px; padding: 0 12px; border-radius: var(--codex-plus-control-radius); cursor: pointer;
        border: 0;
        background: var(--codex-plus-button-bg);
        color: inherit; font: inherit;
      }
      .codex-plus-feature-lab button:not(.codex-plus-menu-trigger):not(.codex-plus-menu-item):not(.cpl-switch):hover:not(:disabled) { background: var(--codex-plus-button-hover-bg); }
      .codex-plus-feature-lab button:not(.codex-plus-menu-trigger):not(.codex-plus-menu-item):not(.cpl-switch):disabled { cursor: default; opacity: .55; }
      .codex-plus-feature-lab .cpl-status { min-height: 16px; color: var(--codex-plus-text-secondary); font-size: 12px; line-height: 16px; }
      .codex-plus-feature-lab .cpl-status:empty { display: none; }
      .codex-plus-feature-lab .cpl-status[data-tone="error"] { color: var(--codex-plus-danger); }
      .codex-plus-feature-lab .cpl-status[data-tone="ok"] { color: var(--codex-plus-success); }
      .codex-plus-feature-lab .cpl-status[data-tone="warn"] { color: var(--codex-plus-warning); }
      .codex-plus-feature-lab .cpl-known { display: inline-flex; align-items: center; gap: 6px; color: var(--codex-plus-text-secondary); cursor: pointer; user-select: none; }
      /* 与设置页的 .codex-plus-settings-card 一致：一张卡片，行之间分隔线。 */
      .codex-plus-feature-lab .cpl-list,
      .codex-plus-feature-lab .cpl-master {
        display: flex; flex-direction: column;
        padding: 0 16px;
        border: 1px solid var(--codex-plus-settings-card-border);
        border-radius: var(--codex-plus-card-radius);
        background: var(--codex-plus-settings-card-bg);
      }
      .codex-plus-feature-lab .cpl-list:empty { display: none; }
      .codex-plus-feature-lab .cpl-row {
        display: flex; gap: 20px; align-items: center;
        min-height: 52px; padding: 12px 0;
      }
      .codex-plus-feature-lab .cpl-row.cpl-master { flex-direction: row; padding: 12px 16px; }
      .codex-plus-feature-lab .cpl-list > * + * { border-top: 1px solid var(--codex-plus-settings-card-border); }
      .codex-plus-feature-lab .cpl-main { min-width: 0; flex: 1 1 auto; display: flex; flex-direction: column; gap: 2px; overflow-wrap: anywhere; }
      .codex-plus-feature-lab .cpl-title { display: flex; flex-wrap: wrap; gap: 6px; align-items: center; font-weight: 500; line-height: calc(1.25 / .875); }
      .codex-plus-feature-lab .cpl-name { font: 11px/16px ui-monospace, SFMono-Regular, Menlo, monospace; font-weight: 400; color: var(--codex-plus-text-tertiary); }
      .codex-plus-feature-lab .cpl-desc { color: var(--codex-plus-text-secondary); font-size: 12px; line-height: 16px; }
      .codex-plus-feature-lab .cpl-meta { color: var(--codex-plus-text-tertiary); font-size: 12px; line-height: 16px; }
      /* 阶段标签沿用设置页 .codex-plus-feature-tag 的描边小标签，只给语义色。 */
      .codex-plus-feature-lab .cpl-stage {
        display: inline-flex; align-items: center; padding: 0 5px;
        border: 1px solid var(--codex-plus-border); border-radius: 4px;
        color: var(--codex-plus-text-secondary);
        font-size: 10.5px; font-weight: 500; line-height: 16px;
      }
      .codex-plus-feature-lab .cpl-stage[data-tone="stable"] { color: var(--codex-plus-success); border-color: color-mix(in srgb, var(--codex-plus-success) 40%, transparent); }
      .codex-plus-feature-lab .cpl-stage[data-tone="beta"],
      .codex-plus-feature-lab .cpl-stage[data-tone="dev"] { color: var(--codex-plus-warning); border-color: color-mix(in srgb, var(--codex-plus-warning) 40%, transparent); }
      .codex-plus-feature-lab .cpl-stage[data-tone="removed"] { color: var(--codex-plus-danger); border-color: color-mix(in srgb, var(--codex-plus-danger) 40%, transparent); }
      .codex-plus-feature-lab .cpl-stage[data-tone="known"] { color: var(--codex-plus-switch-on); border-color: color-mix(in srgb, var(--codex-plus-switch-on) 40%, transparent); }
      /* 开关与设置页 .codex-plus-toggle 同尺寸同变量。 */
      .codex-plus-feature-lab .cpl-switch {
        position: relative; flex: 0 0 32px; width: 32px; height: 20px; padding: 0;
        border: 0; border-radius: 999px;
        background: var(--codex-plus-switch-off); transition: background .15s ease;
      }
      .codex-plus-feature-lab .cpl-switch:hover:not(:disabled) { background: var(--codex-plus-switch-off); }
      .codex-plus-feature-lab .cpl-switch::after {
        content: ""; position: absolute; top: 2px; left: 2px; width: 16px; height: 16px;
        border-radius: 50%; background: var(--codex-plus-switch-thumb);
        box-shadow: var(--switch-thumb-shadow, 0 1px 2px rgba(0,0,0,.2)); transition: transform .15s ease;
      }
      .codex-plus-feature-lab .cpl-switch[aria-checked="true"],
      .codex-plus-feature-lab .cpl-switch[aria-checked="true"]:hover:not(:disabled) { background: var(--codex-plus-switch-on); }
      .codex-plus-feature-lab .cpl-switch[aria-checked="true"]::after { transform: translateX(12px); background: var(--switch-thumb-color-checked, var(--codex-plus-switch-thumb)); }
      .codex-plus-feature-lab .cpl-empty { padding: 22px 0; color: var(--codex-plus-text-secondary); }
      .codex-plus-feature-lab .cpl-note {
        color: var(--codex-plus-text-tertiary); font-size: 12px; line-height: 16px;
      }
    `;
  }

  function codexPlusFeatureLabEnsureStyles() {
    if (typeof ensureCodexPlusScopedStyle === "function") {
      ensureCodexPlusScopedStyle("codex-plus-feature-lab-style", codexPlusFeatureLabStyles(), "feature-lab");
    }
  }

  /** 「Codex 实验开关」页签：app-server 的 experimentalFeature。渲染是瞬态，每次打开都重新拉列表。 */
  function codexPlusFeatureLabRenderFeatures({ container, ctx }) {
    if (!container) return;
    const root = document.createElement("div");
    root.className = "cpl-panel";
    root.setAttribute("data-codex-plus-ext", "feature-lab");
    root.innerHTML = `
      <p class="cpl-sub">Codex app-server 暴露的全部实验开关。改动写入 config.toml 的 <code>features.&lt;name&gt;</code>，重启 Codex 后生效。</p>
      <div class="cpl-toolbar">
        <input type="search" placeholder="搜索名称或说明" aria-label="搜索 feature" />
        <span class="cpl-stage-menu-slot"></span>
        <label class="cpl-known">
          <input type="checkbox" class="cpl-known-input" />
          只看常用
        </label>
        <button type="button" class="cpl-reload">重新读取</button>
        <span class="cpl-count"></span>
      </div>
      <div class="cpl-status" role="status"></div>
      <div class="cpl-list"></div>
      <div class="cpl-note">开发中 / 已弃用的 feature 可能让会话异常或丢失数据。中文说明由 Codex++ 补充，服务端带了说明时以服务端为准。服务端校验的能力（云端任务、真实配额）不受这里影响。</div>
    `;
    container.replaceChildren(root);

    const search = root.querySelector("input[type=search]");
    const stageMenuSlot = root.querySelector(".cpl-stage-menu-slot");
    const reload = root.querySelector(".cpl-reload");
    const status = root.querySelector(".cpl-status");
    const count = root.querySelector(".cpl-count");
    const list = root.querySelector(".cpl-list");
    const knownOnly = root.querySelector(".cpl-known-input");
    const state = { features: [], query: "", stage: "all", knownOnly: false, loading: false };
    const stageMenu = codexPlusCreateSelectMenu({
      value: state.stage,
      ariaLabel: "按阶段过滤",
      options: [
        ["all", "全部阶段"],
        ["stable", "稳定"],
        ["beta", "Beta"],
        ["underDevelopment", "开发中"],
        ["deprecated", "已弃用"],
      ],
      onChange: (value) => {
        state.stage = value;
        draw();
      },
    });
    stageMenuSlot.replaceWith(stageMenu.element);

    const setStatus = (message, tone = "") => {
      if (!status.isConnected) return;
      status.textContent = message || "";
      status.dataset.tone = tone;
    };

    const visibleFeatures = () => {
      const query = state.query.trim().toLowerCase();
      return state.features.filter((feature) => {
        if (state.stage !== "all" && feature.stage !== state.stage) return false;
        if (state.knownOnly && !feature.known) return false;
        if (!query) return true;
        return `${feature.name} ${feature.title} ${feature.description}`.toLowerCase().includes(query);
      });
    };

    const draw = () => {
      if (!list.isConnected) return;
      const features = visibleFeatures();
      count.textContent = state.loading
        ? ""
        : `${features.length} / ${state.features.length} 项`;
      if (!features.length) {
        list.innerHTML = `<div class="cpl-empty">${state.loading ? "正在读取…" : "没有匹配的 feature"}</div>`;
        return;
      }
      const fragment = document.createDocumentFragment();
      for (const feature of features) {
        const row = document.createElement("div");
        row.className = "cpl-row";
        row.dataset.enabled = feature.enabled ? "true" : "false";
        row.dataset.name = feature.name;

        const main = document.createElement("div");
        main.className = "cpl-main";
        const title = document.createElement("div");
        title.className = "cpl-title";
        const titleText = document.createElement("span");
        titleText.textContent = feature.title;
        const name = document.createElement("span");
        name.className = "cpl-name";
        name.textContent = feature.name;
        const stage = document.createElement("span");
        stage.className = "cpl-stage";
        stage.dataset.tone = codexPlusFeatureLabStageMeta[feature.stage]?.tone || "dev";
        stage.textContent = codexPlusFeatureLabStageMeta[feature.stage]?.label || feature.stage;
        title.append(titleText, name, stage);
        if (feature.known) {
          const badge = document.createElement("span");
          badge.className = "cpl-stage";
          badge.dataset.tone = "known";
          badge.textContent = "常用";
          title.appendChild(badge);
        }

        const desc = document.createElement("div");
        desc.className = "cpl-desc";
        desc.textContent = feature.description || "（没有说明）";

        const meta = document.createElement("div");
        meta.className = "cpl-meta";
        const defaultText = feature.defaultEnabled ? "开" : "关";
        meta.textContent = `默认${defaultText}`;

        main.append(title, desc, meta);
        if (feature.pushNote) {
          const push = document.createElement("div");
          push.className = "cpl-meta cpl-push-note";
          push.textContent = feature.pushNote;
          main.appendChild(push);
        }

        const toggle = document.createElement("button");
        toggle.type = "button";
        toggle.className = "cpl-switch";
        toggle.setAttribute("role", "switch");
        toggle.setAttribute("aria-checked", feature.enabled ? "true" : "false");
        toggle.setAttribute("aria-label", `${feature.title} 开关`);
        toggle.disabled = feature.locked;
        toggle.addEventListener("click", () => {
          void toggleFeature(feature, toggle);
        });

        row.append(main, toggle);
        fragment.appendChild(row);
      }
      list.replaceChildren(fragment);
    };

    const toggleFeature = async (feature, button) => {
      if (state.loading || feature.locked) return;
      const next = !feature.enabled;
      if (next && feature.risky) {
        const answer = await ctx.ask({
          title: `开启「${feature.title}」？`,
          message: `该 feature 标记为「${codexPlusFeatureLabStageMeta[feature.stage]?.label || feature.stage}」，可能让会话异常或丢失数据。确定要打开吗？`,
          options: [{ value: "enable", label: "仍然开启" }],
        });
        if (!answer || answer.value !== "enable") return;
      }
      button.disabled = true;
      setStatus(`正在写入 features.${feature.name}…`);
      try {
        const client = await codexPlusAppServerClient("local");
        await codexPlusFeatureLabWrite(client, feature, next);
        // 写入静默接受不等于生效：回读一次，按实际值给准话。
        const actual = await codexPlusFeatureLabVerify(client, feature.name).catch(() => null);
        if (actual === null) {
          feature.enabled = next;
          setStatus(`已写入 features.${feature.name} = ${next}，但列表里没有这一项，无法确认是否生效。`, "warn");
        } else if (actual === next) {
          feature.enabled = next;
          setStatus(`已${next ? "开启" : "关闭"} ${feature.name}，重启 Codex 后生效。`, "ok");
        } else {
          feature.enabled = actual;
          setStatus(
            `features.${feature.name} 已写入，但当前版本不接受这个开关（仍为${actual ? "开" : "关"}）。`
            + "该 feature 可能已在本版本移除或合并到别的开关里。",
            "warn",
          );
        }
        button.setAttribute("aria-checked", feature.enabled ? "true" : "false");
        button.closest(".cpl-row")?.setAttribute("data-enabled", feature.enabled ? "true" : "false");
      } catch (error) {
        setStatus(`写入失败：${error?.message || error}`, "error");
      } finally {
        button.disabled = feature.locked || state.loading;
      }
    };

    const load = async () => {
      state.loading = true;
      reload.disabled = true;
      setStatus("正在读取 feature 列表…");
      draw();
      try {
        const client = await codexPlusAppServerClient("local");
        state.features = await codexPlusFeatureLabFetch(client);
        state.loading = false;
        setStatus(state.features.length ? "" : "app-server 没有返回 feature。", state.features.length ? "" : "error");
      } catch (error) {
        state.loading = false;
        state.features = [];
        setStatus(`读取失败：${error?.message || error}`, "error");
      } finally {
        reload.disabled = false;
        draw();
      }
    };

    let searchTimer = null;
    search.addEventListener("input", () => {
      state.query = search.value;
      clearTimeout(searchTimer);
      searchTimer = setTimeout(() => {
        searchTimer = null;
        draw();
      }, 120);
    });
    knownOnly.addEventListener("change", () => {
      state.knownOnly = knownOnly.checked;
      draw();
    });
    reload.addEventListener("click", () => void load());
    void load();
  }

  const codexPlusStatsigLabChoiceLabels = {
    default: "跟随默认",
    on: "强制打开",
    off: "强制关闭",
    native: "不覆盖（用原值）",
  };
  const codexPlusStatsigLabRiskLabels = { low: "低风险", medium: "中风险", high: "高风险" };

  /** 某个开关在逐项覆盖里的选择；没设过就是 default。 */
  function codexPlusStatsigLabChoice(overrides, id) {
    const value = overrides && typeof overrides === "object" ? overrides[id] : undefined;
    return value === "on" || value === "off" || value === "native" ? value : "default";
  }

  /** 改一个开关的选择，返回新的整份覆盖表（default = 删掉这一项）。不改入参。 */
  function codexPlusStatsigLabNextOverrides(overrides, id, choice) {
    const next = {};
    for (const [key, value] of Object.entries(overrides && typeof overrides === "object" ? overrides : {})) {
      if (/^\d{1,12}$/.test(key) && (value === "on" || value === "off" || value === "native")) next[key] = value;
    }
    if (!/^\d{1,12}$/.test(String(id))) return next;
    if (choice === "on" || choice === "off" || choice === "native") next[String(id)] = choice;
    else delete next[String(id)];
    return next;
  }

  /** 「默认」这一档实际是什么：清单里 defaultOverride=true 是强制打开，否则不覆盖。 */
  function codexPlusStatsigLabDefaultLabel(entry) {
    return entry?.defaultOverride === true ? "强制打开" : "不覆盖";
  }

  /** 页面上「其他开关」一栏：记录到的 + 手动覆盖过但不在清单里的，去掉清单已有的。 */
  function codexPlusStatsigLabUnknownRows(catalog, overrides, log) {
    const known = new Set((catalog || []).map((entry) => String(entry.id)));
    const rows = new Map();
    for (const entry of log || []) {
      const id = String(entry?.id || "");
      if (!/^\d{1,12}$/.test(id) || known.has(id)) continue;
      rows.set(id, { id, native: typeof entry.native === "boolean" ? entry.native : null, count: entry.count || 0 });
    }
    for (const id of Object.keys(overrides || {})) {
      if (!/^\d{1,12}$/.test(id) || known.has(id) || rows.has(id)) continue;
      rows.set(id, { id, native: null, count: 0 });
    }
    return [...rows.values()].sort((left, right) => right.count - left.count || left.id.localeCompare(right.id));
  }

  function codexPlusStatsigLabBackendSettings() {
    return typeof codexPlusBackendSettings === "object" && codexPlusBackendSettings ? codexPlusBackendSettings : {};
  }

  async function codexPlusStatsigLabSave(key, value) {
    if (typeof setBackendSetting !== "function") throw new Error("Codex++ 设置还没就绪");
    if (await setBackendSetting(key, value) === false) throw new Error("未能保存 Codex++ 设置");
  }

  /** 「Statsig 开关」页签。 */
  function codexPlusStatsigLabRender({ container, ctx }) {
    if (!container) return;
    const root = document.createElement("div");
    root.className = "cpl-panel";
    root.setAttribute("data-codex-plus-ext", "feature-lab");
    root.innerHTML = `
      <p class="cpl-sub">Codex 界面与内置插件的可用性大多由 Statsig 远程开关决定。这里可逐项覆盖，只改本机界面与本地插件能力，服务端能力（云端任务、真实配额）不变。选择保存在 Codex++ 设置里，<b>重新加载 Codex 页面后生效</b>。</p>
      <div class="cpl-row cpl-master">
        <div class="cpl-main">
          <div class="cpl-title"><span>总开关：Statsig 界面增强</span></div>
          <div class="cpl-desc cpl-master-desc"></div>
        </div>
        <button type="button" class="cpl-switch cpl-master-switch" role="switch" aria-label="Statsig 界面增强总开关"></button>
      </div>
      <div class="cpl-toolbar">
        <button type="button" class="cpl-preset-ui">${codexPlusStatsigLabPresets.ui.label}</button>
        <button type="button" class="cpl-preset-bundled">${codexPlusStatsigLabPresets.bundled.label}</button>
        <button type="button" class="cpl-reset-all">全部恢复默认</button>
        <button type="button" class="cpl-page-reload">重新加载 Codex 页面</button>
      </div>
      <div class="cpl-status" role="status"></div>
      <h3>已知开关</h3>
      <div class="cpl-toolbar">
        <input type="search" class="cpl-gate-search" placeholder="搜索开关名称、ID 或说明" aria-label="搜索 Statsig 开关" />
        <span class="cpl-risk-menu-slot"></span>
        <span class="cpl-count cpl-known-count"></span>
      </div>
      <div class="cpl-list cpl-known-list"></div>
      <h3>页面查询过的其他开关</h3>
      <p class="cpl-sub">开始记录后在 Codex 里切几个页面（设置、会话、命令面板），这里会列出页面实际查询过、但不在上面清单里的开关和它们的原值。作用不明，覆盖前请自行确认。</p>
      <div class="cpl-toolbar">
        <button type="button" class="cpl-record">开始记录</button>
        <button type="button" class="cpl-record-clear">清空记录</button>
        <span class="cpl-count cpl-record-count"></span>
      </div>
      <div class="cpl-list cpl-unknown-list"></div>
    `;
    container.replaceChildren(root);

    const masterSwitch = root.querySelector(".cpl-master-switch");
    const masterDesc = root.querySelector(".cpl-master-desc");
    const presetUiBtn = root.querySelector(".cpl-preset-ui");
    const presetBundledBtn = root.querySelector(".cpl-preset-bundled");
    const resetAllBtn = root.querySelector(".cpl-reset-all");
    const status = root.querySelector(".cpl-status");
    const gateSearch = root.querySelector(".cpl-gate-search");
    const riskMenuSlot = root.querySelector(".cpl-risk-menu-slot");
    const knownCount = root.querySelector(".cpl-known-count");
    const knownList = root.querySelector(".cpl-known-list");
    const unknownList = root.querySelector(".cpl-unknown-list");
    const recordButton = root.querySelector(".cpl-record");
    const recordClear = root.querySelector(".cpl-record-clear");
    const recordCount = root.querySelector(".cpl-record-count");
    const pageReload = root.querySelector(".cpl-page-reload");
    const filterState = { query: "", risk: "all" };

    const riskMenu = codexPlusCreateSelectMenu({
      value: filterState.risk,
      ariaLabel: "按风险过滤",
      options: [
        ["all", "全部风险"],
        ["low", "低风险"],
        ["medium", "中风险"],
        ["high", "高风险"],
      ],
      onChange: (value) => {
        filterState.risk = value;
        drawKnown();
      },
    });
    riskMenuSlot.replaceWith(riskMenu.element);

    const setStatus = (message, tone = "") => {
      if (!status.isConnected) return;
      status.textContent = message || "";
      status.dataset.tone = tone;
    };
    const masterOn = () => codexPlusStatsigLabBackendSettings().codexAppStatsigOverrides === true;
    const userOverrides = () => (typeof codexPlusStatsigUserGateOverrides === "function" ? codexPlusStatsigUserGateOverrides() : {});
    const catalog = () => (typeof codexPlusStatsigGateCatalog === "function" ? codexPlusStatsigGateCatalog() : []);
    const effective = () => (typeof codexPlusStatsigGateOverrides === "function" ? codexPlusStatsigGateOverrides() : {});
    const activeOverrides = () => (
      typeof codexPlusStatsigActiveGateOverrides === "function"
        ? codexPlusStatsigActiveGateOverrides()
        : (masterOn() ? effective() : {})
    );
    const nativeValue = (id) => (typeof codexPlusStatsigNativeGateValue === "function" ? codexPlusStatsigNativeGateValue(id) : null);
    const onOff = (value) => (value === true ? "开" : value === false ? "关" : "未读取");

    const drawMaster = () => {
      const on = masterOn();
      masterSwitch.setAttribute("aria-checked", on ? "true" : "false");
      masterDesc.textContent = on
        ? "已打开：下面的覆盖在页面重新加载后生效。"
        : "已关闭：下面的选择会保存，但打开总开关前都不生效（原值照常显示）。";
    };

    /** 预设已全部打开时按钮变成「恢复：…」，再点一次撤回；没有逐项覆盖时「全部恢复默认」不可点（#3957）。 */
    const drawPresets = () => {
      const overrides = userOverrides();
      for (const [button, preset] of [
        [presetUiBtn, codexPlusStatsigLabPresets.ui],
        [presetBundledBtn, codexPlusStatsigLabPresets.bundled],
      ]) {
        const applied = codexPlusFeatureLabGateIdsAllOn(overrides, preset.gates);
        button.textContent = applied ? preset.undoLabel : preset.label;
        button.setAttribute("aria-pressed", applied ? "true" : "false");
      }
      resetAllBtn.disabled = Object.keys(overrides).length === 0;
    };

    const buildRow = ({ id, title, description, note, risk, defaultLabel, native, extra }) => {
      const overrides = userOverrides();
      const choice = codexPlusStatsigLabChoice(overrides, id);
      const activeMap = activeOverrides();
      const now = Object.prototype.hasOwnProperty.call(activeMap, id) ? activeMap[id] === true : native;

      const row = document.createElement("div");
      row.className = "cpl-row";
      row.dataset.gate = id;
      row.dataset.enabled = now === true ? "true" : "false";
      const main = document.createElement("div");
      main.className = "cpl-main";
      const head = document.createElement("div");
      head.className = "cpl-title";
      const titleText = document.createElement("span");
      titleText.textContent = title;
      const idText = document.createElement("span");
      idText.className = "cpl-name";
      idText.textContent = id;
      head.append(titleText, idText);
      if (risk) {
        const badge = document.createElement("span");
        badge.className = "cpl-stage";
        badge.dataset.tone = risk === "high" ? "removed" : risk === "medium" ? "beta" : "stable";
        badge.textContent = codexPlusStatsigLabRiskLabels[risk] || risk;
        head.appendChild(badge);
      }
      main.appendChild(head);
      if (description) {
        const desc = document.createElement("div");
        desc.className = "cpl-desc";
        desc.textContent = description;
        main.appendChild(desc);
      }
      if (note) {
        const warn = document.createElement("div");
        warn.className = "cpl-warn";
        warn.textContent = note;
        main.appendChild(warn);
      }
      const meta = document.createElement("div");
      meta.className = "cpl-meta";
      meta.textContent = `原值：${onOff(native)} · 现在：${onOff(now)} · 默认：${defaultLabel}${extra ? ` · ${extra}` : ""}`;
      main.appendChild(meta);

      const choiceMenu = codexPlusCreateSelectMenu({
        value: choice,
        ariaLabel: `${title} 覆盖方式`,
        options: ["default", "on", "off", "native"].map((value) => [
          value,
          value === "default" ? `跟随默认（${defaultLabel}）` : codexPlusStatsigLabChoiceLabels[value],
        ]),
        onChange: (nextChoice) => void changeChoice({ id, title, risk, note, unknown: !risk }, choiceMenu, nextChoice),
      });
      row.append(main, choiceMenu.element);
      return row;
    };

    const drawKnown = () => {
      if (!knownList.isConnected) return;
      const allEntries = catalog();
      const entries = codexPlusStatsigLabFilterCatalog(allEntries, filterState.query, filterState.risk);
      knownCount.textContent = allEntries.length ? `${entries.length} / ${allEntries.length} 项` : "";
      if (!allEntries.length) {
        knownList.innerHTML = '<div class="cpl-empty">没有拿到开关清单（Codex++ 注入配置缺失）。</div>';
        return;
      }
      if (!entries.length) {
        knownList.innerHTML = '<div class="cpl-empty">没有匹配的 Statsig 开关。</div>';
        return;
      }
      knownList.replaceChildren(...entries.map((entry) => buildRow({
        id: String(entry.id),
        title: String(entry.title || entry.id),
        description: typeof entry.description === "string" ? entry.description : "",
        note: typeof entry.note === "string" ? entry.note : "",
        risk: typeof entry.risk === "string" ? entry.risk : "low",
        defaultLabel: codexPlusStatsigLabDefaultLabel(entry),
        native: nativeValue(String(entry.id)),
      })));
    };

    const drawUnknown = () => {
      if (!unknownList.isConnected) return;
      const log = typeof codexPlusStatsigGateLog !== "undefined" ? [...codexPlusStatsigGateLog.values()] : [];
      const rows = codexPlusStatsigLabUnknownRows(catalog(), userOverrides(), log);
      const recording = typeof codexPlusStatsigRecording === "function" && codexPlusStatsigRecording();
      recordButton.textContent = recording ? "停止记录" : "开始记录";
      recordCount.textContent = log.length ? `已记录 ${log.length} 个开关查询，其中 ${rows.length} 个不在清单里` : "";
      if (!rows.length) {
        unknownList.innerHTML = `<div class="cpl-empty">${recording ? "正在记录…在 Codex 里切几个页面试试。" : "还没有记录。"}</div>`;
        return;
      }
      unknownList.replaceChildren(...rows.map((row) => buildRow({
        id: row.id,
        title: "未知开关",
        description: "",
        note: "",
        risk: "",
        defaultLabel: "不覆盖",
        native: row.native ?? nativeValue(row.id),
        extra: row.count ? `查询 ${row.count} 次` : "",
      })));
    };

    const drawAll = () => {
      drawMaster();
      drawPresets();
      drawKnown();
      drawUnknown();
    };

    /** 保存恢复后的覆盖表。总开关不动：它可能还管着用户自己选的其他项。 */
    const restoreOverrides = async (nextOverrides, button) => {
      const count = Object.keys(userOverrides()).length - Object.keys(nextOverrides).length;
      button.disabled = true;
      setStatus("正在保存…");
      try {
        await codexPlusStatsigLabSave("codexAppStatsigGateOverrides", nextOverrides);
        if (typeof codexPlusStatsigOverridesTick === "function") codexPlusStatsigOverridesTick();
        setStatus(`已把 ${count} 项开关恢复为跟随默认，点「重新加载 Codex 页面」后完整生效。`, "ok");
      } catch (error) {
        setStatus(`保存失败：${error?.message || error}`, "error");
      } finally {
        button.disabled = false;
        drawAll();
      }
    };

    const applyPreset = async (preset, button) => {
      if (codexPlusFeatureLabGateIdsAllOn(userOverrides(), preset.gates)) {
        await restoreOverrides(codexPlusFeatureLabRemoveGateIdsOn(userOverrides(), preset.gates), button);
        return;
      }
      button.disabled = true;
      setStatus(`正在应用「${preset.label}」…`);
      try {
        const nextOverrides = codexPlusFeatureLabMergeGateIdsOn(userOverrides(), preset.gates);
        await codexPlusStatsigLabSave("codexAppStatsigGateOverrides", nextOverrides);
        if (!masterOn()) {
          await codexPlusStatsigLabSave("codexAppStatsigOverrides", true);
        }
        if (typeof codexPlusStatsigOverridesTick === "function") codexPlusStatsigOverridesTick();
        setStatus(`已开启 ${preset.gates.length} 项开关并打开总开关，点「重新加载 Codex 页面」后完整生效。`, "ok");
      } catch (error) {
        setStatus(`应用失败：${error?.message || error}`, "error");
      } finally {
        button.disabled = false;
        drawAll();
      }
    };

    const changeChoice = async (gate, menu, choice) => {
      const previous = codexPlusStatsigLabChoice(userOverrides(), gate.id);
      if (choice === "on" && (gate.risk === "high" || gate.unknown)) {
        const answer = await ctx.ask({
          title: `强制打开「${gate.title}」？`,
          message: gate.unknown
            ? `开关 ${gate.id} 不在已知清单里，作用不明，可能让界面出现半成品功能或报错。确定要强制打开吗？`
            : `${gate.note || "这是高风险开关。"}确定要强制打开吗？`,
          options: [{ value: "on", label: "仍然打开" }],
        });
        if (!answer || answer.value !== "on") {
          menu.setValue(previous);
          return;
        }
      }
      menu.setDisabled(true);
      setStatus("正在保存…");
      try {
        await codexPlusStatsigLabSave("codexAppStatsigGateOverrides", codexPlusStatsigLabNextOverrides(userOverrides(), gate.id, choice));
        if (typeof codexPlusStatsigOverridesTick === "function") codexPlusStatsigOverridesTick();
        setStatus(masterOn()
          ? `已保存「${gate.title}」：${codexPlusStatsigLabChoiceLabels[choice]}。点「重新加载 Codex 页面」后生效。`
          : `已保存「${gate.title}」。总开关还关着，打开后才生效。`, "ok");
      } catch (error) {
        menu.setValue(previous);
        setStatus(`保存失败：${error?.message || error}`, "error");
      } finally {
        menu.setDisabled(false);
        drawAll();
      }
    };

    masterSwitch.addEventListener("click", async () => {
      const next = !masterOn();
      masterSwitch.disabled = true;
      setStatus("正在保存…");
      try {
        await codexPlusStatsigLabSave("codexAppStatsigOverrides", next);
        if (next && typeof codexPlusStatsigOverridesTick === "function") codexPlusStatsigOverridesTick();
        setStatus(`已${next ? "打开" : "关闭"}总开关，重新加载 Codex 页面后完整生效。`, "ok");
      } catch (error) {
        setStatus(`保存失败：${error?.message || error}`, "error");
      } finally {
        masterSwitch.disabled = false;
        drawAll();
      }
    });

    presetUiBtn.addEventListener("click", () => void applyPreset(codexPlusStatsigLabPresets.ui, presetUiBtn));
    presetBundledBtn.addEventListener("click", () => void applyPreset(codexPlusStatsigLabPresets.bundled, presetBundledBtn));
    resetAllBtn.addEventListener("click", async () => {
      const count = Object.keys(userOverrides()).length;
      if (!count) return;
      const answer = await ctx.ask({
        title: "把所有 Statsig 开关恢复默认？",
        message: `会清除 ${count} 项手动选择，包括两个解锁按钮打开的项和你逐项改过的项。总开关保持不变。`,
        options: [{ value: "reset", label: "全部恢复默认" }],
      });
      if (answer?.value === "reset") await restoreOverrides({}, resetAllBtn);
    });

    let searchTimer = null;
    gateSearch.addEventListener("input", () => {
      filterState.query = gateSearch.value;
      clearTimeout(searchTimer);
      searchTimer = setTimeout(() => {
        searchTimer = null;
        drawKnown();
      }, 120);
    });

    recordButton.addEventListener("click", () => {
      const next = !(typeof codexPlusStatsigRecording === "function" && codexPlusStatsigRecording());
      if (typeof codexPlusStatsigSetRecording === "function") codexPlusStatsigSetRecording(next);
      else window.__codexPlusStatsigRecording = next;
      if (next && typeof codexPlusStatsigOverridesTick === "function") codexPlusStatsigOverridesTick();
      drawUnknown();
    });
    recordClear.addEventListener("click", () => {
      if (typeof codexPlusStatsigGateLog !== "undefined") codexPlusStatsigGateLog.clear();
      drawUnknown();
    });
    pageReload.addEventListener("click", () => {
      window.location.reload();
    });

    drawAll();
    // 记录中时定期刷新「其他开关」；面板关掉（节点脱离文档）就停。
    const timer = setInterval(() => {
      if (!root.isConnected) {
        clearInterval(timer);
        return;
      }
      if (typeof codexPlusStatsigRecording === "function" && codexPlusStatsigRecording()) drawUnknown();
    }, 1500);
  }

  /** 「客户端隐藏设置」页签：读写 electron-persisted-atom-state + 实时控制 Mini/刘海浮窗。 */
  function codexPlusFeatureLabRenderClientSettings({ container }) {
    if (!container) return;
    const root = document.createElement("div");
    root.className = "cpl-panel";
    root.setAttribute("data-codex-plus-ext", "feature-lab");
    root.innerHTML = `
      <p class="cpl-sub">暴露 Codex Desktop 26.1201 已内置但默认隐藏的客户端配置（写入 <code>electron-persisted-atom-state</code>，通过原生桥接即时同步到所有窗口，无需修改安装包）。</p>
      <div class="cpl-row cpl-master">
        <div class="cpl-main">
          <div class="cpl-title">
            <span>Mini / 刘海浮窗控制</span>
            <span class="cpl-stage cpl-mini-badge" data-tone="dev">检测中</span>
          </div>
          <div class="cpl-desc">直接调用主进程 <code>avatar-overlay-open / close / hide</code> 呼出原生悬浮小窗（默认全局快捷键 <code>Alt+Space</code>；刘海切换 <code>Alt+C</code>；刘海语音 <code>Alt+V</code>）。</div>
        </div>
        <div class="cpl-actions">
          <button type="button" class="cpl-mini-toggle">打开 / 切换</button>
          <button type="button" class="cpl-mini-hide">隐藏</button>
          <button type="button" class="cpl-mini-close">关闭</button>
        </div>
      </div>
      <div class="cpl-toolbar">
        <input type="search" class="cpl-hidden-search" placeholder="搜索隐藏设置名称或 key" aria-label="搜索隐藏设置" />
        <button type="button" class="cpl-hidden-reload">重新读取</button>
        <span class="cpl-count cpl-hidden-count"></span>
      </div>
      <div class="cpl-status" role="status"></div>
      <div class="cpl-hidden-groups"></div>
    `;
    container.replaceChildren(root);

    const miniBadge = root.querySelector(".cpl-mini-badge");
    const miniToggleBtn = root.querySelector(".cpl-mini-toggle");
    const miniHideBtn = root.querySelector(".cpl-mini-hide");
    const miniCloseBtn = root.querySelector(".cpl-mini-close");
    const search = root.querySelector(".cpl-hidden-search");
    const reload = root.querySelector(".cpl-hidden-reload");
    const count = root.querySelector(".cpl-hidden-count");
    const status = root.querySelector(".cpl-status");
    const groupsEl = root.querySelector(".cpl-hidden-groups");

    const state = {
      atoms: {},
      query: "",
      loading: false,
      miniOpen: null,
      accountVisibility: null,
      accountId: null,
    };

    const setStatus = (message, tone = "") => {
      if (!status.isConnected) return;
      status.textContent = message || "";
      status.dataset.tone = tone;
    };

    const drawMiniBadge = () => {
      if (!miniBadge.isConnected) return;
      if (state.miniOpen === true) {
        miniBadge.textContent = "已打开";
        miniBadge.dataset.tone = "stable";
      } else if (state.miniOpen === false) {
        miniBadge.textContent = "未打开";
        miniBadge.dataset.tone = "dev";
      } else {
        miniBadge.textContent = "就绪";
        miniBadge.dataset.tone = "known";
      }
    };

    const runMiniAction = async (type, extra = {}) => {
      setStatus("正在通知 Codex 主进程…");
      try {
        await codexPlusFeatureLabSendHostMessage({ type, ...extra });
        const nextOpen = await codexPlusFeatureLabQueryMiniState();
        if (typeof nextOpen === "boolean") state.miniOpen = nextOpen;
        drawMiniBadge();
        setStatus(
          type === "avatar-overlay-open"
            ? "已切换 Mini 浮窗显示状态。"
            : type === "avatar-overlay-hide"
              ? "已隐藏 Mini 浮窗。"
              : "已关闭 Mini 浮窗。",
          "ok",
        );
      } catch (error) {
        setStatus(`操作失败：${error?.message || error}`, "error");
      }
    };

    const readSpecValue = (spec) => {
      if (Object.prototype.hasOwnProperty.call(state.atoms, spec.key) && state.atoms[spec.key] !== undefined) {
        const value = state.atoms[spec.key];
        return { value, custom: !codexPlusFeatureLabValueEquals(value, spec.defaultValue) };
      }
      return { value: spec.defaultValue, custom: false };
    };

    const updateAccountReasoningEfforts = async ({ patch = null, reset = false } = {}) => {
      setStatus("正在更新推理档位偏好…");
      try {
        const visibility = await codexPlusFeatureLabUpdateAccountReasoningEffortVisibility({ patch, reset });
        state.accountVisibility = { active: true, visibility };
        setStatus(
          reset
            ? "已将「可用推理强度档位」恢复默认并回读（如当前窗口新会话未立即生效，可重新加载 Codex 页面）。"
            : "已更新「可用推理强度档位」并回读（如当前窗口新会话未立即生效，可重新加载 Codex 页面）。",
          "ok",
        );
      } catch (error) {
        setStatus(`写入失败：${error?.message || error}`, "error");
      } finally {
        draw();
      }
    };

    const updateAtom = async (spec, nextValue, { deleted = false } = {}) => {
      setStatus(`正在写入 ${spec.key}…`);
      try {
        await codexPlusFeatureLabWritePersistedAtom(spec.key, nextValue, {
          deleted,
          defaultValue: spec.defaultValue,
        });
        if (deleted) delete state.atoms[spec.key];
        else state.atoms[spec.key] = nextValue;
        if (spec.key === "show-ultra-in-model-picker-slider" || spec.key === "show-persistent-in-model-picker-slider") {
          const ultraEnabled = spec.key === "show-ultra-in-model-picker-slider"
            ? (deleted ? spec.defaultValue === true : nextValue === true)
            : state.atoms["show-ultra-in-model-picker-slider"] === true;
          const persistentEnabled = spec.key === "show-persistent-in-model-picker-slider"
            ? (deleted ? spec.defaultValue === true : nextValue === true)
            : state.atoms["show-persistent-in-model-picker-slider"] === true;
          if (ultraEnabled) {
            // 若用户此前存过不含 ultra 的推理档位列表，自动补入 ultra；未存过或关闭时不动它。
            const nextEfforts = codexPlusFeatureLabEnsureUltraInReasoningEfforts(state.atoms["enabled-reasoning-efforts"]);
            if (nextEfforts) {
              try {
                await codexPlusFeatureLabWritePersistedAtom("enabled-reasoning-efforts", nextEfforts);
                state.atoms["enabled-reasoning-efforts"] = nextEfforts;
              } catch {}
            }
          }
          if (persistentEnabled) {
            const nextEfforts = codexPlusFeatureLabEnsurePersistentInReasoningEfforts(state.atoms["enabled-reasoning-efforts"]);
            if (nextEfforts) {
              try {
                await codexPlusFeatureLabWritePersistedAtom("enabled-reasoning-efforts", nextEfforts);
                state.atoms["enabled-reasoning-efforts"] = nextEfforts;
              } catch {}
            }
          }
          if (nextValue === true && state.accountVisibility?.active === true) {
            const effort = spec.key === "show-ultra-in-model-picker-slider" ? "ultra" : "persistent";
            const enabled = Array.isArray(state.accountVisibility.visibility?.enabled)
              ? state.accountVisibility.visibility.enabled
              : [];
            if (!enabled.includes(effort)) {
              try {
                const visibility = await codexPlusFeatureLabUpdateAccountReasoningEffortVisibility({
                  patch: { [effort]: true },
                });
                state.accountVisibility = { active: true, visibility };
              } catch {}
            }
          }
          if (typeof codexPlusStatsigSetUltraSliderEnabled === "function") {
            codexPlusStatsigSetUltraSliderEnabled(ultraEnabled);
          }
          if (typeof codexPlusStatsigSetPersistentSliderEnabled === "function") {
            codexPlusStatsigSetPersistentSliderEnabled(persistentEnabled);
          }
        }
        setStatus(
          deleted
            ? `已将「${spec.title}」恢复默认。`
            : `已更新「${spec.title}」（已同步到 Codex 窗口）。`,
          "ok",
        );
      } catch (error) {
        setStatus(`写入失败：${error?.message || error}`, "error");
      } finally {
        draw();
      }
    };

    const draw = () => {
      if (!groupsEl.isConnected) return;
      const q = state.query.trim().toLowerCase();
      const matched = codexPlusFeatureLabHiddenSettingSpecs.filter((spec) => {
        if (!q) return true;
        return `${spec.group} ${spec.key} ${spec.title} ${spec.description} ${spec.hint || ""}`.toLowerCase().includes(q);
      });
      count.textContent = state.loading ? "" : `${matched.length} / ${codexPlusFeatureLabHiddenSettingSpecs.length} 项`;
      if (!matched.length) {
        groupsEl.innerHTML = `<div class="cpl-list"><div class="cpl-empty">${state.loading ? "正在读取…" : "没有匹配的隐藏设置"}</div></div>`;
        return;
      }

      const byGroup = new Map();
      for (const spec of matched) {
        if (!byGroup.has(spec.group)) byGroup.set(spec.group, []);
        byGroup.get(spec.group).push(spec);
      }

      const fragment = document.createDocumentFragment();
      for (const [groupName, specs] of byGroup.entries()) {
        const heading = document.createElement("h3");
        heading.textContent = groupName;
        const list = document.createElement("div");
        list.className = "cpl-list";

        for (const spec of specs) {
          const base = readSpecValue(spec);
          const effortsControl = spec.kind === "efforts"
            ? codexPlusFeatureLabResolveReasoningEffortControl({
                atoms: state.atoms,
                spec,
                accountVisibility: state.accountVisibility,
                accountId: state.accountId,
              })
            : null;
          const value = effortsControl ? effortsControl.value : base.value;
          const custom = effortsControl ? effortsControl.custom : base.custom;
          const effectiveHint = effortsControl ? effortsControl.hint : (spec.hint || "");
          const row = document.createElement("div");
          row.className = "cpl-row";
          row.dataset.atomKey = spec.key;

          const main = document.createElement("div");
          main.className = "cpl-main";
          const head = document.createElement("div");
          head.className = "cpl-title";
          const titleEl = document.createElement("span");
          titleEl.textContent = spec.title;
          const keyEl = document.createElement("span");
          keyEl.className = "cpl-name";
          keyEl.textContent = spec.key;
          head.append(titleEl, keyEl);
          if (effortsControl?.badge) {
            const scopeTag = document.createElement("span");
            scopeTag.className = "cpl-stage";
            scopeTag.dataset.tone = effortsControl.disabled ? "dev" : "stable";
            scopeTag.textContent = effortsControl.badge;
            head.appendChild(scopeTag);
          }
          if (custom) {
            const tag = document.createElement("span");
            tag.className = "cpl-stage";
            tag.dataset.tone = "known";
            tag.textContent = "已自定义";
            head.appendChild(tag);
          }

          const desc = document.createElement("div");
          desc.className = "cpl-desc";
          desc.textContent = spec.description;
          main.append(head, desc);

          if (effectiveHint) {
            const hint = document.createElement("div");
            hint.className = "cpl-hint";
            hint.textContent = effectiveHint;
            main.appendChild(hint);
          }

          if (spec.kind === "efforts") {
            const chips = document.createElement("div");
            chips.className = "cpl-chips";
            const active = new Set(Array.isArray(value) ? value : spec.defaultValue);
            const visibleActiveCount = codexPlusFeatureLabReasoningEfforts.filter((item) => active.has(item.id)).length;
            for (const effort of codexPlusFeatureLabReasoningEfforts) {
              const pressed = active.has(effort.id);
              const chip = document.createElement("button");
              chip.type = "button";
              chip.className = "cpl-chip";
              chip.textContent = effort.label;
              chip.setAttribute("aria-pressed", pressed ? "true" : "false");
              if (effortsControl?.disabled) {
                chip.disabled = true;
                chip.setAttribute("aria-disabled", "true");
              } else {
                chip.addEventListener("click", () => {
                  if (effortsControl?.mode === "virtual-account") {
                    if (pressed && visibleActiveCount <= 1) return;
                    void updateAccountReasoningEfforts({ patch: { [effort.id]: !pressed } });
                    return;
                  }
                  const next = codexPlusFeatureLabNextReasoningEfforts([...active], effort.id, !pressed);
                  void updateAtom(spec, next);
                });
              }
              chips.appendChild(chip);
            }
            main.appendChild(chips);
          }

          const actions = document.createElement("div");
          actions.className = "cpl-actions";

          if (spec.kind === "boolean") {
            const checked = value === true;
            const toggle = document.createElement("button");
            toggle.type = "button";
            toggle.className = "cpl-switch";
            toggle.setAttribute("role", "switch");
            toggle.setAttribute("aria-checked", checked ? "true" : "false");
            toggle.setAttribute("aria-label", `${spec.title} 开关`);
            toggle.addEventListener("click", () => void updateAtom(spec, !checked));
            actions.appendChild(toggle);
          } else if (spec.kind === "enum" || spec.kind === "number-enum") {
            const strVal = String(value ?? spec.defaultValue);
            const options = spec.options.some(([v]) => v === strVal)
              ? spec.options
              : [[strVal, `当前值（${strVal}）`], ...spec.options];
            const menu = codexPlusCreateSelectMenu({
              value: strVal,
              ariaLabel: spec.title,
              options,
              onChange: (nextStr) => {
                const parsed = spec.kind === "number-enum" ? Number(nextStr) : nextStr;
                void updateAtom(spec, parsed);
              },
            });
            actions.appendChild(menu.element);
          }

          if (custom) {
            const reset = document.createElement("button");
            reset.type = "button";
            reset.textContent = "恢复默认";
            reset.addEventListener("click", () => {
              if (effortsControl?.mode === "virtual-account") {
                void updateAccountReasoningEfforts({ reset: true });
                return;
              }
              void updateAtom(spec, undefined, { deleted: true });
            });
            actions.appendChild(reset);
          }

          row.append(main, actions);
          list.appendChild(row);
        }

        fragment.append(heading, list);
      }
      groupsEl.replaceChildren(fragment);
    };

    const load = async () => {
      state.loading = true;
      reload.disabled = true;
      setStatus("正在读取客户端隐藏设置…");
      draw();
      try {
        const [atoms, miniOpen, accountVisibility] = await Promise.all([
          codexPlusFeatureLabReadPersistedAtoms(),
          codexPlusFeatureLabQueryMiniState(),
          codexPlusFeatureLabReadAccountReasoningEffortVisibility(),
        ]);
        state.atoms = atoms || {};
        if (codexPlusFeatureLabLastPersistedAtomsReadOk) {
          const repaired = codexPlusFeatureLabRepairLocalReasoningEfforts(state.atoms);
          if (repaired) {
            try {
              await codexPlusFeatureLabWritePersistedAtom("enabled-reasoning-efforts", repaired);
              state.atoms["enabled-reasoning-efforts"] = repaired;
            } catch {}
          }
        }
        if (codexPlusFeatureLabLastPersistedAtomsReadOk && typeof codexPlusStatsigSetUltraSliderEnabled === "function") {
          codexPlusStatsigSetUltraSliderEnabled(state.atoms["show-ultra-in-model-picker-slider"] === true);
        }
        if (codexPlusFeatureLabLastPersistedAtomsReadOk && typeof codexPlusStatsigSetPersistentSliderEnabled === "function") {
          codexPlusStatsigSetPersistentSliderEnabled(state.atoms["show-persistent-in-model-picker-slider"] === true);
        }
        state.miniOpen = miniOpen;
        state.accountVisibility = await codexPlusFeatureLabRepairAccountReasoningEfforts(
          state.atoms,
          accountVisibility,
        );
        state.accountId = codexPlusFeatureLabDetectAccountId();
        state.loading = false;
        setStatus("");
      } catch (error) {
        state.loading = false;
        setStatus(`读取失败：${error?.message || error}`, "error");
      } finally {
        reload.disabled = false;
        drawMiniBadge();
        draw();
      }
    };

    miniToggleBtn.addEventListener("click", () => void runMiniAction("avatar-overlay-open"));
    miniHideBtn.addEventListener("click", () => void runMiniAction("avatar-overlay-hide"));
    miniCloseBtn.addEventListener("click", () => void runMiniAction("avatar-overlay-close"));
    reload.addEventListener("click", () => void load());
    let searchTimer = null;
    search.addEventListener("input", () => {
      state.query = search.value;
      clearTimeout(searchTimer);
      searchTimer = setTimeout(() => {
        searchTimer = null;
        draw();
      }, 120);
    });
    void load();
  }

  /** 「内置插件套件」页签：一键解锁并管理 26.1201 随包自带的 openai-bundled 官方插件。 */
  function codexPlusFeatureLabRenderBundledPlugins({ container }) {
    if (!container) return;
    const root = document.createElement("div");
    root.className = "cpl-panel";
    root.setAttribute("data-codex-plus-ext", "feature-lab");
    root.innerHTML = `
      <p class="cpl-sub">Codex Desktop 安装包内已经自带全套官方本地插件（<code>openai-bundled</code>），无需联网下载；很多套件在 API Key 模式下仅被 Statsig 门控隐藏。点「解锁前置开关」会自动配置对应 Statsig 开关与 <code>features.*</code>。</p>
      <div class="cpl-toolbar">
        <button type="button" class="cpl-bundled-unlock-all">一键解锁全部套件</button>
        <button type="button" class="cpl-bundled-host-reload">通知主进程重载内置插件</button>
        <button type="button" class="cpl-bundled-refresh">刷新状态</button>
        <button type="button" class="cpl-bundled-page-reload">重新加载 Codex 页面</button>
      </div>
      <div class="cpl-status" role="status"></div>
      <div class="cpl-list cpl-bundled-list"></div>
      <div class="cpl-note">部分 macOS 插件（Record &amp; Replay、Computer History、Computer Use、Messages）依赖系统隐私授权（屏幕录制 / 辅助功能）；解锁前置开关后请重新加载页面，让主进程把对应插件物化进当前 Codex 目录。纯 API 登录未开启「解锁更多入口」时 Codex 原生会提示 computer use is unavailable，请先在「连接与供应商 → Codex 登录身份」开启「解锁更多入口」并重启 Codex，或登录 ChatGPT 账号；Claude Code 等其他客户端可在 Codex++ 管理器的「Computer Use」页接入 codex-plus-cu。</div>
    `;
    container.replaceChildren(root);

    const unlockAllBtn = root.querySelector(".cpl-bundled-unlock-all");
    const hostReloadBtn = root.querySelector(".cpl-bundled-host-reload");
    const refreshBtn = root.querySelector(".cpl-bundled-refresh");
    const pageReloadBtn = root.querySelector(".cpl-bundled-page-reload");
    const status = root.querySelector(".cpl-status");
    const list = root.querySelector(".cpl-bundled-list");

    const state = {
      loading: false,
      marketplacePath: "",
      plugins: new Map(),
      featureStates: new Map(),
    };

    const setStatus = (message, tone = "") => {
      if (!status.isConnected) return;
      status.textContent = message || "";
      status.dataset.tone = tone;
    };

    const masterOn = () => codexPlusStatsigLabBackendSettings().codexAppStatsigOverrides === true;
    const userOverrides = () => (typeof codexPlusStatsigUserGateOverrides === "function" ? codexPlusStatsigUserGateOverrides() : {});
    const effectiveGates = () => (typeof codexPlusStatsigGateOverrides === "function" ? codexPlusStatsigGateOverrides() : {});
    const nativeGate = (id) => (typeof codexPlusStatsigNativeGateValue === "function" ? codexPlusStatsigNativeGateValue(id) : null);

    const isGateActive = (id) => {
      const eff = effectiveGates();
      if (masterOn() && Object.prototype.hasOwnProperty.call(eff, id)) return eff[id] === true;
      return nativeGate(id) === true;
    };

    const unlockSpecs = async (specs, triggerButton) => {
      if (triggerButton) triggerButton.disabled = true;
      setStatus("正在写入前置 Statsig 与实验开关…");
      try {
        const allGates = [];
        const allFeatures = [];
        for (const spec of specs) {
          allGates.push(...(spec.gates || []));
          allFeatures.push(...(spec.features || []));
        }
        if (allGates.length) {
          const nextOverrides = codexPlusFeatureLabMergeGateIdsOn(userOverrides(), allGates);
          await codexPlusStatsigLabSave("codexAppStatsigGateOverrides", nextOverrides);
          if (!masterOn()) {
            await codexPlusStatsigLabSave("codexAppStatsigOverrides", true);
          }
          if (typeof codexPlusStatsigOverridesTick === "function") codexPlusStatsigOverridesTick();
        }
        if (allFeatures.length) {
          const client = await codexPlusAppServerClient("local").catch(() => null);
          if (client) {
            await codexPlusFeatureLabWriteMany(client, allFeatures);
          }
        }
        await codexPlusFeatureLabSendHostMessage({ type: "reload-bundled-plugins" }).catch(() => {});
        setStatus("已写入前置开关并通知主进程刷新；如插件仍未出现，请点「重新加载 Codex 页面」（含新实验开关时需重启 Codex）。", "ok");
      } catch (error) {
        setStatus(`解锁失败：${error?.message || error}`, "error");
      } finally {
        if (triggerButton) triggerButton.disabled = false;
        await load(false);
      }
    };

    const toggleBundledPlugin = async (spec, record, button) => {
      button.disabled = true;
      setStatus(`正在处理 ${spec.name}…`);
      try {
        const client = await codexPlusAppServerClient("local");
        if (!record?.installed) {
          const mp = record?.marketplacePath || state.marketplacePath;
          if (!mp) {
            throw new Error("未找到已物化的 openai-bundled 清单路径，请先解锁前置开关并重载页面。");
          }
          await client.sendRequest("plugin/install", { marketplacePath: mp, pluginName: spec.name });
          setStatus(`已安装内置插件 ${spec.name}。`, "ok");
        } else {
          const pluginId = record.id || `${spec.name}@openai-bundled`;
          const nextEnabled = !record.enabled;
          await client.sendRequest("config/batchWrite", {
            edits: [{
              keyPath: `plugins.${pluginId}.enabled`,
              value: nextEnabled,
              mergeStrategy: "upsert",
            }],
            filePath: null,
            expectedVersion: null,
            reloadUserConfig: true,
          });
          setStatus(`已${nextEnabled ? "启用" : "停用"} ${pluginId}。`, "ok");
        }
      } catch (error) {
        setStatus(`操作失败：${error?.message || error}`, "error");
      } finally {
        button.disabled = false;
        await load(false);
      }
    };

    const draw = () => {
      if (!list.isConnected) return;
      if (state.loading && !state.plugins.size) {
        list.innerHTML = '<div class="cpl-empty">正在查询本地内置插件状态…</div>';
        return;
      }
      const fragment = document.createDocumentFragment();
      for (const spec of codexPlusFeatureLabBundledPluginSpecs) {
        const record = state.plugins.get(spec.name) || null;
        const missingGates = (spec.gates || []).filter((id) => !isGateActive(id));
        const missingFeatures = (spec.features || []).filter((f) => state.featureStates.get(f) !== true);

        const row = document.createElement("div");
        row.className = "cpl-row";
        row.dataset.plugin = spec.name;

        const main = document.createElement("div");
        main.className = "cpl-main";
        const head = document.createElement("div");
        head.className = "cpl-title";
        const titleEl = document.createElement("span");
        titleEl.textContent = spec.title;
        const nameEl = document.createElement("span");
        nameEl.className = "cpl-name";
        nameEl.textContent = `${spec.name}@openai-bundled`;
        const platBadge = document.createElement("span");
        platBadge.className = "cpl-stage";
        platBadge.textContent = spec.platform;
        const statusBadge = document.createElement("span");
        statusBadge.className = "cpl-stage";
        if (record?.installed && record.enabled) {
          statusBadge.textContent = "已启用";
          statusBadge.dataset.tone = "stable";
        } else if (record?.installed) {
          statusBadge.textContent = "已安装（停用）";
          statusBadge.dataset.tone = "beta";
        } else if (record?.inMarketplace) {
          statusBadge.textContent = "可安装";
          statusBadge.dataset.tone = "known";
        } else if (missingGates.length || missingFeatures.length) {
          statusBadge.textContent = "待解锁前置";
          statusBadge.dataset.tone = "dev";
        } else {
          statusBadge.textContent = "待重载物化";
          statusBadge.dataset.tone = "dev";
        }
        head.append(titleEl, nameEl, platBadge, statusBadge);

        const desc = document.createElement("div");
        desc.className = "cpl-desc";
        desc.textContent = spec.description;
        main.append(head, desc);

        const reqParts = [];
        if (spec.gates?.length) {
          reqParts.push(`Statsig: ${spec.gates.join(", ")}${missingGates.length ? `（缺 ${missingGates.length} 项）` : "（已满足）"}`);
        }
        if (spec.features?.length) {
          reqParts.push(`实验开关: ${spec.features.join(", ")}${missingFeatures.length ? `（未开：${missingFeatures.join(", ")}）` : "（已开）"}`);
        }
        if (reqParts.length) {
          const meta = document.createElement("div");
          meta.className = "cpl-meta";
          meta.textContent = reqParts.join(" · ");
          main.appendChild(meta);
        }

        const actions = document.createElement("div");
        actions.className = "cpl-actions";

        if (missingGates.length || missingFeatures.length) {
          const unlockBtn = document.createElement("button");
          unlockBtn.type = "button";
          unlockBtn.textContent = "解锁前置开关";
          unlockBtn.addEventListener("click", () => void unlockSpecs([spec], unlockBtn));
          actions.appendChild(unlockBtn);
        }

        if (record?.installed || record?.inMarketplace) {
          const actBtn = document.createElement("button");
          actBtn.type = "button";
          actBtn.textContent = !record.installed ? "安装" : record.enabled ? "停用" : "启用";
          actBtn.addEventListener("click", () => void toggleBundledPlugin(spec, record, actBtn));
          actions.appendChild(actBtn);
        }

        row.append(main, actions);
        fragment.appendChild(row);
      }
      list.replaceChildren(fragment);
    };

    const load = async (announce = true) => {
      state.loading = true;
      refreshBtn.disabled = true;
      if (announce) setStatus("正在读取本地内置插件与开关状态…");
      draw();
      try {
        const client = await codexPlusAppServerClient("local");
        const [listRes, installedRes, features] = await Promise.all([
          client.sendRequest("plugin/list", {}).catch(() => null),
          client.sendRequest("plugin/installed", {}).catch(() => null),
          codexPlusFeatureLabFetch(client).catch(() => []),
        ]);
        const indexed = codexPlusFeatureLabIndexBundledPlugins(listRes, installedRes);
        state.marketplacePath = indexed.marketplacePath;
        state.plugins = indexed.plugins;
        state.featureStates = new Map(features.map((f) => [f.name, f.enabled === true]));
        state.loading = false;
        if (announce) setStatus("");
      } catch (error) {
        state.loading = false;
        if (announce) setStatus(`读取失败：${error?.message || error}`, "error");
      } finally {
        refreshBtn.disabled = false;
        draw();
      }
    };

    unlockAllBtn.addEventListener("click", () => void unlockSpecs(codexPlusFeatureLabBundledPluginSpecs, unlockAllBtn));
    hostReloadBtn.addEventListener("click", async () => {
      hostReloadBtn.disabled = true;
      setStatus("正在通知主进程重载内置插件…");
      try {
        await codexPlusFeatureLabSendHostMessage({ type: "reload-bundled-plugins" });
        setStatus("已发送重载指令，正在刷新状态…", "ok");
        setTimeout(() => void load(false), 600);
      } catch (error) {
        setStatus(`发送失败：${error?.message || error}`, "error");
      } finally {
        hostReloadBtn.disabled = false;
      }
    });
    refreshBtn.addEventListener("click", () => void load(true));
    pageReloadBtn.addEventListener("click", () => window.location.reload());
    void load(true);
  }

  /** 设置页分区本体：四个页签共用一个外壳。 */
  function codexPlusFeatureLabRender({ container, ctx }) {
    if (!container) return;
    codexPlusFeatureLabEnsureStyles();
    const root = document.createElement("div");
    root.className = "codex-plus-feature-lab";
    root.setAttribute("data-codex-plus-ext", "feature-lab");
    root.innerHTML = `
      <div class="cpl-tabs" role="tablist">
        <button type="button" role="tab" class="cpl-tab" data-tab="features" aria-selected="true">Codex 实验开关</button>
        <button type="button" role="tab" class="cpl-tab" data-tab="statsig" aria-selected="false">Statsig 开关</button>
        <button type="button" role="tab" class="cpl-tab" data-tab="client" aria-selected="false">客户端隐藏设置</button>
        <button type="button" role="tab" class="cpl-tab" data-tab="bundled" aria-selected="false">内置插件套件</button>
      </div>
      <div class="cpl-tab-body"></div>
    `;
    container.replaceChildren(root);
    const body = root.querySelector(".cpl-tab-body");
    const show = (tab) => {
      for (const button of root.querySelectorAll(".cpl-tab")) {
        button.setAttribute("aria-selected", button.dataset.tab === tab ? "true" : "false");
      }
      if (tab === "statsig") codexPlusStatsigLabRender({ container: body, ctx });
      else if (tab === "client") codexPlusFeatureLabRenderClientSettings({ container: body, ctx });
      else if (tab === "bundled") codexPlusFeatureLabRenderBundledPlugins({ container: body, ctx });
      else codexPlusFeatureLabRenderFeatures({ container: body, ctx });
    };
    for (const button of root.querySelectorAll(".cpl-tab")) {
      button.addEventListener("click", () => show(button.dataset.tab));
    }
    show("features");
  }

  function codexPlusFeatureLabExtension(ctx) {
    ctx.registerSettingsSection({
      id: "feature-lab",
      title: "Feature Lab",
      order: 90,
      render: ({ container }) => codexPlusFeatureLabRender({ container, ctx }),
    });
  }
