//! Unit tests for Linux desktop session detection and driver selection.

use std::path::PathBuf;

use super::*;

#[test]
fn detects_hyprland_gnome_wayland_niri_sway_and_x11_without_shell() {
    let hyprland = EnvSnapshot {
        hyprland_instance_signature: Some("sig-abc123".into()),
        wayland_display: Some("wayland-1".into()),
        display: Some(":0".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(
        detect_linux_session(&hyprland),
        LinuxDesktopBackend::Hyprland
    );

    let gnome = EnvSnapshot {
        wayland_display: Some("wayland-0".into()),
        xdg_current_desktop: Some("ubuntu:GNOME".into()),
        display: Some(":0".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(
        detect_linux_session(&gnome),
        LinuxDesktopBackend::GnomeWayland
    );

    let gnome_session = EnvSnapshot {
        wayland_display: Some("wayland-0".into()),
        desktop_session: Some("gnome-wayland".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(
        detect_linux_session(&gnome_session),
        LinuxDesktopBackend::GnomeWayland
    );

    let niri = EnvSnapshot {
        niri_socket: Some("/run/user/1000/niri.wayland-1.sock".into()),
        wayland_display: Some("wayland-1".into()),
        display: Some(":0".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(
        detect_linux_session(&niri),
        LinuxDesktopBackend::NiriExperimental
    );

    let sway = EnvSnapshot {
        swaysock: Some("/run/user/1000/sway-ipc.sock".into()),
        wayland_display: Some("wayland-1".into()),
        display: Some(":0".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(
        detect_linux_session(&sway),
        LinuxDesktopBackend::SwayExperimental
    );

    let x11 = EnvSnapshot {
        display: Some(":0".into()),
        xdg_session_type: Some("x11".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(detect_linux_session(&x11), LinuxDesktopBackend::X11);

    let unknown_wayland = EnvSnapshot {
        wayland_display: Some("wayland-0".into()),
        xdg_current_desktop: Some("Weston".into()),
        display: Some(":0".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(
        detect_linux_session(&unknown_wayland),
        LinuxDesktopBackend::Unsupported
    );

    assert_eq!(
        detect_linux_session(&EnvSnapshot::default()),
        LinuxDesktopBackend::Unsupported
    );
}

#[test]
fn detect_linux_session_identifies_kde_wayland() {
    let kde_current = EnvSnapshot {
        wayland_display: Some("wayland-0".into()),
        xdg_current_desktop: Some("KDE".into()),
        display: Some(":0".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(
        detect_linux_session(&kde_current),
        LinuxDesktopBackend::KdeWayland
    );

    let kde_session_desktop = EnvSnapshot {
        wayland_display: Some("wayland-0".into()),
        xdg_session_desktop: Some("plasma".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(
        detect_linux_session(&kde_session_desktop),
        LinuxDesktopBackend::KdeWayland
    );

    let kde_plasmawayland = EnvSnapshot {
        wayland_display: Some("wayland-0".into()),
        desktop_session: Some("plasmawayland".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(
        detect_linux_session(&kde_plasmawayland),
        LinuxDesktopBackend::KdeWayland
    );

    let kde_multi_xdg = EnvSnapshot {
        wayland_display: Some("wayland-0".into()),
        xdg_current_desktop: Some("KDE:plasma".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(
        detect_linux_session(&kde_multi_xdg),
        LinuxDesktopBackend::KdeWayland
    );

    // KDE on X11 (no WAYLAND_DISPLAY) must still select X11, never KdeWayland.
    let kde_x11 = EnvSnapshot {
        display: Some(":0".into()),
        xdg_current_desktop: Some("KDE".into()),
        xdg_session_type: Some("x11".into()),
        ..EnvSnapshot::default()
    };
    assert_eq!(detect_linux_session(&kde_x11), LinuxDesktopBackend::X11);

    let data_dir = PathBuf::from("/tmp/agistack-kde-select-test");
    let driver = select_linux_driver(&kde_current, data_dir, false);
    assert_eq!(driver.driver_kind(), "kde-wayland");
}

#[test]
fn select_linux_driver_maps_all_backends_and_rejects_shell_helpers() {
    let data_dir = PathBuf::from("/tmp/agistack-select-test");

    let hypr = select_linux_driver(
        &EnvSnapshot {
            hyprland_instance_signature: Some("sig".into()),
            ..EnvSnapshot::default()
        },
        data_dir.clone(),
        false,
    );
    assert_eq!(hypr.driver_kind(), "hyprland");

    let gnome = select_linux_driver(
        &EnvSnapshot {
            wayland_display: Some("wayland-0".into()),
            xdg_current_desktop: Some("GNOME".into()),
            ..EnvSnapshot::default()
        },
        data_dir.clone(),
        false,
    );
    assert_eq!(gnome.driver_kind(), "gnome-wayland");

    let kde = select_linux_driver(
        &EnvSnapshot {
            wayland_display: Some("wayland-0".into()),
            xdg_current_desktop: Some("KDE".into()),
            ..EnvSnapshot::default()
        },
        data_dir.clone(),
        false,
    );
    assert_eq!(kde.driver_kind(), "kde-wayland");

    let niri = select_linux_driver(
        &EnvSnapshot {
            niri_socket: Some("/run/user/1000/niri.sock".into()),
            ..EnvSnapshot::default()
        },
        data_dir.clone(),
        false,
    );
    assert_eq!(niri.driver_kind(), "niri-experimental");

    let sway = select_linux_driver(
        &EnvSnapshot {
            swaysock: Some("/run/user/1000/sway.sock".into()),
            ..EnvSnapshot::default()
        },
        data_dir.clone(),
        false,
    );
    assert_eq!(sway.driver_kind(), "sway-experimental");

    let x11 = select_linux_driver(
        &EnvSnapshot {
            display: Some(":0".into()),
            ..EnvSnapshot::default()
        },
        data_dir.clone(),
        false,
    );
    assert_eq!(x11.driver_kind(), "x11");

    let unsupported = select_linux_driver(&EnvSnapshot::default(), data_dir, false);
    assert_eq!(unsupported.driver_kind(), "linux-unsupported");

    assert!(SystemLinuxCommandRunner::resolve_fixed_binary("sh").is_err());
    assert!(SystemLinuxCommandRunner::resolve_fixed_binary("bash").is_err());
    assert!(SystemLinuxCommandRunner::resolve_fixed_binary("../hyprctl").is_err());
}
