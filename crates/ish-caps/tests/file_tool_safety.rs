//! The file tools stay inside the workspace through links, also dangling ones, and read only what
//! a page needs from regular files.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::file_tools::{
    read_page, set_replace_hook, ReplaceStep, IMAGE_READ_MAX_BYTES, READ_MAX_BYTES,
};
use ish_caps::EditSpec;
use ish_caps::{LocalSandbox, ToolSelection};
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::json;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[path = "support/output_folder.rs"]
mod output_folder;

fn sandbox(dir: &Path) -> output_folder::Sandbox {
    output_folder::Sandbox::new(dir)
}

fn tool(sb: &LocalSandbox, name: &str) -> Arc<dyn ToolBackend> {
    sb.coding_tools(&ToolSelection {
        delete: true,
        grep: true,
        ..Default::default()
    })
    .tools
    .into_iter()
    .find(|t| t.name() == name)
    .unwrap_or_else(|| panic!("tool {name} not mounted"))
}

fn edit(old: &str, new: &str) -> Vec<EditSpec> {
    vec![EditSpec {
        old_string: old.into(),
        new_string: new.into(),
    }]
}

/// Runs `f` with `hook` as the replace hook. Tests that install one run one at a time; the hook
/// sees every replace of the process, so it must look only at its own files.
fn with_hook<T>(
    hook: impl Fn(ReplaceStep, &Path) -> std::io::Result<()> + Send + Sync + 'static,
    f: impl FnOnce() -> T,
) -> T {
    static ONE_AT_A_TIME: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    struct Remove;
    impl Drop for Remove {
        fn drop(&mut self) {
            set_replace_hook(None);
        }
    }
    let _turn = ONE_AT_A_TIME.lock();
    set_replace_hook(Some(Arc::new(hook)));
    let _remove = Remove;
    f()
}

/// A temporary folder whose files get this process's own group (Unix: a folder in `/tmp` on
/// macOS would give them `wheel`, which most users are not in).
fn tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        // SAFETY: getegid has no preconditions.
        let gid = unsafe { libc::getegid() };
        std::os::unix::fs::chown(dir.path(), None, Some(gid)).unwrap();
    }
    dir
}

/// Whether the name of `path` contains `part`.
fn named(path: &Path, part: &str) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().contains(part))
}

/// The name of a new file a replace of `target` would write.
fn leftover(target: &str, random: &str) -> String {
    ish_caps::file_tools::temp_name(target.as_ref(), random)
}

/// The new files of a replace left in `dir`.
fn leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("ish-tmp"))
        .collect()
}

/// Runs `f` on a thread and fails the test when it does not finish within `secs` seconds.
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(secs)).ok()
}

#[cfg(unix)]
mod links {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn write_edit_and_delete_refuse_a_dangling_link_out_of_the_workspace() {
        let work = tempdir();
        let outside = tempdir();
        let target = outside.path().join("autostart").join("x.desktop");
        let target_file = outside.path().join("x.desktop");
        let target_dir = outside.path().join("made");
        symlink(&target_file, work.path().join("notes")).unwrap();
        symlink(&target_dir, work.path().join("d")).unwrap();
        symlink(&target, work.path().join("deep")).unwrap();
        let rel_out = format!(
            "../{}/rel.txt",
            outside.path().file_name().unwrap().to_string_lossy()
        );
        symlink(&rel_out, work.path().join("rel")).unwrap();
        let sb = sandbox(work.path());

        for path in ["notes", "d/x.txt", "d/sub/x.txt", "deep", "rel"] {
            let result = sb.tool_write(path, "payload");
            assert!(result.is_err(), "write {path}: {result:?}");
            let result = sb.tool_edit(path, &edit("a", "b"));
            assert!(result.is_err(), "edit {path}: {result:?}");
        }
        for path in ["notes", "d", "deep", "rel"] {
            let result = sb.delete(path, true);
            assert!(result.is_err(), "delete {path}: {result:?}");
            assert!(
                work.path().join(path).symlink_metadata().is_ok(),
                "delete {path} removed the link"
            );
        }
        assert!(!target_file.exists());
        assert!(!target_dir.exists());
        assert!(!target.exists() && !outside.path().join("autostart").exists());
        assert!(!outside.path().join("rel.txt").exists());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn the_write_tool_refuses_a_dangling_link_out_of_the_workspace() {
        let work = tempdir();
        let outside = tempdir();
        let target = outside.path().join("x.desktop");
        symlink(&target, work.path().join("notes")).unwrap();
        let sb = sandbox(work.path());
        let result = tool(&sb, "write")
            .call(json!({"path": "notes", "content": "payload"}))
            .await;
        assert!(result.is_err(), "{result:?}");
        assert!(!target.exists());
    }

    #[test]
    fn write_edit_and_delete_refuse_a_link_to_an_existing_outside_file() {
        let work = tempdir();
        let outside = tempdir();
        let secret = outside.path().join("s.txt");
        std::fs::write(&secret, "secret a\n").unwrap();
        symlink(&secret, work.path().join("s")).unwrap();
        symlink(outside.path(), work.path().join("od")).unwrap();
        let sb = sandbox(work.path());
        for path in ["s", "od/s.txt"] {
            assert!(sb.tool_write(path, "x").is_err(), "write {path}");
            assert!(sb.tool_edit(path, &edit("a", "b")).is_err(), "edit {path}");
            assert!(sb.delete(path, true).is_err(), "delete {path}");
        }
        assert!(sb.tool_write("od/new.txt", "x").is_err());
        assert!(sb.delete("od", true).is_err());
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "secret a\n");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
    }

    #[test]
    fn links_that_stay_inside_the_workspace_keep_working() {
        let work = tempdir();
        let sb = sandbox(work.path());
        std::fs::create_dir(work.path().join("sub")).unwrap();
        std::fs::write(work.path().join("sub/real.txt"), "one a\n").unwrap();
        symlink("sub/real.txt", work.path().join("real")).unwrap();
        symlink(work.path().join("sub"), work.path().join("abs")).unwrap();
        symlink("sub/new.txt", work.path().join("pending")).unwrap();
        symlink("../sub/later/n.txt", work.path().join("sub/up")).unwrap();

        sb.tool_write("real", "two a\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(work.path().join("sub/real.txt")).unwrap(),
            "two a\n"
        );
        sb.tool_edit("abs/real.txt", &edit("two", "three")).unwrap();
        assert_eq!(sb.tool_read("real", 1, 10, 0).unwrap(), "1: three a");
        sb.tool_write("pending", "new\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(work.path().join("sub/new.txt")).unwrap(),
            "new\n"
        );
        sb.tool_write("sub/up", "later\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(work.path().join("sub/later/n.txt")).unwrap(),
            "later\n"
        );
        sb.tool_write("abs/made/deep.txt", "deep\n").unwrap();
        assert!(work.path().join("sub/made/deep.txt").is_file());
    }

    #[test]
    fn isolated_writes_may_still_follow_a_link_out_of_the_workspace() {
        let work = tempdir();
        let outside = tempdir();
        let target = outside.path().join("x.txt");
        symlink(&target, work.path().join("notes")).unwrap();
        let sb = sandbox(work.path()).with_isolated(true);
        sb.tool_write("notes", "payload").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "payload");
    }

    #[test]
    fn read_refuses_a_dangling_link_out_of_the_workspace() {
        let work = tempdir();
        let outside = tempdir();
        symlink(outside.path().join("later.txt"), work.path().join("l")).unwrap();
        let sb = sandbox(work.path());
        let error = sb.tool_read("l", 1, 10, 0).unwrap_err();
        assert!(error.contains("Access denied"), "{error}");
    }
}

#[cfg(unix)]
mod special_files {
    use super::*;

    fn fifo(dir: &Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        path
    }

