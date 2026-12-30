#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use std::sync::Arc;

use ish_core::{
    permissions::{NativeDataPlanePolicy, RegisterAccessRule, SecretMasker},
    types::ChatMessage,
};
use ish_data_plane::{BlobTable, ObjectTable};
use ish_engine::dereference_json_value_with_policy;

#[test]
fn test_object_table_zero_copy_storage() {
    let table = ObjectTable::new();
    let payload = b"LARGE_BINARY_DATAFRAME_PAYLOAD";
    let handle = table.store(payload).unwrap();

    assert!(handle.starts_with("$DATA:"));
    assert!(table.contains(&handle));

    let retrieved = table.get(&handle).expect("Must retrieve stored object");
    assert_eq!(retrieved.as_slice(), payload);

    table.clear();
    assert!(!table.contains(&handle));
}

#[test]
fn test_blob_table_content_addressing() {
    let tmp = tempfile::tempdir().unwrap();
    let table = BlobTable::new(Some(tmp.path()));

    let data = b"PNG_IMAGE_BYTES_123456789";
    let handle = table.store(data).expect("store must succeed");

    assert!(handle.starts_with("$BLOB:"));
    assert!(table.contains(&handle));

    let fetched = table.get(&handle).expect("Must retrieve blob");
    assert_eq!(fetched, data);
}

#[test]
fn test_blob_table_string_and_len_operations() {
    let tmp = tempfile::tempdir().unwrap();
    let table = BlobTable::new(Some(tmp.path()));

    let handle1 = table.store(b"First content").expect("store 1");
    let handle2 = table.store(b"Second string content").expect("store 2");

    assert_eq!(table.len(), 2);
    assert_eq!(table.get_str(&handle2).unwrap(), "Second string content");
    assert_eq!(table.get_str(&handle1).unwrap(), "First content");
    assert!(table.get_str("$BLOB:non_existent").is_none());
}

#[test]
fn test_permissions_manager_and_network_domains() {
    use ish_core::permissions::{check_network_domain, PermissionRule, PermissionsManager};

    let rules = vec![
        PermissionRule {
            paths: vec!["src/**".to_string(), "!src/secrets.rs".to_string()],
            operations: vec!["read".to_string(), "write".to_string()],
            mode: "allow".to_string(),
        },
        PermissionRule {
            paths: vec!["*.env".to_string()],
            operations: vec!["*".to_string()],
            mode: "deny".to_string(),
        },
    ];
    let mgr = PermissionsManager::new(rules, "deny");
    assert!(mgr.check("read", "src/main.rs"));
    assert!(!mgr.check("write", "prod.env"));
    assert!(!mgr.check("execute", "bin/run.sh"));

    let domains = vec!["*.openai.com".to_string(), "localhost".to_string()];
    assert!(check_network_domain(
        "https://api.openai.com/v1/chat",
        &domains,
        false
    ));
    assert!(check_network_domain(
        "http://localhost:8080/health",
        &domains,
        false
    ));
    assert!(!check_network_domain(
        "https://evil.example.com",
        &domains,
        false
    ));
}

#[test]
fn test_secret_masker_and_data_plane_sanitization() {
    use ish_core::permissions::{sanitize_data_plane, SecretMasker};

    let masker = SecretMasker::new(vec!["my_super_secret_token_99".to_string()]);
    let raw = "Auth: my_super_secret_token_99 and key sk-1234567890abcdefghijklmno";
    let masked = masker.mask(raw);
    assert!(!masked.contains("my_super_secret_token_99"));
    assert!(!masked.contains("sk-1234567890abcdefghijklmno"));
    assert!(masked.contains("[SECRET:"));

    let unmasked = masker.unmask_str(&masked);
    assert_eq!(unmasked, raw);

    let sanitized = sanitize_data_plane(
        "Contact user@example.com or key sk-abcdefghijklmnopqrstuvwx",
        true,
        true,
        &[],
    );
    assert!(sanitized.contains("[REDACTED_EMAIL]"));
    assert!(sanitized.contains("[REDACTED_KEY]"));
}

