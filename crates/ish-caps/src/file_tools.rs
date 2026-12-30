//! The agent's file and shell tools on `LocalSandbox`: `bash`, paged `read`, multi-edit
//! `edit`, `write`, and the path policy they share. The 0.2.0 `read_file`, `write_file`,
//! `edit_file` and `execute` methods keep their behaviour and are not touched here.

use crate::os_sandbox::{LocalSandbox, ProcessLimits};
use crate::output_cap::{cap_view_with_reader, inline_view};
use crate::shell::{
    fallback_git_identity, find_shell, shell_environment, ShellCallRequest,
    DEFAULT_BASH_TIMEOUT_SECONDS, MAX_BASH_TIMEOUT_SECONDS,
};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Lines `read` returns per call at most.
pub const READ_MAX_LINES: usize = 2_000;
/// Bytes of file content `read` returns per call at most.
pub const READ_MAX_BYTES: usize = 51_200;
/// Characters of the changed-lines excerpt an `edit` result shows at most (whole result ≤ 800).
pub const EDIT_RESULT_MAX_CHARS: usize = 800;
/// Largest image file `read` loads and hands to the model: 20 MiB, the largest image the providers
/// accept in a request (a larger one would fail every later turn of the run).
pub const IMAGE_READ_MAX_BYTES: u64 = 20 * 1024 * 1024;
/// A `read` `byte_offset` up to this many bytes is checked to lie within line `offset` byte by byte.
const BYTE_OFFSET_CHECKED_BYTES: usize = 8 * 1024 * 1024;
/// Of a larger `byte_offset`, which is reached by seeking so that a page of a huge line reads only
/// that page, this much is checked at the start of the line and again just before the offset: a
/// shorter line is always noticed, and so is an offset into ordinary lines further on.
const BYTE_OFFSET_CHECKED_ENDS: usize = 256 * 1024;
/// Largest file `edit` changes: it holds the whole text (and a copy per edit) in memory. The plan
/// sets no figure; 64 MiB is generous for text (large generated or minified sources included).
pub const EDIT_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// The result of a file tool call stopped because its run was cancelled.
pub(crate) const CANCELLED_MESSAGE: &str =
    "cancelled: the run was cancelled before this call finished";

/// A flag a file tool call checks at safe points (between buffers it reads or writes, between files
/// of a search, before replacing a file) so a cancelled run does not wait for it. Each tool call
/// gets its own; setting it never leaves a half-written file.
#[derive(Clone, Debug, Default)]
pub struct Interrupt(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Interrupt {
    /// Ask the call to stop.
    pub fn interrupt(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn is_interrupted(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// `Err(CANCELLED_MESSAGE)` once the call was asked to stop.
    pub(crate) fn check(&self) -> Result<(), String> {
        if self.is_interrupted() {
            Err(CANCELLED_MESSAGE.to_string())
        } else {
            Ok(())
        }
    }
}

/// The Windows device a path component names (`CON`, `PRN`, `AUX`, `NUL`, `COM0`–`COM9`,
/// `LPT0`–`LPT9`, the superscript `COM¹`… forms, `CONIN$`, `CONOUT$`), in any case, with or
/// without an extension, a colon (`NUL:`) and trailing dots or spaces; `None` for an ordinary
/// name. On Windows such a name opens the device wherever the path points, so the file tools
/// refuse it.
pub fn windows_device_name(component: &str) -> Option<String> {
    let stem = component
        .split(':')
        .next()
        .unwrap_or(component)
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches([' ', '.']);
    let upper = stem.to_uppercase();
    let device = match upper.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        _ => {
            let (head, tail) = (upper.get(..3).unwrap_or(""), upper.get(3..).unwrap_or(""));
            matches!(head, "COM" | "LPT")
                && matches!(
                    tail,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
        }
    };
    device.then_some(upper)
}

/// Where the open `file` lies, as the system tells it now; `None` when it does not.
fn opened_path(file: &std::fs::File) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let fd = std::os::fd::AsRawFd::as_raw_fd(file);
        std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut path = [0u8; libc::PATH_MAX as usize];
        let fd = std::os::fd::AsRawFd::as_raw_fd(file);
        // SAFETY: `F_GETPATH` writes at most `PATH_MAX` bytes, a closing zero among them.
        let result = unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) };
        let end = path.iter().position(|byte| *byte == 0)?;
        (result != -1).then(|| std::ffi::OsStr::from_bytes(&path[..end]).into())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        extern "system" {
            fn GetFinalPathNameByHandleW(
                file: *mut std::ffi::c_void,
                path: *mut u16,
                size: u32,
                flags: u32,
            ) -> u32;
        }
        let mut path = vec![0u16; 32 * 1024]; // the longest path there is
        let handle = std::os::windows::io::AsRawHandle::as_raw_handle(file);
        // SAFETY: an open handle, and a buffer of the size named.
        let length = unsafe {
            GetFinalPathNameByHandleW(handle.cast(), path.as_mut_ptr(), path.len() as u32, 0)
        };
        let path = path.get(..length as usize).filter(|p| !p.is_empty())?;
        let path = PathBuf::from(std::ffi::OsString::from_wide(path));
        Some(ish_data_plane::paths::simplify_windows_verbatim_path(path))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = file;
        None
    }
}

/// Refuses a path with a Windows device name in it (Windows only; elsewhere these are ordinary
/// names).
fn refuse_device_names(path: &str) -> Result<(), String> {
    if !cfg!(windows) {
        return Ok(());
    }
    for component in path.split(['/', '\\']) {
        if let Some(device) = windows_device_name(component) {
            return Err(format!(
                "'{path}' names the Windows device {device}; device names cannot be used as file names."
            ));
        }
    }
    Ok(())
}

/// Refuses `C:name` (Windows only): it would open in the process's current folder of that drive, which is
/// not what a permission rule was asked about.
pub(crate) fn refuse_drive_relative(path: &str) -> Result<(), String> {
    if cfg!(windows) && ish_data_plane::paths::drive_relative(path) {
        return Err(format!(
            "'{path}' is relative to the current folder of its drive; give a full or a relative path."
        ));
    }
    Ok(())
}

/// Whether a component of `path` is a Windows device name.
pub(crate) fn names_device(path: &str) -> bool {
    path.split(['/', '\\'])
        .any(|component| windows_device_name(component).is_some())
}

/// One replacement of an `edit` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditSpec {
    pub old_string: String,
    pub new_string: String,
}

/// What a built-in tool result left on disk: the file holding the uncapped output, so the loop
/// reads it from here instead of parsing the "full output: <path>" marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutputRecord {
    /// The tool that produced the result (`bash`, `grep`, `glob`, `ls`).
    pub tool: String,
    /// The file holding every byte of the raw output (never changed after the call returned).
    pub raw_output_path: PathBuf,
    /// Size of that file in bytes.
    pub raw_bytes: u64,
    /// The result text is a cut of the output (head, marker, tail).
    pub truncated: bool,
    /// Characters of the inline view the cut left out (0 when not truncated).
    pub omitted_chars: usize,
    /// Warnings the call raised, as (code, message).
    pub warnings: Vec<(String, String)>,
    /// What the OS held a `bash` call to; `None` when it was not confined.
    pub confinement: Option<crate::confine::ConfinementStatus>,
}

impl ToolOutputRecord {
    /// The uncapped output, decoded as the inline view (UTF-8, `\r` handling) is not applied: the
    /// raw bytes with invalid UTF-8 replaced.
    pub fn full_output(&self) -> std::io::Result<String> {
        Ok(String::from_utf8_lossy(&std::fs::read(&self.raw_output_path)?).into_owned())
    }
}

impl LocalSandbox {
    /// The absolute path a file tool call names. A path outside the workspace (absolute, through
    /// a symlink, or with `..`) is refused unless the sandbox is `isolated`; one in ish's own folders always is.
    pub fn tool_path(&self, path: &str) -> Result<PathBuf, String> {
        if path.trim().is_empty() {
            return Err("path must not be empty".into());
        }
        refuse_device_names(path)?;
        refuse_drive_relative(path)?;
        if self.isolated {
            let resolved = self.resolve_unchecked(path);
            self.refuse_own_folder(&resolved, path)?;
            Ok(resolved)
        } else {
            self.resolve(path)
        }
    }

    /// The canonical path of an existing file or folder inside the sandbox's own output folder
    /// that `path` names (symlinks and `..` resolved first), else `None`. Read-only access: used
    /// by `read`, `grep`, `glob` and `ls`, never by `write`, `edit` or `delete`.
    fn output_folder_path(&self, path: &str) -> Option<PathBuf> {
        if path.trim().is_empty() || self.refuse_network_path(path).is_err() {
            return None;
        }
        let folder = ish_data_plane::paths::canonicalize(&self.output_dir).ok()?;
        let resolved = ish_data_plane::paths::canonicalize(self.resolve_unchecked(path)).ok()?;
        ish_data_plane::paths::strip_canonical_prefix(&resolved, &folder)?;
        Some(resolved)
    }

    /// The path a read-only tool may open: `tool_path`, else a path inside the output folder, so
    /// a stored full output stays readable whatever `isolated` says.
    pub(crate) fn read_path(&self, path: &str) -> Result<PathBuf, String> {
        self.tool_path(path)
            .or_else(|refusal| self.output_folder_path(path).ok_or(refusal))
    }

