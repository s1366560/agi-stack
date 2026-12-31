//! The reader only demultiplexes frames. Each SDK callback is polled inside
//! its original Host future, preserving the ExecutionBinding at every await.
use super::*;
use agistack_plugin_host_protocol::MAX_HOST_CALLS;
use agistack_runtime::journal::JournalCaller;
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::{AcquireError, SemaphorePermit, TryAcquireError};

pub(super) type Pending = Mutex<BTreeMap<u64, mpsc::Sender<WorkerFrame>>>;

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Starting,
    Ready,
    Stopping,
    Closed,
}

#[derive(Debug)]
pub(super) enum AdmitError {
    /// Worker had already reached Ready and closed before admitting this call.
    ClosedAfterReady,
    /// Queue saturated, timed out waiting for slot, or worker failed during startup.
    Unavailable,
}

pub(super) enum InvokeOutcome {
    Value {
        value: Value,
    },
    PluginError {
        error: abi::PluginError,
        calls_made: u32,
    },
    /// Pipe closed before `HostFrame::Invoke` was ever queued — guaranteed zero dispatch.
    NotDispatchedClosed,
    Unavailable,
}

pub(super) struct Client {
    pending: Pending,
    outbound: mpsc::Sender<HostFrame>,
    status: watch::Sender<Status>,
    stop: watch::Sender<bool>,
    ever_ready: AtomicBool,
    next: AtomicU64,
    invocations: Semaphore,
    session_slots: Semaphore,
    waiting: Semaphore,
    last_used: Mutex<Instant>,
}

struct Ticket<'a> {
    client: &'a Client,
    id: u64,
    cancel: Option<mpsc::Permit<'a, HostFrame>>,
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        self.client
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
        if let Some(permit) = self.cancel.take() {
            permit.send(HostFrame::Cancel { id: self.id });
        }
        *self
            .client
            .last_used
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }
}

impl Client {
    pub(super) fn launch(pool: &Arc<Pool>, tenant: String) -> Arc<Self> {
        let (outbound, rx) = mpsc::channel(agistack_plugin_host_protocol::MAX_WORKER_IN_FLIGHT * 3);
        let client = Arc::new(Self {
            pending: Mutex::default(),
            outbound,
            status: watch::channel(Status::Starting).0,
            stop: watch::channel(false).0,
            ever_ready: AtomicBool::new(false),
            next: AtomicU64::new(1),
            invocations: Semaphore::new(MAX_IN_FLIGHT),
            session_slots: Semaphore::new(agistack_plugin_host_protocol::SESSION_SLOTS),
            waiting: Semaphore::new(128),
            last_used: Mutex::new(Instant::now()),
        });
        // Activation is shared. Cancelling the first waiter must not abort it.
        tokio::spawn(client.clone().supervise(pool.clone(), tenant, rx));
        client
    }

    #[cfg(test)]
    pub(super) fn new_ready_for_test(outbound: mpsc::Sender<HostFrame>) -> Self {
        Self {
            pending: Mutex::default(),
            outbound,
            status: watch::channel(Status::Ready).0,
            stop: watch::channel(false).0,
            ever_ready: AtomicBool::new(true),
            next: AtomicU64::new(1),
            invocations: Semaphore::new(MAX_IN_FLIGHT),
            session_slots: Semaphore::new(agistack_plugin_host_protocol::SESSION_SLOTS),
            waiting: Semaphore::new(128),
            last_used: Mutex::new(Instant::now()),
        }
    }

    pub(super) fn stopping(&self) -> bool {
        matches!(*self.status.borrow(), Status::Stopping | Status::Closed)
            && self.ever_ready.load(Ordering::Acquire)
    }

    pub(super) fn stop(&self) {
        self.stop.send_replace(true);
    }

    pub(super) async fn wait_closed(&self) {
        let _ = self
            .status
            .subscribe()
            .wait_for(|s| *s == Status::Closed)
            .await;
    }

