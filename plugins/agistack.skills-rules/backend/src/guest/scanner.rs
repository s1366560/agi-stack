//! Multi-tier skill and project-rule discovery over `host.workspace_fs` and
//! `host.plugin_assets`, preserving 8-tier precedence, scan diagnostics, and
//! deterministic revision-bound pagination.
use std::collections::BTreeMap;

use agistack_plugin_sdk::GuestHostApi;
use agistack_skill_core::{
    is_valid_skill_name, parse_skill_markdown_with_fallback, ranks, validate_candidate,
    validate_definition, SkillCandidate, SkillDefinition, SkillInvocationPolicy, SkillResourceBase,
    SkillSummary as CoreSkillSummary,
};
use agistack_skills_rules_contracts::{
    SkillInvocationPolicyDto, SkillResourceBaseDto, SkillSummaryDto,
};
use serde::Serialize;
use serde_json::{json, Value};

use super::ports::{
    assets_list_dir, assets_list_mounts, assets_read_text, fs_list_dir, fs_read_text,
    load_overrides, FsTarget, ProviderMeta, RootDescriptor, HOST_PLUGIN_ASSETS, MAX_SKILL_BYTES,
    NS_RUNTIME_SKILLS, NS_SKILL_PROVIDERS,
};

fn is_zero(v: &usize) -> bool {
    *v == 0
}

#[derive(Clone, Copy, Default, Hash, Serialize)]
pub(super) struct ScanReport {
    pub read_errors: usize,
    pub oversized: usize,
    pub truncated: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub invalid_frontmatter: usize,
}

#[derive(Debug, Clone)]
pub(super) enum SkillSource {
    WorkspaceFile {
        target: FsTarget,
        root_index: usize,
        rel_path: String,
        bundle_rel_dir: Option<String>,
        fallback_name: String,
        editable: bool,
    },
    PluginAsset {
        mount_id: String,
        rel_path: String,
        bundle_rel_dir: Option<String>,
        fallback_name: String,
    },
    Runtime(Box<SkillDefinition>),
    DynamicProvider {
        provider_key: String,
    },
}

#[derive(Debug, Clone)]
pub(super) struct LoadedSkill {
    pub summary: SkillSummaryDto,
    pub rank: i32,
    pub provider_order: usize,
    pub local_order: usize,
    pub source: SkillSource,
    pub raw_markdown: String,
    pub base: Option<SkillResourceBase>,
    pub invocation: SkillInvocationPolicy,
}

pub(super) struct MaterializedSkills {
    pub skills: BTreeMap<String, LoadedSkill>,
    pub scan: ScanReport,
    pub override_revision: u64,
    pub providers_complete: bool,
}

pub(super) fn policy_to_dto(p: SkillInvocationPolicy) -> SkillInvocationPolicyDto {
    SkillInvocationPolicyDto {
        model_invocable: p.model_invocable,
        user_invocable: p.user_invocable,
    }
}

pub(super) fn base_to_dto(base: Option<&SkillResourceBase>) -> Option<SkillResourceBaseDto> {
    match base {
        None => None,
        Some(SkillResourceBase::Directory { path, host }) => {
            Some(SkillResourceBaseDto::Directory {
                path: path.clone(),
                host: host.clone(),
            })
        }
        Some(SkillResourceBase::Url { url }) => {
            Some(SkillResourceBaseDto::Url { url: url.clone() })
        }
        Some(SkillResourceBase::Opaque { description }) => Some(SkillResourceBaseDto::Opaque {
            description: description.clone(),
        }),
    }
}

pub(super) fn summary_from_core(s: &CoreSkillSummary, enabled: bool) -> SkillSummaryDto {
    SkillSummaryDto {
        name: s.name.clone(),
        description: s.description.clone(),
        source_scope: s.source.clone(),
        enabled,
        allowed_tools: s.allowed_tools.clone(),
        resources: s.resources.clone(),
        invocation: policy_to_dto(s.invocation),
        when_to_use: s.when_to_use.clone(),
        provider: Some(s.provider.clone()),
        path: s.path.clone(),
        resource_base: base_to_dto(s.resource_base.as_ref()),
        version: s.version.clone(),
    }
}

