//! What a confined command needs on macOS to stay in its own temporary folder: programs there ask the system for the
//! user's temporary folder before they look at `TMPDIR`, and that one is refused. (Opening it, or names in it, would
//! let a confined job change files that unconfined programs run.) Built for tests on every Unix.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

const MKTEMP: &str = "/usr/bin/mktemp";

/// A `mktemp` that names the place itself where the system's would ask for it, and is the system's in all else.
/// `real` goes in as text the shell reads: a constant.
fn mktemp_script(real: &str) -> String {
    format!(
        r#"#!/bin/sh
# Written by ish: mktemp in $TMPDIR, for commands that may write only there.
directory= quiet= dry= prefix=tmp named=
while getopts :dqut:p: option; do
  case $option in
    d) directory=-d ;;
    q) quiet=-q ;;
    u) dry=-u ;;
    t) prefix=$OPTARG named=1 ;;
    *) exec {real} "$@" ;;
  esac
done
if [ -z "$TMPDIR" ] || {{ [ -z "$named" ] && [ "$#" -ge "$OPTIND" ]; }}; then
  exec {real} "$@"
fi
shift "$((OPTIND - 1))"
exec {real} ${{directory:+"$directory"}} ${{quiet:+"$quiet"}} ${{dry:+"$dry"}} "${{TMPDIR%/}}/$prefix.XXXXXXXXXX" "$@"
"#
    )
}

/// Puts the script in `bin`, a folder the commands read and do not change.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn write_mktemp(bin: &Path) -> std::io::Result<()> {
    write_script(&bin.join("mktemp"), &mktemp_script(MKTEMP))
}

fn write_script(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let there = std::fs::symlink_metadata(path);
    if there.is_ok_and(|meta| meta.is_file() && meta.mode() & 0o777 == 0o500)
        && std::fs::read(path).is_ok_and(|now| now == text.as_bytes())
    {
        return Ok(());
    }
    // Put in place whole: another call may be running the one that is there.
    let new = path.with_extension(uuid::Uuid::new_v4().simple().to_string());
    let made = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o500)
        .open(&new)
        .and_then(|mut file| {
            // The user's umask may have taken from the mode above.
            file.set_permissions(std::fs::Permissions::from_mode(0o500))?;
            file.write_all(text.as_bytes())
        })
        .and_then(|()| std::fs::rename(&new, path));
    if made.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    made
}

/// The variables macOS needs besides the ones every system gets.
pub(super) fn environment(
    temp: &Path,
    bin: &Path,
    env: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let of = |name: &str| env.get(name).map(String::as_str).filter(|v| !v.is_empty());
    let path = of("PATH").unwrap_or("/usr/bin:/bin:/usr/sbin:/sbin");
    let java = format!("-Djava.io.tmpdir={}", java_word(&temp.to_string_lossy()));
    let java = match of("JAVA_TOOL_OPTIONS") {
        Some(user) => format!("{user} {java}"),
        None => java,
    };
    vec![
        ("PATH".into(), format!("{}:{path}", bin.display())),
        (
            "CLANG_MODULE_CACHE_PATH".into(),
            temp.join("cache/clang").to_string_lossy().into_owned(),
        ),
        ("JAVA_TOOL_OPTIONS".into(), java),
    ]
}

