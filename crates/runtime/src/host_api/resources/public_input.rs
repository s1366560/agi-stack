//! Opt-in inputs for authenticated, guest-only endpoints. The signed route
//! declares its public fields. No raw HTTP credentials, files or transport
//! proof are supplied to this endpoint.
use super::ScopedHostApi;
use crate::{PluginHttpRequest, RouteAuthMode, RouteResponseMode};
use serde_json::Value;

impl ScopedHostApi {
    pub(crate) fn public_guest_input(&self, req: &PluginHttpRequest) -> Option<&Value> {
        if self.manifest().delivery.is_none()
            || req.plugin_id != self.plugin_id()
            || !req.path_params.is_empty()
            || !req.relative_path.starts_with("/guest/")
            || !req.relative_path[7..].split('/').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            })
        {
            return None;
        }
        self.manifest()
            .routes
            .iter()
            .find(|r| {
                r.method == req.method
                    && r.path == req.relative_path
                    && r.auth == RouteAuthMode::Required
                    && r.permission.as_ref().is_some_and(|p| !p.is_empty())
                    && r.response_mode == RouteResponseMode::Unary
            })?
            .request_schema
            .as_ref()?
            .get("x-agistack-public-input")
            .filter(|schema| schema.is_object())
    }
}

pub(super) fn project(guest: &mut agistack_plugin_abi::PluginHttpRequest, schema: &Value) {
    let declared = |location: &str, key: &str| {
        schema[location]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|name| name == key))
    };
    // The public_ namespace is intentionally separate from request proofs,
    // credential fields, attachments and native operation arguments.
    let public = |key: &str| {
        key.starts_with("public_")
            && key.len() <= 64
            && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    };
    guest
        .query
        .retain(|k, v| public(k) && declared("query", k) && v.len() <= 4096);
    guest.headers.retain(|k, v| {
        matches!(k.as_str(), "accept-language" | "content-type")
            && declared("headers", k)
            && v.len() <= 512
    });
    guest.full_path = format!("/api/v1/p/{}{}", guest.plugin_id, guest.relative_path);
    let raw = std::mem::take(&mut guest.body);
    if raw.len() <= 64 * 1024 {
        if let Ok(Value::Object(mut body)) = serde_json::from_slice(&raw) {
            body.retain(|k, v| public(k) && declared("body", k) && !v.is_array() && !v.is_object());
            guest.body = serde_json::to_vec(&body).unwrap_or_default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn projects_only_declared_scalars_and_no_raw_url_or_transport_metadata() {
        let mut request=PluginHttpRequest{
            plugin_id:"test.guest".into(), method:"POST".into(),
            relative_path:"/guest/compute".into(),full_path:"/guest/compute?private=1".into(),
            path_params: Default::default(),
            query:[("public_size".into(),"2".into()),("private".into(),"1".into())].into(),
            headers:[("cookie".into(),"private".into()),("accept-language".into(),"fr".into()),("x-internal".into(),"private".into())].into(),
            body:br#"{"public_count":3,"public_nested":{"secret":true},"key":"private","public_other":4}"#.to_vec(),
            trace_id:String::new(),principal:crate::PrincipalContext::local_desktop(),
        };
        let schema = json!({"headers":["accept-language","cookie","x-internal"],"query":["public_size","private"],"body":["public_count","public_nested","key"]});
        let mut guest = agistack_plugin_abi::PluginHttpRequest::from(&request);
        project(&mut guest, &schema);
        assert_eq!(guest.query, [("public_size".into(), "2".into())].into());
        assert_eq!(
            guest.headers,
            [("accept-language".into(), "fr".into())].into()
        );
        assert!(!guest.full_path.contains('?'));
        assert_eq!(guest.body, br#"{"public_count":3}"#);
        request.body = vec![b' '; 65537];
        let mut guest = agistack_plugin_abi::PluginHttpRequest::from(&request);
        project(&mut guest, &schema);
        assert!(guest.body.is_empty());
    }
}
