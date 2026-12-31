//! A long-running call may need concurrent history, approval or cancellation
//! requests. Keep the original principal, provider and event-bus snapshot in
//! the host. No credentials, callback pointers or authority come from payloads.
use super::*;
use sha2::{Digest, Sha256};

pub(super) const CAP_REQUEST: &str = "host_port:task_request:v1";
const MAX_REPLY: usize = 1024 * 1024;
const MAX_REQUEST_MS: u64 = 3_600_000;
const RETAIN: Duration = Duration::from_secs(300);

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FollowUp {
    pub(super) topic: String,
    pub(super) payload: Value,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Start {
    task_id: String,
    parent_task_id: Option<String>,
    target_plugin_id: String,
    topic: String,
    payload: Value,
    timeout_ms: u64,
    on_cancel: Option<FollowUp>,
}

#[derive(Clone)]
pub(super) struct Caller {
    pub(super) plugin: String,
    pub(super) principal: PrincipalContext,
    pub(super) scope: ScopePath,
    pub(super) activation: u64,
    pub(super) binding: ExecutionBinding,
}

type Key = (String, String, String, String);

impl Caller {
    fn key(&self, id: &str) -> Key {
        (
            self.plugin.clone(),
            self.principal.tenant_id.clone(),
            self.principal.user_id.clone(),
            id.to_owned(),
        )
    }
}

pub(super) struct Pending {
    caller: Caller,
    target: String,
    topic: String,
    provider_activation: u64,
    declared: BTreeSet<String>,
    digest: [u8; 32],
    cancel: watch::Sender<bool>,
    outcome: Mutex<Option<Value>>,
}

fn error(reason: &str) -> RuntimeError {
    RuntimeError::Other(format!("host.task: {reason}"))
}

impl Pending {
    fn authorize(&self, auth: &TaskAuthority, topic: &str) -> RuntimeResult<()> {
        self.check_call(auth, topic, false)
    }

    fn check_call(&self, auth: &TaskAuthority, topic: &str, cleanup: bool) -> RuntimeResult<()> {
        let p = &self.caller.principal;
        let source = &self.caller.plugin;
        let env = EventEnvelope::new(HOST_TASK, source, p, Value::Null);
        auth.authorize_caller(&env, p)?;
        if !valid_target_topic(topic)
            || auth.kernel.execution_activation(source) != Some(self.caller.activation)
            || auth.kernel.execution_activation(&self.target) != Some(self.provider_activation)
        {
            return Err(error("request activation unavailable"));
        }
        // The current grants and declared authority must both still cover the
        // request. A pinned execution can never acquire a newly added grant.
        let manifest = auth
            .kernel
            .active_manifest(source)
            .ok_or_else(|| error("request owner inactive"))?;
        let cap = format!("event:request:{topic}");
        if !manifest
            .dependencies
            .iter()
            .any(|d| d.target == self.target)
            || !self.declared.contains(&cap)
            || !manifest.permissions.required.contains(&cap)
            || auth
                .permissions
                .check_plugin_capability(source, &p.tenant_id, &cap)
                .is_err()
            || auth
                .permissions
                .check_plugin_capability(
                    &self.target,
                    &p.tenant_id,
                    &format!("event:handle:{topic}"),
                )
                .is_err()
        {
            return Err(error("request capability unavailable"));
        }
        if cleanup {
            // Only the immutable cancellation request checked at admission
            // may run after an unrelated request grant has been removed.
            return Ok(());
        }
        if let Some(delivery) = &manifest.delivery {
            for (handler, grant) in &delivery.delegations {
                if grant.provider != self.target {
                    continue;
                }
                if self.declared.iter().any(|required| {
                    auth.permissions
                        .check_plugin_capability(source, &p.tenant_id, required)
                        .is_err()
                }) || auth
                    .permissions
                    .check_plugin_capability(
                        &grant.source,
                        &p.tenant_id,
                        &format!("event:request:{handler}"),
                    )
                    .is_err()
                    || auth
                        .permissions
                        .check_principal_permission(p, &grant.permission)
                        .is_err()
                    || auth.kernel.execution_activation(&grant.source).is_none()
                {
                    return Err(error("delegation revoked"));
                }
            }
        }
        Ok(())
    }

    async fn call(
        &self,
        auth: &TaskAuthority,
        topic: &str,
        payload: Value,
    ) -> RuntimeResult<Value> {
        self.dispatch(auth, topic, payload, false).await
    }

    async fn dispatch(
        &self,
        auth: &TaskAuthority,
        topic: &str,
        payload: Value,
        cleanup: bool,
    ) -> RuntimeResult<Value> {
        self.caller
            .binding
            .run(async {
                self.check_call(auth, topic, cleanup)?;
                let env =
                    EventEnvelope::new(topic, &self.caller.plugin, &self.caller.principal, payload);
                let reply = auth
                    .kernel
                    .events()
                    .request_to_in(&self.caller.scope, &self.target, env)
                    .await?;
                self.check_call(auth, topic, cleanup)?;
                if serde_json::to_vec(&reply).map_or(true, |v| v.len() > MAX_REPLY) {
                    return Err(error("request reply too large"));
                }
                Ok(reply)
            })
            .await
    }

    fn status(&self) -> RuntimeResult<Value> {
        Ok(self
            .outcome
            .lock()
            .map_err(|_| error("outcome unavailable"))?
            .clone()
            .unwrap_or_else(|| json!({"status":"running"})))
    }

    async fn run(
        &self,
        auth: &TaskAuthority,
        start: Start,
        mut cancel: watch::Receiver<bool>,
    ) -> Value {
        let work = self.call(auth, &self.topic, start.payload);
        tokio::pin!(work);
        let revoked = async {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if self
                    .caller
                    .binding
                    .run(async { self.authorize(auth, &self.topic) })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        };
        let result = tokio::select! {
            result=&mut work=>Some(result),
            _=cancel.changed()=>None,
            _=revoked=>None,
            _=tokio::time::sleep(Duration::from_millis(start.timeout_ms))=>None,
        };
        let outcome = match result {
            Some(result) => result,
            None => {
                // An acknowledgement of cancellation isn't the original
                // operation's final receipt. Continue polling its own future.
                let notify = async {
                    if let Some(request) = start.on_cancel {
                        let _ = self
                            .dispatch(auth, &request.topic, request.payload, true)
                            .await;
                    }
                    std::future::pending::<()>().await
                };
                tokio::select! {
                    result=&mut work=>result,
                    _=notify=>unreachable!(),
                    _=tokio::time::sleep(Duration::from_secs(5))=>Err(error("request interrupted")),
                }
            }
        };
        match outcome {
            Ok(reply) => json!({"status":"completed","reply":reply}),
            Err(_) => json!({"status":"failed"}),
        }
    }
}

#[derive(Default)]
pub(super) struct Requests(BTreeMap<Key, Arc<Pending>>);

impl Requests {
    pub(super) fn shutdown(&self, activation: Option<(&str, u64)>) {
        for pending in self.0.values() {
            if activation.is_none_or(|(plugin, id)| {
                pending.caller.plugin == plugin && pending.caller.activation == id
            }) {
                let _ = pending.cancel.send(true);
            }
        }
    }
}

impl TaskAuthority {
    pub(super) async fn start_request(
        self: &Arc<Self>,
        mut caller: Caller,
        start: Start,
    ) -> RuntimeResult<Value> {
        if let Some(parent_id) = start.parent_task_id.as_deref() {
            let parent = self
                .table
                .lock()
                .map_err(|_| error("registry unavailable"))?
                .requests
                .0
                .get(&caller.key(parent_id))
                .cloned()
                .filter(|r| {
                    r.caller.principal == caller.principal
                        && r.caller.scope == caller.scope
                        && r.target == start.target_plugin_id
                })
                .ok_or_else(|| error("parent unavailable"))?;
            if parent
                .outcome
                .lock()
                .map_err(|_| error("parent unavailable"))?
                .is_none()
            {
                return Err(error("parent still running"));
            }
            // The new handler may be handling a pending request after a
            // compatible replacement. The original admission must still be
            // live. Uninstall and ordinary remount invalidate that admission.
            parent
                .caller
                .binding
                .run(async { parent.authorize(self, &parent.topic) })
                .await?;
            caller = parent.caller.clone();
        }
        caller
            .binding
            .clone()
            .run(async { self.start_bound(caller, start) })
            .await
    }

    fn start_bound(self: &Arc<Self>, caller: Caller, start: Start) -> RuntimeResult<Value> {
        if !valid_task_id(&start.task_id)
            || !(MIN_TIMEOUT_MS..=MAX_REQUEST_MS).contains(&start.timeout_ms)
            || start.target_plugin_id == caller.plugin
        {
            return Err(error("invalid request target, id or timeout"));
        }
        let key = caller.key(&start.task_id);
        let target = start.target_plugin_id.clone();
        let provider_activation = self
            .kernel
            .execution_activation(&target)
            .ok_or_else(|| error("request provider unavailable"))?;
        let (cancel, rx) = watch::channel(false);
        let digest =
            Sha256::digest(serde_json::to_vec(&start).map_err(|_| error("invalid request"))?)
                .into();
        let declared = self
            .kernel
            .active_manifest(&caller.plugin)
            .ok_or_else(|| error("request owner inactive"))?
            .permissions
            .required
            .into_iter()
            .filter(|grant| {
                grant.starts_with("event:request:") && !grant.starts_with("event:request:host.")
            })
            .collect();
        let request = Arc::new(Pending {
            declared,
            caller,
            target,
            topic: start.topic.clone(),
            provider_activation,
            digest,
            cancel,
            outcome: Mutex::new(None),
        });
        request.authorize(self, &start.topic)?;
        if let Some(cancel) = &start.on_cancel {
            request.authorize(self, &cancel.topic)?;
        }
        self.ensure_activation_cleanup(&key.0, Some(request.caller.activation));
        {
            let mut guard = self
                .table
                .lock()
                .map_err(|_| error("registry unavailable"))?;
            let entries = &mut guard.requests.0;
            if let Some(old) = entries.get(&key) {
                if old.digest != digest
                    || old.caller.activation != request.caller.activation
                    || old.caller.principal != request.caller.principal
                    || old.caller.scope != request.caller.scope
                {
                    return Err(error("request id conflict"));
                }
                return old.status();
            }
            if entries.keys().filter(|k| k.0 == key.0).count() >= MAX_ACTIVE_TASKS_PER_PLUGIN
                || entries
                    .keys()
                    .filter(|k| k.0 == key.0 && k.1 == key.1)
                    .count()
                    >= MAX_ACTIVE_TASKS_PER_TENANT
            {
                return Err(error("too many outstanding requests"));
            }
            entries.insert(key.clone(), request.clone());
        }
        let auth = self.clone();
        tokio::spawn(async move {
            let result = request.run(&auth, start, rx).await;
            if let Ok(mut outcome) = request.outcome.lock() {
                *outcome = Some(result);
            }
            let table = Arc::downgrade(&auth.table);
            let pending = Arc::downgrade(&request);
            drop(request);
            drop(auth);
            tokio::time::sleep(RETAIN).await;
            if let (Some(table), Some(pending)) = (table.upgrade(), pending.upgrade()) {
                if let Ok(mut guard) = table.lock() {
                    if guard
                        .requests
                        .0
                        .get(&key)
                        .is_some_and(|item| Arc::ptr_eq(&pending, item))
                    {
                        guard.requests.0.remove(&key);
                    }
                }
            }
        });
        Ok(json!({"status":"running"}))
    }

    pub(super) async fn continue_request(
        &self,
        caller: Caller,
        task_id: String,
        action: Option<FollowUp>,
        ack: bool,
    ) -> RuntimeResult<Value> {
        if !valid_task_id(&task_id) {
            return Err(error("invalid task_id"));
        }
        let key = caller.key(&task_id);
        let request = self
            .table
            .lock()
            .map_err(|_| error("registry unavailable"))?
            .requests
            .0
            .get(&key)
            .cloned()
            .filter(|r| r.caller.principal == caller.principal && r.caller.scope == caller.scope);
        let Some(request) = request else {
            return Ok(json!({"status":"missing"}));
        };
        request
            .caller
            .binding
            .run(async { request.authorize(self, &request.topic) })
            .await?;
        if ack {
            if request
                .outcome
                .lock()
                .map_err(|_| error("outcome unavailable"))?
                .is_none()
            {
                return Err(error("request still running"));
            }
            let mut guard = self
                .table
                .lock()
                .map_err(|_| error("registry unavailable"))?;
            if guard
                .requests
                .0
                .get(&key)
                .is_some_and(|item| Arc::ptr_eq(item, &request))
            {
                guard.requests.0.remove(&key);
            }
            return Ok(json!({"status":"acknowledged"}));
        }
        if let Some(action) = action {
            return tokio::time::timeout(
                Duration::from_secs(30),
                request.call(self, &action.topic, action.payload),
            )
            .await
            .map_err(|_| error("follow up timed out"))?;
        }
        request.status()
    }
}
