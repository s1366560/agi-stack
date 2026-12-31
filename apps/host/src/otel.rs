//! Optional OTLP/HTTP JSON tracing exporter (`--features otel`) and honest startup
//! status logging (Engineering Call #5 / P1-C3).
//!
//! Uses only existing workspace dependencies (`agistack_net_guard::reqwest`,
//! `serde_json`, `tracing-subscriber`) with zero new crates so `--locked` offline
//! builds pass with both default features and `--features otel`.

use agistack_harness::profile::TelemetryProfileSection;
use agistack_net_guard::reqwest::Url;
use agistack_plugins::log_redact::redact_log_text;

#[cfg(feature = "otel")]
mod exporter;
#[cfg(feature = "otel")]
pub(crate) use exporter::{init_otel_layer, OtelGuard, OtlpJsonLayer};

#[cfg(not(feature = "otel"))]
/// No-op OTel guard when compiled without `--features otel`.
pub(crate) struct OtelGuard;

/// Resolved OpenTelemetry trace export configuration from profile + environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OtelConfig {
    pub enabled: bool,
    pub endpoint: Option<String>,
    pub service_name: String,
}

impl OtelConfig {
    pub(crate) fn from_profile_and_env(telemetry: &TelemetryProfileSection) -> Self {
        let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let service_name = std::env::var("OTEL_SERVICE_NAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "agistack-host".to_string());
        Self {
            enabled: telemetry.otel_enabled,
            endpoint,
            service_name,
        }
    }
}

/// Evaluated OTel startup state used to emit honest startup logs without pretending export is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OtelStartupStatus {
    DisabledByConfig,
    DisabledFeatureNotCompiled,
    DisabledMissingEndpoint,
    DisabledInvalidEndpoint {
        redacted_endpoint: String,
        reason: String,
    },
    Active {
        endpoint: String,
        service_name: String,
    },
}

fn validate_otlp_endpoint(raw: &str) -> Result<String, String> {
    let parsed = Url::parse(raw).map_err(|err| format!("invalid URL ({err})"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported scheme '{}' (expected http or https)",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none_or(|h| h.trim().is_empty()) {
        return Err("missing host in OTLP endpoint URL".to_string());
    }
    Ok(raw.to_string())
}

pub(crate) fn evaluate_otel_startup(cfg: &OtelConfig, feature_compiled: bool) -> OtelStartupStatus {
    if !cfg.enabled {
        return OtelStartupStatus::DisabledByConfig;
    }
    if !feature_compiled {
        return OtelStartupStatus::DisabledFeatureNotCompiled;
    }
    let Some(endpoint) = cfg
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return OtelStartupStatus::DisabledMissingEndpoint;
    };
    match validate_otlp_endpoint(endpoint) {
        Ok(valid) => OtelStartupStatus::Active {
            endpoint: valid,
            service_name: cfg.service_name.clone(),
        },
        Err(reason) => OtelStartupStatus::DisabledInvalidEndpoint {
            redacted_endpoint: redact_log_text(endpoint),
            reason,
        },
    }
}

