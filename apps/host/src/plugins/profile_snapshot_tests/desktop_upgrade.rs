use super::{boot_packaged_profile, call_plugin_json, HostProfile};
use agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID;
use agistack_runtime::{
    scoped_api::service::GuestServiceGate, PluginManifestV2, PrincipalContext, RuntimeResult,
    ScopedHostApi, ZeroPrivilegePlugin,
};
use serde_json::json;
use std::sync::Arc;

struct LocalAgent(PluginManifestV2);

const DISPATCH: &str = "event:request:agent.execution.dispatch";
const CONTROL: &str = "event:request:agent.execution.control";

fn before_follow_up_and_starters() -> PluginManifestV2 {
    let mut agent = agistack_agent_runtime::legacy_agent_manifest();
    agent
        .routes
        .retain(|r| !matches!(r.path.as_str(), "/sessions/{id}/follow-up" | "/starters"));
    agent.permissions.required.retain(|c| {
        !matches!(
            c.as_str(),
            "route:register:/sessions/{id}/follow-up"
                | "route:register:/starters"
                | "event:request:cua.permission.check"
                | "event:request:cua.permission.review"
                | "event:request:opensky.sharing.check"
        )
    });
    agent
        .events
        .handles
        .retain(|e| e.topic != "agent.command.suggest_schedule_title");
    agent
        .permissions
        .required
        .retain(|c| c != "event:handle:agent.command.suggest_schedule_title");
    let schema = agent.settings.schema.as_mut().unwrap();
    schema["properties"]["preset"]
        .as_object_mut()
        .unwrap()
        .remove("x-preserve-explicit");
    agent
}

pub(super) fn local_agent_manifest() -> PluginManifestV2 {
    let mut agent = before_follow_up_and_starters();
    agent.version = "0.2.5".into();
    agent.runtime.parallel = false;
    agent
        .permissions
        .required
        .retain(|cap| cap != DISPATCH && cap != CONTROL);
    agent
}

#[async_trait::async_trait]
impl GuestServiceGate for LocalAgent {
    async fn select(&self, _: PrincipalContext, op: &str) -> RuntimeResult<String> {
        assert!(self.0.permissions.required.iter().any(|cap| cap == op));
        Ok(self.0.id.strip_prefix("agistack.").unwrap().into())
    }
}

#[async_trait::async_trait]
impl ZeroPrivilegePlugin for LocalAgent {
    fn manifest(&self) -> PluginManifestV2 {
        self.0.clone()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        host.activate_guest_service(Arc::new(Self(self.manifest())))
            .await
    }
}

