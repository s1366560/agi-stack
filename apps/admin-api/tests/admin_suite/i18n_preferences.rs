//! SaaS i18n integration tests for `agistack-admin-api`:
//! - `Accept-Language` negotiation + `Content-Language` / `Vary: Accept-Language` headers
//! - Localized `AdminError` responses for `zh-CN` while preserving `code`, `params`, and canonical English audit records
//! - 4-level locale fallback chain (`user > tenant > Accept-Language > en`) and 3-level timezone fallback (`user > tenant > UTC`)
//! - Self-service `GET/PATCH /admin/api/v1/auth/preferences` and tenant `default_locale`/`default_timezone` updates.

use agistack_admin_api::seed::FIXTURE_SUPERADMIN_EMAIL;
use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::common::{issue_confirm, login_token, make_harness, send_json};

async fn send_json_lang(
    router: &axum::Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    accept_language: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    if let Some(lang) = accept_language {
        builder = builder.header(header::ACCEPT_LANGUAGE, lang);
    }
    let req = if let Some(val) = body {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(val.to_string()))
            .expect("build json request")
    } else {
        builder.body(Body::empty()).expect("build empty request")
    };
    let resp = router.clone().oneshot(req).await.expect("dispatch request");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 2 * 1024 * 1024)
        .await
        .expect("read body");
    let parsed = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    (status, headers, parsed)
}