    pub(super) async fn admit(
        &self,
        allow_isolation: bool,
    ) -> Result<SemaphorePermit<'_>, AdmitError> {
        let _queue = match self.waiting.try_acquire() {
            Ok(permit) => permit,
            Err(TryAcquireError::Closed) if self.ever_ready.load(Ordering::Acquire) => {
                return Err(AdmitError::ClosedAfterReady);
            }
            Err(_) => return Err(AdmitError::Unavailable),
        };
        let mut status = self.status.subscribe();
        let state = *status
            .wait_for(|s| *s != Status::Starting)
            .await
            .map_err(|_| AdmitError::Unavailable)?;
        if state != Status::Ready {
            return Err(if self.ever_ready.load(Ordering::Acquire) {
                AdmitError::ClosedAfterReady
            } else {
                AdmitError::Unavailable
            });
        }
        if let Ok(permit) = self.invocations.try_acquire() {
            return Ok(permit);
        }
        if allow_isolation {
            if let Ok(permit) = self.session_slots.try_acquire() {
                return Ok(permit);
            }
            let acquired = timeout(Duration::from_secs(30), async {
                tokio::select! {
                    r = self.invocations.acquire() => r,
                    r = self.session_slots.acquire() => r,
                }
            })
            .await;
            return match acquired {
                Ok(Ok(permit)) => Ok(permit),
                Ok(Err(AcquireError { .. })) if self.ever_ready.load(Ordering::Acquire) => {
                    Err(AdmitError::ClosedAfterReady)
                }
                _ => Err(AdmitError::Unavailable),
            };
        }
        match timeout(Duration::from_secs(30), self.invocations.acquire()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(AcquireError { .. })) if self.ever_ready.load(Ordering::Acquire) => {
                Err(AdmitError::ClosedAfterReady)
            }
            _ => Err(AdmitError::Unavailable),
        }
    }

    async fn supervise(
        self: Arc<Self>,
        pool: Arc<Pool>,
        tenant: String,
        outbound: mpsc::Receiver<HostFrame>,
    ) {
        let mut stop = self.stop.subscribe();
        let initial_config = pool.host.settings_get();
        let mut worker = tokio::select! {
            _=stop.wait_for(|stopping|*stopping)=>None,
            started=Worker::start(&pool.module, &pool.cache, initial_config, transport::Purpose::Request)=>started.ok(),
        };
        let reason = if let Some(worker) = worker.as_mut() {
            pool.stats.running(&tenant);
            self.ever_ready.store(true, Ordering::Release);
            self.status.send_replace(Status::Ready);
            tokio::select! {
                _=stop.wait_for(|stopping|*stopping)=>"closed",
                _=self.idle(&pool)=>"idle",
                code=worker.serve(outbound,&self.pending,&pool.stats)=>code,
            }
        } else if *stop.borrow() {
            "closed"
        } else {
            "start_failed"
        };
        self.invocations.close();
        self.session_slots.close();
        self.waiting.close();
        self.status.send_replace(Status::Stopping);
        pool.stats.stopping(&tenant);
        if let Some(worker) = worker {
            worker.shutdown().await;
        }
        // Detach the dead connection before releasing callers. A *new* request
        // can start its successor. Never replay an in-flight business call.
        let mut guard = pool.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard
            .as_mut()
            .and_then(|slots| slots.get_mut(&tenant))
            .filter(|slot| {
                slot.current
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, &self))
            })
        {
            slot.current = None;
            if !matches!(reason, "closed" | "idle") {
                slot.failures.push_back(Instant::now());
                pool.stats.failed(&tenant, reason);
            } else {
                pool.stats.dormant(&tenant);
            }
        }
        self.status.send_replace(Status::Closed);
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    async fn idle(self: &Arc<Self>, pool: &Pool) {
        loop {
            let deadline = *self.last_used.lock().unwrap_or_else(|e| e.into_inner()) + IDLE;
            tokio::time::sleep_until(deadline).await;
            let _guard = pool.slots.lock().unwrap_or_else(|e| e.into_inner());
            // Only the supervisor and the slot hold a reference when idle.
            if Arc::strong_count(self) == 2
                && self
                    .last_used
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .elapsed()
                    >= IDLE
            {
                // Keep the slot visible until the OS process has been reaped.
                // No new caller can race us between the idle check and this transition.
                self.status.send_replace(Status::Stopping);
                return;
            }
            let mut last = self.last_used.lock().unwrap_or_else(|e| e.into_inner());
            if last.elapsed() >= IDLE {
                *last = Instant::now();
            }
        }
    }
}

pub(super) struct InvokeRequest<'a> {
    pub(super) host: &'a ScopedHostApi,
    pub(super) principal: &'a PrincipalContext,
    pub(super) journal_caller: &'a JournalCaller,
    pub(super) cap: &'a str,
    pub(super) kind: u32,
    pub(super) config: Value,
    pub(super) request: Value,
}

