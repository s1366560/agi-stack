//! Native Linux X11 ICCCM `CLIPBOARD` selection owner and reader built on
//! `x11rb` (zero `xclip` subprocess spawning).

#[cfg(target_os = "linux")]
pub use linux_clipboard::X11ClipboardEngine;

#[cfg(target_os = "linux")]
mod linux_clipboard {
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{
        self, Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
        SelectionNotifyEvent, Window, WindowClass,
    };
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_millis(500);
    const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;

    fn intern_create(conn: &RustConnection, name: &[u8]) -> Result<Atom, String> {
        conn.intern_atom(false, name)
            .map_err(|e| format!("intern_atom send failed: {e}"))?
            .reply()
            .map(|r| r.atom)
            .map_err(|e| format!("intern_atom reply failed: {e}"))
    }

    struct ClipboardShared {
        owned_text: Option<String>,
        pending_claim: bool,
        pending_clear: bool,
    }

    struct ClipboardAtoms {
        clipboard: Atom,
        targets: Atom,
        utf8_string: Atom,
        text_atom: Atom,
        timestamp: Atom,
    }

    /// Native `x11rb` ICCCM `CLIPBOARD` selection owner and reader (zero `xclip`).
    pub struct X11ClipboardEngine {
        owner_window: Window,
        shared: Arc<StdMutex<ClipboardShared>>,
        stop: Arc<AtomicBool>,
        wake_tx: UnixStream,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for X11ClipboardEngine {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = self.wake_tx.write_all(&[1]);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    impl X11ClipboardEngine {
        pub fn start() -> Result<Self, String> {
            let (conn, screen) = RustConnection::connect(None)
                .map_err(|e| format!("X11 clipboard connect failed: {e}"))?;
            let root = conn.setup().roots[screen].root;
            let owner_window = conn
                .generate_id()
                .map_err(|e| format!("clipboard generate_id failed: {e}"))?;
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                owner_window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .map_err(|e| format!("clipboard create_window failed: {e}"))?
            .check()
            .map_err(|e| format!("clipboard create_window rejected: {e}"))?;

            let atoms = ClipboardAtoms {
                clipboard: intern_create(&conn, b"CLIPBOARD")?,
                targets: intern_create(&conn, b"TARGETS")?,
                utf8_string: intern_create(&conn, b"UTF8_STRING")?,
                text_atom: intern_create(&conn, b"TEXT")?,
                timestamp: intern_create(&conn, b"TIMESTAMP")?,
            };

            let (wake_tx, wake_rx) =
                UnixStream::pair().map_err(|e| format!("clipboard wakeup pipe failed: {e}"))?;
            let _ = wake_rx.set_nonblocking(true);
            let _ = wake_tx.set_nonblocking(true);

            let shared = Arc::new(StdMutex::new(ClipboardShared {
                owned_text: None,
                pending_claim: false,
                pending_clear: false,
            }));
            let stop = Arc::new(AtomicBool::new(false));
            let shared_bg = Arc::clone(&shared);
            let stop_bg = Arc::clone(&stop);

            let thread = thread::Builder::new()
                .name("agistack-x11-clip".into())
                .spawn(move || {
                    run_clipboard_owner_loop(
                        conn,
                        owner_window,
                        atoms,
                        shared_bg,
                        stop_bg,
                        wake_rx,
                    );
                })
                .map_err(|e| format!("failed to spawn X11 clipboard thread: {e}"))?;

            Ok(Self {
                owner_window,
                shared,
                stop,
                wake_tx,
                thread: Some(thread),
            })
        }

        pub fn write_text(&self, text: &str) -> Result<(), String> {
            {
                let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                st.owned_text = Some(text.to_string());
                st.pending_claim = true;
                st.pending_clear = false;
            }
            let _ = (&self.wake_tx).write_all(&[1]);
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                let pending = self
                    .shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pending_claim;
                if !pending {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        }

        pub fn clear(&self) -> Result<(), String> {
            {
                let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                st.owned_text = None;
                st.pending_claim = false;
                st.pending_clear = true;
            }
            let _ = (&self.wake_tx).write_all(&[1]);
            Ok(())
        }

        pub fn read_text(&self) -> Result<Option<String>, String> {
            let (conn, screen) = RustConnection::connect(None)
                .map_err(|e| format!("X11 clipboard reader connect failed: {e}"))?;
            let root = conn.setup().roots[screen].root;
            let clipboard = intern_create(&conn, b"CLIPBOARD")?;
            let owner = conn
                .get_selection_owner(clipboard)
                .map_err(|e| format!("get_selection_owner failed: {e}"))?
                .reply()
                .map_err(|e| format!("get_selection_owner reply failed: {e}"))?
                .owner;
            if owner == x11rb::NONE {
                return Ok(None);
            }
            if owner == self.owner_window {
                return Ok(self
                    .shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .owned_text
                    .clone());
            }

            let utf8_string = intern_create(&conn, b"UTF8_STRING")?;
            let prop = intern_create(&conn, b"AGISTACK_CLIPBOARD_DATA")?;
            let incr = intern_create(&conn, b"INCR")?;
            let reader_win = conn
                .generate_id()
                .map_err(|e| format!("reader generate_id failed: {e}"))?;
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                reader_win,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .map_err(|e| format!("reader create_window failed: {e}"))?
            .check()
            .map_err(|e| format!("reader create_window rejected: {e}"))?;

            let result =
                request_selection_text(&conn, reader_win, clipboard, utf8_string, prop, incr)
                    .or_else(|_| {
                        request_selection_text(
                            &conn,
                            reader_win,
                            clipboard,
                            AtomEnum::STRING.into(),
                            prop,
                            incr,
                        )
                    });
            let _ = conn.destroy_window(reader_win);
            let _ = conn.flush();
            result
        }
    }

    fn request_selection_text(
        conn: &RustConnection,
        reader_win: Window,
        clipboard: Atom,
        target: Atom,
        prop: Atom,
        incr: Atom,
    ) -> Result<Option<String>, String> {
        conn.convert_selection(reader_win, clipboard, target, prop, x11rb::CURRENT_TIME)
            .map_err(|e| format!("convert_selection failed: {e}"))?;
        let _ = conn.flush();

        let deadline = Instant::now() + CLIPBOARD_READ_TIMEOUT;
        let x_fd = conn.stream().as_raw_fd();
        loop {
            while let Some(ev) = conn
                .poll_for_event()
                .map_err(|e| format!("clipboard poll failed: {e}"))?
            {
                if let Event::SelectionNotify(sn) = ev {
                    if sn.requestor != reader_win || sn.selection != clipboard {
                        continue;
                    }
                    if sn.property == x11rb::NONE {
                        return Err("selection conversion rejected".into());
                    }
                    let reply = conn
                        .get_property(
                            true,
                            reader_win,
                            prop,
                            AtomEnum::ANY,
                            0,
                            (MAX_CLIPBOARD_BYTES / 4) as u32,
                        )
                        .map_err(|e| format!("clipboard get_property failed: {e}"))?
                        .reply()
                        .map_err(|e| format!("clipboard get_property reply failed: {e}"))?;
                    if reply.type_ == incr {
                        return Ok(None);
                    }
                    return Ok(Some(String::from_utf8_lossy(&reply.value).into_owned()));
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("X11 clipboard read timed out".into());
            }
            let mut pfd = libc::pollfd {
                fd: x_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout_ms = remaining.as_millis().min(100) as libc::c_int;
            let _ = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        }
    }

    fn run_clipboard_owner_loop(
        conn: RustConnection,
        owner_window: Window,
        atoms: ClipboardAtoms,
        shared: Arc<StdMutex<ClipboardShared>>,
        stop: Arc<AtomicBool>,
        mut wake_rx: UnixStream,
    ) {
        let ClipboardAtoms {
            clipboard,
            targets,
            utf8_string,
            text_atom,
            timestamp,
        } = atoms;
        let x_fd = conn.stream().as_raw_fd();
        let wake_fd = wake_rx.as_raw_fd();

        while !stop.load(Ordering::SeqCst) {
            let (do_claim, do_clear) = {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                let claim = st.pending_claim;
                let clear = st.pending_clear;
                st.pending_claim = false;
                st.pending_clear = false;
                (claim, clear)
            };
            if do_claim {
                let _ = conn.set_selection_owner(owner_window, clipboard, x11rb::CURRENT_TIME);
                let _ = conn.flush();
            } else if do_clear {
                let _ = conn.set_selection_owner(x11rb::NONE, clipboard, x11rb::CURRENT_TIME);
                let _ = conn.flush();
            }

            loop {
                match conn.poll_for_event() {
                    Ok(Some(Event::SelectionClear(_))) => {
                        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                        st.owned_text = None;
                    }
                    Ok(Some(Event::SelectionRequest(req))) => {
                        let prop = if req.property == x11rb::NONE {
                            req.target
                        } else {
                            req.property
                        };
                        let owned = shared
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .owned_text
                            .clone();
                        let reply_prop = if let Some(payload) = owned {
                            if req.target == targets {
                                let supported: [u32; 5] = [
                                    targets,
                                    utf8_string,
                                    AtomEnum::STRING.into(),
                                    text_atom,
                                    timestamp,
                                ];
                                if conn
                                    .change_property32(
                                        PropMode::REPLACE,
                                        req.requestor,
                                        prop,
                                        AtomEnum::ATOM,
                                        &supported,
                                    )
                                    .is_ok()
                                {
                                    prop
                                } else {
                                    x11rb::NONE
                                }
                            } else if req.target == utf8_string
                                || req.target == u32::from(AtomEnum::STRING)
                                || req.target == text_atom
                            {
                                if conn
                                    .change_property8(
                                        PropMode::REPLACE,
                                        req.requestor,
                                        prop,
                                        req.target,
                                        payload.as_bytes(),
                                    )
                                    .is_ok()
                                {
                                    prop
                                } else {
                                    x11rb::NONE
                                }
                            } else if req.target == timestamp {
                                let ts: [u32; 1] = [req.time];
                                if conn
                                    .change_property32(
                                        PropMode::REPLACE,
                                        req.requestor,
                                        prop,
                                        AtomEnum::INTEGER,
                                        &ts,
                                    )
                                    .is_ok()
                                {
                                    prop
                                } else {
                                    x11rb::NONE
                                }
                            } else {
                                x11rb::NONE
                            }
                        } else {
                            x11rb::NONE
                        };
                        let notify = SelectionNotifyEvent {
                            response_type: xproto::SELECTION_NOTIFY_EVENT,
                            sequence: 0,
                            time: req.time,
                            requestor: req.requestor,
                            selection: req.selection,
                            target: req.target,
                            property: reply_prop,
                        };
                        let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
                        let _ = conn.flush();
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => return,
                }
            }

            let mut fds = [
                libc::pollfd {
                    fd: x_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 250) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if fds[1].revents & libc::POLLIN != 0 {
                let mut drain = [0u8; 32];
                let _ = wake_rx.read(&mut drain);
            }
            if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                break;
            }
        }
        let _ = conn.destroy_window(owner_window);
        let _ = conn.flush();
    }
}