#[tokio::test]
async fn admin_api_negotiates_locale_localizes_errors_and_persists_preferences() {
    let h = make_harness(None).await;

    // 1. Unauthenticated login failure with Accept-Language: zh-CN returns Chinese message + Content-Language.
    let (status, headers, body) = send_json_lang(
        &h.api,
        Method::POST,
        "/admin/api/v1/auth/login",
        None,
        Some("zh-CN,zh;q=0.9,en;q=0.8"),
        Some(json!({ "email": FIXTURE_SUPERADMIN_EMAIL, "password": "wrong-password" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        headers
            .get(header::CONTENT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
        Some("zh-CN")
    );
    assert!(headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|s| s.to_ascii_lowercase().contains("accept-language")));
    assert_eq!(body["error"]["code"], "unauthorized");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("邮箱或密码"));

    // 2. Authenticate superadmin and check /auth/me resolves Accept-Language fallback.
    let (token, _, _) = login_token(&h.api, FIXTURE_SUPERADMIN_EMAIL).await;
    let (me_status, me_headers, me_body) = send_json_lang(
        &h.api,
        Method::GET,
        "/admin/api/v1/auth/me",
        Some(&token),
        Some("zh-Hans-CN"),
        None,
    )
    .await;
    assert_eq!(me_status, StatusCode::OK);
    assert_eq!(
        me_headers
            .get(header::CONTENT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
        Some("zh-CN")
    );
    assert_eq!(me_body["effective_locale"], "zh-CN");
    assert_eq!(me_body["effective_timezone"], "UTC");

    let tenant_id = me_body["tenant_id"].as_str().unwrap().to_string();

    // 3. Configure tenant default_locale = zh-CN, default_timezone = Asia/Shanghai.
    let (patch_tenant_status, _, updated_tenant) = send_json(
        &h.api,
        Method::PATCH,
        &format!("/admin/api/v1/tenants/{tenant_id}"),
        Some(&token),
        Some(json!({
            "default_locale": "zh-CN",
            "default_timezone": "Asia/Shanghai",
        })),
    )
    .await;
    assert_eq!(patch_tenant_status, StatusCode::OK);
    assert_eq!(updated_tenant["default_locale"], "zh-CN");
    assert_eq!(updated_tenant["default_timezone"], "Asia/Shanghai");

    // 4. Tenant default overrides English Accept-Language.
    let (pref_status, pref_headers, pref_body) = send_json_lang(
        &h.api,
        Method::GET,
        "/admin/api/v1/auth/preferences",
        Some(&token),
        Some("en-US"),
        None,
    )
    .await;
    assert_eq!(pref_status, StatusCode::OK);
    assert_eq!(
        pref_headers
            .get(header::CONTENT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
        Some("zh-CN")
    );
    assert_eq!(pref_body["effective_locale"], "zh-CN");
    assert_eq!(pref_body["effective_timezone"], "Asia/Shanghai");

    // 5. User preference overrides tenant default.
    let (upd_status, upd_headers, upd_body) = send_json_lang(
        &h.api,
        Method::PATCH,
        "/admin/api/v1/auth/preferences",
        Some(&token),
        Some("zh-CN"),
        Some(json!({
            "preferred_locale": "en",
            "preferred_timezone": "America/New_York",
        })),
    )
    .await;
    assert_eq!(upd_status, StatusCode::OK);
    assert_eq!(
        upd_headers
            .get(header::CONTENT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
        Some("en")
    );
    assert_eq!(upd_body["preferred_locale"], "en");
    assert_eq!(upd_body["effective_locale"], "en");
    assert_eq!(upd_body["effective_timezone"], "America/New_York");

    // 6. Clear preferred_locale back to null -> inherits tenant default zh-CN, keeps user timezone.
    let (clr_status, clr_headers, clr_body) = send_json_lang(
        &h.api,
        Method::PATCH,
        "/admin/api/v1/auth/preferences",
        Some(&token),
        Some("en-US"),
        Some(json!({ "preferred_locale": null })),
    )
    .await;
    assert_eq!(clr_status, StatusCode::OK);
    assert_eq!(
        clr_headers
            .get(header::CONTENT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
        Some("zh-CN")
    );
    assert_eq!(clr_body["preferred_locale"], Value::Null);
    assert_eq!(clr_body["effective_locale"], "zh-CN");
    assert_eq!(clr_body["effective_timezone"], "America/New_York");

    // 7. Invalid timezone returns 400 with invalid_timezone code and localized zh-CN error message.
    let (bad_status, _, bad_body) = send_json_lang(
        &h.api,
        Method::PATCH,
        "/admin/api/v1/auth/preferences",
        Some(&token),
        Some("zh-CN"),
        Some(json!({ "preferred_timezone": "Not/A_Zone" })),
    )
    .await;
    assert_eq!(bad_status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_body["error"]["code"], "invalid_timezone");
    assert!(bad_body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("时区"));

    // 8. Canonical English audit action is preserved regardless of user locale, while
    // `localized_summary` renders on read according to the caller's effective locale.
    let (audit_status, _, audit_body) = send_json_lang(
        &h.api,
        Method::GET,
        "/admin/api/v1/audit?action=admin.preferences.update",
        Some(&token),
        Some("zh-CN"),
        None,
    )
    .await;
    assert_eq!(audit_status, StatusCode::OK);
    let items = audit_body["events"].as_array().unwrap();
    assert!(!items.is_empty());
    assert_eq!(items[0]["action"], "admin.preferences.update");
    let zh_summary = items[0]["localized_summary"].as_str().unwrap();
    assert!(zh_summary.contains("更新语言与时区偏好"));
    assert!(zh_summary.contains("允许"));

    // Switch caller preference back to English and verify the exact same stored audit event
    // renders its presentation `localized_summary` in English without altering `action`.
    let (en_pref_status, _, _) = send_json_lang(
        &h.api,
        Method::PATCH,
        "/admin/api/v1/auth/preferences",
        Some(&token),
        Some("en"),
        Some(json!({ "preferred_locale": "en" })),
    )
    .await;
    assert_eq!(en_pref_status, StatusCode::OK);
    let (audit_en_status, _, audit_en_body) = send_json_lang(
        &h.api,
        Method::GET,
        "/admin/api/v1/audit?action=admin.preferences.update",
        Some(&token),
        Some("en"),
        None,
    )
    .await;
    assert_eq!(audit_en_status, StatusCode::OK);
    let en_items = audit_en_body["events"].as_array().unwrap();
    assert_eq!(en_items[0]["action"], "admin.preferences.update");
    let en_summary = en_items[0]["localized_summary"].as_str().unwrap();
    assert!(en_summary.contains("Update locale/timezone preferences"));
    assert!(en_summary.contains("allowed"));

    // 9. Creating a tenant with an invalid default_timezone must fail with 400 and leave no
    // partial tenant row behind, so retrying with a valid timezone succeeds.
    let (bad_create_status, _, bad_create_body) = send_json_lang(
        &h.api,
        Method::POST,
        "/admin/api/v1/tenants",
        Some(&token),
        Some("zh-CN"),
        Some(json!({
            "id": "tenant-atomic",
            "name": "Atomic Tenant",
            "tier": "pro",
            "default_locale": "zh-CN",
            "default_timezone": "Mars/Olympus"
        })),
    )
    .await;
    assert_eq!(bad_create_status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_create_body["error"]["code"], "invalid_timezone");
    assert!(h
        .state
        .auth_store
        .get_tenant("tenant-atomic")
        .await
        .unwrap()
        .is_none());

    let (ok_create_status, _, ok_create_body) = send_json_lang(
        &h.api,
        Method::POST,
        "/admin/api/v1/tenants",
        Some(&token),
        Some("en"),
        Some(json!({
            "id": "tenant-atomic",
            "name": "Atomic Tenant",
            "tier": "pro",
            "default_locale": "zh-CN",
            "default_timezone": "Asia/Shanghai"
        })),
    )
    .await;
    assert_eq!(ok_create_status, StatusCode::OK);
    assert_eq!(ok_create_body["default_locale"], "zh-CN");
    assert_eq!(ok_create_body["default_timezone"], "Asia/Shanghai");

    // 10. Patching a tenant with a confirmed suspension AND an invalid locale must fail with 400
    // before redeeming the confirmation token or mutating the tenant's status.
    let ch = issue_confirm(
        &h.api,
        &token,
        "tenant.suspend",
        "tenant-atomic",
        json!({ "status": "suspended" }),
    )
    .await;
    let confirm_token = ch.confirm_token;
    let confirm_phrase = ch.required_phrase;

    let (bad_patch_status, _, bad_patch_body) = send_json_lang(
        &h.api,
        Method::PATCH,
        "/admin/api/v1/tenants/tenant-atomic",
        Some(&token),
        Some("en"),
        Some(json!({
            "status": "suspended",
            "default_locale": "bad;;locale",
            "confirm_token": confirm_token,
            "confirm_phrase": confirm_phrase,
            "idempotency_key": "idem-atomic-1"
        })),
    )
    .await;
    assert_eq!(bad_patch_status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_patch_body["error"]["code"], "invalid_locale");
    let still_active = h
        .state
        .auth_store
        .get_tenant("tenant-atomic")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        still_active.status,
        agistack_admin_contracts::AdminTenantStatus::Active
    );

    // Retrying with the same confirmation token and a valid locale succeeds atomically.
    let (ok_patch_status, _, ok_patch_body) = send_json_lang(
        &h.api,
        Method::PATCH,
        "/admin/api/v1/tenants/tenant-atomic",
        Some(&token),
        Some("en"),
        Some(json!({
            "status": "suspended",
            "default_locale": "en",
            "confirm_token": confirm_token,
            "confirm_phrase": confirm_phrase,
            "idempotency_key": "idem-atomic-1"
        })),
    )
    .await;
    assert_eq!(ok_patch_status, StatusCode::OK);
    assert_eq!(ok_patch_body["status"], "suspended");
    assert_eq!(ok_patch_body["default_locale"], "en");
}
