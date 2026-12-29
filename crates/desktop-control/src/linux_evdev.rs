//! Opt-in Linux `/dev/input/event*` physical HID takeover and Escape monitor.
//!
//! Strictly verifies each candidate device's `/sys/class/input/eventN/device`
//! canonical path under `/sys/devices` and `id/bustype` hex constant against
//! real physical HID buses, rejecting `BUS_VIRTUAL` (`0x0006`) and any virtual
//! or spoofed `uinput` ancestry. Degrades gracefully when the process lacks
//! `input` group permissions.

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use crate::driver::{CursorPoint, HardwareActivityCounters};

// Verified against `/usr/include/linux/input.h` and `/usr/include/linux/input-event-codes.h`.
pub const BUS_PCI: u16 = 0x0001;
pub const BUS_USB: u16 = 0x0003;
pub const BUS_BLUETOOTH: u16 = 0x0005;
pub const BUS_VIRTUAL: u16 = 0x0006;
pub const BUS_I8042: u16 = 0x0011;
pub const BUS_I2C: u16 = 0x0018;
pub const BUS_SPI: u16 = 0x001C;
pub const BUS_RMI: u16 = 0x001D;
pub const BUS_INTEL_ISHTP: u16 = 0x001F;
pub const BUS_AMD_SFH: u16 = 0x0020;

pub const EV_SYN: u16 = 0x0000;
pub const EV_KEY: u16 = 0x0001;
pub const EV_REL: u16 = 0x0002;
pub const EV_ABS: u16 = 0x0003;
pub const KEY_ESC: u16 = 1;

const BTN_MOUSE_FIRST: u16 = 0x0110;
const BTN_MOUSE_LAST: u16 = 0x011F;
const BTN_DIGI_FIRST: u16 = 0x0140;
const BTN_DIGI_LAST: u16 = 0x014F;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const INPUT_CHAR_MAJOR: u32 = 13;
const FALLBACK_POLL_TIMEOUT_MS: libc::c_int = 100;

/// Opt-in environment toggle enabling physical `/dev/input/event*` monitoring.
pub const EVDEV_OPT_IN_ENV_VAR: &str = "AGISTACK_WAYLAND_EVDEV_MONITOR";

const VIRTUAL_NAME_MARKERS: &[&str] = &[
    "virtual",
    "uinput",
    "synthetic",
    "echo",
    "loopback",
    "ydotool",
    "dotool",
    "agistack",
];
const FORBIDDEN_SYSFS_PREFIXES: &[&str] = &["virtual", "virtio", "vhci_hcd", "dummy_hcd"];

/// Verified physical Linux evdev candidate discovered via sysfs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvdevDeviceCandidate {
    pub event_name: String,
    pub dev_path: PathBuf,
    pub sysfs_device_path: PathBuf,
    pub bus_type: u16,
    pub name: String,
}

/// Decoded physical HID input event (never records or logs typed characters).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvdevEvent {
    MouseMotion,
    MouseButton { code: u16, pressed: bool },
    Key { code: u16, pressed: bool },
    Escape { pressed: bool },
}

/// Snapshot of physical HID activity counters and monitor state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EvdevCountersSnapshot {
    pub mouse_events: u64,
    pub key_events: u64,
    pub escape_presses: u64,
    pub active_devices: usize,
    pub enabled: bool,
}

/// Parses a sysfs `id/bustype` hex string (e.g. `"0003"` or `"0x0018"`).
pub fn parse_bus_type_hex(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty() || hex.len() > 4 {
        return None;
    }
    u16::from_str_radix(hex, 16).ok()
}

const ALLOWED_PHYSICAL_BUSES: &[u16] = &[
    BUS_PCI,
    BUS_USB,
    BUS_BLUETOOTH,
    BUS_I8042,
    BUS_I2C,
    BUS_SPI,
    BUS_RMI,
    BUS_INTEL_ISHTP,
    BUS_AMD_SFH,
];

