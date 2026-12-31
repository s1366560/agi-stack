//! One authority boundary for direct CUA requests and every nested JS call.
use crate::{
    dsh_engine::CuaEffects, is_forbidden_app_target, method_is_mutating, valid_application_id,
    CuaAccess, CuaAccessOutcome, CuaAppDescriptor, CuaConsentChoice, CuaProvider, DshCuaEngine,
    DshCuaError, DshCuaRequest,
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};

impl DshCuaRequest {
    pub(crate) fn access(&self) -> CuaAccess {
        if self.method == "getApp" {
            if self.params["access"] == "control" {
                CuaAccess::Control
            } else {
                CuaAccess::View
            }
        } else if method_is_mutating(&self.method) {
            CuaAccess::Control
        } else {
            CuaAccess::View
        }
    }

    pub(crate) fn may_launch(&self) -> bool {
        self.method == "getApp" && self.params["launchIfNeeded"] == true
    }
}

fn store_error(error: String) -> DshCuaError {
    if error == "CUA_PERMISSION_CONFLICT" {
        DshCuaError::new(
            "CUA_PERMISSION_CONFLICT",
            "Permissions changed. Review the current access.",
        )
    } else {
        DshCuaError::new("PERMISSION_STORE_ERROR", error)
    }
}

fn unavailable() -> DshCuaError {
    DshCuaError::new(
        "APP_NOT_AVAILABLE",
        "No unique matching local application. Refresh the application list.",
    )
    .rejected()
}

fn candidate(
    rows: &Value,
    id: &str,
    launch: bool,
    signed: bool,
) -> Result<CuaAppDescriptor, DshCuaError> {
    let mut matches = rows
        .as_array()
        .ok_or_else(unavailable)?
        .iter()
        .filter(|r| r["id"] == id);
    let row = matches.next().ok_or_else(unavailable)?;
    let name = row["displayName"]
        .as_str()
        .or_else(|| row["name"].as_str())
        .filter(|s| !s.is_empty() && s.len() <= 256 && !s.contains(char::is_control))
        .unwrap_or(id);
    if matches.next().is_some()
        || row["bundleId"].as_str().is_some_and(|s| s != id)
        || !valid_application_id(id)
        || is_forbidden_app_target(id)
        || is_forbidden_app_target(name)
        || (!launch && row["isRunning"] == false)
    {
        return Err(unavailable());
    }
    let mut attributes = BTreeMap::new();
    if signed || launch {
        // Old helpers sometimes used a process ID for identity. Only accept
        // the code digest from a helper that advertises this capability.
        let identity = row["identity"]
            .as_str()
            .filter(|s| crate::permission_store::valid_signature(s))
            .ok_or_else(unavailable)?;
        if !launch && row["isRunning"] != true {
            return Err(unavailable());
        }
        attributes.insert("cua.identity".into(), vec![identity.to_owned()]);
        if launch {
            attributes.insert("cua.launch".into(), vec![identity.to_owned()]);
        }
    }
    Ok(CuaAppDescriptor {
        id: id.into(),
        app_name: name.into(),
        executable_path: None,
        icon_target: Some(id.into()),
        attributes,
    })
}

impl DshCuaEngine {
    /// Older helpers can use their original ID-based decisions. They may
    /// never replace an existing signature-bound grant with an ID-only one.
    pub fn requires_verified_app(&self, id: &str) -> bool {
        self.permissions.saved_identity(id).is_some()
            || self
                .registry
                .capabilities()
                .is_some_and(|caps| caps.launch_if_needed || caps.renderer_accessibility)
    }

    fn check_saved_signature(&self, app: &CuaAppDescriptor) -> Result<(), DshCuaError> {
        if let Some(saved) = self.permissions.saved_identity(&app.id) {
            if app.attributes.get("cua.identity").and_then(|v| v.first()) != Some(&saved) {
                return Err(unavailable());
            }
        }
        Ok(())
    }

    /// Forward control only to a helper advertising that it can enable a missing
    /// renderer tree. A simple selection remains compatible with older helpers.
    pub(crate) fn native_selection(
        &self,
        req: &DshCuaRequest,
        launch: Option<&CuaAppDescriptor>,
        renderer: bool,
    ) -> DshCuaRequest {
        if let Some(app) = launch {
            return DshCuaRequest {
                method: "getOrLaunchApp".into(),
                params: json!({"selector":app.id, "access":"control","launchIfNeeded":true,
                    "identity":app.attributes["cua.launch"][0]}),
            };
        }
        let id = req.params["selector"].as_str().unwrap_or_default().trim();
        let mut params = json!({"selector":id});
        if renderer {
            params["access"] = json!("control");
            if let Some(identity) = self.permissions.saved_identity(id) {
                params["identity"] = json!(identity);
            }
        }
        DshCuaRequest {
            method: "getApp".into(),
            params,
        }
    }

