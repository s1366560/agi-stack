//! Strict sandbox backend & Docker hardening resolution honoring `profiles/*.yaml` and Decision D-5.

use std::collections::BTreeMap;

use agistack_core::SandboxMode;
use agistack_harness::profile::SandboxProfileSection;
use agistack_harness::PermissionPreset;
use agistack_sandbox_docker::DockerHardeningPolicy;
use agistack_tools_builtin::{SandboxBackendMode, DEFAULT_DOCKER_SANDBOX_IMAGE};
use serde_json::Value;

use crate::cli::HostProfile;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSandboxConfig {
    /// Default for ordinary commands on this host.
    pub backend: SandboxBackendMode,
    /// Client preference for consumers with independent approval policies (e.g. Bots).
    pub configured_backend: SandboxBackendMode,
    pub forbid_local_backend: bool,
    /// True in Cloud PG+S3 multi-replica CubeSandbox durable mode (Decision D-5:
    /// `persistence_mode = durable_volume`, `fallback_enabled = false`, fail-closed).
    pub durable_cubesandbox: bool,
    pub sandbox_mode: SandboxMode,
    pub allow_network: bool,
    pub timeout_ms: u64,
    pub max_output_bytes: usize,
    pub docker_image: String,
    pub docker_hardening: DockerHardeningPolicy,
    pub require_docker_on_boot: bool,
}

fn parse_bool_flag(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|v| {
        v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
    })
}

/// Input parameters for [`resolve_sandbox_config`].
pub struct SandboxWiringInput<'a> {
    pub profile: HostProfile,
    pub section: &'a SandboxProfileSection,
    pub legacy: &'a BTreeMap<String, Value>,
    pub env_sandbox_mode: Option<&'a str>,
    pub env_require_docker_on_boot: Option<&'a str>,
    pub is_cloud_pg_s3: bool,
    pub env_active_provider: Option<&'a str>,
}

