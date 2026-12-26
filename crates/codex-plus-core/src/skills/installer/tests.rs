use super::*;
use std::io::Write;

fn manager(root: &Path) -> SkillsManager {
    SkillsManager::new(
        root.join("source"),
        root.join("backups"),
        root.join("state.json"),
        root.join("codex"),
    )
    .with_shared_skills_dir(root.join("shared"))
    .with_agent_dirs(vec![("claude".into(), root.join("claude"))])
}

fn request(info: &InstallerInfo, version: &str, rollback: bool) -> InstallerRequest {
    InstallerRequest {
        id: info.id.clone(),
        root: info.root.clone(),
        revision: info.revision.clone(),
        version: version.into(),
        rollback,
    }
}

#[tokio::test]
async fn installer_gate_rejects_only_the_same_manager_and_skill_until_released() {
    let (temp, first, _, _) = rea_fixture();
    let other = tempfile::tempdir().unwrap();
    let held = InstallerPermit::acquire(&first, REA).unwrap();
    let _different_skill = InstallerPermit::acquire(&first, "docs-lookup").unwrap();
    let _different_root = InstallerPermit::acquire(&manager(other.path()), REA).unwrap();
    let info = first.skill_installer(REA, None).unwrap();
    let error = manager(temp.path())
        .apply_skill_installer(
            request(&info, "1.0.0", true),
            SettingsStore::new(temp.path().join("settings.json")),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("正在执行其他操作"), "{error:#}");
    drop(held);
    assert!(InstallerPermit::acquire(&first, REA).is_ok());
}

