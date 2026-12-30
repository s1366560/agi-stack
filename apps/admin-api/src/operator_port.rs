//! Declarative Kubernetes Operator control port (`OperatorControlPort`), D-1 / allowlist
//! validators, and disabled fallback adapter.

use agistack_admin_contracts::{
    BackupSummaryDto, ClusterMaintenanceRequest, ClusterOverviewDto,
    CreateCubeSandboxDeploymentRequest, CubeSandboxDeployMode, CubeSandboxDeploymentDto,
    DeclarativeActionReceiptDto, FreshnessState, OperatorStatusDto, PatchClusterSpecRequest,
    PodSummaryDto, RestoreSummaryDto, TriggerBackupRequest, TriggerRestoreRequest,
    UpdateCubeSandboxDeploymentRequest,
};
use agistack_saas_governance::now_ms;
use async_trait::async_trait;

use crate::error::{AdminError, AdminResult};
pub use crate::fake_operator::FakeOperatorPort;

/// Canonical Decision D-1 rejection message (aligned with `AgiStackCubeSandbox` CRD CEL & Rust validator).
pub const D1_COMPUTE_REJECT_MESSAGE: &str = "OperatorManaged mode only manages stateless control-plane Deployments and Services; set compute_enabled=false and deploy KVM/FUSE compute nodes via infrastructure or upstream Helm";

/// Fail-closed validation enforcing Decision D-1 BEFORE any Kubernetes API call.
pub fn validate_cubesandbox_d1(
    mode: CubeSandboxDeployMode,
    compute_enabled: bool,
) -> AdminResult<()> {
    if mode == CubeSandboxDeployMode::OperatorManaged && compute_enabled {
        return Err(AdminError::BadRequest(
            D1_COMPUTE_REJECT_MESSAGE.to_string(),
        ));
    }
    Ok(())
}