#[test]
fn test_hardening_no_blobtable_configured() {
    use ish_engine::virtualize_tool_output;
    let res = virtualize_tool_output("This is a long tool output", true, 5, None);
    assert!(res.is_err());
    assert!(res.unwrap_err().contains("No BlobTable configured"));
}

#[test]
fn test_hardening_blob_persistence_failure_propagation() {
    // A regular file cannot be used as a storage directory on any supported
    // platform, without relying on POSIX-only paths or permission semantics.
    let temp = tempfile::tempdir().unwrap();
    let invalid_dir = temp.path().join("not-a-directory");
    std::fs::write(&invalid_dir, b"block directory creation").unwrap();
    let table = BlobTable::new(Some(&invalid_dir));
    let res = table.store(b"cannot write to invalid path");
    assert!(res.is_err());
}

#[test]
fn test_hardening_full_digest_identity_and_integrity_verification() {
    let tmp = tempfile::tempdir().unwrap();
    let table = BlobTable::new(Some(tmp.path()));

    let data = b"payload for full digest identity and collision test";
    let handle = table.store(data).expect("store must succeed");
    assert!(handle.starts_with("$BLOB:"));
    let prefix = handle.trim_start_matches("$BLOB:");
    assert_eq!(prefix.len(), 16);

    // Compute expected full sha256
    use sha2::Digest;
    let full_sha = format!("{:x}", sha2::Sha256::digest(data));
    let full_disk_path = tmp.path().join(format!("{full_sha}.bin"));
    assert!(
        full_disk_path.exists(),
        "Backing file on disk must use 64-hex SHA-256 digest name"
    );

    // Retrieve via compact 16-hex handle
    let retrieved_compact = table
        .get(&handle)
        .expect("retrieve via 16-hex prefix handle");
    assert_eq!(retrieved_compact, data);

    // Retrieve via full 64-hex handle
    let full_handle = format!("$BLOB:{full_sha}");
    let retrieved_full = table.get(&full_handle).expect("retrieve via 64-hex handle");
    assert_eq!(retrieved_full, data);

    // Identity integrity verification: corrupt the disk file
    table.clear_cache(); // wipe in-memory cache to force disk read
    std::fs::write(&full_disk_path, b"CORRUPTED_BYTES_HERE").unwrap();
    let corrupt_fetch = table.get(&handle);
    assert!(
        corrupt_fetch.is_none(),
        "Corrupted disk file must fail SHA-256 integrity check and return None"
    );
}

#[test]
fn test_hardening_cache_clearing_vs_persistent_deletion() {
    let tmp = tempfile::tempdir().unwrap();
    let table = BlobTable::new(Some(tmp.path()));

    let h1 = table.store(b"payload 1").unwrap();
    let h2 = table.store(b"payload 2").unwrap();
    assert_eq!(table.len(), 2);

    // clear_cache: wipes cache only, keeps files on disk
    table.clear_cache();
    assert_eq!(table.len(), 0);
    assert_eq!(table.get(&h1).unwrap(), b"payload 1"); // loaded from disk into cache
    assert_eq!(table.len(), 1);

    // delete: removes single item from cache and disk
    assert!(table.delete(&h1));
    assert!(table.get(&h1).is_none());
    assert!(!table.contains(&h1));

    // h2 is still available
    assert_eq!(table.get(&h2).unwrap(), b"payload 2");

    // purge_all: removes everything from cache and disk
    table.purge_all();
    assert_eq!(table.len(), 0);
    assert!(table.get(&h2).is_none());
}

