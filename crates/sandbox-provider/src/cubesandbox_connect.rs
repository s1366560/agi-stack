//! Connect JSON envelopes for the envd server-streaming Start RPC.
//! A transport chunk can split any part of a frame or contain many frames.

use base64::Engine;
use serde::Deserialize;
use serde_json::Value;

use crate::cubesandbox_http::{
    EnvdStreamOutcome, MAX_CUBE_JSON_BYTES, MAX_TOTAL_STREAM_DRAIN_BYTES,
};
use crate::cubesandbox_parse::{push_utf8_bounded, ParsedEnvdExec};
use crate::provider::{SandboxProviderError, SandboxProviderResult};

pub(crate) const CONNECT_JSON: &str = "application/connect+json";
const END_STREAM: u8 = 2;

pub(crate) fn encode_start(body: &Value) -> SandboxProviderResult<Vec<u8>> {
    let mut frame = vec![0; 5];
    serde_json::to_writer(&mut frame, body)
        .map_err(|e| SandboxProviderError::Execution(e.to_string()))?;
    let length = u32::try_from(frame.len() - 5)
        .map_err(|_| SandboxProviderError::Execution("envd Start request too large".into()))?;
    frame[1..5].copy_from_slice(&length.to_be_bytes());
    Ok(frame)
}

#[derive(Deserialize)]
struct StartResponse {
    event: ProcessEvent,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum ProcessEvent {
    Start {
        pid: u32,
    },
    Data(Output),
    Keepalive {},
    End {
        // ProtoJSON can omit a default-valued scalar.
        #[serde(rename = "exitCode", alias = "exit_code")]
        exit_code: Option<i32>,
        exited: Option<bool>,
        error: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Output {
    Stdout(String),
    Stderr(String),
}

// Data events carry bytes, so a UTF-8 codepoint can straddle two events.
#[derive(Default)]
struct Channel {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Channel {
    fn append(&mut self, encoded: &str, limit: usize) -> Result<(), &'static str> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| "invalid envd process output")?;
        let take = limit.saturating_sub(self.bytes.len()).min(bytes.len());
        self.truncated |= take < bytes.len();
        self.bytes.extend_from_slice(&bytes[..take]);
        Ok(())
    }

    fn finish(mut self, limit: usize) -> (String, bool) {
        let mut output = String::new();
        push_utf8_bounded(
            &mut output,
            &mut self.truncated,
            &String::from_utf8_lossy(&self.bytes),
            limit,
        );
        (output, self.truncated)
    }
}

#[derive(Default)]
pub(crate) struct Decoder {
    header: [u8; 5],
    filled: usize,
    body: Vec<u8>,
    stream_ended: bool,
    observed_pid: Option<u32>,
    stdout: Channel,
    stderr: Channel,
    exit_code: Option<i32>,
    drained: usize,
}

impl Decoder {
    pub(crate) fn push(&mut self, mut input: &[u8], limit: usize) -> Result<(), &'static str> {
        self.drained = self.drained.saturating_add(input.len());
        if self.drained > MAX_TOTAL_STREAM_DRAIN_BYTES {
            return Err("envd Connect response exceeds drain limit");
        }
        while !input.is_empty() {
            if self.stream_ended {
                return Err("envd trailing bytes after EndStream");
            }
            if self.filled < 5 {
                let take = (5 - self.filled).min(input.len());
                self.header[self.filled..self.filled + take].copy_from_slice(&input[..take]);
                self.filled += take;
                input = &input[take..];
                if self.filled < 5 {
                    break;
                }
            }
            let [flags, a, b, c, d] = self.header;
            // Start never negotiates compressed messages.
            if !matches!(flags, 0 | END_STREAM) {
                return Err("unsupported envd Connect flags");
            }
            let len = u32::from_be_bytes([a, b, c, d]) as usize;
            if !(1..=MAX_CUBE_JSON_BYTES).contains(&len) {
                return Err("invalid envd Connect frame length");
            }
            let take = (len - self.body.len()).min(input.len());
            self.body.extend_from_slice(&input[..take]);
            input = &input[take..];
            if self.body.len() == len {
                self.consume(flags, limit)?;
                self.filled = 0;
                self.body.clear();
            }
        }
        Ok(())
    }

    fn consume(&mut self, flags: u8, limit: usize) -> Result<(), &'static str> {
        if flags == END_STREAM {
            let trailer: serde_json::Map<String, Value> =
                serde_json::from_slice(&self.body).map_err(|_| "invalid envd EndStream")?;
            if trailer.get("error").is_some_and(|error| !error.is_null()) {
                return Err("envd Start RPC returned an EndStream error");
            }
            self.stream_ended = true;
            return Ok(());
        }
        if self.exit_code.is_some() {
            return Err("unexpected envd event after process end");
        }
        let resp: StartResponse =
            serde_json::from_slice(&self.body).map_err(|_| "invalid envd Start event")?;
        match resp.event {
            ProcessEvent::Start { pid } => {
                if pid == 0 || self.observed_pid.is_some() {
                    return Err("invalid envd start PID");
                }
                self.observed_pid = Some(pid);
            }
            ProcessEvent::Keepalive {} => {}
            _ if self.observed_pid.is_none() => return Err("missing envd process start"),
            ProcessEvent::Data(Output::Stdout(data)) => self.stdout.append(&data, limit)?,
            ProcessEvent::Data(Output::Stderr(data)) => self.stderr.append(&data, limit)?,
            ProcessEvent::End {
                exit_code,
                exited,
                error,
            } => {
                let code = match (exit_code, exited) {
                    (Some(code), _) => code,
                    (None, Some(true)) => 0,
                    _ => return Err("missing envd process exit status"),
                };
                if code == 0 && (exited == Some(false) || error.is_some_and(|msg| !msg.is_empty()))
                {
                    return Err("envd process ended with an error");
                }
                self.exit_code = Some(code);
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self, limit: usize) -> Result<ParsedEnvdExec, &'static str> {
        if self.filled != 0 || !self.stream_ended {
            return Err("incomplete envd Connect response");
        }
        let (stdout, stdout_truncated) = self.stdout.finish(limit);
        let (stderr, stderr_truncated) = self.stderr.finish(limit);
        Ok(ParsedEnvdExec {
            exit_code: self.exit_code.ok_or("missing envd process end")?,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
        })
    }
}

pub(crate) async fn read_stream(
    mut resp: reqwest::Response,
    deadline: tokio::time::Instant,
    limit: usize,
) -> EnvdStreamOutcome {
    let mut decoder = Decoder::default();
    loop {
        match tokio::time::timeout_at(deadline, resp.chunk()).await {
            Err(_) => {
                return EnvdStreamOutcome::TimedOut {
                    observed_pid: decoder.observed_pid,
                }
            }
            // A command may already have run. Do not classify protocol failures as a
            // provider outage that would trigger re-execution on a fallback backend.
            Ok(Err(_)) => {
                return EnvdStreamOutcome::Execution("envd Connect stream interrupted".into())
            }
            Ok(Ok(Some(chunk))) => {
                if let Err(msg) = decoder.push(&chunk, limit) {
                    return EnvdStreamOutcome::Execution(msg.into());
                }
            }
            Ok(Ok(None)) => {
                return match decoder.finish(limit) {
                    Ok(out) => EnvdStreamOutcome::Completed(out),
                    Err(msg) => EnvdStreamOutcome::Execution(msg.into()),
                }
            }
        }
    }
}
