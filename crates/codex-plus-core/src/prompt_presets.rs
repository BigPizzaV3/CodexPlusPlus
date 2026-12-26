//! 全局系统提示词预设管理（Feature 5）。
//!
//! 将用户维护的系统提示词预设集中存放在 Codex++ 状态目录的 `prompt-presets.json` 中，
//! 并支持按需应用到多个 AI 编程工具的全局指令文件（Codex / Claude Code / Gemini CLI /
//! OpenCode / Grok）。
//!
//! # 隔离与安全边界
//!
//! - 预设的增删改查只读写 `prompt-presets.json`，绝不触碰任何 Agent 的提示词文件。
//! - 应用到某个 Agent 文件时，只操作由 [`PROMPT_BLOCK_START`] 与 [`PROMPT_BLOCK_END`]
//!   包裹的托管段落，完整保留用户前后自写的内容，以及 `codexpp-extensions` 托管段落。
//! - 修改既有文件前通过 [`crate::computer_use::write_with_backup`] 校验并发修改并落盘备份，
//!   所有落盘均走原子替换。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Codex++ 系统提示词托管段落起始标记（与 `codexpp-extensions` 互相独立）。
pub const PROMPT_BLOCK_START: &str = "<!-- codexpp-prompt:start -->";
/// Codex++ 系统提示词托管段落结束标记。
pub const PROMPT_BLOCK_END: &str = "<!-- codexpp-prompt:end -->";

const PROMPT_PRESETS_FILE: &str = "prompt-presets.json";
const STORE_VERSION: u32 = 1;
const USER_PREVIEW_MAX_CHARS: usize = 240;

fn default_store_version() -> u32 {
    STORE_VERSION
}

/// 支持应用全局系统提示词的目标 Agent。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PromptTargetAgent {
    Codex,
    Claude,
    Gemini,
    #[serde(rename = "opencode", alias = "openCode")]
    OpenCode,
    Grok,
}

impl PromptTargetAgent {
    /// 全部受支持的目标 Agent，按展示顺序排列。
    pub const ALL: &'static [Self] = &[
        Self::Codex,
        Self::Claude,
        Self::Gemini,
        Self::OpenCode,
        Self::Grok,
    ];

    /// 根据标识字符串解析目标 Agent（忽略首尾空白与大小写）。
    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::Claude),
            "gemini" => Some(Self::Gemini),
            "opencode" => Some(Self::OpenCode),
            "grok" => Some(Self::Grok),
            _ => None,
        }
    }

    /// 稳定的机器标识（用于持久化与接口传参）。
    pub fn id(&self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::OpenCode => "opencode",
            Self::Grok => "grok",
        }
    }

    /// 面向界面展示的名称。
    pub fn label(&self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude Code",
            Self::Gemini => "Gemini CLI",
            Self::OpenCode => "OpenCode",
            Self::Grok => "Grok",
        }
    }

    /// 该 Agent 对应的全局提示词文件名。
    pub fn file_name(&self) -> &'static str {
        match self {
            Self::Codex => "AGENTS.md",
            Self::Claude => "CLAUDE.md",
            Self::Gemini => "GEMINI.md",
            Self::OpenCode => "AGENTS.md",
            Self::Grok => "GROK.md",
        }
    }

    /// 解析当前环境下该 Agent 全局提示词文件的完整路径。
    pub fn resolve_path(&self) -> PathBuf {
        match self {
            Self::Codex => crate::codex_home::default_codex_home_dir().join(self.file_name()),
            Self::Claude => crate::tools::default_claude_home_dir().join(self.file_name()),
            Self::Gemini => default_gemini_home_dir().join(self.file_name()),
            Self::OpenCode => default_opencode_config_dir().join(self.file_name()),
            Self::Grok => crate::grok_config::default_grok_home_dir().join(self.file_name()),
        }
    }
}