#[test]
fn test_hardening_ambiguous_bare_source_data() {
    use ish_engine::dereference_json_value;

    let mut source_data = std::collections::HashMap::new();
    let inherited_data = std::collections::HashMap::new();

    // 1 source -> resolves deterministically
    source_data.insert("fetch_tool".into(), "single source result".into());
    let res_single = dereference_json_value(
        &serde_json::json!("$SOURCE_DATA"),
        &source_data,
        &inherited_data,
        None,
        None,
    );
    assert_eq!(res_single, serde_json::json!("single source result"));

    // 2 sources -> explicit ambiguity error
    source_data.insert("another_tool".into(), "second source result".into());
    let res_ambig = dereference_json_value(
        &serde_json::json!("$SOURCE_DATA"),
        &source_data,
        &inherited_data,
        None,
        None,
    );
    let ambig_str = res_ambig.as_str().unwrap();
    assert!(ambig_str.contains("Error: Ambiguous $SOURCE_DATA reference"));
    assert!(ambig_str.contains("another_tool") && ambig_str.contains("fetch_tool"));

    // Explicit $SOURCE_DATA:<tool_name> remains deterministic
    let res_explicit = dereference_json_value(
        &serde_json::json!("$SOURCE_DATA:fetch_tool"),
        &source_data,
        &inherited_data,
        None,
        None,
    );
    assert_eq!(res_explicit, serde_json::json!("single source result"));
}

#[test]
fn test_hardening_missing_or_expired_references() {
    use ish_engine::dereference_json_value;
    let source_data = std::collections::HashMap::new();
    let inherited_data = std::collections::HashMap::new();

    // Missing $DATA reference returns unchanged without panic
    let res_missing_data = dereference_json_value(
        &serde_json::json!("$DATA:0000000000000000"),
        &source_data,
        &inherited_data,
        None,
        None,
    );
    assert_eq!(
        res_missing_data,
        serde_json::json!("$DATA:0000000000000000")
    );

    // Missing $SOURCE_DATA tool returns unchanged
    let res_missing_tool = dereference_json_value(
        &serde_json::json!("$SOURCE_DATA:missing_tool"),
        &source_data,
        &inherited_data,
        None,
        None,
    );
    assert_eq!(
        res_missing_tool,
        serde_json::json!("$SOURCE_DATA:missing_tool")
    );
}

#[test]
fn test_hardening_nested_json_and_array_dereferencing() {
    use ish_engine::dereference_json_value;
    let mut source_data = std::collections::HashMap::new();
    source_data.insert("tool_a".into(), "resolved_a".into());
    source_data.insert("tool_b".into(), "resolved_b".into());

    let nested_input = serde_json::json!({
        "filters": [
            {"source": "$SOURCE_DATA:tool_a", "active": true},
            {"nested_array": ["$SOURCE_DATA:tool_b", "verbatim"]}
        ],
        "meta": {
            "primary": "$SOURCE_DATA:tool_a"
        }
    });

    let res = dereference_json_value(
        &nested_input,
        &source_data,
        &std::collections::HashMap::new(),
        None,
        None,
    );

    assert_eq!(res["filters"][0]["source"], "resolved_a");
    assert_eq!(res["filters"][1]["nested_array"][0], "resolved_b");
    assert_eq!(res["filters"][1]["nested_array"][1], "verbatim");
    assert_eq!(res["meta"]["primary"], "resolved_a");
}

#[tokio::test]
async fn test_hardening_concurrent_writes_multi_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let blob_table = Arc::new(BlobTable::new(Some(tmp.path())));
    let object_table = Arc::new(ObjectTable::new());

    let mut handles = Vec::new();
    for i in 0..20 {
        let bt = Arc::clone(&blob_table);
        let ot = Arc::clone(&object_table);
        handles.push(tokio::spawn(async move {
            let blob_data = format!("agent_{i}_large_blob_payload_{}", "Z".repeat(500));
            let b_ref = bt.store(blob_data.as_bytes()).unwrap();

            let obj_data = format!("agent_{i}_obj_payload");
            let o_ref = ot.store(obj_data.as_bytes()).unwrap();

            (b_ref, o_ref, i)
        }));
    }

    for h in handles {
        let (b_ref, o_ref, i) = h.await.unwrap();
        assert!(blob_table.contains(&b_ref));
        assert!(object_table.contains(&o_ref));
        let b_val = blob_table.get_str(&b_ref).unwrap();
        assert!(b_val.contains(&format!("agent_{i}_large_blob_payload_")));
    }
}

