//! Run with the wasm32 target installed. The service adapter injects only a
//! loopback endpoint and a one-second timeout into the normal provider stack.
use super::*;
use agistack_core::agent::{
    loop_driver::ModelStepRequest,
    session::{CompactStreamFrame, ContentBlock, DerivedModelMessage, DerivedRole, EpochHeader},
};
use agistack_llm::{build_surface_model, LlmProviderConfig};
use agistack_llm_router::llm_secrets::ProviderKeys;
use agistack_ptc_wasm::WasmModuleHost;
use agistack_runtime::{
    PluginFactory, PluginManifestV2, RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use std::{process::Command, time::Duration};
use tokio::{net::TcpStream, sync::Notify, time::timeout};

fn compile_guest() -> WasmModuleHost {
    let target = tempfile::tempdir().unwrap();
    let status = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "build",
            "-j2",
            "--locked",
            "--offline",
            "--release",
            "--no-default-features",
            "-p",
            "agistack-llm-router",
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
        ])
        .arg(target.path())
        .status()
        .unwrap();
    assert!(status.success());
    let bytes = std::fs::read(
        target
            .path()
            .join("wasm32-unknown-unknown/release/agistack_llm_router.wasm"),
    )
    .unwrap();
    WasmModuleHost::compile(&bytes, agistack_llm_router::manifest()).unwrap()
}

#[derive(Clone)]
struct ShortDeadline(String);

impl PluginFactory for ShortDeadline {
    fn manifest(&self) -> PluginManifestV2 {
        agistack_llm_router::manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(self.clone())
    }
}

#[async_trait::async_trait]
impl ZeroPrivilegePlugin for ShortDeadline {
    fn manifest(&self) -> PluginManifestV2 {
        agistack_llm_router::manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        assert!(host.has_stream_policy());
        let mut config = LlmProviderConfig::openai("", "chat").with_allow_loopback(true);
        config.base_url = self.0.clone();
        config.stream_idle_timeout_secs = 1;
        let model = build_surface_model(host.bind_policy(config)).unwrap();
        host.model_bind(
            "openai",
            "chat",
            true,
            None,
            Arc::new(BoundModelHandle(model)),
        )
    }
}

async fn send(
    listener: &TcpListener,
    payload: &str,
    expected: &[DerivedModelMessage],
) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut buffer = [0; 4096];
    let mut received = Vec::new();
    while !received.windows(4).any(|s| s == b"\r\n\r\n") {
        let n = stream.read(&mut buffer).await.unwrap();
        assert!(n > 0 && received.len() < 16384);
        received.extend_from_slice(&buffer[..n]);
    }
    let start = received.windows(4).position(|s| s == b"\r\n\r\n").unwrap() + 4;
    let len = std::str::from_utf8(&received[..start])
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .unwrap()
        .1
        .trim()
        .parse::<usize>()
        .unwrap();
    assert!((received.len() - start..=2 * 1024 * 1024).contains(&len));
    let offset = received.len();
    received.resize(start + len, 0);
    stream.read_exact(&mut received[offset..]).await.unwrap();
    let body: Value = serde_json::from_slice(&received[start..]).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), expected.len());
    for (actual, original) in messages.iter().zip(expected) {
        let ContentBlock::Text { text } = &original.content[0] else {
            panic!("expected text fixture");
        };
        assert_eq!(actual["content"].as_str(), Some(text.as_str()));
    }
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{payload}"
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    stream
}

const COMPLETE: &str =
    "data: {\"choices\":[{\"delta\":{\"content\":\"complete\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

// Exercise the packaged policy's model.request budget, before any idle timeout
// checks. Roughly 250k estimated tokens of escaped text across many messages.
async fn long_context(listener: &TcpListener, handle: &BoundModelHandle, header: &EpochHeader) {
    let block = "{\"active\":true}\n".repeat(60);
    let messages = (0..1025)
        .map(|seq| DerivedModelMessage {
            seq,
            role: if seq % 2 == 0 {
                DerivedRole::User
            } else {
                DerivedRole::Assistant
            },
            content: vec![ContentBlock::Text {
                text: format!("{seq}: {block}"),
            }],
            tool_calls: vec![],
            call_id: None,
            is_error: false,
        })
        .collect::<Vec<_>>();
    let client = async {
        let out = handle
            .0
            .generate_step(header, &messages)
            .await
            .expect("router policy must encode a long model.request");
        assert!(
            matches!(&out.stream[..], [CompactStreamFrame::TextDelta{text}] if text == "complete")
        );
    };
    timeout(Duration::from_secs(10), async {
        tokio::join!(client, async {
            drop(send(listener, COMPLETE, &messages).await)
        });
    })
    .await
    .expect("long model request did not terminate");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "builds the llm-router Wasm guest for a loopback SSE test"]
async fn guest_idle_timeout_does_not_stall_a_second_call_or_fall_back() {
    let guest = compile_guest();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let kernel = HostKernel::new("desktop");
    kernel
        .register_guest_adapter(agistack_llm_router::manifest(), move || {
            Arc::new(ShortDeadline(url))
        })
        .unwrap();
    kernel
        .mount_plugin(Arc::new(guest), None, None)
        .await
        .unwrap();
    let (_, handle) = kernel.active_model_handle::<BoundModelHandle>().unwrap();
    let header = EpochHeader {
        model: "chat".into(),
        provider: "openai".into(),
        max_tokens: None,
        reasoning_effort: None,
        tool_names: vec![],
    };
    long_context(&listener, &handle, &header).await;
    let request = ModelStepRequest {
        header: &header,
        messages: &[],
        tools: &[],
        cache_hints: vec![],
        turn: 1,
        step: 1,
    };
    let seen = Notify::new();
    let progress = |frame| {
        if let CompactStreamFrame::TextDelta { text } = frame {
            assert_eq!(text, "partial");
            seen.notify_one();
        }
    };
    let server = tokio::spawn(async move {
        let _stalled = send(
            &listener,
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            &[],
        )
        .await;
        drop(send(&listener, COMPLETE, &[]).await);
        std::future::pending::<()>().await;
    });
    let mut first = Box::pin(handle.0.stream_step(&request, &progress, None));
    let second = async {
        seen.notified().await;
        let next = handle.0.generate_step(&header, &[]).await.unwrap();
        assert!(
            matches!(&next.stream[..], [CompactStreamFrame::TextDelta{text}] if text == "complete")
        );
    };
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            early = first.as_mut() => panic!("other request stalled until {early:?}"),
            () = second => {}
        }
        let error = first.await.unwrap_err();
        assert!(error.to_string().contains("STREAM_IDLE_TIMEOUT"), "{error}");
        kernel.unload_plugin(LLM_PLUGIN_ID, false).await.unwrap();
        let revoked = handle.0.generate_step(&header, &[]).await.unwrap_err();
        assert!(
            revoked.to_string().contains("MODEL_POLICY_UNAVAILABLE"),
            "{revoked}"
        );
    })
    .await
    .expect("model calls did not terminate");
    server.abort();
}
