//! Publication checks shared by individual, composite and linked upgrades.
use super::*;
use agistack_runtime::{
    scoped_api::service::stream_service, upgrade::PluginDrain, PluginManifestV2,
};

pub(crate) fn validate_data_transition(
    before: &PluginManifestV2,
    after: &PluginManifestV2,
) -> Result<(), String> {
    let compatible = match (&before.delivery, &after.delivery) {
        (None, None) => true,
        (Some(spec), None) | (None, Some(spec)) => spec.reads(1) && spec.data_write == 1,
        (Some(old), Some(new)) => old.can_coexist(new),
    };
    if !compatible {
        return Err("incompatible plugin data generations, migration required".into());
    }
    Ok(())
}

impl PluginManager {
    pub(super) fn requires_cutover(
        &self,
        candidate: &PluginManifestV2,
        current: Option<&InstalledVersionRecord>,
        previous: Option<&PluginManifestV2>,
        trust: &agipkg::PackageTrust,
    ) -> Result<bool, String> {
        let Some(current) = current else {
            return Ok(false);
        };
        let id = candidate.id.as_str();
        let Some(before) = previous else {
            return if candidate.delivery.is_some() {
                Err("previous data contract unavailable".into())
            } else {
                Ok(false)
            };
        };
        validate_data_transition(before, candidate)?;
        if stream_service(before) == stream_service(candidate) {
            return Ok(false);
        }
        fn publisher(t: &agipkg::PackageTrust) -> Option<&str> {
            (t.trusted && t.portable && !t.risk_accepted)
                .then_some(t.signer_key_id.as_deref())
                .flatten()
        }
        let old = current.package_trust.as_ref().and_then(publisher);
        if old.is_none() || publisher(trust) != old {
            return Err("adapter migration requires the same trusted publisher".into());
        }
        if self.has_instances(id)
            || self.kernel.has_retired_executions(id)
            || self.has_ui_references(id, &current.sha256)
        {
            return Err("plugin_manager/parallel_slots_busy: old adapter still in use".into());
        }
        Ok(true)
    }

    pub(super) async fn drain_cutovers<'a>(
        &self,
        ctx: &TaskContext,
        ids: impl Iterator<Item = &'a str>,
    ) -> Result<Vec<PluginDrain>, String> {
        let mut guards = Vec::new();
        for id in ids {
            if !self.runtime().plugin_registry().is_active(id) {
                continue;
            }
            ctx.check_cancelled()?;
            ctx.report(
                75,
                "draining",
                Some(format!("Waiting for {id} active calls")),
            );
            let guard = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                self.kernel.drain_plugin(id),
            )
            .await
            .map_err(|_| "plugin_manager/parallel_slots_busy: active calls")?
            .map_err(|e| e.to_string())?;
            guards.push(guard);
            ctx.check_cancelled()?;
        }
        Ok(guards)
    }
}
