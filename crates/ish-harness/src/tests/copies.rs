//! What a call does not copy, counted as the bytes its thread allocates: a large value crosses once, and only what Rust
//! reads of a request is written for it.

use crate::errors::Error;
use crate::handlers::ToolHandler;
use crate::runtime::Json;
use crate::types::{DataBlobGetResponse, HostModelRequest, ModelResponse};
use crate::{Agent, Cancellation, ModelChunks};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;

struct Counting;

thread_local!(static ALLOCATED: Cell<usize> = const { Cell::new(0) });

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATED.try_with(|total| total.set(total.get() + layout.size()));
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        System.dealloc(pointer, layout)
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

const SIZE: usize = 4 << 20;

/// The bytes this thread allocates in `work`, in multiples of the large value.
fn allocated<T>(work: impl FnOnce() -> T) -> (f64, T) {
    let before = ALLOCATED.with(Cell::get);
    let done = work();
    (
        (ALLOCATED.with(Cell::get) - before) as f64 / SIZE as f64,
        done,
    )
}

#[test]
fn a_typed_answer_is_not_copied_to_be_read() {
    let envelope = serde_json::json!({"ok": true, "data": {"data": "", "text": "x".repeat(SIZE)}});
    let text = envelope.to_string();
    let (copies, data) = allocated(|| crate::runtime::decode_envelope(Some(text)));
    let data = data.expect("the data");
    assert!(copies < 1.5, "the envelope was read with {copies} copies");
    let (copies, typed) = allocated(|| serde_json::from_value::<DataBlobGetResponse>(data));
    assert!(copies < 0.5, "the answer was typed with {copies} copies");
    assert_eq!(typed.expect("typed").text.map(|t| t.len()), Some(SIZE));
}

#[test]
fn a_hook_is_chosen_without_writing_its_arguments() {
    let echo = ToolHandler::blocking(|_, _, _| Ok(Json::Null));
    let route = ToolHandler::selected(
        BTreeMap::from([("save".to_string(), echo)]),
        "hook".to_string(),
        "host_persistence".to_string(),
    );
    let arguments = serde_json::json!({"hook": "save", "value": "x".repeat(SIZE)});
    let cancel = Cancellation::new();
    let (copies, work) = allocated(|| route("save", arguments, &cancel, 0));
    drop(work);
    assert!(copies < 0.5, "choosing the hook made {copies} copies");
}

#[test]
fn opening_a_stream_sends_no_request_of_its_own() {
    let model = |_: HostModelRequest, _: ModelChunks| -> Result<ModelResponse, Error> {
        Ok(ModelResponse::new().content("done"))
    };
    let agent = Agent::new().model_handler(model);
    let prompt = "x".repeat(SIZE);
    let (copies, stream) = allocated(|| agent.stream(prompt));
    let stream = stream.expect("a stream");
    // layering and composing the request cost about forty; a request sent once more to open the stream costs twenty
    assert!(copies < 52.0, "opening the stream made {copies} copies");
    while stream.next().expect("an event").is_some() {}
}
