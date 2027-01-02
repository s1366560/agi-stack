//! ACP v1 state, serialized only to the live channel's private checkpoint.
use super::*;
use crate::policy::dispatch;
use std::collections::BTreeSet;

pub(super) enum Step {
    Send(Value),
    Prompt(Value),
    Ask,
    Progress,
    Done(Value),
    Skip,
}

#[derive(Serialize, Deserialize)]
enum Pending {
    Permission { id: Value, options: Value },
    Typed { call: String, question: bool },
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Client {
    expected: u32,
    cwd: String,
    message: String,
    session: String,
    agistack: bool,
    cursor: bool,
    answer: String,
    progress: Value,
    pending: Option<Pending>,
    requests: BTreeSet<String>,
    calls: BTreeMap<String, String>,
    outstanding: BTreeSet<u32>,
    paused: bool,
}

fn invalid() -> PluginError {
    error("invalid ACP frame")
}

impl Client {
    pub fn new(cwd: String, message: String) -> Self {
        Self {
            cwd,
            message,
            progress: update("running", ""),
            ..Self::default()
        }
    }
    pub fn session_digest(&self) -> String {
        hash(&self.session)
    }
    pub fn matches(&self, row: &Record) -> bool {
        (if self.session.is_empty() {
            row.session_digest.is_none()
        } else {
            row.session_digest == Some(self.session_digest())
        }) && self.progress["approval_id"].as_str() == row.approval_id.as_deref()
    }
    pub fn first(&self) -> bool {
        self.expected == 0
    }
    pub fn waiting(&self) -> bool {
        self.pending.is_some()
    }
    pub fn current(&self) -> Value {
        self.progress.clone()
    }

    pub fn initialize(&mut self) -> Value {
        self.expected = 1;
        json!({"id":1,"method":"initialize","params":{
            "protocolVersion":1,"clientCapabilities":{},
            "clientInfo":{"name":"agistack-bot","version":env!("CARGO_PKG_VERSION")}
        }})
    }
    pub fn cancel(&mut self) -> Vec<Value> {
        let mut frames = vec![];
        if let Some(Pending::Permission { id, .. }) = self.pending.take() {
            frames.push(json!({"id":id,"result":{"outcome":{"outcome":"cancelled"}}}));
        }
        frames.push(json!({"method":"session/cancel","params":{"sessionId":self.session}}));
        frames
    }

    pub fn receive(&mut self, frame: Value, launch: &str) -> Result<Step, PluginError> {
        if frame["jsonrpc"] != "2.0" {
            return Err(invalid());
        }
        let params = &frame["params"];
        if let Some(method) = frame.get("method") {
            if frame.get("result").is_some() || frame.get("error").is_some() {
                return Err(invalid());
            }
            let session_ok = !self.session.is_empty() && params["sessionId"] == self.session;
            let method = method.as_str().ok_or_else(invalid)?;
            return match method {
                "session/update" if session_ok && frame["id"].is_null() => {
                    self.note(&params["update"], launch)
                }
                _ if self.waiting() => Err(invalid()),
                "session/request_permission" if session_ok => self.permission(&frame, launch),
                "session/update" | "session/request_permission" => Err(invalid()),
                _ if !frame["id"].is_null() => Ok(Step::Send(
                    json!({"id":frame["id"],"error":{"code":-32601,"message":"Unsupported client method"}}),
                )),
                _ => Ok(Step::Skip),
            };
        }
        if frame["id"] == self.expected
            && frame.get("result").is_none()
            && frame["error"]["code"] == -32000
        {
            return Ok(Step::Done(update("failed","ACP authentication required. Sign in to the configured agent on the host before retrying.")));
        }
        let result = &frame["result"];
        if frame.get("error").is_some() || !result.is_object() {
            return Err(invalid());
        }
        // A live waiter's empty turn-zero acknowledgement is separate from
        // the session/prompt response. It is not a terminal receipt.
        if self.agistack
            && result["turn"] == 0
            && result["stopReason"] == "completed"
            && result["text"].is_null()
            && frame["id"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .is_some_and(|id| self.outstanding.remove(&id))
        {
            return Ok(Step::Skip);
        }
        if frame["id"] != self.expected {
            return Err(invalid());
        }
        match self.expected {
            1 => {
                if result["protocolVersion"] != 1 {
                    return Ok(Step::Done(update(
                        "failed",
                        "Unsupported ACP protocol version",
                    )));
                }
                self.agistack = result["agentInfo"]["name"] == "agistack-host";
                self.cursor = result["authMethods"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|m| m["id"] == "cursor_login"));
                self.expected = 2;
                Ok(Step::Send(
                    json!({"id":2,"method":"session/new","params":{"cwd":self.cwd,"mcpServers":[]}}),
                ))
            }
            2 => {
                self.session = result["sessionId"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 1024)
                    .ok_or_else(invalid)?
                    .to_owned();
                self.expected = 3;
                let prompt = dispatch("acp.prompt", json!(self.message)).ok_or_else(invalid)?;
                self.message.clear();
                Ok(Step::Prompt(
                    json!({"id":3,"method":"session/prompt","params":{
                        "sessionId":self.session,"prompt":[{"type":"text","text":prompt}]
                    }}),
                ))
            }
            _ => self.response(result),
        }
    }

