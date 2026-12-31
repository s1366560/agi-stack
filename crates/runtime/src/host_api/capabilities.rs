use super::HostKernel;

impl HostKernel {
    /// Replace the Host's advertised runtime capabilities (used by
    /// `preflight_guest_service_with_contracts` and `capabilities_snapshot`).
    pub fn set_host_capabilities(&self, capabilities: impl IntoIterator<Item = String>) {
        if let Ok(mut guard) = self.host_capabilities.write() {
            *guard = capabilities.into_iter().collect();
        }
    }

    /// Advertise an additional Host runtime capability.
    pub fn register_host_capability(&self, capability: impl Into<String>) {
        if let Ok(mut guard) = self.host_capabilities.write() {
            guard.insert(capability.into());
        }
    }

    /// Return the sorted list of capabilities currently provided by this Host.
    pub fn host_capabilities(&self) -> Vec<String> {
        self.host_capabilities
            .read()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }
}
