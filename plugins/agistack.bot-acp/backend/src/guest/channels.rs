//! Launch once. A checkpoint is consumed under an exclusive, expiring lease.
//! Only the commitment to a session or a decision is written to the journal.
use super::protocol::{Client, Step};
use super::*;

fn access() -> Value {
    json!({"source":"agistack.bot","topic":TOPIC,"permission":"agistack.bot-acp:use"})
}
pub(super) async fn list(host: &impl BridgeHost) -> Reply {
    let endpoints = host.port(json!({"op":"list","access":access()})).await?;
    let mut targets = vec![];
    let mut descriptions = vec![];
    for ep in endpoints["endpoints"]
        .as_array()
        .ok_or_else(|| error("missing endpoint list"))?
    {
        let name = ep["name"]
            .as_str()
            .ok_or_else(|| error("missing endpoint name"))?;
        let target = format!("acp:{name}");
        if ep["available"] == true {
            targets.push(target.clone());
        }
        descriptions.push(json!({"target":target,"transport":ep["transport"],"workspace":ep["workspace"],
            "allow_network":ep["allow_network"],"binding":ep["binding"],"available":ep["available"]}));
    }
    Ok(
        json!({"status":"completed","text":"","targets":targets,"endpoints":descriptions,"selected_files_v1":true}),
    )
}

impl<H: BridgeHost> Ledger<'_, H> {
    pub(super) async fn start(&mut self, req: &Request, digest: String) -> Reply {
        let endpoints = self
            .host
            .port(json!({"op":"list","access":access()}))
            .await?;
        let workspace = match req.workspace.as_str() {
            "" => "none",
            v => v,
        };
        let endpoint = endpoints["endpoints"]
            .as_array()
            .and_then(|items| {
                items.iter().find(|ep| {
                    ep["available"] == true
                        && req.target.strip_prefix("acp:") == ep["name"].as_str()
                        && (ep["binding"] == req.binding
                            || (req.binding.is_empty() && ep["transport"] == "local_stdio"))
                        && (!req.allow_network || ep["allow_network"] == true)
                        && match workspace {
                            "none" => req.files.is_empty(),
                            "read" => matches!(ep["workspace"].as_str(), Some("changes" | "read")),
                            "changes" => ep["workspace"] == "changes",
                            _ => false,
                        }
                })
            })
            .ok_or_else(|| error("ACP endpoint unavailable, changed or denied"))?;
        let mut row = Record::reserve(req, digest, self.now, &self.sid);
        let timeout = endpoint["timeout_ms"]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or_else(|| error("missing endpoint deadline"))?
            .min(row.deadline_ms.saturating_sub(self.now) as u64);
        row.deadline_ms = self.now.saturating_add(timeout as i64);
        self.save(&row).await?;
        let opened = self
            .host
            .port(
                json!({"op":"open","access":access(),"continuation":CONTINUE,"request":{
            "name":endpoint["name"],"binding":endpoint["binding"],"workspace":workspace,
            "allow_network":req.allow_network,"files":req.files,"timeout_ms":timeout}}),
            )
            .await;
        let opened = match opened {
            Ok(v) if v["status"] == "opened" => v,
            _ => {
                return self
                    .finish(row, update("failed", "Cannot open authorized ACP sandbox"))
                    .await
            }
        };
        row.ticket = field(&opened, "handle")?;
        row.stage = "started".into();
        let channel = Channel::new(self.host, &row, &opened)?;
        if let Err(e) = self.save(&row).await {
            let _ = channel.close(false).await;
            return Err(e);
        }
        self.notify(&row, "accepted", &Value::Null).await;
        let client = Client::new(field(&opened, "cwd")?, req.message.clone());
        self.advance(row, channel, client, req).await
    }

    pub(super) async fn resume(&mut self, row: Record, req: &Request, payload: Value) -> Reply {
        if !row.ticket.is_empty() {
            let value = self
                .host
                .port(json!({"op":"resume","handle":row.ticket,"payload":payload}))
                .await?;
            match value["status"].as_str() {
                Some("forwarded") => return Ok(value["reply"].clone()),
                Some("busy") => return Ok(busy()),
                Some("local") => {
                    let channel = Channel::new(self.host, &row, &value)?;
                    let client = serde_json::from_value::<Client>(value["state"].clone())
                        .map_err(|_| error("invalid channel checkpoint"))?;
                    if !client.matches(&row) {
                        let _ = channel.close(false).await;
                        return Err(error("private ACP session binding mismatch"));
                    }
                    return self.advance(row, channel, client, req).await;
                }
                Some("missing") => (),
                _ => return Err(error("channel lookup failed")),
            }
        }
        let reserved = row.stage == "reserved";
        self.finish(row,json!({"status":"unknown","code":"orphaned","side_effects_possible":!reserved,
            "text":if reserved{"Delegated worker stopped before starting execution."}else{"External Agent stopped without a terminal receipt."}})).await
    }

    async fn advance(
        &mut self,
        mut row: Record,
        channel: Channel<'_, H>,
        mut client: Client,
        req: &Request,
    ) -> Reply {
        let result = self.drive(&mut row, &channel, &mut client, req).await;
        let mut receipt = match result {
            Ok(None) => {
                if channel.checkpoint(&client).await.is_ok() {
                    return Ok(client.current());
                }
                update("unknown", "ACP session checkpoint lost")
            }
            Ok(Some(v)) => v,
            Err(_) if row.dispatch["prompt"].is_null() => {
                update("failed", "ACP initialization failed")
            }
            Err(_) => update("unknown", "Agent disconnected or sent an invalid reply"),
        };
        let collect = row.collect && !row.stopping && receipt["status"] == "completed";
        let closed = channel.close(collect).await;
        if collect {
            match closed {
                Ok(v) if v["status"] == "closed" && v["files"].is_array() => {
                    receipt["changes"] = v["files"].clone()
                }
                _ => {
                    receipt = update(
                        "unknown",
                        "Workspace candidate changes could not be verified. No changes applied.",
                    )
                }
            }
        }
        self.finish(row, receipt).await
    }

    async fn drive(
        &mut self,
        row: &mut Record,
        channel: &Channel<'_, H>,
        client: &mut Client,
        req: &Request,
    ) -> Result<Option<Value>, PluginError> {
        if self.now >= row.deadline_ms {
            return Ok(Some(update("unknown", "ACP timed out.")));
        }
        if req.action == "cancel" {
            row.stopping = true;
            self.save(row).await?;
            if row.dispatch["prompt"].is_null() {
                return Ok(Some(update(
                    "cancelled",
                    "Cancelled before prompt delivery",
                )));
            }
            for frame in client.cancel() {
                channel.send(frame).await?;
            }
        } else if client.first() {
            channel.send(client.initialize()).await?;
        }
        // Drain an already-buffered peer reply before answering an approval.
        // A terminal result can invalidate an otherwise well-formed answer.
        let mut decide = req.action == "approve" && !row.decision_retry(req)?;
        let mut progress = false;
        for _ in 0..32 {
            let wait = if row.stopping {
                900
            } else if decide || client.waiting() {
                0
            } else {
                40
            };
            let Some(frame) = channel.read(wait).await? else {
                if row.stopping {
                    return Ok(Some(update(
                        "unknown",
                        "ACP cancellation was not confirmed.",
                    )));
                }
                if decide {
                    let frame = client.decide(req)?;
                    self.dispatch(row, channel, frame, Some(req)).await?;
                    decide = false;
                    continue;
                }
                break;
            };
            match client.receive(frame, &row.launch)? {
                Step::Send(frame) => channel.send(frame).await?,
                Step::Prompt(frame) => {
                    row.session_digest = Some(client.session_digest());
                    row.stage = "session".into();
                    self.dispatch(row, channel, frame, None).await?;
                }
                Step::Ask => {
                    if row.stopping {
                        return Err(error("permission request during cancellation"));
                    }
                    let card = client.current();
                    row.approval_id = Some(field(&card, "approval_id")?);
                    self.save(row).await?;
                    self.notify(row, "approval", &card).await;
                }
                Step::Progress => progress = true,
                Step::Done(value) => return Ok(Some(value)),
                Step::Skip => (),
            }
        }
        if row.stopping || decide {
            return Err(error("ACP response limit exceeded"));
        }
        let heartbeat = self.now.saturating_sub(row.heartbeat_ms) >= 5000;
        if heartbeat || (progress && !client.waiting()) {
            if heartbeat {
                row.heartbeat_ms = self.now;
            }
            self.save(row).await?;
            if heartbeat {
                self.notify(row, "heartbeat", &client.current()).await;
            }
            if progress && !client.waiting() {
                self.notify(row, "progress", &client.current()).await;
            }
        }
        Ok(None)
    }

    async fn dispatch(
        &mut self,
        row: &mut Record,
        channel: &Channel<'_, H>,
        frame: Value,
        decision: Option<&Request>,
    ) -> Result<(), PluginError> {
        let step = match decision {
            Some(req) => {
                let digest = Record::decision(req)?;
                let approval = row
                    .approval_id
                    .take()
                    .ok_or_else(|| error("approval not pending"))?;
                row.decisions.insert(approval, digest.clone());
                row.decision_digest = Some(digest);
                "decision"
            }
            None => "prompt",
        };
        row.dispatch[step] = json!("sending");
        self.save(row).await?;
        channel.send(frame).await?;
        row.dispatch[step] = json!("sent");
        self.save(row).await
    }
}

