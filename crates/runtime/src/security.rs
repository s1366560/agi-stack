//! Host-managed security principals, Fail-Closed plugin capability grants,
//! open string RBAC permissions, and security audit trail (`wasm32-clean`).

use crate::registry::Registry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::effect::EffectStack;
use crate::manifest::{DeclaredPermission, PERM_UI_NOTIFY};

pub const HOST_PERM_PLUGINS_MANAGE: &str = "host:plugins:manage";
pub const HOST_PERM_PLUGINS_INSPECT: &str = "host:plugins:inspect";
pub const HOST_PERM_TENANTS_ADMIN: &str = "host:tenants:admin";
pub const HOST_PERM_USERS_MANAGE: &str = "host:users:manage";
pub const HOST_PERM_EVENTS_INSPECT: &str = "host:events:inspect";
pub const HOST_PERM_EVENTS_PUBLISH: &str = "host:events:publish";
pub const HOST_PERM_ROUTES_INSPECT: &str = "host:routes:inspect";
pub const HOST_PERM_PERMISSIONS_MANAGE: &str = "host:permissions:manage";

const MAX_SECURITY_AUDIT_ENTRIES: usize = 512;

/// Authenticated identity resolved by the Host for every HTTP/WS request or event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalContext {
    pub tenant_id: String,
    pub user_id: String,
    pub email: String,
    pub role: String,
    pub permissions: BTreeSet<String>,
    pub auth_method: String,
}

impl PrincipalContext {
    pub fn local_desktop() -> Self {
        let mut permissions = BTreeSet::new();
        permissions.insert("*".to_string());
        Self {
            tenant_id: "default".to_string(),
            user_id: "local-owner".to_string(),
            email: "local@agistack.local".to_string(),
            role: "owner".to_string(),
            permissions,
            auth_method: "local_ipc".to_string(),
        }
    }

    pub fn system() -> Self {
        let mut permissions = BTreeSet::new();
        permissions.insert("*".to_string());
        Self {
            tenant_id: "default".to_string(),
            user_id: "system".to_string(),
            email: "system@agistack.local".to_string(),
            role: "owner".to_string(),
            permissions,
            auth_method: "system".to_string(),
        }
    }

    pub fn anonymous(tenant_id: impl Into<String>) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            user_id: "anonymous".to_string(),
            email: String::new(),
            role: "anonymous".to_string(),
            permissions: BTreeSet::new(),
            auth_method: "none".to_string(),
        }
    }

    /// Returns `true` strictly for host-local IPC/system principals or explicit
    /// Cloud `superadmin` accounts (never for tenant-scoped `owner`/`admin`).
    pub fn is_platform_superadmin(&self) -> bool {
        matches!(self.auth_method.as_str(), "local_ipc" | "system") || self.role == "superadmin"
    }

    pub fn has_permission(&self, required: &str) -> bool {
        if self.is_platform_superadmin() {
            return true;
        }
        self.permissions
            .iter()
            .any(|granted| permission_matches(granted, required))
    }

    /// Reconcile this principal's effective platform-superadmin privilege against
    /// authoritative governance state (`platform_role_bindings` / legacy fallback).
    ///
    /// - Revoked bootstrap superadmins (`role == "superadmin"` with
    ///   `is_platform_superadmin == false`) are downgraded to `"member"` with
    ///   `default_member_permissions` so they cannot bypass `require_perm` checks.
    /// - Bound platform superadmins (`role != "superadmin"` with
    ///   `is_platform_superadmin == true`) are promoted to `"superadmin"` with
    ///   deduplicated `default_superadmin_permissions` merged into `permissions`.
    pub fn apply_effective_platform_superadmin(
        &mut self,
        is_platform_superadmin: bool,
        default_member_permissions: Vec<String>,
        default_superadmin_permissions: Vec<String>,
    ) {
        if self.role == "superadmin" && !is_platform_superadmin {
            self.role = "member".to_string();
            self.permissions = default_member_permissions.into_iter().collect();
        } else if self.role != "superadmin" && is_platform_superadmin {
            self.role = "superadmin".to_string();
            for perm in default_superadmin_permissions {
                self.permissions.insert(perm);
            }
        }
    }
}

