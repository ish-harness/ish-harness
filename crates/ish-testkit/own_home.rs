//! A user's folder of its own for a test program. Without a store given, a session goes to
//! `<the user's data folder>/ish/sessions.db`, and the records of the containers go beside it: never the
//! folder of whoever runs the tests. A test program takes this file as a module, with `#[path]`.
//!
//! The variables are set before `main`, while the program has one thread; its child processes get them too.

use std::path::PathBuf;
use std::sync::OnceLock;

/// Set in the children of a test program, which use its folder.
const GIVEN: &str = "ISH_TEST_HOME";

/// The variables a model provider's key or endpoint is read from.
const PROVIDER_VARIABLES: &[&str] = &[
    "OPENAI_API_KEY",
    "AZURE_AI_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "TYPESAFE_API_KEY",
    "JEV_API_KEY",
    "OPENAI_BASE_URL",
    "AZURE_AI_ENDPOINT",
    "ANTHROPIC_BASE_URL",
    "GEMINI_BASE_URL",
];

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

/// Run before `main`. A test program that sets provider variables of its own calls this first, so that they
/// are not removed afterwards; a second call does nothing.
pub extern "C" fn take() {
    if std::env::var_os(GIVEN).is_some() {
        return;
    }
    // a key or endpoint of whoever runs the tests reaches no model provider
    for name in PROVIDER_VARIABLES {
        std::env::remove_var(name);
    }
    let since = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    let (process, now) = (std::process::id(), since.as_nanos());
    let home = std::env::temp_dir().join(format!("ish-test-home-{process}-{now}"));
    if let Err(error) = std::fs::create_dir(&home) {
        eprintln!("no home folder for the tests, {}: {error}", home.display());
        std::process::abort();
    }
    // the ones the data folder is found with (macOS, Windows, Linux), the one that names another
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
    // Windows finds a program's configuration and cache folders under USERPROFILE and only where they exist: a
    // tool a test runs (sccache, under a nested cargo) does not start without them.
    if cfg!(windows) {
        for folder in ["Roaming", "Local"] {
            if let Err(error) = std::fs::create_dir_all(home.join("AppData").join(folder)) {
                eprintln!(
                    "no AppData folder for the tests, {}: {error}",
                    home.display()
                );
                std::process::abort();
            }
        }
    }
    // where the job supervisor is extracted: not the data folder's place. Windows and macOS do not read
    // XDG_CACHE_HOME first: Windows has LOCALAPPDATA, and macOS has `HOME/Library/Caches`, apart already.
    for name in ["XDG_CACHE_HOME", "LOCALAPPDATA"] {
        std::env::set_var(name, home.join("cache"));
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
