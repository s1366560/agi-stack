//! Single-flight `EffectStack`-bound declarative `[[runtime.intervals]]` runner.
use std::time::Duration;

use agistack_runtime::{PluginIntervalSpec, ScopedHostApi};
use tokio::sync::watch;

/// Start single-flight Host interval tasks for every `[[runtime.intervals]]`
/// declared in `host.manifest()`. Tasks start only after publication (or
/// immediately for direct non-batch mounts), dispatch strictly while
/// `host.is_current()`, and stop automatically when the activation is disposed.
pub fn start_declarative_intervals(host: &ScopedHostApi) {
    let intervals = host.manifest().runtime.intervals.clone();
    if intervals.is_empty() {
        return;
    }
    let (stop_tx, stop_rx) = watch::channel(false);
    host.on_dispose_sync(move || {
        let _ = stop_tx.send(true);
    });
    let host_for_pub = host.clone();
    let intervals_for_pub = intervals.clone();
    let rx_for_pub = stop_rx.clone();
    if host
        .on_published(move || async move {
            spawn_interval_loops(host_for_pub, intervals_for_pub, rx_for_pub);
        })
        .is_err()
    {
        spawn_interval_loops(host.clone(), intervals, stop_rx);
    }
}

fn spawn_interval_loops(
    host: ScopedHostApi,
    intervals: Vec<PluginIntervalSpec>,
    stop_rx: watch::Receiver<bool>,
) {
    for spec in intervals {
        let host = host.clone();
        let mut stop = stop_rx.clone();
        tokio::spawn(async move {
            let period = Duration::from_millis(spec.interval_ms.max(1000));
            loop {
                tokio::select! {
                    biased;
                    changed = stop.wait_for(|&stopped| stopped) => {
                        let _ = changed;
                        break;
                    }
                    _ = tokio::time::sleep(period) => {}
                }
                if *stop.borrow() || !host.is_current() {
                    break;
                }
                let _ = tokio::select! {
                    biased;
                    changed = stop.wait_for(|&stopped| stopped) => {
                        let _ = changed;
                        break;
                    }
                    res = host.dispatch_declared_interval(&spec.id, &spec.topic) => res,
                };
            }
        });
    }
}
