//! A user's folder of its own for a test program. Without a store given, a session goes to
//! `<the user's data folder>/ish/sessions.db`, and the records of the containers go beside it: never the
//! folder of whoever runs the tests. A test program takes this file as a module, with `#[path]`.
//!
//! The variables are set before `main`, while the program has one thread; its child processes get them too.

use std::path::PathBuf;
use std::sync::OnceLock;

/// Set in the children of a test program, which use its folder.
const GIVEN: &str = "ISH_TEST_HOME";

#[used]
#[cfg_attr(target_vendor = "apple", link_section = "__DATA,__mod_init_func")]
#[cfg_attr(windows, link_section = ".CRT$XCU")]
#[cfg_attr(
    not(any(target_vendor = "apple", windows)),
    link_section = ".init_array"
)]
static BEFORE_MAIN: extern "C" fn() = take;

/// The folder, and the process that made it.
static MADE: OnceLock<(PathBuf, u32)> = OnceLock::new();

extern "C" {
    fn atexit(at_exit: extern "C" fn()) -> i32;
}

extern "C" fn take() {
    if std::env::var_os(GIVEN).is_some() {
        return;
    }
    let since = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    let (process, now) = (std::process::id(), since.as_nanos());
    let home = std::env::temp_dir().join(format!("ish-test-home-{process}-{now}"));
    if let Err(error) = std::fs::create_dir(&home) {
        eprintln!("no home folder for the tests, {}: {error}", home.display());
        std::process::abort();
    }
    // the ones the data folder is found with (macOS, Windows, Linux), and the one that names another
    let data = [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "XDG_DATA_HOME",
        "ISH_CONFIG_DIR",
    ];
    for name in data.into_iter().chain([GIVEN]) {
        std::env::set_var(name, &home);
    }
    let _ = MADE.set((home, process));
    unsafe { atexit(give_back) };
}

extern "C" fn give_back() {
    // not a forked child
    if let Some((home, _)) = MADE.get().filter(|made| made.1 == std::process::id()) {
        let _ = std::fs::remove_dir_all(home);
    }
}
