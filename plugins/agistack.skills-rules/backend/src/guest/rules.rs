//! Project rule discovery and deterministic revision-bound pagination for
//! standalone `agistack.skills-rules`.
use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};

use agistack_plugin_sdk::{GuestHostApi, PluginHttpRequest, PluginHttpResponse};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::ports::{
    assets_list_dir, assets_list_mounts, assets_read_text, error_response, fs_list_dir,
    fs_read_text, json_response, FsTarget, ReadTextReply, RootDescriptor, MAX_RULE_BYTES,
};
use super::scanner::{is_md_file, ScanReport};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(super) struct ProjectRuleEntry {
    pub name: String,
    pub path: String,
    pub byte_len: usize,
}

#[derive(Debug, Clone)]
pub(super) struct LoadedRule {
    pub meta: ProjectRuleEntry,
    pub content: String,
}

pub(super) async fn scan_rules(
    host: &GuestHostApi,
    target: &FsTarget,
    ws_roots: &[RootDescriptor],
) -> (Vec<LoadedRule>, ScanReport) {
    let mut seen_canon = BTreeSet::new();
    let mut loaded = Vec::new();
    let mut report = ScanReport::default();
    let multi = ws_roots.len() > 1;

    for (idx, root) in ws_roots.iter().enumerate() {
        let label_for = |rel: &str| -> String {
            if multi && idx > 0 {
                format!("{}/{rel}", root.name)
            } else {
                rel.to_owned()
            }
        };
        for rel in ["AGENTS.md", "CLAUDE.md", "GEMINI.md"] {
            if let Ok(read) = fs_read_text(
                host,
                target,
                root.root_index,
                rel,
                MAX_RULE_BYTES,
                true,
                false,
                "canonical_dedup_within_root",
            )
            .await
            {
                push_rule_read(
                    read,
                    rel,
                    &label_for(rel),
                    &mut seen_canon,
                    &mut loaded,
                    &mut report,
                );
            }
        }
        if let Ok(dir) = fs_list_dir(
            host,
            target,
            root.root_index,
            ".agistack/rules",
            "canonical_dedup_within_root",
        )
        .await
        {
            for entry in dir.entries {
                if !entry.is_file || !is_md_file(&entry.name) {
                    continue;
                }
                if let Ok(read) = fs_read_text(
                    host,
                    target,
                    root.root_index,
                    &entry.rel_path,
                    MAX_RULE_BYTES,
                    true,
                    false,
                    "canonical_dedup_within_root",
                )
                .await
                {
                    push_rule_read(
                        read,
                        &entry.name,
                        &label_for(&entry.rel_path),
                        &mut seen_canon,
                        &mut loaded,
                        &mut report,
                    );
                }
            }
        }
    }

    for mount in assets_list_mounts(host, "rules").await {
        if let Ok(dir) = assets_list_dir(host, &mount.mount_id, "").await {
            for entry in dir.entries {
                if !entry.is_file || !is_md_file(&entry.name) {
                    continue;
                }
                if let Ok(read) =
                    assets_read_text(host, &mount.mount_id, &entry.rel_path, MAX_RULE_BYTES, true)
                        .await
                {
                    let label = format!("plugin:{}/{}", mount.owner_plugin, entry.name);
                    push_rule_read(
                        read,
                        &entry.name,
                        &label,
                        &mut seen_canon,
                        &mut loaded,
                        &mut report,
                    );
                }
            }
        }
    }

    (loaded, report)
}

fn push_rule_read(
    read: ReadTextReply,
    name: &str,
    label: &str,
    seen_canon: &mut BTreeSet<String>,
    loaded: &mut Vec<LoadedRule>,
    report: &mut ScanReport,
) {
    if !read.exists {
        return;
    }
    if read.truncated {
        report.truncated += 1;
    }
    if !read.canonical_key.is_empty() && !seen_canon.insert(read.canonical_key) {
        return;
    }
    let trimmed = read.content.trim();
    if trimmed.is_empty() {
        return;
    }
    let content = trimmed.to_owned();
    loaded.push(LoadedRule {
        meta: ProjectRuleEntry {
            name: name.to_owned(),
            path: label.to_owned(),
            byte_len: content.len(),
        },
        content,
    });
}

pub(super) fn paginate_response<'a, T: Serialize + Hash + 'a>(
    report: &ScanReport,
    req: &PluginHttpRequest,
    revision: u32,
    items: &[&'a T],
) -> PluginHttpResponse {
    let cursor = req.query.get("cursor").map(String::as_str);
    let limit = req.query.get("limit").map(String::as_str);
    if cursor.is_none() && limit.is_none() {
        return json_response(200, json!(items));
    }
    let Ok(limit @ 1..=128) = limit.unwrap_or("64").parse::<usize>() else {
        return error_response(400, "limit must be between 1 and 128");
    };
    let total = items.len();
    let mut hasher = DefaultHasher::new();
    (
        revision,
        req.query.get("session_id").map(String::as_str),
        report,
    )
        .hash(&mut hasher);
    for item in items {
        item.hash(&mut hasher);
    }
    let key = format!("{:016x}", hasher.finish());
    let offset = match cursor {
        None => 0,
        Some(c) => {
            let Some((version, off)) = c.split_once('.') else {
                return error_response(400, "invalid catalog cursor");
            };
            if version != key {
                return error_response(409, "catalog changed");
            }
            let Some(offset) = off.parse::<usize>().ok().filter(|n| *n < total) else {
                return error_response(400, "invalid catalog offset");
            };
            offset
        }
    };
    let page: Vec<&T> = items.iter().copied().skip(offset).take(limit).collect();
    let end = offset + page.len();
    json_response(
        200,
        json!({
            "revision": revision,
            "total": total,
            "items": page,
            "scan": report,
            "next_cursor": (end < total).then(|| format!("{key}.{end}")),
        }),
    )
}
