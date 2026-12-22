//! `ish code serve-acp`: the engine's ACP server (`ish_engine::acp`) over a session factory that builds the
//! `coding` preset's agent for each turn. Modes, config options, cancel, `session/load` and permission requests
//! (`ask` mode) are the session runtime's; this file only says how a turn's agent is made.

use crate::agent::{create_coding_agent, CodingAgentOptions};
use crate::cli::{agent_options, Options};
use crate::config::{validate_effort, RawFlags, RunSettings};
use crate::model::build_model;
use ish_data_plane::events::{ConfigOption, Mode, UiError, UiErrorCode};
use ish_engine::acp::{serve_acp, serve_acp_stdio, AcpError, AcpServerConfig};
use ish_engine::session::{
    SessionFactory, SessionHost, SessionHostConfig, SessionStore, SupervisedJobs, TurnAgent,
    TurnBuild,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

/// How the process environment is read (a test passes its own).
pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

struct CodingSessionFactory {
    options: Options,
    env: EnvFn,
    effort_values: Vec<Value>,
    /// The job controller every session's `bash` calls run under, followed by the host's job host.
    jobs: Option<ish_caps::jobs::JobController>,
}

fn invalid(message: impl Into<String>) -> UiError {
    UiError::new(UiErrorCode::InvalidRequest, message.into())
}

impl CodingSessionFactory {
    fn settings(
        &self,
        config: &std::collections::BTreeMap<String, Value>,
    ) -> Result<RunSettings, UiError> {
        let mut flags: RawFlags = self.options.flags.clone();
        if let Some(model) = config
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
        {
            flags.model = Some(model.to_string());
        }
        if let Some(effort) = config.get("effort").and_then(Value::as_str) {
            flags.effort = Some(effort.to_string());
        }
        let env = Arc::clone(&self.env);
        // Validate non-auth configuration first so invalid options report `invalid_request`
        // rather than `auth_required`.
        RunSettings::resolve(
            &flags,
            &move |name| env(name),
            std::path::Path::new("/"),
            false,
        )
        .map_err(invalid)?;
        let env = Arc::clone(&self.env);
        RunSettings::resolve(
            &flags,
            &move |name| env(name),
            std::path::Path::new("/"),
            true,
        )
        .map_err(|message| UiError::new(UiErrorCode::AuthRequired, message))
    }
}

impl SessionFactory for CodingSessionFactory {
    fn config_options(&self) -> Vec<ConfigOption> {
        let env = Arc::clone(&self.env);
        let current = RunSettings::resolve(
            &self.options.flags,
            &move |name| env(name),
            std::path::Path::new("/"),
            false,
        )
        .ok();
        // ACP config options are selects; the model id is fixed by `--model` / `ISH_MODEL`.
        vec![ConfigOption {
            key: "effort".into(),
            name: "Reasoning effort".into(),
            description: "Reasoning effort sent to the provider".into(),
            value_type: "enum".into(),
            value: json!(current
                .and_then(|s| s.effort)
                .unwrap_or_else(|| "default".into())),
            allowed_values: self.effort_values.clone(),
        }]
    }

    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let settings = self.settings(build.config)?;
        if let Some(effort) = settings.effort.as_deref() {
            validate_effort(settings.provider_api, effort).map_err(invalid)?;
        }
        let workspace = build
            .cwd
            .map(PathBuf::from)
            .unwrap_or_else(|| self.options.workspace.clone());
        // The session wraps the tools itself (mode availability and the `ask` permission pause), so the agent is
        // built as `auto`, or `readonly` which mounts only `read`, `grep` and `glob`.
        let mut options: CodingAgentOptions = agent_options(&self.options, &settings);
        options.mode = if build.mode == Mode::Readonly {
            "readonly"
        } else {
            "auto"
        }
        .into();
        options.session_id = Some(build.session_id.to_string());
        options.job_controller = self.jobs.clone();
        let agent =
            create_coding_agent(build_model(&settings), &workspace, options).map_err(invalid)?;
        let runner = agent.runner();
        let mut tools: Vec<_> = runner.tools.values().cloned().collect();
        tools.sort_by(|a, b| a.name().cmp(b.name()));
        Ok(TurnAgent {
            model: Arc::clone(&runner.model),
            tools,
            config: runner.config.clone(),
            system_prompt: Some(agent.system_prompt().to_string()),
        })
    }

    fn auth_env_names(&self) -> Vec<String> {
        let provider_text = self
            .options
            .flags
            .provider_api
            .clone()
            .or_else(|| (self.env)("ISH_PROVIDER_API").filter(|v| !v.is_empty()));
        let provider_api = provider_text
            .as_deref()
            .and_then(|v| crate::config::ProviderApi::parse(v).ok())
            .unwrap_or(crate::config::ProviderApi::ChatCompletions);
        let mut names: Vec<String> = ish_models::config::api_key_env_names(provider_api.provider())
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        if let Some(custom) = self
            .options
            .flags
            .api_key_env
            .clone()
            .or_else(|| (self.env)("ISH_API_KEY_ENV").filter(|v| !v.is_empty()))
        {
            if !names.contains(&custom) {
                names.push(custom);
            }
        }
        names
    }

    fn agent_info(&self) -> (String, String) {
        ("ish-code".into(), env!("CARGO_PKG_VERSION").into())
    }

    fn end_jobs_on_close(&self) -> bool {
        !matches!(
            self.options.flags.isolated,
            Some(crate::config::IsolatedFlag::Force | crate::config::IsolatedFlag::Detect)
        )
    }

    /// Removes the deleted session's stored tool-output folder. Kept when the session's
    /// background jobs outlive it (isolated), since their logs live there.
    fn session_deleted(&self, id: &str) {
        if self.end_jobs_on_close() {
            if let Err(error) = ish_caps::LocalSandbox::remove_session_output_dir(id) {
                eprintln!("ish code: could not remove the output folder of session {id}: {error}");
            }
        }
    }
}

