//! Remote signed market index fetching with fail-closed official v2 fallback
//! strictly on HTTP 404/410 for the pinned official v3 index.
use super::*;

const OFFICIAL_V2_FALLBACK_URL: &str = "https://s1366560.github.io/agi-stack/v2/index.json";
pub(super) const OFFICIAL_V1_FALLBACK_URL: &str = "https://s1366560.github.io/agi-stack/index.json";

pub(super) const LEGACY_GITHUB_MARKET_INDEX_URLS: &[&str] = &[
    "https://s1366560.github.io/agi-demos/index.json",
    OFFICIAL_V1_FALLBACK_URL,
    OFFICIAL_V2_FALLBACK_URL,
];

enum FetchBytesError {
    HttpStatus { status: u16, message: String },
    Other(String),
}

impl FetchBytesError {
    fn into_message(self) -> String {
        match self {
            Self::HttpStatus { message, .. } | Self::Other(message) => message,
        }
    }
}

/// Only the exact verified official v3 market source is eligible for signed
/// official v2 fallback when `/v3/index.json` responds with HTTP 404 or 410.
pub(super) fn official_fallback_url(idx: &MarketIndexConfig) -> Option<&'static str> {
    let official = default_github_index();
    if idx.id == official.id
        && idx.kind == official.kind
        && idx.url == official.url
        && idx.public_key.is_some()
        && idx.public_key == official.public_key
    {
        Some(OFFICIAL_V2_FALLBACK_URL)
    } else {
        None
    }
}

impl PluginMarketService {
    #[cfg(test)]
    pub(super) async fn fetch_remote_index(
        &self,
        idx: &MarketIndexConfig,
    ) -> Result<
        (
            Vec<MarketPluginSummary>,
            Vec<crate::compat_resolver::HostReleaseBaseline>,
        ),
        String,
    > {
        self.fetch_remote_index_with_baselines(idx, market_net_guard_policy())
            .await
    }

    pub(super) async fn fetch_remote_index_with_baselines(
        &self,
        idx: &MarketIndexConfig,
        policy: NetGuardPolicy,
    ) -> Result<
        (
            Vec<MarketPluginSummary>,
            Vec<crate::compat_resolver::HostReleaseBaseline>,
        ),
        String,
    > {
        self.fetch_remote_index_with_fallback(idx, policy, official_fallback_url(idx))
            .await
    }

    pub(super) async fn fetch_remote_index_with_fallback(
        &self,
        idx: &MarketIndexConfig,
        policy: NetGuardPolicy,
        fallback_url: Option<&str>,
    ) -> Result<
        (
            Vec<MarketPluginSummary>,
            Vec<crate::compat_resolver::HostReleaseBaseline>,
        ),
        String,
    > {
        let guard = ValidatedHttpClient::new(policy);
        let (effective_url, raw_bytes) =
            match fetch_index_bytes(&guard, &idx.url, MARKET_MAX_INDEX_BYTES).await {
                Ok(bytes) => (idx.url.as_str(), bytes),
                Err(FetchBytesError::HttpStatus {
                    status: 404 | 410,
                    message,
                }) => {
                    if let Some(fallback_url) = fallback_url {
                        let bytes = fetch_index_bytes(&guard, fallback_url, MARKET_MAX_INDEX_BYTES)
                            .await
                            .map_err(FetchBytesError::into_message)?;
                        (fallback_url, bytes)
                    } else {
                        return Err(message);
                    }
                }
                Err(err) => return Err(err.into_message()),
            };

        let mut signature = None;
        if let Some(expected_pk) = idx.public_key.as_deref() {
            let sig_url = format!("{effective_url}.sig");
            let sig_bytes = fetch_index_bytes(&guard, &sig_url, 4096)
                .await
                .map_err(|e| format!("index signature unavailable: {}", e.into_message()))?;
            let (_, trusted) = crate::market_index::output::verify_index_bytes(
                &raw_bytes,
                &sig_bytes,
                None,
                Some(expected_pk),
            )
            .map_err(|e| format!("index signature verification failed: {e}"))?;
            signature = Some(sig_bytes);
            if !trusted {
                return Err("index signature key does not match configured public_key".into());
            }
        }

        let payload: Value = serde_json::from_slice(&raw_bytes)
            .map_err(|e| format!("decode JSON from {}: {e}", errors::host(effective_url)))?;

        match idx.kind {
            MarketIndexKind::DshV1 => {
                let items = crate::market_index::v2::parse_market_index_any(
                    &payload,
                    &idx.id,
                    effective_url,
                )?;
                if payload["schema_version"] == 3 && signature.is_none() {
                    return Err("v3 market requires a pinned index signature".into());
                }
                if official_fallback_url(idx).is_some() {
                    if effective_url == idx.url {
                        if payload["schema_version"] != 3 {
                            return Err(
                                "$.schema_version: expected signed official v3 catalog".into()
                            );
                        }
                        self.official_policy.store(
                            &raw_bytes,
                            signature.as_deref().ok_or("missing signature")?,
                            &payload,
                        )?;
                    } else if self.official_policy.observed() {
                        return Err("market policy: refusing downgrade after signed v3".into());
                    } else if payload["version"] != 2 || payload["schema_version"] != 2 {
                        return Err("$.schema_version: expected signed official v2 fallback".into());
                    }
                }
                Ok(items)
            }
            MarketIndexKind::DshHubApi => {
                Ok((parse_dsh_hub_catalog(&payload, &idx.id)?, Vec::new()))
            }
            MarketIndexKind::Builtin | MarketIndexKind::LocalDir => Ok((Vec::new(), Vec::new())),
        }
    }
}

async fn fetch_index_bytes(
    guard: &ValidatedHttpClient,
    raw: &str,
    budget: usize,
) -> Result<Vec<u8>, FetchBytesError> {
    let (client, url) = guard
        .prepare_url(raw)
        .await
        .map_err(|e| FetchBytesError::Other(errors::guard(raw, e)))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|_| FetchBytesError::Other(errors::unavailable(raw)))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return Err(FetchBytesError::HttpStatus {
            status,
            message: format!("{} HTTP {status}", errors::unavailable(raw)),
        });
    }
    read_response_bytes_strict(resp, budget)
        .await
        .map_err(|e| FetchBytesError::Other(errors::guard(raw, e)))
}
