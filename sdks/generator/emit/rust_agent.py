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
        over = []
        for m in self.agent_members():
            n = ident(m["name"])
            if m["kind"] == "tools":
                fields.append(f"    pub(crate) {n}: Option<Vec<Tool>>,\n")
                over.append(f"            {n}: self.{n}.laid(other.{n}),\n")
            elif m["kind"] == "subagents":
                fields.append(f"    pub(crate) {n}: Option<Vec<Subagent>>,\n")
                over.append(f"            {n}: self.{n}.laid(other.{n}),\n")
            elif m["kind"] == "functions_by_name":
                fields.append(f"    pub(crate) {n}: Option<BTreeMap<String, {FUNCTIONS[m['signature']]['handler']}>>,\n")
                over.append(f"            {n}: self.{n}.laid(other.{n}),\n")
            else:
                fields.append(f"    pub(crate) {n}: Option<{pascal_words(m['handler_kind'])}Handler>,\n")
                over.append(f"            {n}: self.{n}.laid(other.{n}),\n")
        return ("/// What the host provides to a run: the tools, workflows and subagents it serves and the callbacks it gave.\n#[derive(Clone, Default)]\npub(crate) struct Hosts {\n"
                + "".join(fields) + "}\n\n"
                "impl Hosts {\n    /// These hosts with the per-run ones laid over them: a member the run sets replaces the agent's.\n    pub(crate) fn over(self, other: Hosts) -> Hosts {\n        Hosts {\n"
                + "".join(over) + "        }\n    }\n}\n\n")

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
        mask_rows = "".join(f"        ({m['mask']}, {json.dumps(m['callback'])}, hosts.{ident(m['name'])}.as_ref().map(|h| h.clone().route())),\n"
                            for m in self.agent_members() if m.get("mask"))
        return self.hosts_struct() + '''/// The host primitives (tools, then workflows, then host subagents) as the facts `agent.request.compose` takes.
fn host_primitives(hosts: &Hosts) -> Result<Vec<Json>, Error> {
    let mut out = Vec::new();
    for (kind, tools) in [("tool", &hosts.tools), ("workflow", &hosts.workflows)] {
        for tool in tools.iter().flatten() {
            out.push(present(serde_json::json!({"kind": kind, "name": tool.name, "has_executor": tool.function.is_some(), "descriptor": tool.descriptor()?})));
        }
    }
    for subagent in hosts.subagents.iter().flatten() {
        out.push(present(serde_json::json!({"kind": "host_subagent", "name": subagent.name, "has_executor": subagent.function.is_some(), "descriptor": subagent.descriptor()?})));
    }
    Ok(out)
}

/// The members of an object that are given: an unset member is absent on the wire, never null.
fn present(value: Json) -> Json {
    match value {
        Json::Object(members) => Json::Object(members.into_iter().filter(|(_, member)| !member.is_null()).collect()),
        other => other,
    }
}

/// The model arguments the host provides itself.
fn model_arguments(hosts: &Hosts) -> Vec<Json> {
    [("model_provider", hosts.model_handler.is_some() || hosts.async_model_handler.is_some()), ("draft_model_provider", hosts.draft_model_handler.is_some())]
        .into_iter()
        .filter(|(_, given)| *given)
        .map(|(field, _)| serde_json::json!({"field": field, "host_provider": true}))
        .collect()
}

/// The host facts of `agent.request.compose`: what the host provides, never what to do with it.
fn host_facts(model_options: Json, hosts: &Hosts) -> Result<Json, Error> {
    let facts = [
        ("primitives", Json::Array(host_primitives(hosts)?)),
        ("persistence_hooks", serde_json::json!(hosts.persistence_hooks.iter().flat_map(|hooks| hooks.keys()).collect::<Vec<_>>())),
        ("model_arguments", Json::Array(model_arguments(hosts))),
        ("model_provider_options", model_options),
    ];
    Ok(Json::Object(facts.into_iter().filter(|(_, value)| !value.is_null()).map(|(key, value)| (key.to_string(), value)).collect()))
}

/// The routes of the host tools, workflows and host subagents, named in the order Rust's answer gives.
fn primitive_routes(hosts: &Hosts, order: &[String]) -> HashMap<String, Route> {
    let table = hosts.tools.iter().flatten().map(|t| t.function.clone()).chain(hosts.workflows.iter().flatten().map(|w| w.function.clone())).chain(hosts.subagents.iter().flatten().map(|s| s.function.clone()));
    let served = hosts.tools.iter().flatten().count() + hosts.workflows.iter().flatten().count();
    let table: Vec<Option<ToolHandler>> = table.collect();
    // a primitive without a handler has no callback registered: Rust answers its not-registered error when it is called
    let named: Vec<(bool, String, ToolHandler)> = order.iter().enumerate().filter_map(|(index, name)| table.get(index).and_then(|handler| handler.clone()).map(|handler| (index < served, name.clone(), handler))).collect();
    let mut routes: HashMap<String, Route> = named.iter().filter(|row| row.0).map(|row| (row.1.clone(), row.2.clone().route())).collect();
    let subagents: BTreeMap<String, ToolHandler> = named.iter().filter(|row| !row.0).map(|row| (row.1.clone(), row.2.clone())).collect();
    for (callback, route) in [
        (subagents.iter().next().map(|_| "__ish_host_subagent"), ToolHandler::selected(subagents, "subagent_name", "subagent")),
        (hosts.persistence_hooks.iter().flat_map(|hooks| hooks.keys()).next().map(|_| "__ish_host_persistence"), ToolHandler::selected(hosts.persistence_hooks.clone().into_iter().flatten().collect(), "hook", "host_persistence")),
    ] {
        if let Some(callback) = callback {
            routes.insert(callback.to_string(), route);
        }
    }
    routes
}

/// Adds the route of every handler the host gave and returns the handler mask of the call.
fn handler_routes(hosts: &Hosts, routes: &mut HashMap<String, Route>) -> u32 {
    let given: Vec<(u32, &str, Option<Route>)> = vec![
''' + mask_rows + '''    ];
    given.into_iter().filter_map(|(mask, callback, route)| route.map(|route| (mask, callback, route))).fold(0u32, |all, (mask, callback, route)| {
        routes.insert(callback.to_string(), route);
        all | mask
    })
}

/// Reports the host's facts to `agent.request.compose` and builds the table of handlers Rust's answer names.
fn compose(request: Json, hosts: &Hosts) -> Result<(Json, HashMap<String, Route>, u32), Error> {
    let options = request.get("model_config").cloned().unwrap_or(Json::Null);
    let composed: Json = native_call("agent.request.compose", &encode(&serde_json::json!({"request": request, "host": host_facts(options, hosts)?}))?)?;
    let order: Vec<String> = decode(composed["primitive_order"].clone())?;
    let mut routes = primitive_routes(hosts, &order);
    let mask = handler_routes(hosts, &mut routes);
    Ok((composed["request"].clone(), routes, mask))
}

'''

    def agent_class_rs(self) -> str:
        c = self.d["classes"]["Agent"]
        run = self.d["runtime"]["agent"]["run"]
        stream = self.d["runtime"]["agent"]["stream"]
        validate = next((m for m in c["methods"] if m["name"] == "validate"), None)
        prompt_key = next(m["params"][0]["key"] for m in c["methods"] if m["name"] == "run")
        out = [self.value_struct(c), self.value_new(c), self.hosts_fn(c["members"]), self.members_wire_fn(c["members"])]
        out.append(f'''    /// The agent's members, the per-run options and the prompt as Rust's request for one run (`agent.request.layer`).
    pub(crate) fn request_for(&self, prompt: Option<String>, request: &AgentRunRequest) -> Result<(Json, Hosts), Error> {{
        let hosts = self.hosts().over(request.hosts());
        let fixed = match prompt {{
            Some(prompt) => serde_json::json!({{{json.dumps(prompt_key)}: prompt}}),
            None => Json::Null,
        }};
        let merged = layered(request.wire()?, self.wire()?, fixed)?;
        Ok((merged, hosts))
    }}

    pub(crate) fn run_impl(&self, prompt: Option<String>, request: AgentRunRequest, cancel: Option<&Cancellation>, allow_async: bool) -> Result<AgentRunResponse, Error> {{
        let (merged, hosts) = self.request_for(prompt, &request)?;
        let (composed, routes, mask) = compose(merged, &hosts)?;
        decode(run_entry_call({json.dumps(run["entry"])}, composed, None, routes, cancel, allow_async, mask)?)
    }}

    pub(crate) fn stream_impl(&self, prompt: Option<String>, request: AgentRunRequest, cancel: Option<&Cancellation>, allow_async: bool) -> Result<AgentStream, Error> {{
        let opened = native_call({json.dumps(stream["op"])}, &encode(&serde_json::json!({{}}))?)?;
        let id = handle_of(opened.get("stream").and_then(Json::as_str).map(str::to_string))?;
        let (merged, hosts) = self.request_for(prompt, &request)?;
        let (mut composed, routes, mask) = compose(merged, &hosts)?;
        composed["stream_handle"] = Json::String(id.clone());
        let session = Session::new(routes, None, allow_async, Vec::new());
        let receiver = spawn_entry({json.dumps(stream["entry"])}, &encode(&composed)?, &session, cancel, 0, call_mask(mask, allow_async))?;
        Ok(AgentStream::start(id, session, receiver))
    }}

''')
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
        cancellable(cancel.as_ref(), move |cancel| this.{impl}(Some(prompt), request, cancel, true)).await
    }}

