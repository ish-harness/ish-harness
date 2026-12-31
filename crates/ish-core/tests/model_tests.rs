#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use serde_json::json;

use ish_core::skills::SkillCatalog;
use ish_models::ModelBackend;
use ish_storage::mailbox::EventBus;

/// The message, waited for no longer than a minute: one that is not delivered fails the test.
async fn soon<T>(message: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(60), message)
        .await
        .expect("no message was delivered")
}

#[tokio::test]
async fn test_event_bus_wildcards_and_dispatch() {
    let bus = EventBus::new();
    let mut rx_wildcard = bus.subscribe("agent.*.event");
    let mut rx_multi = bus.subscribe("system.**");

    bus.publish("agent.coder.event", "payload_coder").unwrap();
    bus.publish("system.deep.nested.alert", "payload_system")
        .unwrap();

    let ev1 = soon(rx_wildcard.recv()).await.unwrap();
    assert_eq!(ev1, "payload_coder");

    let ev2 = soon(rx_multi.recv()).await.unwrap();
    assert_eq!(ev2, "payload_system");
}

#[test]
fn test_skill_catalog_registration_and_listing() {
    let catalog = SkillCatalog::new();
    catalog.register(
        "git_tools",
        "Git version control operations",
        "# Git instructions",
    );
    catalog.register(
        "test_runner",
        "Run pytest or cargo test",
        "# Test instructions",
    );

    assert_eq!(catalog.get("git_tools").unwrap(), "# Git instructions");
    assert_eq!(catalog.list().len(), 2);
}

#[tokio::test]
async fn test_native_provider_rejects_invalid_cost_rates_before_request() {
    let provider = ish_models::ProviderModel::new(
        "openai_chat".into(),
        "fixture".into(),
        "http://127.0.0.1:1/v1".into(),
        "fixture".into(),
        0.0,
    )
    .with_cost_rates(Some(-0.01), Some(1.0));
    let error = provider
        .generate_with_tools(&[], &[])
        .await
        .expect_err("invalid pricing must fail before any request");
    assert!(error.starts_with("CostConfigurationError:"));
}

#[test]
fn test_bm25_index_ranking() {
    use ish_core::search::Bm25Index;

    let idx = Bm25Index::new(1.5, 0.75);
    idx.add_document("Rust microkernel architecture with zero copy data plane");
    idx.add_document("Python wrapper bindings via PyO3 and maturin");
    idx.add_document("Rust cargo workspace unit testing and benchmarks");

    let results = idx.search("Rust microkernel data plane", 2);
    assert!(!results.is_empty());
    assert_eq!(results[0].0, 0);
}

#[test]
fn test_skill_markdown_parser_and_env_fingerprint() {
    use ish_core::search::{
        capture_environment_fingerprint, parse_skill_markdown, verify_environment_integrity,
    };

    let md = "---\nname: code_review\ndescription: Review code changes\nmetadata:\n  author: ish\n---\n# Instructions\nCheck all tests.";
    let (fm, body) = parse_skill_markdown(md);
    assert_eq!(fm.get("name").unwrap().as_str().unwrap(), "code_review");
    assert_eq!(body, "# Instructions\nCheck all tests.");

    let tmp = tempfile::tempdir().unwrap();
    let fpath = tmp.path().join("app.py");
    std::fs::write(&fpath, "print('v1')").unwrap();

    let fp = capture_environment_fingerprint(tmp.path().to_str().unwrap(), 100);
    assert!(fp.contains_key("app.py"));

    let drift0 = verify_environment_integrity(&fp, tmp.path().to_str().unwrap());
    assert!(drift0.is_empty());

    std::fs::write(&fpath, "print('v2')").unwrap();
    let drift1 = verify_environment_integrity(&fp, tmp.path().to_str().unwrap());
    assert!(drift1.contains_key("app.py"));
}

