//! Opaque Host-side journal caller binding for standalone Wasm and Process
//! guests. Prevents guest code from forging a journal principal or setting
//! privileged journal fields (`due`, `publication`, `policy_admission`,
//! `expires_at`).
use agistack_plugin_abi::{
    AbiJournalAppendBatch, AbiJournalAppendResult, AbiJournalEntry, AbiJournalLoad,
    AbiJournalPageQuery,
};

use super::{denied, JournalBatch, JournalEntry, JournalQuery, ScopedJournal, JOURNAL_CAPABILITY};
use crate::{EventEnvelope, PrincipalContext, RuntimeError, RuntimeResult, ScopedHostApi};

/// Non-serializable Host-side proof of the authenticated caller eligible for
/// journal and timer binding inside a guest invocation.
#[derive(Clone, Default)]
pub struct JournalCaller {
    principal: Option<PrincipalContext>,
    session_deleted_origin: Option<(String, String)>,
}

impl JournalCaller {
    pub fn none() -> Self {
        Self::default()
    }

    pub(crate) fn principal(&self) -> Option<&PrincipalContext> {
        self.principal.as_ref()
    }

    pub(crate) fn session_deleted_origin(&self) -> Option<(&str, &str)> {
        self.session_deleted_origin
            .as_ref()
            .map(|(tenant, sid)| (tenant.as_str(), sid.as_str()))
    }
}

impl ScopedHostApi {
    /// Extract a fail-closed journal/timer caller from a Host-stamped event envelope.
    /// Plain `session_tool` callers without a lent native journal yield `None`.
    pub fn journal_caller_from_event(&self, env: &EventEnvelope) -> JournalCaller {
        let session_deleted_origin = (env.topic == "agent.session.deleted"
            && env.source_plugin == "agistack.agent-runtime"
            && !env.tenant_id.trim().is_empty()
            && env.tenant_id != "*")
            .then(|| {
                env.payload
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|sid| !sid.is_empty())
                    .map(|sid| (env.tenant_id.clone(), sid.to_owned()))
            })
            .flatten();
        JournalCaller {
            principal: env.journal_principal(),
            session_deleted_origin,
        }
    }

    /// Extract a fail-closed journal/timer caller from an authenticated HTTP route
    /// principal. `session_tool` principals are never eligible.
    pub fn journal_caller_from_route(&self, principal: &PrincipalContext) -> JournalCaller {
        if principal.auth_method == "session_tool" {
            JournalCaller::none()
        } else {
            JournalCaller {
                principal: Some(principal.clone()),
                session_deleted_origin: None,
            }
        }
    }

    /// Bind this plugin's scoped journal to `caller` for `permission`.
    /// Validates that `permission` is declared by the plugin manifest,
    /// `storage:journal:self` is granted, the caller is a live member, and
    /// RBAC permits `permission`.
    pub fn bind_journal_caller(
        &self,
        permission: &str,
        caller: &JournalCaller,
    ) -> RuntimeResult<(ScopedJournal, String, String)> {
        let principal = caller.principal().ok_or_else(denied)?;
        if principal.auth_method == "session_tool" {
            return Err(denied());
        }
        let bound = self.journal(permission)?.for_principal(principal)?;
        Ok((
            bound,
            principal.tenant_id.clone(),
            principal.user_id.clone(),
        ))
    }

    /// Mint 128 bits of fresh Host OS CSPRNG entropy encoded as 32 lowercase hex characters.
    pub fn mint_entropy_hex(&self) -> String {
        use sha2::{Digest, Sha256};
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let mut hasher = Sha256::new();
        hasher.update(SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        hasher.update(self.plugin_id().as_bytes());
        #[cfg(not(target_arch = "wasm32"))]
        {
            use std::collections::hash_map::RandomState;
            use std::hash::{BuildHasher, Hasher};
            #[cfg(unix)]
            {
                use std::io::Read;
                if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
                    let mut buf = [0u8; 32];
                    if f.read_exact(&mut buf).is_ok() {
                        hasher.update(buf);
                    }
                }
            }
            for salt in [0x517c_c1b7_2722_0a95u64, 0x9e37_79b9_7f4a_7c15u64] {
                let mut h = RandomState::new().build_hasher();
                h.write_u64(salt);
                hasher.update(h.finish().to_le_bytes());
            }
        }
        let digest = hasher.finalize();
        let mut out = String::with_capacity(32);
        for byte in &digest[..16] {
            use std::fmt::Write;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }
}

/// Host-attested policy admission context for standalone `[runtime.policy_retention]`
/// Wasm guests. Never supplied by the guest payload.
pub struct GuestPolicyCommitContext<'a> {
    pub host: &'a ScopedHostApi,
    pub current_artifact: Option<&'a str>,
    pub previous_artifact: Option<&'a str>,
}

