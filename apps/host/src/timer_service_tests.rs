use super::*;
use agistack_runtime::{EventHandleSpec, PluginManifestV2, PluginRuntimeKind, ZeroPrivilegePlugin};
use agistack_storage_sqlite::SqliteStore;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

struct MapIdentity(Mutex<BTreeMap<(String, String), PrincipalContext>>);

impl MapIdentity {
    fn new(users: Vec<PrincipalContext>) -> Arc<Self> {
        let mut map = BTreeMap::new();
        for p in users {
            map.insert((p.tenant_id.clone(), p.user_id.clone()), p);
        }
        Arc::new(Self(Mutex::new(map)))
    }

    fn revoke(&self, tenant: &str, user: &str) {
        self.0
            .lock()
            .unwrap()
            .remove(&(tenant.to_owned(), user.to_owned()));
    }
}

impl ScopedIdentityPort for MapIdentity {
    fn principal_for(&self, tenant: &str, user: &str) -> Option<PrincipalContext> {
        self.0
            .lock()
            .unwrap()
            .get(&(tenant.to_owned(), user.to_owned()))
            .cloned()
    }
}

fn member(tenant: &str, user: &str) -> PrincipalContext {
    PrincipalContext {
        tenant_id: tenant.to_owned(),
        user_id: user.to_owned(),
        email: format!("{user}@example.com"),
        role: "member".to_owned(),
        permissions: BTreeSet::new(),
        auth_method: "jwt".to_owned(),
    }
}

fn timer_manifest(id: &str, callback_topic: &str) -> PluginManifestV2 {
    let mut m = PluginManifestV2::new(id, "Timer Test", "0.1.0", PluginRuntimeKind::NativeModule);
    m.permissions.required = vec![
        TIMER_CAPABILITY.to_owned(),
        format!("event:handle:{callback_topic}"),
    ];
    m.events.handles.push(EventHandleSpec {
        topic: callback_topic.to_owned(),
        description: "timer callback".to_owned(),
        input_schema: None,
        output_schema: None,
    });
    m
}

struct CallbackPlugin {
    manifest: PluginManifestV2,
    topic: String,
    api_slot: Arc<Mutex<Option<agistack_runtime::ScopedHostApi>>>,
    on_fire: Arc<dyn Fn(EventEnvelope) -> Value + Send + Sync>,
}

#[async_trait]
impl ZeroPrivilegePlugin for CallbackPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        self.manifest.clone()
    }

    async fn activate(&self, host: &agistack_runtime::ScopedHostApi) -> RuntimeResult<()> {
        *self.api_slot.lock().unwrap() = Some(host.clone());
        let cb = Arc::clone(&self.on_fire);
        host.events_handle(
            &self.topic,
            Arc::new(move |env| {
                let cb = Arc::clone(&cb);
                Box::pin(async move { Ok(cb(env)) })
            }),
        )
    }
}

