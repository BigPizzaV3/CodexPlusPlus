use std::ffi::OsString;
use std::fs;
use std::path::Path;

use codex_plus_core::prompt_presets::{
    PROMPT_BLOCK_END, PROMPT_BLOCK_START, PromptPresetInput, PromptTargetAgent,
    apply_preset_to_agent_at, delete_preset_at, extract_managed_block,
    import_agent_prompt_as_preset_at, inspect_agent_status_at, load_store_at, save_store_at,
    strip_managed_block, sync_prompt_block, upsert_preset_at,
};

use crate::common::global_state_lock;

const EXT_BLOCK_START: &str =
    "<!-- codexpp-extensions:start（由 Codex++ 拓展管理，请勿手改这一段） -->";
const EXT_BLOCK_END: &str = "<!-- codexpp-extensions:end -->";

struct EnvVarGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &Path) -> Self {
        let previous = std::env::var_os(key);
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key, previous }
    }

    fn remove(key: &'static str) -> Self {
        let previous = std::env::var_os(key);
        unsafe {
            std::env::remove_var(key);
        }
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn find_backups(file_path: &Path) -> Vec<std::path::PathBuf> {
    let parent = file_path.parent().expect("file parent");
    let stem = file_path
        .file_name()
        .expect("file name")
        .to_string_lossy()
        .into_owned();
    let prefix = format!("{stem}.codex-plus-backup-");
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().starts_with(&prefix))
                .unwrap_or(false)
        })
        .collect()
}

#[test]
fn sync_prompt_block_insert_update_clear_and_idempotency() {
    // 1. 空文本插入托管段
    let inserted = sync_prompt_block("", Some("  用中文回复，先给结论。  \n"));
    assert_eq!(
        inserted,
        format!("{PROMPT_BLOCK_START}\n用中文回复，先给结论。\n{PROMPT_BLOCK_END}\n")
    );
    assert_eq!(
        extract_managed_block(&inserted).as_deref(),
        Some("用中文回复，先给结论。")
    );
    assert_eq!(strip_managed_block(&inserted), "");

    // 2. 幂等：重复写入同一内容字节级一致
    let again = sync_prompt_block(&inserted, Some("用中文回复，先给结论。"));
    assert_eq!(again, inserted);

    // 3. 更新为新内容
    let updated = sync_prompt_block(&inserted, Some("使用 Rust 2024 习惯写法。"));
    assert_eq!(
        updated,
        format!("{PROMPT_BLOCK_START}\n使用 Rust 2024 习惯写法。\n{PROMPT_BLOCK_END}\n")
    );
    assert_eq!(
        extract_managed_block(&updated).as_deref(),
        Some("使用 Rust 2024 习惯写法。")
    );

    // 4. 清空托管段（None 与仅空白字符串等价）
    assert_eq!(sync_prompt_block(&updated, None), "");
    assert_eq!(sync_prompt_block(&updated, Some("   \n\t  ")), "");
}

#[test]
fn sync_prompt_block_preserves_user_content_above_and_below() {
    let existing = format!(
        "# 顶部规则\n\n不要删文件。\n\n{PROMPT_BLOCK_START}\n旧预设内容\n{PROMPT_BLOCK_END}\n\n# 底部规则\n\n保持测试通过。\n"
    );

    assert_eq!(extract_managed_block(&existing).as_deref(), Some("旧预设内容"));
    assert_eq!(
        strip_managed_block(&existing),
        "# 顶部规则\n\n不要删文件。\n\n# 底部规则\n\n保持测试通过。"
    );

    // 替换托管段时，上下两段用户内容均完整保留
    let updated = sync_prompt_block(&existing, Some("新预设内容"));
    assert!(updated.contains("# 顶部规则\n\n不要删文件。"));
    assert!(updated.contains("# 底部规则\n\n保持测试通过。"));
    assert!(!updated.contains("旧预设内容"));
    assert_eq!(extract_managed_block(&updated).as_deref(), Some("新预设内容"));

    // 再次写入同样内容保持幂等
    assert_eq!(sync_prompt_block(&updated, Some("新预设内容")), updated);

    // 清除托管段后只剩上下两段用户内容
    let cleared = sync_prompt_block(&updated, None);
    assert_eq!(
        cleared,
        "# 顶部规则\n\n不要删文件。\n\n# 底部规则\n\n保持测试通过。\n"
    );
    assert!(extract_managed_block(&cleared).is_none());
}

