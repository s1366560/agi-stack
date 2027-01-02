use super::super::dispatch;
use agistack_opensky_contracts::resource::{WorkflowDraft, WorkflowSelection};
use serde_json::{json, Value};

fn draft(value: Value) -> Result<WorkflowDraft, String> {
    serde_json::from_value(dispatch("opensky.workflow_edit", value).unwrap()).unwrap()
}

#[test]
fn edits_count_unicode_scalars_keep_ids_stable_and_reject_invalid_steps() {
    let text = "日".repeat(80);
    let request =
        json!({"name":text,"nonce":"0011223344556677","lines":["type {{task}}","wait 5"]});
    let created = draft(request).unwrap();
    assert_eq!(created.name.as_ref(), Some(&text));
    let keys = created.keys.unwrap();
    assert_ne!(keys[0], keys[1]);
    let program = created.program.unwrap();
    assert_eq!(program.variables, ["task"]);
    assert_eq!(program.steps[1].duration_ms, Some(5));
    assert!(draft(json!({"name":"日".repeat(81)})).is_err());
    let renamed = draft(json!({"name":"  new name  "})).unwrap();
    assert_eq!(renamed.name.as_deref(), Some("new name"));
    assert!(renamed.keys.is_none());
    assert!(renamed.program.is_none());
    assert!(draft(json!({"steps":[{"action":"wait","duration_ms":15001}]})).is_err());
    assert!(draft(json!({"lines":["pause 1"]})).is_err());
    let structured = draft(json!({"steps":[{"action":"press","text":"enter"}]})).unwrap();
    assert_eq!(structured.program.unwrap().steps[0].raw_line, "press enter");
}

#[test]
fn guest_prefers_explicit_id_and_rejects_duplicate_names() {
    let mut items = vec![
        json!({"id":"alpha","name":"Daily"}),
        json!({"id":"beta","name":" DAILY "}),
        json!({"id":"daily","name":"other"}),
    ];
    let select = |target: &str, items: &[Value]| -> WorkflowSelection {
        let input = json!({"target":target,"items":items});
        serde_json::from_value(dispatch("opensky.workflow_select", input).unwrap()).unwrap()
    };
    assert!(matches!(
        select("Daily", &items),
        WorkflowSelection::Found(2)
    ));
    assert!(matches!(
        select("OTHER", &items),
        WorkflowSelection::Found(2)
    ));
    assert!(matches!(select("gone", &items), WorkflowSelection::Missing));
    items.pop();
    assert!(matches!(
        select("daily", &items),
        WorkflowSelection::Ambiguous(_)
    ));
}

#[test]
fn listing_and_lessons_use_sanitized_metadata() {
    let input = json!({"items":[
        {"name":"Z","id":"z"},{"name":"A","id":"c"},{"name":"A","id":"a"}
    ]});
    assert_eq!(
        dispatch("opensky.workflow_order", input),
        Some(json!([2, 1, 0]))
    );
    let lesson = |name: &str| -> Result<(String, String), String> {
        serde_json::from_value(dispatch("opensky.lesson", json!({"name":name})).unwrap()).unwrap()
    };
    assert_eq!(lesson("  Daily Sync ").unwrap().0, "daily-sync");
    assert!(lesson("...").is_err());
}

#[test]
fn learning_preserves_the_recorded_gesture_or_refuses_to_replay_it() {
    for action in [
        "click",
        "click_control",
        "double_click",
        "right_click",
        "middle_click",
    ] {
        let lines = dispatch(
            "opensky.lesson_steps",
            json!([
                {"kind":"pointer","action":action,"target":"Save"}
            ]),
        )
        .unwrap();
        let expected = format!("{action} Save");
        assert_eq!(lines, json!([expected]));
        let saved = draft(json!({"lines":lines}));
        if matches!(action, "click" | "click_control") {
            let step = saved.unwrap().program.unwrap().steps.remove(0);
            assert_eq!(step.action, "click");
            assert_eq!(step.raw_line, expected);
        } else {
            assert!(
                saved.is_err(),
                "unsupported {action} must never become a single click"
            );
        }
    }
}

#[test]
fn learning_derives_placeholders_and_directions_from_facts_in_the_package() {
    let lines = dispatch(
        "opensky.lesson_steps",
        json!([
            {"kind":"type"},{"kind":"press","chord":"enter"},{"kind":"wait","duration_ms":null},
            {"kind":"scroll","dy":-23},{"kind":"type"},{"kind":"scroll","dy":5},
            {"kind":"open","target":"Calculator"}
        ]),
    )
    .unwrap();
    assert_eq!(
        lines,
        json!([
            "type {{input_1}}",
            "press enter",
            "wait 400",
            "scroll up 23",
            "type {{input_2}}",
            "scroll down 5",
            "open calculator"
        ])
    );
}

#[test]
fn unresolved_pointers_and_nonvertical_scroll_remain_visible_but_cannot_be_saved() {
    for (fact, expected) in [
        (
            json!({"kind":"pointer","action":"click","target":null}),
            "unresolved click",
        ),
        (
            json!({"kind":"pointer","action":"click","target":"A".repeat(97)}),
            "unresolved click",
        ),
        (
            json!({"kind":"pointer","action":"click_control","target":"{{user}}"}),
            "unresolved click_control",
        ),
        (
            json!({"kind":"scroll","dx":-120,"dy":60}),
            "scroll dx -120 dy 60",
        ),
        (
            json!({"kind":"scroll","dx":120,"dy":60}),
            "scroll dx 120 dy 60",
        ),
        (
            json!({"kind":"scroll","dx":120,"dy":0}),
            "scroll dx 120 dy 0",
        ),
    ] {
        let lines = dispatch(
            "opensky.lesson_steps",
            json!([fact,{"kind":"wait","duration_ms":100}]),
        )
        .unwrap();
        assert_eq!(lines, json!([expected, "wait 100"]));
        assert!(draft(json!({"lines":lines})).is_err());
    }
}
