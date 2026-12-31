use super::*;

const RUNTIME: &str = "agistack.agent-runtime";

async fn paused(kernel: &HostKernel, access: &str) -> Value {
    let mut principal = PrincipalContext::anonymous("default");
    principal.user_id = "session:permissions".into();
    principal.auth_method = "session_tool".into();
    principal.role = "member".into();
    let result = kernel
        .events()
        .request(EventEnvelope::new(
            "tools.invoke.cua",
            RUNTIME,
            &principal,
            json!({
                "session_id":"permissions",
                "arguments":{"method":"getApp","params":{"selector":NOTES,"access":access}}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        result["desktop_permission"]["code"], "CUA_APP_CONSENT_REQUIRED",
        "{result}"
    );
    result["desktop_permission"]["target"].clone()
}

#[tokio::test]
async fn local_review_only_grants_the_bound_level_and_invalidates_old_cards() {
    let (kernel, provider) = with_mock("desktop").await;
    let local = PrincipalContext::local_desktop();
    let review =
        |who: &PrincipalContext, source: &str, target: &Value, action: &str, revision: &Value| {
            kernel.events().request(EventEnvelope::new(
                "cua.permission.review",
                source,
                who,
                json!({
                    "session_id":"permissions","permission":"application","target":target,
                    "action":action,"revision":revision,
                }),
            ))
        };
    let target = paused(&kernel, "view").await;
    let preview = review(&local, RUNTIME, &target, "preview", &Value::Null)
        .await
        .unwrap();
    assert_eq!(preview["state"], "request", "{preview}");
    assert_eq!(preview["application_name"], "Notes");
    assert_eq!(preview["access"], "view");
    let rev = &preview["revision"];
    assert!(review(&local, "agistack.cua", &target, "allow", rev)
        .await
        .is_err());
    let mut remote = local.clone();
    remote.auth_method = "session_tool".into();
    assert!(review(&remote, RUNTIME, &target, "allow", rev)
        .await
        .is_err());
    assert!(
        review(&local, RUNTIME, &json!({"consent_app":NOTES}), "allow", rev)
            .await
            .is_err()
    );
    assert!(review(&local, RUNTIME, &target, "allow", &json!("stale"))
        .await
        .is_err());
    let mut changed = target.clone();
    changed["access"] = json!("control");
    assert!(review(&local, RUNTIME, &changed, "allow", rev)
        .await
        .is_err());
    let grant = review(&local, RUNTIME, &target, "allow", rev)
        .await
        .unwrap();
    assert_eq!(grant["granted"], "view");
    assert!(review(&local, RUNTIME, &target, "allow", rev)
        .await
        .is_err());
    let upgrade = paused(&kernel, "control").await;
    let offer = review(&local, RUNTIME, &upgrade, "preview", &Value::Null)
        .await
        .unwrap();
    let allow = review(&local, RUNTIME, &upgrade, "allow", &offer["revision"])
        .await
        .unwrap();
    assert_eq!(allow["granted"], "control");
    let reduced = review(&local, RUNTIME, &upgrade, "downgrade", &allow["revision"])
        .await
        .unwrap();
    assert_eq!(reduced["granted"], "view");
    assert!(
        review(&local, RUNTIME, &upgrade, "allow", &offer["revision"])
            .await
            .is_err()
    );
    let revoked = review(&local, RUNTIME, &upgrade, "revoke", &reduced["revision"])
        .await
        .unwrap();
    assert_eq!(revoked["state"], "revoked");
    assert!(revoked["granted"].is_null());
    assert!(provider
        .dispatched_methods()
        .iter()
        .all(|m| m == "listApps" || m == "releaseHeldInputs"));
    kernel.dispose().await;
}
