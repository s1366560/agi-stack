//! Operator domain Prometheus metrics and watch-stream health tracking (P1-C4 / OPS-1..OPS-3).
//!
//! Emits:
//! - `agistack_operator_reconcile_duration_seconds` histogram (`controller`)
//! - `agistack_backup_last_success_timestamp_seconds{namespace,cluster}` gauge
//! - `agistack_backups_total{namespace,cluster,outcome}` counter (deduplicated per terminal UID/name)
//! - `agistack_backup_postgres_dump_bytes{namespace,cluster}` gauge
//! - `agistack_cluster_phase{namespace,cluster,phase}` gauge
//! - `agistack_cluster_maintenance_locked{namespace,cluster}` gauge
//! - `agistack_restores_total{namespace,cluster,outcome}` counter (deduplicated per terminal UID/name)
//! - `agistack_operator_lease_renew_errors_total` counter

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use crate::crd::{AgiStackClusterStatus, ClusterPhase};
use crate::metrics::ControllerKind;

/// Consecutive kube Watch stream errors per controller before `/readyz` flips to 503.
pub const WATCH_ERROR_UNHEALTHY_THRESHOLD: u64 = 3;

const MAX_TRACKED_CLUSTERS: usize = 2_048;
const MAX_DEDUP_TERMINAL_IDS: usize = 4_096;

const RECONCILE_DURATION_BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
const RECONCILE_DURATION_BUCKET_LABELS: [&str; 11] = [
    "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5", "1", "2.5", "5", "10",
];

const ALL_CLUSTER_PHASES: [ClusterPhase; 6] = [
    ClusterPhase::Provisioning,
    ClusterPhase::Ready,
    ClusterPhase::Upgrading,
    ClusterPhase::Degraded,
    ClusterPhase::Maintenance,
    ClusterPhase::Failed,
];

fn cluster_phase_label(phase: ClusterPhase) -> &'static str {
    match phase {
        ClusterPhase::Provisioning => "Provisioning",
        ClusterPhase::Ready => "Ready",
        ClusterPhase::Upgrading => "Upgrading",
        ClusterPhase::Degraded => "Degraded",
        ClusterPhase::Maintenance => "Maintenance",
        ClusterPhase::Failed => "Failed",
    }
}

fn controller_index(controller: ControllerKind) -> usize {
    match controller {
        ControllerKind::Cluster => 0,
        ControllerKind::Backup => 1,
        ControllerKind::Restore => 2,
        ControllerKind::AdminPortal => 3,
        ControllerKind::CubeSandbox => 4,
    }
}

const ALL_CONTROLLERS: [ControllerKind; 5] = ControllerKind::ALL;

fn escape_prom_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '\n' => out.push_str(r"\n"),
            _ => out.push(ch),
        }
    }
    out
}

/// Lock-free per-bucket histogram storing non-cumulative counts in 12 atomic slots
/// (11 finite upper bounds + 1 overflow bucket) and computing cumulative sums in a
/// single pass during rendering so buckets are always strictly monotonic and
/// `le="+Inf"` always equals `_count` under concurrent reconciles.
#[derive(Debug)]
struct ControllerDurationHistogram {
    buckets: [AtomicU64; 12],
    sum_nanos: AtomicU64,
}