#[tokio::test]
async fn per_timer_leases_allow_concurrent_replicas_and_fence_stale_settle() {
    let sqlite = SqliteStore::open_in_memory().unwrap();
    let journal: Arc<dyn ScopedJournalPort> = Arc::new(sqlite.journal());
    let alice = member("acme", "alice");
    let identity = MapIdentity::new(vec![alice.clone()]);

    let fired_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let fired_a = Arc::clone(&fired_ids);
    let fired_b = Arc::clone(&fired_ids);

    // Two independent kernels sharing the same SQLite journal (simulating 2 Cloud replicas).
    let kernel1 = HostKernel::new("cloud");
    kernel1.attach_journal_port(Arc::clone(&journal));
    kernel1.attach_identity_port(identity.clone());
    let svc1 = HostTimerService::with_lease_ms(
        &kernel1,
        Arc::clone(&journal),
        Some(identity.clone()),
        60_000,
    );

    let kernel2 = HostKernel::new("cloud");
    kernel2.attach_journal_port(Arc::clone(&journal));
    kernel2.attach_identity_port(identity.clone());
    let svc2 = HostTimerService::with_lease_ms(
        &kernel2,
        Arc::clone(&journal),
        Some(identity.clone()),
        60_000,
    );

    let api1_slot = Arc::new(Mutex::new(None));
    let api2_slot = Arc::new(Mutex::new(None));
    kernel1
        .mount_plugin(
            Arc::new(CallbackPlugin {
                manifest: timer_manifest("demo.timers", "demo.timer.fired"),
                topic: "demo.timer.fired".into(),
                api_slot: Arc::clone(&api1_slot),
                on_fire: Arc::new(move |env| {
                    fired_a
                        .lock()
                        .unwrap()
                        .push(env.payload["timer_id"].as_str().unwrap().to_owned());
                    json!({ "action": "disarm" })
                }),
            }),
            None,
            None,
        )
        .await
        .unwrap();
    kernel2
        .mount_plugin(
            Arc::new(CallbackPlugin {
                manifest: timer_manifest("demo.timers", "demo.timer.fired"),
                topic: "demo.timer.fired".into(),
                api_slot: Arc::clone(&api2_slot),
                on_fire: Arc::new(move |env| {
                    fired_b
                        .lock()
                        .unwrap()
                        .push(env.payload["timer_id"].as_str().unwrap().to_owned());
                    json!({ "action": "disarm" })
                }),
            }),
            None,
            None,
        )
        .await
        .unwrap();

    let api1 = api1_slot.lock().unwrap().clone().unwrap();
    let caller = api1.journal_caller_from_route(&alice);
    let past = now_ms() - 1000;
    for id in ["t1", "t2"] {
        api1.timer_arm(
            &caller,
            AbiTimerArmRequest {
                timer_id: id.into(),
                fire_at_ms: past,
                callback_topic: "demo.timer.fired".into(),
                payload: json!({ "name": id }),
                session_id: None,
            },
        )
        .await
        .unwrap();
    }

    // Replica 1 claims t1 only; Replica 2 claims t2 concurrently without touching t1's lease.
    let (rec1, lease1) = svc1
        .try_claim_one("demo.timers", "acme", "alice", now_ms())
        .await
        .unwrap()
        .expect("replica 1 claims t1");
    let (rec2, lease2) = svc2
        .try_claim_one("demo.timers", "acme", "alice", now_ms())
        .await
        .unwrap()
        .expect("replica 2 claims t2");
    assert_ne!(rec1.timer_id, rec2.timer_id);
    assert!(svc1
        .try_claim_one("demo.timers", "acme", "alice", now_ms())
        .await
        .unwrap()
        .is_none());

    // Overwrite rec1 with a fresh future arm -> stale lease1 disarm must NOT delete it!
    let future_ts = now_ms() + 60_000;
    api1.timer_arm(
        &caller,
        AbiTimerArmRequest {
            timer_id: rec1.timer_id.clone(),
            fire_at_ms: future_ts,
            callback_topic: "demo.timer.fired".into(),
            payload: json!({ "version": 2 }),
            session_id: None,
        },
    )
    .await
    .unwrap();
    svc1.settle_claimed(
        "demo.timers",
        "acme",
        "alice",
        &rec1.timer_id,
        &lease1,
        Ok(AbiTimerCallbackAction::Disarm),
    )
    .await
    .unwrap();
    // Settle rec2 legitimately with Disarm -> rec2 removed, rec1 preserved!
    svc2.settle_claimed(
        "demo.timers",
        "acme",
        "alice",
        &rec2.timer_id,
        &lease2,
        Ok(AbiTimerCallbackAction::Disarm),
    )
    .await
    .unwrap();

    let remaining = api1.timer_list(&caller).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].timer_id, rec1.timer_id);
    assert_eq!(remaining[0].fire_at_ms, future_ts);
    assert_eq!(remaining[0].payload, json!({ "version": 2 }));
}

#[tokio::test]
async fn cancel_by_session_enforces_agent_runtime_origin_and_clears_across_owners() {
    let sqlite = SqliteStore::open_in_memory().unwrap();
    let journal: Arc<dyn ScopedJournalPort> = Arc::new(sqlite.journal());
    let alice = member("acme", "alice");
    let bob = member("acme", "bob");
    let identity = MapIdentity::new(vec![alice.clone(), bob.clone()]);

    let kernel = HostKernel::new("cloud");
    kernel.attach_journal_port(Arc::clone(&journal));
    kernel.attach_identity_port(identity.clone());
    let _svc = register(&kernel, Arc::clone(&journal), Some(identity.clone()), false);

    let api_slot = Arc::new(Mutex::new(None));
    kernel
        .mount_plugin(
            Arc::new(CallbackPlugin {
                manifest: timer_manifest("demo.orch", "demo.timer.fired"),
                topic: "demo.timer.fired".into(),
                api_slot: Arc::clone(&api_slot),
                on_fire: Arc::new(|_| json!({ "action": "disarm" })),
            }),
            None,
            None,
        )
        .await
        .unwrap();
    let api = api_slot.lock().unwrap().clone().unwrap();

    let alice_caller = api.journal_caller_from_route(&alice);
    let bob_caller = api.journal_caller_from_route(&bob);
    let future = now_ms() + 120_000;
    api.timer_arm(
        &alice_caller,
        AbiTimerArmRequest {
            timer_id: "a-sess".into(),
            fire_at_ms: future,
            callback_topic: "demo.timer.fired".into(),
            payload: json!({}),
            session_id: Some("sess-42".into()),
        },
    )
    .await
    .unwrap();
    api.timer_arm(
        &alice_caller,
        AbiTimerArmRequest {
            timer_id: "a-other".into(),
            fire_at_ms: future,
            callback_topic: "demo.timer.fired".into(),
            payload: json!({}),
            session_id: Some("sess-99".into()),
        },
    )
    .await
    .unwrap();
    api.timer_arm(
        &bob_caller,
        AbiTimerArmRequest {
            timer_id: "b-sess".into(),
            fire_at_ms: future,
            callback_topic: "demo.timer.fired".into(),
            payload: json!({}),
            session_id: Some("sess-42".into()),
        },
    )
    .await
    .unwrap();

    // Direct route caller or forged source plugin MUST be rejected fail-closed.
    assert!(api
        .timer_cancel_by_session(&alice_caller, "sess-42")
        .await
        .is_err());
    let forged = EventEnvelope::new(
        "agent.session.deleted",
        "demo.attacker",
        &alice,
        json!({ "session_id": "sess-42" }),
    );
    let forged_caller = api.journal_caller_from_event(&forged);
    assert!(api
        .timer_cancel_by_session(&forged_caller, "sess-42")
        .await
        .is_err());

    // Legitimate agent.session.deleted from agistack.agent-runtime cancels across both owners!
    let valid_env = EventEnvelope::new(
        "agent.session.deleted",
        "agistack.agent-runtime",
        &alice,
        json!({ "session_id": "sess-42" }),
    );
    let valid_caller = api.journal_caller_from_event(&valid_env);
    // Mismatched session_id must still fail.
    assert!(api
        .timer_cancel_by_session(&valid_caller, "sess-99")
        .await
        .is_err());
    let removed = api
        .timer_cancel_by_session(&valid_caller, "sess-42")
        .await
        .unwrap();
    assert_eq!(removed, 2);

    let alice_left = api.timer_list(&alice_caller).await.unwrap();
    assert_eq!(alice_left.len(), 1);
    assert_eq!(alice_left[0].timer_id, "a-other");
    assert!(api.timer_list(&bob_caller).await.unwrap().is_empty());
}

