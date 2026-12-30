//! `AgiStackCubeSandbox` (`agistack.io/v1alpha1`) custom resource definition and validation.
//!
//! Enforces Decision D-1: supports `External` registration and stateless `OperatorManaged`
//! control-plane Deployments/Services (`api`, `master`, `proxy`) ONLY, strictly rejecting
//! `mode == OperatorManaged && computeEnabled == true` in both CRD CEL rules and Rust validation.

use k8s_openapi::api::core::v1::ResourceRequirements;
use k8s_openapi::api::networking::v1::NetworkPolicyEgressRule;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector;
use kube::{CustomResource, KubeSchema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::admin_portal::validate_http_url;
use super::{Condition, SecretKeyRef};

fn default_cubesandbox_api_replicas() -> i32 {
    1
}

/// Decision D-1 rejection message shared by CRD CEL validation, Rust `validate()`, and reconciler status.
pub const COMPUTE_NODES_UNSUPPORTED_MESSAGE: &str = "OperatorManaged mode only manages stateless control-plane Deployments and Services; set computeEnabled=false and deploy KVM/FUSE compute nodes via infrastructure or upstream Helm";

/// Management mode for an `AgiStackCubeSandbox` CR.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum CubeSandboxCrMode {
    /// Registers an externally operated CubeSandbox deployment without creating child workloads.
    #[default]
    External,
    /// Reconciles stateless CubeSandbox control-plane Deployments and Services (`api`, `master`, `proxy`) only.
    OperatorManaged,
}

/// Explicit container image references for stateless CubeSandbox control-plane workloads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CubeSandboxControlPlaneImages {
    /// Container image for the stateless `cube-api` control-plane Deployment.
    #[schemars(length(min = 1))]
    pub api: String,
    /// Container image for the stateless `cube-master` control-plane Deployment.
    #[schemars(length(min = 1))]
    pub master: String,
    /// Container image for the stateless `cube-proxy` control-plane Deployment.
    #[schemars(length(min = 1))]
    pub proxy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pull_secrets: Vec<String>,
}

impl CubeSandboxControlPlaneImages {
    pub fn validate(&self) -> Result<(), String> {
        if self.api.trim().is_empty() {
            return Err("spec.controlPlaneImages.api must be non-empty".into());
        }
        if self.master.trim().is_empty() {
            return Err("spec.controlPlaneImages.master must be non-empty".into());
        }
        if self.proxy.trim().is_empty() {
            return Err("spec.controlPlaneImages.proxy must be non-empty".into());
        }
        if let Some(ref policy) = self.pull_policy {
            if !matches!(policy.as_str(), "Always" | "IfNotPresent" | "Never") {
                return Err(format!(
                    "spec.controlPlaneImages.pullPolicy '{policy}' must be one of Always, IfNotPresent, or Never"
                ));
            }
        }
        if self.pull_secrets.iter().any(|s| s.trim().is_empty()) {
            return Err("spec.controlPlaneImages.pullSecrets entries must be non-empty".into());
        }
        Ok(())
    }
}

/// Optional NetworkPolicy settings for stateless `OperatorManaged` CubeSandbox control-plane pods.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CubeSandboxNetworkPolicySpec {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress_namespace_selector: Option<LabelSelector>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress_pod_selector: Option<LabelSelector>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_namespace_selector: Option<LabelSelector>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_pod_selector: Option<LabelSelector>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_egress_rules: Vec<NetworkPolicyEgressRule>,
}

/// Validate a non-empty RFC 1123 DNS subdomain (e.g. `cube.internal` or `sandbox.example.com`).
pub(crate) fn validate_rfc1123_domain(raw: &str, field: &str) -> Result<(), String> {
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "{field} must not contain whitespace or control characters"
        ));
    }
    if raw.is_empty() || raw.len() > 253 {
        return Err(format!(
            "{field} must be a non-empty RFC 1123 domain (1..=253 characters)"
        ));
    }
    for label in raw.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!(
                "{field} '{raw}' contains an empty or overlong DNS label"
            ));
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
            return Err(format!(
                "{field} '{raw}' labels must start with lowercase ASCII alphanumeric characters"
            ));
        }
        if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit()
        {
            return Err(format!(
                "{field} '{raw}' labels must end with lowercase ASCII alphanumeric characters"
            ));
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        {
            return Err(format!(
                "{field} '{raw}' must contain only lowercase ASCII alphanumeric characters, '-', and '.'"
            ));
        }
    }
    Ok(())
}

