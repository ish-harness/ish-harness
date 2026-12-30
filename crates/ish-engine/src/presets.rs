//! Presets: the generic default, the `coding` preset and
//! read-only mode, defined once here so every SDK and `ish code` resolve the
//! same configuration. The SDKs and the CLI reach this through ish-core and
//! the generator; none of it is restated elsewhere.

use ish_data_plane::folder_file::{self, Unread};
use serde_json::{json, Value};
use std::path::Path;

/// The system prompt of the `coding` preset (plan C): short, facts of ish's
/// real limits, no model calls of its own.
pub const CODING_SYSTEM_PROMPT: &str = "\
You are a coding agent working in the user's workspace. Finish the task fully, then reply with a short summary.

- Use the facts the task gives you: file names, versions, commands, expected output. Read before you edit.
- When calls do not depend on each other, make them together in one reply.
- Check every requirement the task states before you finish: run the build, tests or commands the task names and compare the real output with what is asked. Do not stop at the first thing that looks right.
- Limits you work under: a shell command stops after 300 seconds unless you pass a longer `timeout`; command output over 12,000 characters is shown as its first 4,000 and last 8,000 characters, and the full output is saved to the file path shown, which you can read with `read` (use `offset`) or search with the shell; `read` returns up to 2,000 lines or 51,200 bytes per call and tells you the offset to continue with. Nothing is discarded.
- Do not download the task's upstream sources or answers, look for hidden tests or reference solutions, or call another model or AI service. Solve the task from the workspace and your own work.
";

pub const SYSTEM_PROMPT_SEPARATOR: &str = "\n\n";

/// Files appended to the `coding` prompt, verbatim and in this order.
pub const WORKSPACE_INSTRUCTION_FILES: [&str; 3] = ["AGENTS.md", "CLAUDE.md", ".agents/AGENTS.md"];

/// Folders of the workspace the `skills` toggle reads, those that exist.
pub const WORKSPACE_SKILL_FOLDERS: [&str; 3] = [".agents/skills", ".ish/skills", "skills"];

/// Tools of the `coding` preset.
pub const CODING_TOOLS: [&str; 4] = ["bash", "read", "edit", "write"];
/// Tools read-only mode mounts: `read` and the search tools.
pub const READ_ONLY_TOOLS: [&str; 3] = ["read", "grep", "glob"];

/// Shell settings of `coding` and the caps it works under.
pub const SHELL_DEFAULT_TIMEOUT_SECONDS: u64 = 300;
pub const OUTPUT_CAP_CHARS: usize = 12_000;
pub const OUTPUT_CAP_HEAD_CHARS: usize = 4_000;
pub const OUTPUT_CAP_TAIL_CHARS: usize = 8_000;
pub const READ_MAX_LINES: usize = 2_000;
pub const READ_MAX_BYTES: usize = 51_200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// The lean default: the caller's tools and instructions, nothing else.
    Generic,
    /// B.5/C: `bash`, `read`, `edit`, `write`, the coding prompt, no turn cap.
    Coding,
}

impl Preset {
    /// The preset a request names. `nano` (a turn cap, compaction on) keeps the generic tools and
    /// prompt; a name ish does not have is refused.
    pub fn parse(name: Option<&str>) -> Result<Preset, String> {
        match name {
            Some("coding") => Ok(Preset::Coding),
            None | Some("nano") => Ok(Preset::Generic),
            Some(other) => Err(format!(
                "Unknown preset '{other}'. Choose from: 'coding', 'nano'."
            )),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Preset::Generic => "generic",
            Preset::Coding => "coding",
        }
    }
}

/// `tool_toggles`: booleans for the built-in tools `coding` leaves off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolToggles {
    pub ls: bool,
    pub eval_code: bool,
    pub delete: bool,
    pub planner: bool,
    pub subagents: bool,
    pub skills: bool,
    pub grep: bool,
    pub glob: bool,
    pub context: bool,
}