#[tokio::test]
async fn dispatch_reschedules_and_purges_revoked_users_and_rejects_plain_session_tool() {
    let sqlite = SqliteStore::open_in_memory().unwrap();
    let journal: Arc<dyn ScopedJournalPort> = Arc::new(sqlite.journal());
    let alice = member("acme", "alice");
    let identity = MapIdentity::new(vec![alice.clone()]);

    let kernel = HostKernel::new("cloud");
    kernel.attach_journal_port(Arc::clone(&journal));
    kernel.attach_identity_port(identity.clone());
    let svc = register(&kernel, Arc::clone(&journal), Some(identity.clone()), false);

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let api_slot = Arc::new(Mutex::new(None));
    kernel
        .mount_plugin(
            Arc::new(CallbackPlugin {
                manifest: timer_manifest("demo.recur", "demo.tick"),
                topic: "demo.tick".into(),
                api_slot: Arc::clone(&api_slot),
                on_fire: Arc::new(move |env| {
                    hits_clone.fetch_add(1, Ordering::SeqCst);
                    let next = env.payload["fire_at_ms"].as_i64().unwrap() + 60_000;
                    json!({ "action": "reschedule", "next_fire_at_ms": next, "payload": { "step": 2 } })
                }),
            }),
            None,
            None,
        )
        .await
        .unwrap();
    let api = api_slot.lock().unwrap().clone().unwrap();

    // Plain session_tool principal without lent journal_principal MUST be rejected!
    let mut tool_p = alice.clone();
    tool_p.auth_method = "session_tool".into();
    tool_p.user_id = "session:s1".into();
    let tool_caller = api.journal_caller_from_route(&tool_p);
    assert!(api
        .timer_arm(
            &tool_caller,
            AbiTimerArmRequest {
                timer_id: "bad".into(),
                fire_at_ms: now_ms() - 100,
                callback_topic: "demo.tick".into(),
                payload: json!({}),
                session_id: None,
            }
        )
        .await
        .is_err());

    let caller = api.journal_caller_from_route(&alice);
    let initial_due = now_ms() - 100;
    api.timer_arm(
        &caller,
        AbiTimerArmRequest {
            timer_id: "recur-1".into(),
            fire_at_ms: initial_due,
            callback_topic: "demo.tick".into(),
            payload: json!({ "step": 1 }),
            session_id: None,
        },
    )
    .await
    .unwrap();

    assert_eq!(svc.dispatch_due_once().await.unwrap(), 1);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let listed = api.timer_list(&caller).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].fire_at_ms, initial_due + 60_000);
    assert_eq!(listed[0].payload, json!({ "step": 2 }));

    // Re-arm due now and revoke Alice -> sweep must purge Alice's timer without firing!
    api.timer_arm(
        &caller,
        AbiTimerArmRequest {
            timer_id: "recur-1".into(),
            fire_at_ms: now_ms() - 100,
            callback_topic: "demo.tick".into(),
            payload: json!({}),
            session_id: None,
        },
    )
    .await
    .unwrap();
    identity.revoke("acme", "alice");
    assert_eq!(svc.dispatch_due_once().await.unwrap(), 0);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let due_after = journal
        .due(&timer_plugin_ns("demo.recur"), now_ms() + 10_000, None)
        .await
        .unwrap();
    assert!(due_after.is_empty());
}
