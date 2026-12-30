//! Shared managed desktop recording start/stop/listing helpers invoked by both
//! offline `LocalCommand::Record` (`POST /command`) and `/recordings`.
//!
//! Supports primary native `video/mp4` (`.mp4`) recordings alongside legacy
//! `video/webm` (`.webm`) read compatibility strictly scoped per tenant.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agistack_opensky_contracts::OpenskyRecordingDto;
use agistack_runtime::{DesktopInspectRequest, PrincipalContext};
use serde_json::{json, Value};

use crate::plugin::{OpenskyState, RecordingStopClaim, Resource};

const AUTO_FINALIZE_FLUSH_MARGIN_MS: u64 = 250;
const RECORDING_KV_PREFIX: &str = "opensky:recording:";
const MAX_LISTED_RECORDINGS: usize = 32;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn recording_kv_key(id: &str) -> String {
    format!("{RECORDING_KV_PREFIX}{id}")
}

/// Resolves the canonical video MIME type for supported managed recording
/// extensions: primary `.mp4` (`video/mp4`) and legacy `.webm` (`video/webm`).
pub(crate) fn recording_mime_type_for_path(path: &str) -> Option<&'static str> {
    let ext = Path::new(path).extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("mp4") {
        Some("video/mp4")
    } else if ext.eq_ignore_ascii_case("webm") {
        Some("video/webm")
    } else {
        None
    }
}

/// Returns `true` when `path` points to a supported `.mp4` or legacy `.webm`
/// recording artifact.
pub(crate) fn is_supported_recording_path(path: &str) -> bool {
    recording_mime_type_for_path(path).is_some()
}

pub(crate) async fn persist_recording_dto(
    state: &OpenskyState,
    tenant_id: &str,
    dto: &OpenskyRecordingDto,
) -> bool {
    if dto.status != "completed"
        || !dto
            .output_path
            .as_deref()
            .is_some_and(is_supported_recording_path)
    {
        return false;
    }
    let Ok(value) = serde_json::to_value(dto) else {
        return false;
    };
    state
        .host()
        .storage_set(tenant_id, &recording_kv_key(&dto.id), value)
        .await
        .is_ok()
}

pub(crate) async fn persist_recording_by_id(
    state: &OpenskyState,
    tenant_id: &str,
    rec_id: &str,
) -> bool {
    let Some(dto) = state
        .list_recordings(tenant_id)
        .into_iter()
        .find(|r| r.id == rec_id)
    else {
        return false;
    };
    persist_recording_dto(state, tenant_id, &dto).await
}

/// Lists recent recordings for `principal.tenant_id`, merging active/in-memory
/// session entries with tenant-scoped KV history so both native `.mp4` and
/// legacy `.webm` artifacts remain readable while rejecting unsupported paths.
pub(crate) async fn list_managed_recordings(
    state: &OpenskyState,
    principal: &PrincipalContext,
) -> Vec<OpenskyRecordingDto> {
    let tenant_id = principal.tenant_id.as_str();
    let mut seen = HashSet::new();
    let mut entries: Vec<(usize, OpenskyRecordingDto)> = Vec::new();

    for (idx, rec) in state.list_recordings(tenant_id).into_iter().enumerate() {
        if rec
            .output_path
            .as_deref()
            .is_some_and(|p| !is_supported_recording_path(p))
        {
            continue;
        }
        if seen.insert(rec.id.clone()) {
            entries.push((idx, rec));
        }
    }

    if let Ok(keys) = state
        .host()
        .storage_list(tenant_id, RECORDING_KV_PREFIX)
        .await
    {
        let mut kv_rank = entries.len();
        for key in keys {
            if let Ok(Some(val)) = state.host().storage_get(tenant_id, &key).await {
                if let Ok(rec) = serde_json::from_value::<OpenskyRecordingDto>(val) {
                    if rec
                        .output_path
                        .as_deref()
                        .is_some_and(|p| !is_supported_recording_path(p))
                    {
                        continue;
                    }
                    if seen.insert(rec.id.clone()) {
                        entries.push((kv_rank, rec));
                        kv_rank += 1;
                    }
                }
            }
        }
    }

    entries.sort_by(|(rank_a, a), (rank_b, b)| {
        b.started_at_ms
            .cmp(&a.started_at_ms)
            .then_with(|| rank_a.cmp(rank_b))
    });
    entries.truncate(MAX_LISTED_RECORDINGS);
    entries.into_iter().map(|(_, rec)| rec).collect()
}

