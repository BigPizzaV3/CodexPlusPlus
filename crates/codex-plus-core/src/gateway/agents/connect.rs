//! 通用 Agent 的接入、断开与漂移检测。
//!
//! - 接入：调规格里的写入函数，把改到的文件落盘；落盘前先存档（每个文件接入前的原文 + 改到的键），
//!   存档放在 `<状态目录>/backups/agent-<id>-before-gateway.json`，只给本人读写。
//! - 断开：按存档把网关改过的键改回去，接入期间 Agent 自己写的其它内容保留。
//! - 漂移：存档还在（Codex++ 认为它接在网关上），但配置文件里已经找不到网关地址。

use std::path::PathBuf;

use crate::gateway::agents::files::{self, AgentStash, FileSet};
use crate::gateway::agents::{AgentSpec, ModelEntry, ModelProvider, Wiring};
use crate::gateway::apply::{ApplyContext, gateway_base_url};
use crate::gateway::drift::Drift;
use crate::gateway::restore as stash;
use crate::gateway::route;
use crate::gateway::store::{AgentBinding, GatewaySettings};
use crate::tools::ToolId;

pub fn stash_path(ctx: &ApplyContext, id: &str) -> PathBuf {
    ctx.backup_root.join(format!("agent-{id}-before-gateway.json"))
}

/// 写配置要用的地址、token 和模型列表（与 Grok / Codex 的合成供应商取法一致）。
pub fn wiring(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    id: &str,
    port: u16,
) -> Wiring {
    // 路由组按 Agent 各自一份（#2972）：只列这个 Agent 的路由组。
    let scoped = gateway.for_agent(&ToolId::Unknown(id.to_string()));
    let gateway: &GatewaySettings = &scoped;
    let default_model = route::binding_default_model(gateway, binding);
    // 一条接线里的每个模型都要问一遍能力，而每问一次都会把成员目录整份重建。把缓存提到循环外面，
    // 一个成员只建一次目录：上游上百个模型时，保存供应商从几十秒降到一次目录构建（#3574）。
    let mut catalogs = crate::gateway::apply::MemberCatalogCache::new(gateway, binding);
    let models = route::binding_exposed_models(gateway, binding)
        .into_iter()
        .filter(|model| !model.is_empty())
        .map(|model| {
            let caps = crate::gateway::apply::model_entry_catalog_caps_cached(
                &mut catalogs,
                gateway,
                binding,
                &model,
            );
            // 裸模型优先取 modelMetadata 的 display_name（缺省回落裸 id），模型组保持组名（#3444 / #3455）。
            let fallback = route::model_display_name(gateway, &model).to_string();
            let display_name = if model.starts_with(crate::gateway::store::GROUP_MODEL_PREFIX) {
                None
            } else {
                route::model_entry_display_name(gateway, binding, &model)
            };
            ModelEntry {
                display_name: display_name.unwrap_or(fallback),
                context_window: route::model_entry_window(gateway, binding, &model)
                    .or(binding.context_window),
                reasoning_levels: route::model_entry_reasoning_levels(gateway, binding, &model),
                input_modalities: caps.input_modalities,
                supports_reasoning: caps.reasoning,
                default_reasoning_level: caps.default_reasoning_level,
                max_output_tokens: caps.max_output_tokens,
                provider: model_provider(gateway, binding, &model),
                id: model,
            }
        })
        .collect();
    let small_model = Some(binding.claude_roles.haiku.trim())
        .filter(|model| !model.is_empty() && !route::is_disabled_group_model(gateway, model))
        .map(str::to_string)
        .unwrap_or_else(|| default_model.clone());
    Wiring {
        agent: id.to_string(),
        root: gateway_base_url(port, &ToolId::Unknown(id.to_string())),
        token: binding.token.clone(),
        default_model,
        small_model,
        models,
    }
}

