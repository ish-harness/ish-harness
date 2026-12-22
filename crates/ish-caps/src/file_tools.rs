//! The agent's file and shell tools on `LocalSandbox` (B.1–B.4): `bash`, paged `read`, multi-edit
//! `edit`, `write`, and the path policy they share. The 0.2.0 `read_file`, `write_file`,
//! `edit_file` and `execute` methods keep their behaviour and are not touched here.

use crate::os_sandbox::{LocalSandbox, ProcessLimits};
use crate::output_cap::{cap_view_with_reader, inline_view};
use crate::shell::{
    fallback_git_identity, resolve_shell, shell_environment, ShellCallRequest,
    DEFAULT_BASH_TIMEOUT_SECONDS,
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
/// Largest image file `read` loads: the decoding allocation limit of the `image` crate's default
/// `Limits` (512 MiB), which both the decode here and the request-side image preparation apply,
/// so a larger file could not be used anyway.
pub const IMAGE_READ_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Largest file `edit` changes: it holds the whole text (and a copy per edit) in memory. The plan
/// sets no figure; 64 MiB is generous for text (large generated or minified sources included).
pub const EDIT_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// The result of a file tool call stopped because its run was cancelled.
pub const CANCELLED_MESSAGE: &str = "cancelled: the run was cancelled before this call finished";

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

    pub fn is_interrupted(&self) -> bool {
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
/// without an extension and trailing dots or spaces; `None` for an ordinary name. On Windows such
/// a name opens the device wherever the path points, so the file tools refuse it.
pub fn windows_device_name(component: &str) -> Option<String> {
    let stem = component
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
    /// a symlink, or with `..`) is refused unless the sandbox is `isolated` (B.0).
    pub fn tool_path(&self, path: &str) -> Result<PathBuf, String> {
        if path.trim().is_empty() {
            return Err("path must not be empty".into());
        }
        refuse_device_names(path)?;
        if self.isolated {
            Ok(self.resolve_unchecked(path))
        } else {
            self.resolve(path)
        }
    }

    /// The canonical path of an existing file or folder inside the sandbox's own output folder
    /// that `path` names (symlinks and `..` resolved first), else `None`. Read-only access: used
    /// by `read`, `grep`, `glob` and `ls`, never by `write`, `edit` or `delete`.
    fn output_folder_path(&self, path: &str) -> Option<PathBuf> {
        if path.trim().is_empty() {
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

    /// Whether `path` (absolute) lies inside the workspace.
    fn inside_workspace(&self, path: &Path) -> bool {
        ish_data_plane::paths::strip_canonical_prefix(path, &self.root_dir).is_some()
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
                    .map_err(OpenFailure::Io)?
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
                options.open(resolved).map_err(OpenFailure::Io)?
            }
        };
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
    /// is then renamed over the target.
    ///
    /// The new file never lets anyone read more than the target did, and the replace drops nothing
    /// the target carried. Unix: when the target exists, the new file is created 0600, given the
    /// target's owner and group, and only then the target's permission bits (without the set-user
    /// and set-group-ID bits unless the caller is root); its extended attributes (POSIX ACLs,
    /// SELinux label, file capabilities, macOS ACLs, quarantine and any other, macOS provenance
    /// aside) must then equal the target's. When any of that cannot be reproduced (the target
    /// belongs to another user, or to a group the caller is not in, or carries an ACL or another
    /// extended attribute a new file does not get, or the file system refuses the mode), the target
    /// is written in place instead, which keeps its inode, owner, group, mode, ACLs and extended
    /// attributes exactly (not crash-safe). A new target gets the default mode (the umask).
    /// Windows: the new file is created with the target's DACL (the replaced file's own entries,
    /// not only what the folder passes on) and opened by no one else; when the DACL cannot be read,
    /// the target is written in place. Other attributes (hidden, system) are not copied. An
    /// existing target is also written in place when the new file cannot be made or renamed (a
    /// read-only folder or mount, a bind-mounted file, a name too long, a file held open). The
    /// rename replaces the directory entry and never writes through a link; on Windows it replaces
    /// an existing file. `existing` is the target's metadata, `None` when it does not exist yet. A
    /// cancelled call stops before the rename, removes the new file and leaves the target as it
    /// was. A hard-linked target gets a new inode, so its other names keep the old content. A new
    /// file left by a crash (`.<name>.<id>.ish-tmp`) is removed by a later replace of the same
    /// file once it has not changed for 10 minutes; on Windows the system deletes it when the
    /// crash happens before its content is written.
    fn replace_contents(
        &self,
        resolved: &Path,
        shown: &str,
        bytes: &[u8],
        existing: Option<&std::fs::Metadata>,
    ) -> Result<(), String> {
        let fail = |e: std::io::Error| format!("could not write '{shown}': {e}");
        let name = resolved
            .file_name()
            .ok_or_else(|| format!("'{shown}' does not name a file."))?;
        let parent = resolved
            .parent()
            .ok_or_else(|| format!("'{shown}' does not name a file."))?;
        let dir = match self.confined_relative(parent) {
            Some(relative) => self
                .workspace_handle()
                .and_then(|root| root.open_dir(&relative)),
            None => cap_std::fs::Dir::open_ambient_dir(parent, cap_std::ambient_authority()),
        }
        .map_err(fail)?;
        #[cfg(unix)]
        let target_attributes = match existing {
            Some(metadata) => match unix_replace::target_attributes(resolved, metadata) {
                Some(attributes) => Some(attributes),
                // The new file could not carry the target's owner or attributes: no temp at all.
                None => return self.write_in_place(resolved, shown, bytes),
            },
            None => None,
        };
        let prefix = temp_prefix(name);
        remove_stale_temps(&dir, &prefix);
        let temp = format!("{prefix}{}.{TEMP_SUFFIX}", short_id());
        let temp_path = parent.join(&temp);
        let created = replace_hooks::at(ReplaceStep::Create, &temp_path)
            .and_then(|()| TempFile::create(&dir, &temp, resolved, existing.is_some()));
        let mut file = match created {
            Ok(file) => file,
            // No new file can be made next to the target (a read-only folder or mount, a full
            // inode table, ...): an existing target is written in place, as the permissions allow.
            Err(_) if existing.is_some() => return self.write_in_place(resolved, shown, bytes),
            Err(e) => return Err(fail(e)),
        };
        let written = (|| -> Result<bool, String> {
            for chunk in bytes.chunks(WRITE_CHUNK_BYTES) {
                self.interrupt.check()?;
                file.file.write_all(chunk).map_err(fail)?;
            }
            file.file.sync_all().map_err(fail)?;
            file.written();
            replace_hooks::at(ReplaceStep::Written, &temp_path).map_err(fail)?;
            if let Some(metadata) = existing {
                #[cfg(unix)]
                if let Some(attributes) = &target_attributes {
                    if !unix_replace::reproduce(&file.file, &temp_path, metadata, attributes) {
                        return Ok(false);
                    }
                }
                #[cfg(not(unix))]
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
                return self.write_in_place(resolved, shown, bytes);
            }
            Err(error) => {
                file.discard(&dir, &temp);
                return Err(error);
            }
        }
        let renamed = match replace_hooks::at(ReplaceStep::Rename, &temp_path) {
            Ok(()) => file.rename(&dir, &temp, name),
            Err(e) => {
                file.discard(&dir, &temp);
                Err(e)
            }
        };
        if let Err(e) = renamed {
            // The new file is gone. A target that cannot be replaced (a bind-mounted file, a
            // read-only mount; Windows: read-only or held open without delete sharing) is written
            // in place instead.
            if existing.is_some() {
                return self.write_in_place(resolved, shown, bytes);
            }
            return Err(fail(e));
        }
        #[cfg(unix)]
        if let Ok(folder) = dir.open(".") {
            let _ = folder.sync_all();
        }
        Ok(())
    }

    /// Writes `bytes` over the existing regular file `resolved` (truncate, then write). A failure
    /// after the truncation says the original content may be lost.
    fn write_in_place(&self, resolved: &Path, shown: &str, bytes: &[u8]) -> Result<(), String> {
        self.interrupt.check()?;
        let mut file = self
            .open_regular(resolved, Access::Create)
            .map_err(|failure| failure.message(shown, "write"))?;
        file.set_len(0)
            .map_err(|e| format!("could not write '{shown}': {e}"))?;
        replace_hooks::at(ReplaceStep::InPlaceTruncated, resolved)
            .and_then(|()| file.write_all(bytes))
            .and_then(|()| file.sync_all())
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
            crate::private::ensure_user_dir(root, unsafe { libc::getuid() }).map_err(|e| {
                format!("could not use the output folder '{}': {e}", root.display())
            })?;
        }
        crate::private::create_dir_all(&self.output_dir)
            .map_err(|e| format!("could not create the output folder: {e}"))?;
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
        use base64::Engine as _;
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
        let mime = match image::guess_format(&head[..n]) {
            Ok(image::ImageFormat::Png) => "image/png",
            Ok(image::ImageFormat::Jpeg) => "image/jpeg",
            Ok(image::ImageFormat::Gif) => "image/gif",
            Ok(image::ImageFormat::WebP) => "image/webp",
            _ => return Ok(None),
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
        let decoded = image::load_from_memory(&bytes)
            .map_err(|e| format!("image could not be decoded: {e}"))?;
        let text = format!(
            "{path}: {mime} image, {}x{} px, {} bytes",
            decoded.width(),
            decoded.height(),
            bytes.len()
        );
        Ok(Some((
            text,
            mime.to_string(),
            base64::engine::general_purpose::STANDARD.encode(&bytes),
        )))
    }

    /// `write`: create or replace a file, creating parent folders.
    pub fn tool_write(&self, path: &str, content: &str) -> Result<String, String> {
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
        // Opened for writing so a file the caller may not write stays refused, as before.
        let existing = match self.open_regular(&resolved, Access::ReadWrite) {
            Ok(file) => Some(
                file.metadata()
                    .map_err(|e| format!("could not write '{path}': {e}"))?,
            ),
            Err(OpenFailure::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(failure) => return Err(failure.message(path, "write")),
        };
        self.replace_contents(&resolved, path, content.as_bytes(), existing.as_ref())?;
        Ok(format!(
            "Wrote {} bytes ({} lines) to {path}.",
            content.len(),
            content.lines().count()
        ))
    }

    /// `edit`: all `edits` apply or none does. Each `old_string` is matched exactly; only when it
    /// has no exact match, a whitespace-tolerant line match that fits exactly one place is used.
    /// Edits apply in order, each to the text the previous ones left.
    pub fn tool_edit(&self, path: &str, edits: &[EditSpec]) -> Result<String, String> {
        let resolved = self.tool_path(path)?;
        if edits.is_empty() {
            return Err("edits must hold at least one {old_string, new_string}".into());
        }
        let file = self
            .open_regular(&resolved, Access::ReadWrite)
            .map_err(|failure| failure.message(path, "read"))?;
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
        let bytes = read_bounded(file, EDIT_MAX_BYTES, &self.interrupt)
            .map_err(|e| format!("could not read '{path}': {e}"))?
            .map_err(too_big)?;
        let original = String::from_utf8(bytes)
            .map_err(|_| format!("'{path}' is not valid UTF-8; edit works on text files."))?;
        // Inserted text takes the file's own line ending: CRLF when most of its line ends are
        // CRLF (a file with both keeps every existing line as it is), else LF as given.
        let crlf = uses_crlf(&original);
        let mut text = original.clone();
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
            self.interrupt.check()?;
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
                    "{label}: old_string not found. Closest lines:\n{}",
                    closest_lines(&text, &edit.old_string)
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
        self.replace_contents(&resolved, path, text.as_bytes(), Some(&metadata))?;
        Ok(edit_summary(path, edits.len(), &shown))
    }

    /// The paths a tool call touches, for per-path ordering (A.6): the engine runs calls on one
    /// path one after another. `None` for tools that touch no single file.
    pub fn touched_path(&self, tool: &str, arguments: &serde_json::Value) -> Option<PathBuf> {
        if !matches!(tool, "read" | "edit" | "write" | "delete") {
            return None;
        }
        let path = crate::coding_tools::argument_path(arguments)?;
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
        let cwd_path = match cwd.filter(|c| !c.trim().is_empty()) {
            Some(dir) => {
                let resolved = self.tool_path(dir)?;
                if !resolved.is_dir() {
                    return Err(format!("cwd '{dir}' is not a directory."));
                }
                resolved
            }
            None => self.root_dir.clone(),
        };
        let host: BTreeMap<String, String> = crate::shell::process_environment();
        let mut env = shell_environment(
            &host,
            self.isolated,
            &self.provider_key_vars,
            &self.secret_env_vars,
        );
        for (key, value) in fallback_git_identity(&env, &cwd_path) {
            env.insert(key, value);
        }
        let call_id = short_id();
        let folder = self.output_folder()?;
        let output_path = folder.join(format!("bash-{call_id}.out"));
        let background_log_path = folder.join("jobs").join(format!("bash-{call_id}.log"));
        let request = ShellCallRequest {
            call_id,
            shell: resolve_shell(),
            command: command.to_string(),
            cwd: cwd_path,
            env: env.into_iter().collect(),
            timeout: Duration::try_from_secs_f64(timeout_seconds)
                .map_err(|e| format!("invalid timeout: {e}"))?,
            limits: self.command_defaults.limits(),
            output_path: output_path.clone(),
            background_log_path,
        };
        let started = Instant::now();
        let outcome = self.launcher().run(request).await?;
        let took = started.elapsed().as_secs_f64();
        *self.last_output_path.lock() = Some(output_path.clone());

        let raw = std::fs::read(&output_path).unwrap_or_default();
        let view = inline_view(&raw);
        let chars = view.chars().count();
        let mut result = cap_view_with_reader(&view, &output_path, self.marker_reader());
        let mut notes = Vec::new();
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
        if !notes.is_empty() {
            if !result.is_empty() && !result.ends_with('\n') {
                result.push('\n');
            }
            result.push_str(&notes.join("\n"));
        }
        let record = ToolOutputRecord {
            tool: "bash".into(),
            raw_output_path: output_path,
            raw_bytes: raw.len() as u64,
            truncated: chars > crate::output_cap::OUTPUT_INLINE_LIMIT,
            omitted_chars: chars.saturating_sub(
                crate::output_cap::OUTPUT_HEAD_CHARS + crate::output_cap::OUTPUT_TAIL_CHARS,
            ) * usize::from(chars > crate::output_cap::OUTPUT_INLINE_LIMIT),
            warnings: outcome.warnings,
        };
        Ok((result, record))
    }

    /// Limits used by `bash` when the sandbox sets none.
    pub fn bash_limits(&self) -> ProcessLimits {
        self.command_defaults.limits()
    }

    /// Search tools over a folder that may lie outside the workspace (isolated only): a sandbox
    /// rooted there answers; its results are prefixed with the folder.
    pub(crate) fn search_root(
        &self,
        path: &str,
    ) -> Result<(LocalSandbox, String, Option<PathBuf>), String> {
        let resolved = self.read_path(if path.trim().is_empty() { "." } else { path })?;
        if self.inside_workspace(&resolved) {
            let relative = ish_data_plane::paths::strip_canonical_prefix(&resolved, &self.root_dir)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let relative = if relative.is_empty() {
                ".".to_string()
            } else {
                relative
            };
            return Ok((self.clone(), relative, None));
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
        let mut scoped = self.clone();
        scoped.root_dir = ish_data_plane::paths::canonicalize(&dir).unwrap_or(dir.clone());
        Ok((scoped, name, Some(dir)))
    }
}

fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

fn format_seconds(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as u64)
    } else {
        format!("{value}")
    }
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

/// Dice coefficient over character bigrams.
fn similarity(a: &str, b: &str) -> f64 {
    let bigrams = |s: &str| -> Vec<(char, char)> {
        let chars: Vec<char> = s.to_lowercase().chars().collect();
        chars.windows(2).map(|w| (w[0], w[1])).collect()
    };
    let (x, y) = (bigrams(a), bigrams(b));
    if x.is_empty() || y.is_empty() {
        return if a.eq_ignore_ascii_case(b) { 1.0 } else { 0.0 };
    }
    let mut used = vec![false; y.len()];
    let mut shared = 0usize;
    for g in &x {
        if let Some(pos) = (0..y.len()).find(|&j| !used[j] && y[j] == *g) {
            used[pos] = true;
            shared += 1;
        }
    }
    2.0 * shared as f64 / (x.len() + y.len()) as f64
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
fn edit_summary(path: &str, count: usize, shown: &[(usize, String)]) -> String {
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
    /// Write, creating the file when missing; never truncated at open.
    Create,
}

impl Access {
    /// (read, write, create)
    fn flags(self) -> (bool, bool, bool) {
        match self {
            Access::Read => (true, false, false),
            Access::ReadWrite => (true, true, false),
            Access::Create => (false, true, true),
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
        /// Before the new file is created (an error is a failed creation).
        Create,
        /// The new file holds the content, before it gets the target's owner, group and mode.
        Written,
        /// Before the new file gets the target's mode (an error is a refused mode change).
        Mode,
        /// Before the new file is renamed over the target (an error is a failed rename).
        Rename,
        /// An in-place write emptied the target (an error is a failed write of the content).
        InPlaceTruncated,
    }

    /// Called with the step and the file it concerns: the new file, or the target for
    /// `InPlaceTruncated`.
    #[cfg(feature = "test-hooks")]
    pub type ReplaceHook = Box<dyn Fn(ReplaceStep, &Path) -> std::io::Result<()> + Send + Sync>;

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
        if let Some(hook) = HOOK.lock().as_ref() {
            return hook(step, path);
        }
        Ok(())
    }
}

#[cfg(not(feature = "test-hooks"))]
use replace_hooks::ReplaceStep;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use replace_hooks::{set_replace_hook, ReplaceHook, ReplaceStep};

/// The last part of the name of the new file a replace writes (`.<name>.<id>.ish-tmp`).
const TEMP_SUFFIX: &str = "ish-tmp";
/// Bytes of the target's name the new file's name keeps, so the target's name may be as long as
/// the file system allows (255 bytes, 143 on eCryptfs) and the new file's name still fits.
const TEMP_NAME_MAX_PREFIX: usize = 40;
/// How long a new file must have been left unchanged before a later replace of the same target
/// removes it as left by a crash. A replace in progress writes, then renames within seconds.
const STALE_TEMP_AGE: Duration = Duration::from_secs(600);

/// `.<name>.`, the name cut to at most [`TEMP_NAME_MAX_PREFIX`] bytes.
fn temp_prefix(name: &std::ffi::OsStr) -> String {
    let name = name.to_string_lossy();
    let mut end = name.len().min(TEMP_NAME_MAX_PREFIX);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!(".{}.", &name[..end])
}

/// Whether `name` is a new file of a replace whose name starts with `prefix`.
fn is_temp_of(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(TEMP_SUFFIX))
        .and_then(|rest| rest.strip_suffix('.'))
        .is_some_and(|id| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Removes the regular files of `dir` a crashed replace of the same target left: named like its
/// new files and unchanged for [`STALE_TEMP_AGE`]. Errors are ignored (a replace still in
/// progress whose file is removed falls back as for a failed rename).
fn remove_stale_temps(dir: &cap_std::fs::Dir, prefix: &str) {
    let Ok(entries) = dir.entries() else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_temp_of(name, prefix) {
            continue;
        }
        let stale = dir.symlink_metadata(name).is_ok_and(|metadata| {
            metadata.is_file()
                && metadata
                    .modified()
                    .ok()
                    .and_then(|modified| modified.into_std().elapsed().ok())
                    .is_some_and(|age| age >= STALE_TEMP_AGE)
        });
        if stale {
            let _ = dir.remove_file(name);
        }
    }
}

/// The new file of a replace: removed unless it is renamed over the target.
struct TempFile {
    file: std::fs::File,
}

impl TempFile {
    /// Creates `temp` in `dir`, never following a link and failing when it exists. Unix: 0600
    /// when it replaces an existing `target`, else the default mode. Windows: with `target`'s
    /// DACL when it exists (else the folder's), opened by no one else while this handle lives,
    /// and marked for deletion, so a crash never leaves it behind.
    #[cfg(not(windows))]
    fn create(
        dir: &cap_std::fs::Dir,
        temp: &str,
        _target: &Path,
        replaces: bool,
    ) -> std::io::Result<Self> {
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if replaces {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = replaces;
        Ok(Self {
            file: dir.open_with(temp, &options)?.into_std(),
        })
    }

    #[cfg(windows)]
    fn create(
        dir: &cap_std::fs::Dir,
        temp: &str,
        target: &Path,
        replaces: bool,
    ) -> std::io::Result<Self> {
        let descriptor = match replaces {
            true => Some(windows_replace::dacl_of(target)?),
            false => None,
        };
        let file = windows_replace::create_new(dir, temp, descriptor.as_deref())?;
        // Best effort: without it a crash could leave the file, which a later replace removes.
        let _ = windows_replace::set_delete(&file, true);
        Ok(Self { file })
    }

    /// The content is written: Windows takes back the mark for deletion (a renamed file must
    /// stay; one still to be removed gets it again).
    fn written(&mut self) {
        #[cfg(windows)]
        let _ = windows_replace::set_delete(&self.file, false);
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
        #[cfg(windows)]
        let renamed = windows_replace::rename(&self.file, dir, name);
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

    /// The extended attributes of `resolved` a new file must carry to replace it, or `None` when
    /// it cannot: the target belongs to another user (only root could hand the new file over, so
    /// it would be written twice), carries an attribute other than an SELinux label (a POSIX ACL,
    /// file capabilities, a macOS ACL or quarantine, user data: a new file never gets them), or
    /// its attributes cannot be read.
    pub(super) fn target_attributes(
        resolved: &Path,
        metadata: &std::fs::Metadata,
    ) -> Option<Vec<Attribute>> {
        let euid = effective_uid();
        if euid != 0 && metadata.uid() != euid {
            return None;
        }
        let attributes = xattr::of_path(resolved).ok()?;
        attributes
            .iter()
            .all(|(name, _)| name.as_slice() == b"security.selinux")
            .then_some(attributes)
    }

    /// Gives the written new file the target's owner and group, then its permission bits
    /// (set-user and set-group-ID bits only for root, as an in-place write by anyone else clears
    /// them), and checks its extended attributes equal `attributes`. False when any of that
    /// fails: the caller writes the target in place.
    pub(super) fn reproduce(
        file: &std::fs::File,
        temp: &Path,
        metadata: &std::fs::Metadata,
        attributes: &[Attribute],
    ) -> bool {
        // Owner and group first (a change of owner clears set-id bits), the mode last. Only root
        // (or the owner, for a group it is in) may set them; checked on the file itself, not by
        // the call's result.
        let _ = std::os::unix::fs::fchown(file, Some(metadata.uid()), Some(metadata.gid()));
        match file.metadata() {
            Ok(now) if (now.uid(), now.gid()) == (metadata.uid(), metadata.gid()) => {}
            _ => return false,
        }
        let mut mode = metadata.mode() & 0o7777;
        if effective_uid() != 0 {
            mode &= !0o6000;
        }
        let moded = replace_hooks::at(ReplaceStep::Mode, temp)
            .and_then(|()| file.set_permissions(std::fs::Permissions::from_mode(mode)));
        moded.is_ok() && xattr::of_file(file).is_ok_and(|now| now == attributes)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod xattr {
        use super::Attribute;
        use std::ffi::{CStr, CString};
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::AsRawFd;
        use std::path::Path;

        /// Attributes the kernel sets on every new file for its own bookkeeping, never for access.
        #[cfg(target_os = "macos")]
        const IGNORED: &[&[u8]] = &[b"com.apple.provenance"];
        #[cfg(target_os = "linux")]
        const IGNORED: &[&[u8]] = &[];

        enum Source<'a> {
            /// A path whose last component is not followed.
            Path(&'a CStr),
            Fd(libc::c_int),
        }

        pub(super) fn of_path(path: &Path) -> std::io::Result<Vec<Attribute>> {
            let path = CString::new(path.as_os_str().as_bytes())?;
            read(&Source::Path(&path))
        }

        pub(super) fn of_file(file: &std::fs::File) -> std::io::Result<Vec<Attribute>> {
            read(&Source::Fd(file.as_raw_fd()))
        }

        /// Every extended attribute (and on macOS the extended ACL, as `(extended ACL)`), sorted.
        fn read(source: &Source) -> std::io::Result<Vec<Attribute>> {
            let names = match sized(|buf, len| list(source, buf, len)) {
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
                let value = sized(|buf, len| get(source, &key, buf, len))?;
                attributes.push((name.to_vec(), value));
            }
            #[cfg(target_os = "macos")]
            if let Some(text) = acl_text(source)? {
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

        fn list(source: &Source, buf: *mut u8, len: usize) -> isize {
            let buf = buf.cast::<libc::c_char>();
            // SAFETY: `buf` is null with length 0 or holds `len` bytes; the path is NUL-terminated.
            unsafe {
                match source {
                    #[cfg(target_os = "linux")]
                    Source::Path(path) => libc::llistxattr(path.as_ptr(), buf, len),
                    #[cfg(target_os = "linux")]
                    Source::Fd(fd) => libc::flistxattr(*fd, buf, len),
                    #[cfg(target_os = "macos")]
                    Source::Path(path) => {
                        libc::listxattr(path.as_ptr(), buf, len, libc::XATTR_NOFOLLOW)
                    }
                    #[cfg(target_os = "macos")]
                    Source::Fd(fd) => libc::flistxattr(*fd, buf, len, 0),
                }
            }
        }

        fn get(source: &Source, name: &CStr, buf: *mut u8, len: usize) -> isize {
            let buf = buf.cast::<libc::c_void>();
            // SAFETY: as for `list`; the name is NUL-terminated.
            unsafe {
                match source {
                    #[cfg(target_os = "linux")]
                    Source::Path(path) => libc::lgetxattr(path.as_ptr(), name.as_ptr(), buf, len),
                    #[cfg(target_os = "linux")]
                    Source::Fd(fd) => libc::fgetxattr(*fd, name.as_ptr(), buf, len),
                    #[cfg(target_os = "macos")]
                    Source::Path(path) => libc::getxattr(
                        path.as_ptr(),
                        name.as_ptr(),
                        buf,
                        len,
                        0,
                        libc::XATTR_NOFOLLOW,
                    ),
                    #[cfg(target_os = "macos")]
                    Source::Fd(fd) => libc::fgetxattr(*fd, name.as_ptr(), buf, len, 0, 0),
                }
            }
        }

        #[cfg(target_os = "macos")]
        const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;

        #[cfg(target_os = "macos")]
        extern "C" {
            fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
            fn acl_get_link_np(path: *const libc::c_char, kind: libc::c_int) -> *mut libc::c_void;
            fn acl_to_text(acl: *mut libc::c_void, len: *mut libc::ssize_t) -> *mut libc::c_char;
            fn acl_free(object: *mut libc::c_void) -> libc::c_int;
        }

        /// The extended ACL as text, `None` when there is none.
        #[cfg(target_os = "macos")]
        fn acl_text(source: &Source) -> std::io::Result<Option<Vec<u8>>> {
            // SAFETY: a NUL-terminated path or an open descriptor; every object the calls return
            // is freed once.
            unsafe {
                let acl = match source {
                    Source::Path(path) => acl_get_link_np(path.as_ptr(), ACL_TYPE_EXTENDED),
                    Source::Fd(fd) => acl_get_fd_np(*fd, ACL_TYPE_EXTENDED),
                };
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

        pub(super) fn of_path(_: &std::path::Path) -> std::io::Result<Vec<Attribute>> {
            Ok(Vec::new())
        }

        pub(super) fn of_file(_: &std::fs::File) -> std::io::Result<Vec<Attribute>> {
            Ok(Vec::new())
        }
    }
}

/// Windows: the new file of a replace, created and renamed through handles.
#[cfg(windows)]
mod windows_replace {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use std::path::Path;

    type Handle = *mut c_void;

    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const DELETE: u32 = 0x0001_0000;
    const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
    const FILE_CREATE: u32 = 2;
    const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
    const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
    const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
    /// FILE_INFORMATION_CLASS FileRenameInformation.
    const FILE_RENAME_INFORMATION: i32 = 10;
    const FILE_DISPOSITION_INFO: i32 = 4;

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

    /// The error of a failed NT call.
    fn nt_error(status: i32) -> std::io::Error {
        // SAFETY: converts a status code; no preconditions.
        let code = unsafe { RtlNtStatusToDosError(status) };
        std::io::Error::from_raw_os_error(code as i32)
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn GetFileSecurityW(
            name: *const u16,
            requested: u32,
            descriptor: *mut c_void,
            length: u32,
            needed: *mut u32,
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
    }

    /// The security descriptor holding `target`'s DACL (as stored on it, inherited entries and
    /// the protection flag included), in a buffer aligned for it.
    pub(super) fn dacl_of(target: &Path) -> std::io::Result<Vec<u64>> {
        let name: Vec<u16> = target
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut needed = 0u32;
        // SAFETY: a NUL-terminated name; a null buffer of length 0 asks for the size only.
        unsafe {
            GetFileSecurityW(
                name.as_ptr(),
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        if needed == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut descriptor = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: the buffer holds at least `needed` bytes; the name is NUL-terminated.
        let read = unsafe {
            GetFileSecurityW(
                name.as_ptr(),
                DACL_SECURITY_INFORMATION,
                descriptor.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if read == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(descriptor)
    }

    /// Creates `name` in `dir` (relative to its handle, so a folder swapped for a link is not
    /// followed; never an existing file or a reparse point), with `descriptor` as its security
    /// descriptor from the start, or the folder's inherited one. Share mode 0: no one else can
    /// open its content while the handle lives. The handle may write, delete and rename it,
    /// whatever its DACL says (the creator gets the access it asks for).
    pub(super) fn create_new(
        dir: &cap_std::fs::Dir,
        name: &str,
        descriptor: Option<&[u64]>,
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
            security_descriptor: descriptor
                .map_or(std::ptr::null_mut(), |d| d.as_ptr() as *mut c_void),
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
                FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE,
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

    /// Marks the file to be deleted when its handle closes, or takes the mark back.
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
    /// file. The name is resolved from the folder's handle (never from the process's current
    /// folder, as a relative name given to `SetFileInformationByHandle` would be).
    pub(super) fn rename(
        file: &std::fs::File,
        dir: &cap_std::fs::Dir,
        name: &std::ffi::OsStr,
    ) -> std::io::Result<()> {
        let wide: Vec<u16> = name.encode_wide().collect();
        let offset = std::mem::offset_of!(RenameInfo, file_name_length) + 4;
        let size = (offset + wide.len() * 2 + 2).max(std::mem::size_of::<RenameInfo>());
        let mut buffer = vec![0u64; size.div_ceil(8)];
        let base = buffer.as_mut_ptr().cast::<u8>();
        // SAFETY: the buffer holds `size` bytes, aligned for RenameInfo, with room for the name
        // after its head.
        unsafe {
            base.cast::<RenameInfo>().write(RenameInfo {
                replace_if_exists: 1,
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
                FILE_RENAME_INFORMATION,
            )
        };
        if status < 0 {
            return Err(nt_error(status));
        }
        Ok(())
    }
}

/// Bytes `write` and `edit` write between checks of the call's interrupt flag.
const WRITE_CHUNK_BYTES: usize = 1024 * 1024;

/// Reads `file` to its end in 1 MiB steps, checking `interrupt` between them; `Ok(Err(size))`
/// when it holds more than `max` bytes (it grew after its size was checked).
fn read_bounded(
    file: std::fs::File,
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
        from = line_start + byte_offset as u64;
        reader.seek(SeekFrom::Start(from)).map_err(fail)?;
        // Move past the rest of a character the offset falls inside.
        loop {
            let buf = reader.fill_buf().map_err(fail)?;
            let (inside, rest) = (
                buf.iter().take_while(|b| (**b & 0xC0) == 0x80).count(),
                buf.len(),
            );
            reader.consume(inside);
            from += inside as u64;
            if inside < rest || rest == 0 {
                break;
            }
        }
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
        // The line's content up to its newline, at most one byte more than the budget.
        content.clear();
        let mut has_newline = false;
        loop {
            let buf = reader.fill_buf().map_err(fail)?;
            if buf.is_empty() {
                break;
            }
            let window = &buf[..buf.len().min(budget + 1 - content.len())];
            if let Some(i) = window.iter().position(|b| *b == b'\n') {
                content.extend_from_slice(&window[..i]);
                reader.consume(i + 1);
                has_newline = true;
                break;
            }
            let taken = window.len();
            content.extend_from_slice(window);
            reader.consume(taken);
            if content.len() > budget {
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
        // A single line longer than the cap: return a piece, cut at a character boundary (the
        // byte after the piece is not a continuation byte). Bytes that are all continuation
        // bytes (invalid UTF-8) are cut at the cap, so paging always moves on.
        let full = budget.min(content.len());
        let mut cut = full;
        while cut > 0 && cut < content.len() && (content[cut] & 0xC0) == 0x80 {
            cut -= 1;
        }
        if cut == 0 {
            cut = full;
        }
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

    fn sandbox(dir: &tempfile::TempDir) -> LocalSandbox {
        LocalSandbox::new(dir.path().to_str().unwrap())
            .with_output_dir(dir.path().join("..").join(format!("out-{}", short_id())))
    }

    /// Reads a whole file back through successive paged reads.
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
