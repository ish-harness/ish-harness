//! A `Cancellation` is backed by a Rust token: its state is read from Rust and the token is released with it.
//! One test only: the live-token count is process-wide, so no other test of this binary may create tokens meanwhile.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::*;

#[test]
fn a_cancellation_owns_a_rust_token_that_it_reads_and_releases() {
    let before = ish_core::ffi::ish_ffi_cancellation_token_live_count();
    let cancel = Cancellation::new();
    assert_eq!(
        ish_core::ffi::ish_ffi_cancellation_token_live_count(),
        before + 1
    );
    let clone = cancel.clone();
    assert!(!cancel.is_cancelled() && !clone.is_cancelled());
    clone.cancel();
    assert!(
        cancel.is_cancelled(),
        "the state is Rust's token, shared by clones"
    );
    cancel.cancel();
    assert!(cancel.is_cancelled());
    drop(cancel);
    assert_eq!(
        ish_core::ffi::ish_ffi_cancellation_token_live_count(),
        before + 1,
        "a clone still holds the token"
    );
    drop(clone);
    assert_eq!(
        ish_core::ffi::ish_ffi_cancellation_token_live_count(),
        before,
        "the last drop releases it"
    );

    // A cancellation that was never cancelled stays so, and waits report Rust's state.
    let idle = Cancellation::new();
    assert!(!idle.wait(Some(0.01)).unwrap());
    idle.cancel();
    assert!(idle.wait(Some(0.01)).unwrap());
}
