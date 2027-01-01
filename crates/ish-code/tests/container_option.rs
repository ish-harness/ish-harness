//! `--sandbox container` and `container_network`: what the agent of each command asks of the container engine, and that
//! nothing runs on this machine when there is no container. A copy of this program stands in for `docker`
//! (`ish-caps/tests/support/stand_in_engine.rs`), found through `PATH` as a real one is. It isolates nothing: that a
//! place is not reachable is shown by what is mounted.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[path = "../../ish-caps/tests/support/stand_in_engine.rs"]
mod engine;

use ish_code::cli::parse_options_from;
use ish_data_plane::types::{ModelResponse, ToolCall};
use ish_models::MockModel;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const KEY: &str = "ISH_TEST_CONTAINER_OPTION_KEY";

/// The folders of one test, and the engine as it is at its start: no call, no container.
struct Place {
    root: PathBuf,
    engine: PathBuf,
    /// The project folder.
    work: PathBuf,
}

impl Place {
    fn new(name: &str, engine: &Path) -> Self {
        for entry in std::fs::read_dir(engine).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                std::fs::remove_dir_all(path).unwrap();
            } else if path.file_stem() != Some("docker".as_ref()) {
                std::fs::remove_file(path).unwrap();
            }
        }
        let root = engine.parent().unwrap().join(name);
        std::fs::create_dir_all(root.join("work")).unwrap();
        Place {
            work: root.join("work"),
            root,
            engine: engine.to_path_buf(),
        }
    }

    fn work(&self) -> PathBuf {
        self.work.clone()
    }

    fn at(&self, name: &str) -> String {
        self.root.join(name).to_string_lossy().into_owned()
    }

    /// The calls of the engine named `subcommand`, each as its arguments.
    fn calls(&self, subcommand: &str) -> Vec<Vec<String>> {
        let log = std::fs::read_to_string(self.engine.join("log")).unwrap_or_default();
        let calls = log.lines().map(|line| serde_json::from_str(line).unwrap());
        calls
            .filter(|call: &Vec<String>| call[0] == subcommand)
            .collect()
    }

    fn containers(&self) -> usize {
        std::fs::read_dir(self.engine.join("containers")).map_or(0, Iterator::count)
    }

    /// A command that would leave a file on this machine if it ran here.
    fn telltale(&self) -> (Value, PathBuf) {
        let file = self.work().join("ran");
        (json!({"command": "echo x > ran"}), file)
    }

    /// `ish code run` with one call of `tool`: its exit code and its result.
    async fn run(&self, extra: &[&str], tool: &str, arguments: Value) -> (i32, Value) {
        let logs = self.at("logs");
        let mut args = vec!["run", "go", "--output-format", "json"];
        if !extra.contains(&"--log-dir") {
            args.extend(["--log-dir", logs.as_str()]);
        }
        args.extend(extra);
        let options = parse_options_from(self.with_settings(&args).into_iter()).unwrap();
        let logs = options.flags.log_dir.clone().unwrap();
        let model = Arc::new(MockModel::new(vec![call(tool, arguments), text("done")]));
        let code = ish_code::headless::run_with_model(options, Some(model), &env).await;
        let result = std::fs::read_to_string(logs.join("result.json")).unwrap_or_default();
        (code, serde_json::from_str(&result).unwrap_or_default())
    }

    fn with_settings(&self, args: &[&str]) -> Vec<String> {
        let work = self.work().to_string_lossy().into_owned();
        let settings = [
            "--workspace",
            &work,
            "--model",
            "stub",
            "--api-key-env",
            KEY,
        ];
        args.iter()
            .chain(&settings)
            .map(|a| a.to_string())
            .collect()
    }
}

fn env(name: &str) -> Option<String> {
    (name == KEY).then(|| "fake-key-for-the-container-test".into())
}

fn reply(content: Option<&str>, tool_calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        content: content.map(str::to_owned),
        tool_calls,
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: Some("mock".into()),
        model: Some("mock".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }
}

fn text(content: &str) -> ModelResponse {
    reply(Some(content), vec![])
}

fn call(tool: &str, arguments: Value) -> ModelResponse {
    let call = ToolCall {
        id: "c1".into(),
        name: tool.into(),
        arguments,
    };
    reply(None, vec![call])
}

/// The folders of this machine a `run` of the engine mounts.
fn mounted(run: &[String]) -> Vec<PathBuf> {
    let mounts = run.windows(2).filter(|pair| pair[0] == "--mount");
    let source = |mount: &str| {
        let part = mount
            .split(',')
            .find_map(|part| part.strip_prefix("source="));
        part.map(PathBuf::from)
    };
    mounts.filter_map(|pair| source(&pair[1])).collect()
}

