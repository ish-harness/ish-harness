//! Checkpoints, going back and changed files through a session: what is stored with what, what
//! the operations answer, and what another session and a restart make of it.

use super::store::SessionStore;
use super::tests::{call, response, text, ScriptModel, TestFactory};
use super::*;
use crate::changes::{self, hooks, write_rows, ChangeTracker, CheckpointWrite};
use crate::types::ModelResponse;
use ish_data_plane::events::{
    Attribution, ChangeStatus, ChangesRequest, CheckpointSource, Checkpoints, DiffOmitted,
    LeftReason, PreviewRequest, RecordReason, RecordedFiles, RestoreAction, RestoreReadiness,
    RestoreRequest, RestoreScope,
};
use std::path::{Path, PathBuf};

/// A file tool: `{path, content}`, relative to its folder.
struct Write(PathBuf);

#[async_trait]
impl ToolBackend for Write {
    fn name(&self) -> &str {
        "write"
    }
    fn description(&self) -> &str {
        "writes a file"
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        let path = self.0.join(arguments["path"].as_str().ok_or("path")?);
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|error| error.to_string())?;
        let content = arguments["content"].as_str().unwrap_or_default();
        std::fs::write(path, content).map_err(|error| error.to_string())?;
        Ok("written".into())
    }
    fn workspace(&self) -> Option<PathBuf> {
        Some(self.0.clone())
    }
    fn written_file(&self, arguments: &Value) -> Option<PathBuf> {
        Some(self.0.join(arguments["path"].as_str()?))
    }
}

/// A command that writes the files of `write` and deletes those of `delete`, and waits for
/// `gate` when it is told to.
struct Bash {
    folder: PathBuf,
    started: Arc<tokio::sync::Notify>,
    gate: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ToolBackend for Bash {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "runs a command"
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        if arguments["wait"] == true {
            self.started.notify_one();
            self.gate.notified().await;
        }
        for (path, content) in arguments["write"].as_object().into_iter().flatten() {
            std::fs::write(self.folder.join(path), content.as_str().unwrap()).unwrap();
        }
        for path in arguments["delete"].as_array().into_iter().flatten() {
            std::fs::remove_file(self.folder.join(path.as_str().unwrap())).unwrap();
        }
        Ok("ran".into())
    }
    fn workspace(&self) -> Option<PathBuf> {
        Some(self.folder.clone())
    }
}

/// An agent whose keys are known.
struct Keyed(Arc<TestFactory>);

impl SessionFactory for Keyed {
    fn config_options(&self, context: &SessionContext) -> Vec<ConfigOption> {
        self.0.config_options(context)
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.0.build_turn(build)
    }
    fn secrets(&self) -> Vec<String> {
        vec![KEY.into()]
    }
}

const KEY: &str = "k-4f1d9a77c2e8b6035d";

/// A workspace, a store, and one host over both.
struct Bench {
    dir: tempfile::TempDir,
    root: PathBuf,
    model: Arc<ScriptModel>,
    jobs: Arc<ProcessJobs>,
    host: SessionHost,
    started: Arc<tokio::sync::Notify>,
    gate: Arc<tokio::sync::Notify>,
}

fn host_over(
    bench: &Path,
    root: &Path,
    model: &Arc<ScriptModel>,
    jobs: &Arc<ProcessJobs>,
) -> (SessionHost, [Arc<tokio::sync::Notify>; 2]) {
    let (started, gate): (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) = Default::default();
    let tools: Vec<Arc<dyn ToolBackend>> = vec![
        Arc::new(Write(root.into())),
        Arc::new(Bash {
            folder: root.into(),
            started: started.clone(),
            gate: gate.clone(),
        }),
    ];
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&bench.join("store/sessions.db")).unwrap()),
        factory: Arc::new(Keyed(TestFactory::new(model.clone(), tools))),
        jobs: jobs.clone(),
    });
    (host, [started, gate])
}

/// A turn that makes one call.
fn calls(name: &str, arguments: Value) -> [ModelResponse; 2] {
    [
        response(None, vec![call("c1", name, arguments)]),
        response(Some("done"), vec![]),
    ]
}

fn write(path: &str, content: &str) -> [ModelResponse; 2] {
    calls("write", json!({"path": path, "content": content}))
}

fn bash(path: &str, content: &str) -> [ModelResponse; 2] {
    calls("bash", json!({"write": {path: content}}))
}

impl Bench {
    fn new(script: impl IntoIterator<Item = [ModelResponse; 2]>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
        let root = base.join("work");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(base.join("store")).unwrap();
        let model = ScriptModel::new(script.into_iter().flatten().collect());
        let jobs = ProcessJobs::new();
        let (host, [started, gate]) = host_over(&base, &root, &model, &jobs);
        Self {
            dir,
            root,
            model,
            jobs,
            host,
            started,
            gate,
        }
    }

    async fn session(&self) -> Arc<Session> {
        let options = SessionOptions {
            cwd: Some(self.root.to_string_lossy().into_owned()),
            ..SessionOptions::default()
        };
        self.host.start_session(options).await.unwrap()
    }

    fn put(&self, name: &str, content: &str) {
        std::fs::write(self.root.join(name), content).unwrap();
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(name)).ok()
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).to_string_lossy().into_owned()
    }

    /// Another process opens the store.
    async fn restart(mut self) -> Self {
        self.host.shutdown().await;
        self.again();
        self
    }

    fn again(&mut self) {
        let base = ish_data_plane::paths::canonicalize(self.dir.path()).unwrap();
        // the old host lets go of the store first
        (self.host, [self.started, self.gate]) =
            host_over(&base, &self.root, &self.model, &self.jobs);
    }

    fn copies(&self) -> usize {
        let copies = self.host.store().copies().unwrap();
        std::fs::read_dir(copies).map_or(0, Iterator::count)
    }

    fn events(&self, id: &str) -> Vec<CoreEvent> {
        self.host.stored_events(id, 0).unwrap()
    }

    /// The prompts a client that shows the session's past sees.
    fn shown(&self, id: &str) -> Vec<String> {
        let history = self.host.stored_history(id).unwrap();
        let turns = history.iter().filter(|event| event.kind == "turn_start");
        turns
            .map(|turn| turn.payload["prompt"][0]["text"].as_str().unwrap().into())
            .collect()
    }

    fn last(&self, id: &str, kind: &str) -> Value {
        let found = self
            .events(id)
            .into_iter()
            .rfind(|event| event.kind == kind);
        found.unwrap_or_else(|| panic!("no {kind}")).payload
    }
}

