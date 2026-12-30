use super::*;

fn start<'a>(kind: EngineKind, facts: Facts, user: &'a str) -> Start<'a> {
    Start {
        name: "ish-0a1b2c3d-r-1",
        installation: "0a1b2c3d",
        session: None,
        kind,
        facts,
        user,
        keep_id: false,
    }
}

const FACTS: Facts = Facts {
    rootless: false,
    cpus: 8,
    selinux: false,
};

/// The arguments without the proxy variables and the text of the waiting shell, joined.
fn shown(options: &ContainerOptions, start: &Start<'_>) -> String {
    let mut arguments = run_arguments(options, start);
    assert_eq!(
        arguments.pop().unwrap(),
        script::wait(options.idle_timeout.as_secs())
    );
    let mut kept: Vec<String> = Vec::new();
    let mut all = arguments.into_iter();
    while let Some(argument) = all.next() {
        if argument == "--env" {
            let value = all.next().unwrap();
            assert!(value.to_ascii_uppercase().ends_with("_PROXY="), "{value}");
            continue;
        }
        kept.push(argument);
    }
    kept.join(" ")
}

#[test]
fn the_plain_container_is_closed_and_limited() {
    let options = ContainerOptions::new("python:3.12").checked(&[]).unwrap();
    assert_eq!(
        shown(&options, &start(EngineKind::Docker, FACTS, "1000:1000")),
        "run --detach --init --name ish-0a1b2c3d-r-1 --label io.github.ish-harness.installation=0a1b2c3d \
         --network none --memory 2147483648 --memory-swap 2147483648 --cpus 2 --pids-limit 512 --cap-drop ALL \
         --security-opt no-new-privileges --user 1000:1000 --workdir / --entrypoint sh python:3.12 -c"
    );
    let one = Facts { cpus: 1, ..FACTS };
    assert!(shown(&options, &start(EngineKind::Docker, one, "1")).contains(" --cpus 1 "));
}

#[test]
fn every_option_reaches_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("a,b");
    std::fs::create_dir_all(folder.join(".git/hooks")).unwrap();
    std::fs::write(folder.join(".git/config"), "").unwrap();
    let mut options = ContainerOptions::new("img@sha256:00");
    options.network = true;
    options.memory_bytes = 0;
    options.cpus = Some(0.5);
    options.max_processes = 0;
    options.working_dir = "/src/".into();
    options.environment = BTreeMap::from([("TOKEN".into(), "it's".into())]);
    options.mounts = vec![Mount {
        source: folder.clone(),
        target: "/src".into(),
        writable: true,
    }];
    let options = options.checked(&[]).unwrap();
    let real = ish_data_plane::paths::canonicalize(&folder).unwrap();
    let source = |name: &str| format!("\"source={}\"", real.join(name).display());
    let mut start = start(
        EngineKind::Podman,
        Facts {
            selinux: true,
            ..FACTS
        },
        "501:20",
    );
    start.keep_id = true;
    start.session = Some("s1");
    assert_eq!(
        shown(&options, &start),
        format!(
            "run --detach --name ish-0a1b2c3d-r-1 --label io.github.ish-harness.installation=0a1b2c3d \
             --label io.github.ish-harness.session=s1 --network bridge --cpus 0.5 --pids-limit -1 --cap-drop ALL \
             --security-opt no-new-privileges --security-opt label=disable --userns keep-id --user 501:20 --workdir / \
             --mount type=bind,\"source={}\",target=/src --mount type=bind,{},target=/src/.git/config,readonly \
             --mount type=bind,{},target=/src/.git/hooks,readonly --entrypoint sh img@sha256:00 -c",
            real.display(),
            source(".git/config"),
            source(".git/hooks"),
        )
    );
    // Values go in with the commands, never on the engine's command line.
    assert!(!run_arguments(&options, &start).join(" ").contains("TOKEN"));
    let variables = environment(&options);
    assert!(variables.contains(r"export TOKEN='it'\''s'"));
    assert!(variables.contains("export GIT_CONFIG_VALUE_0='/src'"));
}

