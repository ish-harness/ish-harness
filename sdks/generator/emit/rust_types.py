"""Rust emission of the data types: the public `types` namespace, the internal wire types and the error namespace.

Every struct member is a plain value where the description says `plain` (rules 13 and 21: strings, lists, maps, bytes, JSON and
zero- or false-default scalars; an empty value is "not set" and is left off the wire) and an `Option` otherwise. Every struct has
chained setters that take `impl Into<T>` (rule 26), so user code never writes `.into()`, `Some(..)` or `..Default::default()`.
"""

from __future__ import annotations

import json
import re

from rust_util import debug_field, BANNER, FUNCTIONS, doc, ident, snake_words

SKIP = {
    "String": "String::is_empty",
    "bool": "ish_core::ffi::c_api::wire_is_false",
    "i64": "ish_core::ffi::c_api::wire_is_zero",
    "f64": "ish_core::ffi::c_api::wire_is_zero_float",
    "Json": "Json::is_null",
    "Bytes": "Vec::is_empty",
    "Map": "serde_json::Map::is_empty",
}
SETTER_RESERVED = {"new", "clone", "default", "from", "into", "eq", "ne", "fmt", "borrow", "as_ref", "to_owned", "drop"}


class TypesMixin:
    # ---- type names ----
    def public_types(self) -> set[str]:
        ns = self.d.get("namespaces")
        if not ns:
            return set(self.T)
        return {n for n in set(ns["types"]) | {n for n in ns["top"] if n in self.T} if self.T[n].get("public", True)}

    def rty(self, t: dict) -> str:
        k = t["k"]
        simple = {"string": "String", "integer": "i64", "number": "f64", "boolean": "bool", "json": "Json",
                  "json_object": "serde_json::Map<String, Json>", "bytes": "Vec<u8>"}
        if k in simple:
            return simple[k]
        if k == "list":
            return f"Vec<{self.rty(t['of'])}>"
        if k == "map":
            return f"BTreeMap<String, {self.rty(t['of'])}>"
        if k == "class":
            return t["name"]
        return t["name"]

    def resp_ty(self, name: str | None) -> str:
        return name if name else "Json"

    # ---- recursion ----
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

    # ---- member shapes ----
    def is_plain(self, f: dict) -> bool:
        """Whether a member is a plain value (empty or zero is "not set") rather than an `Option`."""
        if f.get("host") or f.get("handle"):
            return False
        if "render" in f:
            return f["render"] == "plain"
        if "plain" in f:
            return bool(f["plain"])
        k = f["type"]["k"]
        if k in ("string", "list", "map", "bytes", "json", "json_object"):
            return True
        if k in ("integer", "number", "boolean"):
            return f.get("default") in (None, 0, 0.0, False)
        return False

    def is_required_value(self, struct: dict, f: dict) -> bool:
        """A member of a data type the schema requires and does not allow null is a plain value, never an `Option` (union values have no default)."""
        if "direction" not in struct or f.get("render") != "required":
            return False
        t = f["type"]
        if t["k"] == "list" and t["of"]["k"] == "bytes":
            return False
        return True

    def has_no_default(self, struct: dict, f: dict) -> bool:
        """A required member that no value may stand for, so the caller gives it to `new`: a union value has no default, and a request's yes or
        no that the schema gives no default must not be sent as false because it was left unset."""
        if not self.is_required_value(struct, f):
            return False
        t = f["type"]
        if t["k"] == "type":
            return self.T[t["name"]]["kind"] == "union"
        return t["k"] == "boolean" and struct["direction"] == "request" and f.get("default") is None

    def shape(self, struct: dict, f: dict) -> dict:
        """How a member is declared: Rust type, serde attributes and the setter that sets it."""
        t = f["type"]
        k = t["k"]
        host, handle = f.get("host"), f.get("handle")
        if f.get("render") == "filled":
            host = handle = None  # the SDK fills it from the handle the class holds: a wire member, never an object
        if host or handle:
            return self.host_shape(struct, f)
        base = self.rty(t)
        boxed = (struct["name"], f["key"]) in self.recursive
        attrs = [f"rename = {json.dumps(f['key'])}"]
        required = self.is_required_value(struct, f)
        if self.is_plain(f) or required:
            if k == "string":
                kind, skip = "String", SKIP["String"]
            elif k == "boolean":
                kind, skip = "bool", SKIP["bool"]
            elif k == "integer":
                kind, skip = "i64", SKIP["i64"]
            elif k == "number":
                kind, skip = "f64", SKIP["f64"]
            elif k == "json":
                kind, skip = "Json", SKIP["Json"]
            elif k == "json_object":
                kind, skip = "Map", SKIP["Map"]
            elif k == "bytes":
                kind, skip = "Bytes", SKIP["Bytes"]
            elif k == "list":
                kind, skip = "List", "Vec::is_empty"
            elif k == "map":
                kind, skip = "Dict", "BTreeMap::is_empty"
            elif k == "type":
                kind, skip = "Type", "ish_core::ffi::c_api::wire_is_default"
            else:
                raise SystemExit(f"{struct['name']}.{f['key']}: a {k} member is not plain")
            if skip and not required:
                attrs.append(f"skip_serializing_if = {json.dumps(skip)}")
            if k == "number":
                attrs.append('with = "crate::runtime::serde_f64"')
            elif k == "bytes":
                attrs.append('with = "crate::runtime::serde_bytes"')
            elif k == "list" and t["of"]["k"] == "number":
                attrs.append('with = "crate::runtime::serde_vec_f64"')
            elif k == "list" and t["of"]["k"] == "bytes":
                raise SystemExit(f"{struct['name']}.{f['key']}: a list of bytes has no wire form")
            if any(a.startswith("skip_serializing_if") for a in attrs):
                attrs.insert(1, "default")  # a plain member left out of the JSON is its zero value (Rust omits what is not set)
            if boxed:
                return {"ty": f"Box<{base}>", "attrs": attrs, "optional": False, "kind": "Boxed", "boxed": True, "host": False, "base": base}
            return {"ty": base, "attrs": attrs, "optional": False, "kind": kind, "boxed": False, "host": False}
        ty = f"Box<{base}>" if boxed else base
        attrs.insert(1, "default")
        attrs.append('skip_serializing_if = "Option::is_none"')
        if k == "number":
            attrs.append('with = "crate::runtime::serde_opt_f64"')
        elif k == "list" and t["of"]["k"] == "number":
            attrs.append('with = "crate::runtime::serde_opt_vec_f64"')
        elif k == "bytes":
            attrs.append('with = "crate::runtime::serde_opt_bytes"')
        return {"ty": f"Option<{ty}>", "attrs": attrs, "optional": True, "kind": k, "boxed": boxed, "host": False, "base": base}

    def host_shape(self, struct: dict, f: dict) -> dict:
        """A member the host keeps: an object or list of objects (sent as handle ids), a function, a tool list or a cancellation."""
        handle, host = f.get("handle"), f.get("host")
        if handle:
            cls = handle["class"]
            if not handle.get("list") and f.get("render") in ("plain", "required"):
                return {"ty": cls, "attrs": [f"rename = {json.dumps(f['key'])}", "skip_deserializing"] + ['skip_serializing_if = "crate::runtime::handle_unset"'] + ['serialize_with = "crate::runtime::handle_id_ser"'], "optional": False, "kind": "handle_plain", "boxed": False, "host": True, "class": cls, "handle": handle}
            if handle.get("list") and f.get("render") == "optional":
                return {"ty": f"Option<Vec<{cls}>>", "attrs": ["skip"], "optional": True, "kind": "handle_list_opt", "boxed": False, "host": True, "class": cls, "handle": handle}
            ty = f"Vec<{cls}>" if handle.get("list") else f"Option<{cls}>"
            return {"ty": ty, "attrs": ["skip"], "optional": not handle.get("list"), "kind": "handle_list" if handle.get("list") else "handle",
                    "boxed": False, "host": True, "class": cls, "handle": handle}
        return self.host_member_shape(host, f)

    def host_member_shape(self, host: dict, f: dict) -> dict:
        kind = host["kind"]
        if kind == "cancellation":
            return {"ty": "Option<Cancellation>", "attrs": ["skip"], "optional": True, "kind": "cancellation", "boxed": False, "host": True}
        if kind in ("tools", "subagents"):
            return {"ty": f"Option<Vec<{host['item']}>>", "attrs": ["skip"], "optional": True, "kind": kind, "boxed": False, "host": True, "item": host["item"]}
        if kind in ("function", "callback"):
            sig = host["signature"]
            return {"ty": f"Option<{FUNCTIONS[sig]['handler']}>", "attrs": ["skip"], "optional": True, "kind": "function",
                    "boxed": False, "host": True, "signature": sig, "asynchronous": f["name"].startswith("async_")}
        if kind == "functions_by_name":
            sig = host["signature"]
            return {"ty": f"Option<BTreeMap<String, {FUNCTIONS[sig]['handler']}>>", "attrs": ["skip"], "optional": True, "kind": "functions_by_name",
                    "boxed": False, "host": True, "signature": sig}
        raise SystemExit(f"host member kind {kind}")

    def fident(self, f: dict) -> str:
        """The field a data type's member lives in: its wire key when that is a plain snake-case word (the key is the member's identity across the SDKs)."""
        key = f.get("key")
        if key and not f.get("host") and not f.get("handle") and not f.get("name_wins") and re.fullmatch(r"[a-z][a-z0-9_]*", key):
            return ident(key)
        return ident(f["name"])

    def setter(self, struct: dict, f: dict, s: dict) -> str:
        field = self.fident(f) if "direction" in struct else ident(f["name"])
        # a setter never shares the name of an associated function every type has (`new`, `default`, `clone`, ...)
        name = ident(f["name"] + "_") if f["name"] in SETTER_RESERVED else ident(f["name"])
        d = doc(f.get("doc", ""), "    ")
        t = f["type"]
        k = t["k"]
        head = f"{d}    pub fn {name}(mut self, value: "
        if s["host"]:
            return self.host_setter(f, s, head, field)
        if s["optional"] and k == "list" and not s["boxed"] and t["of"]["k"] != "number":
            of = self.rty(t["of"])
            return (f"{head}impl IntoIterator<Item = impl Into<{of}>>) -> Self {{\n        self.{field} = Some(value.into_iter().map(Into::into).collect());\n        self\n    }}\n\n")
        if s["optional"] and k == "map" and not s["boxed"]:
            of = self.rty(t["of"])
            return (f"{head}impl IntoIterator<Item = (impl Into<String>, impl Into<{of}>)>) -> Self {{\n"
                    f"        self.{field} = Some(value.into_iter().map(|(key, value)| (key.into(), value.into())).collect());\n        self\n    }}\n\n")
        if s["optional"]:
            wrap = "Some(Box::new(value.into()))" if s["boxed"] else "Some(value.into())"
            return f"{head}impl Into<{s['base']}>) -> Self {{\n        self.{field} = {wrap};\n        self\n    }}\n\n"
        kind = s["kind"]
        if kind == "List":
            of = self.rty(t["of"])
            return (f"{head}impl IntoIterator<Item = impl Into<{of}>>) -> Self {{\n        self.{field} = value.into_iter().map(Into::into).collect();\n        self\n    }}\n\n")
        if kind == "Dict":
            of = self.rty(t["of"])
            return (f"{head}impl IntoIterator<Item = (impl Into<String>, impl Into<{of}>)>) -> Self {{\n"
                    f"        self.{field} = value.into_iter().map(|(key, value)| (key.into(), value.into())).collect();\n        self\n    }}\n\n")
        if kind == "Boxed":
            return f"{head}impl Into<{s['base']}>) -> Self {{\n        self.{field} = Box::new(value.into());\n        self\n    }}\n\n"
        return f"{head}impl Into<{s['ty']}>) -> Self {{\n        self.{field} = value.into();\n        self\n    }}\n\n"

    def host_setter(self, f: dict, s: dict, head: str, field: str) -> str:
        kind = s["kind"]
        if kind == "handle":
            return f"{head}impl Into<{s['class']}>) -> Self {{\n        self.{field} = Some(value.into());\n        self\n    }}\n\n"
        if kind == "handle_list_opt":
            return (f"{head}impl IntoIterator<Item = impl Into<{s['class']}>>) -> Self {{\n        self.{field} = Some(value.into_iter().map(Into::into).collect());\n        self\n    }}\n\n")
        if kind == "handle_plain":
            return f"{head}impl Into<{s['class']}>) -> Self {{\n        self.{field} = value.into();\n        self\n    }}\n\n"
        if kind == "handle_list":
            return (f"{head}impl IntoIterator<Item = impl Into<{s['class']}>>) -> Self {{\n        self.{field} = value.into_iter().map(Into::into).collect();\n        self\n    }}\n\n")
        if kind == "cancellation":
            return f"{head}impl Into<Cancellation>) -> Self {{\n        self.{field} = Some(value.into());\n        self\n    }}\n\n"
        if kind in ("tools", "subagents"):
            return (f"{head}impl IntoIterator<Item = impl Into<{s['item']}>>) -> Self {{\n        self.{field} = Some(value.into_iter().map(Into::into).collect());\n        self\n    }}\n\n")
        return self.function_setter(s, f, head.replace("value: ", "function: "), field)

    def function_setter(self, s: dict, f: dict, head: str, field: str) -> str:
        """The setter of a function member: any closure of the signature, wrapped into the internal handler by the generated handlers."""
        fn = FUNCTIONS[s["signature"]]
        asynchronous = s.get("asynchronous")
        generic = fn["generic"]
        if asynchronous:
            gen = f"<{generic or ''}{', ' if generic else ''}Fut: std::future::Future<Output = Result<{fn['ret']}, Error>> + Send + 'static>"
        else:
            gen = f"<{generic}>" if generic else ""
        ret = fn["ret"]
        args = fn["args"]
        wrap = fn["wrap"] + ("_async" if asynchronous else "")
        if s["kind"] == "functions_by_name":
            return (f"{head.split('(mut self')[0]}(mut self, hooks: impl IntoIterator<Item = (impl Into<String>, crate::handlers::{fn['handler']})>) -> Self {{\n"
                    f"        self.{field} = Some(hooks.into_iter().map(|(name, function)| (name.into(), function)).collect());\n        self\n    }}\n\n")
        head = head.replace(f"pub fn {field}(", f"pub fn {field}{gen}(", 1)
        out = f"{head}{self.fn_bound(fn, asynchronous)}) -> Self {{\n        self.{field} = Some(crate::handlers::{wrap}(function));\n        self\n    }}\n\n"
        if not asynchronous and (s["signature"] in ("lifecycle", "policy") or (f.get("hidden") and s["signature"] == "tool")):
            # A lifecycle or policy handler, and a function option (the fallback of a graph run), is also given as an asynchronous
            # function: the same member, whose handler says which of the two it is.
            agen = f"<{generic or ''}{', ' if generic else ''}Fut: std::future::Future<Output = Result<{fn['ret']}, Error>> + Send + 'static>"
            ahead = head.replace(f"pub fn {field}{gen}(", f"pub fn {field}_async{agen}(", 1)
            out += f"{ahead}{self.fn_bound(fn, True)}) -> Self {{\n        self.{field} = Some(crate::handlers::{fn['wrap']}_async(function));\n        self\n    }}\n\n"
        return out

    def fn_bound(self, fn: dict, asynchronous: bool) -> str:
        if asynchronous:
            return f"impl Fn({fn['args']}) -> Fut + Send + Sync + 'static"
        return f"impl Fn({fn['args']}) -> Result<{fn['ret']}, Error> + Send + Sync + 'static"

    # ---- types ----
    def struct_has_host(self, t: dict) -> bool:
        return any((f.get("host") or f.get("handle")) and f.get("render") != "filled" for f in t["fields"])

    def required_new(self, t: dict) -> str:
        """`new(required members)` of a type with no default value: what the schema requires comes from the caller, the rest is unset."""
        zero = {"string": "String::new()", "boolean": "false", "integer": "0", "number": "0.0", "json": "Json::Null", "json_object": "serde_json::Map::new()",
                "list": "Vec::new()", "map": "BTreeMap::new()"}
        params, inits = [], []
        for f in t["fields"]:
            s = self.shape(t, f)
            name = self.fident(f)
            if self.is_required_value(t, f):
                k = f["type"]["k"]
                if k == "string":
                    params.append(f"{name}: impl Into<String>")
                    inits.append(f"{name}: {name}.into()")
                elif k in ("type", "class"):  # a class: an object the host keeps
                    params.append(f"{name}: impl Into<{f['type']['name']}>")
                    inits.append(f"{name}: {'Box::new(' + name + '.into())' if s['boxed'] else name + '.into()'}")
                elif k == "json":
                    params.append(f"{name}: impl Into<Json>")
                    inits.append(f"{name}: {name}.into()")
                else:
                    params.append(f"{name}: {s['ty']}")
                    inits.append(name if name.isidentifier() else f"{name}: {name}")
            elif s["host"]:
                inits.append(f"{name}: Default::default()")  # an object the host keeps: unset it is absent, and the core refuses it
            elif s["optional"]:
                inits.append(f"{name}: None")
            else:
                inits.append(f"{name}: {zero[f['type']['k']]}")
        if t["open"] and not t.get("union_member"):
            inits.append("extra: BTreeMap::new()")
        inits.append("nulls: crate::runtime::Nulls::none()")
        return (f"    /// A {t['name']} with its required members; the others are unset.\n    pub fn new({', '.join(params)}) -> Self {{\n"
                f"        {t['name']} {{ {', '.join(inits)} }}\n    }}\n\n")

    def struct_rs(self, t: dict) -> str:
        n = t["name"]
        host = self.struct_has_host(t)
        derives = "Debug, Clone, Default" if host else "Debug, Clone, PartialEq, Default"
        no_default = any(self.has_no_default(t, f) for f in t["fields"])
        if no_default:
            derives = derives.replace(", Default", "")  # (`has_no_default`): the required members are the caller's
        keeps = t["open"] and not t.get("union_member") and t.get("extra") == "keep"
        hidden = keeps or any(f.get("render") == "filled" or f.get("secret") for f in t["fields"])
        if hidden:
            derives = derives.replace("Debug, ", "")
        vis = "pub" if t.get("public", True) else "pub(crate)"
        lines = [doc(t["doc"]), f"#[derive({derives})]\n", f"{vis} struct {n} {{\n"]
        mirror = [f"#[derive(Serialize, Deserialize)]\n#[serde(remote = {json.dumps(n)})]\n" + ("#[serde(deny_unknown_fields)]\n" if t.get("union_member") else "") + f"struct {n}Wire {{\n"]
        known = []
        setters = []
        for f in t["fields"]:
            s = self.shape(t, f)
            attrs = ", ".join(s["attrs"] + (["skip_serializing"] if f.get("render") == "filled" else []))  # a filled member is never part of the value's serialisation
            lines.append(doc(f.get("doc", ""), "    ") + f"    {'pub(crate)' if f.get('render') == 'filled' else 'pub'} {self.fident(f)}: {s['ty']},\n")
            mirror.append(f"    #[serde({attrs})]\n    {self.fident(f)}: {s['ty']},\n")
            if not any(a.strip() == "skip" for a in s["attrs"]):
                known.append(json.dumps(f["key"]))
            if f.get("flat"):
                # the members the description nests under this one are set flat on the request: `mode(..)` sets `options.mode`
                inner = self.T[f["type"]["name"]]
                for key in f["flat"]:
                    g = next(g for g in inner["fields"] if g["key"] == key)
                    text = self.setter(inner, g, self.shape(inner, g))
                    setters.append(text.replace(f"self.{self.fident(g)} =", f"self.{self.fident(f)}.{self.fident(g)} =", 1))
            elif f.get("render") != "filled":
                setters.append(self.setter(t, f, s))
        if t["open"] and not t.get("union_member"):
            lines.append("    /// Members this SDK version does not know: kept as given (never a declared member of the value).\n    pub(crate) extra: BTreeMap<String, Json>,\n" if keeps else "    /// Members this SDK version does not know, kept as given.\n    pub extra: BTreeMap<String, Json>,\n")
            if t.get("extra") == "send":
                # the request's `extra` goes to Rust as given (Rust writes its keys beside the known members)
                mirror.append('    #[serde(rename = "extra", default, skip_serializing_if = "BTreeMap::is_empty")]\n    extra: BTreeMap<String, Json>,\n')
                known.append('"extra"')
            else:
                mirror.append("    #[serde(flatten)]\n    extra: BTreeMap<String, Json>,\n")
        lines.append("    /// Members Rust sent as an explicit null (written back as one).\n    pub(crate) nulls: crate::runtime::Nulls,\n")
        mirror.append("    #[serde(skip)]\n    nulls: crate::runtime::Nulls,\n")
        # a request that sends `extra`: the keys of a flat value that no member knows are its extra (they are sent as the `extra` member)
        unknown = (f"        // disjoint: struct-keys\n        value.extra.extend(raw.as_object().into_iter().flatten().filter(|(key, _)| ![{', '.join(known)}].contains(&key.as_str())).map(|(key, member)| (key.clone(), member.clone())));\n"
                   if t["open"] and not t.get("union_member") and t.get("extra") == "send" else "")
        codec = (f"impl Serialize for {n} {{\n    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {{\n"
                 f"        let mut value = {n}Wire::serialize(self, serde_json::value::Serializer).map_err(serde::ser::Error::custom)?;\n"
                 f"        self.nulls.write(&mut value);\n        value.serialize(serializer)\n    }}\n}}\n\n"
                 f"impl<'de> Deserialize<'de> for {n} {{\n    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {{\n"
                 f"        let raw = Json::deserialize(deserializer)?;\n        let nulls = crate::runtime::Nulls::of(&raw, &[{', '.join(known)}]);\n"
                 f"        let mut value = {n}Wire::deserialize(raw.clone()).map_err(serde::de::Error::custom)?;\n        value.nulls = nulls;\n{unknown}        Ok(value)\n    }}\n}}\n\n")
        lines.append("}\n\n")
        if hidden:
            shown = "".join(debug_field(self.fident(f), f) for f in t["fields"] if f.get("render") != "filled")
            extra = "            .field(\"extra\", &self.extra)\n" if t["open"] and not t.get("union_member") and not keeps else ""
            lines.append(f"/// What the value holds, without the handles the class fills (they are never shown).\nimpl std::fmt::Debug for {n} {{\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n        f.debug_struct({json.dumps(n)})\n{shown}{extra}            .finish()\n    }}\n}}\n\n")
        lines.append("".join(mirror) + "}\n\n")
        lines.append(codec)
        shorthand = ""
        if t.get("string_shorthand"):
            key = t["string_shorthand"]
            f = next(x for x in t["fields"] if x["key"] == key)
            s = self.shape(t, f)
            value = "Some(value.into())" if s["optional"] else "value.into()"
            shorthand = (f"    /// The value naming only its `{key}` (the schema's string shorthand): Rust resolves the rest.\n"
                         f"    pub fn from_{f['name']}(value: impl Into<String>) -> Self {{\n        {n} {{ {self.fident(f)}: {value}, ..{n}::default() }}\n    }}\n\n")
        if no_default:
            lines.append(f"impl {n} {{\n{self.required_new(t)}{shorthand}{''.join(setters).rstrip()}\n}}\n\n")
        else:
            lines.append(f"impl {n} {{\n    /// An empty {n}: every member unset.\n    pub fn new() -> Self {{\n        Self::default()\n    }}\n\n{shorthand}{''.join(setters).rstrip()}\n}}\n\n")
        lines.append(f"impl From<&{n}> for {n} {{\n    fn from(value: &{n}) -> Self {{\n        value.clone()\n    }}\n}}\n\n")
        wire = self.wire_fn(t)
        if wire:
            lines.append(wire)
        return "".join(lines)

    def wire_fn(self, t: dict) -> str:
        """`wire`: the struct as the JSON Rust receives: its members, then the handle id of every object member (made first if needed)."""
        handles = [f for f in t["fields"] if f.get("handle") and f.get("render") != "filled"]
        if not handles:
            return ""
        n = t["name"]
        rows = []
        for f in handles:
            key, field = json.dumps(f["key"]), self.fident(f)
            if f["handle"].get("list") and f.get("render") == "optional":
                fn = "row_handles_opt"
            elif f["handle"].get("list"):
                fn = "row_handles"
            elif f.get("render") in ("plain", "required"):
                fn = "row_handle_set"
            else:
                fn = "row_handle"
            rows.append(f"            crate::runtime::{fn}({key}, &self.{field}),\n")
        return (f"impl {n} {{\n    /// The JSON members of this value, the objects it holds as their handle ids.\n    pub(crate) fn wire(&self) -> Result<Json, Error> {{\n"
                f"        let mut value = crate::runtime::encode_value(self)?;\n        let members = value.as_object_mut().ok_or_else(|| crate::errors::encode_failed(\"not an object\"))?;\n"
                + "        crate::runtime::fill(members, [\n" + "".join(rows) + "        ])?;\n        Ok(value)\n    }\n}\n\n")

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
                f"impl From<String> for {n} {{\n    fn from(value: String) -> Self {{\n        {n}(Cow::Owned(value))\n    }}\n}}\n\n"
                f"impl From<&{n}> for {n} {{\n    fn from(value: &{n}) -> Self {{\n        value.clone()\n    }}\n}}\n\n")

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
        first = next((v for v in t["variants"] if (n, v) not in self.recursive), t["variants"][0])
        zero = ""
        froms = "".join(f"impl From<{v}> for {n} {{\n    fn from(value: {v}) -> Self {{\n        {n}::{v}({'Box::new(value)' if (n, v) in self.recursive else 'value'})\n    }}\n}}\n\n" for v in t["variants"])
        return (doc(t["doc"]) + f"#[derive(Debug, Clone, PartialEq)]\npub enum {n} {{\n{''.join(rows)}}}\n\n" + zero + froms + encoded + decode
                + f"impl From<&{n}> for {n} {{\n    fn from(value: &{n}) -> Self {{\n        value.clone()\n    }}\n}}\n\n")

    def type_rs(self, name: str) -> str:
        return self.type_body(name) + self.json_from(name)

    def json_from(self, name: str) -> str:
        """A type is a JSON value where a member takes any JSON (`model_config(ModelConfig::new()...)`)."""
        return (f"impl From<{name}> for Json {{\n    fn from(value: {name}) -> Json {{\n        serde_json::to_value(&value).unwrap_or(Json::Null)\n    }}\n}}\n\n"
                f"impl From<&{name}> for Json {{\n    fn from(value: &{name}) -> Json {{\n        serde_json::to_value(value).unwrap_or(Json::Null)\n    }}\n}}\n\n")

    def type_body(self, name: str) -> str:
        t = self.T[name]
        if t["kind"] == "enum":
            return self.enum_rs(t)
        if t["kind"] == "struct":
            out = self.struct_rs(t)
            if name == "AgentRunRequest":
                hosts = self.hosts_fn(t["fields"]).replace("Hosts", "crate::agent::Hosts")
                out += f"impl {name} {{\n{hosts}}}\n\n"
            return out
        return self.union_rs(t)

    def types_header(self, extra_uses: str = "") -> str:
        return (BANNER + "#![allow(clippy::all, missing_docs, dead_code, unused_imports)]\n\nuse crate::errors::Error;\nuse crate::handlers::*;\nuse crate::runtime::{Cancellation, Json};\nuse crate::values::*;\nuse serde_json::Map;\n"
                + extra_uses + "use serde::{Deserialize, Serialize};\nuse std::borrow::Cow;\nuse std::collections::BTreeMap;\n\n")

    def types_rs(self) -> str:
        """The public `types` namespace: every type a program names that is not one of the top-level names."""
        public = self.public_types()
        body = "".join(self.type_rs(n) for n in sorted(self.T) if n in public)
        return self.types_header("use crate::classes::*;\nuse crate::wire::*;\nuse crate::runtime::*;\n") + body

    def wire_rs(self) -> str:
        """Types only the SDK's internal layer names (descriptors, callback requests, ...)."""
        public = self.public_types()
        body = "".join(self.type_rs(n) for n in sorted(self.T) if n not in public)
        return self.types_header("use crate::classes::*;\nuse crate::types::*;\nuse crate::runtime::*;\n") + body

    # ---- errors ----
    def error_rs(self) -> str:
        e = self.d["errors"]
        classes = e["classes"]
        kinds = {"string": ("String", "String::is_empty"), "integer": ("i64", "ish_core::ffi::c_api::wire_is_zero"), "number": ("f64", "ish_core::ffi::c_api::wire_is_zero_float"),
                 "boolean": ("bool", "ish_core::ffi::c_api::wire_is_false"), "object": ("BTreeMap<String, Json>", "BTreeMap::is_empty"), "array": ("Vec<Json>", "Vec::is_empty")}
        base = e["base"].removesuffix("Error")
        names = [(c, f"{c}Error") for c in classes]
        blocks, variants, ctor_rows, dispatch, wraps = [], [f"    {base}(Box<{base}Error>),\n"], [], [], {}
        for c, v in [(base, {"doc": "An error whose code no class names, or none.", "codes": [], "details": {}})] + list(classes.items()):
            name = f"{c}Error"
            code = v["codes"][0] if v["codes"] else None
            if c != base:
                variants.append(f"    {c}(Box<{name}>),\n")
            block = [doc(v["doc"]), f"#[derive(Debug, Clone)]\npub struct {name} {{\n    /// The details members of the error.\n    pub details: {c + 'Details' if v['details'] else 'serde_json::Map<String, Json>'},\n    failure: Failure,\n}}\n\n"]
            if v["details"]:
                fields = []
                for member, spec in v["details"].items():
                    ts = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
                    ts = [x for x in ts if x != "null"]
                    named = spec.get("x-ish-type")
                    if named:
                        ty, skip, attrs = f"Option<{named}>", "Option::is_none", []
                        if spec.get("type") == "array":
                            ty, skip = f"Vec<{named}>", "Vec::is_empty"
                    elif len(ts) == 1:
                        ty, skip = kinds[ts[0]]
                        attrs = []
                    else:
                        ty, skip, attrs = "Json", "Json::is_null", []
                    parts = [f"rename = {json.dumps(member)}", "default"]
                    if skip:
                        parts.append(f"skip_serializing_if = {json.dumps(skip)}")
                    if ty == "f64":
                        parts.append('with = "crate::runtime::serde_f64"')
                    fields.append(f"    #[serde({', '.join(parts)})]\n    pub {ident(snake_words(member))}: {ty},\n")
                blocks_details = (f"#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]\n/// The details members of {'an ' if c[0] in 'AEIOU' else 'a '}{c} error.\n"
                                  f"pub struct {c}Details {{\n{''.join(fields)}}}\n\n")
            else:
                blocks_details = ""
            block.insert(0, blocks_details)
            block.append(f"impl {name} {{\n    /// The stable machine code Rust sent; None when it sent none.\n    pub fn code(&self) -> Option<&str> {{\n        self.failure.code()\n    }}\n\n"
                         f"    /// Rust's message, verbatim.\n    pub fn message(&self) -> &str {{\n        self.failure.message()\n    }}\n\n"
                         f"    /// The details object as Rust sent it ({{}} when it sent none).\n    pub fn raw_details(&self) -> &serde_json::Map<String, Json> {{\n        self.failure.raw_details()\n    }}\n\n"
                         f"    /// The host error that caused this one, when a host callback failed.\n    pub fn cause(&self) -> Option<&(dyn std::error::Error + Send + Sync + 'static)> {{\n        self.failure.cause()\n    }}\n}}\n\n")
            block.append(f"impl fmt::Display for {name} {{\n    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {{\n        self.failure.fmt(f)\n    }}\n}}\n\n")
            block.append(f"impl std::error::Error for {name} {{\n    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {{\n        std::error::Error::source(&self.failure)\n    }}\n}}\n\n")
            block.append(f"impl From<{name}> for Error {{\n    fn from(error: {name}) -> Error {{\n        Error::{c}(Box::new(error))\n    }}\n}}\n\n")
            if v["details"]:
                wrap = (f"fn wrap(failure: Failure) -> Result<Error, Error> {{\n        let details = crate::runtime::decode(crate::runtime::decode_envelope(Some(ish_core::ffi::c_api::typed_error_details_required(failure.code(), &Json::Object(failure.details.clone())).to_string()))?)?;\n"
                        f"        Ok(Error::{c}(Box::new({name} {{ details, failure }})))\n    }}")
            else:
                wrap = (f"fn wrap(failure: Failure) -> Result<Error, Error> {{\n        Ok(Error::{c}(Box::new({name} {{ details: failure.details.clone(), failure }})))\n    }}")
            wraps[c] = f"{name}::wrap"
            if v["details"]:
                new_args = f"message: impl Into<String>, details: {c}Details"
                new_body = (f"let members = match serde_json::to_value(&details) {{\n            Ok(Json::Object(members)) => members,\n            _ => serde_json::Map::new(),\n        }};\n"
                            f"        {name} {{ details, failure: Failure::of(Some(code_of({json.dumps(c)})), message.into(), members) }}")
            elif code:
                new_args = "message: impl Into<String>"
                new_body = f"{name} {{ details: serde_json::Map::new(), failure: Failure::of(Some(code_of({json.dumps(c)})), message.into(), serde_json::Map::new()) }}"
            else:
                new_args = "message: impl Into<String>, code: Option<&str>, details: serde_json::Map<String, Json>, cause: Option<Cause>"
                new_body = (f"let failure = Error::new(message, code, details, cause).failure().clone();\n"
                            f"        {name} {{ details: failure.details.clone(), failure }}")
            block.append(f"impl {name} {{\n    /// {'An' if c[0] in 'AEIOU' else 'A'} {c} error{f' (code {code})' if code else ''}.\n    pub fn new({new_args}) -> {name} {{\n        {new_body}\n    }}\n\n    {wrap}\n}}\n\n")
            blocks.append("".join(block))
        callback = self.d["errors"]["callback_details"]
        callback_fields = "".join(
            f"    {ident(name)}: Option<{'u64' if (spec['type'] if isinstance(spec['type'], str) else [x for x in spec['type'] if x != 'null'][0]) == 'integer' else 'String'}>,\n"
            for name, spec in callback.items())
        code_rows = "".join(f'    ({json.dumps(code)}, {json.dumps(cls)}, {wraps[cls]}),\n' for code, cls in e["codes"].items())
        each_arms = "".join(f"            Error::{c}($class) => {{\n                let $name = {json.dumps(c)};\n                $body\n            }}\n" for c in [base] + list(classes))
        named_uses = sorted({spec["x-ish-type"] for v in classes.values() for spec in v["details"].values() if spec.get("x-ish-type")})
        named_use = f"use crate::types::{{{', '.join(named_uses)}}};\n" if named_uses else ""
        return BANNER + f'''#![allow(clippy::all, missing_docs, dead_code, unused_imports)]

use crate::runtime::{{Json, Session}};
{named_use}use serde::{{Deserialize, Serialize}};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

/// The members a failed host callback adds to the details of its error (the description's `callback_details`).
#[derive(Deserialize)]
struct CallbackDetails {{
{callback_fields}}}

/// Builds the class's error from a failure (an error whose typed details do not decode is the catalogue's `envelope_malformed`).
type Wrap = fn(Failure) -> Result<Error, Error>;

/// Every stable error code, the name of its class and the function that makes the class's error (error-codes.json).
const CLASSES: &[(&str, &str, Wrap)] = &[
{code_rows}];

/// The code of a class, from the table above.
fn code_of(class: &str) -> &str {{
    CLASSES.iter().find(|row| row.1 == class).map_or(class, |row| row.0)
}}

/// The function making the error of a code's class; None for a code outside the catalogue. An absent code is the base error's.
fn class_of(sent: Option<&str>) -> Option<Wrap> {{
    match sent {{
        None => Some({base}Error::wrap),
        Some(name) => CLASSES.iter().find(|row| row.0 == name).map(|row| row.2),
    }}
}}

/// Runs `body` over the failure-carrying value of whichever class `error` is, with the class's name: the one list of the classes.
macro_rules! each_error {{
    ($error:expr, $class:ident, $name:ident => $body:expr) => {{
        match $error {{
{each_arms}        }}
    }};
}}

/// The answer of Rust (`ish_ffi_host_error`) for a host-side error code: the catalogue's message filled by Rust, the details normalised by Rust.
fn host_answer(code: &str, details: Option<&serde_json::Map<String, Json>>) -> Option<String> {{
    let code_text = std::ffi::CString::new(code).ok()?;
    let details_text = details.and_then(|members| std::ffi::CString::new(Json::Object(members.clone()).to_string()).ok());
    let details_ptr = details_text.as_ref().map_or(std::ptr::null(), |text| text.as_ptr());
    unsafe {{ crate::runtime::take(ish_core::ffi::c_api::ish_ffi_host_error(code_text.as_ptr(), details_ptr)) }}
}}

/// The error of a failure envelope, with the host error that caused it.
fn caused(answer: Result<Json, Error>, cause: Option<Cause>) -> Error {{
    match answer {{
        Err(error) => Error::with_failure(error, |failure| failure.cause = cause.map(Arc::from)),
        // a success where a failure was asked for is not the envelope Rust promises
        Ok(_) => host_error("envelope_malformed", None, cause),
    }}
}}

pub(crate) fn host_error(code: &str, details: Option<serde_json::Map<String, Json>>, cause: Option<Cause>) -> Error {{
    caused(crate::runtime::decode_envelope(host_answer(code, details.as_ref())), cause)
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

/// What every error carries: Rust's message verbatim, its stable code, its details (a JSON object) and its cause.
#[derive(Debug, Clone)]
pub(crate) struct Failure {{
    code: Option<String>,
    message: String,
    details: serde_json::Map<String, Json>,
    cause: Option<Arc<dyn std::error::Error + Send + Sync>>,
}}

impl fmt::Display for Failure {{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {{
        f.write_str(&self.message)
    }}
}}

impl std::error::Error for Failure {{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {{
        self.cause.as_deref().map(|e| e as &(dyn std::error::Error + 'static))
    }}
}}

impl Failure {{
    /// A failure with the code (none for an error no class names), message and details Rust sent; no cause.
    fn of(code: Option<&str>, message: String, details: serde_json::Map<String, Json>) -> Failure {{
        Failure {{ code: code.map(str::to_string), message, details, cause: None }}
    }}

    /// The stable machine code Rust sent; None when it sent none.
    pub fn code(&self) -> Option<&str> {{
        self.code.as_deref()
    }}

    /// Rust's message, verbatim.
    pub fn message(&self) -> &str {{
        &self.message
    }}

    /// The details object as Rust sent it ({{}} when it sent none).
    pub fn raw_details(&self) -> &serde_json::Map<String, Json> {{
        &self.details
    }}

    /// The host error that caused this one, when a host callback failed.
    pub fn cause(&self) -> Option<&(dyn std::error::Error + Send + Sync + 'static)> {{
        self.cause.as_deref()
    }}
}}

/// The one error of the SDK: one variant per error class, each holding the class's own error with its typed `details`.
#[derive(Debug, Clone)]
pub enum Error {{
{''.join(variants)}}}

impl fmt::Display for Error {{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {{
        self.failure().fmt(f)
    }}
}}

impl std::error::Error for Error {{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {{
        std::error::Error::source(self.failure())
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

{chr(10).join(b.rstrip() + chr(10) for b in blocks)}
impl Error {{
    /// An error: its message, stable code (none for an error no class names), details object and the error that caused it.
    pub fn new(message: impl Into<String>, code: Option<&str>, details: serde_json::Map<String, Json>, cause: Option<Cause>) -> Error {{
        let failure = Failure {{ cause: cause.map(Arc::from), ..Failure::of(code, message.into(), details) }};
        let Some(wrap) = class_of(code) else {{
            return host_error("envelope_malformed", None, None);
        }};
        let (Ok(error) | Err(error)) = wrap(failure);
        error
    }}

    /// The class name of the error (`ApprovalRequired`, ...).
    pub(crate) fn class_name(&self) -> &'static str {{
        each_error!(self, _error, name => name)
    }}

    fn failure(&self) -> &Failure {{
        each_error!(self, error, _name => &error.failure)
    }}

    /// The stable machine code Rust sent; None when it sent none.
    pub fn code(&self) -> Option<&str> {{
        self.failure().code()
    }}

    /// Rust's message, verbatim.
    pub fn message(&self) -> &str {{
        self.failure().message()
    }}

    /// The details object as Rust sent it ({{}} when it sent none); each class also has them typed in its `details` member.
    pub fn raw_details(&self) -> &serde_json::Map<String, Json> {{
        self.failure().raw_details()
    }}

    /// The host error that caused this one, when a host callback failed.
    pub fn cause(&self) -> Option<&(dyn std::error::Error + Send + Sync + 'static)> {{
        self.failure().cause()
    }}

    pub(crate) fn with_cause(self, session: &Session) -> Error {{
        let id = serde_json::from_value::<CallbackDetails>(Json::Object(self.raw_details().clone())).ok().and_then(|named| named.callback_id);
        match (id, session) {{
            (Some(id), session) => {{
                let cause = session.failure(id).map(|failure| Arc::new(failure) as Arc<dyn std::error::Error + Send + Sync>);
                Error::with_failure(self, |failure| failure.cause = cause)
            }}
            _ => self,
        }}
    }}

    fn with_failure(mut self, change: impl FnOnce(&mut Failure)) -> Error {{
        change(each_error!(&mut self, error, _name => &mut error.failure));
        self
    }}
}}
'''
