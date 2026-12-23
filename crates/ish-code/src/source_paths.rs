//! Where the build script finds the source files the settings record cites.
//!
//! `settings_sources.txt` names each file by its path in the repository (`crates/<crate>/<rest>`). A build does not
//! always happen in a checkout: `cargo install` builds each crate from its own package folder in the registry
//! (`…/ish-code-0.2.1`, with `…/ish-engine-0.2.1` beside it), and a vendored tree holds one folder per crate. So a file
//! is looked for by the crate it belongs to: this crate's files under its own manifest folder, another crate's in that
//! crate's folder beside this one. The other crate's folder must hold the version this crate has (the workspace's
//! crates are released together, with one version), so the lines cited are those of the code that is built.
//!
//! Used by `build.rs` (which includes this file) and compiled into the crate only for its tests; it uses nothing but
//! the standard library.

use std::path::{Path, PathBuf};

/// The file on disk for the repository path `listed` (`crates/<crate>/<rest>`), for a build of the package `package`
/// at `version` whose manifest folder is `manifest`. `None` when this build has no such file.
pub fn locate(manifest: &Path, package: &str, version: &str, listed: &str) -> Option<PathBuf> {
    let (krate, rest) = listed.strip_prefix("crates/")?.split_once('/')?;
    if krate == package {
        return existing(manifest.join(rest));
    }
    let beside = manifest.parent()?;
    // A registry names the folder with the version; a checkout or a vendored tree may not.
    let versioned = beside.join(format!("{krate}-{version}"));
    let plain = beside.join(krate);
    [versioned, plain]
        .into_iter()
        .filter(|folder| holds_version(folder, version))
        .find_map(|folder| existing(folder.join(rest)))
}

/// The files a build embeds: each line of `list` (the text of `settings_sources.txt`; blank lines and `#` comments
/// aside) with the file [`locate`] finds for it. A line whose file this build does not have is left out.
pub fn embedded(
    manifest: &Path,
    package: &str,
    version: &str,
    list: &str,
) -> Vec<(String, PathBuf)> {
    list.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let path = locate(manifest, package, version, line)?
                .canonicalize()
                .ok()?;
            Some((line.to_string(), path))
        })
        .collect()
}

fn existing(path: PathBuf) -> Option<PathBuf> {
    path.is_file().then_some(path)
}

