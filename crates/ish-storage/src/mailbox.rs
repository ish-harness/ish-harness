use crate::private_fs;
use parking_lot::RwLock;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::broadcast;

/// Encode a JSON-compatible mailbox payload using the shared wire
/// representation. Strings pass through verbatim; other values use compact
/// canonical JSON.
pub fn encode_mailbox_payload(payload: &Value) -> String {
    payload
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| ish_data_plane::canonical_json::to_string(payload))
}

pub const DEFAULT_EVENT_SOURCE: &str = "system";
pub const DEFAULT_EVENT_SUBSCRIPTION_PATTERN: &str = "*";
pub const DEFAULT_EVENT_POLL_LIMIT: usize = 100;
pub const DEFAULT_INBOX_UNREAD_ONLY: bool = true;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TopicGrammar {
    #[default]
    Fnmatch,
    Mqtt,
}

impl std::str::FromStr for TopicGrammar {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "mqtt" => Ok(TopicGrammar::Mqtt),
            _ => Ok(TopicGrammar::Fnmatch),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelEvent {
    pub event_id: String,
    pub topic: String,
    pub source: String,
    pub payload: String,
    pub timestamp: f64,
}

pub type SubscriberId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageClass {
    BestEffortTelemetry,
    OrdinaryNotifications,
    WorkflowStateTransitions,
    /// Requires a persistent backend; BoundedMailbox itself is memory-only.
    DurableMailboxMessages,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventOverflowPolicy {
    /// A full queue drops telemetry from its front until the new message fits.
    DropOldest,
    DropNewest,
    Reject,
    /// As `Reject`: a send never waits, since the caller may be the only one who would take
    /// a message out.
    Block,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlowControlQuota {
    pub max_queue_messages: usize,
    pub max_queue_bytes: usize,
    pub max_message_bytes: usize,
    /// The most bytes queued together in the mailboxes of a tenant. Counted are the tenant's mailboxes that
    /// this process has open, with the rows of all processes in them; one that only another process has open
    /// is not counted.
    pub max_tenant_backlog_bytes: usize,
}

impl Default for FlowControlQuota {
    fn default() -> Self {
        Self {
            max_queue_messages: 1000,
            max_queue_bytes: 10 * 1024 * 1024,
            max_message_bytes: 1024 * 1024,
            max_tenant_backlog_bytes: 50 * 1024 * 1024,
        }
    }
}

/// Parse a mailbox quota override using the same portable integer rules as the
/// JSON operation boundary. Keeping this in storage lets native language
/// bindings validate without imposing their own signed/unsigned conversion
/// behavior.
pub fn parse_flow_control_limit(
    name: &str,
    value: Option<&serde_json::Value>,
    default: usize,
) -> Result<usize, String> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .ok_or_else(|| format!("{name} must be a non-negative integer in range")),
    }
}

#[cfg(test)]
mod quota_limit_tests {
    use super::parse_flow_control_limit;
    use serde_json::json;

    #[test]
    fn quota_limit_uses_shared_json_integer_validation() {
        assert_eq!(parse_flow_control_limit("limit", None, 7), Ok(7));
        assert_eq!(
            parse_flow_control_limit("limit", Some(&json!(null)), 7),
            Ok(7)
        );
        assert_eq!(parse_flow_control_limit("limit", Some(&json!(0)), 7), Ok(0));
        assert_eq!(parse_flow_control_limit("limit", Some(&json!(9)), 7), Ok(9));
        assert_eq!(
            parse_flow_control_limit("limit", Some(&json!(-1)), 7),
            Err("limit must be a non-negative integer in range".into())
        );
        assert_eq!(
            parse_flow_control_limit("limit", Some(&json!(1.5)), 7),
            Err("limit must be a non-negative integer in range".into())
        );
    }
}

struct TenantMailboxUsage {
    bytes: usize,
    max_backlog_bytes: usize,
    /// The handles of the mailbox in this process: the entry goes with the last one.
    holders: usize,
    /// The sends that counted their bytes here and have not committed or given up yet.
    reserved: usize,
    /// Which change set `bytes`: a count read elsewhere is stored only if no change came since.
    changed: u64,
    /// The database file of a durable mailbox, where other processes change the count too, and what reads it.
    file: Option<(std::path::PathBuf, Arc<parking_lot::Mutex<FileReader>>)>,
}

/// A connection that reads the count of a mailbox file again when the file has changed.
#[derive(Default)]
struct FileReader {
    conn: Option<Connection>,
    /// The file's `data_version` and the entry's `changed` when the count was last taken from the file.
    seen: Option<(i64, u64)>,
}

impl TenantMailboxUsage {
    fn set(&mut self, bytes: usize) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.bytes = bytes;
        self.changed = NEXT.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct TenantQuotaState {
    mailboxes: HashMap<String, TenantMailboxUsage>,
}

#[derive(Default)]
struct TenantQuotaRegistry {
    tenants: parking_lot::Mutex<HashMap<String, TenantQuotaState>>,
}

static TENANT_QUOTA_REGISTRY: OnceLock<Arc<TenantQuotaRegistry>> = OnceLock::new();
static NEXT_MAILBOX_QUOTA_KEY: AtomicU64 = AtomicU64::new(1);

fn tenant_quota_registry() -> Arc<TenantQuotaRegistry> {
    Arc::clone(TENANT_QUOTA_REGISTRY.get_or_init(|| Arc::new(TenantQuotaRegistry::default())))
}

struct TenantQuotaLease {
    registry: Arc<TenantQuotaRegistry>,
    tenant_id: String,
    mailbox_key: String,
}

/// Bytes counted for a send that has not committed: given back when dropped without [`Self::keep`].
struct Reservation<'a> {
    lease: &'a TenantQuotaLease,
    previous: usize,
    changed: u64,
    kept: bool,
}

impl Reservation<'_> {
    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.lease.with_usage(|usage| {
            usage.reserved -= 1;
            if !self.kept && usage.changed == self.changed {
                usage.set(self.previous);
            }
        });
    }
}

impl FileReader {
    /// The bytes queued in the mailbox database `file`, as committed, with its version; `None` when the file
    /// has not changed since the count of change `changed` was taken from it, or cannot be read.
    fn read(&mut self, file: &std::path::Path, changed: u64) -> Option<(i64, usize)> {
        if self.conn.is_none() {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE;
            let conn = Connection::open_with_flags(file, flags).ok()?;
            conn.busy_timeout(std::time::Duration::from_secs(1)).ok()?;
            self.conn = Some(conn);
        }
        let conn = self.conn.as_ref()?;
        // Asked before the count: a commit in between shows as another version the next time.
        let version = conn
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .ok()?;
        if self.seen == Some((version, changed)) {
            return None;
        }
        conn.query_row(
            "SELECT COALESCE(SUM(size_bytes),0) FROM ish_mailbox_messages",
            [],
            |row| row.get::<_, i64>(0),
        )
        .ok()
        .map(|bytes| (version, bytes as usize))
    }
}

/// The tenant id of a durable mailbox opened without one starts with this: no other file counts with it.
const OWN_TENANT: &str = "__isolated_durable_";

/// The lock file beside the mailbox database `file`, opened; a new one gets the access rights of the database.
fn open_send_lock(file: &std::path::Path) -> std::io::Result<std::fs::File> {
    let path = send_lock_path(file);
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let rights = std::fs::metadata(file)?.permissions();
        options.mode(rights.mode() & 0o777);
        match options.clone().create_new(true).open(&path) {
            Ok(lock) => {
                lock.set_permissions(rights)?; // the umask took from the mode asked for
                return Ok(lock);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    options.create(true).truncate(false).open(&path)
}

/// What a send holds so that no other send of its tenant, in this process or another, counts between this one's
/// count and its commit: a lock beside each mailbox file it counts.
#[derive(Default)]
struct SendLocks(Vec<std::fs::File>);

impl Drop for SendLocks {
    fn drop(&mut self) {
        // By unlocking, not by closing: a forked child may share the open file.
        for lock in &self.0 {
            let _ = lock.unlock();
        }
    }
}

/// The lock file beside the mailbox database `file`.
fn send_lock_path(file: &std::path::Path) -> std::path::PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".send-lock");
    name.into()
}

fn lock_for_send(
    file: &std::path::Path,
    end: std::time::Instant,
) -> std::io::Result<std::fs::File> {
    let lock = open_send_lock(file)?;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < end => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "another send of the tenant has not finished",
                ))
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
}

impl TenantQuotaLease {
    fn register(
        tenant_id: impl Into<String>,
        mailbox_key: impl Into<String>,
        initial_bytes: usize,
        max_backlog_bytes: usize,
        file: Option<std::path::PathBuf>,
    ) -> Self {
        let registry = tenant_quota_registry();
        let tenant_id = tenant_id.into();
        let mailbox_key = mailbox_key.into();
        let mut tenants = registry.tenants.lock();
        let usage = tenants
            .entry(tenant_id.clone())
            .or_default()
            .mailboxes
            .entry(mailbox_key.clone())
            .or_insert(TenantMailboxUsage {
                bytes: 0,
                max_backlog_bytes,
                holders: 0,
                reserved: 0,
                changed: 0,
                file: file.map(|file| (file, Arc::default())),
            });
        usage.holders += 1;
        usage.max_backlog_bytes = max_backlog_bytes;
        usage.set(initial_bytes);
        drop(tenants);
        Self {
            registry,
            tenant_id,
            mailbox_key,
        }
    }

    /// Run `with` on the mailbox's entry, which is there as long as a lease of it is.
    fn with_usage<T>(&self, with: impl FnOnce(&mut TenantMailboxUsage) -> T) -> Option<T> {
        self.registry
            .tenants
            .lock()
            .get_mut(&self.tenant_id)
            .and_then(|tenant| tenant.mailboxes.get_mut(&self.mailbox_key))
            .map(with)
    }

    /// Count `bytes` for the mailbox unless the tenant's backlog would pass its limit; the answer
    /// is which change that was.
    fn count(
        &self,
        bytes: usize,
        max_backlog_bytes: usize,
        reserve: bool,
    ) -> Result<u64, BackpressureError> {
        let mut tenants = self.registry.tenants.lock();
        let tenant = tenants.entry(self.tenant_id.clone()).or_default();
        let current_bytes = tenant
            .mailboxes
            .get(&self.mailbox_key)
            .map_or(0, |usage| usage.bytes);
        let others = || {
            tenant
                .mailboxes
                .iter()
                .filter(|(key, _)| *key != &self.mailbox_key)
        };
        let other_backlog = others()
            .map(|(_, usage)| usage.bytes)
            .fold(0usize, usize::saturating_add);
        let tenant_limit = others()
            .map(|(_, usage)| usage.max_backlog_bytes)
            .chain(std::iter::once(max_backlog_bytes))
            .min()
            .unwrap_or(max_backlog_bytes);
        let total = other_backlog.saturating_add(bytes);
        if total > tenant_limit && bytes > current_bytes {
            return Err(BackpressureError::TenantBacklogExceeded {
                bytes: total,
                limit: tenant_limit,
            });
        }
        let Some(usage) = tenant.mailboxes.get_mut(&self.mailbox_key) else {
            return Ok(0);
        };
        usage.max_backlog_bytes = max_backlog_bytes;
        usage.reserved += usize::from(reserve);
        usage.set(bytes);
        Ok(usage.changed)
    }

    /// The locks a send holds until it has committed, waiting `wait` at most for those of other sends. The
    /// files are locked in the order of their names, the same in every process.
    fn send_locks(&self, wait: std::time::Duration) -> std::io::Result<SendLocks> {
        let mut locks = SendLocks::default();
        if self.tenant_id.starts_with(OWN_TENANT) {
            return Ok(locks); // one file, whose write lock is enough
        }
        let mut files: Vec<std::path::PathBuf> = self
            .registry
            .tenants
            .lock()
            .get(&self.tenant_id)
            .into_iter()
            .flat_map(|tenant| tenant.mailboxes.values())
            .filter_map(|usage| Some(usage.file.as_ref()?.0.clone()))
            .collect();
        files.sort();
        files.dedup();
        let end = std::time::Instant::now() + wait;
        for file in files {
            locks.0.push(lock_for_send(&file, end)?);
        }
        Ok(locks)
    }

    /// [`Self::count`], with the counts of the tenant's other durable mailboxes as their files have them now.
    fn admit(
        &self,
        bytes: usize,
        max_backlog_bytes: usize,
        reserve: bool,
    ) -> Result<u64, BackpressureError> {
        self.read_others_again();
        self.count(bytes, max_backlog_bytes, reserve)
    }

    /// Take the counts of the tenant's other durable mailboxes from the databases that changed, where another
    /// process may have sent or removed messages. One with a send of this process under way keeps its
    /// count, which already holds that send. The registry is not held while a database is read.
    fn read_others_again(&self) {
        let others: Vec<_> = self
            .registry
            .tenants
            .lock()
            .get(&self.tenant_id)
            .into_iter()
            .flat_map(|tenant| tenant.mailboxes.iter())
            .filter(|(key, usage)| *key != &self.mailbox_key && usage.reserved == 0)
            .filter_map(|(key, usage)| Some((key.clone(), usage.file.clone()?, usage.changed)))
            .collect();
        for (key, (file, reader), changed) in others {
            let mut reader = reader.lock();
            let Some((version, bytes)) = reader.read(&file, changed) else {
                continue;
            };
            let mut tenants = self.registry.tenants.lock();
            if let Some(usage) = tenants
                .get_mut(&self.tenant_id)
                .and_then(|tenant| tenant.mailboxes.get_mut(&key))
                .filter(|usage| usage.changed == changed && usage.reserved == 0)
            {
                usage.set(bytes);
                reader.seen = Some((version, usage.changed));
            }
        }
    }

