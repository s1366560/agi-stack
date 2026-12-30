//! A browser import can send cookies, but cannot attach a custom Authorization header.
//! Only the client module and combo GET handlers consult this store.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use agistack_plugins::ui::UiLeaseOwner;
use agistack_runtime::PrincipalContext;
use agistack_vault_auth::{verify_session_token, AuthClaims};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::contracts_host::ClientBootGraphDto;
use crate::state::ApiState;

const COOKIE: &str = "agistack_modules";
const LEASE_SESSION_COOKIE: &str = "agistack_lease_session";
const LEASE_SESSION_SCOPE_PREFIX: &str = "__session__:";
const SANDBOX_ASSET_SCOPE_PREFIX: &str = "sandbox_asset_";
const TTL: u64 = 120;
const MAX_TICKETS: usize = 2048;

/// Serializable browser ES module cookie ticket persisted in a multi-replica backend.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredAssetTicket {
    pub ticket_hash: String,
    pub session: AuthClaims,
    pub lease_id: Option<String>,
    pub valid_until_secs: u64,
    pub revisions: BTreeMap<String, String>,
}

/// Optional distributed persistence backend for multi-replica Cloud deployments
/// (e.g. PostgreSQL `client_asset_tickets`).
pub trait AssetTicketBackend: Send + Sync {
    /// Persist a hashed asset ticket and opportunistically prune expired tickets
    /// relative to `now_secs`.
    fn insert(&self, ticket: StoredAssetTicket, now_secs: u64) -> Result<(), String>;

    /// Look up a non-expired ticket by its SHA-256 hex digest.
    fn lookup(&self, ticket_hash: &str, now_secs: u64)
        -> Result<Option<StoredAssetTicket>, String>;

    /// Revoke all tickets matching `(user_id, session_id, tenant_id)` and optional `lease_id`,
    /// returning the distinct `Option<String>` cookie scopes whose cookies should be cleared.
    ///
    /// When `lease_id` is `None` (session logout), implementations MUST omit any lease ID
    /// still backed by another active login so transferred lease cookies are not cleared.
    fn revoke_for_session(
        &self,
        user_id: &str,
        session_id: &str,
        tenant_id: &str,
        lease_id: Option<&str>,
        now_secs: u64,
    ) -> Result<Vec<Option<String>>, String>;
}

#[derive(Clone, Default)]
pub(crate) struct AssetTickets {
    tickets: Arc<Mutex<VecDeque<Ticket>>>,
    backend: Option<Arc<dyn AssetTicketBackend>>,
    // A lease renewal and its HTTP ticket form one operation with respect
    // to close. Asset GETs and unrelated boot graphs never wait on this lock.
    pub(crate) leases: Arc<tokio::sync::RwLock<()>>,
}

impl AssetTickets {
    pub(crate) fn with_backend(mut self, backend: Arc<dyn AssetTicketBackend>) -> Self {
        self.backend = Some(backend);
        self
    }
}

struct Ticket {
    key: String,
    session: AuthClaims,
    lease: Option<String>,
    valid_until: u64,
    revisions: Arc<BTreeMap<String, String>>,
}

fn now() -> Result<u64, StatusCode> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

fn verify_membership(state: &ApiState, session: &AuthClaims) -> Result<(), StatusCode> {
    if session.session_id.is_empty()
        || state
            .identity
            .get_membership_role(&session.tenant_id, &session.user_id)
            .ok()
            .flatten()
            != Some(session.role)
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(())
}

pub(crate) fn issue(
    state: &ApiState,
    headers: &HeaderMap,
    graph: &ClientBootGraphDto,
) -> Result<HeaderValue, StatusCode> {
    issue_for(state, headers, graph, None)
}

fn bearer_session(state: &ApiState, headers: &HeaderMap) -> Result<AuthClaims, StatusCode> {
    let current = now()?;
    let jwt = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let session = verify_session_token(jwt.trim(), &state.jwt_secret, current)
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    verify_membership(state, &session)?;
    Ok(session)
}

