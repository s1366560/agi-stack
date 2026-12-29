use super::*;
use crate::composite_tools::CompositeToolHost;
use agistack_core::agent::{SessionLog, ToolExecutionPipeline};
use agistack_runtime::{
    EventHandleSpec, HostKernel, PluginManifestV2, PluginRuntimeKind, RuntimeResult, ScopedHostApi,
    ZeroPrivilegePlugin,
};

const ID: &str = "test.desktop";
const TOOLS: &[&str] = &["cua", "cua_run_code", "other_tool"];

struct Desktop(bool);

#[async_trait]
impl ZeroPrivilegePlugin for Desktop {
    fn manifest(&self) -> PluginManifestV2 {
        let mut spec =
            PluginManifestV2::new(ID, "Desktop", "1.0.0", PluginRuntimeKind::NativeModule);
        spec.permissions.required.push("event:*".into());
        if self.0 {
            spec.provides.push("capability:cua".into());
        }
        for name in TOOLS {
            spec.events.handles.push(EventHandleSpec {
                topic: tool_invoke_topic(name),
                description: String::new(),
                input_schema: None,
                output_schema: None,
            });
        }
        spec
    }

    async fn activate(&self, api: &ScopedHostApi) -> RuntimeResult<()> {
        api.events_intercept(
            TOPIC_TOOLS_CATALOG,
            10,
            Arc::new(|mut env, next| {
                Box::pin(async move {
                    for name in TOOLS {
                        env.payload["tools"].as_array_mut().unwrap().push(json!({
                            "plugin_id":ID, "name":name,
                            "input_schema":{"properties":{"screenshotHistory":{"type":"object"}}}
                        }));
                    }
                    next(env).await
                })
            }),
        )?;
        for name in TOOLS {
            api.events_handle(
                tool_invoke_topic(name),
                Arc::new(|_| Box::pin(async { Ok(json!({"output":"ok"})) })),
            )?;
        }
        Ok(())
    }
}

#[tokio::test]
async fn screenshot_history_requires_a_declared_cua_provider() {
    for supported in [false, true] {
        let kernel = HostKernel::new("test");
        kernel
            .mount_plugin(Arc::new(Desktop(supported)), None, None)
            .await
            .unwrap();
        let bus = EventBusToolHost::discover(
            "s",
            kernel.events().clone(),
            session_tool_principal("tenant", "s"),
        )
        .await;
        let host = CompositeToolHost::new(
            "s",
            SessionLog::new("s"),
            Arc::new(ToolExecutionPipeline::default()),
        )
        .with_provider(Arc::new(bus));
        for name in TOOLS {
            assert!(host.can_dispatch(name));
            let expected = (supported && *name != "other_tool").then_some(ID);
            assert_eq!(host.screenshot_history_provider(name).as_deref(), expected);
        }
    }
}
