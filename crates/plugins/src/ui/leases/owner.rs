//! Owner identity, snapshot DTOs, and error types for UI panel/session leases.

use std::collections::BTreeMap;

use agistack_runtime::{PrincipalContext, SessionInvocation};
use serde::{Deserialize, Serialize};

use super::super::{ClientModules, UiAssemblySnapshot};
use crate::market_download::sha256_hex;

/// Normalize a principal tenant ID for durable plaintext attribution in `client_ui_leases.tenant_id`.
pub(super) fn normalize_lease_tenant_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiLeaseOwner {
    pub(super) account: String,
    pub(super) session: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) tenant_hash: String,
}

impl PartialEq for UiLeaseOwner {
    fn eq(&self, other: &Self) -> bool {
        self.account == other.account
            && self.session == other.session
            && (self.tenant_hash.is_empty()
                || other.tenant_hash.is_empty()
                || self.tenant_hash == other.tenant_hash)
    }
}

impl Eq for UiLeaseOwner {}

impl UiLeaseOwner {
    pub fn new(project: &str, principal: &PrincipalContext, session: &str) -> Self {
        Self::from_parts(
            project,
            &principal.tenant_id,
            &principal.user_id,
            &principal.role,
            &principal.auth_method,
            session,
        )
    }

    pub fn from_parts(
        project: &str,
        tenant: &str,
        user: &str,
        role: &str,
        auth: &str,
        session: &str,
    ) -> Self {
        let bytes = serde_json::to_vec(&(project, tenant, user, role, auth))
            .expect("string tuple is serializable");
        let tenant_bytes =
            serde_json::to_vec(&(project, tenant)).expect("string tuple is serializable");
        Self {
            account: sha256_hex(&bytes),
            session: sha256_hex(session.as_bytes()),
            tenant_hash: sha256_hex(&tenant_bytes),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedUiLeaseTarget {
    pub lease_id: String,
    pub plugin_id: String,
    pub generation: String,
    pub session_invocation: Option<SessionInvocation>,
}

pub struct UiLeaseSnapshot {
    pub lease_id: String,
    pub plugin_id: String,
    pub scope: String,
    pub entry: String,
    pub expires_at_ms: u64,
    pub generation: String,
    pub modules: Vec<(String, ClientModules)>,
    pub configs: BTreeMap<String, serde_json::Value>,
    pub assembly: UiAssemblySnapshot,
}

#[derive(Debug)]
pub enum UiLeaseError {
    Missing,
    Invalid,
    Conflict,
    Capacity,
    Unavailable,
}

impl From<String> for UiLeaseError {
    fn from(_: String) -> Self {
        Self::Unavailable
    }
}
