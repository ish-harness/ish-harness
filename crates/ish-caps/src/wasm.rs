//! Rust-owned WASI execution for untrusted WebAssembly modules.
//!
//! This runner is an in-process WebAssembly runtime, not a host process
//! sandbox. Guests receive only explicitly preopened directories and cannot
//! access host networking, environment variables, or arbitrary host APIs. The
//! wall-time budget covers guest execution; compilation is bounded by the
//! module-size cap and checked against the deadline before guest entry, but a
//! synchronous JIT compile cannot be interrupted by the execution timer.

use crate::os_sandbox::{SandboxExecutionResult, SandboxNetworkPolicy, SandboxProfile};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::thread;
use std::time::Duration;
use tokio::io::{self, AsyncWrite};
use wasmtime::{
    Caller, Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, Trap,
};
use wasmtime_wasi::cli::{IsTerminal, StdoutStream};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::p2::pipe::MemoryInputPipe;
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

const DEFAULT_WALL_TIME_MS: u64 = 30_000;
const DEFAULT_MEMORY_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_OUTPUT_BYTES: usize = 1024 * 1024;
const DEFAULT_FUEL: u64 = 100_000_000;
const MAX_MODULE_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDIN_BYTES: usize = 16 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_MEMORY_BYTES: usize = 1024 * 1024 * 1024;
const MAX_WALL_TIME_MS: u64 = 300_000;
const MAX_FUEL: u64 = 10_000_000_000_000;
const MAX_ARGUMENT_ENV_BYTES: usize = 64 * 1024;
const MAX_PREOPENED_ROOTS: usize = 64;
// A module can be several times larger after compilation. Keep both the
// source-byte budget and entry count bounded so a process cannot accumulate
// an unbounded number of compiled guests.
const WASM_MODULE_CACHE_MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;
const WASM_MODULE_CACHE_MAX_ENTRIES: usize = 16;
const WASM_ENGINE_CONFIG_VERSION: &[u8] = b"ish-wasi-p1-fuel-epoch-v1";
// One shared epoch ticker replaces one sleeping OS thread per guest. A tick
// every 5 ms bounds timeout overshoot while remaining cheap when WASI is idle.
const WASM_EPOCH_TICK: Duration = Duration::from_millis(5);

fn ensure_shared_epoch_timer(engine: &Engine) -> Result<(), String> {
    static TIMER: OnceLock<Result<(), String>> = OnceLock::new();
    TIMER
        .get_or_init(|| {
            let timer_engine = engine.clone();
            thread::Builder::new()
                .name("ish-wasm-epoch".to_string())
                .spawn(move || loop {
                    thread::sleep(WASM_EPOCH_TICK);
                    timer_engine.increment_epoch();
                })
                .map(|_| ())
                .map_err(|error| format!("WASI epoch timer could not start: {error}"))
        })
        .clone()
}

fn epoch_ticks_for_wall_time(wall_time: Duration) -> u64 {
    let tick_nanos = WASM_EPOCH_TICK.as_nanos();
    let rounded_up = wall_time.as_nanos().saturating_add(tick_nanos - 1) / tick_nanos;
    // The extra tick accounts for the phase between the global ticker and
    // this store's deadline being set, so the wall-time limit cannot expire
    // early. Actual interruption is at most two ticks late.
    u64::try_from(rounded_up.saturating_add(1))
        .unwrap_or(u64::MAX)
        .max(1)
}

struct CachedModule {
    module: Arc<Module>,
    source_bytes: usize,
}

#[derive(Default)]
struct CompiledModuleCache {
    modules: HashMap<[u8; 32], CachedModule>,
    lru: VecDeque<[u8; 32]>,
    source_bytes: usize,
}

impl CompiledModuleCache {
    fn get(&mut self, key: &[u8; 32]) -> Option<Arc<Module>> {
        let module = self.modules.get(key)?.module.clone();
        self.touch(*key);
        Some(module)
    }

