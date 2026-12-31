//! Portable execution bindings for a single Wasm invocation. The Host derives
//! the owner, storage namespace and worker ticket from its authenticated scope.
use super::*;
use agistack_plugin_sdk::{AbiJournalAppendBatch, AbiJournalLoad, GuestHostApi};
use futures::FutureExt;
use std::cell::RefCell;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

pub use agistack_plugin_sdk::{
    AbiJournalEntry as JournalEntry, AbiJournalPageQuery as JournalQuery,
};
const WORKER: &str = "host.journal_worker";
thread_local! {static CALL:RefCell<Option<(GuestHostApi,String)>>=const{RefCell::new(None)};}
static SERIAL: AtomicU64 = AtomicU64::new(0);

pub struct Invocation;
impl Drop for Invocation {
    fn drop(&mut self) {
        CALL.with(|call| call.replace(None));
    }
}
fn invoke(body: Value) -> Result<Value> {
    CALL.with(|call| {
        call.borrow()
            .as_ref()
            .and_then(|(h, _)| h.events_request(WORKER, body).now_or_never())
            .and_then(|v| v.ok())
    })
    .ok_or_else(|| "journal resource unavailable".into())
}

pub(crate) fn now() -> i64 {
    // SDK host calls are synchronous in a standalone invocation.
    CALL.with(|call| {
        call.borrow()
            .as_ref()
            .and_then(|(h, _)| h.clock_now_ms().now_or_never())
            .and_then(|v| v.ok())
    })
    .unwrap_or(i64::MAX)
}
pub(crate) fn id() -> String {
    let n = SERIAL.fetch_add(1, Ordering::Relaxed);
    let seed = CALL
        .with(|call| call.borrow().as_ref().map(|(_, seed)| seed.clone()))
        .unwrap_or_default();
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, format!("{seed}:{n}").as_bytes()).to_string()
}
pub(crate) fn validate_json_schema(schema: &Value, value: &Value, _path: &str) -> Result<()> {
    (invoke(json!({"op":"validate","schema":schema,"value":value}))? == true)
        .then_some(())
        .ok_or_else(|| "invalid tool arguments".into())
}
pub(crate) async fn retry_after(wait: u64) -> Result<()> {
    invoke(json!({"op":"sleep","wait_ms":wait})).map(|_| ())
}

#[derive(Clone)]
pub struct JournalPublication(i64);
#[derive(Clone)]
pub struct ScopedJournal {
    owner: Owner,
    shared: bool,
    observed: Arc<AtomicI64>,
    publication: i64,
}
impl Runtime {
    pub async fn begin<P: Ports + 'static>(
        host: &GuestHostApi,
        make: impl FnOnce(Caller) -> P,
    ) -> Result<(Self, Arc<P>, Invocation)> {
        let context = host
            .events_request(WORKER, json!({"op":"context"}))
            .await
            .map_err(|_| "worker publication unavailable")?;
        let auth = &context["principal"];
        let key = |value: &Value| {
            value
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or("missing authentication")
        };
        let seed = key(&context["seed"])?;
        let owner = Owner {
            tenant: key(&auth["tenant_id"])?,
            user: key(&auth["user_id"])?,
        };
        let caller = Caller {
            owner: owner.clone(),
            auth: auth.clone(),
        };
        CALL.with(|call| call.replace(Some((host.clone(), seed))));
        let guard = Invocation;
        let instance = context["instance"].as_str();
        let store = Store::new(ScopedJournal {
            owner,
            shared: instance.is_some(),
            observed: Arc::default(),
            publication: context["publication"]
                .as_i64()
                .ok_or("missing publication")?,
        });
        let ports = Arc::new(make(caller));
        let mut rt = Runtime::new(store, ports.clone());
        if let Some(instance) = instance {
            rt = rt.with_publication(&Publication::from_instance(instance), "guest");
        }
        Ok((rt, ports, guard))
    }
}

#[derive(Default)]
pub(crate) struct JournalBatch {
    pub expected_revision: i64,
    pub due: Option<i64>,
    pub body: String,
    pub append: Vec<JournalEntry>,
    pub trim: Vec<(String, String, i64)>,
    pub expires_at: Option<i64>,
}

impl ScopedJournal {
    fn check(&self, tenant: &str, user: &str) -> Result<()> {
        (tenant == self.owner.tenant && user == self.owner.user)
            .then_some(())
            .ok_or_else(|| "owner mismatch".into())
    }
    pub fn shared_scheduling(&self) -> bool {
        self.shared
    }
    pub async fn publish_worker(
        &self,
        _code: &str,
        _previous: Option<&JournalPublication>,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<JournalPublication> {
        current()
            .then_some(JournalPublication(self.publication))
            .ok_or_else(|| "inactive worker".into())
    }
    pub async fn load(&self, tenant: &str, user: &str) -> Result<Option<(i64, String)>> {
        self.check(tenant, user)?;
        let row: Option<AbiJournalLoad> =
            serde_json::from_value(invoke(json!({"op":"load"}))?).map_err(|_| "invalid load")?;
        self.observed
            .store(row.as_ref().map_or(0, |r| r.revision), Ordering::Relaxed);
        Ok(row.map(|r| (r.revision, r.body)))
    }
    pub(crate) fn wait_for_change(&self, wait_ms: u64) -> Result<()> {
        let revision = self.observed.load(Ordering::Relaxed);
        invoke(json!({"op":"wait", "wait_ms":wait_ms.min(5000), "revision":revision})).map(|_| ())
    }
    pub async fn page(
        &self,
        tenant: &str,
        user: &str,
        query: JournalQuery,
    ) -> Result<Vec<JournalEntry>> {
        self.check(tenant, user)?;
        serde_json::from_value(invoke(json!({"op":"page","query":query}))?)
            .map_err(|_| "invalid journal page".into())
    }
    fn commit(&self, tenant: &str, user: &str, op: &str, batch: JournalBatch) -> Result<bool> {
        self.check(tenant, user)?;
        let value = AbiJournalAppendBatch {
            expected_revision: batch.expected_revision,
            body: batch.body,
            append: batch.append,
            trim: batch.trim,
            expires_at_ms: batch.expires_at,
            ..Default::default()
        };
        invoke(json!({"op":op,"due":batch.due,"batch":value,"publication":self.publication}))?
            .as_bool()
            .ok_or_else(|| "invalid write result".into())
    }
    pub(crate) async fn compare_and_append(
        &self,
        tenant: &str,
        user: &str,
        batch: JournalBatch,
    ) -> Result<bool> {
        self.commit(tenant, user, "commit", batch)
    }
    pub(crate) async fn commit_claim(
        &self,
        tenant: &str,
        user: &str,
        batch: JournalBatch,
        ticket: &JournalPublication,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<bool> {
        if !current() || ticket.0 != self.publication {
            return Err("inactive worker".into());
        }
        self.commit(tenant, user, "claim", batch)
    }
}

pub(crate) fn tokenizer(model: &str, proxy: bool, text: Option<&str>) -> Value {
    CALL.with(|call| {
        call.borrow()
            .as_ref()
            .and_then(|(host, _)| {
                host.events_request(
                    "host.tool_access",
                    json!({"op":"tokenizer","input":{"model":model,"proxy":proxy,"text":text}}),
                )
                .now_or_never()
            })
            .and_then(|v| v.ok())
    })
    .unwrap_or_default()
}
