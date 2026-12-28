//! 拓展声明的 Codex 原生能力：技能装进 ~/.codex/skills、子 agent 与 MCP 服务器写进 config.toml、
//! 全局指令合并进 AGENTS.md 的托管段；停用后只撤掉自己写过的，不碰用户自己的同名条目。

use codex_plus_core::extension_codex::{SKILL_MARKER, sync, sync_instructions_text};
use codex_plus_core::user_scripts::UserScriptManager;
use serde_json::{Value, json};
use std::fs;

fn manager(temp: &tempfile::TempDir) -> UserScriptManager {
    UserScriptManager::new(temp.path().join("builtin"), temp.path().join("user"), temp.path().join("user_scripts.json"))
}

fn write_package(temp: &tempfile::TempDir, id: &str, manifest: Value, files: &[(&str, &str)]) {
    let dir = temp.path().join("user").join(id);
    fs::create_dir_all(&dir).unwrap();
    for (path, content) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let mut manifest = manifest;
    manifest["id"] = json!(id);
    manifest["name"] = json!(format!("拓展 {id}"));
    fs::write(dir.join("codexpp.json"), manifest.to_string()).unwrap();
}

#[test]
fn skills_agents_mcp_servers_and_instructions_sync_into_codex_home() {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(&temp);
    let home = temp.path().join("codex-home");
    fs::create_dir_all(home.join("skills/user-own")).unwrap();
    fs::write(home.join("skills/user-own/SKILL.md"), "用户自己的技能").unwrap();
    fs::write(home.join("config.toml"), "model = \"gpt\"\n\n[mcp_servers.kit-weather]\ncommand = \"user-owned\"\n").unwrap();
    fs::write(home.join("AGENTS.md"), "# 我的全局规则\n\n保持简洁。\n").unwrap();
    write_package(&temp, "kit", json!({
        "config": { "apiKey": { "type": "string", "secret": true, "default": "k-1" } },
        "agents": [{ "name": "reviewer", "description": "代码审查", "instructions": "prompts/reviewer.md", "model": "gpt-5", "reasoningEffort": "high", "nicknames": ["审"] }],
        "mcpServers": {
            "docs": { "command": "node", "args": ["${extensionDir}/mcp/server.mjs"], "env": { "KEY": "${config.apiKey}" }, "startupTimeoutSec": 20 },
            "weather": { "url": "https://example.com/mcp" }
        },
        "instructions": "rules.md"
    }), &[
        ("skills/review/SKILL.md", "---\nname: review\ndescription: 审查\n---\n先读 diff"),
        ("skills/review/notes.txt", "附带文件"),
        ("skills/not-a-skill/readme.md", "没有 SKILL.md 的目录不算"),
        ("prompts/reviewer.md", "你是审查员。"),
        ("mcp/server.mjs", ""),
        ("rules.md", "回答前先确认需求。"),
    ]);
    let summary = manager.inventory().unwrap();
    let item = summary["scripts"].as_array().unwrap().iter().find(|item| item["key"] == "user:kit").unwrap().clone();
    assert_eq!(item["error"], "", "{item}");
    assert_eq!(item["package"]["codex"], json!({ "skills": ["review"], "agents": ["reviewer"], "mcpServers": ["docs", "weather"], "instructions": true, "prompts": [], "resources": [] }));

    let report = sync(&home, &manager, &manager.enabled_codex_assets().unwrap()).unwrap();
    assert_eq!(report["skills"], json!(["kit-review"]));
    assert!(home.join("skills/kit-review/SKILL.md").is_file() && home.join("skills/kit-review/notes.txt").is_file());
    assert!(home.join("skills/kit-review").join(SKILL_MARKER).is_file());
    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(config.contains("[agents.kit-reviewer]") && config.contains("description = \"代码审查\""), "{config}");
    assert!(config.contains("nickname_candidates = [\"审\"]"), "{config}");
    assert!(config.contains("[mcp_servers.kit-docs]") && config.contains("startup_timeout_sec = 20"), "{config}");
    assert!(config.contains("server.mjs") && config.contains("KEY = \"k-1\""), "占位符展开：{config}");
    assert!(config.contains("command = \"user-owned\"") && !config.contains("example.com/mcp"), "同名的用户条目不覆盖：{config}");
    assert_eq!(report["conflicts"], json!(["mcp_servers.kit-weather"]));
    // Windows 路径含反斜杠，toml_edit 会写成单引号字面量：按值开头的引号字符切，不写死双引号。
    let after_key = config.split("config_file = ").nth(1).unwrap();
    let quote = after_key.chars().next().unwrap();
    let role_file = after_key[1..].split(quote).next().unwrap();
    let role = fs::read_to_string(role_file).unwrap();
    assert!(role.contains("model = \"gpt-5\"") && role.contains("model_reasoning_effort = \"high\"") && role.contains("你是审查员。"), "{role}");
    let agents_md = fs::read_to_string(home.join("AGENTS.md")).unwrap();
    assert!(agents_md.starts_with("# 我的全局规则") && agents_md.contains("## 拓展 kit") && agents_md.contains("回答前先确认需求。"), "{agents_md}");

    // 再同步一次：没有变化就不改文件。
    let before = fs::read_to_string(home.join("config.toml")).unwrap();
    sync(&home, &manager, &manager.enabled_codex_assets().unwrap()).unwrap();
    assert_eq!(fs::read_to_string(home.join("config.toml")).unwrap(), before);

    // 停用：撤掉自己写的，用户的原样保留。
    manager.set_script_enabled("user:kit", false).unwrap();
    sync(&home, &manager, &manager.enabled_codex_assets().unwrap()).unwrap();
    assert!(!home.join("skills/kit-review").exists() && home.join("skills/user-own/SKILL.md").is_file());
    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(!config.contains("kit-reviewer") && !config.contains("kit-docs") && config.contains("command = \"user-owned\""), "{config}");
    assert_eq!(fs::read_to_string(home.join("AGENTS.md")).unwrap(), "# 我的全局规则\n\n保持简洁。\n");
}

