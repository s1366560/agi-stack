//! Remote `/workspace` rule & skill discovery over `ScopedHostApi::sandbox_fs`.
//!
//! When a session runs against a remote cloud sandbox (`sandbox_uses_remote_fs == true`),
//! `agistack.skills-rules` discovers `AGENTS.md`, `CLAUDE.md`, `GEMINI.md`,
//! `.agistack/rules/*.md`, and `.agistack/skills/*/SKILL.md` (plus `.dsh/skills` and
//! `.agents/skills`) strictly from the session's remote `/workspace` volume via read-only
//! `sandbox_fs` calls rather than reading Host Pod local `--workspace` files (RFC 0002 Stage 4).

use std::collections::BTreeSet;

use agistack_plugin_sdk::native::{PrincipalContext, SandboxFsOp, SandboxFsRequest, ScopedHostApi};
use agistack_skill_core::{
    parse_skill_markdown_with_fallback, ranks, SkillDefinition, SkillResourceBase,
    SkillSummary as CoreSkillSummary,
};
use serde_json::{json, Value};

use crate::catalog::MAX_SKILL_BYTES;

const MAX_REMOTE_RULE_BYTES: usize = 32 * 1024;
const MAX_REMOTE_DIR_ENTRIES: usize = 64;

/// Pure-Rust standard RFC 4648 base64 decoder (zero extra Cargo dependencies).
fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(input.len());
    let mut pad = 0usize;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad += 1;
            continue;
        }
        if pad > 0 {
            return Err("unexpected data after base64 padding".into());
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("invalid base64 byte 0x{b:02x}")),
        };
        vals.push(v);
    }
    let total_symbols = vals.len() + pad;
    if !total_symbols.is_multiple_of(4) || pad > 2 {
        return Err("invalid base64 length".into());
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut i = 0;
    while i + 4 <= vals.len() {
        let n = ((vals[i] as u32) << 18)
            | ((vals[i + 1] as u32) << 12)
            | ((vals[i + 2] as u32) << 6)
            | (vals[i + 3] as u32);
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
        out.push((n & 0xff) as u8);
        i += 4;
    }
    let rem = vals.len() - i;
    if rem == 2 {
        let n = ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12);
        out.push(((n >> 16) & 0xff) as u8);
    } else if rem == 3 {
        let n =
            ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12) | ((vals[i + 2] as u32) << 6);
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
    } else if rem == 1 {
        return Err("invalid base64 quantum".into());
    }
    Ok(out)
}

fn is_safe_entry_name(name: &str) -> bool {
    let t = name.trim();
    !t.is_empty()
        && !t.starts_with('.')
        && !t.contains('/')
        && !t.contains('\\')
        && !t.contains("..")
        && !t.chars().any(char::is_control)
}