/// Run a turn; its events.
async fn turn(session: &Arc<Session>, prompt: &str) -> Vec<CoreEvent> {
    let mut turn = session.prompt(text(prompt)).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = turn.next().await {
        events.push(event);
    }
    events
}

fn restore(scope: RestoreScope) -> RestoreRequest {
    RestoreRequest {
        restore: scope,
        include_command_changes: false,
        paths: None,
    }
}

fn preview(scope: RestoreScope) -> PreviewRequest {
    PreviewRequest {
        restore: scope,
        paths: None,
    }
}

fn changes_since(checkpoint_id: Option<&str>) -> ChangesRequest {
    ChangesRequest {
        checkpoint_id: checkpoint_id.map(str::to_string),
        diff: true,
    }
}

fn ids(list: &Checkpoints) -> Vec<&str> {
    let ids = list.checkpoints.iter();
    ids.map(|checkpoint| checkpoint.checkpoint_id.as_str())
        .collect()
}

fn users(session: &Arc<Session>) -> Vec<String> {
    let history = session.history();
    let users = history.iter().filter(|message| message["role"] == "user");
    users
        .map(|message| message["content"].to_string())
        .collect()
}

#[tokio::test]
async fn every_turn_has_a_checkpoint_and_says_what_it_changed() {
    let bench = Bench::new([write("a.txt", "one\n"), bash("b.txt", "two\n")]);
    bench.put("a.txt", "zero\n");
    let session = bench.session().await;
    let first = turn(&session, "first prompt").await;
    let kinds: Vec<&str> = first.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(kinds[..2], ["turn_start", "checkpoint_created"]);
    assert_eq!(kinds[kinds.len() - 2..], ["files_changed", "turn_end"]);
    let created = &first[1].payload;
    assert_eq!(created["checkpoint_id"], "cp-1");
    assert_eq!(created["number"], 1);
    assert_eq!(created["source"], "turn");
    assert_eq!(created["turn_id"], first[0].payload["turn_id"]);
    assert_eq!(created["files"], "available");
    let changed = &first[kinds.len() - 2].payload;
    assert_eq!(changed["turn_id"], first[0].payload["turn_id"]);
    assert_eq!(
        changed["files"],
        json!([{"path": bench.path("a.txt"), "status": "modified", "attribution": "tool"}])
    );
    let second = turn(&session, "second prompt").await;
    let changed = second.iter().find(|event| event.kind == "files_changed");
    assert_eq!(
        changed.unwrap().payload["files"],
        json!([{"path": bench.path("b.txt"), "status": "added", "attribution": "command"}])
    );
    // a turn that changes nothing says nothing
    let third = turn(&session, "third prompt").await;
    assert!(third.iter().all(|event| event.kind != "files_changed"));

    let id = session.id().to_string();
    let before = session.checkpoints().await.unwrap();
    assert_eq!(ids(&before), ["cp-3", "cp-2", "cp-1"]);
    assert_eq!(before.files, RecordedFiles::Available);
    let last = &before.checkpoints[2];
    assert_eq!(last.prompt_preview, "first prompt");
    assert_eq!((last.number, last.changed_files), (1, 1));
    assert_eq!(last.source, CheckpointSource::Turn);
    assert!(before.files_bytes > 0);
    assert_eq!(
        bench.host.info(&id).unwrap().files_bytes,
        before.files_bytes
    );

    // the same after a restart
    drop(session);
    let bench = bench.restart().await;
    let session = bench.host.load_session(&id, None).await.unwrap().session;
    assert_eq!(session.checkpoints().await.unwrap(), before);
}

#[tokio::test]
async fn files_go_back_and_forth_and_the_conversation_stays() {
    let bench = Bench::new([write("a.txt", "one\n"), write("new/b.txt", "made\n")]);
    bench.put("a.txt", "zero\n");
    let session = bench.session().await;
    turn(&session, "first").await;
    turn(&session, "second").await;
    let plan = session
        .preview_checkpoint("cp-1", preview(RestoreScope::Files))
        .await
        .unwrap();
    let planned: Vec<_> = plan
        .files
        .iter()
        .map(|file| (file.path.clone(), file.action, file.state))
        .collect();
    assert_eq!(
        planned,
        [
            (
                bench.path("a.txt"),
                RestoreAction::Restore,
                RestoreReadiness::Ready
            ),
            (
                bench.root.join("new").join("b.txt").display().to_string(),
                RestoreAction::Delete,
                RestoreReadiness::Ready
            ),
        ]
    );
    assert!(plan
        .files
        .iter()
        .all(|file| file.folder == bench.path("").trim_end_matches(['/', '\\'])));
    assert_eq!(plan.conversation, None);
    assert_eq!(bench.read("a.txt").unwrap(), "one\n");

    let done = session
        .restore_checkpoint("cp-1", restore(RestoreScope::Files))
        .await
        .unwrap();
    assert_eq!(done.undo_checkpoint_id, "cp-3");
    let files = done.files.clone().unwrap();
    assert_eq!(files.restored, [bench.path("a.txt")]);
    assert_eq!(files.deleted.len(), 1);
    assert!(files.left.is_empty() && files.failed.is_empty());
    assert_eq!(bench.read("a.txt").unwrap(), "zero\n");
    assert!(!bench.root.join("new").exists());
    assert_eq!(users(&session).len(), 2);
    let id = session.id().to_string();
    assert_eq!(bench.last(&id, "checkpoint_restored"), json!(done));
    let created = bench.last(&id, "checkpoint_created");
    assert_eq!(created["source"], "restore");
    assert_eq!(created["checkpoint_id"], "cp-3");

    // the restore is undone by its own checkpoint, also after a restart
    drop(session);
    let bench = bench.restart().await;
    let session = bench.host.load_session(&id, None).await.unwrap().session;
    let done = session
        .restore_checkpoint("cp-3", restore(RestoreScope::Files))
        .await
        .unwrap();
    assert_eq!(done.files.unwrap().restored.len(), 2);
    assert_eq!(bench.read("a.txt").unwrap(), "one\n");
    assert_eq!(bench.read("new/b.txt").unwrap(), "made\n");
    let list = session.checkpoints().await.unwrap();
    assert_eq!(ids(&list), ["cp-4", "cp-3", "cp-2", "cp-1"]);
    assert_eq!(list.checkpoints[0].source, CheckpointSource::Restore);
}