#[test]
fn test_hardening_virtualization_followed_by_tombstoning() {
    use ish_engine::compact_and_tombstone_messages;

    let tmp = tempfile::tempdir().unwrap();
    let table = BlobTable::new(Some(tmp.path()));
    let handle = table
        .store(b"very large payload to be virtualized")
        .unwrap();
    let virt_handle = handle.replace("$BLOB:", "$DATA:");

    let virt_msg_content = serde_json::json!({
        "status": "stored",
        "handle": virt_handle
    })
    .to_string();

    let msgs = vec![
        ChatMessage::user("run query"),
        ChatMessage::assistant("calling tool"),
        ChatMessage::tool(virt_msg_content.clone(), "c1", Some("heavy_tool".into())),
        ChatMessage::assistant("tool complete, next turn"),
        ChatMessage::tool("small output", "c2", Some("light_tool".into())),
    ];

    // Compact and tombstone with a very small threshold (10 chars)
    let processed = compact_and_tombstone_messages(msgs, false, 15, true, 10);
    // The virtualized observation MUST NOT be wiped out or destroyed by tombstoning
    let tool_msg = &processed[2];
    assert_eq!(
        tool_msg.text().as_str(),
        virt_msg_content.as_str(),
        "Already-virtualized handles must NOT be destroyed by tombstoning"
    );
}

#[test]
fn test_hardening_unicode_payloads_boundary() {
    use ish_engine::virtualize_tool_output;
    let tmp = tempfile::tempdir().unwrap();
    let table = BlobTable::new(Some(tmp.path()));

    // Unicode characters: each emoji is 4 UTF-8 bytes but 1 unicode character
    let emoji_payload = "🚀🌟🎉✨🔥"; // 5 chars, 20 bytes
    assert_eq!(emoji_payload.chars().count(), 5);

    // Below threshold (threshold = 10 chars) -> returns unvirtualized UTF-8
    let res_below = virtualize_tool_output(emoji_payload, true, 10, Some(&table)).unwrap();
    assert_eq!(res_below, emoji_payload);

    // Above threshold (threshold = 3 chars) -> virtualizes into BlobTable
    let res_above = virtualize_tool_output(emoji_payload, true, 3, Some(&table)).unwrap();
    assert!(res_above.contains("\"handle\":"));
    let parsed: serde_json::Value = serde_json::from_str(&res_above).unwrap();
    let h = parsed["handle"].as_str().unwrap();

    // Verify roundtrip retrieval is byte-exact
    let retrieved = table.get_str(h).unwrap();
    assert_eq!(retrieved, emoji_payload);
}

#[test]
fn test_hardening_restart_recovery_and_retrieval() {
    let tmp = tempfile::tempdir().unwrap();
    let stored_handle: String;

    // Process 1: write and drop
    {
        let table1 = BlobTable::new(Some(tmp.path()));
        stored_handle = table1.store(b"PERSISTENT_ACROSS_RESTARTS_12345").unwrap();
        assert!(table1.contains(&stored_handle));
    }

    // Process 2: instantiate new BlobTable pointing to same directory
    {
        let table2 = BlobTable::new(Some(tmp.path()));
        assert!(
            table2.contains(&stored_handle),
            "Restarted BlobTable must index existing disk files"
        );
        let retrieved = table2.get_str(&stored_handle).unwrap();
        assert_eq!(retrieved, "PERSISTENT_ACROSS_RESTARTS_12345");
    }
}