    pub async fn save_app_decision(
        &self,
        session: &str,
        app: &CuaAppDescriptor,
        choice: CuaConsentChoice,
        expected: Option<&str>,
    ) -> Result<(), DshCuaError> {
        if !valid_application_id(&app.id)
            || is_forbidden_app_target(&app.id)
            || is_forbidden_app_target(&app.app_name)
        {
            return Err(unavailable());
        }
        if matches!(
            choice,
            CuaConsentChoice::AlwaysView | CuaConsentChoice::AlwaysAllow
        ) {
            let restrict = choice == CuaConsentChoice::AlwaysView
                && self.permissions.check_access_for(
                    session,
                    &app.id,
                    &BTreeMap::new(),
                    CuaAccess::View,
                ) == CuaAccessOutcome::Allowed;
            if app.attributes.contains_key("cua.identity") || !restrict {
                self.check_saved_signature(app)?;
                if self.requires_verified_app(&app.id)
                    && !app.attributes.get("cua.identity").is_some_and(|ids| {
                        ids.len() == 1 && crate::permission_store::valid_signature(&ids[0])
                    })
                {
                    return Err(unavailable());
                }
            }
        }
        let changed_identity = app.attributes.get("cua.identity").is_some_and(|current| {
            current.first() != self.permissions.saved_identity(&app.id).as_ref()
        });
        let keys = self
            .permissions
            .record_if_current(session, app, choice, expected)
            .map_err(store_error)?;
        if changed_identity
            || matches!(
                choice,
                CuaConsentChoice::AlwaysView | CuaConsentChoice::AlwaysDeny
            )
        {
            self.retire_apps(keys).await?;
        }
        Ok(())
    }

    pub async fn revoke_app_decision(
        &self,
        id: &str,
        expected: Option<&str>,
    ) -> Result<(), DshCuaError> {
        self.remove_app_decision(id, false, expected)
            .await
            .map(|_| ())
    }

    pub async fn remove_app_decision(
        &self,
        id: &str,
        refusal: bool,
        expected: Option<&str>,
    ) -> Result<bool, DshCuaError> {
        let (removed, keys) = self
            .permissions
            .remove_if_current(id, refusal, expected)
            .map_err(store_error)?;
        if !refusal {
            self.retire_apps(keys).await?;
        }
        Ok(removed)
    }

    async fn retire_apps(&self, keys: Vec<String>) -> Result<(), DshCuaError> {
        let mut failure = None;
        for id in keys {
            if let Err(error) = self.retire_app(&id).await {
                failure = Some(error);
            }
        }
        if failure.is_some() {
            return Err(DshCuaError::new("CUA_INPUT_CLEANUP_UNCONFIRMED",
                "Permission saved. Verify held input and reset the desktop session before continuing."));
        }
        Ok(())
    }

    /// Fetch a fresh descriptor for a local review. No token acquisition, launch or foregrounding.
    pub async fn recheck_consent_app(
        &self,
        session: &str,
        target: &Value,
    ) -> Result<CuaAppDescriptor, DshCuaError> {
        let id = target["consent_app"]
            .as_str()
            .filter(|s| valid_application_id(s) && !is_forbidden_app_target(s))
            .ok_or_else(unavailable)?;
        if target["launch_if_needed"] == true {
            if target["access"] != "control" {
                return Err(unavailable());
            }
            let _lease = self.registry.operations.read().await;
            let ticket = self.device.native_ticket().ok_or_else(unavailable)?;
            let _permit = self
                .device
                .admit_native(&ticket, false)
                .ok_or_else(unavailable)?;
            let (_, provider) = self.require_provider()?;
            let app = self.launch_candidate(session, &provider, id).await?;
            if target["identity"] != app.attributes["cua.launch"][0] {
                return Err(unavailable());
            }
            return Ok(app);
        }
        if self.registry.capabilities().is_none() {
            let _lease = self.registry.operations.read().await;
            self.ensure_helper_ready()?;
            let (_, provider) = self.require_provider()?;
            if let Some(caps) = provider.initial_capabilities().await? {
                self.registry.update_capabilities(
                    &provider,
                    Some(crate::capabilities::Capabilities::from_response(&caps)?),
                    None,
                );
            }
        }
        let rows = self
            .execute(
                session,
                &DshCuaRequest {
                    method: "listApps".into(),
                    params: json!({}),
                },
            )
            .await?;
        let app = candidate(&rows, id, false, self.requires_verified_app(id))?;
        self.check_saved_signature(&app)?;
        if let Some(bound) = target.get("identity") {
            if app
                .attributes
                .get("cua.identity")
                .and_then(|v| v.first())
                .is_none_or(|s| bound != s.as_str())
            {
                return Err(unavailable());
            }
        }
        Ok(app)
    }

