//! Configuration of a headless `ish code` run: every flag and its `ISH_*` variable (the flag wins), validation, the
//! `--isolated` check and the model-limits lookup.

use crate::credentials::{Credentials, Place, Secret};
use ish_caps::confine::SandboxMode;
use std::path::{Path, PathBuf};

/// Provider wire API (`--provider-api`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderApi {
    ChatCompletions,
    Responses,
    Anthropic,
    Gemini,
}

/// The variables that hold a key for the provider the flags or `ISH_PROVIDER_API` name.
pub(crate) fn auth_env_names(
    flags: &RawFlags,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    let chosen = pick(&flags.provider_api, env, "ISH_PROVIDER_API");
    let chosen = chosen.and_then(|name| ProviderApi::parse(&name).ok());
    let provider = chosen.unwrap_or(ProviderApi::ChatCompletions).provider();
    let names = ish_models::config::api_key_env_names(provider);
    let mut names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
    if let Some(custom) = pick(&flags.api_key_env, env, "ISH_API_KEY_ENV") {
        if !names.contains(&custom) {
            names.push(custom);
        }
    }
    names
}

/// What a session and a headless run both hide: the key in use, `used`, and those in the variables of every provider,
/// each with the forms it takes in a request to `base_url`.
pub(crate) fn known_secrets(
    flags: &RawFlags,
    env: &dyn Fn(&str) -> Option<String>,
    base_url: &str,
    used: Option<&str>,
) -> Vec<String> {
    let mut names = auth_env_names(flags, env);
    for provider in ProviderApi::ALL.map(ProviderApi::provider) {
        let others = ish_models::config::api_key_env_names(provider);
        names.extend(others.iter().map(|name| name.to_string()));
    }
    names.sort_unstable();
    names.dedup();
    let mut keys: Vec<String> = names.iter().filter_map(|name| env(name)).collect();
    keys.extend(used.map(str::to_string));
    keys.iter()
        .flat_map(|key| ish_models::transport::request_secrets(base_url, key, &Default::default()))
        .collect()
}

impl ProviderApi {
    const ALL: [Self; 4] = [
        Self::ChatCompletions,
        Self::Responses,
        Self::Anthropic,
        Self::Gemini,
    ];

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "chat-completions" => Ok(Self::ChatCompletions),
            "responses" => Ok(Self::Responses),
            "anthropic" => Ok(Self::Anthropic),
            "gemini" => Ok(Self::Gemini),
            other => Err(format!(
                "--provider-api '{other}' is not accepted; choose chat-completions, responses, anthropic or gemini"
            )),
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat-completions",
            Self::Responses => "responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }
    /// The provider name `ish-models` uses.
    pub fn provider(self) -> &'static str {
        match self {
            Self::ChatCompletions => "openai_chat",
            Self::Responses => "openai_responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }
}

/// How `--isolated` was requested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsolatedFlag {
    Off,
    /// `--isolated`: accepted only when a container marker is found.
    Detect,
    /// `--isolated=force`: for VMs the markers cannot detect.
    Force,
}

/// The flags of one invocation, before the environment is applied.
#[derive(Clone, Debug, Default)]
pub struct RawFlags {
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub provider_api: Option<String>,
    pub effort: Option<String>,
    /// The other models a session may be switched to (`--models`, repeatable).
    pub models: Vec<String>,
    pub context_window: Option<String>,
    pub max_output_tokens: Option<String>,
    pub images: Option<String>,
    pub config_dir: Option<PathBuf>,
    pub isolated: Option<IsolatedFlag>,
    pub sandbox: Option<String>,
    pub sandbox_image: Option<String>,
    pub trajectory: Option<PathBuf>,
    pub log_dir: Option<PathBuf>,
}

/// Where the provider key of a run comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeySource {
    Variable(String),
    Stored(Place),
}

impl std::fmt::Display for KeySource {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Variable(name) => write!(out, "the variable {name}"),
            Self::Stored(place) => write!(out, "stored by `ish code login` in {place}"),
        }
    }
}