    /// `resolved` relative to the workspace when the file tools must stay inside it: not
    /// isolated and `resolved` lies inside. `None` otherwise (isolated, or the output folder).
    fn confined_relative(&self, resolved: &Path) -> Option<PathBuf> {
        if self.isolated {
            return None;
        }
        let relative = ish_data_plane::paths::strip_canonical_prefix(resolved, &self.root_dir)?;
        Some(if relative.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            relative.to_path_buf()
        })
    }

    fn workspace_handle(&self) -> std::io::Result<cap_std::fs::Dir> {
        cap_std::fs::Dir::open_ambient_dir(&self.root_dir, cap_std::ambient_authority())
    }

    /// Opens `resolved` (from `tool_path` or `read_path`) for a file tool and returns it only when
    /// it is a regular file. When the tool must stay inside the workspace, the open goes through a
    /// handle on the workspace folder, which refuses every component, the last one included, that
    /// leads outside it, so a link put in place after the path was checked is refused too. On
    /// Unix the open does not block, so a FIFO or a device is reported instead of stalling the
    /// call, and nothing is truncated before the type is known.
    fn open_regular(&self, resolved: &Path, access: Access) -> Result<std::fs::File, OpenFailure> {
        let (read, write, create) = access.flags();
        let file = match self.confined_relative(resolved) {
            Some(relative) => {
                let mut options = cap_std::fs::OpenOptions::new();
                options.read(read).write(write).create(create);
                #[cfg(unix)]
                {
                    use cap_std::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NONBLOCK);
                }
                self.workspace_handle()
                    .and_then(|root| root.open_with(&relative, &options))
                    .map_err(|error| OpenFailure::of(error, resolved))?
                    .into_std()
            }
            None => {
                let mut options = std::fs::OpenOptions::new();
                options.read(read).write(write).create(create);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NONBLOCK);
                }
                options
                    .open(resolved)
                    .map_err(|error| OpenFailure::of(error, resolved))?
            }
        };
        // A link put in place after the path was checked.
        if let Some(real) = opened_path(&file) {
            self.refuse_own_folder(&real, &real.to_string_lossy())
                .map_err(|refusal| OpenFailure::Io(std::io::Error::other(refusal)))?;
        }
        let metadata = file.metadata().map_err(OpenFailure::Io)?;
        if metadata.is_dir() {
            return Err(OpenFailure::Directory);
        }
        if !metadata.is_file() {
            return Err(OpenFailure::Special(special_kind(&metadata.file_type())));
        }
        Ok(file)
    }

    /// Creates the missing folders above `resolved`, through the workspace handle when the tool
    /// must stay inside the workspace.
    fn create_parent_folders(&self, resolved: &Path) -> std::io::Result<()> {
        match self.confined_relative(resolved) {
            Some(relative) => match relative.parent().filter(|p| !p.as_os_str().is_empty()) {
                Some(parent) => self.workspace_handle()?.create_dir_all(parent),
                None => Ok(()),
            },
            None => match resolved.parent() {
                Some(parent) => std::fs::create_dir_all(parent),
                None => Ok(()),
            },
        }
    }

    /// Replaces the contents of `resolved` with `bytes` so a crash or a full disk never leaves a
    /// truncated file: the bytes go to a new file in the same folder (opened through the workspace
    /// handle when the tool must stay inside the workspace), are flushed to disk, and the new file
    /// is then renamed over the target. `existing` is the target as the tool opened and checked
    /// it (for writing), `None` when it does not exist yet.
    ///
    /// The new file never lets anyone read more than the target did, and the replace drops nothing
    /// the target carried. Unix: the new file is created 0600, given the target's owner and group,
    /// its extended attributes (POSIX ACLs, SELinux label, file capabilities, macOS ACLs, quarantine
    /// and any other, macOS provenance aside) must equal the target's while it is still 0600, and
    /// only then it gets the target's permission bits (without the set-user and set-group-ID bits
    /// unless the caller is root), checked afterwards. Windows: the new file is created with the
    /// target's DACL and opened by no one else; its owner, DACL (inherited and own entries) and
    /// mandatory label must then equal the target's. When any of that cannot be reproduced (the
    /// target belongs to another user or to a group the caller is not in, carries an ACL or another
    /// extended attribute a new file does not get, a Windows attribute other than archive, an
    /// alternate data stream such as the Mark of the Web, or encryption, or the file system ignores
    /// or refuses the mode), the target is written in place instead, through the file the tool
    /// checked, which keeps its inode, owner, group, mode, ACLs and attributes exactly (not
    /// crash-safe). An existing target is also written in place when its folder refuses a new file
    /// or the rename (permissions, a read-only folder or mount, a bind-mounted or busy file, another
    /// device, a name the file system cannot take); out-of-space, quota, I/O and other errors are
    /// returned with the target untouched. When not isolated, a target with other names (hard
    /// links), which may lie outside the workspace, is never written in place: the call fails
    /// instead. A new target gets the default mode (the umask). The rename replaces the directory
    /// entry and never writes through a link. A cancelled call stops before the rename, removes the
    /// new file and leaves the target as it was. A hard-linked target gets a new inode, so its
    /// other names keep the old content. A new file left by a crash (`.<name>.<id>.ish-tmp`) is
    /// removed by a later replace of the same file once it is 10 minutes older than that
    /// replace's own new file, by the file system's clock (only folders of at most
    /// [`STALE_TEMP_SCAN_ENTRIES`] entries are searched for them).
    fn replace_contents(
        &self,
        resolved: &Path,
        shown: &str,
        bytes: &[u8],
        existing: Option<&std::fs::File>,
        expected: Option<&[u8]>,
    ) -> Result<(), String> {
        // Asked right before the target changes: `bytes` may be made from what it held.
        let unchanged = || match expected {
            Some(expected) => self.refuse_changed(resolved, shown, expected),
            None => Ok(()),
        };
        let write_in_place = |file: &std::fs::File| {
            unchanged()?;
            self.write_in_place(file, shown, bytes)
        };
        let fail = |e: std::io::Error| format!("could not write '{shown}': {e}");
        // An existing target may still be written in place after a refusal; anything else is an
        // error that leaves it untouched.
        let fall_back = |e: std::io::Error| match existing {
            Some(file) if refused(&e) => write_in_place(file),
            _ => Err(fail(e)),
        };
        let name = resolved
            .file_name()
            .ok_or_else(|| format!("'{shown}' does not name a file."))?;
        let parent = resolved
            .parent()
            .ok_or_else(|| format!("'{shown}' does not name a file."))?;
        let metadata = match existing {
            Some(file) => Some(file.metadata().map_err(fail)?),
            None => None,
        };
        #[cfg(windows)]
        if windows_replace::literal_name_differs(name) {
            // The NT calls below take a name as it is; Win32 paths drop a trailing dot or space
            // and read `:` as a stream.
            return match existing {
                Some(file) => write_in_place(file),
                None => Err(format!(
                    "'{shown}': a file name ending in a dot or a space, or holding ':', cannot be created."
                )),
            };
        }
        // What the new file must carry, or `None` when it cannot: no new file at all then.
        #[cfg(unix)]
        let target_attributes = match (existing, &metadata) {
            (Some(file), Some(metadata)) => {
                match unix_replace::target_attributes(file, metadata, false) {
                    Some(attributes) => Some(attributes),
                    None => return write_in_place(file),
                }
            }
            _ => None,
        };
        #[cfg(windows)]
        let target_security = match existing {
            Some(file) => match windows_replace::target_security(file) {
                Some(security) => Some(security),
                None => return write_in_place(file),
            },
            None => None,
        };
        let dir = replace_hooks::at(ReplaceStep::Folder, resolved).and_then(|()| {
            match self.confined_relative(parent) {
                Some(relative) => self
                    .workspace_handle()
                    .and_then(|root| root.open_dir(&relative)),
                None => cap_std::fs::Dir::open_ambient_dir(parent, cap_std::ambient_authority()),
            }
        });
        let dir = match dir {
            Ok(dir) => dir,
            Err(e) => return fall_back(e),
        };
        // A link put in the place of a folder after the path was checked.
        let opened = dir.try_clone().map_err(fail)?.into_std_file();
        if let Some(real) = opened_path(&opened) {
            self.refuse_own_folder(&real, shown)?;
        }
        let temp = temp_name(name, &short_id());
        let temp_path = parent.join(&temp);
        #[cfg(unix)]
        let created = replace_hooks::at(ReplaceStep::Create, &temp_path)
            .and_then(|()| TempFile::create(&dir, &temp, metadata.is_some()));
        #[cfg(windows)]
        let created = replace_hooks::at(ReplaceStep::Create, &temp_path)
            .and_then(|()| TempFile::create(&dir, &temp, target_security.as_ref()));
        let mut file = match created {
            Ok(file) => file,
            Err(e) => return fall_back(e),
        };
        let written = (|| -> Result<bool, String> {
            #[cfg(windows)]
            if let Some(security) = &target_security {
                // The new file's owner, DACL and label, as the system made them.
                if !windows_replace::same_security(&file.file, security) {
                    return Ok(false);
                }
            }
            for chunk in bytes.chunks(WRITE_CHUNK_BYTES) {
                self.interrupt.check()?;
                file.file.write_all(chunk).map_err(fail)?;
            }
            file.file.sync_all().map_err(fail)?;
            // The delete-on-close mark set at creation goes now that the content is complete: a
            // file renamed while still marked would be deleted, under the target's name, when the
            // handle closes. When it cannot be cleared there is no rename.
            #[cfg(windows)]
            if let Err(e) = replace_hooks::at(ReplaceStep::KeepOnClose, &temp_path)
                .and_then(|()| windows_replace::set_delete(&file.file, false))
            {
                return if refused(&e) { Ok(false) } else { Err(fail(e)) };
            }
            replace_hooks::at(ReplaceStep::Written, &temp_path).map_err(fail)?;
            remove_stale_temps(&dir, name, &file.file);
            #[cfg(unix)]
            if let (Some(metadata), Some(attributes)) = (&metadata, &target_attributes) {
                let given = unix_replace::reproduce(
                    &file.file, &temp_path, metadata, attributes, false, None,
                );
                if given.is_none() {
                    return Ok(false);
                }
            }
            #[cfg(not(unix))]
            if let Some(metadata) = &metadata {
                if replace_hooks::at(ReplaceStep::Mode, &temp_path)
                    .and_then(|()| file.file.set_permissions(metadata.permissions()))
                    .is_err()
                {
                    return Ok(false);
                }
            }
            self.interrupt.check()?;
            Ok(true)
        })();
        match written {
            Ok(true) => {}
            Ok(false) => {
                file.discard(&dir, &temp);
                return match existing {
                    Some(target) => write_in_place(target),
                    None => Err(format!(
                        "could not write '{shown}': the new file could not be completed."
                    )),
                };
            }
            Err(error) => {
                file.discard(&dir, &temp);
                return Err(error);
            }
        }
        let renamed = match replace_hooks::at(ReplaceStep::Rename, &temp_path) {
            Ok(()) => {
                if let Err(error) = unchanged() {
                    file.discard(&dir, &temp);
                    return Err(error);
                }
                file.rename(&dir, &temp, name)
            }
            Err(e) => {
                file.discard(&dir, &temp);
                Err(e)
            }
        };
        // The new file is gone when the rename failed.
        if let Err(e) = renamed {
            return fall_back(e);
        }
        #[cfg(unix)]
        if let Ok(folder) = dir.open(".") {
            let _ = folder.sync_all();
        }
        Ok(())
    }

    /// An error when `resolved` no longer holds `expected`.
    fn refuse_changed(&self, resolved: &Path, shown: &str, expected: &[u8]) -> Result<(), String> {
        let limit = expected.len() as u64;
        let same = match self.open_regular(resolved, Access::Read) {
            Ok(file) => read_bounded(&file, limit, &self.interrupt)
                .map_err(|e| format!("could not read '{shown}' again: {e}"))?
                .is_ok_and(|now| now == expected),
            Err(OpenFailure::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(failure) => return Err(failure.message(shown, "read")),
        };
        if same {
            Ok(())
        } else {
            Err(format!(
                "'{shown}' changed while it was being edited; nothing was written. Read it again \
                 and repeat the edit."
            ))
        }
    }

    /// Writes `bytes` over the target through `file`, the descriptor the tool opened and checked
    /// (never a path opened again, which could lead elsewhere by now): truncate, then write. When
    /// not isolated, a file with other names is refused (they may lie outside the workspace). A
    /// failure after the truncation says the original content may be lost.
    fn write_in_place(
        &self,
        file: &std::fs::File,
        shown: &str,
        bytes: &[u8],
    ) -> Result<(), String> {
        self.interrupt.check()?;
        let fail = |e: std::io::Error| format!("could not write '{shown}': {e}");
        if !self.isolated && link_count(file).map_err(fail)? > 1 {
            return Err(format!(
                "could not write '{shown}' in place: it has other names (hard links), which may lie \
                 outside the workspace; it is unchanged."
            ));
        }
        let mut target = file;
        target
            .seek(SeekFrom::Start(0))
            .and_then(|_| target.set_len(0))
            .map_err(fail)?;
        replace_hooks::at(ReplaceStep::InPlaceTruncated, Path::new(shown))
            .and_then(|()| target.write_all(bytes))
            .and_then(|()| target.sync_all())
            .map_err(|e| {
                format!(
                    "could not write '{shown}' in place: {e}; it was emptied first, so its original \
                     content may be lost and it may now hold only part of the new content."
                )
            })
    }

    /// [`read_page`] of `file`, stopping with [`CANCELLED_MESSAGE`] when the call is interrupted.
    fn interruptible_page(
        &self,
        file: std::fs::File,
        path: &str,
        offset: usize,
        limit: usize,
        byte_offset: usize,
    ) -> Result<String, String> {
        let reader = InterruptibleReader {
            inner: file,
            interrupt: self.interrupt.clone(),
        };
        read_page(reader, path, offset, limit, byte_offset).map_err(|error| {
            if self.interrupt.is_interrupted() {
                CANCELLED_MESSAGE.to_string()
            } else {
                error
            }
        })
    }

    /// The tool the omission marker names for reading a stored output.
    fn marker_reader(&self) -> &str {
        self.output_reader_name.as_deref().unwrap_or("read")
    }

    /// The folder holding full tool outputs, created on first use.
    pub fn output_folder(&self) -> Result<PathBuf, String> {
        #[cfg(unix)]
        if let Some(root) = &self.private_root {
            crate::private::ensure_user_dir(root, crate::private::own_uid()).map_err(|e| {
                format!("could not use the output folder '{}': {e}", root.display())
            })?;
        }
        crate::private::create_dir_all(&self.output_dir)
            .map_err(|e| format!("could not create the output folder: {e}"))?;
        self.output_folder_ready(&self.output_dir);
        Ok(ish_data_plane::paths::canonicalize(&self.output_dir)
            .unwrap_or_else(|_| self.output_dir.clone()))
    }

    /// `read` limited to the output folder, read-only: what an agent with neither `bash` nor
    /// `read` gets so a stored full output stays reachable (Rules: nothing is discarded).
    pub fn read_output_file(
        &self,
        path: &str,
        offset: usize,
        limit: usize,
        byte_offset: usize,
    ) -> Result<String, String> {
        let folder = self.output_folder()?;
        // A relative path names a file in the output folder (never one in the process's folder).
        let candidate = match Path::new(path) {
            given if given.is_absolute() => given.to_path_buf(),
            given => folder.join(given),
        };
        let resolved = ish_data_plane::paths::canonicalize(&candidate)
            .map_err(|_| format!("'{path}' is not a stored output file."))?;
        if ish_data_plane::paths::strip_canonical_prefix(&resolved, &folder).is_none() {
            return Err(format!(
                "Access denied: only files in the output folder '{}' can be read here.",
                folder.display()
            ));
        }
        if resolved.is_dir() {
            return Err(format!("'{path}' is a directory; use ls or glob."));
        }
        let file = self
            .open_regular(&resolved, Access::Read)
            .map_err(|failure| failure.message(path, "read"))?;
        self.interruptible_page(file, path, offset, limit, byte_offset)
    }

    /// Write `text` as the full output of a tool result and return the inline form: the output
    /// itself up to 12,000 characters, else the head, the omission marker and the tail.
    pub fn store_and_cap(
        &self,
        tool: &str,
        raw: &[u8],
    ) -> Result<(String, Option<ToolOutputRecord>), String> {
        let view = inline_view(raw);
        if view.chars().count() <= crate::output_cap::OUTPUT_INLINE_LIMIT {
            return Ok((view, None));
        }
        let folder = self.output_folder()?;
        let path = folder.join(format!("{tool}-{}.out", short_id()));
        crate::private::write(&path, raw)
            .map_err(|e| format!("could not store the full output: {e}"))?;
        let masker = self
            .output_masker
            .clone()
            .or_else(crate::jobs::current_output_masker);
        crate::output_mask::MaskUnlessDone::new(&path, masker.as_ref()).done();
        let capped = cap_view_with_reader(&view, &path, self.marker_reader());
        let record = ToolOutputRecord {
            tool: tool.to_string(),
            raw_output_path: path,
            raw_bytes: raw.len() as u64,
            truncated: true,
            omitted_chars: view.chars().count()
                - crate::output_cap::OUTPUT_HEAD_CHARS
                - crate::output_cap::OUTPUT_TAIL_CHARS,
            warnings: Vec::new(),
            confinement: None,
        };
        Ok((capped, Some(record)))
    }

    /// `read`: lines numbered from 1, at most 2,000 lines or 51,200 bytes per call, cut only at a
    /// UTF-8 character boundary; ends with "continue with offset=N [byte_offset=B]" when more
    /// remains. `byte_offset` starts inside line `offset`.
    pub fn tool_read(
        &self,
        path: &str,
        offset: usize,
        limit: usize,
        byte_offset: usize,
    ) -> Result<String, String> {
        let resolved = self.read_path(path)?;
        if resolved.is_dir() {
            return Err(format!("'{path}' is a directory; use ls or glob."));
        }
        let file = self
            .open_regular(&resolved, Access::Read)
            .map_err(|failure| failure.message(path, "read"))?;
        self.interruptible_page(file, path, offset, limit, byte_offset)
    }

    /// An image file (format read from its bytes) as the text part naming path and size plus the
    /// media type and base64 data; `Ok(None)` when the file is not an image. A corrupt image is
    /// an error. Conversion and scaling to the provider's limits happen when the request is built.
    pub fn tool_read_image(&self, path: &str) -> Result<Option<(String, String, String)>, String> {
        let resolved = self.read_path(path)?;
        if resolved.is_dir() {
            return Ok(None);
        }
        // Anything but a regular file is left to the text read, which names the problem.
        let Ok(mut file) = self.open_regular(&resolved, Access::Read) else {
            return Ok(None);
        };
        let mut head = [0u8; 32];
        let n = read_up_to(&mut file, &mut head)
            .map_err(|e| format!("could not read '{path}': {e}"))?;
        let Some(mime) = image_type(&head[..n]) else {
            return Ok(None);
        };
        let too_big = |size: u64| {
            format!(
                "'{path}' is a {mime} image of {size} bytes; images over {IMAGE_READ_MAX_BYTES} bytes are not read."
            )
        };
        let size = file
            .metadata()
            .map_err(|e| format!("could not read '{path}': {e}"))?
            .len();
        if size > IMAGE_READ_MAX_BYTES {
            return Err(too_big(size));
        }
        let mut bytes = Vec::with_capacity(size as usize);
        file.seek(SeekFrom::Start(0))
            .and_then(|_| {
                InterruptibleReader {
                    inner: &mut file,
                    interrupt: self.interrupt.clone(),
                }
                .take(IMAGE_READ_MAX_BYTES + 1)
                .read_to_end(&mut bytes)
            })
            .map_err(|e| format!("could not read '{path}': {e}"))?;
        self.interrupt.check()?;
        if bytes.len() as u64 > IMAGE_READ_MAX_BYTES {
            return Err(too_big(bytes.len() as u64));
        }
        image_parts(path, mime, &bytes).map(Some)
    }

    /// `write`: create or replace a file, creating parent folders.
    pub fn tool_write(&self, path: &str, content: &str) -> Result<String, String> {
        // Refused before a folder is made for it, and again once the write has its turn.
        self.refuse_hidden(&self.tool_path(path)?, path, content)?;
        self.write_checked(path, content.as_bytes(), Some(content))?;
        Ok(format!(
            "Wrote {} bytes ({} lines) to {path}.",
            content.len(),
            content.lines().count()
        ))
    }

    /// Creates or replaces the file `path`, creating parent folders.
    pub(crate) fn write_bytes(&self, path: &str, content: &[u8]) -> Result<(), String> {
        self.write_checked(path, content, None)
    }

    /// [`Self::write_bytes`]; `text`, a model's, is held against what the file it replaces hides.
    fn write_checked(&self, path: &str, content: &[u8], text: Option<&str>) -> Result<(), String> {
        let resolved = self.tool_path(path)?;
        if resolved.is_dir() {
            return Err(format!("'{path}' is a directory."));
        }
        if let Ok(metadata) = std::fs::metadata(&resolved) {
            if !metadata.is_file() {
                return Err(OpenFailure::Special(special_kind(&metadata.file_type()))
                    .message(path, "write"));
            }
        }
        self.create_parent_folders(&resolved)
            .map_err(|e| format!("could not create folders for '{path}': {e}"))?;
        let _turn = crate::change_lock::hold(&resolved, || self.interrupt.check())?;
        // Asked of the file that is then replaced: another change may have hidden more in it.
        if let Some(text) = text {
            self.refuse_hidden(&resolved, path, text)?;
        }
        // Opened for writing so a file the caller may not write stays refused, as before; the
        // replace writes in place through this descriptor when it must.
        let existing = match self.open_regular(&resolved, Access::Write) {
            Ok(file) => Some(file),
            Err(OpenFailure::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(failure) => return Err(failure.message(path, "write")),
        };
        self.replace_contents(&resolved, path, content, existing.as_ref(), None)
    }

    /// Every byte of the regular file `path`.
    pub(crate) fn read_bytes(&self, path: &str) -> Result<Vec<u8>, String> {
        let resolved = self.read_path(path)?;
        let mut file = self
            .open_regular(&resolved, Access::Read)
            .map_err(|failure| failure.message(path, "read"))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|e| format!("could not read '{path}': {e}"))?;
        Ok(bytes)
    }

    /// Refuses a `write` that would replace what was hidden from the model ([`crate::hidden_text`]).
    pub(crate) fn refuse_hidden(
        &self,
        resolved: &Path,
        path: &str,
        content: &str,
    ) -> Result<(), String> {
        if crate::hidden_text::marks(content) == 0 {
            return Ok(());
        }
        // What cannot be read has no mark that is known of.
        let held = self
            .open_regular(resolved, Access::Read)
            .ok()
            .and_then(|file| crate::hidden_text::marks_in(file).ok());
        crate::hidden_text::refuse_write(path, content, held.unwrap_or(0))
    }

    /// `edit`: all `edits` apply or none does. Each `old_string` is matched exactly; only when it
    /// has no exact match, a whitespace-tolerant line match that fits exactly one place is used.
    /// Edits apply in order, each to the text the previous ones left.
    pub fn tool_edit(&self, path: &str, edits: &[EditSpec]) -> Result<String, String> {
        let resolved = self.tool_path(path)?;
        if edits.is_empty() {
            return Err("edits must hold at least one {old_string, new_string}".into());
        }
        // Taken before the read, so that the edits of two sessions follow each other.
        let _turn = crate::change_lock::hold(&resolved, || self.interrupt.check())?;
        let file = self
            .open_regular(&resolved, Access::ReadWrite)
            .map_err(|failure| {
                // What opens for reading could not be opened because it cannot be written.
                let readable = self.open_regular(&resolved, Access::Read).is_ok();
                failure.message(path, if readable { "write" } else { "read" })
            })?;
        let metadata = file
            .metadata()
            .map_err(|e| format!("could not read '{path}': {e}"))?;
        let too_big = |size: u64| {
            format!(
                "'{path}' is {size} bytes; edit changes files of at most {EDIT_MAX_BYTES} bytes (use bash for larger ones)."
            )
        };
        if metadata.len() > EDIT_MAX_BYTES {
            return Err(too_big(metadata.len()));
        }
        let bytes = read_bounded(&file, EDIT_MAX_BYTES, &self.interrupt)
            .map_err(|e| format!("could not read '{path}': {e}"))?
            .map_err(too_big)?;
        let original = String::from_utf8(bytes)
            .map_err(|_| format!("'{path}' is not valid UTF-8; edit works on text files."))?;
        let (text, shown) = apply_edits(path, &original, edits, &self.interrupt)?;
        self.replace_contents(
            &resolved,
            path,
            text.as_bytes(),
            Some(&file),
            Some(original.as_bytes()),
        )?;
        Ok(edit_summary(path, edits.len(), &shown))
    }

    /// Where a `write` or `edit` of `path` would land, and what the file holds now (at most `max` bytes are read).
    /// Nothing is created or changed. An error is one the tool itself would give.
    pub(crate) fn before_change(&self, path: &str, max: u64) -> Result<(PathBuf, Current), String> {
        let resolved = self.tool_path(path)?;
        let current = match self.open_regular(&resolved, Access::Read) {
            Ok(file) => match file.metadata().map(|metadata| metadata.len()) {
                Ok(size) if size > max => Current::Large(size),
                _ => match read_bounded(&file, max, &self.interrupt) {
                    Ok(Ok(bytes)) => Current::Bytes(bytes),
                    Ok(Err(size)) => Current::Large(size),
                    Err(error) => Current::Unreadable(error.to_string()),
                },
            },
            Err(OpenFailure::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Current::Missing,
            Err(OpenFailure::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                Current::Unreadable(e.to_string())
            }
            Err(failure) => return Err(failure.message(path, "write")),
        };
        Ok((resolved, current))
    }

    /// The paths a tool call touches, for per-path ordering: the engine runs calls on one
    /// path one after another. `None` for tools that touch no single file.
    pub fn touched_path(&self, tool: &str, arguments: &serde_json::Value) -> Option<PathBuf> {
        if !matches!(tool, "read" | "edit" | "write" | "delete") {
            return None;
        }
        let path = crate::coding_tools::argument_path(arguments)?;
        if !self.isolated && self.refuse_network_path(&path).is_err() {
            return None;
        }
        Some(self.resolve_unchecked(&path))
    }

    /// `bash`: run `command` through the sandbox's shell launcher and return the result text.
    pub async fn tool_bash(
        &self,
        command: &str,
        timeout: Option<f64>,
        cwd: Option<&str>,
    ) -> Result<String, String> {
        self.tool_bash_output(command, timeout, cwd)
            .await
            .map(|(text, _)| text)
    }

    /// [`tool_bash`](Self::tool_bash) with the record of the call's full-output file.
    pub async fn tool_bash_output(
        &self,
        command: &str,
        timeout: Option<f64>,
        cwd: Option<&str>,
    ) -> Result<(String, ToolOutputRecord), String> {
        if command.trim().is_empty() {
            return Err("command must not be empty".into());
        }
        let timeout_seconds = timeout
            .or(self.command_defaults.default_timeout)
            .unwrap_or(DEFAULT_BASH_TIMEOUT_SECONDS);
        if !timeout_seconds.is_finite() || timeout_seconds <= 0.0 {
            return Err("timeout must be a positive number of seconds".into());
        }
        let timeout_seconds = timeout_seconds.min(MAX_BASH_TIMEOUT_SECONDS);
        let cwd_path = match cwd.filter(|c| !c.trim().is_empty()) {
            Some(dir) => {
                let resolved = self.tool_path(dir)?;
                if !resolved.is_dir() {
                    return Err(format!("cwd '{dir}' is not a directory."));
                }
                resolved
            }
            None => self.working_dir().to_path_buf(),
        };
        let host: BTreeMap<String, String> = crate::shell::process_environment();
        let mut env = shell_environment(
            &host,
            self.isolated,
            &self.provider_key_vars,
            &self.secret_env_vars,
        );
        // Asked off this task: `git` may take seconds to answer.
        let ask = (env.clone(), cwd_path.clone());
        let (shell, identity) = tokio::task::spawn_blocking(move || {
            find_shell().map(|shell| (shell, fallback_git_identity(&ask.0, &ask.1)))
        })
        .await
        .map_err(|e| format!("could not look for the shell: {e}"))??;
        env.extend(identity);
        crate::shell::add_shell_tools(&mut env, &shell.to_string_lossy());
        let call_id = short_id();
        let folder = self.output_folder()?;
        let settings = self.confinement_now();
        let confinement = match settings.clone() {
            None => None,
            Some(settings) => {
                let (root, folder, vars) =
                    (self.root_dir.clone(), self.output_dir.clone(), env.clone());
                // Reads folders, and tries the OS the first time.
                let own = self.own_folders.clone();
                let mut settings = (*settings).clone();
                settings
                    .own_files
                    .extend(crate::session_reach::current().own_files);
                let plan = move || crate::confine::for_call(&settings, &own, &root, &folder, &vars);
                let (confinement, set) = tokio::task::spawn_blocking(plan)
                    .await
                    .map_err(|e| format!("could not plan the confinement: {e}"))??;
                env.extend(set);
                Some(confinement)
            }
        };
        let launcher = self.launcher();
        if confinement.is_some() && !launcher.confines() {
            return Err("this sandbox's shell launcher cannot confine commands".into());
        }
        let status = confinement.as_ref().map(|c| c.status().clone());
        let output_path = folder.join(format!("bash-{call_id}.out"));
        let background_log_path = folder.join("jobs").join(format!("bash-{call_id}.log"));
        let request = ShellCallRequest {
            call_id,
            shell,
            command: command.to_string(),
            cwd: cwd_path,
            env: env.into_iter().collect(),
            timeout: Duration::try_from_secs_f64(timeout_seconds)
                .map_err(|e| format!("invalid timeout: {e}"))?,
            limits: self.bash_limits(),
            output_path: output_path.clone(),
            background_log_path,
            confinement,
        };
        // What the command printed is masked in its file once the result was made of it, or once the
        // command has ended when there is no result.
        let masking = crate::output_mask::MaskUnlessDone::new(
            &output_path,
            crate::jobs::current_output_masker().as_ref(),
        );
        let started = Instant::now();
        // Whoever watches the call reads the same file beside the capture; without one, nothing runs.
        let live = crate::live_output::watch(&output_path);
        let outcome = launcher.run(request).await?;
        if let Some(live) = live {
            live.finish().await;
        }
        let took = started.elapsed().as_secs_f64();
        *self.last_output_path.lock() = Some(output_path.clone());

        // Read in pieces off the async workers: the file holds everything the command printed, however much.
        let (path, reader) = (output_path.clone(), self.marker_reader().to_string());
        let view = tokio::task::spawn_blocking(move || {
            let view = crate::output_cap::cap_file(&path, &reader);
            masking.done();
            view
        })
        .await
        .map_err(std::io::Error::other)
        .and_then(|view| view);
        let mut notes = Vec::new();
        // The command ran: its result says so, and that what it printed is not in it.
        let (mut result, chars, raw_bytes) = match view {
            Ok(view) => (view.text, view.chars, view.bytes),
            Err(error) => {
                notes.push(format!(
                    "[the command ran, but its output could not be read: {error} ({})]",
                    output_path.display()
                ));
                (String::new(), 0, 0)
            }
        };
        if outcome.timed_out {
            notes.push(format!(
                "[timed out after {} s; stopped the call's process group — the output above is what it printed so far]",
                format_seconds(timeout_seconds)
            ));
            let job_list = |jobs: &[crate::shell::ShellJob]| {
                jobs.iter()
                    .map(|j| format!("{} (pid {}): {}", j.job_id, j.pid, j.command))
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            if !outcome.stopped_jobs.is_empty() {
                notes.push(format!("[stopped: {}]", job_list(&outcome.stopped_jobs)));
            }
            if !outcome.running_jobs.is_empty() {
                notes.push(format!(
                    "[still running: {}]",
                    job_list(&outcome.running_jobs)
                ));
            }
        } else if let Some(code) = outcome.exit_code.filter(|code| *code != 0) {
            notes.push(format!("[exit code {code}]"));
        }
        if took >= 30.0 {
            notes.push(format!("[took {} s]", took.round() as u64));
        }
        if let (Some(settings), Some(status)) = (&settings, &status) {
            if outcome.exit_code.is_some_and(|code| code != 0) && !outcome.timed_out {
                let may_ask = self.may_ask();
                notes.push(crate::confine::failure_note(
                    settings, status, command, may_ask,
                ));
            }
        }
        if !notes.is_empty() {
            if !result.is_empty() && !result.ends_with('\n') {
                result.push('\n');
            }
            result.push_str(&notes.join("\n"));
        }
        let record = ToolOutputRecord {
            tool: "bash".into(),
            raw_output_path: output_path,
            raw_bytes,
            truncated: chars > crate::output_cap::OUTPUT_INLINE_LIMIT,
            omitted_chars: chars.saturating_sub(
                crate::output_cap::OUTPUT_HEAD_CHARS + crate::output_cap::OUTPUT_TAIL_CHARS,
            ) * usize::from(chars > crate::output_cap::OUTPUT_INLINE_LIMIT),
            warnings: outcome.warnings,
            confinement: status,
        };
        Ok((result, record))
    }

    /// The timeout, in seconds, of a `bash` call that asked for `requested`: the call's own,
    /// else the sandbox's default, else 300 s.
    pub fn bash_timeout(&self, requested: Option<f64>) -> Result<f64, String> {
        let seconds = requested
            .or(self.command_defaults.default_timeout)
            .unwrap_or(DEFAULT_BASH_TIMEOUT_SECONDS);
        if !seconds.is_finite() || seconds <= 0.0 {
            return Err("timeout must be a positive number of seconds".into());
        }
        Ok(seconds.min(MAX_BASH_TIMEOUT_SECONDS))
    }

    /// The `bash` result of a command another host (an ACP client's terminal) ran for this
    /// sandbox: capped and stored as a local call's output, with the same notes.
    pub fn delegated_bash_result(
        &self,
        outcome: &ish_data_plane::tool_backend::DelegatedCommandOutcome,
    ) -> Result<String, String> {
        let (mut result, _) = self.store_and_cap("bash", outcome.output.as_bytes())?;
        let mut notes = Vec::new();
        if outcome.truncated_by_host {
            notes.push("[the terminal kept only the end of the output]".to_string());
        }
        if let Some(seconds) = outcome.timed_out_after {
            notes.push(format!(
                "[timed out after {} s; stopped the command — the output above is what it printed so far]",
                format_seconds(seconds)
            ));
        } else if let Some(signal) = &outcome.signal {
            notes.push(format!(
                "[stopped by signal {signal} before it finished — the output above is what it printed so far]"
            ));
        } else if let Some(code) = outcome.exit_code.filter(|code| *code != 0) {
            notes.push(format!("[exit code {code}]"));
        } else if outcome.exit_code.is_none() {
            notes.push("[the terminal gave no exit code]".to_string());
        }
        if outcome.took_seconds >= 30.0 {
            notes.push(format!("[took {} s]", outcome.took_seconds.round() as u64));
        }
        if !notes.is_empty() {
            if !result.is_empty() && !result.ends_with('\n') {
                result.push('\n');
            }
            result.push_str(&notes.join("\n"));
        }
        Ok(result)
    }

    /// The limits every `bash` call runs under.
    pub fn bash_limits(&self) -> ProcessLimits {
        self.command_limits
            .unwrap_or_else(|| self.command_defaults.limits())
    }

    /// The sandbox a search tool runs in: rooted at the working folder when `path` lies there,
    /// else at the folder `path` names (elsewhere in the workspace, or outside it when isolated),
    /// and then the results are prefixed with that folder.
    pub(crate) fn search_root(
        &self,
        path: &str,
    ) -> Result<(LocalSandbox, String, Option<PathBuf>), String> {
        let resolved = self.read_path(if path.trim().is_empty() { "." } else { path })?;
        let working = self.working_dir();
        if let Some(relative) = ish_data_plane::paths::strip_canonical_prefix(&resolved, working) {
            let relative = Some(relative.to_string_lossy().into_owned())
                .filter(|relative| !relative.is_empty())
                .unwrap_or_else(|| ".".to_string());
            return Ok((self.rooted_at(working.to_path_buf()), relative, None));
        }
        let (dir, name) = if resolved.is_dir() {
            (resolved.clone(), ".".to_string())
        } else {
            let parent = resolved
                .parent()
                .map(Path::to_path_buf)
                .ok_or_else(|| format!("'{path}' has no parent folder."))?;
            let name = resolved
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (parent, name)
        };
        let root = ish_data_plane::paths::canonicalize(&dir).unwrap_or(dir.clone());
        Ok((self.rooted_at(root), name, Some(dir)))
    }
}

/// The text of a file after `edits`, and for each edit the changed lines with their first number; or the message that
/// says which edits do not apply. `edit` writes what this returns and a preview shows it, so both are the same.
#[allow(clippy::type_complexity)]
pub(crate) fn apply_edits(
    path: &str,
    original: &str,
    edits: &[EditSpec],
    interrupt: &Interrupt,
) -> Result<(String, Vec<(usize, String)>), String> {
    if edits.is_empty() {
        return Err("edits must hold at least one {old_string, new_string}".into());
    }
    // Inserted text takes the file's own line ending: CRLF when most of its line ends are
    // CRLF (a file with both keeps every existing line as it is), else LF as given.
    let crlf = uses_crlf(original);
    let mut text = original.to_string();
    let mut failures = Vec::new();
    let mut shown = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        let label = if edits.len() == 1 {
            "edit".to_string()
        } else {
            format!("edit {}", index + 1)
        };
        if edit.old_string.is_empty() {
            failures.push(format!("{label}: old_string is empty."));
            continue;
        }
        if let Err(refusal) = crate::hidden_text::refuse_edit(&edit.old_string, &edit.new_string) {
            failures.push(format!("{label}: {refusal}"));
            continue;
        }
        interrupt.check()?;
        let located = if crlf {
            match locate(&text, &to_crlf(&edit.old_string)) {
                Located::None => locate(&text, &edit.old_string),
                found => found,
            }
        } else {
            locate(&text, &edit.old_string)
        };
        match located {
            Located::One(start, end) => {
                let inserted = if crlf {
                    to_crlf(&edit.new_string)
                } else {
                    edit.new_string.clone()
                };
                let mut new_text = String::with_capacity(text.len());
                new_text.push_str(&text[..start]);
                new_text.push_str(&inserted);
                new_text.push_str(&text[end..]);
                shown.push(changed_lines(&new_text, start, inserted.len()));
                text = new_text;
            }
            Located::Many(count) => failures.push(format!(
                "{label}: old_string matches {count} places; add surrounding lines so it matches one."
            )),
            Located::None => failures.push(format!(
                "{label}: old_string not found. Closest lines:\n{}{}",
                closest_lines(&text, &edit.old_string),
                crate::hidden_text::why_not_found(&edit.old_string)
            )),
        }
    }
    if !failures.is_empty() {
        return Err(format!(
            "{} of {} edits failed; {path} is unchanged.\n{}",
            failures.len(),
            edits.len(),
            failures.join("\n")
        ));
    }
    Ok((text, shown))
}

/// What a file holds before a change, for a preview of it.
#[derive(Debug)]
pub(crate) enum Current {
    Missing,
    Bytes(Vec<u8>),
    /// Larger than what was asked for: its size.
    Large(u64),
    /// It is there and cannot be read.
    Unreadable(String),
}

pub(crate) fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

pub(crate) fn format_seconds(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as u64)
    } else {
        format!("{value}")
    }
}

