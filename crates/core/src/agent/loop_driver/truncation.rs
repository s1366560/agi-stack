//! A length stop is authoritative even if the prefix parses as valid JSON.
//! The model may propose one smaller action or stop. Never dispatch a prefix.
use super::{model::RUNTIME, turn_context::ARGUMENT_BYTES, ModelStepOutput};
use crate::agent::session::{
    CompactStreamFrame, ContentBlock, EpochHeader, SessionEventPayload as Event, SessionLog,
    StopReason,
};
use crate::ports::{CoreError, CoreResult};
use crate::tool_definition::ToolDefinition;

#[derive(Default)]
pub(super) struct Truncation {
    pub(super) tool_frame: bool,
    bytes: usize,
    pub(super) usage: Option<crate::agent::session::TokenUsage>,
}

impl Truncation {
    pub(super) fn from_frames(frames: &[CompactStreamFrame]) -> Self {
        let mut stats = Self::default();
        for frame in frames {
            if let CompactStreamFrame::ToolCallDelta { delta, .. } = frame {
                stats.tool_frame = true;
                stats.bytes = stats.bytes.saturating_add(delta.len());
            }
        }
        stats
    }
    fn include_output(&mut self, out: &ModelStepOutput) {
        if !self.tool_frame {
            let fallback = Self::from_frames(&out.stream);
            self.tool_frame = fallback.tool_frame || !out.tool_calls.is_empty();
            self.bytes = fallback.bytes.max(
                out.tool_calls
                    .iter()
                    .map(|call| call.raw_arguments.len())
                    .sum(),
            );
        }
    }

    pub(super) fn record(
        &self,
        session: &mut SessionLog,
        header: &EpochHeader,
        position: (u32, u32),
        code: &str,
        now: u64,
        digest: &str,
    ) -> CoreResult<()> {
        let (turn, step) = position;
        let last_success = session
            .iter_events()
            .rev()
            .take_while(|e| !matches!(e.payload, Event::TurnStart { .. }))
            .find_map(|e| match e.payload {
                Event::ToolResult {
                    turn: t,
                    step,
                    is_error: false,
                    ..
                } if t == turn => Some(serde_json::json!({"step":step, "seq":e.seq})),
                _ => None,
            });
        session.append(
            Event::PluginCustom {
                plugin_id: RUNTIME.into(),
                event_type: "model.truncation.v1".into(),
                payload: serde_json::json!({
                    "turn":turn,"step":step,"code":code,"max_tokens":header.max_tokens,
                    "last_tool_return_without_error":last_success,
                    "tool_frame":self.tool_frame,"argument_bytes":self.bytes,"usage":self.usage,
                }),
            },
            now,
            None,
            vec![],
            digest,
            false,
        )?;
        Ok(())
    }

    pub(super) fn validate(
        &mut self,
        result: CoreResult<ModelStepOutput>,
        frames: &mut Vec<CompactStreamFrame>,
        recovery_tools: Option<&[ToolDefinition]>,
    ) -> CoreResult<ModelStepOutput> {
        let mut output = match result {
            Err(CoreError::OutputLimit(usage)) => {
                self.usage = Some(usage);
                return Err(CoreError::Llm("OUTPUT_LIMIT: incomplete generation".into()));
            }
            other => other?,
        };
        if output.stop_reason == Some(StopReason::MaxTokens) {
            self.usage = output.usage.clone();
            self.include_output(&output);
            if frames.is_empty() {
                *frames = output.stream.clone();
            }
            if self.tool_frame
                || !output
                    .content
                    .iter()
                    .any(|b| matches!(b,ContentBlock::Text{text} if !text.trim().is_empty()))
            {
                return Err(CoreError::Llm("OUTPUT_LIMIT: incomplete generation".into()));
            }
            output
                .content
                .retain(|b| matches!(b, ContentBlock::Text { .. }));
            output
                .stream
                .retain(|f| matches!(f, CompactStreamFrame::TextDelta { .. }));
            return Ok(output);
        }

        if let Some(tools) = recovery_tools {
            if output.tool_calls.len() > 1
                || output.tool_calls.iter().any(|call| {
                    call.raw_arguments.len() > ARGUMENT_BYTES
                        || call.call_id.trim().is_empty()
                        || !tools.iter().any(|t| t.name == call.name)
                        || !matches!(
                            serde_json::from_str::<serde_json::Value>(&call.raw_arguments),
                            Ok(serde_json::Value::Object(_))
                        )
                })
            {
                self.usage = output.usage.clone();
                self.include_output(&output);
                return Err(CoreError::Llm(
                    "INCOMPLETE_TOOL_CALL: outside recovery bounds".into(),
                ));
            }
        }
        Ok(output)
    }
}