pub(super) async fn materialize_skills(
    host: &GuestHostApi,
    ws_target: Option<&FsTarget>,
    ws_roots: &[RootDescriptor],
    is_primary_active: bool,
    is_cloud: bool,
) -> MaterializedSkills {
    let mut candidates = Vec::new();
    let mut scan = ScanReport::default();
    let mut provider_order = 0usize;

    // 1. Workspace roots (`.agistack/skills` 100, `.dsh/skills` 150, `.agents/skills` 200).
    if let Some(target) = ws_target {
        for (idx, root) in ws_roots.iter().enumerate() {
            let scope = if idx == 0 {
                "workspace".to_owned()
            } else {
                format!("workspace:{}", root.name)
            };
            let offset = (idx as i32).min(40);
            for (rel_dir, base_rank, editable_dir) in [
                (".agistack/skills", ranks::PROJECT_AGISTACK, false),
                (".dsh/skills", ranks::PROJECT_DSH, false),
                (
                    ".agents/skills",
                    ranks::PROJECT_AGENTS,
                    idx == 0 && is_primary_active,
                ),
            ] {
                let cfg = ScanTarget {
                    scope: &scope,
                    rank: base_rank + offset,
                    provider_order,
                    skip_system: false,
                    editable_dir,
                };
                scan_fs_dir(
                    host,
                    target,
                    root.root_index,
                    rel_dir,
                    &cfg,
                    &mut candidates,
                    &mut scan,
                )
                .await;
                provider_order += 1;
            }
        }
    }

    // 2. Programmatic runtime skills (250) via host.plugin_assets ephemeral namespace.
    if let Ok(reply) = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({ "op": "ephemeral_list", "namespace": NS_RUNTIME_SKILLS }),
        )
        .await
    {
        if let Some(entries) = reply["entries"].as_array() {
            for (idx, entry) in entries.iter().enumerate() {
                let Ok(def) = serde_json::from_value::<SkillDefinition>(entry["value"].clone())
                else {
                    continue;
                };
                if validate_definition(&def).is_err() {
                    continue;
                }
                let summary = summary_from_core(&def.summary, true);
                let base = def.summary.resource_base.clone();
                let invocation = def.summary.invocation;
                let raw = def.content.clone();
                candidates.push(LoadedSkill {
                    summary,
                    rank: ranks::RUNTIME,
                    provider_order: 1000,
                    local_order: idx,
                    source: SkillSource::Runtime(Box::new(def)),
                    raw_markdown: raw,
                    base,
                    invocation,
                });
            }
        }
    }

    // 3. Dynamic EventBus skill providers (300 default) via host.plugin_assets broker.
    let root_paths: Vec<String> = ws_roots.iter().map(|r| r.display_path.clone()).collect();
    let mut providers_complete = true;
    if let Ok(reply) = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({ "op": "provider_list", "namespace": NS_SKILL_PROVIDERS }),
        )
        .await
    {
        let providers: Vec<ProviderMeta> =
            serde_json::from_value(reply["providers"].clone()).unwrap_or_default();
        for p in providers {
            match host
                .events_request(
                    HOST_PLUGIN_ASSETS,
                    json!({
                        "op": "provider_query",
                        "namespace": NS_SKILL_PROVIDERS,
                        "provider_key": p.provider_key,
                        "mode": "list",
                        "payload": {
                            "provider_id": p.provider_id,
                            "workspace_roots": root_paths,
                        },
                    }),
                )
                .await
            {
                Ok(val) => {
                    if !val.get("complete").and_then(Value::as_bool).unwrap_or(true) {
                        providers_complete = false;
                    }
                    let raw = val
                        .get("candidates")
                        .or_else(|| val.get("skills"))
                        .cloned()
                        .unwrap_or(Value::Array(vec![]));
                    let parsed: Vec<SkillCandidate> =
                        serde_json::from_value::<Vec<SkillCandidate>>(raw)
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|c| validate_candidate(c, &p.provider_id).is_ok())
                            .collect();
                    for (idx, cand) in parsed.into_iter().enumerate() {
                        let mut summary = summary_from_core(&cand.summary, true);
                        summary.source_scope = format!("provider:{}", p.provider_key);
                        summary.provider = Some(p.provider_key.clone());
                        let base = cand.summary.resource_base;
                        let invocation = cand.summary.invocation;
                        candidates.push(LoadedSkill {
                            summary,
                            rank: cand.rank.min(p.rank),
                            provider_order: 2000 + (p.order as usize),
                            local_order: idx,
                            source: SkillSource::DynamicProvider {
                                provider_key: p.provider_key.clone(),
                            },
                            raw_markdown: String::new(),
                            base,
                            invocation,
                        });
                    }
                }
                Err(_) => {
                    providers_complete = false;
                }
            }
        }
    }

    // 4. Mounted plugin directories (350) via host.plugin_assets.
    for (m_idx, mount) in assets_list_mounts(host, "skills")
        .await
        .into_iter()
        .enumerate()
    {
        scan_asset_mount(
            host,
            &mount.mount_id,
            &mount.owner_plugin,
            3000 + m_idx,
            &mut candidates,
            &mut scan,
        )
        .await;
    }

    // 5. User $HOME skill roots (400 / 500) — strictly excluded in Cloud profile.
    if !is_cloud {
        let home = FsTarget::user_home();
        for (idx, (rel_dir, scope, rank, skip_system)) in [
            (".agistack/skills", "user", ranks::USER_AGISTACK, true),
            (".agents/skills", "user-agents", ranks::USER_AGENTS, false),
        ]
        .into_iter()
        .enumerate()
        {
            let cfg = ScanTarget {
                scope,
                rank,
                provider_order: 4000 + idx,
                skip_system,
                editable_dir: false,
            };
            scan_fs_dir(host, &home, 0, rel_dir, &cfg, &mut candidates, &mut scan).await;
        }
    }

    candidates.sort_by(|a, b| {
        a.rank
            .cmp(&b.rank)
            .then_with(|| a.provider_order.cmp(&b.provider_order))
            .then_with(|| a.local_order.cmp(&b.local_order))
            .then_with(|| a.summary.name.cmp(&b.summary.name))
    });
    let mut skills = BTreeMap::new();
    for item in candidates {
        skills.entry(item.summary.name.clone()).or_insert(item);
    }

    let overrides = load_overrides(host).await;
    for (name, enabled) in &overrides.toggles {
        if let Some(skill) = skills.get_mut(name) {
            skill.summary.enabled = *enabled;
        }
    }

    MaterializedSkills {
        skills,
        scan,
        override_revision: overrides.revision,
        providers_complete,
    }
}

