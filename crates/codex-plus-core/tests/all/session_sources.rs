use std::fs;

use codex_plus_core::session_sources::{
    ResolvedSessionSourceGroup, SessionSourceGroupKind, SessionSourceGroupSummary,
    SessionSourceRule, SessionSourceRuleField, auto_group_key, format_source_display,
    resolve_session_source_group, rule_group_key, session_source_rules_revision, unknown_group_key,
    validate_session_source_rules, validate_source_group_key,
};
use codex_plus_core::settings::{BackendSettings, SettingsStore};
use serde_json::{Value, json};

use SessionSourceGroupKind::{Auto, Rule, Unknown};
use SessionSourceRuleField::{Originator, Source};

fn rule(field: SessionSourceRuleField, value: &str, label: &str) -> SessionSourceRule {
    SessionSourceRule {
        field,
        value: value.into(),
        label: label.into(),
    }
}

#[test]
fn automatic_groups_use_the_exact_native_pair() {
    for source in ["cli", "exec", "mcp", "future_client"] {
        let group = resolve_session_source_group(Some(source), Some(" \t"), &[]);
        assert_eq!(group.kind, Auto);
        assert_eq!(group.key, auto_group_key(Some(source), None));
        assert_eq!(group.source.as_deref(), Some(source));
        assert_eq!(group.originator, None);
        assert_eq!(group.label, source);
        assert_eq!(group.source_display.as_deref(), Some(source));
    }

    let exec = resolve_session_source_group(Some("exec"), Some("codex_exec"), &[]);
    let cli = resolve_session_source_group(Some("cli"), Some("codex_exec"), &[]);
    assert_eq!(exec.label, "codex_exec");
    assert_ne!(exec.key, cli.key);
    assert_ne!(exec.key, auto_group_key(Some("exec"), None));

    let raw_source = " Exec \t";
    let raw_originator = " Codex\u{301} ";
    let group = resolve_session_source_group(Some(raw_source), Some(raw_originator), &[]);
    assert_eq!(
        group.key,
        auto_group_key(Some(raw_source), Some(raw_originator))
    );
    assert_eq!(group.label, raw_originator);
    assert_eq!(group.source_display.as_deref(), Some(raw_source));
}

