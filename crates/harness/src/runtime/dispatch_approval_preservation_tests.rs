#[path = "dispatch_approval_preservation_fixtures.rs"]
mod fixtures;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agistack_adapters_mem::InMemorySessionPersistence;
use agistack_core::agent::projections::fold_session_inbox;
use agistack_core::agent::session::{
    InboxTarget, MessageSource, QueuedInput, SessionEventPayload as Event, SessionPersistencePort,
    TurnEndReason,
};
use agistack_runtime::HostEventBus;
use serde_json::json;
use tokio::sync::{mpsc, Mutex};

use super::TurnFailureClass::OutcomeUnknown;
use crate::runtime::approval_broker::without_inline_approval;
use crate::runtime::approval_broker::ApprovalDecision::{Answer, ApproveOnce};
use crate::runtime::checkpoint::ResumeCheckpoint;
use crate::session_actor::HarnessRuntime;
use fixtures::*;

#[tokio::test]
async fn a1_rejected_input_preserves_all_approval_carriers_and_grants() {
    let (store, calls) = (
        Arc::new(InMemorySessionPersistence::new()),
        Arc::new(AtomicUsize::new(0)),
    );
    let (ready, bus) = (Arc::new(AtomicBool::new(false)), HostEventBus::new());
    let rt = mk_stream_rt(&store, &calls, &ready, Some(bus.clone()));
    let (ledger, sid) = (&rt.approvals, "s-stage0-a1");
    let hdr_ms = mk_session_ms(&rt, &store, sid, "tenant-a").await;
    let ts = now_ms();
    seed_awaiting_human(&store, sid, ts as u64).await;
    let hydrated = rt.hydrate_pending_approvals(sid).await;
    assert_eq!(hydrated.len(), 1);
    let durable_expected = hydrated[0].clone();

    let mem_expected = mk_appr(sid, "call-mem-ask", "ask_user", ts);
    ledger.record_pending(mem_expected.clone());
    ledger.mark_inline_broker_attached();
    let staged = mk_appr(sid, "call-staged", "tool_approval", ts + 1);
    ledger.stage_pending(staged.clone());
    let waiter_expected = mk_appr(sid, "call-waiter", "tool_approval", ts + 2);
    ledger.record_pending(waiter_expected.clone());
    let mut waiter_rx = ledger.register_waiter(sid, "call-waiter", "tenant-a", "shell_exec");
    ledger.grant_session_tool(sid, "read_file");
    ledger.grant_once_fingerprint(sid, "write_file", r#"{"path":"a.txt"}"#);

    let before = store.load_events(sid).await.unwrap();
    let ordinary = |attempt, msg| {
        let fence = mk_fence(attempt, msg, hdr_ms);
        send_req(sid, "tenant-a", "hi", &[], Some(fence))
    };
    let err = rejected(&rt, ordinary("att-model", "msg-rejected-model")).await;
    assert_pre_exec(err, "MODEL_UNAVAILABLE");

    let other = || ordinary("other", "msg-other");
    let mut injected = other();
    injected.source = MessageSource::injected("hitl_resolution|answer|test");
    let mut child = other();
    child.source = MessageSource::AgentMessage {
        sender_session_id: "parent".into(),
    };
    let mut follow = other();
    follow.operation.as_mut().unwrap().follow_up = Some(&FOLLOW_UP);
    let mut answer = other();
    answer.operation.as_mut().unwrap().answer_only = true;
    let mut idle = other();
    idle.enqueue_user_prompt = false;
    let mut missing = other();
    missing.operation.as_mut().unwrap().operation_attempt = None;
    for req in [injected, child, follow, answer, idle, missing] {
        assert_unknown(rejected(&rt, req).await, "MODEL_UNAVAILABLE");
    }
    let unattended = without_inline_approval(rejected(&rt, other())).await;
    assert_unknown(unattended, "MODEL_UNAVAILABLE");
    let mut stale = other();
    stale.operation.as_mut().unwrap().authorized = &|| false;
    assert_unknown(rejected(&rt, stale).await, "stale agent operation");

    let guard = bus
        .begin_replacement(&[agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID.into()])
        .unwrap();
    let err = rejected(&rt, ordinary("att-plugin", "msg-plugin")).await;
    assert_pre_exec(err, "PLUGIN_UPDATING");
    let unattended = without_inline_approval(rejected(&rt, other())).await;
    assert_unknown(unattended, "PLUGIN_UPDATING");
    guard.finish(true);

    ready.store(true, Ordering::SeqCst);
    // A journaled send still rejects an echo-only model at admission.
    let err = rejected(&rt, ordinary("att-echo", "msg-echo")).await;
    assert_pre_exec(err, "MODEL_UNAVAILABLE");
    let atts = ["att-missing".into()];
    let attachment = send_req(sid, "tenant-a", "att", &atts, None);
    assert_unknown(
        rejected(&rt, attachment).await,
        "synthetic attachment read error",
    );
    let mut wakeup = send_req(sid, "tenant-a", "", &[], None);
    wakeup.enqueue_user_prompt = false;
    assert_unknown(rejected(&rt, wakeup).await, "SUPERVISOR_DECISION_REQUIRED");

    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!ledger.allows_resume(sid));
    let pending = ledger.list_pending(sid);
    assert_eq!(pending.len(), 3);
    assert!(pending.contains(&durable_expected));
    assert!(pending.contains(&mem_expected));
    assert!(pending.contains(&waiter_expected));
    let cp_check = |id: &str| ledger.call_presence(sid, id);
    assert_eq!(cp_check("call-durable"), (false, false, true));
    assert_eq!(cp_check("call-mem-ask"), (false, false, true));
    assert_eq!(cp_check("call-staged"), (false, true, false));
    assert_eq!(cp_check("call-waiter"), (true, false, true));

    // Resume remains fail-closed while approvals are pending.
    let cp = ResumeCheckpoint {
        intervention: None,
        parent_message: "seed-msg-1",
        tail: before.len() as u64,
        turn: 1,
        step: 1,
        revision: 1,
        upgrade: None,
    };
    let rfence = mk_fence("att-resume", "msg-resume-blocked", hdr_ms);
    let rerr = rt
        .resume_operation_for_tenant(sid, "tenant-a", None, rfence, cp)
        .await
        .unwrap_err();
    assert!(rerr.to_string().contains("approval pending at checkpoint"));

    assert_eq!(store.load_events(sid).await.unwrap(), before);
    assert_staged(&rt, &staged);

    // Grants untouched; exact (tenant, call_id, created_at_ms) resolution still succeeds.
    assert!(ledger.is_granted_and_consume(sid, "read_file", &json!({})));
    assert!(ledger.is_granted_and_consume(sid, "write_file", &json!({"path": "a.txt"})));
    assert!(ledger
        .resolve_waiter_at(
            sid,
            Some("tenant-a"),
            "call-waiter",
            ApproveOnce,
            Some(waiter_expected.created_at_ms),
        )
        .unwrap());
    assert_eq!(waiter_rx.try_recv().unwrap(), ApproveOnce);

    let res = rt
        .resolve_approval_for_tenant(
            sid,
            "tenant-a",
            "call-mem-ask",
            Answer { text: "yes".into() },
        )
        .await
        .unwrap();
    assert_eq!(res.reason, TurnEndReason::Completed);
    assert!(ledger.list_pending(sid).contains(&durable_expected));
}