/// Where the host's job controller keeps background logs: in ish's per-user temp folder, so users who share
/// a temp folder never share (or block) it.
fn jobs_dir() -> std::path::PathBuf {
    ish_caps::user_temp_dir("code-jobs")
}

fn host(options: &Options, env: EnvFn, store: SessionStore) -> SessionHost {
    let effort_values = [
        "default", "none", "off", "minimal", "low", "medium", "high", "xhigh", "max",
    ]
    .iter()
    .map(|v| json!(v))
    .collect();
    // One job controller for every session of this host: the host lists and ends each session's background
    // jobs through it and, after a restart, takes over the ones a session recorded.
    let isolated = matches!(
        options.flags.isolated,
        Some(crate::config::IsolatedFlag::Force | crate::config::IsolatedFlag::Detect)
    );
    let controller =
        ish_caps::jobs::JobController::new(ish_caps::jobs::JobsConfig::new(jobs_dir(), isolated));
    let jobs = SupervisedJobs::new();
    jobs.attach(&controller);
    SessionHost::new(SessionHostConfig {
        store: Arc::new(store),
        factory: Arc::new(CodingSessionFactory {
            options: options.clone(),
            env,
            effort_values,
            jobs: Some(controller),
        }),
        jobs,
    })
}

fn server_config(options: &Options, env: EnvFn, store: SessionStore) -> AcpServerConfig {
    let lookup = Arc::clone(&env);
    AcpServerConfig::new(host(options, env, store))
        .with_env_lookup(Arc::new(move |name| lookup(name)))
}

fn open_store(options: &Options) -> Result<SessionStore, String> {
    let path = match &options.flags.config_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
            dir.join("sessions.db")
        }
        None => ish_engine::session::default_store_path(),
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    SessionStore::open(&path).map_err(|e| format!("session store {}: {e}", path.display()))
}

/// Serves ACP on stdin and stdout until the client disconnects.
pub async fn serve_stdio(options: &Options) -> Result<(), String> {
    let store = open_store(options)?;
    let env: EnvFn = Arc::new(|name| std::env::var(name).ok());
    serve_acp_stdio(server_config(options, env, store))
        .await
        .map_err(|e| e.to_string())
}

