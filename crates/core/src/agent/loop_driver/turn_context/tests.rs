//! Reconstruct the terminal events without logging provider, tool or user text.
use super::*;
use crate::agent::session::{ToolEffect, ToolErrorInfo};

#[test]
fn desktop_resume_matches_only_the_bound_permission_and_keeps_private_data_out() {
    let checkpoint = |access: &str,
                      progress: bool,
                      name: &str,
                      effect: ToolEffect,
                      parent: serde_json::Value| {
        let mut log = SessionLog::new("desktop");
        append(&mut log, Event::TurnStart { turn: 1 });
        append(
            &mut log,
            Event::ToolResult {
                turn: 1,
                step: 3,
                call_id: "private-id".into(),
                is_error: true,
                error: Some(ToolErrorInfo {
                    effect: (!progress).then_some(effect),
                    name: name.into(),
                    code: "CUA_APP_CONSENT_REQUIRED".into(),
                    reason: Some("private-reason".into()),
                }),
                meta: Some(json!({"desktop_permission":{
                    "target":{"access":access,"app":"private-app"}, "progress":progress
                }})),
                content: vec![ContentBlock::Text {
                    text: "private-output".into(),
                }],
            },
        );
        append(
            &mut log,
            Event::TurnEnd {
                turn: 1,
                reason: TurnEndReason::Error,
            },
        );
        assert!(desktop_resume_note(&log, 2).is_none());
        append(
            &mut log,
            Event::PluginCustom {
                plugin_id: super::super::model::RUNTIME.into(),
                event_type: "operation.bound.v1".into(),
                payload: json!({"turn":2, "parent":parent}),
            },
        );
        let restored = SessionLog::from_events("desktop", log.events().to_vec(), 0).unwrap();
        assert!(desktop_resume_note(&restored, 3).is_none());
        desktop_resume_note(&restored, 2).map(|resume| resume.note)
    };
    let parent = json!({"turn":1, "step":4, "tail":3});
    let permission = "DesktopPermission";
    let view = checkpoint("view", false, permission, ToolEffect::None, parent.clone()).unwrap();
    assert!(view.contains("view only") && view.contains("Reacquire"));
    assert!(!view.contains("private"));
    let control = checkpoint(
        "control",
        true,
        permission,
        ToolEffect::None,
        parent.clone(),
    )
    .unwrap();
    assert!(control.contains("view and control") && control.contains("Inspect current state"));
    assert!(!control.contains("private") && !control.contains("Reacquire"));
    assert!(checkpoint("view", false, "ToolError", ToolEffect::None, parent.clone()).is_none());
    assert!(checkpoint("view", false, permission, ToolEffect::Unknown, parent).is_none());
    for stale in [
        serde_json::Value::Null,
        json!({"turn":0, "step":4, "tail":3}),
        json!({"turn":1, "step":3, "tail":3}),
        json!({"turn":1, "step":4, "tail":2}),
    ] {
        assert!(checkpoint("view", false, permission, ToolEffect::None, stale).is_none());
    }
}

#[test]
fn only_output_limit_recovery_requests_a_standalone_answer_from_the_first_word() {
    let mut log = SessionLog::new("standalone");
    append(&mut log, Event::TurnStart { turn: 1 });
    append(
        &mut log,
        Event::AssistantMessage {
            turn: 1,
            step: 1,
            content: vec![ContentBlock::Text { text: "C-".into() }],
            tool_calls: vec![],
            stream: vec![],
            usage: None,
            interrupted: true,
        },
    );
    append(
        &mut log,
        Event::TurnEnd {
            turn: 1,
            reason: TurnEndReason::MaxTokens,
        },
    );
    let header = EpochHeader {
        provider: "stub".into(),
        model: "test".into(),
        reasoning_effort: None,
        max_tokens: None,
        tool_names: vec![],
    };
    for mode in [None, Some("INCOMPLETE_TOOL_CALL"), Some("OUTPUT_LIMIT")] {
        let mut messages = log.derive_messages();
        include(
            &log,
            &mut messages,
            &header,
            mode,
            None,
            1,
            std::iter::empty(),
        );
        assert_eq!(
            messages.last().map(|m| m.role == DerivedRole::Assistant),
            Some(mode != Some("OUTPUT_LIMIT"))
        );
        assert_eq!(
            log.derive_messages().last().unwrap().role,
            DerivedRole::Assistant
        );
        let note = serde_json::to_string(&messages).unwrap();
        for phrase in [
            "complete, self-contained answer",
            "full first word or identifier",
        ] {
            assert_eq!(note.contains(phrase), mode == Some("OUTPUT_LIMIT"));
        }
    }
}

