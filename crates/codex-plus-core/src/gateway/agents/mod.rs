//! 通用 Agent 接入：Codex / Claude Code / Grok 之外的 Agent。
//!
//! 每个 Agent 是一条 [`AgentSpec`]：怎么判断本机装了、配置文件在哪、接入时往配置里写什么。
//! 写入函数只在 [`FileSet`] 上改内存里的文档；落盘、接入前的存档、断开时的还原、配置被别的工具
//! 改掉的检测都由 [`connect`] 统一处理（与 Claude / Grok 的做法一致：只还原网关改过的键）。
//!
//! 请求入口是 `/gw/<id>/...`，网关同时接受 Chat Completions、Responses、Anthropic Messages 和
//! Gemini 四种入站协议（见 [`crate::gateway::server`]），Agent 用哪种由它自己的配置决定，
//! 规格里的 [`AgentWire`] 只是写配置时选协议的依据。
//!
//! 新增 Agent：在 `catalog_*.rs` 里写一条规格并登记到该文件的 `SPECS`；
//! 写配置时供应商名统一用 [`PROVIDER_ID`]，地址用 [`Wiring`] 给的，不要硬编码端口。

pub mod catalog_apps;
pub mod catalog_cli;
pub mod catalog_core;
pub mod catalog_tools;
pub mod connect;
pub mod editor;
pub mod env;
pub mod files;
pub(crate) mod jsonc_edit;

use std::path::PathBuf;
use std::sync::OnceLock;

use serde::Serialize;

pub use env::{AgentEnv, Os};
pub use files::{FileFormat, FileSet, YamlDoc, object_entry};

/// 写进各 Agent 配置里的供应商 id / 名字。
pub const PROVIDER_ID: &str = "codexplus";
pub const PROVIDER_NAME: &str = "Codex++";

/// Agent 发给网关用的协议（写配置时选用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentWire {
    /// OpenAI Chat Completions（`<root>/v1/chat/completions`）。
    Chat,
    /// OpenAI Responses（`<root>/v1/responses`）。
    Responses,
    /// Anthropic Messages（`<root>/v1/messages`；Agent 填根地址 `<root>`）。
    Anthropic,
    /// Gemini generateContent（`<root>/v1beta/models/...`；Agent 填根地址 `<root>`）。
    Gemini,
}

/// 模型的上游供应商（Codex++ 里的供应商 id 与显示名）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProvider {
    /// 供应商 id（网关里的短名，如 `capy`、`a6api`）。
    pub id: String,
    /// 供应商显示名（如 `Capy`、`WorkBuddy国际版`）。
    pub name: String,
}

/// 写进 Agent 配置的一个模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    /// 网关里的模型名：`<供应商 id>/<模型>`、裸模型名或 `group/<组 id>`。
    pub id: String,
    /// 当前显示名，模型组改名不改变请求 ID。
    pub display_name: String,
    /// 上下文窗口（共享供应商里写了的才有）。
    pub context_window: Option<u64>,
    /// 思考档位（由低到高，模型组取成员的并集）；没有资料时为空。
    pub reasoning_levels: Vec<String>,
    /// 输入模态（与同一轮写入的网关目录 `input_modalities` 一致）；没有资料时为空。
    pub input_modalities: Vec<String>,
    /// 是否支持思考：与同一轮写入的网关目录 `supported_reasoning_levels` 是否非空一致。
    pub supports_reasoning: bool,
    /// 默认思考档位（与目录的 `default_reasoning_level` 一致，且已确认落在 `reasoning_levels` 里）。
    /// 没有资料时为空，写入端不写默认档、交给上游。
    pub default_reasoning_level: Option<String>,
    /// 单次输出上限（目录里多家声明过的取最小值）；没有资料时为空，写入端按窗口推算。
    pub max_output_tokens: Option<u64>,
    /// 这个模型实际只会发给哪一家供应商；自动组或跨供应商的模型组没有单一上游，为 None。
    pub provider: Option<ModelProvider>,
}

