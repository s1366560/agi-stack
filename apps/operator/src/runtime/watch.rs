//! Watch-stream health observation and cluster metric eviction wrapper for
//! `kube::runtime::Controller::for_stream` (I-1, I-2).
//!
//! Attaching health and deletion hooks directly to the raw `watcher(api, cfg)` stream
//! ensures:
//! - Watch errors count strictly once per watcher error (no double-counting in controller logs).
//! - Empty-list `Event::InitDone` recovers `/readyz` cleanly even when a watched CRD
//!   (such as `AgiStackRestore`) has zero live objects.
//! - Deleted `AgiStackCluster` CRs are evicted immediately on `Event::Delete` and reconciled
//!   against the live set on `Event::InitDone` after watch reconnects.

use std::collections::HashSet;
use std::fmt::Debug;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use futures::{Stream, StreamExt};
use kube::runtime::controller::Controller;
use kube::runtime::{reflector, watcher, WatchStreamExt};
use kube::{Api, Resource, ResourceExt};
use serde::de::DeserializeOwned;

use crate::metrics::{ControllerKind, OperatorMetrics};

/// Wrap a raw `kube::runtime::watcher` stream to track watch-stream health on
/// `OperatorMetrics` and optionally evict/prune deleted `AgiStackCluster` gauges.
pub(crate) fn observe_watch_stream<K, S>(
    kind: ControllerKind,
    raw_stream: S,
    metrics: Arc<OperatorMetrics>,
    track_cluster_eviction: bool,
) -> impl Stream<Item = Result<watcher::Event<K>, watcher::Error>>
where
    K: Resource + Clone + Debug + Send + Sync + 'static,
    K::DynamicType: Default,
    S: Stream<Item = Result<watcher::Event<K>, watcher::Error>> + Send + 'static,
{
    let init_live: Arc<Mutex<HashSet<(String, String)>>> = Arc::new(Mutex::new(HashSet::new()));
    raw_stream.inspect(move |item| match item {
        Ok(watcher::Event::Init) => {
            if track_cluster_eviction {
                init_live.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
        }
        Ok(watcher::Event::InitApply(obj)) => {
            if track_cluster_eviction {
                let ns = obj.namespace().unwrap_or_else(|| "default".to_string());
                let name = obj.name_any();
                init_live
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert((ns, name));
            }
        }
        Ok(watcher::Event::InitDone) => {
            metrics.record_watch_ok(kind);
            if track_cluster_eviction {
                let live = init_live.lock().unwrap_or_else(|e| e.into_inner()).clone();
                metrics.prune_clusters(&live);
            }
        }
        Ok(watcher::Event::Apply(_)) => {
            metrics.record_watch_ok(kind);
        }
        Ok(watcher::Event::Delete(obj)) => {
            metrics.record_watch_ok(kind);
            if track_cluster_eviction {
                let ns = obj.namespace().unwrap_or_else(|| "default".to_string());
                let name = obj.name_any();
                metrics.remove_cluster(&ns, &name);
            }
        }
        Err(_) => {
            metrics.record_watch_error(kind);
        }
    })
}

/// Build a `kube::runtime::Controller` backed by an observed primary `watcher` stream.
pub(crate) fn build_watched_controller<K>(
    api: Api<K>,
    wc: watcher::Config,
    kind: ControllerKind,
    metrics: Arc<OperatorMetrics>,
    track_cluster_eviction: bool,
) -> Controller<K>
where
    K: Resource + Clone + Debug + DeserializeOwned + Send + Sync + 'static,
    K::DynamicType: Default + Eq + Hash + Clone + Unpin,
{
    let (reader, writer) = reflector::store();
    let observed = observe_watch_stream(
        kind,
        watcher::watcher(api, wc),
        metrics,
        track_cluster_eviction,
    );
    let applied = reflector::reflector(writer, observed).applied_objects();
    Controller::for_stream(applied, reader)
}
