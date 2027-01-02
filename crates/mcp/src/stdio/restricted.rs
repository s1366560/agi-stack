//! Linux signed stdio program launcher. Pass a snapshot of authenticated bytes
//! to bubblewrap, never the package path. No host mounts, network or inherited
//! environment. Missing namespaces, tools, or resource limits fail the launch.
use super::{Command, McpError};

pub(super) fn command(program: &str, hash: &str) -> Result<Command, McpError> {
    #[cfg(target_os = "linux")]
    {
        linux::command(program, hash)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (program, hash);
        Err(McpError::Disconnected(
            "restricted stdio is unavailable".into(),
        ))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Seek, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    const MAX: u64 = 48 * 1024 * 1024;

    fn snapshot(program: &Path, hash: &str) -> Result<File, McpError> {
        let invalid = || McpError::Disconnected("invalid restricted sidecar executable".into());
        if !program.is_absolute() || !program.is_file() {
            return Err(invalid());
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(program)?;
        if !file.metadata()?.is_file() {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        file.take(MAX + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX as usize
            || !bytes.starts_with(b"\x7fELF")
            || format!("{:x}", Sha256::digest(&bytes)) != hash
        {
            return Err(invalid());
        }
        descriptor(&bytes)
    }

    fn descriptor(bytes: &[u8]) -> Result<File, McpError> {
        // SAFETY: The name is a constant C string. Transfer ownership of
        // the fresh descriptor only on success and close it on every error.
        let fd = unsafe { libc::memfd_create(c"agistack-stdio".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut image = unsafe { File::from_raw_fd(fd) };
        image.write_all(bytes)?;
        image.rewind()?;
        Ok(image)
    }

    // Install the filter only inside the worker. RLIMIT_NPROC counts all
    // processes belonging to the desktop user, including unrelated programs.
    // Linux seccomp_data starts with the syscall number and audit arch.
    fn process_filter() -> Result<File, McpError> {
        let arch = match std::env::consts::ARCH {
            "x86_64" => 0xc000003e,
            "aarch64" => 0xc00000b7,
            _ => {
                return Err(McpError::Disconnected(
                    "unsupported restricted program architecture".into(),
                ))
            }
        };
        let mut program = Vec::new();
        // sock_filter is two bytes of opcode, two jump offsets and a u32.
        let mut instruction = |code: u16, yes: u8, no: u8, value: u32| {
            program.extend(code.to_ne_bytes());
            program.extend([yes, no]);
            program.extend(value.to_ne_bytes());
        };
        const LOAD_WORD: u16 = 0x20;
        const JEQ: u16 = 0x15;
        const RET: u16 = 0x06;
        instruction(LOAD_WORD, 0, 0, 4);
        instruction(JEQ, 1, 0, arch);
        instruction(RET, 0, 0, libc::SECCOMP_RET_KILL_PROCESS);
        instruction(LOAD_WORD, 0, 0, 0);
        #[cfg(target_arch = "x86_64")]
        instruction(0x54, 0, 0, !0x4000_0000); // AND away the x32 syscall marker.
        for syscall in [
            libc::SYS_clone,
            libc::SYS_clone3,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_fork,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_vfork,
            libc::SYS_socket,
            libc::SYS_socketpair,
            libc::SYS_io_uring_setup,
        ] {
            instruction(JEQ, 0, 1, syscall as u32);
            instruction(RET, 0, 0, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32);
        }
        instruction(RET, 0, 0, libc::SECCOMP_RET_ALLOW);
        descriptor(&program)
    }

    pub(super) fn command(program: &str, hash: &str) -> Result<Command, McpError> {
        let image = snapshot(Path::new(program), hash)?;
        let filter = process_filter()?;
        let mut cmd = Command::new("/usr/bin/bwrap");
        cmd.env_clear().current_dir("/").args([
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--new-session",
            "--die-with-parent",
            "--clearenv",
            "--cap-drop",
            "ALL",
            "--seccomp",
            &filter.as_raw_fd().to_string(),
            "--perms",
            "0555",
            "--ro-bind-data",
            &image.as_raw_fd().to_string(),
            "/worker",
            "--remount-ro",
            "/",
            "--chdir",
            "/",
            "--",
            "/worker",
        ]);
        // SAFETY: Only async-signal-safe syscalls run between fork and exec.
        // The descriptor is inherited by this child alone. The namespace
        // launcher consumes it and closes all non-stdio FDs before exec.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(image.as_raw_fd(), libc::F_SETFD, 0) < 0
                    || libc::fcntl(filter.as_raw_fd(), libc::F_SETFD, 0) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                for (resource, value) in [
                    (libc::RLIMIT_CORE, 0),
                    (libc::RLIMIT_CPU, 60),
                    (libc::RLIMIT_AS, 512 * 1024 * 1024),
                    (libc::RLIMIT_FSIZE, MAX as libc::rlim_t),
                    (libc::RLIMIT_NOFILE, 64),
                ] {
                    let mut limit = libc::rlimit {
                        rlim_cur: 0,
                        rlim_max: 0,
                    };
                    if libc::getrlimit(resource, &mut limit) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    limit.rlim_cur = limit.rlim_cur.min(value);
                    limit.rlim_max = limit.rlim_cur;
                    if libc::setrlimit(resource, &limit) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        Ok(cmd)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::stdio::program_sha256;

    #[test]
    fn refuses_wrong_digest_and_path_before_launch() {
        assert!(command("app", "anything").is_err());
        assert!(command("/usr/bin/true", &"0".repeat(64)).is_err());
        assert!(command("/dev/null", &"0".repeat(64)).is_err());
    }

    #[tokio::test]
    #[ignore = "requires bubblewrap, Linux namespaces and a static probe"]
    async fn executes_only_verified_bytes_without_host_access() {
        let path = std::env::var("AGISTACK_RESTRICTED_PROBE").unwrap();
        let hash = program_sha256(std::path::Path::new(&path)).unwrap();
        let mut cmd = command(&path, &hash).unwrap();
        let out = cmd.process_group(0).output().await.unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, b"isolated\n");
    }
}
