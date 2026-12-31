use std::time::Duration;

use crate::tests_fixtures::{all_host_messages, all_ui_messages, sample_snapshot};
use crate::*;

#[tokio::test]
async fn roundtrip_all_host_and_ui_messages_and_reject_oversized_frame() {
    let host_messages = all_host_messages();
    let mut wire = Vec::new();
    for msg in &host_messages {
        write_frame(&mut wire, msg).await.expect("write host frame");
    }
    let mut cursor = wire.as_slice();
    for expected in &host_messages {
        let decoded: HostToUiMessage = read_frame(&mut cursor).await.expect("read host frame");
        assert_eq!(&decoded, expected);
    }
    assert!(read_frame_optional::<_, HostToUiMessage>(&mut cursor)
        .await
        .expect("clean eof")
        .is_none());

    let ui_messages = all_ui_messages();
    let mut ui_wire = Vec::new();
    for msg in &ui_messages {
        write_frame(&mut ui_wire, msg)
            .await
            .expect("write ui frame");
    }
    let mut ui_cursor = ui_wire.as_slice();
    for expected in &ui_messages {
        let decoded: UiToHostMessage = read_frame(&mut ui_cursor).await.expect("read ui frame");
        assert_eq!(&decoded, expected);
    }

    // Strict schema validation rejects unknown fields.
    assert!(serde_json::from_str::<UiToHostMessage>(
        r#"{"type":"request_quit_app","unexpected":true}"#,
    )
    .is_err());
    assert!(serde_json::from_str::<UiToHostMessage>(
        r#"{"type":"request_quit_standby","plugin_id":"other"}"#,
    )
    .is_err());
    assert!(serde_json::from_str::<HostToUiMessage>(
        r#"{"type":"shutdown","reason":"host_exit","extra":1}"#,
    )
    .is_err());

    // Oversized write rejected before touching stream.
    let oversized = HostToUiMessage::AssistantNoteUpdate {
        generation: 1,
        kind: AssistantNoteKind::Reply,
        code: None,
        message: "x".repeat(MAX_UI_FRAME_BYTES + 1),
        needs_hand: false,
    };
    let mut out = Vec::new();
    let write_err = write_frame(&mut out, &oversized)
        .await
        .expect_err("oversized payload must fail");
    assert!(
        matches!(write_err, ProtocolError::FrameTooLarge { .. }),
        "expected FrameTooLarge, got {write_err:?}"
    );
    assert!(out.is_empty(), "oversized write must not corrupt stream");

    // Oversized length prefix rejected before allocating body.
    let bad_header = ((MAX_UI_FRAME_BYTES as u32) + 1).to_be_bytes();
    let mut header_cursor = bad_header.as_slice();
    let read_err = read_frame::<_, HostToUiMessage>(&mut header_cursor)
        .await
        .expect_err("oversized frame header must fail");
    assert!(matches!(read_err, ProtocolError::FrameTooLarge { .. }));

    // Zero-length and truncated frames fail cleanly.
    let zero_header = 0_u32.to_be_bytes();
    let mut zero_cursor = zero_header.as_slice();
    assert!(matches!(
        read_frame::<_, HostToUiMessage>(&mut zero_cursor).await,
        Err(ProtocolError::InvalidFrame(_))
    ));
    let truncated = [0_u8, 0, 0, 32, b'{', b'"'];
    let mut trunc_cursor = truncated.as_slice();
    assert!(matches!(
        read_frame::<_, HostToUiMessage>(&mut trunc_cursor).await,
        Err(ProtocolError::UnexpectedEof)
    ));
}

