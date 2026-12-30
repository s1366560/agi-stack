//! Host-managed durable timer service (`ScopedTimerPort`, `wasm_abi:timer:v1`).
//!
//! Backed purely by `ScopedJournalPort` under the Host-reserved namespace
//! `host.timer:{source_plugin}` (zero SQL migrations), with per-`timer_id`
//! compare-and-swap leases so independent replicas can process distinct timers
//! concurrently without double-firing.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use agistack_runtime::journal::{DueKey, JournalBatch, JournalScope, ScopedJournalPort};
use agistack_runtime::timer::{
    AbiTimerArmRequest, AbiTimerCallbackAction, AbiTimerEntry, MAX_TIMERS_PER_OWNER,
    MAX_TIMER_PAYLOAD_BYTES, TIMER_CAPABILITY,
};
use agistack_runtime::{
    EventEnvelope, HostKernel, PrincipalContext, RuntimeError, RuntimeResult, ScopedIdentityPort,
    ScopedTimerPort,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{watch, Notify, Semaphore};

const TIMER_NAMESPACE_PREFIX: &str = "host.timer:";
const SESSION_INDEX_PREFIX: &str = "__session__:";
const DEFAULT_LEASE_MS: i64 = 360_000;
const ERROR_RETRY_BACKOFF_MS: i64 = 5_000;
const POLL_INTERVAL_MS: u64 = 500;
const MAX_CAS_RETRIES: usize = 16;
const MAX_CONCURRENT_DISPATCHES: usize = 32;

#[derive(Default, Clone, Serialize, Deserialize)]
struct OwnerTimerBook {
    #[serde(default)]
    timers: BTreeMap<String, TimerRecord>,
}

#[derive(Clone, Serialize, Deserialize)]
struct TimerRecord {
    timer_id: String,
    fire_at_ms: i64,
    callback_topic: String,
    #[serde(default)]
    payload: Value,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    lease_id: Option<String>,
    #[serde(default)]
    lease_until_ms: Option<i64>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct SessionOwnerIndex {
    #[serde(default)]
    users: BTreeSet<String>,
}

pub(crate) struct HostTimerService {
    kernel: HostKernel,
    journal: Arc<dyn ScopedJournalPort>,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
    wake: Arc<Notify>,
    known_plugins: RwLock<BTreeSet<String>>,
    dispatch_permits: Arc<Semaphore>,
    lease_ms: i64,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn timer_plugin_ns(plugin: &str) -> String {
    format!("{TIMER_NAMESPACE_PREFIX}{plugin}")
}

fn session_index_user(session_id: &str) -> String {
    format!("{SESSION_INDEX_PREFIX}{session_id}")
}

fn parse_book(raw: &str) -> OwnerTimerBook {
    if raw.trim().is_empty() {
        return OwnerTimerBook::default();
    }
    serde_json::from_str(raw).unwrap_or_default()
}

fn parse_session_index(raw: &str) -> SessionOwnerIndex {
    if raw.trim().is_empty() {
        return SessionOwnerIndex::default();
    }
    serde_json::from_str(raw).unwrap_or_default()
}

fn compute_book_due(book: &OwnerTimerBook, now: i64) -> Option<i64> {
    book.timers
        .values()
        .map(|rec| match (rec.lease_id.as_ref(), rec.lease_until_ms) {
            (Some(_), Some(until)) if until > now => until.max(rec.fire_at_ms),
            _ => rec.fire_at_ms,
        })
        .min()
}

fn make_scope(plugin: &str, tenant: &str, user: &str) -> JournalScope {
    JournalScope {
        plugin: timer_plugin_ns(plugin),
        tenant: tenant.to_owned(),
        user: user.to_owned(),
        check: Arc::new(|| true),
    }
}

pub(crate) fn register(
    kernel: &HostKernel,
    journal: Arc<dyn ScopedJournalPort>,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
    start_dispatcher: bool,
) -> Arc<HostTimerService> {
    let service = Arc::new(HostTimerService {
        kernel: kernel.clone(),
        journal,
        identity,
        wake: Arc::new(Notify::new()),
        known_plugins: RwLock::new(BTreeSet::new()),
        dispatch_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_DISPATCHES)),
        lease_ms: DEFAULT_LEASE_MS,
    });
    kernel.attach_timer_port(service.clone());
    if start_dispatcher {
        service.start_dispatcher();
    }
    service
}

impl HostTimerService {
    #[cfg(test)]
    pub(crate) fn with_lease_ms(
        kernel: &HostKernel,
        journal: Arc<dyn ScopedJournalPort>,
        identity: Option<Arc<dyn ScopedIdentityPort>>,
        lease_ms: i64,
    ) -> Arc<Self> {
        let service = Arc::new(Self {
            kernel: kernel.clone(),
            journal,
            identity,
            wake: Arc::new(Notify::new()),
            known_plugins: RwLock::new(BTreeSet::new()),
            dispatch_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_DISPATCHES)),
            lease_ms,
        });
        kernel.attach_timer_port(service.clone());
        service
    }

    pub(crate) fn start_dispatcher(self: &Arc<Self>) {
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let wake_on_stop = Arc::clone(&self.wake);
        self.kernel.context().effects().push_sync(move || {
            let _ = stop_tx.send(true);
            wake_on_stop.notify_waiters();
        });
        let svc = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                let _ = svc.dispatch_due_once().await;
                tokio::select! {
                    biased;
                    changed = stop_rx.wait_for(|&stopped| stopped) => {
                        let _ = changed;
                        break;
                    }
                    _ = svc.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(POLL_INTERVAL_MS)) => {}
                }
            }
        });
    }

    fn record_known_plugin(&self, plugin: &str) {
        if let Ok(mut guard) = self.known_plugins.write() {
            guard.insert(plugin.to_owned());
        }
    }

    fn candidate_plugins(&self) -> Vec<String> {
        let mut plugins: BTreeSet<String> = self
            .known_plugins
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        for manifest in self.kernel.active_manifests() {
            if manifest
                .permissions
                .required
                .iter()
                .chain(&manifest.permissions.optional)
                .any(|cap| cap == TIMER_CAPABILITY)
            {
                plugins.insert(manifest.id);
            }
        }
        plugins.into_iter().collect()
    }

    async fn add_session_index(
        &self,
        plugin: &str,
        tenant: &str,
        session_id: &str,
        user: &str,
    ) -> RuntimeResult<()> {
        let scope = make_scope(plugin, tenant, &session_index_user(session_id));
        for _ in 0..MAX_CAS_RETRIES {
            let (rev, mut idx) = match self.journal.load(scope.clone()).await? {
                Some((r, raw)) => (r, parse_session_index(&raw)),
                None => (0, SessionOwnerIndex::default()),
            };
            if !idx.users.insert(user.to_owned()) {
                return Ok(());
            }
            let body = serde_json::to_string(&idx)
                .map_err(|e| RuntimeError::Other(format!("encode timer session index: {e}")))?;
            let committed = self
                .journal
                .compare_and_append(
                    scope.clone(),
                    JournalBatch {
                        expected_revision: rev,
                        due: None,
                        body,
                        ..Default::default()
                    },
                )
                .await?;
            if committed {
                return Ok(());
            }
        }
        Err(RuntimeError::Other("timer session index contention".into()))
    }

    async fn clear_owner_timers(
        &self,
        plugin: &str,
        tenant: &str,
        user: &str,
    ) -> RuntimeResult<()> {
        let scope = make_scope(plugin, tenant, user);
        for _ in 0..MAX_CAS_RETRIES {
            let Some((rev, raw)) = self.journal.load(scope.clone()).await? else {
                return Ok(());
            };
            let book = parse_book(&raw);
            if book.timers.is_empty() {
                return Ok(());
            }
            let body = serde_json::to_string(&OwnerTimerBook::default())
                .map_err(|e| RuntimeError::Other(e.to_string()))?;
            let committed = self
                .journal
                .compare_and_append(
                    scope.clone(),
                    JournalBatch {
                        expected_revision: rev,
                        due: None,
                        body,
                        ..Default::default()
                    },
                )
                .await?;
            if committed {
                return Ok(());
            }
        }
        Ok(())
    }

    fn resolve_live_owner(&self, tenant: &str, user: &str) -> Option<PrincipalContext> {
        let identity = self.identity.as_ref()?;
        identity
            .principal_for(tenant, user)
            .filter(|p| p.tenant_id == tenant && p.user_id == user)
    }

    fn plugin_can_handle(&self, plugin: &str, tenant: &str, callback_topic: &str) -> bool {
        self.kernel
            .permissions()
            .check_plugin_capability(plugin, tenant, TIMER_CAPABILITY)
            .is_ok()
            && self
                .kernel
                .permissions()
                .check_plugin_capability(plugin, tenant, &format!("event:handle:{callback_topic}"))
                .is_ok()
            && self.kernel.active_manifest(plugin).is_some_and(|m| {
                m.events
                    .handles
                    .iter()
                    .any(|spec| spec.topic == callback_topic)
            })
    }

    async fn try_claim_one(
        &self,
        plugin: &str,
        tenant: &str,
        user: &str,
        now: i64,
    ) -> RuntimeResult<Option<(TimerRecord, String)>> {
        let scope = make_scope(plugin, tenant, user);
        for _ in 0..MAX_CAS_RETRIES {
            let Some((rev, raw)) = self.journal.load(scope.clone()).await? else {
                return Ok(None);
            };
            let mut book = parse_book(&raw);
            let candidate_id = book
                .timers
                .values()
                .filter(|rec| {
                    rec.fire_at_ms <= now
                        && rec.lease_until_ms.is_none_or(|until| until <= now)
                        && self.plugin_can_handle(plugin, tenant, &rec.callback_topic)
                })
                .min_by_key(|rec| (rec.fire_at_ms, rec.timer_id.clone()))
                .map(|rec| rec.timer_id.clone());
            let Some(timer_id) = candidate_id else {
                return Ok(None);
            };
            let lease_id = uuid::Uuid::new_v4().to_string();
            let claimed = {
                let rec = book
                    .timers
                    .get_mut(&timer_id)
                    .expect("candidate_id came from book");
                rec.lease_id = Some(lease_id.clone());
                rec.lease_until_ms = Some(now.saturating_add(self.lease_ms));
                rec.clone()
            };
            let due = compute_book_due(&book, now);
            let body =
                serde_json::to_string(&book).map_err(|e| RuntimeError::Other(e.to_string()))?;
            let committed = self
                .journal
                .compare_and_append(
                    scope.clone(),
                    JournalBatch {
                        expected_revision: rev,
                        due,
                        body,
                        ..Default::default()
                    },
                )
                .await?;
            if committed {
                return Ok(Some((claimed, lease_id)));
            }
        }
        Ok(None)
    }

    async fn settle_claimed(
        &self,
        plugin: &str,
        tenant: &str,
        user: &str,
        timer_id: &str,
        lease_id: &str,
        outcome: Result<AbiTimerCallbackAction, ()>,
    ) -> RuntimeResult<()> {
        let scope = make_scope(plugin, tenant, user);
        let now = now_ms();
        for _ in 0..MAX_CAS_RETRIES {
            let Some((rev, raw)) = self.journal.load(scope.clone()).await? else {
                return Ok(());
            };
            let mut book = parse_book(&raw);
            let Some(existing) = book.timers.get(timer_id) else {
                return Ok(());
            };
            if existing.lease_id.as_deref() != Some(lease_id) {
                // Lease was reclaimed, overwritten by a newer arm, or cancelled.
                return Ok(());
            }
            match &outcome {
                Ok(AbiTimerCallbackAction::Disarm) => {
                    book.timers.remove(timer_id);
                }
                Ok(AbiTimerCallbackAction::Reschedule {
                    next_fire_at_ms,
                    payload,
                }) => {
                    if let Some(rec) = book.timers.get_mut(timer_id) {
                        rec.fire_at_ms = *next_fire_at_ms;
                        if let Some(next_payload) = payload {
                            let bytes = serde_json::to_vec(next_payload)
                                .map(|v| v.len())
                                .unwrap_or(usize::MAX);
                            if bytes <= MAX_TIMER_PAYLOAD_BYTES {
                                rec.payload = next_payload.clone();
                            }
                        }
                        rec.lease_id = None;
                        rec.lease_until_ms = None;
                    }
                }
                Err(()) => {
                    if let Some(rec) = book.timers.get_mut(timer_id) {
                        rec.lease_until_ms = Some(now.saturating_add(ERROR_RETRY_BACKOFF_MS));
                    }
                }
            }
            let due = compute_book_due(&book, now);
            let body =
                serde_json::to_string(&book).map_err(|e| RuntimeError::Other(e.to_string()))?;
            let committed = self
                .journal
                .compare_and_append(
                    scope.clone(),
                    JournalBatch {
                        expected_revision: rev,
                        due,
                        body,
                        ..Default::default()
                    },
                )
                .await?;
            if committed {
                self.wake.notify_one();
                return Ok(());
            }
        }
        Ok(())
    }

    async fn execute_claimed(
        self: Arc<Self>,
        plugin: String,
        owner: PrincipalContext,
        record: TimerRecord,
        lease_id: String,
        _permit: tokio::sync::OwnedSemaphorePermit,
    ) {
        let tenant = owner.tenant_id.clone();
        let user = owner.user_id.clone();
        let payload = json!({
            "timer_id": record.timer_id,
            "fire_at_ms": record.fire_at_ms,
            "session_id": record.session_id,
            "payload": record.payload,
        });
        let env = EventEnvelope::new(&record.callback_topic, "host", &owner, payload);
        let dispatch_result = match self
            .kernel
            .events()
            .bind_execution(self.kernel.scope(), &owner)
        {
            Ok(binding) => {
                binding
                    .run(
                        self.kernel
                            .events()
                            .request_to_in(self.kernel.scope(), &plugin, env),
                    )
                    .await
            }
            Err(err) => Err(err),
        };
        let outcome = match dispatch_result {
            Ok(reply) => serde_json::from_value::<AbiTimerCallbackAction>(reply).map_err(|_| ()),
            Err(_) => Err(()),
        };
        let _ = self
            .settle_claimed(
                &plugin,
                &tenant,
                &user,
                &record.timer_id,
                &lease_id,
                outcome,
            )
            .await;
    }

    /// Scan all candidate plugins once and spawn execution for each claimable due timer.
    /// Returns the number of claimed timers dispatched during this sweep.
    pub(crate) async fn dispatch_due_once(self: &Arc<Self>) -> RuntimeResult<usize> {
        let now = now_ms();
        let mut dispatched = 0usize;
        for plugin in self.candidate_plugins() {
            let ns = timer_plugin_ns(&plugin);
            let mut cursor: Option<DueKey> = None;
            loop {
                let due_rows = self.journal.due(&ns, now, cursor).await?;
                if due_rows.is_empty() {
                    break;
                }
                let last = due_rows.last().cloned();
                for key in due_rows {
                    if key.user.starts_with(SESSION_INDEX_PREFIX) {
                        continue;
                    }
                    if self
                        .kernel
                        .permissions()
                        .check_plugin_capability(&plugin, &key.tenant, TIMER_CAPABILITY)
                        .is_err()
                    {
                        continue;
                    }
                    let Some(owner) = self.resolve_live_owner(&key.tenant, &key.user) else {
                        // User revoked or deleted: purge all pending timers permanently.
                        if self.identity.is_some() {
                            let _ = self
                                .clear_owner_timers(&plugin, &key.tenant, &key.user)
                                .await;
                        }
                        continue;
                    };
                    loop {
                        let Ok(permit) = Arc::clone(&self.dispatch_permits).try_acquire_owned()
                        else {
                            return Ok(dispatched);
                        };
                        let Some((record, lease_id)) = self
                            .try_claim_one(&plugin, &key.tenant, &key.user, now)
                            .await?
                        else {
                            break;
                        };
                        dispatched += 1;
                        let svc = Arc::clone(self);
                        let p = plugin.clone();
                        let o = owner.clone();
                        tokio::spawn(async move {
                            svc.execute_claimed(p, o, record, lease_id, permit).await;
                        });
                    }
                }
                cursor = last;
            }
        }
        Ok(dispatched)
    }
}

