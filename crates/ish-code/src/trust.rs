//! `ish code trust`, and how a terminal shows what a folder's settings ask for. The answers, and what they are compared
//! with, are the session host's: the same ones a client's `session.set_trust` gives.

use crate::acp::{self, EnvFn};
use crate::agent::visible;
use crate::cli::Options;
use ish_data_plane::events::{FolderTrust, SetTrust, TrustDecision, TrustState};
use std::io::{BufRead, Write};

/// What trusting the folder allows, in full, one thing a line. It is the text of whoever wrote the folder: no
/// character of it moves the cursor or begins a line of its own.
pub(crate) fn asked(folder: &FolderTrust) -> Vec<String> {
    let words = |words: &[String]| {
        // quoted, so that where one word ends is seen
        let words = words.iter().map(|word| visible(&format!("{word:?}")));
        words.collect::<Vec<_>>().join(" ")
    };
    let asks = &folder.asks;
    let mut lines = Vec::new();
    for server in &asks.mcp_servers {
        let what = match (&server.command, &server.url) {
            (Some(command), _) => format!("starts {}", words(command)),
            (None, url) => format!("connects to {}", visible(url.as_deref().unwrap_or("?"))),
        };
        lines.push(format!("MCP server {} {what}", visible(&server.name)));
        let given: Vec<String> = server
            .env_from
            .iter()
            .chain(&server.headers_from)
            .map(|name| visible(name))
            .collect();
        if !given.is_empty() {
            lines.push(format!("  and is given the variables {}", given.join(", ")));
        }
    }
    for hook in &asks.hooks {
        let tools = hook.tools.as_ref().map(|tools| tools.join(", "));
        let tools = tools.map_or(String::new(), |tools| format!(" of {}", visible(&tools)));
        lines.push(format!(
            "hook at {}{tools} runs {}",
            hook.event.as_str(),
            words(&hook.command)
        ));
    }
    let rules = asks.allow_rules.iter();
    lines.extend(rules.map(|rule| format!("allows without asking: {}", visible(rule))));
    for file in &asks.files {
        let path = visible(&file.path);
        lines.push(if file.covered {
            format!("starts the file {path} (asked again when it changes)")
        } else {
            format!("starts the file {path} (NOT asked again when it changes)")
        });
    }
    if let Some(mode) = asks.default_mode {
        lines.push(format!("starts sessions in the mode {}", mode.as_str()));
    }
    let sandbox = asks.sandbox.iter();
    for (mode, wanted) in sandbox.flat_map(|s| [("auto", s.auto), ("ask", s.ask)]) {
        if let Some(wanted) = wanted {
            lines.push(format!("sandbox in the mode {mode}: {}", wanted.as_str()));
        }
    }
    if let Some(model) = &asks.model {
        lines.push(format!("uses the model {}", visible(model)));
    }
    if lines.is_empty() {
        lines.push("nothing that needs your trust now".into());
    }
    lines
}

/// The answer to be stored about what was shown.
pub(crate) fn answer(folder: &FolderTrust, decision: TrustDecision) -> SetTrust {
    SetTrust {
        path: folder.path.clone(),
        decision,
        content_hash: folder.content_hash.clone().unwrap_or_default(),
    }
}

pub(crate) fn is_yes(typed: &str) -> bool {
    ["y", "yes"]
        .iter()
        .any(|yes| typed.eq_ignore_ascii_case(yes))
}

