"""Rust emitter: the reference implementation of the one SDK description (sdks/generator/describe/api.json).

Emits the crate `ish-harness` (crates/ish-harness/src): a typed public API over the ish-core operation dispatcher, in
process, no C ABI and no client (rule 1). Everything is derived from the description; the runtime text in emit/rust/runtime.rs is
the Rust form of the description's runtime section (codec, completion session, cancellation bridge). Python stdlib only.

Layout: `types` (the public data types), `errors` (the error enum and its classes) and the top-level classes are the public
namespaces (rule 15); `wire` (types only the internal layer names), `handlers` and `runtime` are crate-private.
"""

from __future__ import annotations

import copy
import json
from pathlib import Path

from rust_agent import AgentMixin
from rust_classes import ClassesMixin
from rust_types import TypesMixin
from rust_util import BANNER, FUNCTIONS, doc, ident, pascal_words, snake_words
from rust_values import ValuesMixin

HERE = Path(__file__).resolve().parent


class Emitter(TypesMixin, ClassesMixin, ValuesMixin, AgentMixin):
    def __init__(self, d: dict):
        self.d = d
        self.T = copy.deepcopy(d["types"])
        self.add_host_options()
        self.ops = d["operations"]
        self.recursive = self._recursive()

    def add_host_options(self) -> None:
        """A request type carries the host options of the methods that take it (cancellation, optional functions): the `_with` forms read them there."""
        for c in self.d["classes"].values():
            for m in c.get("methods", []) + c.get("internal_methods", []):
                t = self.T.get(m["request"] or "")
                if t is None:
                    continue
                for o in m["options"]["host"]:
                    if any(f["name"] == o["name"] for f in t["fields"]):
                        continue
                    host = {"kind": o["kind"], **{k: v for k, v in o.items() if k in ("signature", "handler", "reserved")}}
                    t["fields"].append({"key": o["name"], "name": o["name"], "type": {"k": "json"}, "required": False, "nullable": False,
                                        "doc": "", "plain": True, "host": host, "hidden": True})

    # ---- handlers ----
    def handlers_rs(self) -> str:
        kinds = self.d["runtime"]["handlers"]["kinds"]
        out = [BANNER, "#![allow(clippy::all, missing_docs, dead_code, unused_imports)]\n\nuse crate::errors::{decode_failed, encode_failed, Error};\nuse crate::runtime::{decode, encode_value, read_member, require, Cancellation, Json, ModelChunks, Route, Work};\nuse crate::types::*;\nuse crate::wire::*;\nuse serde::Serialize;\nuse serde_json::Map;\nuse std::collections::BTreeMap;\nuse std::future::Future;\nuse std::sync::Arc;\n\n"]

        def pty(t):
            if t is None:
                return "()"
            return "ModelChunks" if t["k"] == "chunk_sink" else self.rty(t)

        for kind, h in kinds.items():
            n = pascal_words(kind) + "Handler"
            params = [(ident(p["name"]), pty(p["type"])) for p in h["params"]]
            ret = pty(h["returns"])
            sig_owned = ", ".join([t for _, t in params] + ["Option<&Cancellation>"])
            args_owned = ", ".join(f"{p}: {t}" for p, t in params)
            fn_ty = f"dyn Fn({sig_owned}) -> Result<{ret}, Error> + Send + Sync"
            fut_ty = f"dyn Fn({sig_owned}) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<{ret}, Error>> + Send>> + Send + Sync"
            to_json = "Ok(Json::Null)" if ret == "()" else "serde_json::to_value(value).map_err(encode_failed)"
            out.append(doc(h["doc"]))
            out.append(f"#[derive(Clone)]\npub enum {n} {{\n    Blocking(Arc<{fn_ty}>),\n    Async(Arc<{fut_ty}>),\n}}\n\n"
                       f"impl std::fmt::Debug for {n} {{\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n        f.write_str(match self {{\n            {n}::Blocking(_) => \"{n}::Blocking\",\n            {n}::Async(_) => \"{n}::Async\",\n        }})\n    }}\n}}\n\n")
            out.append(f"impl {n} {{\n    /// A handler that runs to completion on the calling worker.\n    pub fn blocking<F>(run: F) -> Self\n    where\n        F: Fn({sig_owned}) -> Result<{ret}, Error> + Send + Sync + 'static,\n    {{\n        {n}::Blocking(Arc::new(run))\n    }}\n\n"
                       f"    /// An asynchronous handler (usable with the async forms of the calls).\n    pub fn asynchronous<F, Fut>(run: F) -> Self\n    where\n        F: Fn({sig_owned}) -> Fut + Send + Sync + 'static,\n        Fut: std::future::Future<Output = Result<{ret}, Error>> + Send + 'static,\n    {{\n        {n}::Async(Arc::new(move |{', '.join(f'{p}' for p, _ in params + [('cancel', '')])}| Box::pin(run({', '.join(p for p, _ in params + [('cancel', '')])}))))\n    }}\n\n")
            call_args = ", ".join([p for p, _ in params] + ["cancel"])
            out.append(f"    #[allow(dead_code)]\n    pub(crate) fn work(&self, {args_owned}{', ' if params else ''}cancel: Option<&Cancellation>) -> Work {{\n        match self {{\n"
                       f"            {n}::Blocking(f) => Work::Ready(f({call_args}).and_then(|{'value' if ret != '()' else '_value'}| {to_json})),\n"
                       f"            {n}::Async(f) => {{\n                let f = Arc::clone(f);\n                let cancel = cancel.cloned();\n                Work::Pending(Box::new(move || {{\n                    let cancel = cancel.as_ref();\n                    let future = f({call_args});\n                    Box::pin(async move {{ future.await.and_then(|{'value' if ret != '()' else '_value'}| {to_json}) }})\n                }}))\n            }}\n        }}\n    }}\n}}\n\n")
            # route: how a request's arguments become the handler's parameters
            if kind == "tool":
                body = "self.work(name.to_string(), args, cancel)"
            elif kind == "model":
                body = "crate::runtime::json_args(args).map_or_else(|e| Work::Ready(Err(e)), |request| self.work(request, ModelChunks { id }, cancel))"
            elif kind == "storage_close":
                body = "{ let _ = args; self.work(cancel) }"
            elif h["params"] and h["params"][0]["type"]["k"] == "json":
                body = "self.work(args, cancel)"
            else:
                body = "crate::runtime::json_args(args).map_or_else(|e| Work::Ready(Err(e)), |request| self.work(request, cancel))"
            out.append(f"impl {n} {{\n    #[allow(dead_code)]\n    pub(crate) fn route(self) -> Route {{\n        Arc::new(move |name, args, cancel, id| {{\n            let _ = (name, id);\n            {body}\n        }})\n    }}\n}}\n\n")
        out.append("""impl ToolHandler {
    /// A route serving every callback name from a table of handlers (a name not in the table is not registered).
    pub(crate) fn table(map: BTreeMap<String, ToolHandler>) -> Route {
        Arc::new(move |name, args, cancel, _id| {
            map.get(name).ok_or_else(|| require("handler", "not_registered", Some(name))).map_or_else(|e| Work::Ready(Err(e)), |handler| handler.work(name.to_string(), args, cancel))
        })
    }

    /// A route for one reserved callback name whose requests pick the handler by the member `field` of their arguments.
    pub(crate) fn selected(map: BTreeMap<String, ToolHandler>, field: &'static str, subject: &'static str) -> Route {
        Arc::new(move |_name, args, cancel, _id| {
            let key = read_member(&args, field);
            let found = key.as_ref().and_then(|name| map.get(name));
            match (found, key) {
                (Some(handler), Some(key)) => handler.work(key, args, cancel),
                (_, key) => Work::Ready(Err(require(subject, "not_registered", key.as_deref()))),
            }
        })
    }
}

""")

        out.append(self.function_wrappers())
        return "".join(out)

    def function_wrappers(self) -> str:
        """The public functions (runtime.functions) wrapped into the internal handlers Rust's callbacks run."""
        return """/// The arguments of a tool call: a JSON object (Rust refuses anything else before it reaches a host function).
fn arguments(value: Json) -> Result<Map<String, Json>, Error> {
    match value {
        Json::Object(members) => Ok(members),
        other => Err(decode_failed(format!("tool arguments are not an object: {other}"))),
    }
}

fn given(cancel: Option<&Cancellation>) -> Cancellation {
    cancel.cloned().unwrap_or_default()
}

pub(crate) fn tool_function<R: Serialize + 'static>(function: impl Fn(Map<String, Json>, Cancellation) -> Result<R, Error> + Send + Sync + 'static) -> ToolHandler {
    ToolHandler::blocking(move |_name, args, cancel| encode_value(&function(arguments(args)?, given(cancel))?))
}

pub(crate) fn tool_function_async<R: Serialize + 'static, Fut: Future<Output = Result<R, Error>> + Send + 'static>(function: impl Fn(Map<String, Json>, Cancellation) -> Fut + Send + Sync + 'static) -> ToolHandler {
    ToolHandler::asynchronous(move |_name, args, cancel| {
        let future = arguments(args).map(|args| function(args, given(cancel)));
        async move { encode_value(&future?.await?) }
    })
}

pub(crate) fn event_function(function: impl Fn(StreamEvent) -> Result<(), Error> + Send + Sync + 'static) -> StreamHandler {
    StreamHandler::blocking(move |event, _cancel| function(decode(Json::Object(event.into_iter().collect()))?))
}

pub(crate) fn lifecycle_function<R: Serialize + 'static>(function: impl Fn(LifecycleRequest) -> Result<R, Error> + Send + Sync + 'static) -> LifecycleHandler {
    LifecycleHandler::blocking(move |request, _cancel| encode_value(&function(request)?))
}

pub(crate) fn model_function(function: impl Fn(HostModelRequest, ModelChunks) -> Result<ModelResponse, Error> + Send + Sync + 'static) -> ModelHandler {
    ModelHandler::blocking(move |request, chunks, _cancel| function(request, chunks))
}

pub(crate) fn model_function_async<Fut: Future<Output = Result<ModelResponse, Error>> + Send + 'static>(function: impl Fn(HostModelRequest, ModelChunks) -> Fut + Send + Sync + 'static) -> ModelHandler {
    ModelHandler::asynchronous(move |request, chunks, _cancel| function(request, chunks))
}

pub(crate) fn policy_function<R: Serialize + 'static>(function: impl Fn(Json) -> Result<R, Error> + Send + Sync + 'static) -> PolicyDecisionHandler {
    PolicyDecisionHandler::blocking(move |request, _cancel| encode_value(&function(request)?))
}

pub(crate) fn storage_function<R: Serialize + 'static>(function: impl Fn(StorageRequest) -> Result<R, Error> + Send + Sync + 'static) -> StorageHandler {
    StorageHandler::blocking(move |request, _cancel| encode_value(&function(request)?))
}

pub(crate) fn storage_close_function(function: impl Fn() -> Result<(), Error> + Send + Sync + 'static) -> StorageCloseHandler {
    StorageCloseHandler::blocking(move |_cancel| function())
}
"""

    # ---- files ----
    def ops_rs(self) -> str:
        """The operation names the runtime asks Rust for, spelled outside the runtime (the runtime itself is operation-agnostic)."""
        used = {"HOST_STATE_REQUIRE": "host.state.require", "HANDLE_CLOSE": "handle.close"}
        missing = [v for v in used.values() if v not in self.ops]
        if missing:
            raise SystemExit(f"rust emitter: the runtime uses operations the ABI does not have: {missing}")
        rows = "".join(f"pub(crate) const {k}: &str = {json.dumps(v)};\n" for k, v in used.items())
        return BANNER + "//! The operation names the runtime asks Rust for.\n\n" + rows

    def conformance_rs(self) -> str:
        """The typed call of every operation, for the conformance runner: the payload becomes the SDK's request type and the typed answer comes back as JSON."""
        arms = []
        for m in self.d["operation_methods"]:
            if m["op"] == "agent.run":
                continue
            rq = self.ref(m["request"]) if m["request"] else "Json"
            rs = self.ref(m["response"]) if m["response"] else "Json"
            arms.append(f"        {json.dumps(m['op'])} => Some(typed::<{rq}, {rs}>(operation, payload)),\n")
        fields, applies = [], []
        old = {"subagents": "host_subagents", "persistence_hooks": "persistence", "on_event": "stream", "on_lifecycle": "lifecycle", "model_handler": "model",
               "async_model_handler": "async_model", "draft_model_handler": "draft_model", "policy_handler": "policy_decision", "on_tool_stage": "tool_stage"}
        for m in self.d["runtime"]["agent"]["members"]:
            n, runner = ident(m["name"]), old.get(m["name"], m["name"])
            if m["kind"] in ("tools", "subagents"):
                item = "Tool" if m["kind"] == "tools" else "Subagent"
                fields.append(f"    pub {runner}: Vec<HostTool>,\n")
                applies.append(f"        for host in handlers.{runner} {{\n            let mut value: {item} = if host.descriptor.is_null() {{ {item}::default() }} else {{ serde_json::from_value(host.descriptor).map_err(|error| Error::new(error.to_string(), Some(\"invalid_argument\"), None, None))? }};\n"
                               f"            value.function = Some(host.handler);\n            request.{n}.push(value);\n        }}\n")
            elif m["kind"] == "functions_by_name":
                fields.append(f"    pub {runner}: std::collections::BTreeMap<String, ToolHandler>,\n")
                applies.append(f"        request.{n} = handlers.{runner};\n")
            else:
                h = pascal_words(m["handler_kind"]) + "Handler"
                fields.append(f"    pub {runner}: Option<{h}>,\n")
                applies.append(f"        request.{n} = handlers.{runner};\n")
        attach = "".join(f"/// The {c['name']} over a handle the runner holds.\npub fn attach_{snake_words(c['name'])}(handle: impl Into<String>) -> {c['name']} {{\n    {c['name']}::opened(handle.into())\n}}\n\n"
                         f"/// The native handle of a {c['name']} (created now when it is not yet).\npub fn handle_of_{snake_words(c['name'])}(object: &{c['name']}) -> Result<String, Error> {{\n    object.handle_id()\n}}\n\n"
                         for c in self.class_list() if c["kind"] == "handle" and c["name"] not in ("Agent", "AgentStream") and c.get("handle_kind"))
        return (BANNER + """#![allow(clippy::all, missing_docs, dead_code, unused_imports)]
//! The typed call of every operation, for the conformance runner (not part of the public API): every request and response passes through the
//! SDK's own types.

use crate::agent::{Agent, AgentStream};
use crate::errors::Error;
use crate::handlers::*;
use crate::runtime::{decode, encode, encode_value, native_call, Cancellation, Json};
use crate::types::*;
use crate::classes::*;
use crate::values::*;
use crate::wire::*;

/// A host tool, workflow or subagent of a run: its descriptor as the runner holds it and the function that serves it.
pub struct HostTool {
    pub descriptor: Json,
    pub handler: ToolHandler,
}

/// What the runner's host gives one agent run.
#[derive(Default)]
pub struct AgentHandlers {
""" + "".join(fields) + """}

fn load(request: &mut AgentRunRequest, handlers: AgentHandlers) -> Result<(), Error> {
""" + "".join(applies) + """    Ok(())
}

""" + attach + "pub use crate::handlers::{" + ", ".join(sorted(pascal_words(k) + "Handler" for k in self.d["runtime"]["handlers"]["kinds"])) + "};\n" + """
/// One agent run with the handlers given.
pub fn agent_run(mut request: AgentRunRequest, handlers: AgentHandlers, cancel: Option<&Cancellation>, allow_async: bool) -> Result<AgentRunResponse, Error> {
    load(&mut request, handlers)?;
    Agent::new().run_impl(None, request, cancel, allow_async)
}

/// One agent run through the asynchronous form of the call.
pub async fn agent_run_async(mut request: AgentRunRequest, handlers: AgentHandlers) -> Result<AgentRunResponse, Error> {
    load(&mut request, handlers)?;
    crate::runtime::cancellable(None, move |cancel| Agent::new().run_impl(None, request, cancel, true)).await
}

/// A tool served by `handler`.
pub fn tool(name: &str, handler: ToolHandler) -> Tool {
    let mut tool = Tool::default().name(name);
    tool.function = Some(handler);
    tool
}

/// A subagent served by `handler`.
pub fn subagent(name: &str, handler: ToolHandler) -> Subagent {
    let mut subagent = Subagent::default().name(name);
    subagent.function = Some(handler);
    subagent
}

/// The native handle of a stream.
pub fn stream_handle(stream: &AgentStream) -> Result<String, Error> {
    stream.native_handle()
}

/// One agent stream with the handlers given.
pub fn agent_stream(mut request: AgentRunRequest, handlers: AgentHandlers, cancel: Option<&Cancellation>, allow_async: bool) -> Result<AgentStream, Error> {
    load(&mut request, handlers)?;
    Agent::new().stream_impl(None, request, cancel, allow_async)
}
""" + CONFORMANCE_SHIM + """
/// A payload the SDK's typed request cannot hold (a value of another JSON type than the member declares), and an operation the SDK has no
/// typed call for, go to Rust unchanged, so that Rust's own answer or refusal is observed.
pub fn raw(operation: &str, payload: &Json) -> Result<Json, Error> {
    native_call(operation, &encode(payload)?).and_then(|answer| decode::<Json>(answer))
}

/// The milliseconds Rust decides a `Cancellation::wait` of `timeout` seconds lasts (its invalid_argument error for a negative or non-finite one).
pub fn wait_milliseconds(timeout: Option<f64>) -> Result<u64, Error> {
    crate::runtime::wait_milliseconds(timeout)
}

fn typed<Q: serde::Serialize + serde::de::DeserializeOwned, R: serde::Serialize + serde::de::DeserializeOwned>(operation: &str, payload: Json) -> Result<Json, Error> {
    let request: Result<Q, ()> = serde_json::from_value(payload.clone()).map_err(|_| ());
    let Ok(request) = request else {
        return raw(operation, &payload);
    };
    let mut sent = encode_value(&request)?;
    // The handle ids the runner holds are not members of a typed request (a class fills them from its own handle): they pass through.
    if let (Some(members), Some(given)) = (sent.as_object_mut(), payload.as_object()) {
        for (key, value) in given {
            if key.ends_with("handle") || key.ends_with("handles") {
                members.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
    }
    let answer = native_call(operation, &encode(&sent)?)?;
    // The typed response must decode (its shape is checked); the answer handed back is Rust's own, with the handles a typed value never shows.
    let _checked: R = decode(answer.clone())?;
    Ok(answer)
}

/// The answer of the typed call of `operation`; None when the SDK has no typed call for it.
pub fn call(operation: &str, payload: Json) -> Option<Result<Json, Error>> {
    match operation {
""" + "".join(arms) + """        _ => None,
    }
}
""")

    def ref(self, name: str) -> str:
        return name

    def dispatch_rs(self) -> str:
        return (BANNER + """#![allow(clippy::all)]
//! Typed dispatch of the conformance runner: an operation name and a JSON payload become one typed call of the SDK and its typed response again as
//! JSON. The dispatch lives in the SDK crate (the request and response types are not all public); this file only names it.

pub use ish_harness::conformance::{call, raw};
""")

    def lib_rs(self) -> str:
        top = [n for n in self.d["namespaces"]["top"]]
        value_names = [n for n in top if n in self.value_class_names() and n != "Agent"]
        class_names = [n for n in top if n in self.d["classes"] and n not in value_names and n not in ("Agent", "AgentStream")]
        type_names = [n for n in top if n in self.T]
        return BANNER + f"""//! The ISH Harness Rust SDK: the typed public API over the Rust core, generated from the one SDK description
//! (sdks/generator/describe/api.json). It calls the core's operation dispatcher in-process; there is no C ABI layer and no client.
#![allow(clippy::all)]

mod agent;
mod classes;
#[doc(hidden)]
pub mod conformance;
mod handlers;
mod ops;
mod runtime;
mod values;
mod wire;
#[cfg(test)]
mod envelope_tests;
pub mod errors;
pub mod types;

pub use agent::{{Agent, AgentStream}};
pub use classes::{{{', '.join(sorted(class_names))}}};
pub use runtime::{{Cancellation, ModelChunks}};
pub use types::{{{', '.join(sorted(type_names))}}};
pub use values::{{{', '.join(sorted(value_names))}}};
"""


