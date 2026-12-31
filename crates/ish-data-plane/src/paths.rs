//! Cross-platform path canonicalization that returns normal Windows paths (without the `\\?\`
//! verbatim prefix) whenever the path is representable as a normal Win32 path.
//!
//! `std::fs::canonicalize` on Windows always returns verbatim paths (`\\?\C:\...` or
//! `\\?\UNC\...`), which break equality checks and tooling in host SDKs (Go, Java, C#, Python,
//! TypeScript) that expect normal drive or UNC paths. Following the same safety rules as `dunce`,
//! this module strips the verbatim prefix only when the resulting path is valid under normal Win32
//! path rules (length below `MAX_PATH`, no reserved DOS device names, no trailing spaces or dots,
//! no forward slashes or illegal characters, and no `.`/`..` components).

use std::borrow::Cow;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Win32 `MAX_PATH` is 260 UTF-16 code units including the trailing NUL terminator, so a normal
/// path without the verbatim prefix must be strictly shorter than 260 UTF-16 code units.
const WIN32_MAX_PATH_UTF16: usize = 260;

/// The folder programs keep a user's data in on this platform, of the environment `env` reads: relative when it names
/// no home folder.
pub fn user_data_dir(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    // An empty variable is an unset one: it would name the current folder.
    let env = |name: &str| env(name).filter(|value| !value.is_empty());
    let home = env("HOME").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        return home
            .unwrap_or_default()
            .join("Library")
            .join("Application Support");
    }
    if cfg!(windows) {
        if let Some(appdata) = env("APPDATA") {
            return PathBuf::from(appdata);
        }
        return env("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("AppData")
            .join("Roaming");
    }
    if let Some(xdg) = env("XDG_DATA_HOME") {
        return PathBuf::from(xdg);
    }
    home.unwrap_or_default().join(".local").join("share")
}

/// Canonicalizes `path` and, on Windows, converts the result from verbatim (`\\?\...`) form to a
/// normal path whenever the path is safely representable without the verbatim prefix.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let canonical = std::fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        Ok(simplify_windows_verbatim_path(canonical))
    }
    #[cfg(not(windows))]
    {
        Ok(canonical)
    }
}

/// Converts a Windows verbatim path (`\\?\C:\...` or `\\?\UNC\server\share\...`) into its normal
/// Win32 path form when safely representable; leaves all other paths (including Unix paths and
/// non-UTF-8 paths) unchanged.
pub fn simplify_windows_verbatim_path(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    match simplify_windows_verbatim_str(text) {
        Cow::Borrowed(_) => path,
        Cow::Owned(simplified) => PathBuf::from(simplified),
    }
}

/// Pure, platform-independent implementation of Windows verbatim-prefix stripping.
///
/// Returns `Cow::Owned` with the normal Win32 path when `path` is a representable verbatim path,
/// or `Cow::Borrowed(path)` when it is not a verbatim path or cannot safely drop `\\?\`.
pub fn simplify_windows_verbatim_str(path: &str) -> Cow<'_, str> {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return Cow::Borrowed(path);
    };

    let (candidate, components_tail, min_components) =
        if let Some(unc) = strip_ascii_prefix_ignore_case(rest, r"UNC\") {
            // `\\?\UNC\server\share` -> `\\server\share`
            (format!(r"\\{unc}"), unc, 2usize)
        } else {
            // `\\?\C:\...` -> `C:\...` (require drive letter + `:\`; `\\?\C:` is not a root path)
            let bytes = rest.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'\\'
            {
                (rest.to_owned(), &rest[3..], 0usize)
            } else {
                return Cow::Borrowed(path);
            }
        };

    if candidate.encode_utf16().count() >= WIN32_MAX_PATH_UTF16 {
        return Cow::Borrowed(path);
    }

    if !valid_normal_win32_tail(components_tail, min_components) {
        return Cow::Borrowed(path);
    }

    Cow::Owned(candidate)
}

/// Strips `root` from `path`, handling the Windows boundary case where `root` was simplified to a
/// normal path (`< 260` UTF-16 code units) while a deeper `path` remained verbatim (`>= 260`
/// UTF-16 code units or with a non-normal component).
pub fn strip_canonical_prefix<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(rel);
    }
    #[cfg(windows)]
    if let (Some(path_str), Some(root_str)) = (path.to_str(), root.to_str()) {
        if path_str.starts_with(r"\\?\") && !root_str.starts_with(r"\\?\") {
            let verbatim_root = if let Some(unc) = root_str.strip_prefix(r"\\") {
                format!(r"\\?\UNC\{unc}")
            } else {
                format!(r"\\?\{root_str}")
            };
            if let Ok(rel) = path.strip_prefix(&verbatim_root) {
                return Some(rel);
            }
        }
    }
    None
}