#[tokio::test]
async fn the_conversation_goes_back_and_forth_and_the_files_stay() {
    let bench = Bench::new([write("a.txt", "one\n"), write("a.txt", "two\n")]);
    let session = bench.session().await;
    let id = session.id().to_string();
    turn(&session, "first").await;
    let second = turn(&session, "second").await;
    let start = second[0].sequence;
    let whole = session.history();
    let plan = session
        .preview_checkpoint("cp-2", preview(RestoreScope::Conversation))
        .await
        .unwrap();
    let said = plan.conversation.unwrap();
    assert_eq!((said.turns, said.from_sequence), (1, start));
    assert_eq!(plan.files, []);

    let done = session
        .restore_checkpoint("cp-2", restore(RestoreScope::Conversation))
        .await
        .unwrap();
    assert_eq!(done.files, None);
    let said = done.conversation.unwrap();
    assert_eq!((said.turns, said.from_sequence), (1, start));
    assert_eq!(said.prompt, text("second"));
    assert_eq!(users(&session).len(), 1);
    assert_eq!(bench.read("a.txt").unwrap(), "two\n");
    assert_eq!(bench.shown(&id).len(), 1);

    // the model is asked with the conversation of then
    turn(&session, "third").await;
    let asked = bench.model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("first") && asked.contains("third") && !asked.contains("second"));
    assert_eq!(bench.shown(&id).len(), 2);

    // and back to the whole one, without what came after
    let done = session
        .restore_checkpoint(
            &done.undo_checkpoint_id,
            restore(RestoreScope::Conversation),
        )
        .await
        .unwrap();
    assert_eq!(done.conversation.unwrap().turns, 1);
    assert_eq!(session.history(), whole);
    assert_eq!(bench.shown(&id), ["first", "second"]);

    // the turns that are hidden count for nobody
    let plan = session
        .preview_checkpoint("cp-1", preview(RestoreScope::Conversation))
        .await
        .unwrap();
    assert_eq!(plan.conversation.unwrap().turns, 2);
}

#[tokio::test]
async fn the_conversation_that_went_back_is_the_stored_one() {
    let bench = Bench::new([write("a.txt", "one\n"), write("a.txt", "two\n")]);
    let session = bench.session().await;
    let id = session.id().to_string();
    turn(&session, "first").await;
    turn(&session, "second").await;
    let done = session
        .restore_checkpoint("cp-2", restore(RestoreScope::Both))
        .await
        .unwrap();
    assert_eq!(done.files.unwrap().restored, [bench.path("a.txt")]);
    let left = session.history();
    let undone = session.undone();
    drop(session);
    let bench = bench.restart().await;
    assert_eq!(bench.shown(&id), ["first"]);
    let session = bench.host.load_session(&id, None).await.unwrap().session;
    assert_eq!(session.history(), left);
    assert_eq!(session.undone(), undone);
    session
        .restore_checkpoint(&done.undo_checkpoint_id, restore(RestoreScope::Both))
        .await
        .unwrap();
    assert_eq!(users(&session).len(), 2);
    assert_eq!(bench.read("a.txt").unwrap(), "two\n");
}

#[tokio::test]
async fn what_a_command_changed_goes_back_only_when_it_is_asked_for() {
    let bench = Bench::new([bash("a.txt", "command\n")]);
    bench.put("a.txt", "zero\n");
    let session = bench.session().await;
    turn(&session, "go").await;
    let plan = session
        .preview_checkpoint("cp-1", preview(RestoreScope::Files))
        .await
        .unwrap();
    assert_eq!(plan.files[0].state, RestoreReadiness::Uncertain);
    let done = session
        .restore_checkpoint("cp-1", restore(RestoreScope::Files))
        .await
        .unwrap();
    let files = done.files.unwrap();
    assert_eq!(files.left[0].reason, LeftReason::Uncertain);
    assert_eq!(bench.read("a.txt").unwrap(), "command\n");
    // nothing changed, and the restore has its checkpoint all the same
    assert_eq!(done.undo_checkpoint_id, "cp-2");
    let request = RestoreRequest {
        include_command_changes: true,
        ..restore(RestoreScope::Files)
    };
    session.restore_checkpoint("cp-1", request).await.unwrap();
    assert_eq!(bench.read("a.txt").unwrap(), "zero\n");
}

#[tokio::test]
async fn what_the_user_changed_since_stays() {
    let bench = Bench::new([write("a.txt", "agent\n")]);
    let session = bench.session().await;
    turn(&session, "go").await;
    bench.put("a.txt", "user\n");
    bench.put("mine.txt", "user\n");
    let done = session
        .restore_checkpoint("cp-1", restore(RestoreScope::Files))
        .await
        .unwrap();
    let left = done.files.unwrap().left;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].path, bench.path("a.txt"));
    assert_eq!(left[0].reason, LeftReason::Conflict);
    assert_eq!(bench.read("a.txt").unwrap(), "user\n");
    assert_eq!(bench.read("mine.txt").unwrap(), "user\n");
}

/// Two sessions of one host work in one folder at the same time.
#[tokio::test]
async fn another_sessions_changes_stay_and_are_its_own() {
    let bench = Bench::new([]);
    // one model answers both, each time what was given to it last
    let arguments = json!({"wait": true, "write": {"ours.txt": "ours\n"}});
    let [wait, _] = calls("bash", arguments);
    bench.model.push([wait]);
    let (ours, theirs) = (bench.session().await, bench.session().await);
    let running = tokio::spawn({
        let ours = ours.clone();
        async move { turn(&ours, "wait").await }
    });
    bench.started.notified().await;
    bench.model.push(write("theirs.txt", "theirs\n"));
    turn(&theirs, "write").await;
    bench.gate.notify_one();
    running.await.unwrap();
    let names = |changes: ish_data_plane::events::SessionChanges| -> Vec<String> {
        changes.files.into_iter().map(|file| file.path).collect()
    };
    let listed = ours.changes(changes_since(None)).await.unwrap();
    assert_eq!(names(listed), [bench.path("ours.txt")]);
    let listed = theirs.changes(changes_since(None)).await.unwrap();
    assert_eq!(names(listed), [bench.path("theirs.txt")]);
    let request = RestoreRequest {
        include_command_changes: true,
        ..restore(RestoreScope::Files)
    };
    ours.restore_checkpoint("cp-1", request).await.unwrap();
    assert_eq!(bench.read("theirs.txt").unwrap(), "theirs\n");
}

