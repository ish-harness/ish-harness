//! Linux shows a process whose main thread has exited as a zombie (`Z`) until its last thread ends. The
//! library and the job supervisor (which includes this file as a module) both ask here whether it still runs.

/// The state of a thread of `pid` that still runs, other than the main one (`T` when stopped). `None` for a
/// real zombie.
pub(crate) fn state(pid: i32) -> Option<char> {
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    tasks.flatten().find_map(|task| {
        let tid: i32 = task.file_name().to_str()?.parse().ok()?;
        if tid == pid {
            return None;
        }
        let text = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")).ok()?;
        let after = &text[text.rfind(')')? + 1..];
        let state = after.split_whitespace().next()?.chars().next()?;
        (state != 'Z' && state != 'X').then_some(state)
    })
}
