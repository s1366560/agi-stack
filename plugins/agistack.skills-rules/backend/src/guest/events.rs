//! EventBus interceptors, tool invocation, interval watcher, and dynamic
//! runtime/provider registration handlers for standalone `agistack.skills-rules`.
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use agistack_agent_runtime_contracts::{
    tool_invoke_topic, TOPIC_PROMPT_ASSEMBLE, TOPIC_TOOLS_CATALOG,
};
use agistack_plugin_sdk::{EventEnvelope, GuestHostApi, PluginError};
use agistack_skill_core::{
    catalog_description, digest_catalog_entries, extract_slash_skill_gestures,
    is_potential_skill_rel_path, is_valid_skill_name, ranks, validate_definition,
    SkillCatalogEntry, SkillDefinition, SkillInvocationPolicy, SkillResourceBase,
    SkillSummary as CoreSkillSummary,
};
use agistack_skills_rules_contracts::{
    SkillCatalogEntryDto, SkillCatalogMetaDto, SKILL_CATALOG_PRODUCER, SKILL_INVOCATION_PRODUCER,
    SKILL_TOOL, TOPIC_RULES_MOUNT_DIR, TOPIC_RULES_UNMOUNT_DIR, TOPIC_SKILLS_ACTIVATED,
    TOPIC_SKILLS_CHANGED, TOPIC_SKILLS_MOUNT_DIR, TOPIC_SKILLS_PROVIDER_INVALIDATE,
    TOPIC_SKILLS_REGISTER_PROVIDER, TOPIC_SKILLS_REGISTER_RUNTIME, TOPIC_SKILLS_UNMOUNT_DIR,
    TOPIC_SKILLS_UNREGISTER_PROVIDER, TOPIC_SKILLS_UNREGISTER_RUNTIME,
    TOPIC_WORKSPACE_FILE_MUTATED,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::detail::load_fresh_definition;
use super::ports::{
    fs_roots, FsTarget, HOST_PLUGIN_ASSETS, HOST_WORKSPACE_FS, NS_RUNTIME_SKILLS,
    NS_SKILL_PROVIDERS,
};
use super::rules::scan_rules;
use super::scanner::materialize_skills;

const SKILLS_PLUGIN_ID: &str = "agistack.skills-rules";
const TOPIC_AGENT_PRE_STEP: &str = "agent.pre_step";
const TOPIC_SKILLS_WATCHER_TICK: &str = "skills.watcher.tick";

static MSG_SEQ: AtomicU64 = AtomicU64::new(1);

async fn next_msg_id(host: &GuestHostApi, prefix: &str) -> String {
    let now = host.clock_now_ms().await.unwrap_or(0);
    let seq = MSG_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{now}-{seq}")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillToolArgs {
    name: String,
}

#[derive(Deserialize)]
struct RegisterRuntimePayload {
    name: String,
    description: String,
    #[serde(alias = "content")]
    body: String,
    #[serde(default)]
    when_to_use: Option<String>,
    #[serde(default, alias = "resource_base")]
    base: Option<SkillResourceBase>,
    #[serde(default)]
    invocation: Option<SkillInvocationPolicy>,
    #[serde(default)]
    allowed_tools: Vec<String>,
    #[serde(default)]
    resources: Vec<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    metadata: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
struct RegisterProviderPayload {
    provider_id: String,
    #[serde(default = "default_provider_rank")]
    rank: i32,
    list_topic: String,
    load_topic: String,
}

fn default_provider_rank() -> i32 {
    ranks::CUSTOM
}

pub(super) async fn handle_event(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    let invoke_skill = tool_invoke_topic(SKILL_TOOL);
    match env.topic.as_str() {
        TOPIC_PROMPT_ASSEMBLE => on_prompt_assemble(env, host).await,
        TOPIC_TOOLS_CATALOG => Ok(on_tools_catalog(env)),
        TOPIC_AGENT_PRE_STEP => on_pre_step_post(env, host).await,
        t if t == invoke_skill => on_invoke_skill(env, host).await,
        TOPIC_SKILLS_WATCHER_TICK => on_watcher_tick(host).await,
        TOPIC_WORKSPACE_FILE_MUTATED => on_file_mutated(env, host).await,
        "workspace.switched" | "workspace.reload" => Ok(Value::Null),
        TOPIC_SKILLS_PROVIDER_INVALIDATE => {
            let _ = host
                .events_publish(
                    TOPIC_SKILLS_CHANGED,
                    json!({ "reason": "provider_invalidated", "owner": env.source_plugin }),
                )
                .await;
            Ok(Value::Null)
        }
        TOPIC_SKILLS_REGISTER_RUNTIME => on_register_runtime(env, host).await,
        TOPIC_SKILLS_UNREGISTER_RUNTIME => on_unregister_runtime(env, host).await,
        TOPIC_SKILLS_REGISTER_PROVIDER => on_register_provider(env, host).await,
        TOPIC_SKILLS_UNREGISTER_PROVIDER => on_unregister_provider(env, host).await,
        TOPIC_SKILLS_MOUNT_DIR => on_compat_mount(env, host, "skills").await,
        TOPIC_SKILLS_UNMOUNT_DIR => on_compat_unmount(env, host, "skills").await,
        TOPIC_RULES_MOUNT_DIR => on_compat_mount(env, host, "rules").await,
        TOPIC_RULES_UNMOUNT_DIR => on_compat_unmount(env, host, "rules").await,
        _ => Ok(Value::Null),
    }
}

async fn on_prompt_assemble(
    mut env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    let phase = env.payload["phase"].as_str().unwrap_or("");
    if phase != "workspace" {
        return Ok(env.payload);
    }
    let mut sections = env.payload["sections"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let target = FsTarget::session_call();
    let roots = fs_roots(host, &target, Vec::new()).await?;
    let (rules, _) = scan_rules(host, &target, &roots.roots).await;
    let rule_sections: Vec<Value> = rules
        .iter()
        .map(|r| json!({ "path": r.meta.path, "content": r.content }))
        .collect();
    if let Some(rendered) = crate::policy::dispatch(
        "skills.sections",
        json!({ "rules": rule_sections, "skills": [] }),
    ) {
        if let Some(values) = rendered.as_array() {
            sections.extend_from_slice(values);
        }
    }
    env.payload["sections"] = Value::Array(sections);
    Ok(env.payload)
}

fn on_tools_catalog(mut env: EventEnvelope) -> Value {
    let mut tools = env.payload["tools"].as_array().cloned().unwrap_or_default();
    let entries = crate::policy::catalog();
    if let Some(def) = entries.get(SKILL_TOOL) {
        if let (Some(description), Some(schema)) =
            (def["description"].as_str(), def["input_schema"].as_object())
        {
            tools.push(json!({
                "plugin_id": SKILLS_PLUGIN_ID,
                "name": SKILL_TOOL,
                "description": description,
                "input_schema": schema,
                "read_only": true,
                "mutating": false,
                "elevated": false,
            }));
        }
    }
    env.payload["tools"] = Value::Array(tools);
    env.payload
}

async fn on_invoke_skill(env: EventEnvelope, host: &GuestHostApi) -> Result<Value, PluginError> {
    let session_id = env.payload["session_id"].as_str().unwrap_or("").to_owned();
    let target = FsTarget::session_call();
    let roots = fs_roots(host, &target, Vec::new()).await?;
    let raw_args = env.payload.get("arguments").unwrap_or(&env.payload);
    let args: SkillToolArgs = serde_json::from_value(raw_args.clone())
        .map_err(|e| PluginError::new("invalid_args", format!("invalid skill args: {e}")))?;
    let name = args.name.trim();
    if !is_valid_skill_name(name) {
        return Err(PluginError::new(
            "invalid_name",
            format!("SKILL_INVALID_NAME: '{name}' is not a valid kebab-case skill name"),
        ));
    }
    let view = materialize_skills(
        host,
        Some(&target),
        &roots.roots,
        roots.is_primary_active,
        roots.is_cloud,
    )
    .await;
    let rec = view.skills.get(name).ok_or_else(|| {
        PluginError::new(
            "not_found",
            format!("SKILL_NOT_FOUND: unknown skill '{name}'"),
        )
    })?;
    let def = load_fresh_definition(host, rec, true, false)
        .await
        .map_err(|msg| PluginError::new("tool_error", msg))?;
    let rendered = crate::policy::dispatch(
        "skills.instructions",
        json!({
            "name": def.summary.name,
            "provider": def.summary.provider,
            "content": def.content,
            "base": def.summary.resource_base,
        }),
    )
    .and_then(|v| v.as_str().map(ToOwned::to_owned))
    .ok_or_else(|| PluginError::new("policy_error", "invalid skills policy result"))?;

    let _ = host
        .events_publish(
            TOPIC_SKILLS_ACTIVATED,
            json!({
                "session_id": session_id,
                "name": def.summary.name,
                "via": "tool",
            }),
        )
        .await;
    Ok(json!({ "output": rendered }))
}

async fn on_pre_step_post(
    mut env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    if env.payload["reject"].as_bool().unwrap_or(false) {
        return Ok(Value::Null);
    }
    let session_id = env.payload["session_id"].as_str().unwrap_or("").to_owned();
    let tool_names = string_list(&env.payload["tool_names"]);
    let allowed_skills = env
        .payload
        .get("allowed_skills")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_else(|| vec!["*".to_owned()]);
    let excluded_skills = string_list(&env.payload["excluded_skills"]);
    let injected_history = env
        .payload
        .get("injected_history")
        .cloned()
        .unwrap_or(Value::Null);
    let compacted_active = string_list(&env.payload["active_skills_compacted"]);

    let target = FsTarget::session_call();
    let (ws_target, ws_roots, is_primary, is_cloud) =
        match fs_roots(host, &target, Vec::new()).await {
            Ok(r) => (Some(target), r.roots, r.is_primary_active, r.is_cloud),
            Err(_) => {
                let profile = host.runtime_profile().await.unwrap_or_default();
                (
                    None,
                    Vec::new(),
                    false,
                    profile.eq_ignore_ascii_case("cloud"),
                )
            }
        };
    let view = materialize_skills(host, ws_target.as_ref(), &ws_roots, is_primary, is_cloud).await;

    let mut messages = env.payload["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut modified = false;

    // Phase A: Durable KV-cache-safe `skill-catalog` publication.
    if tool_names.iter().any(|t| t == SKILL_TOOL) {
        let entries: Vec<SkillCatalogEntry> = view
            .skills
            .values()
            .filter(|s| {
                s.summary.enabled
                    && s.summary.invocation.model_invocable
                    && skill_matches_policy(&s.summary.name, &allowed_skills, &excluded_skills)
            })
            .map(|s| {
                let combined = match s
                    .summary
                    .when_to_use
                    .as_deref()
                    .map(str::trim)
                    .filter(|w| !w.is_empty())
                {
                    Some(when) => format!("{} ({when})", s.summary.description.trim()),
                    None => s.summary.description.clone(),
                };
                SkillCatalogEntry {
                    name: s.summary.name.clone(),
                    description: catalog_description(&combined, 500),
                }
            })
            .collect();
        let complete = view.providers_complete;
        let digest = digest_catalog_entries(&entries, !complete);
        let prev_meta = injected_history
            .get(SKILL_CATALOG_PRODUCER)
            .and_then(|v| v.get("metadata"));
        let prev_digest = prev_meta
            .and_then(|m| m.get("digest"))
            .and_then(Value::as_str);
        let prev_incomplete = prev_meta
            .and_then(|m| m.get("incomplete"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let prev_had_entries = prev_meta
            .and_then(|m| m.get("entries"))
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());

        let decision = match prev_digest {
            None => {
                if entries.is_empty() && complete && compacted_active.is_empty() {
                    None
                } else {
                    Some((true, "catalog"))
                }
            }
            Some(prev_d) => {
                if (prev_d == digest && prev_incomplete != complete && compacted_active.is_empty())
                    || (entries.is_empty() && !prev_had_entries && prev_incomplete != complete)
                {
                    None
                } else {
                    let form = if entries.is_empty() && prev_had_entries {
                        "tombstone"
                    } else {
                        "update"
                    };
                    Some((false, form))
                }
            }
        };

        if let Some((initial, form)) = decision {
            if let Some(text) = crate::policy::dispatch(
                "skills.catalog_message",
                json!({
                    "initial": initial,
                    "complete": complete,
                    "entries": entries,
                    "compacted_active": compacted_active,
                }),
            )
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
            {
                let meta = SkillCatalogMetaDto {
                    entries: entries
                        .into_iter()
                        .map(|e| SkillCatalogEntryDto {
                            name: e.name,
                            description: e.description,
                        })
                        .collect(),
                    update: !initial,
                    incomplete: !complete,
                    digest,
                };
                let msg_id = next_msg_id(host, "skill-catalog").await;
                messages.push(json!({
                    "message_id": msg_id,
                    "content": [{ "kind": "text", "text": text }],
                    "source": {
                        "kind": "injected",
                        "producer": SKILL_CATALOG_PRODUCER,
                        "form": form,
                        "metadata": meta,
                    },
                }));
                modified = true;
            }
        }
    }

    // Phase B: Deterministic `/name` slash invocation on genuine User messages ONLY.
    let mut invoked_names = Vec::new();
    let mut seen_gestures = BTreeSet::new();
    for msg in &messages {
        if msg["source"]["kind"].as_str() != Some("user") {
            continue;
        }
        if let Some(blocks) = msg["content"].as_array() {
            for block in blocks {
                if block["kind"].as_str() == Some("text") {
                    if let Some(text) = block["text"].as_str() {
                        for candidate in extract_slash_skill_gestures(text) {
                            if seen_gestures.insert(candidate.clone()) {
                                invoked_names.push(candidate);
                            }
                        }
                    }
                }
            }
        }
    }

    for name in invoked_names {
        if !skill_matches_policy(&name, &allowed_skills, &excluded_skills) {
            continue;
        }
        let Some(rec) = view.skills.get(&name) else {
            continue;
        };
        if !rec.summary.enabled || !rec.invocation.user_invocable {
            continue;
        }
        let Ok(def) = load_fresh_definition(host, rec, false, true).await else {
            continue;
        };
        let Some(xml) = crate::policy::dispatch(
            "skills.instructions",
            json!({
                "name": def.summary.name,
                "provider": def.summary.provider,
                "content": def.content,
                "base": def.summary.resource_base,
            }),
        )
        .and_then(|v| v.as_str().map(ToOwned::to_owned)) else {
            continue;
        };
        let msg_id = next_msg_id(host, "skill-invoke").await;
        messages.push(json!({
            "message_id": msg_id,
            "content": [{ "kind": "text", "text": xml }],
            "source": {
                "kind": "injected",
                "producer": SKILL_INVOCATION_PRODUCER,
                "form": "instructions",
                "metadata": { "name": def.summary.name },
            },
        }));
        modified = true;
        let _ = host
            .events_publish(
                TOPIC_SKILLS_ACTIVATED,
                json!({
                    "session_id": session_id,
                    "name": def.summary.name,
                    "via": "slash",
                }),
            )
            .await;
    }

    if modified {
        env.payload["messages"] = Value::Array(messages);
        Ok(env.payload)
    } else {
        Ok(Value::Null)
    }
}

async fn on_watcher_tick(host: &GuestHostApi) -> Result<Value, PluginError> {
    let profile = host.runtime_profile().await.unwrap_or_default();
    let scopes: Vec<&str> = if profile.eq_ignore_ascii_case("cloud") {
        vec!["active_workspace"]
    } else {
        vec!["active_workspace", "user_home"]
    };
    let reply = host
        .events_request(
            HOST_WORKSPACE_FS,
            json!({
                "op": "fingerprint_diff",
                "watcher_id": "skills-watcher",
                "scopes": scopes,
                "dirs": [".agistack/skills", ".dsh/skills", ".agents/skills"],
                "skip_names": [".system"],
            }),
        )
        .await?;
    if reply["changed"].as_bool().unwrap_or(false) {
        let _ = host
            .events_publish(TOPIC_SKILLS_CHANGED, json!({ "reason": "fs_watch" }))
            .await;
    }
    Ok(json!({ "changed": reply["changed"].as_bool().unwrap_or(false) }))
}

async fn on_file_mutated(env: EventEnvelope, host: &GuestHostApi) -> Result<Value, PluginError> {
    let path = env
        .payload
        .get("path")
        .or_else(|| env.payload.get("raw_path"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let normalized = path.replace('\\', "/");
    let matched = [
        ("/.agistack/skills/", true),
        ("/.dsh/skills/", false),
        ("/.agents/skills/", false),
        (".agistack/skills/", true),
        (".dsh/skills/", false),
        (".agents/skills/", false),
    ]
    .into_iter()
    .any(|(marker, skip_system)| {
        normalized.split_once(marker).is_some_and(|(_, rel)| {
            let segs: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
            is_potential_skill_rel_path(&segs, skip_system)
        })
    });
    if matched {
        let _ = host
            .events_publish(
                TOPIC_SKILLS_CHANGED,
                json!({ "reason": "file_mutated", "path": path }),
            )
            .await;
    }
    Ok(Value::Null)
}

async fn on_register_runtime(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    let owner = env.source_plugin.trim().to_owned();
    if owner.is_empty() {
        return Err(PluginError::new("invalid_request", "missing source plugin"));
    }
    let req: RegisterRuntimePayload = serde_json::from_value(env.payload)
        .map_err(|e| PluginError::new("invalid_request", format!("invalid runtime skill: {e}")))?;
    let def = SkillDefinition {
        summary: CoreSkillSummary {
            name: req.name.trim().to_owned(),
            description: req.description.trim().to_owned(),
            when_to_use: req.when_to_use,
            invocation: req.invocation.unwrap_or_default(),
            source: format!("runtime:{owner}"),
            provider: "runtime".to_owned(),
            enabled: true,
            path: None,
            resource_base: req.base,
            allowed_tools: req.allowed_tools,
            resources: req.resources,
            version: req.version,
        },
        content: req.body,
        metadata: req.metadata,
    };
    validate_definition(&def).map_err(|e| PluginError::new("invalid_request", e.to_string()))?;
    let name = def.summary.name.clone();
    host.events_request(
        HOST_PLUGIN_ASSETS,
        json!({
            "op": "ephemeral_put",
            "namespace": NS_RUNTIME_SKILLS,
            "owner_plugin": owner,
            "key": name,
            "value": def,
        }),
    )
    .await
    .map_err(|e| {
        if e.message.contains("conflict:") {
            PluginError::new(
                "conflict",
                format!("SKILL_DUPLICATE: runtime skill '{name}' is already registered"),
            )
        } else {
            e
        }
    })?;
    let _ = host
        .events_publish(
            TOPIC_SKILLS_CHANGED,
            json!({ "reason": "runtime_registered", "name": name }),
        )
        .await;
    Ok(json!({ "registered": true, "name": name }))
}

async fn on_unregister_runtime(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    let owner = env.source_plugin.trim().to_owned();
    let name = env.payload["name"]
        .as_str()
        .ok_or_else(|| PluginError::new("invalid_request", "missing skill name"))?;
    let reply = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "ephemeral_delete",
                "namespace": NS_RUNTIME_SKILLS,
                "owner_plugin": owner,
                "key": name,
            }),
        )
        .await?;
    let removed = reply["deleted"].as_bool().unwrap_or(false);
    if removed {
        let _ = host
            .events_publish(
                TOPIC_SKILLS_CHANGED,
                json!({ "reason": "runtime_unregistered", "name": name }),
            )
            .await;
    }
    Ok(json!({ "unregistered": removed, "name": name }))
}

async fn on_register_provider(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    let owner = env.source_plugin.trim().to_owned();
    if owner.is_empty() {
        return Err(PluginError::new("invalid_request", "missing source plugin"));
    }
    let req: RegisterProviderPayload = serde_json::from_value(env.payload)
        .map_err(|e| PluginError::new("invalid_request", format!("invalid skill provider: {e}")))?;
    if req.provider_id.trim().is_empty()
        || req.list_topic.trim().is_empty()
        || req.load_topic.trim().is_empty()
    {
        return Err(PluginError::new(
            "invalid_request",
            "provider_id, list_topic, and load_topic are required",
        ));
    }
    let reply = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "provider_register",
                "namespace": NS_SKILL_PROVIDERS,
                "owner_plugin": owner,
                "provider_id": req.provider_id.trim(),
                "rank": req.rank,
                "list_topic": req.list_topic.trim(),
                "load_topic": req.load_topic.trim(),
            }),
        )
        .await?;
    let key = reply["provider_key"].as_str().unwrap_or("").to_owned();
    let _ = host
        .events_publish(
            TOPIC_SKILLS_CHANGED,
            json!({ "reason": "provider_registered", "provider_id": key }),
        )
        .await;
    Ok(json!({ "registered": true, "provider_key": key }))
}

async fn on_unregister_provider(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    let owner = env.source_plugin.trim().to_owned();
    let provider_id = env.payload["provider_id"]
        .as_str()
        .ok_or_else(|| PluginError::new("invalid_request", "missing provider_id"))?;
    let reply = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "provider_unregister",
                "namespace": NS_SKILL_PROVIDERS,
                "owner_plugin": owner,
                "provider_id": provider_id.trim(),
            }),
        )
        .await?;
    let removed = reply["unregistered"].as_bool().unwrap_or(false);
    let key = reply["provider_key"].as_str().unwrap_or("").to_owned();
    if removed {
        let _ = host
            .events_publish(
                TOPIC_SKILLS_CHANGED,
                json!({ "reason": "provider_unregistered", "provider_id": key }),
            )
            .await;
    }
    Ok(json!({ "unregistered": removed }))
}

