//! The agent HTTP server, socket included: `ish_ffi_http_server_open` and the `http_server.*`
//! operations.
//!
//! Rust binds and listens, accepts connections, reads and parses each request (head timeout,
//! body limit, chunked bodies, malformed input), admits it before any body byte is read, routes
//! it, calls the host handlers, frames the response or event stream (with its keepalive comments),
//! keeps HTTP/1.1 connections alive between plain responses, detects a client that left, bounds
//! every handler with the request's deadline and hard timeout, and delivers the approval webhook.
//! Every SDK's `AgentHttpServer` is a handle over this: it registers its handlers and calls
//! `http_server.start`, `http_server.address` and `http_server.stop`.
//!
//! The request path is [`super::server_host`]'s; this module is the transport around it. Each
//! request gets an id (`request_id`, added to every handler's arguments) and a cancellation token.
//! The token fires when the client leaves, when the hard handler timeout is spent and when the
//! server stops; a handler call it fires is abandoned at once (the host is told with
//! `__ish_cancel`) and the request is answered by Rust. A `run`, `approval_lookup` or
//! `approval_resume` call also gets a child token that Rust's default handler deadline cancels:
//! Rust's timers are the only clocks, so a failure is judged a deadline or a timeout by the
//! timer that fired, never by comparing a host clock with Rust's.

use super::host_ops::HostCall;
use super::server_host::{self, RESPONSE_SINK};
use crate::http_head::{
    asks_head, HeadScanner, LineScanner, Refusal, RequestHead, CLOSED_INSIDE_HEAD,
    MALFORMED_REQUEST_LINE, MAX_CHUNK_LINE_BYTES, MAX_HEAD_BYTES,
};
use dashmap::DashMap;
use ish_data_plane::protocols::{http_chunk_size, http_field_line, ChunkSizeError};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::collections::{HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Handler names a host may register (`handlers` of the open request). `run` is required.
pub(crate) const HANDLERS: &[&str] = &[
    "run",
    "stream",
    "events",
    "approval_lookup",
    "approval_resume",
    "on_approval_required",
];
/// Reserved handler the synchronous form calls with `{request_id}` when Rust abandons that
/// request's running handler (the completion form gets the generic `__ish_cancel` notice).
pub(crate) const CANCEL_HANDLER: &str = "__ish_cancel";
/// Reserved notice (id 0) of the completion form, sent once after the server stopped and every
/// handler call returned.
pub(crate) const CLOSED_NOTICE: &str = "__ish_http_server_closed";
/// How many stopped servers `http_server.stop` remembers.
const MAX_STOPPED: usize = 4096;
/// The most bytes handed to one socket write (see [`write_within`]).
const WRITE_PIECE: usize = 2048;
/// How often the accept loop and the per-request watcher look at their stop conditions.
const POLL: Duration = Duration::from_millis(10);
/// Default time `http_server.stop` lets open requests finish.
const DEFAULT_STOP_TIMEOUT_MS: u64 = 5_000;
/// Upper bound for `http_server.stop`'s `timeout_ms`.
const MAX_STOP_TIMEOUT_MS: u64 = 600_000;

/// The host's handlers. Every thread that may call into the host holds an `Arc` of it; the close
/// callback (or notice) runs when the last one is dropped after the server stopped, so the host
/// never releases a handler Rust can still call.
pub(crate) struct Callbacks {
    host: Arc<dyn HostCall + Send>,
    /// The synchronous form: a call blocks a Rust thread inside the host; abandoning it means
    /// calling `__ish_cancel` and no longer waiting. The completion form abandons by itself.
    sync_form: bool,
    on_close: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The thread ([`Self::thread`]) the system refuses to start.
    #[cfg(test)]
    refused_thread: Mutex<Option<&'static str>>,
}

impl Drop for Callbacks {
    fn drop(&mut self) {
        if let Some(close) = self.on_close.get_mut().take() {
            close();
        }
    }
}

impl Callbacks {
    pub(crate) fn new(
        host: Arc<dyn HostCall + Send>,
        sync_form: bool,
        on_close: Box<dyn FnOnce() + Send>,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            sync_form,
            on_close: Mutex::new(Some(on_close)),
            #[cfg(test)]
            refused_thread: Mutex::new(None),
        })
    }

    /// The builder every thread of a server is started with: its `spawn` fails, where
    /// `std::thread::spawn` panics, when the system has no thread left.
    fn thread(&self, purpose: &'static str) -> std::io::Result<std::thread::Builder> {
        #[cfg(test)]
        if *self.refused_thread.lock() == Some(purpose)
            || super::test_pause::thread_refused(&format!("ish-http-{purpose}"))
        {
            return Err(std::io::Error::other("refused"));
        }
        Ok(std::thread::Builder::new().name(format!("ish-http-{purpose}")))
    }

    /// Drop the close callback without running it (a failed open retains nothing).
    pub(crate) fn forget_close(callbacks: &Arc<Self>) {
        drop(callbacks.on_close.lock().take());
    }

    /// Call `name`, abandoning the call when `token` fires.
    fn call(
        self: &Arc<Self>,
        name: &str,
        args: &Value,
        token: &CancellationToken,
    ) -> Result<Value, String> {
        if token.is_cancelled() {
            return Err(server_host::CANCELLED.into());
        }
        if !self.sync_form {
            return self.host.call_cancelable(name, args, token);
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let callbacks = Arc::clone(self);
        let (owned_name, owned_args) = (name.to_owned(), args.clone());
        self.thread("handler")
            .and_then(|thread| {
                thread.spawn(move || {
                    let result = callbacks.host.call(&owned_name, &owned_args);
                    let _ = sender.send(result);
                    super::host_threads::leave();
                })
            })
            .map_err(|error| no_thread("handler", error))?;
        loop {
            match receiver.recv_timeout(POLL) {
                Ok(result) => return result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if token.is_cancelled() => {
                    let notice = json!({"request_id": args.get("request_id").cloned()});
                    let _ = self.host.call(CANCEL_HANDLER, &notice);
                    return Err(server_host::CANCELLED.into());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!("host handler '{name}' ended without a result"))
                }
            }
        }
    }

    /// [`Self::call`] for a stream producer's open (`stream` / `events`). The request never
    /// waits longer than for any other call: when `token` fires (the client left, or the hard
    /// handler timeout) the open is abandoned and the request returns at once. The open itself
    /// runs on a thread Rust owns, which outlives the request: if the abandoned open later returns
    /// OK, the host did create a producer, and that thread sends its one `stream_close` (under
    /// `shutdown`, as the request's own close would). A call that was never dispatched (`token`
    /// already fired) or that failed created nothing and closes nothing.
    fn call_open(
        self: &Arc<Self>,
        name: &str,
        args: &Value,
        token: &CancellationToken,
        shutdown: &CancellationToken,
    ) -> Result<Value, String> {
        if token.is_cancelled() {
            return Err(server_host::CANCELLED.into());
        }
        #[derive(Default)]
        struct Handoff {
            /// The request stopped waiting: the owner of a late result is the background thread.
            abandoned: bool,
            /// The result was sent to the request.
            delivered: bool,
        }
        let handoff = Arc::new(Mutex::new(Handoff::default()));
        let (sender, receiver) = std::sync::mpsc::channel();
        let callbacks = Arc::clone(self);
        let (owned_name, owned_args) = (name.to_owned(), args.clone());
        let (owned_handoff, owned_token, owned_shutdown) =
            (Arc::clone(&handoff), token.clone(), shutdown.clone());
        let open = move || {
            let result = if callbacks.sync_form {
                callbacks.host.call(&owned_name, &owned_args)
            } else {
                // The host is told when the token fires; this thread still waits for its answer.
                callbacks
                    .host
                    .call_cancelable_awaited(&owned_name, &owned_args, &owned_token)
            };
            let mut state = owned_handoff.lock();
            if state.abandoned {
                drop(state);
                if result.is_ok() {
                    let close = json!({"request_id": owned_args.get("request_id").cloned()});
                    let _ = callbacks.call(server_host::STREAM_CLOSE, &close, &owned_shutdown);
                }
            } else {
                state.delivered = true;
                let _ = sender.send(result);
                drop(state);
            }
            super::host_threads::leave();
        };
        self.thread("handler")
            .and_then(|thread| thread.spawn(open))
            .map_err(|error| no_thread("handler", error))?;
        loop {
            match receiver.recv_timeout(POLL) {
                Ok(result) => return result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if token.is_cancelled() => {
                    {
                        let mut state = handoff.lock();
                        if !state.delivered {
                            state.abandoned = true;
                        }
                    }
                    if let Ok(result) = receiver.try_recv() {
                        return result;
                    }
                    if self.sync_form {
                        let notice = json!({"request_id": args.get("request_id").cloned()});
                        let _ = self.host.call(CANCEL_HANDLER, &notice);
                    }
                    return Err(server_host::CANCELLED.into());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!("host handler '{name}' ended without a result"))
                }
            }
        }
    }
}

fn no_thread(purpose: &str, error: std::io::Error) -> String {
    format!("failed to start ish-http-{purpose} thread: {error}")
}

/// Write all of `bytes` within `limit`, however slowly the client reads: the rule of the session
/// server's `write_timed`. An event stream writes each frame this way, so it is bounded per frame.
///
/// The bytes go out in small pieces, each with the time that is left: the timeout of one large
/// write starts again on macOS whenever the client takes some of it.
fn write_within(mut socket: &TcpStream, bytes: &[u8], limit: Duration) -> std::io::Result<()> {
    let deadline = Instant::now() + limit;
    let mut rest = bytes;
    while !rest.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        socket.set_write_timeout(Some(left))?;
        match socket.write(&rest[..rest.len().min(WRITE_PIECE)]) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(written) => rest = &rest[written..],
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// The interim response that asks a client whether it is still there: HTTP/1.1 clients pass over it.
const INTERIM_PROBE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
/// What every response of this server starts with. HTTP/1.0 has no interim responses: its client
/// is asked with the next byte of the response itself.
const STATUS_START: &[u8] = b"HTTP/1.1 ";
/// When the first probe after a client's end of input is written; the waits then double up to the
/// keepalive interval.
const FIRST_PROBE: Duration = Duration::from_millis(100);

/// What a request has written to its client. One lock for the response sink and the watcher, so
/// that a probe never lands inside a frame.
#[derive(Default)]
struct Wire {
    /// Set with the stream head: the bytes that fit into the body of that stream and say nothing.
    stream_probe: Option<&'static [u8]>,
    /// How much of [`STATUS_START`] probes have sent already.
    status_sent: usize,
}

impl Wire {
    /// The next probe of a client that ended its input (empty: nothing can be written anymore).
    fn next_probe(&mut self, http11: bool) -> &'static [u8] {
        match self.stream_probe {
            Some(probe) => probe,
            None if http11 => INTERIM_PROBE,
            None => {
                let sent = self.status_sent;
                self.status_sent = (sent + 1).min(STATUS_START.len());
                &STATUS_START[sent..self.status_sent]
            }
        }
    }

    /// What is left to send of a response head, or of a whole response.
    fn rest_of<'a>(&self, response: &'a [u8]) -> &'a [u8] {
        &response[self.status_sent.min(response.len())..]
    }

    /// The stream head was written: a comment line in an event stream, and in NDJSON a space,
    /// which the next record's JSON allows before it.
    fn stream_started(&mut self, head: &Value) {
        let events = head["headers"]["Content-Type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("text/event-stream"));
        let chunked = head["wire"]
            .as_str()
            .is_some_and(|wire| wire.contains("\r\nTransfer-Encoding: chunked\r\n"));
        self.stream_probe = Some(match (events, chunked) {
            (true, _) => b": keepalive\n\n",
            (false, true) => b"1\r\n \r\n",
            (false, false) => b" ",
        });
        self.status_sent = 0;
    }
}

/// Sets its flag when dropped, on a panic too.
struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A connection's slot under the cap (its entry in `State::sockets`), given back when dropped, on
/// a panic too.
struct ConnectionSlot {
    server: Arc<Server>,
    id: u64,
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let mut state = self.server.state.lock();
        state.sockets.retain(|(open, _)| *open != self.id);
    }
}

/// One open server (`ish_ffi_http_server_open`).
struct Server {
    callbacks: Arc<Callbacks>,
    /// The request options of `server_host` (bind settings, token, flags), with `wire` set.
    options: Map<String, Value>,
    registered: Vec<String>,
    request_timeout: Duration,
    handler_timeout: Option<Duration>,
    /// The longest wait between two probes of a client that ended its input.
    keepalive: Duration,
    state: Mutex<State>,
    /// Cancelled by `http_server.stop`: every request token is a child of it.
    shutdown: CancellationToken,
    /// The handles the server's options name, open while the server is.
    _pins: super::handles::Pins,
    /// Connections served at once (the cap `serve_http` uses); one more is answered 503.
    max_connections: AtomicUsize,
    /// Open event streams (`/stream`, `/events`), at most `stream_share` of the cap.
    streams: AtomicUsize,
    /// 503 refusals in progress, at most `session_http::MAX_REFUSALS`.
    refusals: Arc<AtomicUsize>,
}

/// A held refusal slot, given back when dropped.
struct RefusalSlot(Arc<AtomicUsize>);

impl RefusalSlot {
    fn take(refusals: &Arc<AtomicUsize>) -> Option<Self> {
        let mut open = refusals.load(Ordering::SeqCst);
        while open < crate::session_http::MAX_REFUSALS {
            match refusals.compare_exchange(open, open + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Some(Self(Arc::clone(refusals))),
                Err(now) => open = now,
            }
        }
        None
    }
}

impl Drop for RefusalSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A held event-stream slot, given back when dropped.
struct StreamSlot<'a>(&'a AtomicUsize);

impl Drop for StreamSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct State {
    started: bool,
    address: Option<SocketAddr>,
    accept: Option<JoinHandle<()>>,
    connections: Vec<super::host_threads::HostThread<()>>,
    /// The threads answering 503 over the cap, joined by `http_server.stop`.
    refusals: Vec<super::host_threads::HostThread<()>>,
    /// The open sockets, shut down by `http_server.stop` so that no read waits any longer.
    sockets: Vec<(u64, TcpStream)>,
}

fn servers() -> &'static DashMap<String, Arc<Server>> {
    static SERVERS: OnceLock<DashMap<String, Arc<Server>>> = OnceLock::new();
    SERVERS.get_or_init(DashMap::new)
}