    fn response(&mut self, result: &Value) -> Result<Step, PluginError> {
        let awaiting = matches!(
            result["stopReason"].as_str(),
            Some("awaiting_human" | "awaitinghuman")
        );
        if self.agistack && awaiting && result["pauseCode"].is_null() {
            if matches!(self.pending, Some(Pending::Typed { .. })) && !self.paused {
                self.paused = true;
                return Ok(Step::Skip);
            }
            if self.outstanding.len() == 1 {
                self.promote()?;
                return Ok(Step::Skip);
            }
        }
        if self.waiting() {
            return Err(invalid());
        }
        let value = match result["stopReason"].as_str() {
            Some("awaiting_human" | "awaitinghuman") => missing_approval(),
            Some("end_turn" | "completed") => {
                let text = result["text"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&self.answer);
                dispatch("acp.result", json!({"cursor":self.cursor,"text":text}))
                    .ok_or_else(invalid)?
            }
            Some("cancelled" | "aborted") => update("cancelled", "Agent cancelled the turn"),
            Some("max_tokens" | "max_turn_requests" | "refusal" | "error" | "maxsteps") => {
                update("failed", "ACP agent stopped without completing the request")
            }
            _ => return Err(invalid()),
        };
        Ok(Step::Done(value))
    }

    fn note(&mut self, note: &Value, launch: &str) -> Result<Step, PluginError> {
        match note["sessionUpdate"].as_str() {
            Some("agent_message_chunk") if note["content"]["type"] == "text" => {
                let delta = note["content"]["text"].as_str().ok_or_else(invalid)?;
                if self.answer.len() + delta.len() > MAX_BYTES {
                    return Err(invalid());
                }
                self.answer.push_str(delta);
                if self.waiting()
                    || dispatch(
                        "acp.progress",
                        json!({"cursor":self.cursor,"text":self.answer}),
                    ) != Some(json!(true))
                {
                    return Ok(Step::Skip);
                }
                self.progress = update("running", &self.answer);
                Ok(Step::Progress)
            }
            Some("tool_call" | "tool_call_update") if !self.waiting() => {
                let title = note["title"].as_str().unwrap_or("Agent tool activity");
                if title.len() > MAX_BYTES {
                    return Err(invalid());
                }
                self.progress = update("running", title);
                Ok(Step::Progress)
            }
            Some("approval_required") if self.agistack => {
                let call = note["callId"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && s.len() <= 1024)
                    .ok_or_else(invalid)?;
                let digest = hash(note.to_string());
                if let Some(old) = self.calls.get(call) {
                    return if old == &digest {
                        Ok(Step::Skip)
                    } else {
                        Err(invalid())
                    };
                }
                if self.calls.len() >= 253 || self.waiting() {
                    return Err(invalid());
                }
                let question = question(&note["kind"], &note["toolName"]).ok_or_else(invalid)?;
                self.calls.insert(call.into(), digest);
                let details = format!(
                    "{}\n{}",
                    note["toolName"].as_str().ok_or_else(invalid)?,
                    note["reason"].as_str().unwrap_or_default()
                );
                let pending = Pending::Typed {
                    call: call.into(),
                    question,
                };
                self.ask(launch, note, pending, details, question)
            }
            _ => Ok(Step::Skip),
        }
    }