async fn on_compat_mount(
    env: EventEnvelope,
    host: &GuestHostApi,
    kind: &str,
) -> Result<Value, PluginError> {
    let owner = env.payload["plugin_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(env.source_plugin.as_str());
    if owner.is_empty() || (!env.source_plugin.is_empty() && env.source_plugin != owner) {
        return Err(PluginError::new(
            "permission_denied",
            "invalid package owner",
        ));
    }
    let dir = env.payload["dir"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| PluginError::new("invalid_request", "missing dir"))?;
    let reply = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "register_compat_mount",
                "owner_plugin": owner,
                "kind": kind,
                "dir": dir,
            }),
        )
        .await?;
    Ok(json!({
        "mounted": reply["mounted"].as_bool().unwrap_or(true),
        "mount_id": env.payload.get("mount_id").cloned().unwrap_or(reply["mount_id"].clone()),
    }))
}

async fn on_compat_unmount(
    env: EventEnvelope,
    host: &GuestHostApi,
    kind: &str,
) -> Result<Value, PluginError> {
    let owner = env.payload["plugin_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(env.source_plugin.as_str());
    if owner.is_empty() || (!env.source_plugin.is_empty() && env.source_plugin != owner) {
        return Err(PluginError::new(
            "permission_denied",
            "invalid package owner",
        ));
    }
    let reply = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "unregister_compat_mount",
                "owner_plugin": owner,
                "kind": kind,
            }),
        )
        .await?;
    Ok(json!({ "unmounted": reply["unmounted"].as_bool().unwrap_or(false) }))
}

fn string_list(val: &Value) -> Vec<String> {
    val.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn skill_matches_policy(name: &str, allowed: &[String], excluded: &[String]) -> bool {
    if excluded.iter().any(|p| p == "*" || p == name) {
        return false;
    }
    if allowed.is_empty() {
        return false;
    }
    allowed.iter().any(|p| p == "*" || p == name)
}
