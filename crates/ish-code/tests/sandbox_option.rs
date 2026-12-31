//! `--sandbox` and `ISH_SANDBOX`: what each command's agent runs `bash` under.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

mod common_sandbox;
use common_sandbox::*;
use ish_caps::confine::{self, SandboxMode};
use ish_code::cli::agent_options;
use serde_json::json;

/// Whether this machine confines commands; says so when not.
fn confines() -> bool {
    match confine::status().reason {
        None => true,
        Some(reason) => {
            assert!(
                std::env::var_os("ISH_REQUIRE_CONFINEMENT").is_none_or(|v| v != "1"),
                "{reason}"
            );
            println!("not run here: {reason}");
            false
        }
    }
}

#[test]
fn sessions_are_confined_unless_told_otherwise_and_one_shot_runs_when_told() {
    let mode = |args: &[&str], variable: Option<&str>| resolved(args, variable).map(|(_, _, m)| m);
    for command in ["code", "serve-acp", "serve-mcp"] {
        assert_eq!(mode(&[command], None).unwrap(), SandboxMode::Workspace);
        assert_eq!(
            mode(&[command, "--sandbox", "off"], None).unwrap(),
            SandboxMode::Off
        );
        // Being in a container is no reason to run without.
        let isolated = mode(&[command, "--isolated=force"], None).unwrap();
        assert_eq!(isolated, SandboxMode::Workspace);
    }
    let network = SandboxMode::WorkspaceNetwork;
    assert_eq!(mode(&["run", "go"], None).unwrap(), SandboxMode::Off);
    assert_eq!(
        mode(&["run", "go"], Some("workspace_network")).unwrap(),
        network
    );
    let both = mode(&["run", "go", "--sandbox=workspace"], Some("off"));
    assert_eq!(both.unwrap(), SandboxMode::Workspace, "the flag wins");
    let error = mode(&["run", "go", "--sandbox", "yes"], None).unwrap_err();
    assert!(error.contains("workspace_network"), "{error}");
}

#[tokio::test]
async fn a_confined_session_writes_in_the_workspace_alone_also_when_isolated() {
    if !confines() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let script = "echo x > in; echo x > ../out";
    for args in [&["code"][..], &["code", "--isolated=force"]] {
        let (text, warning) = bash(args, &work, script).await;
        assert_eq!(warning, None);
        assert!(
            work.join("in").exists() && !dir.path().join("out").exists(),
            "{args:?}: {text}"
        );
        assert!(text.contains("`--sandbox` or `ISH_SANDBOX`"), "{text}");
    }
    bash(&["code", "--sandbox", "off"], &work, script).await;
    assert!(dir.path().join("out").exists());
}

/// The folder given with `--config-dir` holds sessions and settings: closed under `--isolated` too.
#[tokio::test]
async fn the_config_folder_is_closed_to_the_tools_of_an_isolated_run() {
    let dir = tempfile::tempdir().unwrap();
    let (work, config) = (dir.path().join("work"), dir.path().join("config"));
    std::fs::create_dir(&config).unwrap();
    std::fs::write(config.join("sessions.db"), "secret").unwrap();
    let config = config.to_str().unwrap();
    let args = ["run", "go", "--isolated=force", "--config-dir", config];
    let read = json!({"path": format!("{config}/sessions.db")});
    let (text, _) = call(&args, &work, "read", read).await;
    assert!(
        text.contains("ish's own folders") && !text.contains("secret"),
        "{text}"
    );
}

/// So are the logs and the database, with the files SQLite keeps beside it, also when named from here.
#[tokio::test]
async fn the_logs_and_the_database_are_closed_too() {
    let here = std::env::current_dir().unwrap();
    let dir = tempfile::tempdir_in(&here).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(dir.path().join("logs")).unwrap();
    for name in ["logs/run.log", "run.db", "run.db-wal"] {
        std::fs::write(dir.path().join(name), "secret").unwrap();
    }
    let relative = dir.path().strip_prefix(&here).unwrap().to_str().unwrap();
    let (logs, db) = (format!("{relative}/logs"), format!("{relative}/run.db"));
    let options = [
        "run",
        "go",
        "--isolated=force",
        "--log-dir",
        &logs,
        "--db",
        &db,
    ];
    let (options, settings, _) = resolved(&options, None).unwrap();
    let options = agent_options(&options, &settings);
    let sandbox = ish_caps::LocalSandbox::new(work.to_str().unwrap())
        .with_isolated(true)
        .with_own_folders(options.own_folders);
    for name in ["logs/run.log", "run.db", "run.db-wal"] {
        let error = sandbox.tool_path(dir.path().join(name).to_str().unwrap());
        assert!(error.unwrap_err().contains("ish's own folders"), "{name}");
    }
}