#[test]
fn markdown_examples_and_adjacent_managed_blocks_are_distinguished() {
    let block = format!("{PROMPT_BLOCK_START}\r\n保留示例\r\n{PROMPT_BLOCK_END}\r\n");
    let examples = format!(
        "行内 {PROMPT_BLOCK_START} 和 {PROMPT_BLOCK_END}\r\n````html\r\n```\r\n{block}````\r\n~~~\r\n{block}~~~\r\n    {PROMPT_BLOCK_START}\r\n    {PROMPT_BLOCK_END}\r\n正文  \r\n"
    );
    assert!(extract_managed_block(&examples).is_none());
    let updated = sync_prompt_block(&examples, Some("使用中文"));
    assert_eq!(extract_managed_block(&updated).as_deref(), Some("使用中文"));
    assert_eq!(sync_prompt_block(&updated, None), examples);
    assert_eq!(sync_prompt_block(&format!("{updated}{block}"), None), examples);
    assert_eq!(strip_managed_block(&format!("{block}{block}")), "");
}

#[test]
fn malformed_markers_abort_apply_and_import_without_overwriting_user_text() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("prompt-presets.json");
    let path = dir.path().join("AGENTS.md");
    for text in [
        format!("正文\n{PROMPT_BLOCK_START}\n"),
        format!("正文\n{PROMPT_BLOCK_END}\n"),
        format!("{PROMPT_BLOCK_START}\n{PROMPT_BLOCK_START}\n正文\n{PROMPT_BLOCK_END}\n"),
    ] {
        fs::write(&path, &text).unwrap();
        assert!(apply_preset_to_agent_at(PromptTargetAgent::Codex, &path, &store, None).is_err());
        assert!(import_agent_prompt_as_preset_at(PromptTargetAgent::Codex, &path, &store, None).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert!(!store.exists());
    }
}

#[test]
fn concurrent_preset_writes_keep_every_successful_edit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prompt-presets.json");
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        for index in 0..4 {
            let path = &path;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                upsert_preset_at(path, PromptPresetInput {
                    id: None,
                    name: format!("preset-{index}"),
                    description: String::new(),
                    content: "内容".to_string(),
                    tags: Vec::new(),
                }).unwrap();
            });
        }
    });
    assert_eq!(load_store_at(&path).unwrap().presets.len(), 4);
}

#[test]
fn sync_prompt_block_coexists_with_extensions_block() {
    let ext_section = format!(
        "{EXT_BLOCK_START}\n## Demo Extension\n\nFollow extension rules.\n{EXT_BLOCK_END}"
    );
    let initial = format!("# 用户指令\n\n始终跑测试。\n\n{ext_section}\n");

    // 插入 prompt 托管段不应影响 extensions 托管段
    let with_prompt = sync_prompt_block(&initial, Some("代码评审优先指出现实风险。"));
    assert!(with_prompt.contains(&ext_section));
    assert!(with_prompt.contains("# 用户指令\n\n始终跑测试。"));
    assert_eq!(
        extract_managed_block(&with_prompt).as_deref(),
        Some("代码评审优先指出现实风险。")
    );

    // 更新 prompt 托管段，extensions 托管段完好无损
    let updated = sync_prompt_block(&with_prompt, Some("输出简洁要点。"));
    assert!(updated.contains(&ext_section));
    assert_eq!(
        extract_managed_block(&updated).as_deref(),
        Some("输出简洁要点。")
    );

    // 清除 prompt 托管段，extensions 托管段与用户指令均恢复原样
    let cleared = sync_prompt_block(&updated, None);
    assert_eq!(cleared, initial);
    assert!(cleared.contains(&ext_section));
    assert!(extract_managed_block(&cleared).is_none());
}