/// Validate a Kubernetes RFC 1123 DNS label (`namespace`, CR `name`, or Secret `name`).
/// Strictly rejects leading/trailing whitespace to prevent namespace/map-key mismatches.
pub fn validate_k8s_name(raw: &str, field: &str) -> AdminResult<String> {
    if raw != raw.trim() {
        return Err(AdminError::BadRequest(format!(
            "{field} must not contain leading or trailing whitespace"
        )));
    }
    if raw.is_empty() || raw.len() > 63 {
        return Err(AdminError::BadRequest(format!(
            "{field} must be 1..=63 characters"
        )));
    }
    let bytes = raw.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err(AdminError::BadRequest(format!(
            "{field} must start with lowercase alphanumeric character"
        )));
    }
    if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit() {
        return Err(AdminError::BadRequest(format!(
            "{field} must end with lowercase alphanumeric character"
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(AdminError::BadRequest(format!(
            "{field} must contain only lowercase ASCII alphanumeric characters and '-'"
        )));
    }
    Ok(raw.to_string())
}

/// Strictly validate a single URL path segment (`^[A-Za-z0-9._-]{1,256}$`, excluding `.` and `..`).
/// Rejects `/`, `\`, `?`, `#`, `%`, whitespace, and control characters to prevent path/query injection.
pub fn validate_safe_path_segment(raw: &str, field: &str) -> AdminResult<String> {
    if raw.is_empty()
        || raw.len() > 256
        || raw == "."
        || raw == ".."
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(AdminError::BadRequest(format!(
            "{field} must match ^[A-Za-z0-9._-]{{1,256}}$ and must not be '.' or '..'"
        )));
    }
    Ok(raw.to_string())
}

/// Construct a deterministic RFC 1123 Kubernetes CR name `<prefix>-<infix>-<suffix>` guaranteed
/// to be `<= 63` characters even when `cluster_name` is itself 63 characters long.
pub fn safe_k8s_generated_name(cluster_name: &str, infix: &str, suffix: &str) -> String {
    let tail = format!("-{infix}-{suffix}");
    let max_prefix = 63usize.saturating_sub(tail.len());
    let sanitized: String = cluster_name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let truncated: String = sanitized.chars().take(max_prefix).collect();
    let prefix = truncated.trim_matches('-');
    let prefix = if prefix.is_empty() { "c" } else { prefix };
    format!("{prefix}{tail}")
}

/// Validate allowlisted `PatchClusterSpecRequest` fields before touching Kubernetes.
pub fn validate_cluster_spec_patch(req: &PatchClusterSpecRequest) -> AdminResult<()> {
    let any_field = req.replicas.is_some()
        || req.autoscaling_enabled.is_some()
        || req.min_replicas.is_some()
        || req.max_replicas.is_some()
        || req.image_tag.is_some()
        || req.image_digest.is_some();
    if !any_field {
        return Err(AdminError::BadRequest(
            "at least one allowlisted spec field must be provided".into(),
        ));
    }
    if req.idempotency_key.trim().is_empty() {
        return Err(AdminError::BadRequest(
            "idempotency_key is required for cluster spec updates".into(),
        ));
    }
    if let Some(replicas) = req.replicas {
        if !(0..=100).contains(&replicas) {
            return Err(AdminError::BadRequest(
                "replicas must be between 0 and 100".into(),
            ));
        }
    }
    if let Some(min_r) = req.min_replicas {
        if !(1..=100).contains(&min_r) {
            return Err(AdminError::BadRequest(
                "min_replicas must be between 1 and 100".into(),
            ));
        }
    }
    if let Some(max_r) = req.max_replicas {
        if !(1..=100).contains(&max_r) {
            return Err(AdminError::BadRequest(
                "max_replicas must be between 1 and 100".into(),
            ));
        }
        if let Some(min_r) = req.min_replicas {
            if max_r < min_r {
                return Err(AdminError::BadRequest(
                    "max_replicas must be >= min_replicas".into(),
                ));
            }
        }
    }
    if let Some(ref tag) = req.image_tag {
        if tag.trim().is_empty() || tag.chars().any(char::is_whitespace) {
            return Err(AdminError::BadRequest(
                "image_tag must be non-empty without whitespace".into(),
            ));
        }
    }
    if let Some(ref digest) = req.image_digest {
        let d = digest.trim();
        if d.is_empty() || !d.starts_with("sha256:") || d.chars().any(char::is_whitespace) {
            return Err(AdminError::BadRequest(
                "image_digest must be a valid sha256:... digest".into(),
            ));
        }
    }
    Ok(())
}

fn validate_container_image(raw: &str, field: &str) -> AdminResult<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(AdminError::BadRequest(format!(
            "{field} must be a non-empty container image reference without whitespace"
        )));
    }
    Ok(())
}

/// Validate `CreateCubeSandboxDeploymentRequest` including Decision D-1 and Operator CRD parity.
pub fn validate_create_cubesandbox(req: &CreateCubeSandboxDeploymentRequest) -> AdminResult<()> {
    validate_cubesandbox_d1(req.mode, req.compute_enabled)?;
    validate_k8s_name(&req.namespace, "namespace")?;
    validate_k8s_name(&req.name, "name")?;
    if req.domain.trim().is_empty() || req.domain.chars().any(char::is_whitespace) {
        return Err(AdminError::BadRequest(
            "domain must be a non-empty RFC 1123 domain".into(),
        ));
    }
    if req.idempotency_key.trim().is_empty() {
        return Err(AdminError::BadRequest("idempotency_key is required".into()));
    }
    if let Some(replicas) = req.api_replicas {
        if !(1..=20).contains(&replicas) {
            return Err(AdminError::BadRequest(
                "api_replicas must be between 1 and 20".into(),
            ));
        }
    }
    if let Some(ref secret_name) = req.api_key_secret_name {
        validate_k8s_name(secret_name, "api_key_secret_name")?;
    }
    if let Some(ref images) = req.control_plane_images {
        validate_container_image(&images.api, "control_plane_images.api")?;
        validate_container_image(&images.master, "control_plane_images.master")?;
        validate_container_image(&images.proxy, "control_plane_images.proxy")?;
    }
    match req.mode {
        CubeSandboxDeployMode::External => {
            let Some(ref ext) = req.external_api_url else {
                return Err(AdminError::BadRequest(
                    "external_api_url is required when mode is external".into(),
                ));
            };
            if !ext.starts_with("http://") && !ext.starts_with("https://") {
                return Err(AdminError::BadRequest(
                    "external_api_url must start with http:// or https://".into(),
                ));
            }
        }
        CubeSandboxDeployMode::OperatorManaged => {
            if req.control_plane_images.is_none() {
                return Err(AdminError::BadRequest(
                    "control_plane_images.{api,master,proxy} are required when mode is operator_managed"
                        .into(),
                ));
            }
        }
    }
    if let Some(ref url) = req.webhook_receiver_url {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(AdminError::BadRequest(
                "webhook_receiver_url must start with http:// or https://".into(),
            ));
        }
    }
    Ok(())
}