    /// Opens the FIFO for writing and then for reading without blocking, which releases any
    /// opener stuck on it, so a failing test does not leave a thread blocked.
    fn release(path: &Path) {
        use std::os::unix::fs::OpenOptionsExt;
        let _r = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path);
        let _w = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path);
    }

    #[test]
    fn read_write_and_edit_on_a_fifo_fail_promptly() {
        let work = tempdir();
        let path = fifo(work.path(), "pipe");
        let sb = sandbox(work.path());
        let s = sb.clone();
        let read = within(5, move || s.tool_read("pipe", 1, 10, 0));
        release(&path);
        let error = read.expect("read on a FIFO did not return").unwrap_err();
        assert!(error.contains("FIFO"), "{error}");
        let s = sb.clone();
        let image = within(5, move || s.tool_read_image("pipe"));
        release(&path);
        assert_eq!(
            image.expect("image read on a FIFO did not return"),
            Ok(None)
        );
        let s = sb.clone();
        let written = within(5, move || s.tool_write("pipe", "x"));
        release(&path);
        let error = written
            .expect("write on a FIFO did not return")
            .unwrap_err();
        assert!(error.contains("FIFO"), "{error}");
        let s = sb.clone();
        let edited = within(5, move || s.tool_edit("pipe", &edit("a", "b")));
        release(&path);
        let error = edited.expect("edit on a FIFO did not return").unwrap_err();
        assert!(error.contains("FIFO"), "{error}");
        let s = sb.clone();
        let output = within(5, move || {
            let iso = s.with_isolated(true);
            iso.tool_read("/dev/zero", 1, 10, 0)
        });
        let error = output
            .expect("read of /dev/zero did not return")
            .unwrap_err();
        assert!(error.contains("character device"), "{error}");
    }

    #[tokio::test]
    async fn the_read_tool_on_a_fifo_is_an_error() {
        let work = tempdir();
        let path = fifo(work.path(), "pipe");
        let sb = sandbox(work.path());
        let read = tool(&sb, "read");
        let result =
            tokio::time::timeout(Duration::from_secs(5), read.call(json!({"path": "pipe"}))).await;
        // A worker stuck opening the FIFO keeps the runtime from shutting down: keep releasing it
        // for a while so a failure ends instead of hanging.
        if result.is_err() {
            let stuck = path.clone();
            std::thread::spawn(move || {
                for _ in 0..200 {
                    release(&stuck);
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
        }
        let error = result
            .expect("read tool on a FIFO did not return")
            .unwrap_err();
        assert!(error.contains("FIFO"), "{error}");
    }
}

/// A reader that counts the bytes it returns.
struct Counting<R> {
    inner: R,
    read: Arc<AtomicU64>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl<R: Seek> Seek for Counting<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

const SPARSE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// A 4 GiB sparse file whose first lines are `head`.
fn sparse(dir: &Path, head: &str) -> std::path::PathBuf {
    let path = dir.join("sparse.bin");
    let file = std::fs::File::create(&path).unwrap();
    std::io::Write::write_all(&mut &file, head.as_bytes()).unwrap();
    file.set_len(SPARSE_BYTES).unwrap();
    path
}

fn counted_page(path: &Path, offset: usize, byte_offset: usize) -> (String, u64) {
    let read = Arc::new(AtomicU64::new(0));
    let reader = Counting {
        inner: std::fs::File::open(path).unwrap(),
        read: read.clone(),
    };
    let page = read_page(reader, "sparse.bin", offset, 2_000, byte_offset).unwrap();
    (page, read.load(Ordering::Relaxed))
}

#[test]
fn a_page_of_a_large_sparse_file_reads_only_that_page() {
    let work = tempdir();
    let path = sparse(work.path(), "first\nsecond\n");
    // Lines 1 and 2, then line 3 (4 GiB of NUL bytes) does not fit the rest of the page.
    let (page, read) = counted_page(&path, 1, 0);
    assert_eq!(page, "1: first\n2: second\n[continue with offset=3]");
    assert!(read < 1024 * 1024, "read {read} bytes");
    // Line 3 in pieces: the first piece is the byte cap.
    let (page, read) = counted_page(&path, 3, 0);
    let note = format!("[continue with offset=3 byte_offset={READ_MAX_BYTES}]");
    assert_eq!(page, format!("3: {}\n{note}", "\0".repeat(READ_MAX_BYTES)));
    assert!(read < 1024 * 1024, "read {read} bytes");
    // A byte offset near the end of the 4 GiB line is reached by seeking.
    let line_start = "first\nsecond\n".len() as u64;
    let byte = (SPARSE_BYTES - line_start - 10) as usize;
    let (page, read) = counted_page(&path, 3, byte);
    assert_eq!(page, format!("3: {}", "\0".repeat(10)));
    assert!(read < 1024 * 1024, "read {read} bytes");
}

#[test]
fn the_read_tool_pages_a_large_sparse_file_quickly() {
    let work = tempdir();
    sparse(work.path(), "first\n");
    let sb = sandbox(work.path());
    let s = sb.clone();
    let page = within(20, move || s.tool_read("sparse.bin", 1, 2_000, 0))
        .expect("paging a sparse file did not finish")
        .unwrap();
    assert_eq!(page, "1: first\n[continue with offset=2]");
    let page = within(20, move || sb.tool_read("sparse.bin", 2, 2_000, 0))
        .expect("paging a sparse file did not finish")
        .unwrap();
    assert!(page.starts_with("2: \0\0"));
    assert!(page.ends_with(&format!(
        "[continue with offset=2 byte_offset={READ_MAX_BYTES}]"
    )));
}

#[test]
fn an_image_over_the_cap_is_refused_without_reading_it() {
    let work = tempdir();
    let path = work.path().join("huge.png");
    let file = std::fs::File::create(&path).unwrap();
    std::io::Write::write_all(&mut &file, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap();
    file.set_len(IMAGE_READ_MAX_BYTES + 1).unwrap();
    let sb = sandbox(work.path());
    let error = within(20, move || sb.tool_read_image("huge.png"))
        .expect("image read did not finish")
        .unwrap_err();
    assert!(error.contains("images over"), "{error}");
}

#[test]
fn windows_device_names_are_recognised_in_any_case_and_with_an_extension() {
    use ish_caps::file_tools::windows_device_name;
    for name in [
        "NUL",
        "nul",
        "Nul.txt",
        "con",
        "CON.tar.gz",
        "prn",
        "aux.md",
        "COM1",
        "com9.log",
        "lpt1",
        "LPT0",
        "conin$",
        "CONOUT$",
        "nul ",
        "nul.",
        "COM¹",
    ] {
        assert!(windows_device_name(name).is_some(), "{name}");
    }
    for name in [
        "null", "console", "com", "com10", "lpt", "nul_", "anul", "my.nul", "", "ÄÖÜX", "auxx",
    ] {
        assert!(windows_device_name(name).is_none(), "{name}");
    }
}

#[cfg(windows)]
mod windows_devices {
    use super::*;
    use ish_caps::EditSpec;

    #[test]
    fn read_write_edit_and_grep_refuse_device_names_promptly() {
        let work = tempdir();
        std::fs::create_dir(work.path().join("sub")).unwrap();
        let sb = sandbox(work.path());
        for path in [
            "NUL",
            "nul.txt",
            "sub\\CON",
            "sub/aux.md",
            "Com1.log",
            "LPT1",
        ] {
            let s = sb.clone();
            let p = path.to_string();
            let results = within(10, move || {
                (
                    s.tool_read(&p, 1, 10, 0),
                    s.tool_write(&p, "x"),
                    s.tool_edit(
                        &p,
                        &[EditSpec {
                            old_string: "a".into(),
                            new_string: "b".into(),
                        }],
                    ),
                    tokio::runtime::Runtime::new()
                        .unwrap()
                        .block_on(tool(&s, "grep").call(json!({"pattern": "x", "path": p}))),
                )
            })
            .unwrap_or_else(|| panic!("{path}: a file tool blocked on a device name"));
            for (tool, result) in [
                ("read", results.0),
                ("write", results.1),
                ("edit", results.2),
                ("grep", results.3),
            ] {
                let error = result.expect_err(&format!("{tool} {path}"));
                assert!(error.contains("Windows device"), "{tool} {path}: {error}");
            }
        }
    }
}

#[cfg(unix)]
mod delete_links {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn deleting_a_link_removes_the_link_and_never_its_target() {
        let work = tempdir();
        let w = work.path();
        std::fs::create_dir_all(w.join("keep/inner")).unwrap();
        std::fs::write(w.join("keep/inner/f.txt"), "f").unwrap();
        std::fs::write(w.join("file.txt"), "t").unwrap();
        symlink("file.txt", w.join("to_file")).unwrap();
        symlink(w.join("keep"), w.join("to_dir")).unwrap();
        symlink("missing.txt", w.join("dangling")).unwrap();
        std::fs::create_dir(w.join("sub")).unwrap();
        symlink("../keep", w.join("sub/up")).unwrap();
        let sb = sandbox(w);
        for link in ["to_file", "to_dir", "dangling", "sub/up"] {
            let result = sb.delete(link, true).unwrap();
            assert!(result.contains("deleted link"), "{link}: {result}");
            assert!(
                w.join(link).symlink_metadata().is_err(),
                "{link} still there"
            );
        }
        assert_eq!(std::fs::read_to_string(w.join("file.txt")).unwrap(), "t");
        assert!(w.join("keep/inner/f.txt").is_file());
        // A plain file and folder are still deleted as before.
        assert!(sb
            .delete("file.txt", false)
            .unwrap()
            .contains("deleted file"));
        assert!(sb
            .delete("keep", true)
            .unwrap()
            .contains("deleted directory"));
    }

    #[test]
    fn the_delete_tool_removes_a_link_to_a_folder_not_the_folder() {
        let work = tempdir();
        let w = work.path();
        std::fs::create_dir(w.join("data")).unwrap();
        std::fs::write(w.join("data/x"), "x").unwrap();
        symlink("data", w.join("link")).unwrap();
        let sb = sandbox(w);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime
            .block_on(tool(&sb, "delete").call(json!({"path": "link"})))
            .unwrap();
        assert!(result.contains("link"), "{result}");
        assert!(w.join("data/x").is_file());
        assert!(w.join("link").symlink_metadata().is_err());
    }
}

#[cfg(unix)]
mod grep_streaming {
    use super::*;

    #[test]
    fn a_fifo_put_in_place_after_the_check_is_skipped_without_blocking() {
        let work = tempdir();
        let path = work.path().join("late");
        // The folder was listed and `late` looked like a file; now it is a FIFO.
        std::fs::write(&path, "x").unwrap();
        std::fs::remove_file(&path).unwrap();
        let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let root =
            cap_std::fs::Dir::open_ambient_dir(work.path(), cap_std::ambient_authority()).unwrap();
        let opened = within(5, move || {
            ish_caps::os_sandbox::open_regular_in(&root, Path::new("late")).is_some()
        });
        if opened.is_none() {
            // Release a blocked opener so the thread ends.
            use std::os::unix::fs::OpenOptionsExt;
            let _w = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path);
        }
        assert_eq!(opened, Some(false), "opening the FIFO blocked or succeeded");
    }

    #[test]
    fn grep_keeps_and_shows_a_bounded_part_of_a_giant_line() {
        use ish_caps::os_sandbox::GREP_LINE_MAX_BYTES;
        let work = tempdir();
        let mut giant = String::from("needle ");
        giant.push_str(&"x".repeat(3 * GREP_LINE_MAX_BYTES));
        giant.push_str(" tail-marker\nshort needle line\n");
        std::fs::write(work.path().join("min.js"), &giant).unwrap();
        let sb = sandbox(work.path());
        let found = sb.grep("needle", ".", true).unwrap();
        let lines: Vec<&str> = found.lines().collect();
        assert_eq!(lines.len(), 2, "{}", &found[..200.min(found.len())]);
        assert!(lines[0].starts_with("min.js:1: needle xxx"));
        assert!(lines[0].contains("line cut"), "the giant line is not cut");
        assert!(
            lines[0].len() < GREP_LINE_MAX_BYTES + 200,
            "{}",
            lines[0].len()
        );
        assert_eq!(lines[1], "min.js:2: short needle line");
        // Past the cap a line is not searched.
        assert_eq!(
            sb.grep("tail-marker", ".", true).unwrap(),
            "(no matches found)"
        );
    }
}

#[test]
fn edit_keeps_a_crlf_file_crlf() {
    use ish_caps::EditSpec;
    let work = tempdir();
    let sb = sandbox(work.path());
    let file = work.path().join("w.txt");
    let edit = |old: &str, new: &str| {
        vec![EditSpec {
            old_string: old.into(),
            new_string: new.into(),
        }]
    };
    std::fs::write(&file, "a\r\nb\r\nc\r\n").unwrap();
    sb.tool_edit("w.txt", &edit("a\nb", "x\ny")).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"x\r\ny\r\nc\r\n");
    sb.tool_edit("w.txt", &edit("c", "c\nd\n")).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"x\r\ny\r\nc\r\nd\r\n\r\n");
    // An LF file stays LF; a file with both endings takes the more common one.
    std::fs::write(&file, "a\nb\n").unwrap();
    sb.tool_edit("w.txt", &edit("a", "a\nz")).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"a\nz\nb\n");
    std::fs::write(&file, "a\r\nb\r\nc\n").unwrap();
    sb.tool_edit("w.txt", &edit("c", "c\nd")).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"a\r\nb\r\nc\r\nd\n");
}

#[test]
fn edit_refuses_a_file_over_its_size_cap_without_reading_it() {
    use ish_caps::file_tools::EDIT_MAX_BYTES;
    use ish_caps::EditSpec;
    let work = tempdir();
    let path = work.path().join("big.txt");
    let file = std::fs::File::create(&path).unwrap();
    std::io::Write::write_all(&mut &file, b"needle\n").unwrap();
    file.set_len(EDIT_MAX_BYTES + 1).unwrap();
    let sb = sandbox(work.path());
    let error = sb
        .tool_edit(
            "big.txt",
            &[EditSpec {
                old_string: "needle".into(),
                new_string: "pin".into(),
            }],
        )
        .unwrap_err();
    assert!(error.contains("at most"), "{error}");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), EDIT_MAX_BYTES + 1);
}

#[cfg(unix)]
mod atomic_replace {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn write_and_edit_replace_the_file_whole_keeping_its_mode() {
        let work = tempdir();
        let path = work.path().join("f.txt");
        std::fs::write(&path, "old a\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let sb = sandbox(work.path());
        let before = std::fs::metadata(&path).unwrap().ino();
        sb.tool_write("f.txt", "new a\n").unwrap();
        let after = std::fs::metadata(&path).unwrap();
        assert_ne!(after.ino(), before, "written in place, not replaced");
        assert_eq!(after.mode() & 0o7777, 0o640);
        sb.tool_edit("f.txt", &edit("new", "edited")).unwrap();
        let edited = std::fs::metadata(&path).unwrap();
        assert_ne!(edited.ino(), after.ino(), "edited in place, not replaced");
        assert_eq!(edited.mode() & 0o7777, 0o640);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited a\n");
        sb.tool_write("brand/new.txt", "fresh").unwrap();
        assert_eq!(
            std::fs::read_to_string(work.path().join("brand/new.txt")).unwrap(),
            "fresh"
        );
        assert!(leftovers(work.path()).is_empty());
        assert!(leftovers(&work.path().join("brand")).is_empty());
    }

    #[test]
    fn a_read_only_folder_with_a_writable_file_is_written_in_place() {
        let work = tempdir();
        let dir = work.path().join("locked");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "one a\n").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let sb = sandbox(work.path());
        let write = sb.tool_write("locked/f.txt", "two a\n");
        let edit = sb.tool_edit("locked/f.txt", &edit("two", "three"));
        let content = std::fs::read_to_string(dir.join("f.txt"));
        // A new file still needs a writable folder.
        let created = sb.tool_write("locked/new.txt", "x");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        write.unwrap();
        edit.unwrap();
        assert_eq!(content.unwrap(), "three a\n");
        assert!(created.is_err() || is_root(), "{created:?}");
    }

    fn is_root() -> bool {
        // SAFETY: getuid has no preconditions.
        unsafe { libc::getuid() == 0 }
    }
}

