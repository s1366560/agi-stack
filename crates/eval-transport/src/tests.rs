use super::*;
use agistack_runtime::{PluginManifestV2, ScopedSecretPort, ZeroPrivilegePlugin};
use async_trait::async_trait;
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use std::{collections::BTreeMap, sync::Mutex};
use tokio::net::TcpListener;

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
                history.lock().unwrap().push((headers.clone(), data.clone()));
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
                    "/runs/internal" => Json(json!({"bad": format!("http://{}/internal/v1/evals", headers["host"].to_str().unwrap())})).into_response(),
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

// Only replace the VM call in these transport tests. Use the real package
// policy, captured request, resource selector and response mechanism.
struct Guest(PluginManifestV2);

#[async_trait]
impl ZeroPrivilegePlugin for Guest {
    fn manifest(&self) -> PluginManifestV2 {
        self.0.clone()
    }

    async fn activate(&self, api: &ScopedHostApi) -> RuntimeResult<()> {
        for route in &self.0.routes {
            let host = api.clone();
            api.routes_register(
                &route.method,
                &route.path,
                route_handler(move |req| {
                    let host = host.clone();
                    async move {
                        let guest = host.guest_resource_request(&req);
                        assert!(guest.headers.is_empty());
                        assert!(guest.query.is_empty());
                        if req.relative_path == "/credentials" || req.body.len() > 512 * 1024 {
                            assert!(guest.body.is_empty());
                        }
                        if guest.relative_path == "/guest/version" {
                            let origin = host.guest_caller_from_request(&req);
                            assert!(host
                                .events_request_with_origin(
                                    &req.principal,
                                    PORT,
                                    json!({"operation":"catalog"}),
                                    origin.resource_origin()
                                )
                                .await
                                .is_err());
                            return Response::ok_json(&json!({"version":1}));
                        }
                        let op = match agistack_evals::plan(&guest) {
                            Ok(op) => op,
                            Err(reply) => return reply.into(),
                        };
                        let origin = host.guest_caller_from_request(&req);
                        let complete = host.resource_response(&origin);
                        let request = |payload| {
                            host.events_request_with_origin(
                                &req.principal,
                                PORT,
                                payload,
                                origin.resource_origin(),
                            )
                        };
                        // Reject a substituted command or principal before any
                        // access to the vault or upstream transport.
                        assert!(request(json!({"operation":op, "tenant_id":"another"}))
                            .await
                            .is_err());
                        assert!(request(json!({"operation":"other"})).await.is_err());
                        let value = match request(json!({"operation":op})).await {
                            Ok(value) => value,
                            Err(_) => return Response::error(403, "forbidden"),
                        };
                        assert!(request(json!({"operation":op})).await.is_err());
                        let reply: agistack_plugin_abi::PluginHttpResponse =
                            serde_json::from_value(value).unwrap();
                        complete(reply)
                    }
                }),
            )?;
        }
        Ok(())
    }
}

async fn replica(url: String, vault: Arc<TestVault>) -> HostKernel {
    let host = HostKernel::new("cloud");
    host.attach_secret_port(vault);
    register(&host, "project".into(), Some(url), Some(TOKEN.into())).unwrap();
    let manifest = agistack_evals::manifest();
    host.preflight_guest_service(&manifest).unwrap();
    host.mount_plugin(Arc::new(Guest(manifest)), None, None)
        .await
        .unwrap();
    host
}

#[tokio::test]
async fn pure_guest_route_cannot_reuse_the_control_transport() {
    let kernel = HostKernel::new("cloud");
    register(&kernel, "project".into(), None, None).unwrap();
    let mut manifest = agistack_evals::manifest();
    let mut route = manifest
        .routes
        .iter()
        .find(|r| r.path == "/catalog")
        .unwrap()
        .clone();
    route.path = "/guest/version".into();
    manifest
        .permissions
        .required
        .push(format!("route:register:{}", route.path));
    manifest.routes.push(route);
    kernel
        .mount_plugin(Arc::new(Guest(manifest)), None, None)
        .await
        .unwrap();
    assert_eq!(
        call(
            &kernel,
            caller("tenant", "admin"),
            "/guest/version",
            Value::Null
        )
        .await,
        (200, json!({"version":1}))
    );
}

