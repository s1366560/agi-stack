use super::*;
use agistack_core::agent::tool_pipeline::ToolRiskMetadata;

#[tokio::test]
async fn failed_reads_do_not_look_like_an_empty_session() {
    let goals = GoalService::new();
    let jobs = JobsService::new();
    let goal_state = goals.inner.clone();
    let job_state = jobs.jobs.clone();
    let _ = std::thread::spawn(move || {
        let _goal_lock = goal_state.write().unwrap();
        let _job_lock = job_state.write().unwrap();
        panic!("simulate interrupted state update");
    })
    .join();
    assert!(matches!(
        goals.read_goal("s", "owner").await,
        Err(SessionDocumentError::Unavailable)
    ));
    let tools = OrchestrationTools::new("s", goals, jobs, ScheduleService::new());
    for name in ["jobs_list", "goal_get"] {
        assert!(tools.call(name, "{}").await.is_err());
    }
}

#[test]
fn attention_only_exposes_failed_jobs_in_the_requested_session() {
    let jobs = JobsService::new();
    jobs.register_job("current", "starting");
    let failed = jobs.register_job("current", "private label");
    let other = jobs.register_job("other", "private label");
    for id in [&failed.job_id, &other.job_id] {
        assert!(jobs.settle_job(id, JobStatus::Failed, "private output"));
    }
    let rows = jobs.issues_for_session("current").unwrap();
    assert_eq!(
        serde_json::to_value(rows).unwrap(),
        json!([{
            "session_id":"current","job_id":failed.job_id,"created_at_ms":failed.created_at_ms,"status":"failed"
        }])
    );
    assert!(jobs.settle_job(&failed.job_id, JobStatus::Completed, "done"));
    assert!(jobs.issues_for_session("current").unwrap().is_empty());
}

#[test]
fn orchestration_tools_classify_schedule_create_as_workspace_write() {
    let tools = OrchestrationTools::new(
        "s1",
        GoalService::new(),
        JobsService::new(),
        ScheduleService::new(),
    );
    assert_eq!(
        tools.tool_risk("schedule_create"),
        ToolRiskMetadata::workspace_write()
    );
    assert_eq!(
        tools.tool_risk("schedule_list"),
        ToolRiskMetadata::read_only()
    );
    assert_eq!(
        tools.tool_risk("schedule_cancel"),
        ToolRiskMetadata::safe_control()
    );
    assert_eq!(
        tools.tool_risk("goal_set"),
        ToolRiskMetadata::safe_control()
    );
    assert_eq!(
        tools.tool_risk("unknown_orch"),
        ToolRiskMetadata::fail_closed()
    );
}