#[tokio::test]
async fn desktop_upgrade_preserves_the_original_agent_and_cua_grants_on_both_040_and_041() {
    for version in ["0.4.0", "0.4.1"] {
        let temp = tempfile::tempdir().unwrap();
        let manager = boot_packaged_profile(HostProfile::Desktop, temp.path()).await;
        let kernel = manager.kernel();
        let summaries = kernel.service_contract_summaries();
        let mut agent = agistack_agent_runtime::legacy_agent_manifest();
        agent.permissions.required.retain(|cap| {
            !matches!(
                cap.as_str(),
                "event:request:cua.permission.check"
                    | "event:request:cua.permission.review"
                    | "event:request:opensky.sharing.check"
            )
        });
        let mut cua = agistack_cua_plugin::legacy_manifest();
        cua.runtime.desktop_helper = None;
        cua.events.handles.retain(|e| {
            !matches!(
                e.topic.as_str(),
                "cua.permission.check" | "cua.permission.review"
            )
        });
        cua.permissions.required.retain(|cap| {
            !matches!(
                cap.as_str(),
                "event:handle:cua.permission.check" | "event:handle:cua.permission.review"
            )
        });
        for (service, mut manifest, legacy) in [
            (
                "agent-runtime",
                agent,
                agistack_agent_runtime::legacy_service_manifest("desktop", version),
            ),
            (
                "cua",
                cua,
                agistack_cua_plugin::legacy_service_manifest("desktop", version),
            ),
        ] {
            manifest.version = version.into();
            assert_eq!(legacy.unwrap(), manifest);
            let old = summaries[service]
                .iter()
                .filter(|s| s.contract_version == "1.0.0")
                .collect::<Vec<_>>();
            assert_eq!(old.len(), 1);
            assert_eq!(old[0].legacy_versions, ["0.4.0", "0.4.1"]);
            kernel.preflight_guest_service(&manifest).unwrap();
            let mut contracts = agistack_runtime::CompatibilityContracts::default();
            contracts
                .service_contracts
                .insert(service.into(), "^1.1.0".into());
            assert!(kernel
                .preflight_guest_service_with_contracts(&manifest, &contracts)
                .is_err());
            contracts
                .service_contracts
                .insert(service.into(), "^1.0.0".into());
            kernel
                .record_verified_package_contracts(&manifest, &contracts)
                .unwrap();
            let mut unknown = manifest.clone();
            unknown.version = "0.4.2".into();
            assert!(kernel.preflight_guest_service(&unknown).is_err());
            let mut widened = manifest.clone();
            widened
                .permissions
                .required
                .push("event:request:cua.permission.check".into());
            assert!(kernel
                .preflight_guest_service_with_contracts(&widened, &contracts)
                .is_err());
            kernel
                .mount_plugin(Arc::new(LocalAgent(manifest.clone())), None, None)
                .await
                .unwrap();
            manifest.permissions.required.sort_unstable();
            assert_eq!(
                kernel.permissions().plugin_grants(&manifest.id),
                manifest.permissions.required
            );
        }
        kernel.dispose().await;
    }
}

#[tokio::test]
async fn desktop_upgrade_keeps_local_chat_without_granting_execution_routing() {
    let temp = tempfile::tempdir().unwrap();
    let manager = boot_packaged_profile(HostProfile::Desktop, temp.path()).await;
    let kernel = manager.kernel();
    let mut agent = agistack_agent_runtime::legacy_agent_manifest();
    agent.version = "0.2.5".into();
    agent.permissions.required.retain(|cap| cap != DISPATCH);
    assert!(kernel.preflight_guest_service(&agent).is_err());
    let mut agent = local_agent_manifest();
    kernel.preflight_guest_service(&agent).unwrap();
    let mut previous = before_follow_up_and_starters();
    let current = agistack_agent_runtime::legacy_agent_manifest();
    assert_eq!(previous.routes.len() + 2, current.routes.len());
    assert_eq!(
        previous.permissions.required.len() + 6,
        current.permissions.required.len()
    );
    previous.version = "0.3.14".into();
    kernel.preflight_guest_service(&previous).unwrap();
    for cap in [
        "event:request:cua.permission.check",
        "event:request:cua.permission.review",
        "event:request:opensky.sharing.check",
        "route:register:/sessions/{id}/follow-up",
        "route:register:/starters",
    ] {
        let mut extra_grant = previous.clone();
        extra_grant.permissions.required.push(cap.into());
        assert!(kernel.preflight_guest_service(&extra_grant).is_err());
    }
    previous.version = "0.2.6".into();
    previous.runtime.parallel = false;
    kernel.preflight_guest_service(&previous).unwrap();
    previous.runtime.parallel = true;
    for version in ["0.3.0", "0.3.1", "0.3.2", "0.3.3", "0.3.4", "0.3.5"] {
        previous.version = version.into();
        kernel.preflight_guest_service(&previous).unwrap();
    }
    previous.permissions.required.push("sandbox:exec".into());
    assert!(kernel.preflight_guest_service(&previous).is_err());
    let mut invalid = agent.clone();
    invalid.runtime.parallel = true;
    assert!(kernel.preflight_guest_service(&invalid).is_err());
    invalid = agent.clone();
    invalid.routes[0].permission = None;
    assert!(kernel.preflight_guest_service(&invalid).is_err());
    invalid = agent.clone();
    invalid.permissions.required.push("sandbox:exec".into());
    assert!(kernel.preflight_guest_service(&invalid).is_err());
    invalid = agent.clone();
    invalid.version = "0.2.6".into();
    assert!(kernel.preflight_guest_service(&invalid).is_err());

    agent.version = "0.2.4-local.1".into();
    let _fiber = kernel
        .mount_plugin(Arc::new(LocalAgent(agent)), None, None)
        .await
        .unwrap();
    for cap in [
        DISPATCH,
        CONTROL,
        "event:request:cua.permission.check",
        "event:request:cua.permission.review",
        "event:request:opensky.sharing.check",
        "route:register:/sessions/{id}/follow-up",
        "route:register:/starters",
    ] {
        assert!(kernel
            .permissions()
            .check_plugin_capability(AGENT_RUNTIME_PLUGIN_ID, "default", cap)
            .is_err());
    }
    let (status, session) = call_plugin_json(
        kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "POST",
        "/sessions",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 200);
    let sid = session["session_id"].as_str().unwrap();
    for (action, body) in [
        ("messages", json!({"message":"hello"})),
        ("cancel", json!({})),
    ] {
        let (status, _) = call_plugin_json(
            kernel,
            AGENT_RUNTIME_PLUGIN_ID,
            "POST",
            &format!("/sessions/{sid}/{action}"),
            Some(body),
        )
        .await;
        assert_eq!(status, 200, "{action}");
    }
    kernel.dispose().await;
}

