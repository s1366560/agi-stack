//! Fail-closed Host EventBus port (`host.task`, `host_port:task`) providing
//! activation-scoped async background tasks (`spawn`, `cancel`) and bounded
//! concurrent `fan_out` for standalone Wasm/Process guests.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agistack_runtime::{
    EventEnvelope, ExecutionBinding, HostKernel, PermissionGrantTable, PrincipalContext,
    RuntimeError, RuntimeResult, ScopePath, ScopedIdentityPort, CAP_HOST_PORT_TASK, HOST_TASK,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{watch, Semaphore};

mod requests;

const CAP_TASK: &str = "event:request:host.task";
const MAX_ACTIVE_TASKS_PER_TENANT: usize = 16;
const MAX_ACTIVE_TASKS_PER_PLUGIN: usize = 32;
const MAX_FAN_OUT_CONCURRENCY: usize = 4;
const MAX_FAN_OUT_ITEMS: usize = 64;
const MAX_DELAY_MS: u64 = 300_000;
const MIN_TIMEOUT_MS: u64 = 100;
const MAX_TIMEOUT_MS: u64 = 300_000;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum TaskRequest {
    RequestStart(requests::Start),
    RequestPoll {
        task_id: String,
    },
    RequestAck {
        task_id: String,
    },
    RequestCall {
        task_id: String,
        topic: String,
        payload: Value,
    },
    Spawn {
        task_id: String,
        topic: String,
        #[serde(default)]
        payload: Value,
        #[serde(default)]
        on_cancel_topic: Option<String>,
        #[serde(default)]
        delay_ms: Option<u64>,
    },
    Cancel {
        task_id: String,
    },
    FanOut {
        topic: String,
        items: Vec<Value>,
        #[serde(default = "default_fan_out_concurrency")]
        max_concurrency: usize,
        #[serde(default = "default_fan_out_timeout_ms")]
        timeout_ms: u64,
    },
}

fn default_fan_out_concurrency() -> usize {
    MAX_FAN_OUT_CONCURRENCY
}

fn default_fan_out_timeout_ms() -> u64 {
    60_000
}

type TaskKey = (String, String, String);

struct ActiveTask {
    activation: Option<u64>,
    spawn_seq: u64,
    cancel_tx: watch::Sender<Option<&'static str>>,
}

#[derive(Default)]
struct TaskTable {
    requests: requests::Requests,
    tasks: BTreeMap<TaskKey, ActiveTask>,
    registered_activations: BTreeSet<(String, u64)>,
}

struct TaskAuthority {
    kernel: HostKernel,
    permissions: PermissionGrantTable,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
    table: Arc<Mutex<TaskTable>>,
    next_seq: AtomicU64,
}

pub(crate) fn register(
    kernel: &HostKernel,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
) -> RuntimeResult<()> {
    let authority = Arc::new(TaskAuthority {
        kernel: kernel.clone(),
        permissions: kernel.permissions().clone(),
        identity,
        table: Arc::new(Mutex::new(TaskTable::default())),
        next_seq: AtomicU64::new(1),
    });
    let cleanup = Arc::clone(&authority.table);
    let effects = kernel.context().effects();
    effects.push_sync(move || {
        if let Ok(mut guard) = cleanup.lock() {
            for (_, task) in std::mem::take(&mut guard.tasks) {
                let _ = task.cancel_tx.send(Some("host_shutdown"));
            }
            guard.requests.shutdown(None);
            guard.registered_activations.clear();
        }
    });
    let bus = kernel.events();
    bus.register_metadata_only("host", &[HOST_TASK.to_owned()], effects);
    bus.handle(
        "host",
        HOST_TASK,
        Arc::new(move |env| {
            let auth = Arc::clone(&authority);
            Box::pin(async move { auth.execute(env).await })
        }),
        effects,
    )?;
    kernel.register_host_capability(CAP_HOST_PORT_TASK);
    kernel.register_host_capability(requests::CAP_REQUEST);
    Ok(())
}

fn valid_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b":._-/".contains(&b))
}

