//! Prepare Landlock rules in the parent. The post-fork hook uses only
//! async-signal-safe syscalls. The stdio process group owns all descendants.
use super::Command;
use std::{
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
};

// Stable UAPI in linux/landlock.h. Use only the access bits supported by
// this kernel. The desktop executables and workspaces are read-only.
const EXECUTE: u64 = 1;
const WRITE_FILE: u64 = 2;
const READ_FILE: u64 = 4;
const READ_DIR: u64 = 8;
const REMOVE_DIR: u64 = 1 << 4;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_DIR: u64 = 1 << 7;
const MAKE_REG: u64 = 1 << 8;
const TRUNCATE: u64 = 1 << 14;
const CONNECT_TCP: u64 = 2;

#[repr(C)]
struct Rules {
    files: u64,
    net: u64,
}
#[repr(C, packed)]
struct PathRule {
    allow: u64,
    parent: i32,
}
#[repr(C)]
struct PortRule {
    allow: u64,
    port: u64,
}

fn allow_path(fd: &File, path: &Path, additional: u64) -> io::Result<()> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let allow = READ_FILE
        | additional
        | if file.metadata()?.is_dir() {
            READ_DIR
        } else {
            0
        };
    let rule = PathRule {
        allow,
        parent: file.as_raw_fd(),
    };
    // SAFETY: rule and both descriptors remain live until the kernel copies the rule.
    if unsafe { libc::syscall(libc::SYS_landlock_add_rule, fd.as_raw_fd(), 1, &rule, 0u32) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn prepare(
    port: Option<u16>,
    reads: &[PathBuf],
    scratch: Option<&Path>,
) -> io::Result<Option<File>> {
    // SAFETY: the ABI query takes a null pointer and zero length.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<Rules>(),
            0usize,
            1u32,
        )
    };
    if abi < 1 {
        let e = io::Error::last_os_error();
        // Older kernels and some container hosts provide no Landlock ABI.
        return match e.raw_os_error() {
            Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EPERM) => Ok(None),
            _ => Err(e),
        };
    }
    let bits = match abi {
        1 => 13,
        2 => 14,
        3 | 4 => 15,
        _ => 16,
    };
    let rules = Rules {
        files: (1 << bits) - 1,
        net: if abi >= 4 { 3 } else { 0 },
    };
    let size = if abi >= 4 {
        std::mem::size_of::<Rules>()
    } else {
        std::mem::size_of::<u64>()
    };
    // SAFETY: size is bounded by the initialized Rules object. Successful
    // calls transfer ownership of exactly one fresh ruleset descriptor.
    let raw = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &rules, size, 0u32) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { File::from_raw_fd(raw as i32) };
    for path in [
        "/usr",
        "/lib",
        "/lib64",
        "/bin",
        "/etc/ld.so.cache",
        "/etc/localtime",
        "/etc/hosts",
        "/etc/resolv.conf",
        "/etc/nsswitch.conf",
        "/etc/ssl",
        "/dev/urandom",
    ] {
        let exec = if path.starts_with("/etc") || path.starts_with("/dev") {
            0
        } else {
            EXECUTE
        };
        allow_path(&fd, Path::new(path), exec)?;
    }
    allow_path(&fd, Path::new("/dev/null"), WRITE_FILE)?;
    if let Some(dir) = scratch {
        let writes = WRITE_FILE | MAKE_DIR | MAKE_REG | REMOVE_FILE | REMOVE_DIR | TRUNCATE;
        allow_path(&fd, dir, writes & rules.files)?;
    }
    for (index, path) in reads.iter().enumerate() {
        // LSP's first read-only grant is the leased source tree, not a
        // directory from which a tool should discover executables.
        let exec = if index == 0 && port.is_none() {
            0
        } else {
            EXECUTE
        };
        allow_path(&fd, path, exec)?;
    }
    // LSP has no TCP access. The browser bridge can connect to its chosen
    // TCP port only. The user-supplied URL was separately checked for loopback.
    if let Some(port) = port.filter(|_| abi >= 4) {
        let rule = PortRule {
            allow: CONNECT_TCP,
            port: port.into(),
        };
        // SAFETY: The typed rule matches LANDLOCK_RULE_NET_PORT in ABI 4.
        if unsafe { libc::syscall(libc::SYS_landlock_add_rule, fd.as_raw_fd(), 2, &rule, 0u32) } < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(Some(fd))
}

pub(super) fn restrict(
    cmd: &mut Command,
    port: Option<u16>,
    reads: &[PathBuf],
    scratch: Option<&Path>,
) -> io::Result<()> {
    let rules = prepare(port, reads, scratch)?;
    // SAFETY: no heap allocation, locks or callbacks in the child.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0
            {
                return Err(io::Error::last_os_error());
            }
            for (resource, maximum) in [
                (libc::RLIMIT_CORE, 0),
                (libc::RLIMIT_NOFILE, 1024),
                (libc::RLIMIT_FSIZE, 64 * 1024 * 1024),
            ] {
                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(resource, &mut limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
                limit.rlim_cur = limit.rlim_cur.min(maximum);
                limit.rlim_max = limit.rlim_cur;
                if libc::setrlimit(resource, &limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if let Some(fd) = &rules {
                if libc::syscall(libc::SYS_landlock_restrict_self, fd.as_raw_fd(), 0u32) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(())
}

#[tokio::test]
async fn launcher_applies_process_limits_and_kernel_file_policy() {
    let mut cmd = Command::new("/bin/sh");
    let root = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let target = root.path().join("probe");
    let reads = [root.path().to_owned()];
    let landlock = prepare(None, &reads, Some(scratch.path()))
        .unwrap()
        .is_some();
    restrict(&mut cmd, None, &reads, Some(scratch.path())).unwrap();
    let output = cmd
        .args([
            "-c",
            r#"ulimit -c; ulimit -n
            mkdir "$2/worker" && echo ready > "$2/worker/flag" || exit 2
            echo check > "$1""#,
            "test",
        ])
        .arg(&target)
        .arg(scratch.path())
        .output()
        .await
        .unwrap();
    let limits = String::from_utf8(output.stdout).unwrap();
    let mut lines = limits.lines();
    assert_eq!(lines.next(), Some("0"));
    assert!(lines.next().unwrap().parse::<u64>().unwrap() <= 1024);
    assert_eq!(
        std::fs::read_to_string(scratch.path().join("worker/flag")).unwrap(),
        "ready\n"
    );
    if landlock {
        assert!(!output.status.success());
        assert!(!target.exists());
    }
}
