//! The Python 3 interpreter the MCP stub servers of the tests run under: the first of `python3`,
//! `python` and `py -3` that is Python 3.

/// The interpreter's words (program, then arguments), or none.
fn python() -> Option<Vec<String>> {
    static FOUND: std::sync::OnceLock<Option<Vec<String>>> = std::sync::OnceLock::new();
    FOUND
        .get_or_init(|| {
            [&["python3"][..], &["python"], &["py", "-3"]]
                .into_iter()
                .find(|words| {
                    std::process::Command::new(words[0])
                        .args(&words[1..])
                        .args(["-c", "import sys; print(sys.version_info[0])"])
                        .output()
                        .map(|out| {
                            out.status.success()
                                && String::from_utf8_lossy(&out.stdout).trim() == "3"
                        })
                        .unwrap_or(false)
                })
                .map(|words| words.iter().map(|w| w.to_string()).collect())
        })
        .clone()
}

/// The interpreter for the test `test`. Without one the test is skipped locally (a line starting
/// `SKIP <test>:` says why) and fails in CI (the `CI` environment variable is set), where the
/// interpreter is part of the runner and a missing one must not pass unnoticed.
pub(crate) fn python_for(test: &str) -> Option<Vec<String>> {
    let found = python();
    if found.is_none() {
        let reason = "no Python 3 interpreter (tried python3, python, py -3) to run the MCP stub";
        if std::env::var_os("CI").is_some_and(|value| !value.is_empty()) {
            panic!("{test}: {reason}; CI is set, so the test cannot be skipped");
        }
        println!("SKIP {test}: {reason}");
    }
    found
}
