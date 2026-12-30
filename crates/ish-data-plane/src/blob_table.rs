use crate::private_fs::create_private_dir_all;
use dashmap::DashMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Default upper bound for blob payloads retained in the in-memory cache.
pub const DEFAULT_BLOB_CACHE_CAPACITY_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_CROSS_SDK_BLOB_CACHE_CAPACITY_BYTES: i128 = 9_007_199_254_740_991;

/// Validate a host-supplied blob cache capacity using the portable cross-SDK
/// integer range before converting it to this platform's `usize`.
pub fn normalize_blob_cache_capacity_bytes(capacity: i128) -> Result<usize, String> {
    if capacity < 0 {
        return Err("cache_capacity_bytes must be a non-negative integer".into());
    }
    if capacity > MAX_CROSS_SDK_BLOB_CACHE_CAPACITY_BYTES {
        return Err("cache_capacity_bytes exceeds the cross-SDK safe integer range".into());
    }
    usize::try_from(capacity)
        .map_err(|_| "cache_capacity_bytes exceeds this platform's range".into())
}

fn home_directory(
    home: Option<std::ffi::OsString>,
    user_profile: Option<std::ffi::OsString>,
) -> PathBuf {
    home.filter(|path| !path.is_empty())
        .or(user_profile.filter(|path| !path.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `home`'s own blob folder, readable by the user only, also when an earlier release made it.
fn default_folder(home: PathBuf) -> PathBuf {
    let folder = home.join(".ish").join("blobs");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Not through a link: what it leads to is not this folder.
        if std::fs::symlink_metadata(&folder).is_ok_and(|there| there.is_dir()) {
            let _ = std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700));
        }
    }
    folder
}

