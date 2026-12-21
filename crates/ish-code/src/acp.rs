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
    ProcessJobs, SessionFactory, SessionHost, SessionHostConfig, SessionStore, TurnAgent, TurnBuild,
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
        self.options.flags.api_key_env.iter().cloned().collect()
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
}

fn host(options: &Options, env: EnvFn, store: SessionStore) -> SessionHost {
    let effort_values = [
        "default", "none", "off", "minimal", "low", "medium", "high", "xhigh", "max",
    ]
    .iter()
    .map(|v| json!(v))
    .collect();
    SessionHost::new(SessionHostConfig {
        store: Arc::new(store),
        factory: Arc::new(CodingSessionFactory {
            options: options.clone(),
            env,
            effort_values,
        }),
        jobs: ProcessJobs::new(),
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
