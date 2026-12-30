//! Validated Host import decoding and dispatch for standalone Wasm guests.
use super::instance::map_host_err;
use super::*;
use crate::process::HostCall;
use agistack_runtime::journal::JournalCaller;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventReq {
    topic: String,
    payload: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventTargetReq {
    target_plugin_id: String,
    topic: String,
    payload: Value,
}

// A hard stop from the native evaluator terminates this invocation. Carry
// only its fixed code across the Wasm boundary, never guest-supplied text.
#[derive(Debug)]
pub(super) struct PtcLimit(&'static str);

impl std::fmt::Display for PtcLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PtcLimit {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventCapabilityReq {
    capability: String,
    topic: String,
    payload: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyReq {
    key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetReq {
    key: String,
    value: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrefixReq {
    prefix: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PermissionReq {
    permission: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalPageReq {
    permission: String,
    query: abi::AbiJournalPageQuery,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalAppendReq {
    permission: String,
    batch: abi::AbiJournalAppendBatch,
}

fn validate_topic(topic: &str) -> Result<()> {
    if topic.is_empty() || topic.len() > 512 {
        return Err(Error::msg("invalid guest topic"));
    }
    Ok(())
}

fn validate_permission(permission: &str) -> Result<()> {
    if permission.is_empty() || permission.len() > 256 {
        return Err(Error::msg("invalid guest permission"));
    }
    Ok(())
}

fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > 512 {
        return Err(Error::msg("invalid guest storage key"));
    }
    Ok(())
}

fn event_request(raw: &[u8]) -> Result<EventReq> {
    let req: EventReq =
        serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
    validate_topic(&req.topic)?;
    Ok(req)
}

fn target_request(raw: &[u8]) -> Result<EventTargetReq> {
    let req: EventTargetReq =
        serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
    validate_topic(&req.topic)?;
    if req.target_plugin_id.is_empty() || req.target_plugin_id.len() > 128 {
        return Err(Error::msg("invalid guest target plugin"));
    }
    Ok(req)
}

fn capability_request(raw: &[u8]) -> Result<EventCapabilityReq> {
    let req: EventCapabilityReq =
        serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
    validate_topic(&req.topic)?;
    if req.capability.is_empty() || req.capability.len() > 512 {
        return Err(Error::msg("invalid guest capability"));
    }
    Ok(req)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppendReq {
    prefix: String,
    item: String,
    value: Value,
}

pub(super) fn process_call(op: &[u8], raw: &[u8]) -> Result<HostCall> {
    Ok(match op {
        b"events_request" => {
            let EventReq { topic, payload } = event_request(raw)?;
            HostCall::EventsRequest { topic, payload }
        }
        b"events_request_to" => {
            let req = target_request(raw)?;
            HostCall::EventsRequestTo {
                target_plugin_id: req.target_plugin_id,
                topic: req.topic,
                payload: req.payload,
            }
        }
        b"events_request_bound" => {
            let req = target_request(raw)?;
            HostCall::EventsRequestBound {
                target_plugin_id: req.target_plugin_id,
                topic: req.topic,
                payload: req.payload,
            }
        }
        b"events_request_capability_bound" => {
            let req = capability_request(raw)?;
            HostCall::EventsRequestCapabilityBound {
                capability: req.capability,
                topic: req.topic,
                payload: req.payload,
            }
        }
        b"events_publish" => {
            let EventReq { topic, payload } = event_request(raw)?;
            HostCall::EventsPublish { topic, payload }
        }
        b"storage_get" => {
            let req: KeyReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_key(&req.key)?;
            HostCall::StorageGet { key: req.key }
        }
        b"storage_set" => {
            let req: SetReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_key(&req.key)?;
            HostCall::StorageSet {
                key: req.key,
                value: req.value,
            }
        }
        b"storage_delete" => {
            let req: KeyReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_key(&req.key)?;
            HostCall::StorageDelete { key: req.key }
        }
        b"storage_delete_many" => {
            let keys: Vec<String> =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid storage keys"))?;
            if keys.len() > 32 {
                return Err(Error::msg("too many guest storage keys"));
            }
            for key in &keys {
                validate_key(key)?;
            }
            HostCall::StorageDeleteMany { keys }
        }
        b"storage_list" => {
            let req: PrefixReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            if req.prefix.len() > 512 {
                return Err(Error::msg("invalid guest storage prefix"));
            }
            HostCall::StorageList { prefix: req.prefix }
        }
        b"storage_append_once" => {
            let req: AppendReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid append request"))?;
            HostCall::StorageAppendOnce {
                prefix: req.prefix,
                item: req.item,
                value: req.value,
            }
        }
        b"runtime_profile" => HostCall::RuntimeProfile,
        b"clock_now_ms" => HostCall::ClockNowMs,
        b"check_principal_permission" => {
            let req: PermissionReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_permission(&req.permission)?;
            HostCall::CheckPrincipalPermission {
                permission: req.permission,
            }
        }
        b"journal_load" => {
            let req: PermissionReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_permission(&req.permission)?;
            HostCall::JournalLoad {
                permission: req.permission,
            }
        }
        b"journal_page" => {
            let req: JournalPageReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_permission(&req.permission)?;
            HostCall::JournalPage {
                permission: req.permission,
                query: req.query,
            }
        }
        b"journal_compare_and_append" => {
            let req: JournalAppendReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_permission(&req.permission)?;
            HostCall::JournalCompareAndAppend {
                permission: req.permission,
                batch: req.batch,
            }
        }
        _ => return Err(Error::msg("unsupported process import")),
    })
}

pub(super) async fn dispatch_host_op(
    op: &[u8],
    raw: &[u8],
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    journal_caller: &JournalCaller,
) -> Result<std::result::Result<Value, abi::PluginError>> {
    match op {
        b"events_request" => {
            let req = event_request(raw)?;
            Ok(host
                .events_request(principal, req.topic, req.payload)
                .await
                .map_err(|e| map_host_err("event_request", e)))
        }
        b"events_request_capability_bound" => {
            let req = capability_request(raw)?;
            Ok(host
                .events_request_capability_bound(
                    principal,
                    &req.capability,
                    &req.topic,
                    req.payload,
                )
                .await
                .map(|v| json!(v))
                .map_err(|e| map_host_err("event_request_capability_bound", e)))
        }
        b"events_request_to" | b"events_request_bound" => {
            let req = target_request(raw)?;
            if op == b"events_request_bound" {
                return Ok(host
                    .events_request_bound(principal, &req.target_plugin_id, &req.topic, req.payload)
                    .await
                    .map(|v| json!(v))
                    .map_err(|e| map_host_err("event_request_bound", e)));
            }
            let ptc = host.package_id() == "agistack.ptc-wasm"
                && req.target_plugin_id == "host"
                && req.topic == agistack_runtime::HOST_PTC_EVAL;
            let reply = host
                .events_request_to(principal, &req.target_plugin_id, req.topic, req.payload)
                .await;
            if let (true, Err(RuntimeError::Other(message))) = (ptc, &reply) {
                match message.as_str() {
                    "tool error: PTC_TOOL_NOT_ALLOWED" => {
                        return Err(Error::new(PtcLimit("PTC_TOOL_NOT_ALLOWED")))
                    }
                    "tool error: PTC_FUEL_EXHAUSTED: wasm trap: out of fuel" => {
                        return Err(Error::new(PtcLimit("PTC_FUEL_EXHAUSTED")))
                    }
                    "tool error: PTC_TIMEOUT: wall-clock limit exceeded"
                    | "tool error: PTC_TIMEOUT: wasm trap: epoch interrupt" => {
                        return Err(Error::new(PtcLimit("PTC_TIMEOUT")))
                    }
                    _ => (),
                }
            }
            Ok(reply.map_err(|e| map_host_err("event_request_to", e)))
        }
        b"events_publish" => {
            let req = event_request(raw)?;
            Ok(host
                .events_publish(principal, req.topic, req.payload)
                .await
                .map(|_| Value::Null)
                .map_err(|e| map_host_err("event_publish", e)))
        }
        b"storage_get" => {
            let req: KeyReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_key(&req.key)?;
            Ok(host
                .storage_get(&principal.tenant_id, &req.key)
                .await
                .map(|opt| json!({"found": opt.is_some(), "value": opt}))
                .map_err(|e| map_host_err("storage_get", e)))
        }
        b"storage_append_once" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Append {
                prefix: String,
                item: String,
                value: Value,
            }
            let req: Append =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid append request"))?;
            Ok(host
                .storage_append_once(&principal.tenant_id, &req.prefix, &req.item, req.value)
                .await
                .map_err(|e| map_host_err("storage_append_once", e)))
        }
        b"storage_set" => {
            let req: SetReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_key(&req.key)?;
            Ok(host
                .storage_set(&principal.tenant_id, &req.key, req.value)
                .await
                .map(|()| Value::Null)
                .map_err(|e| map_host_err("storage_set", e)))
        }
        b"storage_delete" => {
            let req: KeyReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_key(&req.key)?;
            Ok(host
                .storage_delete(&principal.tenant_id, &req.key)
                .await
                .map(Value::Bool)
                .map_err(|e| map_host_err("storage_delete", e)))
        }
        b"storage_delete_many" => {
            let keys: Vec<String> =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid storage keys"))?;
            if keys.len() > 32 {
                return Err(Error::msg("too many guest storage keys"));
            }
            for key in &keys {
                validate_key(key)?;
            }
            for key in keys {
                if let Err(err) = host.storage_delete(&principal.tenant_id, &key).await {
                    return Ok(Err(map_host_err("storage_delete", err)));
                }
            }
            Ok(Ok(Value::Null))
        }
        b"storage_list" => {
            let req: PrefixReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            if req.prefix.len() > 512 {
                return Err(Error::msg("invalid guest storage prefix"));
            }
            Ok(host
                .storage_list(&principal.tenant_id, &req.prefix)
                .await
                .map(|keys| json!(keys))
                .map_err(|e| map_host_err("storage_list", e)))
        }
        b"runtime_profile" => Ok(Ok(Value::String(host.runtime_profile().to_owned()))),
        b"clock_now_ms" => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            Ok(Ok(json!(now)))
        }
        b"check_principal_permission" => {
            let req: PermissionReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_permission(&req.permission)?;
            let allowed = host
                .check_principal_permission(principal, &req.permission)
                .is_ok();
            Ok(Ok(Value::Bool(allowed)))
        }
        b"journal_load" => {
            let req: PermissionReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_permission(&req.permission)?;
            let (journal, tenant, user) =
                match host.bind_journal_caller(&req.permission, journal_caller) {
                    Ok(bound) => bound,
                    Err(e) => return Ok(Err(map_host_err("permission_denied", e))),
                };
            Ok(journal
                .load_guest(&tenant, &user)
                .await
                .map(|opt| json!(opt))
                .map_err(|e| map_host_err("journal_load", e)))
        }
        b"journal_page" => {
            let req: JournalPageReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_permission(&req.permission)?;
            let (journal, tenant, user) =
                match host.bind_journal_caller(&req.permission, journal_caller) {
                    Ok(bound) => bound,
                    Err(e) => return Ok(Err(map_host_err("permission_denied", e))),
                };
            Ok(journal
                .page_guest(&tenant, &user, req.query)
                .await
                .map(|rows| json!(rows))
                .map_err(|e| map_host_err("journal_page", e)))
        }
        b"journal_compare_and_append" => {
            let req: JournalAppendReq =
                serde_json::from_slice(raw).map_err(|_| Error::msg("invalid guest request"))?;
            validate_permission(&req.permission)?;
            let (journal, tenant, user) =
                match host.bind_journal_caller(&req.permission, journal_caller) {
                    Ok(bound) => bound,
                    Err(e) => return Ok(Err(map_host_err("permission_denied", e))),
                };
            Ok(journal
                .compare_and_append_guest(&tenant, &user, req.batch)
                .await
                .map(|res| json!(res))
                .map_err(|e| map_host_err("journal_compare_and_append", e)))
        }
        b"sandbox_uses_remote_fs" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct SandboxSessionReq {
                #[serde(default)]
                session_id: Option<String>,
            }
            let req: SandboxSessionReq = serde_json::from_slice(raw)
                .map_err(|_| Error::msg("invalid sandbox_uses_remote_fs request"))?;
            Ok(Ok(Value::Bool(
                host.sandbox_uses_remote_fs(req.session_id.as_deref()),
            )))
        }
        b"sandbox_fs_read_file" => {
            super::sandbox_fs::handle_sandbox_fs_read_file(host, principal, raw).await
        }
        _ => Err(Error::msg("unsupported guest operation")),
    }
}
