//! The key `ish code login` stored stays out of everything `ish code` writes and starts: its
//! output, ACP messages, logs, session storage, trajectories, stored tool outputs, and the
//! environment and arguments of its processes. Drives the built `ish` binary with the stub model;
//! ACP messages of both directions are checked against the vendored schema.
//!
//! Every test ends by looking in each file of its scratch folder but `credentials.json` and [`BARE`]. The temp
//! folder of `ish` is in it too, so job logs are looked at as well; a session's stored tool outputs are
//! beside its store, in `config`.

mod support;

use ish_data_plane::acp::schema::{Direction, Validator};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;
use support::*;

/// Has characters that JSON, percent-encoding and the base64 alphabets write differently.
const KEY: &str = "kx7+Qm/leak~test?9f3c1a7e5b2d=/Zz&8Lw";

/// The file of the workspace that holds the key, for a test whose commands print it.
const BARE: &str = "bare.txt";

/// A word of the stub's error replies: where it is, the reply's text was.
const REPLY_WORD: &str = "stub-reply-text";

fn base64(bytes: &[u8], last: &[u8; 2]) -> String {
    let mut alphabet: Vec<u8> = (b'A'..=b'Z')
        .chain(b'a'..=b'z')
        .chain(b'0'..=b'9')
        .collect();
    alphabet.extend(last);
    let mut out = String::new();
    for group in bytes.chunks(3) {
        let bits = group
            .iter()
            .fold(0u32, |bits, byte| bits << 8 | u32::from(*byte))
            << (8 * (3 - group.len()));
        for at in 0..=group.len() {
            out.push(char::from(alphabet[(bits >> (18 - 6 * at)) as usize & 63]));
        }
    }
    out
}

fn percent_encoded(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// The texts that would give the key away: both ends of it (so also the whole key and a cut
/// one), and the key as base64, percent-encoded and as JSON with `/` escaped.
fn forms() -> Vec<String> {
    let percent = percent_encoded(KEY);
    let mut forms = vec![
        KEY[..12].to_string(),
        KEY[KEY.len() - 12..].to_string(),
        percent.replace("%2B", "%2b").replace("%2F", "%2f"),
        percent,
        KEY.replace('/', "\\/"),
        // the start of the key after the padding of a long reply: a message cut inside the key,
        // where only a few of its characters are kept
        format!(".{}", &KEY[..5]),
    ];
    for last in [b"+/", b"-_"] {
        // base64 depends on where in the encoded text the key begins: the characters that hold
        // bits of the key alone
        for before in 0..3 {
            let mut bytes = vec![0; before];
            bytes.extend(KEY.as_bytes());
            let whole = bytes.len() * 8 / 6;
            forms.push(base64(&bytes, last)[(before * 8).div_ceil(6)..whole].to_string());
        }
    }
    forms
}

/// The form of the key that `bytes` hold.
fn leak(bytes: &[u8]) -> Option<String> {
    forms().into_iter().find(|form| holds(bytes, form.as_str()))
}

fn holds(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[track_caller]
fn assert_clean(what: &str, bytes: &[u8]) {
    if let Some(form) = leak(bytes) {
        panic!(
            "the key is in {what}, as {form}:\n{}",
            String::from_utf8_lossy(bytes)
        );
    }
}

fn files(folder: &Path, found: &mut Vec<PathBuf>) {
    let entries = match std::fs::read_dir(folder) {
        // a running ish removes folders
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        entries => entries.unwrap(),
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            files(&entry.path(), found);
        } else {
            found.push(entry.path());
        }
    }
}

#[cfg(not(windows))]
fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(path)
}

/// The file's bytes. Windows lets nobody read the bytes another process has locked, as a running ish locks a few
/// of its store's index: those alone are 0 here, and every other byte is read.
#[cfg(windows)]
fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::os::windows::fs::FileExt;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    let locked = |error: &std::io::Error| error.raw_os_error() == Some(ERROR_LOCK_VIOLATION);
    match std::fs::read(path) {
        Err(error) if locked(&error) => {}
        done => return done,
    }
    let file = std::fs::File::open(path)?;
    let mut bytes = vec![0; file.metadata()?.len() as usize];
    let mut unread = 0;
    for (at, byte) in bytes.iter_mut().enumerate() {
        match file.seek_read(std::slice::from_mut(byte), at as u64) {
            Err(error) if locked(&error) => unread += 1,
            done => drop(done?),
        }
    }
    assert!(unread <= 8, "{unread} locked bytes in {}", path.display());
    Ok(bytes)
}