struct ScanTarget<'a> {
    scope: &'a str,
    rank: i32,
    provider_order: usize,
    skip_system: bool,
    editable_dir: bool,
}

struct ParsedSkillInput<'a> {
    raw: &'a str,
    fallback_name: &'a str,
    scope: &'a str,
    rank: i32,
    provider_order: usize,
    local_order: usize,
    bundle_dir_path: Option<String>,
    source_path: String,
    source: SkillSource,
}

async fn scan_fs_dir(
    host: &GuestHostApi,
    target: &FsTarget,
    root_index: usize,
    rel_dir: &str,
    cfg: &ScanTarget<'_>,
    out: &mut Vec<LoadedSkill>,
    scan: &mut ScanReport,
) {
    let Ok(dir) = fs_list_dir(host, target, root_index, rel_dir, "reject").await else {
        return;
    };
    if !dir.exists {
        return;
    }
    for (local_order, entry) in dir.entries.into_iter().enumerate() {
        if entry.is_dir {
            if cfg.skip_system && entry.name == ".system" {
                continue;
            }
            let skill_rel = format!("{}/SKILL.md", entry.rel_path);
            let Ok(read) = fs_read_text(
                host,
                target,
                root_index,
                &skill_rel,
                MAX_SKILL_BYTES,
                false,
                false,
                "reject",
            )
            .await
            else {
                continue;
            };
            if !read.exists {
                continue;
            }
            if read.file_too_large {
                scan.oversized += 1;
                continue;
            }
            push_parsed_skill(
                ParsedSkillInput {
                    raw: &read.content,
                    fallback_name: &entry.name,
                    scope: cfg.scope,
                    rank: cfg.rank,
                    provider_order: cfg.provider_order,
                    local_order,
                    bundle_dir_path: Some(entry.canonical_path),
                    source_path: read.canonical_path,
                    source: SkillSource::WorkspaceFile {
                        target: target.clone(),
                        root_index,
                        rel_path: skill_rel,
                        bundle_rel_dir: Some(entry.rel_path),
                        fallback_name: entry.name.clone(),
                        editable: cfg.editable_dir,
                    },
                },
                out,
                scan,
            );
        } else if entry.is_file && is_md_file(&entry.name) {
            let stem = md_stem(&entry.name);
            if stem.eq_ignore_ascii_case("readme")
                || stem.eq_ignore_ascii_case("skill")
                || !is_valid_skill_name(stem)
            {
                continue;
            }
            let Ok(read) = fs_read_text(
                host,
                target,
                root_index,
                &entry.rel_path,
                MAX_SKILL_BYTES,
                false,
                false,
                "reject",
            )
            .await
            else {
                scan.read_errors += 1;
                continue;
            };
            if !read.exists {
                continue;
            }
            if read.file_too_large {
                scan.oversized += 1;
                continue;
            }
            push_parsed_skill(
                ParsedSkillInput {
                    raw: &read.content,
                    fallback_name: stem,
                    scope: cfg.scope,
                    rank: cfg.rank,
                    provider_order: cfg.provider_order,
                    local_order,
                    bundle_dir_path: None,
                    source_path: read.canonical_path,
                    source: SkillSource::WorkspaceFile {
                        target: target.clone(),
                        root_index,
                        rel_path: entry.rel_path,
                        bundle_rel_dir: None,
                        fallback_name: stem.to_owned(),
                        editable: false,
                    },
                },
                out,
                scan,
            );
        }
    }
}

