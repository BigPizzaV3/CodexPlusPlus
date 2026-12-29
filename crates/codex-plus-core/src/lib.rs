#![recursion_limit = "256"]


pub mod ads;
pub mod aggregate_catalog;
pub mod agent_cache;
pub mod agent_mcp;
pub mod management_agents;
pub mod agent_collaboration;
pub mod agent_pet;
pub mod anthropic_bridge;
pub mod app_paths;
pub mod assets;
pub mod auto_takeover;
pub mod bridge;
pub mod builtin_takeover;
pub mod bundled_extensions;
pub mod ccs_import;
pub mod magpie_import;
pub mod cdp;
pub mod claude_auto_takeover;
#[cfg(any(target_os = "windows", test))]
mod claude_ion_asar;
pub mod claude_hooks;
pub mod claude_local_backend;
pub mod claude_localization;
pub mod claude_page_host;
pub mod claude_page_market;
pub mod claude_provider_sources;
pub mod cloud_sync;
pub mod codex_app_state;
pub mod codex_cli_version;
pub mod config_doctor;
pub mod codex_home;
pub mod codex_login_proxy;
#[cfg(windows)]
pub mod browser_repl_proxy;
pub mod custom_prompts;
pub mod codex_local_storage;
pub mod codex_sqlite;
pub mod browser_use;
pub mod computer_use;
pub mod deepseek_tools;
pub mod dsh_plugins;
pub mod extension_curation;
pub mod extension_discovery;
pub mod extension_install_link;
pub mod extension_launch;
pub mod window_capture;
pub mod computer_use_approval;
pub mod computer_use_js;
pub mod computer_use_tools;
pub mod cu_activity;
pub mod computer_use_proxy;
pub mod disclaimed_spawn;
pub mod connect;
pub(crate) mod context_usage;
pub mod diagnostic_log;
pub mod diagnostic_redaction;
pub mod dictation;
pub mod dream_skin;
pub mod dream_skin_community;
pub mod dream_skin_library;
pub mod dream_skin_market;
pub mod dream_skin_package;
pub mod dream_skin_runtime;
pub mod env_conflicts;
pub(crate) mod foreign_compaction_handoff;
pub mod foreign_reasoning;
pub mod gateway;
pub mod gemini_bridge;
pub mod chatgpt_compat;
pub mod chatgpt_compat_apply;
pub mod chatgpt_history;
pub mod grok_config;
pub mod global_dictation;
pub mod history_turn_recovery;
pub mod hooks_editor;
pub mod http_client;
pub mod install;
pub mod launcher;
pub mod macos_window;
pub mod manager_navigation;
pub mod managed_mcp;
pub mod mcp_config;
pub mod model_catalog;
pub mod model_pricing;
pub mod model_suffix;
pub mod models;
pub mod multi_worker;
pub mod native_auth;
pub mod native_browser;
pub mod native_browser_connection;
pub(crate) mod native_fast;
pub(crate) mod native_predictions;
pub mod native_thread_goal;
pub mod official_login;
pub mod packaged_launch;
pub mod paths;
pub mod ports;
// 独立插件市场按需下载安装，不调用原生授权安装流程。
pub mod plugin_market;
pub mod prompt_presets;
pub mod protocol_proxy;
pub(crate) mod responses_websocket;
pub mod provider_import;
pub mod provider_page;
pub mod proxy;
pub mod resource_import_link;
pub mod relay_billing;
pub mod relay_config;
pub mod relay_environment;
pub mod relay_features;
pub mod relay_proxy;
pub mod relay_headers;
pub mod relay_rotation;
pub mod relay_switch;
pub mod remote_control;
pub mod remote_control_recovery;
pub mod request_log;
pub mod resident_helper;
pub(crate) mod responses_exec;
pub(crate) mod responses_exec_sse;
pub(crate) mod responses_exec_transport;
pub(crate) mod responses_namespaces;
pub(crate) mod rollout_file;
pub mod rollout_history;
pub mod rollout_read_cache;
pub mod routes;
pub mod script_market;
pub mod session_names;
pub mod session_retention;
pub mod session_retention_guard;
pub mod session_sources;
pub mod side_chat;
pub mod session_tuning;
pub mod requirements_lock;
pub mod settings;
pub mod settings_catalog;
pub mod skills;
pub mod ssh_remote_loopback;
pub mod ssh_provider;
pub mod status;
pub mod stepwise;
pub mod newapi;
pub mod sub2api;
pub mod task_board;
#[doc(hidden)]
pub mod test_sandbox;
pub mod user_dirs;
pub mod tools;
pub mod update;
pub mod extension_backend;
pub mod extension_claude;
pub mod extension_codex;
pub mod extension_creator;
pub mod extension_gateway;
pub mod extension_history;
pub mod extension_llm;
pub mod extension_manager_data;
pub mod extension_publish;
pub mod extension_hooks;
pub mod image_compress;
pub mod image_mcp;
pub mod extension_node;
pub mod extension_semver;
pub mod upstream_model_meta;
pub mod user_scripts;
pub mod version;
pub mod vision;
pub mod watcher;
pub mod web_search;
pub mod whale;
pub mod whale_full;
pub mod work_view;
pub mod wsl_network;
pub mod wsl_sync;
pub(crate) mod xai_responses;
// 不加 `#[cfg(windows)]`：模块内部各项已各自标注平台门控，在非 Windows 平台上
// 是一个只含少数无平台依赖项（如 current_process_is_elevated 的桩实现）的空模块。
// 门控在模块级会导致 `if cfg!(windows)` 这类运行时分支在非 Windows 平台找不到符号。
mod windows_integration;
#[cfg(windows)]
mod windows_taskbar;

