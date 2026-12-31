//! Confining one process, between fork and exec: the part the job supervisor and the library share.
//!
//! The supervisor compiles this file as a module of its own (`supervisor/main.rs`), so it uses nothing but the
//! standard library and raw system calls. [`Policy`] says what the process may do; on Linux [`Prepared`] is made
//! from it before the fork and applied after it with system calls alone (no allocation, no locks), and on macOS
//! [`command`] puts `sandbox-exec` in front of the program. Any step that fails fails the start of the process:
//! nothing here carries on with less than the policy asks for.

use std::ffi::OsString;
use std::path::PathBuf;

/// What a confined process may do. The paths are absolute with every link resolved; the module that plans a
/// policy (`confine/mod.rs`) sees to that.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// Folders (or files) the process may change. None lies in another.
    pub write: Vec<PathBuf>,
    /// Paths whose contents the process may not read.
    pub hide: Vec<PathBuf>,
    /// Paths in a hidden folder whose contents the process may read all the same.
    pub show: Vec<PathBuf>,
    /// Paths in a `write` folder the process may read but not change (needs `mounts` on Linux).
    pub protect: Vec<PathBuf>,
    /// Whether the process may use the network.
    pub network: bool,
    /// Linux, with `mounts`: a folder in a `write` one that the process finds at `/dev/shm`, the shared one being
    /// every program's.
    pub shared_memory: Option<PathBuf>,
    /// Linux: also give the process a view of the file system that is read-only outside `write`, in a mount
    /// namespace of its own.
    pub mounts: bool,
    /// Linux, with `mounts`: give the process pseudo-terminals of its own, in a `/dev/pts` no one else has.
    pub terminals: bool,
    /// Linux: use no more than this version of Landlock's interface (0: whatever the kernel has).
    pub max_abi: u32,
    /// macOS: the Seatbelt profile that says all of the above.
    pub seatbelt: String,
}

impl Policy {
    /// The policy as arguments of the job supervisor; [`Policy::argument`] reads them back.
    pub fn arguments(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "--confine-abi".into(),
            self.max_abi.to_string().into(),
            "--confine-network".into(),
            u8::from(self.network).to_string().into(),
            "--confine-mounts".into(),
            u8::from(self.mounts).to_string().into(),
            "--confine-terminals".into(),
            u8::from(self.terminals).to_string().into(),
        ];
        for (flag, paths) in [
            ("--confine-write", &self.write),
            ("--confine-hide", &self.hide),
            ("--confine-show", &self.show),
            ("--confine-protect", &self.protect),
        ] {
            for path in paths {
                args.push(flag.into());
                args.push(path.clone().into_os_string());
            }
        }
        if let Some(folder) = &self.shared_memory {
            args.push("--confine-shared-memory".into());
            args.push(folder.clone().into_os_string());
        }
        if !self.seatbelt.is_empty() {
            args.push("--confine-seatbelt".into());
            args.push(self.seatbelt.clone().into());
        }
        args
    }

    /// Takes one argument of [`Policy::arguments`]; an error for a flag or value that is not one.
    pub fn argument(&mut self, flag: &str, value: OsString) -> Result<(), String> {
        let bad = || format!("bad {flag}");
        let text = |value: &OsString| value.to_str().map(str::to_owned).ok_or_else(bad);
        let switch = |value: &OsString| match value.to_str() {
            Some("0") => Ok(false),
            Some("1") => Ok(true),
            _ => Err(bad()),
        };
        match flag {
            "--confine-abi" => self.max_abi = text(&value)?.parse().map_err(|_| bad())?,
            "--confine-network" => self.network = switch(&value)?,
            "--confine-mounts" => self.mounts = switch(&value)?,
            "--confine-terminals" => self.terminals = switch(&value)?,
            "--confine-write" => self.write.push(value.into()),
            "--confine-hide" => self.hide.push(value.into()),
            "--confine-show" => self.show.push(value.into()),
            "--confine-protect" => self.protect.push(value.into()),
            "--confine-shared-memory" => self.shared_memory = Some(value.into()),
            "--confine-seatbelt" => self.seatbelt = text(&value)?,
            _ => return Err(format!("unknown flag {flag}")),
        }
        Ok(())
    }
}

/// macOS: Apple's tool that applies a Seatbelt profile to itself and then executes a program in its place (the
/// process keeps its id). Always this path, never one looked up in `PATH`.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// The step of leaving the user's terminal, which the callers of [`Prepared::apply`] take before it: a process in a
/// session of its own has no controlling terminal, and `/dev/tty` opens none.
pub const OWN_SESSION: u8 = 7;

/// What a step was doing, `None` for one of the system's own.
fn shared_step(step: u8) -> Option<&'static str> {
    match step {
        1 => Some("could not confine the command: closing inherited descriptors"),
        OWN_SESSION => Some("could not confine the command: leaving the user's terminal"),
        _ => None,
    }
}

/// The program and arguments that run `argv` under `policy`: on macOS with [`SANDBOX_EXEC`] in front, elsewhere
/// as they are (Linux confines the forked process itself).
pub fn command(policy: Option<&Policy>, argv: &[OsString]) -> Vec<OsString> {
    let mut command: Vec<OsString> = Vec::new();
    if let Some(policy) = policy.filter(|_| cfg!(target_os = "macos")) {
        command.push(SANDBOX_EXEC.into());
        command.push("-p".into());
        command.push(policy.seatbelt.clone().into());
    }
    command.extend(argv.iter().cloned());
    command
}

#[cfg(all(
    test,
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(super) use linux::name;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[allow(unused_imports)] // the supervisor leaves the probing to the library
pub use linux::{landlock_abi, Prepared, OLDEST_ABI};
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
#[allow(unused_imports)] // the supervisor for Windows confines nothing
pub use other::Prepared;

