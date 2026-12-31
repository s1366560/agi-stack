//! Bootstrap administrator seeding and opt-in idempotent `--seed-dual-tenant-fixture` seeder
//! for isolated dual-tenant E2E testing.

use agistack_admin_contracts::{ClusterIsolationMode, PlatformRoleDto, TenantQuotaLimitsDto};
use agistack_saas_governance::GovernanceError;

use crate::error::{AdminError, AdminResult};
use crate::state::AppState;

/// Default test password used strictly by the opt-in `--seed-dual-tenant-fixture` CLI mode.
pub const FIXTURE_DEFAULT_PASSWORD: &str = "AgistackTest!123";
pub const FIXTURE_TENANT_ALPHA: &str = "tenant-alpha";
pub const FIXTURE_TENANT_BETA: &str = "tenant-beta";
pub const FIXTURE_SUPERADMIN_EMAIL: &str = "superadmin@agistack.test";
pub const FIXTURE_OPERATOR_EMAIL: &str = "operator@agistack.test";
pub const FIXTURE_AUDITOR_EMAIL: &str = "auditor@agistack.test";
pub const FIXTURE_ALPHA_ADMIN_EMAIL: &str = "alpha-admin@agistack.test";
pub const FIXTURE_ALPHA_MEMBER_EMAIL: &str = "alpha-member@agistack.test";
pub const FIXTURE_BETA_ADMIN_EMAIL: &str = "beta-admin@agistack.test";

/// Seed the configured bootstrap platform superadmin strictly on an empty user database
/// when both email and password are supplied via `AGISTACK_BOOTSTRAP_ADMIN_EMAIL` and
/// `AGISTACK_BOOTSTRAP_ADMIN_PASSWORD` (matching `agistack-host::bootstrap_admin_if_empty`
/// and Decision D-3 so revoked bootstrap superadmins are never resurrected on restart).
pub async fn bootstrap_admin_if_configured(
    state: &AppState,
    email: &str,
    password: &str,
) -> AdminResult<()> {
    let clean_email = email.trim().to_ascii_lowercase();
    if clean_email.is_empty() || password.is_empty() {
        return Ok(());
    }
    if !state.auth_store.list_users(None).await?.is_empty() {
        return Ok(());
    }
    ensure_tenant(state, "default", "Default Platform Tenant", "enterprise").await?;
    let user_id = ensure_user(
        state,
        &clean_email,
        "Platform Bootstrap Admin",
        password,
        "default",
        "superadmin",
    )
    .await?;
    state
        .auth_store
        .set_platform_role(
            &user_id,
            PlatformRoleDto::PlatformSuperadmin,
            Vec::new(),
            "system:bootstrap",
        )
        .await?;
    Ok(())
}

/// Opt-in idempotent seeder for `--seed-dual-tenant-fixture` (dev/E2E tests only).
///
/// Seeds two isolated tenants (`tenant-alpha`, `tenant-beta`), six distinct identities across
/// all 3 platform roles + tenant-scoped non-platform users, cluster bindings, and baseline
/// quota policies. Safe to invoke repeatedly.
pub async fn seed_dual_tenant_fixture(state: &AppState) -> AdminResult<()> {
    ensure_tenant(state, FIXTURE_TENANT_ALPHA, "Alpha Corp", "enterprise").await?;
    ensure_tenant(state, FIXTURE_TENANT_BETA, "Beta Labs", "pro").await?;

    state
        .auth_store
        .upsert_cluster_binding(
            FIXTURE_TENANT_ALPHA,
            "agistack-alpha",
            "cluster-alpha",
            ClusterIsolationMode::Shared,
        )
        .await?;
    state
        .auth_store
        .upsert_cluster_binding(
            FIXTURE_TENANT_BETA,
            "agistack-beta",
            "cluster-beta",
            ClusterIsolationMode::Shared,
        )
        .await?;

    let superadmin_id = ensure_user(
        state,
        FIXTURE_SUPERADMIN_EMAIL,
        "Fixture Superadmin",
        FIXTURE_DEFAULT_PASSWORD,
        FIXTURE_TENANT_ALPHA,
        "superadmin",
    )
    .await?;
    state
        .auth_store
        .set_platform_role(
            &superadmin_id,
            PlatformRoleDto::PlatformSuperadmin,
            Vec::new(),
            "system:fixture",
        )
        .await?;

    let operator_id = ensure_user(
        state,
        FIXTURE_OPERATOR_EMAIL,
        "Fixture Operator",
        FIXTURE_DEFAULT_PASSWORD,
        FIXTURE_TENANT_ALPHA,
        "admin",
    )
    .await?;
    state
        .auth_store
        .set_platform_role(
            &operator_id,
            PlatformRoleDto::PlatformOperator,
            vec!["agistack-alpha".to_string()],
            "system:fixture",
        )
        .await?;

    let auditor_id = ensure_user(
        state,
        FIXTURE_AUDITOR_EMAIL,
        "Fixture Auditor",
        FIXTURE_DEFAULT_PASSWORD,
        FIXTURE_TENANT_ALPHA,
        "viewer",
    )
    .await?;
    state
        .auth_store
        .set_platform_role(
            &auditor_id,
            PlatformRoleDto::PlatformAuditor,
            Vec::new(),
            "system:fixture",
        )
        .await?;

    let _ = ensure_user(
        state,
        FIXTURE_ALPHA_ADMIN_EMAIL,
        "Alpha Tenant Admin",
        FIXTURE_DEFAULT_PASSWORD,
        FIXTURE_TENANT_ALPHA,
        "admin",
    )
    .await?;
    let _ = ensure_user(
        state,
        FIXTURE_ALPHA_MEMBER_EMAIL,
        "Alpha Tenant Member",
        FIXTURE_DEFAULT_PASSWORD,
        FIXTURE_TENANT_ALPHA,
        "member",
    )
    .await?;
    let _ = ensure_user(
        state,
        FIXTURE_BETA_ADMIN_EMAIL,
        "Beta Tenant Admin",
        FIXTURE_DEFAULT_PASSWORD,
        FIXTURE_TENANT_BETA,
        "admin",
    )
    .await?;

    ensure_baseline_quota(state, FIXTURE_TENANT_ALPHA).await?;
    ensure_baseline_quota(state, FIXTURE_TENANT_BETA).await?;
    Ok(())
}

