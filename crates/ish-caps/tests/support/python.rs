//! Finds a Python 3 interpreter for the tests' scripted fake servers.

/// The first Python 3 among `python3`, `python` and `py -3` (Windows runners usually have only
/// the last two), as the command words that start it; `None` when there is none.
pub fn python() -> Option<Vec<String>> {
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

/// The interpreter for the cases of `suite`. Without one a case is skipped locally (a line starting
/// `SKIP <suite>:` says why) and fails in CI (the `CI` environment variable is set), where the
/// interpreter is part of the runner and a missing one must not pass unnoticed.
pub fn python_for(suite: &str) -> Option<Vec<String>> {
    let found = python();
    if found.is_none() {
        let reason =
            "no Python 3 interpreter (tried python3, python, py -3) to run the fake MCP server";
        if std::env::var_os("CI").is_some_and(|value| !value.is_empty()) {
            panic!("{suite}: {reason}; CI is set, so the case cannot be skipped");
        }
        println!("SKIP {suite}: {reason}");
    }
    found
}