/// 单条系统提示词预设。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptPreset {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// 新建或更新系统提示词预设的输入载荷。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptPresetInput {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// 系统提示词预设的本地持久化结构（`prompt-presets.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptPresetsStore {
    #[serde(default = "default_store_version")]
    pub version: u32,
    #[serde(default)]
    pub presets: Vec<PromptPreset>,
    #[serde(default)]
    pub active_by_agent: BTreeMap<String, String>,
}

impl Default for PromptPresetsStore {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            presets: Vec::new(),
            active_by_agent: BTreeMap::new(),
        }
    }
}

/// 单个 Agent 全局提示词文件的现状快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentPromptStatus {
    pub agent: String,
    pub label: String,
    pub file_name: String,
    pub file_path: String,
    pub file_exists: bool,
    pub has_managed_block: bool,
    pub active_preset_id: Option<String>,
    pub managed_content: Option<String>,
    pub user_content_preview: String,
    pub full_content: String,
}

/// 前端管理页一次加载所需的完整数据：所有预设 + 全部 Agent 状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptPresetsPayload {
    pub presets: Vec<PromptPreset>,
    pub agents: Vec<AgentPromptStatus>,
}

/// 预设库文件的默认存放路径：`<app_state_dir>/prompt-presets.json`。
pub fn default_prompt_presets_path() -> PathBuf {
    crate::paths::default_app_state_dir().join(PROMPT_PRESETS_FILE)
}

/// 从默认路径读取系统提示词预设库；文件不存在时返回空库。
pub fn load_store() -> anyhow::Result<PromptPresetsStore> {
    load_store_at(&default_prompt_presets_path())
}

/// 从指定路径读取系统提示词预设库；文件不存在或为空时返回默认空库。
pub fn load_store_at(path: &Path) -> anyhow::Result<PromptPresetsStore> {
    parse_store_text(path, &read_store_text(path)?)
}

fn read_store_text(path: &Path) -> anyhow::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("无法读取系统提示词预设库 {}", path.display()));
        }
    }
}

fn parse_store_text(path: &Path, raw: &Option<String>) -> anyhow::Result<PromptPresetsStore> {
    let trimmed = raw.as_deref().unwrap_or_default().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Ok(PromptPresetsStore::default());
    }
    let mut store: PromptPresetsStore = serde_json::from_str(trimmed)
        .with_context(|| format!("系统提示词预设库 {} 不是合法 JSON", path.display()))?;
    if store.version == 0 {
        store.version = STORE_VERSION;
    }
    Ok(store)
}

/// 将预设库保存到默认路径（只写 `prompt-presets.json`，不触碰任何 Agent 文件）。
pub fn save_store(store: &PromptPresetsStore) -> anyhow::Result<()> {
    save_store_at(&default_prompt_presets_path(), store)
}

/// 将预设库原子保存到指定路径（只写该文件，不触碰任何 Agent 文件）。
pub fn save_store_at(path: &Path, store: &PromptPresetsStore) -> anyhow::Result<()> {
    let _lock = crate::settings::lock_json_file(path)?;
    save_store_locked(path, store)
}

fn save_store_locked(path: &Path, store: &PromptPresetsStore) -> anyhow::Result<()> {
    let mut encoded = serde_json::to_string_pretty(store).context("无法序列化系统提示词预设库")?;
    encoded.push('\n');
    crate::settings::atomic_write(path, encoded.as_bytes())
        .with_context(|| format!("无法保存系统提示词预设库 {}", path.display()))
}

/// 在默认预设库中新增或更新一条预设（不触碰任何 Agent 提示词文件）。
pub fn upsert_preset(input: PromptPresetInput) -> anyhow::Result<PromptPreset> {
    upsert_preset_at(&default_prompt_presets_path(), input)
}

/// 在指定预设库中新增或更新一条预设（不触碰任何 Agent 提示词文件）。
pub fn upsert_preset_at(path: &Path, input: PromptPresetInput) -> anyhow::Result<PromptPreset> {
    upsert_preset_if_current_at(path, input, None)
}

