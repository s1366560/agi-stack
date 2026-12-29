//! Desktop-only attachment of [`DesktopControlPort`] and surface-bridge env stripping.
//!
//! `AGISTACK_DESKTOP_SURFACE_PORT` and `AGISTACK_DESKTOP_SURFACE_TOKEN` are read
//! once at boot and immediately removed from the process environment so child
//! processes, MCP sidecars, and sandboxes never inherit the Electron bridge token.
//! Non-Desktop profiles (`Cloud`, `Headless`, `Acp`) strictly leave
//! `HostKernel::desktop_port()` as `None`.

use std::path::PathBuf;
use std::sync::{Arc, Weak};

use agistack_desktop_control::{
    default_native_driver, CompanionToggleCallback, ConsentTokenRegistry, DesktopControlPort,
    DesktopHardwareArbiter, HudExclusionRegistry, NativeSurfaceSupervisor, NativeSurfaceTransport,
    NoopUnavailableBridge, SurfaceBridgeClient, SurfaceBridgeTransport,
};
use agistack_plugins::{NativeCompanionActivation, NativeCompanionHostHook, PluginManager};
use agistack_runtime::{HostKernel, ScopedDesktopPort};
use async_trait::async_trait;

use crate::cli::HostProfile;

pub(crate) const ENV_DESKTOP_SURFACE_PORT: &str = "AGISTACK_DESKTOP_SURFACE_PORT";
pub(crate) const ENV_DESKTOP_SURFACE_TOKEN: &str = "AGISTACK_DESKTOP_SURFACE_TOKEN";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DesktopSurfaceBridgeConfig {
    pub port: u16,
    pub token: String,
}

/// Pure parser validating `(port, token)` pairs from environment variables.
pub(crate) fn resolve_desktop_surface_bridge_config(
    port_env: Option<&str>,
    token_env: Option<&str>,
) -> Option<DesktopSurfaceBridgeConfig> {
    let port = port_env
        .map(str::trim)
        .and_then(|raw| raw.parse::<u16>().ok())
        .filter(|&p| p > 0)?;
    let token = token_env
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.bytes().any(|b| b <= 0x20 || b == 0x7f))?
        .to_string();
    Some(DesktopSurfaceBridgeConfig { port, token })
}

/// Dispatches `--agistack-uia-helper` before constructing the Tokio runtime on Windows.
pub(crate) fn maybe_run_windows_uia_helper() -> Option<Result<(), Box<dyn std::error::Error>>> {
    #[cfg(target_os = "windows")]
    if std::env::args().nth(1).as_deref()
        == Some(agistack_desktop_control::driver_windows::UIA_HELPER_ARG)
    {
        return Some(
            agistack_desktop_control::driver_windows::run_uia_helper_stdio().map_err(Into::into),
        );
    }
    None
}

/// Reads and immediately strips `AGISTACK_DESKTOP_SURFACE_PORT` and
/// `AGISTACK_DESKTOP_SURFACE_TOKEN` from the current process environment.
pub(crate) fn take_desktop_surface_bridge_env() -> Option<DesktopSurfaceBridgeConfig> {
    let port = std::env::var(ENV_DESKTOP_SURFACE_PORT).ok();
    let token = std::env::var(ENV_DESKTOP_SURFACE_TOKEN).ok();
    std::env::remove_var(ENV_DESKTOP_SURFACE_PORT);
    std::env::remove_var(ENV_DESKTOP_SURFACE_TOKEN);
    resolve_desktop_surface_bridge_config(port.as_deref(), token.as_deref())
}

