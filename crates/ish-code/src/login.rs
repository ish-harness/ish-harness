//! `ish code login`, `logout` and `status`, and the same sign-in as an ACP server offers it
//! (the `terminal` auth method, `auth/status`, `logout`).

use crate::acp::EnvFn;
use crate::cli::Options;
use crate::config::{KeySource, ProviderApi, RunSettings};
use crate::credentials::{address, provider_name, Credentials, Place, Secret};
use ish_engine::session::{SignIn, TerminalAuth};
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

/// The provider and address a key is stored for, as a person reads them.
fn shown(api: ProviderApi, base_url: &str) -> String {
    let provider = provider_name(api.provider());
    match address(base_url) {
        Some(address) => format!("{provider} at {address}"),
        None => provider.to_string(),
    }
}

/// The provider named in `answer`, by its name or by the name of its API; an empty answer is the
/// configured one.
fn chosen(answer: &str, configured: ProviderApi) -> Result<ProviderApi, String> {
    if answer.is_empty() || answer == provider_name(configured.provider()) {
        return Ok(configured);
    }
    let api = if answer == "openai" {
        "chat-completions"
    } else {
        answer
    };
    // the message must not repeat the answer: a key may have been pasted here
    ProviderApi::parse(api).map_err(|_| "that is not one of the providers".to_string())
}

fn credentials(settings: &RunSettings, env: &dyn Fn(&str) -> Option<String>) -> Credentials {
    Credentials::of(settings.config_dir.as_deref(), env)
}

/// Runs `login` (also `serve-acp --login`), `logout` or `status`; the exit status.
pub(crate) fn run(options: &Options) -> i32 {
    let env = crate::cli::process_env;
    let done = match options.command.as_str() {
        "logout" => logout(options, &env),
        "status" => status_text(options, &env).map(|text| println!("{text}")),
        _ => login(options, &env),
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
        return Err("nothing was stored: the input ended (run this in a terminal)".into());
    }
    Ok(line.trim().to_string())
}

/// The key, typed without echo at a terminal; a line of the input elsewhere.
fn ask_key(question: &str) -> Result<Secret, String> {
    let key = if std::io::stdin().is_terminal() {
        eprint!("{question}");
        let _ = std::io::stderr().flush();
        let typed = rpassword::read_password();
        // the line the person ended is not shown either
        eprintln!();
        typed.map_err(|error| format!("nothing was stored: could not read the key: {error}"))?
    } else {
        ask(question)?
    };
    match key.trim() {
        "" => Err("nothing was stored: no key was given".into()),
        key => Ok(Secret::new(key.to_string())),
    }
}

