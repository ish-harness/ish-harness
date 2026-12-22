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
    coding_options.output_dir = kept_outputs.as_ref().map(|kept| kept.folder.clone());
    // Without a kept folder the outputs and job logs are removed when the run ends (kept when
    // isolated), so the result names no job log then.
    let job_logs_removed = kept_outputs.is_none() && !settings.isolated;
    let model = model.unwrap_or_else(|| build_model(&settings));
    let agent = match create_coding_agent(model, &options.workspace, coding_options) {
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
                    "warnings": with_setup_warnings(value.get("warnings"), &setup_warnings),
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
            if !setup_warnings.is_empty() {
                result["warnings"] = with_setup_warnings(None, &setup_warnings);
            }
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
