use super::super::tests::{host_with, ScriptModel, TestFactory};
use super::super::*;
use super::*;
use ish_data_plane::events::{SessionOptions, UiErrorCode};
use ish_data_plane::masking::SecretMasker;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// A session with one job whose log is `log`.
async fn with_job(log: Option<&Path>) -> (SessionHost, Arc<ProcessJobs>, Arc<Session>) {
    let (host, jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    jobs.started(
        session.id(),
        JobInfo {
            job_id: "j1".into(),
            pid: i64::from(std::process::id()),
            command: "serve".into(),
            started_at: 1,
            state: "running".into(),
            exit_code: None,
            tracking: None,
            log_path: log.map(|log| log.to_string_lossy().into_owned()),
        },
    );
    settle(|| !session.jobs().is_empty()).await;
    (host, jobs, session)
}

async fn settle(mut done: impl FnMut() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("it never came");
}

/// Until the session has recorded the job's end.
async fn ended(session: &Session) {
    settle(|| {
        let state = session.state.lock();
        !state.jobs.is_empty() && state.jobs.iter().all(|job| job.state == "exited")
    })
    .await;
}

/// Writes to the log and gives its writer. A job that writes on keeps it open, as a real one does: ish masks a log that
/// nobody has open for writing, and Windows lets nobody else write it for that moment.
fn append(log: &Path, bytes: &[u8]) -> std::fs::File {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    file.write_all(bytes).unwrap();
    file
}

async fn read(session: &Session, position: u64, max: Option<usize>) -> Part {
    let position = i64::try_from(position).unwrap();
    session.read_job("j1", position, max).await.unwrap()
}

#[tokio::test]
async fn a_running_jobs_output_is_read_from_a_position_as_it_grows() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    let mut writer = append(&log, b"one\ntwo\nthr");
    let (_host, _jobs, session) = with_job(Some(&log)).await;
    let first = read(&session, 0, None).await;
    assert_eq!(
        first.text, "one\ntwo\n",
        "a line being written is held back"
    );
    assert_eq!((first.position, first.next_position, first.end), (0, 8, 11));
    assert_eq!((first.state.as_str(), first.finished), ("running", false));
    let none = read(&session, first.next_position, None).await;
    assert_eq!((none.text.as_str(), none.next_position), ("", 8));
    writer.write_all(b"ee\n").unwrap();
    let next = read(&session, 8, None).await;
    assert_eq!((next.text.as_str(), next.next_position), ("three\n", 14));
    // past the end there is nothing, and the position the reader goes on from is a real one
    let past = read(&session, 9_999, None).await;
    assert_eq!((past.text.as_str(), past.next_position), ("", 14));
    assert_eq!(past.skipped, 0);
}

/// A client that still holds a session which was deleted meanwhile is told so, whatever job it names.
#[tokio::test]
async fn the_output_of_a_deleted_sessions_job_is_not_found_with_its_session() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    append(&log, b"one\n");
    let (host, jobs, session) = with_job(Some(&log)).await;
    settle(|| !session.state.lock().jobs.is_empty()).await;
    jobs.ended("j1", Some(0), None);
    ended(&session).await;
    host.delete_session(session.id()).await.unwrap();
    for job in ["j1", "nope"] {
        let gone = session.job_output(job, Default::default()).await;
        assert_eq!(gone.unwrap_err().code, UiErrorCode::SessionNotFound);
    }
}

#[tokio::test]
async fn an_ended_jobs_output_is_read_to_its_last_byte_and_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    append(&log, b"one\nno newline");
    let (host, jobs, session) = with_job(Some(&log)).await;
    settle(|| !session.state.lock().jobs.is_empty()).await;
    assert_eq!(read(&session, 0, None).await.text, "one\n");
    jobs.ended("j1", Some(3), None);
    ended(&session).await;
    let all = read(&session, 4, None).await;
    assert_eq!((all.text.as_str(), all.finished), ("no newline", true));
    assert_eq!((all.state.as_str(), all.exit_code), ("exited", Some(3)));
    let id = session.id().to_string();
    session.close().await;
    drop(session);
    let loaded = host.load_session(&id, None).await.unwrap().session;
    assert_eq!(read(&loaded, 0, None).await.text, "one\nno newline");
}