fn check_preset(
    store: &PromptPresetsStore,
    id: &str,
    expected: Option<&PromptPreset>,
) -> anyhow::Result<()> {
    if let Some(expected) = expected {
        // 两台设备的时间戳可能相同，必须比较用户实际看到的整条内容。
        anyhow::ensure!(
            expected.id == id && store.presets.iter().find(|item| item.id == id) == Some(expected),
            "预设已更改或删除，请核对最新内容后再操作"
        );
    }
    Ok(())
}

pub fn upsert_preset_if_current_at(
    path: &Path,
    input: PromptPresetInput,
    expected: Option<&PromptPreset>,
) -> anyhow::Result<PromptPreset> {
    let name = input.name.trim().to_string();
    if name.is_empty() {
        bail!("系统提示词预设名称不能为空");
    }
    let id = input
        .id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("prompt-{}", Uuid::new_v4()));

    let preset = PromptPreset {
        id: id.clone(),
        name,
        description: input.description.trim().to_string(),
        content: input.content,
        tags: normalize_tags(input.tags),
        updated_at_ms: now_unix_ms(),
    };

    let _lock = crate::settings::lock_json_file(path)?;
    let mut store = load_store_at(path)?;
    check_preset(&store, &id, expected)?;
    if let Some(existing) = store.presets.iter_mut().find(|item| item.id == id) {
        *existing = preset.clone();
    } else {
        store.presets.push(preset.clone());
    }
    save_store_locked(path, &store)?;
    Ok(preset)
}

/// 从默认预设库删除一条预设并清理激活映射（不触碰任何 Agent 提示词文件）。
pub fn delete_preset(id: &str) -> anyhow::Result<bool> {
    delete_preset_at(&default_prompt_presets_path(), id)
}

/// 从指定预设库删除一条预设并清理 `active_by_agent` 引用（不触碰磁盘上的 Agent 文件）。
pub fn delete_preset_at(path: &Path, id: &str) -> anyhow::Result<bool> {
    delete_preset_if_current_at(path, id, None)
}

pub fn delete_preset_if_current_at(
    path: &Path,
    id: &str,
    expected: Option<&PromptPreset>,
) -> anyhow::Result<bool> {
    let id = id.trim();
    if id.is_empty() {
        return Ok(false);
    }
    let _lock = crate::settings::lock_json_file(path)?;
    let mut store = load_store_at(path)?;
    check_preset(&store, id, expected)?;
    let before_presets = store.presets.len();
    store.presets.retain(|item| item.id != id);
    let removed = store.presets.len() != before_presets;

    let before_active = store.active_by_agent.len();
    store.active_by_agent.retain(|_, preset_id| preset_id != id);
    let cleaned_active = store.active_by_agent.len() != before_active;

    if removed || cleaned_active {
        save_store_locked(path, &store)?;
    }
    Ok(removed)
}

/// 提取文本中 `PROMPT_BLOCK_START..PROMPT_BLOCK_END` 托管段落的内部正文。
pub fn extract_managed_block(existing: &str) -> Option<String> {
    let blocks = managed_blocks(existing).ok()?;
    Some(existing[blocks.first()?.body.clone()].trim().to_string())
}

/// 去除文本中全部 `PROMPT_BLOCK_START..PROMPT_BLOCK_END` 托管段落，
/// 完整保留前后的用户正文与 `codexpp-extensions` 段落，并收拢接缝处多余空行。
pub fn strip_managed_block(existing: &str) -> String {
    let Ok(blocks) = managed_blocks(existing) else {
        return existing.to_string();
    };
    without_managed_blocks(existing, blocks)
}

fn without_managed_blocks(existing: &str, blocks: Vec<ManagedBlock>) -> String {
    // 偏移量只用于切原文，避免移除相邻托管段时前一段的换行已经被裁掉。
    let mut parts = Vec::new();
    let mut cursor = 0;
    for block in blocks {
        parts.push(&existing[cursor..block.outer.start]);
        cursor = block.outer.end;
    }
    parts.push(&existing[cursor..]);
    let newline = if existing.contains("\r\n") { "\r\n" } else { "\n" };
    parts
        .into_iter()
        .map(|part| part.trim_matches(['\r', '\n']))
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(&newline.repeat(2))
}

