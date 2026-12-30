//! Structured HTTP error surface and `GovernanceError` mapping for `agistack-admin-api`.

use agistack_saas_governance::GovernanceError;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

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
        let message = self.message();
        let retry_after = match self {
            Self::RateLimited { retry_after_secs } => Some(retry_after_secs),
            _ => None,
        };
        let mut resp = (
            status,
            Json(json!({
                "error": {
                    "code": code,
                    "message": message,
                }
            })),
        )
            .into_response();
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if let Some(secs) = retry_after {
            if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
        }
        resp
    }
}

pub type AdminResult<T> = Result<T, AdminError>;
