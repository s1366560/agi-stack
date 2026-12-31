//! Workload-namespace S3 backup prefix cleanup runner (`agistack-operator cleanup-exec`).
//!
//! Runs inside a hardened Job Pod owned by the deleting `AgiStackBackup`, receiving S3
//! credentials strictly via Kubernetes `secretKeyRef` environment variables so the operator
//! control-plane pod never requires `secrets: get`.

use std::fmt;
use std::path::PathBuf;

use agistack_storage_s3::{is_no_such_bucket_message, S3Config};
use tokio_util::sync::CancellationToken;

use crate::builders::{
    ENV_BACKUP_ID, ENV_CLEANUP_PREFIX, ENV_TERMINATION_LOG_PATH, TERMINATION_LOG_PATH,
};

use super::env::{optional_non_empty, parse_s3_config, require_non_empty, BACKUP_S3_ENV_KEYS};
use super::s3_sync::{validate_cleanup_prefix_scope, ObjectTransferStore, TransferLimits};
use super::{
    read_only_s3_config, record_env_failure_from_lookup, record_failure_summary,
    record_termination_summary, redact_with_strings, ObjectStoreConnector, S3StoreConnector,
    TerminationSummary,
};

const CLEANUP_DELETE_BATCH_SIZE: usize = 1000;

/// Environment configuration consumed by `agistack-operator cleanup-exec`.
#[derive(Clone)]
pub struct CleanupExecEnv {
    pub backup_id: Option<String>,
    pub cleanup_prefix: String,
    pub backup_s3: S3Config,
    pub termination_log_path: PathBuf,
}

impl fmt::Debug for CleanupExecEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CleanupExecEnv")
            .field("backup_id", &self.backup_id)
            .field("cleanup_prefix", &self.cleanup_prefix)
            .field("backup_s3", &self.backup_s3)
            .field("termination_log_path", &self.termination_log_path)
            .finish()
    }
}

impl CleanupExecEnv {
    /// Parse configuration from the current process environment.
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Parse configuration using an injected lookup closure (used by unit tests).
    pub fn from_lookup<F>(lookup: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let backup_id = optional_non_empty(&lookup, ENV_BACKUP_ID);
        let raw_prefix = require_non_empty(&lookup, ENV_CLEANUP_PREFIX)?;
        let mut backup_s3 = parse_s3_config(&lookup, &BACKUP_S3_ENV_KEYS)?;
        // Cleanup must never attempt to create a missing bucket.
        backup_s3.ensure_bucket = false;
        let cleanup_prefix =
            validate_cleanup_prefix_scope(backup_s3.key_prefix.as_deref(), &raw_prefix)?;
        let termination_log_path = PathBuf::from(
            optional_non_empty(&lookup, ENV_TERMINATION_LOG_PATH)
                .unwrap_or_else(|| TERMINATION_LOG_PATH.to_string()),
        );
        let env = Self {
            backup_id,
            cleanup_prefix,
            backup_s3,
            termination_log_path,
        };
        env.validate()?;
        Ok(env)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        let _ = validate_cleanup_prefix_scope(
            self.backup_s3.key_prefix.as_deref(),
            &self.cleanup_prefix,
        )?;
        self.backup_s3
            .validate()
            .map_err(|err| format!("invalid backup S3 configuration: {err}"))?;
        Ok(())
    }

    pub(crate) fn secret_values(&self) -> Vec<String> {
        let mut secrets = vec![
            self.backup_s3.access_key.clone(),
            self.backup_s3.secret_key.clone(),
        ];
        if let Some(ref tok) = self.backup_s3.session_token {
            secrets.push(tok.clone());
        }
        secrets
    }
}

/// Load and validate [`CleanupExecEnv`], writing a redacted failure [`TerminationSummary`] on error.
pub fn load_cleanup_env_from_lookup<F>(lookup: F) -> Result<CleanupExecEnv, String>
where
    F: Fn(&str) -> Option<String>,
{
    CleanupExecEnv::from_lookup(&lookup)
        .map_err(|err| record_env_failure_from_lookup(&lookup, "cleanup", None, &err))
}

