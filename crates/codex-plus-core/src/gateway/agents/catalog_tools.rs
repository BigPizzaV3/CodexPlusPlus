//! 通用 Agent 规格：命令行 Agent（第二批）：YAML / TOML / .env 配置、订阅类 Agent 与本机常见的 Agent。
//!
//! 写法参考 [`super::catalog_core`]。文件末尾是几种格式共用的小工具：YAML 二级键的保注释改写、
//! TOML 表的逐级建立、JSON 值转 TOML 值、dsh 补丁列表的条目读取。
//!
//! Antigravity Desktop 和 CLI（agy）共用 `~/.gemini/config/config.json` 的 gateway 配置，
//! 与 Gemini CLI 的 `.env` 接入分开维护。

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde_json::{Map, Value, json};
use toml_edit::{ArrayOfTables, DocumentMut, InlineTable, Item, Table};

use crate::gateway::agents::catalog_core::output_limit;
use crate::gateway::agents::files::{parse_jsonc, yaml_block};
use crate::gateway::agents::{
    AgentEnv, AgentSpec, AgentWire, FileSet, ModelEntry, ModelProvider, Os, PROVIDER_ID,
    PROVIDER_NAME, PreferenceKind, Preferences, Wiring, YamlDoc, object_entry,
};

pub static SPECS: &[AgentSpec] = &[
    GEMINI_CLI,
    ANTIGRAVITY,
    GOOSE,
    DSH,
    REASONIX,
    HERMES,
    MISTER_MORPH,
    JCODE,
    EMPRYO,
    MINIMAX_CODE,
    DROID,
    CLINE,
    QODER,
    QODER_CN,
    GROK_APP,
    ZCODE,
    WORKBUDDY,
    WORKBUDDY_AI,
    CODEBUDDY,
    ATOMCODE,
    SNOW,
    ANTE,
];

/// 不知道窗口时告诉 Agent 的上下文大小。
const DEFAULT_WINDOW: u64 = 128_000;

/// 模型的窗口，不知道时用 [`DEFAULT_WINDOW`]。
fn window_or_default(window: Option<u64>) -> u64 {
    window.unwrap_or(DEFAULT_WINDOW)
}

/// 主模型带上供应商前缀：`codexplus/<模型>`。
fn prefixed(model: &str) -> String {
    format!("{PROVIDER_ID}/{model}")
}

// ---------------------------------------------------------------- Gemini CLI

/// `$GEMINI_CLI_HOME` 换的是用户目录，配置仍在它下面的 `.gemini`。
fn gemini_dir(env: &AgentEnv) -> PathBuf {
    env.dir_var("GEMINI_CLI_HOME")
        .unwrap_or_else(|| env.home.clone())
        .join(".gemini")
}

fn gemini_path(env: &AgentEnv) -> PathBuf {
    gemini_dir(env).join("settings.json")
}

/// Gemini CLI 只说 Gemini 协议：`.env` 里的 `GOOGLE_GEMINI_BASE_URL` 指向网关，
/// 网关 token 当 `GEMINI_API_KEY`，鉴权方式切到 API Key，模型名写进 `model.name`。
fn write_gemini(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let dir = gemini_dir(env);
    let root = set.json(&dir.join("settings.json"))?;
    object_entry(object_entry(root, "security"), "auth")
        .insert("selectedType".to_string(), json!("gemini-api-key"));
    object_entry(root, "model").insert("name".to_string(), json!(wiring.default_model));
    let dotenv = set.env(&dir.join(".env"))?;
    dotenv.set("GOOGLE_GEMINI_BASE_URL", &wiring.root);
    dotenv.set("GEMINI_API_KEY", &wiring.token);
    Ok(())
}

pub const GEMINI_CLI: AgentSpec = AgentSpec {
    id: "gemini-cli",
    preferences: Preferences::GEMINI,
    name: "Gemini CLI",
    binary: "gemini",
    wire: AgentWire::Gemini,
    // ~/.gemini 也是 Antigravity 的目录，只认命令
    detect: |env| env.has_binary("gemini"),
    config_path: gemini_path,
    write: write_gemini,
    hint: "Gemini CLI 启动时读配置，接入后重开 gemini；临时换模型用 gemini -m <模型>",
};

// ---------------------------------------------------------------- Antigravity

fn antigravity_path(env: &AgentEnv) -> PathBuf {
    env.home.join(".gemini").join("config").join("config.json")
}

/// Antigravity Desktop 与 `agy` 共用的用户级网关配置。
/// 只更新 Codex++ 管理的 `gateway` / `models` 顶层键，保留其它设置和用户的 MCP 配置。
fn write_antigravity(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let path = antigravity_path(env);
    let root = set.json(&path)?;
    root.insert(
        "gateway".to_string(),
        json!({
            "enabled": true,
            "url": wiring.root,
            "apiKey": wiring.token,
            "wireProtocol": "genai"
        }),
    );
    let models = wiring
        .models
        .iter()
        .map(|model| {
            let mut entry = json!({
                "modelId": model.id,
                "displayName": model.display_name,
            });
            if let Some(window) = model.context_window {
                entry["maxTokens"] = json!(window);
            }
            if let Some(max_output_tokens) = model.max_output_tokens {
                entry["maxOutputTokens"] = json!(max_output_tokens);
            }
            if model.supports_reasoning {
                entry["supportsThinking"] = json!(true);
            }
            entry
        })
        .collect::<Vec<_>>();
    root.insert(
        "models".to_string(),
        json!({
            "defaultModelId": wiring.default_model,
            "list": models
        }),
    );
    Ok(())
}

pub const ANTIGRAVITY: AgentSpec = AgentSpec {
    id: "antigravity",
    preferences: Preferences::ReadOnly,
    name: "Antigravity",
    binary: "agy",
    wire: AgentWire::Gemini,
    detect: |env| env.has_binary("agy") || antigravity_path(env).is_file(),
    config_path: antigravity_path,
    write: write_antigravity,
    hint: "Antigravity 和 agy 共用 ~/.gemini/config/config.json，接入后重启桌面端或运行 agy server restart",
};

// ---------------------------------------------------------------- Goose

fn goose_dir(env: &AgentEnv) -> PathBuf {
    if let Some(root) = env.dir_var("GOOSE_PATH_ROOT") {
        return root.join("config");
    }
    if env.os == Os::Windows {
        return env.app_config().join("Block").join("goose").join("config");
    }
    env.xdg_config().join("goose")
}

fn goose_path(env: &AgentEnv) -> PathBuf {
    goose_dir(env).join("config.yaml")
}

/// Goose 的自定义供应商是 `custom_providers/<id>.json` 一个文件；`config.yaml` 里选中它。
/// 新版布局（有 `providers` 或 `active_provider`）用 `active_provider` + `providers.<id>.model`，
/// 旧版用 `GOOSE_PROVIDER` / `GOOSE_MODEL` 两个平铺键。
fn write_goose(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let dir = goose_dir(env);
    let models: Vec<Value> = wiring
        .models
        .iter()
        .map(|model| {
            let mut entry = json!({ "name": model.id });
            if let Some(window) = model.context_window {
                entry["context_limit"] = json!(window);
            }
            entry
        })
        .collect();
    let provider = set.json(
        &dir.join("custom_providers")
            .join(format!("{PROVIDER_ID}.json")),
    )?;
    let fields = [
        ("name", json!(PROVIDER_ID)),
        ("engine", json!("openai")),
        ("display_name", json!(PROVIDER_NAME)),
        ("description", json!("Codex++ 本地服务")),
        ("api_key_env", json!("")),
        ("base_url", json!(wiring.v1())),
        (
            "headers",
            json!({ "Authorization": format!("Bearer {}", wiring.token) }),
        ),
        ("requires_auth", json!(false)),
        ("skip_canonical_filtering", json!(true)),
        ("dynamic_models", json!(models.is_empty())),
        ("models", Value::Array(models)),
    ];
    for (key, value) in fields {
        provider.insert(key.to_string(), value);
    }

    let doc = set.yaml(&dir.join("config.yaml"))?;
    if doc.has("providers") || doc.has("active_provider") {
        doc.set("active_provider", &json!(PROVIDER_ID));
        yaml_set_child(
            doc,
            "providers",
            PROVIDER_ID,
            // 按字母序写：serde_json 开不开 preserve_order（随平台的依赖而变）写出来都一样。
            Some(&json!({ "configured": true, "enabled": true, "model": wiring.default_model })),
        );
    } else {
        doc.set("GOOSE_PROVIDER", &json!(PROVIDER_ID));
        doc.set("GOOSE_MODEL", &json!(wiring.default_model));
    }
    Ok(())
}

pub const GOOSE: AgentSpec = AgentSpec {
    id: "goose",
    preferences: Preferences::ReadOnly,
    name: "Goose",
    binary: "goose",
    wire: AgentWire::Chat,
    detect: |env| goose_dir(env).exists() || env.has_binary("goose"),
    config_path: goose_path,
    write: write_goose,
    hint: "Goose 启动时加载供应商，接入后重启 Goose；在它的模型设置里可换 Codex++ 下的模型",
};

// ---------------------------------------------------------------- DeepSeek Harness (dsh)

/// dsh 读网关 Key 用的变量名（`.env` 与 dsh 自己的密钥库里都写这个名字）。
const DSH_KEY_ENV: &str = "CODEXPLUS_GATEWAY_KEY";
const DSH_BEGIN: &str = "# >>> codex-plus-gateway";
const DSH_BEGIN_LINE: &str =
    "# >>> codex-plus-gateway：由 Codex++ 本地服务写入，断开本地服务时自动移除，请不要手改";
const DSH_END: &str = "# <<< codex-plus-gateway";
const DSH_HEAD: &str = "# dsh 的全局补丁层，叠加在每个 profile 的补丁层之上\n";

fn dsh_dir(env: &AgentEnv) -> PathBuf {
    env.dir_or(&["DSH_HOME"], || env.home_path(".dsh"))
}

/// 全局补丁层 `$DSH_HOME/cordis.patch.yml`：叠加在每个 profile 的补丁层之上，同 id 的条目以它为准。
fn dsh_path(env: &AgentEnv) -> PathBuf {
    dsh_dir(env).join("cordis.patch.yml")
}

/// 各 profile 的补丁层，desktop、web、headless 在前。
fn dsh_profiles(dir: &Path) -> Vec<PathBuf> {
    let root = dir.join("profiles");
    let mut names: Vec<String> = std::fs::read_dir(&root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().join("cordis.patch.yml").is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort_by_key(|name| {
        let rank = match name.as_str() {
            "desktop" => 0,
            "web" => 1,
            "headless" => 2,
            _ => 3,
        };
        (rank, name.clone())
    });
    names
        .into_iter()
        .map(|name| root.join(name).join("cordis.patch.yml"))
        .collect()
}

/// dsh 的补丁列表是顶层 YAML 数组，`YamlDoc` 只认顶层键，所以全局补丁层按整份文件写：
/// 用户原有内容不动，末尾维护一段带首尾标记的块，里面两条补丁——
/// `llm-pi-ai`（自定义供应商，Codex++ 一条路由，用户已有的路由一并带上）与
/// `agent-default-model`（新会话起始的模型）。Key 写进 `$DSH_HOME/.env`（命令行读）和
/// dsh 自己的密钥库 `.credentials.yaml`（桌面版只读它）。
fn write_dsh(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let dir = dsh_dir(env);
    let path = dir.join("cordis.patch.yml");
    let before = set.raw(&path)?.clone();
    let (outside, previous) = split_marked_repairable(before.as_deref().unwrap_or_default(), &path)?;
    let outside = dsh_outside(&outside, &path)?;

    // 用户自己的 llm-pi-ai 配置（dsh 模型页加的供应商）：全局层块外的优先，其次第一个有它的 profile。
    // 补丁按 id 整块替换 config，不带上就会在接入期间把它们藏起来。
    let mut sources = vec![outside.clone()];
    for profile in dsh_profiles(&dir) {
        if let Ok(text) = std::fs::read_to_string(profile) {
            sources.push(text);
        }
    }
    let user_config = sources
        .iter()
        .find_map(|text| patch_entry_config(text, "llm-pi-ai"));
    // 上一次接入写下的块：用户手写在我们这条路由上的 retryPolicy 等字段要带过去（#3566）。
    let previous_config = previous
        .as_deref()
        .and_then(|inside| patch_entry_config(inside, "llm-pi-ai"));

    let block = dsh_block_with(wiring, user_config.as_deref(), previous_config.as_deref());
    let mut text = if before.is_none() {
        DSH_HEAD.to_string()
    } else {
        outside
    };
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&block);
    *set.raw(&path)? = Some(text);

    set.env(&dir.join(".env"))?.set(DSH_KEY_ENV, &wiring.token);
    let credentials = dir.join(".credentials.yaml");
    if credentials.is_file() {
        let doc = set.yaml(&credentials)?;
        // 只认 version 1 的布局，别的交给 dsh 自己迁移
        if doc.scalar("version").as_deref() == Some("1") {
            // yaml_set_child 只会合并块状映射。流式映射的左花括号也可能在注释后的下一行。
            if let Some(block) = doc.block("refs") {
                let mut lines = block.lines();
                let inline = line_value(lines.next().unwrap_or_default());
                let first = if inline.is_empty() {
                    lines
                        .find(|line| is_content(line))
                        .unwrap_or_default()
                        .trim_start()
                } else {
                    inline.as_str()
                };
                // 仅同一行的空映射可直接替换。锚点、别名和标签也可能指向流式映射。
                if inline != "{}" && first.starts_with(['{', '&', '*', '!']) {
                    bail!(".credentials.yaml 的 refs 无法安全合并，请先改为按行展开的普通映射再接入 dsh");
                }
            }
            yaml_set_child(doc, "refs", DSH_KEY_ENV, Some(&json!(wiring.token)));
        }
    }
    Ok(())
}

/// Codex 的档位名 → pi-ai 的 `reasoningEfforts`（档位名 → 分派时发送的写法）。
///
/// pi-ai 只认 off / minimal / low / medium / high / xhigh / max 这七个档位名，
/// 而网关的 Chat 入站把表里没有的档位名一律当成 medium（`chat_inbound::reasoning_effort`），
/// 所以发出去的写法只能落在它认的那几个上，不能自己造词。
///
/// - `none` 是「不发思考参数」，对应 `off` 的空值（pi-ai 文档里 off 就是这样示意）；
/// - `ultra` 没有别的档位名可用，借 `max` 的位置、发 `max`，由网关按上游实有档位收敛；
/// - 同时有 `max` 和 `ultra` 时只认 `max`，不把两档并成一档；
/// - 没有非 off 档位就不写：pi-ai 拒绝只有 off 的表，宁可让该模型没有档位可选。
fn dsh_reasoning_efforts(levels: &[String]) -> Option<Value> {
    let has = |level: &str| levels.iter().any(|item| item == level);
    let mut efforts = Map::new();
    if has("none") {
        efforts.insert("off".to_string(), Value::Null);
    }
    for level in ["minimal", "low", "medium", "high", "xhigh", "max"] {
        if has(level) {
            efforts.insert(level.to_string(), json!(level));
        }
    }
    if !has("max") && (has("ultra") || has("persistent")) {
        efforts.insert("max".to_string(), json!("max"));
    }
    let thinking = efforts.keys().any(|level| level != "off");
    thinking.then_some(Value::Object(efforts))
}

/// 目录里那个默认档位在 pi-ai 这边可接受的写法，按偏好顺序排（第一个是首选）。
fn dsh_default_effort_candidates(level: &str) -> &'static [&'static str] {
    match level {
        "none" | "off" | "disabled" => &["off"],
        "minimal" | "low" => &["low", "minimal", "medium", "high"],
        "medium" => &["medium", "high", "low"],
        "high" => &["high", "medium", "low"],
        "xhigh" | "max" | "ultra" | "persistent" => &["max", "xhigh", "high", "medium", "low"],
        _ => &["medium"],
    }
}

/// 退档用的顺序：先低后高（省 token），首选档位仍排在最前。
///
/// 只在首选档位不是全员公共档时用：压缩这类不带档位的请求不需要思考，退档时取最低的公共
/// 档；能命中首选档位时走 `dsh_default_effort_candidates`，不受这里的顺序影响。
fn dsh_fallback_effort_candidates(level: &str) -> &'static [&'static str] {
    match level {
        "none" | "off" | "disabled" => &["off"],
        "minimal" | "low" => &["low", "minimal", "medium", "high"],
        "medium" => &["medium", "low", "high"],
        "high" => &["high", "low", "medium"],
        "xhigh" | "max" | "ultra" | "persistent" => &["max", "low", "medium", "high", "xhigh"],
        _ => &["medium", "low", "high"],
    }
}

/// 把一份档位表里的档位名映射成 pi-ai 的写法，供路由级 `reasoning` 使用。
///
/// 目录里的档位名（`none` / `low` / `high` / `max` / `ultra`）与 pi-ai 的档位名
/// （`off` / `low` / `medium` / `high` / `xhigh` / `max`）不是同一套，而且每个模型声明过
/// 的档位不一定包含默认档：只在表里真有对应档位时才给，否则交给上游默认。
fn dsh_default_effort(efforts: &Value, level: &str) -> Option<String> {
    let table = efforts.as_object()?;
    dsh_default_effort_candidates(level)
        .iter()
        .find(|candidate| table.contains_key(**candidate))
        .map(|candidate| (*candidate).to_string())
}

/// 路由级 `reasoning` 这个模型是不是也受理。
///
/// pi-ai 把路由默认档按模型逐个校验（`getSupportedThinkingLevels`）：声明过档位的模型受理
/// `off` 和它声明过的那几档，没有档位资料（非推理）的模型只受理 `off`。所以路由默认档取的是
/// 整条路由的交集，只按主模型一个校验，会把同一条路由上缺这一档的模型写坏。
fn dsh_route_effort_supported(model: &super::ModelEntry, level: &str) -> bool {
    if level == "off" {
        return true;
    }
    dsh_reasoning_efforts(&model.reasoning_levels)
        .is_some_and(|efforts| efforts.get(level).is_some())
}

/// 生成 DSH `cordis.patch.yml` 的模型显示名（#3444）：
/// - 常规模型优先用友好显示名（`pretty_model_name`，保留 `<供应商>/` 前缀）；
/// - 模型组不撞名时原样用组名，避免破坏已有展示；
/// - 大小写不敏感撞名时自动消歧（例如 `group/glm-5.3-flash` 与裸 `glm-5.3-flash`），
///   保证每条模型 `name` 唯一，不再被 DSH 选择器折叠。
fn dsh_model_names(models: &[super::ModelEntry]) -> Vec<String> {
    let is_group = |id: &str| {
        id.get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("group/"))
    };
    let bases: Vec<String> = models
        .iter()
        .map(|model| {
            let trimmed = model.display_name.trim();
            if is_group(&model.id) {
                if trimmed.is_empty() {
                    model.id.clone()
                } else {
                    trimmed.to_string()
                }
            } else if !trimmed.is_empty() && trimmed != model.id {
                trimmed.to_string()
            } else {
                crate::gateway::apply::pretty_model_name(&model.id)
            }
        })
        .collect();

    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut group_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (model, base) in models.iter().zip(&bases) {
        let key = base.to_ascii_lowercase();
        *counts.entry(key.clone()).or_insert(0) += 1;
        if is_group(&model.id) {
            *group_counts.entry(key).or_insert(0) += 1;
        }
    }

    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut resolved = Vec::with_capacity(models.len());
    for (model, base) in models.iter().zip(bases) {
        let key = base.to_ascii_lowercase();
        let mut candidate = if counts.get(&key).copied().unwrap_or(0) <= 1 {
            base.clone()
        } else if is_group(&model.id) && group_counts.get(&key).copied().unwrap_or(0) == 1 {
            format!("{base}（模型组）")
        } else {
            format!("{base} ({})", model.id)
        };
        if !seen.insert(candidate.to_ascii_lowercase()) {
            let fallback = format!("{base} ({})", model.id);
            if seen.insert(fallback.to_ascii_lowercase()) {
                candidate = fallback;
            } else {
                let mut suffix = 2usize;
                loop {
                    let numbered = format!("{fallback} #{suffix}");
                    if seen.insert(numbered.to_ascii_lowercase()) {
                        candidate = numbered;
                        break;
                    }
                    suffix += 1;
                }
            }
        }
        resolved.push(candidate);
    }
    resolved
}

#[cfg(test)]
fn dsh_block(wiring: &Wiring, user_config: Option<&str>) -> String {
    dsh_block_with(wiring, user_config, None)
}

/// pi-ai 路由上由 Codex++ 管的字段，每次接入按目录重写。路由上的其它字段（`retryPolicy`、
/// `streamIdleTimeoutMs`、`defaultInput` 等路由级配置）是用户的，接入时原样保留（#3566）。
const DSH_MANAGED_ROUTE_KEYS: &[&str] =
    &["displayName", "apiKeyEnv", "api", "baseURL", "models", "reasoning"];

/// 路由卡名是否属于拆出来的上游卡（`codexplus-<id>`）。
fn is_dsh_split_route_key(key: &str) -> bool {
    key.strip_prefix(PROVIDER_ID)
        .is_some_and(|rest| rest.starts_with('-') && rest.len() > 1)
}

