use super::*;
#[cfg(unix)]
use crate::jobs::fallback::BgLog;
use ish_data_plane::masking::SecretMasker;
use std::cell::Cell;

thread_local! {
    /// How many places are overwritten before the process "dies".
    static LEFT: Cell<Option<usize>> = const { Cell::new(None) };
}

pub(super) fn cut_short() -> io::Result<()> {
    LEFT.with(|left| match left.get() {
        Some(0) => Err(io::Error::other("cut short")),
        Some(n) => {
            left.set(Some(n - 1));
            Ok(())
        }
        None => Ok(()),
    })
}

const KNOWN: &str = "correct-horse-battery";

fn masker() -> Redactor {
    Redactor::from(&SecretMasker::new(vec![KNOWN.to_string()]))
}

struct Call {
    dir: tempfile::TempDir,
}

impl Call {
    fn new(out: &str, old: &str, log: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("jobs")).unwrap();
        let call = Self { dir };
        for (part, text) in [(OUT, out), (OLD, old), (LOG, log)] {
            if !text.is_empty() {
                fs::write(call.path(part), text).unwrap();
            }
        }
        call
    }

    fn output(&self) -> CallOutput {
        CallOutput::of_out(&self.dir.path().join("bash-1.out")).unwrap()
    }

    fn path(&self, part: usize) -> PathBuf {
        self.output().path(part).unwrap()
    }

    fn text(&self, part: usize) -> String {
        fs::read_to_string(self.path(part)).unwrap_or_default()
    }

    fn texts(&self) -> [String; 3] {
        [OUT, OLD, LOG].map(|part| self.text(part))
    }

    fn mask(&self) -> Masked {
        self.output().mask(&masker(), Reach::Session).unwrap()
    }
}

fn stars(n: usize) -> String {
    "*".repeat(n)
}

#[test]
fn the_files_of_a_call_are_one_text_and_keep_their_lengths() {
    // A known secret over the edge of the output and the log; a quoted value over a rotation.
    let call = Call::new(
        "start correct-ho",
        "rse-battery\npassword = 'hun",
        "ter2hunter2' and hunter2hunter2 again\n",
    );
    assert_eq!(call.mask(), Masked::Done);
    assert_eq!(
        call.texts(),
        [
            format!("start {}", stars(10)),
            format!("{}\npassword = '***", stars(11)),
            format!("{}' and {} again\n", stars(11), stars(14)),
        ]
    );
    assert!(!call.output().note().exists());
}

#[test]
fn what_is_masked_is_masked_as_a_tool_result_is() {
    let text = format!(
        "{KNOWN} é sk-{} ghp_{} Bearer {} api_key: \"longvalue1\" plain\n",
        "a".repeat(24),
        "b".repeat(36),
        "c".repeat(30)
    );
    let call = Call::new(&text, "", "");
    call.mask();
    assert_eq!(call.text(OUT), masker().mask_in_place(&text));
}

#[test]
fn bytes_that_are_no_text_stay() {
    let call = Call::new("x", "", "");
    let mut bytes = b"\xff\xfe\x00 ".to_vec();
    bytes.extend(KNOWN.as_bytes());
    bytes.extend(b" \xe2\x82");
    fs::write(call.path(OUT), &bytes).unwrap();
    call.mask();
    let mut masked = b"\xff\xfe\x00 ".to_vec();
    masked.extend([b'*'; KNOWN.len()]);
    masked.extend(b" \xe2\x82");
    assert_eq!(fs::read(call.path(OUT)).unwrap(), masked);
}

