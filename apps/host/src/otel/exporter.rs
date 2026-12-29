//! Non-blocking OTLP/HTTP JSON span exporter (`--features otel`).
//!
//! Captures finished tracing spans into a bounded mpsc channel (dropping spans with
//! an atomic counter when saturated so a slow collector never stalls the Host) and
//! posts standard OTLP/HTTP JSON (`POST {endpoint}/v1/traces`, `resourceSpans`) via
//! `agistack_net_guard::reqwest::Client`.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agistack_net_guard::reqwest;
use agistack_plugins::log_redact::{is_sensitive_field_name, redact_log_text, REDACTED};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::Subscriber;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

const SPAN_CHANNEL_CAPACITY: usize = 1_024;
const EXPORT_BATCH_SIZE: usize = 64;
const EXPORT_FLUSH_INTERVAL: Duration = Duration::from_secs(1);
const EXPORT_HTTP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
struct SpanData {
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    name: String,
    start_time_unix_nano: u128,
    attributes: BTreeMap<String, Value>,
}

#[derive(Debug, Clone)]
struct FinishedSpan {
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    name: String,
    start_time_unix_nano: u128,
    end_time_unix_nano: u128,
    attributes: BTreeMap<String, Value>,
}

enum ExportCommand {
    Span(FinishedSpan),
    #[cfg(test)]
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

fn now_unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn new_trace_id_hex() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn new_span_id_hex() -> String {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let mut out = String::with_capacity(16);
    for b in &bytes[..8] {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

struct RedactingOtelVisitor<'a> {
    attrs: &'a mut BTreeMap<String, Value>,
}

impl RedactingOtelVisitor<'_> {
    fn insert_text(&mut self, field: &Field, raw: &str) {
        let name = field.name();
        let val = if is_sensitive_field_name(name) {
            REDACTED.to_string()
        } else {
            redact_log_text(raw)
        };
        self.attrs.insert(name.to_string(), Value::String(val));
    }

    fn insert_scalar(&mut self, field: &Field, value: Value) {
        let name = field.name();
        if is_sensitive_field_name(name) {
            self.attrs
                .insert(name.to_string(), Value::String(REDACTED.to_string()));
        } else {
            self.attrs.insert(name.to_string(), value);
        }
    }
}

impl Visit for RedactingOtelVisitor<'_> {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert_scalar(field, Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert_scalar(field, Value::Number(value.into()));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        if let Some(num) = serde_json::Number::from_f64(value) {
            self.insert_scalar(field, Value::Number(num));
        } else {
            self.insert_text(field, &value.to_string());
        }
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert_scalar(field, Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert_text(field, value);
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.insert_text(field, &value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if is_sensitive_field_name(field.name()) {
            self.insert_text(field, "");
        } else {
            let rendered = format!("{value:?}");
            self.insert_text(field, &rendered);
        }
    }
}

/// Non-blocking `tracing_subscriber::Layer` forwarding finished spans to a background OTLP exporter.
pub(crate) struct OtlpJsonLayer {
    tx: mpsc::Sender<ExportCommand>,
    dropped: Arc<AtomicU64>,
}

impl<S> Layer<S> for OtlpJsonLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let (trace_id, parent_span_id) = span
            .parent()
            .and_then(|parent| {
                parent
                    .extensions()
                    .get::<SpanData>()
                    .map(|p| (p.trace_id.clone(), Some(p.span_id.clone())))
            })
            .unwrap_or_else(|| (new_trace_id_hex(), None));

        let mut map = BTreeMap::new();
        let mut visitor = RedactingOtelVisitor { attrs: &mut map };
        attrs.record(&mut visitor);

        let data = SpanData {
            trace_id,
            span_id: new_span_id_hex(),
            parent_span_id,
            name: attrs.metadata().name().to_string(),
            start_time_unix_nano: now_unix_nanos(),
            attributes: map,
        };
        span.extensions_mut().insert(data);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut exts = span.extensions_mut();
        if let Some(data) = exts.get_mut::<SpanData>() {
            let mut visitor = RedactingOtelVisitor {
                attrs: &mut data.attributes,
            };
            values.record(&mut visitor);
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        let data = span.extensions_mut().remove::<SpanData>();
        let Some(data) = data else {
            return;
        };
        let finished = FinishedSpan {
            trace_id: data.trace_id,
            span_id: data.span_id,
            parent_span_id: data.parent_span_id,
            name: data.name,
            start_time_unix_nano: data.start_time_unix_nano,
            end_time_unix_nano: now_unix_nanos(),
            attributes: data.attributes,
        };
        if self.tx.try_send(ExportCommand::Span(finished)).is_err() {
            let total = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if total == 1 || total.is_multiple_of(100) {
                eprintln!("agistack-host otel exporter queue saturated; dropped_spans={total}");
            }
        }
    }
}

