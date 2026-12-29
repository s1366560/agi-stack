//! Single-flight bounded data-plane catch-up (`<= 3s` default) coalescing concurrent HTTP/WS/asset
//! requests without holding any `std::sync` lock across `.await`.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;

use crate::cluster_backend::ClusterSyncPhase;
use crate::manager::PluginManager;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatchUpOutcome {
    /// Local replica is already caught up to the authoritative cluster desired revision.
    AlreadyCurrent,
    /// Single-flight catch-up converged within the timeout budget.
    Converged,
    /// Catch-up did not finish within the bounded timeout; caller should return `503 PLUGIN_SYNCING`.
    TimedOut,
    /// Replica is in `degraded` state or verification failed; caller should fail closed (`503`).
    Degraded,
}

type FlightResult = Result<CatchUpOutcome, String>;

#[derive(Default)]
pub(crate) struct CatchUpFlight {
    in_flight: Option<watch::Receiver<Option<FlightResult>>>,
}

struct FlightCleanupGuard {
    state: Arc<Mutex<CatchUpFlight>>,
    tx: Option<watch::Sender<Option<FlightResult>>>,
}

impl FlightCleanupGuard {
    fn finish(&mut self, outcome: FlightResult) {
        if let Ok(mut guard) = self.state.lock() {
            guard.in_flight = None;
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(outcome));
        }
    }
}

impl Drop for FlightCleanupGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.in_flight = None;
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(Ok(CatchUpOutcome::TimedOut)));
        }
    }
}

impl PluginManager {
    /// Single-flight bounded data-plane catch-up used when a plugin route or asset/module/lease
    /// request encounters a missing plugin/revision or stale generation in cluster mode.
    ///
    /// Concurrent callers share one in-flight reconcile pass via `tokio::sync::watch` and NEVER
    /// hold a `std::sync::Mutex` guard across `.await`.
    pub async fn catch_up_for_data_plane(
        self: &Arc<Self>,
        timeout: Duration,
    ) -> Result<CatchUpOutcome, String> {
        let Some(rt) = self.cluster_runtime() else {
            return Ok(CatchUpOutcome::AlreadyCurrent);
        };
        let bounded = timeout
            .min(Duration::from_secs(30))
            .max(Duration::from_millis(10));
        let deadline = tokio::time::Instant::now() + bounded;

        let initial = rt.readiness_snapshot();
        if initial.degraded || initial.phase == ClusterSyncPhase::Degraded {
            return Ok(CatchUpOutcome::Degraded);
        }

        // Fast-check PG head within remaining timeout to avoid redundant reconciles on real 404s.
        let head_res = tokio::time::timeout_at(deadline, rt.backend.state.get_head()).await;
        let head = match head_res {
            Ok(Ok(Some(head))) => head,
            Ok(Ok(None)) => return Ok(CatchUpOutcome::AlreadyCurrent),
            Ok(Err(err)) => return Err(err),
            Err(_) => return Ok(CatchUpOutcome::TimedOut),
        };
        if head.desired_revision <= initial.applied_revision
            && initial.phase == ClusterSyncPhase::Synced
            && initial.boot_synced
        {
            return Ok(CatchUpOutcome::AlreadyCurrent);
        }

        let target_rev = head.desired_revision;

        // Coalesce concurrent callers into a single detached in-flight catch-up task so a single
        // caller timing out or disconnecting never cancels the shared S3 fetch & reconcile.
        // If this caller joined an older in-flight leader (e.g. rev 5) while needing a newer
        // revision (e.g. rev 6), re-check after the flight finishes and start a follow-up round
        // within the same bounded deadline.
        loop {
            let cur = rt.readiness_snapshot();
            if cur.degraded || cur.phase == ClusterSyncPhase::Degraded {
                return Ok(CatchUpOutcome::Degraded);
            }
            if cur.applied_revision >= target_rev
                && cur.phase == ClusterSyncPhase::Synced
                && cur.boot_synced
            {
                return Ok(CatchUpOutcome::Converged);
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(CatchUpOutcome::TimedOut);
            }

            let mut rx = {
                let mut guard = rt
                    .catchup_flight
                    .lock()
                    .map_err(|_| "catchup lock poisoned".to_string())?;
                if let Some(existing) = guard.in_flight.clone() {
                    existing
                } else {
                    let (tx, rx) = watch::channel(None);
                    guard.in_flight = Some(rx.clone());
                    rt.catchup_total.fetch_add(1, Ordering::Relaxed);
                    let pm = Arc::clone(self);
                    let flight = Arc::clone(&rt.catchup_flight);
                    tokio::spawn(async move {
                        let mut cleanup = FlightCleanupGuard {
                            state: flight,
                            tx: Some(tx),
                        };
                        let outcome = match pm.reconcile_from_cluster_once().await {
                            Ok(readiness) => {
                                if readiness.degraded
                                    || readiness.phase == ClusterSyncPhase::Degraded
                                {
                                    Ok(CatchUpOutcome::Degraded)
                                } else if !readiness.boot_synced
                                    || readiness.phase != ClusterSyncPhase::Synced
                                {
                                    Ok(CatchUpOutcome::TimedOut)
                                } else {
                                    Ok(CatchUpOutcome::Converged)
                                }
                            }
                            Err(_) => Ok(CatchUpOutcome::Degraded),
                        };
                        cleanup.finish(outcome);
                    });
                    rx
                }
            };

            let flight_res =
                match tokio::time::timeout_at(deadline, rx.wait_for(Option::is_some)).await {
                    Ok(Ok(guard)) => guard.clone().unwrap_or(Ok(CatchUpOutcome::TimedOut)),
                    Ok(Err(_)) | Err(_) => return Ok(CatchUpOutcome::TimedOut),
                };

            match flight_res? {
                CatchUpOutcome::Degraded => return Ok(CatchUpOutcome::Degraded),
                CatchUpOutcome::TimedOut => return Ok(CatchUpOutcome::TimedOut),
                CatchUpOutcome::Converged | CatchUpOutcome::AlreadyCurrent => {
                    let post = rt.readiness_snapshot();
                    if post.degraded || post.phase == ClusterSyncPhase::Degraded {
                        return Ok(CatchUpOutcome::Degraded);
                    }
                    if !post.boot_synced || post.phase != ClusterSyncPhase::Synced {
                        return Ok(CatchUpOutcome::TimedOut);
                    }
                    if post.applied_revision >= target_rev {
                        return Ok(CatchUpOutcome::Converged);
                    }
                    // Coalesced onto an earlier flight; loop for another round if time remains.
                }
            }
        }
    }
}
