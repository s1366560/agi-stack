use super::*;

#[test]
fn s09_full_legacy_projection_preserves_all_statuses_and_followup_tool_pairs() {
    let mut log = SessionLog::new("s09-followup");
    let mut add = |payload| {
        log.append(
            payload,
            0,
            Some(crate::agent::SurfaceOp::Append),
            vec![],
            "",
            false,
        )
        .unwrap();
    };
    let calls = (0..87)
        .map(|i| ToolCallSpec {
            call_id: format!("s{i}"),
            name: WEB.into(),
            raw_arguments:
                json!({"url":format!("https://example.org/{}",i%82),"max_bytes":65536-i})
                    .to_string(),
        })
        .collect();
    add(Event::AssistantMessage {
        turn: 1,
        step: 1,
        content: vec![],
        tool_calls: calls,
        stream: vec![],
        usage: None,
        interrupted: false,
    });
    for i in 0..87 {
        add(Event::ToolResult {
            turn: 1,
            step: 1,
            call_id: format!("s{i}"),
            is_error: false,
            content: vec![ContentBlock::Text { text: response(i) }],
            error: None,
            meta: None,
        });
    }
    let mut messages = log.derive_messages();
    let original_len = serde_json::to_string(&messages).unwrap().len();
    let header = EpochHeader {
        provider: "stub".into(),
        model: "stub".into(),
        tool_names: vec![],
        max_tokens: None,
        reasoning_effort: None,
    };
    compact(&log, 2, &mut messages, &header);
    assert!(serde_json::to_string(&messages).unwrap().len() < original_len / 10);
    assert_eq!(messages.len(), 88);
    let mut counts = BTreeMap::new();
    for (call, reply) in messages[0].tool_calls.iter().zip(&messages[1..]) {
        assert_eq!(Some(&call.call_id), reply.call_id.as_ref());
        let [ContentBlock::Text { text }] = reply.content.as_slice() else {
            panic!("missing receipt")
        };
        let projected: Value = serde_json::from_str(text).unwrap();
        assert!(projected["excerpt"].as_str().is_some_and(|s| !s.is_empty()));
        let key = (
            projected["status"].as_u64().unwrap(),
            projected["truncated"].as_bool().unwrap(),
        );
        *counts.entry(key).or_insert(0) += 1;
    }
    assert_eq!(
        counts,
        BTreeMap::from([
            ((200, false), 34),
            ((200, true), 43),
            ((403, false), 9),
            ((429, false), 1)
        ])
    );
    assert_eq!(
        serde_json::to_string(&log.derive_messages()).unwrap().len(),
        original_len
    );
}

#[test]
fn repeated_program_records_do_not_duplicate_pages_or_swallow_unrelated_tool_output() {
    let hidden = "unchanged".repeat(800);
    let program = json!({
        "output":"summary from inspected pages",
        "tool_records":[
            {"tool": "web_fetch","arguments":{"url":"https://example.org/fetch"},"output":{"body":"x".repeat(9000),"status":403,"truncated":false}},
            {"tool":"spill_read","arguments":{"spill_id":"web"},"output":{"next_byte": 6000, "text":"y".repeat(6000)}},
            {"tool":"spill_read","arguments":{"spill_id":"other"},"output":{"text":hidden}},
            {"tool":"read","output":{"text":hidden}}
        ]
    });
    let mut messages = vec![];
    for (i, name, block) in [
        (
            1,
            WEB,
            ContentBlock::SpillPreview {
                spill_id: "web".into(),
                preview: "a".repeat(2000),
                total_lines: 1,
                total_bytes: 90000,
            },
        ),
        (
            2,
            "run_code",
            ContentBlock::Text {
                text: program.to_string(),
            },
        ),
    ] {
        messages.push(DerivedModelMessage {
            seq: i * 2,
            role: DerivedRole::Assistant,
            content: vec![],
            tool_calls: vec![ToolCallSpec {
                call_id: "reused".into(),
                name: name.into(),
                raw_arguments: "{}".into(),
            }],
            call_id: None,
            is_error: false,
        });
        messages.push(DerivedModelMessage {
            seq: i * 2 + 1,
            role: DerivedRole::Tool,
            content: vec![block],
            tool_calls: vec![],
            call_id: Some("reused".into()),
            is_error: false,
        });
    }
    let header = EpochHeader {
        provider: "stub".into(),
        model: "stub".into(),
        tool_names: vec![],
        max_tokens: None,
        reasoning_effort: None,
    };
    compact(&SessionLog::new("s"), 2, &mut messages, &header);
    let [ContentBlock::Text { text }] = messages[3].content.as_slice() else {
        panic!("missing records")
    };
    let output: Value = serde_json::from_str(text).unwrap();
    assert_eq!(output["output"], program["output"]);
    let records = &output["tool_records"];
    assert_eq!(records[0]["output"]["status"], 403);
    assert_eq!(records[0]["output"]["truncated"], false);
    assert!(records[0]["output"].to_string().len() < 2000);
    assert_eq!(records[1]["output"]["next_byte"], 6000);
    assert!(records[1]["output"].to_string().len() < 2000);
    assert_eq!(records[2], program["tool_records"][2]);
    assert_eq!(records[3], program["tool_records"][3]);
}