#[test]
fn what_would_open_the_machine_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let with = |change: &dyn Fn(&mut ContainerOptions)| {
        let mut options = ContainerOptions::new("img");
        change(&mut options);
        options.checked(&[]).map(|_| ()).unwrap_err()
    };
    let mount = |source: &Path, target: &str| Mount {
        source: source.into(),
        target: target.into(),
        writable: false,
    };
    let root = dir.path().ancestors().last().unwrap().to_path_buf();
    assert!(with(&|o| o.mounts = vec![mount(&root, "/x")]).contains("whole file system"));
    assert!(
        with(&|o| o.mounts = vec![mount(&dir.path().join("no"), "/x")]).contains("cannot be used")
    );
    assert!(with(&|o| o.mounts = vec![mount(dir.path(), "/")]).contains("below '/'"));
    assert!(with(&|o| o.mounts = vec![mount(dir.path(), "x")]).contains("absolute"));
    assert!(with(&|o| o.mounts = vec![mount(dir.path(), "/tmp")]).contains("its own files"));
    let twice = vec![mount(dir.path(), "/x"), mount(dir.path(), "/x/")];
    assert!(with(&|o| o.mounts = twice.clone()).contains("two mounts"));
    assert!(with(&|o| o.image = "--privileged".into()).contains("image"));
    assert!(with(&|o| o.image = String::new()).contains("image"));
    assert!(with(&|o| o.user = Some("--x".into())).contains("user"));
    assert!(with(&|o| o.memory_bytes = 1).contains("memory_bytes"));
    assert!(with(&|o| o.cpus = Some(f64::NAN)).contains("cpus"));
    assert!(with(&|o| o.start_timeout = Duration::ZERO).contains("start_timeout"));
    assert!(with(&|o| o.working_dir = "work".into()).contains("working_dir"));
    let variable = |name: &str| BTreeMap::from([(name.to_string(), "x".to_string())]);
    assert!(with(&|o| o.environment = variable("OPENAI_API_KEY")).contains("keys stay outside"));
    assert!(with(&|o| o.environment = variable("A-B")).contains("no name"));
}

#[test]
fn a_mount_never_holds_a_refused_place() {
    let dir = tempfile::tempdir().unwrap();
    let home = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(home.join("keys/deep")).unwrap();
    std::fs::create_dir_all(home.join("project")).unwrap();
    let refused = [
        Refused {
            path: home.join("keys"),
            what: "keys",
            inside: true,
        },
        Refused {
            path: home.clone(),
            what: "home",
            inside: false,
        },
    ];
    assert!(checked_source(&home, &refused).is_err());
    assert!(checked_source(&home.join("keys"), &refused).is_err());
    assert!(checked_source(&home.join("keys/deep"), &refused).is_err());
    assert_eq!(
        checked_source(&home.join("project"), &refused).unwrap(),
        home.join("project")
    );
    #[cfg(unix)]
    {
        let link = home.join("project/link");
        std::os::unix::fs::symlink(home.join("keys"), &link).unwrap();
        assert!(checked_source(&link, &refused).is_err());
        assert!(checked_source(&link.join("deep"), &refused).is_err());
    }
}

/// The places the caller names are refused as ish's own are, and so is every folder they lie in.
#[test]
fn what_the_caller_keeps_private_is_no_mount() {
    let dir = tempfile::tempdir().unwrap();
    let home = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    let kept = home.join("app/logins");
    std::fs::create_dir_all(kept.join("deep")).unwrap();
    std::fs::create_dir_all(home.join("app/src")).unwrap();
    let made = |source: PathBuf| {
        let mut options = ContainerOptions::new("img");
        options.mounts = vec![Mount {
            source,
            target: "/m".into(),
            writable: false,
        }];
        ContainerPlaces::new(options, std::slice::from_ref(&kept)).map(|_| ())
    };
    for refused in [&kept, &kept.join("deep"), &home.join("app")] {
        let why = made(refused.clone()).unwrap_err();
        assert!(why.contains("the files ish keeps for you"), "{why}");
    }
    made(home.join("app/src")).unwrap();
}

/// A session's container is found by this text in every later version: it may only change with its number.
#[test]
fn the_options_are_described_in_a_fixed_form() {
    let mut options = ContainerOptions::new("img");
    options.environment.insert("B".into(), "2".into());
    options.environment.insert("A".into(), "1".into());
    options.mounts = vec![Mount {
        source: "/s".into(),
        target: "/t".into(),
        writable: true,
    }];
    assert_eq!(
        described(&options),
        r#"[1,"img",null,false,2147483648,null,512,null,{"A":"1","B":"2"},[["/s","/t",true]],"/workspace"]"#
    );
    // How long it idles or may take to start is no part of it.
    options.idle_timeout = Duration::from_secs(1);
    options.start_timeout = Duration::from_secs(1);
    assert!(described(&options).ends_with(r#""/workspace"]"#));
}

#[test]
fn a_repositorys_own_folder_keeps_its_settings_read_only() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("objects")).unwrap();
    std::fs::create_dir_all(dir.path().join("hooks")).unwrap();
    std::fs::write(dir.path().join("HEAD"), "").unwrap();
    let mount = Mount {
        source: dir.path().into(),
        target: "/g".into(),
        writable: true,
    };
    let all = with_protected(std::slice::from_ref(&mount));
    assert_eq!(all.len(), 2);
    assert_eq!(
        (all[1].target.as_str(), all[1].writable),
        ("/g/hooks", false)
    );
    let read = Mount {
        writable: false,
        ..mount
    };
    assert_eq!(with_protected(&[read]).len(), 1);
}

