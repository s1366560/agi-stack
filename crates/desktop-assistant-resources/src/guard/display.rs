//! Resolve only the requested screen, or the primary for automatic selection.
//! Never synthesize geometry after a hotplug or a display-enumeration failure.

use agistack_runtime::{PrincipalContext, ScopedHostApi};

use super::verify::{query_displays, DisplayGeometry};
use super::GuardError;

pub(crate) fn resolve_display<'a>(
    displays: &'a [DisplayGeometry],
    requested: Option<&str>,
) -> Option<&'a DisplayGeometry> {
    let mut matches = displays.iter().filter(|d| match requested {
        Some(id) => d.id == id,
        None => d.primary,
    });
    let display = matches.next()?;
    (matches.next().is_none()
        && !display.id.trim().is_empty()
        && display.width > 0
        && display.height > 0
        && display.scale_factor.is_finite()
        && display.scale_factor > 0.0)
        .then_some(display)
}

pub(crate) async fn current_display(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    requested: Option<&str>,
) -> Result<DisplayGeometry, GuardError> {
    let displays = query_displays(host, principal).await.map_err(|_| {
        GuardError::Execution("display_unavailable: could not verify connected displays".into())
    })?;
    resolve_display(&displays, requested)
        .cloned()
        .ok_or_else(|| {
            GuardError::Drift("display_unavailable: reconnect or select the target display".into())
        })
}
