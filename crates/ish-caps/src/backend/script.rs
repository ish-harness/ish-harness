//! The shell texts the tools of a separate sandbox run in it, and how their answers are read.
//!
//! They need a POSIX `sh` with the [`PROGRAMS`], and `/proc` or `ps`. Each prints lines that start with a mark of its own call, so nothing else a sandbox prints is taken for
//! an answer, and ends with status 0: another status comes from what runs the shell, not from the text.

/// The folder inside a sandbox that holds what ish stores there.
pub(super) const STATE_DIR: &str = "/tmp/.ish";
/// The home folder of a container's user, whom the image need not know.
pub(super) const HOME_DIR: &str = "/tmp/.ish/home";
/// Changes with every use of a container.
const USED: &str = "/tmp/.ish/used";
/// What the shell texts call beside the shell's own commands.
pub(super) const PROGRAMS: &str = "cat chmod find head ls mkdir rm sleep tail tr wc";
/// An output up to this size comes with the answer; a larger one is fetched as a file.
pub(super) const INLINE_BYTES: u64 = 64 * 1024;

/// `text` as one word of a POSIX shell.
pub(super) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The mark of call `id`.
fn mark(id: &str) -> String {
    format!("#ISH-{id}")
}

/// Shell functions: `members` prints the live processes of call `$I`, whose first is `$P`: those of its session or
/// group. Where nothing gives a command a session (`$I.loose`), those that carry its mark in their environment and
/// all that descend from them. `label PID` prints a command line.
///
/// No shell is asked for job control (`set -m`): `dash` refuses it without a terminal, and `bash` now and then
/// fails to make the group and says so in the middle of its output.
const PROCESSES: &str = r#"members() {
  [ -n "$P" ] || return 0
  if [ -e "/tmp/.ish/$I.loose" ]; then
    A=" "; W=1
    while [ -n "$W" ]; do
      W=
      for F in /proc/[0-9]*/stat; do
        { read -r L <"$F"; } 2>/dev/null || continue
        N=${F#/proc/}; N=${N%/stat}
        case "$A" in *" $N "*) continue;; esac
        set -- ${L##*) }
        [ "$1" = Z ] && continue
        case "$A" in
          *" $2 "*) ;;
          *) case "$(tr '\0' '\n' <"/proc/$N/environ" 2>/dev/null)" in *"ISH_SANDBOX_CALL=$I"*) ;; *) continue;; esac;;
        esac
        A="$A$N "; W=1
      done
    done
    for N in $A; do echo "$N"; done
  elif [ -r /proc/self/stat ]; then
    for F in /proc/[0-9]*/stat; do
      { read -r L <"$F"; } 2>/dev/null || continue
      N=${F#/proc/}; N=${N%/stat}
      set -- ${L##*) }
      [ "$1" = Z ] && continue
      if [ "$3" = "$P" ] || [ "$4" = "$P" ]; then echo "$N"; fi
    done
  else
    ps -A -o pid=,pgid=,stat= 2>/dev/null | while read -r N G T; do
      case "$T" in Z*) continue;; esac
      if [ "$G" = "$P" ]; then echo "$N"; fi
    done
  fi
}
label() {
  if [ -r "/proc/$1/cmdline" ]; then tr '\0\n' '  ' <"/proc/$1/cmdline" 2>/dev/null
  else ps -p "$1" -o command= 2>/dev/null | tr '\n' ' '
  fi
}
"#;

/// Where the output of `bash` call `id` is kept.
pub(super) fn output_path(id: &str) -> String {
    format!("{STATE_DIR}/bash-{id}.out")
}

/// Where the text of `bash` call `id` is uploaded when it is too long for an argument.
pub(super) fn command_path(id: &str) -> String {
    format!("{STATE_DIR}/up-command-{id}")
}

/// What gives a command a session of its own where there is no `setsid` program. It says nothing about locales, which
/// would be in the command's output.
const PERL_SETSID: &str =
    "use POSIX (); delete $ENV{PERL_BADLANG}; POSIX::setsid() > 0 or exit 126; exec {$ARGV[0]} @ARGV or exit 127";

