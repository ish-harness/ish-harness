//! `ish code run` (headless) and `ish code settings`.
//!
//! No prompts or approvals, every tool auto-runs, `@path` mentions are not expanded, and nothing but the model is
//! contacted. The run ends with a one-line JSON result and an exit status (see [`EXIT_HELP`]).

use crate::atif::{write_atomic, TrajectoryWriter};
use crate::cli::{agent_options, process_env, Options, VERSION};
use crate::config::RunSettings;
use crate::{agent::create_coding_agent, model::build_model};
use ish_data_plane::types::StreamEvent;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

// ish-setting: exit_status
pub const EXIT_FINISHED: i32 = 0;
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

fn classify(error: &str) -> Failure {
    let (code, exit) = if error.contains("context_overflow") || error.contains("ContextOverflow") {
        ("context_overflow", EXIT_CONTEXT_OVERFLOW)
    } else if error.starts_with("ModelConfigurationError")
        || error.starts_with("Unsupported permission mode")
        || error.starts_with("Invalid coding workspace")
    {
        ("configuration_error", EXIT_CONFIG)
    } else {
        ("provider_error", EXIT_PROVIDER)
    };
    Failure {
        code,
        message: error.to_string(),
        exit,
    }
}

fn failure_result(code: &str, message: &str, exit: i32) -> Value {
    json!({
        "answer": "",
        "stop_reason": Value::Null,
        "turns": 0,
        "usage": {"prompt_tokens": 0, "completion_tokens": 0, "reasoning_tokens": 0, "total_tokens": 0, "cost_usd": 0.0},
        "background_jobs": [],
        "error": {"code": code, "message": message},
        "exit_status": exit,
        "version": VERSION,
    })
}

