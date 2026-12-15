"""Rust emitter: the reference implementation of the one SDK description (sdks/generator/describe/api.json).

Emits the crate `ish-harness` (crates/ish-harness/src): a typed public API over the ish-core operation dispatcher, in
process, no C ABI. Everything is derived from the description; the runtime text in emit/rust/runtime.rs is the Rust form of
the description's runtime section (codec, completion session, cancellation bridge). Python stdlib only.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

from rust_classes import ClassesMixin
from rust_util import BANNER, doc, ident, pascal_words, snake_words
from client_name import resolve, resolve_text

HERE = Path(__file__).resolve().parent


class Emitter(ClassesMixin):
    def __init__(self, d: dict):
        self.d = d
        self.T = d["types"]
        self.ops = d["operations"]
        self.recursive = self._recursive()

    # ---- types ----
    def _recursive(self) -> set[tuple[str, str]]:
        """(struct, member key) pairs whose direct type reference closes a cycle and must be boxed."""
        direct: dict[str, set[str]] = {}
        for n, t in self.T.items():
            if t["kind"] == "struct":
                direct[n] = {f["type"]["name"] for f in t["fields"] if f["type"]["k"] == "type"}
            elif t["kind"] == "union":
                direct[n] = set(t["variants"])
        reach: dict[str, set[str]] = {}

        def walk(n: str, seen: set[str]) -> set[str]:
            for m in direct.get(n, ()):
                if m not in seen:
                    seen.add(m)
                    walk(m, seen)
            return seen

        out = set()
        for n in direct:
            reach[n] = walk(n, set())
        for n, t in self.T.items():
            if t["kind"] == "struct":
                for f in t["fields"]:
                    if f["type"]["k"] == "type" and (n in reach.get(f["type"]["name"], ()) or f["type"]["name"] == n):
                        out.add((n, f["key"]))
        for n, t in self.T.items():
            if t["kind"] == "union":
                for v in t["variants"]:
                    if n in reach.get(v, ()):
                        out.add((n, v))
        return out

    def rty(self, t: dict) -> str:
        k = t["k"]
        return {"string": "String", "integer": "i64", "number": "Float", "boolean": "bool", "json": "Json"}.get(k) or (
            f"Vec<{self.rty(t['of'])}>" if k == "list" else f"BTreeMap<String, {self.rty(t['of'])}>" if k == "map" else t["name"])

    def resp_ty(self, name: str | None) -> str:
        return name if name else "Json"

    def types_rs(self) -> str:
        out = [BANNER, "#![allow(clippy::all, missing_docs)]\n\nuse crate::runtime::{Float, Json};\nuse serde::{Deserialize, Serialize};\nuse std::borrow::Cow;\nuse std::collections::BTreeMap;\n\n"]
        for name in sorted(self.T):
            t = self.T[name]
            if t["kind"] == "enum":
                out.append(self.enum_rs(t))
            elif t["kind"] == "struct":
                out.append(self.struct_rs(t))
            else:
                out.append(self.union_rs(t))
        return "".join(out)

    def enum_rs(self, t: dict) -> str:
        n = t["name"]
        consts = []
        seen = set()
        for v in t["values"]:
            c = re.sub(r"[^0-9A-Za-z]+", "_", v["name"]).upper().strip("_") or "EMPTY"
            if c[0].isdigit():
                c = "V_" + c
            while c in seen:
                c += "_"
            seen.add(c)
            consts.append(f"    pub const {c}: {n} = {n}(Cow::Borrowed({json.dumps(v['value'])}));\n")
        return (doc(t["doc"]) + f"#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize)]\n#[serde(transparent)]\npub struct {n}(pub Cow<'static, str>);\n\n"
                f"impl {n} {{\n{''.join(consts)}    /// The value as text.\n    pub fn as_str(&self) -> &str {{\n        &self.0\n    }}\n}}\n\n"
                f"impl From<&str> for {n} {{\n    fn from(value: &str) -> Self {{\n        {n}(Cow::Owned(value.to_string()))\n    }}\n}}\n\n"
                f"impl From<String> for {n} {{\n    fn from(value: String) -> Self {{\n        {n}(Cow::Owned(value))\n    }}\n}}\n\n")

    def field_ty(self, struct: dict, f: dict) -> tuple[str, bool]:
        base = self.rty(f["type"])
        if (struct["name"], f["key"]) in self.recursive:
            base = f"Box<{base}>"
        optional = struct.get("all_optional") or not f["required"] or f["nullable"]
        return (f"Option<{base}>" if optional else base), optional

    def struct_rs(self, t: dict) -> str:
        n = t["name"]
        lines = [doc(t["doc"]), f"#[derive(Debug, Clone, PartialEq, Serialize, Deserialize{', Default' if self._can_default(t) else ''})]\n"]
        if t.get("union_member"):
            lines.append("#[serde(deny_unknown_fields)]\n")
        lines.append(f"pub struct {n} {{\n")
        for f in t["fields"]:
            ty, optional = self.field_ty(t, f)
            attrs = []
            if f["name"] != f["key"] or True:
                attrs.append(f'rename = {json.dumps(f["key"])}')
            if optional:
                attrs.append('default' if t["direction"] == "response" and f["required"] else 'default, skip_serializing_if = "Option::is_none"')
                if f["type"]["k"] == "json":
                    attrs.append('deserialize_with = "crate::runtime::present"')
            elif f["type"]["k"] in ("list", "map", "json") or f["type"].get("k") == "type":
                attrs.append("default") if f["type"]["k"] in ("list", "map") else None
            lines.append(doc(f["doc"], "    ") + f"    #[serde({', '.join(a for a in attrs if a)})]\n    pub {ident(f['name'])}: {ty},\n")
        if t["open"] and not t.get("union_member"):
            lines.append("    /// Members this SDK version does not know, kept as given.\n    #[serde(flatten)]\n    pub extra: BTreeMap<String, Json>,\n")
        lines.append("}\n\n")
        if t.get("string_shorthand"):
            key = t["string_shorthand"]
            f = next(x for x in t["fields"] if x["key"] == key)
            lines.append(f"impl {n} {{\n    /// The value naming only its `{key}` (the schema's string shorthand): Rust resolves the rest.\n"
                         f"    pub fn from_{f['name']}(value: impl Into<String>) -> Self {{\n        {n} {{ {ident(f['name'])}: Some(value.into()), ..Default::default() }}\n    }}\n}}\n\n")
        return "".join(lines)

    def _can_default(self, t: dict) -> bool:
        return bool(t.get("all_optional")) and not any(f["type"]["k"] == "type" and (t["name"], f["key"]) in self.recursive and False for f in t["fields"])

    def union_rs(self, t: dict) -> str:
        n = t["name"]
        rows = []
        for v in t["variants"]:
            variant = v[len(n):] if v.startswith(n) and len(v) > len(n) else v
            body = f"Box<{v}>" if (n, v) in self.recursive else v
            rows.append(f"    {variant}({body}),\n")
        return doc(t["doc"]) + f"#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]\n#[serde(untagged)]\npub enum {n} {{\n{''.join(rows)}}}\n\n"

    # ---- errors ----
    def error_rs(self) -> str:
        e = self.d["errors"]
        classes = e["classes"]
        code_rows = "".join(f'    ({json.dumps(code)}, "{cls}Error"),\n' for code, cls in e["codes"].items())
        kinds = {"string": "String", "integer": "i64", "number": "Float", "boolean": "bool", "object": "BTreeMap<String, Json>", "array": "Vec<Json>"}
        class_blocks = []
        for c, v in classes.items():
            code = v["codes"][0]
            name = f"{c}Error"
            block = [doc(v["doc"])]
            block.append(f"#[derive(Debug, Clone)]\npub struct {name}(pub Error);\n\n")
            block.append(f"impl std::ops::Deref for {name} {{\n    type Target = Error;\n\n    fn deref(&self) -> &Error {{\n        &self.0\n    }}\n}}\n\n")
            block.append(f"impl fmt::Display for {name} {{\n    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {{\n        self.0.fmt(f)\n    }}\n}}\n\n")
            block.append(f"impl std::error::Error for {name} {{\n    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {{\n        std::error::Error::source(&self.0)\n    }}\n}}\n\n")
            block.append(f"impl From<{name}> for Error {{\n    fn from(error: {name}) -> Error {{\n        error.0\n    }}\n}}\n\n")
            if v["details"]:
                fields = []
                for member, spec in v["details"].items():
                    ts = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
                    ts = [x for x in ts if x != "null"]
                    ty = kinds[ts[0]] if len(ts) == 1 else "Json"
                    fields.append(f"    #[serde(default, skip_serializing_if = \"Option::is_none\")]\n    pub {ident(snake_words(member))}: Option<{ty}>,\n")
                block.append(f"#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]\n/// The details members of an {c} error.\n"
                             f"pub struct {c}Details {{\n{''.join(fields)}}}\n\n")
                new_ctor = (f"    /// An {c} error (code {code}) with typed details.\n    pub fn new(message: impl Into<String>, details: Option<{c}Details>) -> {name} {{\n"
                            f"        {name}(Error::build(message, {json.dumps(code)}, details.and_then(|d| serde_json::to_value(d).ok()).unwrap_or(Json::Null)))\n    }}\n\n")
                typed = (f"    /// The typed details; absent or mistyped members read as None.\n    pub fn typed_details(&self) -> {c}Details {{\n"
                         f"        serde_json::from_value(Json::Object(self.0.details.clone())).unwrap_or_default()\n    }}\n\n")
            else:
                new_ctor = (f"    /// An {c} error (code {code}).\n    pub fn new(message: impl Into<String>) -> {name} {{\n"
                            f"        {name}(Error::build(message, {json.dumps(code)}, Json::Null))\n    }}\n\n")
                typed = ""
            block.append(f"impl TryFrom<Error> for {name} {{\n    type Error = Error;\n\n    /// The error as this class; the error itself when its code belongs to another class.\n    fn try_from(e: Error) -> Result<{name}, Error> {{\n"
                         f"        if e.r#type() == \"{name}\" {{\n            Ok({name}(e))\n        }} else {{\n            Err(e)\n        }}\n    }}\n}}\n\n")
            block.append(f"impl {name} {{\n{new_ctor}{typed}}}\n\n")
            class_blocks.append("".join(block))
        return BANNER + f'''#![allow(clippy::all, missing_docs)]

use crate::runtime::{{Float, Json, Session}};
use serde::{{Deserialize, Serialize}};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

/// Every stable error code and the name of its class (error-codes.json).
const CODES: &[(&str, &str)] = &[
{code_rows}];

/// The one error of the SDK: Rust's message verbatim, its stable code, and its details (a JSON object).
#[derive(Debug, Clone)]
pub struct Error {{
    code: String,
    message: String,
    details: serde_json::Map<String, Json>,
    cause: Option<Arc<Error>>,
}}

impl fmt::Display for Error {{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {{
        f.write_str(&self.message)
    }}
}}

impl std::error::Error for Error {{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {{
        self.cause.as_deref().map(|e| e as &(dyn std::error::Error + 'static))
    }}
}}

{''.join(class_blocks)}impl Error {{
    /// An error: Rust's message, its stable code, the details object (empty when absent) and the host error that caused it.
    pub fn new(message: impl Into<String>, code: Option<&str>, details: Option<serde_json::Map<String, Json>>, cause: Option<Error>) -> Error {{
        Error {{ code: code.unwrap_or_default().to_string(), message: message.into(), details: details.unwrap_or_default(), cause: cause.map(Arc::new) }}
    }}

    /// An error with details; details that are not an object are carried as {{"value": <it>}}.
    pub(crate) fn build(message: impl Into<String>, code: &str, details: Json) -> Error {{
        let details = match details {{
            Json::Object(map) => map,
            Json::Null => Default::default(),
            other => serde_json::Map::from_iter([("value".to_string(), other)]),
        }};
        Error::new(message, Some(code), Some(details), None)
    }}

    /// An error the SDK itself raised: it has no code.
    pub(crate) fn library(message: impl Into<String>) -> Error {{
        Error::new(message, None, None, None)
    }}

    pub(crate) fn invalid_argument(message: impl Into<String>) -> Error {{
        Error::new(message, Some("invalid_argument"), None, None)
    }}

    /// The stable machine code Rust sent; empty when it sent none.
    pub fn code(&self) -> &str {{
        &self.code
    }}

    /// Rust's message, verbatim.
    pub fn message(&self) -> &str {{
        &self.message
    }}

    /// The details object ({{}} when Rust sent none).
    pub fn details(&self) -> &serde_json::Map<String, Json> {{
        &self.details
    }}

    /// The host error that caused this one, when a host callback failed.
    pub fn cause(&self) -> Option<&Error> {{
        self.cause.as_deref()
    }}

    /// The class name of the error's code (`<Type>Error`); `IshError` for an unknown or absent code.
    pub fn r#type(&self) -> &'static str {{
        CODES.iter().find(|row| row.0 == self.code).map_or("IshError", |row| row.1)
    }}

    pub(crate) fn from_envelope(envelope: &Json) -> Error {{
        let message = envelope["error"].as_str().unwrap_or("native call failed");
        let mut error = Error::build(message, envelope["code"].as_str().unwrap_or(""), Json::Null);
        if let Some(details) = envelope["details"].as_object() {{
            error.details = details.clone();
        }}
        error
    }}

    pub(crate) fn with_cause(mut self, session: &Session) -> Error {{
        if let Some(id) = self.details.get("callback_id").and_then(Json::as_u64) {{
            self.cause = session.failure(id).map(Arc::new);
        }}
        self
    }}
}}
'''

    # ---- handlers ----
    def handlers_rs(self) -> str:
        kinds = self.d["runtime"]["handlers"]["kinds"]
        out = [BANNER, "#![allow(clippy::all, missing_docs)]\n\nuse crate::error::Error;\nuse crate::runtime::{require, BoxFuture, CancellationToken, Json, ModelChunks, Route, Work};\nuse crate::types::*;\nuse std::collections::BTreeMap;\nuse std::sync::Arc;\n\n"]

        def pty(t):
            if t is None:
                return "()"
            return "ModelChunks" if t["k"] == "chunk_sink" else self.rty(t)

        for kind, h in kinds.items():
            n = pascal_words(kind) + "Handler"
            params = [(ident(p["name"]), pty(p["type"])) for p in h["params"]]
            ret = pty(h["returns"])
            sig_owned = ", ".join([t for _, t in params] + ["CancellationToken"])
            args_owned = ", ".join(f"{p}: {t}" for p, t in params)
            names = ", ".join(p for p, _ in params)
            fn_ty = f"dyn Fn({sig_owned}) -> Result<{ret}, Error> + Send + Sync"
            fut_ty = f"dyn Fn({sig_owned}) -> BoxFuture<Result<{ret}, Error>> + Send + Sync"
            tobj = "Json::Null" if ret == "()" else None
            to_json = "Ok(Json::Null)" if ret == "()" else "serde_json::to_value(value).map_err(|e| Error::invalid_argument(e.to_string()))"
            out.append(doc(h["doc"]))
            out.append(f"#[derive(Clone)]\npub enum {n} {{\n    Blocking(Arc<{fn_ty}>),\n    Async(Arc<{fut_ty}>),\n}}\n\n")
            out.append(f"impl {n} {{\n    /// A handler that runs to completion on the calling worker.\n    pub fn blocking<F>(run: F) -> Self\n    where\n        F: Fn({sig_owned}) -> Result<{ret}, Error> + Send + Sync + 'static,\n    {{\n        {n}::Blocking(Arc::new(run))\n    }}\n\n"
                       f"    /// An asynchronous handler (usable with the async forms of the calls).\n    pub fn asynchronous<F, Fut>(run: F) -> Self\n    where\n        F: Fn({sig_owned}) -> Fut + Send + Sync + 'static,\n        Fut: std::future::Future<Output = Result<{ret}, Error>> + Send + 'static,\n    {{\n        {n}::Async(Arc::new(move |{', '.join(f'{p}' for p, _ in params + [('cancel', '')])}| Box::pin(run({', '.join(p for p, _ in params + [('cancel', '')])}))))\n    }}\n\n")
            call_args = ", ".join([p for p, _ in params] + ["cancel"])
            out.append(f"    #[allow(dead_code)]\n    pub(crate) fn work(&self, {args_owned}{', ' if params else ''}cancel: CancellationToken) -> Work {{\n        match self {{\n"
                       f"            {n}::Blocking(f) => Work::Ready(f({call_args}).and_then(|{'value' if ret != '()' else '_value'}| {to_json})),\n"
                       f"            {n}::Async(f) => {{\n                let future = f({call_args});\n                Work::Pending(Box::pin(async move {{ future.await.and_then(|{'value' if ret != '()' else '_value'}| {to_json}) }}))\n            }}\n        }}\n    }}\n}}\n\n")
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
            let key = args[field].as_str().unwrap_or("").to_string();
            map.get(&key).ok_or_else(|| require(subject, "not_registered", Some(&key))).map_or_else(|e| Work::Ready(Err(e)), |handler| handler.work(key.clone(), args, cancel))
        })
    }
}

""")
        out.append(self.agent_handlers_rs())
        return "".join(out)

    def agent_handlers_rs(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        fields = []
        out = [doc(ah["description"])]
        out.append("/// A host tool: its descriptor and the handler that runs it.\n#[derive(Clone)]\npub struct HostTool {\n    pub descriptor: ToolDescriptor,\n    pub handler: ToolHandler,\n}\n\n")
        out.append("/// A host workflow: its descriptor and the handler that runs it.\n#[derive(Clone)]\npub struct HostWorkflow {\n    pub descriptor: ToolDescriptor,\n    pub handler: ToolHandler,\n}\n\n")
        out.append("/// A host subagent: its descriptor and the handler that runs it.\n#[derive(Clone)]\npub struct HostSubagent {\n    pub descriptor: HostSubagentDescriptor,\n    pub handler: ToolHandler,\n}\n\n")
        for f in ah["fields"]:
            kn = pascal_words(f["kind"]) + "Handler"
            if f.get("list"):
                ty = f"Vec<{f['list']}>"
            elif f.get("map"):
                ty = f"BTreeMap<String, {kn}>"
            else:
                ty = f"Option<{kn}>"
            fields.append(doc(f["doc"], "    ") + f"    pub {f['name']}: {ty},\n")
        out.append("#[derive(Clone, Default)]\npub struct AgentHandlers {\n" + "".join(fields) + "}\n\n")
        return "".join(out)

    # ---- client ----
    def call_method(self, name: str, op: str, req: str | None, resp: str | None, docs: str = "") -> str:
        rq, rs = req or "Json", self.resp_ty(resp)
        return (doc(docs, "    ") + f"    pub fn {ident(name)}(&self, request: {rq}) -> Result<{rs}, Error> {{\n        self.call({json.dumps(op)}, &request)\n    }}\n\n"
                + f"    /// The asynchronous variant of `{name}`.\n    pub async fn {ident(name)}_async(&self, request: {rq}) -> Result<{rs}, Error> {{\n        let client = self.clone();\n        blocking(move || client.{ident(name)}(request)).await\n    }}\n\n")

    def client_rs(self) -> str:
        methods = "".join(self.call_method(m["name"], m["op"], m["request"], m["response"], m["doc"]) for m in self.d["client_methods"])
        return BANNER + f'''#![allow(clippy::all, missing_docs)]

use crate::error::Error;
use crate::runtime::{{blocking, decode, encode, native_call, require, Core, Json}};
use crate::types::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::sync::atomic::{{AtomicBool, Ordering}};
use std::sync::Arc;

/// Options of `%%CLIENT%%::open`.
#[derive(Debug, Clone, Default)]
pub struct ClientOptions {{
    /// Path of the native library: ignored by the Rust SDK, which links the core in-process.
    pub native_library: Option<String>,
}}

/// The explicit client every class and call belongs to.
#[derive(Clone)]
pub struct %%CLIENT%% {{
    pub(crate) core: Arc<Core>,
}}

impl %%CLIENT%% {{
    /// Opens a client.
    pub fn open(options: ClientOptions) -> Result<%%CLIENT%%, Error> {{
        let _ = options;
        Ok(%%CLIENT%% {{ core: Arc::new(Core {{ closed: AtomicBool::new(false) }}) }})
    }}

    /// The asynchronous variant of `open`.
    pub async fn open_async(options: ClientOptions) -> Result<%%CLIENT%%, Error> {{
        blocking(move || %%CLIENT%%::open(options)).await
    }}

    /// Closes the client; every later call fails with Rust's `client_closed` error. Idempotent.
    pub fn close(&self) -> Result<(), Error> {{
        self.core.closed.store(true, Ordering::SeqCst);
        Ok(())
    }}

    /// The asynchronous variant of `close`.
    pub async fn close_async(&self) -> Result<(), Error> {{
        self.close()
    }}

    /// Whether `close` was called.
    pub fn is_closed(&self) -> bool {{
        self.core.closed.load(Ordering::SeqCst)
    }}

    /// The ABI version of the native core.
    pub fn abi_version(&self) -> Result<AbiVersion, Error> {{
        self.require_open()?;
        let encoded = ish_core::ffi::ish_ffi_abi_version();
        Ok(AbiVersion {{ major: i64::from(encoded >> 16), minor: i64::from(encoded & 0xffff) }})
    }}

    /// The asynchronous variant of `abi_version`.
    pub async fn abi_version_async(&self) -> Result<AbiVersion, Error> {{
        let client = self.clone();
        blocking(move || client.abi_version()).await
    }}

    pub(crate) fn require_open(&self) -> Result<(), Error> {{
        self.is_closed().then(|| require("client", "closed", None)).map_or(Ok(()), Err)
    }}

    pub(crate) fn call<T: Serialize + ?Sized, R: DeserializeOwned>(&self, operation: &str, request: &T) -> Result<R, Error> {{
        self.require_open()?;
        let payload = encode(request)?;
        decode(native_call(operation, &payload)?)
    }}

    pub(crate) fn call_value(&self, operation: &str, request: &Json) -> Result<Json, Error> {{
        self.require_open()?;
        native_call(operation, &encode(request)?)
    }}
{chr(10)}{methods.rstrip()}
}}
'''


def _render_files(description: dict) -> dict[str, str]:
    e = Emitter(description)
    runtime = (HERE / "rust" / "runtime.rs").read_text(encoding="utf-8")
    return {
        "lib.rs": e.lib_rs(),
        "runtime.rs": BANNER + runtime,
        "error.rs": e.error_rs(),
        "types.rs": e.types_rs(),
        "handlers.rs": e.handlers_rs(),
        "client.rs": e.client_rs(),
        "facades.rs": e.facades_rs(),
        "agent.rs": e.agent_rs(),
    }


def render_files(description: dict) -> dict[str, str]:
    result = _render_files(description)
    return resolve(description, result)


def _dispatch_rs(description: dict) -> str:
    """Conformance support: the typed client method of an operation, called from an operation name and a JSON payload."""
    arms = []
    for m in description["client_methods"]:
        rq = m["request"] or "Json"
        arms.append(f"        {json.dumps(m['op'])} => Some(from_value::<{rq}>(payload).and_then(|request| client.{ident(m['name'])}(request)).and_then(into_value)),\n")
    return (BANNER + """#![allow(clippy::all)]
//! Typed dispatch of the conformance runner: an operation name and a JSON payload become one call of the SDK's typed
//! client method and its typed response again as JSON. Every request and response passes through the SDK's types.

use ish_harness::*;
use serde_json::Value;

/// The code of the error a payload gets when the SDK's typed request cannot hold it (a value of another JSON type than
/// the member declares): the runner then sends the payload to Rust unchanged, so that Rust's own refusal is observed.
pub const UNREPRESENTABLE: &str = "runner_unrepresentable";

fn from_value<T: serde::de::DeserializeOwned>(payload: Value) -> Result<T, Error> {
    serde_json::from_value(payload).map_err(|e| Error::new(e.to_string(), Some(UNREPRESENTABLE), None, None))
}

fn into_value<T: serde::Serialize>(response: T) -> Result<Value, Error> {
    serde_json::to_value(response).map_err(|e| Error::new(e.to_string(), None, None, None))
}

/// The answer of the typed client method of `operation`; None when the SDK has no client method for it.
pub fn call(client: &%%CLIENT%%, operation: &str, payload: Value) -> Option<Result<Value, Error>> {
    match operation {
""" + "".join(arms) + """        _ => None,
    }
}
""")


def dispatch_rs(description: dict) -> str:
    result = _dispatch_rs(description)
    return resolve_text(description, result)