/// Runs `command` in `cwd` as a session of its own under the name `id`, waits for its shell, and answers (marked with
/// `call`, a word the command cannot read from a file's name) with its status, the size of its
/// output, the processes it left and the output when it is small. `fail group`: nothing here can keep the processes of
/// a command together, so it was not run. What the shell itself has to say goes nowhere.
pub(super) fn bash(call: &str, id: &str, command: &str, cwd: &str) -> String {
    let (mark, output) = (mark(call), output_path(id));
    format!(
        r#"exec 2>/dev/null
{PROCESSES}D={STATE_DIR}; I={id}; O={output}
C={command}
(umask 077; mkdir -p "$D" && : >"$O") 2>/dev/null || {{ echo "{mark} fail store"; echo "{mark} end"; exit 0; }}
cd {cwd} 2>/dev/null || {{ rm -f "$O"; echo "{mark} fail cwd"; echo "{mark} end"; exit 0; }}
S=$(command -v bash) || S=sh
if command -v setsid >/dev/null 2>&1; then
  setsid "$S" -c "$C" </dev/null >"$O" 2>&1 &
elif command -v perl >/dev/null 2>&1 && perl -e 'use POSIX ()'; then
  PERL_BADLANG=0 perl -e '{PERL_SETSID}' "$S" -c "$C" </dev/null >"$O" 2>&1 &
elif [ -r /proc/self/environ ]; then
  : >"$D/$I.loose"
  ISH_SANDBOX_CALL="$I" "$S" -c "$C" </dev/null >"$O" 2>&1 &
else
  rm -f "$O"; echo "{mark} fail group"; echo "{mark} end"; exit 0
fi
P=$!
echo "$P" >"$D/$I.pid"
[ -e "$D/$I.stop" ] && kill -KILL "$P" $(members) 2>/dev/null
wait "$P" 2>/dev/null; E=$?
N=$(wc -c <"$O"); M=$(members)
echo; echo "{mark} done $E" $N
for Q in $M; do echo "{mark} job $Q $(label "$Q")"; done
echo "{mark} end"
[ "$N" -le {INLINE_BYTES} ] && cat "$O"
[ -n "$M" ] || {{ rm -f "$D/$I.pid" "$D/$I.stop" "$D/$I.loose"; [ "$N" -le {kept} ] && rm -f "$O"; }}
exit 0
"#,
        command = quote(command),
        cwd = quote(cwd),
        kept = crate::output_cap::OUTPUT_INLINE_LIMIT,
    )
}

/// Ends every process of `bash` call `id`: first asked, after two seconds forced. Answers with what is left. A command
/// that just started may not have its session yet: it is waited for.
pub(super) fn end(call: &str, id: &str) -> String {
    let mark = mark(call);
    format!(
        r#"exec 2>/dev/null
{PROCESSES}D={STATE_DIR}; I={id}
(umask 077; mkdir -p "$D" && : >"$D/$I.stop") 2>/dev/null
P=$(cat "$D/$I.pid" 2>/dev/null)
M=$(members); K=0
while [ -z "$M" ] && [ -n "$P" ] && [ "$K" -lt 10 ] && kill -0 "$P"; do
  sleep 0.1 || sleep 1
  K=$((K+1)); M=$(members)
done
K=0
[ -n "$M" ] && kill -TERM $M 2>/dev/null
while [ -n "$M" ] && [ "$K" -lt 20 ]; do
  sleep 0.1 2>/dev/null || sleep 1
  K=$((K+1)); M=$(members)
done
if [ -n "$M" ]; then
  kill -KILL $M 2>/dev/null
  sleep 0.2 2>/dev/null || sleep 1
  M=$(members)
fi
echo; echo "{mark} left" $M
echo "{mark} end"
exit 0
"#
    )
}