/// A process that dies at any moment while it overwrites leaves what the next pass finishes, with
/// the result of a pass that was never cut short.
#[test]
fn a_masking_cut_short_anywhere_is_finished_by_the_next() {
    let make = || {
        Call::new(
            &format!("{KNOWN} one correct-ho"),
            "rse-battery token='abcdefgh",
            "ijkl' two abcdefghijkl\n",
        )
    };
    let whole = make();
    whole.mask();
    let mut cuts = 0;
    for after in 0.. {
        let call = make();
        LEFT.with(|left| left.set(Some(after)));
        let first = call.output().mask(&masker(), Reach::Session);
        LEFT.with(|left| left.set(None));
        if first.is_ok() {
            break;
        }
        cuts += 1;
        assert!(call.output().note().exists());
        // Another masker, which does not even know the secret, finishes it.
        let other = call.output().mask(&Redactor::default(), Reach::Forms);
        assert_eq!(other.unwrap(), Masked::Done);
        assert_eq!(call.texts(), whole.texts(), "cut after {after} places");
        assert!(!call.output().note().exists());
    }
    assert!(cuts >= 5, "{cuts}");
}

#[test]
fn the_note_of_places_holds_no_text() {
    let call = Call::new(&format!("{KNOWN} token='abcdefgh'"), "", "");
    LEFT.with(|left| left.set(Some(0)));
    let _ = call.output().mask(&masker(), Reach::Session);
    LEFT.with(|left| left.set(None));
    let note = fs::read_to_string(call.output().note()).unwrap();
    assert_eq!(note, "out 0 21\nout 29 37\nend\n");
}

#[test]
fn a_masked_file_is_marked_and_read_again_only_with_more_secrets_or_more_text() {
    let call = Call::new(KNOWN, "", "");
    let forms = || call.output().mask(&Redactor::default(), Reach::Forms);
    forms().unwrap();
    assert_eq!(call.text(OUT), KNOWN, "no form gives it away");
    call.mask();
    assert_eq!(call.text(OUT), stars(KNOWN.len()));
    // Put back behind the mark's back: a marked file is not looked at.
    fs::write(call.path(OUT), KNOWN).unwrap();
    call.mask();
    forms().unwrap();
    assert_eq!(call.text(OUT), KNOWN);
    fs::write(call.path(OUT), format!("{KNOWN}.")).unwrap();
    call.mask();
    assert_eq!(call.text(OUT), format!("{}.", stars(KNOWN.len())));
}

#[test]
fn a_file_that_is_written_is_left_alone_until_its_writer_ends() {
    let call = Call::new(&format!("{KNOWN} out\n"), "", "");
    let mut writer = crate::private::append_file(&call.path(LOG)).unwrap();
    writer.write_all(KNOWN.as_bytes()).unwrap();
    assert_eq!(call.mask(), Masked::Written);
    assert!(call.text(OUT).contains(KNOWN) && call.text(LOG).contains(KNOWN));
    // The output file has no writer any more.
    mask_unwritten(
        &call.output(),
        &masker(),
        Reach::Session,
        &Marks::default(),
        Trust::Process,
    );
    assert_eq!(call.text(OUT), format!("{} out\n", stars(KNOWN.len())));
    assert_eq!(call.text(LOG), KNOWN);
    drop(writer);
    assert_eq!(call.mask(), Masked::Done);
    assert_eq!(call.text(LOG), stars(KNOWN.len()));
}