/// Handle managing the background OTLP exporter task lifecycle.
pub(crate) struct OtelGuard {
    tx: mpsc::Sender<ExportCommand>,
}

impl OtelGuard {
    #[cfg(test)]
    pub(crate) async fn flush(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.tx.send(ExportCommand::Flush(ack_tx)).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(4), ack_rx).await;
        }
    }
}

impl Drop for OtelGuard {
    fn drop(&mut self) {
        let (ack_tx, _ack_rx) = oneshot::channel();
        let _ = self.tx.try_send(ExportCommand::Shutdown(ack_tx));
    }
}

fn otlp_attribute(key: &str, value: &Value) -> Value {
    let any_val = match value {
        Value::Bool(b) => json!({ "boolValue": b }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                json!({ "intValue": i.to_string() })
            } else if let Some(u) = n.as_u64() {
                json!({ "intValue": u.to_string() })
            } else if let Some(f) = n.as_f64() {
                json!({ "doubleValue": f })
            } else {
                json!({ "stringValue": n.to_string() })
            }
        }
        Value::String(s) => json!({ "stringValue": s }),
        other => json!({ "stringValue": other.to_string() }),
    };
    json!({ "key": key, "value": any_val })
}

fn build_otlp_payload(service_name: &str, batch: &[FinishedSpan]) -> Value {
    let spans: Vec<Value> = batch
        .iter()
        .map(|s| {
            let attrs: Vec<Value> = s
                .attributes
                .iter()
                .map(|(k, v)| otlp_attribute(k, v))
                .collect();
            let mut obj = json!({
                "traceId": s.trace_id,
                "spanId": s.span_id,
                "name": s.name,
                "kind": 1,
                "startTimeUnixNano": s.start_time_unix_nano.to_string(),
                "endTimeUnixNano": s.end_time_unix_nano.to_string(),
                "attributes": attrs,
            });
            if let Some(ref parent) = s.parent_span_id {
                obj["parentSpanId"] = Value::String(parent.clone());
            }
            obj
        })
        .collect();

    json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [
                    {
                        "key": "service.name",
                        "value": { "stringValue": service_name }
                    }
                ]
            },
            "scopeSpans": [{
                "scope": {
                    "name": "agistack-host"
                },
                "spans": spans
            }]
        }]
    })
}

async fn export_batch(
    client: &reqwest::Client,
    url: &str,
    service_name: &str,
    batch: &mut Vec<FinishedSpan>,
) {
    if batch.is_empty() {
        return;
    }
    let payload = build_otlp_payload(service_name, batch);
    batch.clear();
    let res = client
        .post(url)
        .timeout(EXPORT_HTTP_TIMEOUT)
        .header("content-type", "application/json")
        .json(&payload)
        .send()
        .await;
    if let Err(err) = res {
        eprintln!("agistack-host otel OTLP export failed: {err}");
    }
}

fn resolve_traces_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/traces") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1/traces")
    }
}

/// Spawn the background OTLP/HTTP JSON exporter task and return `(OtlpJsonLayer, OtelGuard)`.
pub(crate) fn init_otel_layer(
    endpoint: String,
    service_name: String,
) -> (OtlpJsonLayer, OtelGuard) {
    let (tx, mut rx) = mpsc::channel::<ExportCommand>(SPAN_CHANNEL_CAPACITY);
    let url = resolve_traces_url(&endpoint);
    let client = reqwest::Client::builder()
        .timeout(EXPORT_HTTP_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    tokio::spawn(async move {
        let mut batch = Vec::with_capacity(EXPORT_BATCH_SIZE);
        let mut tick = tokio::time::interval(EXPORT_FLUSH_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    match cmd {
                        Some(ExportCommand::Span(span)) => {
                            batch.push(span);
                            if batch.len() >= EXPORT_BATCH_SIZE {
                                export_batch(&client, &url, &service_name, &mut batch).await;
                            }
                        }
                        #[cfg(test)]
                        Some(ExportCommand::Flush(ack)) => {
                            export_batch(&client, &url, &service_name, &mut batch).await;
                            let _ = ack.send(());
                        }
                        Some(ExportCommand::Shutdown(ack)) => {
                            export_batch(&client, &url, &service_name, &mut batch).await;
                            let _ = ack.send(());
                            break;
                        }
                        None => {
                            export_batch(&client, &url, &service_name, &mut batch).await;
                            break;
                        }
                    }
                }
                _ = tick.tick() => {
                    export_batch(&client, &url, &service_name, &mut batch).await;
                }
            }
        }
    });

    (
        OtlpJsonLayer {
            tx: tx.clone(),
            dropped: Arc::new(AtomicU64::new(0)),
        },
        OtelGuard { tx },
    )
}
