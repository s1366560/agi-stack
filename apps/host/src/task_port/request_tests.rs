use super::*;
use agistack_runtime::PluginDependencySpec;

struct Caller(Arc<Mutex<Option<agistack_runtime::ScopedHostApi>>>);

#[async_trait]
impl ZeroPrivilegePlugin for Caller {
    fn manifest(&self) -> PluginManifestV2 {
        let mut m = task_plugin_manifest(false);
        m.id = "demo.caller".into();
        m.events.handles.clear();
        m.permissions.required = vec![
            CAP_TASK.into(),
            "event:request:demo.work.step".into(),
            "event:request:demo.work.cancel".into(),
        ];
        m.dependencies.push(PluginDependencySpec {
            target: "demo.tasks".into(),
            optional: false,
            version_range: None,
        });
        m
    }

    async fn activate(&self, host: &agistack_runtime::ScopedHostApi) -> RuntimeResult<()> {
        *self.0.lock().unwrap() = Some(host.clone());
        Ok(())
    }
}

async fn setup() -> (
    HostKernel,
    agistack_runtime::ScopedHostApi,
    Arc<Mutex<Vec<Value>>>,
) {
    let kernel = HostKernel::new("desktop");
    register(&kernel, None).unwrap();
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    kernel
        .mount_plugin(
            Arc::new(TestTaskPlugin {
                manifest: task_plugin_manifest(false),
                api_slot: Default::default(),
                cancelled_events: cancelled.clone(),
                branch_active: Default::default(),
                branch_peak: Default::default(),
                interval_hits: Default::default(),
            }),
            None,
            None,
        )
        .await
        .unwrap();
    let slot = Arc::new(Mutex::new(None));
    kernel
        .mount_plugin(Arc::new(Caller(slot.clone())), None, None)
        .await
        .unwrap();
    let api = slot.lock().unwrap().clone().unwrap();
    (kernel, api, cancelled)
}

fn start() -> Value {
    json!({"op":"request_start","target_plugin_id":"demo.tasks","task_id":"r1",
        "topic":"demo.work.step","payload":{"value":7,"sleep_ms":150},"timeout_ms":5000,
        "on_cancel":{"topic":"demo.work.cancel","payload":{"value":"cancel"}}})
}

#[tokio::test]
async fn asynchronous_calls_are_idempotent_scoped_and_acknowledged() {
    let (_kernel, api, _) = setup().await;
    let p = PrincipalContext::local_desktop();
    let poll = json!({"op":"request_poll","task_id":"r1"});
    let call = async |v: Value| api.events_request(&p, HOST_TASK, v).await;
    for _ in 0..2 {
        assert_eq!(call(start()).await.unwrap()["status"], "running");
    }
    let mut wrong = start();
    wrong["payload"]["value"] = json!(8);
    assert!(call(wrong).await.is_err());
    let mut other = p.clone();
    other.user_id = "somebody".into();
    assert_eq!(
        api.events_request(&other, HOST_TASK, poll.clone())
            .await
            .unwrap()["status"],
        "missing"
    );
    assert!(call(
        json!({"op":"request_call","task_id":"r1","topic":"demo.work.branch","payload":{}})
    )
    .await
    .is_err());
    assert!(call(json!({"op":"request_ack","task_id":"r1"}))
        .await
        .is_err());
    assert_eq!(call(json!({"op":"request_call","task_id":"r1","topic":"demo.work.step","payload":{"value":8}})).await.unwrap()["done"],8);
    tokio::time::timeout(Duration::from_secs(5), async {
        while call(poll.clone()).await.unwrap()["status"] == "running" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(call(poll.clone()).await.unwrap()["reply"]["done"], 7);
    let mut continuation = start();
    continuation["task_id"] = json!("r2");
    continuation["parent_task_id"] = json!("r1");
    assert_eq!(
        call(continuation.clone()).await.unwrap()["status"],
        "running"
    );
    call(json!({"op":"request_ack","task_id":"r1"}))
        .await
        .unwrap();
    continuation["task_id"] = json!("r3");
    assert!(call(continuation).await.is_err());
    assert_eq!(call(poll).await.unwrap()["status"], "missing");
}

#[tokio::test]
async fn timeout_notifies_bound_provider_without_fabricating_success() {
    let (kernel, api, cancelled) = setup().await;
    let p = PrincipalContext::local_desktop();
    let mut op = start();
    op["timeout_ms"] = json!(100);
    op["payload"]["sleep_ms"] = json!(5000);
    api.events_request(&p, HOST_TASK, op).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while cancelled.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(*cancelled.lock().unwrap(), vec![json!({"value":"cancel"})]);
    kernel.permissions().revoke_plugin_grants("demo.caller");
    assert!(api
        .events_request(&p, HOST_TASK, json!({"op":"request_poll","task_id":"r1"}))
        .await
        .is_err());
}