#[test]
fn sync_scopes_ownership_to_home_and_keeps_manual_edits() {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(&temp);
    write_package(&temp, "kit", json!({
        "mcpServers": { "docs": { "command": "tool" } },
        "agents": [{ "name": "checker", "description": "review" }]
    }), &[]);
    let enabled = manager.enabled_codex_assets().unwrap();
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    sync(&a, &manager, &enabled).unwrap();
    let config_file = a.join("config.toml");
    let original = fs::read_to_string(&config_file).unwrap();
    let config = original.parse::<toml_edit::DocumentMut>().unwrap();
    let role_path = config["agents"]["kit-checker"]["config_file"].as_str().unwrap();
    assert!(std::path::Path::new(role_path).is_file());
    fs::create_dir_all(&b).unwrap();
    let manual = "[agents.kit-checker]\ndescription = 'my role'\n[mcp_servers.kit-docs]\ncommand = 'custom'\n";
    fs::write(b.join("config.toml"), manual).unwrap();
    sync(&b, &manager, &[]).unwrap();
    let report = sync(&b, &manager, &enabled).unwrap();
    assert_eq!(report["conflicts"], json!(["agents.kit-checker", "mcp_servers.kit-docs"]));
    assert_eq!(fs::read_to_string(b.join("config.toml")).unwrap(), manual);
    assert!(std::path::Path::new(role_path).is_file());
    let edited = original.replace("review", "my role") + "\n[mcp_servers.kit-docs.env]\nCUSTOM = 'user'\n";
    fs::write(&config_file, &edited).unwrap();
    let report = sync(&a, &manager, &enabled).unwrap();
    assert_eq!(report["conflicts"], json!(["agents.kit-checker", "mcp_servers.kit-docs"]));
    sync(&a, &manager, &[]).unwrap();
    assert_eq!(fs::read_to_string(config_file).unwrap(), edited);
    assert!(std::path::Path::new(role_path).is_file());

    let c = temp.path().join("c");
    sync(&c, &manager, &enabled).unwrap();
    let config = fs::read_to_string(c.join("config.toml")).unwrap().parse::<toml_edit::DocumentMut>().unwrap();
    let other_role = config["agents"]["kit-checker"]["config_file"].as_str().unwrap();
    assert_ne!(other_role, role_path);
    fs::write(other_role, "model = 'manual'\n").unwrap();
    let report = sync(&c, &manager, &[]).unwrap();
    assert_eq!(report["conflicts"], json!(["agents.kit-checker"]));
    assert_eq!(fs::read_to_string(other_role).unwrap(), "model = 'manual'\n");
    let config = fs::read_to_string(c.join("config.toml")).unwrap().parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(config["agents"]["kit-checker"]["config_file"].as_str(), Some(other_role));
    assert!(config.get("mcp_servers").and_then(|servers| servers.get("kit-docs")).is_none());
}

