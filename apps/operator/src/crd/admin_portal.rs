//! `AgiStackAdminPortal` (`agistack.io/v1alpha1`) custom resource definition and validation.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use k8s_openapi::api::core::v1::{
    Affinity, ResourceRequirements, Toleration, TopologySpreadConstraint,
};
use k8s_openapi::api::networking::v1::NetworkPolicyEgressRule;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector;
use kube::{CustomResource, KubeSchema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

use super::{
    default_true, Condition, ImageSpec, IngressSpec, NetworkPolicyEgressMode, PdbSpec, SecretKeyRef,
};

fn default_admin_portal_replicas() -> i32 {
    2
}

fn default_admin_portal_metrics_port() -> i32 {
    9091
}

fn default_admin_portal_termination_grace_seconds() -> i64 {
    30
}

fn default_admin_portal_egress_mode() -> NetworkPolicyEgressMode {
    NetworkPolicyEgressMode::DenyAllExceptExtra
}

fn ipv4_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    }
}

fn ipv6_mask(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    }
}

const LINK_LOCAL_V4: (Ipv4Addr, u8) = (Ipv4Addr::new(169, 254, 0, 0), 16);
const LINK_LOCAL_V6: (Ipv6Addr, u8) = (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10);
const AWS_IMDS_V6: (Ipv6Addr, u8) = (Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254), 128);

fn v4_within(a: Ipv4Addr, a_len: u8, b: Ipv4Addr, b_len: u8) -> bool {
    a_len >= b_len && (u32::from(a) & ipv4_mask(b_len)) == (u32::from(b) & ipv4_mask(b_len))
}

fn v6_within(a: Ipv6Addr, a_len: u8, b: Ipv6Addr, b_len: u8) -> bool {
    a_len >= b_len && (u128::from(a) & ipv6_mask(b_len)) == (u128::from(b) & ipv6_mask(b_len))
}

/// Parse and validate a non-wildcard egress CIDR, rejecting link-local and cloud IMDS ranges.
pub(crate) fn parse_safe_egress_cidr(raw: &str, field: &str) -> Result<(IpAddr, u8), String> {
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "{field} entry '{raw}' must not contain whitespace or control characters"
        ));
    }
    let Some((addr_str, prefix_str)) = raw.split_once('/') else {
        return Err(format!(
            "{field} entry '{raw}' must be a valid CIDR (e.g. 10.20.0.0/16)"
        ));
    };
    if prefix_str.contains('/') {
        return Err(format!("{field} entry '{raw}' is not a valid CIDR"));
    }
    let addr: IpAddr = addr_str
        .parse()
        .map_err(|_| format!("{field} entry '{raw}' has an invalid IP address"))?;
    let prefix: u8 = prefix_str
        .parse()
        .map_err(|_| format!("{field} entry '{raw}' has an invalid CIDR prefix length"))?;

    match addr {
        IpAddr::V4(v4) => {
            if prefix > 32 {
                return Err(format!("{field} entry '{raw}' IPv4 prefix must be <= 32"));
            }
            if prefix == 0 {
                return Err(format!(
                    "{field} entry '{raw}' wildcard 0.0.0.0/0 is forbidden; use egressMode: RestrictedPublicHttps for IMDS-safe public HTTPS"
                ));
            }
            if v4_within(v4, prefix, LINK_LOCAL_V4.0, LINK_LOCAL_V4.1) {
                return Err(format!(
                    "{field} entry '{raw}' targets link-local / cloud IMDS range 169.254.0.0/16 which is forbidden"
                ));
            }
        }
        IpAddr::V6(v6) => {
            if prefix > 128 {
                return Err(format!("{field} entry '{raw}' IPv6 prefix must be <= 128"));
            }
            if prefix == 0 {
                return Err(format!(
                    "{field} entry '{raw}' wildcard ::/0 is forbidden; use egressMode: RestrictedPublicHttps for IMDS-safe public HTTPS"
                ));
            }
            if v6_within(v6, prefix, LINK_LOCAL_V6.0, LINK_LOCAL_V6.1) {
                return Err(format!(
                    "{field} entry '{raw}' targets IPv6 link-local range fe80::/10 which is forbidden"
                ));
            }
            if v6_within(v6, prefix, AWS_IMDS_V6.0, AWS_IMDS_V6.1) {
                return Err(format!(
                    "{field} entry '{raw}' targets cloud IMDS address fd00:ec2::254/128 which is forbidden"
                ));
            }
        }
    }
    Ok((addr, prefix))
}