fn field(v: &Value, key: &str) -> Result<String, PluginError> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| error("missing live channel field"))
}

struct Channel<'a, H> {
    host: &'a H,
    handle: String,
    lease: String,
}
impl<'a, H: BridgeHost> Channel<'a, H> {
    fn new(host: &'a H, row: &Record, value: &Value) -> Result<Self, PluginError> {
        Ok(Self {
            host,
            handle: row.ticket.clone(),
            lease: field(value, "lease")?,
        })
    }
    async fn call(&self, mut request: Value) -> Reply {
        request["handle"] = json!(self.handle);
        request["lease"] = json!(self.lease);
        self.host.port(request).await
    }
    async fn read(&self, wait_ms: u64) -> Result<Option<Value>, PluginError> {
        let response = self.call(json!({"op":"read","wait_ms":wait_ms})).await?;
        match response["status"].as_str() {
            Some("pending") => Ok(None),
            Some("frame") => serde_json::from_str(&field(&response, "line")?)
                .map(Some)
                .map_err(|_| error("invalid ACP frame")),
            _ => Err(error("ACP disconnected")),
        }
    }
    async fn send(&self, mut frame: Value) -> Result<(), PluginError> {
        frame["jsonrpc"] = json!("2.0");
        if self
            .call(json!({"op":"send","line":frame.to_string()}))
            .await?["status"]
            != "sent"
        {
            return Err(error("ACP send failed"));
        }
        Ok(())
    }
    async fn checkpoint(&self, client: &Client) -> Result<(), PluginError> {
        if self.call(json!({"op":"checkpoint","state":client})).await?["status"] != "saved" {
            return Err(error("ACP checkpoint failed"));
        }
        Ok(())
    }
    async fn close(self, collect: bool) -> Reply {
        self.call(json!({"op":"close","collect":collect})).await
    }
}
