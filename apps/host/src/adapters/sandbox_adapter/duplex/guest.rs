//! Bounded line-oriented transport for operator-provisioned peers. Protocol
//! parsing, approvals and task journals belong to the signed guest.
use super::{unavailable, Catalog, SandboxOpen};
use agistack_runtime::{
    sandbox_duplex::{ScopedSandboxHandle, MAX_FRAME},
    ExecutionBinding, PrincipalContext, RuntimeResult, ScopedHostApi,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::time::{timeout, Instant};

#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "op", rename_all = "snake_case")]
enum Operation {
    List {
        access: Access,
    },
    Open {
        access: Access,
        request: SandboxOpen,
        continuation: String,
    },
    Resume {
        handle: String,
        payload: Value,
    },
    Checkpoint {
        handle: String,
        lease: String,
        state: Value,
    },
    Send {
        handle: String,
        lease: String,
        line: String,
    },
    Read {
        handle: String,
        lease: String,
        wait_ms: u64,
    },
    Close {
        handle: String,
        lease: String,
        collect: bool,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Access {
    source: String,
    topic: String,
    permission: String,
}

impl Access {
    fn verify(&self, host: &ScopedHostApi, p: &PrincipalContext) -> RuntimeResult<()> {
        host.verify_identity(p)?;
        for grant in [
            "event:request:host.sandbox_duplex",
            "process:acp",
            "sandbox:duplex",
            "secret:self",
        ] {
            host.require_capability(&p.tenant_id, grant)?;
        }
        if !host
            .manifest()
            .permissions
            .declares
            .iter()
            .any(|d| d.id == self.permission)
            || !host.source_can_request(&self.source, &p.tenant_id, &self.topic)
            || host.execution_activation(&self.source).is_none()
        {
            return Err(unavailable());
        }
        host.check_principal_permission(p, &self.permission)
    }
}

// Live protocol state is opaque to the transport. Only one invocation may
// consume frames. A lost invocation closes the peer rather than replaying it.
#[derive(Default)]
struct Checkpoint {
    busy: Option<(String, Instant)>,
    state: Value,
}

impl Checkpoint {
    fn acquire(&mut self, token: String) -> Option<Value> {
        if self.busy.is_some() {
            return None;
        }
        self.busy = Some((token, Instant::now() + Duration::from_secs(16)));
        Some(self.state.take())
    }
    fn verify(&self, lease: &str) -> RuntimeResult<()> {
        if !self
            .busy
            .as_ref()
            .is_some_and(|(issued, deadline)| issued == lease && *deadline > Instant::now())
        {
            return Err(unavailable());
        }
        Ok(())
    }
    fn release(&mut self, state: Value) -> RuntimeResult<()> {
        if serde_json::to_vec(&state).map_err(|_| unavailable())?.len() > MAX_FRAME {
            return Err(unavailable());
        }
        self.state = state;
        self.busy = None;
        Ok(())
    }
}

struct Pipe {
    checkpoint: Checkpoint,
    handle: ScopedSandboxHandle,
    partial: Vec<u8>,
}

fn pop_line(buf: &mut Vec<u8>) -> RuntimeResult<Option<String>> {
    let Some(end) = buf.iter().position(|c| *c == b'\n') else {
        return if buf.len() < MAX_FRAME {
            Ok(None)
        } else {
            Err(unavailable())
        };
    };
    if end >= MAX_FRAME {
        return Err(unavailable());
    }
    let line = std::str::from_utf8(&buf[..end])
        .map_err(|_| unavailable())?
        .to_owned();
    buf.drain(..=end);
    Ok(Some(line))
}

impl Pipe {
    async fn read(&mut self) -> RuntimeResult<Value> {
        loop {
            if let Some(line) = pop_line(&mut self.partial)? {
                return Ok(json!({"status":"frame","line":line}));
            }
            let Some(data) = self.handle.receive().await? else {
                return Ok(json!({"status":"closed"}));
            };
            if data.is_empty() {
                return Err(unavailable());
            }
            self.partial.extend(data);
        }
    }
}

struct Channel {
    host: ScopedHostApi,
    principal: PrincipalContext,
    access: Access,
    continuation: String,
    activation: u64,
    binding: ExecutionBinding,
    deadline: Instant,
    pipe: tokio::sync::Mutex<Option<Pipe>>,
}

#[derive(Default)]
pub(super) struct Channels(Mutex<BTreeMap<String, Arc<Channel>>>);

impl Channels {
    fn forget(&self, key: &str) {
        let removed = self.0.lock().ok().and_then(|mut table| table.remove(key));
        drop(removed);
    }
    fn reserve(self: &Arc<Self>, key: String, channel: Arc<Channel>) -> RuntimeResult<Opening> {
        let mut table = self.0.lock().map_err(|_| unavailable())?;
        let owner = &channel.principal;
        let mut tenant = 0;
        let mut user = 0;
        for item in table.values() {
            if item.principal.tenant_id == owner.tenant_id {
                tenant += 1;
                user += usize::from(item.principal.user_id == owner.user_id);
            }
        }
        if table.len() >= 512 || tenant >= 256 || user >= 128 || table.contains_key(&key) {
            return Err(unavailable());
        }
        table.insert(key.clone(), channel);
        Ok(Opening {
            key,
            registry: Arc::downgrade(self),
            armed: true,
        })
    }
}

// Cancellation between reservation and process launch must free the slot.
struct Opening {
    key: String,
    registry: Weak<Channels>,
    armed: bool,
}
impl Drop for Opening {
    fn drop(&mut self) {
        if self.armed {
            if let Some(table) = self.registry.upgrade() {
                table.forget(&self.key);
            }
        }
    }
}

impl Channel {
    fn authorized(&self) -> RuntimeResult<()> {
        if Instant::now() >= self.deadline
            || self.host.execution_activation(self.host.plugin_id()) != Some(self.activation)
        {
            return Err(unavailable());
        }
        self.access.verify(&self.host, &self.principal)
    }

    fn watch(self: &Arc<Self>, registry: Weak<Channels>, key: String) {
        let channel = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let Some(live) = channel.upgrade() else { break };
                let abandoned = live.pipe.try_lock().is_ok_and(|slot| {
                    slot.as_ref().is_some_and(|pipe| {
                        pipe.checkpoint
                            .busy
                            .as_ref()
                            .is_some_and(|(_, deadline)| *deadline <= Instant::now())
                    })
                });
                if abandoned || live.binding.run(async { live.authorized() }).await.is_err() {
                    if let Some(table) = registry.upgrade() {
                        table.forget(&key);
                    }
                    if let Some(pipe) = live.pipe.lock().await.take() {
                        pipe.handle.cancel();
                    }
                    break;
                }
            }
        });
    }

    fn same_caller(&self, host: &ScopedHostApi, p: &PrincipalContext) -> bool {
        self.host.plugin_id() == host.plugin_id()
            && self.host.scope() == host.scope()
            && self.principal == *p
    }
}