/// Deterministic wildcard matcher for capability & RBAC permission strings.
///
/// Examples:
/// - `"*"` matches everything.
/// - `"event:publish:plan.*"` matches `"event:publish:plan.updated"` and `"event:publish:plan.a.b"`.
/// - `"route:register:/sessions/*"` matches `"/sessions/123/plan"`.
/// - `"event:handle:*"` matches any `"event:handle:<topic>"`.
pub fn permission_matches(granted: &str, requested: &str) -> bool {
    if granted == "*" || granted == requested {
        return true;
    }
    if let Some(prefix) = granted.strip_suffix('*') {
        return requested.starts_with(prefix);
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityAuditRecord {
    pub seq: u64,
    pub plugin_id: String,
    pub tenant_id: String,
    pub capability: String,
    pub allowed: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogPermissionEntry {
    pub id: String,
    pub owner: String,
    pub description: String,
    pub default_roles: Vec<String>,
}

/// Host-owned Fail-Closed permission table tracking:
/// 1. Each plugin's granted host capabilities (`plugin_id -> BTreeSet<String>`).
/// 2. Open RBAC permissions declared by the Host and by active plugins.
/// 3. Security audit log of denied/granted sensitive checks.
#[derive(Clone, Default)]
pub struct PermissionGrantTable {
    pub(crate) inner: Arc<Registry<PermissionTableInner>>,
}

#[derive(Default, Clone)]
pub(crate) struct PermissionTableInner {
    next_audit_seq: u64,
    plugin_grants: BTreeMap<String, BTreeSet<String>>,
    declared_permissions: BTreeMap<String, CatalogPermissionEntry>,
    // Identical declarations from multiple active rows of one package live
    // until its last declaring row is torn down.
    declaration_count: BTreeMap<String, usize>,
    audit_log: VecDeque<SecurityAuditRecord>,
}

impl std::fmt::Debug for PermissionGrantTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let grants = self
            .inner
            .read()
            .map(|g| g.plugin_grants.len())
            .unwrap_or(0);
        f.debug_struct("PermissionGrantTable")
            .field("plugins", &grants)
            .finish()
    }
}

/// Registration only, never a wildcard or a parameterized endpoint.
pub fn literal_route_grant(grant: &str) -> bool {
    grant.strip_prefix("route:register:/").is_some_and(|path| {
        path.split('/').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        })
    })
}

mod staged_grants;

impl PermissionGrantTable {
    pub fn new() -> Self {
        let table = Self::default();
        table.seed_host_permissions();
        table
    }

    fn seed_host_permissions(&self) {
        let builtins = [
            (
                HOST_PERM_PLUGINS_MANAGE,
                "Install, enable, disable, configure, and uninstall plugins",
                vec!["superadmin"],
            ),
            (
                HOST_PERM_PLUGINS_INSPECT,
                "Inspect host-global plugins, tasks, market indexes, logs, and diagnostics",
                vec!["superadmin"],
            ),
            (
                HOST_PERM_TENANTS_ADMIN,
                "Create and administer tenants and memberships",
                vec!["superadmin", "owner", "admin"],
            ),
            (
                HOST_PERM_USERS_MANAGE,
                "Create users and assign roles",
                vec!["superadmin", "owner", "admin"],
            ),
            (
                HOST_PERM_EVENTS_INSPECT,
                "Inspect event bus catalog and audit log",
                vec!["superadmin", "owner", "admin"],
            ),
            (
                HOST_PERM_EVENTS_PUBLISH,
                "Publish manual test events onto the host event bus",
                vec!["superadmin"],
            ),
            (
                HOST_PERM_ROUTES_INSPECT,
                "Inspect registered dynamic plugin routes",
                vec!["superadmin", "owner", "admin"],
            ),
            (
                HOST_PERM_PERMISSIONS_MANAGE,
                "Review and update plugin capability grants",
                vec!["superadmin"],
            ),
        ];
        if let Ok(mut guard) = self.inner.write() {
            for (id, desc, roles) in builtins {
                guard.declared_permissions.insert(
                    id.to_string(),
                    CatalogPermissionEntry {
                        id: id.to_string(),
                        owner: "host".to_string(),
                        description: desc.to_string(),
                        default_roles: roles.into_iter().map(str::to_string).collect(),
                    },
                );
            }
        }
    }