impl ControllerDurationHistogram {
    fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            sum_nanos: AtomicU64::new(0),
        }
    }

    fn observe(&self, dur: Duration) {
        let secs = dur.as_secs_f64();
        let idx = RECONCILE_DURATION_BUCKETS
            .iter()
            .position(|&bound| secs <= bound)
            .unwrap_or(RECONCILE_DURATION_BUCKETS.len());
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        let nanos = u64::try_from(dur.as_nanos()).unwrap_or(u64::MAX);
        self.sum_nanos.fetch_add(nanos, Ordering::Relaxed);
    }

    fn render_for(&self, out: &mut String, controller: ControllerKind) {
        let label = controller.as_str();
        let mut cumulative = [0u64; 12];
        let mut running = 0u64;
        for (i, slot) in self.buckets.iter().enumerate() {
            running = running.saturating_add(slot.load(Ordering::Relaxed));
            cumulative[i] = running;
        }
        for (idx, le) in RECONCILE_DURATION_BUCKET_LABELS.iter().enumerate() {
            let count = cumulative[idx];
            let _ = writeln!(
                out,
                r#"agistack_operator_reconcile_duration_seconds_bucket{{controller="{label}",le="{le}"}} {count}"#
            );
        }
        let inf = cumulative[RECONCILE_DURATION_BUCKETS.len()];
        let sum_secs = self.sum_nanos.load(Ordering::Relaxed) as f64 / 1_000_000_000.0;
        let _ = writeln!(
            out,
            r#"agistack_operator_reconcile_duration_seconds_bucket{{controller="{label}",le="+Inf"}} {inf}"#
        );
        let _ = writeln!(
            out,
            r#"agistack_operator_reconcile_duration_seconds_sum{{controller="{label}"}} {sum_secs:.6}"#
        );
        let _ = writeln!(
            out,
            r#"agistack_operator_reconcile_duration_seconds_count{{controller="{label}"}} {inf}"#
        );
    }
}