async fn scan_asset_mount(
    host: &GuestHostApi,
    mount_id: &str,
    owner_plugin: &str,
    provider_order: usize,
    out: &mut Vec<LoadedSkill>,
    scan: &mut ScanReport,
) {
    let Ok(dir) = assets_list_dir(host, mount_id, "").await else {
        return;
    };
    if !dir.exists {
        return;
    }
    let scope = format!("plugin:{owner_plugin}");
    for (local_order, entry) in dir.entries.into_iter().enumerate() {
        if entry.is_dir {
            let skill_rel = format!("{}/SKILL.md", entry.rel_path);
            let Ok(read) =
                assets_read_text(host, mount_id, &skill_rel, MAX_SKILL_BYTES, false).await
            else {
                continue;
            };
            if !read.exists {
                continue;
            }
            if read.file_too_large {
                scan.oversized += 1;
                continue;
            }
            push_parsed_skill(
                ParsedSkillInput {
                    raw: &read.content,
                    fallback_name: &entry.name,
                    scope: &scope,
                    rank: ranks::PLUGIN,
                    provider_order,
                    local_order,
                    bundle_dir_path: Some(entry.canonical_path),
                    source_path: read.canonical_path,
                    source: SkillSource::PluginAsset {
                        mount_id: mount_id.to_owned(),
                        rel_path: skill_rel,
                        bundle_rel_dir: Some(entry.rel_path),
                        fallback_name: entry.name.clone(),
                    },
                },
                out,
                scan,
            );
        } else if entry.is_file && is_md_file(&entry.name) {
            let stem = md_stem(&entry.name);
            if stem.eq_ignore_ascii_case("readme")
                || stem.eq_ignore_ascii_case("skill")
                || !is_valid_skill_name(stem)
            {
                continue;
            }
            let Ok(read) =
                assets_read_text(host, mount_id, &entry.rel_path, MAX_SKILL_BYTES, false).await
            else {
                scan.read_errors += 1;
                continue;
            };
            if !read.exists {
                continue;
            }
            if read.file_too_large {
                scan.oversized += 1;
                continue;
            }
            push_parsed_skill(
                ParsedSkillInput {
                    raw: &read.content,
                    fallback_name: stem,
                    scope: &scope,
                    rank: ranks::PLUGIN,
                    provider_order,
                    local_order,
                    bundle_dir_path: None,
                    source_path: read.canonical_path,
                    source: SkillSource::PluginAsset {
                        mount_id: mount_id.to_owned(),
                        rel_path: entry.rel_path,
                        bundle_rel_dir: None,
                        fallback_name: stem.to_owned(),
                    },
                },
                out,
                scan,
            );
        }
    }
}

fn push_parsed_skill(
    input: ParsedSkillInput<'_>,
    out: &mut Vec<LoadedSkill>,
    scan: &mut ScanReport,
) {
    let Ok(parsed) = parse_skill_markdown_with_fallback(input.raw, Some(input.fallback_name))
    else {
        scan.invalid_frontmatter += 1;
        return;
    };
    let mut source = input.source;
    if let SkillSource::WorkspaceFile {
        ref mut editable,
        ref fallback_name,
        ..
    } = source
    {
        *editable = *editable && parsed.name == *fallback_name;
    }
    let base = input
        .bundle_dir_path
        .map(|path| SkillResourceBase::Directory { path, host: None });
    let summary = SkillSummaryDto {
        name: parsed.name,
        description: parsed.description,
        source_scope: input.scope.to_owned(),
        enabled: true,
        allowed_tools: parsed.allowed_tools,
        resources: parsed.resources,
        invocation: policy_to_dto(parsed.invocation),
        when_to_use: parsed.when_to_use,
        provider: Some(input.scope.to_owned()),
        path: Some(input.source_path),
        resource_base: base_to_dto(base.as_ref()),
        version: parsed.version,
    };
    out.push(LoadedSkill {
        summary,
        rank: input.rank,
        provider_order: input.provider_order,
        local_order: input.local_order,
        source,
        raw_markdown: input.raw.to_owned(),
        base,
        invocation: parsed.invocation,
    });
}

pub(super) fn is_md_file(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("md"))
}

fn md_stem(name: &str) -> &str {
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}
