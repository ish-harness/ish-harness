//! `ish code run` (headless) and `ish code settings`.
//!
//! No prompts or approvals, every tool auto-runs, `@path` mentions are not expanded, and nothing but the model is
//! contacted. The run ends with a one-line JSON result and an exit status (listed in `docs/coding-cli/headless-and-ci.md`).

use crate::cli::{agent_options, process_env, Options, VERSION};
use crate::config::RunSettings;
use crate::{
    agent::{create_coding_agent, permission_mode},
    model::build_model,
};
use ish_data_plane::redact::Redactor;
use ish_data_plane::types::StreamEvent;
use ish_engine::atif::{final_metrics, write_atomic, TrajectoryWriter};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

// ish-setting: exit_status
pub const EXIT_FINISHED: i32 = 0;
/// The run failed for a reason that is neither the provider's nor the configuration's: a tool
/// the loop could not run, the `--db` store, a budget or guardrail stop.
pub const EXIT_RUN_FAILED: i32 = 1;
pub const EXIT_CONFIG: i32 = 2;
pub const EXIT_PROVIDER: i32 = 3;
pub const EXIT_CONTEXT_OVERFLOW: i32 = 4;
pub const EXIT_INTERRUPTED: i32 = 130;

// ish-setting: headless
// ish-setting: network
// ish-setting: result
// ish-setting: log_dir
// ish-setting: config_dir

/// What went wrong, as the JSON result reports it.
struct Failure {
    code: &'static str,
    message: String,
    exit: i32,
}

/// What went wrong in a run the engine ended with an error, by the error's kind (never by its text).
fn classify_run_error(error: &ish_engine::CoreRunnerError) -> Failure {
    use ish_engine::CoreRunnerError as E;
    use ish_models::ModelError as M;
    let (code, exit) = match error {
        E::ContextOverflow(_) => ("context_overflow", EXIT_CONTEXT_OVERFLOW),
        // A model call's failure is the failure that ended it, whatever attempts were billed before.
        E::ModelFailure(failure) => match failure.cause() {
            M::ContextOverflow(_) | M::RoomTooSmall { .. } => {
                ("context_overflow", EXIT_CONTEXT_OVERFLOW)
            }
            M::MissingCredential { .. } => ("auth_required", EXIT_CONFIG),
            M::Configuration(_) => ("configuration_error", EXIT_CONFIG),
            _ => ("provider_error", EXIT_PROVIDER),
        },
        E::RequestConfiguration(_)
        | E::CostConfiguration(_)
        | E::StructuredOutputConfiguration(_)
        | E::InvalidHistory(_)
        | E::InvalidPromptImage { .. } => ("configuration_error", EXIT_CONFIG),
        E::Trace(_) | E::SessionHistory(_) | E::Checkpoint(_) => ("storage_error", EXIT_RUN_FAILED),
        // No engine, or one that cannot start the image: the setup, not a tool.
        E::SandboxUnavailable(_) => ("sandbox_unavailable", EXIT_CONFIG),
        E::ToolExecution(_)
        | E::ToolDispatch(_)
        | E::SourceRegisterResolution(_)
        | E::HostHandleAccess(_)
        | E::SecurityPolicyViolation(_)
        | E::DataPlane(_)
        | E::ApprovalRequired(_) => ("tool_error", EXIT_RUN_FAILED),
        E::BudgetExceeded(_) => ("budget_exceeded", EXIT_RUN_FAILED),
        E::GuardrailViolation(_) => ("guardrail_violation", EXIT_RUN_FAILED),
        // What the provider billed could not be accounted for, or its answer does not fit the schema.
        E::ModelUsage(_) | E::StructuredOutput(_) => ("provider_error", EXIT_PROVIDER),
        // A failure of the run loop itself or of a hook in it: not the provider's.
        E::LifecycleHook(_) | E::Other(_) => ("internal_error", EXIT_RUN_FAILED),
    };
    Failure {
        code,
        message: error.to_string(),
        exit,
    }
}

/// The status `run` exits with for this failure: the other commands exit with the same.
pub(crate) fn exit_status_of(error: &ish_engine::CoreRunnerError) -> i32 {
    classify_run_error(error).exit
}

/// The stop reason and the failure of a run that returned `outcome` (its stop reason, or why it
/// failed).
fn settle(
    outcome: Result<Option<&str>, Failure>,
    was_interrupted: bool,
) -> (String, Option<Failure>) {
    match outcome {
        Ok(stop) => {
            let stop = stop.unwrap_or("end_turn");
            let cut = matches!(stop, "cancelled" | "interrupted");
            (
                stop.to_string(),
                (cut && was_interrupted).then(interrupted_failure),
            )
        }
        Err(_) if was_interrupted => ("cancelled".into(), Some(interrupted_failure())),
        Err(error) => (error.code.to_string(), Some(error)),
    }
}

/// Whether the run that has just returned was interrupted, then the clean-up after it: a signal
/// that comes while cleaning up interrupts nothing of the run.
async fn flag_then_clean_up<T>(
    interrupted: &AtomicBool,
    clean_up: impl std::future::Future<Output = T>,
) -> (bool, T) {
    let was_interrupted = interrupted.load(Ordering::SeqCst);
    (was_interrupted, clean_up.await)
}

/// What `work` answers; `None` when `stop` is cancelled first, and `work` is dropped.
pub(crate) async fn until_stopped<T>(
    stop: &CancellationToken,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = stop.cancelled() => None,
        answer = work => Some(answer),
    }
}

fn interrupted_failure() -> Failure {
    Failure {
        code: "interrupted",
        message: "interrupted by a signal".into(),
        exit: EXIT_INTERRUPTED,
    }
}

fn failure_result(code: &str, message: &str, exit: i32) -> Value {
    json!({
        "answer": "",
        "stop_reason": Value::Null,
        "turns": 0,
        "usage": {"prompt_tokens": 0, "completion_tokens": 0, "reasoning_tokens": 0, "total_tokens": 0, "cost_usd": 0.0,
            "cost_is_estimate": true, "cost_estimate_complete": true},
        "tool_calls": 0,
        "background_jobs": [],
        "warnings": [],
        "duration_ms": 0,
        "error": {"code": code, "message": message},
        "exit_status": exit,
        "version": VERSION,
    })
}

