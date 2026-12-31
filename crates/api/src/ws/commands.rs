//! Write commands are correlated to the originating session and operation.
//! Never return event provider error text or unvalidated IDs to a client.
use super::*;

impl WsConnCtx {
    pub(super) async fn close_with_error(
        &self,
        session_id: Option<&str>,
        operation_id: Option<&str>,
        domain: FailureDomain,
        code: &str,
        message: impl Into<String>,
    ) {
        let mut failure = FailureInfo::new(domain, code);
        failure.operation_id = operation_id.map(str::to_owned);
        let frame = ServerWireFrame::Error {
            message: message.into(),
            session_id: session_id.map(str::to_owned),
            operation_id: operation_id.map(str::to_owned),
            failure: Some(failure),
        };
        let _ = send_frame_or_closed(
            &self.out_tx,
            &self.close_rx,
            OutboundWsMsg::CloseAfterError(frame),
        )
        .await;
    }

    pub(super) async fn verify_live_access(
        &self,
        ws_session_id: Option<&str>,
        operation_id: Option<&str>,
    ) -> Result<PrincipalContext, ()> {
        let mut principal = self.principal.read().await.clone();
        if !self
            .state
            .has_current_membership_for_role(&principal, self.credential_role.as_deref())
        {
            self.close_with_error(
                ws_session_id,
                operation_id,
                FailureDomain::Permission,
                "UNAUTHORIZED",
                "membership or credential is no longer valid",
            )
            .await;
            return Err(());
        }
        if matches!(
            principal.auth_method.as_str(),
            "jwt" | "api_key" | "device_token"
        ) {
            if let Some(ref base_role) = self.credential_role {
                principal.role = base_role.clone();
            }
            principal.permissions = self
                .state
                .kernel
                .permissions()
                .effective_permissions_for_role(&principal.role);
        }
        if let Err(denial) = crate::governance::check_principal_governance(
            &self.state,
            &mut principal,
            self.session_id.as_deref(),
        )
        .await
        {
            let (domain, code, msg) = crate::governance::ws_denial_parts(denial);
            self.close_with_error(ws_session_id, operation_id, domain, code, msg)
                .await;
            return Err(());
        }
        if self.started_as_superadmin && !principal.is_platform_superadmin() {
            self.close_with_error(
                ws_session_id,
                operation_id,
                FailureDomain::Permission,
                "PERMISSION_DENIED",
                "platform superadmin privilege revoked",
            )
            .await;
            return Err(());
        }
        *self.principal.write().await = principal.clone();
        Ok(principal)
    }