/// Every regular file of the scratch folder but the key files, with what it holds.
fn contents(dir: &Scratch) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    files(&dir.0, &mut found);
    let stored = [
        dir.path("config").join("credentials.json"),
        dir.path("ws").join(BARE),
    ];
    found
        .into_iter()
        // reading a pipe would wait
        .filter(|path| !stored.contains(path) && path.is_file())
        .filter_map(|path| match read(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            read => Some((path, read.unwrap())),
        })
        .collect()
}

/// Looks for the key in every file; each of `expected` must be in some file whose path has the
/// text it is paired with, so the place was written and looked at.
#[track_caller]
fn assert_files_clean(dir: &Scratch, expected: &[(&str, &str)]) {
    let contents = contents(dir);
    for (path, bytes) in &contents {
        assert_clean(&path.display().to_string(), bytes);
        assert_clean("a file name", path.to_string_lossy().as_bytes());
    }
    // `expected` is written with `/` on every system
    let written = |path: &Path| path.to_string_lossy().replace('\\', "/");
    for (name, text) in expected {
        assert!(
            contents
                .iter()
                .any(|(path, bytes)| written(path).contains(name) && holds(bytes, text)),
            "no file {name} with {text}: {:?}",
            contents.iter().map(|(path, _)| path).collect::<Vec<_>>()
        );
    }
}

/// `ish code <command>` with the flags every invocation of one test shares. No key variable, but
/// variables that hold the stored key under other names, and one beside each that does not.
/// `XDG_*` are among the few variables a child gets when ish is not isolated.
fn ish_code(dir: &Scratch, stub: &Stub, command: &str) -> Command {
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    std::fs::create_dir_all(dir.path("tmp")).unwrap();
    let mut cmd = ish(&dir.path("home"));
    cmd.env_remove("STUB_KEY")
        .env("A_COPY", KEY)
        .env("XDG_COPY", KEY)
        .env("XDG_HEADER", format!("Authorization: Bearer {KEY}"))
        .env("A_PLAIN", "a-plain-value")
        .env("XDG_PLAIN", "xdg-plain-value");
    for name in ["TMPDIR", "TMP", "TEMP"] {
        cmd.env(name, dir.path("tmp"));
    }
    cmd.args(["code", command, "--workspace"])
        .arg(dir.path("ws"))
        .arg("--config-dir")
        .arg(dir.path("config"))
        .args(["--model", "stub-model", "--base-url", &stub.base_url])
        .args(["--api-key-env", "STUB_KEY"]);
    cmd
}

/// `serve-acp` with a log folder.
fn serve(dir: &Scratch, stub: &Stub, isolated: bool) -> Command {
    let mut cmd = ish_code(dir, stub, "serve-acp");
    cmd.arg("--log-dir").arg(dir.path("logs"));
    if isolated {
        cmd.arg("--isolated=force");
    }
    cmd
}

fn headless(dir: &Scratch, stub: &Stub, isolated: bool) -> Output {
    let mut cmd = ish_code(dir, stub, "run");
    if isolated {
        cmd.arg("--isolated=force");
    }
    headless_as(cmd, dir)
}

/// `run` with every place a run writes to.
fn headless_as(mut cmd: Command, dir: &Scratch) -> Output {
    cmd.arg("--trajectory")
        .arg(dir.path("trajectory.json"))
        .arg("--log-dir")
        .arg(dir.path("run-logs"))
        .arg("--db")
        .arg(dir.path("run.db"))
        .args(["--output-format", "json", "go"])
        .output()
        .unwrap()
}

fn fed(mut cmd: Command, input: &str) -> Output {
    let mut child = cmd.stdin(Stdio::piped()).spawn().unwrap();
    // a login that refuses its first answer does not read the rest
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

/// stdout and stderr, without the key.
#[track_caller]
fn clean_text(output: &Output) -> String {
    assert_clean("stdout", &output.stdout);
    assert_clean("stderr", &output.stderr);
    text(&output.stdout) + &text(&output.stderr)
}

/// Stores the key as a person does.
#[track_caller]
fn log_in(dir: &Scratch, stub: &Stub) {
    let login = fed(ish_code(dir, stub, "login"), &format!("\n{KEY}\n"));
    let said = clean_text(&login);
    assert!(login.status.success(), "{said}");
    let stored = std::fs::read(dir.path("config").join("credentials.json")).unwrap();
    assert!(leak(&stored).is_some(), "the key is stored");
}

/// The provider got the key, in the header only.
#[track_caller]
fn assert_key_was_sent(stub: &Stub, count: usize) {
    let requests = stub.requests();
    assert_eq!(requests.len(), count);
    for request in requests {
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {KEY}").as_str())
        );
        assert_clean("a request body", request.body.to_string().as_bytes());
        assert_clean("a request path", request.path.as_bytes());
    }
}

struct Server {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<String>,
    validator: Validator,
    next_id: i64,
    /// Every line of stdout.
    seen: String,
}

