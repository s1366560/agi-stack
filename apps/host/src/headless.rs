//! Headless CLI execution loop (`agistack-host --profile headless`) over `HostEventBus`.

use agistack_harness::acp_bus::ensure_agent_runtime_active;
use agistack_harness::event_contracts::TOPIC_AGENT_CMD_SEND;
use agistack_runtime::{EventEnvelope, HostKernel, PrincipalContext};
use serde_json::{json, Value};
use std::io::{IsTerminal, Write};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader, Lines};

use crate::cli::{CliDiagnostic, HostCli};

fn write_reply(reply: &Value, single: bool, mut output: impl Write) -> std::io::Result<()> {
    let reason = reply["reason"].as_str().unwrap_or_default();
    let session = reply["session_id"].as_str().unwrap_or("unknown");
    let turn = reply["turn"].as_u64().unwrap_or_default();
    let pause = reply["pause_code"].as_str().unwrap_or_default();
    if matches!(
        reason,
        "awaiting_human" | "awaiting_user" | "loop_paused" | "supervisor_unavailable"
    ) || matches!(pause, "SUPERVISOR_UNAVAILABLE" | "LOOP_PAUSED")
    {
        // A pending response can contain unreviewed tool arguments or user input.
        let next = match (reason, pause) {
            ("supervisor_unavailable", _) | (_, "SUPERVISOR_UNAVAILABLE") =>
                "Check supervisor availability before continuing this session.",
            ("loop_paused", _) | (_, "LOOP_PAUSED") =>
                "Review the paused loop and its latest activity before continuing this session.",
            _ => "Review the pending request in this session. In ACP use session/load, then session/resolve_approval with the matching callId and your decision.",
        };
        return Err(std::io::Error::other(format!(
            "Session {session:?}, turn {turn} is paused. {next} Do not resubmit the prompt."
        )));
    }
    if single {
        writeln!(output, "{reply}")?;
    }
    let state = match reason {
        "completed" => None,
        "error" | "aborted" | "refusal" | "max_steps" | "failed" | "cancelled" => {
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

    if let Some(prompt) = &cli.prompt {
        let resp = kernel
            .events()
            .request(EventEnvelope::new(
                TOPIC_AGENT_CMD_SEND,
                "host.headless",
                &principal,
                json!({
                    "session_id": cli.session_id,
                    "message": prompt,
                    "preset_id": cli.preset,
                    "attachment_ids": [],
                }),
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
                json!({
                    "session_id": cli.session_id,
                    "message": line,
                    "preset_id": cli.preset,
                    "attachment_ids": [],
                }),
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
        for reason in [
            "awaiting_human",
            "awaiting_user",
            "loop_paused",
            "supervisor_unavailable",
        ] {
            let reply = json!({"reason": reason, "session_id": "job-a", "turn": 19,
                "raw_arguments": "sensitive example", "final_text": "sensitive summary"});
            for single in [true, false] {
                let mut output = Vec::new();
                let message = write_reply(&reply, single, &mut output)
                    .unwrap_err()
                    .to_string();
                assert!(message.contains("job-a") && message.contains("turn 19"));
                assert!(!message.contains("sensitive"));
                assert!(output.is_empty());
            }
        }
    }

    #[test]
    fn terminal_failures_stop_the_batch_and_preserve_single_turn_json() {
        for reason in ["error", "aborted", "refusal", "max_steps"] {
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

    #[test]
    fn supervisor_and_approval_pauses_offer_different_recovery_steps() {
        for (code, hint) in [
            ("SUPERVISOR_UNAVAILABLE", "supervisor"),
            ("LOOP_PAUSED", "paused loop"),
            ("", "session/resolve_approval"),
        ] {
            let mut output = Vec::new();
            let reply = json!({"reason":"awaiting_human","session_id":"job-a","turn":3,"pause_code":code,"final_text":"private-fixture"});
            let msg = write_reply(&reply, true, &mut output)
                .unwrap_err()
                .to_string();
            assert!(
                msg.contains(hint) && msg.contains("job-a") && !msg.contains("private-fixture")
            );
            assert!(output.is_empty());
        }
    }
}