/// 接入一个 Agent 时写配置需要的全部信息。
#[derive(Debug, Clone)]
pub struct Wiring {
    pub agent: String,
    /// 网关根地址：`http://127.0.0.1:<端口>/gw/<id>`（不含 `/v1`）。
    pub root: String,
    /// 网关签发给这个 Agent 的本地 token。
    pub token: String,
    /// 主模型。
    pub default_model: String,
    /// 轻量任务用的模型（起名、摘要等）；没单独设置时同主模型。
    pub small_model: String,
    /// 暴露给 Agent 的模型（主模型排第一）。
    pub models: Vec<ModelEntry>,
}

impl Wiring {
    /// OpenAI 兼容地址：`<root>/v1`。
    pub fn v1(&self) -> String {
        format!("{}/v1", self.root)
    }

    pub fn model_ids(&self) -> impl Iterator<Item = &str> {
        self.models.iter().map(|model| model.id.as_str())
    }

    /// 模型的上下文窗口（共享供应商里写了的才有）。
    pub fn window(&self, model: &str) -> Option<u64> {
        self.models
            .iter()
            .find(|entry| entry.id == model)
            .and_then(|entry| entry.context_window)
    }
}

#[derive(Clone, Copy)]
pub enum PreferenceKind {
    Text,
    Bool,
    PositiveNumber,
    AutoUpdate,
}

/// 编辑器的字段白名单。section 为 None 时，字段位于草稿对应的根对象。
#[derive(Clone, Copy)]
pub enum Preferences {
    ReadOnly,
    Editable {
        section: Option<&'static str>,
        fields: &'static [(&'static str, PreferenceKind)],
    },
}

impl Preferences {
    const PI: Self = Self::Editable {
        section: None,
        fields: &[
            ("theme", PreferenceKind::Text),
            ("hideThinkingBlock", PreferenceKind::Bool),
        ],
    };
    const OPENCODE: Self = Self::Editable {
        section: None,
        fields: &[("autoupdate", PreferenceKind::AutoUpdate)],
    };
    const GEMINI: Self = Self::Editable {
        section: Some("ui"),
        fields: &[
            ("theme", PreferenceKind::Text),
            ("hideBanner", PreferenceKind::Bool),
        ],
    };
    // 仅在用户明确保存偏好时写入。接入模型不切换框架，不提供向远程主机传递端点的开关。
    const VSCODE_CHAT: Self = Self::Editable {
        section: None,
        fields: &[
            ("editor.fontSize", PreferenceKind::PositiveNumber),
            ("editor.minimap.enabled", PreferenceKind::Bool),
            ("chat.agentHost.byokModels.enabled", PreferenceKind::Bool),
            ("chat.editor.codex.preferAgentHost", PreferenceKind::Bool),
        ],
    };
    const VSCODE: Self = Self::Editable {
        section: None,
        fields: &[
            ("editor.fontSize", PreferenceKind::PositiveNumber),
            ("editor.minimap.enabled", PreferenceKind::Bool),
        ],
    };
}

/// 一个通用 Agent 的规格。
pub struct AgentSpec {
    /// 网关路径与绑定的键：`/gw/<id>`，只用小写字母、数字和 `-`。
    pub id: &'static str,
    /// 未确认可编辑的适配器必须显式登记为只读。
    pub preferences: Preferences,
    pub name: &'static str,
    /// 探测版本用的命令（`<命令> --version`）；没有命令行的为空。
    pub binary: &'static str,
    pub wire: AgentWire,
    /// 本机装了（或配置过）这个 Agent。
    pub detect: fn(&AgentEnv) -> bool,
    /// 界面上展示的主配置文件。
    pub config_path: fn(&AgentEnv) -> PathBuf,
    /// 往配置里写入网关。
    pub write: fn(&AgentEnv, &Wiring, &mut FileSet) -> anyhow::Result<()>,
    /// 在 Agent 里怎么切模型、接入后要不要重启等提示；没有为空。
    pub hint: &'static str,
}

impl std::fmt::Debug for AgentSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentSpec").field("id", &self.id).finish()
    }
}

/// 全部通用 Agent，按界面上的顺序。
pub fn all() -> &'static [&'static AgentSpec] {
    static ALL: OnceLock<Vec<&'static AgentSpec>> = OnceLock::new();
    ALL.get_or_init(|| {
        catalog_core::SPECS
            .iter()
            .chain(catalog_cli::SPECS)
            .chain(catalog_tools::SPECS)
            .chain(catalog_apps::SPECS)
            .collect()
    })
}