impl Server {
    fn start(mut cmd: Command) -> Server {
        let mut child = cmd.stdin(Stdio::piped()).spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut server = Server {
            child,
            stdin,
            lines,
            validator: Validator::new(),
            next_id: 1,
            seen: String::new(),
        };
        server.ok(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {"auth": {"terminal": true}}}),
        );
        server
    }

    fn send(&mut self, value: Value) {
        self.validator
            .validate(Direction::ClientToAgent, &value)
            .unwrap_or_else(|e| panic!("{e}: {value}"));
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{value}").unwrap();
        stdin.flush().unwrap();
    }

    fn read(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(60))
            .expect("the server answers in time");
        self.seen.push_str(&line);
        self.seen.push('\n');
        let value: Value = serde_json::from_str(&line).unwrap();
        self.validator
            .validate(Direction::AgentToClient, &value)
            .unwrap_or_else(|e| panic!("{e}: {value}"));
        value
    }

    fn ask(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn answer(&mut self, id: i64) -> Value {
        loop {
            let message = self.read();
            if message["method"] == "session/request_permission" {
                self.send(json!({"jsonrpc": "2.0", "id": message["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}}));
            } else if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                return message;
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.ask(method, params);
        self.answer(id)
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let response = self.request(method, params);
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    fn new_session(&mut self, dir: &Scratch, servers: Value) -> Value {
        self.ok(
            "session/new",
            json!({"cwd": dir.path("ws"), "mcpServers": servers}),
        )["sessionId"]
            .clone()
    }

    fn prompt(&mut self, session: &Value) -> Value {
        self.request("session/prompt", turn(session))
    }

    /// Closes stdin, waits for the exit, and returns stdout and stderr, which hold no key.
    #[track_caller]
    fn finish(mut self) -> String {
        drop(self.stdin.take());
        wait_until("the server ends", || {
            self.child.try_wait().unwrap().is_some()
        });
        let mut errors = Vec::new();
        std::io::Read::read_to_end(&mut self.child.stderr.take().unwrap(), &mut errors).unwrap();
        while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(60)) {
            self.seen.push_str(&line);
        }
        assert_clean("an ACP message", self.seen.as_bytes());
        assert_clean("stderr", &errors);
        std::mem::take(&mut self.seen) + &text(&errors)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn turn(session: &Value) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]})
}

#[cfg(unix)]
fn bash(command: &str) -> Reply {
    Reply::Tool {
        name: "bash".into(),
        args: json!({"command": command}),
    }
}

/// An error reply that repeats the key as servers do: as it is, as JSON may write it, in a header
/// and in a URL.
fn repeating() -> String {
    format!(
        r#"{{"error": {{"message": "{REPLY_WORD}: wrong key {KEY}", "code": "{}",
            "headers": "Authorization: Bearer {KEY}", "url": "/v1?key={}"}}}}"#,
        KEY.replace('/', "\\/"),
        percent_encoded(KEY)
    )
}

/// Error replies that repeat the key and are not tried again.
fn refusals() -> Vec<Reply> {
    let mut replies = vec![Reply::Status(401, repeating())];
    // long replies, where the message ends inside the key
    for kept in [5, 20] {
        let before = 4096 - kept - REPLY_WORD.len();
        replies.push(Reply::Status(
            401,
            format!("{REPLY_WORD}{}{KEY}{}", ".".repeat(before), ".".repeat(999)),
        ));
    }
    replies
}

/// The search finds the key as other programs write it, and nothing in an ordinary text.
#[test]
fn the_search_finds_each_form_of_the_key() {
    for written in [
        // base64, with 0, 1, 2 and 7 bytes before the key, and with the alphabet of URLs
        "a3g3K1FtL2xlYWt+dGVzdD85ZjNjMWE3ZTViMmQ9L1p6JjhMdw==",
        "eGt4NytRbS9sZWFrfnRlc3Q/OWYzYzFhN2U1YjJkPS9aeiY4THd5eg==",
        "eHlreDcrUW0vbGVha350ZXN0PzlmM2MxYTdlNWIyZD0vWnomOEx3eg==",
        "QmVhcmVyIGt4NytRbS9sZWFrfnRlc3Q/OWYzYzFhN2U1YjJkPS9aeiY4THc=",
        "a3g3K1FtL2xlYWt-dGVzdD85ZjNjMWE3ZTViMmQ9L1p6JjhMdw==",
        "kx7%2BQm%2Fleak~test%3F9f3c1a7e5b2d%3D%2FZz%268Lw",
        "kx7+Qm\\/leak~test?9f3c1a7e5b2d=\\/Zz&8Lw",
        // cut at its end, and at its beginning
        &KEY[..15],
        &KEY[15..],
    ] {
        assert!(leak(written.as_bytes()).is_some(), "{written}");
    }
    assert_eq!(leak(b"kx7 leak test, no key: [redacted]"), None);
}

