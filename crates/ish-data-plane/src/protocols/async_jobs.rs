use super::now_seconds;
use crate::private_fs;
use crate::types::Warning;
use parking_lot::{Mutex, RwLock};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

/// Classified failures raised while creating a durable async-job store.
/// Existing callers can keep using [`AsyncJobStore::open_sqlite`], while new
/// Rust and language bindings can branch on stable failure categories.
#[derive(Debug, thiserror::Error)]
pub enum AsyncJobStoreError {
    #[error("{0}")]
    InvalidPath(String),
    #[error("{0}")]
    PathIo(#[source] std::io::Error),
    #[error("{0}")]
    OpenDatabase(#[source] rusqlite::Error),
    #[error("{0}")]
    ConfigureDatabase(#[source] rusqlite::Error),
    #[error("{0}")]
    InitializeSchema(#[source] rusqlite::Error),
    #[error("{0}")]
    Migration(String),
    #[error("{0}")]
    Recovery(String),
    #[error("{0}")]
    Serialize(#[source] serde_json::Error),
    #[error("{0}")]
    Query(#[source] rusqlite::Error),
    #[error("{0}")]
    Deserialize(#[source] serde_json::Error),
    #[error("{0}")]
    InvalidLease(String),
    #[error("{0}")]
    RequiresDurable(String),
    #[error("{0}")]
    LeaseConflict(String),
    #[error("{0}")]
    UnknownJob(String),
    #[error("{0}")]
    InvalidOutcome(String),
    #[error("{0}")]
    InvalidName(String),
    #[error("{0}")]
    StateConflict(String),
    #[error("{0}")]
    InvalidUpdatedState(String),
}

fn active_async_job_sessions() -> &'static Mutex<HashSet<String>> {
    static SESSIONS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashSet::new()))
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> *mut c_void;
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: u32 = 5;

    unsafe {
        let sync_handle = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if !sync_handle.is_null() {
            let alive = WaitForSingleObject(sync_handle, 0) == WAIT_TIMEOUT;
            CloseHandle(sync_handle);
            return alive;
        }
        if GetLastError() != ERROR_ACCESS_DENIED {
            return false;
        }
        let query_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if query_handle.is_null() {
            // Access denied means the PID may still be active. Fail closed to
            // avoid interrupting a live process whose details we cannot read.
            GetLastError() == ERROR_ACCESS_DENIED
        } else {
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(query_handle, &mut exit_code);
            CloseHandle(query_handle);
            ok == 0 || exit_code == STILL_ACTIVE
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn process_is_alive(_pid: u32) -> bool {
    true
}

/// Where the process that owns a job runs: the machine's name, which boot of it, and which process id namespace.
/// A process id says something only within one boot and namespace (two containers may share the database, not their
/// process ids).
#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnerHost {
    name: String,
    boot: String,
    pid_space: String,
}

#[derive(Debug, PartialEq, Eq)]
enum OwnerPids {
    /// This process id space: a process id can be looked up.
    Here,
    /// An earlier boot of this machine: its processes are gone.
    Gone,
    /// Another machine or container: whether the owner runs cannot be told.
    Unknown,
}

impl OwnerHost {
    fn current() -> &'static Self {
        static CURRENT: OnceLock<OwnerHost> = OnceLock::new();
        CURRENT.get_or_init(|| {
            let (name, boot, pid_space) = host_identity();
            Self {
                name,
                boot,
                pid_space,
            }
        })
    }

    fn encode(&self) -> String {
        json!([self.name, self.boot, self.pid_space]).to_string()
    }

    /// How the process ids of the owner stored as `owner` relate to those of this process. A job of a release that
    /// stored no owner host (`""`) is looked up here.
    fn pids_of(&self, owner: &str) -> OwnerPids {
        if owner.is_empty() {
            return OwnerPids::Here;
        }
        let Ok((name, boot, pid_space)) = serde_json::from_str::<(String, String, String)>(owner)
        else {
            return OwnerPids::Unknown;
        };
        if boot == self.boot && pid_space == self.pid_space {
            OwnerPids::Here
        } else if name == self.name && !boot.is_empty() && boot != self.boot {
            OwnerPids::Gone
        } else {
            OwnerPids::Unknown
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn host_identity() -> (String, String, String) {
    let text = |path: &str| {
        std::fs::read_to_string(path)
            .map(|text| text.trim().to_string())
            .unwrap_or_default()
    };
    let pid_space = std::fs::read_link("/proc/self/ns/pid")
        .map(|link| link.to_string_lossy().into_owned())
        .unwrap_or_default();
    (
        text("/proc/sys/kernel/hostname"),
        text("/proc/sys/kernel/random/boot_id"),
        pid_space,
    )
}

#[cfg(target_os = "macos")]
fn host_identity() -> (String, String, String) {
    fn text(buffer: &[u8]) -> String {
        let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
        String::from_utf8_lossy(&buffer[..end]).into_owned()
    }
    let mut name = [0u8; 256];
    let mut boot = [0u8; 64];
    let mut length = boot.len();
    // SAFETY: each call writes at most the length it is given into its buffer.
    unsafe {
        if libc::gethostname(name.as_mut_ptr().cast(), name.len()) != 0 {
            name[0] = 0;
        }
        if libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            boot.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            boot[0] = 0;
        }
    }
    (text(&name), text(&boot), String::new())
}

/// Elsewhere there is no boot identity: a computer of another name (a Windows container has its own) is another one.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn host_identity() -> (String, String, String) {
    let name = std::env::var("COMPUTERNAME").unwrap_or_default();
    (name.clone(), String::new(), name)
}

struct SqliteAsyncJobs {
    connection: Mutex<Connection>,
    owner_token: String,
    warnings: Vec<Warning>,
}

impl Drop for SqliteAsyncJobs {
    fn drop(&mut self) {
        if let Some(mut connection) = self.connection.try_lock() {
            if let Ok(tx) = connection.transaction_with_behavior(TransactionBehavior::Immediate) {
                let now = now_seconds();
                let interrupted = tx
                    .prepare("SELECT job_id, payload FROM ish_async_jobs WHERE status='running' AND owner_token=?1 AND claim_token IS NULL")
                    .and_then(|mut statement| {
                        statement
                            .query_map([&self.owner_token], |row| {
                                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                            })?
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .unwrap_or_default();
                for (job_id, payload) in interrupted {
                    let Ok(mut job) = serde_json::from_str::<Value>(&payload) else {
                        continue;
                    };
                    job["status"] = Value::String("interrupted".to_string());
                    job["completed_at"] = json!(now);
                    job["error"] = Value::String(
                        "Owning async job store was closed before a terminal result was recorded; verify external effects before reconciliation.".to_string(),
                    );
                    let Ok(encoded) = serde_json::to_string(&job) else {
                        continue;
                    };
                    let _ = tx.execute(
                        "UPDATE ish_async_jobs SET payload=?1, status='interrupted', completed_at=?2 WHERE job_id=?3 AND status='running' AND owner_token=?4 AND claim_token IS NULL",
                        params![encoded, now, job_id, self.owner_token],
                    );
                }
                let _ = tx.commit();
            }
        }
        active_async_job_sessions().lock().remove(&self.owner_token);
    }
}

/// The most jobs that have ended a store in memory keeps; the one that ended first goes. A durable store keeps
/// every job.
const MAX_FINISHED_JOBS: usize = 1_000;

fn new_job_id() -> String {
    format!("job_{}", &Uuid::new_v4().simple().to_string()[..8])
}

/// `drawn()` until it gives an id that no job of `jobs` has: a job is never written over.
fn unused_job_id(jobs: &BTreeMap<String, Value>, mut drawn: impl FnMut() -> String) -> String {
    loop {
        let job_id = drawn();
        if !jobs.contains_key(&job_id) {
            return job_id;
        }
    }
}

/// Removes the jobs that ended first until [`MAX_FINISHED_JOBS`] ended ones are left.
fn forget_old_jobs(jobs: &mut BTreeMap<String, Value>) {
    let ended = |job: &Value| job.get("status").and_then(Value::as_str) != Some("running");
    let at = |job: &Value| {
        job.get("completed_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    };
    let mut over = jobs.values().filter(|job| ended(job)).count();
    over = over.saturating_sub(MAX_FINISHED_JOBS);
    while over > 0 {
        let first = jobs
            .iter()
            .filter(|(_, job)| ended(job))
            .min_by(|(_, a), (_, b)| at(a).total_cmp(&at(b)))
            .map(|(job_id, _)| job_id.clone());
        let Some(first) = first else { return };
        jobs.remove(&first);
        over -= 1;
    }
}

/// SQLite `synchronous` setting of a durable job store when none is requested.
pub const DEFAULT_ASYNC_JOBS_SQLITE_SYNCHRONOUS: &str = "FULL";

#[derive(Clone, Default)]
pub struct AsyncJobStore {
    jobs: Arc<RwLock<BTreeMap<String, Value>>>,
    sqlite: Option<Arc<SqliteAsyncJobs>>,
}

impl AsyncJobStore {
    /// The SQLite `synchronous` setting of a durable store's connection, read back from SQLite;
    /// `None` for an in-memory store.
    pub fn sqlite_synchronous(&self) -> Option<&'static str> {
        let sqlite = self.sqlite.as_ref()?;
        let level = sqlite
            .connection
            .lock()
            .query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))
            .ok()?;
        Some(match level {
            0 => "OFF",
            1 => "NORMAL",
            2 => "FULL",
            _ => "EXTRA",
        })
    }

    pub fn validate_subagent_name(name: &str) -> Result<(), AsyncJobStoreError> {
        if name.trim().is_empty() {
            return Err(AsyncJobStoreError::InvalidName(
                "subagent name must not be blank".to_string(),
            ));
        }
        Ok(())
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Open a multi-process durable store. Each store instance owns only jobs
    /// it creates. On open and durable reads, stale jobs are marked
    /// `interrupted` only after confirming their owning process has exited; a
    /// job owned on another machine or in another process id namespace (another
    /// container) stays `running`, since that cannot be confirmed here.
    /// Running jobs may also be claimed with expiring, token-validated worker
    /// leases. Interrupted jobs are never automatically re-executed.
    /// [`AsyncJobStore::open_sqlite`] with a SQLite `synchronous` setting; `None` keeps the default.
    pub fn open_sqlite_with_synchronous(
        path: impl AsRef<Path>,
        synchronous: Option<&str>,
    ) -> Result<Self, String> {
        Self::try_open_sqlite_with_synchronous(path, synchronous).map_err(|error| error.to_string())
    }

    pub fn open_sqlite(path: impl AsRef<Path>) -> Result<Self, String> {
        Self::try_open_sqlite(path).map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::open_sqlite`]. Error display
    /// strings remain identical to the legacy constructor.
    pub fn try_open_sqlite(path: impl AsRef<Path>) -> Result<Self, AsyncJobStoreError> {
        Self::try_open_sqlite_with_synchronous(path, None)
    }

    /// [`AsyncJobStore::try_open_sqlite`] with a SQLite `synchronous` setting (`OFF`, `NORMAL`,
    /// `FULL` or `EXTRA`); `None` keeps [`DEFAULT_ASYNC_JOBS_SQLITE_SYNCHRONOUS`].
    pub fn try_open_sqlite_with_synchronous(
        path: impl AsRef<Path>,
        synchronous: Option<&str>,
    ) -> Result<Self, AsyncJobStoreError> {
        let (path, warnings) = prepare_database(path.as_ref(), std::env::home_dir())?;
        let owner_token = Uuid::new_v4().to_string();
        let mut connection = Connection::open(&path).map_err(AsyncJobStoreError::OpenDatabase)?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(AsyncJobStoreError::ConfigureDatabase)?;
        connection
            .pragma_update(
                None,
                "synchronous",
                synchronous.unwrap_or(DEFAULT_ASYNC_JOBS_SQLITE_SYNCHRONOUS),
            )
            .map_err(AsyncJobStoreError::ConfigureDatabase)?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS ish_async_jobs (
                    job_id TEXT PRIMARY KEY,
                    payload TEXT NOT NULL,
                    status TEXT NOT NULL,
                    started_at REAL NOT NULL,
                    completed_at REAL,
                    owner_pid INTEGER NOT NULL DEFAULT 0,
                    owner_token TEXT NOT NULL DEFAULT '',
                    owner_host TEXT NOT NULL DEFAULT '',
                    claim_worker TEXT,
                    claim_token TEXT,
                    lease_expires_at REAL,
                    claim_attempt INTEGER NOT NULL DEFAULT 0
                );",
            )
            .map_err(AsyncJobStoreError::InitializeSchema)?;

        ensure_async_job_owner_columns(&mut connection).map_err(AsyncJobStoreError::Migration)?;

        recover_dead_owner_jobs(&mut connection, None).map_err(AsyncJobStoreError::Recovery)?;
        active_async_job_sessions()
            .lock()
            .insert(owner_token.clone());

        Ok(Self {
            jobs: Arc::new(RwLock::new(BTreeMap::new())),
            sqlite: Some(Arc::new(SqliteAsyncJobs {
                connection: Mutex::new(connection),
                owner_token,
                warnings,
            })),
        })
    }

    /// What opening the store could not do to keep its files readable by their owner only (empty when
    /// nothing went wrong).
    pub fn warnings(&self) -> &[Warning] {
        self.sqlite.as_ref().map_or(&[], |sqlite| &sqlite.warnings)
    }

    pub fn is_persistent(&self) -> bool {
        self.sqlite.is_some()
    }

    pub fn create(&self, subagent_name: &str, prompt: &str) -> Result<Value, String> {
        self.try_create(subagent_name, prompt)
            .map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::create`].
    pub fn try_create(
        &self,
        subagent_name: &str,
        prompt: &str,
    ) -> Result<Value, AsyncJobStoreError> {
        Self::validate_subagent_name(subagent_name)?;
        // A durable store refuses an id it has; the store in memory draws another one, under its lock.
        let mut jobs = self.sqlite.is_none().then(|| self.jobs.write());
        let job_id = match &jobs {
            Some(jobs) => unused_job_id(jobs, new_job_id),
            None => new_job_id(),
        };
        let job = json!({"job_id":job_id,"subagent_name":subagent_name,"prompt":prompt,"started_at":now_seconds(),"status":"running","result":null,"error":null,"completed_at":null});
        if let Some(sqlite) = &self.sqlite {
            let encoded = serde_json::to_string(&job).map_err(AsyncJobStoreError::Serialize)?;
            sqlite
                .connection
                .lock()
                .execute(
                    "INSERT INTO ish_async_jobs(job_id,payload,status,started_at,owner_pid,owner_token,owner_host) VALUES (?1,?2,'running',?3,?4,?5,?6)",
                    params![job_id, encoded, now_seconds(), std::process::id(), sqlite.owner_token, OwnerHost::current().encode()],
                )
                .map_err(AsyncJobStoreError::Query)?;
        } else if let Some(jobs) = &mut jobs {
            jobs.insert(job_id, job.clone());
        }
        Ok(job)
    }

    pub fn get(&self, job_id: &str) -> Result<Option<Value>, String> {
        self.try_get(job_id).map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::get`].
    pub fn try_get(&self, job_id: &str) -> Result<Option<Value>, AsyncJobStoreError> {
        if let Some(sqlite) = &self.sqlite {
            let mut connection = sqlite.connection.lock();
            recover_dead_owner_jobs(&mut connection, Some(job_id))
                .map_err(AsyncJobStoreError::Recovery)?;
            let encoded: Option<String> = connection
                .query_row(
                    "SELECT payload FROM ish_async_jobs WHERE job_id=?1",
                    [job_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(AsyncJobStoreError::Query)?;
            encoded
                .map(|payload| {
                    serde_json::from_str(&payload).map_err(AsyncJobStoreError::Deserialize)
                })
                .transpose()
        } else {
            Ok(self.jobs.read().get(job_id).cloned())
        }
    }

    pub fn list(&self) -> Result<Vec<Value>, String> {
        self.try_list().map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::list`].
    pub fn try_list(&self) -> Result<Vec<Value>, AsyncJobStoreError> {
        if let Some(sqlite) = &self.sqlite {
            let mut connection = sqlite.connection.lock();
            recover_dead_owner_jobs(&mut connection, None).map_err(AsyncJobStoreError::Recovery)?;
            let mut statement = connection
                .prepare("SELECT payload FROM ish_async_jobs ORDER BY started_at, job_id")
                .map_err(AsyncJobStoreError::Query)?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(AsyncJobStoreError::Query)?
                .map(|row| {
                    let payload = row.map_err(AsyncJobStoreError::Query)?;
                    serde_json::from_str(&payload).map_err(AsyncJobStoreError::Deserialize)
                })
                .collect();
            rows
        } else {
            Ok(self.jobs.read().values().cloned().collect())
        }
    }

    /// Atomically claim the oldest unclaimed or expired running job. The
    /// opaque token must accompany every worker mutation; it is returned only
    /// to the claimant and omitted from ordinary get/list payloads. Lease
    /// expiry permits another worker to adopt the job, but does not invoke its
    /// callback. Callers must decide whether resuming is safe after uncertain
    /// external side effects.
    pub fn claim_next(&self, worker_id: &str, lease_seconds: f64) -> Result<Option<Value>, String> {
        self.try_claim_next(worker_id, lease_seconds)
            .map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::claim_next`].
    pub fn try_claim_next(
        &self,
        worker_id: &str,
        lease_seconds: f64,
    ) -> Result<Option<Value>, AsyncJobStoreError> {
        validate_async_job_lease(worker_id, lease_seconds)
            .map_err(AsyncJobStoreError::InvalidLease)?;
        let sqlite = self.sqlite.as_ref().ok_or_else(|| {
            AsyncJobStoreError::RequiresDurable(
                "Claimable async job leases require a durable SQLite store".to_string(),
            )
        })?;
        let mut connection = sqlite.connection.lock();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(AsyncJobStoreError::Query)?;
        let now = now_seconds();
        let candidate: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT job_id, payload, claim_attempt FROM ish_async_jobs
                 WHERE status='running' AND (claim_token IS NULL OR lease_expires_at <= ?1)
                 ORDER BY started_at, job_id LIMIT 1",
                [now],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(AsyncJobStoreError::Query)?;
        let Some((job_id, payload, previous_attempt)) = candidate else {
            tx.commit().map_err(AsyncJobStoreError::Query)?;
            return Ok(None);
        };
        let token = Uuid::new_v4().to_string();
        let expires_at = now + lease_seconds;
        let attempt = previous_attempt.saturating_add(1);
        let changed = tx
            .execute(
                "UPDATE ish_async_jobs SET claim_worker=?1, claim_token=?2,
                    lease_expires_at=?3, claim_attempt=?4
                 WHERE job_id=?5 AND status='running'
                    AND (claim_token IS NULL OR lease_expires_at <= ?6)",
                params![worker_id, token, expires_at, attempt, job_id, now],
            )
            .map_err(AsyncJobStoreError::Query)?;
        if changed != 1 {
            tx.commit().map_err(AsyncJobStoreError::Query)?;
            return Ok(None);
        }
        tx.commit().map_err(AsyncJobStoreError::Query)?;
        let mut job: Value =
            serde_json::from_str(&payload).map_err(AsyncJobStoreError::Deserialize)?;
        job["claim"] = json!({
            "worker_id": worker_id,
            "token": token,
            "expires_at": expires_at,
            "attempt": attempt,
        });
        Ok(Some(job))
    }

    /// Extend a live lease. Expired or superseded tokens cannot be renewed.
    pub fn renew_claim(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        lease_seconds: f64,
    ) -> Result<Value, String> {
        self.try_renew_claim(job_id, worker_id, claim_token, lease_seconds)
            .map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::renew_claim`].
    pub fn try_renew_claim(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        lease_seconds: f64,
    ) -> Result<Value, AsyncJobStoreError> {
        validate_async_job_lease(worker_id, lease_seconds)
            .map_err(AsyncJobStoreError::InvalidLease)?;
        let sqlite = self.sqlite.as_ref().ok_or_else(|| {
            AsyncJobStoreError::RequiresDurable(
                "Claimable async job leases require a durable SQLite store".to_string(),
            )
        })?;
        let mut connection = sqlite.connection.lock();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(AsyncJobStoreError::Query)?;
        let now = now_seconds();
        let expires_at = now + lease_seconds;
        let changed = tx
            .execute(
                "UPDATE ish_async_jobs SET lease_expires_at=?1
                 WHERE job_id=?2 AND status='running' AND claim_worker=?3
                    AND claim_token=?4 AND lease_expires_at > ?5",
                params![expires_at, job_id, worker_id, claim_token, now],
            )
            .map_err(AsyncJobStoreError::Query)?;
        if changed != 1 {
            return Err(AsyncJobStoreError::LeaseConflict(format!(
                "Async job lease for '{job_id}' is expired or no longer owned by this worker"
            )));
        }
        let mut job = load_async_job_typed(&tx, job_id)?;
        let attempt: i64 = tx
            .query_row(
                "SELECT claim_attempt FROM ish_async_jobs WHERE job_id=?1",
                [job_id],
                |row| row.get(0),
            )
            .map_err(AsyncJobStoreError::Query)?;
        tx.commit().map_err(AsyncJobStoreError::Query)?;
        job["claim"] = json!({
            "worker_id": worker_id,
            "token": claim_token,
            "expires_at": expires_at,
            "attempt": attempt,
        });
        Ok(job)
    }

    /// Release a claim back to the queue. An expired token may release only
    /// while it has not been superseded by another worker.
    pub fn release_claim(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
    ) -> Result<(), String> {
        self.try_release_claim(job_id, worker_id, claim_token)
            .map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::release_claim`].
    pub fn try_release_claim(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
    ) -> Result<(), AsyncJobStoreError> {
        let sqlite = self.sqlite.as_ref().ok_or_else(|| {
            AsyncJobStoreError::RequiresDurable(
                "Claimable async job leases require a durable SQLite store".to_string(),
            )
        })?;
        let changed = sqlite.connection.lock().execute(
            "UPDATE ish_async_jobs SET claim_worker=NULL, claim_token=NULL, lease_expires_at=NULL
             WHERE job_id=?1 AND status='running' AND claim_worker=?2 AND claim_token=?3",
            params![job_id, worker_id, claim_token],
        ).map_err(AsyncJobStoreError::Query)?;
        if changed != 1 {
            return Err(AsyncJobStoreError::LeaseConflict(format!(
                "Async job lease for '{job_id}' is no longer owned by this worker"
            )));
        }
        Ok(())
    }

    /// Complete a running job only with its current, unexpired worker lease.
    pub fn complete_claimed(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        result: &str,
    ) -> Result<Value, String> {
        self.try_complete_claimed(job_id, worker_id, claim_token, result)
            .map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::complete_claimed`].
    pub fn try_complete_claimed(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        result: &str,
    ) -> Result<Value, AsyncJobStoreError> {
        self.update_claimed_typed(job_id, worker_id, claim_token, |job| {
            job["status"] = Value::String("completed".into());
            job["result"] = Value::String(result.into());
            job["completed_at"] = json!(now_seconds());
        })
    }

    /// Fail a running job only with its current, unexpired worker lease.
    pub fn fail_claimed(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        error: &str,
    ) -> Result<Value, String> {
        self.try_fail_claimed(job_id, worker_id, claim_token, error)
            .map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::fail_claimed`].
    pub fn try_fail_claimed(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        error: &str,
    ) -> Result<Value, AsyncJobStoreError> {
        self.update_claimed_typed(job_id, worker_id, claim_token, |job| {
            job["status"] = Value::String("failed".into());
            // A job's error is data the supervisor reads: it names no failed host callback.
            job["error"] = Value::String(crate::callback_failure::strip(error).into_owned());
            job["completed_at"] = json!(now_seconds());
        })
    }

    /// Append worker guidance only while presenting the current, unexpired
    /// lease token.
    pub fn update_prompt_claimed(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        message: &str,
    ) -> Result<Value, String> {
        self.try_update_prompt_claimed(job_id, worker_id, claim_token, message)
            .map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::update_prompt_claimed`].
    pub fn try_update_prompt_claimed(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        message: &str,
    ) -> Result<Value, AsyncJobStoreError> {
        self.update_claimed_typed(job_id, worker_id, claim_token, |job| {
            let prompt = job.get("prompt").and_then(Value::as_str).unwrap_or("");
            job["prompt"] = Value::String(format!("{prompt}\n\n[Updated Guidance]: {message}"));
        })
    }

    /// Cancel a running job only with its current, unexpired worker lease.
    pub fn cancel_claimed(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
    ) -> Result<Value, String> {
        self.try_cancel_claimed(job_id, worker_id, claim_token)
            .map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::cancel_claimed`].
    pub fn try_cancel_claimed(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
    ) -> Result<Value, AsyncJobStoreError> {
        self.update_claimed_typed(job_id, worker_id, claim_token, |job| {
            job["status"] = Value::String("cancelled".into());
            job["result"] = Value::String("Job was cancelled by supervisor.".into());
            job["completed_at"] = json!(now_seconds());
        })
    }

    fn update_claimed_typed(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        update: impl FnOnce(&mut Value),
    ) -> Result<Value, AsyncJobStoreError> {
        let sqlite = self.sqlite.as_ref().ok_or_else(|| {
            AsyncJobStoreError::RequiresDurable(
                "Claimable async job leases require a durable SQLite store".to_string(),
            )
        })?;
        let mut connection = sqlite.connection.lock();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(AsyncJobStoreError::Query)?;
        let now = now_seconds();
        let lease: Option<f64> = tx
            .query_row(
                "SELECT lease_expires_at FROM ish_async_jobs
                 WHERE job_id=?1 AND status='running' AND claim_worker=?2 AND claim_token=?3",
                params![job_id, worker_id, claim_token],
                |row| row.get(0),
            )
            .optional()
            .map_err(AsyncJobStoreError::Query)?;
        if !lease.is_some_and(|expires_at| expires_at > now) {
            return Err(AsyncJobStoreError::LeaseConflict(format!(
                "Async job lease for '{job_id}' is expired or no longer owned by this worker",
            )));
        }
        let mut job = load_async_job_typed(&tx, job_id)?;
        update(&mut job);
        let status = job["status"].as_str().ok_or_else(|| {
            AsyncJobStoreError::InvalidUpdatedState("Updated job has no status".to_string())
        })?;
        let completed_at = job["completed_at"].as_f64();
        let encoded = serde_json::to_string(&job).map_err(AsyncJobStoreError::Serialize)?;
        // The lease ends with the job: a job that stays `running` is still its worker's.
        tx.execute(
            "UPDATE ish_async_jobs SET payload=?1, status=?2, completed_at=?3,
                claim_worker=CASE WHEN ?2='running' THEN claim_worker END,
                claim_token=CASE WHEN ?2='running' THEN claim_token END,
                lease_expires_at=CASE WHEN ?2='running' THEN lease_expires_at END
             WHERE job_id=?4 AND claim_worker=?5 AND claim_token=?6",
            params![
                encoded,
                status,
                completed_at,
                job_id,
                worker_id,
                claim_token
            ],
        )
        .map_err(AsyncJobStoreError::Query)?;
        tx.commit().map_err(AsyncJobStoreError::Query)?;
        Ok(job)
    }

    pub fn update_prompt(&self, job_id: &str, message: &str) -> Result<Value, String> {
        self.try_update_prompt(job_id, message)
            .map_err(|error| error.to_string())
    }

    pub fn try_update_prompt(
        &self,
        job_id: &str,
        message: &str,
    ) -> Result<Value, AsyncJobStoreError> {
        self.try_update_running(job_id, |job| {
            let prompt = job.get("prompt").and_then(Value::as_str).unwrap_or("");
            job["prompt"] = Value::String(format!("{prompt}\n\n[Updated Guidance]: {message}"));
        })
    }

    pub fn complete(&self, job_id: &str, result: &str) -> Result<Value, String> {
        self.try_complete(job_id, result)
            .map_err(|error| error.to_string())
    }

    pub fn try_complete(&self, job_id: &str, result: &str) -> Result<Value, AsyncJobStoreError> {
        self.try_update_running(job_id, |job| {
            job["status"] = Value::String("completed".into());
            job["result"] = Value::String(result.into());
            job["completed_at"] = json!(now_seconds());
        })
    }

    pub fn fail(&self, job_id: &str, error: &str) -> Result<Value, String> {
        self.try_fail(job_id, error)
            .map_err(|error| error.to_string())
    }

    pub fn try_fail(&self, job_id: &str, error: &str) -> Result<Value, AsyncJobStoreError> {
        self.try_update_running(job_id, |job| {
            job["status"] = Value::String("failed".into());
            // A job's error is data the supervisor reads: it names no failed host callback.
            job["error"] = Value::String(crate::callback_failure::strip(error).into_owned());
            job["completed_at"] = json!(now_seconds());
        })
    }

    pub fn cancel(&self, job_id: &str) -> Result<Value, String> {
        self.try_cancel(job_id).map_err(|error| error.to_string())
    }

    /// Apply a callback outcome only while the job is still running. The
    /// status check and terminal write are race-safe for SQLite and memory
    /// stores; a late callback returns the already-recorded job unchanged.
    pub fn record_callback_result(
        &self,
        job_id: &str,
        result: &str,
        error: Option<&str>,
        cancelled: bool,
    ) -> Result<(bool, Option<Value>), String> {
        let Some(current) = self.try_get(job_id).map_err(|value| value.to_string())? else {
            return Ok((false, None));
        };
        if current.get("status").and_then(Value::as_str) != Some("running") {
            return Ok((false, Some(current)));
        }
        let transition = if cancelled {
            self.try_cancel(job_id)
        } else if let Some(error) = error {
            self.try_fail(job_id, error)
        } else {
            self.try_complete(job_id, result)
        };
        match transition {
            Ok(job) => Ok((true, Some(job))),
            Err(AsyncJobStoreError::StateConflict(_)) => {
                let current = self.try_get(job_id).map_err(|value| value.to_string())?;
                Ok((false, current))
            }
            Err(error) => Err(error.to_string()),
        }
    }

    pub fn try_cancel(&self, job_id: &str) -> Result<Value, AsyncJobStoreError> {
        self.try_update_running(job_id, |job| {
            job["status"] = Value::String("cancelled".into());
            job["result"] = Value::String("Job was cancelled by supervisor.".into());
            job["completed_at"] = json!(now_seconds());
        })
    }

    /// Reconcile an interrupted job using operator-supplied external truth.
    /// This records the outcome and never invokes the subagent callback.
    pub fn reconcile(&self, job_id: &str, outcome: &str, detail: &str) -> Result<Value, String> {
        self.try_reconcile(job_id, outcome, detail)
            .map_err(|error| error.to_string())
    }

    /// Typed counterpart to [`AsyncJobStore::reconcile`].
    pub fn try_reconcile(
        &self,
        job_id: &str,
        outcome: &str,
        detail: &str,
    ) -> Result<Value, AsyncJobStoreError> {
        if !matches!(outcome, "completed" | "failed" | "cancelled") {
            return Err(AsyncJobStoreError::InvalidOutcome(
                "Outcome must be completed, failed, or cancelled".to_string(),
            ));
        }
        let update = |job: &mut Value| {
            job["status"] = Value::String(outcome.to_string());
            job["completed_at"] = json!(now_seconds());
            match outcome {
                "completed" => {
                    job["result"] = Value::String(detail.to_string());
                    job["error"] = Value::Null;
                }
                "failed" => job["error"] = Value::String(detail.to_string()),
                "cancelled" => job["error"] = Value::String(detail.to_string()),
                _ => unreachable!(),
            }
        };
        self.try_update_status(job_id, "interrupted", update)
    }

    fn try_update_running(
        &self,
        job_id: &str,
        update: impl FnOnce(&mut Value),
    ) -> Result<Value, AsyncJobStoreError> {
        self.try_update_status(job_id, "running", update)
    }

    fn try_update_status(
        &self,
        job_id: &str,
        expected_status: &str,
        update: impl FnOnce(&mut Value),
    ) -> Result<Value, AsyncJobStoreError> {
        if let Some(sqlite) = &self.sqlite {
            let mut connection = sqlite.connection.lock();
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(AsyncJobStoreError::Query)?;
            let payload: Option<String> = tx
                .query_row(
                    "SELECT payload FROM ish_async_jobs WHERE job_id=?1",
                    [job_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(AsyncJobStoreError::Query)?;
            let payload = payload
                .ok_or_else(|| AsyncJobStoreError::UnknownJob(format!("Unknown job '{job_id}'")))?;
            let mut job: Value =
                serde_json::from_str(&payload).map_err(AsyncJobStoreError::Deserialize)?;
            let claim_token: Option<String> = tx
                .query_row(
                    "SELECT claim_token FROM ish_async_jobs WHERE job_id=?1",
                    [job_id],
                    |row| row.get(0),
                )
                .map_err(AsyncJobStoreError::Query)?;
            if expected_status == "running" && claim_token.is_some() {
                return Err(AsyncJobStoreError::StateConflict(format!(
                    "Job '{job_id}' is claimed; use the worker lease token to update it"
                )));
            }
            if job.get("status").and_then(Value::as_str) != Some(expected_status) {
                return Err(AsyncJobStoreError::StateConflict(format!(
                    "Job '{job_id}' is not {expected_status}; current status is {}",
                    job.get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                )));
            }
            update(&mut job);
            let status = job.get("status").and_then(Value::as_str).ok_or_else(|| {
                AsyncJobStoreError::InvalidUpdatedState("Updated job has no status".into())
            })?;
            let completed_at = job.get("completed_at").and_then(Value::as_f64);
            let encoded = serde_json::to_string(&job).map_err(AsyncJobStoreError::Serialize)?;
            tx.execute(
                "UPDATE ish_async_jobs SET payload=?1, status=?2, completed_at=?3 WHERE job_id=?4",
                params![encoded, status, completed_at, job_id],
            )
            .map_err(AsyncJobStoreError::Query)?;
            tx.commit().map_err(AsyncJobStoreError::Query)?;
            Ok(job)
        } else {
            let mut jobs = self.jobs.write();
            let job = jobs
                .get_mut(job_id)
                .ok_or_else(|| AsyncJobStoreError::UnknownJob(format!("Unknown job '{job_id}'")))?;
            if job.get("status").and_then(Value::as_str) != Some(expected_status) {
                return Err(AsyncJobStoreError::StateConflict(format!(
                    "Job '{job_id}' is not {expected_status}; current status is {}",
                    job.get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                )));
            }
            update(job);
            let updated = job.clone();
            forget_old_jobs(&mut jobs);
            Ok(updated)
        }
    }
}

/// Interrupt the running jobs whose owner is gone: `only` that job, else all of them.
fn recover_dead_owner_jobs(connection: &mut Connection, only: Option<&str>) -> Result<(), String> {
    // Read first: the database's write lock is taken only when there is something to write.
    if dead_owner_jobs(connection, only)?.is_empty() {
        return Ok(());
    }
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    for (job_id, payload) in dead_owner_jobs(&tx, only)? {
        let mut job: Value = serde_json::from_str(&payload).map_err(|error| error.to_string())?;
        job["status"] = Value::String("interrupted".to_string());
        job["error"] = Value::String(
            "Owning process stopped before recording a terminal result; verify external effects before reconciliation.".to_string(),
        );
        job["completed_at"] = json!(now_seconds());
        let encoded = serde_json::to_string(&job).map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE ish_async_jobs SET payload=?1, status='interrupted', completed_at=?2 WHERE job_id=?3 AND status='running' AND claim_token IS NULL",
            params![encoded, now_seconds(), job_id],
        )
        .map_err(|error| error.to_string())?;
    }
    tx.commit().map_err(|error| error.to_string())?;
    Ok(())
}

/// The id and payload of each running job whose owner is gone.
fn dead_owner_jobs(
    connection: &Connection,
    only: Option<&str>,
) -> Result<Vec<(String, String)>, String> {
    // A claimed job is governed by the worker's lease, not by the process that enqueued it;
    // an expired claim stays eligible for adoption.
    let mut statement = connection
        .prepare("SELECT job_id, payload, owner_pid, owner_token, owner_host FROM ish_async_jobs WHERE status='running' AND claim_token IS NULL AND (?1 IS NULL OR job_id=?1)")
        .map_err(|error| error.to_string())?;
    let unresolved = statement
        .query_map([only], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let active_sessions = active_async_job_sessions().lock();
    Ok(unresolved
        .into_iter()
        .filter(|(_, _, owner_pid, session_token, owner_host)| {
            // a number that is no process id names no running owner
            let owner_is_active = match OwnerHost::current().pids_of(owner_host) {
                OwnerPids::Here => match u32::try_from(*owner_pid) {
                    Ok(pid) if pid == std::process::id() => active_sessions.contains(session_token),
                    Ok(pid) => process_is_alive(pid),
                    Err(_) => false,
                },
                OwnerPids::Gone => false,
                OwnerPids::Unknown => true,
            };
            !owner_is_active
        })
        .map(|(job_id, payload, ..)| (job_id, payload))
        .collect())
}

fn ensure_async_job_owner_columns(connection: &mut Connection) -> Result<(), String> {
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let mut statement = tx
        .prepare("PRAGMA table_info(ish_async_jobs)")
        .map_err(|error| error.to_string())?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| error.to_string())?
        .collect::<Result<HashSet<_>, _>>()
        .map_err(|error| error.to_string())?;
    drop(statement);
    if !columns.contains("owner_pid") {
        tx.execute(
            "ALTER TABLE ish_async_jobs ADD COLUMN owner_pid INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    if !columns.contains("owner_token") {
        tx.execute(
            "ALTER TABLE ish_async_jobs ADD COLUMN owner_token TEXT NOT NULL DEFAULT ''",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    if !columns.contains("owner_host") {
        tx.execute(
            "ALTER TABLE ish_async_jobs ADD COLUMN owner_host TEXT NOT NULL DEFAULT ''",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    if !columns.contains("claim_worker") {
        tx.execute(
            "ALTER TABLE ish_async_jobs ADD COLUMN claim_worker TEXT",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    if !columns.contains("claim_token") {
        tx.execute("ALTER TABLE ish_async_jobs ADD COLUMN claim_token TEXT", [])
            .map_err(|error| error.to_string())?;
    }
    if !columns.contains("lease_expires_at") {
        tx.execute(
            "ALTER TABLE ish_async_jobs ADD COLUMN lease_expires_at REAL",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    if !columns.contains("claim_attempt") {
        tx.execute(
            "ALTER TABLE ish_async_jobs ADD COLUMN claim_attempt INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    tx.commit().map_err(|error| error.to_string())?;
    Ok(())
}

fn validate_async_job_lease(worker_id: &str, lease_seconds: f64) -> Result<(), String> {
    if worker_id.trim().is_empty() {
        return Err("Async job worker ID must not be empty".to_string());
    }
    if !lease_seconds.is_finite() || lease_seconds <= 0.0 {
        return Err("Async job lease duration must be a finite positive number".to_string());
    }
    Ok(())
}

fn load_async_job_typed(
    tx: &rusqlite::Transaction<'_>,
    job_id: &str,
) -> Result<Value, AsyncJobStoreError> {
    let payload: Option<String> = tx
        .query_row(
            "SELECT payload FROM ish_async_jobs WHERE job_id=?1",
            [job_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(AsyncJobStoreError::Query)?;
    let payload =
        payload.ok_or_else(|| AsyncJobStoreError::UnknownJob(format!("Unknown job '{job_id}'")))?;
    serde_json::from_str(&payload).map_err(AsyncJobStoreError::Deserialize)
}

/// The store path to open (a plain path with `~` expanded, or a `file:` URI as given, whose query SQLite
/// reads), its missing folders created and its file readable by the owner only, and the warnings of doing so.
fn prepare_database(
    path: &Path,
    home: Option<PathBuf>,
) -> Result<(PathBuf, Vec<Warning>), AsyncJobStoreError> {
    let path = private_fs::expand_home(path, home).map_err(AsyncJobStoreError::InvalidPath)?;
    private_fs::database_file(&path)
        .map_err(|error| AsyncJobStoreError::InvalidPath(error.to_string()))?
        .ok_or_else(|| {
            AsyncJobStoreError::InvalidPath(
                "Durable async job storage requires a file-backed SQLite path".to_string(),
            )
        })?;
    private_fs::create_database_parent(&path).map_err(AsyncJobStoreError::PathIo)?;
    let warning =
        private_fs::prepare_private_database(&path).map_err(AsyncJobStoreError::PathIo)?;
    Ok((path, warning.into_iter().collect()))
}

#[cfg(test)]
mod async_job_store_tests {
    use super::{now_seconds, prepare_database, AsyncJobStore, AsyncJobStoreError, OwnerHost};
    use crate::private_fs::test_support::file_uri;
    #[cfg(unix)]
    use crate::private_fs::test_support::Umask022;
    use rusqlite::params;
    use serde_json::{json, Value};
    use std::process::Command;

    fn temp_db() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ish-async-jobs-{}.sqlite", uuid::Uuid::new_v4()))
    }

    #[test]
    fn a_job_id_in_use_is_drawn_again() {
        let jobs =
            std::collections::BTreeMap::from([("job_a".to_string(), serde_json::Value::Null)]);
        let mut drawn = ["job_a", "job_a", "job_b"].into_iter().map(str::to_string);
        let job_id = super::unused_job_id(&jobs, || drawn.next().unwrap());
        assert_eq!(job_id, "job_b");
    }

    #[test]
    fn a_store_in_memory_keeps_a_bounded_number_of_ended_jobs_and_every_running_one() {
        let store = super::AsyncJobStore::new();
        let create = || {
            let job = store.create("worker", "do it").unwrap();
            job["job_id"].as_str().unwrap().to_string()
        };
        let running = create();
        let first = create();
        store.try_complete(&first, "done").unwrap();
        // Ends after the first one on every clock.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let ids: Vec<String> = (0..super::MAX_FINISHED_JOBS).map(|_| create()).collect();
        for job_id in &ids {
            store.try_complete(job_id, "done").unwrap();
        }
        assert!(store.get(&first).unwrap().is_none());
        assert!(store.get(&running).unwrap().is_some());
        assert!(store.get(ids.last().unwrap()).unwrap().is_some());
        assert_eq!(store.list().unwrap().len(), super::MAX_FINISHED_JOBS + 1);
    }

    #[test]
    fn typed_open_classifies_invalid_path_and_legacy_message_is_unchanged() {
        let error = AsyncJobStore::try_open_sqlite(":memory:")
            .err()
            .expect("in-memory path must be rejected");
        assert!(matches!(error, AsyncJobStoreError::InvalidPath(_)));
        assert_eq!(
            error.to_string(),
            "Durable async job storage requires a file-backed SQLite path"
        );
        assert_eq!(
            AsyncJobStore::open_sqlite(":memory:")
                .err()
                .expect("legacy constructor must reject in-memory path"),
            "Durable async job storage requires a file-backed SQLite path"
        );
    }

    /// A `file:` URI is the file it names (never a folder called `file:`), in the folders it needs, and
    /// the store's files are readable by their owner only.
    #[test]
    fn a_file_uri_opens_the_owner_only_file_it_names() {
        #[cfg(unix)]
        let _umask = Umask022::set();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("nested").join("jobs.db");
        let store = AsyncJobStore::open_sqlite(file_uri(&path, "mode=rwc")).unwrap();
        let job = store.create("worker", "prompt").unwrap();
        assert!(path.is_file());
        assert!(!std::path::Path::new("file:").exists());
        assert!(store.warnings().is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |name: &str| {
                let file = root.path().join("nested").join(name);
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777
            };
            for name in ["jobs.db", "jobs.db-wal", "jobs.db-shm"] {
                assert_eq!(mode(name), 0o600, "{name}");
            }
            assert_eq!(mode(""), 0o700);
        }
        drop(store);
        let id = job["job_id"].as_str().unwrap();
        assert_eq!(
            AsyncJobStore::open_sqlite(&path)
                .unwrap()
                .get(id)
                .unwrap()
                .unwrap()["prompt"],
            "prompt"
        );
        // The query reaches SQLite: a mistyped path of a URI that opens existing files only is refused.
        let missing = file_uri(&root.path().join("mistyped.db"), "mode=rw");
        assert!(matches!(
            AsyncJobStore::try_open_sqlite(missing).err(),
            Some(AsyncJobStoreError::PathIo(_))
        ));
        for memory in ["file::memory:", "file:jobs.db?mode=memory", ""] {
            assert!(
                matches!(
                    AsyncJobStore::try_open_sqlite(memory).err(),
                    Some(AsyncJobStoreError::InvalidPath(_))
                ),
                "{memory}"
            );
        }
    }

    #[test]
    fn a_folder_as_the_job_database_is_refused_and_keeps_its_mode() {
        let root = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let error = AsyncJobStore::try_open_sqlite(root.path())
            .err()
            .expect("a folder must be refused");
        assert!(matches!(error, AsyncJobStoreError::PathIo(_)));
        assert!(error.to_string().contains("is a folder"), "{error}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(root.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    #[test]
    fn a_leading_tilde_is_the_home_folder() {
        let home = tempfile::tempdir().unwrap();
        let (path, _) = prepare_database(
            std::path::Path::new("~/box/jobs.db"),
            Some(home.path().to_path_buf()),
        )
        .unwrap();
        assert_eq!(path, home.path().join("box/jobs.db"));
        drop(AsyncJobStore::open_sqlite(&path).unwrap());
        assert!(path.is_file());
        let error = prepare_database(std::path::Path::new("~/box/jobs.db"), None).unwrap_err();
        assert!(matches!(error, AsyncJobStoreError::InvalidPath(_)));
    }

    /// A file whose mode ish does not change is said on the store.
    #[cfg(unix)]
    #[test]
    fn a_linked_job_database_opens_with_a_warning() {
        let root = tempfile::tempdir().unwrap();
        let (target, link) = (root.path().join("real.db"), root.path().join("jobs.db"));
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let store = AsyncJobStore::open_sqlite(&link).unwrap();
        assert_eq!(store.warnings().len(), 1, "{:?}", store.warnings());
        assert!(store.warnings()[0].message.contains("not a regular file"));
    }

    #[test]
    fn typed_open_classifies_path_io_failure() {
        let blocking_file = temp_db();
        std::fs::write(&blocking_file, "not a directory").unwrap();
        let database_path = blocking_file.join("jobs.sqlite");
        let error = AsyncJobStore::try_open_sqlite(&database_path)
            .err()
            .expect("path below a regular file must fail");
        assert!(matches!(error, AsyncJobStoreError::PathIo(_)));
        let legacy_error = AsyncJobStore::open_sqlite(&database_path)
            .err()
            .expect("legacy constructor must reject invalid parent");
        assert_eq!(legacy_error, error.to_string());
        let _ = std::fs::remove_file(blocking_file);
    }

    #[test]
    fn typed_crud_classifies_sqlite_failures_and_preserves_legacy_messages() {
        let path = temp_db();
        let store = AsyncJobStore::open_sqlite(&path).unwrap();
        store
            .sqlite
            .as_ref()
            .unwrap()
            .connection
            .lock()
            .execute_batch("DROP TABLE ish_async_jobs")
            .unwrap();

        let typed_create = store
            .try_create("worker", "prompt")
            .expect_err("insert into a missing table must fail");
        assert!(matches!(typed_create, AsyncJobStoreError::Query(_)));
        assert_eq!(
            store.create("worker", "prompt").unwrap_err(),
            typed_create.to_string()
        );

        let typed_get = store
            .try_get("job_missing")
            .expect_err("query against a missing table must fail");
        assert!(matches!(typed_get, AsyncJobStoreError::Recovery(_)));
        assert_eq!(store.get("job_missing").unwrap_err(), typed_get.to_string());

        let typed_list = store
            .try_list()
            .expect_err("list against a missing table must fail");
        assert!(matches!(typed_list, AsyncJobStoreError::Recovery(_)));
        assert_eq!(store.list().unwrap_err(), typed_list.to_string());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn typed_crud_classifies_bad_payloads_and_preserves_legacy_messages() {
        let path = temp_db();
        let store = AsyncJobStore::open_sqlite(&path).unwrap();
        store
            .sqlite
            .as_ref()
            .unwrap()
            .connection
            .lock()
            .execute(
                "INSERT INTO ish_async_jobs(job_id,payload,status,started_at,owner_pid,owner_token) VALUES (?1,?2,'complete',?3,?4,?5)",
                params!["job_corrupt", "not-json", now_seconds(), std::process::id(), "test"],
            )
            .unwrap();

        let typed_get = store
            .try_get("job_corrupt")
            .expect_err("malformed payload must fail decoding");
        assert!(matches!(typed_get, AsyncJobStoreError::Deserialize(_)));
        assert_eq!(store.get("job_corrupt").unwrap_err(), typed_get.to_string());

        let typed_list = store
            .try_list()
            .expect_err("list must fail on malformed payload");
        assert!(matches!(typed_list, AsyncJobStoreError::Deserialize(_)));
        assert_eq!(store.list().unwrap_err(), typed_list.to_string());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn typed_terminal_operations_preserve_legacy_messages_and_state_rules() {
        let store = AsyncJobStore::new();

        let unknown = store
            .try_complete("job_missing", "result")
            .expect_err("missing job must fail");
        assert!(matches!(unknown, AsyncJobStoreError::UnknownJob(_)));
        assert_eq!(
            store.complete("job_missing", "result").unwrap_err(),
            unknown.to_string()
        );

        let invalid_outcome = store
            .try_reconcile("job_missing", "surprise", "detail")
            .expect_err("invalid outcome must fail");
        assert!(matches!(
            invalid_outcome,
            AsyncJobStoreError::InvalidOutcome(_)
        ));
        assert_eq!(
            store
                .reconcile("job_missing", "surprise", "detail")
                .unwrap_err(),
            invalid_outcome.to_string()
        );

        let completed = store.create("worker", "initial").unwrap();
        let completed_id = completed["job_id"].as_str().unwrap();
        assert_eq!(
            store
                .try_update_prompt(completed_id, "more detail")
                .unwrap()["prompt"],
            "initial\n\n[Updated Guidance]: more detail"
        );
        assert_eq!(
            store.try_complete(completed_id, "done").unwrap()["status"],
            "completed"
        );
        let conflict = store
            .try_cancel(completed_id)
            .expect_err("terminal job cannot be cancelled again");
        assert!(matches!(conflict, AsyncJobStoreError::StateConflict(_)));
        assert_eq!(
            store.cancel(completed_id).unwrap_err(),
            conflict.to_string()
        );

        let failed = store.create("worker", "fail me").unwrap();
        assert_eq!(
            store
                .try_fail(failed["job_id"].as_str().unwrap(), "failure")
                .unwrap()["status"],
            "failed"
        );

        let cancelled = store.create("worker", "cancel me").unwrap();
        assert_eq!(
            store
                .try_cancel(cancelled["job_id"].as_str().unwrap())
                .unwrap()["status"],
            "cancelled"
        );

        let interrupted = store.create("worker", "reconcile me").unwrap();
        let interrupted_id = interrupted["job_id"].as_str().unwrap();
        store.jobs.write().get_mut(interrupted_id).unwrap()["status"] =
            Value::String("interrupted".into());
        assert_eq!(
            store
                .try_reconcile(interrupted_id, "completed", "verified")
                .unwrap()["result"],
            "verified"
        );
    }

    #[test]
    fn durable_jobs_survive_reopen_and_running_jobs_are_interrupted_not_replayed() {
        let path = temp_db();
        let store = AsyncJobStore::open_sqlite(&path).unwrap();
        let finished = store.create("worker", "done").unwrap();
        let running = store
            .create("worker", "possibly did external work")
            .unwrap();
        store
            .complete(finished["job_id"].as_str().unwrap(), "result")
            .unwrap();
        drop(store);

        let reopened = AsyncJobStore::open_sqlite(&path).unwrap();
        assert_eq!(
            reopened
                .get(finished["job_id"].as_str().unwrap())
                .unwrap()
                .unwrap()["result"],
            "result"
        );
        let recovered = reopened
            .get(running["job_id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(recovered["status"], "interrupted");
        assert!(recovered["error"]
            .as_str()
            .unwrap()
            .contains("verify external effects"));
        assert!(reopened
            .reconcile(running["job_id"].as_str().unwrap(), "completed", "verified")
            .is_ok());
        assert_eq!(
            reopened
                .get(running["job_id"].as_str().unwrap())
                .unwrap()
                .unwrap()["result"],
            "verified"
        );
        drop(reopened);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn multiple_store_instances_share_the_database_without_interrupting_live_jobs() {
        let path = temp_db();
        let store = AsyncJobStore::open_sqlite(&path).unwrap();
        let job = store.create("worker", "still running").unwrap();
        let second_store = AsyncJobStore::open_sqlite(&path).unwrap();
        let second_job = second_store
            .create("second-worker", "also running")
            .unwrap();
        assert_eq!(
            second_store
                .get(job["job_id"].as_str().unwrap())
                .unwrap()
                .unwrap()["status"],
            "running"
        );
        let second_job_id = second_job["job_id"].as_str().unwrap().to_string();
        drop(second_store);
        assert_eq!(
            store.get(&second_job_id).unwrap().unwrap()["status"],
            "interrupted"
        );
        assert_eq!(
            store.get(job["job_id"].as_str().unwrap()).unwrap().unwrap()["status"],
            "running"
        );
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn opening_legacy_job_schema_migrates_and_interrupts_ownerless_running_jobs() {
        let path = temp_db();
        let legacy_connection = rusqlite::Connection::open(&path).unwrap();
        legacy_connection
            .execute_batch(
                "CREATE TABLE ish_async_jobs (
                    job_id TEXT PRIMARY KEY,
                    payload TEXT NOT NULL,
                    status TEXT NOT NULL,
                    started_at REAL NOT NULL,
                    completed_at REAL
                );",
            )
            .unwrap();
        let legacy_job = json!({
            "job_id": "legacy-running",
            "subagent_name": "worker",
            "prompt": "possibly ran",
            "started_at": 1.0,
            "status": "running",
            "result": null,
            "error": null,
            "completed_at": null
        });
        legacy_connection
            .execute(
                "INSERT INTO ish_async_jobs(job_id,payload,status,started_at) VALUES (?1,?2,'running',1.0)",
                params!["legacy-running", legacy_job.to_string()],
            )
            .unwrap();
        drop(legacy_connection);

        let migrated = AsyncJobStore::open_sqlite(&path).unwrap();
        let job = migrated.get("legacy-running").unwrap().unwrap();
        assert_eq!(job["status"], "interrupted");
        assert!(job["error"]
            .as_str()
            .unwrap()
            .contains("verify external effects"));
        drop(migrated);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_read_with_nothing_to_recover_does_not_wait_for_the_write_lock() {
        let path = temp_db();
        let store = AsyncJobStore::open_sqlite(&path).unwrap();
        let job = store.create("worker", "prompt").unwrap();
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let read = store.get(job["job_id"].as_str().unwrap());
        let listed = store.list();
        writer.execute_batch("ROLLBACK").unwrap();
        assert_eq!(read.unwrap().unwrap()["status"], "running");
        assert_eq!(listed.unwrap().len(), 1);
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_job_whose_owner_id_is_no_process_id_is_interrupted() {
        let path = temp_db();
        let store = AsyncJobStore::open_sqlite(&path).unwrap();
        for owner_pid in [-1_i64, i64::from(u32::MAX) + 1, i64::MAX, i64::MIN] {
            let job = store.create("worker", "prompt").unwrap();
            let id = job["job_id"].as_str().unwrap();
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute(
                    "UPDATE ish_async_jobs SET owner_pid=?1 WHERE job_id=?2",
                    rusqlite::params![owner_pid, id],
                )
                .unwrap();
            let read = store.get(id).unwrap().unwrap();
            assert_eq!(read["status"], "interrupted", "{owner_pid}");
        }
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn live_reads_recover_dead_owner_jobs_without_reopening_the_store() {
        const CHILD_DB_ENV: &str = "ISH_ASYNC_JOB_SHARED_DB";
        const CHILD_PARENT_JOB_ENV: &str = "ISH_ASYNC_JOB_PARENT_ID";
        const CHILD_RESULT_ENV: &str = "ISH_ASYNC_JOB_CHILD_RESULT";
        const TEST_NAME: &str = "protocols::async_jobs::async_job_store_tests::live_reads_recover_dead_owner_jobs_without_reopening_the_store";

        if let Some(path) = std::env::var_os(CHILD_DB_ENV) {
            let store = AsyncJobStore::open_sqlite(path).unwrap();
            let parent_job_id = std::env::var(CHILD_PARENT_JOB_ENV).unwrap();
            assert_eq!(
                store.get(&parent_job_id).unwrap().unwrap()["status"],
                "running"
            );
            let child_job = store.create("child-worker", "child callback").unwrap();
            std::fs::write(
                std::env::var(CHILD_RESULT_ENV).unwrap(),
                child_job["job_id"].as_str().unwrap(),
            )
            .unwrap();
            // Simulate an abrupt worker process exit so Drop cannot finalize
            // the job. A different live owner must remain unaffected.
            std::process::exit(0);
        }

        let path = temp_db();
        let result_path = path.with_extension("child-job-id");
        let parent_store = AsyncJobStore::open_sqlite(&path).unwrap();
        let parent_job = parent_store
            .create("parent-worker", "parent callback")
            .unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(CHILD_DB_ENV, &path)
            .env(CHILD_PARENT_JOB_ENV, parent_job["job_id"].as_str().unwrap())
            .env(CHILD_RESULT_ENV, &result_path)
            .status()
            .unwrap();
        assert!(status.success(), "shared-store child failed: {status}");

        let child_job_id = std::fs::read_to_string(&result_path).unwrap();
        // The parent store remains open from before the child was launched.
        // A durable read must perform owner recovery without a reopen.
        assert_eq!(
            parent_store.get(&child_job_id).unwrap().unwrap()["status"],
            "interrupted"
        );
        let listed = parent_store.list().unwrap();
        let child_job = listed
            .iter()
            .find(|job| job["job_id"] == child_job_id)
            .unwrap();
        assert_eq!(child_job["status"], "interrupted");
        assert_eq!(
            parent_store
                .get(parent_job["job_id"].as_str().unwrap())
                .unwrap()
                .unwrap()["status"],
            "running"
        );

        drop(parent_store);
        let _ = std::fs::remove_file(result_path);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_terminated_owner_is_recovered_across_processes_without_replaying_jobs() {
        const CHILD_DB_ENV: &str = "ISH_ASYNC_JOB_CRASH_TEST_DB";
        const TEST_NAME: &str = "protocols::async_jobs::async_job_store_tests::a_terminated_owner_is_recovered_across_processes_without_replaying_jobs";

        if let Some(path) = std::env::var_os(CHILD_DB_ENV) {
            let store = AsyncJobStore::open_sqlite(path).unwrap();
            store
                .create("worker", "external effect may have started")
                .unwrap();
            // Exit without running Rust destructors, as with abrupt process
            // termination. SQLite has committed the job before this point.
            std::process::exit(0);
        }

        let path = temp_db();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(CHILD_DB_ENV, &path)
            .status()
            .unwrap();
        assert!(status.success(), "crash-test child failed: {status}");

        let recovered = AsyncJobStore::open_sqlite(&path).unwrap();
        let jobs = recovered.list().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["status"], "interrupted");
        assert!(jobs[0]["error"]
            .as_str()
            .unwrap()
            .contains("verify external effects"));
        assert!(recovered
            .complete(jobs[0]["job_id"].as_str().unwrap(), "must not replay")
            .is_err());
        assert!(recovered
            .reconcile(
                jobs[0]["job_id"].as_str().unwrap(),
                "completed",
                "externally verified"
            )
            .is_ok());
        drop(recovered);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn durable_job_claims_are_exclusive_and_token_validated() {
        let path = temp_db();
        let store = AsyncJobStore::open_sqlite(&path).unwrap();
        let other_store = AsyncJobStore::open_sqlite(&path).unwrap();
        let job = store.create("worker", "do work").unwrap();
        let job_id = job["job_id"].as_str().unwrap();

        let claim = store.claim_next("worker-a", 30.0).unwrap().unwrap();
        assert_eq!(claim["claim"]["worker_id"], "worker-a");
        let token = claim["claim"]["token"].as_str().unwrap().to_string();
        assert_eq!(claim["claim"]["attempt"], 1);
        assert!(other_store.claim_next("worker-b", 30.0).unwrap().is_none());
        assert!(other_store.complete(job_id, "bypass token").is_err());
        assert!(other_store
            .complete_claimed(job_id, "worker-b", &token, "wrong worker")
            .is_err());
        assert!(store.get(job_id).unwrap().unwrap().get("claim").is_none());
        let renewed = other_store
            .renew_claim(job_id, "worker-a", &token, 30.0)
            .unwrap();
        assert_eq!(renewed["claim"]["token"], token);
        let done = other_store
            .complete_claimed(job_id, "worker-a", &token, "success")
            .unwrap();
        assert_eq!(done["status"], "completed");
        assert!(store
            .complete_claimed(job_id, "worker-a", &token, "duplicate")
            .is_err());
        drop(other_store);
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn typed_claimed_updates_classify_failures_and_preserve_legacy_messages() {
        let in_memory = AsyncJobStore::new();
        let typed = in_memory
            .try_complete_claimed("job_missing", "worker", "token", "result")
            .unwrap_err();
        assert!(matches!(typed, AsyncJobStoreError::RequiresDurable(_)));
        assert_eq!(
            typed.to_string(),
            in_memory
                .complete_claimed("job_missing", "worker", "token", "result")
                .unwrap_err()
        );

        let path = temp_db();
        let store = AsyncJobStore::open_sqlite(&path).unwrap();
        let create_claimed = || {
            let job = store.create("worker", "original prompt").unwrap();
            let job_id = job["job_id"].as_str().unwrap().to_string();
            let claim = store.claim_next("worker-a", 30.0).unwrap().unwrap();
            let token = claim["claim"]["token"].as_str().unwrap().to_string();
            (job_id, token)
        };

        let (complete_id, complete_token) = create_claimed();
        let typed = store
            .try_complete_claimed(&complete_id, "worker-b", "wrong-token", "done")
            .unwrap_err();
        assert!(matches!(typed, AsyncJobStoreError::LeaseConflict(_)));
        assert_eq!(
            typed.to_string(),
            store
                .complete_claimed(&complete_id, "worker-b", "wrong-token", "done")
                .unwrap_err()
        );
        assert_eq!(
            store
                .try_complete_claimed(&complete_id, "worker-a", &complete_token, "done")
                .unwrap()["status"],
            "completed"
        );

        let (fail_id, fail_token) = create_claimed();
        let typed = store
            .try_fail_claimed(&fail_id, "worker-b", "wrong-token", "failed")
            .unwrap_err();
        assert!(matches!(typed, AsyncJobStoreError::LeaseConflict(_)));
        assert_eq!(
            typed.to_string(),
            store
                .fail_claimed(&fail_id, "worker-b", "wrong-token", "failed")
                .unwrap_err()
        );
        assert_eq!(
            store
                .try_fail_claimed(&fail_id, "worker-a", &fail_token, "failed")
                .unwrap()["status"],
            "failed"
        );

        let (update_id, update_token) = create_claimed();
        let typed = store
            .try_update_prompt_claimed(&update_id, "worker-b", "wrong-token", "more detail")
            .unwrap_err();
        assert!(matches!(typed, AsyncJobStoreError::LeaseConflict(_)));
        assert_eq!(
            typed.to_string(),
            store
                .update_prompt_claimed(&update_id, "worker-b", "wrong-token", "more detail")
                .unwrap_err()
        );
        let updated = store
            .try_update_prompt_claimed(&update_id, "worker-a", &update_token, "more detail")
            .unwrap();
        assert_eq!(updated["status"], "running");
        assert!(updated["prompt"]
            .as_str()
            .unwrap()
            .contains("[Updated Guidance]: more detail"));
        store
            .complete_claimed(&update_id, "worker-a", &update_token, "guidance updated")
            .unwrap();

        let (cancel_id, cancel_token) = create_claimed();
        let typed = store
            .try_cancel_claimed(&cancel_id, "worker-b", "wrong-token")
            .unwrap_err();
        assert!(matches!(typed, AsyncJobStoreError::LeaseConflict(_)));
        assert_eq!(
            typed.to_string(),
            store
                .cancel_claimed(&cancel_id, "worker-b", "wrong-token")
                .unwrap_err()
        );
        assert_eq!(
            store
                .try_cancel_claimed(&cancel_id, "worker-a", &cancel_token)
                .unwrap()["status"],
            "cancelled"
        );

        drop(store);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn guidance_to_a_claimed_job_leaves_it_with_its_worker() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("jobs.db");
        let store = AsyncJobStore::open_sqlite(&path).unwrap();
        let other = AsyncJobStore::open_sqlite(&path).unwrap();
        let job = store.create("worker", "external effect").unwrap();
        let job_id = job["job_id"].as_str().unwrap();
        let claim = store.claim_next("worker-a", 30.0).unwrap().unwrap();
        let token = claim["claim"]["token"].as_str().unwrap();

        store
            .update_prompt_claimed(job_id, "worker-a", token, "more detail")
            .unwrap();

        assert!(other.claim_next("worker-b", 30.0).unwrap().is_none());
        store.renew_claim(job_id, "worker-a", token, 30.0).unwrap();
        let done = store
            .complete_claimed(job_id, "worker-a", token, "done once")
            .unwrap();
        assert_eq!(done["status"], "completed");
        assert!(done["prompt"].as_str().unwrap().contains("more detail"));
        assert!(store.renew_claim(job_id, "worker-a", token, 30.0).is_err());
    }

    #[test]
    fn a_job_of_another_container_or_machine_is_not_taken_for_dead() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("jobs.db");
        let store = AsyncJobStore::open_sqlite(&path).unwrap();
        // A process of this test that has ended: its id names no running process here.
        let mut ended = Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let ended_pid = ended.id();
        ended.wait().unwrap();
        let here = OwnerHost::current().clone();
        let owned_by = |owner: &OwnerHost, pid: u32| {
            let job = store.create("worker", "external effect").unwrap();
            let job_id = job["job_id"].as_str().unwrap().to_string();
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute(
                    "UPDATE ish_async_jobs SET owner_pid=?1, owner_token='theirs', owner_host=?2 WHERE job_id=?3",
                    params![pid, owner.encode(), job_id],
                )
                .unwrap();
            job_id
        };
        let status = |job_id: &str| store.get(job_id).unwrap().unwrap()["status"].clone();
        let container = OwnerHost {
            name: "other-container".into(),
            pid_space: "pid:[1]".into(),
            ..here.clone()
        };
        let machine = OwnerHost {
            name: "other-machine".into(),
            boot: "another-boot".into(),
            ..here.clone()
        };
        assert_eq!(status(&owned_by(&container, ended_pid)), "running");
        assert_eq!(status(&owned_by(&machine, ended_pid)), "running");
        assert_eq!(status(&owned_by(&here, ended_pid)), "interrupted");
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            // The same machine before it restarted: the id now names another process, here this one.
            let before_restart = OwnerHost {
                boot: "an-earlier-boot".into(),
                ..here.clone()
            };
            let job_id = owned_by(&before_restart, std::process::id());
            assert_eq!(status(&job_id), "interrupted");
        }
    }

    #[test]
    fn expired_async_job_lease_can_be_adopted_and_invalidates_old_token() {
        let path = temp_db();
        let store = AsyncJobStore::open_sqlite(&path).unwrap();
        let job = store.create("worker", "possibly did work").unwrap();
        let job_id = job["job_id"].as_str().unwrap();
        let first = store.claim_next("worker-a", 0.02).unwrap().unwrap();
        let first_token = first["claim"]["token"].as_str().unwrap().to_string();
        std::thread::sleep(std::time::Duration::from_millis(40));

        let second = store.claim_next("worker-b", 30.0).unwrap().unwrap();
        let second_token = second["claim"]["token"].as_str().unwrap().to_string();
        assert_ne!(first_token, second_token);
        assert_eq!(second["claim"]["attempt"], 2);
        assert!(store
            .renew_claim(job_id, "worker-a", &first_token, 30.0)
            .is_err());
        assert!(store
            .complete_claimed(job_id, "worker-a", &first_token, "stale")
            .is_err());
        assert_eq!(
            store
                .complete_claimed(job_id, "worker-b", &second_token, "adopted")
                .unwrap()["result"],
            "adopted"
        );
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn leased_job_survives_enqueue_store_close_and_remains_worker_owned() {
        let path = temp_db();
        let owner = AsyncJobStore::open_sqlite(&path).unwrap();
        let worker = AsyncJobStore::open_sqlite(&path).unwrap();
        let job = owner.create("subagent", "work").unwrap();
        let job_id = job["job_id"].as_str().unwrap();
        let claim = owner.claim_next("worker-a", 30.0).unwrap().unwrap();
        let token = claim["claim"]["token"].as_str().unwrap().to_string();
        drop(owner);

        assert_eq!(worker.get(job_id).unwrap().unwrap()["status"], "running");
        assert!(worker.claim_next("worker-b", 30.0).unwrap().is_none());
        assert_eq!(
            worker
                .complete_claimed(job_id, "worker-a", &token, "survived")
                .unwrap()["result"],
            "survived"
        );
        drop(worker);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn async_job_lease_inputs_and_in_memory_claims_are_rejected() {
        let store = AsyncJobStore::new();
        assert!(store.claim_next("worker", 10.0).is_err());
        let path = temp_db();
        let durable = AsyncJobStore::open_sqlite(&path).unwrap();
        durable.create("worker", "payload").unwrap();
        assert!(durable.claim_next("", 10.0).is_err());
        assert!(durable.claim_next("worker", 0.0).is_err());
        assert!(durable.claim_next("worker", f64::NAN).is_err());
        drop(durable);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn async_job_creation_rejects_blank_subagent_names_in_rust() {
        let store = AsyncJobStore::new();
        for name in ["", "   ", "\t\n"] {
            let error = store.try_create(name, "payload").unwrap_err();
            assert!(matches!(error, AsyncJobStoreError::InvalidName(_)));
            assert_eq!(error.to_string(), "subagent name must not be blank");
        }
        assert!(store.try_create("worker", "payload").is_ok());
    }

    #[test]
    fn typed_claim_errors_preserve_legacy_messages() {
        let memory = AsyncJobStore::new();
        let typed = memory.try_claim_next("worker", 10.0).unwrap_err();
        assert!(matches!(typed, AsyncJobStoreError::RequiresDurable(_)));
        assert_eq!(
            typed.to_string(),
            memory.claim_next("worker", 10.0).unwrap_err()
        );

        let path = temp_db();
        let durable = AsyncJobStore::open_sqlite(&path).unwrap();
        let typed = durable.try_claim_next("", 10.0).unwrap_err();
        assert!(matches!(typed, AsyncJobStoreError::InvalidLease(_)));
        assert_eq!(typed.to_string(), durable.claim_next("", 10.0).unwrap_err());

        let job = durable.create("worker", "work").unwrap();
        let job_id = job["job_id"].as_str().unwrap();
        let claim = durable.try_claim_next("worker-a", 30.0).unwrap().unwrap();
        let token = claim["claim"]["token"].as_str().unwrap();

        let typed = durable
            .try_renew_claim(job_id, "worker-b", "wrong-token", 30.0)
            .unwrap_err();
        assert!(matches!(typed, AsyncJobStoreError::LeaseConflict(_)));
        assert_eq!(
            typed.to_string(),
            durable
                .renew_claim(job_id, "worker-b", "wrong-token", 30.0)
                .unwrap_err()
        );

        let typed = durable
            .try_release_claim(job_id, "worker-b", "wrong-token")
            .unwrap_err();
        assert!(matches!(typed, AsyncJobStoreError::LeaseConflict(_)));
        assert_eq!(
            typed.to_string(),
            durable
                .release_claim(job_id, "worker-b", "wrong-token")
                .unwrap_err()
        );

        durable
            .try_release_claim(job_id, "worker-a", token)
            .unwrap();
        assert!(durable.claim_next("worker-b", 30.0).unwrap().is_some());
        drop(durable);
        let _ = std::fs::remove_file(path);
    }
}
