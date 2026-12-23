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
use std::io;
use std::path::{Path, PathBuf};

/// Win32 `MAX_PATH` is 260 UTF-16 code units including the trailing NUL terminator, so a normal
/// path without the verbatim prefix must be strictly shorter than 260 UTF-16 code units.
const WIN32_MAX_PATH_UTF16: usize = 260;

/// The folder programs keep a user's data in on this platform, of the environment `env` reads: relative when it names
/// no home folder.
pub fn user_data_dir(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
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
    if let Some(xdg) = env("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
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

#[cfg(test)]
mod tests {
    use super::{
        canonicalize, simplify_windows_verbatim_path, simplify_windows_verbatim_str,
        strip_canonical_prefix,
    };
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