#[tokio::test]
async fn nothing_goes_back_while_a_turn_runs_and_no_turn_starts_meanwhile() {
    let bench = Bench::new([calls("bash", json!({"wait": true}))]);
    let session = bench.session().await;
    let running = tokio::spawn({
        let session = session.clone();
        async move { turn(&session, "wait").await }
    });
    bench.started.notified().await;
    let refused = session.restore_checkpoint("cp-1", restore(RestoreScope::Files));
    assert_eq!(refused.await.unwrap_err().code, UiErrorCode::TurnRunning);
    let refused = session.clear_checkpoint_files(None);
    assert_eq!(refused.await.unwrap_err().code, UiErrorCode::TurnRunning);
    // looking is allowed
    assert_eq!(session.checkpoints().await.unwrap().checkpoints.len(), 1);
    session.changes(changes_since(None)).await.unwrap();
    bench.gate.notify_one();
    running.await.unwrap();
    // the slot is free again after a restore, refused or not
    for id in ["cp-9", "cp-1"] {
        let _ = session
            .restore_checkpoint(id, restore(RestoreScope::Files))
            .await;
        assert!(!session.turn_running());
    }
    turn(&session, "goes on").await;
}

#[tokio::test]
async fn what_does_not_fit_is_refused() {
    let bench = Bench::new([write("a.txt", "agent\n")]);
    bench.put("other.txt", "user\n");
    let session = bench.session().await;
    turn(&session, "go").await;
    for id in [
        "cp-2",
        "cp-0",
        "cp-01",
        "cp-",
        "1",
        "",
        "cp-99999999999999999999",
    ] {
        let refused = session.restore_checkpoint(id, restore(RestoreScope::Files));
        let error = refused.await.unwrap_err();
        assert_eq!(error.code, UiErrorCode::ItemNotFound, "{id}");
        assert_eq!(error.details, json!({"kind": "checkpoint", "id": id}));
        let refused = session.preview_checkpoint(id, preview(RestoreScope::Files));
        assert_eq!(refused.await.unwrap_err().code, UiErrorCode::ItemNotFound);
        let refused = session.clear_checkpoint_files(Some(id));
        assert_eq!(refused.await.unwrap_err().code, UiErrorCode::ItemNotFound);
        let refused = session.changes(changes_since(Some(id)));
        assert_eq!(refused.await.unwrap_err().code, UiErrorCode::ItemNotFound);
    }
    let with = |scope, paths: &[&str]| RestoreRequest {
        paths: Some(paths.iter().map(|path| path.to_string()).collect()),
        ..restore(scope)
    };
    for request in [
        with(RestoreScope::Files, &["a.txt", "other.txt"]),
        with(RestoreScope::Files, &[]),
        with(RestoreScope::Conversation, &["a.txt"]),
    ] {
        let refused = session.restore_checkpoint("cp-1", request.clone());
        let error = refused.await.unwrap_err();
        assert_eq!(error.code, UiErrorCode::InvalidArgument, "{request:?}");
    }
    assert_eq!(bench.read("a.txt").unwrap(), "agent\n");
    assert_eq!(session.checkpoints().await.unwrap().checkpoints.len(), 1);
    let done = session
        .restore_checkpoint("cp-1", with(RestoreScope::Files, &["a.txt"]))
        .await
        .unwrap();
    assert_eq!(done.files.unwrap().deleted, [bench.path("a.txt")]);
}

#[tokio::test]
async fn cleared_copies_free_their_space_and_the_conversation_still_goes_back() {
    let bench = Bench::new([write("a.txt", "one\n"), write("a.txt", "two\n")]);
    bench.put("a.txt", "zero\n");
    let session = bench.session().await;
    let id = session.id().to_string();
    turn(&session, "first").await;
    turn(&session, "second").await;
    let before = session.checkpoints().await.unwrap().files_bytes;
    let cleared = session.clear_checkpoint_files(None).await.unwrap();
    assert_eq!(cleared.checkpoints_cleared, 2);
    assert!(cleared.freed_bytes > 0 && cleared.freed_bytes <= before);
    let event = bench.last(&id, "checkpoints_changed");
    assert_eq!(event["cleared_through"], 2);
    assert_eq!(event["freed_bytes"], cleared.freed_bytes);
    let list = session.checkpoints().await.unwrap();
    assert_eq!(list.files_bytes, before - cleared.freed_bytes);
    for checkpoint in &list.checkpoints {
        assert_eq!(checkpoint.files, RecordedFiles::Unavailable);
        assert_eq!(checkpoint.reason, Some(RecordReason::Cleared));
    }
    let refused = session.restore_checkpoint("cp-1", restore(RestoreScope::Both));
    let error = refused.await.unwrap_err();
    assert_eq!(error.code, UiErrorCode::Unavailable);
    assert_eq!(error.details["reason"], "cleared");
    assert_eq!(users(&session).len(), 2);
    session
        .restore_checkpoint("cp-1", restore(RestoreScope::Conversation))
        .await
        .unwrap();
    assert_eq!(users(&session).len(), 0);
}

#[tokio::test]
async fn the_list_of_changed_files_has_their_diffs() {
    let bench = Bench::new([
        write("a.txt", "one\n"),
        calls(
            "bash",
            json!({"write": {"bin": "\0\u{1}", ".env": "TOKEN=x\n"}, "delete": ["gone.txt"]}),
        ),
    ]);
    bench.put("a.txt", "zero\n");
    bench.put("gone.txt", "gone\n");
    let session = bench.session().await;
    turn(&session, "first").await;
    turn(&session, "second").await;
    let changes = session.changes(changes_since(None)).await.unwrap();
    assert!(!changes.truncated);
    assert_eq!(changes.since.checkpoint_id, None);
    let file = |name: &str| {
        let path = bench.path(name);
        let found = changes.files.iter().find(|file| file.path == path);
        found
            .unwrap_or_else(|| panic!("{name}: {changes:?}"))
            .clone()
    };
    let a = file("a.txt");
    assert_eq!(
        (a.status, a.attribution),
        (ChangeStatus::Modified, Attribution::Tool)
    );
    assert!(a.certain && a.current && !a.binary);
    assert_eq!((a.additions, a.deletions), (Some(1), Some(1)));
    assert!(a.diff.unwrap().ends_with("-zero\n+one\n"));
    let gone = file("gone.txt");
    assert_eq!(
        (gone.status, gone.attribution),
        (ChangeStatus::Deleted, Attribution::Command)
    );
    assert!(!gone.certain);
    let binary = file("bin");
    assert_eq!(binary.status, ChangeStatus::Added);
    assert!(binary.binary && binary.diff.is_none());
    assert_eq!(binary.diff_omitted, Some(DiffOmitted::Binary));
    let env = file(".env");
    assert!(env.diff.is_none() && env.diff_omitted.is_some());

    let quiet = session
        .changes(ChangesRequest {
            checkpoint_id: Some("cp-2".into()),
            diff: false,
        })
        .await
        .unwrap();
    assert_eq!(quiet.files.len(), 3);
    assert!(quiet
        .files
        .iter()
        .all(|file| file.diff.is_none() && file.diff_omitted.is_none()));
    bench.put("a.txt", "user\n");
    let changes = session.changes(changes_since(None)).await.unwrap();
    assert!(
        !changes
            .files
            .iter()
            .find(|file| file.path == bench.path("a.txt"))
            .unwrap()
            .current
    );
}