/// At no moment of a rotation does a log that is written look like one that is not.
#[cfg(unix)]
#[test]
fn a_log_that_rotates_is_never_masked_while_it_is_written() {
    let call = Call::new("", "", "");
    let log = call.path(LOG);
    let mut writer = BgLog::new(log.clone(), 32);
    writer.write(b"begun ");
    const LOOKS: usize = 300;
    let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let looked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let writing = {
        let (ended, looked) = (ended.clone(), looked.clone());
        std::thread::spawn(move || {
            let mut written = 0;
            while written < 100 || looked.load(std::sync::atomic::Ordering::SeqCst) < LOOKS {
                writer.write(b"correct-horse-battery ");
                written += 1;
            }
            ended.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    };
    let mut looks = 0;
    loop {
        // Looked at before: a masking that ended after this did not end before the writer did.
        let over = ended.load(std::sync::atomic::Ordering::SeqCst);
        let masked = call.output().mask(&masker(), Reach::Session);
        if matches!(masked, Ok(Masked::Done)) {
            assert!(
                over || ended.load(std::sync::atomic::Ordering::SeqCst),
                "masked after {looks} looks while it was written"
            );
            break;
        }
        looks += 1;
        looked.store(looks, std::sync::atomic::Ordering::SeqCst);
    }
    writing.join().unwrap();
    assert!(looks >= LOOKS);
    call.mask();
    let [_, old, new] = call.texts();
    assert!(!format!("{old}{new}").contains("horse"), "{old}|{new}");
}

#[cfg(unix)]
#[test]
fn the_end_of_a_secret_whose_beginning_was_rotated_away_is_masked() {
    let call = Call::new("", "", "");
    let mut writer = BgLog::new(call.path(LOG), 30);
    writer.write(format!("{}{KNOWN}{}", "x".repeat(20), "y".repeat(30)).as_bytes());
    drop(writer);
    let [_, old, _] = call.texts();
    assert!(old.starts_with("rse-battery"), "{old}");
    call.mask();
    let [_, old, _] = call.texts();
    assert!(old.starts_with("***********yyy"), "{old}");
}

/// In parts, a text shows the same secrets as in one piece.
#[test]
fn a_long_text_is_masked_in_parts_as_in_one() {
    let mut text = String::from("early longvalue99 ");
    for n in 0..200 {
        text.push_str(&format!("line {n} {KNOWN} token = 'longvalue{n}' \n"));
    }
    let call = Call::new(&text, "", "");
    let length = text.len() as u64;
    let mut parts = [Part {
        part: OUT,
        path: call.path(OUT),
        file: Held(File::open(call.path(OUT)).unwrap()),
        length,
    }];
    let mut masked = text.clone().into_bytes();
    for place in secrets_in(&mut parts, None, &masker(), 256, 64).unwrap() {
        masked[place.from as usize..place.to as usize].fill(b'*');
    }
    let masked = String::from_utf8(masked).unwrap();
    assert!(!masked.contains("horse") && !masked.contains("longvalue"));
    assert!(masked.starts_with("early *********** line 0"), "{masked}");
    assert_eq!(masked.matches("line").count(), 200);
}

#[test]
fn everything_left_behind_is_masked_but_what_is_in_use() {
    let secret = format!("ghp_{}", "k".repeat(36));
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("tool-output");
    let mine = base.join("session-a");
    let used = base.join("0".repeat(32));
    let unused = base.join("1".repeat(32));
    let flat = dir.path().join("code-jobs");
    let own = dir.path().join("chosen");
    for folder in [&mine, &used, &unused, &flat, &own] {
        fs::create_dir_all(folder.join("jobs")).unwrap();
        fs::write(folder.join("grep-1.out"), &secret).unwrap();
        fs::write(folder.join("jobs/bash-1.log"), &secret).unwrap();
        fs::write(folder.join("jobs/bash-1.log.1"), &secret).unwrap();
        fs::write(folder.join("notes.txt"), &secret).unwrap();
    }
    fs::write(flat.join("call.log"), &secret).unwrap();
    let results = dir.path().join("sessions.db.mcp");
    fs::create_dir_all(results.join("a")).unwrap();
    fs::write(results.join("a/mcp-1.out"), &secret).unwrap();
    let lock = crate::output_lock::FolderLock::hold(&used).unwrap();
    mask_left(
        Some(&base),
        std::slice::from_ref(&flat),
        std::slice::from_ref(&results),
        &[own.join("jobs/bash-1.log")],
        &Redactor::default(),
    );
    let raw = |path: PathBuf| fs::read_to_string(path).unwrap() == secret;
    for folder in [&mine, &unused] {
        assert!(!raw(folder.join("grep-1.out")));
        assert!(!raw(folder.join("jobs/bash-1.log")));
        assert!(!raw(folder.join("jobs/bash-1.log.1")));
    }
    assert!(!raw(flat.join("call.log")));
    assert!(!raw(results.join("a/mcp-1.out")));
    assert!(raw(used.join("grep-1.out")), "a living process has it");
    assert!(raw(mine.join("notes.txt")), "not an output file");
    // Of a folder that is not ish's own, only the files of the job.
    assert!(!raw(own.join("jobs/bash-1.log")));
    assert!(raw(own.join("grep-1.out")));
    drop(lock);
}

/// What a session that is never opened again left hides what its host knows.
#[test]
fn what_is_left_is_masked_with_what_the_host_knows() {
    let call = Call::new(&format!("a {KNOWN}\n"), "", "");
    let folders = [call.dir.path().to_path_buf()];
    mask_left(None, &folders, &[], &[], &masker());
    assert_eq!(call.text(OUT), format!("a {}\n", stars(KNOWN.len())));
}

#[cfg(unix)]
#[test]
fn a_link_is_not_followed_and_files_are_the_owners_alone() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let secret = format!("ghp_{}", "k".repeat(36));
    let call = Call::new(&secret, "", "");
    let elsewhere = tempfile::tempdir().unwrap();
    let theirs = elsewhere.path().join("theirs");
    fs::write(&theirs, &secret).unwrap();
    std::os::unix::fs::symlink(&theirs, call.dir.path().join("grep-2.out")).unwrap();
    for (path, open) in [
        (call.dir.path().to_path_buf(), 0o755),
        (call.dir.path().join("jobs"), 0o755),
        (call.path(OUT), 0o644),
    ] {
        fs::set_permissions(path, fs::Permissions::from_mode(open)).unwrap();
    }
    mask_folder(call.dir.path(), &masker(), Reach::Forms, Trust::Process);
    assert_eq!(fs::read_to_string(&theirs).unwrap(), secret);
    assert_eq!(call.text(OUT), stars(40));
    assert_eq!(mode(call.dir.path()), 0o700);
    assert_eq!(mode(&call.dir.path().join("jobs")), 0o700);
    assert_eq!(mode(&call.path(OUT)), 0o600);
    assert_eq!(mode(&call.dir.path().join(MARKS)), 0o600);
}

type Pause = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

/// The folders in which the next masking stops once it has its files.
static PAUSES: parking_lot::Mutex<Vec<(PathBuf, Pause)>> = parking_lot::const_mutex(Vec::new());

/// The next masking in `folder` says when it has its files, and goes on when it is told to.
fn pause_at(folder: &Path) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (taken, has_taken) = std::sync::mpsc::channel();
    let (go, goes) = std::sync::mpsc::channel();
    PAUSES.lock().push((folder.to_path_buf(), (taken, goes)));
    (has_taken, go)
}

