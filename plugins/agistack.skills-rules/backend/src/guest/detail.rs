//! Fresh skill definition loading and detail DTO projection for standalone
//! `agistack.skills-rules`.
use agistack_plugin_sdk::GuestHostApi;
use agistack_skill_core::{
    parse_skill_markdown_with_fallback, validate_definition, SkillDefinition,
    SkillSummary as CoreSkillSummary,
};
use agistack_skills_rules_contracts::SkillDetailDto;
use serde_json::json;

use super::ports::{
    assets_list_tree, assets_read_text, fs_list_tree, fs_read_text, DirEntry, ReadTextReply,
    HOST_PLUGIN_ASSETS, MAX_SKILL_BYTES, NS_SKILL_PROVIDERS,
};
use super::scanner::{LoadedSkill, SkillSource};

pub(super) async fn load_from_provider(
    host: &GuestHostApi,
    provider_key: &str,
    name: &str,
) -> Result<SkillDefinition, String> {
    let provider_id = provider_key
        .split_once(':')
        .map(|(_, pid)| pid)
        .unwrap_or(provider_key);
    let resp = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "provider_query",
                "namespace": NS_SKILL_PROVIDERS,
                "provider_key": provider_key,
                "mode": "load",
                "payload": {
                    "provider_id": provider_id,
                    "name": name,
                },
            }),
        )
        .await
        .map_err(|e| format!("skill provider '{provider_key}' load failed: {}", e.message))?;
    let mut def: SkillDefinition = serde_json::from_value(resp)
        .map_err(|e| format!("invalid skill definition from '{provider_key}': {e}"))?;
    if def.summary.source.is_empty() {
        def.summary.source = format!("provider:{provider_id}");
    }
    if def.summary.provider.is_empty() {
        def.summary.provider = provider_id.to_owned();
    }
    validate_definition(&def).map_err(|e| e.to_string())?;
    if def.summary.name != name {
        return Err(format!(
            "SKILL_NAME_MISMATCH: provider returned '{}' for requested '{name}'",
            def.summary.name
        ));
    }
    Ok(def)
}

pub(super) async fn load_fresh_definition(
    host: &GuestHostApi,
    rec: &LoadedSkill,
    require_model_invocable: bool,
    require_user_invocable: bool,
) -> Result<SkillDefinition, String> {
    let name = &rec.summary.name;
    if !rec.summary.enabled {
        return Err(format!("SKILL_DISABLED: skill '{name}' is disabled"));
    }
    if require_model_invocable && !rec.invocation.model_invocable {
        return Err(format!(
            "SKILL_MODEL_INVOCATION_DISABLED: skill '{name}' can only be invoked explicitly by the user via /{name}"
        ));
    }
    if require_user_invocable && !rec.invocation.user_invocable {
        return Err(format!(
            "SKILL_USER_INVOCATION_DISABLED: skill '{name}' is not user-invocable"
        ));
    }
    match &rec.source {
        SkillSource::Runtime(def) => Ok((**def).clone()),
        SkillSource::DynamicProvider { provider_key } => {
            let loaded = load_from_provider(host, provider_key, name).await?;
            if require_model_invocable && !loaded.summary.invocation.model_invocable {
                return Err(format!(
                    "SKILL_MODEL_INVOCATION_DISABLED: skill '{name}' disabled model invocation"
                ));
            }
            if require_user_invocable && !loaded.summary.invocation.user_invocable {
                return Err(format!(
                    "SKILL_USER_INVOCATION_DISABLED: skill '{name}' disabled user invocation"
                ));
            }
            Ok(loaded)
        }
        SkillSource::WorkspaceFile {
            target,
            root_index,
            rel_path,
            fallback_name,
            ..
        } => {
            let read = fs_read_text(
                host,
                target,
                *root_index,
                rel_path,
                super::ports::ReadBatchOpts {
                    max_bytes: MAX_SKILL_BYTES,
                    truncate: false,
                    include_file_version: false,
                    symlink_policy: "reject",
                },
            )
            .await
            .map_err(|e| {
                if e.message.to_ascii_lowercase().contains("symlink") {
                    format!("SKILL_SYMLINK_REJECTED: skill '{name}' source file is a symlink")
                } else {
                    format!("read skill '{name}': {}", e.message)
                }
            })?;
            parse_fresh_local(
                rec,
                &read,
                fallback_name,
                require_model_invocable,
                require_user_invocable,
            )
        }
        SkillSource::PluginAsset {
            mount_id,
            rel_path,
            fallback_name,
            ..
        } => {
            let read = assets_read_text(host, mount_id, rel_path, MAX_SKILL_BYTES, false)
                .await
                .map_err(|e| format!("read skill '{name}': {}", e.message))?;
            parse_fresh_local(
                rec,
                &read,
                fallback_name,
                require_model_invocable,
                require_user_invocable,
            )
        }
    }
}