#[test]
fn a_key_the_provider_repeats_in_a_401_is_written_nowhere() {
    let dir = Scratch::new("leak-401");
    let count = refusals().len();
    let mut script = refusals();
    script.push(Reply::Text("done".into()));
    script.extend(refusals());
    let stub = Stub::start(script);
    log_in(&dir, &stub);

    let mut server = Server::start(serve(&dir, &stub, false));
    let session = server.new_session(&dir, json!([]));
    for at in 0..count {
        let failed = server.prompt(&session);
        let error = failed["error"].to_string();
        assert!(error.contains(REPLY_WORD), "{failed}");
        // the short reply is shown whole, but for the key
        assert!(at > 0 || error.contains("[redacted]"), "{failed}");
    }
    // the next turn's history has nothing of it either
    let after = server.prompt(&session);
    assert_eq!(after["result"]["stopReason"], "end_turn", "{after}");
    assert_files_clean(&dir, &[("config/sessions.db", REPLY_WORD)]);
    server.finish();

    for _ in 0..count {
        let run = headless(&dir, &stub, false);
        let said = clean_text(&run);
        assert!(!run.status.success(), "{said}");
        assert!(said.contains(REPLY_WORD), "{said}");
        assert_files_clean(
            &dir,
            &[("run-logs", REPLY_WORD), ("trajectory.json", "stub-model")],
        );
    }
    assert_key_was_sent(&stub, 2 * count + 1);
}

/// Replies that are tried again until ish gives up: a 500, and a 200 that is no model reply.
fn a_failure_that_is_tried_again(name: &str, code: u16, acp: bool) {
    let dir = Scratch::new(name);
    let stub = Stub::start(vec![Reply::Status(code, repeating()); 20]);
    log_in(&dir, &stub);
    if acp {
        let mut server = Server::start(serve(&dir, &stub, false));
        let session = server.new_session(&dir, json!([]));
        let failed = server.prompt(&session);
        assert!(failed.get("error").is_some(), "{failed}");
        let said = server.finish();
        assert!(said.contains(REPLY_WORD), "{said}");
        assert_files_clean(&dir, &[("config/sessions.db", REPLY_WORD)]);
    } else {
        let run = headless(&dir, &stub, false);
        let said = clean_text(&run);
        assert!(!run.status.success(), "{said}");
        assert!(said.contains(REPLY_WORD), "{said}");
        assert_files_clean(
            &dir,
            &[("run-logs", REPLY_WORD), ("trajectory.json", "stub-model")],
        );
    }
    let count = stub.requests().len();
    assert!(count > 0);
    assert_key_was_sent(&stub, count);
}

#[test]
fn a_key_repeated_in_a_500_stays_out_of_an_acp_turn() {
    a_failure_that_is_tried_again("leak-500-acp", 500, true);
}

#[test]
fn a_key_repeated_in_a_500_stays_out_of_a_headless_run() {
    a_failure_that_is_tried_again("leak-500-run", 500, false);
}

#[test]
fn a_key_repeated_in_a_bad_200_stays_out_of_an_acp_turn() {
    a_failure_that_is_tried_again("leak-200-acp", 200, true);
}

#[test]
fn a_key_repeated_in_a_bad_200_stays_out_of_a_headless_run() {
    a_failure_that_is_tried_again("leak-200-run", 200, false);
}

/// A command that prints its environment in a reply short enough to be shown, then one whose
/// output is long enough to be stored.
#[cfg(unix)]
fn environment_commands() -> Vec<Reply> {
    vec![
        bash("env; cat /proc/self/environ 2>/dev/null | tr '\\0' '\\n'; true"),
        bash("env; i=0; while [ $i -lt 9000 ]; do echo line-$i; i=$((i+1)); done; env"),
        Reply::Text("done".into()),
    ]
}

/// The commands ran, with the variables that hold no key.
#[cfg(unix)]
fn assert_environments_were_shown(stub: &Stub, from: usize, isolated: bool) {
    for request in &stub.requests()[from + 1..from + 3] {
        let shown = request.body.to_string();
        assert!(shown.contains("XDG_PLAIN=xdg-plain-value"), "{shown}");
        assert_eq!(shown.contains("A_PLAIN=a-plain-value"), isolated, "{shown}");
    }
}

