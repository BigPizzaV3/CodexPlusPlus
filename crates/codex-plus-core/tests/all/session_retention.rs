use std::fs;
use std::path::Path;

use codex_plus_core::codex_sqlite::checked_session_db_paths_from_home;
use codex_plus_core::session_retention::{
    MAX_KEEP_LATEST_COUNT, MAX_RETENTION_DAYS, SessionRetentionPolicy,
    disable_enabled_policies_on_rule_change, session_source_rules_match_digest,
    validate_session_retention_policies,
};
use codex_plus_core::session_sources::{
    SessionSourceRule, SessionSourceRuleField::Source, auto_group_key, rule_group_key,
    unknown_group_key,
};
use codex_plus_core::settings::{BackendSettings, SettingsStore};
use serde_json::json;

fn rule(value: &str) -> SessionSourceRule {
    SessionSourceRule {
        field: Source,
        value: value.into(),
        label: "Source".into(),
    }
}

fn policy(group_key: String) -> SessionRetentionPolicy {
    SessionRetentionPolicy {
        group_key,
        enabled: false,
        older_than_days: Some(30),
        keep_latest_count: Some(10),
        include_archived: false,
        approved_rules_digest: None,
    }
}

fn auto_policy() -> SessionRetentionPolicy {
    policy(auto_group_key(Some("cli"), None))
}

#[test]
fn policies_default_off_and_reject_unknown_fields() {
    assert!(
        BackendSettings::default()
            .session_retention_policies
            .is_empty()
    );
    let settings: BackendSettings = serde_json::from_str("{}").unwrap();
    assert!(settings.session_retention_policies.is_empty());
    validate_session_retention_policies(&[], &[]).unwrap();
    let minimal = json!({"groupKey": auto_policy().group_key});
    let disabled: SessionRetentionPolicy = serde_json::from_value(minimal.clone()).unwrap();
    assert!(!disabled.enabled && !disabled.include_archived);
    assert_eq!(disabled.approved_rules_digest, None);
    validate_session_retention_policies(&[disabled], &[]).unwrap();
    let mut extra = minimal;
    extra["olderThanDay"] = json!(1);
    assert!(serde_json::from_value::<SessionRetentionPolicy>(extra).is_err());
}

#[test]
fn validation_requires_valid_bounds_distinct_groups_and_matching_approval() {
    let mut candidate = auto_policy();
    candidate.enabled = true;
    assert!(validate_session_retention_policies(&[candidate.clone()], &[]).is_err());
    candidate.approved_rules_digest = Some(session_source_rules_match_digest(&[]));
    validate_session_retention_policies(&[candidate.clone()], &[]).unwrap();
    let mut duplicate = candidate.clone();
    duplicate.group_key = format!(" {}", duplicate.group_key);
    assert!(validate_session_retention_policies(&[candidate.clone(), duplicate], &[]).is_err());
    for (days, count) in [
        (None, None),
        (Some(0), None),
        (Some(MAX_RETENTION_DAYS + 1), None),
        (None, Some(0)),
        (None, Some(MAX_KEEP_LATEST_COUNT + 1)),
    ] {
        candidate.older_than_days = days;
        candidate.keep_latest_count = count;
        assert!(validate_session_retention_policies(&[candidate.clone()], &[]).is_err());
    }
}

#[test]
fn unknown_or_fabricated_groups_cannot_be_authorized() {
    for key in [
        "not json".into(),
        unknown_group_key(),
        auto_group_key(Some("unknown"), None),
        auto_group_key(Some("{corrupt"), None),
        rule_group_key(Source, "missing"),
    ] {
        assert!(validate_session_retention_policies(&[policy(key)], &[]).is_err());
    }
    for value in ["unknown", " \t", "{corrupt", " [invalid"] {
        let result = validate_session_retention_policies(
            &[policy(rule_group_key(Source, value))],
            &[rule(value)],
        );
        assert!(result.is_err(), "{value:?}");
    }
    validate_session_retention_policies(&[policy(rule_group_key(Source, "cli"))], &[rule("cli")])
        .unwrap();
}

#[test]
fn semantic_digest_and_rule_invalidation_ignore_labels_and_order() {
    let previous = vec![rule("cli"), rule("exec")];
    let mut cosmetic = previous.clone();
    cosmetic.reverse();
    cosmetic[0].label = "Renamed".into();
    let digest = session_source_rules_match_digest(&previous);
    assert_eq!(digest, session_source_rules_match_digest(&cosmetic));
    let mut approved = auto_policy();
    approved.enabled = true;
    approved.approved_rules_digest = Some(digest.clone());
    let mut unchanged = [approved.clone()];
    assert!(
        disable_enabled_policies_on_rule_change(&mut unchanged, &previous, &cosmetic).is_empty()
    );
    assert_eq!(unchanged, [approved.clone()]);
    for next in [
        vec![rule("cli"), rule("exec"), rule("mcp")],
        vec![rule("cli")],
        vec![rule("cli"), rule("review")],
    ] {
        assert_ne!(digest, session_source_rules_match_digest(&next));
        let mut policies = [approved.clone()];
        assert_eq!(
            disable_enabled_policies_on_rule_change(&mut policies, &previous, &next),
            [approved.group_key.clone()]
        );
        assert!(!policies[0].enabled);
        assert!(policies[0].approved_rules_digest.is_none());
    }
}

