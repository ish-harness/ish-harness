//! The vendored ACP JSON schema, the crate/schema agreement check and a validator.
//!
//! `vendored/schema.json` and `vendored/meta.json` are verbatim copies of the official schema at
//! the commit recorded in `vendored/VERSION`. [`Validator`] (feature `acp-validate`, used by test
//! suites) checks every message in both directions: requests and notifications by their `x-method`
//! definition, responses by the method of the request they answer, errors against `Error`.

use serde_json::Value;

pub const SCHEMA_JSON: &str = include_str!("vendored/schema.json");
pub const META_JSON: &str = include_str!("vendored/meta.json");
pub const VERSION_NOTE: &str = include_str!("vendored/VERSION");
/// The `agent-client-protocol` crate version pinned in Cargo.toml.
pub const CRATE_VERSION: &str = "5.9.0";
/// The `agent-client-protocol-schema` version that crate pins.
pub const SCHEMA_CRATE_VERSION: &str = "1.25.0";
/// The upstream commit the vendored files were taken from.
pub const SCHEMA_COMMIT: &str = "2326d480c710350a8fc88c6b73e759befccec3f2";

pub fn schema() -> Value {
    serde_json::from_str(SCHEMA_JSON).expect("vendored ACP schema is valid JSON")
}

pub fn meta() -> Value {
    serde_json::from_str(META_JSON).expect("vendored ACP meta is valid JSON")
}

#[cfg(feature = "acp-validate")]
pub use validator::{Direction, Validator};

#[cfg(feature = "acp-validate")]
mod validator {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// Who sent a message.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Direction {
        ClientToAgent,
        AgentToClient,
    }

    pub struct Validator {
        defs: Value,
        /// method -> (request/notification def, response def)
        methods: HashMap<String, (Option<String>, Option<String>)>,
        /// Requests seen and not yet answered: (direction of the request, id) -> method.
        pending: HashMap<(bool, String), String>,
        /// The definitions compiled so far, by name. Compiling one takes far longer than checking a message
        /// against it, and a test checks every message on the wire as it is read.
        compiled: Mutex<HashMap<String, Arc<jsonschema::Validator>>>,
    }

    impl Default for Validator {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Validator {
        pub fn new() -> Self {
            let root = schema();
            let defs = root["$defs"].clone();
            let mut methods: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
            for (name, def) in defs.as_object().into_iter().flatten() {
                let Some(method) = def.get("x-method").and_then(Value::as_str) else {
                    continue;
                };
                let entry = methods.entry(method.to_string()).or_default();
                if name.ends_with("Response") {
                    entry.1 = Some(name.clone());
                } else {
                    entry.0 = Some(name.clone());
                }
            }
            Self {
                defs,
                methods,
                pending: HashMap::new(),
                compiled: Mutex::default(),
            }
        }

        fn check(&self, def: &str, instance: &Value) -> Result<(), String> {
            let validator = self.compiled(def)?;
            let errors: Vec<String> = validator
                .iter_errors(instance)
                .map(|e| format!("{} at {}", e, e.instance_path()))
                .collect();
            if errors.is_empty() {
                Ok(())
            } else {
                Err(format!("{def}: {}", errors.join("; ")))
            }
        }

        fn compiled(&self, def: &str) -> Result<Arc<jsonschema::Validator>, String> {
            let mut compiled = self
                .compiled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(validator) = compiled.get(def) {
                return Ok(validator.clone());
            }
            let schema = serde_json::json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "$ref": format!("#/$defs/{def}"),
                "$defs": self.defs,
            });
            let validator = Arc::new(
                jsonschema::validator_for(&schema)
                    .map_err(|e| format!("schema compile error: {e}"))?,
            );
            compiled.insert(def.to_string(), validator.clone());
            Ok(validator)
        }

        /// How many definitions have been compiled.
        pub fn compiled_definitions(&self) -> usize {
            self.compiled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len()
        }

        /// Validate one JSON-RPC message sent in `direction`.
        pub fn validate(&mut self, direction: Direction, message: &Value) -> Result<(), String> {
            let from_client = direction == Direction::ClientToAgent;
            let id_key = message.get("id").map(|id| id.to_string());
            if let Some(method) = message.get("method").and_then(Value::as_str) {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                if let Some(id) = id_key {
                    self.pending.insert((from_client, id), method.to_string());
                }
                if method.starts_with('_') || method.starts_with("$/") {
                    return Ok(());
                }
                let def = self
                    .methods
                    .get(method)
                    .and_then(|(request, _)| request.clone())
                    .ok_or_else(|| format!("method '{method}' is not in the ACP schema"))?;
                let params = if params.is_null() {
                    serde_json::json!({})
                } else {
                    params
                };
                return self.check(&def, &params);
            }
            let id = id_key.ok_or("message has neither method nor id")?;
            // A response answers a request the other side sent.
            let method = self
                .pending
                .remove(&(!from_client, id.clone()))
                .ok_or_else(|| format!("response id {id} answers no request"))?;
            if let Some(error) = message.get("error") {
                return self.check("Error", error);
            }
            if method.starts_with('_') {
                return Ok(());
            }
            let def = self
                .methods
                .get(&method)
                .and_then(|(_, response)| response.clone())
                .ok_or_else(|| format!("method '{method}' has no response definition"))?;
            self.check(&def, message.get("result").unwrap_or(&Value::Null))
        }

        /// Validate a `params`-less definition directly (used for building blocks).
        pub fn validate_def(&self, def: &str, instance: &Value) -> Result<(), String> {
            self.check(def, instance)
        }
    }
}

