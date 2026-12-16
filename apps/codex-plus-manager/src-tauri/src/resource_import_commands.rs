//! 一键深度链接导入（MCP / Skill / Prompt）与分享链接生成命令。
//!
//! 单个入口 `resource_import_request` 按 `action` 分发，与 `config_doctor_commands` 一致：
//! - `loadPending` / `dismissPending` / `confirmPending`
//! - `buildProviderLink` / `buildMcpLink` / `buildSkillLink` / `buildPromptLink`

use codex_plus_core::agent_mcp::{self, McpAgent};
use codex_plus_core::prompt_presets::{self, PromptPresetInput, PromptTargetAgent};
use codex_plus_core::provider_import;
use codex_plus_core::relay_config;
use codex_plus_core::resource_import_link::{
    self, McpImportPayload, PendingResourceImport, PendingResourceImportChanged,
    PromptImportPayload, ResourceImportRequest, SkillImportPayload,
};
use codex_plus_core::settings::SettingsStore;
use codex_plus_core::skills::{self, SkillRepo};
use serde_json::{Value, json};

const VALID_MCP_AGENTS: &[&str] = &["codex", "claude", "grok"];

fn pending_response(pending: Option<PendingResourceImport>) -> Value {
    match pending {
        Some(item) => json!({
            "status": "ok",
            "pending": item.request,
            "fingerprint": item.fingerprint,
        }),
        None => json!({
            "status": "ok",
            "pending": Value::Null,
            "fingerprint": "",
        }),
    }
}

fn read_string(payload: &Value, key: &str) -> Option<String> {
    payload.get(key).and_then(Value::as_str).map(str::to_string)
}

fn read_string_any(payload: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| read_string(payload, key))
}

fn read_string_list(payload: &Value, key: &str) -> Option<Vec<String>> {
    let array = payload.get(key)?.as_array()?;
    let mut items = Vec::with_capacity(array.len());
    for item in array {
        if let Some(text) = item.as_str() {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                items.push(trimmed.to_string());
            }
        }
    }
    Some(items)
}

fn filter_mcp_agents(raw: &[String]) -> Vec<String> {
    let mut selected = Vec::new();
    for item in raw {
        let normalized = item.trim().to_ascii_lowercase();
        if VALID_MCP_AGENTS.contains(&normalized.as_str()) && !selected.contains(&normalized) {
            selected.push(normalized);
        }
    }
    selected
}

fn mcp_agent_label(agent: &str) -> &'static str {
    match agent {
        "codex" => "Codex",
        "claude" => "Claude Code",
        "grok" => "Grok",
        _ => "Agent",
    }
}

fn resolve_mcp_target_agents(payload: &Value, mcp: &McpImportPayload) -> Vec<String> {
    match read_string_list(payload, "agents") {
        Some(explicit) => filter_mcp_agents(&explicit),
        None => filter_mcp_agents(&mcp.target_agents),
    }
}