/// Serves ACP on the given streams with an in-memory session store (tests drive this).
pub async fn serve<R, W>(
    reader: R,
    writer: W,
    options: &Options,
    env: EnvFn,
) -> Result<(), AcpError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let store = SessionStore::open_in_memory().expect("in-memory session store");
    serve_acp(reader, writer, server_config(options, env, store)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::parse_options_from;

    fn env_of(pairs: &[(&str, &str)]) -> EnvFn {
        let map: std::collections::BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Arc::new(move |name| map.get(name).cloned())
    }

    /// The jobs folder is this user's own: `<temp>/ish-<uid>/…` on Unix (Windows' temp folder is per-user).
    #[test]
    fn the_jobs_folder_is_in_the_per_user_temp_folder() {
        let dir = jobs_dir();
        #[cfg(unix)]
        {
            // `<temp>/ish-<uid>/code-jobs`
            let root = dir.parent().unwrap();
            let uid = root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .strip_prefix("ish-")
                .map(str::to_owned);
            assert!(
                root.parent() == Some(std::env::temp_dir().as_path())
                    && uid.is_some_and(|u| !u.is_empty() && u.chars().all(|c| c.is_ascii_digit())),
                "{}",
                dir.display()
            );
        }
        #[cfg(windows)]
        assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
        assert_eq!(dir, ish_caps::user_temp_dir("code-jobs"));
    }

    #[test]
    fn auth_env_names_includes_provider_defaults_and_custom_env() {
        let options = parse_options_from(
            [
                "serve-acp",
                "--provider-api",
                "anthropic",
                "--api-key-env",
                "MY_KEY",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .unwrap();
        let factory = CodingSessionFactory {
            options,
            env: env_of(&[]),
            effort_values: Vec::new(),
            jobs: None,
        };
        let names = factory.auth_env_names();
        assert!(names.iter().any(|n| n == "ANTHROPIC_API_KEY"), "{names:?}");
        assert!(names.iter().any(|n| n == "MY_KEY"), "{names:?}");

        let default_options =
            parse_options_from(["serve-acp"].into_iter().map(str::to_string)).unwrap();
        let default_factory = CodingSessionFactory {
            options: default_options,
            env: env_of(&[("ISH_API_KEY_ENV", "ENV_CUSTOM_KEY")]),
            effort_values: Vec::new(),
            jobs: None,
        };
        let default_names = default_factory.auth_env_names();
        assert!(
            default_names.iter().any(|n| n == "OPENAI_API_KEY"),
            "{default_names:?}"
        );
        assert!(
            default_names.iter().any(|n| n == "ENV_CUSTOM_KEY"),
            "{default_names:?}"
        );
    }

    #[test]
    fn settings_reports_invalid_request_on_bad_effort_not_auth_required() {
        let options = parse_options_from(
            ["serve-acp", "--provider-api", "anthropic"]
                .into_iter()
                .map(str::to_string),
        )
        .unwrap();
        let factory = CodingSessionFactory {
            options,
            env: env_of(&[]),
            effort_values: Vec::new(),
            jobs: None,
        };
        let mut bad_effort = std::collections::BTreeMap::new();
        bad_effort.insert("effort".into(), json!("extreme"));
        let err = factory.settings(&bad_effort).unwrap_err();
        assert_eq!(err.code, UiErrorCode::InvalidRequest);

        let empty = std::collections::BTreeMap::new();
        let auth_err = factory.settings(&empty).unwrap_err();
        assert_eq!(auth_err.code, UiErrorCode::AuthRequired);
    }

    /// A readonly session builds a new agent for each turn: a path stored in turn 1 is readable in
    /// turn 2.
    #[tokio::test]
    async fn a_readonly_session_reads_in_turn_two_an_output_stored_in_turn_one() {
        let unique = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let workspace = std::env::temp_dir().join(format!("ish-acp-ws-{unique}"));
        std::fs::create_dir_all(&workspace).unwrap();
        let wide: Vec<String> = (1..=150)
            .map(|i| format!("wide {i:03} {}", "y".repeat(300)))
            .collect();
        std::fs::write(workspace.join("wide.txt"), wide.join("\n") + "\n").unwrap();
        let options = parse_options_from(["serve-acp"].into_iter().map(str::to_string)).unwrap();
        let factory = CodingSessionFactory {
            options,
            env: env_of(&[("OPENAI_API_KEY", "fake-key-for-the-test")]),
            effort_values: Vec::new(),
            jobs: None,
        };
        let session_id = format!("acp-test-{unique}");
        let config = std::collections::BTreeMap::new();
        let cwd = workspace.to_string_lossy().into_owned();
        let turn = || {
            factory
                .build_turn(&TurnBuild {
                    session_id: &session_id,
                    mode: Mode::Readonly,
                    config: &config,
                    cwd: Some(&cwd),
                    agent: None,
                    client: None,
                })
                .unwrap()
        };
        let tool = |agent: &TurnAgent, name: &str| {
            agent
                .tools
                .iter()
                .find(|t| t.name() == name)
                .unwrap()
                .clone()
        };
        let first = turn();
        let capped = tool(&first, "grep")
            .call(json!({"pattern": "wide", "path": "wide.txt"}))
            .await
            .unwrap();
        let path = capped
            .split("full output: ")
            .nth(1)
            .and_then(|rest| rest.split(" — use").next())
            .unwrap_or_else(|| panic!("no stored path in: {capped}"))
            .to_string();
        let second = turn();
        let text = tool(&second, "read")
            .call(json!({"path": path}))
            .await
            .unwrap_or_else(|e| panic!("turn 2 could not read {path}: {e}"));
        assert!(text.contains("wide 100"), "{text}");
        let folder = std::path::Path::new(&path).parent().unwrap().to_path_buf();
        let _ = std::fs::remove_dir_all(folder);
        let _ = std::fs::remove_dir_all(workspace);
    }
}
