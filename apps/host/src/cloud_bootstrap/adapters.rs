//! PostgreSQL multi-replica Cloud adapters for readiness checks, client asset
//! tickets, UI panel/session leases, and cross-replica device tunnel relaying.

use std::collections::{BTreeMap, HashSet, VecDeque};

use agistack_api::client_tickets::{AssetTicketBackend, StoredAssetTicket};
use agistack_guest_adapters::{DeviceTunnelFrame, DeviceTunnelRelayPort, RelayedTunnelFrame};
use agistack_plugins::UiLeaseBackend;
use agistack_runtime::{RuntimeError, RuntimeResult};
use agistack_storage_pg::{
    PgAssetTicketRow, PgAssetTicketStore, PgDeviceTunnelBroker, PgUiLeaseRow, PgUiLeaseStore,
    ResolvedTunnelFrame, TunnelBrokerEnvelope,
};
use agistack_vault_auth::AuthClaims;
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::storage_adapters::block_on_cloud_io;

/// Bridges PostgreSQL [`PgAssetTicketStore`] into [`AssetTicketBackend`] for multi-replica Cloud.
#[derive(Clone)]
pub struct PgAssetTicketAdapter {
    store: PgAssetTicketStore,
}

impl PgAssetTicketAdapter {
    pub fn new(store: PgAssetTicketStore) -> Self {
        Self { store }
    }
}

