use super::super::{ProgramReceipts, RecordedDispatch};
use super::*;
use agistack_core::agent::{PtcQuota, PtcRequest, PtcRuntimePort};
use agistack_ptc_wasm::WasmtimePtcRuntime;
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Local {
    calls: AtomicUsize,
    dropped: AtomicUsize,
}

struct Pending<'a>(&'a AtomicUsize);
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl PtcToolInvoker for Local {
    async fn invoke_tool(
        &self,
        id: &str,
        tool: &str,
        arguments: Value,
    ) -> CoreResult<PtcToolCallRecord> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if id == "slow" {
            let _active = Pending(&self.dropped);
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
        let output = match tool {
            "web_fetch" => match arguments["source"].as_str() {
                Some("inline") => json!({"body":"{\"id\":42}","status":200,"truncated":false}),
                Some("large") => {
                    json!({"kind":"spill_preview","spill_id":"ref","total_bytes":62941,"preview":"{broken"})
                }
                Some("missing") => json!({"status":403}),
                _ => return Err(CoreError::Tool("WEB_FETCH_FAILED".into())),
            },
            "spill_read" => {
                json!({"text":"private","next_byte":arguments["start_byte"].as_u64().unwrap_or(0)+4096})
            }
            _ => json!("executed"),
        };
        Ok(PtcToolCallRecord {
            call_id: id.into(),
            tool: tool.into(),
            arguments,
            output,
            is_error: false,
            result_preview: "private".into(),
        })
    }
}

fn request(source: &str) -> PtcRequest {
    PtcRequest {
        source: source.into(),
        program_id: "batch".into(),
        allowed_tools: vec!["web_fetch".into(), "spill_read".into()],
        input: Value::Null,
        quota: PtcQuota {
            max_tool_calls: 64,
            ..Default::default()
        },
    }
}

#[tokio::test]
async fn s04_script_distinguishes_spill_missing_inline_and_error_without_parsing_preview() {
    let req = request(
        r#"
        const result = [];
        for (const source of ["inline","missing","large","failure"]) {
            try {
                const page=await tools.web_fetch({source});
                if(page?.spill_id) {
                    const part=await tools.spill_read({spill_id:page.spill_id,start_byte:0,max_bytes:4096,max_lines:100});
                    result.push(part.next_byte);
                } else if (page?.status===200 && typeof page?.body==="string" && !page.truncated) {
                    result.push(JSON.parse(page.body).id);
                } else { result.push("missing"); }
            } catch (_) { result.push("error"); }
        }
        return result;
    "#,
    );
    let out = WasmtimePtcRuntime::new()
        .execute(&req, &Local::default())
        .await
        .unwrap();
    assert_eq!(out.output, json!([42, "missing", 4096, "error"]));
    assert_eq!(out.tool_calls_used, 5);
}

#[tokio::test]
async fn s09_read_batches_return_partial_results_and_resume_at_exact_cursor() {
    for pages in [45, 21] {
        let mut req = request(
            r#"
            const results=[];
            let cursor=input.start;
            for(let i=0;i<input.pages;i++) {
                try {
                    const page=await tools.spill_read({spill_id:"ref",start_byte:cursor,max_bytes:4096,max_lines:100});
                    results.push(cursor);
                    cursor=page.next_byte;
                } catch (_) { break; }
            }
            return {results,cursor};
        "#,
        );
        let local = Local::default();
        let mut remaining = pages;
        let mut cursor = 0;
        while remaining > 0 {
            req.input = json!({"start":cursor,"pages":remaining});
            let log = Default::default();
            let receipts = ProgramReceipts::new(&log, "run", 64);
            let dispatch = RecordedDispatch(&local, receipts.observer());
            let out = WasmtimePtcRuntime::new()
                .execute(&req, &dispatch)
                .await
                .unwrap();
            let done = remaining.min(8);
            assert_eq!(out.output["results"].as_array().unwrap().len(), done);
            assert_eq!(out.output["results"][0], cursor);
            cursor += done * 4096;
            remaining -= done;
            assert_eq!(out.output["cursor"], cursor);
        }
        assert_eq!(local.calls.load(Ordering::SeqCst), pages);
    }
}

#[tokio::test]
async fn s09_hard_fuel_trap_retains_only_numeric_page_progress() {
    let req = request(
        r#"
        await tools.spill_read({spill_id:"private",start_byte:0,max_bytes:4096,max_lines:100});
        while (true) {}
    "#,
    );
    let log = Default::default();
    let receipts = ProgramReceipts::new(&log, "run", 64);
    let local = Local::default();
    let dispatch = RecordedDispatch(&local, receipts.observer());
    let err = WasmtimePtcRuntime::new()
        .execute(&req, &dispatch)
        .await
        .unwrap_err();
    let err = receipts.failure(err).to_string();
    assert!(
        err.contains("PTC_FUEL_EXHAUSTED") && err.contains("\"next_byte\":4096"),
        "{err}"
    );
    assert!(!err.contains("private"));
    assert_eq!(local.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn s11_twenty_second_child_is_cancelled_within_remaining_fifteen_second_budget() {
    let local = Local::default();
    let mut budget = ProgramBudget::new(15_000);
    for _ in 0..18 {
        budget
            .invoke(&local, "first", "write", Value::Null)
            .await
            .unwrap();
    }
    // Advance the modeled start time, leaving only 50 ms of the 14.75 s
    // callback window. The child itself still takes 20 seconds.
    budget.deadline -= Duration::from_millis(14_700);
    let err = budget
        .invoke(&local, "slow", "web_fetch", Value::Null)
        .await
        .unwrap_err();
    let failure = budget.failure(err).to_string();
    assert!(failure.contains("PTC_TIMEOUT") && failure.contains("\"returned\":18"));
    assert!(budget
        .invoke(&local, "late", "write", Value::Null)
        .await
        .is_err());
    assert_eq!(local.calls.load(Ordering::SeqCst), 19);
    assert_eq!(local.dropped.load(Ordering::SeqCst), 1);
}
