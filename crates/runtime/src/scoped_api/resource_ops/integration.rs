use super::*;
use crate::scoped_api::guest::{bind_guest, GuestCallbacks, GuestEventKind};
use crate::{HostKernel, PluginHttpRequest, ZeroPrivilegePlugin};
use async_trait::async_trait;
use serde_json::json;
use std::sync::OnceLock;

const ID: &str = "agistack.agent-runtime";
const PORT: &str = "host.harness";

#[derive(Default)]
struct Module(Arc<Guest>);

#[derive(Default)]
struct Guest(OnceLock<ScopedHostApi>);

#[async_trait]
impl ZeroPrivilegePlugin for Module {
    fn manifest(&self) -> PluginManifestV2 {
        serde_json::from_value(json!({
            "schema_version":"3.0", "id":ID, "name":"Harness", "version":"1.0.0",
            "runtime":{"kind":"wasm_module","entry":"backend/plugin.wasm","parallel":true},
            "delivery":{"abi_major":3,"data_read_min":1,"data_read_max":1,"data_write":1},
            "permissions":{"required":["event:request:host.harness","llm:use","storage:journal:self","desktop:input",
                "event:handle:session.run","route:register:/sessions/{id}",
                "event:request:cua.permission.review"]},
            "events":{"handles":[{"topic":"session.run"}]},
            "routes":[{"method":"GET","path":"/sessions/{id}","auth":"required"}]
        })).unwrap()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        self.0 .0.set(host.clone()).map_err(|_| denied())?;
        bind_guest(host, self.0.clone())
    }
}

#[async_trait]
impl GuestCallbacks for Guest {
    async fn tool(&self, _: &str, _: Value, _: PrincipalContext) -> RuntimeResult<Value> {
        Err(denied())
    }

    async fn event(&self, kind: GuestEventKind, env: EventEnvelope) -> RuntimeResult<Value> {
        if kind == GuestEventKind::PurePolicy {
            assert_eq!(env.source_plugin, "host");
            assert_eq!(env.topic, "choose.command");
            return Ok(json!({"choice": env.payload["name"]}));
        }
        let api = self.0.get().unwrap();
        let caller = env.to_principal();
        let proof = api.journal_caller_from_event(&env);
        let call = |operation: &'static str| {
            api.events_request_with_origin(
                &caller,
                PORT,
                json!({"operation":operation}),
                proof.resource_origin(),
            )
        };
        assert!(call("session.read").await.is_err());
        let reply = call("session.execute").await?;
        assert!(call("session.execute").await.is_err());
        Ok(reply)
    }
}

#[test]
fn private_operations_use_the_original_request_and_same_generation_policy() {
    futures::executor::block_on(async {
        let kernel = HostKernel::new("test");
        kernel
            .register_resource_port(
                ID,
                PORT,
                "host_port:harness:v1",
                &["llm:use", "storage:journal:self"],
                |host| async move {
                    host.resource_operations(
                        |api| {
                            let scoped = api.clone();
                            api.events_handle(
                                "session.run",
                                Arc::new(move |env| {
                                    let scoped = scoped.clone();
                                    Box::pin(async move {
                                        scoped
                                            .resource_policy(
                                                &env.to_principal(),
                                                "choose.command",
                                                env.payload,
                                            )
                                            .await
                                    })
                                }),
                            )?;
                            api.routes_register(
                                "GET",
                                "/sessions/{id}",
                                crate::route_handler(|req| async move {
                                    crate::PluginHttpResponse::ok_json(
                                        &json!({"id": req.param("id")}),
                                    )
                                }),
                            )?;
                            Ok(())
                        },
                        |method, path| match (method, path) {
                            ("GET", "/sessions/{id}") => Some("session.read"),
                            ("EVENT", "session.run") => Some("session.execute"),
                            _ => None,
                        },
                    )
                },
            )
            .unwrap();
        let module = Arc::new(Module::default());
        let fiber = kernel
            .mount_plugin(module.clone(), None, None)
            .await
            .unwrap();
        let api = module.0 .0.get().unwrap();
        let caller = PrincipalContext::local_desktop();
        let event = || {
            EventEnvelope::new(
                "session.run",
                "example.caller",
                &caller,
                json!({"name":"original"}),
            )
        };
        assert_eq!(
            kernel.events().request(event()).await.unwrap(),
            json!({"choice":"original"})
        );
        assert!(kernel.routes().list_for_plugin(ID).is_empty());
        let route = Arc::new(PluginHttpRequest {
            principal: caller.clone(),
            method: "GET".into(),
            plugin_id: ID.into(),
            relative_path: "/sessions/a".into(),
            full_path: format!("/api/v1/p/{ID}/sessions/a"),
            path_params: [("id".into(), "a".into())].into(),
            trace_id: "test".into(),
            query: Default::default(),
            headers: Default::default(),
            body: Vec::new(),
        });
        let op = json!({"operation":"session.read"});
        assert!(api.events_request(&caller, PORT, op.clone()).await.is_err());
        let origin = ResourceOrigin::Route(route);
        let answer = api
            .events_request_with_origin(&caller, PORT, op.clone(), origin.clone())
            .await
            .unwrap();
        let reply: agistack_plugin_abi::PluginHttpResponse =
            serde_json::from_value(answer).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&reply.body).unwrap(),
            json!({"id":"a"})
        );
        assert!(api
            .events_request_with_origin(&caller, PORT, op, origin)
            .await
            .is_err());
        kernel.permissions().revoke_plugin_grants(ID);
        assert!(kernel.events().request(event()).await.is_err());
        drop(fiber);
    })
}