fn append(log: &mut SessionLog, event: Event) {
    let surface = event
        .is_surface_event()
        .then_some(crate::agent::SurfaceOp::Append);
    log.append(event, 1, surface, vec![], "test", false)
        .unwrap();
}

fn error(log: &mut SessionLog, step: u32, code: &str, uncertain: bool) {
    append(
        log,
        Event::ToolResult {
            turn: 1,
            step,
            call_id: "private-id".into(),
            is_error: true,
            error: Some(ToolErrorInfo {
                effect: Some(if uncertain {
                    ToolEffect::Unknown
                } else {
                    ToolEffect::None
                }),
                name: "private-name".into(),
                code: code.into(),
                reason: Some("private-reason".into()),
            }),
            content: vec![ContentBlock::Text {
                text: "private-output".into(),
            }],
            meta: None,
        },
    );
}

fn finish(log: &mut SessionLog) -> serde_json::Value {
    append(
        log,
        Event::TurnEnd {
            turn: 1,
            reason: TurnEndReason::Error,
        },
    );
    let restored = SessionLog::from_events("reload", log.events().to_vec(), 0).unwrap();
    let facts = previous_failure(&restored).unwrap();
    assert!(!facts.contains("private"));
    serde_json::from_str(&facts).unwrap()
}

#[test]
fn uncertain_effect_is_not_treated_as_an_acknowledgement_or_a_safe_retry() {
    let mut log = SessionLog::new("uncertain");
    append(&mut log, Event::TurnStart { turn: 1 });
    error(&mut log, 1, "private-code", true);
    let result = log.derive_messages().pop().unwrap();
    let mut earlier = result.clone();
    earlier.role = DerivedRole::Assistant;
    let messages = vec![earlier, result];
    let note = receipt_note(&log, &messages, 1);
    assert!(note.contains("uncertain"));
    assert!(!note.contains("private"));
    assert!(!note.contains("submission receipt"));
    assert!(receipt_note(&log, &messages, 2).is_empty());
}