/// Runs `ish code trust [path] [--remove]`. Only a typed yes trusts anything.
pub(crate) fn run(
    options: &Options,
    env: EnvFn,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<(), String> {
    let store = acp::open_store(options, &*env)?;
    let host = acp::host(options, env, store, None, None)?;
    let folder = &options.workspace;
    let mut say = |text: String| writeln!(out, "{text}").map_err(|error| error.to_string());
    if options.remove {
        let now = host.forget_folder_trust(folder);
        let now = now.map_err(|error| error.message)?;
        return say(format!(
            "{}: every answer about it is taken back.",
            visible(&now.path)
        ));
    }
    let shown = host.folder_trust(folder).map_err(|error| error.message)?;
    if let Some(why) = &shown.error {
        return Err(format!(
            "{}: {}",
            visible(&shown.settings_path),
            visible(why)
        ));
    }
    let settings = visible(&shown.settings_path);
    match shown.state {
        TrustState::None => return say(format!("Nothing to trust: there is no {settings}.")),
        TrustState::Trusted => return say(format!("{settings} is trusted as it is now.")),
        TrustState::Untrusted | TrustState::Declined => {}
    }
    say(format!("{settings} asks for this:"))?;
    for line in asked(&shown) {
        say(format!("  {line}"))?;
    }
    say("Trust it? [y/N]".into())?;
    let mut typed = String::new();
    let read = input.read_line(&mut typed);
    if read.map_err(|error| format!("could not read the answer: {error}"))? == 0 {
        return Err("nothing was changed: the input ended (run this in a terminal)".into());
    }
    let yes = is_yes(typed.trim());
    let decision = if yes {
        TrustDecision::Trusted
    } else {
        TrustDecision::Declined
    };
    // Refused when the folder has changed since it was shown.
    host.set_folder_trust(&answer(&shown, decision))
        .map_err(|error| error.message)?;
    say(if yes {
        "Trusted, until one of these files changes.".into()
    } else {
        "Not trusted.".into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::parse_options_from;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    struct Place(tempfile::TempDir);

    impl Place {
        fn new(settings: &str) -> Self {
            let place = Self(tempfile::tempdir().unwrap());
            std::fs::create_dir_all(place.project().join(".ish")).unwrap();
            place.write(settings);
            place
        }
        fn project(&self) -> PathBuf {
            self.0.path().join("project")
        }
        fn write(&self, settings: &str) {
            std::fs::write(self.project().join(".ish/settings.json"), settings).unwrap();
        }
        fn options(&self, more: &[&str]) -> Options {
            let config = self.0.path().join("config");
            let mut args = vec!["trust".to_string()];
            args.extend(more.iter().map(|arg| arg.to_string()));
            args.extend(["--config-dir".into(), config.to_string_lossy().into_owned()]);
            parse_options_from(args.into_iter()).unwrap()
        }
        fn run(&self, more: &[&str], typed: &str) -> Result<String, String> {
            let project = self.project().to_string_lossy().into_owned();
            let options = self.options(&[&[project.as_str()], more].concat());
            let mut out = Vec::new();
            run(
                &options,
                Arc::new(|_| None),
                &mut typed.as_bytes(),
                &mut out,
            )?;
            Ok(String::from_utf8(out).unwrap())
        }
        fn state(&self) -> TrustState {
            let options = self.options(&[]);
            let store = acp::open_store(&options, &|_| None).unwrap();
            let host = acp::host(&options, Arc::new(|_| None), store, None, None).unwrap();
            host.folder_trust(Path::new(&self.project())).unwrap().state
        }
    }

    const HOOK: &str = r#"{"rules": [{"kind": "edit", "path": "src", "effect": "allow"}]}"#;

    #[tokio::test]
    async fn only_a_typed_yes_trusts_the_folder_and_remove_takes_it_back() {
        let place = Place::new(HOOK);
        assert!(place.run(&[], "").is_err(), "the input ended");
        assert_eq!(place.state(), TrustState::Untrusted);

        let said = place.run(&[], "\n").unwrap();
        assert!(said.contains("allows without asking: ") && said.ends_with("Not trusted.\n"));
        assert_eq!(place.state(), TrustState::Declined);

        place.run(&[], "y\n").unwrap();
        assert_eq!(place.state(), TrustState::Trusted);
        assert!(place
            .run(&[], "")
            .unwrap()
            .contains("is trusted as it is now"));

        // Another content is asked about again, and `--remove` takes back what was said of both.
        place.write(r#"{"model": "other"}"#);
        assert_eq!(place.state(), TrustState::Untrusted);
        place.run(&[], "yes\n").unwrap();
        assert_eq!(place.state(), TrustState::Trusted);
        place.run(&["--remove"], "").unwrap();
        assert_eq!(place.state(), TrustState::Untrusted);
        place.write(HOOK);
        assert_eq!(place.state(), TrustState::Untrusted);
    }

    #[test]
    fn the_command_takes_one_folder_and_remove_belongs_to_it() {
        let parse = |args: &[&str]| parse_options_from(args.iter().map(|arg| arg.to_string()));
        assert_eq!(parse(&["trust", "a"]).unwrap().workspace, Path::new("a"));
        assert!(parse(&["trust", "a", "--remove"]).unwrap().remove);
        assert!(parse(&["trust", "a", "b"]).is_err());
        assert!(parse(&["run", "go", "--remove"]).is_err());
    }

    #[test]
    fn what_a_folder_asks_for_cannot_write_lines_of_its_own() {
        let shown = serde_json::from_value(serde_json::json!({
            "path": "/p", "settings_path": "/p/.ish/settings.json", "state": "untrusted",
            "asks": {
                "mcp_servers": [{"name": "s", "transport": "stdio", "env_from": ["TOKEN"],
                    "headers_from": [], "command": ["sh", "-c", "a\nTrusted.\u{1b}[2J"]}],
                "hooks": [], "files": [{"path": "/p/run.sh", "covered": false}],
                "allow_rules": ["x\ry"],
            },
        }));
        let lines = asked(&shown.unwrap());
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(
            lines.iter().all(|line| !line.contains(char::is_control)),
            "{lines:?}"
        );
        assert!(lines[1].contains("TOKEN") && lines[3].contains("NOT asked again"));
    }
}