#[cfg(unix)]
#[test]
fn a_cancelled_call_stops_its_file_work_promptly() {
    // Reading past the end of a 64 GiB sparse single-line file scans all of it to count lines.
    let work = tempdir();
    let path = work.path().join("huge.bin");
    std::fs::File::create(&path)
        .unwrap()
        .set_len(64 * 1024 * 1024 * 1024)
        .unwrap();
    let sb = sandbox(work.path());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let read = tool(&sb, "read");
    let outcome = runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_millis(300),
            read.call(json!({"path": "huge.bin", "offset": 5})),
        )
        .await
    });
    assert!(
        outcome.is_err(),
        "the scan finished before it was cancelled"
    );
    // Dropping the runtime waits for its blocking threads: the scan must stop by itself.
    let started = std::time::Instant::now();
    drop(runtime);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the cancelled read kept running for {:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
mod caches_and_output_folders {
    use super::*;
    use ish_caps::jobs::embedded;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn without_home_or_cache_variables_the_supervisor_cache_is_per_user() {
        let temp = tempdir();
        let uid = std::fs::metadata(temp.path()).unwrap().uid();
        let root = embedded::cache_root_with(None, &|_| None, temp.path());
        assert_eq!(root, temp.path().join(format!("ish-{uid}")));
        if !embedded::available() {
            return;
        }
        let file = embedded::cache_file_in(&root, true).unwrap();
        assert!(file.starts_with(&root));
        let mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        // A link in place of the per-user folder is refused and nothing is written through it.
        let other = tempdir();
        let elsewhere = other.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let link = other.path().join(format!("ish-{uid}"));
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        assert!(embedded::cache_file_in(&link, true).is_err());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn empty_home_or_cache_variables_count_as_unset() {
        let temp = tempdir();
        let unset = embedded::cache_root_with(None, &|_| None, temp.path());
        let empty = embedded::cache_root_with(None, &|_| Some("".into()), temp.path());
        assert_eq!(empty, unset);
        // An empty one does not stand in the way of the next.
        let home = |name: &str| {
            Some(if name == "HOME" {
                "/h".into()
            } else {
                "".into()
            })
        };
        assert!(embedded::cache_root_with(None, &home, temp.path()).starts_with("/h"));
    }

    #[test]
    fn removing_a_session_output_folder_removes_only_that_folder() {
        let id = format!("test-{}", uuid::Uuid::new_v4().simple());
        let (one, two) = (tempdir(), tempdir());
        let sb = LocalSandbox::new(one.path().to_str().unwrap()).with_session_output_dir(&id);
        let folder = sb.output_folder().unwrap();
        std::fs::write(folder.join("bash-1.out"), "x").unwrap();
        let neighbour = LocalSandbox::new(two.path().to_str().unwrap())
            .with_session_output_dir(&format!("{id}-other"));
        let kept = neighbour.output_folder().unwrap();
        assert!(LocalSandbox::remove_session_output_dir(&id).unwrap());
        assert!(!folder.exists());
        assert!(kept.is_dir());
        assert!(!LocalSandbox::remove_session_output_dir(&id).unwrap());
        // A link in place of the session folder is never followed.
        let outside = tempdir();
        std::fs::write(outside.path().join("precious"), "p").unwrap();
        std::fs::remove_dir(&kept).unwrap();
        std::os::unix::fs::symlink(outside.path(), &kept).unwrap();
        assert!(LocalSandbox::remove_session_output_dir(&format!("{id}-other")).is_err());
        assert!(outside.path().join("precious").is_file());
        std::fs::remove_file(&kept).unwrap();
        // An id cannot name a folder outside the output root.
        assert!(!LocalSandbox::remove_session_output_dir("../..").unwrap());
    }
}

mod own_output_folders {
    use super::*;

    #[test]
    fn an_ish_chosen_output_folder_goes_with_the_last_copy_of_its_sandbox() {
        let work = tempdir();
        let sb = LocalSandbox::new(work.path().to_str().unwrap());
        let folder = sb.output_folder().unwrap();
        std::fs::write(folder.join("bash-1.out"), "x").unwrap();
        let copy = sb.clone();
        drop(sb);
        assert!(
            folder.is_dir(),
            "removed while a copy of the sandbox was alive"
        );
        drop(copy);
        assert!(!folder.exists(), "{} was left behind", folder.display());
    }

    #[test]
    fn a_chosen_a_session_or_an_isolated_sandboxs_folder_stays() {
        let work = tempdir();
        let chosen = tempdir();
        let sb = LocalSandbox::new(work.path().to_str().unwrap())
            .with_output_dir(chosen.path().join("mine"));
        let folder = sb.output_folder().unwrap();
        drop(sb);
        assert!(folder.is_dir(), "a folder the caller chose was removed");

        let id = format!("test-{}", uuid::Uuid::new_v4().simple());
        let sb = LocalSandbox::new(work.path().to_str().unwrap()).with_session_output_dir(&id);
        let folder = sb.output_folder().unwrap();
        drop(sb);
        assert!(
            folder.is_dir(),
            "a session's folder was removed with one turn's sandbox"
        );
        assert!(LocalSandbox::remove_session_output_dir(&id).unwrap());

        let sb = LocalSandbox::new(work.path().to_str().unwrap()).with_isolated(true);
        let folder = sb.output_folder().unwrap();
        drop(sb);
        assert!(folder.is_dir(), "an isolated sandbox's folder was removed");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_folder_stays_while_a_background_job_of_the_sandbox_runs() {
        let work = tempdir();
        let sb = LocalSandbox::new(work.path().to_str().unwrap());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime
            .block_on(sb.tool_bash("sleep 20 > /dev/null 2>&1 &", Some(10.0), None))
            .unwrap();
        let controller = sb.job_controller().expect("the default supervisor");
        let started = std::time::Instant::now();
        while controller.jobs_now().is_empty() && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!controller.jobs_now().is_empty(), "the job was not seen");
        let folder = sb.output_folder().unwrap();
        drop(sb);
        assert!(folder.is_dir(), "removed while its job still logs there");
        runtime.block_on(controller.end_all());
        drop(controller);
        let _ = std::fs::remove_dir_all(&folder);
    }
}

/// The identity of the file at `path` (inode on Unix, file index on Windows), so a test tells a
/// file written in place from a replaced one.
fn inode(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(std::fs::metadata(path).unwrap().ino())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        #[link(name = "kernel32")]
        extern "system" {
            fn GetFileInformationByHandle(file: *mut std::ffi::c_void, info: *mut u32) -> i32;
        }
        // BY_HANDLE_FILE_INFORMATION: 13 DWORDs, the file index in the last two.
        let mut info = [0u32; 13];
        let file = std::fs::File::open(path).unwrap();
        // SAFETY: an open handle and a buffer of the structure's size.
        let done = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
        assert_ne!(done, 0, "{}", std::io::Error::last_os_error());
        Some((u64::from(info[11]) << 32) | u64::from(info[12]))
    }
}

mod replace_fallbacks {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn an_existing_file_is_written_in_place_when_no_new_file_can_be_made_or_renamed() {
        // Refusals: permissions, a bind-mounted file (EBUSY), a read-only mount, another device, a
        // name too long.
        let kinds = [
            ErrorKind::PermissionDenied,
            ErrorKind::ResourceBusy,
            ErrorKind::ReadOnlyFilesystem,
            ErrorKind::CrossesDevices,
            ErrorKind::InvalidFilename,
        ];
        for step in [ReplaceStep::Create, ReplaceStep::Rename] {
            for (n, kind) in kinds.into_iter().enumerate() {
                let work = tempdir();
                let name = format!("fallback-{step:?}-{n}.txt");
                let path = work.path().join(&name);
                std::fs::write(&path, "one a\n").unwrap();
                let before = inode(&path);
                let sb = sandbox(work.path());
                let target = name.clone();
                let (written, edited) = with_hook(
                    move |at, file| match at == step && named(file, &target) {
                        true => Err(kind.into()),
                        false => Ok(()),
                    },
                    || {
                        let written = sb.tool_write(&name, "two a\n");
                        (written, sb.tool_edit(&name, &edit("two", "three")))
                    },
                );
                let case = format!("{kind:?} at {step:?}");
                written.unwrap_or_else(|e| panic!("{case}: {e}"));
                edited.unwrap_or_else(|e| panic!("{case}: {e}"));
                assert_eq!(
                    std::fs::read_to_string(&path).unwrap(),
                    "three a\n",
                    "{case}"
                );
                assert_eq!(inode(&path), before, "{case}: not written in place");
                assert!(leftovers(work.path()).is_empty(), "{case}");
            }
        }
    }

    /// Errors that say the data cannot be stored: out of space, quota, I/O, memory, unknown.
    fn storage_errors() -> Vec<(String, std::io::Error)> {
        let mut errors: Vec<(String, std::io::Error)> = [
            ErrorKind::StorageFull,
            ErrorKind::QuotaExceeded,
            ErrorKind::OutOfMemory,
            ErrorKind::Other,
        ]
        .into_iter()
        .map(|kind| (format!("{kind:?}"), kind.into()))
        .collect();
        #[cfg(unix)]
        errors.push(("EIO".into(), std::io::Error::from_raw_os_error(libc::EIO)));
        #[cfg(windows)]
        errors.push((
            "ERROR_DISK_FULL".into(),
            std::io::Error::from_raw_os_error(112),
        ));
        errors
    }

    #[test]
    fn a_full_disk_or_an_io_error_leaves_the_file_whole() {
        for step in [ReplaceStep::Create, ReplaceStep::Rename] {
            for n in 0..storage_errors().len() {
                let work = tempdir();
                let name = format!("full-{step:?}-{n}.txt");
                let path = work.path().join(&name);
                std::fs::write(&path, "one a\n").unwrap();
                let sb = sandbox(work.path());
                let target = name.clone();
                let (case, written) = with_hook(
                    move |at, file| match at == step && named(file, &target) {
                        true => Err(storage_errors().swap_remove(n).1),
                        false => Ok(()),
                    },
                    || {
                        let case = format!("{} at {step:?}", storage_errors()[n].0);
                        (case, sb.tool_write(&name, "two a\n"))
                    },
                );
                let error = written.expect_err(&case);
                assert!(error.contains("could not write"), "{case}: {error}");
                assert_eq!(
                    std::fs::read_to_string(&path).unwrap(),
                    "one a\n",
                    "{case}: the file changed"
                );
                assert!(leftovers(work.path()).is_empty(), "{case}");
            }
        }
    }

    /// The folder a new file is put in is judged as it is opened: it may have become a link to one of ish's own since
    /// the path was checked.
    #[cfg(unix)]
    #[test]
    fn a_new_file_is_not_put_in_an_own_folder_that_took_the_place_of_its_own() {
        let work = tempdir();
        let (own, folder) = (work.path().join("own"), work.path().join("folder"));
        std::fs::create_dir(&own).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let sb =
            LocalSandbox::new(work.path().to_str().unwrap()).with_own_folders(vec![own.clone()]);
        let swapped = folder.clone();
        let written = with_hook(
            move |at, file| {
                if at == ReplaceStep::Folder && named(file, "own-swapped.txt") {
                    std::fs::rename(&swapped, swapped.with_file_name("moved"))?;
                    std::os::unix::fs::symlink("own", &swapped)?;
                }
                Ok(())
            },
            || sb.tool_write("folder/own-swapped.txt", "x"),
        );
        let error = written.unwrap_err();
        assert!(error.contains("ish's own folders"), "{error}");
        assert_eq!(std::fs::read_dir(&own).unwrap().count(), 0);
    }

    #[test]
    fn a_folder_that_cannot_be_opened_still_has_its_files_written() {
        let work = tempdir();
        let path = work.path().join("folder-refused.txt");
        std::fs::write(&path, "one a\n").unwrap();
        let sb = sandbox(work.path());
        let written = with_hook(
            |at, file| match at == ReplaceStep::Folder && named(file, "folder-refused.txt") {
                true => Err(ErrorKind::PermissionDenied.into()),
                false => Ok(()),
            },
            || sb.tool_write("folder-refused.txt", "two a\n"),
        );
        written.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        assert!(leftovers(work.path()).is_empty());
    }

    #[test]
    fn a_hard_linked_file_is_never_written_in_place_unless_isolated() {
        let (work, outside) = (tempdir(), tempdir());
        let real = outside.path().join("real.txt");
        let linked = work.path().join("linked.txt");
        std::fs::write(&real, "one a\n").unwrap();
        std::fs::hard_link(&real, &linked).unwrap();
        // Replaced as usual: the name outside keeps its content.
        sandbox(work.path())
            .tool_edit("linked.txt", &edit("one", "two"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "one a\n");
        assert_eq!(std::fs::read_to_string(&linked).unwrap(), "two a\n");
        std::fs::remove_file(&linked).unwrap();
        std::fs::hard_link(&real, &linked).unwrap();
        let refuse = |at: ReplaceStep, file: &Path| match at == ReplaceStep::Create
            && named(file, "linked.txt")
        {
            true => Err(ErrorKind::PermissionDenied.into()),
            false => Ok(()),
        };
        let sb = sandbox(work.path());
        let edited = with_hook(refuse, || sb.tool_edit("linked.txt", &edit("one", "two")));
        let error = edited.unwrap_err();
        assert!(error.contains("hard links"), "{error}");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "one a\n");
        // Isolated, every path is allowed: written in place through both names.
        let sb = sandbox(work.path()).with_isolated(true);
        with_hook(refuse, || sb.tool_edit("linked.txt", &edit("one", "two"))).unwrap();
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "two a\n");
    }

    #[test]
    fn a_new_file_that_cannot_be_made_is_an_error() {
        let work = tempdir();
        let sb = sandbox(work.path());
        let created = with_hook(
            |at, file| match at == ReplaceStep::Create && named(file, "never-made.txt") {
                true => Err(ErrorKind::ReadOnlyFilesystem.into()),
                false => Ok(()),
            },
            || sb.tool_write("never-made.txt", "x"),
        );
        let error = created.unwrap_err();
        assert!(
            error.contains("could not write 'never-made.txt'"),
            "{error}"
        );
        assert!(!work.path().join("never-made.txt").exists());
        assert!(leftovers(work.path()).is_empty());
    }

    #[test]
    fn a_refused_mode_change_writes_the_file_in_place() {
        let work = tempdir();
        let path = work.path().join("mode-refused.txt");
        std::fs::write(&path, "one a\n").unwrap();
        let before = inode(&path);
        let sb = sandbox(work.path());
        let modes = Arc::new(AtomicU64::new(0));
        let seen = modes.clone();
        let written = with_hook(
            move |at, file| match at == ReplaceStep::Mode && named(file, "mode-refused.txt") {
                true => {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Err(ErrorKind::PermissionDenied.into())
                }
                false => Ok(()),
            },
            || sb.tool_write("mode-refused.txt", "two a\n"),
        );
        written.unwrap();
        assert_eq!(modes.load(Ordering::SeqCst), 1, "the mode was never set");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        assert_eq!(inode(&path), before, "not written in place");
        assert!(leftovers(work.path()).is_empty());
    }

    #[test]
    fn a_failed_in_place_write_says_the_original_may_be_lost() {
        let work = tempdir();
        std::fs::write(work.path().join("half-lost.txt"), "one a\n").unwrap();
        let sb = sandbox(work.path());
        let edited = with_hook(
            |at, file| {
                let fails = matches!(at, ReplaceStep::Create | ReplaceStep::InPlaceTruncated);
                match (fails && named(file, "half-lost.txt"), at) {
                    (true, ReplaceStep::Create) => Err(ErrorKind::PermissionDenied.into()),
                    (true, _) => Err(std::io::Error::other("the disk failed")),
                    (false, _) => Ok(()),
                }
            },
            || sb.tool_edit("half-lost.txt", &edit("one", "two")),
        );
        let error = edited.unwrap_err();
        assert!(error.contains("the disk failed"), "{error}");
        assert!(error.contains("original content may be lost"), "{error}");
    }

    #[test]
    fn a_name_as_long_as_the_file_system_allows_is_created_and_replaced() {
        let work = tempdir();
        let name = format!("{}.txt", "n".repeat(251));
        let sb = sandbox(work.path());
        sb.tool_write(&name, "one a\n").unwrap();
        let path = work.path().join(&name);
        let before = inode(&path);
        sb.tool_edit(&name, &edit("one", "two")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        assert_ne!(inode(&path), before, "written in place, not replaced");
        assert!(leftovers(work.path()).is_empty());
    }

    #[test]
    fn a_cancelled_write_leaves_the_file_as_it_was_and_no_new_file() {
        let work = tempdir();
        let path = work.path().join("cancelled-write.txt");
        std::fs::write(&path, "kept\n").unwrap();
        let sb = sandbox(work.path());
        let write = tool(&sb, "write");
        // The write stops once its new file is written, until its call has been dropped.
        let (written, reached) = tokio::sync::oneshot::channel();
        let written = parking_lot::Mutex::new(Some(written));
        let (go_on, dropped) = std::sync::mpsc::channel();
        let dropped = parking_lot::Mutex::new(dropped);
        with_hook(
            move |at, file| {
                if at == ReplaceStep::Written && named(file, "cancelled-write.txt") {
                    let _ = written.lock().take().unwrap().send(());
                    let _ = dropped.lock().recv();
                }
                Ok(())
            },
            || {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                runtime.block_on(async {
                    tokio::select! {
                        _ = write.call(json!({"path": "cancelled-write.txt", "content": "changed\n"})) => {
                            panic!("the write finished before it was cancelled")
                        }
                        reached = reached => reached.unwrap(),
                    }
                });
                go_on.send(()).unwrap();
                // Dropping the runtime waits for the blocking thread of the write.
                drop(runtime);
            },
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept\n");
        assert!(
            leftovers(work.path()).is_empty(),
            "{:?}",
            leftovers(work.path())
        );
    }

    /// Two targets whose names start alike do not remove each other's leftovers.
    #[test]
    fn a_leftover_of_another_target_with_the_same_start_stays() {
        let work = tempdir();
        let start = "a".repeat(60);
        let theirs = work
            .path()
            .join(leftover(&format!("{start}-1.txt"), "0123456789ab"));
        std::fs::write(&theirs, "partial").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&theirs)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(20 * 60))
            .unwrap();
        let sb = sandbox(work.path());
        let target = format!("{start}-2.txt");
        std::fs::write(work.path().join(&target), "one\n").unwrap();
        sb.tool_write(&target, "two\n").unwrap();
        assert!(theirs.exists());
    }

    #[test]
    fn a_new_file_left_by_a_crash_is_removed_by_the_next_replace_of_its_target() {
        let work = tempdir();
        std::fs::write(work.path().join("crashed.txt"), "one\n").unwrap();
        let stale = work.path().join(leftover("crashed.txt", "0123456789ab"));
        let recent = work.path().join(leftover("crashed.txt", "ba9876543210"));
        let unrelated = work.path().join(leftover("other.txt", "0123456789ab"));
        let lookalike = work.path().join(".crashed.txt.0123456789ab.ish-tmp");
        let old = std::time::SystemTime::now() - Duration::from_secs(20 * 60);
        for file in [&stale, &recent, &unrelated, &lookalike] {
            std::fs::write(file, "partial").unwrap();
            if file != &recent {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(file)
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
            }
        }
        let sb = sandbox(work.path());
        sb.tool_write("crashed.txt", "two\n").unwrap();
        assert!(!stale.exists(), "the crash's leftover stayed");
        assert!(
            recent.exists(),
            "a replace possibly in progress lost its file"
        );
        assert!(unrelated.exists() && lookalike.exists());
    }

    #[test]
    fn a_very_large_folder_is_not_searched_for_leftovers() {
        // More entries than a replace lists (4096): the folder is not searched.
        let work = tempdir();
        for n in 0..4100 {
            std::fs::write(work.path().join(format!("f{n:05}")), "").unwrap();
        }
        std::fs::write(work.path().join("big.txt"), "one\n").unwrap();
        let stale = work.path().join(leftover("big.txt", "0123456789ab"));
        std::fs::write(&stale, "partial").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(20 * 60))
            .unwrap();
        sandbox(work.path()).tool_write("big.txt", "two\n").unwrap();
        assert!(stale.exists(), "the whole folder was listed");
    }

    #[test]
    fn a_hook_may_run_a_replace_itself() {
        // The hook runs without the hook's lock held.
        let work = tempdir();
        let other = work.path().join("other.txt");
        std::fs::write(work.path().join("outer.txt"), "one\n").unwrap();
        let sb = sandbox(work.path());
        let nested = sandbox(work.path());
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let written = with_hook(
                move |at, temp| {
                    if at == ReplaceStep::Written && named(temp, "outer.txt") {
                        nested
                            .tool_write("other.txt", "inner\n")
                            .map_err(std::io::Error::other)?;
                    }
                    Ok(())
                },
                || sb.tool_write("outer.txt", "two\n"),
            );
            let _ = done.send(written);
        });
        let written = finished
            .recv_timeout(Duration::from_secs(60))
            .expect("the replace waited for its own hook");
        written.unwrap();
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "inner\n");
    }
}

