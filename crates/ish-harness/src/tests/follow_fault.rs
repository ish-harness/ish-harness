//! Rust's answer to what follows an outcome of a stream can itself fail: that is the call's error only when nothing else
//! failed, and a warning beside the error that is on its way, as in every SDK. The failures are made by the fault hook,
//! which is not in an ordinary build: `--features ish-core/abi-mutation-hook -- --ignored`.

use super::pull_fault::UNHEARD;
use crate::runtime::native_call;
use crate::{Agent, ModelChunks};
use serde_json::json;

const PART: &str = "ISH_TEST_FOLLOW_PART";
const NAME: &str = "tests::follow_fault::a_failed_follow_is_raised_only_when_nothing_else_failed";
const FOLLOW: &str = "union.StreamDisposition";

#[test]
#[ignore = "needs the fault hook: --features ish-core/abi-mutation-hook"]
fn a_failed_follow_is_raised_only_when_nothing_else_failed() {
    if let Ok(part) = std::env::var(PART) {
        return follow(&part);
    }
    let pulls = "agent.stream.advance,union.StreamDisposition";
    for (part, faults, warnings) in [
        ("close", FOLLOW, 0),
        ("close-refused", FOLLOW, 1),
        ("pull", pulls, 1),
        ("pull-async", pulls, 1),
        ("end", FOLLOW, 1),
    ] {
        let child = std::process::Command::new(std::env::current_exe().expect("this test"))
            .args(["--exact", NAME, "--ignored", "--nocapture"])
            .env(PART, part)
            .env("ISH_ABI_FAULT_INJECT", faults)
            .output()
            .expect("the child runs");
        let written = String::from_utf8_lossy(&child.stderr).into_owned();
        assert!(child.status.success(), "{part}: {written}");
        assert_eq!(
            written.matches(UNHEARD).count(),
            warnings,
            "{part}: {written}"
        );
    }
}

fn follow(part: &str) {
    let agent = Agent::new()
        .model_handler(|_, _: ModelChunks| Ok(crate::types::ModelResponse::new().content("done")));
    let stream = agent.stream("x").expect("a stream");
    let failure = match part {
        "close" => stream.close().expect_err("the follow's failure"),
        "close-refused" => {
            let id = stream.native_handle().expect("an id");
            native_call("handle.close", &json!({ "handle": id }).to_string()).expect("released");
            stream.close().expect_err("the close of a released stream")
        }
        "pull-async" => tokio::runtime::Runtime::new()
            .expect("a runtime")
            .block_on(futures::StreamExt::next(&mut stream.clone()))
            .expect("an item")
            .expect_err("the pull's failure"),
        _ => stream
            .clone()
            .find_map(Result::err)
            .expect("the loop's failure"),
    };
    let named = match part {
        "close-refused" => "stream_closed",
        "pull" | "pull-async" => "agent.stream.advance",
        _ => FOLLOW,
    };
    assert!(
        failure.to_string().contains(named) || failure.code() == Some(named),
        "{part}: {failure} {:?}",
        failure.code()
    );
    if part == "end" {
        let refused = stream.result().expect_err("the follow of the result");
        assert!(refused.to_string().contains(FOLLOW), "{refused}");
    }
}