#[tokio::test]
async fn desktop_upgrade_accepts_only_the_original_polling_bot_contracts() {
    let temp = tempfile::tempdir().unwrap();
    let manager = boot_packaged_profile(HostProfile::Desktop, temp.path()).await;
    let kernel = manager.kernel();
    let v0_4_0_routes = [
        "/bootstrap",
        "/sections",
        "/privacy/release",
        "/rooms/stop",
        "/rooms/todos",
        "/rooms/tasks",
        "/rooms/goal",
        "/memories/journal",
        "/memories/undo",
        "/search",
        "/side",
        "/side/{id}",
        "/usage",
        "/bots/batch-model",
    ];
    let mut bot_v0_3 = agistack_bot::legacy_manifest();
    bot_v0_3
        .routes
        .retain(|route| !v0_4_0_routes.contains(&route.path.as_str()));
    bot_v0_3.permissions.required.retain(|cap| {
        cap.strip_prefix("route:register:")
            .is_none_or(|path| !v0_4_0_routes.contains(&path))
    });
    for version in [
        "0.3.0", "0.3.1", "0.3.2", "0.3.3", "0.3.4", "0.3.5", "0.3.6", "0.3.7",
    ] {
        bot_v0_3.version = version.into();
        kernel.preflight_guest_service(&bot_v0_3).unwrap();
        let mut invalid = bot_v0_3.clone();
        invalid.permissions.required.push("sandbox:exec".into());
        assert!(kernel.preflight_guest_service(&invalid).is_err());
    }
    let mut mutated_0_3_7 = bot_v0_3.clone();
    mutated_0_3_7.version = "0.3.7".into();
    let bootstrap_route = agistack_bot::legacy_manifest()
        .routes
        .into_iter()
        .find(|route| route.path == "/bootstrap")
        .unwrap();
    mutated_0_3_7.routes.push(bootstrap_route);
    mutated_0_3_7
        .permissions
        .required
        .push("route:register:/bootstrap".into());
    assert!(kernel.preflight_guest_service(&mutated_0_3_7).is_err());
    for unknown in ["0.3.8", "0.3.9"] {
        bot_v0_3.version = unknown.into();
        assert!(kernel.preflight_guest_service(&bot_v0_3).is_err());
    }

    // 0.2.4 is the signed non-parallel V2 release: same 29 routes and V2 events as 0.3.x, parallel = false.
    let mut bot_v0_2_4 = bot_v0_3.clone();
    bot_v0_2_4.version = "0.2.4".into();
    bot_v0_2_4.runtime.parallel = false;
    kernel.preflight_guest_service(&bot_v0_2_4).unwrap();
    let mut invalid_v0_2_4 = bot_v0_2_4.clone();
    invalid_v0_2_4.runtime.parallel = true;
    assert!(kernel.preflight_guest_service(&invalid_v0_2_4).is_err());
    invalid_v0_2_4 = bot_v0_2_4.clone();
    invalid_v0_2_4
        .permissions
        .required
        .push("sandbox:exec".into());
    assert!(kernel.preflight_guest_service(&invalid_v0_2_4).is_err());
    bot_v0_2_4.version = "0.2.5".into();
    assert!(kernel.preflight_guest_service(&bot_v0_2_4).is_err());

    let mut bot = bot_v0_3;
    bot.routes.retain(|route| route.path != "/stream");
    bot.events
        .publishes
        .retain(|event| event.topic == "bot.v1.changed");
    bot.events
        .subscribes
        .retain(|event| event.topic == "host.plugin.activated");
    let mut agent = agistack_bot_agent_bridge::legacy_bridge_manifest();
    agent
        .permissions
        .required
        .retain(|cap| cap != "storage:journal:self");
    agent.events.publishes.clear();
    let mut acp = agistack_bot_acp::legacy_bridge_manifest();
    acp.events.publishes.clear();

    // The old Agent bridge used KV only. The ACP bridge already required a journal.
    for (mut package, last_patch) in [(bot, 3), (agent, 2), (acp, 2)] {
        package.runtime.parallel = false;
        package
            .permissions
            .required
            .retain(|cap| !cap.contains("bot.v2.") && cap != "route:register:/stream");
        for patch in 1..=last_patch {
            package.version = format!("0.2.{patch}");
            kernel.preflight_guest_service(&package).unwrap();
            let mut invalid = package.clone();
            invalid.runtime.parallel = true;
            assert!(kernel.preflight_guest_service(&invalid).is_err());
            invalid = package.clone();
            invalid.permissions.required.push("sandbox:exec".into());
            assert!(kernel.preflight_guest_service(&invalid).is_err());
        }
        for patch in [0, last_patch + 1] {
            package.version = format!("0.2.{patch}");
            assert!(kernel.preflight_guest_service(&package).is_err());
        }
    }
    kernel.dispose().await;
}

