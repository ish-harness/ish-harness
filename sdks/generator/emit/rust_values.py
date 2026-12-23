"""Rust emission of the value classes (`kind: value`: Agent, Tool, AsyncTool, Subagent, AsyncSubagent, Model, AguiEvent, RemoteAgent)
and of agent.rs: a value holds its members and no handle; it is built with `new(required members)` and chained setters (rules 2, 26)."""

from __future__ import annotations

import json

from rust_util import BANNER, FUNCTIONS, debug_field, doc, ident, pascal_words


class ValuesMixin:
    def value_class_names(self) -> set[str]:
        return {n for n, c in self.d["classes"].items() if c["kind"] == "value" and not c.get("internal")}

    def member_param(self, m: dict) -> dict:
        """A class member as the parameter that sets it (`new` takes the positional ones)."""
        host = m.get("host")
        if host:
            return {"kind": host["kind"], "name": m["name"], "signature": host.get("signature"), "item": host.get("item"), "type": m["type"], "key": m["key"]}
        return {"kind": "member", **m}

    def value_struct(self, c: dict) -> str:
        n = c["name"]
        fields = []
        for m in c["members"]:
            s = self.shape(self.pseudo(c), m)
            vis = "pub(crate)" if s["host"] and s["kind"] in ("function", "functions_by_name") else "pub"
            attrs = ", ".join(s["attrs"])
            fields.append(doc(m.get("doc", ""), "    ") + f"    #[serde({attrs})]\n    {vis} {ident(m['name'])}: {s['ty']},\n")
        secret = any(m.get("secret") for m in c["members"])
        derives = "Clone, Default, Serialize, Deserialize" if secret else "Clone, Debug, Default, Serialize, Deserialize"
        text = doc(c["doc"]) + f"#[derive({derives})]\npub struct {n} {{\n{''.join(fields)}}}\n\n"
        if secret:
            shown = "".join(debug_field(ident(m["name"]), m) for m in c["members"])
            text += (f"impl std::fmt::Debug for {n} {{\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n"
                     f"        f.debug_struct(\"{n}\")\n{shown}            .finish()\n    }}\n}}\n\n")
        return text

    def value_setters(self, c: dict) -> str:
        out = []
        for m in c["members"]:
            s = self.shape(self.pseudo(c), m)
            if s["host"] and s["kind"] == "function" and m.get("positional"):
                continue
            out.append(self.setter(self.pseudo(c), m, s))
        return "".join(out)

    def value_new(self, c: dict) -> str:
        """`impl X { new, setters, descriptor }`; the closing brace is left open for the methods."""
        n = c["name"]
        pos = [m for m in c["members"] if m.get("positional")]
        params = [self.member_param(m) for m in pos]
        sigs = [self.param_sig(p, i) for i, p in enumerate(params)]
        generics = [s["generic"] for s in sigs if s["generic"]]
        gen = f"<{', '.join(generics)}>" if generics else ""
        decl = ", ".join(f"{s['name']}: {s['sig']}" for s in sigs)
        inits = ", ".join(f"{ident(m['name'])}: {self.wrap_some(c, m, s['conv'])}" for m, s in zip(pos, sigs))
        out = [f"impl {n} {{\n    /// A {n}: a value; nothing is created in Rust.\n    pub fn new{gen}({decl}) -> {n} {{\n        {n} {{ {inits}{', ' if inits else ''}..{n}::default() }}\n    }}\n\n"]
        out.append(self.value_setters(c))
        fn_member = next((m for m in c["members"] if m.get("host") and m["host"]["kind"] == "function"), None)
        if fn_member:
            f = ident(fn_member["name"])
            handler = FUNCTIONS[fn_member["host"]["signature"]]["handler"]
            if any(k.get("extends") == n for k in self.d["classes"].values()):  # only a value with an asynchronous kind (`Tool`, `Subagent`) tells them apart
                out.append(f"    /// The function that runs it, as the other SDKs' `function` member: blocking or asynchronous, as it was given.\n    pub fn {f}(&self) -> Option<&{handler}> {{\n        self.{f}.as_ref()\n    }}\n\n")
                out.append(f"    /// Whether the function is asynchronous: it does not hold a run thread (`AsyncTool`, `AsyncSubagent`).\n    pub fn is_async(&self) -> bool {{\n        matches!(self.{f}, Some({handler}::Async(_)))\n    }}\n\n")
            plain = [self.member_param(m) for m in pos if not m.get("host")]
            psigs = [self.param_sig(p) for p in plain]
            pdecl = ", ".join(f"{s['name']}: {s['sig']}" for s in psigs)
            pinits = ", ".join(f"{s['name']}: {self.wrap_some(c, m, s['conv'])}" for m, s in zip([m for m in pos if not m.get("host")], psigs))
            out.append(f"    pub(crate) fn with_handler({pdecl}{', ' if pdecl else ''}{f}: {handler}) -> {n} {{\n        {n} {{ {pinits}{', ' if pinits else ''}{f}: Some({f}), ..{n}::default() }}\n    }}\n\n")
            out.append(self.members_descriptor(c))
        return "".join(out)

    def members_descriptor(self, c: dict) -> str:
        offers = self.fill_stmt("".join(self.row_expr(m, f"self.{ident(m['name'])}") for m in c["members"] if not m.get("host")))
        return (f"    /// The descriptor Rust receives for this value: its members without the function.\n    pub(crate) fn descriptor(&self) -> Result<Json, Error> {{\n"
                f"        let {'mut ' if offers else ''}members = serde_json::Map::new();\n{offers}        Ok(Json::Object(members))\n    }}\n\n")

    def members_wire_fn(self, members: list[dict]) -> str:
        """`wire()`: the members a value gives Rust (those not host-side), the objects as their handle ids."""
        offers = self.fill_stmt("".join(self.row_expr(m, f"self.{ident(m['name'])}") for m in members if not m.get("host")))
        return (f"    /// The members this value gives Rust, the objects it holds as their handle ids.\n    pub(crate) fn wire(&self) -> Result<Json, Error> {{\n"
                f"        let {'mut ' if offers else ''}members = serde_json::Map::new();\n{offers}        Ok(Json::Object(members))\n    }}\n\n")

    def async_value_rs(self, c: dict) -> str:
        """`AsyncTool` / `AsyncSubagent`: the same value as its base, built from an asynchronous function."""
        n, base = c["name"], c["extends"]
        b = self.d["classes"][base]
        pos = [m for m in b["members"] if m.get("positional") and not m.get("host")]
        plain = [self.member_param(m) for m in pos]
        psigs = [self.param_sig(p) for p in plain]
        fn_member = next(m for m in b["members"] if m.get("host") and m["host"]["kind"] == "function")
        sig = fn_member["host"]["signature"]
        fn = FUNCTIONS[sig]
        pdecl = ", ".join(f"{s['name']}: {s['sig']}" for s in psigs)
        pargs = ", ".join(s["name"] for s in psigs)
        generic = fn["generic"] or ""
        gens = f"<{generic}{', ' if generic else ''}Fut: std::future::Future<Output = Result<{fn['ret']}, Error>> + Send + 'static>"
        return (doc(c["doc"]) + f"#[derive(Debug, Clone, Copy)]\npub struct {n};\n\nimpl {n} {{\n"
                f"    /// A {base} whose function does not hold a run thread: `is_async` is true.\n"
                f"    pub fn new{gens}({pdecl}{', ' if pdecl else ''}function: impl Fn({fn['args']}) -> Fut + Send + Sync + 'static) -> {base} {{\n"
                f"        {base}::with_handler({pargs}{', ' if pargs else ''}crate::handlers::{fn['wrap']}_async(function))\n    }}\n\n"
                f"    /// Whether the function is asynchronous: always true for a {n}.\n    pub fn is_async(&self) -> bool {{\n        true\n    }}\n}}\n\n")

    def value_class_rs(self, c: dict) -> str:
        n = c["name"]
        if c.get("extends"):
            return self.async_value_rs(c)
        borrowed = self.borrowed_handle_fn(c["creator"]) if c.get("creator", {}).get("kind") == "borrowed" else ""
        closer = ""
        if c.get("close") and not c.get("handle_kind"):
            closer = ("\n\n    /// Releases the value: it holds nothing in Rust, so there is nothing to release. Idempotent.\n    pub fn close(&self) -> Result<(), Error> {\n        Ok(())\n    }\n\n"
                      "    /// The asynchronous variant of `close`.\n    pub async fn close_async(&self) -> Result<(), Error> {\n        Ok(())\n    }")
        out = [self.value_struct(c), self.value_new(c), borrowed, self.methods_rs(c).rstrip() + closer, "\n}\n\n",
               f"impl From<&{n}> for {n} {{\n    fn from(value: &{n}) -> Self {{\n        value.clone()\n    }}\n}}\n\n"]
        return "".join(out)

    def values_rs(self) -> str:
        head = (BANNER + "#![allow(clippy::all, missing_docs, dead_code, unused_imports)]\n\nuse crate::classes::*;\nuse crate::errors::Error;\nuse crate::handlers::*;\n"
                "use crate::runtime::{blocking, cancellable, decode, encode, encode_value, Cancellation, Json};\nuse crate::types::*;\nuse crate::wire::*;\n"
                "use serde::{Deserialize, Serialize};\nuse serde_json::Map;\nuse std::collections::{BTreeMap, HashMap};\n\n")
        skip = {"Agent"}
        cs = [c for n, c in self.d["classes"].items() if n in self.value_class_names() and n not in skip]
        return head + "".join(self.value_class_rs(c) for c in cs)

    def agent_rs(self) -> str:
        c = self.d["classes"]["Agent"]
        head = (BANNER + "#![allow(clippy::all, missing_docs, dead_code, unused_imports)]\n\nuse crate::classes::*;\nuse crate::errors::Error;\nuse crate::handlers::*;\nuse crate::runtime::*;\nuse crate::types::*;\nuse crate::values::*;\nuse crate::wire::*;\nuse serde::{Deserialize, Serialize};\nuse serde_json::Map;\n"
                "use std::collections::{BTreeMap, HashMap};\nuse std::sync::{Arc, Mutex};\n\n")
        return head + self.agent_support() + self.agent_class_rs() + self.agent_stream_rs() + self.session_events_rs()
