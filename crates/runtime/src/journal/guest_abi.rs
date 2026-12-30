//! Opaque Host-side journal caller binding for standalone Wasm and Process
//! guests. Prevents guest code from forging a journal principal or setting
//! privileged journal fields (`due`, `publication`, `policy_admission`,
//! `expires_at`).
use agistack_plugin_abi::{
    AbiJournalAppendBatch, AbiJournalAppendResult, AbiJournalEntry, AbiJournalLoad,
    AbiJournalPageQuery,
};

use super::{denied, JournalBatch, JournalEntry, JournalQuery, ScopedJournal};
use crate::{EventEnvelope, PrincipalContext, RuntimeResult, ScopedHostApi};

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
    ) -> RuntimeResult<AbiJournalAppendResult> {
        let committed = self
            .compare_and_append(
                tenant,
                user,
                JournalBatch {
                    publication: None,
                    policy_admission: None,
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
                    expires_at: None,
                },
            )
            .await?;
        Ok(AbiJournalAppendResult { committed })
    }
}