/// The engine is found again when a session brings the folder it lies in, and what a container may write is known from
/// the start.
#[cfg(unix)]
#[test]
fn an_engine_found_before_a_session_mounted_its_folder_is_let_go() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    let mount = |name: &str, writable| {
        std::fs::create_dir(root.join(name)).unwrap();
        Mount {
            source: root.join(name),
            target: format!("/{name}"),
            writable,
        }
    };
    let mut options = ContainerOptions::new("img:1");
    options.mounts = vec![mount("data", true), mount("fixed", false)];
    options.mount_workspace = true;
    options.per_session = true;
    let places = ContainerPlaces::new(options, &[]).unwrap();
    let changeable = |name: &str| crate::own_program::commands_can_change(&root.join(name));
    assert!(changeable("data/bin/docker"));
    assert!(!changeable("fixed/bin/docker"));

    let folder = root.join("project");
    std::fs::create_dir_all(folder.join(".venv/bin")).unwrap();
    let program = folder.join(".venv/bin/docker");
    std::fs::write(&program, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    *places.shared.engine.lock() = Some(Engine {
        kind: EngineKind::Docker,
        program: program.clone(),
    });
    assert_eq!(places.shared.engine().unwrap().program, program);
    places.set_workspace("s", &[folder.to_string_lossy().into_owned()]);
    // Another one of this machine, or none: not this one.
    if let Ok(engine) = places.shared.engine() {
        assert_ne!(engine.program, program);
    }
}

#[test]
fn the_folders_an_engine_puts_are_those_that_are_missing() {
    let put = |there, folder| folders_to_put(there, folder);
    assert_eq!(put("/", "/workspace"), [("/", "workspace")]);
    assert_eq!(put("/srv", "/srv/a/b"), [("/srv", "a"), ("/srv/a", "b")]);
    // It is there and another user's.
    assert_eq!(put("/srv/a", "/srv/a"), [("/srv", "a")]);
    assert!(put("/", "/").is_empty());
}

/// The archive is read by the `tar` of this machine as one folder with that mode and those numbers.
#[cfg(unix)]
#[test]
fn an_archive_of_a_folder_names_its_user() {
    use std::io::Write as _;
    let mut tar = std::process::Command::new("tar")
        .args(["-t", "-v", "-n", "-f", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let archive = folder_archive("work space", 1000, 2_000_000).unwrap();
    tar.stdin.take().unwrap().write_all(&archive).unwrap();
    let done = tar.wait_with_output().unwrap();
    let said = String::from_utf8(done.stdout).unwrap();
    assert!(done.status.success());
    assert!(said.starts_with("drwxr-xr-x"), "{said}");
    assert!(said.contains("1000") && said.contains("2000000"), "{said}");
    assert!(said.trim_end().ends_with("work space/"), "{said}");
    assert!(folder_archive(&"x".repeat(100), 1, 1).is_none());
}

#[test]
fn a_windows_folder_is_named_by_its_drive_however_it_is_written() {
    for folder in [r"C:\a\b", r"\\?\C:\a\b"] {
        assert_eq!(super::inside_name(folder).unwrap(), "/c/a/b", "{folder}");
    }
    assert!(super::inside_name(r"\\server\share\a").is_err());
    assert!(super::inside_name(r"\\?\UNC\server\share\a").is_err());
}

/// The entry a `.git` file names may hold anything. The read of a pipe fails the test after a minute instead of
/// holding it.
#[cfg(unix)]
#[test]
fn a_pipe_in_the_place_of_a_worktrees_entry_is_not_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("p");
    let entry = folder.join("own/.git/worktrees/w");
    std::fs::create_dir_all(&entry).unwrap();
    std::fs::write(folder.join(".git"), "gitdir: own/.git/worktrees/w\n").unwrap();
    let status = std::process::Command::new("mkfifo")
        .arg(entry.join("gitdir"))
        .status()
        .unwrap();
    assert!(status.success());
    let mount = Mount {
        source: folder.clone(),
        target: "/p".into(),
        writable: true,
    };
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(common_git(&folder, &mount).is_none()));
    let none = result
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("no pipe is waited for");
    assert!(none);
}
