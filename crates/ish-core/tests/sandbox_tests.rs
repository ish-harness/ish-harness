#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[test]
fn test_local_sandbox_file_operations_and_traversal_guard() {
    use ish_caps::os_sandbox::LocalSandbox;

    let tmp = tempfile::tempdir().unwrap();
    let sb = LocalSandbox::new(tmp.path().to_str().unwrap());

    // Write & Read
    let w_res = sb
        .write_file("sub/hello.txt", "line1\nline2\nline3\n")
        .unwrap();
    assert!(w_res.contains("Successfully wrote"));

    let r_res = sb.read_file("sub/hello.txt", 2, 2).unwrap();
    assert_eq!(r_res, "2: line2\n3: line3");

    // Edit with whitespace tolerance
    let e_res = sb
        .edit_file("sub/hello.txt", "  line2\n", "line2_modified\n")
        .unwrap();
    assert!(e_res.contains("Successfully edited"));
    let full = sb.read_file("sub/hello.txt", 1, 10).unwrap();
    assert!(full.contains("line2_modified"));

    // ls, glob, grep
    let ls_out = sb.ls(".").unwrap();
    assert!(ls_out.contains("sub/"));
    let glob_out = sb.glob("**/*.txt", ".").unwrap();
    assert!(glob_out.replace('\\', "/").contains("sub/hello.txt"));
    let grep_out = sb.grep("modified", ".", true).unwrap();
    assert!(grep_out
        .replace('\\', "/")
        .contains("sub/hello.txt:2: line2_modified"));

    // Path traversal blocked
    assert!(sb.resolve("../../etc/passwd").is_err());
}

#[test]
fn test_async_job_leases_and_sandbox_assessment_are_exposed_by_generic_abi() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    let db_path =
        std::env::temp_dir().join(format!("ish-abi-lease-{}.sqlite", uuid::Uuid::new_v4()));
    let opened: Value = serde_json::from_str(&ish_invoke_json(
        "async_jobs.create",
        &json!({"db_path":db_path}).to_string(),
    ))
    .unwrap();
    let handle = opened["data"]["handle"].as_str().unwrap();
    let launched: Value = serde_json::from_str(&ish_invoke_json(
        "async_jobs.launch",
        &json!({"handle":handle,"subagent_name":"worker","prompt":"do work"}).to_string(),
    ))
    .unwrap();
    let job_id = launched["data"]["job"]["job_id"].as_str().unwrap();
    let claim: Value = serde_json::from_str(&ish_invoke_json(
        "async_jobs.claim",
        &json!({"handle":handle,"worker_id":"worker-a","lease_seconds":30.0}).to_string(),
    ))
    .unwrap();
    assert_eq!(claim["data"]["job"]["job_id"], job_id);
    let token = claim["data"]["job"]["claim"]["token"].as_str().unwrap();
    let completed: Value = serde_json::from_str(&ish_invoke_json(
        "async_jobs.complete_claimed", &json!({"handle":handle,"job_id":job_id,"worker_id":"worker-a","claim_token":token,"result":"ok"}).to_string(),
    )).unwrap();
    assert_eq!(completed["ok"], true);

    let temp_root = std::env::temp_dir().to_string_lossy().into_owned();
    let sandbox: Value = serde_json::from_str(&ish_invoke_json(
        "sandbox.assess", &json!({
            "profile":{"read_roots":[],"write_roots":[temp_root],"network":"deny","required_isolation":"process","limits":{"output_bytes":1024}},
            "capabilities":{"backend":"fixture","isolation_level":"process","read_roots":true,"write_roots":true,"deny_network":true,"output_limit":true}
        }).to_string(),
    )).unwrap();
    assert_eq!(sandbox["ok"], true);
    assert_eq!(sandbox["data"]["accepted"], true);
}

#[test]
fn test_wasi_execution_is_available_through_generic_abi() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    let payload = json!({
        "profile": {
            "required_isolation": "runtime",
            "limits": {"wall_time_ms": 1000, "memory_bytes": 131072, "output_bytes": 64}
        },
        "module": "AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL",
        "fuel_limit": 100000
    });
    let response: Value = serde_json::from_str(&ish_invoke_json(
        "sandbox.wasm.execute",
        &payload.to_string(),
    ))
    .unwrap();
    assert_eq!(response["ok"], true, "WASI ABI response: {response}");
    assert_eq!(response["data"]["exit_code"], 0);
    assert_eq!(response["data"]["timed_out"], false);
    assert_eq!(response["data"]["stdout"], "");

    let invalid: Value = serde_json::from_str(&ish_invoke_json(
        "sandbox.wasm.execute",
        &json!({"profile": {}, "module": "%%%"}).to_string(),
    ))
    .unwrap();
    assert_eq!(invalid["ok"], false);
}