#[async_trait]
impl ScopedTimerPort for HostTimerService {
    async fn arm(
        &self,
        plugin: &str,
        tenant: &str,
        user: &str,
        req: AbiTimerArmRequest,
    ) -> RuntimeResult<()> {
        self.record_known_plugin(plugin);
        if let Some(sid) = req.session_id.as_deref() {
            self.add_session_index(plugin, tenant, sid, user).await?;
        }
        let scope = make_scope(plugin, tenant, user);
        let now = now_ms();
        for _ in 0..MAX_CAS_RETRIES {
            let (rev, mut book) = match self.journal.load(scope.clone()).await? {
                Some((r, raw)) => (r, parse_book(&raw)),
                None => (0, OwnerTimerBook::default()),
            };
            if !book.timers.contains_key(&req.timer_id) && book.timers.len() >= MAX_TIMERS_PER_OWNER
            {
                return Err(RuntimeError::Other(format!(
                    "timer limit reached (max {MAX_TIMERS_PER_OWNER} per owner)"
                )));
            }
            book.timers.insert(
                req.timer_id.clone(),
                TimerRecord {
                    timer_id: req.timer_id.clone(),
                    fire_at_ms: req.fire_at_ms,
                    callback_topic: req.callback_topic.clone(),
                    payload: req.payload.clone(),
                    session_id: req.session_id.clone(),
                    lease_id: None,
                    lease_until_ms: None,
                },
            );
            let due = compute_book_due(&book, now);
            let body =
                serde_json::to_string(&book).map_err(|e| RuntimeError::Other(e.to_string()))?;
            let committed = self
                .journal
                .compare_and_append(
                    scope.clone(),
                    JournalBatch {
                        expected_revision: rev,
                        due,
                        body,
                        ..Default::default()
                    },
                )
                .await?;
            if committed {
                self.wake.notify_one();
                return Ok(());
            }
        }
        Err(RuntimeError::Other("timer arm contention".into()))
    }

