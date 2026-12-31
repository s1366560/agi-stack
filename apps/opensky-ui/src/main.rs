//! Entry point for `agistack-opensky-ui` — independent zero-privilege native
//! desktop UI process rendering Floating Pill, Quick Panel, Click-Through
//! Overlay, Native Local Approval Card, and System Tray over authenticated
//! local IPC.

mod client;
mod dispatch;
mod i18n;
mod platform;
mod render;
mod state;
mod state_input;
mod tray;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agistack_desktop_surface_protocol::{
    ConsentInputProvenance, HostToUiMessage, ShutdownReason, UiToHostMessage,
};
use serde_json::json;
use tokio::sync::Notify;

use crate::client::{read_bootstrap_from_reader, SurfaceIpcClient};
use crate::dispatch::{
    handle_surface_event, publish_window_handles, sync_dirty_surfaces, translate_fake_command,
    ActiveHitMaps,
};
use crate::i18n::{strings_for, Locale};
use crate::platform::{
    create_surface_backend, run_platform_main, BackendKind, FakeControlDriver, SurfaceBackend,
    SurfaceEvent,
};
use crate::render::panel::PanelHitRegions;
use crate::render::pill::{render_pill, PillHitRegions};
use crate::render::RenderContext;
use crate::state::{HostMessageEffect, UiState};
use crate::tray::{create_tray_backend, resolve_tray_action, TrayAction, TrayBackend};

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliArgs {
    backend: BackendKind,
    fake_commands: Option<PathBuf>,
    fake_events: Option<PathBuf>,
}

fn parse_cli_args<I>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = String>,
{
    let mut backend = BackendKind::Auto;
    let mut fake_commands: Option<PathBuf> = None;
    let mut fake_events: Option<PathBuf> = None;
    let mut iter = args.into_iter().skip(1);

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--backend" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --backend (expected auto|fake)".to_owned())?;
                backend = match value.as_str() {
                    "auto" => BackendKind::Auto,
                    "fake" => BackendKind::Fake,
                    other => return Err(format!("unsupported --backend '{other}'")),
                };
            }
            "--fake-commands" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing path for --fake-commands".to_owned())?;
                fake_commands = Some(PathBuf::from(value));
            }
            "--fake-events" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing path for --fake-events".to_owned())?;
                fake_events = Some(PathBuf::from(value));
            }
            "-h" | "--help" => {
                return Err("usage: agistack-opensky-ui [--backend auto|fake]".into())
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }

    if backend != BackendKind::Fake && (fake_commands.is_some() || fake_events.is_some()) {
        return Err("--fake-commands and --fake-events require --backend fake".to_owned());
    }

    Ok(CliArgs {
        backend,
        fake_commands,
        fake_events,
    })
}

fn main() -> ExitCode {
    let args = match parse_cli_args(std::env::args()) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("agistack-opensky-ui: {msg}");
            return ExitCode::from(2);
        }
    };

    run_platform_main(args.backend, move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                eprintln!("agistack-opensky-ui: failed creating runtime: {err}");
                return ExitCode::FAILURE;
            }
        };

        match rt.block_on(run_ui_process(args)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("agistack-opensky-ui: {err}");
                ExitCode::FAILURE
            }
        }
    })
}