    fn insert(&mut self, key: [u8; 32], module: Arc<Module>, source_bytes: usize) -> Arc<Module> {
        if let Some(existing) = self.modules.get(&key) {
            let module = existing.module.clone();
            self.touch(key);
            return module;
        }
        if source_bytes > WASM_MODULE_CACHE_MAX_SOURCE_BYTES {
            return module;
        }
        self.source_bytes += source_bytes;
        self.modules.insert(
            key,
            CachedModule {
                module: module.clone(),
                source_bytes,
            },
        );
        self.touch(key);
        while self.modules.len() > WASM_MODULE_CACHE_MAX_ENTRIES
            || self.source_bytes > WASM_MODULE_CACHE_MAX_SOURCE_BYTES
        {
            let Some(oldest) = self.lru.pop_front() else {
                break;
            };
            if let Some(removed) = self.modules.remove(&oldest) {
                self.source_bytes = self.source_bytes.saturating_sub(removed.source_bytes);
            }
        }
        module
    }

    fn touch(&mut self, key: [u8; 32]) {
        if let Some(index) = self.lru.iter().position(|candidate| *candidate == key) {
            self.lru.remove(index);
        }
        self.lru.push_back(key);
    }
}

fn shared_wasm_engine() -> Result<&'static Engine, String> {
    static ENGINE: OnceLock<Result<Engine, String>> = OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let mut config = Config::new();
            config.consume_fuel(true);
            config.epoch_interruption(true);
            Engine::new(&config).map_err(|error| format!("WASI engine setup failed: {error}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn compiled_module(engine: &Engine, wasm: &[u8]) -> Result<Arc<Module>, String> {
    static CACHE: OnceLock<Mutex<CompiledModuleCache>> = OnceLock::new();
    let mut hasher = Sha256::new();
    hasher.update(WASM_ENGINE_CONFIG_VERSION);
    hasher.update(wasm);
    let key: [u8; 32] = hasher.finalize().into();
    let cache = CACHE.get_or_init(|| Mutex::new(CompiledModuleCache::default()));
    if let Some(module) = cache
        .lock()
        .map_err(|_| "WASI module cache lock poisoned".to_string())?
        .get(&key)
    {
        return Ok(module);
    }

    let module = Arc::new(
        Module::new(engine, wasm)
            .map_err(|error| format!("invalid WASI WebAssembly module: {error}"))?,
    );
    Ok(cache
        .lock()
        .map_err(|_| "WASI module cache lock poisoned".to_string())?
        .insert(key, module, wasm.len()))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WasmExecutionRequest {
    pub profile: SandboxProfile,
    /// A WASI Preview 1 core WebAssembly module (binary wasm or WAT text).
    pub module: Vec<u8>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub stdin: Vec<u8>,
    /// Deterministic Wasmtime instruction budget. This is not CPU seconds.
    pub fuel_limit: Option<u64>,
}

/// JSON-safe transport shape for the language-neutral ABI. Binary values (the `bytes` kind: `module`, `stdin`) use
/// base64 so an 8 MiB module does not expand into millions of JSON numbers.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WasmExecutionAbiRequest {
    #[serde(default = "default_wasi_profile")]
    pub profile: SandboxProfile,
    pub module: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub stdin: String,
    pub fuel_limit: Option<u64>,
}

fn default_wasi_profile() -> SandboxProfile {
    SandboxProfile {
        required_isolation: crate::os_sandbox::SandboxIsolationLevel::Runtime,
        ..SandboxProfile::default()
    }
}

impl WasmExecutionAbiRequest {
    pub fn into_execution_request(self) -> Result<WasmExecutionRequest, String> {
        let module = BASE64
            .decode(self.module)
            .map_err(|error| format!("module must contain standard base64: {error}"))?;
        let stdin = BASE64
            .decode(self.stdin)
            .map_err(|error| format!("stdin must contain standard base64: {error}"))?;
        Ok(WasmExecutionRequest {
            profile: self.profile,
            module,
            args: self.args,
            env: self.env,
            stdin,
            fuel_limit: self.fuel_limit,
        })
    }
}

struct WasmStoreState {
    wasi: WasiP1Ctx,
    limits: StoreLimits,
    exit_code: Option<i32>,
}

#[derive(Debug)]
struct OutputCapture {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    total_limit: usize,
    truncated: bool,
}

#[derive(Clone, Debug)]
struct CappedOutput {
    capture: Arc<Mutex<OutputCapture>>,
    is_stderr: bool,
}

impl CappedOutput {
    fn new_pair(limit: usize) -> (Self, Self, Arc<Mutex<OutputCapture>>) {
        let capture = Arc::new(Mutex::new(OutputCapture {
            stdout: Vec::new(),
            stderr: Vec::new(),
            total_limit: limit,
            truncated: false,
        }));
        (
            Self {
                capture: capture.clone(),
                is_stderr: false,
            },
            Self {
                capture: capture.clone(),
                is_stderr: true,
            },
            capture,
        )
    }
}

impl IsTerminal for CappedOutput {
    fn is_terminal(&self) -> bool {
        false
    }
}

impl StdoutStream for CappedOutput {
    fn async_stream(&self) -> Box<dyn AsyncWrite + Send + Sync> {
        Box::new(self.clone())
    }
}

impl AsyncWrite for CappedOutput {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut capture = self.capture.lock().expect("WASI output mutex poisoned");
        let already_written = capture.stdout.len() + capture.stderr.len();
        let allowed = capture.total_limit.saturating_sub(already_written);
        let written = allowed.min(bytes.len());
        if self.is_stderr {
            capture.stderr.extend_from_slice(&bytes[..written]);
        } else {
            capture.stdout.extend_from_slice(&bytes[..written]);
        }
        if written < bytes.len() {
            capture.truncated = true;
        }
        Poll::Ready(Ok(written))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Whether a run ended at its wall limit. The limit is the epoch deadline, or the timer for a call the host is still
/// in, so only these two are a timeout: a guest that exited or trapped on its own did that, however long it took.
fn is_timeout(
    host_call_timed_out: bool,
    guest_exit_code: Option<i32>,
    call: &wasmtime::Result<()>,
) -> bool {
    guest_exit_code.is_none()
        && (host_call_timed_out
            || call.as_ref().is_err_and(|error| {
                error
                    .chain()
                    .any(|cause| matches!(cause.downcast_ref::<Trap>(), Some(Trap::Interrupt)))
            }))
}

/// Execute a WASI Preview 1 module with no ambient host capabilities.
///
/// Filesystem access is available only through `read_roots` and `write_roots`.
/// `cpu_time_seconds` is rejected because the portable profile field means CPU
/// seconds, while Wasmtime's deterministic fuel is not a portable time unit.
pub fn execute_wasm(request: WasmExecutionRequest) -> Result<SandboxExecutionResult, String> {
    let mut request = request;
    request.profile = request.profile.normalize()?;
    let profile = &request.profile;
    if request.module.is_empty() || request.module.len() > MAX_MODULE_BYTES {
        return Err(format!("module must contain 1..={MAX_MODULE_BYTES} bytes"));
    }
    if request.stdin.len() > MAX_STDIN_BYTES {
        return Err(format!("stdin exceeds the {MAX_STDIN_BYTES}-byte limit"));
    }
    if request.profile.read_roots.len() + request.profile.write_roots.len() > MAX_PREOPENED_ROOTS {
        return Err(format!(
            "at most {MAX_PREOPENED_ROOTS} preopened directories are allowed"
        ));
    }
    if profile.network != SandboxNetworkPolicy::Deny {
        return Err("WASI sandbox does not provide network access".into());
    }
    if profile.limits.cpu_time_seconds.is_some() {
        return Err(
            "WASI sandbox cannot enforce cpu_time_seconds; use the runtime fuel limit instead"
                .into(),
        );
    }
    if profile.required_isolation > crate::os_sandbox::SandboxIsolationLevel::Runtime {
        return Err("WASI runtime cannot satisfy the requested isolation level".into());
    }
    if request.args.iter().any(|value| value.contains('\0')) {
        return Err("WASI arguments must not contain NUL bytes".into());
    }
    for (key, value) in &request.env {
        if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
            return Err(format!("invalid environment entry: {key:?}"));
        }
    }
    let argument_env_bytes = request
        .args
        .iter()
        .map(String::len)
        .chain(
            request
                .env
                .iter()
                .flat_map(|(key, value)| [key.len(), value.len()]),
        )
        .sum::<usize>();
    if argument_env_bytes > MAX_ARGUMENT_ENV_BYTES {
        return Err(format!(
            "arguments and environment exceed the {MAX_ARGUMENT_ENV_BYTES}-byte limit"
        ));
    }

    let wall_time =
        Duration::from_millis(profile.limits.wall_time_ms.unwrap_or(DEFAULT_WALL_TIME_MS));
    if wall_time.as_millis() > u128::from(MAX_WALL_TIME_MS) {
        return Err(format!(
            "wall_time_ms exceeds the {MAX_WALL_TIME_MS}-ms hard limit"
        ));
    }
    let memory_limit = profile
        .limits
        .memory_bytes
        .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
        .unwrap_or(DEFAULT_MEMORY_BYTES);
    if memory_limit < 65_536 {
        return Err("memory_bytes must allow at least one 64 KiB WebAssembly page".into());
    }
    if memory_limit > MAX_MEMORY_BYTES {
        return Err(format!(
            "memory_bytes exceeds the {MAX_MEMORY_BYTES}-byte hard limit"
        ));
    }
    let output_limit = profile
        .limits
        .output_bytes
        .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
        .unwrap_or(DEFAULT_OUTPUT_BYTES);
    if output_limit > MAX_OUTPUT_BYTES {
        return Err(format!(
            "output_bytes exceeds the {MAX_OUTPUT_BYTES}-byte hard limit"
        ));
    }
    let fuel_limit = request.fuel_limit.unwrap_or(DEFAULT_FUEL);
    if fuel_limit == 0 || fuel_limit > MAX_FUEL {
        return Err(format!("fuel_limit must be in 1..={MAX_FUEL}"));
    }

    let engine = shared_wasm_engine()?;
    ensure_shared_epoch_timer(engine)?;
    let module = compiled_module(engine, &request.module)?;

    let (stdout, stderr, captured_output) = CappedOutput::new_pair(output_limit);
    let stdin = MemoryInputPipe::new(request.stdin);
    let mut wasi = WasiCtxBuilder::new();
    wasi.stdin(stdin)
        .stdout(stdout.clone())
        .stderr(stderr.clone());
    let env: Vec<(&str, &str)> = request
        .env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    wasi.envs(&env);
    for arg in &request.args {
        wasi.arg(arg);
    }
    for (index, root) in profile.read_roots.iter().enumerate() {
        ensure_directory(root)?;
        wasi.preopened_dir(root, format!("/read/{index}"), FsPerms::ReadOnly)
            .map_err(|error| format!("cannot preopen read root '{root}': {error}"))?;
    }
    for (index, root) in profile.write_roots.iter().enumerate() {
        ensure_directory(root)?;
        wasi.preopened_dir(root, format!("/write/{index}"), FsPerms::ReadWrite)
            .map_err(|error| format!("cannot preopen write root '{root}': {error}"))?;
    }

    let limits = StoreLimitsBuilder::new()
        .memory_size(memory_limit)
        .memories(1)
        .tables(4)
        .instances(1)
        .build();
    let mut store = Store::new(
        engine,
        WasmStoreState {
            wasi: wasi.build_p1(),
            limits,
            exit_code: None,
        },
    );
    store.limiter(|state| &mut state.limits);
    store
        .set_fuel(fuel_limit)
        .map_err(|error| format!("cannot configure WASI instruction budget: {error}"))?;

    let mut linker: Linker<WasmStoreState> = Linker::new(engine);
    linker.allow_shadowing(true);
    p1::add_to_linker_async(&mut linker, |state| &mut state.wasi)
        .map_err(|error| format!("cannot configure WASI imports: {error}"))?;
    // The generic WASI adapter converts proc_exit to an untyped trap. Keep the
    // numeric status in store state so callers receive the actual WASI code.
    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "proc_exit",
            |mut caller: Caller<'_, WasmStoreState>, status: u32| -> Result<(), wasmtime::Error> {
                if status >= 126 {
                    return Err(wasmtime::Error::msg(
                        "WASI exit status must be in the range 0..126",
                    ));
                }
                caller.data_mut().exit_code = Some(status as i32);
                Err(wasmtime::Error::msg("ISH_WASI_PROC_EXIT"))
            },
        )
        .map_err(|error| format!("cannot configure WASI exit handling: {error}"))?;
    // Deadlines are relative to the shared engine epoch. The process-wide
    // ticker advances that epoch at a fixed cadence, independently enforcing
    // each store's own wall-time budget without one run interrupting another.
    store.set_epoch_deadline(epoch_ticks_for_wall_time(wall_time));
    // The wall limit covers instantiation (including a module start section)
    // and `_start`; module decoding/JIT compilation above is excluded. The epoch
    // interrupts guest code only, so the timer ends a call the host is still in.
    // A thread of its own: the caller may be on a runtime, which cannot be entered twice.
    let guest = async {
        let instance = linker.instantiate_async(&mut store, &module).await?;
        let start = instance.get_typed_func::<(), ()>(&mut store, "_start")?;
        start.call_async(&mut store, ()).await
    };
    let call = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("ish-wasm".into())
            .spawn_scoped(scope, || {
                wasmtime_wasi::runtime::in_tokio(async {
                    tokio::time::timeout(wall_time, guest).await
                })
            })
            .map_err(|error| format!("cannot start the WASI guest: {error}"))?
            .join()
            .map_err(|_| "the WASI guest's thread panicked".to_string())
    })?;
    let host_call_timed_out = call.is_err();
    let call = call.unwrap_or_else(|_| Err(wasmtime::Error::msg("ISH_WASI_WALL_TIME")));
    let guest_exit_code = store.data().exit_code;
    let timed_out = is_timeout(host_call_timed_out, guest_exit_code, &call);

    let (stdout_bytes, stderr_bytes, output_truncated) = {
        let captured = captured_output
            .lock()
            .map_err(|_| "WASI output capture lock poisoned".to_string())?;
        (
            captured.stdout.clone(),
            captured.stderr.clone(),
            captured.truncated,
        )
    };
    if let Err(error) = call {
        if timed_out {
            return Ok(SandboxExecutionResult {
                exit_code: None,
                timed_out: true,
                output_truncated,
                stdout: bounded_output(stdout_bytes.clone(), output_limit, 0),
                stderr: bounded_output(stderr_bytes, output_limit, stdout_bytes.len()),
            });
        }
        if let Some(exit_code) = guest_exit_code {
            return Ok(SandboxExecutionResult {
                exit_code: Some(exit_code),
                timed_out: false,
                output_truncated,
                stdout: bounded_output(stdout_bytes.clone(), output_limit, 0),
                stderr: bounded_output(stderr_bytes, output_limit, stdout_bytes.len()),
            });
        }
        if output_truncated {
            return Ok(SandboxExecutionResult {
                exit_code: None,
                timed_out: false,
                output_truncated: true,
                stdout: bounded_output(stdout_bytes.clone(), output_limit, 0),
                stderr: bounded_output(stderr_bytes, output_limit, stdout_bytes.len()),
            });
        }
        if let Some(trap) = error.chain().find_map(|cause| cause.downcast_ref::<Trap>()) {
            return Err(format!("WASI guest trapped ({trap:?}): {error}"));
        }
        // WASI proc_exit is represented as a trap by Wasmtime. Preserve the
        // error for other guest traps instead of reporting success.
        return Err(format!("WASI guest trapped: {error}"));
    }

    if let Some(exit_code) = guest_exit_code {
        return Ok(SandboxExecutionResult {
            exit_code: Some(exit_code),
            timed_out: false,
            output_truncated,
            stdout: bounded_output(stdout_bytes.clone(), output_limit, 0),
            stderr: bounded_output(stderr_bytes, output_limit, stdout_bytes.len()),
        });
    }

    Ok(SandboxExecutionResult {
        exit_code: Some(0),
        timed_out: false,
        output_truncated,
        stderr: bounded_output(stderr_bytes, output_limit, stdout_bytes.len()),
        stdout: bounded_output(stdout_bytes, output_limit, 0),
    })
}