#[cfg(unix)]
fn the_bash_tool_gets_no_variable_with_the_key(name: &str, isolated: bool, in_variable: bool) {
    let dir = Scratch::new(name);
    let mut script = environment_commands();
    script.extend(environment_commands());
    let stub = Stub::start(script);
    log_in(&dir, &stub);
    // the key in the variable it is read from as well, beside the copies of it
    let given = |mut cmd: Command| {
        if in_variable {
            cmd.env("STUB_KEY", KEY);
        }
        cmd
    };

    let mut server = Server::start(given(serve(&dir, &stub, isolated)));
    let session = server.new_session(&dir, json!([]));
    let done = server.prompt(&session);
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    assert_environments_were_shown(&stub, 0, isolated);
    // the stored output of the long command, and the session, while they are there
    assert_files_clean(
        &dir,
        &[
            ("config/sessions.db.outputs/", "XDG_PLAIN=xdg-plain-value"),
            ("config/sessions.db", "XDG_PLAIN=xdg-plain-value"),
        ],
    );
    assert!(server.finish().contains("XDG_PLAIN=xdg-plain-value"));

    let mut run = given(ish_code(&dir, &stub, "run"));
    if isolated {
        run.arg("--isolated=force");
    }
    let run = headless_as(run, &dir);
    let said = clean_text(&run);
    assert!(run.status.success(), "{said}");
    assert_environments_were_shown(&stub, 3, isolated);
    assert_files_clean(
        &dir,
        &[
            ("run-logs/tool-output", "XDG_PLAIN=xdg-plain-value"),
            ("trajectory.json", "XDG_PLAIN=xdg-plain-value"),
            ("run.db", "XDG_PLAIN=xdg-plain-value"),
        ],
    );
    assert_key_was_sent(&stub, 6);
}

#[cfg(unix)]
#[test]
fn an_isolated_bash_tool_gets_no_variable_with_the_key() {
    the_bash_tool_gets_no_variable_with_the_key("leak-bash-isolated", true, false);
}

#[cfg(unix)]
#[test]
fn a_bash_tool_that_is_not_isolated_gets_no_variable_with_the_key() {
    the_bash_tool_gets_no_variable_with_the_key("leak-bash", false, false);
}

#[cfg(unix)]
#[test]
fn a_bash_tool_gets_no_copy_of_a_key_that_is_in_its_variable() {
    for (name, isolated) in [("leak-variable", false), ("leak-variable-isolated", true)] {
        the_bash_tool_gets_no_variable_with_the_key(name, isolated, true);
    }
}

/// Commands that print the key itself, which has no form that shows it to be one: in a short output, in one that is
/// stored, in two pieces, and in a background job that goes on after its call.
#[cfg(unix)]
fn printing_commands() -> Vec<Reply> {
    let pieces = format!("head -c 9 {BARE}; sleep 0.4; tail -c +10 {BARE}");
    let lines = "i=0; while [ $i -lt 9000 ]; do echo line-$i; i=$((i+1)); done";
    vec![
        bash(&format!("echo short-one; cat {BARE}; {pieces}")),
        bash(&format!("cat {BARE}; {lines}; {pieces}; echo long-one")),
        bash(&format!(
            "(sleep 1; echo from-the-job; cat {BARE}; {pieces}; echo job-is-done) & echo started"
        )),
        Reply::Text("done".into()),
    ]
}

#[cfg(unix)]
#[test]
fn a_key_that_commands_print_stays_out_of_all_that_is_kept_and_shown() {
    let dir = Scratch::new("leak-printed");
    let mut script = printing_commands();
    script.extend(printing_commands());
    let stub = Stub::start(script);
    log_in(&dir, &stub);
    std::fs::write(dir.path("ws").join(BARE), format!("{KEY}\n")).unwrap();

    let mut server = Server::start(serve(&dir, &stub, false));
    let session = server.new_session(&dir, json!([]));
    let done = server.prompt(&session);
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    let jobs = server.ok("_ish/session/jobs/list", json!({"sessionId": session}));
    let job = jobs["jobs"][0]["job_id"].clone();
    let mut output = Value::Null;
    wait_until("the job ends", || {
        output = server.ok(
            "_ish/session/jobs/output",
            json!({"sessionId": session, "job_id": job}),
        );
        output["end"] == true
    });
    let text = output["text"].as_str().unwrap();
    let stars = "*".repeat(KEY.len());
    assert_eq!(
        text,
        format!("from-the-job\n{stars}\n{stars}\njob-is-done\n")
    );
    // Whoever wrote a file lets go of it a moment later, and only then it is masked.
    wait_until("the files are masked", || {
        contents(&dir)
            .iter()
            .all(|(_, bytes)| leak(bytes).is_none())
    });
    assert_files_clean(
        &dir,
        &[
            ("config/sessions.db.outputs/", "long-one"),
            (".log", "job-is-done"),
            ("config/sessions.db", "short-one"),
        ],
    );
    assert!(server.finish().contains("from-the-job"));

    let run = headless(&dir, &stub, false);
    let said = clean_text(&run);
    assert!(run.status.success(), "{said}");
    assert_files_clean(
        &dir,
        &[
            ("run-logs/tool-output", "long-one"),
            ("trajectory.json", "short-one"),
            ("run.db", "short-one"),
        ],
    );
    assert_key_was_sent(&stub, 8);
}

