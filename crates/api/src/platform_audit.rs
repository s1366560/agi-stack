//! Decoupled Host platform audit port, recursive secret redaction, and ergonomic
//! Axum handler helpers for recording durable Host security/governance/plugin write events.

use agistack_runtime::PrincipalContext;
use async_trait::async_trait;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::Json;
use serde_json::Value;
use uuid::Uuid;

use crate::state::ApiState;

const REDACTED: &str = "[REDACTED]";
const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passphrase",
    "secret",
    "token",
    "api_key",
    "apikey",
    "authorization",
    "cookie",
    "jwt",
    "plaintext",
    "credential",
    "bearer",
    "kubeconfig",
    "private_key",
    "vault_master_key",
    "access_key",
];

/// Request-scoped trace identifier inserted by `trace_layer` for durable audit correlation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestTraceId(pub String);

/// Read vs write classification matching `platform_audit_events.access_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostAuditAccessKind {
    Read,
    Write,
}

/// Outcome classification matching `platform_audit_events.outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostAuditOutcome {
    Allowed,
    Denied,
    Failed,
}

/// Structured durable platform audit record emitted by Host HTTP write routes.
#[derive(Debug, Clone)]
pub struct HostPlatformAuditEvent {
    pub trace_id: String,
    pub actor_user_id: String,
    pub actor_role: String,
    pub actor_tenant_id: String,
    pub target_tenant_id: Option<String>,
    pub action: String,
    pub resource_type: String,
    pub resource_id: String,
    pub access_kind: HostAuditAccessKind,
    pub outcome: HostAuditOutcome,
    pub reason: Option<String>,
    pub summary: Value,
}

/// Pluggable durable platform audit sink wired by `apps/host` in Cloud PostgreSQL mode
/// (`PgPlatformAuditStore`) and by unit tests in `crates/api`.
#[async_trait]
pub trait HostPlatformAuditSink: Send + Sync {
    async fn record(&self, event: HostPlatformAuditEvent) -> Result<(), String>;
}

/// Recursively scrub sensitive keys from any JSON audit summary payload before persistence.
pub fn redact_host_audit_json(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let normalized = k.to_ascii_lowercase().replace('-', "_");
                if SENSITIVE_KEYS
                    .iter()
                    .any(|needle| normalized.contains(needle))
                {
                    out.insert(k.clone(), Value::String(REDACTED.to_string()));
                } else {
                    out.insert(k.clone(), redact_host_audit_json(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_host_audit_json).collect()),
        other => other.clone(),
    }
}

/// Strip userinfo (`user:pass@`), query strings, and fragments from a URL before audit logging.
pub(crate) fn sanitize_audit_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let Some(scheme_end) = without_query.find("://") else {
        return without_query.chars().take(160).collect();
    };
    let scheme = &without_query[..scheme_end + 3];
    let rest = &without_query[scheme_end + 3..];
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    format!("{scheme}{host_port}{path}")
        .chars()
        .take(200)
        .collect()
}

pub(crate) fn resolve_trace_id(trace_id: Option<&str>) -> String {
    match trace_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => id.to_string(),
        None => format!("tr_{}", Uuid::new_v4().simple()),
    }
}

pub(crate) fn outcome_and_reason_for_error(
    status: StatusCode,
    body: &Value,
) -> (HostAuditOutcome, Option<String>) {
    let outcome = if matches!(
        status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) {
        HostAuditOutcome::Denied
    } else {
        HostAuditOutcome::Failed
    };
    let raw = body
        .get("detail")
        .or_else(|| body.get("message"))
        .or_else(|| body.get("error"))
        .and_then(Value::as_str)
        .map(|s| s.chars().take(240).collect::<String>());
    (outcome, raw)
}

/// Persist a Host platform audit event if a durable sink is attached on `ApiState`,
/// strictly redacting `summary` and logging a structured warning on transient write failure.
pub(crate) async fn record_host_audit(state: &ApiState, mut event: HostPlatformAuditEvent) {
    let Some(ref sink) = state.platform_audit else {
        return;
    };
    if event.trace_id.trim().is_empty() {
        event.trace_id = format!("tr_{}", Uuid::new_v4().simple());
    }
    event.summary = redact_host_audit_json(&event.summary);
    let action = event.action.clone();
    let resource_type = event.resource_type.clone();
    if let Err(err) = sink.record(event).await {
        tracing::warn!(
            action = %action,
            resource_type = %resource_type,
            error = %err,
            "failed to persist host platform audit event"
        );
    }
}

/// Axum extractor bundling authenticated [`PrincipalContext`] with the optional [`RequestTraceId`].
#[derive(Clone, Debug)]
pub(crate) struct AuditedPrincipal {
    pub principal: PrincipalContext,
    pub trace_id: Option<String>,
}

