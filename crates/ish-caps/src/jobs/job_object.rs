//! Windows: Job Objects, for whatever ends a process together with all that it started.
//!
//! Compiled into ish and, as a module of `supervisor/main.rs`, into the job supervisor: `std` only.

use std::ffi::c_void;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::PathBuf;

const BASIC_PROCESS_ID_LIST: i32 = 3;
const EXTENDED_LIMIT_INFORMATION: i32 = 9;
const LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
const ERROR_MORE_DATA: i32 = 234;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

#[link(name = "kernel32")]
extern "system" {
    pub fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> RawHandle;
    pub fn SetInformationJobObject(job: RawHandle, class: i32, info: *mut c_void, len: u32) -> i32;
    pub fn AssignProcessToJobObject(job: RawHandle, process: RawHandle) -> i32;
    pub fn TerminateJobObject(job: RawHandle, code: u32) -> i32;
    fn QueryInformationJobObject(
        job: RawHandle,
        class: i32,
        info: *mut c_void,
        len: u32,
        ret: *mut u32,
    ) -> i32;
    fn IsProcessInJob(process: RawHandle, job: RawHandle, result: *mut i32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
    fn QueryFullProcessImageNameW(
        process: RawHandle,
        flags: u32,
        name: *mut u16,
        len: *mut u32,
    ) -> i32;
}

/// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
#[repr(C)]
#[derive(Default)]
pub struct ExtendedLimits {
    pub per_process_user_time: i64,
    pub per_job_user_time: i64,
    pub limit_flags: u32,
    pub min_working_set: usize,
    pub max_working_set: usize,
    pub active_process_limit: u32,
    pub affinity: usize,
    pub priority_class: u32,
    pub scheduling_class: u32,
    pub io: [u64; 6],
    pub process_memory: usize,
    pub job_memory: usize,
    pub peak_process_memory: usize,
    pub peak_job_memory: usize,
}

/// Sets `limits` on `job`; whether Windows took them (its last error says why not).
pub fn set_limits(job: RawHandle, limits: &mut ExtendedLimits) -> bool {
    // SAFETY: the buffer is as long as said, and only read.
    unsafe {
        SetInformationJobObject(
            job,
            EXTENDED_LIMIT_INFORMATION,
            (limits as *mut ExtendedLimits).cast(),
            std::mem::size_of::<ExtendedLimits>() as u32,
        ) != 0
    }
}

/// The ids of all processes that run in `job`: the list, at first for `capacity` of them (one or more), grows
/// until it holds them. `None` when they cannot be read. A process may exit, and its id go to one outside the job, before the id
/// is used: see [`in_job`].
pub fn pids(job: RawHandle, mut capacity: usize) -> Option<Vec<u32>> {
    // `JOBOBJECT_BASIC_PROCESS_ID_LIST`: how many the job has and how many are listed (two u32), then one
    // ULONG_PTR for each.
    const HEAD: usize = 8 / std::mem::size_of::<usize>();
    loop {
        let mut list = vec![0usize; HEAD + capacity];
        // SAFETY: the buffer is as long as said.
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                BASIC_PROCESS_ID_LIST,
                list.as_mut_ptr().cast(),
                std::mem::size_of_val(list.as_slice()) as u32,
                std::ptr::null_mut(),
            )
        };
        // Any other failure is not mended by a longer list.
        if ok == 0 && std::io::Error::last_os_error().raw_os_error() != Some(ERROR_MORE_DATA) {
            return None;
        }
        // SAFETY: the list begins with its two counts and is aligned for more than them.
        let [assigned, listed] = unsafe { *list.as_ptr().cast::<[u32; 2]>() };
        if ok != 0 {
            let listed = (listed as usize).min(capacity);
            return Some(list[HEAD..][..listed].iter().map(|id| *id as u32).collect());
        }
        capacity = (assigned as usize + 64).max(capacity * 2);
    }
}

/// [`pids`], none when they cannot be read: whoever asks ends the job all the same, only without holding a shell
/// for it or waiting for it to be empty.
pub fn members(job: RawHandle) -> Vec<u32> {
    pids(job, 1024).unwrap_or_default()
}

/// Whether the process behind the handle `process` is in `job`.
pub fn in_job(process: RawHandle, job: RawHandle) -> bool {
    let mut result = 0;
    // SAFETY: writes the answer to `result` only.
    unsafe { IsProcessInJob(process, job, &mut result) != 0 && result != 0 }
}

/// A Job Object that ends every process in it when it is dropped, or when the process that has it ends.
pub struct Job(OwnedHandle);

impl Job {
    pub fn new() -> Option<Self> {
        // SAFETY: makes a job without a name; its handle is owned from here on.
        let job = unsafe {
            let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if handle.is_null() {
                return None;
            }
            Self(OwnedHandle::from_raw_handle(handle))
        };
        let mut limits = ExtendedLimits {
            limit_flags: LIMIT_KILL_ON_JOB_CLOSE,
            ..Default::default()
        };
        set_limits(job.0.as_raw_handle(), &mut limits).then_some(job)
    }

    /// Puts a process in the job; those it starts afterwards join it too, those it has started already do not.
    pub fn assign(&self, process: RawHandle) -> bool {
        // SAFETY: a handle that is not a process's is refused.
        unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process) != 0 }
    }

    pub fn terminate(&self) {
        // SAFETY: the handle is owned by this value.
        unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
    }

    pub fn is_empty(&self) -> bool {
        members(self.0.as_raw_handle()).is_empty()
    }

    /// The program files of the job's processes, of those that can be looked at.
    pub fn images(&self) -> Vec<PathBuf> {
        let mut name = vec![0; 32 * 1024]; // the longest path there is
        members(self.0.as_raw_handle())
            .into_iter()
            .filter_map(|pid| self.image(pid, &mut name))
            .collect()
    }

    /// The program file of the process `pid`, when that is (still) in the job; `name` is room for it.
    fn image(&self, pid: u32, name: &mut [u16]) -> Option<PathBuf> {
        // SAFETY: the handle is owned from here on.
        let process = unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            OwnedHandle::from_raw_handle(handle)
        };
        if !in_job(process.as_raw_handle(), self.0.as_raw_handle()) {
            return None;
        }
        let mut len = name.len() as u32;
        // SAFETY: `len` is the room in `name`, then what was written without the closing NUL.
        let ok = unsafe {
            QueryFullProcessImageNameW(process.as_raw_handle(), 0, name.as_mut_ptr(), &mut len)
        };
        (ok != 0).then(|| std::ffi::OsString::from_wide(&name[..len as usize]).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// What Windows says of a job, without a shell or a time limit in play.
    #[test]
    fn a_job_names_its_processes_and_their_programs() {
        let job = Job::new().expect("a job");
        assert!(job.is_empty());
        let mut child = Command::new("cmd.exe")
            .args(["/d", "/c", "pause"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        assert!(job.assign(child.as_raw_handle()));
        assert!(members(job.0.as_raw_handle()).contains(&child.id()));
        let images = job.images();
        let is_cmd = |image: &PathBuf| {
            image.is_file() && image.file_name().unwrap().eq_ignore_ascii_case("cmd.exe")
        };
        assert!(images.iter().any(is_cmd), "{images:?}");
        // As when an id of the list has gone to a process outside the job.
        assert_eq!(job.image(std::process::id(), &mut [0; 1024]), None);
        // Closes its input, which ends it; a console host of its own may take a moment longer.
        child.wait().unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !job.is_empty() {
            assert!(std::time::Instant::now() < end, "{:?}", job.images());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