impl Client {
    pub(super) async fn invoke(&self, req: InvokeRequest<'_>) -> InvokeOutcome {
        let InvokeRequest {
            host,
            principal,
            journal_caller,
            cap,
            kind,
            config,
            request,
        } = req;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        // Reserve cancellation capacity before dispatch. Even a saturated queue
        // must allow Drop to stop a callback without spawning another task.
        let Ok(mut reserved) = self.outbound.reserve_many(2).await else {
            return if self.ever_ready.load(Ordering::Acquire) {
                InvokeOutcome::NotDispatchedClosed
            } else {
                InvokeOutcome::Unavailable
            };
        };
        let (Some(dispatch), Some(cancel)) = (reserved.next(), reserved.next()) else {
            return InvokeOutcome::Unavailable;
        };
        let (tx, mut incoming) = mpsc::channel(2);
        {
            let Ok(mut pending) = self.pending.lock() else {
                return InvokeOutcome::Unavailable;
            };
            pending.insert(id, tx);
        }
        let mut ticket = Ticket {
            client: self,
            id,
            cancel: Some(cancel),
        };
        let mut closed = self.status.subscribe();
        dispatch.send(HostFrame::Invoke {
            id,
            kind,
            config,
            request,
        });
        let mut expected = 1u32;
        loop {
            let Some(frame) = incoming.recv().await else {
                return InvokeOutcome::Unavailable;
            };
            match frame {
                WorkerFrame::Call { call_id, call, .. }
                    if call_id == expected && expected <= MAX_HOST_CALLS =>
                {
                    if !authorized(host, &principal.tenant_id, cap) {
                        return InvokeOutcome::Unavailable;
                    }
                    expected += 1;
                    let result = tokio::select! {
                        biased;
                        _=closed.wait_for(|s|*s!=Status::Ready)=>return InvokeOutcome::Unavailable,
                        reply=Box::pin(callback(host, principal, journal_caller, call))=>reply,
                    };
                    if self
                        .outbound
                        .send(HostFrame::Reply {
                            id,
                            call_id,
                            result,
                        })
                        .await
                        .is_err()
                    {
                        return InvokeOutcome::Unavailable;
                    }
                }
                WorkerFrame::Response { result, .. } => {
                    ticket.cancel = None;
                    let calls_made = expected.saturating_sub(1);
                    return match result {
                        Ok(value) => InvokeOutcome::Value { value },
                        Err(error) => InvokeOutcome::PluginError { error, calls_made },
                    };
                }
                _ => return InvokeOutcome::Unavailable,
            }
        }
    }
}

fn truncate_utf8(mut msg: String, limit: usize) -> String {
    if msg.len() > limit {
        let mut end = limit;
        while end > 0 && !msg.is_char_boundary(end) {
            end -= 1;
        }
        msg.truncate(end);
    }
    msg
}

fn map_host_err(code: &str, err: RuntimeError) -> abi::PluginError {
    let (err_code, msg) = match err {
        RuntimeError::PermissionDenied { .. } => ("permission_denied", err.to_string()),
        RuntimeError::Other(inner) => (code, inner),
        other => (code, other.to_string()),
    };
    abi::PluginError::new(err_code, truncate_utf8(msg, 512))
}