/// The live processes of the `bash` calls `ids`.
pub(super) fn alive(call: &str, ids: &[String]) -> String {
    let mark = mark(call);
    let ids = ids.join(" ");
    format!(
        r#"exec 2>/dev/null
{PROCESSES}echo
for I in {ids}; do
  P=$(cat {STATE_DIR}/$I.pid 2>/dev/null)
  echo "{mark} alive $I" $(members)
done
echo "{mark} end"
exit 0
"#
    )
}

/// What a container runs: it waits, and ends when ish did not use the container for `idle` seconds (zero: never) and
/// no call has a live process. Its shell also takes in the processes whose parents ended.
pub(super) fn wait(idle: u64) -> String {
    let step = (idle / 4).clamp(1, 15);
    format!(
        r#"{PROCESSES}trap 'exit 0' TERM INT
rm -f {STATE_DIR}/*.pid {STATE_DIR}/*.stop {STATE_DIR}/*.loose
K=0; V=
while :; do
  sleep {step} & wait $!
  [ {idle} -eq 0 ] && continue
  W=$(cat {USED} 2>/dev/null)
  if [ "$W" != "$V" ]; then V=$W; K=0; continue; fi
  K=$((K+{step}))
  [ "$K" -lt {idle} ] && continue
  for F in {STATE_DIR}/*.pid; do
    [ -e "$F" ] || continue
    I=${{F##*/}}; I=${{I%.pid}}
    P=$(cat "$F" 2>/dev/null)
    if [ -n "$(members)" ]; then K=0; fi
  done
  [ "$K" -eq 0 ] || exit 0
done
"#
    )
}

/// Notes in the container that ish uses it: what [`wait`] looks at.
pub(super) fn used(token: &str) -> String {
    format!("{{ mkdir -p {STATE_DIR} && echo {token} >{USED}; }} 2>/dev/null\n")
}

/// Settles a container that just started, as its user: the folders ish needs, and `folder`, which the user has to be
/// able to use. Says `missing NAME...` for programs that are not there, and `closed` when `folder` is not usable.
pub(super) fn settle(id: &str, folder: &str) -> String {
    ask(
        id,
        &format!(
            r#"M=
for C in {PROGRAMS}; do command -v "$C" >/dev/null 2>&1 || M="$M $C"; done
[ -z "$M" ] || say missing $M
(umask 077; mkdir -p {HOME_DIR}) 2>/dev/null || say nostore
d={folder}
{{ mkdir -p "$d" && [ -w "$d" ] && [ -x "$d" ]; }} 2>/dev/null || say closed"#,
            folder = quote(folder),
        ),
    )
}

/// Runs `body` with its output kept in a file, and answers with its status, the size and the output when it is
/// small. The file is `store(id)`; it is left only when the output is large.
pub(super) fn capture(call: &str, id: &str, body: &str) -> String {
    let (mark, store) = (mark(call), store(id));
    format!(
        r#"exec 2>/dev/null
O={store}
(umask 077; mkdir -p {STATE_DIR} && : >"$O") 2>/dev/null || {{ echo "{mark} fail store"; echo "{mark} end"; exit 0; }}
( {body}
) >"$O" 2>/dev/null </dev/null
E=$?
N=$(wc -c <"$O")
echo; echo "{mark} done $E" $N
echo "{mark} end"
[ "$N" -le {INLINE_BYTES} ] && {{ cat "$O"; rm -f "$O"; }}
exit 0
"#
    )
}

/// The file of [`capture`] `id`.
pub(super) fn store(id: &str) -> String {
    format!("{STATE_DIR}/out-{id}")
}

/// Runs `body`, which answers with `say WORD...`.
pub(super) fn ask(id: &str, body: &str) -> String {
    let mark = mark(id);
    format!("say() {{ echo; echo \"{mark} $*\"; }}\n{body}\nsay end\nexit 0\n")
}

/// The lines of an answer and what follows them.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Answer<'a> {
    /// The marked lines without their mark, the `end` left out.
    pub(super) lines: Vec<&'a str>,
    pub(super) rest: &'a str,
}

