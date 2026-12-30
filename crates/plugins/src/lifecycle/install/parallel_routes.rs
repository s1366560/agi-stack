//! Add an authenticated control endpoint without changing any existing call.

use agistack_runtime::scoped_api::service::service_name;
use agistack_runtime::{
    permission_matches, session_module, PluginManifestV2, PluginRuntimeKind, RouteAuthMode,
    RouteResponseMode,
};

/// The installer sets `restoring` only for a revision-checked rollback to
/// the retained digest. Restoring an endpoint still needs fresh approval.
pub(super) fn compatible(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    approved: &[&str],
    restoring: bool,
) -> bool {
    let removing = restoring && before.routes.len() > next.routes.len();
    let (base, extended) = if removing {
        (next, before)
    } else {
        (before, next)
    };
    if base.runtime.kind != PluginRuntimeKind::WasmModule
        || !base.runtime.parallel
        || !base.ui.sandboxed()
        || session_module(base)
        || !matches!(service_name(base), Ok(None))
    {
        return false;
    }
    let Some([get, post]) = extended.routes.strip_prefix(base.routes.as_slice()) else {
        return false;
    };
    // A new static path could take precedence over a parameter or wildcard
    // in an old panel's requests. Limit this transition to literal paths.
    if !literal_path(&get.path)
        || base.routes.iter().any(|r| {
            !literal_path(&r.path)
                || r.path == get.path
                || r.method == "WS"
                || r.response_mode != RouteResponseMode::Unary
        })
        || get.method != "GET"
        || post.method != "POST"
        || get.path != post.path
        || get.permission != post.permission
        || get
            .permission
            .as_deref()
            .is_none_or(|p| p.trim().is_empty() || p.contains('*'))
        || [get, post].iter().any(|route| {
            route.auth != RouteAuthMode::Required || route.response_mode != RouteResponseMode::Unary
        })
    {
        return false;
    }

    let grant = format!("route:register:{}", get.path);
    if (!removing && !approved.contains(&grant.as_str()))
        || extended.permissions.required.len() != base.permissions.required.len() + 1
        || base
            .permissions
            .required
            .iter()
            .chain(&base.permissions.optional)
            .any(|existing| permission_matches(existing, &grant))
    {
        return false;
    }
    // Normalize only the reviewed extension and the existing sidebar
    // regrouping exception. Every other signed declaration must match.
    let mut prior = extended.clone();
    prior.routes.truncate(base.routes.len());
    prior.permissions.required.retain(|p| p != &grant);
    prior.version.clone_from(&base.version);
    for (view, old) in prior.ui.views.iter_mut().zip(&base.ui.views) {
        view.nav_group.clone_from(&old.nav_group);
    }
    prior == *base
}

fn literal_path(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const GRANT: &str = "route:register:/actions";

    fn releases() -> (PluginManifestV2, PluginManifestV2) {
        let mut base = PluginManifestV2::new(
            "test.board",
            "Board",
            "1.0.0",
            PluginRuntimeKind::WasmModule,
        );
        base.runtime.parallel = true;
        base.permissions.required = vec![
            "route:register:/state".into(),
            "ui:view".into(),
            "ui:client_module".into(),
        ];
        base.ui.isolation = Some("sandbox".into());
        base.ui.views = serde_json::from_value(json!([{
            "id":"board", "title":"Board", "nav_group":"automations",
            "renderer":"client_module", "entry":"ui/client.mjs"
        }]))
        .unwrap();
        base.routes = serde_json::from_value(json!([{"method":"GET","path":"/state"}])).unwrap();
        let mut next = base.clone();
        next.version = "1.1.0".into();
        next.ui.views[0].nav_group = "work".into();
        next.permissions.required.insert(1, GRANT.into());
        for method in ["GET", "POST"] {
            next.routes.push(
                serde_json::from_value(json!({
                    "method":method, "path":"/actions", "auth":"required",
                    "permission":"test.agent:write"
                }))
                .unwrap(),
            );
        }
        (base, next)
    }

    #[test]
    fn adding_routes_needs_the_exact_grant_even_after_a_rollback() {
        let (base, next) = releases();
        assert!(compatible(&base, &next, &[GRANT], false));
        assert!(!compatible(&base, &next, &[], false));
        assert!(!compatible(&base, &next, &["route:register:*"], false));
        assert!(!compatible(&base, &next, &["route:register:/other"], false));
        assert!(!compatible(&next, &base, &[GRANT], false));
        assert!(compatible(&next, &base, &[], true));
        assert!(!compatible(&base, &next, &[], true));
        assert!(compatible(&base, &next, &[GRANT], true));
    }

    #[test]
    fn both_directions_preserve_existing_routes_and_authority() {
        let (base, next) = releases();
        let deny = |edit: fn(&mut PluginManifestV2)| {
            let mut changed = next.clone();
            edit(&mut changed);
            assert!(!compatible(&base, &changed, &[GRANT], false));
            assert!(!compatible(&changed, &base, &[], true));
        };
        deny(|m| m.routes[0].permission = Some("test.agent:read".into()));
        deny(|m| m.routes[0].response_schema = Some(json!({"type":"string"})));
        deny(|m| m.routes[0].path = "/different".into());
        deny(|m| m.routes[1].auth = RouteAuthMode::Public);
        deny(|m| m.routes[2].auth = RouteAuthMode::Optional);
        deny(|m| m.routes[1].permission = None);
        deny(|m| m.routes[1..].iter_mut().for_each(|r| r.permission = None));
        deny(|m| {
            for route in &mut m.routes[1..] {
                route.permission = Some("test.agent:*".into());
            }
        });
        deny(|m| m.routes[2].permission = Some("test.agent:read".into()));
        deny(|m| m.routes[2].method = "DELETE".into());
        deny(|m| m.routes[2].path = "/other".into());
        deny(|m| m.routes[1].response_mode = RouteResponseMode::SseStream);
        deny(|m| m.routes.push(m.routes[2].clone()));
        deny(|m| m.permissions.required.retain(|p| p != GRANT));
        deny(|m| m.permissions.required.push(GRANT.into()));
        deny(|m| m.permissions.optional.push("storage:kv:self".into()));
        deny(|m| m.settings.secret_fields.push("secret".into()));
        deny(|m| m.ui.views[0].entry = Some("ui/other.mjs".into()));
        deny(|m| m.runtime.parallel = false);
    }

    #[test]
    fn never_shadows_an_existing_route_or_changes_a_durable_binding() {
        let (mut base, mut next) = releases();
        for m in [&mut base, &mut next] {
            m.routes[0].response_mode = RouteResponseMode::SseStream;
        }
        assert!(!compatible(&base, &next, &[GRANT], false));
        assert!(!compatible(&next, &base, &[], true));
        for path in ["/actions", "/actions/", "/{name}", "/{*rest}"] {
            let (mut base, mut next) = releases();
            for m in [&mut base, &mut next] {
                m.routes[0].path = path.into();
            }
            assert!(!compatible(&base, &next, &[GRANT], false));
            assert!(!compatible(&next, &base, &[], true));
        }
        for extra in [
            "event:request:host.service.board",
            "event:request:host.session.document",
            "route:register:*",
        ] {
            let (mut base, mut next) = releases();
            for m in [&mut base, &mut next] {
                m.permissions.required.push(extra.into());
            }
            assert!(!compatible(&base, &next, &[GRANT], false));
            assert!(!compatible(&next, &base, &[], true));
        }
    }
}