pub(crate) fn emit_otel_startup_log(status: &OtelStartupStatus) {
    match status {
        OtelStartupStatus::DisabledByConfig => {}
        OtelStartupStatus::DisabledFeatureNotCompiled => {
            tracing::warn!(
                otel_enabled = true,
                compiled_feature = false,
                "host.telemetry.otel_enabled=true, but agistack-host was built without `--features otel`; OTLP trace export is DISABLED"
            );
        }
        OtelStartupStatus::DisabledMissingEndpoint => {
            tracing::warn!(
                otel_enabled = true,
                compiled_feature = true,
                "host.telemetry.otel_enabled=true, but OTEL_EXPORTER_OTLP_ENDPOINT is unset or empty; OTLP trace export is DISABLED"
            );
        }
        OtelStartupStatus::DisabledInvalidEndpoint {
            redacted_endpoint,
            reason,
        } => {
            tracing::warn!(
                otel_enabled = true,
                compiled_feature = true,
                otlp_endpoint = %redacted_endpoint,
                reason = %reason,
                "host.telemetry.otel_enabled=true, but OTEL_EXPORTER_OTLP_ENDPOINT is invalid; OTLP trace export is DISABLED"
            );
        }
        OtelStartupStatus::Active {
            endpoint,
            service_name,
        } => {
            let safe_endpoint = redact_log_text(endpoint);
            tracing::info!(
                otel_enabled = true,
                service_name = %service_name,
                otlp_endpoint = %safe_endpoint,
                "enabled non-blocking OTLP/HTTP JSON trace exporter"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::HostProfile;
    use crate::wiring::load_runtime_profile;

    #[test]
    fn cloud_profile_yaml_has_honest_otel_enabled_false_default() {
        let cfg = load_runtime_profile(HostProfile::Cloud).expect("load cloud profile");
        assert!(
            !cfg.host.telemetry.otel_enabled,
            "profiles/cloud.yaml must default host.telemetry.otel_enabled to false"
        );
    }

    #[test]
    fn evaluate_otel_startup_surfaces_missing_feature_missing_endpoint_and_invalid_scheme() {
        let disabled = OtelConfig {
            enabled: false,
            endpoint: Some("http://127.0.0.1:4318".into()),
            service_name: "agistack-host".into(),
        };
        assert_eq!(
            evaluate_otel_startup(&disabled, true),
            OtelStartupStatus::DisabledByConfig
        );

        let enabled_no_feature = OtelConfig {
            enabled: true,
            endpoint: Some("http://127.0.0.1:4318".into()),
            service_name: "agistack-host".into(),
        };
        assert_eq!(
            evaluate_otel_startup(&enabled_no_feature, false),
            OtelStartupStatus::DisabledFeatureNotCompiled
        );

        let enabled_no_endpoint = OtelConfig {
            enabled: true,
            endpoint: None,
            service_name: "agistack-host".into(),
        };
        assert_eq!(
            evaluate_otel_startup(&enabled_no_endpoint, true),
            OtelStartupStatus::DisabledMissingEndpoint
        );

        for bad_endpoint in [
            "file:///etc/passwd",
            "ftp://user:opaque_ftp_pw@collector.local:4318",
            "gopher://127.0.0.1:4318",
            "not-a-valid-url",
        ] {
            let invalid = OtelConfig {
                enabled: true,
                endpoint: Some(bad_endpoint.into()),
                service_name: "agistack-host".into(),
            };
            match evaluate_otel_startup(&invalid, true) {
                OtelStartupStatus::DisabledInvalidEndpoint {
                    redacted_endpoint, ..
                } => {
                    assert!(
                        !redacted_endpoint.contains("opaque_ftp_pw"),
                        "invalid endpoint diagnostics must redact URI credentials: {redacted_endpoint}"
                    );
                }
                other => {
                    panic!("expected DisabledInvalidEndpoint for '{bad_endpoint}', got {other:?}")
                }
            }
        }

        let active = OtelConfig {
            enabled: true,
            endpoint: Some("https://collector.internal:4318".into()),
            service_name: "agistack-cloud".into(),
        };
        assert_eq!(
            evaluate_otel_startup(&active, true),
            OtelStartupStatus::Active {
                endpoint: "https://collector.internal:4318".into(),
                service_name: "agistack-cloud".into(),
            }
        );
    }

    #[cfg(feature = "otel")]
    #[tokio::test]
    async fn otlp_json_layer_exports_redacted_resource_spans_and_skips_http_client_targets() {
        use std::sync::Arc;
        use std::time::Duration;

        use axum::extract::State;
        use axum::http::StatusCode;
        use axum::routing::post;
        use axum::Router;
        use serde_json::Value;
        use tokio::sync::{Mutex, Notify};
        use tracing_subscriber::layer::SubscriberExt;

        type MockCollectorState = (Arc<Mutex<Vec<Value>>>, Arc<Notify>);

        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::new(Notify::new());
        let cap_state = Arc::clone(&captured);
        let recv_state = Arc::clone(&received);

        let mock_app =
            Router::new()
                .route(
                    "/v1/traces",
                    post(
                        |State((cap, notify)): State<MockCollectorState>,
                         body: axum::body::Bytes| async move {
                            let parsed: Value = serde_json::from_slice(&body)
                                .expect("mock collector must receive valid OTLP JSON");
                            cap.lock().await.push(parsed);
                            notify.notify_waiters();
                            StatusCode::OK
                        },
                    ),
                )
                .with_state((cap_state, recv_state));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        let (layer, guard) = init_otel_layer(format!("http://{addr}"), "agistack-host-test".into());
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            // Internal HTTP client / TLS / runtime targets must be skipped (anti-loop).
            let reqwest_span = tracing::info_span!(target: "reqwest::connect", "reqwest.connect");
            let _r = reqwest_span.enter();
            drop(_r);
            let hyper_span = tracing::info_span!(target: "hyper_util::client", "hyper.client");
            let _h = hyper_span.enter();
            drop(_h);
            let h2_span = tracing::info_span!(target: "h2::codec", "h2.frame");
            let _h2 = h2_span.enter();
            drop(_h2);
            let rustls_span = tracing::info_span!(target: "rustls::conn", "rustls.handshake");
            let _tls = rustls_span.enter();
            drop(_tls);

            let span = tracing::info_span!(
                target: "agistack::http",
                "http.request",
                http_method = "POST",
                api_key = "opaque_otel_secret_value",
                detail = "Bearer opaque_otel_bearer_token"
            );
            let _entered = span.enter();
        });

        let notified = received.notified();
        guard.flush().await;
        tokio::time::timeout(Duration::from_secs(3), notified)
            .await
            .expect("mock OTLP collector must receive POST /v1/traces");

        let payloads = captured.lock().await;
        assert!(!payloads.is_empty());
        let raw_json = serde_json::to_string(&payloads[0]).unwrap();
        assert!(
            !raw_json.contains("opaque_otel_secret_value"),
            "api_key leaked into OTLP export: {raw_json}"
        );
        assert!(
            !raw_json.contains("opaque_otel_bearer_token"),
            "bearer token leaked into OTLP export: {raw_json}"
        );
        let spans = payloads[0]["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .expect("OTLP payload must contain resourceSpans[0].scopeSpans[0].spans");
        assert!(
            spans.iter().any(|s| s["name"] == "http.request"),
            "exported spans must include 'http.request': {raw_json}"
        );
        for skipped in [
            "reqwest.connect",
            "hyper.client",
            "h2.frame",
            "rustls.handshake",
        ] {
            assert!(
                !spans.iter().any(|s| s["name"] == skipped),
                "internal HTTP/TLS span '{skipped}' must be filtered out: {raw_json}"
            );
        }
        let span_obj = spans.iter().find(|s| s["name"] == "http.request").unwrap();
        let attrs = span_obj["attributes"].as_array().unwrap();
        assert!(attrs
            .iter()
            .any(|a| { a["key"] == "http_method" && a["value"]["stringValue"] == "POST" }));
        assert!(attrs.iter().any(|a| {
            a["key"] == "api_key"
                && a["value"]["stringValue"] == agistack_plugins::log_redact::REDACTED
        }));

        server.abort();
    }

    #[cfg(feature = "otel")]
    #[test]
    fn otlp_exporter_redacts_error_credentials_and_filters_client_targets() {
        let formatted = exporter::format_export_error(
            "error sending request for url (http://admin:opaque_otlp_pw_999@collector.local:4318/v1/traces): Authorization: Bearer opaque_tok_888",
        );
        assert!(
            !formatted.contains("opaque_otlp_pw_999"),
            "URI password leaked in export error: {formatted}"
        );
        assert!(
            !formatted.contains("opaque_tok_888"),
            "bearer token leaked in export error: {formatted}"
        );

        for skip in [
            "reqwest",
            "reqwest::connect",
            "hyper::proto::h1",
            "hyper_util::client",
            "h2::codec",
            "rustls::client",
            "tower::buffer",
            "tower_http::trace",
            "want",
            "mio::poll",
        ] {
            assert!(
                exporter::should_skip_otel_target(skip),
                "expected target '{skip}' to be skipped"
            );
        }
        for keep in ["agistack_host", "agistack::http", "agistack_api::routes"] {
            assert!(
                !exporter::should_skip_otel_target(keep),
                "expected target '{keep}' to be kept"
            );
        }
    }

    #[cfg(feature = "otel")]
    #[tokio::test]
    async fn otlp_guard_drop_shuts_down_exporter_even_when_span_channel_is_saturated() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        use tracing_subscriber::layer::SubscriberExt;

        // Bind a listener that accepts TCP connections and stalls indefinitely so the
        // exporter task blocks in export_batch while we saturate the mpsc span channel.
        let stall_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = stall_listener.local_addr().unwrap();
        let _accept_hold = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = stall_listener.accept().await {
                held.push(sock);
            }
        });

        let (layer, guard) = init_otel_layer(format!("http://{addr}"), "agistack-sat-test".into());
        let (stopped, stopped_notify) = guard.shutdown_handles();
        let subscriber = tracing_subscriber::registry().with(layer);

        // Push well beyond SPAN_CHANNEL_CAPACITY so the mpsc channel is 100% saturated.
        tracing::subscriber::with_default(subscriber, || {
            for i in 0..(exporter::SPAN_CHANNEL_CAPACITY + 256) {
                let s = tracing::info_span!(target: "agistack::sat", "sat.span", idx = i as u64);
                let _e = s.enter();
            }
        });

        // Dropping guard must still shut down the exporter cleanly via watch channel!
        let notified = stopped_notify.notified();
        drop(guard);
        if !stopped.load(Ordering::Acquire) {
            tokio::time::timeout(Duration::from_secs(5), notified)
                .await
                .expect(
                    "exporter task must exit cleanly via watch shutdown even on saturated queue",
                );
        }
        assert!(stopped.load(Ordering::Acquire));
    }
}
