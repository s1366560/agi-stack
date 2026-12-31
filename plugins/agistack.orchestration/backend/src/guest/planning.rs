//! Schedule creation normalization, reviewed preview projection, and optional
//! model-assisted title suggestion for standalone `agistack.orchestration`.
use agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID;
use agistack_orchestration_contracts::{
    PlanScheduleRequest, SchedulePreviewDto, ScheduleTarget, ScheduleTiming, ScheduleTitleRequest,
    ScheduleTitleResponse,
};
use agistack_plugin_sdk::{GuestHostApi, PluginHttpRequest, PluginHttpResponse};
use agistack_schedule::{RRuleFreq, ScheduleSpec, MIN_EVERY_SECONDS};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use super::state::{
    authorize_session, error_response, is_tenant_schedule_scope, json_response,
    probe_schedule_route, tenant_schedule_scope, validate_schedule_scope,
};

const TOPIC_SUGGEST_TITLE: &str = "agent.command.suggest_schedule_title";

pub(super) struct PlannedSchedule {
    pub scope_id: String,
    pub tenant_wide: bool,
    pub prompt_only: bool,
    pub title: String,
    pub prompt: String,
    pub spec: ScheduleSpec,
    pub next_fire_at_ms: Option<i64>,
    pub expected_session_stamp: Option<u64>,
}

pub(super) fn parse_legacy_payload(
    raw: Value,
    now_ms: i64,
) -> Result<(String, String, ScheduleSpec), String> {
    #[derive(Deserialize)]
    struct CanonicalArgs {
        title: String,
        #[serde(default)]
        prompt: Option<String>,
        spec: ScheduleSpec,
    }

    let now_dt = DateTime::<Utc>::from_timestamp_millis(now_ms)
        .ok_or_else(|| "invalid clock timestamp".to_owned())?;
    let evaluated = crate::policy::process(
        "schedule.create",
        json!({
            "args": raw,
            "now": now_dt,
            "minimum": MIN_EVERY_SECONDS,
        }),
    )
    .map_err(str::to_owned)?;
    let args: CanonicalArgs =
        serde_json::from_value(evaluated).map_err(|e| format!("invalid schedule payload: {e}"))?;
    let prompt = args.prompt.unwrap_or_else(|| args.title.clone());
    Ok((args.title, prompt, args.spec))
}

pub(super) fn compute_initial_fire(
    spec: &mut ScheduleSpec,
    now_ms: i64,
    reviewed_fire: Option<i64>,
) -> Result<Option<i64>, String> {
    let now = DateTime::<Utc>::from_timestamp_millis(now_ms)
        .ok_or_else(|| "invalid clock timestamp".to_owned())?;
    if let ScheduleSpec::RRule {
        dtstart_utc,
        dtstart_ms,
        ..
    } = spec
    {
        if dtstart_utc.is_none() && dtstart_ms.is_none() {
            *dtstart_ms = Some(now_ms);
        }
    }
    let next = spec
        .next_fire_after(now)
        .map_err(|e| format!("invalid schedule: {e}"))?
        .map(|dt| dt.timestamp_millis());
    if reviewed_fire.is_some() && next != reviewed_fire {
        return Err("schedule preview expired".to_owned());
    }
    Ok(next)
}