/// Where a model limit came from (reported in the settings record).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitSource {
    Caller,
    Table,
    Unknown,
}

impl LimitSource {
    pub fn name(self) -> &'static str {
        match self {
            Self::Caller => "caller",
            Self::Table => "table",
            Self::Unknown => "unknown",
        }
    }
}

/// Resolved configuration.
#[derive(Clone, Debug)]
pub struct RunSettings {
    pub model: String,
    pub provider_api: ProviderApi,
    pub provider_api_explicit: bool,
    pub base_url: String,
    pub base_url_explicit: bool,
    pub api_key_env: Option<String>,
    pub api_key: Secret,
    /// Where `api_key` was taken from; `None` when there is none, or it was not looked up.
    pub key_source: Option<KeySource>,
    /// The other models a session may be switched to (`--models` / `ISH_MODELS`).
    pub models: Vec<String>,
    /// `None`: no effort field is sent.
    pub effort: Option<String>,
    /// The window in force: the caller's, else the model-limits table's, else unknown.
    pub context_window: Option<usize>,
    pub context_window_source: LimitSource,
    /// The reply limit in force (same order). Only the caller's value is sent to the model; the model layer applies
    /// the table itself.
    pub max_output_tokens: Option<u32>,
    pub max_output_tokens_source: LimitSource,
    pub images: bool,
    pub images_source: LimitSource,
    /// What the caller set (flags and variables), as the model is configured with it.
    pub caller_context_window: Option<usize>,
    pub caller_max_output_tokens: Option<u32>,
    pub caller_images: Option<bool>,
    pub config_dir: Option<PathBuf>,
    pub isolated: bool,
    /// What the caller chose; `None`: the default of the command ([`crate::cli::sandbox_mode`]).
    pub sandbox: Option<ish_caps::confine::SandboxMode>,
    /// The container `sandbox` asks for.
    pub container: Option<crate::container::Wanted>,
    pub trajectory: Option<PathBuf>,
    pub log_dir: Option<PathBuf>,
}

/// Limits of a model the caller did not give: the table built into ish-models (no network); none when unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModelLimits {
    pub context_window: Option<usize>,
    pub max_output_tokens: Option<u32>,
    pub images: Option<bool>,
}

/// The built-in table's entry for a model id. Unknown stays unknown.
pub fn known_model_limits(model: &str) -> ModelLimits {
    match ish_models::limits::lookup(model) {
        Some(entry) => ModelLimits {
            context_window: entry.context_window.map(|w| w as usize),
            max_output_tokens: entry.reply_limit,
            images: Some(entry.vision),
        },
        None => ModelLimits::default(),
    }
}

/// Checks an effort string for the chosen provider API (the rule of ish-models). `default` and an empty value
/// send no effort field.
pub fn validate_effort(api: ProviderApi, effort: &str) -> Result<Option<String>, String> {
    let effort = effort.trim();
    if effort.is_empty() || effort == "default" {
        return Ok(None);
    }
    ish_models::effort::validate(api.provider(), effort)?;
    Ok(Some(effort.to_string()))
}

fn parse_positive(name: &str, value: &str) -> Result<u64, String> {
    value
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("{name} must be a positive integer, got '{value}'"))
}

/// `ISH_*` variable of each flag.
fn pick(flag: &Option<String>, env: &dyn Fn(&str) -> Option<String>, var: &str) -> Option<String> {
    flag.clone()
        .or_else(|| env(var).filter(|value| !value.is_empty()))
}

/// The folder of `--config-dir`, else of `ISH_CONFIG_DIR`.
pub(crate) fn config_dir(raw: &RawFlags, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let named = || env("ISH_CONFIG_DIR").filter(|value| !value.is_empty());
    raw.config_dir
        .clone()
        .or_else(|| named().map(PathBuf::from))
}

