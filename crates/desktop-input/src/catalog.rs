//! Local, read-only application selection. Never accept an application label, path or handle
//! from the browser or acquire a native application handle as a side effect of searching.
use super::*;
use agistack_adapters_cua::DshCuaRequest;
use agistack_cua_contracts::CuaApplicationCandidateDto as Candidate;
use std::collections::HashMap;

const ROUTE: &str = "/access/catalog";

pub(super) fn authorized(host: &ScopedHostApi, req: &PluginHttpRequest) -> bool {
    host.runtime_profile() == "desktop"
        && req.principal.auth_method == "local_ipc"
        && host
            .manifest()
            .routes
            .iter()
            .any(|route| route.path == ROUTE)
        && host
            .require_capability(&req.principal.tenant_id, "route:register:/access/catalog")
            .is_ok()
        && host
            .check_principal_permission(&req.principal, "agistack.cua:manage")
            .is_ok()
}

pub(super) fn register(host: &ScopedHostApi, engine: Arc<DshCuaEngine>) -> RuntimeResult<()> {
    if !host
        .manifest()
        .routes
        .iter()
        .any(|route| route.path == ROUTE)
    {
        return Ok(());
    }
    let access = host.clone();
    let registration = host.routes_register(
        "GET",
        ROUTE,
        route_handler(move |req| {
            let host = access.clone();
            let eng = engine.clone();
            async move {
                let mut rows = match applications(&host, &eng, &req).await {
                    Ok(rows) => rows,
                    Err(error) => return error,
                };
                let query = req
                    .query
                    .get("q")
                    .map(|q| q.trim().to_lowercase())
                    .unwrap_or_default();
                rows.retain(|row| {
                    row.id.to_lowercase().contains(&query)
                        || row.app_name.to_lowercase().contains(&query)
                });
                rows.truncate(16);
                if !rows.is_empty() {
                    if let Some((_, provider)) = eng.registry.current() {
                        let ids: Vec<_> = rows.iter().map(|row| row.id.clone()).collect();
                        let mut icons = provider.application_icons(&ids).await;
                        for row in &mut rows {
                            row.icon_data_url = icons.remove(&row.id).filter(|url| {
                                url.starts_with("data:image/png;base64,") && url.len() <= 16384
                            });
                        }
                    }
                }
                if !authorized(&host, &req) {
                    return refusal(403, "DESKTOP_OWNER_REQUIRED");
                }
                PluginHttpResponse::ok_json(&rows).with_header("Cache-Control", "no-store")
            }
        }),
    );
    // Explicit historical grant lists must remain narrow. Desktop management still supports
    // exact manual IDs, but neither the catalog nor its POST recheck may enumerate applications.
    match registration {
        Ok(_) => Ok(()),
        Err(agistack_plugin_sdk::native::RuntimeError::PermissionDenied { capability, .. })
            if capability == "route:register:/access/catalog" =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

pub(super) async fn applications(
    host: &ScopedHostApi,
    engine: &DshCuaEngine,
    req: &PluginHttpRequest,
) -> Result<Vec<Candidate>, PluginHttpResponse> {
    if !authorized(host, req) {
        return Err(refusal(403, "DESKTOP_OWNER_REQUIRED"));
    }
    let listing = super::super::listing::Listing::select(host, &req.principal)
        .await
        .map_err(|_| refusal(403, "LISTING_DISABLED"))?;
    let response = engine
        .execute(
            "desktop-settings",
            &DshCuaRequest {
                method: "listApps".into(),
                params: json!({}),
            },
        )
        .await
        .map_err(|_| refusal(503, "CATALOG_UNAVAILABLE"))?;
    let Value::Array(rows) = listing.apply("listApps", response) else {
        return Err(refusal(503, "CATALOG_UNAVAILABLE"));
    };
    Ok(candidates(&rows))
}

fn candidates(rows: &[Value]) -> Vec<Candidate> {
    // The native selector requires precisely one running instance per bundle ID.
    let mut counts = HashMap::<&str, usize>::new();
    for id in rows.iter().filter_map(|r| r["id"].as_str()) {
        *counts.entry(id).or_default() += 1;
    }
    rows.iter()
        .filter_map(|row| {
            let id = row["id"].as_str()?;
            if counts[id] != 1
                || !valid_id(id)
                || is_forbidden_app_target(id)
                || row["bundleId"]
                    .as_str()
                    .is_some_and(|canonical| canonical != id)
            {
                return None;
            }
            let name = row["displayName"]
                .as_str()
                .or_else(|| row["name"].as_str())
                .filter(|name| {
                    !name.is_empty() && name.len() <= 256 && !name.contains(char::is_control)
                })
                .unwrap_or(id);
            Some(Candidate {
                id: id.to_owned(),
                app_name: name.to_owned(),
                icon_data_url: None,
            })
        })
        .collect()
}

#[test]
fn names_are_labels_only_and_ambiguous_ids_are_not_selectable() {
    let rows = candidates(&[
        json!({"id":"com.one.App","name":"Editor","pid":1}),
        json!({"id":"com.two.App","name":"Editor","pid":2}),
        json!({"id":"com.three.App","bundleId":"com.other.App"}),
        json!({"id":"com.four.App","pid":3}),
        json!({"id":"com.four.App","pid":4}),
        json!({"id":"com.apple.Passwords"}),
        json!({"id":"*"}),
    ]);
    assert_eq!(
        rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["com.one.App", "com.two.App"]
    );
}