fn strip_ascii_prefix_ignore_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&input[prefix.len()..])
    } else {
        None
    }
}

fn valid_normal_win32_tail(tail: &str, min_components: usize) -> bool {
    if tail.is_empty() {
        return min_components == 0;
    }
    if tail.contains('/') {
        return false;
    }
    let mut count = 0usize;
    for component in tail.split('\\') {
        if component.is_empty() || !is_valid_win32_component(component) {
            return false;
        }
        count += 1;
    }
    count >= min_components
}

fn is_valid_win32_component(component: &str) -> bool {
    if component == "." || component == ".." {
        return false;
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return false;
    }
    if component.bytes().any(|b| {
        b < 0x20
            || matches!(
                b,
                b'<' | b'>' | b':' | b'"' | b'/' | b'\\' | b'|' | b'?' | b'*'
            )
    }) {
        return false;
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ');
    !is_reserved_dos_device_name(stem)
}

fn is_reserved_dos_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// The most links one walk of a path follows.
const MAX_LINK_HOPS: usize = 40;

/// The `\\server\share` (or `\\?`, `\\.`) prefix of a Windows path that starts with two
/// separators, when the workspace `root` is not on that same share; `None` for any other path.
/// Lexical only: nothing is opened. A verbatim `\\?\UNC\server\share` names the share as
/// `\\server\share`.
/// `C:name`, also behind a `\\?\` or `\\.\` prefix: on Windows a path relative to the current folder of
/// that drive, which only the process knows. A bare `C:` is one too.
pub fn drive_relative(path: &str) -> bool {
    let path = path.replace('\\', "/");
    let rest = ["//?/", "//./", "/??/"]
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix))
        .unwrap_or(&path);
    let bytes = rest.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes.get(2) != Some(&b'/')
}

pub fn network_or_device_path(path: &str, root: &Path) -> Option<String> {
    let normalized = path.replace('/', "\\");
    // `\??\…` is passed to the system as a native path, a share or device included.
    if normalized.starts_with("\\??\\") {
        return Some("\\??".to_string());
    }
    let rest = normalized.strip_prefix("\\\\")?;
    let share = |rest: &str| -> String {
        let rest = rest
            .strip_prefix("?\\UNC\\")
            .or_else(|| rest.strip_prefix("?\\unc\\"))
            .unwrap_or(rest);
        let mut parts = rest.split('\\').filter(|part| !part.is_empty());
        let server = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("");
        format!("\\\\{server}\\{name}").to_lowercase()
    };
    let prefix = share(rest);
    let root = root.to_string_lossy().replace('/', "\\");
    let root_share = root.strip_prefix("\\\\").map(share);
    // `\\?\C:\…` and `\\.\…` are a verbatim or device path, never the workspace's share.
    let device = rest.starts_with("?\\") && !rest.to_lowercase().starts_with("?\\unc\\")
        || rest.starts_with(".\\")
        || rest == "?"
        || rest == ".";
    if !device && root_share.as_deref() == Some(prefix.as_str()) {
        return None;
    }
    Some(prefix)
}

/// The network or device path ([`network_or_device_path`]) a link on the way of `path` leads to.
/// Only the text of the links is read: a link to such a place is not followed.
pub fn link_to_network_path(path: &Path, root: &Path) -> Option<String> {
    let mut found = None;
    walk_links(path, &mut |_, target| {
        let text = target.to_string_lossy().replace('/', "\\");
        // `\\?\C:\…`, how Windows stores some links, is an ordinary folder of a drive.
        let drive = text
            .strip_prefix(r"\\?\")
            .is_some_and(|rest| rest.as_bytes().get(1) == Some(&b':'));
        if !drive {
            found = network_or_device_path(&text, root);
        }
        found.is_none()
    });
    found
}

/// Renames `from` over `to` in one step: how a file is replaced, everywhere. See [`while_refused`].
pub fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    // What Windows never replaces: waiting would not help.
    let never =
        || fs::metadata(to).is_ok_and(|found| found.is_dir() || found.permissions().readonly());
    while_refused(cfg!(windows), REPLACE_WAIT, never, || fs::rename(from, to))
}