/// Emits the one-line JSON result: stdout in JSON mode; in text mode `<log dir>/result.json`, or with no log dir the
/// last line on stderr. The file is written in either mode when there is a log dir.
fn emit_result(result: &Value, json_mode: bool, log_dir: Option<&Path>) {
    let line = ish_engine::atif::encode(result);
    let mut wrote_file = false;
    if let Some(dir) = log_dir {
        wrote_file = write_atomic(&dir.join("result.json"), format!("{line}\n").as_bytes()).is_ok();
    }
    if json_mode {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    } else if !wrote_file {
        let mut err = std::io::stderr().lock();
        let _ = writeln!(err, "{line}");
        let _ = err.flush();
    }
}

fn report_failure(failure: &Failure, json_mode: bool, log_dir: Option<&Path>) -> i32 {
    report_failure_after(failure, &[], json_mode, log_dir)
}

/// [`report_failure`] once the run's set-up has warned about something.
fn report_failure_after(
    failure: &Failure,
    warnings: &[String],
    json_mode: bool,
    log_dir: Option<&Path>,
) -> i32 {
    eprintln!("ish code: {}", failure.message);
    let mut result = failure_result(failure.code, &failure.message, failure.exit);
    result["warnings"] = json!(warnings);
    emit_result(&result, json_mode, log_dir);
    failure.exit
}

/// A usage error found while parsing the arguments of `run` (exit 2, with the JSON result when asked for).
pub fn report_usage_error(message: &str, json_mode: bool) -> i32 {
    report_failure(
        &Failure {
            code: "usage_error",
            message: message.to_string(),
            exit: EXIT_CONFIG,
        },
        json_mode,
        None,
    )
}

/// An id no other run shares, even a run in another container with the same process id: the
/// time in nanoseconds and 64 random bits.
pub(crate) fn unique_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    // `RandomState` is seeded from the operating system's random source.
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(nanos);
    hasher.write_u32(std::process::id());
    format!("{nanos:x}-{:016x}", hasher.finish())
}

/// Makes the run's config folder. A fresh one, in the shared temp folder, is its owner's alone.
fn create_config_folder(dir: &Path, fresh: bool) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    if fresh {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    #[cfg(not(unix))]
    let _ = fresh;
    builder.recursive(true).create(dir)
}

/// The fresh config folder of a run given no `--config-dir`; removed when the run ends.
struct FreshConfigDir(Option<PathBuf>);

