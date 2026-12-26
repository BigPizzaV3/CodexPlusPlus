use super::*;
use crate::gateway::store::{
    AgentBinding, AgentRole, GatewayGroup, GatewayProvider, GroupMember, GroupMode, GroupSticky,
    MultiAgentRouting,
};
use crate::settings::{RelayMode, RelayProfile};
use serde_json::json;
use std::path::PathBuf;

struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    sqlite: PathBuf,
    registry: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let sqlite = temp.path().join("sqlite");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&sqlite).unwrap();
        let registry = temp.path().join("registry.sqlite");
        Self {
            _temp: temp,
            home,
            sqlite,
            registry,
        }
    }

    fn apply_inner(
        &self,
        gateway: &GatewaySettings,
        thread: &str,
        turn: &str,
        parent: Option<(&str, &str)>,
        model: &str,
        native_spawn: bool,
    ) -> anyhow::Result<Value> {
        let metadata = json!({"thread_id":thread,"turn_id":turn,
            "parent_thread_id":parent.map(|parent|parent.0).unwrap_or(""),
            "parent_turn_id":parent.map(|parent|parent.1).unwrap_or("")});
        let mut headers = vec![("x-codex-turn-metadata".into(), metadata.to_string())];
        if let Some((parent, _)) = parent {
            headers.push(("x-codex-parent-thread-id".into(), parent.into()));
            if native_spawn {
                headers.push(("x-openai-subagent".into(), "collab_spawn".into()));
            }
        }
        let mut request = json!({"model":model,"input":[]});
        prepare_at(
            gateway,
            &ToolId::Codex,
            &mut request,
            ProxySessionHeaders {
                thread_id: Some(thread),
                client_identity: &headers,
                ..Default::default()
            },
            &self.registry,
            &self.home,
            &self.sqlite,
        )?;
        Ok(request)
    }

    fn apply(
        &self,
        gateway: &GatewaySettings,
        thread: &str,
        turn: &str,
        parent: Option<(&str, &str)>,
        model: &str,
    ) -> anyhow::Result<Value> {
        self.apply_inner(gateway, thread, turn, parent, model, parent.is_some())
    }

    fn apply_explicit(
        &self,
        gateway: &GatewaySettings,
        thread: &str,
        turn: &str,
        parent: Option<(&str, &str)>,
        model: &str,
    ) -> anyhow::Result<Value> {
        self.apply_inner(gateway, thread, turn, parent, model, false)
    }

    fn add_native_spawn_edge(&self, child: &str, parent: &str) {
        let database = Connection::open(self.sqlite.join("state_5.sqlite")).unwrap();
        database
            .execute_batch(
                "CREATE TABLE thread_spawn_edges (
                    parent_thread_id TEXT NOT NULL,
                    child_thread_id TEXT NOT NULL PRIMARY KEY,
                    status TEXT NOT NULL
                );",
            )
            .unwrap();
        database
            .execute(
                "INSERT INTO thread_spawn_edges(parent_thread_id, child_thread_id, status)
                 VALUES (?1, ?2, 'open')",
                [parent, child],
            )
            .unwrap();
    }

    fn add_native_spawn_source(&self, child: &str, parent: &str) {
        let database = Connection::open(self.sqlite.join("state_5.sqlite")).unwrap();
        database
            .execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY,
                    source TEXT NOT NULL
                );",
            )
            .unwrap();
        database
            .execute(
                "INSERT INTO threads(id, source) VALUES (?1, ?2)",
                [
                    child,
                    &json!({"subagent":{"thread_spawn":{"parent_thread_id":parent}}}).to_string(),
                ],
            )
            .unwrap();
    }

    fn add_native_spawn_role(&self, child: &str, parent: &str, role: &str) {
        let database = Connection::open(self.sqlite.join("state_5.sqlite")).unwrap();
        database
            .execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY,
                    source TEXT NOT NULL,
                    agent_role TEXT NOT NULL
                );
                CREATE TABLE thread_spawn_edges (
                    parent_thread_id TEXT NOT NULL,
                    child_thread_id TEXT NOT NULL PRIMARY KEY,
                    status TEXT NOT NULL
                );",
            )
            .unwrap();
        database
            .execute(
                "INSERT INTO threads(id, source, agent_role) VALUES (?1, ?2, ?3)",
                params![
                    child,
                    json!({"subagent":{"thread_spawn":{"parent_thread_id":parent}}}).to_string(),
                    role
                ],
            )
            .unwrap();
        database
            .execute(
                "INSERT INTO thread_spawn_edges(parent_thread_id, child_thread_id, status)
                 VALUES (?1, ?2, 'open')",
                [parent, child],
            )
            .unwrap();
    }
}

fn provider(id: &str) -> GatewayProvider {
    serde_json::from_value(json!({"enabled":true,"relay":RelayProfile {
        id:id.into(), name:id.into(), relay_mode:RelayMode::PureApi,
        base_url:format!("https://{id}.test/v1"), api_key:"fake-key".into(),
        model:"gpt-6.1-sol".into(), model_list:"gpt-6.1-sol\ngpt-6.1-terra".into(),
        ..Default::default()
    }}))
    .unwrap()
}