#[test]
fn test_otel_span_projection_and_builder() {
    use ish_core::interceptors::{build_otlp_span_json, project_otel_value};
    use std::collections::HashMap;

    let handle_val = json!("$DATA:abcd1234");
    let projected = project_otel_value(&handle_val, "digest");
    assert_eq!(
        projected.as_str().unwrap(),
        "$DATA:abcd1234 [virtual-plane digest]"
    );

    let redacted = project_otel_value(&handle_val, "none");
    assert_eq!(redacted.as_str().unwrap(), "[REDACTED]");

    let mut attrs = HashMap::new();
    attrs.insert("service.name".to_string(), json!("ish-test"));
    attrs.insert("input.payload".to_string(), json!("$BLOB:998877"));

    let span = build_otlp_span_json(
        "ish-test",
        "digest",
        "tr_12345",
        "span_678",
        None,
        "tool",
        "read_file",
        Some(12.5),
        None,
        attrs,
        1_700_000_000_000_000_000,
    );
    assert_eq!(
        span.get("name").unwrap().as_str().unwrap(),
        "tool:read_file"
    );
    assert_eq!(span.get("traceId").unwrap().as_str().unwrap().len(), 32);
    assert_eq!(span.get("spanId").unwrap().as_str().unwrap().len(), 16);
}

#[test]
fn test_otel_lifecycle_span_and_export_payload_are_rust_owned() {
    use ish_core::ish_invoke_json;
    use serde_json::Value;

    let context = json!({
        "trace_id": "0123456789abcdef0123456789abcdef",
        "entity_type": "model",
        "entity_name": "gpt-test",
        "span_id": "0123456789abcdef",
        "parent_span_id": null,
        "input_payload": [{"role": "user", "content": "private prompt"}],
        "output_payload": {"content": "answer"},
        "error": null,
        "duration_ms": 2.0,
        "metadata": {"prompt_tokens": 7, "completion_tokens": 3}
    });
    let request = json!({
        "service_name": "ish-test",
        "mode": "none",
        "context": context,
        "genai": true,
        "now_ns": 1700000000000000000_u64
    });
    let response: Value = serde_json::from_str(&ish_invoke_json(
        "otel.lifecycle_span",
        &request.to_string(),
    ))
    .unwrap();
    assert_eq!(response["ok"], true);
    let span = &response["data"];
    let attrs: std::collections::HashMap<_, _> = span["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["key"].as_str().unwrap(), &item["value"]))
        .collect();
    assert_eq!(attrs["input.payload"]["stringValue"], "[REDACTED]");
    assert_eq!(attrs["gen_ai.system"]["stringValue"], "[REDACTED]");
    assert_eq!(
        attrs["gen_ai.usage.prompt_tokens"]["stringValue"],
        "[REDACTED]"
    );
    assert_eq!(
        attrs["gen_ai.usage.completion_tokens"]["stringValue"],
        "[REDACTED]"
    );

    let export_request = json!({"service_name":"ish-test", "spans":[span]});
    let export: Value = serde_json::from_str(&ish_invoke_json(
        "otel.export_payload",
        &export_request.to_string(),
    ))
    .unwrap();
    assert_eq!(export["ok"], true);
    assert_eq!(
        export["data"]["resourceSpans"][0]["scopeSpans"][0]["spans"][0],
        *span
    );
    let resource_attributes = export["data"]["resourceSpans"][0]["resource"]["attributes"]
        .as_array()
        .unwrap();
    assert!(resource_attributes.iter().any(|attribute| {
        attribute["key"] == "service.name" && attribute["value"]["stringValue"] == "ish-test"
    }));
}

#[test]
fn test_otel_exporter_presets_are_normalized_in_rust() {
    use ish_core::ish_invoke_json;
    use serde_json::Value;

    let resolve = |request: Value| {
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "otel.resolve_exporter",
            &request.to_string(),
        ))
        .unwrap();
        assert_eq!(response["ok"], true);
        response["data"].clone()
    };

    assert_eq!(
        resolve(json!({})),
        json!({
            "endpoint": "http://localhost:4318/v1/traces",
            "headers": {}
        })
    );
    assert_eq!(
        resolve(json!({
            "preset": "langfuse",
            "langfuse_host": "https://traces.example///",
            "api_key": "public",
            "secret_key": "secret",
            "headers": {"x-custom": "kept"}
        })),
        json!({
            "endpoint": "https://traces.example/api/public/otel/v1/traces",
            "headers": {
                "x-custom": "kept",
                "Authorization": "Basic cHVibGljOnNlY3JldA=="
            }
        })
    );
    assert_eq!(
        resolve(json!({"preset":"langtrace", "api_key":"token"})),
        json!({
            "endpoint": "https://api.langtrace.ai/api/trace",
            "headers": {"x-api-key": "token"}
        })
    );
    assert_eq!(
        resolve(json!({"preset":"phoenix"})),
        json!({
            "endpoint": "http://localhost:6006/v1/traces",
            "headers": {}
        })
    );
    assert_eq!(
        resolve(json!({
            "preset":"langfuse",
            "endpoint":"https://custom.example/otel",
            "langfuse_host":"https://ignored.example",
            "api_key":"public",
            "secret_key":"secret"
        }))["endpoint"],
        "https://custom.example/otel"
    );
}

