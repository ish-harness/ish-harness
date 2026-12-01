//! Public Rust SDK facade for the Isolated State Harness (`ish-harness`).
//!
//! This crate re-exports the entire [`ish_core`] runtime so applications can
//! depend on `ish-harness` consistently across all language ecosystems.

pub use ish_core::*;

#[cfg(test)]
mod tests {
    use super::GuardrailChecker;

    #[test]
    fn facade_reexports_core_types() {
        let checker = GuardrailChecker::new(vec!["rm -rf".into()], vec![]);
        assert!(checker.check("rm -rf /tmp").is_some());
        assert!(checker.check("ls -la").is_none());
    }
}