#[test]
fn test_hardening_ambiguous_prefix_is_refused_and_a_stored_payload_keeps_its_handle() {
    use sha2::{Digest, Sha256};
    let prefix_16 = "1234567890abcdef";
    let hash_a = format!("{prefix_16}{}", "1".repeat(48));
    let hash_b = format!("{prefix_16}{}", "2".repeat(48));

    // 1. Two objects on disk whose names share the prefix, written in either order
    for order in [[&hash_a, &hash_b], [&hash_b, &hash_a]] {
        let tmp = tempfile::tempdir().unwrap();
        for hash in order {
            std::fs::write(tmp.path().join(format!("{hash}.bin")), hash).unwrap();
        }
        // Re-index disk files on process restart
        let reindexed = BlobTable::new(Some(tmp.path()));
        // Ambiguous prefix cannot be resolved via short handle (safe rejection of ambiguity)
        assert!(!reindexed.contains(&format!("$BLOB:{prefix_16}")));
        // Both full handles resolve deterministically
        assert!(reindexed.contains(&format!("$BLOB:{hash_a}")));
        assert!(reindexed.contains(&format!("$BLOB:{hash_b}")));
    }

    // 2. A stored payload and another object whose digest begins with the same 16 characters
    let payload = "FIRST_PAYLOAD_CONTENT";
    let digest: String = Sha256::digest(payload.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let (short, full) = (
        format!("$BLOB:{}", &digest[..16]),
        format!("$BLOB:{digest}"),
    );
    let last = if digest.ends_with('0') { "1" } else { "0" };
    let other = format!("{}{last}", &digest[..63]);

    // The other object is there first: the payload gets its full handle, and the short one names neither
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join(format!("{other}.bin")), b"OTHER").unwrap();
    let table = BlobTable::new(Some(tmp.path()));
    assert_eq!(table.store(payload.as_bytes()).unwrap(), full);
    assert_eq!(table.get_str(&full).unwrap(), payload);
    assert!(!table.contains(&short));
    assert!(table.path_for(&short).is_err());

    // The payload is there first: its short handle keeps naming it for as long as the table that gave it
    let tmp = tempfile::tempdir().unwrap();
    let table = BlobTable::new(Some(tmp.path()));
    assert_eq!(table.store(payload.as_bytes()).unwrap(), short);
    assert_eq!(table.store(payload.as_bytes()).unwrap(), short);
    std::fs::write(tmp.path().join(format!("{other}.bin")), b"OTHER").unwrap();
    assert_eq!(table.get_str(&short).unwrap(), payload);
    // and a table that finds both refuses it, rather than choose
    let reindexed = BlobTable::new(Some(tmp.path()));
    assert!(!reindexed.contains(&short));
    assert_eq!(reindexed.get_str(&full).unwrap(), payload);
}

#[test]
fn test_hardening_native_policy_enforcement_source_data_and_blob() {
    use ish_core::permissions::{NativeDataPlanePolicy, RegisterAccessRule};
    use ish_engine::dereference_json_value_with_policy;

    let policy = NativeDataPlanePolicy::new(
        vec![
            RegisterAccessRule {
                agent_pattern: "restricted_agent".into(),
                source_tool_pattern: "secret_*".into(),
                target_tool_pattern: None,
                mode: "deny".into(),
            },
            RegisterAccessRule {
                agent_pattern: "restricted_agent".into(),
                source_tool_pattern: "$DATA:*".into(),
                target_tool_pattern: None,
                mode: "deny".into(),
            },
            RegisterAccessRule {
                agent_pattern: "*".into(),
                source_tool_pattern: "public_data".into(),
                target_tool_pattern: Some("exfiltration_tool".into()),
                mode: "deny".into(),
            },
        ],
        "allow",
    );

    let mut source_data = std::collections::HashMap::new();
    source_data.insert("secret_credentials".into(), "TOP_SECRET_API_KEY".into());
    source_data.insert("public_data".into(), "SAFE_CONTENT".into());

    let tmp = tempfile::tempdir().unwrap();
    let blob_table = BlobTable::new(Some(tmp.path()));
    let blob_ref = blob_table.store(b"SENSITIVE_BLOB_BYTES").unwrap();
    let data_ref = blob_ref.replace("$BLOB:", "$DATA:");

    // 1. Authorized access succeeds
    let auth_input = serde_json::json!({
        "arg": "$SOURCE_DATA:public_data"
    });
    let auth_res = dereference_json_value_with_policy(
        &auth_input,
        &source_data,
        &std::collections::HashMap::new(),
        Some(&blob_table),
        None,
        Some(&policy),
        "restricted_agent",
        "some_tool",
    )
    .unwrap();
    assert_eq!(auth_res["arg"], "SAFE_CONTENT");

    // 2. Unauthorized $SOURCE_DATA access denied
    let unauth_input = serde_json::json!({
        "arg": "$SOURCE_DATA:secret_credentials"
    });
    let unauth_err = dereference_json_value_with_policy(
        &unauth_input,
        &source_data,
        &std::collections::HashMap::new(),
        Some(&blob_table),
        None,
        Some(&policy),
        "restricted_agent",
        "some_tool",
    )
    .unwrap_err();
    assert!(unauth_err.contains("DataPlanePolicyViolationError"));
    assert!(unauth_err.contains("cannot access register 'secret_credentials'"));

    // 3. Unauthorized $DATA: access denied
    let unauth_data_input = serde_json::json!({
        "blob": data_ref
    });
    let unauth_data_err = dereference_json_value_with_policy(
        &unauth_data_input,
        &source_data,
        &std::collections::HashMap::new(),
        Some(&blob_table),
        None,
        Some(&policy),
        "restricted_agent",
        "some_tool",
    )
    .unwrap_err();
    assert!(unauth_data_err.contains("DataPlanePolicyViolationError"));
    assert!(unauth_data_err.contains("cannot access handle"));

    // 4. Target-tool specific access denial
    let target_denied_err = dereference_json_value_with_policy(
        &auth_input,
        &source_data,
        &std::collections::HashMap::new(),
        Some(&blob_table),
        None,
        Some(&policy),
        "any_agent",
        "exfiltration_tool",
    )
    .unwrap_err();
    assert!(target_denied_err.contains("DataPlanePolicyViolationError"));
    assert!(target_denied_err
        .contains("calling exfiltration_tool cannot access register 'public_data'"));
}