#[test]
fn store_crud_never_touches_agent_prompt_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("prompt-presets.json");
    let agent_file = dir.path().join("AGENTS.md");
    let original_agent_text = "# 用户原始指令\n\n不要动我。\n";
    fs::write(&agent_file, original_agent_text).expect("write agent file");

    // 1. 不存在的库返回默认 version=1 的空库
    let initial_store = load_store_at(&store_path).expect("load default store");
    assert_eq!(initial_store.version, 1);
    assert!(initial_store.presets.is_empty());
    assert!(initial_store.active_by_agent.is_empty());

    // 2. 空名称被拒绝
    let blank_err = upsert_preset_at(
        &store_path,
        PromptPresetInput {
            id: None,
            name: "   ".to_string(),
            description: String::new(),
            content: "hello".to_string(),
            tags: Vec::new(),
        },
    )
    .unwrap_err();
    assert!(blank_err.to_string().contains("不能为空"));

    // 3. 新增预设生成 prompt-<uuid> 并归一化字段
    let created = upsert_preset_at(
        &store_path,
        PromptPresetInput {
            id: None,
            name: "  Rust 审查专家  ".to_string(),
            description: "  严格检查所有权与并发安全  ".to_string(),
            content: "审查代码时优先关注内存安全与错误处理。".to_string(),
            tags: vec![
                " rust ".to_string(),
                "".to_string(),
                "review".to_string(),
                "rust".to_string(),
            ],
        },
    )
    .expect("create preset");
    assert!(created.id.starts_with("prompt-"));
    assert_eq!(created.name, "Rust 审查专家");
    assert_eq!(created.description, "严格检查所有权与并发安全");
    assert_eq!(created.tags, vec!["rust".to_string(), "review".to_string()]);
    assert!(created.updated_at_ms > 0);

    // 4. 更新同一 id
    let updated = upsert_preset_at(
        &store_path,
        PromptPresetInput {
            id: Some(created.id.clone()),
            name: "Rust 深度审查".to_string(),
            description: "更新后的说明".to_string(),
            content: "补充检查异步取消安全。".to_string(),
            tags: vec!["rust".to_string()],
        },
    )
    .expect("update preset");
    assert_eq!(updated.id, created.id);
    assert_eq!(updated.name, "Rust 深度审查");

    // 写入 active_by_agent 引用后执行删除，确认引用被清理
    let mut store = load_store_at(&store_path).expect("load store");
    assert_eq!(store.presets.len(), 1);
    store
        .active_by_agent
        .insert("codex".to_string(), created.id.clone());
    save_store_at(&store_path, &store).expect("save store");

    assert!(delete_preset_at(&store_path, &created.id).expect("delete existing"));
    assert!(!delete_preset_at(&store_path, &created.id).expect("delete missing"));

    let after_delete = load_store_at(&store_path).expect("reload store");
    assert!(after_delete.presets.is_empty());
    assert!(after_delete.active_by_agent.is_empty());

    // 全程未改动磁盘上的 Agent 文件，也未产生备份
    assert_eq!(
        fs::read_to_string(&agent_file).expect("read agent file"),
        original_agent_text
    );
    assert!(find_backups(&agent_file).is_empty());
}