fn has_numeric_suffix(part: &str, prefix: &str) -> bool {
    part.strip_prefix(prefix)
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Verifies that `bus_type`, `canonical_sysfs_device` ancestry under
/// `sysfs_devices_root`, and `device_name` all prove a real physical HID
/// transport (strictly rejecting `BUS_VIRTUAL` `0x0006` and spoofed `uinput`).
pub fn is_verified_physical_bus(
    bus_type: u16,
    canonical_sysfs_device: &Path,
    sysfs_devices_root: &Path,
    device_name: &str,
) -> bool {
    if bus_type == BUS_VIRTUAL || !ALLOWED_PHYSICAL_BUSES.contains(&bus_type) {
        return false;
    }
    let lower_name = device_name.trim().to_ascii_lowercase();
    if lower_name.is_empty() || VIRTUAL_NAME_MARKERS.iter().any(|m| lower_name.contains(m)) {
        return false;
    }
    let Ok(rel) = canonical_sysfs_device.strip_prefix(sysfs_devices_root) else {
        return false;
    };
    let mut matched_transport = false;
    for component in rel.components() {
        let Some(part) = component.as_os_str().to_str() else {
            return false;
        };
        let lower_part = part.to_ascii_lowercase();
        if FORBIDDEN_SYSFS_PREFIXES
            .iter()
            .any(|p| lower_part.starts_with(p))
        {
            return false;
        }
        matched_transport |= match bus_type {
            BUS_USB => has_numeric_suffix(&lower_part, "usb"),
            BUS_BLUETOOTH => lower_part == "bluetooth" || has_numeric_suffix(&lower_part, "hci"),
            BUS_I8042 => lower_part == "i8042" || has_numeric_suffix(&lower_part, "serio"),
            BUS_I2C => has_numeric_suffix(&lower_part, "i2c-"),
            BUS_SPI => has_numeric_suffix(&lower_part, "spi"),
            BUS_PCI => lower_part.starts_with("pci"),
            BUS_RMI | BUS_INTEL_ISHTP | BUS_AMD_SFH => ["pci", "i2c-", "rmi", "hid", "lnxsystm"]
                .iter()
                .any(|p| lower_part.starts_with(p)),
            _ => false,
        };
    }
    matched_transport
}

fn parse_event_index(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("event")?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse::<u32>().ok())
        .flatten()
}

/// Scans `sysfs_root/class/input/event*` and `dev_input_root/event*`, returning
/// only devices whose canonical `/sys/devices` ancestry and `id/bustype` match
/// a verified physical HID bus.
pub fn scan_physical_evdev_devices(
    sysfs_root: &Path,
    dev_input_root: &Path,
) -> Vec<EvdevDeviceCandidate> {
    let Ok(entries) = fs::read_dir(sysfs_root.join("class/input")) else {
        return Vec::new();
    };
    let devices_root_raw = sysfs_root.join("devices");
    let devices_root = fs::canonicalize(&devices_root_raw).unwrap_or(devices_root_raw);
    let mut found: Vec<(u32, EvdevDeviceCandidate)> = entries
        .flatten()
        .filter_map(|entry| {
            let event_name = entry.file_name().to_str()?.to_owned();
            let event_idx = parse_event_index(&event_name)?;
            let dev_path = dev_input_root.join(&event_name);
            if fs::symlink_metadata(&dev_path)
                .ok()?
                .file_type()
                .is_symlink()
            {
                return None;
            }
            let canonical_device = fs::canonicalize(entry.path().join("device")).ok()?;
            let bus_type =
                parse_bus_type_hex(&fs::read_to_string(canonical_device.join("id/bustype")).ok()?)?;
            let name = fs::read_to_string(canonical_device.join("name"))
                .ok()?
                .trim()
                .to_string();
            is_verified_physical_bus(bus_type, &canonical_device, &devices_root, &name).then_some((
                event_idx,
                EvdevDeviceCandidate {
                    event_name,
                    dev_path,
                    sysfs_device_path: canonical_device,
                    bus_type,
                    name,
                },
            ))
        })
        .collect();
    found.sort_by_key(|(idx, _)| *idx);
    found.into_iter().map(|(_, candidate)| candidate).collect()
}