/// The key of the agent is in a prompt, in a file it writes and in a file it changes.
#[tokio::test]
async fn a_known_key_is_in_no_answer_and_no_row() {
    let with_key = format!("key = {KEY}\n");
    let bench = Bench::new([write("a.txt", &with_key), write("a.txt", "none\n")]);
    let session = bench.session().await;
    let id = session.id().to_string();
    turn(&session, &format!("use {KEY}")).await;
    turn(&session, "again").await;
    let mut said = vec![
        json!(session.checkpoints().await.unwrap()),
        json!(session.changes(changes_since(None)).await.unwrap()),
        json!(session.changes(changes_since(Some("cp-2"))).await.unwrap()),
    ];
    let done = session.restore_checkpoint("cp-1", restore(RestoreScope::Conversation));
    said.push(json!(done.await.unwrap()));
    said.push(json!(bench.events(&id)));
    let said = json!(said).to_string();
    assert!(!said.contains(KEY), "{said}");
    bench.host.shutdown().await;
    let mut folders = vec![bench.dir.path().join("store")];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                let found = bytes.windows(KEY.len()).any(|part| part == KEY.as_bytes());
                assert!(!found, "{}", path.display());
            }
        }
    }
}

/// The row of a checkpoint and what is said of it are stored with the start of its turn, or
/// nothing is.
#[tokio::test]
async fn a_turn_that_is_not_stored_leaves_no_checkpoint() {
    let bench = Bench::new([]);
    let session = bench.session().await;
    let id = session.id().to_string();
    bench
        .host
        .store()
        .write(false, |conn| {
            conn.execute_batch(
                "CREATE TRIGGER refused BEFORE INSERT ON ui_events WHEN NEW.kind='checkpoint_created' BEGIN SELECT RAISE(ABORT,'refused'); END",
            )
        })
        .unwrap();
    assert!(session.prompt(text("go")).await.is_err());
    assert!(!changes::has_record(bench.host.store(), &id));
    assert_eq!(bench.events(&id).len(), 0);
}

#[tokio::test]
async fn without_a_folder_the_conversation_still_goes_back() {
    let model = ScriptModel::new(vec![]);
    let (host, _) = super::tests::host_with(TestFactory::new(model, vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    turn(&session, "first").await;
    let list = session.checkpoints().await.unwrap();
    assert_eq!(list.files, RecordedFiles::Unavailable);
    assert_eq!(list.reason, Some(RecordReason::FolderMissing));
    let refused = session.restore_checkpoint("cp-1", restore(RestoreScope::Files));
    assert_eq!(
        refused.await.unwrap_err().details["reason"],
        "folder_missing"
    );
    session
        .restore_checkpoint("cp-1", restore(RestoreScope::Conversation))
        .await
        .unwrap();
    assert_eq!(users(&session).len(), 0);
}

#[tokio::test]
async fn a_deleted_session_leaves_no_copies() {
    let bench = Bench::new([write("a.txt", "one\n")]);
    bench.put("a.txt", "zero\n");
    let session = bench.session().await;
    let id = session.id().to_string();
    turn(&session, "go").await;
    assert_eq!(bench.copies(), 1);
    let deleted = bench.host.delete_session(&id).await.unwrap();
    assert_eq!(deleted.warnings, Vec::<String>::new());
    assert_eq!(bench.copies(), 0);
    assert_eq!(bench.read("a.txt").unwrap(), "one\n");
}

/// The process dies while a restore replaces `sub/a.txt`, whose folder `then` changes.
async fn cut_short(then: impl FnOnce(&Path)) -> (Bench, String) {
    let bench = Bench::new([write("sub/a.txt", "one\n")]);
    std::fs::create_dir(bench.root.join("sub")).unwrap();
    bench.put("sub/a.txt", "zero\n");
    cut_short_at("a.txt", RestoreScope::Files, bench, then).await
}

/// The process dies when a restore of `bench`'s first turn gets to `file`.
async fn cut_short_at(
    file: &'static str,
    scope: RestoreScope,
    bench: Bench,
    then: impl FnOnce(&Path),
) -> (Bench, String) {
    let session = bench.session().await;
    let id = session.id().to_string();
    turn(&session, "go").await;
    drop(session);
    let bench = bench.restart().await;
    let store = bench.host.store().clone();
    let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let folders = [bench.root.clone()];
        let tracker =
            ChangeTracker::open(&store, &id, &folders, changes::Limits::default()).unwrap();
        hooks::set(Some(Box::new(move |step, path| {
            assert!(step != "noted" || !path.ends_with(file), "died");
        })));
        let mut add = |row: changes::NewCheckpoint| {
            let write = [CheckpointWrite::Add(Box::new(row))];
            store
                .write(false, |conn| write_rows(conn, &id, &write, 99))
                .map_err(|error| panic!("{error}"))
        };
        let selection = changes::Selection {
            paths: None,
            include_command_changes: false,
        };
        let mut restoring = changes::Restoring {
            scope,
            end: &mut |_, _| unreachable!(),
            add: &mut add,
        };
        tracker
            .restore_files(1, &selection, &mut restoring)
            .map(drop)
    }));
    hooks::set(None);
    assert!(died.is_err());
    then(&bench.root);
    (bench, id)
}