/// How long a replace that Windows refuses is tried again.
pub const REPLACE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Runs `replace`, a rename over a file, and on Windows runs it again while it is refused as access denied or as
/// a sharing violation, for at most `wait`, unless `never` says that it cannot succeed. Windows refuses to replace
/// a file while another thread or process is replacing it, or holds it open without sharing its removal (a virus
/// scanner, an indexer): both pass within moments, and there is no call that waits for them. Elsewhere a rename
/// over a file succeeds or fails at once.
pub fn while_refused(
    windows: bool,
    wait: std::time::Duration,
    never: impl Fn() -> bool,
    mut replace: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION
    const PASSING: [i32; 2] = [5, 32];
    let started = std::time::Instant::now();
    let mut pause = std::time::Duration::from_millis(1);
    loop {
        match replace() {
            Err(error)
                if windows
                    && error
                        .raw_os_error()
                        .is_some_and(|code| PASSING.contains(&code))
                    && started.elapsed() < wait
                    && !never() =>
            {
                std::thread::sleep(pause);
                pause = (pause * 2).min(std::time::Duration::from_millis(50));
            }
            done => return done,
        }
    }
}

/// What `text`, as a caller of a file tool writes it, opens from `folder`: links followed and `..` applied
/// in the order the system follows them, so that `link/..` is the parent of where the link leads. The file
/// tools open what this returns and the permission check judges it, so that the two cannot differ. Where
/// something does not exist yet, the result is where creating it would put it.
pub fn opened_path(folder: &Path, text: &str) -> PathBuf {
    let joined = folder.join(text);
    canonicalize(&joined).unwrap_or_else(|_| resolve_through_links(&joined))
}

/// Where `path` leads when it does not (fully) exist, or cannot be canonicalised: component by component,
/// following every symlink, dangling ones and the last component included, and applies `..` to the real
/// folder reached so far. From the first component that does not exist, the rest is appended as named (with
/// `..` removing the previous name). A link loop stops the walk; the rest is appended as named, and opening
/// the result then fails.
pub fn resolve_through_links(path: &Path) -> PathBuf {
    let resolved = walk_links(path, &mut |_, _| true);
    // The folders that exist are spelled as the file system spells them (on a file system that
    // ignores case, `resolved` may hold a name written in another case), so the result compares
    // with a canonical workspace path; the names that do not exist yet follow as written.
    let mut head = resolved.clone();
    let mut tail = Vec::new();
    loop {
        if let Ok(canonical) = canonicalize(&head) {
            let mut out = canonical;
            for name in tail.iter().rev() {
                out.push(name);
            }
            return out;
        }
        match (
            head.file_name().map(|name| name.to_os_string()),
            head.parent(),
        ) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                head = parent.to_path_buf();
            }
            _ => return resolved,
        }
    }
}