/// Desired state for an external or stateless Operator-managed CubeSandbox deployment.
#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, KubeSchema)]
#[kube(
    group = "agistack.io",
    version = "v1alpha1",
    kind = "AgiStackCubeSandbox",
    plural = "agistackcubesandboxes",
    singular = "agistackcubesandbox",
    namespaced,
    shortname = "agics",
    status = "AgiStackCubeSandboxStatus",
    doc = "Declarative registration (External) or stateless control-plane deployment (OperatorManaged) of CubeSandbox.",
    printcolumn = r#"{"name":"Mode","type":"string","jsonPath":".spec.mode"}"#,
    printcolumn = r#"{"name":"Phase","type":"string","jsonPath":".status.phase"}"#,
    printcolumn = r#"{"name":"Domain","type":"string","jsonPath":".spec.domain"}"#,
    printcolumn = r#"{"name":"ApiReady","type":"integer","jsonPath":".status.apiReplicasReady"}"#,
    printcolumn = r#"{"name":"Endpoint","type":"string","jsonPath":".status.apiEndpoint"}"#,
    printcolumn = r#"{"name":"Age","type":"date","jsonPath":".metadata.creationTimestamp"}"#
)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    validation = Rule::new("self.mode == oldSelf.mode").message("spec.mode is immutable; delete and recreate the AgiStackCubeSandbox CR to switch between External and OperatorManaged so Kubernetes garbage-collects owned workloads"),
    validation = Rule::new("!(self.mode == 'OperatorManaged' && self.computeEnabled)").message("OperatorManaged mode only manages stateless control-plane Deployments and Services; set computeEnabled=false and deploy KVM/FUSE compute nodes via infrastructure or upstream Helm"),
    validation = Rule::new("self.mode != 'External' || (has(self.externalApiUrl) && (self.externalApiUrl.startsWith('http://') || self.externalApiUrl.startsWith('https://')))").message("spec.externalApiUrl starting with http:// or https:// is required when spec.mode is External"),
    validation = Rule::new("self.mode != 'OperatorManaged' || (has(self.controlPlaneImages) && size(self.controlPlaneImages.api) > 0 && size(self.controlPlaneImages.master) > 0 && size(self.controlPlaneImages.proxy) > 0)").message("spec.controlPlaneImages.{api,master,proxy} are required when spec.mode is OperatorManaged"),
    validation = Rule::new("self.apiReplicas >= 1 && self.apiReplicas <= 20").message("spec.apiReplicas must be between 1 and 20"),
    validation = Rule::new("!has(self.webhookReceiverUrl) || self.webhookReceiverUrl.startsWith('http://') || self.webhookReceiverUrl.startsWith('https://')").message("spec.webhookReceiverUrl must start with http:// or https:// when set")
)]
pub struct AgiStackCubeSandboxSpec {
    /// Deployment mode: `External` registration or stateless `OperatorManaged` control plane.
    #[serde(default)]
    pub mode: CubeSandboxCrMode,
    /// Base RFC 1123 domain used for CubeSandbox routing (e.g. `cube.internal`).
    #[schemars(length(min = 1, max = 253))]
    pub domain: String,
    /// External CubeSandbox API base URL (required when `mode == External`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_api_url: Option<String>,
    /// Desired `cube-api` control-plane replica count (default `1`, range `1..=20`).
    #[serde(default = "default_cubesandbox_api_replicas")]
    #[schemars(range(min = 1, max = 20))]
    pub api_replicas: i32,
    /// Must remain `false` in `OperatorManaged` mode (Decision D-1: KVM/FUSE compute nodes are deployed independently).
    #[serde(default)]
    pub compute_enabled: bool,
    /// Explicit container images for `api`, `master`, and `proxy` (required when `mode == OperatorManaged`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_plane_images: Option<CubeSandboxControlPlaneImages>,
    /// Optional Secret key reference injected as `CUBE_API_KEY` via `secretKeyRef` (never read by the Operator).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_secret_ref: Option<SecretKeyRef>,
    /// Optional Secret key reference injected as `DATABASE_URL` into `OperatorManaged` control-plane Pods.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_url_secret_ref: Option<SecretKeyRef>,
    /// Optional HTTP(S) webhook receiver URL pointing to `admin-api` `/admin/api/v1/webhooks/cubesandbox`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_receiver_url: Option<String>,
    /// Optional NetworkPolicy settings for stateless `OperatorManaged` control-plane Pods.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_policy: Option<CubeSandboxNetworkPolicySpec>,
    /// Optional resource requests/limits override applied to stateless control-plane Pods.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_resources: Option<ResourceRequirements>,
}