async fn run_ui_process(args: CliArgs) -> Result<(), String> {
    let bootstrap = {
        let stdin = std::io::stdin();
        let mut locked = stdin.lock();
        read_bootstrap_from_reader(&mut locked).map_err(|e| e.to_string())?
    };

    let event_waker = Arc::new(Notify::new());
    let mut surface = create_surface_backend(args.backend);
    surface.set_event_waker(Arc::clone(&event_waker));
    let mut tray = create_tray_backend(args.backend);
    tray.set_event_waker(Arc::clone(&event_waker));

    let mut fake_driver = if args.backend == BackendKind::Fake {
        Some(FakeControlDriver::new(args.fake_commands, args.fake_events))
    } else {
        None
    };

    let capabilities = surface.capabilities();
    let (mut ipc, welcome) = SurfaceIpcClient::connect_and_hello(
        &bootstrap,
        surface.platform_name(),
        capabilities.clone(),
    )
    .await
    .map_err(|e| e.to_string())?;

    let mut state = UiState::from_bootstrap(&bootstrap);
    state.set_capabilities(&capabilities);
    drop(bootstrap);

    let mut render_ctx = RenderContext::new();
    let mut hit_maps = ActiveHitMaps::default();

    let now = Instant::now();
    state.apply_host_message(welcome, now);
    if let Some(driver) = fake_driver.as_ref() {
        driver.record_event(&json!({
            "event": "welcome",
            "epoch": state.epoch,
            "enabled": state.snapshot.enabled,
            "locale": Locale::from_tag(&state.snapshot.locale).code(),
        }));
    }

    sync_dirty_surfaces(
        &mut state,
        &mut render_ctx,
        surface.as_mut(),
        tray.as_mut(),
        &mut hit_maps,
        now,
    );
    publish_window_handles(&ipc, surface.as_ref(), &state).await;

    let poll_ms = if fake_driver
        .as_ref()
        .is_some_and(FakeControlDriver::has_commands_source)
    {
        1
    } else {
        16
    };
    let mut tick = tokio::time::interval(Duration::from_millis(poll_ms));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut ui = UiLoopState {
        state: &mut state,
        render_ctx: &mut render_ctx,
        surface: surface.as_mut(),
        tray: tray.as_mut(),
        hit_maps: &mut hit_maps,
    };

    loop {
        tokio::select! {
            biased;
            incoming = ipc.recv() => {
                let Some(msg) = incoming else {
                    break;
                };
                if !dispatch_host_frame(msg, &mut ui, &ipc, fake_driver.as_ref()).await {
                    break;
                }
            }
            _ = event_waker.notified() => {
                if !process_ui_turn(&mut ui, &ipc, fake_driver.as_mut()).await {
                    break;
                }
            }
            _ = tick.tick() => {
                if !process_ui_turn(&mut ui, &ipc, fake_driver.as_mut()).await {
                    break;
                }
            }
        }
    }

    Ok(())
}

struct UiLoopState<'a> {
    state: &'a mut UiState,
    render_ctx: &'a mut RenderContext,
    surface: &'a mut dyn SurfaceBackend,
    tray: &'a mut dyn TrayBackend,
    hit_maps: &'a mut ActiveHitMaps,
}

async fn dispatch_host_frame(
    msg: HostToUiMessage,
    ui: &mut UiLoopState<'_>,
    ipc: &SurfaceIpcClient,
    fake_driver: Option<&FakeControlDriver>,
) -> bool {
    let now = Instant::now();
    let was_enabled = ui.state.snapshot.enabled;
    let was_transcript = matches!(msg, HostToUiMessage::VoiceTranscriptUpdate { .. });
    let was_lifecycle = matches!(msg, HostToUiMessage::LifecycleSnapshot(_));
    let effect = ui.state.apply_host_message(msg, now);

    match effect {
        HostMessageEffect::Shutdown(reason) => {
            if let Some(driver) = fake_driver {
                driver.record_event(&json!({
                    "event": "shutdown",
                    "reason": shutdown_reason_str(reason),
                }));
            }
            false
        }
        HostMessageEffect::ConsentUnavailable { request_id } => {
            let _ = ipc
                .send(UiToHostMessage::ConsentVerdict {
                    request_id: request_id.clone(),
                    approved: false,
                    reason: Some("confirmation_unavailable".into()),
                    elapsed_ms: 0,
                    scroll_reached_bottom: false,
                    input_provenance: ConsentInputProvenance::PhysicalClick,
                })
                .await;
            if let Some(driver) = fake_driver {
                driver.record_event(&json!({
                    "event": "consent_unavailable",
                    "request_id": request_id,
                }));
            }
            true
        }
        HostMessageEffect::ClearHudForRecording { seq } => {
            let strings = strings_for(&ui.state.snapshot.locale);
            let scale = ui.surface.scale_factor();
            ui.surface.apply_state(ui.state, strings);
            ui.hit_maps.panel = PanelHitRegions::default();
            let cleared_pill = if ui.state.pill_visible {
                let rendered = render_pill(ui.render_ctx, ui.state, strings, scale);
                ui.hit_maps.pill = rendered.hits.clone();
                Some(rendered)
            } else {
                ui.hit_maps.pill = PillHitRegions::default();
                None
            };
            ui.surface
                .clear_hud_for_recording_sync(cleared_pill.as_ref());
            ui.state.dirty.pill = false;
            ui.state.dirty.panel = false;
            let _ = ipc
                .send(UiToHostMessage::HudClearForRecordingAck { seq })
                .await;
            if let Some(driver) = fake_driver {
                driver.record_event(&json!({
                    "event": "hud_cleared_for_recording",
                    "seq": seq,
                    "pill_text": ui.state.pill_transcript_display(),
                }));
            }
            true
        }
        HostMessageEffect::None => {
            sync_dirty_surfaces(
                ui.state,
                ui.render_ctx,
                ui.surface,
                ui.tray,
                ui.hit_maps,
                now,
            );
            if was_enabled != ui.state.snapshot.enabled {
                publish_window_handles(ipc, ui.surface, ui.state).await;
            }
            if let Some(driver) = fake_driver {
                if was_transcript {
                    driver.record_event(&json!({
                        "event": "transcript",
                        "pill_text": ui.state.pill_transcript_display(),
                        "history_len": ui.state.transcript_history.len(),
                    }));
                }
                if was_lifecycle {
                    driver.record_event(&json!({
                        "event": "lifecycle",
                        "enabled": ui.state.snapshot.enabled,
                        "patch_revision": ui.state.snapshot.patch_revision,
                        "pill_visible": ui.state.pill_visible,
                        "overlay_count": ui.state.overlay.len(),
                        "has_approval": ui.state.approval.is_some(),
                    }));
                }
            }
            true
        }
    }
}