fn login(options: &Options, env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    let settings = settings(options, env)?;
    let configured = settings.provider_api;
    let answer = ask(&format!(
        "Provider (openai, anthropic, gemini) [{}]: ",
        provider_name(configured.provider())
    ))?;
    let api = chosen(&answer, configured)?;
    // the endpoint of the settings is the configured provider's: a key of another provider is
    // neither sent there nor stored for it
    let same = provider_name(api.provider()) == provider_name(configured.provider());
    let base_url = if same {
        settings.base_url.clone()
    } else {
        ish_models::config::default_base_url_with(api.provider(), env)
    };
    let key = ask_key(&format!(
        "API key for {} (not shown): ",
        shown(api, &base_url)
    ))?;
    let (place, warning) = credentials(&settings, env).store(api.provider(), &base_url, &key)?;
    if let Some(warning) = warning {
        eprintln!("ish code: warning: {warning}");
    }
    eprintln!("Stored the key for {} in {place}.", shown(api, &base_url));
    if matches!(place, Place::File(_)) {
        eprintln!(
            "This is a file that only you can read, not a system credential store: programs you \
             run can read it."
        );
    }
    if !same {
        eprintln!(
            "Note: the settings use {}; run ish code with --provider-api {} to use this key.",
            shown(configured, &settings.base_url),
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
    let same = provider_name(api.provider()) == provider_name(settings.provider_api.provider());
    match &settings.api_key_env {
        Some(name) if same => vec![name.clone()],
        _ => ish_models::config::api_key_env_names(api.provider())
            .iter()
            .map(|name| name.to_string())
            .collect(),
    }
}

fn logout(options: &Options, env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    let settings = settings(options, env)?;
    let api = settings.provider_api;
    let whose = shown(api, &settings.base_url);
    let removed = credentials(&settings, env).remove(api.provider(), &settings.base_url)?;
    if removed.is_empty() {
        println!("No key for {whose} was stored (--provider-api and --base-url name another one).");
    }
    for place in removed {
        println!("Removed the key for {whose} from {place}.");
    }
    if let Some(KeySource::Variable(name)) = &settings.key_source {
        println!("Note: {name} is still set, and its key is used.");
    }
    Ok(())
}

/// The key stored for the settings' provider and address: where it is, without asking for the key.
pub(crate) fn stored(
    settings: &RunSettings,
    credentials: &Credentials,
) -> Result<Option<KeySource>, String> {
    let found = credentials.place(settings.provider_api.provider(), &settings.base_url)?;
    Ok(found.map(KeySource::Stored))
}

/// The key a run would use: a variable's, else the stored one, which is looked for only then.
fn source(
    settings: &RunSettings,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<KeySource>, String> {
    match &settings.key_source {
        Some(variable) => Ok(Some(variable.clone())),
        None => stored(settings, &credentials(settings, env)),
    }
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
    let used = source(&settings, env)?;
    let key = match &used {
        Some(source) => source.to_string(),
        None if needs_no_key(&settings) => "none (the endpoint may not need one)".into(),
        None => "none: set the provider's variable or run `ish code login`".into(),
    };
    let mut text = format!(
        "Provider: {}\nModel: {}\nAPI key: {key}",
        shown(settings.provider_api, &settings.base_url),
        settings.model
    );
    if matches!(used, Some(KeySource::Variable(_))) {
        // the variable is used whatever became of the store
        if let Ok(Some(stored)) = stored(&settings, &credentials(&settings, env)) {
            text.push_str(&format!("\nNot used: a key {stored}"));
        }
    }
    text.push_str(&listed(&credentials(&settings, env)));
    Ok(text)
}

/// Every key that is stored, also one of another provider or address: by name, never the key.
pub(crate) fn listed(credentials: &Credentials) -> String {
    let mut text = String::new();
    let mut list = |place: String, accounts: Vec<String>| {
        text.push_str(&format!("\nKeys in {place}:"));
        for account in accounts {
            text.push_str(&format!("\n  {account}"));
        }
    };
    let mut errors = Vec::new();
    match credentials.in_system() {
        Ok(None) => {}
        Ok(Some((name, accounts))) => list(format!("the {name}"), accounts),
        Err(error) => errors.push(error),
    }
    match credentials.in_file() {
        Ok(None) => {}
        Ok(Some((path, accounts))) => list(format!("the file {}", path.display()), accounts),
        Err(error) => errors.push(error),
    }
    for error in errors {
        text.push_str(&format!("\nNot used: {error}"));
    }
    text
}

/// Sets where the key of a run would come from, for the settings record; the key itself is not
/// kept. The error is why a stored one is not used.
pub(crate) fn find_key_source(
    settings: &mut RunSettings,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(), String> {
    settings.key_source = source(settings, env)?;
    Ok(())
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
        let whose = shown(settings.provider_api, &settings.base_url);
        match source(&settings, &env) {
            // the store has a key it does not give, or cannot say
            Err(error) => json!({"state": "unauthenticated", "accounts": [
                {"label": format!("API key for {whose}"), "description": error, "active": false}]}),
            Ok(Some(used)) => json!({"state": "authenticated", "accounts": [
                {"label": format!("API key for {whose}"), "description": used.to_string(),
                 "active": true}]}),
            Ok(None) if needs_no_key(&settings) => json!({"state": "not_required"}),
            Ok(None) => json!({"state": "unauthenticated"}),
        }
    }

    fn logout(&self) -> Result<(), String> {
        let env = |name: &str| (self.env)(name);
        let settings = settings(&self.options, &env)?;
        credentials(&settings, &env)
            .remove(settings.provider_api.provider(), &settings.base_url)
            .map(drop)
    }
}