    /// Grant a set of capabilities to a plugin. Overwrites any previous grant set for that plugin.
    pub fn set_plugin_grants(
        &self,
        plugin_id: impl Into<String>,
        grants: impl IntoIterator<Item = String>,
    ) {
        let id = plugin_id.into();
        let grants: BTreeSet<_> = grants.into_iter().collect();
        self.inner.edit(|guard| {
            guard.plugin_grants.insert(id.clone(), grants.clone());
        });
    }

    /// Revoke all runtime grants for a plugin (e.g. on uninstall).
    pub fn revoke_plugin_grants(&self, plugin_id: &str) {
        self.inner.edit(|guard| {
            guard.plugin_grants.remove(plugin_id);
        });
    }

    pub fn plugin_grants(&self, plugin_id: &str) -> Vec<String> {
        self.inner
            .read()
            .ok()
            .and_then(|g| g.plugin_grants.get(plugin_id).cloned())
            .map(|s| s.into_iter().collect())
            .unwrap_or_default()
    }

    /// A separately admitted command does not register routes. A verified
    /// replacement may change literal registrations while it retains this
    /// exact generation. Actual route and capability checks stay live.
    pub(crate) fn same_execution_grants(
        &self,
        plugin_id: &str,
        expected: &[String],
        admission: Option<&crate::event_bus::ExecutionIdentity>,
    ) -> bool {
        let Ok(state) = self.inner.read() else {
            return false;
        };
        let Some(grants) = state.plugin_grants.get(plugin_id) else {
            return expected.is_empty();
        };
        let live = grants.iter().filter(|cap| *cap != PERM_UI_NOTIFY);
        let original = expected.iter().filter(|cap| *cap != PERM_UI_NOTIFY);
        if live.clone().eq(original.clone()) {
            return true;
        }
        let executable = |cap: &&String| !literal_route_grant(cap);
        if !live.filter(executable).eq(original.filter(executable)) {
            return false;
        }
        drop(state);
        admission.is_some_and(|owner| owner.retains_grants(plugin_id, expected))
    }

    /// Fail-Closed capability check enforced on every `ScopedHostApi` call.
    pub fn check_plugin_capability(
        &self,
        plugin_id: &str,
        tenant_id: &str,
        capability: &str,
    ) -> Result<(), String> {
        let allowed = self
            .inner
            .read()
            .ok()
            .and_then(|g| {
                g.plugin_grants
                    .get(plugin_id)
                    .map(|set| set.iter().any(|pat| permission_matches(pat, capability)))
            })
            .unwrap_or(false);

        if allowed {
            return Ok(());
        }

        let reason = format!("plugin '{plugin_id}' lacks granted host capability '{capability}'");
        self.record_audit(plugin_id, tenant_id, capability, false, &reason);
        Err(reason)
    }