/// Execute remote S3 backup prefix cleanup using real S3 connections.
pub async fn run_cleanup_exec(env: CleanupExecEnv) -> Result<TerminationSummary, String> {
    run_cleanup_exec_with_cancel(env, CancellationToken::new()).await
}

/// Execute remote S3 backup prefix cleanup with cooperative `SIGTERM`/`SIGINT` cancellation.
pub async fn run_cleanup_exec_with_cancel(
    env: CleanupExecEnv,
    cancel: CancellationToken,
) -> Result<TerminationSummary, String> {
    run_cleanup_with_connector_cancellable(&env, &S3StoreConnector, cancel).await
}

/// Execute cleanup workflow against an injected [`ObjectStoreConnector`] and cancellation token.
pub async fn run_cleanup_with_connector_cancellable(
    env: &CleanupExecEnv,
    connector: &dyn ObjectStoreConnector,
    cancel: CancellationToken,
) -> Result<TerminationSummary, String> {
    let secrets = env.secret_values();
    match run_cleanup_inner(env, connector, &cancel).await {
        Ok(summary) => {
            record_termination_summary(&env.termination_log_path, &summary)?;
            Ok(summary)
        }
        Err(err) => {
            let redacted = redact_with_strings(&err, &secrets);
            record_failure_summary(
                &env.termination_log_path,
                "cleanup",
                env.backup_id.clone(),
                None,
                None,
                &redacted,
            );
            Err(redacted)
        }
    }
}

async fn run_cleanup_inner(
    env: &CleanupExecEnv,
    connector: &dyn ObjectStoreConnector,
    cancel: &CancellationToken,
) -> Result<TerminationSummary, String> {
    if cancel.is_cancelled() {
        return Err("cleanup cancelled by termination signal".into());
    }
    env.validate()?;
    let norm_prefix =
        validate_cleanup_prefix_scope(env.backup_s3.key_prefix.as_deref(), &env.cleanup_prefix)?;

    let ro_cfg = read_only_s3_config(&env.backup_s3);
    let store = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err("cleanup cancelled by termination signal".into());
        }
        res = connector.connect_with_limits(&ro_cfg, TransferLimits::default()) => {
            match res {
                Ok(store) => store,
                Err(err) if is_no_such_bucket_message(&err) => {
                    return Ok(cleanup_success_summary(
                        env,
                        0,
                        format!(
                            "backup bucket '{}' no longer exists; treated 0 remote object(s) under '{norm_prefix}' as deleted",
                            env.backup_s3.bucket
                        ),
                    ));
                }
                Err(err) => return Err(format!("failed to connect to backup S3 bucket: {err}")),
            }
        }
    };

    delete_validated_prefix(env, store.as_ref(), &norm_prefix, cancel).await
}

async fn delete_validated_prefix(
    env: &CleanupExecEnv,
    store: &dyn ObjectTransferStore,
    norm_prefix: &str,
    cancel: &CancellationToken,
) -> Result<TerminationSummary, String> {
    let scope = format!("{norm_prefix}/");
    let keys = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err("cleanup cancelled by termination signal".into());
        }
        res = store.list_keys(&scope) => {
            match res {
                Ok(keys) => keys,
                Err(err) if is_no_such_bucket_message(&err) => {
                    return Ok(cleanup_success_summary(
                        env,
                        0,
                        format!(
                            "backup bucket '{}' no longer exists; treated 0 remote object(s) under '{norm_prefix}' as deleted",
                            env.backup_s3.bucket
                        ),
                    ));
                }
                Err(err) => return Err(err),
            }
        }
    };

    for key in &keys {
        if !key.starts_with(&scope) {
            return Err(format!(
                "refusing to delete key '{key}' outside validated prefix '{scope}'"
            ));
        }
    }

    let mut deleted = 0u64;
    for chunk in keys.chunks(CLEANUP_DELETE_BATCH_SIZE) {
        if cancel.is_cancelled() {
            return Err("cleanup cancelled by termination signal".into());
        }
        let batch_res = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err("cleanup cancelled by termination signal".into());
            }
            res = store.delete_keys_batch(chunk) => res,
        };
        match batch_res {
            Ok(n) => deleted += n,
            Err(err) if is_no_such_bucket_message(&err) => {
                return Ok(cleanup_success_summary(
                    env,
                    deleted,
                    format!(
                        "backup bucket '{}' no longer exists; deleted {deleted} remote object(s) under '{norm_prefix}'",
                        env.backup_s3.bucket
                    ),
                ));
            }
            Err(err) => return Err(err),
        }
    }

    Ok(cleanup_success_summary(
        env,
        deleted,
        format!("deleted {deleted} remote S3 object(s) under '{norm_prefix}'"),
    ))
}

