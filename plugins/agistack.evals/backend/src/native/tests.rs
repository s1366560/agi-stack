use super::*;
use agistack_runtime::{HostKernel, ScopedSecretPort};
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use std::{collections::BTreeMap, sync::Mutex};
use tokio::net::TcpListener;

const ID: &str = "agistack.evals";
const TOKEN: &str = "test-only-credential-for-local-fixture";
const KEY: &str = "fake-provider-fixture";
type History = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

#[derive(Default)]
struct TestVault(Mutex<BTreeMap<(String, String, String), String>>);

#[async_trait]
impl ScopedSecretPort for TestVault {
    async fn get_secret(
        &self,
        tenant: &str,
        plugin: &str,
        key: &str,
    ) -> RuntimeResult<Option<String>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(&(tenant.into(), plugin.into(), key.into()))
            .cloned())
    }

    async fn set_secret(
        &self,
        tenant: &str,
        plugin: &str,
        key: &str,
        value: &str,
    ) -> RuntimeResult<()> {
        self.0
            .lock()
            .unwrap()
            .insert((tenant.into(), plugin.into(), key.into()), value.into());
        Ok(())
    }

    async fn delete_secret(&self, tenant: &str, plugin: &str, key: &str) -> RuntimeResult<bool> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .remove(&(tenant.into(), plugin.into(), key.into()))
            .is_some())
    }
}

async fn fixture() -> (HostKernel, History) {
    let (url, calls) = mock_service().await;
    (replica(url, Arc::new(TestVault::default())).await, calls)
}