#[tokio::test]
async fn reads_are_bounded_and_together_give_everything_once() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    let mut all = String::new();
    for n in 0..3_000 {
        all += &format!("line {n} äöü\n");
    }
    all += &"word ".repeat(1_500);
    all += &"€".repeat(2_000);
    all += " token: ";
    all += &"y".repeat(3_000);
    append(&log, all.as_bytes());
    let (_host, jobs, session) = with_job(Some(&log)).await;
    jobs.ended("j1", Some(0), None);
    ended(&session).await;
    for ask in [1, 1_500, 5_000] {
        let (mut got, mut at) = (String::new(), 0);
        loop {
            let part = read(&session, at, Some(ask)).await;
            assert!(part.next_position - part.position <= ask.max(MIN_READ) as u64 + 256);
            assert_eq!(part.position, at, "with reads of {ask}");
            assert!(part.next_position > at || part.finished, "stuck at {at}");
            got += &part.text;
            at = part.next_position;
            if part.finished {
                break;
            }
        }
        assert!(got == all, "with reads of {ask}");
    }
    let most = read(&session, 0, Some(usize::MAX)).await;
    assert!(most.next_position <= MAX_READ as u64);
}

#[tokio::test]
async fn output_rotated_away_is_reported_as_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    // as the writer leaves it after two rotations: the kept file begins at 100
    let old = "b".repeat(59) + "\n" + &"c".repeat(39) + "\n";
    std::fs::write(dir.path().join("job.log.1"), old).unwrap();
    std::fs::write(&log, "new\n").unwrap();
    std::fs::write(dir.path().join("job.log.pos"), "200").unwrap();
    let (_host, _jobs, session) = with_job(Some(&log)).await;
    let part = read(&session, 40, None).await;
    // with the line that was cut where it begins
    assert_eq!((part.skipped, part.position), (120, 160));
    assert_eq!((part.next_position, part.end), (204, 204));
    assert_eq!(part.text, "c".repeat(39) + "\nnew\n");
    let within = read(&session, 110, None).await;
    assert_eq!((within.skipped, within.position), (50, 160));
    let tail = read(&session, 200, None).await;
    assert_eq!((tail.text.as_str(), tail.skipped), ("new\n", 0));
}

#[tokio::test]
async fn output_is_masked_wherever_a_read_begins_or_ends() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    let key = format!("sk-{}", "aB3dE6gH9".repeat(4));
    // on one long line, so that reads must cut it
    let mut line = String::new();
    while line.len() < 6_000 {
        // each its own: a value found once is masked wherever it stands
        let quoted = format!("hunter2hunter {}", line.len());
        line += &format!("filler words here {key} and password = \"{quoted}\" ");
    }
    append(&log, line.as_bytes());
    append(&log, b"\n");
    let (_host, _jobs, session) = with_job(Some(&log)).await;
    let leaks = |text: &str| {
        (0..=key.len() - 10).any(|at| text.contains(&key[at..at + 10]))
            || text.contains("nter2hun")
            || text.contains("r 0\"")
    };
    for ask in (1_024..1_124).chain([2_000]) {
        let mut at = 0;
        while at < line.len() as u64 {
            let part = read(&session, at, Some(ask)).await;
            assert!(!leaks(&part.text), "a read of {ask} at {at}: {}", part.text);
            assert_eq!(
                part.text.len() as u64,
                part.next_position - part.position,
                "a masked text is as long as what it hides"
            );
            at = part.next_position;
        }
    }
    for at in 0..200 {
        let part = read(&session, at, Some(2_000)).await;
        assert!(!leaks(&part.text), "a read at {at}: {}", part.text);
        assert!(part.position <= at);
    }
}

#[tokio::test]
async fn bytes_that_are_not_utf_8_keep_the_positions() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    append(&log, b"a\xff\xfe b\xe2\x82\n");
    let (_host, _jobs, session) = with_job(Some(&log)).await;
    let part = read(&session, 0, None).await;
    assert_eq!((part.text.as_str(), part.next_position), ("a?? b??\n", 8));
}