/// Starts a bounded `1..=15`s silent `video/mp4` recording through the Host
/// desktop port, records it into tenant-scoped [`OpenskyState`], schedules a
/// bounded auto-finalize task so timed recordings persist automatically without
/// manual stop, and broadcasts tenant SSE status updates.
pub(crate) async fn start_managed_recording(
    state: &Arc<OpenskyState>,
    principal: &PrincipalContext,
    requested_seconds: u8,
    display_id: Option<String>,
    window_id: Option<String>,
) -> Result<OpenskyRecordingDto, (u16, String)> {
    let (epoch, _opening) = state.begin_transition(&principal.tenant_id, Resource::Recording);
    let max_s = state.max_recording_seconds().clamp(1, 15);
    let secs = requested_seconds.clamp(1, max_s);
    let rec_id = format!("rec-{}", uuid::Uuid::new_v4().simple());
    let resolved_display = display_id.or_else(|| state.selected_display_id());
    let locked = state.locked_window_id();
    if (state.window_only_enabled() && locked.is_none())
        || matches!((&window_id, &locked), (Some(requested), Some(bound)) if requested != bound)
    {
        return Err((
            409,
            "window_lock_violation: select the locked window to record".into(),
        ));
    }
    let resolved_window = window_id.or(locked);
    // Local recording is a separate explicit action. It never changes the
    // model-sharing preference and cannot implicitly prompt for OS access.
    if state
        .missing_permission(principal, false, true)
        .await
        .is_some()
    {
        return Err((409, "DESKTOP_PERMISSION_REQUIRED:screen_recording".into()));
    }
    crate::guard::display::current_display(state.host(), principal, resolved_display.as_deref())
        .await
        .map_err(|err| (409, err.to_string()))?;
    if epoch != state.cancel_epoch() {
        return Err((409, "aborted_by_stop".into()));
    }

    let resp = state
        .host()
        .desktop_inspect_call(
            principal,
            DesktopInspectRequest::RecordStart {
                recording_id: Some(rec_id.clone()),
                display_id: resolved_display.clone(),
                window_id: resolved_window.clone(),
                fps: Some(15),
                max_duration_ms: Some(u64::from(secs) * 1000),
            },
        )
        .await
        .map_err(|e| (503, e.to_string()))?;

    if !resp.ok {
        return Err((
            503,
            resp.error
                .unwrap_or_else(|| "recording backend unavailable".into()),
        ));
    }

    let returned_id = resp
        .data
        .get("recording_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&rec_id)
        .to_string();
    let output_path = resp
        .data
        .get("output_path")
        .and_then(Value::as_str)
        .filter(|p| is_supported_recording_path(p))
        .map(str::to_owned);
    let completed = resp.data.get("status").and_then(Value::as_str) == Some("completed")
        || output_path.is_some();
    let started_at_ms = resp
        .data
        .get("started_at_ms")
        .and_then(Value::as_u64)
        .unwrap_or_else(now_ms);
    let duration_seconds = resp
        .data
        .get("duration_seconds")
        .and_then(Value::as_u64)
        .map(|s| s.clamp(1, 15) as u8)
        .unwrap_or(secs);

    let dto = OpenskyRecordingDto {
        id: returned_id,
        status: if completed {
            "completed".into()
        } else {
            "recording".into()
        },
        duration_seconds,
        display_id: resolved_display,
        window_id: resolved_window,
        output_path,
        started_at_ms,
        completed_at_ms: if completed { Some(now_ms()) } else { None },
    };

    let current = state.push_recording(&principal.tenant_id, dto.clone(), epoch);
    if !current {
        if completed {
            persist_recording_dto(state, &principal.tenant_id, &dto).await;
        } else {
            state
                .finalize_stop_recording(principal, &principal.tenant_id, &dto.id)
                .await;
        }
        return Err((409, "aborted_by_stop".into()));
    }
    if completed {
        persist_recording_dto(state, &principal.tenant_id, &dto).await;
    } else {
        let weak_state = Arc::downgrade(state);
        let principal_owned = principal.clone();
        let rec_id_for_timer = dto.id.clone();
        let wait_duration = Duration::from_secs(u64::from(dto.duration_seconds))
            + Duration::from_millis(AUTO_FINALIZE_FLUSH_MARGIN_MS);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(wait_duration).await;
            let Some(strong_state) = weak_state.upgrade() else {
                return;
            };
            if !strong_state.host().is_current() {
                return;
            }
            let _ = stop_managed_recording_inner(
                &strong_state,
                &principal_owned,
                Some(rec_id_for_timer),
                true,
            )
            .await;
        })
        .abort_handle();
        state.set_recording_timer(&principal.tenant_id, &dto.id, handle);
    }
    state.broadcast_status_for_tenant(&principal.tenant_id);
    Ok(dto)
}

