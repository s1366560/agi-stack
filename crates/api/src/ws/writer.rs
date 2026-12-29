//! Outbound WebSocket writer task for `/api/v1/ws` with graceful shutdown flushing
//! and bounded RFC 6455 `Close(1001 Going Away)` framing.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agistack_contracts::ServerWireFrame;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures::stream::SplitSink;
use futures::SinkExt;
use tokio::sync::{mpsc, watch};

use super::{wait_closed, WS_MAX_MISSED_PONGS};

pub(super) const WS_GRACEFUL_CLOSE_TIMEOUT: Duration = Duration::from_millis(1500);
const WS_SHUTDOWN_FLUSH_BUDGET: Duration = Duration::from_millis(1000);
const WS_SHUTDOWN_CLOSE_CODE: u16 = 1001;
const WS_SHUTDOWN_CLOSE_REASON: &str = "server shutting down";

pub(super) enum OutboundWsMsg {
    Frame(ServerWireFrame),
    CloseAfterError(ServerWireFrame),
}

pub(super) fn server_shutdown_close_message() -> Message {
    Message::Close(Some(CloseFrame {
        code: WS_SHUTDOWN_CLOSE_CODE,
        reason: WS_SHUTDOWN_CLOSE_REASON.into(),
    }))
}

async fn flush_and_send_shutdown_close(
    sender: &mut SplitSink<WebSocket, Message>,
    out_rx: &mut mpsc::Receiver<OutboundWsMsg>,
) {
    let flush_deadline = tokio::time::Instant::now() + WS_SHUTDOWN_FLUSH_BUDGET;
    while let Ok(msg) = out_rx.try_recv() {
        let remaining = flush_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match msg {
            OutboundWsMsg::Frame(frame) => {
                if let Ok(json_text) = serde_json::to_string(&frame) {
                    if !matches!(
                        tokio::time::timeout(
                            remaining,
                            sender.send(Message::Text(json_text.into()))
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        return;
                    }
                }
            }
            OutboundWsMsg::CloseAfterError(frame) => {
                if let Ok(json_text) = serde_json::to_string(&frame) {
                    let _ = tokio::time::timeout(
                        remaining,
                        sender.send(Message::Text(json_text.into())),
                    )
                    .await;
                }
                break;
            }
        }
    }
    let close_budget = Duration::from_millis(450);
    let _ = tokio::time::timeout(close_budget, sender.send(server_shutdown_close_message())).await;
    let _ = tokio::time::timeout(Duration::from_millis(200), sender.flush()).await;
}

pub(super) fn spawn_ws_writer(
    mut sender: SplitSink<WebSocket, Message>,
    mut out_rx: mpsc::Receiver<OutboundWsMsg>,
    mut graceful_close_rx: watch::Receiver<bool>,
    missed_pongs: Arc<AtomicU8>,
    close_tx: Arc<watch::Sender<bool>>,
    ping_interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(ping_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                biased;
                _ = wait_closed(&mut graceful_close_rx) => {
                    flush_and_send_shutdown_close(&mut sender, &mut out_rx).await;
                    break;
                }
                maybe_msg = out_rx.recv() => {
                    match maybe_msg {
                        Some(OutboundWsMsg::Frame(frame)) => {
                            if let Ok(json_text) = serde_json::to_string(&frame) {
                                if sender.send(Message::Text(json_text.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Some(OutboundWsMsg::CloseAfterError(frame)) => {
                            if let Ok(json_text) = serde_json::to_string(&frame) {
                                let _ = sender.send(Message::Text(json_text.into())).await;
                            }
                            let _ = sender.send(Message::Close(None)).await;
                            break;
                        }
                        None => break,
                    }
                }
                _ = ticker.tick() => {
                    let missed = missed_pongs.fetch_add(1, Ordering::SeqCst);
                    if missed >= WS_MAX_MISSED_PONGS {
                        let _ = sender.send(Message::Close(None)).await;
                        break;
                    }
                    if sender.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = close_tx.send(true);
    })
}
