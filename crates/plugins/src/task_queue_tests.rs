use super::*;
use tokio::sync::Notify;

#[tokio::test]
async fn serialized_fifo_queue_prevents_duplicates_and_tracks_progress() {
    let q = PluginTaskQueue::new();
    let t1 = q
        .enqueue(
            PluginTaskKind::Install,
            "plug-a",
            "plug-a",
            |ctx| async move {
                ctx.report(40, "verifying", Some("checked manifest".into()));
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                ctx.report(85, "mounting", Some("hot-mounted".into()));
                Ok(TaskCompletion {
                    needs_restart: false,
                    needs_reload: true,
                    summary_line: Some("completed".into()),
                })
            },
        )
        .unwrap();

    // Duplicate active target is rejected while t1 is running/pending.
    assert!(q
        .enqueue(PluginTaskKind::Update, "plug-a", "plug-a", |_| async {
            Ok(TaskCompletion::default())
        })
        .is_err());

    let settled = q.wait_for(&t1.id, 2_000).await.unwrap();
    assert_eq!(settled.status, PluginTaskStatus::Done);
    assert_eq!(settled.progress, 100);
    assert!(!settled.needs_restart);
    assert!(settled.needs_reload);
    assert!(settled.lines.iter().any(|l| l.contains("hot-mounted")));
}

#[tokio::test]
async fn more_than_100_queued_tasks_all_complete_without_deadlock_and_history_is_capped() {
    let q = PluginTaskQueue::new();
    let started = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let order = Arc::new(Mutex::new(Vec::<usize>::new()));

    let started_clone = Arc::clone(&started);
    let gate_clone = Arc::clone(&gate);
    let order_clone = Arc::clone(&order);
    let first = q
        .enqueue(
            PluginTaskKind::Install,
            "plug-0",
            "plug-0",
            move |_| async move {
                started_clone.notify_one();
                gate_clone.notified().await;
                order_clone.lock().unwrap().push(0);
                Ok(TaskCompletion::default())
            },
        )
        .unwrap();
    started.notified().await;

    let mut ids = vec![first.id.clone()];
    for i in 1..=120usize {
        let order_i = Arc::clone(&order);
        let snap = q
            .enqueue(
                PluginTaskKind::Install,
                format!("plug-{i}"),
                format!("plug-{i}"),
                move |_| async move {
                    order_i.lock().unwrap().push(i);
                    Ok(TaskCompletion::default())
                },
            )
            .unwrap();
        ids.push(snap.id);
    }

    // All 121 active tasks are retained without truncation.
    assert_eq!(q.list().len(), 121);
    assert!(q.get(&ids[0]).is_some());
    assert!(q.get(&ids[120]).is_some());

    gate.notify_one();

    let last = q.wait_for(&ids[120], 5_000).await.unwrap();
    assert_eq!(last.status, PluginTaskStatus::Done);

    let recorded = order.lock().unwrap().clone();
    assert_eq!(recorded, (0..=120).collect::<Vec<_>>());
    assert_eq!(q.list().len(), MAX_TASK_HISTORY);
    assert!(
        q.list().iter().all(|t| t.status == PluginTaskStatus::Done),
        "no active task should remain after draining"
    );
}

