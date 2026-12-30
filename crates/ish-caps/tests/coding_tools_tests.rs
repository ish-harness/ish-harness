//! Acceptance cases for the 0.2.1 tools: tool set, read-only mode, paths, shell,
//! output cap, paged reads and edit. The shell cases need bash (Git for Windows' on Windows); the ones that
//! exercise process groups or `setsid` run on Unix only, and a Windows counterpart stands beside them.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::{coding_tool_catalog, LocalSandbox, ToolSelection};
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

#[path = "support/output_folder.rs"]
mod output_folder;

fn sandbox(dir: &tempfile::TempDir) -> output_folder::Sandbox {
    output_folder::Sandbox::new(dir.path())
}

fn tool(tools: &[Arc<dyn ToolBackend>], name: &str) -> Arc<dyn ToolBackend> {
    tools
        .iter()
        .find(|t| t.name() == name)
        .unwrap_or_else(|| panic!("tool {name} not mounted"))
        .clone()
}

fn coding(sb: &LocalSandbox) -> Vec<Arc<dyn ToolBackend>> {
    sb.coding_tools(&ToolSelection {
        grep: true,
        glob: true,
        ls: true,
        ..Default::default()
    })
    .tools
}

#[test]
fn coding_preset_tool_set_and_schemas() {
    let names: Vec<String> = coding_tool_catalog(&ToolSelection::default())
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["bash", "read", "edit", "write"]);
    let dir = tempfile::tempdir().unwrap();
    let sb = sandbox(&dir);
    let tools = sb.coding_tools(&ToolSelection::default()).tools;
    let bash = tool(&tools, "bash").schema_json().unwrap();
    assert_eq!(bash["required"], json!(["command"]));
    assert!(bash["properties"].get("timeout").is_some());
    let read = tool(&tools, "read").schema_json().unwrap();
    for p in ["path", "offset", "limit", "byte_offset"] {
        assert!(read["properties"].get(p).is_some(), "{p}");
    }
    let edit = tool(&tools, "edit").schema_json().unwrap();
    assert!(edit["properties"]["edits"]["items"]["properties"]
        .get("old_string")
        .is_some());
    // The variants are never published.
    let published = serde_json::to_string(&coding_tool_catalog(&ToolSelection::default())).unwrap();
    for variant in ["file_path", "old_str\"", "cmd", "workdir", "contents"] {
        assert!(
            !published.contains(variant),
            "{variant} leaked into the schema"
        );
    }
}

#[tokio::test]
async fn read_only_mode_mounts_only_read_and_search_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
    std::fs::write(outside.path().join("sentinel"), "keep\n").unwrap();
    for isolated in [false, true] {
        let sb = sandbox(&dir).with_isolated(isolated);
        let mounted = sb.coding_tools(&ToolSelection {
            read_only_mode: true,
            ls: true,
            eval_code: true,
            delete: true,
            ..Default::default()
        });
        let names: Vec<&str> = mounted.tools.iter().map(|t| t.name()).collect();
        assert_eq!(names, ["read", "grep", "glob"]);
        assert_eq!(mounted.warnings.len(), 3);
        // Every name an adversarial model might use is absent, so the engine answers "unknown tool".
        for name in [
            "bash",
            "execute",
            "edit",
            "edit_file",
            "write",
            "write_file",
            "delete",
            "eval_code",
        ] {
            assert!(!names.contains(&name));
        }
        // The tools that are mounted cannot change a file even when asked to.
        let read = tool(&mounted.tools, "read");
        let sentinel = outside
            .path()
            .join("sentinel")
            .to_string_lossy()
            .into_owned();
        let result = read.call(json!({"path": sentinel})).await;
        assert_eq!(result.is_ok(), isolated, "{result:?}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "alpha\n"
        );
        assert_eq!(
            std::fs::read_to_string(outside.path().join("sentinel")).unwrap(),
            "keep\n"
        );
        assert!(mounted.tools.iter().all(|t| t.read_only() && !t.mutates()));
    }
}

#[tokio::test]
async fn paths_follow_the_isolated_setting() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("target.txt"), "needle here\n").unwrap();
    std::fs::write(dir.path().join("inside.txt"), "needle inside\n").unwrap();
    let abs = outside
        .path()
        .join("target.txt")
        .to_string_lossy()
        .into_owned();
    let abs_dir = outside.path().to_string_lossy().into_owned();
    // The same file, named from the workspace: both temporary folders stand beside each other.
    assert_eq!(dir.path().parent(), outside.path().parent());
    let beside = format!(
        "../{}/target.txt",
        outside.path().file_name().unwrap().to_string_lossy()
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();

    for isolated in [false, true] {
        let sb = sandbox(&dir).with_isolated(isolated);
        let tools = coding(&sb);
        let read = tool(&tools, "read");
        let write = tool(&tools, "write");
        let edit = tool(&tools, "edit");
        let grep = tool(&tools, "grep");
        #[cfg(unix)]
        let attempts = vec![abs.clone(), beside.clone(), "link/target.txt".to_string()];
        #[cfg(not(unix))]
        let attempts = vec![abs.clone(), beside.clone()];
        for path in &attempts {
            let r = read.call(json!({"path": path})).await;
            assert_eq!(r.is_ok(), isolated, "read {path}: {r:?}");
        }
        let w = write
            .call(json!({"path": abs.clone(), "content": "x"}))
            .await;
        assert_eq!(w.is_ok(), isolated, "write: {w:?}");
        std::fs::write(outside.path().join("target.txt"), "needle here\n").unwrap();
        let e = edit
            .call(json!({"path": abs.clone(), "edits": [{"old_string": "here", "new_string": "there"}]}))
            .await;
        assert_eq!(e.is_ok(), isolated, "edit: {e:?}");
        std::fs::write(outside.path().join("target.txt"), "needle here\n").unwrap();
        let g = grep
            .call(json!({"pattern": "needle", "path": abs_dir.clone()}))
            .await;
        assert_eq!(g.is_ok(), isolated, "grep: {g:?}");
        if isolated {
            assert!(g.unwrap().contains("target.txt:1:"));
        }
        // The workspace is always reachable.
        assert!(read.call(json!({"path": "inside.txt"})).await.is_ok());
    }
}

