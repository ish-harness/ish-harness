use ish_workflows::decide_step;
use serde_json::json;

fn main() {
    let input = json!({"action": "process_payment"});
    let decision = decide_step(None, None, None, &input, false);
    println!("Step decision: {:?}", decision);
}
