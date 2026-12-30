//! TDD tests for PR-2C Workstream 4:
//! P1-O7 (NetworkPolicy jobs + scoped DNS + IPv6 IMDS), P1-O8 (readOnlyRootFilesystem, emptyDir sizeLimit,
//! automountServiceAccountToken=false, default resources, Job TTL), P1-O9 (Ingress 64m + ssl-redirect),
//! P2-7/P2-11 (PDB validation + OpenAPI/CEL CRD rules), P2-8 (DinD Unix socket), P3-3 (S3 CA bundle).

use std::collections::BTreeMap;

use k8s_openapi::api::networking::v1::IngressTLS;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::CustomResourceExt;

use super::tests::{assert_env_value, base_cluster, sample_backup_dest};
use super::*;
use crate::crd::{
    AgiStackBackup, AgiStackBackupSpec, AgiStackCluster, AgiStackRestore, AgiStackRestoreSpec,
    ConfigMapKeyRef, IngressSpec, NetworkPolicyEgressMode, PdbSpec, SandboxMode,
};

#[test]
fn deployment_and_jobs_enforce_readonly_rootfs_tmp_sizelimit_no_sa_token_default_resources_and_ttl()
{
    let mut cluster = base_cluster();
    cluster.spec.pod.resources = None;
    cluster.spec.plugins.seed_image = Some("ghcr.io/s1366560/agistack-seed:v1".into());
    cluster.spec.plugins.skip_default_plugins = false;
    cluster.spec.plugins.disable_external_plugins = false;

    let dep = build_deployment(&cluster, DeploymentBuildOpts::default());
    let pod = dep.spec.unwrap().template.spec.unwrap();
    assert_eq!(
        pod.automount_service_account_token,
        Some(false),
        "Host PodSpec must disable automountServiceAccountToken"
    );

    let host = &pod.containers[0];
    assert_eq!(
        host.security_context
            .as_ref()
            .and_then(|s| s.read_only_root_filesystem),
        Some(true),
        "Host container must enforce readOnlyRootFilesystem=true"
    );
    assert!(
        host.resources
            .as_ref()
            .and_then(|r| r.requests.as_ref())
            .is_some_and(|req| req.contains_key("cpu") && req.contains_key("memory")),
        "Host container must set default CPU/memory requests when spec.pod.resources is None (HPA ScalingActive)"
    );
    assert!(
        host.volume_mounts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|m| m.mount_path == "/tmp"),
        "Host container must mount writable /tmp emptyDir"
    );

    let init = &pod.init_containers.as_deref().unwrap()[0];
    assert_eq!(
        init.security_context
            .as_ref()
            .and_then(|s| s.read_only_root_filesystem),
        Some(true),
        "seed-plugins initContainer must enforce readOnlyRootFilesystem=true"
    );
    assert!(
        init.resources
            .as_ref()
            .and_then(|r| r.requests.as_ref())
            .is_some(),
        "seed-plugins initContainer must set default resources"
    );

    for vol in pod.volumes.as_deref().unwrap_or_default() {
        if let Some(ref ed) = vol.empty_dir {
            assert!(
                ed.size_limit.is_some(),
                "Host emptyDir volume '{}' must declare explicit sizeLimit",
                vol.name
            );
        }
    }

    // Verify ALL Jobs (migrate, backup, restore, cleanup):
    let dest = sample_backup_dest();
    let backup = AgiStackBackup {
        metadata: ObjectMeta {
            name: Some("bk-1".into()),
            namespace: Some("agistack-prod".into()),
            uid: Some("bk-uid-1".into()),
            ..Default::default()
        },
        spec: AgiStackBackupSpec {
            cluster_ref: "prod-agi".into(),
            destination: Some(dest.clone()),
            tools_image: None,
            include_s3_artifacts: true,
            delete_remote_on_delete: true,
            active_deadline_seconds: 1800,
        },
        status: None,
    };
    let restore = AgiStackRestore {
        metadata: ObjectMeta {
            name: Some("rs-1".into()),
            namespace: Some("agistack-prod".into()),
            uid: Some("rs-uid-1".into()),
            ..Default::default()
        },
        spec: AgiStackRestoreSpec {
            cluster_ref: "prod-agi".into(),
            backup_ref: Some("bk-1".into()),
            external_source: None,
            restore_s3_artifacts: true,
            purge_s3_prefix_before_restore: false,
            ignore_vault_key_mismatch: false,
            ignore_s3_prefix_mismatch: false,
            suspend_cluster_during_restore: true,
            run_post_restore_migration: true,
            tools_image: None,
            active_deadline_seconds: 1800,
        },
        status: None,
    };

    let jobs = vec![
        (
            "migrate",
            build_migration_job(&cluster, "ghcr.io/s1366560/agistack-host:v1", "j-mig"),
        ),
        (
            "backup",
            build_backup_job(
                &cluster,
                &backup,
                &dest,
                "ghcr.io/s1366560/agistack-backup:v1",
                "j-bk",
            ),
        ),
        (
            "restore",
            build_restore_job(
                &cluster,
                &restore,
                &dest,
                "nightly/bk-1/manifest.json",
                "ghcr.io/s1366560/agistack-backup:v1",
                false,
                "j-rs",
            ),
        ),
        (
            "cleanup",
            build_cleanup_job(
                Some(&cluster),
                &backup,
                &dest,
                "nightly/bk-1",
                "ghcr.io/s1366560/agistack-backup:v1",
                "j-cln",
            ),
        ),
    ];

    for (label, job) in jobs {
        let jspec = job.spec.as_ref().expect("JobSpec");
        assert_eq!(
            jspec.ttl_seconds_after_finished,
            Some(86_400),
            "{label} Job must set ttlSecondsAfterFinished=86400"
        );
        let jpod = jspec.template.spec.as_ref().expect("Job PodSpec");
        assert_eq!(
            jpod.automount_service_account_token,
            Some(false),
            "{label} Job must disable automountServiceAccountToken"
        );
        let ctr = &jpod.containers[0];
        assert_eq!(
            ctr.security_context
                .as_ref()
                .and_then(|s| s.read_only_root_filesystem),
            Some(true),
            "{label} Job container must set readOnlyRootFilesystem=true"
        );
        assert!(
            ctr.resources
                .as_ref()
                .and_then(|r| r.limits.as_ref())
                .is_some(),
            "{label} Job container must set default resource limits"
        );
        for vol in jpod.volumes.as_deref().unwrap_or_default() {
            if let Some(ref ed) = vol.empty_dir {
                assert!(
                    ed.size_limit.is_some(),
                    "{label} Job emptyDir '{}' must set explicit sizeLimit",
                    vol.name
                );
            }
        }
    }
}