fn valid_target_topic(topic: &str) -> bool {
    !topic.is_empty()
        && topic.len() <= 256
        && topic != "host"
        && !topic.starts_with("host.")
        && topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn event_principal(env: &EventEnvelope) -> PrincipalContext {
    let mut principal = env.to_principal();
    if !env.caller_superadmin && env.caller_auth_method == "session_tool" {
        principal.auth_method = "session_tool".into();
    }
    principal
}

impl TaskAuthority {
    fn authorize_caller(&self, env: &EventEnvelope, p: &PrincipalContext) -> RuntimeResult<()> {
        let plugin = env.source_plugin.trim();
        if plugin.is_empty()
            || p.tenant_id.trim().is_empty()
            || p.tenant_id == "*"
            || p.user_id.is_empty()
            || matches!(p.auth_method.as_str(), "none" | "anonymous")
        {
            return Err(RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: CAP_TASK.into(),
                reason: "invalid host.task caller identity".into(),
            });
        }
        self.permissions
            .check_plugin_capability(plugin, &p.tenant_id, CAP_TASK)
            .map_err(|reason| RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: CAP_TASK.into(),
                reason,
            })?;
        if p.auth_method != "session_tool"
            && !matches!(p.auth_method.as_str(), "system" | "local_ipc" | "local_dev")
        {
            if let Some(identity) = &self.identity {
                let live = identity
                    .principal_for(&p.tenant_id, &p.user_id)
                    .ok_or_else(|| RuntimeError::PermissionDenied {
                        plugin: plugin.to_owned(),
                        capability: CAP_TASK.into(),
                        reason: "caller is no longer an active tenant member".into(),
                    })?;
                if live.tenant_id != p.tenant_id || live.user_id != p.user_id {
                    return Err(RuntimeError::PermissionDenied {
                        plugin: plugin.to_owned(),
                        capability: CAP_TASK.into(),
                        reason: "caller identity mismatch".into(),
                    });
                }
            }
        }
        Ok(())
    }

    fn verify_owned_handle_topic(
        &self,
        plugin: &str,
        tenant: &str,
        topic: &str,
    ) -> RuntimeResult<()> {
        if !valid_target_topic(topic) {
            return Err(RuntimeError::Other(format!(
                "invalid host.task target topic '{topic}'"
            )));
        }
        let declared = self
            .kernel
            .active_manifest(plugin)
            .is_some_and(|m| m.events.handles.iter().any(|h| h.topic == topic));
        if !declared {
            return Err(RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: format!("event:handle:{topic}"),
                reason: format!("topic '{topic}' is not declared in caller events.handles"),
            });
        }
        self.permissions
            .check_plugin_capability(plugin, tenant, &format!("event:handle:{topic}"))
            .map_err(|reason| RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: format!("event:handle:{topic}"),
                reason,
            })
    }

    fn ensure_activation_cleanup(&self, plugin: &str, activation: Option<u64>) {
        let Some(act_id) = activation else {
            return;
        };
        let key = (plugin.to_owned(), act_id);
        let should_register = {
            let Ok(mut guard) = self.table.lock() else {
                return;
            };
            guard.registered_activations.insert(key.clone())
        };
        if !should_register {
            return;
        }
        let table = Arc::clone(&self.table);
        let plugin_owned = plugin.to_owned();
        let _ = self.kernel.on_activation_dispose(plugin, act_id, move || {
            if let Ok(mut guard) = table.lock() {
                guard
                    .registered_activations
                    .remove(&(plugin_owned.clone(), act_id));
                guard.requests.shutdown(Some((&plugin_owned, act_id)));
                let doomed: Vec<TaskKey> = guard
                    .tasks
                    .iter()
                    .filter(|((p, _, _), t)| p == &plugin_owned && t.activation == Some(act_id))
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in doomed {
                    if let Some(task) = guard.tasks.remove(&k) {
                        let _ = task.cancel_tx.send(Some("activation_disposed"));
                    }
                }
            }
        });
    }

    async fn execute(self: &Arc<Self>, env: EventEnvelope) -> RuntimeResult<Value> {
        let principal = event_principal(&env);
        self.authorize_caller(&env, &principal)?;
        let plugin = env.source_plugin.clone();
        let scope = env
            .request_scope()
            .cloned()
            .unwrap_or_else(|| self.kernel.scope().clone());
        let binding = self.kernel.events().bind_execution(&scope, &principal)?;
        let activation = self.kernel.execution_activation(&plugin);
        let req: TaskRequest = serde_json::from_value(env.payload)
            .map_err(|err| RuntimeError::Other(format!("invalid host.task request: {err}")))?;

        let caller = || -> RuntimeResult<requests::Caller> {
            Ok(requests::Caller {
                plugin: plugin.clone(),
                principal: principal.clone(),
                scope: scope.clone(),
                binding: binding.clone(),
                activation: activation
                    .ok_or_else(|| RuntimeError::Other("inactive request owner".into()))?,
            })
        };
        match req {
            TaskRequest::RequestStart(start) => self.start_request(caller()?, start).await,
            TaskRequest::RequestPoll { task_id } => {
                self.continue_request(caller()?, task_id, None, false).await
            }
            TaskRequest::RequestAck { task_id } => {
                self.continue_request(caller()?, task_id, None, true).await
            }
            TaskRequest::RequestCall {
                task_id,
                topic,
                payload,
            } => {
                self.continue_request(
                    caller()?,
                    task_id,
                    Some(requests::FollowUp { topic, payload }),
                    false,
                )
                .await
            }
            TaskRequest::Spawn {
                task_id,
                topic,
                payload,
                on_cancel_topic,
                delay_ms,
            } => {
                if !valid_task_id(&task_id) {
                    return Err(RuntimeError::Other("invalid host.task task_id".into()));
                }
                if delay_ms.is_some_and(|ms| ms > MAX_DELAY_MS) {
                    return Err(RuntimeError::Other(format!(
                        "host.task delay_ms exceeds max {MAX_DELAY_MS}"
                    )));
                }
                self.verify_owned_handle_topic(&plugin, &principal.tenant_id, &topic)?;
                if let Some(cancel_topic) = on_cancel_topic.as_deref() {
                    self.verify_owned_handle_topic(&plugin, &principal.tenant_id, cancel_topic)?;
                }
                self.ensure_activation_cleanup(&plugin, activation);

                let tenant_id = principal.tenant_id.clone();
                let spawn_seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
                let (cancel_tx, mut cancel_rx) = watch::channel(None::<&'static str>);
                let key: TaskKey = (plugin.clone(), tenant_id.clone(), task_id.clone());
                {
                    let mut guard = self
                        .table
                        .lock()
                        .map_err(|_| RuntimeError::Other("task registry lock poisoned".into()))?;
                    if guard.tasks.contains_key(&key) {
                        return Err(RuntimeError::Other(format!(
                            "conflict: task '{task_id}' is already active"
                        )));
                    }
                    let active_for_tenant = guard
                        .tasks
                        .keys()
                        .filter(|(p, t, _)| p == &plugin && t == &tenant_id)
                        .count();
                    if active_for_tenant >= MAX_ACTIVE_TASKS_PER_TENANT {
                        return Err(RuntimeError::Other(format!(
                            "too many active tenant host tasks (max {MAX_ACTIVE_TASKS_PER_TENANT})"
                        )));
                    }
                    let active_for_plugin =
                        guard.tasks.keys().filter(|(p, _, _)| p == &plugin).count();
                    if active_for_plugin >= MAX_ACTIVE_TASKS_PER_PLUGIN {
                        return Err(RuntimeError::Other(format!(
                            "too many active host tasks (max {MAX_ACTIVE_TASKS_PER_PLUGIN})"
                        )));
                    }
                    guard.tasks.insert(
                        key.clone(),
                        ActiveTask {
                            activation,
                            spawn_seq,
                            cancel_tx,
                        },
                    );
                }

                let kernel = self.kernel.clone();
                let table = Arc::clone(&self.table);
                let plugin_for_task = plugin.clone();
                let task_id_for_task = task_id.clone();
                tokio::spawn(async move {
                    let cancel_reason: Option<&'static str> = if let Some(ms) =
                        delay_ms.filter(|&d| d > 0)
                    {
                        tokio::select! {
                            biased;
                            res = cancel_rx.wait_for(|r| r.is_some()) => res.ok().and_then(|r| *r),
                            _ = tokio::time::sleep(Duration::from_millis(ms)) => None,
                        }
                    } else {
                        *cancel_rx.borrow()
                    };

                    let final_cancel = if let Some(reason) = cancel_reason {
                        Some(reason)
                    } else {
                        let task_env =
                            EventEnvelope::new(&topic, "host", &principal, payload.clone());
                        let fut = binding.run(kernel.events().request_to_in(
                            &scope,
                            &plugin_for_task,
                            task_env,
                        ));
                        tokio::select! {
                            biased;
                            res = cancel_rx.wait_for(|r| r.is_some()) => res.ok().and_then(|r| *r),
                            _ = fut => None,
                        }
                    };

                    if let Ok(mut guard) = table.lock() {
                        if guard
                            .tasks
                            .get(&key)
                            .is_some_and(|active| active.spawn_seq == spawn_seq)
                        {
                            guard.tasks.remove(&key);
                        }
                    }

                    if let (Some(reason), Some(cancel_topic)) = (final_cancel, on_cancel_topic) {
                        let cancel_env = EventEnvelope::new(
                            &cancel_topic,
                            "host",
                            &principal,
                            json!({
                                "task_id": task_id_for_task,
                                "reason": reason,
                                "payload": payload,
                            }),
                        );
                        let _ = tokio::time::timeout(
                            Duration::from_secs(5),
                            binding.run(kernel.events().request_to_in(
                                &scope,
                                &plugin_for_task,
                                cancel_env,
                            )),
                        )
                        .await;
                    }
                });

                Ok(json!({ "spawned": true, "task_id": task_id }))
            }
            TaskRequest::Cancel { task_id } => {
                if !valid_task_id(&task_id) {
                    return Err(RuntimeError::Other("invalid host.task task_id".into()));
                }
                let removed = {
                    let mut guard = self
                        .table
                        .lock()
                        .map_err(|_| RuntimeError::Other("task registry lock poisoned".into()))?;
                    guard
                        .tasks
                        .remove(&(plugin, principal.tenant_id.clone(), task_id.clone()))
                };
                if let Some(task) = removed {
                    let _ = task.cancel_tx.send(Some("cancelled"));
                    Ok(json!({ "cancelled": true, "task_id": task_id }))
                } else {
                    Ok(json!({ "cancelled": false, "task_id": task_id }))
                }
            }
            TaskRequest::FanOut {
                topic,
                items,
                max_concurrency,
                timeout_ms,
            } => {
                if !(1..=MAX_FAN_OUT_CONCURRENCY).contains(&max_concurrency) {
                    return Err(RuntimeError::Other(format!(
                        "host.task fan_out max_concurrency must be in 1..={MAX_FAN_OUT_CONCURRENCY}"
                    )));
                }
                if items.len() > MAX_FAN_OUT_ITEMS {
                    return Err(RuntimeError::Other(format!(
                        "host.task fan_out supports at most {MAX_FAN_OUT_ITEMS} items"
                    )));
                }
                if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
                    return Err(RuntimeError::Other(format!(
                        "host.task fan_out timeout_ms must be in {MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS}"
                    )));
                }
                self.verify_owned_handle_topic(&plugin, &principal.tenant_id, &topic)?;
                let results = run_fan_out(
                    FanOutContext {
                        kernel: self.kernel.clone(),
                        scope,
                        binding,
                        plugin,
                        principal,
                        topic,
                    },
                    items,
                    max_concurrency,
                    Duration::from_millis(timeout_ms),
                )
                .await;
                Ok(json!({ "results": results }))
            }
        }
    }
}

