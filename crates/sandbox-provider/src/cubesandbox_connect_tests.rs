use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agistack_runtime::SandboxExecRequest;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use serde_json::{json, Value};

use crate::cubesandbox_connect::Decoder;
use crate::cubesandbox_http::{
    stream_and_parse_envd_process, EnvdStreamOutcome, MAX_CUBE_JSON_BYTES,
};
use crate::cubesandbox_parse::ParsedEnvdExec;
use crate::{CloudSandboxProvider, CubeSandboxConfig, CubeSandboxProvider, SandboxCreateSpec};

pub(crate) fn decode_start(body: &[u8]) -> Value {
    assert!(body.len() >= 5);
    assert_eq!(body[0], 0);
    assert_eq!(
        u32::from_be_bytes(body[1..5].try_into().unwrap()) as usize,
        body.len() - 5
    );
    serde_json::from_slice(&body[5..]).unwrap()
}

fn frame(flags: u8, data: Value) -> Vec<u8> {
    let payload = serde_json::to_vec(&data).unwrap();
    let mut out = vec![flags];
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    out
}

#[tokio::test]
async fn start_uses_one_connect_request_and_reads_framed_exit() {
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let failed_exit = frame(
        0,
        json!({
            "event": {"end":{"exitCode":7,"exited":true,"status":"exit status 7","error":"exit status 7"}}
        }),
    );
    let wire = [
        frame(0, json!({"event":{"start":{"pid":99}}})),
        frame(0, json!({"event":{"data":{"stdout":"aGVsbG8K"}}})),
        frame(0, json!({"event":{"data":{"stderr":"ZXJy"}}})),
        failed_exit,
        trailer(),
    ]
    .concat();
    let app = Router::new()
        .route(
            "/sandboxes",
            post(|headers: HeaderMap, Json(_): Json<Value>| async move {
                assert_eq!(headers["x-api-key"], "control-plane-only");
                assert_eq!(headers["authorization"], "Bearer control-plane-only");
                assert!(!headers.contains_key("x-access-token"));
                Json(json!({"sandboxID":"qa-connect","envdAccessToken":"fixture"}))
            }),
        )
        .route("/health", get(|| async { StatusCode::NO_CONTENT }))
        .route(
            "/process.Process/Start",
            post(move |headers: HeaderMap, body: Bytes| {
                calls.fetch_add(1, Ordering::SeqCst);
                let wire = wire.clone();
                async move {
                    if headers["content-type"] != "application/connect+json" {
                        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
                    }
                    assert_eq!(headers["connect-protocol-version"], "1");
                    assert_eq!(headers["host"], "49983-qa-connect.cube.app");
                    assert_eq!(headers["x-access-token"], "fixture");
                    assert!(!headers.contains_key("x-api-key"));
                    assert_eq!(headers["authorization"], "Basic cm9vdDo=");
                    let request = decode_start(&body);
                    assert!(request["tag"]
                        .as_str()
                        .unwrap()
                        .starts_with("agistack-exec-"));
                    assert_eq!(request["process"]["cmd"], "/bin/bash");
                    assert_eq!(request["process"]["cwd"], "/workspace");
                    assert!(request.get("user").is_none());
                    let headers = [("content-type", "application/connect+json; charset=utf-8")];
                    (headers, wire).into_response()
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = CubeSandboxProvider::new(CubeSandboxConfig {
        api_url: format!("http://127.0.0.1:{port}"),
        api_key: Some("control-plane-only".into()),
        proxy_node_ip: Some("127.0.0.1".into()),
        proxy_port: port,
        ..Default::default()
    })
    .unwrap();
    let sandbox = provider
        .create_sandbox(SandboxCreateSpec {
            tenant_id: "tenant".into(),
            session_id: "session".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let result = provider
        .exec(
            &sandbox.sandbox_id,
            SandboxExecRequest {
                command: "echo".into(),
                ..Default::default()
            },
        )
        .await;
    server.abort();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let result = result.unwrap();
    assert_eq!(result.exit_code, 7);
    assert_eq!(result.stdout, "hello\n");
    assert_eq!(result.stderr, "err");
}

fn decode_chunks(chunks: &[&[u8]], limit: usize) -> Result<ParsedEnvdExec, &'static str> {
    let mut decoder = Decoder::default();
    for chunk in chunks {
        decoder.push(chunk, limit)?;
    }
    decoder.finish(limit)
}

fn started() -> Vec<u8> {
    frame(0, json!({"event":{"start":{"pid":42}}}))
}

fn ended() -> Vec<u8> {
    // ProtoJSON can omit an exitCode of zero.
    frame(0, json!({"event":{"end":{"exited":true}}}))
}

fn trailer() -> Vec<u8> {
    frame(2, json!({}))
}

#[test]
fn every_http_split_and_split_utf8_output_preserve_zero_exit() {
    let bytes = "中".as_bytes();
    let b64 = base64::engine::general_purpose::STANDARD;
    let wire = [
        started(),
        frame(
            0,
            json!({"event":{"data":{"stdout":b64.encode(&bytes[..1])}}}),
        ),
        frame(0, json!({"event":{"keepalive":{}}})),
        frame(
            0,
            json!({"event":{"data":{"stdout":b64.encode(&bytes[1..])}}}),
        ),
        ended(),
        trailer(),
    ]
    .concat();
    for split in 0..=wire.len() {
        let result = decode_chunks(&[&wire[..split], &wire[split..]], 3).unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "中");
        assert!(!result.stdout_truncated);
    }
    let small = decode_chunks(&wire.chunks(1).collect::<Vec<_>>(), 2).unwrap();
    assert!(small.stdout_truncated);
    assert!(small.stdout.is_empty());
}

#[test]
fn large_output_truncates_per_channel_and_preserves_exit() {
    let large = base64::engine::general_purpose::STANDARD.encode("A".repeat(8192));
    let result = decode_chunks(
        &[
            &started(),
            &frame(0, json!({"event":{"data":{"stdout":large}}})),
            &frame(0, json!({"event":{"data":{"stderr":"ZXJy"}}})),
            &frame(0, json!({"event":{"end":{"exitCode":17,"exited":true}}})),
            &trailer(),
        ],
        1024,
    )
    .unwrap();
    assert_eq!(result.stdout, "A".repeat(1024));
    assert!(result.stdout_truncated);
    assert_eq!(result.stderr, "err");
    assert!(!result.stderr_truncated);
    assert_eq!(result.exit_code, 17);
}

#[test]
fn invalid_flags_and_oversized_length_fail_before_payload_arrives() {
    for (flags, len) in [
        (0, 0u32),
        (0, MAX_CUBE_JSON_BYTES as u32 + 1),
        (2, u32::MAX),
        (1, 5),
        (4, 5),
    ] {
        let mut decoder = Decoder::default();
        decoder.push(&[flags], 1024).unwrap();
        assert!(decoder.push(&len.to_be_bytes(), 1024).is_err());
    }
}

#[test]
fn incomplete_or_invalid_process_does_not_report_success() {
    let good = [started(), ended(), trailer()].concat();
    for cut in 0..good.len() {
        assert!(decode_chunks(&[&good[..cut]], 1024).is_err());
    }
    for extra in [
        trailer(),
        [started(), trailer()].concat(),
        [ended(), trailer()].concat(),
        [started(), frame(0, json!({"event":{"end":{}}})), trailer()].concat(),
        [
            started(),
            frame(0, json!({"event":{"end":{"exitCode":0, "exited":false}}})),
            trailer(),
        ]
        .concat(),
        [started(), started(), ended(), trailer()].concat(),
        [
            started(),
            frame(0, json!({"event":{"end":{"error":"fail"}}})),
            trailer(),
        ]
        .concat(),
        [
            started(),
            frame(0, json!({"event":{"data":{"stderr":"?"}}})),
            ended(),
            trailer(),
        ]
        .concat(),
        [started(), ended(), ended(), trailer()].concat(),
        [good, trailer()].concat(),
    ] {
        assert!(decode_chunks(&[&extra], 1024).is_err());
    }
}

#[tokio::test]
async fn end_stream_error_is_sanitized_and_does_not_request_fallback_execution() {
    let wire = [
        started(),
        ended(),
        frame(
            2,
            json!({"error":{"code":"internal","message":"sensitive detail"}}),
        ),
    ]
    .concat();
    let response = axum::http::Response::builder()
        .header("content-type", "application/connect+json")
        .body(reqwest::Body::from(wire))
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    let outcome = stream_and_parse_envd_process(response.into(), deadline, 1024).await;
    let EnvdStreamOutcome::Execution(message) = outcome else {
        panic!("expected non-retryable execution error");
    };
    assert!(message.contains("EndStream"));
    assert!(!message.contains("sensitive"));
}

#[tokio::test]
async fn timeout_while_waiting_for_partial_frame_keeps_pid_for_send_signal() {
    use tokio::io::AsyncWriteExt;
    use tokio_util::io::ReaderStream;

    let (mut writer, reader) = tokio::io::duplex(1024);
    writer.write_all(&started()).await.unwrap();
    writer.write_all(&ended()[..3]).await.unwrap();
    let response = axum::http::Response::builder()
        .header("content-type", "application/connect+json")
        .body(reqwest::Body::wrap_stream(ReaderStream::new(reader)))
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(50);
    let outcome = stream_and_parse_envd_process(response.into(), deadline, 1024).await;
    assert!(matches!(
        outcome,
        EnvdStreamOutcome::TimedOut {
            observed_pid: Some(42)
        }
    ));
}