#[tokio::test]
async fn transport_rejects_a_release_with_weakened_route_permissions() {
    let kernel = HostKernel::new("cloud");
    register(&kernel, "project".into(), None, None).unwrap();
    let mut manifest = agistack_evals::manifest();
    manifest
        .routes
        .iter_mut()
        .find(|r| r.path == "/credentials")
        .unwrap()
        .permission = Some("agistack.evals:read".into());
    assert!(kernel
        .mount_plugin(Arc::new(Guest(manifest)), None, None)
        .await
        .is_err());
    assert!(kernel.routes().list_for_plugin(ID).is_empty());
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
    register(&host, "project".into(), None, None).unwrap();
    host.mount_plugin(Arc::new(Guest(agistack_evals::manifest())), None, None)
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
    for path in ["/runs/redirect", "/runs/diagnostic", "/runs/internal"] {
        assert_eq!(
            call(&host, member.clone(), path, Value::Null).await,
            (503, json!({"error":"evals_unavailable"}))
        );
    }
    assert_eq!(calls.lock().unwrap().len(), 4);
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

#[cfg(feature = "legacy")]
struct OldGuest;

#[cfg(feature = "legacy")]
#[async_trait]
impl agistack_runtime::scoped_api::service::GuestServiceGate for OldGuest {
    async fn select(&self, _: PrincipalContext, op: &str) -> RuntimeResult<String> {
        assert!(legacy::manifest()
            .permissions
            .required
            .iter()
            .any(|cap| cap == op));
        Ok("evals".into())
    }
}

#[cfg(feature = "legacy")]
#[async_trait]
impl ZeroPrivilegePlugin for OldGuest {
    fn manifest(&self) -> PluginManifestV2 {
        legacy::manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        host.activate_guest_service(Arc::new(Self)).await
    }
}

#[cfg(feature = "legacy")]
#[tokio::test]
async fn a_legacy_binding_survives_an_upgrade_and_the_reverse_cutover() {
    let (url, calls) = mock_service().await;
    let host = HostKernel::new("cloud");
    host.attach_secret_port(Arc::new(TestVault::default()));
    register(&host, "project".into(), Some(url), Some(TOKEN.into())).unwrap();
    let mut old = legacy::manifest();
    assert_eq!(old.version, "0.1.0");
    host.preflight_guest_service(&old).unwrap();
    old.permissions.required.push("storage:kv:self".into());
    assert!(host.preflight_guest_service(&old).is_err());

    let owner = caller("tenant", "owner");
    let bind = json!({"provider":"deepseek","api_key":KEY});
    host.mount_plugin(Arc::new(OldGuest), None, None)
        .await
        .unwrap();
    assert_eq!(
        call(&host, owner.clone(), "/credentials", bind).await.0,
        200
    );
    host.unload_plugin(ID, false).await.unwrap();
    assert!(host.routes().list_for_plugin(ID).is_empty());
    host.mount_plugin(Arc::new(Guest(agistack_evals::manifest())), None, None)
        .await
        .unwrap();
    assert_eq!(call(&host, owner.clone(), "/runs", run()).await.0, 200);
    host.unload_plugin(ID, false).await.unwrap();
    host.mount_plugin(Arc::new(OldGuest), None, None)
        .await
        .unwrap();
    assert_eq!(call(&host, owner, "/runs", run()).await.0, 200);
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0["x-evals-deepseek"], KEY);
    assert_eq!(calls[1].0["x-evals-deepseek"], KEY);
    assert_eq!(
        calls[0].0["x-evals-deepseek-id"],
        calls[1].0["x-evals-deepseek-id"]
    );
}

#[cfg(not(feature = "legacy"))]
#[tokio::test]
async fn native_resources_do_not_register_the_old_continuation() {
    let kernel = HostKernel::new("cloud");
    register(&kernel, "project".into(), None, None).unwrap();
    let legacy: PluginManifestV2 = serde_json::from_str(include_str!("legacy.json")).unwrap();
    assert!(kernel.preflight_guest_service(&legacy).is_err());
    assert!(kernel.guest_service_contracts().is_empty());
    kernel
        .preflight_guest_service(&agistack_evals::manifest())
        .unwrap();
}
