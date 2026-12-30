//! Pure, deterministic Kubernetes resource builders for `AgiStackAdminPortal`.

use std::collections::{BTreeMap, BTreeSet};

use k8s_openapi::api::apps::v1::{
    Deployment, DeploymentSpec, DeploymentStrategy, RollingUpdateDeployment,
};
use k8s_openapi::api::core::v1::{
    Container, ContainerPort, LocalObjectReference, PodSpec, PodTemplateSpec, Service, ServicePort,
    ServiceSpec, Volume, VolumeMount,
};
use k8s_openapi::api::networking::v1::{
    HTTPIngressPath, HTTPIngressRuleValue, IPBlock, Ingress, IngressBackend, IngressRule,
    IngressServiceBackend, IngressSpec as K8sIngressSpec, NetworkPolicy, NetworkPolicyEgressRule,
    NetworkPolicyIngressRule, NetworkPolicyPeer, NetworkPolicySpec as K8sNetworkPolicySpec,
    ServiceBackendPort,
};
use k8s_openapi::api::policy::v1::{PodDisruptionBudget, PodDisruptionBudgetSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::ResourceExt;
use serde_json::{json, Map, Value};

use crate::crd::{AgiStackAdminPortal, NetworkPolicyEgressMode};

use super::network::{
    default_dns_egress_rule, restricted_public_https_egress_rule, tcp_port,
    DEFAULT_NGINX_PROXY_BODY_SIZE, DEFAULT_SCRAPE_INTERVAL,
};
use super::{
    controller_owner_refs, empty_dir_with_limit, env_field_ref, env_plain, env_secret,
    hardened_container_security_context, hardened_pod_security_context, http_probe,
    resource_requirements, sanitize_k8s_label_value, trimmed_opt, ADMIN_PORTAL_HTTP_PORT,
    APP_NAME_VALUE, COMPONENT_ADMIN_PORTAL, COMPONENT_HOST, HTTP_PORT, HTTP_PORT_NAME,
    MANAGED_BY_VALUE, METRICS_PORT_NAME, SCRATCH_TMP_PATH,
};

const ADMIN_CONTAINER_NAME: &str = "admin-portal";
const ADMIN_WEB_INIT_CONTAINER_NAME: &str = "admin-web-assets";
const VOLUME_TMP: &str = "tmp";
const VOLUME_ADMIN_WEB_DIST: &str = "admin-web-dist";
const ADMIN_WEB_DIST_PATH: &str = "/srv/agistack/admin-web-dist";
const ADMIN_WEB_STAGING_PATH: &str = "/mnt/admin-web-dist";
const HOST_METRICS_PORT: i32 = 9090;
const OPERATOR_METRICS_PORT: i32 = 8081;

/// Canonical resource name for `AgiStackAdminPortal` child workloads (`<name>-admin-portal`).
pub fn admin_portal_resource_name(portal: &AgiStackAdminPortal) -> String {
    let base = portal.name_any();
    let candidate = format!("{base}-admin-portal");
    if candidate.len() <= 63 {
        candidate
    } else {
        sanitize_k8s_label_value(&candidate)
    }
}

/// Immutable selector labels shared across Admin Portal Deployment, Service, PDB, NetworkPolicy, and ServiceMonitor.
pub fn admin_portal_selector_labels(portal: &AgiStackAdminPortal) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "app.kubernetes.io/name".to_string(),
            APP_NAME_VALUE.to_string(),
        ),
        (
            "app.kubernetes.io/instance".to_string(),
            sanitize_k8s_label_value(&portal.name_any()),
        ),
        (
            "app.kubernetes.io/component".to_string(),
            COMPONENT_ADMIN_PORTAL.to_string(),
        ),
    ])
}

/// Standard Kubernetes labels for resources owned by `AgiStackAdminPortal`.
pub fn admin_portal_common_labels(portal: &AgiStackAdminPortal) -> BTreeMap<String, String> {
    let mut labels = admin_portal_selector_labels(portal);
    labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        MANAGED_BY_VALUE.to_string(),
    );
    labels
}