impl RunSettings {
    /// Resolves flags over variables over built-in knowledge. `env` reads one variable; `root` is the filesystem root
    /// the `--isolated` markers are looked for under (`/` in production).
    pub fn resolve(
        raw: &RawFlags,
        env: &dyn Fn(&str) -> Option<String>,
        root: &Path,
        require_key: bool,
    ) -> Result<Self, String> {
        let model = pick(&raw.model, env, "ISH_MODEL")
            .or_else(|| env("OPENAI_MODEL").filter(|v| !v.is_empty()))
            .or_else(|| env("AZURE_AI_MODEL").filter(|v| !v.is_empty()))
            .unwrap_or_else(|| "gpt-4o-mini".into());
        // ish-setting: wire_api
        let provider_text = pick(&raw.provider_api, env, "ISH_PROVIDER_API");
        let provider_api_explicit = provider_text.is_some();
        let provider_api = match provider_text {
            Some(text) => ProviderApi::parse(&text)?,
            None => ProviderApi::ChatCompletions,
        };
        // ish-setting: base_url
        let base_text = pick(&raw.base_url, env, "ISH_BASE_URL");
        let base_url_explicit = base_text.is_some();
        let base_url = match base_text {
            Some(url) => url.trim_end_matches('/').to_string(),
            None => ish_models::config::default_base_url_with(provider_api.provider(), env),
        };
        // ish-setting: api_key_env
        let api_key_env = pick(&raw.api_key_env, env, "ISH_API_KEY_ENV");
        let mut api_key = match api_key_env.as_deref() {
            Some(name) => env(name).filter(|v| !v.is_empty()).unwrap_or_default(),
            None => ish_models::config::default_api_key_with(provider_api.provider(), env),
        };
        // ish-setting: key_source
        let mut key_source = (!api_key.is_empty()).then(|| {
            KeySource::Variable(match api_key_env.as_deref() {
                Some(name) => name.to_string(),
                None => ish_models::config::api_key_env_names(provider_api.provider())
                    .iter()
                    .find(|name| env(name).is_some_and(|value| value == api_key))
                    .map(|name| name.to_string())
                    .unwrap_or_default(),
            })
        });
        // A key of `ish code login` comes after the variables, and is read only for a run.
        if require_key && api_key.is_empty() {
            let config_dir = raw.config_dir.as_deref();
            let stored =
                Credentials::of(config_dir, env).read(provider_api.provider(), &base_url)?;
            if let Some((key, place)) = stored {
                api_key = key.to_string();
                key_source = Some(KeySource::Stored(place));
            }
        }
        if require_key && api_key.is_empty() {
            if let Some(name) = api_key_env.as_deref() {
                return Err(format!(
                    "--api-key-env names {name}, which is not set (the key itself is never a flag); \
                     set it, or run `ish code login`"
                ));
            }
            if let Some(error) = ish_models::config::missing_api_key_error(
                provider_api.provider(),
                &base_url,
                &api_key,
            ) {
                return Err(format!("{error}, or run `ish code login`"));
            }
        }
        // ish-setting: effort
        let effort = match pick(&raw.effort, env, "ISH_EFFORT") {
            Some(text) => validate_effort(provider_api, &text)?,
            None => None,
        };
        // ish-setting: context_window
        // ish-setting: max_output_tokens
        // ish-setting: images
        let table = known_model_limits(&model);
        let caller_context_window = match pick(&raw.context_window, env, "ISH_CONTEXT_WINDOW") {
            Some(text) => {
                let window = parse_positive("--context-window", &text)?;
                let least = ish_models::reply_limit::MIN_CONTEXT_WINDOW;
                if window < least {
                    return Err(format!(
                        "--context-window must be at least {least}, got '{text}': a smaller window leaves no room \
                         for a reply"
                    ));
                }
                Some(window as usize)
            }
            None => None,
        };
        let (context_window, context_window_source) =
            match caller_context_window.map(|w| (Some(w), LimitSource::Caller)) {
                Some(found) => found,
                None => match table.context_window {
                    Some(window) => (Some(window), LimitSource::Table),
                    None => (None, LimitSource::Unknown),
                },
            };
        let caller_max_output_tokens =
            match pick(&raw.max_output_tokens, env, "ISH_MAX_OUTPUT_TOKENS") {
                Some(text) => {
                    let value = parse_positive("--max-output-tokens", &text)?;
                    Some(
                        u32::try_from(value)
                            .map_err(|_| "--max-output-tokens must fit in 32 bits".to_string())?,
                    )
                }
                None => None,
            };
        let (max_output_tokens, max_output_tokens_source) = match caller_max_output_tokens {
            Some(value) => (Some(value), LimitSource::Caller),
            None => match table.max_output_tokens {
                Some(limit) => (Some(limit), LimitSource::Table),
                None => (None, LimitSource::Unknown),
            },
        };
        // ish-setting: models
        let listed = if raw.models.is_empty() {
            pick(&None, env, "ISH_MODELS").into_iter().collect()
        } else {
            raw.models.clone()
        };
        let models = listed
            .iter()
            .flat_map(|ids| ids.split(','))
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect();
        let caller_images = match pick(&raw.images, env, "ISH_IMAGES").as_deref() {
            Some("on") => Some(true),
            Some("off") => Some(false),
            Some(other) => return Err(format!("--images must be on or off, got '{other}'")),
            None => None,
        };
        let (images, images_source) = match caller_images {
            Some(on) => (on, LimitSource::Caller),
            None => match table.images {
                Some(images) => (images, LimitSource::Table),
                None => (false, LimitSource::Unknown),
            },
        };
        // ish-setting: isolated
        let isolated = match raw.isolated.unwrap_or(IsolatedFlag::Off) {
            IsolatedFlag::Off => false,
            IsolatedFlag::Force => true,
            IsolatedFlag::Detect => {
                if detect_isolation_marker(root).is_none() {
                    return Err("--isolated was given but no container marker was found (/.dockerenv, /run/.containerenv, or a docker, containerd, kubepods or podman cgroup path); use --isolated=force inside a VM ish cannot detect".into());
                }
                true
            }
        };
        // ish-setting: sandbox
        // An application's own sandbox comes from the application, never from here.
        let modes = SandboxMode::ALL
            .iter()
            .filter(|mode| **mode != SandboxMode::App);
        let sandbox = match pick(&raw.sandbox, env, "ISH_SANDBOX") {
            Some(text) => Some(
                *modes
                    .clone()
                    .find(|mode| mode.as_str() == text)
                    .ok_or_else(|| {
                        let known: Vec<_> = modes.map(|mode| mode.as_str()).collect();
                        format!(
                            "--sandbox must be one of {}, got '{text}'",
                            known.join(", ")
                        )
                    })?,
            ),
            None => None,
        };
        // ish-setting: sandbox_image
        let image = pick(&raw.sandbox_image, env, "ISH_SANDBOX_IMAGE");
        let container = crate::container::Wanted::of(sandbox, image)?;
        let trajectory = pick(
            &raw.trajectory
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            env,
            "ISH_TRAJECTORY",
        )
        .map(PathBuf::from);
        let log_dir = pick(
            &raw.log_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            env,
            "ISH_LOG_DIR",
        )
        .map(PathBuf::from);
        let config_dir = config_dir(raw, env);
        Ok(Self {
            model,
            provider_api,
            provider_api_explicit,
            base_url,
            base_url_explicit,
            api_key_env,
            api_key: Secret::new(api_key),
            key_source,
            models,
            effort,
            context_window,
            context_window_source,
            max_output_tokens,
            max_output_tokens_source,
            images,
            images_source,
            caller_context_window,
            caller_max_output_tokens,
            caller_images,
            config_dir,
            isolated,
            sandbox,
            container,
            trajectory,
            log_dir,
        })
    }
}

