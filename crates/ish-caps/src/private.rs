//! Owner-only output: the folders and files ish creates for stored tool output, shell output and
//! background logs.
//!
//! Unix: a folder ish creates gets mode 0700 and a file 0600, set when it is created (never changed
//! afterwards), whatever the umask. A folder that already exists (a caller's `with_output_dir`) keeps
//! its mode; the files inside still get 0600.
//!
//! Windows: a folder ish creates gives access to this user alone, and so does everything made in it
//! (files inherit the ACL of their folder). A folder that already exists keeps its ACL.
//!
//! A file opened here for writing is locked for as long as it is open, so that nobody masks a file that
//! is still written ([`crate::output_mask`]).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Create `dir` and its missing parents; only a missing last component is made owner-only. Refused in the
/// folder of a session that was deleted.
pub(crate) fn create_dir_all(dir: &Path) -> io::Result<()> {
    crate::output_gone::create(dir, || {
        #[cfg(windows)]
        return windows::create_dir_all(dir);
        #[cfg(not(windows))]
        ish_storage::private_fs::create_private_dir_all(dir)
    })
}

#[cfg(windows)]
pub(crate) use windows::user_profile;

/// Says that this process writes `file` until it is closed. Waits for a masking of it to end.
/// (Windows: a file open for writing says so by itself.)
fn written_here(file: File) -> File {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // A file system without locks: the file is then never masked in place.
        // SAFETY: the descriptor is open for as long as `file` lives.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) };
    }
    file
}

/// A file whose lock ends with this value, not with the last descriptor of it: a process another thread starts
/// holds a copy of every descriptor until it runs its program, and the lock would stay that long.
#[derive(Debug)]
pub(crate) struct Held(pub(crate) File);

impl std::ops::Deref for Held {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}

impl std::ops::DerefMut for Held {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: the descriptor is open for as long as `self.0` lives.
            unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

fn options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Create (or truncate) a file for writing, owner-only.
pub(crate) fn create_file(path: &Path) -> io::Result<File> {
    options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map(written_here)
}

/// Open a file for appending, creating it owner-only.
#[cfg_attr(not(unix), allow(dead_code))] // only the Unix log writers append
pub(crate) fn append_file(path: &Path) -> io::Result<File> {
    options()
        .create(true)
        .append(true)
        .open(path)
        .map(written_here)
}

/// Write `bytes` to a new or truncated owner-only file.
pub(crate) fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    io::Write::write_all(&mut *Held(create_file(path)?), bytes)
}