/// Return any link-local / IMDS `except` exclusions required when a valid supernet strictly contains them.
pub(crate) fn imds_except_for_cidr(addr: IpAddr, prefix: u8) -> Vec<String> {
    let mut except = Vec::new();
    match addr {
        IpAddr::V4(v4) => {
            if v4_within(LINK_LOCAL_V4.0, LINK_LOCAL_V4.1, v4, prefix) {
                except.push("169.254.0.0/16".to_string());
                except.push("169.254.169.254/32".to_string());
            }
        }
        IpAddr::V6(v6) => {
            if v6_within(LINK_LOCAL_V6.0, LINK_LOCAL_V6.1, v6, prefix) {
                except.push("fe80::/10".to_string());
            }
            if v6_within(AWS_IMDS_V6.0, AWS_IMDS_V6.1, v6, prefix) {
                except.push("fd00:ec2::254/128".to_string());
            }
        }
    }
    except
}

pub(crate) fn validate_http_url(raw: &str, field: &str) -> Result<(), String> {
    if raw.chars().any(char::is_control) {
        return Err(format!("{field} must not contain control characters"));
    }
    let trimmed = raw.trim();
    if trimmed.chars().any(char::is_whitespace) {
        return Err(format!("{field} must not contain whitespace"));
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(format!("{field} must start with http:// or https://"));
    }
    let parsed = Url::parse(trimmed).map_err(|err| format!("{field} is not a valid URL: {err}"))?;
    if parsed.host_str().is_none() {
        return Err(format!("{field} must include a valid host"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "{field} must not embed credentials; reference secrets via secretKeyRef"
        ));
    }
    Ok(())
}

/// Desired state for an independent AGI Stack SaaS Admin Portal deployment (`admin-api` + `admin-web`).
#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, KubeSchema)]
#[kube(
    group = "agistack.io",
    version = "v1alpha1",
    kind = "AgiStackAdminPortal",
    plural = "agistackadminportals",
    singular = "agistackadminportal",
    namespaced,
    shortname = "agiap",
    status = "AgiStackAdminPortalStatus",
    doc = "Declarative deployment of the independent AGI Stack SaaS Admin Portal (admin-api + admin-web).",
    printcolumn = r#"{"name":"Phase","type":"string","jsonPath":".status.phase"}"#,
    printcolumn = r#"{"name":"Ready","type":"integer","jsonPath":".status.readyReplicas"}"#,
    printcolumn = r#"{"name":"Desired","type":"integer","jsonPath":".status.desiredReplicas"}"#,
    printcolumn = r#"{"name":"Endpoint","type":"string","jsonPath":".status.serviceEndpoint"}"#,
    printcolumn = r#"{"name":"Age","type":"date","jsonPath":".metadata.creationTimestamp"}"#
)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    validation = Rule::new("self.replicas >= 1 && self.replicas <= 20").message("spec.replicas must be between 1 and 20")
)]
pub struct AgiStackAdminPortalSpec {
    /// Container image specification for `agistack-admin-api` (and bundled `admin-web` assets when `webImage` is omitted).
    pub image: ImageSpec,
    /// Optional separate static asset image for `admin-web` copied into an ephemeral read-only volume on startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_image: Option<ImageSpec>,
    /// Desired replica count (default `2`, range `1..=20`).
    #[serde(default = "default_admin_portal_replicas")]
    #[schemars(range(min = 1, max = 20))]
    pub replicas: i32,
    /// Portal authentication, optional vault key, and bootstrap admin secret references.
    pub auth: AdminPortalAuthSpec,
    /// External PostgreSQL database connection secret and pool settings.
    pub database: AdminPortalDatabaseSpec,
    /// Kubernetes Operator control integration settings (least-privilege ServiceAccount opt-in).
    #[serde(default)]
    pub operator_control: AdminPortalOperatorControlSpec,
    /// Optional Kubernetes Ingress routing exclusively to HTTP port `8080` (never metrics).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress: Option<IngressSpec>,
    /// NetworkPolicy settings (defaults to enabled with strict egress restricted to DNS, in-cluster metrics, and configured rules).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_policy: Option<AdminPortalNetworkPolicySpec>,
    /// Optional PodDisruptionBudget overrides (defaults to enabled when `replicas >= 2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdb: Option<PdbSpec>,
    /// Isolated internal Prometheus metrics port and opt-in ServiceMonitor settings.
    #[serde(default)]
    pub monitoring: AdminPortalMonitoringSpec,
    /// Pod resource requests/limits, scheduling overrides, and graceful termination period.
    #[serde(default)]
    pub pod: AdminPortalPodSpec,
}