/// Compute explicit freshness & stale reason from Kubernetes CR `generation` vs `observed_generation`.
pub fn compute_cr_freshness(
    generation: i64,
    observed_generation: Option<i64>,
) -> (FreshnessState, Option<String>) {
    match observed_generation {
        None => (
            FreshnessState::Unknown,
            Some("operator has not yet observed this resource".into()),
        ),
        Some(obs) if obs < generation => (
            FreshnessState::Stale,
            Some(format!(
                "operator observed generation {obs} lags desired generation {generation}"
            )),
        ),
        Some(_) => (FreshnessState::Fresh, None),
    }
}

/// Declarative Kubernetes Operator control-plane port (never handles raw Secrets or arbitrary YAML).
#[async_trait]
pub trait OperatorControlPort: Send + Sync {
    async fn operator_status(&self) -> AdminResult<OperatorStatusDto>;

    async fn list_clusters(
        &self,
        namespaces: Option<&[String]>,
    ) -> AdminResult<Vec<ClusterOverviewDto>>;

    async fn get_cluster(
        &self,
        namespace: &str,
        name: &str,
    ) -> AdminResult<Option<ClusterOverviewDto>>;

    async fn list_cluster_pods(
        &self,
        namespace: &str,
        cluster_name: &str,
    ) -> AdminResult<Vec<PodSummaryDto>>;

    async fn list_backups(
        &self,
        namespace: &str,
        cluster_name: &str,
    ) -> AdminResult<Vec<BackupSummaryDto>>;

    async fn list_restores(
        &self,
        namespace: &str,
        cluster_name: &str,
    ) -> AdminResult<Vec<RestoreSummaryDto>>;