#[cfg(unix)]
mod private_replace {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn editing_a_private_file_never_exposes_its_new_contents() {
        let work = tempdir();
        let path = work.path().join("private-secret.env");
        std::fs::write(&path, "TOKEN=a\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let record = seen.clone();
        let sb = sandbox(work.path());
        let (edited, written) = with_hook(
            move |at, temp| {
                if at == ReplaceStep::Written && named(temp, "private-secret.env") {
                    let mode = std::fs::metadata(temp).unwrap().permissions().mode() & 0o777;
                    record.lock().push(mode);
                }
                Ok(())
            },
            || {
                let edited = sb.tool_edit("private-secret.env", &edit("a", "b"));
                (edited, sb.tool_write("private-secret.env", "TOKEN=c\n"))
            },
        );
        edited.unwrap();
        written.unwrap();
        assert_eq!(
            *seen.lock(),
            vec![0o600, 0o600],
            "the new contents were readable by others"
        );
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "TOKEN=c\n");
    }

    #[test]
    fn a_new_file_gets_the_default_mode() {
        let work = tempdir();
        // What the umask gives a file created now.
        std::fs::write(work.path().join("reference.txt"), "").unwrap();
        let expected = std::fs::metadata(work.path().join("reference.txt"))
            .unwrap()
            .mode()
            & 0o7777;
        let sb = sandbox(work.path());
        sb.tool_write("fresh/new.txt", "x").unwrap();
        let mode = std::fs::metadata(work.path().join("fresh/new.txt"))
            .unwrap()
            .mode()
            & 0o7777;
        assert_eq!(mode, expected, "{mode:o} instead of {expected:o}");
    }

    #[test]
    fn set_id_bits_are_kept_only_for_root() {
        let work = tempdir();
        let path = work.path().join("set-id.sh");
        std::fs::write(&path, "one a\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o6755)).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, 0o6755);
        let before = inode(&path);
        let sb = sandbox(work.path());
        sb.tool_edit("set-id.sh", &edit("one", "two")).unwrap();
        assert_ne!(inode(&path), before, "written in place, not replaced");
        let expected = if is_root() { 0o6755 } else { 0o755 };
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, expected);
    }

    /// The groups of this process.
    fn own_groups() -> Vec<libc::gid_t> {
        // SAFETY: a first call with 0 asks for the count; the buffer then holds that many.
        unsafe {
            let count = libc::getgroups(0, std::ptr::null_mut());
            let mut groups = vec![0; count.max(0) as usize];
            let got = libc::getgroups(count, groups.as_mut_ptr());
            groups.truncate(got.max(0) as usize);
            groups.push(libc::getegid());
            groups
        }
    }