    fn set_usage(&self, bytes: usize, max_backlog_bytes: usize) -> Result<(), BackpressureError> {
        self.admit(bytes, max_backlog_bytes, false).map(drop)
    }

    /// [`Self::set_usage`] for a send that has yet to commit; `previous` is the count without it.
    fn reserve(
        &self,
        previous: usize,
        bytes: usize,
        max_backlog_bytes: usize,
    ) -> Result<Reservation<'_>, BackpressureError> {
        let changed = self.admit(bytes, max_backlog_bytes, true)?;
        Ok(Reservation {
            lease: self,
            previous,
            changed,
            kept: false,
        })
    }

    /// Commit `tx`, which removed messages, then count `bytes` for the mailbox; a commit that fails
    /// leaves the count. Other mailboxes are not held up by the commit, and until the count is
    /// lowered they see the higher one. A count that changed meanwhile is newer and stays.
    fn commit_lowered(
        &self,
        tx: rusqlite::Transaction<'_>,
        bytes: usize,
    ) -> Result<(), rusqlite::Error> {
        let seen = self.with_usage(|usage| usage.changed);
        tx.commit()?;
        #[cfg(test)]
        after_commit();
        self.with_usage(|usage| {
            if Some(usage.changed) == seen {
                usage.set(bytes);
            }
        });
        Ok(())
    }

    #[cfg(test)]
    fn usage(&self) -> usize {
        self.with_usage(|usage| usage.bytes).unwrap_or(0)
    }
}

impl Drop for TenantQuotaLease {
    fn drop(&mut self) {
        let mut tenants = self.registry.tenants.lock();
        let Some(tenant) = tenants.get_mut(&self.tenant_id) else {
            return;
        };
        if let Some(usage) = tenant.mailboxes.get_mut(&self.mailbox_key) {
            usage.holders -= 1;
            if usage.holders == 0 {
                tenant.mailboxes.remove(&self.mailbox_key);
            }
        }
        if tenant.mailboxes.is_empty() {
            tenants.remove(&self.tenant_id);
        }
    }
}

/// The key under which every open handle of one durable mailbox shares its byte count: the database file,
/// however the path spells it. An in-memory mailbox has its own. With it the file, none for a database in
/// memory. Call once the file exists.
fn durable_mailbox_quota_key(
    path: &std::path::Path,
) -> std::io::Result<(String, Option<std::path::PathBuf>)> {
    let Some(file) = private_fs::database_file(path)? else {
        let key = format!(
            "sqlite-memory-{}",
            NEXT_MAILBOX_QUOTA_KEY.fetch_add(1, Ordering::Relaxed)
        );
        return Ok((key, None));
    };
    let file = ish_data_plane::paths::canonicalize(file)?;
    Ok((file.to_string_lossy().into_owned(), Some(file)))
}

fn cannot_open(message: String) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
        Some(message),
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeliveryGapEvent {
    pub topic: String,
    pub first_missing_sequence: u64,
    pub last_missing_sequence: u64,
    pub gap_count: u64,
    pub timestamp: f64,
}

#[derive(Debug, thiserror::Error)]
pub enum BackpressureError {
    #[error("Message payload ({size} bytes) exceeds limit of {limit} bytes")]
    MessageBytesExceeded { size: usize, limit: usize },
    #[error("Queue capacity reached: {count} messages, {bytes} bytes (limit: {max_messages} msgs, {max_bytes} bytes)")]
    QueueFull {
        count: usize,
        bytes: usize,
        max_messages: usize,
        max_bytes: usize,
    },
    #[error("Tenant backlog reached {bytes} bytes (limit: {limit} bytes)")]
    TenantBacklogExceeded { bytes: usize, limit: usize },
    #[error("Workflow state transition rejected due to backpressure: {reason}")]
    WorkflowTransitionRejected { reason: String },
    #[error("Durable mailbox message persistence error: {0}")]
    DurablePersistenceRequired(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub seq: u64,
    pub class: MessageClass,
    pub topic: String,
    pub payload: String,
    pub size_bytes: usize,
    pub timestamp: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClaimedMailboxMessage {
    pub message: QueuedMessage,
    pub lease_token: String,
    pub lease_until: f64,
}

#[derive(Clone)]
pub struct BoundedMailbox {
    pub quota: FlowControlQuota,
    pub overflow_policy: EventOverflowPolicy,
    inner: Arc<parking_lot::Mutex<MailboxInner>>,
    quota_lease: Arc<TenantQuotaLease>,
}

struct MailboxInner {
    queue: std::collections::VecDeque<QueuedMessage>,
    current_bytes: usize,
    seq_counter: u64,
    dropped_gaps: Vec<DeliveryGapEvent>,
}

impl BoundedMailbox {
    pub fn new(quota: FlowControlQuota, overflow_policy: EventOverflowPolicy) -> Self {
        let tenant_id = format!(
            "__isolated_mailbox_{}",
            NEXT_MAILBOX_QUOTA_KEY.fetch_add(1, Ordering::Relaxed)
        );
        Self::new_for_tenant(quota, overflow_policy, tenant_id)
    }

    pub fn new_for_tenant(
        quota: FlowControlQuota,
        overflow_policy: EventOverflowPolicy,
        tenant_id: impl Into<String>,
    ) -> Self {
        let mailbox_key = format!(
            "memory-{}",
            NEXT_MAILBOX_QUOTA_KEY.fetch_add(1, Ordering::Relaxed)
        );
        let quota_lease = Arc::new(TenantQuotaLease::register(
            tenant_id,
            mailbox_key,
            0,
            quota.max_tenant_backlog_bytes,
            None,
        ));
        Self {
            quota,
            overflow_policy,
            inner: Arc::new(parking_lot::Mutex::new(MailboxInner {
                queue: std::collections::VecDeque::new(),
                current_bytes: 0,
                seq_counter: 0,
                dropped_gaps: Vec::new(),
            })),
            quota_lease,
        }
    }

    pub fn send(
        &self,
        class: MessageClass,
        topic: &str,
        payload: &str,
    ) -> Result<u64, BackpressureError> {
        let msg_len = payload.len();
        if msg_len > self.quota.max_message_bytes {
            return Err(BackpressureError::MessageBytesExceeded {
                size: msg_len,
                limit: self.quota.max_message_bytes,
            });
        }

        // This mailbox has no persistence contract. Reject this class before
        // enqueueing so an accepted message can never be mistaken for durable.
        if class == MessageClass::DurableMailboxMessages {
            return Err(BackpressureError::DurablePersistenceRequired(
                "BoundedMailbox is in-memory only; DurableMailboxMessages requires a persistent mailbox backend".to_string(),
            ));
        }

        let mut inner = self.inner.lock();
        let would_overflow = inner.queue.len() >= self.quota.max_queue_messages
            || inner.current_bytes + msg_len > self.quota.max_queue_bytes;

        // How many messages `DropOldest` must take from the front for this one to fit, and the
        // bytes that then stay. `None`: it does not fit even in an empty queue, and none is dropped.
        let room = (would_overflow
            && class == MessageClass::BestEffortTelemetry
            && self.overflow_policy == EventOverflowPolicy::DropOldest)
            .then(|| {
                let (mut count, mut bytes) = (inner.queue.len(), inner.current_bytes);
                let mut oldest = inner.queue.iter();
                loop {
                    if count < self.quota.max_queue_messages
                        && bytes + msg_len <= self.quota.max_queue_bytes
                    {
                        break Some((inner.queue.len() - count, bytes));
                    }
                    bytes = bytes.saturating_sub(oldest.next()?.size_bytes);
                    count -= 1;
                }
            })
            .flatten();
        let tenant_projected_bytes = match room {
            Some((_, bytes)) => Some(bytes.saturating_add(msg_len)),
            None if would_overflow => None,
            None => Some(inner.current_bytes.saturating_add(msg_len)),
        };
        if let Some(projected_bytes) = tenant_projected_bytes {
            self.quota_lease
                .set_usage(projected_bytes, self.quota.max_tenant_backlog_bytes)?;
        }

        if would_overflow {
            match class {
                MessageClass::BestEffortTelemetry => match self.overflow_policy {
                    EventOverflowPolicy::DropOldest => {
                        let Some((dropped, _)) = room else {
                            return Err(BackpressureError::QueueFull {
                                count: inner.queue.len(),
                                bytes: inner.current_bytes,
                                max_messages: self.quota.max_queue_messages,
                                max_bytes: self.quota.max_queue_bytes,
                            });
                        };
                        for _ in 0..dropped {
                            let Some(oldest) = inner.queue.pop_front() else {
                                break;
                            };
                            inner.current_bytes =
                                inner.current_bytes.saturating_sub(oldest.size_bytes);
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs_f64())
                                .unwrap_or(0.0);
                            record_delivery_gap(
                                &mut inner.dropped_gaps,
                                DeliveryGapEvent {
                                    topic: oldest.topic,
                                    first_missing_sequence: oldest.seq,
                                    last_missing_sequence: oldest.seq,
                                    gap_count: 1,
                                    timestamp: now,
                                },
                            );
                        }
                    }
                    EventOverflowPolicy::DropNewest => {
                        inner.seq_counter += 1;
                        let seq = inner.seq_counter;
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs_f64())
                            .unwrap_or(0.0);
                        record_delivery_gap(
                            &mut inner.dropped_gaps,
                            DeliveryGapEvent {
                                topic: topic.to_string(),
                                first_missing_sequence: seq,
                                last_missing_sequence: seq,
                                gap_count: 1,
                                timestamp: now,
                            },
                        );
                        return Ok(seq);
                    }
                    EventOverflowPolicy::Reject | EventOverflowPolicy::Block => {
                        return Err(BackpressureError::QueueFull {
                            count: inner.queue.len(),
                            bytes: inner.current_bytes,
                            max_messages: self.quota.max_queue_messages,
                            max_bytes: self.quota.max_queue_bytes,
                        });
                    }
                },
                MessageClass::OrdinaryNotifications => {
                    return Err(BackpressureError::QueueFull {
                        count: inner.queue.len(),
                        bytes: inner.current_bytes,
                        max_messages: self.quota.max_queue_messages,
                        max_bytes: self.quota.max_queue_bytes,
                    });
                }
                MessageClass::WorkflowStateTransitions => {
                    return Err(BackpressureError::WorkflowTransitionRejected {
                        reason: format!(
                            "Queue capacity reached ({} msgs, {} bytes)",
                            inner.queue.len(),
                            inner.current_bytes
                        ),
                    });
                }
                MessageClass::DurableMailboxMessages => {
                    return Err(BackpressureError::DurablePersistenceRequired(format!(
                        "Durable mailbox capacity reached ({} msgs, {} bytes)",
                        inner.queue.len(),
                        inner.current_bytes
                    )));
                }
            }
        }

        inner.seq_counter += 1;
        let seq = inner.seq_counter;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);

        inner.queue.push_back(QueuedMessage {
            seq,
            class,
            topic: topic.to_string(),
            payload: payload.to_string(),
            size_bytes: msg_len,
            timestamp: now,
        });
        inner.current_bytes += msg_len;
        Ok(seq)
    }

    pub fn pop(&self) -> Option<QueuedMessage> {
        let mut inner = self.inner.lock();
        if let Some(msg) = inner.queue.pop_front() {
            inner.current_bytes = inner.current_bytes.saturating_sub(msg.size_bytes);
            let _ = self
                .quota_lease
                .set_usage(inner.current_bytes, self.quota.max_tenant_backlog_bytes);
            Some(msg)
        } else {
            None
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().queue.is_empty()
    }

    pub fn current_bytes(&self) -> usize {
        self.inner.lock().current_bytes
    }

    /// Returns queue length and payload bytes from one consistent snapshot.
    pub fn stats(&self) -> (usize, usize) {
        let inner = self.inner.lock();
        (inner.queue.len(), inner.current_bytes)
    }

    pub fn drain_delivery_gaps(&self) -> Vec<DeliveryGapEvent> {
        let mut inner = self.inner.lock();
        std::mem::take(&mut inner.dropped_gaps)
    }

    pub fn static_telemetry_tags(
        class: MessageClass,
        status: &'static str,
    ) -> [(&'static str, &'static str); 2] {
        let class_tag = match class {
            MessageClass::BestEffortTelemetry => "telemetry",
            MessageClass::OrdinaryNotifications => "notification",
            MessageClass::WorkflowStateTransitions => "workflow",
            MessageClass::DurableMailboxMessages => "mailbox",
        };
        [("event_class", class_tag), ("status", status)]
    }
}

/// SQLite-backed FIFO mailbox for messages that must survive process restarts.
/// Unlike `BoundedMailbox`, this type accepts only durable mailbox messages and
/// commits every enqueue/dequeue transaction before returning.
#[derive(Clone)]
pub struct SqliteMailbox {
    quota: FlowControlQuota,
    conn: Arc<parking_lot::Mutex<Connection>>,
    quota_lease: Arc<TenantQuotaLease>,
    warnings: Arc<[ish_data_plane::types::Warning]>,
}

/// SQLite `synchronous` setting of a durable mailbox when none is requested.
pub const DEFAULT_MAILBOX_SQLITE_SYNCHRONOUS: &str = "FULL";

impl SqliteMailbox {
    pub fn open<P: AsRef<std::path::Path>>(
        path: P,
        quota: FlowControlQuota,
    ) -> Result<Self, rusqlite::Error> {
        Self::open_with_synchronous(path, quota, None)
    }

    pub fn open_for_tenant<P: AsRef<std::path::Path>>(
        path: P,
        quota: FlowControlQuota,
        tenant_id: impl Into<String>,
    ) -> Result<Self, rusqlite::Error> {
        Self::open_for_tenant_with_synchronous(path, quota, tenant_id, None)
    }

