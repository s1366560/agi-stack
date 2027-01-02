//! A dedicated transport. No proxy, redirects, arbitrary destinations or
//! forwarding of browser headers. All credential-bearing headers are sensitive.
use std::time::Duration;

use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::{Client, Url};
use serde::Deserialize;

use super::{json, unavailable, PrincipalContext, Response, ScopedHostApi, Value};

pub(super) const PROVIDERS: [&str; 2] = ["deepseek", "openai"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Bindings {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    deepseek: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    openai: Option<String>,
}

impl Bindings {
    pub(super) fn id(&self, provider: &str) -> Option<&str> {
        match provider {
            "deepseek" => self.deepseek.as_deref(),
            "openai" => self.openai.as_deref(),
            _ => None,
        }
    }

    pub(super) fn names(&self) -> Vec<String> {
        PROVIDERS
            .into_iter()
            .filter(|name| self.id(name).is_some())
            .map(String::from)
            .collect()
    }

    fn valid(&self) -> bool {
        PROVIDERS
            .into_iter()
            .filter_map(|name| self.id(name))
            .all(|id| {
                id.len() == 32
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            })
    }
}

pub(super) fn valid_key(key: &str) -> bool {
    (8..=1024).contains(&key.len()) && key.bytes().all(|byte| byte.is_ascii_graphic())
}

fn sensitive(value: &str) -> Option<HeaderValue> {
    let mut header = HeaderValue::from_str(value).ok()?;
    header.set_sensitive(true);
    Some(header)
}

#[derive(Default)]
pub(super) struct Credentials(Vec<(&'static str, String, HeaderValue)>);

impl Credentials {
    pub(super) async fn read(
        host: &ScopedHostApi,
        tenant: &str,
        bindings: &Bindings,
    ) -> Option<Self> {
        let mut keys = Vec::new();
        for provider in PROVIDERS {
            if let Some(id) = bindings.id(provider) {
                let key = format!("providers.{provider}.{id}");
                let value = host.secret_get(tenant, &key).await.ok()??;
                if !valid_key(&value) {
                    return None;
                }
                keys.push((provider, id.to_owned(), sensitive(&value)?));
            }
        }
        Some(Self(keys))
    }

    pub(super) fn names(&self) -> Vec<String> {
        self.0.iter().map(|(name, _, _)| (*name).into()).collect()
    }
}

pub(super) struct Control {
    client: Client,
    url: Url,
    project: String,
    auth: HeaderValue,
}

impl Control {
    pub(super) fn new(project: String, origin: &str, token: &str) -> Option<Self> {
        let mut url = Url::parse(origin).ok()?;
        if project.trim().is_empty()
            || !(32..=512).contains(&token.len())
            || !valid_key(token)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.host().is_none()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || url.port() == Some(0)
            || !(url.scheme() == "https"
                || (url.scheme() == "http"
                    && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))))
        {
            return None;
        }
        url.set_path("/internal/v1/evals");
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(20))
            .build()
            .ok()?;
        Some(Self {
            client,
            url,
            project,
            auth: sensitive(&format!("Bearer {token}"))?,
        })
    }

    pub(super) async fn bindings(
        &self,
        caller: &PrincipalContext,
        change: Option<Value>,
    ) -> Result<Bindings, Response> {
        let (method, path, body) = match change {
            Some(body) => ("POST", "/credentials/activate", body),
            None => ("GET", "/credentials/active", Value::Null),
        };
        let response = self
            .send(caller, method, path, body, &Credentials::default())
            .await;
        if response.status == 409 {
            return Err(Response::error(409, "credential_conflict"));
        }
        if response.status != 200 {
            return Err(unavailable());
        }
        response
            .body
            .as_bytes()
            .and_then(|bytes| serde_json::from_slice::<Bindings>(bytes).ok())
            .filter(Bindings::valid)
            .ok_or_else(unavailable)
    }

    pub(super) async fn send(
        &self,
        caller: &PrincipalContext,
        method: &str,
        path: &str,
        body: Value,
        keys: &Credentials,
    ) -> Response {
        let payload = json!({
            "tenant_id": caller.tenant_id,
            "project_id": self.project,
            "user_id": caller.user_id,
            "role": caller.role,
            "method": method,
            "path": path,
            "body": body,
        });
        let mut request = self
            .client
            .post(self.url.clone())
            .header(AUTHORIZATION, self.auth.clone())
            .json(&payload);
        if path == "/catalog" {
            request = request.header("x-evals-providers", keys.names().join(","));
        }
        for (provider, id, key) in &keys.0 {
            request = request.header(format!("x-evals-{provider}-id"), id);
            if path != "/catalog" {
                request = request.header(format!("x-evals-{provider}"), key.clone());
            }
        }
        let Ok(response) = request.send().await else {
            return unavailable();
        };
        let status = response.status().as_u16();
        if !matches!(
            status,
            200..=202 | 400 | 403 | 404 | 409 | 413 | 422 | 429 | 503
        ) {
            return unavailable();
        }
        let Some(value) = read_json(response).await else {
            return unavailable();
        };
        // Even an erroneous diagnostic from the trusted service must not echo
        // any request credential (including JSON-escaped characters).
        let origin = self.url.origin().ascii_serialization();
        let mut secrets = vec![
            &self.auth.to_str().expect("ASCII token")[7..],
            origin.as_str(),
        ];
        secrets.extend(keys.0.iter().filter_map(|(_, _, key)| key.to_str().ok()));
        secrets.extend(keys.0.iter().map(|(_, id, _)| id.as_str()));
        if leaks(&value, &secrets) {
            return unavailable();
        }
        if status >= 400 {
            return match value["error"].as_str() {
                Some(message) if message.len() <= 256 => Response::error(status, message),
                _ => unavailable(),
            };
        }
        Response::json(status, &value)
    }
}

async fn read_json(mut response: reqwest::Response) -> Option<Value> {
    const MAX_RESPONSE: usize = 16 * 1024 * 1024;
    if response
        .content_length()
        .is_some_and(|size| size > MAX_RESPONSE as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_RESPONSE - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).ok()
}

fn leaks(value: &Value, secrets: &[&str]) -> bool {
    let contains = |s: &str| secrets.iter().any(|secret| s.contains(secret));
    match value {
        Value::Object(entries) => entries
            .iter()
            .any(|(k, v)| contains(k) || leaks(v, secrets)),
        Value::Array(entries) => entries.iter().any(|v| leaks(v, secrets)),
        Value::String(s) => contains(s),
        _ => false,
    }
}
