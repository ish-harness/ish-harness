"""Rust emission of the classes (api.json `classes`): handle classes, static classes and value classes.

A value class is built from its members and never calls Rust. A handle class a caller constructs (`Type::new`) runs its creator at
construction (it can fail) and keeps the handle and the creator's response; its optional members are the fluent `<Type>Options`. A method takes its required members as positional parameters, then required functions or tools; its
optional members and host options (cancellation, optional functions) live in the request type of the `_with` form (rules 4, 14, 16, 23).
"""

from __future__ import annotations

import json

from rust_util import BANNER, FUNCTIONS, doc, ident, pascal_words, snake_words

class ClassesMixin:
    @staticmethod
    def visibility(member: dict) -> str:
        """An option that holds a function in the form Rust calls is set through its typed setter only."""
        host = member.get("host") or {}
        raw = host.get("kind") == "function" and FUNCTIONS[host["signature"]]["handler"] == "ToolHandler"
        return "pub(crate)" if raw else "pub"

    # ---- the description's classes ----
    def class_list(self, internal: bool = False) -> list[dict]:
        return [c for c in self.d["classes"].values() if bool(c.get("internal")) == internal]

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

    def json_literal(self, value) -> str:
        return f"Json::from({json.dumps(value)})"

    # ---- parameters ----
    def param_sig(self, p: dict, n: int = 0) -> dict:
        """How a positional parameter is declared and converted: its signature type, its owned type and the conversion of its argument."""
        name = ident(p["name"])
        if name in ("request", "payload", "base", "fixed", "cancel", "allow_async", "names", "routes", "response", "this", "nodes", "table"):
            name += "_"  # a positional parameter never shares the name of a local of the generated body
        kind = p["kind"]
        if kind in ("tools", "subagents"):
            item = p["item"]
            return {"name": name, "sig": f"impl IntoIterator<Item = impl Into<{item}>>", "owned": f"Vec<{item}>", "conv": f"{name}.into_iter().map(Into::into).collect()", "generic": None}
        if kind == "function":
            fn = FUNCTIONS[p["signature"]]
            generic = fn["generic"].replace("R:", f"R{n}:") if fn["generic"] else None
            ret = fn["ret"].replace("R", f"R{n}") if fn["ret"] == "R" else fn["ret"]
            bound = f"Fn({fn['args']}) -> Result<{ret}, Error> + Send + Sync + 'static"
            return {"name": name, "sig": f"impl {bound}", "owned": fn["handler"], "conv": f"crate::handlers::{fn['wrap']}({name})", "generic": generic}
        t = p["type"]
        handle = p.get("handle")
        if handle:
            cls = handle["class"]
            if handle.get("list"):
                return {"name": name, "sig": f"impl IntoIterator<Item = impl Into<{cls}>>", "owned": f"Vec<{cls}>", "conv": f"{name}.into_iter().map(Into::into).collect()", "generic": None}
            return {"name": name, "sig": f"impl Into<{cls}>", "owned": cls, "conv": f"{name}.into()", "generic": None}
        k = t["k"]
        owned = self.rty(t)
        if k == "list":
            of = self.rty(t["of"])
            return {"name": name, "sig": f"impl IntoIterator<Item = impl Into<{of}>>", "owned": owned, "conv": f"{name}.into_iter().map(Into::into).collect()", "generic": None}
        if k == "map":
            of = self.rty(t["of"])
            return {"name": name, "sig": f"impl IntoIterator<Item = (impl Into<String>, impl Into<{of}>)>", "owned": owned,
                    "conv": f"{name}.into_iter().map(|(key, value)| (key.into(), value.into())).collect()", "generic": None}
        return {"name": name, "sig": f"impl Into<{owned}>", "owned": owned, "conv": f"{name}.into()", "generic": None}

    def param_put(self, p: dict, sig: dict) -> str:
        """The statement placing an owned positional parameter into the request payload `payload`."""
        name = sig["name"]
        kind = p["kind"]
        if kind in ("tools", "subagents"):
            return ""  # served as handlers by the call kind
        if kind == "function":
            return ""
        key = json.dumps(p.get("key", p["name"]))
        handle = p.get("handle")
        if handle:
            if handle.get("list"):
                return f"        crate::runtime::put_json(&mut payload, {key}, Json::Array({name}.iter().map(|object| object.handle_id().map(Json::from)).collect::<Result<Vec<Json>, Error>>()?));\n"
            return f"        crate::runtime::put_json(&mut payload, {key}, Json::from({name}.handle_id()?));\n"
        if (p.get("type") or {}).get("k") == "bytes":
            return f"        crate::runtime::put_json(&mut payload, {key}, Json::String(crate::runtime::serde_bytes::encode(&{name})));\n"  # binary data is base64 on the wire
        return f"        crate::runtime::put(&mut payload, {key}, &{name})?;\n"

    def result_type(self, m: dict) -> tuple[str, str]:
        """(Rust return type, expression turning `response` into it)."""
        r = m["result"]
        resp = m["response"]
        if r["kind"] == "ack":
            return "()", "let _ = response;\n        Ok(())"
        if r["kind"] == "whole":
            return self.resp_ty(resp), "Ok(response)"
        if r["kind"] == "object":
            cls = r["class"]
            return cls, f"{cls}::opened(response.{ident(self.member(resp, r['handle_field'])['name'])})"
        f = self.member(resp, r["field"])
        s = self.shape(self.T[resp], f)
        return s["ty"], f"Ok(response.{ident(f['name'])})"

    # ---- members ----
    def pseudo(self, c: dict) -> dict:
        return {"name": c["name"]}

    def member_decl(self, c: dict, m: dict) -> tuple[str, str]:
        """(the struct field's Rust type, its initial value) of a class member."""
        s = self.shape(self.pseudo(c), m)
        return s["ty"], self.initial(c, m)

    def initial(self, c: dict, m: dict) -> str:
        """What a member holds before the caller sets it: an optional member is unset (`None`), a plain one is its type's zero."""
        return "None" if self.shape(self.pseudo(c), m)["optional"] else "Default::default()"

    def row_expr(self, m: dict, expr: str) -> str:
        """The row (`crate::runtime::Row`) of the class member `expr`, empty for a host member."""
        key = json.dumps(m["key"])
        s = self.shape({"name": "_"}, m)
        if m.get("host"):
            return ""
        if m.get("handle"):
            if m["handle"].get("list") and m.get("render") == "optional":
                return f"            crate::runtime::row_handles_opt({key}, &{expr}),\n"
            if m["handle"].get("list"):
                return f"            crate::runtime::row_handles({key}, &{expr}),\n"
            if m.get("render") == "plain":
                return f"            crate::runtime::row_handle_set({key}, &{expr}),\n"
            return f"            crate::runtime::row_handle({key}, &{expr}),\n"
        if s["optional"]:
            return f"            crate::runtime::row({key}, &{expr}),\n"
        return f"            crate::runtime::row_plain({key}, &{expr}),\n"

    def fill_stmt(self, rows: str, target: str = "members") -> str:
        """The statement putting every given member of `rows` into the JSON object `target` (one lookup, no decision per member)."""
        return f"        crate::runtime::fill(&mut {target}, [\n{rows}        ])?;\n" if rows else ""

    def offer_stmt(self, m: dict, expr: str, target: str = "members") -> str:
        """The statement putting the class member `expr` (a place) into the JSON object `target` when set."""
        key = json.dumps(m["key"])
        s = self.shape({"name": "_"}, m)
        if m.get("host"):
            return ""
        if m.get("handle"):
            if m["handle"].get("list") and m.get("render") == "optional":
                return (f"        if let Some(list) = &{expr} {{\n            let ids = list.iter().map(|object| object.handle_id().map(Json::from)).collect::<Result<Vec<Json>, Error>>()?;\n"
                        f"            {target}.insert({key}.to_string(), Json::Array(ids));\n        }}\n")
            if m["handle"].get("list"):
                return (f"        let ids = {expr}.iter().map(|object| object.handle_id().map(Json::from)).collect::<Result<Vec<Json>, Error>>()?;\n"
                        f"        crate::runtime::offer_plain(&mut {target}, {key}, &ids)?;\n")
            if m.get("render") == "plain":
                return f"        if {expr}.is_set() {{\n            {target}.insert({key}.to_string(), Json::from({expr}.handle_id()?));\n        }}\n"
            return f"        if let Some(object) = &{expr} {{\n            {target}.insert({key}.to_string(), Json::from(object.handle_id()?));\n        }}\n"
        if s["optional"]:
            return f"        crate::runtime::offer(&mut {target}, {key}, &{expr})?;\n"
        return f"        crate::runtime::offer_plain(&mut {target}, {key}, &{expr})?;\n"

    # ---- class structs ----
    def is_eager(self, c: dict) -> bool:
        """A handle class whose handle Rust makes when the object is constructed (or that a call returns): its creator is an operation or an entry."""
        return c["kind"] == "handle" and bool(c.get("handle_kind")) and (c.get("creator") or {}).get("kind") in ("operation", "entry")

    def options_name(self, c: dict) -> str:
        """`<Type>Options`; `<Type>OptionsInit` when that name is a schema type (`HttpServerOptions`)."""
        name = c["name"] + "Options"
        return name + "Init" if name in self.T else name

    def optional_members(self, c: dict) -> list[dict]:
        return [m for m in c.get("members", []) if not m.get("positional")]

    def eager_struct(self, c: dict) -> str:
        n = c["name"]
        members = c.get("members", [])
        pos = [m for m in members if m.get("positional")]
        opt = self.optional_members(c)
        on = self.options_name(c)
        fields = "".join(f"    pub(crate) {ident(m['name'])}: {self.shape(self.pseudo(c), m)['ty']},\n" for m in members)
        extra = "    pub(crate) nodes: Arc<std::sync::Mutex<BTreeMap<String, ToolHandler>>>,\n" if self.stores_nodes(c) else ""
        nodes_init = ["nodes: Arc::new(std::sync::Mutex::new(BTreeMap::new()))"] if self.stores_nodes(c) else []
        out = [doc(c["doc"]), f"#[derive(Clone)]\npub struct {n} {{\n{fields}    held: Arc<Held>,\n{extra}}}\n\n"]
        if opt:
            setters = "".join(self.setter(self.pseudo(c), m, self.shape(self.pseudo(c), m)) for m in opt)
            ofields = "".join(doc(m.get("doc", ""), "    ") + f"    {self.visibility(m)} {ident(m['name'])}: {self.shape(self.pseudo(c), m)['ty']},\n" for m in opt)
            out.append(f"/// The optional members of a `{n}`.\n#[derive(Clone, Default)]\npub struct {on} {{\n{ofields}}}\n\n"
                       f"impl {on} {{\n    /// No optional member set.\n    pub fn new() -> {on} {{\n        {on}::default()\n    }}\n\n{setters}}}\n\n"
                       f"impl std::fmt::Debug for {on} {{\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n        f.write_str({json.dumps(on)})\n    }}\n}}\n\n")
        out.append(f"impl {n} {{\n")
        if c.get("constructible"):
            params, inits = [], []
            for m in pos:
                host = m.get("host") or {}
                p = self.param_sig({"kind": host["kind"], "item": host.get("item"), "signature": host.get("signature"), **m} if host.get("kind") in ("tools", "subagents", "function") else {"kind": "member", **m})
                params.append(f"{p['name']}: {p['sig']}")
                inits.append(f"{ident(m['name'])}: {self.wrap_some(c, m, p['conv'])}")
            if opt:
                params.append(f"opts: {on}")
            inits += [f"{ident(m['name'])}: opts.{ident(m['name'])}" for m in opt]
            inits += ["held: Arc::new(Held::unset())"] + nodes_init
            out.append(f"    /// Makes the {n} now: the creator (`{(c['creator'].get('op') or c['creator'].get('entry'))}`) runs here and fails here (an invalid configuration, a missing required member).\n"
                       f"    pub fn new({', '.join(params)}) -> Result<{n}, Error> {{\n        let mut this = {n} {{ {', '.join(inits)} }};\n"
                       f"        let (id, response) = this.create()?;\n        this.held = Arc::new(Held::open(id, response, {json.dumps(n)}));\n        Ok(this)\n    }}\n\n")
        default_inits = [f"{ident(m['name'])}: {self.initial(c, m)}" for m in members]
        out.append(f"    /// An object over a handle Rust already made (a result of a call).\n    pub(crate) fn opened(handle: String) -> {n} {{\n"
                   f"        {n} {{ {', '.join(default_inits + [f'held: Arc::new(Held::open(handle, Json::Null, {json.dumps(n)}))'] + nodes_init)} }}\n    }}\n\n")
        if c.get("properties") and not c.get("constructible"):
            out.append(f"    /// An object over a handle Rust made, with the answer that made it (its properties read it).\n    pub(crate) fn opened_with(handle: String, response: Json) -> {n} {{\n"
                       f"        {n} {{ {', '.join(default_inits + [f'held: Arc::new(Held::open(handle, response, {json.dumps(n)}))'] + nodes_init)} }}\n    }}\n\n")
        out.append(f"    /// Whether this object was given (an unset handle member is a default one).\n    pub(crate) fn is_set(&self) -> bool {{\n        !self.held.is_unset()\n    }}\n\n")
        out.append(self.class_handle(c))
        return "".join(out)

    def class_struct(self, c: dict) -> str:
        if self.is_eager(c):
            return self.eager_struct(c)
        n = c["name"]
        members = c.get("members", [])
        fields = []
        setters = []
        pos = [m for m in members if m.get("positional")]
        for m in members:
            s = self.shape(self.pseudo(c), m)
            fields.append(doc(m.get("doc", ""), "    ") + f"    pub {ident(m['name'])}: {s['ty']},\n")
            if not m.get("positional") or True:
                setters.append(self.setter(self.pseudo(c), m, s))
        creator = c.get("creator")
        owned = bool(c.get("handle_kind"))
        lazy = ""
        if self.stores_nodes(c):
            lazy += "    pub(crate) nodes: Arc<std::sync::Mutex<BTreeMap<String, ToolHandler>>>,\n"
        out = [doc(c["doc"]), f"#[derive(Clone)]\npub struct {n} {{\n{''.join(fields)}{lazy}}}\n\n"]
        # constructor
        params = []
        inits = []
        for m in pos:
            host = m.get("host") or {}
            p = self.param_sig({"kind": host["kind"], "item": host.get("item"), "signature": host.get("signature"), **m} if host.get("kind") in ("tools", "subagents", "function") else {"kind": "member", **m})
            params.append(f"{p['name']}: {p['sig']}")
            inits.append(f"{ident(m['name'])}: {self.wrap_some(c, m, p['conv'])}")
        positional_names = {ident(m["name"]) for m in pos}
        rest = [f"{ident(m['name'])}: {self.initial(c, m)}" for m in members if ident(m["name"]) not in positional_names]
        init_lazy = []
        if self.stores_nodes(c):
            init_lazy.append("nodes: Arc::new(std::sync::Mutex::new(BTreeMap::new()))")
        ctor_doc = f"    /// A {n}, built from its members.\n"
        out.append(f"impl {n} {{\n{ctor_doc}    pub fn new({', '.join(params)}) -> {n} {{\n        {n} {{ {', '.join(inits + rest + init_lazy)} }}\n    }}\n\n{''.join(setters)}")
        out.append(self.class_handle(c))
        return "".join(out)

    def borrowed_handle_fn(self, creator: dict) -> str:
        member = ident(creator["member"])
        return (f"    /// The handle of the {creator['member']} this class uses.\n    pub(crate) fn handle_id(&self) -> Result<String, Error> {{\n"
                f"        crate::runtime::handle_of(self.{member}.as_ref().map(|object| object.handle_id()).transpose()?)\n    }}\n\n")

    def wrap_some(self, c: dict, m: dict, conv: str) -> str:
        """A positional argument as the member's field value: an optional field holds it as `Some`."""
        return f"Some({conv})" if self.shape(self.pseudo(c), m)["optional"] else conv

    def stores_nodes(self, c: dict) -> bool:
        """A class whose methods take a function that names itself in a member (a graph node): the object keeps the functions."""
        return any(p["kind"] == "function" and p.get("stored_name_member") or p.get("stored") or p.get("registers") for m in c.get("methods", []) for p in m["params"])

    def class_handle(self, c: dict) -> str:
        """The handle accessor, `close`, the creator and the properties of a handle class."""
        n = c["name"]
        creator = c.get("creator") or {"kind": "none"}
        body = []
        if creator["kind"] == "borrowed":
            return self.borrowed_handle_fn(creator)
        if c["kind"] != "handle" or creator["kind"] == "none":
            return ""
        if creator["kind"] == "borrowed":
            member = ident(creator["member"])
            body.append(self.borrowed_handle_fn(creator))
            return "".join(body)
        body.append(f"    /// The handle (made at construction by `{creator.get('op') or creator.get('entry')}`); a closed object fails with `handle_closed`.\n"
                    f"    pub(crate) fn handle_id(&self) -> Result<String, Error> {{\n        self.held.id()\n    }}\n\n")
        if c.get("constructible"):
            body.append(self.creator_fn(c, creator))
        if c.get("close"):
            body.append(f"    /// Releases the handle (`handle.close`). Idempotent; a closed object fails with Rust's `handle_closed` error.\n    pub fn close(&self) -> Result<(), Error> {{\n        self.held.close()\n    }}\n\n"
                        f"    /// The asynchronous variant of `close`.\n    pub async fn close_async(&self) -> Result<(), Error> {{\n        let this = self.clone();\n        blocking(move || this.close()).await\n    }}\n\n")
        for p in c.get("properties", []):
            body.append(self.property_fn(c, p))
        for p in c.get("shadowed_properties", []):
            body.append(self.property_fn(c, p, shadowed=True))
        for p in c.get("close_properties", []):
            body.append(self.close_property_fn(p))
        return "".join(body)

    def creator_fn(self, c: dict, creator: dict) -> str:
        if creator["kind"] == "entry":
            return self.entry_creator_fn(c, creator)
        members = [m for m in c.get("members", []) if not m.get("host")]
        alts = creator.get("alternatives") or []
        request = creator["request"]
        offers = "".join(self.offer_stmt(m, f"self.{ident(m['name'])}") for m in members if self.has_key(request, m["key"]))
        head = f"        let {'mut ' if offers else ''}members = serde_json::Map::new();\n" + offers
        plain = (f"        let response = crate::runtime::native_call({json.dumps(creator['op'])}, &encode(&Json::Object(members))?)?;\n"
                 f"        let id = crate::runtime::handle_in(&response)?;\n        Ok((id, response))\n")
        if not alts:
            return f"    fn create(&self) -> Result<(String, Json), Error> {{\n{head}{plain}    }}\n\n"
        out = ""
        for alt in alts:
            host = ident(alt["when_member"])
            close = next((m for m in c["members"] if m.get("host") and m["host"].get("alternative") == alt["when_member"] and m["name"] != alt["when_member"]), None)
            aoffers = "".join(self.offer_stmt(m, f"self.{ident(m['name'])}") for m in members if self.has_key(alt["request"], m["key"]))
            on_close = ""
            if close:
                on_close = (f"            if let Some(close) = self.{ident(close['name'])}.clone() {{\n                session.on_closed(Box::new(move || {{\n"
                            f"                    crate::runtime::run_work(close.work(&Cancellation::new()));\n                }}));\n            }}\n")
            out += (f"        if let Some(storage) = self.{host}.clone() {{\n            let mut members = serde_json::Map::new();\n{aoffers.replace(chr(10) + '        ', chr(10) + '            ').replace('        let', '            let', 1) if False else aoffers}"
                    f"            let mut routes = HashMap::new();\n            routes.insert(\"__ish_storage\".to_string(), storage.route());\n"
                    f"            let session = crate::runtime::Session::new(routes, None, true, vec![{json.dumps(alt['close_notice'])}.to_string()]);\n{on_close}"
                    f"            let response = crate::runtime::open_retained(ish_core::ffi::{alt['completion_entry']}, &encode(&Json::Object(members))?, session, 0)?;\n"
                    f"            let id = crate::runtime::handle_in(&response)?;\n            return Ok((id, response));\n        }}\n")
        return f"    fn create(&self) -> Result<(String, Json), Error> {{\n{out}{head}{plain}    }}\n\n"

    def entry_creator_fn(self, c: dict, creator: dict) -> str:
        """A class whose handle a retained session opens (`runtime.retained_sessions`): the host functions of its members serve the session."""
        sess = self.d["runtime"]["retained_sessions"][c["name"]]
        h = sess["handlers"]
        offers = "".join(self.offer_stmt(m, f"self.{ident(m['name'])}") for m in c.get("members", []) if not m.get("host") and not m.get("wire_parent"))
        for parent in sorted({m["wire_parent"] for m in c.get("members", []) if m.get("wire_parent")}):
            inner = "".join(self.offer_stmt(m, f"self.{ident(m['name'])}", "nested") for m in c["members"] if m.get("wire_parent") == parent and not m.get("host"))
            offers += (f"        let mut nested = serde_json::Map::new();\n{inner}"
                       f"        crate::runtime::offer_plain(&mut members, {json.dumps(parent)}, &nested)?;\n")
        member = next((m for m in c["members"] if m.get("host") and m["host"]["kind"] in ("tools", "subagents")), None)
        if member:
            table = (f"        for tool in self.{ident(member['name'])}.iter().flatten() {{\n            if let (Some(name), Some(handler)) = (crate::runtime::Text::name_of(&tool.name), tool.function.clone()) {{\n"
                     "                names.push(name.clone());\n                map.insert(name, handler);\n            }\n        }\n")
        else:  # named functions, each under its own name
            rows = ", ".join(f"({json.dumps(m['host']['route'])}, &self.{ident(m['name'])})" for m in c["members"] if m.get("host"))
            table = (f"        for (name, function) in [{rows}] {{\n            if let Some(handler) = function.clone() {{\n"
                     "                names.push(name.to_string());\n                map.insert(name.to_string(), handler);\n            }\n        }\n")
        entry = sess["entry"].removeprefix("ish_ffi_")
        return (f"    fn create(&self) -> Result<(String, Json), Error> {{\n        let mut members = serde_json::Map::new();\n{offers}"
                f"        let mut map: BTreeMap<String, ToolHandler> = BTreeMap::new();\n"
                f"        let mut names: Vec<String> = Vec::new();\n"
                f"{table}"
                f"        members.insert({json.dumps(h['names_field'])}.to_string(), serde_json::json!(names));\n"
                f"        let session = crate::runtime::Session::new(HashMap::new(), Some(ToolHandler::table(map)), true, vec![{json.dumps(sess['close_notice'])}.to_string()]);\n"
                f"        let response = crate::runtime::open_retained(ish_core::ffi::{sess['entry']}, &encode(&Json::Object(members))?, session, 0)?;\n"
                f"        let id = crate::runtime::handle_in(&response)?;\n        Ok((id, response))\n    }}\n\n")

    def property_fn(self, c: dict, p: dict, shadowed: bool = False) -> str:
        creator = c["creator"]
        resp = creator["response"]
        mf = self.member(resp, p["field"])
        s = self.shape(self.T[resp], mf)
        ty = s["ty"]
        plain = not s["optional"]
        ret = ty if not plain else ty
        body = (f"        let response = self.held.response()?;\n"
                f"        let answer: {resp} = decode(response)?;\n        Ok(answer.{self.fident(mf)}.clone())\n")
        pname = ident(p["name"])  # handles hold no member fields or setters (their options are a separate builder), so the name is free
        return (f"    /// `{p['field']}` of the creator's answer.\n    pub fn {pname}(&self) -> Result<{ret}, Error> {{\n{body}    }}\n\n")

    def close_property_fn(self, p: dict) -> str:
        resp = p["response"]
        mf = self.member(resp, p["field"])
        ty = self.shape(self.T[resp], mf)["ty"]
        body = (f"        let answer: Option<{resp}> = decode(self.held.close_answer())?;\n"
                f"        Ok(answer.and_then(|answer| answer.{self.fident(mf)}))\n")
        return (f"    /// `{p['field']}` of Rust's answer to `close`; none before it, and when it holds none.\n    pub fn {ident(p['name'])}(&self) -> Result<{ty}, Error> {{\n{body}    }}\n\n")

    # ---- methods ----
    def static_method_head(self, c: dict, m: dict) -> bool:
        return bool(m.get("static")) or c["kind"] == "static"

    def layer_parts(self, c: dict, m: dict) -> tuple[str, str]:
        """(the code that builds the base and fixed layers, the expression of the layered payload) of a method; ("", "payload") when none."""
        request = m["request"]
        call = m["call"]
        static = self.static_method_head(c, m)
        rows = []
        for entry in m.get("carried") or []:
            member = next(x for x in c["members"] if x["name"] == entry["member"])
            rows.append(self.row_expr({**member, "key": entry["key"]}, f"self.{ident(member['name'])}"))
        fixed = []
        if not static and call.get("handle_field") and request and self.has_key(request, call["handle_field"]):
            fixed.append(f"{json.dumps(call['handle_field'])}: self.handle_id()?")
        for key, value in (call.get("fixed") or {}).items():
            fixed.append(f"{json.dumps(key)}: {json.dumps(value)}")
        if self.sends_agent(c, m):
            # as in every SDK: the composed agent and the handle of its functions set under their keys, the request's own fields beside them
            return ("        let (agent, host) = self.session_parts()?;\n"
                    f"        payload[{json.dumps(call['members_key'])}] = agent;\n"
                    f"        payload[{json.dumps(call['host_key'])}] = Json::String(host.id()?);\n"), "payload"
        if not rows and not fixed:
            return "", "payload"
        pre = f"        let fixed = serde_json::json!({{{', '.join(fixed)}}});\n"
        if rows:
            # the class's carried members lay over the request as they are (the description's `carried`): Rust's layering lets the later layer win
            pre += f"        let fixed = crate::runtime::fixed_with(fixed, [\n{''.join(rows)}        ])?;\n"
        return pre, "crate::runtime::layered(payload, Json::Null, fixed)?"

    @staticmethod
    def sends_agent(c: dict, m: dict) -> bool:
        """An agent method that starts, loads or serves sessions: the payload is the request with the composed agent under `members_key`
        and the handle of its functions under `host_key`, built without a second layering."""
        return c["name"] == "Agent" and bool(m["call"].get("host_key"))

    def method_rs(self, c: dict, m: dict) -> str:
        kind = m["call"]["kind"]
        if kind in ("operation", "self_request", "handlers", "callback", "connector", "graph_run"):
            return self.call_method(c, m)
        raise SystemExit(f"{c['name']}.{m['name']}: call kind {kind} is not emitted")

    def response_ty(self, m: dict) -> str:
        if m["response"]:
            return self.resp_ty(m["response"])
        call = m["call"]
        if call.get("entry"):
            entry = self.d["entries"][call["entry"].removeprefix("ish_ffi_")]
            return self.resp_ty(entry.get("response"))
        return "Json"

    def result_expr(self, c: dict, m: dict, static: bool = True) -> tuple[str, str]:
        """(Rust return type, expression turning `response` into it);."""
        r = m["result"]
        resp = m["response"]
        if r["kind"] == "ack":
            return "()", "let _ = response;\n        Ok(())"
        if r["kind"] == "whole":
            return self.resp_ty(resp) if resp else self.response_ty(m), "Ok(response)"
        if r["kind"] == "object":
            cls = r["class"]
            field = r.get("handle_field")
            if field and self.d["classes"][cls].get("properties"):
                # the object's properties read the answer that made it: it keeps it
                made = f"{cls}::opened_with(crate::runtime::handle_of(response.{ident(self.member(resp, field)['name'])}.clone().into())?, encode_value(&response)?)"
            elif field:
                made = f"{cls}::opened(crate::runtime::handle_of(response.{ident(self.member(resp, field)['name'])}.clone().into())?)"
            else:
                made = f"{cls}::opened(crate::runtime::handle_in(&response)?)"
            return cls, f"Ok({made})"
        f = self.member(resp, r["field"])
        s = self.shape(self.T[resp], f)
        return s["ty"], f"Ok(response.{ident(f['name'])})"

    def routing(self, c: dict, m: dict, sigs: list[dict]) -> str:
        """The handlers a `handlers` or `callback` call serves: the names Rust is told and the routes that run them."""
        call = m["call"]
        out = ["        let mut names: Vec<String> = Vec::new();\n        let mut routes: HashMap<String, crate::runtime::Route> = HashMap::new();\n"]
        routes_written = any(p["kind"] in ("tools", "subagents") or (p["kind"] == "function" and p.get("handler")) for p in m["params"]) or any(o["kind"] == "function" and (o.get("handler") or o.get("reserved")) for o in m["options"]["host"])
        if not routes_written:
            out = ["        let mut names: Vec<String> = Vec::new();\n        let routes: HashMap<String, crate::runtime::Route> = HashMap::new();\n"]
        register = "registered_handlers"
        for p, sig in zip(m["params"], sigs):
            if p["kind"] == "tools" and p.get("registers"):
                # Rust keeps the server's catalog: each tool is registered first and served under the handler name Rust answers (the object keeps the handler of the registration Rust says was added).
                register = p.get("register_field", register)
                reg = p["registers"]
                out.append(f"        for tool in &{sig['name']} {{\n            if let Some(handler) = tool.function.clone() {{\n"
                           f"                crate::runtime::register_tool(&self.nodes, &serde_json::json!({{\"handle\": self.handle_id()?, \"kind\": {json.dumps(reg['kind'])}, \"descriptor\": tool.descriptor()?, \"has_handler\": true}}), {json.dumps(reg['op'])}, handler, (&mut names, &mut routes))?;\n"
                           "            }\n        }\n")
            elif p["kind"] in ("tools", "subagents"):
                register = p.get("register_field", register)
                out.append(f"        for tool in &{sig['name']} {{\n            if let (Some(name), Some(handler)) = (crate::runtime::Text::name_of(&tool.name), tool.function.clone()) {{\n                names.push(name.clone());\n                routes.insert(name, handler.route());\n            }}\n        }}\n")
                if p.get("request_member"):
                    out.append(f"        crate::runtime::put_json(&mut payload, {json.dumps(p['request_member'])}, Json::Array({sig['name']}.iter().map(|tool| tool.descriptor()).collect::<Result<Vec<Json>, Error>>()?));\n")
            elif p["kind"] == "function" and p.get("handler"):
                out.append(f"        names.push({json.dumps(p['handler'])}.to_string());\n        routes.insert({json.dumps(p['handler'])}.to_string(), {sig['name']}.route());\n")
        for o in m["options"]["host"]:
            if o["kind"] == "function" and (o.get("handler") or o.get("reserved")):
                key = o.get("handler") or o["reserved"]
                out.append(f"        if let Some(handler) = {ident(o['name'])} {{\n            names.push({json.dumps(key)}.to_string());\n            routes.insert({json.dumps(key)}.to_string(), handler.route());\n        }}\n")
        return "".join(out), register

    def call_expr(self, c: dict, m: dict, sigs: list[dict], layered: str, cancellable: bool) -> tuple[str, str]:
        """(statements before the call, the expression of the call's answer as JSON) by call kind."""
        call = m["call"]
        kind = call["kind"]
        cancel = "cancel, allow_async" if cancellable else "None, false"
        if kind == "operation" and m.get("stored_functions"):
            # the functions stored on this object serve the call; the SDK sends their names
            pre = ("        let nodes = crate::runtime::stored(&self.nodes);\n"
                   "        let names: Vec<String> = nodes.keys().cloned().collect();\n"
                   "        let routes: HashMap<String, crate::runtime::Route> = nodes.into_iter().map(|(name, handler)| (name, handler.route())).collect();\n"
                   f"        let payload = {layered};\n")
            return pre, f"crate::runtime::run_handlers({json.dumps(call['op'])}, payload, \"registered_handlers\", names, routes, {cancel})?"
        if kind == "operation" and any(p.get("stored") for p in m["params"]):
            return "", self.keep_node(c, m, sigs, layered)
        if self.sends_agent(c, m):
            return "", f"crate::runtime::native_call({json.dumps(call['op'])}, &encode(&{layered})?)?"
        if kind in ("operation", "self_request"):
            if cancellable:
                return "", f"crate::runtime::call_cancellable({json.dumps(call['op'])}, {layered}, cancel, allow_async)?"
            return "", f"crate::runtime::native_call({json.dumps(call['op'])}, &encode(&{layered})?)?"
        if kind == "handlers" and any(p.get("stored_name_member") for p in m["params"]):
            # a function stored on the object (a graph node): Rust learns the node by name, the object serves it at run time
            return "", self.keep_node(c, m, sigs, layered)
        if kind == "handlers":
            routing, register = self.routing(c, m, sigs)
            pre = routing + f"        let payload = {layered};\n"
            return pre, f"crate::runtime::run_handlers({json.dumps(call['op'])}, payload, {json.dumps(register)}, names, routes, {cancel})?"
        if kind in ("callback", "graph_run"):
            entry = self.d["entries"][call["entry"].removeprefix("ish_ffi_")]
            completion = entry.get("completion_entry") or call["entry"] + "_completion"
            dispatch = entry.get("dispatch") or {}
            reg = dispatch.get("registered_field") or "registered_handlers"
            if kind == "graph_run":
                pre = ("        let nodes = crate::runtime::stored(&graph.nodes);\n"
                       "        let names: Vec<String> = nodes.keys().cloned().collect();\n"
                       "        let routes: HashMap<String, crate::runtime::Route> = HashMap::new();\n"
                       "        let table = ToolHandler::table(nodes.clone());\n"
                       "        let fallback_route = fallback.map(|handler| handler.route());\n"
                       + ("        let has_fallback = fallback_route.is_some();\n" if any(h.get("register_omitted_when_given") for h in (m.get("options") or {}).get("host", [])) else "")
                       +                        "        let route: crate::runtime::Route = Arc::new(move |name, args, cancel, id| match (&fallback_route, nodes.contains_key(name)) {\n"
                       "            (Some(other), false) => other(name, args, cancel, id),\n            _ => table(name, args, cancel, id),\n        });\n"
                       + f"        let mut payload = {layered};\n"
                       + (f"        if !has_fallback {{\n            crate::runtime::put_json(&mut payload, {json.dumps(reg)}, serde_json::json!(names));\n        }}\n" if any(h.get("register_omitted_when_given") for h in (m.get("options") or {}).get("host", [])) else f"        crate::runtime::put_json(&mut payload, {json.dumps(reg)}, serde_json::json!(names));\n"))
                return pre, f"crate::runtime::run_entry_call({json.dumps(completion)}, payload, Some(route), routes, {cancel}, 0)?"
            routing, register = self.routing(c, m, sigs)
            by = dispatch.get("by")
            primary = next(sg for p, sg in zip(m["params"], sigs) if p["kind"] == "function")
            pre = routing
            if by:
                pre += f"        if let Some(name) = payload.get({json.dumps(by)}).and_then(Json::as_str) {{\n            names.push(name.to_string());\n        }}\n"
            pre += f"        let mut payload = {layered};\n        crate::runtime::put_json(&mut payload, {json.dumps(reg)}, serde_json::json!(names));\n"
            return pre, f"crate::runtime::run_entry_call({json.dumps(completion)}, payload, Some({primary['name']}.route()), routes, {cancel}, 0)?"
        raise SystemExit(f"call kind {kind}")

    def store_node(self, c: dict, m: dict, sigs: list[dict]) -> str:
        """The statements keeping a node's function on the graph under the node's name."""
        p = next(p for p in m["params"] if p["kind"] == "function" and (p.get("stored") or p.get("stored_name_member")))
        sig = next(sg for q, sg in zip(m["params"], sigs) if q is p)
        return sig["name"]

    def keep_node(self, c: dict, m: dict, sigs: list[dict], layered: str) -> str:
        """The call that adds a node, keeping the node's function on the graph under the `handler` name Rust answers with."""
        function = self.store_node(c, m, sigs)
        stored = next(p for p in m["params"] if p["kind"] == "function" and p.get("stored"))["stored_under_response_member"]
        field = self.fident(next(f for f in self.T[m["response"]]["fields"] if f["key"] == stored))
        return (f"{{\n            let response = crate::runtime::native_call({json.dumps(m['call']['op'])}, &encode(&{layered})?)?;\n"
                f"            let answer: {m['response']} = decode(response.clone())?;\n"
                f"            crate::runtime::keep_node(&self.nodes, answer.{field}, {function}.clone());\n            response\n        }}")

    def call_method(self, c: dict, m: dict) -> str:
        name = ident(m["name"])
        call = m["call"]
        request = m["request"]
        static = self.static_method_head(c, m)
        rt, extract = self.result_expr(c, m, static)
        params = m["params"]
        if call["kind"] == "graph_run":
            graph = m["graph"]
            params = [{"kind": "member", "name": graph["member"], "key": "graph_handle", "type": {"k": "string"}, "required": True, "handle": {"class": graph["class"], "list": False}}] + [p for p in params if p.get("key") != "graph_handle"]
        sigs = [self.param_sig(p, i) for i, p in enumerate(params)]
        host_opts = [o for o in m["options"]["host"] if o["kind"] == "function"]
        generics = [s["generic"] for s in sigs if s["generic"]]
        gen = f"<{', '.join(generics)}>" if generics else ""
        decl = ", ".join(f"{s['name']}: {s['sig']}" for s in sigs)
        owned_decl = ", ".join(f"{s['name']}: {s['owned']}" for s in sigs)
        args = ", ".join(s["name"] for s in sigs)
        conv = ", ".join(s["conv"] for s in sigs)
        recv = "" if static else "&self, "
        who = "Self::" if static else "self."
        this = "Self::" if static else "this."
        puts = "".join(self.param_put(p, s) for p, s in zip(params, sigs))
        cancellable = m["cancellable"]
        short = m["short_form"] and request is not None
        req_ty = request or "Json"
        fields = {f["key"]: f for f in self.T[request]["fields"]} if request else {}
        has_cancel = "cancellation" in {f["name"] for f in fields.values()}
        opt_names = [ident(o["name"]) for o in host_opts]
        pre, layered = self.layer_parts(c, m)
        if call["kind"] == "connector":
            return self.connector_method(c, m, sigs, gen, decl, args, conv, rt, extract, self.response_ty(m))
        before, answer = self.call_expr(c, m, sigs, layered, cancellable)
        resp = self.response_ty(m)
        # the run function takes owned values
        extra = [f"{o}: Option<{FUNCTIONS[next(x['signature'] for x in host_opts if ident(x['name']) == o)]['handler']}>" for o in opt_names]
        run_params = ", ".join([p for p in [owned_decl] if p] + ([f"request: {req_ty}"] if request else []) + extra + (["cancel: Option<&Cancellation>", "allow_async: bool"] if cancellable else []))
        wired = request and any(f.get("handle") and f.get("render") != "filled" for f in self.T[request]["fields"])
        need_mut = bool(puts) or call["kind"] in ("callback", "graph_run") or any(p.get("request_member") for p in params) or self.sends_agent(c, m)
        mut = "mut " if need_mut else ""
        start = (f"        let {mut}payload = request.wire()?;\n" if wired else f"        let {mut}payload = encode_value(&request)?;\n") if request else f"        let {mut}payload = Json::Object(serde_json::Map::new());\n"
        # a required object member of the request that the call is given as a positional parameter: the request's own member is that object.
        # An unset one would be created (a second, unused object in Rust) when the request is written.
        held = []
        if wired:
            for p, sig in zip(params, sigs):
                handle = p.get("handle")
                field = fields.get(p.get("key", p["name"]))
                if handle and not handle.get("list") and field and field.get("handle") and field.get("render") == "required" and not (field.get("handle") or {}).get("list") and (field["handle"].get("class") == handle.get("class")):
                    held.append(f"        request.{ident(field['name'])} = {sig['name']}.clone();\n")
        if held:
            start = "        let mut request = request;\n" + "".join(held) + start
        end = f"        let response: {resp} = decode({answer})?;\n        {extract}\n"
        if self.sends_agent(c, m):
            # the answer becomes its class before the handle is closed: when only the close fails, that object is closed too
            discard = "|_| ()" if rt == "()" or m["result"]["kind"] == "whole" else "|made| drop(made.close())"
            end = f"        crate::runtime::closing(&host, || {{\n{end}        }}, {discard})\n"
        run = f"    fn {name}_run({recv}{run_params}) -> Result<{rt}, Error> {{\n{start}{puts}{pre}{before}{end}    }}\n\n"
        take = "".join(f"        let {o} = request.{o}.clone();\n" for o in opt_names)
        cancel_get = "        let cancel = request.cancellation.clone();\n" if (cancellable and has_cancel) else ("        let cancel: Option<Cancellation> = None;\n" if cancellable else "")
        call_args = ", ".join([x for x in [args] if x] + (["request"] if request else []) + opt_names + (["cancel.as_ref()", "false"] if cancellable else []))
        call_args_async = ", ".join([x for x in [args] if x] + (["request"] if request else []) + opt_names + (["cancel", "true"] if cancellable else []))
        docs = doc(m["doc"] or f"Calls `{call.get('op') or call.get('entry')}`.", "    ")
        owned_pre = f"        let ({args},) = ({conv},);\n" if len(sigs) > 1 else (f"        let {args} = {conv};\n" if sigs else "")
        clone_self = "" if static else "        let this = self.clone();\n"
        if cancellable:
            async_tail = f"        cancellable(cancel.as_ref(), move |cancel| {this}{name}_run({call_args_async})).await\n"
        else:
            async_tail = f"        blocking(move || {this}{name}_run({call_args})).await\n"
        forms = []
        sig_with = f"{decl}{', ' if decl else ''}request: {req_ty}"
        fwd = f"{args}{', ' if args else ''}"
        # a request-less method is one form; a method with options has the short form and the `_with` form (rule 14)
        if short:
            req_new = f"{req_ty}::new()"
            forms.append(f"{docs}    pub fn {name}{gen}({recv}{decl}) -> Result<{rt}, Error> {{\n        {who}{name}_with({fwd}{req_new})\n    }}\n\n")
            forms.append(f"    /// The asynchronous variant of `{m['name']}`.\n    pub async fn {name}_async{gen}({recv}{decl}) -> Result<{rt}, Error> {{\n        {who}{name}_with_async({fwd}{req_new}).await\n    }}\n\n")
            forms.append(f"{docs}    pub fn {name}_with{gen}({recv}{sig_with}) -> Result<{rt}, Error> {{\n{take}{cancel_get}{owned_pre.replace(args, args) if False else ''}        {who}{name}_run({', '.join([x for x in [conv] if x] + ['request'] + opt_names + (['cancel.as_ref()', 'false'] if cancellable else []))})\n    }}\n\n")
            forms.append(f"    /// The asynchronous variant of `{m['name']}_with`.\n    pub async fn {name}_with_async{gen}({recv}{sig_with}) -> Result<{rt}, Error> {{\n{take}{cancel_get}{owned_pre}{clone_self}{async_tail}    }}\n\n")
        else:
            body_req = f"        let request = {req_ty}::new();\n" if request else ""
            take0 = "".join(f"        let {o}: Option<{FUNCTIONS[next(x['signature'] for x in host_opts if ident(x['name']) == o)]['handler']}> = None;\n" for o in opt_names)
            cancel0 = "        let cancel: Option<Cancellation> = None;\n" if cancellable else ""
            forms.append(f"{docs}    pub fn {name}{gen}({recv}{decl}) -> Result<{rt}, Error> {{\n{body_req}{take0}{cancel0}        {who}{name}_run({', '.join([x for x in [conv] if x] + (['request'] if request else []) + opt_names + (['cancel.as_ref()', 'false'] if cancellable else []))})\n    }}\n\n")
            forms.append(f"    /// The asynchronous variant of `{m['name']}`.\n    pub async fn {name}_async{gen}({recv}{decl}) -> Result<{rt}, Error> {{\n{body_req}{take0}{cancel0}{owned_pre}{clone_self}{async_tail}    }}\n\n")
        return run + "".join(forms)

    def connector_method(self, c, m, sigs, gen, decl, args, conv, rt, extract, resp) -> str:
        call = m["call"]
        name = ident(m["name"])
        conn = self.d["runtime"]["connector"]
        request = m["request"]
        storage = sigs[0]["name"]
        close_opt = next(ident(o["name"]) for o in m["options"]["host"] if o["kind"] == "function")
        puts = "".join(self.param_put(p, s) for p, s in zip(m["params"], sigs))
        docs = doc(m["doc"] or conn["doc"], "    ")
        cls = m["result"]["class"]
        run = (f"    fn {name}_run({storage}: StorageHandler, request: {request}, {close_opt}: Option<StorageCloseHandler>) -> Result<{cls}, Error> {{\n"
               f"        let payload = encode_value(&request)?;\n"
               f"        let mut routes = HashMap::new();\n        routes.insert(\"__ish_storage\".to_string(), {storage}.route());\n"
               f"        let session = crate::runtime::Session::new(routes, None, true, vec![{json.dumps(conn['close_notice'])}.to_string()]);\n"
               f"        if let Some(close) = {close_opt} {{\n            session.on_closed(Box::new(move || {{\n                crate::runtime::run_work(close.work(&Cancellation::new()));\n            }}));\n        }}\n"
               f"        let data = crate::runtime::open_retained(ish_core::ffi::{conn['entry']}, &encode(&payload)?, session, 0)?;\n"
               f"        Ok({cls}::opened(crate::runtime::handle_in(&data)?))\n    }}\n\n")
        forms = (f"{docs}    pub fn {name}{gen}({decl}) -> Result<{cls}, Error> {{\n        Self::{name}_with({args}{', ' if args else ''}{request}::new())\n    }}\n\n"
                 f"    /// The asynchronous variant of `{m['name']}`.\n    pub async fn {name}_async{gen}({decl}) -> Result<{cls}, Error> {{\n        Self::{name}_with_async({args}{', ' if args else ''}{request}::new()).await\n    }}\n\n"
                 f"{docs}    pub fn {name}_with{gen}({decl}{', ' if decl else ''}request: {request}) -> Result<{cls}, Error> {{\n"
                 f"        let {close_opt} = request.{close_opt}.clone();\n        Self::{name}_run({conv}, request, {close_opt})\n    }}\n\n"
                 f"    /// The asynchronous variant of `{m['name']}_with`.\n    pub async fn {name}_with_async{gen}({decl}{', ' if decl else ''}request: {request}) -> Result<{cls}, Error> {{\n"
                 f"        let {close_opt} = request.{close_opt}.clone();\n        let {storage} = {conv};\n        blocking(move || Self::{name}_run({storage}, request, {close_opt})).await\n    }}\n\n")
        return run + forms

    # ---- classes ----
    def methods_rs(self, c: dict) -> str:
        return "".join(self.method_rs(c, m) for m in c.get("methods", []))

    def class_rs(self, c: dict) -> str:
        n = c["name"]
        if c["kind"] == "static":
            head = f"{doc(c['doc'])}#[derive(Debug, Clone, Copy)]\npub struct {n};\n\nimpl {n} {{\n"
            return head + self.methods_rs(c).rstrip() + "\n}\n\n"
        out = self.class_struct(c)
        for member in c.get("members", []):
            # an object made over handles keeps each handle member in its own field for its whole life
            if member.get("handle") and f"pub(crate) {ident(member['name'])}:" not in out:
                raise SystemExit(f"{n} does not hold its handle member {member['name']} in a field")
        out += self.methods_rs(c).rstrip() + "\n}\n\n"
        if c["kind"] == "handle" and c.get("handle_kind"):
            inits = [f"{ident(m['name'])}: {self.initial(c, m)}" for m in c.get("members", [])] + ["held: Arc::new(Held::unset())"] + (["nodes: Arc::new(std::sync::Mutex::new(BTreeMap::new()))"] if self.stores_nodes(c) else [])
            out += f"impl crate::runtime::HandleLike for {n} {{\n    fn is_set(&self) -> bool {{\n        {n}::is_set(self)\n    }}\n\n    fn handle_id(&self) -> Result<String, Error> {{\n        {n}::handle_id(self)\n    }}\n}}\n\n"
            out += f"impl Default for {n} {{\n    fn default() -> {n} {{\n        {n} {{ {', '.join(inits)} }}\n    }}\n}}\n\n"
        out += (f"impl From<&{n}> for {n} {{\n    fn from(value: &{n}) -> Self {{\n        value.clone()\n    }}\n}}\n\n"
                f"impl std::fmt::Debug for {n} {{\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n        f.write_str({json.dumps(n)})\n    }}\n}}\n\n")
        return out

    def classes_rs(self) -> str:
        head = (BANNER + "#![allow(clippy::all, missing_docs, dead_code, unused_imports)]\n\nuse crate::errors::Error;\nuse crate::handlers::*;\nuse crate::agent::{AgentStream, SessionEventStream};\n"
                "use crate::runtime::{blocking, cancellable, decode, encode, encode_value, Cancellation, Json, Held};\nuse crate::types::*;\nuse crate::values::*;\nuse crate::wire::*;\n"
                "use serde::Serialize;\nuse serde_json::Map;\nuse std::collections::{BTreeMap, HashMap};\nuse std::sync::Arc;\n\n")
        skip = {"Agent", "AgentStream"}
        return head + "".join(self.class_rs(c) for c in self.class_list() if c["name"] not in skip and c["kind"] in ("handle", "static"))