/// A masking has its files.
pub(super) fn files_taken(folder: &Path) {
    let mut pauses = PAUSES.lock();
    let at = pauses.iter().position(|(of, _)| of == folder);
    let pause = at.map(|at| pauses.swap_remove(at).1);
    drop(pauses);
    if let Some((taken, goes)) = pause {
        taken.send(()).unwrap();
        goes.recv().unwrap();
    }
}

/// A masking that is under way when its log is removed writes its marks after they were looked for.
#[test]
fn a_log_removed_while_it_is_masked_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let (mine, other) = (dir.path().join("bash-1.log"), dir.path().join("bash-2.log"));
    let masker = Redactor::default();
    fs::write(&other, "text").unwrap();
    let of = |log: &Path| CallOutput::of_log(log).unwrap();
    of(&other).mask(&masker, Reach::Forms).unwrap();
    fs::write(&mine, "a line\n").unwrap();
    let (taken, went_on) = pause_at(dir.path());
    let masking = std::thread::spawn({
        let call = of(&mine);
        move || call.mask(&Redactor::default(), Reach::Forms).unwrap()
    });
    taken.recv_timeout(Duration::from_secs(20)).unwrap();
    crate::jobs::output::remove_log(&mine).unwrap();
    went_on.send(()).unwrap();
    masking.join().unwrap();
    let marks = fs::read_to_string(dir.path().join(MARKS)).unwrap();
    assert_eq!(marks, "f 4 bash-2.log\n");
}