#[tokio::test]
async fn worker_panic_marks_task_failed_and_respawns_for_remaining_jobs() {
    let q = PluginTaskQueue::new();
    let gate = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());

    let gate_c = Arc::clone(&gate);
    let started_c = Arc::clone(&started);
    let t1 = q
        .enqueue(
            PluginTaskKind::Install,
            "plug-panic",
            "spec",
            move |_| async move {
                started_c.notify_one();
                gate_c.notified().await;
                panic!("simulated plugin task panic");
            },
        )
        .unwrap();
    started.notified().await;

    let t2 = q
        .enqueue(PluginTaskKind::Install, "plug-after", "spec", |_| async {
            Ok(TaskCompletion::default())
        })
        .unwrap();

    gate.notify_one();

    let s1 = q.wait_for(&t1.id, 3_000).await.unwrap();
    assert_eq!(s1.status, PluginTaskStatus::Failed);
    assert!(s1.error.as_deref().is_some_and(|e| e.contains("panicked")));

    let s2 = q.wait_for(&t2.id, 3_000).await.unwrap();
    assert_eq!(s2.status, PluginTaskStatus::Done);

    // Enqueueing the panicked plugin again must NOT be blocked by a phantom active task.
    let t3 = q
        .enqueue(PluginTaskKind::Update, "plug-panic", "spec", |_| async {
            Ok(TaskCompletion::default())
        })
        .unwrap();
    let s3 = q.wait_for(&t3.id, 3_000).await.unwrap();
    assert_eq!(s3.status, PluginTaskStatus::Done);
}

#[tokio::test]
async fn worker_panic_with_empty_queue_resets_worker_running_for_future_enqueue() {
    let q = PluginTaskQueue::new();
    let t1 = q
        .enqueue(
            PluginTaskKind::Install,
            "plug-solo-panic",
            "spec",
            |_| async {
                panic!("solo worker panic");
            },
        )
        .unwrap();

    let s1 = q.wait_for(&t1.id, 3_000).await.unwrap();
    assert_eq!(s1.status, PluginTaskStatus::Failed);

    let t2 = q
        .enqueue(PluginTaskKind::Install, "plug-next", "spec", |_| async {
            Ok(TaskCompletion::default())
        })
        .unwrap();
    let s2 = q.wait_for(&t2.id, 3_000).await.unwrap();
    assert_eq!(s2.status, PluginTaskStatus::Done);
}

#[tokio::test]
async fn cancel_pending_task_moves_to_history_and_does_not_stall_subsequent_jobs() {
    let q = PluginTaskQueue::new();
    let started = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());

    let started_c = Arc::clone(&started);
    let gate_c = Arc::clone(&gate);
    let t1 = q
        .enqueue(
            PluginTaskKind::Install,
            "plug-1",
            "spec",
            move |_| async move {
                started_c.notify_one();
                gate_c.notified().await;
                Ok(TaskCompletion::default())
            },
        )
        .unwrap();
    started.notified().await;

    let t2 = q
        .enqueue(PluginTaskKind::Install, "plug-2", "spec", |_| async {
            Ok(TaskCompletion::default())
        })
        .unwrap();
    let t3 = q
        .enqueue(PluginTaskKind::Install, "plug-3", "spec", |_| async {
            Ok(TaskCompletion::default())
        })
        .unwrap();

    let cancelled = q.cancel(&t2.id).unwrap();
    assert_eq!(cancelled.status, PluginTaskStatus::Cancelled);

    gate.notify_one();

    let s1 = q.wait_for(&t1.id, 3_000).await.unwrap();
    let s3 = q.wait_for(&t3.id, 3_000).await.unwrap();
    assert_eq!(s1.status, PluginTaskStatus::Done);
    assert_eq!(s3.status, PluginTaskStatus::Done);
    assert_eq!(q.get(&t2.id).unwrap().status, PluginTaskStatus::Cancelled);
}

