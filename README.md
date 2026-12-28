<p align="center">
  <img src="docs/images/readme-preview/hero.svg" alt="Codex++ — 让 AI 编程 Agent 更顺手。Codex、Claude Code、Claude Desktop 与 Grok 统一管理。" width="100%">
</p>

<p align="center">
  <strong>给你的 AI 编程 Agent 加一点「++」。</strong><br>
  万物皆拓展：在 Codex 对话里说一句，就能造一个拓展。内置本地服务，让 50 多个 Agent 共用一份供应商列表。
</p>

<p align="center">
  <a href="https://github.com/BigPizzaV3/CodexPlusPlus/releases"><img src="https://img.shields.io/github/v/release/BigPizzaV3/CodexPlusPlus?style=flat-square&amp;color=7387ff&amp;label=release" alt="最新版本"></a>
  <a href="https://github.com/BigPizzaV3/CodexPlusPlus/stargazers"><img src="https://img.shields.io/github/stars/BigPizzaV3/CodexPlusPlus?style=flat-square&amp;color=e8b86d" alt="GitHub Stars"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-838da8?style=flat-square" alt="许可证 AGPL-3.0-only"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20macOS-838da8?style=flat-square" alt="支持 Windows 和 macOS">
  <img src="https://img.shields.io/badge/built%20with-Rust%20%2B%20Tauri-838da8?style=flat-square" alt="使用 Rust 与 Tauri 构建">
</p>

<p align="center">
  <a href="https://github.com/BigPizzaV3/CodexPlusPlus/releases"><strong>下载最新版 ↗</strong></a> &nbsp; · &nbsp;
  <a href="#快速上手">快速上手</a> &nbsp; · &nbsp;
  <a href="#功能一览">功能一览</a> &nbsp; · &nbsp;
  <a href="https://github.com/BigPizzaV3/CodexPlusPlus/issues">反馈问题</a> &nbsp; · &nbsp;
  <a href="README_EN.md">English</a>
</p>

<p align="center">
  <img src="docs/images/readme-preview/home.webp" alt="首页：Codex 与 Claude 的运行状态、连接方式和自动接管，下面是今日用量、本地服务、万物皆拓展与会话的入口" width="100%">
  <br><sub>首页：Codex、Claude 现在怎么连、跑没跑，今日用量和常用入口一屏看全。</sub>
</p>

Codex++ 是 AI 编程 Agent 的统一管理应用，构建于万物皆拓展的架构之上：界面、命令、模型能用的工具、agent 循环的钩子、发往模型的请求与回复，都能由拓展接管。不想写代码？在 Codex 对话里说一句「把发送按钮改成狗头」，agent 就会写出拓展、热重载并截图确认。Claude Desktop 也能装拓展。

它还内置一个本地服务（本地网关）：Codex、Claude Code、Claude Desktop、Gemini CLI、OpenCode、Zed 等 50 多个 Agent 共用一份供应商列表，按模型名选供应商，Key 冷却或供应商熔断时自动换上游；ChatGPT、GitHub Copilot、Cursor 等订阅也能登录进来，一家供应商里可以放多个账号或多个 Key。每个 Agent 的供应商页顶部选「聚合」或「直连」：聚合时经本地服务、多家合在一起用；直连时照旧点「使用」，官方登录、官方 + API、纯 API 都还在。

此外还有会话管理、Codex 界面增强、Claude Desktop 增强、跨 Agent 的 Computer Use 与子 Agent 协作。管理器的侧栏上半是首页、MCP 与 Skills、会话、用量、本地服务，下半是 Codex、Claude Code、Claude Desktop 三个 Agent，各自的页面列在 Agent 下面；齿轮进设置。双击打开管理界面，再从界面启动各个应用；它不修改任何官方应用的安装文件。

## 交流与支持