impl RunSettings {
    /// These settings for a session switched to another model than the one they were given for.
    /// The caller's window, reply limit and image flag describe that model: what the table knows
    /// about this one wins over them, and they stay where it knows nothing.
    pub fn for_other_model(mut self) -> Self {
        let table = known_model_limits(&self.model);
        if table.context_window.is_some() {
            self.caller_context_window = None;
            self.context_window = table.context_window;
            self.context_window_source = LimitSource::Table;
        }
        if table.max_output_tokens.is_some() {
            self.caller_max_output_tokens = None;
            self.max_output_tokens = table.max_output_tokens;
            self.max_output_tokens_source = LimitSource::Table;
        }
        if let Some(images) = table.images {
            self.caller_images = None;
            self.images = images;
            self.images_source = LimitSource::Table;
        }
        self
    }
}

/// The marker that shows the process runs in a container, looked for under `root`.
pub fn detect_isolation_marker(root: &Path) -> Option<&'static str> {
    if root.join(".dockerenv").exists() {
        return Some("/.dockerenv");
    }
    if root.join("run/.containerenv").exists() {
        return Some("/run/.containerenv");
    }
    for cgroup in ["proc/1/cgroup", "proc/self/cgroup"] {
        if let Ok(text) = std::fs::read_to_string(root.join(cgroup)) {
            let lower = text.to_ascii_lowercase();
            if ["docker", "containerd", "kubepods", "podman"]
                .iter()
                .any(|name| lower.contains(name))
            {
                return Some("cgroup path");
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn effort_is_checked_per_provider_api() {
        assert_eq!(
            validate_effort(ProviderApi::ChatCompletions, "extreme").unwrap(),
            Some("extreme".into())
        );
        assert_eq!(
            validate_effort(ProviderApi::Responses, "anything").unwrap(),
            Some("anything".into())
        );
        for api in [ProviderApi::Anthropic, ProviderApi::Gemini] {
            let error = validate_effort(api, "extreme").unwrap_err();
            assert!(
                error.contains("extreme") && error.contains("xhigh"),
                "{error}"
            );
            assert_eq!(validate_effort(api, "high").unwrap(), Some("high".into()));
            assert_eq!(validate_effort(api, "default").unwrap(), None);
        }
    }

    #[test]
    fn flag_wins_over_variable() {
        let env = env_of(&[
            ("ISH_MODEL", "from-env"),
            ("ISH_BASE_URL", "http://127.0.0.1:1/v1"),
            ("ISH_EFFORT", "low"),
            ("ISH_CONTEXT_WINDOW", "1000"),
        ]);
        let raw = RawFlags {
            model: Some("from-flag".into()),
            context_window: Some("2000".into()),
            ..RawFlags::default()
        };
        let s = RunSettings::resolve(&raw, &env, Path::new("/nonexistent"), true).unwrap();
        assert_eq!(s.model, "from-flag");
        assert_eq!(s.context_window, Some(2000));
        assert_eq!(s.effort.as_deref(), Some("low"));
        assert_eq!(s.base_url, "http://127.0.0.1:1/v1");
        assert_eq!(s.context_window_source, LimitSource::Caller);
    }

    #[test]
    fn unknown_limits_stay_unknown() {
        let env = env_of(&[("ISH_BASE_URL", "http://127.0.0.1:1/v1")]);
        let raw = RawFlags {
            model: Some("no-such-model-xyz".into()),
            ..RawFlags::default()
        };
        let s = RunSettings::resolve(&raw, &env, Path::new("/nonexistent"), true).unwrap();
        assert_eq!(s.context_window, None);
        assert_eq!(s.max_output_tokens, None);
        assert!(!s.images);
        assert_eq!(s.context_window_source, LimitSource::Unknown);
        assert_eq!(s.trajectory, None);
        assert_eq!(s.log_dir, None);
    }

    #[test]
    fn caller_then_table_then_unknown() {
        let env = env_of(&[("ISH_BASE_URL", "http://127.0.0.1:1/v1")]);
        // Whatever the built-in table knows about this model is used when the caller says nothing,
        // and the caller's value wins over it.
        let raw = RawFlags {
            model: Some("gpt-4o-mini".into()),
            ..RawFlags::default()
        };
        let table = known_model_limits("gpt-4o-mini");
        let s = RunSettings::resolve(&raw, &env, Path::new("/nonexistent"), true).unwrap();
        assert_eq!(s.context_window, table.context_window);
        assert_eq!(s.caller_context_window, None);
        let raw = RawFlags {
            model: Some("gpt-4o-mini".into()),
            context_window: Some("1234".into()),
            max_output_tokens: Some("99".into()),
            images: Some("on".into()),
            ..RawFlags::default()
        };
        let s = RunSettings::resolve(&raw, &env, Path::new("/nonexistent"), true).unwrap();
        assert_eq!(
            (s.context_window, s.caller_context_window),
            (Some(1234), Some(1234))
        );
        assert_eq!(s.max_output_tokens, Some(99));
        assert!(s.images && s.caller_images == Some(true));
        assert_eq!(s.images_source, LimitSource::Caller);
    }

    #[test]
    fn the_callers_limits_are_not_put_on_another_model_the_table_knows() {
        let env = env_of(&[("ISH_BASE_URL", "http://127.0.0.1:1/v1")]);
        let of = |model: &str| {
            let raw = RawFlags {
                model: Some(model.into()),
                context_window: Some("1234".into()),
                max_output_tokens: Some("99".into()),
                images: Some("off".into()),
                ..RawFlags::default()
            };
            RunSettings::resolve(&raw, &env, Path::new("/nonexistent"), false)
                .unwrap()
                .for_other_model()
        };
        let table = known_model_limits("gpt-4o-mini");
        assert!(table.context_window.is_some());
        let known = of("gpt-4o-mini");
        assert_eq!(known.context_window, table.context_window);
        assert_eq!(known.caller_context_window, None);
        assert_eq!(known.max_output_tokens, table.max_output_tokens);
        assert_eq!(Some(known.images), table.images);
        let unknown = of("no-such-model-xyz");
        assert_eq!(unknown.context_window, Some(1234));
        assert_eq!(unknown.caller_max_output_tokens, Some(99));
    }

    #[test]
    fn isolated_markers_and_force() {
        let root = std::env::temp_dir().join(format!("ish-iso-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("run")).unwrap();
        std::fs::create_dir_all(root.join("proc/1")).unwrap();
        let env = env_of(&[("ISH_BASE_URL", "http://127.0.0.1:1/v1")]);
        let isolated = RawFlags {
            isolated: Some(IsolatedFlag::Detect),
            ..RawFlags::default()
        };
        assert!(RunSettings::resolve(&isolated, &env, &root, true).is_err());
        let forced = RawFlags {
            isolated: Some(IsolatedFlag::Force),
            ..RawFlags::default()
        };
        let s = RunSettings::resolve(&forced, &env, &root, true).unwrap();
        assert!(s.isolated);
        assert_eq!((s.trajectory, s.log_dir), (None, None));
        for (marker, setup) in [
            ("dockerenv", ".dockerenv"),
            ("containerenv", "run/.containerenv"),
        ] {
            std::fs::write(root.join(setup), "").unwrap();
            assert!(
                RunSettings::resolve(&isolated, &env, &root, true).is_ok(),
                "{marker}"
            );
            std::fs::remove_file(root.join(setup)).unwrap();
            assert!(
                RunSettings::resolve(&isolated, &env, &root, true).is_err(),
                "{marker}"
            );
        }
        for name in ["docker", "containerd", "kubepods", "podman"] {
            std::fs::write(
                root.join("proc/1/cgroup"),
                format!("0::/system.slice/{name}-abc.scope\n"),
            )
            .unwrap();
            assert!(
                RunSettings::resolve(&isolated, &env, &root, true).is_ok(),
                "{name}"
            );
        }
        std::fs::write(root.join("proc/1/cgroup"), "0::/user.slice\n").unwrap();
        assert!(RunSettings::resolve(&isolated, &env, &root, true).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
