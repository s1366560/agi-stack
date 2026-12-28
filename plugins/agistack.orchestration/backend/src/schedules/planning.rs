//! Previews and writes share one authorization and calendar projection. A preview
//! never opens a session, mutates a schedule or invokes a language model.
use super::*;
use agistack_orchestration_contracts::{
    PlanScheduleRequest, SchedulePreviewDto, ScheduleTarget, ScheduleTiming,
};
use agistack_schedule::{RRuleFreq, ScheduleSpec};
use chrono::{DateTime, Utc};

pub(super) struct Registration {
    pub args: Value,
    pub review: Option<SchedulePreviewDto>,
}

impl From<Value> for Registration {
    fn from(args: Value) -> Self {
        Self { args, review: None }
    }
}

impl Registration {
    pub(super) fn persist(
        self,
        schedules: &ScheduleService,
        scope: &str,
    ) -> Result<crate::ManagedSchedule, String> {
        let (title, prompt, spec) =
            crate::service::parse_schedule_create_payload(self.args).map_err(|e| e.to_string())?;
        schedules
            .create_checked(
                scope,
                title,
                prompt,
                spec,
                self.review.map(|p| p.next_fire_at_ms),
            )
            .map_err(|e| e.to_string())
    }
}

pub(crate) async fn handle_create_schedule(
    schedules: ScheduleService,
    owners: ScheduleOwnersMap,
    host: ScopedHostApi,
    req: PluginHttpRequest,
    journal: Option<ScopedJournal>,
) -> PluginHttpResponse {
    if req.query_param("action") == Some("suggest_title") {
        return title::suggest(&host, &req).await;
    }
    if req.query_param("action") == Some("supervision") {
        return delivery::intervene(&schedules, &owners, &host, &req, journal.as_ref()).await;
    }
    let (scope, owner_tenant, is_session_scoped, registration) =
        match parse_request(&host, &req).await {
            Ok(input) => input,
            Err(response) => return response,
        };
    if let Some(j) = journal {
        if req.principal.tenant_id != owner_tenant {
            return PluginHttpResponse::error(403, "invalid schedule owner");
        }
        return match shared::create(
            &host,
            &j,
            &req.principal,
            &scope,
            !is_session_scoped,
            registration,
        )
        .await
        {
            Ok(info) => PluginHttpResponse::ok_json(&info),
            Err(_) => PluginHttpResponse::error(503, "schedule unavailable"),
        };
    }
    let (schedules, owners) = match schedules
        .http_view(&owners, &host, &req.principal.tenant_id)
        .await
    {
        Ok(v) => v,
        Err(e) => return e,
    };
    if host
        .require_capability(&owner_tenant, "storage:kv:self")
        .is_err()
    {
        return PluginHttpResponse::error(403, "schedule access denied");
    }
    let created = match create_and_record_schedule(
        &schedules,
        &owners,
        &host,
        &scope,
        (
            &owner_tenant,
            (owner_tenant == req.principal.tenant_id).then(|| req.principal.user_id.clone()),
        ),
        !is_session_scoped,
        registration,
    )
    .await
    {
        Ok(c) => c,
        Err(e) if e == authority::conflict().to_string() => {
            return PluginHttpResponse::error(409, e)
        }
        Err(e) => return PluginHttpResponse::error(400, e),
    };
    if is_session_scoped {
        if let Err(resp) = verify_session_schedule_or_rollback(
            &schedules,
            &owners,
            &host,
            &req.principal,
            &scope,
            &created.id,
            &owner_tenant,
        )
        .await
        {
            return resp;
        }
    }
    PluginHttpResponse::ok_json(&created)
}

type CreateInput = (String, String, bool, Registration);