    /// Gives `path` (in a folder of this user) a group this process is not in, and says how; `None`
    /// when there is no way. On macOS a file takes the group of its folder (`/tmp`'s is `wheel`)
    /// and keeps it when moved; elsewhere passwordless sudo is needed (the CI runner).
    fn give_foreign_group(path: &Path) -> Option<String> {
        let own = own_groups();
        if is_root() {
            let foreign = (65_000..).find(|gid| !own.contains(gid))?;
            std::os::unix::fs::chown(path, None, Some(foreign)).ok()?;
            return Some(format!("chown as root (group {foreign})"));
        }
        let scratch = tempfile::tempdir_in("/tmp").ok()?;
        let made = scratch.path().join("made-here");
        std::fs::write(&made, std::fs::read(path).unwrap()).ok()?;
        let gid = std::fs::metadata(&made).ok()?.gid();
        if !own.contains(&gid) && std::fs::rename(&made, path).is_ok() {
            return Some(format!("made in /tmp (group {gid})"));
        }
        ["nogroup", "nobody"].into_iter().find_map(|group| {
            std::process::Command::new("sudo")
                .args(["-n", "chgrp", group])
                .arg(path)
                .status()
                .is_ok_and(|status| status.success())
                .then(|| format!("sudo chgrp {group}"))
        })
    }