#[tokio::test]
async fn a2_no_resurrection_or_ttl_extension() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let rt = mk_mem_rt(&store, &calls, 1_000)
        .with_model_stream(|| None)
        .into_arc();

    let ledger = &rt.approvals;
    let sid_exp = "s-expired";
    mk_session(&rt, sid_exp, "t1").await;
    let ts = now_ms();
    let old_ms = ts - 10_000;
    ledger.record_pending(mk_appr(sid_exp, "call-pruned", "tool_approval", old_ms));
    assert_eq!(ledger.prune_expired_pending(ts, 1_000), 1);
    assert_unknown(send_err(&rt, sid_exp, "t1", "x").await, "MODEL_UNAVAILABLE");
    assert!(ledger.list_pending(sid_exp).is_empty());

    // A rejected turn must not extend the original TTL.
    let expired = mk_appr(sid_exp, "call-old", "tool_approval", old_ms);
    ledger.record_pending(expired.clone());
    let err = send_err(&rt, sid_exp, "t1", "x2").await;
    assert_unknown(err, "MODEL_UNAVAILABLE");
    assert_eq!(ledger.list_pending(sid_exp), vec![expired]);
    let rerr = rt
        .resolve_approval_for_tenant(sid_exp, "t1", "call-old", ApproveOnce)
        .await
        .unwrap_err();
    assert!(rerr.to_string().contains("has expired"));

    let sid_c = "s-cancelled";
    mk_session(&rt, sid_c, "t1").await;
    ledger.record_pending(mk_appr(sid_c, "call-c", "tool_approval", ts));
    let _rx = ledger.register_waiter(sid_c, "call-c", "t1", "shell_exec");
    assert_eq!(ledger.cancel_session_waiters(sid_c), 1);
    assert_unknown(send_err(&rt, sid_c, "t1", "x3").await, "MODEL_UNAVAILABLE");
    assert!(ledger.list_pending(sid_c).is_empty());
    assert!(ledger.allows_resume(sid_c));

    let sid_d = "s-deleted";
    mk_session(&rt, sid_d, "t1").await;
    ledger.record_pending(mk_appr(sid_d, "call-d", "tool_approval", ts));
    ledger.grant_session_tool(sid_d, "shell_exec");
    rt.delete_session_for_tenant(sid_d, "t1").await.unwrap();
    let deleted = send_err(&rt, sid_d, "t1", "after-del").await;
    assert_eq!(deleted.1, OutcomeUnknown);
    assert!(ledger.list_pending(sid_d).is_empty());
    assert!(!ledger.is_granted_and_consume(sid_d, "shell_exec", &json!({})));
}

