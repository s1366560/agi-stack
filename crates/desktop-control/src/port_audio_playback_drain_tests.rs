use agistack_runtime::DesktopLeaseScope;
use serde_json::json;

use super::{ClaimPlaybackOutcome, FinishPlayOutcome};
use crate::consent::ConsentTokenRegistry;
use crate::port::audio::AudioStreamHub;

fn scope(plugin_id: &str, generation: u64, seq: u64) -> DesktopLeaseScope {
    DesktopLeaseScope {
        plugin_id: plugin_id.into(),
        generation,
        lease_id: format!("{plugin_id}:{generation}:{seq}"),
    }
}

#[test]
fn early_drain_before_first_chunk_response_releases_owner_for_other_plugins() {
    let hub = AudioStreamHub::new();
    let consent = ConsentTokenRegistry::new();
    let scope_a = scope("agistack.opensky", 1, 1);
    let scope_b = scope("agistack.other", 1, 1);

    let ClaimPlaybackOutcome::Claimed { epoch } = hub
        .claim_playback_owner(&scope_a, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected claim");
    };

    // Short first chunk finishes in Electron and emits drain notification BEFORE
    // capture.audio_play's RPC response is processed by finish_play_pcm_ok.
    let cleared_early = hub.handle_playback_drained_notification(&json!({
        "generation": 1,
        "plugin_id": "agistack.opensky",
        "lease_generation": 1,
    }));
    assert!(
        !cleared_early,
        "cannot clear while play RPC is still in flight"
    );

    let finish = hub.finish_play_pcm_ok(&scope_a, epoch, Some(1), true);
    assert_eq!(finish, FinishPlayOutcome::Active);
    assert!(
        !hub.is_playback_active(),
        "reconciled early drain on first chunk must release playback ownership"
    );

    // Another plugin must immediately be able to claim playback.
    assert!(matches!(
        hub.claim_playback_owner(&scope_b, &consent, consent.audio_mute_epoch()),
        Ok(ClaimPlaybackOutcome::Claimed { .. })
    ));
}

#[test]
fn early_drain_on_established_generation_releases_owner_when_accepted_response_arrives() {
    let hub = AudioStreamHub::new();
    let consent = ConsentTokenRegistry::new();
    let scope_a1 = scope("agistack.opensky", 1, 1);
    let scope_a2 = scope("agistack.opensky", 1, 2);
    let scope_b = scope("agistack.other", 1, 1);

    // Chunk 1 establishes bridge_generation = Some(1).
    let ClaimPlaybackOutcome::Claimed { epoch } = hub
        .claim_playback_owner(&scope_a1, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected claim");
    };
    assert_eq!(
        hub.finish_play_pcm_ok(&scope_a1, epoch, Some(1), true),
        FinishPlayOutcome::Active
    );
    assert!(hub.is_playback_active());

    // Chunk 2 claims same owner epoch; drain for gen 1 arrives before chunk 2 RPC resolves.
    let ClaimPlaybackOutcome::Claimed { epoch: epoch2 } = hub
        .claim_playback_owner(&scope_a2, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected claim");
    };
    assert_eq!(epoch, epoch2);
    assert!(!hub.handle_playback_drained_notification(&json!({
        "generation": 1,
        "plugin_id": "agistack.opensky",
        "lease_generation": 1,
    })));

    assert_eq!(
        hub.finish_play_pcm_ok(&scope_a2, epoch2, Some(1), true),
        FinishPlayOutcome::Active
    );
    assert!(
        !hub.is_playback_active(),
        "reconciled early drain on established generation must release playback ownership"
    );
    assert!(matches!(
        hub.claim_playback_owner(&scope_b, &consent, consent.audio_mute_epoch()),
        Ok(ClaimPlaybackOutcome::Claimed { .. })
    ));
}

#[test]
fn older_generation_drain_does_not_release_newer_accepted_generation() {
    let hub = AudioStreamHub::new();
    let consent = ConsentTokenRegistry::new();
    let scope_a1 = scope("agistack.opensky", 1, 1);
    let scope_a2 = scope("agistack.opensky", 1, 2);

    let ClaimPlaybackOutcome::Claimed { epoch } = hub
        .claim_playback_owner(&scope_a1, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected claim");
    };
    assert_eq!(
        hub.finish_play_pcm_ok(&scope_a1, epoch, Some(1), true),
        FinishPlayOutcome::Active
    );

    // Chunk 2 starts; gen 1 drains while chunk 2 is in flight, then chunk 2 advances to gen 2.
    let ClaimPlaybackOutcome::Claimed { epoch: epoch2 } = hub
        .claim_playback_owner(&scope_a2, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected claim");
    };
    assert!(!hub.handle_playback_drained_notification(&json!({
        "generation": 1,
        "plugin_id": "agistack.opensky",
        "lease_generation": 1,
    })));

    assert_eq!(
        hub.finish_play_pcm_ok(&scope_a2, epoch2, Some(2), true),
        FinishPlayOutcome::Active
    );
    assert!(
        hub.is_playback_active(),
        "drain for gen 1 must not release owner that advanced to gen 2"
    );

    // Stale gen 1 notification after gen 2 is established must still be ignored.
    assert!(!hub.handle_playback_drained_notification(&json!({
        "generation": 1,
        "plugin_id": "agistack.opensky",
        "lease_generation": 1,
    })));
    assert!(hub.is_playback_active());

    // Matching gen 2 drain clears ownership.
    assert!(hub.handle_playback_drained_notification(&json!({
        "generation": 2,
        "plugin_id": "agistack.opensky",
        "lease_generation": 1,
    })));
    assert!(!hub.is_playback_active());
}