#[tokio::test]
async fn a_restore_that_was_cut_short_is_told_and_finished() {
    let (bench, id) = cut_short(|_| {}).await;
    let session = bench.host.load_session(&id, None).await.unwrap().session;
    let list = session.checkpoints().await.unwrap();
    let open = list.checkpoints[0].restore_incomplete.clone().unwrap();
    assert_eq!(open.checkpoint_id, "cp-1");
    assert_eq!(open.paths.len(), 1);
    let refused = session.clear_checkpoint_files(None);
    assert_eq!(refused.await.unwrap_err().code, UiErrorCode::InvalidRequest);
    let done = session
        .restore_checkpoint("cp-1", restore(RestoreScope::Files))
        .await
        .unwrap();
    assert_eq!(done.undo_checkpoint_id, "cp-2");
    assert_eq!(bench.read("sub/a.txt").unwrap(), "zero\n");
    let list = session.checkpoints().await.unwrap();
    assert_eq!(list.checkpoints[0].restore_incomplete, None);
}

#[tokio::test]
async fn a_load_says_which_file_a_cut_short_restore_lost_sight_of() {
    let (bench, id) = cut_short(|root| {
        std::fs::rename(root.join("sub"), root.join("moved")).unwrap();
    })
    .await;
    bench.host.load_session(&id, None).await.unwrap();
    let warning = bench.last(&id, "warning");
    assert_eq!(warning["code"], "restore_cut_short");
    assert_eq!(
        warning["path"],
        bench.root.join("sub").join("a.txt").display().to_string()
    );
    assert!(warning["message"]
        .as_str()
        .unwrap()
        .contains(".ish-restore-"));
}

#[tokio::test]
async fn a_delete_that_would_lose_a_file_is_refused() {
    let (bench, id) = cut_short(|root| {
        // what stands where the folder was does not say what became of the file
        std::fs::rename(root.join("sub"), root.join("moved")).unwrap();
        std::fs::write(root.join("sub"), "a file").unwrap();
    })
    .await;
    for _ in 0..2 {
        let error = bench.host.delete_session(&id).await.unwrap_err();
        assert_eq!(error.code, UiErrorCode::Unavailable);
        assert_eq!(error.details["reason"], "restore_incomplete");
        assert!(bench.host.summary(&id).is_ok());
        assert_eq!(bench.copies(), 1);
    }
    std::fs::remove_file(bench.root.join("sub")).unwrap();
    let deleted = bench.host.delete_session(&id).await.unwrap();
    assert_eq!(deleted.warnings.len(), 1);
    assert!(deleted.warnings[0].contains("sub"));
    assert_eq!(bench.copies(), 0);
    assert!(bench.host.summary(&id).is_err());
}

/// The parts of the last user message the model got.
fn last_message(session: &Arc<Session>) -> Vec<String> {
    let history = session.history();
    let last = history.iter().rfind(|message| message["role"] == "user");
    let parts = last.unwrap()["content"].as_array().unwrap().clone();
    let text = |part: Value| part["text"].as_str().unwrap().to_string();
    parts.into_iter().map(text).collect()
}

/// The model is told once which files went back, also after a restart, and the log shows the
/// prompt as it was typed.
#[tokio::test]
async fn the_next_message_names_the_files_that_went_back() {
    let bench = Bench::new([write("a.txt", "one\n"), write("new.txt", "made\n")]);
    bench.put("a.txt", "zero\n");
    let session = bench.session().await;
    let id = session.id().to_string();
    turn(&session, "first").await;
    turn(&session, "second").await;
    session
        .restore_checkpoint("cp-1", restore(RestoreScope::Files))
        .await
        .unwrap();
    drop(session);
    let bench = bench.restart().await;
    let session = bench.host.load_session(&id, None).await.unwrap().session;
    let events = turn(&session, "third").await;
    assert_eq!(
        events[0].payload["prompt"],
        json!([{"type": "text", "text": "third"}])
    );
    let told = last_message(&session);
    assert_eq!(told.len(), 2, "{told:?}");
    let (a, new) = (bench.path("a.txt"), bench.path("new.txt"));
    assert!(told[0].ends_with(&format!(": {a}, {new}]")), "{told:?}");
    assert_eq!(told[1], "third");
    turn(&session, "fourth").await;
    assert_eq!(last_message(&session), ["fourth"]);
    // the message that told it is hidden: the next one tells it again
    let list = session.checkpoints().await.unwrap();
    let third = &list.checkpoints[1].checkpoint_id;
    session
        .restore_checkpoint(third, restore(RestoreScope::Conversation))
        .await
        .unwrap();
    turn(&session, "fifth").await;
    assert_eq!(last_message(&session), told_again(&told, "fifth"));
}

fn told_again(told: &[String], prompt: &str) -> [String; 2] {
    [told[0].clone(), prompt.to_string()]
}

/// Files and conversation go back together: there is nothing to tell. A file that was left is
/// not named either.
#[tokio::test]
async fn a_conversation_that_goes_back_with_its_files_is_told_nothing() {
    let bench = Bench::new([write("a.txt", "one\n"), write("b.txt", "one\n")]);
    let session = bench.session().await;
    turn(&session, "first").await;
    turn(&session, "second").await;
    session
        .restore_checkpoint("cp-2", restore(RestoreScope::Files))
        .await
        .unwrap();
    bench.put("a.txt", "the user's\n");
    let done = session
        .restore_checkpoint("cp-1", restore(RestoreScope::Both))
        .await
        .unwrap();
    assert_eq!(done.files.unwrap().left.len(), 1);
    turn(&session, "again").await;
    assert_eq!(last_message(&session), ["again"]);
}

/// A secret in the name of a file reaches neither the model nor the stored state.
#[tokio::test]
async fn the_names_of_files_that_went_back_are_masked() {
    let name = format!("{KEY}.txt");
    let bench = Bench::new([write(&name, "one\n")]);
    let session = bench.session().await;
    turn(&session, "first").await;
    session
        .restore_checkpoint("cp-1", restore(RestoreScope::Files))
        .await
        .unwrap();
    let state = bench
        .host
        .store()
        .load_state(session.id())
        .unwrap()
        .unwrap();
    assert_eq!(state.restored_files.len(), 1);
    assert!(!json!(state).to_string().contains(KEY));
    turn(&session, "second").await;
    let told = last_message(&session);
    assert!(
        !told[0].contains(KEY) && told[0].contains(".txt"),
        "{told:?}"
    );
}

