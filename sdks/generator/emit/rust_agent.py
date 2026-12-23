"""Rust emission of `Agent`: the host members it keeps, the run and stream entry points and `AgentStream`.

Rust decides everything about a run (tool dispatch, host subagents, persistence hooks, which member wins): the SDK layers the agent's
members, the per-run options and the prompt through `agent.request.layer`, reports what the host provides to `agent.request.compose`,
and serves the callbacks Rust names.
"""

from __future__ import annotations

import json

from rust_util import BANNER, FUNCTIONS, doc, ident, pascal_words


class AgentMixin:
    def agent_members(self) -> list[dict]:
        return self.d["runtime"]["agent"]["members"]

    def hosts_struct(self) -> str:
        fields = []
        for m in self.agent_members():
            n = ident(m["name"])
            if m["kind"] == "tools":
                fields.append(f"    pub(crate) {n}: Option<Vec<Tool>>,\n")
            elif m["kind"] == "subagents":
                fields.append(f"    pub(crate) {n}: Option<Vec<Subagent>>,\n")
            elif m["kind"] == "functions_by_name":
                fields.append(f"    pub(crate) {n}: Option<BTreeMap<String, {FUNCTIONS[m['signature']]['handler']}>>,\n")
            else:
                fields.append(f"    pub(crate) {n}: Option<{pascal_words(m['handler_kind'])}Handler>,\n")
        return ("/// What one layer of a run (the agent's own, or the run's own) gives the host to serve: the tools, workflows and subagents and the callbacks it gave.\n#[derive(Clone, Default)]\npub(crate) struct Hosts {\n"
                + "".join(fields) + "}\n\n")

    def hosts_fn(self, fields: list[dict]) -> str:
        """`hosts()` of a type holding the agent's host members under `fields` (their member names)."""
        have = {f["name"] for f in fields}
        rows = []
        for m in self.agent_members():
            if m["name"] not in have:
                continue
            n = ident(m["name"])
            rows.append(f"            {n}: self.{n}.clone(),\n")
        return ("    /// The tools, subagents and callbacks this value gives the host to serve.\n    pub(crate) fn hosts(&self) -> Hosts {\n        Hosts {\n" + "".join(rows) + "            ..Hosts::default()\n        }\n    }\n\n")

    def agent_support(self) -> str:
        facts, handlers, routes = [], [], []
        sub = None
        for m in self.agent_members():
            n, name = ident(m["name"]), json.dumps(m["name"])
            if m["kind"] in ("tools", "subagents"):
                facts.append(f"        listed({name}, &hosts.{n}, |item| Ok(present(serde_json::json!({{\"kind\": {json.dumps(m['fact'])}, \"name\": item.name, \"has_executor\": item.function.is_some(), \"descriptor\": item.descriptor()?}}))))?,\n")
                handlers.append(f"        ({name}, hosts.{n}.iter().flatten().map(|item| item.function.clone()).collect()),\n")
                if m["kind"] == "subagents":
                    sub = m
            elif m["kind"] == "functions_by_name":
                facts.append(f"        hosts.{n}.as_ref().map(|hooks| serde_json::json!({{\"member\": {name}, {json.dumps(m['fact_field'])}: hooks.keys().collect::<Vec<_>>()}})),\n")
                routes.append(f"        ({name}, hosts.{n}.as_ref().map(|hooks| (0, {json.dumps(m['callback'])}, ToolHandler::selected(hooks.clone(), persistence_hook, \"host_persistence\")))),\n")
            else:
                provider = ("draft_model_provider" if m["name"].startswith("draft") else "model_provider") if m["handler_kind"] == "model" else None
                given = f"Some({json.dumps(provider)})" if provider else "None"
                facts.append(f"        function({name}, &hosts.{n}, {given}),\n")
                routes.append(f"        ({name}, hosts.{n}.as_ref().map(|h| ({m['mask']}, {json.dumps(m['callback'])}, h.clone().route()))),\n")
        return self.hosts_struct() + '''/// The host members one layer carries, with the facts `agent.request.compose` takes: what the host provides, never which layer serves it.
fn layer_facts(hosts: &Hosts) -> Result<Json, Error> {
    let members = [
''' + "".join(facts) + '''    ];
    Ok(serde_json::json!({"members": members.into_iter().flatten().collect::<Vec<_>>()}))
}

/// A list member (tools, workflows or host subagents) the layer carries, with the primitive each item is.
fn listed<T>(member: &str, items: &Option<Vec<T>>, describe: impl Fn(&T) -> Result<Json, Error>) -> Result<Option<Json>, Error> {
    let primitives = items.as_ref().map(|items| items.iter().map(describe).collect::<Result<Vec<_>, _>>()).transpose()?;
    Ok(primitives.map(|primitives| serde_json::json!({"member": member, "primitives": primitives})))
}

/// A function member the layer carries; a model function provides the model argument `provider`.
fn function<T>(member: &str, given: &Option<T>, provider: Option<&str>) -> Option<Json> {
    given.as_ref().map(|_| present(serde_json::json!({"member": member, "model_arguments": provider.map(|field| serde_json::json!([{"field": field, "host_provider": true}]))})))
}

/// The members of an object that are given: an unset member is absent on the wire, never null.
fn present(value: Json) -> Json {
    match value {
        Json::Object(members) => Json::Object(members.into_iter().filter(|(_, member)| !member.is_null()).collect()),
        other => other,
    }
}

/// The handlers of the tools, workflows and host subagents of one layer, by host member and position (none for an item without a handler:
/// no callback is registered, Rust answers its not-registered error when it is called).
fn primitive_handlers(hosts: &Hosts) -> Vec<(&'static str, Vec<Option<ToolHandler>>)> {
    vec![
''' + "".join(handlers) + '''    ]
}

/// The handler of the tool, workflow or host subagent at `index` of the host member `member` of one layer.
fn primitive_handler(hosts: &Hosts, member: &str, index: usize) -> Option<ToolHandler> {
    primitive_handlers(hosts).into_iter().find(|(name, _)| *name == member).and_then(|(_, handlers)| handlers.get(index).cloned().flatten())
}

/// The reserved callback, the handler-mask bit and the route of each function member one layer carries.
fn member_routes(hosts: &Hosts) -> Vec<(&'static str, Option<(u32, &'static str, Route)>)> {
    vec![
''' + "".join(routes) + '''    ]
}

/// The reserved callback, the handler-mask bit and the route of the function member `member` of one layer, when the layer carries it.
fn member_route(hosts: &Hosts, member: &str) -> Option<(u32, &'static str, Route)> {
    member_routes(hosts).into_iter().find(|(name, _)| *name == member).and_then(|(_, route)| route)
}

/// One host member Rust chose, and the layer that serves it.
#[derive(serde::Deserialize)]
struct ChosenMember {
    member: String,
    layer: usize,
}

/// One primitive Rust chose: its name, and the layer, member and position of the host's callable.
#[derive(serde::Deserialize)]
struct ChosenPrimitive {
    name: String,
    member: String,
    layer: usize,
    index: usize,
}

/// Adds the route of each tool and workflow Rust named, under its name, and returns the host subagents Rust named by name.
fn serve_primitives(chosen: Vec<ChosenPrimitive>, layers: &[Hosts], routes: &mut HashMap<String, Route>) -> BTreeMap<String, ToolHandler> {
    let mut hosted: BTreeMap<String, ToolHandler> = BTreeMap::new();
    for item in chosen {
        if let Some(handler) = primitive_handler(&layers[item.layer], &item.member, item.index) {
            if item.member == ''' + json.dumps(sub["name"]) + ''' {
                hosted.insert(item.name, handler);
            } else {
                routes.insert(item.name, handler.route());
            }
        }
    }
    hosted
}

/// Adds the route of each function or hook member Rust chose under its callback name, and returns the handler mask of those members.
fn serve_members(chosen: Vec<ChosenMember>, layers: &[Hosts], routes: &mut HashMap<String, Route>) -> u32 {
    let mut mask = 0;
    for item in chosen {
        if let Some((bit, callback, route)) = member_route(&layers[item.layer], &item.member) {
            routes.insert(callback.to_string(), route);
            mask |= bit;
        }
    }
    mask
}

/// Reports the host members of each layer to `agent.request.compose` and builds the table of handlers of the members Rust chose.
fn compose(request: Json, layers: &[Hosts]) -> Result<(Json, HashMap<String, Route>, u32), Error> {
    let described = layers.iter().map(layer_facts).collect::<Result<Vec<_>, _>>()?;
    let composed: Json = native_call("agent.request.compose", &encode(&serde_json::json!({"request": request, "host": {"layers": described}}))?)?;
    let mut routes: HashMap<String, Route> = HashMap::new();
    let hosted = serve_primitives(decode(composed["host_primitives"].clone())?, layers, &mut routes);
    routes.insert(''' + json.dumps(sub["callback"]) + '''.to_string(), ToolHandler::selected(hosted, subagent_name, "subagent"));
    let mask = serve_members(decode(composed["host_members"].clone())?, layers, &mut routes);
    Ok((composed["request"].clone(), routes, mask))
}

'''

    def agent_class_rs(self) -> str:
        c = self.d["classes"]["Agent"]
        run = self.d["runtime"]["agent"]["run"]
        stream = self.d["runtime"]["agent"]["stream"]
        sessions = self.d["runtime"]["agent"]["sessions"]
        validate = next((m for m in c["methods"] if m["name"] == "validate"), None)
        prompt_key = next(m["params"][0]["key"] for m in c["methods"] if m["name"] == "run")
        out = [self.value_struct(c), self.value_new(c), self.hosts_fn(c["members"]), self.members_wire_fn(c["members"])]
        out.append(f'''    /// The agent's members, the per-run options and the prompt as Rust's request for one run (`agent.request.layer`).
    pub(crate) fn request_for(&self, prompt: Option<String>, request: &AgentRunRequest) -> Result<(Json, [Hosts; 2]), Error> {{
        let hosts = [self.hosts(), request.hosts()];
        let fixed = match prompt {{
            Some(prompt) => serde_json::json!({{{json.dumps(prompt_key)}: prompt}}),
            None => Json::Null,
        }};
        let merged = layered(request.wire()?, self.wire()?, fixed)?;
        Ok((merged, hosts))
    }}

    /// The agent's own members as Rust's request for them: one layer through `agent.request.layer`, as every SDK sends it.
    pub(crate) fn own_request(&self) -> Result<Json, Error> {{
        let layers = serde_json::json!({{"layers": [self.wire()?]}});
        Ok(native_call(crate::ops::AGENT_REQUEST_LAYER, &encode(&layers)?)?["request"].take())
    }}

    /// The agent composed as a run composes it, without per-run options and prompt, and the handle of its functions, which Rust keeps for the
    /// sessions of the one call that names them until its closed notice.
    fn session_parts(&self) -> Result<(Json, Held), Error> {{
        let (composed, routes, mask) = compose(self.own_request()?, &[self.hosts()])?;
        let session = Session::new(routes, None, true, vec![{json.dumps(sessions["closed_notice"])}.to_string()]);
        let opened = open_retained(ish_core::ffi::{sessions["entry"]}, &encode(&serde_json::json!({{"handlers": mask}}))?, session, 0)?;
        Ok((composed, Held::of_subject(handle_in(&opened)?, "handle")))
    }}

    pub(crate) fn run_impl(&self, prompt: Option<String>, request: AgentRunRequest, cancel: Option<&Cancellation>, allow_async: bool) -> Result<AgentRunResponse, Error> {{
        let (merged, hosts) = self.request_for(prompt, &request)?;
        let (composed, routes, mask) = compose(merged, &hosts)?;
        decode(run_entry_call({json.dumps(run["entry"])}, composed, None, routes, cancel, allow_async, mask)?)
    }}

    pub(crate) fn stream_impl(&self, prompt: Option<String>, request: AgentRunRequest, cancel: Option<&Cancellation>, allow_async: bool) -> Result<AgentStream, Error> {{
        let opened = native_call({json.dumps(stream["op"])}, &encode(&serde_json::json!({{}}))?)?;
        let id = handle_of(opened.get("stream").and_then(Json::as_str).map(str::to_string))?;
        // The handle is held from here on: anything that fails before the stream is returned drops it, which releases it to Rust (`handle.release`).
        let stream = Held::of_subject(id.clone(), "stream");
        let (merged, hosts) = self.request_for(prompt, &request)?;
        let (mut composed, routes, mask) = compose(merged, &hosts)?;
        composed["stream_handle"] = Json::String(id);
        let session = Session::new(routes, None, allow_async, Vec::new());
        let receiver = spawn_entry({json.dumps(stream["entry"])}, &encode(&composed)?, &session, cancel, 0, call_mask(mask, allow_async))?;
        Ok(AgentStream::start(stream, session, receiver))
    }}

''')
        # The run's asynchronous form runs under a token of its own that the caller's Cancellation and dropping the future cancel; the
        # stream's runs under the caller's Cancellation, as its blocking form does (the run outlives the call that opens the stream, and
        # dropping the stream releases its handle, which ends the run).
        asynchronous = {
            "run": "cancellable(cancel.as_ref(), move |cancel| this.run_impl(Some(prompt), request, cancel, true)).await",
            "stream": "blocking(move || this.stream_impl(Some(prompt), request, cancel.as_ref(), true)).await",
        }
        for form, impl, ret in (("run", "run_impl", "AgentRunResponse"), ("stream", "stream_impl", "AgentStream")):
            out.append(f'''    /// {"Runs" if form == "run" else "Starts a stream of"} the agent on `prompt`.
    pub fn {form}(&self, prompt: impl Into<String>) -> Result<{ret}, Error> {{
        self.{form}_with(prompt, AgentRunRequest::new())
    }}

    /// `{form}` with per-run options: what the request sets overrides the agent for this run only.
    pub fn {form}_with(&self, prompt: impl Into<String>, request: AgentRunRequest) -> Result<{ret}, Error> {{
        let cancel = request.cancellation.clone();
        self.{impl}(Some(prompt.into()), request, cancel.as_ref(), false)
    }}

    /// The asynchronous variant of `{form}`.
    pub async fn {form}_async(&self, prompt: impl Into<String>) -> Result<{ret}, Error> {{
        self.{form}_with_async(prompt, AgentRunRequest::new()).await
    }}

    /// The asynchronous variant of `{form}_with`.
    pub async fn {form}_with_async(&self, prompt: impl Into<String>, request: AgentRunRequest) -> Result<{ret}, Error> {{
        let (this, prompt) = (self.clone(), prompt.into());
        let cancel = request.cancellation.clone();
        {asynchronous[form]}
    }}

''')
        if validate:
            out.append(f'''    /// Checks the agent's members early (`{validate["call"]["op"]}`): Rust refuses what a run would refuse.
    pub fn validate(&self) -> Result<(), Error> {{
        let merged = self.own_request()?;
        native_call({json.dumps(validate["call"]["op"])}, &encode(&serde_json::json!({{{json.dumps(validate["call"]["members_key"])}: merged}}))?).map(|_| ())
    }}

    /// The asynchronous variant of `validate`.
    pub async fn validate_async(&self) -> Result<(), Error> {{
        let this = self.clone();
        blocking(move || this.validate()).await
    }}

''')
        for m in c["methods"]:
            if m["call"]["kind"] == "self_request" and m["call"]["op"].startswith("session."):
                out.append(self.method_rs(c, m))
        out.append("}\n\n")
        return "".join(out)

    def agent_stream_rs(self) -> str:
        return '''/// One Rust pull stream of an agent run: synchronous iteration, asynchronous iteration (`next_async`), `result` and `close`.
#[derive(Clone)]
pub struct AgentStream {
    stream: Arc<Held>,
    _session: Arc<Session>,
    _done: Arc<Mutex<Option<std::sync::mpsc::Receiver<String>>>>,
    pulls: Arc<Pulls>,
    pending: Arc<Mutex<Option<Pending>>>,
    /// The loop over the stream reached its end or surfaced a pull's error (and closed the stream): it yields nothing more.
    ended: Arc<std::sync::atomic::AtomicBool>,
}

impl std::fmt::Debug for AgentStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AgentStream")
    }
}

impl AgentStream {
    /// The stream of a session turn over a handle Rust already started: the pull side only (no run is composed or started here).
    pub(crate) fn opened(handle: String) -> AgentStream {
        AgentStream { stream: Arc::new(Held::of_subject(handle, "stream")), _session: Session::new(HashMap::new(), None, false, Vec::new()), _done: Arc::new(Mutex::new(None)), pulls: Pulls::new("agent.stream.advance"), pending: Arc::new(Mutex::new(None)), ended: Arc::new(std::sync::atomic::AtomicBool::new(false)) }
    }

    pub(crate) fn start(stream: Held, session: Arc<Session>, receiver: std::sync::mpsc::Receiver<String>) -> AgentStream {
        AgentStream { stream: Arc::new(stream), _session: session, _done: Arc::new(Mutex::new(Some(receiver))), pulls: Pulls::new("agent.stream.advance"), pending: Arc::new(Mutex::new(None)), ended: Arc::new(std::sync::atomic::AtomicBool::new(false)) }
    }

    /// The native handle of the stream (the conformance runner closes it behind the stream's back).
    pub(crate) fn native_handle(&self) -> Result<String, Error> {
        self.stream.id()
    }

    /// Takes the next event; None at the end (`agent.stream.advance`).
    #[allow(clippy::should_implement_trait)]
    pub fn next(&self) -> Result<Option<StreamEvent>, Error> {
        self.next_with(AgentStreamAdvanceRequest::new())
    }

    /// The asynchronous variant of `next`. The pull in flight holds the stream's id, never the stream's handle: a stream dropped while it runs
    /// is released at once, and Rust ends the pull. Dropping this future (a timeout, `select!`) loses no event: the next pull takes it.
    pub async fn next_async(&self) -> Result<Option<StreamEvent>, Error> {
        self.next_with_async(AgentStreamAdvanceRequest::new()).await
    }

    /// `next` with its options: cancelling the call (`cancellation`) ends only the wait.
    /// The stream fills the other members (`stream`, `after`, `demanded`): what is given there is ignored.
    pub fn next_with(&self, request: AgentStreamAdvanceRequest) -> Result<Option<StreamEvent>, Error> {
        self.read(self.pulls.next(&self.stream.id()?, request.cancellation.as_ref()))
    }

    /// The asynchronous variant of `next_with`.
    pub async fn next_with_async(&self, request: AgentStreamAdvanceRequest) -> Result<Option<StreamEvent>, Error> {
        self.read(self.pulls.next_async(self.stream.id()?, request.cancellation).await)
    }

    /// An event as it is handed out: the end of the stream releases what the call held.
    fn read(&self, pulled: Result<Option<StreamEvent>, Error>) -> Result<Option<StreamEvent>, Error> {
        matches!(pulled, Ok(None)).then(|| self._session.end());
        pulled
    }

    /// The run's response for the stream `id` (`agent.stream.result`).
    fn outcome(id: &str, session: &Session) -> Result<AgentRunResponse, Error> {
        // Only a result that was delivered ends the call: a failure (stream_not_finished while the run goes on) leaves the session in place.
        let response = native_call("agent.stream.result", &encode(&serde_json::json!({"stream": id}))?).map_err(|error| error.with_cause(session))?;
        session.end();
        decode(response)
    }

    /// Waits for the run and returns its response; before the end of the stream it fails with Rust's `stream_not_finished` error (`agent.stream.result`).
    pub fn result(&self) -> Result<AgentRunResponse, Error> {
        AgentStream::outcome(&self.stream.id()?, &self._session)
    }

    /// The asynchronous variant of `result`; like a pull in flight, it holds the stream's id and its call only.
    pub async fn result_async(&self) -> Result<AgentRunResponse, Error> {
        let (id, session) = (self.stream.id()?, Arc::clone(&self._session));
        blocking(move || AgentStream::outcome(&id, &session)).await
    }

    /// Adds `n` to the stream's outstanding demand (`agent.stream.demand`).
    pub fn demand(&self, n: i64) -> Result<AgentStreamDemandResponse, Error> {
        let id = self.stream.id()?;
        decode(native_call("agent.stream.demand", &encode(&serde_json::json!({"stream": id, "n": n}))?)?)
    }

    /// The asynchronous variant of `demand`.
    pub async fn demand_async(&self, n: i64) -> Result<AgentStreamDemandResponse, Error> {
        let this = self.clone();
        blocking(move || this.demand(n)).await
    }

    /// Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent.
    pub fn close(&self) -> Result<(), Error> {
        let stop = match self.stream.open_id() {
            Some(id) => native_call("agent.stream.close", &encode(&serde_json::json!({"stream": id}))?).map(|_| ()),
            None => Ok(()),
        };
        let release = self.stream.close();
        self._session.end();
        stop.and(release)
    }

    /// The asynchronous variant of `close`.
    pub async fn close_async(&self) -> Result<(), Error> {
        let this = self.clone();
        blocking(move || this.close()).await
    }
}

impl AgentStream {
    /// One step of the loop over the stream: the next event; the end, or a pull that failed (surfaced once, and the stream is
    /// closed at once), ends the loop.
    fn loop_next(&self) -> Option<Result<StreamEvent, Error>> {
        if self.ended.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        let pulled = AgentStream::next(self);
        if pulled.is_err() {
            let _ = self.close();
        }
        self.ended.fetch_or(!matches!(pulled, Ok(Some(_))), std::sync::atomic::Ordering::SeqCst);
        pulled.transpose()
    }

    /// The asynchronous variant of `loop_next`.
    async fn loop_next_async(self) -> Option<Result<StreamEvent, Error>> {
        if self.ended.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        let pulled = self.next_async().await;
        if pulled.is_err() {
            let _ = self.close_async().await;
        }
        self.ended.fetch_or(!matches!(pulled, Ok(Some(_))), std::sync::atomic::Ordering::SeqCst);
        pulled.transpose()
    }
}

impl Iterator for AgentStream {
    type Item = Result<StreamEvent, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.loop_next()
    }
}

/// Asynchronous iteration: the stream is a `futures::Stream` of the same events.
impl futures::Stream for AgentStream {
    type Item = Result<StreamEvent, Error>;

    fn poll_next(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let mut slot = held(&this.pending);
        let pull = slot.get_or_insert_with(|| {
            // The pull holds the stream's handle and call, never `pending` itself: a stream dropped while a pull is in flight is released.
            let stream = AgentStream { pending: Arc::new(Mutex::new(None)), ..this.clone() };
            Box::pin(stream.loop_next_async())
        });
        let polled = pull.as_mut().poll(cx);
        if polled.is_ready() {
            *slot = None;
        }
        // a pull that outlived the stream's close delivers nothing: the loop ends
        match polled {
            std::task::Poll::Ready(Some(Ok(_))) if this.stream.open_id().is_none() => {
                this.ended.store(true, std::sync::atomic::Ordering::SeqCst);
                std::task::Poll::Ready(None)
            }
            polled => polled,
        }
    }
}

type Pending = std::pin::Pin<Box<dyn std::future::Future<Output = Option<Result<StreamEvent, Error>>> + Send>>;
'''

    def session_events_rs(self) -> str:
        c = self.d["classes"]["SessionEventStream"]
        advance = next(m for m in c["methods"] if m["name"] == "next")
        op = advance["call"]["op"]
        item = self.rty(advance["result"]["type"])
        ignored = ", ".join(f"`{f['key']}`" for f in self.T[advance["request"]]["fields"] if f["key"])
        return f'''
{doc(c["doc"])}#[derive(Clone)]
pub struct SessionEventStream {{
    stream: Arc<Held>,
    pulls: Arc<Pulls>,
    pending: Arc<Mutex<Option<PendingEvent>>>,
    /// The loop over the stream reached its end or surfaced a pull's error (and closed the stream): it yields nothing more.
    ended: Arc<std::sync::atomic::AtomicBool>,
}}

impl std::fmt::Debug for SessionEventStream {{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{
        f.write_str("SessionEventStream")
    }}
}}

impl SessionEventStream {{
    /// The stream over a handle Rust already made (the answer of `AgentSession.events`).
    pub(crate) fn opened(handle: String) -> SessionEventStream {{
        SessionEventStream {{ stream: Arc::new(Held::of_subject(handle, "stream")), pulls: Pulls::new({json.dumps(op)}), pending: Arc::new(Mutex::new(None)), ended: Arc::new(std::sync::atomic::AtomicBool::new(false)) }}
    }}

    /// The native handle of the stream.
    pub(crate) fn handle_id(&self) -> Result<String, Error> {{
        self.stream.id()
    }}

    /// Takes the next event (`{op}`); None once the session is closed.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&self) -> Result<Option<{item}>, Error> {{
        self.next_with({advance["request"]}::new())
    }}

    /// The asynchronous variant of `next`. The pull in flight holds the stream's id, never the stream's handle: a stream dropped while it runs
    /// is released at once, and Rust ends the pull. Dropping this future (a timeout, `select!`) loses no event: the next pull takes it.
    pub async fn next_async(&self) -> Result<Option<{item}>, Error> {{
        self.next_with_async({advance["request"]}::new()).await
    }}

    /// `next` with its options: cancelling the call (`cancellation`) ends only the wait.
    /// The stream fills the other members ({ignored}): what is given there is ignored.
    pub fn next_with(&self, request: {advance["request"]}) -> Result<Option<{item}>, Error> {{
        self.pulls.next(&self.stream.id()?, request.cancellation.as_ref())
    }}

    /// The asynchronous variant of `next_with`.
    pub async fn next_with_async(&self, request: {advance["request"]}) -> Result<Option<{item}>, Error> {{
        self.pulls.next_async(self.stream.id()?, request.cancellation).await
    }}

    /// Releases the stream (`handle.close`). Idempotent.
    pub fn close(&self) -> Result<(), Error> {{
        self.stream.close()
    }}

    /// The asynchronous variant of `close`.
    pub async fn close_async(&self) -> Result<(), Error> {{
        let this = self.clone();
        blocking(move || this.close()).await
    }}
}}

impl SessionEventStream {{
    /// One step of the loop over the stream: the next event; the end, or a pull that failed (surfaced once, and the stream is
    /// closed at once), ends the loop.
    fn loop_next(&self) -> Option<Result<{item}, Error>> {{
        if self.ended.load(std::sync::atomic::Ordering::SeqCst) {{
            return None;
        }}
        let pulled = SessionEventStream::next(self);
        if pulled.is_err() {{
            let _ = self.close();
        }}
        self.ended.fetch_or(!matches!(pulled, Ok(Some(_))), std::sync::atomic::Ordering::SeqCst);
        pulled.transpose()
    }}

    /// The asynchronous variant of `loop_next`.
    async fn loop_next_async(self) -> Option<Result<{item}, Error>> {{
        if self.ended.load(std::sync::atomic::Ordering::SeqCst) {{
            return None;
        }}
        let pulled = self.next_async().await;
        if pulled.is_err() {{
            let _ = self.close_async().await;
        }}
        self.ended.fetch_or(!matches!(pulled, Ok(Some(_))), std::sync::atomic::Ordering::SeqCst);
        pulled.transpose()
    }}
}}

impl Iterator for SessionEventStream {{
    type Item = Result<{item}, Error>;

    fn next(&mut self) -> Option<Self::Item> {{
        self.loop_next()
    }}
}}

/// Asynchronous iteration: the stream is a `futures::Stream` of the same events.
impl futures::Stream for SessionEventStream {{
    type Item = Result<{item}, Error>;

    fn poll_next(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {{
        let this = self.get_mut();
        let mut slot = held(&this.pending);
        let pull = slot.get_or_insert_with(|| {{
            // The pull holds the stream's handle, never `pending` itself: a stream dropped while a pull is in flight is released.
            let stream = SessionEventStream {{ pending: Arc::new(Mutex::new(None)), ..this.clone() }};
            Box::pin(stream.loop_next_async())
        }});
        let polled = pull.as_mut().poll(cx);
        if polled.is_ready() {{
            *slot = None;
        }}
        // a pull that outlived the stream's close delivers nothing: the loop ends
        match polled {{
            std::task::Poll::Ready(Some(Ok(_))) if this.stream.open_id().is_none() => {{
                this.ended.store(true, std::sync::atomic::Ordering::SeqCst);
                std::task::Poll::Ready(None)
            }}
            polled => polled,
        }}
    }}
}}

type PendingEvent = std::pin::Pin<Box<dyn std::future::Future<Output = Option<Result<{item}, Error>>> + Send>>;
'''
