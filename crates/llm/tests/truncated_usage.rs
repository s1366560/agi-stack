//! No credentials or remote calls. Feed the actual wire events into each adapter.
use agistack_core::agent::session::CompactStreamFrame;
use agistack_core::ports::CoreError;
use agistack_llm::{
    AnthropicStreamAccumulator, OpenAiResponsesAccumulator, OpenAiStreamAccumulator,
};
use serde_json::json;
use std::sync::Mutex;

fn assert_limited(error: CoreError, frames: Mutex<Vec<CompactStreamFrame>>) {
    let CoreError::OutputLimit(usage) = error else {
        panic!("{error}")
    };
    assert_eq!(usage.completion_tokens, 8192);
    assert!(frames
        .into_inner()
        .unwrap()
        .iter()
        .any(|frame| matches!(frame, CompactStreamFrame::ToolCallDelta { .. })));
}

#[test]
fn chat_length_rejects_complete_and_cut_off_calls_and_retains_trailing_usage() {
    for args in ["{\"file\":", "{\"file\":\"a\"}"] {
        let mut acc = OpenAiStreamAccumulator::default();
        let seen = Mutex::new(vec![]);
        let emit = |f| seen.lock().unwrap().push(f);
        acc.apply_chunk(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"write","arguments":args}}]},"finish_reason":"length"}]}), &emit).unwrap();
        acc.apply_chunk(
            &json!({"choices":[],"usage":{"completion_tokens":8192}}),
            &emit,
        )
        .unwrap();
        assert_limited(acc.finalize("chat", "fixture").unwrap_err(), seen);
    }
}

#[test]
fn responses_incomplete_retains_usage_without_dispatchable_calls() {
    let mut acc = OpenAiResponsesAccumulator::default();
    let seen = Mutex::new(vec![]);
    let emit = |f| seen.lock().unwrap().push(f);
    for line in [
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc","call_id":"a","name":"write","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"fc","output_index":1,"delta":"{\"file\":"}),
        json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"output_tokens":8192}}}),
    ] {
        acc.apply_event(line["type"].as_str(), &line, &emit)
            .unwrap();
    }
    assert_limited(acc.finalize("responses", "fixture").unwrap_err(), seen);
}

#[test]
fn messages_max_tokens_retains_usage_without_dispatchable_calls() {
    let mut acc = AnthropicStreamAccumulator::default();
    let seen = Mutex::new(vec![]);
    let emit = |f| seen.lock().unwrap().push(f);
    for line in [
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"write","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"file\":"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":8192}}),
        json!({"type":"message_stop"}),
    ] {
        acc.apply_event(line["type"].as_str(), &line, &emit)
            .unwrap();
    }
    assert_limited(acc.finalize("messages", "fixture").unwrap_err(), seen);
}