#[test]
fn dind_uses_unix_socket_volume_with_zero_tcp_2375() {
    let mut cluster = base_cluster();
    cluster.spec.sandbox.mode = SandboxMode::DinD;
    let dep = build_deployment(&cluster, DeploymentBuildOpts::default());
    let serialized = serde_json::to_string(&dep).unwrap();
    assert!(
        !serialized.contains("2375"),
        "DinD Deployment must NEVER bind or reference unauthenticated TCP port 2375"
    );

    let pod = dep.spec.unwrap().template.spec.unwrap();
    let host = &pod.containers[0];
    assert_env_value(host, "DOCKER_HOST", "unix:///var/run/docker/docker.sock");
    assert!(
        host.volume_mounts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|m| m.mount_path == "/var/run/docker"),
        "Host container must mount shared /var/run/docker socket volume"
    );

    let dind = pod
        .init_containers
        .as_deref()
        .unwrap()
        .iter()
        .find(|c| c.name == "dind")
        .expect("dind sidecar");
    let args = dind.args.as_deref().unwrap_or_default();
    assert!(args
        .iter()
        .any(|a| a == "--host=unix:///var/run/docker/docker.sock"));
    assert!(
        args.iter().any(|a| a == "--exec-root=/var/run/docker-exec"),
        "dind sidecar must isolate --exec-root outside the 16Mi shared socket volume"
    );
    assert!(args.iter().any(|a| a == "--group=10001"));
    assert!(
        dind.resources.is_some(),
        "dind sidecar must have default resources"
    );
    let probe_cmd = dind
        .startup_probe
        .as_ref()
        .and_then(|p| p.exec.as_ref())
        .and_then(|e| e.command.as_deref())
        .unwrap_or_default();
    assert!(probe_cmd
        .iter()
        .any(|a| a == "unix:///var/run/docker/docker.sock"));
    assert!(
        dind.volume_mounts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|m| m.mount_path == "/var/run/docker"),
        "dind sidecar must mount shared /var/run/docker socket volume"
    );
}