fn bounded_output(bytes: Vec<u8>, total_limit: usize, preceding_bytes: usize) -> Vec<u8> {
    bytes
        .into_iter()
        .take(total_limit.saturating_sub(preceding_bytes))
        .collect()
}

fn ensure_directory(root: &str) -> Result<(), String> {
    let path = Path::new(root);
    if !path.is_dir() {
        return Err(format!("sandbox root is not an existing directory: {root}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        compiled_module, execute_wasm, shared_wasm_engine, CappedOutput, WasmExecutionRequest,
    };
    use crate::os_sandbox::{SandboxIsolationLevel, SandboxLimits, SandboxProfile};
    use serde_json::json;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use std::time::{Duration, Instant};
    use tokio::io::AsyncWrite;

    const EMPTY_COMMAND: &[u8] = br#"(module (func (export "_start")))"#;

    #[test]
    fn abi_request_defaults_to_runtime_isolation_when_profile_is_omitted() {
        let request: super::WasmExecutionAbiRequest = serde_json::from_value(json!({
            "module": "AGFzbQEAAAA=",
            "fuel_limit": null
        }))
        .expect("omitted profile uses Rust's safe WASI default");
        assert_eq!(
            request.profile.required_isolation,
            SandboxIsolationLevel::Runtime
        );
        assert_eq!(
            request.profile.network,
            crate::os_sandbox::SandboxNetworkPolicy::Deny
        );
    }

    fn request(module: &[u8]) -> WasmExecutionRequest {
        WasmExecutionRequest {
            profile: SandboxProfile {
                required_isolation: SandboxIsolationLevel::Runtime,
                limits: SandboxLimits {
                    wall_time_ms: Some(1000),
                    memory_bytes: Some(2 * 65_536),
                    output_bytes: Some(64),
                    ..Default::default()
                },
                ..Default::default()
            },
            module: module.to_vec(),
            args: Vec::new(),
            env: BTreeMap::new(),
            stdin: Vec::new(),
            fuel_limit: Some(100_000),
        }
    }

    use std::collections::BTreeMap;

    #[test]
    fn runs_wasi_guest_with_no_ambient_io() {
        let result = execute_wasm(request(EMPTY_COMMAND)).unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(result.stdout.is_empty());
        assert!(result.stderr.is_empty());
    }

    #[test]
    fn reuses_compiled_module_for_identical_source() {
        let engine = shared_wasm_engine().unwrap();
        let first = compiled_module(engine, EMPTY_COMMAND).unwrap();
        let second = compiled_module(engine, EMPTY_COMMAND).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn rejects_network_cpu_time_and_non_runtime_isolation() {
        let mut network = request(EMPTY_COMMAND);
        network.profile.network = crate::os_sandbox::SandboxNetworkPolicy::Allow;
        assert!(execute_wasm(network).unwrap_err().contains("network"));

        let mut cpu = request(EMPTY_COMMAND);
        cpu.profile.limits.cpu_time_seconds = Some(1);
        assert!(execute_wasm(cpu).unwrap_err().contains("cpu_time_seconds"));

        let mut isolation = request(EMPTY_COMMAND);
        isolation.profile.required_isolation = SandboxIsolationLevel::Container;
        assert!(execute_wasm(isolation).unwrap_err().contains("isolation"));
    }

    #[test]
    fn rejects_invalid_module_and_too_small_memory() {
        assert!(execute_wasm(request(b"no wasm")).is_err());
        let mut tiny = request(EMPTY_COMMAND);
        tiny.profile.limits.memory_bytes = Some(100);
        assert!(execute_wasm(tiny).unwrap_err().contains("64 KiB"));
    }

    #[test]
    fn enforces_instruction_budget_and_wall_timeout() {
        let loop_module = br#"(module (func (export "_start") (loop $again (br $again))))"#;
        let mut fuel = request(loop_module);
        fuel.fuel_limit = Some(100);
        let fuel_result = execute_wasm(fuel);
        assert!(fuel_result.unwrap_err().contains("OutOfFuel"));

        let mut timeout = request(loop_module);
        timeout.profile.limits.wall_time_ms = Some(40);
        timeout.fuel_limit = Some(1_000_000_000_000);
        let result = execute_wasm(timeout).unwrap();
        assert!(result.timed_out);
    }

    /// Asleep in a host call, a guest runs no code that the epoch could interrupt.
    #[test]
    fn wall_timeout_ends_a_guest_asleep_in_a_host_call() {
        let sleeping = br#"(module
            (import "wasi_snapshot_preview1" "poll_oneoff"
                (func $poll (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (func (export "_start")
                (i32.store (i32.const 16) (i32.const 1))
                (i64.store (i32.const 24) (i64.const 30000000000))
                (drop (call $poll (i32.const 0) (i32.const 64) (i32.const 1) (i32.const 128)))))"#;
        let mut timeout = request(sleeping);
        timeout.profile.limits.wall_time_ms = Some(100);
        let started = Instant::now();
        let result = execute_wasm(timeout).unwrap();
        assert!(result.timed_out, "{result:?}");
        assert_eq!(result.exit_code, None);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn concurrent_guests_keep_independent_wall_time_deadlines() {
        let loop_module = br#"(module (func (export "_start") (loop $again (br $again))))"#;
        let engine = shared_wasm_engine().expect("shared WASM engine");
        super::ensure_shared_epoch_timer(engine).expect("shared epoch timer");
        compiled_module(engine, loop_module).expect("compile loop module");
        let start_barrier = Arc::new(std::sync::Barrier::new(2));

        let mut long_request = request(loop_module);
        long_request.profile.limits.wall_time_ms = Some(180);
        long_request.fuel_limit = Some(1_000_000_000_000);
        let long_barrier = Arc::clone(&start_barrier);
        let long_guest = std::thread::spawn(move || {
            long_barrier.wait();
            let started = Instant::now();
            let result = execute_wasm(long_request);
            (started.elapsed(), result)
        });

        let mut short_request = request(loop_module);
        short_request.profile.limits.wall_time_ms = Some(40);
        short_request.fuel_limit = Some(1_000_000_000_000);
        let short_barrier = Arc::clone(&start_barrier);
        let short_guest = std::thread::spawn(move || {
            short_barrier.wait();
            let started = Instant::now();
            let result = execute_wasm(short_request);
            (started.elapsed(), result)
        });

        let (long_elapsed, long_result) = long_guest.join().expect("long guest thread");
        let (short_elapsed, short_result) = short_guest.join().expect("short guest thread");

        assert!(short_result.expect("short timeout result").timed_out);
        assert!(long_result.expect("long timeout result").timed_out);
        assert!(
            long_elapsed >= Duration::from_millis(150),
            "the short guest's epoch tick interrupted the long guest after {long_elapsed:?}"
        );
        assert!(short_elapsed < long_elapsed);
    }

    #[test]
    fn bounds_guest_stdout() {
        let stdout_module = br#"(module
            (import "wasi_snapshot_preview1" "fd_write"
                (func $fd_write (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "\08\00\00\00\03\00\00\00")
            (data (i32.const 8) "abc")
            (func (export "_start")
                i32.const 1 i32.const 0 i32.const 1 i32.const 16 call $fd_write drop))"#;
        let mut bounded = request(stdout_module);
        bounded.profile.limits.output_bytes = Some(2);
        let result = execute_wasm(bounded).unwrap();
        assert!(result.output_truncated);
        assert_eq!(result.stdout.len(), 2);
    }

    #[test]
    fn exact_output_cap_is_not_truncated_and_both_streams_share_cap() {
        let exact = br#"(module
            (import "wasi_snapshot_preview1" "fd_write"
                (func $fd_write (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "\08\00\00\00\02\00\00\00")
            (data (i32.const 8) "ab")
            (func (export "_start")
                i32.const 1 i32.const 0 i32.const 1 i32.const 16 call $fd_write drop))"#;
        let mut exact_cap = request(exact);
        exact_cap.profile.limits.output_bytes = Some(2);
        let result = execute_wasm(exact_cap).unwrap();
        assert!(!result.output_truncated);
        assert_eq!(result.stdout, b"ab");

        let (mut stdout, mut stderr, capture) = CappedOutput::new_pair(3);
        let waker = std::task::Waker::noop();
        let mut context = Context::from_waker(waker);
        assert!(matches!(
            Pin::new(&mut stdout).poll_write(&mut context, b"ab"),
            Poll::Ready(Ok(2))
        ));
        assert!(matches!(
            Pin::new(&mut stderr).poll_write(&mut context, b"cd"),
            Poll::Ready(Ok(1))
        ));
        let captured = capture.lock().unwrap();
        assert_eq!(captured.stdout, b"ab");
        assert_eq!(captured.stderr, b"c");
        assert!(captured.truncated);
        assert_eq!(captured.stdout.len() + captured.stderr.len(), 3);
    }

    #[test]
    fn a_guest_that_returns_normally_keeps_its_stderr() {
        let module = br#"(module
            (import "wasi_snapshot_preview1" "fd_write"
                (func $fd_write (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "\08\00\00\00\03\00\00\00")
            (data (i32.const 8) "err")
            (func (export "_start")
                i32.const 2 i32.const 0 i32.const 1 i32.const 16 call $fd_write drop))"#;
        let result = execute_wasm(request(module)).unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.stderr, b"err");
    }

    /// A guest whose exit or trap comes as its limit passes: what ended it counts, not the time that was measured.
    #[test]
    fn only_the_wall_limit_is_a_timeout() {
        use super::is_timeout;
        use wasmtime::{Error, Trap};
        let interrupted = || Err(Error::from(Trap::Interrupt).context("in _start"));
        assert!(is_timeout(false, None, &interrupted()));
        assert!(is_timeout(true, None, &Err(Error::msg("the timer"))));
        assert!(!is_timeout(false, Some(0), &Err(Error::msg("exit"))));
        assert!(!is_timeout(true, Some(0), &Err(Error::msg("exit"))));
        assert!(!is_timeout(false, Some(0), &interrupted()));
        let trapped = Err(Error::from(Trap::UnreachableCodeReached));
        assert!(!is_timeout(false, None, &trapped));
        assert!(!is_timeout(false, None, &Err(Error::msg("a host error"))));
        assert!(!is_timeout(false, None, &Ok(())));
    }

    /// A sleep in the host that passes the limit is stopped at the limit, also when the guest would exit right after.
    #[test]
    fn a_host_sleep_past_the_wall_limit_is_a_timeout() {
        // Sleeps 30 s in a host call, far past the 200 ms limit, then exits: a stalled machine does not see the
        // sleep and the limit due at once.
        let module = br#"(module
            (import "wasi_snapshot_preview1" "poll_oneoff"
                (func $poll (param i32 i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
            (memory (export "memory") 1)
            (func (export "_start")
                i32.const 16 i32.const 1 i32.store
                i32.const 24 i64.const 30000000000 i64.store
                i32.const 0 i32.const 64 i32.const 1 i32.const 128 call $poll drop
                i32.const 0 call $exit))"#;
        let mut late = request(module);
        late.profile.limits.wall_time_ms = Some(200);
        let result = execute_wasm(late).unwrap();
        assert!(result.timed_out);
        assert_eq!(result.exit_code, None);
    }

    #[test]
    fn returns_wasi_exit_code() {
        let module = br#"(module
            (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
            (func (export "_start") i32.const 7 call $exit))"#;
        let result = execute_wasm(request(module)).unwrap();
        assert_eq!(result.exit_code, Some(7));
    }
}