#[derive(Debug, Default)]
struct DedupWindow {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl DedupWindow {
    /// Insert `key` if not yet seen; returns `true` only on first observation.
    fn mark_once(&mut self, key: String) -> bool {
        if !self.set.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > MAX_DEDUP_TERMINAL_IDS {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        true
    }
}

#[derive(Debug, Clone, Copy)]
struct ClusterMetricEntry {
    phase: ClusterPhase,
    maintenance_locked: bool,
}

#[derive(Debug, Default, Clone, Copy)]
struct BackupMetricEntry {
    succeeded: u64,
    failed: u64,
    last_success_unix_secs: Option<i64>,
    latest_postgres_dump_bytes: Option<u64>,
}

impl BackupMetricEntry {
    fn update_success_gauges(
        &mut self,
        completed_unix_secs: Option<i64>,
        postgres_dump_bytes: Option<u64>,
    ) {
        let valid_ts = completed_unix_secs.filter(|&ts| ts > 0);
        let is_newer = match (self.last_success_unix_secs, valid_ts) {
            (Some(prev), Some(curr)) => curr >= prev,
            (None, Some(_)) => true,
            _ => false,
        };
        if let Some(ts) = valid_ts {
            if is_newer {
                self.last_success_unix_secs = Some(ts);
            }
        }
        if let Some(bytes) = postgres_dump_bytes {
            if is_newer || self.latest_postgres_dump_bytes.is_none() {
                self.latest_postgres_dump_bytes = Some(bytes);
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct RestoreMetricEntry {
    succeeded: u64,
    failed: u64,
}

#[derive(Debug, Default)]
struct DomainState {
    clusters: BTreeMap<(String, String), ClusterMetricEntry>,
    backups: BTreeMap<(String, String), BackupMetricEntry>,
    restores: BTreeMap<(String, String), RestoreMetricEntry>,
    seen_backups: DedupWindow,
    seen_restores: DedupWindow,
}

/// Container for all PR-3A Operator domain metrics and watch-stream health tracking.
#[derive(Debug)]
pub(crate) struct DomainMetrics {
    reconcile_durations: [ControllerDurationHistogram; 5],
    consecutive_watch_errors: [AtomicU64; 5],
    lease_renew_errors: AtomicU64,
    state: Mutex<DomainState>,
}

impl DomainMetrics {
    pub(crate) fn new() -> Self {
        Self {
            reconcile_durations: std::array::from_fn(|_| ControllerDurationHistogram::new()),
            consecutive_watch_errors: std::array::from_fn(|_| AtomicU64::new(0)),
            lease_renew_errors: AtomicU64::new(0),
            state: Mutex::new(DomainState::default()),
        }
    }

    pub(crate) fn record_reconcile_duration(&self, controller: ControllerKind, elapsed: Duration) {
        self.reconcile_durations[controller_index(controller)].observe(elapsed);
    }

    pub(crate) fn record_lease_renew_error(&self) {
        self.lease_renew_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn lease_renew_errors(&self) -> u64 {
        self.lease_renew_errors.load(Ordering::Relaxed)
    }

    pub(crate) fn record_watch_ok(&self, controller: ControllerKind) {
        self.consecutive_watch_errors[controller_index(controller)].store(0, Ordering::Release);
    }

    pub(crate) fn record_watch_error(&self, controller: ControllerKind) {
        self.consecutive_watch_errors[controller_index(controller)].fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn is_watch_healthy(&self) -> bool {
        self.consecutive_watch_errors
            .iter()
            .all(|cnt| cnt.load(Ordering::Acquire) < WATCH_ERROR_UNHEALTHY_THRESHOLD)
    }

    pub(crate) fn observe_cluster_status(
        &self,
        namespace: &str,
        cluster: &str,
        status: &AgiStackClusterStatus,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (namespace.to_string(), cluster.to_string());
        if !st.clusters.contains_key(&key) && st.clusters.len() >= MAX_TRACKED_CLUSTERS {
            return;
        }
        let locked = status.maintenance_owner.is_some() || status.active_restore_owner.is_some();
        st.clusters.insert(
            key,
            ClusterMetricEntry {
                phase: status.phase,
                maintenance_locked: locked,
            },
        );
    }

    /// Evict gauges for a deleted `AgiStackCluster` so deleted clusters never leave
    /// permanent ghost `maintenance_locked`, `cluster_phase`, or stale backup RPO alerts.
    pub(crate) fn remove_cluster(&self, namespace: &str, cluster: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (namespace.to_string(), cluster.to_string());
        st.clusters.remove(&key);
        let remove_backup_entry = if let Some(entry) = st.backups.get_mut(&key) {
            entry.last_success_unix_secs = None;
            entry.latest_postgres_dump_bytes = None;
            entry.succeeded == 0 && entry.failed == 0
        } else {
            false
        };
        if remove_backup_entry {
            st.backups.remove(&key);
        }
    }

    /// Reconcile tracked cluster gauges against the authoritative live cluster set from
    /// a kube watch `InitDone` snapshot, evicting any clusters deleted during disconnect.
    pub(crate) fn prune_clusters(&self, live: &HashSet<(String, String)>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.clusters.retain(|k, _| live.contains(k));
        st.backups.retain(|k, entry| {
            if live.contains(k) {
                return true;
            }
            entry.last_success_unix_secs = None;
            entry.latest_postgres_dump_bytes = None;
            entry.succeeded > 0 || entry.failed > 0
        });
    }

    /// Re-hydrate backup gauges and dedup state for an already-terminal `AgiStackBackup`
    /// observed on startup / re-list WITHOUT incrementing `agistack_backups_total`.
    pub(crate) fn hydrate_backup_terminal(
        &self,
        namespace: &str,
        cluster: &str,
        dedup_key: &str,
        succeeded: bool,
        completed_unix_secs: Option<i64>,
        postgres_dump_bytes: Option<u64>,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let outcome = if succeeded { "succeeded" } else { "failed" };
        let token = format!("{namespace}/{cluster}/{dedup_key}:{outcome}");
        st.seen_backups.mark_once(token);

        if !succeeded {
            return;
        }
        let valid_ts = completed_unix_secs.filter(|&ts| ts > 0);
        if valid_ts.is_none() && postgres_dump_bytes.is_none() {
            return;
        }
        let key = (namespace.to_string(), cluster.to_string());
        if !st.backups.contains_key(&key) && st.backups.len() >= MAX_TRACKED_CLUSTERS {
            return;
        }
        let entry = st.backups.entry(key).or_default();
        entry.update_success_gauges(valid_ts, postgres_dump_bytes);
    }

    /// Record a live active -> terminal `AgiStackBackup` transition deduplicated by
    /// `dedup_key` (UID or ns/name). Returns `true` only on first observation.
    pub(crate) fn record_backup_terminal(
        &self,
        namespace: &str,
        cluster: &str,
        dedup_key: &str,
        succeeded: bool,
        completed_unix_secs: Option<i64>,
        postgres_dump_bytes: Option<u64>,
    ) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let outcome = if succeeded { "succeeded" } else { "failed" };
        let token = format!("{namespace}/{cluster}/{dedup_key}:{outcome}");
        let is_new = st.seen_backups.mark_once(token);

        let key = (namespace.to_string(), cluster.to_string());
        if !st.backups.contains_key(&key) && st.backups.len() >= MAX_TRACKED_CLUSTERS {
            return is_new;
        }
        let entry = st.backups.entry(key).or_default();
        if is_new {
            if succeeded {
                entry.succeeded = entry.succeeded.saturating_add(1);
            } else {
                entry.failed = entry.failed.saturating_add(1);
            }
        }
        if succeeded {
            entry.update_success_gauges(completed_unix_secs, postgres_dump_bytes);
        }
        is_new
    }

    /// Register an already-terminal `AgiStackRestore` observed on startup / re-list into the
    /// dedup window WITHOUT incrementing `agistack_restores_total`.
    pub(crate) fn hydrate_restore_terminal(
        &self,
        namespace: &str,
        cluster: &str,
        dedup_key: &str,
        succeeded: bool,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let outcome = if succeeded { "succeeded" } else { "failed" };
        let token = format!("{namespace}/{cluster}/{dedup_key}:{outcome}");
        st.seen_restores.mark_once(token);
    }

    /// Record a live active -> terminal `AgiStackRestore` transition deduplicated by
    /// `dedup_key` (UID or ns/name). Returns `true` only on first observation.
    pub(crate) fn record_restore_terminal(
        &self,
        namespace: &str,
        cluster: &str,
        dedup_key: &str,
        succeeded: bool,
    ) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let outcome = if succeeded { "succeeded" } else { "failed" };
        let token = format!("{namespace}/{cluster}/{dedup_key}:{outcome}");
        let is_new = st.seen_restores.mark_once(token);
        if !is_new {
            return false;
        }
        let key = (namespace.to_string(), cluster.to_string());
        if !st.restores.contains_key(&key) && st.restores.len() >= MAX_TRACKED_CLUSTERS {
            return true;
        }
        let entry = st.restores.entry(key).or_default();
        if succeeded {
            entry.succeeded = entry.succeeded.saturating_add(1);
        } else {
            entry.failed = entry.failed.saturating_add(1);
        }
        true
    }

    pub(crate) fn render_prometheus(&self, body: &mut String) {
        let _ = writeln!(
            body,
            "# HELP agistack_operator_reconcile_duration_seconds Reconcile duration histogram per controller in seconds."
        );
        let _ = writeln!(
            body,
            "# TYPE agistack_operator_reconcile_duration_seconds histogram"
        );
        for ctrl in ALL_CONTROLLERS {
            self.reconcile_durations[controller_index(ctrl)].render_for(body, ctrl);
        }

        let _ = writeln!(
            body,
            "# HELP agistack_operator_lease_renew_errors_total Total transient/timeout errors renewing the Kubernetes leader election Lease."
        );
        let _ = writeln!(
            body,
            "# TYPE agistack_operator_lease_renew_errors_total counter"
        );
        let _ = writeln!(
            body,
            "agistack_operator_lease_renew_errors_total {}",
            self.lease_renew_errors()
        );

        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());

        let _ = writeln!(
            body,
            "# HELP agistack_backup_last_success_timestamp_seconds Unix timestamp of the latest succeeded backup per cluster."
        );
        let _ = writeln!(
            body,
            "# TYPE agistack_backup_last_success_timestamp_seconds gauge"
        );
        for ((ns, cluster), entry) in &st.backups {
            if let Some(ts) = entry.last_success_unix_secs.filter(|&ts| ts > 0) {
                let ns_esc = escape_prom_label(ns);
                let cl_esc = escape_prom_label(cluster);
                let _ = writeln!(
                    body,
                    r#"agistack_backup_last_success_timestamp_seconds{{namespace="{ns_esc}",cluster="{cl_esc}"}} {ts}"#
                );
            }
        }

        let _ = writeln!(
            body,
            "# HELP agistack_backups_total Total terminal backups per cluster and outcome."
        );
        let _ = writeln!(body, "# TYPE agistack_backups_total counter");
        for ((ns, cluster), entry) in &st.backups {
            if entry.succeeded > 0 || entry.failed > 0 {
                let ns_esc = escape_prom_label(ns);
                let cl_esc = escape_prom_label(cluster);
                let _ = writeln!(
                    body,
                    r#"agistack_backups_total{{namespace="{ns_esc}",cluster="{cl_esc}",outcome="succeeded"}} {}"#,
                    entry.succeeded
                );
                let _ = writeln!(
                    body,
                    r#"agistack_backups_total{{namespace="{ns_esc}",cluster="{cl_esc}",outcome="failed"}} {}"#,
                    entry.failed
                );
            }
        }

        let _ = writeln!(
            body,
            "# HELP agistack_backup_postgres_dump_bytes PostgreSQL dump size in bytes of the latest succeeded backup per cluster."
        );
        let _ = writeln!(body, "# TYPE agistack_backup_postgres_dump_bytes gauge");
        for ((ns, cluster), entry) in &st.backups {
            if let Some(bytes) = entry.latest_postgres_dump_bytes {
                let ns_esc = escape_prom_label(ns);
                let cl_esc = escape_prom_label(cluster);
                let _ = writeln!(
                    body,
                    r#"agistack_backup_postgres_dump_bytes{{namespace="{ns_esc}",cluster="{cl_esc}"}} {bytes}"#
                );
            }
        }

        let _ = writeln!(
            body,
            "# HELP agistack_cluster_phase Current lifecycle phase of each AgiStackCluster (1 = active phase, 0 = inactive)."
        );
        let _ = writeln!(body, "# TYPE agistack_cluster_phase gauge");
        for ((ns, cluster), entry) in &st.clusters {
            let ns_esc = escape_prom_label(ns);
            let cl_esc = escape_prom_label(cluster);
            for phase in ALL_CLUSTER_PHASES {
                let active = u8::from(entry.phase == phase);
                let phase_name = cluster_phase_label(phase);
                let _ = writeln!(
                    body,
                    r#"agistack_cluster_phase{{namespace="{ns_esc}",cluster="{cl_esc}",phase="{phase_name}"}} {active}"#
                );
            }
        }

        let _ = writeln!(
            body,
            "# HELP agistack_cluster_maintenance_locked Whether an AgiStackCluster holds a maintenance or active restore lock (1 = locked, 0 = unlocked)."
        );
        let _ = writeln!(body, "# TYPE agistack_cluster_maintenance_locked gauge");
        for ((ns, cluster), entry) in &st.clusters {
            let ns_esc = escape_prom_label(ns);
            let cl_esc = escape_prom_label(cluster);
            let locked = u8::from(entry.maintenance_locked);
            let _ = writeln!(
                body,
                r#"agistack_cluster_maintenance_locked{{namespace="{ns_esc}",cluster="{cl_esc}"}} {locked}"#
            );
        }

        let _ = writeln!(
            body,
            "# HELP agistack_restores_total Total terminal restores per cluster and outcome."
        );
        let _ = writeln!(body, "# TYPE agistack_restores_total counter");
        for ((ns, cluster), entry) in &st.restores {
            let ns_esc = escape_prom_label(ns);
            let cl_esc = escape_prom_label(cluster);
            let _ = writeln!(
                body,
                r#"agistack_restores_total{{namespace="{ns_esc}",cluster="{cl_esc}",outcome="succeeded"}} {}"#,
                entry.succeeded
            );
            let _ = writeln!(
                body,
                r#"agistack_restores_total{{namespace="{ns_esc}",cluster="{cl_esc}",outcome="failed"}} {}"#,
                entry.failed
            );
        }
    }
}