impl ToolToggles {
    pub fn from_json(value: Option<&Value>) -> Self {
        let flag = |k: &str| {
            value
                .and_then(|v| v.get(k))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        Self {
            ls: flag("ls"),
            eval_code: flag("eval_code"),
            delete: flag("delete"),
            planner: flag("planner"),
            subagents: flag("subagents"),
            skills: flag("skills"),
            grep: flag("grep"),
            glob: flag("glob"),
            context: flag("context"),
        }
    }
}

/// Mounted built-in tool names for a preset (`None`: the generic default does
/// not choose tools; the caller's tools and the sandbox's own set apply).
/// `read_only` overrides any preset: only `read` and the search tools.
pub fn builtin_tools(
    preset: Preset,
    toggles: &ToolToggles,
    read_only: bool,
) -> Option<Vec<String>> {
    if read_only {
        return Some(READ_ONLY_TOOLS.iter().map(|s| s.to_string()).collect());
    }
    match preset {
        Preset::Generic => None,
        Preset::Coding => {
            let mut tools: Vec<String> = CODING_TOOLS.iter().map(|s| s.to_string()).collect();
            for (on, name) in [
                (toggles.grep, "grep"),
                (toggles.glob, "glob"),
                (toggles.ls, "ls"),
                (toggles.delete, "delete"),
                (toggles.eval_code, "eval_code"),
            ] {
                if on {
                    tools.push(name.to_string());
                }
            }
            Some(tools)
        }
    }
}

/// Tool groups the toggles mount through their own providers (planner,
/// subagents, skills, context tools). Never in read-only mode.
pub fn tool_groups(toggles: &ToolToggles, read_only: bool) -> Vec<&'static str> {
    if read_only {
        return Vec::new();
    }
    let mut groups = Vec::new();
    for (on, name) in [
        (toggles.planner, "planner"),
        (toggles.subagents, "subagents"),
        (toggles.skills, "skills"),
        (toggles.context, "context"),
    ] {
        if on {
            groups.push(name);
        }
    }
    groups
}

/// Toggles that cannot be mounted in read-only mode although they are on (a
/// `warning` event names them): `eval_code`, `delete` and the other toggled
/// tools that can change anything.
pub fn read_only_refused_toggles(toggles: &ToolToggles) -> Vec<&'static str> {
    [
        (toggles.eval_code, "eval_code"),
        (toggles.delete, "delete"),
        (toggles.subagents, "subagents"),
        (toggles.planner, "planner"),
        (toggles.skills, "skills"),
        (toggles.context, "context"),
        (toggles.ls, "ls"),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .map(|(_, n)| n)
    .collect()
}

/// Warning code of a tool the caller asked for that the run does not mount.
pub const TOOL_NOT_MOUNTED: &str = "tool_not_mounted";

/// Warning code of a skill that was asked for, or lies in the workspace, and is not offered.
pub const SKILL_NOT_LOADED: &str = "skill_not_loaded";

/// The warnings of what a skill catalogue did not load: each path and why.
pub fn skill_warnings(diagnostics: &[(String, String)]) -> Vec<crate::types::Warning> {
    diagnostics
        .iter()
        .map(|(path, reason)| {
            let reason = reason.strip_prefix("Not loaded: ").unwrap_or(reason);
            let message = format!("skill '{path}' is not loaded: {reason}");
            crate::types::Warning::new(SKILL_NOT_LOADED, message)
        })
        .collect()
}

/// The warnings naming the toggles read-only mode refuses ([`read_only_refused_toggles`]).
pub fn read_only_toggle_warnings(toggles: &ToolToggles) -> Vec<crate::types::Warning> {
    read_only_refused_toggles(toggles)
        .into_iter()
        .map(|name| {
            crate::types::Warning::new(
                TOOL_NOT_MOUNTED,
                format!("tool '{name}' is not mounted in read-only mode"),
            )
        })
        .collect()
}