#[test]
fn desktop_review_is_reserved_for_the_receipt_owner_even_with_a_guest_grant() {
    futures::executor::block_on(async {
        let kernel = HostKernel::new("desktop");
        let private = Arc::new(OnceLock::new());
        let capture = private.clone();
        kernel
            .register_resource_port(
                ID,
                PORT,
                "host_port:harness:v1",
                &["llm:use", "storage:journal:self"],
                move |host| {
                    let capture = capture.clone();
                    async move {
                        capture.set(host.clone()).map_err(|_| denied())?;
                        host.resource_operations(|_| Ok(()), |_, _| None)
                    }
                },
            )
            .unwrap();
        let module = Arc::new(Module::default());
        let _fiber = kernel
            .mount_plugin(module.clone(), None, None)
            .await
            .unwrap();
        let guest = module.0 .0.get().unwrap();
        let api = private.get().unwrap();
        let effects = crate::EffectStack::new();
        let caller = PrincipalContext::local_desktop();
        let topic = "cua.permission.review";
        kernel
            .events()
            .handle(
                "agistack.cua",
                topic,
                Arc::new(|env| {
                    assert_eq!(env.source_plugin, ID);
                    Box::pin(async move { Ok(env.payload) })
                }),
                &effects,
            )
            .unwrap();
        let request = json!({"action":"preview"});
        assert!(guest
            .events_request(&caller, topic, request.clone())
            .await
            .is_err());
        assert!(guest
            .events_request_to(&caller, "agistack.cua", topic, request.clone())
            .await
            .is_err());
        assert!(guest
            .review_desktop_permission(&caller, request.clone())
            .await
            .is_err());
        assert_eq!(
            api.review_desktop_permission(&caller, request.clone())
                .await
                .unwrap(),
            request
        );
        let mut remote = caller.clone();
        remote.auth_method = "session_tool".into();
        assert!(api
            .review_desktop_permission(&remote, request.clone())
            .await
            .is_err());
        kernel.permissions().revoke_plugin_grants(ID);
        assert!(api
            .review_desktop_permission(&caller, request)
            .await
            .is_err());
    });
}

#[test]
fn large_route_responses_follow_the_exact_invocation() {
    use super::replies::Responses;
    use agistack_plugin_abi::PluginHttpResponse as Reply;
    let route = Arc::new(PluginHttpRequest {
        principal: PrincipalContext::local_desktop(),
        method: "GET".into(),
        plugin_id: ID.into(),
        relative_path: "/attachments/a".into(),
        full_path: format!("/api/v1/p/{ID}/attachments/a"),
        path_params: [("id".into(), "a".into())].into(),
        trace_id: "trace".into(),
        query: Default::default(),
        headers: Default::default(),
        body: Vec::new(),
    });
    let response = || Reply {
        status: 200,
        headers: [("content-type".into(), "application/octet-stream".into())].into(),
        body: vec![255; 2 * 1024 * 1024],
    };
    let replies = Responses::default();
    let proof = Arc::downgrade(&route);
    let complete = replies.begin(ResourceOrigin::Route(route.clone()));
    let other = replies.begin(ResourceOrigin::Route(Arc::new((*route).clone())));
    let encoded = replies.encode(&proof, response()).unwrap();
    assert!(serde_json::to_vec(&encoded).unwrap().len() < 128);
    let marker: Reply = serde_json::from_value(encoded).unwrap();
    assert!(replies.encode(&proof, response()).is_err());
    assert_eq!(other(marker.clone()).status, 503);
    assert_eq!(
        Reply::try_from(complete(marker.clone())).unwrap(),
        response()
    );
    assert!(replies.encode(&proof, response()).is_err());

    let history = replies.begin(ResourceOrigin::Route(route.clone()));
    let payload = Reply {
        body: vec![b'x'; 32 * 1024],
        ..response()
    };
    let stub = replies.encode(&proof, payload.clone()).unwrap();
    assert_eq!(stub, serde_json::to_value(&marker).unwrap());
    assert_eq!(Reply::try_from(history(marker.clone())).unwrap(), payload);

    let tampered = replies.begin(ResourceOrigin::Route(route.clone()));
    replies.encode(&proof, response()).unwrap();
    assert_eq!(tampered(Reply::not_found()).status, 503);
    let cancelled = replies.begin(ResourceOrigin::Route(route.clone()));
    replies.encode(&proof, response()).unwrap();
    drop(cancelled);
    assert!(replies.encode(&proof, response()).is_err());
}