#[test]
fn a_removed_log_leaves_no_mark_behind() {
    let call = Call::new("out", "old", "log");
    fs::write(call.dir.path().join("grep-2.out"), "other").unwrap();
    mask_folder(call.dir.path(), &masker(), Reach::Session, Trust::Process);
    crate::jobs::output::remove_log(&call.path(LOG)).unwrap();
    let marks = || fs::read_to_string(call.dir.path().join(MARKS));
    assert_eq!(marks().unwrap(), "s 5 grep-2.out\n");
    let other = CallOutput::of_out(&call.dir.path().join("grep-2.out")).unwrap();
    other.forget().unwrap();
    assert!(marks().is_err(), "the last mark takes the file with it");
}

/// Two maskings that meet at a file: the later one, which may know more, comes after the other.
#[test]
fn a_file_that_is_being_masked_is_masked_again_afterwards() {
    let call = Call::new("out", "old", "log");
    let Taken::File(other, _) = take(&call.path(LOG), Instant::now()).unwrap() else {
        panic!("nobody has it");
    };
    let done = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(other);
    });
    let output = CallOutput::of_log(&call.path(LOG)).unwrap();
    assert_eq!(
        output.mask(&masker(), Reach::Session).unwrap(),
        Masked::Done
    );
    done.join().unwrap();
}