fn rea_package(root: &Path, version: &str) -> (PathBuf, PathBuf) {
    let dir = root.join(version).join("node_modules/rea-agents");
    let entry = dir.join("scripts/rea.mjs");
    let skill = dir.join("skills").join(REA);
    fs::create_dir_all(entry.parent().unwrap()).unwrap();
    fs::create_dir_all(&skill).unwrap();
    fs::write(&entry, "// fixture").unwrap();
    fs::write(
        dir.parent().unwrap().join(".package-lock.json"),
        serde_json::json!({"packages": {"node_modules/rea-agents": {
            "version": version,
            "resolved": format!("https://registry.npmjs.org/rea-agents/-/rea-agents-{version}.tgz")
        }}})
        .to_string(),
    )
    .unwrap();
    fs::write(
        dir.join("package.json"),
        serde_json::json!({
            "name": "rea-agents", "version": version, "bin": {"rea": "scripts/rea.mjs"},
            "engines": {"node": "^22.23.4 || ^24.22.1 || >=26.12.1"}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        skill.join(SKILL_MANIFEST_FILE),
        format!("---\nname: {REA}\nmetadata:\n  version: '{version}'\n---\n"),
    )
    .unwrap();
    fs::write(skill.join("guide.txt"), version).unwrap();
    (entry, skill)
}

fn rea_fixture() -> (tempfile::TempDir, SkillsManager, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(temp.path());
    let (old_entry, bundled) = rea_package(temp.path(), "1.0.0");
    copy_dir_all(&bundled, &manager.linked_dir().join(REA)).unwrap();
    let entry = serde_json::to_string(&old_entry).unwrap();
    let node = temp.path().join("node_modules/node");
    fs::create_dir_all(node.join("bin")).unwrap();
    fs::write(
        node.join("package.json"),
        r#"{"name":"node","version":"24.22.2","bin":{"node":"bin/node.exe"}}"#,
    )
    .unwrap();
    fs::write(node.join("bin/node.exe"), "fixture, not an executable").unwrap();
    let command = serde_json::to_string(&node.join("bin/node.exe")).unwrap();
    fs::write(
        manager.codex_home.join("config.toml"),
        format!(
            r#"# keep this comment
[mcp_servers.rea]
command = {command}
args = [{entry}, "mcp", "--offline"]
enabled = false
[mcp_servers.rea.env]
LANG = "fixture"
[mcp_servers.other]
command = "other"
"#
        ),
    )
    .unwrap();
    let (entry, skill) = rea_package(temp.path(), "1.1.0");
    (temp, manager, entry, skill)
}

#[test]
fn legacy_disabled_flag_matches_mcp_list_and_invalidates_installer_preview() {
    let (_temp, manager, _, _) = rea_fixture();
    let config = manager.codex_home.join("config.toml");
    let original = fs::read_to_string(&config).unwrap();
    let mut revisions = Vec::new();
    for disabled in [true, false] {
        let text = original.replace("enabled = false", &format!("disabled = {disabled}"));
        fs::write(&config, &text).unwrap();
        let info = manager.skill_installer(REA, None).unwrap();
        let entries = crate::relay_config::list_context_entries_from_common_config(&text).unwrap();
        let server = entries.mcp_servers.iter().find(|entry| entry.id == "rea").unwrap();
        assert_eq!(info.enabled, !disabled);
        assert_eq!(info.enabled, server.enabled);
        revisions.push(info.revision);
    }
    assert_ne!(revisions[0], revisions[1]);
}

fn scoped_package(root: &Path, version: &str) -> (PathBuf, PathBuf) {
    let modules = root.join(version).join("node_modules");
    let package = modules.join("@sample/docs-server");
    let entry = package.join("dist/server.cjs");
    let skill = package.join("skills/docs-lookup");
    fs::create_dir_all(entry.parent().unwrap()).unwrap();
    fs::create_dir_all(&skill).unwrap();
    fs::write(&entry, "throw Error('fixture must not run')").unwrap();
    fs::write(
        package.join("package.json"),
        serde_json::json!({
            "name": "@sample/docs-server", "bin": "./dist/server.cjs",
            "version": version, "engines": { "node": ">=20" }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        modules.join(".package-lock.json"),
        serde_json::json!({"packages": {"node_modules/@sample/docs-server": {
            "version": version,
            "resolved": format!("https://registry.npmjs.org/@sample/docs-server/-/docs-server-{version}.tgz")
        }}}).to_string(),
    ).unwrap();
    fs::write(
        skill.join(SKILL_MANIFEST_FILE),
        format!("---\nname: docs-lookup\nversion: {version}\n---\n"),
    )
    .unwrap();
    (entry, skill)
}

#[test]
fn npm_legacy_and_current_locks_must_match_the_confirmed_publication() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("node_modules")).unwrap();
    let record = serde_json::json!({
        "version": "1.0.0", "integrity": "sha512-confirmed",
        "resolved": "https://registry.npmjs.org/sample/-/sample-1.0.0.tgz"
    });
    let legacy = serde_json::json!({"lockfileVersion": 1, "dependencies": {"sample": record}});
    fs::write(root.join("package-lock.json"), legacy.to_string()).unwrap();
    node::verify_registry(root, "sample", "1.0.0", Some("sha512-confirmed")).unwrap();
    assert!(node::verify_registry(root, "sample", "1.0.0", Some("sha512-unexpected")).is_err());
    let modern =
        serde_json::json!({"lockfileVersion": 3, "packages": {"node_modules/sample": record}});
    fs::write(
        root.join("node_modules/.package-lock.json"),
        modern.to_string(),
    )
    .unwrap();
    node::verify_registry(root, "sample", "1.0.0", Some("sha512-confirmed")).unwrap();
    fs::write(
        root.join("package-lock.json"),
        legacy
            .to_string()
            .replace("registry.npmjs.org", "private.invalid"),
    )
    .unwrap();
    assert!(node::verify_registry(root, "sample", "1.0.0", None).is_err());
}

#[tokio::test]
async fn scoped_project_switches_only_its_alias_and_requires_a_confirmed_revision() {
    let (temp, manager, _, _) = rea_fixture();
    let settings = SettingsStore::new(temp.path().join("settings.json"));
    let config = manager.codex_home.join("config.toml");
    let (old, bundled) = scoped_package(temp.path(), "2.0.0");
    copy_dir_all(&bundled, &manager.linked_dir().join("docs-lookup")).unwrap();
    let (new, staged) = scoped_package(temp.path(), "2.1.0");
    let (mut doc, rea_entry, _) =
        node_config(&fs::read_to_string(&config).unwrap(), "rea").unwrap();
    let mut server = doc["mcp_servers"]["rea"].clone();
    let args = server["args"].as_array_mut().unwrap();
    args.replace(0, old.to_str().unwrap());
    args.replace(1, "--stdio");
    server["env"]["LANG"] = toml_edit::value("not-for-discovery");
    doc["mcp_servers"]["documentation.local"] = server;
    fs::write(&config, doc.to_string()).unwrap();
    settings
        .update(serde_json::json!({"relayContextConfigContents": doc.to_string()}))
        .unwrap();
    let links = manager.list_skill_installers().unwrap();
    assert_eq!(links.len(), 2);
    assert!(
        !serde_json::to_string(&links)
            .unwrap()
            .contains("not-for-discovery")
    );
    let info = manager.skill_installer("docs-lookup", None).unwrap();
    assert_eq!(info.mcp_id.as_deref(), Some("documentation.local"));
    assert_eq!(info.package, "@sample/docs-server");
    assert_eq!(info.kind, "npm");
    assert!(!info.auto_check);
    assert!(!info.revision.contains("not-for-discovery"));
    assert!(
        info.latest(None)
            .await
            .unwrap_err()
            .to_string()
            .contains("未确认")
    );
    assert!(
        info.latest(Some("stale"))
            .await
            .unwrap_err()
            .to_string()
            .contains("已改变")
    );

    let updated = manager
        .publish_installer(
            &info,
            &request(&info, "2.1.0", false),
            Some(staged),
            Some(new.clone()),
            &settings,
        )
        .unwrap();
    assert_eq!(updated.entry, Some(new.clone()));
    for text in [
        fs::read_to_string(&config).unwrap(),
        settings.load().unwrap().relay_context_config_contents,
    ] {
        let (doc, current, _) = node_config(&text, "documentation.local").unwrap();
        assert_eq!(current, new);
        assert_eq!(
            doc["mcp_servers"]["documentation.local"]["args"][1].as_str(),
            Some("--stdio")
        );
        assert_eq!(node_config(&text, "rea").unwrap().1, rea_entry);
    }
    let restored = manager
        .apply_skill_installer(request(&updated, "2.0.0", true), settings)
        .await
        .unwrap();
    assert_eq!(restored.entry, Some(old));
    assert_eq!(restored.skill_version, "2.0.0");
    assert!(restored.aligned);
}

#[test]
fn aliases_duplicate_mappings_and_non_node_commands_do_not_claim_each_other() {
    let (_temp, manager, _, _) = rea_fixture();
    let config = manager.codex_home.join("config.toml");
    let text = fs::read_to_string(&config)
        .unwrap()
        .replace("mcp_servers.rea", "mcp_servers.custom");
    fs::write(&config, &text).unwrap();
    let info = manager.skill_installer(REA, None).unwrap();
    assert_eq!(info.mcp_id.as_deref(), Some("custom"));
    assert!(info.auto_check);
    let (mut doc, _, _) = node_config(&text, "custom").unwrap();
    doc["mcp_servers"]["also"] = doc["mcp_servers"]["custom"].clone();
    fs::write(&config, doc.to_string()).unwrap();
    let links = manager.list_skill_installers().unwrap();
    assert_eq!(links.len(), 2);
    assert!(
        links
            .iter()
            .all(|link| !link.auto_check && link.issue.is_some())
    );
    assert!(
        manager
            .skill_installer(REA, None)
            .unwrap_err()
            .to_string()
            .contains("多个")
    );
    doc["mcp_servers"]["also"]["command"] = toml_edit::value("npx");
    fs::write(config, doc.to_string()).unwrap();
    assert_eq!(manager.list_skill_installers().unwrap().len(), 1);
}

#[test]
fn rea_requires_public_origin_even_for_the_builtin_entry() {
    let (temp, manager, _, _) = rea_fixture();
    let modules = temp.path().join("1.0.0/node_modules");
    let lock = modules.join(".package-lock.json");
    let public = fs::read_to_string(&lock).unwrap();
    let assert_blocked = || {
        let links = manager.list_skill_installers().unwrap();
        assert_eq!(links.len(), 1);
        assert!(!links[0].auto_check && links[0].issue.is_some());
        assert!(manager.skill_installer(REA, None).is_err());
    };
    fs::write(&lock, public.replace("registry.npmjs.org", "private.invalid")).unwrap();
    assert_blocked();
    fs::write(&lock, "{}").unwrap();
    assert_blocked();
    fs::write(&lock, public).unwrap();
    assert!(manager.skill_installer(REA, None).unwrap().auto_check);
    let manifest = modules.join("rea-agents/package.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    meta["private"] = Value::Bool(true);
    fs::write(&manifest, meta.to_string()).unwrap();
    assert_blocked();
    meta["private"] = Value::Bool(false);
    meta["publishConfig"] = serde_json::json!({"registry": "https://private.invalid"});
    fs::write(&manifest, meta.to_string()).unwrap();
    assert_blocked();
}

#[test]
fn installer_rechecks_other_installed_skills_before_switch_in_both_directions() {
    for rollback in [false, true] {
        let (temp, manager, entry, skill) = rea_fixture();
        let settings = SettingsStore::new(temp.path().join("settings.json"));
        let config = manager.codex_home.join("config.toml");
        let mut info = manager.skill_installer(REA, None).unwrap();
        let (version, source, next) = if rollback {
            info = manager
                .publish_installer(
                    &info,
                    &request(&info, "1.1.0", false),
                    Some(skill),
                    Some(entry),
                    &settings,
                )
                .unwrap();
            ("1.0.0", None, None)
        } else {
            ("1.1.0", Some(skill), Some(entry))
        };
        let bundled = temp
            .path()
            .join(version)
            .join("node_modules/rea-agents/skills/other");
        fs::create_dir_all(&bundled).unwrap();
        fs::write(
            bundled.join(SKILL_MANIFEST_FILE),
            "---\nname: other\nversion: 1.0.0\n---\n",
        )
        .unwrap();
        copy_dir_all(&bundled, &manager.linked_dir().join("other")).unwrap();
        let before = fs::read_to_string(&config).unwrap();
        settings
            .update(serde_json::json!({"relayContextConfigContents": before}))
            .unwrap();
        let snapshot = settings.snapshot_raw_bytes().unwrap();
        let backups = manager.try_list_backups().unwrap().len();
        let error = manager
            .publish_installer(
                &info,
                &request(&info, version, rollback),
                source,
                next,
                &settings,
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("唯一的 MCP"), "{error:#}");
        assert_eq!(fs::read_to_string(&config).unwrap(), before);
        assert_eq!(settings.snapshot_raw_bytes().unwrap(), snapshot);
        assert_eq!(manager.try_list_backups().unwrap().len(), backups);
        assert_eq!(
            manager.skill_installer(REA, None).unwrap().revision,
            info.revision
        );
    }
}

#[cfg(unix)]
#[test]
fn installer_rejects_independent_link_to_a_published_target() {
    let (temp, manager, entry, skill) = rea_fixture();
    let installed = manager.linked_dir().join(REA);
    let independent = temp.path().join("shared").join(REA);
    copy_dir_all(&installed, &independent).unwrap();
    fs::write(independent.join("guide.txt"), "custom").unwrap();
    let info = manager.skill_installer(REA, None).unwrap();
    let config = manager.codex_home.join("config.toml");
    let before = fs::read(&config).unwrap();
    let agent = temp.path().join("claude");
    fs::create_dir_all(&agent).unwrap();
    symlink_dir(&installed, &agent.join(REA)).unwrap();
    let error = manager.skill_installer(REA, None).unwrap_err();
    assert!(format!("{error:#}").contains("独立副本"), "{error:#}");
    let settings = SettingsStore::new(temp.path().join("settings.json"));
    assert!(manager
        .publish_installer(
            &info,
            &request(&info, "1.1.0", false),
            Some(skill),
            Some(entry),
            &settings,
        )
        .is_err());
    assert_eq!(fs::read(&config).unwrap(), before);
    assert_eq!(fs::read_to_string(agent.join(REA).join("guide.txt")).unwrap(), "1.0.0");
    assert!(manager.try_list_backups().unwrap().is_empty());
}

#[tokio::test]
async fn matching_independent_copy_stays_out_of_offline_rollback() {
    let (temp, manager, entry, skill) = rea_fixture();
    let independent = temp.path().join("shared").join(REA);
    copy_dir_all(&skill, &independent).unwrap();
    let identity = skill_path_identity(&independent).unwrap();
    let info = manager.skill_installer(REA, None).unwrap();
    assert_eq!(info.targets.len(), 1);
    let settings = SettingsStore::new(temp.path().join("settings.json"));
    let updated = manager
        .publish_installer(
            &info,
            &request(&info, "1.1.0", false),
            Some(skill),
            Some(entry),
            &settings,
        )
        .unwrap();
    assert_eq!(updated.previous_version.as_deref(), Some("1.0.0"));
    let checked = manager.skill_installer(REA, None).unwrap();
    assert_eq!(checked.targets, info.targets);
    assert_eq!(checked.independent, [independent.clone()]);
    let restored = manager
        .apply_skill_installer(request(&checked, "1.0.0", true), settings)
        .await
        .unwrap();
    assert_eq!(restored.entry, info.entry);
    assert_eq!(restored.targets, info.targets);
    assert_eq!(restored.skill_version, "1.0.0");
    assert_eq!(skill_path_identity(&independent).unwrap(), identity);
    assert_eq!(fs::read_to_string(independent.join("guide.txt")).unwrap(), "1.1.0");
}

#[test]
fn shared_runtime_cannot_switch_only_one_of_two_installed_skills() {
    let (temp, manager, _, _) = rea_fixture();
    let bundled = temp
        .path()
        .join("1.0.0/node_modules/rea-agents/skills/other");
    fs::create_dir_all(&bundled).unwrap();
    fs::write(
        bundled.join(SKILL_MANIFEST_FILE),
        "---\nname: other\nversion: 1.0.0\n---\n",
    )
    .unwrap();
    assert!(manager.skill_installer(REA, None).is_ok());
    copy_dir_all(&bundled, &manager.linked_dir().join("other")).unwrap();
    let links = manager.list_skill_installers().unwrap();
    assert_eq!(links.len(), 2);
    assert!(
        links
            .iter()
            .all(|link| !link.auto_check && link.issue.as_deref().unwrap().contains("多个"))
    );
    assert!(manager.inspect_skill_installer(REA).is_err());
    assert!(manager.inspect_skill_installer("other").is_err());
    assert!(
        manager
            .inspect_skill_installer("unknown")
            .unwrap()
            .is_none()
    );
}

#[test]
fn system_node_discovery_is_local_and_refuses_private_or_unverified_sources() {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(temp.path());
    let (entry, bundled) = scoped_package(temp.path(), "2.0.0");
    copy_dir_all(&bundled, &manager.linked_dir().join("docs-lookup")).unwrap();
    fs::write(
        manager.codex_home.join("config.toml"),
        format!(
            "[mcp_servers.lookup]\ncommand = \"node\"\nargs = [{}]\n",
            serde_json::to_string(&entry).unwrap()
        ),
    )
    .unwrap();
    let info = manager.skill_installer("docs-lookup", None).unwrap();
    assert!(!info.auto_check);
    let lock = temp.path().join("2.0.0/node_modules/.package-lock.json");
    let text = fs::read_to_string(&lock).unwrap();
    for changed in [
        text.replace("registry.npmjs.org", "private.invalid"),
        "{}".into(),
    ] {
        fs::write(&lock, changed).unwrap();
        let links = manager.list_skill_installers().unwrap();
        assert_eq!(links.len(), 1);
        assert!(links[0].issue.is_some() && !links[0].auto_check);
        assert!(manager.skill_installer("docs-lookup", None).is_err());
    }
    fs::write(lock, text).unwrap();
    let meta = temp
        .path()
        .join("2.0.0/node_modules/@sample/docs-server/package.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    value["bin"] = "dist/unregistered.js".into();
    fs::write(meta, value.to_string()).unwrap();
    assert!(
        manager
            .skill_installer("docs-lookup", None)
            .unwrap_err()
            .to_string()
            .contains("入口")
    );
}

#[tokio::test]
async fn rea_update_and_rollback_switch_only_the_selected_skill_and_mcp_entry() {
    let (temp, manager, entry, skill) = rea_fixture();
    let independent = temp.path().join("shared").join(REA);
    let installed = manager.linked_dir().join(REA);
    copy_dir_all(&installed, &independent).unwrap();
    fs::write(independent.join("guide.txt"), "custom").unwrap();
    let config = manager.codex_home.join("config.toml");
    let before = fs::read_to_string(&config).unwrap();
    let settings = SettingsStore::new(temp.path().join("settings.json"));
    settings
        .update(serde_json::json!({"relayContextConfigContents": before}))
        .unwrap();
    assert!(manager.ensure_separate_update(REA, []).is_err());
    assert!(
        manager
            .ensure_separate_update(REA, [installed.as_path()])
            .is_err()
    );
    manager
        .ensure_separate_update(REA, [independent.as_path()])
        .unwrap();
    let info = manager.skill_installer(REA, None).unwrap();
    assert!(info.aligned && !info.enabled);
    assert_eq!(info.targets.len(), 1);
    assert_eq!(info.targets["codex"], installed);
    assert_eq!(info.independent, [independent.clone()]);

    let updated = manager
        .publish_installer(
            &info,
            &request(&info, "1.1.0", false),
            Some(skill),
            Some(entry.clone()),
            &settings,
        )
        .unwrap();
    assert!(updated.aligned && !updated.enabled);
    assert_eq!(updated.version, "1.1.0");
    assert_eq!(updated.skill_version, "1.1.0");
    assert_eq!(updated.previous_version.as_deref(), Some("1.0.0"));
    assert_eq!(
        fs::read_to_string(installed.join("guide.txt")).unwrap(),
        "1.1.0"
    );
    assert_eq!(
        fs::read_to_string(independent.join("guide.txt")).unwrap(),
        "custom"
    );
    let after = fs::read_to_string(&config).unwrap();
    assert!(after.contains("# keep this comment"));
    let (mut doc, actual, enabled) = node_config(&after, "rea").unwrap();
    assert_eq!(actual, entry);
    assert_eq!(
        node_config(
            &settings.load().unwrap().relay_context_config_contents,
            "rea"
        )
        .unwrap()
        .1,
        entry
    );
    assert!(!enabled);
    doc["mcp_servers"]["rea"]["args"]
        .as_array_mut()
        .unwrap()
        .replace(0, info.entry.as_ref().unwrap().to_str().unwrap());
    assert_eq!(
        doc.to_string().parse::<toml::Value>().unwrap(),
        before.parse::<toml::Value>().unwrap()
    );

    let restored = manager
        .clone()
        .apply_skill_installer(request(&updated, "1.0.0", true), settings.clone())
        .await
        .unwrap();
    assert!(restored.aligned && !restored.enabled);
    assert_eq!(restored.entry, info.entry);
    assert_eq!(
        node_config(
            &settings.load().unwrap().relay_context_config_contents,
            "rea"
        )
        .unwrap()
        .1,
        *info.entry.as_ref().unwrap()
    );
    assert_eq!(restored.previous_version.as_deref(), Some("1.1.0"));
    assert_eq!(
        fs::read_to_string(installed.join("guide.txt")).unwrap(),
        "1.0.0"
    );
    assert_eq!(
        fs::read_to_string(independent.join("guide.txt")).unwrap(),
        "custom"
    );
    assert_eq!(
        fs::read_to_string(config)
            .unwrap()
            .parse::<toml::Value>()
            .unwrap(),
        before.parse::<toml::Value>().unwrap()
    );

    let guide = installed.join("guide.txt");
    fs::write(&guide, "local edit").unwrap();
    let edited = manager.skill_installer(REA, None).unwrap();
    assert!(!edited.aligned);
    assert!(edited.previous_version.is_none());
    assert!(
        manager
            .apply_skill_installer(request(&restored, "1.1.0", true), settings)
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(guide).unwrap(), "local edit");
}

#[test]
fn rea_publish_rechecks_local_edits_and_mcp_entry_after_staging() {
    for change_entry in [false, true] {
        let (temp, manager, entry, skill) = rea_fixture();
        let settings = SettingsStore::new(temp.path().join("settings.json"));
        let info = manager.skill_installer(REA, None).unwrap();
        let config = manager.codex_home.join("config.toml");
        let guide = info.targets["codex"].join("guide.txt");
        if change_entry {
            let (mut doc, _, _) =
                node_config(&fs::read_to_string(&config).unwrap(), "rea").unwrap();
            doc["mcp_servers"]["rea"]["args"]
                .as_array_mut()
                .unwrap()
                .replace(0, entry.to_str().unwrap());
            fs::write(&config, doc.to_string()).unwrap();
        } else {
            fs::write(&guide, "local edit").unwrap();
        }
        let prior_config = fs::read(&config).unwrap();
        let prior_guide = fs::read(&guide).unwrap();
        let error = manager
            .publish_installer(
                &info,
                &request(&info, "1.1.0", false),
                Some(skill),
                Some(entry),
                &settings,
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("已改变"), "{error:#}");
        assert!(format!("{error:#}").contains("暂存路径"), "{error:#}");
        assert_eq!(fs::read(config).unwrap(), prior_config);
        assert_eq!(fs::read(guide).unwrap(), prior_guide);
        assert!(manager.try_list_backups().unwrap().is_empty());
    }
}

#[test]
fn rea_missing_backup_and_missing_old_runtime_disable_rollback() {
    let (temp, manager, entry, skill) = rea_fixture();
    let settings = SettingsStore::new(temp.path().join("settings.json"));
    let info = manager.skill_installer(REA, None).unwrap();
    let updated = manager
        .publish_installer(
            &info,
            &request(&info, "1.1.0", false),
            Some(skill),
            Some(entry),
            &settings,
        )
        .unwrap();
    assert!(updated.previous_version.is_some());
    let state = manager.load_state_checked_unlocked().unwrap();
    let key = &state.installer_receipts[REA].backups["codex"].0;
    let backup = manager.resolve_backup(key).unwrap().0;
    for path in [
        backup.join(SKILL_MANIFEST_FILE),
        backup,
        info.entry.unwrap(),
    ] {
        let moved = temp.path().join("moved");
        fs::rename(&path, &moved).unwrap();
        assert!(
            manager
                .skill_installer(REA, None)
                .unwrap()
                .previous_version
                .is_none()
        );
        fs::rename(moved, path).unwrap();
    }
}

#[test]
fn rea_rejects_incompatible_node_and_divergent_saved_configuration_before_publication() {
    let (temp, manager, entry, skill) = rea_fixture();
    let settings = SettingsStore::new(temp.path().join("settings.json"));
    let info = manager.skill_installer(REA, None).unwrap();
    let config = manager.codex_home.join("config.toml");
    let before = fs::read_to_string(&config).unwrap();
    let (mut other, _, _) = node_config(&before, "rea").unwrap();
    other["mcp_servers"]["rea"]["args"]
        .as_array_mut()
        .unwrap()
        .replace(0, entry.to_str().unwrap());
    settings
        .update(serde_json::json!({"relayContextConfigContents": other.to_string()}))
        .unwrap();
    let attempt = || {
        manager
            .publish_installer(
                &info,
                &request(&info, "1.1.0", false),
                Some(skill.clone()),
                Some(entry.clone()),
                &settings,
            )
            .unwrap_err()
    };
    assert!(format!("{:#}", attempt()).contains("生效入口不同"));
    fs::write(
        temp.path().join("node_modules/node/package.json"),
        r#"{"name":"node","version":"25.2.1","bin":{"node":"bin/node.exe"}}"#,
    )
    .unwrap();
    assert!(format!("{:#}", attempt()).contains("25.2.1"));
    assert_eq!(fs::read_to_string(config).unwrap(), before);
    assert!(manager.try_list_backups().unwrap().is_empty());
}

#[test]
fn rea_state_save_failure_restores_config_and_both_original_directories() {
    let (temp, manager, entry, skill) = rea_fixture();
    copy_dir_all(
        &manager.linked_dir().join(REA),
        &temp.path().join("shared").join(REA),
    )
    .unwrap();
    let info = manager.skill_installer(REA, None).unwrap();
    assert_eq!(info.targets.len(), 2);
    let config = manager.codex_home.join("config.toml");
    let before = fs::read(&config).unwrap();
    let settings = SettingsStore::new(temp.path().join("settings.json"));
    settings
        .update(
            serde_json::json!({"relayContextConfigContents": fs::read_to_string(&config).unwrap()}),
        )
        .unwrap();
    let snapshot = settings.snapshot_raw_bytes().unwrap();
    FAIL_SKILL_STATE_SAVE.with(|fail| fail.set(true));
    let result = manager.publish_installer(
        &info,
        &request(&info, "1.1.0", false),
        Some(skill),
        Some(entry),
        &settings,
    );
    FAIL_SKILL_STATE_SAVE.with(|fail| fail.set(false));
    let error = result.unwrap_err();
    assert!(
        format!("{error:#}").contains("模拟 Skill 状态写入失败"),
        "{error:#}"
    );
    assert_eq!(fs::read(config).unwrap(), before);
    assert_eq!(settings.snapshot_raw_bytes().unwrap(), snapshot);
    assert_eq!(
        manager.skill_installer(REA, None).unwrap().revision,
        info.revision
    );
    assert!(manager.try_list_backups().unwrap().is_empty());
    assert!(
        manager
            .load_state_checked_unlocked()
            .unwrap()
            .installer_receipts
            .is_empty()
    );
}

fn impeccable_release(dir: &Path, version: &str, engine: &str) {
    let recipe = release(IMPECCABLE).unwrap();
    let (asset, _, _) = engine_asset(recipe).unwrap();
    let bytes = format!("test engine {engine}");
    let checksum = format!("{:x}", Sha256::digest(bytes.as_bytes()));
    let manifest = format!("---\nname: impeccable\nversion: {version}\n---\n");
    let checksums = format!("{engine} other-platform unused\n{engine} {asset} {checksum}\n");
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, text) in [
        (".codex/skills/impeccable/SKILL.md", "other client"),
        (".agents/skills/impeccable/SKILL.md", manifest.as_str()),
        (".agents/skills/impeccable/scripts/VERSION", engine),
        (
            ".agents/skills/impeccable/scripts/engine-checksums.txt",
            checksums.as_str(),
        ),
    ] {
        writer
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    let archive = writer.finish().unwrap().into_inner();
    unpack_release(recipe, &archive, "shared", dir).unwrap();
    let (selected, expected, binary) = engine_info(recipe, dir).unwrap();
    assert_eq!(selected, engine);
    assert_eq!(expected, checksum);
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::write(binary, bytes).unwrap();
}

#[test]
fn release_recipe_selects_the_requested_client_and_platform_engine() {
    let recipe = Release {
        id: "sample-draw",
        package: "@sample/draw",
        repo: "sample/draw",
        archive: "all-clients.zip",
        engine: "draw-tool",
    };
    let (asset, platform, binary) = engine_asset(&recipe).unwrap();
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let sums = format!("1.2.3 {asset} expected-digest\n");
    for (file, data) in [
        (".codex/skills/sample-draw/SKILL.md", "another client"),
        (".claude/skills/impeccable/SKILL.md", "another skill"),
        (
            ".claude/skills/sample-draw/SKILL.md",
            "---\nname: sample-draw\n---\n",
        ),
        (".claude/skills/sample-draw/scripts/VERSION", "1.2.3"),
        (
            ".claude/skills/sample-draw/scripts/engine-checksums.txt",
            sums.as_str(),
        ),
    ] {
        writer
            .start_file(file, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(data.as_bytes()).unwrap();
    }
    let temp = tempfile::tempdir().unwrap();
    unpack_release(
        &recipe,
        &writer.finish().unwrap().into_inner(),
        "claude",
        temp.path(),
    )
    .unwrap();
    assert_eq!(
        read_native_skill_name(&temp.path().join(SKILL_MANIFEST_FILE)).unwrap(),
        recipe.id
    );
    let (_, checksum, executable) = engine_info(&recipe, temp.path()).unwrap();
    assert_eq!(checksum, "expected-digest");
    assert_eq!(
        executable,
        temp.path().join("scripts/bin").join(platform).join(binary)
    );
    assert!(asset.starts_with("draw-tool-"));
}

#[tokio::test]
async fn impeccable_release_and_rollback_keep_unified_copies_and_engine_in_sync() {
    let temp = tempfile::tempdir().unwrap();
    let manager = manager(temp.path());
    let settings = SettingsStore::new(temp.path().join("settings.json"));
    let original = temp.path().join("shared").join(IMPECCABLE);
    manager.ensure_separate_update(IMPECCABLE, []).unwrap();
    impeccable_release(&original, "2.0.0", "1.4.0");
    assert!(manager.ensure_separate_update(IMPECCABLE, []).is_err());
    copy_dir_all(&original, &manager.linked_dir().join(IMPECCABLE)).unwrap();
    let revisions = manager
        .local_versions(IMPECCABLE)
        .unwrap()
        .into_iter()
        .map(|v| (v.root, v.revision.unwrap()))
        .collect();
    manager
        .unify_local_versions(IMPECCABLE, "shared", revisions)
        .unwrap();
    let info = manager.skill_installer(IMPECCABLE, None).unwrap();
    assert!(info.aligned);
    assert_eq!(info.root, "shared");
    assert_eq!(info.targets.len(), 3);
    let staged = manager.linked_dir().join(".codex-plus-impeccable-fixture");
    impeccable_release(&staged, "2.1.0", "1.5.0");
    let updated = manager
        .publish_installer(
            &info,
            &request(&info, "2.1.0", false),
            Some(staged),
            None,
            &settings,
        )
        .unwrap();
    let check = |current: &InstallerInfo, version: &str, engine: &str| {
        assert!(current.aligned);
        assert_eq!(current.targets, info.targets);
        assert_eq!(current.version, version);
        assert_eq!(current.engine_version.as_deref(), Some(engine));
        for (root, path) in &current.targets {
            assert_eq!(skill_declared_version(path).as_deref(), Some(version));
            assert_eq!(is_managed_copy(path), root == "codex");
            let (_, _, binary) = engine_info(release(IMPECCABLE).unwrap(), path).unwrap();
            assert_eq!(
                fs::read_to_string(binary).unwrap(),
                format!("test engine {engine}")
            );
        }
        manager
            .ensure_unified_versions_current(
                IMPECCABLE,
                &manager.load_state_checked_unlocked().unwrap(),
            )
            .unwrap();
    };
    check(&updated, "2.1.0", "1.5.0");
    assert_eq!(updated.previous_version.as_deref(), Some("2.0.0"));
    let restored = manager
        .clone()
        .apply_skill_installer(request(&updated, "2.0.0", true), settings)
        .await
        .unwrap();
    check(&restored, "2.0.0", "1.4.0");
    fs::write(restored.targets["codex"].join("notes.txt"), "changed").unwrap();
    assert!(manager.skill_installer(IMPECCABLE, None).is_err());
}
