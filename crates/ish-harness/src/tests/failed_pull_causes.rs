//! A loop's pull that fails closes the stream, asks Rust what follows `iteration_error`, and by that answer keeps what
//! the run's handlers raised. Rust's answer changes nothing the SDK holds, so the question itself is read in the trace of
//! a child of this program.

use crate::errors::encode_failed;
use crate::runtime::native_call;
use crate::{Agent, ModelChunks};
use serde_json::json;
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex, Weak};

const CHILD: &str = "ISH_TEST_FAILED_PULL_CHILD";

/// The times this program asked Rust what follows an outcome of a stream.
fn asked(trace: &Path) -> usize {
    let lines = std::fs::read_to_string(trace).unwrap_or_default();
    lines
        .lines()
        .filter(|line| line.starts_with("StreamDisposition\t"))
        .count()
}

/// The cause of the model handler's failure: alive exactly as long as the error object that carries it.
#[derive(Debug)]
struct Canary {
    _alive: Arc<()>,
}

impl std::fmt::Display for Canary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the model is down")
    }
}

impl std::error::Error for Canary {}

#[test]
fn a_failed_loop_pull_asks_what_follows_and_keeps_the_handlers_error() {
    if std::env::var_os(CHILD).is_some() {
        let trace = std::env::var_os("ISH_ABI_UNION_TRACE_FILE").expect("the parent names it");
        for asynchronous in [false, true] {
            failed_loop_pull(asynchronous, Path::new(&trace));
        }
        return;
    }
    let trace = std::env::temp_dir().join(format!("ish-failed-pull-{}", std::process::id()));
    let child = std::process::Command::new(std::env::current_exe().expect("this test"))
        .args([
            "--exact",
            "tests::failed_pull_causes::a_failed_loop_pull_asks_what_follows_and_keeps_the_handlers_error",
        ])
        .env(CHILD, "1")
        .env("ISH_ABI_UNION_TRACE_FILE", &trace)
        .status()
        .expect("the child runs");
    std::fs::remove_file(&trace).ok();
    assert!(child.success());
}

fn failed_loop_pull(asynchronous: bool, trace: &Path) {
    let (raised, raising) = mpsc::channel::<Weak<()>>();
    let raised = Mutex::new(raised);
    let agent = Agent::new().model_handler(move |_, chunks: ModelChunks| {
        chunks.send("a")?;
        chunks.send("b")?;
        let alive = Arc::new(());
        let _ = raised.lock().unwrap().send(Arc::downgrade(&alive));
        Err(encode_failed(Canary { _alive: alive }))
    });
    let stream = agent.stream("x").unwrap();
    // Every event is taken behind the stream's back, to the end: the first of these pulls starts the run, and by the end
    // the handler has failed and its error is kept. The loop's next pull then names an event that has passed.
    let id = stream.native_handle().unwrap();
    let (mut after, mut taken) = (serde_json::Value::Null, 0);
    loop {
        let request = json!({"stream": id, "after": after}).to_string();
        let answer = native_call("agent.stream.advance", &request).unwrap();
        if answer["event"].is_null() {
            break;
        }
        after = answer["sequence"].clone();
        taken += 1;
    }
    assert!(taken >= 2, "{taken}");
    let error = raising.try_iter().last().expect("the handler ran");
    let before = asked(trace);
    let failed = if asynchronous {
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        runtime.block_on(futures::StreamExt::next(&mut stream.clone()))
    } else {
        Iterator::next(&mut stream.clone())
    };
    let failed = failed.expect("an item");
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(asked(trace) - before, 1, "asynchronous: {asynchronous}");
    assert!(
        error.upgrade().is_some(),
        "the failed pull dropped the run's causes"
    );
}
