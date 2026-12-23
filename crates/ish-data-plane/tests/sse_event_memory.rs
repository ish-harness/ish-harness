//! The event limit bounds what the decoder holds, not only what it counts: a stream of empty
//! `data` lines is refused at the limit with about that much memory in use. Measured with a
//! counting allocator, so this file holds this one test.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use ish_data_plane::sse::{SseDecoder, SseError};

struct Counting;

static IN_USE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let now = IN_USE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        IN_USE.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const LIMIT: usize = 16 * 1024 * 1024;

#[test]
fn about_100_mb_of_empty_data_lines_are_refused_at_the_event_limit() {
    let chunk = b"data:\n".repeat(1024 * 1024);
    let mut decoder = SseDecoder::new(LIMIT).with_max_event_bytes(LIMIT);
    let baseline = IN_USE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let mut sent = 0usize;
    let error = loop {
        assert!(
            sent < 120 * 1024 * 1024,
            "the event limit was never reached"
        );
        match decoder.push(&chunk) {
            Ok(events) => assert!(events.is_empty()),
            Err(error) => break error,
        }
        sent += chunk.len();
    };
    assert_eq!(error, SseError::EventTooLarge(LIMIT));
    // 16 Mi lines of 6 bytes: the limit is reached after about 100 MB.
    assert!(sent > 80 * 1024 * 1024, "refused after only {sent} bytes");
    let held = PEAK.load(Ordering::Relaxed) - baseline;
    // The joined data is at most the limit; a growing `String` briefly holds its old and its
    // new buffer.
    assert!(
        held <= 3 * LIMIT,
        "the decoder held {held} bytes for an event limit of {LIMIT}"
    );
}