    /// [`SqliteMailbox::open`] with a SQLite `synchronous` setting; `None` keeps the default.
    pub fn open_with_synchronous<P: AsRef<std::path::Path>>(
        path: P,
        quota: FlowControlQuota,
        synchronous: Option<&str>,
    ) -> Result<Self, rusqlite::Error> {
        Self::open_file(path.as_ref(), quota, None, synchronous)
    }

    /// [`SqliteMailbox::open_for_tenant`] with a SQLite `synchronous` setting (`OFF`, `NORMAL`,
    /// `FULL` or `EXTRA`); `None` keeps [`DEFAULT_MAILBOX_SQLITE_SYNCHRONOUS`].
    pub fn open_for_tenant_with_synchronous<P: AsRef<std::path::Path>>(
        path: P,
        quota: FlowControlQuota,
        tenant_id: impl Into<String>,
        synchronous: Option<&str>,
    ) -> Result<Self, rusqlite::Error> {
        Self::open_file(path.as_ref(), quota, Some(tenant_id.into()), synchronous)
    }

    /// Opens the mailbox; without a tenant its backlog counts for this mailbox only.
    fn open_file(
        path: &std::path::Path,
        quota: FlowControlQuota,
        tenant_id: Option<String>,
        synchronous: Option<&str>,
    ) -> Result<Self, rusqlite::Error> {
        // As for a persistence store: `~` is the home directory and the missing directories of the path are created.
        let path = &private_fs::expand_home(path, std::env::home_dir()).map_err(cannot_open)?;
        private_fs::create_database_parent(path).map_err(|error| {
            cannot_open(format!(
                "cannot create the mailbox directory of '{}': {error}",
                path.display()
            ))
        })?;
        let prepared = |error| cannot_open(format!("cannot prepare the mailbox file: {error}"));
        let warnings = private_fs::prepare_private_database(path)
            .map_err(prepared)?
            .into_iter()
            .collect();
        let mut conn = Connection::open(path)?;
        conn.pragma_update(
            None,
            "busy_timeout",
            crate::wal::WalSqliteSettings::default().busy_timeout_ms(),
        )?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(
            None,
            "synchronous",
            synchronous.unwrap_or(DEFAULT_MAILBOX_SQLITE_SYNCHRONOUS),
        )?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ish_mailbox_messages (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                topic TEXT NOT NULL,
                payload TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                timestamp REAL NOT NULL,
                claim_token TEXT,
                lease_until REAL
            );",
        )?;
        // Upgrade mailboxes created by earlier releases without disturbing queued rows.
        let mut columns = conn.prepare("PRAGMA table_info(ish_mailbox_messages)")?;
        let names = columns
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<std::collections::HashSet<_>, _>>()?;
        drop(columns);
        if !names.contains("claim_token") {
            conn.execute(
                "ALTER TABLE ish_mailbox_messages ADD COLUMN claim_token TEXT",
                [],
            )?;
        }
        if !names.contains("lease_until") {
            conn.execute(
                "ALTER TABLE ish_mailbox_messages ADD COLUMN lease_until REAL",
                [],
            )?;
        }
        // The count is read and registered under the database's write lock, so no other handle of
        // the mailbox sends or removes in between.
        let counting = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_bytes = counting.query_row(
            "SELECT COALESCE(SUM(size_bytes),0) FROM ish_mailbox_messages",
            [],
            |row| row.get::<_, i64>(0),
        )? as usize;
        #[cfg(test)]
        after_count();
        // Only now does the file exist on every platform: outside Unix SQLite creates it, so before that the
        // first handle would be counted under another spelling than the next ones.
        let (quota_key, file) = durable_mailbox_quota_key(path).map_err(prepared)?;
        let tenant_id = tenant_id.unwrap_or_else(|| format!("{OWN_TENANT}{quota_key}"));
        let quota_lease = Arc::new(TenantQuotaLease::register(
            tenant_id,
            quota_key,
            current_bytes,
            quota.max_tenant_backlog_bytes,
            file,
        ));
        counting.commit()?;
        Ok(Self {
            quota,
            conn: Arc::new(parking_lot::Mutex::new(conn)),
            quota_lease,
            warnings,
        })
    }

    /// What opening the mailbox could not do to keep its files readable by their owner only (empty when
    /// nothing went wrong).
    pub fn warnings(&self) -> &[ish_data_plane::types::Warning] {
        &self.warnings
    }

    pub fn send(&self, topic: &str, payload: &str) -> Result<u64, BackpressureError> {
        let size = payload.len();
        if size > self.quota.max_message_bytes {
            return Err(BackpressureError::MessageBytesExceeded {
                size,
                limit: self.quota.max_message_bytes,
            });
        }
        let mut conn = self.conn.lock();
        let wait = conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, i64>(0))
            .map_err(|e| BackpressureError::DurablePersistenceRequired(e.to_string()))?;
        // Declared before the transaction, so held until it has committed or rolled back.
        let _locks = self
            .quota_lease
            .send_locks(std::time::Duration::from_millis(wait.max(0) as u64))
            .map_err(|e| BackpressureError::DurablePersistenceRequired(e.to_string()))?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| BackpressureError::DurablePersistenceRequired(e.to_string()))?;
        let (count, bytes): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM ish_mailbox_messages",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| BackpressureError::DurablePersistenceRequired(e.to_string()))?;
        if count as usize >= self.quota.max_queue_messages
            || (bytes as usize).saturating_add(size) > self.quota.max_queue_bytes
        {
            return Err(BackpressureError::QueueFull {
                count: count as usize,
                bytes: bytes as usize,
                max_messages: self.quota.max_queue_messages,
                max_bytes: self.quota.max_queue_bytes,
            });
        }
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        tx.execute("INSERT INTO ish_mailbox_messages(topic,payload,size_bytes,timestamp) VALUES (?1,?2,?3,?4)",
            params![topic, payload, size as i64, timestamp])
            .map_err(|e| BackpressureError::DurablePersistenceRequired(e.to_string()))?;
        let seq = tx.last_insert_rowid() as u64;
        let previous_bytes = bytes as usize;
        let projected_bytes = previous_bytes.saturating_add(size);
        let reservation = self.quota_lease.reserve(
            previous_bytes,
            projected_bytes,
            self.quota.max_tenant_backlog_bytes,
        )?;
        #[cfg(test)]
        before_send_commit();
        Self::commit_counted(tx, reservation)
            .map_err(|error| BackpressureError::DurablePersistenceRequired(error.to_string()))?;
        Ok(seq)
    }

    /// Commit `tx`, whose bytes `reservation` counts already. A commit that fails gives them back
    /// while the write lock is still held.
    fn commit_counted(
        tx: rusqlite::Transaction<'_>,
        reservation: Reservation<'_>,
    ) -> Result<(), rusqlite::Error> {
        tx.execute_batch("COMMIT")?;
        reservation.keep();
        Ok(())
    }

    /// Commit the removal that `tx` made and count it. The count is taken from the database
    /// under the write lock, so no other handle of the mailbox sends in between.
    fn commit_removal(&self, tx: rusqlite::Transaction<'_>) -> Result<(), rusqlite::Error> {
        let remaining = tx.query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM ish_mailbox_messages",
            [],
            |row| row.get::<_, i64>(0),
        )? as usize;
        #[cfg(test)]
        before_commit();
        self.quota_lease.commit_lowered(tx, remaining)
    }

    pub fn pop(&self) -> Result<Option<QueuedMessage>, rusqlite::Error> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(i64, String, String, i64, f64)> = tx.query_row(
            "SELECT seq,topic,payload,size_bytes,timestamp FROM ish_mailbox_messages ORDER BY seq LIMIT 1", [],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)),
        ).optional()?;
        if let Some((seq, topic, payload, size, timestamp)) = row {
            tx.execute("DELETE FROM ish_mailbox_messages WHERE seq=?1", [seq])?;
            self.commit_removal(tx)?;
            #[cfg(test)]
            after_removal();
            Ok(Some(QueuedMessage {
                seq: seq as u64,
                class: MessageClass::DurableMailboxMessages,
                topic,
                payload,
                size_bytes: size as usize,
                timestamp,
            }))
        } else {
            tx.commit()?;
            Ok(None)
        }
    }

    /// Lease the oldest unclaimed or expired message. A worker that crashes
    /// leaves the row intact; it becomes visible again when the lease expires.
    pub fn claim(&self, lease_seconds: f64) -> Result<Option<ClaimedMailboxMessage>, String> {
        if !lease_seconds.is_finite() || lease_seconds <= 0.0 || lease_seconds > 86_400.0 {
            return Err("lease_seconds must be finite and between 0 and 86400".to_string());
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let lease_until = now + lease_seconds;
        let token = uuid::Uuid::new_v4().to_string();
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let row: Option<(i64, String, String, i64, f64)> = tx
            .query_row(
                "SELECT seq,topic,payload,size_bytes,timestamp FROM ish_mailbox_messages
                 WHERE claim_token IS NULL OR lease_until <= ?1 ORDER BY seq LIMIT 1",
                [now],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((seq, topic, payload, size, timestamp)) = row else {
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(None);
        };
        tx.execute(
            "UPDATE ish_mailbox_messages SET claim_token=?1, lease_until=?2 WHERE seq=?3",
            params![token, lease_until, seq],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(Some(ClaimedMailboxMessage {
            message: QueuedMessage {
                seq: seq as u64,
                class: MessageClass::DurableMailboxMessages,
                topic,
                payload,
                size_bytes: size as usize,
                timestamp,
            },
            lease_token: token,
            lease_until,
        }))
    }

    /// Acknowledge only the currently valid lease. Expired or superseded
    /// workers cannot delete a message after another worker has reclaimed it.
    pub fn ack(&self, seq: u64, lease_token: &str) -> Result<bool, rusqlite::Error> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM ish_mailbox_messages WHERE seq=?1 AND claim_token=?2 AND lease_until>?3",
            params![seq as i64, lease_token, now],
        )?;
        if removed == 0 {
            tx.commit()?;
            return Ok(false);
        }
        self.commit_removal(tx)?;
        #[cfg(test)]
        after_removal();
        Ok(true)
    }

    pub fn len(&self) -> Result<usize, rusqlite::Error> {
        self.conn
            .lock()
            .query_row("SELECT COUNT(*) FROM ish_mailbox_messages", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|n| n as usize)
    }

    pub fn is_empty(&self) -> Result<bool, rusqlite::Error> {
        self.len().map(|length| length == 0)
    }

    /// The flow-control limits this mailbox enforces.
    pub fn quota(&self) -> &FlowControlQuota {
        &self.quota
    }

    pub fn current_bytes(&self) -> Result<usize, rusqlite::Error> {
        self.conn
            .lock()
            .query_row(
                "SELECT COALESCE(SUM(size_bytes),0) FROM ish_mailbox_messages",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n as usize)
    }

    /// Returns queue length and payload bytes while holding the connection lock.
    /// The SQLite `synchronous` setting of the mailbox connection, read back from SQLite.
    pub fn sqlite_synchronous(&self) -> Result<&'static str, rusqlite::Error> {
        let level = self
            .conn
            .lock()
            .query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))?;
        Ok(crate::wal::sqlite_synchronous_name(level))
    }

    pub fn stats(&self) -> Result<(usize, usize), rusqlite::Error> {
        let conn = self.conn.lock();
        let count = conn.query_row("SELECT COUNT(*) FROM ish_mailbox_messages", [], |row| {
            row.get::<_, i64>(0)
        })? as usize;
        let bytes = conn.query_row(
            "SELECT COALESCE(SUM(size_bytes),0) FROM ish_mailbox_messages",
            [],
            |row| row.get::<_, i64>(0),
        )? as usize;
        Ok((count, bytes))
    }
}

/// Merge adjacent losses for the same topic. Under sustained overload this
/// keeps telemetry bounded by the number of distinct loss runs instead of
/// allocating one record for every dropped event.
fn record_delivery_gap(gaps: &mut Vec<DeliveryGapEvent>, gap: DeliveryGapEvent) {
    if let Some(previous) = gaps.last_mut() {
        if previous.topic == gap.topic
            && previous.last_missing_sequence.checked_add(1) == Some(gap.first_missing_sequence)
        {
            previous.last_missing_sequence = gap.last_missing_sequence;
            previous.gap_count = previous.gap_count.saturating_add(gap.gap_count);
            previous.timestamp = gap.timestamp;
            return;
        }
    }
    gaps.push(gap);
}

/// What a test makes happen in the middle of a mailbox operation.
#[cfg(test)]
type Between = Box<dyn FnOnce()>;