fn verify_policy_entries(
    spec: &crate::PolicyRetentionSpec,
    entries: &[AbiJournalEntry],
    admit_policy: bool,
    project: Option<&str>,
    current: Option<&str>,
    previous: Option<&str>,
) -> RuntimeResult<Vec<String>> {
    let mut active_channels = Vec::new();
    for entry in entries {
        if entry.category != spec.journal_category {
            continue;
        }
        let body: serde_json::Value = serde_json::from_str(&entry.body)
            .map_err(|_| RuntimeError::Other("invalid policy retention journal entry".into()))?;
        let entry_proj = body.get("project").and_then(serde_json::Value::as_str);
        if let Some(expected_proj) = project {
            if entry_proj != Some(expected_proj) {
                return Err(RuntimeError::PermissionDenied {
                    plugin: "journal".into(),
                    capability: JOURNAL_CAPABILITY.into(),
                    reason: "journal checkpoint project mismatch".into(),
                });
            }
        } else if entry_proj.is_some() {
            return Err(RuntimeError::PermissionDenied {
                plugin: "journal".into(),
                capability: JOURNAL_CAPABILITY.into(),
                reason: "journal checkpoint project mismatch".into(),
            });
        }
        if let Some(cp) = body.get("checkpoint").filter(|v| !v.is_null()) {
            let digest = cp
                .get("artifact")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RuntimeError::Other("missing checkpoint artifact".into()))?;
            let allowed = if admit_policy {
                current == Some(digest)
            } else {
                current == Some(digest) || previous == Some(digest)
            };
            if !allowed {
                return Err(RuntimeError::PermissionDenied {
                    plugin: "journal".into(),
                    capability: JOURNAL_CAPABILITY.into(),
                    reason: "forged checkpoint artifact digest rejected".into(),
                });
            }
            if !admit_policy
                && body
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|st| spec.active_states.iter().any(|a| a == st))
            {
                active_channels.push(entry.channel.clone());
            }
        } else if admit_policy {
            return Err(RuntimeError::Other(
                "admit_policy requires signed checkpoint artifact".into(),
            ));
        }
    }
    Ok(active_channels)
}

impl ScopedJournal {
    pub async fn load_guest(
        &self,
        tenant: &str,
        user: &str,
    ) -> RuntimeResult<Option<AbiJournalLoad>> {
        Ok(self
            .load(tenant, user)
            .await?
            .map(|(revision, body)| AbiJournalLoad { revision, body }))
    }

    pub async fn page_guest(
        &self,
        tenant: &str,
        user: &str,
        query: AbiJournalPageQuery,
    ) -> RuntimeResult<Vec<AbiJournalEntry>> {
        let rows = self
            .page(
                tenant,
                user,
                JournalQuery {
                    category: query.category,
                    second_category: query.second_category,
                    channel: query.channel,
                    item: query.item,
                    after: query.after,
                    through: query.through,
                    reverse: query.reverse,
                    limit: query.limit,
                },
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|entry| AbiJournalEntry {
                category: entry.category,
                seq: entry.seq,
                channel: entry.channel,
                item: entry.item,
                body: entry.body,
            })
            .collect())
    }

    pub async fn compare_and_append_guest(
        &self,
        tenant: &str,
        user: &str,
        batch: AbiJournalAppendBatch,
        policy_ctx: Option<GuestPolicyCommitContext<'_>>,
    ) -> RuntimeResult<AbiJournalAppendResult> {
        let mut _admission_guard = None;
        let policy_admission = if let Some(ctx) = policy_ctx {
            if let Some(spec) = &ctx.host.manifest().runtime.policy_retention {
                let project = ctx.host.journal_project_id();
                let unverified_active_channels = verify_policy_entries(
                    spec,
                    &batch.append,
                    batch.admit_policy,
                    project.as_deref(),
                    ctx.current_artifact,
                    ctx.previous_artifact,
                )?;
                if batch.admit_policy {
                    let artifact =
                        ctx.current_artifact
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                RuntimeError::Other(
                                    "signed artifact required for policy admission".into(),
                                )
                            })?;
                    _admission_guard = Some(ctx.host.admit_policy_run()?);
                    Some((project, artifact.to_owned()))
                } else {
                    for channel in unverified_active_channels {
                        let prior = self
                            .page(
                                tenant,
                                user,
                                JournalQuery {
                                    category: spec.journal_category.clone(),
                                    second_category: None,
                                    channel,
                                    item: String::new(),
                                    after: 0,
                                    through: i64::MAX,
                                    reverse: true,
                                    limit: 1,
                                },
                            )
                            .await?;
                        if prior.is_empty() {
                            return Err(RuntimeError::PermissionDenied {
                                plugin: ctx.host.plugin_id().to_owned(),
                                capability: JOURNAL_CAPABILITY.into(),
                                reason: "new active policy retention run requires admit_policy"
                                    .into(),
                            });
                        }
                    }
                    None
                }
            } else if batch.admit_policy {
                return Err(RuntimeError::PermissionDenied {
                    plugin: ctx.host.plugin_id().to_owned(),
                    capability: JOURNAL_CAPABILITY.into(),
                    reason: "admit_policy requires [runtime.policy_retention]".into(),
                });
            } else {
                None
            }
        } else if batch.admit_policy {
            return Err(RuntimeError::Other(
                "admit_policy is unavailable in this execution context".into(),
            ));
        } else {
            None
        };
        let committed = self
            .compare_and_append(
                tenant,
                user,
                JournalBatch {
                    publication: None,
                    policy_admission,
                    expected_revision: batch.expected_revision,
                    due: None,
                    body: batch.body,
                    append: batch
                        .append
                        .into_iter()
                        .map(|entry| JournalEntry {
                            category: entry.category,
                            seq: entry.seq,
                            channel: entry.channel,
                            item: entry.item,
                            body: entry.body,
                        })
                        .collect(),
                    trim: batch.trim,
                    expires_at: batch.expires_at_ms,
                },
            )
            .await?;
        Ok(AbiJournalAppendResult { committed })
    }
}