async fn ensure_tenant(state: &AppState, id: &str, name: &str, tier: &str) -> AdminResult<()> {
    if state.auth_store.get_tenant(id).await?.is_some() {
        return Ok(());
    }
    match state.auth_store.create_tenant(id, name, tier).await {
        Ok(_) => Ok(()),
        Err(GovernanceError::Conflict(_)) => Ok(()),
        Err(err) => Err(AdminError::from(err)),
    }
}

async fn ensure_user(
    state: &AppState,
    email: &str,
    display_name: &str,
    password: &str,
    tenant_id: &str,
    role: &str,
) -> AdminResult<String> {
    let existing = state.auth_store.list_users(None).await?;
    if let Some(u) = existing
        .into_iter()
        .find(|u| u.email.eq_ignore_ascii_case(email))
    {
        return Ok(u.id);
    }
    match state
        .auth_store
        .create_user(email, display_name, password, tenant_id, role)
        .await
    {
        Ok(u) => Ok(u.id),
        Err(GovernanceError::Conflict(_)) => {
            let users = state.auth_store.list_users(None).await?;
            users
                .into_iter()
                .find(|u| u.email.eq_ignore_ascii_case(email))
                .map(|u| u.id)
                .ok_or_else(|| AdminError::Internal(format!("failed to locate user '{email}'")))
        }
        Err(err) => Err(AdminError::from(err)),
    }
}

async fn ensure_baseline_quota(state: &AppState, tenant_id: &str) -> AdminResult<()> {
    let current = state.quota_ledger.get_policy(tenant_id).await?;
    if current.revision > 0 {
        return Ok(());
    }
    let limits = TenantQuotaLimitsDto {
        max_members: Some(25),
        max_api_keys: Some(20),
        max_sessions: Some(100),
        max_ui_leases: Some(64),
        max_concurrent_turns: Some(10),
        max_concurrent_sandboxes: Some(10),
        max_storage_bytes: Some(10 * 1024 * 1024 * 1024),
        max_monthly_model_tokens: Some(10_000_000),
        max_sandbox_vcpu_millis: Some(16_000),
        max_sandbox_memory_mb: Some(32_768),
    };
    let _ = state
        .quota_ledger
        .upsert_policy(
            tenant_id,
            current.revision,
            "enforce",
            limits,
            "system:fixture",
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bootstrap_admin_if_configured_never_resurrects_revoked_superadmin_on_restart() {
        let state = AppState::in_memory_default(b"0123456789abcdef0123456789abcdef".to_vec())
            .expect("in-memory state");

        bootstrap_admin_if_configured(&state, "root@agistack.test", "StrongPass!123")
            .await
            .expect("initial empty-db bootstrap");

        let users = state.auth_store.list_users(None).await.expect("list users");
        assert_eq!(users.len(), 1);
        let root_id = users[0].id.clone();
        let role = state
            .auth_store
            .get_platform_role(&root_id)
            .await
            .expect("get role");
        assert_eq!(
            role.map(|r| r.role),
            Some(PlatformRoleDto::PlatformSuperadmin)
        );

        // Revoke bootstrap superadmin (Decision D-3 tombstone) and simulate pod restart.
        state
            .auth_store
            .revoke_platform_role(&root_id)
            .await
            .expect("revoke role");
        bootstrap_admin_if_configured(&state, "root@agistack.test", "StrongPass!123")
            .await
            .expect("restart bootstrap must no-op");

        assert!(
            state
                .auth_store
                .get_platform_role(&root_id)
                .await
                .expect("re-read role")
                .is_none(),
            "restarting admin-api must never clear a D-3 revocation tombstone"
        );
        let identity = state
            .auth_store
            .authenticate("root@agistack.test", "StrongPass!123", Some("default"))
            .await
            .expect("authenticate user");
        assert_eq!(identity.platform_role, None);
    }
}