/// A `run` is given the project folder to write in, and its `.ish`, which was not there, only to read.
fn assert_mounts(place: &Place, run: &[String]) {
    let protected = place.work().join(".ish");
    assert_eq!(mounted(run), [place.work(), protected.clone()]);
    let mounts = run.windows(2).filter(|pair| pair[0] == "--mount");
    let read_only: Vec<_> = mounts
        .map(|pair| pair[1].split(',').any(|part| part == "readonly"))
        .collect();
    assert_eq!(read_only, [false, true], "{run:?}");
    assert!(!protected.exists(), "the folder made for it goes with it");
}

async fn a_run_works_in_one_container(place: Place) {
    let (command, made) = place.telltale();
    let (code, result) = place
        .run(&["--sandbox", "container"], "bash", command)
        .await;
    assert_eq!(code, 0, "{result}");
    assert!(made.exists(), "the project folder is mounted");
    let runs = place.calls("run");
    assert_eq!(runs.len(), 1);
    assert!(runs[0].contains(&ish_code::container::DEFAULT_IMAGE.to_string()));
    let network = runs[0].windows(2).any(|pair| pair == ["--network", "none"]);
    assert!(network, "{:?}", runs[0]);
    assert!(!place.calls("exec").is_empty());
    assert_eq!(place.containers(), 0, "it goes with the run");
    assert_mounts(&place, &runs[0]);

    let network = [
        "--sandbox",
        "container_network",
        "--sandbox-image",
        "node:22",
    ];
    let write = json!({"path": "written.txt", "content": "text"});
    let (code, _) = place.run(&network, "write", write).await;
    assert_eq!(code, 0);
    let written = std::fs::read_to_string(place.work().join("written.txt")).unwrap();
    assert_eq!(written, "text");
    let run = place.calls("run").pop().unwrap();
    assert!(run.contains(&"node:22".to_string()));
    assert!(
        !run.windows(2).any(|pair| pair == ["--network", "none"]),
        "{run:?}"
    );
}

async fn without_an_engine_nothing_runs(place: Place) {
    std::fs::write(place.engine.join("down"), "").unwrap();
    let (command, made) = place.telltale();
    let (code, result) = place
        .run(&["--sandbox", "container"], "bash", command.clone())
        .await;
    assert_eq!(code, ish_code::headless::EXIT_CONFIG);
    assert!(
        result.to_string().contains("sandbox_unavailable"),
        "{result}"
    );
    // The commands that build one agent for a person or a program end the same way.
    let cases = place.at("cases.jsonl");
    std::fs::write(&cases, "{\"input\": \"go\"}\n").unwrap();
    for (args, input) in [(vec!["eval", &cases], ""), (vec!["code"], "go\n")] {
        let args = [args, vec!["--sandbox", "container"]].concat();
        let options = parse_options_from(place.with_settings(&args).into_iter()).unwrap();
        let model = Arc::new(MockModel::new(vec![
            call("bash", command.clone()),
            text("done"),
        ]));
        let input = std::io::Cursor::new(input);
        let code = ish_code::cli::run_with_model(options, Some(model), input, Arc::new(env)).await;
        assert_ne!(code, 0);
    }
    assert!(!made.exists());
    assert!(place.calls("exec").is_empty() && place.calls("run").is_empty());
}

async fn a_run_that_cannot_begin_its_trajectory_removes_its_container(place: Place) {
    // A folder is where the file is to be written.
    let trajectory = place.at("taken");
    std::fs::create_dir(&trajectory).unwrap();
    let (command, made) = place.telltale();
    let args = ["--sandbox", "container", "--trajectory", &trajectory];
    let (code, result) = place.run(&args, "bash", command).await;
    assert_eq!(code, ish_code::headless::EXIT_CONFIG, "{result}");
    assert!(result.to_string().contains("trajectory"), "{result}");
    assert_eq!(place.calls("run").len(), 1, "it had started");
    assert_eq!(place.containers(), 0, "it goes with the run");
    assert!(!made.exists());
}