impl AgiStackAdminPortalSpec {
    /// Validate all structural, port, secret-reference, and security invariants on the admin portal spec.
    pub fn validate(&self) -> Result<(), String> {
        self.image.validate()?;
        if let Some(ref web) = self.web_image {
            web.validate()
                .map_err(|err| err.replace("spec.image", "spec.webImage"))?;
        }
        if !(1..=20).contains(&self.replicas) {
            return Err("spec.replicas must be between 1 and 20".into());
        }
        self.auth.validate()?;
        self.database.validate()?;
        self.operator_control.validate()?;
        if let Some(ref ingress) = self.ingress {
            ingress.validate()?;
        }
        if let Some(ref np) = self.network_policy {
            np.validate()?;
        }
        if let Some(ref pdb) = self.pdb {
            pdb.validate_for_replicas(self.replicas)?;
        }
        self.monitoring.validate()?;
        self.pod.validate()?;
        Ok(())
    }
}

/// Authentication and optional bootstrap administrator secret references for the Admin Portal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, KubeSchema)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    validation = Rule::new("has(self.bootstrapAdminEmail) == has(self.bootstrapAdminPasswordSecretRef)").message("spec.auth.bootstrapAdminEmail and spec.auth.bootstrapAdminPasswordSecretRef must either both be set or both be omitted")
)]
pub struct AdminPortalAuthSpec {
    /// Secret key reference for the portal session/HMAC signing key (`SECRET_KEY`).
    pub secret_key_ref: SecretKeyRef,
    /// Optional Secret key reference for the shared AES-256-GCM vault master key (`AGISTACK_VAULT_MASTER_KEY`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_master_key_ref: Option<SecretKeyRef>,
    /// Optional initial platform superadmin email seeded on an empty database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_admin_email: Option<String>,
    /// Optional Secret key reference storing the initial platform superadmin password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_admin_password_secret_ref: Option<SecretKeyRef>,
}

impl AdminPortalAuthSpec {
    pub fn validate(&self) -> Result<(), String> {
        self.secret_key_ref.validate("spec.auth.secretKeyRef")?;
        if let Some(ref vault_ref) = self.vault_master_key_ref {
            vault_ref.validate("spec.auth.vaultMasterKeyRef")?;
        }
        if self.bootstrap_admin_email.is_some()
            != self.bootstrap_admin_password_secret_ref.is_some()
        {
            return Err(
                "spec.auth.bootstrapAdminEmail and spec.auth.bootstrapAdminPasswordSecretRef must either both be set or both be omitted"
                    .into(),
            );
        }
        if let Some(ref email) = self.bootstrap_admin_email {
            if email.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(
                    "spec.auth.bootstrapAdminEmail must not contain whitespace or control characters"
                        .into(),
                );
            }
            let Some((local, domain)) = email.split_once('@') else {
                return Err("spec.auth.bootstrapAdminEmail must be a valid email address".into());
            };
            if local.is_empty()
                || domain.is_empty()
                || domain.contains('@')
                || !domain.contains('.')
                || domain.starts_with('.')
                || domain.ends_with('.')
                || domain.contains("..")
            {
                return Err("spec.auth.bootstrapAdminEmail must be a valid email address".into());
            }
        }
        if let Some(ref pw_ref) = self.bootstrap_admin_password_secret_ref {
            pw_ref.validate("spec.auth.bootstrapAdminPasswordSecretRef")?;
        }
        Ok(())
    }
}