    pub(crate) async fn launch_candidate(
        &self,
        session: &str,
        provider: &Arc<dyn CuaProvider>,
        id: &str,
    ) -> Result<CuaAppDescriptor, DshCuaError> {
        self.ensure_helper_ready()?;
        if self.permissions.check_access(session, id, &BTreeMap::new()) == CuaAccessOutcome::Denied
        {
            return Err(DshCuaError::new(
                "APP_ACCESS_DENIED",
                "Access to this application was denied.",
            )
            .rejected());
        }
        if self.registry.capabilities().is_none() {
            if let Some(caps) = provider.initial_capabilities().await? {
                self.registry.update_capabilities(
                    provider,
                    Some(crate::capabilities::Capabilities::from_response(&caps)?),
                    None,
                );
            }
        }
        if !self
            .registry
            .capabilities()
            .is_some_and(|c| c.launch_if_needed)
        {
            return Err(DshCuaError::new(
                "UNSUPPORTED_OPERATION",
                "Open this application manually, then select it again.",
            )
            .rejected());
        }
        let rows = provider
            .dispatch(
                session,
                &DshCuaRequest {
                    method: "findApps".into(),
                    params: json!({"query":id,"installed":true}),
                },
            )
            .await?;
        let app = candidate(&rows, id, true, true)?;
        self.check_saved_signature(&app)?;
        Ok(app)
    }

    pub(crate) fn enforce_consent(
        &self,
        session: &str,
        req: &DshCuaRequest,
        effects: &CuaEffects,
        id: &str,
        name: &str,
        launch: Option<&CuaAppDescriptor>,
    ) -> Result<(), DshCuaError> {
        let access = req.access();
        let revision = self.permissions.revision();
        let empty = BTreeMap::new();
        let attributes = launch.map_or(&empty, |a| &a.attributes);
        match self
            .permissions
            .check_access_for(session, id, attributes, access)
        {
            CuaAccessOutcome::Allowed => Ok(()),
            CuaAccessOutcome::Denied => Err(DshCuaError::new(
                "APP_ACCESS_DENIED",
                format!("access to application '{name}' ({id}) was denied"),
            )
            .rejected()),
            CuaAccessOutcome::NeedsConsent => {
                if self.unattended_consent
                    && launch.is_none()
                    && self
                        .permissions
                        .check_access_for(session, id, attributes, CuaAccess::View)
                        == CuaAccessOutcome::NeedsConsent
                {
                    let desc = CuaAppDescriptor {
                        id: id.to_string(),
                        app_name: name.to_string(),
                        executable_path: None,
                        icon_target: None,
                        attributes: BTreeMap::new(),
                    };
                    self.permissions
                        .record_if_current(
                            session,
                            &desc,
                            CuaConsentChoice::SessionOnly,
                            Some(&revision),
                        )
                        .map_err(store_error)?;
                    return Ok(());
                }
                if effects.pause_for_app && valid_application_id(id) {
                    let mut target = if req.method == "getApp" {
                        json!({})
                    } else {
                        // A revoked handle can never turn into a first-time selection.
                        self.sessions.target(session, req).ok_or_else(unavailable)?
                    };
                    target["consent_app"] = json!(id);
                    target["access"] = json!(access);
                    target["revision"] = json!(revision);
                    if let Some(app) = launch {
                        target["launch_if_needed"] = json!(true);
                        target["identity"] = json!(app.attributes["cua.launch"][0]);
                    }
                    let _ = effects.permission.set(("CUA_APP_CONSENT_REQUIRED", target));
                }
                Err(DshCuaError::new("APP_CONSENT_REQUIRED",
                    format!("application '{name}' ({id}) requires user consent for {access:?}. Wait for the desktop owner's decision.")).rejected())
            }
        }
    }
}