async fn callback(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    journal_caller: &JournalCaller,
    call: HostCall,
) -> Result<Value, abi::PluginError> {
    match call {
        call @ (HostCall::EventsRequest { .. }
        | HostCall::EventsRequestTo { .. }
        | HostCall::EventsRequestCapabilityBound { .. }
        | HostCall::EventsRequestBound { .. }
        | HostCall::EventsPublish { .. }) => {
            Box::pin(callback_events(host, journal_caller, principal, call)).await
        }
        call @ (HostCall::StorageGet { .. }
        | HostCall::StorageSet { .. }
        | HostCall::StorageDelete { .. }
        | HostCall::StorageDeleteMany { .. }
        | HostCall::StorageList { .. }
        | HostCall::StorageAppendOnce { .. }) => {
            Box::pin(callback_storage(host, principal, call)).await
        }
        call @ (HostCall::JournalLoad { .. }
        | HostCall::JournalPage { .. }
        | HostCall::JournalCompareAndAppend { .. }
        | HostCall::TimerArm { .. }
        | HostCall::TimerCancel { .. }
        | HostCall::TimerCancelBySession { .. }
        | HostCall::TimerList
        | HostCall::TimerMintId) => {
            Box::pin(callback_journal_timer(
                host,
                principal,
                journal_caller,
                call,
            ))
            .await
        }
        call @ (HostCall::SharedCatalogGet { .. }
        | HostCall::SharedCatalogList { .. }
        | HostCall::SharedCatalogCreateIfAbsent { .. }
        | HostCall::SharedCatalogPut { .. }
        | HostCall::SharedCatalogDelete { .. }) => {
            Box::pin(callback_catalog(host, principal, call)).await
        }
        HostCall::RuntimeProfile => Ok(Value::String(host.runtime_profile().to_owned())),
        HostCall::ClockNowMs => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            Ok(json!(now))
        }
        HostCall::CheckPrincipalPermission { permission } => {
            let allowed = host
                .check_principal_permission(principal, &permission)
                .is_ok();
            Ok(Value::Bool(allowed))
        }
        HostCall::HostRuntimeInfo => Ok(json!(abi::AbiHostRuntimeInfo {
            profile: host.runtime_profile().to_owned(),
            shared_scheduling: host.journal_shared_scheduling(),
            project_id: host.journal_project_id(),
            artifact: None,
            boot_id: Some(host.boot_id()),
            entropy_hex: host.mint_entropy_hex(),
        })),
        HostCall::EvalPinnedPolicy { .. } => Err(abi::PluginError::new(
            "eval_pinned_policy",
            "pinned policy evaluation requires in-process wasm_module",
        )),
        HostCall::SandboxUsesRemoteFs { session_id } => Ok(Value::Bool(
            host.sandbox_uses_remote_fs(session_id.as_deref()),
        )),
        HostCall::SandboxFsReadFile { session_id, path } => {
            host.guest_sandbox_fs_read_file(principal, session_id.as_deref(), &path)
                .await
        }
    }
}

#[inline(never)]
async fn callback_events(
    host: &ScopedHostApi,
    journal_caller: &JournalCaller,
    principal: &PrincipalContext,
    call: HostCall,
) -> Result<Value, abi::PluginError> {
    match call {
        HostCall::EventsRequest { topic, payload } => host
            .events_request_with_origin(principal, topic, payload, journal_caller.resource_origin())
            .await
            .map_err(|e| map_host_err("event_request", e)),
        HostCall::EventsRequestTo {
            target_plugin_id,
            topic,
            payload,
        } => host
            .events_request_to(principal, &target_plugin_id, topic, payload)
            .await
            .map_err(|e| map_host_err("event_request_to", e)),
        HostCall::EventsRequestCapabilityBound {
            capability,
            topic,
            payload,
        } => host
            .events_request_capability_bound(principal, &capability, &topic, payload)
            .await
            .map(|v| json!(v))
            .map_err(|e| map_host_err("event_request_capability_bound", e)),
        HostCall::EventsRequestBound {
            target_plugin_id,
            topic,
            payload,
        } => host
            .events_request_bound(principal, &target_plugin_id, &topic, payload)
            .await
            .map(|v| json!(v))
            .map_err(|e| map_host_err("event_request_bound", e)),
        HostCall::EventsPublish { topic, payload } => host
            .events_publish(principal, topic, payload)
            .await
            .map(|_| Value::Null)
            .map_err(|e| map_host_err("event_publish", e)),
        _ => unreachable!(),
    }
}

#[inline(never)]
async fn callback_storage(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    call: HostCall,
) -> Result<Value, abi::PluginError> {
    match call {
        HostCall::StorageGet { key } => host
            .storage_get(&principal.tenant_id, &key)
            .await
            .map(|opt| json!({ "found": opt.is_some(), "value": opt }))
            .map_err(|e| map_host_err("storage_get", e)),
        HostCall::StorageSet { key, value } => host
            .storage_set(&principal.tenant_id, &key, value)
            .await
            .map(|()| Value::Null)
            .map_err(|e| map_host_err("storage_set", e)),
        HostCall::StorageDelete { key } => host
            .storage_delete(&principal.tenant_id, &key)
            .await
            .map(Value::Bool)
            .map_err(|e| map_host_err("storage_delete", e)),
        HostCall::StorageDeleteMany { keys } => {
            if keys.len() > 32 {
                return Err(abi::PluginError::new(
                    "storage_delete",
                    "too many guest storage keys",
                ));
            }
            for key in keys {
                if let Err(err) = host.storage_delete(&principal.tenant_id, &key).await {
                    return Err(map_host_err("storage_delete", err));
                }
            }
            Ok(Value::Null)
        }
        HostCall::StorageList { prefix } => host
            .storage_list(&principal.tenant_id, &prefix)
            .await
            .map(|keys| json!(keys))
            .map_err(|e| map_host_err("storage_list", e)),
        HostCall::StorageAppendOnce {
            prefix,
            item,
            value,
        } => host
            .storage_append_once(&principal.tenant_id, &prefix, &item, value)
            .await
            .map_err(|e| map_host_err("storage_append_once", e)),
        _ => unreachable!(),
    }
}