impl<S> FromRequestParts<S> for AuditedPrincipal
where
    S: Send + Sync,
{
    type Rejection = (StatusCode, Json<Value>);

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let Some(principal) = parts.extensions.get::<PrincipalContext>().cloned() else {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "missing authenticated principal" })),
            ));
        };
        let trace_id = parts
            .extensions
            .get::<RequestTraceId>()
            .map(|t| t.0.clone());
        Ok(Self {
            principal,
            trace_id,
        })
    }
}

/// Compact descriptor passed to [`AuditedPrincipal`] helpers for Host write auditing.
pub(crate) struct AuditWriteSpec<'a> {
    pub target_tenant_id: Option<&'a str>,
    pub action: &'a str,
    pub resource_type: &'a str,
    pub resource_id: &'a str,
    pub summary: Value,
}

impl AuditedPrincipal {
    pub(crate) async fn record_write(
        &self,
        state: &ApiState,
        spec: AuditWriteSpec<'_>,
        outcome: HostAuditOutcome,
        reason: Option<String>,
    ) {
        record_host_audit(
            state,
            HostPlatformAuditEvent {
                trace_id: resolve_trace_id(self.trace_id.as_deref()),
                actor_user_id: self.principal.user_id.clone(),
                actor_role: self.principal.role.clone(),
                actor_tenant_id: self.principal.tenant_id.clone(),
                target_tenant_id: spec
                    .target_tenant_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                action: spec.action.to_string(),
                resource_type: spec.resource_type.to_string(),
                resource_id: spec.resource_id.to_string(),
                access_kind: HostAuditAccessKind::Write,
                outcome,
                reason,
                summary: spec.summary,
            },
        )
        .await;
    }

    pub(crate) async fn audit_write<T>(
        &self,
        state: &ApiState,
        spec: AuditWriteSpec<'_>,
        result: Result<T, (StatusCode, Json<Value>)>,
    ) -> Result<T, (StatusCode, Json<Value>)> {
        match &result {
            Ok(_) => {
                self.record_write(state, spec, HostAuditOutcome::Allowed, None)
                    .await;
            }
            Err((status, body)) => {
                let (outcome, reason) = outcome_and_reason_for_error(*status, &body.0);
                self.record_write(state, spec, outcome, reason).await;
            }
        }
        result
    }

    pub(crate) async fn audit_plugin<T>(
        &self,
        state: &ApiState,
        action: &str,
        resource_id: &str,
        summary: Value,
        result: Result<T, (StatusCode, Json<Value>)>,
    ) -> Result<T, (StatusCode, Json<Value>)> {
        self.audit_write(
            state,
            AuditWriteSpec {
                target_tenant_id: None,
                action,
                resource_type: "plugin",
                resource_id,
                summary,
            },
            result,
        )
        .await
    }
}

/// Compact context for unauthenticated/pre-session `POST /auth/login` audit emission.
pub(crate) struct LoginAuditContext<'a> {
    pub trace_id: &'a str,
    pub email_norm: &'a str,
    pub client_ip: &'a str,
    pub target_tenant_id: Option<&'a str>,
}

/// Authenticated actor identity resolved during `POST /auth/login`.
pub(crate) struct LoginAuditActor<'a> {
    pub user_id: &'a str,
    pub role: &'a str,
    pub tenant_id: &'a str,
    pub resource_id: &'a str,
}

pub(crate) async fn record_login_audit(
    state: &ApiState,
    ctx: &LoginAuditContext<'_>,
    actor: Option<LoginAuditActor<'_>>,
    outcome: HostAuditOutcome,
    reason: Option<String>,
) {
    let (actor_user_id, actor_role, actor_tenant_id, resource_id) = match actor {
        Some(a) => (
            a.user_id.to_string(),
            a.role.to_string(),
            a.tenant_id.to_string(),
            a.resource_id.to_string(),
        ),
        None => (
            "anonymous".to_string(),
            "anonymous".to_string(),
            ctx.target_tenant_id.unwrap_or("unknown").to_string(),
            if ctx.email_norm.is_empty() {
                "anonymous".to_string()
            } else {
                ctx.email_norm.to_string()
            },
        ),
    };
    record_host_audit(
        state,
        HostPlatformAuditEvent {
            trace_id: ctx.trace_id.to_string(),
            actor_user_id,
            actor_role,
            actor_tenant_id,
            target_tenant_id: ctx
                .target_tenant_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            action: "auth.login".to_string(),
            resource_type: "auth_session".to_string(),
            resource_id,
            access_kind: HostAuditAccessKind::Write,
            outcome,
            reason,
            summary: serde_json::json!({
                "email": ctx.email_norm,
                "client_ip": ctx.client_ip,
            }),
        },
    )
    .await;
}

#[cfg(test)]
#[path = "platform_audit_tests.rs"]
mod tests;