impl Drop for FreshConfigDir {
    fn drop(&mut self) {
        if let Some(dir) = &self.0 {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

struct RunLog {
    file: Option<std::fs::File>,
}

impl RunLog {
    fn open(dir: Option<&Path>) -> Self {
        let file = dir.and_then(|dir| {
            std::fs::create_dir_all(dir).ok()?;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("ish-code.log"))
                .ok()
        });
        Self { file }
    }
    fn line(&mut self, text: &str) {
        if let Some(file) = self.file.as_mut() {
            let _ = writeln!(file, "{} {text}", chrono::Utc::now().to_rfc3339());
        }
    }
}

fn count(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Runs the task of `options` and returns the exit status.
pub async fn run(options: Options) -> i32 {
    run_with_model(options, None, &process_env).await
}

/// [`run`] with `model` in place of the provider model the settings name, and `env` in place of
/// the process environment (tests).
#[doc(hidden)]
pub async fn run_with_model(
    options: Options,
    model: Option<Arc<dyn ish_models::ModelBackend>>,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> i32 {
    run_with_model_interruptible(options, model, env, CancellationToken::new()).await
}

/// [`run_with_model`] where cancelling `interrupt` acts as the run's first interrupt signal
/// (tests: the interrupt path on every platform, with no signal sent).
#[doc(hidden)]
pub async fn run_with_model_interruptible(
    options: Options,
    model: Option<Arc<dyn ish_models::ModelBackend>>,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
    interrupt: CancellationToken,
) -> i32 {
    let began = std::time::Instant::now();
    let json_mode = options.output_json;
    // The log dir is needed to report errors, so read it even if the rest of the configuration is wrong.
    let early_log_dir = RunSettings::resolve(&options.flags, env, Path::new("/"), false)
        .ok()
        .and_then(|s| s.log_dir);
    let mut settings = match RunSettings::resolve(&options.flags, env, Path::new("/"), true) {
        Ok(settings) => settings,
        Err(message) => {
            return report_failure(
                &Failure {
                    code: "configuration_error",
                    message,
                    exit: EXIT_CONFIG,
                },
                json_mode,
                early_log_dir.as_deref(),
            )
        }
    };
    let mode = match permission_mode(&options.mode) {
        Ok(mode) => mode,
        Err(message) => {
            return report_failure(
                &Failure {
                    code: "configuration_error",
                    message,
                    exit: EXIT_CONFIG,
                },
                json_mode,
                settings.log_dir.as_deref(),
            )
        }
    };
    if mode == "ask" {
        return report_failure(
            &Failure {
                code: "configuration_error",
                message: "--mode ask needs a terminal; a headless run never prompts (use auto or readonly)".into(),
                exit: EXIT_CONFIG,
            },
            json_mode,
            settings.log_dir.as_deref(),
        );
    }
    let log_dir = settings.log_dir.clone();
    // The run's own key: its session id, its run id and its fresh config folder are named from it.
    let run_key = unique_id();
    let mut fresh_config = FreshConfigDir(None);
    let config_dir = match settings.config_dir.clone() {
        Some(dir) => dir,
        None => {
            let dir = std::env::temp_dir().join(format!("ish-config-{run_key}"));
            fresh_config.0 = Some(dir.clone());
            dir
        }
    };
    if let Err(error) = create_config_folder(&config_dir, fresh_config.0.is_some()) {
        return report_failure(
            &Failure {
                code: "configuration_error",
                message: format!(
                    "could not create the config folder {}: {error}",
                    config_dir.display()
                ),
                exit: EXIT_CONFIG,
            },
            json_mode,
            log_dir.as_deref(),
        );
    }
    settings.config_dir = Some(config_dir);
    let mut log = RunLog::open(log_dir.as_deref());
    let mut coding_options = agent_options(&options, &settings);
    // The run's full tool outputs (and background-job logs) are kept where its logs go, so the
    // paths a trajectory or the database names (`raw_output_path`, "full output: PATH") still
    // exist after the run: `<log dir>/tool-output` with a log folder, else
    // `<trajectory>.tool-output` next to the trajectory file, else `<database>.tool-output` next
    // to the `--db` file. With none of them they go to a per-user temp folder removed when the
    // run ends; nothing saved then names them.
    // A place that cannot be used (it cannot be created, or it is a link, not a folder, or another
    // user's) is skipped with a warning, so a bad log folder never breaks the tool calls.
    let mut setup_warnings = Vec::new();
    let kept_outputs = choose_kept_outputs(
        kept_output_candidates(
            log_dir.as_deref(),
            settings.trajectory.as_deref(),
            options.db.as_deref(),
        ),
        &mut setup_warnings,
    );
    for warning in &setup_warnings {
        log.line(&format!("warning {warning}"));
        eprintln!("ish code: warning: {warning}");
    }
    coding_options.full_tool_results = settings.trajectory.is_some();
    coding_options.output_dir = kept_outputs.as_ref().map(|kept| kept.folder.clone());
    // Without a kept folder the outputs and job logs are removed when the run ends (kept when
    // isolated), so the result names no job log then.
    let job_logs_removed = kept_outputs.is_none() && !settings.isolated;
    let model = model.unwrap_or_else(|| build_model(&settings));
    let made = crate::container::Container::of(&options, &settings).and_then(|container| {
        coding_options.container = container;
        create_coding_agent(model, &options.workspace, coding_options)
    });
    let agent = match made {
        Ok(agent) => agent,
        // The agent could not be set up (its workspace, its mode): no request was made.
        Err(message) => {
            let failure = Failure {
                code: "configuration_error",
                message,
                exit: EXIT_CONFIG,
            };
            return report_failure_after(&failure, &setup_warnings, json_mode, log_dir.as_deref());
        }
    };
    if let Some(warning) = &agent.sandbox_warning {
        log.line(&format!("warning {warning}"));
        eprintln!("ish code: warning: {warning}");
        setup_warnings.push(warning.clone());
    }
    if let Some(notice) = &agent.sandbox_notice {
        log.line(notice);
    }
    // Listening before there is a container: a signal from here on ends the run, which removes it.
    let token = CancellationToken::new();
    let interrupted = Arc::new(AtomicBool::new(false));
    // Ended however this function is left.
    let watcher = AbortOnDrop(spawn_signal_watcher(
        token.clone(),
        Arc::clone(&interrupted),
        interrupt,
        fresh_config.0.clone(),
    ));
    // Before the model is asked: without its container the run does not begin.
    let Some(started) = until_stopped(&token, agent.start_container()).await else {
        for warning in agent.close().await {
            eprintln!("ish code: warning: {warning}");
        }
        return report_failure_after(
            &interrupted_failure(),
            &setup_warnings,
            json_mode,
            log_dir.as_deref(),
        );
    };
    if let Err(error) = started {
        let unavailable = error.code() == Some(ish_caps::backend::SANDBOX_UNAVAILABLE);
        let failure = Failure {
            code: if unavailable {
                ish_caps::backend::SANDBOX_UNAVAILABLE
            } else {
                "configuration_error"
            },
            message: error.message().to_string(),
            exit: EXIT_CONFIG,
        };
        agent.close().await;
        return report_failure_after(&failure, &setup_warnings, json_mode, log_dir.as_deref());
    }
    // The task is passed as written: no `@path` expansion in a headless run.
    let task = options.prompt.clone().unwrap_or_default();
    log.line(&format!(
        "start model={} wire_api={} isolated={}",
        settings.model,
        settings.provider_api.name(),
        settings.isolated
    ));

    let session_id = format!("ish-{run_key}");
    let writer = settings.trajectory.as_ref().map(|path| {
        Arc::new(Mutex::new(TrajectoryWriter::new(
            path,
            &settings.model,
            &session_id,
        )))
    });
    if let Some(writer) = &writer {
        let begun = writer.lock().unwrap().begin(&task);
        if let Err(error) = begun {
            agent.close().await;
            return report_failure_after(
                &Failure {
                    code: "configuration_error",
                    message: format!("could not write the trajectory: {error}"),
                    exit: EXIT_CONFIG,
                },
                &setup_warnings,
                json_mode,
                log_dir.as_deref(),
            );
        }
    }

    // What the run used so far, counted from its events: the result of a run that fails reports it.
    let tally = Arc::new(Mutex::new(Tally::default()));

    let log_sink = Arc::new(Mutex::new(log));
    let mut on_event = {
        let writer = writer.clone();
        let log = Arc::clone(&log_sink);
        let tally = Arc::clone(&tally);
        move |event: StreamEvent| {
            if let Some(writer) = &writer {
                writer.lock().unwrap().on_event(&event);
            }
            tally.lock().unwrap().add(&event);
            match event.event_type.as_str() {
                "token" if !json_mode => {
                    if let Some(text) = event.data.as_str() {
                        let mut out = std::io::stdout().lock();
                        let _ = out.write_all(text.as_bytes());
                        let _ = out.flush();
                    }
                }
                "tool_start" => log.lock().unwrap().line(&format!(
                    "tool_start {} {}",
                    event.data.get("name").and_then(Value::as_str).unwrap_or(""),
                    event.data.get("id").and_then(Value::as_str).unwrap_or("")
                )),
                "tool_end" => log.lock().unwrap().line(&format!(
                    "tool_end {}",
                    event.data.get("id").and_then(Value::as_str).unwrap_or("")
                )),
                "warning" | "stream_retry" => log
                    .lock()
                    .unwrap()
                    .line(&format!("{} {}", event.event_type, event.data)),
                _ => {}
            }
        }
    };
    let run_id = format!("ish-code-{run_key}");
    agent.set_run_id(&run_id);
    // A command may print the key: the run keeps, shows and sends as little of it as a session does.
    let hides = Arc::new(Redactor::new(crate::config::known_secrets(
        &options.flags,
        env,
        &settings.base_url,
        Some(&settings.api_key),
    )));
    let run = agent.runner().run_with_history_events_typed(
        run_id.clone(),
        Some(agent.system_prompt().to_string()),
        task,
        None,
        None,
        Some(&mut on_event),
        Some(token.clone()),
        None,
        None,
    );
    let outcome = ish_caps::jobs::with_output_masker(Some(hides), run).await;
    drop(on_event);
    // The run is over: a non-isolated run ends its background jobs; an isolated one leaves them running
    // (`keep_background_on_exit`). Either way they are listed in the result.
    let (was_interrupted, ended) =
        flag_then_clean_up(&interrupted, agent.finish_run(&run_id)).await;
    for warning in agent.close().await {
        log_sink.lock().unwrap().line(&format!("warning {warning}"));
        eprintln!("ish code: warning: {warning}");
        setup_warnings.push(warning);
    }
    // Processes that survived the end are reported (`cleanup_incomplete`).
    if !ended.left.is_empty() {
        let warning = format!(
            "cleanup_incomplete: processes could not be ended: {:?}",
            ended.left
        );
        log_sink.lock().unwrap().line(&format!("warning {warning}"));
        eprintln!("ish code: warning: {warning}");
        setup_warnings.push(warning);
    }
    let background_jobs: Vec<Value> = ended
        .jobs
        .iter()
        .map(|job| {
            json!({
                "id": job.id,
                "pid": job.pid,
                "command": job.command,
                "state": job.state,
                "exit_code": job.exit_code,
                "signal": job.signal,
                "log_path": if job_logs_removed { Value::Null } else { json!(job.log_path) },
            })
        })
        .collect();

    #[cfg(unix)]
    if let Some(KeptOutputs {
        umask_from: Some(reference),
        folder,
    }) = &kept_outputs
    {
        follow_umask(reference, folder);
    }

    drop(watcher);
    // Usage, turns and tool calls: the run's own when it returned one (an interrupted run
    // returns what it did until then), else what its events counted before it failed.
    let (value, answer, tool_calls, duration_ms) = match &outcome {
        Ok(run) => (
            serde_json::to_value(run).unwrap_or(Value::Null),
            run.content.clone(),
            run.tool_calls_count as u64,
            Some(run.duration_ms),
        ),
        Err(_) => {
            let tally = tally.lock().unwrap();
            let elapsed = began.elapsed().as_secs_f64() * 1000.0;
            (
                tally.as_run(),
                String::new(),
                tally.tool_calls,
                Some(elapsed),
            )
        }
    };
    let (stop_reason, failure) = settle(
        outcome
            .as_ref()
            .map(|_| value.get("stop_reason").and_then(Value::as_str))
            .map_err(classify_run_error),
        was_interrupted,
    );
    let turns = value
        .get("model_usages")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let exit = match (&failure, stop_reason.as_str()) {
        (Some(failure), _) => failure.exit,
        (None, "cancelled" | "interrupted") => EXIT_INTERRUPTED,
        (None, _) => EXIT_FINISHED,
    };
    let mut warnings: Vec<String> = setup_warnings.clone();
    if let Some(writer) = &writer {
        let mut writer = writer.lock().unwrap();
        let mut metrics = final_metrics(&value, &stop_reason, tool_calls);
        if let Some(failure) = &failure {
            metrics["extra"]["error"] = json!({"code": failure.code, "message": failure.message});
        }
        let finished = writer.finish(metrics);
        // A write that failed during the run, then the final one: the file may be older than
        // the run's end.
        warnings.extend(
            writer
                .take_write_error()
                .into_iter()
                .chain(finished.err())
                .map(|error| format!("the trajectory was not fully written: {error}")),
        );
    }
    if !json_mode && !answer.is_empty() && !answer.ends_with('\n') {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out);
        let _ = out.flush();
    }
    if let Some(failure) = &failure {
        eprintln!("ish code: {}", failure.message);
    }
    let mut result = json!({
        "answer": answer,
        "stop_reason": stop_reason,
        "turns": turns,
        "usage": {
            "prompt_tokens": count(&value, "prompt_tokens"),
            "completion_tokens": count(&value, "completion_tokens"),
            "reasoning_tokens": count(&value, "reasoning_tokens"),
            "total_tokens": count(&value, "total_tokens"),
            // Includes the cost of failed attempts the engine adds to `total_cost_usd`.
            "cost_usd": value.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0),
            "cost_is_estimate": value.get("cost_is_estimate").and_then(Value::as_bool).unwrap_or(true),
            "cost_estimate_complete": value.get("cost_estimate_complete").and_then(Value::as_bool).unwrap_or(true),
        },
        "tool_calls": tool_calls,
        "background_jobs": background_jobs,
        "warnings": with_setup_warnings(value.get("warnings"), &warnings),
        "duration_ms": duration_ms,
        "exit_status": exit,
        "version": VERSION,
    });
    if let Some(failure) = &failure {
        result["error"] = json!({"code": failure.code, "message": failure.message});
    }
    log_sink
        .lock()
        .unwrap()
        .line(&format!("end exit_status={exit}"));
    emit_result(&result, json_mode, log_dir.as_deref());
    exit
}

/// The folder inside the log folder that holds a run's stored tool outputs.
pub const TOOL_OUTPUT_FOLDER: &str = "tool-output";
/// What follows the name of the file a run's stored tool outputs are kept beside, when there is no
/// log folder: the trajectory (`trajectory.json.tool-output`), else the `--db` database
/// (`sessions.db.tool-output`). One folder per file, so two files in one folder never share it.
pub const KEPT_OUTPUT_SUFFIX: &str = ".tool-output";

/// A folder that keeps a run's stored tool outputs, and the folder whose umask modes they take at
/// the end of the run (`None`: they stay owner-only, like the database file).
struct KeptOutputs {
    umask_from: Option<PathBuf>,
    folder: PathBuf,
}

/// The places a headless run may keep its stored tool outputs, in order: `<log dir>/tool-output`,
/// `<trajectory>.tool-output` beside the trajectory file, `<database>.tool-output` beside the
/// `--db` file. With none (or none usable) they go to a temp folder removed at the end of the run.
fn kept_output_candidates(
    log_dir: Option<&Path>,
    trajectory: Option<&Path>,
    database: Option<&str>,
) -> Vec<KeptOutputs> {
    let mut candidates = Vec::new();
    if let Some(dir) = log_dir {
        candidates.push(KeptOutputs {
            umask_from: Some(dir.to_path_buf()),
            folder: dir.join(TOOL_OUTPUT_FOLDER),
        });
    }
    if let Some((beside, folder)) = trajectory.and_then(folder_beside) {
        candidates.push(KeptOutputs {
            umask_from: Some(beside),
            folder,
        });
    }
    if let Some(folder) = database.and_then(database_output_folder) {
        candidates.push(KeptOutputs {
            umask_from: None,
            folder,
        });
    }
    candidates
}

/// The first of `candidates` whose folder [`prepare_kept_folder`] accepts; each one skipped adds
/// a warning, and so does where the outputs then go.
fn choose_kept_outputs(
    candidates: Vec<KeptOutputs>,
    warnings: &mut Vec<String>,
) -> Option<KeptOutputs> {
    let mut skipped = false;
    for candidate in candidates {
        match prepare_kept_folder(&candidate.folder, candidate.umask_from.is_none()) {
            Ok(()) => {
                if skipped {
                    warnings.push(format!(
                        "stored tool outputs are kept in {}",
                        candidate.folder.display()
                    ));
                }
                return Some(candidate);
            }
            Err(reason) => {
                skipped = true;
                warnings.push(kept_folder_warning(&candidate.folder, &reason));
            }
        }
    }
    if skipped {
        warnings.push(TEMP_OUTPUTS_WARNING.into());
    }
    None
}

/// The warning for a kept folder that cannot be used.
pub(crate) fn kept_folder_warning(folder: &Path, reason: &str) -> String {
    format!(
        "stored tool outputs cannot be kept in {}: {reason}",
        folder.display()
    )
}

/// The warning when no kept folder could be used.
pub(crate) const TEMP_OUTPUTS_WARNING: &str =
    "stored tool outputs go to a temp folder that is removed when ish exits";

/// Makes `folder` ready to keep stored tool outputs: a folder that exists must be a real folder
/// (not a link) that belongs to this user (Unix); a missing one is created (with its parents),
/// owner-only when `private`, else with the umask's modes. The reason it cannot be used otherwise.
pub(crate) fn prepare_kept_folder(folder: &Path, private: bool) -> Result<(), String> {
    match std::fs::symlink_metadata(folder) {
        Ok(meta) => return own_real_folder(&meta),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    if let Some(parent) = folder.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        if private {
            builder.mode(0o700);
        }
        builder
    };
    #[cfg(not(unix))]
    let builder = {
        let _ = private;
        std::fs::DirBuilder::new()
    };
    match builder.create(folder) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            own_real_folder(&std::fs::symlink_metadata(folder).map_err(|e| e.to_string())?)
        }
        Err(error) => Err(error.to_string()),
    }
}