async fn process_ui_turn(
    ui: &mut UiLoopState<'_>,
    ipc: &SurfaceIpcClient,
    fake_driver: Option<&mut FakeControlDriver>,
) -> bool {
    let now = Instant::now();
    let mut outbound = Vec::new();
    let mut pending_tray_clicks = Vec::new();
    let mut pending_surface_events = ui.surface.poll_events();

    if let Some(driver) = fake_driver {
        for cmd in driver.poll_commands() {
            translate_fake_command(
                cmd,
                ui.hit_maps,
                &mut pending_surface_events,
                &mut pending_tray_clicks,
            );
        }
    }

    while let Some(menu_id) = ui.tray.poll_action() {
        pending_tray_clicks.push(menu_id);
    }

    let mut handles_changed = false;
    for event in pending_surface_events {
        if matches!(event, SurfaceEvent::CloseRequested) {
            return false;
        }
        if matches!(event, SurfaceEvent::WindowHandlesChanged) {
            handles_changed = true;
            continue;
        }
        handle_surface_event(event, ui.state, ui.hit_maps, now, &mut outbound);
    }

    for menu_id in pending_tray_clicks {
        if let Some(action) = resolve_tray_action(&menu_id, &ui.state.snapshot) {
            match action {
                TrayAction::TogglePill => ui.state.toggle_pill_visibility(),
                TrayAction::Send(msg) => outbound.push(msg),
            }
        }
    }

    for msg in outbound {
        if ipc.send(msg).await.is_err() {
            return false;
        }
    }

    if handles_changed {
        publish_window_handles(ipc, ui.surface, ui.state).await;
    }

    ui.state.advance_timers(now);
    sync_dirty_surfaces(
        ui.state,
        ui.render_ctx,
        ui.surface,
        ui.tray,
        ui.hit_maps,
        now,
    );
    true
}

const fn shutdown_reason_str(reason: ShutdownReason) -> &'static str {
    match reason {
        ShutdownReason::HostExit => "host_exit",
        ShutdownReason::PluginUninstalled => "plugin_uninstalled",
        ShutdownReason::Replaced => "replaced",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parser_enforces_fake_flag_gating() {
        let default_args = parse_cli_args(["agistack-opensky-ui".to_owned()]).expect("default");
        assert_eq!(default_args.backend, BackendKind::Auto);
        assert!(default_args.fake_commands.is_none());

        let fake_args = parse_cli_args([
            "agistack-opensky-ui".to_owned(),
            "--backend".to_owned(),
            "fake".to_owned(),
            "--fake-commands".to_owned(),
            "/tmp/cmds.jsonl".to_owned(),
        ])
        .expect("fake with commands");
        assert_eq!(fake_args.backend, BackendKind::Fake);

        let rejected = parse_cli_args([
            "agistack-opensky-ui".to_owned(),
            "--backend".to_owned(),
            "auto".to_owned(),
            "--fake-commands".to_owned(),
            "/tmp/cmds.jsonl".to_owned(),
        ]);
        assert!(rejected.is_err());
    }
}
