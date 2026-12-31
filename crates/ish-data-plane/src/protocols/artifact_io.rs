use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// The refusal of a file name that leaves the storage directory.
pub const OUTSIDE_STORAGE: &str = "Access outside storage_dir is denied.";

fn relative_storage_path(filename: &str) -> Result<PathBuf, String> {
    let rel = Path::new(filename);
    if rel.is_absolute()
        || rel.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(OUTSIDE_STORAGE.to_string());
    }
    Ok(rel.to_path_buf())
}

fn open_storage_root(storage_dir: &str) -> Result<cap_std::fs::Dir, String> {
    cap_std::fs::Dir::open_ambient_dir(storage_dir, cap_std::ambient_authority())
        .map_err(|error| format!("Cannot open storage directory: {error}"))
}

fn safe_filename_part(value: &str) -> String {
    let sanitized: String = value
        .chars()
        .take(64)
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "unknown".to_string()
    } else {
        sanitized
    }
}

/// Writes `bytes` to `file` so that only its owner can read it, whole or not at all: under a new name beside it,
/// then renamed over it. A link at `file` is replaced, not written through.
fn write_private(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let partial = file.with_file_name(format!(".offload-{}.partial", uuid::Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&partial)
        .and_then(|mut open| std::io::Write::write_all(&mut open, bytes))
        .and_then(|()| crate::paths::replace_file(&partial, file));
    if written.is_err() {
        let _ = fs::remove_file(&partial);
    }
    written
}

/// Saves an output over `max_bytes` in `offload_dir`, readable by its owner only (Unix; on Windows it has the access
/// list of the folder), and returns the text that stands for it. `None` when it is not over the limit or cannot be saved.
pub fn offload_large_output(
    output: &str,
    max_bytes: usize,
    offload_dir: &str,
    entity_name: &str,
    span_id: &str,
    preview_chars: usize,
) -> Option<String> {
    let byte_len = output.len();
    if byte_len <= max_bytes {
        return None;
    }
    let dir = Path::new(offload_dir);
    if crate::private_fs::create_private_dir_all(dir).is_err() {
        return None;
    }
    let identity = format!("{entity_name}\0{span_id}");
    let identity_hash = crate::crypto::hash_sha256(identity.as_bytes());
    let fp = dir.join(format!(
        "offload_{}_{}_{}.txt",
        safe_filename_part(entity_name),
        safe_filename_part(span_id),
        &identity_hash[..12]
    ));
    if write_private(&fp, output.as_bytes()).is_err() {
        return None;
    }
    let abs = crate::paths::canonicalize(&fp).ok()?;
    // A real file URL on every platform (`file:///C:/...` on Windows), not `file://` + native path.
    let url = url::Url::from_file_path(&abs).ok()?;
    let preview: String = output.chars().take(preview_chars).collect();
    Some(format!(
        "[Output truncated: {} bytes offloaded to {}]\nPreview:\n{}...",
        byte_len, url, preview
    ))
}

pub fn context_check_storage_path(storage_dir: &str, filename: &str) -> Result<PathBuf, String> {
    let base = crate::paths::canonicalize(storage_dir)
        .map_err(|e| format!("Cannot resolve storage directory: {e}"))?;
    let rel = Path::new(filename);
    if rel.is_absolute()
        || rel.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(OUTSIDE_STORAGE.to_string());
    }

    let mut candidate = base.clone();
    for component in rel.components() {
        if let Component::Normal(part) = component {
            candidate.push(part);
            // Resolve every existing component so an in-tree symlink cannot
            // redirect a later read or write outside the configured root.
            if candidate.exists() {
                let resolved = crate::paths::canonicalize(&candidate)
                    .map_err(|e| format!("Cannot resolve storage path: {e}"))?;
                if crate::paths::strip_canonical_prefix(&resolved, &base).is_none() {
                    return Err(OUTSIDE_STORAGE.to_string());
                }
                candidate = resolved;
            }
        }
    }
    if crate::paths::strip_canonical_prefix(&candidate, &base).is_none() {
        return Err(OUTSIDE_STORAGE.to_string());
    }
    Ok(candidate)
}

pub fn context_check_storage_path_optional(
    storage_dir: Option<&str>,
    filename: &str,
) -> Result<PathBuf, String> {
    let root = storage_dir
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "Context has no storage_dir configured.".to_string())?;
    context_check_storage_path(root, filename)
}

/// Create and canonicalize a context artifact root before any rooted operations.
pub fn context_create_storage_dir(storage_dir: &str) -> Result<PathBuf, String> {
    if storage_dir.trim().is_empty() {
        return Err("storage_dir must not be empty".to_string());
    }
    fs::create_dir_all(storage_dir)
        .map_err(|error| format!("Cannot create storage directory: {error}"))?;
    crate::paths::canonicalize(storage_dir)
        .map_err(|error| format!("Cannot resolve storage directory: {error}"))
}

pub fn context_write_file(
    storage_dir: &str,
    filename: &str,
    content: &str,
) -> Result<String, String> {
    let relative = relative_storage_path(filename)?;
    let root = open_storage_root(storage_dir)?;
    if let Some(parent) = relative
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        root.create_dir_all(parent)
            .map_err(|error| format!("Cannot create artifact directory: {error}"))?;
    }
    let mut options = cap_std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    let mut file = root
        .open_with(&relative, &options)
        .map_err(|error| format!("Cannot write artifact: {error}"))?;
    std::io::Write::write_all(&mut file, content.as_bytes())
        .map_err(|error| format!("Cannot write artifact: {error}"))?;
    let base = crate::paths::canonicalize(storage_dir)
        .map_err(|error| format!("Cannot resolve storage directory: {error}"))?;
    Ok(base.join(relative).to_string_lossy().into_owned())
}