/// 路由卡名是否属于 Codex++ 托管的命名空间（旧单卡 / 公共卡 `codexplus` 或 `codexplus-<id>`）。
fn is_dsh_managed_route_key(key: &str) -> bool {
    key == PROVIDER_ID || is_dsh_split_route_key(key)
}

/// 来源里的 `providers` 是否仍为旧版单卡状态（存在 `codexplus`，且尚无任何 `codexplus-*` 拆分卡）。
fn dsh_source_is_legacy_single_card(source: &str) -> bool {
    let doc = YamlDoc::parse(source);
    let keys = yaml_child_keys(&doc, "providers");
    keys.iter().any(|key| key == PROVIDER_ID) && !keys.iter().any(|key| is_dsh_split_route_key(key))
}

/// 用户写在我们路由上的非托管字段：(键名, 去掉缩进的整段 YAML)。
/// 块外 / profile 里的配置优先于上一次接入块里的同名字段。
///
/// 按上游拆成多张卡后，仅当来源仍是旧版单卡 `codexplus`（尚未拆出 `codexplus-*`）时，
/// 才把旧卡上的用户字段（如 `retryPolicy`）迁移到每张新卡；已拆卡后各卡只读自身字段，
/// 避免多上游公共卡 `codexplus` 上的设置串门污染到单供应商卡。
fn dsh_route_extras(sources: &[Option<&str>], route_key: &str) -> Vec<(String, String)> {
    let mut extras: Vec<(String, String)> = Vec::new();
    let mut collect = |source: Option<&str>, key: &str| {
        let Some(source) = source else {
            return;
        };
        for (key, text) in yaml_grandchild_entries(source, "providers", key) {
            if DSH_MANAGED_ROUTE_KEYS.contains(&key.as_str()) {
                continue;
            }
            extras.retain(|(existing, _)| *existing != key);
            extras.push((key, text));
        }
    };
    if route_key != PROVIDER_ID {
        for source in sources {
            if source.is_some_and(dsh_source_is_legacy_single_card) {
                collect(*source, PROVIDER_ID);
            }
        }
    }
    for source in sources {
        collect(*source, route_key);
    }
    extras
}

/// DSH `@deepseek-ai/dsh-llm-pi-ai` 当前 schema 仅接受的输入模态（#3814）。
/// 写入 `audio`、`video` 等未收录模态会让整个 `llm-pi-ai` 插件配置校验失败。
const DSH_SUPPORTED_INPUT_MODALITIES: &[&str] = &["text", "image"];

/// 把目录声明的输入模态裁剪到 DSH `llm-pi-ai` 允许的集合内（#3814）：
/// - 上游未声明（或全为空白）时保持 #3042 回退「文本+图片」，不把能收图的模型降成纯文本；
/// - 声明非空时仅保留 `text` / `image`（忽略大小写与首尾空白，并去重保序）；
/// - 若声明的模态全部不被 DSH 受理（例如仅 `audio` / `video`），回退 `["text"]`，避免写出空数组。
fn dsh_input_modalities(declared: &[String]) -> Vec<String> {
    if !declared.iter().any(|modality| !modality.trim().is_empty()) {
        return vec!["text".to_string(), "image".to_string()];
    }
    let mut filtered: Vec<String> = Vec::new();
    for modality in declared {
        let normalized = modality.trim().to_ascii_lowercase();
        if let Some(&supported) = DSH_SUPPORTED_INPUT_MODALITIES
            .iter()
            .find(|&&item| item == normalized)
        {
            if !filtered.iter().any(|existing| existing == supported) {
                filtered.push(supported.to_string());
            }
        }
    }
    if filtered.is_empty() {
        vec!["text".to_string()]
    } else {
        filtered
    }
}

/// DSH 里的一张 provider 卡：同一上游供应商的模型放一张卡，DSH 的模型选择器按卡分组。
struct DshRouteGroup {
    /// provider 卡名（`llm-pi-ai.providers` 下的键）。
    key: String,
    /// 选择器里显示的分组名。
    display_name: String,
    /// 这个分组里的模型在 `Wiring.models` 里的下标。
    models: Vec<usize>,
}

/// 供应商 id 转成 DSH provider 卡名：`codexplus-<id>`。
/// 保留字母数字（含中文）、下划线、点、横线；其它字符折成横线，避免破坏 YAML 键或模型引用。
fn dsh_provider_route_key(provider: &ModelProvider) -> String {
    let mut slug = String::new();
    for ch in provider.id.trim().chars() {
        if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            slug.push(ch);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        format!("{PROVIDER_ID}-{:08x}", dsh_short_hash(provider.id.trim()))
    } else {
        format!("{PROVIDER_ID}-{slug}")
    }
}

fn dsh_short_hash(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn dsh_provider_display_name(provider: &ModelProvider) -> String {
    let name = provider.name.trim();
    let name = if name.is_empty() {
        provider.id.trim()
    } else {
        name
    };
    format!("{PROVIDER_NAME} {name}")
}

/// 按上游供应商把模型分组：每个供应商一张卡，保持模型在 `Wiring.models` 里的先后顺序；
/// 没有单一上游的模型（自动组 / 跨供应商模型组）落到公共卡 `codexplus`。
fn dsh_route_groups(models: &[ModelEntry]) -> Vec<DshRouteGroup> {
    let mut groups: Vec<DshRouteGroup> = Vec::new();
    let mut by_identity: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut used_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (index, model) in models.iter().enumerate() {
        let (identity, base_key, display_name) = match &model.provider {
            Some(provider) => (
                format!("provider:{}", provider.id),
                dsh_provider_route_key(provider),
                dsh_provider_display_name(provider),
            ),
            None => (
                "shared".to_string(),
                PROVIDER_ID.to_string(),
                format!("{PROVIDER_NAME} 多上游"),
            ),
        };
        let group_index = if let Some(&existing) = by_identity.get(&identity) {
            existing
        } else {
            let mut key = base_key.clone();
            let mut suffix = 2usize;
            while used_keys.contains(&key) {
                key = format!("{base_key}-{suffix}");
                suffix += 1;
            }
            used_keys.insert(key.clone());
            let index = groups.len();
            groups.push(DshRouteGroup {
                key,
                display_name,
                models: Vec::new(),
            });
            by_identity.insert(identity, index);
            index
        };
        groups[group_index].models.push(index);
    }
    // 两家供应商显示名相同时补上 id，免得选择器里出现两个同名分组。
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for group in &mut groups {
        if !seen.insert(group.display_name.to_ascii_lowercase()) {
            let id = group
                .models
                .first()
                .and_then(|&index| models[index].provider.as_ref())
                .map(|provider| provider.id.as_str())
                .unwrap_or(&group.key);
            group.display_name = format!("{} ({id})", group.display_name);
        }
    }
    groups
}

/// 路由级默认档位（pi-ai 的模型条目没有这个字段）。取主模型声明过的默认档，且必须落在
/// 这张卡上每个模型的档位表里——pi-ai 拿路由默认档逐模型校验，卡里只要有一个模型不支持它，
/// 那个模型的请求就会在发出去之前被拒（压缩这类不带会话档位的请求必踩）。
///
/// 主模型那个档位不是公共档时，退到第一个全员受理的档：档位对不齐的纯推理路由在真实池子
/// 里是常态，整个不写会让普通会话也一起回落（用户没选档位时请求不带档位，走的就是这个默
/// 认档）。退档按「先低后高」走，压缩这类请求不需要思考，取最低的公共档就够。退档只退到
/// 非 off 的档，退不到才不写——写 off 等于给会推理的模型把思考关掉。
fn dsh_route_default_effort(models: &[ModelEntry], main: Option<&ModelEntry>) -> Option<String> {
    let route_supports = |level: &str| {
        models
            .iter()
            .all(|model| dsh_route_effort_supported(model, level))
    };
    let main_model = main.or_else(|| models.first());
    main_model
        .and_then(|model| {
            let efforts = dsh_reasoning_efforts(&model.reasoning_levels)?;
            let level = model.default_reasoning_level.as_deref()?;
            dsh_default_effort(&efforts, level)
        })
        .filter(|level| route_supports(level))
        .or_else(|| {
            let level = main_model?.default_reasoning_level.as_deref()?;
            dsh_fallback_effort_candidates(level)
                .iter()
                .copied()
                .filter(|candidate| *candidate != "off")
                .find(|candidate| route_supports(candidate))
                .map(|candidate| candidate.to_string())
        })
}

fn dsh_route_json(
    wiring: &Wiring,
    models: &[ModelEntry],
    display_name: &str,
    default_effort: Option<String>,
) -> Value {
    let display_names = dsh_model_names(models);
    let entries: Vec<Value> = models
        .iter()
        .zip(display_names)
        .map(|(model, name)| {
            let modalities = dsh_input_modalities(&model.input_modalities);
            let mut entry = json!({ "id": model.id, "name": name, "input": modalities });
            if let Some(window) = model.context_window {
                entry["contextWindow"] = json!(window);
            }
            // 有真实输出上限就用它，没有才按窗口推算。
            if let Some(max) = model.max_output_tokens {
                entry["maxTokens"] = json!(max);
            } else if let Some(window) = model.context_window {
                entry["maxTokens"] = json!(output_limit(window));
            }
            // 有档位元数据才写：选择器只给声明过档位的模型显示「推理强度」。
            // 合并后的档位表跨供应商取并集，只保证「至少有一档」，不保证每家都支持同一个档位。
            if let Some(efforts) = dsh_reasoning_efforts(&model.reasoning_levels) {
                entry["reasoningEfforts"] = efforts;
            }
            entry
        })
        .collect();
    let mut route = json!({
        "displayName": display_name,
        "apiKeyEnv": DSH_KEY_ENV,
        "api": "openai-completions",
        "baseURL": wiring.v1(),
        "models": entries,
    });
    if let Some(level) = default_effort {
        route["reasoning"] = json!(level);
    }
    route
}

fn dsh_block_with(
    wiring: &Wiring,
    user_config: Option<&str>,
    previous_config: Option<&str>,
) -> String {
    let groups = dsh_route_groups(&wiring.models);
    let mut config = YamlDoc::parse(user_config.unwrap_or_default());
    // 清理 user_config 里 Codex++ 托管命名空间下的旧卡（旧版单卡 `codexplus` 与已删供应商遗留的
    // `codexplus-*` 覆盖），免得过期清单或残缺条目继续留在配置里触发 DSH 校验失败；
    // 用户自定义字段仍从原始 `previous_config` / `user_config` 提取。
    for key in yaml_child_keys(&config, "providers") {
        if is_dsh_managed_route_key(&key) {
            yaml_set_child(&mut config, "providers", &key, None);
        }
    }
    let sources = [previous_config, user_config];
    let mut write_route = |key: &str, route: &Value| {
        let extras = dsh_route_extras(&sources, key);
        yaml_set_child(&mut config, "providers", key, Some(route));
        if !extras.is_empty() {
            let text: String = extras.into_iter().map(|(_, text)| text).collect();
            yaml_extend_child(&mut config, "providers", key, &text);
        }
    };
    // `yaml_set_child` 新增子键插在映射开头；倒序写入才能让最终卡片顺序与 `Wiring.models` 一致。
    for group in groups.iter().rev() {
        let group_models: Vec<ModelEntry> = group
            .models
            .iter()
            .map(|&index| wiring.models[index].clone())
            .collect();
        let main = group_models
            .iter()
            .find(|model| model.id == wiring.default_model);
        let default_effort = dsh_route_default_effort(&group_models, main);
        let route = dsh_route_json(wiring, &group_models, &group.display_name, default_effort);
        write_route(&group.key, &route);
    }
    if groups.is_empty() {
        let route = dsh_route_json(wiring, &[], &format!("{PROVIDER_NAME} 多上游"), None);
        write_route(PROVIDER_ID, &route);
    }
    let default_provider = groups
        .iter()
        .find(|group| {
            group
                .models
                .iter()
                .any(|&index| wiring.models[index].id == wiring.default_model)
        })
        .or_else(|| groups.first())
        .map(|group| group.key.as_str())
        .unwrap_or(PROVIDER_ID);

    let mut out = format!(
        "{DSH_BEGIN_LINE}\n- id: llm-pi-ai\n  name: \"@deepseek-ai/dsh-llm-pi-ai\"\n  config:\n"
    );
    out.push_str(&indent_lines(&config.render(), 4));
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "- id: agent-default-model\n  name: \"@deepseek-ai/dsh-agent-default-model\"\n  config:\n    provider: {}\n    model: {}\n{DSH_END}\n",
        json_string(default_provider),
        json_string(&wiring.default_model),
    ));
    out
}

/// 去掉块外的 `[]`（dsh 给空 profile 写的流式空列表）；块外不是块状列表时拒绝改动。
fn dsh_outside(text: &str, path: &Path) -> anyhow::Result<String> {
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == "[]" {
            continue;
        }
        if is_content(line)
            && leading_spaces(line) == 0
            && !line.starts_with("- ")
            && trimmed != "-"
            && !trimmed.starts_with("---")
        {
            bail!(
                "{} 不是块状的 YAML 列表，为免改坏没有改动它",
                path.display()
            );
        }
        out.push_str(line);
    }
    Ok(out)
}

fn is_dsh_begin(line: &str) -> bool {
    line.strip_prefix(DSH_BEGIN).is_some_and(|tail| {
        tail.is_empty() || tail.starts_with(['：', ':']) || tail.starts_with(char::is_whitespace)
    })
}

/// 把文本拆成「标记块之外」和「标记块」两部分。
fn split_marked(text: &str, path: &Path) -> anyhow::Result<(String, Option<String>)> {
    let mut outside = String::new();
    let mut block: Option<String> = None;
    let mut inside = false;
    for line in text.split_inclusive('\n') {
        if is_dsh_begin(line) {
            // 第一块缺尾标记时，下一块的结束标记不能替它闭合，否则会吞掉中间的用户条目。
            if block.is_some() {
                bail!("{} 里有重复的 Codex++ 起始标记，无法确认要还原的范围", path.display());
            }
            inside = true;
            block = Some(line.to_string());
            continue;
        }
        if inside {
            block.get_or_insert_with(String::new).push_str(line);
            if line.trim() == DSH_END {
                inside = false;
            }
            continue;
        }
        outside.push_str(line);
    }
    if inside {
        bail!(
            "{} 里 Codex++ 写入的块缺少结束标记，为免改坏没有改动它",
            path.display()
        );
    }
    Ok((outside, block))
}

/// 残块里要摘掉的、我们写的两条顶层条目（dsh_block 只写这两条）。
const DSH_OWNED_ENTRIES: [&str; 2] = ["- id: llm-pi-ai", "- id: agent-default-model"];

fn is_dsh_owned_entry(trimmed: &str) -> bool {
    DSH_OWNED_ENTRIES.iter().any(|id| {
        trimmed == *id || trimmed.starts_with(&format!("{id} "))
    })
}

/// 与 `split_marked` 相同，但缺结束标记或有重复起始标记时，改为「保守摘除」交回调用方
/// 重写：从每个起始标记（含前面已完整、后面残留的多块情形）起，摘掉首尾标记行和
/// 我们写的两条顶层条目；遇到第一个其它 id 的顶层条目就停，其后内容（包括残块之后
/// 用户自己的条目）一律原样保留。写入是原子的（settings::atomic_write），不会留半截
/// 块，残块多半是 dsh 或用户改写文件造成的，所以宁可少删不可多删。只用于重写路径；
/// 还原（restore）仍走严格版本，不能把无法确认归属的内容当块外悄悄删掉。
fn split_marked_repairable(
    text: &str,
    path: &Path,
) -> anyhow::Result<(String, Option<String>)> {
    match split_marked(text, path) {
        Ok(result) => Ok(result),
        Err(_) => {
            if !text.contains(DSH_BEGIN) {
                bail!("{} 的托管块缺结束标记且找不到起始标记", path.display());
            }
            let mut outside = String::new();
            // 正在摘我们的条目（从某个起始标记起）
            let mut stripping = false;
            for line in text.split_inclusive('\n') {
                let trimmed = line.trim_end();
                if is_dsh_begin(line) {
                    stripping = true;
                    continue;
                }
                // 游离的结束标记行（含带行首空格的）也是我们写的；
                // 完整块结束后停止摘除，以免丢掉块与下一块之间的用户内容。
                if line.trim() == DSH_END {
                    stripping = false;
                    continue;
                }
                if stripping {
                    if trimmed.is_empty() {
                        continue;
                    }
                    if leading_spaces(line) > 0 {
                        continue; // 我们条目的缩进续行
                    }
                    if is_dsh_owned_entry(trimmed) {
                        continue;
                    }
                    // 用户的顶层条目/内容到了：从这里起原样保留
                    stripping = false;
                }
                outside.push_str(line);
            }
            if !outside.is_empty() && !outside.ends_with('\n') {
                outside.push('\n');
            }
            Ok((outside, None))
        }
    }
}

/// 末行注释丢失时，只在拼回原文能匹配上一次写入的整份指纹时允许断开。
/// 不把修复用的中间内容写入磁盘。旧存档无指纹、用户同时编辑过或还有别的残缺时仍严格拒绝。
pub(super) fn restore_saved_dsh_patch(
    path: &Path,
    saved: &super::files::StashedFile,
    current: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let before = saved.stash.before.as_deref();
    if let Some(text) = current
        && saved.written_hash.is_some()
        && !text.trim_end().ends_with(DSH_END)
        && text.lines().any(is_dsh_begin)
    {
        let newline = if text.ends_with('\n') { "" } else { "\n" };
        let repaired = format!("{text}{newline}{DSH_END}\n");
        if saved.matches_written(&repaired) {
            return restore_dsh_patch(path, before, Some(&repaired));
        }
    }
    restore_dsh_patch(path, before, current)
}

/// 断开只撤销网关的标记块，接入期间新增或改写的用户补丁仍保留。
pub(super) fn restore_dsh_patch(
    path: &Path,
    before: Option<&str>,
    current: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let Some(current) = current else {
        return Ok(None);
    };
    let (outside, block) = split_marked(current, path)?;
    let Some(block) = block else {
        return Ok(Some(current.to_string()));
    };
    let Ok((before_outside, before_block)) = split_marked(before.unwrap_or_default(), path) else {
        // 接入前已是残块，刷新时只摘过确认归属的条目。当前块完整时从当前文件精确撤掉它，
        // 保留包括后续编辑在内的全部块外原文，不把旧的残缺托管块再写回去。
        return Ok(Some(outside));
    };
    let mut written_outside = if before.is_none() {
        DSH_HEAD.to_string()
    } else {
        dsh_outside(&before_outside, path)?
    };
    if !written_outside.is_empty() && !written_outside.ends_with('\n') {
        written_outside.push('\n');
    }
    if outside == written_outside {
        return Ok(before.map(str::to_string));
    }
    let mut restored = current.replacen(&block, before_block.as_deref().unwrap_or_default(), 1);
    if before.is_none() {
        restored = restored.strip_prefix(DSH_HEAD).unwrap_or(&restored).to_string();
    }
    Ok(if before.is_none() && restored.is_empty() { None } else { Some(restored) })
}

// ---------------------------------------------------------------- Reasonix Studio

const REASONIX_KEY_ENV: &str = "CODEXPLUS_REASONIX_API_KEY";

fn reasonix_dir(env: &AgentEnv) -> PathBuf {
    env.dir_or(&["REASONIX_HOME"], || {
        if env.os == Os::Windows {
            env.app_config().join("reasonix")
        } else {
            env.home_path(".reasonix")
        }
    })
}

fn reasonix_path(env: &AgentEnv) -> PathBuf {
    reasonix_dir(env).join("config.toml")
}