    /// Register domain-specific RBAC permissions declared by an active plugin.
    /// Automatically removed when the plugin's [`EffectStack`] disposes.
    pub fn register_declared_permissions(
        &self,
        plugin_id: &str,
        declared: &[DeclaredPermission],
        effects: &EffectStack,
    ) {
        if declared.is_empty() {
            return;
        }
        let mut keys = Vec::new();
        if let Ok(mut guard) = self.inner.write() {
            for perm in declared {
                if perm.id.starts_with("host:") {
                    // Plugins can never override or shadow host:* system permissions.
                    continue;
                }
                let entry = CatalogPermissionEntry {
                    id: perm.id.clone(),
                    owner: plugin_id.to_string(),
                    description: perm.description.clone(),
                    default_roles: perm.default_roles.clone(),
                };
                if guard
                    .declared_permissions
                    .get(&perm.id)
                    .is_some_and(|current| current != &entry)
                {
                    continue;
                }
                guard.declared_permissions.insert(perm.id.clone(), entry);
                *guard.declaration_count.entry(perm.id.clone()).or_default() += 1;
                keys.push(perm.id.clone());
            }
        }
        if !keys.is_empty() {
            let inner = Arc::clone(&self.inner);
            let owner = plugin_id.to_string();
            effects.push_registration(move || {
                if let Ok(mut guard) = inner.write() {
                    for key in &keys {
                        if guard
                            .declared_permissions
                            .get(key)
                            .is_some_and(|entry| entry.owner == owner)
                        {
                            if let Some(count) = guard.declaration_count.get_mut(key) {
                                *count -= 1;
                                if *count != 0 {
                                    continue;
                                }
                            }
                            guard.declaration_count.remove(key);
                            guard.declared_permissions.remove(key);
                        }
                    }
                }
            });
        }
    }

    /// Resolve effective RBAC permission set for a user role by merging Host
    /// permissions with all active plugin-declared permissions matching `role`.
    pub fn effective_permissions_for_role(&self, role: &str) -> BTreeSet<String> {
        let mut perms = BTreeSet::new();
        if role == "superadmin" {
            perms.insert("*".to_string());
            return perms;
        }
        if let Ok(guard) = self.inner.read() {
            for entry in guard.declared_permissions.values() {
                if entry.default_roles.iter().any(|r| r == role) {
                    perms.insert(entry.id.clone());
                }
            }
        }
        perms
    }

    /// Compute the deterministic default permission list for `role`.
    pub fn default_permissions_for_role(&self, role: &str) -> Vec<String> {
        self.effective_permissions_for_role(role)
            .into_iter()
            .collect()
    }

    /// Check whether `principal` is allowed `required_permission`, taking both
    /// explicit token scopes and active role-default plugin permissions into account.
    pub fn check_principal_permission(
        &self,
        principal: &PrincipalContext,
        required_permission: &str,
    ) -> Result<(), String> {
        if principal.has_permission(required_permission) {
            return Ok(());
        }
        let role_perms = self.effective_permissions_for_role(&principal.role);
        if role_perms
            .iter()
            .any(|p| permission_matches(p, required_permission))
        {
            return Ok(());
        }
        Err(format!(
            "principal '{}' (role '{}', tenant '{}') lacks permission '{required_permission}'",
            principal.user_id, principal.role, principal.tenant_id
        ))
    }

    pub fn catalog(&self) -> Vec<CatalogPermissionEntry> {
        self.inner
            .read()
            .map(|g| g.declared_permissions.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn audit_log(&self, limit: usize) -> Vec<SecurityAuditRecord> {
        self.inner
            .read()
            .map(|g| {
                let len = g.audit_log.len();
                let skip = len.saturating_sub(limit);
                g.audit_log.iter().skip(skip).cloned().collect()
            })
            .unwrap_or_default()
    }

    pub fn record_audit(
        &self,
        plugin_id: &str,
        tenant_id: &str,
        capability: &str,
        allowed: bool,
        reason: &str,
    ) {
        self.inner.edit(|guard| {
            guard.next_audit_seq = guard.next_audit_seq.saturating_add(1);
            let seq = guard.next_audit_seq;
            guard.audit_log.push_back(SecurityAuditRecord {
                seq,
                plugin_id: plugin_id.to_string(),
                tenant_id: tenant_id.to_string(),
                capability: capability.to_string(),
                allowed,
                reason: reason.to_string(),
            });
            while guard.audit_log.len() > MAX_SECURITY_AUDIT_ENTRIES {
                guard.audit_log.pop_front();
            }
        });
    }
}

#[cfg(test)]
mod tests;
