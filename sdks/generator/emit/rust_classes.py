"""Rust emission of the classes: facades, entry classes, the agent entry methods and the stream."""

from __future__ import annotations

import json

from rust_util import BANNER, doc, ident, pascal_words, snake_words


class ClassesMixin:
    # ---- shared pieces ----
    def has_key(self, struct: str | None, key: str) -> bool:
        return bool(struct) and any(f["key"] == key for f in self.T[struct]["fields"])

    def member(self, struct: str, key: str) -> dict:
        return next(f for f in self.T[struct]["fields"] if f["key"] == key)

    def literal(self, struct: str, key: str, value) -> str:
        f = self.member(struct, key)
        t = f["type"]
        if t["k"] == "boolean":
            return "true" if value else "false"
        if t["k"] == "type":
            return f"{t['name']}::from({json.dumps(value)})"
        if t["k"] == "string":
            return f"{json.dumps(value)}.to_string()"
        raise SystemExit(f"fixed value for {struct}.{key} of type {t}")

    def result_type(self, resp: str | None, result: dict) -> tuple[str, str]:
        """(Rust return type, expression turning `response` into it)."""
        if result["kind"] == "ack":
            return "()", "let _ = response;\n        Ok(())"
        if result["kind"] == "whole":
            return self.resp_ty(resp), "Ok(response)"
        f = self.member(resp, result["field"])
        ty, _ = self.field_ty(self.T[resp], f)
        return ty, f"Ok(response.{ident(f['name'])})"

    def fills(self, request_type: str | None, fixed: dict, owner) -> list[str]:
        """The statement that layers facade options, the caller's request and the fixed members (the handle included) through
        Rust's `agent.request.layer`: Rust decides which value wins."""
        if request_type is None:
            return []
        pinned = []
        if owner.get("handle_field") and self.has_key(request_type, owner["handle_field"]):
            pinned.append(f'{json.dumps(self.member(request_type, owner["handle_field"])["key"])}: self.handle.id()?')
        for key, value in fixed.items():
            pinned.append(f'{json.dumps(self.member(request_type, key)["key"])}: {self.literal(request_type, key, value)}')
        offers = []
        for item in owner.get("constructor_fields", []) + owner.get("request_defaults", []):
            if self.has_key(request_type, item["key"]):
                offers.append(f'crate::runtime::offer(&mut base, {json.dumps(self.member(request_type, item["key"])["key"])}, &self.options.{ident(item["name"])})?;')
        if not pinned and not offers:
            return []
        base = "{ let mut base = serde_json::Map::new(); " + " ".join(offers) + " Json::Object(base) }" if offers else "Json::Null"
        fixed_layer = "serde_json::json!({" + ", ".join(pinned) + "})" if pinned else "Json::Null"
        return [f"request = self.client.layered(&request, {base}, {fixed_layer})?;"]

    def opt_ty(self, t: dict) -> str:
        """Type a facade options struct keeps a value in: an enum is kept as its text (any string is valid)."""
        if t["k"] == "type" and self.T[t["name"]]["kind"] == "enum":
            return "String"
        return self.rty(t)

    # ---- facades ----
    def facade_rs(self, f: dict) -> str:
        n = f["name"]
        has_opts = bool(f["constructor_fields"] or f["request_defaults"])
        opt_items = f["constructor_fields"] + f["request_defaults"]
        out = []
        if has_opts:
            fields = "".join(f"    pub {ident(i['name'])}: Option<{self.opt_ty(i['type'])}>,\n" for i in opt_items)
            out.append(f"/// Values the constructor of `{n}` carries and a request that leaves them unset gets.\n#[derive(Debug, Clone, Default)]\npub struct {n}Options {{\n{fields}}}\n\n")
        creator = f["creator"]
        fields = ["    client: %%CLIENT%%,\n", "    handle: Arc<HandleCell>,\n"]
        if has_opts:
            fields.append(f"    options: {n}Options,\n")
        if f["properties"]:
            fields.append(f"    created: Option<Arc<{creator['response']}>>,\n")
        if f["host_engine"]:
            fields.append("    engine: Arc<std::sync::Mutex<Option<ToolHandler>>>,\n")
        out.append(doc(f"The {n} class: {f['handle_kind'] or 'uses the handle of ' + str(f['owner_kind'])}.") + f"#[derive(Clone)]\npub struct {n} {{\n{''.join(fields)}}}\n\n")
        opts_param = f", options: {n}Options" if has_opts else ""
        opts_init = "options, " if has_opts else ""
        created_init = "created: None, " if f["properties"] else ""
        engine_init = "engine: Arc::new(std::sync::Mutex::new(None)), " if f["host_engine"] else ""
        label = n
        body = [f"impl {n} {{\n"]
        if creator:
            rq, rs = creator["request"], creator["response"]
            handle_field = self.member(rs, "handle")
            handle_expr = ("response.handle.clone()" if not self.field_ty(self.T[rs], handle_field)[1] else
                           'handle_of(response.handle.clone())?')
            created = "created: Some(Arc::new(response)), " if f["properties"] else ""
            owned = "true" if f["handle_kind"] else "true"
            opts_pass = ", options" if has_opts else ""
            body.append(f"    /// The asynchronous variant of `create`.\n    pub async fn create_async(client: &%%CLIENT%%, request: {rq}{opts_param}) -> Result<{n}, Error> {{\n"
                        f"        let client = client.clone();\n        blocking(move || {n}::create(&client, request{opts_pass})).await\n    }}\n\n")
            body.append(f"    /// Creates the handle (`{creator['op']}`) and owns it.\n    pub fn create(client: &%%CLIENT%%, request: {rq}{opts_param}) -> Result<{n}, Error> {{\n"
                        f"        let response: {rs} = client.call({json.dumps(creator['op'])}, &request)?;\n"
                        f"        let id = {handle_expr};\n"
                        f"        Ok({n} {{ client: client.clone(), handle: Arc::new(HandleCell::new(id, {owned}, {json.dumps(label)})), {opts_init}{created}{engine_init}}})\n    }}\n\n")
        if f["handle_kind"]:
            body.append(f"    /// Wraps a handle the host already holds; `close` releases it.\n    pub fn attach(client: &%%CLIENT%%, handle: impl Into<String>{opts_param}) -> {n} {{\n"
                        f"        {n} {{ client: client.clone(), handle: Arc::new(HandleCell::new(handle.into(), true, {json.dumps(label)})), {opts_init}{created_init}{engine_init}}}\n    }}\n\n")
        if f["uses_handle"]:
            body.append(f"    /// Borrows a handle another class owns; `close` never releases it.\n    pub fn borrow(client: &%%CLIENT%%, handle: impl Into<String>{opts_param}) -> {n} {{\n"
                        f"        {n} {{ client: client.clone(), handle: Arc::new(HandleCell::new(handle.into(), false, {json.dumps(label)})), {opts_init}{created_init}{engine_init}}}\n    }}\n\n")
        if not f["handle_kind"] and not f["uses_handle"] and not creator:
            body.append(f"    /// A {n} over the client: it has no handle of its own, so `close` releases nothing.\n    pub fn new(client: &%%CLIENT%%{opts_param}) -> {n} {{\n"
                        f"        {n} {{ client: client.clone(), handle: Arc::new(HandleCell::new(String::new(), false, {json.dumps(label)})), {opts_init}{created_init}{engine_init}}}\n    }}\n\n")
        # the accessor every SDK names `handle_id`
        accessor = "handle_id"
        body.append(f"    /// The handle this class is bound to.\n    pub fn {accessor}(&self) -> Result<&str, Error> {{\n        self.handle.id()\n    }}\n\n"
                    f"    /// Releases the handle (`handle.close`) when this class owns it. Idempotent; later calls fail with Rust's `handle_closed` error.\n    pub fn close(&self) -> Result<(), Error> {{\n        self.handle.close()\n    }}\n\n"
                    f"    /// The asynchronous variant of `close`.\n    pub async fn close_async(&self) -> Result<(), Error> {{\n        let this = self.clone();\n        blocking(move || this.close()).await\n    }}\n\n")
        if f["host_engine"]:
            body.append(f"    /// Installs the `{f['host_engine']}` handler the `*_with_engine` methods use when given none.\n    pub fn with_engine(&self, engine: ToolHandler) -> &Self {{\n        *crate::runtime::held(&self.engine) = Some(engine);\n        self\n    }}\n\n")
        for p in f["properties"]:
            mf = self.member(creator["response"], p["field"])
            ft, optional = self.field_ty(self.T[creator["response"]], mf)
            base = ft[len("Option<"):-1] if optional else ft
            field = f"created.{ident(mf['name'])}.clone()"
            # every property is optional in every SDK: the creator's answer has only optional members
            ret, expr = f"Option<{base}>", (field if optional else f"Some({field})")
            tail = f"        let created = self.created.as_ref()?;\n        {expr}\n"
            body.append(f"    /// `{p['field']}` of the creator's answer (absent for an attached or borrowed handle).\n    pub fn {ident(p['name'])}(&self) -> {ret} {{\n{tail}    }}\n\n")
        for m in f["methods"]:
            body.append(self.facade_method(f, m))
        for c in f["callback_methods"]:
            body.append(self.callback_method(f, c))
        for m in f["dynamic_handler_methods"]:
            body.append(self.dynamic_method(f, m))
        if f["graph"]:
            body.append(self.graph_methods(f))
        body.append("}\n\n")
        out.append("".join(body))
        return "".join(out)

    def facade_method(self, f: dict, m: dict) -> str:
        name, rq = ident(m["name"]), m["request"] or "Json"
        rt, extract = self.result_type(m["response"], m["result"])
        fills = "\n        ".join(self.fills(m["request"], m["fixed"], f))
        fills = ("        " + fills + "\n") if fills else ""
        if m["handlers"]:
            return self.handler_method(f, m, name, rq, rt, extract, fills)
        mut_line = "        let mut request = request;\n" if fills else ""
        if m["cancellable"]:
            return (doc(m["doc"], "    ") + f"    fn {name}_impl(&self, request: {rq}, cancel: Option<&Cancellation>, allow_async: bool) -> Result<{rt}, Error> {{\n{mut_line}{fills}"
                    f"        let response: {self.resp_ty(m['response'])} = self.client.call_cancellable({json.dumps(m['op'])}, &request, cancel, allow_async)?;\n        {extract}\n    }}\n\n"
                    f"    /// `{m['name']}` with the optional cancellation primitive.\n    pub fn {name}(&self, request: {rq}, cancel: Option<&Cancellation>) -> Result<{rt}, Error> {{\n        self.{name}_impl(request, cancel, false)\n    }}\n\n"
                    f"    /// The asynchronous variant of `{m['name']}`.\n    pub async fn {name}_async(&self, request: {rq}, cancel: Option<&Cancellation>) -> Result<{rt}, Error> {{\n        let this = self.clone();\n        cancellable(cancel, move |cancel| this.{name}_impl(request, cancel, true)).await\n    }}\n\n")
        return (doc(m["doc"], "    ") + f"    pub fn {name}(&self, request: {rq}) -> Result<{rt}, Error> {{\n{mut_line}{fills}"
                f"        let response: {self.resp_ty(m['response'])} = self.client.call({json.dumps(m['op'])}, &request)?;\n        {extract}\n    }}\n\n"
                f"    /// The asynchronous variant of `{m['name']}`.\n    pub async fn {name}_async(&self, request: {rq}) -> Result<{rt}, Error> {{\n        let this = self.clone();\n        blocking(move || this.{name}(request)).await\n    }}\n\n")

    def handler_method(self, f, m, name, rq, rt, extract, fills) -> str:
        params = "".join(f", {h}: Option<ToolHandler>" for h in m["handlers"])
        use = "".join(f", {h}" for h in m["handlers"])
        engine = f.get("host_engine")
        routes = []
        for h in m["handlers"]:
            src = f"{h}.or_else(|| crate::runtime::held(&self.engine).clone())" if engine == h else h
            routes.append(f"        let mut routes = routes;\n        if let Some(handler) = {src} {{\n            routes.insert({json.dumps(h)}.to_string(), handler.route());\n            names.push({json.dumps(h)}.to_string());\n        }}\n")
        route_code = "        let mut names: Vec<String> = Vec::new();\n        let routes = HashMap::new();\n" + "".join(routes)
        return (doc(m["doc"], "    ") + f"    fn {name}_impl(&self, request: {rq}{params}, cancel: Option<&Cancellation>, allow_async: bool) -> Result<{rt}, Error> {{\n{"        let mut request = request;" + chr(10) if fills else ""}{fills}{route_code}"
                f"        let response: {self.resp_ty(m['response'])} = decode(self.client.run_handlers({json.dumps(m['op'])}, encode_value(&request)?, names, routes, cancel, allow_async)?)?;\n        {extract}\n    }}\n\n"
                f"    /// `{m['name']}` with the handlers it names (each optional) and the cancellation primitive.\n    pub fn {name}(&self, request: {rq}{params}, cancel: Option<&Cancellation>) -> Result<{rt}, Error> {{\n        self.{name}_impl(request{use}, cancel, false)\n    }}\n\n"
                f"    /// The asynchronous variant of `{m['name']}`.\n    pub async fn {name}_async(&self, request: {rq}{params}, cancel: Option<&Cancellation>) -> Result<{rt}, Error> {{\n        let this = self.clone();\n        cancellable(cancel, move |cancel| this.{name}_impl(request{use}, cancel, true)).await\n    }}\n\n")

    def callback_method(self, f: dict, c: dict) -> str:
        name, rq = ident(c["name"]), c["request"]
        rt, extract = self.result_type(c["response"], c["result"])
        fills = "\n        ".join(self.fills(rq, {}, f))
        fills = ("        " + fills + "\n") if fills else ""
        entry = self.d["entries"][c["entry"].removeprefix("ish_ffi_")]
        completion = entry["completion_entry"] or c["entry"] + "_completion"
        by = (entry["dispatch"] or {}).get("by")
        reg_field = (entry["dispatch"] or {}).get("registered_field")
        reserved = [r.removeprefix("__ish_") for r in c["reserved"]]
        params = "".join(f", {r}: Option<ToolHandler>" for r in reserved)
        use = "".join(f", {r}" for r in reserved)
        reg = ""
        if reg_field and self.has_key(rq, reg_field):
            primary = f"request.{ident(self.member(rq, by)['name'])}.clone()" if by and self.has_key(rq, by) else None
            reg = ("        let mut names: Vec<String> = " + (f"{primary}.into_iter().collect();\n" if primary else "Vec::new();\n"))
            for r in reserved:
                reg += f"        if {r}.is_some() {{\n            names.push(\"__ish_{r}\".to_string());\n        }}\n"
            reg += f"        request.{ident(self.member(rq, reg_field)['name'])} = Some(names);\n"
        routes = ("        let mut routes = HashMap::new();\n" if reserved else "        let routes = HashMap::new();\n") + "".join(f"        if let Some(handler) = {r} {{\n            routes.insert(\"__ish_{r}\".to_string(), handler.route());\n        }}\n" for r in reserved)
        return (doc(f"Runs the host callback entry point `{c['entry']}`.", "    ") + f"    fn {name}_impl(&self, request: {rq}, handler: ToolHandler{params}, cancel: Option<&Cancellation>, allow_async: bool) -> Result<{rt}, Error> {{\n        let mut request = request;\n{fills}{reg}{routes}"
                f"        let response: {self.resp_ty(c['response'])} = decode(self.client.run_entry_call({json.dumps(completion)}, encode_value(&request)?, Some(handler.route()), routes, cancel, allow_async, 0)?)?;\n        {extract}\n    }}\n\n"
                f"    /// `{c['name']}`: the request, the host handler that serves every callback and the cancellation primitive.\n    pub fn {name}(&self, request: {rq}, handler: ToolHandler{params}, cancel: Option<&Cancellation>) -> Result<{rt}, Error> {{\n        self.{name}_impl(request, handler{use}, cancel, false)\n    }}\n\n"
                f"    /// The asynchronous variant of `{c['name']}`.\n    pub async fn {name}_async(&self, request: {rq}, handler: ToolHandler{params}, cancel: Option<&Cancellation>) -> Result<{rt}, Error> {{\n        let this = self.clone();\n        cancellable(cancel, move |cancel| this.{name}_impl(request, handler{use}, cancel, true)).await\n    }}\n\n")

    def dynamic_method(self, f: dict, m: dict) -> str:
        name, rq = ident(m["name"]), m["request"]
        rt, extract = self.result_type(m["response"], m["result"])
        fills = "\n        ".join(self.fills(rq, {}, f))
        fills = ("        " + fills + "\n") if fills else ""
        return (doc(f"Runs `{m['op']}` with one host handler per registered name (the names `register` answered).", "    ") + f"    fn {name}_impl(&self, request: {rq}, handlers: BTreeMap<String, ToolHandler>, cancel: Option<&Cancellation>, allow_async: bool) -> Result<{rt}, Error> {{\n{"        let mut request = request;" + chr(10) if fills else ""}{fills}"
                f"        let names: Vec<String> = handlers.keys().cloned().collect();\n        let routes = handlers.into_iter().map(|(k, h)| (k, h.route())).collect();\n"
                f"        let response: {self.resp_ty(m['response'])} = decode(self.client.run_handlers({json.dumps(m['op'])}, encode_value(&request)?, names, routes, cancel, allow_async)?)?;\n        {extract}\n    }}\n\n"
                f"    /// `{m['name']}`: the request, the handlers by registered name and the cancellation primitive.\n    pub fn {name}(&self, request: {rq}, handlers: BTreeMap<String, ToolHandler>, cancel: Option<&Cancellation>) -> Result<{rt}, Error> {{\n        self.{name}_impl(request, handlers, cancel, false)\n    }}\n\n"
                f"    /// The asynchronous variant of `{m['name']}`.\n    pub async fn {name}_async(&self, request: {rq}, handlers: BTreeMap<String, ToolHandler>, cancel: Option<&Cancellation>) -> Result<{rt}, Error> {{\n        let this = self.clone();\n        cancellable(cancel, move |cancel| this.{name}_impl(request, handlers, cancel, true)).await\n    }}\n\n")

    def graph_methods(self, f: dict) -> str:
        g = f["graph"]
        rq, rs = g["run_request"], g["run_response"]
        vrq, vrs = g["validate_request"], g["validate_response"]
        fills = "\n        ".join(self.fills(rq, {}, f))
        fills = ("        " + fills + "\n") if fills else ""
        vfills = "\n        ".join(self.fills(vrq, {}, f))
        vfills = ("        " + vfills + "\n") if vfills else ""
        reg = self.member(rq, "registered_handlers")
        completion = self.d["entries"][g["run_entry"].removeprefix("ish_ffi_")]["completion_entry"] or g["run_entry"] + "_completion"
        return (f"    /// Validates a graph definition or a graph builder handle (`{g['validate_op']}`).\n    pub fn validate_graph(&self, request: {vrq}) -> Result<{vrs}, Error> {{\n        let mut request = request;\n{vfills}"
                f"        self.client.call({json.dumps(g['validate_op'])}, &request)\n    }}\n\n"
                f"    /// The asynchronous variant of `validate_graph`.\n    pub async fn validate_graph_async(&self, request: {vrq}) -> Result<{vrs}, Error> {{\n        let this = self.clone();\n        blocking(move || this.validate_graph(request)).await\n    }}\n\n"
                f"    fn run_graph_impl(&self, request: {rq}, handlers: BTreeMap<String, ToolHandler>, fallback: Option<ToolHandler>, cancel: Option<&Cancellation>, allow_async: bool) -> Result<{rs}, Error> {{\n        let mut request = request;\n{fills}"
                f"        if fallback.is_none() {{\n            request.{ident(reg['name'])} = Some(handlers.keys().cloned().collect());\n        }}\n"
                f"        let routes = handlers.into_iter().map(|(k, h)| (k, h.route())).collect();\n"
                f"        decode(self.client.run_entry_call({json.dumps(completion)}, encode_value(&request)?, fallback.map(|h| h.route()), routes, cancel, allow_async, 0)?)\n    }}\n\n"
                f"    /// Runs the graph with one step handler per node handler name, an optional fallback handler and the cancellation primitive.\n    pub fn run_graph(&self, request: {rq}, handlers: BTreeMap<String, ToolHandler>, fallback: Option<ToolHandler>, cancel: Option<&Cancellation>) -> Result<{rs}, Error> {{\n        self.run_graph_impl(request, handlers, fallback, cancel, false)\n    }}\n\n"
                f"    /// The asynchronous variant of `run_graph`.\n    pub async fn run_graph_async(&self, request: {rq}, handlers: BTreeMap<String, ToolHandler>, fallback: Option<ToolHandler>, cancel: Option<&Cancellation>) -> Result<{rs}, Error> {{\n        let this = self.clone();\n        cancellable(cancel, move |cancel| this.run_graph_impl(request, handlers, fallback, cancel, true)).await\n    }}\n\n")

    def facades_rs(self) -> str:
        head = (BANNER + "#![allow(clippy::all, missing_docs)]\n\nuse crate::client::%%CLIENT%%;\nuse crate::error::Error;\nuse crate::handlers::ToolHandler;\n"
                "use crate::runtime::{blocking, cancellable, decode, encode_value, handle_of, Cancellation, HandleCell, Json};\nuse crate::types::*;\nuse std::collections::{BTreeMap, HashMap};\nuse std::sync::Arc;\n\n")
        return head + "".join(self.facade_rs(f) for f in self.d["facades"].values())

    # ---- entry classes (fleet, HTTP server), the persistence connector and the agent entry points ----
    def entry_class_rs(self, c: dict) -> str:
        n = c["name"]
        h = c["handlers"]
        names_field = self.member(c["request"], h["names_field"])
        names_ty = self.rty(names_field["type"]["of"])
        creator_resp = c["response"]
        handle_field = self.member(creator_resp, "handle")
        handle_expr = ("response.handle.clone()" if not self.field_ty(self.T[creator_resp], handle_field)[1] else
                       'handle_of(response.handle.clone())?')
        owner = {"handle_field": "handle", "constructor_fields": [], "request_defaults": []}
        methods = []
        for m in c["methods"]:
            rq = m["request"] or "Json"
            rt, extract = self.result_type(m["response"], m["result"])
            fills = "\n        ".join(self.fills(m["request"], {}, owner))
            fills = ("        " + fills + "\n") if fills else ""
            methods.append(doc(m["doc"], "    ") + f"    pub fn {ident(m['name'])}(&self, request: {rq}) -> Result<{rt}, Error> {{\n        let mut request = request;\n{fills}"
                           f"        let response: {self.resp_ty(m['response'])} = self.client.call({json.dumps(m['op'])}, &request)?;\n        {extract}\n    }}\n\n"
                           f"    /// The asynchronous variant of `{m['name']}`.\n    pub async fn {ident(m['name'])}_async(&self, request: {rq}) -> Result<{rt}, Error> {{\n        let this = self.clone();\n        blocking(move || this.{ident(m['name'])}(request)).await\n    }}\n\n")
        return (doc(c["doc"]) + f"#[derive(Clone)]\npub struct {n} {{\n    client: %%CLIENT%%,\n    handle: Arc<HandleCell>,\n    opened: Arc<{creator_resp}>,\n}}\n\n"
                f"impl {n} {{\n    /// The open call's answer, as Rust gave it (an HTTP server: its host, port, max_body_bytes and public_base_url).\n    pub fn opened(&self) -> &{creator_resp} {{\n        &self.opened\n    }}\n\n    /// The handle of the opened object.\n    pub fn handle_id(&self) -> Result<&str, Error> {{\n        self.handle.id()\n    }}\n\n"
                f"    /// Releases the handle (`handle.close`); Rust ends the host session with its closed notice. Idempotent.\n    pub fn close(&self) -> Result<(), Error> {{\n        self.handle.close()\n    }}\n\n"
                f"    /// The asynchronous variant of `close`.\n    pub async fn close_async(&self) -> Result<(), Error> {{\n        let this = self.clone();\n        blocking(move || this.close()).await\n    }}\n\n"
                + "".join(methods).rstrip() + "\n}\n\n"
                f"impl %%CLIENT%% {{\n    /// {c['doc']} The handlers' names are the request's `{h['names_field']}`.\n    pub fn {c['open']}(&self, request: {c['request']}, handlers: BTreeMap<String, ToolHandler>) -> Result<{n}, Error> {{\n        self.require_open()?;\n        let mut request = request;\n"
                f"        request.{ident(names_field['name'])} = Some(handlers.keys().filter(|k| ![{', '.join(json.dumps(x) for x in h.get('unlisted', []))}].contains(&&k[..])).map(|k| {names_ty}::from(k.to_string())).collect());\n"
                f"        let session = Session::new(HashMap::new(), Some(ToolHandler::table(handlers)), true, vec![{json.dumps(c['close_notice'])}.to_string()]);\n"
                f"        let data = open_retained(ish_core::ffi::{c['entry']}, &encode(&request)?, session, 0)?;\n"
                f"        let response: {creator_resp} = decode(data)?;\n        let id = {handle_expr};\n"
                f"        Ok({n} {{ client: self.clone(), handle: Arc::new(HandleCell::new(id, true, {json.dumps(n)})), opened: Arc::new(response) }})\n    }}\n\n"
                f"    /// The asynchronous variant of `{c['open']}`.\n    pub async fn {c['open']}_async(&self, request: {c['request']}, handlers: BTreeMap<String, ToolHandler>) -> Result<{n}, Error> {{\n        let client = self.clone();\n        blocking(move || client.{c['open']}(request, handlers)).await\n    }}\n}}\n\n")

    def connector_rs(self) -> str:
        c = self.d["connector"]
        rq = c["request"]
        resp = self.d["entries"][c["spec_entry"].removeprefix("ish_ffi_")]["response"]
        return (f"impl %%CLIENT%% {{\n    /// {c['doc']}\n    pub fn {c['open']}(&self, request: {rq}, storage: StorageHandler, storage_close: Option<StorageCloseHandler>) -> Result<PersistenceStore, Error> {{\n        self.require_open()?;\n"
                f"        let mut routes = HashMap::new();\n        routes.insert(\"__ish_storage\".to_string(), storage.route());\n"
                f"        let session = Session::new(routes, None, true, vec![{json.dumps(c['close_notice'])}.to_string()]);\n"
                f"        if let Some(close) = storage_close {{\n            session.on_closed(Box::new(move || {{\n                run_work(close.work(None));\n            }}));\n        }}\n"
                f"        let data = open_retained(ish_core::ffi::{c['entry']}, &encode(&request)?, session, 0)?;\n"
                f"        let response: {resp} = decode(data)?;\n        let id = {'response.handle.clone()' if not self.field_ty(self.T[resp], self.member(resp, 'handle'))[1] else 'handle_of(response.handle.clone())?'};\n"
                f"        Ok(PersistenceStore::attach(self, id))\n    }}\n\n"
                f"    /// The asynchronous variant of `{c['open']}`.\n    pub async fn {c['open']}_async(&self, request: {rq}, storage: StorageHandler, storage_close: Option<StorageCloseHandler>) -> Result<PersistenceStore, Error> {{\n        let client = self.clone();\n        blocking(move || client.{c['open']}(request, storage, storage_close)).await\n    }}\n}}\n\n")

    def agent_rs(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        mask_rows = "".join(f"        ({f['mask']}, {json.dumps(f['callback'])}, handlers.{f['name']}.as_ref().map(|h| h.clone().route())),\n" for f in ah["fields"] if f.get("mask"))
        classes = "".join(self.entry_class_rs(c) for c in self.d["entry_classes"])
        stream_resp = self.member("AgentStreamAdvanceResponse", "event")
        return (BANNER + """#![allow(clippy::all, missing_docs)]

use crate::client::%%CLIENT%%;
use crate::error::Error;
use crate::facades::PersistenceStore;
use crate::handlers::*;
use crate::runtime::*;
use crate::types::*;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

/// The host primitives (tools, then workflows, then host subagents) as the facts `agent.request.compose` takes.
fn host_primitives(handlers: &AgentHandlers) -> Vec<Json> {
    let tools = handlers.tools.iter().map(|t| serde_json::json!({"kind": "tool", "name": t.descriptor.as_ref().and_then(|d| d.name.clone()), "has_executor": t.handler.is_some(), "descriptor": t.descriptor}));
    let workflows = handlers.workflows.iter().map(|w| serde_json::json!({"kind": "workflow", "name": w.descriptor.as_ref().and_then(|d| d.name.clone()), "has_executor": w.handler.is_some(), "descriptor": w.descriptor}));
    let subagents = handlers.host_subagents.iter().map(|s| serde_json::json!({"kind": "host_subagent", "name": s.descriptor.as_ref().and_then(|d| d.name.clone()), "has_executor": s.handler.is_some(), "descriptor": s.descriptor}));
    tools.chain(workflows).chain(subagents).map(present).collect()
}

/// The members of an object that are given: an unset member is absent on the wire, never null.
fn present(value: Json) -> Json {
    match value {
        Json::Object(members) => Json::Object(members.into_iter().filter(|(_, member)| !member.is_null()).collect()),
        other => other,
    }
}

/// The model arguments the host provides itself.
fn model_arguments(_request: &AgentRunRequest, handlers: &AgentHandlers) -> Vec<Json> {
    [("model_provider", handlers.model.is_some()), ("draft_model_provider", handlers.draft_model.is_some())]
        .into_iter()
        .filter(|(_, given)| *given)
        .map(|(field, _)| serde_json::json!({"field": field, "host_provider": true}))
        .collect()
}

/// The host facts of `agent.request.compose`: what the host provides, never what to do with it.
fn host_facts(request: &AgentRunRequest, handlers: &AgentHandlers) -> Result<Json, Error> {
    let facts = [
        ("primitives", Json::Array(host_primitives(handlers))),
        ("persistence_hooks", serde_json::json!(handlers.host_persistence.keys().collect::<Vec<_>>())),
        ("model_arguments", Json::Array(model_arguments(request, handlers))),
        ("model_provider_options", encode_value(&request.model)?),
    ];
    Ok(Json::Object(facts.into_iter().filter(|(_, value)| !value.is_null()).map(|(key, value)| (key.to_string(), value)).collect()))
}

/// The routes of the host tools, workflows and host subagents, named in the order Rust's answer gives.
fn primitive_routes(handlers: &AgentHandlers, order: &[String]) -> HashMap<String, Route> {
    let table = handlers.tools.iter().map(|t| t.handler.clone()).chain(handlers.workflows.iter().map(|w| w.handler.clone())).chain(handlers.host_subagents.iter().map(|s| s.handler.clone()));
    let served = handlers.tools.len() + handlers.workflows.len();
    let table: Vec<Option<ToolHandler>> = table.collect();
    // a primitive without a handler has no callback registered: Rust answers its not-registered error when it is called
    let named: Vec<(bool, String, ToolHandler)> = order.iter().enumerate().filter_map(|(index, name)| table.get(index).and_then(|handler| handler.clone()).map(|handler| (index < served, name.clone(), handler))).collect();
    let mut routes: HashMap<String, Route> = named.iter().filter(|row| row.0).map(|row| (row.1.clone(), row.2.clone().route())).collect();
    let subagents: BTreeMap<String, ToolHandler> = named.iter().filter(|row| !row.0).map(|row| (row.1.clone(), row.2.clone())).collect();
    for (callback, route) in [
        (subagents.iter().next().map(|_| "__ish_host_subagent"), ToolHandler::selected(subagents, "subagent_name", "subagent")),
        (handlers.host_persistence.iter().next().map(|_| "__ish_host_persistence"), ToolHandler::selected(handlers.host_persistence.clone(), "hook", "host_persistence")),
    ] {
        if let Some(callback) = callback {
            routes.insert(callback.to_string(), route);
        }
    }
    routes
}

/// Adds the route of every handler the host gave and returns the handler mask of the call.
fn handler_routes(handlers: &AgentHandlers, routes: &mut HashMap<String, Route>) -> u32 {
    let given: Vec<(u32, &str, Option<Route>)> = vec![
""" + mask_rows + """    ];
    given.into_iter().filter_map(|(mask, callback, route)| route.map(|route| (mask, callback, route))).fold(0u32, |all, (mask, callback, route)| {
        routes.insert(callback.to_string(), route);
        all | mask
    })
}

impl %%CLIENT%% {
    /// Reports the handlers' facts to `agent.request.compose` and builds the table of handlers Rust's answer names.
    fn compose_agent(&self, request: &AgentRunRequest, handlers: &AgentHandlers) -> Result<(Json, HashMap<String, Route>, u32), Error> {
        let composed: Json = self.call_value("agent.request.compose", &serde_json::json!({"request": request, "host": host_facts(request, handlers)?}))?;
        let order: Vec<String> = decode(composed["primitive_order"].clone())?;
        let mut routes = primitive_routes(handlers, &order);
        let mask = handler_routes(handlers, &mut routes);
        Ok((composed["request"].clone(), routes, mask))
    }

    fn agent_run_impl(&self, request: AgentRunRequest, handlers: AgentHandlers, cancel: Option<&Cancellation>, allow_async: bool) -> Result<AgentRunResponse, Error> {
        self.require_open()?;
        let (composed, mut routes, mut mask) = self.compose_agent(&request, &handlers)?;
        if let Some(stream) = &handlers.stream {
            mask |= 32;
            routes.insert("__ish_event".into(), stream.clone().route());
        }
        decode(self.run_entry_call("ish_ffi_agent_run_completion_v2", composed, None, routes, cancel, allow_async, mask)?)
    }

    /// Runs the agent (`agent.run`): the request, the handlers and the cancellation primitive.
    pub fn agent_run(&self, request: AgentRunRequest, handlers: AgentHandlers, cancel: Option<&Cancellation>) -> Result<AgentRunResponse, Error> {
        self.agent_run_impl(request, handlers, cancel, false)
    }

    /// The asynchronous variant of `agent_run`.
    pub async fn agent_run_async(&self, request: AgentRunRequest, handlers: AgentHandlers, cancel: Option<&Cancellation>) -> Result<AgentRunResponse, Error> {
        let client = self.clone();
        cancellable(cancel, move |cancel| client.agent_run_impl(request, handlers, cancel, true)).await
    }

    fn agent_stream_impl(&self, request: AgentRunRequest, handlers: AgentHandlers, cancel: Option<&Cancellation>, allow_async: bool) -> Result<AgentStream, Error> {
        self.require_open()?;
        let opened: AgentStreamOpenResponse = self.call("agent.stream.open", &AgentStreamOpenRequest::default())?;
        let id = handle_of(opened.stream.clone())?;
        let (mut composed, routes, mask) = self.compose_agent(&request, &handlers)?;
        composed["stream_handle"] = Json::String(id.clone());
        let session = Session::new(routes, None, allow_async, Vec::new());
        let receiver = spawn_entry("ish_ffi_agent_run_completion_v2", &encode(&composed)?, &session, cancel, 0, call_mask(mask, allow_async))?;
        Ok(AgentStream { client: self.clone(), stream: Arc::new(HandleCell::of_subject(id, "stream")), _session: session, _done: Arc::new(Mutex::new(Some(receiver))), pending: Arc::new(Mutex::new(None)) })
    }

    /// Starts an agent stream (`agent.stream.open` and the run entry point); the run starts with the first pull.
    pub fn agent_stream(&self, request: AgentRunRequest, handlers: AgentHandlers, cancel: Option<&Cancellation>) -> Result<AgentStream, Error> {
        self.agent_stream_impl(request, handlers, cancel, false)
    }

    /// The asynchronous variant of `agent_stream`.
    pub async fn agent_stream_async(&self, request: AgentRunRequest, handlers: AgentHandlers, cancel: Option<&Cancellation>) -> Result<AgentStream, Error> {
        let client = self.clone();
        cancellable(cancel, move |cancel| client.agent_stream_impl(request, handlers, cancel, true)).await
    }

    /// Runs one completion entry point with the handlers given (a route per callback name, an optional fallback).
    pub(crate) fn run_entry_call(&self, entry: &str, payload: Json, fallback: Option<Route>, routes: HashMap<String, Route>, cancel: Option<&Cancellation>, allow_async: bool, mask: u32) -> Result<Json, Error> {
        self.require_open()?;
        let session = Session::new(routes, fallback, allow_async, Vec::new());
        run_entry(entry, &encode(&payload)?, session, cancel, 0, call_mask(mask, allow_async))
    }

    /// Runs an operation through `ish_ffi_call_with_completion_handlers` with the named handlers.
    pub(crate) fn run_handlers(&self, operation: &str, mut payload: Json, names: Vec<String>, routes: HashMap<String, Route>, cancel: Option<&Cancellation>, allow_async: bool) -> Result<Json, Error> {
        payload["registered_handlers"] = serde_json::json!(names);
        self.run_entry_call("ish_ffi_call_with_completion_handlers", serde_json::json!({"operation": operation, "payload": payload}), None, routes, cancel, allow_async, 0)
    }
}

/// One Rust pull stream of an agent run: synchronous iteration, asynchronous iteration (`next_async`), `result` and `close`.
#[derive(Clone)]
pub struct AgentStream {
    client: %%CLIENT%%,
    stream: Arc<HandleCell>,
    _session: Arc<Session>,
    _done: Arc<Mutex<Option<std::sync::mpsc::Receiver<String>>>>,
    pending: Arc<Mutex<Option<Pending>>>,
}

impl AgentStream {
    /// Takes the next event; None at the end (`agent.stream.advance`).
    #[allow(clippy::should_implement_trait)]
    pub fn next(&self) -> Result<Option<""" + self.rty(stream_resp["type"]) + """>, Error> {
        let id = self.stream.id()?.to_string();
        let response: Result<AgentStreamAdvanceResponse, Error> = self.client.call("agent.stream.advance", &AgentStreamAdvanceRequest { stream: Some(id), ..AgentStreamAdvanceRequest::default() }).map_err(|error| error.with_cause(&self._session));
        // The end of the stream (its last event or its error) releases what the call held.
        if response.as_ref().map_or(true, |response| response.event.is_none()) {
            self._session.end();
        }
        let response = response?;
        Ok(response.event)
    }

    /// The asynchronous variant of `next`.
    pub async fn next_async(&self) -> Result<Option<""" + self.rty(stream_resp["type"]) + """>, Error> {
        let this = self.clone();
        blocking(move || this.next()).await
    }

    /// Adds `n` to the outstanding demand (`agent.stream.demand`).
    pub fn request(&self, n: i64) -> Result<AgentStreamDemandResponse, Error> {
        self.client.call("agent.stream.demand", &AgentStreamDemandRequest { stream: Some(self.stream.id()?.to_string()), n: Some(n), ..AgentStreamDemandRequest::default() })
    }

    /// The asynchronous variant of `request`.
    pub async fn request_async(&self, n: i64) -> Result<AgentStreamDemandResponse, Error> {
        let this = self.clone();
        blocking(move || this.request(n)).await
    }

    /// Waits for the run and returns its response; None after an early stop (`agent.stream.result`).
    pub fn result(&self) -> Result<Option<AgentRunResponse>, Error> {
        let response = self.client.call::<_, Json>("agent.stream.result", &AgentStreamResultRequest { stream: Some(self.stream.id()?.to_string()), ..AgentStreamResultRequest::default() }).map_err(|error| error.with_cause(&self._session));
        self._session.end();
        let response = response?;
        match response.get("result") {
            None | Some(Json::Null) => Ok(None),
            Some(value) => decode(value.clone()).map(Some),
        }
    }

    /// The asynchronous variant of `result`.
    pub async fn result_async(&self) -> Result<Option<AgentRunResponse>, Error> {
        let this = self.clone();
        blocking(move || this.result()).await
    }

    /// Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent.
    pub fn close(&self) -> Result<(), Error> {
        let stop = match self.stream.id() {
            Ok(id) => self.client.call::<_, AgentStreamCloseResponse>("agent.stream.close", &AgentStreamCloseRequest { stream: Some(id.to_string()), ..AgentStreamCloseRequest::default() }).map(|_| ()),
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
    type Item = Result<""" + self.rty(stream_resp["type"]) + """, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        AgentStream::next(self).transpose()
    }
}

/// Asynchronous iteration: the stream is a `futures::Stream` of the same events.
impl futures::Stream for AgentStream {
    type Item = Result<""" + self.rty(stream_resp["type"]) + """, Error>;

    fn poll_next(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let mut slot = crate::runtime::held(&this.pending);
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

type Pending = std::pin::Pin<Box<dyn std::future::Future<Output = Option<Result<""" + self.rty(stream_resp["type"]) + """, Error>>> + Send>>;

""" + classes + self.connector_rs())

    def ops_rs(self) -> str:
        """The operation names the runtime asks Rust for, spelled outside the runtime (the runtime itself is operation-agnostic)."""
        used = {"HOST_STATE_REQUIRE": "host.state.require", "HANDLE_CLOSE": "handle.close"}
        missing = [v for v in used.values() if v not in self.ops]
        if missing:
            raise SystemExit(f"rust emitter: the runtime uses operations the ABI does not have: {missing}")
        rows = "".join(f"pub(crate) const {k}: &str = {json.dumps(v)};\n" for k, v in used.items())
        return BANNER + "//! The operation names the runtime asks Rust for.\n\n" + rows

    def lib_rs(self) -> str:
        return BANNER + """//! The ISH Harness Rust SDK: the typed public API over the Rust core, generated from the one SDK description
//! (sdks/generator/describe/api.json). It calls the core's operation dispatcher in-process; there is no C ABI layer.
#![allow(clippy::all)]

mod agent;
mod client;
mod error;
mod facades;
mod handlers;
mod ops;
mod runtime;
#[cfg(test)]
mod envelope_tests;
mod types;

pub use agent::*;
pub use client::{%%CLIENT%%, ClientOptions};
pub use error::*;
pub use facades::*;
pub use handlers::*;
pub use runtime::{Cancellation, ModelChunks};
pub use types::*;
"""
