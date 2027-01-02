//! Host-side journal attachment and storage contracts.
use super::*;

impl JournalBatch {
    /// The primary record and any accompanying receipts form one append.
    /// A channel claim never authorizes editing owner state or other channels.
    pub fn channel_anchor(&self, expected: i64) -> RuntimeResult<&JournalEntry> {
        let first = self.append.first().ok_or_else(denied)?;
        let proposed = self.expected_revision.checked_add(1).ok_or_else(denied)?;
        if expected < 0
            || expected > self.expected_revision
            || first.category.is_empty()
            || first.channel.is_empty()
            || self.due.is_some()
            || self.publication.is_some()
            || !self.trim.is_empty()
            || self
                .append
                .iter()
                .any(|row| row.channel != first.channel || row.seq != proposed)
        {
            return Err(denied());
        }
        Ok(first)
    }
}

impl HostKernel {
    pub(crate) async fn shared_policy_in_use(
        &self,
        plugin: &str,
        spec: &JournalRetention,
        artifact: &str,
    ) -> RuntimeResult<bool> {
        let port = self.journal.storage.read().map_err(|_| denied())?.clone();
        match port {
            Some(port) if port.supports_policy_retention() => {
                port.policy_in_use(plugin, spec, artifact).await
            }
            _ if spec.project.is_some() => Err(denied()),
            _ => Ok(false),
        }
    }

    pub(crate) fn shared_policy_journal(
        &self,
        plugin: &str,
        spec: JournalRetention,
    ) -> RuntimeResult<Option<PolicyJournal>> {
        let storage = self.journal.storage.read().map_err(|_| denied())?.clone();
        match storage {
            Some(port) if port.supports_policy_retention() => Ok(Some(PolicyJournal {
                port,
                plugin: plugin.to_owned(),
                spec,
            })),
            _ if spec.project.is_some() => Err(denied()),
            _ => Ok(None),
        }
    }

    pub fn policy_journal_for(
        &self,
        plugin: &str,
        spec: &crate::PolicyRetentionSpec,
    ) -> RuntimeResult<Option<PolicyJournal>> {
        self.shared_policy_journal(
            plugin,
            JournalRetention::from_manifest(spec, self.journal_project_id()),
        )
    }

    pub fn attach_journal_port(&self, port: Arc<dyn ScopedJournalPort>) {
        if let Ok(mut slot) = self.journal.storage.write() {
            *slot = Some(port);
        }
    }

    pub fn attach_identity_port(&self, identity: Arc<dyn ScopedIdentityPort>) {
        if let Ok(mut slot) = self.journal.identity.write() {
            *slot = Some(identity);
        }
    }

    pub fn set_journal_project_id(&self, project_id: impl Into<String>) {
        let id = project_id.into();
        if let Ok(mut slot) = self.journal.project_id.write() {
            *slot = (!id.trim().is_empty()).then_some(id);
        }
    }

    pub fn journal_project_id(&self) -> Option<String> {
        self.journal
            .project_id
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    pub fn journal_shared_scheduling(&self) -> bool {
        self.journal
            .storage
            .read()
            .ok()
            .and_then(|slot| slot.as_ref().map(|port| port.shared_scheduling()))
            .unwrap_or(false)
    }
}

/// Host-only retention query for versioned journal runs. The adapter returns
/// a boolean for one digest, never private records or owner identifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalRetention {
    pub category: String,
    pub project: Option<String>,
    pub active: Vec<String>,
    pub terminal: Vec<String>,
}

impl JournalRetention {
    pub fn from_manifest(spec: &crate::PolicyRetentionSpec, project: Option<String>) -> Self {
        Self {
            category: spec.journal_category.clone(),
            project,
            active: spec.active_states.clone(),
            terminal: spec.terminal_states.clone(),
        }
    }
}

#[async_trait]
pub trait ScopedJournalPort: Send + Sync {
    /// Whether independent Host processes can compete for the same due work.
    fn shared_scheduling(&self) -> bool {
        false
    }

    /// Whether this journal supports policy retention queries and 2-phase policy
    /// preparation/settlement (true for both PostgreSQL and SQLite journals).
    fn supports_policy_retention(&self) -> bool {
        self.shared_scheduling()
    }

