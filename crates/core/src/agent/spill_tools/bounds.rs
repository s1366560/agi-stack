use super::*;
use std::sync::Arc;

struct Local;
#[async_trait]
impl SpillReadAuthority for Local {
    async fn permits(&self, _: &str, _: &str) -> CoreResult<bool> {
        Ok(true)
    }
}
#[async_trait]
impl SpillStorePort for Local {
    async fn save(&self, _: &str, _: &str, _: &str) -> CoreResult<()> {
        unreachable!()
    }
    async fn load(&self, _: &str, _: &str) -> CoreResult<Option<Arc<str>>> {
        Ok(Some("文".repeat(33).into()))
    }
}
#[test]
fn s06_match_limit_is_actionable_and_cursor_never_skips_a_match() {
    let mut session = SessionLog::new("s06");
    session
        .append(
            SessionEventPayload::ToolResult {
                turn: 1,
                step: 1,
                call_id: "source".into(),
                is_error: false,
                error: None,
                meta: None,
                content: vec![ContentBlock::SpillPreview {
                    spill_id: "spill-source".into(),
                    preview: String::new(),
                    total_lines: 1,
                    total_bytes: 99,
                }],
            },
            0,
            Some(SurfaceOp::Append),
            vec![],
            "",
            false,
        )
        .unwrap();
    let tools = SessionSpillTools::for_authorized_session(&session, &Local, &Local);
    let page =
        |count: u64, start: u64| {
            futures::executor::block_on(tools.call(GREP,&json!({
          "spill_id":"spill-source","pattern":"文","max_matches":count,"start_byte":start
        }).to_string())).map(|text| serde_json::from_str::<Value>(&text).unwrap())
        };
    for n in [0, 33, 40] {
        let err = page(n, 0).unwrap_err().to_string();
        assert!(err.contains("max_matches") && err.contains("1..=32") && err.contains("next_byte"));
    }
    let first = page(32, 0).unwrap();
    assert_eq!(first["matches"].as_array().unwrap().len(), 32);
    let next = first["next_byte"].as_u64().unwrap();
    assert_eq!(next, 96);
    let last = page(1, next).unwrap();
    assert_eq!(last["matches"][0]["byte_offset"], 96);
    assert!(last["next_byte"].is_null());
}
