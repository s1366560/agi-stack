//! Low-level fail-closed filesystem operations shared by `workspace_fs_port`
//! and `plugin_assets_port`: symlink-safe path traversal, bounded tree listing,
//! UTF-8 text reading with `file_version`, atomic CAS file writes, and stat
//! fingerprinting.
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(crate) const MAX_READ_BYTES: usize = 256 * 1024;
pub(crate) const MAX_BATCH_READ_FILES: usize = 256;
pub(crate) const MAX_BATCH_RESPONSE_BYTES: usize = 384 * 1024;
pub(crate) const MAX_TREE_DEPTH: usize = 8;
pub(crate) const MAX_TREE_ENTRIES: usize = 2048;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SymlinkPolicy {
    #[default]
    Reject,
    CanonicalDedupWithinRoot,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FsDirEntry {
    pub name: String,
    pub rel_path: String,
    pub is_dir: bool,
    pub is_file: bool,
    pub size: u64,
    pub canonical_path: String,
    pub canonical_key: String,
}

pub(crate) fn workspace_token(root: &Path) -> Option<String> {
    let mut hash = Sha256::new();
    hash.update(b"skill-workspace-v1\0");
    hash.update(root.canonicalize().ok()?.as_os_str().as_encoded_bytes());
    Some(hex_digest(hash.finalize()))
}

pub(crate) fn file_version(file: &Path, content: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(file.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(content.as_bytes());
    hex_digest(hash.finalize())
}

pub(crate) fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    let mut out = String::with_capacity(bytes.as_ref().len() * 2);
    for b in bytes.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub(crate) fn parse_safe_rel_segments(rel_path: &str) -> Result<Vec<String>, (u16, String)> {
    let trimmed = rel_path.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed == "." {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('/') || trimmed.contains('\0') {
        return Err((
            400,
            "relative path must not be absolute or contain NUL".into(),
        ));
    }
    let mut out = Vec::new();
    for comp in Path::new(&trimmed).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.is_empty() || s == "." || s == ".." {
                    return Err((400, "invalid relative path segment".into()));
                }
                out.push(s.into_owned());
            }
            Component::CurDir => {}
            _ => return Err((403, "path traversal outside root is forbidden".into())),
        }
    }
    Ok(out)
}

/// Resolve `rel_path` strictly inside `canonical_root` honoring `policy`.
/// Returns `Ok(None)` when the target does not exist.
pub(crate) fn resolve_under_root(
    canonical_root: &Path,
    rel_path: &str,
    policy: SymlinkPolicy,
) -> Result<Option<(PathBuf, PathBuf)>, (u16, String)> {
    let segments = parse_safe_rel_segments(rel_path)?;
    let mut current = canonical_root.to_path_buf();
    for seg in &segments {
        current.push(seg);
        let meta = match fs::symlink_metadata(&current) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err((403, "path unreadable".into())),
        };
        if meta.file_type().is_symlink() {
            match policy {
                SymlinkPolicy::Reject => {
                    return Err((403, "symlinks are forbidden in this scope".into()));
                }
                SymlinkPolicy::CanonicalDedupWithinRoot => {
                    let canon = fs::canonicalize(&current)
                        .map_err(|_| (403, "symlink target unavailable".into()))?;
                    if !canon.starts_with(canonical_root) {
                        return Err((403, "symlink escapes authorized root".into()));
                    }
                }
            }
        }
    }
    let canon = match fs::canonicalize(&current) {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err((403, "path unreadable".into())),
    };
    if !canon.starts_with(canonical_root) {
        return Err((403, "resolved path escapes authorized root".into()));
    }
    Ok(Some((current, canon)))
}