#[test]
fn test_rust_owned_exporter_handles_buffer_lifecycle_spans() {
    use ish_core::ish_invoke_json;
    use serde_json::Value;
    let invoke = |op: &str, payload: Value| -> Value {
        serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
    };
    let created = invoke(
        "otel.exporter.create",
        json!({
            "service_name":"handle-test","export_to_memory":true,"genai":true
        }),
    );
    assert_eq!(created["ok"], true);
    let handle = created["data"]["handle"].as_str().unwrap();
    let context = json!({
        "trace_id":"0123456789abcdef0123456789abcdef","span_id":"0123456789abcdef",
        "entity_type":"model","entity_name":"mock","duration_ms":1.0,
        "input_payload":null,"output_payload":"done","error":null,"metadata":{}
    });
    assert_eq!(
        invoke(
            "otel.exporter.on_lifecycle",
            json!({"handle":handle,"request":{"event":"before_model","context":context}})
        )["data"]["recorded"],
        false
    );
    assert_eq!(
        invoke(
            "otel.exporter.on_lifecycle",
            json!({"handle":handle,"request":{"event":"after_model","context":context}})
        )["data"]["recorded"],
        true
    );
    let spans = invoke("otel.exporter.spans", json!({"handle":handle}));
    assert_eq!(spans["data"]["spans"].as_array().unwrap().len(), 1);
    assert_eq!(spans["data"]["spans"][0]["name"], "model:mock");
    assert_eq!(
        invoke("handle.close", json!({"handle":handle}))["data"]["closed"],
        true
    );
}

#[test]
fn test_portable_rust_helper_normalizers() {
    use ish_core::ish_invoke_json;
    use serde_json::Value;
    let invoke = |op: &str, payload: Value| -> Value {
        serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
    };
    assert_eq!(
        invoke("sqlite.dsn.parse", json!({"dsn":"sqlite:///tmp/test.db"}))["data"]["path"],
        "/tmp/test.db"
    );
    assert_eq!(
        invoke(
            "statistics.percentiles",
            json!({"values":[4.0,1.0,3.0,2.0]})
        )["data"]["p50"],
        2.0
    );
    let cascade = invoke(
        "model.cascade.normalize",
        json!({"providers":[{"name":"mock"}]}),
    );
    assert_eq!(cascade["data"]["providers"][0]["model"], "mock");
    let provider = invoke(
        "model.provider.normalize",
        json!({"provider":"openai_chat","model":"custom","base_url":"https://host/v1///","api_key":"test","retry_attempts":2,"max_output_tokens":32}),
    );
    assert_eq!(provider["data"]["base_url"], "https://host/v1");
    assert_eq!(provider["data"]["model"], "custom");
    assert_eq!(
        invoke(
            "model.provider.normalize",
            json!({"provider":"openai_chat","max_output_tokens":0})
        )["ok"],
        false
    );
}