/// A session with two files a restore was to take back, of which it got to the first.
async fn half_restored(scope: RestoreScope) -> (Bench, String) {
    let both = [
        response(
            None,
            vec![
                call("c1", "write", json!({"path": "a.txt", "content": "one\n"})),
                call("c2", "write", json!({"path": "b.txt", "content": "one\n"})),
            ],
        ),
        response(Some("done"), vec![]),
    ];
    let bench = Bench::new([both, write("c.txt", "one\n")]);
    bench.put("a.txt", "zero\n");
    bench.put("b.txt", "zero\n");
    cut_short_at("b.txt", scope, bench, |_| {}).await
}

/// A restore that was cut short ends with its event when a turn gives it up, and the model is told
/// of what it did.
#[tokio::test]
async fn a_turn_that_gives_up_a_restore_says_so() {
    let (bench, id) = half_restored(RestoreScope::Both).await;
    let session = bench.host.load_session(&id, None).await.unwrap().session;
    let (a, b) = (bench.path("a.txt"), bench.path("b.txt"));
    let events = turn(&session, "go on").await;
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(
        kinds[..3],
        ["turn_start", "checkpoint_restored", "checkpoint_created"]
    );
    let ended = &events[1].payload;
    assert_eq!(
        (&ended["checkpoint_id"], &ended["undo_checkpoint_id"]),
        (&json!("cp-1"), &json!("cp-2"))
    );
    assert_eq!(ended["restore"], "both");
    assert_eq!(
        ended["files"],
        json!({"restored": [a], "deleted": [], "failed": [],
               "left": [{"path": b, "reason": "interrupted"}]})
    );
    assert_eq!(ended["conversation"], Value::Null);
    let notes = ended["notes"].as_array().unwrap();
    assert!(
        notes
            .iter()
            .any(|note| note.as_str().unwrap().contains("before the conversation")),
        "{notes:?}"
    );
    assert!(last_message(&session)[0].ends_with(&format!(": {a}]")));
    // it has ended for good, and the list keeps what it left
    let list = session.checkpoints().await.unwrap();
    assert_eq!(list.checkpoints[1].restore_incomplete, None);
    assert_eq!(list.checkpoints[1].interrupted, [b]);
    assert!(list.checkpoints[0].interrupted.is_empty());
    let again = turn(&session, "and on").await;
    assert!(again
        .iter()
        .all(|event| event.kind != "checkpoint_restored"));
    // what it did can be undone
    session
        .restore_checkpoint("cp-2", restore(RestoreScope::Files))
        .await
        .unwrap();
    assert_eq!(bench.read("a.txt").unwrap(), "one\n");
}

/// So does another restore that gives it up.
#[tokio::test]
async fn a_restore_that_gives_up_another_says_so() {
    let (bench, id) = half_restored(RestoreScope::Files).await;
    let session = bench.host.load_session(&id, None).await.unwrap().session;
    let before = session.last_sequence();
    session
        .restore_checkpoint("cp-2", restore(RestoreScope::Files))
        .await
        .unwrap();
    let ended: Vec<Value> = (bench.events(&id).into_iter())
        .filter(|event| event.sequence > before && event.kind == "checkpoint_restored")
        .map(|event| event.payload)
        .collect();
    assert_eq!(ended.len(), 2, "{ended:?}");
    assert_eq!(ended[0]["checkpoint_id"], "cp-1");
    assert_eq!(ended[0]["files"]["left"][0]["reason"], "interrupted");
    assert_eq!(ended[1]["checkpoint_id"], "cp-2");
    let note = ended[1]["notes"][0].as_str().unwrap();
    assert!(note.contains("b.txt"), "{note}");
}

/// Without a place for the copies the turn runs, and that nothing is recorded is said once.
#[tokio::test]
async fn a_record_that_cannot_be_kept_stops_no_turn() {
    let bench = Bench::new([write("a.txt", "one\n"), write("a.txt", "two\n")]);
    let session = bench.session().await;
    let id = session.id().to_string();
    bench
        .host
        .store()
        .write(false, |conn| {
            conn.execute_batch("DROP TABLE ui_file_changes")
        })
        .unwrap();
    for prompt in ["first", "second"] {
        let events = turn(&session, prompt).await;
        assert_eq!(events.last().unwrap().payload["stop_reason"], "end_turn");
    }
    assert_eq!(bench.read("a.txt").unwrap(), "two\n");
    let warnings: Vec<_> = bench
        .events(&id)
        .into_iter()
        .filter(|event| event.kind == "warning")
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].payload["code"], "change_recording_stopped");
}