#[tokio::test]
async fn argument_name_variants_work_and_errors_list_the_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let sb = sandbox(&dir);
    let tools = coding(&sb);
    tool(&tools, "write")
        .call(json!({"file_path": "v.txt", "contents": "one two\n"}))
        .await
        .unwrap();
    let edited = tool(&tools, "edit")
        .call(json!({"filePath": "v.txt", "old_str": "two", "new_str": "2"}))
        .await
        .unwrap();
    assert!(edited.contains("1: one 2"), "{edited}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("v.txt")).unwrap(),
        "one 2\n"
    );
    let err = tool(&tools, "read")
        .call(json!({"offset": 1}))
        .await
        .unwrap_err();
    assert!(
        err.contains("path (string, required)") && err.contains("byte_offset"),
        "{err}"
    );
    let err = tool(&tools, "edit")
        .call(json!({"path": "v.txt"}))
        .await
        .unwrap_err();
    assert!(err.contains("edits"), "{err}");
    // touched_path names the file whatever the argument was called.
    let touched = sb
        .touched_path("write", &json!({"filePath": "v.txt"}))
        .unwrap();
    assert_eq!(touched, sb.root_dir.join("v.txt"));
    assert_eq!(
        sb.touched_path("bash", &json!({"command": "ls"})),
        None::<PathBuf>
    );
}