/// Resolve effective sandbox configuration from declarative `profiles/*.yaml`, Cloud storage
/// topology (`is_cloud_pg_s3`), optional `AGISTACK_SANDBOX_ACTIVE_PROVIDER` override, and
/// legacy SQLite overrides, strictly enforcing Decision D-5 with zero local downgrade in Cloud.
pub fn resolve_sandbox_config(
    input: SandboxWiringInput<'_>,
) -> Result<ResolvedSandboxConfig, String> {
    let SandboxWiringInput {
        profile,
        section,
        legacy,
        env_sandbox_mode,
        env_require_docker_on_boot,
        is_cloud_pg_s3,
        env_active_provider,
    } = input;
    let profile_backend = SandboxBackendMode::parse(&section.mode).ok_or_else(|| {
        format!(
            "unsupported sandbox.mode '{}' in runtime profile '{}'",
            section.mode,
            profile.as_str()
        )
    })?;

    let docker_hardening = DockerHardeningPolicy {
        cap_drop: section.cap_drop.clone(),
        no_new_privileges: section.no_new_privileges,
        pids_limit: section.pids_limit,
        bind_loopback_only: section.bind_loopback_only,
        egress_network: agistack_sandbox_docker::resolve_docker_egress_network(),
    };
    docker_hardening
        .validate()
        .map_err(|err| format!("invalid docker sandbox hardening policy: {err}"))?;

    let is_cloud = profile == HostProfile::Cloud;
    let forbid_local_backend = is_cloud;

    let legacy_sandbox = legacy.get("sandbox");
    let (configured_backend, durable_cubesandbox) = if is_cloud {
        // Decision D-5:
        // - Cloud ALWAYS forbids local OS execution (`forbid_local_backend = true`).
        // - Multi-replica PG+S3 defaults to CubeSandbox (`durable_volume`, fail-closed, no fallback)
        //   when AGISTACK_SANDBOX_ACTIVE_PROVIDER is unset or "cubesandbox".
        // - Explicit loopback SQLite dev mode (`!is_cloud_pg_s3`, e.g. `make dev --data-dir`) OR
        //   explicit `AGISTACK_SANDBOX_ACTIVE_PROVIDER=docker` (docker-compose / Operator DinD)
        //   resolves Docker (`ephemeral_local_dev`) with zero degradation.
        let env_provider_clean = env_active_provider
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        match env_provider_clean.as_deref() {
            Some("local") | Some("os_local") | Some("os") => {
                return Err(
                    "AGISTACK_SANDBOX_ACTIVE_PROVIDER cannot target local OS execution in cloud profile"
                        .to_string(),
                );
            }
            Some("docker") | Some("dind") | Some("container") => {
                (SandboxBackendMode::Docker, false)
            }
            Some("cubesandbox") | Some("cube_sandbox") | Some("cube") => {
                (SandboxBackendMode::CubeSandbox, is_cloud_pg_s3)
            }
            Some(other) => {
                return Err(format!(
                    "unsupported AGISTACK_SANDBOX_ACTIVE_PROVIDER '{other}' in cloud profile (expected 'cubesandbox' or 'docker')"
                ));
            }
            None => {
                if is_cloud_pg_s3 && profile_backend == SandboxBackendMode::CubeSandbox {
                    (SandboxBackendMode::CubeSandbox, true)
                } else {
                    (SandboxBackendMode::Docker, false)
                }
            }
        }
    } else {
        let resolved = legacy_sandbox
            .and_then(|v| v.get("backend"))
            .and_then(Value::as_str)
            .and_then(SandboxBackendMode::parse)
            .unwrap_or(profile_backend);
        (resolved, false)
    };

    let profile_image = section
        .default_image
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let legacy_image = legacy_sandbox
        .and_then(|v| v.get("docker_image"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let docker_image = if is_cloud {
        let fallback = profile_image
            .ok_or_else(|| "cloud profile requires sandbox.default_image".to_string())?;
        // Do not let a stale legacy "alpine:3.20" overwrite the Cloud hardened execd image
        // unless an operator explicitly configured a custom image.
        match legacy_image {
            Some(img) if img != DEFAULT_DOCKER_SANDBOX_IMAGE => img.to_string(),
            _ => fallback.to_string(),
        }
    } else {
        legacy_image
            .or(profile_image)
            .unwrap_or(DEFAULT_DOCKER_SANDBOX_IMAGE)
            .to_string()
    };

    let allow_network = legacy_sandbox
        .and_then(|v| v.get("allow_network"))
        .and_then(Value::as_bool)
        .unwrap_or(section.allow_network);
    let timeout_ms = legacy_sandbox
        .and_then(|v| v.get("timeout_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(section.timeout_ms)
        .clamp(500, 300_000);
    let max_output_bytes = section.max_output_bytes.max(1024);

    let sandbox_mode = env_sandbox_mode
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            legacy_sandbox
                .and_then(|v| v.get("mode"))
                .and_then(Value::as_str)
        })
        .and_then(SandboxMode::parse)
        .unwrap_or(SandboxMode::WorkspaceWrite);

    Ok(ResolvedSandboxConfig {
        backend: if profile == HostProfile::Desktop {
            SandboxBackendMode::Local
        } else {
            configured_backend
        },
        configured_backend,
        forbid_local_backend,
        durable_cubesandbox,
        sandbox_mode,
        allow_network,
        timeout_ms,
        max_output_bytes,
        docker_image,
        docker_hardening,
        require_docker_on_boot: parse_bool_flag(env_require_docker_on_boot),
    })
}

pub(crate) fn initial_tool_permission(legacy: Option<&Value>) -> PermissionPreset {
    match legacy {
        None => PermissionPreset::default(),
        Some(row) if row.is_object() && row.get("preset").is_none() => PermissionPreset::default(),
        Some(row) => row
            .get("preset")
            .and_then(Value::as_str)
            .and_then(PermissionPreset::parse)
            .unwrap_or_else(|| {
                tracing::warn!(
                    "Tool settings unreadable. Using read-only permissions until restored."
                );
                PermissionPreset::ReadOnly
            }),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::wiring::load_runtime_profile;

    #[test]
    fn cloud_pg_s3_defaults_to_durable_cubesandbox_and_forbids_local_downgrade() {
        let cloud_cfg = load_runtime_profile(HostProfile::Cloud).unwrap();
        assert_eq!(cloud_cfg.sandbox.mode, "cubesandbox");

        let mut legacy = BTreeMap::new();
        legacy.insert(
            "sandbox".into(),
            json!({
                "backend": "local",
                "docker_image": "alpine:3.20"
            }),
        );

        let resolved = resolve_sandbox_config(SandboxWiringInput {
            profile: HostProfile::Cloud,
            section: &cloud_cfg.sandbox,
            legacy: &legacy,
            env_sandbox_mode: None,
            env_require_docker_on_boot: None,
            is_cloud_pg_s3: true,
            env_active_provider: None,
        })
        .unwrap();
        assert_eq!(resolved.backend, SandboxBackendMode::CubeSandbox);
        assert_eq!(resolved.configured_backend, SandboxBackendMode::CubeSandbox);
        assert!(resolved.forbid_local_backend);
        assert!(resolved.durable_cubesandbox);
        assert_eq!(resolved.docker_image, "agistack/execd:latest");
        assert_eq!(resolved.docker_hardening.cap_drop, vec!["ALL"]);
        assert!(resolved.docker_hardening.no_new_privileges);
        assert_eq!(resolved.docker_hardening.pids_limit, 512);
        assert!(resolved.docker_hardening.bind_loopback_only);
        assert_eq!(resolved.max_output_bytes, 262_144);
        assert!(!resolved.require_docker_on_boot);
    }

    #[test]
    fn cloud_loopback_sqlite_and_explicit_docker_provider_resolve_docker_ephemeral_without_local() {
        let cloud_cfg = load_runtime_profile(HostProfile::Cloud).unwrap();
        let legacy = BTreeMap::from([("sandbox".into(), json!({ "backend": "local" }))]);

        // Explicit loopback SQLite dev mode (`!is_cloud_pg_s3`): Docker, ephemeral, no local!
        let loopback = resolve_sandbox_config(SandboxWiringInput {
            profile: HostProfile::Cloud,
            section: &cloud_cfg.sandbox,
            legacy: &legacy,
            env_sandbox_mode: None,
            env_require_docker_on_boot: None,
            is_cloud_pg_s3: false,
            env_active_provider: None,
        })
        .unwrap();
        assert_eq!(loopback.backend, SandboxBackendMode::Docker);
        assert_eq!(loopback.configured_backend, SandboxBackendMode::Docker);
        assert!(loopback.forbid_local_backend);
        assert!(!loopback.durable_cubesandbox);
        assert_eq!(loopback.docker_image, "agistack/execd:latest");

        // Explicit `AGISTACK_SANDBOX_ACTIVE_PROVIDER=docker` even with PG+S3 (e.g. Operator DinD).
        let dind = resolve_sandbox_config(SandboxWiringInput {
            profile: HostProfile::Cloud,
            section: &cloud_cfg.sandbox,
            legacy: &legacy,
            env_sandbox_mode: None,
            env_require_docker_on_boot: None,
            is_cloud_pg_s3: true,
            env_active_provider: Some("docker"),
        })
        .unwrap();
        assert_eq!(dind.backend, SandboxBackendMode::Docker);
        assert_eq!(dind.configured_backend, SandboxBackendMode::Docker);
        assert!(dind.forbid_local_backend);
        assert!(!dind.durable_cubesandbox);

        // Attempting local active provider in Cloud fails closed.
        assert!(resolve_sandbox_config(SandboxWiringInput {
            profile: HostProfile::Cloud,
            section: &cloud_cfg.sandbox,
            legacy: &legacy,
            env_sandbox_mode: None,
            env_require_docker_on_boot: None,
            is_cloud_pg_s3: true,
            env_active_provider: Some("local"),
        })
        .is_err());
    }

    #[test]
    fn desktop_sessions_ignore_legacy_docker_without_changing_client_settings() {
        let desktop_cfg = load_runtime_profile(HostProfile::Desktop).unwrap();
        let empty = BTreeMap::new();
        let resolved = resolve_sandbox_config(SandboxWiringInput {
            profile: HostProfile::Desktop,
            section: &desktop_cfg.sandbox,
            legacy: &empty,
            env_sandbox_mode: None,
            env_require_docker_on_boot: None,
            is_cloud_pg_s3: false,
            env_active_provider: None,
        })
        .unwrap();
        assert_eq!(resolved.backend, SandboxBackendMode::Local);
        assert!(!resolved.forbid_local_backend);
        assert!(!resolved.durable_cubesandbox);

        let mut legacy = BTreeMap::new();
        legacy.insert("sandbox".into(), json!({ "backend": "docker" }));
        let overridden = resolve_sandbox_config(SandboxWiringInput {
            profile: HostProfile::Desktop,
            section: &desktop_cfg.sandbox,
            legacy: &legacy,
            env_sandbox_mode: Some("read_only"),
            env_require_docker_on_boot: Some("1"),
            is_cloud_pg_s3: false,
            env_active_provider: None,
        })
        .unwrap();
        assert_eq!(overridden.backend, SandboxBackendMode::Local);
        assert_eq!(overridden.configured_backend, SandboxBackendMode::Docker);
        assert_eq!(overridden.sandbox_mode, SandboxMode::ReadOnly);
        assert!(overridden.require_docker_on_boot);
    }

    #[test]
    fn command_line_profiles_keep_their_configured_backend() {
        let legacy = BTreeMap::from([("sandbox".into(), json!({ "backend": "docker" }))]);
        for profile in [HostProfile::Headless, HostProfile::Acp] {
            let cfg = load_runtime_profile(profile).unwrap();
            let resolved = resolve_sandbox_config(SandboxWiringInput {
                profile,
                section: &cfg.sandbox,
                legacy: &legacy,
                env_sandbox_mode: None,
                env_require_docker_on_boot: None,
                is_cloud_pg_s3: false,
                env_active_provider: None,
            })
            .unwrap();
            assert_eq!(resolved.backend, SandboxBackendMode::Docker);
            assert_eq!(resolved.configured_backend, resolved.backend);
            assert!(!resolved.durable_cubesandbox);
        }
    }
}
