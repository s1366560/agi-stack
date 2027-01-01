//! Workspace paths belong to the authenticated provider. A wasm32-unknown-unknown
//! guest has no filesystem and std::path::Path::is_absolute rejects even "/repo".
//! Interpret the provider's canonical spellings for lexical checks only. The
//! original string and checkout binding still go back to the host for every use.
use std::path::{Component, Path};

const SEP: [char; 2] = ['\\', '/'];

// Windows canonicalization may produce a verbatim disk or UNC prefix.
// Only accept fully qualified volumes. A drive-relative name does not
// identify a checkout, and a UNC server alone is not a mounted share.
fn windows_root(path: &str) -> Option<(&str, &str)> {
    let raw = path.strip_prefix(r"\\?\").unwrap_or(path);
    let bytes = raw.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return Some((&raw[..2], &raw[3..]));
    }
    let unc = if path == raw {
        raw.strip_prefix(r"\\")?
    } else {
        raw.strip_prefix(r"UNC\")?
    };
    let (server, rest) = unc.split_once(SEP)?;
    let (share, tail) = rest.split_once(SEP).unwrap_or((rest, ""));
    if [server, share]
        .iter()
        .any(|part| matches!(*part, "" | "." | ".." | "?") || part.contains(':'))
    {
        return None;
    }
    Some((&unc[..server.len() + 1 + share.len()], tail))
}

fn absolute(path: &str, guest: bool) -> bool {
    if guest {
        path.starts_with('/') || windows_root(path).is_some()
    } else {
        Path::new(path).is_absolute()
    }
}

pub(crate) fn is_absolute(path: &str) -> bool {
    absolute(path, cfg!(target_arch = "wasm32"))
}

// Relative names remain eligible for managed roots. Exclude traversal,
// unqualified Windows roots and volume roots from explicit workspace grants.
fn valid(path: &str, guest: bool) -> bool {
    if path.contains('\0') {
        return false;
    }
    if guest && !path.starts_with('/') {
        if let Some((_, tail)) = windows_root(path) {
            return tail.split(SEP).any(|part| !matches!(part, "" | "."))
                && !tail
                    .split(SEP)
                    .any(|part| part == ".." || part.contains(':'));
        }
        return !path.starts_with('\\')
            && path.as_bytes().get(1) != Some(&b':')
            && !path.split(SEP).any(|part| part == "..");
    }
    let p = Path::new(path);
    p.components().all(|part| match part {
        Component::Normal(_) | Component::CurDir => true,
        Component::ParentDir => false,
        Component::RootDir | Component::Prefix(_) => absolute(path, guest) && p.parent().is_some(),
    })
}

pub(crate) fn valid_workspace(path: &str) -> bool {
    valid(path, cfg!(target_arch = "wasm32"))
}

fn name(path: &str, guest: bool) -> Option<&str> {
    if guest {
        if let Some((_, tail)) = windows_root(path) {
            return tail
                .rsplit(SEP)
                .find(|part| !matches!(*part, "" | "." | ".."));
        }
    }
    Path::new(path).file_name()?.to_str()
}

pub(crate) fn file_name(path: &str) -> Option<&str> {
    name(path, cfg!(target_arch = "wasm32"))
}

// Compare Windows paths by volume and whole components, including when
// one provider returns a verbatim path and another returns a drive path.
// Never rewrite a path used for the actual provider operation.
fn windows_key(path: &str) -> Option<Vec<String>> {
    let (volume, tail) = windows_root(path)?;
    let mut parts = vec![volume.replace('\\', "/").to_lowercase()];
    for part in tail.split(SEP) {
        match part {
            "" | "." => {}
            ".." => {
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            _ => parts.push(part.to_lowercase()),
        }
    }
    Some(parts)
}

pub(crate) fn guest_windows_key(path: &str) -> Option<Vec<String>> {
    if cfg!(target_arch = "wasm32") {
        windows_key(path)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_accepts_provider_checkouts_and_hides_directory_prefixes() {
        for path in [
            "/projects/demo",
            "C:/projects/demo",
            r"C:\projects\demo",
            r"\\?\C:\projects\demo",
            r"\\server\share\demo",
            r"\\?\UNC\server\share\demo",
        ] {
            assert!(absolute(path, true) && valid(path, true), "{path}");
            assert_eq!(name(path, true), Some("demo"), "{path}");
        }
        for path in [".", "workspace", "group/project"] {
            assert!(!absolute(path, true) && valid(path, true));
        }
        #[cfg(not(windows))]
        assert_eq!(name(r"/project/a\b", true), Some(r"a\b"));
    }

    #[test]
    fn guest_rejects_absolute_roots_ambiguous_paths_and_parent_traversal() {
        for path in [
            "/",
            "/./",
            "/a/../b",
            "a/../b",
            "a\0b",
            r"a\..\b",
            r"C:project",
            r"C:\",
            r"C:\..\project",
            r"\project",
            r"\\server",
            r"\\server\share",
            r"\\?\UNC\server\share\",
            r"\\?\C:\",
            r"\\.\pipe\demo",
        ] {
            assert!(!valid(path, true), "{path}");
        }
    }

    #[test]
    fn guest_compares_complete_windows_components_across_prefix_spellings() {
        let key = |path| windows_key(path).unwrap();
        let project = key(r"\\?\C:\Work\Project");
        assert!(key("c:/work/project/child").starts_with(&project));
        assert!(!key("c:/work/project2").starts_with(&project));
        assert!(!key("d:/work/project").starts_with(&project));
        assert_eq!(
            key(r"\\server\share\demo"),
            key(r"\\?\UNC\SERVER\share\demo")
        );
        assert!(windows_key("/work/project").is_none());
    }

    #[test]
    fn native_paths_keep_the_platforms_own_semantics() {
        assert!(valid_workspace("workspace"));
        assert!(guest_windows_key("/repo").is_none());
        assert!(!is_absolute("workspace"));
        assert_eq!(file_name("group/project"), Some("project"));
        for path in ["/repo", r"C:\repo", r"\\server\share\repo", r"repo\project"] {
            assert_eq!(absolute(path, false), Path::new(path).is_absolute());
            assert_eq!(
                name(path, false),
                Path::new(path).file_name().unwrap().to_str()
            );
        }
    }
}
