"""Rust emitter: the reference implementation of the one SDK description (sdks/generator/describe/api.json).

Emits the crate `ish-harness` (crates/ish-harness/src): a typed public API over the ish-core operation dispatcher, in
process, no C ABI and no client (rule 1). Everything is derived from the description; the runtime text in emit/rust/runtime.rs is
the Rust form of the description's runtime section (codec, completion session, cancellation bridge). Python stdlib only.

Layout: `types` (the public data types), `errors` (the error enum and its classes) and the top-level classes are the public
namespaces (rule 15); `wire` (types only the internal layer names), `handlers` and `runtime` are crate-private.
"""

from __future__ import annotations

import json
from pathlib import Path

from build import ValueProjection
from rust_agent import AgentMixin
from rust_classes import ClassesMixin
from rust_types import TypesMixin
from rust_util import BANNER, FUNCTIONS, doc, ident, pascal_words, snake_words
from rust_values import ValuesMixin

HERE = Path(__file__).resolve().parent


class Emitter(TypesMixin, ClassesMixin, ValuesMixin, AgentMixin):
    def __init__(self, d: dict):
        projection = ValueProjection(d)
        self.d, self.T = projection.d, projection.T
        self.ops = d["operations"]
        self.recursive = self._recursive()

    # ---- handlers ----
    def handlers_rs(self) -> str:
        kinds = self.d["runtime"]["handlers"]["kinds"]
        out = [BANNER, "#![allow(clippy::all, missing_docs, dead_code, unused_imports)]\n\nuse crate::errors::{decode_failed, encode_failed, Error};\nuse crate::runtime::{decode, encode_value, require, Cancellation, Json, ModelChunks, Route, Work};\nuse crate::types::*;\nuse crate::wire::*;\nuse serde::Serialize;\nuse serde_json::Map;\nuse std::collections::{BTreeMap, HashMap};\nuse std::future::Future;\nuse std::sync::Arc;\n\n"]

        def pty(t):
            if t is None:
                return "()"
            return "ModelChunks" if t["k"] == "chunk_sink" else self.rty(t)

        for kind, h in kinds.items():
            n = pascal_words(kind) + "Handler"
            params = [(ident(p["name"]), pty(p["type"])) for p in h["params"]]
            ret = pty(h["returns"])
            sig_owned = ", ".join([t for _, t in params] + ["&Cancellation"])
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
            out.append(f"    #[allow(dead_code)]\n    pub(crate) fn work(&self, {args_owned}{', ' if params else ''}cancel: &Cancellation) -> Work {{\n        match self {{\n"
                       f"            {n}::Blocking(f) => Work::Ready(f({call_args}).and_then(|{'value' if ret != '()' else '_value'}| {to_json})),\n"
                       f"            {n}::Async(f) => {{\n                let f = Arc::clone(f);\n                let cancel = cancel.clone();\n                Work::Pending(Box::new(move || {{\n                    let cancel = &cancel;\n                    let future = f({call_args});\n                    Box::pin(async move {{ future.await.and_then(|{'value' if ret != '()' else '_value'}| {to_json}) }})\n                }}))\n            }}\n        }}\n    }}\n}}\n\n")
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
    pub(crate) fn table(map: HashMap<String, ToolHandler>) -> Route {
        Arc::new(move |name, args, cancel, _id| {
            let asked = serde_json::json!({"field": "name", "subject": "handler", "names": map.keys().collect::<Vec<_>>(), "arguments": {"name": name}});
            crate::runtime::selected(map.values(), &asked)
                .map_or_else(|e| Work::Ready(Err(e)), |(name, handler)| handler.work(name, args, cancel))
        })
    }

    /// A route for one reserved callback name whose requests pick the handler by the member `field` of their arguments.
    pub(crate) fn selected(map: BTreeMap<String, ToolHandler>, field: String, subject: String) -> Route {
        Arc::new(move |_name, args, cancel, _id| {
            let asked = ish_core::ffi::selection_request(&field, &subject, map.keys(), &args);
            crate::runtime::selected(map.values(), &asked)
                .map_or_else(|e| Work::Ready(Err(e)), |(name, handler)| handler.work(name, args, cancel))
        })
    }
}