pub(crate) fn lease_owner(
    state: &ApiState,
    principal: &PrincipalContext,
    headers: &HeaderMap,
) -> Result<UiLeaseOwner, StatusCode> {
    let session_id = match principal.auth_method.as_str() {
        "jwt" => bearer_session(state, headers)?.session_id,
        "local_ipc" | "local_dev" => String::new(),
        _ => return Err(StatusCode::UNAUTHORIZED),
    };
    Ok(UiLeaseOwner::new(&state.project_id, principal, &session_id))
}

fn lease_session_scope(session_id: &str) -> String {
    format!(
        "{LEASE_SESSION_SCOPE_PREFIX}{}",
        agistack_vault_auth::sha256_hex(session_id.as_bytes())
    )
}

fn cookie_name(lease: Option<&str>) -> String {
    match lease {
        None => COOKIE.into(),
        Some(id) if id.starts_with(LEASE_SESSION_SCOPE_PREFIX) => LEASE_SESSION_COOKIE.into(),
        Some(id) => format!("{COOKIE}_{id}"),
    }
}

fn asset_cookie(
    secure_transport: bool,
    lease: Option<&str>,
    key: &str,
    age: u64,
) -> Result<HeaderValue, StatusCode> {
    let secure = if secure_transport { "; Secure" } else { "" };
    let name = cookie_name(lease);
    HeaderValue::from_str(&format!(
        "{name}={key}; Max-Age={age}; Path=/api/v1/plugins/; HttpOnly; SameSite=Strict{secure}"
    ))
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// Issue one session-scoped `agistack_lease_session` cookie covering all live
/// UI leases owned by this login session. Live lease membership and pinned
/// module revisions are enforced authoritatively by `PluginManager::ui_lease_asset`
/// and `PluginManager::ui_lease`.
pub(crate) fn issue_lease_session(
    state: &ApiState,
    headers: &HeaderMap,
) -> Result<HeaderValue, StatusCode> {
    let session = bearer_session(state, headers)?;
    let scope = lease_session_scope(&session.session_id);
    issue_revisions(state, headers, BTreeMap::new(), Some(&scope))
}

pub(crate) fn issue_for(
    state: &ApiState,
    headers: &HeaderMap,
    graph: &ClientBootGraphDto,
    lease: Option<&str>,
) -> Result<HeaderValue, StatusCode> {
    let revisions_map: BTreeMap<String, String> = graph
        .plugins
        .iter()
        .map(|p| (p.plugin_id.clone(), p.rev.clone()))
        .collect();
    issue_revisions(state, headers, revisions_map, lease)
}

fn sandbox_asset_scope(plugin_id: &str) -> Result<String, StatusCode> {
    if !agistack_runtime::is_valid_plugin_id(plugin_id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(format!("{SANDBOX_ASSET_SCOPE_PREFIX}{plugin_id}"))
}

/// Mint a short-lived HttpOnly SameSite=Strict cookie ticket strictly scoped to
/// static `sandbox_iframe` assets of a single active plugin.
pub(crate) fn issue_sandbox_asset(
    state: &ApiState,
    headers: &HeaderMap,
    plugin_id: &str,
) -> Result<HeaderValue, StatusCode> {
    let scope = sandbox_asset_scope(plugin_id)?;
    let revisions_map = BTreeMap::from([(plugin_id.to_string(), "*".to_string())]);
    issue_revisions(state, headers, revisions_map, Some(&scope))
}

/// Authorize a `GET /api/v1/plugins/{id}/assets/{*path}` request via standard
/// auth headers (Bearer / API key / IPC / local no-auth) OR a valid plugin-scoped
/// HttpOnly sandbox asset cookie minted for `plugin_id`.
pub(crate) async fn resolve_sandbox_asset(
    state: &ApiState,
    headers: &HeaderMap,
    plugin_id: &str,
) -> Result<(), Response> {
    let normalize_unauth = |resp: Response| {
        if resp.status() == StatusCode::UNAUTHORIZED
            && resp.headers().get(header::CONTENT_TYPE).is_none()
        {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "missing or invalid credentials" })),
            )
                .into_response()
        } else {
            resp
        }
    };
    if headers.contains_key(header::AUTHORIZATION)
        || headers.contains_key("x-api-key")
        || headers.contains_key("x-agistack-ipc-secret")
        || !state.require_auth
    {
        AssetAccess::resolve(state, headers)
            .await
            .map_err(normalize_unauth)?;
        return Ok(());
    }
    let scope = sandbox_asset_scope(plugin_id).map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or invalid credentials" })),
        )
            .into_response()
    })?;
    let (access, _) = AssetAccess::resolve_for(state, headers, Some(&scope))
        .await
        .map_err(normalize_unauth)?;
    if !access.permits(plugin_id, "*") {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or invalid credentials" })),
        )
            .into_response());
    }
    Ok(())
}

