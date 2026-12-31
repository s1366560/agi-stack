use super::*;

#[tokio::test]
async fn view_only_authorizes_reads_but_blocks_both_raw_and_quickjs_writes_until_upgraded() {
    let (kernel, provider) = with_mock("desktop").await;
    let saved = owner(
        &kernel,
        DECISION,
        json!({"id":NOTES,"decision":"always_view"}),
    )
    .await;
    assert_eq!(saved["grants"][0]["decision"], "always_view");
    let select = invoke(&kernel, "getApp", json!({"selector": NOTES}))
        .await
        .unwrap();
    let handle = &select["output"]["appHandle"];
    assert!(invoke(&kernel, "listWindows", json!({"appHandle":handle}))
        .await
        .is_ok());
    let denied = invoke(
        &kernel,
        "typeText",
        json!({"appHandle":handle, "text":"private"}),
    )
    .await
    .unwrap_err();
    assert!(denied.to_string().contains("APP_CONSENT_REQUIRED"));
    let mut principal = PrincipalContext::anonymous("default");
    principal.user_id = "session:permissions".into();
    principal.auth_method = "session_tool".into();
    principal.role = "member".into();
    let script = |code: &str| {
        kernel.events().request(EventEnvelope::new(
            "tools.invoke.cua_run_code",
            "agistack.agent-runtime",
            &principal,
            json!({"session_id":"permissions","arguments":{"code":code}}),
        ))
    };
    for code in [
        "const app = await cua.getApp('com.demo.Notes'); await app.typeText('private');",
        "await cua.getApp('com.demo.Notes',{access:'control'});",
    ] {
        let result = script(code).await.unwrap();
        let target = &result["desktop_permission"]["target"];
        assert_eq!(target["consent_app"], NOTES);
        assert_eq!(target["revision"], saved["revision"]);
        assert_eq!(target["access"], "control");
        assert!(!target.to_string().contains("private"));
    }
    assert!(!provider
        .dispatched_methods()
        .contains(&"typeText".to_string()));
    let changed = owner(
        &kernel,
        DECISION,
        json!({"decision":"always_allow","id":NOTES,"revision":saved["revision"]}),
    )
    .await;
    assert_ne!(changed["revision"], saved["revision"]);
    let result = script("const app=await cua.getApp('com.demo.Notes',{access:'control'}); await app.typeText('ok'); return true;").await.unwrap();
    assert_eq!(result["output"]["result"], true);
    assert!(invoke(
        &kernel,
        "typeText",
        json!({"appHandle":handle, "text":"ok"})
    )
    .await
    .is_ok());
    owner(
        &kernel,
        DECISION,
        json!({"id":NOTES,"decision":"always_view","revision":changed["revision"]}),
    )
    .await;
    assert!(invoke(&kernel, "listWindows", json!({"appHandle":handle}))
        .await
        .unwrap_err()
        .to_string()
        .contains("INVALID_APP_HANDLE"));
    kernel.dispose().await;
}

#[tokio::test]
async fn stale_desktop_decisions_and_revocations_conflict_and_remote_settings_cannot_write() {
    let (kernel, _) = with_mock("desktop").await;
    let path = "/access/applications";
    let before = owner(&kernel, path, Value::Null).await;
    let saved = owner(
        &kernel,
        DECISION,
        json!({"id":NOTES,"decision":"always_view","revision":before["revision"]}),
    )
    .await;
    for (route, body) in [
        (
            DECISION,
            json!({"id":NOTES,"decision":"always_allow","revision":before["revision"]}),
        ),
        (
            "/access/revoke",
            json!({"id":NOTES,"revision":before["revision"]}),
        ),
        (
            "/access/retry-approval",
            json!({"id":NOTES,"revision":before["revision"]}),
        ),
    ] {
        let (status, error) = request(
            &kernel,
            PrincipalContext::local_desktop(),
            route,
            body.clone(),
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(error["failure"]["code"], "CUA_PERMISSION_CONFLICT");
        let mut remote = PrincipalContext::local_desktop();
        remote.auth_method = "jwt".into();
        assert_eq!(request(&kernel, remote, route, body).await.0, 403);
        assert_eq!(owner(&kernel, path, Value::Null).await, saved);
    }
    assert_eq!(
        owner(
            &kernel,
            "/access/revoke",
            json!({"id":NOTES,"revision":saved["revision"]})
        )
        .await["revoked"],
        true
    );
    kernel.dispose().await;
}