fn gateway() -> GatewaySettings {
    let mut gateway = GatewaySettings {
        auto_models: false,
        providers: vec![provider("inherit-a"), provider("inherit-b")],
        groups: vec![GatewayGroup {
            id: "inherit-group".into(),
            name: "Inheritance group".into(),
            mode: GroupMode::Manual,
            sticky: GroupSticky::Off,
            members: vec![
                GroupMember {
                    model: "inherit-a/gpt-6.1-sol".into(),
                    weight: 1,
                },
                GroupMember {
                    model: "inherit-b/gpt-6.1-terra".into(),
                    weight: 1,
                },
            ],
            pick: "inherit-b/gpt-6.1-terra".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    gateway.bindings.insert(
        "codex".into(),
        AgentBinding {
            enabled: true,
            model: "group/inherit-group".into(),
            ..Default::default()
        },
    );
    gateway
}

fn role_gateway() -> GatewaySettings {
    let mut gateway = gateway();
    gateway.groups = [
        ("coordinator-group", "inherit-a/gpt-6.1-sol"),
        ("worker-group", "inherit-b/gpt-6.1-terra"),
        ("reviewer-group", "inherit-a/gpt-6.1-terra"),
    ]
    .into_iter()
    .map(|(id, model)| GatewayGroup {
        id: id.into(),
        name: id.into(),
        members: vec![GroupMember {
            model: model.into(),
            weight: 1,
        }],
        ..Default::default()
    })
    .collect();
    gateway.multi_agent_routing = MultiAgentRouting {
        enabled: true,
        route_codex_cli_tasks: false,
        coordinator_group: "coordinator-group".into(),
        worker_group: "worker-group".into(),
        reviewer_group: "reviewer-group".into(),
    };
    gateway
}

fn target(gateway: &GatewaySettings, model: &str) -> (String, String) {
    let plan = route::resolve_plan(gateway, &ToolId::Codex, model, None).unwrap();
    let candidate = plan.candidates.first().unwrap();
    (candidate.relay.id.clone(), candidate.upstream_model.clone())
}

#[test]
fn native_model_default_is_an_explicit_child_request_even_for_native_spawn() {
    use crate::gateway::{native_models, store::GatewayStore};

    let fixture = Fixture::new();
    let store = GatewayStore::at(fixture.home.join("gateway.json"));
    store.save(&gateway()).unwrap();
    let model = "gpt-6.1-sol";
    native_models::save_default(&store, model, Some("inherit-a"), None).unwrap();
    let gateway = store.load().unwrap();
    fixture.apply(&gateway, "parent", "p1", None, "inherit-b/gpt-6.1-terra").unwrap();
    let child = fixture.apply(&gateway, "child", "c1", Some(("parent", "p1")), model).unwrap();
    assert_eq!(child["model"], model);
    assert_eq!(target(&gateway, model), ("inherit-a".into(), model.into()));
}

#[test]
fn child_inherits_parent_provider_and_model_instead_of_bare_override() {
    let fixture = Fixture::new();
    let gateway = gateway();
    fixture
        .apply(
            &gateway,
            "parent",
            "parent-turn",
            None,
            "inherit-b/gpt-6.1-terra",
        )
        .unwrap();
    let child = fixture
        .apply(
            &gateway,
            "child",
            "child-turn",
            Some(("parent", "parent-turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(child["model"], "inherit-b/gpt-6.1-terra");
    assert_eq!(
        target(&gateway, child["model"].as_str().unwrap()),
        ("inherit-b".into(), "gpt-6.1-terra".into())
    );
    assert!(child.get("tools").is_none());
}

/// #2987：打开「子智能体使用自己请求的模型」后，子智能体请求不改写模型、不注入继承指引。
#[test]
fn follow_request_leaves_child_model_and_spawn_tools_untouched() {
    let fixture = Fixture::new();
    let mut gateway = gateway();
    gateway.subagent_model_follow_request = true;
    fixture
        .apply(
            &gateway,
            "parent",
            "parent-turn",
            None,
            "inherit-b/gpt-6.1-terra",
        )
        .unwrap();
    let child = fixture
        .apply(
            &gateway,
            "child",
            "child-turn",
            Some(("parent", "parent-turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(child["model"], "gpt-6.1-sol");

    // 带 spawn 工具的子请求：工具描述里不出现 `[Codex++ inherited model]` 指引。
    let metadata = json!({"thread_id":"child2","turn_id":"child2-turn",
        "parent_thread_id":"parent","parent_turn_id":"parent-turn"});
    let headers = vec![
        ("x-codex-turn-metadata".to_string(), metadata.to_string()),
        ("x-codex-parent-thread-id".to_string(), "parent".to_string()),
        ("x-openai-subagent".to_string(), "collab_spawn".to_string()),
    ];
    let mut request = json!({
        "model": "gpt-6.1-sol",
        "input": [],
        "tools": [{"type":"function","name":"multi_agent_v1.spawn_agent","description":"Spawn a sub-agent."}]
    });
    prepare_at(
        &gateway,
        &ToolId::Codex,
        &mut request,
        ProxySessionHeaders {
            thread_id: Some("child2"),
            client_identity: &headers,
            ..Default::default()
        },
        &fixture.registry,
        &fixture.home,
        &fixture.sqlite,
    )
    .unwrap();
    assert_eq!(request["model"], "gpt-6.1-sol");
    assert!(!request["tools"][0]["description"]
        .as_str()
        .unwrap()
        .contains(POLICY_MARKER));
}

#[test]
fn follow_request_can_prefer_the_parent_provider_without_inheriting_its_model() {
    let fixture = Fixture::new();
    let mut gateway = gateway();
    gateway.subagent_model_follow_request = true;
    gateway.subagent_prefer_parent_provider = true;
    gateway.auto_models = true;
    for provider in &mut gateway.providers {
        provider.relay.model_list = "gpt-6.3-astra\ngpt-6.2-sol".into();
    }
    let parent = "inherit-b/gpt-6.3-astra";
    fixture.apply(&gateway, "parent", "turn", None, parent).unwrap();
    let child = |gateway: &GatewaySettings, model: &str| {
        fixture.apply(gateway, "child", "turn", Some(("parent", "turn")), model).unwrap()
    };
    let request = child(&gateway, "gpt-6.2-sol");
    let model = request["model"].as_str().unwrap();
    assert_eq!(model, "inherit-b/gpt-6.2-sol");
    let plan = route::resolve_plan(&gateway, &ToolId::Codex, model, None).unwrap();
    assert!(!plan.candidates.is_empty());
    for candidate in &plan.candidates {
        assert_eq!(candidate.relay.id, "inherit-b");
        assert_eq!(candidate.upstream_model, "gpt-6.2-sol");
    }
    // 同一子回合再次指定模型，不得沿用之前登记的模型；显式供应商和组也不改写。
    for model in ["inherit-a/gpt-6.2-sol", "group/inherit-group"] {
        assert_eq!(child(&gateway, model)["model"], model);
    }
    assert_eq!(child(&gateway, "gpt-6.3-astra")["model"], parent);
    assert_eq!(child(&gateway, "gpt-6.2-sol")["model"], "inherit-b/gpt-6.2-sol");
    gateway.subagent_model_follow_request = false;
    fixture.apply(&gateway, "parent", "turn", None, parent).unwrap();
    assert_eq!(child(&gateway, "gpt-6.2-sol")["model"], parent);
}

#[test]
fn parent_preference_respects_pool_rules_and_requires_a_confirmed_provider() {
    let fixture = Fixture::new();
    let mut gateway = gateway();
    gateway.subagent_model_follow_request = true;
    gateway.subagent_prefer_parent_provider = true;
    let model = "gpt-6.1-sol";
    let child = |gateway: &GatewaySettings| {
        fixture.apply(gateway, "child", "turn", Some(("parent", "turn")), model).unwrap()
    };
    assert_eq!(child(&gateway)["model"], model);
    gateway.bindings.get_mut("codex").unwrap().model = "inherit-b/gpt-6.1-terra".into();
    for parent in ["", "group/inherit-group", "gpt-6.1-terra"] {
        fixture.apply(&gateway, "parent", "turn", None, parent).unwrap();
        assert_eq!(child(&gateway)["model"], model);
    }
    fixture.apply(&gateway, "parent", "turn", None, "inherit-b/gpt-6.1-terra").unwrap();
    gateway.auto_models = true;
    gateway.auto_groups.entry(model.into()).or_default().member_order = vec!["inherit-a".into()];
    assert_eq!(child(&gateway)["model"], model);
    gateway.auto_groups.clear();
    gateway.bindings.get_mut("codex").unwrap().pool_exclude.push("inherit-b".into());
    assert_eq!(child(&gateway)["model"], model);
    gateway.bindings.get_mut("codex").unwrap().pool_exclude.clear();
    gateway.providers[1].relay.model = "gpt-6.1-terra".into();
    gateway.providers[1].relay.model_list = "gpt-6.1-terra".into();
    assert_eq!(child(&gateway)["model"], model);
    gateway.providers[1] = provider("inherit-b");
    gateway.providers[0].relay.model_list.push_str("\ninherit-b/gpt-6.1-sol");
    assert_eq!(child(&gateway)["model"], model);
    gateway.providers[0] = provider("inherit-a");
    assert_eq!(child(&gateway)["model"], "inherit-b/gpt-6.1-sol");
    mark_registry_unreliable(&fixture.registry).unwrap();
    assert_eq!(child(&gateway)["model"], model);
}

#[test]
fn parent_preference_does_not_override_role_groups_or_allow_a_second_reroute() {
    let fixture = Fixture::new();
    let mut gateway = role_gateway();
    gateway.subagent_model_follow_request = true;
    gateway.subagent_prefer_parent_provider = true;
    fixture.apply(&gateway, "parent", "turn", None, "inherit-b/gpt-6.1-terra").unwrap();
    fixture.add_native_spawn_role("child", "parent", "codex_plus_reviewer");
    let child = fixture.apply(&gateway, "child", "turn", Some(("parent", "turn")), "gpt-6.1-sol").unwrap();
    assert_eq!(child["model"], "group/reviewer-group");
    let headers = [("x-openai-subagent".into(), "collab_spawn".into())];
    let session = ProxySessionHeaders { client_identity: &headers, ..Default::default() };
    assert!(pinned_child(&gateway, &ToolId::Codex, session, "group/reviewer-group"));
    assert!(pinned_child(&gateway, &ToolId::Codex, session, "inherit-b/gpt-6.1-sol"));
    assert!(!pinned_child(&gateway, &ToolId::Codex, session, "gpt-6.1-sol"));
}

#[test]
fn aggregate_identity_preserves_group_and_tracks_manual_selection() {
    let fixture = Fixture::new();
    let mut gateway = gateway();
    fixture
        .apply(&gateway, "parent", "parent-turn", None, "")
        .unwrap();
    let child = fixture
        .apply(
            &gateway,
            "child",
            "child-turn",
            Some(("parent", "parent-turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(child["model"], "group/inherit-group");
    assert_eq!(target(&gateway, "group/inherit-group").0, "inherit-b");
    gateway.groups[0].pick = "inherit-a/gpt-6.1-sol".into();
    let retried = fixture
        .apply(
            &gateway,
            "child",
            "child-turn",
            Some(("parent", "parent-turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(retried["model"], "group/inherit-group");
    assert_eq!(target(&gateway, "group/inherit-group").0, "inherit-a");
}

#[test]
fn native_spawn_repairs_a_stale_provider_model_to_the_parent_group() {
    let fixture = Fixture::new();
    let gateway = gateway();
    fixture
        .apply(&gateway, "parent", "turn", None, "group/inherit-group")
        .unwrap();
    let child = fixture
        .apply(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "inherit-a/gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(child["model"], "group/inherit-group");

    let database = Connection::open(&fixture.registry).unwrap();
    database
        .execute(
            "UPDATE gateway_subagent_models SET model='inherit-a/gpt-6.1-sol', model_kind='provider' WHERE thread='child' AND turn='turn'",
            [],
        )
        .unwrap();
    let repaired = fixture
        .apply(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "inherit-b/gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(repaired["model"], "group/inherit-group");
}

#[test]
fn persisted_native_spawn_metadata_overrides_a_preselected_supplier() {
    for use_edge in [true, false] {
        let fixture = Fixture::new();
        let gateway = gateway();
        fixture
            .apply(&gateway, "parent", "turn", None, "group/inherit-group")
            .unwrap();
        if use_edge {
            fixture.add_native_spawn_edge("child", "parent");
        } else {
            fixture.add_native_spawn_source("child", "parent");
        }
        let child = fixture
            .apply_explicit(
                &gateway,
                "child",
                "turn",
                Some(("parent", "turn")),
                "inherit-a/gpt-6.1-sol",
            )
            .unwrap();
        assert_eq!(child["model"], "group/inherit-group");
    }
}

#[test]
fn role_routing_uses_codex_groups_for_save_cli_and_native_spawn() {
    let fixture = Fixture::new();
    let mut gateway = role_gateway();
    let mut shared = gateway.groups[0].clone();
    shared.id = "shared".into();
    let mut review = gateway.groups[2].clone();
    review.id = "codex-review".into();
    gateway.groups = vec![shared];
    gateway.agent_groups.insert("codex".into(), vec![review]);
    let routing = MultiAgentRouting {
        enabled: true,
        route_codex_cli_tasks: true,
        coordinator_group: "codex-review".into(),
        worker_group: "codex-review".into(),
        reviewer_group: "codex-review".into(),
    };
    routing.validate_for_codex(&gateway).unwrap();
    gateway.multi_agent_routing = routing;
    assert_eq!(gateway.groups[0].id, "shared");
    assert_eq!(gateway.codex_cli_role_model("codex-review").unwrap(), "group/codex-review");
    assert!(gateway.codex_cli_role_model("shared").is_err());
    fixture.add_native_spawn_role("child", "parent", "codex_plus_reviewer");
    let apply_child = |gateway: &GatewaySettings| {
        fixture.apply_explicit(gateway, "child", "turn", Some(("parent", "turn")), "group/shared")
    };
    assert_eq!(apply_child(&gateway).unwrap()["model"], "group/codex-review");

    gateway.multi_agent_routing.route_codex_cli_tasks = false;
    assert!(gateway.codex_cli_role_model("codex-review").is_err());
    gateway.multi_agent_routing.reviewer_group = "shared".into();
    assert!(gateway.multi_agent_routing.validate_for_codex(&gateway).is_err());
    assert!(apply_child(&gateway).is_err());
    gateway.multi_agent_routing.enabled = false;
    gateway.multi_agent_routing.route_codex_cli_tasks = true;
    assert!(gateway.multi_agent_routing.validate_for_codex(&gateway).is_err());
    gateway.agent_groups.get_mut("codex").unwrap().clear();
    assert!(gateway.codex_cli_role_model("shared").is_err());
    gateway.agent_groups.remove("codex");
    assert_eq!(gateway.codex_cli_role_model("shared").unwrap(), "group/shared");
}

#[test]
fn native_spawn_role_routes_to_its_gateway_group() {
    let fixture = Fixture::new();
    let mut gateway = role_gateway();
    gateway.agent_groups.insert(
        "codex".into(),
        vec![
            GatewayGroup {
                id: "codex-coordinator-group".into(),
                name: "Codex Coordinator".into(),
                members: vec![GroupMember {
                    model: "inherit-b/gpt-6.1-sol".into(),
                    weight: 1,
                }],
                ..Default::default()
            },
            GatewayGroup {
                id: "codex-review-group".into(),
                name: "Codex Review".into(),
                members: vec![GroupMember {
                    model: "inherit-a/gpt-6.1-terra".into(),
                    weight: 1,
                }],
                ..Default::default()
            },
        ],
    );
    gateway.multi_agent_routing.coordinator_group = "codex-coordinator-group".into();
    gateway.multi_agent_routing.reviewer_group = "codex-review-group".into();
    fixture
        .apply(&gateway, "parent", "turn", None, "group/codex-coordinator-group")
        .unwrap();
    fixture.add_native_spawn_role("child", "parent", "codex_plus_reviewer");
    let child = fixture
        .apply_explicit(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "group/codex-coordinator-group",
        )
        .unwrap();
    assert_eq!(child["model"], "group/codex-review-group");
    assert_eq!(
        AgentRole::parse("codex_plus_reviewer"),
        Some(AgentRole::Reviewer)
    );
}

#[test]
fn role_config_sync_preserves_user_agents_and_removes_only_managed_entries() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("codex-plus-state");
    std::fs::create_dir_all(&home).unwrap();
    let config_before =
        "model = 'keep-model'\n\n[agents.user_agent]\ndescription = 'User owned'\n";
    std::fs::write(home.join("config.toml"), config_before).unwrap();
    let mut routing = role_gateway().multi_agent_routing;

    sync_agent_role_configs(&home, &state, &routing).unwrap();
    let worker_file = home.join("agents").join("codex_plus_worker.toml");
    let worker: toml_edit::DocumentMut = std::fs::read_to_string(&worker_file)
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(worker["name"].as_str(), Some("codex_plus_worker"));
    assert_eq!(worker["model"].as_str(), Some("group/worker-group"));
    assert!(
        worker["developer_instructions"]
            .as_str()
            .unwrap()
            .contains("execution worker")
    );

    routing.worker_group = "new-worker-group".into();
    sync_agent_role_configs(&home, &state, &routing).unwrap();
    let updated_worker: toml_edit::DocumentMut = std::fs::read_to_string(&worker_file)
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        updated_worker["model"].as_str(),
        Some("group/new-worker-group")
    );

    routing.enabled = false;
    sync_agent_role_configs(&home, &state, &routing).unwrap();
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        config_before
    );
    assert!(!worker_file.exists(), "停用只移除本功能创建的角色文件");
    assert!(!state.join(ROLE_MANIFEST_FILE).exists());
}

#[test]
fn role_config_sync_never_adopts_an_identical_preexisting_file() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let state = temp.path().join("state");
    let agents = home.join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    let name = "codex_plus_worker.toml";
    let original = role_config_text(AgentRole::Worker, "worker-group");
    std::fs::write(agents.join(name), &original).unwrap();
    let mut routing = role_gateway().multi_agent_routing;
    for _ in 0..2 {
        sync_agent_role_configs(&home, &state, &routing).unwrap();
        let manifest: ManagedRoleConfigs =
            serde_json::from_slice(&std::fs::read(state.join(ROLE_MANIFEST_FILE)).unwrap()).unwrap();
        assert!(!manifest.files.contains_key(name));
        assert_eq!(manifest.files.len(), 2);
    }
    routing.worker_group = "changed".into();
    assert!(sync_agent_role_configs(&home, &state, &routing).is_err());
    routing.enabled = false;
    sync_agent_role_configs(&home, &state, &routing).unwrap();
    assert_eq!(std::fs::read_to_string(agents.join(name)).unwrap(), original);
    assert!(!agents.join("codex_plus_reviewer.toml").exists());
    assert!(!agents.join("codex_plus_coordinator.toml").exists());
}

#[test]
fn role_config_sync_rejects_user_name_collisions_without_writing() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("codex-plus-state");
    let role_dir = home.join("agents");
    std::fs::create_dir_all(&role_dir).unwrap();
    let before = "name = 'codex_plus_reviewer'\ndescription = 'User owned'\n";
    std::fs::write(role_dir.join("codex_plus_reviewer.toml"), before).unwrap();
    assert!(
        sync_agent_role_configs(&home, &state, &role_gateway().multi_agent_routing).is_err()
    );
    assert_eq!(
        std::fs::read_to_string(role_dir.join("codex_plus_reviewer.toml")).unwrap(),
        before
    );
    assert!(!role_dir.join("codex_plus_coordinator.toml").exists());
    assert!(!state.join(ROLE_MANIFEST_FILE).exists());
}

#[test]
fn role_config_sync_refuses_to_remove_a_user_edited_managed_file() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("codex-plus-state");
    let routing = role_gateway().multi_agent_routing;
    sync_agent_role_configs(&home, &state, &routing).unwrap();

    let worker_file = home.join("agents").join("codex_plus_worker.toml");
    let edited = format!(
        "{}\n# user addition\n",
        std::fs::read_to_string(&worker_file).unwrap()
    );
    std::fs::write(&worker_file, &edited).unwrap();
    let disabled = MultiAgentRouting::default();
    assert!(sync_agent_role_configs(&home, &state, &disabled).is_err());
    assert_eq!(std::fs::read_to_string(&worker_file).unwrap(), edited);
    assert!(state.join(ROLE_MANIFEST_FILE).is_file());
}

#[test]
fn role_config_sync_keeps_preexisting_matching_user_file_after_disable() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("codex-plus-state");
    let role_dir = home.join("agents");
    std::fs::create_dir_all(&role_dir).unwrap();
    let reviewer = role_dir.join("codex_plus_reviewer.toml");
    let original = role_config_text(AgentRole::Reviewer, "reviewer-group");
    std::fs::write(&reviewer, &original).unwrap();

    let routing = role_gateway().multi_agent_routing;
    sync_agent_role_configs(&home, &state, &routing).unwrap();
    sync_agent_role_configs(&home, &state, &MultiAgentRouting::default()).unwrap();

    assert_eq!(std::fs::read_to_string(&reviewer).unwrap(), original);
    assert!(
        !role_dir.join("codex_plus_coordinator.toml").exists(),
        "本次启用创建的协调者配置应在停用时清理"
    );
    assert!(
        !role_dir.join("codex_plus_worker.toml").exists(),
        "本次启用创建的执行者配置应在停用时清理"
    );
}

#[test]
fn child_inherits_a_routable_hidden_default_model() {
    let fixture = Fixture::new();
    let mut gateway = gateway();
    gateway.bindings.get_mut("codex").unwrap().model = "gpt-6.1-sol".into();
    gateway.groups[0].hide_members = true;
    gateway.groups[0].members.push(GroupMember {
        model: "gpt-6.1-sol".into(),
        weight: 1,
    });
    let binding = gateway.binding(&ToolId::Codex).unwrap();
    assert!(!route::pool_models(&gateway, binding).contains(&"gpt-6.1-sol".to_string()));
    assert_eq!(target(&gateway, "gpt-6.1-sol").0, "inherit-a");
    fixture
        .apply(&gateway, "parent", "turn", None, "gpt-6.1-sol")
        .unwrap();
    let child = fixture
        .apply(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "gpt-6.1-terra",
        )
        .unwrap();
    assert_eq!(child["model"], "gpt-6.1-sol");
    assert_eq!(
        target(&gateway, child["model"].as_str().unwrap()).0,
        "inherit-a"
    );
}

#[test]
fn recorded_parent_turn_survives_reopen_and_default_or_parent_model_changes() {
    let fixture = Fixture::new();
    let mut gateway = gateway();
    fixture
        .apply(
            &gateway,
            "parent",
            "old-turn",
            None,
            "inherit-b/gpt-6.1-terra",
        )
        .unwrap();
    gateway.bindings.get_mut("codex").unwrap().model = "inherit-a/gpt-6.1-sol".into();
    fixture
        .apply(
            &gateway,
            "parent",
            "new-turn",
            None,
            "inherit-a/gpt-6.1-sol",
        )
        .unwrap();
    let child = fixture
        .apply(
            &gateway,
            "child",
            "child-turn",
            Some(("parent", "old-turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(child["model"], "inherit-b/gpt-6.1-terra");
}

#[test]
fn different_parents_with_the_same_turn_id_do_not_share_identity() {
    let fixture = Fixture::new();
    let gateway = gateway();
    for (parent, model) in [
        ("parent-a", "inherit-a/gpt-6.1-sol"),
        ("parent-b", "inherit-b/gpt-6.1-terra"),
    ] {
        fixture
            .apply(&gateway, parent, "same-turn", None, model)
            .unwrap();
        let child = fixture
            .apply(
                &gateway,
                &format!("child-{parent}"),
                "child-turn",
                Some((parent, "same-turn")),
                "gpt-6.1-sol",
            )
            .unwrap();
        assert_eq!(child["model"], model);
    }
}

#[test]
fn nested_subagents_inherit_the_direct_parent_logical_group() {
    let fixture = Fixture::new();
    let gateway = gateway();
    fixture
        .apply(&gateway, "root", "root-turn", None, "group/inherit-group")
        .unwrap();
    fixture
        .apply(
            &gateway,
            "child",
            "child-turn",
            Some(("root", "root-turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    let nested = fixture
        .apply(
            &gateway,
            "nested",
            "nested-turn",
            Some(("child", "child-turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(nested["model"], "group/inherit-group");
}

#[test]
fn missing_parent_record_fails_but_missing_parent_turn_uses_legacy_routing() {
    let fixture = Fixture::new();
    let gateway = gateway();
    assert!(
        fixture
            .apply_explicit(
                &gateway,
                "child",
                "turn",
                Some(("missing", "parent-turn")),
                "gpt-6.1-sol"
            )
            .is_err()
    );
    let legacy = fixture
        .apply_explicit(
            &gateway,
            "child",
            "turn",
            Some(("parent", "")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(legacy["model"], "gpt-6.1-sol");
}

#[test]
fn ordinary_turn_updates_its_record_without_rewriting_later_requests() {
    let fixture = Fixture::new();
    let gateway = gateway();
    let first = fixture
        .apply(&gateway, "parent", "turn", None, "inherit-a/gpt-6.1-sol")
        .unwrap();
    let second = fixture
        .apply(&gateway, "parent", "turn", None, "inherit-b/gpt-6.1-terra")
        .unwrap();
    assert_eq!(first["model"], "inherit-a/gpt-6.1-sol");
    assert_eq!(second["model"], "inherit-b/gpt-6.1-terra");
    let child = fixture
        .apply_explicit(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(child["model"], "inherit-b/gpt-6.1-terra");
}

#[test]
fn ordinary_turn_passes_through_when_identity_or_registry_is_unavailable() {
    let fixture = Fixture::new();
    let gateway = gateway();
    let malformed = vec![("x-codex-turn-metadata".into(), "invalid".into())];
    let original = json!({"model":"inherit-a/gpt-6.1-sol","input":[]});
    let mut request = original.clone();
    prepare_at(
        &gateway,
        &ToolId::Codex,
        &mut request,
        ProxySessionHeaders {
            client_identity: &malformed,
            ..Default::default()
        },
        &fixture.registry,
        &fixture.home,
        &fixture.sqlite,
    )
    .unwrap();
    assert_eq!(request, original);
    let metadata = vec![(
        "x-codex-turn-metadata".into(),
        json!({"thread_id":"parent","turn_id":"turn"}).to_string(),
    )];
    for (path, home, sqlite) in [
        (
            fixture.registry.as_path(),
            fixture.home.join("missing"),
            fixture.sqlite.clone(),
        ),
        (
            fixture.home.as_path(),
            fixture.home.clone(),
            fixture.sqlite.clone(),
        ),
    ] {
        let mut request = original.clone();
        prepare_at(
            &gateway,
            &ToolId::Codex,
            &mut request,
            ProxySessionHeaders {
                client_identity: &metadata,
                ..Default::default()
            },
            path,
            &home,
            &sqlite,
        )
        .unwrap();
        assert_eq!(request, original);
    }
}

#[test]
fn compatibility_fallback_reports_the_reason_without_using_global_log_paths() {
    let fixture = Fixture::new();
    let gateway = gateway();
    let reasons = std::cell::RefCell::new(Vec::new());
    let report = |reason: &str| reasons.borrow_mut().push(reason.to_string());
    let malformed = vec![("x-codex-turn-metadata".into(), "invalid".into())];
    decide_at(
        &gateway,
        &ToolId::Codex,
        "gpt-6.1-sol",
        ProxySessionHeaders {
            client_identity: &malformed,
            ..Default::default()
        },
        &fixture.registry,
        &fixture.home,
        &fixture.sqlite,
        &report,
    )
    .unwrap();
    let legacy = vec![(
        "x-codex-turn-metadata".into(),
        json!({"thread_id":"child","turn_id":"turn","parent_thread_id":"parent"}).to_string(),
    )];
    decide_at(
        &gateway,
        &ToolId::Codex,
        "gpt-6.1-sol",
        ProxySessionHeaders {
            client_identity: &legacy,
            ..Default::default()
        },
        &fixture.registry,
        &fixture.home,
        &fixture.sqlite,
        &report,
    )
    .unwrap();
    let ordinary = vec![(
        "x-codex-turn-metadata".into(),
        json!({"thread_id":"parent","turn_id":"turn"}).to_string(),
    )];
    decide_at(
        &gateway,
        &ToolId::Codex,
        "gpt-6.1-sol",
        ProxySessionHeaders {
            client_identity: &ordinary,
            ..Default::default()
        },
        &fixture.registry,
        &fixture.home.join("missing"),
        &fixture.sqlite,
        &report,
    )
    .unwrap();
    assert_eq!(
        reasons.into_inner(),
        [
            "invalid_metadata",
            "missing_child_identity",
            "registry_unavailable"
        ]
    );
}

#[test]
fn explicit_child_model_is_preserved_and_becomes_the_nested_parent_identity() {
    let fixture = Fixture::new();
    let gateway = gateway();
    fixture
        .apply(&gateway, "parent", "turn", None, "group/inherit-group")
        .unwrap();
    let child = fixture
        .apply_explicit(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "inherit-a/gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(child["model"], "inherit-a/gpt-6.1-sol");
    let nested = fixture
        .apply(
            &gateway,
            "nested",
            "turn",
            Some(("child", "turn")),
            "gpt-6.1-terra",
        )
        .unwrap();
    assert_eq!(nested["model"], "inherit-a/gpt-6.1-sol");
    let explicit_group = fixture
        .apply_explicit(
            &gateway,
            "other-child",
            "turn",
            Some(("parent", "turn")),
            "group/inherit-group",
        )
        .unwrap();
    assert_eq!(explicit_group["model"], "group/inherit-group");
}

#[test]
fn declared_model_with_slash_is_bare_not_an_explicit_provider() {
    let fixture = Fixture::new();
    let mut gateway = gateway();
    gateway.providers[0]
        .relay
        .model_list
        .push_str("\nopenai/gpt-5\ngroup/not-a-group");
    fixture
        .apply(&gateway, "parent", "turn", None, "inherit-b/gpt-6.1-terra")
        .unwrap();
    for (child, model) in [
        ("child-a", "openai/gpt-5"),
        ("child-b", "group/not-a-group"),
    ] {
        let request = fixture
            .apply(&gateway, child, "turn", Some(("parent", "turn")), model)
            .unwrap();
        assert_eq!(request["model"], "inherit-b/gpt-6.1-terra");
    }
}

#[test]
fn changed_slash_interpretation_and_empty_group_cannot_switch_suppliers() {
    {
        let fixture = Fixture::new();
        let mut gateway = gateway();
        fixture
            .apply(&gateway, "parent", "turn", None, "inherit-b/gpt-6.1-terra")
            .unwrap();
        gateway.providers[0]
            .relay
            .model_list
            .push_str("\ninherit-b/gpt-6.1-terra");
        assert!(
            fixture
                .apply(
                    &gateway,
                    "child",
                    "turn",
                    Some(("parent", "turn")),
                    "gpt-6.1-sol"
                )
                .is_err()
        );
    }

    let fixture = Fixture::new();
    let mut gateway = gateway();
    fixture
        .apply(&gateway, "parent", "turn", None, "group/inherit-group")
        .unwrap();
    gateway.groups[0].members.clear();
    gateway.bindings.get_mut("codex").unwrap().model = "inherit-a/gpt-6.1-sol".into();
    assert!(
        fixture
            .apply_explicit(
                &gateway,
                "child",
                "turn",
                Some(("parent", "turn")),
                "gpt-6.1-sol"
            )
            .is_err()
    );
}

#[test]
fn ordinary_api_and_other_agents_do_not_create_identity_records() {
    let fixture = Fixture::new();
    let gateway = gateway();
    let original = json!({"model":"gpt-6.1-sol","input":[]});
    let mut request = original.clone();
    prepare_at(
        &gateway,
        &ToolId::Codex,
        &mut request,
        ProxySessionHeaders::default(),
        &fixture.registry,
        &fixture.home,
        &fixture.sqlite,
    )
    .unwrap();
    assert_eq!(request, original);
    let malformed = vec![("x-codex-turn-metadata".into(), "invalid".into())];
    prepare_at(
        &gateway,
        &ToolId::Grok,
        &mut request,
        ProxySessionHeaders {
            client_identity: &malformed,
            ..Default::default()
        },
        &fixture.registry,
        &fixture.home,
        &fixture.sqlite,
    )
    .unwrap();
    assert_eq!(request, original);
    assert!(!fixture.registry.exists());
}

#[test]
fn codex_home_and_sqlite_home_are_both_part_of_identity_scope() {
    let first = Fixture::new();
    let second = Fixture::new();
    let gateway = gateway();
    first
        .apply(
            &gateway,
            "parent",
            "parent-turn",
            None,
            "inherit-b/gpt-6.1-terra",
        )
        .unwrap();
    let metadata = json!({"thread_id":"child","turn_id":"turn","parent_thread_id":"parent","parent_turn_id":"parent-turn"}).to_string();
    let headers = vec![("x-codex-turn-metadata".into(), metadata)];
    for (home, sqlite) in [(&second.home, &first.sqlite), (&first.home, &second.sqlite)] {
        let mut request = json!({"model":"gpt-6.1-sol"});
        assert!(
            prepare_at(
                &gateway,
                &ToolId::Codex,
                &mut request,
                ProxySessionHeaders {
                    thread_id: Some("child"),
                    client_identity: &headers,
                    ..Default::default()
                },
                &first.registry,
                home,
                sqlite
            )
            .is_err()
        );
    }
}

#[test]
fn parent_rollout_fallback_uses_the_requested_turn_not_the_latest_model() {
    let fixture = Fixture::new();
    let gateway = gateway();
    let sessions = fixture.home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let rollout = sessions.join("parent.jsonl");
    let rows = [
        json!({"type":"turn_context","payload":{"turn_id":"wanted","model":"group/inherit-group"}}),
        json!({"type":"turn_context","payload":{"turn_id":"newer","model":"inherit-a/gpt-6.1-sol"}}),
    ];
    std::fs::write(
        &rollout,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let database = Connection::open(fixture.sqlite.join("state_5.sqlite")).unwrap();
    database
        .execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, source TEXT);")
        .unwrap();
    database
        .execute(
            "INSERT INTO threads VALUES (?1,?2,'cli')",
            params!["parent", rollout.to_str().unwrap()],
        )
        .unwrap();
    drop(database);
    let child = fixture
        .apply(
            &gateway,
            "child",
            "child-turn",
            Some(("parent", "wanted")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(child["model"], "group/inherit-group");
}

#[test]
fn parent_rollout_fallback_skips_a_database_without_threads() {
    let fixture = Fixture::new();
    let gateway = gateway();
    let sqlite_dir = fixture.sqlite.join("sqlite");
    std::fs::create_dir_all(&sqlite_dir).unwrap();
    let wrong = Connection::open(sqlite_dir.join("codex-dev.db")).unwrap();
    wrong
        .execute_batch("CREATE TABLE inbox_items(id TEXT);")
        .unwrap();
    drop(wrong);
    std::fs::write(sqlite_dir.join("damaged.db"), b"not sqlite").unwrap();
    let rollout = fixture.home.join("parent.jsonl");
    std::fs::write(&rollout, json!({"type":"turn_context","payload":{"turn_id":"wanted","model":"inherit-b/gpt-6.1-terra"}}).to_string()).unwrap();
    let database = Connection::open(sqlite_dir.join("valid.db")).unwrap();
    database
        .execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, source TEXT);")
        .unwrap();
    database
        .execute(
            "INSERT INTO threads VALUES (?1,?2,'cli')",
            params!["parent", rollout.to_str().unwrap()],
        )
        .unwrap();
    drop(database);
    assert!(!fixture.sqlite.join("state_5.sqlite").exists());
    let child = fixture
        .apply_explicit(
            &gateway,
            "child",
            "turn",
            Some(("parent", "wanted")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(child["model"], "inherit-b/gpt-6.1-terra");
}

#[test]
fn legacy_registry_migrates_and_cleanup_preserves_active_ancestors() {
    let fixture = Fixture::new();
    let gateway = gateway();
    let home = std::fs::canonicalize(&fixture.home).unwrap();
    let sqlite = std::fs::canonicalize(&fixture.sqlite).unwrap();
    let scope = serde_json::to_string(&(&home, &sqlite)).unwrap();
    let database = Connection::open(&fixture.registry).unwrap();
    database
        .execute_batch(
            "CREATE TABLE gateway_subagent_models (
        scope TEXT NOT NULL, thread TEXT NOT NULL, turn TEXT NOT NULL,
        parent TEXT NOT NULL, parent_turn TEXT NOT NULL, model TEXT NOT NULL,
        PRIMARY KEY(scope, thread, turn)) WITHOUT ROWID;",
        )
        .unwrap();
    database.execute("INSERT INTO gateway_subagent_models VALUES (?1,'parent','turn','','','inherit-b/gpt-6.1-terra')", [&scope]).unwrap();
    drop(database);
    let child = fixture
        .apply_explicit(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(child["model"], "inherit-b/gpt-6.1-terra");
    let database = Connection::open(&fixture.registry).unwrap();
    assert!(has_column(&database, "updated_at").unwrap());
    assert!(has_column(&database, "model_kind").unwrap());
    database
        .execute("UPDATE gateway_subagent_models SET updated_at=1", [])
        .unwrap();
    database.execute("INSERT INTO gateway_subagent_models(scope,thread,turn,parent,parent_turn,model,updated_at,model_kind) VALUES (?1,'obsolete','turn','','','unused',1,'bare')", [&scope]).unwrap();
    drop(database);
    fixture
        .apply(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    let database = Connection::open(&fixture.registry).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    cleanup_expired(&database, now).unwrap();
    assert!(
        recorded_model(&database, &scope, "parent", "turn")
            .unwrap()
            .is_some()
    );
    assert!(
        recorded_model(&database, &scope, "child", "turn")
            .unwrap()
            .is_some()
    );
    assert!(
        recorded_model(&database, &scope, "obsolete", "turn")
            .unwrap()
            .is_none()
    );
}

#[test]
fn locked_registry_does_not_block_ordinary_or_explicit_child_requests() {
    let fixture = Fixture::new();
    let gateway = gateway();
    fixture
        .apply(&gateway, "parent", "turn", None, "inherit-b/gpt-6.1-terra")
        .unwrap();
    let database = Connection::open(&fixture.registry).unwrap();
    database.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let ordinary = fixture
        .apply(&gateway, "parent", "turn", None, "inherit-a/gpt-6.1-sol")
        .unwrap();
    assert_eq!(ordinary["model"], "inherit-a/gpt-6.1-sol");
    let explicit = fixture
        .apply_explicit(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "inherit-a/gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(explicit["model"], "inherit-a/gpt-6.1-sol");
    assert!(
        fixture
            .apply_explicit(
                &gateway,
                "child",
                "turn",
                Some(("parent", "turn")),
                "gpt-6.1-sol"
            )
            .is_err()
    );
    database.execute_batch("ROLLBACK;").unwrap();
    let parent_key = identity_key(
        &fixture.registry,
        &fixture.home,
        &fixture.sqlite,
        "parent",
        "turn",
    );
    UNRELIABLE
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .remove(&parent_key);
    assert!(
        fixture
            .apply(
                &gateway,
                "child-after-unlock",
                "turn",
                Some(("parent", "turn")),
                "gpt-6.1-sol"
            )
            .is_err()
    );
    fixture
        .apply(&gateway, "parent", "turn", None, "inherit-a/gpt-6.1-sol")
        .unwrap();
    let recovered = fixture
        .apply(
            &gateway,
            "child-after-unlock",
            "turn",
            Some(("parent", "turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(recovered["model"], "inherit-a/gpt-6.1-sol");
}

#[test]
fn concurrent_recordings_stay_unreliable_until_all_complete() {
    let fixture = Fixture::new();
    let key = identity_key(
        &fixture.registry,
        &fixture.home,
        &fixture.sqlite,
        "parent",
        "turn",
    );
    let first = begin_record(&key);
    let second = begin_record(&key);
    finish_record(&key, second, true);
    assert!(record_is_unreliable(&key));
    finish_record(&key, first, true);
    assert!(!record_is_unreliable(&key));
    let first = begin_record(&key);
    let second = begin_record(&key);
    finish_record(&key, second, false);
    assert!(record_is_unreliable(&key));
    finish_record(&key, first, true);
    assert!(record_is_unreliable(&key));
    let retry = begin_record(&key);
    finish_record(&key, retry, true);
    assert!(!record_is_unreliable(&key));
}

#[test]
fn explicit_child_must_reconfirm_its_own_model_after_a_registry_fault() {
    let fixture = Fixture::new();
    let gateway = gateway();
    fixture
        .apply(&gateway, "parent", "turn", None, "inherit-a/gpt-6.1-sol")
        .unwrap();
    fixture
        .apply_explicit(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "inherit-b/gpt-6.1-terra",
        )
        .unwrap();
    mark_registry_unreliable(&fixture.registry).unwrap();
    fixture
        .apply(&gateway, "parent", "turn", None, "inherit-a/gpt-6.1-sol")
        .unwrap();
    assert!(
        fixture
            .apply_explicit(
                &gateway,
                "child",
                "turn",
                Some(("parent", "turn")),
                "gpt-6.1-sol"
            )
            .is_err()
    );
    fixture
        .apply_explicit(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "inherit-b/gpt-6.1-terra",
        )
        .unwrap();
    let resumed = fixture
        .apply(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(resumed["model"], "inherit-b/gpt-6.1-terra");
}

#[test]
fn existing_child_recovers_only_after_same_parent_identity_is_confirmed() {
    let fixture = Fixture::new();
    let gateway = gateway();
    fixture
        .apply(&gateway, "parent", "turn", None, "inherit-b/gpt-6.1-terra")
        .unwrap();
    fixture
        .apply(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    mark_registry_unreliable(&fixture.registry).unwrap();
    assert!(
        fixture
            .apply(
                &gateway,
                "child",
                "turn",
                Some(("parent", "turn")),
                "gpt-6.1-sol"
            )
            .is_err()
    );
    fixture
        .apply(&gateway, "parent", "turn", None, "inherit-b/gpt-6.1-terra")
        .unwrap();
    let recovered = fixture
        .apply(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(recovered["model"], "inherit-b/gpt-6.1-terra");
    mark_registry_unreliable(&fixture.registry).unwrap();
    fixture
        .apply(&gateway, "parent", "turn", None, "inherit-a/gpt-6.1-sol")
        .unwrap();
    assert!(
        fixture
            .apply(
                &gateway,
                "child",
                "turn",
                Some(("parent", "turn")),
                "gpt-6.1-sol"
            )
            .is_err()
    );
}

#[test]
fn identified_child_with_conflicting_metadata_does_not_fall_back() {
    let fixture = Fixture::new();
    let gateway = gateway();
    let headers = vec![
        ("x-openai-subagent".into(), "collab_spawn".into()),
        ("x-codex-parent-thread-id".into(), "parent-a".into()),
        ("x-codex-turn-metadata".into(), json!({"thread_id":"child","turn_id":"turn","parent_thread_id":"parent-b","parent_turn_id":"turn"}).to_string()),
    ];
    let mut request = json!({"model":"gpt-6.1-sol"});
    assert!(
        prepare_at(
            &gateway,
            &ToolId::Codex,
            &mut request,
            ProxySessionHeaders {
                client_identity: &headers,
                ..Default::default()
            },
            &fixture.registry,
            &fixture.home,
            &fixture.sqlite
        )
        .is_err()
    );
}

#[test]
fn a_recorded_child_turn_cannot_be_rebound_to_a_different_parent() {
    let fixture = Fixture::new();
    let gateway = gateway();
    fixture
        .apply(&gateway, "parent-a", "turn", None, "inherit-a/gpt-6.1-sol")
        .unwrap();
    fixture
        .apply(
            &gateway,
            "parent-b",
            "turn",
            None,
            "inherit-b/gpt-6.1-terra",
        )
        .unwrap();
    fixture
        .apply(
            &gateway,
            "child",
            "turn",
            Some(("parent-a", "turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert!(
        fixture
            .apply(
                &gateway,
                "child",
                "turn",
                Some(("parent-b", "turn")),
                "gpt-6.1-sol"
            )
            .is_err()
    );
}

#[test]
fn unavailable_parent_provider_does_not_fall_back_to_another_supplier() {
    let fixture = Fixture::new();
    let mut gateway = gateway();
    fixture
        .apply(&gateway, "parent", "turn", None, "inherit-b/gpt-6.1-terra")
        .unwrap();
    gateway.providers[1].enabled = false;
    assert!(
        fixture
            .apply(
                &gateway,
                "child",
                "turn",
                Some(("parent", "turn")),
                "gpt-6.1-sol"
            )
            .is_err()
    );
}

#[test]
fn spawn_tool_guidance_preserves_complete_identity_without_duplicate_policy() {
    let mut tools = json!([
        {"type":"namespace","name":"multi_agent_v1","tools":[
            {"type":"function","name":"spawn_agent","description":"Spawn a sub-agent.",
             "parameters":{"type":"object","properties":{"message":{"type":"string"}},"required":["message"],"additionalProperties":false}}]},
        {"type":"namespace","name":"multi_agent_v2","tools":[
            {"type":"function","name":"spawn_agent","description":"Spawn a sub-agent.",
             "parameters":{"type":"object","properties":{"task_name":{"type":"string"},"message":{"type":"string"}},"required":["task_name","message"],"additionalProperties":false}}]},
        {"type":"namespace","name":"unrelated","tools":[
            {"type":"function","name":"spawn_agent","description":"Unrelated tool."}]}
    ]);
    patch_spawn_tools(&mut tools, Some("group/inherit-group"), false, true);
    patch_spawn_tools(&mut tools, Some("group/inherit-group"), false, true);
    let description = tools[0]["tools"][0]["description"].as_str().unwrap();
    assert_eq!(description.matches(POLICY_MARKER).count(), 1);
    assert!(description.contains("group/inherit-group"));
    assert!(description.contains("agent_type=codex_plus_coordinator"));
    assert!(description.contains("agent_type=codex_plus_worker"));
    assert!(description.contains("agent_type=codex_plus_reviewer"));
    assert_eq!(
        tools[0]["tools"][0]["parameters"]["properties"]["agent_type"]["type"],
        "string"
    );
    assert_eq!(
        tools[1]["tools"][0]["parameters"]["properties"]["agent_type"]["type"],
        "string"
    );
    assert_eq!(tools[2]["tools"][0]["description"], "Unrelated tool.");

    let mut inherited_only = json!([{
        "type":"namespace","name":"multi_agent_v1","tools":[{
            "type":"function","name":"spawn_agent","description":"Spawn a sub-agent.",
            "parameters":{"type":"object","properties":{"message":{"type":"string"}},"required":["message"],"additionalProperties":false}
        }]
    }]);
    patch_spawn_tools(
        &mut inherited_only,
        Some("group/inherit-group"),
        false,
        false,
    );
    assert!(
        inherited_only[0]["tools"][0]["parameters"]["properties"]
            .get("agent_type")
            .is_none()
    );
}

#[test]
fn metadata_thread_id_precedes_an_opaque_session_id() {
    let fixture = Fixture::new();
    let gateway = gateway();
    let metadata = json!({"thread_id":"parent","turn_id":"turn"}).to_string();
    let headers = vec![("x-codex-turn-metadata".into(), metadata)];
    let mut request = json!({"model":"inherit-b/gpt-6.1-terra"});
    prepare_at(
        &gateway,
        &ToolId::Codex,
        &mut request,
        ProxySessionHeaders {
            session_id: Some("opaque-cache-key"),
            client_identity: &headers,
            ..Default::default()
        },
        &fixture.registry,
        &fixture.home,
        &fixture.sqlite,
    )
    .unwrap();
    let child = fixture
        .apply(
            &gateway,
            "child",
            "turn",
            Some(("parent", "turn")),
            "gpt-6.1-sol",
        )
        .unwrap();
    assert_eq!(child["model"], "inherit-b/gpt-6.1-terra");
}