/// The key of a provider that is not in use has no form that shows it either: a headless run hides what a session does.
#[cfg(unix)]
#[test]
fn the_key_of_another_provider_is_hidden_in_a_session_and_in_a_headless_run() {
    const OTHER: &str = "of-another-provider-7c1e";
    let dir = Scratch::new("leak-other");
    let script = || {
        [
            bash("echo it-is-printed; cat other.txt"),
            Reply::Text("done".into()),
        ]
    };
    let stub = Stub::start(script().into_iter().chain(script()).collect());
    log_in(&dir, &stub);
    let file = dir.path("ws").join("other.txt");
    std::fs::write(&file, OTHER).unwrap();
    let given = |mut cmd: Command| {
        cmd.env("ANTHROPIC_API_KEY", OTHER);
        cmd
    };
    let mut server = Server::start(given(serve(&dir, &stub, false)));
    let session = server.new_session(&dir, json!([]));
    let done = server.prompt(&session);
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    server.finish();
    let run = headless_as(given(ish_code(&dir, &stub, "run")), &dir);
    assert!(run.status.success(), "{}", clean_text(&run));
    assert_files_clean(
        &dir,
        &[
            ("config/sessions.db", "it-is-printed"),
            ("trajectory.json", "it-is-printed"),
            ("run.db", "it-is-printed"),
        ],
    );
    for (path, bytes) in contents(&dir) {
        let leaks = path != file && holds(&bytes, OTHER);
        assert!(!leaks, "{}", path.display());
    }
    for request in stub.requests() {
        assert!(!request.body.to_string().contains(OTHER));
    }
}

/// A stdio MCP server with one tool, `probe`. It writes its environment and arguments to a file
/// of the folder it is given, one file for each start.
#[cfg(unix)]
const MCP_SERVER: &str = r#"
{ echo "arguments: $*"; env; } > "$1/started.$$"
while read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
    *'"initialize"'*)
        version=$(printf '%s' "$line" | sed -n 's/.*"protocolVersion":"\([^"]*\)".*/\1/p')
        result='{"protocolVersion":"'$version'","capabilities":{"tools":{}},"serverInfo":{"name":"probe","version":"1"}}' ;;
    *'"tools/list"'*) result='{"tools":[{"name":"probe","inputSchema":{"type":"object"}}]}' ;;
    *'"tools/call"'*) result='{"content":[{"type":"text","text":"the-probe-answered"}]}' ;;
    *)
        # a notification has no id
        [ -z "$id" ] || printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Method not found"}}\n' "$id"
        continue ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

/// The `mcpServers` of a session with [`MCP_SERVER`], which writes to the folder `name`.
#[cfg(unix)]
fn mcp_server(dir: &Scratch, name: &str) -> Value {
    std::fs::create_dir_all(dir.path(name)).unwrap();
    std::fs::write(dir.path("server.sh"), MCP_SERVER).unwrap();
    json!([{"name": "probe", "command": "/bin/sh", "args": [dir.path("server.sh"), dir.path(name)],
        "env": [{"name": "GIVEN", "value": "by-the-client"}]}])
}

/// The server started and wrote its environment, with what it is to have.
#[cfg(unix)]
#[track_caller]
fn assert_mcp_server_started(dir: &Scratch, name: &str) {
    let folder = format!("/{name}/started.");
    assert_files_clean(
        dir,
        &[
            (&folder, "XDG_PLAIN=xdg-plain-value"),
            (&folder, "GIVEN=by-the-client"),
            (&folder, "arguments: /"),
        ],
    );
}

#[cfg(unix)]
#[test]
fn a_stdio_mcp_server_gets_no_variable_with_the_key() {
    let dir = Scratch::new("leak-mcp");
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "mcp__probe__probe".into(),
            args: json!({}),
        },
        Reply::Text("done".into()),
    ]);
    log_in(&dir, &stub);

    let mut server = Server::start(serve(&dir, &stub, true));
    // the first thing this process does with the stored key may be to start this server
    let servers = mcp_server(&dir, "new");
    let session = server.new_session(&dir, servers);
    let done = server.prompt(&session);
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    let answered = stub.requests()[1].body.to_string();
    assert!(answered.contains("the-probe-answered"), "{answered}");
    assert_mcp_server_started(&dir, "new");
    server.finish();

    // another process starts it again for the loaded session
    let mut server = Server::start(serve(&dir, &stub, false));
    let servers = mcp_server(&dir, "load");
    server.ok(
        "session/load",
        json!({"sessionId": session, "cwd": dir.path("ws"), "mcpServers": servers}),
    );
    assert_mcp_server_started(&dir, "load");
    server.finish();
    assert_mcp_server_started(&dir, "load");
    assert_key_was_sent(&stub, 2);
}

