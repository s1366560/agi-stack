//! Unified Axum router integration test suite for `agistack-admin-api`.

#[path = "admin_suite/common.rs"]
mod common;
#[path = "admin_suite/d1_d2_and_resources.rs"]
mod d1_d2_and_resources;
#[path = "admin_suite/i18n_preferences.rs"]
mod i18n_preferences;
#[path = "admin_suite/rbac_and_confirm.rs"]
mod rbac_and_confirm;
#[path = "admin_suite/scope_and_prevalidation.rs"]
mod scope_and_prevalidation;
#[path = "admin_suite/security_hardening.rs"]
mod security_hardening;
