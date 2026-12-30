//! The profile lock covers the intent, both commits and reconciliation.
//! The ordinary installation undo resolves torn local writes first. Never
//! infer the outcome from the presence of a directory or a loaded guest.
use super::{commit::RECOVERY_PENDING, patch::ProfilePatchFile, transaction::PatchTransaction};
use crate::{manager::PluginManager, market_download::sha256_hex, InstalledVersionsLedger};
use agistack_runtime::PluginManifestV2;
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Serialize, Deserialize, PartialEq)]
struct Snapshot {
    patch: Option<String>,
    ledger: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    nonce: String,
    plugin: String,
    project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retention: Option<agistack_runtime::PolicyRetentionSpec>,
    before: Snapshot,
    after: Snapshot,
}

fn pending<T>(_: T) -> String {
    RECOVERY_PENDING.to_owned()
}

impl PluginManager {
    pub(super) fn policy_marker(&self) -> std::path::PathBuf {
        self.patch_path.with_extension("policy-change")
    }

    fn policy_snapshot(&self) -> Result<Snapshot, String> {
        let hash = |path: &std::path::Path| {
            ProfilePatchFile::read_bytes(path).map(|v| v.as_deref().map(sha256_hex))
        };
        Ok(Snapshot {
            patch: hash(&self.patch_path)?,
            ledger: hash(&self.ledger_path)?,
        })
    }

    pub(crate) async fn prepare_policy_change(
        &self,
        manifest: &PluginManifestV2,
        retire: &[String],
        install: Option<&str>,
        tx: &PatchTransaction,
        next: &InstalledVersionsLedger,
    ) -> Result<bool, String> {
        let Some(journal) = self.kernel.policy_journal(manifest).map_err(pending)? else {
            return Ok(true);
        };
        let path = self.policy_marker();
        if path.try_exists().map_err(pending)? {
            return Err(RECOVERY_PENDING.into());
        }
        let intent = Intent {
            nonce: uuid::Uuid::new_v4().to_string(),
            plugin: manifest.id.clone(),
            project: journal.project().map(str::to_owned),
            retention: manifest.runtime.policy_retention.clone(),
            before: self.policy_snapshot()?,
            after: Snapshot {
                patch: Some(sha256_hex(
                    serde_yaml::to_string(&tx.next).map_err(pending)?.as_bytes(),
                )),
                ledger: Some(sha256_hex(
                    &serde_json::to_vec_pretty(next).map_err(pending)?,
                )),
            },
        };
        let body = serde_json::to_vec(&intent).map_err(pending)?;
        let ticket = sha256_hex(&body);
        let mut marker = ticket.as_bytes().to_vec();
        marker.extend(body);
        ProfilePatchFile::write_bytes(&path, &marker).map_err(pending)?;
        #[cfg(unix)]
        fs::File::open(&self.profile_dir)
            .and_then(|d| d.sync_all())
            .map_err(pending)?;
        let prepared = journal
            .prepare(retire, install, &ticket)
            .await
            .map_err(pending)?;
        #[cfg(test)]
        if prepared {
            super::transaction::parallel_crash::interrupt(&self.profile_dir, "policy_prepared");
        }
        Ok(prepared)
    }

