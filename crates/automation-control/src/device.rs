//! A distribution injects one of these into its local execution adapters.
//! Weak links retain neither a retired plugin nor its credentials.
use super::*;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use std::{future::Future, pin::Pin, sync::Weak};

pub type Confirmation<'a> = Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

pub trait Drain: Send + Sync {
    fn drain(&self) -> Confirmation<'_>;
}

#[derive(Default)]
pub(super) struct Drains(Mutex<Vec<Weak<dyn Drain>>>);

impl Drains {
    fn register(&self, port: Arc<dyn Drain>) {
        let mut ports = self.0.lock().expect("automation ports");
        ports.retain(|p| p.strong_count() > 0);
        ports.push(Arc::downgrade(&port));
    }
    async fn confirm(&self, current: Option<&dyn Drain>) -> bool {
        let ports: Vec<_> = self
            .0
            .lock()
            .expect("automation ports")
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        let mut confirmed = true;
        // A standalone native adapter may not have been mounted through the plugin.
        // Never release the same inputs twice when it is already registered.
        if let Some(port) = current {
            if !ports.iter().any(|p| std::ptr::addr_eq(p.as_ref(), port)) {
                confirmed = port.drain().await;
            }
        }
        for port in ports {
            if !port.drain().await {
                confirmed = false;
            }
        }
        confirmed
    }
}

pub struct Device {
    pub control: Control,
    interactive: Mutex<BTreeMap<String, Arc<Control>>>,
    directory: Option<PathBuf>,
    browsers: Drains,
    native: Drains,
}

impl Default for Device {
    fn default() -> Self {
        Self {
            control: Control::new(true),
            interactive: Mutex::default(),
            directory: None,
            browsers: Drains::default(),
            native: Drains::default(),
        }
    }
}

pub struct NativeTicket {
    device: u32,
    browsers: Option<Vec<(Weak<Control>, u32)>>,
}

impl Control {
    /// Each retained revision can have its own bridge and input state.
    /// Only wait for peers on the selected browser, including the caller.
    pub async fn drain_peers(&self, current: &dyn Drain) -> bool {
        self.peers.confirm(Some(current)).await
    }
}

impl Device {
    pub fn register_browser(&self, port: Arc<dyn Drain>) {
        self.browsers.register(port);
    }
    pub fn register_browser_for(&self, target: &Control, port: Arc<dyn Drain>) {
        target.peers.register(port.clone());
        self.register_browser(port);
    }

    pub async fn drain_native_including(&self, current: &dyn Drain) -> bool {
        self.native.confirm(Some(current)).await
    }

    pub fn register_native(&self, port: Arc<dyn Drain>) {
        self.native.register(port);
    }
    pub async fn drain_browsers(&self) -> bool {
        self.browsers.confirm(None).await
    }
    pub async fn drain_native(&self) -> bool {
        self.native.confirm(None).await
    }

    /// Discover paused bridges before either plugin is mounted. An unreadable
    /// inventory must never silently grant input to a fresh process.
    pub fn persistent(data_dir: &Path) -> Self {
        let directory = data_dir.join("automation");
        let mut device = Device {
            control: latch::Latch::load(directory.join("computer")),
            directory: Some(directory.clone()),
            ..Default::default()
        };
        let load = || -> std::io::Result<()> {
            fs::create_dir_all(&directory)?;
            if !fs::symlink_metadata(&directory)?.is_dir() {
                return Err(std::io::Error::other("not a directory"));
            }
            for file in fs::read_dir(&directory)? {
                let name = file?.file_name();
                let Some(key) = name.to_str().filter(|key| key.starts_with("browser-")) else {
                    continue;
                };
                device.interactive.lock().expect("browser controls").insert(
                    key.into(),
                    Arc::new(latch::Latch::load(directory.join(key))),
                );
            }
            Ok(())
        };
        if load().is_err() {
            let state = device.control.state.get_mut().expect("new device");
            state.receipt.status = AutomationStatus::Unconfirmed;
            state.owner = Some(String::new());
        }
        device
    }

    pub fn browser(&self, endpoint: &str, manual: bool) -> Arc<Control> {
        if !manual {
            return Arc::new(Control::new(false));
        }
        let key = latch::browser_key(endpoint);
        self.interactive
            .lock()
            .expect("interactive browsers")
            .entry(key.clone())
            .or_insert_with(|| {
                Arc::new(match &self.directory {
                    Some(dir) => latch::Latch::load(dir.join(key)),
                    None => Control::new(true),
                })
            })
            .clone()
    }