fn cleanup_success_summary(
    env: &CleanupExecEnv,
    deleted_count: u64,
    message: String,
) -> TerminationSummary {
    TerminationSummary {
        operation: "cleanup".to_string(),
        ok: true,
        backup_id: env.backup_id.clone(),
        manifest_key: None,
        postgres_dump_sha256: None,
        postgres_dump_bytes: None,
        s3_object_count: None,
        s3_purged_count: Some(deleted_count),
        vault_key_fingerprint: None,
        cluster_image: None,
        validate_only: None,
        message: Some(message),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;

    use super::*;
    use crate::backup_exec::s3_sync::test_support::MemoryObjectTransferStore;

    struct MockCleanupConnector {
        store: Arc<MemoryObjectTransferStore>,
        connect_error: Option<String>,
        observed_ensure_bucket: Mutex<Vec<bool>>,
    }

    #[async_trait]
    impl ObjectStoreConnector for MockCleanupConnector {
        async fn connect(&self, cfg: &S3Config) -> Result<Arc<dyn ObjectTransferStore>, String> {
            self.observed_ensure_bucket
                .lock()
                .unwrap()
                .push(cfg.ensure_bucket);
            if let Some(ref err) = self.connect_error {
                return Err(err.clone());
            }
            Ok(self.store.clone())
        }
    }

    fn base_env_map(term_log: &std::path::Path) -> BTreeMap<&'static str, String> {
        BTreeMap::from([
            ("AGISTACK_BACKUP_ID", "bk-001".to_string()),
            ("AGISTACK_CLEANUP_PREFIX", "nightly/bk-001".to_string()),
            ("AGISTACK_BACKUP_S3_BUCKET", "agistack-backups".to_string()),
            ("AGISTACK_BACKUP_S3_PREFIX", "nightly".to_string()),
            ("AGISTACK_BACKUP_S3_ENSURE_BUCKET", "true".to_string()),
            ("AGISTACK_BACKUP_S3_ACCESS_KEY", "ak-clean".to_string()),
            (
                "AGISTACK_BACKUP_S3_SECRET_KEY",
                "sk-super-secret".to_string(),
            ),
            (
                "AGISTACK_TERMINATION_LOG_PATH",
                term_log.to_string_lossy().to_string(),
            ),
        ])
    }

    #[test]
    fn cleanup_env_rejects_empty_root_traversal_and_sibling_prefixes() {
        let tmp = tempfile::tempdir().unwrap();
        let term = tmp.path().join("term.json");

        for bad in [
            "",
            "   ",
            "/",
            "nightly",
            "nightly/",
            "../escape",
            "other/bk-001",
        ] {
            let mut map = base_env_map(&term);
            map.insert("AGISTACK_CLEANUP_PREFIX", bad.to_string());
            let err = load_cleanup_env_from_lookup(|k| map.get(k).cloned())
                .expect_err(&format!("prefix '{bad}' must be rejected"));
            assert!(!err.contains("sk-super-secret"));
            let raw = fs::read_to_string(&term).expect("failure summary written");
            let summary: TerminationSummary = serde_json::from_str(&raw).unwrap();
            assert!(!summary.ok);
            assert_eq!(summary.operation, "cleanup");
        }

        let map = base_env_map(&term);
        let parsed = load_cleanup_env_from_lookup(|k| map.get(k).cloned()).unwrap();
        assert_eq!(parsed.cleanup_prefix, "nightly/bk-001");
        assert!(
            !parsed.backup_s3.ensure_bucket,
            "cleanup must force ensure_bucket=false even if env passes true"
        );
    }

    #[tokio::test]
    async fn cleanup_exec_deletes_only_target_prefix_handles_no_such_bucket_and_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let term = tmp.path().join("term.json");
        let map = base_env_map(&term);
        let env = load_cleanup_env_from_lookup(|k| map.get(k).cloned()).unwrap();

        // 1. Deletes target backup prefix while leaving sibling backups untouched.
        let store = Arc::new(MemoryObjectTransferStore::default());
        store.seed("nightly/bk-001/manifest.json", b"{}".to_vec());
        store.seed("nightly/bk-001/postgres.dump", b"dump".to_vec());
        store.seed("nightly/bk-001/s3/a.txt", b"a".to_vec());
        store.seed("nightly/bk-0010/manifest.json", b"sibling".to_vec());
        store.seed("nightly/bk-002/manifest.json", b"other".to_vec());

        let connector = MockCleanupConnector {
            store: store.clone(),
            connect_error: None,
            observed_ensure_bucket: Mutex::new(Vec::new()),
        };
        let summary =
            run_cleanup_with_connector_cancellable(&env, &connector, CancellationToken::new())
                .await
                .expect("cleanup succeeds");
        assert!(summary.ok);
        assert_eq!(summary.operation, "cleanup");
        assert_eq!(summary.s3_purged_count, Some(3));
        assert_eq!(
            *connector.observed_ensure_bucket.lock().unwrap(),
            vec![false]
        );
        let snap = store.snapshot();
        assert!(!snap.contains_key("nightly/bk-001/manifest.json"));
        assert!(snap.contains_key("nightly/bk-0010/manifest.json"));
        assert!(snap.contains_key("nightly/bk-002/manifest.json"));

        // 2. NoSuchBucket on connect is treated cleanly as 0 deleted objects = ok:true.
        let no_bucket_connector = MockCleanupConnector {
            store: store.clone(),
            connect_error: Some("S3 bucket 'agistack-backups' check failed: NoSuchBucket".into()),
            observed_ensure_bucket: Mutex::new(Vec::new()),
        };
        let nb_summary = run_cleanup_with_connector_cancellable(
            &env,
            &no_bucket_connector,
            CancellationToken::new(),
        )
        .await
        .expect("NoSuchBucket is treated as success");
        assert!(nb_summary.ok);
        assert_eq!(nb_summary.s3_purged_count, Some(0));

        // 3. AccessDenied fails closed and redacts secret material.
        let denied_connector = MockCleanupConnector {
            store: store.clone(),
            connect_error: Some("AccessDenied for sk-super-secret".into()),
            observed_ensure_bucket: Mutex::new(Vec::new()),
        };
        let err = run_cleanup_with_connector_cancellable(
            &env,
            &denied_connector,
            CancellationToken::new(),
        )
        .await
        .expect_err("AccessDenied must fail closed");
        assert!(err.contains("AccessDenied") && !err.contains("sk-super-secret"));

        // 4. Pre-cancelled token writes cancelled TerminationSummary and exits with Err.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let cancel_err = run_cleanup_with_connector_cancellable(&env, &connector, cancel)
            .await
            .expect_err("cancelled cleanup must return Err");
        assert!(cancel_err.contains("cancelled"));
        let raw_term = fs::read_to_string(&term).unwrap();
        let term_summary: TerminationSummary = serde_json::from_str(&raw_term).unwrap();
        assert!(!term_summary.ok);
        assert_eq!(term_summary.operation, "cleanup");
        assert!(term_summary.message.unwrap().contains("cancelled"));
    }
}