/// Where `ish code` keeps the user's sessions, logins, logs and outputs is never mounted: neither it, nor a folder
/// that holds it, nor one in it.
async fn the_private_folders_are_not_reachable(place: Place) {
    let inside = |name: &str| place.work().join(name).to_string_lossy().into_owned();
    let (command, made) = place.telltale();
    // In the project folder they would be in the container, whether they are there yet or not.
    for (option, name, there) in [
        ("--config-dir", "config", true),
        ("--config-dir", "config-to-come", false),
        ("--log-dir", "own-logs", false),
        ("--db", "own.db", false),
    ] {
        if there {
            std::fs::create_dir_all(inside(name)).unwrap();
        }
        let path = inside(name);
        let args = ["--sandbox", "container", option, path.as_str()];
        let (code, result) = place.run(&args, "bash", command.clone()).await;
        assert_eq!(code, ish_code::headless::EXIT_CONFIG, "{option} {name}");
        assert!(
            result.to_string().contains("ish keeps for you"),
            "{option}: {result}"
        );
    }
    assert!(place.calls("run").is_empty() && !made.exists());

    let private = [
        ("--config-dir", place.at("config")),
        ("--log-dir", place.at("logs")),
        ("--db", place.at("own.db")),
    ];
    let mut args = vec!["--sandbox", "container"];
    args.extend(
        private
            .iter()
            .flat_map(|(option, path)| [*option, path.as_str()]),
    );
    let (code, result) = place.run(&args, "bash", command).await;
    assert_eq!(code, 0, "{result}");
    let mut kept: Vec<PathBuf> = private.iter().map(|(_, path)| path.into()).collect();
    kept.push(std::env::var_os("ISH_CONFIG_DIR").unwrap().into());
    kept.push(ish_caps::user_temp_dir("tool-output"));
    kept.push(ish_caps::user_temp_dir("code-jobs"));
    let run = place.calls("run").pop().unwrap();
    assert!(!mounted(&run).is_empty());
    for source in mounted(&run) {
        for kept in &kept {
            let kept = ish_caps::confine::settled(kept);
            assert!(
                !kept.starts_with(&source) && !source.starts_with(&kept),
                "{source:?} {kept:?}"
            );
        }
    }
    // Nor does the container hear of them.
    for (_, path) in &private {
        assert!(!run.iter().any(|part| part.contains(path)), "{run:?}");
    }
}

/// The keys and logins in the user's home folder are mounted neither by themselves nor with a folder that holds them.
async fn the_users_keys_are_not_reachable(mut place: Place) {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let command = json!({"command": "echo x > ran"});
    for (folder, holds) in [
        (".ssh", "your keys and logins"),
        (".config", "your keys and logins"),
        // It holds those and ish's own files: the first one found is named.
        ("", "would give the sandbox"),
    ] {
        place.work = home.join(folder);
        let (code, result) = place
            .run(&["--sandbox", "container"], "bash", command.clone())
            .await;
        assert_eq!(code, ish_code::headless::EXIT_CONFIG, "{folder}: {result}");
        assert!(result.to_string().contains(holds), "{folder}: {result}");
        assert!(!place.work.join("ran").exists());
    }
    assert!(place.calls("run").is_empty());
    place.work = home.join("project");
    let (code, result) = place
        .run(&["--sandbox", "container"], "bash", command)
        .await;
    assert_eq!(code, 0, "{result}");
}

/// No request: the user writes it into the settings file while the server runs.
const ASK_FOR_A_CONTAINER: &str = "ask for a container";

/// `serve-acp` over a byte stream: the answers to `requests`, one after the other.
async fn acp(place: &Place, extra: &[&str], command: &Value, requests: &[&str]) -> Vec<Value> {
    let config = place.at("config");
    let args = [&["serve-acp", "--config-dir", &config], extra].concat();
    let options = parse_options_from(place.with_settings(&args).into_iter()).unwrap();
    let model = Arc::new(MockModel::new(vec![
        call("bash", command.clone()),
        text("done"),
    ]));
    let (client, server) = tokio::io::duplex(1 << 20);
    let (read, write) = tokio::io::split(server);
    let serving = tokio::spawn(async move {
        ish_code::acp::serve_with_model(read, write, &options, Arc::new(env), model).await
    });
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    let (mut answers, mut session) = (Vec::<Value>::new(), Value::Null);
    for (id, method) in ["initialize"].iter().chain(requests).enumerate() {
        if *method == ASK_FOR_A_CONTAINER {
            std::fs::create_dir_all(&config).unwrap();
            let asked = json!({"sandbox": "container"}).to_string();
            std::fs::write(Path::new(&config).join("settings.json"), asked).unwrap();
            continue;
        }
        let params = match *method {
            "initialize" => json!({"protocolVersion": 1, "clientCapabilities": {}}),
            "session/new" => json!({"cwd": place.work(), "mcpServers": []}),
            _ => json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]}),
        };
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        let answer = loop {
            let line = tokio::time::timeout(Duration::from_secs(60), lines.next_line());
            let line = line.await.expect("an answer").unwrap().expect("a line");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == json!(id) && message.get("method").is_none() {
                break message;
            }
        };
        if let Some(id) = answer["result"].get("sessionId") {
            session = id.clone();
        }
        answers.push(answer);
    }
    write.shutdown().await.unwrap();
    drop((write, lines));
    serving.await.unwrap().unwrap();
    answers
}