#[test]
fn apply_preset_backs_up_existing_file_preserves_user_content_and_clears_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("prompt-presets.json");
    let agent_file = dir.path().join("codex-home").join("AGENTS.md");
    fs::create_dir_all(agent_file.parent().unwrap()).expect("create codex dir");
    let original_user_content = "# 个人规范\n\n提交前务必运行单元测试。\n";
    fs::write(&agent_file, original_user_content).expect("write original AGENTS.md");

    let preset_a = upsert_preset_at(
        &store_path,
        PromptPresetInput {
            id: None,
            name: "中文简洁模式".to_string(),
            description: "中文回复".to_string(),
            content: "所有回复均使用简体中文。".to_string(),
            tags: vec!["zh".to_string()],
        },
    )
    .expect("create preset A");

    let preset_b = upsert_preset_at(
        &store_path,
        PromptPresetInput {
            id: None,
            name: "架构师模式".to_string(),
            description: "先给方案".to_string(),
            content: "改动前先说明模块边界与权衡。".to_string(),
            tags: vec!["arch".to_string()],
        },
    )
    .expect("create preset B");

    // 1. 应用预设 A 到已有文件：创建备份、保留用户内容、追加托管段
    let status_a = apply_preset_to_agent_at(
        PromptTargetAgent::Codex,
        &agent_file,
        &store_path,
        Some(&preset_a.id),
    )
    .expect("apply preset A");
    assert_eq!(status_a.agent, "codex");
    assert!(status_a.file_exists);
    assert!(status_a.has_managed_block);
    assert_eq!(status_a.active_preset_id.as_deref(), Some(preset_a.id.as_str()));
    assert_eq!(
        status_a.managed_content.as_deref(),
        Some("所有回复均使用简体中文。")
    );
    assert!(status_a.user_content_preview.contains("提交前务必运行单元测试。"));
    assert!(status_a.full_content.contains(original_user_content.trim()));

    let backups = find_backups(&agent_file);
    assert_eq!(backups.len(), 1, "修改既有文件前应创建备份");
    assert_eq!(
        fs::read_to_string(&backups[0]).expect("read backup"),
        original_user_content
    );

    // 2. 切换为预设 B：替换托管段、保留用户内容、更新 active_by_agent
    let status_b = apply_preset_to_agent_at(
        PromptTargetAgent::Codex,
        &agent_file,
        &store_path,
        Some(&preset_b.id),
    )
    .expect("apply preset B");
    assert_eq!(status_b.active_preset_id.as_deref(), Some(preset_b.id.as_str()));
    assert_eq!(
        status_b.managed_content.as_deref(),
        Some("改动前先说明模块边界与权衡。")
    );
    assert!(status_b.full_content.contains("# 个人规范"));
    assert!(!status_b.full_content.contains("所有回复均使用简体中文。"));

    // 3. 清除托管段（None）：仅移除托管段，恢复用户原文并清掉 active_by_agent
    let cleared = apply_preset_to_agent_at(
        PromptTargetAgent::Codex,
        &agent_file,
        &store_path,
        None,
    )
    .expect("clear preset");
    assert!(cleared.file_exists);
    assert!(!cleared.has_managed_block);
    assert!(cleared.active_preset_id.is_none());
    assert!(cleared.managed_content.is_none());
    assert_eq!(
        fs::read_to_string(&agent_file).expect("read cleared file"),
        original_user_content
    );
    let store_after_clear = load_store_at(&store_path).expect("load store after clear");
    assert!(!store_after_clear.active_by_agent.contains_key("codex"));
}

#[test]
fn apply_preset_handles_new_file_and_missing_clear_safely() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("prompt-presets.json");
    let missing_file = dir.path().join("nested").join("claude").join("CLAUDE.md");

    // 1. 对不存在的文件执行清除不应创建空文件
    let cleared = apply_preset_to_agent_at(
        PromptTargetAgent::Claude,
        &missing_file,
        &store_path,
        None,
    )
    .expect("clear missing file");
    assert!(!missing_file.exists());
    assert!(!cleared.file_exists);
    assert!(!cleared.has_managed_block);

    // 2. 应用不存在的预设 ID 应报错且不创建文件
    let err = apply_preset_to_agent_at(
        PromptTargetAgent::Claude,
        &missing_file,
        &store_path,
        Some("prompt-does-not-exist"),
    )
    .unwrap_err();
    assert!(err.to_string().contains("未找到"));
    assert!(!missing_file.exists());

    // 3. 对不存在的文件应用有效预设时自动建目录并写入托管段
    let preset = upsert_preset_at(
        &store_path,
        PromptPresetInput {
            id: None,
            name: "Claude 协作".to_string(),
            description: String::new(),
            content: "保持改动聚焦，不做无关重构。".to_string(),
            tags: Vec::new(),
        },
    )
    .expect("upsert preset");

    let applied = apply_preset_to_agent_at(
        PromptTargetAgent::Claude,
        &missing_file,
        &store_path,
        Some(&preset.id),
    )
    .expect("apply to new file");
    assert!(missing_file.is_file());
    assert!(applied.file_exists);
    assert!(applied.has_managed_block);
    assert_eq!(applied.active_preset_id.as_deref(), Some(preset.id.as_str()));
    assert_eq!(applied.user_content_preview, "");
    assert!(find_backups(&missing_file).is_empty(), "新建文件无需备份");

    let store = load_store_at(&store_path).expect("load store");
    let inspected = inspect_agent_status_at(PromptTargetAgent::Claude, &missing_file, &store);
    assert_eq!(inspected, applied);
}

