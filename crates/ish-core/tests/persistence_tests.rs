#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use serde_json::json;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ish_core::{barrier::ArtifactBarrierConfig, memory::MemoryStore, types::ModelResponse};
use ish_engine::{CoreRunner, RunnerConfig};
use ish_models::MockModel;
use ish_storage::wal::SqliteWalLogger;

#[tokio::test]
async fn core_runner_persists_trace_and_model_spans_to_rust_logger() {
    let logger = SqliteWalLogger::in_memory().unwrap();
    let model = Arc::new(MockModel::new(vec![ModelResponse {
        content: Some("completed".into()),
        tool_calls: vec![],
        prompt_tokens: 3,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 2,
        reasoning_tokens: 0,
        total_tokens: 5,
        latency_ms: 0.0,
        provider: Some("fixture".into()),
        model: Some("fixture-model".into()),
        estimated_cost_usd: Some(0.0),
        cost_rate_provenance: None,
    }]));
    let config = RunnerConfig {
        agent_name: "trace-fixture".into(),
        wal_logger: Some(logger.clone()),
        ..Default::default()
    };
    let runner =
        CoreRunner::with_config(model, vec![], 2, ArtifactBarrierConfig::default(), config);

    let result = runner
        .run("tr_core_trace".into(), None, "record this run".into())
        .await
        .unwrap();

    let traces = logger.list_traces(10).unwrap();
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].0, "tr_core_trace");
    assert_eq!(traces[0].1, "trace-fixture");
    assert_eq!(traces[0].2, "completed");

    let spans = logger.list_spans(&result.trace_id).unwrap();
    assert_eq!(spans.len(), 2, "agent run and model spans are persisted");
    let model_span = spans.iter().find(|span| span.3 == "model").unwrap();
    assert_eq!(model_span.2.as_deref(), Some("model_generate"));
    let output: serde_json::Value = serde_json::from_str(model_span.4.as_deref().unwrap()).unwrap();
    assert_eq!(output["usage"]["prompt_tokens"], 3);
    assert_eq!(output["usage"]["provider"], "fixture");
}

#[test]
fn memory_logger_does_not_reject_durable_writes_at_ring_capacity() {
    use ish_storage::wal::{OverflowPolicy, SqliteWalLogger};

    let logger = SqliteWalLogger::in_memory_with_capacity(2, OverflowPolicy::Reject).unwrap();
    for index in 0..5 {
        logger
            .save_session_message(
                "memory-capacity",
                "user",
                &[ish_core::types::MessagePart::text(format!(
                    "message-{index}"
                ))],
                None,
                None,
                None,
                index as f64,
            )
            .unwrap();
    }

    let messages = logger.get_session_messages("memory-capacity").unwrap();
    assert_eq!(messages.len(), 5);
    assert_eq!(
        messages[0].1,
        [ish_core::types::MessagePart::text("message-0")]
    );
    assert_eq!(
        messages[4].1,
        [ish_core::types::MessagePart::text("message-4")]
    );

    let (head, durable_seq, buffered, capacity) = logger.ring_buffer_stats();
    assert_eq!(head, 6);
    assert_eq!(durable_seq, 5);
    assert_eq!(buffered, 0, "Memory mode commits directly to SQLite");
    assert_eq!(capacity, 2);
}