#[test]
fn nonce_constant_time_check_and_bootstrap_zeroize() {
    let nonce_a = generate_nonce_hex().expect("generate nonce a");
    let nonce_b = generate_nonce_hex().expect("generate nonce b");
    assert_eq!(nonce_a.len(), 64);
    assert!(nonce_a
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    assert_ne!(nonce_a, nonce_b);

    assert!(verify_nonce_constant_time(&nonce_a, &nonce_a));
    assert!(!verify_nonce_constant_time("", ""));

    let mut one_bit_diff = nonce_a.clone().into_bytes();
    let last = one_bit_diff.last_mut().expect("non-empty");
    *last = if *last == b'0' { b'1' } else { b'0' };
    let one_bit_diff = String::from_utf8(one_bit_diff).expect("ascii");
    assert!(!verify_nonce_constant_time(&nonce_a, &one_bit_diff));

    assert!(!verify_nonce_constant_time(&nonce_a, &nonce_a[..63]));
    assert!(!verify_nonce_constant_time(
        &nonce_a,
        &format!("{nonce_a}0")
    ));

    fn assert_zeroize_on_drop<T: zeroize::ZeroizeOnDrop>() {}
    assert_zeroize_on_drop::<BootstrapConfig>();

    let mut raw = serde_json::to_string(&BootstrapConfig {
        protocol_version: PROTOCOL_VERSION,
        endpoint: "/tmp/example.sock".to_string(),
        nonce: nonce_a.clone(),
        plugin_id: "agistack.opensky".to_string(),
        locale: "en".to_string(),
        initial_enabled: true,
    })
    .expect("serialize bootstrap config");

    let parsed =
        BootstrapConfig::from_json_line_zeroizing(&mut raw).expect("parse bootstrap config");
    assert!(raw.is_empty(), "raw bootstrap line buffer must be zeroized");
    assert_eq!(parsed.nonce, nonce_a);

    assert!(!format!("{parsed:?}").contains(&nonce_a));
    let hello_debug = format!(
        "{:?}",
        UiToHostMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            nonce: nonce_a.clone(),
            pid: 1,
            platform: "linux-x86_64".to_string(),
            capabilities: UiSurfaceCapabilities::default(),
        }
    );
    assert!(!hello_debug.contains(&nonce_a));

    let mut bad_version = serde_json::to_string(&BootstrapConfig {
        protocol_version: PROTOCOL_VERSION + 99,
        endpoint: "/tmp/example.sock".to_string(),
        nonce: nonce_b,
        plugin_id: "agistack.opensky".to_string(),
        locale: "en".to_string(),
        initial_enabled: false,
    })
    .expect("serialize bad version");
    let err = BootstrapConfig::from_json_line_zeroizing(&mut bad_version)
        .expect_err("wrong protocol version must fail");
    assert!(bad_version.is_empty(), "raw line must be zeroized on error");
    assert!(matches!(
        err,
        ProtocolError::UnsupportedProtocolVersion {
            expected: 1,
            actual: 100
        }
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn unix_endpoint_hashes_long_data_dir_and_rejects_symlink_dir() {
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    let tmp = tempfile::tempdir().expect("tempdir");
    let mut long_dir = tmp.path().to_path_buf();
    while long_dir.as_os_str().len() < 120 {
        long_dir.push("nested_surface_dir_segment");
    }
    std::fs::create_dir_all(&long_dir).expect("create long data_dir");
    assert!(long_dir.as_os_str().len() >= 120);

    let endpoint = resolve_socket_endpoint(&long_dir, 12345).expect("resolve hashed long endpoint");
    assert!(
        endpoint.len() <= 100,
        "hashed endpoint must be <= 100 bytes, got {} ({endpoint})",
        endpoint.len()
    );

    let parent = std::path::Path::new(&endpoint)
        .parent()
        .expect("socket parent dir");
    let meta = std::fs::symlink_metadata(parent).expect("stat parent dir");
    assert!(meta.file_type().is_dir());
    assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    assert_eq!(meta.uid(), rustix::process::geteuid().as_raw());

    // Binding and dropping on the 120-byte data_dir must succeed and clean up cleanly.
    let long_listener = SurfaceIpcListener::bind(&long_dir, 12345).expect("bind long dir");
    assert_eq!(long_listener.endpoint(), endpoint);
    drop(long_listener);
    assert!(!std::path::Path::new(&endpoint).exists());

    // Plant a symlink at <data_dir>/run and verify SurfaceIpcListener::bind fails closed.
    let symlink_root = tempfile::tempdir().expect("symlink tempdir");
    let target_dir = tempfile::tempdir().expect("target tempdir");
    symlink(target_dir.path(), symlink_root.path().join("run")).expect("plant symlink");

    let bind_err = SurfaceIpcListener::bind(symlink_root.path(), 54321)
        .expect_err("symlinked run dir must fail closed");
    assert!(
        matches!(bind_err, ProtocolError::UnsafeEndpoint(_)),
        "expected UnsafeEndpoint, got {bind_err:?}"
    );

    // World-writable <data_dir>/run must also fail closed.
    let perm_root = tempfile::tempdir().expect("perm tempdir");
    let bad_run = perm_root.path().join("run");
    std::fs::create_dir(&bad_run).expect("create run dir");
    std::fs::set_permissions(&bad_run, std::fs::Permissions::from_mode(0o777)).expect("chmod 0777");
    let perm_err = SurfaceIpcListener::bind(perm_root.path(), 54322)
        .expect_err("world-writable run dir must fail closed");
    assert!(matches!(perm_err, ProtocolError::UnsafeEndpoint(_)));
}

#[cfg(unix)]
#[tokio::test]
async fn unix_relative_data_dir_resolves_to_absolute_endpoint_and_rejects_relative_connect() {
    use std::os::unix::fs::symlink;
    use std::path::{Component, Path, PathBuf};

    let tmp = tempfile::tempdir().expect("tempdir");
    let cwd = std::env::current_dir().expect("current_dir");
    let mut rel_data_dir = PathBuf::new();
    for component in cwd.components() {
        if matches!(component, Component::Normal(_)) {
            rel_data_dir.push("..");
        }
    }
    for component in tmp.path().components() {
        if matches!(component, Component::Normal(_)) {
            rel_data_dir.push(component.as_os_str());
        }
    }
    assert!(rel_data_dir.is_relative());

    let resolved = resolve_socket_endpoint(&rel_data_dir, 43210).expect("resolve relative dir");
    assert!(
        Path::new(&resolved).is_absolute(),
        "resolved endpoint must be absolute, got {resolved}"
    );

    let listener = SurfaceIpcListener::bind(&rel_data_dir, 43210).expect("bind relative dir");
    assert_eq!(listener.endpoint(), resolved);
    assert!(Path::new(listener.endpoint()).is_absolute());

    // Cancelling accept() via timeout must leave the listener usable for subsequent connections.
    let timed_out = tokio::time::timeout(Duration::from_millis(15), listener.accept()).await;
    assert!(timed_out.is_err(), "accept with no client should time out");

    let endpoint = listener.endpoint().to_string();
    let accept_task = tokio::spawn(async move {
        let mut server = listener
            .accept()
            .await
            .expect("accept after cancelled timeout");
        let msg: UiToHostMessage = read_frame(&mut server).await.expect("read frame");
        assert!(matches!(msg, UiToHostMessage::RequestQuitApp {}));
    });
    let mut client = SurfaceIpcStream::connect(&endpoint)
        .await
        .expect("connect to resolved absolute endpoint");
    write_frame(&mut client, &UiToHostMessage::RequestQuitApp {})
        .await
        .expect("write frame");
    accept_task.await.expect("accept task completed");

    // Relative symlinked data_dir must still fail closed (no canonicalize bypass).
    let link_parent = tempfile::tempdir().expect("link parent");
    let link_target = tempfile::tempdir().expect("link target");
    let link_abs = link_parent.path().join("sym-data");
    symlink(link_target.path(), &link_abs).expect("create symlink");
    let mut rel_sym = PathBuf::new();
    for component in cwd.components() {
        if matches!(component, Component::Normal(_)) {
            rel_sym.push("..");
        }
    }
    for component in link_abs.components() {
        if matches!(component, Component::Normal(_)) {
            rel_sym.push(component.as_os_str());
        }
    }
    assert!(matches!(
        resolve_socket_endpoint(&rel_sym, 43211),
        Err(ProtocolError::UnsafeEndpoint(_))
    ));

    // SurfaceIpcStream::connect must reject bare filenames and relative paths as UnsafeEndpoint.
    for bad in ["ipc.sock", "./ipc.sock", "run/surface-1.sock"] {
        let err = SurfaceIpcStream::connect(bad)
            .await
            .expect_err("relative endpoint must fail closed");
        assert!(
            matches!(err, ProtocolError::UnsafeEndpoint(_)),
            "expected UnsafeEndpoint for {bad}, got {err:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn unix_listener_and_client_verify_same_uid_and_exchange_frames() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let listener =
        SurfaceIpcListener::bind(tmp.path(), std::process::id()).expect("bind unix listener");
    let endpoint = listener.endpoint().to_string();

    let sock_meta = std::fs::symlink_metadata(&endpoint).expect("stat socket");
    assert_eq!(sock_meta.permissions().mode() & 0o777, 0o600);

    let nonce = generate_nonce_hex().expect("nonce");
    let nonce_server = nonce.clone();

    let accept_task = tokio::spawn(async move {
        let mut server = listener.accept().await.expect("accept peer");
        let cred = server.peer_cred().expect("server peer_cred");
        assert_eq!(cred.uid(), rustix::process::geteuid().as_raw());

        let hello: UiToHostMessage = read_frame(&mut server).await.expect("read hello");
        match hello {
            UiToHostMessage::Hello {
                protocol_version,
                nonce,
                ..
            } => {
                assert_eq!(protocol_version, PROTOCOL_VERSION);
                assert!(verify_nonce_constant_time(&nonce_server, &nonce));
            }
            other => panic!("expected Hello, got {other:?}"),
        }

        let welcome = HostToUiMessage::Welcome {
            host_pid: std::process::id(),
            epoch: 1,
            snapshot: sample_snapshot(),
        };
        write_frame(&mut server, &welcome)
            .await
            .expect("write welcome");
    });

    let mut client = SurfaceIpcStream::connect(&endpoint)
        .await
        .expect("connect unix client");
    let client_cred = client.peer_cred().expect("client peer_cred");
    assert_eq!(client_cred.uid(), rustix::process::geteuid().as_raw());

    write_frame(
        &mut client,
        &UiToHostMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            nonce,
            pid: std::process::id(),
            platform: "linux-x86_64".to_string(),
            capabilities: UiSurfaceCapabilities::default(),
        },
    )
    .await
    .expect("write hello");

    let welcome: HostToUiMessage = read_frame(&mut client).await.expect("read welcome");
    assert!(matches!(welcome, HostToUiMessage::Welcome { epoch: 1, .. }));
    accept_task.await.expect("server task completed");

    // Client connect rejects non-socket regular file endpoints with UnsafeEndpoint.
    let fake_file = tmp.path().join("run").join("not-a-socket.sock");
    std::fs::write(&fake_file, b"nope").expect("write fake file");
    let err = SurfaceIpcStream::connect(fake_file.to_str().expect("utf8"))
        .await
        .expect_err("non-socket file must be rejected");
    assert!(matches!(err, ProtocolError::UnsafeEndpoint(_)));
}

#[tokio::test]
async fn coalescing_queue_preserves_control_frames_under_500_rms_and_partial_burst() {
    let mut queue = CoalescingOutboundQueue::new(OUTBOUND_QUEUE_CAPACITY);

    for i in 0_u64..500 {
        queue.push(HostToUiMessage::VoiceLevelUpdate {
            generation: 1,
            rms: (i as f32) / 500.0,
            muted: false,
        });
        assert!(queue.len() <= OUTBOUND_QUEUE_CAPACITY);

        queue.push(HostToUiMessage::VoiceTranscriptUpdate {
            generation: 1,
            seq: i + 1,
            speaker: TranscriptSpeaker::User,
            text: format!("partial-{i}"),
            is_final: false,
            clear: false,
        });
        assert!(queue.len() <= OUTBOUND_QUEUE_CAPACITY);

        if i == 125 {
            queue.push(HostToUiMessage::ConsentPromptOpen {
                request_id: "consent-burst".to_string(),
                generation: 1,
                title: "Approve".to_string(),
                summary: "Click submit".to_string(),
                action_kind: "send".to_string(),
                preview_png_base64: None,
                requires_scroll: false,
                timeout_ms: 15_000,
            });
            assert!(queue.len() <= OUTBOUND_QUEUE_CAPACITY);
        }
        if i == 375 {
            queue.push(HostToUiMessage::Shutdown {
                reason: ShutdownReason::HostExit,
            });
            assert!(queue.len() <= OUTBOUND_QUEUE_CAPACITY);
        }
    }

    queue.close();

    let mut drained = Vec::new();
    while let Some(msg) = queue.recv().await {
        drained.push(msg);
    }

    assert!(matches!(
        &drained[0],
        HostToUiMessage::ConsentPromptOpen { request_id, .. } if request_id == "consent-burst"
    ));
    assert!(matches!(
        &drained[1],
        HostToUiMessage::Shutdown {
            reason: ShutdownReason::HostExit
        }
    ));

    let partials: Vec<_> = drained
        .iter()
        .filter_map(|m| match m {
            HostToUiMessage::VoiceTranscriptUpdate {
                seq,
                text,
                is_final: false,
                ..
            } => Some((*seq, text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(partials, vec![(500, "partial-499")]);

    let levels: Vec<_> = drained
        .iter()
        .filter_map(|m| match m {
            HostToUiMessage::VoiceLevelUpdate { rms, .. } => Some(*rms),
            _ => None,
        })
        .collect();
    assert_eq!(levels.len(), 1);
    assert!((levels[0] - (499.0 / 500.0)).abs() < 1e-6);
}

#[tokio::test]
async fn coalescing_queue_throttles_rms_and_preempts_for_control_frames() {
    let mut queue = CoalescingOutboundQueue::with_voice_level_interval(
        OUTBOUND_QUEUE_CAPACITY,
        Duration::from_millis(30),
    );
    let sender = queue.sender();

    // First RMS emits immediately; subsequent RMS frames coalesce and respect the interval.
    sender.push(HostToUiMessage::VoiceLevelUpdate {
        generation: 1,
        rms: 0.1,
        muted: false,
    });
    assert!(matches!(
        queue.recv().await,
        Some(HostToUiMessage::VoiceLevelUpdate { .. })
    ));

    sender.push(HostToUiMessage::VoiceLevelUpdate {
        generation: 1,
        rms: 0.4,
        muted: false,
    });
    sender.push(HostToUiMessage::VoiceLevelUpdate {
        generation: 1,
        rms: 0.9,
        muted: false,
    });

    // Control frame arriving during throttle window preempts immediately.
    sender.push(HostToUiMessage::HudClearForRecordingRequest { seq: 42 });
    let t_ctrl = tokio::time::Instant::now();
    assert!(matches!(
        queue.recv().await,
        Some(HostToUiMessage::HudClearForRecordingRequest { seq: 42 })
    ));
    assert!(t_ctrl.elapsed() < Duration::from_millis(25));

    // Coalesced RMS emits after throttle interval expires with latest value 0.9.
    let next_rms = queue.recv().await;
    assert!(matches!(
        next_rms,
        Some(HostToUiMessage::VoiceLevelUpdate { rms, .. }) if (rms - 0.9).abs() < 1e-6
    ));

    // Final transcript supersedes stale partial for the same speaker.
    sender.push(HostToUiMessage::VoiceTranscriptUpdate {
        generation: 1,
        seq: 1,
        speaker: TranscriptSpeaker::User,
        text: "hel".to_string(),
        is_final: false,
        clear: false,
    });
    sender.push(HostToUiMessage::VoiceTranscriptUpdate {
        generation: 1,
        seq: 2,
        speaker: TranscriptSpeaker::User,
        text: "hello world".to_string(),
        is_final: true,
        clear: false,
    });
    sender.close();

    let mut rest = Vec::new();
    while let Some(msg) = queue.recv().await {
        rest.push(msg);
    }
    assert!(rest.iter().any(|m| matches!(
        m,
        HostToUiMessage::VoiceTranscriptUpdate {
            seq: 2,
            is_final: true,
            ..
        }
    )));
    assert!(!rest.iter().any(|m| matches!(
        m,
        HostToUiMessage::VoiceTranscriptUpdate {
            seq: 1,
            is_final: false,
            ..
        }
    )));
}

#[tokio::test]
async fn coalescing_queue_flushes_pre_barrier_transcripts_and_disabled_snapshot_telemetry() {
    // 1. HudClearForRecordingRequest must purge already-queued final and partial transcripts
    // while retaining non-transcript normal frames.
    let mut rec_queue = CoalescingOutboundQueue::new(OUTBOUND_QUEUE_CAPACITY);
    rec_queue.push(HostToUiMessage::VoiceTranscriptUpdate {
        generation: 7,
        seq: 10,
        speaker: TranscriptSpeaker::User,
        text: "private spoken password hint".to_string(),
        is_final: true,
        clear: false,
    });
    rec_queue.push(HostToUiMessage::AssistantNoteUpdate {
        generation: 7,
        kind: AssistantNoteKind::Action,
        code: None,
        message: "Recording armed".to_string(),
        needs_hand: false,
    });
    rec_queue.push(HostToUiMessage::VoiceTranscriptUpdate {
        generation: 7,
        seq: 11,
        speaker: TranscriptSpeaker::User,
        text: "partial private speech".to_string(),
        is_final: false,
        clear: false,
    });
    rec_queue.push(HostToUiMessage::HudClearForRecordingRequest { seq: 77 });
    rec_queue.close();

    let mut rec_drained = Vec::new();
    while let Some(msg) = rec_queue.recv().await {
        rec_drained.push(msg);
    }
    assert_eq!(rec_drained.len(), 2);
    assert!(matches!(
        &rec_drained[0],
        HostToUiMessage::HudClearForRecordingRequest { seq: 77 }
    ));
    assert!(matches!(
        &rec_drained[1],
        HostToUiMessage::AssistantNoteUpdate { message, .. } if message == "Recording armed"
    ));

    // 2. Disabled LifecycleSnapshot must clear stale partial transcript and RMS level frames.
    let mut standby_queue = CoalescingOutboundQueue::new(OUTBOUND_QUEUE_CAPACITY);
    standby_queue.push(HostToUiMessage::VoiceTranscriptUpdate {
        generation: 7,
        seq: 20,
        speaker: TranscriptSpeaker::User,
        text: "stale partial".to_string(),
        is_final: false,
        clear: false,
    });
    standby_queue.push(HostToUiMessage::VoiceLevelUpdate {
        generation: 7,
        rms: 0.75,
        muted: false,
    });
    standby_queue.push(HostToUiMessage::LifecycleSnapshot(LifecycleSnapshot {
        enabled: false,
        mode: HudMode::Standby,
        voice_active: false,
        standby_notice: Some("Opensky disabled".to_string()),
        ..sample_snapshot()
    }));
    standby_queue.close();

    let mut standby_drained = Vec::new();
    while let Some(msg) = standby_queue.recv().await {
        standby_drained.push(msg);
    }
    assert_eq!(standby_drained.len(), 1);
    assert!(matches!(
        &standby_drained[0],
        HostToUiMessage::LifecycleSnapshot(snapshot) if !snapshot.enabled
    ));
}
