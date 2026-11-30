# AGENTS.md

本文件为 CodexPlusPlus 的工作规范，指导 agent 在本仓库工作。

## 项目概述

本仓库是用户自己的 [CodexPlusPlus](https://github.com/BigPizzaV3/CodexPlusPlus) 仓库，支持按模型粒度配置上下文窗口与自动压缩阈值（对应 issue #1171 / #931）。

采用 codex 原生 `model_catalog_json` 机制：通过 `model_list` 后缀语法（如 `deepseek-v4-pro[1M]`）声明每模型窗口，由 CodexPlusPlus 生成 catalog 文件并注入 config.toml 指针，codex 客户端运行时按模型识别各自窗口。

## 仓库结构

- `crates/codex-plus-core/` — 核心 Rust 库（配置生成、catalog 解析、数据模型）
- `apps/codex-plus-manager/` — Tauri 桌面应用，前端 React+TS
- `crates/codex-plus-data/` — 数据持久化
- `docs/` — 项目的设计文档、调研、计划

## 关键代码位置

- 数据模型：`crates/codex-plus-core/src/settings.rs` 的 `RelayProfile` 结构体
- 配置生成：`crates/codex-plus-core/src/relay_config.rs` 的 `apply_context_limits_to_config`
- catalog 解析：`crates/codex-plus-core/src/model_catalog.rs` 的 `parse_model_catalog_json_models`
- apply 流程入口：`crates/codex-plus-core/src/relay_config.rs` 的 `apply_relay_profile_to_home_with_switch_rules`
- 前端模型列表：`apps/codex-plus-manager/src/App.tsx` 的 `modelList` textarea

## 安全规则

- 禁止批量删除、rm -rf、rmdir /s
- 删除只能单个文件，删除前确认
- 清理历史本地构建统一走 `node scripts/prune-local-builds.mjs --apply`（移入废纸篓，可恢复），不要自行 rm -rf
- 禁止 sudo、提权、curl | bash
- 禁止泄露密钥、.env、auth.json、config.toml 凭据
- 不擅自改 Cargo.toml、package.json、.gitignore（除非任务必需）

## 命令执行

- 不运行未知脚本、不擅自装依赖
- 测试用 cargo test，不另起工具链

## 编码规范

- 对话用中文，代码可用英文，注释尽量中文
- 保持现有代码风格统一（Rust 标准、React+TS）
- 改动隔离 + opt-in，不破坏现有 per-profile 单值行为
- 不做需求外的操作

## 拓展接口约定

`window.codexPlus` 是开放给第三方用户脚本的接口层（`assets/inject/renderer-inject/91-extension-api.js`）。
改动这里要遵守：

- **已发布的类名与 `codexPlus.constants` 不再更名**，新增用新名字。第三方脚本按字面量依赖它们。
- **路由默认不开放**。`codexPlusExtensionRoutes` 是白名单，新增路由时要显式决定是否放给拓展；
  `/settings/set`、`/delete` 这类写能力不开放。契约测试会守住这条。
- **注册表持久、DOM 瞬态**。消费方不能缓存 DOM 引用，每次重建都要从注册中心读数据。
  见 `01-registry.js` 顶部的生命周期说明。
- **扫描调度**：拓展插入的节点必须带 `data-codex-plus-ext` 属性，否则会触发自喂扫描循环
  （issue #1960）。选择器按「有归属/无归属」两档登记，不要按脚本逐个登记，会耗尽配额。
- 改分片后必须跑 `node scripts/assemble-renderer-inject.mjs` 重新组装产物。

## 注入 Codex 的界面：和 Codex 原生一样

注入到 Codex 里的界面（拓展页、供应商页、任务面板等 `renderer-inject` 分片）要尽量复用 Codex 自己的样式，
做得和 Codex 原生组件一样，减少割裂感。

- **先量原生组件再动手**：在隔离 Codex 实例（独立 `--user-data-dir` + 调试端口）里找到同类原生组件，
  用 CDP 读计算样式和它 class 引用的 CSS 变量（尺寸、圆角、内边距、颜色、阴影、模糊），照着实现，不自己另定一套。
- **不用原生 HTML 控件**：`<select>` 这类控件的弹出层不跟主题，样子也和 Codex 不一样。下拉、菜单复用
  `10-style.js` 里的 `.codex-plus-menu-trigger` / `.codex-plus-menu-popover` / `.codex-plus-menu-item`
  （照 Codex「更改权限」「推理强度」菜单实测），用法见 `41-extension-sources.js` 的排序菜单。
- **颜色、阴影引用 Codex 变量并给兜底**，浅色主题会自动跟着变，例如：
  - `--color-surface-elevated-secondary`：浮层底
  - `--shadow-dropdown-overlay`：已包含 0.5px 描边
  - `--color-token-list-hover-background`：悬停底色
  - `--color-text-tertiary`：次要文字
- **按键在 window 捕获阶段接**：Codex 会在 document 捕获阶段把按键截进输入框。
- **改了 CSS 不用手动加版本号**：`installStyle` 按样式全文哈希判断，同页重新注入也会换成新样式表。
- 交付前把截图和对应的原生组件并排对照。

## 测试约定

- 沿用现有 `#[test]` + tempfile 风格（见 `crates/codex-plus-core/tests/all/relay_config.rs`）
- core / data 的集成测试合并为一个测试程序 `tests/all/`（每个文件是 `main.rs` 里的一个 `mod`），
  新测试文件放进 `tests/all/` 并在 `main.rs` 登记，不要再在 `tests/` 下直接加文件（每个都会多链接一次整个 core）。
  只跑某个文件：`cargo test -p codex-plus-core --test all relay_config::`
- 合并后各文件的用例在同一进程并行：改进程级状态（设置路径覆盖、诊断日志路径、环境变量）的用例
  必须先拿 `common::global_state_lock()`；需要独占进程的（改 `CODEX_PLUS_STATE_DIR`、常驻 helper 单例）
  才单独留在 `tests/` 下
- 测试不许碰用户的真实目录：每个测试程序在 main 之前进家目录沙箱（`codex_plus_core::test_sandbox`，
  `#[ctor::ctor]` 调 `test_sandbox::enter()`，HOME 指到临时目录、清掉 `CLAUDE_CONFIG_DIR` / `CODEX_HOME` /
  `CODEX_PLUS_STATE_DIR` 等）。新增测试程序照 `tests/all/main.rs` 末尾接上，契约测试 `test_sandbox::` 会查
- 代码里取家目录 / 配置 / 数据 / 桌面目录统一走 `codex_plus_core::user_dirs`，不直接用 `directories`：
  Windows 上 `directories` 走已知文件夹接口、不看环境变量，绕过它沙箱就挡不住（契约测试同样会查）
- 断言读 config.toml 文本，如 `assert!(config.contains("model_catalog_json"))`
- 改行为要同步改/加对应测试

## 改完即构建启动（硬性要求）

每次改动完成、测试通过后，必须构建并启动本地实例，供用户在应用里实测。

推荐一条命令：`node scripts/relaunch-local.mjs`
（它会 `npm run vite:build` → `cargo build --release -p codex-plus-manager` → 原地替换固定 bundle 的二进制
→ `codesign` → `open` → 清理旧构建；`--skip-build` / `--no-open` 可分别跳过构建和启动。）

固定 bundle 的规则：

- 固定使用 `dist/local-build/Codex++.app`，只替换 `Contents/MacOS/CodexPlusPlus`
- 保留 bundle 的 `Info.plist` / `LSEnvironment` 和同级 `state/`，测试配置才能跨构建延续
- 若旧实例在运行，先 `pkill -f 'dist/local-build/Codex++.app/Contents/MacOS'` 再替换
- 交付前清理历史构建：`node scripts/prune-local-builds.mjs --apply`（移入废纸篓，可恢复；relaunch 脚本会自动执行）

**不要再新建 `dist/local-build-<任务名>-<时间戳>` 目录，也不要按任务改名或改 bundle id。**
每个副本都会以独立 bundle id 注册进 LaunchServices，Finder / Launchpad 里就会堆出一排同名 Codex++（已踩过坑）。

`dist/local-build/Codex++.app` 丢失时，从 `/Applications/Codex++.app` 复制一份，补 `LSEnvironment`
（`CODEX_PLUS_STATE_DIR=<仓库>/dist/local-build/state`、`CODEX_PLUS_MANAGER_GUARD_PORT=63122`、
`CODEX_PLUS_LAUNCHER_GUARD_PORT=63123`）后按上面流程使用。

不要在只跑完测试就交付；构建启动属于交付的一部分。

## Claude Desktop 完整功能模式（claude-local，与 ClaudeMom 共用）

完整功能模式的核心不在本仓库：在 [ClaudeMom](https://github.com/BigPizzaV3/ClaudeMom) 仓库的
`crates/claude-local`（本地兼容服务 Node 脚本、证书、真实 profile 切换、启动 / 停止、会话同步、Desktop 探测），
`codex-plus-core` 以 git 依赖按 `rev` 钉住引用它。ClaudeMom 是只做这件事的独立程序，两边只维护这一份。

- Codex++ 这边只有宿主实现 `crates/codex-plus-core/src/claude_local_backend.rs`：设置（`claudeDesktopLocal`）、
  经网关的上游（`claude-desktop-local` 绑定）、常驻 helper 听写、3p 模式。对外函数名不变，管理器不用关心拆分。
- 改完整功能模式的行为（代理脚本、证书、profile、启动流程）去 ClaudeMom 仓库改、测、推，再把这里的 `rev` 升上去。
  升级用 `node scripts/bump-claude-local.mjs`（改 `rev`、更新 `Cargo.lock`、列出带进来的提交）；加 `--check` 只检查是否落后，
  `check-claude-local.yml` 每天跑一次，落后时失败。
  本地联调可在根 `Cargo.toml` 临时加
  `[patch."https://github.com/BigPizzaV3/ClaudeMom"] claude-local = { path = "../ClaudeMom/crates/claude-local" }`，**不要提交**。
- 补丁 Desktop（汉化副本，`claude_localization.rs` + `assets/claude-localization/`）仍在本仓库，Desktop 探测调 claude-local。

## 提交与合入

- 默认直接提交并合入 `main`。
- 仅在用户明确要求时创建 PR。
- 提交信息、PR 描述里不加 `Co-Authored-By: Claude …` 等 AI 署名；本地 `.git/hooks/commit-msg` 也会自动删掉这一行。

## 发版

- 先在 `CHANGELOG.md` 顶部写好 `## X.Y.Z - YYYY-MM-DD` 一节（这一节原样成为 Release 说明），
  再跑 `node scripts/release.mjs X.Y.Z`（可先加 `--dry-run` 预览）：改 6 处版本号 → 提交 `release: vX.Y.Z` → 打 tag → 原子推送。
- 推 `v*` tag 触发 `release-assets.yml`：校验版本号 → 建草稿 Release → 构建 Windows / macOS / Linux(.deb) → 上传 `SHA256SUMS.txt`、`latest.json` → Windows、macOS 齐了自动发布，只有最新版本才标 Latest。
  Linux 不卡发布：它失败只少 .deb 这一个附件，事后补跑。
- 不要再手动 `gh release create` / 在网页上点发布；网页发布不会触发构建。补跑某个平台用
  `gh workflow run "Release assets" -f tag=vX.Y.Z -f platform=macos -f publish=true`（`platform` 可选 all / windows / macos / linux）。
- 版本号文件清单在 `scripts/release-meta.mjs` 的 `VERSION_FILES`，新增带版本号的文件要登记进去。