/// The media type of the image formats `read` shows, from a file's first bytes.
pub(crate) fn image_type(head: &[u8]) -> Option<&'static str> {
    match image::guess_format(head) {
        Ok(image::ImageFormat::Png) => Some("image/png"),
        Ok(image::ImageFormat::Jpeg) => Some("image/jpeg"),
        Ok(image::ImageFormat::Gif) => Some("image/gif"),
        Ok(image::ImageFormat::WebP) => Some("image/webp"),
        _ => None,
    }
}

/// The text part, media type and base64 data of the image `bytes` read from `path`.
pub(crate) fn image_parts(
    path: &str,
    mime: &str,
    bytes: &[u8],
) -> Result<(String, String, String), String> {
    use base64::Engine as _;
    // Decoded in full so a corrupt image is a tool error, not a request the provider refuses;
    // the size cap above bounds the work.
    let decoded =
        image::load_from_memory(bytes).map_err(|e| format!("image could not be decoded: {e}"))?;
    let text = format!(
        "{path}: {mime} image, {}x{} px, {} bytes",
        decoded.width(),
        decoded.height(),
        bytes.len()
    );
    Ok((
        text,
        mime.to_string(),
        base64::engine::general_purpose::STANDARD.encode(bytes),
    ))
}

enum Located {
    One(usize, usize),
    Many(usize),
    None,
}