fn issue_revisions(
    state: &ApiState,
    headers: &HeaderMap,
    revisions_map: BTreeMap<String, String>,
    lease: Option<&str>,
) -> Result<HeaderValue, StatusCode> {
    let session = bearer_session(state, headers)?;
    let current = now()?;
    let valid_until = (current + TTL).min(session.expires_at_secs);
    let age = valid_until.saturating_sub(current);
    if age == 0 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let key = agistack_vault_auth::secrets::try_generate_urlsafe_token(32)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let value = asset_cookie(state.secure_transport, lease, &key, age)?;
    if let Some(backend) = &state.asset_tickets.backend {
        let ticket_hash = agistack_vault_auth::sha256_hex(key.as_bytes());
        backend
            .insert(
                StoredAssetTicket {
                    ticket_hash,
                    session,
                    lease_id: lease.map(str::to_owned),
                    valid_until_secs: valid_until,
                    revisions: revisions_map,
                },
                current,
            )
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        return Ok(value);
    }
    let revisions = Arc::new(revisions_map);
    let mut tickets = state
        .asset_tickets
        .tickets
        .lock()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    tickets.retain(|t| t.valid_until > current);
    if tickets.len() >= MAX_TICKETS {
        tickets.pop_front();
    }
    tickets.push_back(Ticket {
        key,
        session,
        lease: lease.map(str::to_owned),
        valid_until,
        revisions,
    });
    Ok(value)
}

fn revoke_scope(
    state: &ApiState,
    session: &AuthClaims,
    current: u64,
    lease: Option<&str>,
) -> Result<BTreeSet<Option<String>>, StatusCode> {
    if let Some(backend) = &state.asset_tickets.backend {
        return backend
            .revoke_for_session(
                &session.user_id,
                &session.session_id,
                &session.tenant_id,
                lease,
                current,
            )
            .map(|items| items.into_iter().collect())
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE);
    }
    let mut expired = BTreeSet::new();
    let mut tickets = state
        .asset_tickets
        .tickets
        .lock()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    tickets.retain(|ticket| {
        let remove = ticket.session.session_id == session.session_id
            && ticket.session.user_id == session.user_id
            && ticket.session.tenant_id == session.tenant_id
            && (lease.is_none() || ticket.lease.as_deref() == lease);
        if remove {
            expired.insert(ticket.lease.clone());
        }
        !remove
    });
    if lease.is_none() {
        // A restored window may have transferred the same legacy lease to a new
        // login. Its cookie shares the old name but belongs to that login.
        for ticket in tickets
            .iter()
            .filter(|t| t.valid_until > current && t.lease.is_some())
        {
            expired.remove(&ticket.lease);
        }
    }
    Ok(expired)
}

fn has_cookie(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|h| h.split(';'))
        .filter_map(|s| s.trim().split_once('='))
        .any(|(k, _)| k == name)
}

/// Revoke lease asset cookies for either a single released lease or full logout.
/// When `revoke_session_cookie` is `true` (logout or the owner's last active lease
/// was released), revokes and expires `agistack_lease_session`.
pub(crate) fn revoke_lease(
    state: &ApiState,
    headers: &HeaderMap,
    lease: Option<&str>,
    revoke_session_cookie: bool,
) -> Result<Vec<HeaderValue>, StatusCode> {
    let session = bearer_session(state, headers)?;
    let current = now()?;
    let session_scope = lease_session_scope(&session.session_id);
    let mut expired = revoke_scope(state, &session, current, lease)?;
    if let Some(key) = lease {
        let legacy_name = cookie_name(Some(key));
        if has_cookie(headers, &legacy_name) {
            expired.insert(Some(key.to_owned()));
        }
        if revoke_session_cookie {
            let session_expired = revoke_scope(state, &session, current, Some(&session_scope))?;
            expired.extend(session_expired);
            expired.insert(Some(session_scope));
        }
    } else {
        // Logout always clears ordinary boot-graph and session-scoped lease cookies
        // even after a Host restart or cache eviction.
        expired.insert(None);
        expired.insert(Some(session_scope));
    }
    let mut emitted_names = BTreeSet::new();
    let mut out = Vec::new();
    for id in expired {
        if emitted_names.insert(cookie_name(id.as_deref())) {
            out.push(asset_cookie(state.secure_transport, id.as_deref(), "", 0)?);
        }
    }
    Ok(out)
}

