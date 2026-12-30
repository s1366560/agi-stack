//! Pure, deterministic stateless control-plane builders for `AgiStackCubeSandbox`.
//!
//! Enforces Decision D-1: emits ONLY stateless non-privileged `Deployment` + `ClusterIP Service`
//! resources for `api`, `master`, and `proxy` (plus optional `NetworkPolicy`) when
//! `mode == OperatorManaged && computeEnabled == false`. NEVER emits `DaemonSet`, `StatefulSet`,
//! `ConfigMap`, `PersistentVolumeClaim`, `hostPath`, `privileged`, or `SYS_ADMIN`.

use std::collections::{BTreeMap, BTreeSet};

use k8s_openapi::api::apps::v1::{
    Deployment, DeploymentSpec, DeploymentStrategy, RollingUpdateDeployment,
};
use k8s_openapi::api::core::v1::{
    Container, ContainerPort, EnvVar, LocalObjectReference, PodSpec, PodTemplateSpec, Service,
    ServicePort, ServiceSpec, Volume, VolumeMount,
};
use k8s_openapi::api::networking::v1::{
    NetworkPolicy, NetworkPolicyEgressRule, NetworkPolicyIngressRule, NetworkPolicyPeer,
    NetworkPolicySpec as K8sNetworkPolicySpec,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::ResourceExt;

use crate::crd::{AgiStackCubeSandbox, CubeSandboxCrMode, COMPUTE_NODES_UNSUPPORTED_MESSAGE};

use super::network::{default_dns_egress_rule, tcp_port};
use super::{
    controller_owner_refs, empty_dir_with_limit, env_field_ref, env_plain, env_secret,
    hardened_container_security_context, hardened_pod_security_context, http_probe,
    resource_requirements, sanitize_k8s_label_value, trimmed_opt, CUBESANDBOX_API_PORT,
    CUBESANDBOX_APP_NAME, CUBESANDBOX_MASTER_PORT, CUBESANDBOX_PROXY_PORT, HTTP_PORT_NAME,
    MANAGED_BY_VALUE, SCRATCH_TMP_PATH,
};

const VOLUME_TMP: &str = "tmp";

/// Stateless CubeSandbox control-plane component kinds managed in `OperatorManaged` mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CubeSandboxComponent {
    Api,
    Master,
    Proxy,
}

impl CubeSandboxComponent {
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Master => "master",
            Self::Proxy => "proxy",
        }
    }

    pub const fn container_name(self) -> &'static str {
        match self {
            Self::Api => "cube-api",
            Self::Master => "cube-master",
            Self::Proxy => "cube-proxy",
        }
    }

    pub const fn label_component(self) -> &'static str {
        match self {
            Self::Api => "cubesandbox-api",
            Self::Master => "cubesandbox-master",
            Self::Proxy => "cubesandbox-proxy",
        }
    }

    pub const fn port(self) -> i32 {
        match self {
            Self::Api => CUBESANDBOX_API_PORT,
            Self::Master => CUBESANDBOX_MASTER_PORT,
            Self::Proxy => CUBESANDBOX_PROXY_PORT,
        }
    }
}

/// Rendered stateless control-plane bundle (`api`, `master`, `proxy` Deployments and Services).
#[derive(Clone, Debug)]
pub struct CubeSandboxControlPlaneResources {
    pub api_deployment: Deployment,
    pub api_service: Service,
    pub master_deployment: Deployment,
    pub master_service: Service,
    pub proxy_deployment: Deployment,
    pub proxy_service: Service,
}

/// Canonical resource name for a stateless CubeSandbox control-plane component (`<name>-{api,master,proxy}`).
pub fn cubesandbox_component_name(
    cr: &AgiStackCubeSandbox,
    component: CubeSandboxComponent,
) -> String {
    let base = cr.name_any();
    let candidate = format!("{base}-{}", component.suffix());
    if candidate.len() <= 63 {
        candidate
    } else {
        sanitize_k8s_label_value(&candidate)
    }
}

