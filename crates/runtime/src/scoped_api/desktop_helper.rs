//! Desktop service adapters can hold a verified executable for their own
//! activation. Its location and lifetime never cross the guest ABI.
use super::{RuntimeError, RuntimeResult, ScopedHostApi};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone)]
pub struct DesktopHelper {
    path: PathBuf,
    sha256: String,
    // Keep the private extraction directory until the last worker exits.
    _owner: Arc<dyn Send + Sync>,
}

impl DesktopHelper {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

impl ScopedHostApi {
    /// Called by the package loader after it has revalidated the signed bytes.
    pub fn with_desktop_helper(
        &self,
        path: PathBuf,
        sha256: String,
        owner: Arc<dyn Send + Sync>,
    ) -> RuntimeResult<Self> {
        let target = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
        let variant = self
            .manifest
            .runtime
            .desktop_helper
            .as_ref()
            .and_then(|spec| spec.program_variants.get(&target));
        if self.runtime_profile() != "desktop"
            || self.service.is_some()
            || self.desktop_helper.is_some()
            || !path.is_absolute()
            || variant.is_none_or(|v| v.sha256 != sha256)
        {
            return Err(RuntimeError::Other("invalid desktop helper binding".into()));
        }
        let mut bound = self.clone();
        bound.desktop_helper = Some(DesktopHelper {
            path,
            sha256,
            _owner: owner,
        });
        Ok(bound)
    }

    /// Local development and pre-helper service contracts have no sealed program.
    /// A declared, packaged helper must never fall back to local configuration.
    pub async fn mount_desktop_resources(&mut self) -> RuntimeResult<()> {
        if self.desktop_helper.is_none()
            || self.runtime_profile() != "desktop"
            || self.resources.port.is_some()
        {
            return Err(RuntimeError::Other("desktop helper not bound".into()));
        }
        let pending = self.kernel.clone().mount_resources(self).await?;
        if !pending.is_empty() {
            return Err(RuntimeError::Other(
                "helper resource requires an unavailable guest".into(),
            ));
        }
        Ok(())
    }

    pub fn desktop_helper(&self) -> RuntimeResult<Option<DesktopHelper>> {
        if self.runtime_profile() != "desktop"
            || self
                .manifest
                .runtime
                .desktop_helper
                .as_ref()
                .is_none_or(|spec| spec.program_variants.is_empty())
        {
            return Ok(None);
        }
        if self.resources.port == Some("host.desktop_control")
            && self.package_id() == "agistack.cua"
        {
            return self
                .desktop_helper
                .clone()
                .map(Some)
                .ok_or_else(|| RuntimeError::Other("verified desktop helper unavailable".into()));
        }
        if !self.has_stream_policy() {
            return Err(RuntimeError::Other(
                "desktop helper requires a bound service".into(),
            ));
        }
        let name = super::service::service_name(&self.manifest)?
            .ok_or_else(|| RuntimeError::Other("desktop helper requires a service".into()))?;
        self.require_capability(
            self.mount_tenant(),
            &format!("event:request:host.service.{name}"),
        )?;
        self.desktop_helper
            .clone()
            .map(Some)
            .ok_or_else(|| RuntimeError::Other("verified desktop helper unavailable".into()))
    }
}