/// 将提示词文件的托管段落替换为 `block`（或在其为 `None` / 仅空白时移除）。
///
/// - 完整保留托管段前后的全部用户正文与 `<!-- codexpp-extensions:start ... -->` 段落；
/// - 若 `block` 去除首尾空白后非空，则将其规范地追加到文末并带结尾换行；
/// - 若 `block` 为 `None` 或仅空白，则返回清理托管段后的剩余正文（非空时保留结尾换行，空则返回空串）。
pub fn sync_prompt_block(existing: &str, block: Option<&str>) -> String {
    checked_prompt_block(existing, block).unwrap_or_else(|_| existing.to_string())
}

fn checked_prompt_block(existing: &str, block: Option<&str>) -> anyhow::Result<String> {
    let stripped = without_managed_blocks(existing, managed_blocks(existing)?);
    let next_block = block.map(str::trim).filter(|value| !value.is_empty());
    let newline = if existing.contains("\r\n") { "\r\n" } else { "\n" };

    let Some(block_body) = next_block else {
        return Ok(if stripped.is_empty() {
            String::new()
        } else {
            format!("{stripped}{newline}")
        });
    };

    let mut out = String::new();
    if !stripped.is_empty() {
        out.push_str(&stripped);
        out.push_str(newline);
        out.push_str(newline);
    }
    out.push_str(PROMPT_BLOCK_START);
    out.push_str(newline);
    out.push_str(block_body);
    out.push_str(newline);
    out.push_str(PROMPT_BLOCK_END);
    out.push_str(newline);
    anyhow::ensure!(managed_blocks(&out)?.len() == 1, "请先检查提示词中的托管标记和代码围栏");
    Ok(out)
}

/// 检查指定 Agent 在给定路径下的提示词文件状态。
pub fn inspect_agent_status_at(
    agent: PromptTargetAgent,
    file_path: &Path,
    store: &PromptPresetsStore,
) -> AgentPromptStatus {
    let file_exists = file_path.is_file();
    let full_content = if file_exists {
        fs::read_to_string(file_path).unwrap_or_default()
    } else {
        String::new()
    };
    let managed_content = extract_managed_block(&full_content);
    let has_managed_block = managed_content.is_some();
    let active_preset_id = if has_managed_block {
        store
            .active_by_agent
            .get(agent.id())
            .filter(|id| store.presets.iter().any(|preset| preset.id == **id))
            .cloned()
    } else {
        None
    };
    let user_content = strip_managed_block(&full_content);
    let user_content_preview = build_preview(&user_content, USER_PREVIEW_MAX_CHARS);

    AgentPromptStatus {
        agent: agent.id().to_string(),
        label: agent.label().to_string(),
        file_name: agent.file_name().to_string(),
        file_path: file_path.to_string_lossy().to_string(),
        file_exists,
        has_managed_block,
        active_preset_id,
        managed_content,
        user_content_preview,
        full_content,
    }
}

/// 加载全部预设与全部目标 Agent 的当前提示词状态。
pub fn load_payload() -> anyhow::Result<PromptPresetsPayload> {
    let path = default_prompt_presets_path();
    let _lock = crate::settings::lock_json_file(&path)?;
    let store = load_store_at(&path)?;
    let agents = PromptTargetAgent::ALL
        .iter()
        .map(|agent| inspect_agent_status_at(*agent, &agent.resolve_path(), &store))
        .collect();
    Ok(PromptPresetsPayload {
        presets: store.presets,
        agents,
    })
}

/// 将指定预设应用到目标 Agent（或传 `None` 清除其托管段落）。
pub fn apply_preset_to_agent(
    agent: PromptTargetAgent,
    preset_id: Option<&str>,
) -> anyhow::Result<AgentPromptStatus> {
    apply_preset_to_agent_at(
        agent,
        &agent.resolve_path(),
        &default_prompt_presets_path(),
        preset_id,
    )
}