/// Studio 与命令行共用 `config.toml` 和 `.env`：`[[providers]]` 里一条 `name = "codexplus"`，
/// `default_model` 指向它；桌面版有供应商白名单时把它加进去。
fn write_reasonix(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let dir = reasonix_dir(env);
    let doc = set.toml(&dir.join("config.toml"))?;
    let mut overrides = InlineTable::new();
    for model in &wiring.models {
        let mut entry = InlineTable::new();
        // 网关不知道模型支不支持思考强度，不让 Reasonix 发
        entry.insert("reasoning_protocol", "none".into());
        if let Some(window) = model.context_window {
            entry.insert("context_window", toml_int(window));
            entry.insert(
                "max_output_tokens",
                toml_int(crate::gateway::agents::catalog_core::model_output_limit(
                    model, window,
                )),
            );
        } else if let Some(max) = model.max_output_tokens {
            entry.insert("max_output_tokens", toml_int(max));
        }
        overrides.insert(&model.id, toml_edit::Value::InlineTable(entry));
    }
    let mut provider = Table::new();
    toml_set(&mut provider, "name", &json!(PROVIDER_ID));
    toml_set(&mut provider, "kind", &json!("openai"));
    toml_set(&mut provider, "base_url", &json!(wiring.v1()));
    toml_set(&mut provider, "api_key_env", &json!(REASONIX_KEY_ENV));
    toml_set(
        &mut provider,
        "models",
        &Value::Array(wiring.model_ids().map(|id| json!(id)).collect()),
    );
    toml_set(&mut provider, "default", &json!(wiring.default_model));
    toml_set(&mut provider, "no_proxy", &json!(true));
    provider.insert(
        "model_overrides",
        Item::Value(toml_edit::Value::InlineTable(overrides)),
    );

    match doc.get_mut("providers") {
        None => {
            let mut list = ArrayOfTables::new();
            list.push(provider);
            doc.insert("providers", Item::ArrayOfTables(list));
        }
        Some(Item::ArrayOfTables(list)) => {
            let existing = list
                .iter()
                .position(|table| table.get("name").and_then(Item::as_str) == Some(PROVIDER_ID));
            match existing.and_then(|index| list.get_mut(index)) {
                Some(table) => *table = provider,
                None => list.push(provider),
            }
        }
        Some(_) => bail!(
            "Reasonix 的 config.toml 里 providers 不是 [[providers]] 表数组，为免改坏没有改动它"
        ),
    }
    doc.insert(
        "default_model",
        Item::Value(prefixed(&wiring.default_model).into()),
    );
    if let Some(access) = doc
        .get_mut("desktop")
        .and_then(|desktop| desktop.get_mut("provider_access"))
        .and_then(Item::as_array_mut)
        && !access
            .iter()
            .any(|value| value.as_str() == Some(PROVIDER_ID))
    {
        access.push(PROVIDER_ID);
    }
    set.env(&dir.join(".env"))?
        .set(REASONIX_KEY_ENV, &wiring.token);
    Ok(())
}

pub const REASONIX: AgentSpec = AgentSpec {
    id: "reasonix",
    preferences: Preferences::ReadOnly,
    name: "Reasonix Studio",
    binary: "reasonix",
    wire: AgentWire::Chat,
    detect: |env| reasonix_dir(env).exists() || env.has_binary("reasonix"),
    config_path: reasonix_path,
    write: write_reasonix,
    hint: "在 Reasonix 里选 Codex++ 下的模型；接入后重启 Studio 或 reasonix",
};

pub const DSH: AgentSpec = AgentSpec {
    id: "dsh",
    preferences: Preferences::ReadOnly,
    name: "DeepSeek Harness",
    binary: "dsh",
    wire: AgentWire::Chat,
    detect: |env| dsh_dir(env).exists() || env.has_binary("dsh"),
    config_path: dsh_path,
    write: write_dsh,
    hint: "在 dsh 的模型列表里选 Codex++ 下的模型；新会话生效",
};

// ---------------------------------------------------------------- Hermes Agent

fn hermes_root(env: &AgentEnv) -> PathBuf {
    env.dir_or(&["HERMES_HOME"], || {
        if env.os == Os::Windows {
            env.local_app_data().join("hermes")
        } else {
            env.home_path(".hermes")
        }
    })
}

/// 当前生效的配置目录：`active_profile` 指向的 profile，否则根目录。
fn hermes_dir(env: &AgentEnv) -> PathBuf {
    let root = hermes_root(env);
    if let Ok(text) = std::fs::read_to_string(root.join("active_profile")) {
        let name = text.trim_start_matches('\u{feff}').trim();
        if !name.is_empty() && name != "default" && !name.contains(['/', '\\']) {
            let dir = root.join("profiles").join(name);
            if dir.is_dir() {
                return dir;
            }
        }
    }
    root
}

fn hermes_path(env: &AgentEnv) -> PathBuf {
    hermes_dir(env).join("config.yaml")
}

/// `providers.codexplus` 一条 OpenAI 兼容供应商，`model.provider` / `model.default` 选中它。
/// 两个顶层块都只改这几个二级键，`model:` 块里的大段注释原样保留。
fn write_hermes(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let doc = set.yaml(&hermes_path(env))?;
    let provider = json!({
        "name": PROVIDER_NAME,
        "base_url": wiring.v1(),
        "api_key": wiring.token,
        "api_mode": "chat_completions",
        "models": wiring.model_ids().collect::<Vec<_>>(),
    });
    yaml_set_child(doc, "providers", PROVIDER_ID, Some(&provider));
    yaml_set_child(doc, "model", "provider", Some(&json!(PROVIDER_ID)));
    yaml_set_child(doc, "model", "default", Some(&json!(wiring.default_model)));
    Ok(())
}

pub const HERMES: AgentSpec = AgentSpec {
    id: "hermes",
    preferences: Preferences::ReadOnly,
    name: "Hermes Agent",
    binary: "hermes",
    wire: AgentWire::Chat,
    detect: |env| hermes_root(env).exists() || env.has_binary("hermes"),
    config_path: hermes_path,
    write: write_hermes,
    hint: "用 hermes model 或会话里的模型选择器换 Codex++ 下的模型；接入后重开 hermes",
};

// ---------------------------------------------------------------- Mister Morph

fn morph_path(env: &AgentEnv) -> PathBuf {
    env.var("MISTER_MORPH_CONFIG")
        .map(|value| env.expand(&value))
        .unwrap_or_else(|| env.home_path(".morph").join("config.yaml"))
}

/// 它没有供应商列表，只能接管 `llm` 下的端点、Key 和模型（Responses 协议）。
fn write_morph(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let doc = set.yaml(&morph_path(env))?;
    let fields = [
        ("inference_provider", json!("openai_response_compatible")),
        ("endpoint", json!(wiring.v1())),
        ("api_key", json!(wiring.token)),
        ("model", json!(wiring.default_model)),
    ];
    for (key, value) in fields {
        yaml_set_child(doc, "llm", key, Some(&value));
    }
    // 原来模型的窗口不再适用：知道就写，不知道就去掉
    let window = wiring
        .window(&wiring.default_model)
        .map(|window| json!(window));
    yaml_set_child(doc, "llm", "context_window_tokens", window.as_ref());
    Ok(())
}

pub const MISTER_MORPH: AgentSpec = AgentSpec {
    id: "mister-morph",
    preferences: Preferences::ReadOnly,
    name: "Mister Morph",
    // morph 这个命令名别的工具也在用
    binary: "",
    wire: AgentWire::Responses,
    detect: |env| morph_path(env).exists() || env.home_path(".morph").exists(),
    config_path: morph_path,
    write: write_morph,
    hint: "Mister Morph 只用一个模型，换模型请在 Codex++ 里改；接入后重开 morph",
};

// ---------------------------------------------------------------- jcode

fn jcode_dir(env: &AgentEnv) -> PathBuf {
    env.dir_or(&["JCODE_HOME"], || env.home_path(".jcode"))
}

fn jcode_path(env: &AgentEnv) -> PathBuf {
    jcode_dir(env).join("config.toml")
}

/// `[providers.codexplus]`（openai-compatible，模型表一并写上），`[provider]` 的默认供应商与模型指向它。
fn write_jcode(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let doc = set.toml(&jcode_path(env))?;
    let models: Vec<Value> = wiring
        .models
        .iter()
        .map(|model| {
            json!({
                "id": model.id,
                "context_window": window_or_default(model.context_window),
                "input": ["text"],
            })
        })
        .collect();
    let provider = toml_table(doc, &["providers", PROVIDER_ID])?;
    toml_set(provider, "type", &json!("openai-compatible"));
    toml_set(provider, "base_url", &json!(wiring.v1()));
    toml_set(provider, "api_key", &json!(wiring.token));
    // 回环地址上 jcode 默认不发 Key
    toml_set(provider, "requires_api_key", &json!(true));
    toml_set(provider, "default_model", &json!(wiring.default_model));
    toml_set(provider, "models", &Value::Array(models));
    let pick = toml_table(doc, &["provider"])?;
    toml_set(pick, "default_provider", &json!(PROVIDER_ID));
    toml_set(pick, "default_model", &json!(wiring.default_model));
    Ok(())
}

pub const JCODE: AgentSpec = AgentSpec {
    id: "jcode",
    preferences: Preferences::Editable {
        section: Some("display"),
        fields: &[("theme", PreferenceKind::Text)],
    },
    name: "jcode",
    binary: "jcode",
    wire: AgentWire::Chat,
    detect: |env| jcode_dir(env).exists() || env.has_binary("jcode"),
    config_path: jcode_path,
    write: write_jcode,
    hint: "在 jcode 里用 /model 选 Codex++ 下的模型；接入后重启 jcode",
};

// ---------------------------------------------------------------- Empryo

const EMPRYO_KEY_ENV: &str = "CODEXPLUS_EMPRYO_KEY";

/// `~/.empryo`；改名前的 `~/.soulforge` 还在而新目录没有时用旧的。
fn empryo_dir(env: &AgentEnv) -> PathBuf {
    let dir = env.home_path(".empryo");
    let legacy = env.home_path(".soulforge");
    if !dir.exists() && legacy.exists() {
        return legacy;
    }
    dir
}

fn empryo_path(env: &AgentEnv) -> PathBuf {
    empryo_dir(env).join("config.json")
}

/// `providers` 数组里一条 Codex++，`defaultModel` 选中它。自定义供应商的 Key 只能按 `envVar`
/// 取：环境变量没有时 Empryo 会去同目录的 `secrets.json` 按变量名找，网关 token 就写在那里。
fn write_empryo(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let dir = empryo_dir(env);
    let models: Vec<Value> = wiring
        .models
        .iter()
        .map(|model| {
            let mut entry = json!({ "id": model.id, "name": model.display_name });
            if let Some(window) = model.context_window {
                entry["contextWindow"] = json!(window);
            }
            entry
        })
        .collect();
    let root = set.json(&dir.join("config.json"))?;
    let providers = array_entry(root, "providers");
    providers.retain(|entry| entry.get("id").and_then(Value::as_str) != Some(PROVIDER_ID));
    providers.push(json!({
        "id": PROVIDER_ID,
        "name": PROVIDER_NAME,
        "baseURL": wiring.v1(),
        "envVar": EMPRYO_KEY_ENV,
        "modelsAPI": format!("{}/models", wiring.v1()),
        "models": models,
    }));
    root.insert(
        "defaultModel".to_string(),
        json!(prefixed(&wiring.default_model)),
    );
    set.json(&dir.join("secrets.json"))?
        .insert(EMPRYO_KEY_ENV.to_string(), json!(wiring.token));
    Ok(())
}

pub const EMPRYO: AgentSpec = AgentSpec {
    id: "empryo",
    preferences: Preferences::ReadOnly,
    name: "Empryo",
    binary: "empryo",
    wire: AgentWire::Chat,
    detect: |env| {
        env.home_path(".empryo").exists()
            || env.home_path(".soulforge").exists()
            || env.has_binary("empryo")
    },
    config_path: empryo_path,
    write: write_empryo,
    hint: "在 Empryo 的模型选择里选 Codex++ 下的模型；接入后重启 empryo",
};

// ---------------------------------------------------------------- MiniMax Code

fn minimax_path(env: &AgentEnv) -> PathBuf {
    env.dir_or(&["MINIMAX_DATA_DIR"], || env.home_path(".minimax"))
        .join("config.yaml")
}

/// `custom_provider.codexplus`（Anthropic Messages），`defaultModel` 写成
/// `custom_provider:codexplus/<模型>`。用户的其它自定义供应商在同一块里，只改这一个二级键。
fn write_minimax(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let mut models = Map::new();
    for model in &wiring.models {
        let mut entry = json!({ "name": model.display_name });
        if let Some(window) = model.context_window {
            entry["limit"] = json!({
                "context": window,
                "output": crate::gateway::agents::catalog_core::model_output_limit(model, window)
            });
        }
        models.insert(model.id.clone(), entry);
    }
    let provider = json!({
        "name": PROVIDER_NAME,
        "kind": "custom",
        "enabled": true,
        "api": "anthropic-messages",
        "options": { "apiKey": wiring.token, "baseURL": wiring.root, "authMode": "api-key" },
        "models": models,
    });
    let doc = set.yaml(&minimax_path(env))?;
    yaml_set_child(doc, "custom_provider", PROVIDER_ID, Some(&provider));
    doc.set(
        "defaultModel",
        &json!(format!(
            "custom_provider:{PROVIDER_ID}/{}",
            wiring.default_model
        )),
    );
    Ok(())
}

pub const MINIMAX_CODE: AgentSpec = AgentSpec {
    id: "minimax-code",
    preferences: Preferences::ReadOnly,
    name: "MiniMax Code",
    binary: "mcode",
    wire: AgentWire::Anthropic,
    detect: |env| minimax_path(env).parent().is_some_and(Path::exists) || env.has_binary("mcode"),
    config_path: minimax_path,
    write: write_minimax,
    hint: "在 mcode 里用 /model 选 Codex++ 下的模型；接入后重启 mcode",
};

// ---------------------------------------------------------------- Droid (Factory)

const DROID_ID_PREFIX: &str = "custom:codexplus/";

fn droid_path(env: &AgentEnv) -> PathBuf {
    env.dir_var("FACTORY_HOME_OVERRIDE")
        .map(|dir| dir.join(".factory"))
        .unwrap_or_else(|| env.home_path(".factory"))
        .join("settings.json")
}

/// Droid 按模型名猜厂商：名字像 OpenAI / Claude 的模型挂在别的协议上会在每次开会话时告警，
/// 这类模型按它要的协议写，其余走 Chat Completions。
fn droid_provider(model: &str) -> &'static str {
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    let mut chars = name.chars();
    let o_series = chars.next() == Some('o') && chars.next().is_some_and(|ch| ch.is_ascii_digit());
    if name.starts_with("gpt") || name.contains("codex") || o_series {
        "openai"
    } else if ["claude", "haiku", "sonnet", "opus"]
        .iter()
        .any(|word| name.contains(word))
    {
        "anthropic"
    } else {
        "generic-chat-completion-api"
    }
}

/// `customModels`（BYOK）里每个模型一条，id 统一 `custom:codexplus/<模型>`；
/// `sessionDefaultSettings.model` 选中主模型。
fn write_droid(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let root = set.json(&droid_path(env))?;
    let models = array_entry(root, "customModels");
    models.retain(|entry| {
        !entry
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.starts_with(DROID_ID_PREFIX))
    });
    for model in &wiring.models {
        let provider = droid_provider(&model.id);
        let base_url = if provider == "anthropic" {
            wiring.root.clone()
        } else {
            wiring.v1()
        };
        let mut entry = json!({
            "model": model.id,
            "id": format!("{DROID_ID_PREFIX}{}", model.id),
            "displayName": model.display_name,
            "baseUrl": base_url,
            "apiKey": wiring.token,
            "provider": provider,
            "noImageSupport": true,
        });
        if let Some(window) = model.context_window {
            entry["maxContextLimit"] = json!(window);
            entry["maxOutputTokens"] = json!(
                crate::gateway::agents::catalog_core::model_output_limit(model, window)
            );
        } else if let Some(max) = model.max_output_tokens {
            entry["maxOutputTokens"] = json!(max);
        }
        models.push(entry);
    }
    object_entry(root, "sessionDefaultSettings").insert(
        "model".to_string(),
        json!(format!("{DROID_ID_PREFIX}{}", wiring.default_model)),
    );
    Ok(())
}

pub const DROID: AgentSpec = AgentSpec {
    id: "droid",
    preferences: Preferences::Editable {
        section: None,
        fields: &[("includeCoAuthoredByDroid", PreferenceKind::Bool)],
    },
    name: "Droid",
    binary: "droid",
    wire: AgentWire::Chat,
    detect: |env| droid_path(env).parent().is_some_and(Path::exists) || env.has_binary("droid"),
    config_path: droid_path,
    write: write_droid,
    hint: "在 droid 里用 /model 的自定义模型里选 Codex++ 下的模型；新会话生效",
};

// ---------------------------------------------------------------- Cline (CLI)

const CLINE_SLOT: &str = "openai-compatible";

fn cline_data(env: &AgentEnv) -> PathBuf {
    env.dir_var("CLINE_DATA_DIR").unwrap_or_else(|| {
        env.dir_or(&["CLINE_DIR"], || env.home_path(".cline"))
            .join("data")
    })
}

fn cline_path(env: &AgentEnv) -> PathBuf {
    cline_data(env).join("settings").join("providers.json")
}

/// 自建供应商会被 Cline 拒绝，只能占用它内置的 openai-compatible：`providers.json` 里填地址、
/// Key、模型并设为正在用的；`models.json` 里给它列上网关的模型（替换内置那份只有 gpt-4o 的列表）。
fn write_cline(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let settings_dir = cline_data(env).join("settings");
    let root = set.json(&settings_dir.join("providers.json"))?;
    if root.is_empty() {
        root.insert("version".to_string(), json!(1));
    }
    let settings = json!({
        "provider": CLINE_SLOT,
        "apiKey": wiring.token,
        "model": wiring.default_model,
        "baseUrl": wiring.v1(),
    });
    let providers = object_entry(root, "providers");
    // 内容没变就沿用原来的时间戳，免得每次重写都改动文件
    let updated_at = providers
        .get(CLINE_SLOT)
        .filter(|entry| entry.get("settings") == Some(&settings))
        .and_then(|entry| entry.get("updatedAt").cloned())
        .unwrap_or_else(|| json!(iso_now()));
    providers.insert(
        CLINE_SLOT.to_string(),
        json!({ "settings": settings, "updatedAt": updated_at, "tokenSource": "manual" }),
    );
    root.insert("lastUsedProvider".to_string(), json!(CLINE_SLOT));

    let mut models = Map::new();
    for model in &wiring.models {
        let mut entry = json!({
            "id": model.id,
            "name": model.display_name,
            "capabilities": ["streaming", "tools"],
        });
        if let Some(window) = model.context_window {
            entry["contextWindow"] = json!(window);
            entry["maxTokens"] = json!(crate::gateway::agents::catalog_core::model_output_limit(
                model, window
            ));
        } else if let Some(max) = model.max_output_tokens {
            entry["maxTokens"] = json!(max);
        }
        models.insert(model.id.clone(), entry);
    }
    let list = set.json(&settings_dir.join("models.json"))?;
    if list.is_empty() {
        list.insert("version".to_string(), json!(1));
    }
    object_entry(list, "providers").insert(
        CLINE_SLOT.to_string(),
        json!({
            "provider": {
                "name": PROVIDER_NAME,
                "baseUrl": wiring.v1(),
                "defaultModelId": wiring.default_model,
            },
            "models": models,
        }),
    );
    Ok(())
}

pub const CLINE: AgentSpec = AgentSpec {
    id: "cline",
    preferences: Preferences::ReadOnly,
    name: "Cline",
    binary: "cline",
    wire: AgentWire::Chat,
    detect: |env| cline_data(env).exists() || env.has_binary("cline"),
    config_path: cline_path,
    write: write_cline,
    hint: "Cline 在会话开始时读配置，新开的 cline 会话生效",
};

// ---------------------------------------------------------------- Qoder / Qoder CN

fn qoder_path(env: &AgentEnv) -> PathBuf {
    env.dir_or(&["QODER_CONFIG_DIR"], || env.home_path(".qoder"))
        .join("settings.json")
}

fn qoder_cn_path(env: &AgentEnv) -> PathBuf {
    env.dir_or(&["QODERCN_CONFIG_DIR"], || env.home_path(".qoder-cn"))
        .join("settings.json")
}

/// `providers.codexplus`（openai 协议），`model.name` 写成 `codexplus/<模型>`。
fn write_qoder_at(path: &Path, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let models: Vec<Value> = wiring
        .models
        .iter()
        .map(|model| {
            let mut entry = json!({
                "model": model.id,
                "displayName": model.display_name,
                "capabilities": { "tools": true },
            });
            if let Some(window) = model.context_window {
                entry["contextWindow"] = json!(window);
                entry["maxOutputTokens"] = json!(
                    crate::gateway::agents::catalog_core::model_output_limit(model, window)
                );
            } else if let Some(max) = model.max_output_tokens {
                entry["maxOutputTokens"] = json!(max);
            }
            entry
        })
        .collect();
    let root = set.json(path)?;
    object_entry(root, "providers").insert(
        PROVIDER_ID.to_string(),
        json!({
            "displayName": PROVIDER_NAME,
            "protocol": "openai",
            "baseUrl": wiring.v1(),
            "apiKey": wiring.token,
            "model": wiring.default_model,
            "models": models,
        }),
    );
    object_entry(root, "model").insert("name".to_string(), json!(prefixed(&wiring.default_model)));
    Ok(())
}

pub const QODER: AgentSpec = AgentSpec {
    id: "qoder",
    preferences: Preferences::ReadOnly,
    name: "Qoder CLI",
    binary: "qodercli",
    wire: AgentWire::Chat,
    // ~/.qoder 也是 Qoder IDE 插件的目录，只看命令和 settings.json
    detect: |env| qoder_path(env).is_file() || env.has_binary("qodercli"),
    config_path: qoder_path,
    write: |env, wiring, set| write_qoder_at(&qoder_path(env), wiring, set),
    hint: "在 qodercli 里用 /model 选 Codex++ 下的模型（套餐需支持自带 Key）；接入后重开 qodercli",
};