#[test]
fn only_dedicated_save_can_approve_enable_or_widen() {
    let dir = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(dir.path().join("settings.json"));
    let initial = auto_policy();
    let (_, disabled_revision) = store
        .save_session_retention_policy(initial.clone(), Some("missing"))
        .unwrap();
    let mut enabled = initial.clone();
    enabled.enabled = true;
    enabled.approved_rules_digest = Some(session_source_rules_match_digest(&[]));
    let rejects_generic = |policy: &SessionRetentionPolicy| {
        let mut settings = store.load().unwrap();
        let revision = settings.settings_revision.clone();
        settings.session_retention_policies = vec![policy.clone()];
        assert!(store.save(&settings).is_err());
        assert!(
            store
                .update(json!({"sessionRetentionPolicies": [policy]}))
                .is_err()
        );
        assert_eq!(store.revision().unwrap(), revision);
    };
    rejects_generic(&enabled);
    let mut spoof = initial;
    spoof.approved_rules_digest = enabled.approved_rules_digest.clone();
    rejects_generic(&spoof);
    let mut new_enabled = enabled.clone();
    new_enabled.group_key = auto_group_key(Some("exec"), None);
    rejects_generic(&new_enabled);
    enabled.approved_rules_digest = Some("client-supplied".into());
    assert!(
        store
            .save_session_retention_policy(enabled.clone(), Some("missing"))
            .unwrap_err()
            .to_string()
            .contains("settings_revision_conflict")
    );
    let (committed, revision) = store
        .save_session_retention_policy(enabled, Some(&disabled_revision))
        .unwrap();
    assert_eq!(
        committed[0].approved_rules_digest.as_deref(),
        Some(session_source_rules_match_digest(&[]).as_str())
    );
    store
        .with_revision_lock(|locked_revision, settings| {
            assert_eq!(locked_revision, revision);
            assert_eq!(settings.settings_revision, revision);
            assert_eq!(settings.session_retention_policies, committed);
            Ok(())
        })
        .unwrap();
    for (days, count, archived) in [
        (Some(29), Some(10), false),
        (Some(30), Some(9), false),
        (Some(30), Some(10), true),
        (None, Some(10), false),
    ] {
        let mut widened = committed[0].clone();
        widened.older_than_days = days;
        widened.keep_latest_count = count;
        widened.include_archived = archived;
        rejects_generic(&widened);
    }
    let mut spoof = committed[0].clone();
    spoof.approved_rules_digest = Some("spoofed".into());
    rejects_generic(&spoof);

    let mut disabled = committed[0].clone();
    disabled.enabled = false;
    let saved = store
        .update(json!({"sessionRetentionPolicies": [disabled]}))
        .unwrap();
    assert!(!saved.session_retention_policies[0].enabled);
    assert!(
        saved.session_retention_policies[0]
            .approved_rules_digest
            .is_none()
    );
}

#[test]
fn rule_save_reports_and_removes_enabled_and_disabled_orphans_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(dir.path().join("settings.json"));
    let old = vec![rule("cli"), rule("exec")];
    store
        .save_session_source_rules_and_sync_retention(old.clone(), Some("missing"))
        .unwrap();
    let mut automatic = auto_policy();
    automatic.enabled = true;
    let mut cli = policy(rule_group_key(Source, "cli"));
    cli.enabled = true;
    let exec = policy(rule_group_key(Source, "exec"));
    for candidate in [&automatic, &cli, &exec] {
        store
            .save_session_retention_policy(candidate.clone(), Some(&store.revision().unwrap()))
            .unwrap();
    }
    let mut cosmetic = old.clone();
    cosmetic.reverse();
    cosmetic[0].label = "New label".into();
    let (settings, disabled) = store
        .save_session_source_rules_and_sync_retention(cosmetic.clone(), None)
        .unwrap();
    assert!(disabled.is_empty() && settings.session_retention_policies[0].enabled);
    let next = vec![rule("review")];
    assert!(
        store
            .save_session_source_rules_and_sync_retention(next.clone(), Some("missing"))
            .unwrap_err()
            .to_string()
            .contains("settings_revision_conflict")
    );
    let (settings, disabled) = store
        .save_session_source_rules_and_sync_retention(
            next.clone(),
            Some(&settings.settings_revision),
        )
        .unwrap();
    assert_eq!(
        disabled,
        [automatic.group_key, cli.group_key, exec.group_key]
    );
    let loaded = store.load().unwrap();
    assert_eq!(loaded.session_source_rules, next);
    assert_eq!(loaded.settings_revision, settings.settings_revision);
    assert_eq!(
        loaded.session_retention_policies,
        settings.session_retention_policies
    );
    assert_eq!(loaded.session_retention_policies.len(), 1);
    assert!(!loaded.session_retention_policies[0].enabled);
    assert!(
        loaded.session_retention_policies[0]
            .approved_rules_digest
            .is_none()
    );
}