#[test]
fn tiered_session_read_propagates_flush_failures() {
    use ish_storage::wal::{OverflowPolicy, SqliteWalLogger, WalMode};

    let path = std::env::temp_dir().join(format!(
        "ish-session-flush-error-{}.db",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let logger =
        SqliteWalLogger::new_with_mode(&path, WalMode::Tiered, 4, OverflowPolicy::Reject).unwrap();
    logger
        .save_session_message(
            "flush-error",
            "user",
            &[ish_core::types::MessagePart::text("pending")],
            None,
            None,
            None,
            1.0,
        )
        .unwrap();

    let external = rusqlite::Connection::open(&path).unwrap();
    external
        .execute_batch(
            "CREATE TRIGGER reject_session_write BEFORE INSERT ON session_messages
             BEGIN SELECT RAISE(FAIL, 'injected session write failure'); END;",
        )
        .unwrap();

    assert!(logger.get_session_messages("flush-error").is_err());
    drop(external);
    drop(logger);
    let _ = std::fs::remove_file(path);
}

#[test]
fn tiered_workflow_read_propagates_snapshot_flush_failures() {
    use ish_storage::wal::{OverflowPolicy, SqliteWalLogger, WalMode};

    let path = std::env::temp_dir().join(format!(
        "ish-workflow-flush-error-{}.db",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let logger =
        SqliteWalLogger::new_with_mode(&path, WalMode::Tiered, 4, OverflowPolicy::Reject).unwrap();
    logger
        .save_step_snapshot(
            "pending-snapshot",
            "workflow",
            "step",
            Some("key"),
            "completed",
            Some("{}"),
            Some("{}"),
            None,
            1.0,
            1.0,
        )
        .unwrap();

    let external = rusqlite::Connection::open(&path).unwrap();
    external
        .execute_batch(
            "CREATE TRIGGER reject_snapshot_write BEFORE INSERT ON step_snapshots
             BEGIN SELECT RAISE(FAIL, 'injected snapshot write failure'); END;",
        )
        .unwrap();

    assert!(logger
        .get_step_result("workflow", "step", Some("key"))
        .is_err());
    drop(external);
    drop(logger);
    let _ = std::fs::remove_file(path);
}

#[test]
fn approval_resume_claim_is_one_shot_across_sqlite_connections() {
    let path = std::env::temp_dir().join(format!(
        "ish-approval-claim-{}.db",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let first = SqliteWalLogger::new(&path).unwrap();
    let second = SqliteWalLogger::new(&path).unwrap();
    first.save_snapshot("snap", "{}", 1.0).unwrap();
    let revision = first.get_snapshot_with_revision("snap").unwrap().unwrap().1;
    assert!(first
        .claim_approval_resume("snap", revision, "owner-a", 2.0)
        .unwrap());
    assert!(!second
        .claim_approval_resume("snap", revision, "owner-b", 3.0)
        .unwrap());
    assert!(!second
        .finish_approval_resume("snap", "owner-b", "completed", 4.0)
        .unwrap());
    assert!(first
        .finish_approval_resume("snap", "owner-a", "completed", 5.0)
        .unwrap());
    assert!(!second
        .claim_approval_resume("snap", revision, "owner-c", 6.0)
        .unwrap());
    drop((first, second));
    let _ = std::fs::remove_file(path);
}

#[test]
fn approval_resume_claim_is_revision_bound_and_reconcilable() {
    let logger = SqliteWalLogger::in_memory().unwrap();
    logger
        .save_snapshot("snap", "{\"status\":\"pending_approval\"}", 1.0)
        .unwrap();
    let revision = logger
        .get_snapshot_with_revision("snap")
        .unwrap()
        .unwrap()
        .1;
    logger
        .save_snapshot(
            "snap",
            "{\"status\":\"pending_approval\",\"changed\":true}",
            2.0,
        )
        .unwrap();
    assert!(!logger
        .claim_approval_resume("snap", revision, "stale-owner", 3.0)
        .unwrap());

    let revision = logger
        .get_snapshot_with_revision("snap")
        .unwrap()
        .unwrap()
        .1;
    assert!(logger
        .claim_approval_resume("snap", revision, "owner-a", 4.0)
        .unwrap());
    assert!(logger.save_snapshot("snap", "{}", 4.5).is_err());
    assert!(logger
        .save_snapshot_claimed("snap", revision + 1, "owner-a", "{}", 4.5)
        .unwrap()
        .is_none());
    let next_revision = logger
        .save_snapshot_claimed("snap", revision, "owner-a", "{\"status\":\"resumed\"}", 4.6)
        .unwrap()
        .unwrap();
    assert_eq!(next_revision, revision + 1);
    assert!(logger
        .finish_approval_resume("snap", "owner-a", "uncertain", 5.0)
        .unwrap());
    assert_eq!(
        logger.get_approval_resume_claim("snap").unwrap().unwrap().0,
        "uncertain"
    );
    assert!(logger
        .save_snapshot("snap", "{\"tampered\":true}", 5.5)
        .is_err());
    assert!(!logger
        .reconcile_approval_resume("snap", "retry", false, true, 6.0)
        .unwrap());
    assert!(!logger
        .reconcile_approval_resume("snap", "retry", true, false, 6.0)
        .unwrap());
    assert!(logger
        .reconcile_approval_resume("snap", "retry", true, true, 7.0)
        .unwrap());
    assert_eq!(
        logger.get_approval_resume_claim("snap").unwrap().unwrap().0,
        "retry_authorized"
    );
    assert!(logger
        .claim_approval_resume("snap", next_revision, "owner-b", 8.0)
        .unwrap());
    assert!(!logger
        .claim_approval_resume("snap", next_revision, "owner-c", 9.0)
        .unwrap());
}

#[test]
fn snapshot_revision_migrates_existing_sqlite_databases() {
    let path = std::env::temp_dir().join(format!(
        "ish-snapshot-revision-{}.db",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE snapshots (snapshot_id TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at REAL NOT NULL); INSERT INTO snapshots VALUES ('legacy', '{}', 1.0);").unwrap();
    }
    let logger = SqliteWalLogger::new(&path).unwrap();
    let revision = logger
        .get_snapshot_with_revision("legacy")
        .unwrap()
        .unwrap()
        .1;
    assert_eq!(revision, 1);
    logger
        .save_snapshot("legacy", "{\"updated\":true}", 2.0)
        .unwrap();
    assert_eq!(
        logger
            .get_snapshot_with_revision("legacy")
            .unwrap()
            .unwrap()
            .1,
        2
    );
    drop(logger);
    let _ = std::fs::remove_file(path);
}

#[test]
fn ffi_durable_mailbox_create_send_pop_stats_close_survives_reopen() {
    use ish_core::ffi::ish_invoke_json;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ffi-mailbox.sqlite");
    let open_payload = serde_json::json!({"path":path,"max_queue_messages":4,"max_queue_bytes":128,"max_message_bytes":64});
    let opened: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "events.mailbox.create",
        &open_payload.to_string(),
    ))
    .unwrap();
    assert_eq!(opened["ok"], true, "{opened}");
    let first_handle = opened["data"]["handle"].as_str().unwrap();

    for (payload, expected_seq) in [("first", 1), ("second", 2)] {
        let request =
            serde_json::json!({"handle":first_handle,"topic":"inbox.agent","payload":payload});
        let sent: serde_json::Value = serde_json::from_str(&ish_invoke_json(
            "events.mailbox.send",
            &request.to_string(),
        ))
        .unwrap();
        assert_eq!(sent["data"]["sequence"], expected_seq, "{sent}");
    }
    let closed: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "handle.close",
        &serde_json::json!({"handle":first_handle}).to_string(),
    ))
    .unwrap();
    assert_eq!(closed["data"]["closed"], true, "{closed}");

    let reopened: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "events.mailbox.create",
        &open_payload.to_string(),
    ))
    .unwrap();
    assert_eq!(reopened["ok"], true, "{reopened}");
    let handle = reopened["data"]["handle"].as_str().unwrap();
    let stats: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "events.mailbox.stats",
        &serde_json::json!({"handle":handle}).to_string(),
    ))
    .unwrap();
    assert_eq!(stats["data"]["len"], 2, "{stats}");
    let invalid_claim: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "events.durable_mailbox.claim",
        &serde_json::json!({"handle":handle,"lease_seconds":"later"}).to_string(),
    ))
    .unwrap();
    assert_eq!(invalid_claim["ok"], false, "{invalid_claim}");
    let claim: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "events.durable_mailbox.claim",
        &serde_json::json!({"handle":handle,"lease_seconds":30}).to_string(),
    ))
    .unwrap();
    assert_eq!(claim["data"]["claim"]["message"]["seq"], 1, "{claim}");
    let lease_token = claim["data"]["claim"]["lease_token"].as_str().unwrap();
    let stale_ack: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "events.durable_mailbox.ack",
        &serde_json::json!({"handle":handle,"seq":1,"lease_token":"stale"}).to_string(),
    ))
    .unwrap();
    assert_eq!(stale_ack["data"]["acknowledged"], false, "{stale_ack}");
    let ack: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "events.durable_mailbox.ack",
        &serde_json::json!({"handle":handle,"seq":1,"lease_token":lease_token}).to_string(),
    ))
    .unwrap();
    assert_eq!(ack["data"]["acknowledged"], true, "{ack}");
    let popped: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "events.mailbox.pop",
        &serde_json::json!({"handle":handle}).to_string(),
    ))
    .unwrap();
    assert_eq!(popped["data"]["message"]["seq"], 2, "{popped}");
    assert_eq!(popped["data"]["message"]["payload"], "second", "{popped}");
    let final_close: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "handle.close",
        &serde_json::json!({"handle":handle}).to_string(),
    ))
    .unwrap();
    assert_eq!(final_close["data"]["closed"], true, "{final_close}");
}