impl AgiStackCubeSandboxSpec {
    /// Returns `true` when this spec violates Decision D-1 (`OperatorManaged && computeEnabled == true`).
    pub fn is_unsupported_compute_config(&self) -> bool {
        self.mode == CubeSandboxCrMode::OperatorManaged && self.compute_enabled
    }

    /// Fail-closed validation enforcing Decision D-1 and all mode-specific invariants.
    pub fn validate(&self) -> Result<(), String> {
        if self.is_unsupported_compute_config() {
            return Err(COMPUTE_NODES_UNSUPPORTED_MESSAGE.to_string());
        }
        validate_rfc1123_domain(&self.domain, "spec.domain")?;
        if !(1..=20).contains(&self.api_replicas) {
            return Err("spec.apiReplicas must be between 1 and 20".into());
        }
        match self.mode {
            CubeSandboxCrMode::External => {
                let Some(ref ext_url) = self.external_api_url else {
                    return Err("spec.externalApiUrl is required when spec.mode is External".into());
                };
                validate_http_url(ext_url, "spec.externalApiUrl")?;
                if let Some(ref images) = self.control_plane_images {
                    images.validate()?;
                }
            }
            CubeSandboxCrMode::OperatorManaged => {
                let Some(ref images) = self.control_plane_images else {
                    return Err(
                        "spec.controlPlaneImages.{api,master,proxy} are required when spec.mode is OperatorManaged"
                            .into(),
                    );
                };
                images.validate()?;
                if let Some(ref ext_url) = self.external_api_url {
                    validate_http_url(ext_url, "spec.externalApiUrl")?;
                }
            }
        }
        if let Some(ref key_ref) = self.api_key_secret_ref {
            key_ref.validate("spec.apiKeySecretRef")?;
        }
        if let Some(ref db_ref) = self.database_url_secret_ref {
            db_ref.validate("spec.databaseUrlSecretRef")?;
        }
        if let Some(ref webhook_url) = self.webhook_receiver_url {
            validate_http_url(webhook_url, "spec.webhookReceiverUrl")?;
        }
        Ok(())
    }
}

/// Lifecycle phase of an `AgiStackCubeSandbox`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum CubeSandboxPhase {
    #[default]
    Pending,
    Provisioning,
    Ready,
    Degraded,
    Invalid,
}

/// Observed status of an `AgiStackCubeSandbox` aligned 1:1 with `CubeSandboxDeploymentDto`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgiStackCubeSandboxStatus {
    #[serde(default)]
    pub phase: CubeSandboxPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_endpoint: Option<String>,
    #[serde(default)]
    pub api_replicas_ready: i32,
    #[serde(default)]
    pub master_replicas_ready: i32,
    #[serde(default)]
    pub proxy_replicas_ready: i32,
    #[serde(default)]
    pub compute_ready_nodes: i32,
    #[serde(default)]
    pub compute_desired_nodes: i32,
    #[serde(default)]
    pub webhook_configured: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
}