#[test]
fn staged_resource_policy_binds_before_commit_and_cannot_publish_a_rejected_choice() {
    futures::executor::block_on(async {
        let kernel = HostKernel::new("test");
        let reject = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let rejected = reject.clone();
        kernel
            .register_policy_resource_port(
                ID,
                PORT,
                "host_port:harness:v1",
                &["llm:use", "storage:journal:self"],
                move |host| {
                    let rejected = rejected.clone();
                    async move {
                        let choice = host
                            .resource_policy(
                                &PrincipalContext::system(),
                                "choose.command",
                                json!({"name":"staged"}),
                            )
                            .await?;
                        assert_eq!(choice, json!({"choice":"staged"}));
                        if rejected.load(std::sync::atomic::Ordering::SeqCst) {
                            return Err(denied());
                        }
                        host.resource_operations(|_| Ok(()), |_, _| None)
                    }
                },
            )
            .unwrap();
        assert!(kernel
            .mount_plugin(Arc::new(Module::default()), None, None)
            .await
            .is_err());
        reject.store(false, std::sync::atomic::Ordering::SeqCst);
        let _fiber = kernel
            .mount_plugin(Arc::new(Module::default()), None, None)
            .await
            .unwrap();
    });
}

#[test]
fn staged_policy_inspects_grants_without_enabling_desktop_input() {
    futures::executor::block_on(async {
        let kernel = HostKernel::new("desktop");
        let prepared = Arc::new(OnceLock::new());
        let saved = prepared.clone();
        kernel
            .register_policy_resource_port(
                ID,
                PORT,
                "host_port:harness:v1",
                &["desktop:input"],
                move |host| {
                    let saved = saved.clone();
                    async move {
                        let caller = PrincipalContext::system();
                        assert!(host.private_candidate());
                        assert!(host
                            .require_capability(&caller.tenant_id, "desktop:input")
                            .is_err());
                        let choice = host
                            .resource_policy(&caller, "choose.command", json!({"name":"test"}))
                            .await?;
                        assert_eq!(choice, json!({"choice":"test"}));
                        assert!(host
                            .require_capability(&caller.tenant_id, "desktop:input")
                            .is_err());
                        assert!(saved.set(host.clone()).is_ok());
                        host.resource_operations(|_| Ok(()), |_, _| None)
                    }
                },
            )
            .unwrap();
        let batch = kernel.defer_lifecycle(std::iter::once(ID)).unwrap();
        let _fiber = batch
            .view()
            .run(kernel.mount_plugin(Arc::new(Module::default()), None, None))
            .await
            .unwrap();
        let host = prepared.get().unwrap();
        let caller = PrincipalContext::system();
        let choose = || host.resource_policy(&caller, "choose.command", json!({"name":"test"}));
        // Mount privilege expires immediately, even before the commit runs.
        assert!(batch.view().run(choose()).await.is_err());
        batch.commit().await;
        assert!(choose().await.is_ok());
        kernel.permissions().revoke_plugin_grants(ID);
        assert!(choose().await.is_err());
    });
}