/// `Ok` for a real folder (not a link or junction) that belongs to this user (the owner is
/// checked on Unix only).
fn own_real_folder(meta: &std::fs::Metadata) -> Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err("it is a link".into());
    }
    if !meta.is_dir() {
        return Err("it is not a folder".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(format!("it belongs to another user (uid {})", meta.uid()));
        }
    }
    Ok(())
}

/// The run's warnings (`run`, an array or absent) followed by the warnings of its setup.
fn with_setup_warnings(run: Option<&Value>, setup: &[String]) -> Value {
    let mut all = run.and_then(Value::as_array).cloned().unwrap_or_default();
    all.extend(setup.iter().map(|warning| json!(warning)));
    Value::Array(all)
}

/// `<file name>.tool-output` in the folder of `file`, as (that folder, the output folder).
fn folder_beside(file: &Path) -> Option<(PathBuf, PathBuf)> {
    let name = file.file_name()?;
    let beside = file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut folder_name = name.to_os_string();
    folder_name.push(KEPT_OUTPUT_SUFFIX);
    Some((beside.clone(), beside.join(folder_name)))
}

/// The folder that keeps the stored tool outputs of a run logged to the `--db` value `database`:
/// `<database file>.tool-output` beside the file the store opens, as the store reads the value
/// (`ish_storage::wal::sqlite_database_file`: `sqlite:` forms, a leading `~`, `file:` URIs). `None`
/// for an in-memory or temporary store, whose outputs go to a temp folder removed when ish exits.
pub(crate) fn database_output_folder(database: &str) -> Option<PathBuf> {
    let file = ish_storage::wal::sqlite_database_file(database).ok()??;
    folder_beside(&file).map(|(_, folder)| folder)
}