impl Catalog {
    pub(in crate::adapters::sandbox_adapter) async fn duplex_call(
        &self,
        host: &ScopedHostApi,
        p: &PrincipalContext,
        value: Value,
    ) -> RuntimeResult<Value> {
        let command: Operation = serde_json::from_value(value).map_err(|_| unavailable())?;
        let key = match &command {
            Operation::Read { handle, .. }
            | Operation::Send { handle, .. }
            | Operation::Checkpoint { handle, .. }
            | Operation::Resume { handle, .. }
            | Operation::Close { handle, .. } => handle.clone(),
            _ => return self.create(host, p, command).await,
        };
        let found = self
            .channels
            .0
            .lock()
            .map_err(|_| unavailable())?
            .get(&key)
            .filter(|c| c.same_caller(host, p))
            .cloned();
        let Some(channel) = found else {
            return Ok(json!({"status":"missing"}));
        };
        channel.access.verify(host, p)?;
        let owner = host.execution_activation(host.plugin_id()) == Some(channel.activation);
        channel
            .binding
            .run(async {
                channel.authorized()?;
                if let Operation::Resume { payload, .. } = command {
                    if owner {
                        let mut slot = channel.pipe.try_lock().map_err(|_| unavailable())?;
                        let pipe = slot.as_mut().ok_or_else(unavailable)?;
                        let lease = host.mint_entropy_hex();
                        return Ok(match pipe.checkpoint.acquire(lease.clone()) {
                            Some(state) => json!({"status":"local","state":state,"lease":lease}),
                            None => json!({"status":"busy"}),
                        });
                    }
                    // A compatible update can receive the next request. Deliver
                    // it to the original release under its retained admission.
                    let target = &channel.continuation;
                    host.require_capability(&p.tenant_id, &format!("event:request:{target}"))?;
                    let reply = channel
                        .host
                        .events_request_to(p, host.plugin_id(), target.clone(), payload)
                        .await?;
                    return Ok(json!({"status":"forwarded","reply":reply}));
                }
                if !owner {
                    return Err(unavailable());
                }
                let mut slot = channel.pipe.try_lock().map_err(|_| unavailable())?;
                let lease = match &command {
                    Operation::Checkpoint { lease, .. }
                    | Operation::Close { lease, .. }
                    | Operation::Send { lease, .. }
                    | Operation::Read { lease, .. } => lease,
                    _ => return Err(unavailable()),
                };
                slot.as_ref()
                    .ok_or_else(unavailable)?
                    .checkpoint
                    .verify(lease)?;
                let result = match command {
                    Operation::Checkpoint { state, .. } => {
                        slot.as_mut()
                            .ok_or_else(unavailable)?
                            .checkpoint
                            .release(state)?;
                        json!({"status":"saved"})
                    }
                    Operation::Close { collect, .. } => {
                        let pipe = slot.take().ok_or_else(unavailable)?;
                        self.channels.forget(&key);
                        let files = timeout(Duration::from_secs(5), pipe.handle.close(collect))
                            .await
                            .map_err(|_| unavailable())??;
                        json!({"status":"closed","files":files})
                    }
                    Operation::Read { wait_ms, .. } => {
                        let pipe = slot.as_mut().ok_or_else(unavailable)?;
                        timeout(Duration::from_millis(wait_ms.min(1000)), pipe.read())
                            .await
                            .unwrap_or_else(|_| Ok(json!({"status":"pending"})))?
                    }
                    Operation::Send { mut line, .. } => {
                        if line.is_empty() || line.len() >= MAX_FRAME || line.contains(['\r', '\n'])
                        {
                            return Err(unavailable());
                        }
                        line.push('\n');
                        let pipe = slot.as_mut().ok_or_else(unavailable)?;
                        timeout(Duration::from_secs(3), pipe.handle.send(line.as_bytes()))
                            .await
                            .map_err(|_| unavailable())??;
                        json!({"status":"sent"})
                    }
                    _ => return Err(unavailable()),
                };
                channel.authorized()?;
                Ok(result)
            })
            .await
    }