/// Stops an active desktop recording owned by `principal.tenant_id`, persists
/// the saved managed `.mp4` (or legacy `.webm`) path into [`OpenskyState`] and
/// tenant-scoped KV storage, and broadcasts updated tenant status over SSE.
/// Always clears active state on backend failure so `recording_active` never
/// wedges.
pub(crate) async fn stop_managed_recording(
    state: &OpenskyState,
    principal: &PrincipalContext,
    recording_id: Option<String>,
) -> Result<(String, Option<String>, Value), (u16, String)> {
    stop_managed_recording_inner(state, principal, recording_id, false).await
}

async fn stop_managed_recording_inner(
    state: &OpenskyState,
    principal: &PrincipalContext,
    recording_id: Option<String>,
    from_auto_timer: bool,
) -> Result<(String, Option<String>, Value), (u16, String)> {
    let tenant_id = principal.tenant_id.as_str();
    let Some(rec_id) = recording_id.or_else(|| state.active_recording_id(tenant_id)) else {
        return Err((404, "no active recording".into()));
    };

    let _closing = state.begin_transition(tenant_id, Resource::Recording);
    match state.claim_recording_stop(tenant_id, &rec_id, from_auto_timer) {
        RecordingStopClaim::Claimed => {}
        RecordingStopClaim::AlreadyCompleted(existing) => {
            let mime = existing
                .output_path
                .as_deref()
                .and_then(recording_mime_type_for_path)
                .unwrap_or("video/mp4");
            return Ok((
                existing.id.clone(),
                existing.output_path.clone(),
                json!({
                    "recording_id": existing.id,
                    "status": existing.status,
                    "mime_type": mime,
                    "output_path": existing.output_path,
                }),
            ));
        }
        RecordingStopClaim::AlreadyStopping => {
            return Err((409, "recording stop already in progress".into()));
        }
        RecordingStopClaim::NotFound => {
            return Err((404, "recording not found for tenant".into()));
        }
    }

    let call_result = state
        .host()
        .desktop_inspect_call(
            principal,
            DesktopInspectRequest::RecordStop {
                recording_id: rec_id.clone(),
            },
        )
        .await;

    let resp = match call_result {
        Ok(resp) if resp.ok => resp,
        Ok(resp) => {
            state.complete_recording(
                tenant_id,
                &rec_id,
                now_ms(),
                None,
                Some("failed"),
                !from_auto_timer,
            );
            state.broadcast_status_for_tenant(tenant_id);
            return Err((
                503,
                resp.error.unwrap_or_else(|| "recording stop failed".into()),
            ));
        }
        Err(err) => {
            state.complete_recording(
                tenant_id,
                &rec_id,
                now_ms(),
                None,
                Some("failed"),
                !from_auto_timer,
            );
            state.broadcast_status_for_tenant(tenant_id);
            return Err((503, err.to_string()));
        }
    };

    let output_path = resp
        .data
        .get("output_path")
        .and_then(Value::as_str)
        .filter(|p| is_supported_recording_path(p))
        .map(str::to_owned);
    state.complete_recording(
        tenant_id,
        &rec_id,
        now_ms(),
        output_path.clone(),
        Some("completed"),
        !from_auto_timer,
    );
    persist_recording_by_id(state, tenant_id, &rec_id).await;
    state.broadcast_status_for_tenant(tenant_id);
    Ok((rec_id, output_path, resp.data))
}