/// Where `needle` lies in `text`: an exact match, or when there is none, a line match that
/// ignores leading/trailing whitespace of every line, accepted only when it fits one place.
fn locate(text: &str, needle: &str) -> Located {
    let count = text.matches(needle).count();
    match count {
        1 => {
            let start = text.find(needle).unwrap_or(0);
            return Located::One(start, start + needle.len());
        }
        0 => {}
        n => return Located::Many(n),
    }
    let text_lines: Vec<&str> = text.split_inclusive('\n').collect();
    let needle_lines: Vec<&str> = needle
        .trim_matches('\n')
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    let wanted: Vec<&str> = needle_lines.iter().map(|l| l.trim()).collect();
    if wanted.iter().all(|l| l.is_empty()) || text_lines.len() < wanted.len() {
        return Located::None;
    }
    let mut hits = Vec::new();
    for i in 0..=(text_lines.len() - wanted.len()) {
        if text_lines[i..i + wanted.len()]
            .iter()
            .zip(&wanted)
            .all(|(line, want)| line.trim() == *want)
        {
            hits.push(i);
        }
    }
    match hits.len() {
        0 => Located::None,
        1 => {
            let i = hits[0];
            let start: usize = text_lines[..i].iter().map(|l| l.len()).sum();
            let mut end = start
                + text_lines[i..i + wanted.len()]
                    .iter()
                    .map(|l| l.len())
                    .sum::<usize>();
            // The matched lines end with their newline; the replacement keeps the file's shape
            // when the needle itself did not end with one.
            if !needle.ends_with('\n') && text[..end].ends_with('\n') {
                end -= 1;
                if text[..end].ends_with('\r') {
                    end -= 1;
                }
            }
            Located::One(start, end)
        }
        n => Located::Many(n),
    }
}

/// The three file lines most like the first non-empty line of `needle`, with line numbers.
fn closest_lines(text: &str, needle: &str) -> String {
    let probe = needle
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut scored: Vec<(f64, usize, &str)> = text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(i, line)| (similarity(probe, line.trim()), i + 1, line))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let lines: Vec<String> = scored
        .into_iter()
        .take(3)
        .filter(|(score, _, _)| *score > 0.0)
        .map(|(_, number, line)| {
            let shown: String = line.chars().take(200).collect();
            format!("{number}: {shown}")
        })
        .collect();
    if lines.is_empty() {
        "(no similar lines)".to_string()
    } else {
        lines.join("\n")
    }
}

/// Characters of a line (and of the probe) that [`similarity`] compares; the rest is ignored, so a
/// failed edit on a file with very long lines costs time in proportion to the file, not more.
const SIMILARITY_MAX_CHARS: usize = 1_000;

/// Dice coefficient over character bigrams of the first [`SIMILARITY_MAX_CHARS`] characters,
/// counted as multisets (linear in the length).
fn similarity(a: &str, b: &str) -> f64 {
    let bigrams = |s: &str| -> std::collections::HashMap<(char, char), usize> {
        let chars: Vec<char> = s
            .chars()
            .take(SIMILARITY_MAX_CHARS)
            .flat_map(char::to_lowercase)
            .collect();
        let mut counts = std::collections::HashMap::new();
        for w in chars.windows(2) {
            *counts.entry((w[0], w[1])).or_insert(0) += 1;
        }
        counts
    };
    let (x, y) = (bigrams(a), bigrams(b));
    let (x_len, y_len): (usize, usize) = (x.values().sum(), y.values().sum());
    if x_len == 0 || y_len == 0 {
        return if a.eq_ignore_ascii_case(b) { 1.0 } else { 0.0 };
    }
    let shared: usize = x
        .iter()
        .map(|(g, n)| (*n).min(y.get(g).copied().unwrap_or(0)))
        .sum();
    2.0 * shared as f64 / (x_len + y_len) as f64
}

#[cfg(test)]
mod read_cost_tests {
    #[test]
    fn a_device_name_with_a_colon_is_recognised() {
        for name in ["NUL:", "con:", "COM1:", "nul:stream", "LPT1.txt:x"] {
            assert!(super::windows_device_name(name).is_some(), "{name}");
        }
        for name in ["C:", "notes:x", "console:"] {
            assert_eq!(super::windows_device_name(name), None, "{name}");
        }
    }

    /// A `byte_offset` past the end of line `offset` is refused instead of starting in a later
    /// line (or past the end of the file) numbered `offset`.
    #[test]
    fn a_byte_offset_past_the_end_of_its_line_is_refused() {
        let page = |offset, byte_offset| {
            super::read_page(
                std::io::Cursor::new(b"ab\ncd\n".to_vec()),
                "f",
                offset,
                10,
                byte_offset,
            )
        };
        assert_eq!(page(2, 1).unwrap(), "2: d");
        assert_eq!(
            page(1, 3).unwrap_err(),
            "byte_offset 3 is past the end of line 1 of 'f' (2 bytes)."
        );
        for (offset, byte_offset) in [(1, 50), (2, 9), (1, usize::MAX), (2, usize::MAX)] {
            assert_eq!(
                page(offset, byte_offset).unwrap_err(),
                format!("byte_offset {byte_offset} is past the end of 'f' (6 bytes).")
            );
        }
    }

    /// An offset too large to be checked byte by byte is still refused when the line is shorter.
    #[test]
    fn a_large_byte_offset_past_the_end_of_its_line_is_refused() {
        let big = super::BYTE_OFFSET_CHECKED_BYTES + 1000;
        let page = |text: Vec<u8>| {
            super::read_page(std::io::Cursor::new(text), "f", 1, 10, big).unwrap_err()
        };
        let mut short = b"ab\n".to_vec();
        short.resize(big + 100, b'x');
        assert!(page(short).ends_with("line 1 of 'f' (2 bytes)."));
        let mut long = vec![b'x'; big + 100];
        let end = big - 1000;
        long[end] = b'\n';
        assert!(page(long).ends_with(&format!("(at most {end} bytes).")));
    }

    /// An image larger than any provider accepts is refused before it is read.
    #[test]
    fn an_image_over_the_provider_limit_is_refused() {
        let work = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(work.path().join("big.png")).unwrap();
        std::io::Write::write_all(&mut &file, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap();
        file.set_len(30 * 1024 * 1024).unwrap();
        let sandbox = crate::os_sandbox::LocalSandbox::new(work.path().to_str().unwrap());
        let error = sandbox.tool_read_image("big.png").unwrap_err();
        assert!(error.contains("images over 20971520 bytes"), "{error}");
    }

    /// The closest-lines hint of a failed edit costs time in proportion to the file: a file of
    /// one very long line answers at once (comparing it whole took minutes).
    #[test]
    fn closest_lines_of_a_very_long_line_is_linear() {
        let line = "abcdefghij".repeat(2_000_000);
        let hint = super::closest_lines(&line, &format!("abcdefghij{}", "0123456789".repeat(500)));
        assert!(hint.starts_with("1: abcdefghij"), "{}", &hint[..40]);
        assert_eq!(super::similarity("hello world", "hello world"), 1.0);
        assert_eq!(super::similarity("ab", "cd"), 0.0);
        // Repeated bigrams count as often as both sides have them.
        assert_eq!(super::similarity("aaa", "aa"), 2.0 * 1.0 / 3.0);
    }
}

/// The whole lines of `text` that hold the `len` bytes inserted at `start`, with their numbers;
/// `(number, "")` when the edit removed text.
fn changed_lines(text: &str, start: usize, len: usize) -> (usize, String) {
    let first_line = text[..start].matches('\n').count() + 1;
    if len == 0 {
        return (first_line, String::new());
    }
    let line_start = text[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let mut end = (start + len).min(text.len());
    if end > start && text[..end].ends_with('\n') {
        end -= 1;
    }
    let line_end = text[end..]
        .find('\n')
        .map(|i| end + i)
        .unwrap_or(text.len());
    (first_line, text[line_start..line_end].to_string())
}

/// "Edited PATH (N edits)." plus the changed lines, the whole at most 800 characters.
pub(crate) fn edit_summary(path: &str, count: usize, shown: &[(usize, String)]) -> String {
    let head = if count == 1 {
        format!("Edited {path}.")
    } else {
        format!("Edited {path} ({count} edits).")
    };
    let mut body = String::new();
    for (first_line, new_text) in shown {
        if new_text.is_empty() {
            body.push_str(&format!("{first_line}: (removed)\n"));
            continue;
        }
        for (i, line) in new_text.trim_end_matches('\n').split('\n').enumerate() {
            body.push_str(&format!("{}: {}\n", first_line + i, line));
        }
    }
    let budget =
        EDIT_RESULT_MAX_CHARS.saturating_sub(head.chars().count() + "\nChanged lines:\n".len() + 2);
    let mut excerpt: String = body.trim_end().chars().take(budget).collect();
    if body.trim_end().chars().count() > budget {
        excerpt.pop();
        excerpt.push('…');
    }
    if excerpt.is_empty() {
        head
    } else {
        format!("{head}\nChanged lines:\n{excerpt}")
    }
}

/// How a file tool opens a file.
#[derive(Clone, Copy)]
enum Access {
    Read,
    ReadWrite,
    /// Write only (Unix: a write-only file can be written; Windows also reads, for the file's
    /// attributes and security).
    Write,
}

impl Access {
    /// (read, write, create)
    fn flags(self) -> (bool, bool, bool) {
        match self {
            Access::Read => (true, false, false),
            Access::ReadWrite => (true, true, false),
            Access::Write => (cfg!(windows), true, false),
        }
    }
}

/// Why `open_regular` returned no file.
enum OpenFailure {
    Io(std::io::Error),
    Directory,
    /// Not a regular file: what it is.
    Special(&'static str),
}

impl OpenFailure {
    /// Why `resolved` could not be opened. Windows opens no folder as a file, and calls that a denied access.
    fn of(error: std::io::Error, resolved: &Path) -> Self {
        if error.kind() == std::io::ErrorKind::PermissionDenied && resolved.is_dir() {
            return OpenFailure::Directory;
        }
        OpenFailure::Io(error)
    }

    /// The tool error; `verb` is "read" or "write".
    fn message(self, path: &str, verb: &str) -> String {
        match self {
            OpenFailure::Io(e) if verb == "read" && e.kind() == std::io::ErrorKind::NotFound => {
                format!("'{path}' not found.")
            }
            OpenFailure::Io(e) => format!("could not {verb} '{path}': {e}"),
            OpenFailure::Directory if verb == "read" => {
                format!("'{path}' is a directory; use ls or glob.")
            }
            OpenFailure::Directory => format!("'{path}' is a directory."),
            OpenFailure::Special(kind) => {
                format!(
                    "'{path}' is {kind}, not a regular file; only regular files can be {verb}.",
                    verb = if verb == "read" { "read" } else { "written" }
                )
            }
        }
    }
}

/// What a file that is neither a regular file nor a folder is, for an error message.
fn special_kind(file_type: &std::fs::FileType) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if file_type.is_fifo() {
            return "a FIFO";
        }
        if file_type.is_socket() {
            return "a socket";
        }
        if file_type.is_char_device() {
            return "a character device";
        }
        if file_type.is_block_device() {
            return "a block device";
        }
    }
    if file_type.is_symlink() {
        return "a link";
    }
    "a special file"
}

/// Fills `buf` from `reader` until it is full or the reader ends; the number of bytes read.
fn read_up_to(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// A reader that fails once its call is interrupted, so a long scan stops at its next read.
pub(crate) struct InterruptibleReader<R> {
    pub(crate) inner: R,
    pub(crate) interrupt: Interrupt,
}

impl<R: Read> Read for InterruptibleReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.interrupt.is_interrupted() {
            return Err(std::io::Error::other(CANCELLED_MESSAGE));
        }
        self.inner.read(buf)
    }
}