async fn confirm_mcp(mcp: McpImportPayload, target_agents: Vec<String>) -> Result<Value, String> {
    if mcp.items.is_empty() {
        return Ok(json!({
            "status": "error",
            "message": "待导入的 MCP 列表为空。",
        }));
    }
    if target_agents.is_empty() {
        return Ok(json!({
            "status": "error",
            "message": "请至少选择一个目标 Agent。",
        }));
    }

    let imported_count = mcp.items.len();
    let agents_for_worker = target_agents.clone();
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<()> {
        let _paths = codex_plus_core::management_agents::lock_paths()?;
        let catalog = codex_plus_core::management_agents::list()?;
        for target in &agents_for_worker {
            let agent = catalog.iter().find(|agent| agent.id == target.as_str())
                .ok_or_else(|| anyhow::anyhow!("MCP 目标不存在"))?;
            if let Some(error) = &agent.mcp_error {
                anyhow::bail!("{}：{error}", agent.name);
            }
        }
        if agents_for_worker.iter().any(|agent| agent == "codex") {
            let store = SettingsStore::default();
            let mut settings = store.load()?;
            for item in &mcp.items {
                settings.relay_context_config_contents =
                    relay_config::upsert_context_entry_in_common_config(
                        &settings.relay_context_config_contents,
                        "mcp",
                        &item.id,
                        &item.toml_body,
                    )?;
            }
            store.save(&settings)?;
        }
        for target in ["claude", "grok"] {
            if !agents_for_worker.iter().any(|agent| agent == target) {
                continue;
            }
            let (agent, path, _) = McpAgent::resolve(target)?;
            for item in &mcp.items {
                agent_mcp::save_at(agent, &path, &item.id, Some(&item.toml_body))?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| format!("导入 MCP 后台任务异常：{error}"))?
    .map_err(|error| format!("导入 MCP 失败：{error:#}"))?;

    let agent_labels = target_agents
        .iter()
        .map(|agent| mcp_agent_label(agent))
        .collect::<Vec<_>>()
        .join("、");
    let message = format!("已导入 {imported_count} 个 MCP 服务器到 {agent_labels}。");

    Ok(json!({
        "status": "ok",
        "kind": "mcp",
        "importedCount": imported_count,
        "agents": target_agents,
        "message": message,
    }))
}

async fn confirm_skill(skill: SkillImportPayload) -> Result<Value, String> {
    let repo = SkillRepo {
        owner: skill.owner.clone(),
        name: skill.name.clone(),
        branch: skill.branch.clone(),
        subdir: skill.subdir.clone().unwrap_or_default(),
        enabled: true,
    };
    let normalized_repo =
        skills::normalize_repo(repo).map_err(|error| format!("Skill 仓库参数无效：{error:#}"))?;
    let repo_key = normalized_repo.key();

    let manager = crate::commands::default_skills_manager().map_err(|error| format!("{error:#}"))?;
    let upsert_manager = manager.clone();
    let repo_to_save = normalized_repo.clone();
    tauri::async_runtime::spawn_blocking(move || upsert_manager.upsert_repo(repo_to_save))
        .await
        .map_err(|error| format!("添加 Skill 仓库后台任务异常：{error}"))?
        .map_err(|error| format!("添加 Skill 仓库失败：{error:#}"))?;

    let target_skill_id = skill
        .skill_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let Some(skill_id) = target_skill_id else {
        return Ok(json!({
            "status": "ok",
            "kind": "skill",
            "repo": skill.repo,
            "repoKey": repo_key,
            "skillId": Value::Null,
            "installed": false,
            "message": format!("已添加 Skill 仓库 {}，可在 Skills 页面浏览并安装。", skill.repo),
        }));
    };

    // 仓库源已添加完成；若链接指定了具体 Skill ID，顺带尝试下载并安装。
    // 若因网络波动或本地已存在而未能自动安装，保留已添加的仓库并如实提示用户。
    let install_result: Result<(), String> = async {
        let guard_manager = manager.clone();
        let guard_skill_id = skill_id.clone();
        let guard_repo_key = repo_key.clone();
        let guard = tauri::async_runtime::spawn_blocking(move || {
            guard_manager.capture_download_guard(&guard_skill_id, &guard_repo_key, true)
        })
        .await
        .map_err(|error| format!("检查安装状态异常：{error}"))?
        .map_err(|error| format!("{error:#}"))?;

        let zip = skills::download_repo_zip(&guard.repo)
            .await
            .map_err(|error| format!("{error:#}"))?;

        let install_manager = manager.clone();
        tauri::async_runtime::spawn_blocking(move || {
            install_manager.install_downloaded_zip(&zip, &guard)
        })
        .await
        .map_err(|error| format!("解包安装异常：{error}"))?
        .map_err(|error| format!("{error:#}"))?;

        Ok(())
    }
    .await;

    match install_result {
        Ok(()) => Ok(json!({
            "status": "ok",
            "kind": "skill",
            "repo": skill.repo,
            "repoKey": repo_key,
            "skillId": skill_id,
            "installed": true,
            "message": format!("已添加 Skill 仓库 {} 并安装「{}」。", skill.repo, skill_id),
        })),
        Err(warning) => Ok(json!({
            "status": "ok",
            "kind": "skill",
            "repo": skill.repo,
            "repoKey": repo_key,
            "skillId": skill_id,
            "installed": false,
            "installWarning": warning,
            "message": format!(
                "已添加 Skill 仓库 {}；Skill「{}」未自动安装（{}），可在 Skills 页面查看。",
                skill.repo, skill_id, warning
            ),
        })),
    }
}

async fn confirm_prompt(
    prompt: PromptImportPayload,
    apply_prompt: bool,
    requested_agents: Vec<String>,
) -> Result<Value, String> {
    let outcome = tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<_> {
        let saved = prompt_presets::upsert_preset(PromptPresetInput {
            id: None,
            name: prompt.name,
            description: prompt.description,
            content: prompt.content,
            tags: prompt.tags,
        })?;

        let mut applied_agents = Vec::new();
        let mut applied_labels = Vec::new();
        let mut warnings = Vec::new();

        if apply_prompt && !requested_agents.is_empty() {
            let mut seen = Vec::new();
            for raw in requested_agents {
                let Some(agent) = PromptTargetAgent::from_id(&raw) else {
                    continue;
                };
                if seen.contains(&agent) {
                    continue;
                }
                seen.push(agent);
                match prompt_presets::apply_preset_to_agent(agent, Some(&saved.id)) {
                    Ok(_) => {
                        applied_agents.push(agent.id().to_string());
                        applied_labels.push(agent.label());
                    }
                    Err(error) => {
                        warnings.push(format!("{}：{error:#}", agent.label()));
                    }
                }
            }
        }

        Ok((saved, applied_agents, applied_labels, warnings))
    })
    .await
    .map_err(|error| format!("导入系统提示词后台任务异常：{error}"))?
    .map_err(|error| format!("导入系统提示词失败：{error:#}"))?;

    let (saved, applied_agents, applied_labels, warnings) = outcome;
    let message = if applied_labels.is_empty() && warnings.is_empty() {
        format!("已保存系统提示词预设「{}」。", saved.name)
    } else if warnings.is_empty() {
        format!(
            "已保存系统提示词预设「{}」，并应用到 {}。",
            saved.name,
            applied_labels.join("、")
        )
    } else if applied_labels.is_empty() {
        format!(
            "已保存系统提示词预设「{}」，但应用到目标 Agent 失败（{}）。",
            saved.name,
            warnings.join("；")
        )
    } else {
        format!(
            "已保存系统提示词预设「{}」，已应用到 {}；部分失败（{}）。",
            saved.name,
            applied_labels.join("、"),
            warnings.join("；")
        )
    };

    let mut response = json!({
        "status": "ok",
        "kind": "prompt",
        "presetId": saved.id,
        "presetName": saved.name,
        "appliedAgents": applied_agents,
        "message": message,
    });
    if !warnings.is_empty()
        && let Some(object) = response.as_object_mut()
    {
        object.insert("warnings".to_string(), json!(warnings));
    }
    Ok(response)
}

fn handle_build_provider_link(payload: &Value) -> Result<Value, String> {
    let name = read_string(payload, "name").unwrap_or_default();
    let base_url = read_string_any(payload, &["baseUrl", "base_url"]).unwrap_or_default();
    if name.trim().is_empty() {
        return Err("生成供应商分享链接缺少名称".to_string());
    }
    let trimmed_base_url = base_url.trim();
    if trimmed_base_url.is_empty() {
        return Err("生成供应商分享链接缺少 Base URL".to_string());
    }
    let lower_base = trimmed_base_url.to_ascii_lowercase();
    if !lower_base.starts_with("http://") && !lower_base.starts_with("https://") {
        return Err("Base URL 只支持 http:// 或 https:// 地址".to_string());
    }
    let api_key = read_string_any(payload, &["apiKey", "api_key"]).unwrap_or_default();
    let wire_api = read_string_any(payload, &["wireApi", "wire_api"])
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "responses".to_string());
    let target_pool = payload
        .get("targetPool")
        .or_else(|| payload.get("target_pool"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            read_string(payload, "target")
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("pool"))
        });
    let model = read_string(payload, "model").unwrap_or_default();
    let model_list = read_string_any(payload, &["modelList", "model_list", "models"])
        .or_else(|| read_string_list(payload, "models").map(|items| items.join("\n")))
        .unwrap_or_default();

    let url = provider_import::build_provider_import_url(
        &name,
        trimmed_base_url,
        &api_key,
        &wire_api,
        target_pool,
        &model,
        &model_list,
    );
    Ok(json!({
        "status": "ok",
        "url": url,
    }))
}

