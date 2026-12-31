//! Thread-safe registry tracking live native companion window handles and OS
//! capture-exclusion status so screen-capture drivers exclude floating HUD
//! surfaces without flicker.

use std::collections::HashSet;
use std::sync::Mutex as StdMutex;

use agistack_desktop_surface_protocol::{CaptureExclusionMode, NativeWindowHandle};

#[derive(Debug, Default)]
struct HudExclusionState {
    handles: Vec<NativeWindowHandle>,
    mode: CaptureExclusionMode,
}

/// Host-owned registry of active native companion window handles excluded from
/// screen capture and recordings.
///
/// Strictly synchronous (`std::sync::Mutex`, never held across `.await`) and
/// shared via `Arc<HudExclusionRegistry>` between [`crate::NativeSurfaceSupervisor`],
/// [`crate::DesktopControlPort`], and [`crate::DesktopNativeDriver`].
#[derive(Debug, Default)]
pub struct HudExclusionRegistry {
    state: StdMutex<HudExclusionState>,
}

impl HudExclusionRegistry {
    /// Creates an empty registry initialized to [`CaptureExclusionMode::Unavailable`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the currently registered native companion window handles and
    /// verified OS capture-exclusion mode.
    pub fn update(&self, handles: Vec<NativeWindowHandle>, mode: CaptureExclusionMode) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.handles = handles;
        guard.mode = mode;
    }

    /// Returns deduplicated native OS window identifiers in registration order.
    pub fn window_ids(&self) -> Vec<u64> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = HashSet::with_capacity(guard.handles.len());
        let mut ids = Vec::with_capacity(guard.handles.len());
        for handle in &guard.handles {
            if seen.insert(handle.native_id) {
                ids.push(handle.native_id);
            }
        }
        ids
    }

    /// Returns a snapshot of all registered [`NativeWindowHandle`] entries.
    pub fn handles(&self) -> Vec<NativeWindowHandle> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handles
            .clone()
    }

    /// Returns the companion's currently reported [`CaptureExclusionMode`].
    pub fn capture_exclusion_mode(&self) -> CaptureExclusionMode {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).mode
    }

    /// Clears all tracked window handles and resets mode to
    /// [`CaptureExclusionMode::Unavailable`].
    pub fn clear(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.handles.clear();
        guard.mode = CaptureExclusionMode::Unavailable;
    }
}
