use ish_workflows::{decide_step, WorkflowStepDecision};
use serde_json::json;

#[test]
fn test_decide_step_execute() {
    let input = json!({"x": 1});
    let decision = decide_step(None, None, None, &input, false);
    assert_eq!(decision, WorkflowStepDecision::Execute);
}