async fn read_remote_text(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    session_id: Option<&str>,
    path: &str,
    max_bytes: usize,
) -> Option<String> {
    let res = host
        .sandbox_fs(
            principal,
            SandboxFsRequest {
                op: SandboxFsOp::ReadFile,
                path: path.to_string(),
                session_id: session_id.map(str::to_string),
                sandbox_id: None,
                provider: None,
                content_base64: None,
                recursive: false,
                no_auto_provision: false,
                max_bytes: None,
            },
        )
        .await
        .ok()?;
    if !res.ok || !res.exists || res.is_dir {
        return None;
    }
    let bytes = decode_base64(res.content_base64.as_deref().unwrap_or("")).ok()?;
    let bounded = if bytes.len() > max_bytes {
        &bytes[..max_bytes]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(bounded).into_owned();
    (!text.trim().is_empty()).then_some(text)
}

async fn list_remote_dir(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    session_id: Option<&str>,
    path: &str,
) -> Vec<(String, bool)> {
    let Ok(res) = host
        .sandbox_fs(
            principal,
            SandboxFsRequest {
                op: SandboxFsOp::ListDir,
                path: path.to_string(),
                session_id: session_id.map(str::to_string),
                sandbox_id: None,
                provider: None,
                content_base64: None,
                recursive: false,
                no_auto_provision: false,
                max_bytes: None,
            },
        )
        .await
    else {
        return Vec::new();
    };
    if !res.ok || !res.exists {
        return Vec::new();
    }
    let mut entries: Vec<(String, bool)> = res
        .entries
        .into_iter()
        .filter(|e| is_safe_entry_name(&e.name))
        .map(|e| (e.name, e.is_dir))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.truncate(MAX_REMOTE_DIR_ENTRIES);
    entries
}

/// Discover `AGENTS.md`, `CLAUDE.md`, `GEMINI.md` (deduplicating identical contents such as
/// symlink aliases), and `.agistack/rules/*.md` inside the session's remote `/workspace`.
pub(crate) async fn discover_remote_rules(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    session_id: Option<&str>,
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen_root_contents = BTreeSet::<String>::new();

    for rel in ["AGENTS.md", "CLAUDE.md", "GEMINI.md"] {
        if let Some(content) =
            read_remote_text(host, principal, session_id, rel, MAX_REMOTE_RULE_BYTES).await
        {
            if seen_root_contents.insert(content.clone()) {
                out.push(json!({ "path": rel, "content": content }));
            }
        }
    }

    let entries = list_remote_dir(host, principal, session_id, ".agistack/rules").await;
    for (name, is_dir) in entries {
        if is_dir || !name.to_ascii_lowercase().ends_with(".md") {
            continue;
        }
        let rel = format!(".agistack/rules/{name}");
        if let Some(content) =
            read_remote_text(host, principal, session_id, &rel, MAX_REMOTE_RULE_BYTES).await
        {
            out.push(json!({ "path": rel, "content": content }));
        }
    }

    out
}

/// Discover workspace skills from `.agistack/skills/*/SKILL.md`, `.dsh/skills/*/SKILL.md`,
/// and `.agents/skills/*/SKILL.md` inside the session's remote `/workspace` preserving
/// canonical precedence ranks (`100` / `150` / `200`).
pub(crate) async fn discover_remote_skills(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    session_id: Option<&str>,
) -> Vec<(i32, SkillDefinition)> {
    let mut found = Vec::new();
    for (dir, rank) in [
        (".agistack/skills", ranks::PROJECT_AGISTACK),
        (".dsh/skills", ranks::PROJECT_DSH),
        (".agents/skills", ranks::PROJECT_AGENTS),
    ] {
        let entries = list_remote_dir(host, principal, session_id, dir).await;
        for (entry_name, is_dir) in entries {
            if !is_dir {
                continue;
            }
            let skill_rel = format!("{dir}/{entry_name}/SKILL.md");
            let Some(raw_md) =
                read_remote_text(host, principal, session_id, &skill_rel, MAX_SKILL_BYTES).await
            else {
                continue;
            };
            let Ok(parsed) = parse_skill_markdown_with_fallback(&raw_md, Some(&entry_name)) else {
                continue;
            };
            let base_dir = format!("/workspace/{dir}/{entry_name}");
            let def = SkillDefinition {
                summary: CoreSkillSummary {
                    name: parsed.name,
                    description: parsed.description,
                    when_to_use: parsed.when_to_use,
                    invocation: parsed.invocation,
                    source: "workspace".to_string(),
                    provider: "remote-sandbox".to_string(),
                    enabled: true,
                    path: Some(format!("/workspace/{skill_rel}")),
                    resource_base: Some(SkillResourceBase::Directory {
                        path: base_dir,
                        host: Some("remote-sandbox".to_string()),
                    }),
                    allowed_tools: parsed.allowed_tools,
                    resources: parsed.resources,
                    version: parsed.version,
                },
                content: parsed.content,
                metadata: parsed.metadata,
            };
            found.push((rank, def));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_sandbox_helpers_validate_entry_names_and_decode_base64() {
        assert!(is_safe_entry_name("01-security.md"));
        assert!(is_safe_entry_name("deploy-check"));
        assert!(!is_safe_entry_name(""));
        assert!(!is_safe_entry_name(".hidden"));
        assert!(!is_safe_entry_name(".."));
        assert!(!is_safe_entry_name("../escape"));
        assert!(!is_safe_entry_name("a/b"));

        let decoded = decode_base64("IyBSZW1vdGUgUnVsZQo=").unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "# Remote Rule\n");
        assert!(decode_base64("bad*b64").is_err());
    }
}