#[test]
fn both_generic_rule_save_paths_invalidate_existing_authorization() {
    for patch in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path().join("settings.json"));
        let rules = vec![rule("cli")];
        store
            .save_session_source_rules_and_sync_retention(rules, None)
            .unwrap();
        for mut candidate in [auto_policy(), policy(rule_group_key(Source, "cli"))] {
            candidate.enabled = true;
            store
                .save_session_retention_policy(candidate, Some(&store.revision().unwrap()))
                .unwrap();
        }
        let rules = vec![rule("exec")];
        if patch {
            store.update(json!({"sessionSourceRules": rules})).unwrap();
        } else {
            let mut settings = store.load().unwrap();
            settings.session_source_rules = rules;
            store.save(&settings).unwrap();
        }
        let settings = store.load().unwrap();
        assert_eq!(settings.session_source_rules, [rule("exec")]);
        assert_eq!(settings.session_retention_policies, [auto_policy()]);
    }
}

#[test]
fn imported_or_edited_policy_without_matching_backend_receipt_is_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let store = SettingsStore::new(path.clone());
    let mut policy = auto_policy();
    policy.enabled = true;
    policy.approved_rules_digest = Some(session_source_rules_match_digest(&[]));
    fs::write(
        &path,
        json!({"sessionRetentionPolicies": [policy]}).to_string(),
    )
    .unwrap();
    let legacy = store.load().unwrap();
    assert_eq!(legacy.session_retention_policies, [auto_policy()]);
    store.save(&legacy).unwrap();
    store.save_session_retention_policy(policy, Some(&store.revision().unwrap())).unwrap();
    let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(
        store
            .update(json!({"_sessionRetentionApproval": "spoofed"}))
            .is_err()
    );
    raw["sessionRetentionPolicies"][0]["includeArchived"] = json!(true);
    fs::write(&path, raw.to_string()).unwrap();
    store
        .with_revision_lock(|_, settings| {
            assert!(!settings.session_retention_policies[0].enabled);
            assert!(
                settings.session_retention_policies[0]
                    .approved_rules_digest
                    .is_none()
            );
            Ok(())
        })
        .unwrap();
}

fn sqlite(path: &Path, schema: &str) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch(schema)
        .unwrap();
}

#[test]
fn strict_discovery_scans_home_and_configured_sqlite_home() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let home = root.join("home");
    let separate = root.join("separate");
    fs::create_dir_all(home.join("sqlite")).unwrap();
    fs::create_dir(&separate).unwrap();
    let config = format!(
        "sqlite_home = {}",
        toml_edit::Value::from(separate.to_str().unwrap())
    );
    fs::write(home.join("config.toml"), config).unwrap();
    let mut expected = vec![
        home.join("state_5.sqlite"),
        home.join("sqlite/codex-dev.db"),
        separate.join("state_5.sqlite"),
    ];
    for path in &expected {
        sqlite(path, "CREATE TABLE threads(id TEXT)");
    }
    sqlite(
        &home.join("logs_2.sqlite"),
        "CREATE TABLE logs(message TEXT)",
    );
    expected.sort();
    assert_eq!(checked_session_db_paths_from_home(&home).unwrap(), expected);
}

#[test]
fn strict_discovery_rejects_corrupt_databases_and_ambiguous_layouts() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let corrupt = root.join("corrupt");
    fs::create_dir_all(corrupt.join("sqlite")).unwrap();
    sqlite(
        &corrupt.join("state_5.sqlite"),
        "CREATE TABLE threads(id TEXT)",
    );
    fs::write(corrupt.join("sqlite/corrupt.sqlite"), b"not a database").unwrap();
    assert!(
        checked_session_db_paths_from_home(&corrupt)
            .unwrap_err()
            .to_string()
            .contains("probe SQLite schema")
    );

    let ambiguous = root.join("ambiguous");
    fs::create_dir(&ambiguous).unwrap();
    fs::write(ambiguous.join("sqlite"), b"should be a directory").unwrap();
    assert!(checked_session_db_paths_from_home(&ambiguous).is_err());
    assert!(checked_session_db_paths_from_home(&root.join("missing")).is_err());
}