/// 模型的上游供应商：模型实际只会发给一家时记下它；自动组或跨供应商的模型组返回 None。
fn model_provider(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Option<ModelProvider> {
    let members = route::model_entry_members(gateway, binding, model);
    let (first, _) = members.first()?;
    if members.iter().any(|(relay, _)| relay.id != first.id) {
        return None;
    }
    Some(ModelProvider {
        id: first.id.clone(),
        name: first.name.clone(),
    })
}

/// 把 Agent 的配置指向网关。已经接着时再写一遍（模型列表变了），改到的键追加进原有存档。
pub fn write(
    ctx: &ApplyContext,
    spec: &AgentSpec,
    gateway: &GatewaySettings,
    binding: &AgentBinding,
) -> anyhow::Result<()> {
    // 旧版写错了位置：先把那边还原，再写到现在的位置。
    if config_moved(ctx, spec) {
        restore(ctx, spec)?;
    }
    let wiring = wiring(gateway, binding, spec.id, ctx.port);
    let mut set = FileSet::new();
    (spec.write)(&ctx.agent_env, &wiring, &mut set)?;
    let changes = set.changes()?;
    if changes.is_empty() {
        return Ok(());
    }
    let path = stash_path(ctx, spec.id);
    let mut agent_stash: AgentStash = stash::load_stash(&path).unwrap_or_default();
    for change in &changes {
        agent_stash.record(change)?;
    }
    // 先存档再改配置：存不下就不改。
    stash::save_stash(&path, &agent_stash)?;
    for change in &changes {
        files::write_file(&change.path, change.after.as_deref())?;
    }
    Ok(())
}

/// 旧版把 JetBrains Air 接到了没有程序会读的目录（#4004）：存档里没有现在的配置文件，就是还没挪过来。
/// 只看这一个 Agent，别的 Agent 改到的文件不一定包含 `config_path`。
pub fn config_moved(ctx: &ApplyContext, spec: &AgentSpec) -> bool {
    spec.id == "jetbrains-air"
        && stash::load_stash::<AgentStash>(&stash_path(ctx, spec.id)).is_some_and(|agent_stash| {
            !agent_stash.files.contains_key(&(spec.config_path)(&ctx.agent_env))
        })
}

/// 断开：把网关改过的键改回接入前的值，然后删掉存档。没有存档时什么都不做。
pub fn restore(ctx: &ApplyContext, spec: &AgentSpec) -> anyhow::Result<()> {
    let path = stash_path(ctx, spec.id);
    let Some(agent_stash) = stash::load_stash::<AgentStash>(&path) else {
        return Ok(());
    };
    // 先算出整组还原内容。若 DSH 补丁无法确认边界，不能先还原凭据，留下仍指向网关的补丁。
    let mut updates = Vec::new();
    for (file, record) in &agent_stash.files {
        let current = stash::read_optional(file)?;
        let restored = if matches!(spec.id, "vscode" | "vscode-insiders" | "vscodium")
            && file.file_name().is_some_and(|name| name == "chatLanguageModels.json")
            && record.format == files::FileFormat::Raw
        {
            super::catalog_apps::restore_vscode_models(
                record.stash.before.as_deref(),
                current.as_deref(),
            )?
        } else if matches!(spec.id, "workbuddy" | "workbuddy-ai" | "codebuddy")
            && file.file_name().is_some_and(|name| name == "models.json")
            && matches!(record.format, files::FileFormat::Raw | files::FileFormat::Json)
        {
            super::catalog_tools::restore_buddy_models(&record.stash, current.as_deref())?
        } else if spec.id == "dsh"
            && file.file_name().is_some_and(|name| name == "cordis.patch.yml")
            && record.format == files::FileFormat::Raw
        {
            super::catalog_tools::restore_saved_dsh_patch(file, record, current.as_deref())?
        } else {
            files::restored_text(record, current.as_deref())?
        };
        if restored != current {
            updates.push((file, current, restored));
        }
    }
    for (file, current, _) in &updates {
        anyhow::ensure!(
            stash::read_optional(file)? == *current,
            "断开期间配置已变更，请重新核对后再试"
        );
    }
    for (file, _, restored) in updates {
        files::write_file(file, restored.as_deref())?;
    }
    stash::remove_stash(&path);
    Ok(())
}

/// 配置已被别的工具改走时的断开：不碰 Agent 的文件，只丢掉存档。
pub fn forget(ctx: &ApplyContext, spec: &AgentSpec) {
    stash::remove_stash(&stash_path(ctx, spec.id));
}

/// Codex++ 的记录里它还接在网关上（存档还在）。
pub fn recorded(ctx: &ApplyContext, spec: &AgentSpec) -> bool {
    stash_path(ctx, spec.id).exists()
}

/// 配置文件里还有这个 Agent 的网关地址。
pub fn points_at_gateway(ctx: &ApplyContext, spec: &AgentSpec) -> bool {
    let mut paths: Vec<PathBuf> = stash::load_stash::<AgentStash>(&stash_path(ctx, spec.id))
        .map(|agent_stash| agent_stash.files.into_keys().collect())
        .unwrap_or_default();
    paths.push((spec.config_path)(&ctx.agent_env));
    paths.iter().any(|path| {
        std::fs::read_to_string(path).is_ok_and(|text| mentions_gateway(&text, spec.id))
    })
}

/// 文本里出现了 `/gw/<id>`（后面不能紧跟 id 里的字符，`/gw/qoder` 不算 `/gw/qoder-cn`）。
pub fn mentions_gateway(text: &str, id: &str) -> bool {
    let needle = format!("/gw/{id}");
    text.match_indices(&needle).any(|(index, _)| {
        !text[index + needle.len()..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '-')
    })
}

/// 接着网关、配置里却找不到网关地址：被别的工具改掉了。
pub fn drift(ctx: &ApplyContext, spec: &AgentSpec) -> Option<Drift> {
    if !recorded(ctx, spec) || points_at_gateway(ctx, spec) {
        return None;
    }
    Some(Drift {
        by: None,
        endpoint: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::agents::{Os, spec};
    use crate::gateway::apply::{GroupInput, save_group};
    use crate::gateway::store::{GatewayStore, GroupMember};
    use serde_json::Value;

    fn model_label(value: &Value, agent: &str, model: &str) -> Option<String> {
        match value {
            Value::Object(object) => {
                let row = match agent {
                    "qoder" | "qoder-cn" if object.contains_key("models") => None,
                    "opencode" | "openchamber" | "mimo-code" | "deveco-code"
                    | "command-code" | "minimax-code" | "zcode" | "copilot-jetbrains" => {
                        object.get(model)
                    }
                    _ => {
                        let key = match agent {
                            "droid" | "qoder" | "qoder-cn" => "model",
                            "zed" => "name",
                            "t3code" => "slug",
                            _ => "id",
                        };
                        (object.get(key).and_then(Value::as_str) == Some(model)).then_some(value)
                    }
                };
                if let Some(row) = row {
                    let label = match agent {
                        "droid" | "qoder" | "qoder-cn" => &row["displayName"],
                        "zed" | "ante" => &row["display_name"],
                        "copilot-jetbrains" => &row["modelCapabilities"]["name"],
                        _ => &row["name"],
                    };
                    if agent == "droid" {
                        assert_eq!(row["id"], format!("custom:codexplus/{model}"));
                    }
                    return Some(label.as_str().unwrap().to_string());
                }
                for (key, value) in object {
                    if key == "app_models" {
                        if let Some(label) = model_label(
                            &serde_json::from_str::<Value>(value.as_str().unwrap()).unwrap(),
                            agent,
                            model,
                        ) {
                            return Some(label);
                        }
                    } else if let Some(label) = model_label(value, agent, model) {
                        return Some(label);
                    }
                }
                None
            }
            Value::Array(array) => array.iter().find_map(|value| model_label(value, agent, model)),
            _ => None,
        }
    }

    #[test]
    fn renamed_groups_refresh_client_display_labels_and_keep_route_ids() {
        let display_agents = [
            "opencode",
            "openchamber",
            "mimo-code",
            "deveco-code",
            "pi",
            "omo",
            "prime-agent",
            "stepcode",
            "aside",
            "omp",
            "mothx",
            "crush",
            "command-code",
            "qwen-code",
            "dsh",
            "empryo",
            "minimax-code",
            "droid",
            "cline",
            "qoder",
            "qoder-cn",
            "grok-app",
            "zcode",
            "workbuddy",
            "workbuddy-ai",
            "codebuddy",
            "ante",
            "zed",
            "vscode",
            "vscode-insiders",
            "vscodium",
            "copilot-jetbrains",
            "pencil",
            "raycast",
            "t3code",
            "openclaw",
        ];
        let ids = ["聚合供应商-1", "second"];
        for id in display_agents {
            let spec = spec(id).unwrap();
            let temp = tempfile::tempdir().unwrap();
            let env =
                crate::gateway::agents::AgentEnv::at(&temp.path().join("home")).with_os(Os::Linux);
            let store = GatewayStore::at(temp.path().join("gateway.json"));
            if spec.id == "zcode" {
                let legacy = (spec.config_path)(&env).with_file_name("config.json");
                std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
                std::fs::write(legacy, "{}").unwrap();
            }
            for names in [
                ["6.1 Sol", "工作组"],
                ["日常编码", "备用 Sol"],
                ["Sol again", "另一个组"],
            ] {
                for (id, name) in ids.into_iter().zip(names) {
                    save_group(
                        &store,
                        &GroupInput {
                            id: id.to_string(),
                            name: name.to_string(),
                            members: vec![GroupMember {
                                model: "gpt-6.1-sol".to_string(),
                                weight: 1,
                            }],
                            ..GroupInput::default()
                        },
                    )
                    .unwrap();
                }
                let gateway = store.load().unwrap();
                let wiring = wiring(
                    &gateway,
                    &AgentBinding {
                        model: "group/聚合供应商-1".to_string(),
                        ..AgentBinding::default()
                    },
                    spec.id,
                    57321,
                );
                assert_eq!(wiring.default_model, "group/聚合供应商-1");
                let mut set = FileSet::new();
                (spec.write)(&env, &wiring, &mut set).unwrap();
                let mut labels = Vec::new();
                for change in set.changes().unwrap() {
                    let text = change.after.as_deref().unwrap();
                    let value = match change.format {
                        files::FileFormat::Json | files::FileFormat::Toml => Some(
                            files::content_value(change.format, Some(text)).unwrap(),
                        ),
                        files::FileFormat::Raw
                            if change.path.extension().is_some_and(|ext| ext == "json") =>
                        {
                            Some(files::parse_jsonc(text).unwrap())
                        }
                        files::FileFormat::Yaml | files::FileFormat::Raw => {
                            let lines = text
                                .lines()
                                .map(|line| line.trim_start().trim_start_matches("- "))
                                .collect::<Vec<_>>()
                                .join("\n");
                            for (id, name) in ids.into_iter().zip(names) {
                                let model = format!("group/{id}");
                                let expected = if spec.id == "minimax-code" {
                                    files::yaml_block(
                                        &model,
                                        &serde_json::json!({ "name": name }),
                                    )
                                    .lines()
                                    .map(str::trim_start)
                                    .collect::<Vec<_>>()
                                    .join("\n")
                                } else {
                                    format!(
                                        "id: {}\nname: {}",
                                        serde_json::json!(model),
                                        serde_json::json!(name),
                                    )
                                };
                                // dsh 的条目在 id 和 name 之间还有 input 等字段（#3042 起声明可收图），
                                // 所以只要求 name 出现在同一条目里：id 行之后、下一个 id 行之前。
                                let (id_line, name_line) = expected.split_once('\n').unwrap();
                                let in_same_entry = || {
                                    let mut rows = lines.lines().skip_while(|row| *row != id_line);
                                    rows.next().is_some()
                                        && rows
                                            .take_while(|row| !row.starts_with("id: "))
                                            .any(|row| row == name_line)
                                };
                                if lines.contains(&expected) || (spec.id == "dsh" && in_same_entry()) {
                                    labels.push((model, name.to_string()));
                                }
                            }
                            None
                        }
                        files::FileFormat::Env => None,
                    };
                    if let Some(value) = value {
                        for id in ids {
                            let model = format!("group/{id}");
                            if let Some(label) = model_label(&value, spec.id, &model) {
                                labels.push((model, label));
                            }
                        }
                    }
                    files::write_file(&change.path, change.after.as_deref()).unwrap();
                }
                for (id, name) in ids.into_iter().zip(names) {
                    assert!(
                        labels.contains(&(format!("group/{id}"), name.to_string())),
                        "{} 没有在稳定模型 ID group/{id} 上写入当前显示名 {name}：{labels:?}",
                        spec.id
                    );
                }
            }
        }
    }

    #[test]
    fn gateway_mention_respects_id_boundary() {
        assert!(mentions_gateway("http://127.0.0.1:1/gw/qoder/v1", "qoder"));
        assert!(mentions_gateway("\"http://127.0.0.1:1/gw/qoder\"", "qoder"));
        assert!(!mentions_gateway("http://127.0.0.1:1/gw/qoder-cn/v1", "qoder"));
        assert!(!mentions_gateway("http://127.0.0.1:1/gw/other", "qoder"));
    }

    /// #3574：一条接线只把成员目录建一次，防止百模型保存退回平方级重建。
    #[test]
    fn wiring_builds_each_member_catalog_once() {
        use crate::settings::{RelayProfile, RelayProtocol};
        use serde_json::json;

        let models: Vec<String> = (0..100).map(|index| format!("m{index}")).collect();
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(
            serde_json::from_value(json!({
                "relay": RelayProfile {
                    id: "a".into(),
                    protocol: RelayProtocol::ChatCompletions,
                    base_url: "https://gateway.test/v1".into(),
                    api_key: "sk-test".into(),
                    model: "m0".into(),
                    model_list: models.join("\n"),
                    ..RelayProfile::default()
                }
            }))
            .unwrap(),
        );
        let binding = AgentBinding {
            model: "m0".into(),
            token: crate::gateway::store::new_client_token(&ToolId::Unknown("pi".into())),
            ..AgentBinding::default()
        };

        let before = crate::aggregate_catalog::member_catalog_builds();
        let wired = wiring(&gateway, &binding, "pi", 57321);
        let builds = crate::aggregate_catalog::member_catalog_builds() - before;

        assert_eq!(wired.models.len(), 100, "一条接线要覆盖全部模型");
        assert_eq!(builds, 1, "100 个模型只该建一次成员目录");
    }

    /// 单家供应的模型记下上游供应商；多家共用的裸模型没有单一上游，留空。
    #[test]
    fn wiring_records_single_provider_and_leaves_shared_models_unattributed() {
        use crate::settings::{RelayProfile, RelayProtocol};
        use serde_json::json;

        let mut gateway = GatewaySettings::default();
        for (id, name, models) in [("a", "Provider A", "m1\nm2"), ("b", "Provider B", "m2")] {
            gateway.providers.push(
                serde_json::from_value(json!({
                    "relay": RelayProfile {
                        id: id.into(),
                        name: name.into(),
                        protocol: RelayProtocol::ChatCompletions,
                        base_url: "https://gateway.test/v1".into(),
                        api_key: "sk-test".into(),
                        model: "m1".into(),
                        model_list: models.into(),
                        ..RelayProfile::default()
                    }
                }))
                .unwrap(),
            );
        }
        let binding = AgentBinding {
            model: "m1".into(),
            token: crate::gateway::store::new_client_token(&ToolId::Unknown("pi".into())),
            ..AgentBinding::default()
        };
        let wired = wiring(&gateway, &binding, "pi", 57321);
        let m1 = wired.models.iter().find(|model| model.id == "m1").unwrap();
        assert_eq!(m1.provider.as_ref().map(|p| p.id.as_str()), Some("a"));
        assert_eq!(
            m1.provider.as_ref().map(|p| p.name.as_str()),
            Some("Provider A")
        );
        // m2 两家都有：裸名走自动组，没有单一上游。
        let m2 = wired.models.iter().find(|model| model.id == "m2").unwrap();
        assert!(m2.provider.is_none(), "{:?}", m2.provider);
    }
}
