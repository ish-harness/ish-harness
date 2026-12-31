//! Unit cases for the job supervisor's own functions: its source compiled as a module of this test, so the
//! `#[cfg(test)]` cases in it run (the shipped supervisor is built without them).

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[allow(dead_code, unused_imports, clippy::all)]
#[rustfmt::skip]
#[path = "../supervisor/main.rs"]
mod supervisor;
