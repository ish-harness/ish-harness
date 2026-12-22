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
use dashmap::DashMap;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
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
/// The longest request head (request line and headers) Rust reads.
const MAX_HEAD_BYTES: usize = 64 * 1024;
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
        })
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
        super::spawn_thread("ish-http-handler", move || {
            let result = callbacks.host.call(&owned_name, &owned_args);
            let _ = sender.send(result);
        })?;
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
        super::spawn_thread("ish-http-handler", move || {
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
            }
        })?;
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

/// One open server (`ish_ffi_http_server_open`).
struct Server {
    callbacks: Arc<Callbacks>,
    /// The request options of `server_host` (bind settings, token, flags), with `wire` set.
    options: Map<String, Value>,
    registered: Vec<String>,
    request_timeout: Duration,
    handler_timeout: Option<Duration>,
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
    connections: Vec<JoinHandle<()>>,
    /// The open sockets, shut down by `http_server.stop` so that no read waits any longer.
    sockets: Vec<(u64, TcpStream)>,
}

fn servers() -> &'static DashMap<String, Arc<Server>> {
    static SERVERS: OnceLock<DashMap<String, Arc<Server>>> = OnceLock::new();
    SERVERS.get_or_init(DashMap::new)
}

/// How many stopped handles are remembered; an older one is then an unknown handle.
#[cfg(not(test))]
const STOPPED_REMEMBERED: usize = 4096;
#[cfg(test)]
const STOPPED_REMEMBERED: usize = 64;

/// Handles `http_server.stop` released, so that stopping twice is answered the same way: the most
/// recent [`STOPPED_REMEMBERED`] of them, oldest first, so the set does not grow with every server.
struct Stopped {
    handles: std::collections::HashSet<String>,
    order: std::collections::VecDeque<String>,
}

impl Stopped {
    fn contains_key(&self, handle: &str) -> bool {
        self.handles.contains(handle)
    }

    fn insert(&mut self, handle: String, (): ()) {
        if self.handles.insert(handle.clone()) {
            self.order.push_back(handle);
        }
        while self.order.len() > STOPPED_REMEMBERED {
            if let Some(oldest) = self.order.pop_front() {
                self.handles.remove(&oldest);
            }
        }
    }
}