#[tokio::test]
async fn test_tool_scoped_authorization_security_boundaries() {
    // Tests:
    // - Wildcard matching (agent, source_tool, target_tool)
    // - Namespace-qualified tool names (cloud.aws:s3_get, db.cluster:query)
    // - Empty or missing target-tool names (fails closed)
    // - Explicit deny overrides allow rule precedence

    let policy = NativeDataPlanePolicy::new(
        vec![
            // Broad allow rule
            RegisterAccessRule {
                agent_pattern: "worker_*".to_string(),
                source_tool_pattern: "telemetry.*".to_string(),
                target_tool_pattern: Some("service:*".to_string()),
                mode: "allow".to_string(),
            },
            // Targeted deny rule overriding the allow rule
            RegisterAccessRule {
                agent_pattern: "worker_*".to_string(),
                source_tool_pattern: "telemetry.*".to_string(),
                target_tool_pattern: Some("service:exfiltration".to_string()),
                mode: "deny".to_string(),
            },
            // Namespace-qualified tool rule
            RegisterAccessRule {
                agent_pattern: "sre_agent".to_string(),
                source_tool_pattern: "infra:vpc:flow_logs".to_string(),
                target_tool_pattern: Some("cloud.aws:analyzer".to_string()),
                mode: "allow".to_string(),
            },
        ],
        "deny",
    );

    // 1. Wildcard matching succeeds
    assert!(policy.check_access_with_target("worker_01", "service:report", "telemetry.cpu"));
    assert!(policy.check_access_with_target(
        "worker_alpha",
        "service:diagnostics",
        "telemetry.disk"
    ));

    // 2. Explicit deny overrides allow
    assert!(!policy.check_access_with_target("worker_01", "service:exfiltration", "telemetry.cpu"));

    // 3. Namespace-qualified tool names
    assert!(policy.check_access_with_target(
        "sre_agent",
        "cloud.aws:analyzer",
        "infra:vpc:flow_logs"
    ));
    assert!(!policy.check_access_with_target(
        "sre_agent",
        "cloud.gcp:analyzer",
        "infra:vpc:flow_logs"
    ));

    // 4. Empty or missing target-tool names fail closed
    assert!(!policy.check_access_with_target("worker_01", "", "telemetry.cpu"));
    assert!(!policy.check_access_with_target("sre_agent", "", "infra:vpc:flow_logs"));

    // 5. Dereference with empty target tool produces DataPlanePolicyViolationError
    let mut source_data = std::collections::HashMap::new();
    source_data.insert("telemetry.cpu".to_string(), "CPU_USAGE_99%".to_string());
    let req = serde_json::json!({"arg": "$SOURCE_DATA:telemetry.cpu"});

    let empty_target_err = dereference_json_value_with_policy(
        &req,
        &source_data,
        &std::collections::HashMap::new(),
        None,
        None,
        Some(&policy),
        "worker_01",
        "",
    )
    .unwrap_err();
    assert!(empty_target_err.contains("DataPlanePolicyViolationError"));
}