/// The answer of call `id` in `output`; `None` when it is not there or not whole.
pub(super) fn answer<'a>(id: &str, output: &'a str) -> Option<Answer<'a>> {
    let mark = format!("{} ", mark(id));
    let mut lines = Vec::new();
    let mut at = 0;
    for line in output.split_inclusive('\n') {
        at += line.len();
        let text = line.trim_end_matches(['\n', '\r']);
        let Some(said) = text.strip_prefix(&mark) else {
            continue;
        };
        if said == "end" {
            return Some(Answer {
                lines,
                rest: &output[at..],
            });
        }
        lines.push(said);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_is_quoted_whole() {
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's $HOME"), r"'it'\''s $HOME'");
    }

    #[test]
    fn an_answer_is_found_among_other_output() {
        let text =
            "motd\n\n#ISH-7 done 3 12\n#ISH-7 job 41 sleep 9\n#ISH-7 end\nhello\n#ISH-7 end\n";
        let found = answer("7", text).unwrap();
        assert_eq!(found.lines, ["done 3 12", "job 41 sleep 9"]);
        assert_eq!(found.rest, "hello\n#ISH-7 end\n");
        assert_eq!(answer("8", text), None);
        assert_eq!(answer("7", "#ISH-7 done 0 1\n"), None);
    }

    /// The driver texts run by the shells of this machine, their state in a folder of the test.
    #[cfg(unix)]
    mod run {
        use super::*;
        use std::path::Path;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        /// The shells that are here; `busybox` is one where it is installed.
        fn shells() -> Vec<Vec<&'static str>> {
            let all = [
                vec!["sh"],
                vec!["dash"],
                vec!["bash"],
                vec!["busybox", "sh"],
            ];
            let (here, not): (Vec<_>, Vec<_>) = all.into_iter().partition(|shell| {
                let tried = Command::new(shell[0])
                    .args(&shell[1..])
                    .args(["-c", ":"])
                    .output();
                tried.is_ok_and(|done| done.status.success())
            });
            for shell in not {
                println!("not run here: {}", shell.join(" "));
            }
            here
        }

        /// How a sandbox may start the shell: as it comes, leading a session, or in a session led by another.
        #[derive(Clone, Copy, Debug)]
        enum Started {
            Plain,
            Leader,
            InSession,
        }

        fn command(shell: &[&str], text: &str, dir: &Path, started: Started) -> Command {
            use std::os::unix::process::CommandExt;
            let text = text.replace("/tmp/", &format!("{}/", dir.display()));
            let mut command = match started {
                Started::InSession => {
                    let mut outer = Command::new("sh");
                    outer.args(["-c", "\"$@\"; exit $?", "sh"]).args(shell);
                    outer
                }
                _ => {
                    let mut own = Command::new(shell[0]);
                    own.args(&shell[1..]);
                    own
                }
            };
            command.args(["-c", &text]).stdin(Stdio::null());
            if !matches!(started, Started::Plain) {
                unsafe {
                    command.pre_exec(|| match libc::setsid() {
                        -1 => Err(std::io::Error::last_os_error()),
                        _ => Ok(()),
                    });
                }
            }
            command
        }

        /// What the shell writes to either stream, as a sandbox with one stream gives it.
        fn said(shell: &[&str], text: &str, dir: &Path, started: Started) -> String {
            let done = command(shell, text, dir, started).output().unwrap();
            assert_eq!(done.status.code(), Some(0), "{done:?}");
            String::from_utf8(done.stdout).unwrap() + &String::from_utf8(done.stderr).unwrap()
        }

        fn lines_of(id: &str, output: &str) -> Vec<String> {
            let found = answer(id, output).unwrap_or_else(|| panic!("no answer: {output}"));
            found.lines.iter().map(|line| line.to_string()).collect()
        }

        #[test]
        fn a_commands_output_is_its_own_and_nothing_else() {
            let dir = tempfile::tempdir().unwrap();
            for shell in shells() {
                for started in [Started::Plain, Started::Leader, Started::InSession] {
                    for (turn, (text, status, output)) in [
                        ("printf 'one\\ntwo\\n'", 0, "one\ntwo\n"),
                        ("echo a; echo b >&2; exit 3", 3, "a\nb\n"),
                        ("kill -KILL $$", 137, ""),
                        ("sleep 0 & wait; echo c", 0, "c\n"),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let id = format!("{turn}");
                        let whole = said(
                            &shell,
                            &bash(&id, &format!("f{id}"), text, "/"),
                            dir.path(),
                            started,
                        );
                        let wanted = format!(
                            "\n#ISH-{id} done {status} {}\n#ISH-{id} end\n{output}",
                            output.len()
                        );
                        assert_eq!(whole, wanted, "{shell:?} {started:?} {text}");
                    }
                }
            }
        }

        fn alive(pid: &str) -> bool {
            let shown = Command::new("ps")
                .args(["-p", pid, "-o", "stat="])
                .output()
                .unwrap();
            let state = String::from_utf8(shown.stdout).unwrap();
            !state.trim().is_empty() && !state.trim().starts_with('Z')
        }

        /// A command that is ended goes with all it started, also what its shell no longer waits for.
        fn ends_all(shell: &[&str], started: Started, path: Option<&Path>) {
            let dir = tempfile::tempdir().unwrap();
            let pids = dir.path().join("pids");
            // By a variable: the folders in the text are the test's.
            let text = r#"(sleep 300 & echo $! >>"$PIDS"); env -i /bin/sleep 300 & echo $! >>"$PIDS"; echo $$ >>"$PIDS"; echo all >>"$PIDS"; wait"#;
            let with = |mut command: Command| {
                command.env("PIDS", &pids);
                if let Some(path) = path {
                    command.env("PATH", path);
                }
                command
            };
            let mut call = with(command(
                shell,
                &bash("7", "f7", text, "/"),
                dir.path(),
                started,
            ))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
            let begun = Instant::now();
            let listed = || std::fs::read_to_string(&pids).unwrap_or_default();
            while !listed().contains("all") {
                assert!(
                    begun.elapsed() < Duration::from_secs(20),
                    "it did not start"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            let done = with(command(shell, &end("7", "f7"), dir.path(), started))
                .output()
                .unwrap();
            let output = String::from_utf8(done.stdout).unwrap();
            assert_eq!(lines_of("7", &output), ["left"], "{shell:?} {started:?}");
            for pid in listed().lines().filter(|line| *line != "all") {
                assert!(!alive(pid), "{shell:?} {started:?}: {pid} lives");
            }
            call.wait().unwrap();
        }

        #[test]
        fn ending_a_command_ends_all_it_started() {
            for shell in shells() {
                for started in [Started::Plain, Started::Leader, Started::InSession] {
                    ends_all(&shell, started, None);
                }
            }
        }

        /// Without `setsid` and `perl` a command is followed through /proc; where that is not there either, it is
        /// not run.
        #[test]
        fn without_a_way_to_make_a_session_a_command_is_followed_or_refused() {
            let dir = tempfile::tempdir().unwrap();
            let programs = dir.path().join("programs");
            std::fs::create_dir(&programs).unwrap();
            for name in PROGRAMS.split(' ').chain(["sh", "bash", "env", "ps"]) {
                let found = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                    .map(|folder| folder.join(name))
                    .find(|file| file.is_file());
                if let Some(file) = found {
                    std::os::unix::fs::symlink(file, programs.join(name)).unwrap();
                }
            }
            let sh = programs.join("sh").to_string_lossy().into_owned();
            if Path::new("/proc/self/environ").exists() {
                ends_all(&[&sh], Started::Leader, Some(&programs));
                return;
            }
            let ran = dir.path().join("ran");
            let text = bash("7", "f7", &format!("echo x >'{}'", ran.display()), "/");
            let done = command(&[&sh], &text, dir.path(), Started::Leader)
                .env("PATH", &programs)
                .output()
                .unwrap();
            let output = String::from_utf8(done.stdout).unwrap();
            assert_eq!(lines_of("7", &output), ["fail group"]);
            assert!(!ran.exists());
        }
    }
}