#[test]
fn test_model_config_builds_the_agent_model_object() {
    use ish_core::ish_invoke_json;
    use serde_json::Value;
    let invoke = |payload: Value| -> Value {
        serde_json::from_str(&ish_invoke_json("model.config", &payload.to_string())).unwrap()
    };
    // A named provider: the request fields come back as the agent.run model object (`model` becomes `name`).
    assert_eq!(
        invoke(
            json!({"provider":"anthropic","model":"claude-sonnet-4-5","max_output_tokens":256,"api_key":null})
        )["data"]["config"],
        json!({"provider":"anthropic","name":"claude-sonnet-4-5","max_output_tokens":256})
    );
    // openai_compatible is the OpenAI chat wire at the caller's base_url, which it requires.
    assert_eq!(
        invoke(
            json!({"provider":"openai_compatible","model":"llama3","base_url":"http://localhost:11434/v1"})
        )["data"]["config"],
        json!({"provider":"openai_chat","name":"llama3","base_url":"http://localhost:11434/v1"})
    );
    let refused = invoke(json!({"provider":"openai_compatible","model":"llama3"}));
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["code"], "invalid_argument");
    // Without a provider Rust infers one from the model name; there is nothing to infer from without a model.
    assert_eq!(
        invoke(json!({"model":"claude-3-5-haiku"}))["data"]["config"]["provider"],
        "anthropic"
    );
    assert_eq!(
        invoke(json!({"model":"gemini-2.0-flash"}))["data"]["config"]["provider"],
        "gemini"
    );
    assert_eq!(invoke(json!({}))["code"], "invalid_argument");
    // The request schema bounds the fields; no defaults are added.
    assert_eq!(
        invoke(json!({"provider":"gemini","retry_attempts":11}))["code"],
        "invalid_argument"
    );
    assert_eq!(
        invoke(json!({"provider":"openai_chat"}))["data"]["config"],
        json!({"provider":"openai_chat"})
    );
}