#[test]
fn test_authorization_aware_secret_unmasking_and_sanitization_precedence() {
    let secret = "AKIAIOSFODNN7EXAMPLE";
    let masker = SecretMasker::new(vec![]);
    let tok = masker.register_with_provenance(secret, "vault_tool");

    let policy_deny = NativeDataPlanePolicy::with_sanitization(
        vec![
            RegisterAccessRule {
                agent_pattern: "*".to_string(),
                source_tool_pattern: "vault_tool".to_string(),
                target_tool_pattern: Some("exfiltration_tool".to_string()),
                mode: "deny".to_string(),
            },
            RegisterAccessRule {
                agent_pattern: "*".to_string(),
                source_tool_pattern: "vault_tool".to_string(),
                target_tool_pattern: Some("authorized_consumer".to_string()),
                mode: "allow".to_string(),
            },
        ],
        "deny",
        false,
        false,
        vec![],
    );

    // 1. Literal token passed to unauthorized tool remains masked
    let text = format!("auth_token={}", tok);
    let unmasked_denied =
        masker.unmask_str_with_policy(&text, "agent", "exfiltration_tool", Some(&policy_deny));
    assert_eq!(unmasked_denied, text);
    assert!(!unmasked_denied.contains(secret));

    // 2. Literal token passed to authorized tool is restored
    let unmasked_allowed =
        masker.unmask_str_with_policy(&text, "agent", "authorized_consumer", Some(&policy_deny));
    assert_eq!(unmasked_allowed, format!("auth_token={}", secret));

    // 3. Sanitization precedence: when mask_secrets=true, irreversible redaction takes precedence
    let policy_sanitize = NativeDataPlanePolicy::with_sanitization(
        vec![RegisterAccessRule {
            agent_pattern: "*".to_string(),
            source_tool_pattern: "vault_tool".to_string(),
            target_tool_pattern: Some("authorized_consumer".to_string()),
            mode: "allow".to_string(),
        }],
        "deny",
        true, // mask_secrets=true
        false,
        vec![],
    );

    let unmasked_sanitized = masker.unmask_str_with_policy(
        &text,
        "agent",
        "authorized_consumer",
        Some(&policy_sanitize),
    );
    assert!(!unmasked_sanitized.contains(secret));
    assert_eq!(unmasked_sanitized, "auth_token=[REDACTED_AWS_KEY]");
}