async fn a_served_session_works_in_its_container(place: Place) {
    let (command, made) = place.telltale();
    let turn = ["session/new", "session/prompt"];
    let answers = acp(&place, &["--sandbox", "container"], &command, &turn).await;
    assert_eq!(
        answers[2]["result"]["stopReason"], "end_turn",
        "{answers:?}"
    );
    let runs = place.calls("run");
    assert_eq!(runs.len(), 1);
    assert!(made.exists() && !place.calls("exec").is_empty());
    assert_eq!(place.containers(), 0, "it goes with its session");
    assert_mounts(&place, &runs[0]);
}

async fn the_users_settings_file_asks_for_a_container(place: Place) {
    let config = place.root.join("config");
    std::fs::create_dir_all(&config).unwrap();
    let file = config.join("settings.json");
    let asked = json!({"sandbox": "container_network", "sandbox_image": "node:22"});
    std::fs::write(&file, asked.to_string()).unwrap();
    let (command, made) = place.telltale();
    let turn = ["session/new", "session/prompt"];
    acp(&place, &[], &command, &turn).await;
    let run = place.calls("run").pop().expect("a container");
    assert!(run.contains(&"node:22".to_string()) && made.exists());
    // The flag goes before the file.
    let runs = place.calls("run").len();
    acp(&place, &["--sandbox", "off"], &command, &turn).await;
    assert_eq!(place.calls("run").len(), runs);
}

/// The server has no container to give, and the commands do not run on this machine in its place.
async fn a_container_asked_for_later_ends_new_sessions(place: Place) {
    let (command, made) = place.telltale();
    let turn = [ASK_FOR_A_CONTAINER, "session/new"];
    let answers = acp(&place, &[], &command, &turn).await;
    let refused = answers[1]["error"].to_string();
    assert!(
        refused.contains("asks for the sandbox 'container'"),
        "{refused}"
    );
    assert!(!made.exists());
}

macro_rules! tests {
    ($engine:expr, $($name:ident),+) => {
        vec![$((stringify!($name), {
            let engine = $engine.to_path_buf();
            Box::new(move || {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                runtime.block_on($name(Place::new(stringify!($name), &engine)));
            }) as Box<dyn FnOnce() + std::panic::UnwindSafe>
        })),+]
    };
}

fn main() {
    let own = std::env::current_exe().unwrap();
    if own.file_stem() == Some("docker".as_ref()) {
        return engine::main();
    }
    // `cargo nextest` lists a test program's tests (none of these is ignored) and then runs each by its name
    let listing = std::env::args().any(|arg| arg == "--list");
    if listing && std::env::args().any(|arg| arg == "--ignored") {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let root = ish_data_plane::paths::canonicalize(home.path()).unwrap();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let program = if cfg!(windows) {
        "docker.exe"
    } else {
        "docker"
    };
    std::fs::copy(&own, bin.join(program)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::iter::once(bin.clone()).chain(std::env::split_paths(&path));
    std::env::set_var("PATH", std::env::join_paths(path).unwrap());
    std::env::set_var("ISH_CONFIG_DIR", root.join("data"));
    let user = root.join("home");
    for folder in [".ssh", ".config/gh", "project"] {
        std::fs::create_dir_all(user.join(folder)).unwrap();
    }
    // every variable the user's data folder is found with, so that a command given no store keeps its sessions here
    for (name, folder) in [
        ("HOME", user.clone()),
        ("USERPROFILE", user.clone()),
        ("APPDATA", user.join("AppData").join("Roaming")),
        ("XDG_DATA_HOME", user.join(".local").join("share")),
    ] {
        std::env::set_var(name, folder);
    }

    let wanted = std::env::args().skip(1).find(|arg| !arg.starts_with('-'));
    let mut failed = 0;
    for (name, test) in tests!(
        bin,
        a_run_works_in_one_container,
        a_run_that_cannot_begin_its_trajectory_removes_its_container,
        without_an_engine_nothing_runs,
        the_private_folders_are_not_reachable,
        the_users_keys_are_not_reachable,
        a_served_session_works_in_its_container,
        the_users_settings_file_asks_for_a_container,
        a_container_asked_for_later_ends_new_sessions
    ) {
        if listing {
            println!("{name}: test");
            continue;
        }
        if wanted.as_ref().is_some_and(|wanted| !name.contains(wanted)) {
            continue;
        }
        let passed = std::panic::catch_unwind(test).is_ok();
        println!("test {name} ... {}", if passed { "ok" } else { "FAILED" });
        failed += i32::from(!passed);
    }
    drop(home);
    std::process::exit(failed.min(1));
}