#[test]
fn runtime_shutdown_with_in_flight_and_pending_jobs_never_wedges_worker() {
    let q = PluginTaskQueue::new();
    let started = Arc::new(Notify::new());
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    // Runtime 1: start an in-flight job (`drop-1`) and queue a pending job (`drop-2`),
    // then shut down the runtime forcefully while `drop-1` is parked on `.await`.
    let rt1 = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (t1, t2) = rt1.block_on(async {
        let started_c = Arc::clone(&started);
        let t1 = q
            .enqueue(
                PluginTaskKind::Install,
                "drop-1",
                "spec",
                move |_| async move {
                    started_c.notify_one();
                    std::future::pending::<Result<TaskCompletion, String>>().await
                },
            )
            .unwrap();
        started.notified().await;

        let order_2 = Arc::clone(&order);
        let t2 = q
            .enqueue(
                PluginTaskKind::Install,
                "drop-2",
                "spec",
                move |_| async move {
                    order_2.lock().unwrap().push("drop-2");
                    Ok(TaskCompletion::default())
                },
            )
            .unwrap();
        (t1, t2)
    });

    // Shutting down runtime 1 drops the in-flight worker future (and any unpolled respawn)
    // cleanly without panicking, stack-overflowing, or leaving `worker_running` wedged.
    rt1.shutdown_timeout(std::time::Duration::from_millis(200));

    let s1 = q.get(&t1.id).expect("drop-1 must remain in history");
    assert_eq!(s1.status, PluginTaskStatus::Failed);
    assert!(s1.error.as_deref().is_some_and(|e| e.contains("aborted")));
    assert!(
        !q.inner.state.lock().unwrap().worker_running,
        "worker_running must be reset to false after unpolled shutdown drop"
    );

    // Runtime 2: enqueue `drop-3`; a fresh worker must spawn and drain BOTH `drop-2` and `drop-3`.
    let rt2 = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt2.block_on(async {
        let order_3 = Arc::clone(&order);
        let t3 = q
            .enqueue(
                PluginTaskKind::Install,
                "drop-3",
                "spec",
                move |_| async move {
                    order_3.lock().unwrap().push("drop-3");
                    Ok(TaskCompletion::default())
                },
            )
            .unwrap();

        let s2 = q.wait_for(&t2.id, 3_000).await.unwrap();
        let s3 = q.wait_for(&t3.id, 3_000).await.unwrap();
        assert_eq!(s2.status, PluginTaskStatus::Done);
        assert_eq!(s3.status, PluginTaskStatus::Done);
        assert_eq!(*order.lock().unwrap(), vec!["drop-2", "drop-3"]);
    });
}

#[tokio::test]
async fn cancellation_and_the_commit_boundary_are_mutually_exclusive() {
    for cancel_first in [false, true] {
        let q = PluginTaskQueue::new();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finish, wait) = tokio::sync::oneshot::channel();
        let task = q
            .enqueue(
                PluginTaskKind::Update,
                "demo",
                "demo",
                move |ctx| async move {
                    if !cancel_first {
                        ctx.begin_commit()?;
                    }
                    started.send(()).unwrap();
                    wait.await.unwrap();
                    if cancel_first {
                        ctx.begin_commit()?;
                    }
                    Ok(TaskCompletion {
                        needs_reload: true,
                        ..Default::default()
                    })
                },
            )
            .unwrap();
        ready.await.unwrap();
        assert_eq!(q.cancel(&task.id).is_ok(), cancel_first);
        finish.send(()).unwrap();
        let done = q.wait_for(&task.id, 2000).await.unwrap();
        assert_eq!(done.needs_reload, !cancel_first);
        assert_eq!(
            done.status,
            if cancel_first {
                PluginTaskStatus::Cancelled
            } else {
                PluginTaskStatus::Done
            }
        );
    }
}