#[test]
fn network_policy_covers_job_pods_scopes_kube_dns_and_blocks_ipv6_imds() {
    let mut cluster = base_cluster();
    cluster.spec.network_policy.enabled = true;
    cluster.spec.network_policy.egress_mode = NetworkPolicyEgressMode::RestrictedPublicHttps;

    let np = build_network_policy(&cluster).expect("NetworkPolicy");
    let spec = np.spec.expect("NetworkPolicySpec");

    // Pod selector must match ALL cluster pods (Host + migrate/backup/restore/cleanup Jobs)
    // by selecting name + instance WITHOUT narrowing exclusively to component=host.
    let match_labels = spec
        .pod_selector
        .and_then(|s| s.match_labels)
        .expect("podSelector.matchLabels");
    assert_eq!(
        match_labels
            .get("app.kubernetes.io/instance")
            .map(String::as_str),
        Some("prod-agi")
    );
    assert!(
        !match_labels.contains_key("app.kubernetes.io/component"),
        "NetworkPolicy podSelector must cover both host and Job pods"
    );

    // DNS port 53 egress must be scoped to kube-system / kube-dns (not open to: None).
    let egress = spec.egress.expect("egress rules");
    let dns_rule = egress
        .iter()
        .find(|r| {
            r.ports
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|p| p.port == Some(IntOrString::Int(53)))
        })
        .expect("DNS egress rule");
    let dns_peers = dns_rule
        .to
        .as_deref()
        .expect("DNS rule must declare scoped peer selector (not open 0.0.0.0/0:53)");
    assert_eq!(dns_peers.len(), 1);
    assert_eq!(
        dns_peers[0]
            .namespace_selector
            .as_ref()
            .and_then(|s| s.match_labels.as_ref())
            .and_then(|m| m.get("kubernetes.io/metadata.name"))
            .map(String::as_str),
        Some("kube-system")
    );
    assert_eq!(
        dns_peers[0]
            .pod_selector
            .as_ref()
            .and_then(|s| s.match_labels.as_ref())
            .and_then(|m| m.get("k8s-app"))
            .map(String::as_str),
        Some("kube-dns")
    );

    // RestrictedPublicHttps must include BOTH IPv4 and IPv6 blocked CIDRs (including fd00:ec2::254/128).
    let https_rule = egress
        .iter()
        .find(|r| {
            r.ports
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|p| p.port == Some(IntOrString::Int(443)))
        })
        .expect("HTTPS 443 egress rule");
    let ipv6_block = https_rule
        .to
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter_map(|p| p.ip_block.as_ref())
        .find(|b| b.cidr == "::/0")
        .expect("RestrictedPublicHttps must include IPv6 ::/0 peer with private/IMDS exclusions");
    let v6_except = ipv6_block.except.as_deref().unwrap_or_default();
    for cidr in ["::1/128", "fc00::/7", "fe80::/10", "fd00:ec2::254/128"] {
        assert!(
            v6_except.iter().any(|c| c == cidr),
            "IPv6 HTTPS rule must exclude {cidr}, got {v6_except:?}"
        );
    }

    // Custom DNS selectors override default kube-system / kube-dns cleanly.
    cluster.spec.network_policy.dns_namespace_selector = Some(LabelSelector {
        match_labels: Some(BTreeMap::from([("name".into(), "custom-dns".into())])),
        ..Default::default()
    });
    let custom_np = build_network_policy(&cluster).unwrap();
    let custom_egress = custom_np.spec.unwrap().egress.unwrap();
    let custom_dns_peer = &custom_egress[0].to.as_deref().unwrap()[0];
    assert_eq!(
        custom_dns_peer
            .namespace_selector
            .as_ref()
            .and_then(|s| s.match_labels.as_ref())
            .and_then(|m| m.get("name"))
            .map(String::as_str),
        Some("custom-dns")
    );
}

#[test]
fn nginx_ingress_defaults_proxy_body_size_64m_and_ssl_redirect_when_tls_present() {
    let mut cluster = base_cluster();
    cluster.spec.ingress = Some(IngressSpec {
        enabled: true,
        class_name: Some("nginx".into()),
        hosts: vec!["agi.example.com".into()],
        tls: vec![IngressTLS {
            hosts: Some(vec!["agi.example.com".into()]),
            secret_name: Some("agi-tls".into()),
        }],
        annotations: BTreeMap::new(),
        max_body_size: None,
    });
    let ing = build_ingress(&cluster).expect("Ingress");
    let ann = ing.metadata.annotations.expect("annotations");
    assert_eq!(
        ann.get("nginx.ingress.kubernetes.io/proxy-body-size")
            .map(String::as_str),
        Some("64m")
    );
    assert_eq!(
        ann.get("nginx.ingress.kubernetes.io/ssl-redirect")
            .map(String::as_str),
        Some("true")
    );

    // Custom maxBodySize and explicit user ssl-redirect override are honored.
    cluster.spec.ingress.as_mut().unwrap().max_body_size = Some("128m".into());
    cluster.spec.ingress.as_mut().unwrap().annotations.insert(
        "nginx.ingress.kubernetes.io/ssl-redirect".into(),
        "false".into(),
    );
    let custom = build_ingress(&cluster).unwrap();
    let cann = custom.metadata.annotations.unwrap();
    assert_eq!(
        cann.get("nginx.ingress.kubernetes.io/proxy-body-size")
            .map(String::as_str),
        Some("128m")
    );
    assert_eq!(
        cann.get("nginx.ingress.kubernetes.io/ssl-redirect")
            .map(String::as_str),
        Some("false")
    );
}