#[cfg(test)]
thread_local! {
    /// Between the recount that follows a removal and its commit.
    static BEFORE_COMMIT: std::cell::RefCell<Option<Between>> = const { std::cell::RefCell::new(None) };
    /// After a removal is committed.
    static AFTER_REMOVAL: std::cell::RefCell<Option<Between>> = const { std::cell::RefCell::new(None) };
    /// Between a removal's commit and the lowering of the tenant's count.
    static AFTER_COMMIT: std::cell::RefCell<Option<Between>> = const { std::cell::RefCell::new(None) };
    /// Between a send's count and its commit.
    static BEFORE_SEND_COMMIT: std::cell::RefCell<Option<Between>> = const { std::cell::RefCell::new(None) };
    /// Between an opening's count of the queued bytes and its registration.
    static AFTER_COUNT: std::cell::RefCell<Option<Between>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn after_removal() {
    if let Some(run) = AFTER_REMOVAL.take() {
        run();
    }
}

#[cfg(test)]
fn before_commit() {
    if let Some(run) = BEFORE_COMMIT.take() {
        run();
    }
}

#[cfg(test)]
fn after_commit() {
    if let Some(run) = AFTER_COMMIT.take() {
        run();
    }
}

#[cfg(test)]
fn before_send_commit() {
    if let Some(run) = BEFORE_SEND_COMMIT.take() {
        run();
    }
}

#[cfg(test)]
fn after_count() {
    if let Some(run) = AFTER_COUNT.take() {
        run();
    }
}

#[cfg(test)]
mod mailbox_tests {
    use super::*;

    /// A topic that holds `*` is delivered to the subscribers of a pattern with `*` there.
    #[test]
    fn a_topic_that_holds_a_wildcard_character_reaches_its_subscribers() {
        for (topic, pattern) in [("job.*x", "job.*"), ("*.log", "*.log*"), ("a?b", "a*")] {
            assert!(
                topic_matches(topic, pattern, TopicGrammar::Fnmatch),
                "{pattern} {topic}"
            );
            let bus = EventBus::new();
            let mut inbox = bus.subscribe(pattern);
            bus.publish(topic, "m").unwrap();
            assert_eq!(inbox.try_recv().unwrap(), "m", "{pattern} {topic}");
        }
    }

    #[test]
    fn mailbox_payload_encoder_matches_compact_sorted_json_and_string_passthrough() {
        let value = serde_json::json!({"z": 1, "a": [true, "café"]});
        assert_eq!(
            encode_mailbox_payload(&value),
            "{\"a\":[true,\"café\"],\"z\":1}"
        );
        assert_eq!(
            encode_mailbox_payload(&serde_json::json!("verbatim\nstring")),
            "verbatim\nstring"
        );
    }

    #[test]
    fn mailbox_message_limits_count_utf8_bytes_for_string_payloads() {
        let quota = FlowControlQuota {
            max_queue_messages: 10,
            max_queue_bytes: 20,
            max_message_bytes: 5,
            max_tenant_backlog_bytes: 20,
        };
        let payload = encode_mailbox_payload(&serde_json::json!("é🙂"));
        assert_eq!(payload.len(), 6);

        let bounded = BoundedMailbox::new(quota.clone(), EventOverflowPolicy::Reject);
        assert!(matches!(
            bounded.send(MessageClass::OrdinaryNotifications, "unicode", &payload),
            Err(BackpressureError::MessageBytesExceeded { size: 6, limit: 5 })
        ));

        let directory = tempfile::tempdir().unwrap();
        let durable = SqliteMailbox::open(directory.path().join("unicode.sqlite"), quota).unwrap();
        assert!(matches!(
            durable.send("unicode", &payload),
            Err(BackpressureError::MessageBytesExceeded { size: 6, limit: 5 })
        ));
    }

    #[test]
    fn mailbox_stats_return_consistent_lengths_and_payload_bytes() {
        let bounded = BoundedMailbox::new(FlowControlQuota::default(), EventOverflowPolicy::Reject);
        assert_eq!(bounded.stats(), (0, 0));
        bounded
            .send(MessageClass::OrdinaryNotifications, "topic", "abc")
            .unwrap();
        assert_eq!(bounded.stats(), (1, 3));
        bounded.pop();
        assert_eq!(bounded.stats(), (0, 0));

        let dir = tempfile::tempdir().unwrap();
        let durable =
            SqliteMailbox::open(dir.path().join("stats.sqlite"), FlowControlQuota::default())
                .unwrap();
        assert_eq!(durable.stats().unwrap(), (0, 0));
        durable.send("topic", "abcd").unwrap();
        assert_eq!(durable.stats().unwrap(), (1, 4));
        durable.pop().unwrap();
        assert_eq!(durable.stats().unwrap(), (0, 0));
    }

    #[test]
    fn sqlite_mailbox_survives_reopen_and_preserves_fifo_sequences() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailbox.sqlite");
        let quota = FlowControlQuota {
            max_queue_messages: 4,
            max_queue_bytes: 64,
            max_message_bytes: 32,
            max_tenant_backlog_bytes: 64,
        };
        let first = SqliteMailbox::open(&path, quota.clone()).unwrap();
        assert_eq!(first.send("inbox.a", "one").unwrap(), 1);
        assert_eq!(first.send("inbox.a", "two").unwrap(), 2);
        drop(first);
        let reopened = SqliteMailbox::open(&path, quota).unwrap();
        assert_eq!(reopened.len().unwrap(), 2);
        assert_eq!(reopened.current_bytes().unwrap(), 6);
        let one = reopened.pop().unwrap().unwrap();
        assert_eq!(
            (one.seq, one.topic.as_str(), one.payload.as_str()),
            (1, "inbox.a", "one")
        );
        assert_eq!(reopened.send("inbox.a", "three").unwrap(), 3);
        assert_eq!(reopened.pop().unwrap().unwrap().payload, "two");
        assert_eq!(reopened.pop().unwrap().unwrap().payload, "three");
        assert!(reopened.pop().unwrap().is_none());
    }

    #[test]
    fn sqlite_mailbox_claim_survives_restart_and_requires_ack() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailbox.sqlite");
        let quota = FlowControlQuota::default();
        let mailbox = SqliteMailbox::open(&path, quota.clone()).unwrap();
        mailbox.send("inbox", "payload").unwrap();
        let claim = mailbox.claim(30.0).unwrap().unwrap();
        assert_eq!(claim.message.payload, "payload");
        assert!(mailbox.claim(30.0).unwrap().is_none());
        drop(mailbox);

        let reopened = SqliteMailbox::open(&path, quota).unwrap();
        assert_eq!(reopened.len().unwrap(), 1);
        assert!(reopened.claim(30.0).unwrap().is_none());
        assert!(!reopened.ack(claim.message.seq, "wrong-token").unwrap());
        assert!(reopened.ack(claim.message.seq, &claim.lease_token).unwrap());
        assert_eq!(reopened.len().unwrap(), 0);
    }

    #[test]
    fn expired_mailbox_claim_can_be_reclaimed_but_stale_worker_cannot_ack() {
        let dir = tempfile::tempdir().unwrap();
        let mailbox = SqliteMailbox::open(
            dir.path().join("mailbox.sqlite"),
            FlowControlQuota::default(),
        )
        .unwrap();
        mailbox.send("inbox", "payload").unwrap();
        let old = mailbox.claim(0.01).unwrap().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let current = mailbox.claim(30.0).unwrap().unwrap();
        assert_ne!(old.lease_token, current.lease_token);
        assert!(!mailbox.ack(old.message.seq, &old.lease_token).unwrap());
        assert!(mailbox
            .ack(current.message.seq, &current.lease_token)
            .unwrap());
        assert_eq!(mailbox.len().unwrap(), 0);
    }

    #[test]
    fn sqlite_mailbox_claim_is_atomic_across_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailbox.sqlite");
        let first = SqliteMailbox::open(&path, FlowControlQuota::default()).unwrap();
        let second = SqliteMailbox::open(&path, FlowControlQuota::default()).unwrap();
        first.send("inbox", "payload").unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let a_barrier = barrier.clone();
        let a = std::thread::spawn(move || {
            a_barrier.wait();
            first.claim(30.0).unwrap()
        });
        let b_barrier = barrier.clone();
        let b = std::thread::spawn(move || {
            b_barrier.wait();
            second.claim(30.0).unwrap()
        });
        barrier.wait();
        let claims = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(claims.iter().filter(|claim| claim.is_some()).count(), 1);
    }

    #[test]
    fn a_file_uri_mailbox_is_the_owner_only_file_it_names() {
        #[cfg(unix)]
        let _umask = crate::store_file_tests::Umask022::set();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("box").join("m.sqlite");
        let uri = crate::store_file_tests::file_uri(&path, "mode=rwc");
        let mailbox = SqliteMailbox::open(&uri, FlowControlQuota::default()).unwrap();
        assert_eq!(mailbox.send("inbox", "one").unwrap(), 1);
        assert!(path.is_file());
        assert!(
            !std::path::Path::new("file:").exists(),
            "no folder named after the URI"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
        }
        drop(mailbox);
    }

    /// Every spelling of one file is one mailbox: the bytes queued in it count once, on every handle.
    #[test]
    fn a_path_and_a_file_uri_of_one_mailbox_share_its_byte_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.sqlite");
        let uri = crate::store_file_tests::file_uri(&path, "mode=rwc");
        let by_uri = SqliteMailbox::open(&uri, FlowControlQuota::default()).unwrap();
        let by_path = SqliteMailbox::open(&path, FlowControlQuota::default()).unwrap();
        by_uri.send("inbox", "12345").unwrap();
        assert_eq!(by_uri.quota_lease.usage(), 5);
        assert_eq!(by_path.quota_lease.usage(), 5);
        let memory = |path: &str| SqliteMailbox::open(path, FlowControlQuota::default()).unwrap();
        for path in [":memory:", "file::memory:"] {
            let (one, other) = (memory(path), memory(path));
            one.send("inbox", "12345").unwrap();
            assert_eq!(other.quota_lease.usage(), 0, "{path}");
        }
    }

    /// A file whose mode ish does not change is said on the mailbox.
    #[cfg(unix)]
    #[test]
    fn a_linked_mailbox_opens_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let (target, link) = (dir.path().join("real.db"), dir.path().join("m.db"));
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mailbox = SqliteMailbox::open(&link, FlowControlQuota::default()).unwrap();
        assert_eq!(mailbox.warnings().len(), 1, "{:?}", mailbox.warnings());
        assert!(mailbox.warnings()[0].message.contains("not a regular file"));
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_mailbox_is_owner_only_including_wal_and_shm() {
        use std::os::unix::fs::PermissionsExt;
        crate::store_file_tests::with_umask_022(|| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("box").join("m.sqlite");
            let mailbox = SqliteMailbox::open(&path, FlowControlQuota::default()).unwrap();
            let mode =
                |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&dir.path().join("box/m.sqlite-wal")), 0o600);
            assert_eq!(mode(&dir.path().join("box/m.sqlite-shm")), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
            drop(mailbox);
        });
    }

    #[test]
    fn sqlite_mailbox_upgrades_legacy_queue_without_losing_messages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-mailbox.sqlite");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE ish_mailbox_messages (
                    seq INTEGER PRIMARY KEY AUTOINCREMENT,
                    topic TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    size_bytes INTEGER NOT NULL,
                    timestamp REAL NOT NULL
                );
                INSERT INTO ish_mailbox_messages(topic,payload,size_bytes,timestamp)
                    VALUES ('inbox','legacy',6,1.0);",
            )
            .unwrap();
        }
        let mailbox = SqliteMailbox::open(&path, FlowControlQuota::default()).unwrap();
        let claim = mailbox.claim(30.0).unwrap().unwrap();
        assert_eq!(claim.message.payload, "legacy");
        assert!(mailbox.ack(claim.message.seq, &claim.lease_token).unwrap());
    }

    #[test]
    fn sqlite_mailbox_enforces_capacity_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let quota = FlowControlQuota {
            max_queue_messages: 1,
            max_queue_bytes: 3,
            max_message_bytes: 3,
            max_tenant_backlog_bytes: 3,
        };
        let mailbox = SqliteMailbox::open(dir.path().join("mailbox.sqlite"), quota).unwrap();
        mailbox.send("inbox", "abc").unwrap();
        assert!(matches!(
            mailbox.send("inbox", "x"),
            Err(BackpressureError::QueueFull { .. })
        ));
        assert_eq!(mailbox.len().unwrap(), 1);
    }

    #[test]
    fn bounded_mailboxes_enforce_aggregate_tenant_backlog() {
        let tenant = format!(
            "test-tenant-{}",
            NEXT_MAILBOX_QUOTA_KEY.fetch_add(1, Ordering::Relaxed)
        );
        let quota = FlowControlQuota {
            max_queue_messages: 10,
            max_queue_bytes: 100,
            max_message_bytes: 100,
            max_tenant_backlog_bytes: 5,
        };
        let first = BoundedMailbox::new_for_tenant(
            quota.clone(),
            EventOverflowPolicy::Reject,
            tenant.clone(),
        );
        let second = BoundedMailbox::new_for_tenant(quota, EventOverflowPolicy::Reject, tenant);
        first
            .send(MessageClass::OrdinaryNotifications, "a", "123")
            .unwrap();
        assert!(matches!(
            second.send(MessageClass::OrdinaryNotifications, "b", "456"),
            Err(BackpressureError::TenantBacklogExceeded { bytes: 6, limit: 5 })
        ));
        first.pop().unwrap();
        second
            .send(MessageClass::OrdinaryNotifications, "b", "456")
            .unwrap();
    }

    #[test]
    fn durable_mailboxes_enforce_aggregate_tenant_backlog_and_release_on_pop() {
        let dir = tempfile::tempdir().unwrap();
        let tenant = format!(
            "test-tenant-{}",
            NEXT_MAILBOX_QUOTA_KEY.fetch_add(1, Ordering::Relaxed)
        );
        let quota = FlowControlQuota {
            max_queue_messages: 10,
            max_queue_bytes: 100,
            max_message_bytes: 100,
            max_tenant_backlog_bytes: 5,
        };
        let first = SqliteMailbox::open_for_tenant(
            dir.path().join("first.sqlite"),
            quota.clone(),
            tenant.clone(),
        )
        .unwrap();
        let second =
            SqliteMailbox::open_for_tenant(dir.path().join("second.sqlite"), quota, tenant)
                .unwrap();
        first.send("a", "123").unwrap();
        assert!(matches!(
            second.send("b", "456"),
            Err(BackpressureError::TenantBacklogExceeded { bytes: 6, limit: 5 })
        ));
        first.pop().unwrap();
        second.send("b", "456").unwrap();
        let claim = second.claim(30.0).unwrap().unwrap();
        assert!(second.ack(claim.message.seq, &claim.lease_token).unwrap());
        first.send("a", "12345").unwrap();
    }

    #[test]
    fn an_in_memory_mailbox_leaves_no_tenant_quota_behind() {
        let tenant = "tenant-of-a-dropped-memory-mailbox";
        let quota = |backlog| FlowControlQuota {
            max_tenant_backlog_bytes: backlog,
            ..FlowControlQuota::default()
        };
        let small = SqliteMailbox::open_for_tenant(":memory:", quota(4), tenant).unwrap();
        small.send("inbox", "1234").unwrap();
        drop(small);
        assert!(!tenant_quota_registry().tenants.lock().contains_key(tenant));
        // The limit of the dropped mailbox does not go on for the tenant.
        let large = SqliteMailbox::open_for_tenant(":memory:", quota(100), tenant).unwrap();
        large.send("inbox", "123456789").unwrap();
    }

    fn tenant_quota(backlog: usize) -> FlowControlQuota {
        FlowControlQuota {
            max_tenant_backlog_bytes: backlog,
            ..FlowControlQuota::default()
        }
    }

    #[test]
    fn a_removal_commits_without_holding_up_other_mailboxes() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.db");
        let tenant = "tenant-of-a-slow-removal";
        let first = SqliteMailbox::open_for_tenant(&path, tenant_quota(100), tenant).unwrap();
        first.send("inbox", "123").unwrap();
        let second =
            Arc::new(SqliteMailbox::open_for_tenant(&path, tenant_quota(100), tenant).unwrap());
        // The hook's own reference is not the last: dropping a handle takes the registry too.
        let _second = Arc::clone(&second);
        let (sent, was_sent) = std::sync::mpsc::channel();
        let elsewhere = folder.path().join("b.db");
        AFTER_COMMIT.set(Some(Box::new(move || {
            // Another mailbox of the process, on a thread of its own so that a held lock fails the
            // test instead of hanging it.
            let (done, is_done) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let other = SqliteMailbox::open(elsewhere, FlowControlQuota::default()).unwrap();
                other.send("inbox", "x").unwrap();
                done.send(()).unwrap();
            });
            let ran = is_done.recv_timeout(std::time::Duration::from_secs(10));
            sent.send(ran.is_ok()).unwrap();
            if ran.is_err() {
                return; // the registry is held: a send here would wait for this thread
            }
            // And a send to this mailbox between the commit and the lowered count.
            second.send("inbox", "4567").unwrap();
            assert_eq!(second.quota_lease.usage(), 4);
        })));
        first.pop().unwrap().unwrap();
        assert_eq!(was_sent.try_recv(), Ok(true));
        // The removal did not put its older count over the newer one.
        assert_eq!(first.quota_lease.usage(), 4);
    }

    #[test]
    fn a_tenant_is_refused_only_for_what_its_mailboxes_still_hold() {
        let folder = tempfile::tempdir().unwrap();
        let tenant = "tenant-emptied-by-another-process";
        let open = |name: &str| {
            SqliteMailbox::open_for_tenant(folder.path().join(name), tenant_quota(10), tenant)
                .unwrap()
        };
        let (first, second) = (open("a.db"), open("b.db"));
        first.send("inbox", "12345678").unwrap();
        assert!(second.send("inbox", "12345678").is_err());
        // Another process takes the message.
        Connection::open(folder.path().join("a.db"))
            .unwrap()
            .execute("DELETE FROM ish_mailbox_messages", [])
            .unwrap();
        second.send("inbox", "12345678").unwrap();
    }

    #[test]
    fn what_another_process_sent_counts_against_the_tenants_limit() {
        let folder = tempfile::tempdir().unwrap();
        let tenant = "tenant-filled-by-another-process";
        let open = |name: &str| {
            SqliteMailbox::open_for_tenant(folder.path().join(name), tenant_quota(10), tenant)
                .unwrap()
        };
        let (first, _second) = (open("a.db"), open("b.db"));
        first.send("inbox", "1").unwrap();
        // Another process puts a message into the second mailbox; nothing was refused here before.
        Connection::open(folder.path().join("b.db"))
            .unwrap()
            .execute(
                "INSERT INTO ish_mailbox_messages(topic,payload,size_bytes,timestamp) VALUES ('inbox','12345678',8,0)",
                [],
            )
            .unwrap();
        assert!(matches!(
            first.send("inbox", "12"),
            Err(BackpressureError::TenantBacklogExceeded {
                bytes: 11,
                limit: 10
            })
        ));
        first.send("inbox", "1").unwrap();
    }

    #[test]
    fn a_send_waits_for_another_processes_send_to_the_tenant() {
        let folder = tempfile::tempdir().unwrap();
        let tenant = "tenant-another-process-sends-to";
        let open = |name: &str| {
            SqliteMailbox::open_for_tenant(folder.path().join(name), tenant_quota(10), tenant)
                .unwrap()
        };
        let (first, second) = (open("a.db"), open("b.db"));
        first
            .conn
            .lock()
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        // Another process is between its count and its commit.
        let file = second
            .quota_lease
            .with_usage(|usage| usage.file.clone())
            .unwrap();
        let held = lock_for_send(&file.unwrap().0, std::time::Instant::now()).unwrap();
        assert!(matches!(
            first.send("inbox", "1"),
            Err(BackpressureError::DurablePersistenceRequired(_))
        ));
        held.unlock().unwrap();
        first.send("inbox", "1").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_send_lock_has_the_access_rights_of_the_database() {
        use std::os::unix::fs::PermissionsExt;
        for mode in [0o600, 0o660] {
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("a.db");
            let mailbox =
                SqliteMailbox::open_for_tenant(&path, tenant_quota(10), "rights").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            mailbox.send("inbox", "1").unwrap();
            let lock = std::fs::metadata(folder.path().join("a.db.send-lock")).unwrap();
            assert_eq!(lock.permissions().mode() & 0o777, mode);
        }
    }

    #[test]
    fn a_send_under_way_stays_counted_when_the_counts_are_read_again() {
        let folder = tempfile::tempdir().unwrap();
        let tenant = "tenant-with-a-send-under-way";
        let open = |name: &str| {
            SqliteMailbox::open_for_tenant(folder.path().join(name), tenant_quota(10), tenant)
                .unwrap()
        };
        let (first, second) = (open("a.db"), open("b.db"));
        BEFORE_SEND_COMMIT.set(Some(Box::new(move || {
            // The database of the first mailbox shows nothing yet.
            assert!(second.send("inbox", "12345678").is_err());
        })));
        first.send("inbox", "12345678").unwrap();
    }

    #[test]
    fn a_mailbox_entry_goes_with_the_last_handle_of_its_file() {
        let folder = tempfile::tempdir().unwrap();
        let tenant = "tenant-of-a-closed-file-mailbox";
        let open = || {
            SqliteMailbox::open_for_tenant(folder.path().join("a.db"), tenant_quota(10), tenant)
                .unwrap()
        };
        let (first, second) = (open(), open());
        first.send("inbox", "123").unwrap();
        drop(first);
        assert_eq!(second.quota_lease.usage(), 3);
        drop(second);
        assert!(!tenant_quota_registry().tenants.lock().contains_key(tenant));
    }

    #[test]
    fn a_send_during_another_handles_opening_stays_counted() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mailbox.sqlite");
        let quota = FlowControlQuota {
            max_tenant_backlog_bytes: 10,
            ..FlowControlQuota::default()
        };
        let tenant = format!("opening-{}", path.display());
        let open = |file: &std::path::Path| {
            SqliteMailbox::open_for_tenant(file, quota.clone(), tenant.clone()).unwrap()
        };
        let sender = std::rc::Rc::new(open(&path));
        let neighbour = open(&directory.path().join("neighbour.sqlite"));
        sender.send("topic", "12345").unwrap();
        // A send that cannot run yet is refused at once rather than waited for.
        sender
            .conn
            .lock()
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        let sent = std::rc::Rc::new(std::cell::Cell::new(false));
        let (during, done) = (sender.clone(), sent.clone());
        AFTER_COUNT.set(Some(Box::new(move || {
            done.set(during.send("topic", "123").is_ok());
        })));
        let _opened = open(&path);
        if !sent.get() {
            sender.send("topic", "123").unwrap();
        }
        assert_eq!(sender.current_bytes().unwrap(), 8);
        assert!(matches!(
            neighbour.send("topic", "123"),
            Err(BackpressureError::TenantBacklogExceeded { .. })
        ));
    }

    #[test]
    fn a_removal_is_counted_while_another_connection_holds_the_write_lock() {
        for acknowledge in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("mailbox.sqlite");
            let quota = FlowControlQuota {
                max_tenant_backlog_bytes: 10,
                ..FlowControlQuota::default()
            };
            let tenant = format!("held-{acknowledge}-{}", path.display());
            let open = |file: &std::path::Path| {
                SqliteMailbox::open_for_tenant(file, quota.clone(), tenant.clone()).unwrap()
            };
            let remover = open(&path);
            let neighbour = open(&directory.path().join("neighbour.sqlite"));
            remover.send("topic", "12345").unwrap();
            remover.send("topic", "12345").unwrap();
            // Whatever would wait for the write lock is refused at once.
            remover
                .conn
                .lock()
                .busy_timeout(std::time::Duration::ZERO)
                .unwrap();
            // Another connection takes the write lock as soon as the removal is committed.
            let holder = std::rc::Rc::new(Connection::open(&path).unwrap());
            let during = holder.clone();
            AFTER_REMOVAL.set(Some(Box::new(move || {
                during.execute_batch("BEGIN IMMEDIATE").unwrap();
            })));
            if acknowledge {
                let claimed = remover.claim(60.0).unwrap().unwrap();
                assert!(remover
                    .ack(claimed.message.seq, &claimed.lease_token)
                    .unwrap());
            } else {
                remover.pop().unwrap().unwrap();
            }
            assert!(!holder.is_autocommit(), "the lock is held");
            neighbour
                .send("topic", "12345")
                .expect("the removed bytes are free");
        }
    }

    #[test]
    fn a_change_whose_commit_fails_leaves_the_count_as_it_was() {
        let directory = tempfile::tempdir().unwrap();
        let mailbox = SqliteMailbox::open(
            directory.path().join("mailbox.sqlite"),
            FlowControlQuota::default(),
        )
        .unwrap();
        mailbox.send("topic", "12345").unwrap();
        // A deferred foreign key that is broken fails the commit, not the statement.
        mailbox
            .conn
            .lock()
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER REFERENCES parent DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER no_removal AFTER DELETE ON ish_mailbox_messages BEGIN INSERT INTO child VALUES (1); END;
                 CREATE TRIGGER no_send AFTER INSERT ON ish_mailbox_messages BEGIN INSERT INTO child VALUES (1); END;",
            )
            .unwrap();
        assert!(mailbox.pop().is_err());
        assert_eq!(mailbox.quota_lease.usage(), 5);
        assert!(mailbox.send("topic", "123").is_err());
        assert_eq!(mailbox.quota_lease.usage(), 5);
        assert_eq!(mailbox.current_bytes().unwrap(), 5);
    }

    #[test]
    fn removed_bytes_are_free_for_the_tenant_only_once_the_removal_is_committed() {
        for acknowledge in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let quota = FlowControlQuota {
                max_tenant_backlog_bytes: 10,
                ..FlowControlQuota::default()
            };
            let tenant = format!("uncommitted-{acknowledge}-{}", directory.path().display());
            let open = |file: &str| {
                let path = directory.path().join(file);
                SqliteMailbox::open_for_tenant(path, quota.clone(), tenant.clone()).unwrap()
            };
            let remover = open("remover.sqlite");
            let neighbour = std::rc::Rc::new(open("neighbour.sqlite"));
            remover.send("topic", "1234567890").unwrap();
            let during = neighbour.clone();
            BEFORE_COMMIT.set(Some(Box::new(move || {
                assert!(matches!(
                    during.send("topic", "12345"),
                    Err(BackpressureError::TenantBacklogExceeded { .. })
                ));
            })));
            if acknowledge {
                let claimed = remover.claim(60.0).unwrap().unwrap();
                assert!(remover
                    .ack(claimed.message.seq, &claimed.lease_token)
                    .unwrap());
            } else {
                remover.pop().unwrap().unwrap();
            }
            assert!(BEFORE_COMMIT.take().is_none(), "the hook ran");
            neighbour.send("topic", "12345").unwrap();
        }
    }

    #[test]
    fn a_send_through_another_handle_during_a_removal_stays_counted() {
        for acknowledge in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("mailbox.sqlite");
            let quota = FlowControlQuota {
                max_tenant_backlog_bytes: 10,
                ..FlowControlQuota::default()
            };
            let tenant = format!("removal-{acknowledge}-{}", path.display());
            let open = |file: &std::path::Path| {
                SqliteMailbox::open_for_tenant(file, quota.clone(), tenant.clone()).unwrap()
            };
            let remover = open(&path);
            let sender = open(&path);
            let neighbour = open(&directory.path().join("neighbour.sqlite"));
            remover.send("topic", "12345").unwrap();
            remover.send("topic", "12345").unwrap();
            AFTER_REMOVAL.set(Some(Box::new(move || {
                sender.send("topic", "123").unwrap();
            })));
            if acknowledge {
                let claimed = remover.claim(60.0).unwrap().unwrap();
                assert!(remover
                    .ack(claimed.message.seq, &claimed.lease_token)
                    .unwrap());
            } else {
                remover.pop().unwrap().unwrap();
            }
            assert_eq!(remover.current_bytes().unwrap(), 8);
            assert!(
                matches!(
                    neighbour.send("topic", "123"),
                    Err(BackpressureError::TenantBacklogExceeded { .. })
                ),
                "acknowledge {acknowledge}: the tenant's limit is 10 bytes and 8 are held"
            );
        }
    }

    #[test]
    fn sqlite_mailbox_capacity_is_serialized_across_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailbox.sqlite");
        let quota = FlowControlQuota {
            max_queue_messages: 1,
            max_queue_bytes: 8,
            max_message_bytes: 8,
            max_tenant_backlog_bytes: 8,
        };
        let first = SqliteMailbox::open(&path, quota.clone()).unwrap();
        let second = SqliteMailbox::open(&path, quota.clone()).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let a_barrier = barrier.clone();
        let a = std::thread::spawn(move || {
            a_barrier.wait();
            first.send("inbox", "a")
        });
        let b_barrier = barrier.clone();
        let b = std::thread::spawn(move || {
            b_barrier.wait();
            second.send("inbox", "b")
        });
        barrier.wait();
        let results = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(BackpressureError::QueueFull { .. })))
                .count(),
            1
        );
        let check = SqliteMailbox::open(&path, quota).unwrap();
        assert_eq!(check.len().unwrap(), 1);
        assert!(check.pop().unwrap().is_some());
        assert!(check.pop().unwrap().is_none());
    }

    #[test]
    fn repeated_drop_newest_events_coalesce_into_one_gap() {
        let mailbox = BoundedMailbox::new(
            FlowControlQuota {
                max_queue_messages: 1,
                max_queue_bytes: 8,
                max_message_bytes: 8,
                max_tenant_backlog_bytes: 8,
            },
            EventOverflowPolicy::DropNewest,
        );
        mailbox
            .send(MessageClass::BestEffortTelemetry, "metrics", "first")
            .unwrap();
        for _ in 0..10_000 {
            mailbox
                .send(MessageClass::BestEffortTelemetry, "metrics", "later")
                .unwrap();
        }

        let gaps = mailbox.drain_delivery_gaps();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].topic, "metrics");
        assert_eq!(gaps[0].first_missing_sequence, 2);
        assert_eq!(gaps[0].last_missing_sequence, 10_001);
        assert_eq!(gaps[0].gap_count, 10_000);
    }

    #[test]
    fn the_event_history_is_bounded_and_inboxes_stay_in_step() {
        let bus = EventBus::new();
        for message in ["a", "b", "c"] {
            bus.publish("inbox.worker", message).unwrap();
        }
        assert_eq!(bus.poll_inbox("worker", true).len(), 3);
        for _ in 0..MAX_EVENT_HISTORY {
            bus.publish_batch(&[("metrics", "m")]).unwrap();
        }
        assert_eq!(bus.history().len(), MAX_EVENT_HISTORY);
        bus.publish("inbox.worker", "d").unwrap();
        assert_eq!(bus.history().len(), MAX_EVENT_HISTORY);
        let unread = bus.poll_inbox("worker", true);
        assert_eq!(unread.len(), 1, "{unread:?}");
        assert_eq!(unread[0].payload, "d");
    }

    #[test]
    fn unread_inbox_messages_outlive_the_event_history() {
        let bus = EventBus::new();
        bus.publish("inbox.worker", "read").unwrap();
        assert_eq!(bus.poll_inbox("worker", true).len(), 1);
        bus.publish("inbox.worker", "first").unwrap();
        bus.publish("inbox.other", "theirs").unwrap();
        bus.publish("inbox.worker", "second").unwrap();
        for _ in 0..MAX_EVENT_HISTORY {
            bus.publish_batch(&[("metrics", "m")]).unwrap();
        }
        bus.publish("inbox.worker", "third").unwrap();
        assert_eq!(bus.history().len(), MAX_EVENT_HISTORY);
        let payloads = |events: Vec<ChannelEvent>| {
            events
                .into_iter()
                .map(|event| event.payload)
                .collect::<Vec<_>>()
        };
        let all = ["first", "second", "third"];
        assert_eq!(payloads(bus.poll_inbox("worker", false)), all);
        assert_eq!(payloads(bus.inbox_since("worker", 0.0)), all);
        assert_eq!(payloads(bus.poll_inbox("worker", true)), all);
        assert!(bus.poll_inbox("worker", true).is_empty());
        bus.publish("inbox.worker", "fourth").unwrap();
        assert_eq!(payloads(bus.poll_inbox("worker", true)), ["fourth"]);
        assert_eq!(payloads(bus.poll_inbox("other", true)), ["theirs"]);
        bus.clear_history();
        assert!(bus.poll_inbox("worker", false).is_empty());
    }

    #[test]
    fn a_full_inbox_refuses_the_sender_and_reading_frees_it() {
        let quota = FlowControlQuota::default();
        let bus = EventBus::new();
        let mut watcher = bus.subscribe("*");
        for n in 0..quota.max_queue_messages {
            bus.publish("inbox.worker", &n.to_string()).unwrap();
        }
        while watcher.try_recv() != Err(broadcast::error::TryRecvError::Empty) {}
        let refused = |result: Result<usize, BackpressureError>| {
            let error = result.unwrap_err().to_string();
            assert!(error.starts_with("Queue capacity reached"), "{error}");
        };
        refused(bus.publish("inbox.worker", "over"));
        // A batch is all or nothing, and what is refused reaches nobody.
        refused(bus.publish_batch(&[("inbox.other", "a"), ("news", "b"), ("inbox.worker", "c")]));
        assert!(bus.poll_inbox("other", false).is_empty());
        assert_eq!(bus.history().len(), quota.max_queue_messages);
        assert_eq!(
            watcher.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        );
        // Other topics and inboxes are not held up.
        bus.publish("news", "n").unwrap();
        bus.publish("inbox.other", "o").unwrap();
        // Looking at every message hands them over without reading them: room for more.
        assert_eq!(
            bus.poll_inbox("worker", false).len(),
            quota.max_queue_messages
        );
        bus.publish("inbox.worker", "after").unwrap();
        assert_eq!(
            bus.poll_inbox("worker", true).len(),
            quota.max_queue_messages + 1
        );
    }

    /// Publish 5,000 messages to `inbox.worker`, a hundred at a time, `take` them over after each
    /// hundred, and see that the bus keeps a bounded number of them.
    fn takes_five_thousand(bus: &EventBus, mut take: impl FnMut()) {
        let limit = FlowControlQuota::default().max_queue_messages;
        for n in 0..5_000 {
            bus.publish("inbox.worker", &n.to_string())
                .unwrap_or_else(|error| panic!("message {n}: {error}"));
            if n % 100 == 99 {
                take();
            }
        }
        // Past the history, only the limit's worth of them stays.
        for _ in 0..MAX_EVENT_HISTORY {
            bus.publish("metrics", "m").unwrap();
        }
        {
            let history = bus.history.read();
            assert_eq!(history.inboxes["worker"].unread.len(), limit);
            assert_eq!(history.beside_total.count, limit);
            assert_eq!(history.droppable.len(), limit);
            assert_eq!(history.waiting_total.count, 0);
        }
        // They are still unread, the newest ones.
        let kept = bus.poll_inbox("worker", true);
        assert_eq!(kept.len(), limit);
        assert_eq!(kept[0].payload, (5_000 - limit).to_string());
        assert_eq!(kept[limit - 1].payload, "4999");
        let history = bus.history.read();
        assert!(history.inboxes.is_empty() && history.droppable.is_empty());
        assert_eq!(history.beside_total.count + history.beside_total.bytes, 0);
    }

    #[test]
    fn a_subscriber_of_its_inbox_takes_its_messages() {
        let bus = EventBus::new();
        let mut inbox = bus.subscribe("inbox.worker");
        takes_five_thousand(&bus, || while inbox.try_recv().is_ok() {});
    }

    #[test]
    fn reading_an_inbox_since_a_time_takes_its_messages() {
        let bus = EventBus::new();
        takes_five_thousand(&bus, || {
            bus.inbox_since("worker", 0.0);
        });
    }

    #[test]
    fn reading_every_message_of_an_inbox_takes_its_messages() {
        let bus = EventBus::new();
        takes_five_thousand(&bus, || {
            bus.poll_inbox("worker", false);
        });
    }

    #[test]
    fn a_callback_for_an_inbox_takes_its_messages() {
        let bus = EventBus::new();
        bus.register_callback(
            "r".into(),
            "c".into(),
            "inbox.worker".into(),
            "handler".into(),
        )
        .unwrap();
        takes_five_thousand(&bus, || {
            assert_eq!(bus.plan_callbacks("inbox.worker").len(), 1);
        });
    }

    #[test]
    fn who_does_not_take_a_message_leaves_it_waiting() {
        let limit = FlowControlQuota::default().max_queue_messages;
        let bus = EventBus::new();
        // Observers: wider patterns, another inbox, callbacks for wider patterns.
        let mut observers = [
            bus.subscribe("*"),
            bus.subscribe("inbox.*"),
            bus.subscribe("inbox.work*"),
            bus.subscribe("inbox.other"),
        ];
        bus.register_callback("r".into(), "c".into(), "inbox.*".into(), "audit".into())
            .unwrap();
        // The recipient's own subscription, never read, and one that was closed.
        let _idle = bus.subscribe("inbox.worker");
        let (closed, id) = bus.subscribe_with_id("inbox.worker");
        bus.unsubscribe(id);
        drop(closed);
        for n in 0..limit {
            bus.publish("inbox.worker", &n.to_string()).unwrap();
            for observer in &mut observers {
                while observer.try_recv().is_ok() {}
            }
            bus.plan_callbacks("inbox.worker");
            bus.history();
        }
        assert!(bus.publish("inbox.worker", "over").is_err());
        assert_eq!(bus.history.read().waiting_total.count, limit);
    }

    /// What a slow subscription lost was never handed over.
    #[test]
    fn a_lagging_subscriber_takes_only_what_it_gets() {
        let limit = FlowControlQuota::default().max_queue_messages;
        let bus = EventBus::new().with_subscription_buffer(1);
        let mut inbox = bus.subscribe("inbox.worker");
        for n in 0..limit {
            bus.publish("inbox.worker", &n.to_string()).unwrap();
        }
        assert!(matches!(
            inbox.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        assert_eq!(inbox.try_recv().unwrap(), (limit - 1).to_string());
        assert_eq!(bus.history.read().waiting_total.count, limit - 1);
    }

    #[test]
    fn an_inbox_since_a_time_takes_only_what_it_returns() {
        let limit = FlowControlQuota::default().max_queue_messages;
        let bus = EventBus::new();
        bus.publish("inbox.worker", "older").unwrap();
        let cursor = bus.history()[0].timestamp;
        std::thread::sleep(std::time::Duration::from_millis(5));
        bus.publish("inbox.worker", "newer").unwrap();
        assert_eq!(bus.inbox_since("worker", cursor).len(), 1);
        assert_eq!(bus.history.read().waiting_total.count, 1);
        for _ in 1..limit {
            bus.publish("inbox.worker", "m").unwrap();
        }
        assert!(bus.publish("inbox.worker", "over").is_err());
    }

    /// A message still buffered when the history is cleared is not taken for a later one.
    #[test]
    fn a_message_buffered_over_a_clear_takes_no_other() {
        let bus = EventBus::new();
        let mut inbox = bus.subscribe("inbox.worker");
        bus.publish("inbox.worker", "cleared").unwrap();
        bus.clear_history();
        bus.publish("inbox.worker", "kept").unwrap();
        assert_eq!(inbox.try_recv().unwrap(), "cleared");
        assert_eq!(bus.history.read().waiting_total.count, 1);
    }

    /// Messages handed over never refuse a sender, over one inbox or the whole bus, and never
    /// push out one that is waiting.
    #[test]
    fn handed_messages_are_bounded_over_the_whole_bus() {
        let bus = EventBus::new();
        bus.publish("inbox.idle", "waiting").unwrap();
        for agent in 0..30 {
            let agent = format!("agent{agent}");
            for _ in 0..400 {
                bus.publish(&format!("inbox.{agent}"), "m").unwrap();
            }
            bus.poll_inbox(&agent, false);
        }
        for _ in 0..MAX_EVENT_HISTORY {
            bus.publish("metrics", "m").unwrap();
        }
        {
            let history = bus.history.read();
            assert_eq!(history.beside_total.count, MAX_EVENT_HISTORY);
            assert_eq!(history.droppable.len(), MAX_EVENT_HISTORY - 1);
            let kept: usize = history.inboxes.values().map(|i| i.unread.len()).sum();
            assert_eq!(kept, MAX_EVENT_HISTORY);
        }
        assert_eq!(bus.poll_inbox("idle", true).len(), 1);
        assert_eq!(bus.poll_inbox("agent29", true).len(), 400);
        assert!(bus.poll_inbox("agent0", true).is_empty());
    }

    #[test]
    fn handed_messages_are_bounded_in_bytes() {
        let quota = FlowControlQuota::default();
        let bus = EventBus::new();
        let large = "x".repeat(quota.max_queue_bytes / 4);
        // 100 MiB of them, more than the history holds, in two inboxes.
        for n in 0..40 {
            let agent = format!("agent{}", n % 2);
            bus.publish(&format!("inbox.{agent}"), &large).unwrap();
            bus.poll_inbox(&agent, false);
        }
        let history = bus.history.read();
        for inbox in history.inboxes.values() {
            assert!(inbox.beside.bytes <= quota.max_queue_bytes);
        }
        assert!(history.beside_total.bytes <= 2 * quota.max_queue_bytes);
    }

    #[test]
    fn unread_inboxes_are_bounded_in_bytes_and_over_the_whole_bus() {
        let quota = FlowControlQuota::default();
        let bus = EventBus::new();
        let large = "x".repeat(quota.max_queue_bytes);
        bus.publish("inbox.a", &large).unwrap();
        assert!(bus.publish("inbox.a", "y").is_err());
        for agent in ["b", "c", "d", "e", "f"] {
            bus.publish(&format!("inbox.{agent}"), &large).unwrap();
        }
        // Six inboxes of 10 MiB fit in the bus's 64 MiB; a seventh does not.
        assert!(bus.publish("inbox.g", &large).is_err());
        bus.clear_history();
        for n in 0..MAX_EVENT_HISTORY {
            bus.publish(&format!("inbox.agent{n}"), "m").unwrap();
        }
        assert!(bus.publish("inbox.one-more", "m").is_err());
        bus.publish("news", "n").unwrap();
        assert_eq!(bus.poll_inbox("agent0", true).len(), 1);
        bus.publish("inbox.one-more", "m").unwrap();
    }

    #[test]
    fn dropping_the_oldest_keeps_the_byte_limit() {
        let mailbox = BoundedMailbox::new(
            FlowControlQuota {
                max_queue_messages: 10,
                max_queue_bytes: 10,
                max_message_bytes: 64,
                max_tenant_backlog_bytes: 64,
            },
            EventOverflowPolicy::DropOldest,
        );
        let send = |payload| mailbox.send(MessageClass::BestEffortTelemetry, "metrics", payload);
        for payload in ["aaa", "bbb", "ccc"] {
            send(payload).unwrap();
        }
        send("dddddddd").unwrap();
        assert_eq!(mailbox.stats(), (1, 8));
        assert_eq!(mailbox.drain_delivery_gaps()[0].gap_count, 3);
        // One that does not fit at all is refused, and drops nothing.
        assert!(matches!(
            send("eeeeeeeeeee"),
            Err(BackpressureError::QueueFull { .. })
        ));
        assert_eq!(mailbox.stats(), (1, 8));
    }

    #[test]
    fn in_memory_mailbox_rejects_durable_class_without_accepting_or_consuming_sequence() {
        let mailbox =
            BoundedMailbox::new(FlowControlQuota::default(), EventOverflowPolicy::DropOldest);

        let error = mailbox
            .send(
                MessageClass::DurableMailboxMessages,
                "inbox.agent",
                "message",
            )
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("requires a persistent mailbox backend"));
        assert_eq!(mailbox.len(), 0);
        assert!(mailbox.pop().is_none());

        let sequence = mailbox
            .send(
                MessageClass::OrdinaryNotifications,
                "inbox.agent",
                "message",
            )
            .unwrap();
        assert_eq!(sequence, 1);
    }
}

