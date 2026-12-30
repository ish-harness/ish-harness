//! An empty list or map the caller sets reaches Rust, which alone decides what it means; one left unset is not sent.

use crate::types::{AgentRunRequest, SecurityMaskerRegisterCapabilityRequest};
use crate::Agent;
use crate::SecretMasker;

#[test]
fn an_empty_allowlist_is_refused_and_an_unset_one_is_not_sent() {
    let masker = SecretMasker::new(crate::SecretMaskerOptions::default()).expect("a masker");
    for request in [
        SecurityMaskerRegisterCapabilityRequest::new().allowed_targets(Vec::<String>::new()),
        SecurityMaskerRegisterCapabilityRequest::new().allowed_argument_paths(Vec::<String>::new()),
    ] {
        let refused = masker.register_capability_with("guarded-secret-value", request);
        assert_eq!(
            refused.expect_err("refused").code(),
            Some("invalid_argument")
        );
    }
    masker
        .register_capability("guarded-secret-value")
        .expect("unset allows any target");
}

#[test]
fn an_agents_empty_list_reaches_rust_and_overrides_for_its_run() {
    let none = Vec::<String>::new;
    let own = Agent::new().known_secrets(none()).own_request().unwrap();
    assert_eq!(own["known_secrets"], serde_json::json!([]));
    assert!(own.get("expected_artifacts").is_none());

    let agent = Agent::new().known_secrets(["the-agents-secret"]);
    let run = AgentRunRequest::new().known_secrets(none());
    let (merged, _) = agent.request_for(None, &run).unwrap();
    assert_eq!(merged["known_secrets"], serde_json::json!([]));
}