fn stopped() -> parking_lot::MutexGuard<'static, Stopped> {
    static STOPPED: OnceLock<Mutex<Stopped>> = OnceLock::new();
    STOPPED
        .get_or_init(|| {
            Mutex::new(Stopped {
                handles: Default::default(),
                order: Default::default(),
            })
        })
        .lock()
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
    let max_connections = match fields.get("max_connections") {
        None | Some(Value::Null) => crate::session_http::DEFAULT_MAX_CONNECTIONS,
        Some(value) => value
            .as_u64()
            .and_then(|count| usize::try_from(count).ok())
            .filter(|count| *count >= 2)
            .ok_or_else(|| {
                super::invalid_argument("max_connections must be an integer of at least 2")
            })?,
    };
    let handle = super::next_handle("http_server");
    let server = Arc::new(Server {
        callbacks,
        options: fields,
        registered,
        request_timeout,
        handler_timeout,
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
    if stopped().contains_key(handle) {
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
    let server = lookup(&handle)?;
    let mut state = server.state.lock();
    if state.started {
        return Err(super::coded_error(
            "invalid_state",
            "the agent HTTP server has already started",
        ));
    }
    let resolved = server_host::resolve_options(&Value::Object(server.options.clone()))?;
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
    let accepting = Arc::clone(&server);
    state.accept = Some(super::spawn_thread("ish-http-accept", move || {
        accept_loop(&accepting, &listener)
    })?);
    state.started = true;
    state.address = Some(address);
    Ok(address_json(Some(address)))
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
    if stopped().contains_key(&handle) {
        return Ok(json!({"stopped": true, "drained": true}));
    }
    let Some((_, server)) = servers().remove(&handle) else {
        return Err(super::invalid_argument(format!(
            "unknown agent HTTP server '{handle}'"
        )));
    };
    stopped().insert(handle, ());
    server.shutdown.cancel();
    let (accept, connections) = {
        let mut state = server.state.lock();
        for (_, socket) in state.sockets.drain(..) {
            let _ = socket.shutdown(Shutdown::Both);
        }
        (state.accept.take(), std::mem::take(&mut state.connections))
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
    Ok(json!({"stopped": true, "drained": drained}))
}

/// The 503 of a connection no thread could be started for.
const NO_CONNECTION_THREAD: &str = "the server could not start a thread for the connection";

/// Start the thread of a connection (a served one or a refusal), which gets `socket`. When no
/// thread can start, the socket is handed back: the accept loop answers it ([`refuse_here`]) and
/// goes on instead of panicking.
fn spawn_connection_thread(
    port: u16,
    socket: TcpStream,
    body: impl FnOnce(TcpStream) + Send + 'static,
) -> Result<JoinHandle<()>, TcpStream> {
    #[cfg(test)]
    if tests::refuse_threads_on(port) {
        return Err(socket);
    }
    let _ = port;
    let handed = Arc::new(Mutex::new(Some(socket)));
    let taken = Arc::clone(&handed);
    std::thread::Builder::new()
        .name("ish-http-connection".into())
        .spawn(move || {
            if let Some(socket) = taken.lock().take() {
                body(socket);
            }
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
    let port = listener.local_addr().map_or(0, |address| address.port());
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
                if state.sockets.len() >= server.max_connections.load(Ordering::SeqCst) {
                    // over the cap: a short 503 and a lingering close on their own thread; with
                    // every refusal slot taken, the socket is closed at once
                    drop(state);
                    let Some(slot) = RefusalSlot::take(&server.refusals) else {
                        drop(socket);
                        continue;
                    };
                    let stop = server.shutdown.clone();
                    let spawned = spawn_connection_thread(port, socket, move |socket| {
                        let _slot = slot;
                        let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
                        if let Ok(response) = server_host::guard_response(
                            503,
                            crate::session_http::TOO_MANY_CONNECTIONS,
                        ) {
                            if (&mut &socket)
                                .write_all(&plain_bytes(&response, false))
                                .is_ok()
                            {
                                crate::session_http::linger_close_blocking(&socket, &|| {
                                    stop.is_cancelled()
                                });
                            }
                        }
                    });
                    if let Err(socket) = spawned {
                        refuse_here(server, &socket);
                    }
                    continue;
                }
                if let Ok(clone) = socket.try_clone() {
                    state.sockets.push((id, clone));
                }
                let connection = Arc::clone(server);
                match spawn_connection_thread(port, socket, move |socket| {
                    connection.serve(socket);
                    connection
                        .state
                        .lock()
                        .sockets
                        .retain(|(open, _)| *open != id);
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

/// A request head as read from the socket.
struct Head {
    method: String,
    target: String,
    /// HTTP/1.1 (persistent by default) rather than HTTP/1.0.
    http11: bool,
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// True when the client asked to close the connection after this request.
    fn wants_close(&self) -> bool {
        let tokens = |value: &str| {
            value
                .split(',')
                .map(|token| token.trim().to_ascii_lowercase())
                .collect::<Vec<_>>()
        };
        let connection = self
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
            .flat_map(|(_, value)| tokens(value))
            .collect::<Vec<_>>();
        if self.http11 {
            connection.iter().any(|token| token == "close")
        } else {
            !connection.iter().any(|token| token == "keep-alive")
        }
    }

    fn headers_json(&self) -> Value {
        Value::Array(
            self.headers
                .iter()
                .map(|(name, value)| json!([name, value]))
                .collect(),
        )
    }
}

/// What reading a request head produced.
enum HeadRead {
    /// The head, and the deadline by which the rest of the request must arrive.
    Head(Head, Instant),
    /// The connection ended or stayed silent before any byte of a request arrived.
    Idle,
    /// Part of a head arrived but not all of it in time.
    TimedOut,
    Malformed(&'static str),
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
        let mut begun = !self.buffer.is_empty();
        loop {
            if let Some(end) = head_end(&self.buffer) {
                let head = self.take(end);
                return match parse_head(&head) {
                    Ok(head) => HeadRead::Head(head, deadline),
                    Err(message) => HeadRead::Malformed(message),
                };
            }
            if self.buffer.len() > MAX_HEAD_BYTES {
                return HeadRead::Malformed("Request header is too large");
            }
            match self.fill(deadline) {
                Fill::Data if !begun => {
                    begun = true;
                    deadline = Instant::now() + timeout;
                }
                Fill::Data => {}
                Fill::Eof => return HeadRead::Idle,
                Fill::TimedOut if self.buffer.is_empty() => return HeadRead::Idle,
                Fill::TimedOut => return HeadRead::TimedOut,
            }
        }
    }

    /// Read exactly `length` body bytes.
    fn read_exact_body(&mut self, length: usize, deadline: Instant) -> Result<Vec<u8>, BodyFact> {
        while self.buffer.len() < length {
            match self.fill(deadline) {
                Fill::Data => {}
                Fill::Eof => return Err(BodyFact::Gone),
                Fill::TimedOut => return Err(BodyFact::TimedOut),
            }
        }
        Ok(self.take(length))
    }

    /// Read one CRLF-terminated line (without the line ending).
    fn read_line(&mut self, deadline: Instant, limit: usize) -> Result<Vec<u8>, BodyFact> {
        loop {
            if let Some(end) = self.buffer.iter().position(|&byte| byte == b'\n') {
                let mut line = self.take(end + 1);
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(line);
            }
            if self.buffer.len() > limit {
                return Err(BodyFact::Invalid);
            }
            match self.fill(deadline) {
                Fill::Data => {}
                Fill::Eof => return Err(BodyFact::Gone),
                Fill::TimedOut => return Err(BodyFact::TimedOut),
            }
        }
    }

    /// Decode a chunked body (RFC 9112 7.1); more than `max` decoded bytes is `TooLarge`.
    fn read_chunked_body(&mut self, max: usize, deadline: Instant) -> Result<Vec<u8>, BodyFact> {
        let mut body = Vec::new();
        loop {
            let line = self.read_line(deadline, 1024)?;
            let text = std::str::from_utf8(&line).map_err(|_| BodyFact::Invalid)?;
            let size = text.split(';').next().unwrap_or("").trim();
            if size.is_empty() || !size.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(BodyFact::Invalid);
            }
            let size = usize::from_str_radix(size, 16).map_err(|_| BodyFact::TooLarge)?;
            if size == 0 {
                // Trailer fields until the empty line.
                loop {
                    if self.read_line(deadline, MAX_HEAD_BYTES)?.is_empty() {
                        return Ok(body);
                    }
                }
            }
            if body.len().saturating_add(size) > max {
                return Err(BodyFact::TooLarge);
            }
            body.extend(self.read_exact_body(size, deadline)?);
            if !self.read_line(deadline, 2)?.is_empty() {
                return Err(BodyFact::Invalid);
            }
        }
    }
}

/// Why a body could not be read.
enum BodyFact {
    /// The client closed the connection: nothing is answered.
    Gone,
    TimedOut,
    TooLarge,
    Invalid,
}

impl BodyFact {
    fn kind(&self) -> Option<&'static str> {
        match self {
            Self::Gone => None,
            Self::TimedOut => Some("body_read_timeout"),
            Self::TooLarge => Some("body_exceeded_limit"),
            Self::Invalid => Some("body_read_error"),
        }
    }
}

/// The length of the head including its terminating empty line, once it is complete.
fn head_end(buffer: &[u8]) -> Option<usize> {
    let mut start = 0;
    while let Some(offset) = buffer[start..].iter().position(|&byte| byte == b'\n') {
        let end = start + offset + 1;
        let line = &buffer[start..end];
        if line == b"\r\n" || line == b"\n" {
            // Empty lines before the request line are skipped (RFC 9112 2.2) by the parser.
            if buffer[..start]
                .iter()
                .any(|byte| !byte.is_ascii_whitespace())
            {
                return Some(end);
            }
        }
        start = end;
    }
    None
}

fn is_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

fn parse_head(raw: &[u8]) -> Result<Head, &'static str> {
    const MALFORMED: &str = "Malformed HTTP request";
    let text = std::str::from_utf8(raw).map_err(|_| MALFORMED)?;
    let mut lines = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .skip_while(|line| line.is_empty());
    let request_line = lines.next().ok_or(MALFORMED)?;
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(MALFORMED);
    };
    let http11 = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        _ => return Err(MALFORMED),
    };
    if !is_token(method) || target.is_empty() || target.bytes().any(|byte| byte <= b' ') {
        return Err(MALFORMED);
    }
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').ok_or(MALFORMED)?;
        if !is_token(name) || value.bytes().any(|byte| byte < b' ' && byte != b'\t') {
            return Err(MALFORMED);
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
    }
    Ok(Head {
        method: method.to_owned(),
        target: target.to_owned(),
        http11,
        headers,
    })
}

/// The host handlers of one request: every call carries the request id and is abandoned when the
/// request token fires; the response sink writes to the socket.
struct RequestHost<'a> {
    callbacks: &'a Arc<Callbacks>,
    request_id: String,
    token: &'a CancellationToken,
    socket: &'a TcpStream,
    /// Set once a sink write failed: the client left.
    gone: &'a AtomicBool,
    /// Set by the watcher just before the hard handler timeout cancels `token`.
    timed_out: &'a AtomicBool,
    /// Bounds `stream_close`, which runs even after the request token fired: cancelled only by
    /// `http_server.stop`.
    shutdown: &'a CancellationToken,
}

impl HostCall for RequestHost<'_> {
    fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
        if name == RESPONSE_SINK {
            let wire = args.get("wire").and_then(Value::as_str).unwrap_or("");
            return match (&mut &*self.socket).write_all(wire.as_bytes()) {
                Ok(()) => Ok(Value::Null),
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
            scope.spawn(move || {
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    finish.recv_timeout(deadline)
                {
                    fired.store(true, Ordering::SeqCst);
                    call_token.cancel();
                }
            });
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
        "Connection: {}\r\nContent-Length: {}\r\n\r\n{body}",
        if keep_alive { "keep-alive" } else { "close" },
        body.len()
    ));
    text.into_bytes()
}

impl Server {
    fn request_args(&self, method: &str, target: &str, headers: Value) -> Value {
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
            "headers": headers,
            "options": options,
            "registered_handlers": registered,
        })
    }

    /// Serve requests on one connection until it closes.
    fn serve(&self, socket: TcpStream) {
        let _ = socket.set_write_timeout(Some(self.request_timeout));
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
                    self.answer(&socket, "timeout", json!({}));
                    break;
                }
                HeadRead::Malformed(message) => {
                    self.answer(&socket, "bad_request", json!({"error": message}));
                    break;
                }
            };
            if !self.serve_request(&socket, &mut reader, &head, deadline) {
                break;
            }
        }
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
    fn answer(&self, socket: &TcpStream, outcome: &str, args: Value) {
        if let Ok(plan) = crate::http_server::response_plan(outcome, &args) {
            let response = json!({
                "status": plan["status"],
                "reason_phrase": plan["reason_phrase"],
                "headers": {"Content-Type": plan["content_type"]},
                "body": plan["body"],
            });
            if (&mut &*socket)
                .write_all(&plain_bytes(&response, false))
                .is_ok()
            {
                self.linger_close(socket);
            }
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
        head: &Head,
        deadline: Instant,
    ) -> bool {
        let mut args = self.request_args(&head.method, &head.target, head.headers_json());
        let admission = match server_host::admit_request(&args) {
            Ok(admission) => admission,
            Err(message) => {
                self.answer(socket, "server_error", json!({"error": message}));
                return false;
            }
        };
        if admission["admitted"] != json!(true) {
            // refused from the head alone (401, 403, 404, 413, 415, ...): the body is unread
            if (&mut &*socket)
                .write_all(&plain_bytes(&admission["response"], false))
                .is_ok()
            {
                self.linger_close(socket);
            }
            return false;
        }
        // an event stream takes a stream slot before it starts, so short requests keep room
        let _stream_slot = match server_host::opens_stream(&head.method, &head.target) {
            false => None,
            true => match self.take_stream_slot() {
                Some(slot) => Some(slot),
                None => {
                    if let Ok(response) =
                        server_host::guard_response(503, crate::session_http::TOO_MANY_STREAMS)
                    {
                        if (&mut &*socket)
                            .write_all(&plain_bytes(&response, false))
                            .is_ok()
                        {
                            self.linger_close(socket);
                        }
                    }
                    return false;
                }
            },
        };
        let max = admission["max_body_bytes"]
            .as_u64()
            .and_then(|max| usize::try_from(max).ok())
            .unwrap_or(usize::MAX);
        let chunked = head.header("transfer-encoding").is_some();
        let declared = head
            .header("content-length")
            .and_then(|length| length.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if (chunked || declared > 0)
            && head
                .header("expect")
                .is_some_and(|expect| expect.eq_ignore_ascii_case("100-continue"))
        {
            let _ = (&mut &*socket).write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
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
                let Some(kind) = fact.kind() else {
                    return false;
                };
                args["transport_error"] = json!({"kind": kind});
                reusable = false;
            }
        }
        let request_id = next_id().to_string();
        let token = self.shutdown.child_token();
        let gone = AtomicBool::new(false);
        let timed_out = AtomicBool::new(false);
        let host = RequestHost {
            callbacks: &self.callbacks,
            request_id,
            token: &token,
            socket,
            gone: &gone,
            timed_out: &timed_out,
            shutdown: &self.shutdown,
        };
        let done = AtomicBool::new(false);
        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| self.watch(socket, &token, &done, &timed_out));
            let outcome = server_host::handle_request_with(&args, &host, &server_host::notify);
            done.store(true, Ordering::SeqCst);
            outcome
        });
        // The watcher changed the socket's read timeout; the next read sets its own.
        let response = match outcome {
            Ok(result) => result["response"].clone(),
            Err(message) => {
                self.answer(socket, "server_error", json!({"error": message}));
                return false;
            }
        };
        if gone.load(Ordering::SeqCst) || self.shutdown.is_cancelled() {
            return false;
        }
        if response["streaming"] == json!(true) {
            // A stream ends with its tail; an SSE stream ends when the connection closes.
            let tail = response["wire"].as_str().unwrap_or("");
            let _ = (&mut &*socket).write_all(tail.as_bytes());
            return false;
        }
        let keep_alive = reusable && !token.is_cancelled();
        let written = (&mut &*socket)
            .write_all(&plain_bytes(&response, keep_alive))
            .is_ok();
        if written && args.get("transport_error").is_some() {
            // a body that could not be read whole (over the limit, malformed): drain the rest
            self.linger_close(socket);
        }
        written && keep_alive
    }

    /// While a request is being answered: cancel its token when the client closes the connection
    /// or the hard handler timeout is spent.
    /// `timed_out` is set before the timeout cancels the token, so a failure that cancellation
    /// causes is always judged a timeout.
    fn watch(
        &self,
        socket: &TcpStream,
        token: &CancellationToken,
        done: &AtomicBool,
        timed_out: &AtomicBool,
    ) {
        let started = Instant::now();
        let _ = socket.set_read_timeout(Some(POLL));
        let mut probe = [0u8; 1];
        while !done.load(Ordering::SeqCst) && !token.is_cancelled() {
            if self
                .handler_timeout
                .is_some_and(|limit| started.elapsed() >= limit)
            {
                timed_out.store(true, Ordering::SeqCst);
                token.cancel();
                break;
            }
            match socket.peek(&mut probe) {
                Ok(0) => {
                    token.cancel();
                    break;
                }
                // Pipelined bytes of a next request: the client is still there.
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
                    "approve" => Err(crate::ffi::host_failure::record(
                        "handler",
                        Some("run"),
                        json!({"type": "ApprovalRequiredError", "message": "Approval required: r",
                               "code": "approval_required",
                               "details": {"snapshot_id": "", "reason": "r", "action": {}}})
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

    /// Ports whose next connection thread fails to start (once per entry).
    static REFUSE_THREADS: Mutex<Vec<u16>> = Mutex::new(Vec::new());

    pub(super) fn refuse_threads_on(port: u16) -> bool {
        let mut refused = REFUSE_THREADS.lock();
        match refused.iter().position(|refused| *refused == port) {
            Some(at) => {
                refused.remove(at);
                true
            }
            None => false,
        }
    }

    #[test]
    fn a_connection_that_gets_no_thread_is_answered_503_and_accepting_goes_on() {
        let server = running(json!({}));
        REFUSE_THREADS.lock().push(server.port);
        let refused = server.exchange(&post("/run", r#"{"prompt":"a"}"#));
        assert!(
            refused.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
            "{refused}"
        );
        assert!(refused.contains(NO_CONNECTION_THREAD), "{refused}");
        let answer = server.exchange(&post("/run", r#"{"prompt":"b"}"#));
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        // A refusal over the connection cap that gets no thread is answered the same way.
        let held: Vec<TcpStream> = (0..2).map(|_| server.connect()).collect();
        set_max_connections(&server, 2);
        wait_until(
            &|| lookup(&server.handle).unwrap().state.lock().sockets.len() == 2,
            "the two connections were never accepted",
        );
        REFUSE_THREADS.lock().push(server.port);
        let refused = server.exchange(&post("/run", r#"{"prompt":"c"}"#));
        assert!(
            refused.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
            "{refused}"
        );
        assert!(refused.contains(NO_CONNECTION_THREAD), "{refused}");
        drop(held);
        server.stop();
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
        for _ in 0..STOPPED_REMEMBERED {
            open_and_stop();
        }
        assert!(stopped().order.len() <= STOPPED_REMEMBERED);
        assert!(stopped().handles.len() <= STOPPED_REMEMBERED);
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
            answer.starts_with("HTTP/1.1 503 Service Unavailable\r\n") && answer.ends_with('}'),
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
        }
        assert!(get_health(&server).starts_with("HTTP/1.1 200 "));
        assert_eq!(stream_calls(&server, "stream"), 3, "no fourth stream ran");
        server.host.hold_open.store(false, Ordering::SeqCst);
        drop(streams);
        server.stop();
    }
}