pub(crate) fn list_dir_entries(
    canonical_root: &Path,
    rel_path: &str,
    policy: SymlinkPolicy,
) -> Result<Value, (u16, String)> {
    let Some((dir_path, canon_dir)) = resolve_under_root(canonical_root, rel_path, policy)? else {
        return Ok(json!({ "exists": false, "entries": [] }));
    };
    if !canon_dir.is_dir() {
        return Ok(json!({ "exists": false, "entries": [] }));
    }
    let rd = fs::read_dir(&dir_path).map_err(|_| (403, "cannot read directory".into()))?;
    let mut raw_paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    raw_paths.sort();

    let mut entries = Vec::new();
    for path in raw_paths {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() && policy == SymlinkPolicy::Reject {
            continue;
        }
        let Ok(canon) = fs::canonicalize(&path) else {
            continue;
        };
        if !canon.starts_with(canonical_root) {
            continue;
        }
        let Ok(target_meta) = fs::metadata(&canon) else {
            continue;
        };
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let rel = path
            .strip_prefix(canonical_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        entries.push(FsDirEntry {
            name: name.to_owned(),
            rel_path: rel,
            is_dir: target_meta.is_dir(),
            is_file: target_meta.is_file(),
            size: if target_meta.is_file() {
                target_meta.len()
            } else {
                0
            },
            canonical_path: canon.to_string_lossy().into_owned(),
            canonical_key: canon.to_string_lossy().into_owned(),
        });
    }
    Ok(json!({ "exists": true, "entries": entries }))
}

pub(crate) fn list_tree_entries(
    canonical_root: &Path,
    rel_path: &str,
    max_depth: usize,
    max_entries: usize,
    policy: SymlinkPolicy,
) -> Result<Value, (u16, String)> {
    let depth_limit = max_depth.min(MAX_TREE_DEPTH);
    let entry_limit = max_entries.clamp(1, MAX_TREE_ENTRIES);
    let Some((start_path, canon_start)) = resolve_under_root(canonical_root, rel_path, policy)?
    else {
        return Ok(json!({ "exists": false, "truncated": false, "entries": [] }));
    };
    if !canon_start.is_dir() {
        return Ok(json!({ "exists": false, "truncated": false, "entries": [] }));
    }
    let mut walker = TreeWalker {
        canonical_root,
        depth_limit,
        entry_limit,
        policy,
        out: Vec::new(),
        truncated: false,
    };
    walker.walk(&start_path, 0);
    Ok(json!({ "exists": true, "truncated": walker.truncated, "entries": walker.out }))
}

struct TreeWalker<'a> {
    canonical_root: &'a Path,
    depth_limit: usize,
    entry_limit: usize,
    policy: SymlinkPolicy,
    out: Vec<FsDirEntry>,
    truncated: bool,
}

