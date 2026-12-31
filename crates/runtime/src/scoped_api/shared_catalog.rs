//! Host-owned shared catalog KV (`storage:shared_catalog:self`) and runtime
//! capability constants for Task 3.3 (`wasm_abi:shared_catalog:v1`,
//! `wasm_abi:policy_retention:v1`).
use serde_json::Value;

use crate::context::{RuntimeError, RuntimeResult};
use crate::manifest::{SHARED_CATALOG_CAPABILITY, SHARED_CATALOG_TENANT};
use crate::scoped_api::ScopedHostApi;
use crate::security::PrincipalContext;

pub const CAP_WASM_ABI_SHARED_CATALOG_V1: &str = "wasm_abi:shared_catalog:v1";
pub const CAP_WASM_ABI_POLICY_RETENTION_V1: &str = "wasm_abi:policy_retention:v1";

impl ScopedHostApi {
    fn check_shared_catalog_reader(&self, principal: &PrincipalContext) -> RuntimeResult<()> {
        if principal.tenant_id.trim().is_empty()
            || principal.tenant_id == "*"
            || principal.user_id.trim().is_empty()
            || matches!(principal.auth_method.as_str(), "none" | "anonymous")
        {
            return Err(RuntimeError::PermissionDenied {
                plugin: self.plugin_id.clone(),
                capability: SHARED_CATALOG_CAPABILITY.into(),
                reason: "shared catalog requires an authenticated caller".into(),
            });
        }
        self.require_capability(&principal.tenant_id, SHARED_CATALOG_CAPABILITY)
    }

    fn check_shared_catalog_writer(&self, principal: &PrincipalContext) -> RuntimeResult<()> {
        self.check_shared_catalog_reader(principal)?;
        if !principal.is_platform_superadmin() {
            return Err(RuntimeError::PermissionDenied {
                plugin: self.plugin_id.clone(),
                capability: SHARED_CATALOG_CAPABILITY.into(),
                reason: "shared catalog writes require platform superadmin".into(),
            });
        }
        self.current_writer()
    }

    pub async fn shared_catalog_get(
        &self,
        principal: &PrincipalContext,
        key: &str,
    ) -> RuntimeResult<Option<Value>> {
        self.check_shared_catalog_reader(principal)?;
        self.kernel
            .storage_port()?
            .get_value(SHARED_CATALOG_TENANT, &self.resource_id, key)
            .await
    }

    pub async fn shared_catalog_list(
        &self,
        principal: &PrincipalContext,
        prefix: &str,
    ) -> RuntimeResult<Vec<String>> {
        self.check_shared_catalog_reader(principal)?;
        self.kernel
            .storage_port()?
            .list_keys(SHARED_CATALOG_TENANT, &self.resource_id, prefix)
            .await
    }

    pub async fn shared_catalog_create_if_absent(
        &self,
        principal: &PrincipalContext,
        key: &str,
        value: Value,
    ) -> RuntimeResult<bool> {
        self.check_shared_catalog_writer(principal)?;
        self.kernel
            .storage_port()?
            .create_if_absent(SHARED_CATALOG_TENANT, &self.resource_id, key, value)
            .await
    }

    pub async fn shared_catalog_put(
        &self,
        principal: &PrincipalContext,
        key: &str,
        value: Value,
    ) -> RuntimeResult<()> {
        self.check_shared_catalog_writer(principal)?;
        self.kernel
            .storage_port()?
            .set_value(SHARED_CATALOG_TENANT, &self.resource_id, key, value)
            .await
    }

    pub async fn shared_catalog_delete(
        &self,
        principal: &PrincipalContext,
        key: &str,
    ) -> RuntimeResult<bool> {
        self.check_shared_catalog_writer(principal)?;
        self.kernel
            .storage_port()?
            .delete_value(SHARED_CATALOG_TENANT, &self.resource_id, key)
            .await
    }

    pub fn journal_shared_scheduling(&self) -> bool {
        self.kernel.journal_shared_scheduling()
    }

    pub fn journal_project_id(&self) -> Option<String> {
        self.kernel.journal_project_id()
    }
}
