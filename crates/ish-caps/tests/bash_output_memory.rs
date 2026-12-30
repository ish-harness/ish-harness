//! A `bash` call's result is built from its output file without holding the file in memory: a command that
//! prints far more than the result shows costs the host the cap, not the output.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::LocalSandbox;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts the bytes allocated now and the most allocated at once since [`Counting::reset_peak`].
struct Counting;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = NOW.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) };
        NOW.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, layout, size) };
        if !q.is_null() {
            if size >= layout.size() {
                let now =
                    NOW.fetch_add(size - layout.size(), Ordering::Relaxed) + size - layout.size();
                PEAK.fetch_max(now, Ordering::Relaxed);
            } else {
                NOW.fetch_sub(layout.size() - size, Ordering::Relaxed);
            }
        }
        q
    }
}

impl Counting {
    fn reset_peak() -> usize {
        let now = NOW.load(Ordering::Relaxed);
        PEAK.store(now, Ordering::Relaxed);
        now
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// One test measures at a time: the count is the whole process's.
static MEASURING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_output_is_not_read_into_memory_to_build_the_result() {
    const PRINTED: usize = 32 << 20;
    let workspace = tempfile::tempdir().unwrap();
    let sandbox = LocalSandbox::new(workspace.path().to_str().unwrap());
    let _measuring = MEASURING.lock().await;
    let before = Counting::reset_peak();
    let (text, record) = sandbox
        .tool_bash_output(
            &format!("head -c {PRINTED} /dev/zero | tr '\\0' y"),
            Some(120.0),
            None,
        )
        .await
        .unwrap();
    let peak = PEAK.load(Ordering::Relaxed) - before;
    let _ = std::fs::remove_file(&record.raw_output_path);
    assert_eq!(record.raw_bytes, PRINTED as u64, "{text:.200}");
    assert!(record.truncated);
    assert_eq!(record.omitted_chars, PRINTED - 12_000);
    assert!(
        text.contains(&format!("[… {} characters omitted", PRINTED - 12_000)),
        "{text:.200}"
    );
    assert!(
        peak < 8 << 20,
        "building the result of {PRINTED} printed bytes took {peak} bytes of memory at once"
    );
}

/// The view of a stored output of hundreds of megabytes is built with a bounded amount of memory, and is the
/// text the whole-file cut gives: the first 4,000 and last 8,000 characters (after the `\r` rule, counted as
/// characters where multi-byte ones are at the cuts) around the count of what is left out.
#[test]
fn the_view_of_a_huge_output_file_takes_bounded_memory() {
    use ish_caps::output_cap::{cap_file, cap_view_with_reader, inline_view};
    use std::io::{Seek, SeekFrom, Write};
    const HOLE: u64 = 600 << 20;
    const SMALL_HOLE: u64 = 20_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("huge.out");
    let head = format!("{}\u{e9}\u{1f600}0%\r50%\rdone\r\n", "h".repeat(3_998));
    let tail = format!("\n1%\r2%\r\u{e9}{}\u{1f600}\n", "t".repeat(7_997));
    // The same output with a short middle, cut as a whole in memory: the huge file differs only in the count.
    let mut small = head.clone().into_bytes();
    small.resize(small.len() + SMALL_HOLE as usize, 0);
    small.extend_from_slice(tail.as_bytes());
    let small_view = inline_view(&small);
    let small_chars = small_view.chars().count();
    let expected = cap_view_with_reader(&small_view, &path, "read").replace(
        &format!("[\u{2026} {} characters omitted", small_chars - 12_000),
        &format!(
            "[\u{2026} {} characters omitted",
            small_chars - 12_000 + (HOLE - SMALL_HOLE) as usize
        ),
    );
    // A sparse file: the middle takes no disk space and reads as NUL characters.
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(head.as_bytes()).unwrap();
    file.seek(SeekFrom::Current(HOLE as i64)).unwrap();
    file.write_all(tail.as_bytes()).unwrap();
    drop(file);
    let size = (head.len() + tail.len()) as u64 + HOLE;
    assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
    let _measuring = MEASURING.blocking_lock();
    let before = Counting::reset_peak();
    let view = cap_file(&path, "read").unwrap();
    let peak = PEAK.load(Ordering::Relaxed) - before;
    assert_eq!(view.bytes, size, "every byte was read");
    assert_eq!(view.chars, small_chars + (HOLE - SMALL_HOLE) as usize);
    assert!(view.text == expected, "{:.300}", view.text);
    assert!(
        peak < 3 << 19,
        "the view of {size} bytes took {peak} bytes of memory at once"
    );
}
