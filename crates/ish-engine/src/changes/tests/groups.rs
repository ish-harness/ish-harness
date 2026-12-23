//! A folder of a group the user is not in, as `/private/tmp` of macOS gives every folder below it:
//! what is there goes back all the same, and no one gains access to it.

use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

/// How the user comes to work in a folder whose files are of a group they are not in.
struct Foreign {
    space: Space,
    /// The group of the folder, which the user is not in.
    group: u32,
    /// The user to act as, where the test runs as root.
    as_user: Option<u32>,
}

/// The groups of this process.
fn own_groups() -> Vec<libc::gid_t> {
    // SAFETY: a first call with 0 asks for the count; the buffer then holds that many.
    unsafe {
        let count = libc::getgroups(0, std::ptr::null_mut());
        let mut groups = vec![0; count.max(0) as usize];
        let got = libc::getgroups(count, groups.as_mut_ptr());
        groups.truncate(got.max(0) as usize);
        groups.push(libc::getegid());
        groups
    }
}

#[cfg(target_os = "linux")]
fn sudo(args: &[&str], path: &Path) -> bool {
    Command::new("sudo")
        .arg("-n")
        .args(args)
        .arg(path)
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(target_os = "linux")]
const NOBODY: u32 = 65_534;
#[cfg(target_os = "linux")]
const GROUP: u32 = 4_242;

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// Gives `path`, below the workspace of a test, a group the user is not in: as root, or with
/// passwordless sudo.
#[cfg(target_os = "linux")]
fn give_group(path: &Path, group: u32) {
    if is_root() {
        std::os::unix::fs::chown(path, None, Some(group)).unwrap();
    } else {
        assert!(
            sudo(&["chgrp", &format!("+{group}")], path),
            "cannot give {} a group this user is not in",
            path.display()
        );
    }
}

/// An empty workspace of the user to act as, and a group that user is not in.
#[cfg(target_os = "linux")]
fn workspace() -> Foreign {
    let space = plain();
    let as_user = is_root().then_some(NOBODY);
    if let Some(user) = as_user {
        let base = space.root.parent().unwrap();
        std::os::unix::fs::chown(base, Some(user), Some(user)).unwrap();
        std::os::unix::fs::chown(&space.root, Some(user), Some(user)).unwrap();
    }
    let group = (GROUP..)
        .find(|group| !own_groups().contains(group))
        .unwrap();
    Foreign {
        space,
        group,
        as_user,
    }
}

/// A workspace whose folder has a group the user is not in and hands it to what is made in it.
/// Where no such folder can be made the test fails: it never passes without having looked.
#[cfg(target_os = "linux")]
fn foreign_folder() -> Foreign {
    let foreign = workspace();
    let root = &foreign.space.root;
    give_group(root, foreign.group);
    if is_root() {
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o2775)).unwrap();
    } else {
        assert!(sudo(&["chmod", "g+s"], root), "cannot set up the folder");
    }
    foreign
}

/// As on Linux: a folder made below `/private/tmp` has its group, `wheel`.
#[cfg(not(target_os = "linux"))]
fn foreign_folder() -> Foreign {
    assert!(!is_root(), "run this test as a user that is not root");
    let dir = tempfile::tempdir_in("/private/tmp").unwrap();
    let base = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("work"), base.join("store"));
    std::fs::create_dir(&root).unwrap();
    let group = std::fs::metadata(&root).unwrap().gid();
    assert!(
        !own_groups().contains(&group),
        "this user is in the group {group} of /private/tmp"
    );
    Foreign {
        space: Space {
            _dir: dir,
            root,
            store,
        },
        group,
        as_user: None,
    }
}

/// A workspace whose new files get the user's own group, with a file of the user at each of
/// `files` (name and mode) that says `zero` and has a group the user is not in.
fn foreign_files(files: &[(&str, u32)]) -> Foreign {
    #[cfg(target_os = "linux")]
    let foreign = {
        let foreign = workspace();
        for (name, _) in files {
            foreign.space.write(name, "zero\n");
            let path = foreign.space.root.join(name);
            if let Some(user) = foreign.as_user {
                std::os::unix::fs::chown(&path, Some(user), None).unwrap();
            }
            give_group(&path, foreign.group);
        }
        foreign
    };
    // made below /private/tmp and moved, which keeps the group
    #[cfg(not(target_os = "linux"))]
    let foreign = {
        let made = foreign_folder();
        let space = plain();
        // SAFETY: getegid has no preconditions.
        let own = unsafe { libc::getegid() };
        std::os::unix::fs::chown(&space.root, None, Some(own)).unwrap();
        for (name, _) in files {
            made.space.write(name, "zero\n");
            std::fs::rename(made.space.root.join(name), space.root.join(name)).unwrap();
        }
        Foreign {
            space,
            group: made.group,
            as_user: None,
        }
    };
    for (name, mode) in files {
        foreign.set_mode(name, *mode);
        assert_eq!(foreign.state(name).2, foreign.group, "{name}");
    }
    foreign
}