#[tokio::test]
async fn a_job_without_a_log_and_an_unknown_job_are_refused() {
    let (_host, _jobs, session) = with_job(None).await;
    let ask = |id| session.job_output(id, Default::default());
    let error = ask("j1").await.unwrap_err();
    assert_eq!(error.code, UiErrorCode::Unavailable);
    assert_eq!(error.details["reason"], "no_log");
    let error = ask("nope").await.unwrap_err();
    assert_eq!(error.code, UiErrorCode::JobNotFound);
}

#[tokio::test]
async fn a_job_that_has_written_nothing_has_empty_output() {
    let dir = tempfile::tempdir().unwrap();
    let (_host, _jobs, session) = with_job(Some(&dir.path().join("none.log"))).await;
    let part = read(&session, 0, None).await;
    assert_eq!(
        (part.text.as_str(), part.next_position, part.end),
        ("", 0, 0)
    );
    assert!(!part.finished, "it still may");
}

#[tokio::test]
async fn deleting_a_session_removes_the_output_of_its_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    for name in ["job.log", "job.log.1", "job.log.pos", "other.log"] {
        std::fs::write(dir.path().join(name), "8\n").unwrap();
    }
    let (host, jobs, session) = with_job(Some(&log)).await;
    settle(|| !session.state.lock().jobs.is_empty()).await;
    jobs.ended("j1", Some(0), None);
    ended(&session).await;
    let id = session.id().to_string();
    drop(session);
    host.delete_session(&id).await.unwrap();
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["other.log"]);
}

/// A session whose agent was given `secret`, with one job whose log is `log`.
async fn with_secret(secret: &str, log: &Path) -> (SessionHost, Arc<ProcessJobs>, Arc<Session>) {
    let (host, jobs, session) = with_job(Some(log)).await;
    *session.output_masker.lock() =
        Some(Arc::new((&SecretMasker::new(vec![secret.into()])).into()));
    (host, jobs, session)
}

/// The agent was given no secret, but the session knows some: a provider key, a header of an MCP server.
#[tokio::test]
async fn what_the_events_hide_is_hidden_in_a_jobs_output_and_in_its_log() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    let known = "header value without a form";
    append(&log, format!("sent {known} on\n").as_bytes());
    let (_host, jobs, session) = with_job(Some(&log)).await;
    session.redactor().learn([known.to_string()]);
    jobs.ended("j1", Some(0), None);
    ended(&session).await;
    let hidden = format!("sent {} on\n", "*".repeat(known.len()));
    let part = read(&session, 0, None).await;
    assert_eq!(part.text, hidden);
    settle(|| std::fs::read_to_string(&log).unwrap() == hidden).await;
}

/// The agent's secrets are looked for in a title before any turn has run.
#[tokio::test]
async fn a_title_given_before_the_first_turn_hides_what_the_agent_was_given() {
    let agent = TestFactory::new(ScriptModel::new(vec![]), vec![]);
    let (host, _jobs) = host_with(Arc::new(Trusted(agent)));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let title = host.set_title(session.id(), &format!("use {GIVEN}")).await;
    assert_eq!(title.unwrap(), "use [redacted]");
}

/// A job that was taken over may end before the session has built an agent.
#[tokio::test]
async fn a_session_masks_files_with_what_it_knows_before_its_first_agent() {
    let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.redactor().learn(["header value".to_string()]);
    assert!(session.output_masker.lock().is_none());
    let owner = Some(session.job_owner(Vec::new()));
    let masker = async { ish_caps::jobs::session_redactor() };
    let masker = ish_caps::jobs::with_job_owner(owner, masker).await.unwrap();
    assert_eq!(masker.mask_in_place("a header value"), "a ************");
}

