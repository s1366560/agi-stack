//! A Bubblewrap parent must outlive the command. Linux ties PDEATHSIG to
//! the spawning thread, and a Tokio worker may retire after block_in_place.

use super::{Command, ConfinementBackend, ProcessGroupGuard};
use std::io;
use tokio::process::Child;

// Fields are dropped in declaration order. If the request disappears during
// handoff, terminate the process group before Child can reap and free its PID.
pub(super) struct Running {
    pub(super) guard: ProcessGroupGuard,
    pub(super) child: Child,
}

fn start(mut command: Command) -> io::Result<Running> {
    let child = command.spawn()?;
    Ok(Running {
        guard: ProcessGroupGuard::new(child.id()),
        child,
    })
}

pub(super) async fn launch(command: Command, backend: ConfinementBackend) -> io::Result<Running> {
    #[cfg(target_os = "linux")]
    if backend == ConfinementBackend::LinuxBubblewrap {
        return bubblewrap::launch(command).await;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = backend;
    start(command)
}

#[cfg(target_os = "linux")]
mod bubblewrap {
    use super::{io, start, Command, Running};
    use std::sync::OnceLock;
    use tokio::runtime::Handle;
    use tokio::sync::{mpsc, oneshot};

    struct Request {
        runtime: Handle,
        command: Command,
        reply: oneshot::Sender<io::Result<Running>>,
    }

    // Only spawn is serialized. Pipe I/O, reaping, cancellation and timeout
    // remain with the caller. Never fall back to an unconfined command.
    fn start_launcher() -> io::Result<mpsc::Sender<Request>> {
        let (tx, mut rx) = mpsc::channel::<Request>(32);
        std::thread::Builder::new()
            .name("sandbox-bwrap".into())
            .spawn(move || {
                while let Some(request) = rx.blocking_recv() {
                    if request.reply.is_closed() {
                        continue;
                    }
                    let _entered = request.runtime.enter();
                    let _ = request.reply.send(start(request.command));
                }
            })?;
        Ok(tx)
    }

    pub(super) async fn launch(command: Command) -> io::Result<Running> {
        static LAUNCHER: OnceLock<io::Result<mpsc::Sender<Request>>> = OnceLock::new();
        let launcher = LAUNCHER
            .get_or_init(start_launcher)
            .as_ref()
            .map_err(|e| io::Error::new(e.kind(), e.to_string()))?;
        let (reply, rx) = oneshot::channel();
        launcher
            .send(Request {
                runtime: Handle::current(),
                command,
                reply,
            })
            .await
            .map_err(|_| io::Error::other("sandbox launcher unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("sandbox launcher stopped"))?
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::confinement::{build_bwrap_args, probe_bwrap_available, SandboxPolicy};
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn bubblewrap_survives_retirement_of_the_request_thread() {
        if !probe_bwrap_available() {
            return;
        }
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let args = build_bwrap_args(
            &SandboxPolicy::for_workspace(&root),
            &root,
            "/bin/sh",
            &[
                "-c".into(),
                "printf ready; read answer; test \"$answer\" = resume".into(),
            ],
        );
        let mut command = Command::new("bwrap");
        command
            .args(args)
            .process_group(0)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let runtime = tokio::runtime::Handle::current();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let caller = std::thread::spawn(move || {
            runtime.block_on(async {
                let mut running = launch(command, ConfinementBackend::LinuxBubblewrap)
                    .await
                    .unwrap();
                let mut ready = [0; 5];
                running
                    .child
                    .stdout
                    .as_mut()
                    .unwrap()
                    .read_exact(&mut ready)
                    .await
                    .unwrap();
                assert_eq!(&ready, b"ready");
                let _ = tx.send(running);
            });
        });
        let mut running = tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .unwrap()
            .unwrap();
        caller.join().unwrap();
        running
            .child
            .stdin
            .take()
            .unwrap()
            .write_all(b"resume\n")
            .await
            .unwrap();
        let status = tokio::time::timeout(Duration::from_secs(15), running.child.wait())
            .await
            .unwrap()
            .unwrap();
        running.guard.disarm();
        assert!(
            status.success(),
            "sandbox died when the caller thread exited: {status}"
        );
    }
}
