//! What happens to a tool call. The order is fixed:
//!
//! 1. the mode refuses a tool that is not read-only ([`refused_by_mode`]);
//! 2. a hook before the tool may block (the caller runs them between 1 and 3);
//! 3. a rejecting rule refuses;
//! 4. the app's own policy and a tool's `requires_approval` can only make it stricter;
//! 5. a command that wants out of the sandbox needs a session's rule that says so for each of its commands;
//! 6. allowing rules;
//! 7. the mode: `auto` runs, `ask` asks.
//!
//! Whatever the rules and the mode, a call that changes what git, ish, a hook or an MCP server runs is asked about each
//! time, and so is a removal of a folder that is too large to look through for such a file (`target`, `node_modules`):
//! the question says which of the two it is.
//!
//! A read-only call skips 5 to 7. Where nobody can be asked, what would be asked is refused: a call never waits for an
//! answer that cannot come.

use crate::session::rules::{
    allowed_by, offer, restricts, Call, Effect, Offer, Place, Rule, RuleSource, Subject, Target,
};
use ish_caps::command_rule::Match;
use ish_caps::workspace::Removal;
use ish_data_plane::events::{Mode, RefusedBy};

/// The word of the app's own policy handler about a call, or of the tool (`requires_approval` is [`Policy::Ask`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Nothing to say: this allows nothing by itself.
    Pass,
    Ask,
    Refuse(String),
}

#[derive(Clone, Copy, Debug)]
pub struct Situation<'a> {
    pub mode: Mode,
    /// Somebody can answer a question.
    pub interactive: bool,
    pub policy: &'a Policy,
    pub rules: &'a [Rule],
    pub place: Place<'a>,
}

/// Why a person is asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    /// The mode is `ask` and no rule covers the call.
    Mode,
    /// A rule asks each time.
    Rule(String),
    /// A rejecting rule may be about the call, which is not fully understood.
    PossibleReject(String),
    Policy,
    /// It would change what git, ish, a hook or an MCP server runs.
    RunsLater,
    /// It would remove a folder that is too large to look through, or that cannot be read.
    Unseen,
    /// The command wants to run without the sandbox.
    Unconfined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Once,
    Session,
    Project,
}

/// One option of a question.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub scope: Scope,
    pub allow: bool,
    /// It says what the answer covers and for how long.
    pub name: String,
    /// The rules the answer adds; none for [`Scope::Once`].
    pub rules: Vec<Rule>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    Mode,
    Rule(String),
    Policy,
    /// The path is one of ish's own files, which are in no workspace.
    Excluded,
    /// It would have to be asked, and nobody can answer.
    NobodyToAsk(Reason),
}

