//! Unit tests for Linux opt-in `/dev/input/event*` bus-verified physical monitor.

use std::fs;
use std::io::Write;
use std::os::fd::FromRawFd;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::{Duration, Instant};

use super::*;

fn create_fake_evdev(
    sysfs_root: &Path,
    dev_input_root: &Path,
    event_name: &str,
    device_rel_under_devices: &str,
    bus_hex: &str,
    name: &str,
) {
    let device_dir = sysfs_root.join("devices").join(device_rel_under_devices);
    fs::create_dir_all(device_dir.join("id")).unwrap();
    fs::write(device_dir.join("id/bustype"), format!("{bus_hex}\n")).unwrap();
    fs::write(device_dir.join("name"), format!("{name}\n")).unwrap();

    let class_entry = sysfs_root.join("class/input").join(event_name);
    fs::create_dir_all(&class_entry).unwrap();
    symlink(&device_dir, class_entry.join("device")).unwrap();

    fs::create_dir_all(dev_input_root).unwrap();
    fs::write(dev_input_root.join(event_name), b"").unwrap();
}

fn encode_input_event(sec: i64, usec: i64, ev_type: u16, code: u16, value: i32) -> Vec<u8> {
    let ev = libc::input_event {
        time: libc::timeval {
            tv_sec: sec as libc::time_t,
            tv_usec: usec as libc::suseconds_t,
        },
        type_: ev_type,
        code,
        value,
    };
    // SAFETY: `ev` is an initialized POD `libc::input_event` struct with no invalid byte patterns.
    unsafe {
        std::slice::from_raw_parts(
            (&ev as *const libc::input_event).cast::<u8>(),
            std::mem::size_of::<libc::input_event>(),
        )
        .to_vec()
    }
}

#[test]
fn evdev_scanner_accepts_physical_bus_and_rejects_virtual_uinput_devices() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = tmp.path().join("sys");
    let dev_input = tmp.path().join("dev/input");

    // Physical USB keyboard (BUS_USB = 0x0003) -> MUST be accepted.
    create_fake_evdev(
        &sysfs,
        &dev_input,
        "event0",
        "pci0000:00/0000:00:14.0/usb1/1-2/1-2:1.0/0003:046D:C52B.0001/input/input0",
        "0003",
        "Logitech USB Keyboard",
    );
    // Physical PS/2 i8042 keyboard (BUS_I8042 = 0x0011) -> MUST be accepted.
    create_fake_evdev(
        &sysfs,
        &dev_input,
        "event1",
        "platform/i8042/serio0/input/input1",
        "0011",
        "AT Translated Set 2 keyboard",
    );
    // Physical I2C touchpad (BUS_I2C = 0x0018) -> MUST be accepted.
    create_fake_evdev(
        &sysfs,
        &dev_input,
        "event2",
        "pci0000:00/0000:00:15.0/i2c_designware.0/i2c-1/i2c-ELAN0001:00/input/input2",
        "0018",
        "ELAN0001 Touchpad",
    );
    // Physical Bluetooth mouse (BUS_BLUETOOTH = 0x0005) -> MUST be accepted.
    create_fake_evdev(
        &sysfs,
        &dev_input,
        "event3",
        "pci0000:00/usb1/1-4/bluetooth/hci0/hci0:256/0005:046D:B023.0002/input/input3",
        "0005",
        "MX Master 3S",
    );

    // Virtual uinput device with BUS_VIRTUAL (0x0006) -> MUST be rejected.
    create_fake_evdev(
        &sysfs,
        &dev_input,
        "event4",
        "virtual/input/input4",
        "0006",
        "ydotool virtual device",
    );
    // Spoofed uinput device claiming BUS_USB (0x0003) & USB name under /sys/devices/virtual -> MUST be rejected.
    create_fake_evdev(
        &sysfs,
        &dev_input,
        "event5",
        "virtual/misc/uhid/usb1/input/input5",
        "0003",
        "USB Keyboard",
    );
    // Device with BUS_VIRTUAL (0x0006) even under a non-virtual path -> MUST be rejected.
    create_fake_evdev(
        &sysfs,
        &dev_input,
        "event6",
        "pci0000:00/usb1/1-3/input/input6",
        "0006",
        "Spoofed Virtual Bus",
    );
    // Device with virtual/uinput name under USB path -> MUST be rejected.
    create_fake_evdev(
        &sysfs,
        &dev_input,
        "event7",
        "pci0000:00/usb1/1-5/input/input7",
        "0003",
        "uinput echo keyboard",
    );
    // USB/IP vhci_hcd synthetic host controller -> MUST be rejected.
    create_fake_evdev(
        &sysfs,
        &dev_input,
        "event8",
        "platform/vhci_hcd.0/usb2/2-1/input/input8",
        "0003",
        "USB Mouse",
    );
    // Non-event entry (mouse0) -> ignored.
    fs::create_dir_all(sysfs.join("class/input/mouse0")).unwrap();

    let found = scan_physical_evdev_devices(&sysfs, &dev_input);
    let names: Vec<&str> = found.iter().map(|c| c.event_name.as_str()).collect();
    assert_eq!(names, vec!["event0", "event1", "event2", "event3"]);
    assert_eq!(found[0].bus_type, BUS_USB);
    assert_eq!(found[1].bus_type, BUS_I8042);
    assert_eq!(found[2].bus_type, BUS_I2C);
    assert_eq!(found[3].bus_type, BUS_BLUETOOTH);
    assert!(!found.iter().any(|c| c.bus_type == BUS_VIRTUAL));
}

