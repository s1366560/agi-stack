//! Headless CLI execution loop (`agistack-host --profile headless`) over `HostEventBus`.

use agistack_harness::acp_bus::ensure_agent_runtime_active;
use agistack_harness::event_contracts::TOPIC_AGENT_CMD_SEND;
use agistack_runtime::{EventEnvelope, HostKernel, PrincipalContext};
use serde_json::{json, Value};
use std::io::{IsTerminal, Write};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader, Lines};

use crate::cli::{CliDiagnostic, HostCli};

pub(crate) mod evaluation;

fn write_reply(reply: &Value, single: bool, mut output: impl Write) -> std::io::Result<()> {
    let reason = reply["reason"].as_str().unwrap_or_default();
    let session = reply["session_id"].as_str().unwrap_or("unknown");
    let turn = reply["turn"].as_u64().unwrap_or_default();
    if matches!(reason, "awaiting_human" | "awaiting_user") {
        // A pending response can contain unreviewed tool arguments or user input.
        let next = "Review the pending request in this session. In ACP use session/load, then session/resolve_approval with the matching callId and your decision.";
        return Err(std::io::Error::other(format!(
            "Session {session:?}, turn {turn} is paused ({reason}). {next} Do not resubmit the prompt."
        )));
    }
    if single {
        writeln!(output, "{reply}")?;
    }
    let state = match reason {
        "completed" => None,
        "error" | "aborted" | "refusal" | "max_steps" | "max_tokens" | "failed" | "cancelled" => {
            Some(format!("did not complete ({reason})"))
        }
        "accepted" | "queued" | "running" | "pending" => {
            Some(format!("is {reason}. Completion is pending"))
        }
        _ => Some("has no confirmed outcome".to_owned()),
    };
    if let Some(state) = state {
        return Err(std::io::Error::other(format!(
            "Session {session:?}, turn {turn} {state}. Check this session in the same workspace or use ACP session/load. Do not resubmit until you verify any changes."
        )));
    }
    if !single {
        if let Some(text) = reply.get("final_text").and_then(Value::as_str) {
            writeln!(output, "{text}")?;
        }
        for card in reply["deliverables"].as_array().into_iter().flatten() {
            writeln!(output, "{card}")?;
        }
    }
    Ok(())
}

async fn next_prompt<R: AsyncBufRead + Unpin>(
    lines: &mut Lines<R>,
) -> std::io::Result<Option<String>> {
    while let Some(line) = lines.next_line().await? {
        match line.trim() {
            "" => continue,
            "/exit" => break,
            text => return Ok(Some(text.to_owned())),
        }
    }
    Ok(None)
}

pub(crate) async fn run_headless(
    cli: &HostCli,
    kernel: &HostKernel,
) -> Result<(), Box<dyn std::error::Error>> {
    ensure_agent_runtime_active(kernel).map_err(std::io::Error::other)?;
    let principal = PrincipalContext::local_desktop();
    let request = |message: &str| -> std::io::Result<Value> {
        let mut payload = json!({
            "session_id": cli.session_id,
            "message": message,
            "preset_id": cli.preset,
            "attachment_ids": [],
        });
        evaluation::narrow(&mut payload)?;
        Ok(payload)
    };

    if let Some(prompt) = &cli.prompt {
        let resp = kernel
            .events()
            .request(EventEnvelope::new(
                TOPIC_AGENT_CMD_SEND,
                "host.headless",
                &principal,
                request(prompt)?,
            ))
            .await
            .map_err(|_| unconfirmed(&cli.session_id))?;
        write_reply(&resp, true, std::io::stdout().lock())
            .map_err(|e| CliDiagnostic(e.to_string()))?;
        return Ok(());
    }

    if std::io::stdin().is_terminal() {
        eprintln!(
            "Enter one task per line. Blank lines are ignored. Type /exit or send EOF to quit."
        );
    }
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = next_prompt(&mut lines).await? {
        let resp = kernel
            .events()
            .request(EventEnvelope::new(
                TOPIC_AGENT_CMD_SEND,
                "host.headless",
                &principal,
                request(&line)?,
            ))
            .await
            .map_err(|_| unconfirmed(&cli.session_id))?;
        write_reply(&resp, false, std::io::stdout().lock())
            .map_err(|e| CliDiagnostic(e.to_string()))?;
    }
    Ok(())
}

