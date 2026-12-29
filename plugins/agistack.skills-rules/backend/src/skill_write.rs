//! Safe workspace writes. The server chooses the destination, never the caller.
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use agistack_skill_core::{is_valid_skill_name, parse_skill_markdown};
use agistack_skills_rules_contracts::{SkillWriteRequest, UpsertSkillRequest};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::catalog::{read_text, MAX_SKILL_BYTES};
use crate::skills::SkillOrigin;
use crate::SkillCatalog;

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Request {
    Explicit(SkillWriteRequest),
    Legacy(UpsertSkillRequest),
}

type WriteError = (u16, String);

fn conflict() -> WriteError {
    (409, "skill already exists or source changed".into())
}

pub(super) struct Intent {
    pub name: String,
    pub content: String,
    pub expected: Option<String>,
    pub workspace_token: Option<String>,
}

impl Request {
    pub(super) fn into_write(self, dynamic: bool) -> Result<Intent, WriteError> {
        match self {
            Self::Explicit(SkillWriteRequest::Create {
                name,
                markdown,
                workspace_token,
            }) => Ok(Intent {
                name,
                content: markdown,
                expected: None,
                workspace_token: Some(workspace_token),
            }),
            Self::Explicit(SkillWriteRequest::Edit {
                name,
                markdown,
                expected_file_version,
            }) => Ok(Intent {
                name,
                content: markdown,
                expected: Some(expected_file_version),
                workspace_token: None,
            }),
            // Only an immutable host root can accept an unbound legacy create.
            // In a switchable workspace the frame binds legacy creates to the
            // completed scan. Toggle revisions never authorize a file edit.
            Self::Legacy(body) if !dynamic && body.expected_revision.is_none() => Ok(Intent {
                name: body.name,
                content: body.content,
                expected: None,
                workspace_token: None,
            }),
            Self::Legacy(_) => Err(conflict()),
        }
    }
}

/// The token identifies a destination, never authorizes it. Authorization and
/// the primary-root check run independently for every request.
pub(super) fn workspace_token(root: &Path) -> Option<String> {
    let mut hash = Sha256::new();
    hash.update(b"skill-workspace-v1\0");
    hash.update(root.canonicalize().ok()?.as_os_str().as_encoded_bytes());
    Some(hex::encode(hash.finalize()))
}

pub(super) fn file_version(file: &Path, content: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(file.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(content);
    hex::encode(hash.finalize())
}

struct StagedFile(PathBuf);

impl StagedFile {
    fn write(dir: &Path, content: &str) -> Result<Self, WriteError> {
        let path = dir.join(format!(".SKILL.md.tmp.{}", uuid::Uuid::new_v4()));
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .map_err(|_| (500, "cannot stage skill".to_string()))?;
        let temp = Self(path);
        file.write_all(content.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|_| (500, "cannot write skill".to_string()))?;
        Ok(temp)
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn validate(name: &str, content: &str) -> Result<(), WriteError> {
    if !is_valid_skill_name(name) {
        return Err((400, "skill name must use lowercase kebab-case".into()));
    }
    if content.len() > MAX_SKILL_BYTES {
        return Err((400, "skill content exceeds the 256 KiB limit".into()));
    }
    let parsed = parse_skill_markdown(content)
        .map_err(|_| (400, "invalid SKILL.md frontmatter".to_string()))?;
    if parsed.name != name {
        return Err((
            400,
            "frontmatter name does not match requested skill name".into(),
        ));
    }
    Ok(())
}

fn checked_directory(root: &Path, name: &str, create: bool) -> Result<PathBuf, WriteError> {
    let mut dir = root
        .canonicalize()
        .map_err(|_| (400, "workspace root unavailable".to_string()))?;
    for part in [".agents", "skills", name] {
        dir.push(part);
        if dir.is_symlink() {
            return Err((403, "cannot write through a symlink".into()));
        }
        if create {
            match fs::create_dir(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(_) => return Err((500, "cannot create skills directory".into())),
            }
        }
        if !dir.is_dir() || dir.canonicalize().ok().as_ref() != Some(&dir) {
            return Err(conflict());
        }
    }
    Ok(dir)
}

pub(super) fn save(
    root: &Path,
    view: &SkillCatalog,
    name: &str,
    content: &str,
    expected: Option<&str>,
) -> Result<String, WriteError> {
    validate(name, content)?;
    let existing = view.get_record(name);
    if existing.is_some() != expected.is_some() {
        return Err(conflict());
    }
    let dir = checked_directory(root, name, expected.is_none())?;
    let target = dir.join("SKILL.md");
    if target.is_symlink() {
        return Err((403, "SKILL.md cannot be a symlink".into()));
    }
    if let Some(version) = expected {
        let Some(SkillOrigin::LocalFile {
            source_file,
            editable: true,
            ..
        }) = existing.map(|rec| rec.origin)
        else {
            return Err(conflict());
        };
        if target != source_file || !target.is_file() {
            return Err(conflict());
        }
        let staged = StagedFile::write(&dir, content)?;
        // Lock the original across cooperating processes, then reread by path.
        // Another editor may have already replaced the open file by rename.
        let original = File::open(&target).map_err(|_| conflict())?;
        original.try_lock().map_err(|_| conflict())?;
        if checked_directory(root, name, false)? != dir || target.is_symlink() {
            return Err(conflict());
        }
        let (current, _) = read_text(&target, MAX_SKILL_BYTES, false).map_err(|_| conflict())?;
        if file_version(&target, &current) != version {
            return Err(conflict());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = original
                .metadata()
                .map_err(|_| conflict())?
                .permissions()
                .mode()
                & 0o777;
            fs::set_permissions(&staged.0, fs::Permissions::from_mode(mode))
                .map_err(|_| (500, "cannot preserve skill permissions".to_string()))?;
        }
        fs::rename(&staged.0, &target).map_err(|_| (500, "cannot commit skill".to_string()))?;
    } else {
        // A hard link publishes the complete file atomically and never replaces
        // an unindexed, unreadable or concurrently created destination.
        let staged = StagedFile::write(&dir, content)?;
        if checked_directory(root, name, false)? != dir {
            return Err(conflict());
        }
        fs::hard_link(&staged.0, &target).map_err(|e| {
            if e.kind() == ErrorKind::AlreadyExists {
                conflict()
            } else {
                (500, "cannot publish skill".to_string())
            }
        })?;
    }
    Ok(file_version(&target, content))
}

#[cfg(test)]
#[path = "skill_write_tests.rs"]
mod tests;