/// Emits the one-line JSON result: stdout in JSON mode; in text mode `<log dir>/result.json`, or with no log dir the
/// last line on stderr. The file is written in either mode when there is a log dir.
fn emit_result(result: &Value, json_mode: bool, log_dir: Option<&Path>) {
    let line = crate::atif::encode(result);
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
    eprintln!("ish code: {}", failure.message);
    emit_result(
        &failure_result(failure.code, &failure.message, failure.exit),
        json_mode,
        log_dir,
    );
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

fn fresh_config_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("ish-config-{}-{nanos}", std::process::id()))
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
    let json_mode = options.output_json;
    // The log dir is needed to report errors, so read it even if the rest of the configuration is wrong.
    let early_log_dir = RunSettings::resolve(&options.flags, &process_env, Path::new("/"), false)
        .ok()
        .and_then(|s| s.log_dir);
    let mut settings =
        match RunSettings::resolve(&options.flags, &process_env, Path::new("/"), true) {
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
    if options.mode == "ask" {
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
    let config_dir = settings.config_dir.clone().unwrap_or_else(fresh_config_dir);
    if let Err(error) = std::fs::create_dir_all(&config_dir) {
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
    let agent = match create_coding_agent(
        build_model(&settings),
        &options.workspace,
        agent_options(&options, &settings),
    ) {
        Ok(agent) => agent,
        Err(message) => {
            let failure = classify(&message);
            let failure = Failure {
                code: if failure.exit == EXIT_PROVIDER {
                    "configuration_error"
                } else {
                    failure.code
                },
                exit: if failure.exit == EXIT_PROVIDER {
                    EXIT_CONFIG
                } else {
                    failure.exit
                },
                message: failure.message,
            };
            return report_failure(&failure, json_mode, log_dir.as_deref());
        }
    };
    // The task is passed as written: no `@path` expansion in a headless run.
    let task = options.prompt.clone().unwrap_or_default();
    log.line(&format!(
        "start model={} wire_api={} isolated={}",
        settings.model,
        settings.provider_api.name(),
        settings.isolated
    ));

    let session_id = format!("ish-{}", std::process::id());
    let writer = settings.trajectory.as_ref().map(|path| {
        Arc::new(Mutex::new(TrajectoryWriter::new(
            path,
            &settings.model,
            &session_id,
        )))
    });
    if let Some(writer) = &writer {
        if let Err(error) = writer.lock().unwrap().begin(&task) {
            return report_failure(
                &Failure {
                    code: "configuration_error",
                    message: format!("could not write the trajectory: {error}"),
                    exit: EXIT_CONFIG,
                },
                json_mode,
                log_dir.as_deref(),
            );
        }
    }

    let token = CancellationToken::new();
    let interrupted = Arc::new(AtomicBool::new(false));
    spawn_signal_watcher(token.clone(), Arc::clone(&interrupted));

    let log_sink = Arc::new(Mutex::new(log));
    let mut on_event = {
        let writer = writer.clone();
        let log = Arc::clone(&log_sink);
        move |event: StreamEvent| {
            if let Some(writer) = &writer {
                writer.lock().unwrap().on_event(&event);
            }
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
    let run_id = format!("ish-code-{}", std::process::id());
    agent.set_run_id(&run_id);
    let outcome = agent
        .runner()
        .run_with_history_streaming_cancellable(
            run_id.clone(),
            Some(agent.system_prompt().to_string()),
            task,
            None,
            &mut on_event,
            token.clone(),
        )
        .await;
    drop(on_event);
    // The run is over: a non-isolated run ends its background jobs; an isolated one leaves them running
    // (`keep_background_on_exit`). Either way they are listed in the result.
    let background_jobs: Vec<Value> = agent
        .jobs
        .finish_run(&run_id, false)
        .await
        .iter()
        .map(|job| {
            json!({
                "id": job.id,
                "pid": job.pid,
                "command": job.command,
                "state": job.state,
                "exit_code": job.exit_code,
                "signal": job.signal,
                "log_path": job.log_path,
            })
        })
        .collect();

    let was_interrupted = interrupted.load(Ordering::SeqCst);
    let (result, exit) = match outcome {
        Ok(run) if !was_interrupted => {
            let value = serde_json::to_value(&run).unwrap_or(Value::Null);
            let stop_reason = value
                .get("stop_reason")
                .and_then(Value::as_str)
                .unwrap_or("end_turn")
                .to_string();
            let turns = value
                .get("model_usages")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            let exit = match stop_reason.as_str() {
                "cancelled" | "interrupted" => EXIT_INTERRUPTED,
                _ => EXIT_FINISHED,
            };
            if let Some(writer) = &writer {
                let _ = writer
                    .lock()
                    .unwrap()
                    .finish(final_metrics(&value, &stop_reason));
            }
            if !json_mode && !run.content.ends_with('\n') {
                println!();
            }
            (
                json!({
                    "answer": run.content,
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
                    "tool_calls": run.tool_calls_count,
                    "background_jobs": background_jobs,
                    "warnings": value.get("warnings").cloned().unwrap_or(json!([])),
                    "duration_ms": run.duration_ms,
                    "exit_status": exit,
                    "version": VERSION,
                }),
                exit,
            )
        }
        other => {
            let failure = if was_interrupted {
                Failure {
                    code: "interrupted",
                    message: "interrupted by a signal".into(),
                    exit: EXIT_INTERRUPTED,
                }
            } else {
                classify(&other.err().unwrap_or_default())
            };
            if let Some(writer) = &writer {
                let _ = writer.lock().unwrap().finish(json!({
                    "extra": {"stop_reason": failure.code, "error": failure.message}
                }));
            }
            eprintln!("ish code: {}", failure.message);
            let mut result = failure_result(failure.code, &failure.message, failure.exit);
            result["background_jobs"] = json!(background_jobs);
            (result, failure.exit)
        }
    };
    log_sink
        .lock()
        .unwrap()
        .line(&format!("end exit_status={exit}"));
    emit_result(&result, json_mode, log_dir.as_deref());
    exit
}

fn final_metrics(run: &Value, stop_reason: &str) -> Value {
    json!({
        "total_prompt_tokens": count(run, "prompt_tokens"),
        "total_completion_tokens": count(run, "completion_tokens"),
        "total_cost_usd": run.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0),
        "extra": {"stop_reason": stop_reason, "tool_calls": count(run, "tool_calls_count")},
    })
}

/// SIGINT and SIGTERM cancel the run; the run then ends with exit status 130.
fn spawn_signal_watcher(token: CancellationToken, interrupted: Arc<AtomicBool>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let (Ok(mut int), Ok(mut term)) = (
                signal(SignalKind::interrupt()),
                signal(SignalKind::terminate()),
            ) else {
                return;
            };
            tokio::select! {
                _ = int.recv() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        interrupted.store(true, Ordering::SeqCst);
        token.cancel();
    });
}

/// `ish code settings --format json`: prints the record for this invocation.
pub fn print_settings(options: &Options) -> i32 {
    let built = RunSettings::resolve(&options.flags, &process_env, Path::new("/"), false).and_then(
        |settings| {
            let agent = create_coding_agent(
                build_model(&settings),
                &options.workspace,
                agent_options(options, &settings),
            )?;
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