impl TreeWalker<'_> {
    fn walk(&mut self, current: &Path, depth: usize) {
        let Ok(rd) = fs::read_dir(current) else {
            return;
        };
        let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        children.sort();
        for path in children {
            if self.out.len() >= self.entry_limit {
                self.truncated = true;
                return;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() && self.policy == SymlinkPolicy::Reject {
                continue;
            }
            let Ok(canon) = fs::canonicalize(&path) else {
                continue;
            };
            if !canon.starts_with(self.canonical_root) {
                continue;
            }
            let Ok(target_meta) = fs::metadata(&canon) else {
                continue;
            };
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let rel = path
                .strip_prefix(self.canonical_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let is_dir = target_meta.is_dir();
            let is_file = target_meta.is_file();
            self.out.push(FsDirEntry {
                name: name.to_owned(),
                rel_path: rel,
                is_dir,
                is_file,
                size: if is_file { target_meta.len() } else { 0 },
                canonical_path: canon.to_string_lossy().into_owned(),
                canonical_key: canon.to_string_lossy().into_owned(),
            });
            if is_dir && depth < self.depth_limit {
                self.walk(&path, depth + 1);
            }
        }
    }
}

pub(crate) fn read_text_file(
    canonical_root: &Path,
    rel_path: &str,
    max_bytes: usize,
    truncate: bool,
    include_file_version: bool,
    policy: SymlinkPolicy,
) -> Result<Value, (u16, String)> {
    let limit = max_bytes.clamp(1, MAX_READ_BYTES);
    let Some((_, canon)) = resolve_under_root(canonical_root, rel_path, policy)? else {
        return Ok(json!({ "exists": false }));
    };
    if !canon.is_file() {
        return Ok(json!({ "exists": false }));
    }
    let meta = fs::metadata(&canon).map_err(|_| (403, "cannot stat file".into()))?;
    let byte_len = meta.len() as usize;
    if byte_len > limit && !truncate {
        return Ok(json!({
            "exists": true,
            "file_too_large": true,
            "byte_len": byte_len,
            "canonical_path": canon.to_string_lossy(),
            "canonical_key": canon.to_string_lossy(),
        }));
    }
    let file = File::open(&canon).map_err(|_| (403, "cannot open file".into()))?;
    let mut buf = Vec::with_capacity(byte_len.min(limit + 1));
    file.take((limit + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|_| (500, "cannot read file".into()))?;
    let was_truncated = buf.len() > limit;
    if was_truncated {
        if !truncate {
            return Ok(json!({
                "exists": true,
                "file_too_large": true,
                "byte_len": buf.len(),
                "canonical_path": canon.to_string_lossy(),
                "canonical_key": canon.to_string_lossy(),
            }));
        }
        buf.truncate(limit);
        while !buf.is_empty() && std::str::from_utf8(&buf).is_err() {
            buf.pop();
        }
    }
    let content = String::from_utf8(buf).map_err(|_| (400, "file is not valid UTF-8".into()))?;
    let ver = include_file_version.then(|| file_version(&canon, &content));
    Ok(json!({
        "exists": true,
        "file_too_large": false,
        "content": content,
        "truncated": was_truncated,
        "byte_len": byte_len,
        "canonical_path": canon.to_string_lossy(),
        "canonical_key": canon.to_string_lossy(),
        "file_version": ver,
    }))
}

pub(crate) fn read_text_batch(
    canonical_root: &Path,
    rel_paths: &[String],
    max_bytes: usize,
    truncate: bool,
    include_file_version: bool,
    policy: SymlinkPolicy,
) -> Result<Value, (u16, String)> {
    if rel_paths.len() > MAX_BATCH_READ_FILES {
        return Err((400, "too many files in read_text_batch".into()));
    }
    for rel in rel_paths {
        parse_safe_rel_segments(rel)?;
    }
    let mut results = Vec::with_capacity(rel_paths.len());
    let mut used_bytes = 0usize;
    let mut next_index = rel_paths.len();
    for (idx, rel) in rel_paths.iter().enumerate() {
        let item = match read_text_file(
            canonical_root,
            rel,
            max_bytes,
            truncate,
            include_file_version,
            policy,
        ) {
            Ok(val) => val,
            Err((400, msg)) if msg == "file is not valid UTF-8" => {
                json!({ "exists": true, "read_error": true })
            }
            Err((500, _)) => json!({ "exists": true, "read_error": true }),
            Err((403, msg)) if matches!(msg.as_str(), "cannot stat file" | "cannot open file") => {
                json!({ "exists": true, "read_error": true })
            }
            Err((403, _)) => json!({ "exists": false }),
            Err(other) => return Err(other),
        };
        let item_bytes = item["content"]
            .as_str()
            .map_or(0, str::len)
            .saturating_add(256);
        if !results.is_empty() && used_bytes.saturating_add(item_bytes) > MAX_BATCH_RESPONSE_BYTES {
            next_index = idx;
            break;
        }
        used_bytes = used_bytes.saturating_add(item_bytes);
        results.push(item);
    }
    Ok(json!({
        "results": results,
        "next_index": next_index,
    }))
}

struct StagedFile(PathBuf);

impl StagedFile {
    fn write(dir: &Path, file_name: &str, content: &str) -> Result<Self, (u16, String)> {
        let path = dir.join(format!(".{file_name}.tmp.{}", uuid::Uuid::new_v4()));
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .map_err(|_| (500, "cannot stage file".into()))?;
        let temp = Self(path);
        file.write_all(content.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|_| (500, "cannot write staged file".into()))?;
        Ok(temp)
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn checked_parent_dir(
    canonical_root: &Path,
    parent_segments: &[String],
    create: bool,
) -> Result<PathBuf, (u16, String)> {
    let mut dir = canonical_root.to_path_buf();
    for part in parent_segments {
        dir.push(part);
        if dir.is_symlink() {
            return Err((403, "cannot write through a symlink".into()));
        }
        if create {
            match fs::create_dir(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(_) => return Err((500, "cannot create target directory".into())),
            }
        }
        if !dir.is_dir() || dir.canonicalize().ok().as_ref() != Some(&dir) {
            return Err((409, "target directory missing or changed".into()));
        }
    }
    Ok(dir)
}

pub(crate) fn write_atomic_file(
    canonical_root: &Path,
    rel_path: &str,
    content: &str,
    expected_file_version: Option<&str>,
    create_dirs: bool,
) -> Result<Value, (u16, String)> {
    if content.len() > MAX_READ_BYTES {
        return Err((400, "file content exceeds 256 KiB limit".into()));
    }
    let segments = parse_safe_rel_segments(rel_path)?;
    let Some((file_name, parent_segments)) = segments.split_last() else {
        return Err((400, "rel_path must name a file".into()));
    };
    if !is_managed_write_path(parent_segments) {
        return Err((
            403,
            "write_atomic is restricted to managed plugin subdirectories".into(),
        ));
    }
    let dir = checked_parent_dir(
        canonical_root,
        parent_segments,
        create_dirs && expected_file_version.is_none(),
    )?;
    let target = dir.join(file_name);
    if target.is_symlink() {
        return Err((403, "target file cannot be a symlink".into()));
    }
    if let Some(expected_ver) = expected_file_version {
        if !target.is_file() {
            return Err((409, "file no longer exists".into()));
        }
        let staged = StagedFile::write(&dir, file_name, content)?;
        let original = File::open(&target).map_err(|_| (409, "file unavailable".into()))?;
        original
            .try_lock()
            .map_err(|_| (409, "file is currently locked".into()))?;
        if checked_parent_dir(canonical_root, parent_segments, false)? != dir || target.is_symlink()
        {
            return Err((409, "target changed during write".into()));
        }
        let mut raw = Vec::new();
        (&original)
            .take((MAX_READ_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .map_err(|_| (409, "cannot reread target file".into()))?;
        if raw.len() > MAX_READ_BYTES {
            return Err((409, "target exceeds maximum editable size".into()));
        }
        let current = String::from_utf8(raw).map_err(|_| (409, "target is not UTF-8".into()))?;
        if file_version(&target, &current) != expected_ver {
            return Err((409, "file version conflict".into()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = original
                .metadata()
                .map_err(|_| (409, "cannot read file metadata".into()))?
                .permissions()
                .mode()
                & 0o777;
            fs::set_permissions(&staged.0, fs::Permissions::from_mode(mode))
                .map_err(|_| (500, "cannot preserve file permissions".into()))?;
        }
        fs::rename(&staged.0, &target).map_err(|_| (500, "cannot commit file".into()))?;
    } else {
        let staged = StagedFile::write(&dir, file_name, content)?;
        if checked_parent_dir(canonical_root, parent_segments, false)? != dir {
            return Err((409, "target changed during write".into()));
        }
        fs::hard_link(&staged.0, &target).map_err(|e| {
            if e.kind() == ErrorKind::AlreadyExists {
                (409, "file already exists".into())
            } else {
                (500, "cannot publish file".into())
            }
        })?;
    }
    Ok(json!({
        "status": 200,
        "file_version": file_version(&target, content),
        "canonical_path": target.to_string_lossy(),
    }))
}

fn is_managed_write_path(parent_segments: &[String]) -> bool {
    matches!(
        parent_segments.first().map(String::as_str),
        Some(".agents" | ".agistack" | ".claude" | ".codex" | ".cursor")
    )
}

pub(crate) fn compute_dirs_fingerprint(
    roots: &[PathBuf],
    rel_dirs: &[String],
    skip_names: &[String],
) -> (String, usize) {
    let mut records: Vec<(String, u64, u64, bool)> = Vec::new();
    let mut file_count = 0usize;
    for root in roots {
        let Ok(canon_root) = root.canonicalize() else {
            continue;
        };
        for rel in rel_dirs {
            let Ok(segs) = parse_safe_rel_segments(rel) else {
                continue;
            };
            let mut dir = canon_root.clone();
            let mut escaped_symlink = false;
            let mut missing = false;
            for s in &segs {
                let next = dir.join(s);
                match fs::symlink_metadata(&next) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        escaped_symlink = true;
                        break;
                    }
                    Ok(meta) if meta.is_dir() => dir = next,
                    Ok(_) => {
                        missing = true;
                        break;
                    }
                    Err(_) => {
                        missing = true;
                        break;
                    }
                }
            }
            if escaped_symlink {
                continue;
            }
            let resolved_dir = if !missing {
                resolve_under_root(&canon_root, rel, SymlinkPolicy::Reject)
                    .ok()
                    .flatten()
                    .map(|(canon, _)| canon)
                    .filter(|p| p.is_dir())
            } else {
                None
            };
            let Some(valid_dir) = resolved_dir else {
                // Track nearest existing non-symlink ancestor strictly inside `canon_root`.
                if dir.starts_with(&canon_root) {
                    let exists = dir.is_dir();
                    let mtime = file_mtime_nanos(&dir);
                    records.push((
                        format!("missing:{}:{rel}:{}", canon_root.display(), dir.display()),
                        mtime,
                        0,
                        exists,
                    ));
                }
                continue;
            };
            let Ok(rd) = fs::read_dir(&valid_dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let path = entry.path();
                if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if skip_names.iter().any(|s| s == &name) {
                    continue;
                }
                if path.is_dir() {
                    let skill_md = path.join("SKILL.md");
                    if fs::symlink_metadata(&skill_md)
                        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
                    {
                        let (mtime, len) = file_stat(&skill_md);
                        records.push((
                            format!("{}:{rel}/{name}/SKILL.md", canon_root.display()),
                            mtime,
                            len,
                            true,
                        ));
                        file_count += 1;
                    }
                } else if path.is_file() {
                    let (mtime, len) = file_stat(&path);
                    records.push((
                        format!("{}:{rel}/{name}", canon_root.display()),
                        mtime,
                        len,
                        false,
                    ));
                    file_count += 1;
                }
            }
        }
    }
    records.sort();
    let mut hash = Sha256::new();
    for (label, mtime, len, is_bundle) in &records {
        hash.update(label.as_bytes());
        hash.update([0]);
        hash.update(mtime.to_le_bytes());
        hash.update(len.to_le_bytes());
        hash.update([u8::from(*is_bundle)]);
    }
    (hex_digest(hash.finalize()), file_count)
}

fn file_mtime_nanos(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn file_stat(path: &Path) -> (u64, u64) {
    let Ok(meta) = fs::metadata(path) else {
        return (0, 0);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    (mtime, meta.len())
}
