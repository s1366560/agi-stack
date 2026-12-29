#![cfg(feature = "in-host")]
#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agistack_desktop_control::{
    ConsentTokenRegistry, DesktopControlPort, DesktopHardwareArbiter, DesktopNativeDriver,
    FakeDesktopDriver, FakeSurfaceBridge, SurfaceBridgeTransport,
};
use agistack_llm::realtime::{
    LlmResult, RealtimeClientFrame, RealtimeModelBroker, RealtimeServerEvent, RealtimeSession,
    RealtimeSessionConfig,
};
use agistack_llm_router_contracts::BoundRealtimeBrokerHandle;
use agistack_opensky_plugin::OpenskyFactory;
use agistack_runtime::{
    HostKernel, InMemoryScopedStorage, PluginFactory, PluginManifestV2, PluginRuntimeKind,
    RuntimeResult, ScopedDesktopPort, ScopedHostApi, ZeroPrivilegePlugin,
};
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::support::memory_image_store;

pub struct MockRealtimeSession {
    pub outbound: Arc<Mutex<Vec<RealtimeClientFrame>>>,
    pub inbound_rx: mpsc::UnboundedReceiver<LlmResult<RealtimeServerEvent>>,
    pub closed: Arc<Mutex<bool>>,
}

#[async_trait]
impl RealtimeSession for MockRealtimeSession {
    async fn send(&mut self, frame: RealtimeClientFrame) -> LlmResult<()> {
        self.outbound.lock().unwrap().push(frame);
        Ok(())
    }

    async fn next_event(&mut self) -> Option<LlmResult<RealtimeServerEvent>> {
        self.inbound_rx.recv().await
    }

    async fn close(&mut self) -> LlmResult<()> {
        *self.closed.lock().unwrap() = true;
        Ok(())
    }
}

pub struct MockRealtimeBroker {
    pub provider: String,
    pub model: String,
    pub outbound: Arc<Mutex<Vec<RealtimeClientFrame>>>,
    pub inbound_rx: Mutex<Option<mpsc::UnboundedReceiver<LlmResult<RealtimeServerEvent>>>>,
    pub closed: Arc<Mutex<bool>>,
    keep_alive_txs: Mutex<Vec<mpsc::UnboundedSender<LlmResult<RealtimeServerEvent>>>>,
}

impl MockRealtimeBroker {
    pub fn new(
        provider: &str,
        model: &str,
        outbound: Arc<Mutex<Vec<RealtimeClientFrame>>>,
        inbound_rx: mpsc::UnboundedReceiver<LlmResult<RealtimeServerEvent>>,
        closed: Arc<Mutex<bool>>,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            outbound,
            inbound_rx: Mutex::new(Some(inbound_rx)),
            closed,
            keep_alive_txs: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl RealtimeModelBroker for MockRealtimeBroker {
    fn provider(&self) -> &str {
        &self.provider
    }

    fn model(&self) -> &str {
        &self.model
    }

    async fn open_session(
        &self,
        _req: RealtimeSessionConfig,
    ) -> LlmResult<Box<dyn RealtimeSession>> {
        let rx = self.inbound_rx.lock().unwrap().take().unwrap_or_else(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            self.keep_alive_txs.lock().unwrap().push(tx);
            rx
        });
        Ok(Box::new(MockRealtimeSession {
            outbound: Arc::clone(&self.outbound),
            inbound_rx: rx,
            closed: Arc::clone(&self.closed),
        }))
    }
}

pub struct MockRealtimeBinderPlugin {
    pub provider: String,
    pub model: String,
    pub broker: Arc<dyn RealtimeModelBroker>,
}

#[async_trait]
impl ZeroPrivilegePlugin for MockRealtimeBinderPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        let mut m = PluginManifestV2::new(
            "agistack.llm-router",
            "Mock Realtime Router",
            "0.2.0",
            PluginRuntimeKind::NativeModule,
        );
        m.permissions.required = vec!["llm:bind".into()];
        m
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let handle = Arc::new(BoundRealtimeBrokerHandle(Arc::clone(&self.broker)));
        host.realtime_model_bind(&self.provider, &self.model, None, handle)
    }
}

pub fn make_pcm16_tone(amplitude: i16, samples: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples * 2);
    for i in 0..samples {
        let s = if i % 2 == 0 { amplitude } else { -amplitude };
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

pub struct EventBridgeHarness {
    pub kernel: HostKernel,
    pub driver: Arc<FakeDesktopDriver>,
    pub bridge: Arc<FakeSurfaceBridge>,
    pub audio: Arc<agistack_desktop_control::FakeNativeAudioBackend>,
    pub consent: Arc<ConsentTokenRegistry>,
    pub generation: u64,
}

pub async fn setup_with_event_bridge(extra_grants: &[&str]) -> EventBridgeHarness {
    let kernel = HostKernel::new("desktop");
    kernel.attach_storage_port(Arc::new(InMemoryScopedStorage::new()));
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let audio = Arc::new(agistack_desktop_control::FakeNativeAudioBackend::new());
    let port = Arc::new(
        DesktopControlPort::new(
            arbiter,
            Arc::clone(&consent),
            Arc::clone(&driver) as Arc<dyn DesktopNativeDriver>,
            Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
        )
        .with_audio_backend(
            Arc::clone(&audio) as Arc<dyn agistack_desktop_control::NativeAudioBackend>
        ),
    );
    port.attach_host_event_bridge(kernel.clone());
    kernel.attach_desktop_port(port as Arc<dyn ScopedDesktopPort>);

    let plugin = OpenskyFactory::new()
        .with_image_store(Some(memory_image_store()))
        .build();
    let mut grants = plugin.manifest().permissions.required.clone();
    for g in extra_grants {
        grants.push((*g).to_string());
    }
    kernel
        .mount_plugin(plugin, None, Some(grants))
        .await
        .expect("mount opensky");

    let generation = bridge
        .recorded_calls()
        .iter()
        .find(|c| c.method == "surface.bind_hotkeys")
        .and_then(|c| c.scope.as_ref().map(|s| s.generation))
        .expect("opensky generation bound");

    EventBridgeHarness {
        kernel,
        driver,
        bridge,
        audio,
        consent,
        generation,
    }
}

pub async fn wait_for_bridge_calls(
    bridge: &FakeSurfaceBridge,
    method: &str,
    min_count: usize,
) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let matching: Vec<Value> = bridge
            .recorded_calls()
            .into_iter()
            .filter(|c| c.method == method)
            .map(|c| c.params)
            .collect();
        if matching.len() >= min_count {
            return matching;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {min_count} '{method}' bridge call(s); saw {}",
            matching.len()
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}