impl<R: Seek> Seek for InterruptibleReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// The steps of a replace where a test hook (cargo feature `test-hooks`) may look at the files or
/// make the step fail. Without the feature the steps do nothing.
mod replace_hooks {
    use std::path::Path;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ReplaceStep {
        /// Before the target's folder is opened (an error is a failed open); the path is the
        /// target's.
        Folder,
        /// Before the new file is created (an error is a failed creation).
        Create,
        /// The new file holds the content, before it gets the target's owner, group and mode.
        Written,
        /// Before the new file gets the target's mode (an error is a refused mode change).
        Mode,
        /// The new file was given the target's mode, before it is checked (Unix).
        #[cfg(unix)]
        ModeSet,
        /// Before the new file is renamed over the target (an error is a failed rename).
        Rename,
        /// Windows: the new file holds the content, before its delete-on-close mark is cleared (an
        /// error is a failed clear).
        #[cfg(windows)]
        KeepOnClose,
        /// An in-place write emptied the target (an error is a failed write of the content); the
        /// path is the one the tool was given.
        InPlaceTruncated,
    }

    /// Called with the step and the file it concerns: the new file, or the target for
    /// `InPlaceTruncated`.
    #[cfg(feature = "test-hooks")]
    pub type ReplaceHook =
        std::sync::Arc<dyn Fn(ReplaceStep, &Path) -> std::io::Result<()> + Send + Sync>;

    #[cfg(feature = "test-hooks")]
    static HOOK: parking_lot::Mutex<Option<ReplaceHook>> = parking_lot::Mutex::new(None);

    /// Installs (or with `None` removes) the hook every replace calls at its steps.
    #[cfg(feature = "test-hooks")]
    pub fn set_replace_hook(hook: Option<ReplaceHook>) {
        *HOOK.lock() = hook;
    }

    #[cfg_attr(not(feature = "test-hooks"), allow(unused_variables))]
    pub(super) fn at(step: ReplaceStep, path: &Path) -> std::io::Result<()> {
        #[cfg(feature = "test-hooks")]
        {
            // Called without the lock held, so a slow hook does not hold up other replaces.
            let hook = HOOK.lock().clone();
            if let Some(hook) = hook {
                return hook(step, path);
            }
        }
        Ok(())
    }
}

#[cfg(not(feature = "test-hooks"))]
use replace_hooks::ReplaceStep;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use replace_hooks::{set_replace_hook, ReplaceHook, ReplaceStep};

/// Whether `e`, from making the new file of a replace, opening its folder or renaming it, is a
/// refusal of that step the target itself may not share (permissions, a read-only folder or
/// mount, a busy or bind-mounted file, another device, a name the file system cannot take, an
/// unsupported call), so writing the target in place may still work. Out-of-space, quota, I/O,
/// memory and unknown errors are not: an in-place write would empty the target and then most
/// likely fail the same way.
fn refused(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    if matches!(
        e.kind(),
        PermissionDenied
            | ReadOnlyFilesystem
            | ResourceBusy
            | ExecutableFileBusy
            | CrossesDevices
            | NotFound
            | InvalidFilename
            | Unsupported
    ) {
        return true;
    }
    #[cfg(unix)]
    let refusals: &[i32] = &[
        libc::EACCES,
        libc::EPERM,
        libc::EROFS,
        libc::EBUSY,
        libc::ETXTBSY,
        libc::EXDEV,
        libc::ENOENT,
        libc::ENAMETOOLONG,
        libc::ENOTSUP,
        libc::EOPNOTSUPP,
    ];
    // Access denied, file or path not found, not the same device, write-protected, sharing and
    // lock violations, not supported, invalid name, name too long, privilege not held.
    #[cfg(windows)]
    let refusals: &[i32] = &[5, 2, 3, 17, 19, 32, 33, 50, 123, 206, 1314];
    #[cfg(not(any(unix, windows)))]
    let refusals: &[i32] = &[];
    e.raw_os_error()
        .is_some_and(|code| refusals.contains(&code))
}

/// How [`Carried::give`] went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Given {
    All,
    /// All but the group, which the user is not in: the new file has another one, which may do
    /// nothing with it, others no more than both could before, and it has no set-id bits.
    OtherGroup,
    /// It could not be given: the new file must not take the place.
    Not,
}

/// What a file carries besides its bytes (owner, permissions, access lists, attributes), so that a
/// new file can take its place without anyone gaining access to it. As for a replace by `write`
/// and `edit`, a file whose place a new one cannot take is told instead; but a group the caller is
/// not in does not stand in the way, since those can write in place and a replace cannot: the new
/// file has its own group then, which may do nothing with it ([`Given::OtherGroup`]).
pub struct Carried {
    #[cfg(unix)]
    metadata: std::fs::Metadata,
    #[cfg(unix)]
    attributes: Vec<unix_replace::Attribute>,
    #[cfg(windows)]
    security: windows_replace::Security,
}

impl Carried {
    /// What `file` carries, or why a new file cannot take its place.
    pub fn of(file: &std::fs::File) -> Result<Self, String> {
        if link_count(file).map_err(|e| format!("it cannot be looked at: {e}"))? > 1 {
            return Err("it has other names (hard links)".into());
        }
        const OWN: &str =
            "it has an owner, access list or attribute that a new file cannot be given";
        #[cfg(unix)]
        {
            let metadata = file
                .metadata()
                .map_err(|e| format!("it cannot be looked at: {e}"))?;
            let attributes = unix_replace::target_attributes(file, &metadata, true).ok_or(OWN)?;
            Ok(Self {
                metadata,
                attributes,
            })
        }
        #[cfg(windows)]
        {
            let security = windows_replace::target_security(file).ok_or(OWN)?;
            Ok(Self { security })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = OWN;
            Ok(Self {})
        }
    }

    /// Gives the written new file at `path` all of it, with the permission bits `mode` (Unix).
    /// Its mode is set once: it is never more open than `mode` on the way there. On Windows `new`
    /// must be open for `WRITE_DAC` and `WRITE_OWNER` too.
    pub fn give(&self, new: &std::fs::File, path: &Path, mode: u32) -> Given {
        #[cfg(unix)]
        {
            let mode = Some(mode);
            match unix_replace::reproduce(new, path, &self.metadata, &self.attributes, true, mode) {
                None => Given::Not,
                Some(false) => Given::All,
                Some(true) => Given::OtherGroup,
            }
        }
        #[cfg(windows)]
        {
            let _ = (path, mode);
            if windows_replace::same_security(new, &self.security) {
                Given::All
            } else {
                Given::Not
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (new, path, mode);
            Given::All
        }
    }
}

/// How many names (hard links) the file has.
fn link_count(file: &std::fs::File) -> std::io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(file.metadata()?.nlink())
    }
    #[cfg(windows)]
    {
        windows_replace::link_count(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok(1)
    }
}

/// The last part of the name of the new file a replace writes (`.<name>.<id>.ish-tmp`).
const TEMP_SUFFIX: &str = "ish-tmp";
/// Bytes of the target's name the new file's name keeps, so the target's name may be as long as
/// the file system allows (255 bytes, 143 on eCryptfs) and the new file's name still fits.
const TEMP_NAME_MAX_PREFIX: usize = 40;
/// How much older than a replace's own new file another one must be before the replace removes
/// it as left by a crash. A replace in progress writes, then renames within seconds.
const STALE_TEMP_AGE: Duration = Duration::from_secs(600);
/// Folders with more entries than this are not searched for new files left by a crash, so a
/// replace in a very large folder does not list all of it.
const STALE_TEMP_SCAN_ENTRIES: usize = 4096;

/// `.<name>.`, the name cut to at most [`TEMP_NAME_MAX_PREFIX`] bytes.
fn temp_prefix(name: &std::ffi::OsStr) -> String {
    let name = name.to_string_lossy();
    let mut end = name.len().min(TEMP_NAME_MAX_PREFIX);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!(".{}.", &name[..end])
}

/// The name of the new file a replace of `target` writes: [`temp_prefix`], the 12 characters of
/// `random`, 12 that are computed from it and the whole target name, and the suffix. The computed
/// part tells the file from one of the user's and from that of a target with the same prefix.
#[doc(hidden)]
pub fn temp_name(target: &std::ffi::OsStr, random: &str) -> String {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash.update(random.as_bytes());
    hash.update(target.as_encoded_bytes());
    let check: String = hash
        .finalize()
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{}{random}{check}.{TEMP_SUFFIX}", temp_prefix(target))
}

/// Whether `name` is a new file of a replace of `target`.
fn is_temp_of(name: &str, target: &std::ffi::OsStr) -> bool {
    name.strip_prefix(&temp_prefix(target))
        .and_then(|rest| rest.get(..12))
        .is_some_and(|random| name == temp_name(target, random))
}

/// Removes the regular files of `dir` a crashed replace of the same target left: named like its
/// new files and at least [`STALE_TEMP_AGE`] older than `own`, this replace's new file, both
/// times read from the file system (so a server clock far from ours changes nothing; when either
/// time cannot be read, nothing is removed). A folder of more than [`STALE_TEMP_SCAN_ENTRIES`]
/// entries is not searched. Errors are ignored.
fn remove_stale_temps(dir: &cap_std::fs::Dir, target: &std::ffi::OsStr, own: &std::fs::File) {
    let Ok(now) = own.metadata().and_then(|metadata| metadata.modified()) else {
        return;
    };
    let Ok(entries) = dir.entries() else {
        return;
    };
    let mut stale = Vec::new();
    for (seen, entry) in entries.enumerate() {
        if seen >= STALE_TEMP_SCAN_ENTRIES {
            return;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if is_temp_of(name, target) {
            stale.push(name.to_string());
        }
    }
    for name in stale {
        let old = dir.symlink_metadata(&name).is_ok_and(|metadata| {
            metadata.is_file()
                && metadata
                    .modified()
                    .ok()
                    .and_then(|modified| now.duration_since(modified.into_std()).ok())
                    .is_some_and(|age| age >= STALE_TEMP_AGE)
        });
        if old {
            let _ = dir.remove_file(&name);
        }
    }
}

/// The new file of a replace: removed unless it is renamed over the target.
struct TempFile {
    file: std::fs::File,
}

impl TempFile {
    /// Creates `temp` in `dir`, never following a link and failing when it exists: 0600 when it
    /// replaces an existing target, else the default mode.
    #[cfg(unix)]
    fn create(dir: &cap_std::fs::Dir, temp: &str, replaces: bool) -> std::io::Result<Self> {
        use cap_std::fs::OpenOptionsExt;
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        if replaces {
            options.mode(0o600);
        }
        Ok(Self {
            file: dir.open_with(temp, &options)?.into_std(),
        })
    }

    /// Creates `temp` in `dir` with the target's security descriptor when it replaces one (else
    /// the folder's), opened by no one else while this handle lives, and marked to be deleted
    /// when the handle closes, so a crash before the rename leaves nothing behind.
    #[cfg(windows)]
    fn create(
        dir: &cap_std::fs::Dir,
        temp: &str,
        target: Option<&windows_replace::Security>,
    ) -> std::io::Result<Self> {
        let file = windows_replace::create_new(dir, temp, target)?;
        if let Err(e) = windows_replace::set_delete(&file, true) {
            drop(file);
            let _ = dir.remove_file(temp);
            return Err(e);
        }
        Ok(Self { file })
    }

    /// Removes the file. Windows: through its handle, which may delete it whatever its DACL says.
    fn discard(self, dir: &cap_std::fs::Dir, temp: &str) {
        #[cfg(windows)]
        if windows_replace::set_delete(&self.file, true).is_ok() {
            return;
        }
        drop(self.file);
        let _ = dir.remove_file(temp);
    }

    /// Renames the file over `name` (closed first on Unix; through its handle on Windows); when
    /// that fails the file is removed.
    fn rename(
        self,
        dir: &cap_std::fs::Dir,
        temp: &str,
        name: &std::ffi::OsStr,
    ) -> std::io::Result<()> {
        // The mark set at creation is cleared first: a file renamed while still marked would be
        // deleted, under the target's name, when the handle closes.
        #[cfg(windows)]
        let renamed = ish_data_plane::paths::while_refused(
            true,
            ish_data_plane::paths::REPLACE_WAIT,
            || {
                dir.metadata(name)
                    .is_ok_and(|found| found.is_dir() || found.permissions().readonly())
            },
            || windows_replace::rename(&self.file, dir, name),
        );
        #[cfg(not(windows))]
        let renamed = {
            drop(self.file);
            dir.rename(temp, dir, name)
        };
        if renamed.is_err() {
            #[cfg(windows)]
            self.discard(dir, temp);
            #[cfg(not(windows))]
            let _ = dir.remove_file(temp);
        }
        renamed
    }
}

/// Unix: what a new file must reproduce to replace a target.
#[cfg(unix)]
mod unix_replace {
    use super::{replace_hooks, ReplaceStep};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;

    /// An extended attribute (name, value).
    pub(super) type Attribute = (Vec<u8>, Vec<u8>);

    fn effective_uid() -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }

    /// Whether this process may give a file the group `gid`: root, or a member.
    fn in_group(gid: u32) -> bool {
        // SAFETY: getegid has no preconditions; getgroups is first asked for the count, then
        // given a buffer of that many entries.
        unsafe {
            if libc::getegid() == gid {
                return true;
            }
            let count = libc::getgroups(0, std::ptr::null_mut());
            let mut groups = vec![0 as libc::gid_t; count.max(0) as usize];
            let got = libc::getgroups(count, groups.as_mut_ptr());
            groups.truncate(got.max(0) as usize);
            groups.contains(&gid)
        }
    }

    /// The permission bits for a file that cannot have the group `mode` was meant for: the new
    /// group may do nothing, others only what both the old group and others could (who was in the
    /// old group counts among the others now), and no set-id bit.
    pub(super) fn without_group(mode: u32) -> u32 {
        (mode & 0o1700) | (mode & (mode >> 3) & 0o007)
    }

    /// The extended attributes of the target (read through `file`, the descriptor the tool
    /// checked) a new file must carry to replace it, or `None` when it cannot: the target belongs
    /// to another user or (unless the caller may give the new file its own group instead) to a
    /// group the caller is not in (only root could hand the new file over, so it would be written
    /// twice), carries an attribute other than an SELinux label (a
    /// POSIX ACL, file capabilities, a macOS ACL or quarantine, user data: a new file never gets
    /// them), or its attributes cannot be read.
    pub(super) fn target_attributes(
        file: &std::fs::File,
        metadata: &std::fs::Metadata,
        may_change_group: bool,
    ) -> Option<Vec<Attribute>> {
        let euid = effective_uid();
        if euid != 0 && (metadata.uid() != euid || !(may_change_group || in_group(metadata.gid())))
        {
            return None;
        }
        let attributes = xattr::of_file(file).ok()?;
        attributes
            .iter()
            .all(|(name, _)| name.as_slice() == b"security.selinux")
            .then_some(attributes)
    }

    /// Gives the written new file the target's owner and group, checks its extended attributes
    /// equal `attributes` while it is still 0600, then gives it the target's permission bits
    /// (set-user and set-group-ID bits only for root, as an in-place write by anyone else clears
    /// them) and checks it has them. False when any of that fails: the caller writes the target
    /// in place. With `may_change_group`, a group that cannot be given is no failure: the file
    /// keeps the one it was made with, and the permissions are narrowed ([`without_group`]).
    pub(super) fn reproduce(
        file: &std::fs::File,
        temp: &Path,
        metadata: &std::fs::Metadata,
        attributes: &[Attribute],
        may_change_group: bool,
        wanted: Option<u32>,
    ) -> Option<bool> {
        // Owner and group first (a change of owner clears set-id bits), the mode last. Each is
        // checked on the file itself, not by the call's result.
        let _ = std::os::unix::fs::fchown(file, Some(metadata.uid()), Some(metadata.gid()));
        let regrouped = match file.metadata() {
            Ok(now) if now.uid() != metadata.uid() => return None,
            Ok(now) => now.gid() != metadata.gid(),
            Err(_) => return None,
        };
        if regrouped && !may_change_group {
            return None;
        }
        // Before the mode widens it: a new file the folder gave an ACL is never readable beyond
        // its owner.
        if !xattr::of_file(file).is_ok_and(|now| now == attributes) {
            return None;
        }
        // a mode that is asked for is the user's own file's; one that is taken over from the file
        // that is replaced loses its set-id bits, as a write by another than root would
        let mut mode = wanted.unwrap_or_else(|| {
            let mode = metadata.mode() & 0o7777;
            if effective_uid() == 0 {
                mode
            } else {
                mode & !0o6000
            }
        });
        if regrouped {
            mode = without_group(mode);
        }
        let moded = replace_hooks::at(ReplaceStep::Mode, temp)
            .and_then(|()| file.set_permissions(std::fs::Permissions::from_mode(mode)))
            .and_then(|()| replace_hooks::at(ReplaceStep::ModeSet, temp));
        // Some mounts accept a mode change and ignore it.
        let kept = moded.is_ok() && file.metadata().is_ok_and(|now| now.mode() & 0o7777 == mode);
        kept.then_some(regrouped)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod xattr {
        use super::Attribute;
        use std::ffi::{CStr, CString};
        use std::os::unix::io::AsRawFd;

        /// Attributes the kernel sets on every new file for its own bookkeeping, never for access.
        #[cfg(target_os = "macos")]
        const IGNORED: &[&[u8]] = &[b"com.apple.provenance"];
        #[cfg(target_os = "linux")]
        const IGNORED: &[&[u8]] = &[];

        /// Every extended attribute of `file` (and on macOS its extended ACL, as
        /// `(extended ACL)`), sorted.
        pub(super) fn of_file(file: &std::fs::File) -> std::io::Result<Vec<Attribute>> {
            let fd = file.as_raw_fd();
            let names = match sized(|buf, len| list(fd, buf, len)) {
                Ok(names) => names,
                Err(e) if unsupported(&e) => Vec::new(),
                Err(e) => return Err(e),
            };
            let mut attributes = Vec::new();
            for name in names.split(|b| *b == 0).filter(|name| !name.is_empty()) {
                if IGNORED.contains(&name) {
                    continue;
                }
                let key = CString::new(name)?;
                let value = sized(|buf, len| get(fd, &key, buf, len))?;
                attributes.push((name.to_vec(), value));
            }
            #[cfg(target_os = "macos")]
            if let Some(text) = acl_text(fd)? {
                attributes.push((b"(extended ACL)".to_vec(), text));
            }
            attributes.sort();
            Ok(attributes)
        }

        fn unsupported(e: &std::io::Error) -> bool {
            matches!(e.raw_os_error(), Some(code) if code == libc::ENOTSUP || code == libc::EOPNOTSUPP)
        }

        /// The bytes a list or get call returns, asking for the size first.
        fn sized(mut call: impl FnMut(*mut u8, usize) -> isize) -> std::io::Result<Vec<u8>> {
            loop {
                let size = call(std::ptr::null_mut(), 0);
                if size < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut buf = vec![0u8; size as usize];
                if buf.is_empty() {
                    return Ok(buf);
                }
                let got = call(buf.as_mut_ptr(), buf.len());
                if got >= 0 {
                    buf.truncate(got as usize);
                    return Ok(buf);
                }
                let e = std::io::Error::last_os_error();
                // It grew between the two calls: ask again.
                if e.raw_os_error() != Some(libc::ERANGE) {
                    return Err(e);
                }
            }
        }

        fn list(fd: libc::c_int, buf: *mut u8, len: usize) -> isize {
            let buf = buf.cast::<libc::c_char>();
            // SAFETY: `buf` is null with length 0 or holds `len` bytes; `fd` is open.
            unsafe {
                #[cfg(target_os = "linux")]
                {
                    libc::flistxattr(fd, buf, len)
                }
                #[cfg(target_os = "macos")]
                {
                    libc::flistxattr(fd, buf, len, 0)
                }
            }
        }

        fn get(fd: libc::c_int, name: &CStr, buf: *mut u8, len: usize) -> isize {
            let buf = buf.cast::<libc::c_void>();
            // SAFETY: as for `list`; the name is NUL-terminated.
            unsafe {
                #[cfg(target_os = "linux")]
                {
                    libc::fgetxattr(fd, name.as_ptr(), buf, len)
                }
                #[cfg(target_os = "macos")]
                {
                    libc::fgetxattr(fd, name.as_ptr(), buf, len, 0, 0)
                }
            }
        }

        #[cfg(target_os = "macos")]
        const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;

        #[cfg(target_os = "macos")]
        extern "C" {
            fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
            fn acl_to_text(acl: *mut libc::c_void, len: *mut libc::ssize_t) -> *mut libc::c_char;
            fn acl_free(object: *mut libc::c_void) -> libc::c_int;
        }

        /// The extended ACL as text, `None` when there is none.
        #[cfg(target_os = "macos")]
        fn acl_text(fd: libc::c_int) -> std::io::Result<Option<Vec<u8>>> {
            // SAFETY: an open descriptor; every object the calls return is freed once.
            unsafe {
                let acl = acl_get_fd_np(fd, ACL_TYPE_EXTENDED);
                if acl.is_null() {
                    let e = std::io::Error::last_os_error();
                    return match e.raw_os_error() {
                        Some(libc::ENOENT) => Ok(None),
                        _ if unsupported(&e) => Ok(None),
                        _ => Err(e),
                    };
                }
                let mut len: libc::ssize_t = 0;
                let text = acl_to_text(acl, &mut len);
                let result = if text.is_null() {
                    Err(std::io::Error::last_os_error())
                } else {
                    let bytes = CStr::from_ptr(text).to_bytes().to_vec();
                    acl_free(text.cast());
                    Ok(Some(bytes))
                };
                acl_free(acl);
                result
            }
        }
    }

    /// Elsewhere no extended attributes are read.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    mod xattr {
        use super::Attribute;

        pub(super) fn of_file(_: &std::fs::File) -> std::io::Result<Vec<Attribute>> {
            Ok(Vec::new())
        }
    }
}