/// The handles of the servers `http_server.stop` released last, at most [`MAX_STOPPED`], so that
/// stopping one twice is answered the same way. An older one is an unknown handle.
#[derive(Default)]
struct Stopped {
    handles: HashSet<String>,
    /// The same handles, the oldest first.
    order: VecDeque<String>,
}

impl Stopped {
    fn contains(&self, handle: &str) -> bool {
        self.handles.contains(handle)
    }

    fn remember(&mut self, handle: String) {
        if !self.handles.insert(handle.clone()) {
            return;
        }
        self.order.push_back(handle);
        if self.order.len() > MAX_STOPPED {
            if let Some(oldest) = self.order.pop_front() {
                self.handles.remove(&oldest);
            }
        }
    }
}

fn stopped() -> &'static Mutex<Stopped> {
    static STOPPED: OnceLock<Mutex<Stopped>> = OnceLock::new();
    STOPPED.get_or_init(Mutex::default)
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Validate the open request and register a server (not yet listening). The response is the
/// handle and the resolved settings; on an error nothing is retained.
pub(crate) fn open(options: &Value, callbacks: Arc<Callbacks>) -> Result<Value, String> {
    let Value::Object(fields) = options else {
        return Err(super::invalid_argument(
            "options_json must be a JSON object",
        ));
    };
    // The request is {handlers, options?}: the SDK fills handlers from its adapter, the caller's
    // options (http_server_options) are a separate object, so no SDK option type carries handlers.
    if let Some(field) = fields
        .keys()
        .find(|field| !matches!(field.as_str(), "handlers" | "options"))
    {
        return Err(super::invalid_argument(format!(
            "{field} is not a field of the http server open request (handlers, options)"
        )));
    }
    let mut fields = match fields.get("options") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(options)) => options.clone(),
        Some(_) => return Err(super::invalid_argument("options must be a JSON object")),
    };
    let registered = match options.get("handlers") {
        None | Some(Value::Null) => Vec::new(),
        // `stream_next` and `stream_close` are the pull and close calls of an opened producer: a host that serves
        // `stream` or `events` serves them too, so its handler table names them and nothing is registered for them.
        Some(Value::Array(names)) => names
            .iter()
            .filter(|name| !matches!(name.as_str(), Some("stream_next" | "stream_close")))
            .map(|name| match name {
                Value::String(name) if HANDLERS.contains(&name.as_str()) => Ok(name.clone()),
                other => Err(super::invalid_argument(format!(
                    "handlers must name host handlers among {}; got {other}",
                    HANDLERS.join(", ")
                ))),
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => {
            return Err(super::invalid_argument(
                "handlers must be an array of handler names",
            ))
        }
    };
    let mut seen = std::collections::HashSet::new();
    if let Some(name) = registered.iter().find(|name| !seen.insert(name.as_str())) {
        return Err(super::host_dispatch::duplicate_name(name));
    }
    if !registered.iter().any(|name| name == "run") {
        return Err(super::invalid_argument(
            "the agent HTTP server needs the run handler",
        ));
    }
    if fields.contains_key("wire") || fields.contains_key("handlers") {
        return Err(super::invalid_argument(
            "wire and handlers are not options of the agent HTTP server",
        ));
    }
    fields.insert("wire".into(), json!(true));
    let resolved = server_host::resolve_options(&Value::Object(fields.clone()))
        .map_err(super::invalid_argument)?;
    let request_timeout = Duration::from_secs_f64(
        resolved["request_timeout_seconds"]
            .as_f64()
            .unwrap_or(server_host::DEFAULT_REQUEST_TIMEOUT_SECONDS),
    );
    let handler_timeout = resolved["handler_timeout_ms"]
        .as_u64()
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis);
    let keepalive = Duration::from_secs_f64(
        resolved["keepalive_seconds"]
            .as_f64()
            .unwrap_or(server_host::DEFAULT_KEEPALIVE_SECONDS),
    );
    let max_connections = match fields.get("max_connections") {
        None | Some(Value::Null) => crate::session_http::DEFAULT_MAX_CONNECTIONS,
        Some(value) => server_host::max_connections(value)?,
    };
    let handle = super::next_handle("http_server");
    let server = Arc::new(Server {
        callbacks,
        options: fields,
        registered,
        request_timeout,
        handler_timeout,
        keepalive,
        state: Mutex::new(State::default()),
        shutdown: CancellationToken::new(),
        _pins: super::handles::Pins::of(options),
        max_connections: AtomicUsize::new(max_connections),
        streams: AtomicUsize::new(0),
        refusals: Arc::new(AtomicUsize::new(0)),
    });
    servers().insert(handle.clone(), server);
    let mut data = resolved;
    data["handle"] = json!(handle);
    Ok(data)
}

pub(super) fn dispatch(op: &str, args: &Value) -> Option<Result<Value, String>> {
    Some(match op {
        "http_server.start" => start(args),
        "http_server.address" => address(args),
        "http_server.stop" => stop(args),
        _ => return None,
    })
}

/// `handle.close` of an agent HTTP server handle: stop it (the default stop timeout). None for a
/// handle of another kind.
pub(super) fn close(handle: &str) -> Option<bool> {
    if !servers().contains_key(handle) {
        return None;
    }
    Some(stop(&json!({ "handle": handle })).is_ok())
}

fn handle_of(args: &Value, op: &str) -> Result<String, String> {
    args.get("handle")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| super::invalid_argument(format!("{op} requires handle")))
}

fn lookup(handle: &str) -> Result<Arc<Server>, String> {
    if stopped().lock().contains(handle) {
        return Err(super::coded_error(
            "invalid_state",
            "the agent HTTP server was stopped",
        ));
    }
    servers()
        .get(handle)
        .map(|entry| Arc::clone(entry.value()))
        .ok_or_else(|| super::invalid_argument(format!("unknown agent HTTP server '{handle}'")))
}

fn address_json(address: Option<SocketAddr>) -> Value {
    match address {
        Some(address) => json!({
            "listening": true,
            "host": address.ip().to_string(),
            "port": address.port(),
            "url": format!("http://{address}"),
        }),
        None => json!({"listening": false, "host": null, "port": null, "url": null}),
    }
}

fn start(args: &Value) -> Result<Value, String> {
    let handle = handle_of(args, "http_server.start")?;
    start_server(&lookup(&handle)?)
}

fn start_server(server: &Arc<Server>) -> Result<Value, String> {
    let mut state = server.state.lock();
    // `stop` cancels the token before it takes this lock: a server it has reached must not start,
    // as its accept loop would end at once.
    if server.shutdown.is_cancelled() {
        return Err(super::coded_error(
            "invalid_state",
            "the agent HTTP server was stopped",
        ));
    }
    if state.started {
        return Err(super::coded_error(
            "invalid_state",
            "the agent HTTP server has already started",
        ));
    }
    let resolved = server_host::resolve_options(&Value::Object(server.options.clone()))?;
    check_webhook(&server.options, &resolved)?;
    let host = resolved["host"].as_str().unwrap_or_default().to_owned();
    let port = resolved["port"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .unwrap_or_default();
    let addresses: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|error| {
            super::coded_error(
                "bind_failed",
                format!("cannot resolve {host}:{port}: {error}"),
            )
        })?
        .collect();
    let listener = TcpListener::bind(&addresses[..]).map_err(|error| {
        super::coded_error("bind_failed", format!("cannot bind {host}:{port}: {error}"))
    })?;
    let address = listener
        .local_addr()
        .map_err(|error| super::coded_error("bind_failed", error))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| super::coded_error("bind_failed", error))?;
    let accepting = Arc::clone(server);
    let accept = server
        .callbacks
        .thread("accept")
        .and_then(|thread| thread.spawn(move || accept_loop(&accepting, &listener)))
        .map_err(|error| no_thread("accept", error))?;
    state.started = true;
    state.address = Some(address);
    state.accept = Some(accept);
    Ok(address_json(Some(address)))
}

/// The approval webhook is checked once, as the server starts: a URL no webhook could go to is
/// refused here, not when a run pauses.
fn check_webhook(options: &Map<String, Value>, resolved: &Value) -> Result<(), String> {
    let mut webhook = super::webhook::PermissionWebhook::default();
    for key in [
        "webhook_url",
        "webhook_timeout_seconds",
        "webhook_max_redirects",
        "public_base_url",
    ] {
        if let Some(value) = resolved.get(key).filter(|value| !value.is_null()) {
            webhook.set(key, value)?;
        }
    }
    if let Some(value) = options.get("allow_private_webhooks") {
        if !value.is_null() {
            webhook.set("allow_private_webhooks", value)?;
        }
    }
    webhook.notice()?;
    Ok(())
}

fn address(args: &Value) -> Result<Value, String> {
    let handle = handle_of(args, "http_server.address")?;
    let server = lookup(&handle)?;
    let address = server.state.lock().address;
    Ok(address_json(address))
}

fn stop(args: &Value) -> Result<Value, String> {
    let handle = handle_of(args, "http_server.stop")?;
    let timeout_ms = match args.get("timeout_ms") {
        None | Some(Value::Null) => DEFAULT_STOP_TIMEOUT_MS,
        Some(value) => value
            .as_u64()
            .filter(|ms| *ms <= MAX_STOP_TIMEOUT_MS)
            .ok_or_else(|| {
                super::invalid_argument(format!(
                    "http_server.stop timeout_ms must be an integer between 0 and {MAX_STOP_TIMEOUT_MS}"
                ))
            })?,
    };
    let server = {
        let mut stopped = stopped().lock();
        if stopped.contains(&handle) {
            return Ok(json!({"stopped": true, "drained": true}));
        }
        let Some((_, server)) = servers().remove(&handle) else {
            return Err(super::invalid_argument(format!(
                "unknown agent HTTP server '{handle}'"
            )));
        };
        stopped.remember(handle);
        server
    };
    Ok(json!({"stopped": true, "drained": shut(&server, timeout_ms)}))
}

/// Takes the running server `handle` out of the table; the result stops it.
pub(super) fn detach(handle: &str) -> Option<Box<dyn FnOnce() + Send>> {
    let server = {
        let mut stopped = stopped().lock();
        let (_, server) = servers().remove(handle)?;
        stopped.remember(handle.to_owned());
        server
    };
    Some(Box::new(move || {
        shut(&server, DEFAULT_STOP_TIMEOUT_MS);
    }))
}

