#![cfg(feature = "in-host")]

use agistack_desktop_control::{sample_valid_mp4_bytes, FakeNativeRecorderBackend};

pub fn configure_mock_native_recorder(
    recorder: &FakeNativeRecorderBackend,
    duration_ms: u64,
) -> Vec<u8> {
    let mp4 = sample_valid_mp4_bytes();
    recorder.set_next_output("video/mp4", mp4.clone(), duration_ms);
    mp4
}