#[derive(Clone)]
pub struct SubscriberEntry {
    pub id: SubscriberId,
    pub pattern: String,
    pub tx: broadcast::Sender<(u64, String)>,
}

#[derive(Default, Clone)]
pub struct RoutingSnapshot {
    pub grammar: TopicGrammar,
    pub subscribers: HashMap<SubscriberId, SubscriberEntry>,
    // Mapping of exact topic patterns for O(1) direct lookup
    pub exact_patterns: HashMap<String, Vec<SubscriberId>>,
    // Wildcard patterns evaluated during matching
    pub wildcard_patterns: Vec<(String, SubscriberId)>,
}

/// A host callback registration tracked by Rust so routing order and duplicate
/// suppression have one portable implementation. The callback itself remains
/// in the host SDK and is addressed by `callback_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventCallbackRegistration {
    pub registration_id: String,
    pub callback_id: String,
    pub pattern: String,
    pub handler_label: String,
}

impl RoutingSnapshot {
    pub fn new(grammar: TopicGrammar) -> Self {
        Self {
            grammar,
            subscribers: HashMap::new(),
            exact_patterns: HashMap::new(),
            wildcard_patterns: Vec::new(),
        }
    }

    /// Evaluates topic against snapshot and returns deduplicated subscriber senders
    /// Uses stack-allocated inline buffer for up to 8 subscribers (zero heap allocations).
    pub fn match_subscribers(&self, topic: &str) -> Vec<broadcast::Sender<(u64, String)>> {
        let mut matched_ids_inline = [0u64; 8];
        let mut inline_count = 0usize;
        let mut heap_ids: Option<HashSet<SubscriberId>> = None;

        // Helper to insert with deduplication
        let mut add_id = |id: SubscriberId| {
            if let Some(ref mut set) = heap_ids {
                set.insert(id);
            } else {
                for matched_id in matched_ids_inline.iter().take(inline_count) {
                    if *matched_id == id {
                        return; // already present
                    }
                }
                if inline_count < 8 {
                    matched_ids_inline[inline_count] = id;
                    inline_count += 1;
                } else {
                    // Spill to heap set if more than 8 distinct matching subscribers
                    let mut set = HashSet::with_capacity(16);
                    for matched_id in matched_ids_inline.iter().take(inline_count) {
                        set.insert(*matched_id);
                    }
                    set.insert(id);
                    heap_ids = Some(set);
                }
            }
        };

        // 1. Exact match lookup O(1)
        if let Some(list) = self.exact_patterns.get(topic) {
            for &id in list {
                add_id(id);
            }
        }

        // 2. Wildcard pattern matching
        match self.grammar {
            TopicGrammar::Fnmatch => {
                for (pat, id) in &self.wildcard_patterns {
                    if crate::permissions::fnmatch_simple(topic, pat) {
                        add_id(*id);
                    }
                }
            }
            TopicGrammar::Mqtt => {
                let topic_segs: Vec<&str> = topic.split('.').collect();
                for (pat, id) in &self.wildcard_patterns {
                    if mqtt_match(&topic_segs, pat) {
                        add_id(*id);
                    }
                }
            }
        }

        // Collect matching senders
        if let Some(set) = heap_ids {
            let mut senders = Vec::with_capacity(set.len());
            for id in set {
                if let Some(entry) = self.subscribers.get(&id) {
                    senders.push(entry.tx.clone());
                }
            }
            senders
        } else {
            let mut senders = Vec::with_capacity(inline_count);
            for id in matched_ids_inline.iter().take(inline_count) {
                if let Some(entry) = self.subscribers.get(id) {
                    senders.push(entry.tx.clone());
                }
            }
            senders
        }
    }
}

