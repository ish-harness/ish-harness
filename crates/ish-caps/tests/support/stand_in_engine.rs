//! Stands in for `docker` and `podman` in tests: it takes their arguments, notes them, and keeps "containers" that are
//! folders beside it. What runs "in" one runs in `sh` on this machine with the paths of the container turned into
//! paths of its folder. It shows what ish asks of an engine and how ish deals with the answers; it isolates nothing.
//!
//! All it keeps lies in the folder it was copied to: `log` (one line of JSON for each call), `images/`, `containers/`.
//! A test changes its behaviour with files there: `down` (the engine does not answer), `fail-SUBCOMMAND` (that call
//! fails with the file's text), `other-run` (another caller's `run` was faster: it made the container and has not started
//! it), `warn-run` (the text `run` says beside starting), `info`, `image-user`, `slow-exec`
//! (milliseconds before an `exec` begins), `closed-root` (the container's user may make no folder at its top), `shell` (the
//! shell that stands for `sh`).

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Stdio};

fn die(text: &str, status: i32) -> ! {
    eprintln!("{text}");
    exit(status);
}

struct Container {
    folder: PathBuf,
}

/// The values of option `name` among `arguments`.
fn values<'a>(arguments: &'a [String], name: &str) -> Vec<&'a str> {
    arguments
        .windows(2)
        .filter(|pair| pair[0] == name)
        .map(|pair| pair[1].as_str())
        .collect()
}

impl Container {
    fn named(home: &Path, name: &str) -> Container {
        Container {
            folder: home.join("containers").join(name),
        }
    }

    fn there(home: &Path, name: &str) -> Container {
        let found = Container::named(home, name);
        if !found.folder.is_dir() {
            die(
                &format!("Error response from daemon: No such container: {name}"),
                1,
            );
        }
        found
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.folder.join(file)).unwrap_or_default()
    }

    /// Each path inside and the path on this machine that stands for it.
    fn places(&self) -> Vec<(String, String)> {
        let root = self.folder.join("root").display().to_string();
        let mut places: Vec<(String, String)> = self
            .read("mounts")
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(target, source)| (target.into(), source.into()))
            .collect();
        let work = self.read("workdir");
        if !places.iter().any(|(target, _)| *target == work) {
            places.push((work.clone(), format!("{root}{work}")));
        }
        places.push(("/tmp/.ish".into(), format!("{root}/tmp/.ish")));
        // `sh` takes a backslash for itself: a folder of Windows is named to it with slashes.
        if cfg!(windows) {
            for (_, outside) in &mut places {
                *outside = outside.replace('\\', "/");
            }
        }
        places.sort_by_key(|(target, _)| std::cmp::Reverse(target.len()));
        places
    }

    fn outside(&self, text: &str) -> String {
        // Through marks, so no replaced text is replaced again.
        let places = self.places();
        let mut text = text.to_string();
        for (at, (inside, _)) in places.iter().enumerate() {
            text = text.replace(inside.as_str(), &format!("\u{1}{at}\u{1}"));
        }
        for (at, (_, outside)) in places.iter().enumerate() {
            text = text.replace(&format!("\u{1}{at}\u{1}"), outside);
        }
        text
    }

    fn inside(&self, mut bytes: Vec<u8>) -> Vec<u8> {
        for (inside, outside) in self.places() {
            bytes = replaced(&bytes, outside.as_bytes(), inside.as_bytes());
        }
        bytes
    }

    fn running(&self) -> bool {
        self.read("pid").trim().parse().is_ok_and(alive)
    }

    fn start(&self) {
        let script = self.outside(&self.read("command"));
        let mut command = shell_of(self.folder.parent().unwrap().parent().unwrap());
        command
            .args(["-c", &script])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        match command.spawn() {
            Ok(child) => fs::write(self.folder.join("pid"), child.id().to_string()).unwrap(),
            Err(e) => die(&format!("no sh: {e}"), 125),
        }
    }

    /// Ends what this stand-in started for the container: its waiting process and the calls it notes.
    fn stop(&self) {
        let mut groups = vec![self.read("pid")];
        let state = self.folder.join("root").join("tmp").join(".ish");
        for entry in fs::read_dir(state).into_iter().flatten().flatten() {
            if entry.path().extension().is_some_and(|e| e == "pid") {
                groups.push(fs::read_to_string(entry.path()).unwrap_or_default());
            }
        }
        for group in groups {
            if let Ok(pid) = group.trim().parse() {
                end_group(pid);
            }
        }
        let _ = fs::remove_file(self.folder.join("pid"));
    }
}