/// `text` as (part of) one word of `JAVA_TOOL_OPTIONS`, which splits at blanks outside quotes of either kind and has
/// no escapes.
fn java_word(text: &str) -> String {
    let quoted: Vec<String> = text.split('"').map(|part| format!("\"{part}\"")).collect();
    quoted.join("'\"'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The script over a stand-in that prints its arguments, one in brackets each.
    #[test]
    fn mktemp_names_the_place_only_where_the_system_would_ask_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let place = |name: &str| dir.path().join(name);
        let real = place("real");
        write_script(&real, "#!/bin/sh\nprintf '[%s]' \"$@\"\n").unwrap();
        let script = mktemp_script(real.to_str().unwrap());
        write_script(&place("mktemp"), &script).unwrap();
        let run = |args: &[&str], temp: Option<&str>| {
            let mut command = std::process::Command::new(place("mktemp"));
            command.args(args).env_remove("TMPDIR").current_dir(&dir);
            if let Some(temp) = temp {
                command.env("TMPDIR", temp);
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let odd = "a b'\"$(touch bad)`touch bad`;*";
        let odd_named = format!("[/t p/{odd}.XXXXXXXXXX]");
        for (args, expected) in [
            (&[][..], "[/t p/tmp.XXXXXXXXXX]"),
            (&["-d"], "[-d][/t p/tmp.XXXXXXXXXX]"),
            (&["-q", "-u"], "[-q][-u][/t p/tmp.XXXXXXXXXX]"),
            (&["-qdu"], "[-d][-q][-u][/t p/tmp.XXXXXXXXXX]"),
            (&["-t", "x"], "[/t p/x.XXXXXXXXXX]"),
            (&["-dt", "x"], "[-d][/t p/x.XXXXXXXXXX]"),
            (&["-tx"], "[/t p/x.XXXXXXXXXX]"),
            (&["-t", "-x"], "[/t p/-x.XXXXXXXXXX]"),
            (&["-t", odd], &odd_named),
            (
                &["-t", "x", "a.XX", "b c.XX"],
                "[/t p/x.XXXXXXXXXX][a.XX][b c.XX]",
            ),
            // The system's own: a place of the caller's, a mistake, options it alone knows.
            (&["./own.XXXXXX"], "[./own.XXXXXX]"),
            (&["-d", "a.XX", "b c.XX"], "[-d][a.XX][b c.XX]"),
            (&["-p", "/p q", "-t", "x"], "[-p][/p q][-t][x]"),
            (&["-d", "-t", "x", "-p", "/p"], "[-d][-t][x][-p][/p]"),
            (&["-t"], "[-t]"),
            (&["-z", odd], &format!("[-z][{odd}]")),
            (&["--directory"], "[--directory]"),
            (&["--", "-a.XX"], "[--][-a.XX]"),
        ] {
            assert_eq!(run(args, Some("/t p/")), *expected, "{args:?}");
        }
        assert_eq!(run(&["-t", "x"], None), "[-t][x]");
        assert!(!place("bad").exists());
    }

    #[test]
    fn a_script_is_put_in_place_once_and_put_right_when_it_is_not_what_it_should_be() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mktemp");
        write_mktemp(dir.path()).unwrap();
        let inode = || std::os::unix::fs::MetadataExt::ino(&file.metadata().unwrap());
        let first = inode();
        write_mktemp(dir.path()).unwrap();
        assert_eq!(first, inode());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&file, "other").unwrap();
        write_mktemp(dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            mktemp_script(MKTEMP)
        );
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o500);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Also for a user whose umask takes every right away.
    #[test]
    fn the_script_can_be_run_under_a_strict_umask() {
        const FOLDER: &str = "ISH_TEST_STRICT_UMASK";
        if let Some(folder) = std::env::var_os(FOLDER) {
            write_mktemp(Path::new(&folder)).unwrap();
            return;
        }
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let mut helper = std::process::Command::new(std::env::current_exe().unwrap());
        helper
            .args([
                "--exact",
                "confine::mac_tools::tests::the_script_can_be_run_under_a_strict_umask",
            ])
            .env(FOLDER, dir.path());
        // SAFETY: one system call, between fork and exec.
        unsafe {
            helper.pre_exec(|| {
                libc::umask(0o777);
                Ok(())
            });
        }
        let output = helper.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let mode = dir.path().join("mktemp").metadata().unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o500);
    }

    #[test]
    fn the_variables_keep_what_the_user_has() {
        let user: BTreeMap<String, String> = [
            ("PATH", "/opt/bin:/usr/bin"),
            ("JAVA_TOOL_OPTIONS", "-Xmx1g -Dx='a b'"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        let set = |env| -> BTreeMap<String, String> {
            environment(Path::new("/t p"), Path::new("/o/bin"), env)
                .into_iter()
                .collect()
        };
        let with = set(&user);
        assert_eq!(with["PATH"], "/o/bin:/opt/bin:/usr/bin");
        assert_eq!(
            with["JAVA_TOOL_OPTIONS"],
            "-Xmx1g -Dx='a b' -Djava.io.tmpdir=\"/t p\""
        );
        assert_eq!(with["CLANG_MODULE_CACHE_PATH"], "/t p/cache/clang");
        let without = set(&BTreeMap::new());
        assert_eq!(without["PATH"], "/o/bin:/usr/bin:/bin:/usr/sbin:/sbin");
        assert_eq!(without["JAVA_TOOL_OPTIONS"], "-Djava.io.tmpdir=\"/t p\"");
        assert_eq!(java_word("a\"b"), "\"a\"'\"'\"b\"");
    }
}