/// Attaches [`DesktopControlPort`] wired with [`NativeSurfaceSupervisor`],
/// [`HudExclusionRegistry`], and [`NativeSurfaceTransport`] strictly on
/// [`HostProfile::Desktop`].
///
/// `Cloud`, `Headless`, and `Acp` leave `HostKernel::desktop_port()` as `None`.
pub(crate) fn attach_desktop_port_for_profile(
    profile: HostProfile,
    kernel: &HostKernel,
    bridge_cfg: Option<DesktopSurfaceBridgeConfig>,
    data_dir: PathBuf,
) -> Option<Arc<DesktopControlPort>> {
    if profile != HostProfile::Desktop {
        return None;
    }

    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let hud_exclusion = Arc::new(HudExclusionRegistry::new());
    let driver = default_native_driver(data_dir.clone());
    let aux_bridge: Arc<dyn SurfaceBridgeTransport> = match bridge_cfg {
        Some(cfg) => {
            SurfaceBridgeClient::spawn_reconnecting(cfg.port, cfg.token, Arc::clone(&arbiter))
        }
        None => Arc::new(NoopUnavailableBridge::new()),
    };
    let supervisor = NativeSurfaceSupervisor::new(
        data_dir.clone(),
        Arc::clone(&arbiter),
        Arc::clone(&consent),
        Arc::clone(&hud_exclusion),
        Arc::clone(&aux_bridge),
    );
    supervisor.attach_driver(Arc::clone(&driver));

    let transport: Arc<dyn SurfaceBridgeTransport> = Arc::new(NativeSurfaceTransport::new(
        Arc::clone(&supervisor),
        aux_bridge,
    ));
    let port = Arc::new(
        DesktopControlPort::new(arbiter, consent, driver, transport)
            .with_hud_exclusion(hud_exclusion)
            .with_companion_supervisor(supervisor)
            .with_data_dir(data_dir),
    );
    port.attach_host_event_bridge(kernel.clone());
    kernel.attach_desktop_port(Arc::clone(&port) as Arc<dyn ScopedDesktopPort>);
    Some(port)
}

pub(crate) fn attach(
    cli: &crate::cli::HostCli,
    kernel: &HostKernel,
    bridge_cfg: Option<DesktopSurfaceBridgeConfig>,
) -> (
    Option<Arc<DesktopControlPort>>,
    Option<Arc<DesktopHardwareArbiter>>,
) {
    let port =
        attach_desktop_port_for_profile(cli.profile, kernel, bridge_cfg, cli.data_dir.clone());
    let arbiter = port.as_ref().map(|p| Arc::clone(p.arbiter()));
    (port, arbiter)
}

struct PluginManagerToggleCallback {
    plugin_manager: Weak<PluginManager>,
}

#[async_trait]
impl CompanionToggleCallback for PluginManagerToggleCallback {
    async fn toggle_bound_plugin(
        &self,
        plugin_id: &str,
        enabled: bool,
        expected_patch_revision: Option<u64>,
    ) -> Result<Option<u64>, String> {
        let pm = self
            .plugin_manager
            .upgrade()
            .ok_or_else(|| "plugin manager unavailable".to_string())?;
        pm.toggle_plugin_at_revision(plugin_id, enabled, false, expected_patch_revision)
            .await?;
        Ok(pm.patch_revision().ok())
    }

    async fn current_patch_revision(&self) -> Option<u64> {
        self.plugin_manager.upgrade()?.patch_revision().ok()
    }
}

struct SupervisorCompanionHostHook {
    supervisor: Arc<NativeSurfaceSupervisor>,
}

#[async_trait]
impl NativeCompanionHostHook for SupervisorCompanionHostHook {
    async fn on_companion_activated(
        &self,
        activation: NativeCompanionActivation,
    ) -> Result<(), String> {
        self.supervisor
            .set_patch_revision(activation.patch_revision);
        self.supervisor
            .on_plugin_activated_with_guard(
                &activation.plugin_id,
                activation.generation,
                activation.program.path.clone(),
                activation.program.sha256.clone(),
                activation.locale,
                Some(activation.program),
            )
            .await
    }

    async fn on_companion_disabled(&self, plugin_id: &str, patch_revision: Option<u64>) {
        self.supervisor.set_patch_revision(patch_revision);
        self.supervisor.on_plugin_disabled(plugin_id).await;
    }

    async fn on_companion_uninstalled(&self, plugin_id: &str) {
        self.supervisor.on_plugin_uninstalled(plugin_id).await;
    }
}