#[test]
fn ffi_mailboxes_share_aggregate_tenant_backlog_quota() {
    use ish_core::ffi::ish_invoke_json;
    let tenant_id = format!("ffi-quota-{}", uuid::Uuid::new_v4());
    let quota = serde_json::json!({"max_queue_bytes":100,"max_message_bytes":100,
        "max_tenant_backlog_bytes":5,"tenant_id":tenant_id});
    let first: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "events.mailbox.create",
        &quota.to_string(),
    ))
    .unwrap();
    let second: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "events.mailbox.create",
        &quota.to_string(),
    ))
    .unwrap();
    let first_handle = first["data"]["handle"].as_str().unwrap();
    let second_handle = second["data"]["handle"].as_str().unwrap();
    let send = |handle: &str, payload: &str| -> serde_json::Value {
        serde_json::from_str(&ish_invoke_json(
            "events.mailbox.send",
            &serde_json::json!({
                "handle":handle,"topic":"inbox","payload":payload,
                "message_class":"ordinary_notifications"
            })
            .to_string(),
        ))
        .unwrap()
    };
    assert_eq!(send(first_handle, "123")["ok"], true);
    let rejected = send(second_handle, "456");
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert!(rejected["error"]
        .as_str()
        .unwrap()
        .contains("Tenant backlog"));
}

#[tokio::test]
async fn test_sqlite_wal_logger_concurrent_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("wal_test.db");
    let logger = Arc::new(SqliteWalLogger::new(&db_path).unwrap());

    let mut handles = Vec::new();
    for i in 0..10 {
        let l = Arc::clone(&logger);
        handles.push(tokio::spawn(async move {
            let trace_id = format!("trace_{i}");
            l.start_trace(&trace_id, "test_agent", "sample input", 100.0)
                .expect("the trace starts");
            l.finish_trace(&trace_id, 105.0, "completed")
                .expect("the trace ends");
        }));
    }

    for h in handles {
        h.await.unwrap();
    }
}