/// The absolute path `path` with the prefix that lets Windows take one longer than its old limit, which is
/// less for a folder than for a file.
#[cfg(any(windows, test))]
fn verbatim(path: Vec<u16>) -> Vec<u16> {
    const LIMIT: usize = 248;
    let units = |text: &str| -> Vec<u16> { text.encode_utf16().collect() };
    let device = [r"\\?\", r"\\.\"].map(units);
    if path.len() < LIMIT || device.iter().any(|prefix| path.starts_with(prefix)) {
        return path;
    }
    match path.strip_prefix(units(r"\\").as_slice()) {
        Some(share) => [&units(r"\\?\UNC\"), share].concat(),
        None => [units(r"\\?\"), path].concat(),
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::Path;

    type Handle = *mut c_void;

    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateDirectoryW(path: *const u16, attributes: *const SecurityAttributes) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    #[link(name = "userenv")]
    extern "system" {
        fn GetUserProfileDirectoryW(token: Handle, directory: *mut u16, size: *mut u32) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        fn GetTokenInformation(
            token: Handle,
            class: i32,
            information: *mut c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *const c_void, text: *mut *mut u16) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            length: *mut u32,
        ) -> i32;
    }

    fn done(result: i32) -> io::Result<()> {
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// The SID of the user this process runs as, as text.
    pub(crate) fn user_sid() -> io::Result<String> {
        const TOKEN_QUERY: u32 = 8;
        const TOKEN_USER: i32 = 1;
        // SAFETY: every pointer names memory of this function for the time of the call; what
        // Windows allocated is freed.
        unsafe {
            let mut token: Handle = std::ptr::null_mut();
            done(OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY,
                &mut token,
            ))?;
            let mut user = [0u64; 32];
            let mut needed = 0;
            let size = std::mem::size_of_val(&user) as u32;
            let read = GetTokenInformation(
                token,
                TOKEN_USER,
                user.as_mut_ptr().cast(),
                size,
                &mut needed,
            );
            let read = done(read);
            CloseHandle(token);
            read?;
            // TOKEN_USER begins with the pointer to the SID.
            let sid = *user.as_ptr().cast::<*const c_void>();
            let mut text: *mut u16 = std::ptr::null_mut();
            done(ConvertSidToStringSidW(sid, &mut text))?;
            let length = (0..).take_while(|at| *text.add(*at) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text.cast());
            Ok(sid)
        }
    }

    /// The profile folder of the user this process runs as, as the system has it: no variable of the
    /// environment, which processes of one user may be given differently, changes it.
    pub(crate) fn user_profile() -> io::Result<std::path::PathBuf> {
        const TOKEN_QUERY: u32 = 8;
        // SAFETY: every pointer names memory of this function for the time of the call, and
        // `size` says how much of it there is.
        unsafe {
            let mut token: Handle = std::ptr::null_mut();
            done(OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY,
                &mut token,
            ))?;
            let mut folder = vec![0u16; 32_768];
            let mut size = folder.len() as u32;
            let read = done(GetUserProfileDirectoryW(
                token,
                folder.as_mut_ptr(),
                &mut size,
            ));
            CloseHandle(token);
            read?;
            let length = folder.iter().position(|unit| *unit == 0).unwrap_or(0);
            Ok(std::ffi::OsString::from_wide(&folder[..length]).into())
        }
    }

    /// As on Unix: only a missing last component is made this user's alone.
    pub(super) fn create_dir_all(dir: &Path) -> io::Result<()> {
        if dir.is_dir() {
            return Ok(());
        }
        if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let wide = |text: &std::ffi::OsStr| -> Vec<u16> { text.encode_wide().chain([0]).collect() };
        // Protected: nothing is inherited from the folder above. Files and folders inside inherit it.
        let list = wide(format!("D:P(A;OICI;FA;;;{})", user_sid()?).as_ref());
        // Absolute and normal, as the standard library makes it for paths longer than 260 characters.
        let mut path = super::verbatim(
            std::path::absolute(dir)?
                .as_os_str()
                .encode_wide()
                .collect(),
        );
        path.push(0);
        // SAFETY: as above.
        unsafe {
            let mut descriptor: *mut c_void = std::ptr::null_mut();
            done(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                list.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut(),
            ))?;
            let attributes = SecurityAttributes {
                length: std::mem::size_of::<SecurityAttributes>() as u32,
                descriptor,
                inherit: 0,
            };
            let made = done(CreateDirectoryW(path.as_ptr(), &attributes));
            LocalFree(descriptor);
            match made {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {
                    Ok(())
                }
                made => made,
            }
        }
    }
}

/// The user this process acts as: the effective uid, which owns what it creates (`ish-<uid>` folders are
/// named after it and checked against it).
#[cfg(unix)]
pub(crate) fn own_uid() -> u32 {
    // SAFETY: neither call has preconditions or can fail.
    let ids = unsafe {
        Uids {
            real: libc::getuid(),
            effective: libc::geteuid(),
        }
    };
    ids.owner()
}

#[cfg(unix)]
struct Uids {
    #[cfg_attr(not(test), allow(dead_code))]
    real: u32,
    effective: u32,
}

#[cfg(unix)]
impl Uids {
    /// The owner of what the process creates.
    fn owner(&self) -> u32 {
        self.effective
    }
}

/// Make `dir` (a per-user folder under a shared temp folder) usable: create it owner-only when
/// missing, and refuse it when it is not a real folder owned by `uid` (a link, or a folder another
/// user made first) or when other users could write in it (they may have planted entries there). A
/// folder `uid` owns that others could only read or enter is tightened to 0700.
/// Windows and other non-Unix systems: the temp folder is already per-user; nothing is done.
#[cfg_attr(not(unix), allow(dead_code))] // per-user folders are a Unix concern
pub(crate) fn ensure_user_dir(dir: &Path, uid: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.file_type().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is not a folder", dir.display()),
            ));
        }
        if meta.uid() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} belongs to another user", dir.display()),
            ));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} could be written by other users; it is left alone",
                    dir.display()
                ),
            ));
        }
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = uid;
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "private_tests.rs"]
mod private_tests;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_missing_user_folder_is_made_0700_and_an_open_one_of_ours_is_tightened() {
        let temp = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(temp.path()).unwrap().uid();
        let fresh = temp.path().join("ish-fresh");
        ensure_user_dir(&fresh, uid).unwrap();
        assert_eq!(mode(&fresh), 0o700);
        let open = temp.path().join("ish-open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_user_dir(&open, uid).unwrap();
        assert_eq!(mode(&open), 0o700);
    }

