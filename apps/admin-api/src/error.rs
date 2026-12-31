//! Structured HTTP error surface and `GovernanceError` mapping for `agistack-admin-api`.

use agistack_i18n::{render_message, ServerMessageKey, SupportedLocale};
use agistack_saas_governance::GovernanceError;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

/// Response extension attached by [`AdminError::into_response`] so the outer API middleware
/// can localize `error.message` for non-English locales while keeping canonical English logs
/// and preserving `error.code` + `error.params` across every route.
#[derive(Debug, Clone)]
pub struct AdminErrorLocalization {
    pub code: &'static str,
    pub key: ServerMessageKey,
    pub params: Vec<(&'static str, String)>,
    pub params_json: Option<Value>,
}

/// Canonical HTTP error returned by Admin API handlers.
#[derive(Debug)]
pub enum AdminError {
    Unauthorized(String),
    Forbidden(String),
    BadRequest(String),
    NotFound(String),
    Conflict { code: &'static str, message: String },
    QuotaExceeded(String),
    RateLimited { retry_after_secs: u64 },
    ServiceUnavailable(String),
    BadGateway(String),
    Internal(String),
}

impl AdminError {
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict {
            code: "conflict",
            message: message.into(),
        }
    }

    pub fn confirm_replay(message: impl Into<String>) -> Self {
        Self::Conflict {
            code: "confirm_replay",
            message: message.into(),
        }
    }

    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict { .. } => StatusCode::CONFLICT,
            Self::QuotaExceeded(_) | Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::BadGateway(_) => StatusCode::BAD_GATEWAY,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Unauthorized(_) => "unauthorized",
            Self::Forbidden(_) => "forbidden",
            Self::BadRequest(m) if m.starts_with("invalid_locale:") => "invalid_locale",
            Self::BadRequest(m) if m.starts_with("invalid_timezone:") => "invalid_timezone",
            Self::BadRequest(_) => "bad_request",
            Self::NotFound(_) => "not_found",
            Self::Conflict { code, .. } => code,
            Self::QuotaExceeded(_) => "quota_exceeded",
            Self::RateLimited { .. } => "rate_limited",
            Self::ServiceUnavailable(_) => "service_unavailable",
            Self::BadGateway(_) => "bad_gateway",
            Self::Internal(_) => "internal_error",
        }
    }

    pub fn message_key(&self) -> ServerMessageKey {
        match self {
            Self::Unauthorized(m)
                if m.to_ascii_lowercase().contains("invalid email or password") =>
            {
                ServerMessageKey::AuthInvalidCredentials
            }
            Self::Unauthorized(m) if m.to_ascii_lowercase().contains("revoked") => {
                ServerMessageKey::AuthSessionRevoked
            }
            Self::Unauthorized(_) => ServerMessageKey::AuthUnauthorized,
            Self::Forbidden(_) => ServerMessageKey::AuthForbidden,
            Self::BadRequest(m) if m.starts_with("invalid_locale:") => {
                ServerMessageKey::PreferenceInvalidLocale
            }
            Self::BadRequest(m) if m.starts_with("invalid_timezone:") => {
                ServerMessageKey::PreferenceInvalidTimezone
            }
            Self::BadRequest(_) => ServerMessageKey::GovernanceValidationFailed,
            Self::NotFound(_) => ServerMessageKey::GovernanceNotFound,
            Self::Conflict { code, .. } if *code == "confirm_replay" => {
                ServerMessageKey::GovernanceConfirmReplay
            }
            Self::Conflict { .. } => ServerMessageKey::GovernanceConflict,
            Self::QuotaExceeded(_) => ServerMessageKey::GovernanceQuotaExceeded,
            Self::RateLimited { .. } => ServerMessageKey::AuthRateLimited,
            Self::ServiceUnavailable(_) => ServerMessageKey::GovernanceServiceUnavailable,
            Self::BadGateway(_) => ServerMessageKey::GovernanceBadGateway,
            Self::Internal(_) => ServerMessageKey::GovernanceInternalError,
        }
    }

    pub fn params(&self) -> Option<Value> {
        match self {
            Self::RateLimited { retry_after_secs } => {
                Some(json!({ "retry_after_secs": retry_after_secs }))
            }
            _ => None,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Unauthorized(m)
            | Self::Forbidden(m)
            | Self::BadRequest(m)
            | Self::NotFound(m)
            | Self::Conflict { message: m, .. }
            | Self::QuotaExceeded(m)
            | Self::ServiceUnavailable(m)
            | Self::BadGateway(m)
            | Self::Internal(m) => m.clone(),
            Self::RateLimited { retry_after_secs } => {
                format!("too many attempts; retry after {retry_after_secs}s")
            }
        }
    }
}