/// Parses one Linux `libc::input_event` record directly from the target C ABI layout.
pub fn parse_linux_input_event(bytes: &[u8]) -> Option<EvdevEvent> {
    if bytes.len() < std::mem::size_of::<libc::input_event>() {
        return None;
    }
    // SAFETY: `bytes.len() >= size_of::<libc::input_event>()` and `libc::input_event`
    // is a plain-old-data C struct of integer fields.
    let ev = unsafe { bytes.as_ptr().cast::<libc::input_event>().read_unaligned() };
    match (ev.type_, ev.code, ev.value) {
        (EV_SYN, _, _) | (EV_KEY, _, 2) => None,
        (EV_KEY, KEY_ESC, 0 | 1) => Some(EvdevEvent::Escape {
            pressed: ev.value == 1,
        }),
        (EV_KEY, c, 0 | 1) if (BTN_MOUSE_FIRST..=BTN_MOUSE_LAST).contains(&c) => {
            Some(EvdevEvent::MouseButton {
                code: c,
                pressed: ev.value == 1,
            })
        }
        (EV_KEY, c, _) if (BTN_DIGI_FIRST..=BTN_DIGI_LAST).contains(&c) => None,
        (EV_KEY, c, 0 | 1) => Some(EvdevEvent::Key {
            code: c,
            pressed: ev.value == 1,
        }),
        (EV_REL, _, v) if v != 0 => Some(EvdevEvent::MouseMotion),
        (EV_ABS, ABS_X | ABS_Y, _) => Some(EvdevEvent::MouseMotion),
        _ => None,
    }
}

fn open_verified_char_evdev(path: &Path) -> Option<File> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_char_device() || libc::major(meta.rdev()) != INPUT_CHAR_MAJOR {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let opened = file.metadata().ok()?;
    (opened.ino() == meta.ino() && opened.rdev() == meta.rdev()).then_some(file)
}

fn create_wakeup_eventfd() -> Option<OwnedFd> {
    // SAFETY: `eventfd` returns a new file descriptor or -1 on error.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    // SAFETY: Taking sole ownership of the newly created eventfd when `fd >= 0`.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

#[derive(Default)]
struct EvdevSharedCounters {
    mouse_events: AtomicU64,
    key_events: AtomicU64,
    escape_presses: AtomicU64,
    active_devices: AtomicUsize,
    stop: AtomicBool,
    wake_fd: Option<OwnedFd>,
}

impl EvdevSharedCounters {
    fn record(&self, event: EvdevEvent) {
        match event {
            EvdevEvent::MouseMotion | EvdevEvent::MouseButton { .. } => {
                self.mouse_events.fetch_add(1, Ordering::Relaxed);
            }
            EvdevEvent::Key { .. } => {
                self.key_events.fetch_add(1, Ordering::Relaxed);
            }
            EvdevEvent::Escape { pressed } => {
                self.key_events.fetch_add(1, Ordering::Relaxed);
                if pressed {
                    self.escape_presses.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(wake) = &self.wake_fd {
            let val = 1u64.to_ne_bytes();
            // SAFETY: `wake` is an open non-blocking eventfd owned by `self`.
            let _ = unsafe { libc::write(wake.as_raw_fd(), val.as_ptr().cast(), val.len()) };
        }
    }
}

struct ActiveDevicesReset<'a>(&'a AtomicUsize);
impl Drop for ActiveDevicesReset<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Release);
    }
}

