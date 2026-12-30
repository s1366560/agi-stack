//! Wire DTO contracts for the AGI Stack SaaS Admin Portal (`apps/admin-api` <-> `apps/admin-web`).

pub mod audit;
pub mod auth;
pub mod infra;
pub mod observability;
pub mod quota;
pub mod resources;
pub mod tenant;

pub use audit::*;
pub use auth::*;
pub use infra::*;
pub use observability::*;
pub use quota::*;
pub use resources::*;
pub use tenant::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_role_and_tenant_status_roundtrip() {
        for role in [
            PlatformRoleDto::PlatformSuperadmin,
            PlatformRoleDto::PlatformOperator,
            PlatformRoleDto::PlatformAuditor,
        ] {
            assert_eq!(PlatformRoleDto::parse(role.as_str()), Some(role));
        }
        assert_eq!(PlatformRoleDto::parse("unknown"), None);

        for status in [
            AdminTenantStatus::Active,
            AdminTenantStatus::Suspended,
            AdminTenantStatus::Deprovisioning,
        ] {
            assert_eq!(AdminTenantStatus::parse(status.as_str()), Some(status));
        }

        for mode in [
            ClusterIsolationMode::Shared,
            ClusterIsolationMode::Dedicated,
        ] {
            assert_eq!(ClusterIsolationMode::parse(mode.as_str()), Some(mode));
        }

        for dim in [
            QuotaDimension::Members,
            QuotaDimension::ApiKeys,
            QuotaDimension::Sessions,
            QuotaDimension::UiLeases,
            QuotaDimension::ConcurrentTurns,
            QuotaDimension::ConcurrentSandboxes,
            QuotaDimension::StorageBytes,
            QuotaDimension::MonthlyModelTokens,
            QuotaDimension::SandboxVcpuMillis,
            QuotaDimension::SandboxMemoryMb,
            QuotaDimension::ModelCostUsd,
            QuotaDimension::TenantClusterCpuMillis,
            QuotaDimension::TenantClusterMemoryMb,
        ] {
            assert_eq!(QuotaDimension::parse(dim.as_str()), Some(dim));
        }
    }

    #[test]
    fn quota_usage_summary_preserves_unsupported_state_in_json() {
        let item = QuotaUsageItemDto {
            dimension: QuotaDimension::ModelCostUsd,
            unit: "usd".into(),
            support: QuotaMeteringSupport::Unsupported,
            used: None,
            reserved: 0,
            limit: None,
            note: "Authoritative model cost billing is not enabled".into(),
        };
        let encoded = serde_json::to_string(&item).expect("serialize quota item");
        let decoded: QuotaUsageItemDto =
            serde_json::from_str(&encoded).expect("deserialize quota item");
        assert_eq!(decoded, item);
        assert_eq!(decoded.support, QuotaMeteringSupport::Unsupported);
    }

    #[test]
    fn api_key_status_derivation_matches_identity_expiry_boundary() {
        let now = 1_750_000_000_000_i64;
        assert_eq!(
            AdminApiKeyStatus::derive(None, None, now),
            AdminApiKeyStatus::Active
        );
        assert!(AdminApiKeyStatus::Active.is_active());
        assert_eq!(
            AdminApiKeyStatus::derive(Some(now + 1), None, now),
            AdminApiKeyStatus::Active
        );
        assert_eq!(
            AdminApiKeyStatus::derive(Some(now), None, now),
            AdminApiKeyStatus::Expired
        );
        assert!(!AdminApiKeyStatus::Expired.is_active());
        assert_eq!(
            AdminApiKeyStatus::derive(Some(now - 60_000), None, now),
            AdminApiKeyStatus::Expired
        );
        assert_eq!(
            AdminApiKeyStatus::derive(None, Some(now - 10), now),
            AdminApiKeyStatus::Revoked
        );
        assert_eq!(
            AdminApiKeyStatus::derive(Some(now - 60_000), Some(now - 10), now),
            AdminApiKeyStatus::Revoked
        );
        for st in [
            AdminApiKeyStatus::Active,
            AdminApiKeyStatus::Expired,
            AdminApiKeyStatus::Revoked,
        ] {
            assert_eq!(AdminApiKeyStatus::parse(st.as_str()), Some(st));
        }
    }

    #[test]
    fn observability_dtos_roundtrip_cleanly() {
        let plugins = ClusterPluginSyncOverviewDto {
            cluster_namespace: "agistack-alpha".into(),
            cluster_name: "cluster-alpha".into(),
            project_id: "default".into(),
            profile_name: "cloud".into(),
            freshness: FreshnessState::Fresh,
            sync_status: "synced".into(),
            bootstrap_status: "completed".into(),
            desired_revision: 4,
            active_replicas: 2,
            synced_replicas: 2,
            syncing_replicas: 0,
            degraded_replicas: 0,
            packages: vec![ClusterPluginPackageSummaryDto {
                plugin_id: "agistack.cloud-sandbox".into(),
                installation_id: "inst-1".into(),
                current_version: "0.2.0".into(),
                previous_version: Some("0.1.9".into()),
                source: "market".into(),
                enabled: true,
                parallel_revision: 2,
                updated_at_ms: 1_750_000_000_000,
            }],
            replicas: vec![ClusterPluginReplicaSummaryDto {
                replica_id: "pod-0".into(),
                host_version: "0.2.0".into(),
                applied_revision: 4,
                sync_phase: "synced".into(),
                last_error: None,
                last_sync_ms: 1_750_000_000_000,
                heartbeat_at_ms: 1_750_000_000_000,
            }],
            tasks: vec![],
            artifact_pins: vec![],
            observed_at_ms: 1_750_000_000_000,
            error_detail: None,
        };
        let encoded = serde_json::to_string(&plugins).expect("encode plugins");
        let decoded: ClusterPluginSyncOverviewDto =
            serde_json::from_str(&encoded).expect("decode plugins");
        assert_eq!(decoded, plugins);

        let workspaces = ClusterWorkspacesOverviewDto {
            cluster_namespace: "agistack-alpha".into(),
            cluster_name: "cluster-alpha".into(),
            project_id: "default".into(),
            freshness: FreshnessState::Fresh,
            total_workspaces: 1,
            reconciling_count: 0,
            pending_gc_count: 0,
            workspaces: vec![ClusterWorkspaceSummaryDto {
                tenant_id: "tenant-alpha".into(),
                project_id: "default".into(),
                workspace_id: "ws-1".into(),
                owner_user_id: "usr-1".into(),
                name: "Primary".into(),
                visibility: "private".into(),
                provider_id: "cubesandbox".into(),
                persistence_mode: "durable_volume".into(),
                cube_volume_id: Some("ws-abc123-def456".into()),
                volume_driver: Some("juicefs".into()),
                lifecycle_state: "ready".into(),
                persistence_status: "durable_confirmed".into(),
                active_sandbox_id: None,
                active_sandbox_state: None,
                lease_owner: None,
                lease_epoch: 1,
                lease_expires_at_ms: None,
                dirty_exec_in_flight: false,
                updated_at_ms: 1_750_000_000_000,
            }],
            volume_gc_queue: vec![],
            observed_at_ms: 1_750_000_000_000,
            error_detail: None,
        };
        let encoded_ws = serde_json::to_string(&workspaces).expect("encode workspaces");
        assert!(!encoded_ws.contains("envdAccessToken"));
        assert!(!encoded_ws.contains("CUBE_API_KEY"));
        let decoded_ws: ClusterWorkspacesOverviewDto =
            serde_json::from_str(&encoded_ws).expect("decode workspaces");
        assert_eq!(decoded_ws, workspaces);
    }
}