    fn permission(&mut self, frame: &Value, launch: &str) -> Result<Step, PluginError> {
        let id = &frame["id"];
        if !(id.is_number()
            || id
                .as_str()
                .is_some_and(|s| !s.is_empty() && s.len() <= 1024))
            || self.requests.len() >= 253
            || !self.requests.insert(id.to_string())
        {
            return Err(invalid());
        }
        let tool = &frame["params"]["toolCall"];
        let title = tool["title"].as_str().unwrap_or("Agent permission");
        let details = if tool["rawInput"].is_null() {
            title.to_owned()
        } else {
            format!("{title}\n{}", tool["rawInput"])
        };
        let options = &frame["params"]["options"];
        if !options.is_array() {
            return Err(invalid());
        }
        let pending = Pending::Permission {
            id: id.clone(),
            options: options.clone(),
        };
        self.ask(launch, frame, pending, details, false)
    }

    fn ask(
        &mut self,
        launch: &str,
        frame: &Value,
        pending: Pending,
        details: String,
        question: bool,
    ) -> Result<Step, PluginError> {
        if details.len() > MAX_BYTES {
            return Err(invalid());
        }
        let id = identifier(json!([launch, hash(frame.to_string())]));
        self.progress = approval(&id, &details, question);
        self.pending = Some(pending);
        Ok(Step::Ask)
    }

    fn promote(&mut self) -> Result<(), PluginError> {
        // Older suspended peers use the resolution request for the rest of
        // the turn, while current peers keep the original prompt in flight.
        if self.outstanding.len() != 1 {
            return Err(invalid());
        }
        self.expected = self.outstanding.pop_first().ok_or_else(invalid)?;
        self.paused = false;
        self.answer.clear();
        Ok(())
    }

    pub fn decide(&mut self, req: &Request) -> Reply {
        let approved = req.approved.ok_or_else(invalid)?;
        let answer = req.answer.as_deref().unwrap_or_default();
        let frame = match self.pending.take().ok_or_else(invalid)? {
            Pending::Permission { id, options } => {
                let choice = dispatch(
                    "acp.permission",
                    json!({"options":options,"approved":approved}),
                )
                .ok_or_else(invalid)?;
                let outcome = if let Some(option) = choice.as_str() {
                    json!({"outcome":"selected","optionId":option})
                } else {
                    json!({"outcome":"cancelled"})
                };
                json!({"id":id,"result":{"outcome":outcome}})
            }
            Pending::Typed { call, question } => {
                let action=dispatch("acp.resolve",json!({"approved":approved,"question":question,"answered":!answer.trim().is_empty()})).ok_or_else(invalid)?;
                if action != approval_action(approved, question, answer) {
                    return Err(invalid());
                }
                let id = 3 + self.calls.len() as u32;
                self.outstanding.insert(id);
                if self.paused {
                    self.promote()?;
                }
                json!({"id":id,"method":"session/resolve_approval","params":{
                    "sessionId":self.session,"callId":call,"text":answer,"decision":action
                }})
            }
        };
        self.progress = update("running", "");
        Ok(frame)
    }
}