pub const QODER_CN: AgentSpec = AgentSpec {
    id: "qoder-cn",
    preferences: Preferences::ReadOnly,
    name: "Qoder CN CLI",
    binary: "qoderclicn",
    wire: AgentWire::Chat,
    detect: |env| qoder_cn_path(env).is_file() || env.has_binary("qoderclicn"),
    config_path: qoder_cn_path,
    write: |env, wiring, set| write_qoder_at(&qoder_cn_path(env), wiring, set),
    hint: "在 qoderclicn 里用 /model 选 Codex++ 下的模型（套餐需支持自带 Key）；接入后重开 qoderclicn",
};

// ---------------------------------------------------------------- Grok App

/// 数据目录：`$GROK_APP_HOME`，否则各系统的应用数据目录（旧的 `~/.grok-app` 存在时也认）。
fn grok_app_dir(env: &AgentEnv) -> PathBuf {
    if let Some(dir) = env.dir_var("GROK_APP_HOME") {
        return dir;
    }
    let candidates = match env.os {
        Os::Mac => vec![
            env.app_config().join("com.grokapp.grok-app"),
            env.home_path(".grok-app"),
        ],
        Os::Windows => vec![
            env.app_config()
                .join("grokapp")
                .join("grok-app")
                .join("data"),
            env.app_config().join("grokapp").join("grok-app"),
            env.app_config().join("grok-app"),
        ],
        Os::Linux => vec![env.xdg_data().join("grok-app"), env.home_path(".grok-app")],
    };
    candidates
        .iter()
        .find(|dir| dir.is_dir())
        .unwrap_or(&candidates[0])
        .clone()
}

fn grok_app_path(env: &AgentEnv) -> PathBuf {
    grok_app_dir(env).join("agent-home").join("config.toml")
}

/// 「自定义供应商渠道」`[model.codexplus]`，按 Grok App 自己写的键。不改 `[models] default`：
/// 那是它的路由，改成渠道会让 App 丢掉自己的登录；由用户在 App 里点「使用」切过去。
fn write_grok_app(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let app_models: Vec<Value> = wiring
        .models
        .iter()
        .map(|model| {
            let mut entry = json!({ "id": model.id, "name": model.display_name });
            if let Some(window) = model.context_window {
                entry["contextWindow"] = json!(window);
            }
            entry
        })
        .collect();
    let doc = set.toml(&grok_app_path(env))?;
    let channel = toml_table(doc, &["model", PROVIDER_ID])?;
    let fields = [
        ("model", json!(wiring.default_model)),
        ("base_url", json!(wiring.v1())),
        ("name", json!(PROVIDER_NAME)),
        ("api_key", json!(wiring.token)),
        ("api_backend", json!("chat_completions")),
        ("app_provider_mode", json!("generic")),
        ("app_models", json!(serde_json::to_string(&app_models)?)),
        ("app_efforts", json!("[]")),
        ("supports_reasoning_effort", json!(false)),
    ];
    for (key, value) in fields {
        toml_set(channel, key, &value);
    }
    match wiring.window(&wiring.default_model) {
        Some(window) => toml_set(channel, "context_window", &json!(window)),
        None => {
            channel.remove("context_window");
        }
    }
    Ok(())
}

pub const GROK_APP: AgentSpec = AgentSpec {
    id: "grok-app",
    preferences: Preferences::ReadOnly,
    name: "Grok App",
    binary: "",
    wire: AgentWire::Chat,
    detect: |env| grok_app_dir(env).exists(),
    config_path: grok_app_path,
    write: write_grok_app,
    hint: "在 Grok App 的设置 › 供应商里对 Codex++ 点「使用」，再在对话里选模型",
};

// ---------------------------------------------------------------- ZCode

/// ZCode 的数据目录：用户在设置里挪过（`setting.json` 的 `dataBaseDir`）就在那里，否则用户目录。
fn zcode_dir(env: &AgentEnv) -> PathBuf {
    let setting = env.home_path(".zcode").join("v2").join("setting.json");
    if let Ok(text) = std::fs::read_to_string(setting)
        && let Ok(value) = parse_jsonc(&text)
        && let Some(base) = value.get("dataBaseDir").and_then(Value::as_str)
        && Path::new(base.trim()).is_absolute()
    {
        return PathBuf::from(base.trim()).join(".zcode");
    }
    env.home_path(".zcode")
}

fn zcode_path(env: &AgentEnv) -> PathBuf {
    zcode_dir(env).join("v2").join("provider_config.json")
}

/// 3.14 起供应商在 `provider_config.json`（规则）；旧版的 `config.json` 存在时也写一份。
/// 模型在 ZCode 自己的选择器里按任务选，这里只负责让 Codex++ 的模型出现在选择器里。
fn write_zcode(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let dir = zcode_dir(env).join("v2");
    let ids: Vec<&str> = wiring.model_ids().collect();
    let is_ours =
        |rule: &Value| rule.get("providerId").and_then(Value::as_str) == Some(PROVIDER_ID);

    let root = set.json(&dir.join("provider_config.json"))?;
    root.entry("schemaVersion").or_insert(json!(1));
    let config = object_entry(root, "config");
    if let Some(order) = config
        .get_mut("providerOrder")
        .and_then(Value::as_array_mut)
        && !order.iter().any(|id| id == PROVIDER_ID)
    {
        order.push(json!(PROVIDER_ID));
    }
    let rules = array_entry(object_entry(config, "providerConfigRules"), "providerRules");
    rules.retain(|rule| !is_ours(rule));
    rules.push(json!({
        "providerId": PROVIDER_ID,
        "providerName": PROVIDER_NAME,
        "enabled": true,
        "config": {
            "group": "standard-personal",
            "access": { "type": "api-key", "apiKey": wiring.token },
            "api": { "type": "anthropic-messages", "baseUrl": wiring.root },
            "personalModelIds": ids,
            "modelOrder": ids,
        },
    }));
    let model_rules = object_entry(config, "modelConfigRules");
    array_entry(model_rules, "manualProviderModelRules");
    let list = array_entry(model_rules, "providerModelRules");
    list.retain(|rule| !is_ours(rule));
    for model in &wiring.models {
        let window = window_or_default(model.context_window);
        list.push(json!({
            "providerId": PROVIDER_ID,
            "modelId": model.id,
            "config": {
                "properties": { "contextWindow": window, "inputFormat": { "supportsImage": false } },
                "optionSpecs": {
                    "maxOutputTokens": {
                        "max": crate::gateway::agents::catalog_core::model_output_limit(
                            model, window
                        )
                    }
                },
            },
        }));
    }

    let legacy = dir.join("config.json");
    if legacy.is_file() {
        let mut models = Map::new();
        for model in &wiring.models {
            let window = window_or_default(model.context_window);
            models.insert(
                model.id.clone(),
                json!({
                    "name": model.display_name,
                    "limit": {
                        "context": window,
                        "output": crate::gateway::agents::catalog_core::model_output_limit(
                            model, window
                        )
                    },
                    "modalities": { "input": ["text"], "output": ["text"] },
                }),
            );
        }
        object_entry(set.json(&legacy)?, "provider").insert(
            PROVIDER_ID.to_string(),
            json!({
                "name": PROVIDER_NAME,
                "kind": "anthropic",
                "enabled": true,
                "source": "custom",
                "options": { "apiKey": wiring.token, "baseURL": wiring.root },
                "models": models,
            }),
        );
    }
    Ok(())
}

pub const ZCODE: AgentSpec = AgentSpec {
    id: "zcode",
    preferences: Preferences::ReadOnly,
    name: "ZCode",
    binary: "",
    wire: AgentWire::Anthropic,
    detect: |env| zcode_dir(env).exists(),
    config_path: zcode_path,
    write: write_zcode,
    hint: "在 ZCode 的模型选择器里选 Codex++ 下的模型；接入后重启 ZCode",
};

// ---------------------------------------------------------------- WorkBuddy / WorkBuddy AI / CodeBuddy

/// WorkBuddy 与 CodeBuddy 共用的 `models.json` 条目（OpenAI Chat Completions）。
fn buddy_entry(
    wiring: &Wiring,
    id: &str,
    name: &str,
    window: Option<u64>,
    max_output_tokens: Option<u64>,
) -> Value {
    let window = window.unwrap_or(200_000);
    json!({
        "id": id,
        "name": name,
        "vendor": PROVIDER_ID,
        "apiKey": wiring.token,
        "url": format!("{}/chat/completions", wiring.v1()),
        "maxInputTokens": window,
        "maxOutputTokens": max_output_tokens.unwrap_or_else(|| output_limit(window)),
        "supportsToolCall": true,
        "supportsImages": false,
        "supportsReasoning": false,
    })
}

fn buddy_model_is_ours(entry: &Value) -> bool {
    entry.get("vendor").and_then(Value::as_str) == Some(PROVIDER_ID)
}

fn merge_buddy_model_entry(entry: &mut Value, generated: &Value, replace_vendor: bool) {
    let (Some(current), Some(generated)) = (entry.as_object_mut(), generated.as_object()) else {
        return;
    };
    for key in ["apiKey", "url"] {
        if let Some(value) = generated.get(key) {
            current.insert(key.to_string(), value.clone());
        }
    }
    if replace_vendor && let Some(value) = generated.get("vendor") {
        current.insert("vendor".to_string(), value.clone());
    }
    for (key, value) in generated {
        if key == "vendor" && !replace_vendor {
            continue;
        }
        current.entry(key.clone()).or_insert_with(|| value.clone());
    }
}

/// 合并网关托管模型时只更新连接信息与缺失字段。
/// 用户改过的名称、顺序和模型级参数属于客户端配置，刷新供应商时应继续保留。
fn merge_buddy_models(existing: Vec<Value>, ours: Vec<Value>) -> Vec<Value> {
    let mut managed = std::collections::HashMap::new();
    let mut managed_order = Vec::new();
    for entry in ours {
        let Some(id) = entry.get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        if managed.insert(id.clone(), entry).is_none() {
            managed_order.push(id);
        }
    }
    // 同 ID 的客户端模型优先于网关模型。先收集这些 ID，才能处理「接入后用户
    // 又添加了同 ID 模型」的情况，不让前面已经写入的网关条目与用户条目并存。
    let user_ids = existing
        .iter()
        .filter(|entry| !buddy_model_is_ours(entry))
        .filter_map(|entry| entry.get("id").and_then(Value::as_str).map(str::to_string))
        .collect::<std::collections::HashSet<_>>();
    let already_managed_ids = existing
        .iter()
        .filter(|entry| buddy_model_is_ours(entry))
        .filter_map(|entry| entry.get("id").and_then(Value::as_str).map(str::to_string))
        .collect::<std::collections::HashSet<_>>();
    let mut seen = std::collections::HashSet::new();
    let mut merged = Vec::with_capacity(existing.len() + managed_order.len());
    for entry in existing {
        let Some(id) = entry.get("id").and_then(Value::as_str).map(str::to_string) else {
            merged.push(entry);
            continue;
        };
        if user_ids.contains(id.as_str()) {
            if buddy_model_is_ours(&entry) || !seen.insert(id.clone()) {
                continue;
            }
            let user_added_after_gateway = already_managed_ids.contains(&id);
            if let Some(generated) = managed.remove(&id)
                && !user_added_after_gateway
            {
                let mut entry = entry;
                merge_buddy_model_entry(&mut entry, &generated, false);
                merged.push(entry);
            } else {
                merged.push(entry);
            }
            continue;
        }
        if !seen.insert(id.clone()) {
            // 客户端配置不应出现重复 ID。保留首次出现的完整条目，避免刷新
            // 供应商时继续扩大重复项。
            continue;
        }
        let Some(generated) = managed.remove(&id) else {
            if !buddy_model_is_ours(&entry) {
                merged.push(entry);
            }
            continue;
        };
        // 客户端已有同 ID 的其它供应商模型时，保留客户端条目并让它占用这个 ID。
        // 不能把 vendor 改成 codexplus，否则断开时会把用户模型误判为网关模型并删除。
        if !buddy_model_is_ours(&entry) {
            merged.push(entry);
            continue;
        }
        let mut entry = entry;
        merge_buddy_model_entry(&mut entry, &generated, true);
        // 模型组的 ID 稳定，名称来自网关当前的组名。组改名后需要同步刷新，
        // 否则客户端会继续显示上一次接入时的名称。
        if id
            .get(..crate::gateway::store::GROUP_MODEL_PREFIX.len())
            .is_some_and(|prefix| {
                prefix.eq_ignore_ascii_case(crate::gateway::store::GROUP_MODEL_PREFIX)
            })
            && let (Some(current), Some(generated)) = (entry.as_object_mut(), generated.as_object())
            && let Some(value) = generated.get("name")
        {
            current.insert("name".to_string(), value.clone());
        }
        merged.push(entry);
    }
    for id in managed_order {
        if let Some(entry) = managed.remove(&id) {
            merged.push(entry);
        }
    }
    merged
}

/// 裸数组的旧 Raw 存档与对象的 JSON 存档都只还原我们拥有的模型。
pub(super) fn restore_buddy_models(
    saved: &crate::gateway::restore::FileStash,
    current: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let Some(current) = current else {
        return Ok(None);
    };
    let original = parse_jsonc(saved.before.as_deref().unwrap_or_default())?;
    let mut root = parse_jsonc(current)?;
    let original_models = original
        .as_array()
        .or_else(|| original.get("models").and_then(Value::as_array));
    let models = match &root {
        Value::Array(models) => Some(models),
        Value::Object(object) => object.get("models").and_then(Value::as_array),
        _ => bail!("模型配置不是 JSON 数组或对象，为免覆盖没有改动它"),
    };
    let Some(models) = models else {
        return Ok(Some(current.to_string()));
    };
    let written_models = saved
        .changed
        .iter()
        .find(|key| key.path == ["models"])
        .and_then(|key| key.written.as_ref())
        .and_then(Value::as_array);
    let managed_ids: Vec<&Value> = models
        .iter()
        .chain(written_models.into_iter().flatten())
        .filter(|model| buddy_model_is_ours(model))
        .filter_map(|model| model.get("id"))
        .collect();
    let other_ids: Vec<&Value> = models
        .iter()
        .filter(|model| !buddy_model_is_ours(model))
        .filter_map(|model| model.get("id"))
        .collect();
    let mut restored_models: Vec<Value> = models
        .iter()
        .filter(|model| !buddy_model_is_ours(model))
        .cloned()
        .collect();
    for (index, model) in original_models.into_iter().flatten().enumerate() {
        if buddy_model_is_ours(model) {
            restored_models.insert(index.min(restored_models.len()), model.clone());
        }
    }
    let available = root.get("availableModels").and_then(Value::as_array);
    let written_available = saved
        .changed
        .iter()
        .find(|key| key.path == ["availableModels"])
        .and_then(|key| key.written.as_ref())
        .and_then(Value::as_array);
    let original_available = original.get("availableModels").and_then(Value::as_array);
    let restored_available = available.zip(written_available).map(|(available, written)| {
        available
            .iter()
            .filter(|id| {
                // 只移除网关追加且没有其它供应商使用的 ID；不还原整份白名单。
                !written.contains(id)
                    || original_available.is_some_and(|original| original.contains(id))
                    || !managed_ids.contains(id)
                    || other_ids.contains(id)
            })
            .cloned()
            .collect::<Vec<_>>()
    });
    match &mut root {
        Value::Array(models) => *models = restored_models,
        Value::Object(object) => {
            if restored_models.is_empty() && original.get("models").is_none() {
                object.remove("models");
            } else {
                let restored = if restored_models.is_empty() {
                    original
                        .get("models")
                        .filter(|models| !models.is_array())
                        .cloned()
                        .unwrap_or_else(|| json!([]))
                } else {
                    Value::Array(restored_models)
                };
                object.insert("models".to_string(), restored);
            }
            if let Some(available) = restored_available {
                object.insert("availableModels".to_string(), Value::Array(available));
            }
        }
        _ => unreachable!(),
    }
    if root == original {
        return Ok(saved.before.clone());
    }
    let mut text = serde_json::to_string_pretty(&root)?;
    text.push('\n');
    Ok(Some(text))
}

/// 把 Codex++ 的模型放进 `models.json`：它可以是裸数组，也可以是 `{"models":[…],"availableModels":[…]}`。
/// 裸数组用 Raw 存档，对象用 JSON 存档；断开时都按模型归属恢复。
fn write_buddy_models(path: &Path, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let ours: Vec<Value> = wiring
        .models
        .iter()
        .map(|model| {
            buddy_entry(
                wiring,
                &model.id,
                &model.display_name,
                model.context_window,
                model.max_output_tokens,
            )
        })
        .collect();
    let current = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("无法读取 {}", path.display())),
    };
    if let Some(text) = &current
        && let Ok(Value::Array(mut list)) = parse_jsonc(text)
    {
        list = merge_buddy_models(list, ours);
        let mut text = serde_json::to_string_pretty(&Value::Array(list))?;
        text.push('\n');
        *set.raw(path)? = Some(text);
        return Ok(());
    }
    let root = set.json(path)?;
    let models = array_entry(root, "models");
    let existing = std::mem::take(models);
    *models = merge_buddy_models(existing, ours);
    // 有「显示哪些模型」的白名单时，把 Codex++ 的加进去
    if let Some(available) = root
        .get_mut("availableModels")
        .and_then(Value::as_array_mut)
        && !available.is_empty()
    {
        for id in wiring.model_ids() {
            if !available.iter().any(|value| value == id) {
                available.push(json!(id));
            }
        }
    }
    Ok(())
}

fn workbuddy_path(env: &AgentEnv) -> PathBuf {
    env.dir_or(&["WORKBUDDY_CONFIG_DIR"], || env.home_path(".workbuddy"))
        .join("models.json")
}

fn workbuddy_ai_path(env: &AgentEnv) -> PathBuf {
    env.home_path(".workbuddy-ai").join("models.json")
}

pub const WORKBUDDY: AgentSpec = AgentSpec {
    id: "workbuddy",
    preferences: Preferences::ReadOnly,
    name: "WorkBuddy",
    binary: "",
    wire: AgentWire::Chat,
    detect: |env| workbuddy_path(env).parent().is_some_and(Path::exists),
    config_path: workbuddy_path,
    write: |env, wiring, set| write_buddy_models(&workbuddy_path(env), wiring, set),
    hint: "重启 WorkBuddy 后选择 Codex++ 模型。接入只让 WorkBuddy 调用本地服务，其他 Agent 不会获得它的内置额度。",
};

pub const WORKBUDDY_AI: AgentSpec = AgentSpec {
    id: "workbuddy-ai",
    preferences: Preferences::ReadOnly,
    name: "WorkBuddy AI",
    binary: "",
    wire: AgentWire::Chat,
    detect: |env| env.home_path(".workbuddy-ai").exists(),
    config_path: workbuddy_ai_path,
    write: |env, wiring, set| write_buddy_models(&workbuddy_ai_path(env), wiring, set),
    hint: "重启 WorkBuddy AI 后选择 Codex++ 模型。接入只让 WorkBuddy AI 调用本地服务，其他 Agent 不会获得它的内置额度。",
};

fn codebuddy_dir(env: &AgentEnv) -> PathBuf {
    env.dir_or(&["CODEBUDDY_CONFIG_DIR"], || env.home_path(".codebuddy"))
}

fn codebuddy_path(env: &AgentEnv) -> PathBuf {
    codebuddy_dir(env).join("models.json")
}

/// 命令行与 IDE 都读 `models.json`；命令行新会话的模型是 `settings.json` 的 `model`。
fn write_codebuddy(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let dir = codebuddy_dir(env);
    write_buddy_models(&dir.join("models.json"), wiring, set)?;
    set.json(&dir.join("settings.json"))?
        .insert("model".to_string(), json!(wiring.default_model));
    Ok(())
}

pub const CODEBUDDY: AgentSpec = AgentSpec {
    id: "codebuddy",
    preferences: Preferences::ReadOnly,
    name: "CodeBuddy",
    binary: "codebuddy",
    wire: AgentWire::Chat,
    detect: |env| codebuddy_dir(env).exists() || env.has_binary("codebuddy"),
    config_path: codebuddy_path,
    write: write_codebuddy,
    hint: "在 CodeBuddy 里用 /model 选 Codex++ 的模型；新会话生效",
};

// ---------------------------------------------------------------- AtomCode