    async fn cancel(
        &self,
        plugin: &str,
        tenant: &str,
        user: &str,
        timer_id: &str,
    ) -> RuntimeResult<bool> {
        let scope = make_scope(plugin, tenant, user);
        let now = now_ms();
        for _ in 0..MAX_CAS_RETRIES {
            let Some((rev, raw)) = self.journal.load(scope.clone()).await? else {
                return Ok(false);
            };
            let mut book = parse_book(&raw);
            if book.timers.remove(timer_id).is_none() {
                return Ok(false);
            }
            let due = compute_book_due(&book, now);
            let body =
                serde_json::to_string(&book).map_err(|e| RuntimeError::Other(e.to_string()))?;
            let committed = self
                .journal
                .compare_and_append(
                    scope.clone(),
                    JournalBatch {
                        expected_revision: rev,
                        due,
                        body,
                        ..Default::default()
                    },
                )
                .await?;
            if committed {
                return Ok(true);
            }
        }
        Err(RuntimeError::Other("timer cancel contention".into()))
    }

    async fn cancel_by_session(
        &self,
        plugin: &str,
        tenant: &str,
        session_id: &str,
    ) -> RuntimeResult<usize> {
        let idx_scope = make_scope(plugin, tenant, &session_index_user(session_id));
        let Some((idx_rev, idx_raw)) = self.journal.load(idx_scope.clone()).await? else {
            return Ok(0);
        };
        let index = parse_session_index(&idx_raw);
        let mut total_removed = 0usize;
        let now = now_ms();
        for user in &index.users {
            let scope = make_scope(plugin, tenant, user);
            for _ in 0..MAX_CAS_RETRIES {
                let Some((rev, raw)) = self.journal.load(scope.clone()).await? else {
                    break;
                };
                let mut book = parse_book(&raw);
                let before = book.timers.len();
                book.timers
                    .retain(|_, rec| rec.session_id.as_deref() != Some(session_id));
                let removed = before - book.timers.len();
                if removed == 0 {
                    break;
                }
                let due = compute_book_due(&book, now);
                let body =
                    serde_json::to_string(&book).map_err(|e| RuntimeError::Other(e.to_string()))?;
                let committed = self
                    .journal
                    .compare_and_append(
                        scope.clone(),
                        JournalBatch {
                            expected_revision: rev,
                            due,
                            body,
                            ..Default::default()
                        },
                    )
                    .await?;
                if committed {
                    total_removed += removed;
                    break;
                }
            }
        }
        // Best-effort clear of the index once all recorded owners were swept.
        let empty = serde_json::to_string(&SessionOwnerIndex::default()).unwrap_or_default();
        let _ = self
            .journal
            .compare_and_append(
                idx_scope,
                JournalBatch {
                    expected_revision: idx_rev,
                    due: None,
                    body: empty,
                    ..Default::default()
                },
            )
            .await;
        Ok(total_removed)
    }

    async fn list(
        &self,
        plugin: &str,
        tenant: &str,
        user: &str,
    ) -> RuntimeResult<Vec<AbiTimerEntry>> {
        let scope = make_scope(plugin, tenant, user);
        let Some((_, raw)) = self.journal.load(scope).await? else {
            return Ok(Vec::new());
        };
        let book = parse_book(&raw);
        Ok(book
            .timers
            .into_values()
            .map(|rec| AbiTimerEntry {
                timer_id: rec.timer_id,
                fire_at_ms: rec.fire_at_ms,
                callback_topic: rec.callback_topic,
                payload: rec.payload,
                session_id: rec.session_id,
            })
            .collect())
    }

    async fn mint_id(&self, _plugin: &str) -> RuntimeResult<String> {
        Ok(uuid::Uuid::new_v4().to_string())
    }
}

#[cfg(test)]
#[path = "timer_service_tests.rs"]
mod tests;