#[tokio::test]
async fn linked_group_tasks_transition_and_cancel_atomically() {
    let q = PluginTaskQueue::new();
    let started = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let started_c = Arc::clone(&started);
    let gate_c = Arc::clone(&gate);

    let g1 = PreparedTask::new_group(
        PluginTaskKind::Update,
        "pgroup-1",
        vec![
            ("demo.provider".into(), "demo.provider@2.0.0".into()),
            ("demo.consumer".into(), "demo.consumer@2.0.0".into()),
        ],
        move |ctx| async move {
            ctx.report(50, "committing", Some("group step".into()));
            started_c.notify_one();
            gate_c.notified().await;
            Ok(TaskCompletion {
                summary_line: Some("group done".into()),
                ..Default::default()
            })
        },
    );
    let g2 = PreparedTask::new_group(
        PluginTaskKind::Update,
        "pgroup-2",
        vec![
            ("demo.other_a".into(), "demo.other_a@2.0.0".into()),
            ("demo.other_b".into(), "demo.other_b@2.0.0".into()),
        ],
        |_| async { Ok(TaskCompletion::default()) },
    );

    let snaps = q.enqueue_batch(vec![g1, g2]).unwrap();
    assert_eq!(snaps.len(), 4);
    assert_eq!(snaps[0].group_id.as_deref(), Some("pgroup-1"));
    assert_eq!(snaps[1].group_id.as_deref(), Some("pgroup-1"));
    assert_eq!(snaps[2].group_id.as_deref(), Some("pgroup-2"));
    assert_eq!(snaps[3].group_id.as_deref(), Some("pgroup-2"));

    started.notified().await;
    // Both members of g1 received progress 50 simultaneously.
    assert_eq!(q.get(&snaps[0].id).unwrap().progress, 50);
    assert_eq!(q.get(&snaps[1].id).unwrap().progress, 50);

    // Cancelling one pending sibling in g2 cancels BOTH siblings of g2.
    let c = q.cancel(&snaps[2].id).unwrap();
    assert_eq!(c.status, PluginTaskStatus::Cancelled);
    assert_eq!(
        q.get(&snaps[3].id).unwrap().status,
        PluginTaskStatus::Cancelled
    );

    gate.notify_one();
    let d0 = q.wait_for(&snaps[0].id, 3_000).await.unwrap();
    let d1 = q.wait_for(&snaps[1].id, 3_000).await.unwrap();
    assert_eq!(d0.status, PluginTaskStatus::Done);
    assert_eq!(d1.status, PluginTaskStatus::Done);
}