fn atomcode_dir(env: &AgentEnv) -> PathBuf {
    env.var("ATOMCODE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| env.home_path(".atomcode"))
}

fn atomcode_path(env: &AgentEnv) -> PathBuf {
    atomcode_dir(env).join("config.toml")
}

/// 一个账号 `[provider_accounts.codexplus]`，每个模型一张 `[models."codexplus/<模型>"]`，
/// 顶层 `default_provider` / `default_model` 指向主模型那张表。
fn write_atomcode(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let doc = set.toml(&atomcode_path(env))?;
    let account = toml_table(doc, &["provider_accounts", PROVIDER_ID])?;
    toml_set(account, "provider", &json!("openai-compatible"));
    toml_set(account, "base_url", &json!(wiring.v1()));
    toml_set(account, "api_key", &json!(wiring.token));

    let prefix = format!("{PROVIDER_ID}/");
    let models = toml_table(doc, &["models"])?;
    models.retain(|key, _| !key.starts_with(&prefix));
    for model in &wiring.models {
        let window = window_or_default(model.context_window);
        let mut table = Table::new();
        toml_set(&mut table, "account", &json!(PROVIDER_ID));
        toml_set(&mut table, "model", &json!(model.id));
        toml_set(&mut table, "context_window", &json!(window));
        toml_set(
            &mut table,
            "max_tokens",
            &json!(crate::gateway::agents::catalog_core::model_output_limit(
                model, window
            )),
        );
        toml_set(&mut table, "supports_vision", &json!(false));
        models.insert(&prefixed(&model.id), Item::Table(table));
    }
    let default = prefixed(&wiring.default_model);
    doc.insert("default_provider", Item::Value(default.as_str().into()));
    doc.insert("default_model", Item::Value(default.as_str().into()));
    Ok(())
}

pub const ATOMCODE: AgentSpec = AgentSpec {
    id: "atomcode",
    preferences: Preferences::ReadOnly,
    name: "AtomCode",
    binary: "atomcode",
    wire: AgentWire::Chat,
    detect: |env| atomcode_dir(env).exists() || env.has_binary("atomcode"),
    config_path: atomcode_path,
    write: write_atomcode,
    hint: "在 AtomCode 里用 /model 选 codexplus/ 开头的模型；接入后重启 atomcode",
};

// ---------------------------------------------------------------- Snow CLI

fn snow_dir(env: &AgentEnv) -> PathBuf {
    env.var("SNOW_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| env.home_path(".snow"))
}

fn snow_path(env: &AgentEnv) -> PathBuf {
    snow_dir(env)
        .join("profiles")
        .join(format!("{PROVIDER_ID}.json"))
}

/// 读一个 JSON 文件的根对象；不存在或不是对象时为空。
fn read_json_object(path: &Path) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_jsonc(&text).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

/// 每套 API 配置是 `profiles/<名字>.json`，`active-profile.json` 指定用哪套，`config.json` 是它的副本。
/// 以用户正在用的那套为底（去掉订阅登录）新建 `profiles/codexplus.json`，设为当前并复制到 `config.json`，
/// 与 Snow 自己切换配置档的做法一致。
fn write_snow(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let dir = snow_dir(env);
    let profiles = dir.join("profiles");
    let active_file = dir.join("active-profile.json");
    let active = read_json_object(&active_file)
        .get("activeProfile")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            std::fs::read_to_string(dir.join("active-profile.txt"))
                .ok()
                .map(|text| text.trim().to_string())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "default".to_string());
    let base = profiles.join(format!("{active}.json"));
    let mut profile = if base.is_file() {
        read_json_object(&base)
    } else {
        read_json_object(&dir.join("config.json"))
    };
    let snowcfg = object_entry(&mut profile, "snowcfg");
    snowcfg.remove("oauth");
    let context = window_or_default(wiring.window(&wiring.default_model));
    let default_output = wiring
        .models
        .iter()
        .find(|entry| entry.id == wiring.default_model)
        .and_then(|entry| entry.max_output_tokens)
        .unwrap_or_else(|| output_limit(context));
    let fields = [
        ("baseUrl", json!(wiring.v1())),
        ("baseUrlMode", json!("base")),
        ("apiKey", json!(wiring.token)),
        ("requestMethod", json!("chat")),
        ("advancedModel", json!(wiring.default_model)),
        ("basicModel", json!(wiring.small_model)),
        ("maxContextTokens", json!(context)),
        ("maxTokens", json!(default_output)),
        ("supportsVision", json!(false)),
    ];
    for (key, value) in fields {
        snowcfg.insert(key.to_string(), value);
    }

    for path in [snow_path(env), dir.join("config.json")] {
        let root = set.json(&path)?;
        root.clear();
        root.extend(profile.clone());
    }
    set.json(&active_file)?
        .insert("activeProfile".to_string(), json!(PROVIDER_ID));
    Ok(())
}

pub const SNOW: AgentSpec = AgentSpec {
    id: "snow",
    preferences: Preferences::ReadOnly,
    name: "Snow CLI",
    binary: "snow",
    wire: AgentWire::Chat,
    detect: |env| snow_dir(env).exists() || env.has_binary("snow"),
    config_path: snow_path,
    write: write_snow,
    hint: "已切到 Codex++ 配置档，接入后重开 snow；Snow App 可用「同步 Snow CLI API 配置」导入",
};

// ---------------------------------------------------------------- Ante

fn ante_dir(env: &AgentEnv) -> PathBuf {
    env.dir_or(&["ANTE_HOME"], || env.home_path(".ante"))
}

fn ante_path(env: &AgentEnv) -> PathBuf {
    ante_dir(env).join("catalog.json")
}

/// `catalog.json` 里一条 OpenAI 兼容供应商（token 放在固定请求头里），`settings.json` 的
/// `provider` / `model` 让 Ante 从它启动。
fn write_ante(env: &AgentEnv, wiring: &Wiring, set: &mut FileSet) -> anyhow::Result<()> {
    let dir = ante_dir(env);
    let models: Vec<Value> = wiring
        .models
        .iter()
        .map(|model| {
            let mut entry = json!({ "id": model.id, "display_name": model.display_name });
            if let Some(window) = model.context_window {
                entry["context_limit"] = json!(window);
                entry["max_tokens"] = json!(
                    crate::gateway::agents::catalog_core::model_output_limit(model, window)
                );
            } else if let Some(max) = model.max_output_tokens {
                entry["max_tokens"] = json!(max);
            }
            entry
        })
        .collect();
    object_entry(set.json(&dir.join("catalog.json"))?, "providers").insert(
        PROVIDER_ID.to_string(),
        json!({
            "display_name": PROVIDER_NAME,
            "base_url": wiring.v1(),
            "wire_style": "OpenAiCompatible",
            "http_headers": { "Authorization": format!("Bearer {}", wiring.token) },
            "preferred_models": models,
        }),
    );
    let settings = set.json(&dir.join("settings.json"))?;
    settings.insert("provider".to_string(), json!(PROVIDER_ID));
    settings.insert("model".to_string(), json!(wiring.default_model));
    Ok(())
}

pub const ANTE: AgentSpec = AgentSpec {
    id: "ante",
    preferences: Preferences::ReadOnly,
    name: "Ante",
    binary: "ante",
    wire: AgentWire::Chat,
    detect: |env| ante_dir(env).exists() || env.has_binary("ante"),
    config_path: ante_path,
    write: write_ante,
    hint: "在 Ante 的模型选择器里选 Codex++ 下的模型；接入后重启 ante",
};

// ---------------------------------------------------------------- 工具：JSON

/// 取对象里的数组，没有（或不是数组）时建一个空的。
fn array_entry<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Vec<Value> {
    let slot = map
        .entry(key.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !slot.is_array() {
        *slot = Value::Array(Vec::new());
    }
    slot.as_array_mut().expect("刚换成数组")
}

/// JSON 字符串字面量（也是合法的 YAML 双引号字符串）。
fn json_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_default()
}

/// 当前 UTC 时间，`2026-01-02T03:04:05.000Z`。
fn iso_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let (year, month, day) = civil_date((secs / 86_400) as i64);
    let rest = secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// 1970-01-01 起的天数 → 公历年月日。
fn civil_date(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

// ---------------------------------------------------------------- 工具：TOML

/// 按路径取（没有就建）一张表；中间建出来的表是隐式的，不单独写表头。
fn toml_table<'a>(doc: &'a mut DocumentMut, path: &[&str]) -> anyhow::Result<&'a mut Table> {
    let mut table = doc.as_table_mut();
    for key in path {
        let item = table.entry(key).or_insert_with(|| {
            let mut created = Table::new();
            created.set_implicit(true);
            Item::Table(created)
        });
        if let Some(inline) = item.as_inline_table() {
            *item = Item::Table(inline.clone().into_table());
        }
        table = item
            .as_table_mut()
            .with_context(|| format!("TOML 里 {key} 不是表，为免改坏没有改动它"))?;
    }
    Ok(table)
}

fn toml_int(number: u64) -> toml_edit::Value {
    i64::try_from(number).unwrap_or(i64::MAX).into()
}

/// JSON 值 → TOML 值（对象写成行内表）。
fn toml_value(value: &Value) -> toml_edit::Value {
    match value {
        Value::Null => "".into(),
        Value::Bool(flag) => (*flag).into(),
        Value::Number(number) => match number.as_i64() {
            Some(int) => int.into(),
            None => number.as_f64().unwrap_or_default().into(),
        },
        Value::String(text) => text.as_str().into(),
        Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(toml_value(item));
            }
            toml_edit::Value::Array(array)
        }
        Value::Object(map) => {
            let mut table = InlineTable::new();
            for (key, item) in map {
                table.insert(key, toml_value(item));
            }
            toml_edit::Value::InlineTable(table)
        }
    }
}

fn toml_set(table: &mut Table, key: &str, value: &Value) {
    table.insert(key, Item::Value(toml_value(value)));
}

// ---------------------------------------------------------------- 工具：YAML