/// Gives the stored outputs under `folder` the modes the umask gives the other files of the
/// folder `reference` it lies in (the log folder, or the trajectory's folder; ish writes stored
/// outputs owner-only). Each entry is opened relative to its folder's handle without following a
/// link and without blocking (a FIFO), and its mode is set on that handle; links, special files and
/// files with more than one hard link are left alone.
#[cfg(unix)]
fn follow_umask(reference: &Path, folder: &Path) {
    let Some(dir_mode) = umask_folder_mode(reference) else {
        return;
    };
    if let Some(top) = open_no_follow(None, folder.as_os_str()) {
        set_modes(top, folder, dir_mode, dir_mode & 0o666);
    }
}

/// The mode the umask gives a new folder in `reference`, read from a folder made there under a
/// name no other process uses, then removed.
#[cfg(unix)]
fn umask_folder_mode(reference: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    for attempt in 0..16u32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let probe = reference.join(format!(
            ".ish-umask-{}-{nanos}-{attempt}",
            std::process::id()
        ));
        match std::fs::create_dir(&probe) {
            Ok(()) => {
                let mode = std::fs::symlink_metadata(&probe)
                    .ok()
                    .map(|meta| meta.permissions().mode() & 0o777);
                let _ = std::fs::remove_dir(&probe);
                return mode;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Opens `name` read-only, relative to `parent` (else as a path), without following a link at its
/// last component and without blocking on a FIFO.
#[cfg(unix)]
fn open_no_follow(parent: Option<&std::fs::File>, name: &std::ffi::OsStr) -> Option<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(name.as_bytes()).ok()?;
    let dir = parent.map_or(libc::AT_FDCWD, |parent| parent.as_raw_fd());
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `name` is a valid C string and `dir` an open folder handle or AT_FDCWD.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags) };
    // SAFETY: `fd` is a new handle that nothing else owns.
    (fd >= 0).then(|| unsafe { std::fs::File::from_raw_fd(fd) })
}

