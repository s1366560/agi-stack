//! Isolated HTTP routes for standalone `agistack.skills-rules` Wasm guest:
//! `GET /skills`, `POST /skills`, `GET /skills/{name}`, `PUT /skills/{name}`,
//! `GET /rules`, and `POST /reload`.
use agistack_plugin_sdk::{GuestHostApi, PluginHttpRequest, PluginHttpResponse};
use agistack_skill_core::{is_valid_skill_name, parse_skill_markdown};
use agistack_skills_rules_contracts::{
    SkillSummaryDto, SkillWriteRequest, ToggleSkillRequest, UpsertSkillRequest,
    TOPIC_SKILLS_CHANGED,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::detail::load_skill_detail;
use super::ports::{
    authorize_existing_session, error_response, fs_roots, json_response, load_overrides,
    map_err_to_http, FsTarget, RootsReply, HOST_WORKSPACE_FS, MAX_SKILL_BYTES, OVERRIDES_KEY,
};
use super::rules::{paginate_response, scan_rules};
use super::scanner::{materialize_skills, ScanReport, SkillSource};

const MANAGE_PERMISSION: &str = "agistack.skills-rules:manage";

#[derive(Deserialize)]
#[serde(untagged)]
enum WriteBody {
    Explicit(SkillWriteRequest),
    Legacy(UpsertSkillRequest),
}

struct WriteIntent {
    name: String,
    content: String,
    expected: Option<String>,
    workspace_token: Option<String>,
}

impl WriteBody {
    fn into_intent(self, dynamic: bool) -> Result<WriteIntent, (u16, String)> {
        match self {
            Self::Explicit(SkillWriteRequest::Create {
                name,
                markdown,
                workspace_token,
            }) => Ok(WriteIntent {
                name,
                content: markdown,
                expected: None,
                workspace_token: Some(workspace_token),
            }),
            Self::Explicit(SkillWriteRequest::Edit {
                name,
                markdown,
                expected_file_version,
            }) => Ok(WriteIntent {
                name,
                content: markdown,
                expected: Some(expected_file_version),
                workspace_token: None,
            }),
            Self::Legacy(body) if !dynamic && body.expected_revision.is_none() => Ok(WriteIntent {
                name: body.name,
                content: body.content,
                expected: None,
                workspace_token: None,
            }),
            Self::Legacy(_) => Err((409, "skill already exists or source changed".into())),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct ReloadRequest {
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    roots: Vec<String>,
}

fn decode_body_or_default<T: serde::de::DeserializeOwned + Default>(
    req: &PluginHttpRequest,
) -> Result<T, String> {
    if req.body.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(&req.body).map_err(|e| format!("invalid JSON body: {e}"))
}

fn decode_body<T: serde::de::DeserializeOwned>(req: &PluginHttpRequest) -> Result<T, String> {
    serde_json::from_slice(&req.body).map_err(|e| format!("invalid JSON body: {e}"))
}

struct ResolvedScope {
    target: Option<FsTarget>,
    reply: RootsReply,
}

async fn resolve_route_roots(
    host: &GuestHostApi,
    req: &PluginHttpRequest,
    allow_selection: bool,
) -> Result<ResolvedScope, PluginHttpResponse> {
    if req.query.get("workspace").map(String::as_str) == Some("none") {
        if let Some(sid) = req.query.get("session_id").map(String::as_str) {
            authorize_existing_session(host, sid).await?;
        }
        let mut reply = fs_roots(host, &FsTarget::active(), Vec::new())
            .await
            .map_err(map_err_to_http)?;
        reply.roots.clear();
        reply.is_primary_active = false;
        return Ok(ResolvedScope {
            target: None,
            reply,
        });
    }
    if let Some(sid) = req.query.get("session_id").map(String::as_str) {
        let target = FsTarget::session(sid.to_owned());
        let reply = fs_roots(host, &target, Vec::new())
            .await
            .map_err(map_err_to_http)?;
        return Ok(ResolvedScope {
            target: Some(target),
            reply,
        });
    }
    if allow_selection {
        if let Some(raw) = req.query.get("selection").map(String::as_str) {
            let parsed: Value = serde_json::from_str(raw)
                .map_err(|_| error_response(400, "invalid workspace selection"))?;
            let target = FsTarget::selection(parsed);
            let reply = fs_roots(host, &target, Vec::new())
                .await
                .map_err(map_err_to_http)?;
            return Ok(ResolvedScope {
                target: Some(target),
                reply,
            });
        }
    }
    let target = FsTarget::active();
    let reply = fs_roots(host, &target, Vec::new())
        .await
        .map_err(map_err_to_http)?;
    Ok(ResolvedScope {
        target: Some(target),
        reply,
    })
}

pub(super) async fn handle_route(
    req: PluginHttpRequest,
    host: &GuestHostApi,
) -> PluginHttpResponse {
    match (req.method.as_str(), req.relative_path.as_str()) {
        ("GET", "/skills") => get_skills(req, host).await,
        ("POST", "/skills") => post_skills(req, host).await,
        ("GET", "/rules") => get_rules(req, host).await,
        ("POST", "/reload") => post_reload(req, host).await,
        ("GET", path) if path.starts_with("/skills/") => get_skill_detail(req, host).await,
        ("PUT", path) if path.starts_with("/skills/") => put_skill_toggle(req, host).await,
        _ => PluginHttpResponse::not_found(),
    }
}

async fn get_skills(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let scope = match resolve_route_roots(host, &req, true).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let view = materialize_skills(
        host,
        scope.target.as_ref(),
        &scope.reply.roots,
        scope.reply.is_primary_active,
        scope.reply.is_cloud,
    )
    .await;
    let user_only = req
        .query
        .get("user_invocable_only")
        .is_some_and(|v| v == "true" || v == "1");
    let items: Vec<&SkillSummaryDto> = view
        .skills
        .values()
        .filter(|s| !user_only || (s.summary.enabled && s.summary.invocation.user_invocable))
        .map(|s| &s.summary)
        .collect();
    let mut resp = paginate_response(&view.scan, &req, scope.reply.revision, &items);
    if resp.status == 200 {
        let profile_allows_writes = !scope.reply.is_cloud || scope.reply.caller_superadmin;
        let has_manage = host
            .check_principal_permission(MANAGE_PERMISSION)
            .await
            .unwrap_or(false);
        let can_manage = profile_allows_writes && has_manage;
        let workspace_token = scope
            .reply
            .roots
            .first()
            .filter(|_| can_manage && scope.reply.is_primary_active)
            .and_then(|r| r.workspace_token.clone());
        #[derive(Serialize)]
        struct ScanHeader<'a> {
            #[serde(flatten)]
            report: &'a ScanReport,
            #[serde(skip_serializing_if = "Option::is_none")]
            workspace_token: Option<String>,
            can_manage: bool,
        }
        if let Ok(encoded) = serde_json::to_string(&ScanHeader {
            report: &view.scan,
            workspace_token,
            can_manage,
        }) {
            resp.headers
                .insert("x-agistack-skills-scan".to_owned(), encoded);
        }
    }
    resp
}

async fn post_skills(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let scope = match resolve_route_roots(host, &req, false).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if scope.reply.is_cloud && !scope.reply.caller_superadmin {
        return error_response(
            403,
            "forbidden: editing host workspace skills requires platform superadmin in cloud profile",
        );
    }
    let body: WriteBody = match decode_body(&req) {
        Ok(v) => v,
        Err(e) => return error_response(400, e),
    };
    let intent = match body.into_intent(scope.reply.dynamic) {
        Ok(v) => v,
        Err((status, msg)) => return error_response(status, msg),
    };
    let name = intent.name.trim().to_owned();
    if !is_valid_skill_name(&name) {
        return error_response(400, "skill name must use lowercase kebab-case");
    }
    if intent.content.len() > MAX_SKILL_BYTES {
        return error_response(400, "skill content exceeds the 256 KiB limit");
    }
    let Ok(parsed) = parse_skill_markdown(&intent.content) else {
        return error_response(400, "invalid SKILL.md frontmatter");
    };
    if parsed.name != name {
        return error_response(
            400,
            "frontmatter name does not match requested skill name",
        );
    }
    if scope.reply.roots.is_empty() {
        return error_response(400, "no workspace folder available to save skill");
    }
    if !scope.reply.is_primary_active {
        return error_response(403, "secondary workspace is read-only");
    }
    let before = materialize_skills(
        host,
        scope.target.as_ref(),
        &scope.reply.roots,
        true,
        scope.reply.is_cloud,
    )
    .await;
    let existing = before.skills.get(&name);
    if existing.is_some() != intent.expected.is_some() {
        return error_response(409, "skill already exists or source changed");
    }
    if intent.expected.is_some() {
        let editable = matches!(
            existing.map(|e| &e.source),
            Some(SkillSource::WorkspaceFile { editable: true, .. })
        );
        if !editable {
            return error_response(409, "skill already exists or source changed");
        }
    }
    let rel_path = format!(".agents/skills/{name}/SKILL.md");
    let write_reply = match host
        .events_request(
            HOST_WORKSPACE_FS,
            json!({
                "op": "write_atomic",
                "scope": "active_workspace",
                "root_index": 0,
                "rel_path": rel_path,
                "content": intent.content,
                "expected_file_version": intent.expected,
                "expected_workspace_token": intent.workspace_token,
                "create_dirs": intent.expected.is_none(),
                "required_permission": MANAGE_PERMISSION,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => return map_err_to_http(err),
    };
    let status = write_reply["status"].as_u64().unwrap_or(500) as u16;
    if status != 200 {
        let msg = write_reply["error"]
            .as_str()
            .unwrap_or("skill write conflict");
        return error_response(status, msg);
    }
    let version = write_reply["file_version"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let _ = host
        .events_publish(
            TOPIC_SKILLS_CHANGED,
            json!({ "reason": "upserted", "name": name }),
        )
        .await;
    let after = materialize_skills(
        host,
        scope.target.as_ref(),
        &scope.reply.roots,
        true,
        scope.reply.is_cloud,
    )
    .await;
    let Some(rec) = after.skills.get(&name) else {
        return error_response(503, "saved skill could not be verified");
    };
    match load_skill_detail(host, rec, after.override_revision, true).await {
        Some(detail) if detail.file_version.as_deref() == Some(version.as_str()) => {
            json_response(200, json!(detail))
        }
        _ => error_response(503, "saved skill could not be verified"),
    }
}

fn skill_name_param(req: &PluginHttpRequest) -> String {
    req.path_params
        .get("name")
        .cloned()
        .or_else(|| {
            req.relative_path
                .strip_prefix("/skills/")
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default()
}

async fn get_skill_detail(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let name = skill_name_param(&req);
    let scope = match resolve_route_roots(host, &req, false).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let view = materialize_skills(
        host,
        scope.target.as_ref(),
        &scope.reply.roots,
        scope.reply.is_primary_active,
        scope.reply.is_cloud,
    )
    .await;
    let Some(rec) = view.skills.get(&name) else {
        return error_response(404, format!("unknown skill '{name}'"));
    };
    let can_edit_profile =
        (!scope.reply.is_cloud || scope.reply.caller_superadmin) && scope.reply.is_primary_active;
    match load_skill_detail(host, rec, view.override_revision, can_edit_profile).await {
        Some(detail) => json_response(200, json!(detail)),
        None => error_response(404, format!("unknown skill '{name}'")),
    }
}

async fn put_skill_toggle(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let name = skill_name_param(&req);
    let target = FsTarget::active();
    let reply = match fs_roots(host, &target, Vec::new()).await {
        Ok(r) => r,
        Err(err) => return map_err_to_http(err),
    };
    if reply.is_cloud && !reply.caller_superadmin {
        return error_response(
            403,
            "forbidden: toggling host workspace skills requires platform superadmin in cloud profile",
        );
    }
    let body: ToggleSkillRequest = match decode_body_or_default(&req) {
        Ok(v) => v,
        Err(e) => return error_response(400, e),
    };
    let before = materialize_skills(
        host,
        Some(&target),
        &reply.roots,
        reply.is_primary_active,
        reply.is_cloud,
    )
    .await;
    if !before.skills.contains_key(&name) {
        return error_response(404, format!("unknown skill '{name}'"));
    }
    let mut overrides = load_overrides(host).await;
    if let Some(expected) = body.expected_revision {
        if overrides.revision != expected {
            return error_response(
                409,
                format!(
                    "skill revision conflict: current revision is {}",
                    overrides.revision
                ),
            );
        }
    }
    overrides.toggles.insert(name.clone(), body.enabled);
    overrides.revision = overrides.revision.saturating_add(1);
    let next_rev = overrides.revision;
    if let Err(err) = host
        .storage_set(
            OVERRIDES_KEY,
            json!({
                "revision": overrides.revision,
                "toggles": overrides.toggles,
            }),
        )
        .await
    {
        return error_response(500, format!("failed to persist toggle: {}", err.message));
    }
    let _ = host
        .events_publish(
            TOPIC_SKILLS_CHANGED,
            json!({
                "reason": "toggle",
                "name": name,
                "enabled": body.enabled,
                "revision": next_rev,
            }),
        )
        .await;
    let after = materialize_skills(
        host,
        Some(&target),
        &reply.roots,
        reply.is_primary_active,
        reply.is_cloud,
    )
    .await;
    match after.skills.get(&name) {
        Some(rec) => json_response(200, json!(rec.summary)),
        None => error_response(404, format!("unknown skill '{name}'")),
    }
}

async fn get_rules(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let target = match req.query.get("session_id").map(String::as_str) {
        Some(sid) => FsTarget::session(sid.to_owned()),
        None => FsTarget::active(),
    };
    let reply = match fs_roots(host, &target, Vec::new()).await {
        Ok(r) => r,
        Err(err) => return map_err_to_http(err),
    };
    let (rules, report) = scan_rules(host, &target, &reply.roots).await;
    let metas: Vec<_> = rules.iter().map(|r| &r.meta).collect();
    paginate_response(&report, &req, reply.revision, &metas)
}

async fn post_reload(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let body: ReloadRequest = match decode_body_or_default(&req) {
        Ok(v) => v,
        Err(e) => return error_response(400, e),
    };
    let check_roots: Vec<String> = if body.roots.is_empty() {
        body.root
            .into_iter()
            .filter(|r| !r.trim().is_empty())
            .collect()
    } else {
        body.roots
    };
    let target = FsTarget::active();
    let reply = match fs_roots(host, &target, check_roots).await {
        Ok(r) => r,
        Err(err) => return map_err_to_http(err),
    };
    if reply.is_cloud && !reply.caller_superadmin {
        return error_response(
            403,
            "forbidden: host workspace skills/rules reload requires platform superadmin in cloud profile",
        );
    }
    if reply.check_roots_match_active == Some(false) {
        return error_response(409, "workspace must be switched through dev-workspace");
    }
    let skills = materialize_skills(
        host,
        Some(&target),
        &reply.roots,
        reply.is_primary_active,
        reply.is_cloud,
    )
    .await;
    let (rules, _) = scan_rules(host, &target, &reply.roots).await;
    let _ = host
        .events_publish(TOPIC_SKILLS_CHANGED, json!({ "reason": "reload" }))
        .await;
    json_response(
        200,
        json!({
            "skills_count": skills.skills.len(),
            "rules_count": rules.len(),
        }),
    )
}
