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
        return {"string": "String", "integer": "i64", "number": "f64", "boolean": "bool", "json": "Json"}.get(k) or (
            f"Vec<{self.rty(t['of'])}>" if k == "list" else f"BTreeMap<String, {self.rty(t['of'])}>" if k == "map" else t["name"])

    def resp_ty(self, name: str | None) -> str:
        return name if name else "Json"

    def types_rs(self) -> str:
        out = [BANNER, "#![allow(clippy::all, missing_docs)]\n\nuse crate::runtime::Json;\nuse serde::{Deserialize, Serialize};\nuse std::borrow::Cow;\nuse std::collections::BTreeMap;\n\n"]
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
        optional = True  # every member is optional: Rust refuses a missing required one at runtime, identically in every SDK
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
                attrs.append('default, skip_serializing_if = "Option::is_none"')
            if f["type"]["k"] == "number":
                attrs.append('with = "crate::runtime::serde_opt_f64"' if optional else 'with = "crate::runtime::serde_f64"')
            elif f["type"]["k"] == "list" and f["type"]["of"]["k"] == "number":
                attrs.append('with = "crate::runtime::serde_opt_vec_f64"' if optional else 'with = "crate::runtime::serde_vec_f64"')
            lines.append(doc(f["doc"], "    ") + f"    #[serde({', '.join(a for a in attrs if a)})]\n    pub {ident(f['name'])}: {ty},\n")
        if t["open"] and not t.get("union_member"):
            lines.append("    /// Members this SDK version does not know, kept as given.\n    #[serde(flatten)]\n    pub extra: BTreeMap<String, Json>,\n")
        lines.append("}\n\n")
        if t.get("string_shorthand"):
            key = t["string_shorthand"]
            f = next(x for x in t["fields"] if x["key"] == key)
            lines.append(f"impl {n} {{\n    /// The value naming only its `{key}` (the schema's string shorthand): Rust resolves the rest.\n"
                         f"    pub fn from_{f['name']}(value: impl Into<String>) -> Self {{\n        {n} {{ {ident(f['name'])}: Some(value.into()), ..{n}::default() }}\n    }}\n}}\n\n")
        return "".join(lines)

    def _can_default(self, t: dict, seen: frozenset = frozenset()) -> bool:
        """A struct derives Default when each of its members does: an optional one is None, a required one is empty text, zero,
        false, an empty list or map, null, an enum's empty value, or a struct that itself defaults."""
        return t["name"] not in seen and all(self.field_ty(t, f)[1] or self._type_defaults(f["type"], seen | {t["name"]}) for f in t["fields"])

    def _type_defaults(self, ty: dict, seen: frozenset) -> bool:
        named = self.T.get(ty.get("name", "")) if ty["k"] == "type" else None
        return ty["k"] != "type" or (named is not None and (named["kind"] == "enum" or (named["kind"] == "struct" and self._can_default(named, seen))))

    def union_rs(self, t: dict) -> str:
        n = t["name"]
        rows, table, picks = [], [], []
        for v in t["variants"]:
            boxed = (n, v) in self.recursive
            rows.append(f"    {v}({f'Box<{v}>' if boxed else v}),\n")
            wrap = f"|value| Self::{v}(Box::new(value))" if boxed else f"Self::{v}"
            picks.append(f"            |union| match union {{ Self::{v}(value) => Some(serde_json::to_value(value)), _ => None }},\n")
            table.append(f"            ({json.dumps(v)}, |json| serde_json::from_value::<{v}>(json).map({wrap})),\n")
        decode = (f"impl<'de> Deserialize<'de> for {n} {{\n    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {{\n"
                  f"        crate::runtime::decode_union({json.dumps(n)}, Json::deserialize(deserializer)?, &[\n" + "".join(table) + "        ])\n    }\n}\n\n")
        encoded = (f"impl Serialize for {n} {{\n    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {{\n"
                   "        crate::runtime::serialize_union(serializer, self, &[\n" + "".join(picks) + "        ])\n    }\n}\n\n")
        return (doc(t["doc"]) + f"#[derive(Debug, Clone, PartialEq)]\npub enum {n} {{\n{''.join(rows)}}}\n\n" + encoded + decode)

    # ---- errors ----
    def error_rs(self) -> str:
        e = self.d["errors"]
        classes = e["classes"]
        code_rows = "".join(f'    ({json.dumps(code)}, {json.dumps(cls)}),\n' for code, cls in e["codes"].items())
        host_rows = "".join(f'    ({json.dumps(code)}, {json.dumps(spec["message"])}),\n' for code, spec in e["host"].items())
        kinds = {"string": "String", "integer": "i64", "number": "f64", "boolean": "bool", "object": "BTreeMap<String, Json>", "array": "Vec<Json>"}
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
                decodes = []
                inits = []
                for member, spec in v["details"].items():
                    ts = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
                    ts = [x for x in ts if x != "null"]
                    ty = spec.get("x-ish-type") or (kinds[ts[0]] if len(ts) == 1 else "Json")
                    fname = ident(snake_words(member))
                    # every member is optional: unset is absent, Rust refuses what it needs
                    serde_parts = ['default', 'skip_serializing_if = "Option::is_none"']
                    if ty == "f64":
                        serde_parts.append('with = "crate::runtime::serde_opt_f64"')
                    fields.append(f"    #[serde({', '.join(serde_parts)})]\n    pub {fname}: Option<{ty}>,\n")
                    decodes.append(f"        let {fname} = self.0.details.get({json.dumps(member)}).and_then(|v| serde_json::from_value(v.clone()).ok());\n")
                    inits.append(f"{fname}")
                block.append(f"#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]\n/// The details members of an {c} error.\n"
                             f"pub struct {c}Details {{\n{''.join(fields)}}}\n\n")
                new_ctor = (f"    /// An {c} error (code {code}) with typed details.\n    pub fn new(message: impl Into<String>, details: Option<{c}Details>) -> {name} {{\n"
                            f"        {name}(Error::build(message, Self::CODE, details.and_then(|d| serde_json::to_value(d).ok())))\n    }}\n\n")
                typed = (f"    /// The typed details: Rust decides which members the code has; None when it has none.\n    pub fn typed_details(&self) -> Result<Option<{c}Details>, Error> {{\n"
                         f"        crate::runtime::typed_details(self.0.code(), self.0.details())\n    }}\n\n")
            else:
                new_ctor = (f"    /// An {c} error (code {code}).\n    pub fn new(message: impl Into<String>) -> {name} {{\n"
                            f"        {name}(Error::build(message, Self::CODE, None))\n    }}\n\n")
                typed = ""
            block.append(f"impl TryFrom<Error> for {name} {{\n    type Error = Error;\n\n    /// The error as this class; the error itself when its code belongs to another class.\n    fn try_from(e: Error) -> Result<{name}, Error> {{\n"
                         f"        if e.r#type() == {json.dumps(c)} {{\n            Ok({name}(e))\n        }} else {{\n            Err(e)\n        }}\n    }}\n}}\n\n")
            block.append(f"impl {name} {{\n    const CODE: &'static str = {json.dumps(code)};\n\n{new_ctor}{typed}}}\n\n")
            class_blocks.append("".join(block))
        named = sorted({spec["x-ish-type"] for v in classes.values() for spec in v["details"].values() if spec.get("x-ish-type")})
        named_use = f"use crate::types::{{{', '.join(named)}}};\n" if named else ""
        return BANNER + f'''#![allow(clippy::all, missing_docs)]

use crate::runtime::{{Json, Session}};
{named_use}use serde::{{Deserialize, Serialize}};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

/// Every stable error code and the name of its class (error-codes.json).
const CLASSES: &[(&str, &str)] = &[
{code_rows}];

/// The class name of a code (`ApprovalRequired`, ...); the base error's own name for an unknown or absent code.
fn class_of(sent: Option<&str>) -> &'static str {{
    match sent.and_then(|name| CLASSES.iter().find(|row| row.0 == name)) {{
        Some(row) => row.1,
        None => {json.dumps(e["base"].removesuffix("Error"))},
    }}
}}

/// Host-generated error templates keyed by their stable error code.
const HOST_MESSAGES: &[(&str, &str)] = &[
{host_rows}];

pub(crate) fn host_error(code: &str, details: Option<serde_json::Map<String, Json>>, cause: Option<Cause>) -> Error {{
    let template = match HOST_MESSAGES.iter().find(|row| row.0 == code) {{
        Some(row) => row.1,
        None => code,
    }};
    let message = details.iter().flatten().fold(template.to_string(), |text, (name, value)| {{
        let replacement = match value {{
            Json::String(s) => s.clone(),
            other => other.to_string(),
        }};
        text.replace(&format!("{{{{{{name}}}}}}"), &replacement)
    }});
    Error::new(message, Some(code), details, cause)
}}

/// What caused an SDK-raised error: the native or codec error as it came.
pub(crate) type Cause = Box<dyn std::error::Error + Send + Sync>;

/// A value that could not be encoded as JSON: the catalogue's `encode_failed`.
pub(crate) fn encode_failed(cause: impl Into<Cause>) -> Error {{
    host_error("encode_failed", None, Some(cause.into()))
}}

/// A JSON value that does not have the expected type: the catalogue's `decode_failed`.
pub(crate) fn decode_failed(cause: impl Into<Cause>) -> Error {{
    host_error("decode_failed", None, Some(cause.into()))
}}

/// The one error of the SDK: Rust's message verbatim, its stable code, and its details (a JSON object).
#[derive(Debug, Clone)]
pub struct Error {{
    code: Option<String>,
    message: String,
    details: serde_json::Map<String, Json>,
    cause: Option<Arc<dyn std::error::Error + Send + Sync>>,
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

/// A JSON error becomes the SDK error, so `?` works on `serde_json` results: a failed write is `encode_failed`, any other
/// (a value of the wrong shape, malformed text) is `decode_failed`, with the JSON error as its cause.
impl From<serde_json::Error> for Error {{
    fn from(error: serde_json::Error) -> Error {{
        if error.classify() == serde_json::error::Category::Io {{
            encode_failed(error)
        }} else {{
            decode_failed(error)
        }}
    }}
}}

{''.join(class_blocks)}impl Error {{
    /// An error: Rust's message, its stable code, the details object and the error that caused it.
    pub fn new(message: impl Into<String>, code: Option<&str>, details: Option<serde_json::Map<String, Json>>, cause: Option<Cause>) -> Error {{
        let details = match details {{
            Some(map) => map,
            None => serde_json::Map::new(),
        }};
        Error {{ code: code.map(str::to_string), message: message.into(), details, cause: cause.map(Arc::from) }}
    }}

    /// An error with details; details that are not an object are carried as {{"value": <it>}}.
    pub(crate) fn build(message: impl Into<String>, code: &str, details: Option<Json>) -> Error {{
        let details = details.map(|value| match value {{
            Json::Object(map) => map,
            other => serde_json::Map::from_iter([("value".to_string(), other)]),
        }});
        Error::new(message, Some(code), details, None)
    }}

    /// The stable machine code Rust sent; None when it sent none.
    pub fn code(&self) -> Option<&str> {{
        self.code.as_deref()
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
    pub fn cause(&self) -> Option<&(dyn std::error::Error + Send + Sync + 'static)> {{
        self.cause.as_deref()
    }}

    /// The class name of the error's code (`ApprovalRequired`, ...); `Ish` for an unknown or absent code.
    pub fn r#type(&self) -> &'static str {{
        class_of(self.code.as_deref())
    }}

    pub(crate) fn with_cause(mut self, session: &Session) -> Error {{
        if let Some(id) = self.details.get("callback_id").and_then(Json::as_u64) {{
            self.cause = session.failure(id).map(|failure| Arc::new(failure) as Arc<dyn std::error::Error + Send + Sync>);
        }}
        self
    }}
}}
'''

    # ---- handlers ----
    def handlers_rs(self) -> str:
        kinds = self.d["runtime"]["handlers"]["kinds"]
        out = [BANNER, "#![allow(clippy::all, missing_docs)]\n\nuse crate::error::{encode_failed, Error};\nuse crate::runtime::{read_member, require, Cancellation, Json, ModelChunks, Route, Work};\nuse crate::types::*;\nuse std::collections::BTreeMap;\nuse std::sync::Arc;\n\n"]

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
            out.append(f"#[derive(Clone)]\npub enum {n} {{\n    Blocking(Arc<{fn_ty}>),\n    Async(Arc<{fut_ty}>),\n}}\n\n")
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
        out.append(self.agent_handlers_rs())
        return "".join(out)

    def agent_handlers_rs(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        fields = []
        out = [doc(ah["description"])]
        out.append("/// A host tool: its descriptor and the handler that runs it.\n#[derive(Clone)]\npub struct HostTool {\n    pub descriptor: Option<ToolDescriptor>,\n    pub handler: Option<ToolHandler>,\n}\n\n")
        out.append("/// A host workflow: its descriptor and the handler that runs it.\n#[derive(Clone)]\npub struct HostWorkflow {\n    pub descriptor: Option<ToolDescriptor>,\n    pub handler: Option<ToolHandler>,\n}\n\n")
        out.append("/// A host subagent: its descriptor and the handler that runs it.\n#[derive(Clone)]\npub struct HostSubagent {\n    pub descriptor: Option<HostSubagentDescriptor>,\n    pub handler: Option<ToolHandler>,\n}\n\n")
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
    def call_method(self, name: str, op: str, req: str | None, resp: str | None, docs: str = "", cancellable: bool = False) -> str:
        rq, rs = req or "Json", self.resp_ty(resp)
        if cancellable:
            return (doc(docs, "    ") + f"    pub fn {ident(name)}(&self, request: {rq}, cancel: Option<&Cancellation>) -> Result<{rs}, Error> {{\n        self.call_cancellable({json.dumps(op)}, &request, cancel, false)\n    }}\n\n"
                    + f"    /// The asynchronous variant of `{name}`.\n    pub async fn {ident(name)}_async(&self, request: {rq}, cancel: Option<&Cancellation>) -> Result<{rs}, Error> {{\n        let client = self.clone();\n        cancellable(cancel, move |cancel| client.call_cancellable({json.dumps(op)}, &request, cancel, true)).await\n    }}\n\n")
        return (doc(docs, "    ") + f"    pub fn {ident(name)}(&self, request: {rq}) -> Result<{rs}, Error> {{\n        self.call({json.dumps(op)}, &request)\n    }}\n\n"
                + f"    /// The asynchronous variant of `{name}`.\n    pub async fn {ident(name)}_async(&self, request: {rq}) -> Result<{rs}, Error> {{\n        let client = self.clone();\n        blocking(move || client.{ident(name)}(request)).await\n    }}\n\n")

    def client_rs(self) -> str:
        methods = "".join(self.call_method(m["name"], m["op"], m["request"], m["response"], m["doc"], m["cancellable"]) for m in self.d["client_methods"])
        return BANNER + f'''#![allow(clippy::all, missing_docs)]

use crate::error::Error;
use crate::runtime::{{blocking, cancellable, decode, encode, encode_value, native_call, Cancellation, Core, Json}};
use std::collections::HashMap;
use crate::types::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::sync::Arc;

/// Options of `%%CLIENT%%::open`.
#[derive(Debug, Clone, Default)]
pub struct ClientOptions {{
    /// Path of the native library: refused by the Rust SDK, which links the core in-process (`open` fails with Rust's `invalid_argument`).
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
        // The Rust SDK links the core in process: Rust decides (host.options.validate, kind linked_client) that it takes no native_library (a blank one is none).
        if let Some(path) = &options.native_library {{
            let request = HostOptionsValidateRequest {{ kind: Some(HostOptionKind::LINKED_CLIENT), options: Some(vec!["native_library".to_string()]), values: Some(std::collections::BTreeMap::from([("native_library".to_string(), path.clone())])) }};
            native_call("host.options.validate", &encode(&request)?)?;
        }}
        Ok(%%CLIENT%% {{ core: Arc::new(Core::open()) }})
    }}

    /// The asynchronous variant of `open`.
    pub async fn open_async(options: ClientOptions) -> Result<%%CLIENT%%, Error> {{
        blocking(move || %%CLIENT%%::open(options)).await
    }}

    /// Closes the client; every later call fails with Rust's `client_closed` error. Idempotent.
    pub fn close(&self) -> Result<(), Error> {{
        self.core.close()
    }}

    /// The asynchronous variant of `close`.
    pub async fn close_async(&self) -> Result<(), Error> {{
        let client = self.clone();
        blocking(move || client.close()).await
    }}

    /// Whether `close` was called.
    pub fn is_closed(&self) -> bool {{
        self.core.is_closed()
    }}

    /// The ABI version of the native core.
    pub fn abi_version(&self) -> Result<AbiVersion, Error> {{
        self.require_open()?;
        let encoded = ish_core::ffi::ish_ffi_abi_version();
        Ok(AbiVersion {{ major: Some(i64::from(encoded >> 16)), minor: Some(i64::from(encoded & 0xffff)) }})
    }}

    /// The asynchronous variant of `abi_version`.
    pub async fn abi_version_async(&self) -> Result<AbiVersion, Error> {{
        let client = self.clone();
        blocking(move || client.abi_version()).await
    }}

    pub(crate) fn require_open(&self) -> Result<(), Error> {{
        self.core.require_open()
    }}

    pub(crate) fn call<T: Serialize + ?Sized, R: DeserializeOwned>(&self, operation: &str, request: &T) -> Result<R, Error> {{
        self.require_open()?;
        let payload = encode(request)?;
        decode(native_call(operation, &payload)?)
    }}

    pub(crate) fn call_cancellable<T: Serialize + ?Sized, R: DeserializeOwned>(&self, operation: &str, request: &T, cancel: Option<&Cancellation>, allow_async: bool) -> Result<R, Error> {{
        decode(self.run_entry_call("ish_ffi_call", serde_json::json!({{"operation": operation, "payload": encode_value(request)?}}), None, HashMap::new(), cancel, allow_async, 0)?)
    }}

    /// The request Rust makes of the facade's option values, the caller's request and the members the call fixes
    /// (`agent.request.layer`: later layers win, an absent member leaves the lower layer's).
    pub(crate) fn layered<R: Serialize + DeserializeOwned>(&self, request: &R, base: Json, fixed: Json) -> Result<R, Error> {{
        let layers = serde_json::json!({{"layers": [base, encode_value(request)?, fixed]}});
        decode(self.call_value("agent.request.layer", &layers)?["request"].clone())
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
        "runtime.rs": BANNER + runtime.replace("%%BLOCKING_CALL_MASK%%", str(description["runtime"]["session"]["blocking_call_mask"])),
        "ops.rs": e.ops_rs(),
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
        arms.append(f"        {json.dumps(m['op'])} => Some(from_value::<{rq}>(payload).and_then(|request| client.{ident(m['name'])}(request{', None' if m['cancellable'] else ''})).and_then(into_value)),\n")
    for f in description["facades"].values():
        for m in f["dynamic_handler_methods"]:
            arms.append(f"        {json.dumps(m['op'])} => Some(from_value::<Held>(payload.clone()).and_then(|held| from_value::<{m['request']}>(without_handle(payload)).map(|request| (held, request))).and_then(|(held, request)| {{ let facade = {f['name']}::attach(client, held.handle); let answer = facade.{ident(m['name'])}(request, BTreeMap::new(), None); std::mem::forget(facade); answer }}).and_then(into_value)),\n")
    return (BANNER + """#![allow(clippy::all)]
//! Typed dispatch of the conformance runner: an operation name and a JSON payload become one call of the SDK's typed
//! client method and its typed response again as JSON. Every request and response passes through the SDK's types.

use ish_harness::*;
use serde_json::Value;
use std::collections::BTreeMap;

/// The code of the error a payload gets when the SDK's typed request cannot hold it (a value of another JSON type than
/// the member declares): the runner then sends the payload to Rust unchanged, so that Rust's own refusal is observed.
pub const UNREPRESENTABLE: &str = "runner_unrepresentable";

#[derive(serde::Deserialize)]
struct Held {
    handle: String,
}

/// The payload of an entry-only operation without its `handle`: the facade that serves it pins the handle itself.
fn without_handle(mut payload: Value) -> Value {
    if let Some(members) = payload.as_object_mut() {
        members.remove("handle");
    }
    payload
}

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