fn mqtt_match(topic_segs: &[&str], pattern: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('.').collect();
    let mut ti = 0usize;
    let mut pi = 0usize;

    while pi < pat_segs.len() {
        let p = pat_segs[pi];
        if p == "#" || p == "**" {
            return true;
        }
        if ti >= topic_segs.len() {
            return false;
        }
        if p == "+" || p == "*" || p == topic_segs[ti] {
            ti += 1;
            pi += 1;
        } else {
            return false;
        }
    }
    ti == topic_segs.len()
}

/// Match one topic using the same grammar as an EventBus instance.
pub fn topic_matches(topic: &str, pattern: &str, grammar: TopicGrammar) -> bool {
    match grammar {
        TopicGrammar::Fnmatch => crate::permissions::fnmatch_simple(topic, pattern),
        TopicGrammar::Mqtt => {
            let topic_segments: Vec<&str> = topic.split('.').collect();
            mqtt_match(&topic_segments, pattern)
        }
    }
}

/// The most events an [`EventBus`] keeps for [`EventBus::history`]; older ones go. A message in an
/// inbox that its agent has not read stays in the inbox all the same.
///
/// An unread message *waits* until the bus has handed it to its recipient: [`EventBus::poll_inbox`]
/// and [`EventBus::inbox_since`] hand over what they return, a [`Subscription`] whose pattern is the
/// inbox topic itself (`inbox.<agent>`) hands over each message that is taken out of it, and
/// [`EventBus::plan_callbacks`] for that topic hands over the inbox when a callback is registered
/// for exactly that topic. Wider patterns are observers and hand over nothing, as does
/// [`EventBus::history`].
///
/// Waiting messages are bounded when they are sent, so none is ever dropped: one inbox holds what a
/// mailbox holds by default ([`FlowControlQuota`]: 1,000 messages, 10 MiB), and all the inboxes of a
/// bus together hold no more than the history does. A publish over either limit is refused with
/// [`BackpressureError::QueueFull`]. A message that was handed over and not read stays unread; of
/// those too old for the history, the oldest are dropped when an inbox, or the bus, holds more than
/// these limits beside it.
pub const MAX_EVENT_HISTORY: usize = 10_000;
/// The most bytes of payloads it keeps; the newest event stays whatever its size.
const MAX_EVENT_HISTORY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct EventHistory {
    /// The newest events, each with its place in the order of publishing.
    events: VecDeque<(u64, Arc<ChannelEvent>)>,
    bytes: usize,
    /// The place of the next event. It goes on over [`EventBus::clear_history`], so a message still
    /// in a subscription's buffer is never taken for a later one.
    next_seq: u64,
    /// Each agent's unread messages.
    inboxes: HashMap<String, Inbox>,
    /// The waiting messages of all agents.
    waiting_total: Backlog,
    /// The unread messages of all agents that are too old for `events`.
    beside_total: Backlog,
    /// Those among them that were handed over, oldest first, with their agent.
    droppable: BTreeMap<u64, String>,
}