/// 局域网共享（#4011）的内部路由身份：不在 Agent 列表里，也没有配置文件可写。
static LAN_SHARE: AgentSpec = AgentSpec {
    id: super::lan_share::AGENT_ID,
    preferences: Preferences::ReadOnly,
    name: "局域网共享",
    binary: "",
    wire: AgentWire::Chat,
    detect: |_| false,
    config_path: |_| PathBuf::new(),
    write: |_, _, _| anyhow::bail!("局域网共享没有要写的 Agent 配置"),
    hint: "",
};

pub fn spec(id: &str) -> Option<&'static AgentSpec> {
    if id == catalog_apps::CLAUDE_DESKTOP_LOCAL.id {
        return Some(&catalog_apps::CLAUDE_DESKTOP_LOCAL);
    }
    if id == LAN_SHARE.id {
        return Some(&LAN_SHARE);
    }
    all().iter().copied().find(|spec| spec.id == id)
}

/// 是不是通用 Agent（`ToolId::Unknown` 里登记过的 id）。
pub fn is_generic(agent: &crate::tools::ToolId) -> bool {
    matches!(agent, crate::tools::ToolId::Unknown(id) if spec(id).is_some())
}

/// 本机真的装了（或配置过）这个 Agent：规格自己的探测通过，并且有它的命令、它的配置文件，
/// 或者配置所在的目录是 Agent 自己建的——目录里只剩 `logs`、`cache` 这类运行时残留（卸载后留下的）
/// 或别的工具顺手建的 `skills` 时不算。
pub fn installed(spec: &AgentSpec, env: &AgentEnv) -> bool {
    if !(spec.detect)(env) {
        return false;
    }
    // JetBrains Air 的探测认的是 IDE 本身，`~/.jetbrains` 要到第一次加自定义 Agent 才会建。
    if env.has_binary(spec.binary) || spec.id == "jetbrains-air" {
        return true;
    }
    let config = (spec.config_path)(env);
    config.is_file() || config.parent().is_some_and(agent_dir)
}

/// 目录里有 Agent 自己写的东西（不只是残留目录、`skills` 和 `.DS_Store`）。
pub fn agent_dir(path: &std::path::Path) -> bool {
    const LEFTOVER: &[&str] = &["logs", "log", "debug", "diagnostics", "cache"];
    let Ok(entries) = std::fs::read_dir(path) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        name != "skills" && name != ".ds_store" && !(is_dir && LEFTOVER.contains(&name.as_str()))
    })
}

/// 常用的探测：用户目录下某个路径存在。
pub fn home_exists(env: &AgentEnv, relative: &str) -> bool {
    env.home_path(relative).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leftover_only_folder_is_not_an_install() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".agent");
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        std::fs::create_dir_all(dir.join("diagnostics")).unwrap();
        std::fs::create_dir_all(dir.join("skills")).unwrap();
        assert!(!agent_dir(&dir));
        std::fs::write(dir.join("settings.json"), "{}").unwrap();
        assert!(agent_dir(&dir));
        assert!(!agent_dir(&temp.path().join("missing")));
    }

    #[test]
    fn ids_are_unique_and_path_safe() {
        let mut seen = std::collections::HashSet::new();
        for spec in all() {
            assert!(seen.insert(spec.id), "重复的 Agent id：{}", spec.id);
            assert!(
                spec.id
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'),
                "Agent id 只能用小写字母、数字和 -：{}",
                spec.id
            );
            assert!(
                !matches!(spec.id, "codex" | "claude" | "grok"),
                "{} 已经是内置 Agent",
                spec.id
            );
        }
    }

    #[test]
    fn claude_local_gateway_route_is_not_a_config_managed_agent() {
        let route = spec(catalog_apps::CLAUDE_DESKTOP_LOCAL.id).unwrap();
        assert!(std::ptr::eq(
            route,
            &catalog_apps::CLAUDE_DESKTOP_LOCAL
        ));
        assert!(!all().iter().any(|entry| entry.id == route.id));
        assert!(is_generic(&crate::tools::ToolId::Unknown(
            route.id.to_string()
        )));
    }
}