fn handle_build_mcp_link(payload: &Value) -> Result<Value, String> {
    let id = read_string(payload, "id").unwrap_or_default();
    let toml_body = read_string_any(payload, &["tomlBody", "toml_body"]).unwrap_or_default();
    let agents = read_string_list(payload, "agents").unwrap_or_default();
    let url = resource_import_link::build_mcp_import_url(&id, &toml_body, &agents)
        .map_err(|error| format!("生成 MCP 导入链接失败：{error:#}"))?;
    Ok(json!({
        "status": "ok",
        "url": url,
    }))
}

fn handle_build_skill_link(payload: &Value) -> Result<Value, String> {
    let mut owner = read_string(payload, "owner").unwrap_or_default();
    let mut name = read_string(payload, "name").unwrap_or_default();
    if (owner.trim().is_empty() || name.trim().is_empty())
        && let Some(repo) = read_string(payload, "repo")
    {
        let stripped = repo
            .trim()
            .strip_prefix("https://github.com/")
            .or_else(|| repo.trim().strip_prefix("http://github.com/"))
            .unwrap_or(repo.trim());
        let stripped = stripped.strip_suffix(".git").unwrap_or(stripped);
        if let Some((repo_owner, repo_name)) = stripped.split_once('/') {
            if owner.trim().is_empty() {
                owner = repo_owner.to_string();
            }
            if name.trim().is_empty() {
                name = repo_name.to_string();
            }
        }
    }
    if owner.trim().is_empty() || name.trim().is_empty() {
        return Err("生成 Skill 导入链接缺少仓库 owner 或名称".to_string());
    }
    let branch = read_string(payload, "branch")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "main".to_string());
    let subdir = read_string(payload, "subdir")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let skill_id = read_string_any(payload, &["skillId", "skill_id", "id"])
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    let url = resource_import_link::build_skill_import_url(
        &owner,
        &name,
        &branch,
        subdir.as_deref(),
        skill_id.as_deref(),
    );
    // 用解析器复验生成的链接，确保仓库名、分支、子目录和 Skill ID 都符合安全约束。
    resource_import_link::parse_resource_import_url(&url)
        .map_err(|error| format!("生成 Skill 导入链接失败：{error:#}"))?;
    Ok(json!({
        "status": "ok",
        "url": url,
    }))
}