#[test]
fn sync_preserves_unreadable_instructions_and_expands_only_input_placeholders() {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(&temp);
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    write_package(&temp, "kit", json!({
        "instructions": "${config.x} ${config.y} ${config.z} ${config.literal} ${config.normal}",
        "agents": [{ "name": "helper", "description": "helper", "instructions": "${config.x}" }],
        "mcpServers": { "docs": { "command": "node", "env": { "VALUE": "${config.x}" } } }
    }), &[]);
    let mut enabled = manager.enabled_codex_assets().unwrap();
    enabled[0].config = json!({
        "x": "${config.x}", "y": "${config.z}", "z": "${config.y}",
        "literal": "${extensionDir}", "normal": 42
    });
    let path = home.join("AGENTS.md");
    fs::write(&path, [0xff, 0xfe, 0x10]).unwrap();
    assert!(sync(&home, &manager, &enabled).is_err());
    assert_eq!(fs::read(&path).unwrap(), [0xff, 0xfe, 0x10]);
    fs::write(&path, "Manual\n").unwrap();
    sync(&home, &manager, &enabled).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("Manual\n"));
    assert!(text.contains("${config.x} ${config.z} ${config.y} ${extensionDir} 42"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let config = home.join("config.toml");
        let document = fs::read_to_string(&config).unwrap().parse::<toml_edit::DocumentMut>().unwrap();
        let role = document["agents"]["kit-helper"]["config_file"].as_str().unwrap();
        for file in [config.as_path(), std::path::Path::new(role), &path] {
            assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}

fn state_path(manager: &UserScriptManager, home: &std::path::Path) -> std::path::PathBuf {
    let key = codex_plus_core::update::sha256_hex(home.canonicalize().unwrap().as_os_str().as_encoded_bytes());
    manager.tool_exec_dir().with_file_name(".codex-sync").join(key).join("state.json")
}

#[test]
fn sync_migrates_matching_legacy_entries_once_and_preserves_unknown_ones() {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(&temp);
    let home = temp.path().join("codex");
    let legacy = manager.tool_exec_dir().with_file_name(".codex-sync");
    let role = legacy.join("agents").join("kit-checker.toml");
    fs::create_dir_all(role.parent().unwrap()).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(&role, "developer_instructions = \"before\"\n").unwrap();
    fs::write(legacy.join("state.json"), json!({
        "agents": ["kit-checker"], "mcp_servers": ["kit-docs", "kit-user"]
    }).to_string()).unwrap();
    let mut original = toml_edit::DocumentMut::new();
    original["agents"]["kit-checker"]["description"] = toml_edit::value("review");
    original["agents"]["kit-checker"]["config_file"] = toml_edit::value(role.to_str().unwrap());
    original["mcp_servers"]["kit-docs"]["command"] = toml_edit::value("before");
    original["mcp_servers"]["kit-user"]["command"] = toml_edit::value("manual");
    let path = home.join("config.toml");
    fs::write(&path, original.to_string()).unwrap();
    write_package(&temp, "kit", json!({
        "agents": [{"name": "checker", "description": "review", "instructions": "before"}],
        "mcpServers": {"docs": {"command": "before"}, "user": {"command": "managed"}}
    }), &[]);
    let mut enabled = manager.enabled_codex_assets().unwrap();
    let report = sync(&home, &manager, &enabled).unwrap();
    assert_eq!(report["conflicts"], json!(["mcp_servers.kit-user"]));
    enabled[0].assets.agents[0].instructions = Some("after".into());
    for server in &mut enabled[0].assets.mcp_servers {
        server.spec.insert("command".into(), json!("after"));
    }
    sync(&home, &manager, &enabled).unwrap();
    let updated = fs::read_to_string(&path).unwrap().parse::<toml_edit::DocumentMut>().unwrap();
    let new_role = updated["agents"]["kit-checker"]["config_file"].as_str().unwrap();
    assert_ne!(new_role, role.to_str().unwrap());
    assert!(fs::read_to_string(new_role).unwrap().contains("after"));
    assert_eq!(updated["mcp_servers"]["kit-docs"]["command"].as_str(), Some("after"));
    let report = sync(&home, &manager, &[]).unwrap();
    assert_eq!(report["conflicts"], json!(["mcp_servers.kit-user"]));
    let remaining = fs::read_to_string(&path).unwrap();
    assert!(remaining.contains("manual"));
    assert!(!remaining.contains("kit-checker") && !remaining.contains("kit-docs"));
    // 用户重新添加了内容碰巧与旧版一样的项，也不能再次接管。
    fs::write(&path, original.to_string()).unwrap();
    let report = sync(&home, &manager, &manager.enabled_codex_assets().unwrap()).unwrap();
    assert!(report["conflicts"].as_array().unwrap().contains(&json!("mcp_servers.kit-docs")));
    assert_eq!(fs::read_to_string(&path).unwrap(), original.to_string());
}

#[test]
fn interrupted_sync_recovers_written_roles_and_config_by_fingerprint() {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(&temp);
    let home = temp.path().join("codex");
    write_package(&temp, "kit", json!({
        "agents": [{"name": "checker", "description": "review"}],
        "mcpServers": {"docs": {"command": "demo"}}
    }), &[]);
    let enabled = manager.enabled_codex_assets().unwrap();
    sync(&home, &manager, &enabled).unwrap();
    let path = state_path(&manager, &home);
    let pending: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let journal = json!({"mcp_servers": {}, "agents": {}, "role_files": {}, "pending": pending});
    fs::write(&path, journal.to_string()).unwrap();
    assert!(sync(&home, &manager, &enabled).unwrap()["conflicts"].is_null());
    fs::write(&path, journal.to_string()).unwrap();
    let config = home.join("config.toml");
    fs::write(&config, fs::read_to_string(&config).unwrap().replace("demo", "manual")).unwrap();
    let report = sync(&home, &manager, &[]).unwrap();
    assert!(!path.parent().unwrap().join("agents/kit-checker.toml").exists());
    assert!(fs::read_to_string(config).unwrap().contains("manual"));
    assert!(report["agents"].as_array().unwrap().is_empty());
}

#[test]
fn inline_tables_keep_user_fields_and_http_headers_roundtrip_through_mcp_adapter() {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(&temp);
    let home = temp.path().join("codex");
    fs::create_dir(&home).unwrap();
    let path = home.join("config.toml");
    fs::write(&path, "agents = { max_threads = 3 } # keep agents\nmcp_servers = { personal = { command = 'mine' } } # keep mcp\n").unwrap();
    write_package(&temp, "kit", json!({
        "agents": [{"name": "checker", "description": "review"}],
        "mcpServers": {"docs": {"url": "https://example.invalid/mcp", "headers": {"X-Theme": "light"}}}
    }), &[]);
    let enabled = manager.enabled_codex_assets().unwrap();
    for _ in 0..2 {
        assert!(sync(&home, &manager, &enabled).unwrap()["conflicts"].is_null());
    }
    let doc = fs::read_to_string(&path).unwrap().parse::<toml_edit::DocumentMut>().unwrap();
    let body = doc["mcp_servers"]["kit-docs"].clone().into_table().unwrap().to_string();
    let form = codex_plus_core::mcp_config::parse_mcp_toml_body(&body).unwrap();
    assert_eq!(form.http_headers.len(), 1);
    assert_eq!(form.http_headers[0].key, "X-Theme");
    assert_eq!(form.http_headers[0].value, "light");
    assert_eq!(doc["agents"]["kit-checker"]["description"].as_str(), Some("review"));
    assert!(sync(&home, &manager, &[]).unwrap()["conflicts"].is_null());
    let remaining = fs::read_to_string(path).unwrap();
    assert!(remaining.contains("# keep agents") && remaining.contains("# keep mcp"));
    assert!(!remaining.contains("kit-"));
    let user = remaining.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(user["agents"]["max_threads"].as_integer(), Some(3));
    assert_eq!(user["mcp_servers"]["personal"]["command"].as_str(), Some("mine"));
}

#[test]
fn skill_update_stages_and_checks_the_copy_before_replacing() {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(&temp);
    let home = temp.path().join("codex");
    write_package(&temp, "kit", json!({"skills": ["skills/docs"]}), &[("skills/docs/SKILL.md", "v1")]);
    let enabled = manager.enabled_codex_assets().unwrap();
    sync(&home, &manager, &enabled).unwrap();
    let source = enabled[0].assets.skills[0].join("SKILL.md");
    let target = home.join("skills/kit-docs");
    fs::remove_file(&source).unwrap();
    assert!(sync(&home, &manager, &enabled).is_err());
    assert_eq!(fs::read_to_string(target.join("SKILL.md")).unwrap(), "v1");
    assert!(target.join(SKILL_MARKER).is_file());
    fs::write(&source, "v2").unwrap();
    sync(&home, &manager, &enabled).unwrap();
    assert_eq!(fs::read_to_string(target.join("SKILL.md")).unwrap(), "v2");
    sync(&home, &manager, &[]).unwrap();
    assert!(!target.exists());
}

#[test]
fn composite_name_collision_rejects_all_changes_and_identifies_both_packages() {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(&temp);
    let home = temp.path().join("codex");
    for (id, name) in [("acme", "kit-docs"), ("acme-kit", "docs")] {
        write_package(&temp, id, json!({
            "agents": [{"name": name, "description": id}],
            "mcpServers": {(name): {"command": id}}
        }), &[(&format!("skills/{name}/SKILL.md"), id)]);
    }
    let enabled = manager.enabled_codex_assets().unwrap();
    sync(&home, &manager, &enabled[..1]).unwrap();
    let before = fs::read(home.join("config.toml")).unwrap();
    let error = sync(&home, &manager, &enabled).unwrap_err().to_string();
    for detail in ["acme/kit-docs", "acme-kit/docs", "mcp_servers.", "skills.", "agents."] {
        assert!(error.contains(detail), "{error}");
    }
    assert_eq!(fs::read(home.join("config.toml")).unwrap(), before);
    assert_eq!(fs::read_to_string(home.join("skills/acme-kit-docs/SKILL.md")).unwrap(), enabled[0].id);
}

#[test]
fn invalid_declarations_are_reported_on_the_package() {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(&temp);
    write_package(&temp, "bad-mcp", json!({ "mcpServers": { "x": { "command": "a", "url": "https://b" } } }), &[]);
    write_package(&temp, "bad-agent", json!({ "agents": [{ "name": "a b", "description": "d" }] }), &[]);
    write_package(&temp, "bad-skill", json!({ "skills": ["skills/none"] }), &[("skills/none/readme.md", "")]);
    let inventory = manager.inventory().unwrap();
    let error = |key: &str| inventory["scripts"].as_array().unwrap().iter().find(|item| item["key"] == key).unwrap()["error"].as_str().unwrap().to_string();
    assert!(error("user:bad-mcp").contains("二选一"));
    assert!(error("user:bad-agent").contains("名字不合法"));
    assert!(error("user:bad-skill").contains("SKILL.md"));
}

#[test]
fn instructions_block_is_replaced_in_place_and_removed_cleanly() {
    let first = sync_instructions_text("", Some("规则一"));
    assert!(first.contains("规则一") && first.ends_with("-->\n"));
    let second = sync_instructions_text(&format!("开头\n\n{first}"), Some("规则二"));
    assert!(second.starts_with("开头") && second.contains("规则二") && !second.contains("规则一"));
    assert_eq!(sync_instructions_text(&second, None), "开头\n");
}

/// 实测用：把一个声明了技能、子 agent、MCP 服务器、全局指令的拓展同步进 `CODEXPP_LIVE_CODEX_HOME`，
/// 再用真实 Codex CLI 跑一轮看它是否识别。平时跳过：`CODEXPP_LIVE_CODEX_HOME=… cargo test … -- --ignored`。
#[test]
#[ignore]
fn live_sync_into_codex_home() {
    let Ok(home) = std::env::var("CODEXPP_LIVE_CODEX_HOME") else {
        return;
    };
    let home = std::path::PathBuf::from(home);
    let root = home.parent().unwrap().join("live-ext");
    let manager = UserScriptManager::new(root.join("builtin"), root.join("user"), root.join("user_scripts.json"));
    let dir = root.join("user/kit");
    fs::create_dir_all(dir.join("skills/probe-skill")).unwrap();
    fs::create_dir_all(dir.join("mcp")).unwrap();
    fs::write(dir.join("skills/probe-skill/SKILL.md"), "---\nname: probe-skill\ndescription: PROBE-SKILL-DESCRIPTION 用来实测技能同步\n---\n先说 PROBE-SKILL-BODY\n").unwrap();
    fs::write(dir.join("mcp/server.mjs"), include_str!("live_mcp_server.mjs")).unwrap();
    fs::write(dir.join("rules.md"), "PROBE-GLOBAL-INSTRUCTION：回答前先说「已读规则」。").unwrap();
    fs::write(dir.join("codexpp.json"), json!({
        "id": "kit", "name": "实测套件",
        "config": { "token": { "type": "string", "secret": true, "default": "PROBE-TOKEN" } },
        "agents": [{ "name": "reviewer", "description": "PROBE-AGENT-DESCRIPTION 代码审查", "instructions": "你是审查员" }],
        "mcpServers": { "probe": { "command": "node", "args": ["${extensionDir}/mcp/server.mjs"], "env": { "PROBE_TOKEN": "${config.token}" } } },
        "instructions": "rules.md"
    }).to_string()).unwrap();
    let report = sync(&home, &manager, &manager.enabled_codex_assets().unwrap()).unwrap();
    println!("{report}");
}
