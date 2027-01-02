//! Cloud account challenges are data, not successful bindings. Only explicitly
//! selected organization fields may cross the isolated settings frame.
use super::{CloudConnectResponse, CloudLoginIssue, Url, MAX_CLOUD_JSON_BYTES};
use agistack_cloud_edge_contracts::CloudOrganizationDto;
use agistack_net_guard::read_response_json_strict;
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::collections::HashSet;

fn failed(login_issue: CloudLoginIssue) -> CloudConnectResponse {
    CloudConnectResponse::Failed { login_issue }
}

fn choices(body: Value) -> Option<Vec<CloudOrganizationDto>> {
    let organizations: Vec<CloudOrganizationDto> =
        serde_json::from_value(body.get("organizations")?.clone()).ok()?;
    let mut ids = HashSet::new();
    if organizations.len() < 2
        || !organizations.iter().all(|org| {
            !org.id.trim().is_empty()
                && !org.name.trim().is_empty()
                && ids.insert(org.id.to_lowercase())
        })
    {
        return None;
    }
    Some(organizations)
}

pub(super) async fn login(
    client: &Client,
    url: Url,
    email: &str,
    password: &str,
    tenant: Option<&str>,
) -> Result<String, CloudConnectResponse> {
    let mut request = json!({"email":email,"password":password});
    if let Some(id) = tenant {
        request["tenant_id"] = json!(id);
    }
    let response = client
        .post(url)
        .json(&request)
        .send()
        .await
        .map_err(|_| failed(CloudLoginIssue::Network))?;
    let status = response.status();
    let invalid = || failed(CloudLoginIssue::Service);
    if matches!(
        status,
        StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        return Err(failed(CloudLoginIssue::Rejected));
    }
    if status == StatusCode::CONFLICT && tenant.is_none() {
        let body = read_response_json_strict(response, MAX_CLOUD_JSON_BYTES)
            .await
            .map_err(|_| invalid())?;
        let organizations = choices(body).ok_or_else(invalid)?;
        return Err(CloudConnectResponse::Choose { organizations });
    }
    if !status.is_success() {
        return Err(invalid());
    }
    let body: Value = read_response_json_strict(response, MAX_CLOUD_JSON_BYTES)
        .await
        .map_err(|_| invalid())?;
    if let Some(expected) = tenant {
        if !body["tenant_id"]
            .as_str()
            .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
        {
            return Err(invalid());
        }
    }
    body["token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};

    #[tokio::test]
    async fn choose_only_verified_organizations_then_recheck_selection() {
        let app = Router::new().route(
            "/login",
            post(|Json(body): Json<Value>| async move {
                match body["tenant_id"].as_str() {
                    None => (
                        StatusCode::CONFLICT,
                        Json(json!({"organizations":[
                    {"id":"one","name":"Shared","private":"hidden"},
                    {"id":"two","name":"Shared"}],"private":"hidden"})),
                    ),
                    Some("revoked") => {
                        (StatusCode::UNAUTHORIZED, Json(json!({"organizations":[]})))
                    }
                    _ => (
                        StatusCode::OK,
                        Json(json!({"token":"test-only","tenant_id":"two"})),
                    ),
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/login", listener.local_addr().unwrap())).unwrap();
        let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::new();
        let sign_in = |tenant| login(&client, url.clone(), "user@example.test", "fixture", tenant);
        let choice = sign_in(None).await.unwrap_err();
        assert!(
            matches!(&choice,CloudConnectResponse::Choose{organizations} if organizations.len() == 2)
        );
        assert!(!serde_json::to_string(&choice).unwrap().contains("hidden"));
        assert_eq!(sign_in(Some("two")).await.unwrap(), "test-only");
        assert!(matches!(
            sign_in(Some("one")).await,
            Err(CloudConnectResponse::Failed {
                login_issue: CloudLoginIssue::Service
            })
        ));
        assert!(matches!(
            sign_in(Some("revoked")).await,
            Err(CloudConnectResponse::Failed {
                login_issue: CloudLoginIssue::Rejected
            })
        ));
        handle.abort();
    }

    #[test]
    fn rejects_invalid_choices() {
        assert!(
            choices(json!({"organizations":[{"id":"a","name":"A"},{"id":"A","name":"B"}]}))
                .is_none()
        );
        assert!(
            choices(json!({"organizations":[{"id":"a","name":"A"},{"id":"b","name":" "}]}))
                .is_none()
        );
        assert!(choices(json!({"organizations":[{"id":"a","name":"A"}]})).is_none());
    }
}
