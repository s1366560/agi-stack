//! Resolve model metadata through the same destination and identity as a turn.
//! A probe never creates a remote session, reserves a task or sends a prompt.

use crate::cloud_client::{hub::HubRequest, CloudEdgeClient};
use crate::device_registry::DeviceRegistry;
use agistack_cloud_edge_contracts::{
    DeviceKind, DeviceStatus, ExecutionModelDto, ExecutionTarget, UserDeviceDto,
};
use agistack_contracts::session::{AgentModelStateDto, SessionModelStateDto};
use agistack_plugin_sdk::native::{journal::ScopedJournal, PrincipalContext, RuntimeResult};
use std::time::Duration;

impl CloudEdgeClient {
    pub(crate) async fn destination_model(
        &self,
        actor: &PrincipalContext,
        devices: &DeviceRegistry,
        journal: Option<&ScopedJournal>,
        target: &ExecutionTarget,
    ) -> RuntimeResult<SessionModelStateDto> {
        let name = match target {
            ExecutionTarget::Cloud => "cloud".to_owned(),
            ExecutionTarget::Device { device_id } => format!("device:{device_id}"),
            ExecutionTarget::Local => unreachable!("local probes stay in the agent runtime"),
        };
        let binding = if self.runtime_profile.eq_ignore_ascii_case("desktop") {
            tokio::time::timeout(Duration::from_secs(4), self.bound_model(actor, target))
                .await
                .ok()
                .flatten()
        } else if let ExecutionTarget::Device { device_id } = target {
            devices.execution_model(actor, journal, device_id).await?
        } else {
            None
        };
        Ok(SessionModelStateDto {
            target: name,
            binding,
        })
    }

    async fn bound_model(
        &self,
        actor: &PrincipalContext,
        target: &ExecutionTarget,
    ) -> Option<AgentModelStateDto> {
        let binding = self.binding.read().ok()?.clone()?;
        if binding.auth_required
            || binding.owner.0 != actor.tenant_id
            || binding.owner.1 != actor.user_id
            || !self.status().connected
        {
            return None;
        }
        let model = match target {
            ExecutionTarget::Cloud => {
                // Omit the origin session ID. Only the destination Host's own
                // binding applies, even if it has a session with the same ID.
                let url = format!(
                    "{}/api/v1/p/agistack.agent-runtime/presets?view=model",
                    binding.cloud_url
                );
                self.receipt_get::<ExecutionModelDto>(&binding, url).await?
            }
            ExecutionTarget::Device { device_id } => {
                let list = self.hub_tool(actor, HubRequest::Devices).await.ok()??;
                let device = list["devices"]
                    .as_array()?
                    .iter()
                    .find(|d| d["device_id"].as_str() == Some(device_id))?;
                let device: UserDeviceDto = serde_json::from_value(device.clone()).ok()?;
                if device.kind == DeviceKind::Web || device.status == DeviceStatus::Offline {
                    return None;
                }
                device.execution_model?
            }
            ExecutionTarget::Local => return None,
        };
        // Discard a response from a connection replaced while HTTP was in flight.
        if !model.valid()
            || !self.status().connected
            || !self.binding.read().ok()?.as_ref().is_some_and(|b| {
                !b.auth_required
                    && b.owner == binding.owner
                    && b.scope == binding.scope
                    && b.cloud_url == binding.cloud_url
                    && b.token == binding.token
            })
        {
            return None;
        }
        Some(AgentModelStateDto {
            provider: model.provider,
            model: model.model,
            llm_intelligence: model.llm_intelligence,
            context_limit: model.context_limit,
        })
    }
}