/// Stops a server already out of the table: whether its connections ended within `timeout_ms`.
fn shut(server: &Server, timeout_ms: u64) -> bool {
    server.shutdown.cancel();
    let (accept, connections) = {
        let mut state = server.state.lock();
        for (_, socket) in state.sockets.drain(..) {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let mut connections = std::mem::take(&mut state.connections);
        // a refusal ends its lingering close once the server stops
        connections.append(&mut state.refusals);
        (state.accept.take(), connections)
    };
    if let Some(accept) = accept {
        let _ = accept.join();
    }
    // Connections accepted while the accept loop was ending.
    let late = {
        let mut state = server.state.lock();
        for (_, socket) in state.sockets.drain(..) {
            let _ = socket.shutdown(Shutdown::Both);
        }
        std::mem::take(&mut state.connections)
    };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut drained = true;
    for connection in connections.into_iter().chain(late) {
        while !connection.is_finished() && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        if connection.is_finished() {
            let _ = connection.join();
        } else {
            drained = false;
        }
    }
    drained
}

/// The 503 of a connection no thread could be started for.
const NO_CONNECTION_THREAD: &str = "the server could not start a thread for the connection";

/// Start the thread of a connection (a served one or a refusal), which gets `socket`. When no
/// thread can start, the socket is handed back: the accept loop answers it ([`refuse_here`]) and
/// goes on instead of panicking.
fn spawn_connection_thread(
    server: &Server,
    purpose: &'static str,
    socket: TcpStream,
    body: impl FnOnce(TcpStream) + Send + 'static,
) -> Result<super::host_threads::HostThread<()>, TcpStream> {
    let handed = Arc::new(Mutex::new(Some(socket)));
    let taken = Arc::clone(&handed);
    server
        .callbacks
        .thread(purpose)
        .and_then(|thread| {
            super::host_threads::spawn(thread, move || {
                if let Some(socket) = taken.lock().take() {
                    body(socket);
                }
            })
        })
        .map_err(|_| handed.lock().take().expect("the thread never started"))
}

/// Answer `socket` 503 on the accept thread and close it (a lingering close, so the answer is not
/// lost to a reset): what a connection gets when no thread can be started for it. Bounded by the
/// write timeout and the linger time; called with no lock held.
fn refuse_here(server: &Server, socket: &TcpStream) {
    let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
    if let Ok(response) = server_host::guard_response(503, NO_CONNECTION_THREAD) {
        if (&mut &*socket)
            .write_all(&plain_bytes(&response, false))
            .is_ok()
        {
            crate::session_http::linger_close_blocking(socket, &|| server.shutdown.is_cancelled());
        }
    }
}

fn accept_loop(server: &Arc<Server>, listener: &TcpListener) {
    while !server.shutdown.is_cancelled() {
        match listener.accept() {
            Ok((socket, _)) => {
                if socket.set_nonblocking(false).is_err() {
                    continue;
                }
                let _ = socket.set_nodelay(true);
                let id = next_id();
                let mut state = server.state.lock();
                state.connections.retain(|thread| !thread.is_finished());
                state.refusals.retain(|thread| !thread.is_finished());
                if state.sockets.len() >= server.max_connections.load(Ordering::SeqCst) {
                    // over the cap: a short 503 and a lingering close on their own thread; with
                    // every refusal slot taken, the socket is closed at once
                    let Some(slot) = RefusalSlot::take(&server.refusals) else {
                        drop(socket);
                        continue;
                    };
                    let stop = server.shutdown.clone();
                    let spawned =
                        spawn_connection_thread(server, "refusal", socket, move |socket| {
                            let _slot = slot;
                            if let Ok(response) = server_host::busy_response(
                                crate::session_http::TOO_MANY_CONNECTIONS,
                            ) {
                                let bytes = plain_bytes(&response, false);
                                if write_within(&socket, &bytes, Duration::from_secs(2)).is_ok() {
                                    crate::session_http::linger_close_blocking(&socket, &|| {
                                        stop.is_cancelled()
                                    });
                                }
                            }
                        });
                    match spawned {
                        Ok(refusal) => state.refusals.push(refusal),
                        Err(socket) => {
                            drop(state);
                            refuse_here(server, &socket);
                        }
                    }
                    continue;
                }
                // the copy counts the connection against the cap and lets `stop` shut it down:
                // without one the connection is not served
                let Ok(clone) = socket.try_clone() else {
                    drop(socket);
                    continue;
                };
                state.sockets.push((id, clone));
                let connection = Arc::clone(server);
                match spawn_connection_thread(server, "connection", socket, move |socket| {
                    let slot = ConnectionSlot {
                        server: Arc::clone(&connection),
                        id,
                    };
                    connection.serve(socket, slot);
                }) {
                    Ok(thread) => state.connections.push(thread),
                    Err(socket) => {
                        state.sockets.retain(|(open, _)| *open != id);
                        drop(state);
                        refuse_here(server, &socket);
                    }
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => std::thread::sleep(POLL),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => std::thread::sleep(POLL),
        }
    }
}

/// The message of a refused head, in this server's words.
fn refusal_message((status, reason): &Refusal) -> String {
    match *status {
        400 if reason == MALFORMED_REQUEST_LINE => "Malformed HTTP request".to_string(),
        400 => format!("Malformed HTTP request: {reason}"),
        _ => reason.clone(),
    }
}

/// What reading a request head produced.
enum HeadRead {
    /// The head, and the deadline by which the rest of the request must arrive.
    Head(RequestHead, Instant),
    /// The connection ended or stayed silent before any byte of a request arrived.
    Idle,
    /// Part of a head arrived but not all of it in time.
    TimedOut,
    Refused(Refusal),
}

/// Bytes read from a socket that belong to the next request part.
struct Reader {
    socket: TcpStream,
    buffer: Vec<u8>,
}

enum Fill {
    Data,
    Eof,
    TimedOut,
}

impl Reader {
    /// Read more bytes before `deadline`.
    fn fill(&mut self, deadline: Instant) -> Fill {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Fill::TimedOut;
        }
        let _ = self.socket.set_read_timeout(Some(remaining));
        let mut chunk = [0u8; 16 * 1024];
        match self.socket.read(&mut chunk) {
            Ok(0) => Fill::Eof,
            Ok(read) => {
                self.buffer.extend_from_slice(&chunk[..read]);
                Fill::Data
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Fill::TimedOut
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => Fill::Data,
            Err(_) => Fill::Eof,
        }
    }

    fn take(&mut self, count: usize) -> Vec<u8> {
        let rest = self.buffer.split_off(count);
        std::mem::replace(&mut self.buffer, rest)
    }

    /// Read a request head. A connection may stay silent for `timeout` before a request starts;
    /// from its first byte the whole request must arrive within `timeout`.
    fn read_head(&mut self, timeout: Duration) -> HeadRead {
        let mut deadline = Instant::now() + timeout;
        let mut scanner = HeadScanner::default();
        let mut begun = false;
        loop {
            match scanner.scan(&self.buffer) {
                Ok(Some(end)) => {
                    // a refused head stays in the buffer
                    return match RequestHead::parse(&self.buffer[..end]) {
                        Ok(head) => {
                            self.take(end);
                            HeadRead::Head(head, deadline)
                        }
                        Err(refusal) => HeadRead::Refused(refusal),
                    };
                }
                Ok(None) => {}
                Err(refusal) => return HeadRead::Refused(refusal),
            }
            if scanner.begun() && !begun {
                begun = true;
                deadline = Instant::now() + timeout;
            }
            match self.fill(deadline) {
                Fill::Data => {}
                Fill::Eof | Fill::TimedOut if !begun => return HeadRead::Idle,
                Fill::Eof => return HeadRead::Refused((400, CLOSED_INSIDE_HEAD.to_string())),
                Fill::TimedOut => return HeadRead::TimedOut,
            }
        }
    }

    /// Read exactly `length` body bytes.
    fn read_exact_body(&mut self, length: usize, deadline: Instant) -> Result<Vec<u8>, BodyFact> {
        while self.buffer.len() < length {
            match self.fill(deadline) {
                Fill::Data => {}
                Fill::Eof => return Err(BodyFact::Closed),
                Fill::TimedOut => return Err(BodyFact::TimedOut),
            }
        }
        Ok(self.take(length))
    }

    /// Read one CRLF-terminated line (without the line ending); a LF or CR on its own is invalid,
    /// and so is a line over `limit` bytes.
    fn read_line(&mut self, deadline: Instant, limit: usize) -> Result<Vec<u8>, BodyFact> {
        let mut scanner = LineScanner::default();
        loop {
            match scanner.scan(&self.buffer, limit) {
                Ok(Some(length)) => {
                    let mut line = self.take(length + 2);
                    line.truncate(length);
                    return Ok(line);
                }
                Ok(None) => {}
                Err(_) => return Err(BodyFact::Invalid),
            }
            match self.fill(deadline) {
                Fill::Data => {}
                Fill::Eof => return Err(BodyFact::Closed),
                Fill::TimedOut => return Err(BodyFact::TimedOut),
            }
        }
    }

    /// Decode a chunked body (RFC 9112 7.1); more than `max` decoded bytes is `TooLarge`.
    fn read_chunked_body(&mut self, max: usize, deadline: Instant) -> Result<Vec<u8>, BodyFact> {
        let mut body = Vec::new();
        loop {
            // the session server reads chunk sizes with the same function
            let size = match http_chunk_size(&self.read_line(deadline, MAX_CHUNK_LINE_BYTES)?) {
                Ok(size) => usize::try_from(size).unwrap_or(usize::MAX),
                Err(ChunkSizeError::Malformed) => return Err(BodyFact::Invalid),
                Err(ChunkSizeError::TooLarge) => return Err(BodyFact::TooLarge),
            };
            if size == 0 {
                // Trailer fields until the empty line; each is a header line, then discarded.
                loop {
                    let line = self.read_line(deadline, MAX_HEAD_BYTES)?;
                    if line.is_empty() {
                        return Ok(body);
                    }
                    std::str::from_utf8(&line)
                        .ok()
                        .and_then(|line| http_field_line(line).ok())
                        .ok_or(BodyFact::Invalid)?;
                }
            }
            if body.len().saturating_add(size) > max {
                return Err(BodyFact::TooLarge);
            }
            body.extend(self.read_exact_body(size, deadline)?);
            if self.read_exact_body(2, deadline)? != b"\r\n" {
                return Err(BodyFact::Invalid);
            }
        }
    }
}

/// Why a body could not be read.
enum BodyFact {
    /// The client stopped sending before the end of the body.
    Closed,
    TimedOut,
    TooLarge,
    /// Malformed chunked framing.
    Invalid,
}

impl BodyFact {
    /// The `transport_error` Rust answers it with.
    fn transport_error(&self) -> Value {
        let malformed = |message: &str| json!({"outcome": "bad_request", "message": message});
        match self {
            Self::Closed => malformed("connection closed inside a request body"),
            Self::TimedOut => json!({"kind": "body_read_timeout"}),
            Self::TooLarge => json!({"kind": "body_exceeded_limit"}),
            Self::Invalid => malformed("Invalid chunked request body"),
        }
    }
}

/// The host handlers of one request: every call carries the request id and is abandoned when the
/// request token fires; the response sink writes to the socket.
struct RequestHost<'a> {
    callbacks: &'a Arc<Callbacks>,
    request_id: String,
    token: &'a CancellationToken,
    socket: &'a TcpStream,
    /// How long one write to the client may take.
    write_timeout: Duration,
    /// Set once a sink write failed: the client left.
    gone: &'a AtomicBool,
    /// Set by the watcher just before the hard handler timeout cancels `token`.
    timed_out: &'a AtomicBool,
    /// Bounds `stream_close`, which runs even after the request token fired: cancelled only by
    /// `http_server.stop`.
    shutdown: &'a CancellationToken,
    /// Shared with the watcher, which probes a client that ended its input.
    wire: &'a Mutex<Wire>,
}

impl HostCall for RequestHost<'_> {
    fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
        if name == RESPONSE_SINK {
            let text = args.get("wire").and_then(Value::as_str).unwrap_or("");
            let head = args["kind"] == json!("head");
            let mut wire = self.wire.lock();
            let bytes = match head {
                true => wire.rest_of(text.as_bytes()),
                false => text.as_bytes(),
            };
            return match write_within(self.socket, bytes, self.write_timeout) {
                Ok(()) => {
                    if head {
                        wire.stream_started(args);
                    }
                    Ok(Value::Null)
                }
                Err(error) => {
                    self.gone.store(true, Ordering::SeqCst);
                    self.token.cancel();
                    Err(format!("the client left: {error}"))
                }
            };
        }
        let mut args = args.clone();
        args["request_id"] = json!(self.request_id);
        if name == server_host::STREAM_CLOSE {
            // The producer is released whatever ended the stream, the client leaving included.
            return self.callbacks.call(name, &args, self.shutdown);
        }
        if matches!(name, "stream" | "events") {
            // The host may open a producer even as the client leaves or the hard timeout fires:
            // the request does not wait for it, but the producer is still released.
            return self
                .callbacks
                .call_open(name, &args, self.token, self.shutdown);
        }
        self.callbacks.call(name, &args, self.token)
    }

    /// The call under a token of its own, a child of the request's: Rust's deadline timer cancels
    /// it (the host is told with `__ish_cancel`) and the call fails with `deadline_error`. The
    /// timer is the only clock: a host arms none.
    fn call_with_deadline(
        &self,
        name: &str,
        args: &Value,
        deadline: Duration,
        deadline_error: &str,
    ) -> Result<Value, String> {
        let mut args = args.clone();
        args["request_id"] = json!(self.request_id);
        let call_token = self.token.child_token();
        let fired = AtomicBool::new(false);
        let (finished, finish) = std::sync::mpsc::channel::<()>();
        let result = std::thread::scope(|scope| {
            let (fired, call_token) = (&fired, &call_token);
            let timer = move || {
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    finish.recv_timeout(deadline)
                {
                    fired.store(true, Ordering::SeqCst);
                    call_token.cancel();
                }
            };
            self.callbacks
                .thread("deadline")
                .and_then(|thread| thread.spawn_scoped(scope, timer))
                .map_err(|error| no_thread("deadline", error))?;
            let result = self.callbacks.call(name, &args, call_token);
            drop(finished);
            result
        });
        match result {
            Err(_) if fired.load(Ordering::SeqCst) && !self.token.is_cancelled() => {
                Err(deadline_error.to_owned())
            }
            other => other,
        }
    }

    fn handler_timed_out(&self) -> bool {
        self.timed_out.load(Ordering::SeqCst)
    }
}

/// One plain response as bytes; `keep_alive` selects the Connection header.
fn plain_bytes(response: &Value, keep_alive: bool) -> Vec<u8> {
    plain_bytes_for(response, keep_alive, false)
}

/// [`plain_bytes`]; `head_request` (the request was `HEAD`) sends the head only, with the length
/// the body would have (RFC 9110 9.3.2), so a kept-alive connection stays in step.
fn plain_bytes_for(response: &Value, keep_alive: bool, head_request: bool) -> Vec<u8> {
    let body = response["body"].as_str().unwrap_or("");
    let mut text = format!(
        "HTTP/1.1 {} {}\r\n",
        response["status"],
        response["reason_phrase"].as_str().unwrap_or("")
    );
    if let Some(headers) = response["headers"].as_object() {
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("connection") {
                text.push_str(&format!("{name}: {}\r\n", value.as_str().unwrap_or("")));
            }
        }
    }
    text.push_str(&format!(
        "Connection: {}\r\nContent-Length: {}\r\n\r\n{}",
        if keep_alive { "keep-alive" } else { "close" },
        body.len(),
        if head_request { "" } else { body }
    ));
    text.into_bytes()
}

impl Server {
    fn request_args(&self, head: &RequestHead) -> Value {
        let (method, target) = (&head.method, &head.target);
        let headers: Vec<Value> = head
            .headers
            .iter()
            .map(|(name, value)| json!([name, value]))
            .collect();
        let mut options = self.options.clone();
        // The bound address, so the approval webhook names the real port.
        if let Some(address) = self.state.lock().address {
            options.insert("port".into(), json!(address.port()));
        }
        let mut registered: Vec<Value> = self.registered.iter().map(|name| json!(name)).collect();
        registered.push(json!(RESPONSE_SINK));
        json!({
            "method": method,
            "target": target,
            "http_version": if head.http11 { "HTTP/1.1" } else { "HTTP/1.0" },
            "headers": headers,
            "options": options,
            "registered_handlers": registered,
        })
    }

    /// Write a whole response, or one frame of a stream, within the request timeout.
    fn write(&self, socket: &TcpStream, bytes: &[u8]) -> std::io::Result<()> {
        write_within(socket, bytes, self.request_timeout)
    }

    /// Serve requests on one connection until it closes.
    fn serve(&self, socket: TcpStream, slot: ConnectionSlot) {
        let Ok(reader_socket) = socket.try_clone() else {
            return;
        };
        let mut reader = Reader {
            socket: reader_socket,
            buffer: Vec::new(),
        };
        while !self.shutdown.is_cancelled() {
            let (head, deadline) = match reader.read_head(self.request_timeout) {
                HeadRead::Head(head, deadline) => (head, deadline),
                HeadRead::Idle => break,
                HeadRead::TimedOut => {
                    self.answer(&socket, "timeout", json!({}), asks_head(&reader.buffer));
                    break;
                }
                HeadRead::Refused(refusal) => {
                    let message = refusal_message(&refusal);
                    if let Ok(response) = server_host::guard_response(refusal.0, &message) {
                        self.refuse(&socket, &response, asks_head(&reader.buffer));
                    }
                    break;
                }
            };
            if !self.serve_request(&socket, &mut reader, &head, deadline) {
                break;
            }
        }
        // first the slot, then the close: a client that saw the close finds the slot free
        drop(slot);
        let _ = socket.shutdown(Shutdown::Both);
    }