#[test]
fn test_irreversible_side_effect_claim_is_atomic_across_connections() {
    use ish_storage::wal::{
        CapabilityTier, DurabilityError, OverflowPolicy, SideEffectIntent, SideEffectStatus,
        WalMode,
    };
    use std::sync::mpsc;
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("approval_claim.db");
    let first_logger =
        SqliteWalLogger::new_with_mode(&db_path, WalMode::DiskSync, 64, OverflowPolicy::Reject)
            .unwrap();
    let second_logger =
        SqliteWalLogger::new_with_mode(&db_path, WalMode::DiskSync, 64, OverflowPolicy::Reject)
            .unwrap();
    let intent = SideEffectIntent {
        intent_id: "approval:cross-process".into(),
        step_id: "tool-call".into(),
        idempotency_key: "approval:cross-process".into(),
        tool_name: "irreversible_tool".into(),
        arguments_json: r#"{"value":1}"#.into(),
        capability_tier: CapabilityTier::Neither,
        status: SideEffectStatus::PendingIntent,
        created_at: 1.0,
        updated_at: 1.0,
        result_json: None,
        error_message: None,
    };

    let (started_tx, started_rx) = mpsc::channel();
    let (finish_tx, finish_rx) = mpsc::channel();
    let first_intent = intent.clone();
    let first = std::thread::spawn(move || {
        let mut intent = first_intent;
        first_logger.execute_transactional_side_effect(
            &mut intent,
            |_args| {
                started_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
                Ok("done".to_string())
            },
            None::<fn(&str) -> Result<Option<String>, String>>,
        )
    });

    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let mut competing_intent = intent;
    let competing_result = second_logger.execute_transactional_side_effect(
        &mut competing_intent,
        |_args| panic!("a competing connection must never execute the tool"),
        None::<fn(&str) -> Result<Option<String>, String>>,
    );
    assert!(matches!(
        competing_result,
        Err(DurabilityError::ManualReconciliationRequired { .. })
    ));

    finish_tx.send(()).unwrap();
    assert_eq!(first.join().unwrap().unwrap(), "done");
    assert_eq!(
        second_logger
            .get_intent("approval:cross-process")
            .unwrap()
            .unwrap()
            .status,
        SideEffectStatus::Completed
    );
}

#[test]
fn test_scoped_memory_store_indexing_and_search() {
    let mem = MemoryStore::new();
    mem.store(
        "agent",
        "arch_style",
        "Event-driven asynchronous microkernel",
    );
    mem.store("user", "name", "Alice");
    mem.store("agent", "safety_rules", "Verify artifacts before exiting");

    let search_res = mem.search("asynchronous", None);
    assert_eq!(search_res.len(), 1);
    assert_eq!(search_res[0].key, "arch_style");

    let agent_res = mem.search("safety", Some("agent"));
    assert_eq!(agent_res.len(), 1);
    assert_eq!(agent_res[0].key, "safety_rules");

    let empty = mem.search("non_existent", None);
    assert!(empty.is_empty());
}

#[test]
fn test_memory_store_multi_scope_isolation() {
    let mem = MemoryStore::new();
    mem.store("scope_a", "config", "alpha");
    mem.store("scope_b", "config", "beta");

    let res_a = mem.search("alpha", Some("scope_a"));
    assert_eq!(res_a.len(), 1);
    assert_eq!(res_a[0].content, "alpha");

    let res_b_in_a = mem.search("beta", Some("scope_a"));
    assert!(res_b_in_a.is_empty());

    let res_all = mem.search("config", None);
    assert_eq!(res_all.len(), 2);
}

#[test]
fn test_lww_scratchpad_crdt_merge() {
    use ish_core::search::LwwScratchpad;

    let pad_a = LwwScratchpad::new("node_a");
    let pad_b = LwwScratchpad::new("node_b");

    pad_a.set("status", "\"initializing\"", 100.0);
    pad_b.set("status", "\"completed\"", 200.0);

    for (k, (val, ts, nid)) in pad_b.export_entries() {
        pad_a.merge_entry(&k, &val, ts, &nid);
    }

    assert_eq!(pad_a.get("status").unwrap(), "\"completed\"");
}