    /// Others could have planted entries in a folder of ours they could write in: it is refused, not tightened.
    #[test]
    fn a_folder_of_ours_others_could_write_in_is_refused_and_left_alone() {
        let temp = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(temp.path()).unwrap().uid();
        for open in [0o777, 0o770, 0o722, 0o702] {
            let dir = temp.path().join(format!("ish-{open:o}"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(open)).unwrap();
            let error = ensure_user_dir(&dir, uid).unwrap_err();
            assert!(
                error.to_string().contains("written by other users"),
                "{error}"
            );
            assert_eq!(mode(&dir), open, "the folder is left as it was");
        }
    }

    #[test]
    fn a_folder_another_user_made_first_is_refused_and_left_alone() {
        let temp = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(temp.path()).unwrap().uid();
        let theirs = temp.path().join("ish-theirs");
        std::fs::create_dir(&theirs).unwrap();
        std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The folder is ours; asking as a different user makes it "someone else's".
        let error = ensure_user_dir(&theirs, uid + 1).unwrap_err();
        assert!(error.to_string().contains("another user"), "{error}");
        assert_eq!(
            mode(&theirs),
            0o755,
            "a folder that is not ours is not touched"
        );
    }

    #[test]
    fn the_owner_is_the_effective_uid() {
        let ids = Uids {
            real: 65534,
            effective: 4242,
        };
        assert_ne!(ids.owner(), ids.real);
        assert_eq!(ids.owner(), 4242);
        // What this process creates belongs to `own_uid`.
        let made = tempfile::tempdir().unwrap();
        assert_eq!(std::fs::metadata(made.path()).unwrap().uid(), own_uid());
    }

    /// The per-user folder is named after, created by and checked against the effective uid. Making the real
    /// and effective uids differ needs root, so the whole path is checked only when the tests run as root;
    /// `the_owner_is_the_effective_uid` checks the choice for everyone.
    #[test]
    fn the_per_user_folder_is_the_effective_users() {
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("not run: needs root");
            return;
        }
        const REAL: libc::uid_t = 65534;
        const EFFECTIVE: libc::uid_t = 4242;
        // A process of its own changes its ids: this test binary, told to run this test alone.
        const CHILD: &str = "ISH_TEST_PER_USER_TEMP";
        if let Some(temp) = std::env::var_os(CHILD) {
            assert_eq!(unsafe { libc::setgid(EFFECTIVE) }, 0);
            assert_eq!(unsafe { libc::setreuid(REAL, EFFECTIVE) }, 0);
            let root = crate::os_sandbox::per_user_root_in(Path::new(&temp), own_uid());
            assert_eq!(root.file_name(), Some(std::ffi::OsStr::new("ish-4242")));
            ensure_user_dir(&root, own_uid()).unwrap();
            let meta = std::fs::symlink_metadata(&root).unwrap();
            assert_eq!((meta.uid(), mode(&root)), (EFFECTIVE, 0o700));
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        // A shared temp folder, as /tmp is.
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o1777)).unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let name = format!("{module}::the_per_user_folder_is_the_effective_users");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--test-threads=1"])
            .env(CHILD, temp.path())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{}\n{said}", output.status);
        // The child ran this test, not nothing.
        assert!(said.contains("1 passed"), "{said}");
    }

    #[test]
    fn a_link_in_place_of_the_folder_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(temp.path()).unwrap().uid();
        let target = temp.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let link = temp.path().join("ish-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let error = ensure_user_dir(&link, uid).unwrap_err();
        assert!(error.to_string().contains("not a folder"), "{error}");
    }
}