    /// A native key event can follow changing focus. Unless a backend proves
    /// that it has no interactive window, block native writes during takeover.
    pub fn native_ticket(&self) -> Option<NativeTicket> {
        let device = self.control.ticket()?;
        let browsers = self
            .interactive
            .lock()
            .expect("interactive browsers")
            .values()
            .map(|gate| Some((Arc::downgrade(gate), gate.ticket()?)))
            .collect();
        Some(NativeTicket { device, browsers })
    }

    pub fn admit_native(
        &self,
        ticket: &NativeTicket,
        writes: bool,
    ) -> Option<Vec<OwnedRwLockReadGuard<()>>> {
        let mut permits = vec![self.control.admit(ticket.device)?];
        if writes {
            let bound = ticket.browsers.as_ref()?;
            let active: Vec<_> = self
                .interactive
                .lock()
                .expect("interactive browsers")
                .values()
                .cloned()
                .collect();
            if active.len() != bound.len() {
                return None;
            }
            for (gate, (prior, revision)) in active.into_iter().zip(bound) {
                if !Arc::ptr_eq(&gate, &prior.upgrade()?) {
                    return None;
                }
                permits.push(gate.admit(*revision)?);
            }
        }
        Some(permits)
    }

    pub fn interactive_paused(&self) -> bool {
        self.interactive
            .lock()
            .expect("interactive browsers")
            .values()
            .any(|gate| gate.ticket().is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn change(control: &Control, pause: bool) {
        let actor = ("site".to_owned(), "owner".to_owned());
        let state = control.status(&actor, true);
        let cmd = AutomationRequest {
            target_id: state.target_id,
            expected_revision: state.revision,
            operation_id: uuid::Uuid::new_v4().to_string(),
            pause,
        };
        control.apply(actor, cmd, || async { true }).await.unwrap();
    }

    #[tokio::test]
    async fn browser_takeover_checks_retained_bridges_once_without_touching_another_target() {
        use std::sync::atomic::{AtomicU32, Ordering};

        struct Bridge(bool, AtomicU32);
        impl Drain for Bridge {
            fn drain(&self) -> Confirmation<'_> {
                self.1.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { self.0 })
            }
        }

        let device = Device::default();
        let browser = device.browser("one", true);
        let current = Arc::new(Bridge(true, AtomicU32::new(0)));
        let retained = Arc::new(Bridge(false, AtomicU32::new(0)));
        let unrelated = Arc::new(Bridge(false, AtomicU32::new(0)));
        device.register_browser_for(&browser, current.clone());
        device.register_browser_for(&device.browser("one", true), retained.clone());
        device.register_browser_for(&device.browser("two", true), unrelated.clone());
        assert!(!browser.drain_peers(current.as_ref()).await);
        assert_eq!(current.1.load(Ordering::SeqCst), 1);
        assert_eq!(retained.1.load(Ordering::SeqCst), 1);
        assert_eq!(unrelated.1.load(Ordering::SeqCst), 0);
        drop(retained);
        assert!(browser.drain_peers(current.as_ref()).await);
        assert!(!device.drain_browsers().await);
        assert_eq!(unrelated.1.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn independent_pauses_never_release_each_other_or_stale_native_writes() {
        let device = Device::default();
        let private = device.browser("private", false);
        let chrome = device.browser("chrome", true);
        let other = device.browser("edge", true);
        let prior = device.native_ticket().unwrap();
        change(&private, true).await;
        assert!(device.admit_native(&prior, true).is_some());
        change(&chrome, true).await;
        assert!(device.admit_native(&prior, true).is_none());
        assert!(device.admit_native(&prior, false).is_some());
        assert!(other.ticket().is_some());
        change(&device.control, true).await;
        assert!(device.native_ticket().is_none());
        change(&device.control, false).await;
        assert!(device.interactive_paused());
        let during = device.native_ticket().unwrap();
        assert!(device.admit_native(&during, true).is_none());
        change(&chrome, false).await;
        assert!(device.admit_native(&prior, true).is_none());
        assert!(device.admit_native(&during, true).is_none());
        assert!(device
            .admit_native(&device.native_ticket().unwrap(), true)
            .is_some());
        assert!(private.ticket().is_none());
    }
}