/// The variables the shell tests read, set before `main`, while the program has one thread. The git ones leave no
/// system or global configuration, so no identity anywhere.
#[used]
#[cfg_attr(target_vendor = "apple", link_section = "__DATA,__mod_init_func")]
#[cfg_attr(windows, link_section = ".CRT$XCU")]
#[cfg_attr(
    not(any(target_vendor = "apple", windows)),
    link_section = ".init_array"
)]
static SHELL_ENVIRONMENT: extern "C" fn() = {
    extern "C" fn set() {
        // first: it removes the provider variables, whichever of the two initializers runs first
        own_home::take();
        for (name, value) in [
            ("OPENAI_API_KEY", "tools-test-secret-one"),
            ("ISH_TEST_COPY_OF_ONE", "tools-test-secret-one"),
            ("ISH_TEST_CONFIGURED_KEY", "tools-test-secret-two"),
            ("ISH_TEST_COPY_OF_TWO", "tools-test-secret-two"),
            ("ISH_TEST_PLAIN", "plain-value"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ] {
            std::env::set_var(name, value);
        }
    }
    set
};

mod shell {
    use super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// The launcher variants a Unix machine runs; Windows has no process groups, only the supervisor.
    fn launchers() -> &'static [bool] {
        if cfg!(windows) {
            &[true]
        } else {
            &[false, true]
        }
    }

    /// A background "server": a loop appending a heartbeat line to `file`, its output redirected.
    /// It runs while `file`'s `.alive` marker exists, a file of the test's temporary folder: when
    /// the test ends, also by a failed assertion, the folder is removed and the loop ends too.
    /// The paths are given to bash with forward slashes and quoted, since backslashes are escapes
    /// to it.
    fn heartbeat(file: &Path) -> String {
        let alive = file.with_extension("alive");
        std::fs::write(&alive, "").unwrap();
        let quoted = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\\', "/"));
        let (f, a) = (quoted(file), quoted(&alive));
        format!("(while [ -e {a} ]; do echo hb >> {f}; sleep 0.1; done) > /dev/null 2>&1 &")
    }

    fn size(p: &Path) -> u64 {
        std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
    }

    /// Whether the file grows within 10 s: its server is running.
    async fn growing(p: &Path) -> bool {
        let before = size(p);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if size(p) > before {
                return true;
            }
        }
        false
    }

    /// Whether the file stops growing within 10 s (its size then holds for 0.7 s, seven
    /// heartbeats): its server was ended.
    async fn stops_growing(p: &Path) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut last, mut since) = (size(p), Instant::now());
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let now = size(p);
            if now != last {
                (last, since) = (now, Instant::now());
            } else if since.elapsed() >= Duration::from_millis(700) {
                return true;
            }
        }
        false
    }

    /// The sandbox over the process-group launcher (`sup` false) or the job supervisor's.
    fn sb(dir: &tempfile::TempDir, sup: bool) -> super::output_folder::Sandbox {
        let s = super::sandbox(dir);
        if sup {
            // The default: the job supervisor.
            s
        } else {
            s.map(|s| s.with_shell_launcher(Arc::new(ish_caps::ProcessGroupLauncher)))
        }
    }

    async fn bash(tools: &[Arc<dyn ToolBackend>], args: Value) -> Result<String, String> {
        tool(tools, "bash").call(args).await
    }

    async fn environment_credentials_and_defaults(sup: bool) {
        // without the key itself the copy of it is not one
        assert!(std::env::var("OPENAI_API_KEY").is_ok_and(|key| key == "tools-test-secret-one"));
        let dir = tempfile::tempdir().unwrap();
        for isolated in [false, true] {
            let sb = sb(&dir, sup).map(|s| {
                s.with_isolated(isolated)
                    .with_secret_env_vars(vec!["ISH_TEST_CONFIGURED_KEY".into()])
            });
            let tools = coding(&sb);
            let out = bash(&tools, json!({"command": "env"})).await.unwrap();
            // Names only: a value is never printed.
            let carriers: Vec<&str> = out
                .lines()
                .filter(|line| line.contains("tools-test-secret"))
                .filter_map(|line| line.split('=').next())
                .collect();
            assert!(
                carriers.is_empty(),
                "credentials leaked (isolated={isolated}) by {carriers:?}"
            );
            assert!(out.contains("DEBIAN_FRONTEND=noninteractive"));
            assert!(out.contains("GIT_PAGER=cat") && out.contains("PAGER=cat"));
            assert_eq!(out.contains("ISH_TEST_PLAIN=plain-value"), isolated);
            // stdin is empty.
            let out = bash(&tools, json!({"command": "cat | wc -c"}))
                .await
                .unwrap();
            assert_eq!(out.trim(), "0");
        }
    }

    async fn exit_notes_cwd_and_variants(sup: bool) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let sb = sb(&dir, sup);
        let tools = coding(&sb);
        assert_eq!(
            bash(&tools, json!({"command": "echo hi"})).await.unwrap(),
            "hi\n"
        );
        let failed = bash(&tools, json!({"cmd": "echo bad; exit 3"}))
            .await
            .unwrap();
        assert!(failed.ends_with("[exit code 3]"), "{failed}");
        assert!(!failed.contains("[took"));
        let pwd = bash(&tools, json!({"command": "pwd", "workdir": "sub"}))
            .await
            .unwrap();
        assert!(pwd.trim().ends_with("/sub"), "{pwd}");
        let merged = bash(&tools, json!({"command": "echo out; echo err 1>&2"}))
            .await
            .unwrap();
        assert!(merged.contains("out") && merged.contains("err"));
        let bad = bash(&tools, json!({})).await.unwrap_err();
        assert!(bad.contains("command (string, required)"), "{bad}");
    }

    async fn git_identity_fallback_is_set_only_when_none_exists(sup: bool) {
        let git = std::process::Command::new("git").arg("--version").output();
        assert!(
            git.as_ref().is_ok_and(|g| g.status.success()),
            "this test needs git on PATH: {git:?}"
        );
        let dir = tempfile::tempdir().unwrap();
        let sb = sb(&dir, sup).with_isolated(true);
        let tools = coding(&sb);
        let out = bash(
            &tools,
            json!({"command": "git init -q . && echo x > f && git add f && git commit -q -m one && git log -1 --format=%an"}),
        )
        .await
        .unwrap();
        assert_eq!(out.trim(), "ish", "{out}");
        // An existing identity is kept.
        let _ = bash(
            &tools,
            json!({"command": "git config user.name Existing && git config user.email e@x"}),
        )
        .await
        .unwrap();
        let out = bash(
            &tools,
            json!({"command": "echo y > g && git add g && git commit -q -m two && git log -1 --format=%an"}),
        )
        .await
        .unwrap();
        assert_eq!(out.trim(), "Existing", "{out}");
    }

    async fn timeout_stops_the_call_and_returns_its_output(sup: bool) {
        let dir = tempfile::tempdir().unwrap();
        let sb = sb(&dir, sup);
        let tools = coding(&sb);
        let started = Instant::now();
        let out = bash(
            &tools,
            json!({"command": "echo before; sleep 400", "timeout": 1}),
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(out.starts_with("before\n"), "{out}");
        assert!(out.contains("timed out after 1 s"), "{out}");
    }

    async fn timeout_stops_background_commands_of_the_same_call_but_not_earlier_jobs(sup: bool) {
        let dir = tempfile::tempdir().unwrap();
        let sb = sb(&dir, sup);
        let tools = coding(&sb);
        // One heartbeat file per server: a file that grows is a server that runs.
        let (earlier, same_call) = (
            dir.path().join("hb_earlier"),
            dir.path().join("hb_same_call"),
        );
        // An earlier call's job survives a later call's timeout.
        let first = bash(
            &tools,
            json!({"command": format!("{}\necho started", heartbeat(&earlier))}),
        )
        .await
        .unwrap();
        assert!(first.contains("started"));
        assert!(growing(&earlier).await, "the earlier call's server runs");
        let _ = bash(
            &tools,
            json!({"command": format!("{} sleep 400", heartbeat(&same_call)), "timeout": 1}),
        )
        .await
        .unwrap();
        assert!(size(&same_call) > 0, "the same-call server ran");
        assert!(
            stops_growing(&same_call).await,
            "same-call background command survived the timeout"
        );
        assert!(growing(&earlier).await, "an earlier call's job was stopped");
        if sup {
            sb.job_controller().unwrap().end_all().await;
        } else {
            let _ = std::process::Command::new("pkill")
                .args(["-f", &earlier.to_string_lossy()])
                .status();
        }
    }

    async fn output_over_the_cap_is_trimmed_and_the_file_holds_every_byte(sup: bool) {
        let dir = tempfile::tempdir().unwrap();
        let sb = sb(&dir, sup);
        let tools = coding(&sb);
        // 12,000 characters stay as they are.
        let at = bash(
            &tools,
            json!({"command": "head -c 12000 /dev/zero | tr '\\0' 'x'"}),
        )
        .await
        .unwrap();
        assert_eq!(at.len(), 12_000);
        // 12,001: first 4,000, marker with N = 1, last 8,000.
        let over = bash(
            &tools,
            json!({"command": "i=0; while [ $i -lt 12001 ]; do printf %s $((i % 10)); i=$((i+1)); done"}),
        )
        .await
        .unwrap();
        let path = sb.last_output_path.lock().clone().unwrap();
        assert!(
            over.contains("[… 1 characters omitted; full output: "),
            "{over}"
        );
        assert!(over.contains(path.to_str().unwrap()));
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(raw.len(), 12_001);
        let text = String::from_utf8(raw).unwrap();
        assert!(over.starts_with(&text[..4_000]));
        assert!(over.ends_with(&text[12_001 - 8_000..]));
        // A progress line with 50 carriage returns collapses to its last state; the file keeps them.
        let progress = bash(
            &tools,
            json!({"command": "for i in $(seq 1 50); do printf '%s%%\\r' $i; done; echo done"}),
        )
        .await
        .unwrap();
        assert_eq!(progress, "done\n");
        let raw = std::fs::read(sb.last_output_path.lock().clone().unwrap()).unwrap();
        assert_eq!(raw.iter().filter(|b| **b == b'\r').count(), 50);
    }

    async fn a_large_stored_output_is_paged_to_its_last_byte_by_the_output_folder_read(sup: bool) {
        let dir = tempfile::tempdir().unwrap();
        let sb = sb(&dir, sup);
        let tools = coding(&sb);
        // ~300 KB of numbered lines.
        let out = bash(&tools, json!({"command": "seq 1 40000"}))
            .await
            .unwrap();
        let path = sb.last_output_path.lock().clone().unwrap();
        let expected = std::fs::read(&path).unwrap();
        assert!(expected.len() > 200_000 && out.contains("characters omitted"));
        // An agent with neither `bash` nor `read` gets the output-folder `read`.
        let mut only_edit: Vec<Arc<dyn ToolBackend>> = vec![tool(&tools, "edit")];
        sb.mount_output_reader(&mut only_edit);
        let reader = tool(&only_edit, "read");
        assert!(reader.read_only());
        assert!(reader
            .call(json!({"path": dir.path().join("x").to_str().unwrap()}))
            .await
            .is_err());
        let mut rebuilt = Vec::new();
        let mut offset = 1usize;
        loop {
            let page = reader
                .call(json!({"path": path.to_str().unwrap(), "offset": offset}))
                .await
                .unwrap();
            let (body, next) = match page.rfind("[continue with offset=") {
                Some(i) => (
                    &page[..i],
                    Some(page[i..].trim_end_matches(']').to_string()),
                ),
                None => (page.as_str(), None),
            };
            for line in body.split_inclusive('\n') {
                rebuilt.extend_from_slice(line.split_once(": ").unwrap().1.as_bytes());
            }
            match next {
                Some(note) => offset = note.rsplit('=').next().unwrap().parse().unwrap(),
                None => break,
            }
        }
        // Reads drop the final newline of the file.
        assert_eq!(rebuilt, expected[..expected.len() - 1]);
        // With `bash` or `read` present nothing is added.
        let mut with_bash = coding(&sb);
        let before = with_bash.len();
        sb.mount_output_reader(&mut with_bash);
        assert_eq!(with_bash.len(), before);
    }

    async fn background_job_output_splits_at_the_return_of_the_call(sup: bool) {
        let dir = tempfile::tempdir().unwrap();
        let sb = sb(&dir, sup);
        let tools = coding(&sb);
        let out = bash(
            &tools,
            json!({"command": "(echo one-before; sleep 1; echo one-after) &\n(echo two-before; sleep 1; echo two-after) &\nsleep 0.3; echo main"}),
        )
        .await
        .unwrap();
        assert!(out.contains("main"));
        let out_path = sb.last_output_path.lock().clone().unwrap();
        let before = std::fs::read_to_string(&out_path).unwrap();
        assert!(before.contains("one-before") && before.contains("two-before"));
        assert!(!before.contains("one-after") && !before.contains("two-after"));
        let log = out_path.parent().unwrap().join("jobs").join(
            out_path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .replace(".out", ".log"),
        );
        // The jobs' later lines go to their log once they are written.
        let deadline = Instant::now() + Duration::from_secs(10);
        let later = loop {
            let later = std::fs::read_to_string(&log).unwrap_or_default();
            if (later.contains("one-after") && later.contains("two-after"))
                || Instant::now() > deadline
            {
                break later;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(
            later.contains("one-after") && later.contains("two-after"),
            "{later}"
        );
        // Never changed after the call returned.
        assert_eq!(std::fs::read_to_string(&out_path).unwrap(), before);
    }

    async fn a_background_log_is_rotated_within_twenty_megabytes(sup: bool) {
        let dir = tempfile::tempdir().unwrap();
        let sb = sb(&dir, sup);
        let tools = coding(&sb);
        let started = Instant::now();
        // The job prints 25 MB after the call returned, ending in a marker.
        let _ = bash(
            &tools,
            json!({"command": "(sleep 0.5; head -c 25000000 /dev/zero | tr '\\0' 'a'; echo LAST-LINE) 2>&1 &\necho returned"}),
        )
        .await
        .unwrap();
        let out_path = sb.last_output_path.lock().clone().unwrap();
        let log = out_path.parent().unwrap().join("jobs").join(
            out_path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .replace(".out", ".log"),
        );
        let mut previous = log.clone().into_os_string();
        previous.push(".1");
        while started.elapsed() < Duration::from_secs(30) {
            if std::fs::read(&log)
                .map(|b| b.ends_with(b"LAST-LINE\n"))
                .unwrap_or(false)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let latest = std::fs::metadata(&log).unwrap().len();
        let old = std::fs::metadata(PathBuf::from(&previous))
            .map(|m| m.len())
            .unwrap_or(0);
        assert!(
            latest > 0 && latest + old <= 20 * 1024 * 1024 + 64 * 1024,
            "{latest} + {old}"
        );
        assert!(std::fs::read(&log).unwrap().ends_with(b"LAST-LINE\n"));
    }

    async fn a_server_started_with_a_redirect_returns_at_once(sup: bool) {
        let dir = tempfile::tempdir().unwrap();
        let sb = sb(&dir, sup);
        let tools = coding(&sb);
        // Without a redirect it must not block either: the pipe is drained. The job waits for the test, so a call
        // that answers did not wait for the job.
        let job = "(n=0; while [ ! -e release ] && [ $n -lt 1200 ]; do sleep 0.1; n=$((n+1)); done; echo late) &\necho up";
        let call = bash(&tools, json!({ "command": job }));
        let _ = tokio::time::timeout(Duration::from_secs(60), call)
            .await
            .expect("the call waited for its background job")
            .unwrap();
        // The job outlives the call: wait for its last line, so it is done writing to the
        // output folder before the test removes that folder.
        let jobs = sb.output_folder().unwrap().join("jobs");
        let deadline = Instant::now() + Duration::from_secs(20);
        let finished = || {
            std::fs::read_dir(&jobs)
                .into_iter()
                .flatten()
                .flatten()
                .any(|entry| {
                    std::fs::read_to_string(entry.path()).is_ok_and(|log| log.contains("late"))
                })
        };
        assert!(!finished(), "the job ended before the test let it");
        std::fs::write(dir.path().join("release"), "").unwrap();
        while !finished() {
            assert!(
                Instant::now() < deadline,
                "the background job never finished"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[tokio::test]
    async fn environment_credentials_and_defaults_process_group() {
        environment_credentials_and_defaults(false).await
    }

    #[tokio::test]
    async fn environment_credentials_and_defaults_supervisor() {
        environment_credentials_and_defaults(true).await
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[tokio::test]
    async fn exit_notes_cwd_and_variants_process_group() {
        exit_notes_cwd_and_variants(false).await
    }

    #[tokio::test]
    async fn exit_notes_cwd_and_variants_supervisor() {
        exit_notes_cwd_and_variants(true).await
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[tokio::test]
    async fn git_identity_fallback_is_set_only_when_none_exists_process_group() {
        git_identity_fallback_is_set_only_when_none_exists(false).await
    }

    #[tokio::test]
    async fn git_identity_fallback_is_set_only_when_none_exists_supervisor() {
        git_identity_fallback_is_set_only_when_none_exists(true).await
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_stops_the_call_and_returns_its_output_process_group() {
        timeout_stops_the_call_and_returns_its_output(false).await
    }

    #[tokio::test]
    async fn timeout_stops_the_call_and_returns_its_output_supervisor() {
        timeout_stops_the_call_and_returns_its_output(true).await
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_stops_background_commands_of_the_same_call_but_not_earlier_jobs_process_group()
    {
        timeout_stops_background_commands_of_the_same_call_but_not_earlier_jobs(false).await
    }

    #[tokio::test]
    async fn timeout_stops_background_commands_of_the_same_call_but_not_earlier_jobs_supervisor() {
        timeout_stops_background_commands_of_the_same_call_but_not_earlier_jobs(true).await
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[tokio::test]
    async fn output_over_the_cap_is_trimmed_and_the_file_holds_every_byte_process_group() {
        output_over_the_cap_is_trimmed_and_the_file_holds_every_byte(false).await
    }

    #[tokio::test]
    async fn output_over_the_cap_is_trimmed_and_the_file_holds_every_byte_supervisor() {
        output_over_the_cap_is_trimmed_and_the_file_holds_every_byte(true).await
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[tokio::test]
    async fn a_large_stored_output_is_paged_to_its_last_byte_by_the_output_folder_read_process_group(
    ) {
        a_large_stored_output_is_paged_to_its_last_byte_by_the_output_folder_read(false).await
    }

    #[tokio::test]
    async fn a_large_stored_output_is_paged_to_its_last_byte_by_the_output_folder_read_supervisor()
    {
        a_large_stored_output_is_paged_to_its_last_byte_by_the_output_folder_read(true).await
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[tokio::test]
    async fn background_job_output_splits_at_the_return_of_the_call_process_group() {
        background_job_output_splits_at_the_return_of_the_call(false).await
    }

    #[tokio::test]
    async fn background_job_output_splits_at_the_return_of_the_call_supervisor() {
        background_job_output_splits_at_the_return_of_the_call(true).await
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_log_is_rotated_within_twenty_megabytes_process_group() {
        a_background_log_is_rotated_within_twenty_megabytes(false).await
    }

    #[tokio::test]
    async fn a_background_log_is_rotated_within_twenty_megabytes_supervisor() {
        a_background_log_is_rotated_within_twenty_megabytes(true).await
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_started_with_a_redirect_returns_at_once_process_group() {
        a_server_started_with_a_redirect_returns_at_once(false).await
    }

    #[tokio::test]
    async fn a_server_started_with_a_redirect_returns_at_once_supervisor() {
        a_server_started_with_a_redirect_returns_at_once(true).await
    }

    #[tokio::test]
    async fn took_note_appears_at_thirty_seconds_only() {
        let dir = tempfile::tempdir().unwrap();
        // The note is the tool's, whatever launches the shell: process groups on Unix, the supervisor on Windows.
        let sb = sb(&dir, cfg!(windows));
        let tools = coding(&sb);
        let quick = bash(&tools, json!({"command": "echo q"})).await.unwrap();
        assert!(!quick.contains("[took"));
        let slow = bash(&tools, json!({"command": "sleep 31; echo s"}))
            .await
            .unwrap();
        // The command sleeps 31 s; a loaded machine adds to that, so the note is checked by its
        // form and a lower bound, not by an exact second.
        let note = slow.rsplit('\n').next().unwrap_or_default();
        let seconds: u64 = note
            .strip_prefix("[took ")
            .and_then(|rest| rest.strip_suffix(" s]"))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no took note at the end: {slow}"));
        assert!((31..120).contains(&seconds), "{slow}");
    }

    #[tokio::test]
    async fn a_25_mb_foreground_output_is_in_the_file_and_readable_to_its_end() {
        for &sup in launchers() {
            let dir = tempfile::tempdir().unwrap();
            let s = sb(&dir, sup);
            let tools = coding(&s);
            // 25 MB in 250,000 numbered lines, the last one distinctive.
            let out = bash(&tools, json!({"command": "seq -f 'line %0.0f xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' 1 250000"})).await.unwrap();
            assert!(out.contains("characters omitted"));
            let path = s.last_output_path.lock().clone().unwrap();
            let size = std::fs::metadata(&path).unwrap().len();
            assert!(size > 20_000_000, "{size}");
            // Jump near the end with offsets and read to the last byte.
            let mut offset = 249_000usize;
            let last = loop {
                let page = s
                    .read_output_file(path.to_str().unwrap(), offset, 2_000, 0)
                    .unwrap();
                match page.rfind("[continue with offset=") {
                    Some(i) => {
                        offset = page[i..]
                            .trim_end_matches(']')
                            .rsplit('=')
                            .next()
                            .unwrap()
                            .parse()
                            .unwrap();
                    }
                    None => break page,
                }
            };
            assert!(
                last.contains("250000: line 250000 xxx"),
                "{}",
                &last[last.len().saturating_sub(100)..]
            );
        }
    }

    /// Unix only: needs `setsid(2)` (through perl, since macOS has no `setsid` command) and `pgrep`.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_tool_lists_and_ends_a_setsid_job_through_the_supervisor() {
        let dir = tempfile::tempdir().unwrap();
        let s = super::sandbox(&dir);
        let controller = s.job_controller().unwrap();
        let tools = coding(&s);
        // Numbers of this run's own, so that what an earlier run left behind is not found, and whatever still
        // runs is ended when the test is over, failed or not.
        struct EndOnDrop(String);
        impl Drop for EndOnDrop {
            fn drop(&mut self) {
                let _ = std::process::Command::new("pkill")
                    .args(["-f", &format!("sleep {}$", self.0.replace('.', "\\."))])
                    .status();
            }
        }
        let server = EndOnDrop(format!("777.{}", std::process::id()));
        let foreground = EndOnDrop(format!("778.{}", std::process::id()));
        let alive = |n: &str| {
            std::process::Command::new("pgrep")
                .args(["-f", &format!("^sleep {}$", n.replace('.', "\\."))])
                .output()
                .map(|o| !o.stdout.is_empty())
                .unwrap_or(false)
        };
        let helper = "perl -e 'use POSIX; POSIX::setsid(); exec @ARGV' --";
        // A server in its own call returns at once and is listed.
        let started = Instant::now();
        bash(
            &tools,
            json!({"command": format!("{helper} sleep {} > /dev/null 2>&1 &\necho up", server.0)}),
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        if cfg!(target_os = "linux") {
            // Linux: the subreaper adopts the server, so it is listed from the start.
            let jobs = controller.jobs().await;
            assert!(
                jobs.iter()
                    .any(|j| j.state == ish_caps::jobs::JobState::Running),
                "{jobs:?}"
            );
        }
        // The helper execs into `sleep` a moment after the call returns.
        for _ in 0..30 {
            if alive(&server.0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(alive(&server.0));
        if !cfg!(target_os = "linux") {
            // macOS: once the server has left the call's session nothing tracks it (documented);
            // before that the helper still sits in the call's group, so the check waits for it.
            let jobs = controller.jobs().await;
            assert!(
                jobs.iter()
                    .all(|j| j.state != ish_caps::jobs::JobState::Running),
                "{jobs:?}"
            );
        }
        // A later call's timeout stops its own sleep and leaves the server (tracked on Linux).
        let out = bash(
            &tools,
            json!({"command": format!("sleep {}", foreground.0), "timeout": 1}),
        )
        .await
        .unwrap();
        assert!(out.contains("timed out after 1 s"), "{out}");
        assert!(
            alive(&server.0),
            "the setsid server must survive the timeout"
        );
        assert!(!alive(&foreground.0));
        if cfg!(target_os = "linux") {
            // Tracked on Linux: listed running, and end_job stops it.
            let all = controller.jobs().await;
            let job = all
                .iter()
                .find(|j| j.state == ish_caps::jobs::JobState::Running)
                .unwrap_or_else(|| panic!("no running job: {all:?}"))
                .clone();
            controller.end_job(&job.id).await.unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while alive(&server.0) && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(!alive(&server.0), "end_job left the server running");
        } else {
            // macOS: a process that left the call's session is untracked (documented), so it
            // survives and is reported as exited from ish's point of view.
            drop(server);
        }
        controller.end_all().await;
    }

    /// The Windows counterpart: no `setsid`, so every process of a call stays in its Job Object. A server a
    /// call started is listed from the start, a later call's timeout ends only that call's own processes, and
    /// `end_job` ends the server.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_the_tool_lists_and_ends_a_background_job_through_the_supervisor() {
        let dir = tempfile::tempdir().unwrap();
        let s = super::sandbox(&dir);
        let controller = s.job_controller().unwrap();
        let tools = coding(&s);
        let hb = dir.path().join("hb");
        let started = Instant::now();
        // A server in its own call returns at once and is listed.
        bash(
            &tools,
            json!({"command": format!("{}\necho up", heartbeat(&hb))}),
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        let jobs = controller.jobs().await;
        assert!(
            jobs.iter()
                .any(|j| j.state == ish_caps::jobs::JobState::Running),
            "{jobs:?}"
        );
        // A later call's timeout stops its own sleep and leaves the earlier call's server.
        let out = bash(&tools, json!({"command": "sleep 778", "timeout": 1}))
            .await
            .unwrap();
        assert!(out.contains("timed out after 1 s"), "{out}");
        assert!(
            growing(&hb).await,
            "the earlier call's server must survive the timeout"
        );
        let all = controller.jobs().await;
        let job = all
            .iter()
            .find(|j| j.state == ish_caps::jobs::JobState::Running)
            .unwrap_or_else(|| panic!("no running job: {all:?}"))
            .clone();
        controller.end_job(&job.id).await.unwrap();
        assert!(stops_growing(&hb).await, "end_job left the server running");
        controller.end_all().await;
    }
}

mod images {
    use super::*;
    use ish_data_plane::tool_backend::ToolCallContext;
    use ish_data_plane::types::MessagePart;

    fn context() -> ToolCallContext<'static> {
        ToolCallContext {
            source_data: None,
            cancellation: None,
            trace_id: None,
            parent_span_id: None,
        }
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        image::DynamicImage::new_rgb8(w, h)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[tokio::test]
    async fn read_on_an_image_returns_a_text_part_then_an_image_part() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.png"), png(7, 5)).unwrap();
        std::fs::write(dir.path().join("t.txt"), "plain\n").unwrap();
        let sb = sandbox(&dir);
        let tools = coding(&sb);
        let read = tool(&tools, "read");
        let parts = read
            .call_parts(json!({"path": "p.png"}), context())
            .await
            .unwrap();
        assert_eq!(parts.parts.len(), 2);
        match (&parts.parts[0], &parts.parts[1]) {
            (MessagePart::Text { text }, MessagePart::Image { media_type, data }) => {
                assert!(text.contains("p.png") && text.contains("7x5"), "{text}");
                assert_eq!(media_type, "image/png");
                assert!(!data.is_empty());
            }
            other => panic!("{other:?}"),
        }
        // `call` returns the text part's content; a text file is one text part.
        assert!(read
            .call(json!({"path": "p.png"}))
            .await
            .unwrap()
            .contains("7x5"));
        let text = read
            .call_parts(json!({"path": "t.txt"}), context())
            .await
            .unwrap();
        assert_eq!(text.parts.len(), 1);
    }

    #[tokio::test]
    async fn a_corrupt_image_is_a_tool_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = png(40, 40);
        bytes.truncate(bytes.len() / 2);
        std::fs::write(dir.path().join("bad.png"), bytes).unwrap();
        let sb = sandbox(&dir);
        let tools = coding(&sb);
        let err = tool(&tools, "read")
            .call_parts(json!({"path": "bad.png"}), context())
            .await
            .unwrap_err();
        assert!(
            format!("{err:?}").contains("image could not be decoded"),
            "{err:?}"
        );
    }
}

mod output_records {
    use super::*;
    use ish_data_plane::tool_backend::{ToolCallContext, ToolOutput};

    async fn out(tools: &[Arc<dyn ToolBackend>], name: &str, args: Value) -> ToolOutput {
        let context = ToolCallContext {
            source_data: None,
            cancellation: None,
            trace_id: None,
            parent_span_id: None,
        };
        tool(tools, name).call_parts(args, context).await.unwrap()
    }

    fn text(o: &ToolOutput) -> String {
        match &o.parts[0] {
            ish_data_plane::types::MessagePart::Text { text } => text.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn call_parts_returns_the_full_output_file_as_structured_data() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let tools = coding(&sb);
        // Capped bash output.
        let big = out(
            &tools,
            "bash",
            json!({"command": "head -c 20000 /dev/zero | tr '\\0' 'x'"}),
        )
        .await;
        assert!(big.truncated);
        assert_eq!(big.omitted_chars, 20_000 - 12_000);
        assert_eq!(big.raw_bytes, 20_000);
        let path = big.raw_output_path.clone().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x".repeat(20_000));
        assert!(text(&big).contains(path.to_str().unwrap()));
        // A small bash result still has its file, not truncated; identical results get their own paths.
        let a = out(&tools, "bash", json!({"command": "echo hi"})).await;
        let b = out(&tools, "bash", json!({"command": "echo hi"})).await;
        assert!(!a.truncated && a.omitted_chars == 0);
        assert_eq!(
            std::fs::read(a.raw_output_path.as_ref().unwrap()).unwrap(),
            b"hi\n"
        );
        assert_ne!(a.raw_output_path, b.raw_output_path);
        // A small search result has no file.
        std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
        let found = out(&tools, "grep", json!({"pattern": "needle"})).await;
        assert!(found.raw_output_path.is_none() && !found.truncated);
        // A capped search result does.
        std::fs::write(
            dir.path().join("b.txt"),
            format!("needle {}\n", "y".repeat(200)).repeat(2_000),
        )
        .unwrap();
        let found = out(
            &tools,
            "grep",
            json!({"pattern": "needle", "path": "b.txt"}),
        )
        .await;
        assert!(found.truncated && found.raw_output_path.is_some());
        // The default for other tools: one text part, no record.
        let read = out(&tools, "read", json!({"path": "a.txt"})).await;
        assert!(read.raw_output_path.is_none() && read.raw_bytes == 0);
    }
}

/// A workspace with a folder `sub`, the same file names in both.
fn workspace_with_sub() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
    std::fs::write(dir.path().join("a.txt"), "in root\n").unwrap();
    std::fs::write(dir.path().join("sub/a.txt"), "in sub\n").unwrap();
    std::fs::write(dir.path().join("sub/deep/b.txt"), "in deep\n").unwrap();
    dir
}

#[tokio::test]
async fn every_tool_works_in_the_working_folder_and_the_root_stays_the_boundary() {
    let dir = workspace_with_sub();
    let own = sandbox(&dir);
    let sb = own.clone().with_working_dir("sub").unwrap();
    let tools = coding(&sb);
    let run = |name: &str, arguments: Value| {
        let tool = tool(&tools, name);
        async move { tool.call(arguments).await }
    };
    assert!(run("read", json!({"path": "a.txt"}))
        .await
        .unwrap()
        .contains("in sub"));
    assert!(run("read", json!({"path": "../a.txt"}))
        .await
        .unwrap()
        .contains("in root"));
    run("write", json!({"path": "new.txt", "content": "x"}))
        .await
        .unwrap();
    assert!(dir.path().join("sub/new.txt").is_file() && !dir.path().join("new.txt").exists());
    run(
        "edit",
        json!({"path": "a.txt", "edits": [{"old_string": "in sub", "new_string": "edited"}]}),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "in root\n"
    );
    // What a search names is a path the next call can use.
    let found = run("glob", json!({"pattern": "**/*.txt"})).await.unwrap();
    let mut found: Vec<&str> = found.lines().collect();
    found.sort_unstable();
    assert_eq!(found, ["a.txt", "deep/b.txt", "new.txt"]);
    let hits = run("grep", json!({"pattern": "in"})).await.unwrap();
    assert!(
        hits.starts_with("deep/b.txt") && !hits.contains("in root"),
        "{hits}"
    );
    let listed = run("ls", json!({})).await.unwrap();
    assert!(
        listed.contains("deep") && !listed.contains("sub"),
        "{listed}"
    );
    let above = run("glob", json!({"pattern": "*.txt", "path": ".."}))
        .await
        .unwrap();
    let above = std::path::Path::new(above.trim());
    assert!(above.is_absolute(), "{above:?}");
    assert_eq!(std::fs::read_to_string(above).unwrap(), "in root\n");
    for name in ["read", "ls", "glob", "grep"] {
        let refused = run(name, json!({"path": "../..", "pattern": "*"})).await;
        assert!(refused.is_err(), "{name}: {refused:?}");
    }
}

#[tokio::test]
async fn bash_starts_in_the_working_folder_and_its_cwd_is_relative_to_it() {
    let dir = workspace_with_sub();
    let own = sandbox(&dir);
    let sb = own.clone().with_working_dir("sub").unwrap();
    let bash = tool(&coding(&sb), "bash");
    let shown = bash.call(json!({"command": "cat a.txt"})).await.unwrap();
    assert_eq!(shown.trim(), "in sub");
    let shown = bash
        .call(json!({"command": "cat b.txt", "cwd": "deep"}))
        .await
        .unwrap();
    assert_eq!(shown.trim(), "in deep");
    let refused = bash.call(json!({"command": "pwd", "cwd": "../.."})).await;
    assert!(refused.is_err(), "{refused:?}");
    let run = sb
        .execute_process_async(
            "cat a.txt".into(),
            std::time::Duration::from_secs(20),
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(run.stdout, "in sub");
}

/// Makes `link` lead to the folder `target`: a symbolic link, or on Windows a junction, which any user may create.
fn link_to_folder(target: &std::path::Path, link: &std::path::Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J failed: {made:?}");
    }
}

#[test]
fn a_working_folder_that_is_missing_a_file_or_outside_is_refused() {
    let dir = workspace_with_sub();
    let outside = tempfile::tempdir().unwrap();
    let sb = sandbox(&dir);
    let far = outside.path().to_string_lossy().into_owned();
    link_to_folder(outside.path(), &dir.path().join("out"));
    link_to_folder(&dir.path().join("sub"), &dir.path().join("in"));
    let through = sb.clone().with_working_dir("in").unwrap();
    assert_eq!(through.working_dir(), sb.root_dir.join("sub"));
    for cwd in ["missing", "a.txt", "..", "sub/../..", &far, "out"] {
        let error = sb.clone().with_working_dir(cwd).unwrap_err();
        assert!(error.contains(cwd), "{error}");
    }
    let sub = dir.path().join("sub").to_string_lossy().into_owned();
    for cwd in ["sub", "./sub/deep/..", &sub] {
        let set = sb.clone().with_working_dir(cwd).unwrap();
        assert_eq!(set.working_dir(), sb.root_dir.join("sub"));
    }
    // A list of allowed folders: any of them may hold it.
    let roots = [dir.path(), outside.path()];
    assert!(ish_caps::os_sandbox::working_dir_in(&roots, &far).is_ok());
    assert!(ish_caps::os_sandbox::working_dir_in(&roots[..1], &far).is_err());
    assert!(ish_caps::os_sandbox::working_dir_in(&[], &far).is_err());
}