/// Windows: the new file of a replace, created, checked and renamed through handles.
#[cfg(windows)]
pub(crate) mod windows_replace {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};

    type Handle = *mut c_void;

    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const LABEL_SECURITY_INFORMATION: u32 = 0x0000_0010;
    const SE_DACL_AUTO_INHERIT_REQ: u16 = 0x0100;
    const SE_DACL_AUTO_INHERITED: u16 = 0x0400;
    const SE_DACL_PROTECTED: u16 = 0x1000;
    const DELETE: u32 = 0x0001_0000;
    const WRITE_DAC: u32 = 0x0004_0000;
    const WRITE_OWNER: u32 = 0x0008_0000;
    const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
    const FILE_CREATE: u32 = 2;
    const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
    const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
    const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
    /// FILE_INFORMATION_CLASS FileRenameInformation.
    const FILE_RENAME_INFORMATION: i32 = 10;
    /// FILE_INFORMATION_CLASS FileRenameInformationEx, and its flags: replace an existing file,
    /// with POSIX semantics (the target may be open, as the tool's own handle on it is).
    const FILE_RENAME_INFORMATION_EX: i32 = 65;
    const FILE_RENAME_REPLACE_IF_EXISTS: u32 = 0x1;
    const FILE_RENAME_POSIX_SEMANTICS: u32 = 0x2;
    /// FILE_INFO_BY_HANDLE_CLASS FileDispositionInfo and FileStreamInfo.
    const FILE_DISPOSITION_INFO: i32 = 4;
    const FILE_STREAM_INFO: i32 = 7;
    const ERROR_MORE_DATA: i32 = 234;
    const ERROR_HANDLE_EOF: i32 = 38;

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root_directory: Handle,
        object_name: *mut UnicodeString,
        attributes: u32,
        security_descriptor: *mut c_void,
        security_quality_of_service: *mut c_void,
    }

    #[repr(C)]
    struct IoStatusBlock {
        status: usize,
        information: usize,
    }

    /// FILE_RENAME_INFORMATION up to its name, which follows `file_name_length`.
    #[repr(C)]
    struct RenameInfo {
        replace_if_exists: u32,
        root_directory: Handle,
        file_name_length: u32,
    }

    #[link(name = "ntdll")]
    extern "system" {
        #[allow(clippy::too_many_arguments)]
        fn NtCreateFile(
            handle: *mut Handle,
            access: u32,
            attributes: *const ObjectAttributes,
            io_status: *mut IoStatusBlock,
            allocation_size: *const i64,
            file_attributes: u32,
            share_access: u32,
            disposition: u32,
            options: u32,
            ea_buffer: *const c_void,
            ea_length: u32,
        ) -> i32;
        fn NtSetInformationFile(
            file: Handle,
            io_status: *mut IoStatusBlock,
            information: *const c_void,
            length: u32,
            class: i32,
        ) -> i32;
        fn RtlNtStatusToDosError(status: i32) -> u32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn GetKernelObjectSecurity(
            handle: Handle,
            requested: u32,
            descriptor: *mut c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorOwner(
            descriptor: *const c_void,
            owner: *mut *mut c_void,
            defaulted: *mut i32,
        ) -> i32;
        fn GetSecurityDescriptorDacl(
            descriptor: *const c_void,
            present: *mut i32,
            dacl: *mut *mut c_void,
            defaulted: *mut i32,
        ) -> i32;
        fn GetSecurityDescriptorSacl(
            descriptor: *const c_void,
            present: *mut i32,
            sacl: *mut *mut c_void,
            defaulted: *mut i32,
        ) -> i32;
        fn GetSecurityDescriptorControl(
            descriptor: *const c_void,
            control: *mut u16,
            revision: *mut u32,
        ) -> i32;
        fn GetLengthSid(sid: *const c_void) -> u32;
        fn SetKernelObjectSecurity(
            handle: Handle,
            information: u32,
            descriptor: *const c_void,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn SetFileInformationByHandle(
            file: Handle,
            class: i32,
            information: *const c_void,
            size: u32,
        ) -> i32;
        fn GetFileInformationByHandleEx(
            file: Handle,
            class: i32,
            information: *mut c_void,
            size: u32,
        ) -> i32;
        fn GetFileInformationByHandle(file: Handle, information: *mut u32) -> i32;
    }

    /// The error of a failed NT call.
    fn nt_error(status: i32) -> std::io::Error {
        // SAFETY: converts a status code; no preconditions.
        let code = unsafe { RtlNtStatusToDosError(status) };
        std::io::Error::from_raw_os_error(code as i32)
    }

    /// Whether the NT calls would take `name` differently from a Win32 path: a trailing dot or
    /// space (dropped by Win32), or a `:` (a stream).
    pub(super) fn literal_name_differs(name: &std::ffi::OsStr) -> bool {
        let name = name.to_string_lossy();
        name.ends_with('.') || name.ends_with(' ') || name.contains(':')
    }

    /// How many names the file has.
    pub(super) fn link_count(file: &std::fs::File) -> std::io::Result<u64> {
        Ok(u64::from(information(file)?[10]))
    }

    /// The volume the file is on and its number there: the same for each of its names, another for another file.
    pub(crate) fn file_id(file: &std::fs::File) -> std::io::Result<(u64, u64)> {
        let info = information(file)?;
        Ok((
            u64::from(info[7]),
            u64::from(info[11]) << 32 | u64::from(info[12]),
        ))
    }

    /// BY_HANDLE_FILE_INFORMATION as its 13 DWORDs: the volume's number the 8th, the number of links the 11th,
    /// the file's number the last two.
    fn information(file: &std::fs::File) -> std::io::Result<[u32; 13]> {
        let mut info = [0u32; 13];
        // SAFETY: an open handle and a buffer of the structure's size.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(info)
    }

    /// A security descriptor (self-relative) in a buffer aligned for it.
    struct Descriptor {
        descriptor: Vec<u64>,
        /// What it holds: owner and DACL, and the mandatory label when it could be read.
        information: u32,
    }

    /// The target's security: what the new file must end up with, and its DACL alone, for
    /// creating the new file.
    pub(super) struct Security {
        full: Descriptor,
        dacl: Descriptor,
    }

    /// The owner, DACL and (when readable) mandatory label of the file behind `handle`.
    fn security_of(handle: Handle, information: u32) -> std::io::Result<Descriptor> {
        let mut needed = 0u32;
        // SAFETY: an open handle; a null buffer of length 0 asks for the size only.
        unsafe {
            GetKernelObjectSecurity(handle, information, std::ptr::null_mut(), 0, &mut needed)
        };
        if needed == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut descriptor = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: the buffer holds at least `needed` bytes.
        let read = unsafe {
            GetKernelObjectSecurity(
                handle,
                information,
                descriptor.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if read == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Descriptor {
            descriptor,
            information,
        })
    }

    /// The target's security as the new file must reproduce it, or `None` when a new file
    /// cannot carry everything the target has: an attribute other than archive (read-only,
    /// hidden, system, encrypted, compressed, sparse, not indexed, ...), an alternate data stream
    /// (`Zone.Identifier`, the Mark of the Web, among others), or a security descriptor that
    /// cannot be read.
    pub(super) fn target_security(file: &std::fs::File) -> Option<Security> {
        let attributes = file.metadata().ok()?.file_attributes();
        if attributes & !(FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_NORMAL) != 0 {
            return None;
        }
        if stream_count(file).ok()? != 1 {
            return None;
        }
        let handle = file.as_raw_handle();
        let full = security_of(
            handle,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION,
        )
        .or_else(|_| {
            security_of(
                handle,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            )
        })
        .ok()?;
        let dacl = security_of(handle, DACL_SECURITY_INFORMATION).ok()?;
        Some(Security { full, dacl })
    }

    /// The number of data streams of the file (1: only its content).
    fn stream_count(file: &std::fs::File) -> std::io::Result<usize> {
        let mut buffer = vec![0u64; 512];
        loop {
            let size = (buffer.len() * 8) as u32;
            // SAFETY: an open handle and a buffer of `size` bytes.
            let done = unsafe {
                GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FILE_STREAM_INFO,
                    buffer.as_mut_ptr().cast(),
                    size,
                )
            };
            if done != 0 {
                break;
            }
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(ERROR_MORE_DATA) if buffer.len() < 1 << 20 => {
                    let grown = buffer.len() * 4;
                    buffer = vec![0u64; grown];
                }
                Some(ERROR_HANDLE_EOF) => return Ok(0),
                _ => return Err(e),
            }
        }
        // FILE_STREAM_INFO entries: NextEntryOffset (u32) first, 0 on the last one.
        let bytes = buffer.as_ptr().cast::<u8>();
        let (mut offset, mut count) = (0usize, 0usize);
        loop {
            count += 1;
            // SAFETY: each entry starts at a 8-byte aligned offset inside the buffer the call
            // filled.
            let next = unsafe { bytes.add(offset).cast::<u32>().read() } as usize;
            if next == 0 || offset + next >= buffer.len() * 8 {
                return Ok(count);
            }
            offset += next;
        }
    }

    /// The owner, the DACL with its protection and auto-inheritance flags, and the mandatory
    /// label (the SACL as read with the label only) of a descriptor, as bytes.
    /// Owner SID, DACL flags, DACL, label SACL.
    type Parts = (Vec<u8>, u16, Vec<u8>, Vec<u8>);

    fn parts(security: &Descriptor) -> Option<Parts> {
        let descriptor = security.descriptor.as_ptr().cast::<c_void>();
        let acl_bytes = |acl: *mut c_void| -> Vec<u8> {
            if acl.is_null() {
                return Vec::new();
            }
            // SAFETY: an ACL inside the descriptor; its size is the u16 at offset 2.
            unsafe {
                let size = acl.cast::<u8>().add(2).cast::<u16>().read_unaligned() as usize;
                std::slice::from_raw_parts(acl.cast::<u8>(), size).to_vec()
            }
        };
        // SAFETY: a self-relative descriptor the system wrote; the pointers it returns point
        // into it.
        unsafe {
            let (mut owner, mut dacl, mut sacl) = (
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            let (mut present, mut defaulted, mut control, mut revision) = (0, 0, 0u16, 0u32);
            if GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted) == 0
                || GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted)
                    == 0
                || GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) == 0
            {
                return None;
            }
            let dacl = if present != 0 {
                acl_bytes(dacl)
            } else {
                Vec::new()
            };
            let label = if security.information & LABEL_SECURITY_INFORMATION != 0 {
                if GetSecurityDescriptorSacl(descriptor, &mut present, &mut sacl, &mut defaulted)
                    == 0
                {
                    return None;
                }
                if present != 0 {
                    acl_bytes(sacl)
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            let owner = if owner.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(owner.cast::<u8>(), GetLengthSid(owner) as usize)
                    .to_vec()
            };
            Some((
                owner,
                control & (SE_DACL_PROTECTED | SE_DACL_AUTO_INHERITED),
                dacl,
                label,
            ))
        }
    }

    /// Whether the new file behind `file` has the target's owner, DACL (own and inherited entries,
    /// protection) and mandatory label, read through its handle.
    pub(super) fn same_security(file: &std::fs::File, target: &Security) -> bool {
        let read = || {
            let own = security_of(file.as_raw_handle(), target.full.information).ok()?;
            Some((parts(&own)?, parts(&target.full)?))
        };
        let Some((own, wanted)) = read() else {
            return false;
        };
        if own == wanted {
            return true;
        }
        // The system gives a new file the owner the process's token names, which need not be the
        // target's although both are this user's: an elevated process makes files of the
        // Administrators group, Git Bash and what it starts make files of the user. The system
        // lets a process give an owner its token holds, and no other.
        if own.0 != wanted.0 {
            // SAFETY: a self-relative descriptor that holds the owner; an open handle.
            let set = unsafe {
                SetKernelObjectSecurity(
                    file.as_raw_handle(),
                    OWNER_SECURITY_INFORMATION,
                    target.full.descriptor.as_ptr().cast(),
                )
            };
            if set == 0 {
                return false;
            }
        }
        // A file created with a DACL does not get the auto-inherited mark the target's DACL may
        // carry: set the target's DACL again, asking for auto-inheritance when the target has it
        // (the system keeps the inherited entries the file has and marks the DACL), then check
        // again.
        let mut descriptor = target.dacl.descriptor.clone();
        // SAFETY: a self-relative descriptor: revision (u8), Sbz1 (u8), then Control (u16); an
        // open handle with WRITE_DAC.
        let set = unsafe {
            let control = descriptor.as_mut_ptr().cast::<u16>().add(1);
            if control.read() & SE_DACL_AUTO_INHERITED != 0 {
                control.write(control.read() | SE_DACL_AUTO_INHERIT_REQ);
            }
            SetKernelObjectSecurity(
                file.as_raw_handle(),
                DACL_SECURITY_INFORMATION,
                descriptor.as_ptr().cast(),
            )
        };
        set != 0 && read().is_some_and(|(own, wanted)| own == wanted)
    }

    /// Creates `name` in `dir` (relative to its handle, so a folder swapped for a link is not
    /// followed; never an existing file or a reparse point), with `target`'s security descriptor
    /// (its DACL; [`same_security`] gives the owner) from the start, or the folder's inherited one.
    /// Share mode 0: no one else can open its content while the handle lives. The handle may
    /// write, delete, rename it and set its DACL and owner, whatever its DACL says (the creator gets the
    /// access it asks for).
    pub(super) fn create_new(
        dir: &cap_std::fs::Dir,
        name: &str,
        target: Option<&Security>,
    ) -> std::io::Result<std::fs::File> {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        let bytes = u16::try_from(wide.len() * 2)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidFilename))?;
        let mut object_name = UnicodeString {
            length: bytes,
            maximum_length: bytes,
            buffer: wide.as_mut_ptr(),
        };
        let attributes = ObjectAttributes {
            length: std::mem::size_of::<ObjectAttributes>() as u32,
            root_directory: dir.as_raw_handle(),
            object_name: &mut object_name,
            attributes: OBJ_CASE_INSENSITIVE,
            security_descriptor: target.map_or(std::ptr::null_mut(), |target| {
                target.dacl.descriptor.as_ptr() as *mut c_void
            }),
            security_quality_of_service: std::ptr::null_mut(),
        };
        let mut handle: Handle = std::ptr::null_mut();
        let mut io_status = IoStatusBlock {
            status: 0,
            information: 0,
        };
        // SAFETY: every pointer is valid for the call; the name buffer outlives it.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE | WRITE_DAC | WRITE_OWNER,
                &attributes,
                &mut io_status,
                std::ptr::null(),
                FILE_ATTRIBUTE_NORMAL,
                0,
                FILE_CREATE,
                FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
                std::ptr::null(),
                0,
            )
        };
        if status < 0 {
            return Err(nt_error(status));
        }
        // SAFETY: a handle NtCreateFile just returned, owned by nothing else.
        Ok(unsafe { std::fs::File::from_raw_handle(handle as RawHandle) })
    }

    /// Marks the file to be deleted when its handle closes, or clears the mark.
    pub(super) fn set_delete(file: &std::fs::File, delete: bool) -> std::io::Result<()> {
        let flag = u8::from(delete);
        // SAFETY: FILE_DISPOSITION_INFO is one BOOLEAN; the handle is open.
        let done = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FILE_DISPOSITION_INFO,
                (&flag as *const u8).cast(),
                1,
            )
        };
        if done == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Renames the file to `name` in `dir`, the folder it was created in, replacing an existing
    /// file even while it is open (POSIX semantics: open handles keep the old file). The name is
    /// resolved from the folder's handle (never from the process's current folder, as a relative
    /// name given to `SetFileInformationByHandle` would be). A file system without POSIX renames
    /// gets a plain replacing rename, which fails while the target is open.
    pub(super) fn rename(
        file: &std::fs::File,
        dir: &cap_std::fs::Dir,
        name: &std::ffi::OsStr,
    ) -> std::io::Result<()> {
        const STATUS_INVALID_INFO_CLASS: i32 = 0xC000_0003_u32 as i32;
        const STATUS_INVALID_PARAMETER: i32 = 0xC000_000D_u32 as i32;
        const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BB_u32 as i32;
        match set_name(
            file,
            dir,
            name,
            FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS,
            FILE_RENAME_INFORMATION_EX,
        ) {
            Err(status)
                if [
                    STATUS_INVALID_INFO_CLASS,
                    STATUS_INVALID_PARAMETER,
                    STATUS_NOT_SUPPORTED,
                ]
                .contains(&status) =>
            {
                set_name(file, dir, name, 1, FILE_RENAME_INFORMATION).map_err(nt_error)
            }
            other => other.map_err(nt_error),
        }
    }

    /// One rename call: `flags` is the BOOLEAN ReplaceIfExists for `FileRenameInformation`, the
    /// flags for `FileRenameInformationEx` (the same place). The error is the NT status.
    fn set_name(
        file: &std::fs::File,
        dir: &cap_std::fs::Dir,
        name: &std::ffi::OsStr,
        flags: u32,
        class: i32,
    ) -> Result<(), i32> {
        let wide: Vec<u16> = name.encode_wide().collect();
        let offset = std::mem::offset_of!(RenameInfo, file_name_length) + 4;
        let size = (offset + wide.len() * 2 + 2).max(std::mem::size_of::<RenameInfo>());
        let mut buffer = vec![0u64; size.div_ceil(8)];
        let base = buffer.as_mut_ptr().cast::<u8>();
        // SAFETY: the buffer holds `size` bytes, aligned for RenameInfo, with room for the name
        // after its head.
        unsafe {
            base.cast::<RenameInfo>().write(RenameInfo {
                replace_if_exists: flags,
                root_directory: dir.as_raw_handle(),
                file_name_length: (wide.len() * 2) as u32,
            });
            std::ptr::copy_nonoverlapping(wide.as_ptr(), base.add(offset).cast(), wide.len());
        }
        let mut io_status = IoStatusBlock {
            status: 0,
            information: 0,
        };
        // SAFETY: both handles are open; the buffer describes a name without a folder, relative
        // to `dir`, so the file stays in its folder.
        let status = unsafe {
            NtSetInformationFile(
                file.as_raw_handle(),
                &mut io_status,
                base.cast(),
                size as u32,
                class,
            )
        };
        if status < 0 {
            return Err(status);
        }
        Ok(())
    }
}