#[test]
fn evdev_monitor_counts_mouse_key_and_escape_from_pipe_and_degrades_gracefully() {
    // Missing or unreadable sysfs/dev paths degrade gracefully to inactive with zero panic.
    let missing_scan = scan_physical_evdev_devices(
        Path::new("/nonexistent/agistack-sys"),
        Path::new("/nonexistent/agistack-dev"),
    );
    assert!(missing_scan.is_empty());

    let disabled = EvdevPhysicalMonitor::disabled();
    assert!(!disabled.is_active());
    assert_eq!(disabled.active_device_count(), 0);
    assert_eq!(
        disabled.hardware_counters(CursorPoint { x: 10.0, y: 20.0 }),
        HardwareActivityCounters {
            mouse_events: 0,
            key_events: 0,
            cursor: CursorPoint { x: 10.0, y: 20.0 },
        }
    );

    // Feed real Linux `input_event` structs over a non-blocking pipe to exercise the monitor thread.
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe2`.
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    // SAFETY: Setting O_NONBLOCK on our newly created read end.
    assert_eq!(
        unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    // SAFETY: Taking sole ownership of both pipe file descriptors.
    let read_file = unsafe { fs::File::from_raw_fd(fds[0]) };
    let mut write_file = unsafe { fs::File::from_raw_fd(fds[1]) };

    let monitor = EvdevPhysicalMonitor::start_from_files(vec![read_file]);
    assert!(monitor.is_active());
    assert_eq!(monitor.active_device_count(), 1);

    // 1) Relative mouse motion (EV_REL, REL_X=0, +5) -> mouse_events += 1
    write_file
        .write_all(&encode_input_event(1, 100, EV_REL, 0, 5))
        .unwrap();
    // 2) Left button press (EV_KEY, BTN_LEFT=0x110, 1) -> mouse_events += 1
    write_file
        .write_all(&encode_input_event(1, 200, EV_KEY, 0x0110, 1))
        .unwrap();
    // 3) Regular key press (EV_KEY, KEY_A=30, 1) -> key_events += 1
    write_file
        .write_all(&encode_input_event(1, 300, EV_KEY, 30, 1))
        .unwrap();
    // 4) Autorepeat (value=2) -> ignored
    write_file
        .write_all(&encode_input_event(1, 350, EV_KEY, 30, 2))
        .unwrap();
    // 5) Physical Escape press (EV_KEY, KEY_ESC=1, 1) -> key_events += 1, escape_presses += 1
    write_file
        .write_all(&encode_input_event(1, 400, EV_KEY, KEY_ESC, 1))
        .unwrap();
    // 6) Physical Escape release (EV_KEY, KEY_ESC=1, 0) -> key_events += 1, escape_presses unchanged
    write_file
        .write_all(&encode_input_event(1, 450, EV_KEY, KEY_ESC, 0))
        .unwrap();
    write_file.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let snap = monitor.snapshot();
        if snap.mouse_events >= 2 && snap.key_events >= 3 && snap.escape_presses >= 1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for evdev monitor counts: {snap:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let snap = monitor.snapshot();
    assert_eq!(snap.mouse_events, 2);
    assert_eq!(snap.key_events, 3);
    assert_eq!(snap.escape_presses, 1);

    let hw = monitor.hardware_counters(CursorPoint { x: 42.0, y: 84.0 });
    assert_eq!(hw.mouse_events, 2);
    assert_eq!(hw.key_events, 3);
    assert_eq!(hw.cursor, CursorPoint { x: 42.0, y: 84.0 });

    // Dropping a live monitor with an open fd wakes poll immediately via eventfd (< 50ms).
    let drop_start = Instant::now();
    drop(monitor);
    assert!(
        drop_start.elapsed() < Duration::from_millis(50),
        "eventfd wakeup should avoid 100ms poll stall; elapsed={:?}",
        drop_start.elapsed()
    );
    drop(write_file);
}

#[test]
fn evdev_monitor_updates_active_devices_on_hot_unplug_and_accepts_negative_timestamps() {
    // ABI-exact struct decoding accepts any timestamp (including negative sec).
    let raw_neg = encode_input_event(-5, 0, EV_KEY, KEY_ESC, 1);
    assert_eq!(
        parse_linux_input_event(&raw_neg),
        Some(EvdevEvent::Escape { pressed: true })
    );

    let make_pipe = || {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe2`.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: Setting O_NONBLOCK on our newly created read fd.
        assert_eq!(
            unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK) },
            0
        );
        // SAFETY: Taking sole ownership of both pipe fds.
        (unsafe { fs::File::from_raw_fd(fds[0]) }, unsafe {
            fs::File::from_raw_fd(fds[1])
        })
    };

    let (r1, w1) = make_pipe();
    let (r2, w2) = make_pipe();
    let monitor = EvdevPhysicalMonitor::start_from_files(vec![r1, r2]);
    assert_eq!(monitor.active_device_count(), 2);
    assert!(monitor.is_active());

    // Hot-unplug device 1 -> active_device_count drops to 1.
    drop(w1);
    let deadline = Instant::now() + Duration::from_secs(2);
    while monitor.active_device_count() != 1 {
        assert!(
            Instant::now() < deadline,
            "expected active_device_count to drop to 1 after first unplug, got {}",
            monitor.active_device_count()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(monitor.is_active());

    // Hot-unplug device 2 -> active_device_count drops to 0 and monitor becomes inactive.
    drop(w2);
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while monitor.is_active() {
        assert!(
            Instant::now() < deadline2,
            "expected monitor to become inactive after last unplug, count={}",
            monitor.active_device_count()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(monitor.active_device_count(), 0);
    assert_eq!(monitor.snapshot().active_devices, 0);
}