async fn mock_service() -> (String, History) {
    let arrivals = Arc::new(tokio::sync::Barrier::new(2));
    let calls = History::default();
    let observed = calls.clone();
    let bindings = Arc::new(Mutex::new(BTreeMap::<String, Value>::new()));
    let router = Router::new().route(
        "/internal/v1/evals",
        post(move |headers: HeaderMap, Json(data): Json<Value>| {
            let history = observed.clone();
            let active = bindings.clone();
            let arrivals = arrivals.clone();
            async move {
                let path = data["path"].as_str().unwrap();
                let tenant = data["tenant_id"].as_str().unwrap();
                if path.starts_with("/credentials/") {
                    assert!(!headers.contains_key("x-evals-openai"));
                    assert!(!headers.contains_key("x-evals-deepseek"));
                    assert!(!data.to_string().contains(KEY));
                    if tenant == "race" && path == "/credentials/activate" {
                        arrivals.wait().await;
                    }
                    let mut active = active.lock().unwrap();
                    let ids = active
                        .entry(tenant.to_owned())
                        .or_insert_with(|| json!({"deepseek":null,"openai":null}));
                    if path == "/credentials/active" {
                        assert_eq!(data["method"], "GET");
                        assert_eq!(data["body"], Value::Null);
                        return Json(ids.clone()).into_response();
                    }
                    assert_eq!(path, "/credentials/activate");
                    let body = &data["body"];
                    let provider = body["provider"].as_str().unwrap();
                    if tenant == "stale" || ids[provider] != body["previous"] {
                        history.lock().unwrap().push((headers, data.clone()));
                        return (StatusCode::CONFLICT, Json(json!({"error":"stale"})))
                            .into_response();
                    }
                    if tenant == "outage" && !body["previous"].is_null() {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    ids[provider] = body["binding"].clone();
                    if tenant == "ambiguous" {
                        // The store committed before the reply disappeared.
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    return Json(ids.clone()).into_response();
                }
                history.lock().unwrap().push((headers, data.clone()));
                match data["path"].as_str().unwrap() {
                    "/runs/missing" => (
                        StatusCode::NOT_FOUND,
                        Json(json!({"error":"not_found","raw":"private"})),
                    )
                        .into_response(),
                    "/runs/redirect" => {
                        axum::response::Redirect::temporary("/internal/v1/evals").into_response()
                    }
                    "/runs/diagnostic" => Json(json!({"bad": TOKEN})).into_response(),
                    "/runs/estimate" => Json(json!({"bad": KEY})).into_response(),
                    _ => Json(json!({"ok":true})).into_response(),
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, calls)
}

async fn replica(url: String, vault: Arc<TestVault>) -> HostKernel {
    let host = HostKernel::new("cloud");
    host.attach_secret_port(vault);
    let factory = EvalsFactory::new("project".into(), Some(url), Some(TOKEN.into()));
    host.register_guest_adapter(crate::manifest(), {
        let copy = factory.clone();
        move || Arc::new(copy)
    })
    .unwrap();
    host.preflight_guest_service(&crate::manifest()).unwrap();
    host.mount_plugin(factory.build(), None, None)
        .await
        .unwrap();
    host
}

#[tokio::test]
async fn failed_cancellation_does_not_silently_rotate_active_credentials() {
    let (host, calls) = fixture().await;
    let admin = caller("outage", "admin");
    let save = |value: &str| json!({"provider":"openai","api_key":value});
    assert_eq!(
        call(&host, admin.clone(), "/credentials", save(KEY)).await,
        (200, json!({"providers":["openai"]}))
    );
    assert_eq!(
        call(
            &host,
            admin.clone(),
            "/credentials",
            save("new-testing-key")
        )
        .await
        .0,
        503
    );
    assert_eq!(
        call(
            &host,
            admin,
            "/runs/one/retry",
            json!({"request_id":"retry"})
        )
        .await
        .0,
        200
    );
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0["x-evals-openai"], KEY);
    assert_eq!(calls[0].0["x-evals-openai-id"].len(), 32);
    assert!(!calls[0].0.contains_key("x-evals-deepseek"));
}

fn caller(tenant: &str, role: &str) -> PrincipalContext {
    PrincipalContext {
        tenant_id: tenant.into(),
        role: role.into(),
        auth_method: "jwt".into(),
        user_id: "trusted".into(),
        email: String::new(),
        permissions: Default::default(),
    }
}

async fn call(
    host: &HostKernel,
    principal: PrincipalContext,
    path: &str,
    body: Value,
) -> (u16, Value) {
    let method = if body.is_null() { "GET" } else { "POST" };
    let matched = host.routes().match_route(ID, method, path).unwrap();
    let req = PluginHttpRequest {
        method: method.into(),
        plugin_id: ID.into(),
        relative_path: path.into(),
        full_path: matched.info.full_path,
        path_params: matched.path_params,
        query: [("user_id".into(), "injected".into())].into(),
        headers: [
            ("x-evals-openai".into(), "injected".into()),
            ("authorization".into(), "injected".into()),
        ]
        .into(),
        body: if body.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&body).unwrap()
        },
        principal,
        trace_id: String::new(),
    };
    let response = (matched.handler)(req).await;
    let value: Value = serde_json::from_slice(response.body.as_bytes().unwrap()).unwrap();
    (response.status, value)
}

fn run() -> Value {
    json!({"agent_ids":["agistack"], "model":"deepseek-flash", "suite_id":"workspace",
        "profile":"standard", "rounds":1, "concurrency":1, "timeout_s":60,
        "max_calls":5, "shared":false, "request_id":"random"})
}

#[tokio::test]
async fn endpoint_requires_a_configured_fixed_origin_and_strong_transport() {
    let valid = |url: &str| Control::new("project".into(), url, TOKEN).is_some();
    for url in [
        "http://example.com",
        "http://localhost",
        "http://0.0.0.0",
        "https://user@example.org",
        "https://example.org?redirect=true",
        "https://example.org/path",
        "file:///etc",
        "https://example.org#fragment",
    ] {
        assert!(!valid(url));
    }
    assert!(valid("http://127.0.0.1:8080"));
    assert!(valid("http://[::1]:8080"));
    assert!(valid("https://private.service/"));
    assert!(Control::new("project".into(), "http://127.0.0.1", "short").is_none());
    let host = HostKernel::new("cloud");
    host.mount_plugin(
        EvalsFactory::new("project".into(), None, None).build(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        call(&host, caller("a", "member"), "/catalog", Value::Null)
            .await
            .0,
        503
    );
}

#[tokio::test]
async fn tenant_scoped_keys_are_bound_rotated_and_revoked_without_browser_echo() {
    let (host, calls) = fixture().await;
    let owner = caller("a", "owner");
    let bind = |key: Option<&str>| json!({"provider":"deepseek","api_key":key});
    let result = call(&host, owner.clone(), "/credentials", bind(Some(KEY))).await;
    assert_eq!(result, (200, json!({"providers":["deepseek"]})));
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(
        call(&host, caller("a", "viewer"), "/catalog", Value::Null)
            .await
            .0,
        200
    );
    assert_eq!(
        call(&host, caller("a", "member"), "/runs", run()).await.0,
        200
    );
    assert_eq!(
        call(&host, caller("b", "member"), "/runs", run()).await.0,
        200
    );
    assert_eq!(
        call(&host, owner.clone(), "/runs/estimate", run()).await.0,
        503
    );
    assert_eq!(
        call(
            &host,
            owner.clone(),
            "/credentials",
            bind(Some("replacement-key"))
        )
        .await
        .0,
        200
    );
    assert_eq!(
        call(&host, owner, "/credentials", bind(None)).await,
        (200, json!({"providers":[]}))
    );
    assert_eq!(
        call(&host, caller("a", "member"), "/runs", run()).await.0,
        200
    );
    let first = calls.lock().unwrap()[0].0["x-evals-deepseek-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let key = format!("providers.deepseek.{first}");
    assert!(host
        .get_plugin_secret("a", ID, &key)
        .await
        .unwrap()
        .is_none());
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 5);
    for (headers, payload) in calls.iter() {
        assert_eq!(headers["authorization"], format!("Bearer {TOKEN}"));
        assert!(!headers.contains_key("x-evals-openai"));
        assert!(!payload.to_string().contains(KEY));
        assert!(!payload.to_string().contains("injected"));
    }
    assert_eq!(calls[0].0["x-evals-providers"], "deepseek");
    assert_eq!(
        calls[0].1,
        json!({"tenant_id":"a","user_id":"trusted","role":"viewer",
        "project_id":"project","method":"GET","path":"/catalog","body":null})
    );
    assert_eq!(calls[1].0["x-evals-deepseek"], KEY);
    for i in [0, 2, 4] {
        assert!(!calls[i].0.contains_key("x-evals-deepseek"));
    }
    let generation = calls[0].0["x-evals-deepseek-id"].to_str().unwrap();
    assert_eq!(generation.len(), 32);
    assert_eq!(calls[1].0["x-evals-deepseek-id"], generation);
    assert!(!calls[2].0.contains_key("x-evals-deepseek-id"));
    assert!(!calls[4].0.contains_key("x-evals-deepseek-id"));
}

#[tokio::test]
async fn authority_and_payload_checks_precede_network_and_secret_reads() {
    let (host, calls) = fixture().await;
    let owner = caller("a", "admin");
    assert_eq!(
        call(&host, caller("a", "viewer"), "/runs", run()).await.0,
        403
    );
    assert_eq!(
        call(
            &host,
            caller("a", "member"),
            "/credentials",
            json!({"provider":"deepseek","api_key":KEY})
        )
        .await
        .0,
        403
    );
    assert_eq!(
        call(&host, PrincipalContext::local_desktop(), "/runs", run())
            .await
            .0,
        403
    );
    for body in [
        json!({"provider":"openai"}),
        json!({"provider":"unknown","api_key":null}),
        json!({"provider":"deepseek","api_key":"bad\nvalue"}),
    ] {
        assert_eq!(
            call(&host, owner.clone(), "/credentials", body).await.0,
            400
        );
    }
    let mut forged = run();
    forged["tenant_id"] = json!("b");
    assert_eq!(call(&host, owner.clone(), "/runs", forged).await.0, 400);
    assert_eq!(
        call(&host, owner.clone(), "/runs/%2Fescape", Value::Null)
            .await
            .0,
        400
    );
    host.permissions().revoke_plugin_grants(ID);
    assert_eq!(call(&host, owner, "/catalog", Value::Null).await.0, 403);
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn upstream_failures_are_bounded_and_never_redirect_or_echo_authorization() {
    let (host, calls) = fixture().await;
    let member = caller("a", "member");
    assert_eq!(
        call(&host, member.clone(), "/runs/missing", Value::Null).await,
        (404, json!({"error":"not_found"}))
    );
    for path in ["/runs/redirect", "/runs/diagnostic"] {
        assert_eq!(
            call(&host, member.clone(), path, Value::Null).await,
            (503, json!({"error":"evals_unavailable"}))
        );
    }
    assert_eq!(calls.lock().unwrap().len(), 3);
    host.unload_plugin(ID, false).await.unwrap();
    assert!(host.routes().match_route(ID, "GET", "/catalog").is_none());
}

#[tokio::test]
async fn cas_failure_cleans_a_losing_generation_but_lost_reply_preserves_the_winner() {
    let (host, calls) = fixture().await;
    let key = || json!({"provider":"deepseek","api_key":KEY});
    assert_eq!(
        call(&host, caller("stale", "owner"), "/credentials", key())
            .await
            .0,
        409
    );
    let binding = calls.lock().unwrap()[0].1["body"]["binding"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = format!("providers.deepseek.{binding}");
    assert!(host
        .get_plugin_secret("stale", ID, &path)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        call(&host, caller("ambiguous", "owner"), "/credentials", key())
            .await
            .0,
        503
    );
    assert_eq!(
        call(&host, caller("ambiguous", "member"), "/runs", run())
            .await
            .0,
        200
    );
    assert_eq!(calls.lock().unwrap()[1].0["x-evals-deepseek"], KEY);
}

#[tokio::test]
async fn independent_hosts_competing_for_one_binding_keep_only_the_committed_generation() {
    let (url, history) = mock_service().await;
    let vault = Arc::new(TestVault::default());
    let a = replica(url.clone(), vault.clone()).await;
    let b = replica(url, vault.clone()).await;
    let bind = |key: &str| json!({"provider":"deepseek","api_key":key});
    let (left, right) = tokio::join!(
        call(
            &a,
            caller("race", "owner"),
            "/credentials",
            bind("first-fake")
        ),
        call(
            &b,
            caller("race", "owner"),
            "/credentials",
            bind("second-fake")
        ),
    );
    let mut statuses = [left.0, right.0];
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    assert_eq!(vault.0.lock().unwrap().len(), 1);
    let winner = if left.0 == 200 {
        "first-fake"
    } else {
        "second-fake"
    };
    for host in [&a, &b] {
        assert_eq!(
            call(host, caller("race", "member"), "/runs", run()).await.0,
            200
        );
    }
    let seen = history.lock().unwrap();
    assert_eq!(seen[1].0["x-evals-deepseek"], winner);
    assert_eq!(seen[2].0["x-evals-deepseek"], winner);
    assert_eq!(
        seen[1].0["x-evals-deepseek-id"],
        seen[2].0["x-evals-deepseek-id"]
    );
}