#[inline(never)]
async fn callback_journal_timer(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    journal_caller: &JournalCaller,
    call: HostCall,
) -> Result<Value, abi::PluginError> {
    match call {
        HostCall::JournalLoad { permission } => {
            let (journal, tenant, user) = host
                .bind_journal_caller(&permission, journal_caller)
                .map_err(|e| map_host_err("permission_denied", e))?;
            journal
                .load_guest(&tenant, &user)
                .await
                .map(|opt| json!(opt))
                .map_err(|e| map_host_err("journal_load", e))
        }
        HostCall::JournalPage { permission, query } => {
            let (journal, tenant, user) = host
                .bind_journal_caller(&permission, journal_caller)
                .map_err(|e| map_host_err("permission_denied", e))?;
            journal
                .page_guest(&tenant, &user, query)
                .await
                .map(|rows| json!(rows))
                .map_err(|e| map_host_err("journal_page", e))
        }
        HostCall::JournalCompareAndAppend { permission, batch } => {
            let (journal, tenant, user) = host
                .bind_journal_caller(&permission, journal_caller)
                .map_err(|e| map_host_err("permission_denied", e))?;
            let policy_ctx = agistack_runtime::journal::GuestPolicyCommitContext {
                host,
                current_artifact: None,
                previous_artifact: None,
            };
            journal
                .compare_and_append_guest(&tenant, &user, batch, Some(policy_ctx))
                .await
                .map(|res| json!(res))
                .map_err(|e| map_host_err("journal_compare_and_append", e))
        }
        HostCall::TimerArm { request } => host
            .timer_arm(journal_caller, request)
            .await
            .map(|()| Value::Null)
            .map_err(|e| map_host_err("timer_arm", e)),
        HostCall::TimerCancel { timer_id } => host
            .timer_cancel(journal_caller, &timer_id)
            .await
            .map(Value::Bool)
            .map_err(|e| map_host_err("timer_cancel", e)),
        HostCall::TimerCancelBySession { session_id } => host
            .timer_cancel_by_session(journal_caller, &session_id)
            .await
            .map(|count| json!(count))
            .map_err(|e| map_host_err("timer_cancel_by_session", e)),
        HostCall::TimerList => host
            .timer_list(journal_caller)
            .await
            .map(|entries| json!(entries))
            .map_err(|e| map_host_err("timer_list", e)),
        HostCall::TimerMintId => host
            .timer_mint_id(principal)
            .await
            .map(Value::String)
            .map_err(|e| map_host_err("timer_mint_id", e)),
        _ => unreachable!(),
    }
}

#[inline(never)]
async fn callback_catalog(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    call: HostCall,
) -> Result<Value, abi::PluginError> {
    match call {
        HostCall::SharedCatalogGet { key } => host
            .shared_catalog_get(principal, &key)
            .await
            .map(|opt| json!({ "found": opt.is_some(), "value": opt }))
            .map_err(|e| map_host_err("shared_catalog_get", e)),
        HostCall::SharedCatalogList { prefix } => host
            .shared_catalog_list(principal, &prefix)
            .await
            .map(|keys| json!(keys))
            .map_err(|e| map_host_err("shared_catalog_list", e)),
        HostCall::SharedCatalogCreateIfAbsent { key, value } => match host
            .shared_catalog_create_if_absent(principal, &key, value)
            .await
        {
            Ok(true) => Ok(Value::Null),
            Ok(false) => Err(abi::PluginError::new(
                "conflict",
                "shared catalog key already exists",
            )),
            Err(e) => Err(map_host_err("shared_catalog_create_if_absent", e)),
        },
        HostCall::SharedCatalogPut { key, value } => host
            .shared_catalog_put(principal, &key, value)
            .await
            .map(|()| Value::Null)
            .map_err(|e| map_host_err("shared_catalog_put", e)),
        HostCall::SharedCatalogDelete { key } => host
            .shared_catalog_delete(principal, &key)
            .await
            .map(Value::Bool)
            .map_err(|e| map_host_err("shared_catalog_delete", e)),
        _ => unreachable!(),
    }
}