#[test]
fn import_agent_prompt_strips_managed_block_and_preserves_original_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("prompt-presets.json");
    let gemini_file = dir.path().join("GEMINI.md");

    let disk_content = format!(
        "# Gemini 自定义提示词\n\n输出 Markdown 表格。\n\n{PROMPT_BLOCK_START}\n这段托管内容不应被导入。\n{PROMPT_BLOCK_END}\n\n## 补充说明\n\n附带代码示例。\n"
    );
    fs::write(&gemini_file, &disk_content).expect("write GEMINI.md");

    let imported = import_agent_prompt_as_preset_at(
        PromptTargetAgent::Gemini,
        &gemini_file,
        &store_path,
        Some("  从 Gemini 迁移  "),
    )
    .expect("import preset");

    assert!(imported.id.starts_with("prompt-"));
    assert_eq!(imported.name, "从 Gemini 迁移");
    assert_eq!(
        imported.content,
        "# Gemini 自定义提示词\n\n输出 Markdown 表格。\n\n## 补充说明\n\n附带代码示例。"
    );
    assert!(!imported.content.contains(PROMPT_BLOCK_START));
    assert!(!imported.content.contains("这段托管内容不应被导入"));
    assert!(imported.tags.contains(&"gemini".to_string()));
    assert!(imported.tags.contains(&"imported".to_string()));

    // 导入操作不改写磁盘上的原文件
    assert_eq!(
        fs::read_to_string(&gemini_file).expect("read GEMINI.md"),
        disk_content
    );

    // 默认名称回退
    let default_named = import_agent_prompt_as_preset_at(
        PromptTargetAgent::Gemini,
        &gemini_file,
        &store_path,
        None,
    )
    .expect("import with default name");
    assert_eq!(default_named.name, "Gemini CLI 导入预设");

    // 只有托管段的文件没有可导入的用户内容
    let managed_only = dir.path().join("GROK.md");
    fs::write(
        &managed_only,
        format!("{PROMPT_BLOCK_START}\n仅托管段\n{PROMPT_BLOCK_END}\n"),
    )
    .expect("write managed-only file");
    let err = import_agent_prompt_as_preset_at(
        PromptTargetAgent::Grok,
        &managed_only,
        &store_path,
        None,
    )
    .unwrap_err();
    assert!(err.to_string().contains("没有可导入的用户内容"));
}