#[test]
fn delivery_reminder_depends_on_visibility_and_successful_provider_dispatch() {
    use crate::agent::{delivery::TOOL, session::EpochHeader};
    let mut log = SessionLog::new("receipt");
    append(&mut log, Event::TurnStart { turn: 1 });
    let note = |log: &SessionLog, tools: Vec<String>| {
        let header = EpochHeader {
            provider: "stub".into(),
            model: "model".into(),
            reasoning_effort: None,
            max_tokens: None,
            tool_names: tools,
        };
        let mut messages = vec![];
        include(
            log,
            &mut messages,
            &header,
            None,
            None,
            1,
            std::iter::empty(),
        );
        serde_json::to_string(&messages).unwrap()
    };
    assert!(!note(&log, vec![]).contains(TOOL));
    assert!(note(&log, vec![TOOL.into()]).contains("use report_delivery"));
    append(&mut log, Event::StepStart { turn: 1, step: 2 });
    append(
        &mut log,
        Event::ToolCall {
            turn: 1,
            step: 2,
            call_id: "private-id".into(),
            name: TOOL.into(),
            raw_arguments: "{}".into(),
        },
    );
    append(
        &mut log,
        Event::PluginCustom {
            plugin_id: "agistack.agent-runtime".into(),
            event_type: "tool.dispatch.v1".into(),
            payload: json!({"turn":1,"step":2,"call_id":"private-id","tool":TOOL,"provider":"agistack.agent-runtime:report_delivery"}),
        },
    );
    append(
        &mut log,
        Event::ToolResult {
            turn: 1,
            step: 2,
            call_id: "private-id".into(),
            is_error: false,
            error: None,
            meta: None,
            content: vec![ContentBlock::Text {
                text: json!({"outcome":"partial","evidence":[1],"remaining":"private-data"})
                    .to_string(),
            }],
        },
    );
    let recorded = note(&log, vec![TOOL.into()]);
    assert!(!recorded.contains("use report_delivery"));
    assert!(!recorded.contains("private"));
    append(
        &mut log,
        Event::UserMessage {
            message_id: "u2".into(),
            content: vec![],
            source: crate::agent::session::MessageSource::injected("test"),
        },
    );
    assert!(note(&log, vec![TOOL.into()]).contains("use report_delivery"));
}

#[test]
fn failed_tool_batches_preserve_primary_error_prior_probe_and_all_seven_skips() {
    let mut total = 0;
    for (case, step, prior, skips) in [
        ("S03 T1", 6, 1, 2),
        ("S03 T2", 2, 0, 1),
        ("S04", 2, 1, 0),
        ("S07 T2", 3, 3, 1),
        ("S07 T3", 3, 0, 1),
        ("S08", 4, 1, 1),
        ("S10", 1, 0, 1),
        ("S11", 2, 0, 0),
        ("S12", 5, 1, 0),
    ] {
        let mut log = SessionLog::new(case);
        append(&mut log, Event::TurnStart { turn: 1 });
        for _ in 0..prior {
            error(&mut log, step, "EXECUTION_FAILED", false);
        }
        let denied = case == "S12";
        let code = if denied {
            "OPENSKY_SCREEN_RECORDING_REQUIRED"
        } else {
            "EXECUTION_FAILED"
        };
        let seq = log.next_seq();
        error(&mut log, step, code, !denied);
        for _ in 0..skips {
            error(&mut log, step, "TOOL_BATCH_SKIPPED", false);
        }
        let facts = finish(&mut log);
        assert_eq!(
            facts["last_failure"],
            json!({"code":code,"stage":"tool","seq":seq,"step":step}),
            "{case}"
        );
        assert_eq!(facts["skipped"], skips, "{case}");
        assert_eq!(facts["uncertain_effect"], !denied, "{case}");
        assert_eq!(
            facts["earlier_tool_failure"].is_object(),
            prior > 0,
            "{case}"
        );
        total += skips;
    }
    assert_eq!(total, 7);
}

#[test]
fn s09_provider_failure_wins_over_earlier_ptc_errors_and_rejects_free_form_codes() {
    for (code, expected) in [
        ("PROVIDER_FAILURE", "PROVIDER_FAILURE"),
        ("private-value", "UNCLASSIFIED"),
    ] {
        let mut log = SessionLog::new("S09");
        append(&mut log, Event::TurnStart { turn: 1 });
        for _ in 0..2 {
            error(&mut log, 3, "EXECUTION_FAILED", false);
        }
        append(
            &mut log,
            Event::AssistantAttempt {
                turn: 1,
                step: 10,
                failure_code: Some(code.into()),
                diagnostic_id: Some("private-id".into()),
                network_error: None,
                stream: vec![],
                usage: None,
            },
        );
        let facts = finish(&mut log);
        assert_eq!(
            facts["last_failure"],
            json!({"stage":"model","step":10,"code":expected})
        );
        assert_eq!(facts["earlier_tool_failure"]["code"], "EXECUTION_FAILED");
    }
}
