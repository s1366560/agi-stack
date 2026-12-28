//! The provider owns admission for both Agent and Bot calls. The target is
//! resolved from the mounted transport, never from a session or a client URL.
use super::*;
use agistack_automation_control::{AutomationRequest, Control, Device, Drain, Refusal};
use agistack_plugin_sdk::native::management::McpSidecarRequest;
use tokio::sync::{Mutex, MutexGuard, OwnedRwLockReadGuard};

pub(super) const TOPIC: &str = "mcp.server.automation";

pub(super) struct Browser {
    device: Arc<Device>,
    pub(super) control: Arc<Control>,
    serial: Mutex<()>,
    isolated: bool,
}

impl Drain for pool::Peer {
    fn drain(&self) -> agistack_automation_control::Confirmation<'_> {
        Box::pin(async move {
            // A legacy CUA peer cannot provide this barrier. Its admission
            // stays closed and the user sees an unconfirmed result.
            if self.browser.is_none() {
                return false;
            }
            let owner = format!("{}:{}", self.lease.plugin_id, self.lease.instance_id);
            self.manager.drain_browser(&owner, &self.lease.name).await
        })
    }
}

pub(super) struct Admission<'a> {
    _serial: MutexGuard<'a, ()>,
    _device: OwnedRwLockReadGuard<()>,
    _target: OwnedRwLockReadGuard<()>,
}

impl Browser {
    fn new(device: Arc<Device>, endpoint: &str, isolated: bool) -> Self {
        Self {
            control: device.browser(endpoint, !isolated),
            serial: Mutex::new(()),
            device,
            isolated,
        }
    }

    pub fn ticket(&self) -> RuntimeResult<(u32, u32)> {
        Ok((
            self.device.control.ticket().ok_or_else(paused)?,
            self.control.ticket().ok_or_else(paused)?,
        ))
    }

    pub async fn admit(&self, ticket: (u32, u32)) -> RuntimeResult<Admission<'_>> {
        let serial = self.serial.lock().await;
        let device = self.device.control.admit(ticket.0).ok_or_else(paused)?;
        let permit = self.control.admit(ticket.1).ok_or_else(paused)?;
        Ok(Admission {
            _serial: serial,
            _device: device,
            _target: permit,
        })
    }
}

pub(super) fn paused() -> RuntimeError {
    RuntimeError::Other("DEVICE_AUTOMATION_PAUSED".into())
}

pub(super) fn bind(
    instance: &Instance,
    lease: &McpSidecarRequest,
    cfg: &McpServerConfig,
    isolated: bool,
) -> Option<Arc<Browser>> {
    if lease.plugin_id != "agistack.browser" || lease.name != "agistack_browser" {
        return None;
    }
    let McpTransportConfig::Stdio { args, .. } = &cfg.transport else {
        return None;
    };
    let [flag, endpoint] = args.as_slice() else {
        return None;
    };
    if flag != "--bridge-url" || endpoint.is_empty() {
        return None;
    }
    // Each dev-shell stdio lease gets its own isolated headless context.
    // Signed revisions sharing an external bridge must share the same pause.
    let id = if isolated {
        format!("private:{}", lease.instance_id)
    } else {
        format!("bridge:{endpoint}")
    };
    let mut targets = instance
        .shared
        .browser_targets
        .lock()
        .expect("browser targets");
    targets.retain(|key, value| {
        Arc::strong_count(value) > 1
            || (!key.starts_with("private:") && value.control.ticket().is_none())
    });
    Some(
        targets
            .entry(id)
            .or_insert_with(|| {
                Arc::new(Browser::new(
                    instance.shared.automation.clone(),
                    endpoint,
                    isolated,
                ))
            })
            .clone(),
    )
}