/// Bytes `write` and `edit` write between checks of the call's interrupt flag.
const WRITE_CHUNK_BYTES: usize = 1024 * 1024;

/// Reads `file` to its end in 1 MiB steps, checking `interrupt` between them; `Ok(Err(size))`
/// when it holds more than `max` bytes (it grew after its size was checked).
fn read_bounded(
    file: &std::fs::File,
    max: u64,
    interrupt: &Interrupt,
) -> std::io::Result<Result<Vec<u8>, u64>> {
    let mut reader = file.take(max + 1);
    let mut bytes = Vec::new();
    let mut chunk = vec![0u8; WRITE_CHUNK_BYTES];
    loop {
        if interrupt.is_interrupted() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                CANCELLED_MESSAGE,
            ));
        }
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        bytes.extend_from_slice(&chunk[..n]);
    }
    if bytes.len() as u64 > max {
        return Ok(Err(bytes.len() as u64));
    }
    Ok(Ok(bytes))
}

/// Whether most of `text`'s line ends are CRLF (ties and files without line ends: LF).
fn uses_crlf(text: &str) -> bool {
    let crlf = text.matches("\r\n").count();
    let all = text.matches('\n').count();
    crlf > all - crlf
}

/// `text` with every line end as CRLF.
fn to_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// Buffer size of the paged read.
const READ_BUFFER_BYTES: usize = 64 * 1024;

/// The page `read` returns from `reader` (a regular file's contents): lines numbered from 1, at
/// most `limit` (≤ 2,000) lines or 51,200 bytes, a line longer than that returned in pieces cut at
/// a UTF-8 character boundary, ending with "continue with offset=N [byte_offset=B]" when more
/// remains. Reads only up to the end of the page: the lines before `offset` are scanned in
/// buffer-sized steps (nothing is kept), and `byte_offset`, which starts inside line `offset`,
/// is reached by seeking. Only an `offset` past the last line reads the whole file, to name its
/// line count. `shown_path` names the file in messages.
pub fn read_page<R: Read + Seek>(
    reader: R,
    shown_path: &str,
    offset: usize,
    limit: usize,
    byte_offset: usize,
) -> Result<String, String> {
    let fail = |e: std::io::Error| format!("could not read '{shown_path}': {e}");
    let offset = offset.max(1);
    let limit = limit.clamp(1, READ_MAX_LINES);
    let mut reader = BufReader::with_capacity(READ_BUFFER_BYTES, reader);
    if reader.fill_buf().map_err(fail)?.is_empty() {
        return Ok("(empty file)".to_string());
    }
    // Skip to the start of line `offset`; a trailing newline does not open another line.
    let mut line_start = 0u64;
    let mut passed = 0usize;
    while passed < offset - 1 {
        let buf = reader.fill_buf().map_err(fail)?;
        if buf.is_empty() {
            break;
        }
        let step = match buf.iter().position(|b| *b == b'\n') {
            Some(i) => {
                passed += 1;
                i + 1
            }
            None => buf.len(),
        };
        reader.consume(step);
        line_start += step as u64;
    }
    if passed < offset - 1 || reader.fill_buf().map_err(fail)?.is_empty() {
        let lines = count_lines(reader.get_mut()).map_err(fail)?;
        return Err(format!(
            "offset {offset} is past the end of '{shown_path}' ({lines} lines)."
        ));
    }
    let mut from = line_start;
    if byte_offset > 0 {
        // An offset past the end of the file or of line `offset` is refused: it would start in a
        // later line and number that text `offset`.
        let length = reader.get_mut().seek(SeekFrom::End(0)).map_err(fail)?;
        // Found just before the offset, a line end is not known to be the first one.
        let past_end = |exact: bool, line_length: u64| {
            format!(
                "byte_offset {byte_offset} is past the end of line {offset} of '{shown_path}' ({}{line_length} bytes).",
                if exact { "" } else { "at most " }
            )
        };
        if byte_offset as u64 > length - line_start.min(length) {
            return Err(format!(
                "byte_offset {byte_offset} is past the end of '{shown_path}' ({length} bytes)."
            ));
        }
        let (start, end) = if byte_offset <= BYTE_OFFSET_CHECKED_BYTES {
            (0..byte_offset, byte_offset..byte_offset)
        } else {
            (
                0..BYTE_OFFSET_CHECKED_ENDS,
                byte_offset - BYTE_OFFSET_CHECKED_ENDS..byte_offset,
            )
        };
        for span in [start, end] {
            let mut moved = span.start;
            reader
                .seek(SeekFrom::Start(line_start + moved as u64))
                .map_err(fail)?;
            while moved < span.end {
                let buf = reader.fill_buf().map_err(fail)?;
                let window = &buf[..buf.len().min(span.end - moved)];
                if let Some(i) = window.iter().position(|b| *b == b'\n') {
                    return Err(past_end(span.start == 0, (moved + i) as u64));
                }
                if window.is_empty() {
                    return Err(past_end(true, moved as u64));
                }
                let taken = window.len();
                reader.consume(taken);
                moved += taken;
            }
        }
        from = line_start + byte_offset as u64;
        // Move past the rest of a UTF-8 character the offset falls inside. Bytes that are no character are
        // all shown: a page never ends inside one, so the pages hold every byte of the line.
        let behind = byte_offset.min(3);
        reader
            .seek(SeekFrom::Start(from - behind as u64))
            .map_err(fail)?;
        let mut around = Vec::new();
        (&mut reader)
            .take(behind as u64 + 3)
            .read_to_end(&mut around)
            .map_err(fail)?;
        if let Some((_, end)) = straddling_character(&around, behind) {
            from += (end - behind) as u64;
        }
        reader.seek(SeekFrom::Start(from)).map_err(fail)?;
    }

    let mut out = String::new();
    let mut budget = READ_MAX_BYTES;
    let mut emitted = 0usize;
    let mut index = offset - 1;
    let mut continue_at: Option<(usize, u64)> = None; // (line number, byte offset)
    let mut content = Vec::new();
    loop {
        // After a line that ended with a newline, another line exists when a byte follows.
        if emitted > 0 && reader.fill_buf().map_err(fail)?.is_empty() {
            break;
        }
        if emitted >= limit {
            continue_at = Some((index + 1, 0));
            break;
        }
        // The line's content up to its newline, at most four bytes more than the budget: enough to tell
        // that it is longer, and to see the whole of a character that starts before the cap.
        content.clear();
        let mut has_newline = false;
        loop {
            let buf = reader.fill_buf().map_err(fail)?;
            if buf.is_empty() {
                break;
            }
            let window = &buf[..buf.len().min(budget + 4 - content.len())];
            if let Some(i) = window.iter().position(|b| *b == b'\n') {
                content.extend_from_slice(&window[..i]);
                reader.consume(i + 1);
                has_newline = true;
                break;
            }
            let taken = window.len();
            content.extend_from_slice(window);
            reader.consume(taken);
            if content.len() >= budget + 4 {
                break;
            }
        }
        let cost = content.len() + usize::from(has_newline);
        if cost <= budget {
            out.push_str(&format!(
                "{}: {}\n",
                index + 1,
                String::from_utf8_lossy(&content)
            ));
            budget -= cost;
            emitted += 1;
            index += 1;
            if !has_newline {
                break;
            }
            continue;
        }
        if emitted > 0 {
            continue_at = Some((index + 1, 0));
            break;
        }
        // A single line longer than the cap: return a piece, cut before a UTF-8 character that the cap
        // falls inside. Bytes that are no character are cut at the cap, so paging always moves on.
        let full = budget.min(content.len());
        let cut = straddling_character(&content, full)
            .map(|(start, _)| start)
            .filter(|start| *start > 0)
            .unwrap_or(full);
        out.push_str(&format!(
            "{}: {}\n",
            index + 1,
            String::from_utf8_lossy(&content[..cut])
        ));
        continue_at = Some((index + 1, from - line_start + cut as u64));
        break;
    }
    match continue_at {
        Some((line, 0)) => out.push_str(&format!("[continue with offset={line}]")),
        Some((line, byte)) => {
            out.push_str(&format!("[continue with offset={line} byte_offset={byte}]"))
        }
        None => {
            out.truncate(out.trim_end_matches('\n').len());
        }
    }
    Ok(out)
}

