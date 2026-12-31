//! The output of real `bash` calls while they run.
#![cfg(unix)]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[allow(dead_code)]
#[path = "support/output_folder.rs"]
mod output_folder;

use ish_caps::live_output::{
    with_live_output, LiveLimits, LiveOutput, LiveSink, LiveUpdate, LAST_READ,
};
use ish_data_plane::redact::Redactor;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Seen(Mutex<Vec<(Instant, LiveUpdate)>>);

impl LiveSink for Seen {
    fn update(&self, update: LiveUpdate) {
        self.0.lock().unwrap().push((Instant::now(), update));
    }
}

impl Seen {
    fn text(&self) -> String {
        let seen = self.0.lock().unwrap();
        seen.iter()
            .map(|(_, update)| update.text.as_str())
            .collect()
    }

    fn updates(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

const SECRET: &str = "correct-horse-battery";

fn live(sink: Arc<dyn LiveSink>, redactor: &Redactor) -> Option<LiveOutput> {
    Some(LiveOutput {
        sink,
        redactor: redactor.clone(),
        limits: LiveLimits::default(),
    })
}

fn redactor() -> Redactor {
    Redactor::new([SECRET.into()])
}

#[tokio::test(flavor = "multi_thread")]
async fn output_is_shown_while_the_command_runs_masked_and_whole() {
    let dir = tempfile::tempdir().unwrap();
    let sb = output_folder::Sandbox::new(dir.path());
    let seen = Arc::new(Seen::default());
    // The secret and the two bytes of "ä" are each printed in two halves, more than a read apart.
    let command = r"echo first; printf 'key correct-horse'; sleep 0.7; printf -- '-battery\ncaf\303'; sleep 0.7; printf '\244 last\n'; sleep 0.7; echo end";
    let redactor = redactor();
    let run = with_live_output(
        live(seen.clone(), &redactor),
        sb.tool_bash(command, None, None),
    );
    let result = run.await.unwrap();
    let ended = Instant::now();

    assert_eq!(result, format!("first\nkey {SECRET}\ncafä last\nend\n"));
    assert_eq!(seen.text(), redactor.mask(&result));
    let updates = seen.0.lock().unwrap();
    assert!(updates.len() >= 3, "{updates:?}");
    assert!(ended - updates[0].0 > Duration::from_secs(1), "{updates:?}");
    for (_, update) in updates.iter() {
        assert!(!update.text.contains("horse"), "{update:?}");
        assert!(!update.text.contains('\u{fffd}'), "{update:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chatty_command_gets_few_updates_and_its_result_does_not_change() {
    let dir = tempfile::tempdir().unwrap();
    let sb = output_folder::Sandbox::new(dir.path());
    let command = "seq 1 400000; sleep 0.6; seq 400001 800000; sleep 0.6; echo done";
    let plain = sb.tool_bash_output(command, None, None).await.unwrap();
    let seen = Arc::new(Seen::default());
    let started = Instant::now();
    let watched = with_live_output(
        live(seen.clone(), &redactor()),
        sb.tool_bash_output(command, None, None),
    )
    .await
    .unwrap();
    let took = started.elapsed();

    let file =
        |record: &ish_caps::ToolOutputRecord| std::fs::read(&record.raw_output_path).unwrap();
    assert_eq!(file(&plain.1), file(&watched.1));
    // The results name their own files; the rest is the same.
    let unnamed = |(text, record): &(String, ish_caps::ToolOutputRecord)| {
        text.replace(&*record.raw_output_path.to_string_lossy(), "FILE")
    };
    assert_eq!(unnamed(&plain), unnamed(&watched));

    let updates = seen.0.lock().unwrap();
    let most = took.as_millis() as usize / 200 + 1;
    assert!((2..=most).contains(&updates.len()), "{}", updates.len());
    assert!(updates.iter().any(|(_, update)| update.skipped > 0));
    assert!(updates.iter().all(|(_, update)| update.text.len() <= 8192));
    assert!(updates.last().unwrap().1.text.ends_with("done\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_shows_nothing_more() {
    let dir = tempfile::tempdir().unwrap();
    let sb = output_folder::Sandbox::new(dir.path());
    let seen = Arc::new(Seen::default());
    // It prints for as long as it is let: only the cancel can end what is shown.
    let run = with_live_output(
        live(seen.clone(), &redactor()),
        sb.tool_bash("while :; do echo more; sleep 0.1; done", None, None),
    );
    let shown_some = async {
        while seen.updates() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        _ = run => panic!("the command does not end by itself"),
        shown = tokio::time::timeout(Duration::from_secs(20), shown_some) => shown.unwrap(),
    }
    // One update may have been on its way.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let shown = seen.updates();
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(seen.updates(), shown);
    // Its reader has ended and let go of the sink.
    tokio::time::timeout(Duration::from_secs(20), async {
        while Arc::strong_count(&seen) > 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the reader ends with its call");
}

struct Stuck;

impl LiveSink for Stuck {
    fn update(&self, _: LiveUpdate) {
        std::thread::sleep(Duration::from_secs(20));
    }
}

struct Panics;

impl LiveSink for Panics {
    fn update(&self, _: LiveUpdate) {
        panic!("a broken sink");
    }
}

#[tokio::test]
async fn a_sink_that_is_stuck_or_panics_does_not_hold_or_fail_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let sb = output_folder::Sandbox::new(dir.path());
    for sink in [Arc::new(Stuck) as Arc<dyn LiveSink>, Arc::new(Panics)] {
        let started = Instant::now();
        let run = with_live_output(
            live(sink, &redactor()),
            sb.tool_bash("echo a; sleep 0.6; echo b", None, None),
        );
        assert_eq!(run.await.unwrap(), "a\nb\n");
        assert!(started.elapsed() < LAST_READ + Duration::from_secs(4));
    }
}

/// Its result is there at once: a piece shown just before it would say nothing new.
#[tokio::test]
async fn a_command_that_ends_at_once_shows_nothing_before_its_result() {
    let dir = tempfile::tempdir().unwrap();
    let sb = output_folder::Sandbox::new(dir.path());
    let seen = Arc::new(Seen::default());
    let run = with_live_output(
        live(seen.clone(), &redactor()),
        sb.tool_bash("true", None, None),
    );
    run.await.unwrap();
    assert_eq!(seen.updates(), 0);
}