fn admin_portal_pull_secrets(portal: &AgiStackAdminPortal) -> Option<Vec<LocalObjectReference>> {
    let mut unique = BTreeSet::new();
    for s in &portal.spec.image.pull_secrets {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            unique.insert(trimmed.to_string());
        }
    }
    if let Some(ref web) = portal.spec.web_image {
        for s in &web.pull_secrets {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                unique.insert(trimmed.to_string());
            }
        }
    }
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
}

/// Build the hardened, non-privileged `apps/v1 Deployment` for `AgiStackAdminPortal`.
pub fn build_admin_portal_deployment(portal: &AgiStackAdminPortal) -> Deployment {
    let res_name = admin_portal_resource_name(portal);
    let spec = &portal.spec;
    let has_web_image = spec.web_image.is_some();

    let explicit_sa = if spec.operator_control.enabled {
        trimmed_opt(spec.operator_control.service_account_name.as_deref())
    } else {
        None
    };
    let automount_sa = explicit_sa.is_some();

    let mut env = vec![
        env_field_ref("POD_NAME", "metadata.name"),
        env_plain(
            "AGISTACK_ADMIN_BIND",
            format!("0.0.0.0:{ADMIN_PORTAL_HTTP_PORT}"),
        ),
        env_plain(
            "AGISTACK_ADMIN_METRICS_BIND",
            format!("0.0.0.0:{}", spec.monitoring.metrics_port),
        ),
        env_secret("SECRET_KEY", &spec.auth.secret_key_ref),
        env_secret("DATABASE_URL", &spec.database.url_secret_ref),
        env_plain(
            "AGISTACK_OPERATOR_CONTROL_ENABLED",
            if spec.operator_control.enabled {
                "true"
            } else {
                "false"
            },
        ),
    ];

    if let Some(ref vault_ref) = spec.auth.vault_master_key_ref {
        env.push(env_secret("AGISTACK_VAULT_MASTER_KEY", vault_ref));
    }
    if let Some(email) = trimmed_opt(spec.auth.bootstrap_admin_email.as_deref()) {
        env.push(env_plain("AGISTACK_BOOTSTRAP_ADMIN_EMAIL", email));
    }
    if let Some(ref pw_ref) = spec.auth.bootstrap_admin_password_secret_ref {
        env.push(env_secret("AGISTACK_BOOTSTRAP_ADMIN_PASSWORD", pw_ref));
    }
    if let Some(project_id) = trimmed_opt(spec.database.project_id.as_deref()) {
        env.push(env_plain("AGISTACK_PG_PROJECT_ID", project_id));
    }
    if let Some(max_conns) = spec.database.max_connections {
        env.push(env_plain(
            "AGISTACK_PG_MAX_CONNECTIONS",
            max_conns.to_string(),
        ));
    }
    if spec.operator_control.enabled {
        if let Some(watch_ns) = trimmed_opt(spec.operator_control.watch_namespace.as_deref()) {
            env.push(env_plain("AGISTACK_OPERATOR_WATCH_NAMESPACE", watch_ns));
        }
        if let Some(metrics_url) =
            trimmed_opt(spec.operator_control.operator_metrics_url.as_deref())
        {
            env.push(env_plain("AGISTACK_OPERATOR_METRICS_URL", metrics_url));
        }
    }
    if has_web_image {
        env.push(env_plain("AGISTACK_ADMIN_WEB_DIST", ADMIN_WEB_DIST_PATH));
    }

    let mut volume_mounts = vec![VolumeMount {
        name: VOLUME_TMP.to_string(),
        mount_path: SCRATCH_TMP_PATH.to_string(),
        ..Default::default()
    }];
    let mut volumes = vec![Volume {
        name: VOLUME_TMP.to_string(),
        empty_dir: Some(empty_dir_with_limit("128Mi")),
        ..Default::default()
    }];

    let init_containers = spec.web_image.as_ref().map(|web| {
        volume_mounts.push(VolumeMount {
            name: VOLUME_ADMIN_WEB_DIST.to_string(),
            mount_path: ADMIN_WEB_DIST_PATH.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
        volumes.push(Volume {
            name: VOLUME_ADMIN_WEB_DIST.to_string(),
            empty_dir: Some(empty_dir_with_limit("128Mi")),
            ..Default::default()
        });
        vec![Container {
            name: ADMIN_WEB_INIT_CONTAINER_NAME.to_string(),
            image: Some(web.resolved_image()),
            image_pull_policy: web.pull_policy.clone(),
            command: Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("cp -R {ADMIN_WEB_DIST_PATH}/. {ADMIN_WEB_STAGING_PATH}/"),
            ]),
            resources: Some(resource_requirements("50m", "64Mi", "500m", "256Mi")),
            security_context: Some(hardened_container_security_context()),
            volume_mounts: Some(vec![VolumeMount {
                name: VOLUME_ADMIN_WEB_DIST.to_string(),
                mount_path: ADMIN_WEB_STAGING_PATH.to_string(),
                read_only: Some(false),
                ..Default::default()
            }]),
            ..Default::default()
        }]
    });

    let resources = spec
        .pod
        .resources
        .clone()
        .unwrap_or_else(|| resource_requirements("100m", "256Mi", "1", "1Gi"));

    let main_container = Container {
        name: ADMIN_CONTAINER_NAME.to_string(),
        image: Some(spec.image.resolved_image()),
        image_pull_policy: spec.image.pull_policy.clone(),
        ports: Some(vec![
            ContainerPort {
                name: Some(HTTP_PORT_NAME.to_string()),
                container_port: ADMIN_PORTAL_HTTP_PORT,
                protocol: Some("TCP".to_string()),
                ..Default::default()
            },
            ContainerPort {
                name: Some(METRICS_PORT_NAME.to_string()),
                container_port: spec.monitoring.metrics_port,
                protocol: Some("TCP".to_string()),
                ..Default::default()
            },
        ]),
        env: Some(env),
        resources: Some(resources),
        security_context: Some(hardened_container_security_context()),
        liveness_probe: Some(http_probe(
            "/healthz",
            spec.monitoring.metrics_port,
            15,
            3,
            3,
        )),
        readiness_probe: Some(http_probe("/readyz", spec.monitoring.metrics_port, 5, 3, 3)),
        startup_probe: Some(http_probe(
            "/readyz",
            spec.monitoring.metrics_port,
            5,
            3,
            24,
        )),
        volume_mounts: Some(volume_mounts),
        ..Default::default()
    };

    let pod_annotations = if spec.pod.pod_annotations.is_empty() {
        None
    } else {
        Some(spec.pod.pod_annotations.clone())
    };
    let node_selector = if spec.pod.node_selector.is_empty() {
        None
    } else {
        Some(spec.pod.node_selector.clone())
    };
    let tolerations = if spec.pod.tolerations.is_empty() {
        None
    } else {
        Some(spec.pod.tolerations.clone())
    };
    let topology_spread_constraints = if spec.pod.topology_spread_constraints.is_empty() {
        None
    } else {
        Some(spec.pod.topology_spread_constraints.clone())
    };

    Deployment {
        metadata: ObjectMeta {
            name: Some(res_name),
            namespace: portal.namespace(),
            labels: Some(admin_portal_common_labels(portal)),
            owner_references: controller_owner_refs(portal),
            ..Default::default()
        },
        spec: Some(DeploymentSpec {
            replicas: Some(spec.replicas),
            selector: LabelSelector {
                match_labels: Some(admin_portal_selector_labels(portal)),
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
                    labels: Some(admin_portal_common_labels(portal)),
                    annotations: pod_annotations,
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    automount_service_account_token: Some(automount_sa),
                    service_account_name: explicit_sa,
                    image_pull_secrets: admin_portal_pull_secrets(portal),
                    termination_grace_period_seconds: Some(
                        spec.pod.termination_grace_period_seconds,
                    ),
                    security_context: Some(hardened_pod_security_context()),
                    node_selector,
                    tolerations,
                    affinity: spec.pod.affinity.clone(),
                    topology_spread_constraints,
                    init_containers,
                    containers: vec![main_container],
                    volumes: Some(volumes),
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        status: None,
    }
}

/// Build the ClusterIP Service exposing `:8080` (`http`) and `:<metrics_port>` (`metrics`).
pub fn build_admin_portal_service(portal: &AgiStackAdminPortal) -> Service {
    let metrics_port = portal.spec.monitoring.metrics_port;
    Service {
        metadata: ObjectMeta {
            name: Some(admin_portal_resource_name(portal)),
            namespace: portal.namespace(),
            labels: Some(admin_portal_common_labels(portal)),
            owner_references: controller_owner_refs(portal),
            ..Default::default()
        },
        spec: Some(ServiceSpec {
            type_: Some("ClusterIP".to_string()),
            selector: Some(admin_portal_selector_labels(portal)),
            ports: Some(vec![
                ServicePort {
                    name: Some(HTTP_PORT_NAME.to_string()),
                    port: ADMIN_PORTAL_HTTP_PORT,
                    target_port: Some(IntOrString::Int(ADMIN_PORTAL_HTTP_PORT)),
                    protocol: Some("TCP".to_string()),
                    ..Default::default()
                },
                ServicePort {
                    name: Some(METRICS_PORT_NAME.to_string()),
                    port: metrics_port,
                    target_port: Some(IntOrString::Int(metrics_port)),
                    protocol: Some("TCP".to_string()),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        }),
        status: None,
    }
}

/// Build the optional Ingress routing strictly to HTTP port `8080` (never internal metrics).
pub fn build_admin_portal_ingress(portal: &AgiStackAdminPortal) -> Option<Ingress> {
    let ingress = portal.spec.ingress.as_ref()?;
    if !ingress.enabled {
        return None;
    }

    let class_name = trimmed_opt(ingress.class_name.as_deref());
    let is_nginx = class_name
        .as_deref()
        .map(|c| c.to_ascii_lowercase().contains("nginx"))
        .unwrap_or(true);

    let mut annotations = ingress.annotations.clone();
    if is_nginx {
        annotations
            .entry("nginx.ingress.kubernetes.io/proxy-read-timeout".to_string())
            .or_insert_with(|| "120".to_string());
        annotations
            .entry("nginx.ingress.kubernetes.io/proxy-send-timeout".to_string())
            .or_insert_with(|| "120".to_string());
        let max_body = trimmed_opt(ingress.max_body_size.as_deref())
            .unwrap_or_else(|| DEFAULT_NGINX_PROXY_BODY_SIZE.to_string());
        annotations
            .entry("nginx.ingress.kubernetes.io/proxy-body-size".to_string())
            .or_insert(max_body);
        if !ingress.tls.is_empty() {
            annotations
                .entry("nginx.ingress.kubernetes.io/ssl-redirect".to_string())
                .or_insert_with(|| "true".to_string());
        }
    }

    let svc_name = admin_portal_resource_name(portal);
    let rules: Vec<IngressRule> = ingress
        .hosts
        .iter()
        .map(|h| h.trim())
        .filter(|h| !h.is_empty())
        .map(|host| IngressRule {
            host: Some(host.to_string()),
            http: Some(HTTPIngressRuleValue {
                paths: vec![HTTPIngressPath {
                    path: Some("/".to_string()),
                    path_type: "Prefix".to_string(),
                    backend: IngressBackend {
                        service: Some(IngressServiceBackend {
                            name: svc_name.clone(),
                            port: Some(ServiceBackendPort {
                                number: Some(ADMIN_PORTAL_HTTP_PORT),
                                name: None,
                            }),
                        }),
                        resource: None,
                    },
                }],
            }),
        })
        .collect();

    let tls = if ingress.tls.is_empty() {
        None
    } else {
        Some(ingress.tls.clone())
    };

    Some(Ingress {
        metadata: ObjectMeta {
            name: Some(svc_name),
            namespace: portal.namespace(),
            labels: Some(admin_portal_common_labels(portal)),
            annotations: if annotations.is_empty() {
                None
            } else {
                Some(annotations)
            },
            owner_references: controller_owner_refs(portal),
            ..Default::default()
        },
        spec: Some(K8sIngressSpec {
            ingress_class_name: class_name,
            rules: Some(rules),
            tls,
            default_backend: None,
        }),
        status: None,
    })
}

/// Build the optional `PodDisruptionBudget` (default enabled when `replicas >= 2`).
pub fn build_admin_portal_pdb(portal: &AgiStackAdminPortal) -> Option<PodDisruptionBudget> {
    let pdb = portal.spec.pdb.clone().unwrap_or_default();
    if !pdb.is_enabled_for_replicas(portal.spec.replicas) {
        return None;
    }
    let max_unavailable = pdb.effective_max_unavailable();

    Some(PodDisruptionBudget {
        metadata: ObjectMeta {
            name: Some(admin_portal_resource_name(portal)),
            namespace: portal.namespace(),
            labels: Some(admin_portal_common_labels(portal)),
            owner_references: controller_owner_refs(portal),
            ..Default::default()
        },
        spec: Some(PodDisruptionBudgetSpec {
            selector: Some(LabelSelector {
                match_labels: Some(admin_portal_selector_labels(portal)),
                ..Default::default()
            }),
            min_available: pdb.min_available,
            max_unavailable,
            unhealthy_pod_eviction_policy: None,
        }),
        status: None,
    })
}

/// Build the `NetworkPolicy` for `AgiStackAdminPortal` (enabled by default; returns `None` only when explicitly disabled).
pub fn build_admin_portal_network_policy(portal: &AgiStackAdminPortal) -> Option<NetworkPolicy> {
    let np = portal.spec.network_policy.clone().unwrap_or_default();
    if !np.enabled {
        return None;
    }

    let http_from = if np.ingress_namespace_selector.is_some() || np.ingress_pod_selector.is_some()
    {
        Some(vec![NetworkPolicyPeer {
            namespace_selector: np.ingress_namespace_selector.clone(),
            pod_selector: np.ingress_pod_selector.clone(),
            ip_block: None,
        }])
    } else {
        None
    };

    let mut ingress_rules = vec![NetworkPolicyIngressRule {
        ports: Some(vec![tcp_port(ADMIN_PORTAL_HTTP_PORT)]),
        from: http_from,
    }];

    if let Some(ref mon_ns) = np.monitoring_namespace_selector {
        ingress_rules.push(NetworkPolicyIngressRule {
            ports: Some(vec![tcp_port(portal.spec.monitoring.metrics_port)]),
            from: Some(vec![NetworkPolicyPeer {
                namespace_selector: Some(mon_ns.clone()),
                pod_selector: None,
                ip_block: None,
            }]),
        });
    } else if portal.spec.monitoring.service_monitor {
        ingress_rules.push(NetworkPolicyIngressRule {
            ports: Some(vec![tcp_port(portal.spec.monitoring.metrics_port)]),
            from: Some(vec![NetworkPolicyPeer {
                namespace_selector: None,
                pod_selector: Some(LabelSelector::default()),
                ip_block: None,
            }]),
        });
    }

    let watch_ns_selector = trimmed_opt(portal.spec.operator_control.watch_namespace.as_deref())
        .map(|ns| LabelSelector {
            match_labels: Some(BTreeMap::from([(
                "kubernetes.io/metadata.name".to_string(),
                ns,
            )])),
            ..Default::default()
        })
        .unwrap_or_default();

    let mut egress_rules = vec![
        default_dns_egress_rule(
            np.dns_namespace_selector.as_ref(),
            np.dns_pod_selector.as_ref(),
        ),
        // In-cluster Host HTTP (:8000 for D-2 Superadmin write forwarding) and metrics (:9090) egress.
        NetworkPolicyEgressRule {
            ports: Some(vec![tcp_port(HTTP_PORT), tcp_port(HOST_METRICS_PORT)]),
            to: Some(vec![NetworkPolicyPeer {
                namespace_selector: Some(watch_ns_selector),
                pod_selector: Some(LabelSelector {
                    match_labels: Some(BTreeMap::from([
                        (
                            "app.kubernetes.io/name".to_string(),
                            APP_NAME_VALUE.to_string(),
                        ),
                        (
                            "app.kubernetes.io/component".to_string(),
                            COMPONENT_HOST.to_string(),
                        ),
                    ])),
                    ..Default::default()
                }),
                ip_block: None,
            }]),
        },
    ];

    if portal.spec.operator_control.enabled {
        // In-cluster Operator metrics (:8081) egress when operator control is enabled.
        egress_rules.push(NetworkPolicyEgressRule {
            ports: Some(vec![tcp_port(OPERATOR_METRICS_PORT)]),
            to: Some(vec![NetworkPolicyPeer {
                namespace_selector: Some(LabelSelector::default()),
                pod_selector: Some(LabelSelector {
                    match_labels: Some(BTreeMap::from([(
                        "app.kubernetes.io/name".to_string(),
                        MANAGED_BY_VALUE.to_string(),
                    )])),
                    ..Default::default()
                }),
                ip_block: None,
            }]),
        });
    }

    if np.egress_mode == NetworkPolicyEgressMode::RestrictedPublicHttps {
        egress_rules.push(restricted_public_https_egress_rule());
    }

    for cidr in &np.extra_egress_cidrs {
        let trimmed = cidr.trim();
        if let Ok((addr, prefix)) =
            crate::crd::admin_portal::parse_safe_egress_cidr(trimmed, "extraEgressCidrs")
        {
            let except = crate::crd::admin_portal::imds_except_for_cidr(addr, prefix);
            egress_rules.push(NetworkPolicyEgressRule {
                ports: None,
                to: Some(vec![NetworkPolicyPeer {
                    ip_block: Some(IPBlock {
                        cidr: trimmed.to_string(),
                        except: if except.is_empty() {
                            None
                        } else {
                            Some(except)
                        },
                    }),
                    namespace_selector: None,
                    pod_selector: None,
                }]),
            });
        }
    }

    egress_rules.extend(np.extra_egress_rules.iter().cloned());

    Some(NetworkPolicy {
        metadata: ObjectMeta {
            name: Some(admin_portal_resource_name(portal)),
            namespace: portal.namespace(),
            labels: Some(admin_portal_common_labels(portal)),
            owner_references: controller_owner_refs(portal),
            ..Default::default()
        },
        spec: Some(K8sNetworkPolicySpec {
            pod_selector: Some(LabelSelector {
                match_labels: Some(admin_portal_selector_labels(portal)),
                ..Default::default()
            }),
            policy_types: Some(vec!["Ingress".to_string(), "Egress".to_string()]),
            ingress: Some(ingress_rules),
            egress: Some(egress_rules),
        }),
    })
}

/// Build an optional Prometheus Operator `ServiceMonitor` targeting the Admin Portal internal metrics port.
pub fn build_admin_portal_service_monitor(portal: &AgiStackAdminPortal) -> Option<Value> {
    if !portal.spec.monitoring.service_monitor {
        return None;
    }

    let mut labels = BTreeMap::new();
    for (k, v) in &portal.spec.monitoring.additional_labels {
        let key = k.trim();
        if !key.is_empty() {
            labels.insert(key.to_string(), v.clone());
        }
    }
    labels.extend(admin_portal_common_labels(portal));

    let mut metadata = Map::new();
    metadata.insert(
        "name".to_string(),
        json!(admin_portal_resource_name(portal)),
    );
    if let Some(ns) = portal.namespace() {
        metadata.insert("namespace".to_string(), json!(ns));
    }
    metadata.insert("labels".to_string(), json!(labels));
    if let Some(owners) = controller_owner_refs(portal) {
        metadata.insert("ownerReferences".to_string(), json!(owners));
    }

    let interval = trimmed_opt(portal.spec.monitoring.interval.as_deref())
        .unwrap_or_else(|| DEFAULT_SCRAPE_INTERVAL.to_string());

    let mut spec = Map::new();
    spec.insert(
        "selector".to_string(),
        json!({ "matchLabels": admin_portal_selector_labels(portal) }),
    );
    if let Some(ns) = portal.namespace() {
        spec.insert(
            "namespaceSelector".to_string(),
            json!({ "matchNames": [ns] }),
        );
    }
    spec.insert(
        "endpoints".to_string(),
        json!([{
            "port": METRICS_PORT_NAME,
            "path": "/metrics",
            "scheme": "http",
            "interval": interval,
        }]),
    );

    Some(json!({
        "apiVersion": "monitoring.coreos.com/v1",
        "kind": "ServiceMonitor",
        "metadata": Value::Object(metadata),
        "spec": Value::Object(spec),
    }))
}
