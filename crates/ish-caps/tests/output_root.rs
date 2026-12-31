//! The default output folder is per user and owner-only (Unix), and a session keeps one folder.
#![cfg(unix)]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::LocalSandbox;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

#[test]
fn the_default_output_folder_lies_under_an_owner_only_folder_of_this_user() {
    let workspace = tempfile::tempdir().unwrap();
    let sandbox = LocalSandbox::new(workspace.path().to_str().unwrap());
    let folder = sandbox.output_folder().unwrap();
    let uid = unsafe { libc::getuid() };
    let root = folder.parent().unwrap().parent().unwrap();
    assert_eq!(
        root.file_name().unwrap().to_str().unwrap(),
        format!("ish-{uid}")
    );
    let meta = std::fs::metadata(root).unwrap();
    assert_eq!(meta.uid(), uid);
    assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn every_sandbox_of_a_session_uses_the_same_output_folder() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().to_str().unwrap();
    let id = format!("s-{}", uuid::Uuid::new_v4().simple());
    let first = LocalSandbox::new(root).with_session_output_dir(&id);
    let second = LocalSandbox::new(root).with_session_output_dir(&id);
    let other = LocalSandbox::new(root).with_session_output_dir("../escape");
    assert_eq!(
        first.output_folder().unwrap(),
        second.output_folder().unwrap()
    );
    let other_folder = other.output_folder().unwrap();
    assert_ne!(other_folder, first.output_folder().unwrap());
    assert!(other_folder.starts_with(first.output_folder().unwrap().parent().unwrap()));
    let _ = std::fs::remove_dir_all(first.output_folder().unwrap());
    let _ = std::fs::remove_dir_all(other_folder);
}