    /// Stage admission changes under the profile's durable intent digest.
    async fn prepare_policies(
        &self,
        _plugin: &str,
        _spec: &JournalRetention,
        _retire: &[String],
        _install: Option<&str>,
        _ticket: &str,
    ) -> RuntimeResult<bool> {
        Err(denied())
    }

    async fn settle_policies(
        &self,
        _plugin: &str,
        _spec: &JournalRetention,
        _ticket: &str,
        _committed: bool,
    ) -> RuntimeResult<()> {
        Err(denied())
    }

    /// Atomically recheck all references and close admission for evicted
    /// digests. Only an explicit install can reopen an identical artifact.
    async fn transition_policies(
        &self,
        _plugin: &str,
        _spec: &JournalRetention,
        _retire: &[String],
        _install: Option<&str>,
    ) -> RuntimeResult<bool> {
        Err(denied())
    }

    async fn policy_in_use(
        &self,
        _plugin: &str,
        _spec: &JournalRetention,
        _artifact: &str,
    ) -> RuntimeResult<bool> {
        Err(denied())
    }

    async fn load(&self, scope: JournalScope) -> RuntimeResult<Option<(i64, String)>>;
    async fn page(
        &self,
        scope: JournalScope,
        filter: JournalQuery,
    ) -> RuntimeResult<Vec<JournalEntry>>;
    async fn due(
        &self,
        plugin: &str,
        now: i64,
        after: Option<DueKey>,
    ) -> RuntimeResult<Vec<DueKey>>;
    /// Commit against a channel's latest sequence and return the allocated
    /// revision. The portable fallback uses owner CAS. Shared stores can
    /// perform the check after locking the current owner instead.
    async fn compare_channel_and_append(
        &self,
        scope: JournalScope,
        mut batch: JournalBatch,
        expected: i64,
    ) -> RuntimeResult<Option<i64>> {
        let first = batch.channel_anchor(expected)?;
        let channel = first.channel.clone();
        let category = first.category.clone();
        let mut attempted = None;
        for _ in 0..16 {
            // Load before paging so the final CAS covers the observed claim.
            let Some((revision, body)) = self.load(scope.clone()).await? else {
                return Ok(None);
            };
            if revision < batch.expected_revision
                || body != batch.body
                || attempted == Some(revision)
            {
                return Ok(None);
            }
            let previous = self
                .page(
                    scope.clone(),
                    JournalQuery {
                        category: category.clone(),
                        channel: channel.clone(),
                        through: i64::MAX,
                        reverse: true,
                        limit: 1,
                        ..Default::default()
                    },
                )
                .await?;
            if previous.first().map_or(0, |row| row.seq) != expected {
                return Ok(None);
            }
            if !(scope.check)() {
                return Err(denied());
            }
            let seq = revision.checked_add(1).ok_or_else(denied)?;
            batch.expected_revision = revision;
            for entry in &mut batch.append {
                entry.seq = seq;
            }
            if self
                .compare_and_append(scope.clone(), batch.clone())
                .await?
            {
                return Ok(Some(seq));
            }
            attempted = Some(revision);
        }
        Ok(None)
    }

    async fn compare_and_append(
        &self,
        scope: JournalScope,
        batch: JournalBatch,
    ) -> RuntimeResult<bool>;
}

/// Host lifecycle only. No access to other plugins' state or raw journal keys.
pub struct PolicyJournal {
    port: Arc<dyn ScopedJournalPort>,
    plugin: String,
    spec: JournalRetention,
}

impl PolicyJournal {
    pub fn project(&self) -> Option<&str> {
        self.spec.project.as_deref()
    }

    pub async fn prepare(
        &self,
        retire: &[String],
        install: Option<&str>,
        ticket: &str,
    ) -> RuntimeResult<bool> {
        self.port
            .prepare_policies(&self.plugin, &self.spec, retire, install, ticket)
            .await
    }

    pub async fn settle(&self, ticket: &str, committed: bool) -> RuntimeResult<()> {
        self.port
            .settle_policies(&self.plugin, &self.spec, ticket, committed)
            .await
    }
}
