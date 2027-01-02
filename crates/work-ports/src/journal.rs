//! The Host offers due-owner enumeration and fenced CAS, never new caller
//! identities or a write ticket that can be replayed by a signed package.
mod changes;
use super::*;
use agistack_plugin_abi::AbiJournalAppendBatch;
use agistack_plugin_host_protocol::MAX_IN_FLIGHT;
use agistack_runtime::{
    host_api::ResourceHandler,
    journal::{JournalBatch, JournalEntry, JournalPublication},
    ResourceOrigin,
};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::{
    sync::{Mutex, Notify},
    task::JoinSet,
};

// Keep HTTP, bridge callbacks and cancellation admissible even when a
// backlog of workers is waiting for providers on this same Wasm mount.
const WORKER_CAPACITY: usize = MAX_IN_FLIGHT * 3 / 4;
const NORMAL_CAPACITY: usize = WORKER_CAPACITY * 5 / 6;

#[derive(Default)]
pub(super) struct History {
    last: Mutex<Option<JournalPublication>>,
    assignments: Mutex<()>,
    changes: changes::Changes,
    instance: OnceLock<String>,
}
struct Scheduler {
    artifact: String,
    host: ScopedHostApi,
    history: Arc<History>,
    ticket: OnceLock<JournalPublication>,
    wake: Notify,
}

// A manifest version cannot fence different artifacts carrying the same
// version. Refuse the v3 worker before registration if the signed loader or
// an activation wrapper failed to pass through its verified identity.
fn worker_artifact(artifact: Option<&str>) -> RuntimeResult<&str> {
    artifact
        .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(denied)
}