pub(super) fn project_plan(
    request: &PlanScheduleRequest,
    scope: &str,
    stamp: Option<u64>,
    now: i64,
) -> Result<(SchedulePreviewDto, ScheduleSpec), u16> {
    let anchor_ms = request
        .preview
        .as_ref()
        .map_or(now, |review| review.anchor_ms);
    if anchor_ms > now
        || anchor_ms < 0
        || request
            .preview
            .as_ref()
            .is_some_and(|p| p.next_fire_at_ms <= now)
    {
        return Err(409);
    }
    let anchor = DateTime::<Utc>::from_timestamp_millis(anchor_ms).ok_or(400u16)?;
    let time_zone = request.time_zone.clone();
    let spec = match &request.timing {
        ScheduleTiming::After { seconds } => ScheduleSpec::After {
            after_seconds: u64::from(*seconds),
            created_at_utc: anchor,
        },
        ScheduleTiming::Every { seconds } => ScheduleSpec::Every {
            every_seconds: u64::from(*seconds),
            anchor_utc: anchor,
        },
        ScheduleTiming::At { timestamp } => {
            if let Ok(absolute) = DateTime::parse_from_rfc3339(timestamp) {
                ScheduleSpec::At {
                    timestamp_utc: Some(absolute.with_timezone(&Utc)),
                    local_date: None,
                    local_time: None,
                    time_zone: None,
                }
            } else {
                let (date, time) = timestamp.split_once('T').ok_or(400u16)?;
                ScheduleSpec::At {
                    timestamp_utc: None,
                    local_date: Some(date.to_owned()),
                    local_time: Some(time.to_owned()),
                    time_zone: Some(time_zone),
                }
            }
        }
        ScheduleTiming::Daily { time } => ScheduleSpec::Daily {
            time: time.clone(),
            time_zone,
        },
        ScheduleTiming::Weekly { weekdays, time } => ScheduleSpec::Weekly {
            weekdays: weekdays.clone(),
            time: time.clone(),
            time_zone,
        },
        ScheduleTiming::Cron { expression } => {
            if expression.split_whitespace().count() != 5 {
                return Err(400);
            }
            ScheduleSpec::Cron {
                expression: expression.clone(),
                time_zone,
            }
        }
        ScheduleTiming::Rrule { frequency, time } => ScheduleSpec::RRule {
            freq: match frequency.as_str() {
                "daily" => RRuleFreq::Daily,
                "weekly" => RRuleFreq::Weekly,
                "monthly" => RRuleFreq::Monthly,
                _ => return Err(400),
            },
            interval: 1,
            by_weekday: vec![],
            by_month_day: vec![],
            time: time.clone(),
            time_zone,
            until_utc: None,
            dtstart_utc: Some(anchor),
            dtstart_ms: None,
        },
    };
    if matches!(
        spec,
        ScheduleSpec::After { .. }
            | ScheduleSpec::Every { .. }
            | ScheduleSpec::At {
                timestamp_utc: Some(_),
                ..
            }
    ) {
        ScheduleSpec::Daily {
            time_zone: request.time_zone.clone(),
            time: "12:00".into(),
        }
        .next_fire_after(anchor)
        .map_err(|_| 400u16)?;
    }
    let next_fire_at_ms = spec
        .next_fire_after(anchor)
        .map_err(|_| 400u16)?
        .ok_or(400u16)?
        .timestamp_millis();
    if next_fire_at_ms <= now {
        return Err(409);
    }
    let preview = SchedulePreviewDto {
        anchor_ms,
        next_fire_at_ms,
        time_zone: request.time_zone.clone(),
        scope_id: scope.to_owned(),
        session_created_at_ms: stamp,
    };
    if request.preview.as_ref().is_some_and(|old| old != &preview) {
        return Err(409);
    }
    Ok((preview, spec))
}