#[test]
fn target_agent_metadata_serde_and_env_paths() {
    assert_eq!(PromptTargetAgent::ALL.len(), 5);
    for agent in PromptTargetAgent::ALL {
        assert_eq!(PromptTargetAgent::from_id(agent.id()), Some(*agent));
        let encoded = serde_json::to_string(agent).expect("serialize agent");
        assert_eq!(encoded, format!("\"{}\"", agent.id()));
        let decoded: PromptTargetAgent = serde_json::from_str(&encoded).expect("deserialize agent");
        assert_eq!(decoded, *agent);
    }
    // 兼容 openCode 别名反序列化
    let alias: PromptTargetAgent = serde_json::from_str("\"openCode\"").expect("alias openCode");
    assert_eq!(alias, PromptTargetAgent::OpenCode);
    assert_eq!(PromptTargetAgent::from_id("unknown"), None);

    // 验证环境变量覆盖路径解析
    let _lock = global_state_lock();
    let temp = tempfile::tempdir().expect("tempdir");

    let gemini_home = temp.path().join("gemini-root");
    let _gemini_guard = EnvVarGuard::set("GEMINI_CLI_HOME", &gemini_home);
    assert_eq!(
        PromptTargetAgent::Gemini.resolve_path(),
        gemini_home.join(".gemini").join("GEMINI.md")
    );

    let xdg_dir = temp.path().join("xdg-config");
    let _opencode_unset = EnvVarGuard::remove("OPENCODE_CONFIG_DIR");
    let _xdg_guard = EnvVarGuard::set("XDG_CONFIG_HOME", &xdg_dir);
    assert_eq!(
        PromptTargetAgent::OpenCode.resolve_path(),
        xdg_dir.join("opencode").join("AGENTS.md")
    );

    let opencode_dir = temp.path().join("opencode-explicit");
    let _opencode_guard = EnvVarGuard::set("OPENCODE_CONFIG_DIR", &opencode_dir);
    assert_eq!(
        PromptTargetAgent::OpenCode.resolve_path(),
        opencode_dir.join("AGENTS.md")
    );
}

#[test]
fn stale_preset_cannot_overwrite_recreate_delete_or_apply_changed_content() {
    use codex_plus_core::prompt_presets::{
        apply_preset_if_current_at, delete_preset_if_current_at, upsert_preset_if_current_at,
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prompt-presets.json");
    let agent_file = dir.path().join("AGENTS.md");
    let mut input = PromptPresetInput {
        name: "原稿".into(),
        content: "first".into(),
        ..Default::default()
    };
    let old = upsert_preset_at(&path, input.clone()).unwrap();
    input.id = Some(old.id.clone());
    input.name = "改名".into();
    let mut store = load_store_at(&path).unwrap();
    store.presets[0].content = "second".into();
    save_store_at(&path, &store).unwrap();
    let revised = fs::read(&path).unwrap();

    assert!(upsert_preset_if_current_at(&path, input.clone(), Some(&old)).is_err());
    assert!(delete_preset_if_current_at(&path, &old.id, Some(&old)).is_err());
    assert!(apply_preset_if_current_at(
        PromptTargetAgent::Codex, &agent_file, &path, Some(&old.id), Some(&old),
    ).is_err());
    assert!(!agent_file.exists());
    assert_eq!(fs::read(&path).unwrap(), revised);
    assert!(delete_preset_if_current_at(&path, &old.id, Some(&store.presets[0])).unwrap());
    assert!(upsert_preset_if_current_at(&path, input, Some(&old)).is_err());
    assert!(load_store_at(&path).unwrap().presets.is_empty());
}

#[cfg(unix)]
#[test]
fn preset_library_failure_restores_agent_file_including_absent_and_clear() {
    use std::os::unix::fs::PermissionsExt;

    for (existing, clear) in [(false, false), (true, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let path = state.join("prompt-presets.json");
        let file = dir.path().join("AGENTS.md");
        if existing {
            fs::write(&file, "user instructions\r\n").unwrap();
        }
        let preset = upsert_preset_at(&path, PromptPresetInput {
            name: "demo".into(), content: "managed".into(), ..Default::default()
        }).unwrap();
        if clear {
            apply_preset_to_agent_at(PromptTargetAgent::Codex, &file, &path, Some(&preset.id)).unwrap();
        }
        let before = fs::read(&file).ok();
        let library = fs::read(&path).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::File::create_new(state.join("write-probe")).is_ok() {
            // 可绕过目录权限的容器环境不能用这个夹具模拟写失败。
            fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let result = apply_preset_to_agent_at(
            PromptTargetAgent::Codex, &file, &path, (!clear).then_some(preset.id.as_str()),
        );
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read(&file).ok(), before);
        assert_eq!(fs::read(&path).unwrap(), library);
    }
}