/// Whether the package in `folder` has `version`: its manifest says so, or takes the version from the workspace
/// this build is part of (a checkout).
fn holds_version(folder: &Path, version: &str) -> bool {
    let Ok(manifest) = std::fs::read_to_string(folder.join("Cargo.toml")) else {
        return false;
    };
    let mut in_package = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        if compact == "version.workspace=true" {
            return true;
        }
        if let Some(value) = compact.strip_prefix("version=") {
            return value.trim_matches('"') == version;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{embedded, locate};
    use std::path::{Path, PathBuf};

    /// The list this crate is built with, its lines, and the repository's top.
    const LIST: &str = include_str!("../settings_sources.txt");

    fn listed() -> Vec<&'static str> {
        LIST.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect()
    }

    fn repository() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    /// What `cargo install` builds from, made of this checkout's own files: one folder per package and version
    /// (`ish-code-0.2.1`, `ish-engine-0.2.1`), each with the manifest a published package has (a literal version),
    /// and no workspace above them. The build embeds every file the list names, from those folders.
    #[test]
    fn an_installed_build_embeds_every_source_the_list_names() {
        let version = env!("CARGO_PKG_VERSION");
        let registry = Scratch::new("installed");
        for line in listed() {
            let (krate, rest) = line
                .strip_prefix("crates/")
                .and_then(|path| path.split_once('/'))
                .expect("crates/<crate>/<path>");
            let text = std::fs::read_to_string(repository().join(line)).unwrap();
            registry.file(&format!("{krate}-{version}/{rest}"), &text);
            registry.file(
                &format!("{krate}-{version}/Cargo.toml"),
                &format!("[package]\nname = \"{krate}\"\nversion = \"{version}\"\n"),
            );
        }
        let manifest = registry.0.join(format!("ish-code-{version}"));
        let found = embedded(&manifest, "ish-code", version, LIST);
        assert_eq!(
            found
                .iter()
                .map(|(line, _)| line.as_str())
                .collect::<Vec<_>>(),
            listed()
        );
        let inside = registry.0.canonicalize().unwrap();
        for (line, path) in &found {
            assert!(path.starts_with(&inside), "{line}: {}", path.display());
            assert_eq!(
                std::fs::read_to_string(path).unwrap(),
                std::fs::read_to_string(repository().join(line)).unwrap(),
                "{line}"
            );
        }
        // The crate itself was built with every one of them.
        assert_eq!(
            crate::settings::EMBEDDED_SOURCES
                .iter()
                .map(|(line, _)| *line)
                .collect::<Vec<_>>(),
            listed()
        );
    }

    /// Every file the list names, the list and the build script are in the package their crate publishes, so the
    /// folders an installed build finds beside each other hold them.
    #[test]
    fn every_listed_source_is_in_the_package_its_crate_publishes() {
        let mut wanted = std::collections::BTreeMap::<&str, Vec<&str>>::new();
        wanted.insert(
            "ish-code",
            vec!["settings_sources.txt", "build.rs", "src/source_paths.rs"],
        );
        for line in listed() {
            let (krate, rest) = line
                .strip_prefix("crates/")
                .and_then(|path| path.split_once('/'))
                .expect("crates/<crate>/<path>");
            wanted.entry(krate).or_default().push(rest);
        }
        for (krate, files) in wanted {
            let output = std::process::Command::new(env!("CARGO"))
                .current_dir(repository())
                .args([
                    "package",
                    "--list",
                    "--allow-dirty",
                    "--offline",
                    "-p",
                    krate,
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "{krate}: {output:?}");
            let packaged: Vec<String> = String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .map(|file| file.trim().replace('\\', "/"))
                .collect();
            for file in files {
                assert!(
                    packaged.iter().any(|packaged| packaged == file),
                    "{krate} does not package {file}"
                );
            }
        }
    }

    /// A folder of the test's own, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "ish-source-paths-{name}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, path: &str, text: &str) -> PathBuf {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const OWN: &str = "crates/ish-code/src/agent.rs";
    const ENGINE: &str = "crates/ish-engine/src/presets.rs";

    fn find(manifest: &Path, listed: &str) -> Option<PathBuf> {
        locate(manifest, "ish-code", "0.2.1", listed)
    }

    #[test]
    fn a_checkout_finds_every_listed_file() {
        let root = Scratch::new("checkout");
        let own = root.file("crates/ish-code/src/agent.rs", "");
        let engine = root.file("crates/ish-engine/src/presets.rs", "");
        root.file(
            "crates/ish-engine/Cargo.toml",
            "[package]\nname = \"ish-engine\"\nversion.workspace = true\n",
        );
        let manifest = root.0.join("crates/ish-code");
        assert_eq!(find(&manifest, OWN), Some(own));
        assert_eq!(find(&manifest, ENGINE), Some(engine));
        assert_eq!(find(&manifest, "crates/ish-engine/src/absent.rs"), None);
    }

    #[test]
    fn an_installed_build_finds_them_in_the_package_folders_of_the_registry() {
        // What `cargo install` builds from: one folder per package and version, no workspace.
        let registry = Scratch::new("registry");
        let own = registry.file("ish-code-0.2.1/src/agent.rs", "");
        let engine = registry.file("ish-engine-0.2.1/src/presets.rs", "");
        registry.file(
            "ish-engine-0.2.1/Cargo.toml",
            "[package]\nname = \"ish-engine\"\nversion = \"0.2.1\"\n\n[dependencies]\nversion = \"9\"\n",
        );
        let manifest = registry.0.join("ish-code-0.2.1");
        assert_eq!(find(&manifest, OWN), Some(own));
        assert_eq!(find(&manifest, ENGINE), Some(engine));
    }

    #[test]
    fn another_version_of_a_crate_is_never_cited() {
        let registry = Scratch::new("versions");
        registry.file("ish-code-0.2.1/src/agent.rs", "");
        // Only an older download in the registry.
        registry.file("ish-engine-0.2.0/src/presets.rs", "");
        registry.file(
            "ish-engine-0.2.0/Cargo.toml",
            "[package]\nversion = \"0.2.0\"\n",
        );
        let manifest = registry.0.join("ish-code-0.2.1");
        assert_eq!(find(&manifest, ENGINE), None);
        // A vendored folder without the version in its name, holding another version.
        registry.file("ish-engine/src/presets.rs", "");
        registry.file("ish-engine/Cargo.toml", "[package]\nversion = \"0.3.0\"\n");
        assert_eq!(find(&manifest, ENGINE), None);
        // The same folder holding this version.
        let vendored = registry.file("ish-engine/Cargo.toml", "[package]\nversion = \"0.2.1\"\n");
        assert_eq!(
            find(&manifest, ENGINE),
            Some(vendored.with_file_name("src").join("presets.rs"))
        );
    }
}