""")

        out.append(self.function_wrappers())
        return "".join(out)

    def function_wrappers(self) -> str:
        """The public functions (runtime.functions) wrapped into the internal handlers Rust's callbacks run."""
        both = "".join(f"""
pub(crate) fn {n}_function<R: Serialize + 'static>(function: impl Fn({f['args']}) -> Result<R, Error> + Send + Sync + 'static) -> {f['handler']} {{ {f['handler']}::blocking(move |request, _| encode_value(&function(request)?)) }}
pub(crate) fn {n}_function_async<R: Serialize + 'static, F: Future<Output = Result<R, Error>> + Send + 'static>(function: impl Fn({f['args']}) -> F + Send + Sync + 'static) -> {f['handler']} {{ {f['handler']}::asynchronous(move |request, _| {{ let future = function(request); async move {{ encode_value(&future.await?) }} }}) }}
""" for n, f in ((n, FUNCTIONS[n]) for n in ("lifecycle", "policy")))
        return both + """/// The arguments of a tool call: a JSON object, none when the call had no arguments (Rust refuses anything else before it reaches a host function).
fn arguments(value: Json) -> Result<Map<String, Json>, Error> {
    let value = crate::runtime::union_answer("ToolArguments", &value.to_string())?;
    Ok(serde_json::from_value(value)?)
}

pub(crate) fn tool_function<R: Serialize + 'static>(function: impl Fn(Map<String, Json>, Cancellation) -> Result<R, Error> + Send + Sync + 'static) -> ToolHandler {
    ToolHandler::blocking(move |_name, args, cancel| encode_value(&function(arguments(args)?, cancel.clone())?))
}

pub(crate) fn tool_function_async<R: Serialize + 'static, Fut: Future<Output = Result<R, Error>> + Send + 'static>(function: impl Fn(Map<String, Json>, Cancellation) -> Fut + Send + Sync + 'static) -> ToolHandler {
    ToolHandler::asynchronous(move |_name, args, cancel| {
        let future = arguments(args).map(|args| function(args, cancel.clone()));
        async move { encode_value(&future?.await?) }
    })
}

pub(crate) fn event_function(function: impl Fn(StreamEvent) -> Result<(), Error> + Send + Sync + 'static) -> StreamHandler {
    StreamHandler::blocking(move |event, _cancel| function(decode(Json::Object(event.into_iter().collect()))?))
}

pub(crate) fn model_function(function: impl Fn(HostModelRequest, ModelChunks) -> Result<ModelResponse, Error> + Send + Sync + 'static) -> ModelHandler {
    ModelHandler::blocking(move |request, chunks, _cancel| function(request, chunks))
}

pub(crate) fn model_function_async<Fut: Future<Output = Result<ModelResponse, Error>> + Send + 'static>(function: impl Fn(HostModelRequest, ModelChunks) -> Fut + Send + Sync + 'static) -> ModelHandler {
    ModelHandler::asynchronous(move |request, chunks, _cancel| function(request, chunks))
}

pub(crate) fn storage_function<R: Serialize + 'static>(function: impl Fn(StorageRequest) -> Result<R, Error> + Send + Sync + 'static) -> StorageHandler {
    StorageHandler::blocking(move |request, _cancel| encode_value(&function(request)?))
}

/// A function with a request and an answer of its own types (a sandbox backend's).
pub(crate) fn typed_function<A: serde::de::DeserializeOwned, R: Serialize>(function: impl Fn(A) -> Result<R, Error> + Send + Sync + 'static) -> ToolHandler {
    ToolHandler::blocking(move |_name, args, _cancel| encode_value(&function(decode(args)?)?))
}

pub(crate) fn storage_close_function(function: impl Fn() -> Result<(), Error> + Send + Sync + 'static) -> StorageCloseHandler {
    StorageCloseHandler::blocking(move |_cancel| function())
}
"""

    # ---- files ----
    def ops_rs(self) -> str:
        """The operation names the runtime asks Rust for, spelled outside the runtime (the runtime itself is operation-agnostic)."""
        used = {"HANDLE_RELEASE": self.d["runtime"]["finalizers"]["operation"], "AGENT_REQUEST_LAYER": "agent.request.layer"}
        missing = [v for v in used.values() if v not in self.ops]
        if missing:
            raise SystemExit(f"rust emitter: the runtime uses operations the ABI does not have: {missing}")
        rows = "".join(f"pub(crate) const {k}: &str = {json.dumps(v)};\n" for k, v in used.items())
        return BANNER + "//! The operation names the runtime asks Rust for.\n\n" + rows

    def operations_rs(self) -> str:
        """The typed layer over the native bridge: one function per operation (request in, response out)."""
        rows = []
        for m in self.d["operation_methods"]:
            if m["op"] == "agent.run":
                continue
            fn = ident(m["op"].replace(".", "_"))
            rq = m["request"]
            rs = m["response"] or "Json"
            if rq:
                rows.append(f"pub(crate) fn {fn}(request: &{rq}) -> Result<{rs}, Error> {{\n    decode(native_call({json.dumps(m['op'])}, &encode(&encode_value(request)?)?)?)\n}}\n\n")
            else:
                rows.append(f"pub(crate) fn {fn}() -> Result<{rs}, Error> {{\n    decode(native_call({json.dumps(m['op'])}, &encode(&Json::Object(serde_json::Map::new()))?)?)\n}}\n\n")
        return (BANNER + "#![allow(clippy::all, dead_code, unused_imports)]\n//! The operation layer: one typed function per operation of the core (nothing calls it: check_sdk_ops_generated.py reads its operation names).\n\n"
                "use crate::errors::Error;\nuse crate::runtime::{decode, encode, encode_value, native_call, Json};\nuse crate::types::*;\nuse crate::wire::*;\n\n" + "".join(rows))

    def conformance_rs(self) -> str:
        """The internal access the conformance runner needs and the public API does not give: a class object's handle, an object over a handle, a stream's handle.

        Behind the `conformance-internals` cargo feature (never a default feature, never in the API lock or the docs), like the other SDKs' internal-only access.
        """
        attach = "".join(f"/// The {c['name']} over a handle the runner holds.\npub fn attach_{snake_words(c['name'])}(handle: impl Into<String>) -> {c['name']} {{\n    {c['name']}::opened(handle.into())\n}}\n\n"
                         f"/// The native handle of a {c['name']} (created now when it is not yet).\npub fn handle_of_{snake_words(c['name'])}(object: &{c['name']}) -> Result<String, Error> {{\n    object.handle_id()\n}}\n\n"
                         for c in self.class_list() if c["kind"] == "handle" and c["name"] not in ("Agent", "AgentStream") and c.get("handle_kind"))
        # a class whose methods carry a required member (`Workflow.workflow_id`): a copy of the object (same handle) with that member given
        for c in self.class_list():
            if c["kind"] != "handle" or c["name"] == "AgentStream" or not c.get("handle_kind") or not c.get("constructible"):
                continue
            pos = [m for m in c.get("members", []) if m.get("positional")]
            if not pos or any(m.get("host") or m.get("handle") for m in pos):
                continue
            sigs = [self.param_sig({"kind": "member", **m}) for m in pos]
            params = ", ".join(f"{sg['name']}: {sg['sig']}" for sg in sigs)
            sets = "".join(f"    object.{ident(m['name'])} = {self.wrap_some(c, m, sg['conv'])};\n" for m, sg in zip(pos, sigs))
            attach += (f"/// A copy of the {c['name']} (the same handle) with its required members given.\n"
                       f"pub fn rebind_{snake_words(c['name'])}(object: &{c['name']}, {params}) -> {c['name']} {{\n"
                       f"    let mut object = object.clone();\n{sets}    object\n}}\n\n")
        return (BANNER + """#![allow(clippy::all, missing_docs, dead_code, unused_imports)]
//! Internal access for the conformance runner (cargo feature `conformance-internals`; not part of the public API).

use crate::agent::AgentStream;
use crate::errors::Error;
use crate::classes::*;

""" + attach + """/// The native handle of a stream.
pub fn stream_handle(stream: &AgentStream) -> Result<String, Error> {
    stream.native_handle()
}

/// Runs the completion operation `operation` with the host handlers the runner names, each served under its own name (Rust's own callback
/// names such as `__ish_stdio_read` are not tool names, so the public `Tool` registration cannot serve them).
pub fn call_with_handlers(
    operation: &str,
    payload: serde_json::Value,
    handlers: std::collections::BTreeMap<String, Box<dyn Fn(&str, serde_json::Value) -> Result<serde_json::Value, Error> + Send + Sync>>,
) -> Result<serde_json::Value, Error> {
    let names = handlers.keys().cloned().collect();
    let routes = handlers
        .into_iter()
        .map(|(name, run)| (name, crate::handlers::ToolHandler::blocking(move |name, args, _cancel| run(&name, args)).route()))
        .collect();
    crate::runtime::run_handlers(operation, payload, "registered_handlers", names, routes, None, false)
}
""")

    def ref(self, name: str) -> str:
        return name

    def dispatch_rs(self) -> str:
        public = self.public_types()
        arms = []
        for m in self.d["operation_methods"]:
            if m["op"] == "agent.run":
                continue
            rq, rs = m["request"], m["response"]
            if (rq and rq not in public) or (rs and rs not in public):
                continue  # a type the SDK keeps internal: the payload goes to Rust unchanged
            q = f"ish_harness::types::{rq}" if rq else "serde_json::Value"
            r = f"ish_harness::types::{rs}" if rs else "serde_json::Value"
            arms.append(f"        {json.dumps(m['op'])} => Some(typed::<{q}, {r}>(operation, payload, refused)),\n")
        return (BANNER + """#![allow(clippy::all)]
//! Typed dispatch of the conformance runner: an operation name and a JSON payload become one typed call of the SDK's public request type and its
//! typed response again as JSON. The runner owns this table; the runner's `host` module owns the native bridge.

use crate::host::{answered, built, from_json, native, sent, to_json, Failed};
use ish_harness::errors::Error;
use serde_json::Value as Json;

/// An operation the SDK has no typed call for, and a payload a case wants refused that no typed request can hold, go to Rust as written.
pub fn raw(operation: &str, payload: &Json) -> Result<Json, Error> {
    native(operation, payload)
}

fn typed<Q: serde::Serialize + serde::de::DeserializeOwned, R: serde::Serialize + serde::de::DeserializeOwned>(operation: &str, payload: Json, refused: bool) -> Result<Json, Failed> {
    let request: Q = built(from_json(payload.clone()))?;
    let body = built(sent(operation, &payload, to_json(&request)?, refused))?;
    let answer = native(operation, &body)?;
    // The typed response must decode (its shape is checked); the answer handed back is Rust's own, with the handles a typed value never shows.
    answered::<R>(operation, &answer);
    Ok(answer)
}

/// The answer of the typed call of `operation`; None when the runner has no typed call for it.
pub fn call(operation: &str, payload: Json, refused: bool) -> Option<Result<Json, Failed>> {
    match operation {
""" + "".join(arms) + """        _ => None,
    }
}
""")

    def lib_rs(self) -> str:
        top = [n for n in self.d["namespaces"]["top"]]
        value_names = [n for n in top if n in self.value_class_names() and n != "Agent"]
        class_names = [n for n in top if n in self.d["classes"] and n not in value_names and n not in ("Agent", "AgentStream", "SessionEventStream")]
        type_names = [n for n in top if n in self.T]
        class_names += [self.options_name(self.d["classes"][n]) for n in class_names
                        if self.is_eager(self.d["classes"][n]) and self.d["classes"][n].get("constructible") and self.optional_members(self.d["classes"][n])]
        return BANNER + f"""//! The ISH Harness Rust SDK: the typed public API over the Rust core, generated from the one SDK description
//! (sdks/generator/describe/api.json). It calls the core's operation dispatcher in-process; there is no C ABI layer and no client.
#![allow(clippy::all)]

mod agent;
mod classes;
#[cfg(feature = "conformance-internals")]
#[doc(hidden)]
pub mod conformance;
mod handlers;
mod operations;
mod ops;
mod runtime;
mod values;
mod wire;
#[cfg(test)]
mod envelope_tests;
#[cfg(test)]
mod tests;
pub mod errors;
pub mod types;

pub use agent::{{Agent, AgentStream, SessionEventStream}};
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
        "runtime.rs": BANNER + runtime.replace("%%BLOCKING_CALL_MASK%%", str(description["runtime"]["session"]["blocking_call_mask"]))
        .replace("%%MAX_DEPTH%%", str(description["runtime"]["json_codec"]["max_depth"])),
        "ops.rs": e.ops_rs(),
        "operations.rs": e.operations_rs(),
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