pub(super) async fn parse_create_http(
    host: &GuestHostApi,
    req: &PluginHttpRequest,
    caller_tenant: &str,
    now_ms: i64,
) -> Result<PlannedSchedule, PluginHttpResponse> {
    let action = req.query.get("action").map(String::as_str);
    if action.is_none() {
        #[derive(Deserialize)]
        struct LegacyCreate {
            #[serde(default)]
            scope_id: Option<String>,
            #[serde(flatten)]
            spec: Value,
        }
        let legacy: LegacyCreate = serde_json::from_slice(&req.body)
            .map_err(|e| error_response(400, format!("invalid schedule JSON: {e}")))?;
        if ["timing", "target", "preview"]
            .iter()
            .any(|k| legacy.spec.get(k).is_some())
        {
            return Err(error_response(400, "schedule action is required"));
        }
        let caller_ns = tenant_schedule_scope(caller_tenant);
        let (scope_id, tenant_wide) = match legacy.scope_id.as_deref() {
            None => (caller_ns, true),
            Some(raw) => {
                let valid = validate_schedule_scope(raw).map_err(|e| error_response(400, e))?;
                if is_tenant_schedule_scope(&valid) {
                    if valid != caller_ns {
                        return Err(error_response(
                            403,
                            "cross-tenant access denied for schedule scope_id",
                        ));
                    }
                    (caller_ns, true)
                } else if valid == caller_tenant {
                    match authorize_session(host, &valid, false).await {
                        Ok(auth) if auth.tenant_id == caller_tenant => (valid, false),
                        _ => (caller_ns, true),
                    }
                } else {
                    match authorize_session(host, &valid, false).await {
                        Ok(auth) if auth.tenant_id == caller_tenant => (valid, false),
                        Ok(_) => {
                            return Err(error_response(
                                403,
                                "cross-tenant access denied for schedule scope_id",
                            ));
                        }
                        Err(err) => return Err(super::state::map_auth_err_to_http(&err)),
                    }
                }
            }
        };
        let (title, prompt, mut spec) =
            parse_legacy_payload(legacy.spec, now_ms).map_err(|e| error_response(400, e))?;
        let next_fire_at_ms =
            compute_initial_fire(&mut spec, now_ms, None).map_err(|e| error_response(400, e))?;
        return Ok(PlannedSchedule {
            scope_id,
            tenant_wide,
            prompt_only: false,
            title,
            prompt,
            spec,
            next_fire_at_ms,
            expected_session_stamp: None,
        });
    }

    let request: PlanScheduleRequest =
        serde_json::from_slice(&req.body).map_err(|_| error_response(400, "invalid schedule"))?;
    if !matches!(
        (action, &request.preview),
        (Some("preview"), None) | (Some("create"), Some(_))
    ) || (action == Some("create")
        && (request.title.trim().is_empty() || request.prompt.trim().is_empty()))
    {
        return Err(error_response(
            400,
            "schedule title, instructions and review are required",
        ));
    }
    let denied = || error_response(403, "schedule target unavailable");
    let (scope, stamp) = match &request.target {
        ScheduleTarget::Isolated => (tenant_schedule_scope(caller_tenant), None),
        ScheduleTarget::Session { session_id } => {
            let scope = validate_schedule_scope(session_id).map_err(|_| denied())?;
            if is_tenant_schedule_scope(&scope) {
                return Err(denied());
            }
            let auth = authorize_session(host, &scope, false)
                .await
                .map_err(|_| denied())?;
            if auth.tenant_id != caller_tenant || !probe_schedule_route(host, &scope).await {
                return Err(denied());
            }
            let stamp = auth.session_created_at_ms.ok_or_else(denied)?;
            (scope, Some(stamp))
        }
    };
    let (review, mut spec) = project_plan(&request, &scope, stamp, now_ms)
        .map_err(|code| error_response(code, "invalid or expired schedule preview"))?;
    if action == Some("preview") {
        return Err(json_response(200, json!(review)));
    }
    let next_fire_at_ms = compute_initial_fire(&mut spec, now_ms, Some(review.next_fire_at_ms))
        .map_err(|e| error_response(409, e))?;
    Ok(PlannedSchedule {
        scope_id: scope,
        tenant_wide: stamp.is_none(),
        prompt_only: true,
        title: request.title,
        prompt: request.prompt,
        spec,
        next_fire_at_ms,
        expected_session_stamp: stamp,
    })
}

pub(super) async fn handle_suggest_title(
    host: &GuestHostApi,
    req: &PluginHttpRequest,
) -> PluginHttpResponse {
    let Ok(input) = serde_json::from_slice::<ScheduleTitleRequest>(&req.body) else {
        return error_response(400, "invalid schedule title request");
    };
    let valid = match &input {
        ScheduleTitleRequest::Probe { probe } => *probe,
        ScheduleTitleRequest::Suggest { prompt, locale } => {
            !prompt.trim().is_empty()
                && prompt.chars().count() <= 4096
                && matches!(locale.as_str(), "zh" | "en")
        }
    };
    if !valid {
        return error_response(400, "invalid schedule title request");
    }
    let probe = matches!(input, ScheduleTitleRequest::Probe { .. });
    let result = host
        .events_request_to(AGENT_RUNTIME_PLUGIN_ID, TOPIC_SUGGEST_TITLE, json!(input))
        .await
        .ok();
    let parsed = result.and_then(|data| serde_json::from_value::<ScheduleTitleResponse>(data).ok());
    if probe {
        return json_response(
            200,
            json!(ScheduleTitleResponse::Availability {
                available: matches!(
                    parsed,
                    Some(ScheduleTitleResponse::Availability { available: true })
                ),
            }),
        );
    }
    if let Some(ScheduleTitleResponse::Suggestion { title }) = parsed {
        let trimmed = title.trim();
        if !trimmed.is_empty()
            && trimmed.chars().count() <= 80
            && !trimmed.chars().any(char::is_control)
        {
            return json_response(
                200,
                json!(ScheduleTitleResponse::Suggestion {
                    title: trimmed.to_owned(),
                }),
            );
        }
    }
    error_response(503, "schedule title unavailable")
}