#[derive(Default)]
struct Inbox {
    /// Oldest first; the first `beside.count` are too old for the history.
    unread: VecDeque<Unread>,
    /// The messages not yet handed over.
    waiting: Backlog,
    beside: Backlog,
}

struct Unread {
    seq: u64,
    event: Arc<ChannelEvent>,
    handed: bool,
}

#[derive(Clone, Copy, Default)]
struct Backlog {
    count: usize,
    bytes: usize,
}

impl Backlog {
    fn of(event: &ChannelEvent) -> Self {
        Backlog {
            count: 1,
            bytes: event.payload.len(),
        }
    }

    fn over(&self, max_messages: usize, max_bytes: usize) -> bool {
        self.count > max_messages || self.bytes > max_bytes
    }

    /// Add `more`, unless that would pass either limit.
    fn add(
        &mut self,
        more: Backlog,
        max_messages: usize,
        max_bytes: usize,
    ) -> Result<(), BackpressureError> {
        let mut sum = *self;
        sum.grow(more);
        if sum.over(max_messages, max_bytes) {
            return Err(BackpressureError::QueueFull {
                count: self.count,
                bytes: self.bytes,
                max_messages,
                max_bytes,
            });
        }
        *self = sum;
        Ok(())
    }

    fn grow(&mut self, more: Backlog) {
        self.count += more.count;
        self.bytes += more.bytes;
    }

    fn shrink(&mut self, less: Backlog) {
        self.count -= less.count;
        self.bytes -= less.bytes;
    }
}

impl Inbox {
    /// Mark the message at `index` as handed over.
    fn hand(
        &mut self,
        index: usize,
        agent: &str,
        waiting_total: &mut Backlog,
        droppable: &mut BTreeMap<u64, String>,
    ) {
        let beside = index < self.beside.count;
        let message = &mut self.unread[index];
        if message.handed {
            return;
        }
        message.handed = true;
        let size = Backlog::of(&message.event);
        self.waiting.shrink(size);
        waiting_total.shrink(size);
        if beside {
            droppable.insert(message.seq, agent.to_string());
        }
    }

    /// Drop the message at `index`, one that is beside the history.
    fn drop_beside(&mut self, index: usize, total: &mut Backlog) {
        if let Some(gone) = self.unread.remove(index) {
            let size = Backlog::of(&gone.event);
            self.beside.shrink(size);
            total.shrink(size);
        }
    }
}

impl EventHistory {
    /// Keep `events`, unless an inbox among them, or the bus, has no room for more waiting
    /// messages: then none is kept. Returns the place of the first.
    fn keep(&mut self, events: &[ChannelEvent]) -> Result<u64, BackpressureError> {
        self.count_waiting(events)?;
        let first = self.next_seq;
        for event in events {
            let seq = self.next_seq;
            self.next_seq += 1;
            let event = Arc::new(event.clone());
            if let Some(agent) = event.topic.strip_prefix("inbox.") {
                let inbox = self.inboxes.entry(agent.to_string()).or_default();
                inbox.unread.push_back(Unread {
                    seq,
                    event: event.clone(),
                    handed: false,
                });
            }
            self.bytes += event.payload.len();
            self.events.push_back((seq, event));
        }
        while self.events.len() > MAX_EVENT_HISTORY
            || (self.events.len() > 1 && self.bytes > MAX_EVENT_HISTORY_BYTES)
        {
            let Some((seq, gone)) = self.events.pop_front() else {
                break;
            };
            self.bytes -= gone.payload.len();
            if let Some(agent) = gone.topic.strip_prefix("inbox.") {
                self.move_beside(agent, seq);
            }
        }
        Ok(first)
    }

    /// Count the inbox messages among `events` as waiting: all of them, or none if any inbox or
    /// the bus has no room.
    fn count_waiting(&mut self, events: &[ChannelEvent]) -> Result<(), BackpressureError> {
        let mut sent: HashMap<&str, Backlog> = HashMap::new();
        let mut all = Backlog::default();
        for event in events {
            if let Some(agent) = event.topic.strip_prefix("inbox.") {
                sent.entry(agent).or_default().grow(Backlog::of(event));
                all.grow(Backlog::of(event));
            }
        }
        if all.count == 0 {
            return Ok(());
        }
        let quota = FlowControlQuota::default();
        let mut total = self.waiting_total;
        total.add(all, MAX_EVENT_HISTORY, MAX_EVENT_HISTORY_BYTES)?;
        let mut inboxes = Vec::with_capacity(sent.len());
        for (agent, more) in sent {
            let mut waiting = self
                .inboxes
                .get(agent)
                .map(|inbox| inbox.waiting)
                .unwrap_or_default();
            waiting.add(more, quota.max_queue_messages, quota.max_queue_bytes)?;
            inboxes.push((agent.to_string(), waiting));
        }
        for (agent, waiting) in inboxes {
            self.inboxes.entry(agent).or_default().waiting = waiting;
        }
        self.waiting_total = total;
        Ok(())
    }