    pub(crate) async fn recover_policy_change(&self) -> Result<(), String> {
        let path = self.policy_marker();
        let Some(marker) = ProfilePatchFile::read_bytes(&path)? else {
            return Ok(());
        };
        if marker.len() <= 64
            || self
                .patch_path
                .with_extension("rollback")
                .try_exists()
                .map_err(pending)?
        {
            return Err(RECOVERY_PENDING.into());
        }
        let (hash, body) = marker.split_at(64);
        let ticket = sha256_hex(body);
        if hash != ticket.as_bytes() {
            return Err(RECOVERY_PENDING.into());
        }
        let intent: Intent = serde_json::from_slice(body).map_err(pending)?;
        let actual = self.policy_snapshot()?;
        let committed = actual == intent.after;
        if committed == (actual == intent.before) {
            return Err(RECOVERY_PENDING.into());
        }

        // An absent installation is expected on uninstall or first-install
        // rollback. Never interpret a corrupt ledger as an empty profile.
        let mut installed_manifest: Option<PluginManifestV2> = None;
        if let Some(bytes) = ProfilePatchFile::read_bytes(&self.ledger_path)? {
            let ledger: InstalledVersionsLedger =
                serde_json::from_slice(&bytes).map_err(pending)?;
            if let Some(current) = ledger.packages.get(&intent.plugin) {
                if let Some(pair) = ledger.parallel.get(&intent.plugin) {
                    for record in std::iter::once(current).chain(pair.previous.as_ref()) {
                        let state = self
                            .open_artifact(&intent.plugin, record)
                            .map_err(pending)?;
                        if installed_manifest.is_none() {
                            installed_manifest = Some(state.manifest);
                        }
                    }
                } else if let Ok(state) = self.open_artifact(&intent.plugin, current) {
                    installed_manifest = Some(state.manifest);
                }
            }
        }
        let journal = if let Some(spec) = &intent.retention {
            self.kernel
                .policy_journal_for(&intent.plugin, spec)
                .map_err(pending)?
                .ok_or(RECOVERY_PENDING)?
        } else if let Some(manifest) = installed_manifest
            .filter(|m| m.runtime.policy_retention.is_some())
            .or_else(|| {
                self.kernel
                    .guest_service_contracts()
                    .into_iter()
                    .find(|m| m.id == intent.plugin)
            })
        {
            self.kernel
                .policy_journal(&manifest)
                .map_err(pending)?
                .ok_or(RECOVERY_PENDING)?
        } else {
            return Err(RECOVERY_PENDING.into());
        };
        if journal.project() != intent.project.as_deref() {
            return Err(RECOVERY_PENDING.into());
        }
        journal.settle(&ticket, committed).await.map_err(pending)?;
        #[cfg(test)]
        super::transaction::parallel_crash::interrupt(&self.profile_dir, "policy_settled");
        fs::remove_file(path).map_err(pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agistack_runtime::{
        journal::{
            DueKey, JournalBatch, JournalEntry, JournalQuery, JournalRetention, JournalScope,
        },
        HostKernel, PolicyRetentionSpec, RuntimeResult, ScopedJournalPort,
    };
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct RecordingJournal {
        prepared: Mutex<Vec<String>>,
        settled: Mutex<Vec<(String, bool)>>,
    }

    #[async_trait::async_trait]
    impl ScopedJournalPort for RecordingJournal {
        fn supports_policy_retention(&self) -> bool {
            true
        }
        async fn prepare_policies(
            &self,
            _: &str,
            _: &JournalRetention,
            _: &[String],
            _: Option<&str>,
            ticket: &str,
        ) -> RuntimeResult<bool> {
            self.prepared.lock().unwrap().push(ticket.to_owned());
            Ok(true)
        }
        async fn settle_policies(
            &self,
            _: &str,
            _: &JournalRetention,
            ticket: &str,
            committed: bool,
        ) -> RuntimeResult<()> {
            self.settled
                .lock()
                .unwrap()
                .push((ticket.to_owned(), committed));
            Ok(())
        }
        async fn load(&self, _: JournalScope) -> RuntimeResult<Option<(i64, String)>> {
            Ok(None)
        }
        async fn page(&self, _: JournalScope, _: JournalQuery) -> RuntimeResult<Vec<JournalEntry>> {
            Ok(Vec::new())
        }
        async fn due(&self, _: &str, _: i64, _: Option<DueKey>) -> RuntimeResult<Vec<DueKey>> {
            Ok(Vec::new())
        }
        async fn compare_and_append(
            &self,
            _: JournalScope,
            _: JournalBatch,
        ) -> RuntimeResult<bool> {
            Ok(true)
        }
    }

    #[tokio::test]
    async fn standalone_policy_retention_crash_recovery_settles_without_guest_service_contracts() {
        let tmp = tempfile::tempdir().unwrap();
        let kernel = HostKernel::new("desktop");
        let journal = Arc::new(RecordingJournal::default());
        kernel.attach_journal_port(journal.clone());
        let ptc = Arc::new(agistack_ptc_wasm::WasmtimePtcRuntime::new());
        let pm = PluginManager::new("desktop", tmp.path(), kernel.clone(), ptc);

        let mut manifest = PluginManifestV2::new(
            "demo.standalone.workflows",
            "Standalone Workflows",
            "0.1.0",
            agistack_runtime::PluginRuntimeKind::WasmModule,
        );
        manifest.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
        manifest.runtime.entry = Some("backend/plugin.wasm".into());
        manifest.runtime.parallel = true;
        manifest.runtime.policy_retention = Some(PolicyRetentionSpec {
            journal_category: "workflow.run.v1".into(),
            active_states: vec!["running".into()],
            terminal_states: vec!["completed".into()],
        });
        manifest.permissions.required = vec!["storage:journal:self".into()];

        let tx = PatchTransaction {
            next: Default::default(),
        };
        let next_ledger = InstalledVersionsLedger::default();
        assert!(kernel.guest_service_contracts().is_empty());

        let prepared = pm
            .prepare_policy_change(
                &manifest,
                &["a".repeat(64)],
                Some(&"b".repeat(64)),
                &tx,
                &next_ledger,
            )
            .await
            .unwrap();
        assert!(prepared);
        assert_eq!(journal.prepared.lock().unwrap().len(), 1);

        // Simulate crash before patch/ledger changed (so snapshot == before -> committed=false).
        pm.recover_policy_change().await.unwrap();
        let settled = journal.settled.lock().unwrap();
        assert_eq!(settled.len(), 1);
        assert!(!settled[0].1);
        assert!(!pm.policy_marker().exists());
    }
}