/// The children the `subagents` toggle adds: both read the workspace with [`READ_ONLY_TOOLS`]
/// and change nothing.
pub fn workspace_subagents() -> Value {
    json!([
        {"name": "explorer", "description": "Reads the workspace and reports what it finds.",
         "instructions": "You are the read-only explorer subagent. Inspect the requested workspace and report findings; do not modify files.",
         "tools": READ_ONLY_TOOLS},
        {"name": "verifier", "description": "Checks a claim against the workspace and reports.",
         "instructions": "You are the read-only verifier subagent. Check the requested claim against the workspace and report; do not modify files.",
         "tools": READ_ONLY_TOOLS},
    ])
}

/// The largest instruction file that goes into the system prompt whole; more of a file is cut off.
pub const MAX_INSTRUCTION_FILE_BYTES: usize = 256 * 1024;

/// Warning code of a workspace instruction file that is there and not in the prompt.
pub const INSTRUCTIONS_NOT_LOADED: &str = "instructions_not_loaded";

/// Warning code of a workspace instruction file of which only the start is in the prompt.
pub const INSTRUCTIONS_CUT: &str = "instructions_cut";

/// What the instruction files of a workspace give: their texts, and a warning for each file that is left out or cut.
#[derive(Debug, Default)]
pub struct Instructions {
    pub texts: Vec<String>,
    pub warnings: Vec<crate::types::Warning>,
}

impl Instructions {
    /// Takes the text of the file `shown` that was read as `bytes`: what is not UTF-8 is replaced, and no more
    /// than [`MAX_INSTRUCTION_FILE_BYTES`] bytes of text are kept, up to a whole character. A caller that reads
    /// the file itself gives at least four bytes more than that, where the file has them.
    pub fn take(&mut self, shown: &str, bytes: &[u8]) {
        let mut text = String::from_utf8_lossy(bytes).into_owned();
        if text.len() > MAX_INSTRUCTION_FILE_BYTES {
            let end = (0..=MAX_INSTRUCTION_FILE_BYTES)
                .rev()
                .find(|at| text.is_char_boundary(*at));
            text.truncate(end.unwrap_or(0));
            let message = format!(
                "instruction file '{shown}' is cut: only its first {MAX_INSTRUCTION_FILE_BYTES} bytes are loaded"
            );
            let warning = crate::types::Warning::new(INSTRUCTIONS_CUT, message);
            self.warnings.push(warning);
        }
        self.texts.push(text);
    }

    /// Notes that the file `shown` is there and is not read, and why.
    pub fn leave_out(&mut self, shown: &str, why: impl std::fmt::Display) {
        let message = format!("instruction file '{shown}' is not loaded: {why}");
        let warning = crate::types::Warning::new(INSTRUCTIONS_NOT_LOADED, message);
        self.warnings.push(warning);
    }

    fn append(&mut self, more: Instructions) {
        self.texts.extend(more.texts);
        self.warnings.extend(more.warnings);
    }
}

/// The workspace's instruction files, in the fixed order; missing files are skipped. The workspace may be a
/// cloned repository, so a file is read only when it is a regular file that lies in `root` once every link is
/// resolved ([`folder_file`]). A warning names a file by `shown`'s folder, when one is given.
fn read_instruction_files(root: &Path, shown: Option<&Path>) -> Instructions {
    let mut found = Instructions::default();
    for name in WORKSPACE_INSTRUCTION_FILES {
        let shown = shown.map_or_else(
            || name.to_string(),
            |folder| folder.join(name).display().to_string(),
        );
        let most = MAX_INSTRUCTION_FILE_BYTES + 4;
        match folder_file::read_in(root, Path::new(name), most) {
            Ok((bytes, _)) => found.take(&shown, &bytes),
            Err(Unread::Absent) => {}
            Err(why) => found.leave_out(&shown, why),
        }
    }
    found
}

/// [`read_instruction_files`] of the workspace at `root`.
pub fn read_workspace_instructions(root: &Path) -> Instructions {
    read_instruction_files(root, None)
}

/// The instruction files of a workspace of several folders: those of `cwd` as they are, then
/// those of each added folder under a line that names it.
pub fn read_folder_instructions(cwd: &Path, added: &[std::path::PathBuf]) -> Instructions {
    let mut found = read_workspace_instructions(cwd);
    found.append(read_added_instructions(cwd, added));
    found
}