遇到问题请通过 [GitHub Issues](https://github.com/BigPizzaV3/CodexPlusPlus/issues) 提交，附上系统、Codex++ 版本、复现步骤与已脱敏的日志。欢迎分享拓展、主题和使用经验。

<p align="center">
  <a href="https://qm.qq.com/q/FFDPFRneA">QQ 交流 5 群 · 1140387985</a>（前四群已满） &nbsp; · &nbsp;
  <a href="https://t.me/CodexPlusPlus">Telegram 频道</a> &nbsp; · &nbsp;
  <a href="https://linux.do">LINUX DO</a>
</p>

## 感谢赞助商

感谢以下赞助商对项目的支持。服务范围、价格与活动以各平台官网说明为准。

<p align="center">
  <a href="https://jojocode.com/">
    <img src="docs/images/readme-preview/jojo-banner-v3.png" alt="JOJO Code 赞助横幅" width="800">
  </a>
</p>

<p align="center">
  <a href="https://jojocode.com/"><strong>JOJO Code</strong></a><br>
  JOJO Code 提供稳定、价格合理的 API 中转服务，支持 GPT-6.1、GPT-6、Fable 5.1、Claude Opus 5.5 等模型与图像能力，适合日常开发、团队协作和长期项目工作流。
</p>

<table>
  <tr>
    <th width="180">🏆 赞助商 🏆</th>
    <th>介绍</th>
  </tr>
  <tr>
    <td align="center">
      <a href="https://jojocode.com/">
        <img src="docs/images/readme-preview/jojo-banner-v3.png" alt="JOJO Code" height="80">
      </a>
    </td>
    <td><a href="https://jojocode.com/"><strong>JOJO Code</strong></a><br>JOJO Code 提供稳定、价格合理的 API 中转服务，支持 GPT-6.1、GPT-6、Fable 5.1、Claude Opus 5.5 等模型与图像能力，适合日常开发、团队协作和长期项目工作流。</td>
  </tr>
  <tr>
    <td align="center">
      <a href="https://apikey.fan/register?aff=CODEX">
        <img src="docs/images/sponsor-apikey-fun.png" alt="APIKEY.FUN" height="80">
      </a>
    </td>
    <td><a href="https://apikey.fan/register?aff=CODEX"><strong>APIKEY.FUN</strong></a><br>感谢 APIKEY.FUN 赞助了本项目！APIKEY.FUN 是一家致力于提供开放、稳定、高性价比的全球主流大模型的 AI 中转站。平台支持 Claude、OpenAI、Gemini 等热门模型的 API 中转服务，价格低至官方原价的 7%。通过专属链接<a href="https://apikey.fan/register?aff=CODEX">注册 APIKEY</a>，可享受最高充值永久 95 折优惠。</td>
  </tr>
  <tr>
    <td align="center">
      <a href="https://runapi.site/register?aff=AWJq">
        <img src="docs/images/sponsor-runapi.png" alt="RunAPI" width="150">
      </a>
    </td>
    <td><a href="https://runapi.site/register?aff=AWJq"><strong>RunAPI</strong></a><br>RunAPI 是高效稳定的 API 聚合平台，一个 API Key 即可访问 OpenAI、Claude、Gemini、DeepSeek、Grok 等 150+ 主流模型，低至 1 折，兼容 Claude Code、OpenClaw 等工具。</td>
  </tr>
  <tr>
    <td align="center">
      <a href="https://cn.hb-api.online/register?aff=8KA2ZKWNHND8">
        <img src="docs/images/sponsor-baikewei-ai.jpg" alt="百可为AI" height="80">
      </a>
    </td>
    <td><a href="https://cn.hb-api.online/register?aff=8KA2ZKWNHND8"><strong>百可为AI</strong></a><br>百可为AI 是面向开发者、团队和 AI 工具用户的一站式大模型 API 服务平台，支持 Claude、OpenAI、Gemini、Codex 等主流模型能力接入。平台提供稳定中转、灵活计费、用量统计、余额管理和多场景 API 调用能力，适合 Claude Code、Codex、AI 生图、自动化脚本和各类智能应用长期使用。新用户注册可领取免费额度，开发者可快速接入、即开即用，让 AI 能力更稳定、更高效、更省心。</td>
  </tr>
  <tr>
    <td align="center">
      <a href="https://agent.tokenmy.ai/portal/register.html?ref=HUBsMQ1eOJ">
        <img src="docs/images/sponsor-tokenmy.png" alt="TokenMy" width="96">
      </a>
    </td>
    <td><a href="https://agent.tokenmy.ai/portal/register.html?ref=HUBsMQ1eOJ"><strong>TokenMy</strong></a><br>感谢 TokenMy 赞助本项目！TokenMy 是面向开发者与团队的统一 AI 模型 API 网关，汇聚 OpenAI、Anthropic、Google、DeepSeek、字节跳动、Suno 等厂商的模型，覆盖 GPT、Claude、Gemini 等对话模型，GPT Image 生图模型，Seedance、Veo 视频模型及 Suno 音乐生成模型。一个 API Key 即可接入多类 AI 能力，配合按量计费、用量监控与账单查询，满足智能体开发、多模态应用与影音内容创作需求。欢迎<a href="https://agent.tokenmy.ai/portal/register.html?ref=HUBsMQ1eOJ">注册使用</a>，也可申请成为 TokenMy 代理或推广大使，携手拓展 AI 应用市场，享受推广佣金与合作激励。</td>
  </tr>
  <tr>
    <td align="center">
      <a href="https://apinebula.cc/ref/IiCBg1nu">
        <img src="docs/images/sponsor-apinebula.png" alt="APINEBULA" width="96">
      </a>
    </td>
    <td><a href="https://apinebula.cc/ref/IiCBg1nu"><strong>APINEBULA</strong></a><br>感谢 APINEBULA 赞助本项目！APINEBULA 是银河录像局旗下的企业级 AI 聚合平台，背靠大平台资源，面向开发者、团队与企业用户提供稳定、高性价比的大模型 API 接入服务。平台聚合 Claude、GPT、Gemini 等主流满血模型，一个接口接入全球顶尖 AI 大模型，各大模型价格低至 1 折起，支持企业级高并发、正式合同、对公打款与开票服务，适合 AI 编程、Agent 开发、业务系统集成等多种场景！<a href="https://apinebula.cc/ref/IiCBg1nu">使用此链接注册</a>并在充值时填写「PLUSPLUS」优惠码可享九折优惠！</td>
  </tr>
  <tr>
    <td align="center">
      <a href="https://dzhsmartai.com/register?promo=CODEXPLUSPLUS">
        <img src="docs/images/sponsor-dzhsmartai.jpg" alt="ccccccAPI" width="96">
      </a>
    </td>
    <td><a href="https://dzhsmartai.com/register?promo=CODEXPLUSPLUS"><strong>ccccccAPI</strong></a><br>感谢 ccccccAPI 赞助本项目！ccccccAPI 量贩式中转站 —— 实惠 Token，一站式接入。ccccccAPI 是一家专注服务开发者与企业的 AI API 中转站，主打「量贩式」定价：ChatGPT、Claude、Kimi、Grok、Gemini 等主流模型基本全覆盖，一个 API Key、一套兼容 OpenAI 的接口，改一行 base_url 就能自由切换，不用再分别注册、分别充值。目标很朴素：让更多人用上实惠的 Token——用 ccccccAPI，不烧钱、不烧心。通过<a href="https://dzhsmartai.com/register?promo=CODEXPLUSPLUS">此链接注册</a>，即得 1 美元使用额度。</td>
  </tr>
  <tr>
    <td align="center">
      <a href="https://vegaapi.com/">
        <img src="docs/images/sponsor-vegaapi.png" alt="VegaAPI" width="96">
      </a>
    </td>
    <td><a href="https://vegaapi.com/"><strong>VegaAPI</strong></a><br>感谢 VegaAPI 赞助本项目！VegaAPI 提供稳定高速的 AI API 服务，一个 API Key 即可接入 GPT、Claude、Gemini、Grok 等主流模型，兼容 OpenAI、Anthropic 和 Gemini 接口，改一下 base_url 就能用。按量计费，支持支付宝和微信充值，10 元起充。欢迎<a href="https://vegaapi.com/">注册使用</a>。</td>
  </tr>
  <tr>
    <td align="center">
      <a href="https://www.deepsiderapi.com/?utm_source=codexplus">
        <img src="docs/images/sponsor-deepsider-api.jpg" alt="DeepSider API" width="170">
      </a>
    </td>
    <td><a href="https://www.deepsiderapi.com/?utm_source=codexplus"><strong>DeepSider API</strong></a><br>感谢 DeepSider API 赞助本项目！一站式接入 GPT、Claude、Gemini、DeepSeek 等全球主流模型 API。采用大厂官方渠道，非号池、非逆向。调用价格低至官方定价 2.9 折。支持实时用量监控，消费透明、用量清晰，助你以更低成本轻松调用 AI。欢迎<a href="https://www.deepsiderapi.com/?utm_source=codexplus">注册使用</a>。</td>
  </tr>
  <tr>
    <td align="center">
      <a href="https://www.mxouai.com/register?aff=UMWL33UGJEG7">
        <img src="docs/images/sponsor-mxouai.png" alt="1元中转" width="96">
      </a>
    </td>
    <td><a href="https://www.mxouai.com/register?aff=UMWL33UGJEG7"><strong>1元中转</strong></a><br>感谢 1元中转 赞助本项目！1元中转专注低价 GPT API 中转，模型保真可查。7x24小时高可用，适合日常写代码、反复调试，也适合需要持续调用 GPT 的线上应用。欢迎<a href="https://www.mxouai.com/register?aff=UMWL33UGJEG7">注册使用</a>。</td>
  </tr>
</table>

想支持项目或展示品牌？[联系维护者](mailto:sponsor@codexpp.cc)。

## 功能一览

| Agent | Codex++ 能做什么 |
| --- | --- |
| **Codex 桌面版** | 聚合（经本地服务）或直连接入供应商、协议转换、请求避震（默认关）、会话管理、界面增强、Codex 插件、多开、拓展与桌宠 |
| **Claude Code** | 聚合时经本地服务接入任意协议的供应商（Anthropic 请求转成 Chat / Responses / Gemini），直连时把 Anthropic 协议的供应商直接写进它自己的配置；接入 Computer Use |
| **Claude Desktop** | 始终经本地服务接入供应商；完整功能模式（中文界面、听写、Cowork）、补丁副本、万物皆拓展、接入 Computer Use |
| **Grok CLI** | 在「本地服务 → 服务与接入」接入，可用 SuperGrok 订阅 |
| **Gemini CLI、OpenCode、Zed、VS Code 等 50+ Agent** | 经本地服务接入，Anthropic / Chat / Responses / Gemini 协议互转 |
| **DeepSeek Harness 等** | 接入 Computer Use、在 Codex 对话中作为子 Agent 调用；dsh 插件可导入 Codex |

<table>
  <tr>
    <td width="50%" valign="top"><strong>🧩 万物皆拓展</strong><br>界面、命令、模型工具、钩子、模型请求都能由拓展接管；Claude Desktop 也能用。</td>
    <td width="50%" valign="top"><strong>💬 对话造拓展</strong><br>在 Codex 对话里说需求，agent 写出拓展并热重载。</td>
  </tr>
  <tr>
    <td valign="top"><strong>🛍️ 精选、社区与一键发布</strong><br>审核过的精选拓展、GitHub 社区拓展，自己的一键发布。</td>
    <td valign="top"><strong>🔁 导入 dsh 插件</strong><br>工具插件经托管 MCP 在 Codex 里运行。</td>
  </tr>
  <tr>
    <td width="50%" valign="top"><strong>🔀 聚合 / 直连 · 新</strong><br>每个 Agent 一份供应商列表，顶部选连接方式；聚合时每家一个开关。</td>
    <td width="50%" valign="top"><strong>🌐 本地服务</strong><br>50 多个 Agent 共用一份供应商列表，按模型名路由，出错自动换下一家。</td>
  </tr>
  <tr>
    <td valign="top"><strong>🔑 一家多个账号 / Key · 新</strong><br>ChatGPT、Copilot、SuperGrok 等账号放进同一家，按家设分配方式，显示额度。</td>
    <td valign="top"><strong>🧭 路由与模型组</strong><br>依次、轮换、按权重、额度优先、速度优先，可按会话固定；每个请求怎么路由都看得到。</td>
  </tr>
  <tr>
    <td valign="top"><strong>📊 用量与请求日志</strong><br>费用、token、缓存命中，按 Agent、供应商、模型拆开看；订阅额度趋势与日历。</td>
    <td valign="top"><strong>🧠 每个模型，各有空间</strong><br>按模型设置上下文窗口、价格与思考等级；Gemini 上游也能接。</td>
  </tr>
  <tr>
    <td valign="top"><strong>🖱️ Computer Use 共享</strong><br>把 Codex 的桌面与浏览器控制接给其他 Agent。</td>
    <td valign="top"><strong>🤝 子 Agent 协作</strong><br>在 Codex 对话里委派 DeepSeek、Claude Code、Google Antigravity，可排队并发。</td>
  </tr>
  <tr>
    <td valign="top"><strong>💬 会话管理</strong><br>集中查看 Codex、Claude Code、OpenCode 和 Grok 会话。OpenCode 会话只读，可复制恢复命令。Codex 支持删除撤销、导出、批量移动和<a href="docs/turn-rewind.md">轮次回退</a>。</td>
    <td valign="top"><strong>🧵 Codex 多开</strong><br>每个供应商一个隔离实例。</td>
  </tr>
  <tr>
    <td valign="top"><strong>✨ 输入与阅读</strong><br>语音输入、输入预测、粘贴修复、下一步建议、打字特效、消息书签。</td>
    <td valign="top"><strong>📈 用量状态栏</strong><br>输出吞吐、缓存命中与上下文占用。由社区拓展提供，需另外安装。</td>
  </tr>
  <tr>
    <td valign="top"><strong>⚡ API Key 原生 Fast</strong><br>纯 API Key 也能用 Standard / Fast 控件。</td>
    <td valign="top"><strong>🧰 MCP、Skills 与 Codex 插件</strong><br>MCP、Skills 按 Agent 启用，Skills 可打包迁移；Codex 插件不登录 ChatGPT 也能装。</td>
  </tr>
  <tr>
    <td valign="top"><strong>🖥️ 托盘快捷面板</strong><br>点托盘图标就能换模型、看用量和最近请求。</td>
    <td valign="top"><strong>📱 微信连接与任务通知</strong><br>扫码连接本机 Codex。<a href="docs/guides/chat-robot-notifications.md">钉钉、飞书通知与手机审批</a>。</td>
  </tr>
  <tr>
    <td valign="top"><strong>🐳 Agent 桌宠</strong><br>点一下会压扁、带音效，图片随心换。</td>
    <td valign="top"><strong>🧹 缓存清理与皮肤</strong><br>清理 Codex、Claude 缓存；社区主题、自定义图片与视频。</td>
  </tr>
  <tr>
    <td valign="top"><strong>🪪 Codex 登录身份 · 新</strong><br>ChatGPT 账号或纯 API；纯 API 下打开「解锁更多入口」，用 API Key 也能进 ChatGPT 专属入口。</td>
    <td valign="top"><strong>⬇️ 后台更新</strong><br>安装版可在后台下载更新，点「安装」后生效。Windows 便携版会提示前往发布页下载 ZIP。</td>
  </tr>
</table>

所有增强都能单独开关；关闭「启用内置拓展」总开关后，供应商与启动管理照常可用。

## 看看它能做什么

### 万物皆拓展：说一句话，拓展就写好了

在管理器「Codex → 万物皆拓展」点「对话造拓展」，新开一个 Codex 对话直接说需求。agent 能查看 Codex 自己的页面结构，写出拓展包、热重载，再截图确认效果；拓展只写在你自己的拓展目录里，写入走 Codex 的工具审批。

<p align="center">
  <img src="docs/images/readme-preview/extension-chat.png" alt="实测：在 Codex 对话里让 agent 把发送按钮换成狗头、把上下文圆环换成彩虹渐变进度条，两处都已生效" width="720">
  <br><sub>实测：两句话，发送按钮换成狗头，上下文圆环换成彩虹进度条。</sub>
</p>

拓展是一个带 `codexpp.json` 的文件夹，能做的不止改界面：

| 能力 | 说明 |
| --- | --- |
| 界面插槽与页面 | 输入框上方、对话区、侧栏、标题栏插槽；页面、菜单项、会话行操作 |
| 斜杠命令与输入区按钮 | 输入 `/` 时提示拓展命令并可补全；发送按钮旁加图标按钮 |
| 消息操作与侧边面板 | 每条消息下加按钮或内容；右侧面板 |
| 给模型加工具 | 清单里声明工具，经 Codex++ 拓展 MCP 提供给模型 |
| Codex 钩子与工具管道 | 工具前后、回合结束等钩子；执行前改参数、代为执行、改写结果 |
| 网关中间件 | 请求发往上游前改写、响应流改写、失败重试 |
| 常驻后台与服务 | 后台进程；拓展间按名字提供和调用服务，可跨进程 |
| 会话、配置与多语言 | 只读查询与订阅会话；配置项自动生成设置表单 |

完整接口见 [拓展开发指南](EXTENSIONS.md)。Claude Desktop 也有自己的「万物皆拓展」页：拓展包在清单里声明 `claudeDesktop`，脚本和样式就注入 Claude 的页面，用的是同名的 `codexPlus` 接口，写法见 [Claude 适配指南](docs/claude-desktop-extensions.md)。

<table>
  <tr>
    <td width="50%" valign="top"><strong>精选与官方拓展</strong><br>经 Codex++ 审核，安装锁定到审核过的提交。<br><img src="docs/images/readme-preview/ext-featured.webp" alt="精选分栏：官方的会话搜索拓展与精选的命令守卫拓展" width="100%"></td>
    <td width="50%" valign="top"><strong>社区拓展</strong><br>GitHub 上打了 <code>codexpp-extension</code> 标签的仓库；装前列出全部能力，装完默认不启用。<br><img src="docs/images/readme-preview/ext-community.webp" alt="社区拓展分栏：未审核提示与按星标排序的拓展列表" width="100%"></td>
  </tr>
  <tr>
    <td valign="top"><strong>导入 dsh 插件</strong><br>工具插件经托管 MCP 在 Codex 里运行，提示词与事件转成本地服务的 instructions 与 Codex 钩子。<br><img src="docs/images/readme-preview/ext-dsh.webp" alt="dsh 插件分栏：导入的工具包逐项显示兼容情况" width="100%"></td>
    <td valign="top"><strong>本地拓展与一键发布</strong><br>自己写的、从文件夹装的拓展都在「本地」里启停；Codex++ 自带的功能也是内置拓展，可以被别的拓展顶替。在本地拓展那一行点「发布」：检查清单、密钥与体积后建仓库、打 tag、传 release、加 topic，每一步都显示进度，不读、不存你的 GitHub token。<br><img src="docs/images/readme-preview/ext-local.webp" alt="本地分栏：已启用、未启用的本地拓展，以及内置拓展的启用数" width="100%"></td>
  </tr>
</table>

### 供应商：一份列表，聚合或直连

Codex 的「连接与供应商」、Claude Code 的「供应商」都是同一份供应商列表，顶部选连接方式：

- **聚合**：经本地服务，每家一个开关，打开的几家合在一起用；默认模型可以选某个模型，也可以选模型组。
- **直连**：照旧点某家「使用」，配置直接写进 Agent 自己的文件；只能经本地服务的几家折叠在下面。

添加供应商时自动拉模型列表、按公开价格表填价格；中转站（sub2api / new-api）自动识别倍率与余额，订阅账号显示剩余额度。一家里可以放多个账号或多个 Key，按家设依次、轮换、按权重、额度优先等分配方式。每家可以按模型设置价格、上下文窗口、思考等级和独立代理。也可以「从第三方导入」一次加好几家。

<p align="center">
  <img src="docs/images/readme-preview/gateway-providers.webp" alt="Codex 的连接与供应商：聚合模式下 ChatGPT 订阅、DeepSeek、Kimi、智谱 GLM 与两个中转站各一个开关，下面是模型组和 Codex 登录身份" width="100%">
</p>

<p align="center">
  <img src="docs/images/readme-preview/claude-providers.webp" alt="Claude Code 的供应商页：同一份供应商列表与模型组，底部选 Claude Code 的默认模型" width="100%">
  <br><sub>Claude Code 用同一份供应商；Claude Desktop 始终经本地服务，也在自己的「供应商」页选默认模型。</sub>
</p>

### 本地服务：谁接进来了，一页看清

「服务与接入」列出已经接入的 Agent，给每个选默认模型、编辑它自己的配置文件；Claude Code 还能分别指定 opus / sonnet / haiku 用哪个模型，Grok 等其他 Agent 也在这里接入。下面是监听地址、多 Key 轮换方式和「退出 Codex++ 时恢复直连」。接入前会存档 Agent 的配置文件，断开时只还原改过的那几项。

<p align="center">
  <img src="docs/images/readme-preview/gateway-agents.webp" alt="本地服务的服务与接入：Codex 与 Claude Code 已接入并各自选了默认模型，下面是监听地址、多 Key 轮换与退出时恢复直连" width="100%">
</p>

### 路由：多家都有的模型，怎么分由你定

裸模型名发给提供它的供应商，`<供应商>/<模型>` 只发给那一家，`group/<组>` 走自建的组。多家都有的模型自动成组；组可选依次、轮换、按权重、额度优先、速度优先或手动，出错按顺序换下一家。「请求路由」里能看到每个请求是怎么选到这一家的。

<p align="center">
  <img src="docs/images/readme-preview/gateway-routing.webp" alt="路由页：自建的「主力编程」依次组与「便宜轮换」轮换组，成员显示额度、最近使用与首字耗时；下方是自动组" width="100%">
</p>

### 用量与请求日志

侧栏「用量」：「统计」按天看费用、token、缓存与调用，按 Agent、供应商或模型拆开，还有按小时的用量、热力图和订阅额度趋势；「请求」列出每条请求的状态、自动重试、首字耗时、token、缓存与估算费用，失败的直接显示原因。

<p align="center">
  <img src="docs/images/readme-preview/usage-stats.webp" alt="用量统计：估算费用、token、缓存命中、调用次数，按天的分色柱状图与按供应商的明细" width="100%">
</p>

<p align="center">
  <img src="docs/images/readme-preview/usage-requests.webp" alt="请求日志：进行中的请求、自动重试、429 限流后换下一家，以及输入、输出、缓存 token 与费用" width="100%">
</p>

### Computer Use：把 Codex 的桌面控制借给其他 Agent

在「设置 → Computer Use」给客户端点「接入」，重启后就能在 Claude Code、BaoCode、Antigravity、Claude Desktop、DeepSeek Harness 等里操作桌面和浏览器。目前仅支持 macOS。

<p align="center">
  <img src="docs/images/readme-preview/computer-use.webp" alt="Computer Use 工作原理：Claude Code 与 DeepSeek Harness 已接入，经 Codex++ MCP 服务调用 ChatGPT.app 的原生 Computer Use 与 Chrome 扩展" width="100%">
</p>

### Codex 插件、Claude Desktop 增强、会话与缓存清理

Codex++ 自带的 Codex 增强（插件市场解锁、模型白名单、原生 Fast、输入预测、会话删除等）都是内置拓展，在 Codex 里的「Codex++」设置页按分组开关。

<p align="center">
  <img src="docs/images/readme-preview/codex-builtins.webp" alt="Codex 里的 Codex++ 设置页，「模型与插件」分组：插件市场解锁、模型白名单解锁、原生 Fast 强制解锁等开关" width="100%">
</p>

<table>
  <tr>
    <td width="50%" valign="top"><strong>Codex 插件</strong><br>官方插件目录的快照，不登录 ChatGPT 也能装；带连接器的插件装完就能登录。<br><img src="docs/images/readme-preview/codex-plugins.webp" alt="Codex 插件页：按热门、效率、创意、开发者工具分组的官方插件，可安装与查看已安装" width="100%"></td>
    <td width="50%" valign="top"><strong>Claude Desktop 增强</strong><br>完整功能模式经本地服务启动官方 Claude，汉化、听写、页面拓展都在；也可以改用补丁副本。<br><img src="docs/images/readme-preview/claude-local-settings.webp" alt="Desktop 增强页：Claude Desktop 本地模式已连接，启动模式为完整功能模式，下面是模型、账号与会话、功能、证书与环境的设置" width="100%"></td>
  </tr>
  <tr>
    <td valign="top"><strong>会话</strong><br><img src="docs/images/readme-preview/sessions.webp" alt="会话页：Codex、Claude Code、Grok 等 Agent 的本地会话按项目分组，可复制与删除" width="100%"></td>
    <td valign="top"><strong>缓存清理</strong>（设置里）<br><img src="docs/images/readme-preview/agent-cache.webp" alt="缓存清理：按 Codex、Claude、Codex++ 列出可清理的缓存" width="100%"></td>
  </tr>
</table>

### 用量状态栏

由社区拓展提供，不随 Codex++ 安装：在「万物皆拓展」的社区栏搜索「用量状态栏」安装。

<p align="center">
  <img src="docs/images/usage-statusline.png" alt="输入框下方的用量状态栏：输出吞吐、缓存命中与上下文占用" width="100%">
</p>

### Codex 多开

每个供应商身份一个隔离的 Codex 实例，配置、会话和用户数据目录互不干扰，可单独重启或结束。

<p align="center">
  <img src="docs/images/readme-preview/codex-multi-launch.webp" alt="Codex 多开：主 Codex 与两个供应商身份的实例都在运行，可单独重启或结束" width="100%">
</p>

### 在 Codex 对话里，直接请其他 Agent 帮忙

对 Codex 说「让 DeepSeek 实现这个功能」，结果回到当前对话；同一 Agent 可以并发执行多个任务，超出上限自动排队。配置见 [子 Agent 协作指南](docs/agent-collaboration.md)。

<p align="center">
  <img src="docs/images/agent-collaboration.png" alt="实测：问问 DeepSeek 1+1 是多少，通过 Codex Plus Collaboration 协作集成返回 2" width="100%">
</p>

### 模型选择器：供应商、模型、推理强度三栏

<p align="center">
  <img src="docs/images/readme-preview/model-picker-groups.png" alt="模型选择器三栏：左栏是收藏和各家供应商，中间是这一家的模型，右栏选推理强度" width="560">
</p>

### Codex 里的拓展页

不离开 Codex 也能浏览、安装和启停拓展。

<p align="center">
  <img src="docs/images/readme-preview/codex-extensions.webp" alt="Codex 里的拓展页：左栏是已安装的拓展，右边是精选、社区、本地、我发布的、dsh 插件几个分栏" width="100%">
</p>

### 认真工作，也可以有点趣味

<p>
  <strong>光标打字特效</strong><br>
  <img src="docs/images/readme-preview/typing-effects.png" alt="Codex 输入框中的彩虹粒子打字特效" width="58%">
</p>

**Agent 桌宠**：在 Codex 里放一只可拖动的桌宠，点击会压扁并播放音效；图片可从内置图库（Fluent Emoji，运行时联网拉取）挑选，也可填自己的 https 图片地址，音效可导入自定义音频。桌宠类型也可以选「大肥鱼（DeepSeek 鲸鱼）」，即原版用量挂件：余额、价格 / 用量统计、泡泡编辑器与音效。在「万物皆拓展 → 本地拓展」里桌宠那一行点「设置」开启，目前支持 Codex，说明见 [Agent 桌宠](docs/agent-pet.md) 与 [大肥鱼](docs/whale-widget.md)。

**鲸鱼功能来源与鸣谢：**原始功能、完整界面引擎、鲸鱼角色及内置音效/动图来自 [MeteorNOX/DeepSeek-Balance-Whale-Widget](https://github.com/MeteorNOX/DeepSeek-Balance-Whale-Widget)，本项目将其适配为 Codex++ 内置功能；Codex 桌面版技术路线另参考 [Yang-huai406/Codex-Whale-Public](https://github.com/Yang-huai406/Codex-Whale-Public)。原始代码与素材声明见随项目保留的 [LICENSE](assets/inject/upstream/whale-widget/LICENSE) 和 [PROVENANCE.md](assets/inject/upstream/whale-widget/PROVENANCE.md)，素材不重新声明为本项目原创。

<details>
  <summary><strong>纯 API Key 如何开启原生 Fast</strong></summary>

1. 在 Codex 里打开「Codex++」设置页，确认「常规」里的「启用内置拓展」开着，再到「模型与插件」打开「原生 Fast 强制解锁」（默认关闭）。
2. 直连时在「Codex → 连接与供应商」的供应商详情里为该模型设置「Fast（priority）支持」并保存；聚合时模型组里每个成员都支持 Fast，选这个组也能开 Fast。
3. 从 Codex++ 重启 Codex，在模型菜单中选择 **⚡ Fast**。

实际可用性与计费由供应商决定。

</details>

## 快速上手

**1. 下载安装包**：前往 [GitHub Releases](https://github.com/BigPizzaV3/CodexPlusPlus/releases)。

| 你的设备 | 安装包 |
| --- | --- |
| Windows · x64 | `CodexPlusPlus-*-windows-x64-setup.exe` |
| Windows · ARM64（2.9.1 起） | `CodexPlusPlus-*-windows-arm64-setup.exe` |
| macOS · Apple Silicon / Intel | `CodexPlusPlus-*-macos-universal.dmg` |

Windows 便携版请按设备架构选择 `windows-x64.zip` 或 `windows-arm64.zip` 结尾的压缩包。更新时点「前往发布页」下载新版 ZIP，从托盘退出 Codex++，再解压覆盖原目录。

首次打开会有两步的启动引导：连接模型、启动 Codex。也可以跳过，按下面自己来。

**2. 添加供应商**：打开「Codex → 连接与供应商」，点右上角「添加供应商」：填 API Key、登录 ChatGPT / GitHub Copilot / SuperGrok 订阅；或点「从第三方导入」一次导入多家。添加时自动拉模型列表并填好价格。

**3. 选连接方式**：页面顶部选「聚合」或「直连」。聚合时打开要用的几家、在顶部选默认模型（可以选模型组）；直连时在要用的那家点「使用」。Claude Code 在它自己的「供应商」页同样操作；Grok 等其他 Agent 在「本地服务 → 服务与接入」接入，接入后照常在终端里用。

**4. 启动 Codex**：点 Codex 页右上角的「启动 Codex」或侧栏 Codex 行的启动按钮。依赖注入的设置（大部分增强、Fast 解锁等）改完后需从 Codex++ 重启 Codex 才生效。

如需单独为 Codex 指定代理，在「设置 → Codex → 高级 → Codex 启动代理」填写可访问的 HTTP(S) 代理地址（例如 `http://proxy.example:8080`），完全退出 Codex 后从 Codex++ 重新启动。使用远程代理无需在本机运行代理软件，填写本机地址则需要对应服务正在运行。地址会出现在进程参数中，不支持账号和密码。此设置优先于额外启动参数中的代理选择，仅影响 Codex 及其子进程，不改系统或 Codex++ 网关的代理。清空并重启即可恢复。

完整步骤见官网 [使用教程](https://codexpp.cc/guide.html)。

<details>
  <summary><strong>从旧版 macOS 升级</strong></summary>

新发布的 DMG 会保留一个隐藏的兼容壳，让 v1.7.x 的旧更新器可以自动替换两个旧 app；更新后首次启动会自动将兼容壳移到 `~/.codex-session-delete/legacy-migrations`，Applications 中只保留 Codex++。v1.5/v1.6 的旧版本只会打开 DMG，请把其中可见的 **Codex++.app** 拖入「应用程序」替换一次；新版启动时同样会自动归档旧的 **Codex++ 管理工具.app**。原有配置与会话数据继续沿用。

</details>

## 聚合与直连

| 连接方式 | 适用场景 |
| --- | --- |
| **聚合（推荐）** | 经本地服务：Codex、Claude Code、Claude Desktop、Grok 等共用一份供应商列表；按模型名路由、多账号 / 多 Key 轮换、出错换下一家。只在 Codex++ 运行时可用。 |
| **直连 · 官方登录** | 使用 ChatGPT / Codex 官方账号。 |
| **直连 · 官方登录 + API** | 保留官方登录与插件入口，模型请求走兼容 API（不消耗官方额度）。 |
| **直连 · 纯 API** | 自定义 Base URL / Key，无需官方账号。 |
| **直连 · 故障转移 / 模型聚合** | **故障转移**：多个供应商之间失败切换与轮转。**模型聚合**：带 `cpx-供应商ID/模型名` 前缀的模型固定发往对应成员。 |

Codex 用哪种，在「Codex → 连接与供应商」顶部一键切换；聚合时点某家「使用」会先断开本地服务再切过去。Claude Code 同样分聚合 / 直连，Claude Desktop 始终经本地服务。「Codex 登录身份」单独选：ChatGPT 账号或纯 API；纯 API 下可以打开「解锁更多入口」（需要从 Codex++ 启动 Codex，直接打开时仍是普通的纯 API）。

原生 Responses 上游可经普通代理或本地服务使用 WebSocket `response.create`，支持多轮、工具续接和命名流。客户端需启用 `supports_websockets`，上游也需支持 WS；HTTP-only 兼容路由继续使用 HTTP。[配置、能力边界与恢复方式](docs/specs/2026-11-14-responses-websocket.md)。

本地服务里的模型名有三种写法：

| 写法 | 发往 |
| --- | --- |
| `deepseek-v4-pro` | 打开的供应商里提供这个模型的那几家；多家都有时自动成组，出错按顺序换下一家 |
| `deepseek/deepseek-v4-pro` | 只发给这一家 |
| `group/coding` | 自建的模型组，按组的路由方式选成员 |

上下文窗口按模型设置：聚合时在供应商详情里按模型填（可按公开资料一键填），路由时请求比某家窗口还长，这家排到最后再试；直连时在模型列表里加窗口后缀：

```text
deepseek-v4-pro[1M]
your-model[200K]
another-model[128000]
```

API Key 只保存在本机，界面里只显示打码后的样子；提交反馈前请隐藏密钥与认证信息。

## 常见问题

<details>
  <summary><strong>在供应商里登录多个 ChatGPT 账号，会被限制使用吗？</strong></summary>

仅凭本机保存的账号数量，无法判断 OpenAI 是否会限制某个账号。只使用你本人获准使用的账号，遵守所在组织的规定，避免共享登录凭据或通过轮换账号绕过服务限额。

如果希望某个订阅达到自设上限后就停止，在该供应商的「ChatGPT 订阅额度」中将「达到上限后」设为「停止请求」。自动组遇到这个上限时也会停止查找后续成员。收到账号警告时，请按 OpenAI 通知中的说明核查或申诉。[账号使用政策](https://help.openai.com/en/articles/10471989-openai-account-sharing-policy) · [使用条款](https://openai.com/policies/terms-of-use/) · [账号警告和申诉](https://help.openai.com/en/articles/10562188-openai-account-warnings-safety-suspensions-and-closures)

</details>

<details>
  <summary><strong>怎样在侧栏查看订阅余量、整理本机项目？</strong></summary>

在 Codex++ 的「界面与日常操作」中按需打开「显示 ChatGPT 剩余额度」和「本地项目分组」。两项默认关闭。

- 额度只读取 Codex 当前登录的主额度窗口。可选侧栏底部、输入框下方或顶部工具栏，支持精简模式、刷新间隔和低额度提醒。点击可刷新，会话完成后也会刷新。无法核对当前账号或额度已过期时不沿用旧读数。虚拟登录不显示真实订阅额度。
- 展开「项目分组」后，可搜索项目和组名、用加号新建组、拖动排序或用星标高亮。没有注册为原生项目的本机外部会话按工作目录归类。索引最多读取最近 1,000 个会话，分组不修改原生项目、信任设置和磁盘目录。能识别当前账号时，本机分组偏好按账号保存。未登录时仅在当前页面保留。

</details>

<details>
  <summary><strong>如何共享模型组，或按任务角色选执行器？</strong></summary>

在「本地服务 → 路由 → 模型组」编辑源组，勾选「共享给其他 Agent」。目标客户端保留专属组，只使用自己已接入的供应商。修改源组会影响所有接收端。取消勾选前，请先检查相应客户端是否还在引用这个组。

在「设置 → Agent 协作」按角色选择已启用的 CLI。明确指定的执行器优先。自动选出的任务需要批准后才会启动。详见[协作说明](docs/agent-collaboration.md)。

</details>

<details>
  <summary><strong>连续发截图很慢，怎样减少重复上传？</strong></summary>

在供应商的兼容选项中按需启用「智能历史压缩」。HTTP Responses 的工具图片累计达到 4 MiB 时，仅压缩较早的内联工具截图，保留用户原图和最近两批工具图片。旧配置的标准大图压缩保持不变。上游支持 Zstd 时可以另开请求体压缩，纯官方直连不会因此切换到本地代理。

要用 Windows 桌面原生图片页对接独立 API，可手动安装[原生图片路由拓展](assets/extensions/native-image-route/README.md)。默认不接管。先用离线测试图确认兼容性。API 模式涉及向第三方发送提示词和参考图片，可能产生费用。

</details>

<details>
  <summary><strong>Claude Desktop 完整功能模式支持哪些聊天附件？</strong></summary>

本地兼容服务支持图片、PDF 和文本。附件仅在本服务内存中保存，闲置两小时或服务重启后请重新上传。发送时内容会随对话交给所选模型，模型和上游需要支持对应格式。Cowork 的本地表单收件和远端虚拟机的文件传递是两条不同的路径，后者尚未验证。

</details>

<details>
  <summary><strong>怎样同时使用官方登录和第三方 API？</strong></summary>

在「Codex → 连接与供应商」里选择「直连」，添加或选择第三方 API 供应商并点「使用」。然后在列表下方的「Codex 登录身份」选择已保存的 ChatGPT 账号，点「应用」，按提示重启。还没有账号时，从右上角「添加供应商」登录 ChatGPT。

当前使用纯官方账号直连时，页面不会重复显示身份选择器。先切换到 API 供应商即可。不要把 ChatGPT 登录令牌填进第三方 API Key 栏。

</details>

<details>
  <summary><strong>Ubuntu 上找不到 DeepSeek Harness，在哪里接入？</strong></summary>

模型接入在「本地服务 → 服务与接入 → 更多 Agent（实验）」里，已接入的会移到「已接入」。管理器需要能找到 `dsh` 命令，或者检测到该用户的 DSH 配置目录。先在终端运行 `command -v dsh`，确认已安装并初始化。如果使用了 `DSH_HOME`，请让启动管理器的桌面环境也能读到它；仅在交互式 shell 设置可能不生效。完成后重启管理器再检查。

</details>

<details>
  <summary><strong>如何确认协议转换有没有转发终端工具？</strong></summary>

在「用量 → 请求」里临时开启「报文抓包」，用无敏感内容的测试会话复现一次。展开该请求，对照「入站请求」和「出站请求」里的工具声明数量和终端工具名。出站里有 `exec_command` 或 `shell_command` 仅表示已声明，并不代表模型实际调用了工具。截断报文不能用来断定工具缺失。

检查后关闭抓包。关闭只停止新采集，已有正文会在清空请求日志或退出进程后清除。反馈时请勿上传完整报文、令牌或会话内容。

</details>

<details>
  <summary><strong>装别人的拓展安全吗？</strong></summary>

精选与官方拓展经 Codex++ 审核，安装锁定到审核过的那次提交。社区拓展未经审核，作者可以在新版本里加入任意代码：安装前会列出它声明的全部能力（后台进程、钩子、网关中间件、模型工具、路由、页面脚本），装完默认不启用，请只安装你信任的作者的拓展。

</details>

<details>
  <summary><strong>启动后，为什么没有 Codex++ 菜单？</strong></summary>

增强脚本只挂载到从 **Codex++** 启动的官方应用上。自己从程序坞或开始菜单打开的 Codex，侧栏 Codex 行会提示「未挂载」，这时它的按钮变成「重启并挂载」，点一下即可。仍然没有时，到「设置 → Codex」（含安装维护）和「设置 → 日志与诊断」检查应用路径、启动状态和诊断日志。也可以在首页打开「自动接管 Codex」，自己双击启动官方 App 时由 Codex++ 接管。

</details>

<details>
  <summary><strong>切换供应商后，请求为什么失败？</strong></summary>

聚合时在供应商那一行的「⋯」菜单里点「测试」：选模型（和 Key）发一条短请求，会显示状态码、首字耗时和上游错误原文；「用量 → 请求」里失败的请求也会直接显示原因。直连时在供应商详情中运行模型测试或 Provider Doctor，确认协议、Base URL、Key 与模型匹配；纯 API 和官方登录 + API 使用不同的认证位置，不要手工复制两种模式的 `auth.json`。

</details>

<details>
  <summary><strong>退出 Codex++ 后，Agent 为什么连不上？</strong></summary>

聚合时 Agent 一直指着本机的本地服务，它只在 Codex++ 运行时可用，再打开 Codex++ 就恢复。想在退出后用回直连，可在「本地服务 → 服务与接入」里打开「退出 Codex++ 时恢复直连」；安装更新前总会先切回直连。

</details>

<details>
  <summary><strong>Computer Use 接入后，客户端里为什么没有工具？</strong></summary>

接入后需要重启对应客户端才会加载工具；Claude Desktop 退出时会重写自己的配置，建议先完全退出再接入。仍然没有时，在「设置 → Computer Use」图下方的「配置路径与自定义目录」里核对客户端实际读取的配置目录，必要时登记自定义路径；并确认已在系统设置里给 ChatGPT 授予辅助功能与屏幕录制权限。

</details>

<details>
  <summary><strong>增强功能可以关闭吗？官方应用更新后还能用吗？</strong></summary>

可以分别关闭，也可以关闭「启用内置拓展」总开关。只用「第三方模型 + 启动管理」、长期关着增强是受支持的用法：

- **照常可用**：供应商与模型目录（写进 `config.toml` 的 `model_catalog_json`，官方 Codex 启动时自己读）、协议转换与本地服务、官方登录 + 第三方模型、MCP 与 Skills、用量统计、多开与启动管理。需要本地代理的供应商，Codex++ 仍会在启动时拉起本地代理，但不往 Codex 页面里注入任何脚本。
- **会少的**：Codex 窗口里的界面增强，例如模型选择器热刷新与按供应商分组、悬停删除会话、导出 Markdown、容量错误自动重试、Codex 里的「Codex++」设置页和拓展、桌宠等。关着增强时，在 Codex++ 里增删模型后要重启一次 Codex，模型列表才会更新。
- **从开始菜单 / 程序坞直接打开官方 Codex 也能用**：聚合模式下只要 Codex++ 在运行（本地服务在监听）即可；直连且不需要本地代理的供应商，退出 Codex++ 也不受影响。

开着增强觉得卡，可以先关掉占用页面最多的几项：Dream Skin 主题、桌宠等内置拓展、自己装的用户脚本，再看是否改善。

Codex++ 依赖官方桌面应用的页面结构、CDP 和本地数据格式；官方应用更新后，部分功能可能需要跟随适配。修改供应商配置或会话数据前，请保留备份。

</details>

<details>
  <summary><strong>配置、会话和日志存在哪里？</strong></summary>

设置了 `CODEX_HOME` 时，Codex 主目录以该变量为准；否则使用 `~/.codex`。

| 数据 | 位置 |
| --- | --- |
| Codex 配置与登录状态 | `~/.codex/config.toml`、`~/.codex/auth.json` |
| 本地数据库 | 优先 `~/.codex/sqlite/*.db`，旧版回退 `~/.codex/state_5.sqlite` |
| Codex++ 状态与日志 | `~/.codex-session-delete/` |
| Provider 同步备份 | `~/.codex/backups_state/provider-sync` |

</details>

## 一起把「++」做得更好

欢迎修复问题、完善文档、开发拓展，或分享你的使用建议。感谢每一位贡献者，也感谢帮助定位问题、测试版本和支持项目的人。

<p align="center">
  <a href="https://github.com/BigPizzaV3/CodexPlusPlus/graphs/contributors">
    <img src="https://contrib.rocks/image?repo=BigPizzaV3/CodexPlusPlus" alt="CodexPlusPlus 代码贡献者头像墙" width="100%">
  </a>
  <br><sub>代码贡献者头像由 <a href="https://contrib.rocks">contrib.rocks</a> 生成，点击查看贡献记录。</sub>
</p>

<details>
  <summary><strong>开发与本地检查</strong></summary>

前端位于 `apps/codex-plus-manager`，核心 Rust 库位于 `crates/codex-plus-core`，数据层位于 `crates/codex-plus-data`，界面注入脚本位于 `assets/inject`。

```bash
# 前端检查（先在 apps/codex-plus-manager 安装项目依赖）
cd apps/codex-plus-manager
npm ci
npm run check
npm test
npm run vite:build

# Rust 检查（回到仓库根目录）
cd ../..
cargo fmt --all -- --check
cargo test
cargo build --release
```

修改 renderer 注入分片后，运行 `node scripts/assemble-renderer-inject.mjs` 重新组装产物。

</details>

## Star History

如果 Codex++ 对你有帮助，欢迎 [点一颗 Star](https://github.com/BigPizzaV3/CodexPlusPlus)。

<p align="center">
  <a href="https://www.star-history.com/#BigPizzaV3/CodexPlusPlus&amp;Date">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=BigPizzaV3/CodexPlusPlus&amp;type=Date&amp;theme=dark">
      <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=BigPizzaV3/CodexPlusPlus&amp;type=Date">
      <img src="https://api.star-history.com/svg?repos=BigPizzaV3/CodexPlusPlus&amp;type=Date" alt="CodexPlusPlus Star 数量随时间变化的曲线" width="100%">
    </picture>
  </a>
  <br><sub>曲线由 <a href="https://www.star-history.com">Star History</a> 提供；在线图表与贡献者头像依赖第三方服务加载。</sub>
</p>

---

<p align="center">
  <img src="docs/images/codex-plus-plus.png" alt="Codex++ 项目标志" width="44"><br>
  <strong>Codex++</strong> · 让 AI 编程 Agent 更顺手。<br>
  <sub>Copyright © 2026 BigPizzaV3 · <a href="LICENSE">AGPL-3.0-only</a></sub>
</p>

CodexPlusPlus 的修改与分发、通过网络提供修改后版本的源代码义务，以 [GNU AGPL v3.0](LICENSE) 为准。许可证覆盖本项目自身代码，第三方素材遵循各自声明；不授予 OpenAI、ChatGPT、Codex、Anthropic、Claude、xAI、Grok 等商标或应用资源的权利。