pub(crate) struct AssetAccess(Option<Arc<BTreeMap<String, String>>>);
impl AssetAccess {
    pub(crate) async fn resolve(state: &ApiState, headers: &HeaderMap) -> Result<Self, Response> {
        Self::resolve_for(state, headers, None)
            .await
            .map(|(access, _)| access)
    }

    pub(crate) async fn leased(
        state: &ApiState,
        headers: &HeaderMap,
        lease: &str,
    ) -> Result<(Self, UiLeaseOwner), Response> {
        if headers.contains_key(header::AUTHORIZATION)
            || headers.contains_key("x-api-key")
            || headers.contains_key("x-agistack-ipc-secret")
            || !state.require_auth
        {
            let (access, owner) = Self::resolve_for(state, headers, Some(lease)).await?;
            return Ok((
                access,
                owner.ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?,
            ));
        }
        if let Some(res) = Self::resolve_lease_session_cookie(state, headers).await {
            return res;
        }
        // Rolling-upgrade read fallback for legacy per-lease `agistack_modules_{lease_id}` cookies.
        let (access, owner) = Self::resolve_for(state, headers, Some(lease)).await?;
        Ok((
            access,
            owner.ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?,
        ))
    }

    async fn resolve_lease_session_cookie(
        state: &ApiState,
        headers: &HeaderMap,
    ) -> Option<Result<(Self, UiLeaseOwner), Response>> {
        let current = match now() {
            Ok(ts) => ts,
            Err(code) => return Some(Err(code.into_response())),
        };
        let keys: Vec<&str> = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|h| h.to_str().ok())
            .flat_map(|h| h.split(';'))
            .filter_map(|s| s.trim().split_once('='))
            .filter(|(name, _)| *name == LEASE_SESSION_COOKIE)
            .map(|(_, v)| v)
            .collect();
        if keys.is_empty() {
            return None;
        }
        let mut matched: Option<AuthClaims> = None;
        for key in keys {
            if let Some(backend) = &state.asset_tickets.backend {
                let ticket_hash = agistack_vault_auth::sha256_hex(key.as_bytes());
                let ticket = match backend.lookup(&ticket_hash, current) {
                    Ok(v) => v,
                    Err(_) => return Some(Err(StatusCode::SERVICE_UNAVAILABLE.into_response())),
                };
                if let Some(t) = ticket.filter(|t| {
                    t.valid_until_secs > current
                        && t.lease_id.as_deref()
                            == Some(lease_session_scope(&t.session.session_id).as_str())
                }) {
                    matched = Some(t.session);
                    break;
                }
            } else {
                let tickets = match state.asset_tickets.tickets.lock() {
                    Ok(guard) => guard,
                    Err(_) => return Some(Err(StatusCode::SERVICE_UNAVAILABLE.into_response())),
                };
                if let Some(t) = tickets.iter().rev().find(|t| {
                    t.key == key
                        && t.valid_until > current
                        && t.lease.as_deref()
                            == Some(lease_session_scope(&t.session.session_id).as_str())
                }) {
                    matched = Some(t.session.clone());
                    break;
                }
            }
        }
        let session = matched?;
        if let Err(code) = verify_membership(state, &session) {
            return Some(Err(code.into_response()));
        }
        let mut principal = PrincipalContext {
            tenant_id: session.tenant_id.clone(),
            user_id: session.user_id.clone(),
            email: session.email.clone(),
            role: session.role.as_str().into(),
            permissions: state
                .kernel
                .permissions()
                .effective_permissions_for_role(session.role.as_str()),
            auth_method: "jwt".into(),
        };
        if let Some(resp) = crate::governance::enforce_principal_governance(
            state,
            &mut principal,
            Some(session.session_id.as_str()),
        )
        .await
        {
            return Some(Err(resp));
        }
        let owner = UiLeaseOwner::from_parts(
            &state.project_id,
            &principal.tenant_id,
            &principal.user_id,
            &principal.role,
            "jwt",
            &session.session_id,
        );
        // Live lease ownership and pinned module revisions are enforced
        // authoritatively by `PluginManager::ui_lease_asset` / `ui_lease`.
        Some(Ok((Self(None), owner)))
    }

    async fn resolve_for(
        state: &ApiState,
        headers: &HeaderMap,
        lease: Option<&str>,
    ) -> Result<(Self, Option<UiLeaseOwner>), Response> {
        if headers.contains_key(header::AUTHORIZATION)
            || headers.contains_key("x-api-key")
            || headers.contains_key("x-agistack-ipc-secret")
            || !state.require_auth
        {
            let value = |name: &str| headers.get(name).and_then(|h| h.to_str().ok());
            let mut resolved = state
                .resolve_principal_with_session(
                    value("authorization"),
                    value("x-agistack-ipc-secret"),
                    value("x-api-key"),
                    "/api/v1/plugins/",
                )
                .ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?;
            if resolved.principal.auth_method == "none" {
                return Err(StatusCode::UNAUTHORIZED.into_response());
            }
            if let Some(resp) = crate::governance::enforce_principal_governance(
                state,
                &mut resolved.principal,
                resolved.session_id.as_deref(),
            )
            .await
            {
                return Err(resp);
            }
            let owner = lease
                .map(|_| lease_owner(state, &resolved.principal, headers))
                .transpose()
                .map_err(IntoResponse::into_response)?;
            return Ok((Self(None), owner));
        }
        let current = now().map_err(IntoResponse::into_response)?;
        let expected = cookie_name(lease);
        let key = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|h| h.to_str().ok())
            .flat_map(|h| h.split(';'))
            .filter_map(|s| s.trim().split_once('='))
            .find(|(name, _)| *name == expected)
            .map(|(_, v)| v)
            .ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?;
        let (session, revisions) = if let Some(backend) = &state.asset_tickets.backend {
            let ticket_hash = agistack_vault_auth::sha256_hex(key.as_bytes());
            let ticket = backend
                .lookup(&ticket_hash, current)
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?
                .filter(|t| t.valid_until_secs > current && t.lease_id.as_deref() == lease)
                .ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?;
            (ticket.session, Arc::new(ticket.revisions))
        } else {
            let tickets = state
                .asset_tickets
                .tickets
                .lock()
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?;
            let ticket = tickets
                .iter()
                .rev()
                .find(|t| t.key == key && t.valid_until > current && t.lease.as_deref() == lease)
                .ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?;
            (ticket.session.clone(), Arc::clone(&ticket.revisions))
        };
        verify_membership(state, &session).map_err(IntoResponse::into_response)?;
        let mut principal = PrincipalContext {
            tenant_id: session.tenant_id.clone(),
            user_id: session.user_id.clone(),
            email: session.email.clone(),
            role: session.role.as_str().into(),
            permissions: state
                .kernel
                .permissions()
                .effective_permissions_for_role(session.role.as_str()),
            auth_method: "jwt".into(),
        };
        if let Some(resp) = crate::governance::enforce_principal_governance(
            state,
            &mut principal,
            Some(session.session_id.as_str()),
        )
        .await
        {
            return Err(resp);
        }
        let owner = lease.map(|_| {
            UiLeaseOwner::from_parts(
                &state.project_id,
                &principal.tenant_id,
                &principal.user_id,
                &principal.role,
                "jwt",
                &session.session_id,
            )
        });
        Ok((Self(Some(revisions)), owner))
    }

    pub(crate) fn permits(&self, id: &str, revision: &str) -> bool {
        self.0
            .as_ref()
            .is_none_or(|rows| rows.get(id).is_some_and(|allowed| allowed == revision))
    }
}
