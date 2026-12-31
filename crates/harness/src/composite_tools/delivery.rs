//! A file card may capture an original only through a permitted workspace read.
//! File bytes stay on the native side. The Wasm card receives session metadata.
use super::*;
use agistack_core::agent::session::ToolCallSpec;
use agistack_core::agent::tool_pipeline::ToolCallContext;
use agistack_deliverables_contracts::{DELIVERABLES_PLUGIN_ID, PRESENT_DELIVERABLE_TOOL};
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Default)]
struct Capture {
    session: String,
    read_id: String,
    path: String,
    bytes: OnceLock<(Vec<u8>, String)>,
}

struct Snapshot {
    call: String,
    meta: crate::AttachmentMeta,
}

tokio::task_local! {
    static READ: Arc<Capture>;
    static RESULT: Snapshot;
}

pub fn capture_expected(session: &str, call_id: &str, path: &str) -> bool {
    READ.try_with(|slot| slot.session == session && slot.read_id == call_id && slot.path == path)
        .unwrap_or(false)
}

/// The native workspace service can publish only the exact requested file.
/// No guest can acquire the attachment store or request a capture via JSON.
pub fn provide_capture(
    session: &str,
    call_id: &str,
    path: &str,
    bytes: Vec<u8>,
    sha256: String,
) -> bool {
    if bytes.is_empty()
        || bytes.len() > 16 * 1024 * 1024
        || !capture_expected(session, call_id, path)
    {
        return false;
    }
    READ.try_with(|slot| slot.bytes.set((bytes, sha256)).is_ok())
        .unwrap_or(false)
}

async fn with_snapshot<F: std::future::Future>(file: Snapshot, call: F) -> F::Output {
    RESULT.scope(file, call).await
}

pub(crate) fn snapshot_for(sid: &str, call_id: &str) -> Option<crate::AttachmentMeta> {
    RESULT
        .try_with(|result| {
            (result.call == call_id && result.meta.session_id == sid).then(|| result.meta.clone())
        })
        .ok()
        .flatten()
}

fn mime(name: &str) -> &'static str {
    match name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("pdf") => "application/pdf",
        Some("html" | "htm") => "text/html",
        Some("csv") => "text/csv",
        Some("md" | "markdown") => "text/markdown",
        Some("txt") => "text/plain",
        Some("png") => "image/png",
        Some("jpeg" | "jpg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    }
}

impl CompositeToolHost {
    pub(super) async fn call_provider(
        &self,
        provider: &dyn ToolHost,
        call_id: &str,
        tool: &str,
        input_json: &str,
        cancel: Option<&LoopCancellation>,
    ) -> CoreResult<ToolResult> {
        let call = provider.call_with_cancel(call_id, tool, input_json, cancel);
        if tool == PRESENT_DELIVERABLE_TOOL {
            if let Some(file) = self
                .capture_delivery(provider, call_id, input_json, cancel)
                .await
            {
                return with_snapshot(file, call).await;
            }
        }
        call.await
    }