/// Put `data` in `file`, readable by the user only, as a whole or not at all.
fn write_private(file: &Path, data: &[u8]) -> io::Result<()> {
    // A name of its own, which is not the name of a blob.
    let temporary = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&temporary).and_then(|mut open| {
        open.write_all(data)?;
        open.sync_all()?;
        drop(open);
        crate::paths::replace_file(&temporary, file)
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

fn is_full_digest(stem: &str) -> bool {
    stem.len() == 64 && stem.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The digest of a handle of a form ish makes (`$BLOB:` or `$DATA:`, then the 16 or 64 lowercase hex digits of a
/// SHA-256), else `None`. Only such a text becomes part of a path.
fn handle_digest(ref_key: &str) -> Option<&str> {
    let digest = ref_key
        .strip_prefix("$BLOB:")
        .or_else(|| ref_key.strip_prefix("$DATA:"))?;
    (matches!(digest.len(), 16 | 64)
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
    .then_some(digest)
}

#[derive(Default)]
struct BlobCache {
    entries: HashMap<String, Arc<[u8]>>,
    insertion_order: VecDeque<String>,
    bytes: usize,
}

impl BlobCache {
    fn get(&self, key: &str) -> Option<Arc<[u8]>> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: String, value: Arc<[u8]>, capacity_bytes: usize) {
        if capacity_bytes == 0 || value.len() > capacity_bytes {
            self.remove(&key);
            return;
        }

        // Blob names are content-addressed, so an existing entry for this key
        // has the same immutable payload. Keep its original FIFO position.
        if self.entries.contains_key(&key) {
            return;
        }
        self.bytes = self.bytes.saturating_add(value.len());
        self.insertion_order.push_back(key.clone());
        self.entries.insert(key, value);

        while self.bytes > capacity_bytes {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(evicted.len());
            }
        }
    }

    fn remove(&mut self, key: &str) -> Option<Arc<[u8]>> {
        let value = self.entries.remove(key)?;
        self.bytes = self.bytes.saturating_sub(value.len());
        self.insertion_order.retain(|cached| cached != key);
        Some(value)
    }
}

#[derive(Clone)]
pub struct BlobTable {
    storage_dir: PathBuf,
    // Byte-bounded FIFO cache mapping full 64-hex refs to bytes. Disk remains
    // the source of truth, so evicted payloads can be integrity-checked and
    // loaded again without changing handle semantics.
    cache: Arc<Mutex<BlobCache>>,
    cache_capacity_bytes: usize,
    // Mapping 16-hex prefix ref to full 64-hex ref
    prefix_to_full: Arc<DashMap<String, String>>,
    // Set of ambiguous 16-hex prefixes that have collided
    ambiguous_prefixes: Arc<DashMap<String, bool>>,
    metadata: Arc<DashMap<String, BlobMetadata>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlobMetadata {
    pub sha256: String,
    pub size_bytes: usize,
    pub mime_type: String,
    pub filename: Option<String>,
}

impl BlobTable {
    pub fn new<P: AsRef<Path>>(dir: Option<P>) -> Self {
        Self::with_cache_capacity(dir, DEFAULT_BLOB_CACHE_CAPACITY_BYTES)
    }

    /// Construct a blob table with an explicit byte budget for its in-memory
    /// payload cache. A zero budget disables caching while retaining disk I/O.
    pub fn with_cache_capacity<P: AsRef<Path>>(
        dir: Option<P>,
        cache_capacity_bytes: usize,
    ) -> Self {
        let path = match dir {
            Some(d) => d.as_ref().to_path_buf(),
            None => default_folder(home_directory(
                std::env::var_os("HOME"),
                std::env::var_os("USERPROFILE"),
            )),
        };
        let _ = create_private_dir_all(&path);
        let table = Self {
            storage_dir: path,
            cache: Arc::new(Mutex::new(BlobCache::default())),
            cache_capacity_bytes,
            prefix_to_full: Arc::new(DashMap::new()),
            ambiguous_prefixes: Arc::new(DashMap::new()),
            metadata: Arc::new(DashMap::new()),
        };
        table.index_disk_files();
        table
    }

    /// The folder of the store in `dir` (`None`: the user's own). Nothing is created.
    pub fn folder_of(dir: Option<&Path>) -> PathBuf {
        match dir {
            Some(dir) => dir.to_path_buf(),
            None => home_directory(std::env::var_os("HOME"), std::env::var_os("USERPROFILE"))
                .join(".ish")
                .join("blobs"),
        }
    }

    fn index_disk_files(&self) {
        if let Ok(entries) = std::fs::read_dir(&self.storage_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        if is_full_digest(stem) {
                            let full_ref = format!("$BLOB:{}", stem);
                            let short_ref = format!("$BLOB:{}", &stem[..16]);
                            let is_collision =
                                if let Some(existing) = self.prefix_to_full.get(&short_ref) {
                                    *existing != full_ref
                                } else {
                                    false
                                };
                            if is_collision {
                                // Collision on disk! Mark prefix as ambiguous and remove from prefix_to_full
                                self.ambiguous_prefixes.insert(short_ref.clone(), true);
                                self.prefix_to_full.remove(&short_ref);
                            } else if !self.ambiguous_prefixes.contains_key(&short_ref) {
                                self.prefix_to_full.insert(short_ref, full_ref);
                            }
                        } else if stem.len() == 16 {
                            // Legacy 16-character files
                            let short_ref = format!("$BLOB:{}", stem);
                            self.prefix_to_full.insert(short_ref.clone(), short_ref);
                        }
                    }
                }
            }
        }
    }

    pub fn store(&self, data: &[u8]) -> Result<String, io::Error> {
        self.store_with_metadata(data, "application/octet-stream", None)
    }

    pub fn store_with_metadata(
        &self,
        data: &[u8],
        mime_type: &str,
        filename: Option<&str>,
    ) -> Result<String, io::Error> {
        let full_hash = crate::crypto::hash_sha256(data);
        let full_ref = format!("$BLOB:{}", full_hash);
        let short_ref = format!("$BLOB:{}", &full_hash[..16]);

        // Write to disk first; if persistence fails, propagate error!
        create_private_dir_all(&self.storage_dir)?;
        let disk_file = self.storage_dir.join(format!("{}.bin", full_hash));
        write_private(&disk_file, data)?;

        // Only populate memory/indexes after successful write
        if data.len() <= self.cache_capacity_bytes {
            self.cache
                .lock()
                .insert(full_ref.clone(), Arc::from(data), self.cache_capacity_bytes);
        }
        self.metadata.insert(
            full_ref.clone(),
            BlobMetadata {
                sha256: full_hash.clone(),
                size_bytes: data.len(),
                mime_type: mime_type.to_string(),
                filename: filename.map(str::to_string),
            },
        );

        let is_collision = if let Some(existing) = self.prefix_to_full.get(&short_ref) {
            *existing != full_ref
        } else {
            false
        };

        if is_collision {
            // Collision detected! Mark short prefix as ambiguous so future lookups require full hash
            self.ambiguous_prefixes.insert(short_ref.clone(), true);
            self.prefix_to_full.remove(&short_ref);
        } else if !self.ambiguous_prefixes.contains_key(&short_ref) {
            self.prefix_to_full
                .insert(short_ref.clone(), full_ref.clone());
        }

        let handle = if is_collision || self.ambiguous_prefixes.contains_key(&short_ref) {
            full_ref
        } else {
            short_ref
        };

        Ok(handle)
    }

    pub fn store_str(&self, data: &str) -> Result<String, io::Error> {
        self.store(data.as_bytes())
    }

    pub fn resolve_key(&self, ref_key: &str) -> Option<String> {
        if let Some(clean) = handle_digest(ref_key) {
            let blob_ref = format!("$BLOB:{clean}");
            if clean.len() == 64 {
                // If it's a full 64-char hash, it's canonical
                let disk_file = self.storage_dir.join(format!("{clean}.bin"));
                if disk_file.is_file() || self.cache.lock().entries.contains_key(&blob_ref) {
                    return Some(blob_ref);
                }
            } else {
                // Disallow ambiguous short prefix
                if self.ambiguous_prefixes.contains_key(&blob_ref) {
                    return None;
                }
                if let Some(target) = self.prefix_to_full.get(&blob_ref) {
                    return Some(target.value().clone());
                }
                // Try to find on disk if not indexed
                let disk_file = self.storage_dir.join(format!("{clean}.bin"));
                if disk_file.is_file() {
                    return Some(blob_ref);
                }
            }
        }
        if self.cache.lock().entries.contains_key(ref_key) {
            return Some(ref_key.to_string());
        }
        None
    }

    /// Resolve a blob reference to a sandboxed-safe absolute filesystem path.
    ///
    /// Validates path canonicalization, confines target to `storage_dir`, and
    /// rejects ambiguous or collision-prone prefix references.
    pub fn path_for(&self, ref_key: &str) -> Result<PathBuf, String> {
        let clean = ref_key
            .trim_start_matches("$BLOB:")
            .trim_start_matches("$DATA:");

        if clean.contains('/') || clean.contains('\\') || clean.contains("..") {
            return Err(format!("Invalid handle format: '{}'", ref_key));
        }

        if (ref_key.starts_with("$BLOB:") || ref_key.starts_with("$DATA:")) && clean.len() == 16 {
            if self.ambiguous_prefixes.contains_key(ref_key) {
                return Err(format!(
                    "Ambiguous blob handle '{}': prefix matches multiple objects. Use full 64-character hash.",
                    ref_key
                ));
            }
            if let Some(target) = self.prefix_to_full.get(ref_key) {
                let target_clean = target
                    .value()
                    .trim_start_matches("$BLOB:")
                    .trim_start_matches("$DATA:");
                let candidate = self.storage_dir.join(format!("{target_clean}.bin"));
                return self.confine_path(&candidate);
            }
        }

        let candidate = self.storage_dir.join(format!("{clean}.bin"));
        self.confine_path(&candidate)
    }

    fn confine_path(&self, candidate: &Path) -> Result<PathBuf, String> {
        let dir_canonical = crate::paths::canonicalize(&self.storage_dir)
            .unwrap_or_else(|_| self.storage_dir.clone());

        if candidate.exists() {
            let target_canonical =
                crate::paths::canonicalize(candidate).map_err(|e| format!("Path error: {}", e))?;
            if crate::paths::strip_canonical_prefix(&target_canonical, &dir_canonical).is_none() {
                return Err(
                    "Path traversal violation: handle points outside storage directory".to_string(),
                );
            }
            return Ok(target_canonical);
        }

        if let Some(parent) = candidate.parent() {
            let parent_canonical =
                crate::paths::canonicalize(parent).map_err(|e| format!("Path error: {}", e))?;
            if crate::paths::strip_canonical_prefix(&parent_canonical, &dir_canonical).is_none() {
                return Err(
                    "Path traversal violation: handle points outside storage directory".to_string(),
                );
            }
        }

        Ok(candidate.to_path_buf())
    }

    pub fn metadata(&self, ref_key: &str) -> Option<BlobMetadata> {
        let full = self.resolve_key(ref_key)?;
        if let Some(metadata) = self.metadata.get(&full) {
            return Some(metadata.clone());
        }
        let clean = full
            .trim_start_matches("$BLOB:")
            .trim_start_matches("$DATA:");
        let size_bytes = std::fs::metadata(self.storage_dir.join(format!("{clean}.bin")))
            .ok()?
            .len() as usize;
        Some(BlobMetadata {
            sha256: clean.to_string(),
            size_bytes,
            mime_type: "application/octet-stream".to_string(),
            filename: None,
        })
    }

    pub fn get(&self, ref_key: &str) -> Option<Vec<u8>> {
        let key = self.resolve_key(ref_key)?;
        let cached_value = { self.cache.lock().get(&key) };
        if let Some(val) = cached_value {
            // Clone the bytes only after releasing the cache lock.
            return Some(val.to_vec());
        }
        let clean = key
            .trim_start_matches("$BLOB:")
            .trim_start_matches("$DATA:");
        let disk_file = self.storage_dir.join(format!("{clean}.bin"));
        if let Ok(bytes) = std::fs::read(&disk_file) {
            // Verify integrity if 64-char full SHA-256 hash
            if clean.len() == 64 {
                let mut hasher = Sha256::new();
                hasher.update(&bytes);
                let actual = hex::encode(hasher.finalize());
                if actual != clean {
                    return None; // Integrity check failed!
                }
            }
            if bytes.len() <= self.cache_capacity_bytes {
                self.cache.lock().insert(
                    key,
                    Arc::from(bytes.as_slice()),
                    self.cache_capacity_bytes,
                );
            }
            Some(bytes)
        } else {
            None
        }
    }

    pub fn get_str(&self, ref_key: &str) -> Option<String> {
        self.get(ref_key)
            .and_then(|bytes| String::from_utf8(bytes).ok())
    }

    pub fn delete(&self, ref_key: &str) -> bool {
        if let Some(full) = self.resolve_key(ref_key) {
            self.cache.lock().remove(&full);
            self.metadata.remove(&full);
            let clean = full
                .trim_start_matches("$BLOB:")
                .trim_start_matches("$DATA:");
            if clean.len() >= 16 {
                self.prefix_to_full
                    .remove(&format!("$BLOB:{}", &clean[..16]));
            }
            let disk_file = self.storage_dir.join(format!("{clean}.bin"));
            let _ = std::fs::remove_file(disk_file);
            true
        } else {
            false
        }
    }

    pub fn len(&self) -> usize {
        self.cache.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cache.lock().entries.is_empty()
    }

    /// Number of payload bytes currently retained in memory.
    pub fn cached_bytes(&self) -> usize {
        self.cache.lock().bytes
    }

    /// Configured upper bound for cached payload bytes.
    pub fn cache_capacity_bytes(&self) -> usize {
        self.cache_capacity_bytes
    }

    pub fn contains(&self, ref_key: &str) -> bool {
        if self.cache.lock().entries.contains_key(ref_key) {
            return true;
        }
        self.resolve_key(ref_key).is_some()
    }

    /// Clear in-memory cache ONLY. Does NOT delete persistent disk blobs.
    pub fn clear_cache(&self) {
        *self.cache.lock() = BlobCache::default();
    }

    /// Purge both in-memory cache AND persistent files on disk.
    pub fn purge_all(&self) {
        self.clear_cache();
        self.metadata.clear();
        self.prefix_to_full.clear();
        self.ambiguous_prefixes.clear();
        if let Ok(entries) = std::fs::read_dir(&self.storage_dir) {
            for entry in entries.flatten() {
                if entry.path().is_file() {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }

    /// Forgets the index and the cache but keeps the files on disk. Internal: the public clear is `purge_all`.
    pub fn clear(&self) {
        self.clear_cache();
        self.metadata.clear();
    }
}

impl Default for BlobTable {
    fn default() -> Self {
        Self::new::<&str>(None)
    }
}

#[cfg(test)]
mod blob_path_tests {
    use super::{home_directory, is_full_digest, BlobTable};
    use std::path::PathBuf;

    #[test]
    fn path_for_preserves_missing_path_and_rejects_ambiguous_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = "aabbccddeeff0011";
        let first = dir.path().join(format!("{prefix}{}.bin", "1".repeat(48)));
        let second = dir.path().join(format!("{prefix}{}.bin", "2".repeat(48)));
        std::fs::write(first, b"one").unwrap();
        std::fs::write(second, b"two").unwrap();
        let indexed = BlobTable::new(Some(dir.path()));

        let error = indexed.path_for(&format!("$BLOB:{prefix}")).unwrap_err();
        assert!(error.contains("Ambiguous blob handle"));
        assert_eq!(
            indexed.path_for("$BLOB:missing").unwrap(),
            dir.path().join("missing.bin")
        );
        assert!(indexed.path_for("$BLOB:../escape").is_err());
    }

    #[test]
    fn a_handle_of_another_form_reaches_no_file() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("blobs");
        let table = BlobTable::new(Some(&folder));
        // Files beside the store whose names make a handle of a short or a full digest's length.
        for length in [16, 64] {
            let name = "a".repeat(length - "../".len());
            let outside = home.path().join(format!("{name}.bin"));
            std::fs::write(&outside, b"not a blob").unwrap();
            for prefix in ["$BLOB:", "$DATA:"] {
                let handle = format!("{prefix}../{name}");
                assert_eq!(table.resolve_key(&handle), None, "{handle}");
                assert_eq!(table.get(&handle), None, "{handle}");
                assert!(table.metadata(&handle).is_none(), "{handle}");
                assert!(!table.contains(&handle), "{handle}");
                assert!(!table.delete(&handle), "{handle}");
            }
            assert!(outside.is_file(), "{length}");
        }
        // Also inside the store, only the form ish makes names a blob.
        let stored = table.store(b"kept").unwrap();
        let digest = stored.trim_start_matches("$BLOB:");
        std::fs::write(folder.join("Not-a-digest-123.bin"), b"other").unwrap();
        for handle in [
            "$BLOB:Not-a-digest-123".to_string(),
            format!("$BLOB:$BLOB:{digest}"),
            format!("$DATA:$BLOB:{digest}"),
            format!("$BLOB:{}", digest.to_uppercase()),
        ] {
            assert_eq!(table.resolve_key(&handle), None, "{handle}");
        }
        assert_eq!(table.get(&format!("$DATA:{digest}")).unwrap(), b"kept");
    }

    #[test]
    fn windows_home_fallback_and_digest_stem_validation_are_strict() {
        assert_eq!(
            home_directory(None, Some(std::ffi::OsString::from("C:\\Users\\ish"))),
            PathBuf::from("C:\\Users\\ish")
        );
        assert_eq!(home_directory(None, None), PathBuf::from("."));
        assert_eq!(
            home_directory(Some("".into()), Some("/h".into())),
            PathBuf::from("/h")
        );
        assert!(is_full_digest(&"a".repeat(64)));
        assert!(!is_full_digest(&"g".repeat(64)));
        assert!(!is_full_digest(&"a".repeat(63)));
    }

    #[test]
    fn disk_index_ignores_non_hex_64_character_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(format!("{}.bin", "g".repeat(64))),
            b"not a blob",
        )
        .unwrap();
        let indexed = BlobTable::new(Some(dir.path()));
        assert!(indexed
            .path_for(&format!("$BLOB:{}", "g".repeat(64)))
            .is_ok());
        assert!(indexed.get(&format!("$BLOB:{}", "g".repeat(64))).is_none());
    }
}