fn unconfirmed(session: &str) -> CliDiagnostic {
    CliDiagnostic(format!("Session {session:?} request outcome unconfirmed. Check agent access and load this session before retrying."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn batch_skips_blank_lines_until_explicit_exit_or_eof() {
        for end in ["", "\r\n  /exit  \nnever"] {
            let input = format!("\r\nfirst\n   \n\t\r\n\n second task {end}");
            let mut lines = input.as_bytes().lines();
            assert_eq!(
                next_prompt(&mut lines).await.unwrap().as_deref(),
                Some("first")
            );
            assert_eq!(
                next_prompt(&mut lines).await.unwrap().as_deref(),
                Some("second task")
            );
            assert_eq!(next_prompt(&mut lines).await.unwrap(), None);
        }
    }

    #[test]
    fn pending_turn_yields_an_actionable_error_without_echoing_tool_inputs() {
        for reason in ["awaiting_human", "awaiting_user"] {
            let reply = json!({"reason": reason, "session_id": "job-a", "turn": 19,
                "raw_arguments": "sensitive example", "final_text": "sensitive summary"});
            for single in [true, false] {
                let mut output = Vec::new();
                let message = write_reply(&reply, single, &mut output)
                    .unwrap_err()
                    .to_string();
                assert!(message.contains("job-a") && message.contains("turn 19"));
                assert!(message.contains(&format!("is paused ({reason})")));
                assert!(message.contains("session/resolve_approval"));
                assert!(!message.contains("sensitive"));
                assert!(output.is_empty());
            }
        }
    }

    #[test]
    fn interactive_deliveries_preserve_real_ids_and_escape_control_characters() {
        let card = json!({"session_id":"s","id":"deliv-42","title":"report\nsecond"});
        let response = json!({"session_id":"s", "reason":"completed", "deliverables":[card]});
        let mut output = Vec::new();
        write_reply(&response, false, &mut output).unwrap();
        assert_eq!(output, format!("{card}\n").as_bytes());
    }

    #[test]
    fn terminal_failures_stop_the_batch_and_preserve_single_turn_json() {
        for reason in ["error", "aborted", "refusal", "max_steps", "max_tokens"] {
            let reply = json!({"reason": reason, "session_id": "job-b", "turn": 2,
                "final_text": "partial response"});
            let mut output = Vec::new();
            let error = write_reply(&reply, true, &mut output)
                .unwrap_err()
                .to_string();
            assert!(error.contains(reason) && error.contains("job-b") && error.contains("turn 2"));
            assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), reply);
            assert!(write_reply(&reply, false, &mut Vec::new()).is_err());
        }
    }

    #[test]
    fn single_turn_json_stays_compatible_but_only_explicit_completion_succeeds() {
        for reason in ["completed", "accepted", "running", "custom", ""] {
            let reply = json!({"reason": reason, "final_text": "ok"});
            let mut output = Vec::new();
            let result = write_reply(&reply, true, &mut output);
            assert_eq!(result.is_ok(), reason == "completed");
            assert_eq!(output, format!("{reply}\n").as_bytes());
            output.clear();
            let result = write_reply(&reply, false, &mut output);
            if reason != "completed" {
                assert!(output.is_empty());
                let message = result.unwrap_err().to_string();
                assert!(message.contains("session/load") && message.contains("resubmit"));
                continue;
            }
            result.unwrap();
            assert_eq!(output, b"ok\n");
        }
    }
}