#[tokio::test]
async fn desktop_upgrade_accepts_only_the_old_empty_workspace_schema() {
    let temp = tempfile::tempdir().unwrap();
    let manager = boot_packaged_profile(HostProfile::Desktop, temp.path()).await;
    let kernel = manager.kernel();
    let mut workspace = agistack_dev_workspace::build_manifest();
    workspace.version = "0.2.3-local.1".into();
    workspace.settings.schema = Some(json!({"type":"object","properties":{}}));
    assert!(kernel.preflight_guest_service(&workspace).is_err());
    workspace.runtime.parallel = false;
    kernel.preflight_guest_service(&workspace).unwrap();
    workspace.settings.schema =
        Some(json!({"type":"object","properties":{"path":{"type":"string"}}}));
    assert!(kernel.preflight_guest_service(&workspace).is_err());
    kernel.dispose().await;
}

#[tokio::test]
async fn standalone_workflow_and_orchestration_reject_legacy_host_service_delegation() {
    let temp = tempfile::tempdir().unwrap();
    let manager = boot_packaged_profile(HostProfile::Desktop, temp.path()).await;
    let kernel = manager.kernel();
    for (raw_toml, legacy_topic) in [
        (
            include_str!("../../../../../plugins/agistack.workflows/agistack-plugin.toml"),
            "event:request:host.service.workflows",
        ),
        (
            include_str!("../../../../../plugins/agistack.orchestration/agistack-plugin.toml"),
            "event:request:host.service.orchestration",
        ),
    ] {
        let mut manifest: PluginManifestV2 = toml::from_str(raw_toml).unwrap();
        kernel.preflight_guest_service(&manifest).unwrap();
        manifest.permissions.required.push(legacy_topic.into());
        assert!(
            kernel.preflight_guest_service(&manifest).is_err(),
            "{} must reject removed host service delegation {legacy_topic}",
            manifest.id
        );
    }
    kernel.dispose().await;
}