#[cfg(test)]
mod blob_cache_tests {
    use super::{
        normalize_blob_cache_capacity_bytes, BlobTable, MAX_CROSS_SDK_BLOB_CACHE_CAPACITY_BYTES,
    };

    #[test]
    fn cache_capacity_uses_the_portable_integer_range() {
        assert_eq!(normalize_blob_cache_capacity_bytes(0).unwrap(), 0);
        assert_eq!(
            normalize_blob_cache_capacity_bytes(MAX_CROSS_SDK_BLOB_CACHE_CAPACITY_BYTES).unwrap(),
            MAX_CROSS_SDK_BLOB_CACHE_CAPACITY_BYTES as usize
        );
        assert_eq!(
            normalize_blob_cache_capacity_bytes(-1).unwrap_err(),
            "cache_capacity_bytes must be a non-negative integer"
        );
        assert_eq!(
            normalize_blob_cache_capacity_bytes(MAX_CROSS_SDK_BLOB_CACHE_CAPACITY_BYTES + 1)
                .unwrap_err(),
            "cache_capacity_bytes exceeds the cross-SDK safe integer range"
        );
    }

    #[test]
    fn cache_is_byte_bounded_and_evicted_payloads_reload_from_verified_disk() {
        let dir = tempfile::tempdir().unwrap();
        let table = BlobTable::with_cache_capacity(Some(dir.path()), 5);
        let first = table
            .store_with_metadata(b"abc", "text/plain", Some("first.txt"))
            .unwrap();
        let second = table.store(b"de").unwrap();
        assert_eq!(table.cache_capacity_bytes(), 5);
        assert_eq!(table.cached_bytes(), 5);

        // Cache reads do not reorder the FIFO; adding two bytes evicts the
        // oldest first entry while preserving the byte ceiling.
        assert_eq!(table.get(&first).unwrap(), b"abc");
        let _third = table.store(b"xy").unwrap();
        assert_eq!(table.cached_bytes(), 4);
        assert_eq!(table.get(&second).unwrap(), b"de");
        assert_eq!(table.cached_bytes(), 4);
        assert_eq!(table.get(&first).unwrap(), b"abc");
    }

