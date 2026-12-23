//! `ish code login`, `logout` and `status`, and the same sign-in as an ACP server offers it
//! (the `terminal` auth method, `auth/status`, `logout`).

use crate::acp::EnvFn;
use crate::cli::Options;
use crate::config::{KeySource, ProviderApi, RunSettings};
use crate::credentials::{Credentials, Secret};
use ish_data_plane::types::ChatMessage;
use ish_engine::acp::{SignIn, TerminalAuth};
use serde_json::{json, Value};
use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::Path;

/// The id of the `terminal` auth method.
pub const TERMINAL_METHOD: &str = "ish-code-login";

fn settings(
    options: &Options,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<RunSettings, String> {
    RunSettings::resolve(&options.flags, env, Path::new("/"), false)
}

fn credentials(settings: &RunSettings, env: &dyn Fn(&str) -> Option<String>) -> Credentials {
    Credentials::of(settings.config_dir.as_deref(), env)
}

/// Runs `login` (also `serve-acp --login`), `logout` or `status`; the exit status.
pub(crate) async fn run(options: &Options) -> i32 {
    let env = crate::cli::process_env;
    let done = match options.command.as_str() {
        "logout" => logout(options, &env),
        "status" => status_text(options, &env).map(|text| println!("{text}")),
        _ => login(options, &env).await,
    };
    match done {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("ish code: {error}");
            1
        }
    }
}