/// 在指定提示词文件与预设库路径下应用或清除托管段落。
pub fn apply_preset_to_agent_at(
    agent: PromptTargetAgent,
    file_path: &Path,
    store_path: &Path,
    preset_id: Option<&str>,
) -> anyhow::Result<AgentPromptStatus> {
    apply_preset_if_current_at(agent, file_path, store_path, preset_id, None)
}

pub fn apply_preset_if_current_at(
    agent: PromptTargetAgent,
    file_path: &Path,
    store_path: &Path,
    preset_id: Option<&str>,
    expected: Option<&PromptPreset>,
) -> anyhow::Result<AgentPromptStatus> {
    let _lock = crate::settings::lock_json_file(store_path)?;
    let snapshot = read_store_text(store_path)?;
    let mut store = parse_store_text(store_path, &snapshot)?;
    let existing = crate::computer_use::read_text(file_path)?;
    let before = existing.as_deref().unwrap_or_default();

    let (after, update_library) = if let Some(id) = preset_id.map(str::trim) {
        check_preset(&store, id, expected)?;
        let preset = store.presets.iter().find(|item| item.id == id)
            .with_context(|| format!("未找到系统提示词预设：{id}"))?;
        if preset.content.trim().is_empty() {
            bail!("系统提示词预设「{}」内容为空，无法应用", preset.name);
        }
        let after = checked_prompt_block(before, Some(&preset.content))?;
        store.active_by_agent.insert(agent.id().to_owned(), preset.id.clone());
        (after, true)
    } else {
        let after = if managed_blocks(before)?.is_empty() {
            before.to_owned()
        } else {
            checked_prompt_block(before, None)?
        };
        (after, store.active_by_agent.remove(agent.id()).is_some())
    };

    if after != before {
        crate::computer_use::write_with_backup(file_path, existing.as_deref(), &after)?;
    }
    let commit = || -> anyhow::Result<()> {
        anyhow::ensure!(read_store_text(store_path)? == snapshot, "应用时预设库已被其他程序修改");
        if update_library {
            save_store_locked(store_path, &store)?;
        }
        Ok(())
    };
    if let Err(error) = commit() {
        if after != before {
            anyhow::ensure!(
                fs::read(file_path).is_ok_and(|bytes| bytes == after.as_bytes()),
                "预设库写入失败：{error:#}；提示词文件另有变化，请核对文件和备份"
            );
            let rollback = match existing {
                Some(original) => crate::settings::atomic_write(file_path, original.as_bytes()),
                None => fs::remove_file(file_path).map_err(anyhow::Error::from),
            };
            rollback.with_context(|| format!("预设库写入失败：{error:#}；恢复提示词文件失败，请核对备份"))?;
        }
        return Err(error);
    }
    Ok(inspect_agent_status_at(agent, file_path, &store))
}

/// 将目标 Agent 现有提示词文件中的用户内容导入为一条新预设（不修改原文件）。
pub fn import_agent_prompt_as_preset(
    agent: PromptTargetAgent,
    name: Option<&str>,
) -> anyhow::Result<PromptPreset> {
    import_agent_prompt_as_preset_at(
        agent,
        &agent.resolve_path(),
        &default_prompt_presets_path(),
        name,
    )
}

/// 从指定路径读取 Agent 提示词文件并剥离托管段落后，导入为预设库中的一条新预设。
pub fn import_agent_prompt_as_preset_at(
    agent: PromptTargetAgent,
    file_path: &Path,
    store_path: &Path,
    name: Option<&str>,
) -> anyhow::Result<PromptPreset> {
    let raw = crate::computer_use::read_text(file_path)?.with_context(|| {
        format!(
            "{} 的提示词文件不存在：{}",
            agent.label(),
            file_path.display()
        )
    })?;
    let stripped = without_managed_blocks(&raw, managed_blocks(&raw)?);
    if stripped.trim().is_empty() {
        bail!("{} 的提示词文件中没有可导入的用户内容", agent.label());
    }

    let preset_name = name
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{} 导入预设", agent.label()));

    upsert_preset_at(
        store_path,
        PromptPresetInput {
            id: None,
            name: preset_name,
            description: format!("从 {} ({}) 导入", agent.label(), agent.file_name()),
            content: stripped,
            tags: vec![agent.id().to_string(), "imported".to_string()],
        },
    )
}