/// Wires the generic [`NativeCompanionHostHook`] and scoped [`CompanionToggleCallback`]
/// between [`DesktopControlPort`]'s [`NativeSurfaceSupervisor`] and [`PluginManager`].
pub(crate) fn wire_desktop_companion_lifecycle(
    desktop_port: Option<&Arc<DesktopControlPort>>,
    plugin_manager: &Arc<PluginManager>,
) {
    let Some(supervisor) = desktop_port.and_then(|port| port.companion_supervisor()) else {
        return;
    };
    supervisor.attach_toggle_callback(Arc::new(PluginManagerToggleCallback {
        plugin_manager: Arc::downgrade(plugin_manager),
    }));
    plugin_manager.attach_native_companion_hook(Arc::new(SupervisorCompanionHostHook {
        supervisor: Arc::clone(supervisor),
    }));
}

/// Gracefully shuts down any supervised native companion before kernel disposal.
pub(crate) async fn shutdown_desktop_companion(desktop_port: Option<&Arc<DesktopControlPort>>) {
    let Some(supervisor) = desktop_port.and_then(|port| port.companion_supervisor()) else {
        return;
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), supervisor.shutdown()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn desktop_port_attached_only_on_desktop_profile() {
        let data_dir = std::env::temp_dir().join("agistack-host-desktop-control-test");
        for non_desktop in [HostProfile::Cloud, HostProfile::Headless, HostProfile::Acp] {
            let kernel = HostKernel::new(non_desktop.as_str());
            let attached =
                attach_desktop_port_for_profile(non_desktop, &kernel, None, data_dir.clone());
            assert!(
                attached.is_none(),
                "non-desktop profile {} must not return a desktop port",
                non_desktop.as_str()
            );
            assert!(
                kernel.desktop_port().is_none(),
                "non-desktop profile {} must leave HostKernel::desktop_port() as None",
                non_desktop.as_str()
            );
        }

        let desktop_kernel = HostKernel::new(HostProfile::Desktop.as_str());
        let attached =
            attach_desktop_port_for_profile(HostProfile::Desktop, &desktop_kernel, None, data_dir);
        let port = attached.expect("Desktop profile must attach DesktopControlPort");
        assert!(
            port.companion_supervisor().is_some(),
            "Desktop profile must attach NativeSurfaceSupervisor"
        );
        assert!(
            desktop_kernel.desktop_port().is_some(),
            "HostKernel::desktop_port() must be Some on Desktop profile"
        );
    }

    #[tokio::test]
    async fn desktop_port_and_cua_factory_share_exact_same_hardware_arbiter_arc() {
        use agistack_cua_plugin::CuaFactory;
        use agistack_ptc_wasm::WasmtimePtcRuntime;
        use agistack_runtime::PluginFactory;

        let tmp = tempfile::tempdir().unwrap();
        let kernel = HostKernel::new(HostProfile::Desktop.as_str());
        let desktop_port = attach_desktop_port_for_profile(
            HostProfile::Desktop,
            &kernel,
            None,
            tmp.path().to_path_buf(),
        )
        .expect("Desktop profile attaches DesktopControlPort");

        let shared_arbiter = Arc::clone(desktop_port.arbiter());
        let cua_factory = CuaFactory::new(
            tmp.path().join("cua_permissions.json"),
            Arc::new(WasmtimePtcRuntime::new()),
        )
        .with_hardware_arbiter(Some(shared_arbiter));

        let plugin = cua_factory.build();
        let grants = plugin.manifest().permissions.required.clone();
        kernel
            .mount_plugin(plugin, None, Some(grants))
            .await
            .expect("mount agistack.cua on Desktop profile");

        let client = cua_factory
            .active_cua_client()
            .await
            .expect("activated CuaFactory must initialize a CuaClient");
        let cua_arbiter = client
            .hardware_arbiter()
            .expect("CuaClient must receive shared DesktopHardwareArbiter");
        assert!(
            Arc::ptr_eq(desktop_port.arbiter(), cua_arbiter),
            "DesktopControlPort and agistack.cua CuaClient MUST share the exact same Arc<DesktopHardwareArbiter>"
        );
    }

    #[tokio::test]
    async fn toggle_callback_enforces_patch_revision_cas_against_plugin_manager() {
        use agistack_ptc_wasm::WasmtimePtcRuntime;
        use agistack_runtime::{
            PluginFactory, PluginManifestV2, PluginRuntimeKind, RuntimeResult, ScopedHostApi,
            ZeroPrivilegePlugin,
        };

        struct DummyPlugin(PluginManifestV2);
        #[async_trait]
        impl ZeroPrivilegePlugin for DummyPlugin {
            fn manifest(&self) -> PluginManifestV2 {
                self.0.clone()
            }
            async fn activate(&self, _host: &ScopedHostApi) -> RuntimeResult<()> {
                Ok(())
            }
        }
        struct DummyFactory(PluginManifestV2);
        impl PluginFactory for DummyFactory {
            fn manifest(&self) -> PluginManifestV2 {
                self.0.clone()
            }
            fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
                Arc::new(DummyPlugin(self.0.clone()))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let kernel = HostKernel::new("desktop");
        let pm = PluginManager::new(
            "desktop",
            tmp.path(),
            kernel.clone(),
            Arc::new(WasmtimePtcRuntime::new()),
        );
        let manifest = PluginManifestV2::new(
            "demo.scoped-toggle",
            "Scoped Toggle Demo",
            "1.0.0",
            PluginRuntimeKind::NativeModule,
        );
        pm.register_native_plugin(Arc::new(DummyFactory(manifest)));
        pm.bootstrap_all(&["demo.scoped-toggle".into()]).await;

        let cb = PluginManagerToggleCallback {
            plugin_manager: Arc::downgrade(&pm),
        };
        let rev0 = pm.patch_revision().unwrap();
        assert_eq!(cb.current_patch_revision().await, Some(rev0));
        // Stale revision must fail closed while current_patch_revision exposes live revision.
        assert!(cb
            .toggle_bound_plugin("demo.scoped-toggle", false, Some(rev0 + 99))
            .await
            .is_err());
        assert_eq!(cb.current_patch_revision().await, Some(rev0));
        assert!(kernel
            .context()
            .plugin_registry()
            .is_active("demo.scoped-toggle"));

        // Matching revision disables cleanly and advances patch_revision.
        let rev1 = cb
            .toggle_bound_plugin("demo.scoped-toggle", false, Some(rev0))
            .await
            .unwrap()
            .unwrap();
        assert!(rev1 > rev0);
        assert_eq!(cb.current_patch_revision().await, Some(rev1));
        assert!(!kernel
            .context()
            .plugin_registry()
            .is_active("demo.scoped-toggle"));

        // Re-enable with matching revision restores active state.
        let rev2 = cb
            .toggle_bound_plugin("demo.scoped-toggle", true, Some(rev1))
            .await
            .unwrap()
            .unwrap();
        assert!(rev2 > rev1);
        assert_eq!(cb.current_patch_revision().await, Some(rev2));
        assert!(kernel
            .context()
            .plugin_registry()
            .is_active("demo.scoped-toggle"));
        kernel.dispose().await;
    }

    #[test]
    fn surface_bridge_env_config_validates_and_strips_process_env() {
        assert_eq!(resolve_desktop_surface_bridge_config(None, None), None);
        assert_eq!(
            resolve_desktop_surface_bridge_config(Some("0"), Some("tok")),
            None
        );
        assert_eq!(
            resolve_desktop_surface_bridge_config(Some("54321"), Some("  ")),
            None
        );
        assert_eq!(
            resolve_desktop_surface_bridge_config(Some("54321"), Some("bad\ntoken")),
            None
        );
        assert_eq!(
            resolve_desktop_surface_bridge_config(Some(" 54321 "), Some(" secret-tok ")),
            Some(DesktopSurfaceBridgeConfig {
                port: 54321,
                token: "secret-tok".into(),
            })
        );

        std::env::set_var(ENV_DESKTOP_SURFACE_PORT, "51234");
        std::env::set_var(ENV_DESKTOP_SURFACE_TOKEN, "ephemeral-token-abc");
        let parsed = take_desktop_surface_bridge_env();
        assert_eq!(
            parsed,
            Some(DesktopSurfaceBridgeConfig {
                port: 51234,
                token: "ephemeral-token-abc".into(),
            })
        );
        assert!(
            std::env::var(ENV_DESKTOP_SURFACE_PORT).is_err(),
            "AGISTACK_DESKTOP_SURFACE_PORT must be stripped after reading"
        );
        assert!(
            std::env::var(ENV_DESKTOP_SURFACE_TOKEN).is_err(),
            "AGISTACK_DESKTOP_SURFACE_TOKEN must be stripped after reading"
        );
    }
}