/// What is a secret only with what stands before or after the read is masked all the same.
#[tokio::test]
async fn a_read_masks_what_it_cuts_with_what_is_around_it() {
    let basic = "Basic dXNlcjpwYXNzd29yZA==";
    let long = "x".repeat(6_000) + "-the-end-of-it";
    for (secret, text) in [
        (
            "Pa$$w0rd!2024x",
            "log in with Pa$$w0rd!2024x now\n".to_string(),
        ),
        (basic, format!("Authorization: {basic} sent\n")),
        (long.as_str(), format!("its key {long} sent\n")),
        (
            "hunter2 hunter2",
            "password =\n'hunter2 hunter2'\n".to_string(),
        ),
    ] {
        // the last one is known by its form alone
        let given = if text.starts_with("password") {
            "unrelated"
        } else {
            secret
        };
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("job.log");
        append(&log, text.as_bytes());
        let (_host, jobs, session) = with_secret(given, &log).await;
        jobs.ended("j1", Some(0), None);
        ended(&session).await;
        let masked = text.replace(secret, &"*".repeat(secret.len()));
        for at in 0..text.len() {
            let part = read(&session, at as u64, None).await;
            assert_eq!(part.position, at as u64);
            assert_eq!(part.text, masked[at..], "{given} at {at}");
        }
    }
}

/// A job that runs may still write the rest of a secret: its beginning is held back.
#[tokio::test]
async fn the_beginning_of_a_secret_being_written_is_held_back() {
    let dir = tempfile::tempdir().unwrap();
    for (n, (given, first, rest, shown, after)) in [
        (
            "line one\nline two",
            "a\nline one\n",
            "line two\n",
            "a\n",
            "*****************\n",
        ),
        (
            "unrelated",
            "a\ntoken = 'hunter2\n",
            "hunter2'\n",
            "a\n",
            "token = '***************'\n",
        ),
        (
            "unrelated",
            "a\nthe key 'hunter2\n",
            "b\n",
            "a\nthe key 'hunter2\n",
            "b\n",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let log = dir.path().join(format!("{n}.log"));
        let mut writer = append(&log, first.as_bytes());
        let (_host, _jobs, session) = with_secret(given, &log).await;
        let part = read(&session, 0, None).await;
        assert_eq!(part.text, shown);
        writer.write_all(rest.as_bytes()).unwrap();
        let next = read(&session, part.next_position, None).await;
        assert_eq!(next.text, after);
        assert_eq!(next.next_position, next.end);
    }
}

/// The log was rotated in the middle of a secret: its rest, whose beginning is gone, is passed over.
#[tokio::test]
async fn a_secret_cut_by_a_rotation_is_passed_over() {
    let key = format!("sk-{}", "aB3dE6gH9".repeat(4));
    let rest = &key[10..];
    for (kept, given, shown) in [
        (format!("{rest} used\nnext\n"), "unrelated", "next\n"),
        (format!("{rest}\n"), "unrelated", ""),
        (rest.to_string(), "unrelated", ""),
        // given to the agent, and longer than a line
        (
            "e two\nline three\nnext\n".into(),
            "line one\nline two\nline three",
            "\nnext\n",
        ),
        (rest.repeat(200) + " \nnext\n", "unrelated", "next\n"),
        (
            rest.repeat(WITHIN / rest.len() + 1) + " \nnext\n",
            "unrelated",
            " \nnext\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("job.log");
        std::fs::write(dir.path().join("job.log.1"), &kept).unwrap();
        std::fs::write(&log, "").unwrap();
        std::fs::write(
            dir.path().join("job.log.pos"),
            format!("{}", 1_000 + kept.len()),
        )
        .unwrap();
        let (_host, jobs, session) = with_secret(given, &log).await;
        jobs.ended("j1", Some(0), None);
        ended(&session).await;
        for at in [0, 1_000, 1_003] {
            let part = read(&session, at, None).await;
            if kept.len() > WITHIN {
                assert_eq!(part.position, 1_000 + WITHIN as u64);
                assert!(part.text.ends_with(shown));
            } else {
                assert_eq!(part.text, shown, "{kept} at {at}");
            }
            assert_eq!(part.skipped, part.position - at);
            assert!(part.finished);
        }
    }
}

/// Nobody tells ish when a job it could not take over ends. Its last line, which may have no end, is
/// given once none of its processes runs and nobody writes its log.
#[cfg(unix)]
#[tokio::test]
async fn an_orphaned_job_that_ended_is_read_to_its_end() {
    use std::os::fd::AsRawFd as _;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    append(&log, b"one\nlast");
    let (_host, _jobs, session) = with_job(Some(&log)).await;
    settle(|| !session.state.lock().jobs.is_empty()).await;
    let mut child = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .unwrap();
    let start = ish_caps::jobs::procid::start_time(child.id()).unwrap();
    {
        let mut state = session.state.lock();
        let job = &mut state.jobs[0];
        job.state = "orphaned".into();
        job.procs = vec![(child.id(), start)];
        (job.pid, job.start_token) = (i64::from(child.id()), Some(start.to_string()));
    }
    let part = read(&session, 0, None).await;
    assert_eq!((part.text.as_str(), part.finished), ("one\n", false));
    child.kill().unwrap();
    child.wait().unwrap();
    let writer = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
    assert_eq!(unsafe { libc::flock(writer.as_raw_fd(), libc::LOCK_SH) }, 0);
    assert!(
        !read(&session, 0, None).await.finished,
        "it is still written"
    );
    // written without a word of its end, when what was there before had been masked
    let form = format!("ghp_{}", "k".repeat(36));
    append(&log, form.as_bytes());
    drop(writer);
    let part = read(&session, 0, None).await;
    let masked = format!("one\nlast{}", "*".repeat(40));
    assert_eq!((part.text.as_str(), part.finished), (masked.as_str(), true));
    assert_eq!(std::fs::read_to_string(&log).unwrap(), masked);
    assert_eq!(part.state, JobState::Orphaned);
}

/// The test agent, whose secrets cannot be had.
struct Unready(Arc<TestFactory>);

impl SessionFactory for Unready {
    fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let _ = &self.0;
        Err(UiError::invalid_request("no provider key"))
    }
}

#[tokio::test]
async fn output_is_refused_with_the_reason_when_the_secrets_cannot_be_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    append(&log, b"one\n");
    let agent = TestFactory::new(ScriptModel::new(vec![]), vec![]);
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory: Arc::new(Unready(agent)),
        jobs: Arc::new(NoJobs),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.state.lock().jobs = vec![serde_json::from_value(json!({
        "job_id": "j1", "pid": 1, "command": "serve", "started_at": 1, "state": "exited", "log_path": log
    }))
    .unwrap()];
    let error = session.read_job("j1", 0, None).await.unwrap_err();
    assert!(error.message.contains("secrets"), "{}", error.message);
    assert!(
        error.message.contains("no provider key"),
        "{}",
        error.message
    );
}