async fn parse_request(
    host: &ScopedHostApi,
    req: &PluginHttpRequest,
) -> Result<CreateInput, PluginHttpResponse> {
    let action = req.query_param("action");
    // Keep the original tool/automation wire format separate from the reviewed editor.
    if action.is_none() {
        #[derive(Deserialize)]
        struct LegacyCreate {
            #[serde(default)]
            scope_id: Option<String>,
            #[serde(flatten)]
            spec: Value,
        }
        let legacy: LegacyCreate = req
            .json_body()
            .map_err(|e| PluginHttpResponse::error(400, e))?;
        if ["timing", "target", "preview"]
            .iter()
            .any(|k| legacy.spec.get(k).is_some())
        {
            return Err(PluginHttpResponse::error(
                400,
                "schedule action is required",
            ));
        }
        let (scope, tenant, session) =
            resolve_create_scope(host, &req.principal, legacy.scope_id.as_deref()).await?;
        return Ok((scope, tenant, session, legacy.spec.into()));
    }
    let request: PlanScheduleRequest = req
        .json_body()
        .map_err(|_| PluginHttpResponse::error(400, "invalid schedule"))?;
    if !matches!(
        (action, &request.preview),
        (Some("preview"), None) | (Some("create"), Some(_))
    ) || (action == Some("create")
        && (request.title.trim().is_empty() || request.prompt.trim().is_empty()))
    {
        return Err(PluginHttpResponse::error(
            400,
            "schedule title, instructions and review are required",
        ));
    }
    let principal = &req.principal;
    let tenant = normalize_tenant_id(&principal.tenant_id);
    host.require_capability(&tenant, "storage:kv:self")
        .map_err(|_| PluginHttpResponse::error(403, "schedule access denied"))?;
    let denied = || PluginHttpResponse::error(403, "schedule target unavailable");
    let (scope, stamp) = match &request.target {
        ScheduleTarget::Isolated => (tenant_schedule_scope(&tenant), None),
        ScheduleTarget::Session { session_id } => {
            let scope = validate_schedule_scope(session_id).map_err(|_| denied())?;
            if is_tenant_schedule_scope(&scope)
                || authorize_scope_session(host, principal, &scope, "schedule target unavailable")
                    .await?
                    != tenant
                || !worker::local_target(host, principal, &scope).await
            {
                return Err(denied());
            }
            // The scheduler must independently be able to use this exact session.
            let stamp = worker::session_stamp(host, &worker::principal(&tenant), &scope)
                .await
                .map_err(|_| denied())?;
            (scope, Some(stamp))
        }
    };
    let (review, spec) = project(&request, &scope, stamp, Utc::now().timestamp_millis())
        .map_err(|code| PluginHttpResponse::error(code, "invalid or expired schedule preview"))?;
    if action == Some("preview") {
        return Err(PluginHttpResponse::ok_json(&review));
    }
    let args = json!({"title":request.title,"prompt":request.prompt,"spec":spec});
    Ok((
        scope,
        tenant,
        stamp.is_some(),
        Registration {
            args,
            review: Some(review),
        },
    ))
}

fn project(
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
        // Absolute timestamps and intervals use the zone for display only.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(timing: ScheduleTiming) -> PlanScheduleRequest {
        PlanScheduleRequest {
            title: "周报".into(),
            prompt: "汇总本周提交".into(),
            target: ScheduleTarget::Session {
                session_id: "s".into(),
            },
            time_zone: "Asia/Shanghai".into(),
            timing,
            preview: None,
        }
    }

    #[test]
    fn weekly_preview_uses_iso_sunday_and_the_selected_zone() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .timestamp_millis();
        let mut p = plan(ScheduleTiming::Weekly {
            time: "09:00".into(),
            weekdays: vec![7],
        });
        let (sunday, _) = project(&p, "s", Some(1), now).unwrap();
        let utc = DateTime::parse_from_rfc3339("2026-01-04T01:00:00Z")
            .unwrap()
            .timestamp_millis();
        assert_eq!(sunday.next_fire_at_ms, utc);
        p.time_zone = "UTC".into();
        assert_eq!(
            project(&p, "s", Some(1), now).unwrap().0.next_fire_at_ms,
            utc + 8 * 3600000
        );
        for weekdays in [vec![], vec![1, 1], vec![0], vec![9]] {
            p.timing = ScheduleTiming::Weekly {
                time: "09:00".into(),
                weekdays,
            };
            assert_eq!(project(&p, "s", Some(1), now), Err(400));
        }
    }

    #[test]
    fn invalid_intervals_are_rejected_and_approved_creation_cannot_roll_forward_or_retarget() {
        let now = Utc::now().timestamp_millis();
        for seconds in [0, 5, 59] {
            assert_eq!(
                project(&plan(ScheduleTiming::Every { seconds }), "s", Some(1), now),
                Err(400)
            );
        }
        let mut p = plan(ScheduleTiming::Every { seconds: 60 });
        let (review, spec) = project(&p, "s", Some(1), now).unwrap();
        assert_eq!(review.next_fire_at_ms, now + 60000);
        p.preview = Some(review.clone());
        assert_eq!(project(&p, "s", Some(1), now + 1000).unwrap().0, review);
        assert_eq!(project(&p, "s", Some(1), now + 60000), Err(409));
        assert_eq!(project(&p, "other", Some(1), now), Err(409));
        assert_eq!(project(&p, "s", Some(2), now), Err(409));
        let args = json!({"title":p.title,"prompt":p.prompt,"spec":spec});
        let schedules = ScheduleService::new();
        let r = Registration {
            args,
            review: Some(review),
        }
        .persist(&schedules, "s")
        .unwrap();
        assert_eq!(r.next_fire_at_ms, Some(now + 60000));
        assert_eq!(
            (r.title, r.prompt, r.scope_id),
            (p.title, p.prompt, "s".into())
        );
    }
}
