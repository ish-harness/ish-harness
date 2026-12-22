//! An error from a pull in the loop over a stream (the pull operation itself fails, not the run) is surfaced once and
//! closes the stream at once, so its result is Rust's `stream_closed`; a stream left open would answer
//! `stream_not_finished`. Rust fails every pull in a child process: `ISH_ABI_FAULT_INJECT` is read once per process.

use ish_harness::errors::Error;
use ish_harness::types::ModelResponse;
use ish_harness::*;

const CHILD: &str = "ISH_TEST_PULL_FAULT_CHILD";

fn agent() -> Agent {
    Agent::new().model_handler(
        |_request: types::HostModelRequest, _chunks: ModelChunks| -> Result<ModelResponse, Error> {
            Ok(ModelResponse::new().content("done"))
        },
    )
}

fn assert_closed_after_one_error(failures: usize, stream: &AgentStream) {
    assert_eq!(failures, 1, "the loop surfaced {failures} errors");
    let error = stream.result().expect_err("the result after a failed pull");
    assert_eq!(error.code(), Some("stream_closed"), "{error}");
}

#[test]
fn an_error_from_a_pull_in_the_loop_closes_the_stream() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "pull_fault_child",
            "--exact",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env(CHILD, "1")
        .env("ISH_ABI_FAULT_INJECT", "agent.stream.advance")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success() && text.contains("test pull_fault_child ... ok"),
        "the child:\n{text}"
    );
}

/// The child's part of `an_error_from_a_pull_in_the_loop_closes_the_stream`.
#[test]
fn pull_fault_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let stream = agent().stream("x").unwrap();
    // At most five items: a loop that keeps pulling after the error would never end.
    let failures = stream.clone().take(5).filter(Result::is_err).count();
    assert_closed_after_one_error(failures, &stream);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let stream = agent().stream_async("x").await.unwrap();
        let failures = futures::StreamExt::count(futures::StreamExt::filter(
            futures::StreamExt::take(stream.clone(), 5),
            |item| std::future::ready(item.is_err()),
        ))
        .await;
        let stream_for_result = stream.clone();
        tokio::task::spawn_blocking(move || {
            assert_closed_after_one_error(failures, &stream_for_result)
        })
        .await
        .unwrap();
    });
}
