//! 路由组按 Agent 各自一份（#2972）：旧的共用路由组迁移、按 Agent 改、路由只看自己的、
//! 不可用成员（供应商没接入该 Agent / 已关闭）保留但不参与调用、删供应商时清掉所有份里的成员。
//!
//! 每个用例用自己的供应商 id 和组 id，会话固定、轮换进度这些进程内状态互不干扰。

use codex_plus_core::gateway::apply::{
    self, GroupInput, GroupSettingsInput, delete_group_for, reorder_group_members_for,
    save_group_for, save_group_settings_for, set_group_enabled_for,
};
use codex_plus_core::gateway::route;
use codex_plus_core::gateway::store::{
    AgentBinding, GatewayGroup, GatewayProvider, GatewaySettings, GatewayStore, GroupMember,
    GroupMode,
};
use codex_plus_core::settings::{RelayMode, RelayProfile, RelayProtocol};
use codex_plus_core::tools::ToolId;
use serde_json::{Value, json};

fn provider(id: &str, models: &[&str]) -> GatewayProvider {
    GatewayProvider::new(
        RelayProfile {
            id: id.to_string(),
            name: id.to_string(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::ChatCompletions,
            base_url: format!("https://{id}.example/v1"),
            api_key: format!("sk-{id}"),
            model_list: models.join("\n"),
            ..RelayProfile::default()
        },
        "manual",
    )
}

fn member(model: &str) -> GroupMember {
    GroupMember {
        model: model.to_string(),
        weight: 1,
    }
}

fn group(id: &str, members: &[&str]) -> GatewayGroup {
    GatewayGroup {
        id: id.to_string(),
        name: id.to_string(),
        members: members.iter().map(|model| member(model)).collect(),
        ..GatewayGroup::default()
    }
}

fn binding(model: &str) -> AgentBinding {
    AgentBinding {
        enabled: true,
        model: model.to_string(),
        token: "t".to_string(),
        ..AgentBinding::default()
    }
}

fn store_with(gateway: &GatewaySettings) -> (tempfile::TempDir, GatewayStore) {
    let temp = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(temp.path().join("gateway.json"));
    store.save(gateway).unwrap();
    (temp, store)
}

fn disk(store: &GatewayStore) -> Value {
    serde_json::from_str(&std::fs::read_to_string(&store.path).unwrap()).unwrap()
}

fn member_ids(groups: &[GatewayGroup], id: &str) -> Vec<String> {
    groups
        .iter()
        .find(|group| group.id == id)
        .map(|group| group.members.iter().map(|member| member.model.clone()).collect())
        .unwrap_or_default()
}

/// 升级前写的 gateway.json 只有共用的 `groups`：读进来每个 Agent 都沿用它，一个组都不丢；
/// 某个 Agent 第一次改时复制一份再改，别的 Agent 和磁盘上共用的那份原样不动。
#[test]
fn legacy_shared_groups_migrate_to_per_agent_copies_on_first_edit() {
    let temp = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(temp.path().join("gateway.json"));
    std::fs::write(
        &store.path,
        json!({
            "version": 4,
            "providers": [
                { "relay": { "id": "mig-a", "name": "A", "baseUrl": "https://a.example/v1", "modelList": "mig-m1\nmig-m2" } },
                { "relay": { "id": "mig-b", "name": "B", "baseUrl": "https://b.example/v1", "modelList": "mig-m1" } }
            ],
            "groups": [
                { "id": "mig-daily", "name": "日常", "mode": "rotate", "members": [{ "model": "mig-a/mig-m1" }, { "model": "mig-b/mig-m1" }] },
                { "id": "mig-future", "name": "新版", "mode": "someFutureMode", "members": [{ "model": "mig-m2" }] }
            ],
            "bindings": {
                "codex": { "enabled": true, "model": "group/mig-daily", "token": "t1" },
                "claude": { "enabled": true, "model": "group/mig-daily", "token": "t2" }
            }
        })
        .to_string(),
    )
    .unwrap();

    let loaded = store.load().unwrap();
    assert!(loaded.agent_groups.is_empty(), "读的时候不改结构");
    for agent in ["codex", "claude", "grok"] {
        let groups = loaded.groups_for(agent);
        assert_eq!(groups.len(), 2, "{agent} 沿用共用的路由组");
        assert_eq!(groups[0].mode, GroupMode::Rotate);
        assert!(!loaded.has_own_groups(agent));
    }

    // Codex 改「日常」：先复制共用的那份，再改它自己的。
    save_group_settings_for(
        &store,
        Some("codex"),
        &serde_json::from_value::<GroupSettingsInput>(json!({ "id": "mig-daily", "mode": "inOrder" })).unwrap(),
    )
    .unwrap();
    let gateway = store.load().unwrap();
    assert!(gateway.has_own_groups("codex"));
    assert!(!gateway.has_own_groups("claude"));
    assert_eq!(gateway.groups_for("codex").len(), 2, "复制了全部共用的组");
    assert_eq!(gateway.groups_for("codex")[0].mode, GroupMode::InOrder);
    assert_eq!(gateway.groups_for("claude")[0].mode, GroupMode::Rotate, "Claude 不受影响");

    let value = disk(&store);
    assert_eq!(value["groups"][0]["mode"], "rotate", "共用的那份原样留在磁盘上");
    assert_eq!(value["groups"][1]["mode"], "someFutureMode", "认不出的取值照旧写回");
    assert_eq!(value["agentGroups"]["codex"][0]["mode"], "inOrder");
    assert_eq!(
        value["agentGroups"]["codex"][1]["mode"], "someFutureMode",
        "复制出来的组里认不出的取值也从共用的那份带回去"
    );

    // Claude 删掉「新版」只删它自己的。
    delete_group_for(&store, Some("claude"), "mig-future").unwrap();
    let gateway = store.load().unwrap();
    assert_eq!(gateway.groups_for("claude").len(), 1);
    assert_eq!(gateway.groups_for("codex").len(), 2);
    assert_eq!(gateway.shared_groups().len(), 2, "共用的那份不动");
    assert_eq!(gateway.groups_for("grok").len(), 2, "没改过的 Agent 仍沿用共用的");

    // 单独配置过、一个组都不要：空列表不回落到共用的那份。
    delete_group_for(&store, Some("claude"), "mig-daily").unwrap();
    let gateway = store.load().unwrap();
    assert!(gateway.has_own_groups("claude"));
    assert!(gateway.groups_for("claude").is_empty());
}

/// 只改某个 Agent 的路由组：新建、排序、开关都落在它自己那份，组 id 全局不重复。
#[test]
fn edits_for_one_agent_do_not_touch_others() {
    let mut gateway = GatewaySettings::default();
    gateway.providers = vec![provider("own-a", &["own-m"]), provider("own-b", &["own-m"])];
    gateway.groups = vec![group("own-shared", &["own-a/own-m"])];
    let (_temp, store) = store_with(&gateway);

    let (_, id) = save_group_for(
        &store,
        Some("claude"),
        &GroupInput {
            name: "Claude 专用".to_string(),
            mode: GroupMode::InOrder,
            members: vec![member("own-a/own-m"), member("own-b/own-m")],
            ..GroupInput::default()
        },
    )
    .unwrap();
    // 同名再建一个给 Codex：id 不和 Claude 的撞。
    let (_, codex_id) = save_group_for(
        &store,
        Some("codex"),
        &GroupInput {
            name: "Claude 专用".to_string(),
            members: vec![member("own-b/own-m")],
            ..GroupInput::default()
        },
    )
    .unwrap();
    assert_ne!(id, codex_id, "组 id 全局不重复（会话固定、轮换进度按组 id 记）");

    reorder_group_members_for(
        &store,
        Some("claude"),
        &id,
        &["own-b/own-m".to_string(), "own-a/own-m".to_string()],
    )
    .unwrap();
    set_group_enabled_for(&store, Some("claude"), "own-shared", false).unwrap();

    let gateway = store.load().unwrap();
    assert_eq!(member_ids(&gateway.groups_for("claude"), &id), ["own-b/own-m", "own-a/own-m"]);
    assert!(gateway.groups_for("claude").iter().any(|group| group.id == "own-shared" && group.disabled));
    assert!(gateway.groups_for("codex").iter().any(|group| group.id == "own-shared" && !group.disabled));
    assert!(gateway.groups_for("codex").iter().all(|group| group.id != id));
    assert!(gateway.groups_for("grok").iter().all(|group| group.id != id && group.id != codex_id));
    // 改别的 Agent 的组：Codex 那份里没有 Claude 的组。
    assert!(set_group_enabled_for(&store, Some("codex"), &id, false).is_err());
}

#[test]
fn checked_group_edits_require_the_original_source_and_snapshot() {
    let mut gateway = GatewaySettings::default();
    let original = group("shared", &["a"]);
    gateway.groups = vec![original.clone()];
    gateway
        .agent_groups
        .insert("codex".into(), vec![group("shared", &["b"])]);
    let (_temp, store) = store_with(&gateway);
    let input = GroupInput {
        id: original.id.clone(),
        name: "renamed".into(),
        members: original.members.clone(),
        ..Default::default()
    };
    let save = |owner| apply::save_group_for_checked(&store, Some(owner), &input, Some(&original));
    assert!(save("codex").is_err());
    save("claude").unwrap();
    assert!(save("claude").is_err());
    delete_group_for(&store, Some("claude"), "shared").unwrap();
    assert!(save("claude").is_err());
    let saved = disk(&store);
    assert_eq!(saved["agentGroups"]["claude"], json!([]));
    assert_eq!(saved["agentGroups"]["codex"][0]["members"][0]["model"], "b");
}

/// 同一个组 id 在两个 Agent 里成员不同：各自的请求只按自己那份展开，模型列表也只列自己的组。
#[test]
fn routing_and_model_lists_use_each_agents_own_groups() {
    let mut gateway = GatewaySettings::default();
    gateway.providers = vec![provider("rt-a", &["rt-m"]), provider("rt-b", &["rt-n"])];
    gateway.groups = vec![group("rt-pair", &["rt-a/rt-m"])];
    gateway.bindings.insert("codex".into(), binding("group/rt-pair"));
    gateway.bindings.insert("claude".into(), binding("group/rt-pair"));
    gateway.bindings.insert("grok".into(), binding("group/rt-pair"));
    gateway
        .agent_groups
        .insert("claude".into(), vec![group("rt-pair", &["rt-b/rt-n"]), group("rt-claude-only", &["rt-b/rt-n"])]);

    let plan = route::resolve_plan(&gateway, &ToolId::Claude, "group/rt-pair", None).unwrap();
    let hits: Vec<_> = plan.candidates.iter().map(|c| (c.relay.id.clone(), c.upstream_model.clone())).collect();
    assert_eq!(hits, [("rt-b".to_string(), "rt-n".to_string())], "Claude 走自己的那份");
    let plan = route::resolve_plan(&gateway, &ToolId::Codex, "group/rt-pair", None).unwrap();
    let hits: Vec<_> = plan.candidates.iter().map(|c| (c.relay.id.clone(), c.upstream_model.clone())).collect();
    assert_eq!(hits, [("rt-a".to_string(), "rt-m".to_string())], "Codex 沿用共用的那份");

    let claude = codex_plus_core::gateway::server::exposed_models(&gateway, &ToolId::Claude);
    assert!(claude.iter().any(|model| model == "group/rt-claude-only"), "{claude:?}");
    let grok = codex_plus_core::gateway::server::exposed_models(&gateway, &ToolId::Grok);
    assert!(grok.iter().all(|model| model != "group/rt-claude-only"), "别的 Agent 看不到 Claude 的组：{grok:?}");
    // Claude 自己的组只在 Claude 那里能路由：Grok 那份里没有它，按「未知模型」改写成 Grok 的默认模型。
    let grok_plan = route::resolve_plan(&gateway, &ToolId::Grok, "group/rt-claude-only", None).unwrap();
    assert_ne!(grok_plan.group_id.as_deref(), Some("rt-claude-only"));
    assert!(grok_plan.candidates.iter().all(|c| c.relay.id != "rt-b"), "不展开成 Claude 的成员");
}

/// 供应商没接入该 Agent（「挑选」里取消）或被关闭：成员留在组里、标出原因、不参与调用；
/// 恢复后自动可用。删供应商时，共用的那份和各 Agent 自己的组里都把它的成员删掉。
#[test]
fn unavailable_members_stay_but_never_route_and_removed_providers_are_dropped() {
    let mut gateway = GatewaySettings::default();
    gateway.providers = vec![
        provider("na-a", &["na-m"]),
        provider("na-b", &["na-m"]),
        provider("na-c", &["na-solo"]),
    ];
    gateway.groups = vec![group("na-group", &["na-a/na-m", "na-b/na-m", "na-c/na-solo"])];
    let mut claude = binding("group/na-group");
    claude.pool_exclude = vec!["na-a".to_string()];
    gateway.bindings.insert("claude".into(), claude.clone());
    gateway.bindings.insert("codex".into(), binding("group/na-group"));
    gateway.agent_groups.insert(
        "codex".into(),
        vec![group("na-group", &["na-a/na-m", "na-b/na-m", "na-c/na-solo"])],
    );
    gateway.providers[1].enabled = false; // na-b 关了

    let reason = |gateway: &GatewaySettings, agent: &ToolId, model: &str| {
        let view = gateway.for_agent(agent);
        let binding = view.binding(agent).cloned().unwrap();
        route::member_unavailable_reason(&view, &binding, model)
    };
    assert_eq!(reason(&gateway, &ToolId::Claude, "na-a/na-m"), Some("未接入该 Agent"));
    assert_eq!(reason(&gateway, &ToolId::Claude, "na-b/na-m"), Some("供应商已关闭"));
    assert_eq!(reason(&gateway, &ToolId::Claude, "na-c/na-solo"), None);
    assert_eq!(reason(&gateway, &ToolId::Claude, "na-solo"), None, "裸模型名有人提供就可用");
    assert_eq!(reason(&gateway, &ToolId::Codex, "na-a/na-m"), None, "Codex 接入了 na-a");
    assert_eq!(reason(&gateway, &ToolId::Claude, "group/na-missing"), Some("模型组不存在"));
    assert_eq!(reason(&gateway, &ToolId::Claude, "na-c/*"), None);
    assert_eq!(reason(&gateway, &ToolId::Claude, "na-b/*"), Some("供应商已关闭"));

    // 不参与实际调用：Claude 只剩 na-c。
    let plan = route::resolve_plan(&gateway, &ToolId::Claude, "group/na-group", None).unwrap();
    let relays: Vec<_> = plan.candidates.iter().map(|c| c.relay.id.clone()).collect();
    assert_eq!(relays, ["na-c"]);
    // 成员原样保留。
    assert_eq!(gateway.groups_for("claude")[0].members.len(), 3);

    // 重新接入、重新打开后自动可用。
    let mut restored = gateway.clone();
    restored.providers[1].enabled = true;
    restored.bindings.get_mut("claude").unwrap().pool_exclude.clear();
    assert_eq!(reason(&restored, &ToolId::Claude, "na-a/na-m"), None);
    assert_eq!(reason(&restored, &ToolId::Claude, "na-b/na-m"), None);
    let plan = route::resolve_plan(&restored, &ToolId::Claude, "group/na-group", None).unwrap();
    let relays: Vec<_> = plan.candidates.iter().map(|c| c.relay.id.clone()).collect();
    assert_eq!(relays, ["na-a", "na-b", "na-c"]);

    // 删 na-a：共用的那份和 Codex 自己的都去掉它的成员。
    let (_temp, store) = store_with(&restored);
    let removed = apply::delete_provider(&store, "na-a").unwrap();
    assert_eq!(member_ids(&removed.groups_for("claude"), "na-group"), ["na-b/na-m", "na-c/na-solo"]);
    assert_eq!(member_ids(&removed.groups_for("codex"), "na-group"), ["na-b/na-m", "na-c/na-solo"]);
    let value = disk(&store);
    assert_eq!(value["groups"][0]["members"].as_array().unwrap().len(), 2);
    assert_eq!(value["agentGroups"]["codex"][0]["members"].as_array().unwrap().len(), 2);
}

/// 按 Agent 换过视角的设置只能读：存回去会把共用的那份顶掉，store 直接拒绝。
#[test]
fn scoped_settings_cannot_be_saved() {
    let mut gateway = GatewaySettings::default();
    gateway.groups = vec![group("sc-shared", &["x"])];
    gateway.agent_groups.insert("claude".into(), vec![group("sc-claude", &["y"])]);
    let (_temp, store) = store_with(&gateway);

    let scoped = gateway.clone().into_agent_scope(&ToolId::Claude);
    assert_eq!(scoped.groups[0].id, "sc-claude");
    assert_eq!(scoped.shared_groups()[0].id, "sc-shared");
    assert_eq!(scoped.groups_for("codex")[0].id, "sc-shared", "换过视角还能查别的 Agent");
    assert_eq!(scoped.for_agent(&ToolId::Codex).groups[0].id, "sc-shared");
    assert!(store.save(&scoped).is_err());
    assert_eq!(store.load().unwrap().groups[0].id, "sc-shared");
    // 没单独配置过的 Agent 不复制：原样借用。
    assert!(matches!(gateway.for_agent(&ToolId::Codex), std::borrow::Cow::Borrowed(_)));
    // Claude Desktop 完整功能模式的内部绑定和 Claude Desktop 共用一份。
    gateway.agent_groups.insert("claude-desktop".into(), vec![group("sc-desktop", &["z"])]);
    assert_eq!(gateway.groups_for("claude-desktop-local")[0].id, "sc-desktop");
}


#[test]
fn selected_agents_follow_one_source_without_copying_received_groups() {
    let mut gateway = GatewaySettings::default();
    gateway.groups = vec![group("legacy", &["old"])];
    gateway.agent_groups.insert("claude".into(), vec![group("private", &["x"])]);
    let (_temp, store) = store_with(&gateway);
    let mut input = GroupInput {
        name: "Team".into(),
        members: vec![member("first"), member("second")],
        shared_with: Some(vec!["claude".into(), "claude-desktop-local".into(), "claude".into()]),
        ..GroupInput::default()
    };
    let (gateway, id) = save_group_for(&store, Some("codex"), &input).unwrap();
    assert_eq!(disk(&store)["agentGroups"]["codex"][1]["sharedWith"], json!(["claude", "claude-desktop"]));
    assert_eq!(gateway.groups_for("claude")[0].id, "private");
    assert_eq!(gateway.groups_for("claude")[1].id, id);
    assert_eq!(gateway.groups_for("grok").len(), 1);
    assert_eq!(gateway.groups_for("claude-desktop-local")[1].id, id);
    assert!(!gateway.has_own_groups("claude-desktop"));
    let scoped = gateway.for_agent(&ToolId::Claude);
    assert_eq!(scoped.for_agent(&ToolId::Grok).groups, gateway.groups);
    assert_eq!(scoped.for_agent(&ToolId::Codex).groups.len(), 2);
    set_group_enabled_for(&store, Some("claude-desktop"), "legacy", false).unwrap();
    assert_eq!(disk(&store)["agentGroups"]["claude-desktop"].as_array().unwrap().len(), 1);
    assert!(set_group_enabled_for(&store, Some("claude"), &id, false).is_err());
    assert!(delete_group_for(&store, Some("claude"), &id).is_err());
    input.id = id.clone();
    input.name = "Team renamed".into();
    input.shared_with = None;
    assert!(save_group_for(&store, Some("claude"), &input).is_err());
    save_group_for(&store, Some("codex"), &input).unwrap();
    reorder_group_members_for(&store, Some("codex"), &id, &["second".into(), "first".into()]).unwrap();
    let updated = set_group_enabled_for(&store, Some("codex"), &id, false).unwrap();
    for agent in ["codex", "claude", "claude-desktop"] {
        let groups = updated.groups_for(agent);
        assert_eq!(groups[1].name, "Team renamed");
        assert!(groups[1].disabled);
        assert_eq!(member_ids(&groups, &id), ["second", "first"]);
    }
    input.shared_with = Some(vec![]);
    let (private, _) = save_group_for(&store, Some("codex"), &input).unwrap();
    assert_eq!(private.groups_for("claude").len(), 1);
    assert_eq!(private.groups_for("codex").len(), 2);
    assert!(disk(&store)["agentGroups"]["codex"][1].get("sharedWith").is_none());
    input.shared_with = Some(vec!["claude".into()]);
    save_group_for(&store, Some("codex"), &input).unwrap();
    let deleted = delete_group_for(&store, Some("codex"), &id).unwrap();
    assert_eq!(deleted.groups_for("claude").as_ref(), &[group("private", &["x"])]);
    assert_eq!(deleted.groups, gateway.groups);
}

#[test]
fn sharing_conflicts_are_atomic_in_both_directions() {
    let mut gateway = GatewaySettings::default();
    gateway.groups = vec![group("legacy", &["x"])];
    gateway.agent_groups.insert("claude".into(), vec![group("daily", &["x"])]);
    let (_temp, store) = store_with(&gateway);
    let before = disk(&store);
    let mut input = GroupInput {
        name: " DAILY ".into(),
        members: vec![member("other")],
        shared_with: Some(vec!["grok".into(), "claude".into()]),
        ..GroupInput::default()
    };
    assert!(save_group_for(&store, Some("codex"), &input).is_err());
    input.id = "legacy".into();
    input.name = "renamed".into();
    assert!(save_group_for(&store, Some("codex"), &input).is_err());
    assert_eq!(before, disk(&store));
    input.id.clear();
    save_group_for(&store, Some("codex"), &input).unwrap();
    let saved = disk(&store);
    input.shared_with = Some(vec!["claude".into()]);
    assert!(save_group_for(&store, Some("claude-desktop"), &input).is_err());
    input.shared_with = None;
    assert!(save_group_for(&store, Some("claude"), &input).is_err());
    assert_eq!(saved, disk(&store));
}

#[test]
fn shared_groups_route_only_through_the_receiving_agents_pool() {
    let mut gateway = GatewaySettings::default();
    gateway.providers = vec![provider("share-a", &["a"]), provider("share-b", &["b"]), provider("share-c", &["c"])];
    gateway.providers[2].enabled = false;
    gateway.bindings.insert("codex".into(), binding("group/team-pool"));
    let mut claude = binding("group/team-pool");
    claude.pool_exclude = vec!["share-a".into()];
    gateway.bindings.insert("claude".into(), claude);
    let (_temp, store) = store_with(&gateway);
    let (shared, _) = save_group_for(&store, Some("codex"), &GroupInput {
        name: "team-pool".into(),
        members: vec![member("share-a/a"), member("share-a/*"), member("share-c/c"), member("share-b/b")],
        shared_with: Some(vec!["claude".into()]),
        image_input_model: Some("share-a/a".into()),
        ..GroupInput::default()
    }).unwrap();
    assert_eq!(shared.bindings, gateway.bindings);
    let plan = route::resolve_plan(&shared, &ToolId::Claude, "group/team-pool", None).unwrap();
    assert_eq!(plan.group_id.as_deref(), Some("team-pool"));
    assert_eq!(plan.candidates.len(), 1);
    assert_eq!(plan.candidates[0].relay.id, "share-b");
    let image = json!({"input": [{"role": "user", "content": [{"type": "input_image", "image_url": "data:image/png;base64,AAAA"}]}]});
    assert!(route::resolve_plan_for_request(&shared, &ToolId::Claude, "group/team-pool", None, &image).is_err());
    let plan = route::resolve_plan_for_request(&shared, &ToolId::Codex, "group/team-pool", None, &image).unwrap();
    assert_eq!(plan.candidates[0].relay.id, "share-a");
    assert_eq!(shared.groups_for("claude")[0].members.len(), 4);
    assert!(!shared.has_own_groups("claude"));
}
