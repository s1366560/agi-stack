//! A migration is a single-file transaction. Persist the exact before-image
//! before replacing the ledger. The old or the new ledger is authoritative
//! across a crash. Retrying never replays a backup over more recent changes.

use super::{grouped, Disk, InstalledVersionsLedger, Snapshot};
use crate::agipkg::{read_file, sha256, write_atomic};
use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const CONFLICT: &str = "plugin_manager/revision_conflict";

fn exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    read_file(path, MAX_BYTES).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

fn decode(raw: &[u8]) -> Result<(InstalledVersionsLedger, bool), String> {
    serde_json::from_slice::<Disk>(raw)
        .map_err(|e| format!("invalid installed-versions.json: {e}"))?
        .decode()
        .map_err(str::to_owned)
}

fn ensure_recovered(dir: &Path) -> Result<(), String> {
    for suffix in ["rollback", "policy-change", "cleanup"] {
        if exists(&dir.join(format!("profile.patch.{suffix}")))? {
            return Err(
                "pending plugin transaction, start the current host to recover first".into(),
            );
        }
    }
    Ok(())
}

fn sync_dir(_dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    File::open(_dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("cannot sync installation directory: {e}"))?;
    Ok(())
}

fn commit(path: &Path, raw: &[u8], next: &[u8], rollback: bool) -> Result<PathBuf, String> {
    let dir = path.parent().ok_or("missing profile directory")?;
    ensure_recovered(dir)?;
    if next.len() as u64 > MAX_BYTES {
        return Err("migrated installation ledger exceeds size limit".into());
    }
    let direction = if rollback { "rollback" } else { "upgrade" };
    let backup = dir.join(format!(
        "installed-versions.{direction}.{}.bak",
        sha256(raw)
    ));
    if exists(&backup)? {
        if read(&backup)? != raw {
            return Err("conflicting installation backup, ledger unchanged".into());
        }
    } else {
        let mut temp = NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        temp.write_all(raw)
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|e| e.to_string())?;
        temp.persist_noclobber(&backup)
            .map_err(|e| format!("cannot save installation backup: {e}"))?;
    }
    sync_dir(dir)?;
    if read(path)? != raw {
        return Err(CONFLICT.into());
    }
    write_atomic(path, next)?;
    sync_dir(dir)?;
    Ok(backup)
}

impl InstalledVersionsLedger {
    pub fn load(path: &Path) -> Self {
        Self::try_load(path).unwrap_or_else(|error| Self {
            snapshot: Snapshot::Invalid(error),
            ..Default::default()
        })
    }

    pub(crate) fn try_load(path: &Path) -> Result<Self, String> {
        if !exists(path)? {
            return Ok(Self::default());
        }
        let raw = read(path)?;
        let (mut ledger, flat) = decode(&raw)?;
        if flat {
            ledger.snapshot = Snapshot::Legacy(sha256(&raw));
        }
        Ok(ledger)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if !matches!(self.snapshot, Snapshot::Ready)
            || !matches!(Self::try_load(path)?.snapshot, Snapshot::Ready)
        {
            return Err("installation ledger requires recovery or locked migration".into());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
        }
        let raw = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        write_atomic(path, &raw)
    }

    /// Called after undo recovery under the exclusive profile lock. Loading
    /// (including a read-only or safe-mode boot) must never mutate snapshots.
    pub(crate) fn migrate_locked(&mut self, path: &Path) -> Result<(), String> {
        let expected = match &self.snapshot {
            Snapshot::Ready => return Ok(()),
            Snapshot::Invalid(error) => return Err(error.clone()),
            Snapshot::Legacy(hash) => hash,
        };
        let current = read(path)?;
        let next = self.encode_checked(false)?;
        if current != next {
            if &sha256(&current) != expected {
                return Err(CONFLICT.into());
            }
            commit(path, &current, &next, false)?;
        }
        self.snapshot = Snapshot::Ready;
        Ok(())
    }

    fn encode_checked(&self, rollback: bool) -> Result<Vec<u8>, String> {
        let next = serde_json::to_vec_pretty(&self.disk(rollback)?).map_err(|e| e.to_string())?;
        let (check, flat) = decode(&next)?;
        if flat != rollback
            || check.packages != self.packages
            || check.parallel != self.parallel
            || check.retired != self.retired
            || check.pending_seed_retirement != self.pending_seed_retirement
        {
            return Err("installation migration did not preserve all records".into());
        }
        Ok(next)
    }

    /// The CLI additionally holds the host data-directory lock. This lock
    /// serializes migration against plugin managers that run without a host.
    /// Rollback flattens the *current* component versions, never a stale backup.
    pub fn migrate_offline(profile: &Path, rollback: bool) -> Result<Option<PathBuf>, String> {
        let lock = profile.join("profile.patch.lock");
        if exists(&lock)?
            && !fs::symlink_metadata(&lock)
                .map_err(|e| e.to_string())?
                .is_file()
        {
            return Err("expected a regular profile lock".into());
        }
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)
            .map_err(|e| e.to_string())?;
        fs2::FileExt::try_lock_exclusive(&file).map_err(|_| CONFLICT.to_owned())?;
        ensure_recovered(profile)?;
        let path = profile.join("installed-versions.json");
        if !exists(&path)? {
            return Ok(None);
        }
        let current = read(&path)?;
        let (ledger, flat) = decode(&current)?;
        if flat == rollback || !ledger.packages.keys().any(|id| grouped(id)) {
            return Ok(None);
        }
        let next = ledger.encode_checked(rollback)?;
        commit(&path, &current, &next, rollback).map(Some)
    }
}