/// Sets `dir_mode` on the folder `dir` (open at `path`) and its folders, and `file_mode` on its
/// regular files with one link; see [`follow_umask`].
#[cfg(unix)]
fn set_modes(dir: std::fs::File, path: &Path, dir_mode: u32, file_mode: u32) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(file) = open_no_follow(Some(&dir), &name) else {
                continue;
            };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            if meta.is_dir() {
                set_modes(file, &path.join(&name), dir_mode, file_mode);
            } else if meta.is_file() && meta.nlink() == 1 {
                let _ = file.set_permissions(std::fs::Permissions::from_mode(file_mode));
            }
        }
    }
    let _ = dir.set_permissions(std::fs::Permissions::from_mode(dir_mode));
}

/// What a run used, counted from its events (its subagents' included): the usage of a run that
/// fails before it returns a result. Calls that report no usage event (a compaction summary)
/// are not counted, so the cost is then marked incomplete.
#[derive(Default)]
struct Tally {
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
    cost_usd: f64,
    turns: usize,
    tool_calls: u64,
}

impl Tally {
    fn add(&mut self, event: &StreamEvent) {
        match event.event_type.as_str() {
            "usage" => {
                self.turns += 1;
                self.add_usage(&event.data);
            }
            "tool_end" => self.tool_calls += 1,
            "subagent" => {
                for child in event
                    .data
                    .get("events")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|child| {
                        child.get("event_type").and_then(Value::as_str) == Some("usage")
                    })
                {
                    if let Some(data) = child.get("data") {
                        self.add_usage(data);
                    }
                }
            }
            _ => {}
        }
    }

    fn add_usage(&mut self, data: &Value) {
        self.prompt_tokens += count(data, "prompt_tokens");
        self.completion_tokens += count(data, "completion_tokens");
        self.cached_tokens += count(data, "cached_tokens");
        self.cost_usd += data.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
    }

    /// The counts in the shape of a run result (the fields the result line reads).
    fn as_run(&self) -> Value {
        json!({
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "cached_tokens": self.cached_tokens,
            "total_tokens": self.prompt_tokens + self.completion_tokens,
            "total_cost_usd": self.cost_usd,
            "cost_is_estimate": true,
            "cost_estimate_complete": false,
            "model_usages": vec![Value::Null; self.turns],
        })
    }
}

/// A task that is aborted when this goes.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// SIGINT, SIGTERM and SIGHUP (Ctrl-C, Ctrl-Break and closing the console on Windows), or `trigger`
/// (tests), cancel the run, which then ends with exit status 130. A second signal while the run
/// winds down ends the process, with status 130, once its container is removed.
fn spawn_signal_watcher(
    token: CancellationToken,
    interrupted: Arc<AtomicBool>,
    trigger: CancellationToken,
    fresh_config: Option<PathBuf>,
) -> tokio::task::JoinHandle<()> {
    // Listening before this returns: a signal that comes at once is not the system's to act on.
    let signals = Signals::new();
    tokio::spawn(async move {
        let Some(mut signals) = signals else {
            trigger.cancelled().await;
            interrupted.store(true, Ordering::SeqCst);
            token.cancel();
            return;
        };
        tokio::select! {
            _ = signals.next() => {}
            _ = trigger.cancelled() => {}
        }
        watch_after_first(&mut signals, || {
            interrupted.store(true, Ordering::SeqCst);
            token.cancel();
            let _ = writeln!(
                std::io::stderr(),
                "ish code: interrupted; ending the run (a second signal exits at once)"
            );
        })
        .await;
        // The exit runs no destructor: what the run made for itself goes here.
        if let Some(dir) = fresh_config {
            let _ = std::fs::remove_dir_all(dir);
        }
        exit_at_once();
    })
}

/// For a server: the first signal cancels `stop`, so that it ends and cleans up; a second one ends the process without
/// waiting for that, with status 130, once its containers are removed. The flag returned says whether a signal came.
pub(crate) fn stop_on_signal(stop: CancellationToken) -> Arc<AtomicBool> {
    stop_on(Signals::new(), stop)
}

/// [`stop_on_signal`] without SIGINT, for the interactive session, where Ctrl-C ends a turn.
pub(crate) fn stop_on_termination(stop: CancellationToken) -> Arc<AtomicBool> {
    stop_on(Signals::termination(), stop)
}

fn stop_on(signals: Option<Signals>, stop: CancellationToken) -> Arc<AtomicBool> {
    let interrupted = Arc::new(AtomicBool::new(false));
    // Listening before this returns: a signal that comes at once is not the system's to act on.
    if let Some(mut signals) = signals {
        let came = Arc::clone(&interrupted);
        tokio::spawn(async move {
            signals.next().await;
            watch_after_first(&mut signals, || {
                came.store(true, Ordering::SeqCst);
                stop.cancel();
            })
            .await;
            exit_at_once();
        });
    }
    interrupted
}

/// Runs `first` (the first signal arrived), then waits for the next signal of `signals`.
async fn watch_after_first(signals: &mut impl NextSignal, first: impl FnOnce()) {
    first();
    signals.next().await;
}

/// A source of interrupt signals.
trait NextSignal {
    async fn next(&mut self);
}

/// One kind of signal ish listens to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Listener {
    Interrupt,
    Terminate,
    Hangup,
    CtrlC,
    CtrlBreak,
    CtrlClose,
    CtrlLogoff,
    CtrlShutdown,
}

/// What [`Signals`] listens to. `termination`: without what only interrupts what ish is doing (SIGINT, Ctrl-C), for the
/// interactive session, where that ends a turn.
fn listeners(windows: bool, termination: bool) -> &'static [Listener] {
    use Listener::*;
    let all: &[Listener] = if windows {
        &[CtrlC, CtrlBreak, CtrlClose, CtrlLogoff, CtrlShutdown]
    } else {
        &[Interrupt, Terminate, Hangup]
    };
    &all[usize::from(termination)..]
}

/// The process's interrupt signals: `None` in a place that is not listened to.
struct Signals {
    #[cfg(unix)]
    int: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    term: Option<tokio::signal::unix::Signal>,
    /// Also `None` where it is ignored, as under `nohup`.
    #[cfg(unix)]
    hup: Option<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    #[cfg(windows)]
    ctrl_break: Option<tokio::signal::windows::CtrlBreak>,
    #[cfg(windows)]
    ctrl_close: Option<tokio::signal::windows::CtrlClose>,
    #[cfg(windows)]
    ctrl_logoff: Option<tokio::signal::windows::CtrlLogoff>,
    #[cfg(windows)]
    ctrl_shutdown: Option<tokio::signal::windows::CtrlShutdown>,
}