impl Refused {
    /// The word the events use.
    pub fn word(&self) -> RefusedBy {
        match self {
            Self::Mode => RefusedBy::Mode,
            Self::Rule(_) => RefusedBy::Rule,
            Self::Policy => RefusedBy::Policy,
            Self::Excluded => RefusedBy::Excluded,
            Self::NobodyToAsk(_) => RefusedBy::NotInteractive,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// `allowed_by`: the rules without which it would have been asked, or would have run confined.
    Run { allowed_by: Vec<String> },
    Ask {
        reason: Reason,
        answers: Vec<Answer>,
        /// A secret was found in the call: the request hides it and offers no rule.
        masked: bool,
    },
    /// The message is the call's result for the model.
    Refuse { by: Refused, message: String },
}

fn refuse(by: Refused, message: impl Into<String>) -> Decision {
    Decision::Refuse {
        by,
        message: message.into(),
    }
}

/// Step 1, before any hook runs.
pub fn refused_by_mode(mode: Mode, call: &Call) -> Option<Decision> {
    (mode.is_read_only() && !call.read_only()).then(|| {
        refuse(
            Refused::Mode,
            "Refused: the session is read-only, and this tool can change something.",
        )
    })
}

/// Steps 1 and 3 to 7.
pub fn decide(call: &Call, now: &Situation<'_>) -> Decision {
    if let Some(refused) = refused_by_mode(now.mode, call) {
        return refused;
    }
    let place = &now.place;
    if excluded(call, place) {
        return refuse(
            Refused::Excluded,
            "Refused: these are ish's own files; they are not part of the workspace.",
        );
    }
    let mut reason = None;
    let mut asks = |why: Reason| reason = reason.take().or(Some(why));
    for rule in now.rules.iter().filter(|r| r.effect == Effect::Reject) {
        match restricts(rule, call, place) {
            Match::Yes => {
                return refuse(
                    Refused::Rule(rule.id()),
                    format!("Refused by a rule: {}.", rule.describe()),
                )
            }
            Match::Unknown => asks(Reason::PossibleReject(rule.id())),
            Match::No => {}
        }
    }
    match now.policy {
        Policy::Refuse(message) => return refuse(Refused::Policy, message.clone()),
        Policy::Ask => asks(Reason::Policy),
        Policy::Pass => {}
    }
    for rule in now.rules.iter().filter(|r| r.effect == Effect::Ask) {
        if restricts(rule, call, place) != Match::No {
            asks(Reason::Rule(rule.id()));
        }
    }
    match place.touches(call) {
        Removal::Harmless => {}
        Removal::Unseen => asks(Reason::Unseen),
        Removal::RunsLater => asks(Reason::RunsLater),
    }
    if let Some(reason) = reason {
        return ask(call, now, reason, None);
    }
    if call.read_only() {
        return Decision::Run { allowed_by: vec![] };
    }
    let allowed = allowed_by(now.rules, call, place, call.unconfined);
    match allowed {
        Some(allowed_by) => Decision::Run { allowed_by },
        None if call.unconfined => {
            ask(call, now, Reason::Unconfined, offer(now.rules, call, place))
        }
        None if now.mode == Mode::Auto => Decision::Run { allowed_by: vec![] },
        None => ask(call, now, Reason::Mode, offer(now.rules, call, place)),
    }
}

/// Whether one of ish's own tools is given one of ish's own files.
fn excluded(call: &Call, place: &Place<'_>) -> bool {
    let folders = place.folders;
    if let Target::Remove(path) = &call.target {
        // A folder that holds them takes them along.
        return folders
            .removed(folders.cwd().path(), path)
            .is_ok_and(|paths| {
                paths.iter().any(|path| {
                    folders.excludes(path) || folders.excluded().any(|own| own.starts_with(path))
                })
            });
    }
    let named = match &call.target {
        Target::Change(path) | Target::Path(path) => path,
        Target::Command { cwd: Some(cwd), .. } => cwd,
        _ => return false,
    };
    folders
        .resolve(folders.cwd().path(), named)
        .is_ok_and(|path| folders.excludes(&path))
}

fn ask(call: &Call, now: &Situation<'_>, reason: Reason, offer: Option<Offer>) -> Decision {
    if !now.interactive {
        let why = match &reason {
            Reason::Mode => "no rule allows it",
            Reason::Rule(_) => "a rule wants a person to answer",
            Reason::PossibleReject(_) => "a rule that rejects may apply to it",
            Reason::Policy => "it needs an approval",
            Reason::RunsLater => "it changes what git, ish, a hook or an MCP server runs",
            Reason::Unseen => {
                "it removes a folder that is too large to look through or cannot be read"
            }
            Reason::Unconfined => "it wants to run outside the sandbox",
        };
        let message = format!("Refused: {why}, and nobody can be asked in this session.");
        return refuse(Refused::NobodyToAsk(reason), message);
    }
    let once = |allow: bool, name: &str| Answer {
        scope: Scope::Once,
        allow,
        name: name.into(),
        rules: Vec::new(),
    };
    let mut answers = vec![once(true, "Allow once")];
    if let Some(offer) = offer {
        answers.push(always(call, &offer, true, Scope::Session));
        // What runs outside the sandbox is allowed for the session at most, and the answer no is about this call.
        if call.unconfined {
            answers.push(once(false, "Reject once"));
        } else {
            answers.push(always(call, &offer, true, Scope::Project));
            answers.push(once(false, "Reject once"));
            answers.push(always(call, &offer, false, Scope::Session));
            answers.push(always(call, &offer, false, Scope::Project));
        }
    } else {
        answers.push(once(false, "Reject once"));
    }
    Decision::Ask {
        reason,
        answers,
        masked: call.secret,
    }
}

fn always(call: &Call, offer: &Offer, allow: bool, scope: Scope) -> Answer {
    let source = match scope {
        Scope::Project => RuleSource::Folder(offer.folder.clone()),
        _ => RuleSource::Session,
    };
    let unconfined = allow && call.unconfined;
    let subjects: Vec<Subject> = offer
        .subjects
        .iter()
        .cloned()
        .map(|subject| match (subject, &offer.at) {
            (Subject::Command(rule), Some(at)) if unconfined => Subject::Command(rule.held_to(at)),
            (subject, _) => subject,
        })
        .collect();
    let texts: Vec<String> = subjects.iter().map(Subject::describe).collect();
    let name = format!(
        "{} {}{}, for this {}",
        if allow {
            "Always allow"
        } else {
            "Always reject"
        },
        texts.join(", and "),
        if unconfined {
            ", outside the sandbox"
        } else {
            ""
        },
        if scope == Scope::Project {
            "project"
        } else {
            "session"
        },
    );
    Answer {
        scope,
        allow,
        name,
        rules: subjects
            .into_iter()
            .map(|subject| Rule {
                effect: if allow { Effect::Allow } else { Effect::Reject },
                subject,
                source: source.clone(),
                unconfined,
                stored_id: None,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::rules::{McpCall, ServerOrigin, ToolOwner};
    use ish_caps::workspace::FolderSet;
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};

    struct Work {
        _dir: tempfile::TempDir,
        root: PathBuf,
        folders: FolderSet,
        programs: Vec<PathBuf>,
    }

    /// `main` (working folder, with `check.sh`, a hook's program, and ish's own `data`) and `extra`, beside `outside`.
    fn work() -> Work {
        let dir = tempfile::tempdir().unwrap();
        let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
        for file in [
            "main/src/a.rs",
            "main/check.sh",
            "main/data/s.json",
            "extra/b",
            "outside/c",
        ] {
            std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            std::fs::write(root.join(file), "x").unwrap();
        }
        let mut folders = FolderSet::new(&root.join("main")).unwrap();
        folders.add(&root.join("extra")).unwrap();
        folders.exclude(&root.join("main/data"));
        Work {
            _dir: dir,
            programs: vec![root.join("main/check.sh")],
            root,
            folders,
        }
    }

    /// The parts of a situation a test changes.
    #[derive(Clone)]
    struct Now {
        mode: Mode,
        interactive: bool,
        policy: Policy,
        rules: Vec<Rule>,
    }

    fn now(mode: Mode, rules: &[Rule]) -> Now {
        Now {
            mode,
            interactive: true,
            policy: Policy::Pass,
            rules: rules.to_vec(),
        }
    }

    impl Work {
        fn place(&self) -> Place<'_> {
            Place {
                folders: &self.folders,
                shell: Path::new("/bin/bash"),
                programs: &self.programs,
                path: "/usr/bin:/bin",
            }
        }
        fn decide(&self, call: &Call, now: &Now) -> Decision {
            decide(
                call,
                &Situation {
                    mode: now.mode,
                    interactive: now.interactive,
                    policy: &now.policy,
                    rules: &now.rules,
                    place: self.place(),
                },
            )
        }
        fn project(&self) -> RuleSource {
            RuleSource::Project(self.root.join("main"))
        }
        fn kept(&self, folder: &str) -> RuleSource {
            RuleSource::Folder(self.root.join(folder))
        }
    }

    /// A link to a folder. On Windows a junction, which needs no privilege.
    fn link_folder(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            // `cmd` reads a `/` in a path as an option.
            let native = |path: &Path| path.components().collect::<std::path::PathBuf>();
            let made = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .args([native(link), native(target)])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
    }

    fn rule(value: Value, source: RuleSource) -> Rule {
        Rule::from_json(&value, source).unwrap_or_else(|e| panic!("{value}: {e}"))
    }
    fn prefix(words: &[&str], effect: &str, source: RuleSource) -> Rule {
        rule(
            json!({"kind": "command_prefix", "words": words, "effect": effect}),
            source,
        )
    }
    fn edits(path: &str, effect: &str, source: RuleSource) -> Rule {
        rule(
            json!({"kind": "edit", "path": path, "effect": effect}),
            source,
        )
    }
    fn own(tool: &str, arguments: Value) -> Call {
        Call::new(tool, &arguments, ToolOwner::Ish, false)
    }
    fn bash(command: &str) -> Call {
        own("bash", json!({"command": command}))
    }
    fn write(path: &str) -> Call {
        own("write", json!({"path": path, "content": "x"}))
    }
    fn delete(path: &str) -> Call {
        own("delete", json!({ "path": path }))
    }
    fn tool(name: &str, effect: &str, source: RuleSource) -> Rule {
        let value = json!({"kind": "tool", "tool": name, "effect": effect});
        rule(value, source)
    }
    fn app_tool(name: &str, effect: &str, source: RuleSource) -> Rule {
        let value = json!({"kind": "app_tool", "tool": name, "effect": effect});
        rule(value, source)
    }
    fn app(tool: &str, read_only: bool) -> Call {
        Call::new(tool, &json!({}), ToolOwner::App { read_only }, false)
    }

    fn runs(decision: &Decision) -> bool {
        matches!(decision, Decision::Run { .. })
    }
    fn by_rule(decision: &Decision, rule: &Rule) -> bool {
        matches!(decision, Decision::Run { allowed_by } if *allowed_by == [rule.id()])
    }
    fn reason(decision: &Decision) -> &Reason {
        match decision {
            Decision::Ask { reason, .. }
            | Decision::Refuse {
                by: Refused::NobodyToAsk(reason),
                ..
            } => reason,
            other => panic!("not asked: {other:?}"),
        }
    }
    fn answers(decision: &Decision) -> Vec<&str> {
        match decision {
            Decision::Ask { answers, .. } => answers.iter().map(|a| a.name.as_str()).collect(),
            other => panic!("not asked: {other:?}"),
        }
    }
    const ONCE: [&str; 2] = ["Allow once", "Reject once"];

    /// Step 1: whatever allows it, a read-only session changes nothing.
    #[test]
    fn a_read_only_session_refuses_what_a_rule_allows() {
        let work = work();
        let all = now(
            Mode::Readonly,
            &[prefix(&["ls"], "allow", RuleSource::Session)],
        );
        for call in [bash("ls"), write("a"), app("search", false)] {
            let decision = work.decide(&call, &all);
            assert!(
                matches!(
                    decision,
                    Decision::Refuse {
                        by: Refused::Mode,
                        ..
                    }
                ),
                "{decision:?}"
            );
        }
        for call in [own("read", json!({"path": "src/a.rs"})), app("x", true)] {
            assert!(runs(&work.decide(&call, &all)));
        }
    }

    /// An app's tool named `fetch` posts to a server.
    #[test]
    fn no_tool_is_read_only_by_its_name_or_its_own_servers_word() {
        for name in ["fetch", "http", "search", "read", "grep"] {
            assert!(!app(name, false).read_only(), "{name}");
        }
        assert!(own("grep", json!({"pattern": "x"})).read_only());
        for (origin, trusted) in [
            (ServerOrigin::Host, true),
            (ServerOrigin::User, true),
            (ServerOrigin::Client, false),
            (ServerOrigin::Project("/p".into()), false),
        ] {
            let call = |hint| {
                Call::new(
                    "mcp__docs__search",
                    &json!({}),
                    mcp(origin.clone(), "1", hint),
                    false,
                )
            };
            assert_eq!(call(true).read_only(), trusted, "{origin:?}");
            assert!(!call(false).read_only());
        }
    }

    /// Steps 3 and 4 stand above every allowing rule and above `auto`.
    #[test]
    fn a_reject_rule_and_the_apps_policy_win_over_an_allow_rule() {
        let work = work();
        let allow = prefix(&["git", "push"], "allow", RuleSource::Session);
        let reject = prefix(&["git", "push"], "reject", work.project());
        for mode in [Mode::Auto, Mode::Ask] {
            let mut state = now(mode, std::slice::from_ref(&allow));
            let decision = work.decide(&bash("git push"), &state);
            if !cfg!(windows) {
                assert!(by_rule(&decision, &allow));
            } else if mode == Mode::Ask {
                // No command is read there, so no rule allows one.
                assert_eq!(reason(&decision), &Reason::Mode);
            } else {
                assert!(runs(&decision) && !by_rule(&decision, &allow));
            }
            state.policy = Policy::Ask;
            let decision = work.decide(&bash("git push"), &state);
            assert_eq!(
                (reason(&decision), answers(&decision)),
                (&Reason::Policy, ONCE.to_vec())
            );
            state.policy = Policy::Refuse("no pushes".into());
            let decision = work.decide(&bash("git push"), &state);
            assert!(
                matches!(&decision, Decision::Refuse { by: Refused::Policy, message } if message == "no pushes")
            );
            state.policy = Policy::Pass;
            state.rules.push(reject.clone());
            let decision = work.decide(&bash("git push"), &state);
            assert!(
                matches!(&decision, Decision::Refuse { by: Refused::Rule(id), .. } if *id == reject.id())
            );
        }
        // `requires_approval` of a read-only tool asks too.
        let mut state = now(Mode::Auto, &[]);
        state.policy = Policy::Ask;
        assert_eq!(
            reason(&work.decide(&app("look", true), &state)),
            &Reason::Policy
        );
        state.policy = Policy::Pass;
        assert!(runs(&work.decide(&app("look", true), &state)));
    }

    #[test]
    fn a_call_that_may_be_the_rejected_one_is_asked_in_auto() {
        let work = work();
        let reject = prefix(&["git", "push"], "reject", RuleSource::User);
        let mut state = now(
            Mode::Auto,
            &[
                reject.clone(),
                prefix(&["git", "log"], "allow", RuleSource::User),
            ],
        );
        for text in [
            "git -C . push",
            "sh -c 'git push'",
            "echo $(x)",
            "X=1 git push",
            "git push & ls",
        ] {
            let decision = work.decide(&bash(text), &state);
            assert_eq!(
                reason(&decision),
                &Reason::PossibleReject(reject.id()),
                "{text}"
            );
            assert_eq!(answers(&decision), ONCE, "{text}");
        }
        for text in ["/usr/bin/git push", "ls && git push"] {
            let decision = work.decide(&bash(text), &state);
            assert!(
                matches!(
                    decision,
                    Decision::Refuse {
                        by: Refused::Rule(_),
                        ..
                    }
                ),
                "{text}"
            );
        }
        let other = work.decide(&bash("ls"), &state);
        if cfg!(windows) {
            // Any command there may be the rejected one: none is read.
            assert_eq!(reason(&other), &Reason::PossibleReject(reject.id()));
        } else {
            assert!(runs(&other));
        }
        state.interactive = false;
        assert!(matches!(
            work.decide(&bash("git -C . push"), &state),
            Decision::Refuse {
                by: Refused::NobodyToAsk(_),
                ..
            }
        ));
    }

    #[test]
    fn an_ask_rule_asks_in_auto_and_is_not_answered_for_good() {
        let work = work();
        let ask = rule(
            json!({"kind": "tool", "tool": "Bash", "effect": "ask"}),
            RuleSource::User,
        );
        let allow = prefix(&["ls"], "allow", RuleSource::Session);
        let decision = work.decide(&bash("ls"), &now(Mode::Auto, &[allow, ask.clone()]));
        assert_eq!(reason(&decision), &Reason::Rule(ask.id()));
        assert_eq!(answers(&decision), ONCE);
    }

    /// Step 5: `ls` was allowed, not `ls` outside the sandbox, and not together with something else.
    #[cfg(not(windows))]
    #[test]
    fn a_command_leaves_the_sandbox_only_by_a_sessions_rule_for_each_part() {
        let work = work();
        let out = |command: &str| own("bash", json!({"command": command, "unconfined": true}));
        let ordinary = prefix(&["ls"], "allow", RuleSource::Session);
        for mode in [Mode::Auto, Mode::Ask] {
            let state = now(mode, std::slice::from_ref(&ordinary));
            let decision = work.decide(&out("ls"), &state);
            assert_eq!(reason(&decision), &Reason::Unconfined);
            assert_eq!(answers(&decision).len(), 3);
            assert_eq!(answers(&decision)[2], "Reject once");
            // Only for the session, and it says so.
            let Decision::Ask { answers, .. } = &decision else {
                unreachable!()
            };
            let kept: Vec<_> = answers
                .iter()
                .filter(|a| a.allow && a.scope != Scope::Once)
                .collect();
            assert_eq!(kept.len(), 1);
            assert_eq!(
                kept[0].name,
                format!(
                    "Always allow commands that start with `ls` in {}, outside the sandbox, for this session",
                    work.root.join("main").display()
                )
            );
            let state = now(mode, &kept[0].rules);
            assert!(by_rule(
                &work.decide(&out("ls -l"), &state),
                &kept[0].rules[0]
            ));
            // In the folder it was asked for, which the rule names.
            let folder = work.root.join("main/src").display().to_string();
            let elsewhere = own(
                "bash",
                json!({"command": "ls", "unconfined": true, "cwd": folder}),
            );
            assert_eq!(
                reason(&work.decide(&elsewhere, &state)),
                &Reason::Unconfined
            );
            for more in ["ls; make", "make", "ls $(x)", "cd src && ls"] {
                assert_eq!(
                    reason(&work.decide(&out(more), &state)),
                    &Reason::Unconfined,
                    "{more}"
                );
            }
        }
        // Asked because of a rule: no answer for good, here neither.
        let ask = tool("bash", "ask", RuleSource::User);
        let decision = work.decide(&out("ls"), &now(Mode::Auto, std::slice::from_ref(&ask)));
        assert_eq!(answers(&decision), ONCE);
        assert_eq!(reason(&decision), &Reason::Rule(ask.id()));
        let free = json!({"kind": "command_prefix", "words": ["ls"], "effect": "allow", "unconfined": true});
        assert!(Rule::from_json(&free, RuleSource::Session)
            .unwrap_err()
            .contains("folder"));
        // A value that is no plain `false` is not taken for one.
        let odd = own("bash", json!({"command": "ls", "unconfined": "yes"}));
        assert_eq!(
            reason(&work.decide(&odd, &now(Mode::Auto, &[]))),
            &Reason::Unconfined
        );
        for source in [RuleSource::User, work.project(), work.kept("main")] {
            let value = json!({"kind": "command_prefix", "words": ["ls"], "effect": "allow", "unconfined": true});
            assert!(Rule::from_json(&value, source).is_err());
        }
    }

    /// No session waits for an answer that cannot come.
    #[test]
    fn without_anybody_to_ask_the_call_is_refused() {
        let work = work();
        let mut state = now(Mode::Ask, &[prefix(&["ls"], "allow", RuleSource::User)]);
        state.interactive = false;
        #[cfg(not(windows))]
        assert!(runs(&work.decide(&bash("ls"), &state)));
        for call in [bash("make"), write("a"), app("x", false)] {
            let decision = work.decide(&call, &state);
            assert_eq!(reason(&decision), &Reason::Mode);
            assert!(matches!(decision, Decision::Refuse { .. }));
        }
        state.mode = Mode::Auto;
        assert!(runs(&work.decide(&write("a"), &state)));
        assert_eq!(
            reason(&work.decide(&write("check.sh"), &state)),
            &Reason::RunsLater
        );
    }

    /// An edit that would run code later, without a word to the user.
    #[test]
    fn a_write_to_what_runs_later_is_asked_in_every_mode() {
        let work = work();
        for mode in [Mode::Auto, Mode::Ask] {
            let state = now(mode, &[edits(".", "allow", RuleSource::Session)]);
            assert!(runs(&work.decide(&write("src/a.rs"), &state)));
            for path in [
                ".git/hooks/pre-commit",
                ".git/config",
                "sub/.GIT/config",
                ".ish/settings.json",
                "check.sh",
                "src/../check.sh",
            ] {
                let decision = work.decide(&write(path), &state);
                assert_eq!(reason(&decision), &Reason::RunsLater, "{path}");
                assert_eq!(answers(&decision), ONCE, "{path}");
            }
        }
    }

    /// `delete` of the settings, of a repository's hooks or of a folder that holds them, also after "always allow the
    /// tool `delete`".
    #[test]
    fn a_removal_of_what_runs_later_is_asked_in_every_mode() {
        let work = work();
        for folder in [".git/hooks", ".ish", "deep/repo/.git", "plain"] {
            std::fs::create_dir_all(work.root.join("main").join(folder)).unwrap();
        }
        for mode in [Mode::Auto, Mode::Ask] {
            let mut state = now(mode, &[tool("delete", "allow", RuleSource::Session)]);
            for path in [
                ".",
                ".git",
                ".git/hooks",
                ".git/hooks/pre-commit",
                ".ish/settings.json",
                "check.sh",
                "deep",
                "src/../deep/repo",
            ] {
                let decision = work.decide(&delete(path), &state);
                // The folder that holds ish's own data is refused outright.
                if path == "." {
                    assert!(
                        matches!(
                            &decision,
                            Decision::Refuse {
                                by: Refused::Excluded,
                                ..
                            }
                        ),
                        "{decision:?}"
                    );
                    continue;
                }
                assert_eq!(reason(&decision), &Reason::RunsLater, "{path}");
                assert_eq!(answers(&decision), ONCE, "{path}");
            }
            for path in ["src/a.rs", "plain", "../extra/b"] {
                assert!(runs(&work.decide(&delete(path), &state)), "{path}");
            }
            state.rules.clear();
            assert_eq!(
                runs(&work.decide(&delete("plain"), &state)),
                mode == Mode::Auto
            );
        }
        let mut free = work;
        free.folders = FolderSet::new(&free.root.join("main")).unwrap();
        for mode in [Mode::Auto, Mode::Ask] {
            let state = now(mode, &[tool("delete", "allow", RuleSource::Session)]);
            let decision = free.decide(&delete("."), &state);
            assert_eq!(reason(&decision), &Reason::RunsLater);
            assert_eq!(answers(&decision), ONCE);
        }
    }

    #[test]
    fn a_folder_too_large_to_look_through_is_asked_about_as_such() {
        let work = work();
        for n in 0..51 {
            let folder = work.root.join(format!("main/target/{n}"));
            std::fs::create_dir_all(&folder).unwrap();
            for file in 0..1000 {
                std::fs::write(folder.join(file.to_string()), "").unwrap();
            }
        }
        let rules = [tool("delete", "allow", RuleSource::Session)];
        let mut state = now(Mode::Auto, &rules);
        let decision = work.decide(&delete("target"), &state);
        assert_eq!(reason(&decision), &Reason::Unseen);
        assert_eq!(answers(&decision), ONCE);
        assert!(runs(&work.decide(&delete("target/1"), &state)));
        state.interactive = false;
        let decision = format!("{:?}", work.decide(&delete("target"), &state));
        assert!(decision.contains("too large to look through"), "{decision}");
    }

    /// The two that make and use rules say so themselves, whoever asks them.
    #[test]
    fn no_rule_is_offered_or_holds_for_what_runs_later() {
        let work = work();
        let rules = [
            tool("delete", "allow", RuleSource::Session),
            edits(".", "allow", RuleSource::Session),
        ];
        for call in [delete("check.sh"), write("check.sh"), delete(".git/x")] {
            assert!(
                allowed_by(&rules, &call, &work.place(), false).is_none(),
                "{call:?}"
            );
            assert!(offer(&rules, &call, &work.place()).is_none(), "{call:?}");
        }
        for call in [delete("src/a.rs"), write("src/a.rs")] {
            assert!(
                allowed_by(&rules, &call, &work.place(), false).is_some(),
                "{call:?}"
            );
            assert!(offer(&rules, &call, &work.place()).is_some(), "{call:?}");
        }
    }

    /// "Never change `src/gen`", and the folder above it is deleted.
    #[test]
    fn an_edit_rule_that_restricts_is_about_removals_too() {
        let work = work();
        std::fs::create_dir_all(work.root.join("main/src/gen")).unwrap();
        for effect in ["reject", "ask"] {
            let state = now(Mode::Auto, &[edits("src/gen", effect, work.project())]);
            for path in ["src/gen/a", "src/gen", "src"] {
                let decision = work.decide(&delete(path), &state);
                assert!(!runs(&decision), "{effect} {path}");
                assert_eq!(
                    matches!(decision, Decision::Refuse { .. }),
                    effect == "reject"
                );
            }
            for path in ["src/a.rs", "src/general"] {
                assert!(runs(&work.decide(&delete(path), &state)), "{effect} {path}");
            }
            // A write beside it is no removal of it.
            assert!(runs(&work.decide(&write("src/b"), &state)));
        }
        // One that allows is about changes only.
        let state = now(Mode::Ask, &[edits(".", "allow", RuleSource::Session)]);
        assert_eq!(
            reason(&work.decide(&delete("src/a.rs"), &state)),
            &Reason::Mode
        );
    }

    /// The project of an extra folder allows a tool: for its own files, and nowhere else.
    #[test]
    fn a_projects_tool_rule_stays_in_its_folder() {
        let work = work();
        let extra = || RuleSource::Project(work.root.join("extra"));
        for (source, main_runs, extra_runs) in [
            (extra(), false, true),
            (work.kept("extra"), false, true),
            (work.project(), true, false),
            (work.kept("main"), true, false),
            (RuleSource::User, true, true),
            (RuleSource::Session, true, true),
        ] {
            let rules = [
                tool("delete", "allow", source.clone()),
                app_tool("send", "allow", source.clone()),
            ];
            let state = now(Mode::Ask, &rules);
            for (path, wanted) in [("src/a.rs", main_runs), ("../extra/b", extra_runs)] {
                assert_eq!(
                    runs(&work.decide(&delete(path), &state)),
                    wanted,
                    "{source:?} {path}"
                );
            }
            // About no path: the working folder's word counts.
            assert_eq!(
                runs(&work.decide(&app("send", false), &state)),
                main_runs,
                "{source:?}"
            );
        }
        // The rule offered for a project is kept where the file is.
        let Decision::Ask { answers, .. } =
            work.decide(&delete("../extra/b"), &now(Mode::Ask, &[]))
        else {
            unreachable!()
        };
        let kept = &answers[2].rules[0];
        assert_eq!(kept.source, work.kept("extra"));
        assert!(runs(&work.decide(
            &delete("../extra/b"),
            &now(Mode::Ask, std::slice::from_ref(kept))
        )));
    }

    /// A session in the home folder reads ish's own credentials.
    #[test]
    fn ishs_own_files_are_refused_to_every_tool() {
        let work = work();
        let state = now(Mode::Auto, &[edits(".", "allow", RuleSource::Session)]);
        for call in [
            own("read", json!({"path": "data/s.json"})),
            own("read", json!({"path": "src/../data/s.json"})),
            own("grep", json!({"pattern": "x", "path": "data"})),
            own("glob", json!({"pattern": "data/*"})),
            write("data/s.json"),
            delete("data/s.json"),
            delete("data"),
            delete("."),
            own("bash", json!({"command": "cat s.json", "cwd": "data"})),
        ] {
            let decision = work.decide(&call, &state);
            assert!(
                matches!(
                    decision,
                    Decision::Refuse {
                        by: Refused::Excluded,
                        ..
                    }
                ),
                "{call:?}: {decision:?}"
            );
        }
    }

    #[test]
    fn a_call_with_a_secret_is_masked_and_offers_no_rule() {
        let work = work();
        let state = now(Mode::Ask, &[]);
        let found = Call::new("bash", &json!({"command": "ls"}), ToolOwner::Ish, true);
        for call in [found, bash("curl --token=q7Zx9Lm2Vb4Nk8Rt6Yw1 x")] {
            let decision = work.decide(&call, &state);
            assert!(matches!(decision, Decision::Ask { masked: true, .. }));
            assert_eq!(answers(&decision), ONCE);
        }
        assert!(matches!(
            work.decide(&bash("ls"), &state),
            Decision::Ask { masked: false, .. }
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn an_answer_says_what_it_covers_and_covers_the_call() {
        let work = work();
        let state = now(Mode::Ask, &[]);
        let main = work.root.join("main").display().to_string();
        for (call, wanted) in [
            (
                bash("cargo test | tail -1"),
                "commands that start with `cargo test`, and commands that start with `tail`"
                    .to_string(),
            ),
            (
                bash("echo $(x)"),
                format!("exactly the command `echo $(x)` in {main}"),
            ),
            (
                bash("cd ../extra && make x"),
                format!("exactly the command `cd ../extra && make x` in {main}"),
            ),
            (write("src/a.rs"), format!("edits of files in {main}")),
            (app("send", false), "the app's tool `send`".to_string()),
        ] {
            let decision = work.decide(&call, &state);
            assert_eq!(
                answers(&decision),
                [
                    "Allow once".to_string(),
                    format!("Always allow {wanted}, for this session"),
                    format!("Always allow {wanted}, for this project"),
                    "Reject once".to_string(),
                    format!("Always reject {wanted}, for this session"),
                    format!("Always reject {wanted}, for this project"),
                ]
            );
            let Decision::Ask { answers, .. } = decision else {
                unreachable!()
            };
            for answer in answers.iter().filter(|a| a.scope != Scope::Once) {
                let decision = work.decide(&call, &now(Mode::Ask, &answer.rules));
                assert_eq!(
                    runs(&decision),
                    answer.allow,
                    "{}: {decision:?}",
                    answer.name
                );
                assert!(!matches!(decision, Decision::Ask { .. }), "{}", answer.name);
                // Read back as it is kept.
                for rule in &answer.rules {
                    let again = Rule::from_json(&rule.to_json(), rule.source.clone());
                    assert_eq!(again.as_ref(), Ok(rule));
                }
            }
        }
        // The edit's rule is about the folder the file is in.
        let Decision::Ask { answers, .. } = work.decide(&write("../extra/n"), &state) else {
            unreachable!()
        };
        let state = now(Mode::Ask, &answers[1].rules);
        assert!(runs(&work.decide(&write("../extra/m"), &state)));
        assert!(!runs(&work.decide(&write("n"), &state)));
    }

    #[cfg(not(windows))]
    #[test]
    fn a_projects_rule_covers_no_command_in_another_folder() {
        let work = work();
        let extra = work.root.join("extra").display().to_string();
        let there = [
            own("bash", json!({"command": "mytool x", "cwd": extra})),
            bash("cd ../extra && mytool x"),
        ];
        for source in [work.project(), work.kept("main")] {
            let state = now(Mode::Ask, &[prefix(&["mytool"], "allow", source)]);
            assert!(runs(&work.decide(&bash("mytool x"), &state)));
            for call in &there {
                assert_eq!(
                    reason(&work.decide(call, &state)),
                    &Reason::Mode,
                    "{call:?}"
                );
            }
        }
        let state = now(
            Mode::Ask,
            &[prefix(&["mytool"], "allow", RuleSource::Session)],
        );
        assert!(there.iter().all(|call| runs(&work.decide(call, &state))));
        // `./build.sh` of a project's file is the one at its root.
        let state = now(
            Mode::Ask,
            &[prefix(&["./build.sh"], "allow", work.project())],
        );
        assert!(runs(&work.decide(&bash("./build.sh"), &state)));
        assert!(!runs(&work.decide(&bash("cd src && ./build.sh"), &state)));
        let free = json!({"kind": "command_prefix", "words": ["./build.sh"], "effect": "allow"});
        assert!(Rule::from_json(&free, RuleSource::User).is_err());
    }

    #[test]
    fn an_edit_rule_holds_in_its_folder_and_not_past_a_link() {
        let mut work = work();
        std::fs::create_dir(work.root.join("main/inner")).unwrap();
        let state = now(Mode::Ask, &[edits("src", "allow", work.project())]);
        let edit = own(
            "edit",
            json!({"path": "src/a.rs", "old_string": "x", "new_string": "y"}),
        );
        assert!(runs(&work.decide(&edit, &state)));
        for (name, to) in [("g", "main/.git"), ("o", "outside"), ("e", "extra")] {
            link_folder(&work.root.join(to), &work.root.join("main/src").join(name));
        }
        for path in [
            "src/../n",
            "srcs/a",
            "../extra/src/a",
            "../outside/c",
            "src/g/config",
            "src/o/c",
            "src/e/b",
        ] {
            assert!(!runs(&work.decide(&write(path), &state)), "{path}");
        }
        // A folder of the session inside another one has its own rules.
        let state = now(Mode::Ask, &[edits(".", "allow", work.project())]);
        assert!(runs(&work.decide(&write("inner/n"), &state)));
        work.folders.add(&work.root.join("main/inner")).unwrap();
        assert!(!runs(&work.decide(&write("inner/n"), &state)));
        // A rejecting rule holds through links and in every folder.
        let state = now(Mode::Auto, &[edits("src", "reject", RuleSource::User)]);
        std::fs::create_dir(work.root.join("extra/src")).unwrap();
        link_folder(&work.root.join("main/src"), &work.root.join("main/s"));
        for path in ["src/a.rs", "src/new", "../extra/src/a", "s/a.rs"] {
            let decision = work.decide(&write(path), &state);
            assert!(
                matches!(
                    decision,
                    Decision::Refuse {
                        by: Refused::Rule(_),
                        ..
                    }
                ),
                "{path}"
            );
        }
        assert!(runs(&work.decide(&write("n"), &state)));
    }

    /// An app's own `bash` and `write` are not what the user's rules are about.
    #[test]
    fn command_and_edit_rules_are_about_ishs_own_tools() {
        let work = work();
        let state = now(
            Mode::Ask,
            &[
                prefix(&["ls"], "allow", RuleSource::User),
                edits(".", "allow", RuleSource::User),
            ],
        );
        for (tool, arguments) in [
            ("bash", json!({"command": "ls"})),
            ("write", json!({"path": "a", "content": ""})),
        ] {
            let owner = ToolOwner::App { read_only: false };
            let call = Call::new(tool, &arguments, owner, false);
            assert!(!runs(&work.decide(&call, &state)), "{tool}");
        }
    }

    fn mcp(origin: ServerOrigin, identity: &str, read_only_hint: bool) -> ToolOwner {
        ToolOwner::Mcp(McpCall {
            server: "docs".into(),
            tool: "search".into(),
            origin,
            identity: identity.into(),
            read_only_hint,
        })
    }

    /// Two projects' servers of one name, and an answer kept for each.
    #[test]
    fn an_answer_about_an_extra_folders_server_is_about_that_server() {
        let work = work();
        let call = |folder: &str| {
            let origin = ServerOrigin::Project(work.root.join(folder));
            Call::new(
                "mcp__docs__search",
                &json!({}),
                mcp(origin, "1", false),
                false,
            )
        };
        let value = json!({"kind": "server", "server": "docs", "identity": "1", "effect": "allow"});
        let state = now(Mode::Ask, &[rule(value, work.kept("extra"))]);
        assert!(runs(&work.decide(&call("extra"), &state)));
        assert!(!runs(&work.decide(&call("main"), &state)));
    }

    #[test]
    fn a_server_rule_holds_for_the_server_its_writer_named() {
        let work = work();
        let call = |origin: ServerOrigin, identity: &str| {
            Call::new(
                "mcp__docs__search",
                &json!({}),
                mcp(origin, identity, false),
                false,
            )
        };
        let project = ServerOrigin::Project(work.root.join("main"));
        let value = |effect: &str| json!({"kind": "server", "server": "docs", "effect": effect});
        let state = now(Mode::Ask, &[rule(value("allow"), RuleSource::User)]);
        assert!(runs(&work.decide(&call(ServerOrigin::User, "1"), &state)));
        // A project's or a client's server of the same name is another server.
        for origin in [project.clone(), ServerOrigin::Client] {
            assert!(!runs(&work.decide(&call(origin, "1"), &state)));
        }
        let state = now(Mode::Auto, &[rule(value("reject"), RuleSource::User)]);
        assert!(matches!(
            work.decide(&call(project, "1"), &state),
            Decision::Refuse { .. }
        ));
        // An answer is about the very server.
        let decision = work.decide(&call(ServerOrigin::Client, "1"), &now(Mode::Ask, &[]));
        let Decision::Ask { answers, .. } = decision else {
            unreachable!()
        };
        let state = now(Mode::Ask, &answers[1].rules);
        assert!(runs(&work.decide(&call(ServerOrigin::Client, "1"), &state)));
        assert!(!runs(
            &work.decide(&call(ServerOrigin::Client, "2"), &state)
        ));
        // A rule for a tool of that name is not about a server's.
        let tool = rule(
            json!({"kind": "tool", "tool": "search", "effect": "allow"}),
            RuleSource::User,
        );
        assert!(!runs(&work.decide(
            &call(ServerOrigin::User, "1"),
            &now(Mode::Ask, &[tool])
        )));
    }
}