    /// One of the [`crate::session_http::stream_share`] slots of open event streams.
    fn take_stream_slot(&self) -> Option<StreamSlot<'_>> {
        let share = crate::session_http::stream_share(self.max_connections.load(Ordering::SeqCst));
        let mut open = self.streams.load(Ordering::SeqCst);
        while open < share {
            match self
                .streams
                .compare_exchange(open, open + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Some(StreamSlot(&self.streams)),
                Err(now) => open = now,
            }
        }
        None
    }

    /// Write a response plan outcome and close.
    fn answer(&self, socket: &TcpStream, outcome: &str, args: Value, head_request: bool) {
        self.answer_after(socket, outcome, args, head_request, &Wire::default());
    }

    /// [`Self::answer`] to a client that `wire` may have been probed.
    fn answer_after(
        &self,
        socket: &TcpStream,
        outcome: &str,
        args: Value,
        head_request: bool,
        wire: &Wire,
    ) {
        if let Ok(plan) = crate::http_server::response_plan(outcome, &args) {
            let response = json!({
                "status": plan["status"],
                "reason_phrase": plan["reason_phrase"],
                "headers": {"Content-Type": plan["content_type"]},
                "body": plan["body"],
            });
            let bytes = plain_bytes_for(&response, false, head_request);
            if self.write(socket, wire.rest_of(&bytes)).is_ok() {
                self.linger_close(socket);
            }
        }
    }

    /// Write a refusal and close with [`Self::linger_close`].
    fn refuse(&self, socket: &TcpStream, response: &Value, head_request: bool) {
        let bytes = plain_bytes_for(response, false, head_request);
        if self.write(socket, &bytes).is_ok() {
            self.linger_close(socket);
        }
    }

    /// Close after a refusal: stop sending, then read and discard what the client still sends
    /// (its unread request) until it closes, for at most `session_http::LINGER_TIME` and `LINGER_BYTES`, or
    /// until the server stops. Closing a socket with unread input resets the connection (always
    /// on Windows, and on Linux with data still arriving), and the client then loses the reply.
    fn linger_close(&self, socket: &TcpStream) {
        crate::session_http::linger_close_blocking(socket, &|| self.shutdown.is_cancelled());
    }

    /// Serve one request whose head was read. True when the connection stays open.
    fn serve_request(
        &self,
        socket: &TcpStream,
        reader: &mut Reader,
        head: &RequestHead,
        deadline: Instant,
    ) -> bool {
        let head_request = head.method == "HEAD";
        let mut args = self.request_args(head);
        let admission = match server_host::admit_request(&args) {
            Ok(admission) => admission,
            Err(message) => {
                self.answer(
                    socket,
                    "server_error",
                    json!({"error": message}),
                    head_request,
                );
                return false;
            }
        };
        if admission["admitted"] != json!(true) {
            // refused from the head alone (401, 403, 404, 413, 415, ...): the body is unread
            self.refuse(socket, &admission["response"], head_request);
            return false;
        }
        // an event stream takes a stream slot before it starts, so short requests keep room
        let _stream_slot = match server_host::opens_stream(&head.method, &head.target) {
            false => None,
            true => match self.take_stream_slot() {
                Some(slot) => Some(slot),
                None => {
                    if let Ok(response) =
                        server_host::busy_response(crate::session_http::TOO_MANY_STREAMS)
                    {
                        self.refuse(socket, &response, head_request);
                    }
                    return false;
                }
            },
        };
        let max = admission["max_body_bytes"]
            .as_u64()
            .and_then(|max| usize::try_from(max).ok())
            .unwrap_or(usize::MAX);
        // the framing admission decided from every header: never derived again here
        let framing = &admission["body"];
        let chunked = framing["framing"] == json!("chunked");
        let declared = framing["length"]
            .as_u64()
            .and_then(|length| usize::try_from(length).ok())
            .unwrap_or(0);
        // admission refused any expectation but 100-continue (417)
        if (chunked || declared > 0)
            && !head.values("expect").is_empty()
            && self
                .write(socket, b"HTTP/1.1 100 Continue\r\n\r\n")
                .is_err()
        {
            return false;
        }
        let body = if chunked {
            reader.read_chunked_body(max, deadline)
        } else {
            reader.read_exact_body(declared, deadline)
        };
        let mut reusable = !head.wants_close();
        match body {
            Ok(body) => {
                use base64::Engine as _;
                args["body_base64"] = json!(base64::engine::general_purpose::STANDARD.encode(body));
            }
            Err(fact) => {
                args["transport_error"] = fact.transport_error();
                reusable = false;
            }
        }
        let request_id = next_id().to_string();
        let token = self.shutdown.child_token();
        let gone = AtomicBool::new(false);
        let timed_out = AtomicBool::new(false);
        let wire = Mutex::new(Wire::default());
        let host = RequestHost {
            callbacks: &self.callbacks,
            request_id,
            token: &token,
            socket,
            write_timeout: self.request_timeout,
            gone: &gone,
            timed_out: &timed_out,
            shutdown: &self.shutdown,
            wire: &wire,
        };
        let done = AtomicBool::new(false);
        let (outcome, pipelined) = std::thread::scope(|scope| {
            let watcher = match self.callbacks.thread("watcher").and_then(|thread| {
                thread.spawn_scoped(scope, || {
                    self.watch(socket, head.http11, &wire, &token, &done, &timed_out)
                })
            }) {
                Ok(watcher) => watcher,
                Err(error) => return (Err(no_thread("watcher", error)), Vec::new()),
            };
            // set on a panic too: the scope waits for the watcher
            let finished = SetOnDrop(&done);
            let outcome = server_host::handle_request_with(&args, &host, &server_host::notify);
            drop(finished);
            (outcome, watcher.join().unwrap_or_default())
        });
        // the bytes of a next request the watcher read are the next request's first bytes
        reader.buffer.extend_from_slice(&pipelined);
        // The watcher changed the socket's read timeout; the next read sets its own.
        let wire = wire.into_inner();
        let response = match outcome {
            Ok(result) => result["response"].clone(),
            Err(message) => {
                self.answer_after(
                    socket,
                    "server_error",
                    json!({"error": message}),
                    head_request,
                    &wire,
                );
                return false;
            }
        };
        if gone.load(Ordering::SeqCst) || self.shutdown.is_cancelled() {
            return false;
        }
        if response["streaming"] == json!(true) {
            // A chunked stream ends with its tail and the connection serves the next request, as
            // its head said; an SSE stream ends when the connection closes.
            let tail = response["wire"].as_str().unwrap_or("");
            return self.write(socket, tail.as_bytes()).is_ok()
                && response["headers"]["Connection"] == json!("keep-alive")
                && reusable
                && !token.is_cancelled();
        }
        let keep_alive = reusable && !token.is_cancelled();
        let bytes = plain_bytes_for(&response, keep_alive, head_request);
        let written = self.write(socket, wire.rest_of(&bytes)).is_ok();
        if written && args.get("transport_error").is_some() {
            // a body that could not be read whole (over the limit, malformed): drain the rest
            self.linger_close(socket);
        }
        written && keep_alive
    }

    /// While a request is being answered: cancel its token when the client has left or the hard
    /// handler timeout is spent.
    /// A client has left when its connection is reset or a write to it fails, not at the end of
    /// its input: it may have shut down only its sending side and still wait for the answer.
    /// The two look the same until something is written, so from then on the client is probed
    /// ([`Wire`]), which a client that closed the connection answers with a reset.
    /// `timed_out` is set before the timeout cancels the token, so a failure that cancellation
    /// causes is always judged a timeout.
    /// Bytes a client pipelines meanwhile (a next request) are read and returned, so that a close
    /// after them is still seen; past a head's worth they are left unread.
    fn watch(
        &self,
        socket: &TcpStream,
        http11: bool,
        wire: &Mutex<Wire>,
        token: &CancellationToken,
        done: &AtomicBool,
        timed_out: &AtomicBool,
    ) -> Vec<u8> {
        let started = Instant::now();
        let _ = socket.set_read_timeout(Some(POLL));
        let mut probe = [0u8; 1];
        let mut pipelined = Vec::new();
        // Set at the client's end of input: when to probe next, and the wait that led there.
        let mut ended: Option<(Instant, Duration)> = None;
        let first_probe = || {
            let wait = FIRST_PROBE.min(self.keepalive);
            Some((Instant::now() + wait, wait))
        };
        while !done.load(Ordering::SeqCst) && !token.is_cancelled() {
            if self
                .handler_timeout
                .is_some_and(|limit| started.elapsed() >= limit)
            {
                timed_out.store(true, Ordering::SeqCst);
                token.cancel();
                break;
            }
            if let Some((due, wait)) = ended {
                if !matches!(socket.take_error(), Ok(None)) {
                    token.cancel();
                    break;
                }
                // a write of the response sink that is under way tells as much as a probe
                if Instant::now() >= due {
                    if let Some(mut wire) = wire.try_lock() {
                        if self.write(socket, wire.next_probe(http11)).is_err() {
                            token.cancel();
                            break;
                        }
                        let next = wait.saturating_mul(2).min(self.keepalive);
                        ended = Some((Instant::now() + next, next));
                    }
                }
                std::thread::sleep(POLL);
                continue;
            }
            match socket.peek(&mut probe) {
                Ok(0) => ended = first_probe(),
                // Pipelined bytes of a next request: the client is still there. They are kept for
                // the next request, so that the next peek sees a close behind them.
                Ok(_) if pipelined.len() < MAX_HEAD_BYTES => {
                    let mut chunk = [0u8; 4096];
                    let room = (MAX_HEAD_BYTES - pipelined.len()).min(chunk.len());
                    match (&mut &*socket).read(&mut chunk[..room]) {
                        Ok(0) => ended = first_probe(),
                        Ok(read) => pipelined.extend_from_slice(&chunk[..read]),
                        Err(_) => {}
                    }
                }
                Ok(_) => std::thread::sleep(POLL),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                Err(_) => {
                    token.cancel();
                    break;
                }
            }
        }
        pipelined
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synchronous host: `run` echoes the prompt (`block` waits until cancelled, `approve`
    /// asks for approval with no snapshot id), `stream` yields one item and fails.
    #[derive(Default)]
    struct Host {
        calls: Mutex<Vec<(String, Value)>>,
        cancelled: AtomicBool,
        pulls: AtomicUsize,
        /// `stream_next` yields large items forever.
        endless: AtomicBool,
        /// `stream` does not return while this is set.
        hold_open: AtomicBool,
        /// `stream_next` does not return while this is set.
        hold_pull: AtomicBool,
        /// A `run` with the prompt `hold` waits while this is set.
        hold_run: AtomicBool,
        /// Opens made through the completion form's awaited call.
        awaited_opens: AtomicUsize,
    }

    impl HostCall for Host {
        fn call_cancelable_awaited(
            &self,
            name: &str,
            args: &Value,
            _cancel: &CancellationToken,
        ) -> Result<Value, String> {
            self.awaited_opens.fetch_add(1, Ordering::SeqCst);
            self.call(name, args)
        }

        fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
            self.calls.lock().push((name.to_owned(), args.clone()));
            match name {
                "run" => match args["prompt"].as_str().unwrap_or("") {
                    "block" => {
                        while !self.cancelled.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err("cancelled by the host".into())
                    }
                    "hold" => {
                        while self.hold_run.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Ok(json!({"echo": "hold"}))
                    }
                    "big" => Ok(json!({"pad": "x".repeat(8 * 1024 * 1024)})),
                    "panic" => panic!("a host that panics (expected by its test)"),
                    "pause" => Err(crate::ffi::host_failure::record(
                        "handler",
                        Some("run"),
                        json!({"type": "ApprovalRequiredError", "message": "Approval required: r",
                               "code": "approval_required",
                               "details": {"snapshot_id": "s1", "reason": "r",
                                           "action": {"name": "run", "arguments": {}}}})
                        .to_string(),
                    )),
                    "approve" => Err(crate::ffi::host_failure::record(
                        "handler",
                        Some("run"),
                        json!({"type": "ApprovalRequiredError", "message": "Approval required: r",
                               "code": "approval_required",
                               "details": {"snapshot_id": "", "reason": "r",
                                           "action": {"name": "run", "arguments": {}}}})
                        .to_string(),
                    )),
                    prompt => Ok(json!({"echo": prompt})),
                },
                CANCEL_HANDLER => {
                    self.cancelled.store(true, Ordering::SeqCst);
                    Ok(Value::Null)
                }
                "stream" => {
                    // A host whose open is slow: it returns once the test lets it.
                    while self.hold_open.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Ok(Value::Null)
                }
                "stream_close" => Ok(Value::Null),
                "stream_next" if self.endless.load(Ordering::SeqCst) => {
                    Ok(json!({"events": [{"pad": "x".repeat(64 * 1024)}], "done": false}))
                }
                "stream_next" if self.hold_pull.load(Ordering::SeqCst) => {
                    while self.hold_pull.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    self.call(name, args)
                }
                "stream_next" => match self.pulls.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(json!({"events": [{"n": 1}], "done": false})),
                    _ => Err("producer broke".into()),
                },
                other => Err(format!("unexpected {other}")),
            }
        }
    }

    struct Running {
        handle: String,
        port: u16,
        host: Arc<Host>,
        closed: Arc<AtomicBool>,
    }

    fn running(options: Value) -> Running {
        running_in(options, true)
    }

    /// `sync_form` false is the completion form: opens go through the awaited call.
    fn running_in(options: Value, sync_form: bool) -> Running {
        let host = Arc::new(Host::default());
        let closed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closed);
        let callbacks = Callbacks::new(
            Arc::clone(&host) as Arc<dyn HostCall + Send>,
            sync_form,
            Box::new(move || flag.store(true, Ordering::SeqCst)),
        );
        let mut options = options;
        options["port"] = json!(0);
        let opened = open(
            &json!({"handlers": ["run", "stream"], "options": options}),
            callbacks,
        )
        .unwrap();
        let handle = opened["handle"].as_str().unwrap().to_owned();
        let started = start(&json!({ "handle": handle })).unwrap();
        Running {
            handle,
            port: started["port"].as_u64().unwrap() as u16,
            host,
            closed,
        }
    }

    impl Running {
        fn connect(&self) -> TcpStream {
            let socket = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            socket
        }

        /// Send `raw` (as a local client sends it, see [`local`]) and read until the server
        /// closes the connection.
        fn exchange(&self, raw: &str) -> String {
            let mut socket = self.connect();
            socket.write_all(local(raw).as_bytes()).unwrap();
            let mut text = String::new();
            let _ = socket.read_to_string(&mut text);
            text
        }

        fn stop(self) -> Arc<AtomicBool> {
            let stopped = stop(&json!({"handle": self.handle})).unwrap();
            assert_eq!(stopped["stopped"], true);
            self.closed
        }
    }

    /// A request as a well-behaved local client sends it: `Host` names the server and a body is
    /// JSON. Each header is added after the request line unless the request has its own.
    fn local(raw: &str) -> String {
        let Some((line, rest)) = raw.split_once("\r\n") else {
            return raw.to_string();
        };
        let rest = rest.replace("Host: x\r\n", "");
        let lower = rest.to_ascii_lowercase();
        let head_end = lower.find("\r\n\r\n").unwrap_or(lower.len());
        let mut added = String::new();
        if !lower[..head_end].contains("host:") {
            added.push_str("Host: localhost\r\n");
        }
        if !lower[..head_end].contains("content-type:") {
            added.push_str("Content-Type: application/json\r\n");
        }
        format!("{line}\r\n{added}{rest}")
    }

    fn post(path: &str, body: &str) -> String {
        format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// A paused run is answered 202 while the webhook's name is still being looked up. The one
    /// lookup is checked and pinned: the post goes to its address, whatever the name says next.
    #[test]
    fn a_paused_run_is_answered_before_the_webhook_name_is_looked_up() {
        let hook = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = hook.local_addr().unwrap().port();
        // The first lookup is the start-time check; the second, the webhook's, is held.
        let lookups = Arc::new(AtomicUsize::new(0));
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        let released = Arc::new(AtomicBool::new(false));
        let (counted, returned) = (Arc::clone(&lookups), Arc::clone(&released));
        crate::ffi::ssrf::test_names::name("held.webhook.invalid", move |port| {
            let lookup = counted.fetch_add(1, Ordering::SeqCst);
            if lookup == 1 {
                let _ = held.lock().recv_timeout(Duration::from_secs(5));
                returned.store(true, Ordering::SeqCst);
            }
            let ip = if lookup < 2 { "127.0.0.1" } else { "192.0.2.1" };
            vec![SocketAddr::new(ip.parse().unwrap(), port)]
        });
        let server = running(json!({
            "webhook_url": format!("http://held.webhook.invalid:{port}/hook"),
            "allow_private_webhooks": true,
            "webhook_timeout_seconds": 30,
        }));
        let answer = server.exchange(&post("/run", r#"{"prompt":"pause"}"#));
        assert!(answer.starts_with("HTTP/1.1 202 "), "{answer}");
        assert!(
            !released.load(Ordering::SeqCst),
            "the answer waited for the name lookup"
        );
        release.send(()).unwrap();
        hook.set_nonblocking(true).unwrap();
        let mut posted = None;
        wait_until_mut(
            &mut || {
                posted = hook.accept().ok().map(|(socket, _)| socket);
                posted.is_some()
            },
            "the webhook was not posted",
        );
        let mut socket = posted.unwrap();
        socket.set_nonblocking(false).unwrap();
        let mut head = [0u8; 16];
        socket.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"POST /hook HTTP/");
        assert_eq!(lookups.load(Ordering::SeqCst), 2);
        server.stop();
    }

    fn wait_until_mut(condition: &mut dyn FnMut() -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// `start` looks the server up before it takes its lock, so a `stop` can come in between.
    #[test]
    fn a_start_that_a_stop_overtook_is_refused() {
        let server = running(json!({}));
        let overtaken = {
            let opened = open(
                &json!({"handlers": ["run", "stream"], "options": {"port": 0}}),
                Callbacks::new(
                    Arc::new(Host::default()) as Arc<dyn HostCall + Send>,
                    true,
                    Box::new(|| {}),
                ),
            )
            .unwrap();
            let handle = opened["handle"].as_str().unwrap().to_owned();
            let found = lookup(&handle).unwrap();
            stop(&json!({"handle": handle})).unwrap();
            found
        };
        let error = start_server(&overtaken).unwrap_err();
        assert!(
            error.contains("the agent HTTP server was stopped"),
            "{error}"
        );
        assert!(overtaken.state.lock().address.is_none());
        server.stop();
    }

    #[test]
    fn a_connection_that_gets_no_thread_is_answered_503_and_accepting_goes_on() {
        let server = running(json!({}));
        let open = lookup(&server.handle).unwrap();
        *open.callbacks.refused_thread.lock() = Some("connection");
        let refused = server.exchange(&post("/run", r#"{"prompt":"a"}"#));
        assert!(
            refused.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
            "{refused}"
        );
        assert!(refused.contains(NO_CONNECTION_THREAD), "{refused}");
        *open.callbacks.refused_thread.lock() = None;
        let answer = server.exchange(&post("/run", r#"{"prompt":"b"}"#));
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        // A refusal over the connection cap that gets no thread is answered the same way.
        let held: Vec<TcpStream> = (0..2).map(|_| server.connect()).collect();
        set_max_connections(&server, 2);
        wait_until(
            &|| lookup(&server.handle).unwrap().state.lock().sockets.len() == 2,
            "the two connections were never accepted",
        );
        *open.callbacks.refused_thread.lock() = Some("refusal");
        let refused = server.exchange(&post("/run", r#"{"prompt":"c"}"#));
        assert!(
            refused.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
            "{refused}"
        );
        assert!(refused.contains(NO_CONNECTION_THREAD), "{refused}");
        drop(held);
        drop(open);
        server.stop();
    }

    #[test]
    fn a_webhook_url_is_checked_as_the_server_starts() {
        let start = |options: Value| {
            let host = Arc::new(Host::default());
            let callbacks = Callbacks::new(host as Arc<dyn HostCall + Send>, true, Box::new(|| {}));
            let mut options = options;
            options["port"] = json!(0);
            let opened = open(&json!({"handlers": ["run"], "options": options}), callbacks)?;
            let handle = json!({"handle": opened["handle"]});
            let started = dispatch("http_server.start", &handle).unwrap();
            dispatch("http_server.stop", &handle).unwrap()?;
            started
        };
        let url = "http://127.0.0.1:9/hook";
        let refused = start(json!({"webhook_url": url})).unwrap_err();
        assert!(refused.contains("target rejected"), "{refused}");
        start(json!({"webhook_url": url, "allow_private_webhooks": true})).unwrap();
    }

    #[test]
    fn stopped_servers_are_remembered_up_to_a_bound() {
        let open_and_stop = || {
            let callbacks = Callbacks::new(
                Arc::new(Host::default()) as Arc<dyn HostCall + Send>,
                true,
                Box::new(|| {}),
            );
            let opened = open(
                &json!({"handlers": ["run"], "options": {"port": 0}}),
                callbacks,
            )
            .unwrap();
            let handle = opened["handle"].as_str().unwrap().to_owned();
            stop(&json!({ "handle": handle })).unwrap();
            handle
        };
        let first = open_and_stop();
        assert_eq!(stop(&json!({ "handle": first })).unwrap()["stopped"], true);
        for _ in 0..MAX_STOPPED {
            open_and_stop();
        }
        assert!(stopped().lock().order.len() <= MAX_STOPPED);
        assert!(stopped().lock().handles.len() <= MAX_STOPPED);
        // The oldest is forgotten: it is an unknown handle now.
        assert!(stop(&json!({ "handle": first })).is_err());
    }

    #[test]
    fn a_handler_call_that_gets_no_thread_fails_and_the_host_is_not_called() {
        let host = Arc::new(Host::default());
        let callbacks = Callbacks::new(
            Arc::clone(&host) as Arc<dyn HostCall + Send>,
            true,
            Box::new(|| {}),
        );
        let token = CancellationToken::new();
        let refused = crate::ffi::test_pause::refuse_threads("ish-http-handler");
        let args = json!({"prompt": "hi"});
        let called = callbacks.call("run", &args, &token).unwrap_err();
        assert_eq!(called, "failed to start ish-http-handler thread: refused");
        let opened = callbacks
            .call_open("stream", &args, &token, &token)
            .unwrap_err();
        assert_eq!(opened, called);
        assert!(host.calls.lock().is_empty());
        drop(refused);
        assert!(callbacks.call("run", &args, &token).is_ok());
    }

    #[test]
    fn a_server_whose_accept_thread_cannot_start_is_not_started() {
        let callbacks = Callbacks::new(
            Arc::new(Host::default()) as Arc<dyn HostCall + Send>,
            true,
            Box::new(|| {}),
        );
        let opened = open(
            &json!({"handlers": ["run"], "options": {"port": 0}}),
            callbacks,
        )
        .unwrap();
        let handle = opened["handle"].as_str().unwrap().to_owned();
        let refused = crate::ffi::test_pause::refuse_threads("ish-http-accept");
        let error = start(&json!({ "handle": handle })).unwrap_err();
        assert_eq!(error, "failed to start ish-http-accept thread: refused");
        assert_eq!(
            address(&json!({ "handle": handle })).unwrap()["port"],
            Value::Null
        );
        drop(refused);
        // Not started: a second start binds and serves.
        let started = start(&json!({ "handle": handle })).unwrap();
        let port = started["port"].as_u64().unwrap() as u16;
        let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .write_all(post("/run", r#"{"prompt":"hi"}"#).as_bytes())
            .unwrap();
        let mut answer = String::new();
        let _ = socket.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 "), "{answer}");
        stop(&json!({ "handle": handle })).unwrap();
    }

    #[test]
    fn a_request_is_answered_over_a_real_socket_and_stop_releases_the_handlers() {
        let server = running(json!({}));
        let answer = server.exchange(&post("/run", r#"{"prompt":"hi"}"#));
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(answer.contains("Connection: close\r\n"), "{answer}");
        assert!(answer.ends_with("\r\n\r\n{\"echo\":\"hi\"}"), "{answer}");
        let calls = server.host.calls.lock().clone();
        assert_eq!(calls[0].0, "run");
        assert!(calls[0].1["request_id"].is_string());
        // Rust times the handler deadline itself: no host timer is asked for.
        assert!(calls[0].1.get("deadline_ms").is_none());
        let address = address(&json!({"handle": server.handle})).unwrap();
        assert_eq!(address["port"], server.port);
        assert_eq!(address["listening"], true);
        let handle = server.handle.clone();
        let closed = server.stop();
        assert!(closed.load(Ordering::SeqCst));
        // Stopping again is the same answer; using the handle is an error.
        assert_eq!(
            stop(&json!({"handle": handle})).unwrap(),
            json!({"stopped": true, "drained": true})
        );
        assert!(start(&json!({"handle": handle})).is_err());
    }

    #[test]
    fn connections_stay_open_between_plain_responses() {
        let server = running(json!({}));
        let mut socket = server.connect();
        let request = local("POST /run HTTP/1.1\r\nContent-Length: 14\r\n\r\n{\"prompt\":\"a\"}");
        socket.write_all(request.as_bytes()).unwrap();
        socket
            .write_all(request.replace("\"a\"", "\"b\"").as_bytes())
            .unwrap();
        socket
            .write_all(local("GET /health HTTP/1.1\r\nConnection: close\r\n\r\n").as_bytes())
            .unwrap();
        let mut text = String::new();
        socket.read_to_string(&mut text).unwrap();
        assert_eq!(text.matches("HTTP/1.1 200 OK").count(), 3, "{text}");
        assert_eq!(text.matches("Connection: keep-alive").count(), 2, "{text}");
        assert!(text.contains("{\"echo\":\"b\"}"));
        server.stop();
    }

    #[test]
    fn malformed_heads_header_timeouts_and_oversize_bodies_get_canonical_answers() {
        let server = running(json!({"request_timeout_seconds": 0.2, "max_body_bytes": 8}));
        let malformed = server.exchange("NOT AN HTTP REQUEST\r\n\r\n");
        assert!(
            malformed.starts_with("HTTP/1.1 400 Bad Request"),
            "{malformed}"
        );
        assert!(malformed.contains("Malformed HTTP request"), "{malformed}");
        let slow = server.exchange("GET /health HTTP/1.1\r\nHost: x\r\n");
        assert!(slow.starts_with("HTTP/1.1 408 "), "{slow}");
        let large = server.exchange(&post("/run", r#"{"prompt":"far too long"}"#));
        assert!(large.starts_with("HTTP/1.1 413 "), "{large}");
        let chunked = server.exchange(
            "POST /run HTTP/1.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n0123456789abcdef\r\n0\r\n\r\n",
        );
        assert!(chunked.starts_with("HTTP/1.1 413 "), "{chunked}");
        let small = server.exchange(
            "POST /run HTTP/1.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
        );
        assert!(small.starts_with("HTTP/1.1 200 "), "{small}");
        // A silent connection is closed without an answer.
        assert_eq!(server.exchange(""), "");
        assert!(server.host.calls.lock().len() == 1);
        server.stop();
    }

    #[test]
    fn rust_times_the_deadline_and_the_hard_timeout_and_cancels_the_handler() {
        // The default deadline (the request timeout): Rust cancels the handler and answers 500.
        let server = running(json!({"request_timeout_seconds": 0.2}));
        let started = Instant::now();
        let answer = server.exchange(&post("/run", r#"{"prompt":"block"}"#));
        assert!(answer.starts_with("HTTP/1.1 500 "), "{answer}");
        assert!(
            answer.ends_with("{\"error\":\"context deadline exceeded\"}"),
            "{answer}"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        let calls = server.host.calls.lock().clone();
        assert!(calls[0].1.get("deadline_ms").is_none(), "{:?}", calls[0]);
        assert!(calls.iter().any(|(name, _)| name == CANCEL_HANDLER));
        server.stop();
        // The hard handler timeout: the watcher's own timer decides, every time.
        for _ in 0..5 {
            let server = running(json!({"handler_timeout_ms": 50}));
            let answer = server.exchange(&post("/run", r#"{"prompt":"block"}"#));
            assert!(answer.starts_with("HTTP/1.1 504 "), "{answer}");
            server.stop();
        }
    }

    #[test]
    fn a_client_that_leaves_cancels_its_handler() {
        let server = running(json!({}));
        let mut socket = server.connect();
        socket
            .write_all(local(&post("/run", r#"{"prompt":"block"}"#)).as_bytes())
            .unwrap();
        while server.host.calls.lock().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(socket);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !server.host.cancelled.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(server.host.cancelled.load(Ordering::SeqCst));
        let calls = server.host.calls.lock().clone();
        assert_eq!(calls[1].0, CANCEL_HANDLER);
        assert_eq!(calls[1].1["request_id"], calls[0].1["request_id"]);
        server.stop();
    }

    /// A pipelined byte does not hide a later close: the watcher keeps the byte for the next
    /// request and still sees the client leave.
    #[test]
    fn a_client_that_pipelines_a_byte_and_leaves_cancels_its_handler() {
        let server = running(json!({}));
        let mut socket = server.connect();
        socket
            .write_all(local(&post("/run", r#"{"prompt":"block"}"#)).as_bytes())
            .unwrap();
        while server.host.calls.lock().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        socket.write_all(b"G").unwrap();
        drop(socket);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !server.host.cancelled.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(server.host.cancelled.load(Ordering::SeqCst));
        server.stop();
    }

    /// A request whose client has shut down its sending side is answered as any other: it is
    /// asked whether it is still there, which HTTP/1.1 clients pass over.
    #[test]
    fn a_half_closed_client_gets_the_answer_of_its_run() {
        for http11 in [true, false] {
            let server = running(json!({}));
            server.host.hold_run.store(true, Ordering::SeqCst);
            let mut socket = server.connect();
            let mut request = local(&post("/run", r#"{"prompt":"hold"}"#));
            if !http11 {
                request = request.replacen("HTTP/1.1", "HTTP/1.0", 1);
            }
            socket.write_all(request.as_bytes()).unwrap();
            socket.shutdown(Shutdown::Write).unwrap();
            // several probes: the first after 100 ms, the third after 700 ms
            std::thread::sleep(Duration::from_millis(900));
            assert!(!server.host.cancelled.load(Ordering::SeqCst), "{http11}");
            server.host.hold_run.store(false, Ordering::SeqCst);
            let mut answer = String::new();
            socket.read_to_string(&mut answer).unwrap();
            let mut rest = answer.as_str();
            let mut probes = 0;
            while let Some(after) = rest.strip_prefix("HTTP/1.1 100 Continue\r\n\r\n") {
                (rest, probes) = (after, probes + 1);
            }
            assert_eq!(probes >= 2, http11, "{answer}");
            assert!(rest.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
            assert!(rest.ends_with("\r\n\r\n{\"echo\":\"hold\"}"), "{answer}");
            server.stop();
        }
    }

    /// A client that half-closed and leaves later, while nothing but probes is written, ends its
    /// run: with a probe's reset.
    #[test]
    fn a_half_closed_client_that_leaves_cancels_its_silent_run() {
        for version in ["HTTP/1.1", "HTTP/1.0"] {
            let server = running(json!({"keepalive_seconds": 0.2}));
            let mut socket = server.connect();
            let request = local(&post("/run", r#"{"prompt":"block"}"#));
            socket
                .write_all(request.replacen("HTTP/1.1", version, 1).as_bytes())
                .unwrap();
            socket.shutdown(Shutdown::Write).unwrap();
            std::thread::sleep(Duration::from_millis(500));
            assert!(!server.host.cancelled.load(Ordering::SeqCst), "{version}");
            drop(socket);
            wait_until(
                &|| server.host.cancelled.load(Ordering::SeqCst),
                "the run of a client that left was not cancelled",
            );
            server.stop();
        }
    }

    /// The same of an event stream and an NDJSON stream whose producer says nothing: a client
    /// that half-closed keeps the stream (its probes mean nothing in it), one that closed the
    /// connection ends it.
    #[test]
    fn a_silent_stream_outlives_a_half_close_and_ends_when_its_client_leaves() {
        for (ndjson, version) in [(false, "HTTP/1.1"), (true, "HTTP/1.1"), (true, "HTTP/1.0")] {
            let target = if ndjson {
                "/stream?prompt=p&format=ndjson"
            } else {
                "/stream?prompt=p"
            };
            let request = local(&format!("GET {target} {version}\r\n\r\n"));
            // half-close, then the producer goes on: the whole stream arrives
            let server = running(json!({}));
            server.host.hold_pull.store(true, Ordering::SeqCst);
            let mut socket = server.connect();
            socket
                .write_all(
                    request
                        .replace("\r\n\r\n", "\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .unwrap();
            socket.shutdown(Shutdown::Write).unwrap();
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(stream_calls(&server, "stream_close"), 0, "{target}");
            server.host.hold_pull.store(false, Ordering::SeqCst);
            let mut answer = String::new();
            socket.read_to_string(&mut answer).unwrap();
            let (head, body) = answer.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
            let body = match head.contains("Transfer-Encoding: chunked") {
                true => dechunk(body),
                false => body.to_owned(),
            };
            if ndjson {
                assert!(body.starts_with(' '), "no probe: {body:?}");
                let records: Vec<Value> = body
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                assert_eq!(records[0], json!({"n": 1}), "{body:?}");
                assert_eq!(records.len(), 2, "{body:?}");
            } else {
                assert!(body.starts_with(": keepalive\n\n"), "no probe: {body:?}");
                assert!(body.contains("data: {\"n\":1}\n\nevent: error"), "{body:?}");
            }
            server.stop();

            // a full close while the producer says nothing
            let server = running(json!({}));
            server.host.hold_pull.store(true, Ordering::SeqCst);
            let mut socket = server.connect();
            socket.write_all(request.as_bytes()).unwrap();
            wait_until(
                &|| stream_calls(&server, "stream_next") == 1,
                "the producer was never pulled from",
            );
            drop(socket);
            wait_until(
                &|| server.host.cancelled.load(Ordering::SeqCst),
                "the stream of a client that left went on",
            );
            server.host.hold_pull.store(false, Ordering::SeqCst);
            wait_until(
                &|| stream_calls(&server, "stream_close") == 1,
                "stream_close never reached the host",
            );
            server.stop();
        }
    }

    fn dechunk(mut body: &str) -> String {
        let mut text = String::new();
        while let Some((size, rest)) = body.split_once("\r\n") {
            let size = usize::from_str_radix(size, 16).unwrap();
            if size == 0 {
                break;
            }
            text.push_str(&rest[..size]);
            body = &rest[size + 2..];
        }
        text
    }

    /// A request pipelined while the previous one is answered is served next, from its first byte
    /// (the watcher reads it while the handler runs and hands it back).
    #[test]
    fn a_pipelined_request_is_served_whole() {
        let server = running(json!({}));
        server.host.hold_run.store(true, Ordering::SeqCst);
        let mut socket = server.connect();
        let first =
            local(&post("/run", r#"{"prompt":"hold"}"#)).replace("Connection: close\r\n", "");
        socket.write_all(first.as_bytes()).unwrap();
        while server.host.calls.lock().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        socket
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        // the handler goes on after some watcher polls; had the bytes not been read by then,
        // the answer is the same (they are read as the next request), so no timing decides it
        std::thread::sleep(POLL * 10);
        server.host.hold_run.store(false, Ordering::SeqCst);
        let mut answer = String::new();
        let _ = socket.read_to_string(&mut answer);
        assert_eq!(answer.matches("HTTP/1.1 200 OK\r\n").count(), 2, "{answer}");
        server.stop();
    }

    #[test]
    fn a_producer_error_ends_the_event_stream_with_an_error_frame() {
        let server = running(json!({}));
        let answer = server.exchange("GET /stream?prompt=p HTTP/1.1\r\nConnection: close\r\n\r\n");
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(answer.contains("Content-Type: text/event-stream\r\n"));
        assert!(
            answer.ends_with(
                "\r\n\r\ndata: {\"n\":1}\n\nevent: error\ndata: {\"error\":\"producer broke\"}\n\n"
            ),
            "{answer}"
        );
        let names: Vec<String> = server
            .host
            .calls
            .lock()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(
            names,
            ["stream", "stream_next", "stream_next", "stream_close"]
        );
        server.stop();
    }

    #[test]
    fn a_stream_whose_client_left_between_pulls_still_releases_its_producer() {
        let server = running(json!({}));
        server.host.endless.store(true, Ordering::SeqCst);
        let mut socket = server.connect();
        socket
            .write_all(
                local("GET /stream?prompt=p HTTP/1.1\r\nConnection: close\r\n\r\n").as_bytes(),
            )
            .unwrap();
        let mut first = [0u8; 1024];
        let _ = socket.read(&mut first).unwrap();
        // The stream head is written before the producer is opened. A client that left in between
        // makes the request fail before any `stream` call: no producer exists and nothing is
        // released. Leave only once the producer is open and has been pulled from.
        let pulled = || {
            server
                .host
                .calls
                .lock()
                .iter()
                .any(|(name, _)| name == "stream_next")
        };
        let opened_by = Instant::now() + Duration::from_secs(10);
        while !pulled() && Instant::now() < opened_by {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(pulled(), "the producer was never pulled from");
        // Leave with a reset, so the server's next write fails on every platform (a plain close with
        // unread data resets on Linux and macOS, but Windows may close gracefully and keep accepting
        // the server's writes into its buffers for a while).
        socket2::SockRef::from(&socket)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(socket);
        let closed = || {
            server
                .host
                .calls
                .lock()
                .iter()
                .any(|(name, _)| name == "stream_close")
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !closed() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(closed(), "stream_close never reached the host");
        server.stop();
    }

    fn stream_calls(server: &Running, wanted: &str) -> usize {
        server
            .host
            .calls
            .lock()
            .iter()
            .filter(|(name, _)| name == wanted)
            .count()
    }

    fn wait_until(condition: &dyn Fn() -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(condition(), "{what}");
    }

    fn a_client_leaves_during_the_open(sync_form: bool) {
        let server = running_in(json!({}), sync_form);
        server.host.hold_open.store(true, Ordering::SeqCst);
        let mut socket = server.connect();
        socket
            .write_all(
                local("GET /stream?prompt=p HTTP/1.1\r\nConnection: close\r\n\r\n").as_bytes(),
            )
            .unwrap();
        // The host is inside its open call: the client leaves now.
        wait_until(
            &|| stream_calls(&server, "stream") == 1,
            "the open never started",
        );
        socket2::SockRef::from(&socket)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(socket);
        // The request is abandoned while the open is still running: nothing is closed yet.
        if sync_form {
            wait_until(
                &|| server.host.cancelled.load(Ordering::SeqCst),
                "the host was never told the request was cancelled",
            );
        }
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            stream_calls(&server, "stream_close"),
            0,
            "nothing is open yet"
        );
        // The open returns after the client left: the producer it made is released, once.
        server.host.hold_open.store(false, Ordering::SeqCst);
        wait_until(
            &|| stream_calls(&server, "stream_close") == 1,
            "stream_close never reached the host",
        );
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(stream_calls(&server, "stream_close"), 1, "exactly one");
        assert_eq!(
            server.host.awaited_opens.load(Ordering::SeqCst),
            usize::from(!sync_form)
        );
        server.stop();
    }

    #[test]
    fn a_client_leaving_during_the_open_still_releases_the_producer_the_host_opened() {
        a_client_leaves_during_the_open(true);
    }

    #[test]
    fn a_client_leaving_during_the_open_releases_the_producer_in_the_completion_form() {
        a_client_leaves_during_the_open(false);
    }

    fn a_hung_open_does_not_delay_the_hard_timeout(sync_form: bool) {
        let server = running_in(json!({"handler_timeout_ms": 200}), sync_form);
        server.host.hold_open.store(true, Ordering::SeqCst);
        let started = Instant::now();
        let answer = server.exchange("GET /stream?prompt=p HTTP/1.1\r\nConnection: close\r\n\r\n");
        // The connection ends at the hard timeout though the host's open is still hung.
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        // The head was already written (200): the hard timeout ends the stream, it cannot be a 504.
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert_eq!(stream_calls(&server, "stream"), 1);
        assert_eq!(
            stream_calls(&server, "stream_close"),
            0,
            "nothing is open yet"
        );
        server.host.hold_open.store(false, Ordering::SeqCst);
        wait_until(
            &|| stream_calls(&server, "stream_close") == 1,
            "stream_close never reached the host",
        );
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(stream_calls(&server, "stream_close"), 1, "exactly one");
        server.stop();
    }

    #[test]
    fn a_hung_open_does_not_delay_the_hard_timeout_and_is_released_when_it_returns() {
        a_hung_open_does_not_delay_the_hard_timeout(true);
    }

    #[test]
    fn a_hung_open_does_not_delay_the_hard_timeout_in_the_completion_form() {
        a_hung_open_does_not_delay_the_hard_timeout(false);
    }

    #[test]
    fn approval_without_a_snapshot_and_events_without_a_source_have_one_answer() {
        let server = running(json!({}));
        let approval = server.exchange(&post("/run", r#"{"prompt":"approve"}"#));
        assert!(approval.starts_with("HTTP/1.1 500 "), "{approval}");
        assert!(approval.contains("approval request is missing snapshot_id"));
        let events = server.exchange("GET /events HTTP/1.1\r\nConnection: close\r\n\r\n");
        assert!(events.starts_with("HTTP/1.1 200 OK\r\n"), "{events}");
        assert!(events.ends_with("Connection: close\r\n\r\n"), "{events}");
        server.stop();
    }

    #[test]
    fn open_validates_its_options_and_retains_nothing_on_an_error() {
        let twice = Callbacks::new(
            Arc::new(Host::default()) as Arc<dyn HostCall + Send>,
            true,
            Box::new(|| {}),
        );
        assert_eq!(
            open(&json!({"handlers": ["run", "run"]}), twice).unwrap_err(),
            "Duplicate tool name: run"
        );
        for options in [
            json!({"handlers": ["stream"]}),
            json!({"handlers": ["run", "nope"]}),
            json!({"handlers": ["run"], "options": {"wire": true}}),
            json!({"handlers": ["run"], "options": {"handlers": ["run"]}}),
            json!({"handlers": ["run"], "options": {"host": "0.0.0.0"}}),
            json!({"handlers": ["run"], "options": {"auth_token": ""}}),
            json!({"handlers": ["run"], "options": {"port": 70000}}),
            json!({"handlers": ["run"], "options": {"max_connections": 1}}),
            json!({"handlers": ["run"], "options": {"max_connections": "two"}}),
            json!({"handlers": ["run"], "port": 8001}),
            json!({"handlers": ["run"], "options": []}),
            json!([]),
        ] {
            let closed = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&closed);
            let callbacks = Callbacks::new(
                Arc::new(Host::default()) as Arc<dyn HostCall + Send>,
                true,
                Box::new(move || flag.store(true, Ordering::SeqCst)),
            );
            assert!(open(&options, Arc::clone(&callbacks)).is_err(), "{options}");
            Callbacks::forget_close(&callbacks);
            drop(callbacks);
            assert!(!closed.load(Ordering::SeqCst));
        }
        let defaults = {
            let callbacks = Callbacks::new(
                Arc::new(Host::default()) as Arc<dyn HostCall + Send>,
                true,
                Box::new(|| {}),
            );
            open(&json!({"handlers": ["run"]}), callbacks).unwrap()
        };
        assert_eq!(defaults["port"], 8000);
        assert_eq!(defaults["host"], "127.0.0.1");
        let handle = defaults["handle"].as_str().unwrap();
        assert_eq!(
            address(&json!({ "handle": handle })).unwrap()["listening"],
            false
        );
        assert_eq!(
            stop(&json!({ "handle": handle })).unwrap(),
            json!({"stopped": true, "drained": true})
        );
    }

    /// Send exactly `raw` (no headers added) and read until the server closes the connection.
    fn exchange_raw(server: &Running, raw: &str) -> String {
        let mut socket = server.connect();
        socket.write_all(raw.as_bytes()).unwrap();
        let mut text = String::new();
        let _ = socket.read_to_string(&mut text);
        text
    }

    #[test]
    fn browser_requests_from_other_sites_reach_no_handler_over_the_socket() {
        let server = running(json!({}));
        let port = server.port;
        // <img src="http://127.0.0.1:<port>/stream?prompt=..."> on another site
        let image = format!(
            "GET /stream?prompt=delete%20everything HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: no-cors\r\nSec-Fetch-Dest: image\r\nConnection: close\r\n\r\n"
        );
        let answer = exchange_raw(&server, &image);
        assert!(answer.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{answer}");
        // fetch(url, {method: "POST", mode: "no-cors", body}) from another site
        let body = r#"{"prompt":"hi"}"#;
        let page = format!(
            "POST /run HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nContent-Type: text/plain;charset=UTF-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let answer = exchange_raw(&server, &page);
        assert!(answer.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{answer}");
        let untyped = format!(
            "POST /run HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let answer = exchange_raw(&server, &untyped);
        assert!(
            answer.starts_with("HTTP/1.1 415 Unsupported Media Type\r\n"),
            "{answer}"
        );
        let rebound = format!(
            "GET /stream?prompt=p HTTP/1.1\r\nHost: evil.example:{port}\r\nConnection: close\r\n\r\n"
        );
        let answer = exchange_raw(&server, &rebound);
        assert!(answer.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{answer}");
        assert!(server.host.calls.lock().is_empty(), "no handler ran");
        // the same requests from a non-browser client are served
        let answer = exchange_raw(
            &server,
            &format!(
                "POST /run HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(answer.ends_with("{\"echo\":\"hi\"}"), "{answer}");
        server.stop();
    }

    /// Send `head` and a `body_len`-byte body without waiting for the server to read it, and
    /// return everything the server sent until it closed.
    fn refused_with_body(server: &Running, head: String, body_len: usize) -> String {
        let socket = server.connect();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut writer = socket.try_clone().unwrap();
        let sender = std::thread::spawn(move || {
            let _ = writer.write_all(head.as_bytes());
            let _ = writer.write_all(&vec![b'x'; body_len]);
            let _ = writer.shutdown(Shutdown::Write);
        });
        let mut out = Vec::new();
        let mut scratch = [0u8; 8192];
        while let Ok(n) = (&socket).read(&mut scratch) {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&scratch[..n]);
        }
        let _ = sender.join();
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn refusals_before_the_body_is_read_still_reach_the_client() {
        const BODY: usize = 300 * 1024;
        let post = |port: u16, extra: &str| {
            format!(
                "POST /run HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}Content-Length: {BODY}\r\n\r\n"
            )
        };
        // the size limit is checked before the browser guard, so it has its own server
        for (options, extra, status) in [
            (
                json!({"max_body_bytes": 64}),
                "Content-Type: application/json\r\n",
                "413",
            ),
            (json!({}), "Content-Type: text/plain\r\n", "415"),
            (
                json!({}),
                "Content-Type: application/json\r\nOrigin: https://evil.example\r\n",
                "403",
            ),
        ] {
            let server = running(options);
            let answer = refused_with_body(&server, post(server.port, extra), BODY);
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status} ")) && answer.ends_with('}'),
                "{status}: {answer:?}"
            );
            server.stop();
        }
        let server = running(json!({"auth_token": "t"}));
        let answer = refused_with_body(
            &server,
            post(server.port, "Content-Type: application/json\r\n"),
            BODY,
        );
        assert!(
            answer.starts_with("HTTP/1.1 401 ") && answer.ends_with('}'),
            "{answer:?}"
        );
        server.stop();
    }

    /// Every Transfer-Encoding and Content-Length header is judged from the head, as the session
    /// server judges them, before any body is read.
    #[test]
    fn every_framing_header_is_judged_over_the_socket() {
        let server = running(json!({}));
        for framing in [
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: identity\r\n",
            "Transfer-Encoding: chunked, identity\r\n",
            "Transfer-Encoding: chunked,\r\n",
            "Transfer-Encoding: \r\n",
            "Transfer-Encoding: chunked\r\nContent-Length: 2\r\n",
            "Content-Length: 2\r\nContent-Length: 3\r\n",
            "Content-Length: 2\r\nContent-Length: 02\r\n",
            "Content-Length: 2, 2\r\n",
            "Content-Length: +2\r\n",
        ] {
            let answer = server.exchange(&format!(
                "POST /run HTTP/1.1\r\nConnection: close\r\n{framing}\r\n"
            ));
            assert!(
                answer.starts_with("HTTP/1.1 400 "),
                "{framing:?}: {answer:?}"
            );
        }
        let answer = server.exchange(
            "POST /run HTTP/1.1\r\nConnection: close\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
        );
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer:?}");
        server.stop();
    }

    /// The requests the session server's test sends too, each refused for its own reason.
    #[test]
    fn both_servers_refuse_the_same_requests() {
        let server = running(json!({}));
        for refused in crate::session_http::refused_requests("/run") {
            let answer = exchange_raw(&server, &refused.raw);
            let start: String = refused.raw.chars().take(300).collect();
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {} ", refused.status)),
                "{start:?}: {answer:?}"
            );
            let body = answer.split("\r\n\r\n").nth(1).unwrap_or("");
            assert_eq!(
                serde_json::from_str::<Value>(body).unwrap(),
                json!({"error": refused.agent}),
                "{start:?}"
            );
        }
        assert!(server.host.calls.lock().is_empty(), "no handler ran");
        for raw in crate::session_http::accepted_requests("/run") {
            let answer = exchange_raw(&server, &raw);
            let start: String = raw.chars().take(300).collect();
            assert!(answer.starts_with("HTTP/1.1 200 "), "{start:?}: {answer:?}");
        }
        server.stop();
    }

    /// A client that stops sending inside a head or a body is told so; one that sent nothing but
    /// empty lines is not answered. The session server's test asserts the same.
    #[test]
    fn a_request_cut_short_is_answered_400() {
        let server = running(json!({}));
        let cut = |sent: &str| {
            let mut socket = server.connect();
            socket.write_all(sent.as_bytes()).unwrap();
            socket.shutdown(Shutdown::Write).unwrap();
            let mut text = String::new();
            let _ = socket.read_to_string(&mut text);
            text
        };
        let answer = cut("GET / HTTP/1.1\r\nHost");
        assert!(answer.starts_with("HTTP/1.1 400 "), "{answer:?}");
        assert!(answer.contains(CLOSED_INSIDE_HEAD), "{answer:?}");
        for framing in ["Content-Length: 2", "Transfer-Encoding: chunked"] {
            let answer = cut(&format!("POST /run HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n{framing}\r\n\r\n{{"));
            assert!(answer.starts_with("HTTP/1.1 400 "), "{answer:?}");
            assert!(
                answer.contains("connection closed inside a request body"),
                "{answer:?}"
            );
        }
        assert_eq!(cut("\r\n\r\n"), "");
        assert!(server.host.calls.lock().is_empty(), "no handler ran");
        server.stop();
    }

    /// An HTTP/1.0 client knows no transfer coding: its stream is plain, and ends with the close.
    #[test]
    fn an_http_one_zero_client_gets_an_unchunked_stream() {
        let server = running(json!({}));
        let answer = server.exchange(
            "GET /stream?prompt=p&format=ndjson HTTP/1.0\r\nConnection: keep-alive\r\n\r\n",
        );
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{answer:?}");
        assert!(head.contains("\r\nConnection: close"), "{answer:?}");
        assert!(!head.contains("Transfer-Encoding"), "{answer:?}");
        assert_eq!(
            body,
            "{\"n\":1}\n{\"event\":\"error\",\"error\":\"producer broke\"}\n"
        );
        server.stop();
    }

    /// The request timeout bounds a whole response: a client that keeps reading, but slowly, does
    /// not extend it and gives its slot back.
    #[test]
    fn a_slowly_read_response_ends_at_the_request_timeout() {
        let server = running(json!({"request_timeout_seconds": 1.0}));
        let socket =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        socket.set_recv_buffer_size(64 * 1024).unwrap();
        socket
            .connect(&SocketAddr::from(([127, 0, 0, 1], server.port)).into())
            .unwrap();
        let mut socket = TcpStream::from(socket);
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // small buffers on both sides, whatever a system's defaults are: the writer never waits long
        // for the client to take a piece, so only the bound of the whole response can end it
        let slot = lookup(&server.handle).unwrap();
        wait_until(&|| slot.state.lock().sockets.len() == 1, "never accepted");
        socket2::SockRef::from(&slot.state.lock().sockets[0].1)
            .set_send_buffer_size(64 * 1024)
            .unwrap();
        socket
            .write_all(local(&post("/run", r#"{"prompt":"big"}"#)).as_bytes())
            .unwrap();
        let open = || slot.state.lock().sockets.len();
        // at most 400 KiB a second: 8 MiB take over 20 seconds
        let mut piece = [0u8; 8192];
        let mut read = socket.read(&mut piece).unwrap();
        assert!(piece.starts_with(b"HTTP/1.1 200 "), "the response started");
        let deadline = Instant::now() + Duration::from_secs(15);
        while open() > 0 && Instant::now() < deadline {
            read += socket.read(&mut piece).unwrap_or(0);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(open(), 0, "still writing after {read} bytes were read");
        drop((socket, slot));
        server.stop();
    }

    /// A panic on a connection's thread (here a completion host that panics) gives its slot back
    /// and closes the connection.
    #[test]
    fn a_panic_on_a_connection_thread_frees_its_slot() {
        let server = running_in(json!({"max_connections": 2}), false);
        for _ in 0..3 {
            let answer = server.exchange(&post("/run", r#"{"prompt":"panic"}"#));
            assert_eq!(answer, "", "the connection is closed");
        }
        let open = || lookup(&server.handle).unwrap().state.lock().sockets.len();
        wait_until(&|| open() == 0, "a slot was never given back");
        assert!(get_health(&server).starts_with("HTTP/1.1 200 "));
        server.stop();
    }

    /// A client that saw its connection close finds the slot free: the close waits for the slot
    /// (here kept from being given back by holding the server's state). The server closes a silent
    /// connection at the request timeout.
    #[test]
    fn a_closed_connection_no_longer_counts_against_the_cap() {
        let server = running(json!({"request_timeout_seconds": 0.5}));
        let mut socket = server.connect();
        let open = lookup(&server.handle).unwrap();
        wait_until(
            &|| open.state.lock().sockets.len() == 1,
            "the connection was never accepted",
        );
        let state = open.state.lock();
        socket
            .set_read_timeout(Some(Duration::from_millis(1500)))
            .unwrap();
        let mut byte = [0u8; 1];
        let early = socket.read(&mut byte);
        assert!(early.is_err(), "closed with its slot taken: {early:?}");
        drop(state);
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        assert_eq!(socket.read(&mut byte).unwrap(), 0);
        assert!(open.state.lock().sockets.is_empty());
        drop(open);
        server.stop();
    }

    #[test]
    fn the_latest_4096_stopped_servers_are_remembered() {
        let mut stopped = Stopped::default();
        let handle = |number: usize| format!("http_server_{number}");
        for number in 0..=MAX_STOPPED {
            stopped.remember(handle(number));
        }
        assert_eq!(MAX_STOPPED, 4096);
        assert!(!stopped.contains(&handle(0)), "the oldest is forgotten");
        assert!((1..=MAX_STOPPED).all(|number| stopped.contains(&handle(number))));
        stopped.remember(handle(1));
        assert_eq!(stopped.order.len(), MAX_STOPPED);
        assert_eq!(stopped.handles.len(), MAX_STOPPED);
    }

    #[test]
    fn options_over_their_limits_are_invalid_arguments() {
        for (field, value, message) in [
            (
                "max_connections",
                json!(10_001),
                "max_connections must be at most 10000",
            ),
            (
                "max_connections",
                json!(u64::MAX),
                "max_connections must be at most 10000",
            ),
            (
                "request_timeout_seconds",
                json!(86_400.5),
                "options.request_timeout_seconds must be at most 86400",
            ),
            (
                "request_timeout_seconds",
                json!(1e19),
                "options.request_timeout_seconds must be at most 86400",
            ),
            (
                "request_timeout_seconds",
                json!(1e30),
                "options.request_timeout_seconds must be at most 86400",
            ),
        ] {
            let callbacks = Callbacks::new(
                Arc::new(Host::default()) as Arc<dyn HostCall + Send>,
                true,
                Box::new(|| {}),
            );
            let mut options = json!({});
            options[field] = value;
            let refused = open(&json!({"handlers": ["run"], "options": options}), callbacks);
            assert_eq!(
                refused,
                Err(super::super::invalid_argument(message)),
                "{options}"
            );
        }
        let server = running(json!({"max_connections": 10_000, "request_timeout_seconds": 86_400}));
        assert!(get_health(&server).starts_with("HTTP/1.1 200 "));
        server.stop();
    }

    /// The listener reads the body the admission framed: a Content-Length too large for 64 bits,
    /// with a limit that admits it, is a body that never ends (refused when the request times out),
    /// never "no body" with the bytes behind it read as a second request.
    #[test]
    fn the_body_is_read_as_the_admission_framed_it() {
        let server = running(json!({
            "request_timeout_seconds": 0.5,
            "max_body_bytes": usize::MAX,
        }));
        let answer = server.exchange(
            "POST /run HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 99999999999999999999\r\n\r\nGET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(!answer.contains("200 OK"), "{answer:?}");
        assert!(server.host.calls.lock().is_empty(), "no handler ran");
        server.stop();
    }

    /// A HEAD request is answered with the head only (no route serves HEAD: a 404 here), with the
    /// length a body would have; a GET gets its body.
    #[test]
    fn a_head_request_gets_no_body() {
        let server = running(json!({}));
        let answer = server.exchange("HEAD /health HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(answer.starts_with("HTTP/1.1 404 "), "{answer:?}");
        assert!(answer.contains("Content-Length: "), "{answer:?}");
        assert!(answer.ends_with("\r\n\r\n"), "no body: {answer:?}");
        let answer =
            server.exchange("GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        assert!(answer.ends_with('}'), "the GET has its body: {answer:?}");
        server.stop();
    }

    /// No answer to a HEAD request carries a body, a refusal included: only the length it would
    /// have. The session server's test asserts the same.
    #[test]
    fn no_refusal_of_a_head_request_has_a_body() {
        let server = running(json!({
            "auth_token": "t", "max_body_bytes": 8, "request_timeout_seconds": 0.3,
        }));
        let own = "Host: localhost\r\nAuthorization: Bearer t\r\n";
        for (status, request) in [
            (401, "/ HTTP/1.1\r\n\r\n".to_string()),
            (404, format!("/ HTTP/1.1\r\n{own}\r\n")),
            // a stream too: the agent does not run for a HEAD
            (405, format!("/stream?prompt=p HTTP/1.1\r\n{own}\r\n")),
            (
                403,
                format!("/ HTTP/1.1\r\n{own}Origin: http://evil.example\r\n\r\n"),
            ),
            (400, format!("/ HTTP/1.1\r\n{own}Content-Length: x\r\n\r\n")),
            (413, format!("/ HTTP/1.1\r\n{own}Content-Length: 9\r\n\r\n")),
            (417, format!("/ HTTP/1.1\r\n{own}Expect: x\r\n\r\n")),
            (
                415,
                format!("/ HTTP/1.1\r\n{own}Content-Length: 2\r\n\r\n{{}}"),
            ),
            // a head that is refused, over the limit, or never whole
            (400, "/ HTTP/3\r\n\r\n".to_string()),
            (400, "/ HTTP/1.1\nHost: a\r\n\r\n".to_string()),
            (
                431,
                format!("/ HTTP/1.1\r\nX: {}", "a".repeat(MAX_HEAD_BYTES)),
            ),
            (408, "/ HTTP/1.1\r\nHost".to_string()),
        ] {
            let answer = exchange_raw(&server, &format!("HEAD {request}"));
            let start: String = request.chars().take(120).collect();
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status} ")),
                "{start:?}: {answer:?}"
            );
            assert!(answer.contains("Content-Length: "), "{start:?}: {answer:?}");
            assert!(answer.ends_with("\r\n\r\n"), "{start:?}: {answer:?}");
        }
        assert!(server.host.calls.lock().is_empty(), "no handler ran");
        server.stop();
    }

    /// One deadline for a whole request, from its first byte: a body does not get a second one.
    /// The session server's test asserts the same.
    #[test]
    fn a_head_and_its_body_share_one_deadline() {
        let server = running(json!({"request_timeout_seconds": 2.0}));
        let mut socket = server.connect();
        let started = Instant::now();
        socket.write_all(b"POST /run HTTP/1.1\r\n").unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        socket
            .write_all(
                b"Host: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{",
            )
            .unwrap();
        let mut status = [0u8; 12];
        socket.read_exact(&mut status).unwrap();
        assert_eq!(&status, b"HTTP/1.1 408");
        let took = started.elapsed();
        assert!(
            took < Duration::from_millis(3300),
            "{took:?}: a second deadline"
        );
        drop(socket);
        server.stop();
    }

    /// An NDJSON stream is chunked, so its connection serves the next request, as its head says;
    /// a client that asked for the close is told `close` and gets it.
    #[test]
    fn an_ndjson_stream_keeps_the_connection_it_says_it_keeps() {
        let server = running(json!({}));
        let mut socket = server.connect();
        let stream = |connection: &str| {
            format!("GET /stream?prompt=p&format=ndjson HTTP/1.1\r\nHost: localhost\r\n{connection}\r\n")
        };
        let both = stream("") + &stream("Connection: close\r\n");
        socket.write_all(both.as_bytes()).unwrap();
        let mut text = String::new();
        socket.read_to_string(&mut text).unwrap();
        let (first, second) = text
            .split_once("\r\n0\r\n\r\nHTTP/1.1 200 OK\r\n")
            .unwrap_or_else(|| panic!("two streams: {text:?}"));
        assert!(first.contains("\r\nConnection: keep-alive\r\n"), "{text:?}");
        assert!(second.contains("\r\nConnection: close\r\n"), "{text:?}");
        assert!(second.ends_with("\r\n0\r\n\r\n"), "{text:?}");
        server.stop();
    }

    /// Whichever thread the system refuses to start, only the request at hand fails: it is
    /// answered or closed, its slot is given back and the server goes on.
    #[test]
    fn a_thread_that_cannot_start_fails_one_request_only() {
        let run = post("/run", r#"{"prompt":"hi"}"#);
        let stream = "GET /stream?prompt=p HTTP/1.1\r\nConnection: close\r\n\r\n".to_string();
        for (thread, request, expected) in [
            ("connection", &run, "HTTP/1.1 503 "),
            ("watcher", &run, "HTTP/1.1 500 "),
            ("deadline", &run, "HTTP/1.1 500 "),
            ("handler", &run, "HTTP/1.1 500 "),
            ("handler", &stream, "HTTP/1.1 200 "),
        ] {
            let server = running(json!({}));
            let open = lookup(&server.handle).unwrap();
            *open.callbacks.refused_thread.lock() = Some(thread);
            let answer = server.exchange(request);
            assert!(
                answer.starts_with(expected) && answer.is_empty() == expected.is_empty(),
                "{thread}: {answer:?}"
            );
            if request == &stream {
                assert!(answer.contains("event: error\n"), "{answer:?}");
            }
            assert!(
                server.host.calls.lock().is_empty(),
                "{thread}: no handler ran"
            );
            *open.callbacks.refused_thread.lock() = None;
            wait_until(&|| open.state.lock().sockets.is_empty(), thread);
            assert!(get_health(&server).starts_with("HTTP/1.1 200 "), "{thread}");
            drop(open);
            server.stop();
        }
        // over the cap, without a thread for the 503: answered by the accept thread, the refusal
        // slot free
        let server = running(json!({}));
        set_max_connections(&server, 1);
        let open = lookup(&server.handle).unwrap();
        let held = server.connect();
        wait_until(&|| open.state.lock().sockets.len() == 1, "never accepted");
        *open.callbacks.refused_thread.lock() = Some("refusal");
        let mut refused = server.connect();
        let mut answer = String::new();
        let _ = refused.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 503 "), "{answer:?}");
        assert!(answer.contains(NO_CONNECTION_THREAD), "{answer:?}");
        drop(refused);
        wait_until(
            &|| open.refusals.load(Ordering::SeqCst) == 0,
            "the refusal slot was never given back",
        );
        *open.callbacks.refused_thread.lock() = None;
        drop(held);
        wait_until(&|| open.state.lock().sockets.is_empty(), "refusal");
        assert!(get_health(&server).starts_with("HTTP/1.1 200 "), "refusal");
        drop(open);
        server.stop();
    }

    /// A server whose accept thread cannot start did not start: it can be started again.
    #[test]
    fn a_server_without_an_accept_thread_is_not_started() {
        let callbacks = Callbacks::new(
            Arc::new(Host::default()) as Arc<dyn HostCall + Send>,
            true,
            Box::new(|| {}),
        );
        *callbacks.refused_thread.lock() = Some("accept");
        let options = json!({"handlers": ["run"], "options": {"port": 0}});
        let opened = open(&options, Arc::clone(&callbacks)).unwrap();
        let handle = json!({"handle": opened["handle"]});
        let error = start(&handle).unwrap_err();
        assert!(
            error.contains("failed to start ish-http-accept thread"),
            "{error}"
        );
        assert_eq!(address(&handle).unwrap()["listening"], false);
        *callbacks.refused_thread.lock() = None;
        assert_eq!(start(&handle).unwrap()["listening"], true);
        stop(&handle).unwrap();
    }

    /// A declared length over the limit is refused from the head, before a `100 Continue` would
    /// invite the client to send the body.
    #[test]
    fn an_oversize_declared_body_is_refused_before_100_continue() {
        let server = running(json!({"max_body_bytes": 64}));
        let answer = server
            .exchange("POST /run HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 1000\r\n\r\n");
        assert!(answer.starts_with("HTTP/1.1 413 "), "{answer:?}");
        assert!(!answer.contains("100 Continue"), "{answer:?}");
        server.stop();
    }

    fn set_max_connections(server: &Running, max: usize) {
        lookup(&server.handle)
            .unwrap()
            .max_connections
            .store(max, Ordering::SeqCst);
    }

    fn get_health(server: &Running) -> String {
        server.exchange("GET /health HTTP/1.1\r\nConnection: close\r\n\r\n")
    }

    #[test]
    fn connections_over_the_cap_are_answered_503() {
        let server = running(json!({}));
        set_max_connections(&server, 2);
        let held: Vec<TcpStream> = (0..2).map(|_| server.connect()).collect();
        wait_until(
            &|| lookup(&server.handle).unwrap().state.lock().sockets.len() == 2,
            "the two connections were never accepted",
        );
        let answer = get_health(&server);
        assert!(
            answer.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
            "{answer}"
        );
        // the session server's body: one code for a busy server
        let body = answer.split("\r\n\r\n").nth(1).unwrap_or("");
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap(),
            json!({"code": "invalid_request", "error": crate::session_http::TOO_MANY_CONNECTIONS}),
            "{answer}"
        );
        drop(held);
        wait_until(
            &|| get_health(&server).starts_with("HTTP/1.1 200 "),
            "a freed slot never served again",
        );
        server.stop();
    }

    /// The 503 refusals over the cap are bounded: with every refusal slot taken (each lingers
    /// while its client keeps the socket open), one more connection is closed without an answer.
    #[test]
    fn refusals_over_the_cap_are_bounded() {
        let refusals = Arc::new(AtomicUsize::new(0));
        let slots: Vec<RefusalSlot> = (0..crate::session_http::MAX_REFUSALS)
            .map(|_| RefusalSlot::take(&refusals).expect("a free slot"))
            .collect();
        assert!(RefusalSlot::take(&refusals).is_none());
        drop(slots);
        assert_eq!(refusals.load(Ordering::SeqCst), 0);

        let server = running(json!({}));
        set_max_connections(&server, 2);
        let held: Vec<TcpStream> = (0..2).map(|_| server.connect()).collect();
        wait_until(
            &|| lookup(&server.handle).unwrap().state.lock().sockets.len() == 2,
            "the two connections were never accepted",
        );
        let refused: Vec<TcpStream> = (0..crate::session_http::MAX_REFUSALS + 8)
            .map(|_| server.connect())
            .collect();
        let answers: Vec<String> = refused
            .iter()
            .map(|socket| {
                let mut bytes = Vec::new();
                let _ = (&mut &*socket).read_to_end(&mut bytes);
                String::from_utf8_lossy(&bytes).into_owned()
            })
            .collect();
        let (first, rest) = answers.split_at(crate::session_http::MAX_REFUSALS);
        for answer in first {
            assert!(answer.starts_with("HTTP/1.1 503 "), "{answer:?}");
        }
        assert!(
            rest.iter().any(String::is_empty),
            "every connection over the refusal slots was answered: {rest:?}"
        );
        drop(refused);
        drop(held);
        server.stop();
    }

    #[test]
    fn the_max_connections_option_caps_the_connections_served_at_once() {
        let server = running(json!({"max_connections": 2}));
        assert_eq!(
            lookup(&server.handle)
                .unwrap()
                .max_connections
                .load(Ordering::SeqCst),
            2
        );
        let held: Vec<TcpStream> = (0..2).map(|_| server.connect()).collect();
        wait_until(
            &|| lookup(&server.handle).unwrap().state.lock().sockets.len() == 2,
            "the two connections were never accepted",
        );
        let answer = get_health(&server);
        assert!(
            answer.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
            "{answer}"
        );
        drop(held);
        server.stop();
    }

    #[test]
    fn event_streams_leave_room_for_short_requests() {
        let server = running(json!({}));
        // 4 connections: 3 may be streams, one is kept for short requests
        set_max_connections(&server, 4);
        server.host.hold_open.store(true, Ordering::SeqCst);
        let streams: Vec<TcpStream> = (0..3)
            .map(|_| {
                let mut socket = server.connect();
                socket
                    .write_all(
                        local("GET /stream?prompt=p HTTP/1.1\r\nConnection: close\r\n\r\n")
                            .as_bytes(),
                    )
                    .unwrap();
                socket
            })
            .collect();
        wait_until(
            &|| stream_calls(&server, "stream") == 3,
            "the three streams never opened",
        );
        // a fourth stream, even spelled differently, is refused; a short request is served
        for target in ["/stream?prompt=p", "/stream?prompt=q&format=ndjson"] {
            let answer = server.exchange(&format!(
                "GET {target} HTTP/1.1\r\nConnection: close\r\n\r\n"
            ));
            assert!(answer.starts_with("HTTP/1.1 503 "), "{target}: {answer}");
            let body = answer.split("\r\n\r\n").nth(1).unwrap_or("");
            assert_eq!(
                serde_json::from_str::<Value>(body).unwrap(),
                json!({"code": "invalid_request", "error": crate::session_http::TOO_MANY_STREAMS}),
                "{answer}"
            );
        }
        assert!(get_health(&server).starts_with("HTTP/1.1 200 "));
        assert_eq!(stream_calls(&server, "stream"), 3, "no fourth stream ran");
        server.host.hold_open.store(false, Ordering::SeqCst);
        drop(streams);
        server.stop();
    }
}
