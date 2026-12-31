//! What commands of a session leave in files is masked once nobody writes it any more.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[cfg(unix)]
use ish_caps::jobs::with_output_masker;
use ish_caps::jobs::{set_output_masker, with_job_owner};
use ish_caps::output_mask::{CallOutput, Reach};
use ish_caps::{LocalSandbox, ToolSelection};
use ish_data_plane::masking::SecretMasker;
use ish_data_plane::redact::Redactor;
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(unix)]
use std::time::{Duration, Instant};

const SECRET: &str = "correct-horse-battery";

struct Work {
    dir: tempfile::TempDir,
    bash: Arc<dyn ToolBackend>,
    #[cfg(unix)]
    jobs: ish_caps::jobs::JobController,
    owner: String,
    masker: Arc<Redactor>,
}

impl Work {
    fn new(owner: &str) -> Self {
        let work = Self::unknown(owner);
        set_output_masker(owner, &work.masker, Reach::Session);
        work
    }

    /// Of a session whose secrets are not known in this process yet.
    fn unknown(owner: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        std::fs::create_dir(&root).unwrap();
        let sandbox =
            LocalSandbox::new(root.to_str().unwrap()).with_output_dir(dir.path().join("out"));
        let masker = Arc::new(Redactor::from(&SecretMasker::new(vec![SECRET.into()])));
        #[cfg(unix)]
        let jobs = sandbox.job_controller().unwrap();
        let bash = Arc::new(sandbox)
            .coding_tools(&ToolSelection {
                ..Default::default()
            })
            .tools
            .into_iter()
            .find(|tool| tool.name() == "bash")
            .unwrap();
        Self {
            dir,
            bash,
            #[cfg(unix)]
            jobs,
            owner: owner.into(),
            masker,
        }
    }

    async fn run(&self, command: &str) -> String {
        let call = self.bash.call(json!({"command": command}));
        with_job_owner(Some(self.owner.as_str().into()), call)
            .await
            .unwrap()
    }

    fn files(&self, folder: &str, end: &str) -> Vec<PathBuf> {
        let entries = std::fs::read_dir(self.dir.path().join(folder));
        let mut files: Vec<_> = entries
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().ends_with(end))
            .collect();
        files.sort();
        files
    }
}

