//! The shell texts the tools of a separate sandbox run in it, and how their answers are read.
//!
//! They need a POSIX `sh` with the [`PROGRAMS`], and `/proc` or `ps`. Beyond POSIX they use `head -c`, `find -mmin`, and
//! `setsid`, `perl` or `/proc` to follow a command. Each prints lines that start with a mark of its own call, so nothing else a sandbox prints is taken for
//! an answer, and ends with status 0: another status comes from what runs the shell, not from the text.

/// The folder inside a sandbox that holds what ish stores there.
pub(super) const STATE_DIR: &str = "/tmp/.ish";
/// The home folder of a container's user, whom the image need not know.
pub(super) const HOME_DIR: &str = "/tmp/.ish/home";
/// Changes with every use of a container.
const USED: &str = "/tmp/.ish/used";
/// What the shell texts call beside the shell's own commands.
pub(super) const PROGRAMS: &str = "cat chmod cksum cp find head id ls mkdir mv rm sleep tail tr wc";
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
  sleep 0.1 || {{ sleep 1; K=$((K+9)); }}
  K=$((K+1)); M=$(members)
done
K=0
[ -n "$M" ] && kill -TERM $M 2>/dev/null
while [ -n "$M" ] && [ "$K" -lt 20 ]; do
  sleep 0.1 2>/dev/null || {{ sleep 1; K=$((K+9)); }}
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
rm -f {STATE_DIR}/*.pid {STATE_DIR}/*.stop {STATE_DIR}/*.loose {STATE_DIR}/*.busy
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
  for F in {STATE_DIR}/*.busy; do
    [ -e "$F" ] || continue
    if kill -0 "$(cat "$F")" 2>/dev/null; then K=0; else rm -f "$F"; fi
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

/// Marks the shell that runs this as one that moves a file: a container does not stop under it, however long it takes.
pub(super) fn busy(id: &str) -> String {
    format!(
        "B={STATE_DIR}/{id}.busy; trap 'rm -f \"$B\"' EXIT; {{ echo $$ >\"$B\"; }} 2>/dev/null\n"
    )
}

/// Settles a container that just started, as its user: the folders ish needs, and `folder`, which the user has to be
/// able to use. Says `missing NAME...` for programs that are not there, and `closed UID GID FOLDER` when `folder` is not
/// usable: its own numbers, and the first folder on the way up that is there.
pub(super) fn settle(id: &str, folder: &str) -> String {
    ask(
        id,
        &format!(
            r#"M=
for C in {PROGRAMS}; do command -v "$C" >/dev/null 2>&1 || M="$M $C"; done
[ -z "$M" ] || say missing $M
(umask 077; mkdir -p {HOME_DIR}) 2>/dev/null || say nostore
d={folder}
if ! {{ mkdir -p "$d" && [ -w "$d" ] && [ -x "$d" ]; }} 2>/dev/null; then
  while [ ! -d "$d" ]; do d=${{d%/*}}; [ -n "$d" ] || d=/; done
  say closed "$(id -u)" "$(id -g)" "$d"
fi"#,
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

/// What `cksum` prints for `bytes`: the CRC of POSIX and the length.
pub(super) fn checksum(bytes: &[u8]) -> String {
    let mut length = bytes.len();
    let tail = std::iter::from_fn(|| {
        (length > 0).then(|| {
            let byte = length as u8;
            length >>= 8;
            byte
        })
    });
    let table: [u32; 256] = std::array::from_fn(|at| {
        (0..8).fold((at as u32) << 24, |crc, _| {
            (crc << 1)
                ^ if crc & 0x8000_0000 != 0 {
                    0x04C1_1DB7
                } else {
                    0
                }
        })
    });
    let crc = bytes.iter().copied().chain(tail).fold(0u32, |crc, byte| {
        (crc << 8) ^ table[((crc >> 24) as u8 ^ byte) as usize]
    });
    format!("{} {}", !crc, bytes.len())
}

/// Puts the uploaded file `sent` at `path`, in `folder`: through `beside`, a name next to it, or in place. `known`: the
/// [`checksum`] the file must still have. Says `ok`, `inplace`, `changed`, `dir`, `special`, `failed WHY`, or
/// `lost WHY` when the file was cut and what it held could not be put back: that stays in `<sent>.old`.
pub(super) fn put(
    path: &str,
    sent: &str,
    folder: &str,
    beside: &str,
    known: Option<String>,
) -> String {
    format!(
        r#"p={path}; t={sent}; d={folder}; n={beside}; k={known}; H=
same() {{ [ -z "$k" ] || {{ set -- $(cksum <"$p" 2>/dev/null); [ "$1 $2" = "$k" ]; }}; }}
traits() {{ set -- $(ls -ldn "$1" 2>/dev/null); echo "${{1%[@.]}} $3 $4"; }}
alone() {{
  [ ! -L "$p" ] && [ -w "$p" ] || return 1
  set -- $(ls -ldn "$p" 2>/dev/null)
  case "$1" in *+) return 1;; esac
  [ "$2" = 1 ]
}}
why() {{ printf %s "$e" | tr '
' ' '; }}
if [ -d "$p" ]; then say dir
elif [ -e "$p" ] && [ ! -f "$p" ]; then say special
elif ! same; then say changed
elif [ ! -e "$p" ] && [ ! -L "$p" ]; then
  if e=$( {{ mkdir -p "$d" && cat <"$t" >"$n" && mv -f "$n" "$p"; }} 2>&1 ); then say ok
  else rm -f "$n" 2>/dev/null; say failed "$(why)"; fi
elif alone && cp -p "$p" "$n" 2>/dev/null && [ "$(traits "$p")" = "$(traits "$n")" ] && cat <"$t" 2>/dev/null >"$n"; then
  if ! same; then rm -f "$n"; say changed
  elif mv -f "$n" "$p" 2>/dev/null; then say ok
  else rm -f "$n"; H=1; fi
else rm -f "$n" 2>/dev/null; H=1; fi
if [ -n "$H" ]; then
  o="$t.old"
  if [ -e "$p" ] && ! e=$( {{ (umask 077; cat <"$p" >"$o"); }} 2>&1 ); then rm -f "$o" 2>/dev/null; say failed "$(why)"
  elif ! same; then rm -f "$o"; say changed
  elif e=$( {{ cat <"$t" >"$p"; }} 2>&1 ); then rm -f "$o"; say inplace
  elif [ ! -e "$o" ]; then say failed "$(why)"
  elif [ "$(cksum <"$p" 2>/dev/null)" = "$(cksum <"$o")" ] || cat <"$o" 2>/dev/null >"$p"; then rm -f "$o"; say failed "$(why)"
  else say lost "$(why)"; fi
fi
rm -f "$t" 2>/dev/null
find {STATE_DIR} -name 'up-*' ! -name '*.old' -mmin +60 -exec rm -f '{{}}' + 2>/dev/null"#,
        path = quote(path),
        sent = quote(sent),
        folder = quote(folder),
        beside = quote(beside),
        known = quote(&known.unwrap_or_default()),
    )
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
    fn a_checksum_is_the_one_cksum_prints() {
        assert_eq!(checksum(b""), "4294967295 0");
        assert_eq!(checksum(b"123456789"), "930766865 9");
        assert_eq!(checksum(&[b'a'; 300]), "1664553091 300");
    }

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

        /// A file that is written takes the place of the old one at once and keeps its mode; where that cannot be done
        /// it is written in place, and one that changed since it was read is left alone.
        #[test]
        fn a_file_is_replaced_as_a_whole_or_in_place() {
            use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
            for shell in shells() {
                let dir = tempfile::tempdir().unwrap();
                let at = |name: &str| dir.path().join("w").join(name);
                std::fs::create_dir_all(at("closed")).unwrap();
                std::fs::create_dir(dir.path().join(".ish")).unwrap();
                let write = |name: &str, known: Option<&[u8]>| {
                    // `command` makes `/tmp` the folder of this test.
                    let path = format!("/tmp/w/{name}");
                    let folder = path.rsplit_once('/').unwrap().0;
                    std::fs::write(dir.path().join(".ish/up-1"), "new\n").unwrap();
                    let beside = format!("{folder}/.ish-1");
                    let text = put(
                        &path,
                        "/tmp/.ish/up-1",
                        folder,
                        &beside,
                        known.map(checksum),
                    );
                    let output = said(&shell, &ask("7", &text), dir.path(), Started::Plain);
                    let left = at(name).with_file_name(".ish-1");
                    assert!(!left.exists(), "{name}");
                    lines_of("7", &output)
                };
                let held = |name: &str| std::fs::read_to_string(at(name)).unwrap();
                let mode = |name: &str, mode: u32| {
                    let mode = std::fs::Permissions::from_mode(mode);
                    std::fs::set_permissions(at(name), mode).unwrap();
                };

                assert_eq!(write("a/b c/it's", None), ["ok"], "{shell:?}");
                assert_eq!(held("a/b c/it's"), "new\n");

                std::fs::write(at("tool"), "old").unwrap();
                mode("tool", 0o750);
                let before = std::fs::metadata(at("tool")).unwrap();
                assert_eq!(write("tool", Some(b"old")), ["ok"]);
                let after = std::fs::metadata(at("tool")).unwrap();
                assert_eq!((before.mode(), before.uid()), (after.mode(), after.uid()));
                assert_ne!(before.ino(), after.ino());
                assert_eq!(held("tool"), "new\n");

                std::fs::write(at("tool"), "another").unwrap();
                assert_eq!(write("tool", Some(b"old")), ["changed"]);
                assert_eq!(held("tool"), "another");
                assert_eq!(write("gone", Some(b"old")), ["changed"]);
                assert!(!at("gone").exists());

                std::fs::write(at("target"), "old").unwrap();
                symlink("target", at("link")).unwrap();
                assert_eq!(write("link", Some(b"old")), ["inplace"]);
                assert!(at("link").is_symlink());
                assert_eq!(held("target"), "new\n");

                std::fs::write(at("one"), "old").unwrap();
                std::fs::hard_link(at("one"), at("two")).unwrap();
                assert_eq!(write("one", None), ["inplace"]);
                assert_eq!(held("two"), "new\n");

                assert_eq!(write("closed", None), ["dir"]);
                std::fs::write(at("closed/f"), "old").unwrap();
                mode("closed", 0o555);
                let inside = write("closed/f", None);
                mode("closed", 0o755);
                // The superuser writes everywhere.
                if after.uid() != 0 {
                    assert_eq!(inside, ["inplace"]);
                    mode("tool", 0o444);
                    let refused = write("tool", None);
                    assert!(refused[0].starts_with("failed "), "{refused:?}");
                    assert_eq!(held("tool"), "another");
                }
                assert_eq!(
                    std::fs::read_dir(dir.path().join(".ish")).unwrap().count(),
                    0
                );
            }
        }

        /// A container without calls ends itself, but not while a file is moved.
        #[test]
        fn a_container_waits_for_a_file_that_is_moved() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join(".ish")).unwrap();
            let start = |text: &str| {
                let mut started = command(&["sh"], text, dir.path(), Started::Plain);
                started.stdout(Stdio::null()).stderr(Stdio::null());
                started.spawn().unwrap()
            };
            let mark = dir.path().join(".ish/1.busy");
            let mut waits = start(&wait(1));
            // The start clears what an earlier one left.
            std::thread::sleep(Duration::from_millis(500));
            let mut moves = start(&format!("{}sleep 4", busy("1")));
            std::thread::sleep(Duration::from_secs(3));
            assert!(mark.exists());
            assert!(waits.try_wait().unwrap().is_none(), "it stopped too early");
            moves.wait().unwrap();
            assert!(!mark.exists());
            let begun = Instant::now();
            while waits.try_wait().unwrap().is_none() {
                assert!(begun.elapsed() < Duration::from_secs(20), "it goes on");
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        /// A `sleep` that takes whole seconds only makes the end of a command no slower than its limit.
        #[test]
        fn a_command_ends_in_time_where_sleep_takes_whole_seconds() {
            let dir = tempfile::tempdir().unwrap();
            let programs = dir.path().join("programs");
            std::fs::create_dir(&programs).unwrap();
            let own = programs.join("sleep");
            let text = "#!/bin/sh\ncase \"$1\" in *.*) exit 1;; esac\nexec /bin/sleep \"$1\"\n";
            std::fs::write(&own, text).unwrap();
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            std::fs::set_permissions(&own, mode).unwrap();
            let mut path = programs.into_os_string();
            path.push(":");
            path.push(std::env::var_os("PATH").unwrap());
            let ready = dir.path().join("ready");
            let deaf = "trap '' TERM; echo $$ >/tmp/ready; while :; do /bin/sleep 1; done";
            let mut call = command(
                &["sh"],
                &bash("7", "f7", deaf, "/"),
                dir.path(),
                Started::Plain,
            )
            .env("PATH", &path)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
            let begun = Instant::now();
            while std::fs::read_to_string(&ready)
                .unwrap_or_default()
                .is_empty()
            {
                assert!(
                    begun.elapsed() < Duration::from_secs(20),
                    "it did not start"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            let begun = Instant::now();
            let done = command(&["sh"], &end("7", "f7"), dir.path(), Started::Plain)
                .env("PATH", &path)
                .output()
                .unwrap();
            let took = begun.elapsed();
            assert_eq!(
                lines_of("7", &String::from_utf8(done.stdout).unwrap()),
                ["left"]
            );
            assert!(took < Duration::from_secs(10), "{took:?}");
            call.wait().unwrap();
        }
    }
}
