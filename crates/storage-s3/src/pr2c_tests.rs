//! TDD tests for PR-2C S3 resilience fixes (P2-13 truncated list without token & P1-O6/P2-5 stream idle timeout).

use std::time::Duration;

use agistack_core::ports::ObjectStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::{connect_with_config, S3Config};

async fn spawn_one_shot_http_server<F, Fut>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(tokio::net::TcpStream) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test s3 listener");
    let port = listener.local_addr().unwrap().port();
    let handler = std::sync::Arc::new(handler);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let h = std::sync::Arc::clone(&handler);
            tokio::spawn(async move {
                h(stream).await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}"), handle)
}

async fn read_request_head(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 1024];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Some(String::from_utf8_lossy(&buf[..pos + 4]).to_string());
        }
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

#[tokio::test]
async fn list_errors_when_truncated_without_next_continuation_token() {
    let (endpoint, handle) = spawn_one_shot_http_server(|mut stream| async move {
        let Some(head) = read_request_head(&mut stream).await else {
            return;
        };
        let first_line = head.lines().next().unwrap_or("");
        if first_line.starts_with("HEAD ") {
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes()).await;
            return;
        }
        // Return IsTruncated=true with NO NextContinuationToken!
        let xml = concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">"#,
            r#"<Name>bk-bucket</Name><Prefix>nightly/</Prefix><IsTruncated>true</IsTruncated>"#,
            r#"<Contents><Key>nightly/a.txt</Key><Size>5</Size></Contents>"#,
            r#"</ListBucketResult>"#
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
            xml.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    })
    .await;

    let mut cfg = S3Config::new("bk-bucket", "us-east-1", "ak", "sk");
    cfg.endpoint = Some(endpoint);
    cfg.force_path_style = true;
    cfg.ensure_bucket = false;
    let store = connect_with_config(&cfg).await.expect("connect");

    let err = store
        .list("nightly/")
        .await
        .expect_err("truncated S3 list without next_continuation_token must return Err");
    let msg = format!("{err}");
    assert!(
        msg.contains("next_continuation_token"),
        "expected next_continuation_token error, got: {msg}"
    );
    handle.abort();
}

#[tokio::test]
async fn get_to_file_and_get_bounded_fail_cleanly_on_stalled_stream_idle_timeout() {
    let (endpoint, handle) = spawn_one_shot_http_server(|mut stream| async move {
        let Some(head) = read_request_head(&mut stream).await else {
            return;
        };
        let first_line = head.lines().next().unwrap_or("");
        if first_line.starts_with("HEAD ") {
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes()).await;
            return;
        }
        // Send headers + first chunk, then stall the TCP socket indefinitely.
        let resp =
            "HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nConnection: close\r\n\r\npartial-chunk";
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
        tokio::time::sleep(Duration::from_secs(30)).await;
    })
    .await;

    let mut cfg = S3Config::new("bk-bucket", "us-east-1", "ak", "sk");
    cfg.endpoint = Some(endpoint);
    cfg.force_path_style = true;
    cfg.ensure_bucket = false;
    cfg.operation_timeout_ms = 10_000;
    cfg.stream_idle_timeout_ms = Some(200);
    let store = connect_with_config(&cfg).await.expect("connect");

    let dest = std::env::temp_dir().join(format!(
        "agistack-s3-pr2c-stalled-{}.bin",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&dest);
    let file_err = tokio::time::timeout(
        Duration::from_secs(2),
        store.get_to_file_bounded("nightly/stalled.bin", &dest, 1024 * 1024),
    )
    .await
    .expect("get_to_file_bounded must not hang past stream idle timeout")
    .expect_err("stalled stream must error");
    assert!(
        format!("{file_err}").to_ascii_lowercase().contains("idle")
            || format!("{file_err}")
                .to_ascii_lowercase()
                .contains("stalled")
            || format!("{file_err}")
                .to_ascii_lowercase()
                .contains("timed out"),
        "expected stream idle timeout error, got: {file_err}"
    );
    assert!(
        !dest.exists(),
        "partial destination file must be removed on stream idle timeout"
    );

    let mem_err = tokio::time::timeout(
        Duration::from_secs(2),
        store.get_bounded("nightly/stalled.bin", 1024 * 1024),
    )
    .await
    .expect("get_bounded must not hang past stream idle timeout")
    .expect_err("stalled get_bounded must error");
    assert!(
        format!("{mem_err}").to_ascii_lowercase().contains("idle")
            || format!("{mem_err}")
                .to_ascii_lowercase()
                .contains("stalled")
            || format!("{mem_err}")
                .to_ascii_lowercase()
                .contains("timed out"),
        "expected stream idle timeout error, got: {mem_err}"
    );
    handle.abort();
}