impl Foreign {
    /// Runs `act` as the user. Credentials belong to a thread on Linux when they are set with
    /// the system calls themselves, so the rest of the test run keeps its own.
    fn as_the_user<T: Send>(&self, act: impl FnOnce() -> T + Send) -> T {
        let Some(user) = self.as_user else {
            return act();
        };
        std::thread::scope(|scope| {
            let thread = scope.spawn(move || {
                #[cfg(target_os = "linux")]
                // SAFETY: an empty list of groups; the ids are numbers. They change this thread.
                unsafe {
                    let none = std::ptr::null::<libc::gid_t>();
                    assert_eq!(libc::syscall(libc::SYS_setgroups, 0usize, none), 0);
                    assert_eq!(libc::syscall(libc::SYS_setresgid, user, user, user), 0);
                    assert_eq!(libc::syscall(libc::SYS_setresuid, user, user, user), 0);
                }
                let _ = user;
                act()
            });
            thread
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }

    fn state(&self, name: &str) -> (String, u32, u32) {
        let path = self.space.root.join(name);
        let found = std::fs::metadata(&path).unwrap();
        let text = self.space.read(name).unwrap();
        (text, found.mode() & 0o7777, found.gid())
    }

    fn set_mode(&self, name: &str, mode: u32) {
        let path = self.space.root.join(name);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "needs root or passwordless sudo; CI runs it with --ignored"
)]
fn a_file_of_the_folders_group_goes_back_with_its_permissions() {
    let foreign = foreign_folder();
    let (space, group) = (&foreign.space, foreign.group);
    foreign.as_the_user(|| {
        space.write("a.txt", "zero\n");
        foreign.set_mode("a.txt", 0o664);
        assert_eq!(foreign.state("a.txt").2, group, "the folder hands it on");
        let tracker = space.tracker("s");
        let first = tracker.turn();
        tracker.tool(space, "a.txt", "one\n");
        let selection = Selection {
            paths: None,
            include_command_changes: false,
        };
        let report = tracker.restore(first, &selection).unwrap();
        assert_eq!(outcomes(&report), pairs(&[("a.txt", "restored")]));
        assert_eq!(report.notes, Vec::<String>::new());
        assert_eq!(foreign.state("a.txt"), ("zero\n".into(), 0o664, group));
    });
}

/// A file of a group the user is not in, in a folder that gives new files the user's own: what
/// takes its place cannot have that group, so its group may do nothing, and others only what both
/// could before.
#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "needs root or passwordless sudo; CI runs it with --ignored"
)]
fn a_file_that_cannot_keep_its_group_is_open_to_no_one_new() {
    let files = [
        ("shared.txt", 0o664),
        ("others.txt", 0o604),
        ("owned.txt", 0o646),
    ];
    let foreign = foreign_files(&files);
    let (space, group) = (&foreign.space, foreign.group);
    let names = files.map(|(name, _)| name);
    foreign.as_the_user(|| {
        let tracker = space.tracker("s");
        let first = tracker.turn();
        for name in names {
            tracker.tool(space, name, "one\n");
        }
        let restored = names.map(|name| (name, "restored"));
        let selection = Selection {
            paths: None,
            include_command_changes: false,
        };
        let report = tracker.restore(first, &selection).unwrap();
        for name in names {
            let path = space.root.join(name).display().to_string();
            let said = |note: &&String| note.contains(&path) && note.contains("group");
            assert_eq!(
                report.notes.iter().filter(said).count(),
                1,
                "{:?}",
                report.notes
            );
        }
        let mut told = outcomes(&report);
        told.sort();
        let mut expected = pairs(&restored);
        expected.sort();
        assert_eq!(told, expected);
        for (name, mode) in names.iter().zip([0o604, 0o600, 0o604]) {
            let (text, found, own) = foreign.state(name);
            assert_eq!((text.as_str(), found), ("zero\n", mode), "{name}");
            assert_ne!(own, group, "{name}");
        }
        // what the restore left is what the session left: it can be undone
        let second = tracker.checkpoints().unwrap().last().unwrap().id;
        let mut undone = tracker.back(second, false);
        undone.sort();
        assert_eq!(undone, expected);
        assert_eq!(foreign.state("shared.txt").0, "one\n");
    });
}

/// A file of another user still cannot be written. (Making one takes root or sudo.)
#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "needs root or passwordless sudo; CI runs it with --ignored"
)]
fn a_file_of_another_user_in_such_a_folder_does_not_go_back() {
    let foreign = foreign_folder();
    let space = &foreign.space;
    space.write("theirs.txt", "zero\n");
    foreign.set_mode("theirs.txt", 0o666);
    if foreign.as_user.is_none() {
        assert!(sudo(&["chown", "nobody"], &space.root.join("theirs.txt")));
    }
    foreign.as_the_user(|| {
        let tracker = space.tracker("s");
        let first = tracker.turn();
        tracker.tool(space, "theirs.txt", "one\n");
        assert_eq!(
            tracker.back(first, false),
            pairs(&[("theirs.txt", "unavailable")])
        );
        assert_eq!(space.read("theirs.txt").unwrap(), "one\n");
    });
}