pub(super) fn register(host: &ScopedHostApi, instance: &Arc<Instance>) -> RuntimeResult<()> {
    let owner = host.clone();
    let providers = instance.clone();
    host.events_handle(
        TOPIC,
        Arc::new(move |env| {
            let host = owner.clone();
            let providers = providers.clone();
            Box::pin(async move {
                let denied = || RuntimeError::PermissionDenied {
                    plugin: env.source_plugin.clone(),
                    capability: "agistack.mcp:manage".into(),
                    reason: "Browser owner required".into(),
                };
                if env.source_plugin != "agistack.browser"
                    || host.runtime_profile() == "cloud"
                    || !matches!(env.caller_auth_method.as_str(), "local_ipc" | "local_dev")
                {
                    return Err(denied());
                }
                let who = env.to_principal();
                host.check_principal_permission(&who, "agistack.mcp:manage")?;
                let lease: McpSidecarRequest =
                    serde_json::from_value(env.payload["lease"].clone()).map_err(|_| denied())?;
                let peer = providers
                    .selected(&host)
                    .into_iter()
                    .find(|p| {
                        p.lease.plugin_id == env.source_plugin
                            && lease.plugin_id == env.source_plugin
                            && p.lease.instance_id == lease.instance_id
                            && p.lease.name == lease.name
                    })
                    .ok_or_else(|| RuntimeError::Other("STALE_TARGET".into()))?;
                let target = peer.browser.as_ref().ok_or_else(denied)?;
                let actor = (who.tenant_id, who.user_id);
                let mut receipt = if env.payload["command"].is_null() {
                    target.control.status(&actor, true)
                } else {
                    let input: AutomationRequest =
                        serde_json::from_value(env.payload["command"].clone())
                            .map_err(|_| denied())?;
                    target
                        .control
                        .apply(actor, input, || async {
                            let native =
                                async { target.isolated || target.device.drain_native().await };
                            let (browser, native) =
                                tokio::join!(target.control.drain_peers(peer.as_ref()), native);
                            browser && native
                        })
                        .await
                        .map_err(|reason| match reason {
                            Refusal::Forbidden => denied(),
                            _ => RuntimeError::Other("STALE_TARGET".into()),
                        })?
                };
                receipt.blocked_by_other = target.device.control.ticket().is_none();
                Ok(json!(receipt))
            })
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn whole_device_fences_all_browser_instances_including_queued_calls() {
        let device = Arc::new(Device::default());
        let a = Browser::new(device.clone(), "a", false);
        let b = Browser::new(device.clone(), "b", true);
        let old = a.ticket().unwrap();
        let actor = ("t".into(), "owner".into());
        for pause in [true, false] {
            let target = device.control.status(&actor, true);
            let req = AutomationRequest {
                target_id: target.target_id,
                expected_revision: target.revision,
                pause,
                operation_id: if pause {
                    "8d60b0b0-4126-4c76-9315-aa970fcef05f"
                } else {
                    "b470ae32-93d1-426b-b340-b81d036ebda2"
                }
                .into(),
            };
            device
                .control
                .apply(actor.clone(), req, || async { true })
                .await
                .unwrap();
            assert_eq!(a.ticket().is_err(), pause);
            assert_eq!(b.ticket().is_err(), pause);
            assert!(a.admit(old).await.is_err());
        }
        assert!(a.admit(a.ticket().unwrap()).await.is_ok());
    }

    #[tokio::test]
    async fn queued_calls_cannot_run_after_a_pause_and_resume() {
        let browser = Browser::new(Arc::default(), "test", false);
        let actor = ("default".to_string(), "local".to_string());
        let running = browser.admit(browser.ticket().unwrap()).await.unwrap();
        let queued = browser.ticket().unwrap();
        let request = |pause, expected_revision, operation_id: &str| AutomationRequest {
            target_id: browser.control.status(&actor, true).target_id,
            pause,
            expected_revision,
            operation_id: operation_id.into(),
        };
        let cmd = request(true, 1, "8d60b0b0-4126-4c76-9315-aa970fcef05f");
        let pause = browser.control.apply(actor.clone(), cmd, || async { true });
        tokio::pin!(pause);
        tokio::select! {
            biased;
            _=&mut pause=>panic!("accepted active browser input"),
            _=tokio::task::yield_now()=>{}
        }
        assert!(browser.ticket().is_err());
        drop(running);
        pause.await.unwrap();
        browser
            .control
            .apply(
                actor.clone(),
                request(false, 2, "b470ae32-93d1-426b-b340-b81d036ebda2"),
                || async { true },
            )
            .await
            .unwrap();
        assert!(browser.admit(queued).await.is_err());
        assert!(browser.admit(browser.ticket().unwrap()).await.is_ok());
    }
}