fn leading_spaces(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// 不是空行也不是注释。
fn is_content(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty() && !trimmed.starts_with('#')
}

/// `key: value` 行的键名（去掉引号）。
fn line_key(text: &str) -> Option<String> {
    let (key, _) = text.split_once(':')?;
    let key = key.trim();
    let unquoted = key
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            key.strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(key);
    Some(unquoted.to_string())
}

/// `key: value` 行冒号后面的值（去掉行尾注释）。
fn line_value(text: &str) -> String {
    let Some((_, rest)) = text.split_once(':') else {
        return String::new();
    };
    let rest = rest.trim();
    if rest.starts_with('#') {
        return String::new();
    }
    match rest.find(" #") {
        Some(index) if !rest.starts_with('"') && !rest.starts_with('\'') => {
            rest[..index].trim().to_string()
        }
        _ => rest.to_string(),
    }
}

/// 每个非空行前面加 `width` 个空格。
fn indent_lines(text: &str, width: usize) -> String {
    let pad = " ".repeat(width);
    text.split_inclusive('\n')
        .map(|line| {
            if line.trim().is_empty() {
                line.to_string()
            } else {
                format!("{pad}{line}")
            }
        })
        .collect()
}

/// 每行去掉最多 `width` 个前导空格。
fn dedent_lines(text: &str, width: usize) -> String {
    text.split_inclusive('\n')
        .map(|line| &line[leading_spaces(line).min(width)..])
        .collect()
}

/// 去掉块尾的空行与注释（至少留第一行），与 [`YamlDoc::set_block`] 保留原块尾部的做法对应。
fn strip_trailing_comments(block: &str) -> String {
    let lines: Vec<&str> = block.split_inclusive('\n').collect();
    let mut end = lines.len();
    while end > 1 && !is_content(lines[end - 1]) {
        end -= 1;
    }
    lines[..end].concat()
}

/// 改 YAML 顶层映射 `top` 下的一个二级键：块里其它行（含注释）原样保留，`value` 为 `None` 时删掉这个键。
/// 顶层键不存在时新建；它原来不是块状映射（标量、行内 `{}`、列表）时整块换掉。
fn yaml_set_child(doc: &mut YamlDoc, top: &str, child: &str, value: Option<&Value>) {
    let whole = |doc: &mut YamlDoc| {
        if let Some(value) = value {
            let mut map = Map::new();
            map.insert(child.to_string(), value.clone());
            doc.set(top, &Value::Object(map));
        }
    };
    let Some(block) = doc.block(top).map(str::to_string) else {
        whole(doc);
        return;
    };
    let lines: Vec<&str> = block.split_inclusive('\n').collect();
    let first_child = lines[1..].iter().find(|line| is_content(line));
    let mapping = line_value(lines[0]).is_empty()
        && first_child
            .is_none_or(|line| leading_spaces(line) > 0 && !line.trim_start().starts_with('-'));
    if !mapping {
        whole(doc);
        return;
    }
    let width = first_child.map(|line| leading_spaces(line)).unwrap_or(2);
    let rendered = value.map(|value| indent_lines(&yaml_block(child, value), width));

    let start = (1..lines.len()).find(|&index| {
        let line = lines[index];
        is_content(line)
            && leading_spaces(line) == width
            && line_key(line.trim_start()).as_deref() == Some(child)
    });
    let mut out: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
    match start {
        Some(start) => {
            // 这个键的范围：后面缩进更深的行，以及与它同缩进的列表项；之后的空行与注释留给下一个键
            let mut last = start;
            for (index, line) in lines.iter().enumerate().skip(start + 1) {
                if !is_content(line) {
                    continue;
                }
                let indent = leading_spaces(line);
                if indent > width || (indent == width && line.trim_start().starts_with('-')) {
                    last = index;
                } else {
                    break;
                }
            }
            out.splice(start..=last, rendered);
        }
        None => {
            if let Some(rendered) = rendered {
                out.insert(1, rendered);
            }
        }
    }
    doc.set_block(top, strip_trailing_comments(&out.concat()));
}

/// YAML 顶层映射 `top`（块状映射）下全部二级键名；找不到或不是块状映射时为空。
fn yaml_child_keys(doc: &YamlDoc, top: &str) -> Vec<String> {
    let Some(block) = doc.block(top) else {
        return Vec::new();
    };
    let lines: Vec<&str> = block.split_inclusive('\n').collect();
    if !line_value(lines[0]).is_empty() {
        return Vec::new();
    }
    let Some(first_child) = lines[1..].iter().find(|line| is_content(line)) else {
        return Vec::new();
    };
    let width = leading_spaces(first_child);
    if width == 0 || first_child.trim_start().starts_with('-') {
        return Vec::new();
    }
    lines[1..]
        .iter()
        .filter(|line| {
            is_content(line)
                && leading_spaces(line) == width
                && !line.trim_start().starts_with('-')
        })
        .filter_map(|line| line_key(line.trim_start()))
        .collect()
}

/// YAML 顶层映射 `top` 下二级键 `child`（块状映射）的各个子键：(键名, 去掉缩进后的整段文本)。
/// 子键后面的列表项、更深的行、空行与注释都算在它那一段里。找不到或不是块状映射时为空。
fn yaml_grandchild_entries(text: &str, top: &str, child: &str) -> Vec<(String, String)> {
    let doc = YamlDoc::parse(text);
    let Some(block) = doc.block(top) else {
        return Vec::new();
    };
    let lines: Vec<&str> = block.split_inclusive('\n').collect();
    let Some(start) = (1..lines.len()).find(|&index| {
        let line = lines[index];
        is_content(line)
            && leading_spaces(line) > 0
            && line_key(line.trim_start()).as_deref() == Some(child)
    }) else {
        return Vec::new();
    };
    if !line_value(lines[start].trim_start()).is_empty() {
        return Vec::new();
    }
    let width = leading_spaces(lines[start]);
    let body: Vec<&str> = lines[start + 1..]
        .iter()
        .copied()
        .take_while(|line| !is_content(line) || leading_spaces(line) > width)
        .collect();
    let Some(sub) = body
        .iter()
        .find(|line| is_content(line))
        .map(|line| leading_spaces(line))
    else {
        return Vec::new();
    };
    let pad = " ".repeat(sub);
    let mut entries: Vec<(String, String)> = Vec::new();
    for line in body {
        if is_content(line)
            && leading_spaces(line) == sub
            && !line.trim_start().starts_with('-')
            && let Some(key) = line_key(line.trim_start())
        {
            entries.push((key, String::new()));
        }
        if let Some((_, text)) = entries.last_mut() {
            text.push_str(line.strip_prefix(pad.as_str()).unwrap_or(line.trim_start()));
        }
    }
    for (_, text) in &mut entries {
        if !text.ends_with('\n') {
            text.push('\n');
        }
    }
    entries
}

/// 在 YAML 顶层映射 `top` 下二级键 `child` 的末尾追加子键文本（`extra` 不带缩进）。
/// `child` 由 [`yaml_set_child`] 刚写过，是块状映射。
fn yaml_extend_child(doc: &mut YamlDoc, top: &str, child: &str, extra: &str) {
    let Some(block) = doc.block(top).map(str::to_string) else {
        return;
    };
    let lines: Vec<&str> = block.split_inclusive('\n').collect();
    let Some(start) = (1..lines.len()).find(|&index| {
        let line = lines[index];
        is_content(line)
            && leading_spaces(line) > 0
            && line_key(line.trim_start()).as_deref() == Some(child)
    }) else {
        return;
    };
    let width = leading_spaces(lines[start]);
    let mut last = start;
    for (index, line) in lines.iter().enumerate().skip(start + 1) {
        if !is_content(line) {
            continue;
        }
        let indent = leading_spaces(line);
        if indent > width || (indent == width && line.trim_start().starts_with('-')) {
            last = index;
        } else {
            break;
        }
    }
    let mut out: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
    if !out[last].ends_with('\n') {
        out[last].push('\n');
    }
    out.insert(last + 1, indent_lines(extra, width + 2));
    doc.set_block(top, strip_trailing_comments(&out.concat()));
}

/// 补丁列表（顶层数组）里 id 为 `id` 的最后一条的 `config` 子块，去掉 4 格缩进后的文本。
/// 没有这条、没有 `config` 或 `config` 写成行内形式时为 `None`。
fn patch_entry_config(text: &str, id: &str) -> Option<String> {
    let mut items: Vec<Vec<&str>> = Vec::new();
    for line in text.split_inclusive('\n') {
        if line.starts_with("- ") || line.trim_end() == "-" {
            items.push(vec![line]);
        } else if let Some(item) = items.last_mut() {
            item.push(line);
        }
    }
    // 条目第一层的内容：首行去掉 `- `，其余行去掉两格缩进
    let first_level = |index: usize, line: &'_ str| -> Option<String> {
        let rest = if index == 0 {
            line.strip_prefix("- ")?
        } else {
            line.strip_prefix("  ")
                .filter(|rest| !rest.starts_with(' '))?
        };
        Some(rest.to_string())
    };
    let item = items.iter().rev().find(|item| {
        item.iter().copied().enumerate().any(|(index, line)| {
            first_level(index, line).is_some_and(|rest| {
                line_key(&rest).as_deref() == Some("id")
                    && line_value(&rest).trim_matches(['"', '\'']) == id
            })
        })
    })?;
    let start = item.iter().copied().enumerate().position(|(index, line)| {
        first_level(index, line).is_some_and(|rest| line_key(&rest).as_deref() == Some("config"))
    })?;
    let header = first_level(start, item[start])?;
    if !line_value(&header).is_empty() {
        return None;
    }
    let mut body = String::new();
    for line in &item[start + 1..] {
        if is_content(line) && leading_spaces(line) <= 2 {
            break;
        }
        body.push_str(line);
    }
    Some(dedent_lines(&body, 4))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::agents::ModelEntry;
    use crate::gateway::agents::files::{AgentStash, restored_text};
    use std::collections::BTreeMap;

    fn wiring(agent: &str) -> Wiring {
        Wiring {
            agent: agent.to_string(),
            root: format!("http://127.0.0.1:57321/gw/{agent}"),
            token: "cpx-gw-test".to_string(),
            default_model: "ds/deepseek-chat".to_string(),
            small_model: "ds/deepseek-chat".to_string(),
            models: vec![
                ModelEntry {
                    id: "ds/deepseek-chat".to_string(),
                    display_name: "ds/deepseek-chat".to_string(),
                    context_window: Some(128_000),
                    reasoning_levels: Vec::new(),
                    input_modalities: Vec::new(),
                    supports_reasoning: false,
                    default_reasoning_level: None,
                    max_output_tokens: None,
                    provider: None,
                },
                ModelEntry {
                    id: "group/daily".to_string(),
                    display_name: "group/daily".to_string(),
                    context_window: None,
                    reasoning_levels: Vec::new(),
                    input_modalities: Vec::new(),
                    supports_reasoning: false,
                    default_reasoning_level: None,
                    max_output_tokens: None,
                    provider: None,
                },
            ],
        }
    }

    struct Home {
        _temp: tempfile::TempDir,
        env: AgentEnv,
    }

    impl Home {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            // 用例都按 Unix 布局放文件（~/.config、~/.hermes…）；固定成 Linux，
            // 免得在 Windows 上被解析到 %APPDATA% / %LOCALAPPDATA% 下。
            let env = AgentEnv::at(temp.path()).with_os(Os::Linux);
            Self { _temp: temp, env }
        }

        fn put(&self, relative: &str, text: &str) -> PathBuf {
            let path = self.env.home_path(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        }

        /// 跑一次写入，返回 (相对路径 → 写入后的全文)。
        fn connect(&self, spec: &AgentSpec) -> BTreeMap<String, String> {
            let mut set = FileSet::new();
            (spec.write)(&self.env, &wiring(spec.id), &mut set).unwrap();
            set.changes()
                .unwrap()
                .into_iter()
                .map(|change| {
                    let relative = change
                        .path
                        .strip_prefix(&self.env.home)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    (relative, change.after.unwrap_or_default())
                })
                .collect()
        }
    }

    #[test]
    fn yaml_child_keeps_comments_and_siblings() {
        let text = "# 头\nmodel:\n  # 默认模型\n  default: \"gpt\"\n\n  # 供应商说明\n  #   多行\n  provider: \"openai-codex\"\n\n  # api_key: x\n\n# 下一段\nother:\n  a: 1\n";
        let mut doc = YamlDoc::parse(text);
        yaml_set_child(&mut doc, "model", "provider", Some(&json!("codexplus")));
        yaml_set_child(&mut doc, "model", "default", Some(&json!("ds/x")));
        yaml_set_child(&mut doc, "model", "base_url", Some(&json!("http://h")));
        let out = doc.render();
        assert_eq!(
            out,
            "# 头\nmodel:\n  base_url: \"http://h\"\n  # 默认模型\n  default: \"ds/x\"\n\n  # 供应商说明\n  #   多行\n  provider: \"codexplus\"\n\n  # api_key: x\n\n# 下一段\nother:\n  a: 1\n"
        );
        // 嵌套值整段替换，删掉也只删这一段
        yaml_set_child(&mut doc, "other", "nested", Some(&json!({ "x": [1, 2] })));
        yaml_set_child(&mut doc, "other", "nested", Some(&json!({ "y": 3 })));
        assert!(
            doc.render()
                .ends_with("other:\n  nested:\n    y: 3\n  a: 1\n")
        );
        yaml_set_child(&mut doc, "other", "nested", None);
        assert!(doc.render().ends_with("other:\n  a: 1\n"));
        // 原来是标量：整块换成映射
        let mut doc = YamlDoc::parse("model: gpt-4\n");
        yaml_set_child(&mut doc, "model", "default", Some(&json!("m")));
        assert_eq!(doc.render(), "model:\n  default: \"m\"\n");
    }

    #[test]
    fn hermes_keeps_comments_and_restores_exactly() {
        let home = Home::new();
        let original = "_config_version: 51\nmodel:\n  # Default model\n  default: \"gpt-6.1-sol\"\n\n  # Inference provider selection:\n  #   \"auto\" - detect\n  provider: \"openai-codex\"\n\n  # api_key: sk-xxx\n\nproviders:\n  mine:\n    base_url: http://mine\n\nterminal:\n  # shell\n  backend: local\n";
        let path = home.put(".hermes/config.yaml", original);
        let files = home.connect(&HERMES);
        let after = &files[".hermes/config.yaml"];
        assert!(after.contains("  # Inference provider selection:\n  #   \"auto\" - detect\n  provider: \"codexplus\"\n"));
        assert!(after.contains("  # Default model\n  default: \"ds/deepseek-chat\"\n"));
        assert!(after.contains("  # api_key: sk-xxx\n"));
        assert!(after.contains("providers:\n  codexplus:\n"));
        assert!(after.contains("    base_url: \"http://127.0.0.1:57321/gw/hermes/v1\"\n"));
        assert!(after.contains("  mine:\n    base_url: http://mine\n"));
        assert!(after.ends_with("terminal:\n  # shell\n  backend: local\n"));

        // 断开：按框架的存档逐字节还原
        let mut set = FileSet::new();
        (HERMES.write)(&home.env, &wiring("hermes"), &mut set).unwrap();
        let mut stash = AgentStash::default();
        for change in set.changes().unwrap() {
            stash.record(&change).unwrap();
        }
        let file = &stash.files[&path];
        assert_eq!(
            restored_text(file, Some(after)).unwrap().as_deref(),
            Some(original)
        );
    }

    #[test]
    fn hermes_follows_active_profile() {
        let home = Home::new();
        home.put(".hermes/active_profile", "work\n");
        home.put(
            ".hermes/profiles/work/config.yaml",
            "model:\n  default: x\n",
        );
        let files = home.connect(&HERMES);
        assert!(files.contains_key(".hermes/profiles/work/config.yaml"));
    }

    #[test]
    fn goose_uses_the_layout_it_finds() {
        let home = Home::new();
        home.put(
            ".config/goose/config.yaml",
            "active_provider: anthropic\nproviders:\n  anthropic:\n    enabled: true\n    model: claude\nextensions:\n  dev: {}\n",
        );
        let files = home.connect(&GOOSE);
        let config = &files[".config/goose/config.yaml"];
        assert!(config.starts_with("active_provider: \"codexplus\"\n"));
        assert!(config.contains("  anthropic:\n    enabled: true\n    model: claude\n"));
        assert!(config.contains("  codexplus:\n    configured: true\n    enabled: true\n    model: \"ds/deepseek-chat\"\n"));
        assert!(config.ends_with("extensions:\n  dev: {}\n"));
        let provider: Value =
            serde_json::from_str(&files[".config/goose/custom_providers/codexplus.json"]).unwrap();
        assert_eq!(provider["base_url"], "http://127.0.0.1:57321/gw/goose/v1");
        assert_eq!(provider["headers"]["Authorization"], "Bearer cpx-gw-test");
        assert_eq!(provider["models"][0]["context_limit"], 128_000);

        let old = Home::new();
        old.put(
            ".config/goose/config.yaml",
            "GOOSE_PROVIDER: openai\nGOOSE_MODEL: gpt-4o\n",
        );
        let files = old.connect(&GOOSE);
        assert_eq!(
            files[".config/goose/config.yaml"],
            "GOOSE_PROVIDER: \"codexplus\"\nGOOSE_MODEL: \"ds/deepseek-chat\"\n"
        );
    }

    #[test]
    fn dsh_rejects_flow_refs_without_changing_credentials() {
        for refs in [
            "refs:\n  {\n    other: keep\n  }\n",
            "refs: # existing\n  # comment\n\n  {other: keep}\n",
            "refs: {\n  other: keep\n}\n",
            "refs: {other: keep}\n",
            "refs:\r\n  # comment\r\n  {other: keep}\r\n",
            "refs: &existing {other: keep}\n",
            "refs:\n  !!map {other: keep}\n",
            "existing: &existing {other: keep}\nrefs: *existing\n",
        ] {
            let home = Home::new();
            let original = format!("version: 1\n{refs}");
            let path = home.put(".dsh/.credentials.yaml", &original);
            let mut set = FileSet::new();
            let err = write_dsh(&home.env, &wiring(DSH.id), &mut set).unwrap_err();
            assert!(err.to_string().contains("refs"));
            assert_eq!(set.yaml(&path).unwrap().render(), original);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[test]
    fn dsh_merges_empty_and_block_refs_only_for_v1() {
        let path = ".dsh/.credentials.yaml";
        for (refs, sibling) in [("refs: {}\n", ""), ("refs:\n  other: keep\n", "  other: keep\n")] {
            let home = Home::new();
            home.put(path, &format!("version: 1\n{refs}"));
            let files = home.connect(&DSH);
            assert_eq!(
                files[path],
                format!("version: 1\nrefs:\n  CODEXPLUS_GATEWAY_KEY: \"cpx-gw-test\"\n{sibling}")
            );
            home.put(path, &files[path]);
            assert!(!home.connect(&DSH).contains_key(path));
        }
        let home = Home::new();
        home.put(path, "version: 2\nrefs: {other: keep}\n");
        assert!(!home.connect(&DSH).contains_key(path));
    }

    #[test]
    fn dsh_writes_home_layer_and_keeps_user_routes() {
        let home = Home::new();
        home.put(
            ".dsh/profiles/desktop/cordis.patch.yml",
            "# 模板\n- id: agent-default-model\n  config:\n    provider: deepseek-account\n    model: deepseek-flash\n- id: llm-pi-ai\n  name: \"@deepseek-ai/dsh-llm-pi-ai\"\n  config:\n    timeoutMs: 1000\n    providers:\n      mine:\n        api: openai-completions\n        baseURL: http://mine/v1\n",
        );
        home.put(".dsh/profiles/web/cordis.patch.yml", "[]\n");
        home.put(
            ".dsh/.credentials.yaml",
            "version: 1\nrecords:\n  a/b:\n    kind: x\n",
        );
        let files = home.connect(&DSH);
        let layer = &files[".dsh/cordis.patch.yml"];
        assert!(layer.starts_with(DSH_HEAD));
        assert!(layer.contains(DSH_BEGIN_LINE));
        assert!(layer.ends_with(&format!("{DSH_END}\n")));
        assert!(
            layer.contains("  config:\n    timeoutMs: 1000\n    providers:\n      codexplus:\n")
        );
        assert!(layer.contains("        baseURL: \"http://127.0.0.1:57321/gw/dsh/v1\"\n"));
        assert!(layer.contains("        apiKeyEnv: \"CODEXPLUS_GATEWAY_KEY\"\n"));
        // #3042：网关模型声明可收图，否则 dsh 不让发图。
        assert!(layer.contains("input:\n              - \"text\"\n              - \"image\"\n"), "{layer}");
        assert!(layer.contains("      mine:\n        api: openai-completions\n"));
        assert!(layer.contains("- id: agent-default-model\n  name: \"@deepseek-ai/dsh-agent-default-model\"\n  config:\n    provider: \"codexplus\"\n    model: \"ds/deepseek-chat\"\n"));
        assert_eq!(files[".dsh/.env"], "CODEXPLUS_GATEWAY_KEY=cpx-gw-test\n");
        assert_eq!(
            files[".dsh/.credentials.yaml"],
            "version: 1\nrecords:\n  a/b:\n    kind: x\nrefs:\n  CODEXPLUS_GATEWAY_KEY: \"cpx-gw-test\"\n"
        );
        // profile 自己的补丁层不动
        assert!(!files.contains_key(".dsh/profiles/desktop/cordis.patch.yml"));
    }

    /// 路由按字段合并（#3566）：用户写在 codexplus 路由上的 retryPolicy 等字段每次接入都保留，
    /// Codex++ 管的字段（baseURL、models 等）照目录重写，再接入一次内容不变。
    #[test]
    fn dsh_keeps_user_fields_on_its_route() {
        let home = Home::new();
        let path = home.put(".dsh/cordis.patch.yml", "- id: ui-chat\n  config:\n    usage: compact\n");
        let first = home.connect(&DSH);
        let layer = first[".dsh/cordis.patch.yml"].clone();
        assert!(layer.contains("        displayName:"), "{layer}");
        let edited = layer.replacen(
            "        displayName:",
            "        retryPolicy:\n          maxRetries: 5\n          codes:\n            - TRANSPORT\n        displayName:",
            1,
        );
        std::fs::write(&path, &edited).unwrap();
        let second = home.connect(&DSH);
        let rewritten = &second[".dsh/cordis.patch.yml"];
        assert!(
            rewritten.contains("        retryPolicy:\n          maxRetries: 5\n          codes:\n            - TRANSPORT\n"),
            "{rewritten}"
        );
        assert!(rewritten.contains("        baseURL: \"http://127.0.0.1:57321/gw/dsh/v1\"\n"), "{rewritten}");
        assert_eq!(rewritten.matches("retryPolicy:").count(), 1, "{rewritten}");
        // 再接入一次：字段还在，内容不再变化。
        std::fs::write(&path, rewritten).unwrap();
        assert!(!home.connect(&DSH).contains_key(".dsh/cordis.patch.yml"));

        // profile 层里同一条路由上的字段也带上；托管字段以 Codex++ 为准。
        let profile = Home::new();
        profile.put(
            ".dsh/profiles/desktop/cordis.patch.yml",
            "- id: llm-pi-ai\n  config:\n    providers:\n      codexplus:\n        baseURL: http://old/v1\n        streamIdleTimeoutMs: 90000\n        models:\n          - id: stale\n",
        );
        let files = profile.connect(&DSH);
        let layer = &files[".dsh/cordis.patch.yml"];
        assert!(layer.contains("        streamIdleTimeoutMs: 90000\n"), "{layer}");
        assert!(!layer.contains("http://old/v1"), "{layer}");
        assert!(!layer.contains("id: stale"), "{layer}");
    }

    #[test]
    fn dsh_rewrites_its_block_in_place() {
        let home = Home::new();
        let user = "- id: ui-chat\n  config:\n    usage: compact\n";
        let path = home.put(".dsh/cordis.patch.yml", user);
        let first = home.connect(&DSH);
        std::fs::write(&path, &first[".dsh/cordis.patch.yml"]).unwrap();
        let second = home.connect(&DSH);
        // 再写一次内容不变，所以没有改动
        assert!(!second.contains_key(".dsh/cordis.patch.yml"));
        let layer = &first[".dsh/cordis.patch.yml"];
        assert!(layer.starts_with(user));
        assert_eq!(layer.matches(DSH_BEGIN).count(), 1);

        let flow = Home::new();
        flow.put(".dsh/cordis.patch.yml", "# 说明\n[]\n");
        let files = flow.connect(&DSH);
        assert!(files[".dsh/cordis.patch.yml"].starts_with(&format!("# 说明\n{DSH_BEGIN}")));

        let odd = Home::new();
        odd.put(".dsh/cordis.patch.yml", "foo: bar\n");
        let mut set = FileSet::new();
        assert!((DSH.write)(&odd.env, &wiring("dsh"), &mut set).is_err());
    }

    #[test]
    fn dsh_rewrites_a_block_missing_its_end_marker() {
        let home = Home::new();
        // 模拟写入中途被打断：起始标记在、结束标记没了。刷新不应再报错卡死，
        // 用户写在块之前的内容保留，残块整段重写成带结束标记的新块。
        let path = home.put(
            ".dsh/cordis.patch.yml",
            "# 用户说明\n- id: ui-chat\n  config:\n    usage: compact\n# >>> codex-plus-gateway：由 Codex++ 本地服务写入，断开本地服务时自动移除，请不要手改\n- id: llm-pi-ai\n  name: \"@deepseek-ai/dsh-llm-pi-ai\"\n",
        );
        let files = home.connect(&DSH);
        let layer = &files[".dsh/cordis.patch.yml"];
        assert!(layer.starts_with("# 用户说明\n- id: ui-chat\n"));
        assert!(layer.ends_with(&format!("{DSH_END}\n")), "{layer}");
        assert_eq!(layer.matches(DSH_BEGIN).count(), 1);
        // 残块里的旧声明按 wiring 重写，而不是原样留下。
        assert!(layer.contains("      codexplus:\n"), "{layer}");
        assert!(layer.contains("    provider: \"codexplus\"\n"), "{layer}");
        // 重写后文件恢复正常：再刷新不再改动
        std::fs::write(&path, layer).unwrap();
        assert!(!home.connect(&DSH).contains_key(".dsh/cordis.patch.yml"));
    }

    #[test]
    fn dsh_keeps_user_entries_after_a_broken_block() {
        let home = Home::new();
        // 残块之后用户又加了自己的条目：修复只摘我们的两条顶层条目，遇到
        // 第一个其它 id 的顶层条目就停，后面的用户内容原样保留。
        home.put(
            ".dsh/cordis.patch.yml",
            "# >>> codex-plus-gateway：由 Codex++ 本地服务写入，断开本地服务时自动移除，请不要手改\n- id: llm-pi-ai\n  name: \"@deepseek-ai/dsh-llm-pi-ai\"\n- id: agent-default-model\n  config:\n    model: old\n- id: ui-chat\n  config:\n    usage: compact\n",
        );
        let files = home.connect(&DSH);
        let layer = &files[".dsh/cordis.patch.yml"];
        // 残块后用户的条目保留在新块之前
        assert!(layer.contains("- id: ui-chat\n  config:\n    usage: compact\n"), "{layer}");
        assert!(
            layer.find("- id: ui-chat").unwrap() < layer.rfind(DSH_BEGIN).unwrap(),
            "{layer}"
        );
        assert!(layer.ends_with(&format!("{DSH_END}\n")), "{layer}");
        // 残块里的旧条目已按 wiring 重写，不残留旧 model
        assert!(!layer.contains("model: old"), "{layer}");
        assert_eq!(layer.matches(DSH_BEGIN).count(), 1);
    }

    #[test]
    fn dsh_keeps_user_entries_between_a_complete_block_and_a_residual() {
        let home = Home::new();
        // 前面一个完整块、中间是用户条目、后面再跟一个残块：两个起始标记都按
        // 同样规则摘除，中间和残块之后的用户内容都保留。
        home.put(
            ".dsh/cordis.patch.yml",
            "# 说明\n- id: before-chat\n  config:\n    usage: before\n# >>> codex-plus-gateway：由 Codex++ 本地服务写入，断开本地服务时自动移除，请不要手改\n- id: llm-pi-ai\n  name: \"@deepseek-ai/dsh-llm-pi-ai\"\n- id: agent-default-model\n  config:\n    model: first\n# <<< codex-plus-gateway\n- id: mid-chat\n  config:\n    usage: mid\n# >>> codex-plus-gateway：由 Codex++ 本地服务写入，断开本地服务时自动移除，请不要手改\n- id: llm-pi-ai\n  name: \"@deepseek-ai/dsh-llm-pi-ai\"\n- id: after-chat\n  config:\n    usage: after\n",
        );
        let files = home.connect(&DSH);
        let layer = &files[".dsh/cordis.patch.yml"];
        assert!(layer.contains("- id: before-chat\n  config:\n    usage: before\n"), "{layer}");
        assert!(layer.contains("- id: mid-chat\n  config:\n    usage: mid\n"), "{layer}");
        assert!(layer.contains("- id: after-chat\n  config:\n    usage: after\n"), "{layer}");
        assert!(
            layer.find("- id: mid-chat").unwrap() < layer.rfind(DSH_BEGIN).unwrap(),
            "{layer}"
        );
        assert!(
            layer.find("- id: after-chat").unwrap() < layer.rfind(DSH_BEGIN).unwrap(),
            "{layer}"
        );
        assert!(layer.ends_with(&format!("{DSH_END}\n")), "{layer}");
        assert!(!layer.contains("model: first"), "{layer}");
        assert_eq!(layer.matches(DSH_BEGIN).count(), 1);
    }

    #[test]
    fn dsh_tolerates_indented_end_marker() {
        // 结束标记带行首空格（手工整理过缩进）：不算缺标记，能正常重写为规范
        // 结束标记；再刷新一次内容不再改动。
        let home = Home::new();
        let path = home.put(".dsh/cordis.patch.yml", "# 说明\n[]\n");
        let first = home.connect(&DSH);
        let layer = first[".dsh/cordis.patch.yml"]
            .replace(&format!("{DSH_END}\n"), &format!("  {DSH_END}\n"));
        std::fs::write(&path, &layer).unwrap();
        let second = home.connect(&DSH);
        let rewritten = &second[".dsh/cordis.patch.yml"];
        assert!(rewritten.ends_with(&format!("{DSH_END}\n")), "{rewritten}");
        assert!(!rewritten.contains(&format!("  {DSH_END}")), "{rewritten}");
        std::fs::write(&path, rewritten).unwrap();
        assert!(!home.connect(&DSH).contains_key(".dsh/cordis.patch.yml"));
    }

    #[test]
    fn dsh_reasoning_efforts_translate_codex_levels() {
        let levels = |names: &[&str]| names.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        assert_eq!(
            dsh_reasoning_efforts(&levels(&["none", "low", "high", "max"])),
            Some(json!({ "off": null, "low": "low", "high": "high", "max": "max" }))
        );
        // ultra 没有自己的档位名，借 max 的位置、发 max（发 ultra 会被网关当成 medium）
        assert_eq!(
            dsh_reasoning_efforts(&levels(&["none", "ultra"])),
            Some(json!({ "off": null, "max": "max" }))
        );
        // 同时有 max / ultra 时只保留 max，不把两档合成一档
        assert_eq!(
            dsh_reasoning_efforts(&levels(&["max", "ultra"])),
            Some(json!({ "max": "max" }))
        );
        // 写出去的写法必须都是网关认得的，不能凭空造词
        for level in ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"] {
            let Some(efforts) = dsh_reasoning_efforts(&levels(&[level])) else {
                continue;
            };
            for wire in efforts.as_object().unwrap().values().filter_map(Value::as_str) {
                assert!(
                    ["minimal", "low", "medium", "high", "xhigh", "max"].contains(&wire),
                    "{level} → {wire}"
                );
            }
        }
        // 只有 none、或没有档位：不写，pi-ai 不接受只有 off 的表
        assert_eq!(dsh_reasoning_efforts(&levels(&["none"])), None);
        assert_eq!(dsh_reasoning_efforts(&[]), None);
    }

    /// `dsh_block` 按模型资料写能力：`input` 用声明的模态、`maxTokens` 用真实输出上限、
    /// 默认档位写到路由级 `reasoning` 上。上游没声明时保持旧行为（回退文本+图片、按窗口推算）。
    #[test]
    fn dsh_block_maps_declared_capabilities() {
        let mut model = wiring("dsh");
        model.models[0].input_modalities = vec!["text".to_string()];
        model.models[0].max_output_tokens = Some(8_192);
        model.models[0].reasoning_levels =
            vec!["none".to_string(), "low".to_string(), "high".to_string(), "max".to_string()];
        model.models[0].default_reasoning_level = Some("max".to_string());
        // 夹具第二项也要声明，否则它仍按「没声明」回退 text+image，干扰下面的断言。
        model.models[1].input_modalities = vec!["text".to_string()];
        // 路由默认档要整条路由都受理，第二项也得有这一档（见 dsh_block_route_effort_needs_every_model）。
        model.models[1].reasoning_levels =
            vec!["none".to_string(), "low".to_string(), "max".to_string()];
        let block = dsh_block(&model, None);

        // 只声明了文本就不再宣称收图（旧行为是硬编码 text+image）。
        assert!(block.contains("- \"text\""), "{block}");
        assert!(!block.contains("- \"image\""), "纯文本模型不该写 image：{block}");
        // 有真实输出上限时不再按窗口推算。
        assert!(block.contains("maxTokens: 8192"), "{block}");
        // 默认档位写在路由上，且落在模型自己的档位表里。
        assert!(block.contains("reasoning: \"max\""), "{block}");

        // 目录默认档不在自己的档位表里时，退到整条路由都受理的档（这里 low），不硬写 max。
        let mut mismatch = wiring("dsh");
        mismatch.models[0].reasoning_levels = vec!["none".to_string(), "low".to_string()];
        mismatch.models[0].default_reasoning_level = Some("max".to_string());
        mismatch.models[1].reasoning_levels =
            vec!["none".to_string(), "low".to_string(), "max".to_string()];
        let mismatch_block = dsh_block(&mismatch, None);
        assert!(!mismatch_block.contains("reasoning: \"max\""), "{mismatch_block}");
        assert!(mismatch_block.contains("reasoning: \"low\""), "{mismatch_block}");

        // 上游没声明模态时保持旧行为，回退「文本+图片」，不把能收图的模型写成纯文本。
        let plain = dsh_block(&wiring("dsh"), None);
        assert!(plain.contains("- \"image\""), "{plain}");
    }

    /// DSH `llm-pi-ai` schema 只接受 `text` 与 `image`（#3814）：目录里的 `audio`、`video`
    /// 等模态原样写入会导致整个 `llm-pi-ai` 插件配置校验失败（模型列表清空且供应商入口置灰）。
    #[test]
    fn dsh_block_filters_unsupported_input_modalities() {
        let mut model = wiring("dsh");
        model.models[0].id = "gpt-6.3-astra".to_string();
        model.models[0].display_name = "gpt-6.3-astra".to_string();
        model.models[0].input_modalities =
            vec!["text".to_string(), "image".to_string(), "audio".to_string()];
        model.models[1].id = "multimodal-future".to_string();
        model.models[1].display_name = "multimodal-future".to_string();
        model.models[1].input_modalities = vec![
            " TEXT ".to_string(),
            "video".to_string(),
            "Image".to_string(),
            "text".to_string(),
            "audio".to_string(),
        ];

        let block = dsh_block(&model, None);
        assert!(block.contains("id: \"gpt-6.3-astra\""), "{block}");
        assert!(block.contains("- \"text\""), "{block}");
        assert!(block.contains("- \"image\""), "{block}");
        assert!(!block.contains("- \"audio\""), "DSH 不接受 audio 模态：{block}");
        assert!(!block.contains("- \"video\""), "DSH 不接受 video 模态：{block}");
        // 每个模型都只有 text 和 image 两项，共 2 次 text、2 次 image，不出现大小写变体或重复项。
        assert_eq!(block.matches("- \"text\"").count(), 2, "{block}");
        assert_eq!(block.matches("- \"image\"").count(), 2, "{block}");

        // 若某模型只声明了 DSH 不支持的模态，回退 ["text"] 避免写出空数组或误报 image。
        let mut unsupported_only = wiring("dsh");
        unsupported_only.models[0].input_modalities = vec!["audio".to_string(), "video".to_string()];
        unsupported_only.models[1].input_modalities = vec!["text".to_string()];
        let fallback_block = dsh_block(&unsupported_only, None);
        assert!(!fallback_block.contains("- \"audio\""), "{fallback_block}");
        assert!(!fallback_block.contains("- \"video\""), "{fallback_block}");
        assert!(!fallback_block.contains("- \"image\""), "{fallback_block}");
        assert_eq!(fallback_block.matches("- \"text\"").count(), 2, "{fallback_block}");
        assert!(!fallback_block.contains("input: []"), "{fallback_block}");

        // 上游未声明模态（空数组）时保持既有 text + image 回退行为。
        let empty_declared = dsh_block(&wiring("dsh"), None);
        assert_eq!(empty_declared.matches("- \"text\"").count(), 2, "{empty_declared}");
        assert_eq!(empty_declared.matches("- \"image\"").count(), 2, "{empty_declared}");
    }

    /// 路由级默认档要整条路由都受理（#3544）：同一条路由上的模型不一定有主模型那个档位，
    /// 写进去 dsh 的 pi-ai 适配器会在那个模型上抛 does not support reasoning effort——
    /// 压缩这类不带会话档位的请求必踩，而且这个错误码不重试、也换不出「继续生成」。
    /// 默认档不是公共档时按「先低后高」退档（省 token），但不落到 off。
    #[test]
    fn dsh_block_route_effort_needs_every_model() {
        let mut model = wiring("dsh");
        model.models[0].reasoning_levels = vec![
            "none".to_string(),
            "low".to_string(),
            "medium".to_string(),
            "high".to_string(),
        ];
        model.models[0].default_reasoning_level = Some("medium".to_string());
        model.models[1].reasoning_levels =
            vec!["none".to_string(), "low".to_string(), "high".to_string()];

        // 主模型有 medium，另一个模型没有：先低后高，退到最低的公共档 low。
        let block = dsh_block(&model, None);
        assert!(!block.contains("reasoning: \"medium\""), "{block}");
        assert!(block.contains("reasoning: \"low\""), "{block}");

        // 两个都受理时用主模型自己的默认档，不退。
        model.models[1].reasoning_levels = vec![
            "none".to_string(),
            "low".to_string(),
            "medium".to_string(),
            "high".to_string(),
        ];
        assert!(dsh_block(&model, None).contains("reasoning: \"medium\""));

        // 没有 low 可退时退到 high（仍然是全员受理的里最便宜的）。
        model.models[1].reasoning_levels = vec!["none".to_string(), "high".to_string()];
        let high = dsh_block(&model, None);
        assert!(!high.contains("reasoning: \"medium\""), "{high}");
        assert!(high.contains("reasoning: \"high\""), "{high}");

        // 路由上有没档位资料的模型（非推理，只受理 off）时没有公共档，不写。
        model.models[1].reasoning_levels = Vec::new();
        let plain = dsh_block(&model, None);
        assert!(!plain.contains("reasoning: \"medium\""), "{plain}");
        assert!(!plain.contains("reasoning: \""), "{plain}");
    }

    /// 默认档位映射：目录的档位名和 pi-ai 的档位名不是同一套，只在表里真有对应档位时才给。
    #[test]
    fn dsh_default_effort_maps_only_present_levels() {
        let names: Vec<String> = ["none", "low", "high", "max"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        let efforts = dsh_reasoning_efforts(&names).unwrap();
        assert_eq!(dsh_default_effort(&efforts, "max").as_deref(), Some("max"));
        assert_eq!(dsh_default_effort(&efforts, "ultra").as_deref(), Some("max"));
        assert_eq!(dsh_default_effort(&efforts, "high").as_deref(), Some("high"));
        assert_eq!(dsh_default_effort(&efforts, "low").as_deref(), Some("low"));
        assert_eq!(dsh_default_effort(&efforts, "none").as_deref(), Some("off"));
        // 表里没有 medium：退到 high，而不是凭空写一个 pi-ai 不认的组合。
        assert_eq!(dsh_default_effort(&efforts, "medium").as_deref(), Some("high"));
    }

    #[test]
    fn dsh_block_declares_reasoning_efforts_per_model() {
        let mut model = wiring("dsh");
        model.models[0].reasoning_levels =
            vec!["none".to_string(), "low".to_string(), "high".to_string()];
        let block = dsh_block(&model, None);
        assert!(block.contains("reasoningEfforts:"), "{block}");
        assert!(block.contains("off: null"), "{block}");
        assert!(block.contains("low: \"low\""), "{block}");
        // 没有档位元数据的模型不写这个字段，选择器就不出现这一行
        let plain = dsh_block(&wiring("dsh"), None);
        assert_eq!(plain.matches("reasoningEfforts").count(), 0, "{plain}");
    }

    #[test]
    fn dsh_model_names_prettify_and_disambiguate_group_and_bare_collisions() {
        let entry = |id: &str, display_name: &str| ModelEntry {
            id: id.to_string(),
            display_name: display_name.to_string(),
            context_window: None,
            reasoning_levels: Vec::new(),
            input_modalities: Vec::new(),
            supports_reasoning: false,
            default_reasoning_level: None,
            max_output_tokens: None,
            provider: None,
        };
        // #3444：模型组与同名裸模型不能输出相同 name，否则 DSH 选择器会折叠。
        let models = vec![
            entry("group/glm-5.3-flash", "glm-5.3-flash"),
            entry("glm-5.3-flash", "glm-5.3-flash"),
            entry("rhythm/glm-5.3-flash", "rhythm/glm-5.3-flash"),
            entry("group/work", "6.1 Sol"),
        ];
        let names = dsh_model_names(&models);
        assert_eq!(names[0], "glm-5.3-flash（模型组）");
        assert_eq!(names[1], "GLM-5.3-Flash (glm-5.3-flash)");
        assert_eq!(names[2], "rhythm/GLM-5.3-Flash");
        // 不撞名的模型组保持原始组名。
        assert_eq!(names[3], "6.1 Sol");
        let unique: std::collections::HashSet<String> =
            names.iter().map(|name| name.to_ascii_lowercase()).collect();
        assert_eq!(unique.len(), names.len());
    }

    fn entry_with_provider(
        id: &str,
        display_name: &str,
        provider: Option<(&str, &str)>,
    ) -> ModelEntry {
        ModelEntry {
            id: id.to_string(),
            display_name: display_name.to_string(),
            context_window: Some(128_000),
            reasoning_levels: Vec::new(),
            input_modalities: Vec::new(),
            supports_reasoning: false,
            default_reasoning_level: None,
            max_output_tokens: None,
            provider: provider.map(|(id, name)| ModelProvider {
                id: id.to_string(),
                name: name.to_string(),
            }),
        }
    }

    /// 从生成的块里截出某张 provider 卡（从卡头到下一张卡/下一个顶层条目）。
    fn dsh_card<'a>(block: &'a str, key: &str) -> &'a str {
        let header = format!("      {key}:\n");
        let start = block
            .find(&header)
            .unwrap_or_else(|| panic!("missing card {key}:\n{block}"));
        let body_start = start + header.len();
        let rest = &block[body_start..];
        let end = rest
            .split_inclusive('\n')
            .scan(0usize, |pos, line| {
                let at = *pos;
                *pos += line.len();
                Some((at, line))
            })
            .find(|(_, line)| {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                let indent = trimmed.len() - trimmed.trim_start_matches(' ').len();
                !trimmed.is_empty() && indent <= 6
            })
            .map(|(at, _)| at)
            .unwrap_or(rest.len());
        &block[start..body_start + end]
    }

    /// 每个上游供应商单独一张 provider 卡，模型只出现在自己上游的卡里，默认模型指向所属上游。
    #[test]
    fn dsh_block_splits_provider_cards_by_upstream() {
        let mut model = wiring("dsh");
        model.default_model = "capy/deepseek/deepseek-v4.1-flash-ads".to_string();
        model.models = vec![
            entry_with_provider(
                "capy/deepseek/deepseek-v4.1-flash-ads",
                "DeepSeek V4.1 Flash 1017",
                Some(("capy", "Capy")),
            ),
            entry_with_provider("gpt-6.3-astra", "GPT-6.3-Astra", Some(("a6api", "a6api"))),
            entry_with_provider("minimax-m4", "MiniMax-M4", Some(("当然", "当然"))),
            entry_with_provider("particle/particle-1", "Particle-1", Some(("capy", "Capy"))),
        ];
        let block = dsh_block(&model, None);
        assert!(block.contains("      codexplus-capy:\n"), "{block}");
        assert!(block.contains("        displayName: \"Codex++ Capy\"\n"), "{block}");
        assert!(block.contains("      codexplus-a6api:\n"), "{block}");
        assert!(block.contains("        displayName: \"Codex++ a6api\"\n"), "{block}");
        // 中文供应商 id 保留在卡名里（YAML 会加引号），显示名带供应商名字。
        assert!(block.contains("      \"codexplus-当然\":\n"), "{block}");
        assert!(block.contains("        displayName: \"Codex++ 当然\"\n"), "{block}");
        // provider 卡保持 Wiring.models 的先后顺序（默认模型所在的上游卡排在最前）。
        let capy_pos = block.find("      codexplus-capy:\n").unwrap();
        let a6_pos = block.find("      codexplus-a6api:\n").unwrap();
        let zh_pos = block.find("      \"codexplus-当然\":\n").unwrap();
        assert!(capy_pos < a6_pos && a6_pos < zh_pos, "{block}");
        // 不再有旧版单卡。
        assert!(!block.contains("      codexplus:\n"), "{block}");
        // 模型只出现在自己上游的卡里。
        let capy_card = dsh_card(&block, "codexplus-capy");
        assert!(
            capy_card.contains("id: \"capy/deepseek/deepseek-v4.1-flash-ads\""),
            "{block}"
        );
        assert!(capy_card.contains("id: \"particle/particle-1\""), "{block}");
        assert!(!capy_card.contains("id: \"gpt-6.3-astra\""), "{block}");
        let a6_card = dsh_card(&block, "codexplus-a6api");
        assert!(a6_card.contains("id: \"gpt-6.3-astra\""), "{block}");
        assert!(!a6_card.contains("id: \"particle/particle-1\""), "{block}");
        // 默认模型指向它所属上游那张卡。
        assert!(
            block.contains(
                "- id: agent-default-model\n  name: \"@deepseek-ai/dsh-agent-default-model\"\n  config:\n    provider: \"codexplus-capy\"\n    model: \"capy/deepseek/deepseek-v4.1-flash-ads\"\n"
            ),
            "{block}"
        );
    }

    /// 没有单一上游的模型（自动组 / 跨供应商模型组）落到公共卡，不冒充某一家。
    #[test]
    fn dsh_block_shared_models_use_shared_card() {
        let mut model = wiring("dsh");
        model.default_model = "shared-model".to_string();
        model.models = vec![
            entry_with_provider("shared-model", "Shared", None),
            entry_with_provider("capy-model", "Capy Model", Some(("capy", "Capy"))),
        ];
        let block = dsh_block(&model, None);
        assert!(block.contains("      codexplus:\n"), "{block}");
        assert!(block.contains("        displayName: \"Codex++ 多上游\"\n"), "{block}");
        assert!(block.contains("      codexplus-capy:\n"), "{block}");
        assert!(
            block.contains("    provider: \"codexplus\"\n    model: \"shared-model\"\n"),
            "{block}"
        );
    }

    /// 旧版单卡 `codexplus` 上的用户字段（retryPolicy 等）迁移到每张新卡，旧卡本身不再保留。
    #[test]
    fn dsh_block_migrates_legacy_route_extras_to_split_cards() {
        let mut model = wiring("dsh");
        model.default_model = "capy-model".to_string();
        model.models = vec![
            entry_with_provider("capy-model", "Capy Model", Some(("capy", "Capy"))),
            entry_with_provider("a6-model", "A6 Model", Some(("a6api", "a6api"))),
        ];
        let legacy = "providers:\n  codexplus:\n    retryPolicy:\n      maxRetries: 5\n    models:\n      - id: stale\n";
        let block = dsh_block_with(&model, None, Some(legacy));
        assert!(!block.contains("      codexplus:\n"), "{block}");
        assert_eq!(block.matches("retryPolicy:").count(), 2, "{block}");
        assert!(block.contains("      codexplus-capy:\n"), "{block}");
        assert!(block.contains("      codexplus-a6api:\n"), "{block}");
        assert!(!block.contains("id: stale"), "{block}");
    }

    /// 用户写在某张上游卡上的字段只留在那张卡上，不串到别的上游。
    #[test]
    fn dsh_block_keeps_user_fields_on_split_route() {
        let mut model = wiring("dsh");
        model.default_model = "capy-model".to_string();
        model.models = vec![
            entry_with_provider("capy-model", "Capy Model", Some(("capy", "Capy"))),
            entry_with_provider("a6-model", "A6 Model", Some(("a6api", "a6api"))),
        ];
        let user = "providers:\n  codexplus-capy:\n    streamIdleTimeoutMs: 90000\n  mine:\n    api: openai-completions\n";
        let block = dsh_block(&model, Some(user));
        assert!(block.contains("      codexplus-capy:\n"), "{block}");
        assert!(block.contains("        streamIdleTimeoutMs: 90000\n"), "{block}");
        assert_eq!(block.matches("streamIdleTimeoutMs:").count(), 1, "{block}");
        assert!(block.contains("      mine:\n"), "{block}");
    }

    /// 路由默认档位按卡各自计算：一张卡里档位对不齐不影响另一张卡。
    #[test]
    fn dsh_block_route_effort_is_per_card() {
        let mut model = wiring("dsh");
        model.default_model = "capy-main".to_string();
        let mut capy_main =
            entry_with_provider("capy-main", "Capy Main", Some(("capy", "Capy")));
        capy_main.reasoning_levels = vec![
            "none".to_string(),
            "low".to_string(),
            "medium".to_string(),
            "high".to_string(),
        ];
        capy_main.default_reasoning_level = Some("medium".to_string());
        let mut capy_other =
            entry_with_provider("capy-other", "Capy Other", Some(("capy", "Capy")));
        capy_other.reasoning_levels =
            vec!["none".to_string(), "low".to_string(), "high".to_string()];
        let mut a6 = entry_with_provider("a6-model", "A6 Model", Some(("a6api", "a6api")));
        a6.reasoning_levels = vec![
            "none".to_string(),
            "medium".to_string(),
            "high".to_string(),
        ];
        a6.default_reasoning_level = Some("medium".to_string());
        model.models = vec![capy_main, capy_other, a6];
        let block = dsh_block(&model, None);
        let capy_card = dsh_card(&block, "codexplus-capy");
        let a6_card = dsh_card(&block, "codexplus-a6api");
        // capy 卡里另一个模型没有 medium，退到 low。
        assert!(capy_card.contains("reasoning: \"low\""), "{block}");
        assert!(!capy_card.contains("reasoning: \"medium\""), "{block}");
        // a6api 卡只有自己的模型，不受 capy 卡影响，保留 medium。
        assert!(a6_card.contains("reasoning: \"medium\""), "{block}");
    }

    /// 已拆卡后，多上游公共卡 `codexplus` 上的用户字段不再串门污染单供应商卡，
    /// 单供应商卡上删掉的字段也不会在下次刷新复活。
    #[test]
    fn dsh_block_does_not_leak_shared_card_extras_after_split() {
        let mut model = wiring("dsh");
        model.default_model = "shared-model".to_string();
        model.models = vec![
            entry_with_provider("shared-model", "Shared", None),
            entry_with_provider("capy-model", "Capy Model", Some(("capy", "Capy"))),
            entry_with_provider("a6-model", "A6 Model", Some(("a6api", "a6api"))),
        ];
        let previous = concat!(
            "providers:\n",
            "  codexplus:\n",
            "    displayName: \"Codex++ 多上游\"\n",
            "    streamIdleTimeoutMs: 90000\n",
            "    retryPolicy:\n",
            "      maxRetries: 5\n",
            "  codexplus-capy:\n",
            "    displayName: \"Codex++ Capy\"\n",
            "  codexplus-a6api:\n",
            "    displayName: \"Codex++ a6api\"\n",
            "    retryPolicy:\n",
            "      maxRetries: 2\n",
        );
        let block = dsh_block_with(&model, None, Some(previous));
        let shared_card = dsh_card(&block, "codexplus");
        let capy_card = dsh_card(&block, "codexplus-capy");
        let a6_card = dsh_card(&block, "codexplus-a6api");
        assert!(shared_card.contains("streamIdleTimeoutMs: 90000"), "{block}");
        assert!(shared_card.contains("maxRetries: 5"), "{block}");
        assert!(!capy_card.contains("streamIdleTimeoutMs:"), "{block}");
        assert!(!capy_card.contains("retryPolicy:"), "{block}");
        assert!(!a6_card.contains("streamIdleTimeoutMs:"), "{block}");
        assert!(a6_card.contains("maxRetries: 2"), "{block}");
        assert!(!a6_card.contains("maxRetries: 5"), "{block}");

        // user_config 同时含公共卡和拆分卡时也不串门。
        let user = concat!(
            "providers:\n",
            "  codexplus:\n",
            "    streamIdleTimeoutMs: 45000\n",
            "  codexplus-capy:\n",
            "    retryPolicy:\n",
            "      maxRetries: 3\n",
        );
        let from_user = dsh_block(&model, Some(user));
        assert!(
            dsh_card(&from_user, "codexplus").contains("streamIdleTimeoutMs: 45000"),
            "{from_user}"
        );
        assert!(
            !dsh_card(&from_user, "codexplus-capy").contains("streamIdleTimeoutMs:"),
            "{from_user}"
        );
        assert!(
            dsh_card(&from_user, "codexplus-capy").contains("maxRetries: 3"),
            "{from_user}"
        );
        assert!(
            !dsh_card(&from_user, "codexplus-a6api").contains("streamIdleTimeoutMs:"),
            "{from_user}"
        );
    }

    /// 供应商被删除后，user_config（profile / 块外）里遗留的旧 `codexplus-*` 覆盖一并清理，
    /// 避免残缺孤儿卡留在配置里触发 DSH 校验失败；用户自己的 provider 与拆分卡顺序不受影响。
    #[test]
    fn dsh_block_prunes_deleted_split_cards_from_user_config() {
        let mut model = wiring("dsh");
        model.default_model = "a6-model".to_string();
        model.models = vec![
            entry_with_provider("a6-model", "A6 Model", Some(("a6api", "a6api"))),
            entry_with_provider("zhipu-model", "Zhipu Model", Some(("zhipu", "Zhipu"))),
        ];
        let user = concat!(
            "providers:\n",
            "  mine:\n",
            "    api: openai-completions\n",
            "  codexplus-capy:\n",
            "    streamIdleTimeoutMs: 90000\n",
            "  codexplus-zhipu:\n",
            "    streamIdleTimeoutMs: 60000\n",
            "  codexplus:\n",
            "    models:\n",
            "      - id: stale\n",
        );
        let block = dsh_block(&model, Some(user));
        assert!(!block.contains("codexplus-capy:"), "{block}");
        assert!(!block.contains("      codexplus:\n"), "{block}");
        assert!(!block.contains("id: stale"), "{block}");
        assert!(block.contains("      mine:\n"), "{block}");
        assert!(
            dsh_card(&block, "codexplus-zhipu").contains("streamIdleTimeoutMs: 60000"),
            "{block}"
        );
        // 卡片按 Wiring.models 正序排在用户 provider 之前。
        let a6_pos = block.find("      codexplus-a6api:\n").unwrap();
        let zhipu_pos = block.find("      codexplus-zhipu:\n").unwrap();
        let mine_pos = block.find("      mine:\n").unwrap();
        assert!(a6_pos < zhipu_pos && zhipu_pos < mine_pos, "{block}");
    }

    /// 模型列表为空时，兜底公共卡仍保留用户在 `codexplus` 上配置的 extras，同时清掉旧拆分卡。
    #[test]
    fn dsh_block_keeps_extras_when_model_list_is_empty() {
        let mut model = wiring("dsh");
        model.models.clear();
        let previous = concat!(
            "providers:\n",
            "  codexplus:\n",
            "    retryPolicy:\n",
            "      maxRetries: 5\n",
            "  codexplus-capy:\n",
            "    streamIdleTimeoutMs: 90000\n",
        );
        let user = concat!(
            "providers:\n",
            "  codexplus-capy:\n",
            "    streamIdleTimeoutMs: 90000\n",
            "  mine:\n",
            "    api: openai-completions\n",
        );
        let block = dsh_block_with(&model, Some(user), Some(previous));
        let shared_card = dsh_card(&block, "codexplus");
        assert!(shared_card.contains("maxRetries: 5"), "{block}");
        assert!(!block.contains("codexplus-capy:"), "{block}");
        assert!(block.contains("      mine:\n"), "{block}");
    }

    #[test]
    fn dsh_restore_keeps_changes_outside_the_gateway_block() {
        let path = Path::new("cordis.patch.yml");
        let old = "- id: user-old\n  config:\n    value: old\n";
        let edited = "- id: user-edited\n  config:\n    value: new\n";
        let added = "- id: user-added\n";
        let block = dsh_block(&wiring("dsh"), None);
        let current = format!("{edited}{block}{added}");
        assert_eq!(
            restore_dsh_patch(path, Some(old), Some(&current)).unwrap(),
            Some(format!("{edited}{added}")),
        );
        let created = format!("{DSH_HEAD}{block}{added}");
        assert_eq!(
            restore_dsh_patch(path, None, Some(&created)).unwrap(),
            Some(added.to_string()),
        );
        assert_eq!(restore_dsh_patch(path, Some(old), None).unwrap(), None);
        assert_eq!(
            restore_dsh_patch(path, Some(old), Some(edited)).unwrap(),
            Some(edited.to_string()),
        );
        assert!(restore_dsh_patch(path, Some(old), Some(DSH_BEGIN_LINE)).is_err());
    }

    #[test]
    fn dsh_restore_without_user_edits_recovers_original_bytes() {
        let path = Path::new("cordis.patch.yml");
        for before in [None, Some(""), Some("# empty\n[]\n"), Some("- id: user")] {
            let home = Home::new();
            if let Some(before) = before {
                home.put(".dsh/cordis.patch.yml", before);
            }
            let files = home.connect(&DSH);
            let written = &files[".dsh/cordis.patch.yml"];
            assert_eq!(restore_dsh_patch(path, before, Some(written)).unwrap(), before.map(str::to_string));
        }
        let original_block = format!("{DSH_BEGIN_LINE}\n- id: old-gateway\n{DSH_END}\n");
        let before = format!("- id: old-user\n{original_block}");
        let current = format!("- id: new-user\n{}- id: later-user\n", dsh_block(&wiring("dsh"), None));
        assert_eq!(
            restore_dsh_patch(path, Some(&before), Some(&current)).unwrap(),
            Some(format!("- id: new-user\n{original_block}- id: later-user\n")),
        );
    }

    #[test]
    fn reasonix_adds_provider_and_access() {
        let home = Home::new();
        home.put(
            ".reasonix/config.toml",
            "default_model = \"deepseek/deepseek-chat\"\n\n[[providers]]\nname = \"deepseek\"\nkind = \"openai\"\n\n[desktop]\nprovider_access = [\"deepseek\"]\n",
        );
        home.put(".reasonix/.env", "DEEPSEEK_API_KEY=x\n");
        let files = home.connect(&REASONIX);
        let config = &files[".reasonix/config.toml"];
        let value: toml::Value = toml::from_str(config).unwrap();
        assert_eq!(
            value["default_model"].as_str(),
            Some("codexplus/ds/deepseek-chat")
        );
        let providers = value["providers"].as_array().unwrap();
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0]["name"].as_str(), Some("deepseek"));
        assert_eq!(
            providers[1]["base_url"].as_str(),
            Some("http://127.0.0.1:57321/gw/reasonix/v1")
        );
        assert_eq!(providers[1]["api_key_env"].as_str(), Some(REASONIX_KEY_ENV));
        assert_eq!(
            providers[1]["model_overrides"]["ds/deepseek-chat"]["context_window"].as_integer(),
            Some(128_000)
        );
        let access = value["desktop"]["provider_access"].as_array().unwrap();
        assert_eq!(access.len(), 2);
        assert_eq!(
            files[".reasonix/.env"],
            "DEEPSEEK_API_KEY=x\nCODEXPLUS_REASONIX_API_KEY=cpx-gw-test\n"
        );
    }

    #[test]
    fn jcode_keeps_user_tables() {
        let home = Home::new();
        home.put(
            ".jcode/config.toml",
            "# 我的设置\n[provider]\ndefault_provider = \"openai\"\n\n[providers.mine]\ntype = \"openai-compatible\"\nbase_url = \"http://mine\"\n\n[ui]\ntheme = \"dark\"\n",
        );
        let files = home.connect(&JCODE);
        let config = &files[".jcode/config.toml"];
        assert!(config.starts_with("# 我的设置\n"));
        let value: toml::Value = toml::from_str(config).unwrap();
        assert_eq!(
            value["provider"]["default_provider"].as_str(),
            Some("codexplus")
        );
        assert_eq!(
            value["provider"]["default_model"].as_str(),
            Some("ds/deepseek-chat")
        );
        assert_eq!(
            value["providers"]["mine"]["base_url"].as_str(),
            Some("http://mine")
        );
        let ours = &value["providers"]["codexplus"];
        assert_eq!(
            ours["base_url"].as_str(),
            Some("http://127.0.0.1:57321/gw/jcode/v1")
        );
        assert_eq!(ours["requires_api_key"].as_bool(), Some(true));
        assert_eq!(
            ours["models"][1]["context_window"].as_integer(),
            Some(128_000)
        );
        assert_eq!(value["ui"]["theme"].as_str(), Some("dark"));
    }

    #[test]
    fn atomcode_replaces_only_its_model_tables() {
        let home = Home::new();
        home.put(
            ".atomcode/config.toml",
            "default_model = \"mine\"\n\n[models.mine]\nmodel = \"x\"\n\n[models.\"codexplus/old\"]\nmodel = \"old\"\n",
        );
        let files = home.connect(&ATOMCODE);
        let value: toml::Value = toml::from_str(&files[".atomcode/config.toml"]).unwrap();
        assert_eq!(
            value["default_model"].as_str(),
            Some("codexplus/ds/deepseek-chat")
        );
        assert_eq!(
            value["default_provider"].as_str(),
            Some("codexplus/ds/deepseek-chat")
        );
        let models = value["models"].as_table().unwrap();
        assert!(models.contains_key("mine"));
        assert!(!models.contains_key("codexplus/old"));
        assert_eq!(
            models["codexplus/ds/deepseek-chat"]["account"].as_str(),
            Some("codexplus")
        );
        assert_eq!(
            value["provider_accounts"]["codexplus"]["base_url"].as_str(),
            Some("http://127.0.0.1:57321/gw/atomcode/v1")
        );
    }

    #[test]
    fn grok_app_adds_channel_without_route() {
        let home = Home::new();
        let env = AgentEnv::at(home.env.home.clone()).with_os(Os::Linux);
        let path = env.home_path(".local/share/grok-app/agent-home/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[models]\ndefault = \"grok-4\"\n").unwrap();
        let mut set = FileSet::new();
        (GROK_APP.write)(&env, &wiring("grok-app"), &mut set).unwrap();
        let changes = set.changes().unwrap();
        let value: toml::Value = toml::from_str(changes[0].after.as_deref().unwrap()).unwrap();
        assert_eq!(value["models"]["default"].as_str(), Some("grok-4"));
        let channel = &value["model"]["codexplus"];
        assert_eq!(channel["api_backend"].as_str(), Some("chat_completions"));
        assert_eq!(channel["context_window"].as_integer(), Some(128_000));
        let models: Value = serde_json::from_str(channel["app_models"].as_str().unwrap()).unwrap();
        assert_eq!(models[1]["id"], "group/daily");
    }

    #[test]
    fn minimax_and_morph_edit_only_their_keys() {
        let home = Home::new();
        home.put(
            ".minimax/config.yaml",
            "defaultModel: minimax/MiniMax-M2\ncustom_provider:\n  mine:\n    kind: custom\n# 主题\ntheme: dark\n",
        );
        let files = home.connect(&MINIMAX_CODE);
        let config = &files[".minimax/config.yaml"];
        assert!(
            config.starts_with("defaultModel: \"custom_provider:codexplus/ds/deepseek-chat\"\n")
        );
        assert!(config.contains("  mine:\n    kind: custom\n"));
        assert!(config.contains("      baseURL: \"http://127.0.0.1:57321/gw/minimax-code\"\n"));
        assert!(config.ends_with("# 主题\ntheme: dark\n"));

        let morph = Home::new();
        morph.put(
            ".morph/config.yaml",
            "llm:\n  # 厂商\n  inference_provider: openai\n  model: gpt-5\n  context_window_tokens: 400000\n  profiles:\n    cheap:\n      model: mini\n",
        );
        let files = morph.connect(&MISTER_MORPH);
        let config = &files[".morph/config.yaml"];
        assert!(
            config.contains("  # 厂商\n  inference_provider: \"openai_response_compatible\"\n")
        );
        assert!(config.contains("  context_window_tokens: 128000\n"));
        assert!(config.contains("  profiles:\n    cheap:\n      model: mini\n"));
        assert!(config.contains("  endpoint: \"http://127.0.0.1:57321/gw/mister-morph/v1\"\n"));
    }

    #[test]
    fn gemini_sets_auth_model_and_env() {
        let home = Home::new();
        home.put(".gemini/settings.json", "{ \"theme\": \"x\", \"security\": { \"auth\": { \"selectedType\": \"oauth-personal\" } } }");
        home.put(".gemini/.env", "# 我的\nOTHER=1\n");
        let files = home.connect(&GEMINI_CLI);
        let settings: Value = serde_json::from_str(&files[".gemini/settings.json"]).unwrap();
        assert_eq!(settings["theme"], "x");
        assert_eq!(
            settings["security"]["auth"]["selectedType"],
            "gemini-api-key"
        );
        assert_eq!(settings["model"]["name"], "ds/deepseek-chat");
        assert_eq!(
            files[".gemini/.env"],
            "# 我的\nOTHER=1\nGOOGLE_GEMINI_BASE_URL=http://127.0.0.1:57321/gw/gemini-cli\nGEMINI_API_KEY=cpx-gw-test\n"
        );
    }

    #[test]
    fn antigravity_writes_gateway_and_models_without_dropping_other_settings() {
        let home = Home::new();
        home.put(
            ".gemini/config/config.json",
            "{\"userSettings\":{\"theme\":\"dark\"},\"mcpServers\":{\"local\":{}}}",
        );
        let files = home.connect(&ANTIGRAVITY);
        let config: Value = serde_json::from_str(&files[".gemini/config/config.json"]).unwrap();
        assert_eq!(config["userSettings"]["theme"], "dark");
        assert_eq!(config["gateway"]["enabled"], true);
        assert_eq!(config["gateway"]["url"], "http://127.0.0.1:57321/gw/antigravity");
        assert_eq!(config["gateway"]["apiKey"], "cpx-gw-test");
        assert_eq!(config["gateway"]["wireProtocol"], "genai");
        assert_eq!(config["models"]["defaultModelId"], "ds/deepseek-chat");
        assert_eq!(config["models"]["list"][0]["modelId"], "ds/deepseek-chat");
        assert_eq!(config["models"]["list"][1]["modelId"], "group/daily");
    }

    #[test]
    fn buddy_model_merge_preserves_user_fields_and_order() {
        let existing = vec![
            json!({
                "id": "b",
                "name": "用户排序 02",
                "vendor": "old",
                "apiKey": "old-key",
                "url": "http://old",
                "maxOutputTokens": 123,
                "custom": true
            }),
            json!({"id": "b", "name": "重复项"}),
            json!({"id": "user-only", "name": "保留"}),
            json!({"id": "a", "name": "用户排序 01", "supportsImages": true}),
        ];
        let generated = vec![
            json!({"id": "a", "name": "默认 A", "vendor": "codexplus", "apiKey": "new-key", "url": "http://new/a", "maxOutputTokens": 456}),
            json!({"id": "b", "name": "默认 B", "vendor": "codexplus", "apiKey": "new-key", "url": "http://new/b", "maxOutputTokens": 789}),
            json!({"id": "new", "name": "新增", "vendor": "codexplus", "url": "http://new/new"}),
        ];
        let merged = merge_buddy_models(existing, generated);
        assert_eq!(
            merged.iter().filter_map(|entry| entry["id"].as_str()).collect::<Vec<_>>(),
            ["b", "user-only", "a", "new"]
        );
        assert_eq!(merged[0]["name"], "用户排序 02");
        assert_eq!(merged[0]["apiKey"], "new-key");
        assert_eq!(merged[0]["url"], "http://new/b");
        assert_eq!(merged[0]["maxOutputTokens"], 123);
        assert_eq!(merged[0]["custom"], true);
        assert_eq!(merged[2]["name"], "用户排序 01");
        assert_eq!(merged[2]["supportsImages"], true);
    }

    #[test]
    fn workbuddy_bare_list_stays_a_list() {
        let home = Home::new();
        home.put(
            ".workbuddy/models.json",
            "[{\"id\":\"local\",\"vendor\":\"ollama\"},{\"id\":\"old\",\"vendor\":\"codexplus\"}]",
        );
        let files = home.connect(&WORKBUDDY);
        let list: Value = serde_json::from_str(&files[".workbuddy/models.json"]).unwrap();
        let ids: Vec<&str> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["local", "ds/deepseek-chat", "group/daily"]);
        assert_eq!(
            list[1]["url"],
            "http://127.0.0.1:57321/gw/workbuddy/v1/chat/completions"
        );

        let cb = Home::new();
        cb.put(
            ".codebuddy/models.json",
            "{\"models\":[{\"id\":\"mine\"}],\"availableModels\":[\"mine\"]}",
        );
        let files = cb.connect(&CODEBUDDY);
        let models: Value = serde_json::from_str(&files[".codebuddy/models.json"]).unwrap();
        assert_eq!(
            models["availableModels"],
            json!(["mine", "ds/deepseek-chat", "group/daily"])
        );
        assert_eq!(models["models"].as_array().unwrap().len(), 3);
        let settings: Value = serde_json::from_str(&files[".codebuddy/settings.json"]).unwrap();
        assert_eq!(settings["model"], "ds/deepseek-chat");
    }

    #[test]
    fn snow_copies_active_profile() {
        let home = Home::new();
        home.put(".snow/active-profile.json", "{\"activeProfile\":\"work\"}");
        home.put(
            ".snow/profiles/work.json",
            "{\"snowcfg\":{\"baseUrl\":\"https://x\",\"oauth\":{\"t\":1},\"language\":\"zh\"},\"mcp\":{\"a\":1}}",
        );
        let files = home.connect(&SNOW);
        let profile: Value = serde_json::from_str(&files[".snow/profiles/codexplus.json"]).unwrap();
        assert_eq!(
            profile["snowcfg"]["baseUrl"],
            "http://127.0.0.1:57321/gw/snow/v1"
        );
        assert_eq!(profile["snowcfg"]["language"], "zh");
        assert!(profile["snowcfg"].get("oauth").is_none());
        assert_eq!(profile["mcp"]["a"], 1);
        let config: Value = serde_json::from_str(&files[".snow/config.json"]).unwrap();
        assert_eq!(config, profile);
        let active: Value = serde_json::from_str(&files[".snow/active-profile.json"]).unwrap();
        assert_eq!(active["activeProfile"], "codexplus");
        assert!(!files.contains_key(".snow/profiles/work.json"));
    }

    #[test]
    fn zcode_keeps_other_rules() {
        let home = Home::new();
        home.put(
            ".zcode/v2/provider_config.json",
            "{\"schemaVersion\":1,\"config\":{\"providerOrder\":[\"deepseek\"],\"providerConfigRules\":{\"providerRules\":[{\"providerId\":\"deepseek\"}]},\"modelConfigRules\":{\"providerModelRules\":[],\"manualProviderModelRules\":[]}}}",
        );
        let files = home.connect(&ZCODE);
        let value: Value = serde_json::from_str(&files[".zcode/v2/provider_config.json"]).unwrap();
        let config = &value["config"];
        assert_eq!(config["providerOrder"], json!(["deepseek", "codexplus"]));
        let rules = config["providerConfigRules"]["providerRules"]
            .as_array()
            .unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(
            rules[1]["config"]["api"]["baseUrl"],
            "http://127.0.0.1:57321/gw/zcode"
        );
        assert_eq!(
            config["modelConfigRules"]["providerModelRules"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn droid_and_cline_and_qoder() {
        assert_eq!(droid_provider("openai/gpt-5.1"), "openai");
        assert_eq!(droid_provider("o3-mini"), "openai");
        assert_eq!(droid_provider("x/claude-sonnet-4"), "anthropic");
        assert_eq!(
            droid_provider("ds/deepseek-chat"),
            "generic-chat-completion-api"
        );

        let home = Home::new();
        home.put(
            ".factory/settings.json",
            "{\"customModels\":[{\"id\":\"custom:mine\"},{\"id\":\"custom:codexplus/old\"}],\"theme\":\"x\"}",
        );
        let files = home.connect(&DROID);
        let settings: Value = serde_json::from_str(&files[".factory/settings.json"]).unwrap();
        let ids: Vec<&str> = settings["customModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "custom:mine",
                "custom:codexplus/ds/deepseek-chat",
                "custom:codexplus/group/daily"
            ]
        );
        assert_eq!(
            settings["sessionDefaultSettings"]["model"],
            "custom:codexplus/ds/deepseek-chat"
        );

        let files = home.connect(&CLINE);
        let providers: Value =
            serde_json::from_str(&files[".cline/data/settings/providers.json"]).unwrap();
        assert_eq!(providers["lastUsedProvider"], "openai-compatible");
        assert_eq!(
            providers["providers"]["openai-compatible"]["settings"]["baseUrl"],
            "http://127.0.0.1:57321/gw/cline/v1"
        );
        let models: Value =
            serde_json::from_str(&files[".cline/data/settings/models.json"]).unwrap();
        assert_eq!(
            models["providers"]["openai-compatible"]["models"]["ds/deepseek-chat"]["contextWindow"],
            128_000
        );

        let files = home.connect(&QODER_CN);
        let settings: Value = serde_json::from_str(&files[".qoder-cn/settings.json"]).unwrap();
        assert_eq!(settings["model"]["name"], "codexplus/ds/deepseek-chat");
        assert_eq!(
            settings["providers"]["codexplus"]["baseUrl"],
            "http://127.0.0.1:57321/gw/qoder-cn/v1"
        );
    }

    #[test]
    fn civil_date_matches_known_days() {
        assert_eq!(civil_date(0), (1970, 1, 1));
        assert_eq!(civil_date(19_782), (2024, 2, 29));
        assert_eq!(civil_date(20_756), (2026, 10, 30));
    }
}