/// The walk of a path that does not fully exist. `follow` gets each link with its target and says whether
/// to go on; when it says no, the walk ends there.
pub fn walk_links(path: &Path, follow: &mut dyn FnMut(&Path, &Path) -> bool) -> PathBuf {
    enum Part {
        Root(PathBuf),
        Parent,
        Name(std::ffi::OsString),
    }
    fn parts(path: &Path) -> Vec<Part> {
        let mut parts = Vec::new();
        let mut root = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => {
                    root.push(component.as_os_str());
                    continue;
                }
                _ => {}
            }
            if !root.as_os_str().is_empty() {
                parts.push(Part::Root(std::mem::take(&mut root)));
            }
            match component {
                Component::ParentDir => parts.push(Part::Parent),
                Component::Normal(name) => parts.push(Part::Name(name.to_os_string())),
                _ => {}
            }
        }
        if !root.as_os_str().is_empty() {
            parts.push(Part::Root(root));
        }
        parts
    }

    let mut pending = parts(path);
    pending.reverse();
    let mut resolved = PathBuf::new();
    let mut hops = 0usize;
    let mut walking = true;
    while let Some(part) = pending.pop() {
        match part {
            Part::Root(root) => resolved = root,
            Part::Parent => {
                resolved.pop();
            }
            Part::Name(name) => {
                let candidate = resolved.join(&name);
                if !walking {
                    resolved = candidate;
                    continue;
                }
                match fs::symlink_metadata(&candidate) {
                    Ok(meta) if meta.file_type().is_symlink() && hops < MAX_LINK_HOPS => {
                        hops += 1;
                        match fs::read_link(&candidate) {
                            Ok(target) => {
                                let target = simplify_windows_verbatim_path(target);
                                if !follow(&candidate, &target) {
                                    return candidate;
                                }
                                // A relative target continues from the link's folder (`resolved`).
                                let mut next = parts(&target);
                                next.reverse();
                                pending.extend(next);
                            }
                            Err(_) => {
                                resolved = candidate;
                                walking = false;
                            }
                        }
                    }
                    Ok(meta) if !meta.file_type().is_symlink() => resolved = candidate,
                    _ => {
                        resolved = candidate;
                        walking = false;
                    }
                }
            }
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::{
        canonicalize, simplify_windows_verbatim_path, simplify_windows_verbatim_str,
        strip_canonical_prefix,
    };

    #[test]
    fn a_replace_that_windows_refuses_for_a_moment_is_made_again() {
        use std::time::Duration;
        let refused = |code: i32, times: u32, windows: bool, never: bool, wait: Duration| {
            let mut left = times;
            let done = super::while_refused(
                windows,
                wait,
                || never,
                || {
                    if left == 0 {
                        return Ok(());
                    }
                    left -= 1;
                    Err(std::io::Error::from_raw_os_error(code))
                },
            );
            (
                done.err().and_then(|error| error.raw_os_error()),
                times - left,
            )
        };
        let long = Duration::from_secs(60);
        for code in [5, 32] {
            assert_eq!(refused(code, 3, true, false, long), (None, 3));
            // Elsewhere, and when it cannot succeed, the first answer stands.
            assert_eq!(refused(code, 3, false, false, long), (Some(code), 1));
            assert_eq!(refused(code, 3, true, true, long), (Some(code), 1));
            // It is not tried for ever.
            assert_eq!(
                refused(code, 3, true, false, Duration::ZERO),
                (Some(code), 1)
            );
        }
        assert_eq!(refused(2, 3, true, false, long), (Some(2), 1));
    }
    use std::path::{Path, PathBuf};

    #[test]
    fn simplify_windows_verbatim_strips_representable_drive_and_unc_paths() {
        assert_eq!(
            simplify_windows_verbatim_str(
                r"\\?\C:\Users\runneradmin\AppData\Local\Temp\Test123\001"
            ),
            r"C:\Users\runneradmin\AppData\Local\Temp\Test123\001"
        );
        assert_eq!(simplify_windows_verbatim_str(r"\\?\C:\"), r"C:\");
        assert_eq!(
            simplify_windows_verbatim_str(r"\\?\d:\work\file.txt"),
            r"d:\work\file.txt"
        );
        assert_eq!(
            simplify_windows_verbatim_str(r"\\?\UNC\server\share\dir\file.txt"),
            r"\\server\share\dir\file.txt"
        );
        assert_eq!(
            simplify_windows_verbatim_str(r"\\?\UNC\server\share"),
            r"\\server\share"
        );
        assert_eq!(
            simplify_windows_verbatim_path(PathBuf::from(r"\\?\C:\Temp\sandbox")),
            PathBuf::from(r"C:\Temp\sandbox")
        );
    }

    #[test]
    fn simplify_windows_verbatim_preserves_non_verbatim_and_non_representable_paths() {
        for unchanged in [
            r"C:\Users\runneradmin\Temp",
            r"\\server\share\dir",
            "/tmp/sandbox",
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\dir",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\dir",
            r"\\?\C:relative",
            r"\\?\UNC\server",
            r"\\?\UNC\server\",
            r"\\?\C:\dir\CON",
            r"\\?\C:\dir\nul.txt",
            r"\\?\C:\dir\COM1",
            r"\\?\C:\dir\lpt9.log",
            r"\\?\C:\dir\aux .txt",
            r"\\?\C:\dir\trailing_dot.",
            r"\\?\C:\dir\trailing_space ",
            r"\\?\C:\dir\..\other",
            r"\\?\C:\dir\.\other",
            r"\\?\C:\dir/forward",
            r"\\?\C:\dir\bad:name",
            r"\\?\C:\dir\\double",
            r"\\?\C:\dir\",
        ] {
            assert_eq!(
                simplify_windows_verbatim_str(unchanged),
                unchanged,
                "expected path to remain unchanged: {unchanged}"
            );
        }

        let long_path = format!(r"\\?\C:\{}", "a".repeat(257));
        assert_eq!(simplify_windows_verbatim_str(&long_path), long_path);

        let max_representable = format!(r"\\?\C:\{}", "a".repeat(256));
        assert_eq!(
            simplify_windows_verbatim_str(&max_representable),
            format!(r"C:\{}", "a".repeat(256))
        );
    }

    #[test]
    fn canonicalize_returns_existing_canonical_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let resolved = canonicalize(dir.path()).expect("canonicalize");
        assert!(resolved.is_absolute());
        assert!(resolved.is_dir());
        assert_eq!(
            strip_canonical_prefix(&resolved.join("nested.txt"), &resolved),
            Some(Path::new("nested.txt"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn canonicalize_strips_verbatim_prefix_on_windows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let resolved = canonicalize(dir.path()).expect("canonicalize");
        let text = resolved.to_string_lossy();
        assert!(
            !text.starts_with(r"\\?\"),
            "expected normal Windows path without verbatim prefix, got: {text}"
        );
        assert!(resolved.is_absolute());
        assert!(resolved.is_dir());
    }
}