impl Signals {
    fn new() -> Option<Self> {
        Self::listening(false)
    }

    /// The signals that end ish and not only what it is doing.
    fn termination() -> Option<Self> {
        Self::listening(true)
    }

    fn listening(termination: bool) -> Option<Self> {
        let wanted = listeners(cfg!(windows), termination);
        let on = |listener| wanted.contains(&listener);
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let listen = |listener, kind| match on(listener) {
                true => signal(kind).map(Some).ok(),
                false => Some(None),
            };
            Some(Self {
                int: listen(Listener::Interrupt, SignalKind::interrupt())?,
                term: listen(Listener::Terminate, SignalKind::terminate())?,
                hup: (on(Listener::Hangup) && !ignored(libc::SIGHUP))
                    .then(|| signal(SignalKind::hangup()).ok())
                    .flatten(),
            })
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows::*;
            macro_rules! listen {
                ($listener:ident, $of:ident) => {
                    match on(Listener::$listener) {
                        true => Some($of().ok()?),
                        false => None,
                    }
                };
            }
            Some(Self {
                ctrl_c: listen!(CtrlC, ctrl_c),
                ctrl_break: listen!(CtrlBreak, ctrl_break),
                ctrl_close: listen!(CtrlClose, ctrl_close),
                ctrl_logoff: listen!(CtrlLogoff, ctrl_logoff),
                ctrl_shutdown: listen!(CtrlShutdown, ctrl_shutdown),
            })
        }
    }
}

/// Whether the process was started with `signal` ignored.
#[cfg(unix)]
fn ignored(signal: libc::c_int) -> bool {
    // SAFETY: only reads the disposition into a structure the call fills.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction == libc::SIG_IGN
    }
}

/// The next of `signal`; never, for none.
#[cfg(unix)]
async fn received(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending().await,
    }
}

impl NextSignal for Signals {
    async fn next(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            () = received(&mut self.int) => {}
            () = received(&mut self.term) => {}
            () = received(&mut self.hup) => {}
        }
        #[cfg(windows)]
        {
            macro_rules! received {
                ($signal:expr) => {
                    async {
                        match $signal {
                            Some(signal) => {
                                signal.recv().await;
                            }
                            None => std::future::pending().await,
                        }
                    }
                };
            }
            tokio::select! {
                () = received!(&mut self.ctrl_c) => {}
                () = received!(&mut self.ctrl_break) => {}
                () = received!(&mut self.ctrl_close) => {}
                () = received!(&mut self.ctrl_logoff) => {}
                () = received!(&mut self.ctrl_shutdown) => {}
            }
        }
    }
}

/// Ends the process after a second signal. No destructor runs and nothing is closed, so the containers are removed first.
fn exit_at_once() -> ! {
    ish_caps::backend::container::remove_all_now();
    std::process::exit(EXIT_INTERRUPTED);
}