/// Canonical NetworkPolicy name for an `OperatorManaged` `AgiStackCubeSandbox`.
pub fn cubesandbox_network_policy_name(cr: &AgiStackCubeSandbox) -> String {
    let base = cr.name_any();
    let candidate = format!("{base}-cubesandbox");
    if candidate.len() <= 63 {
        candidate
    } else {
        sanitize_k8s_label_value(&candidate)
    }
}

/// Selector labels matching all control-plane pods belonging to a CubeSandbox CR.
pub fn cubesandbox_instance_selector_labels(cr: &AgiStackCubeSandbox) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "app.kubernetes.io/name".to_string(),
            CUBESANDBOX_APP_NAME.to_string(),
        ),
        (
            "app.kubernetes.io/instance".to_string(),
            sanitize_k8s_label_value(&cr.name_any()),
        ),
    ])
}

/// Selector labels targeting one specific control-plane component (`api`, `master`, or `proxy`).
pub fn cubesandbox_component_selector_labels(
    cr: &AgiStackCubeSandbox,
    component: CubeSandboxComponent,
) -> BTreeMap<String, String> {
    let mut labels = cubesandbox_instance_selector_labels(cr);
    labels.insert(
        "app.kubernetes.io/component".to_string(),
        component.label_component().to_string(),
    );
    labels
}

/// Standard Kubernetes labels for resources owned by `AgiStackCubeSandbox`.
pub fn cubesandbox_common_labels(
    cr: &AgiStackCubeSandbox,
    component: CubeSandboxComponent,
) -> BTreeMap<String, String> {
    let mut labels = cubesandbox_component_selector_labels(cr, component);
    labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        MANAGED_BY_VALUE.to_string(),
    );
    labels
}

/// Build the stateless control-plane Deployments and ClusterIP Services (`api`, `master`, `proxy`).
///
/// Fails closed if `mode != OperatorManaged`, `compute_enabled == true` (Decision D-1),
/// or `control_plane_images` is missing.
pub fn build_cubesandbox_control_plane(
    cr: &AgiStackCubeSandbox,
) -> Result<CubeSandboxControlPlaneResources, String> {
    if cr.spec.is_unsupported_compute_config() {
        return Err(COMPUTE_NODES_UNSUPPORTED_MESSAGE.to_string());
    }
    if cr.spec.mode != CubeSandboxCrMode::OperatorManaged {
        return Err("build_cubesandbox_control_plane requires spec.mode == OperatorManaged".into());
    }
    let images =
        cr.spec.control_plane_images.as_ref().ok_or_else(|| {
            "spec.controlPlaneImages is required in OperatorManaged mode".to_string()
        })?;

    let pull_secrets: Option<Vec<LocalObjectReference>> = {
        let unique: BTreeSet<String> = images
            .pull_secrets
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if unique.is_empty() {
            None
        } else {
            Some(
                unique
                    .into_iter()
                    .map(|name| LocalObjectReference { name })
                    .collect(),
            )
        }
    };

    let api_deployment = build_component_deployment(
        cr,
        CubeSandboxComponent::Api,
        images.api.trim(),
        images.pull_policy.clone(),
        pull_secrets.clone(),
        cr.spec.api_replicas,
    );
    let api_service = build_component_service(cr, CubeSandboxComponent::Api);

    let master_deployment = build_component_deployment(
        cr,
        CubeSandboxComponent::Master,
        images.master.trim(),
        images.pull_policy.clone(),
        pull_secrets.clone(),
        1,
    );
    let master_service = build_component_service(cr, CubeSandboxComponent::Master);

    let proxy_deployment = build_component_deployment(
        cr,
        CubeSandboxComponent::Proxy,
        images.proxy.trim(),
        images.pull_policy.clone(),
        pull_secrets,
        1,
    );
    let proxy_service = build_component_service(cr, CubeSandboxComponent::Proxy);

    Ok(CubeSandboxControlPlaneResources {
        api_deployment,
        api_service,
        master_deployment,
        master_service,
        proxy_deployment,
        proxy_service,
    })
}

