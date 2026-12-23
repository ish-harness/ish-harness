"""Go emission of the classes (api.json `classes`): handle classes built eagerly by `ish.NewType(required..., opts TypeOptions)`, static classes as
package values, value classes (Agent, Tool, Subagent, Model, ...), and their methods in the short, With and Async forms.

A handle class is built by its constructor: the creator operation runs during construction (`ish.NewSandbox(ish.SandboxOptions{...})`), so
construction fails with Rust's error and the first method call runs no create. Required members are positional, the optional members are the fields of one
options value that is always passed (a handle with no members at all has a zero-argument constructor). A method takes its required members as parameters (rule 4); the With form also takes the request type
as a struct literal for the optional members and the host options (rules 14, 16, 23). Nothing here decides anything: every shape is read
from the description.
"""

from __future__ import annotations

import json
import re

from go_util import BANNER, camel_words, doc, pascal_words, redacting_format

MODULE = "github.com/ish-harness/ish-harness/sdks/go"


class ClassesMixin:
    # ---- shared pieces ----
    def classes(self) -> dict:
        return self.d["classes"]

    def public_classes(self) -> list[dict]:
        return [c for c in self.classes().values() if not c.get("internal")]

    def struct_field(self, struct: str, key: str) -> dict:
        return next(f for f in self.T[struct]["fields"] if f["key"] == key)

    def options_copy_go(self, m: dict, target: str, source: str) -> list[str]:
        """The request (or options layer) built from the options value member by member, from the description's `options.names` and its host members:
        a member the options value holds that is not an option (a positional, carried, fixed or filled member) is never taken from it."""
        request = m["request"]
        by_key = {f["key"]: f for f in self.T[request]["fields"]}
        keys = {o["name"]: o["key"] for o in m["options"]["members"]}
        names = [n for n in m["options"].get("names", []) if keys.get(n, n) in by_key]
        copies = [self.member_name(request, by_key[keys.get(n, n)]) for n in names]
        # the host members of the call (its functions, its cancellation) are fields of the options value that are not request members
        copies += [pascal_words(p["name"]) for p in m["options"]["host"]]
        if self.T[request].get("extra") == "send":
            copies.append("Extra")  # the unknown members of a caller-built request go to Rust as given
        return [f"\t{target} := types.{request}{{}}\n"] + [f"\t{target}.{f} = {source}.{f}\n" for f in copies]

    def has_key(self, struct: str | None, key: str) -> bool:
        return bool(struct) and any(f["key"] == key for f in self.T[struct]["fields"])

    def fname(self, struct: str, key: str) -> str:
        return self.go_field(self.struct_field(struct, key)["name"])

    def member_ty(self, m: dict) -> str:
        """The Go type of a class member: the class itself for an object member, else the type its request carries."""
        if m.get("host"):
            return self.host_ty(m, "types.")
        h = m.get("handle")
        if h:
            return ("[]" if h.get("list") else "") + "*" + h["class"]
        ty, _ = self.field_ty({}, m)
        return self.qualify(ty)

    def param_ty(self, p: dict) -> str:
        """The type of a positional parameter: the base type of a required member, the function type of a required function."""
        if p["kind"] == "member":
            h = p.get("handle")
            if h:
                return ("[]" if h.get("list") else "") + "*" + h["class"]
            return self.qualify(self.rty(p["type"]))
        return self.host_param_ty(p)

    def host_param_ty(self, p: dict) -> str:
        kind = p["kind"]
        if kind == "cancellation":
            return "*core.Cancellation"
        if kind == "tools":
            return "[]types.Tool"
        if kind == "subagents":
            return "[]types.Subagent"
        return self.function_ty(p["signature"], "types.")

    def result_ty(self, m: dict) -> str:
        """The Go type a method returns besides the error ('' for an acknowledgement)."""
        r = m["result"]
        kind = r["kind"]
        if kind == "ack":
            return ""
        if kind == "object":
            return "*" + r["class"]
        if kind == "bare":
            f = self.struct_field(m["response"], r["field"])
            ty, _ = self.field_ty(self.T[m["response"]], f)
            return self.qualify(ty)
        return self.qualify(self.rty(r["type"]))

    def qualify(self, ty: str) -> str:
        """The type as written outside the types package: every named type of the SDK's data is `types.<Name>`."""
        out, word = [], ""
        for ch in ty + " ":
            if ch.isalnum() or ch == "_" or ch == ".":
                word += ch
                continue
            if word:
                out.append(self.qualify_word(word))
                word = ""
            out.append(ch)
        return "".join(out).rstrip()

    def qualify_word(self, word: str) -> str:
        if word in self.T and "." not in word:
            return ("types." if self.is_public(word) else "inner.") + word
        return word

    def expr_of_result(self, m: dict) -> str:
        r = m["result"]
        if r["kind"] == "bare":
            return "response." + self.fname(m["response"], r["field"])
        return "response"

    # ---- value of a member in a request ----
    def assign(self, struct: str, key: str, expr: str, base_ty: str) -> str:
        """Statement setting request member `key` from a value of the base type `expr`."""
        f = self.struct_field(struct, key)
        ty, _ = self.field_ty(self.T[struct], f)
        value = f"core.Ptr({expr})" if ty.startswith("*") and not base_ty.startswith("*") else expr
        return f"request.{self.go_field(f['name'])} = {value}"

    # ---- the handle ----
    def handle_methods_go(self, c: dict) -> str:
        n = c["name"]
        creator = c.get("creator") or {"kind": "none"}
        kind = creator["kind"]
        recv = f"(c *{n})"
        out = []
        handle_members = [m for m in c.get("members", []) if m.get("handle") and not m.get("host")]
        if kind in ("operation", "entry"):
            out.append(f"// handleID is the handle id of this {n}: its creator ran at construction; a closed {n} answers Rust's closed-handle error.\n"
                       f"func {recv} handleID() (string, error) {{\n\treturn c.cell.ID()\n}}\n\n")
            if c.get("constructible"):
                out.append(self.creator_go(c, creator) if kind == "operation" else self.entry_creator_go(c, creator))
                out.append(self.constructor_go(c))
        elif kind == "borrowed":
            member = pascal_words(next(m["name"] for m in c["members"] if m["name"] == creator["member"]))
            out.append(f"// handleID is the handle of the {creator['member']} this {n} uses: it owns none.\n"
                       f"func {recv} handleID() (string, error) {{\n\tif c.{member} == nil {{\n\t\treturn core.Required[string](nil)\n\t}}\n"
                       f"\treturn c.{member}.{creator['handle_kind'] and self.class_of_kind(creator['handle_kind'])}Handle()\n}}\n\n")
        if c.get("handle_kind") and kind != "none":
            out.append(f"// {n}Handle is the handle id of the {n}: what an object that holds a {n} sends.\n"
                       f"func {recv} {n}Handle() (string, error) {{\n\treturn c.handleID()\n}}\n\n")
        if c.get("close"):
            out.append(f"// Close releases the handle (`handle.close`). Idempotent; later calls fail with Rust's closed-handle error (`handle_closed`).\n"
                       f"func {recv} Close() error {{\n\treturn c.cell.Close()\n}}\n\n"
                       f"// CloseAsync is the async form of Close.\nfunc {recv} CloseAsync() *Future[struct{{}}] {{\n\treturn core.Spawn(func() (struct{{}}, error) {{ return struct{{}}{{}}, c.Close() }})\n}}\n\n")
        for p in c.get("properties", []):
            out.append(self.property_go(c, p, creator))
        for p in c.get("close_properties", []):
            out.append(self.close_property_go(c, p))
        for p in c.get("shadowed_properties", []):  # named like a member (a Go struct cannot have a field and a method of one name): read as Get<Name>, Rust's answer only
            out.append(self.property_go(c, p, creator, "Get"))
        return "".join(out)

    def options_type(self, c: dict) -> str:
        """`<Type>Options`, or `<Type>OptionsInit` when that name is a schema type of the description."""
        name = c["name"] + "Options"
        return name + "Init" if name in self.T else name

    def constructor_go(self, c: dict) -> str:
        """`ish.NewType(required..., opts TypeOptions) (*Type, error)`: the members are stored, the creator runs, the handle is kept.
        The options type exists only when the class has optional members, and is then always a parameter."""
        n = c["name"]
        members = c.get("members", [])
        positional = [m for m in members if m.get("positional")]
        options = [m for m in members if not m.get("positional")]
        taken = {"c", "id", "err", "opts"}
        params, sets = [], []
        for m in positional:
            pname = camel_words(m["name"])
            pname += "Value" if pname in taken else ""
            params.append(f"{pname} {self.member_ty(m)}")
            sets.append(f"\tc.{self.member_field(c, m)} = {pname}\n")
        out = ""
        if options:
            opt = self.options_type(c)
            fields = "".join(doc(m.get("doc", ""), "\t") + f"\t{self.member_field(c, m)} {self.member_ty(m)} {self.member_tag(m)}\n" for m in options)
            out += f"// {opt} holds the optional members of New{n}.\ntype {opt} struct {{\n{fields}}}\n\n"
            out += redacting_format(opt, [self.member_field(c, m) for m in options if m.get("secret")])
            params.append(f"opts {opt}")
            sets += [f"\tc.{self.stored_field(c, m)} = opts.{self.member_field(c, m)}\n" for m in options]
        creator = c["creator"]
        op = creator.get("op") or creator.get("completion_entry", "")
        out += (f"// New{n} builds the {n}: Rust creates it now (`{op}`), so an invalid configuration fails here with Rust's error.\n"
                f"func New{n}({', '.join(params)}) (*{n}, error) {{\n\tc := &{n}{{}}\n{''.join(sets)}"
                f"\tid, err := c.create()\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n"
                f"\tc.cell = core.NewHandleCell(id, true, {json.dumps(n)})\n\treturn c, nil\n}}\n\n")
        return out

    def class_of_kind(self, handle_kind: str) -> str:
        return self.d["handle_kinds"][handle_kind]["class"]

    def creator_go(self, c: dict, creator: dict) -> str:
        n = c["name"]
        request, response = creator["request"], creator["response"]
        assigns, extras = [], []
        for m in c.get("members", []):
            if m.get("host") or not self.has_key(request, m["key"]):
                continue
            if m.get("handle"):
                extras.append(m)
            else:
                assigns.append(self.assign(request, m["key"], f"c.{pascal_words(m['name'])}", self.member_ty(m)).replace("request.", "request.", 1))
        extra_lines = "".join(self.handle_extra(m, request) for m in extras)
        alternatives = creator.get("alternatives") or []
        body = (f"\t\trequest := types.{request}{{}}\n" + "".join(f"\t\t{a}\n" for a in assigns)
                + "\t\textra := core.NewExtra()\n\t\tdefer extra.KeepAlive()\n" + extra_lines
                + f"\t\tpayload, err := extra.Opening(request)\n\t\tif err != nil {{\n\t\t\treturn \"\", err\n\t\t}}\n"
                + f"\t\traw, err := core.Call[core.Raw]({json.dumps(creator['op'])}, payload)\n"
                + self.handle_of_response(c, response, creator))
        methods = ""
        for alt in alternatives:
            method, call = self.alternative_go(c, alt)
            methods += method
            body = call + body
        return (f"// create runs `{creator['op']}` with the members of this {n} and answers the handle id.\n"
                f"func (c *{n}) create() (string, error) {{\n{body}}}\n\n" + methods)

    def alternative_go(self, c: dict, alt: dict) -> tuple[str, str]:
        """The second creator of a class (`Persistence(storage=...)`): when the member naming it is set Rust opens the object through the alternative's entry and calls the host functions until the closed notice.
        (The method opening it, the statement of the creator calling it.)"""
        n = c["name"]
        request, response = alt["request"], alt["response"]
        member = next(m for m in c["members"] if m["name"] == alt["when_member"])
        hosts = [m for m in c["members"] if m.get("host") and (m["host"].get("alternative") == alt["when_member"])]
        assigns = [self.assign(request, m["key"], f"c.{pascal_words(m['name'])}", self.member_ty(m)) for m in c["members"]
                   if not m.get("host") and not m.get("handle") and self.has_key(request, m["key"])]
        extras = "".join(self.handle_extra(m, request, "\t") for m in c["members"] if m.get("handle") and self.has_key(request, m["key"]))
        field = pascal_words(member["name"])
        route = self.function_route(member["host"]["signature"], f"c.{field}")
        close = next((m for m in hosts if m["name"] != alt["when_member"]), None)
        close_code = ""
        if close:
            cf = pascal_words(close["name"])
            close_code = f"\tif c.{cf} != nil {{\n\t\tsession.SetOnClosed(func() {{ _ = c.{cf}() }})\n\t}}\n"
        method = pascal_words(alt["completion_entry"].removeprefix("ish_ffi_").removesuffix("_completion"))
        opener = "open" + field
        body = (f"\trequest := types.{request}{{}}\n" + "".join(f"\t{a}\n" for a in assigns)
                + "\textra := core.NewExtra()\n\tdefer extra.KeepAlive()\n" + extras
                + "\tpayload, err := extra.Opening(request)\n\tif err != nil {\n\t\treturn \"\", err\n\t}\n"
                + "\tlibrary, err := core.LoadedLibrary()\n\tif err != nil {\n\t\treturn \"\", err\n\t}\n"
                + f"\tsession := core.NewSession(nil, map[string]core.Route{{}}, {route.replace(chr(10) + chr(9), chr(10))}, true, []string{{{json.dumps(alt['close_notice'])}}})\n"
                + close_code
                + f"\traw, err := core.OpenOn[core.Raw](library.{method}, payload, session)\n"
                + self.handle_of_response(None, response, alt, "\t"))
        doc_line = f"// {opener} opens the {n} through `{alt['completion_entry']}` (the {member['name']} member is set) and calls the host functions until its closed notice.\n"
        return (doc_line + f"func (c *{n}) {opener}() (string, error) {{\n{body}}}\n\n",
                f"\t\tif c.{field} != nil {{\n\t\t\treturn c.{opener}()\n\t\t}}\n")

    def handle_of_response(self, c: dict | None, response: str, creator: dict, indent: str = "\t\t") -> str:
        """The statement after a creator's call (`raw, err` is Rust's answer): the full answer kept when the class has properties, then the handle id."""
        field = creator.get("handle_response_field", "handle")
        keep = f"func() any {{\n{indent}\tc.created = new(types.{response})\n{indent}\treturn c.created\n{indent}}}" if c is not None and (c.get("properties") or c.get("shadowed_properties")) else "nil"
        return f"{indent}return core.Created(raw, err, {keep}, {json.dumps(field)})\n"

    def handle_extra(self, m: dict, request: str, indent: str = "\t\t") -> str:
        """The statement adding the handle id of an object member under its wire key."""
        h = m["handle"]
        field = f"c.{pascal_words(m['name'])}"
        add = "Objects" if h.get("list") else "Object"
        return f"{indent}core.{add}(extra, {json.dumps(m['key'])}, {field}, {self.handle_getter(h['class'], False)})\n"

    def entry_creator_go(self, c: dict, creator: dict) -> str:
        """Fleet and HttpServer: Rust opens the object through a completion entry point and keeps calling the host functions until its closed notice."""
        n = c["name"]
        request, response = creator["request"], creator["response"]
        hosts = [m for m in c["members"] if m.get("host")]
        assigns = [self.assign(request, m["key"], f"c.{pascal_words(m['name'])}", self.member_ty(m)) for m in c["members"]
                   if not m.get("host") and not m.get("handle") and self.has_key(request, m["key"])]
        extras = "".join(self.handle_extra(m, request) for m in c["members"] if m.get("handle"))
        lines = []
        parents: dict[str, list] = {}
        for m in c["members"]:
            if m.get("wire_parent") and not m.get("host") and not m.get("handle"):
                parents.setdefault(m["wire_parent"], []).append(m)
        for parent, members in parents.items():
            sets = "".join(f"\t\t\tcore.SetMember(given, {json.dumps(m['key'])}, c.{pascal_words(m['name'])})\n" for m in members)
            lines.append(f"\t\t{{\n\t\t\tgiven := map[string]any{{}}\n{sets}\t\t\tcore.SetMember(extra.Members, {json.dumps(parent)}, given)\n\t\t}}\n")
        for m in hosts:
            field = self.stored_field(c, m)
            if m["host"].get("route"):  # a named function, under its own name
                name = json.dumps(m["host"]["route"])
                route = self.function_route(m["host"]["signature"], f"c.{field}").replace("\n", "\n\t")
                lines.append(f"\t\tnames = core.NamedRoute(routes, names, {name}, c.{field} != nil, {route})\n")
                continue
            wire = creator["session"]["handlers"].get("names_field") or m["host"].get("wire") or m["key"]
            lines.append(f"\t\tnames := []string{{}}\n"
                         f"\t\tfor _, item := range c.{field} {{\n\t\t\troutes[{self.item_name()}] = core.FunctionRoute(item.Function, item.IsAsync)\n\t\t\tnames = append(names, {self.item_name()})\n\t\t}}\n"
                         f"\t\textra.Set({json.dumps(wire)}, names)\n")
        if any(m["host"].get("route") for m in hosts):
            lines.insert(0, "\t\tnames := []string{}\n")
            lines.append(f"\t\textra.Set({json.dumps(creator['session']['handlers']['names_field'])}, names)\n")
        method = pascal_words(creator["completion_entry"].removeprefix("ish_ffi_").removesuffix("_completion"))
        body = (f"\t\trequest := types.{request}{{}}\n" + "".join(f"\t\t{x}\n" for x in assigns)
                + "\t\textra := core.NewExtra()\n\t\tdefer extra.KeepAlive()\n\t\troutes := map[string]core.Route{}\n" + extras + "".join(lines)
                + "\t\tpayload, err := extra.Opening(request)\n\t\tif err != nil {\n\t\t\treturn \"\", err\n\t\t}\n"
                + "\t\tlibrary, err := core.LoadedLibrary()\n\t\tif err != nil {\n\t\t\treturn \"\", err\n\t\t}\n"
                + f"\t\tsession := core.NewSession(nil, routes, nil, true, []string{{{json.dumps(creator['close_notice'])}}})\n"
                + f"\t\traw, err := core.OpenOn[core.Raw](library.{method}, payload, session)\n"
                + self.handle_of_response(c, response, creator))
        return (f"// create opens the {n} through `{creator['completion_entry']}` and answers its handle id; Rust calls the host functions until its closed notice.\n"
                f"func (c *{n}) create() (string, error) {{\n{body}}}\n\n")

    def property_go(self, c: dict, p: dict, creator: dict, prefix: str = "") -> str:
        n = c["name"]
        response = creator["response"]
        f = self.struct_field(response, p["field"])
        ty, _ = self.field_ty(self.T[response], f)
        ty = self.qualify(ty)
        name = prefix + pascal_words(p["name"])
        return (f"// {name} is `{p['field']}` of the creator's answer, read at construction; a closed {n} answers Rust's closed-handle error.\n"
                f"func (c *{n}) {name}() ({ty}, error) {{\n\tvar zero {ty}\n\tif _, err := c.handleID(); err != nil {{\n\t\treturn zero, err\n\t}}\n"
                f"\tif c.created == nil {{ // the other creator (the storage connector) answers no such member\n\t\treturn zero, nil\n\t}}\n\treturn c.created.{self.go_field(f['name'])}, nil\n}}\n\n")

    def close_property_go(self, c: dict, p: dict) -> str:
        n, response, name = c["name"], p["response"], pascal_words(p["name"])
        f = self.struct_field(response, p["field"])
        ty = self.qualify(self.field_ty(self.T[response], f)[0])
        return (f"// {name} is `{p['field']}` of Rust's answer to Close; empty before it, and when it holds none.\n"
                f"func (c *{n}) {name}() ({ty}, error) {{\n\tvar zero {ty}\n\traw := c.cell.CloseAnswer()\n\tif raw == nil {{\n\t\treturn zero, nil\n\t}}\n"
                f"\tanswer, err := core.DecodeAs[types.{response}](raw)\n\treturn answer.{self.go_field(f['name'])}, err\n}}\n\n")

    # ---- the struct of a class ----
    def class_struct_go(self, c: dict) -> str:
        n = c["name"]
        kind = c["kind"]
        fields = []
        for m in c.get("members", []):
            tag = self.member_tag(m)
            fields.append(doc(m.get("doc", ""), "\t") + f"\t{self.stored_field(c, m)} {self.member_ty(m)}{'' if self.stored_field(c, m)[:2] == 'on' and self.stored_field(c, m) != self.member_field(c, m) else ' ' + tag}\n")
        if c["name"] in ("Tool", "Subagent") and not any(m["name"] == "is_async" for m in c.get("members", [])):
            fields.append("\t// IsAsync says the function does not hold a run thread: the same struct serves a blocking and an asynchronous function.\n\tIsAsync bool `json:\"-\"`\n")
        if any(p.get("stored_name_member") or p.get("registers") for mm in c.get("methods", []) for p in mm["params"]):
            fields.append("\tstored core.Routes\n")
        if kind == "handle":
            fields.append("\tcell *core.HandleCell\n")
            if (c.get("properties") or c.get("shadowed_properties")) and (c.get("creator") or {}).get("kind") in ("operation", "entry"):
                fields.append(f"\tcreated *types.{c['creator']['response']}\n")
        secret = [self.member_field(c, m) for m in c.get("members", []) if m.get("secret")]
        return doc(c.get("doc") or f"{n} is the {n} class.") + f"type {n} struct {{\n{''.join(fields)}}}\n\n" + redacting_format(n, secret, ["created"] if any(f.startswith("\tcreated ") for f in fields) else [])

    def member_field(self, c: dict, m: dict) -> str:
        """The exported field of a member: its name in Pascal case (the function of a tool or a subagent is `Function`, as in every SDK)."""
        return pascal_words(m["name"])

    def stored_field(self, c: dict, m: dict) -> str:
        """Where the class keeps a member: its field, or, for a function named like a method of the class (`Close`), an unexported one."""
        field = self.member_field(c, m)
        methods = self.method_names(c) | ({"Close"} if c.get("close") else set())
        return f"on{field}" if m.get("host") and field in methods else field

    def member_tag(self, m: dict) -> str:
        if m.get("host") or m.get("handle") or m.get("internal_only"):
            return '`json:"-"`'
        plain_required = m["render"] == "required" if m.get("render") else bool(m.get("required") and not m.get("nullable") and self.plain_member(m))
        return f'`json:"{m["key"]}{"" if plain_required else ",omitzero"}"`'

    # ---- methods ----
    def method_names(self, c: dict) -> set[str]:
        return {pascal_words(m["name"]) for m in c.get("methods", [])}

    def methods_go(self, c: dict) -> str:
        return "".join(self.method_go(c, m) for m in c.get("methods", []))

    def receiver(self, c: dict) -> tuple[str, str]:
        """(receiver clause, type name) of the methods of a class."""
        n = c["name"]
        if c["kind"] == "static":
            return f"(s {self.static_type(n)})", self.static_type(n)
        if c["kind"] == "value" and (c.get("creator") or {}).get("kind") != "borrowed":
            return f"(c {n})", n
        return f"(c *{n})", n

    @staticmethod
    def static_type(name: str) -> str:
        return name[:1].lower() + name[1:]

    def method_go(self, c: dict, m: dict) -> str:
        kind = m["call"]["kind"]
        if kind in ("operation", "handlers"):
            return self.operation_method_go(c, m)
        if kind == "self_request":
            return self.self_request_method_go(c, m)
        if kind in ("agent_run", "agent_stream"):
            return self.agent_call_go(m)
        if kind == "callback":
            return self.callback_method_go(c, m)
        if kind == "graph_run":
            return self.graph_run_method_go(c, m)
        raise SystemExit(f"{c['name']}.{m['name']}: call kind {kind} is not generated")

    def signature_parts(self, m: dict) -> tuple[str, str, list[str]]:
        """(parameter list, argument list, parameter names) of the positional parameters."""
        taken = {"request", "response", "options", "extra", "payload", "routes", "result", "err", "handleID", "fallback", "names", "c", "s", "allowAsync",
                 "library", "session", "object", "own", "objects", "layer", "top", "route", "item", "id", "ids", "storage"}
        names = [camel_words(p["name"]) + ("Value" if camel_words(p["name"]) in taken and p["kind"] != "function" else "") for p in m["params"]]
        types_ = [self.param_ty(p) for p in m["params"]]
        return ", ".join(f"{a} {b}" for a, b in zip(names, types_)), ", ".join(names), names

    def public_parts(self, m: dict, names: list[str]) -> tuple[str, str]:
        """The public parameters of a method: the member names as the description gives them; only the private implementation renames one that
        a local of its body would shadow."""
        public = [n.removesuffix("Value") if p["kind"] != "function" and camel_words(p["name"]) != n else n for p, n in zip(m["params"], names)]
        types_ = [self.param_ty(p) for p in m["params"]]
        return ", ".join(f"{a} {b}" for a, b in zip(public, types_)), ", ".join(public)

    def options_present(self, m: dict) -> bool:
        return bool(m["options"]["host"] or m["options"]["members"])

    def operation_method_go(self, c: dict, m: dict) -> str:
        n = c["name"]
        go = pascal_words(m["name"])
        recv, _ = self.receiver(c)
        call = m["call"]
        request, response = m["request"], m["response"]
        if m.get("graph"):
            g = m["graph"]
            m = dict(m, params=[dict(p, name=g["member"], handle={"kind": "workflow_graph", "class": g["class"], "list": False})
                                if p["kind"] == "member" and p["key"] == "graph_handle" else p for p in m["params"]])
        impl_sig, args, names = self.signature_parts(m)
        params, args = self.public_parts(m, names)
        with_options = self.options_present(m)
        result = self.result_ty(m)
        impl = camel_words(m["name"]) + "Impl"
        lines = self.options_copy_go(m, "request", "options") if with_options else [f"\trequest := types.{request}{{}}\n"] if request else []
        extra = ["\textra := core.NewExtra()\n"]
        if not c["kind"] == "static" and call.get("handle_field"):
            # the object's own handle is created first, then the handles of the object parameters, in order
            extra.append(f"\textra.ID({json.dumps(call['handle_field'])}, c.handleID)\n")
        for p, name in zip(m["params"], names):
            if p["kind"] == "member":
                if p.get("handle"):
                    extra.append(self.param_handle_go(p, name))
                else:
                    lines.append(f"\t{self.assign(request, p['key'], name, self.rty(p['type']))}\n")
        if with_options:
            for o in m["options"]["members"]:
                if o.get("handle"):
                    h = o["handle"]
                    field = self.member_name(request, next(f for f in self.T[request]["fields"] if f["key"] == o["key"]))
                    verb = "Objects" if h.get("list") else "Object"
                    extra.append(f"\tcore.{verb}(extra, {json.dumps(o['key'])}, request.{field}, core.{h['class']}.{h['class']}Handle)\n")
        fallible = len(extra) > 1
        for key, value in (call.get("fixed") or {}).items():
            extra.append(f"\textra.Set({json.dumps(key)}, {json.dumps(value)})\n")
        stored_names = False
        if m.get("stored_functions") and call["kind"] == "operation":
            # The names a call registers are the functions this object stored (the description's stored_functions).
            stored_names = True
        if fallible and any(p.get("stored_name_member") for p in m["params"] + m["options"]["host"]):
            # a function is stored only once the handles exist
            extra.append("\tif err := extra.Err(); err != nil {\n\t\treturn ZERO, err\n\t}\n")
        carried = [{"key": x["key"]} for x in m.get("carried", [])]
        functions = [(p, name) for p, name in zip(m["params"], names) if p["kind"] in ("function", "tools", "subagents")]
        host_options = m["options"]["host"]
        routes, registered = self.routes_go(m, functions, host_options)
        cancellation = self.cancellation_expr(m, with_options)
        body = "".join(lines) + "".join(extra) + routes
        # the receiver and the objects given stay reachable for the whole native call
        body = body.replace("\textra := core.NewExtra()\n", "\textra := core.NewExtra()\n\tdefer extra.KeepAlive()\n", 1)
        body += self.payload_go(c, carried, request, registered, m)
        later = re.search(r"\textra\.(Set|SetWhen)\((?:(.+?), )?(\"registered_handlers\"), names\)\n", body)
        if later and request is not None:
            # Rust is told the names after it layered the request (the same in every SDK)
            body = body.replace(later.group(0), "", 1)
            when = "true" if later.group(1) == "Set" else later.group(2)
            body += (f'\tpayload, err = core.RegisteredWhen({when}, payload, "registered_handlers", names)\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n')
        if stored_names and request is not None:
            # Rust is told the names after it layered the request (the same in every SDK)
            body += ("\tpayload, err = core.Registered(payload, \"registered_handlers\", c.stored.Names())\n\tif err != nil {\n\t\treturn ZERO, err\n\t}\n")
        call_expr = self.call_expr(m, cancellation, registered)
        sig_ret = f"(result {result}, err error)" if result else "(err error)"
        body += self.finish_go(m, call_expr, response, result)
        body = body.replace("return ZERO, err", "return result, err") if result else body.replace("return ZERO, err", "return err")
        impl_params = ", ".join(x for x in (impl_sig, f"options types.{request}" if with_options else "", "allowAsync bool") if x)
        out = [f"func {recv} {impl}({impl_params}) {sig_ret} {{\n{body}}}\n\n"]
        fut = result or "struct{}"
        spawn_ret = f"{result}, error" if result else "struct{}, error"
        no_opts = f"types.{request}{{}}" if with_options else ""
        pass_args = lambda opt, asy: ", ".join(x for x in (args, opt, asy) if x)  # noqa: E731
        docs = doc(m.get("doc") or f"{go} runs `{call.get('op') or call.get('entry')}`.")
        recv_call = "s" if c["kind"] == "static" else "c"
        blocking = f"{recv_call}.{impl}({pass_args(no_opts, 'false')})"
        out.append(docs + f"func {recv} {go}({params}) {sig_ret} {{\n\treturn {blocking}\n}}\n\n")
        out.append(f"// {go}Async is the async form of {go}.\nfunc {recv} {go}Async({params}) *Future[{fut}] {{\n"
                   + self.spawn_body(recv_call, impl, pass_args(no_opts, "true"), result))
        if with_options and m.get("short_form", True):
            wparams = ", ".join(x for x in (params, f"options types.{request}") if x)
            out.append(docs + f"func {recv} {go}With({wparams}) {sig_ret} {{\n\treturn {recv_call}.{impl}({pass_args('options', 'false')})\n}}\n\n")
            out.append(f"// {go}WithAsync is the async form of {go}With.\nfunc {recv} {go}WithAsync({wparams}) *Future[{fut}] {{\n"
                       + self.spawn_body(recv_call, impl, pass_args("options", "true"), result))
        return "".join(out)

    @staticmethod
    def spawn_body(recv: str, impl: str, args: str, result: str) -> str:
        if result:
            return f"\treturn core.Spawn(func() ({result}, error) {{ return {recv}.{impl}({args}) }})\n}}\n\n"
        return f"\treturn core.Spawn(func() (struct{{}}, error) {{ return struct{{}}{{}}, {recv}.{impl}({args}) }})\n}}\n\n"

    def param_handle_go(self, p: dict, name: str) -> str:
        h = p["handle"]
        add = "Handles" if h.get("list") else "Handle"
        return f"\tcore.{add}(extra, {json.dumps(p['key'])}, {name}, {self.handle_getter(h['class'], False)})\n"

    def cancellation_expr(self, m: dict, with_options: bool) -> str:
        names = [p["name"] for p in m["options"]["host"]]
        if "cancellation" in names and with_options:
            return "request.Cancellation"
        return "nil"

    def entry_info(self, m: dict) -> dict:
        """The completion entry a callback or graph_run call runs: its dispatch rule (`entries[...].dispatch`)."""
        entry = m["call"]["entry"].removeprefix("ish_ffi_")
        return self.d["entries"][entry].get("dispatch") or {}

    def item_name(self) -> str:
        """The name of a tool or subagent: a value, or the pointer's value when the description renders it optional."""
        f = next(m for m in self.public_classes() if m["name"] == "Tool")["members"]
        member = next(m for m in f if m["name"] == "name")
        return "core.Deref(item.Name)" if not self.plain_member(member) else "item.Name"

    def routes_go(self, m: dict, functions: list, host_options: list) -> tuple[str, bool]:
        """Statements building the table of host functions of a call; whether the call registers any."""
        kind = m["call"]["kind"]
        graph = m.get("graph")
        if not functions and not any(p["kind"] == "function" for p in host_options) and not (kind == "graph_run" or graph):
            return "", False
        lines = [f"\troutes := {'graph.stored.Map()' if kind == 'graph_run' else 'map[string]core.Route{}'}\n"]
        if kind in ("callback", "graph_run"):
            lines.append("\tvar fallback core.Route\n")
        else:
            lines.append("\tnames := []string{} // the registered names, in the order the caller gave the functions\n")
        dispatch = self.entry_info(m) if kind in ("callback", "graph_run") else {}
        for p, name in functions:
            lines.append(self.route_entry_go(m, p, name, False))
        offered = []
        for p in host_options:
            if p["kind"] == "function":
                expr = f"request.{pascal_words(p['name'])}"
                entry = self.route_entry_go(m, p, expr, True)
                (offered if entry.startswith("\x00") else lines).append(entry.lstrip("\x00"))
        field = dispatch.get("registered_field")
        if kind in ("callback", "graph_run") and field:
            if kind == "graph_run":
                lines.append("\tnames := graph.stored.Names()\n")
            else:
                by = self.fname(m["request"], dispatch["by"])
                ptr = not self.plain_member(self.struct_field(m["request"], dispatch["by"]))
                lines.append(f"\tnames := []string{{{'core.Deref(request.' + by + ')' if ptr else 'request.' + by}}}\n")
            lines.append(self.offer_go(offered))
            omitted = next((p for p in m["options"]["host"] if p.get("register_omitted_when_given")), None)
            if omitted:
                # the description: with this function given, the registered names are omitted (it serves every step the stored ones do not)
                lines.append(f"\textra.SetWhen(request.{pascal_words(omitted['name'])} == nil, {json.dumps(field)}, names)\n")
            else:
                lines.append(f"\textra.Set({json.dumps(field)}, names)\n")
        if not (kind in ("callback", "graph_run") and field):
            lines.append(self.offer_go(offered, kind in ("callback", "graph_run")))
        text = "".join(lines)
        reg = next((p.get("register_field") for p in m["params"] + m["options"]["host"] if p.get("register_field")), "")
        if kind not in ("callback", "graph_run") and not reg:
            # a call whose request has no member listing the registered names does not keep them either
            text = "".join(ln for ln in text.splitlines(True) if "names := []string{}" not in ln and "names = append(names" not in ln)
            text = text.replace("names = core.Offer(routes, names,", "_ = core.Offer(routes, nil,")
        return text, True

    @staticmethod
    def offer_go(offered: list, bare: bool = False) -> str:
        """The host functions the caller may give, as one table: a name, whether it was given, whether it is listed as registered, its route."""
        if not offered:
            return ""
        target = "_ = core.Offer(routes, nil," if bare else "names = core.Offer(routes, names,"
        return f"\t{target} []core.Offered{{\n" + "".join(offered) + "\t})\n"

    def route_entry_go(self, m: dict, p: dict, expr: str, optional: bool) -> str:
        kind = p["kind"]
        if kind == "tools" and p.get("registers"):
            # Rust keeps the server's catalog: each tool is registered first and served under the handler name Rust answers (the object keeps the handler of the registration Rust says was added).
            reg = p["registers"]
            return (f"\tif err := core.RegisterEntries(c.handleID, {json.dumps(reg['op'])}, {json.dumps(reg['kind'])}, {expr}, &c.stored, routes, &names, func(item types.Tool) core.Route {{\n"
                    "\t\treturn core.FunctionRoute(item.Function, item.IsAsync)\n\t}); err != nil {\n\t\treturn ZERO, err\n\t}\n")
        if kind in ("tools", "subagents"):
            note = "" if m["call"]["kind"] in ("callback", "graph_run") else f"\t\tnames = append(names, {self.item_name()})\n"
            out = f"\tfor _, item := range {expr} {{\n\t\troutes[{self.item_name()}] = core.FunctionRoute(item.Function, item.IsAsync)\n{note}\t}}\n"
            if p.get("request_member"):
                out += f"\textra.Set({json.dumps(p['request_member'])}, {expr})\n"
            return out
        route = self.function_route(p["signature"], expr)
        call_kind = m["call"]["kind"]
        if call_kind in ("callback", "graph_run") and not p.get("reserved") and not p.get("handler"):
            target = "fallback"
        else:
            target = f"routes[{json.dumps(p.get('handler') or p.get('reserved') or p['name'])}]"
            note_name = json.dumps(p.get('handler') or p.get('reserved') or p['name'])
        if p.get("stored_name_member"):
            # Rust names the handler (its answer's `handler`): the function is stored under that name once the call answered, nothing is decided here
            self.stored_after = f"\tc.stored.Add(response.{self.fname(m['response'], p['stored_under_response_member'])}, route)\n"
            return f"\troute := {route}\n"
        note = "" if target == "fallback" or call_kind in ("callback", "graph_run") else f"\t\tnames = append(names, {note_name})\n"
        if optional:
            if target == "fallback":
                return f"\tfallback = core.RouteOr({expr} != nil, {route}, fallback)\n"
            listed = "true" if note or (call_kind == "callback" and p.get("reserved")) else "false"
            return f"\x00\t\t{{Name: {note_name}, Given: {expr} != nil, Listed: {listed}, Route: {route}}},\n"
        return f"\t{target} = {route}\n" + note.replace("\t\t", "\t", 1)

    def payload_go(self, c: dict, carried: list, request: str | None, registered: bool, m: dict) -> str:
        if request is None:
            return "\tif err := extra.Err(); err != nil {\n\t\treturn ZERO, err\n\t}\n\tvar payload any\n"
        reg = ""
        if registered and m["call"].get("kind") == "operation":
            reg = ""
        if carried:
            keys = ", ".join(json.dumps(x["key"]) for x in carried)
            return f"\tpayload, err := extra.Carried(c.carried(), request, {keys})\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n"
        return "\tpayload, err := extra.Payload(request)\n\tif err != nil {\n\t\treturn ZERO, err\n\t}\n"

    def call_expr(self, m: dict, cancellation: str, registered: bool) -> str:
        call = m["call"]
        op = call.get("op")
        response = m["response"]
        rs = f"types.{response}" if response else "any"
        if m["result"]["kind"] == "object":
            rs = "core.Raw"  # the handle member is the SDK's: the type does not carry it
        if call["kind"] in ("callback", "graph_run"):
            return f"core.RunEntryAs[{rs}]({cancellation}, {json.dumps(call.get('completion_entry') or call['entry'] + '_completion')}, payload, fallback, routes, allowAsync, 0)"
        if registered:
            reg = next((p.get("register_field") for p in m["params"] + m["options"]["host"] if p.get("register_field")), "")
            if not reg:
                return f"core.CallRouted[{rs}]({cancellation}, {json.dumps(op)}, payload, routes, allowAsync)"
            return f"core.CallHandlers[{rs}]({cancellation}, {json.dumps(op)}, {json.dumps(reg)}, payload, routes, names, allowAsync)"
        if m.get("cancellable") or cancellation != "nil":
            return f"core.CallCancellable[{rs}]({cancellation}, {json.dumps(op)}, payload, allowAsync)"
        return f"core.Call[{rs}]({json.dumps(op)}, payload)"

    def finish_go(self, m: dict, call_expr: str, response: str | None, result: str) -> str:
        r = m["result"]
        if r["kind"] == "ack":
            return f"\t_, err = {call_expr}\n\treturn err\n"
        if r["kind"] == "object":
            hf = r.get("handle_field")
            target = self.classes()[r["class"]]
            keep = ""
            into = "nil"
            if target.get("properties") or target.get("shadowed_properties"):
                # the class reads its properties from the creator's answer: an answer of the same shape (a second factory) is kept the same way
                into = "&object.created"
            if target["kind"] == "stream":
                return (f"\tanswer, err := {call_expr}\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n"
                        f"\tid, err := core.HandleField(answer, {json.dumps(hf)})\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n"
                        f"\treturn new{r['class']}(core.NewSubjectCell(id, true, nil, \"stream\")), nil\n")
            return (f"\tanswer, err := {call_expr}\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n"
                    f"\tobject := &{r['class']}{{}}\n"
                    f"\tid, err := core.Opened{'[struct{}]' if into == 'nil' else ''}(answer, {json.dumps(hf)}, {into})\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n"
                    f"\tobject.cell = core.NewHandleCell(id, true, {json.dumps(r['class'])})\n\treturn object, nil\n")
        after, self.stored_after = getattr(self, "stored_after", ""), ""
        return f"\tresponse, err := {call_expr}\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n{after}\treturn {self.expr_of_result(m)}, nil\n"

    def value_class_names(self) -> set[str]:
        return {c["name"] for c in self.public_classes() if self.is_emitted_value(c)}

    def is_emitted_value(self, c: dict) -> bool:
        """Value classes emitted into classes.go: Agent has its own file, Tool and Subagent live in types, the async variants are the same structs."""
        return c["kind"] == "value" and c["name"] not in ("Agent", "Tool", "Subagent", "AsyncTool", "AsyncSubagent")

    def carried_go(self, c: dict) -> str:
        if not any(m.get("carried") for m in c.get("methods", []) + c.get("internal_methods", [])):
            return ""
        recv, _ = self.receiver(c)
        return f"// carried is the class itself: its carried members go into every request that has their keys.\nfunc {recv} carried() any {{\n\treturn c\n}}\n\n"

    def self_request_method_go(self, c: dict, m: dict) -> str:
        """A method whose request is the class's own members (Model.generate, Agent.validate): they are laid under the options and the call's members."""
        n = c["name"]
        go = pascal_words(m["name"])
        recv, _ = self.receiver(c)
        call = m["call"]
        request, response = m["request"], m["response"]
        impl_sig, args, names = self.signature_parts(m)
        params, args = self.public_parts(m, names)
        with_options = self.options_present(m) and request is not None
        result = self.result_ty(m)
        impl = camel_words(m["name"]) + "Impl"
        top = [f"\ttop[{json.dumps(p['key'])}] = {name}\n" for p, name in zip(m["params"], names) if p["kind"] == "member"]
        parent = next((o["wire_parent"] for o in m["options"]["members"] if o.get("wire_parent")), None) if with_options else None
        own_members = bool(call.get("members_key")) and request is not None and self.has_key(request, call["members_key"])
        zero_ret = "return result, err" if result else "return err"
        if with_options and not parent and own_members:
            # the request also holds the class's own members (under members_key): only the options are taken from the caller's
            layer = self.options_copy_go(m, "request", "options")
        else:
            layer = self.options_copy_go(m, "layer", "options") if with_options and not parent else []
        if call.get("prompt_key"):
            top = [t.replace(json.dumps("prompt"), json.dumps(call["prompt_key"])) for t in top]
        cancel = self.cancellation_expr(m, with_options).replace("request.", "options.")
        opts_type = f"types.{request}" if request else None
        if parent:
            # the named options are the members of the request's nested options struct: they are laid under that key, and only when one is set
            nested = self.struct_field(request, parent)["type"]["name"]
            opts_type = f"types.{nested}"
            layer = [f"\trequest := core.Nested({json.dumps(parent)}, options)\n"]
        sig_ret = f"(result {result}, err error)" if result else "(err error)"
        zero = "return result, err" if result else "return err"
        build = None
        if call["op"] == "agent.options.validate":
            # one layer, the agent's own members as Rust answers them (`agent.request.layer`), as in every SDK
            build = f"core.AlonePayload(c, c.objects, {json.dumps(call['members_key'])}, nil, top)"
        elif own_members:
            # the composed agent and the handle of its functions under their request members (`openHost`); the parameters and options stand beside them
            build = None
            if parent:
                beside = [f"\tcore.SetMember(top, {json.dumps(parent)}, options)\n"]
                layer = []
            else:
                beside = [f"\tcore.SetMember(top, {json.dumps(o['key'])}, request.{self.fname(request, o['key'])})\n" for o in m["options"]["members"]] if with_options else []
            closing = "core.CloseAfterMaking(host, &result, &err)" if result and m["result"]["kind"] != "whole" else "core.CloseAfter(host, &err)"
            body = ("".join(layer) + f"\ttop, host, err := c.openHost()\n\tif err != nil {{\n\t\t{zero}\n\t}}\n\tdefer {closing}\n"
                    + "".join(top + beside) + "\tpayload := any(top)\n")
        else:
            build = f"core.SelfPayload(c, c.objects, {'layer' if with_options else 'nil'}, top)"
        if build is not None:
            body = ("".join(layer) + "\ttop := map[string]any{}\n" + "".join(top) + f"\tpayload, err := {build}\n\tif err != nil {{\n\t\t{zero}\n\t}}\n")
        rs = "core.Raw" if m["result"]["kind"] == "object" else f"types.{response}"  # the handle member is the SDK's: the type does not carry it
        call_expr = (f"core.CallCancellable[{rs}]({cancel}, {json.dumps(call['op'])}, payload, allowAsync)" if m.get("cancellable") else
                     f"core.Call[{rs}]({json.dumps(call['op'])}, payload)")
        keep = "c, options" if with_options else "c"
        body = f"\tdefer core.KeepAlive({keep})\n" + body  # the value and what it holds stay reachable for the whole native call
        body += self.finish_go(m, call_expr, response, result).replace("return ZERO, err", "return result, err")
        impl_params = ", ".join(x for x in (impl_sig, f"options {opts_type}" if with_options else "", "allowAsync bool") if x)
        out = [f"func {recv} {impl}({impl_params}) {sig_ret} {{\n{body}}}\n\n"]
        out.append(self.forms_go(c, m, recv, go, impl, params, args, result, sig_ret, with_options, opts_type))
        return "".join(out)

    def forms_go(self, c, m, recv, go, impl, params, args, result, sig_ret, with_options, opts_type) -> str:
        fut = result or "struct{}"
        no_opts = f"{opts_type}{{}}" if with_options else ""
        pass_args = lambda opt, asy: ", ".join(x for x in (args, opt, asy) if x)  # noqa: E731
        docs = doc(m.get("doc") or f"{go} runs `{m['call'].get('op') or m['call'].get('entry')}`.")
        r = "c"
        out = [docs + f"func {recv} {go}({params}) {sig_ret} {{\n\treturn {r}.{impl}({pass_args(no_opts, 'false')})\n}}\n\n",
               f"// {go}Async is the async form of {go}.\nfunc {recv} {go}Async({params}) *Future[{fut}] {{\n" + self.spawn_body(r, impl, pass_args(no_opts, "true"), result)]
        if with_options and m.get("short_form", True):
            wparams = ", ".join(x for x in (params, f"options {opts_type}") if x)
            out.append(docs + f"func {recv} {go}With({wparams}) {sig_ret} {{\n\treturn {r}.{impl}({pass_args('options', 'false')})\n}}\n\n")
            out.append(f"// {go}WithAsync is the async form of {go}With.\nfunc {recv} {go}WithAsync({wparams}) *Future[{fut}] {{\n" + self.spawn_body(r, impl, pass_args("options", "true"), result))
        return "".join(out)

    def callback_method_go(self, c: dict, m: dict) -> str:
        return self.operation_method_go(c, m)

    def graph_run_method_go(self, c: dict, m: dict) -> str:
        return self.operation_method_go(c, m)

    # ---- files ----
    def class_go(self, c: dict) -> str:
        kind = c["kind"]
        n = c["name"]
        if kind == "static":
            t = self.static_type(n)
            head = (doc(c.get("doc") or f"{n} holds no state: its methods are called on the package value ish.{n}.")
                    + f"type {t} struct{{}}\n\n// {n} is the package value whose methods are the static methods of the class.\nvar {n} {t}\n\n")
            return head + self.methods_go(c)
        out = [self.class_struct_go(c)]
        if kind == "handle" or (c.get("creator") or {}).get("kind") == "borrowed":
            out.append(self.handle_methods_go(c))
        if kind == "value" and any(mm["call"]["kind"] == "self_request" for mm in c.get("methods", [])):
            out.append(self.ids_func_go("objects", n, c["members"]))
        out.append(self.carried_go(c))
        if kind == "value" and c.get("close") and not c.get("handle_kind"):
            out.append(f"// Close ends the use of the {n}: it holds nothing to release, so it does nothing (the same call as on every class that has a handle). Idempotent.\n"
                       f"func (c {n}) Close() error {{\n\treturn nil\n}}\n\n"
                       f"// CloseAsync is the async form of Close.\nfunc (c {n}) CloseAsync() *Future[struct{{}}] {{\n\treturn core.Spawn(func() (struct{{}}, error) {{ return struct{{}}{{}}, c.Close() }})\n}}\n\n")
        out.append(self.methods_go(c))
        text = "".join(out)
        return text

    def classes_go(self) -> str:
        head = BANNER + f'''
package ish

import (
	"iter"
	"reflect"

	"{MODULE}/internal/core"
	"{MODULE}/ish/types"
)

var _ iter.Seq[int]
var _ = reflect.ValueOf
var _ = core.Ptr[int]

'''
        return head + "".join(self.class_go(c) for c in self.public_classes() if c["kind"] in ("handle", "static") or c["name"] in self.value_class_names())