#[test]
fn retired_policy_uses_the_admitted_session_tenant_even_without_a_public_principal() {
    futures::executor::block_on(async {
        let kernel = HostKernel::new("test");
        let initial = Arc::new(OnceLock::new());
        let saved = initial.clone();
        kernel
            .register_resource_port(
                ID,
                PORT,
                "host_port:harness:v1",
                &["llm:use"],
                move |host| {
                    let saved = saved.clone();
                    async move {
                        saved.get_or_init(|| host.clone());
                        host.resource_operations(|_| Ok(()), |_, _| None)
                    }
                },
            )
            .unwrap();
        let _old = kernel
            .mount_plugin(Arc::new(Module::default()), None, None)
            .await
            .unwrap();
        let host = initial.get().unwrap();
        let mut principal = PrincipalContext::anonymous("acme");
        principal.user_id = "session:turn".into();
        principal.role = "member".into();
        principal.auth_method = "session_tool".into();
        let scope = crate::ScopePath::for_session("acme", "turn");
        let turn = kernel
            .events()
            .bind_session_turn(&scope, &principal)
            .unwrap();
        let draft = kernel.defer_lifecycle(std::iter::once(ID)).unwrap();
        draft.preserve_executions(ID).unwrap();
        draft
            .view()
            .run(async {
                kernel.unload_plugin(ID, false).await.unwrap();
                kernel
                    .mount_plugin(Arc::new(Module::default()), None, None)
                    .await
                    .unwrap();
            })
            .await;
        draft.commit().await;
        let choose = || host.execution_resource_policy("choose.command", json!({"name":"old"}));
        assert!(choose().await.is_err());
        turn.run(async {
            assert!(host.execution_principal().is_none());
            host.require_execution_capability("llm:use").unwrap();
            assert!(host
                .resource_policy(
                    &PrincipalContext::system(),
                    "choose.command",
                    json!({"name":"old"})
                )
                .await
                .is_err());
            assert_eq!(choose().await.unwrap(), json!({"choice":"old"}));
        })
        .await;
    });
}

#[test]
fn private_routes_survive_staging_abort_and_a_retained_execution() {
    async fn read(api: &ScopedHostApi, caller: &PrincipalContext) -> RuntimeResult<Value> {
        let route = Arc::new(PluginHttpRequest {
            principal: caller.clone(),
            method: "GET".into(),
            plugin_id: ID.into(),
            relative_path: "/sessions/a".into(),
            full_path: format!("/api/v1/p/{ID}/sessions/a"),
            path_params: [("id".into(), "a".into())].into(),
            trace_id: "test".into(),
            query: Default::default(),
            headers: Default::default(),
            body: Vec::new(),
        });
        api.events_request_with_origin(
            caller,
            PORT,
            json!({"operation":"session.read"}),
            ResourceOrigin::Route(route),
        )
        .await
    }

    futures::executor::block_on(async {
        let kernel = HostKernel::new("test");
        kernel
            .register_resource_port(
                ID,
                PORT,
                "host_port:harness:v1",
                &["llm:use", "storage:journal:self"],
                |host| async move {
                    host.resource_operations(
                        |api| {
                            api.routes_register(
                                "GET",
                                "/sessions/{id}",
                                crate::route_handler(|_| async {
                                    crate::PluginHttpResponse::ok_json(&json!({"ok":true}))
                                }),
                            )?;
                            Ok(())
                        },
                        |_, _| Some("session.read"),
                    )
                },
            )
            .unwrap();
        let module = Arc::new(Module::default());
        let _fiber = kernel
            .mount_plugin(module.clone(), None, None)
            .await
            .unwrap();
        let old = module.0 .0.get().unwrap();
        let caller = PrincipalContext::local_desktop();
        let binding = old.bind_execution(&caller).unwrap();
        read(old, &caller).await.unwrap();

        let draft = kernel.defer_lifecycle([ID].into_iter()).unwrap();
        draft.preserve_executions(ID).unwrap();
        draft
            .view()
            .run(async {
                draft.retire_provider(&module.manifest()).unwrap();
            })
            .await;
        read(old, &caller).await.expect("live route while staging");
        draft.rollback().await;
        read(old, &caller).await.expect("live route after abort");

        let next = Arc::new(Module::default());
        let draft = kernel.defer_lifecycle([ID].into_iter()).unwrap();
        draft.preserve_executions(ID).unwrap();
        draft
            .view()
            .run(async {
                draft.retire_provider(&next.manifest()).unwrap();
                kernel.mount_plugin(next.clone(), None, None).await.unwrap();
            })
            .await;
        draft.commit().await;
        let current = next.0 .0.get().unwrap();
        assert!(kernel.routes().list_for_plugin(ID).is_empty());
        read(current, &caller).await.unwrap();
        assert!(read(old, &caller).await.is_err());
        binding
            .run(read(old, &caller))
            .await
            .expect("retained route");
        assert!(binding.run(read(current, &caller)).await.is_err());
        kernel.permissions().revoke_plugin_grants(ID);
        assert!(binding.run(read(old, &caller)).await.is_err());
        drop(binding);
        kernel.dispose().await;
    });
}