struct FanOutContext {
    kernel: HostKernel,
    scope: ScopePath,
    binding: ExecutionBinding,
    plugin: String,
    principal: PrincipalContext,
    topic: String,
}

async fn run_fan_out(
    ctx: FanOutContext,
    items: Vec<Value>,
    max_concurrency: usize,
    timeout: Duration,
) -> Vec<Value> {
    let sem = Arc::new(Semaphore::new(max_concurrency));
    let mut handles = Vec::with_capacity(items.len());
    for (index, item) in items.into_iter().enumerate() {
        let sem = Arc::clone(&sem);
        let kernel = ctx.kernel.clone();
        let scope = ctx.scope.clone();
        let binding = ctx.binding.clone();
        let plugin = ctx.plugin.clone();
        let principal = ctx.principal.clone();
        let topic = ctx.topic.clone();
        handles.push(tokio::spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return (
                    index,
                    json!({ "index": index, "ok": false, "error": "fan_out cancelled" }),
                );
            };
            let env = EventEnvelope::new(&topic, "host", &principal, item);
            let outcome = tokio::time::timeout(
                timeout,
                binding.run(kernel.events().request_to_in(&scope, &plugin, env)),
            )
            .await;
            let entry = match outcome {
                Ok(Ok(value)) => json!({ "index": index, "ok": true, "value": value }),
                Ok(Err(err)) => json!({ "index": index, "ok": false, "error": err.to_string() }),
                Err(_) => json!({ "index": index, "ok": false, "error": "fan_out item timed out" }),
            };
            (index, entry)
        }));
    }
    let mut ordered: Vec<Option<Value>> = vec![None; handles.len()];
    for (idx, handle) in handles.into_iter().enumerate() {
        match handle.await {
            Ok((i, val)) if i < ordered.len() => ordered[i] = Some(val),
            _ => {
                ordered[idx] = Some(json!({
                    "index": idx,
                    "ok": false,
                    "error": "fan_out worker panicked"
                }));
            }
        }
    }
    ordered
        .into_iter()
        .enumerate()
        .map(|(i, v)| v.unwrap_or_else(|| json!({ "index": i, "ok": false, "error": "missing" })))
        .collect()
}

#[cfg(test)]
#[path = "task_port_tests.rs"]
mod tests;