fn parse_fresh_local(
    rec: &LoadedSkill,
    read: &ReadTextReply,
    fallback_name: &str,
    require_model_invocable: bool,
    require_user_invocable: bool,
) -> Result<SkillDefinition, String> {
    let name = &rec.summary.name;
    if !read.exists {
        return Err(format!("SKILL_NOT_FOUND: unknown skill '{name}'"));
    }
    if read.file_too_large {
        return Err(format!(
            "read skill '{name}': skill exceeds the 256 KiB limit"
        ));
    }
    let parsed = parse_skill_markdown_with_fallback(&read.content, Some(fallback_name))
        .map_err(|e| format!("invalid skill '{name}': {e}"))?;
    if parsed.name != *name {
        return Err(format!(
            "SKILL_NAME_MISMATCH: skill '{name}' changed name on disk to '{}'",
            parsed.name
        ));
    }
    if require_model_invocable && !parsed.invocation.model_invocable {
        return Err(format!(
            "SKILL_MODEL_INVOCATION_DISABLED: skill '{name}' disabled model invocation on disk"
        ));
    }
    if require_user_invocable && !parsed.invocation.user_invocable {
        return Err(format!(
            "SKILL_USER_INVOCATION_DISABLED: skill '{name}' disabled user invocation on disk"
        ));
    }
    Ok(SkillDefinition {
        summary: CoreSkillSummary {
            name: parsed.name,
            description: parsed.description,
            when_to_use: parsed.when_to_use,
            invocation: parsed.invocation,
            source: rec.summary.source_scope.clone(),
            provider: rec
                .summary
                .provider
                .clone()
                .unwrap_or_else(|| "filesystem".to_owned()),
            enabled: true,
            path: rec.summary.path.clone(),
            resource_base: rec.base.clone(),
            allowed_tools: parsed.allowed_tools,
            resources: parsed.resources,
            version: parsed.version,
        },
        content: parsed.content,
        metadata: parsed.metadata,
    })
}

pub(super) async fn load_skill_detail(
    host: &GuestHostApi,
    rec: &LoadedSkill,
    revision: u64,
    can_edit_profile: bool,
) -> Option<SkillDetailDto> {
    let mut summary = rec.summary.clone();
    match &rec.source {
        SkillSource::DynamicProvider { provider_key } => {
            let content = load_from_provider(host, provider_key, &rec.summary.name)
                .await
                .map(|d| d.content)
                .unwrap_or_default();
            Some(SkillDetailDto {
                summary,
                content,
                revision,
                editable: false,
                file_version: None,
            })
        }
        SkillSource::Runtime(def) => {
            summary.resources = def.summary.resources.clone();
            Some(SkillDetailDto {
                summary,
                content: def.content.clone(),
                revision,
                editable: false,
                file_version: None,
            })
        }
        SkillSource::WorkspaceFile {
            target,
            root_index,
            rel_path,
            bundle_rel_dir,
            editable,
            ..
        } => {
            let fresh = fs_read_text(
                host,
                target,
                *root_index,
                rel_path,
                super::ports::ReadBatchOpts {
                    max_bytes: MAX_SKILL_BYTES,
                    truncate: false,
                    include_file_version: true,
                    symlink_policy: "reject",
                },
            )
            .await
            .ok()
            .filter(|r| r.exists && !r.file_too_large);
            let file_version = fresh.as_ref().and_then(|r| {
                (*editable && can_edit_profile && r.content == rec.raw_markdown)
                    .then(|| r.file_version.clone())
                    .flatten()
            });
            let content = fresh
                .map(|r| r.content)
                .unwrap_or_else(|| rec.raw_markdown.clone());
            if summary.resources.is_empty() {
                if let Some(dir) = bundle_rel_dir {
                    if let Ok(tree) = fs_list_tree(host, target, *root_index, dir).await {
                        summary.resources = collect_rel_resources(dir, &tree.entries);
                    }
                }
            }
            Some(SkillDetailDto {
                summary,
                content,
                revision,
                editable: file_version.is_some(),
                file_version,
            })
        }
        SkillSource::PluginAsset {
            mount_id,
            rel_path,
            bundle_rel_dir,
            ..
        } => {
            let fresh = assets_read_text(host, mount_id, rel_path, MAX_SKILL_BYTES, false)
                .await
                .ok()
                .filter(|r| r.exists && !r.file_too_large);
            let content = fresh
                .map(|r| r.content)
                .unwrap_or_else(|| rec.raw_markdown.clone());
            if summary.resources.is_empty() {
                if let Some(dir) = bundle_rel_dir {
                    if let Ok(tree) = assets_list_tree(host, mount_id, dir).await {
                        summary.resources = collect_rel_resources(dir, &tree.entries);
                    }
                }
            }
            Some(SkillDetailDto {
                summary,
                content,
                revision,
                editable: false,
                file_version: None,
            })
        }
    }
}

fn collect_rel_resources(bundle_dir: &str, entries: &[DirEntry]) -> Vec<String> {
    let prefix = format!("{}/", bundle_dir.trim_end_matches('/'));
    let mut out: Vec<String> = entries
        .iter()
        .filter(|e| e.is_file && e.name != "SKILL.md")
        .filter_map(|e| e.rel_path.strip_prefix(&prefix).map(ToOwned::to_owned))
        .collect();
    out.sort();
    out
}