#[test]
fn json_display_keeps_nested_values_and_does_not_replace_identity() {
    for (source, display) in [
        (r#"{"custom":"exec"}"#, "custom: exec"),
        (r#"{"internal":"review"}"#, "internal: review"),
        (r#"{"subagent":"review"}"#, "subagent: review"),
        (
            r#"{"internal":{"job":{"id":"42"}}}"#,
            r#"internal: {"job":{"id":"42"}}"#,
        ),
        (
            r#"{"subagent":{"thread_spawn":{"depth":2}}}"#,
            r#"subagent: {"thread_spawn":{"depth":2}}"#,
        ),
        (
            r#" {"future_type": {"tag": [1,2]}} "#,
            r#"{"future_type":{"tag":[1,2]}}"#,
        ),
    ] {
        let group = resolve_session_source_group(Some(source), None, &[]);
        assert_eq!(group.kind, Auto);
        assert_eq!(group.label, display);
        assert_eq!(group.source_display.as_deref(), Some(display));
        assert_eq!(group.source.as_deref(), Some(source));
        assert_eq!(group.key, auto_group_key(Some(source), None));
    }

    let rules = [rule(Source, "exec", "Native exec")];
    let custom = resolve_session_source_group(Some(r#"{"custom":"exec"}"#), None, &rules);
    assert_eq!(custom.kind, Auto);
    assert_ne!(custom.key, auto_group_key(Some("exec"), None));
    assert_ne!(
        custom.key,
        resolve_session_source_group(Some(r#"{ "custom": "exec" }"#), None, &[]).key
    );
}

#[test]
fn unusable_sources_fall_back_without_becoming_named_groups() {
    for source in [
        None,
        Some(""),
        Some(" \u{3000}"),
        Some("unknown"),
        Some("{broken"),
        Some("["),
    ] {
        let group = resolve_session_source_group(source, None, &[]);
        assert_eq!(group.kind, Unknown);
        assert_eq!(group.key, unknown_group_key());
        assert_eq!(group.label, "");
    }
    for source in ["{}", " [1,2] ", " null ", " {broken", "["] {
        assert_eq!(format_source_display(source), None);
        assert_eq!(
            resolve_session_source_group(Some(source), None, &[]).kind,
            Unknown
        );
        let group = resolve_session_source_group(Some(source), Some("origin"), &[]);
        assert_eq!(group.kind, Auto);
        assert_eq!(group.key, auto_group_key(None, Some("origin")));
        assert_eq!(group.source, None);
        assert_eq!(group.source_display, None);
        assert_eq!(group.label, "origin");
    }
    let group = resolve_session_source_group(Some("unknown"), Some("origin"), &[]);
    assert_eq!(group.kind, Auto);
    assert_eq!(group.key, auto_group_key(Some("unknown"), Some("origin")));
    assert_eq!(group.source.as_deref(), Some("unknown"));
    for source in ["Unknown", " unknown "] {
        assert_eq!(
            resolve_session_source_group(Some(source), None, &[]).kind,
            Auto
        );
    }
}

#[test]
fn exact_rules_prioritize_originator_and_can_name_unusable_source() {
    let rules = [
        rule(Source, "cli", "CLI"),
        rule(Originator, " Codex ", "Origin"),
        rule(Source, "unknown", "Named unknown"),
        rule(Source, "{broken", ""),
    ];
    for source in [Some("cli"), Some("{broken"), None] {
        let group = resolve_session_source_group(source, Some(" Codex "), &rules);
        assert_eq!(group.kind, Rule);
        assert_eq!(group.key, rule_group_key(Originator, " Codex "));
        assert_eq!(group.rule_field, Some(Originator));
        assert_eq!(group.rule_value.as_deref(), Some(" Codex "));
        assert_eq!(group.label, "Origin");
    }
    for (source, label) in [
        ("cli", "CLI"),
        ("unknown", "Named unknown"),
        ("{broken", "{broken"),
    ] {
        let group = resolve_session_source_group(Some(source), Some("Codex"), &rules);
        assert_eq!(group.kind, Rule);
        assert_eq!(group.key, rule_group_key(Source, source));
        assert_eq!(group.label, label);
    }
    for source in [" cli", "CLI", "cli "] {
        assert_eq!(
            resolve_session_source_group(Some(source), None, &rules).kind,
            Auto
        );
    }
    assert_eq!(
        resolve_session_source_group(None, Some(" codex "), &rules).kind,
        Auto
    );
    assert_eq!(
        resolve_session_source_group(None, None, &rules).kind,
        Unknown
    );
}

#[test]
fn group_keys_are_json_tuples_and_reject_invalid_shapes() {
    let raw = " a\"|\\\n:[],\u{0000}来源 ";
    let auto = auto_group_key(Some(raw), None);
    let rule = rule_group_key(Originator, raw);
    assert_eq!(
        serde_json::from_str::<Value>(&auto).unwrap(),
        json!(["auto", raw, null])
    );
    assert_eq!(
        serde_json::from_str::<Value>(&rule).unwrap(),
        json!(["rule", "originator", raw])
    );
    assert_eq!(unknown_group_key(), r#"["unknown"]"#);
    assert_ne!(
        auto_group_key(Some("a|b"), Some("c")),
        auto_group_key(Some("a"), Some("b|c"))
    );
    assert_ne!(
        auto_group_key(Some("null"), None),
        auto_group_key(None, Some("null"))
    );
    for key in [
        auto,
        rule,
        unknown_group_key(),
        auto_group_key(None, Some(raw)),
        rule_group_key(Source, "unknown"),
    ] {
        validate_source_group_key(&key).unwrap();
    }
    for key in [
        "not JSON",
        "null",
        "{}",
        "[]",
        r#"["UNKNOWN"]"#,
        r#"["unknown",null]"#,
        r#"["auto","cli"]"#,
        r#"["auto",null,null]"#,
        r#"["auto"," \t",null]"#,
        r#"["auto","cli",""]"#,
        r#"["auto",3,"codex"]"#,
        r#"["auto",{},"codex"]"#,
        r#"["auto","cli",null,0]"#,
        r#"["rule","Source","cli"]"#,
        r#"["rule","source"," "]"#,
        r#"["rule","source",null]"#,
        r#"["rule","source"]"#,
        r#"["rule","source","cli","label"]"#,
    ] {
        assert!(validate_source_group_key(key).is_err(), "accepted {key}");
    }
}

#[test]
fn rules_validate_exact_pairs_and_revision_includes_labels() {
    let rules = [
        rule(Source, "cli", "Shared"),
        rule(Originator, "cli", "Shared"),
    ];
    validate_session_source_rules(&rules).unwrap();
    validate_session_source_rules(&[rules[0].clone(), rule(Source, " cli ", "Shared")]).unwrap();
    assert!(
        validate_session_source_rules(&[rules[0].clone(), rule(Source, "cli", "Other")]).is_err()
    );
    assert!(validate_session_source_rules(&[rule(Source, "\t\u{3000}", "")]).is_err());

    let revision = session_source_rules_revision(&rules);
    assert_eq!(revision.len(), 64);
    assert!(
        revision
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert_eq!(revision, session_source_rules_revision(&rules.clone()));
    assert_eq!(
        session_source_rules_revision(&[]),
        "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945"
    );
    let original = resolve_session_source_group(Some("cli"), None, &rules);
    let mut renamed = rules.clone();
    renamed[0].label = "Renamed".into();
    let renamed_group = resolve_session_source_group(Some("cli"), None, &renamed);
    assert_eq!(original.key, renamed_group.key);
    assert_eq!(renamed_group.label, "Renamed");
    assert_ne!(revision, session_source_rules_revision(&renamed));
    renamed[0].value = "mcp".into();
    let changed_group = resolve_session_source_group(Some("mcp"), None, &renamed);
    assert_ne!(renamed_group.key, changed_group.key);
}

#[test]
fn wire_shapes_use_camel_case_and_omit_missing_group_metadata() {
    assert_eq!(Source.as_str(), "source");
    assert_eq!(Originator.as_str(), "originator");
    let parsed: SessionSourceRule = serde_json::from_value(json!({
        "field": "source", "value": "cli", "futureField": true,
    }))
    .unwrap();
    assert_eq!(parsed, rule(Source, "cli", ""));
    assert_eq!(
        serde_json::to_value(&parsed).unwrap(),
        json!({"field": "source", "value": "cli", "label": ""})
    );

    let rule_group = resolve_session_source_group(Some("cli"), None, &[parsed]);
    let summary = SessionSourceGroupSummary::from_resolved(rule_group.clone(), 3);
    let expected = json!({
        "key": rule_group.key, "kind": "rule", "label": "cli",
        "ruleField": "source", "ruleValue": "cli",
    });
    assert_eq!(serde_json::to_value(&rule_group).unwrap(), expected);
    assert_eq!(
        serde_json::from_value::<ResolvedSessionSourceGroup>(expected.clone()).unwrap(),
        rule_group
    );
    let mut expected_summary = expected;
    expected_summary["count"] = json!(3);
    assert_eq!(serde_json::to_value(summary).unwrap(), expected_summary);

    let auto_group = resolve_session_source_group(Some("exec"), Some("launcher"), &[]);
    let summary = SessionSourceGroupSummary::from_resolved(auto_group.clone(), 5);
    assert_eq!(
        serde_json::to_value(summary).unwrap(),
        json!({
            "key": auto_group.key, "kind": "auto", "label": "launcher", "count": 5,
            "source": "exec", "originator": "launcher", "sourceDisplay": "exec",
        })
    );
    let unknown = resolve_session_source_group(None, None, &[]);
    assert_eq!(
        serde_json::to_value(unknown).unwrap(),
        json!({
            "key": unknown_group_key(), "kind": "unknown", "label": "",
        })
    );
}

#[test]
fn settings_round_trip_and_patch_preserve_unrelated_fields() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    fs::write(
        &path,
        br#"{"providerSyncEnabled":true,"futureSettings":{"flag":42}}"#,
    )
    .unwrap();
    let store = SettingsStore::new(path.clone());
    assert!(BackendSettings::default().session_source_rules.is_empty());
    let mut settings = store.load().unwrap();
    assert!(settings.session_source_rules.is_empty());

    settings.session_source_rules = vec![rule(Source, " exec ", "Local")];
    store.save(&settings).unwrap();
    let loaded = store.load().unwrap();
    assert_eq!(loaded.session_source_rules, settings.session_source_rules);
    let previous_rules_revision = session_source_rules_revision(&loaded.session_source_rules);

    let updated = store.update(json!({
        "revision": loaded.settings_revision,
        "sessionSourceRules": [{"field": "originator", "value": " codex_exec ", "label": "CLI"}],
    })).unwrap();
    assert_ne!(updated.settings_revision, loaded.settings_revision);
    assert_eq!(updated.settings_revision, store.revision().unwrap());
    assert_ne!(
        session_source_rules_revision(&updated.session_source_rules),
        previous_rules_revision
    );
    assert_eq!(
        updated.session_source_rules,
        [rule(Originator, " codex_exec ", "CLI")]
    );

    let mut form = store.update(json!({"providerSyncEnabled": false})).unwrap();
    assert_eq!(form.session_source_rules, updated.session_source_rules);
    form.provider_sync_enabled = true;
    store.save(&form).unwrap();
    assert_eq!(
        store.load().unwrap().session_source_rules,
        updated.session_source_rules
    );
    let raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(raw["providerSyncEnabled"], true);
    assert_eq!(raw["futureSettings"], json!({"flag": 42}));
    assert_eq!(
        raw["sessionSourceRules"],
        serde_json::to_value(updated.session_source_rules).unwrap()
    );

    let cleared = store
        .update(json!({"revision": store.revision().unwrap(), "sessionSourceRules": []}))
        .unwrap();
    assert!(cleared.session_source_rules.is_empty());
    let cleared_bytes = fs::read(&path).unwrap();
    let conflict = store.save(&form).unwrap_err();
    assert!(conflict.to_string().contains("settings_revision_conflict"));
    assert_eq!(fs::read(&path).unwrap(), cleared_bytes);
}

#[test]
fn settings_reject_invalid_rules_and_stale_revision_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    fs::write(
        &path,
        br#"{"providerSyncEnabled":true,"sessionSourceRules":[{"field":"source","value":"cli"}]}"#,
    )
    .unwrap();
    let store = SettingsStore::new(path.clone());
    let original_bytes = fs::read(&path).unwrap();
    let original = store.load().unwrap();
    for invalid in [
        vec![rule(Source, " \t", "Blank")],
        vec![rule(Source, "cli", "One"), rule(Source, "cli", "Two")],
    ] {
        let mut candidate = original.clone();
        candidate.session_source_rules = invalid;
        assert!(
            store
                .save(&candidate)
                .unwrap_err()
                .to_string()
                .contains("sessionSourceRules")
        );
        assert_eq!(fs::read(&path).unwrap(), original_bytes);
    }

    for invalid in [
        json!(null),
        json!({}),
        json!("not an array"),
        json!([["source", "cli", "CLI"]]),
        json!([{"field": "invalid", "value": "cli"}]),
        json!([{"field": {"source": null}, "value": "cli"}]),
        json!([{"field": "source"}]),
        json!([{"field": "source", "value": 42}]),
        json!([{"field": "source", "value": "cli", "label": null}]),
        json!([{"field": "source", "value": " \t"}]),
        json!([{"field": "source", "value": "cli"}, {"field": "source", "value": "cli", "label": "x"}]),
    ] {
        assert!(
            store
                .update(json!({
                    "revision": original.settings_revision,
                    "sessionSourceRules": invalid,
                    "providerSyncEnabled": false,
                }))
                .is_err(),
            "accepted {invalid}"
        );
        assert_eq!(fs::read(&path).unwrap(), original_bytes);
    }
    let conflict = store
        .update(json!({"revision": "stale", "sessionSourceRules": []}))
        .unwrap_err();
    assert!(conflict.to_string().contains("settings_revision_conflict"));
    assert_eq!(fs::read(&path).unwrap(), original_bytes);
    assert_eq!(store.revision().unwrap(), original.settings_revision);
}

#[test]
fn settings_export_import_serde_preserves_rules() {
    let dir = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(dir.path().join("settings.json"));
    let settings = BackendSettings {
        session_source_rules: vec![
            rule(Source, r#" {"custom":"exec"} "#, "Saved"),
            rule(Originator, "origin|one", ""),
        ],
        ..BackendSettings::default()
    };
    let exported = serde_json::to_vec(&json!({"schema": 1, "settings": settings})).unwrap();
    let document: Value = serde_json::from_slice(&exported).unwrap();
    let imported: BackendSettings = serde_json::from_value(document["settings"].clone()).unwrap();
    assert_eq!(imported.session_source_rules, settings.session_source_rules);
    store.save(&imported).unwrap();
    assert_eq!(
        store.load().unwrap().session_source_rules,
        settings.session_source_rules
    );
}