/// `ish code settings --format json`: prints the record for this invocation.
pub fn print_settings(options: &Options) -> i32 {
    let built = RunSettings::resolve(&options.flags, &process_env, Path::new("/"), false).and_then(
        |mut settings| {
            // the record says what a run would use, or why it would not
            if let Err(error) = crate::login::find_key_source(&mut settings, &process_env) {
                eprintln!("ish code: warning: {error}");
            }
            // The agent as a run makes it; its container is described, not started.
            let mut coding_options = agent_options(options, &settings);
            coding_options.container = crate::container::Container::of(options, &settings)?;
            let agent =
                create_coding_agent(build_model(&settings), &options.workspace, coding_options)?;
            Ok(crate::settings::record(options, &settings, &agent))
        },
    );
    match built {
        Ok(record) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&record).unwrap_or_default()
            );
            EXIT_FINISHED
        }
        Err(message) => {
            eprintln!("ish code: {message}");
            EXIT_CONFIG
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_ends_ish_ends_an_interactive_session() {
        use Listener::*;
        assert_eq!(listeners(false, false), [Interrupt, Terminate, Hangup]);
        assert_eq!(listeners(false, true), [Terminate, Hangup]);
        assert_eq!(
            listeners(true, false),
            [CtrlC, CtrlBreak, CtrlClose, CtrlLogoff, CtrlShutdown]
        );
        assert_eq!(
            listeners(true, true),
            [CtrlBreak, CtrlClose, CtrlLogoff, CtrlShutdown]
        );
    }

    #[test]
    fn a_run_error_is_reported_by_its_kind() {
        use ish_engine::CoreRunnerError as E;
        use ish_models::ModelError as M;
        let kind = |error: E| {
            let failure = classify_run_error(&error);
            (failure.code, failure.exit)
        };
        assert_eq!(
            kind(E::ModelFailure(M::ProviderResponse {
                status: Some(429),
                message: "slow down".into(),
                retry_after_seconds: None,
            })),
            ("provider_error", EXIT_PROVIDER)
        );
        assert_eq!(
            kind(E::ModelFailure(M::ContextOverflow("too long".into()))),
            ("context_overflow", EXIT_CONTEXT_OVERFLOW)
        );
        assert_eq!(
            kind(E::ModelFailure(M::Configuration("no key".into()))),
            ("configuration_error", EXIT_CONFIG)
        );
        assert_eq!(
            kind(E::ModelFailure(M::MissingCredential {
                message: "no key".into(),
                variables: vec!["OPENAI_API_KEY".into()],
            })),
            ("auth_required", EXIT_CONFIG)
        );
        assert_eq!(
            kind(E::InvalidHistory("a result without its call".into())),
            ("configuration_error", EXIT_CONFIG)
        );
        assert_eq!(
            kind(E::StructuredOutput("not the schema".into())),
            ("provider_error", EXIT_PROVIDER)
        );
        assert_eq!(
            kind(E::LifecycleHook("the hook failed".into())),
            ("internal_error", EXIT_RUN_FAILED)
        );
        assert_eq!(
            kind(E::DataPlane("refused".into())),
            ("tool_error", EXIT_RUN_FAILED)
        );
        assert_eq!(
            kind(E::Trace("disk full".into())),
            ("storage_error", EXIT_RUN_FAILED)
        );
        assert_eq!(
            kind(E::ToolExecution("the tool crashed".into())),
            ("tool_error", EXIT_RUN_FAILED)
        );
        // A failure of the loop itself is not the provider's.
        assert_eq!(
            kind(E::Other("the snapshot could not be taken".into())),
            ("internal_error", EXIT_RUN_FAILED)
        );
        // The failure that ended a model call decides, whatever attempts were billed before it.
        let after_billed = |error: M| {
            E::ModelFailure(M::AfterBilledAttempts {
                error: Box::new(error),
                failed_attempts: Vec::new(),
            })
        };
        assert_eq!(
            kind(after_billed(M::ContextOverflow("too long".into()))),
            ("context_overflow", EXIT_CONTEXT_OVERFLOW)
        );
        assert_eq!(
            kind(after_billed(M::Configuration("no key".into()))),
            ("configuration_error", EXIT_CONFIG)
        );
        assert_eq!(
            kind(E::ModelFailure(M::RoomTooSmall {
                room: 10,
                needed: 1024
            })),
            ("context_overflow", EXIT_CONTEXT_OVERFLOW)
        );
        // The kind decides, never the text: a provider's message may say anything.
        assert_eq!(
            kind(E::ModelFailure(M::ProviderResponse {
                status: Some(500),
                message: "context_overflow ContextOverflow ModelConfigurationError".into(),
                retry_after_seconds: None,
            })),
            ("provider_error", EXIT_PROVIDER)
        );
        assert_eq!(
            kind(E::ContextOverflow("it does not fit".into())),
            ("context_overflow", EXIT_CONTEXT_OVERFLOW)
        );
    }

    /// Signals sent through a channel.
    struct Sent(tokio::sync::mpsc::UnboundedReceiver<()>);

    impl NextSignal for Sent {
        async fn next(&mut self) {
            let _ = self.0.recv().await;
        }
    }

    #[tokio::test]
    async fn after_the_first_signal_the_watcher_waits_for_a_second_one() {
        let (send, receive) = tokio::sync::mpsc::unbounded_channel();
        let mut signals = Sent(receive);
        let first = Arc::new(AtomicBool::new(false));
        let noted = Arc::clone(&first);
        let watch = watch_after_first(&mut signals, move || noted.store(true, Ordering::SeqCst));
        tokio::pin!(watch);
        // Not over before a second signal: the watcher is still there to end the process.
        assert!(futures_poll_once(watch.as_mut()).await.is_none());
        assert!(first.load(Ordering::SeqCst));
        send.send(()).unwrap();
        assert!(futures_poll_once(watch.as_mut()).await.is_some());
    }

    /// Polls `future` once: `Some` when it is ready.
    async fn futures_poll_once<F: std::future::Future + Unpin>(mut future: F) -> Option<F::Output> {
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(match std::pin::Pin::new(&mut future).poll(cx) {
                std::task::Poll::Ready(value) => Some(value),
                std::task::Poll::Pending => None,
            })
        })
        .await
    }

    /// A run that finished is finished, whenever the signal came; an interrupted one is
    /// `cancelled` with the code `interrupted`, however it returned.
    #[test]
    fn a_finished_run_is_finished_and_an_interrupted_one_is_cancelled() {
        let broke = || classify_run_error(&ish_engine::CoreRunnerError::Other("x".into()));
        let code = |settled: &(String, Option<Failure>)| settled.1.as_ref().map(|f| f.code);
        for stop in ["end_turn", "max_turns"] {
            let finished = settle(Ok(Some(stop)), true);
            assert_eq!((finished.0.as_str(), code(&finished)), (stop, None));
        }
        for cut in [
            settle(Ok(Some("cancelled")), true),
            settle(Err(broke()), true),
        ] {
            assert_eq!(
                (cut.0.as_str(), code(&cut)),
                ("cancelled", Some("interrupted"))
            );
        }
        let failed = settle(Err(broke()), false);
        assert_eq!(code(&failed), Some(failed.0.as_str()));
        assert_eq!(code(&settle(Ok(Some("cancelled")), false)), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_fresh_config_folder_is_its_owners_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ish-config-{}", unique_id()));
        create_config_folder(&dir, true).unwrap();
        let mode = std::fs::metadata(&dir).map(|m| m.permissions().mode() & 0o777);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mode.unwrap(), 0o700);
    }

    /// A tool the runner may call together with others, failing in a way the run cannot go on
    /// after.
    struct Broken;

    #[async_trait::async_trait]
    impl ish_data_plane::tool_backend::ToolBackend for Broken {
        fn name(&self) -> &str {
            "broken"
        }
        fn description(&self) -> &str {
            "fails"
        }
        fn read_only(&self) -> bool {
            true
        }
        async fn call(&self, _: Value) -> Result<String, String> {
            Err("the disk is gone".into())
        }
        async fn call_classified(
            &self,
            _: Value,
        ) -> Result<String, ish_data_plane::tool_backend::ToolCallError> {
            Err(ish_data_plane::tool_backend::ToolCallError::Fatal(
                "the disk is gone".into(),
            ))
        }
    }

    #[tokio::test]
    async fn a_failed_read_only_batch_is_a_tool_error() {
        use ish_data_plane::types::{ModelResponse, ToolCall};
        let calls = ["a", "b"].map(|id| ToolCall {
            id: id.into(),
            name: "broken".into(),
            arguments: json!({}),
        });
        let model = ish_models::MockModel::new(vec![ModelResponse {
            tool_calls: calls.to_vec(),
            content: None,
            prompt_tokens: 1,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 1,
            reasoning_tokens: 0,
            total_tokens: 2,
            latency_ms: 0.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        }]);
        let agent = ish_engine::Agent::builder(Arc::new(model))
            .tool(Arc::new(Broken))
            .build()
            .unwrap();
        let error = agent
            .runner()
            .run_with_history_events_typed(
                "run".into(),
                None,
                "go".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("a fatal tool failure ends the run");
        assert_eq!(classify_run_error(&error).code, "tool_error", "{error}");
    }

    #[tokio::test]
    async fn a_signal_during_clean_up_does_not_interrupt_the_run() {
        let interrupted = AtomicBool::new(false);
        let during = async { interrupted.store(true, Ordering::SeqCst) };
        assert!(!flag_then_clean_up(&interrupted, during).await.0);
        assert!(flag_then_clean_up(&interrupted, async {}).await.0);
    }
}