/// External PostgreSQL database settings for `AgiStackAdminPortal`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminPortalDatabaseSpec {
    /// Secret key reference containing `DATABASE_URL`.
    pub url_secret_ref: SecretKeyRef,
    /// Optional PostgreSQL logical project identifier (`AGISTACK_PG_PROJECT_ID`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Optional maximum PostgreSQL pool connections (`AGISTACK_PG_MAX_CONNECTIONS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub max_connections: Option<u32>,
}

impl AdminPortalDatabaseSpec {
    pub fn validate(&self) -> Result<(), String> {
        self.url_secret_ref.validate("spec.database.urlSecretRef")?;
        if let Some(ref project_id) = self.project_id {
            if project_id.trim().is_empty() {
                return Err("spec.database.projectId must be non-empty when set".into());
            }
        }
        if matches!(self.max_connections, Some(0)) {
            return Err("spec.database.maxConnections must be >= 1".into());
        }
        Ok(())
    }
}

/// Operator control-plane integration settings for `AgiStackAdminPortal`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, KubeSchema)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    validation = Rule::new("!has(self.serviceAccountName) || (size(self.serviceAccountName.trim()) > 0 && self.serviceAccountName.trim() != 'default')").message("spec.operatorControl.serviceAccountName must reference an explicit non-default least-privilege ServiceAccount when set"),
    validation = Rule::new("!has(self.operatorMetricsUrl) || self.operatorMetricsUrl.startsWith('http://') || self.operatorMetricsUrl.startsWith('https://')").message("spec.operatorControl.operatorMetricsUrl must start with http:// or https:// when set")
)]
pub struct AdminPortalOperatorControlSpec {
    /// Enable declarative Kubernetes Operator integration (default `true`).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional namespace scope for Operator CR visibility (`AGISTACK_OPERATOR_WATCH_NAMESPACE`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_namespace: Option<String>,
    /// Explicit least-privilege ServiceAccount name mounted ONLY when `enabled == true` (never `"default"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_account_name: Option<String>,
    /// Optional internal HTTP URL for scraping `agistack-operator` status/metrics (`AGISTACK_OPERATOR_METRICS_URL`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_metrics_url: Option<String>,
}

impl Default for AdminPortalOperatorControlSpec {
    fn default() -> Self {
        Self {
            enabled: true,
            watch_namespace: None,
            service_account_name: None,
            operator_metrics_url: None,
        }
    }
}

impl AdminPortalOperatorControlSpec {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref ns) = self.watch_namespace {
            if ns.trim().is_empty() {
                return Err(
                    "spec.operatorControl.watchNamespace must be non-empty when set".into(),
                );
            }
        }
        if let Some(ref sa) = self.service_account_name {
            let trimmed = sa.trim();
            if trimmed.is_empty() {
                return Err(
                    "spec.operatorControl.serviceAccountName must be non-empty when set".into(),
                );
            }
            if trimmed == "default" {
                return Err(
                    "spec.operatorControl.serviceAccountName must not be 'default'; bind a dedicated least-privilege ServiceAccount"
                        .into(),
                );
            }
        }
        if let Some(ref url) = self.operator_metrics_url {
            validate_http_url(url, "spec.operatorControl.operatorMetricsUrl")?;
        }
        Ok(())
    }
}

/// NetworkPolicy configuration for `AgiStackAdminPortal` (enabled by default).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminPortalNetworkPolicySpec {
    /// Enable NetworkPolicy enforcement (default `true`).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Egress policy posture (default `DenyAllExceptExtra` restricting egress to DNS, in-cluster metrics, and configured rules).
    #[serde(default = "default_admin_portal_egress_mode")]
    pub egress_mode: NetworkPolicyEgressMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress_namespace_selector: Option<LabelSelector>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress_pod_selector: Option<LabelSelector>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitoring_namespace_selector: Option<LabelSelector>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_namespace_selector: Option<LabelSelector>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_pod_selector: Option<LabelSelector>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_egress_rules: Vec<NetworkPolicyEgressRule>,
    /// Optional explicit CIDR blocks allowed for outbound backing services (PostgreSQL, Kubernetes API, external providers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_egress_cidrs: Vec<String>,
}