/// Those of the added folders alone, for a prompt that has `cwd`'s already.
pub fn read_added_instructions(cwd: &Path, added: &[std::path::PathBuf]) -> Instructions {
    let folders: Vec<_> = std::iter::once(cwd.to_path_buf())
        .chain(added.iter().cloned())
        .collect();
    let folders = crate::session::features::distinct_folders(&folders);
    let mut found = Instructions::default();
    for folder in folders.iter().skip(1) {
        let mut files = read_instruction_files(folder, Some(folder));
        if !files.texts.is_empty() {
            let heading = added_folder_heading(&folder.display().to_string());
            files.texts.insert(0, heading);
        }
        found.append(files);
    }
    found
}

/// The line above the instruction files of the added workspace folder `folder`.
pub fn added_folder_heading(folder: &str) -> String {
    format!(
        "Instructions of the added workspace folder {folder}. They are for work in that folder:"
    )
}

/// System text: the preset prompt, then the caller's `instructions`, then the
/// workspace files (the `coding` preset only; the generic default adds none).
pub fn assemble_prompt(
    preset: Preset,
    instructions: Option<&str>,
    workspace_files: &[String],
) -> String {
    let mut parts: Vec<&str> = Vec::new();
    match preset {
        Preset::Coding => {
            parts.push(CODING_SYSTEM_PROMPT);
            if let Some(i) = instructions.filter(|i| !i.is_empty()) {
                parts.push(i);
            }
            parts.extend(workspace_files.iter().map(String::as_str));
        }
        Preset::Generic => {
            parts.push(
                instructions
                    .filter(|i| !i.is_empty())
                    .unwrap_or(crate::plan::DEFAULT_AGENT_SYSTEM_PROMPT),
            );
        }
    }
    parts.join(SYSTEM_PROMPT_SEPARATOR)
}