fn drain_evdev_file<const N: usize>(
    file: &mut File,
    buf: &mut [u8],
    shared: &EvdevSharedCounters,
) -> bool {
    loop {
        match file.read(buf) {
            Ok(0) => return true,
            Ok(n) => {
                for chunk in buf[..n].as_chunks::<N>().0 {
                    if let Some(ev) = parse_linux_input_event(chunk) {
                        shared.record(ev);
                    }
                }
                if n < buf.len() {
                    return false;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return false,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return true,
        }
    }
}

fn run_evdev_poll_loop(mut files: Vec<File>, shared: Arc<EvdevSharedCounters>) {
    const RECORD_SIZE: usize = std::mem::size_of::<libc::input_event>();
    let _reset = ActiveDevicesReset(&shared.active_devices);
    let mut buf = [0u8; RECORD_SIZE * 16];
    let dev_offset = usize::from(shared.wake_fd.is_some());
    let poll_timeout = match shared.wake_fd {
        Some(_) => -1,
        None => FALLBACK_POLL_TIMEOUT_MS,
    };
    let mk_poll = |fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };

    while !shared.stop.load(Ordering::Acquire) && !files.is_empty() {
        let mut pollfds = Vec::with_capacity(files.len() + dev_offset);
        if let Some(wake) = &shared.wake_fd {
            pollfds.push(mk_poll(wake.as_raw_fd()));
        }
        pollfds.extend(files.iter().map(|f| mk_poll(f.as_raw_fd())));
        // SAFETY: `pollfds` is a valid contiguous buffer of `pollfds.len()` entries.
        let rc = unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                poll_timeout,
            )
        };
        if rc <= 0 || shared.stop.load(Ordering::Acquire) {
            continue;
        }
        let mut idx = 0;
        while idx < files.len() {
            let revents = pollfds[dev_offset + idx].revents;
            let mut drop_fd = (revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0;
            if (revents & libc::POLLIN) != 0 {
                drop_fd |= drain_evdev_file::<RECORD_SIZE>(&mut files[idx], &mut buf, &shared);
            }
            if drop_fd {
                files.swap_remove(idx);
                pollfds.swap_remove(dev_offset + idx);
                shared.active_devices.store(files.len(), Ordering::Release);
            } else {
                idx += 1;
            }
        }
    }
}

/// Opt-in physical `/dev/input/event*` takeover and Escape monitor.
/// Degrades gracefully (inactive, zero errors) when not opted in or unreadable.
pub struct EvdevPhysicalMonitor {
    enabled: bool,
    shared: Arc<EvdevSharedCounters>,
    thread: StdMutex<Option<std::thread::JoinHandle<()>>>,
}

impl EvdevPhysicalMonitor {
    fn inactive(enabled: bool) -> Self {
        Self {
            enabled,
            shared: Arc::new(EvdevSharedCounters::default()),
            thread: StdMutex::new(None),
        }
    }

    pub fn disabled() -> Self {
        Self::inactive(false)
    }

    pub fn from_env() -> Self {
        let opted_in = std::env::var(EVDEV_OPT_IN_ENV_VAR)
            .ok()
            .is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"));
        if opted_in {
            Self::start_opt_in()
        } else {
            Self::disabled()
        }
    }

    pub fn start_opt_in() -> Self {
        let files = scan_physical_evdev_devices(Path::new("/sys"), Path::new("/dev/input"))
            .iter()
            .filter_map(|c| open_verified_char_evdev(&c.dev_path))
            .collect();
        Self::start_from_files(files)
    }

    pub fn start_from_files(files: Vec<File>) -> Self {
        if files.is_empty() {
            return Self::inactive(true);
        }
        let shared = Arc::new(EvdevSharedCounters {
            active_devices: AtomicUsize::new(files.len()),
            wake_fd: create_wakeup_eventfd(),
            ..EvdevSharedCounters::default()
        });
        let worker_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("agistack-evdev-monitor".into())
            .spawn(move || run_evdev_poll_loop(files, worker_shared))
            .ok();
        if handle.is_none() {
            shared.active_devices.store(0, Ordering::Release);
        }
        Self {
            enabled: true,
            shared,
            thread: StdMutex::new(handle),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active_device_count() > 0
    }

    pub fn active_device_count(&self) -> usize {
        self.shared.active_devices.load(Ordering::Acquire)
    }

    pub fn escape_presses(&self) -> u64 {
        self.shared.escape_presses.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> EvdevCountersSnapshot {
        EvdevCountersSnapshot {
            mouse_events: self.shared.mouse_events.load(Ordering::Relaxed),
            key_events: self.shared.key_events.load(Ordering::Relaxed),
            escape_presses: self.shared.escape_presses.load(Ordering::Relaxed),
            active_devices: self.active_device_count(),
            enabled: self.enabled,
        }
    }

    pub fn hardware_counters(&self, cursor: CursorPoint) -> HardwareActivityCounters {
        HardwareActivityCounters {
            mouse_events: self.shared.mouse_events.load(Ordering::Relaxed),
            key_events: self.shared.key_events.load(Ordering::Relaxed),
            cursor,
        }
    }
}

impl Drop for EvdevPhysicalMonitor {
    fn drop(&mut self) {
        self.shared.signal_stop();
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
#[path = "linux_evdev_tests.rs"]
mod tests;