    #[test]
    fn disk_reload_rechecks_hash_after_cache_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let table = BlobTable::with_cache_capacity(Some(dir.path()), 7);
        let handle = table.store(b"payload").unwrap();
        table.store(b"x").unwrap();
        let full_digest = crate::crypto::hash_sha256(b"payload");
        std::fs::write(dir.path().join(format!("{full_digest}.bin")), b"tampered").unwrap();

        assert_eq!(table.cached_bytes(), 1);
        assert!(table.get(&handle).is_none());
    }
}

#[cfg(all(test, unix))]
mod private_tests {
    use super::{default_folder, BlobTable};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn blobs_are_private_and_replaced_as_a_whole() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("blobs");
        let table = BlobTable::new(Some(&folder));
        let handle = table.store(b"a secret result").unwrap();
        let full = table.resolve_key(&handle).unwrap();
        let file = folder.join(format!("{}.bin", full.trim_start_matches("$BLOB:")));
        assert_eq!((mode(&folder), mode(&file)), (0o700, 0o600));

        // What an earlier release wrote readable by all is replaced by a private file, not written into.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let before = std::fs::metadata(&file).unwrap().ino();
        let held = std::fs::File::open(&file).unwrap();
        table.store(b"a secret result").unwrap();
        assert_eq!(mode(&file), 0o600);
        assert_ne!(std::fs::metadata(&file).unwrap().ino(), before);
        drop(held);
        assert_eq!(std::fs::read(&file).unwrap(), b"a secret result");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
    }

    #[test]
    fn the_blob_folder_of_the_home_folder_is_made_private() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join(".ish").join("blobs");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(default_folder(home.path().to_path_buf()), folder);
        assert_eq!(mode(&folder), 0o700);
    }
}