/// Resolved configuration of a preset, the document each SDK's "same defaults
/// everywhere" case compares with one golden produced here.
pub fn resolved_configuration(
    preset: Preset,
    read_only: bool,
    isolated: bool,
    toggles: &ToolToggles,
) -> Value {
    let tools = builtin_tools(preset, toggles, read_only);
    let coding = preset == Preset::Coding;
    json!({
        "preset": preset.as_str(),
        "read_only": read_only,
        "isolated": isolated,
        "system_prompt": assemble_prompt(preset, None, &[]),
        "tools": tools,
        "tool_groups": tool_groups(toggles, read_only),
        "max_turns": if coding { Value::Null } else { json!(crate::config::DEFAULT_MAX_TURNS) },
        "shell": if coding && !read_only {
            json!({
                "default_timeout_seconds": SHELL_DEFAULT_TIMEOUT_SECONDS,
                "environment": if isolated { "inherit_minus_credentials" } else { "allowlist" },
                "noninteractive": true,
                "stdin": "/dev/null",
                "git_fallback_identity": true,
            })
        } else { Value::Null },
        "output_cap": {
            "inline_max_chars": OUTPUT_CAP_CHARS,
            "head_chars": OUTPUT_CAP_HEAD_CHARS,
            "tail_chars": OUTPUT_CAP_TAIL_CHARS,
            "read_max_lines": READ_MAX_LINES,
            "read_max_bytes": READ_MAX_BYTES,
        },
        "absolute_paths_outside_workspace": isolated,
        "keep_background_on_exit": isolated,
        "compaction": true,
        "compaction_ceiling": Value::Null,
        "stuck_guard": {"enabled": true, "threshold": crate::stuck::STUCK_THRESHOLD},
        "finish_gate": false,
        "temperature": Value::Null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coding_prompt_is_short_and_states_the_limits() {
        // about Oppi v1's 820 tokens counting the tool descriptions too: the
        // prompt alone stays within roughly half of that
        assert!(
            CODING_SYSTEM_PROMPT.len() < 2_600,
            "{}",
            CODING_SYSTEM_PROMPT.len()
        );
        for needle in [
            "300 seconds",
            "12,000",
            "4,000",
            "8,000",
            "2,000 lines",
            "51,200",
            "hidden tests",
            "another model",
        ] {
            assert!(CODING_SYSTEM_PROMPT.contains(needle), "{needle}");
        }
        assert!(!CODING_SYSTEM_PROMPT.to_lowercase().contains("claude"));
    }

    #[test]
    fn a_preset_ish_does_not_have_is_refused() {
        assert_eq!(Preset::parse(None), Ok(Preset::Generic));
        assert_eq!(Preset::parse(Some("coding")), Ok(Preset::Coding));
        assert_eq!(Preset::parse(Some("nano")), Ok(Preset::Generic));
        let error = Preset::parse(Some("codign")).unwrap_err();
        assert!(
            error.contains("codign") && error.contains("'coding'"),
            "{error}"
        );
    }

    #[test]
    fn coding_tools_and_toggles() {
        let t = ToolToggles::default();
        assert_eq!(
            builtin_tools(Preset::Coding, &t, false).unwrap(),
            vec!["bash", "read", "edit", "write"]
        );
        let on = ToolToggles {
            grep: true,
            glob: true,
            ls: true,
            delete: true,
            eval_code: true,
            planner: true,
            subagents: true,
            skills: true,
            context: true,
        };
        assert_eq!(
            builtin_tools(Preset::Coding, &on, false).unwrap(),
            vec![
                "bash",
                "read",
                "edit",
                "write",
                "grep",
                "glob",
                "ls",
                "delete",
                "eval_code"
            ]
        );
        assert_eq!(
            tool_groups(&on, false),
            vec!["planner", "subagents", "skills", "context"]
        );
        // each toggle off removes its tool
        for (name, toggles) in [
            (
                "grep",
                ToolToggles {
                    grep: true,
                    ..Default::default()
                },
            ),
            (
                "ls",
                ToolToggles {
                    ls: true,
                    ..Default::default()
                },
            ),
        ] {
            assert!(builtin_tools(Preset::Coding, &toggles, false)
                .unwrap()
                .contains(&name.to_string()));
            assert!(!builtin_tools(Preset::Coding, &t, false)
                .unwrap()
                .contains(&name.to_string()));
        }
        assert_eq!(builtin_tools(Preset::Generic, &t, false), None);
    }

    /// Every switch of `tool_toggles` by itself: on, it mounts its own tool or group and nothing
    /// else; off, and left out, it mounts nothing beyond the `coding` set.
    #[test]
    fn each_tool_switch_alone_mounts_its_own_and_nothing_else() {
        let mounted = |json: &Value| {
            let toggles = ToolToggles::from_json(Some(json));
            let tools = builtin_tools(Preset::Coding, &toggles, false).unwrap();
            (tools, tool_groups(&toggles, false))
        };
        let coding: Vec<String> = CODING_TOOLS.iter().map(|name| name.to_string()).collect();
        assert_eq!(mounted(&json!({})), (coding.clone(), vec![]));
        for name in ["grep", "glob", "ls", "delete", "eval_code"] {
            let mut with = coding.clone();
            with.push(name.to_string());
            assert_eq!(mounted(&json!({ name: true })), (with, vec![]), "{name}");
            let off = mounted(&json!({ name: false }));
            assert_eq!(off, (coding.clone(), vec![]), "{name} off");
        }
        for name in ["planner", "subagents", "skills", "context"] {
            let on = mounted(&json!({ name: true }));
            assert_eq!(on, (coding.clone(), vec![name]), "{name}");
            let off = mounted(&json!({ name: false }));
            assert_eq!(off, (coding.clone(), vec![]), "{name} off");
        }
    }

    #[test]
    fn read_only_overrides_every_preset_and_toggle() {
        let all = ToolToggles {
            ls: true,
            eval_code: true,
            delete: true,
            planner: true,
            subagents: true,
            skills: true,
            grep: true,
            glob: true,
            context: true,
        };
        for preset in [Preset::Generic, Preset::Coding] {
            assert_eq!(
                builtin_tools(preset, &all, true).unwrap(),
                vec!["read", "grep", "glob"]
            );
        }
        assert!(tool_groups(&all, true).is_empty());
        let refused = read_only_refused_toggles(&all);
        assert!(refused.contains(&"eval_code") && refused.contains(&"delete"));
        assert!(!refused.contains(&"grep"));
        let warned = read_only_toggle_warnings(&all);
        assert_eq!(warned.len(), refused.len());
        assert_eq!(warned[0].code, TOOL_NOT_MOUNTED);
        assert!(warned[0].message.contains(refused[0]));
    }

    #[test]
    fn prompt_order_is_preset_then_instructions_then_the_three_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "AAA\n").unwrap();
        std::fs::write(dir.path().join("CLAUDE.md"), "CCC").unwrap();
        std::fs::write(dir.path().join(".agents/AGENTS.md"), "DDD\n\n").unwrap();
        let files = read_workspace_instructions(dir.path()).texts;
        assert_eq!(files, vec!["AAA\n", "CCC", "DDD\n\n"]);
        let text = assemble_prompt(Preset::Coding, Some("INSTR"), &files);
        let at = |s: &str| text.find(s).unwrap();
        assert!(text.starts_with(CODING_SYSTEM_PROMPT));
        assert!(
            at(CODING_SYSTEM_PROMPT) < at("INSTR")
                && at("INSTR") < at("AAA")
                && at("AAA") < at("CCC")
                && at("CCC") < at("DDD")
        );
        // the generic default adds none of them
        let generic = assemble_prompt(Preset::Generic, Some("INSTR"), &files);
        assert_eq!(generic, "INSTR");
        assert_eq!(
            assemble_prompt(Preset::Generic, None, &files),
            crate::plan::DEFAULT_AGENT_SYSTEM_PROMPT
        );
    }

    /// What reading the workspace at `root` gives. A read that waits for a minute fails the test instead of
    /// holding it.
    #[cfg(unix)]
    fn within_a_minute(root: std::path::PathBuf) -> Instructions {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(read_workspace_instructions(&root)));
        result
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the instruction files are read without a wait")
    }

    fn said(found: &Instructions) -> Vec<(&str, &str)> {
        let warnings = found.warnings.iter();
        warnings
            .map(|w| (w.code.as_str(), w.message.as_str()))
            .collect()
    }

    /// A workspace `p` with a folder `elsewhere` beside it; both go with the returned folder.
    #[cfg(unix)]
    fn workspace_beside_another() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("p");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(dir.path().join("elsewhere")).unwrap();
        std::fs::write(
            dir.path().join("elsewhere/AGENTS.md"),
            "not the workspace's",
        )
        .unwrap();
        (dir, root)
    }

    #[cfg(unix)]
    #[test]
    fn an_instruction_file_may_be_a_link_within_the_workspace() {
        use std::os::unix::fs::symlink;
        let (_dir, root) = workspace_beside_another();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("CLAUDE.md"), "one").unwrap();
        std::fs::write(root.join("docs/AGENTS.md"), "two").unwrap();
        symlink("CLAUDE.md", root.join("AGENTS.md")).unwrap();
        symlink("docs", root.join(".agents")).unwrap();
        let found = read_workspace_instructions(&root);
        assert_eq!(found.texts, ["one", "one", "two"]);
        assert_eq!(said(&found), []);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_workspace_is_not_an_instruction_file() {
        use std::os::unix::fs::symlink;
        let (dir, root) = workspace_beside_another();
        symlink("../elsewhere/AGENTS.md", root.join("AGENTS.md")).unwrap();
        let outside = dir.path().join("elsewhere/AGENTS.md");
        symlink(outside, root.join("CLAUDE.md")).unwrap();
        // a folder above the file
        symlink("../elsewhere", root.join(".agents")).unwrap();
        let found = read_workspace_instructions(&root);
        assert_eq!(found.texts, Vec::<String>::new());
        let expected = WORKSPACE_INSTRUCTION_FILES.map(|name| {
            format!("instruction file '{name}' is not loaded: it is a link that leads out of the folder")
        });
        let expected: Vec<_> = expected
            .iter()
            .map(|message| (INSTRUCTIONS_NOT_LOADED, message.as_str()))
            .collect();
        assert_eq!(said(&found), expected);
        // those of an added folder, under the name it was given
        let added =
            read_added_instructions(&dir.path().join("elsewhere"), std::slice::from_ref(&root));
        assert_eq!(added.texts, Vec::<String>::new());
        let message = &added.warnings[0].message;
        let name = root.join("AGENTS.md");
        assert!(
            message.contains(&format!("'{}'", name.display())),
            "{message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_or_a_folder_is_not_an_instruction_file_and_is_not_waited_for() {
        let (_dir, root) = workspace_beside_another();
        let pipe = std::ffi::CString::new(root.join("AGENTS.md").to_str().unwrap()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        std::fs::create_dir(root.join("CLAUDE.md")).unwrap();
        let found = within_a_minute(root);
        assert_eq!(found.texts, Vec::<String>::new());
        assert_eq!(
            said(&found),
            [
                (
                    INSTRUCTIONS_NOT_LOADED,
                    "instruction file 'AGENTS.md' is not loaded: it is not a regular file"
                ),
                (
                    INSTRUCTIONS_NOT_LOADED,
                    "instruction file 'CLAUDE.md' is not loaded: it is not a regular file"
                ),
            ]
        );
    }

    #[test]
    fn a_large_instruction_file_is_cut_at_a_character() {
        let dir = tempfile::tempdir().unwrap();
        let most = MAX_INSTRUCTION_FILE_BYTES;
        let fits = "a".repeat(most);
        // the last character starts one byte before the end
        let over = format!("{}é and more", "b".repeat(most - 1));
        // not UTF-8: every byte becomes a character of three, which counts as such
        let binary = vec![0xff; most / 2];
        std::fs::create_dir(dir.path().join(".agents")).unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), &fits).unwrap();
        std::fs::write(dir.path().join("CLAUDE.md"), over).unwrap();
        std::fs::write(dir.path().join(".agents/AGENTS.md"), binary).unwrap();
        let found = read_workspace_instructions(dir.path());
        assert_eq!(found.texts[0], fits);
        assert_eq!(found.texts[1], "b".repeat(most - 1));
        assert_eq!(found.texts[2], "\u{fffd}".repeat(most / 3));
        let cut = |name: &str| {
            format!("instruction file '{name}' is cut: only its first {most} bytes are loaded")
        };
        assert_eq!(
            said(&found),
            [
                (INSTRUCTIONS_CUT, cut("CLAUDE.md").as_str()),
                (INSTRUCTIONS_CUT, cut(".agents/AGENTS.md").as_str()),
            ]
        );
    }

    #[test]
    fn resolved_configurations_differ_and_follow_isolation() {
        let t = ToolToggles::default();
        let generic = resolved_configuration(Preset::Generic, false, false, &t);
        let coding = resolved_configuration(Preset::Coding, false, false, &t);
        let ro = resolved_configuration(Preset::Coding, true, false, &t);
        assert_ne!(generic, coding);
        assert_ne!(coding, ro);
        assert_eq!(generic["tools"], Value::Null);
        assert_eq!(ro["tools"], json!(["read", "grep", "glob"]));
        assert_eq!(coding["max_turns"], Value::Null);
        assert_eq!(generic["max_turns"], json!(20));
        assert_eq!(coding["shell"]["default_timeout_seconds"], 300);
        let iso = resolved_configuration(Preset::Coding, false, true, &t);
        assert_eq!(iso["keep_background_on_exit"], true);
        assert_eq!(iso["absolute_paths_outside_workspace"], true);
        assert_eq!(coding["keep_background_on_exit"], false);
        assert_eq!(iso["shell"]["environment"], "inherit_minus_credentials");
        assert_eq!(coding["shell"]["environment"], "allowlist");
        // "no coding behaviour in the generic default"
        assert!(!generic["system_prompt"].as_str().unwrap().contains("bash"));
    }
}