/// The largest artifact [`context_read_file`] returns whole.
pub const MAX_ARTIFACT_READ_BYTES: u64 = 10 * 1024 * 1024;

pub fn context_read_file(storage_dir: &str, filename: &str) -> Result<String, String> {
    let relative = relative_storage_path(filename)?;
    let root = open_storage_root(storage_dir)?;
    let file = root.open(&relative).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("Artifact '{filename}' not found.")
        } else {
            format!("Cannot read artifact: {error}")
        }
    })?;
    // Read through the limit, not by the size the file system reports: the file may grow.
    let mut bytes = Vec::new();
    file.take(MAX_ARTIFACT_READ_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Cannot read artifact: {error}"))?;
    if bytes.len() as u64 > MAX_ARTIFACT_READ_BYTES {
        return Err(format!(
            "Cannot read artifact: '{filename}' is larger than {MAX_ARTIFACT_READ_BYTES} bytes."
        ));
    }
    String::from_utf8(bytes).map_err(|_| "Cannot read artifact: it is not UTF-8 text.".to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        context_check_storage_path_optional, context_read_file, context_write_file,
        offload_large_output,
    };

    #[test]
    fn an_artifact_over_the_read_limit_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().to_str().unwrap();
        let file = std::fs::File::create(root.path().join("big.txt")).unwrap();
        file.set_len(super::MAX_ARTIFACT_READ_BYTES).unwrap();
        assert_eq!(
            context_read_file(folder, "big.txt").unwrap().len() as u64,
            super::MAX_ARTIFACT_READ_BYTES
        );
        file.set_len(super::MAX_ARTIFACT_READ_BYTES + 1).unwrap();
        let error = context_read_file(folder, "big.txt").unwrap_err();
        assert!(error.contains("is larger than 10485760 bytes"), "{error}");
    }

    #[test]
    fn optional_context_storage_root_policy_is_shared() {
        assert_eq!(
            context_check_storage_path_optional(None, "notes.txt").unwrap_err(),
            "Context has no storage_dir configured."
        );
    }

    #[test]
    fn offload_names_cannot_escape_directory_through_entity_or_span() {
        let directory = std::env::temp_dir().join(format!("ish-offload-{}", uuid::Uuid::new_v4()));
        let outside = directory.parent().unwrap().join("escape_target.txt");
        let result = offload_large_output(
            "payload that must be written",
            1,
            directory.to_str().unwrap(),
            "../../escape",
            "..\\..\\escape_target",
            8,
        )
        .unwrap();

        assert!(result.contains("Preview:"));
        let entries = std::fs::read_dir(&directory)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].file_type().unwrap().is_file());
        assert!(!outside.exists());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn offload_reports_a_file_url_that_resolves_to_the_written_file() {
        let directory = tempfile::tempdir().unwrap();
        let result = offload_large_output(
            "0123456789",
            4,
            directory.path().to_str().unwrap(),
            "parity",
            "probe",
            3,
        )
        .unwrap();
        let start = result.find("file:///").unwrap();
        let end = start + result[start..].find(']').unwrap();
        let path = url::Url::parse(&result[start..end])
            .unwrap()
            .to_file_path()
            .unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "0123456789");
    }

    #[cfg(unix)]
    #[test]
    fn offloaded_output_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::private_fs::test_support::Umask022::set();
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("offload");
        let other = root.path().join("other.txt");
        std::fs::write(&other, "untouched").unwrap();
        let offload = |text: &str| {
            offload_large_output(text, 1, directory.to_str().unwrap(), "agent", "span", 0).unwrap()
        };
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        offload("first output");
        let file = std::fs::read_dir(&directory)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!((mode(&directory), mode(&file)), (0o700, 0o600));

        // What is at the name already, readable by all or a link elsewhere, is replaced and not written into.
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&other, &file).unwrap();
        offload("second output");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "untouched");
        assert!(std::fs::symlink_metadata(&file).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "second output");
        assert_eq!(mode(&file), 0o600);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
    }

    #[test]
    fn failed_offload_never_returns_a_stub_for_a_missing_file() {
        let parent =
            std::env::temp_dir().join(format!("ish-offload-parent-{}", uuid::Uuid::new_v4()));
        std::fs::write(&parent, "not a directory").unwrap();
        assert!(offload_large_output(
            "long payload",
            1,
            parent.to_str().unwrap(),
            "agent",
            "span",
            5
        )
        .is_none());
        let _ = std::fs::remove_file(parent);
    }

    #[test]
    fn offload_write_failure_returns_none_instead_of_a_dead_link() {
        let directory = tempfile::tempdir().unwrap();
        let entity_name = "agent";
        let span_id = "span";
        let identity_hash =
            crate::crypto::hash_sha256(format!("{entity_name}\0{span_id}").as_bytes());
        let expected_file = directory.path().join(format!(
            "offload_{entity_name}_{span_id}_{}.txt",
            &identity_hash[..12]
        ));
        std::fs::create_dir(&expected_file).unwrap();
        assert!(offload_large_output(
            "long payload",
            1,
            directory.path().to_str().unwrap(),
            entity_name,
            span_id,
            5
        )
        .is_none());
    }

    #[test]
    fn context_artifact_operations_are_rooted_and_reject_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        context_write_file(root.path().to_str().unwrap(), "nested/file.txt", "inside").unwrap();
        assert_eq!(
            context_read_file(root.path().to_str().unwrap(), "nested/file.txt").unwrap(),
            "inside"
        );

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
            assert!(
                context_write_file(root.path().to_str().unwrap(), "escape/leak.txt", "nope")
                    .is_err()
            );
            assert!(context_read_file(root.path().to_str().unwrap(), "escape/secret.txt").is_err());
            assert!(!outside.path().join("leak.txt").exists());
        }
    }
}