#[tokio::test]
async fn a3_policy_precedes_load_and_uncertain_failures_stay_unknown() {
    let store = Arc::new(FailMetaPersistence {
        inner: Arc::new(InMemorySessionPersistence::new()),
        fail_meta: AtomicBool::new(true),
        probe: Default::default(),
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let mut presets = crate::preset::PresetCatalog::default();
    let mut preset = crate::preset::AgentPreset::fallback_default();
    preset.can_spawn = false;
    preset.max_spawn_depth = 1;
    presets.insert(preset);
    let rt = HarnessRuntime::new(
        base_cfg(60_000),
        store.clone(),
        Arc::new(CountingModel(Arc::clone(&calls), true)),
    )
    .with_presets(Arc::new(presets))
    .into_arc();

    let sid = "s-phase2-unknown";
    mk_session(&rt, sid, "t1").await;
    let expected = mk_appr(sid, "call-p2", "tool_approval", now_ms());
    rt.approvals.record_pending(expected.clone());

    // The write commits, then the fixture returns an error before model execution.
    let slot = rt.actors.slot_for(sid).await;
    let created = store.read_header(sid).await.unwrap().unwrap().created_at_ms;
    let req = |id| send_req(sid, "t1", "hello", &[], Some(mk_fence(id, id, created)));
    let mut follow = req("follow");
    follow.operation.as_mut().unwrap().follow_up = Some(&FOLLOW_UP);
    assert_unknown(rejected(&rt, follow).await, "STALE_FOLLOW_UP");
    *store.probe.lock().unwrap() = Some(slot.clone());
    let err = rejected(&rt, req("before-model")).await;
    assert!(store.probe.lock().unwrap().is_none());
    assert!(slot.active_spawn_policy.lock().unwrap().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_unknown(err, "synthetic metadata error");
    let header = store.read_header(sid).await.unwrap().unwrap();
    assert_eq!(header.title.as_deref(), Some("hello"));
    assert_eq!(rt.approvals.list_pending(sid), vec![expected]);

    store.fail_meta.store(false, Ordering::SeqCst);
    assert_unknown(rejected(&rt, req("in-driver")).await, "MODEL_UNAVAILABLE");
    assert!(rt.approvals.list_pending(sid).is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a4_independent_queue_commits_and_delivers_once_after_rejection() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let (calls, ready) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let rt = mk_stream_rt(&store, &calls, &ready, None);
    let q_msg = |id: &str, body: &str| QueuedInput {
        message_id: id.into(),
        content: text(body),
        source: MessageSource::User,
    };
    let sid = "s-queue-nonfreeze";
    mk_session(&rt, sid, "t1").await;
    let created = store.read_header(sid).await.unwrap().unwrap().created_at_ms;
    let expected = mk_appr(sid, "call-q", "tool_approval", now_ms());
    rt.approvals.record_pending(expected.clone());
    let slot = rt.actors.slot_for(sid).await;
    let queued = q_msg("legit-queued-msg", "queued note");
    let seq = slot
        .inbox
        .push(InboxTarget::NextTurn, queued.clone(), Some("t1".into()));
    let fence = mk_fence("att-rej", "rejected-send-msg", created);
    assert_pre_exec(
        rejected(&rt, send_req(sid, "t1", "rejected", &[], Some(fence))).await,
        "MODEL_UNAVAILABLE",
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(rt.approvals.list_pending(sid), vec![expected]);
    assert!(slot
        .inbox
        .is_seq_committed_for_lane("t1", InboxTarget::NextTurn, seq));
    let log = rt.load_session(sid).await.unwrap();
    assert_eq!(
        fold_session_inbox(&log).unwrap().next_turn,
        std::slice::from_ref(&queued)
    );
    assert!(!log.events().iter().any(|e| matches!(
        e.payload,
        Event::TurnStart { .. } | Event::UserMessage { .. }
    )));

    ready.store(true, Ordering::SeqCst);
    let ok = rt
        .send_message_with_attachments_for_tenant(sid, "t1", "admitted", None, &[])
        .await
        .unwrap();
    assert_eq!(ok.reason, TurnEndReason::Completed);
    assert!(rt.approvals.list_pending(sid).is_empty() && rt.approvals.allows_resume(sid));
    // Each turn claims one ordinary input. Finish the second without another enqueue.
    let mut drain = send_req(sid, "t1", "", &[], None);
    drain.enqueue_user_prompt = false;
    rt.send_message_at_depth(drain).await.unwrap();
    let log = rt.load_session(sid).await.unwrap();
    assert_eq!(fold_session_inbox(&log).unwrap(), Default::default());
    let (mut inserted, mut delivered) = (vec![], vec![]);
    for event in log.events() {
        match &event.payload {
            Event::InboxSpliced {
                inserted: batch, ..
            } => inserted.extend(batch.iter().cloned()),
            Event::UserMessage {
                message_id,
                source,
                content,
            } => delivered.push(QueuedInput {
                message_id: message_id.clone(),
                source: source.clone(),
                content: content.clone(),
            }),
            Event::PluginCustom { event_type, .. } => assert_ne!(event_type, "operation.bound.v1"),
            _ => {}
        }
    }
    assert_eq!((calls.load(Ordering::SeqCst), delivered.len()), (2, 2));
    assert_eq!(inserted, delivered);
    assert_eq!(delivered[0], queued);
    assert_ne!(delivered[1].message_id, "rejected-send-msg");
    assert_eq!(
        (&delivered[1].source, &delivered[1].content),
        (&MessageSource::User, &text("admitted"))
    );

    // NextStep steer queued during a pre-execution rejection must commit durably without spawning
    // an idle wakeup turn that clears preserved pending approvals.
    let sid_step = "s-queue-nextstep";
    let created_step = mk_session_ms(&rt, &store, sid_step, "t1").await;
    let step_appr = mk_appr(sid_step, "call-step", "tool_approval", now_ms());
    rt.approvals.record_pending(step_appr.clone());
    let step_slot = rt.actors.slot_for(sid_step).await;
    let step_input = q_msg("legit-nextstep-msg", "steer note");
    let step_seq =
        step_slot
            .inbox
            .push(InboxTarget::NextStep, step_input.clone(), Some("t1".into()));
    let sf = mk_fence("att-step", "rej-step-msg", created_step);
    assert_pre_exec(
        rejected(&rt, send_req(sid_step, "t1", "rej-step", &[], Some(sf))).await,
        "MODEL_UNAVAILABLE",
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(rt.approvals.list_pending(sid_step), vec![step_appr]);
    assert!(step_slot
        .inbox
        .is_seq_committed_for_lane("t1", InboxTarget::NextStep, step_seq));
    assert_eq!(
        fold_session_inbox(&rt.load_session(sid_step).await.unwrap())
            .unwrap()
            .next_step,
        vec![step_input]
    );
}

#[tokio::test]
async fn a5_resolver_waits_without_deadlock_across_rejection() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let (release_tx, release_rx) = mpsc::unbounded_channel();
    let lease = Arc::new(BarrierDenyLease {
        entered_tx,
        release_rx: Mutex::new(release_rx),
    });
    let rt = mk_mem_rt(&store, &calls, 60_000)
        .with_session_leases(lease)
        .into_arc();
    let sid = "s-concurrent-resolve";
    let created = mk_session_ms(&rt, &store, sid, "t1").await;
    let pending = mk_appr(sid, "call-race", "ask_user", now_ms());
    rt.approvals.record_pending(pending.clone());
    let busy = "currently leased by another writer";
    tokio::time::timeout(Duration::from_secs(3), async {
        let req = send_req(
            sid,
            "t1",
            "contended",
            &[],
            Some(mk_fence("att", "msg", created)),
        );
        let mut send = Box::pin(rejected(&rt, req));
        assert!(futures::poll!(&mut send).is_pending());
        entered_rx.recv().await.unwrap();
        let (waiting, blocked) = tokio::sync::oneshot::channel();
        let resolver = rt.clone();
        let task = tokio::spawn(async move {
            let answer = Answer { text: "ok".into() };
            let mut future =
                Box::pin(resolver.resolve_approval_for_tenant(sid, "t1", "call-race", answer));
            assert!(futures::poll!(&mut future).is_pending());
            waiting.send(()).unwrap();
            future.await
        });
        blocked.await.unwrap();
        assert_eq!(rt.approvals.list_pending(sid), [pending]);
        release_tx.send(()).unwrap();
        assert_unknown(send.await, busy);
        entered_rx.recv().await.unwrap();
        release_tx.send(()).unwrap();
        assert!(task.await.unwrap().unwrap_err().to_string().contains(busy));
    })
    .await
    .expect("send and resolver must both finish");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a6_cross_tenant_send_and_resolution_fail_closed() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let rt = mk_mem_rt(&store, &calls, 60_000).into_arc();
    let (ledger, sid, ts) = (&rt.approvals, "s-tenant-iso", now_ms());
    mk_session(&rt, sid, "tenant-a").await;
    let pending_a = mk_appr(sid, "call-a-pending", "tool_approval", ts);
    ledger.record_pending(pending_a.clone());
    ledger.mark_inline_broker_attached();
    let staged = mk_appr(sid, "call-a-staged", "tool_approval", ts + 1);
    ledger.stage_pending(staged.clone());
    let _rx = ledger.register_waiter(sid, "call-a-pending", "tenant-a", "shell_exec");
    ledger.grant_session_tool(sid, "read_file");

    assert_unknown(
        send_err(&rt, sid, "tenant-b", "intrude").await,
        "tenant ownership changed",
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let err = rt
        .resolve_approval_for_tenant(sid, "tenant-b", "call-a-pending", ApproveOnce)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("tenant ownership changed"));
    assert!(!ledger.allows_resume(sid));
    assert_eq!(ledger.list_pending(sid), vec![pending_a]);
    assert_eq!(
        ledger.call_presence(sid, "call-a-pending"),
        (true, false, true)
    );
    assert_staged(&rt, &staged);
    assert!(ledger.is_granted_and_consume(sid, "read_file", &json!({})));
}

#[tokio::test]
async fn parked_approval_consumes_one_grant_even_when_the_direct_call_fails() {
    use agistack_core::agent::session::ContentBlock;
    use agistack_runtime::{EffectStack, RuntimeError};

    let bus = HostEventBus::new();
    let effects = EffectStack::new();
    bus.intercept(
        "tools.catalog",
        10,
        Arc::new(|mut env, next| {
            Box::pin(async move {
                env.payload["tools"] = json!([{"plugin_id":"manager","name":"plugin_manager"}]);
                next(env).await
            })
        }),
        &effects,
    );
    let invoked = Arc::new(AtomicUsize::new(0));
    let counter = invoked.clone();
    bus.handle(
        "manager",
        "tools.invoke.plugin_manager",
        Arc::new(move |env| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if env.payload["arguments"]["fail"] == true {
                    Err(RuntimeError::Other("manager timed out".into()))
                } else {
                    Ok(json!({"output":"manager succeeded"}))
                }
            })
        }),
        &effects,
    )
    .unwrap();
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let rt = mk_mem_rt(&store, &calls, 60_000)
        .with_event_bus(bus)
        .into_arc();
    for (sid, fail, available) in [
        ("failure", true, true),
        ("success", false, true),
        ("fallback", false, false),
    ] {
        mk_session(&rt, sid, "tenant-a").await;
        let mut pending = mk_appr(sid, "call", "tool_approval", now_ms());
        let tool = if available { "plugin_manager" } else { "other" };
        let args = json!({"fail":fail});
        pending.tool_name = tool.into();
        pending.raw_arguments = args.to_string();
        rt.approvals.record_pending(pending);
        let res = rt
            .resolve_approval_for_tenant(sid, "tenant-a", "call", ApproveOnce)
            .await
            .unwrap();
        assert_eq!(res.reason, TurnEndReason::Completed);
        assert_eq!(
            rt.approvals.is_granted_and_consume(sid, tool, &args),
            !available
        );
        assert!(!rt.approvals.is_granted_and_consume(sid, tool, &args));
        let events = store.load_events(sid).await.unwrap();
        let text = events
            .iter()
            .find_map(|ev| match &ev.payload {
                Event::UserMessage { content, .. } => match content.first() {
                    Some(ContentBlock::Text { text }) => Some(text.as_str()),
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        if fail {
            assert!(
                text.contains("manager timed out") && !text.contains("Executed"),
                "{text}"
            );
        } else if available {
            assert!(text.contains("manager succeeded"), "{text}");
        }
    }
    assert_eq!(invoked.load(Ordering::SeqCst), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    effects.dispose().await;
}
