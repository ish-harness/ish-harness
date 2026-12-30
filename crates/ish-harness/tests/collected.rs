//! Every object that serves host functions lets them go when it is dropped without being closed: an owned handle is released and Rust's
//! closed notice arrives; a run's functions end with the run.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::errors::Error;
use ish_harness::types::ModelResponse;
use ish_harness::*;
use serde_json::{Map, Value};
use std::sync::{Arc, Weak};
use std::time::Duration;

type Marker = Arc<()>;

/// Makes the object, whose functions hold a marker, drops it and waits for the functions to be let go.
fn collected(name: &str, open: impl FnOnce(Marker)) {
    let marker = Marker::default();
    let held: Weak<()> = Arc::downgrade(&marker);
    open(marker);
    for _ in 0..500 {
        if held.upgrade().is_none() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("{name} was never collected");
}

/// A function of a tool that holds the marker.
fn answer(
    marker: &Marker,
) -> impl Fn(Map<String, Value>, Cancellation) -> Result<Value, Error> + Send + Sync + 'static {
    let marker = marker.clone();
    move |_, _| {
        let _ = &marker;
        Ok(Value::Null)
    }
}

/// An agent whose tool and callbacks hold the marker.
fn holding(marker: Marker) -> Agent {
    let tool = Tool::new("run", "Runs.", "text: string", answer(&marker));
    let seen = marker.clone();
    Agent::new()
        .tools([&tool])
        .model_handler(move |_, _| {
            let _ = &marker;
            Ok(ModelResponse::new().content("done"))
        })
        .on_event(move |_| {
            let _ = &seen;
            Ok(())
        })
}

#[test]
fn an_object_serving_host_functions_that_nobody_closes_is_collected() {
    collected("Persistence", |marker| {
        let kept = marker.clone();
        let options = PersistenceOptions::new()
            .storage(move |_| {
                let _ = &marker;
                Ok(Value::Null)
            })
            .storage_close(move || {
                let _ = &kept;
                Ok(())
            });
        Persistence::new(options).unwrap();
    });
    collected("SandboxBackend", |marker| {
        let (run, up, down, end) = (marker.clone(), marker.clone(), marker.clone(), marker);
        let options = SandboxBackendOptions::new()
            .execute(move |_| {
                let _ = &run;
                Ok(Default::default())
            })
            .upload_files(move |_| {
                let _ = &up;
                Ok(Vec::new())
            })
            .download_files(move |_| {
                let _ = &down;
                Ok(Vec::new())
            })
            .close(move |_| {
                let _ = &end;
                Ok(())
            });
        SandboxBackend::new(options).unwrap();
    });
    collected("Fleet", |marker| {
        let worker = Subagent::new("worker", "Works.", answer(&marker));
        Fleet::new([worker], FleetOptions::new()).unwrap();
    });
    collected("HttpServer", |marker| {
        let tool = Tool::new("run", "Runs.", "text: string", answer(&marker));
        HttpServer::new([tool], HttpServerOptionsInit::new().port(0)).unwrap();
    });
    collected("Graph", |marker| {
        let graph = Graph::new(GraphOptions::new()).unwrap();
        graph.add_node("work", answer(&marker)).unwrap();
    });
    collected("Agent", |marker| {
        holding(marker).run("x").unwrap();
    });
    collected("AgentStream", |marker| {
        drop(holding(marker).stream("x").unwrap())
    });
    collected("AgentSession", |marker| {
        drop(holding(marker).start_session().unwrap())
    });
}