impl Default for AdminPortalNetworkPolicySpec {
    fn default() -> Self {
        Self {
            enabled: true,
            egress_mode: default_admin_portal_egress_mode(),
            ingress_namespace_selector: None,
            ingress_pod_selector: None,
            monitoring_namespace_selector: None,
            dns_namespace_selector: None,
            dns_pod_selector: None,
            extra_egress_rules: Vec::new(),
            extra_egress_cidrs: Vec::new(),
        }
    }
}

impl AdminPortalNetworkPolicySpec {
    pub fn validate(&self) -> Result<(), String> {
        for cidr in &self.extra_egress_cidrs {
            parse_safe_egress_cidr(cidr, "spec.networkPolicy.extraEgressCidrs")?;
        }
        Ok(())
    }
}

/// Isolated Prometheus metrics listener and opt-in ServiceMonitor settings for `AgiStackAdminPortal`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, KubeSchema)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    validation = Rule::new("self.metricsPort >= 1024 && self.metricsPort <= 65535 && self.metricsPort != 8080").message("spec.monitoring.metricsPort must be in 1024..=65535 and cannot collide with main HTTP port 8080")
)]
pub struct AdminPortalMonitoringSpec {
    /// Internal Prometheus metrics listener port (default `9091`, range `1024..=65535`, cannot be `8080`).
    #[serde(default = "default_admin_portal_metrics_port")]
    #[schemars(range(min = 1024, max = 65535))]
    pub metrics_port: i32,
    /// Emit an opt-in Prometheus Operator `ServiceMonitor` targeting the internal metrics port (default `false`).
    #[serde(default)]
    pub service_monitor: bool,
    /// Optional Prometheus scrape interval override (default `"30s"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<String>,
    /// Optional additional labels merged onto the generated `ServiceMonitor` metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub additional_labels: BTreeMap<String, String>,
}

impl Default for AdminPortalMonitoringSpec {
    fn default() -> Self {
        Self {
            metrics_port: default_admin_portal_metrics_port(),
            service_monitor: false,
            interval: None,
            additional_labels: BTreeMap::new(),
        }
    }
}

impl AdminPortalMonitoringSpec {
    pub fn validate(&self) -> Result<(), String> {
        if !(1024..=65535).contains(&self.metrics_port) {
            return Err("spec.monitoring.metricsPort must be in 1024..=65535".into());
        }
        if self.metrics_port == 8080 {
            return Err(
                "spec.monitoring.metricsPort cannot collide with main HTTP port 8080".into(),
            );
        }
        Ok(())
    }
}

/// Pod scheduling, resource requirements, annotations, and termination grace settings for `AgiStackAdminPortal`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminPortalPodSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceRequirements>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub node_selector: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tolerations: Vec<Toleration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity: Option<Affinity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topology_spread_constraints: Vec<TopologySpreadConstraint>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pod_annotations: BTreeMap<String, String>,
    /// Graceful pod termination period in seconds (default `30`).
    #[serde(default = "default_admin_portal_termination_grace_seconds")]
    #[schemars(range(min = 1))]
    pub termination_grace_period_seconds: i64,
}

impl Default for AdminPortalPodSpec {
    fn default() -> Self {
        Self {
            resources: None,
            node_selector: BTreeMap::new(),
            tolerations: Vec::new(),
            affinity: None,
            topology_spread_constraints: Vec::new(),
            pod_annotations: BTreeMap::new(),
            termination_grace_period_seconds: default_admin_portal_termination_grace_seconds(),
        }
    }
}

impl AdminPortalPodSpec {
    pub fn validate(&self) -> Result<(), String> {
        if self.termination_grace_period_seconds < 1 {
            return Err("spec.pod.terminationGracePeriodSeconds must be >= 1".into());
        }
        Ok(())
    }
}

/// Lifecycle phase of an `AgiStackAdminPortal`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum AdminPortalPhase {
    #[default]
    Pending,
    Provisioning,
    Ready,
    Degraded,
}

/// Observed status of an `AgiStackAdminPortal`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgiStackAdminPortalStatus {
    #[serde(default)]
    pub phase: AdminPortalPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default)]
    pub ready_replicas: i32,
    #[serde(default)]
    pub desired_replicas: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
}