fn build_component_env(cr: &AgiStackCubeSandbox, component: CubeSandboxComponent) -> Vec<EnvVar> {
    let ns = cr.namespace().unwrap_or_else(|| "default".to_string());
    let master_svc = cubesandbox_component_name(cr, CubeSandboxComponent::Master);
    let proxy_svc = cubesandbox_component_name(cr, CubeSandboxComponent::Proxy);
    let master_url =
        format!("http://{master_svc}.{ns}.svc.cluster.local:{CUBESANDBOX_MASTER_PORT}");
    let proxy_url = format!("http://{proxy_svc}.{ns}.svc.cluster.local:{CUBESANDBOX_PROXY_PORT}");

    let mut env = vec![
        env_field_ref("POD_NAME", "metadata.name"),
        env_plain("CUBE_ROLE", component.suffix()),
        env_plain("CUBE_BIND", format!("0.0.0.0:{}", component.port())),
        env_plain("CUBE_DOMAIN", cr.spec.domain.trim()),
    ];

    match component {
        CubeSandboxComponent::Api => {
            env.push(env_plain("CUBE_MASTER_URL", master_url));
            env.push(env_plain("CUBE_PROXY_URL", proxy_url));
            if let Some(ref db_ref) = cr.spec.database_url_secret_ref {
                env.push(env_secret("DATABASE_URL", db_ref));
            }
            if let Some(webhook) = trimmed_opt(cr.spec.webhook_receiver_url.as_deref()) {
                env.push(env_plain("CUBE_WEBHOOK_URL", webhook));
            }
        }
        CubeSandboxComponent::Master => {
            if let Some(ref db_ref) = cr.spec.database_url_secret_ref {
                env.push(env_secret("DATABASE_URL", db_ref));
            }
            if let Some(webhook) = trimmed_opt(cr.spec.webhook_receiver_url.as_deref()) {
                env.push(env_plain("CUBE_WEBHOOK_URL", webhook));
            }
        }
        CubeSandboxComponent::Proxy => {
            env.push(env_plain("CUBE_MASTER_URL", master_url));
        }
    }

    if let Some(ref key_ref) = cr.spec.api_key_secret_ref {
        env.push(env_secret("CUBE_API_KEY", key_ref));
    }

    env
}

