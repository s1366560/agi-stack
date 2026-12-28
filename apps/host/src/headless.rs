//! Headless CLI execution loop (`agistack-host --profile headless`) over `HostEventBus`.

use agistack_harness::acp_bus::ensure_agent_runtime_active;
use agistack_harness::event_contracts::TOPIC_AGENT_CMD_SEND;
use agistack_runtime::{EventEnvelope, HostKernel, PrincipalContext};
use serde_json::{json, Value};
use std::io::{IsTerminal, Write};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader, Lines};

use crate::cli::HostCli;

fn write_reply(reply: &Value, single: bool, mut output: impl Write) -> std::io::Result<()> {
    let reason = reply["reason"].as_str().unwrap_or_default();
    let session = reply["session_id"].as_str().unwrap_or("unknown");
    let turn = reply["turn"].as_u64().unwrap_or_default();
    if matches!(
        reason,
        "awaiting_human" | "awaiting_user" | "loop_paused" | "supervisor_unavailable"
    ) {
        // A pending response can contain unreviewed tool arguments or user input.
        return Err(std::io::Error::other(format!(
            "Session {session:?}, turn {turn} is paused ({reason}). Open this session to review the pending request before continuing."
        )));
    }
    if single {
        writeln!(output, "{reply}")?;
    } else if let Some(text) = reply.get("final_text").and_then(Value::as_str) {
        writeln!(output, "{text}")?;
    }
    if matches!(
        reason,
        "error" | "aborted" | "refusal" | "max_steps" | "failed" | "cancelled"
    ) {
        return Err(std::io::Error::other(format!(
            "Session {session:?}, turn {turn} did not complete ({reason})."
        )));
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
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        write_reply(&resp, true, std::io::stdout().lock())?;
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
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        write_reply(&resp, false, std::io::stdout().lock())?;
    }
    Ok(())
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
    fn successful_and_nonterminal_replies_keep_the_original_output_format() {
        for reason in ["completed", "accepted", "custom"] {
            let reply = json!({"reason": reason, "final_text": "ok"});
            let mut output = Vec::new();
            write_reply(&reply, true, &mut output).unwrap();
            assert_eq!(output, format!("{reply}\n").as_bytes());
            output.clear();
            write_reply(&reply, false, &mut output).unwrap();
            assert_eq!(output, b"ok\n");
        }
    }
}