''')
        if validate:
            out.append(f'''    /// Checks the agent's members early (`{validate["call"]["op"]}`): Rust refuses what a run would refuse.
    pub fn validate(&self) -> Result<(), Error> {{
        let (merged, _) = self.request_for(None, &AgentRunRequest::new())?;
        native_call({json.dumps(validate["call"]["op"])}, &encode(&serde_json::json!({{{json.dumps(validate["call"]["members_key"])}: merged}}))?).map(|_| ())
    }}

    /// The asynchronous variant of `validate`.
    pub async fn validate_async(&self) -> Result<(), Error> {{
        let this = self.clone();
        blocking(move || this.validate()).await
    }}

''')
        out.append("}\n\n")
        return "".join(out)

    def agent_stream_rs(self) -> str:
        return '''/// One Rust pull stream of an agent run: synchronous iteration, asynchronous iteration (`next_async`), `result` and `close`.
#[derive(Clone)]
pub struct AgentStream {
    stream: Arc<Lazy>,
    _session: Arc<Session>,
    _done: Arc<Mutex<Option<std::sync::mpsc::Receiver<String>>>>,
    pending: Arc<Mutex<Option<Pending>>>,
}

impl std::fmt::Debug for AgentStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AgentStream")
    }
}

impl AgentStream {
    pub(crate) fn start(id: String, session: Arc<Session>, receiver: std::sync::mpsc::Receiver<String>) -> AgentStream {
        AgentStream { stream: Arc::new(Lazy::of_subject(id, "stream")), _session: session, _done: Arc::new(Mutex::new(Some(receiver))), pending: Arc::new(Mutex::new(None)) }
    }