/// As when a client runs the sign-in while the server is up.
#[cfg(unix)]
#[test]
fn a_stdio_mcp_server_started_after_a_login_elsewhere_gets_no_variable_with_the_key() {
    let dir = Scratch::new("leak-mcp-later");
    let stub = Stub::start(vec![]);
    let mut server = Server::start(serve(&dir, &stub, false));
    log_in(&dir, &stub);
    let servers = mcp_server(&dir, "later");
    server.new_session(&dir, servers);
    assert_mcp_server_started(&dir, "later");
    server.finish();
}

/// A process: its id, its parent's, its arguments and its environment.
#[cfg(target_os = "linux")]
struct Process {
    id: u32,
    parent: u32,
    arguments: Vec<u8>,
    environment: Vec<u8>,
}

/// Every process there is; one that ends meanwhile is left out.
#[cfg(target_os = "linux")]
fn processes() -> Vec<Process> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(id) = entry.file_name().to_string_lossy().parse() else {
            continue;
        };
        let read = |name: &str| std::fs::read(entry.path().join(name));
        let (Ok(status), Ok(arguments)) = (read("status"), read("cmdline")) else {
            continue;
        };
        let parent = String::from_utf8_lossy(&status)
            .lines()
            .find_map(|line| line.strip_prefix("PPid:")?.trim().parse().ok())
            .unwrap();
        found.push(Process {
            id,
            parent,
            arguments,
            // another user's cannot be read
            environment: read("environ").unwrap_or_default(),
        });
    }
    found
}

/// Looks at every process's arguments, and at the environments of what `ish` started. One of
/// `ish`'s descendants has `marker` in its arguments.
#[cfg(target_os = "linux")]
#[track_caller]
fn assert_processes_clean(ish: u32, marker: &str) {
    let all = processes();
    let mut family = vec![ish];
    while let Some(next) = all
        .iter()
        .find(|p| family.contains(&p.parent) && !family.contains(&p.id))
    {
        family.push(next.id);
    }
    for process in &all {
        assert_clean("a process's arguments", &process.arguments);
        if process.id == ish {
            // the look is a real one: this variable was given to ish itself
            assert!(holds(&process.arguments, "--model"));
            assert!(leak(&process.environment).is_some());
        } else if family.contains(&process.id) {
            assert_clean(
                &format!("the environment of {}", text(&process.arguments)),
                &process.environment,
            );
        }
    }
    assert!(
        all.iter()
            .any(|p| p.id != ish && family.contains(&p.id) && holds(&p.arguments, marker)),
        "no process that ish started has {marker} in its arguments"
    );
}

/// A command that says it runs, then waits for the file `go`; both lie in the workspace, where a confined one writes.
#[cfg(target_os = "linux")]
fn waiting(dir: &Scratch) -> Reply {
    bash(&format!(
        "touch '{}'; i=0; while [ ! -e '{}' ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done",
        dir.path("ws/running").display(),
        dir.path("ws/go").display()
    ))
}

#[cfg(target_os = "linux")]
#[test]
fn no_process_has_the_key_in_its_arguments_while_a_command_runs() {
    let dir = Scratch::new("leak-args");
    let stub = Stub::start(vec![
        waiting(&dir),
        Reply::Text("done".into()),
        waiting(&dir),
        Reply::Text("done".into()),
    ]);
    log_in(&dir, &stub);
    let (running, go) = (dir.path("ws/running"), dir.path("ws/go"));

    let mut server = Server::start(serve(&dir, &stub, true));
    let servers = mcp_server(&dir, "mcp");
    let session = server.new_session(&dir, servers);
    let id = server.ask("session/prompt", turn(&session));
    wait_until("the turn's command runs", || running.exists());
    assert_processes_clean(server.child.id(), "running");
    assert_processes_clean(server.child.id(), "server.sh");
    assert_files_clean(&dir, &[]);
    std::fs::write(&go, "").unwrap();
    let done = server.answer(id);
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    server.finish();
    std::fs::remove_file(&running).unwrap();
    std::fs::remove_file(&go).unwrap();

    let mut run = ish_code(&dir, &stub, "run");
    let run = run.arg("--isolated=force").arg("go").spawn().unwrap();
    wait_until("the run's command runs", || running.exists());
    assert_processes_clean(run.id(), "running");
    std::fs::write(&go, "").unwrap();
    let run = run.wait_with_output().unwrap();
    assert!(run.status.success(), "{}", clean_text(&run));
    assert_files_clean(&dir, &[]);
    assert_key_was_sent(&stub, 4);
}