/// Another process masks the file and takes long: a call's result does not wait for it, and the file is
/// masked afterwards.
#[test]
fn a_result_waits_for_its_file_only_so_long() {
    let call = Call::new(KNOWN, "", "");
    let Taken::File(other, _) = take(&call.path(OUT), Instant::now()).unwrap() else {
        panic!("nobody has it");
    };
    let by = OutputMasker {
        masker: Arc::new(masker()),
        reach: Reach::Session,
    };
    // `other` is let go only after the result came: one that waited for it would never come
    MaskUnlessDone::new(&call.path(OUT), Some(&by)).done();
    assert_eq!(call.text(OUT), KNOWN);
    drop(other);
    let deadline = Instant::now() + OTHER_MASKING;
    while call.text(OUT) != stars(KNOWN.len()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `jobs` is a link to a folder of someone else's: what is there is not a log of ours.
#[cfg(unix)]
#[test]
fn logs_behind_a_link_are_left_alone() {
    let call = Call::new(KNOWN, "", "");
    let elsewhere = tempfile::tempdir().unwrap();
    let theirs = elsewhere.path().join("bash-1.log");
    fs::write(&theirs, KNOWN).unwrap();
    fs::remove_dir(call.dir.path().join("jobs")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), call.dir.path().join("jobs")).unwrap();
    assert_eq!(call.mask(), Masked::Done);
    assert_eq!(call.text(OUT), stars(KNOWN.len()));
    assert_eq!(fs::read_to_string(&theirs).unwrap(), KNOWN);
}

/// The marks of a folder grow with its files, not with the maskings.
#[test]
fn the_marks_do_not_grow_with_the_maskings() {
    let call = Call::new("out", "", "log");
    for n in 0..100 {
        let mut out = OpenOptions::new()
            .append(true)
            .open(call.path(OUT))
            .unwrap();
        out.write_all(format!("line {n}\n").as_bytes()).unwrap();
        drop(out);
        assert_eq!(call.mask(), Masked::Done);
        let marks = fs::read_to_string(call.dir.path().join(MARKS)).unwrap();
        assert!(marks.lines().count() <= 36, "{marks}");
        let read = Marks::read(call.dir.path());
        assert!(call.output().is_marked(Reach::Session, &read).unwrap());
    }
}

/// A masking that may know less has the file for longer than one look waits: the file is masked with what
/// this one knows as soon as that one is done.
#[test]
fn a_file_another_masking_has_for_long_is_not_given_up() {
    let call = Call::new(KNOWN, "", "");
    let Taken::File(other, _) = take(&call.path(OUT), Instant::now()).unwrap() else {
        panic!("nobody has it");
    };
    let by = OutputMasker {
        masker: Arc::new(masker()),
        reach: Reach::Session,
    };
    let output = call.output();
    let masking = std::thread::spawn(move || {
        // no time for a writer, a moment for one look at another masking
        let others = (Duration::from_millis(1), Duration::from_secs(60));
        output.mask_until(&by, Duration::ZERO, others);
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(!masking.is_finished());
    drop(other);
    masking.join().unwrap();
    assert_eq!(call.text(OUT), stars(KNOWN.len()));
}

/// One that hangs with the file does not keep this one's thread for ever.
#[test]
fn a_file_another_masking_never_lets_go_is_given_up_at_last() {
    let call = Call::new(KNOWN, "", "");
    let Taken::File(other, _) = take(&call.path(OUT), Instant::now()).unwrap() else {
        panic!("nobody has it");
    };
    let by = OutputMasker {
        masker: Arc::new(masker()),
        reach: Reach::Session,
    };
    let output = call.output();
    let (ended, end) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let others = (Duration::from_millis(1), Duration::from_millis(50));
        output.mask_until(&by, Duration::ZERO, others);
        ended.send(()).unwrap();
    });
    end.recv_timeout(Duration::from_secs(20)).unwrap();
    drop(other);
    assert_eq!(call.text(OUT), KNOWN);
}

/// The end of a run waits for the maskings of its files, not for those of another run, and not for ever.
#[tokio::test]
async fn the_end_of_a_run_waits_for_its_maskings() {
    async fn at_once(run: &str) -> bool {
        tokio::select! {
            biased;
            () = run_masked(run) => true,
            () = std::future::ready(()) => false,
        }
    }
    let pending = Pending::new("one".into());
    assert!(at_once("two").await);
    assert!(!at_once("one").await);
    let began = Instant::now();
    run_masked("one").await;
    assert!(began.elapsed() >= RUN_WAITS);
    drop(pending);
    assert!(at_once("one").await);
}

/// A masking that knew only the forms of secrets has starred a part of a known value: the one that knows
/// the value hides the rest.
#[test]
fn a_value_masked_in_part_is_masked_whole_by_the_next_pass() {
    let key = format!("sk-{}", "a1".repeat(12));
    let known = format!("https://user:pw@host/?key={key}&more=yes");
    let text = format!("to {known} now ******** more=yes");
    let call = Call::new(&text, "", "");
    let output = call.output();
    output.mask(&Redactor::default(), Reach::Forms).unwrap();
    assert!(call.text(OUT).contains("user:pw") && !call.text(OUT).contains(&key));
    let knows = Redactor::from(&SecretMasker::new(vec![known.clone()]));
    assert_eq!(output.mask(&knows, Reach::Session).unwrap(), Masked::Done);
    let whole = format!("to {} now ******** more=yes", stars(known.len()));
    assert_eq!(call.text(OUT), whole);
}

/// A mark says nothing of the secrets that were known: a masker that knows other ones reads the file
/// again, whether the mark is one of this process (a session that learnt more, another host's agent)
/// or of another one.
#[test]
fn a_mark_left_by_one_that_knew_other_secrets_is_not_trusted() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("bash-1.out");
    let [first, later] = ["the-first-secret", "the-later-secret"];
    for reach in [Reach::Forms, Reach::Session] {
        fs::write(&out, format!("{first} {later}")).unwrap();
        let one = Redactor::new([first.to_string()]);
        mask_folder(dir.path(), &one, reach, Trust::Process);
        assert_eq!(
            fs::read_to_string(&out).unwrap(),
            format!("{} {later}", stars(16))
        );
        // the same one has learnt more; another knows only its own
        for more in [one, Redactor::new([later.to_string()])] {
            more.learn([later.to_string()]);
            mask_folder(dir.path(), &more, reach, Trust::Process);
            assert_eq!(
                fs::read_to_string(&out).unwrap(),
                format!("{} {}", stars(16), stars(16))
            );
        }
        fs::remove_file(dir.path().join(MARKS)).unwrap();
    }
    // a mark this process did not make
    let elsewhere = tempfile::tempdir().unwrap();
    let out = elsewhere.path().join("bash-1.out");
    fs::write(&out, later).unwrap();
    fs::write(elsewhere.path().join(MARKS), "s 16 bash-1.out\n").unwrap();
    // The look a host takes as it opens a store reads no marked file, whatever it knows.
    let folders = [elsewhere.path().to_path_buf()];
    let knows = Redactor::new([later.to_string()]);
    mask_left(None, &folders, &[], &[], &knows);
    assert_eq!(fs::read_to_string(&out).unwrap(), later);
    mask_folder(
        elsewhere.path(),
        &Redactor::new([later.to_string()]),
        Reach::Forms,
        Trust::Process,
    );
    assert_eq!(fs::read_to_string(&out).unwrap(), stars(16));
}

