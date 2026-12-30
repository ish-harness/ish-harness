//! Removes what a stopped process left in the folder this library was extracted to.
//!
//! Java and Go write their bundled copy of the library to `<base>/native/<abi>-<sha256>/<file>` through a file
//! `part-<digits>.tmp` beside it, which they rename into place; a process stopped in between leaves that file.
//! The loaded library removes those last written more than [`BEFORE_START`] before this machine started: the
//! process that wrote one ran before the start, so none still does. A later one is left alone, whether or not
//! anyone writes it.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, SystemTime};

/// Room for a clock that was set after the machine started.
const BEFORE_START: Duration = Duration::from_secs(24 * 60 * 60);

/// Once in a process; what cannot be told or removed stays.
pub(super) fn remove() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if let (Some(library), Some(started)) = (own_path(), started()) {
            remove_beside(&library, started);
        }
    });
}

/// Does nothing unless `library` lies where the loaders extract it.
fn remove_beside(library: &Path, started: SystemTime) {
    let Some(folder) = library.parent().filter(|folder| extracted_to(folder)) else {
        return;
    };
    let (Some(limit), Ok(meta)) = (
        started.checked_sub(BEFORE_START),
        fs::symlink_metadata(folder),
    ) else {
        return;
    };
    if !meta.is_dir() || !own(&meta) {
        return;
    }
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(part_name) {
            continue;
        }
        // Of the entry itself, never of what a link leads to.
        let old = fs::symlink_metadata(entry.path()).is_ok_and(|meta| {
            meta.is_file() && own(&meta) && meta.modified().is_ok_and(|at| at < limit)
        });
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// The names Go and Java give the file they write.
fn part_name(name: &str) -> bool {
    name.strip_prefix("part-")
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(digits)
}

/// Whether `folder` is `.../native/<major>.<minor>-<sha256>`.
fn extracted_to(folder: &Path) -> bool {
    let named = |path: &Path| path.file_name()?.to_str().map(str::to_string);
    let in_native = folder.parent().and_then(named).as_deref() == Some("native");
    in_native
        && named(folder).is_some_and(|name| {
            name.split_once('-').is_some_and(|(abi, sum)| {
                abi.split_once('.')
                    .is_some_and(|(major, minor)| digits(major) && digits(minor))
                    && sum.len() == 64
                    && sum.bytes().all(|byte| b"0123456789abcdef".contains(&byte))
            })
        })
}

/// Unix: the current user's, and nobody else writes it. (Windows: the loaders checked the folder's access list.)
#[cfg(unix)]
fn own(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid has no preconditions.
    meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o022 == 0
}

#[cfg(not(unix))]
fn own(_: &fs::Metadata) -> bool {
    true
}

/// The file this code was loaded from.
#[cfg(unix)]
fn own_path() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let here = remove as fn() as *const libc::c_void;
    // SAFETY: `Dl_info` is plain data that dladdr fills; its name lives as long as the library, which runs this.
    let name = unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(here, &mut info) == 0 || info.dli_fname.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(info.dli_fname)
    };
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()));
    path.is_absolute().then_some(path)
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleExW(
        flags: u32,
        address: *const u16,
        module: *mut *mut std::ffi::c_void,
    ) -> i32;
    fn GetModuleFileNameW(module: *mut std::ffi::c_void, name: *mut u16, size: u32) -> u32;
    fn GetTickCount64() -> u64;
}

/// The file this code was loaded from.
#[cfg(windows)]
fn own_path() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    // GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT
    const OF_ADDRESS: u32 = 0x4 | 0x2;
    let here = remove as fn() as *const u16;
    let mut name = vec![0u16; 32_768];
    // SAFETY: the address lies in this module, and `name` holds the size that is said.
    let length = unsafe {
        let mut module = std::ptr::null_mut();
        if GetModuleHandleExW(OF_ADDRESS, here, &mut module) == 0 {
            return None;
        }
        GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) as usize
    };
    (length > 0 && length < name.len())
        .then(|| PathBuf::from(std::ffi::OsString::from_wide(&name[..length])))
}

#[cfg(not(any(unix, windows)))]
fn own_path() -> Option<PathBuf> {
    None
}

/// When this machine started, by its present clock.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn started() -> Option<SystemTime> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let seconds = stat.lines().find_map(|line| line.strip_prefix("btime "))?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds.trim().parse().ok()?))
}

#[cfg(target_vendor = "apple")]
fn started() -> Option<SystemTime> {
    let mut at = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = std::mem::size_of::<libc::timeval>();
    // SAFETY: the name ends in NUL, and `at` holds the size that is said.
    let answered = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            std::ptr::addr_of_mut!(at).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    let seconds = u64::try_from(at.tv_sec).ok().filter(|_| answered == 0)?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

#[cfg(windows)]
fn started() -> Option<SystemTime> {
    // SAFETY: no preconditions.
    let up = Duration::from_millis(unsafe { GetTickCount64() });
    SystemTime::now().checked_sub(up)
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple"
)))]
fn started() -> Option<SystemTime> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the loaders' own temporary files of a run of the machine before this one go.
    #[test]
    fn only_old_part_files_of_an_extraction_folder_are_removed() {
        let base = tempfile::tempdir().unwrap();
        let started = SystemTime::now();
        let old = started - BEFORE_START - Duration::from_secs(60);
        let file = |path: &Path, at: SystemTime| {
            let made = fs::File::create(path).unwrap();
            made.set_modified(at).unwrap();
            // whatever the umask is, the file is one that only its user writes
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
            }
        };
        let folder = |name: &str| {
            let folder = base.path().join(name);
            fs::create_dir_all(&folder).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // also the folders between, which the umask may have left open to the group
                for part in folder.ancestors().take_while(|part| *part != base.path()) {
                    fs::set_permissions(part, fs::Permissions::from_mode(0o700)).unwrap();
                }
            }
            folder
        };
        let extraction = folder(&format!("native/0.2-{}", "a1".repeat(32)));
        let gone = extraction.join("part-123.tmp");
        file(&gone, old);
        let kept = [
            "libish_core.so",
            "part-.tmp",
            "part-1a.tmp",
            "part-1.tmp.keep",
            "xpart-1.tmp",
        ]
        .map(|name| extraction.join(name));
        kept.iter().for_each(|path| file(path, old));
        let written = extraction.join("part-7.tmp");
        file(&written, started - Duration::from_secs(60));
        let a_folder = extraction.join("part-8.tmp");
        fs::create_dir(&a_folder).unwrap();
        let outside = base.path().join("outside");
        file(&outside, old);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, extraction.join("part-9.tmp")).unwrap();
        let elsewhere = folder("native/other").join("part-1.tmp");
        file(&elsewhere, old);

        for library in [
            &extraction.join("libish_core.so"),
            &elsewhere.with_file_name("lib"),
        ] {
            remove_beside(library, started);
        }

        assert!(!gone.exists());
        for path in kept
            .iter()
            .chain([&written, &a_folder, &outside, &elsewhere])
        {
            assert!(path.exists(), "{}", path.display());
        }
        #[cfg(unix)]
        assert!(fs::symlink_metadata(extraction.join("part-9.tmp")).is_ok());
    }

    #[test]
    fn the_library_knows_its_file_and_when_the_machine_started() {
        let own = own_path().unwrap();
        let program = std::env::current_exe().unwrap();
        assert_eq!(
            fs::canonicalize(own).unwrap(),
            fs::canonicalize(program).unwrap()
        );
        let started = started().unwrap();
        assert!(started < SystemTime::now());
        assert!(started > SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    }
}