/// Systems whose processes are not confined between fork and exec: macOS, whose profile [`command`] applies,
/// and the ones with nothing to confine a process with, where making ready fails.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod other {
    use super::Policy;
    use std::path::Path;

    pub struct Prepared;

    impl Prepared {
        pub fn new(policy: &Policy, _cwd: Option<&Path>) -> Result<Self, String> {
            if cfg!(target_os = "macos") && !policy.seatbelt.is_empty() {
                Ok(Prepared)
            } else {
                Err("commands cannot be confined on this system".into())
            }
        }

        /// The profile is `sandbox-exec`'s to apply; here only the descriptors are seen to.
        ///
        /// # Safety
        /// For a process with one thread, between fork and exec. System calls only.
        pub unsafe fn apply(&self) -> Result<(), (u8, i32)> {
            #[cfg(target_os = "macos")]
            close_on_exec().map_err(|errno| (1, errno))?;
            Ok(())
        }

        pub fn step(step: u8) -> &'static str {
            super::shared_step(step).unwrap_or("could not confine the command")
        }
    }

    /// Marks every descriptor from 3 up to be closed by the exec: one the host left open (a JVM does) would reach
    /// past the profile. The list comes from the system, so none above a lowered limit is missed.
    #[cfg(target_os = "macos")]
    unsafe fn close_on_exec() -> Result<(), i32> {
        use std::os::raw::{c_int, c_void};
        extern "C" {
            fn getpid() -> c_int;
            fn proc_pidinfo(
                pid: c_int,
                flavor: c_int,
                arg: u64,
                buffer: *mut u8,
                size: c_int,
            ) -> c_int;
            fn mmap(
                at: *mut c_void,
                length: usize,
                protection: c_int,
                flags: c_int,
                fd: c_int,
                offset: i64,
            ) -> *mut c_void;
            fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
        }
        #[repr(C)]
        struct Descriptor {
            fd: i32,
            kind: u32,
        }
        const LIST_FDS: c_int = 1; // PROC_PIDLISTFDS
        const EBADF: i32 = 9;
        let errno = || std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        // The room the whole table needs; no other thread opens more.
        let size = proc_pidinfo(getpid(), LIST_FDS, 0, std::ptr::null_mut(), 0);
        if size <= 0 {
            return Err(errno());
        }
        // PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON. Memory without the allocator, which another thread of
        // the parent may have held; the exec frees it.
        let list = mmap(std::ptr::null_mut(), size as usize, 3, 0x1002, -1, 0);
        if list as isize == -1 {
            return Err(errno());
        }
        let filled = proc_pidinfo(getpid(), LIST_FDS, 0, list.cast(), size);
        if filled <= 0 {
            return Err(errno());
        }
        for n in 0..filled as usize / std::mem::size_of::<Descriptor>() {
            let fd = (*list.cast::<Descriptor>().add(n)).fd;
            // F_SETFD, FD_CLOEXEC
            if fd > 2 && fcntl(fd, 2, 1 as c_int) == -1 && errno() != EBADF {
                return Err(errno());
            }
        }
        Ok(())
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux {
    use super::Policy;
    use std::ffi::CString;
    use std::fs::{self, File};
    use std::io::{Error, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::raw::c_long;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
    }

    /// The numbers of the system calls this module makes or filters.
    #[cfg(target_arch = "x86_64")]
    #[rustfmt::skip]
    mod nr {
        pub const WRITE: u32 = 1;      pub const OPEN: u32 = 2;         pub const CLOSE: u32 = 3;
        pub const SHMAT: u32 = 30;     pub const SHMCTL: u32 = 31;      pub const SHMDT: u32 = 67;
        pub const SEMOP: u32 = 65;     pub const SEMCTL: u32 = 66;      pub const SEMTIMEDOP: u32 = 220;
        pub const MSGSND: u32 = 69;    pub const MSGRCV: u32 = 70;      pub const MSGCTL: u32 = 71;
        pub const MQ_UNLINK: u32 = 241;
        pub const SHMGET: u32 = 29;    pub const SOCKET: u32 = 41;      pub const SOCKETPAIR: u32 = 53;
        pub const CLONE: u32 = 56;     pub const SEMGET: u32 = 64;      pub const MSGGET: u32 = 68;
        pub const TRUNCATE: u32 = 76;  pub const CHDIR: u32 = 80;
        pub const GETEUID: u32 = 107;  pub const GETEGID: u32 = 108;    pub const CAPGET: u32 = 125;
        pub const CAPSET: u32 = 126;   pub const PIVOT_ROOT: u32 = 155; pub const PRCTL: u32 = 157;
        pub const MOUNT: u32 = 165;    pub const UMOUNT2: u32 = 166;    pub const MQ_OPEN: u32 = 240;
        pub const ADD_KEY: u32 = 248;  pub const REQUEST_KEY: u32 = 249; pub const KEYCTL: u32 = 250;
        pub const OPENAT: u32 = 257;   pub const UNSHARE: u32 = 272;    pub const PRLIMIT64: u32 = 302;
        pub const SETNS: u32 = 308;    pub const SECCOMP: u32 = 317;
        /// `AUDIT_ARCH_X86_64`.
        pub const ARCH: u32 = 0xC000_003E;
    }
    #[cfg(target_arch = "aarch64")]
    #[rustfmt::skip]
    mod nr {
        pub const UMOUNT2: u32 = 39;   pub const MOUNT: u32 = 40;       pub const PIVOT_ROOT: u32 = 41;
        pub const TRUNCATE: u32 = 45;  pub const CHDIR: u32 = 49;       pub const OPENAT: u32 = 56;
        pub const CLOSE: u32 = 57;     pub const WRITE: u32 = 64;       pub const CAPGET: u32 = 90;
        pub const CAPSET: u32 = 91;    pub const UNSHARE: u32 = 97;     pub const PRCTL: u32 = 167;
        pub const GETEUID: u32 = 175;  pub const GETEGID: u32 = 177;    pub const MQ_OPEN: u32 = 180;
        pub const MQ_UNLINK: u32 = 181;  pub const MSGCTL: u32 = 187;  pub const MSGRCV: u32 = 188;
        pub const MSGSND: u32 = 189;   pub const SEMCTL: u32 = 191;     pub const SEMTIMEDOP: u32 = 192;
        pub const SEMOP: u32 = 193;    pub const SHMCTL: u32 = 195;     pub const SHMAT: u32 = 196;
        pub const SHMDT: u32 = 197;
        pub const MSGGET: u32 = 186;   pub const SEMGET: u32 = 190;     pub const SHMGET: u32 = 194;
        pub const SOCKET: u32 = 198;   pub const SOCKETPAIR: u32 = 199; pub const ADD_KEY: u32 = 217;
        pub const REQUEST_KEY: u32 = 218; pub const KEYCTL: u32 = 219;  pub const CLONE: u32 = 220;
        pub const PRLIMIT64: u32 = 261; pub const SETNS: u32 = 268;     pub const SECCOMP: u32 = 277;
        /// `AUDIT_ARCH_AARCH64`.
        pub const ARCH: u32 = 0xC000_00B7;
    }
    // The same on every architecture.
    const IO_URING_SETUP: u32 = 425;
    const IO_URING_REGISTER: u32 = 427;
    const OPEN_TREE: u32 = 428;
    const MOVE_MOUNT: u32 = 429;
    const FSPICK: u32 = 433;
    const CLONE3: u32 = 435;
    const CLOSE_RANGE: u32 = 436;
    const OPENAT2: u32 = 437;
    const MOUNT_SETATTR: u32 = 442;
    const LANDLOCK_CREATE_RULESET: u32 = 444;
    const LANDLOCK_ADD_RULE: u32 = 445;
    const LANDLOCK_RESTRICT_SELF: u32 = 446;
    const OPEN_TREE_ATTR: u32 = 467;

    // Landlock's file rights, and the version of its interface that has them.
    const EXECUTE: u64 = 1;
    const WRITE_FILE: u64 = 1 << 1;
    const READ_FILE: u64 = 1 << 2;
    const READ_DIR: u64 = 1 << 3;
    const MAKE_CHAR: u64 = 1 << 6;
    const MAKE_BLOCK: u64 = 1 << 11;
    const VERSION_1: u64 = (1 << 13) - 1;
    const REFER: u64 = 1 << 13; // 2
    const TRUNCATE: u64 = 1 << 14; // 3
    const IOCTL_DEV: u64 = 1 << 15; // 5
    /// The rights that mean something for a path that is not a folder; a rule for one may name no others.
    const FILE_RIGHTS: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE | IOCTL_DEV;

    /// The device files every program expects to use. A terminal is not among them: another terminal of the
    /// user's would be one too, and no rule tells it from one the command made. With a `/dev/pts` of its own the
    /// command has those in it (`Prepared::allow_terminals`), else none (`openpty` fails).
    const DEVICES: [&str; 6] = [
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
        "/dev/tty",
    ];

    /// The capabilities a confined root keeps, by number: over the files and users of its own system
    /// (`CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `FSETID`, `KILL`, `SETGID`, `SETUID`, `NET_BIND_SERVICE`). The
    /// others reach what Landlock does not control: kernel modules, raw memory and disks, other processes.
    const KEPT_CAPABILITIES: u64 = 0x4FB;

    const CLONE_NEWNS: u32 = 0x2_0000;
    const CLONE_NEWUSER: u32 = 0x1000_0000;
    /// Every `CLONE_NEW…` flag `clone` takes (`NEWTIME`, `unshare`'s alone, is 0x80).
    const NEW_NAMESPACES: u32 = 0x7E02_0000;

    /// The oldest version of Landlock's interface that will do. The first (Linux 5.13 to 5.18) refuses every rename
    /// and hard link from one folder to another, also in the workspace, and has no way to allow it.
    pub const OLDEST_ABI: u32 = 2;

    const EPERM: i32 = 1;
    const EINVAL: i32 = 22;
    const ENOSYS: i32 = 38;

    /// The version of the Landlock interface the running kernel offers; 0 when it has none (older than 5.13, version 1,
    /// built or started without it, or hidden by a container's system call filter).
    pub fn landlock_abi() -> u32 {
        // SAFETY: with a null attribute and the flag 1 (`LANDLOCK_CREATE_RULESET_VERSION`) nothing is made.
        let version = unsafe { sys(LANDLOCK_CREATE_RULESET, [0, 0, 1, 0, 0]) };
        u32::try_from(version).unwrap_or(0)
    }

    /// # Safety
    /// As the system call `number` with these arguments.
    unsafe fn sys(number: u32, a: [usize; 5]) -> i64 {
        #[allow(clippy::useless_conversion)] // `c_long` is 64 bits on both architectures
        i64::from(syscall(c_long::from(number), a[0], a[1], a[2], a[3], a[4]))
    }

    fn errno() -> i32 {
        Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    /// One path of the read-only view, as the calls after the fork need it.
    struct Mounted {
        path: CString,
        folder: bool,
    }

    fn mounted(path: &Path) -> Result<Mounted, String> {
        Ok(Mounted {
            path: CString::new(path.as_os_str().as_bytes())
                .map_err(|_| format!("{}: a path with a zero byte", path.display()))?,
            folder: path.is_dir(),
        })
    }

    struct View {
        /// Put a user namespace around the mount namespace, which a user without `CAP_SYS_ADMIN` needs.
        user_namespace: bool,
        uid_map: Vec<u8>,
        gid_map: Vec<u8>,
        write: Vec<Mounted>,
        /// The folder to put at `/dev/shm`, and that path.
        shared_memory: Option<[Mounted; 2]>,
        /// The folders between a writable one and a path in it that must stay as it is.
        pinned: Vec<Mounted>,
        /// Mount a `/dev/pts` of the process's own.
        terminals: bool,
        hide: Vec<Mounted>,
        protect: Vec<Mounted>,
        cwd: Option<CString>,
    }

    /// A policy made ready: everything that allocates or reads folders is done.
    pub struct Prepared {
        rules: OwnedFd,
        filter: Vec<[u8; 8]>,
        view: Option<View>,
        kept_capabilities: u64,
        /// The rights a terminal gets.
        terminal_rights: u64,
    }

    impl Prepared {
        /// `cwd` is the working directory the process is in when [`Prepared::apply`] is called.
        pub fn new(policy: &Policy, cwd: Option<&Path>) -> Result<Self, String> {
            let kernel = landlock_abi();
            let abi = match policy.max_abi {
                0 => kernel,
                most => kernel.min(most),
            };
            if abi < OLDEST_ABI {
                return Err(format!(
                    "Landlock version {abi}: commands are confined with Linux 5.19 (version {OLDEST_ABI}) or later"
                ));
            }
            // SAFETY: neither call can fail or touches memory.
            let (uid, gid) = unsafe {
                (
                    sys(nr::GETEUID, [0; 5]) as u32,
                    sys(nr::GETEGID, [0; 5]) as u32,
                )
            };
            let view = if policy.mounts {
                let list = |paths: &[PathBuf]| {
                    paths
                        .iter()
                        .map(|p| mounted(p))
                        .collect::<Result<Vec<_>, _>>()
                };
                let inside =
                    |path: &PathBuf| policy.write.iter().any(|root| path.starts_with(root));
                // Outside the writable folders Landlock keeps a hidden path from being read.
                let hidden: Vec<PathBuf> = policy
                    .hide
                    .iter()
                    .filter(|p| inside(p) && p.exists())
                    .cloned()
                    .collect();
                let protected: Vec<PathBuf> = policy
                    .protect
                    .iter()
                    .filter(|p| inside(p) && p.exists())
                    .cloned()
                    .collect();
                let mut pinned: Vec<PathBuf> = hidden
                    .iter()
                    .chain(&protected)
                    .flat_map(|path| path.ancestors().skip(1))
                    .map(Path::to_path_buf)
                    .filter(|above| inside(above) && !policy.write.contains(above))
                    .collect();
                // A folder sorts before what lies in it.
                pinned.sort();
                pinned.dedup();
                Some(View {
                    user_namespace: uid != 0,
                    uid_map: format!("{uid} {uid} 1").into_bytes(),
                    gid_map: format!("{gid} {gid} 1").into_bytes(),
                    write: list(&policy.write)?,
                    shared_memory: match shared_memory(policy, cwd) {
                        Some((folder, at)) => Some([mounted(folder)?, mounted(&at)?]),
                        None => None,
                    },
                    pinned: list(&pinned)?,
                    terminals: policy.terminals,
                    hide: list(&hidden)?,
                    protect: list(&protected)?,
                    cwd: match cwd {
                        Some(cwd) => Some(mounted(cwd)?.path),
                        None => None,
                    },
                })
            } else {
                None
            };
            let own_namespace = view.as_ref().is_some_and(|v| v.user_namespace);
            Ok(Prepared {
                rules: rules(policy, abi)?,
                terminal_rights: device_rights(abi),
                filter: filter(policy.network, abi),
                view,
                // In a user namespace the process was given every capability over what is in it: none is needed.
                kept_capabilities: if own_namespace { 0 } else { KEPT_CAPABILITIES },
            })
        }

        /// Confines the calling process, for good and with everything it starts. The error is the step that
        /// failed (see [`Prepared::step`]) and its `errno`; the process must then exit.
        ///
        /// # Safety
        /// For a process with one thread, between fork and exec. System calls only.
        pub unsafe fn apply(&self) -> Result<(), (u8, i32)> {
            let check = |step: u8, result: i64| {
                if result < 0 {
                    Err((step, errno()))
                } else {
                    Ok(result)
                }
            };
            // A descriptor of the parent's reaches past every rule below: none survives the exec.
            // 4: `CLOSE_RANGE_CLOEXEC`.
            check(1, sys(CLOSE_RANGE, [3, u32::MAX as usize, 4, 0, 0]))?;
            if let Some(view) = &self.view {
                view.enter()?;
            }
            // 38: `PR_SET_NO_NEW_PRIVS`. A setuid program gives nothing more, and Landlock and seccomp ask for it.
            check(3, sys(nr::PRCTL, [38, 1, 0, 0, 0]))?;
            self.drop_capabilities()?;
            let rules = self.rules.as_raw_fd() as usize;
            if self.view.as_ref().is_some_and(|view| view.terminals) {
                self.allow_terminals()?;
            }
            check(5, sys(LANDLOCK_RESTRICT_SELF, [rules, 0, 0, 0, 0]))?;
            let program = Program {
                length: self.filter.len() as u16,
                filter: self.filter.as_ptr(),
            };
            // 1: `SECCOMP_SET_MODE_FILTER`.
            check(
                6,
                sys(nr::SECCOMP, [1, 0, &raw const program as usize, 0, 0]),
            )?;
            Ok(())
        }

        /// What the step of an [`Prepared::apply`] error was doing.
        pub fn step(step: u8) -> &'static str {
            if let Some(text) = super::shared_step(step) {
                return text;
            }
            match step {
                2 => {
                    "could not confine the command (`--sandbox off` runs commands without): making its read-only view of the file system"
                }
                3 => "could not confine the command: giving up new privileges",
                4 => "could not confine the command: dropping capabilities",
                5 => "could not confine the command: applying the file rules",
                _ => "could not confine the command: applying the system call filter",
            }
        }

        /// Adds the terminals of the view just entered to the file rules: before it there were others in that place.
        unsafe fn allow_terminals(&self) -> Result<(), (u8, i32)> {
            // O_PATH | O_CLOEXEC
            const FLAGS: usize = 0x20_0000 | 0x8_0000;
            for path in [c"/dev/pts", c"/dev/ptmx"] {
                let fd = sys(nr::OPENAT, [HERE, path.as_ptr() as usize, FLAGS, 0, 0]);
                if fd < 0 {
                    return Err((5, errno()));
                }
                let rule = Rule {
                    rights: self.terminal_rights,
                    parent: fd as i32,
                };
                let set = self.rules.as_raw_fd() as usize;
                if sys(LANDLOCK_ADD_RULE, [set, 1, &raw const rule as usize, 0, 0]) < 0 {
                    return Err((5, errno()));
                }
                sys(nr::CLOSE, [fd as usize, 0, 0, 0, 0]);
            }
            Ok(())
        }

        unsafe fn drop_capabilities(&self) -> Result<(), (u8, i32)> {
            for capability in 0..64usize {
                if self.kept_capabilities >> capability & 1 == 0 {
                    // 24: `PR_CAPBSET_DROP`. Refused to a user without `CAP_SETPCAP`, who has no capability to
                    // lose; with no new privileges an exec cannot bring one back.
                    sys(nr::PRCTL, [24, capability, 0, 0, 0]);
                }
            }
            // 47, 4: `PR_CAP_AMBIENT_CLEAR_ALL`.
            sys(nr::PRCTL, [47, 4, 0, 0, 0]);
            let header = [0x2008_0522u32, 0]; // version 3, this process
            let mut sets = [0u32; 6]; // effective, permitted, inheritable: the low halves, then the high ones
            if sys(
                nr::CAPGET,
                [&raw const header as usize, &raw mut sets as usize, 0, 0, 0],
            ) < 0
            {
                return Err((4, errno()));
            }
            for (half, set) in sets.iter_mut().enumerate() {
                *set &= (self.kept_capabilities >> (32 * (half / 3))) as u32;
            }
            if sys(
                nr::CAPSET,
                [
                    &raw const header as usize,
                    &raw const sets as usize,
                    0,
                    0,
                    0,
                ],
            ) < 0
            {
                return Err((4, errno()));
            }
            Ok(())
        }
    }

    const HERE: usize = -100i64 as usize; // AT_FDCWD

    /// `struct landlock_path_beneath_attr`.
    #[repr(C, packed)]
    struct Rule {
        rights: u64,
        parent: i32,
    }

    impl View {
        /// A mount namespace whose every mount is read-only but the writable folders.
        unsafe fn enter(&self) -> Result<(), (u8, i32)> {
            const RECURSIVE: usize = 0x8000;
            const EMPTY_PATH: usize = 0x1000;
            const CLONE_TREE: usize = 1 | 0x8_0000; // OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC
            let check = |result: i64| {
                if result < 0 {
                    Err((2u8, errno()))
                } else {
                    Ok(result as usize)
                }
            };
            let read_only = [1u64, 0, 0, 0]; // struct mount_attr: set MOUNT_ATTR_RDONLY
            let read_only = &raw const read_only as usize;
            let set_read_only = |fd: usize, path: &std::ffi::CStr, flags: usize| {
                sys(
                    MOUNT_SETATTR,
                    [fd, path.as_ptr() as usize, flags, read_only, 32],
                )
            };
            let copy = |path: &CString, flags: usize| {
                sys(
                    OPEN_TREE,
                    [HERE, path.as_ptr() as usize, CLONE_TREE | flags, 0, 0],
                )
            };
            let place = |tree: usize, path: &CString| {
                // 4: MOVE_MOUNT_F_EMPTY_PATH
                sys(
                    MOVE_MOUNT,
                    [tree, c"".as_ptr() as usize, HERE, path.as_ptr() as usize, 4],
                )
            };

            let mut flags = CLONE_NEWNS;
            if self.user_namespace {
                flags |= CLONE_NEWUSER;
            }
            check(sys(nr::UNSHARE, [flags as usize, 0, 0, 0, 0]))?;
            if self.user_namespace {
                // The user and group stay who they are; a user may map no others.
                for (file, text) in [
                    (c"/proc/self/setgroups", &b"deny"[..]),
                    (c"/proc/self/uid_map", &self.uid_map),
                    (c"/proc/self/gid_map", &self.gid_map),
                ] {
                    let fd = check(sys(nr::OPENAT, [HERE, file.as_ptr() as usize, 1, 0, 0]))?;
                    let wrote = sys(nr::WRITE, [fd, text.as_ptr() as usize, text.len(), 0, 0]);
                    check(wrote)?;
                    sys(nr::CLOSE, [fd, 0, 0, 0, 0]);
                }
            }
            // MS_REC | MS_PRIVATE: nothing mounted outside later appears here (it would be writable).
            let root = c"/".as_ptr() as usize;
            check(sys(nr::MOUNT, [0, root, 0, 0x4000 | 0x4_0000, 0]))?;
            // Copies of the writable folders are taken before everything turns read-only, and laid over them
            // after. Copies of the protected ones, laid over those, are read-only again.
            let mut writable = [0usize; MAX_WRITABLE];
            for (tree, folder) in writable.iter_mut().zip(&self.write) {
                *tree = check(copy(&folder.path, RECURSIVE))?;
            }
            let memory = match &self.shared_memory {
                Some([folder, at]) => Some((check(copy(&folder.path, RECURSIVE))?, &at.path)),
                None => None,
            };
            check(set_read_only(HERE, c"/", RECURSIVE))?;
            if let Some((tree, at)) = memory {
                check(place(tree, at))?;
            }
            for (tree, folder) in writable.iter().zip(&self.write) {
                check(place(*tree, &folder.path))?;
            }
            if self.terminals {
                let kind = c"devpts".as_ptr() as usize;
                let at = c"/dev/pts".as_ptr() as usize;
                let options = c"newinstance,ptmxmode=0666,mode=0620".as_ptr() as usize;
                // MS_NOSUID | MS_NOEXEC
                check(sys(nr::MOUNT, [kind, at, kind, 0xA, options]))?;
                let (own, usual) = (c"/dev/pts/ptmx".as_ptr(), c"/dev/ptmx".as_ptr());
                // MS_BIND
                check(sys(nr::MOUNT, [own as usize, usual as usize, 0, 0x1000, 0]))?;
            }
            // Mounts of their own, so that they cannot be renamed and others put in their place.
            for folder in &self.pinned {
                let tree = check(copy(&folder.path, RECURSIVE))?;
                check(place(tree, &folder.path))?;
            }
            for item in &self.protect {
                let tree = check(copy(&item.path, RECURSIVE))?;
                check(set_read_only(tree, c"", EMPTY_PATH | RECURSIVE))?;
                check(place(tree, &item.path))?;
            }
            for item in &self.hide {
                let at = item.path.as_ptr() as usize;
                if item.folder {
                    let kind = c"tmpfs".as_ptr() as usize;
                    // MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC
                    check(sys(
                        nr::MOUNT,
                        [kind, at, kind, 0xF, c"mode=0555".as_ptr() as usize],
                    ))?;
                } else {
                    // MS_BIND
                    check(sys(
                        nr::MOUNT,
                        [c"/dev/null".as_ptr() as usize, at, 0, 0x1000, 0],
                    ))?;
                }
            }
            // The working directory is still the one under the new mounts.
            if let Some(cwd) = &self.cwd {
                check(sys(nr::CHDIR, [cwd.as_ptr() as usize, 0, 0, 0, 0]))?;
            }
            Ok(())
        }
    }

    /// The policy's folder for `/dev/shm`, and that path without links. None where there is no such folder, or when
    /// it holds a writable one or the working directory, which would vanish under it.
    fn shared_memory<'a>(policy: &'a Policy, cwd: Option<&Path>) -> Option<(&'a Path, PathBuf)> {
        let folder = policy.shared_memory.as_deref().filter(|f| f.is_dir())?;
        let at = fs::canonicalize("/dev/shm").ok().filter(|at| at.is_dir())?;
        let mut used = policy.write.iter().map(PathBuf::as_path).chain(cwd);
        (!used.any(|path| path.starts_with(&at))).then_some((folder, at))
    }

    /// The most writable folders of one policy (their copies are held in an array after the fork).
    pub const MAX_WRITABLE: usize = 64;

    #[repr(C)]
    struct Program {
        length: u16,
        filter: *const [u8; 8],
    }

    // ── the file rules ───────────────────────────────────────────────────

    /// The file rights version `abi` of the interface knows.
    fn known_rights(abi: u32) -> u64 {
        let mut all = VERSION_1;
        for (since, right) in [(2, REFER), (3, TRUNCATE), (5, IOCTL_DEV)] {
            if abi >= since {
                all |= right;
            }
        }
        all
    }

    fn device_rights(abi: u32) -> u64 {
        (READ_FILE | WRITE_FILE | TRUNCATE | IOCTL_DEV) & known_rights(abi)
    }

    fn rules(policy: &Policy, abi: u32) -> Result<OwnedFd, String> {
        if policy.write.len() > MAX_WRITABLE {
            return Err(format!("more than {MAX_WRITABLE} writable folders"));
        }
        let all = known_rights(abi);
        // Rights over files; TCP bind and connect (all of them refused: no rule allows a port); signals and
        // abstract sockets to processes outside.
        let handled = [all, if policy.network { 0 } else { 0b11 }, 0b11];
        let size = match abi {
            0..=3 => 8,
            4..=5 => 16,
            _ => 24,
        };
        // SAFETY: `handled` holds at least `size` bytes.
        let fd = unsafe {
            sys(
                LANDLOCK_CREATE_RULESET,
                [handled.as_ptr() as usize, size, 0, 0, 0],
            )
        };
        if fd < 0 {
            return Err(format!("Landlock: {}", Error::last_os_error()));
        }
        // SAFETY: a descriptor just made, owned by no one else.
        let set = unsafe { OwnedFd::from_raw_fd(fd as i32) };

        // Read: names and programs everywhere, contents everywhere but the hidden paths. Landlock has no rule
        // that takes away, so what lies beside a hidden path is allowed one by one.
        allow(&set, Path::new("/"), (READ_DIR | EXECUTE) & all, true)?;
        let mut hidden = policy.hide.clone();
        // Device files are read by name below: a disk or the kernel's memory would hold the hidden paths too.
        hidden.push("/dev".into());
        let mut open = Vec::new();
        beside(Path::new("/"), &hidden, &mut open);
        for path in open.iter().chain(&policy.show) {
            allow(&set, path, READ_FILE, false)?;
        }
        for device in DEVICES {
            let device = fs::canonicalize(device).unwrap_or_else(|_| device.into());
            allow(&set, &device, device_rights(abi), false)?;
        }
        // Everything but making device files. (The folder at `/dev/shm` is not reached through the one it lies in.)
        for path in policy.write.iter().chain(&policy.shared_memory) {
            allow(&set, path, all & !(MAKE_CHAR | MAKE_BLOCK), true)?;
        }
        Ok(set)
    }

    /// The entries that hold everything in `folder` but the `hidden` paths. A link is left out (what it names
    /// is found where it lies), and so is what cannot be listed (nothing in it can be read then either).
    /// One rule for each entry is the price of hiding a path, since allowing the folder would allow that path
    /// too. A rule is for the file, not its name: one renamed over an entry, or made there later, cannot be read
    /// by the commands that already run.
    fn beside(folder: &Path, hidden: &[PathBuf], out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(folder) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_symlink()) || hidden.contains(&path) {
                continue;
            }
            if hidden.iter().any(|h| h.starts_with(&path)) {
                beside(&path, hidden, out);
            } else {
                out.push(path);
            }
        }
    }

    /// The file at `path`, or the link there, named without being opened (`O_PATH`): opening it would wait for the
    /// other end of a named pipe and needs the right to read. Not through `OpenOptions::custom_flags`: that drops
    /// the bits of `O_ACCMODE`, and in musl `O_PATH` is one of them.
    pub(crate) fn name(path: &Path) -> std::io::Result<File> {
        // O_PATH | O_CLOEXEC
        const FLAGS: usize = 0x20_0000 | 0x8_0000;
        #[cfg(target_arch = "x86_64")]
        const O_NOFOLLOW: usize = 0x2_0000;
        #[cfg(target_arch = "aarch64")]
        const O_NOFOLLOW: usize = 0x8000;
        let text = CString::new(path.as_os_str().as_bytes())?;
        let at = text.as_ptr() as usize;
        // SAFETY: `text` is a NUL-terminated string that outlives the call; the descriptor is new and this file's.
        unsafe {
            let fd = sys(nr::OPENAT, [HERE, at, FLAGS | O_NOFOLLOW, 0, 0]);
            if fd < 0 {
                return Err(Error::last_os_error());
            }
            Ok(File::from_raw_fd(fd as i32))
        }
    }

    /// Allows `rights` in `path`. One that is gone by now is skipped unless it is `required`: that allows less.
    fn allow(set: &OwnedFd, path: &Path, rights: u64, required: bool) -> Result<(), String> {
        let failed = |e: Error| format!("Landlock: {}: {e}", path.display());
        let file = match name(path) {
            Ok(file) => file,
            Err(_) if !required => return Ok(()),
            Err(e) => return Err(failed(e)),
        };
        let kind = file.metadata().map_err(failed)?;
        if kind.mode() & 0o170_000 == 0o120_000 {
            // Turned into a link since it was resolved.
            let e = Error::new(ErrorKind::InvalidInput, "it is a link");
            return if required { Err(failed(e)) } else { Ok(()) };
        }
        let rule = Rule {
            rights: if kind.is_dir() {
                rights
            } else {
                rights & FILE_RIGHTS
            },
            parent: file.as_raw_fd(),
        };
        // SAFETY: 1 is `LANDLOCK_RULE_PATH_BENEATH`, whose attribute `rule` is.
        let added = unsafe {
            let set = set.as_raw_fd() as usize;
            sys(LANDLOCK_ADD_RULE, [set, 1, &raw const rule as usize, 0, 0])
        };
        // Files of the kernel's own (a mounted namespace, `nsfs`) take no rule: they stay out of reach.
        if added < 0 && (required || !matches!(errno(), EINVAL | 77)) {
            return Err(failed(Error::last_os_error()));
        }
        Ok(())
    }

    // ── the system call filter ───────────────────────────────────────────

    const LOAD: u16 = 0x20;
    const EQUAL: u16 = 0x15;
    #[cfg(target_arch = "x86_64")]
    const AT_LEAST: u16 = 0x35;
    const ANY_BIT: u16 = 0x45;
    const AND: u16 = 0x54;
    const RETURN: u16 = 0x06;
    const ALLOW: u32 = 0x7FFF_0000;
    const KILL_PROCESS: u32 = 0x8000_0000;

    const fn refuse(errno: i32) -> u32 {
        0x0005_0000 | errno as u32
    }

    fn step(code: u16, yes: u8, no: u8, k: u32) -> [u8; 8] {
        let ([a, b], [c, d, e, f]) = (code.to_ne_bytes(), k.to_ne_bytes());
        [a, b, yes, no, c, d, e, f]
    }

    /// Loads the low half of argument `n` (both architectures are little-endian).
    fn argument(n: u32) -> [u8; 8] {
        step(LOAD, 0, 0, 16 + 8 * n)
    }

    /// What Landlock leaves open (all of it, or in the versions before `abi`).
    pub(super) fn filter(network: bool, abi: u32) -> Vec<[u8; 8]> {
        let mut out = vec![
            step(LOAD, 0, 0, 4), // the architecture
            step(EQUAL, 1, 0, nr::ARCH),
            // Another one's system calls (a 32-bit program's) have other numbers.
            step(RETURN, 0, 0, KILL_PROCESS),
            step(LOAD, 0, 0, 0), // the number
        ];
        #[cfg(target_arch = "x86_64")]
        out.extend([
            step(AT_LEAST, 0, 1, 0x4000_0000), // the x32 numbers
            step(RETURN, 0, 0, refuse(ENOSYS)),
        ]);
        // The body of a call ends in a return on every way through: the number is still loaded after it.
        let mut on = |number: u32, body: &[[u8; 8]]| {
            out.push(step(EQUAL, 0, body.len() as u8, number));
            out.extend_from_slice(body);
        };
        let no = [step(RETURN, 0, 0, refuse(EPERM))];
        let unknown = [step(RETURN, 0, 0, refuse(ENOSYS))];

        // Sockets. A Unix socket is a door to processes that are not confined (a container daemon, the user's
        // service manager, the keyring, ish's own supervisor), whatever the network setting. Landlock before
        // version 9 lets a process connect to any it finds.
        if network {
            on(
                nr::SOCKET,
                &[
                    argument(0),
                    step(EQUAL, 5, 0, 16), // AF_NETLINK
                    step(EQUAL, 1, 0, 2),  // AF_INET
                    step(EQUAL, 0, 6, 10), // AF_INET6
                    argument(1),
                    step(AND, 0, 0, 0xF),
                    step(EQUAL, 3, 2, 3), // SOCK_RAW
                    argument(2),
                    step(EQUAL, 0, 1, 0), // NETLINK_ROUTE: the machine's addresses
                    step(RETURN, 0, 0, ALLOW),
                    step(RETURN, 0, 0, refuse(EPERM)),
                ],
            );
        } else {
            on(nr::SOCKET, &no);
        }
        // Two sockets connected to each other stay so, unless they are datagram ones, which can send to any
        // other by its path (`SOCK_RAW` is one too).
        on(
            nr::SOCKETPAIR,
            &[
                argument(0),
                step(EQUAL, 0, 5, 1), // AF_UNIX
                argument(1),
                step(AND, 0, 0, 0xF),
                step(EQUAL, 1, 0, 1), // SOCK_STREAM
                step(EQUAL, 0, 1, 5), // SOCK_SEQPACKET
                step(RETURN, 0, 0, ALLOW),
                step(RETURN, 0, 0, refuse(EPERM)),
            ],
        );
        // An io_uring makes sockets without these calls.
        for number in IO_URING_SETUP..=IO_URING_REGISTER {
            on(number, &unknown);
        }

        // Other doors: the user's keys, and memory, semaphores and queues shared with other processes, to
        // make them and to use those there are: a System V one needs only its number.
        for number in [
            nr::ADD_KEY,
            nr::REQUEST_KEY,
            nr::KEYCTL,
            nr::SHMGET,
            nr::SHMAT,
            nr::SHMCTL,
            nr::SHMDT,
            nr::SEMGET,
            nr::SEMOP,
            nr::SEMTIMEDOP,
            nr::SEMCTL,
            nr::MSGGET,
            nr::MSGSND,
            nr::MSGRCV,
            nr::MSGCTL,
            nr::MQ_OPEN,
            nr::MQ_UNLINK,
        ] {
            on(number, &no);
        }
        // Limits of another process (a CPU limit ends it); its own are fine, and so is looking.
        on(
            nr::PRLIMIT64,
            &[
                argument(0),
                step(EQUAL, 4, 0, 0),
                argument(2),
                step(EQUAL, 0, 3, 0),
                step(LOAD, 0, 0, 16 + 8 * 2 + 4),
                step(EQUAL, 0, 1, 0),
                step(RETURN, 0, 0, ALLOW),
                step(RETURN, 0, 0, refuse(EPERM)),
            ],
        );

        // Namespaces and mounts: a new user namespace is root in it. `clone3` has its flags in memory, where
        // they cannot be looked at; without it the C libraries use `clone`.
        let new_namespace = |mask: u32| {
            [
                argument(0),
                step(ANY_BIT, 0, 1, mask),
                step(RETURN, 0, 0, refuse(EPERM)),
                step(RETURN, 0, 0, ALLOW),
            ]
        };
        on(nr::CLONE, &new_namespace(NEW_NAMESPACES));
        on(nr::UNSHARE, &new_namespace(NEW_NAMESPACES | 0x80));
        on(CLONE3, &unknown);
        for number in [
            nr::SETNS,
            nr::MOUNT,
            nr::UMOUNT2,
            nr::PIVOT_ROOT,
            MOUNT_SETATTR,
            OPEN_TREE_ATTR,
        ] {
            on(number, &no);
        }
        for number in OPEN_TREE..=FSPICK {
            on(number, &no);
        }

        // Landlock before version 3 does not see a file being emptied or cut without being opened for writing.
        if abi < 3 {
            on(nr::TRUNCATE, &no);
            let opening = |flags: u32| {
                [
                    argument(flags),
                    step(AND, 0, 0, 0x203),   // O_ACCMODE | O_TRUNC
                    step(EQUAL, 2, 0, 0x200), // O_RDONLY | O_TRUNC
                    step(EQUAL, 1, 0, 0x203), // the access mode 3 | O_TRUNC
                    step(RETURN, 0, 0, ALLOW),
                    step(RETURN, 0, 0, refuse(EPERM)),
                ]
            };
            #[cfg(target_arch = "x86_64")]
            on(nr::OPEN, &opening(1));
            on(nr::OPENAT, &opening(2));
            on(OPENAT2, &unknown); // its flags are in memory
        }
        out.push(step(RETURN, 0, 0, ALLOW));
        out
    }

    #[cfg(test)]
    mod filter_tests {
        use super::*;

        /// What the filter answers for system call `number` with all arguments 0, as the kernel reads the rules.
        fn answer(filter: &[[u8; 8]], number: u32) -> u32 {
            let (mut at, mut loaded) = (0, 0u32);
            loop {
                let [a, b, yes, no, c, d, e, f] = filter[at];
                let (code, k) = (u16::from_ne_bytes([a, b]), u32::from_ne_bytes([c, d, e, f]));
                at += 1;
                let jump = |taken: bool| usize::from(if taken { yes } else { no });
                match code {
                    LOAD => loaded = [number, nr::ARCH].get(k as usize / 4).copied().unwrap_or(0),
                    EQUAL => at += jump(loaded == k),
                    ANY_BIT => at += jump(loaded & k != 0),
                    AND => loaded &= k,
                    RETURN => return k,
                    #[cfg(target_arch = "x86_64")]
                    AT_LEAST => at += jump(loaded >= k),
                    other => panic!("unknown rule {other:#x}"),
                }
            }
        }

        /// The numbers of the kernel's headers: System V shared memory, semaphores and queues (making and
        /// using them), and POSIX queues.
        #[cfg(target_arch = "x86_64")]
        const SHARED: [u32; 14] = [29, 30, 31, 67, 64, 65, 66, 220, 68, 69, 70, 71, 240, 241];
        #[cfg(target_arch = "aarch64")]
        const SHARED: [u32; 14] = [
            194, 196, 195, 197, 190, 193, 191, 192, 186, 189, 188, 187, 180, 181,
        ];

        #[test]
        fn memory_and_queues_shared_with_other_processes_are_refused() {
            for (network, abi) in [(false, 1), (true, 6)] {
                let filter = filter(network, abi);
                for number in SHARED {
                    assert_eq!(answer(&filter, number), refuse(EPERM), "{number}");
                }
                // what every command calls is let through
                for number in [nr::WRITE, nr::CLOSE, nr::CHDIR, nr::GETEUID] {
                    assert_eq!(answer(&filter, number), ALLOW, "{number}");
                }
            }
        }
    }
}