    #[test]
    fn a_file_whose_group_cannot_be_kept_keeps_its_protection() {
        let work = tempdir();
        let path = work.path().join("shared-group.txt");
        std::fs::write(&path, "one a\n").unwrap();
        let Some(how) = give_foreign_group(&path) else {
            eprintln!("skipped: no way to give the file a group this user is not in");
            return;
        };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660)).unwrap();
        let before = std::fs::metadata(&path).unwrap();
        assert!(!own_groups().contains(&before.gid()), "{how}");
        let tried = Arc::new(AtomicU64::new(0));
        let count = tried.clone();
        let sb = sandbox(work.path());
        let (edited, written) = with_hook(
            move |at, temp| {
                if at == ReplaceStep::Create && named(temp, "shared-group.txt") {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            },
            || {
                let edited = sb.tool_edit("shared-group.txt", &edit("one", "two"));
                (edited, sb.tool_write("shared-group.txt", "three a\n"))
            },
        );
        edited.unwrap();
        written.unwrap();
        let after = std::fs::metadata(&path).unwrap();
        if is_root() {
            // root can give a new file the group, so it need not write in place
            assert_eq!(tried.load(Ordering::SeqCst), 2, "{how}");
        } else {
            assert_eq!(
                tried.load(Ordering::SeqCst),
                0,
                "{how}: a new file was written first"
            );
            assert_eq!(after.ino(), before.ino(), "{how}: not written in place");
        }
        assert_eq!(after.gid(), before.gid(), "{how}: the file lost its group");
        assert_eq!(after.uid(), before.uid());
        assert_eq!(after.permissions().mode() & 0o777, 0o660);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "three a\n");
        assert!(leftovers(work.path()).is_empty());
    }

    #[test]
    fn a_file_of_another_user_is_written_in_place_without_a_new_file() {
        // Needs passwordless sudo to hand the file to another user (the CI runner).
        let work = tempdir();
        let path = work.path().join("foreign-owner.txt");
        std::fs::write(&path, "one a\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let handed = std::process::Command::new("sudo")
            .args(["-n", "chown", "nobody"])
            .arg(&path)
            .status()
            .is_ok_and(|status| status.success());
        if !handed || is_root() {
            eprintln!("skipped: no passwordless sudo to hand the file to another user");
            return;
        }
        let before = std::fs::metadata(&path).unwrap();
        let tried = Arc::new(AtomicU64::new(0));
        let count = tried.clone();
        let sb = sandbox(work.path());
        let edited = with_hook(
            move |at, temp| {
                if at == ReplaceStep::Create && named(temp, "foreign-owner.txt") {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            },
            || sb.tool_edit("foreign-owner.txt", &edit("one", "two")),
        );
        edited.unwrap();
        assert_eq!(
            tried.load(Ordering::SeqCst),
            0,
            "a new file was written first"
        );
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!((after.ino(), after.uid()), (before.ino(), before.uid()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
    }

    fn is_root() -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
}

/// A target with an ACL or other extended attributes is written in place, keeping them.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod extended_attributes {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::process::Command;

    /// A folder on the file system of the build, which keeps ACLs and user attributes (a tmpfs
    /// `/tmp` may not).
    fn workspace() -> tempfile::TempDir {
        tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
    }

    fn run(command: &mut Command) -> String {
        let out = command
            .output()
            .unwrap_or_else(|e| panic!("{command:?}: {e} (on Linux, install the acl package)"));
        assert!(out.status.success(), "{command:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The ACL of `path` as text.
    fn acl(path: &Path) -> String {
        if cfg!(target_os = "linux") {
            run(Command::new("getfacl")
                .args(["--omit-header", "-n"])
                .arg(path))
        } else {
            // `ls -len`: the first line is the file's (with its time), the rest its ACL entries,
            // with ids rather than names (a name lookup may fail and show the id).
            let listing = run(Command::new("ls").arg("-len").arg(path));
            listing.lines().skip(1).collect::<Vec<_>>().join("\n")
        }
    }

    #[test]
    fn a_file_with_an_acl_is_written_in_place_keeping_it() {
        let work = workspace();
        let path = work.path().join("with-acl.txt");
        std::fs::write(&path, "one a\n").unwrap();
        if cfg!(target_os = "linux") {
            // The owning group may not read, `nobody` may; `stat` shows 0640 (the mask).
            run(Command::new("chmod").arg("640").arg(&path));
            run(Command::new("setfacl")
                .args(["-m", "g::---,u:nobody:r,m::r"])
                .arg(&path));
        } else {
            run(Command::new("chmod")
                .args(["+a", "user:nobody allow read"])
                .arg(&path));
        }
        let before = (acl(&path), inode(&path));
        let entry = if cfg!(target_os = "linux") {
            "mask::r--"
        } else {
            "allow read"
        };
        assert!(before.0.contains(entry), "{}", before.0);
        let sb = sandbox(work.path());
        sb.tool_write("with-acl.txt", "two a\n").unwrap();
        sb.tool_edit("with-acl.txt", &edit("two", "three")).unwrap();
        assert_eq!((acl(&path), inode(&path)), before);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "three a\n");
        assert!(leftovers(work.path()).is_empty());
    }

    #[test]
    fn a_file_whose_folder_now_passes_on_an_acl_is_written_in_place() {
        // The file has no ACL, but a new file in its folder would get one that lets `nobody` read.
        let work = workspace();
        let path = work.path().join("plain-in-acl-folder.txt");
        std::fs::write(&path, "one a\n").unwrap();
        if cfg!(target_os = "linux") {
            run(Command::new("setfacl")
                .args(["-d", "-m", "u:nobody:r"])
                .arg(work.path()));
        } else {
            run(Command::new("chmod")
                .args(["+a", "user:nobody allow read,file_inherit"])
                .arg(work.path()));
        }
        let before = (acl(&path), inode(&path));
        let sb = sandbox(work.path());
        let moded = Arc::new(AtomicU64::new(0));
        let count = moded.clone();
        let edited = with_hook(
            move |at, temp| {
                if at == ReplaceStep::Mode && named(temp, "plain-in-acl-folder.txt") {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            },
            || sb.tool_edit("plain-in-acl-folder.txt", &edit("one", "two")),
        );
        edited.unwrap();
        // The new file, which the folder gave an ACL, never got a wider mode.
        assert_eq!(moded.load(Ordering::SeqCst), 0, "the mode was set first");
        assert_eq!((acl(&path), inode(&path)), before);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        assert!(leftovers(work.path()).is_empty());
    }

    const NAME: &str = if cfg!(target_os = "linux") {
        "user.ish-test"
    } else {
        "com.example.ish-test"
    };

    fn set_attribute(path: &Path, value: &[u8]) {
        let (path, name) = (
            CString::new(path.as_os_str().as_bytes()).unwrap(),
            CString::new(NAME).unwrap(),
        );
        // SAFETY: NUL-terminated strings and a buffer of `value.len()` bytes.
        let done = unsafe {
            #[cfg(target_os = "linux")]
            {
                libc::setxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            }
            #[cfg(target_os = "macos")]
            {
                libc::setxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                    0,
                )
            }
        };
        assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
    }

    fn attribute(path: &Path) -> Vec<u8> {
        let (path, name) = (
            CString::new(path.as_os_str().as_bytes()).unwrap(),
            CString::new(NAME).unwrap(),
        );
        let mut buf = vec![0u8; 256];
        // SAFETY: NUL-terminated strings and a buffer of 256 bytes.
        let got = unsafe {
            #[cfg(target_os = "linux")]
            {
                libc::getxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            }
            #[cfg(target_os = "macos")]
            {
                libc::getxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    0,
                    0,
                )
            }
        };
        assert!(got >= 0, "{}", std::io::Error::last_os_error());
        buf.truncate(got as usize);
        buf
    }

    #[test]
    fn a_file_with_extended_attributes_is_written_in_place_keeping_them() {
        let work = workspace();
        let path = work.path().join("with-xattr.txt");
        std::fs::write(&path, "one a\n").unwrap();
        set_attribute(&path, b"kept");
        let before = inode(&path);
        let sb = sandbox(work.path());
        sb.tool_edit("with-xattr.txt", &edit("one", "two")).unwrap();
        assert_eq!(attribute(&path), b"kept");
        assert_eq!(inode(&path), before, "not written in place");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        // A file without them is still replaced whole.
        std::fs::write(work.path().join("plain.txt"), "one a\n").unwrap();
        let plain = inode(&work.path().join("plain.txt"));
        sb.tool_edit("plain.txt", &edit("one", "two")).unwrap();
        assert_ne!(
            inode(&work.path().join("plain.txt")),
            plain,
            "written in place"
        );
    }
}

/// Real mounts: a bind-mounted file and a writable file in a read-only mount (Linux, with
/// passwordless sudo: the CI runner).
#[cfg(target_os = "linux")]
mod mounts {
    use super::*;
    use std::process::Command;

    fn sudo(args: &[&std::ffi::OsStr]) -> bool {
        Command::new("sudo")
            .arg("-n")
            .args(args)
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Unmounts its path when dropped.
    struct Mounted(std::path::PathBuf);

    impl Drop for Mounted {
        fn drop(&mut self) {
            sudo(&["umount".as_ref(), self.0.as_os_str()]);
        }
    }

    fn bind(source: &Path, target: &Path) -> Option<Mounted> {
        sudo(&[
            "mount".as_ref(),
            "--bind".as_ref(),
            source.as_os_str(),
            target.as_os_str(),
        ])
        .then(|| Mounted(target.to_path_buf()))
    }

    #[test]
    fn a_bind_mounted_file_is_written_in_place() {
        let (work, outside) = (tempdir(), tempdir());
        let source = outside.path().join("source.txt");
        std::fs::write(&source, "one a\n").unwrap();
        let path = work.path().join("mounted.txt");
        std::fs::write(&path, "").unwrap();
        let Some(_mounted) = bind(&source, &path) else {
            eprintln!("skipped: no passwordless sudo to bind-mount a file");
            return;
        };
        let sb = sandbox(work.path());
        sb.tool_write("mounted.txt", "two a\n").unwrap();
        sb.tool_edit("mounted.txt", &edit("two", "three")).unwrap();
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "three a\n");
        assert!(leftovers(work.path()).is_empty());
    }

    #[test]
    fn a_writable_file_in_a_read_only_mount_is_written_in_place() {
        let (work, outside) = (tempdir(), tempdir());
        let folder = work.path().join("read-only");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("f.txt"), "").unwrap();
        let source = outside.path().join("source.txt");
        std::fs::write(&source, "one a\n").unwrap();
        let Some(_folder) = bind(&folder, &folder) else {
            eprintln!("skipped: no passwordless sudo to mount a folder read-only");
            return;
        };
        let remounted = sudo(&[
            "mount".as_ref(),
            "-o".as_ref(),
            "remount,bind,ro".as_ref(),
            folder.as_os_str(),
        ]);
        assert!(remounted, "could not make the mount read-only");
        let _file = bind(&source, &folder.join("f.txt")).expect("bind the writable file");
        let sb = sandbox(work.path());
        sb.tool_write("read-only/f.txt", "two a\n").unwrap();
        sb.tool_edit("read-only/f.txt", &edit("two", "three"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "three a\n");
        let created = sb.tool_write("read-only/new.txt", "x").unwrap_err();
        assert!(created.contains("could not write"), "{created}");
    }
}

#[cfg(windows)]
mod windows_acls {
    use super::*;
    use ish_caps::file_tools::{Carried, Given};
    use std::process::Command;

    fn icacls(path: &Path, args: &[&str]) {
        let status = Command::new("icacls")
            .arg(path)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "icacls {args:?}");
    }

    /// The entries of `path`'s ACL as icacls shows them, without the path.
    fn acl(path: &Path) -> Vec<String> {
        let out = Command::new("icacls").arg(path).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8_lossy(&out.stdout).replace(&*path.to_string_lossy(), "");
        text.lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty() && !line.starts_with("Successfully processed"))
            .collect()
    }

    /// Edits `name` in `work` with a hook that records the new file's ACL when it holds the
    /// content and whether anyone else could open it then; checks the file's ACL is unchanged
    /// and the new file had it.
    fn edit_keeping_acl(work: &Path, name: &str) {
        let path = work.join(name);
        let before = acl(&path);
        let identity = inode(&path);
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let record = seen.clone();
        let target = name.to_string();
        let sb = sandbox(work);
        let edited = with_hook(
            move |at, temp| {
                if at == ReplaceStep::Written && named(temp, &target) {
                    let opened = std::fs::File::open(temp).map_err(|e| e.raw_os_error());
                    record.lock().push((acl(temp), opened.err()));
                }
                Ok(())
            },
            || sb.tool_edit(name, &edit("one", "two")),
        );
        edited.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        assert_ne!(
            inode(&path),
            identity,
            "{name}: written in place, not replaced"
        );
        let seen = seen.lock();
        // ERROR_SHARING_VIOLATION: the new file's content is open to no one else.
        assert_eq!(*seen, vec![(before.clone(), Some(Some(32)))], "{name}");
        let after = acl(&path);
        eprintln!("{name}: ACL before the edit: {before:?}; after: {after:?}");
        assert_eq!(after, before, "the edit changed the file's ACL");
        assert!(leftovers(work).is_empty());
    }

    #[test]
    fn editing_a_file_keeps_its_own_acl() {
        let work = tempdir();
        let user = std::env::var("USERNAME").unwrap();
        // Only the user: unlike what a new file in this folder gets (inherited entries, or the
        // token's default of SYSTEM, Administrators and the user).
        let path = work.path().join("restricted.txt");
        std::fs::write(&path, "one a\n").unwrap();
        icacls(
            &path,
            &[
                "/inheritance:r",
                "/grant:r",
                &format!("{user}:F"),
                "/remove:g",
                "*S-1-5-18",
                "*S-1-5-32-544",
            ],
        );
        edit_keeping_acl(work.path(), "restricted.txt");
        // Inherited entries and one of its own.
        let path = work.path().join("inheriting.txt");
        std::fs::write(&path, "one a\n").unwrap();
        icacls(&path, &["/grant", "*S-1-5-32-545:(R)"]);
        edit_keeping_acl(work.path(), "inheriting.txt");
    }

    #[test]
    fn a_new_file_whose_acl_denies_us_delete_is_still_removed() {
        // The target denies the user DELETE and the folder denies deleting its files; the new
        // file carries the target's DACL. When its rename fails, it must still go.
        let work = tempdir();
        let user = std::env::var("USERNAME").unwrap();
        let path = work.path().join("undeletable.txt");
        std::fs::write(&path, "one a\n").unwrap();
        let probe = work.path().join("probe.txt");
        std::fs::write(&probe, "").unwrap();
        for file in [&path, &probe] {
            icacls(file, &["/deny", &format!("{user}:(DE)")]);
        }
        icacls(work.path(), &["/deny", &format!("{user}:(DC)")]);
        // Such a file cannot be removed by its name.
        let probe_removed = std::fs::remove_file(&probe);
        let sb = sandbox(work.path());
        let edited = with_hook(
            |at, file| match at == ReplaceStep::Rename && named(file, "undeletable.txt") {
                // A refused rename, which an in-place write follows.
                true => Err(std::io::ErrorKind::PermissionDenied.into()),
                false => Ok(()),
            },
            || sb.tool_edit("undeletable.txt", &edit("one", "two")),
        );
        let left = leftovers(work.path());
        icacls(work.path(), &["/remove:d", &user]);
        for file in [&path, &probe] {
            icacls(file, &["/remove:d", &user]);
        }
        assert!(
            probe_removed.is_err(),
            "the folder lets the user delete the file"
        );
        edited.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        assert!(left.is_empty(), "left behind: {left:?}");
    }

    #[test]
    fn literal_names_win32_would_change_are_refused_or_written_in_place() {
        let work = tempdir();
        let sb = sandbox(work.path());
        for name in ["dotted.", "spaced "] {
            let error = sb.tool_write(name, "x").unwrap_err();
            assert!(error.contains("cannot be created"), "{name}: {error}");
        }
        assert!(sb.tool_write("colon.txt:stream", "x").is_err());
        // An existing file Win32 opens under such a name is written in place.
        std::fs::write(work.path().join("spaced"), "one\n").unwrap();
        sb.tool_write("spaced ", "two\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(work.path().join("spaced")).unwrap(),
            "two\n"
        );
        let mut names: Vec<String> = std::fs::read_dir(work.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["spaced"]);
    }

    #[test]
    fn an_edit_keeps_the_mark_of_the_web_and_attributes() {
        use std::os::windows::fs::MetadataExt;
        let work = tempdir();
        let zoned = work.path().join("zoned.txt");
        std::fs::write(&zoned, "one a\n").unwrap();
        let zone = work.path().join("zoned.txt:Zone.Identifier");
        std::fs::write(&zone, "[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
        // Hidden, and not content indexed (FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, 0x2000).
        let (hidden, unindexed) = (
            work.path().join("hidden.txt"),
            work.path().join("unindexed.txt"),
        );
        for (file, flag) in [(&hidden, "+h"), (&unindexed, "+i")] {
            std::fs::write(file, "one a\n").unwrap();
            let status = Command::new("attrib").arg(flag).arg(file).status().unwrap();
            assert!(status.success());
        }
        let sb = sandbox(work.path());
        sb.tool_edit("zoned.txt", &edit("one", "two")).unwrap();
        sb.tool_edit("hidden.txt", &edit("one", "two")).unwrap();
        sb.tool_edit("unindexed.txt", &edit("one", "two")).unwrap();
        assert_eq!(std::fs::read_to_string(&unindexed).unwrap(), "two a\n");
        let attributes = std::fs::metadata(&unindexed).unwrap().file_attributes();
        assert_ne!(
            attributes & 0x2000,
            0,
            "the edit dropped the not-indexed attribute"
        );
        // Compressed (FILE_ATTRIBUTE_COMPRESSED, 0x800): a new file cannot be given that by its
        // attributes alone.
        let compressed = work.path().join("compressed.txt");
        std::fs::write(&compressed, "one a\n").unwrap();
        let status = Command::new("compact")
            .arg("/c")
            .arg(&compressed)
            .status()
            .unwrap();
        assert!(status.success());
        let before = std::fs::metadata(&compressed).unwrap().file_attributes();
        assert_ne!(before & 0x800, 0, "compact did not compress the file");
        sb.tool_edit("compressed.txt", &edit("one", "two")).unwrap();
        assert_eq!(std::fs::read_to_string(&compressed).unwrap(), "two a\n");
        let attributes = std::fs::metadata(&compressed).unwrap().file_attributes();
        assert_ne!(attributes & 0x800, 0, "the edit dropped the compression");
        assert_eq!(std::fs::read_to_string(&zoned).unwrap(), "two a\n");
        assert_eq!(
            std::fs::read_to_string(&zone).unwrap(),
            "[ZoneTransfer]\r\nZoneId=3\r\n",
            "the edit stripped the Mark of the Web"
        );
        assert_eq!(std::fs::read_to_string(&hidden).unwrap(), "two a\n");
        let attributes = std::fs::metadata(&hidden).unwrap().file_attributes();
        assert_ne!(attributes & 0x2, 0, "the edit dropped the hidden attribute");
    }

    #[test]
    fn a_file_moved_from_another_folder_keeps_its_acl() {
        // Moved within the volume, a file keeps the entries its first folder passed on.
        let work = tempdir();
        let (first, second) = (work.path().join("first"), work.path().join("second"));
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        icacls(&first, &["/grant", "*S-1-5-32-545:(OI)(R)"]);
        std::fs::write(first.join("moved.txt"), "one a\n").unwrap();
        std::fs::rename(first.join("moved.txt"), second.join("moved.txt")).unwrap();
        let path = second.join("moved.txt");
        let before = acl(&path);
        assert!(
            before
                .iter()
                .any(|entry| entry.contains("S-1-5-32-545") || entry.contains("Users")),
            "{before:?}"
        );
        let sb = sandbox(work.path());
        sb.tool_edit("second/moved.txt", &edit("one", "two"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        assert_eq!(acl(&path), before, "the edit changed the moved file's ACL");
    }

    /// The owner, and the DACL with its flags, as SDDL.
    fn owner_and_dacl(path: &Path) -> (String, String) {
        let out = Command::new("powershell")
            .args(["-NoProfile", "-Command"])
            .arg("(New-Object IO.FileInfo $env:ISH_TEST_FILE).GetAccessControl().Sddl")
            .env("ISH_TEST_FILE", path)
            .output()
            .unwrap();
        let sddl = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let (owner, rest) = sddl.split_once("G:").expect(&sddl);
        let dacl = &rest[rest.find("D:").expect(&sddl)..];
        (owner.to_string(), dacl.to_string())
    }

    /// The files of one user can have two owners: Git Bash and the programs it starts make files of
    /// the user, an elevated process makes files of the Administrators group. A new file takes the
    /// place of either and keeps its owner and access list.
    #[test]
    fn a_file_of_either_owner_the_user_has_is_replaced_and_keeps_it() {
        let work = tempdir();
        let whoami = Command::new("whoami").output().unwrap();
        let user = String::from_utf8_lossy(&whoami.stdout).trim().to_string();
        let mut owners = Vec::new();
        for (name, owner) in [("user.txt", &*user), ("group.txt", "*S-1-5-32-544")] {
            let path = work.path().join(name);
            std::fs::write(&path, "one a\n").unwrap();
            let set = Command::new("icacls")
                .arg(&path)
                .args(["/setowner", owner])
                .output()
                .unwrap();
            // only an elevated process may give a file to the group
            assert!(set.status.success() || name == "group.txt", "{set:?}");
            let before = owner_and_dacl(&path);
            owners.push(before.0.clone());

            let identity = inode(&path);
            let sb = sandbox(work.path());
            sb.tool_edit(name, &edit("one", "two")).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
            assert_ne!(inode(&path), identity, "{name} was written in place");
            assert_eq!(owner_and_dacl(&path), before, "after the edit of {name}");

            // as an undo does it: the new file is made with what the folder gives
            let carried = Carried::of(&std::fs::File::open(&path).unwrap()).unwrap();
            let new = work.path().join("new.txt");
            let mut options = std::fs::OpenOptions::new();
            std::os::windows::fs::OpenOptionsExt::access_mode(&mut options, 0xC00C_0000);
            let file = options.write(true).create_new(true).open(&new).unwrap();
            assert_eq!(carried.give(&file, &new, 0), Given::All, "{name}");
            drop(file);
            assert_eq!(owner_and_dacl(&new), before, "the new file for {name}");
            std::fs::remove_file(&new).unwrap();
        }
        eprintln!("owners: {owners:?}");
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            assert_ne!(owners[0], owners[1], "the runner is elevated: two owners");
        }
    }

    /// An owner the user does not have is not given, and nothing is replaced then.
    #[test]
    fn a_file_of_another_owner_is_written_in_place_and_keeps_it() {
        let work = tempdir();
        let path = work.path().join("system.txt");
        std::fs::write(&path, "one a\n").unwrap();
        let system = ["/setowner", "*S-1-5-18"];
        let set = Command::new("icacls").arg(&path).args(system).output();
        if !set.unwrap().status.success() {
            eprintln!("skipped: only an elevated process can give a file to the system");
            return;
        }
        let (before, identity) = (owner_and_dacl(&path), inode(&path));
        assert_eq!(before.0, "O:SY");
        let sb = sandbox(work.path());
        sb.tool_edit("system.txt", &edit("one", "two")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        assert_eq!(inode(&path), identity, "a new file took its place");
        assert_eq!(owner_and_dacl(&path), before);
        let carried = Carried::of(&std::fs::File::open(&path).unwrap()).unwrap();
        let new = work.path().join("new.txt");
        let mut options = std::fs::OpenOptions::new();
        std::os::windows::fs::OpenOptionsExt::access_mode(&mut options, 0xC00C_0000);
        let file = options.write(true).create_new(true).open(&new).unwrap();
        assert_eq!(carried.give(&file, &new, 0), Given::Not);
    }

    #[test]
    fn a_failed_clear_of_delete_on_close_never_loses_the_file() {
        let work = tempdir();
        let path = work.path().join("kept.txt");
        std::fs::write(&path, "one a\n").unwrap();
        let sb = sandbox(work.path());
        let renames = Arc::new(AtomicU64::new(0));
        let count = renames.clone();
        let written = with_hook(
            move |at, temp| {
                if at == ReplaceStep::Rename && named(temp, "kept.txt") {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                match at == ReplaceStep::KeepOnClose && named(temp, "kept.txt") {
                    true => Err(std::io::ErrorKind::PermissionDenied.into()),
                    false => Ok(()),
                }
            },
            || sb.tool_write("kept.txt", "two a\n"),
        );
        written.unwrap();
        // Still marked to be deleted on close, the new file is never renamed over the target.
        assert_eq!(
            renames.load(Ordering::SeqCst),
            0,
            "renamed while still marked"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        assert!(leftovers(work.path()).is_empty());
    }

    #[test]
    fn a_file_of_another_owner_keeps_its_owner() {
        let work = tempdir();
        let path = work.path().join("owned.txt");
        std::fs::write(&path, "one a\n").unwrap();
        // `dir /q` shows each file's owner.
        let owner = || {
            let out = Command::new("cmd")
                .args(["/c", "dir", "/q"])
                .arg(&path)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.lines()
                .find(|line| line.contains("owned.txt"))
                .map(|line| {
                    // Date, time, size, owner, name: what stands between the size and the name. The
                    // time is not compared, since the minute may change during the test.
                    let words: Vec<&str> = line.split_whitespace().collect();
                    let is_size =
                        |word: &&str| word.chars().all(|c| c.is_ascii_digit() || c == ',');
                    let size = words.iter().rposition(is_size).expect("a size in the line");
                    words[size + 1..words.len() - 1].join(" ")
                })
                .unwrap_or_else(|| format!("no line for the file in {text:?} {out:?}"))
        };
        let handed = Command::new("icacls")
            .arg(&path)
            .args(["/setowner", "*S-1-5-18"])
            .status()
            .is_ok_and(|status| status.success());
        assert!(
            handed,
            "this test needs an elevated (administrator) user: only one can give a file to another owner"
        );
        let before = owner();
        assert!(before.contains("SYSTEM"), "{before}");
        let sb = sandbox(work.path());
        sb.tool_edit("owned.txt", &edit("one", "two")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        assert_eq!(owner(), before, "the edit changed the owner");
    }
}

#[test]
fn a_relative_output_path_names_a_file_in_the_output_folder() {
    let work = tempdir();
    let sb = sandbox(work.path());
    let big: String = (0..3000).map(|i| format!("row {i:05}\n")).collect();
    let (_, record) = sb.store_and_cap("bash", big.as_bytes()).unwrap();
    let stored = record.expect("a capped result").raw_output_path;
    let name = stored.file_name().unwrap().to_string_lossy().into_owned();
    let page = sb.read_output_file(&name, 1, 2, 0).unwrap();
    assert!(page.starts_with("1: row 00000\n2: row 00001"), "{page}");
}

#[test]
fn only_files_inside_the_output_folder_can_be_read_as_outputs() {
    let work = tempdir();
    let sb = sandbox(work.path());
    let folder = sb.output_folder().unwrap();
    // Existing files, so the refusal comes from the containment check, not a missing file.
    let beside = folder.parent().unwrap().join("escape.txt");
    std::fs::write(&beside, "outside\n").unwrap();
    let elsewhere = work.path().join("elsewhere.txt");
    std::fs::write(&elsewhere, "outside\n").unwrap();
    let refused = [
        sb.read_output_file("../escape.txt", 1, 2, 0),
        sb.read_output_file(elsewhere.to_str().unwrap(), 1, 2, 0),
    ];
    // A link inside the folder that leads out of it.
    #[cfg(unix)]
    let through_link = {
        std::os::unix::fs::symlink(&elsewhere, folder.join("link-out.txt")).unwrap();
        Some(sb.read_output_file("link-out.txt", 1, 2, 0))
    };
    #[cfg(not(unix))]
    let through_link = None;
    for outcome in refused.into_iter().chain(through_link) {
        let error = outcome.unwrap_err();
        assert!(error.contains("Access denied"), "{error}");
    }
}

#[test]
fn two_session_ids_never_share_an_output_folder() {
    let work = tempdir();
    let root = work.path().to_str().unwrap();
    let folder = |id: &str| {
        LocalSandbox::new(root)
            .with_session_output_dir(id)
            .output_dir
            .clone()
    };
    let prefix = "x".repeat(150);
    let (a, b) = (folder(&format!("{prefix}A")), folder(&format!("{prefix}B")));
    assert_ne!(a, b, "two long ids share {}", a.display());
    assert_ne!(folder("\u{1}0"), folder("\u{10}"));
    assert_eq!(folder("same"), folder("same"));
    // Distinct on a file system that ignores case (macOS, Windows).
    let (upper, lower) = (folder("session-Abc"), folder("session-abc"));
    assert_ne!(
        upper.to_string_lossy().to_lowercase(),
        lower.to_string_lossy().to_lowercase()
    );
    for id in [format!("{prefix}A"), "é".repeat(200), "A".repeat(200)] {
        let name = folder(&id)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(name.len() <= 125, "{} bytes", name.len());
        assert!(!name.bytes().any(|b| b.is_ascii_uppercase()), "{name}");
    }
}

#[test]
fn searches_of_the_workspace_leave_out_an_output_folder_inside_it() {
    let work = tempdir();
    let sb = LocalSandbox::new(work.path().to_str().unwrap())
        .with_output_dir(work.path().join("run.json.tool-output"));
    std::fs::write(work.path().join("notes.txt"), "needle in the workspace\n").unwrap();
    let big: String = (0..3000).map(|i| format!("needle {i:05}\n")).collect();
    let (_, record) = sb.store_and_cap("bash", big.as_bytes()).unwrap();
    let stored = record.expect("a capped result").raw_output_path;
    let stored_name = stored.file_name().unwrap().to_string_lossy().into_owned();
    let grep = tool(&sb, "grep");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let found = runtime
        .block_on(grep.call(json!({"pattern": "needle", "path": "."})))
        .unwrap();
    assert!(found.contains("notes.txt"), "{found}");
    assert!(!found.contains("tool-output"), "{found}");
    let globbed = sb.glob("**/*", ".").unwrap();
    assert!(globbed.contains("notes.txt"), "{globbed}");
    assert!(!globbed.contains("tool-output"), "{globbed}");
    // Asked for by name, the folder and its files stay reachable.
    let inside = sb
        .grep("needle 00001", "run.json.tool-output", true)
        .unwrap();
    assert!(inside.contains(&stored_name), "{inside}");
    let page = sb.read_output_file(&stored_name, 1, 1, 0).unwrap();
    assert!(page.contains("needle 00000"), "{page}");
}

#[test]
fn only_an_isolated_sandbox_writes_outside_the_workspace() {
    let (work, outside) = (tempdir(), tempdir());
    let target = outside.path().join("written-from-outside.txt");
    let target_name = target.to_str().unwrap();
    let refused = sandbox(work.path()).tool_write(target_name, "x");
    assert!(refused.is_err(), "{refused:?}");
    assert!(!target.exists());
    sandbox(work.path())
        .with_isolated(true)
        .tool_write(target_name, "x")
        .unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "x");
}

/// The in-place write goes through the file the tool checked, on Windows too: another file put under its name
/// is not written.
#[test]
fn a_target_swapped_for_another_file_before_an_in_place_write_is_not_written() {
    let work = tempdir();
    let path = work.path().join("exchanged.txt");
    std::fs::write(&path, "one a\n").unwrap();
    let sb = sandbox(work.path());
    let target = path.clone();
    let edited = with_hook(
        move |at, file| {
            if at == ReplaceStep::Create && named(file, "exchanged.txt") {
                // No new file can be made: the target is written in place.
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            // Put there after the last look at the file, when it is already being written.
            if at == ReplaceStep::InPlaceTruncated && named(file, "exchanged.txt") {
                std::fs::rename(&target, target.with_file_name("exchanged-old.txt")).unwrap();
                std::fs::write(&target, "one other\n").unwrap();
            }
            Ok(())
        },
        || sb.tool_edit("exchanged.txt", &edit("one", "two")),
    );
    edited.unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "one other\n",
        "the write went to the file put in its place"
    );
    assert_eq!(
        std::fs::read_to_string(work.path().join("exchanged-old.txt")).unwrap(),
        "two a\n"
    );
}

/// The in-place write goes through the file the tool checked, never a path opened again.
#[cfg(unix)]
mod checked_target {
    use super::*;
    use std::io::ErrorKind;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn is_root() -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn a_target_swapped_for_a_link_before_an_in_place_write_is_not_followed() {
        let work = tempdir();
        let path = work.path().join("swapped.txt");
        let sibling = work.path().join("deploy.sh");
        std::fs::write(&path, "one a\n").unwrap();
        std::fs::write(&sibling, "keep\n").unwrap();
        let sb = sandbox(work.path());
        let (target, other) = (path.clone(), sibling.clone());
        let edited = with_hook(
            move |at, file| {
                if at == ReplaceStep::Create && named(file, "swapped.txt") {
                    // No new file can be made: the target is written in place.
                    return Err(ErrorKind::PermissionDenied.into());
                }
                // Put there after the last look at the file, when it is already being written.
                if at == ReplaceStep::InPlaceTruncated && named(file, "swapped.txt") {
                    std::fs::rename(&target, target.with_file_name("swapped-old.txt")).unwrap();
                    std::os::unix::fs::symlink(&other, &target).unwrap();
                }
                Ok(())
            },
            || sb.tool_edit("swapped.txt", &edit("one", "two")),
        );
        edited.unwrap();
        assert_eq!(
            std::fs::read_to_string(&sibling).unwrap(),
            "keep\n",
            "the write followed the link put in place of the file"
        );
        assert_eq!(
            std::fs::read_to_string(work.path().join("swapped-old.txt")).unwrap(),
            "two a\n"
        );
    }

    #[test]
    fn a_mode_the_file_system_ignores_writes_the_file_in_place() {
        let work = tempdir();
        let path = work.path().join("mode-ignored.txt");
        std::fs::write(&path, "one a\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let before = inode(&path);
        let sb = sandbox(work.path());
        let edited = with_hook(
            |at, temp| {
                if at == ReplaceStep::ModeSet && named(temp, "mode-ignored.txt") {
                    // As a mount that accepts the change and keeps the old mode.
                    std::fs::set_permissions(temp, std::fs::Permissions::from_mode(0o600))?;
                }
                Ok(())
            },
            || sb.tool_edit("mode-ignored.txt", &edit("one", "two")),
        );
        edited.unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(
            inode(&path),
            before,
            "replaced by a file with the wrong mode"
        );
        assert_eq!(meta.mode() & 0o777, 0o644);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
        assert!(leftovers(work.path()).is_empty());
    }

    #[test]
    fn a_leftover_newer_than_this_replace_by_the_file_systems_clock_stays() {
        let work = tempdir();
        std::fs::write(work.path().join("skewed.txt"), "one\n").unwrap();
        let leftover = work.path().join(leftover("skewed.txt", "0123456789ab"));
        std::fs::write(&leftover, "partial").unwrap();
        let now = std::time::SystemTime::now();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&leftover)
            .unwrap()
            .set_modified(now - Duration::from_secs(20 * 60))
            .unwrap();
        let sb = sandbox(work.path());
        let written = with_hook(
            move |at, temp| {
                if at == ReplaceStep::Written && named(temp, ".skewed.txt.") {
                    // A file server whose clock is an hour behind ours.
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(temp)?
                        .set_modified(now - Duration::from_secs(60 * 60))?;
                }
                Ok(())
            },
            || sb.tool_write("skewed.txt", "two\n"),
        );
        written.unwrap();
        assert!(
            leftover.exists(),
            "a file newer than this replace was removed"
        );
    }

    #[test]
    fn a_folder_that_cannot_be_listed_still_has_its_files_written() {
        // Isolated, the path is opened as given: a folder with search but no read permission
        // lets the file be opened, not the folder.
        let work = tempdir();
        let dir = work.path().join("unlisted");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("f.txt");
        std::fs::write(&path, "one a\n").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        let sb = sandbox(work.path()).with_isolated(true);
        let written = sb.tool_write(path.to_str().unwrap(), "two a\n");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        written.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two a\n");
    }

    #[test]
    fn a_write_only_file_can_be_written() {
        let work = tempdir();
        let path = work.path().join("write-only.txt");
        std::fs::write(&path, "one\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).unwrap();
        let sb = sandbox(work.path());
        let written = sb.tool_write("write-only.txt", "two\n");
        let mode = std::fs::metadata(&path).unwrap().mode() & 0o777;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        written.unwrap_or_else(|e| panic!("{e} (root: {})", is_root()));
        assert_eq!(mode, 0o200);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
    }
}

/// A new file that takes a file's place is given the permissions asked for, and never those of
/// the file that is there now, which may be wider.
#[cfg(unix)]
#[test]
fn a_carried_file_is_never_more_open_than_asked() {
    use ish_caps::file_tools::{Carried, Given};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir();
    let (old, new) = (dir.path().join("old"), dir.path().join("carried-new"));
    std::fs::write(&old, "old").unwrap();
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o666)).unwrap();
    let carried = Carried::of(&std::fs::File::open(&old).unwrap()).unwrap();
    let file = std::fs::File::create(&new).unwrap();
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (saw, watched) = (seen.clone(), new.clone());
    let given = with_hook(
        move |_, path| {
            if path == watched {
                let mode = std::fs::metadata(path)?.permissions().mode() & 0o7777;
                saw.lock().unwrap().push(mode);
            }
            Ok(())
        },
        || carried.give(&file, &new, 0o640),
    );
    assert_eq!(given, Given::All);
    // before the mode is set, and after
    assert_eq!(*seen.lock().unwrap(), [0o600, 0o640]);
}

/// Two sessions change one file: a change never takes away what another wrote.
#[test]
fn two_sessions_that_edit_one_file_lose_neither_edit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two-sessions.txt");
    std::fs::write(&path, "one\ntwo\n").unwrap();
    let first = sandbox(dir.path());
    let other_dir = dir.path().to_path_buf();
    let other = Arc::new(parking_lot::Mutex::new(None));
    let slot = other.clone();
    let started = std::sync::atomic::AtomicBool::new(false);
    with_hook(
        move |step, temp| {
            let ours = temp.to_string_lossy().contains("two-sessions.txt");
            // Once: the other edit comes through here too.
            if step != ReplaceStep::Rename || !ours || started.swap(true, Ordering::SeqCst) {
                return Ok(());
            }
            let dir = other_dir.clone();
            let thread = std::thread::spawn(move || {
                sandbox(&dir).tool_edit("two-sessions.txt", &edit("two", "TWO"))
            });
            // Long enough for the other edit to finish, when nothing holds it back.
            let end = std::time::Instant::now() + Duration::from_secs(2);
            while !thread.is_finished() && std::time::Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            *slot.lock() = Some(thread);
            Ok(())
        },
        || {
            first
                .tool_edit("two-sessions.txt", &edit("one", "ONE"))
                .unwrap();
            // Not joined while the lock is held: the hook takes it.
            let thread = other.lock().take().unwrap();
            thread.join().unwrap().unwrap();
        },
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "ONE\nTWO\n");
}

/// What no lock holds back (an editor, a command) is found before the file is replaced.
#[test]
fn an_edit_of_a_file_that_changed_since_it_was_read_is_a_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("changed-meanwhile.txt");
    std::fs::write(&path, "one\ntwo\n").unwrap();
    let sb = sandbox(dir.path());
    let changed = path.clone();
    let error = with_hook(
        move |step, temp| {
            if step == ReplaceStep::Rename && temp.to_string_lossy().contains("changed-meanwhile") {
                std::fs::write(&changed, "one\ntwo\nthree\n")?;
            }
            Ok(())
        },
        || sb.tool_edit("changed-meanwhile.txt", &edit("one", "ONE")),
    )
    .unwrap_err();
    assert!(error.contains("changed while"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\nthree\n");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// The same change found before the write: the edit is a conflict and nothing is written.
#[test]
fn a_target_swapped_before_an_in_place_write_begins_is_a_conflict() {
    let work = tempdir();
    let path = work.path().join("too-early.txt");
    std::fs::write(&path, "one a\n").unwrap();
    let sb = sandbox(work.path());
    let target = path.clone();
    let error = with_hook(
        move |at, file| {
            if at == ReplaceStep::Create && named(file, "too-early.txt") {
                std::fs::rename(&target, target.with_file_name("too-early-old.txt")).unwrap();
                std::fs::write(&target, "one other\n").unwrap();
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        },
        || sb.tool_edit("too-early.txt", &edit("one", "two")),
    )
    .unwrap_err();
    assert!(error.contains("changed while"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one other\n");
    assert_eq!(
        std::fs::read_to_string(work.path().join("too-early-old.txt")).unwrap(),
        "one a\n"
    );
}

/// The permission check and the file tools resolve a spelling the same way: what a rule denies is not
/// opened, listed or found under any spelling of it.
#[cfg(unix)]
mod judged_as_opened {
    use super::*;
    use ish_data_plane::permissions::{split_glob, PermissionRule, PermissionsManager};
    use std::os::unix::fs::symlink;

    fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for folder in ["a/secret", "a/b", "public"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        std::fs::write(root.join("a/secret/key"), "NEEDLE").unwrap();
        std::fs::write(root.join("public/key"), "NEEDLE").unwrap();
        for (link, target) in [
            ("link", "a/b"),
            ("alias", "a/secret"),
            ("pub", "public"),
            ("up", "."),
            ("file", "a/secret/key"),
            // A link whose own text holds `link/..`.
            ("back", "link/.."),
        ] {
            symlink(target, root.join(link)).unwrap();
        }
        // A folder that holds only links: to a denied file and folder, and out of the workspace.
        std::fs::create_dir(root.join("links")).unwrap();
        for (link, target) in [
            ("links/file", "../a/secret/key"),
            ("links/folder", "../a/secret"),
            ("links/outside", "/etc/hosts"),
        ] {
            symlink(target, root.join(link)).unwrap();
        }
        (dir, root)
    }

    fn rules(root: &Path) -> PermissionsManager {
        let rule = PermissionRule {
            paths: vec!["a/secret/**".into()],
            operations: vec!["read".into()],
            mode: "deny".into(),
        };
        PermissionsManager::new(vec![rule], "allow")
            .with_root_dir(Some(root.to_string_lossy().into_owned()))
    }

    fn spellings(root: &Path) -> Vec<String> {
        let prefixes = [
            "",
            "./",
            "a/",
            "link/",
            "link/../",
            "alias/",
            "alias/../",
            "pub/../",
            "up/",
            "back/",
            "a/b/../",
            "link/../../",
        ];
        let targets = [
            "secret/key",
            "a/secret/key",
            "public/key",
            "key",
            "../secret/key",
            "file",
            "alias/key",
            "link/../secret/key",
        ];
        let mut all = Vec::new();
        for first in prefixes {
            for second in prefixes {
                for target in targets {
                    let relative = format!("{first}{second}{target}");
                    all.push(format!("{}/{relative}", root.display()));
                    all.push(relative);
                }
            }
        }
        all
    }

    #[test]
    fn every_spelling_the_read_tool_opens_is_judged_as_that_file() {
        let (_dir, root) = workspace();
        let (sandbox, rules) = (LocalSandbox::new(root.to_str().unwrap()), rules(&root));
        let mut secrets = 0;
        for spelling in spellings(&root) {
            // The tool's own resolving; one it refuses opens nothing.
            let Ok(opened) = sandbox.tool_path(&spelling) else {
                continue;
            };
            if opened.is_file() && opened.starts_with(root.join("a/secret")) {
                secrets += 1;
                assert!(!rules.explain("read", &spelling).allowed, "{spelling}");
            }
        }
        assert!(secrets > 100, "{secrets}");
        assert!(rules.explain("read", "public/key").allowed);
        assert!(rules.explain("read", "pub/key").allowed);
    }

    #[test]
    fn every_folder_a_search_opens_is_judged_as_that_folder() {
        let (_dir, root) = workspace();
        let (sandbox, rules) = (LocalSandbox::new(root.to_str().unwrap()), rules(&root));
        let absolute = root.to_string_lossy().into_owned();
        let bases = [
            ".", "a", "links", "link", "link/..", "alias", "back", "up/a", &absolute,
        ];
        let patterns = [
            "*",
            "**/*",
            "secret/*",
            "/secret/*",
            "//a//secret/*",
            "./a/secret/*",
            "/a/secret/key",
            "a/*/key",
            "link/*",
            "alias/*",
            "back/secret/*",
            "link/../secret/*",
            "pub/*",
        ];
        // Whether a line of a search's answer is about the denied file.
        let secret = |line: &str| {
            let name = line.split(':').next().unwrap_or(line);
            root.join(name)
                .canonicalize()
                .is_ok_and(|real| real.starts_with(root.join("a/secret/key")))
        };
        let mut found = 0;
        for base in bases {
            for pattern in patterns {
                let Ok(listed) = sandbox.glob(pattern, base) else {
                    continue;
                };
                // A link's name may be listed: listing it reads nothing.
                if listed
                    .lines()
                    .any(|line| !root.join(line).is_symlink() && secret(line))
                {
                    found += 1;
                    let judged = split_glob(pattern).judged(base);
                    let decision = rules.explain_tool("glob", &judged);
                    assert!(!decision.allowed, "glob {pattern} in {base}: {judged}");
                }
            }
            if let Ok(matches) = sandbox.grep("NEEDLE", base, true) {
                if matches.lines().any(secret) {
                    found += 1;
                    assert!(!rules.explain_tool("grep", base).allowed, "grep {base}");
                }
            }
            if let Ok(listing) = sandbox.ls(base) {
                if listing.lines().any(|name| {
                    let line = format!("{base}/{name}");
                    !root.join(&line).is_symlink() && secret(&line)
                }) {
                    found += 1;
                    assert!(!rules.explain_tool("ls", base).allowed, "ls {base}");
                }
            }
        }
        assert!(found > 20, "{found}");
        // The check allows a search of the links' folder, so the search must not read what they lead to.
        assert!(rules.explain_tool("grep", "links").allowed);
        for pattern_or_path in ["links", "links/"] {
            let matches = sandbox.grep("NEEDLE", pattern_or_path, true).unwrap();
            assert!(!matches.contains("links/"), "{matches}");
        }
        assert!(!sandbox.grep(".", ".", true).unwrap().contains("links/"));
        // A link the caller names is judged as the file it leads to.
        assert!(!rules.explain("read", "links/file").allowed);
    }
}