/// The test agent, which was given a secret.
struct Trusted(Arc<TestFactory>);

const GIVEN: &str = "correct-horse-battery";

impl SessionFactory for Trusted {
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let mut agent = self.0.build_turn(build)?;
        agent.config.secret_masker = Some(SecretMasker::new(vec![GIVEN.into()]));
        Ok(agent)
    }
}

/// A process dies and leaves the outputs of its jobs as they were written. The next host that opens
/// the store masks what is known by its form, whether the session is loaded or not, and what the
/// session's agent was given once that agent is there. A log that is still written stays.
#[tokio::test(flavor = "multi_thread")]
async fn outputs_left_by_a_process_that_died_are_masked_when_the_store_is_opened() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let form = format!("ghp_{}", "k".repeat(36));
    let text = format!("{form} {GIVEN}\n");
    let logs = ["ended", "written"].map(|name| dir.path().join(format!("{name}.log")));
    for log in &logs {
        append(log, text.as_bytes());
    }
    let open = || {
        SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open(&db).unwrap()),
            factory: Arc::new(Trusted(TestFactory::new(ScriptModel::new(vec![]), vec![]))),
            jobs: Arc::new(NoJobs),
        })
    };
    let written = std::fs::OpenOptions::new()
        .append(true)
        .open(&logs[1])
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        // As the job's supervisor does.
        assert_eq!(
            unsafe { libc::flock(written.as_raw_fd(), libc::LOCK_SH) },
            0
        );
    }
    let host = open();
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    drop((session, host));
    // What that process recorded before it died.
    let jobs: Vec<_> = logs
        .iter()
        .enumerate()
        .map(|(n, log)| json!({"job_id": format!("j{n}"), "pid": 1, "command": "serve", "started_at": 1, "state": "exited", "log_path": log}))
        .collect();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE ui_sessions SET state_json = json_set(state_json, '$.jobs', json(?1))",
            [serde_json::to_string(&jobs).unwrap()],
        )
        .unwrap();

    let host = open();
    let read = |log: &Path| std::fs::read_to_string(log).unwrap();
    settle(|| read(&logs[0]) != text).await;
    assert_eq!(read(&logs[0]), format!("{} {GIVEN}\n", "*".repeat(40)));
    assert_eq!(read(&logs[1]), text);

    let session = host.load_session(&id, None).await.unwrap().session;
    session.read_job("j0", 0, None).await.unwrap();
    settle(|| !read(&logs[0]).contains(GIVEN)).await;
    assert_eq!(
        read(&logs[0]),
        format!("{} {}\n", "*".repeat(40), "*".repeat(GIVEN.len()))
    );
    assert_eq!(read(&logs[1]), text);
    drop(written);
}

