//! The file itself is the fence. It exists before release begins. Only a
//! confirmed release adds the final byte and only explicit resume removes it.
use super::*;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::path::{Path, PathBuf};

pub(super) fn owner(actor: &Actor) -> String {
    let mut hash = Sha256::new();
    hash.update((actor.0.len() as u64).to_le_bytes());
    hash.update(actor.0.as_bytes());
    hash.update(actor.1.as_bytes());
    format!("{:x}", hash.finalize())
}

pub(super) fn browser_key(endpoint: &str) -> String {
    format!("browser-{:x}", Sha256::digest(endpoint.as_bytes()))
}

fn sync_dir(_dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(_dir)?.sync_all()?;
    Ok(())
}

#[derive(Default)]
pub(super) struct Latch(Option<PathBuf>);

impl Latch {
    pub(super) fn load(path: PathBuf) -> Control {
        let mut gate = Control::new(true);
        gate.latch = Self(Some(path));
        let state = gate.state.get_mut().expect("new control");
        match gate.latch.read() {
            Ok(None) => {}
            Ok(Some((actor, confirmed))) => {
                state.owner = Some(actor);
                state.receipt.status = if confirmed {
                    AutomationStatus::Paused
                } else {
                    AutomationStatus::Unconfirmed
                };
            }
            Err(_) => {
                state.owner = Some(String::new());
                state.receipt.status = AutomationStatus::Unconfirmed;
            }
        }
        gate
    }

    fn read(&self) -> Result<Option<(String, bool)>> {
        let Some(path) = &self.0 else { return Ok(None) };
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Ok(metadata) if metadata.is_file() && (64..=65).contains(&metadata.len()) => {}
            _ => return Err(Error::other("invalid automation latch")),
        }
        let mut bytes = String::new();
        File::open(path)?.take(66).read_to_string(&mut bytes)?;
        let actor = bytes.trim_end_matches('!');
        if actor.len() != 64 || !actor.bytes().all(|b| b.is_ascii_hexdigit()) || bytes.len() > 65 {
            return Err(Error::other("malformed automation latch"));
        }
        Ok(Some((actor.into(), bytes.ends_with('!'))))
    }

    pub(super) fn close(&self, actor: &str) -> Result<()> {
        let Some(path) = &self.0 else { return Ok(()) };
        if let Some((held, _)) = self.read()? {
            if held != actor {
                return Err(Error::other("owner changed"));
            }
            return Ok(());
        }
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        file.write_all(actor.as_bytes())?;
        file.sync_all()?;
        sync_dir(path.parent().expect("automation directory"))
    }

    pub(super) fn confirm(&self, actor: &str) -> Result<()> {
        let Some(path) = &self.0 else { return Ok(()) };
        let Some((held, confirmed)) = self.read()? else {
            return Err(Error::other("missing latch"));
        };
        if held != actor {
            return Err(Error::other("owner changed"));
        }
        let mut file = OpenOptions::new().append(true).open(path)?;
        if !confirmed {
            file.write_all(b"!")?;
        }
        file.sync_all()?;
        sync_dir(path.parent().expect("automation directory"))
    }

    pub(super) fn resume(&self, actor: &str) -> Result<()> {
        let Some(path) = &self.0 else { return Ok(()) };
        if self.read()? != Some((actor.to_owned(), true)) {
            return Err(Error::other("unconfirmed latch"));
        }
        fs::remove_file(path)?;
        sync_dir(path.parent().expect("automation directory"))
    }
}