#[test]
fn test_eval_run_persistence_round_trips_and_lists_through_generic_abi() {
    use ish_core::ffi::{global_registry, ish_invoke_json};
    use ish_storage::wal::SqliteWalLogger;
    use serde_json::{json, Value};

    let handle = format!("eval_run_test_{}", uuid::Uuid::new_v4());
    global_registry()
        .persistence
        .insert(handle.clone(), SqliteWalLogger::in_memory().unwrap());

    let cases = json!({"cases": [{
        "id": "replayable",
        "observed": {"content": "answer 42", "history": [], "total_tokens": 2},
        "expected": {"expected_output_contains": "42"}
    }]});
    let built: Value =
        serde_json::from_str(&ish_invoke_json("eval.suite", &cases.to_string())).unwrap();
    assert_eq!(built["ok"], true);
    let artifact = built["data"].clone();
    let saved: Value = serde_json::from_str(&ish_invoke_json(
        "eval.run.save",
        &json!({
            "handle": handle,
            "run_id": "smoke-run",
            "artifact": artifact,
            "created_at": 10.0
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(saved["ok"], true);

    let fetched: Value = serde_json::from_str(&ish_invoke_json(
        "eval.run.get",
        &json!({
            "handle": handle,
            "run_id": "smoke-run"
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(fetched["data"]["artifact"], artifact);

    let listed: Value = serde_json::from_str(&ish_invoke_json(
        "eval.run.list",
        &json!({
            "handle": handle,
            "limit": 10
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(listed["data"]["runs"][0]["run_id"], "smoke-run");
    assert_eq!(listed["data"]["runs"][0]["passed"], 1);

    let duplicate: Value = serde_json::from_str(&ish_invoke_json(
        "eval.run.save",
        &json!({
            "handle": handle,
            "run_id": "smoke-run",
            "artifact": artifact,
            "created_at": 11.0
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(duplicate["ok"], false);
    assert!(duplicate["error"]
        .as_str()
        .unwrap()
        .contains("already exists"));

    let invalid_limit: Value = serde_json::from_str(&ish_invoke_json(
        "eval.run.list",
        &json!({
            "handle": handle,
            "limit": 0
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(invalid_limit["ok"], false);
    global_registry().persistence.remove(&handle);
}

#[tokio::test]
async fn test_phase3_bounded_durability_and_side_effects() {
    use ish_storage::wal::{
        CapabilityTier, DurabilityError, OverflowPolicy, SideEffectIntent, SideEffectStatus,
        WalMode,
    };
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("wal_test.db");

    // 1. Test Ring Buffer Capacity & No-Overwrite under Reject policy
    let logger_reject = SqliteWalLogger::new_with_mode(
        &db_path,
        WalMode::Tiered,
        3, // capacity = 3
        OverflowPolicy::Reject,
    )
    .unwrap();

    let seq1 = logger_reject
        .persist_intent(&SideEffectIntent {
            intent_id: "int_1".to_string(),
            step_id: "step_1".to_string(),
            idempotency_key: "idem_1".to_string(),
            tool_name: "stripe_charge".to_string(),
            arguments_json: r#"{"amount": 100}"#.to_string(),
            capability_tier: CapabilityTier::StableIdempotency,
            status: SideEffectStatus::PendingIntent,
            created_at: 100.0,
            updated_at: 100.0,
            result_json: None,
            error_message: None,
        })
        .unwrap();
    assert_eq!(seq1, 1);

    let seq2 = logger_reject
        .persist_intent(&SideEffectIntent {
            intent_id: "int_2".to_string(),
            step_id: "step_1".to_string(),
            idempotency_key: "idem_2".to_string(),
            tool_name: "stripe_charge".to_string(),
            arguments_json: r#"{"amount": 200}"#.to_string(),
            capability_tier: CapabilityTier::StableIdempotency,
            status: SideEffectStatus::PendingIntent,
            created_at: 101.0,
            updated_at: 101.0,
            result_json: None,
            error_message: None,
        })
        .unwrap();
    assert_eq!(seq2, 2);

    let seq3 = logger_reject
        .persist_intent(&SideEffectIntent {
            intent_id: "int_3".to_string(),
            step_id: "step_1".to_string(),
            idempotency_key: "idem_3".to_string(),
            tool_name: "stripe_charge".to_string(),
            arguments_json: r#"{"amount": 300}"#.to_string(),
            capability_tier: CapabilityTier::StableIdempotency,
            status: SideEffectStatus::PendingIntent,
            created_at: 102.0,
            updated_at: 102.0,
            result_json: None,
            error_message: None,
        })
        .unwrap();
    assert_eq!(seq3, 3);

    // 4th item under Reject must fail closed and never overwrite!
    let overflow_res = logger_reject.persist_intent(&SideEffectIntent {
        intent_id: "int_4".to_string(),
        step_id: "step_1".to_string(),
        idempotency_key: "idem_4".to_string(),
        tool_name: "stripe_charge".to_string(),
        arguments_json: r#"{"amount": 400}"#.to_string(),
        capability_tier: CapabilityTier::StableIdempotency,
        status: SideEffectStatus::PendingIntent,
        created_at: 103.0,
        updated_at: 103.0,
        result_json: None,
        error_message: None,
    });
    assert!(matches!(
        overflow_res,
        Err(DurabilityError::BufferFull {
            capacity: 3,
            uncommitted_count: 3
        })
    ));

    // Flush frees buffer space
    logger_reject.flush().unwrap();
    let (_head, durable_seq, uncommitted, _cap) = logger_reject.ring_buffer_stats();
    assert_eq!(uncommitted, 0);
    assert_eq!(durable_seq, seq3);

    // Now 4th item can be pushed
    let seq4 = logger_reject
        .persist_intent(&SideEffectIntent {
            intent_id: "int_4".to_string(),
            step_id: "step_1".to_string(),
            idempotency_key: "idem_4".to_string(),
            tool_name: "stripe_charge".to_string(),
            arguments_json: r#"{"amount": 400}"#.to_string(),
            capability_tier: CapabilityTier::StableIdempotency,
            status: SideEffectStatus::PendingIntent,
            created_at: 103.0,
            updated_at: 103.0,
            result_json: None,
            error_message: None,
        })
        .unwrap();
    assert_eq!(seq4, 4);

    // 2. Transactional Side-Effect Protocol Execution
    let sync_db_path = dir.path().join("sync_wal.db");
    let logger_sync = SqliteWalLogger::new_with_mode(
        &sync_db_path,
        WalMode::DiskSync,
        1024,
        OverflowPolicy::Reject,
    )
    .unwrap();

    // Condition A: Normal execution with StableIdempotency
    let mut intent_a = SideEffectIntent {
        intent_id: "intent_a".to_string(),
        step_id: "step_checkout".to_string(),
        idempotency_key: "pay_tok_100".to_string(),
        tool_name: "payment_gateway:charge".to_string(),
        arguments_json: r#"{"charge": 50}"#.to_string(),
        capability_tier: CapabilityTier::StableIdempotency,
        status: SideEffectStatus::PendingIntent,
        created_at: 100.0,
        updated_at: 100.0,
        result_json: None,
        error_message: None,
    };

    let mut execution_count = 0;
    let res_a = logger_sync
        .execute_transactional_side_effect(
            &mut intent_a,
            |_args| {
                execution_count += 1;
                Ok(r#"{"status": "charged", "id": "ch_999"}"#.to_string())
            },
            None::<fn(&str) -> Result<Option<String>, String>>,
        )
        .unwrap();
    assert_eq!(execution_count, 1);
    assert!(res_a.contains("ch_999"));

    // Replay with identical idempotency key returns completed result without re-executing!
    let mut intent_a_replay = intent_a.clone();
    let res_a_replay = logger_sync
        .execute_transactional_side_effect(
            &mut intent_a_replay,
            |_args| {
                execution_count += 1;
                panic!("Should not re-execute completed idempotent side effect!");
            },
            None::<fn(&str) -> Result<Option<String>, String>>,
        )
        .unwrap();
    assert_eq!(execution_count, 1);
    assert_eq!(res_a_replay, res_a);

    // Condition B: Crash recovery with StatusLookup
    // Simulate crash after intent commit:
    let mut intent_lookup = SideEffectIntent {
        intent_id: "intent_b".to_string(),
        step_id: "step_transfer".to_string(),
        idempotency_key: "xfer_tok_500".to_string(),
        tool_name: "wire_transfer".to_string(),
        arguments_json: r#"{"account": "ACC123", "amount": 500}"#.to_string(),
        capability_tier: CapabilityTier::StatusLookup,
        status: SideEffectStatus::PendingIntent,
        created_at: 105.0,
        updated_at: 105.0,
        result_json: None,
        error_message: None,
    };
    logger_sync.persist_intent(&intent_lookup).unwrap();
    logger_sync
        .update_intent_status("intent_b", SideEffectStatus::CommittedIntent, None, None)
        .unwrap();

    // Recovery queries status lookup callback
    let lookup_fn = |key: &str| -> Result<Option<String>, String> {
        if key == "xfer_tok_500" {
            Ok(Some(
                r#"{"status": "settled", "transfer_id": "xf_555"}"#.to_string(),
            ))
        } else {
            Ok(None)
        }
    };

    let recovered_res = logger_sync
        .execute_transactional_side_effect(
            &mut intent_lookup,
            |_args| {
                panic!("Must not execute tool if status lookup confirmed settlement!");
            },
            Some(lookup_fn),
        )
        .unwrap();
    assert!(recovered_res.contains("xf_555"));

    // Condition C: Crash recovery with Neither -> MUST flag ManualReconciliationRequired!
    let mut intent_neither = SideEffectIntent {
        intent_id: "intent_c".to_string(),
        step_id: "step_legacy_webhook".to_string(),
        idempotency_key: "legacy_hook_777".to_string(),
        tool_name: "legacy_post".to_string(),
        arguments_json: r#"{"data": "destroy_records"}"#.to_string(),
        capability_tier: CapabilityTier::Neither,
        status: SideEffectStatus::PendingIntent,
        created_at: 110.0,
        updated_at: 110.0,
        result_json: None,
        error_message: None,
    };
    logger_sync.persist_intent(&intent_neither).unwrap();
    logger_sync
        .update_intent_status("intent_c", SideEffectStatus::CommittedIntent, None, None)
        .unwrap();

    let unconfirmed_res = logger_sync.execute_transactional_side_effect(
        &mut intent_neither,
        |_args| {
            panic!("Must NEVER blindly execute when unconfirmed with Neither capability!");
        },
        None::<fn(&str) -> Result<Option<String>, String>>,
    );

    match unconfirmed_res {
        Err(DurabilityError::ManualReconciliationRequired {
            intent_id,
            idempotency_key,
        }) => {
            assert_eq!(intent_id, "intent_c");
            assert_eq!(idempotency_key, "legacy_hook_777");
        }
        other => panic!("Expected ManualReconciliationRequired, got {:?}", other),
    }

    let saved_record = logger_sync.get_intent("intent_c").unwrap().unwrap();
    assert_eq!(
        saved_record.status,
        SideEffectStatus::ManualReconciliationRequired
    );
}

#[test]
fn a2a_ffi_configures_bounded_retention_and_limited_history() {
    use ish_core::ffi::ish_invoke_json;

    let created: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "a2a.create",
        &json!({"max_messages": 2, "max_bytes": 256}).to_string(),
    ))
    .unwrap();
    let handle = created["data"]["handle"].as_str().unwrap();

    for number in 1..=3 {
        let appended: serde_json::Value = serde_json::from_str(&ish_invoke_json(
            "a2a.message.append",
            &json!({
                "handle": handle,
                "message": a2a_message(number, "batch", json!(null))
            })
            .to_string(),
        ))
        .unwrap();
        assert_eq!(appended["data"]["appended"], true);
    }

    let history: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "a2a.history",
        &json!({"handle": handle, "correlation_id": "batch", "limit": 1}).to_string(),
    ))
    .unwrap();
    assert_eq!(history["data"]["messages"].as_array().unwrap().len(), 1);
    assert_eq!(history["data"]["messages"][0]["message_id"], "msg-3");

    let rejected: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "a2a.message.append",
        &json!({"handle": handle, "message": a2a_message(4, "batch", json!("x".repeat(300)))})
            .to_string(),
    ))
    .unwrap();
    assert_eq!(rejected["data"]["appended"], false);
}

fn a2a_message(number: u64, correlation: &str, payload: serde_json::Value) -> serde_json::Value {
    json!({"sender": "a", "recipient": "b", "action": "query", "payload": payload,
           "message_id": format!("msg-{number}"), "correlation_id": correlation, "timestamp": number as f64})
}

/// A message the router stores always decodes as an `A2aMessage`: one without its id or timestamp (or with an unknown
/// member) is refused by every operation that stores it, and the history is left untouched.
#[test]
fn a2a_ffi_refuses_a_message_that_history_could_not_decode() {
    use ish_core::ffi::ish_invoke_json;

    let created: serde_json::Value =
        serde_json::from_str(&ish_invoke_json("a2a.create", "{}")).unwrap();
    let handle = created["data"]["handle"].as_str().unwrap();
    for message in [
        json!({"sender": "a", "recipient": "b", "action": "query", "payload": null, "message_id": "m", "timestamp": 1.0, "extra": 1}),
        json!({"sender": "a", "payload": null}),
        json!({"number": 1}),
    ] {
        for op in ["a2a.message.append", "a2a.message.route"] {
            let answer: serde_json::Value = serde_json::from_str(&ish_invoke_json(
                op,
                &json!({"handle": handle, "message": message}).to_string(),
            ))
            .unwrap();
            assert_eq!(answer["ok"], false, "{op} accepted {message}");
        }
    }
    let history: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "a2a.history",
        &json!({"handle": handle}).to_string(),
    ))
    .unwrap();
    assert_eq!(history["data"]["messages"].as_array().unwrap().len(), 0);
}

fn ffi_call(op: &str, payload: serde_json::Value) -> serde_json::Value {
    serde_json::from_str(&ish_core::ffi::ish_invoke_json(op, &payload.to_string())).unwrap()
}

/// `handle.close` is the one close of a durable mailbox (there is no kind-specific close operation): it
/// removes the registered mailbox and answers `{"closed": bool}`, and a second close answers false.
#[test]
fn handle_close_closes_a_durable_mailbox() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("close.sqlite");
    let opened = ffi_call("events.mailbox.create", serde_json::json!({"path": path}));
    assert_eq!(opened["ok"], true, "{opened}");
    let handle = opened["data"]["handle"].as_str().unwrap().to_owned();
    assert!(handle.starts_with("mailbox_"), "{handle}");
    let sent = ffi_call(
        "events.mailbox.send",
        serde_json::json!({"handle": handle, "topic": "t", "payload": "x"}),
    );
    assert_eq!(sent["ok"], true, "{sent}");

    let closed = ffi_call("handle.close", serde_json::json!({"handle": handle}));
    assert_eq!(closed["ok"], true, "{closed}");
    assert_eq!(closed["data"], serde_json::json!({"closed": true}));
    // The mailbox is gone for every operation.
    let stats = ffi_call(
        "events.mailbox.stats",
        serde_json::json!({"handle": handle}),
    );
    assert_eq!(stats["ok"], false, "{stats}");
    // Closing again is a plain `false`.
    let twice = ffi_call("handle.close", serde_json::json!({"handle": handle}));
    assert_eq!(
        twice["data"],
        serde_json::json!({"closed": false}),
        "{twice}"
    );
    // Durable state survives the close.
    let reopened = ffi_call("events.mailbox.create", serde_json::json!({"path": path}));
    let again = reopened["data"]["handle"].as_str().unwrap().to_owned();
    let stats = ffi_call("events.mailbox.stats", serde_json::json!({"handle": again}));
    assert_eq!(stats["data"]["len"], 1, "{stats}");
}

/// The event bus and mailbox operations never accepted a null `handle`: Rust reads it as a string and
/// answers an invalid-handle error, so their schemas declare a plain string.
#[test]
fn events_operations_reject_null_and_missing_handles() {
    let cases = [
        (
            "events.subscribe",
            serde_json::json!({"pattern": "*"}),
            "Invalid event bus handle",
        ),
        (
            "events.publish",
            serde_json::json!({"topic": "t", "payload": 1}),
            "Invalid event bus handle",
        ),
        (
            "events.publish_batch",
            serde_json::json!({"events": []}),
            "Invalid event bus handle",
        ),
        (
            "events.history",
            serde_json::json!({}),
            "Invalid event bus handle",
        ),
        (
            "events.clear_history",
            serde_json::json!({}),
            "Invalid event bus handle",
        ),
        (
            "events.inbox",
            serde_json::json!({"agent": "a"}),
            "Invalid event bus handle",
        ),
        (
            "events.matches_topic",
            serde_json::json!({"topic": "t", "pattern": "*"}),
            "Invalid event bus handle",
        ),
        (
            "events.mailbox.send",
            serde_json::json!({"topic": "t", "payload": 1}),
            "Invalid mailbox handle",
        ),
        (
            "events.mailbox.pop",
            serde_json::json!({}),
            "Invalid mailbox handle",
        ),
        (
            "events.mailbox.stats",
            serde_json::json!({}),
            "Invalid mailbox handle",
        ),
        (
            "events.mailbox.delivery_gaps",
            serde_json::json!({}),
            "Invalid mailbox handle",
        ),
    ];
    for (op, base, expected) in cases {
        let mut null_handle = base.clone();
        null_handle["handle"] = serde_json::Value::Null;
        for payload in [null_handle, base] {
            let response = ffi_call(op, payload.clone());
            assert_eq!(response["ok"], false, "{op} {payload}: {response}");
            assert!(
                response["error"].as_str().unwrap_or("").contains(expected),
                "{op} {payload}: {response}"
            );
        }
    }
}

#[test]
fn a_postgres_string_that_fails_never_answers_its_password() {
    let dsn = "postgres://user:hunter2secret@127.0.0.1:1/db";
    for (op, payload) in [
        ("persistence.create", serde_json::json!({"path": dsn})),
        ("persistence.resolve", serde_json::json!({"path": dsn})),
        (
            "persistence.create",
            serde_json::json!({"path": dsn, "mode": "memory"}),
        ),
        (
            "persistence.create",
            serde_json::json!({"path": dsn, "sqlite_busy_timeout_ms": 1}),
        ),
    ] {
        let answer = ffi_call(op, payload);
        assert_eq!(answer["ok"], false, "{answer}");
        assert!(!answer.to_string().contains("hunter"), "{answer}");
    }
}

/// With `ISH_TEST_POSTGRES_URL` only: messages saved through one handle are read through another.
#[test]
fn a_postgres_path_keeps_session_messages() {
    let Ok(url) = std::env::var("ISH_TEST_POSTGRES_URL") else {
        return;
    };
    let session = format!("s-{}", uuid::Uuid::new_v4().simple());
    let open = || {
        let made = ffi_call("persistence.create", serde_json::json!({"path": url}));
        assert_eq!(made["ok"], true, "{made}");
        assert_eq!(made["data"]["db_path"], serde_json::Value::Null);
        made["data"]["handle"].clone()
    };
    for content in ["first", "second"] {
        let saved = ffi_call(
            "persistence.session.save_message",
            serde_json::json!({"handle": open(), "session_id": session, "role": "user", "content": content}),
        );
        assert_eq!(saved["ok"], true, "{saved}");
    }
    let read = ffi_call(
        "persistence.session.get_messages",
        serde_json::json!({"handle": open(), "session_id": session}),
    );
    let texts: Vec<_> = read["data"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["content"].clone())
        .collect();
    assert_eq!(texts, ["first", "second"], "{read}");
}

/// With `ISH_TEST_POSTGRES_URL` only: a session is not silently kept in the default SQLite file.
#[test]
fn a_session_of_a_postgres_persistence_is_refused() {
    let Ok(url) = std::env::var("ISH_TEST_POSTGRES_URL") else {
        return;
    };
    let made = ffi_call("persistence.create", serde_json::json!({"path": url}));
    let handle = made["data"]["handle"].clone();
    let started = ffi_call(
        "session.start",
        serde_json::json!({"agent": {"model": "gpt-4o-mini", "persistence_handle": handle}}),
    );
    assert_eq!(started["ok"], false, "{started}");
    assert!(
        started.to_string().contains("not in PostgreSQL"),
        "{started}"
    );
}