    pub(super) async fn dispatch_authorized_write(&self, cmd: ClientWireCommand) -> bool {
        let (topic, create) = match &cmd {
            ClientWireCommand::SendMessage { .. } => ("agent.command.send_message", true),
            ClientWireCommand::Steer { .. } => ("agent.command.steer", false),
            ClientWireCommand::Cancel { .. } => ("agent.command.cancel", false),
            ClientWireCommand::ResolveApproval { .. } => ("agent.command.resolve_approval", false),
            ClientWireCommand::Subscribe { .. } => return true,
        };
        let sid = cmd.session_id();
        let operation_id = cmd.operation_id();
        let tx = self.out_tx.clone();
        let op = operation_id
            .filter(|id| agistack_contracts::wire::valid_operation_id(id))
            .map(str::to_owned);
        let session = validate_ws_session_id(sid).is_ok().then(|| sid.to_owned());
        let Ok(principal) = self
            .verify_live_access(session.as_deref(), op.as_deref())
            .await
        else {
            return false;
        };
        let reject = move |domain, code: &str, message: &str| {
            let mut failure = if domain == FailureDomain::Model && code == "MODEL_UNAVAILABLE" {
                FailureInfo::model_unavailable()
            } else {
                FailureInfo::new(domain, code)
            };
            failure.operation_id = op.clone();
            let _ = tx.try_send(OutboundWsMsg::Frame(ServerWireFrame::Error {
                operation_id: op,
                session_id: session,
                failure: Some(failure),
                message: message.into(),
            }));
        };
        if let Err(msg) = validate_ws_session_id(sid) {
            reject(FailureDomain::Client, "INVALID_SESSION", msg);
            return true;
        }
        if operation_id.is_some_and(|id| !agistack_contracts::wire::valid_operation_id(id)) {
            reject(
                FailureDomain::Client,
                "INVALID_OPERATION",
                "Invalid operation_id",
            );
            return true;
        }
        if !principal.is_platform_superadmin()
            && self
                .state
                .kernel
                .permissions()
                .check_principal_permission(&principal, AGENT_WRITE_PERM)
                .is_err()
        {
            reject(
                FailureDomain::Permission,
                "PERMISSION_DENIED",
                "permission denied (agistack.agent-runtime:write)",
            );
            return true;
        }
        let events = self.state.kernel.events().clone();
        let Ok(binding) = events.bind_execution(self.state.kernel.scope(), &principal) else {
            reject(
                FailureDomain::Permission,
                "SESSION_UNAVAILABLE",
                "session binding unavailable",
            );
            return true;
        };
        if binding
            .run(events.request(EventEnvelope::new(
                "agent.command.authorize",
                "host.ws",
                &principal,
                json!({ "session_id": sid, "create_if_missing": create }),
            )))
            .await
            .is_err()
        {
            reject(
                FailureDomain::Permission,
                "SESSION_UNAVAILABLE",
                "session unavailable or permission denied",
            );
            return true;
        }
        self.subscribed
            .lock()
            .await
            .entry(sid.to_owned())
            .or_insert(SubState::Live(None));
        let p = principal;
        tokio::spawn(async move {
            // Serialize the validated enum. Never forward raw JSON or caller-supplied identity.
            let payload = json!(cmd);
            let result = binding
                .run(events.request(EventEnvelope::new(topic, "host.ws", &p, payload)))
                .await;
            if let Ok(value) = &result {
                if value["status"] == "failed"
                    && value["failure"]["code"] == "MODEL_UNAVAILABLE"
                    && value["failure"]["domain"] == "model"
                    && value["failure"]["effect"] == "none"
                {
                    reject(
                        FailureDomain::Model,
                        "MODEL_UNAVAILABLE",
                        "No model provider available",
                    );
                    return;
                }
                if cmd.operation_id().is_some() && value["status"] == "unknown" {
                    reject(
                        FailureDomain::Coordination,
                        "OPERATION_UNCONFIRMED",
                        "Agent operation could not be confirmed",
                    );
                }
                return;
            }
            if let Err(err) = result {
                use agistack_runtime::RuntimeError;
                let (domain, code, msg) = match &err {
                    RuntimeError::Other(m) if m == "MODEL_UNAVAILABLE" => (
                        FailureDomain::Model,
                        "MODEL_UNAVAILABLE",
                        "No model provider available",
                    ),
                    RuntimeError::Other(m) if m.contains("QUOTA_EXCEEDED") => (
                        FailureDomain::Permission,
                        "QUOTA_EXCEEDED",
                        "Tenant concurrent turn quota exceeded",
                    ),
                    RuntimeError::Other(m) if m.contains("TENANT_SUSPENDED") => (
                        FailureDomain::Permission,
                        "TENANT_SUSPENDED",
                        "Tenant is suspended or unavailable",
                    ),
                    RuntimeError::Other(m) if m.contains("GOVERNANCE_UNAVAILABLE") => (
                        FailureDomain::Coordination,
                        "GOVERNANCE_UNAVAILABLE",
                        "Governance service temporarily unavailable",
                    ),
                    RuntimeError::PermissionDenied { .. } => (
                        FailureDomain::Permission,
                        "PERMISSION_DENIED",
                        "permission denied",
                    ),
                    RuntimeError::Other(m) if m == "PLUGIN_UPDATING" => (
                        FailureDomain::Plugin,
                        "PLUGIN_UPDATING",
                        "Agent update in progress. Please retry shortly.",
                    ),
                    RuntimeError::Other(m) if m == "OPERATION_CONFLICT" => (
                        FailureDomain::Client,
                        "OPERATION_CONFLICT",
                        "operation_id already used with different content",
                    ),
                    RuntimeError::Other(m) if m == "STALE_OPERATION" => (
                        FailureDomain::Client,
                        "STALE_OPERATION",
                        "operation no longer matches the session",
                    ),
                    _ => (
                        FailureDomain::Coordination,
                        "OPERATION_UNCONFIRMED",
                        "Agent operation could not be confirmed",
                    ),
                };
                reject(domain, code, msg);
            }
        });
        true
    }
}
