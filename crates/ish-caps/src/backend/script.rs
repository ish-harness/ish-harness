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
/// group, and on Linux also those that carry its mark in their environment, for a shell that gives a command neither
/// (`dash` refuses `set -m` without a terminal). `label PID` prints a command line.
const PROCESSES: &str = r#"members() {
  [ -n "$P" ] || return 0
  if [ -r /proc/self/stat ]; then
    for F in /proc/[0-9]*/stat; do
      { read -r L <"$F"; } 2>/dev/null || continue
      N=${F#/proc/}; N=${N%/stat}
      set -- ${L##*) }
      [ "$1" = Z ] && continue
      if [ "$3" = "$P" ] || [ "$4" = "$P" ]; then echo "$N"
      elif [ -e "/tmp/.ish/$I.loose" ]; then
        case "$(tr '\0' '\n' <"/proc/$N/environ" 2>/dev/null)" in *"ISH_SANDBOX_CALL=$I"*) echo "$N";; esac
      fi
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
    format!("/tmp/.ish-command-{id}")
}

/// Runs `command` in `cwd` as a session (or group) of its own, waits for its shell, and answers with its status, the
/// size of its output, the processes it left and the output when it is small.
pub(super) fn bash(id: &str, command: &str, cwd: &str) -> String {
    let (mark, output) = (mark(id), output_path(id));
    format!(
        r#"{PROCESSES}D={STATE_DIR}; I={id}; O={output}
C={command}
(umask 077; mkdir -p "$D" && : >"$O") 2>/dev/null || {{ echo "{mark} fail store"; echo "{mark} end"; exit 0; }}
cd {cwd} 2>/dev/null || {{ rm -f "$O"; echo "{mark} fail cwd"; echo "{mark} end"; exit 0; }}
S=$(command -v bash) || S=sh
if command -v setsid >/dev/null 2>&1; then
  setsid "$S" -c "$C" </dev/null >"$O" 2>&1 &
else
  set -m 2>/dev/null
  case $- in *m*) ;; *) : >"$D/$I.loose";; esac
  ISH_SANDBOX_CALL="$I" "$S" -c "$C" </dev/null >"$O" 2>&1 &
fi
P=$!
echo "$P" >"$D/$I.pid"
[ -e "$D/$I.stop" ] && kill -KILL "$P" 2>/dev/null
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

/// Ends every process of `bash` call `id`: first asked, after two seconds forced. Answers with what is left.
pub(super) fn end(id: &str) -> String {
    let mark = mark(id);
    format!(
        r#"{PROCESSES}D={STATE_DIR}; I={id}
(umask 077; mkdir -p "$D" && : >"$D/$I.stop") 2>/dev/null
P=$(cat "$D/$I.pid" 2>/dev/null)
M=$(members); K=0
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
        r#"{PROCESSES}echo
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
pub(super) fn capture(id: &str, body: &str) -> String {
    let (mark, store) = (mark(id), store(id));
    format!(
        r#"O={store}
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
}