impl AssetTicketBackend for PgAssetTicketAdapter {
    fn insert(&self, ticket: StoredAssetTicket, now_secs: u64) -> Result<(), String> {
        let session_json = serde_json::to_value(&ticket.session)
            .map_err(|e| format!("serialize asset ticket session: {e}"))?;
        let revisions_json = serde_json::to_value(&ticket.revisions)
            .map_err(|e| format!("serialize asset ticket revisions: {e}"))?;
        let row = PgAssetTicketRow {
            ticket_hash: ticket.ticket_hash,
            session_json,
            user_id: ticket.session.user_id,
            session_id: ticket.session.session_id,
            lease_id: ticket.lease_id,
            revisions_json,
            valid_until_secs: ticket.valid_until_secs.min(i64::MAX as u64) as i64,
        };
        let store = self.store.clone();
        let now_i64 = now_secs.min(i64::MAX as u64) as i64;
        block_on_cloud_io(async move {
            store
                .insert_and_prune(&row, now_i64)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn lookup(
        &self,
        ticket_hash: &str,
        now_secs: u64,
    ) -> Result<Option<StoredAssetTicket>, String> {
        let store = self.store.clone();
        let hash = ticket_hash.to_string();
        let now_i64 = now_secs.min(i64::MAX as u64) as i64;
        let row_opt = block_on_cloud_io(async move {
            store
                .lookup(&hash, now_i64)
                .await
                .map_err(|e| e.to_string())
        })?;
        let Some(row) = row_opt else {
            return Ok(None);
        };
        let session: AuthClaims = serde_json::from_value(row.session_json)
            .map_err(|e| format!("decode asset ticket session: {e}"))?;
        let revisions: BTreeMap<String, String> = serde_json::from_value(row.revisions_json)
            .map_err(|e| format!("decode asset ticket revisions: {e}"))?;
        Ok(Some(StoredAssetTicket {
            ticket_hash: row.ticket_hash,
            session,
            lease_id: row.lease_id,
            valid_until_secs: row.valid_until_secs.max(0) as u64,
            revisions,
        }))
    }

    fn revoke_for_session(
        &self,
        user_id: &str,
        session_id: &str,
        tenant_id: &str,
        lease_id: Option<&str>,
        now_secs: u64,
    ) -> Result<Vec<Option<String>>, String> {
        let store = self.store.clone();
        let uid = user_id.to_string();
        let sid = session_id.to_string();
        let tid = tenant_id.to_string();
        let lid = lease_id.map(str::to_string);
        let now_i64 = now_secs.min(i64::MAX as u64) as i64;
        block_on_cloud_io(async move {
            store
                .revoke_for_session(&uid, &sid, Some(&tid), lid.as_deref(), now_i64)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// Bridges PostgreSQL [`PgUiLeaseStore`] into [`UiLeaseBackend`] for multi-replica Cloud.
#[derive(Clone)]
pub struct PgUiLeaseAdapter {
    store: PgUiLeaseStore,
}

impl PgUiLeaseAdapter {
    pub fn new(store: PgUiLeaseStore) -> Self {
        Self { store }
    }
}

fn decode_pg_ui_lease_payload(row: PgUiLeaseRow) -> Value {
    let mut payload = row.payload_json;
    if let (Some(tid), Some(obj)) = (row.tenant_id, payload.as_object_mut()) {
        obj.insert("tenant_id".to_string(), Value::String(tid));
    }
    payload
}

fn encode_pg_ui_lease_rows(rows: &BTreeMap<String, Value>) -> Vec<PgUiLeaseRow> {
    let mut pg_rows = Vec::with_capacity(rows.len());
    for (lease_id, payload) in rows {
        let mut stored_payload = payload.clone();
        let plugin_id = stored_payload
            .get("plugin_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("unknown")
            .to_string();
        let owner = stored_payload.get("owner");
        let owner_tenant = owner
            .and_then(|o| o.get("tenant_hash"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let owner_user = owner
            .and_then(|o| o.get("account"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let tenant_id = stored_payload
            .as_object_mut()
            .and_then(|obj| obj.remove("tenant_id"))
            .and_then(|val| val.as_str().map(str::to_string))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let expires_at_ms = stored_payload
            .get("expires_at_ms")
            .and_then(Value::as_u64)
            .map(|v| v.min(i64::MAX as u64) as i64)
            .unwrap_or(0);
        pg_rows.push(PgUiLeaseRow {
            lease_id: lease_id.clone(),
            owner_tenant,
            tenant_id,
            owner_user,
            plugin_id,
            payload_json: stored_payload,
            expires_at_ms,
        });
    }
    pg_rows
}

fn current_epoch_ms_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

impl UiLeaseBackend for PgUiLeaseAdapter {
    fn uses_local_seed_vault(&self) -> bool {
        !self.store.uses_shared_vault()
    }

    fn claim_seed_installation(&self, id: &str, artifact: &str) -> Result<String, String> {
        let store = self.store.clone();
        let (id, artifact) = (id.to_owned(), artifact.to_owned());
        block_on_cloud_io(async move {
            store
                .claim_seed_installation(&id, &artifact)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn retire_seed_installation(
        &self,
        id: &str,
        installation: &str,
        publish: Box<dyn FnOnce() -> Result<(), String> + Send + '_>,
    ) -> Result<(), String> {
        // Execute synchronous local ledger publication outside any PostgreSQL
        // transaction or advisory lock. The published ledger durably records
        // `pending_seed_retirement` so an interrupted DB delete retries cleanly.
        publish()?;
        let store = self.store.clone();
        let (id, installation) = (id.to_owned(), installation.to_owned());
        block_on_cloud_io(async move {
            store
                .retire_seed_installation(&id, &installation)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn load_all(&self) -> Result<BTreeMap<String, Value>, String> {
        let store = self.store.clone();
        let rows =
            block_on_cloud_io(async move { store.load_all().await.map_err(|e| e.to_string()) })?;
        let mut out = BTreeMap::new();
        for row in rows {
            out.insert(row.lease_id.clone(), decode_pg_ui_lease_payload(row));
        }
        Ok(out)
    }

    fn get(&self, lease_id: &str) -> Result<Option<Value>, String> {
        let store = self.store.clone();
        let clean_id = lease_id.to_string();
        let now_ms = current_epoch_ms_i64();
        block_on_cloud_io(async move {
            store
                .get(&clean_id, now_ms)
                .await
                .map(|opt| opt.map(decode_pg_ui_lease_payload))
                .map_err(|e| e.to_string())
        })
    }

    fn replace_all(&self, rows: &BTreeMap<String, Value>) -> Result<(), String> {
        let pg_rows = encode_pg_ui_lease_rows(rows);
        let store = self.store.clone();
        block_on_cloud_io(
            async move { store.replace_all(&pg_rows).await.map_err(|e| e.to_string()) },
        )
    }

    fn transact(&self, mutate: agistack_plugins::UiLeaseTxnFn<'_>) -> Result<(), String> {
        let store = self.store.clone();
        block_on_cloud_io(async move {
            store
                .transact(|current| {
                    let mut map = BTreeMap::new();
                    for row in current {
                        map.insert(row.lease_id.clone(), decode_pg_ui_lease_payload(row));
                    }
                    match mutate(map) {
                        Ok(Some(updated)) => Ok((Some(encode_pg_ui_lease_rows(&updated)), ())),
                        Ok(None) => Ok((None, ())),
                        Err(err) => Err(agistack_core::ports::CoreError::Storage(err)),
                    }
                })
                .await
                .map_err(|e| e.to_string())
        })
    }
}

fn decode_relayed_envelope(env: TunnelBrokerEnvelope) -> Option<RelayedTunnelFrame> {
    let Ok(frame) = serde_json::from_value::<DeviceTunnelFrame>(env.frame) else {
        tracing::warn!(
            origin_replica = %env.origin_replica_id,
            "ignoring undecodable device tunnel frame"
        );
        return None;
    };
    Some(RelayedTunnelFrame {
        origin_replica_id: env.origin_replica_id,
        tenant_id: env.tenant_id,
        user_id: env.user_id,
        target_device_id: env.target_device_id,
        frame,
    })
}

const MAX_SEEN_JOURNAL_KEYS: usize = 2_048;

/// Bounded per-replica FIFO deduplication set preventing duplicate delivery of
/// non-destructively read tunnel journal entries across `NOTIFY` and reconnect recovery.
struct SeenJournalKeys {
    cap: usize,
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenJournalKeys {
    fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            order: VecDeque::with_capacity(cap),
            set: HashSet::with_capacity(cap),
        }
    }

    /// Returns `true` if `key` has not been seen before (and records it); `false` if duplicate.
    fn mark_if_unseen(&mut self, key: &str) -> bool {
        if self.set.contains(key) {
            return false;
        }
        if self.order.len() >= self.cap {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        let owned = key.to_string();
        self.set.insert(owned.clone());
        self.order.push_back(owned);
        true
    }
}

async fn forward_resolved_frames(
    frames: Vec<ResolvedTunnelFrame>,
    seen: &mut SeenJournalKeys,
    tx: &mpsc::Sender<RelayedTunnelFrame>,
) -> bool {
    for resolved in frames {
        if let Some(ref key) = resolved.journal_key {
            if !seen.mark_if_unseen(key) {
                continue;
            }
        }
        let Some(relayed) = decode_relayed_envelope(resolved.envelope) else {
            continue;
        };
        if tx.send(relayed).await.is_err() {
            return false;
        }
    }
    true
}

/// Bridges PostgreSQL `LISTEN`/`NOTIFY` [`PgDeviceTunnelBroker`] into [`DeviceTunnelRelayPort`].
#[derive(Clone)]
pub struct PgDeviceTunnelRelayAdapter {
    broker: PgDeviceTunnelBroker,
}

impl PgDeviceTunnelRelayAdapter {
    pub fn new(broker: PgDeviceTunnelBroker) -> Self {
        Self { broker }
    }
}

#[async_trait]
impl DeviceTunnelRelayPort for PgDeviceTunnelRelayAdapter {
    fn replica_id(&self) -> &str {
        self.broker.replica_id()
    }

    async fn publish(
        &self,
        tenant_id: &str,
        user_id: &str,
        target_device_id: &str,
        frame: DeviceTunnelFrame,
    ) -> RuntimeResult<()> {
        let frame_val = serde_json::to_value(&frame)
            .map_err(|e| RuntimeError::Other(format!("serialize device tunnel frame: {e}")))?;
        self.broker
            .notify_device(tenant_id, user_id, target_device_id, frame_val)
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))
    }

    async fn subscribe(&self) -> RuntimeResult<mpsc::Receiver<RelayedTunnelFrame>> {
        let initial_listener = self
            .broker
            .subscribe()
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))?;
        let broker = self.broker.clone();
        let (tx, rx) = mpsc::channel(256);
        tokio::spawn(async move {
            let mut listener = Some(initial_listener);
            let mut reconnect_attempt: u32 = 0;
            let mut seen = SeenJournalKeys::new(MAX_SEEN_JOURNAL_KEYS);

            loop {
                if tx.is_closed() {
                    break;
                }
                if listener.is_none() {
                    let delay =
                        super::pg_listen_reconnect_backoff(reconnect_attempt, broker.replica_id());
                    reconnect_attempt = reconnect_attempt.saturating_add(1);
                    tokio::select! {
                        biased;
                        _ = tx.closed() => break,
                        _ = tokio::time::sleep(delay) => {}
                    }
                    let sub_res = tokio::select! {
                        biased;
                        _ = tx.closed() => break,
                        res = broker.subscribe() => res,
                    };
                    match sub_res {
                        Ok(next_listener) => {
                            listener = Some(next_listener);
                            reconnect_attempt = 0;
                            match broker.recover_pending_journal(128).await {
                                Ok(recovered) if !recovered.is_empty() => {
                                    if !forward_resolved_frames(recovered, &mut seen, &tx).await {
                                        break;
                                    }
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    tracing::warn!(
                                        error = %err,
                                        "failed to recover durable device tunnel journal after reconnect"
                                    );
                                }
                            }
                        }
                        Err(reconn_err) => {
                            tracing::warn!(
                                error = %reconn_err,
                                attempt = reconnect_attempt,
                                "failed to reconnect device tunnel PG LISTEN; retrying with backoff"
                            );
                        }
                    }
                    continue;
                }

                let active = listener.as_mut().expect("listener connected above");
                tokio::select! {
                    biased;
                    _ = tx.closed() => break,
                    notification = active.try_recv() => {
                        match notification {
                            Ok(Some(notif)) => {
                                reconnect_attempt = 0;
                                match broker.resolve_notification(notif.payload()).await {
                                    Ok(Some(resolved)) => {
                                        if !forward_resolved_frames(vec![resolved], &mut seen, &tx).await {
                                            break;
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(err) => {
                                        tracing::warn!(
                                            error = %err,
                                            "ignoring undecodable or unresolved device tunnel NOTIFY payload"
                                        );
                                    }
                                }
                            }
                            Ok(None) => {
                                tracing::warn!(
                                    "device tunnel PG LISTEN connection lost; dropping listener and reconnecting"
                                );
                                listener = None;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "device tunnel PG LISTEN error; dropping listener and reconnecting"
                                );
                                // Never poll a broken PgListener again; drop it immediately so the
                                // reconnect branch establishes a fresh LISTEN connection.
                                listener = None;
                            }
                        }
                    }
                }
            }
        });
        Ok(rx)
    }
}

#[cfg(test)]
async fn drive_reconnect_loop<L, ConnectFn, ConnectFut, RecvFn, RecvFut, RecoverFn, RecoverFut>(
    mut listener: Option<L>,
    tx: mpsc::Sender<RelayedTunnelFrame>,
    backoff_fn: impl Fn(u32) -> std::time::Duration,
    mut connect: ConnectFn,
    mut recv: RecvFn,
    mut recover: RecoverFn,
) where
    ConnectFn: FnMut() -> ConnectFut,
    ConnectFut: std::future::Future<Output = Result<L, String>>,
    RecvFn: FnMut(&mut L) -> RecvFut,
    RecvFut: std::future::Future<Output = Result<Option<ResolvedTunnelFrame>, String>>,
    RecoverFn: FnMut() -> RecoverFut,
    RecoverFut: std::future::Future<Output = Result<Vec<ResolvedTunnelFrame>, String>>,
{
    let mut attempt: u32 = 0;
    let mut seen = SeenJournalKeys::new(MAX_SEEN_JOURNAL_KEYS);
    loop {
        if tx.is_closed() {
            break;
        }
        if listener.is_none() {
            let delay = backoff_fn(attempt);
            attempt = attempt.saturating_add(1);
            tokio::select! {
                biased;
                _ = tx.closed() => break,
                _ = tokio::time::sleep(delay) => {}
            }
            let next_res = tokio::select! {
                biased;
                _ = tx.closed() => break,
                res = connect() => res,
            };
            if let Ok(next) = next_res {
                listener = Some(next);
                attempt = 0;
                if let Ok(recovered) = recover().await {
                    if !forward_resolved_frames(recovered, &mut seen, &tx).await {
                        break;
                    }
                }
            }
            continue;
        }
        let active = listener.as_mut().expect("active listener");
        tokio::select! {
            biased;
            _ = tx.closed() => break,
            res = recv(active) => {
                match res {
                    Ok(Some(resolved)) => {
                        attempt = 0;
                        if !forward_resolved_frames(vec![resolved], &mut seen, &tx).await {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => {
                        listener = None;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tunnel_reconnect_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    fn sample_cancel(journal_key: Option<&str>, task_id: &str) -> ResolvedTunnelFrame {
        ResolvedTunnelFrame {
            journal_key: journal_key.map(str::to_string),
            envelope: TunnelBrokerEnvelope {
                origin_replica_id: "replica-peer".into(),
                tenant_id: "t1".into(),
                user_id: "u1".into(),
                target_device_id: "dev-1".into(),
                frame: serde_json::json!({
                    "type": "task_cancel",
                    "task_id": task_id,
                }),
            },
        }
    }

    #[test]
    fn seen_journal_keys_deduplicates_and_evicts_oldest_at_capacity() {
        let mut seen = SeenJournalKeys::new(3);
        assert!(seen.mark_if_unseen("k1"));
        assert!(!seen.mark_if_unseen("k1"));
        assert!(seen.mark_if_unseen("k2"));
        assert!(seen.mark_if_unseen("k3"));
        // Inserting k4 evicts k1 while retaining k2 and k3.
        assert!(seen.mark_if_unseen("k4"));
        assert!(!seen.mark_if_unseen("k2"));
        assert!(!seen.mark_if_unseen("k3"));
        assert!(!seen.mark_if_unseen("k4"));
        assert!(seen.mark_if_unseen("k1"));
    }

    #[tokio::test]
    async fn tunnel_reconnect_handles_ok_none_disconnect_dedupes_journal_and_cancels_stalled_connect(
    ) {
        let (tx, mut rx) = mpsc::channel(16);
        let dead_polls = Arc::new(AtomicUsize::new(0));
        let connect_attempts = Arc::new(AtomicUsize::new(0));
        let dead_polls_c = Arc::clone(&dead_polls);
        let connect_attempts_c = Arc::clone(&connect_attempts);

        // Listener state: (id, step)
        // id=0 delivers k-live then disconnects via Ok(None) (try_recv connection lost).
        // id=3 delivers nothing further and sleeps so we can verify recovery deduplication.
        let handle = tokio::spawn(async move {
            drive_reconnect_loop(
                Some((0usize, 0usize)),
                tx,
                |attempt| Duration::from_millis(5u64.saturating_mul(u64::from(attempt) + 1)),
                move || {
                    let n = connect_attempts_c.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if n < 2 {
                            Err("transient pg disconnect".to_string())
                        } else {
                            Ok((n + 1, 0))
                        }
                    }
                },
                move |state| {
                    let dead_polls = Arc::clone(&dead_polls_c);
                    let id = state.0;
                    let step = state.1;
                    state.1 += 1;
                    async move {
                        if id == 0 {
                            match step {
                                0 => Ok(Some(sample_cancel(Some("k-live"), "ctask-live-1"))),
                                1 => Ok(None), // PgListener::try_recv() connection-lost signal
                                _ => {
                                    dead_polls.fetch_add(1, Ordering::SeqCst);
                                    Err("polled dead listener".to_string())
                                }
                            }
                        } else {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            Ok(None)
                        }
                    }
                },
                || async {
                    // Journal still contains k-live (non-destructive!) plus new k-recovered.
                    Ok(vec![
                        sample_cancel(Some("k-live"), "ctask-live-1"),
                        sample_cancel(Some("k-recovered"), "ctask-recovered-2"),
                    ])
                },
            )
            .await;
        });

        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("live frame arrives")
            .expect("channel open");
        assert!(matches!(
            first.frame,
            DeviceTunnelFrame::TaskCancel { ref task_id } if task_id == "ctask-live-1"
        ));

        let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("recovered unseen frame arrives after Ok(None) disconnect")
            .expect("channel open");
        assert!(
            matches!(
                second.frame,
                DeviceTunnelFrame::TaskCancel { ref task_id } if task_id == "ctask-recovered-2"
            ),
            "duplicate k-live must be suppressed on reconnect; got {:?}",
            second.frame
        );
        assert_eq!(dead_polls.load(Ordering::SeqCst), 0);
        assert_eq!(connect_attempts.load(Ordering::SeqCst), 3);

        drop(rx);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("loop exits promptly when receiver closes")
            .expect("task join ok");

        // Verify a stalled connect() future is aborted immediately when tx closes.
        let (tx2, rx2) = mpsc::channel(4);
        let stalled_handle = tokio::spawn(async move {
            drive_reconnect_loop::<usize, _, _, _, _, _, _>(
                None,
                tx2,
                |_| Duration::from_millis(1),
                || async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok(1)
                },
                |_| async { Ok(None) },
                || async { Ok(Vec::new()) },
            )
            .await;
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(rx2);
        tokio::time::timeout(Duration::from_secs(1), stalled_handle)
            .await
            .expect("stalled subscribe/connect must exit promptly on shutdown")
            .expect("task join ok");
    }
}