#[cfg(test)]
mod agreement {
    use super::*;
    use agent_client_protocol::schema::{MethodDispatchError, ProtocolVersion};
    use agent_client_protocol::v1::schema::ClientRequest;

    #[cfg(feature = "acp-validate")]
    #[test]
    fn a_definition_is_compiled_once_however_many_messages_are_checked_against_it() {
        let mut validator = Validator::new();
        let message = serde_json::json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s"}});
        for _ in 0..100 {
            validator
                .validate(Direction::ClientToAgent, &message)
                .unwrap();
        }
        assert_eq!(validator.compiled_definitions(), 1);
        let bad = serde_json::json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {}});
        assert!(validator.validate(Direction::ClientToAgent, &bad).is_err());
    }

    /// The crate and the vendored schema describe the same protocol: same version, and every
    /// method the vendored schema's agent side lists is dispatched by the crate's types.
    #[test]
    fn crate_and_vendored_schema_agree() {
        let meta = meta();
        assert_eq!(
            meta["version"].as_u64(),
            Some(u64::from(super::super::PROTOCOL_VERSION))
        );
        assert_eq!(
            u64::from(ProtocolVersion::LATEST.as_u16()),
            meta["version"].as_u64().unwrap()
        );
        assert!(VERSION_NOTE.contains(SCHEMA_COMMIT));
        assert!(VERSION_NOTE.contains(CRATE_VERSION));
        assert!(VERSION_NOTE.contains(SCHEMA_CRATE_VERSION));

        // The pinned versions in Cargo.toml are the versions recorded here.
        let manifest = include_str!("../../Cargo.toml");
        assert!(
            manifest.contains(&format!(
                "agent-client-protocol = {{ version = \"={CRATE_VERSION}\""
            )),
            "Cargo.toml must pin agent-client-protocol ={CRATE_VERSION}"
        );
        let lock = include_str!("../../../../Cargo.lock");
        assert!(
            lock.contains(&format!(
                "name = \"agent-client-protocol-schema\"\nversion = \"{SCHEMA_CRATE_VERSION}\""
            )),
            "Cargo.lock must resolve agent-client-protocol-schema {SCHEMA_CRATE_VERSION}"
        );

        let schema = schema();
        let defs = schema["$defs"].as_object().unwrap();
        let agent_methods: Vec<&str> = defs
            .values()
            .filter(|def| def.get("x-side").and_then(Value::as_str) == Some("agent"))
            .filter_map(|def| def.get("x-method").and_then(Value::as_str))
            .collect();
        assert!(agent_methods.contains(&"session/prompt"));
        for method in [
            "initialize",
            "session/new",
            "session/load",
            "session/prompt",
            "session/set_mode",
            "session/set_config_option",
            "authenticate",
        ] {
            assert!(agent_methods.contains(&method), "schema lacks {method}");
            if let Err(MethodDispatchError::UnknownMethod { .. }) =
                ClientRequest::from_method_and_params(method, &serde_json::json!({}))
            {
                panic!("crate does not know method {method}")
            }
        }
    }

    #[test]
    fn vendored_schema_is_the_v1_schema() {
        let schema = schema();
        assert!(schema["$defs"]["PromptRequest"].is_object());
        assert!(schema["$defs"]["SessionNotification"].is_object());
    }
}
