use agistack_evals_contracts::{EvalCaseDto, EvalCredentialDto, EvalRunStatusDto};
use serde_json::json;

#[test]
fn removal_requires_explicit_null() {
    assert!(serde_json::from_value::<EvalCredentialDto>(json!({"provider":"deepseek"})).is_err());
    let request: EvalCredentialDto =
        serde_json::from_value(json!({"provider":"deepseek", "api_key": null})).unwrap();
    assert!(request.api_key.is_none());
}

#[test]
fn declared_checks_and_status_round_trip() {
    let case = json!({"id":"extract", "prompt":"Read the file", "files":{"file.txt":"42"},
        "expected_files":{}, "expected_text":null, "expected_json":{"answer":42},
        "required_reads":["file.txt"], "forbid_writes":true});
    let dto: EvalCaseDto = serde_json::from_value(case.clone()).unwrap();
    assert_eq!(serde_json::to_value(dto).unwrap(), case);
    assert_eq!(
        serde_json::to_value(EvalRunStatusDto::InfrastructureError).unwrap(),
        "infrastructure_error"
    );
}