/// What changes while a job runs may be the job's; what changes after it ended is not the session's.
#[tokio::test]
async fn a_background_job_may_change_files_until_it_ends() {
    let bench = Bench::new([
        calls("bash", json!({"wait": true})),
        write("agent.txt", "agent\n"),
    ]);
    let session = bench.session().await;
    let running = tokio::spawn({
        let session = session.clone();
        async move { turn(&session, "serve").await }
    });
    bench.started.notified().await;
    let job = json!({"job_id": "j1", "pid": std::process::id(), "command": "serve",
        "started_at": 1, "state": "running"});
    let job = serde_json::from_value(job).unwrap();
    bench.jobs.started(session.id(), job);
    bench.gate.notify_one();
    running.await.unwrap();
    bench.put("late.txt", "job or user\n");
    bench.jobs.ended("j1", Some(0), None);
    let database = bench.dir.path().join("store/sessions.db");
    let periods = || {
        let open = rusqlite::Connection::open(&database).unwrap();
        let sql = "SELECT count(*) FROM ui_command_periods WHERE background=1";
        open.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap()
    };
    let patience = std::time::Instant::now();
    while periods() > 0 {
        assert!(patience.elapsed() < Duration::from_secs(20), "still open");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bench.put("mine.txt", "the user's\n");
    turn(&session, "write").await;
    let changes = session.changes(changes_since(None)).await.unwrap();
    let mut found: Vec<_> = (changes.files.iter())
        .map(|file| (file.path.as_str(), file.attribution, file.certain))
        .collect();
    found.sort_by_key(|file| file.0.to_string());
    let (agent, late) = (bench.path("agent.txt"), bench.path("late.txt"));
    assert_eq!(
        found,
        [
            (agent.as_str(), Attribution::Tool, true),
            (late.as_str(), Attribution::Command, false),
        ]
    );
}

/// How a client asks for one operation of session `id`: its answer, or the code of its error.
#[async_trait]
trait Client {
    async fn ask(&self, operation: &str, id: &str, members: Value) -> Result<Value, String>;
    async fn load(&self, id: &str);
}

struct OverAcp(Arc<crate::acp::test_support::MockClient>, String);

#[async_trait]
impl Client for OverAcp {
    async fn ask(&self, operation: &str, id: &str, mut members: Value) -> Result<Value, String> {
        let method = match operation {
            "checkpoints" => "_ish/session/checkpoints/list",
            "preview" => "_ish/session/checkpoints/preview",
            "restore" => "_ish/session/checkpoints/restore",
            "clear" => "_ish/session/checkpoints/clear_files",
            _ => "_ish/session/changes",
        };
        members["sessionId"] = json!(id);
        let answer = self.0.request(method, members).await;
        answer.map_err(|error| error["data"]["code"].as_str().unwrap_or("?").to_string())
    }
    async fn load(&self, id: &str) {
        let members = json!({"sessionId": id, "cwd": self.1, "mcpServers": []});
        self.0.request("session/load", members).await.unwrap();
    }
}

struct OverHttp(crate::http_api::SessionApi);

impl OverHttp {
    async fn send(&self, method: &str, path: String, body: Option<Value>) -> Result<Value, String> {
        let (path, query) = match path.split_once('?') {
            Some((path, query)) => (path.to_string(), Some(query.to_string())),
            None => (path, None),
        };
        let request = crate::http_api::ApiRequest {
            method: method.into(),
            path,
            query,
            headers: vec![],
            body: body
                .map(|body| body.to_string().into_bytes())
                .unwrap_or_default(),
        };
        match self.0.handle(request).await {
            crate::http_api::ApiReply::Json { status: 200, body } => Ok(body),
            crate::http_api::ApiReply::Json { body, .. } => {
                Err(body["code"].as_str().unwrap_or("?").to_string())
            }
            other => panic!("{other:?}"),
        }
    }
}

#[async_trait]
impl Client for OverHttp {
    async fn ask(&self, operation: &str, id: &str, mut members: Value) -> Result<Value, String> {
        let base = format!("/api/sessions/{id}");
        let checkpoint = members["checkpoint_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let (method, path) = match operation {
            "checkpoints" => ("GET", format!("{base}/checkpoints")),
            "preview" => {
                let restore = members["restore"].as_str().unwrap();
                (
                    "GET",
                    format!("{base}/checkpoints/{checkpoint}?restore={restore}"),
                )
            }
            "restore" => {
                members.as_object_mut().unwrap().remove("checkpoint_id");
                ("POST", format!("{base}/checkpoints/{checkpoint}/restore"))
            }
            "clear" => ("POST", format!("{base}/checkpoints/clear_files")),
            _ => ("GET", format!("{base}/changes?diff=true")),
        };
        let body = (method == "POST").then_some(members);
        self.send(method, path, body).await
    }
    async fn load(&self, id: &str) {
        let path = format!("/api/sessions/{id}/load");
        self.send("POST", path, Some(json!({}))).await.unwrap();
    }
}

async fn over_acp(bench: &Bench) -> Box<dyn Client> {
    let client = crate::acp::test_support::serve(&bench.host, Default::default());
    client.initialize(json!({})).await;
    Box::new(OverAcp(client, bench.root.display().to_string()))
}

fn over_http(bench: &Bench) -> Box<dyn Client> {
    Box::new(OverHttp(crate::http_api::SessionApi::new(
        bench.host.clone(),
        crate::http_api::ApiPolicy {
            allow_agent_options: false,
        },
        crate::http_api::ClientLimits::default(),
    )))
}

/// Every operation as a client asks for it, with two sessions in one folder, and after a restart.
#[tokio::test]
async fn a_client_goes_back_over_acp_and_over_http() {
    for http in [false, true] {
        let bench = Bench::new([write("a.txt", "one\n"), write("theirs.txt", "theirs\n")]);
        bench.put("a.txt", "zero\n");
        let (ours, theirs) = (bench.session().await, bench.session().await);
        turn(&ours, "ours").await;
        turn(&theirs, "theirs").await;
        let (id, other) = (ours.id().to_string(), theirs.id().to_string());
        drop((ours, theirs));
        let client = if http {
            over_http(&bench)
        } else {
            over_acp(&bench).await
        };
        let list = client.ask("checkpoints", &id, json!({})).await.unwrap();
        assert_eq!(list["checkpoints"][0]["checkpoint_id"], "cp-1");
        assert_eq!(list["checkpoints"][0]["prompt_preview"], "ours");
        drop(client);

        let bench = bench.restart().await;
        let client = if http {
            over_http(&bench)
        } else {
            over_acp(&bench).await
        };
        let missing = client.ask("checkpoints", &id, json!({})).await;
        assert_eq!(missing.unwrap_err(), "session_not_found");
        client.load(&id).await;
        client.load(&other).await;
        let again = client.ask("checkpoints", &id, json!({})).await.unwrap();
        assert_eq!(again, list);
        let changes = client
            .ask("changes", &id, json!({"diff": true}))
            .await
            .unwrap();
        assert_eq!(changes["files"].as_array().unwrap().len(), 1);
        assert_eq!(changes["files"][0]["path"], bench.path("a.txt"));
        assert_eq!(changes["files"][0]["certain"], true);
        let both = json!({"checkpoint_id": "cp-1", "restore": "both"});
        let plan = client.ask("preview", &id, both.clone()).await.unwrap();
        assert_eq!(plan["files"][0]["state"], "ready");
        assert_eq!(plan["conversation"]["turns"], 1);
        let done = client.ask("restore", &id, both).await.unwrap();
        assert_eq!(done["files"]["restored"], json!([bench.path("a.txt")]));
        assert_eq!(done["conversation"]["prompt"][0]["text"], "ours");
        assert_eq!(done["head_moved"], false);
        assert_eq!(bench.read("a.txt").unwrap(), "zero\n");
        assert_eq!(bench.read("theirs.txt").unwrap(), "theirs\n");
        let cleared = client.ask("clear", &id, json!({})).await.unwrap();
        assert_eq!(cleared["checkpoints_cleared"], 2);
        let refused = json!({"checkpoint_id": "cp-1", "restore": "files"});
        let refused = client.ask("restore", &id, refused).await;
        assert_eq!(refused.unwrap_err(), "unavailable");
        // the other session has its own
        let list = client.ask("checkpoints", &other, json!({})).await.unwrap();
        assert_eq!(list["checkpoints"].as_array().unwrap().len(), 1);
        assert_eq!(list["files"], "available");
    }
}
