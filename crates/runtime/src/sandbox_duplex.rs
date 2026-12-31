//! Duplex I/O handles for operator-provisioned endpoints. Only the native host
//! owns process images, CLI arguments, credentials, working directories and pipes.
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    EffectHandle, EffectState, PrincipalContext, RuntimeError, RuntimeResult, ScopedHostApi,
};

pub const DUPLEX_CAPABILITY: &str = "sandbox:duplex";
pub const HOST_DUPLEX: &str = "host.sandbox_duplex";
pub const MAX_FRAME: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceAccess {
    #[default]
    None,
    Read,
    Changes,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotFile {
    pub path: String,
    pub content: String,
    pub version: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct SandboxEndpoint {
    pub name: String,
    pub transport: String,
    pub workspace: WorkspaceAccess,
    pub allow_network: bool,
    pub binding: String,
    pub available: bool,
    pub timeout_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxOpen {
    pub name: String,
    pub binding: String,
    pub workspace: WorkspaceAccess,
    pub allow_network: bool,
    pub files: Vec<SnapshotFile>,
    pub timeout_ms: u64,
}

/// A single native process, represented by a capability rather than a caller-selected ID.
#[async_trait]
pub trait SandboxSession: Send {
    fn cwd(&self) -> &str;
    fn interrupt(&self) -> Arc<dyn Fn() + Send + Sync>;
    async fn send(&mut self, data: &[u8]) -> RuntimeResult<()>;
    async fn receive(&mut self) -> RuntimeResult<Option<Vec<u8>>>;
    async fn close(&mut self, collect: bool) -> RuntimeResult<Vec<SnapshotFile>>;
}

pub struct ScopedSandboxHandle {
    host: ScopedHostApi,
    principal: PrincipalContext,
    inner: Box<dyn SandboxSession>,
    disposer: EffectHandle,
    closed: bool,
}

fn unavailable() -> RuntimeError {
    RuntimeError::Other("sandbox session unavailable".into())
}

// The guest selects an endpoint, never the authority that lets it open one.
// Resumes may be forwarded to another generation through a private event.
fn matches_caller(
    origin: &crate::ResourceOrigin,
    p: &PrincipalContext,
    operation: &serde_json::Value,
) -> bool {
    let crate::ResourceOrigin::Event(env) = origin else {
        return false;
    };
    if env.user_id != p.user_id || env.tenant_id != p.tenant_id {
        return false;
    }
    match operation["op"].as_str() {
        Some("open" | "list") => {
            operation["access"]["source"] == env.source_plugin
                && operation["access"]["topic"] == env.topic
        }
        Some("resume" | "checkpoint" | "send" | "read" | "close") => true,
        _ => false,
    }
}

impl ScopedHostApi {
    pub(crate) async fn sandbox_duplex_call(
        &self,
        p: &PrincipalContext,
        operation: serde_json::Value,
        origin: &crate::ResourceOrigin,
    ) -> RuntimeResult<serde_json::Value> {
        if !matches_caller(origin, p, &operation) {
            return Err(unavailable());
        }
        self.verify_duplex(p)?;
        let port = self.kernel.sandbox_port().ok_or_else(unavailable)?;
        let result = port.duplex_call(self, p, operation).await?;
        self.verify_duplex(p)?;
        Ok(result)
    }

    fn verify_duplex(&self, p: &PrincipalContext) -> RuntimeResult<()> {
        if self.effects.state() != EffectState::Active {
            return Err(unavailable());
        }
        self.require_capability(&p.tenant_id, DUPLEX_CAPABILITY)?;
        self.verify_identity(p)
    }

    pub async fn sandbox_endpoints(
        &self,
        principal: &PrincipalContext,
    ) -> RuntimeResult<Vec<SandboxEndpoint>> {
        self.verify_duplex(principal)?;
        let port = self.kernel.sandbox_port().ok_or_else(unavailable)?;
        let endpoints = port.endpoints(self, principal).await?;
        self.verify_duplex(principal)?;
        Ok(endpoints)
    }

    pub async fn sandbox_open(
        &self,
        principal: &PrincipalContext,
        request: SandboxOpen,
    ) -> RuntimeResult<ScopedSandboxHandle> {
        self.verify_duplex(principal)?;
        let port = self.kernel.sandbox_port().ok_or_else(unavailable)?;
        let inner = port.open(self, principal, request).await?;
        let interrupt = inner.interrupt();
        let disposer = self.effects.push_sync(move || interrupt());
        let handle = ScopedSandboxHandle {
            host: self.clone(),
            principal: principal.clone(),
            inner,
            disposer,
            closed: false,
        };
        handle.verify()?;
        Ok(handle)
    }
}

impl ScopedSandboxHandle {
    pub fn cwd(&self) -> &str {
        self.inner.cwd()
    }

    pub fn verify(&self) -> RuntimeResult<()> {
        if self.closed || !self.disposer.is_active() {
            return Err(unavailable());
        }
        self.host.verify_duplex(&self.principal)
    }

    pub async fn send(&mut self, data: &[u8]) -> RuntimeResult<()> {
        self.verify()?;
        if data.len() > MAX_FRAME {
            return Err(RuntimeError::Other("sandbox frame exceeds limit".into()));
        }
        self.inner.send(data).await
    }

    pub async fn receive(&mut self) -> RuntimeResult<Option<Vec<u8>>> {
        self.verify()?;
        let result = self.inner.receive().await?;
        self.verify()?;
        if result.as_ref().is_some_and(|data| data.len() > MAX_FRAME) {
            return Err(RuntimeError::Other("sandbox frame exceeds limit".into()));
        }
        Ok(result)
    }

    pub fn cancel(&self) {
        (self.inner.interrupt())()
    }

    pub async fn close(mut self, collect: bool) -> RuntimeResult<Vec<SnapshotFile>> {
        if collect {
            self.verify()?;
        }
        let result = self.inner.close(collect).await;
        if collect {
            self.verify()?;
        }
        self.closed = true;
        self.disposer.unlink();
        result
    }
}

impl Drop for ScopedSandboxHandle {
    fn drop(&mut self) {
        if !self.closed {
            self.cancel();
            self.disposer.unlink();
        }
    }
}

#[test]
fn endpoint_selection_is_bound_to_the_invoking_request() {
    let principal = PrincipalContext::system();
    let mut operation =
        serde_json::json!({"op":"open","access":{"source":"origin","topic":"launch"}});
    let env = crate::EventEnvelope::new("launch", "origin", &principal, serde_json::Value::Null);
    let origin = crate::ResourceOrigin::Event(Arc::new(env));
    assert!(matches_caller(&origin, &principal, &operation));
    assert!(!matches_caller(
        &crate::ResourceOrigin::None,
        &principal,
        &operation
    ));
    operation["access"]["source"] = serde_json::json!("other");
    assert!(!matches_caller(&origin, &principal, &operation));
    operation["access"]["source"] = serde_json::json!("origin");
    operation["op"] = serde_json::json!("list");
    operation["access"]["topic"] = serde_json::json!("other");
    assert!(!matches_caller(&origin, &principal, &operation));
    let mut other = principal.clone();
    other.user_id.push('x');
    assert!(!matches_caller(
        &origin,
        &other,
        &serde_json::json!({"op":"resume"})
    ));
}
