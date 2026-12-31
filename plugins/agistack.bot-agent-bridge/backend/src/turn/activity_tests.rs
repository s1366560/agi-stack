use super::*;

fn ev(seq: u64, kind: &str, data: Value) -> Value {
    json!({"seq":seq,"payload":{"type":kind,"data":data}})
}

#[test]
fn first_query_reads_from_the_start_then_follows_the_cursor() {
    let mut t = Tracker::default();
    let q = t.query("s1", 10_000);
    assert_eq!(q["private"], true);
    assert_eq!(q["wait_ms"], 10_000);
    assert!(q.get("after_seq").is_none());
    t.absorb(&[
        ev(0, "turn_start", json!({"turn":1})),
        ev(3, "step_start", json!({})),
    ]);
    assert_eq!(t.query("s1", 10_000)["after_seq"], 3);
    t.absorb(&[]);
    assert_eq!(t.query("s1", 10_000)["after_seq"], 3);
}

#[test]
fn tool_call_is_ordinary_and_never_forwards_arguments() {
    let mut t = Tracker::default();
    let v = t
        .absorb(&[ev(
            1,
            "tool_call",
            json!({"call_id":"c1","name":"read","raw_arguments":"{\"path\":\"/secret\"}"}),
        )])
        .expect("progress");
    assert_eq!(v["status"], "running");
    assert_eq!(v["text"], "Running read");
    assert!(v.get("progress_code").is_none());
    assert!(!v.to_string().contains("secret"));
}

#[test]
fn tool_result_is_a_milestone_named_by_its_call() {
    let mut t = Tracker::default();
    t.absorb(&[ev(1, "tool_call", json!({"call_id":"c1","name":"read"}))]);
    let v = t
        .absorb(&[ev(
            2,
            "tool_result",
            json!({"call_id":"c1","is_error":false,"content":[{"kind":"text","text":"private body"}]}),
        )])
        .expect("progress");
    assert_eq!(v["text"], "Finished read");
    assert_eq!(v["progress_code"], PROGRESS_PEER_TOOL_FINISHED);
    assert!(!v.to_string().contains("private body"));
    let failed = t
        .absorb(&[ev(
            3,
            "tool_result",
            json!({"call_id":"c9","is_error":true}),
        )])
        .expect("progress");
    assert_eq!(failed["text"], "Failed tool");
    assert_eq!(failed["progress_code"], PROGRESS_PEER_TOOL_FAILED);
    let mixed = t
        .absorb(&[
            ev(4, "tool_result", json!({"call_id":"c1","is_error":true})),
            ev(5, "tool_result", json!({"call_id":"c2","is_error":false})),
        ])
        .unwrap();
    assert_eq!(mixed["progress_code"], PROGRESS_PEER_TOOL_FAILED);
}

#[test]
fn assistant_text_is_clipped_milestone_and_interrupted_text_is_skipped() {
    let mut t = Tracker::default();
    let long = "x".repeat(MESSAGE_CHARS + 20);
    let v = t
        .absorb(&[ev(
            1,
            "assistant_message",
            json!({"content":[{"kind":"text","text":long},{"kind":"image","text":"no"}]}),
        )])
        .expect("progress");
    assert_eq!(v["progress_code"], PROGRESS_PEER_MESSAGE);
    assert_eq!(v["text"].as_str().unwrap().len(), MESSAGE_CHARS + 3);
    assert!(t
        .absorb(&[ev(
            2,
            "assistant_message",
            json!({"interrupted":true,"content":[{"kind":"text","text":"partial"}]}),
        )])
        .is_none());
    assert!(t
        .absorb(&[ev(
            3,
            "assistant_message",
            json!({"content":[],"tool_calls":[{}]})
        )])
        .is_none());
}

#[test]
fn batch_prefers_the_latest_milestone_over_later_ordinary_progress() {
    let mut t = Tracker::default();
    let v = t
        .absorb(&[
            ev(1, "tool_call", json!({"call_id":"a","name":"read"})),
            ev(2, "tool_result", json!({"call_id":"a"})),
            ev(3, "tool_call", json!({"call_id":"b","name":"grep"})),
        ])
        .expect("progress");
    assert_eq!(v["text"], "Finished read");
    assert_eq!(v["progress_code"], PROGRESS_PEER_TOOL_FINISHED);
}

#[test]
fn open_call_names_are_bounded() {
    let mut t = Tracker::default();
    let calls: Vec<Value> = (0..MAX_OPEN_CALLS as u64 + 10)
        .map(|i| {
            ev(
                i,
                "tool_call",
                json!({"call_id":format!("c{i:03}"),"name":"read"}),
            )
        })
        .collect();
    t.absorb(&calls);
    assert_eq!(t.names.len(), MAX_OPEN_CALLS);
}
