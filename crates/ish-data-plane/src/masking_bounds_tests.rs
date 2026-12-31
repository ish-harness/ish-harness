//! How long a placeholder works, and how much a masker keeps and hashes.

use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

/// A masker whose time the test turns.
fn clocked(mut masker: SecretMasker) -> (SecretMasker, Arc<AtomicU64>) {
    let now = Arc::new(AtomicU64::new(current_timestamp_secs() as u64 + 1));
    let shown = now.clone();
    masker.clock = Arc::new(move || shown.load(Ordering::SeqCst) as f64);
    (masker, now)
}

fn resolve(masker: &SecretMasker, token: &str) -> Result<SecretValue, SecurityPolicyError> {
    masker.resolve_secret_reference(
        &SecretRef(token.to_string()),
        &Principal("agent".into()),
        &CanonicalToolId("tool".into()),
        &ArgumentPath("key".into()),
        None,
    )
}

#[test]
fn a_placeholder_expires_only_when_it_was_given_a_time() {
    let (masker, now) = clocked(SecretMasker::new(Vec::new()));
    let token = masker.register("a-long-lived-secret");
    let found = masker.mask(r#"password="found-by-its-form""#);
    now.fetch_add(365 * 86_400, Ordering::SeqCst);
    assert!(masker.is_valid_token(&token));
    assert!(resolve(&masker, &token).is_ok());
    assert_eq!(masker.mask(r#"password="found-by-its-form""#), found);
}

#[test]
fn an_expired_placeholder_is_replaced_and_never_written() {
    let (masker, now) = clocked(SecretMasker::new(Vec::new()));
    let register = || {
        let everywhere = vec!["*".to_string()];
        let ttl = Some(60.0);
        masker.register_capability(
            "a-short-lived-secret",
            "vault",
            "*",
            everywhere.clone(),
            everywhere,
            ttl,
        )
    };
    let old = register();
    assert_eq!(masker.mask("a-short-lived-secret"), old);
    now.fetch_add(61, Ordering::SeqCst);
    assert!(matches!(
        resolve(&masker, &old),
        Err(SecurityPolicyError::TokenExpired { .. })
    ));
    // hidden, and no other placeholder is made for it: that one would be for every tool
    assert_eq!(masker.mask("is a-short-lived-secret"), "is [redacted]");
    let new = register();
    assert_ne!(new, old);
    assert!(resolve(&masker, &new).is_ok());
    assert_eq!(masker.mask("a-short-lived-secret"), new);
    assert!(masker.revoke_token(&new));
    assert_eq!(masker.mask("a-short-lived-secret"), "[redacted]");
}

#[test]
fn a_resume_hashes_each_secret_once() {
    let secrets: Vec<String> = (0..6).map(|at| format!("secret-number-{at}")).collect();
    let paused = SecretMasker::new(secrets.clone());
    let written = serde_json::json!(paused.mask(&secrets.join(" ")));
    let one = paused.verifiers_for(&written, &BTreeMap::new()).unwrap();
    let stored: BTreeMap<String, Vec<SecretVerifiers>> = secret_tokens_in(&written)
        .into_iter()
        .map(|token| (token, vec![one.clone()]))
        .collect();
    let resumed = SecretMasker::new(secrets);
    let before = HASHES.with(std::cell::Cell::get);
    let (_, own) = resumed.take_over(&written, &stored).unwrap();
    assert_eq!(own.len(), 6);
    assert_eq!(HASHES.with(std::cell::Cell::get) - before, 6);
}

#[test]
fn the_oldest_found_values_are_forgotten_and_no_other() {
    let mut masker = SecretMasker::new(vec!["registered-secret-value".into()]);
    masker.max_found = 16;
    let shown = |at: usize| format!("sk-{at:032}");
    let first = masker.mask(&shown(0));
    let paused = masker.mask(&shown(1));
    let pause = serde_json::json!(paused);
    assert!(masker.verifiers_for(&pause, &BTreeMap::new()).is_some());
    let named = masker.mask(&shown(2));
    assert_eq!(masker.register(&shown(2)), named);
    for at in 3..200 {
        masker.mask(&shown(at));
    }
    assert!(masker.known_secrets().len() < 24);
    assert!(!masker.has_token(&first));
    for kept in [&paused, &named] {
        assert!(masker.has_token(kept), "{kept}");
    }
    assert!(masker
        .known_secrets()
        .contains(&"registered-secret-value".into()));
    // the ones of one text stay until it is masked, however many it shows
    let many: String = (1000..1100).map(|at| shown(at) + " ").collect();
    assert!(!masker.mask(&many).contains("sk-"));
}

#[test]
fn a_longer_tag_is_given_when_the_short_ones_are_taken() {
    let short = "[SECRET:000000]".len();
    let token = free_token(|token| token.len() == short);
    assert_eq!(token.len(), short + 2);
    let token = secret_token_re().find(&token).unwrap().as_str().len();
    assert_eq!(token, short + 2);
}