#[tokio::test]
async fn pre_journal_edge_keeps_its_original_capabilities_only() {
    let temp = tempfile::tempdir().unwrap();
    let manager = boot_packaged_profile(HostProfile::Desktop, temp.path()).await;
    let kernel = manager.kernel();
    let mut old = agistack_cloud_edge::legacy_manifest();
    kernel.preflight_guest_service(&old).unwrap();
    assert!(old
        .permissions
        .required
        .iter()
        .any(|p| p == "storage:journal:self"));
    old.permissions
        .required
        .retain(|p| p != "storage:journal:self");
    assert!(kernel.preflight_guest_service(&old).is_err());
    for version in ["0.2.0", "0.2.1"] {
        let mut previous = old.clone();
        previous.version = version.into();
        kernel.preflight_guest_service(&previous).unwrap();
        previous.permissions.required.push("sandbox:exec".into());
        assert!(kernel.preflight_guest_service(&previous).is_err());
    }
}

#[tokio::test]
async fn memory_graph_upgrade_requires_standalone_package_on_packaged_desktop() {
    use agistack_memory_graph_plugin::{legacy_service_manifest, legacy_service_v04_manifest};
    let temp = tempfile::tempdir().unwrap();
    let manager = boot_packaged_profile(HostProfile::Desktop, temp.path()).await;
    let kernel = manager.kernel();
    let raw: serde_json::Value = toml::from_str(include_str!(
        "../../../../../plugins/agistack.memory-graph/agistack-plugin.toml"
    ))
    .unwrap();
    let contracts = agistack_runtime::CompatibilityContracts::from_manifest_value(&raw).unwrap();
    assert!(contracts
        .required_capabilities
        .iter()
        .any(|c| c == "host_port:memory_graph"));
    let standalone: PluginManifestV2 = serde_json::from_value(raw).unwrap();
    kernel
        .preflight_guest_service_with_contracts(&standalone, &contracts)
        .unwrap();
    // Native adapter regression tests register a test-only service. A packaged
    // profile must never silently grant that retired delegation to an old guest.
    for legacy in [legacy_service_v04_manifest(), legacy_service_manifest()] {
        assert!(kernel.preflight_guest_service(&legacy).is_err());
    }
    kernel.dispose().await;
}

#[tokio::test]
async fn desktop_upgrade_retains_read_only_permission_contract_without_review_authority() {
    let temp = tempfile::tempdir().unwrap();
    let pm = boot_packaged_profile(HostProfile::Desktop, temp.path()).await;
    let kernel = pm.kernel();
    for (name, current) in [
        (
            "agent-runtime",
            agistack_agent_runtime::legacy_agent_manifest(),
        ),
        ("cua", agistack_cua_plugin::legacy_manifest()),
    ] {
        let mut previous = current.clone();
        previous
            .events
            .handles
            .retain(|e| e.topic != "cua.permission.review");
        previous
            .permissions
            .required
            .retain(|p| !p.ends_with(":cua.permission.review"));
        assert_ne!(current.permissions.required, previous.permissions.required);
        let mut contracts = agistack_runtime::CompatibilityContracts::default();
        contracts
            .service_contracts
            .insert(name.into(), "^1.1.0".into());
        kernel
            .preflight_guest_service_with_contracts(&previous, &contracts)
            .unwrap();
        // A review-enabled guest cannot claim the exact read-only service.
        contracts
            .service_contracts
            .insert(name.into(), "=1.1.0".into());
        assert!(kernel
            .preflight_guest_service_with_contracts(&current, &contracts)
            .is_err());
        contracts
            .service_contracts
            .insert(name.into(), "^1.2.0".into());
        assert!(kernel
            .preflight_guest_service_with_contracts(&previous, &contracts)
            .is_err());
        kernel
            .preflight_guest_service_with_contracts(&current, &contracts)
            .unwrap();
    }
}
