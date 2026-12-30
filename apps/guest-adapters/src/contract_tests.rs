//! Lazy service contract preflight and fail-closed verification tests.
#[cfg(any(
    feature = "bot",
    feature = "cloud-sandbox",
    feature = "llm-router",
    all(feature = "dev-workspace", feature = "cloud-edge")
))]
use super::*;

#[cfg(feature = "bot")]
mod bot_contract_tests {
    use super::*;
    use agistack_runtime::PluginFactory;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn host_kernel_advertises_all_bot_contract_revisions_lazily() {
        let kernel = HostKernel::new("desktop");
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_cb = loads.clone();
        kernel
            .register_guest_adapter_with_contracts(
                agistack_bot::manifest(),
                bot_service_contracts("desktop"),
                move || {
                    loads_cb.fetch_add(1, Ordering::SeqCst);
                    Arc::new(agistack_bot::BotFactory::default())
                },
            )
            .unwrap();
        let summaries = kernel.service_contract_summaries();
        let versions: Vec<&str> = summaries["bot"]
            .iter()
            .map(|s| s.contract_version.as_str())
            .collect();
        assert_eq!(versions, vec!["2.1.0", "2.0.0", "1.1.0", "1.0.0"]);

        // Undeclared pre-contract 0.3.7 passes, undeclared unknown 0.3.8 fails,
        // and explicit service_contracts.bot = "^2.0.0" on 0.3.8 passes — all lazily.
        let v037 = agistack_bot::BotFactory::default()
            .legacy_guest_contract("desktop", "0.3.7")
            .unwrap();
        kernel.preflight_guest_service(&v037).unwrap();
        let mut v038 = v037.clone();
        v038.version = "0.3.8".into();
        assert!(kernel.preflight_guest_service(&v038).is_err());
        let mut explicit_20 = agistack_runtime::CompatibilityContracts::default();
        explicit_20
            .service_contracts
            .insert("bot".into(), "^2.0.0".into());
        kernel
            .preflight_guest_service_with_contracts(&v038, &explicit_20)
            .unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 0);

        // Recording verified explicit contracts preserves runtime service lookups
        // (`retains_policy`, `policy_journal`) for 0.3.8 without weakening
        // undeclared `preflight_guest_service(&v038)` or allowing tampering.
        kernel
            .record_verified_package_contracts(&v038, &explicit_20)
            .unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 0);
        assert!(kernel.preflight_guest_service(&v038).is_err());
        assert!(kernel.retains_policy(&v038).is_ok());
        assert!(kernel.policy_journal(&v038).is_ok());
        assert_eq!(loads.load(Ordering::SeqCst), 1);

        let mut tampered_038 = v038.clone();
        tampered_038
            .permissions
            .required
            .push("sandbox:exec".into());
        assert!(kernel.retains_policy(&tampered_038).is_err());
    }
}

#[cfg(feature = "cloud-sandbox")]
mod cloud_sandbox_contract_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn host_kernel_advertises_cloud_sandbox_026_and_legacy_025_lazily() {
        let kernel = HostKernel::new("desktop");
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_cb = loads.clone();
        register_cloud_sandbox_adapter(&kernel, move || {
            loads_cb.fetch_add(1, Ordering::SeqCst);
            Arc::new(agistack_cloud_sandbox::CloudSandboxFactory::new(
                "agistack/execd:latest",
                DockerHardeningPolicy::default(),
            ))
        })
        .unwrap();

        let summaries = kernel.service_contract_summaries();
        let versions: Vec<&str> = summaries["cloud-sandbox"]
            .iter()
            .map(|s| s.contract_version.as_str())
            .collect();
        assert_eq!(versions, vec!["0.2.6", "0.2.5"]);
        assert_eq!(summaries["cloud-sandbox"][1].legacy_versions, vec!["0.2.5"]);

        // New Stage 2B plugin declaring cloud-sandbox = "^0.2.6" passes lazily.
        let current = agistack_cloud_sandbox::manifest();
        let mut req_026 = agistack_runtime::CompatibilityContracts::default();
        req_026
            .service_contracts
            .insert("cloud-sandbox".into(), "^0.2.6".into());
        kernel
            .preflight_guest_service_with_contracts(&current, &req_026)
            .unwrap();

        // Published legacy 0.2.5 plugin without explicit service_contracts still passes lazily.
        let mut legacy_025 = current.clone();
        legacy_025.version = "0.2.5".into();
        if let Some(defaults) = legacy_025.settings.defaults.as_object_mut() {
            defaults.remove("persistence_mode");
        }
        kernel.preflight_guest_service(&legacy_025).unwrap();

        // Higher contract requirement fails closed; tampered permissions fail closed.
        let mut req_027 = agistack_runtime::CompatibilityContracts::default();
        req_027
            .service_contracts
            .insert("cloud-sandbox".into(), "^0.2.7".into());
        assert!(kernel
            .preflight_guest_service_with_contracts(&current, &req_027)
            .is_err());

        let mut tampered = current.clone();
        tampered.permissions.required.push("sandbox:exec".into());
        assert!(kernel
            .preflight_guest_service_with_contracts(&tampered, &req_026)
            .is_err());
        assert_eq!(loads.load(Ordering::SeqCst), 0);