    async fn capture_delivery(
        &self,
        provider: &dyn ToolHost,
        call_id: &str,
        raw: &str,
        cancel: Option<&LoopCancellation>,
    ) -> Option<Snapshot> {
        let store = self.attachments.clone()?;
        let (requests, principal) = self.event_bus.as_ref()?;
        if call_id.trim().is_empty()
            || !self.permits("read")
            || !provider.guarantees_read_only("read")
            || provider.dispatch_provider("read") != "agistack.tools-workspace"
            || provider.dispatch_provider(PRESENT_DELIVERABLE_TOOL) != DELIVERABLES_PLUGIN_ID
            || requests
                .provider_for(
                    &tool_invoke_topic(PRESENT_DELIVERABLE_TOOL),
                    "capability:deliverables",
                )
                .as_deref()
                != Some(DELIVERABLES_PLUGIN_ID)
            || !crate::event_bridge::turn_visibility(&principal.tenant_id, &self.session_id)
                .is_public()
        {
            return None;
        }
        let args: Value = serde_json::from_str(raw).ok()?;
        let path = args["path"].as_str()?;
        let name = Path::new(path).file_name()?.to_str()?.to_owned();
        if path.trim().is_empty()
            || path.len() > 4096
            || path.contains(char::is_control)
            || args["title"].as_str()?.is_empty()
            || !args["kind"].is_string()
            || args.get("content").is_some_and(|value| !value.is_string())
        {
            return None;
        }
        let target = Arc::new(Capture {
            session: self.session_id.clone(),
            read_id: format!("{call_id}-file"),
            path: path.to_owned(),
            bytes: OnceLock::new(),
        });
        let step = ToolStep::from_definitions(vec![provider.tool_definition("read")?], &["read"])
            .with_risk("read", provider.tool_risk("read"));
        let read = ToolCallSpec {
            name: "read".into(),
            call_id: target.read_id.clone(),
            raw_arguments: json!({"path": path}).to_string(),
        };
        let result = READ
            .scope(
                target.clone(),
                self.inner_pipeline.execute_call_with_context(
                    ToolCallContext {
                        session_id: &self.session_id,
                        step: &step,
                        host: provider,
                        spill: None,
                        parent_token: None,
                        cancel,
                    },
                    &read,
                ),
            )
            .await;
        if result.is_error || cancel.is_some_and(LoopCancellation::is_cancelled) {
            return None;
        }
        let (bytes, sha256) = Arc::try_unwrap(target).ok()?.bytes.into_inner()?;
        let sid = self.session_id.clone();
        let tenant = principal.tenant_id.clone();
        let meta = tokio::task::spawn_blocking(move || {
            if let Some(existing) = store
                .list_for_session_for_tenant(&tenant, &sid)?
                .into_iter()
                .find(|a| {
                    a.session_id == sid
                        && a.filename == name
                        && a.sha256 == sha256
                        && a.mime_type == mime(&name)
                        && a.byte_size == bytes.len() as u64
                })
            {
                return Ok(existing);
            }
            store.save_bytes_for_tenant(&tenant, &sid, &name, mime(&name), &bytes)
        })
        .await
        .ok()?
        .ok()?;
        (meta.session_id == self.session_id).then(|| Snapshot {
            call: call_id.to_owned(),
            meta,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_capture_is_bound_to_one_session_call_path_and_result() {
        const FILE: &str = "report.DOCX";
        let slot = Arc::new(Capture {
            session: "s".into(),
            read_id: "call-file".into(),
            path: FILE.into(),
            ..Capture::default()
        });
        let put = |sid, id, path| provide_capture(sid, id, path, vec![1], "digest".into());
        assert!(!put("s", "call-file", FILE));
        READ.scope(slot.clone(), async {
            assert!(!put("other", "call-file", FILE));
            assert!(!put("s", "call-2", FILE));
            assert!(!put("s", "call-file", "other.docx"));
            assert!(put("s", "call-file", FILE));
            assert!(!put("s", "call-file", FILE));
        })
        .await;
        assert!(!put("s", "call-file", FILE));
        assert_eq!(
            Arc::try_unwrap(slot).unwrap().bytes.into_inner().unwrap().0,
            [1]
        );
        let file = Snapshot {
            call: "call".into(),
            meta: crate::AttachmentMeta {
                id: "attachment".into(),
                session_id: "s".into(),
                filename: FILE.into(),
                mime_type: mime(FILE).into(),
                byte_size: 1,
                sha256: "digest".into(),
                created_at_ms: 0,
            },
        };
        with_snapshot(file, async {
            assert!(snapshot_for("other", "call").is_none());
            assert!(snapshot_for("s", "call-file").is_none());
            assert_eq!(snapshot_for("s", "call").unwrap().id, "attachment");
        })
        .await;
        assert!(snapshot_for("s", "call").is_none());
    }
}
