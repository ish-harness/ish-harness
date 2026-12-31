//! What a call that comes back from a host tool, and says no run, is masked with. A program of its own: the
//! tools at work are those of the process.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::jobs::{current_run_masker, with_job_run, with_output_masker, HostCallbackAtWork};
use ish_data_plane::masking::SecretMasker;
use ish_data_plane::redact::Redactor;
use std::sync::Arc;

#[tokio::test]
async fn a_call_without_a_run_is_masked_with_the_secrets_of_the_host_tools_at_work() {
    let shown = || current_run_masker().map(|masker| masker.mask_in_place("alpha-one beta-two"));
    let begin = |secret: &str| {
        let masker = Arc::new(Redactor::from(&SecretMasker::new(vec![secret.to_string()])));
        with_output_masker(Some(masker), async { HostCallbackAtWork::begin() })
    };
    assert_eq!(shown(), None);
    let one = begin("alpha-one").await;
    assert_eq!(shown().unwrap(), "********* beta-two");
    let two = begin("beta-two").await;
    assert_eq!(shown().unwrap(), "********* ********");
    // a run that masks nothing keeps to that, whatever others do
    let of_run = with_job_run(Some("run".into()), async { shown() }).await;
    assert_eq!(of_run, None);
    drop(one);
    assert_eq!(shown().unwrap(), "alpha-one ********");
    drop(two);
    assert_eq!(shown(), None);
    // the tool of a run without a masker adds none
    let _none = HostCallbackAtWork::begin();
    assert_eq!(shown(), None);
}