def _render_files(description: dict) -> dict[str, str]:
    e = Emitter(description)
    runtime = (HERE / "rust" / "runtime.rs").read_text(encoding="utf-8")
    return {
        "lib.rs": e.lib_rs(),
        "runtime.rs": BANNER + runtime.replace("%%BLOCKING_CALL_MASK%%", str(description["runtime"]["session"]["blocking_call_mask"])),
        "ops.rs": e.ops_rs(),
        "errors.rs": e.error_rs(),
        "types.rs": e.types_rs(),
        "wire.rs": e.wire_rs(),
        "handlers.rs": e.handlers_rs(),
        "classes.rs": e.classes_rs(),
        "conformance.rs": e.conformance_rs(),
        "values.rs": e.values_rs(),
        "agent.rs": e.agent_rs(),
    }


def render_files(description: dict) -> dict[str, str]:
    return _render_files(description)


CONFORMANCE_SHIM = r'''
/// A durable workflow the runner drives over a persistence handle it holds: the graph it is given as JSON is made through the operations, then run.
pub struct DurableWorkflow {
    handle: String,
}

fn routes_of(handlers: std::collections::BTreeMap<String, ToolHandler>) -> std::collections::HashMap<String, crate::runtime::Route> {
    handlers.into_iter().map(|(name, handler)| (name, handler.route())).collect()
}

impl DurableWorkflow {
    pub fn borrow(handle: impl Into<String>) -> DurableWorkflow {
        DurableWorkflow { handle: handle.into() }
    }

    fn make_graph(&self, graph: &Json) -> Result<String, Error> {
        let call = |operation: &str, payload: Json| native_call(operation, &encode(&payload)?);
        let mut created = serde_json::Map::new();
        for key in ["entry", "max_steps", "compensate_on_failure"] {
            if let Some(value) = graph.get(key) {
                created.insert(key.to_string(), value.clone());
            }
        }
        let id = crate::runtime::handle_in(&call("workflow.graph.create", Json::Object(created))?)?;
        let nodes = graph.get("nodes").and_then(Json::as_array).cloned().unwrap_or_default();
        for node in nodes {
            let mut payload = node.as_object().cloned().unwrap_or_default();
            if let Some(name) = payload.remove("id") {
                payload.insert("name".to_string(), name);
            }
            payload.insert("handle".to_string(), Json::String(id.clone()));
            call("workflow.graph.add_node", Json::Object(payload))?;
        }
        if let Some(edges) = graph.get("edges").and_then(Json::as_object) {
            for (source, targets) in edges {
                for target in targets.as_array().cloned().unwrap_or_default() {
                    call("workflow.graph.add_edge", serde_json::json!({"handle": id, "source": source, "target": target}))?;
                }
            }
        }
        Ok(id)
    }

    fn graph_run(&self, mut request: Json, handlers: std::collections::BTreeMap<String, ToolHandler>, fallback: Option<ToolHandler>, cancel: Option<&Cancellation>, allow_async: bool) -> Result<Json, Error> {
        let graph = request.as_object_mut().and_then(|members| members.remove("graph"));
        let made = match &graph {
            Some(graph) => Some(self.make_graph(graph)?),
            None => None,
        };
        if let Some(id) = &made {
            request["graph_handle"] = Json::String(id.clone());
        }
        request["handle"] = Json::String(self.handle.clone());
        request["registered_handlers"] = serde_json::json!(handlers.keys().collect::<Vec<_>>());
        let answer = crate::runtime::run_entry_call("ish_ffi_workflow_graph_run_completion", request, fallback.map(|handler| handler.route()), routes_of(handlers), cancel, allow_async, 0);
        if let Some(id) = made {
            let _ = native_call(crate::ops::HANDLE_CLOSE, &encode(&serde_json::json!({"handle": id}))?);
        }
        answer
    }

    pub fn run_graph(&self, request: Json, handlers: std::collections::BTreeMap<String, ToolHandler>, fallback: Option<ToolHandler>, cancel: Option<&Cancellation>) -> Result<Json, Error> {
        self.graph_run(request, handlers, fallback, cancel, false)
    }

    pub async fn run_graph_async(&self, request: Json, handlers: std::collections::BTreeMap<String, ToolHandler>, fallback: Option<ToolHandler>, cancel: Option<&Cancellation>) -> Result<Json, Error> {
        let this = DurableWorkflow { handle: self.handle.clone() };
        crate::runtime::cancellable(cancel, move |cancel| this.graph_run(request, handlers, fallback, cancel, true)).await
    }

    pub fn run_host_step(&self, mut request: Json, handler: ToolHandler, cancel: Option<&Cancellation>) -> Result<Json, Error> {
        request["handle"] = Json::String(self.handle.clone());
        let step = request.get("step_name").cloned().unwrap_or(Json::Null);
        request["registered_handlers"] = serde_json::json!([step]);
        crate::runtime::run_entry_call("ish_ffi_workflow_callback_step_run_completion", request, Some(handler.route()), std::collections::HashMap::new(), cancel, false, 0)
    }
}
'''