fn build_component_deployment(
    cr: &AgiStackCubeSandbox,
    component: CubeSandboxComponent,
    image: &str,
    pull_policy: Option<String>,
    pull_secrets: Option<Vec<LocalObjectReference>>,
    replicas: i32,
) -> Deployment {
    let name = cubesandbox_component_name(cr, component);
    let port = component.port();
    let resources = cr
        .spec
        .pod_resources
        .clone()
        .unwrap_or_else(|| resource_requirements("100m", "256Mi", "1", "1Gi"));

    let container = Container {
        name: component.container_name().to_string(),
        image: Some(image.to_string()),
        image_pull_policy: pull_policy,
        ports: Some(vec![ContainerPort {
            name: Some(HTTP_PORT_NAME.to_string()),
            container_port: port,
            protocol: Some("TCP".to_string()),
            ..Default::default()
        }]),
        env: Some(build_component_env(cr, component)),
        resources: Some(resources),
        security_context: Some(hardened_container_security_context()),
        liveness_probe: Some(http_probe("/health", port, 15, 3, 3)),
        readiness_probe: Some(http_probe("/health", port, 5, 3, 3)),
        volume_mounts: Some(vec![VolumeMount {
            name: VOLUME_TMP.to_string(),
            mount_path: SCRATCH_TMP_PATH.to_string(),
            ..Default::default()
        }]),
        ..Default::default()
    };

    Deployment {
        metadata: ObjectMeta {
            name: Some(name),
            namespace: cr.namespace(),
            labels: Some(cubesandbox_common_labels(cr, component)),
            owner_references: controller_owner_refs(cr),
            ..Default::default()
        },
        spec: Some(DeploymentSpec {
            replicas: Some(replicas),
            selector: LabelSelector {
                match_labels: Some(cubesandbox_component_selector_labels(cr, component)),
                ..Default::default()
            },
            strategy: Some(DeploymentStrategy {
                type_: Some("RollingUpdate".to_string()),
                rolling_update: Some(RollingUpdateDeployment {
                    max_unavailable: Some(IntOrString::Int(0)),
                    max_surge: Some(IntOrString::Int(1)),
                }),
            }),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(cubesandbox_common_labels(cr, component)),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    automount_service_account_token: Some(false),
                    image_pull_secrets: pull_secrets,
                    termination_grace_period_seconds: Some(30),
                    security_context: Some(hardened_pod_security_context()),
                    containers: vec![container],
                    volumes: Some(vec![Volume {
                        name: VOLUME_TMP.to_string(),
                        empty_dir: Some(empty_dir_with_limit("128Mi")),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        status: None,
    }
}

fn build_component_service(cr: &AgiStackCubeSandbox, component: CubeSandboxComponent) -> Service {
    let port = component.port();
    Service {
        metadata: ObjectMeta {
            name: Some(cubesandbox_component_name(cr, component)),
            namespace: cr.namespace(),
            labels: Some(cubesandbox_common_labels(cr, component)),
            owner_references: controller_owner_refs(cr),
            ..Default::default()
        },
        spec: Some(ServiceSpec {
            type_: Some("ClusterIP".to_string()),
            selector: Some(cubesandbox_component_selector_labels(cr, component)),
            ports: Some(vec![ServicePort {
                name: Some(HTTP_PORT_NAME.to_string()),
                port,
                target_port: Some(IntOrString::Int(port)),
                protocol: Some("TCP".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        status: None,
    }
}

/// Build an optional `NetworkPolicy` isolating stateless `OperatorManaged` CubeSandbox control-plane Pods.
pub fn build_cubesandbox_network_policy(cr: &AgiStackCubeSandbox) -> Option<NetworkPolicy> {
    if cr.spec.mode != CubeSandboxCrMode::OperatorManaged || cr.spec.compute_enabled {
        return None;
    }
    let np = cr.spec.network_policy.as_ref()?;
    if !np.enabled {
        return None;
    }

    let instance_selector = LabelSelector {
        match_labels: Some(cubesandbox_instance_selector_labels(cr)),
        ..Default::default()
    };

    let ingress_from =
        if np.ingress_namespace_selector.is_some() || np.ingress_pod_selector.is_some() {
            Some(vec![
                NetworkPolicyPeer {
                    namespace_selector: np.ingress_namespace_selector.clone(),
                    pod_selector: np.ingress_pod_selector.clone(),
                    ip_block: None,
                },
                NetworkPolicyPeer {
                    namespace_selector: None,
                    pod_selector: Some(instance_selector.clone()),
                    ip_block: None,
                },
            ])
        } else {
            None
        };

    let ingress_rules = vec![NetworkPolicyIngressRule {
        ports: Some(vec![
            tcp_port(CUBESANDBOX_API_PORT),
            tcp_port(CUBESANDBOX_MASTER_PORT),
            tcp_port(CUBESANDBOX_PROXY_PORT),
        ]),
        from: ingress_from,
    }];

    let mut egress_rules = vec![
        default_dns_egress_rule(
            np.dns_namespace_selector.as_ref(),
            np.dns_pod_selector.as_ref(),
        ),
        NetworkPolicyEgressRule {
            ports: Some(vec![
                tcp_port(CUBESANDBOX_API_PORT),
                tcp_port(CUBESANDBOX_MASTER_PORT),
                tcp_port(CUBESANDBOX_PROXY_PORT),
            ]),
            to: Some(vec![NetworkPolicyPeer {
                namespace_selector: None,
                pod_selector: Some(instance_selector.clone()),
                ip_block: None,
            }]),
        },
    ];
    egress_rules.extend(np.extra_egress_rules.iter().cloned());

    let mut labels = cubesandbox_instance_selector_labels(cr);
    labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        MANAGED_BY_VALUE.to_string(),
    );

    Some(NetworkPolicy {
        metadata: ObjectMeta {
            name: Some(cubesandbox_network_policy_name(cr)),
            namespace: cr.namespace(),
            labels: Some(labels),
            owner_references: controller_owner_refs(cr),
            ..Default::default()
        },
        spec: Some(K8sNetworkPolicySpec {
            pod_selector: Some(instance_selector),
            policy_types: Some(vec!["Ingress".to_string(), "Egress".to_string()]),
            ingress: Some(ingress_rules),
            egress: Some(egress_rules),
        }),
    })
}
