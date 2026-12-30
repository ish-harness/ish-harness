//! A typed value given to a setter of any JSON. A test binary of its own: `wire_request` must be the first to call
//! the core in its process.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::types::ModelConfig;
use ish_harness::*;

#[test]
fn a_typed_value_is_given_to_a_setter_of_any_json_as_it_is() {
    let config = || ModelConfig::new().name("gpt-5").timeout(180.0);
    let given = config();
    let _ = Agent::new().model_config(&given).model_config(given);
    // one that cannot be written fails the call that sends it: nothing stands in for it
    let mut refused = config();
    refused.extra_body =
        Some((0..300).fold(serde_json::json!(1), |value, _| serde_json::json!([value])));
    let error = Agent::new().model_config(refused).validate().unwrap_err();
    assert_eq!(error.code(), Some("encode_failed"), "{error}");
}