pub(super) fn mount(host: ScopedHostApi, history: Arc<History>) -> RuntimeResult<ResourceHandler> {
    let queue = Arc::new(Scheduler {
        artifact: worker_artifact(host.policy_artifact())?.to_owned(),
        host: host.clone(),
        history,
        ticket: OnceLock::new(),
        wake: Notify::new(),
    });
    let task = queue.clone();
    host.on_published(move || async move {
        let scope = task.host.clone();
        let worker = tokio::spawn(async move { task.watch().await });
        scope.on_dispose_async(move || async move {
            worker.abort();
            let _ = worker.await;
        });
    })?;
    Ok(Arc::new(move |p, value, origin| {
        let scheduler = queue.clone();
        Box::pin(async move { scheduler.call(&p, value, &origin).await })
    }))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

impl Scheduler {
    async fn publish(&self) -> RuntimeResult<&JournalPublication> {
        let h = &self.host;
        let mut previous = self.history.last.lock().await;
        if let Some(ticket) = self.ticket.get() {
            return Ok(ticket);
        }
        let current = h.clone();
        let ticket = h
            .journal(USE)?
            .publish_worker(
                &self.artifact,
                previous.as_ref(),
                Arc::new(move || current.is_current()),
            )
            .await?;
        *previous = Some(ticket.clone());
        self.ticket.set(ticket).map_err(|_| denied())?;
        self.ticket.get().ok_or_else(denied)
    }

    async fn watch(&self) {
        let mut workers = JoinSet::new();
        let mut cursor = None;
        let started = tokio::time::Instant::now();
        loop {
            if !self.host.is_current() {
                break;
            }
            if self.publish().await.is_err() {
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
            let Ok(store) = self.host.journal(USE) else {
                break;
            };
            if let Ok((page, next)) = store.due(now(), cursor.take()).await {
                cursor = next;
                for (_, bound) in page {
                    if workers.len() >= WORKER_CAPACITY {
                        workers.join_next().await;
                    }
                    if !self.host.is_current() {
                        break;
                    }
                    let Ok(p) = bound.bound_principal() else {
                        continue;
                    };
                    let h = self.host.clone();
                    let reserved = workers.len() >= NORMAL_CAPACITY;
                    let starting = started.elapsed() < Duration::from_secs(5);
                    workers.spawn(async move {
                        if verify(&h, &p).is_ok() && h.is_current() {
                            let Ok(binding) = h.bind_execution(&p) else {
                                return;
                            };
                            let payload = json!({"reserved":reserved,"starting":starting});
                            let _ = binding
                                .run(deferred::scope(
                                    h.events_request_to(&p, PACKAGE, TICK, payload),
                                ))
                                .await;
                        }
                    });
                }
                if cursor.is_some() {
                    continue;
                }
            }
            // A completion, fresh write or wall-clock deadline can unblock work.
            tokio::select! {
                _=self.wake.notified()=>(),
                _=tokio::time::sleep(Duration::from_millis(200))=>(),
            }
            while workers.try_join_next().is_some() {}
        }
        while workers.join_next().await.is_some() {}
    }

    async fn call(
        &self,
        p: &PrincipalContext,
        v: Value,
        origin: &ResourceOrigin,
    ) -> RuntimeResult<Value> {
        let h = &self.host;
        verify(h, p)?;
        let (store, tenant, user) = h.bind_journal_caller(USE, &h.journal_caller_from_route(p))?;
        let result = match v["op"].as_str().ok_or_else(denied)? {
            "context" => {
                let publication = self.publish().await?.revision();
                let mut principal = p.clone();
                principal.email.clear();
                principal.permissions.clear();
                let instance = store
                    .shared_scheduling()
                    .then(|| self.history.instance.get_or_init(|| h.mint_entropy_hex()));
                json!({"principal":principal,"instance":instance,"publication":publication,"seed":h.mint_entropy_hex(),"current":h.is_current()})
            }
            "legacy" => {
                let _claim = self.history.assignments.lock().await;
                crate::legacy::read(h, p, origin).await?
            }
            "current" => json!(h.is_current()),
            "validate" => {
                json!(
                    agistack_runtime::validate_json_schema(&v["schema"], &v["value"], "$").is_ok()
                )
            }
            "wait" => {
                let ms = v["wait_ms"]
                    .as_u64()
                    .filter(|&ms| ms <= 5000)
                    .ok_or_else(denied)?;
                let observed = v["revision"].as_i64().ok_or_else(denied)?;
                let listener = self.history.changes.listen(&tenant, &user);
                let notified = listener.notified();
                let revision = store.load(&tenant, &user).await?.map_or(0, |r| r.0);
                if revision == observed {
                    let _ = tokio::time::timeout(Duration::from_millis(ms), notified).await;
                }
                Value::Null
            }
            "sleep" => {
                let ms = v["wait_ms"]
                    .as_u64()
                    .filter(|ms| *ms <= 4500)
                    .ok_or_else(denied)?;
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Value::Null
            }
            "load" => json!(store.load_guest(&tenant, &user).await?),
            "page" => {
                let query = serde_json::from_value(v["query"].clone()).map_err(|_| denied())?;
                json!(store.page_guest(&tenant, &user, query).await?)
            }
            "commit" | "claim" => {
                let claim = v["op"] == "claim";
                let revision = v["publication"].as_i64();
                let batch = batch(v)?;
                let wake = batch.due.is_some_and(|at| at <= now()) && !claim;
                let applied = if claim {
                    if !matches!(origin, ResourceOrigin::Event(env) if env.source_plugin==PACKAGE && env.topic==TICK)
                        || revision != Some(self.publish().await?.revision())
                        || !h.is_current()
                    {
                        return Err(denied());
                    }
                    let current = h.clone();
                    store
                        .commit_claim(
                            &tenant,
                            &user,
                            batch,
                            self.publish().await?,
                            Arc::new(move || current.is_current()),
                        )
                        .await?
                } else {
                    store.compare_and_append(&tenant, &user, batch).await?
                };
                if applied {
                    self.history.changes.publish(&tenant, &user);
                    if wake {
                        self.wake.notify_one();
                    }
                }
                json!(applied)
            }
            _ => return Err(denied()),
        };
        verify(h, p)?;
        Ok(result)
    }
}

fn batch(mut value: Value) -> RuntimeResult<JournalBatch> {
    let due = serde_json::from_value(value["due"].take()).map_err(|_| denied())?;
    let abi: AbiJournalAppendBatch =
        serde_json::from_value(value["batch"].take()).map_err(|_| denied())?;
    if abi.admit_policy || abi.body.is_empty() {
        return Err(denied());
    }
    Ok(JournalBatch {
        body: abi.body,
        expected_revision: abi.expected_revision,
        due,
        trim: abi.trim,
        expires_at: abi.expires_at_ms,
        append: abi
            .append
            .into_iter()
            .map(|e| JournalEntry {
                category: e.category,
                seq: e.seq,
                channel: e.channel,
                item: e.item,
                body: e.body,
            })
            .collect(),
        ..Default::default()
    })
}

#[test]
fn cas_cannot_import_a_ticket_or_policy() {
    let mut cmd = json!({"due":42,"batch":{"body":"{}","expected_revision":1}});
    let parsed = batch(cmd.clone()).unwrap();
    assert_eq!(parsed.due, Some(42));
    assert!(parsed.policy_admission.is_none() && parsed.publication.is_none());
    cmd["batch"]["publication"] = json!("forged");
    assert!(batch(cmd.clone()).is_err());
    cmd["batch"].as_object_mut().unwrap().remove("publication");
    cmd["batch"]["admit_policy"] = json!(true);
    assert!(batch(cmd).is_err());
}

#[test]
fn worker_requires_a_verified_artifact_instead_of_a_version_fallback() {
    let digest = "a5".repeat(32);
    assert_eq!(worker_artifact(Some(&digest)).unwrap(), digest);
    for missing in [
        None,
        Some(""),
        Some("0.6.0"),
        Some("sha256"),
        Some(&"x".repeat(64)),
    ] {
        assert!(worker_artifact(missing).is_err());
    }
}