#[tokio::test]
async fn observer_receives_all_state_transitions_without_holding_lock() {
    let seen = Arc::new(Mutex::new(Vec::<(PluginTaskStatus, u8)>::new()));
    let seen_c = Arc::clone(&seen);
    let q_slot: Arc<Mutex<Option<PluginTaskQueue>>> = Arc::new(Mutex::new(None));
    let q_slot_c = Arc::clone(&q_slot);

    let q = PluginTaskQueue::with_observer(Arc::new(move |snap| {
        // Calling q.list() inside the observer proves `self.state` mutex is NOT held!
        if let Some(queue) = q_slot_c.lock().unwrap().as_ref() {
            let _ = queue.list();
        }
        seen_c.lock().unwrap().push((snap.status, snap.progress));
    }));
    *q_slot.lock().unwrap() = Some(q.clone());

    let snap = q
        .enqueue(
            PluginTaskKind::Update,
            "demo.sse",
            "demo.sse@2.0.0",
            |ctx| async move {
                ctx.report(42, "staging", Some("halfway".into()));
                Ok(TaskCompletion::default())
            },
        )
        .unwrap();
    let done = q.wait_for(&snap.id, 3_000).await.unwrap();
    assert_eq!(done.status, PluginTaskStatus::Done);

    let events = seen.lock().unwrap().clone();
    assert!(
        events.contains(&(PluginTaskStatus::Pending, 0)),
        "{events:?}"
    );
    assert!(
        events.contains(&(PluginTaskStatus::Running, 0)),
        "{events:?}"
    );
    assert!(
        events.contains(&(PluginTaskStatus::Running, 42)),
        "{events:?}"
    );
    assert!(
        events.contains(&(PluginTaskStatus::Done, 100)),
        "{events:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn synchronous_install_step_keeps_progress_and_cancellation_schedulable() {
    let queue = PluginTaskQueue::new();
    let (started, verifying) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let first = PreparedTask::new(
        PluginTaskKind::Update,
        "first",
        "v2",
        move |ctx| async move {
            tokio::task::yield_now().await;
            ctx.report(60, "verifying", None);
            started.send(()).unwrap();
            // Model synchronous verification. Bound the wait so a starved
            // request fails the test instead of hanging the test runtime.
            resume
                .recv_timeout(std::time::Duration::from_secs(3))
                .map_err(|_| "worker did not service the cancellation request")?;
            ctx.check_cancelled()?;
            Ok(TaskCompletion::default())
        },
    );
    let second = PreparedTask::new(PluginTaskKind::Update, "second", "v2", |_| async {
        Ok(TaskCompletion::default())
    });
    let jobs = queue.enqueue_batch(vec![first, second]).unwrap();

    // Like an HTTP handler, this must run on the runtime worker, not
    // the test's block_on thread.
    let client = queue.clone();
    tokio::spawn(async move {
        verifying.await.unwrap();
        let tasks = client.list();
        let active = tasks.iter().find(|task| task.plugin_id == "first").unwrap();
        let next = tasks
            .iter()
            .find(|task| task.plugin_id == "second")
            .unwrap();
        assert_eq!(active.status, PluginTaskStatus::Running);
        assert_eq!(active.progress, 60);
        assert_eq!(next.status, PluginTaskStatus::Pending);
        client.cancel(&active.id).unwrap();
        release.send(()).unwrap();
    })
    .await
    .unwrap();

    let done = queue.wait_for(&jobs[1].id, 2_000).await.unwrap();
    assert_eq!(done.status, PluginTaskStatus::Done);
    let cancelled = queue.get(&jobs[0].id).unwrap();
    assert_eq!(cancelled.status, PluginTaskStatus::Cancelled);
    assert_eq!(cancelled.error.as_deref(), Some("task cancelled by user"));
}

#[tokio::test]
async fn batch_conflicts_reject_every_task_before_the_worker_can_start() {
    let q = PluginTaskQueue::new();
    let job = |id| {
        PreparedTask::new(PluginTaskKind::Update, id, "release", |_| async {
            Ok(TaskCompletion::default())
        })
    };
    let existing = q.enqueue_prepared(job("busy")).unwrap();
    assert!(q.enqueue_batch(vec![job("first"), job("busy")]).is_err());
    assert!(q.enqueue_batch(vec![job("first"), job("first")]).is_err());
    assert_eq!(q.list(), vec![existing]);
    let accepted = q.enqueue_batch(vec![job("first"), job("second")]).unwrap();
    assert_eq!(
        q.wait_for(&accepted[1].id, 2_000).await.unwrap().status,
        PluginTaskStatus::Done
    );
    assert_eq!(
        q.get(&accepted[0].id).unwrap().status,
        PluginTaskStatus::Done
    );
}

#[tokio::test]
async fn publishing_a_product_cannot_be_reported_as_cancelled() {
    let queue = PluginTaskQueue::new();
    let client = queue.clone();
    let task = queue
        .enqueue(
            PluginTaskKind::Install,
            "agent",
            "product",
            move |ctx| async move {
                ctx.begin_publication()?;
                // Simulate cancellation while the installer publishes or notifies.
                client.cancel(ctx.task_id())?;
                Ok(TaskCompletion::default())
            },
        )
        .unwrap();
    let result = queue.wait_for(&task.id, 2_000).await.unwrap();
    assert_eq!(result.status, PluginTaskStatus::Done);

    let client = queue.clone();
    let task = queue
        .enqueue(
            PluginTaskKind::Install,
            "plan",
            "product",
            move |ctx| async move {
                client.cancel(ctx.task_id())?;
                ctx.begin_publication()?;
                Ok(TaskCompletion::default())
            },
        )
        .unwrap();
    let result = queue.wait_for(&task.id, 2_000).await.unwrap();
    assert_eq!(result.status, PluginTaskStatus::Cancelled);
    assert_eq!(result.error.as_deref(), Some("task cancelled by user"));
}
