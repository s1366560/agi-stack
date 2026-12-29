//! Optional OTLP/HTTP JSON tracing exporter (`--features otel`) and honest startup
//! status logging (Engineering Call #5 / P1-C3).
//!
//! Uses only existing workspace dependencies (`agistack_net_guard::reqwest`,
//! `serde_json`, `tracing-subscriber`) with zero new crates so `--locked` offline
//! builds pass with both default features and `--features otel`.

use agistack_harness::profile::TelemetryProfileSection;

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
    Active {
        endpoint: String,
        service_name: String,
    },
}

pub(crate) fn evaluate_otel_startup(cfg: &OtelConfig, feature_compiled: bool) -> OtelStartupStatus {
    if !cfg.enabled {
        return OtelStartupStatus::DisabledByConfig;
    }
    if !feature_compiled {
        return OtelStartupStatus::DisabledFeatureNotCompiled;
    }
    match cfg
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(endpoint) => OtelStartupStatus::Active {
            endpoint: endpoint.to_string(),
            service_name: cfg.service_name.clone(),
        },
        None => OtelStartupStatus::DisabledMissingEndpoint,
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
        OtelStartupStatus::Active {
            endpoint,
            service_name,
        } => {
            tracing::info!(
                otel_enabled = true,
                service_name = %service_name,
                otlp_endpoint = %endpoint,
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
    fn evaluate_otel_startup_surfaces_missing_feature_and_missing_endpoint_honestly() {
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

        let active = OtelConfig {
            enabled: true,
            endpoint: Some("http://127.0.0.1:4318".into()),
            service_name: "agistack-cloud".into(),
        };
        assert_eq!(
            evaluate_otel_startup(&active, true),
            OtelStartupStatus::Active {
                endpoint: "http://127.0.0.1:4318".into(),
                service_name: "agistack-cloud".into(),
            }
        );
    }

    #[cfg(feature = "otel")]
    #[tokio::test]
    async fn otlp_json_layer_exports_redacted_resource_spans_to_mock_http_collector() {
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
            let span = tracing::info_span!(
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
}