struct ManagedBlock {
    outer: std::ops::Range<usize>,
    body: std::ops::Range<usize>,
}

// Markdown 围栏必须由同一字符且至少同样长的独占行关闭。缩进代码、
// 围栏内示例和行内提到的标记都属于用户正文。
fn managed_blocks(existing: &str) -> anyhow::Result<Vec<ManagedBlock>> {
    let mut blocks = Vec::new();
    let mut open = None;
    let mut fence: Option<(char, usize)> = None;
    let mut offset = 0;
    for raw in existing.split_inclusive('\n') {
        let start = offset;
        offset += raw.len();
        let line = raw.trim_start_matches(' ');
        if raw.len() - line.len() >= 4 {
            continue;
        }
        let line = line.trim_end();
        if let Some((marker, len)) = fence {
            if line.len() >= len && line.chars().all(|ch| ch == marker) {
                fence = None;
            }
            continue;
        }
        if let Some(marker @ ('`' | '~')) = line.chars().next() {
            let len = line.chars().take_while(|ch| *ch == marker).count();
            if len >= 3 && (marker == '~' || !line[len..].contains(marker)) {
                fence = Some((marker, len));
            }
        } else if line == PROMPT_BLOCK_START {
            anyhow::ensure!(open.is_none(), "提示词托管段落存在嵌套标记，请先修复");
            open = Some((start, offset));
        } else if line == PROMPT_BLOCK_END {
            let (outer, inner) = open.take().context("提示词托管段落缺少起始标记，请先修复")?;
            blocks.push(ManagedBlock { outer: outer..offset, body: inner..start });
        }
    }
    anyhow::ensure!(open.is_none(), "提示词托管段落缺少结束标记，请先修复");
    Ok(blocks)
}

fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for raw in tags {
        let tag = raw.trim();
        if !tag.is_empty() && !out.iter().any(|existing: &String| existing == tag) {
            out.push(tag.to_string());
        }
    }
    out
}

fn build_preview(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut chars = trimmed.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn user_home_dir() -> Option<PathBuf> {
    crate::user_dirs::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf())
}

fn env_dir(name: &str, home: Option<&Path>) -> Option<PathBuf> {
    let raw = std::env::var_os(name)?;
    let text = raw.to_string_lossy();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(expand_tilde(trimmed, home))
}

fn expand_tilde(value: &str, home: Option<&Path>) -> PathBuf {
    if let Some(home) = home {
        if value == "~" {
            return home.to_path_buf();
        }
        if let Some(rest) = value
            .strip_prefix("~/")
            .or_else(|| value.strip_prefix("~\\"))
        {
            return home.join(rest);
        }
    }
    PathBuf::from(value)
}

/// Gemini CLI 的配置目录：`$GEMINI_CLI_HOME/.gemini` 或 `~/.gemini`。
fn default_gemini_home_dir() -> PathBuf {
    let home = user_home_dir();
    env_dir("GEMINI_CLI_HOME", home.as_deref())
        .or(home)
        .map(|base| base.join(".gemini"))
        .unwrap_or_else(|| PathBuf::from(".gemini"))
}

/// OpenCode 的配置目录：`$OPENCODE_CONFIG_DIR`、`$XDG_CONFIG_HOME/opencode` 或 `~/.config/opencode`。
fn default_opencode_config_dir() -> PathBuf {
    let home = user_home_dir();
    if let Some(dir) = env_dir("OPENCODE_CONFIG_DIR", home.as_deref()) {
        return dir;
    }
    if let Some(xdg) = env_dir("XDG_CONFIG_HOME", home.as_deref()) {
        return xdg.join("opencode");
    }
    home.map(|base| base.join(".config").join("opencode"))
        .unwrap_or_else(|| PathBuf::from(".config").join("opencode"))
}