        // Verify a 0.2.5-only Host (e.g. Desktop v0.3.0) rejects the ^0.2.6 plugin fail-closed.
        let legacy_host = HostKernel::new("desktop");
        legacy_host
            .register_guest_adapter(legacy_025, || {
                Arc::new(agistack_cloud_sandbox::CloudSandboxFactory::new(
                    "agistack/execd:latest",
                    DockerHardeningPolicy::default(),
                ))
            })
            .unwrap();
        assert!(legacy_host
            .preflight_guest_service_with_contracts(&current, &req_026)
            .is_err());
    }
}

#[cfg(feature = "llm-router")]
mod llm_router_contract_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn host_kernel_advertises_llm_router_038_and_legacy_037_lazily() {
        let kernel = HostKernel::new("desktop");
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_cb = loads.clone();
        register_llm_router_adapter(&kernel, move || {
            loads_cb.fetch_add(1, Ordering::SeqCst);
            Arc::new(agistack_llm_router::LlmRouterFactory::new(
                Arc::new(ModelsDevRegistry::new(None, None)),
                None,
                "local".into(),
                "echo".into(),
                String::new(),
            ))
        })
        .unwrap();

        let summaries = kernel.service_contract_summaries();
        let versions: Vec<&str> = summaries["llm-router"]
            .iter()
            .map(|s| s.contract_version.as_str())
            .collect();
        assert_eq!(versions, vec!["0.3.8", "0.3.7"]);
        assert_eq!(summaries["llm-router"][1].legacy_versions, vec!["0.3.7"]);

        let current = agistack_llm_router::manifest();
        let mut req_038 = agistack_runtime::CompatibilityContracts::default();
        req_038
            .service_contracts
            .insert("llm-router".into(), "^0.3.8".into());
        kernel
            .preflight_guest_service_with_contracts(&current, &req_038)
            .unwrap();

        let mut legacy_037 = current.clone();
        legacy_037.version = "0.3.7".into();
        legacy_037.permissions.required.retain(|cap| {
            cap != "event:publish:llm.realtime.rebound" && cap != "route:register:/realtime"
        });
        legacy_037
            .events
            .publishes
            .retain(|ev| ev.topic != "llm.realtime.rebound");
        legacy_037.routes.retain(|r| r.path != "/realtime");
        kernel.preflight_guest_service(&legacy_037).unwrap();

        let mut req_039 = agistack_runtime::CompatibilityContracts::default();
        req_039
            .service_contracts
            .insert("llm-router".into(), "^0.3.9".into());
        assert!(kernel
            .preflight_guest_service_with_contracts(&current, &req_039)
            .is_err());
        assert_eq!(loads.load(Ordering::SeqCst), 0);
    }
}

#[cfg(all(feature = "dev-workspace", feature = "cloud-edge"))]
mod explicit_v1_contract_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn explicit_v1_and_legacy_contracts_preflight_lazily_and_fail_closed() {
        let kernel = HostKernel::new("desktop");
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_dw = loads.clone();
        kernel
            .register_guest_adapter_with_contracts(
                agistack_dev_workspace::build_manifest(),
                service_versions(
                    "dev-workspace",
                    agistack_dev_workspace::build_manifest(),
                    "desktop",
                    &["0.2.2", "0.2.3"],
                    agistack_dev_workspace::legacy_service_manifest,
                ),
                move || {
                    loads_dw.fetch_add(1, Ordering::SeqCst);
                    unreachable!("preflight must stay lazy")
                },
            )
            .unwrap();
        let loads_ce = loads.clone();
        kernel
            .register_guest_adapter_with_contracts(
                agistack_cloud_edge::manifest(),
                service_versions(
                    "cloud-edge",
                    agistack_cloud_edge::manifest(),
                    "desktop",
                    &["0.2.0", "0.2.1"],
                    agistack_cloud_edge::legacy_service_manifest,
                ),
                move || {
                    loads_ce.fetch_add(1, Ordering::SeqCst);
                    unreachable!("preflight must stay lazy")
                },
            )
            .unwrap();

        let dw = agistack_dev_workspace::build_manifest();
        let mut req_v1 = agistack_runtime::CompatibilityContracts::default();
        req_v1
            .service_contracts
            .insert("dev-workspace".into(), "^1.0.0".into());
        kernel
            .preflight_guest_service_with_contracts(&dw, &req_v1)
            .unwrap();

        let legacy_dw = agistack_dev_workspace::legacy_service_manifest("desktop", "0.2.3")
            .expect("legacy 0.2.3 dev-workspace manifest");
        kernel.preflight_guest_service(&legacy_dw).unwrap();

        let legacy_ce = agistack_cloud_edge::legacy_service_manifest("desktop", "0.2.1")
            .expect("legacy 0.2.1 cloud-edge manifest");
        kernel.preflight_guest_service(&legacy_ce).unwrap();

        let mut req_v2 = agistack_runtime::CompatibilityContracts::default();
        req_v2
            .service_contracts
            .insert("dev-workspace".into(), "^2.0.0".into());
        assert!(kernel
            .preflight_guest_service_with_contracts(&dw, &req_v2)
            .is_err());

        let mut tampered = dw.clone();
        tampered.permissions.required.push("sandbox:exec".into());
        assert!(kernel
            .preflight_guest_service_with_contracts(&tampered, &req_v1)
            .is_err());
        assert_eq!(loads.load(Ordering::SeqCst), 0);
    }
}
