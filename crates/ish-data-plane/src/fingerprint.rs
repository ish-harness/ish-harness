//! Stable, credential-safe fingerprints for serialized execution configuration.

use serde_json::Value;

/// How the name of a member that holds a credential ends, without `-`, `_` and case. A whole name ends itself.
///
/// Counts of tokens (`max_tokens`, `max_output_tokens`) and words that only start like one (`author`) end differently.
const CREDENTIAL_ENDINGS: [&str; 19] = [
    "key",
    "apikeys",
    "token",
    "accesstokens",
    "refreshtokens",
    "authtokens",
    "apitokens",
    "secret",
    "secrets",
    "password",
    "passwords",
    "passwd",
    "passphrase",
    "authorization",
    "authorizationheader",
    "auth",
    "credential",
    "credentials",
    "credentialsjson",
];

fn is_credential_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace(['-', '_'], "");
    CREDENTIAL_ENDINGS
        .iter()
        .any(|ending| normalized.ends_with(ending))
}

fn strip_credentials(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|key, _| !is_credential_key(key));
            for child in map.values_mut() {
                strip_credentials(child);
            }
        }
        Value::Array(items) => {
            for child in items {
                strip_credentials(child);
            }
        }
        _ => {}
    }
}

/// Hash JSON deterministically after recursively removing credential-shaped fields.
pub fn hash_json_without_credentials(value: &Value) -> String {
    let mut sanitized = value.clone();
    strip_credentials(&mut sanitized);
    crate::crypto::hash_sha256(crate::canonical_json::to_string(&sanitized).as_bytes())
}

/// Create a stable checkpoint fingerprint from a model config or explicit ID.
///
/// `model_config` is required only when `explicit` is absent. Secret fields are
/// removed before hashing so credential rotation does not change checkpoint identity.
pub fn checkpoint_execution_fingerprint(
    model_config: Option<&Value>,
    explicit: Option<&str>,
) -> Result<String, String> {
    let seed = if let Some(explicit) = explicit {
        if explicit.trim().is_empty() || explicit.len() > 4096 {
            return Err(
                "execution_fingerprint must be a non-empty string of at most 4096 bytes".into(),
            );
        }
        serde_json::json!({"explicit": explicit})
    } else {
        let config = model_config
            .filter(|value| value.as_object().is_some_and(|map| !map.is_empty()))
            .ok_or_else(|| {
                "Checkpointing an arbitrary Python model requires an explicit execution_fingerprint"
                    .to_string()
            })?;
        serde_json::json!({"model_config": config})
    };
    Ok(hash_json_without_credentials(&seed))
}

#[cfg(test)]
mod tests {
    use super::{checkpoint_execution_fingerprint, hash_json_without_credentials};
    use serde_json::json;

    #[test]
    fn model_fingerprint_ignores_credentials_but_tracks_model_identity() {
        let first =
            json!({"model": "gpt-5", "api_key": "one", "extra_headers": {"x-api-key": "one"}});
        let rotated =
            json!({"model": "gpt-5", "api_key": "two", "extra_headers": {"x-api-key": "two"}});
        let different = json!({"model": "gpt-5.5", "api_key": "one"});
        assert_eq!(
            checkpoint_execution_fingerprint(Some(&first), None).unwrap(),
            checkpoint_execution_fingerprint(Some(&rotated), None).unwrap()
        );
        assert_ne!(
            checkpoint_execution_fingerprint(Some(&first), None).unwrap(),
            checkpoint_execution_fingerprint(Some(&different), None).unwrap()
        );
    }

    #[test]
    fn settings_that_only_resemble_a_credential_name_count_and_credentials_do_not() {
        let hash = |name: &str, value: &str| {
            hash_json_without_credentials(&json!({"model_config": {"model": "m", name: value}}))
        };
        for name in [
            "max_tokens",
            "max_output_tokens",
            "max_completion_tokens",
            "tokenizer",
            "author",
            "secretary",
            "authority",
        ] {
            assert_ne!(hash(name, "1"), hash(name, "2"), "{name} is a setting");
        }
        for name in [
            "api_key",
            "apiKey",
            "x-api-key",
            "api_keys",
            "access_token",
            "refresh_token",
            "aws_session_token",
            "access_tokens",
            "client_secret",
            "aws_secret_access_key",
            "private_key",
            "authorization",
            "Proxy-Authorization",
            "auth",
            "password",
            "passwd",
            "passphrase",
            "credentials",
            "credentials_json",
        ] {
            assert_eq!(hash(name, "1"), hash(name, "2"), "{name} is a credential");
        }
    }

    #[test]
    fn explicit_fingerprint_validation_and_hashing_are_stable() {
        let first = checkpoint_execution_fingerprint(None, Some("stable-v1")).unwrap();
        assert_eq!(
            first,
            checkpoint_execution_fingerprint(None, Some("stable-v1")).unwrap()
        );
        assert!(checkpoint_execution_fingerprint(None, Some("  ")).is_err());
        assert!(checkpoint_execution_fingerprint(None, Some(&"x".repeat(4097))).is_err());
    }

    #[test]
    fn hash_omits_nested_credential_fields() {
        let left = json!({"options": {"password": "a", "timeout": 3}});
        let right = json!({"options": {"password": "b", "timeout": 3}});
        assert_eq!(
            hash_json_without_credentials(&left),
            hash_json_without_credentials(&right)
        );
    }
}