/// One line typed in answer to `question`.
fn ask(question: &str) -> Result<String, String> {
    eprint!("{question}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let read = std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|error| format!("could not read the answer: {error}"))?;
    if read == 0 {
        return Err("no answer: the input ended".into());
    }
    Ok(line.trim().to_string())
}

/// The key, typed without echo at a terminal; a line of the input elsewhere.
fn ask_key(question: &str) -> Result<Secret, String> {
    if std::io::stdin().is_terminal() {
        eprint!("{question}");
        let _ = std::io::stderr().flush();
        rpassword::read_password()
            .map(|key| Secret::new(key.trim().to_string()))
            .map_err(|error| format!("could not read the key: {error}"))
    } else {
        ask(question).map(Secret::new)
    }
}

async fn login(options: &Options, env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    let settings = settings(options, env)?;
    let configured = settings.provider_api;
    let answer = ask(&format!(
        "Provider (chat-completions, responses, anthropic, gemini) [{}]: ",
        configured.name()
    ))?;
    let api = if answer.is_empty() {
        configured
    } else {
        // the message must not repeat the answer: a key may have been pasted here
        ProviderApi::parse(&answer).map_err(|_| "that is not one of the providers".to_string())?
    };
    // the model and the endpoint of the settings are those of the configured provider: a key of
    // another one must not be sent there
    if options.check && api.provider() != configured.provider() {
        return Err(format!(
            "--check calls the configured model: pass --provider-api {} and --model to check this key",
            api.name()
        ));
    }
    let key = ask_key(&format!("API key for {} (not shown): ", api.name()))?;
    if options.check {
        let mut checked = settings.clone();
        checked.provider_api = api;
        checked.api_key = key.clone();
        crate::model::build_model(&checked)
            .generate(&[ChatMessage::user("Reply with the word OK.")])
            .await
            .map_err(|error| {
                let error = error.replace(&*key, "[redacted]");
                format!(
                    "the key was not stored: the check with {} failed: {error}",
                    checked.model
                )
            })?;
        eprintln!("The key works with {}.", checked.model);
    }
    let (place, refused) = credentials(&settings, env).store(api.provider(), &key)?;
    if let Some(refused) = refused {
        eprintln!("ish code: warning: {refused}");
    }
    eprintln!("Stored the key in {place}.");
    if matches!(place, crate::credentials::Place::File(_)) {
        eprintln!("It is kept in a file that only you can read, not in a system credential store.");
    }
    if api.provider() != configured.provider() {
        eprintln!(
            "Note: the settings use {}; run ish code with --provider-api {} to use this key.",
            configured.name(),
            api.name()
        );
    }
    for name in variables(&settings, api) {
        if env(&name).is_some_and(|value| !value.is_empty()) {
            eprintln!("Note: {name} is set, and a variable wins over the stored key.");
        }
    }
    Ok(())
}

/// The variables a key of `api` is read from.
fn variables(settings: &RunSettings, api: ProviderApi) -> Vec<String> {
    match &settings.api_key_env {
        Some(name) => vec![name.clone()],
        None => ish_models::config::api_key_env_names(api.provider())
            .iter()
            .map(|name| name.to_string())
            .collect(),
    }
}

fn logout(options: &Options, env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    let settings = settings(options, env)?;
    let api = settings.provider_api;
    let removed = credentials(&settings, env).remove(api.provider())?;
    if removed.is_empty() {
        println!("No key of {} was stored.", api.name());
    }
    for place in removed {
        println!("Removed the key of {} from {place}.", api.name());
    }
    Ok(())
}

/// The key a run would use (from a variable, else stored), and the stored one when a variable
/// wins over it.
fn sources(
    settings: &RunSettings,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(Option<KeySource>, Option<KeySource>), String> {
    let stored = credentials(settings, env)
        .read(settings.provider_api.provider())
        .map(|found| found.map(|(_, place)| KeySource::Stored(place)));
    Ok(match &settings.key_source {
        // the variable is used whatever became of the store
        Some(variable) => (Some(variable.clone()), stored.ok().flatten()),
        None => (stored?, None),
    })
}

/// Whether the endpoint is one a run calls without a key (a variable named for the key is one
/// it needs).
fn needs_no_key(settings: &RunSettings) -> bool {
    settings.api_key_env.is_none()
        && ish_models::config::missing_api_key_error(
            settings.provider_api.provider(),
            &settings.base_url,
            "",
        )
        .is_none()
}

/// What `ish code status` prints.
fn status_text(options: &Options, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let settings = settings(options, env)?;
    let (used, shadowed) = sources(&settings, env)?;
    let key = match &used {
        Some(source) => source.to_string(),
        None if needs_no_key(&settings) => "none (the endpoint may not need one)".into(),
        None => "none: set the provider's variable or run `ish code login`".into(),
    };
    let mut text = format!(
        "Provider: {}\nModel: {}\nAPI key: {key}",
        settings.provider_api.name(),
        settings.model
    );
    if let Some(stored) = shadowed {
        text.push_str(&format!("\nNot used: a key {stored}"));
    }
    Ok(text)
}

/// The sign-in of `ish code serve-acp`.
pub(crate) struct CodeSignIn {
    pub(crate) options: Options,
    pub(crate) env: EnvFn,
}

impl SignIn for CodeSignIn {
    fn terminal(&self) -> TerminalAuth {
        TerminalAuth {
            id: TERMINAL_METHOD.into(),
            name: "Sign in with an API key".into(),
            description: "Asks for the provider and its API key in a terminal, and stores the key."
                .into(),
            args: vec!["--login".into()],
        }
    }

    fn status(&self) -> Value {
        let env = |name: &str| (self.env)(name);
        let Ok(settings) = settings(&self.options, &env) else {
            return json!({"state": "unknown"});
        };
        let account = |source: &KeySource, active: bool| {
            json!({"label": format!("{} API key", settings.provider_api.name()),
                   "description": source.to_string(), "active": active})
        };
        match sources(&settings, &env) {
            Err(error) => json!({"state": "unauthenticated", "accounts": [
                {"label": "Stored API key", "description": error, "active": false}]}),
            Ok((Some(used), shadowed)) => {
                let mut accounts = vec![account(&used, true)];
                accounts.extend(shadowed.map(|source| account(&source, false)));
                json!({"state": "authenticated", "accounts": accounts})
            }
            Ok((None, _)) if needs_no_key(&settings) => json!({"state": "not_required"}),
            Ok((None, _)) => json!({"state": "unauthenticated"}),
        }
    }

    fn logout(&self) -> Result<(), String> {
        let env = |name: &str| (self.env)(name);
        let settings = settings(&self.options, &env)?;
        credentials(&settings, &env)
            .remove(settings.provider_api.provider())
            .map(drop)
    }
}