fn replaced(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut done = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at..].starts_with(from) {
            done.extend_from_slice(to);
            at += from.len();
        } else {
            done.push(bytes[at]);
            at += 1;
        }
    }
    done
}

#[cfg(unix)]
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only asks.
    let there = pid > 1 && unsafe { libc::kill(pid, 0) } == 0;
    // It also finds a zombie: a process that ended and that the first process of this machine did not take in.
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"));
    there && !stat.is_ok_and(|s| s.rsplit_once(") ").is_some_and(|x| x.1.starts_with('Z')))
}

#[cfg(not(unix))]
fn alive(_pid: i32) -> bool {
    true
}

#[cfg(unix)]
fn end_group(pid: i32) {
    // Only a group of its own, as this stand-in and the shell texts of ish make them.
    // SAFETY: plain system calls on a number read from a file of this stand-in's own folder.
    unsafe {
        if pid > 1 && libc::getpgid(pid) == pid {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn end_group(pid: i32) {
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn shell_of(home: &Path) -> Command {
    let named = fs::read_to_string(home.join("shell")).unwrap_or("sh".into());
    let mut words = named.split_whitespace();
    let mut command = Command::new(words.next().unwrap());
    command.args(words);
    command
}

/// Whether the user of the tests may make folders in `folder`.
fn writable(folder: &Path, may: bool) {
    let mut mode = fs::metadata(folder).unwrap().permissions();
    #[cfg(unix)]
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, if may { 0o755 } else { 0o555 });
    #[cfg(not(unix))]
    mode.set_readonly(!may);
    fs::set_permissions(folder, mode).unwrap();
}

/// `cp - NAME:FOLDER` with an archive of one folder.
fn copy(home: &Path, target: &str) {
    let (name, folder) = target.split_once(':').expect("NAME:FOLDER");
    let container = Container::there(home, name);
    let mut archive = Vec::new();
    std::io::stdin().read_to_end(&mut archive).unwrap();
    let new = archive[..100].split(|byte| *byte == 0).next().unwrap();
    let new = String::from_utf8(new.to_vec()).unwrap();
    assert_eq!((archive[156], archive.len()), (b'5', 1536), "one folder");
    let root = container.folder.join("root");
    writable(&root, true);
    let inside = format!(
        "{}/{}",
        folder.trim_end_matches('/'),
        new.trim_end_matches('/')
    );
    fs::create_dir_all(root.join(inside.trim_start_matches('/'))).unwrap();
    writable(&root, false);
}

fn taken(name: &str) -> ! {
    die(
        &format!("docker: Error response from daemon: Conflict. The container name \"/{name}\" is already in use by another container."),
        125,
    )
}

fn run(home: &Path, arguments: &[String]) {
    let name = values(arguments, "--name")[0].to_string();
    let container = Container::named(home, &name);
    if container.folder.exists() {
        taken(&name);
    }
    let entry = arguments
        .iter()
        .position(|a| a == "--entrypoint")
        .expect("an entrypoint");
    // --entrypoint sh IMAGE -c TEXT
    let command = &arguments[entry + 4];
    let work = "/workspace";
    let root = container.folder.join("root");
    fs::create_dir_all(root.join("tmp")).unwrap();
    let mounts: String = values(arguments, "--mount")
        .iter()
        .map(|mount| {
            let part = |key: &str| {
                mount
                    .split(',')
                    .find_map(|part| part.strip_prefix(key))
                    .unwrap_or_default()
            };
            format!("{}\t{}\n", part("target="), part("source="))
        })
        .collect();
    let write = |file: &str, text: &str| fs::write(container.folder.join(file), text).unwrap();
    write("mounts", &mounts);
    write("workdir", work);
    write("command", command);
    if home.join("closed-root").exists() {
        // As an image is for a user who is not root.
        writable(&root, false);
    }
    write("labels", &values(arguments, "--label").join("\n"));
    if fs::remove_file(home.join("other-run")).is_ok() {
        taken(&name);
    }
    container.start();
    if let Ok(warning) = fs::read_to_string(home.join("warn-run")) {
        eprintln!("{}", warning.trim());
    }
    println!("0123456789ab");
}

fn exec(home: &Path, arguments: &[String]) {
    let shell = arguments.iter().position(|a| a == "sh").expect("a shell");
    let container = Container::there(home, &arguments[shell - 1]);
    if !container.running() {
        die(
            &format!(
                "Error response from daemon: container {} is not running",
                arguments[shell - 1]
            ),
            1,
        );
    }
    if let Ok(wait) = fs::read_to_string(home.join("slow-exec")) {
        std::thread::sleep(std::time::Duration::from_millis(
            wait.trim().parse().unwrap(),
        ));
    }
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).unwrap();
    let inner = &arguments[shell + 1..];
    if inner.last().is_some_and(|text| text.contains("$(cat)")) {
        input = container
            .outside(&String::from_utf8(input).expect("a text"))
            .into_bytes();
    }
    let mut child = shell_of(home)
        .args(inner.iter().map(|text| container.outside(text)))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .current_dir(container.folder.join("root"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| die(&format!("no sh: {e}"), 127));
    let mut stdin = child.stdin.take().unwrap();
    let feed = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let done = child.wait_with_output().unwrap();
    let _ = feed.join();
    let _ = std::io::stderr().write_all(&container.inside(done.stderr));
    let _ = std::io::stdout().write_all(&container.inside(done.stdout));
    exit(done.status.code().unwrap_or(137));
}

pub fn main() {
    // Not `Path::canonicalize`: on Windows that names `\\?\C:\...`, which `sh` cannot open.
    let home = std::env::current_exe()
        .and_then(ish_data_plane::paths::canonicalize)
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let line = serde_json::to_string(&arguments).unwrap() + "\n";
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("log"))
        .and_then(|mut log| log.write_all(line.as_bytes()))
        .unwrap();
    if home.join("down").exists() {
        die("Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?", 1);
    }
    let subcommand = arguments.first().map(String::as_str).unwrap_or_default();
    if let Ok(text) = fs::read_to_string(home.join(format!("fail-{subcommand}"))) {
        die(text.trim(), 125);
    }
    let last = arguments.last().cloned().unwrap_or_default();
    match subcommand {
        "info" => {
            let known = fs::read_to_string(home.join("info"));
            println!("{}", known.unwrap_or("8 [\"name=seccomp\"]".into()).trim());
        }
        "image" => {
            let image = home.join("images").join(last.replace(['/', ':'], "_"));
            if !image.exists() {
                die(&format!("Error: No such image: {last}"), 1);
            }
            let user = fs::read_to_string(home.join("image-user"));
            println!("{}", user.unwrap_or_default().trim());
        }
        "pull" => {
            fs::create_dir_all(home.join("images")).unwrap();
            fs::write(home.join("images").join(last.replace(['/', ':'], "_")), "").unwrap();
        }
        "run" => run(&home, &arguments),
        "exec" => exec(&home, &arguments),
        "cp" => copy(&home, &last),
        "container" => {
            let container = Container::there(&home, &last);
            println!(
                "{}",
                if container.running() {
                    "running"
                } else {
                    "exited"
                }
            );
        }
        "start" => Container::there(&home, &last).start(),
        "stop" => Container::there(&home, &last).stop(),
        "restart" => {
            let container = Container::there(&home, &last);
            container.stop();
            container.start();
        }
        "rm" => {
            let container = Container::named(&home, &last);
            if container.folder.exists() {
                container.stop();
                writable(&container.folder.join("root"), true);
                fs::remove_dir_all(&container.folder).unwrap();
            }
        }
        "ps" => {
            let filter = values(&arguments, "--filter")[0];
            let label = filter.strip_prefix("label=").unwrap();
            for entry in fs::read_dir(home.join("containers")).into_iter().flatten() {
                let folder = entry.unwrap().path();
                let labels = fs::read_to_string(folder.join("labels")).unwrap_or_default();
                if labels.lines().any(|own| own == label) {
                    println!("{}", folder.file_name().unwrap().to_string_lossy());
                }
            }
        }
        other => die(&format!("unknown command: {other}"), 125),
    }
}