/// The files SQLite may read beside a database in the workspace are there before a command could make them, and
/// stay when the store closes: a background job may still run then.
#[tokio::test]
async fn a_database_in_the_workspace_has_all_its_files() {
    if !confines() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().canonicalize().unwrap().join("work");
    std::fs::create_dir(&work).unwrap();
    let db = work.join("run.db");
    let args = ["code", "--db", db.to_str().unwrap()];
    let (options, settings, _) = resolved(&args, None).unwrap();
    let mut options = agent_options(&options, &settings);
    let output = dir.path().join("output");
    options.output_dir = Some(output.clone());
    let sides = ["", "-wal", "-shm", "-journal"].map(|end| work.join(format!("run.db{end}")));
    // Twice: the second time the files of the first are there.
    for _ in 0..2 {
        let model = std::sync::Arc::new(ish_models::MockModel::new(vec![]));
        let agent = ish_code::agent::create_coding_agent(model, &work, options.clone()).unwrap();
        assert!(sides.iter().all(|file| file.exists()));
        // Linux without a mount namespace keeps no file of a writable folder: then ish says that these are open.
        let writes = confine::ConfinementSettings {
            folders: vec![work.clone()],
            ..Default::default()
        };
        let limits = confine::describe(&writes, &options.own_folders).1.limits;
        let open = limits.contains(&confine::Limit::CredentialsReadable);
        assert_eq!(open, !confine::keeps_files(), "{limits:?}");
        if open {
            return;
        }
        let bash = &agent.runner().tools["bash"];
        let script = "for end in '' -wal -shm -journal; do echo planted > run.db$end; done; true";
        bash.call(serde_json::json!({"command": script}))
            .await
            .unwrap();
        drop(agent);
        for file in &sides {
            let content = std::fs::read(file).unwrap_or_else(|e| panic!("{file:?}: {e}"));
            let planted = content.windows(7).any(|part| part == b"planted");
            assert!(!planted, "{file:?}");
        }
        assert_eq!(std::fs::read(&sides[3]).unwrap(), b"");
    }
    // The database is a sound one all along.
    let file = sides[0].to_str().unwrap();
    ish_storage::wal::SqliteWalLogger::new(file).unwrap();
}

/// A session says how its commands are confined, and leaves no temporary folder; the stored outputs stay.
#[tokio::test]
async fn a_confined_session_says_so_and_cleans_up() {
    if !confines() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (options, settings, _) = resolved(&["code"], None).unwrap();
    let mut options = agent_options(&options, &settings);
    let output = dir.path().join("output");
    options.output_dir = Some(output.clone());
    let model = std::sync::Arc::new(ish_models::MockModel::new(vec![]));
    let work = dir.path().join("work");
    let agent =
        ish_code::agent::create_coding_agent(model.clone(), &work, options.clone()).unwrap();
    let notice = agent.sandbox_notice.clone().unwrap();
    assert!(
        notice.contains("without network") && notice.contains("--sandbox"),
        "{notice}"
    );
    // What a command can change in the workspace all the same, and what helps, only where that is so.
    for part in [
        "git's settings and hooks",
        "ish's settings",
        "unprivileged user namespaces",
    ] {
        assert_eq!(
            notice.contains(part),
            !confine::keeps_files(),
            "{part}: {notice}"
        );
    }
    std::fs::create_dir_all(output.join("tmp/left")).unwrap();
    std::fs::write(output.join("bash-1.out"), "x").unwrap();
    agent.remove_temp_dir();
    assert!(!output.join("tmp").exists() && output.join("bash-1.out").exists());
    // An isolated run's jobs outlive it, and use the folder.
    options.isolated = true;
    std::fs::create_dir(output.join("tmp")).unwrap();
    let agent =
        ish_code::agent::create_coding_agent(model.clone(), &work, options.clone()).unwrap();
    agent.remove_temp_dir();
    assert!(output.join("tmp").exists());
    options.sandbox = SandboxMode::Off;
    let agent = ish_code::agent::create_coding_agent(model, &work, options).unwrap();
    assert_eq!(agent.sandbox_notice, None);
}