    /// The native handle of the stream (the conformance runner closes it behind the stream's back).
    pub(crate) fn native_handle(&self) -> Result<String, Error> {
        self.stream.current()
    }

    /// Takes the next event; None at the end (`agent.stream.advance`).
    #[allow(clippy::should_implement_trait)]
    pub fn next(&self) -> Result<Option<StreamEvent>, Error> {
        let id = self.stream.current()?;
        let response = native_call("agent.stream.advance", &encode(&serde_json::json!({"stream": id}))?).map_err(|error| error.with_cause(&self._session));
        // The end of the stream (its last event or its error) releases what the call held.
        let event = response.as_ref().ok().and_then(|response| response.get("event")).filter(|event| !event.is_null()).cloned();
        if event.is_none() {
            self._session.end();
        }
        response?;
        event.map(decode).transpose()
    }

    /// The asynchronous variant of `next`.
    pub async fn next_async(&self) -> Result<Option<StreamEvent>, Error> {
        let this = self.clone();
        blocking(move || this.next()).await
    }

    /// Waits for the run and returns its response; before the end of the stream it fails with Rust's `stream_not_finished` error (`agent.stream.result`).
    pub fn result(&self) -> Result<AgentRunResponse, Error> {
        let id = self.stream.current()?;
        let response = native_call("agent.stream.result", &encode(&serde_json::json!({"stream": id}))?).map_err(|error| error.with_cause(&self._session));
        self._session.end();
        decode(response?)
    }

    /// The asynchronous variant of `result`.
    pub async fn result_async(&self) -> Result<AgentRunResponse, Error> {
        let this = self.clone();
        blocking(move || this.result()).await
    }

    /// Adds `n` to the stream's outstanding demand (`agent.stream.demand`); pulls with demanded true take one unit.
    pub fn demand(&self, n: i64) -> Result<AgentStreamDemandResponse, Error> {
        let id = self.stream.current()?;
        decode(native_call("agent.stream.demand", &encode(&serde_json::json!({"stream": id, "n": n}))?)?)
    }

    /// The asynchronous variant of `demand`.
    pub async fn demand_async(&self, n: i64) -> Result<AgentStreamDemandResponse, Error> {
        let this = self.clone();
        blocking(move || this.demand(n)).await
    }

    /// Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent.
    pub fn close(&self) -> Result<(), Error> {
        let stop = match self.stream.current() {
            Ok(id) => native_call("agent.stream.close", &encode(&serde_json::json!({"stream": id}))?).map(|_| ()),
            Err(_) => Ok(()),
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

impl Iterator for AgentStream {
    type Item = Result<StreamEvent, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        AgentStream::next(self).transpose()
    }
}

/// Asynchronous iteration: the stream is a `futures::Stream` of the same events.
impl futures::Stream for AgentStream {
    type Item = Result<StreamEvent, Error>;

    fn poll_next(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let mut slot = held(&this.pending);
        let pull = slot.get_or_insert_with(|| {
            let stream = this.clone();
            Box::pin(async move { stream.next_async().await.transpose() })
        });
        let polled = pull.as_mut().poll(cx);
        if polled.is_ready() {
            *slot = None;
        }
        polled
    }
}

type Pending = std::pin::Pin<Box<dyn std::future::Future<Output = Option<Result<StreamEvent, Error>>> + Send>>;
'''
