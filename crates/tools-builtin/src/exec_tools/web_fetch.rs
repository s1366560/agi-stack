//! Transport facts must never include request URLs, query parameters, upstream
//! body text, or untrusted DNS diagnostics in errors.
use agistack_core::ports::{CoreError, CoreResult};
use agistack_net_guard::{
    read_response_bytes_truncated, reqwest, BoundedBody, NetGuardError, NetGuardPolicy,
    NetworkPurpose, ValidatedHttpClient,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebFetchArgs {
    url: String,
    #[serde(default = "default_fetch_bytes")]
    max_bytes: usize,
}

fn default_fetch_bytes() -> usize {
    64 * 1024
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Policy,
    Resolve,
    Client,
    Connect,
    Send,
    Read,
}

#[derive(Serialize)]
struct TransportFailure {
    stage: Stage,
    retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    timed_out: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
}

impl TransportFailure {
    fn error(self) -> CoreError {
        let code = match self.stage {
            Stage::Policy | Stage::Resolve => "SSRF_DENIED",
            _ => "WEB_FETCH_FAILED",
        };
        CoreError::Tool(format!("{code}: {}", serde_json::json!(self)))
    }
}

fn preparation_failure(error: NetGuardError) -> CoreError {
    let (stage, retryable) = match error {
        NetGuardError::DnsLookupFailed { .. } | NetGuardError::NoResolvedAddresses { .. } => {
            (Stage::Resolve, true)
        }
        NetGuardError::ClientInit(_) => (Stage::Client, false),
        _ => (Stage::Policy, false),
    };
    TransportFailure {
        stage,
        retryable,
        timed_out: None,
        status: None,
    }
    .error()
}

fn send_failure(error: reqwest::Error) -> CoreError {
    TransportFailure {
        stage: if error.is_connect() {
            Stage::Connect
        } else {
            Stage::Send
        },
        retryable: error.is_connect() || error.is_timeout(),
        timed_out: Some(error.is_timeout()),
        status: None,
    }
    .error()
}

// Serialize the envelope first. A long body or URL cannot push status and
// truncation out of a spill's head preview or a short PTC receipt.
#[derive(Serialize)]
struct Page<'a> {
    status: u16,
    truncated: bool,
    transport: &'static str,
    body: std::borrow::Cow<'a, str>,
    url: &'a str,
}

fn page(url: &str, status: u16, bounded: BoundedBody) -> CoreResult<String> {
    serde_json::to_string(&Page {
        status,
        truncated: bounded.truncated,
        transport: "received",
        body: String::from_utf8_lossy(&bounded.bytes),
        url,
    })
    .map_err(|_| CoreError::Tool("WEB_FETCH_FAILED: response serialization".into()))
}

/// Validate and pin the target before issuing a bounded, single HTTP request.
pub async fn tool_web_fetch(input_json: &str) -> CoreResult<String> {
    let args: WebFetchArgs = serde_json::from_str(input_json).map_err(|_| {
        CoreError::ToolRejected(
            "invalid web_fetch args: expected url and optional max_bytes".into(),
        )
    })?;
    let cap = args.max_bytes.clamp(1024, 256 * 1024);
    let policy = NetGuardPolicy::global_for(NetworkPurpose::WebFetch)
        .with_timeout(Duration::from_secs(20))
        .with_connect_timeout(Duration::from_secs(10))
        .with_max_response_bytes(cap);
    let (client, parsed) = ValidatedHttpClient::new(policy)
        .prepare_url(&args.url)
        .await
        .map_err(preparation_failure)?;
    let resp = client.get(parsed).send().await.map_err(send_failure)?;
    let status = resp.status().as_u16();
    let bounded = read_response_bytes_truncated(resp, cap)
        .await
        .map_err(|_| {
            TransportFailure {
                stage: Stage::Read,
                retryable: true,
                timed_out: None,
                status: Some(status),
            }
            .error()
        })?;
    page(&args.url, status, bounded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[tokio::test]
    async fn s03_s10_connect_failure_reports_only_transport_facts() {
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = client
            .get(format!("http://{addr}/private?token=do-not-copy"))
            .send()
            .await
            .unwrap_err();
        let err = send_failure(err).to_string();
        assert!(
            err.contains("WEB_FETCH_FAILED")
                && err.contains("\"stage\":\"connect\"")
                && err.contains("\"retryable\":true")
        );
        assert!(
            !err.contains("private") && !err.contains("127.0.0.1") && !err.contains("do-not-copy")
        );
        let policy = preparation_failure(NetGuardError::InvalidUrl("private".into())).to_string();
        assert!(policy.contains("SSRF_DENIED") && policy.contains("\"retryable\":false"));
        assert!(!policy.contains("private"));
        let dns = preparation_failure(NetGuardError::DnsLookupFailed {
            host: "private".into(),
            detail: "private".into(),
        })
        .to_string();
        assert!(dns.contains("resolve") && !dns.contains("private"));
    }

    #[test]
    fn s04_s09_http_receipts_preserve_protocol_facts_in_spill_preview() {
        for (status, truncated) in [(200, false), (200, true), (403, false), (429, false)] {
            let text = page(
                "https://example.org/",
                status,
                BoundedBody {
                    bytes: vec![b'a'; 62941],
                    truncated,
                },
            )
            .unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["transport"], "received");
            assert_eq!(value["body"].as_str().unwrap().len(), 62941);
            assert!(text[..160].contains(&format!("\"status\":{status}")));
            assert!(text[..160].contains(&format!("\"truncated\":{truncated}")));
        }
    }
}