/// A secret known by its form may be longer than what a read gives.
#[tokio::test]
async fn a_long_secret_known_by_its_form_is_masked_in_every_read() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    let value = "words of a long value ".repeat(5_000);
    append(&log, format!("password = '{value}' and\nmore\n").as_bytes());
    let (_host, jobs, session) = with_job(Some(&log)).await;
    let check = async || {
        for at in [0, 5_000, 50_000, 109_000] {
            let part = read(&session, at, Some(1_024)).await;
            assert!(!part.text.contains("words"), "at {at}: {}", part.text);
            assert!(part.next_position > at);
        }
    };
    check().await;
    jobs.ended("j1", Some(0), None);
    ended(&session).await;
    check().await;
}

/// The operation: from the beginning, from a position and from the end, with what the log still
/// has; a position past the end is where the output ends.
#[tokio::test]
async fn the_operation_reads_from_the_beginning_a_position_or_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    append(&log, b"one\ntwo\nthree\n");
    let (_host, jobs, session) = with_job(Some(&log)).await;
    jobs.ended("j1", Some(2), None);
    ended(&session).await;
    for (position, shown, begins) in [
        (None, "one\ntwo\nthree\n", 0),
        (Some(4), "two\nthree\n", 4),
        (Some(-6), "three\n", 8),
        (Some(-99), "one\ntwo\nthree\n", 0),
        (Some(99), "", 14),
    ] {
        let request = JobOutputRequest {
            position,
            max_bytes: None,
        };
        let output = session.job_output("j1", request).await.unwrap();
        let expected = JobOutput {
            text: shown.into(),
            position: begins,
            next_position: 14,
            first_available: 0,
            end: true,
            state: JobState::Exited,
            exit_code: Some(2),
        };
        assert_eq!(output, expected, "{position:?}");
    }
    let nothing = JobOutputRequest {
        position: None,
        max_bytes: Some(0),
    };
    let error = session.job_output("j1", nothing).await.unwrap_err();
    assert_eq!(error.code, UiErrorCode::InvalidArgument);
}

/// A small page of a long log does not have all that is around it masked, only what can be part
/// of a secret with it.
#[test]
fn only_what_can_belong_to_a_secret_is_masked_with_a_page() {
    let words = "word ".repeat(40_000);
    let page = 100_000..101_000;
    let near = around(words.as_bytes(), &page, 0);
    assert!(near.len() < 1_000 + 3 * AROUND, "{near:?}");
    let key = "x".repeat(200_000);
    let quoted = format!("say 'a' password = '{words}' and");
    let lines = "line of a key\n".repeat(20_000);
    let pem = format!("a\n-----BEGIN PRIVATE KEY-----\n{lines}-----END PRIVATE KEY-----\nb");
    for (text, from, to) in [
        (format!("the Bearer {key} is"), 4, 11 + key.len()),
        (quoted.clone(), 8, quoted.len() - 4),
        (pem.clone(), 2, pem.len() - 1),
    ] {
        let near = around(text.as_bytes(), &page, 0);
        assert!(near.start <= from && near.end >= to, "{near:?}");
    }
    // the longest secret that is known fits before and after the page, to the ends of words
    let near = around(words.as_bytes(), &page, 50_000);
    assert!((101_000..101_000 + 4 * 5).contains(&near.len()), "{near:?}");
}