#[test]
fn custom_s3_ca_bundle_mounts_configmap_and_sets_ssl_cert_file_on_host_and_jobs() {
    let mut cluster = base_cluster();
    cluster.spec.storage.s3.ca_bundle_config_map_ref = Some(ConfigMapKeyRef {
        name: "corp-s3-ca".into(),
        key: "root.pem".into(),
    });
    let dep = build_deployment(&cluster, DeploymentBuildOpts::default());
    let pod = dep.spec.unwrap().template.spec.unwrap();
    let host = &pod.containers[0];
    assert_env_value(host, "SSL_CERT_FILE", "/etc/agistack/certs/s3-ca.crt");
    assert!(host
        .volume_mounts
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|m| m.mount_path == "/etc/agistack/certs" && m.read_only == Some(true)));
    let cm_vol = pod
        .volumes
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find_map(|v| v.config_map.as_ref())
        .expect("ConfigMap volume for S3 CA bundle");
    assert_eq!(cm_vol.name, "corp-s3-ca");
    assert_eq!(cm_vol.items.as_deref().unwrap()[0].key, "root.pem");
    assert_eq!(cm_vol.items.as_deref().unwrap()[0].path, "s3-ca.crt");

    let mut dest = sample_backup_dest();
    dest.ca_bundle_config_map_ref = Some(ConfigMapKeyRef {
        name: "backup-s3-ca".into(),
        key: "ca.crt".into(),
    });
    let backup = AgiStackBackup {
        metadata: ObjectMeta {
            name: Some("bk-ca".into()),
            namespace: Some("agistack-prod".into()),
            uid: Some("bk-ca-uid".into()),
            ..Default::default()
        },
        spec: AgiStackBackupSpec {
            cluster_ref: "prod-agi".into(),
            destination: Some(dest.clone()),
            tools_image: None,
            include_s3_artifacts: true,
            delete_remote_on_delete: true,
            active_deadline_seconds: 1800,
        },
        status: None,
    };
    let bk_job = build_backup_job(&cluster, &backup, &dest, "agistack-backup:v1", "bk-ca-job");
    let bk_pod = bk_job.spec.unwrap().template.spec.unwrap();
    assert_env_value(
        &bk_pod.containers[0],
        "SSL_CERT_FILE",
        "/etc/agistack/certs/s3-ca.crt",
    );
    let bk_cm = bk_pod
        .volumes
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find_map(|v| v.config_map.as_ref())
        .expect("Backup Job CA bundle ConfigMap volume");
    assert_eq!(bk_cm.name, "backup-s3-ca");
}

#[test]
fn pdb_validation_and_generated_crds_include_openapi_bounds_and_cel_rules() {
    let mut cluster = base_cluster();
    // maxUnavailable: 0 must be rejected.
    cluster.spec.pdb = Some(PdbSpec {
        enabled: Some(true),
        min_available: None,
        max_unavailable: Some(IntOrString::Int(0)),
    });
    assert!(cluster.spec.validate().is_err());

    // maxUnavailable: "0%" must be rejected.
    cluster.spec.pdb = Some(PdbSpec {
        enabled: Some(true),
        min_available: None,
        max_unavailable: Some(IntOrString::String("0%".into())),
    });
    assert!(cluster.spec.validate().is_err());

    // minAvailable >= effective_replicas (2) must be rejected when active.
    cluster.spec.pdb = Some(PdbSpec {
        enabled: Some(true),
        min_available: Some(IntOrString::Int(2)),
        max_unavailable: None,
    });
    assert!(cluster.spec.validate().is_err());

    // minAvailable: 1 with 2 replicas is valid.
    cluster.spec.pdb = Some(PdbSpec {
        enabled: Some(true),
        min_available: Some(IntOrString::Int(1)),
        max_unavailable: None,
    });
    assert!(cluster.spec.validate().is_ok());

    // Generated CRDs must contain OpenAPI minimum/maximum bounds AND x-kubernetes-validations CEL rules.
    let cluster_crd = serde_json::to_string(&AgiStackCluster::crd()).unwrap();
    assert!(
        cluster_crd.contains("x-kubernetes-validations"),
        "AgiStackCluster CRD must include x-kubernetes-validations CEL rules"
    );
    assert!(
        cluster_crd.contains("\"minimum\":1"),
        "AgiStackCluster CRD must include OpenAPI numeric minimum bounds"
    );
    let restore_crd = serde_json::to_string(&AgiStackRestore::crd()).unwrap();
    assert!(
        restore_crd.contains("x-kubernetes-validations"),
        "AgiStackRestore CRD must include x-kubernetes-validations CEL rules"
    );
}