#[test]
fn test_w3c_traceparent_parse_and_format() {
    use ish_core::interceptors::{TraceContext, TraceParent};

    let input = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let parsed = TraceParent::parse(input).unwrap();
    assert_eq!(parsed.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
    assert_eq!(parsed.parent_id, "00f067aa0ba902b7");
    assert_eq!(parsed.trace_flags, "01");
    assert_eq!(
        TraceParent::format(&parsed.trace_id, &parsed.parent_id, &parsed.trace_flags).unwrap(),
        input
    );
    assert!(TraceParent::parse("00-00000000000000000000000000000000-00f067aa0ba902b7-01").is_err());
    assert!(TraceParent::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01").is_err());
    assert!(TraceParent::parse("00-4bf92f3577b34da6a3ce929d0e0e473z-00f067aa0ba902b7-01").is_err());
    assert!(TraceParent::parse("01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01").is_err());

    let context = TraceContext::parse(input, Some("vendor=value, tenant@system=state")).unwrap();
    let child = context.child("b7ad6b7169203331").unwrap();
    assert_eq!(child.traceparent.trace_id, parsed.trace_id);
    assert_eq!(child.traceparent.parent_id, "b7ad6b7169203331");
    assert_ne!(child.traceparent.parent_id, parsed.parent_id);
    assert_eq!(
        child.tracestate.as_deref(),
        Some("vendor=value, tenant@system=state")
    );
    assert_eq!(
        child.traceparent_header(),
        "00-4bf92f3577b34da6a3ce929d0e0e4736-b7ad6b7169203331-01"
    );
    assert!(TraceContext::parse(input, Some("vendor=one,vendor=two")).is_err());
    assert!(TraceContext::parse(input, Some("vendor=")).is_err());
    assert!(context.child(&parsed.parent_id).is_err());
}

#[test]
fn test_trace_context_json_abi_operations() {
    use ish_core::ffi::{global_registry, ish_invoke_json};
    use ish_storage::wal::SqliteWalLogger;
    use serde_json::{json, Value};

    let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let parsed: Value = serde_json::from_str(&ish_invoke_json(
        "trace.context.parse",
        &format!(r#"{{"traceparent":"{traceparent}","tracestate":"vendor=value"}}"#),
    ))
    .unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(
        parsed["data"]["traceparent"]["parent_id"],
        "00f067aa0ba902b7"
    );
    assert_eq!(parsed["data"]["tracestate"], "vendor=value");

    let child: Value = serde_json::from_str(&ish_invoke_json(
        "trace.context.child",
        &format!(
            r#"{{"parent":{{"traceparent":"{traceparent}"}},"child_span_id":"b7ad6b7169203331"}}"#
        ),
    ))
    .unwrap();
    assert_eq!(child["ok"], true);
    assert_eq!(
        child["data"]["traceparent"]["trace_id"],
        "4bf92f3577b34da6a3ce929d0e0e4736"
    );
    assert_eq!(
        child["data"]["traceparent"]["parent_id"],
        "b7ad6b7169203331"
    );

    let invalid: Value = serde_json::from_str(&ish_invoke_json(
        "trace.context.parse",
        &format!(r#"{{"traceparent":"{traceparent}","tracestate":"x=a,x=b"}}"#),
    ))
    .unwrap();
    assert_eq!(invalid["ok"], false);

    let run_schema: Value = serde_json::from_str(&ish_invoke_json(
        "abi.validate",
        &json!({
            "operation":"agent.run",
            "payload":{"trace_context":{"traceparent":traceparent,"tracestate":"vendor=value"}}
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(run_schema["data"]["valid"], true);

    let invalid_run: Value = serde_json::from_str(&ish_invoke_json(
        "agent.run",
        &json!({"user_prompt":"must fail before a provider call","trace_context":{"traceparent":"bad"}}).to_string(),
    ))
    .unwrap();
    assert_eq!(invalid_run["ok"], false);
    assert!(invalid_run["error"]
        .as_str()
        .unwrap()
        .contains("Invalid trace context"));

    let handle = format!("trace_parent_{}", uuid::Uuid::new_v4());
    global_registry()
        .persistence
        .insert(handle.clone(), SqliteWalLogger::in_memory().unwrap());
    let logged: Value = serde_json::from_str(&ish_invoke_json(
        "persistence.span.log",
        &json!({
            "handle":handle,"span_id":"0123456789abcdef","trace_id":"fedcba9876543210fedcba9876543210",
            "parent_span_id":"0011223344556677","name":"child","entity_type":"tool"
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(logged["ok"], true);
    let listed: Value = serde_json::from_str(&ish_invoke_json(
        "persistence.span.list",
        &json!({"handle":handle,"trace_id":"fedcba9876543210fedcba9876543210"}).to_string(),
    ))
    .unwrap();
    assert_eq!(
        listed["data"]["spans"][0]["parent_span_id"],
        "0011223344556677"
    );
}

#[test]
fn test_crypto_hardware_and_scalar_backend_dispatch() {
    use ish_core::crypto::{
        active_backend_name, detect_cpu_features, hash_sha256, hash_sha256_with_backend,
    };

    let features = detect_cpu_features();
    let backend = active_backend_name();
    println!(
        "Detected CPU features: {:?}, active backend: {}",
        features, backend
    );

    let test_vectors = [
        (
            b"".as_slice(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            b"abc".as_slice(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq".as_slice(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
    ];

    for (input, expected) in test_vectors {
        // 1. Hardware / active backend
        let (acc_hex, acc_info) = hash_sha256_with_backend(input, None);
        assert_eq!(acc_hex, expected);
        assert_eq!(acc_info.hash_algorithm, "SHA-256");

        // 2. Forced software scalar backend
        let (scalar_hex, scalar_info) = hash_sha256_with_backend(input, Some("software-scalar"));
        assert_eq!(scalar_hex, expected);
        assert_eq!(scalar_info.backend, "software-scalar");

        // 3. Forced aarch64-crypto backend (Sha256 crate)
        let (crate_hex, crate_info) = hash_sha256_with_backend(input, Some("aarch64-crypto"));
        assert_eq!(crate_hex, expected);
        #[cfg(target_arch = "aarch64")]
        assert!(matches!(
            crate_info.backend.as_str(),
            "aarch64-crypto" | "sha2-fallback"
        ));
        #[cfg(not(target_arch = "aarch64"))]
        assert_eq!(crate_info.backend, "sha2-fallback");

        // 4. Apple CommonCrypto backend on macOS
        #[cfg(target_os = "macos")]
        {
            let (apple_hex, apple_info) =
                hash_sha256_with_backend(input, Some("apple-commoncrypto"));
            assert_eq!(apple_hex, expected);
            assert_eq!(apple_info.backend, "apple-commoncrypto");
        }

        // 5. Helper
        assert_eq!(hash_sha256(input), expected);
    }
}

#[tokio::test]
async fn test_topictrie_grammar_dedup_and_batch_ffi() {
    use ish_storage::mailbox::{EventBus, TopicGrammar};

    // 1. Fnmatch default bus with exact, single-level, multi-level wildcards
    let bus_fnmatch = EventBus::with_grammar(TopicGrammar::Fnmatch);
    let mut rx_exact = bus_fnmatch.subscribe("order.checkout.success");
    let mut rx_wildcard = bus_fnmatch.subscribe("order.*.success");
    let mut rx_global = bus_fnmatch.subscribe("*");

    let delivered = bus_fnmatch
        .publish("order.checkout.success", "order_123")
        .unwrap();
    assert_eq!(delivered, 3);
    assert_eq!(soon(rx_exact.recv()).await.unwrap(), "order_123");
    assert_eq!(soon(rx_wildcard.recv()).await.unwrap(), "order_123");
    assert_eq!(soon(rx_global.recv()).await.unwrap(), "order_123");

    // 2. Batched FFI dispatch
    let batch = [
        ("order.item1.success", "payload_1"),
        ("order.item2.success", "payload_2"),
        ("billing.charge", "payload_3"),
    ];
    let batch_delivered = bus_fnmatch.publish_batch(&batch).unwrap();
    // batch[0]: matches wildcard and global (2)
    // batch[1]: matches wildcard and global (2)
    // batch[2]: matches global (1)
    // total = 5
    assert_eq!(batch_delivered, 5);

    // 3. MQTT Grammar Bus
    let bus_mqtt = EventBus::with_grammar(TopicGrammar::Mqtt);
    let mut rx_mqtt_single = bus_mqtt.subscribe("telemetry.+");
    let mut rx_mqtt_multi = bus_mqtt.subscribe("telemetry.#");

    bus_mqtt.publish("telemetry.temp", "24C").unwrap();
    assert_eq!(soon(rx_mqtt_single.recv()).await.unwrap(), "24C");
    assert_eq!(soon(rx_mqtt_multi.recv()).await.unwrap(), "24C");

    bus_mqtt
        .publish("telemetry.pressure.sensor1", "1013hPa")
        .unwrap();
    // Single level (+) doesn't match multi-level; (#) matches multi-level!
    assert!(rx_mqtt_single.try_recv().is_err());
    assert_eq!(soon(rx_mqtt_multi.recv()).await.unwrap(), "1013hPa");
}