    /// The message of `agent` at `seq` left the history: if it is unread, the inbox keeps it, and
    /// the oldest handed over go while the inbox or the bus holds too much beside the history.
    fn move_beside(&mut self, agent: &str, seq: u64) {
        let Some(inbox) = self.inboxes.get_mut(agent) else {
            return;
        };
        let Some(message) = inbox.unread.get(inbox.beside.count) else {
            return;
        };
        if message.seq != seq {
            return;
        }
        let size = Backlog::of(&message.event);
        if message.handed {
            self.droppable.insert(seq, agent.to_string());
        }
        inbox.beside.grow(size);
        self.beside_total.grow(size);

        let quota = FlowControlQuota::default();
        while inbox
            .beside
            .over(quota.max_queue_messages, quota.max_queue_bytes)
        {
            let Some(index) = inbox
                .unread
                .iter()
                .take(inbox.beside.count)
                .position(|message| message.handed)
            else {
                break;
            };
            self.droppable.remove(&inbox.unread[index].seq);
            inbox.drop_beside(index, &mut self.beside_total);
        }
        if inbox.unread.is_empty() {
            self.inboxes.remove(agent);
        }
        while self
            .beside_total
            .over(MAX_EVENT_HISTORY, MAX_EVENT_HISTORY_BYTES)
        {
            let Some((seq, agent)) = self.droppable.pop_first() else {
                break;
            };
            let Some(inbox) = self.inboxes.get_mut(&agent) else {
                continue;
            };
            if let Ok(index) = inbox
                .unread
                .binary_search_by_key(&seq, |message| message.seq)
            {
                inbox.drop_beside(index, &mut self.beside_total);
            }
            if inbox.unread.is_empty() {
                self.inboxes.remove(&agent);
            }
        }
    }

    /// Hand the message of `agent` at `seq` to its recipient, if it is still unread.
    fn hand_one(&mut self, agent: &str, seq: u64) {
        if let Some(inbox) = self.inboxes.get_mut(agent) {
            if let Ok(index) = inbox
                .unread
                .binary_search_by_key(&seq, |message| message.seq)
            {
                inbox.hand(index, agent, &mut self.waiting_total, &mut self.droppable);
            }
        }
    }

    /// Hand `agent` its unread messages that `wanted` takes.
    fn hand(&mut self, agent: &str, wanted: impl Fn(&ChannelEvent) -> bool) {
        if let Some(inbox) = self.inboxes.get_mut(agent) {
            for index in 0..inbox.unread.len() {
                if wanted(&inbox.unread[index].event) {
                    inbox.hand(index, agent, &mut self.waiting_total, &mut self.droppable);
                }
            }
        }
    }

    /// Take every unread message of `agent` out of its inbox: it is read.
    fn read(&mut self, agent: &str) -> Vec<ChannelEvent> {
        let Some(inbox) = self.inboxes.remove(agent) else {
            return Vec::new();
        };
        self.waiting_total.shrink(inbox.waiting);
        self.beside_total.shrink(inbox.beside);
        for message in inbox.unread.iter().take(inbox.beside.count) {
            self.droppable.remove(&message.seq);
        }
        inbox
            .unread
            .iter()
            .map(|message| ChannelEvent::clone(&message.event))
            .collect()
    }

    /// An agent's inbox, oldest first: the unread messages kept beside the history, then those in it.
    fn inbox<'a>(&'a self, agent: &str) -> impl Iterator<Item = &'a ChannelEvent> {
        let topic = format!("inbox.{agent}");
        self.inboxes
            .get(agent)
            .into_iter()
            .flat_map(|inbox| inbox.unread.iter().take(inbox.beside.count))
            .map(|message| &*message.event)
            .chain(
                self.events
                    .iter()
                    .map(|(_, event)| &**event)
                    .filter(move |event| event.topic == topic),
            )
    }
}

/// What a subscriber reads the payloads of its topics from. A message taken out of a subscription
/// whose pattern is an inbox topic (`inbox.<agent>`) is handed to that agent.
pub struct Subscription {
    receiver: broadcast::Receiver<(u64, String)>,
    /// The agent whose inbox topic the pattern names, if it is one.
    agent: Option<String>,
    history: Arc<RwLock<EventHistory>>,
}

impl Subscription {
    pub async fn recv(&mut self) -> Result<String, broadcast::error::RecvError> {
        let message = self.receiver.recv().await?;
        Ok(self.take(message))
    }

    pub fn try_recv(&mut self) -> Result<String, broadcast::error::TryRecvError> {
        let message = self.receiver.try_recv()?;
        Ok(self.take(message))
    }

    fn take(&self, (seq, payload): (u64, String)) -> String {
        if let Some(agent) = &self.agent {
            self.history.write().hand_one(agent, seq);
        }
        payload
    }
}

/// Messages a subscription buffers before a slow reader lags, when none is requested.
pub const DEFAULT_EVENT_SUBSCRIPTION_BUFFER: usize = 1024;

pub struct EventBus {
    grammar: TopicGrammar,
    /// Messages each subscription buffers before a slow reader lags.
    subscription_buffer: usize,
    snapshot: Arc<RwLock<Arc<RoutingSnapshot>>>,
    next_id: AtomicU64,
    next_event_id: AtomicU64,
    history: Arc<RwLock<EventHistory>>,
    callback_registrations: RwLock<Vec<EventCallbackRegistration>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self::with_grammar(TopicGrammar::Fnmatch)
    }

    pub fn with_grammar(grammar: TopicGrammar) -> Self {
        Self {
            grammar,
            subscription_buffer: DEFAULT_EVENT_SUBSCRIPTION_BUFFER,
            snapshot: Arc::new(RwLock::new(Arc::new(RoutingSnapshot::new(grammar)))),
            next_id: AtomicU64::new(1),
            next_event_id: AtomicU64::new(1),
            history: Arc::new(RwLock::new(EventHistory::default())),
            callback_registrations: RwLock::new(Vec::new()),
        }
    }

    pub fn grammar(&self) -> TopicGrammar {
        self.grammar
    }

    /// A bus whose subscriptions each buffer `buffer` messages (at least 1).
    pub fn with_subscription_buffer(mut self, buffer: usize) -> Self {
        self.subscription_buffer = buffer.max(1);
        self
    }

    /// Messages each subscription buffers before a slow reader lags.
    pub fn subscription_buffer(&self) -> usize {
        self.subscription_buffer
    }

    /// Register callback routing metadata. Callback invocation stays in the
    /// host, while Rust owns pattern matching, registration order, and
    /// callback-ID de-duplication.
    pub fn register_callback(
        &self,
        registration_id: String,
        callback_id: String,
        pattern: String,
        handler_label: String,
    ) -> Result<(), String> {
        if registration_id.trim().is_empty() {
            return Err("callback registration id must not be blank".into());
        }
        if callback_id.trim().is_empty() {
            return Err("callback id must not be blank".into());
        }
        let mut registrations = self.callback_registrations.write();
        if registrations
            .iter()
            .any(|entry| entry.registration_id == registration_id)
        {
            return Err("callback registration id already exists".into());
        }
        registrations.push(EventCallbackRegistration {
            registration_id,
            callback_id,
            pattern,
            handler_label,
        });
        Ok(())
    }

    /// Unregister one callback-pattern pair without changing the order of the
    /// remaining registrations.
    pub fn unregister_callback(&self, registration_id: &str) -> bool {
        let mut registrations = self.callback_registrations.write();
        let before = registrations.len();
        registrations.retain(|entry| entry.registration_id != registration_id);
        registrations.len() != before
    }

    /// Return matching host callbacks in registration order, de-duplicated by
    /// callback identity rather than by pattern registration.
    ///
    /// A callback registered for exactly an inbox topic is its recipient: planning a delivery on
    /// that topic hands the inbox's messages over.
    pub fn plan_callbacks(&self, topic: &str) -> Vec<(String, String)> {
        let registrations = self.callback_registrations.read();
        if let Some(agent) = topic.strip_prefix("inbox.") {
            if registrations.iter().any(|entry| entry.pattern == topic) {
                self.history.write().hand(agent, |_| true);
            }
        }
        let mut seen = HashSet::new();
        registrations
            .iter()
            .filter(|entry| topic_matches(topic, &entry.pattern, self.grammar))
            .filter(|entry| seen.insert(entry.callback_id.as_str()))
            .map(|entry| (entry.callback_id.clone(), entry.handler_label.clone()))
            .collect()
    }

    pub fn subscribe(&self, pattern: &str) -> Subscription {
        let (rx, _id) = self.subscribe_with_id(pattern);
        rx
    }

    pub fn subscribe_with_id(&self, pattern: &str) -> (Subscription, SubscriberId) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = broadcast::channel(self.subscription_buffer);

        let entry = SubscriberEntry {
            id,
            pattern: pattern.to_string(),
            tx,
        };

        let mut lock = self.snapshot.write();
        let mut new_snap = (**lock).clone();

        new_snap.subscribers.insert(id, entry);
        let is_wildcard = pattern.contains('*')
            || pattern.contains('?')
            || pattern.contains('+')
            || pattern.contains('#');
        if is_wildcard {
            new_snap.wildcard_patterns.push((pattern.to_string(), id));
        } else {
            new_snap
                .exact_patterns
                .entry(pattern.to_string())
                .or_default()
                .push(id);
        }

        *lock = Arc::new(new_snap);
        let subscription = Subscription {
            receiver: rx,
            agent: pattern.strip_prefix("inbox.").map(str::to_owned),
            history: self.history.clone(),
        };
        (subscription, id)
    }

    pub fn unsubscribe(&self, id: SubscriberId) -> bool {
        let mut lock = self.snapshot.write();
        if !lock.subscribers.contains_key(&id) {
            return false;
        }

        let mut new_snap = (**lock).clone();
        if new_snap.subscribers.remove(&id).is_some() {
            new_snap
                .wildcard_patterns
                .retain(|(_, sub_id)| *sub_id != id);
            for list in new_snap.exact_patterns.values_mut() {
                list.retain(|sub_id| *sub_id != id);
            }
            new_snap.exact_patterns.retain(|_, list| !list.is_empty());
            *lock = Arc::new(new_snap);
            true
        } else {
            false
        }
    }

    pub fn publish(&self, topic: &str, payload: &str) -> Result<usize, BackpressureError> {
        Ok(self.publish_event(topic, DEFAULT_EVENT_SOURCE, payload)?.1)
    }

    /// Publish one event. A message to an inbox that has no room is refused: it is not kept, and
    /// no subscriber gets it.
    pub fn publish_event(
        &self,
        topic: &str,
        source: &str,
        payload: &str,
    ) -> Result<(ChannelEvent, usize), BackpressureError> {
        let snap = {
            let lock = self.snapshot.read();
            Arc::clone(&*lock)
        };

        let event = ChannelEvent {
            event_id: format!("evt_{}", self.next_event_id.fetch_add(1, Ordering::Relaxed)),
            topic: topic.to_string(),
            source: source.to_string(),
            payload: payload.to_string(),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
        };
        let seq = self.history.write().keep(std::slice::from_ref(&event))?;
        let delivered = snap
            .match_subscribers(topic)
            .into_iter()
            .filter(|tx| tx.send((seq, payload.to_string())).is_ok())
            .count();
        Ok((event, delivered))
    }

    pub fn history(&self) -> Vec<ChannelEvent> {
        let history = self.history.read();
        history
            .events
            .iter()
            .map(|(_, event)| ChannelEvent::clone(event))
            .collect()
    }

    pub fn clear_history(&self) {
        let mut history = self.history.write();
        *history = EventHistory {
            next_seq: history.next_seq,
            ..EventHistory::default()
        };
    }

    /// The messages of an agent's inbox published after `since_timestamp`. They stay unread, and
    /// are handed to the agent.
    pub fn inbox_since(&self, agent: &str, since_timestamp: f64) -> Vec<ChannelEvent> {
        let mut history = self.history.write();
        history.hand(agent, |event| event.timestamp > since_timestamp);
        history
            .inbox(agent)
            .filter(|event| event.timestamp > since_timestamp)
            .cloned()
            .collect()
    }

    /// An agent's inbox. With `unread_only` the unread messages, which are read by this; without,
    /// every message kept, which leaves them unread and hands them to the agent.
    pub fn poll_inbox(&self, agent: &str, unread_only: bool) -> Vec<ChannelEvent> {
        let mut history = self.history.write();
        if unread_only {
            return history.read(agent);
        }
        history.hand(agent, |_| true);
        history.inbox(agent).cloned().collect()
    }

    /// High-throughput batched publish API
    pub fn publish_batch(&self, events: &[(&str, &str)]) -> Result<usize, BackpressureError> {
        Ok(self
            .publish_batch_with_source(events, DEFAULT_EVENT_SOURCE)?
            .1)
    }

    /// Publish all of `events`, or none: when an inbox among them has no room, the whole batch is
    /// refused.
    pub fn publish_batch_with_source(
        &self,
        events: &[(&str, &str)],
        source: &str,
    ) -> Result<(Vec<ChannelEvent>, usize), BackpressureError> {
        let snap = {
            let lock = self.snapshot.read();
            Arc::clone(&*lock)
        };

        let logged_events: Vec<_> = events
            .iter()
            .map(|&(topic, payload)| ChannelEvent {
                event_id: format!("evt_{}", self.next_event_id.fetch_add(1, Ordering::Relaxed)),
                topic: topic.to_string(),
                source: source.to_string(),
                payload: payload.to_string(),
                timestamp: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0),
            })
            .collect();
        let first = self.history.write().keep(&logged_events)?;
        let mut total_delivered = 0;
        for (seq, &(topic, payload)) in (first..).zip(events) {
            for tx in snap.match_subscribers(topic) {
                if tx.send((seq, payload.to_string())).is_ok() {
                    total_delivered += 1;
                }
            }
        }
        Ok((logged_events, total_delivered))
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}