    async fn patch_cluster_spec(
        &self,
        namespace: &str,
        name: &str,
        req: &PatchClusterSpecRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto>;

    async fn set_cluster_maintenance(
        &self,
        namespace: &str,
        name: &str,
        req: &ClusterMaintenanceRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto>;

    async fn create_backup(
        &self,
        namespace: &str,
        cluster_name: &str,
        req: &TriggerBackupRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto>;

    async fn create_restore(
        &self,
        namespace: &str,
        cluster_name: &str,
        req: &TriggerRestoreRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto>;

    async fn list_cubesandboxes(
        &self,
        namespaces: Option<&[String]>,
    ) -> AdminResult<Vec<CubeSandboxDeploymentDto>>;

    async fn get_cubesandbox(
        &self,
        namespace: &str,
        name: &str,
    ) -> AdminResult<Option<CubeSandboxDeploymentDto>>;

    async fn create_cubesandbox(
        &self,
        req: &CreateCubeSandboxDeploymentRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto>;

    async fn patch_cubesandbox(
        &self,
        namespace: &str,
        name: &str,
        req: &UpdateCubeSandboxDeploymentRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto>;

    async fn delete_cubesandbox(
        &self,
        namespace: &str,
        name: &str,
    ) -> AdminResult<DeclarativeActionReceiptDto>;
}

/// Read-safe disabled adapter used when `AGISTACK_OPERATOR_CONTROL_ENABLED=false`.
#[derive(Debug, Clone, Default)]
pub struct DisabledOperatorPort {
    pub watch_namespace: Option<String>,
}

#[async_trait]
impl OperatorControlPort for DisabledOperatorPort {
    async fn operator_status(&self) -> AdminResult<OperatorStatusDto> {
        Ok(OperatorStatusDto {
            freshness: FreshnessState::Unknown,
            reachable: false,
            ready: false,
            is_leader: false,
            watch_namespace: self.watch_namespace.clone(),
            version: None,
            reconciles_total: None,
            reconcile_errors_total: None,
            uptime_seconds: None,
            observed_at_ms: now_ms(),
            error_detail: Some(
                "operator control is disabled (AGISTACK_OPERATOR_CONTROL_ENABLED=false)".into(),
            ),
        })
    }

    async fn list_clusters(
        &self,
        _namespaces: Option<&[String]>,
    ) -> AdminResult<Vec<ClusterOverviewDto>> {
        Ok(Vec::new())
    }

    async fn get_cluster(
        &self,
        _namespace: &str,
        _name: &str,
    ) -> AdminResult<Option<ClusterOverviewDto>> {
        Ok(None)
    }

    async fn list_cluster_pods(
        &self,
        _namespace: &str,
        _cluster_name: &str,
    ) -> AdminResult<Vec<PodSummaryDto>> {
        Ok(Vec::new())
    }

    async fn list_backups(
        &self,
        _namespace: &str,
        _cluster_name: &str,
    ) -> AdminResult<Vec<BackupSummaryDto>> {
        Ok(Vec::new())
    }

    async fn list_restores(
        &self,
        _namespace: &str,
        _cluster_name: &str,
    ) -> AdminResult<Vec<RestoreSummaryDto>> {
        Ok(Vec::new())
    }

    async fn patch_cluster_spec(
        &self,
        _namespace: &str,
        _name: &str,
        req: &PatchClusterSpecRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        validate_cluster_spec_patch(req)?;
        Err(AdminError::ServiceUnavailable(
            "operator control is disabled".into(),
        ))
    }

    async fn set_cluster_maintenance(
        &self,
        _namespace: &str,
        _name: &str,
        _req: &ClusterMaintenanceRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        Err(AdminError::ServiceUnavailable(
            "operator control is disabled".into(),
        ))
    }

    async fn create_backup(
        &self,
        _namespace: &str,
        _cluster_name: &str,
        _req: &TriggerBackupRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        Err(AdminError::ServiceUnavailable(
            "operator control is disabled".into(),
        ))
    }

    async fn create_restore(
        &self,
        _namespace: &str,
        _cluster_name: &str,
        _req: &TriggerRestoreRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        Err(AdminError::ServiceUnavailable(
            "operator control is disabled".into(),
        ))
    }

    async fn list_cubesandboxes(
        &self,
        _namespaces: Option<&[String]>,
    ) -> AdminResult<Vec<CubeSandboxDeploymentDto>> {
        Ok(Vec::new())
    }

    async fn get_cubesandbox(
        &self,
        _namespace: &str,
        _name: &str,
    ) -> AdminResult<Option<CubeSandboxDeploymentDto>> {
        Ok(None)
    }

    async fn create_cubesandbox(
        &self,
        req: &CreateCubeSandboxDeploymentRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        validate_create_cubesandbox(req)?;
        Err(AdminError::ServiceUnavailable(
            "operator control is disabled".into(),
        ))
    }

    async fn patch_cubesandbox(
        &self,
        _namespace: &str,
        _name: &str,
        _req: &UpdateCubeSandboxDeploymentRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        Err(AdminError::ServiceUnavailable(
            "operator control is disabled".into(),
        ))
    }

    async fn delete_cubesandbox(
        &self,
        _namespace: &str,
        _name: &str,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        Err(AdminError::ServiceUnavailable(
            "operator control is disabled".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_k8s_name_rejects_leading_and_trailing_whitespace() {
        for padded in [
            " agistack-alpha",
            "agistack-alpha ",
            " agistack-alpha ",
            "\tagistack-alpha",
            "agistack-alpha\n",
            "   ",
            "",
        ] {
            let err = validate_k8s_name(padded, "namespace")
                .expect_err("padded or empty k8s name must be rejected");
            assert!(
                matches!(err, AdminError::BadRequest(_)),
                "expected 400 BadRequest for '{padded:?}', got {err}"
            );
        }
        assert_eq!(
            validate_k8s_name("agistack-alpha", "namespace").expect("valid RFC 1123 name"),
            "agistack-alpha"
        );
    }
}