// 与工作区 rustls、iroh 和 tokio-rustls 所选的后端保持一致。
pub(crate) fn tls_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    #[expect(deprecated, reason = "锁定的 rustls 0.23 对 ring 仅提供此构造入口")]
    let provider = rustls::crypto::ring::default_provider();
    std::sync::Arc::new(provider)
}

#[cfg(windows)]
pub fn windows_create_no_window() -> u32 {
    windows_integration::CREATE_NO_WINDOW
}

/// 当前进程是否以 Windows 管理员（提权）身份运行；非 Windows 平台恒返回 `false`。
pub fn windows_current_process_is_elevated() -> bool {
    windows_integration::current_process_is_elevated()
}

/// 构造经严格白名单校验的 `shell:AppsFolder\<AUMID>` 激活目标（跨平台纯函数）。
pub fn windows_build_shell_apps_folder_target(aumid: &str) -> anyhow::Result<String> {
    windows_integration::build_shell_apps_folder_target(aumid)
}

#[cfg(windows)]
pub fn windows_open_url(url: &str) -> anyhow::Result<()> {
    windows_integration::open_url(url)
}

#[cfg(windows)]
pub fn windows_activate_process_window(process_id: u32) -> bool {
    windows_integration::activate_process_window(process_id)
}

/// 只唤起已显示（含最小化）的窗口，不把隐藏窗口翻出来（管理器二次启动用，issue #3223）。
#[cfg(windows)]
pub fn windows_activate_visible_process_window(process_id: u32) -> bool {
    windows_integration::activate_visible_process_window(process_id)
}

/// 设置 Codex++ 任务栏分组、名称和重启入口，保留 Codex 自己的图标。
/// 启动器不再对打包版 Codex 调用：改写包应用的 AppUserModelID 会让任务栏丢失官方图标并单独分组（#2499、#2668）。
#[cfg(windows)]
pub fn windows_apply_codexplusplus_taskbar_to_process_window(process_id: u32) -> bool {
    windows_integration::apply_codexplusplus_taskbar_to_process_window(process_id)
}

/// 兼容旧调用方；图标参数不再使用，行为与任务栏接口一致。
#[cfg(windows)]
pub fn windows_apply_codexplusplus_icon_to_process_window(
    process_id: u32,
    _icon_resource_path: std::path::PathBuf,
) -> bool {
    windows_apply_codexplusplus_taskbar_to_process_window(process_id)
}

#[cfg(windows)]
pub fn windows_enumerate_processes() -> Vec<windows_integration::WindowsProcessInfo> {
    windows_integration::enumerate_processes()
}

/// 读取 Windows 当前用户应用外观是否为深色（`AppsUseLightTheme == 0`），用于建窗前对齐底色（#3909）。
#[cfg(windows)]
pub fn windows_system_prefers_dark() -> Option<bool> {
    windows_integration::system_prefers_dark()
}

/// 为 Windows 主窗口补充 `WS_CLIPCHILDREN`，减少最大化/缩放时的背景擦除闪烁（#3909）。
#[cfg(windows)]
pub fn windows_ensure_window_clip_children(raw_hwnd: isize) -> bool {
    windows_integration::ensure_window_clip_children(raw_hwnd)
}

/// 单元测试也进家目录沙箱：测试不许碰用户的真实目录（见 [`test_sandbox`]）。
#[cfg(test)]
#[ctor::ctor]
fn enter_test_sandbox() {
    test_sandbox::enter();
}