impl std::fmt::Display for AdminError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl From<GovernanceError> for AdminError {
    fn from(err: GovernanceError) -> Self {
        match err {
            GovernanceError::Validation(m) => Self::BadRequest(m),
            GovernanceError::NotFound(m) => Self::NotFound(m),
            GovernanceError::Conflict(m) => Self::conflict(m),
            GovernanceError::Forbidden(m) => Self::Forbidden(m),
            GovernanceError::QuotaExceeded { .. } => Self::QuotaExceeded(err.to_string()),
            GovernanceError::ConfirmationInvalid(m) => {
                if m.to_ascii_lowercase().contains("already been redeemed") {
                    Self::confirm_replay(m)
                } else {
                    Self::BadRequest(m)
                }
            }
            GovernanceError::Storage(m) => {
                tracing::error!(error = %m, "governance storage failure");
                Self::Internal("internal governance storage error".into())
            }
        }
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let code = self.code();
        let key = self.message_key();
        let message = self.message();
        let params_json = self.params();
        let (retry_after, template_params) = match self {
            Self::RateLimited { retry_after_secs } => (
                Some(retry_after_secs),
                vec![("retry_after_secs", retry_after_secs.to_string())],
            ),
            _ => (None, Vec::new()),
        };
        let mut error_obj = serde_json::Map::new();
        error_obj.insert("code".into(), Value::String(code.into()));
        error_obj.insert("message".into(), Value::String(message));
        if let Some(ref p) = params_json {
            error_obj.insert("params".into(), p.clone());
        }
        let mut resp = (status, Json(json!({ "error": Value::Object(error_obj) }))).into_response();
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if let Some(secs) = retry_after {
            if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
        }
        resp.extensions_mut().insert(AdminErrorLocalization {
            code,
            key,
            params: template_params,
            params_json,
        });
        resp
    }
}

/// If `resp` originated from [`AdminError`] and `locale` is non-English, rewrite its JSON
/// `error.message` using `agistack-i18n` while preserving status, headers, `code`, and `params`.
pub fn localize_error_response(mut resp: Response, locale: SupportedLocale) -> Response {
    if locale == SupportedLocale::En {
        return resp;
    }
    let Some(meta) = resp.extensions_mut().remove::<AdminErrorLocalization>() else {
        return resp;
    };
    let status = resp.status();
    let old_headers = resp.headers().clone();
    let param_refs: Vec<(&str, &str)> = meta.params.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let localized = render_message(locale, meta.key, &param_refs);
    let mut error_obj = serde_json::Map::new();
    error_obj.insert("code".into(), Value::String(meta.code.into()));
    error_obj.insert("message".into(), Value::String(localized));
    if let Some(p) = meta.params_json {
        error_obj.insert("params".into(), p);
    }
    let mut next_resp =
        (status, Json(json!({ "error": Value::Object(error_obj) }))).into_response();
    for (name, val) in old_headers.iter() {
        if name != header::CONTENT_LENGTH && name != header::CONTENT_TYPE {
            next_resp.headers_mut().append(name.clone(), val.clone());
        }
    }
    next_resp
}

pub type AdminResult<T> = Result<T, AdminError>;
