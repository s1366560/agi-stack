use crate::agent::session::{
    ContentBlock, MessageSource, SessionEventPayload as Event, SessionLog, SurfaceOp, ToolCallSpec,
};
use crate::agent::tool_pipeline::{ToolExecutionPipeline, ToolStep};
use crate::agent::types::MediaAttachment;
use crate::ports::{CoreError, CoreResult, ToolHost, ToolResult};
use crate::tool_definition::ToolDefinition;
use async_trait::async_trait;
use serde_json::{json, Value};

struct Desktop(&'static str);

#[async_trait]
impl ToolHost for Desktop {
    fn list_tools(&self) -> Vec<String> {
        vec!["cua".into(), "cua_run_code".into(), "unrelated".into()]
    }

    fn screenshot_history_provider(&self, name: &str) -> Option<String> {
        (name != "unrelated").then(|| self.0.into())
    }

    async fn call(&self, _: &str, _: &str) -> CoreResult<String> {
        unreachable!()
    }

    async fn call_with_content(&self, _: &str, args: &str) -> CoreResult<ToolResult> {
        let args: Value = serde_json::from_str(args).unwrap();
        if args["fail"] == true {
            return Err(CoreError::ToolRejected("denied".into()));
        }
        let mut result = ToolResult::text("read back");
        for id in args["images"].as_array().into_iter().flatten() {
            result.media.push(MediaAttachment {
                artifact_path: id.as_str().unwrap().into(),
                mime_type: "image/jpeg".into(),
            });
        }
        Ok(result)
    }
}

fn call(log: &mut SessionLog, step: u32, owner: &'static str, name: &str, args: Value) {
    let schema = if name == "cua_run_code" {
        json!({"properties":{"screenshotHistory":{"type":"object"}}})
    } else {
        json!({})
    };
    let tools = ToolStep::from_definitions(vec![ToolDefinition::new(name, "", schema)], &[]);
    let call = ToolCallSpec {
        call_id: "reused".into(),
        name: name.into(),
        raw_arguments: args.to_string(),
    };
    let result = futures::executor::block_on(ToolExecutionPipeline::default().execute_call(
        log.id(),
        &call,
        &tools,
        &Desktop(owner),
        None,
        None,
    ));
    log.append(
        Event::ToolResult {
            turn: 1,
            step,
            call_id: result.call_id,
            is_error: result.is_error,
            content: result.content,
            error: result.error,
            meta: result.meta,
        },
        0,
        Some(SurfaceOp::Append),
        vec![],
        "g",
        false,
    )
    .unwrap();
}

fn images(log: &mut SessionLog) -> Vec<String> {
    log.derive_messages()
        .into_iter()
        .flat_map(|m| m.content)
        .filter_map(|b| match b {
            ContentBlock::ImageRef { media_id, .. } => Some(media_id),
            _ => None,
        })
        .collect()
}

#[test]
fn screenshot_history_scopes_release_to_prior_successful_desktop_results() {
    let mut log = SessionLog::new("s");
    log.append(
        Event::UserMessage {
            message_id: "upload".into(),
            source: MessageSource::User,
            content: vec![ContentBlock::ImageRef {
                media_id: "a".into(),
                mime_type: "image/jpeg".into(),
                offloaded: false,
            }],
        },
        0,
        Some(SurfaceOp::Append),
        vec![],
        "g",
        false,
    )
    .unwrap();
    let release = json!({"screenshotHistory":{"release":["a","future"]}});
    let restore = json!({"screenshotHistory":{"restore":["a","missing"]}});
    call(&mut log, 1, "desktop", "cua", json!({"images":["a","b"]}));
    call(&mut log, 1, "desktop", "unrelated", json!({"images":["a"]}));
    let original = log.derive_messages();
    let mut failed = release.clone();
    failed["fail"] = json!(true);
    call(&mut log, 2, "desktop", "cua_run_code", failed);
    call(&mut log, 3, "other", "cua_run_code", release.clone());
    call(&mut log, 4, "desktop", "cua", release.clone());
    assert_eq!(images(&mut log), ["a", "a", "b", "a"]);
    call(
        &mut log,
        5,
        "desktop",
        "cua_run_code",
        json!({"images":["a"]}),
    );
    call(&mut log, 5, "desktop", "cua_run_code", release.clone());
    call(
        &mut log,
        6,
        "desktop",
        "cua_run_code",
        json!({"images":["future"]}),
    );
    assert_eq!(images(&mut log), ["a", "b", "a", "a", "future"]);
    assert_eq!(log.derive_messages()[1].content[0], original[1].content[0]);
    assert_eq!(
        log.events()[1].payload.content_blocks(),
        original[1].content
    );
    let mut replay = SessionLog::from_events("s", log.events().to_vec(), 0).unwrap();
    assert_eq!(replay.derive_messages(), log.derive_messages());
    let mut fork = log.fork("child", None, 0).unwrap();
    call(&mut fork, 7, "desktop", "cua_run_code", restore.clone());
    assert_eq!(images(&mut fork), images(&mut log));
    call(&mut log, 7, "desktop", "cua_run_code", restore);
    assert_eq!(images(&mut log), ["a", "a", "b", "a", "a", "future"]);
}

#[test]
fn screenshot_history_restore_cannot_reverse_compaction_or_create_media() {
    let mut log = SessionLog::new("s");
    call(
        &mut log,
        1,
        "desktop",
        "cua_run_code",
        json!({"images":["a","b"]}),
    );
    call(
        &mut log,
        2,
        "desktop",
        "cua_run_code",
        json!({"screenshotHistory":{"release":["a","b"]}}),
    );
    assert!(images(&mut log).is_empty());
    log.append(
        Event::ImageOffload {
            target_seq: 0,
            image_indexes: vec![0],
        },
        0,
        None,
        vec![0],
        "g",
        false,
    )
    .unwrap();
    call(
        &mut log,
        3,
        "desktop",
        "cua_run_code",
        json!({"screenshotHistory":{"restore":["a","b","forged"]}}),
    );
    assert_eq!(images(&mut log), ["b"]);
}

#[test]
fn screenshot_history_preserves_decisions_when_text_is_replaced() {
    let mut log = SessionLog::new("s");
    call(&mut log, 1, "desktop", "cua", json!({"images":["a"]}));
    call(
        &mut log,
        2,
        "desktop",
        "cua_run_code",
        json!({"screenshotHistory":{"release":["a"]}}),
    );
    let replace = |log: &mut SessionLog, seq| {
        log.append(
            log.event(seq).unwrap().payload.clone(),
            0,
            Some(SurfaceOp::Replace {
                start_seq: seq,
                end_seq: seq,
                shadowed_seqs: vec![seq],
            }),
            vec![seq],
            "g",
            false,
        )
        .unwrap();
    };
    replace(&mut log, 0);
    assert!(images(&mut log).is_empty());
    call(
        &mut log,
        3,
        "desktop",
        "cua_run_code",
        json!({"screenshotHistory":{"restore":["a"]}}),
    );
    replace(&mut log, 1);
    assert_eq!(images(&mut log), ["a"]);
}
