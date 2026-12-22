//! A failed handler's error object is kept only while an error of Rust's may still name it: a fleet answers a job handler's failure
//! itself (the job's error) and says so in its answer to the failure report, so the object is dropped then, not kept for the fleet's life.

use crate::errors::{encode_failed, Error};
use crate::{Cancellation, Fleet, FleetOptions, Subagent};
use serde_json::{Map, Value as Json};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// The cause of a handler's failure: alive exactly as long as the error object that carries it.
#[derive(Debug)]
struct Canary(#[allow(dead_code)] Arc<()>);

impl std::fmt::Display for Canary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("boom")
    }
}

impl std::error::Error for Canary {}

#[test]
fn a_failed_handlers_error_is_dropped_once_rust_says_no_error_will_name_it() {
    let raised: Arc<Mutex<Vec<Weak<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let watch = raised.clone();
    let worker = Subagent::new(
        "worker",
        "Fails.",
        move |_: Map<String, Json>, _: Cancellation| -> Result<Json, Error> {
            let alive = Arc::new(());
            watch.lock().unwrap().push(Arc::downgrade(&alive));
            Err(encode_failed(Canary(alive)))
        },
    );
    let fleet = Fleet::new([worker], FleetOptions::new()).unwrap();
    let jobs: Vec<String> = (0..3)
        .map(|number| {
            let launched = fleet.launch("worker", number.to_string()).unwrap();
            launched.job.unwrap().job_id
        })
        .collect();
    fleet.drain().unwrap();
    for job in &jobs {
        assert_eq!(fleet.get(job).unwrap().unwrap().status, "failed");
    }
    assert_eq!(raised.lock().unwrap().len(), 3);
    let kept = || {
        let raised = raised.lock().unwrap();
        raised
            .iter()
            .filter(|error| error.upgrade().is_some())
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while kept() != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(kept(), 0, "the fleet keeps its handlers' errors");
    fleet.close().unwrap();
}
