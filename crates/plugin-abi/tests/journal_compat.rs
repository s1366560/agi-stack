use agistack_plugin_abi::{AbiJournalAppendBatch, AbiJournalAppendResult, AbiJournalLoad};
use serde_json::json;

#[test]
fn channel_compare_is_opt_in_for_both_sides() {
    let head: AbiJournalLoad =
        serde_json::from_value(json!({"revision": 7, "body": "{}"})).unwrap();
    assert!(!head.channel_compare);
    let request: AbiJournalAppendBatch = serde_json::from_value(json!({
        "expected_revision": head.revision, "body": head.body
    }))
    .unwrap();
    let legacy = serde_json::to_value(&request).unwrap();
    assert!(legacy.get("expected_channel_seq").is_none());
    let old_result = json!({"committed":true});
    let result: AbiJournalAppendResult = serde_json::from_value(old_result.clone()).unwrap();
    assert_eq!(result.committed_revision, None);
    assert_eq!(serde_json::to_value(result).unwrap(), old_result);

    let new_request = AbiJournalAppendBatch {
        expected_channel_seq: Some(0),
        ..request
    };
    assert_eq!(
        serde_json::to_value(new_request).unwrap()["expected_channel_seq"],
        0
    );
}