/// The bytes of `bytes` that are one UTF-8 character starting before `at` and ending after it.
fn straddling_character(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    (at.saturating_sub(3)..at).find_map(|start| {
        let end = start
            + match bytes.get(start)? {
                0xC2..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF4 => 4,
                _ => return None,
            };
        let whole = end > at && std::str::from_utf8(bytes.get(start..end)?).is_ok();
        whole.then_some((start, end))
    })
}

/// The number of lines of a non-empty file: its newlines, plus one when the last byte is not one.
fn count_lines<R: Read + Seek>(reader: &mut R) -> std::io::Result<usize> {
    reader.seek(SeekFrom::Start(0))?;
    let mut buf = vec![0u8; READ_BUFFER_BYTES];
    let (mut newlines, mut last) = (0usize, b'\n');
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        newlines += buf[..n].iter().filter(|b| **b == b'\n').count();
        last = buf[n - 1];
    }
    Ok(newlines + usize::from(last != b'\n'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sandbox of `dir` whose outputs go to a temporary folder removed with the sandbox.
    struct TestSandbox {
        sandbox: LocalSandbox,
        _outputs: tempfile::TempDir,
    }

    impl std::ops::Deref for TestSandbox {
        type Target = LocalSandbox;
        fn deref(&self) -> &LocalSandbox {
            &self.sandbox
        }
    }

    impl TestSandbox {
        fn with_isolated(self, isolated: bool) -> Self {
            Self {
                sandbox: self.sandbox.with_isolated(isolated),
                _outputs: self._outputs,
            }
        }
    }

    /// Runs `change` while another change of `path` has its turn, then `meanwhile`, then ends that turn.
    fn while_another_changes(
        path: &Path,
        change: impl FnOnce() -> String + Send,
        meanwhile: impl FnOnce(),
    ) -> String {
        let turn = crate::change_lock::hold(path, || Ok(())).unwrap();
        std::thread::scope(|scope| {
            let change = scope.spawn(change);
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(!change.is_finished(), "it did not wait its turn");
            meanwhile();
            drop(turn);
            change.join().unwrap()
        })
    }

    /// Whether a `write` would replace hidden text is asked of the file it then replaces.
    #[test]
    fn a_write_looks_for_hidden_text_once_it_has_its_turn() {
        let place = tempfile::tempdir().unwrap();
        let sandbox = sandbox(&place);
        let file = sandbox.tool_path("f.txt").unwrap();
        let mark = "[redacted]";
        assert_eq!(crate::hidden_text::marks(mark), 1);
        std::fs::write(&file, mark).unwrap();
        let written = while_another_changes(
            &file,
            || format!("{:?}", sandbox.tool_write("f.txt", mark)),
            || std::fs::write(&file, "nothing hidden").unwrap(),
        );
        assert!(written.starts_with("Err("), "{written}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "nothing hidden");
    }

    /// The sandbox's own file calls take turns with the file tools.
    #[test]
    fn the_file_calls_of_a_sandbox_wait_for_a_change_of_the_file() {
        let place = tempfile::tempdir().unwrap();
        let sandbox = sandbox(&place);
        let file = sandbox.tool_path("f.txt").unwrap();
        std::fs::write(&file, "one").unwrap();
        let sandbox = &sandbox.sandbox;
        let changes: [Box<dyn FnOnce() -> String + Send + '_>; 3] = [
            Box::new(|| sandbox.write_file("f.txt", "two").unwrap()),
            Box::new(|| sandbox.edit_file("f.txt", "two", "three").unwrap()),
            Box::new(|| sandbox.delete("f.txt", false).unwrap()),
        ];
        for change in changes {
            let before = std::fs::read(&file).unwrap();
            let done = while_another_changes(&file, change, || {
                assert_eq!(std::fs::read(&file).unwrap(), before);
            });
            assert!(done.starts_with("Successfully"), "{done}");
        }
        assert!(!file.exists());
    }

    /// What an open file is, is asked of the file: a link may have been put in its path after that was checked.
    #[test]
    fn a_file_opened_in_an_own_folder_is_refused_whatever_path_led_there() {
        let dir = tempfile::tempdir().unwrap();
        let own = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
        let file = own.join("secret");
        std::fs::write(&file, "x").unwrap();
        let place = tempfile::tempdir().unwrap();
        let sandbox = sandbox(&place).with_isolated(true);
        assert!(sandbox.open_regular(&file, Access::Read).is_ok());
        let sandbox = sandbox.sandbox.clone().with_own_folders(vec![own]);
        match sandbox.open_regular(&file, Access::Read) {
            Err(OpenFailure::Io(error)) => {
                assert!(error.to_string().contains("ish's own folders"), "{error}")
            }
            _ => panic!("it was opened"),
        }
    }

    /// A timeout past the longest is the longest: the command runs, and nothing is given a time no clock holds.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_bash_timeout_has_an_upper_bound() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        assert_eq!(
            sb.bash_timeout(Some(1e300)).unwrap(),
            MAX_BASH_TIMEOUT_SECONDS
        );
        let told = sb.tool_bash("echo hi", Some(1e300), None).await.unwrap();
        assert_eq!(told, "hi\n");
    }

    fn sandbox(dir: &tempfile::TempDir) -> TestSandbox {
        let outputs = tempfile::tempdir().unwrap();
        TestSandbox {
            sandbox: LocalSandbox::new(dir.path().to_str().unwrap())
                .with_output_dir(outputs.path().join("out")),
            _outputs: outputs,
        }
    }

    /// Reads a whole file back through successive paged reads.
    #[test]
    fn the_test_sandbox_leaves_no_output_folder_behind() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let (_, record) = sb.store_and_cap("t", &vec![b'x'; 20_000]).unwrap();
        assert!(record.is_some());
        let folder = sb.output_dir.clone();
        assert!(folder.is_dir());
        drop(sb);
        assert!(!folder.exists(), "{} stayed", folder.display());
    }

    fn read_all(sb: &LocalSandbox, path: &str) -> Vec<u8> {
        let mut rebuilt = Vec::new();
        let (mut offset, mut byte) = (1usize, 0usize);
        loop {
            let page = sb.tool_read(path, offset, 2_000, byte).unwrap();
            let (body, next) = match page.rfind("[continue with offset=") {
                Some(i) => (&page[..i], Some(&page[i..])),
                None => (page.as_str(), None),
            };
            // Strip the "N: " prefix of every line; a line piece continues the previous line.
            let piece = next.is_some_and(|note| note.contains("byte_offset="));
            let body = if piece {
                body.strip_suffix('\n').unwrap()
            } else {
                body
            };
            for line in body.split_inclusive('\n') {
                let (_, text) = line.split_once(": ").unwrap();
                rebuilt.extend_from_slice(text.as_bytes());
            }
            match next {
                None => break,
                Some(note) => {
                    let note = note.trim_end_matches(']');
                    offset = note
                        .split("offset=")
                        .nth(1)
                        .unwrap()
                        .split(' ')
                        .next()
                        .unwrap()
                        .parse()
                        .unwrap();
                    byte = note
                        .split("byte_offset=")
                        .nth(1)
                        .map(|b| b.parse().unwrap())
                        .unwrap_or(0);
                }
            }
        }
        rebuilt
    }

    #[test]
    fn read_returns_exactly_the_byte_cap_whole_and_pages_one_more() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let mut body = String::new();
        while body.len() < READ_MAX_BYTES {
            body.push_str(
                "0123456789abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ\n",
            );
        }
        body.truncate(READ_MAX_BYTES - 1);
        body.push('\n');
        assert_eq!(body.len(), READ_MAX_BYTES);
        std::fs::write(dir.path().join("a.txt"), &body).unwrap();
        let whole = sb.tool_read("a.txt", 1, 2_000, 0).unwrap();
        assert!(
            !whole.contains("continue with offset"),
            "{}",
            &whole[whole.len() - 80..]
        );
        std::fs::write(dir.path().join("b.txt"), format!("{body}x")).unwrap();
        let paged = sb.tool_read("b.txt", 1, 2_000, 0).unwrap();
        assert!(paged.contains("continue with offset="));
    }

    #[test]
    fn a_five_megabyte_line_is_rebuilt_without_splitting_a_character() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let unit = "aé€𝄞z";
        let text = unit.repeat(5 * 1024 * 1024 / unit.len());
        std::fs::write(dir.path().join("big.txt"), &text).unwrap();
        let rebuilt = read_all(&sb, "big.txt");
        assert_eq!(rebuilt, text.as_bytes());
        // Every page is valid UTF-8 by construction (rebuilt via from_utf8_lossy would differ).
        assert!(String::from_utf8(rebuilt).is_ok());
    }

    #[test]
    fn read_pages_lines_and_reports_the_next_offset() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let text: String = (1..=2_500).map(|n| format!("line{n}\n")).collect();
        std::fs::write(dir.path().join("l.txt"), &text).unwrap();
        let page = sb.tool_read("l.txt", 1, 2_000, 0).unwrap();
        assert!(page.starts_with("1: line1\n"));
        assert!(page.ends_with("[continue with offset=2001]"));
        let rest = sb.tool_read("l.txt", 2_001, 2_000, 0).unwrap();
        assert!(rest.ends_with("2500: line2500"));
        assert!(!rest.contains("continue"));
    }

    #[test]
    fn edit_applies_several_edits_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let file = dir.path().join("f.rs");
        std::fs::write(&file, "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();
        let ok = sb
            .tool_edit(
                "f.rs",
                &[
                    EditSpec {
                        old_string: "fn a()".into(),
                        new_string: "fn alpha()".into(),
                    },
                    EditSpec {
                        old_string: "fn c()".into(),
                        new_string: "fn gamma()".into(),
                    },
                ],
            )
            .unwrap();
        assert!(ok.chars().count() <= 800);
        assert!(
            ok.contains("1: fn alpha()") && ok.contains("3: fn gamma()"),
            "{ok}"
        );
        let err = sb
            .tool_edit(
                "f.rs",
                &[
                    EditSpec {
                        old_string: "fn b()".into(),
                        new_string: "fn beta()".into(),
                    },
                    EditSpec {
                        old_string: "fn zzz()".into(),
                        new_string: "x".into(),
                    },
                    EditSpec {
                        old_string: "fn".into(),
                        new_string: "x".into(),
                    },
                ],
            )
            .unwrap_err();
        assert!(
            err.contains("edit 2") && err.contains("edit 3") && err.contains("unchanged"),
            "{err}"
        );
        assert!(err.contains("Closest lines"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "fn alpha() {}\nfn b() {}\nfn gamma() {}\n"
        );
    }

    /// A model that read `[redacted]` cannot put it in the place of what was hidden.
    #[test]
    fn what_was_hidden_from_the_model_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let file = dir.path().join("config.py");
        let own = "password = \"development-pw\"\nport = 1\n";
        std::fs::write(&file, own).unwrap();
        let read = ish_data_plane::redact::Redactor::default().mask(own);
        assert!(read.contains("[redacted]"), "{read}");
        let edit = |old: &str, new: &str| {
            let (old_string, new_string) = (old.to_string(), new.to_string());
            let spec = EditSpec {
                old_string,
                new_string,
            };
            sb.tool_edit("config.py", &[spec])
        };
        let masked = "password = \"[redacted]\"";
        for refused in [
            sb.tool_write("config.py", &read.replace("port = 1", "port = 2")),
            sb.tool_write("new/config.py", &read),
            edit("port = 1", &format!("{masked}\nport = 2")),
            edit(masked, "password = \"x\""),
        ] {
            let why = refused.unwrap_err();
            assert!(
                why.contains("hidden from you and is still in the file"),
                "{why}"
            );
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), own);
        assert!(!dir.path().join("new").exists());
        // The lines around it can be changed.
        edit("port = 1", "port = 2").unwrap();

        // A file that holds the words themselves is one like any other.
        let literal = "a [redacted] b\nend\n";
        std::fs::write(&file, literal).unwrap();
        sb.tool_write("config.py", &literal.replace("end", "END"))
            .unwrap();
        edit("a [redacted] b", "[redacted]").unwrap();
        sb.tool_write("config.py", "[redacted] [redacted]")
            .unwrap_err();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[redacted]\nEND\n");
        sb.tool_write("config.py", "none").unwrap();
    }

    #[test]
    fn whitespace_tolerant_edit_needs_exactly_one_place() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let file = dir.path().join("w.py");
        std::fs::write(&file, "def f():\n    x = 1\n    return x\n").unwrap();
        sb.tool_edit(
            "w.py",
            &[EditSpec {
                old_string: "  x = 1\n  return x".into(),
                new_string: "    return 2".into(),
            }],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "def f():\n    return 2\n"
        );
        std::fs::write(&file, "  a = 1\n\n    a = 1\n").unwrap();
        let err = sb
            .tool_edit(
                "w.py",
                &[EditSpec {
                    old_string: "a = 1".into(),
                    new_string: "b".into(),
                }],
            )
            .unwrap_err();
        assert!(err.contains("matches 2 places"), "{err}");
    }

    #[test]
    fn a_long_edit_result_stays_within_800_characters() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        std::fs::write(dir.path().join("e.txt"), "start\nend\n").unwrap();
        let big = "y".repeat(5_000);
        let out = sb
            .tool_edit(
                "e.txt",
                &[EditSpec {
                    old_string: "start".into(),
                    new_string: big,
                }],
            )
            .unwrap();
        assert!(out.chars().count() <= 800, "{}", out.chars().count());
    }

    #[test]
    fn paths_outside_the_workspace_depend_on_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("s.txt"), "secret\n").unwrap();
        let target = outside.path().join("s.txt").to_string_lossy().into_owned();
        let sb = sandbox(&dir);
        assert!(sb
            .tool_read(&target, 1, 10, 0)
            .unwrap_err()
            .contains("Access denied"));
        assert!(sb.tool_read("../s.txt", 1, 10, 0).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
            assert!(sb.tool_read("link/s.txt", 1, 10, 0).is_err());
            assert!(sb.tool_write("link/new.txt", "x").is_err());
        }
        assert!(sb.tool_write(&target, "x").is_err());
        let iso = sandbox(&dir).with_isolated(true);
        assert_eq!(iso.tool_read(&target, 1, 10, 0).unwrap(), "1: secret");
        iso.tool_write(&target, "changed\n").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "changed\n");
    }
}