    async fn create(
        &self,
        host: &ScopedHostApi,
        p: &PrincipalContext,
        command: Operation,
    ) -> RuntimeResult<Value> {
        let (access, mut request, continuation) = match command {
            Operation::List { access } => {
                access.verify(host, p)?;
                let rows = timeout(Duration::from_secs(3), host.sandbox_endpoints(p))
                    .await
                    .map_err(|_| unavailable())??;
                access.verify(host, p)?;
                return Ok(json!({"endpoints":rows}));
            }
            Operation::Open {
                access,
                request,
                continuation,
            } => (access, request, continuation),
            _ => return Err(unavailable()),
        };
        access.verify(host, p)?;
        if continuation.starts_with("host.")
            || continuation.contains('*')
            || !host
                .manifest()
                .events
                .handles
                .iter()
                .any(|h| h.topic == continuation)
        {
            return Err(unavailable());
        }
        for cap in ["handle", "request"] {
            host.require_capability(&p.tenant_id, &format!("event:{cap}:{continuation}"))?;
        }
        let endpoints = timeout(Duration::from_secs(3), host.sandbox_endpoints(p))
            .await
            .map_err(|_| unavailable())??;
        let bound = endpoints
            .iter()
            .find(|ep| {
                ep.available
                    && ep.name == request.name
                    && ep.binding == request.binding
                    && !ep.binding.is_empty()
            })
            .ok_or_else(unavailable)?;
        request.timeout_ms = request.timeout_ms.min(bound.timeout_ms).min(86_400_000);
        if request.timeout_ms == 0 {
            return Err(unavailable());
        }
        let channel = Arc::new(Channel {
            host: host.clone(),
            principal: p.clone(),
            access,
            continuation,
            binding: host.bind_execution(p)?,
            activation: host
                .execution_activation(host.plugin_id())
                .ok_or_else(unavailable)?,
            deadline: Instant::now() + Duration::from_millis(request.timeout_ms),
            pipe: Default::default(),
        });
        let key = host.mint_entropy_hex();
        let mut opening = self.channels.reserve(key.clone(), channel.clone())?;
        let handle = timeout(Duration::from_secs(8), host.sandbox_open(p, request))
            .await
            .map_err(|_| unavailable())??;
        channel.authorized()?;
        let lease = host.mint_entropy_hex();
        let mut checkpoint = Checkpoint::default();
        checkpoint.acquire(lease.clone()).ok_or_else(unavailable)?;
        let response = json!({"status":"opened","handle":key,"lease":lease,"cwd":handle.cwd()});
        *channel.pipe.lock().await = Some(Pipe {
            checkpoint,
            handle,
            partial: vec![],
        });
        channel.watch(opening.registry.clone(), key);
        opening.armed = false;
        Ok(response)
    }
}

#[test]
fn frame_boundary_is_enforced_across_reads() {
    let mut buffer = b"one\ntw".to_vec();
    assert_eq!(pop_line(&mut buffer).unwrap().as_deref(), Some("one"));
    assert_eq!(pop_line(&mut buffer).unwrap(), None);
    buffer.extend_from_slice(b"o\n");
    assert_eq!(pop_line(&mut buffer).unwrap().as_deref(), Some("two"));
    assert!(pop_line(&mut vec![b'x'; MAX_FRAME]).is_err());
    assert!(pop_line(&mut vec![0xff, b'\n']).is_err());
}

#[test]
fn only_one_invocation_may_advance_a_live_stream() {
    let mut checkpoint = Checkpoint::default();
    assert_eq!(checkpoint.acquire("one".into()), Some(Value::Null));
    assert!(checkpoint.acquire("two".into()).is_none());
    assert!(checkpoint.verify("two").is_err());
    checkpoint.verify("one").unwrap();
    checkpoint.release(json!({"step":2})).unwrap();
    assert_eq!(checkpoint.acquire("two".into()), Some(json!({"step":2})));
    assert!(checkpoint.verify("one").is_err());
    assert!(checkpoint.release(json!("x".repeat(MAX_FRAME))).is_err());
}