fn text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[cfg(unix)]
async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "not in time: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commands_output_file_is_masked_when_the_call_returns() {
    let work = Work::new("mask-1");
    let result = work.run(&format!("echo a {SECRET} b")).await;
    // The result itself is masked by the run, which gives the secret a name the model can use.
    assert_eq!(result, format!("a {SECRET} b\n"));
    let files = work.files("out", ".out");
    assert_eq!(text(&files[0]), "a ********************* b\n");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_jobs_log_is_masked_when_the_job_has_ended_and_not_before() {
    let work = Work::new("mask-2");
    let go = work.dir.path().join("go");
    // known by its form, to a host that opens the store too
    let key = format!("ghp_{}", "k".repeat(36));
    work.run(&format!(
        "(sleep 0.3; echo log {SECRET} {key}; while [ ! -e '{}' ]; do sleep 0.02; done; echo end) & echo out {SECRET}",
        go.display()
    ))
    .await;
    assert_eq!(
        text(&work.files("out", ".out")[0]),
        "out *********************\n"
    );
    until("the job writes", || {
        !work.files("out/jobs", ".log").is_empty()
    })
    .await;
    let log = work.files("out/jobs", ".log").remove(0);
    until("a line", || text(&log).ends_with('\n')).await;
    // A host that opens its store now leaves the file alone.
    let logs = vec![log.clone()];
    ish_caps::output_mask::mask_left_behind(
        Vec::new(),
        Vec::new(),
        move || logs,
        Redactor::default,
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(text(&log), format!("log {SECRET} {key}\n"));
    std::fs::write(&go, "").unwrap();
    until("the log is masked", || !text(&log).contains(SECRET)).await;
    let masked = format!("log {} {}\nend\n", "*".repeat(21), "*".repeat(40));
    assert_eq!(text(&log), masked);
}

/// A host whose store is held up keeps no other host's logs from being masked.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_is_held_up_holds_up_no_other_look() {
    let dir = tempfile::tempdir().unwrap();
    let (entered, waits) = std::sync::mpsc::channel();
    let (go_on, held) = std::sync::mpsc::channel::<()>();
    let find = move || {
        entered.send(()).unwrap();
        let _ = held.recv();
        Vec::new()
    };
    ish_caps::output_mask::mask_left_behind(Vec::new(), Vec::new(), find, Redactor::default);
    waits.recv().unwrap();
    let log = dir.path().join("job.log");
    std::fs::write(&log, format!("ghp_{}\n", "k".repeat(36))).unwrap();
    let logs = vec![log.clone()];
    ish_caps::output_mask::mask_left_behind(
        Vec::new(),
        Vec::new(),
        move || logs,
        Redactor::default,
    );
    until("the other log is masked", || {
        text(&log) == format!("{}\n", "*".repeat(40))
    })
    .await;
    go_on.send(()).unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_output_of_a_cancelled_call_is_masked() {
    let work = Work::new("mask-3");
    let command = format!("echo {SECRET}; sleep 60");
    tokio::select! {
        _ = work.run(&command) => panic!("it sleeps"),
        _ = until("the command writes", || {
            work.files("out", ".out").first().is_some_and(|out| text(out).contains(SECRET))
        }) => {}
    }
    let out = work.files("out", ".out").remove(0);
    until("it is masked", || !text(&out).contains(SECRET)).await;
    assert_eq!(text(&out), "*********************\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_full_result_of_a_search_is_masked_where_it_is_kept() {
    let work = Work::new("mask-4");
    let lines = format!("found {SECRET} {}\n", "word ".repeat(80)).repeat(400);
    std::fs::write(work.dir.path().join("work/log.txt"), lines).unwrap();
    let sandbox = LocalSandbox::new(work.dir.path().join("work").to_str().unwrap())
        .with_output_dir(work.dir.path().join("found"));
    let tools = Arc::new(sandbox)
        .coding_tools(&ToolSelection {
            grep: true,
            ..Default::default()
        })
        .tools;
    let grep = tools.iter().find(|tool| tool.name() == "grep").unwrap();
    let call = grep.call(json!({"pattern": "found"}));
    with_job_owner(Some(work.owner.as_str().into()), call)
        .await
        .unwrap();
    let kept = text(&work.files("found", ".out")[0]);
    assert!(
        kept.contains("found *********************"),
        "{}",
        &kept[..200]
    );
    assert!(!kept.contains(SECRET));
}

/// The session's secrets become known only while its job runs, as they do for a job taken over from another
/// process: its log is masked with them when it ends.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_jobs_log_is_masked_with_what_is_known_when_it_ends() {
    let work = Work::unknown("mask-5");
    let go = work.dir.path().join("go");
    let waits = format!("while [ ! -e '{}' ]; do sleep 0.02; done", go.display());
    work.run(&format!("({waits}; echo log {SECRET}) & echo out {SECRET}"))
        .await;
    set_output_masker(&work.owner, &work.masker, Reach::Session);
    std::fs::write(&go, "").unwrap();
    until("the log is masked", || {
        let logs = work.files("out/jobs", ".log");
        logs.first().is_some_and(|log| text(log).ends_with("*\n"))
    })
    .await;
    let log = work.files("out/jobs", ".log").remove(0);
    assert_eq!(text(&log), "log *********************\n");
    // The call's result was given before: by form alone, which does not count as masked with them.
    let out = work.files("out", ".out").remove(0);
    until("the output is masked", || !text(&out).contains(SECRET)).await;
}

/// A file masked by form alone, because the session's secrets were not known, is masked again with them.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_masked_without_the_sessions_secrets_is_masked_again_with_them() {
    let work = Work::unknown("mask-6");
    let key = format!("ghp_{}", "k".repeat(36));
    work.run(&format!("echo {key} {SECRET}")).await;
    let out = work.files("out", ".out").remove(0);
    assert_eq!(text(&out), format!("{} {SECRET}\n", "*".repeat(40)));
    let call = CallOutput::of_out(&out).unwrap();
    call.mask(&work.masker, Reach::Session).unwrap();
    assert_eq!(
        text(&out),
        format!("{} {}\n", "*".repeat(40), "*".repeat(21))
    );
}

/// A run without a session: its files are masked as its results are.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_files_of_a_run_without_a_session_are_masked_as_its_results_are() {
    let work = Work::unknown("");
    let call = |masker| {
        let command = json!({"command": format!("(sleep 0.3; echo log {SECRET}) & echo {SECRET}")});
        with_output_masker(masker, work.bash.call(command))
    };
    call(Some(work.masker.clone())).await.unwrap();
    assert_eq!(
        text(&work.files("out", ".out")[0]),
        "*********************\n"
    );
    until("the log is masked", || {
        let logs = work.files("out/jobs", ".log");
        logs.first()
            .is_some_and(|log| text(log) == "log *********************\n")
    })
    .await;
    // A run whose results are not masked keeps what its commands wrote.
    for out in work.files("out", ".out") {
        std::fs::remove_file(out).unwrap();
    }
    call(None).await.unwrap();
    assert_eq!(text(&work.files("out", ".out")[0]), format!("{SECRET}\n"));
}

/// A one-shot run ends, and its process with it, only once its files are masked.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_a_run_waits_until_its_logs_are_masked() {
    use std::os::fd::AsRawFd;
    let work = Work::unknown("");
    let command =
        json!({"command": format!("(sleep 0.3; echo log {SECRET}; sleep 60) & echo out")});
    let call = with_output_masker(Some(work.masker.clone()), work.bash.call(command));
    (ish_caps::jobs::with_job_run(Some("run-1".into()), call).await).unwrap();
    let logs = || work.files("out/jobs", ".log");
    until("the job has written", || {
        logs().first().is_some_and(|log| text(log).contains(SECRET))
    })
    .await;
    // a writer that lets go a while after the job ended
    let log = logs().remove(0);
    let held = std::fs::File::open(&log).unwrap();
    // SAFETY: the descriptor is open.
    assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_SH) }, 0);
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        drop(held);
    });
    work.jobs.finish_run("run-1", false).await;
    let left = text(&log);
    writer.join().unwrap();
    assert_eq!(left, "log *********************\n");
}