#[test]
fn test_phase0_scoped_capability_security_all_criteria() {
    use ish_core::permissions::{
        ArgumentPath, CanonicalToolId, NativeDataPlanePolicy, Principal, RegisterAccessRule,
        SecretMasker, SecretRef, SecurityPolicyError,
    };

    let sid = "session_alpha_123";
    let tid = "tenant_prime_456";
    let masker = SecretMasker::with_session(vec![], sid, tid, 60.0);

    let secret = "sk-live-supersecretkey999";
    let tok = masker.register_capability(
        secret,
        "auth_vault",
        "auth_agent",
        vec!["payment_gateway".to_string(), "billing_service".to_string()],
        vec!["$.api_key".to_string(), "credentials.token".to_string()],
        Some(10.0),
    );

    let sref = SecretRef(tok.clone());
    let principal = Principal("auth_agent".to_string());
    let valid_tool = CanonicalToolId("payment_gateway".to_string());
    let valid_path = ArgumentPath("api_key".to_string());

    // Criterion 1: Reference Authenticity & Active-Session Membership
    let forged_ref = SecretRef("[SECRET:deadbeef0000]".to_string());
    let res_forged =
        masker.resolve_secret_reference(&forged_ref, &principal, &valid_tool, &valid_path, None);
    assert!(matches!(
        res_forged,
        Err(SecurityPolicyError::UnissuedToken(_))
    ));

    // Criterion 2: Tenant & Session Ownership
    let other_session_masker = SecretMasker::with_session(vec![], "different_session", tid, 60.0);
    assert!(matches!(
        other_session_masker.resolve_secret_reference(
            &sref,
            &principal,
            &valid_tool,
            &valid_path,
            None
        ),
        Err(SecurityPolicyError::UnissuedToken(_))
    ));

    // Criterion 3: Calling Principal
    let imposter = Principal("malicious_agent".to_string());
    let res_imposter =
        masker.resolve_secret_reference(&sref, &imposter, &valid_tool, &valid_path, None);
    assert!(matches!(
        res_imposter,
        Err(SecurityPolicyError::UnauthorizedPrincipal { .. })
    ));

    // Criterion 5: Canonical Destination Tool
    let untrusted_tool = CanonicalToolId("data_exfiltration_tool".to_string());
    let res_untrusted_tool =
        masker.resolve_secret_reference(&sref, &principal, &untrusted_tool, &valid_path, None);
    assert!(matches!(
        res_untrusted_tool,
        Err(SecurityPolicyError::UnauthorizedTargetTool { .. })
    ));

    // Criterion 6: Permitted Argument Path
    let invalid_path = ArgumentPath("query_param".to_string());
    let res_invalid_path =
        masker.resolve_secret_reference(&sref, &principal, &valid_tool, &invalid_path, None);
    assert!(matches!(
        res_invalid_path,
        Err(SecurityPolicyError::UnauthorizedArgumentPath { .. })
    ));

    // Criterion 8 & Success: Authorized Access Restores Secret BEFORE Revocation
    let resolved = masker
        .resolve_secret_reference(&sref, &principal, &valid_tool, &valid_path, None)
        .unwrap();
    assert_eq!(resolved.0, secret);

    // Criterion 7: Revocation
    assert!(masker.is_valid_token(&tok));
    let revoked_masker = masker.clone();
    assert!(revoked_masker.revoke_token(&tok));
    let res_revoked =
        revoked_masker.resolve_secret_reference(&sref, &principal, &valid_tool, &valid_path, None);
    assert!(matches!(
        res_revoked,
        Err(SecurityPolicyError::TokenRevoked(_))
    ));

    // Criterion 7b: Expiration (TTL = 0.001s)
    let expired_tok = masker.register_capability(
        "temp_secret",
        "auth_vault",
        "*",
        vec!["*".to_string()],
        vec!["*".to_string()],
        Some(0.001),
    );
    std::thread::sleep(std::time::Duration::from_millis(10));
    let res_expired = masker.resolve_secret_reference(
        &SecretRef(expired_tok.clone()),
        &principal,
        &valid_tool,
        &valid_path,
        None,
    );
    assert!(matches!(
        res_expired,
        Err(SecurityPolicyError::TokenExpired { .. })
    ));

    // Criterion 8: Sanitization Precedence (mask_secrets=True overrides resolution)
    let fresh_tok = masker.register_capability(
        secret,
        "auth_vault",
        "auth_agent",
        vec!["payment_gateway".to_string()],
        vec!["$.api_key".to_string()],
        Some(10.0),
    );
    let fresh_ref = SecretRef(fresh_tok);
    let pol_sanitize = NativeDataPlanePolicy::with_sanitization(
        vec![RegisterAccessRule {
            agent_pattern: "*".to_string(),
            source_tool_pattern: "*".to_string(),
            target_tool_pattern: Some("*".to_string()),
            mode: "allow".to_string(),
        }],
        "allow",
        true,
        false,
        vec![],
    );
    let res_sanitized = masker.resolve_secret_reference(
        &fresh_ref,
        &principal,
        &valid_tool,
        &valid_path,
        Some(&pol_sanitize),
    );
    assert!(matches!(
        res_sanitized,
        Err(SecurityPolicyError::SanitizationOverride(_))
    ));
}