fn handle_build_prompt_link(payload: &Value) -> Result<Value, String> {
    let name = read_string(payload, "name").unwrap_or_default();
    let description = read_string(payload, "description").unwrap_or_default();
    let content = read_string(payload, "content").unwrap_or_default();
    let tags = read_string_list(payload, "tags").unwrap_or_default();
    let agents = read_string_list(payload, "agents").unwrap_or_default();

    let url = resource_import_link::build_prompt_import_url(
        &name,
        &description,
        &content,
        &tags,
        &agents,
    );
    // 用解析器复验名称、正文非空与 128 KiB 大小上限，避免生成接收端无法解析的链接。
    resource_import_link::parse_resource_import_url(&url)
        .map_err(|error| format!("生成 Prompt 导入链接失败：{error:#}"))?;
    Ok(json!({
        "status": "ok",
        "url": url,
    }))
}

#[tauri::command]
pub async fn resource_import_request(
    action: String,
    payload: Option<Value>,
) -> Result<Value, String> {
    let payload = payload.unwrap_or(Value::Null);
    match action.as_str() {
        "loadPending" => {
            let pending = tauri::async_runtime::spawn_blocking(
                resource_import_link::load_pending_resource_import_with_fingerprint,
            )
            .await
            .map_err(|error| format!("读取待确认资源导入任务异常：{error}"))?
            .map_err(|error| format!("读取待确认资源导入失败：{error:#}"))?;
            Ok(pending_response(pending))
        }
        "dismissPending" => {
            let fingerprint = read_string(&payload, "fingerprint");
            let remaining = tauri::async_runtime::spawn_blocking(move || {
                resource_import_link::dismiss_pending_resource_import_matching(
                    fingerprint.as_deref(),
                )
            })
            .await
            .map_err(|error| format!("取消资源导入任务异常：{error}"))?
            .map_err(|error| format!("取消资源导入失败：{error:#}"))?;
            Ok(pending_response(remaining))
        }
        "confirmPending" => {
            let fingerprint = read_string(&payload, "fingerprint")
                .map(|value| value.trim().to_string())
                .unwrap_or_default();
            if fingerprint.is_empty() {
                return Ok(json!({
                    "status": "error",
                    "message": "缺少导入确认指纹，请重新打开确认弹窗。",
                }));
            }

            // 预检：对于 MCP 导入，先确认目标 Agent 非空再消费 pending 文件，避免误点丢失待确认请求。
            let preview = tauri::async_runtime::spawn_blocking(
                resource_import_link::load_pending_resource_import_with_fingerprint,
            )
            .await
            .map_err(|error| format!("读取待确认资源导入任务异常：{error}"))?
            .map_err(|error| format!("读取待确认资源导入失败：{error:#}"))?;

            let Some(preview) = preview else {
                return Ok(json!({
                    "status": "error",
                    "message": "没有待确认的资源导入。",
                }));
            };
            if preview.fingerprint != fingerprint {
                return Ok(json!({
                    "status": "error",
                    "message": "导入内容已变化，请重新确认",
                    "changed": true,
                }));
            }
            if let ResourceImportRequest::Mcp(ref mcp) = preview.request {
                if resolve_mcp_target_agents(&payload, mcp).is_empty() {
                    return Ok(json!({
                        "status": "error",
                        "message": "请至少选择一个目标 Agent。",
                    }));
                }
            }

            let fp_for_take = fingerprint.clone();
            let taken = tauri::async_runtime::spawn_blocking(move || {
                resource_import_link::take_pending_resource_import_matching(&fp_for_take)
            })
            .await
            .map_err(|error| format!("确认资源导入任务异常：{error}"))?;

            let request = match taken {
                Ok(Some(request)) => request,
                Ok(None) => {
                    return Ok(json!({
                        "status": "error",
                        "message": "没有待确认的资源导入。",
                    }));
                }
                Err(error)
                    if error
                        .downcast_ref::<PendingResourceImportChanged>()
                        .is_some() =>
                {
                    return Ok(json!({
                        "status": "error",
                        "message": "导入内容已变化，请重新确认",
                        "changed": true,
                    }));
                }
                Err(error) => {
                    return Err(format!("读取待确认资源导入失败：{error:#}"));
                }
            };

            match request {
                ResourceImportRequest::Mcp(mcp) => {
                    let target_agents = resolve_mcp_target_agents(&payload, &mcp);
                    confirm_mcp(mcp, target_agents).await
                }
                ResourceImportRequest::Skill(skill) => confirm_skill(skill).await,
                ResourceImportRequest::Prompt(prompt) => {
                    let apply_prompt = payload
                        .get("applyPrompt")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let requested_agents = read_string_list(&payload, "agents").unwrap_or_default();
                    confirm_prompt(prompt, apply_prompt, requested_agents).await
                }
            }
        }
        "buildProviderLink" => handle_build_provider_link(&payload),
        "buildMcpLink" => handle_build_mcp_link(&payload),
        "buildSkillLink" => handle_build_skill_link(&payload),
        "buildPromptLink" => handle_build_prompt_link(&payload),
        other => Err(format!("未知的资源导入动作：{other}")),
    }
}