/// A process that starts meanwhile holds a copy of every descriptor until it runs its program: a lock that is done
/// with ends all the same.
#[cfg(unix)]
#[test]
fn a_lock_done_with_does_not_live_on_in_a_copy_of_its_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(MARKS);
    fs::write(&path, "s 5 grep-2.out\n").unwrap();
    let free = || matches!(take(&path, Instant::now()).unwrap(), Taken::File(..));
    let Taken::File(held, _) = take(&path, Instant::now()).unwrap() else {
        panic!("nobody holds it");
    };
    let copy = held.try_clone().unwrap();
    assert!(!free(), "held");
    drop(held);
    assert!(free(), "done with");
    drop(copy);
}

/// What this process remembers of the files it masked goes with the files: with a call's log, and with a
/// session's folder. A file made again under the same name is read again.
#[test]
fn a_removed_file_is_no_longer_remembered_as_masked() {
    let remembered = |call: &Call| {
        let masked = MASKED.lock();
        [OUT, OLD, LOG].map(|part| masked.contains_key(&call.path(part)))
    };
    let call = Call::new(KNOWN, KNOWN, KNOWN);
    assert_eq!(call.mask(), Masked::Done);
    assert_eq!(remembered(&call), [true; 3]);
    for part in [OUT, OLD, LOG] {
        fs::remove_file(call.path(part)).unwrap();
    }
    call.output().forget().unwrap();
    assert_eq!(remembered(&call), [false; 3]);
    fs::write(call.path(OUT), KNOWN).unwrap();
    assert_eq!(call.mask(), Masked::Done);
    assert_eq!(call.text(OUT), stars(KNOWN.len()));

    let kept = Call::new(KNOWN, "", "");
    let gone = Call::new(KNOWN, KNOWN, KNOWN);
    assert_eq!((kept.mask(), gone.mask()), (Masked::Done, Masked::Done));
    crate::output_gone::remove(gone.dir.path()).unwrap();
    assert_eq!(remembered(&gone), [false; 3]);
    assert_eq!(remembered(&kept), [true, false, false]);
    // a masking that ends after its file was removed adds nothing
    record_masked(&gone.path(OUT), 1, [0; 32], false);
    assert_eq!(remembered(&gone), [false; 3]);
}