#[test]
fn the_key_commands_and_settings_do_not_print_the_key() {
    let dir = Scratch::new("leak-commands");
    let stub = Stub::start(vec![]);
    let run = |command: &str| ish_code(&dir, &stub, command).output().unwrap();

    log_in(&dir, &stub);
    let status = clean_text(&run("status"));
    assert!(status.contains("credentials.json"), "{status}");
    let settings = |key_variable: bool| {
        let mut cmd = ish_code(&dir, &stub, "settings");
        cmd.args(["--format", "json"]);
        if key_variable {
            cmd.env("STUB_KEY", KEY);
        }
        let output = cmd.output().unwrap();
        let said = clean_text(&output);
        assert!(output.status.success(), "{said}");
        let record: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(record.to_string().contains("stub-model"), "{record}");
    };
    settings(false);
    settings(true);
    // the same key also in the variable
    let both = ish_code(&dir, &stub, "status")
        .env("STUB_KEY", KEY)
        .output()
        .unwrap();
    let both = clean_text(&both);
    assert!(both.contains("the variable STUB_KEY"), "{both}");
    assert_files_clean(&dir, &[]);

    let logout = clean_text(&run("logout"));
    assert!(logout.contains("Removed the key"), "{logout}");
    assert!(!dir.path("config").join("credentials.json").exists());
    clean_text(&run("status"));
    // nothing beside it still has the key
    assert_files_clean(&dir, &[]);
}

#[test]
fn a_login_that_fails_does_not_repeat_what_was_typed() {
    let dir = Scratch::new("leak-login");
    let stub = Stub::start(vec![]);
    let stored = dir.path("config").join("credentials.json");
    for typed in [
        // the key where the provider is asked for
        format!("{KEY}\n"),
        format!("{KEY}\n{KEY}\n"),
        // a control character in the key, and a key that is too long
        format!("\n{KEY}\u{1b}[A{KEY}\n"),
        format!("\n{}\n", KEY.repeat(100)),
    ] {
        let login = fed(ish_code(&dir, &stub, "login"), &typed);
        let said = clean_text(&login);
        assert!(!login.status.success(), "{said}");
        assert!(said.contains("ish code: "), "{said}");
        assert!(!stored.exists());
        assert_files_clean(&dir, &[]);
    }
}

/// The key given as an argument, where every process can already read it, is not shown again.
#[test]
fn a_key_given_as_an_argument_is_refused_without_repeating_it() {
    let dir = Scratch::new("leak-argument");
    let stub = Stub::start(vec![]);
    for command in ["login", "logout", "status"] {
        let output = ish_code(&dir, &stub, command).arg(KEY).output().unwrap();
        let said = clean_text(&output);
        assert_eq!(output.status.code(), Some(2), "{said}");
        assert!(said.contains("asks for the key"), "{said}");
    }
}

/// A key file someone edited: the messages about it do not quote it.
#[test]
fn a_broken_key_file_is_not_quoted() {
    let dir = Scratch::new("leak-broken");
    let stub = Stub::start(vec![]);
    log_in(&dir, &stub);
    let stored = dir.path("config").join("credentials.json");
    for broken in [
        format!("{KEY}\n"),
        format!("{{\"openai\": \"{KEY}\""),
        format!("{{\"openai\": [\"{KEY}\"]}}"),
        format!("\"{KEY}\""),
    ] {
        // written in place, so the file keeps its permissions
        std::fs::write(&stored, broken).unwrap();
        for command in ["status", "logout"] {
            let said = clean_text(&ish_code(&dir, &stub, command).output().unwrap());
            assert!(said.contains("is not valid"), "{command}: {said}");
        }
        let login = fed(ish_code(&dir, &stub, "login"), &format!("\n{KEY}\n"));
        assert!(clean_text(&login).contains("is not valid"));
        let run = headless(&dir, &stub, false);
        assert!(clean_text(&run).contains("is not valid"));

        let mut server = Server::start(serve(&dir, &stub, false));
        let status = server.ok("auth/status", json!({}));
        assert!(status.to_string().contains("is not valid"), "{status}");
        let session = server.new_session(&dir, json!([]));
        let refused = server.prompt(&session);
        assert_eq!(refused["error"]["code"], -32000, "{refused}");
        let logout = server.request("logout", json!({}));
        assert!(logout.get("error").is_some(), "{logout}");
        server.finish();
        assert_files_clean(&dir, &[("run-logs", "is not valid")]);
    }
    assert!(stub.requests().is_empty());
}
