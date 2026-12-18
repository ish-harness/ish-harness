"""Go emission of the classes (api.json `classes`): handle classes built as values with a lazy handle, static classes as package values,
value classes (Agent, Tool, Subagent, Model, ...), and their methods in the short, With and Async forms.

A class is a struct whose exported members are its creator request's members: `&ish.Sandbox{RootDir: "./work"}` (rule 19). Rust creates the
handle on the first call that needs it. A method takes its required members as parameters (rule 4); the With form also takes the request type
as a struct literal for the optional members and the host options (rules 14, 16, 23). Nothing here decides anything: every shape is read
from the description.
"""

from __future__ import annotations

import json

from go_util import BANNER, camel_words, doc, pascal_words

MODULE = "github.com/ish-harness/ish-harness/sdks/go"


class ClassesMixin:
    # ---- shared pieces ----
    def classes(self) -> dict:
        return self.d["classes"]

    def public_classes(self) -> list[dict]:
        return [c for c in self.classes().values() if not c.get("internal")]

    def struct_field(self, struct: str, key: str) -> dict:
        return next(f for f in self.T[struct]["fields"] if f["key"] == key)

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
        if kind == "operation":
            out.append(self.creator_go(c, creator))
        elif kind == "borrowed":
            member = pascal_words(next(m["name"] for m in c["members"] if m["name"] == creator["member"]))
            out.append(f"// handleID is the handle of the {creator['member']} this {n} uses: it owns none.\n"
                       f"func {recv} handleID() (string, error) {{\n\tif c.{member} == nil {{\n\t\treturn core.Required[string](nil)\n\t}}\n"
                       f"\treturn c.{member}.{creator['handle_kind'] and self.class_of_kind(creator['handle_kind'])}Handle()\n}}\n\n")
        elif kind == "entry":
            out.append(self.entry_creator_go(c, creator))
        if c.get("handle_kind") and kind != "none":
            out.append(f"// {n}Handle is the handle id of the {n}, created first when it has none: what an object that holds a {n} sends.\n"
                       f"func {recv} {n}Handle() (string, error) {{\n\treturn c.handleID()\n}}\n\n")
        if c.get("close"):
            out.append(f"// Close releases the handle (`handle.close`) when this {n} created one. Idempotent; later calls fail with Rust's closed-handle error.\n"
                       f"func {recv} Close() error {{\n\treturn c.lazy.Close()\n}}\n\n"
                       f"// CloseAsync is the async form of Close.\nfunc {recv} CloseAsync() *Future[struct{{}}] {{\n\treturn core.Spawn(func() (struct{{}}, error) {{ return struct{{}}{{}}, c.Close() }})\n}}\n\n")
        members = {pascal_words(m["name"]) for m in c.get("members", [])}
        for p in c.get("properties", []):
            if pascal_words(p["name"]) in members:
                self.skipped.append(f"{n}.{p['name']}: a property named like a member (a Go struct cannot have a field and a method of one name)")
                continue
            out.append(self.property_go(c, p, creator))
        return "".join(out)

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
                + "\t\textra := map[string]any{}\n" + extra_lines
                + f"\t\tpayload, err := core.WithMembers(request, extra)\n\t\tif err != nil {{\n\t\t\treturn \"\", err\n\t\t}}\n"
                + f"\t\traw, err := core.Call[core.Raw]({json.dumps(creator['op'])}, payload)\n\t\tif err != nil {{\n\t\t\treturn \"\", err\n\t\t}}\n"
                + (f"\t\tc.created = new(types.{response})\n\t\tif err := core.DecodeInto(raw, c.created); err != nil {{\n\t\t\treturn \"\", err\n\t\t}}\n" if c.get("properties") else "")
                + self.handle_of_response(response, creator))
        for alt in alternatives:
            body = self.alternative_go(c, alt) + body
        return (f"// handleID is the handle of this {n}: Rust creates it (`{creator['op']}`) from the members on the first call that needs it.\n"
                f"func (c *{n}) handleID() (string, error) {{\n\treturn c.lazy.ID({json.dumps(n)}, true, func() (string, error) {{\n{body}\t}})\n}}\n\n")

    def alternative_go(self, c: dict, alt: dict) -> str:
        """The second creator of a class (`Persistence(storage=...)`): when the member naming it is set Rust opens the object through the alternative's entry and calls the host functions until the closed notice."""
        request, response = alt["request"], alt["response"]
        member = next(m for m in c["members"] if m["name"] == alt["when_member"])
        hosts = [m for m in c["members"] if m.get("host") and (m["host"].get("alternative") == alt["when_member"])]
        assigns = [self.assign(request, m["key"], f"c.{pascal_words(m['name'])}", self.member_ty(m)) for m in c["members"]
                   if not m.get("host") and not m.get("handle") and self.has_key(request, m["key"])]
        extras = "".join(self.handle_extra(m, request) for m in c["members"] if m.get("handle") and self.has_key(request, m["key"]))
        field = pascal_words(member["name"])
        route = self.function_route(member["host"]["signature"], f"c.{field}")
        close = next((m for m in hosts if m["name"] != alt["when_member"]), None)
        close_code = ""
        if close:
            cf = pascal_words(close["name"])
            close_code = f"\t\t\tif c.{cf} != nil {{\n\t\t\t\tsession.SetOnClosed(func() {{ _ = c.{cf}() }})\n\t\t\t}}\n"
        method = pascal_words(alt["completion_entry"].removeprefix("ish_ffi_").removesuffix("_completion"))
        return (f"\t\tif c.{field} != nil {{\n\t\t\trequest := types.{request}{{}}\n" + "".join(f"\t\t\t{a}\n" for a in assigns)
                + "\t\t\textra := map[string]any{}\n" + extras.replace("\n\t\t", "\n\t\t\t").replace("\t\tif", "\t\t\tif", 1)
                + "\t\t\tpayload, err := core.WithMembers(request, extra)\n\t\t\tif err != nil {\n\t\t\t\treturn \"\", err\n\t\t\t}\n"
                + "\t\t\tlibrary, err := core.LoadedLibrary()\n\t\t\tif err != nil {\n\t\t\t\treturn \"\", err\n\t\t\t}\n"
                + f"\t\t\tsession := core.NewSession(nil, map[string]core.Route{{}}, {route}, true, []string{{{json.dumps(alt['close_notice'])}}})\n"
                + close_code
                + f"\t\t\traw, err := core.OpenOn[core.Raw](library.{method}, payload, session)\n\t\t\tif err != nil {{\n\t\t\t\treturn \"\", err\n\t\t\t}}\n"
                + "\t\t\t" + self.handle_of_response(response, alt, "").strip() + "\n\t\t}\n")

    def handle_of_response(self, response: str, creator: dict, indent: str = "\t\t") -> str:
        """The statements after a creator's call (`raw` is Rust's answer): the full answer kept when the class has properties, then the handle id."""
        field = creator.get("handle_response_field", "handle")
        return f"{indent}return core.HandleField(raw, {json.dumps(field)})\n"

    def handle_extra(self, m: dict, request: str) -> str:
        """Statements adding the handle id of an object member under its wire key."""
        h = m["handle"]
        field = f"c.{pascal_words(m['name'])}"
        if h.get("list"):
            return (f"\t\tif core.Set({field}) {{\n\t\t\tids := make([]string, 0, len({field}))\n\t\t\tfor _, item := range {field} {{\n"
                    f"\t\t\t\tid, err := item.{h['class']}Handle()\n\t\t\t\tif err != nil {{\n\t\t\t\t\treturn \"\", err\n\t\t\t\t}}\n\t\t\t\tids = append(ids, id)\n\t\t\t}}\n"
                    f"\t\t\textra[{json.dumps(m['key'])}] = ids\n\t\t}}\n")
        return (f"\t\tif {field} != nil {{\n\t\t\tid, err := {field}.{h['class']}Handle()\n\t\t\tif err != nil {{\n\t\t\t\treturn \"\", err\n\t\t\t}}\n"
                f"\t\t\textra[{json.dumps(m['key'])}] = id\n\t\t}}\n")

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
            sets = "".join(f"\t\t\tif !reflect.ValueOf(c.{pascal_words(m['name'])}).IsZero() {{\n\t\t\t\tgiven[{json.dumps(m['key'])}] = c.{pascal_words(m['name'])}\n\t\t\t}}\n" for m in members)
            lines.append(f"\t\t{{\n\t\t\tgiven := map[string]any{{}}\n{sets}\t\t\tif core.Set(given) {{\n\t\t\t\textra[{json.dumps(parent)}] = given\n\t\t\t}}\n\t\t}}\n")
        for m in hosts:
            field = pascal_words(m["name"])
            wire = creator["session"]["handlers"].get("names_field") or m["host"].get("wire") or m["key"]
            lines.append(f"\t\tnames := []string{{}}\n"
                         f"\t\tfor _, item := range c.{field} {{\n\t\t\troutes[{self.item_name()}] = core.FunctionRoute(item.Run, item.IsAsync)\n\t\t\tnames = append(names, {self.item_name()})\n\t\t}}\n"
                         f"\t\textra[{json.dumps(wire)}] = names\n")
        method = pascal_words(creator["completion_entry"].removeprefix("ish_ffi_").removesuffix("_completion"))
        body = (f"\t\trequest := types.{request}{{}}\n" + "".join(f"\t\t{x}\n" for x in assigns)
                + "\t\textra := map[string]any{}\n\t\troutes := map[string]core.Route{}\n" + extras + "".join(lines)
                + "\t\tpayload, err := core.WithMembers(request, extra)\n\t\tif err != nil {\n\t\t\treturn \"\", err\n\t\t}\n"
                + "\t\tlibrary, err := core.LoadedLibrary()\n\t\tif err != nil {\n\t\t\treturn \"\", err\n\t\t}\n"
                + f"\t\tsession := core.NewSession(nil, routes, nil, true, []string{{{json.dumps(creator['close_notice'])}}})\n"
                + f"\t\traw, err := core.OpenOn[core.Raw](library.{method}, payload, session)\n\t\tif err != nil {{\n\t\t\treturn \"\", err\n\t\t}}\n"
                + (f"\t\tc.created = new(types.{response})\n\t\tif err := core.DecodeInto(raw, c.created); err != nil {{\n\t\t\treturn \"\", err\n\t\t}}\n" if c.get("properties") else "")
                + self.handle_of_response(response, creator))
        return (f"// handleID is the handle of this {n}: Rust opens it (`{creator['completion_entry']}`) on the first call that needs it and calls the host functions until its closed notice.\n"
                f"func (c *{n}) handleID() (string, error) {{\n\treturn c.lazy.ID({json.dumps(n)}, true, func() (string, error) {{\n{body}\t}})\n}}\n\n")

    def property_go(self, c: dict, p: dict, creator: dict) -> str:
        n = c["name"]
        response = creator["response"]
        f = self.struct_field(response, p["field"])
        ty, _ = self.field_ty(self.T[response], f)
        ty = self.qualify(ty)
        name = pascal_words(p["name"])
        return (f"// {name} is `{p['field']}` of the creator's answer; it creates the handle first when there is none.\n"
                f"func (c *{n}) {name}() ({ty}, error) {{\n\tvar zero {ty}\n\tif _, err := c.handleID(); err != nil {{\n\t\treturn zero, err\n\t}}\n"
                f"\tif c.created == nil {{ // the other creator (the storage connector) answers no such member\n\t\treturn zero, nil\n\t}}\n\treturn c.created.{self.go_field(f['name'])}, nil\n}}\n\n")

    # ---- the struct of a class ----
    def class_struct_go(self, c: dict) -> str:
        n = c["name"]
        kind = c["kind"]
        fields = []
        for m in c.get("members", []):
            tag = self.member_tag(m)
            fields.append(doc(m.get("doc", ""), "\t") + f"\t{self.member_field(c, m)} {self.member_ty(m)} {tag}\n")
        if c["name"] in ("Tool", "Subagent") and not any(m["name"] == "is_async" for m in c.get("members", [])):
            fields.append("\t// IsAsync says the function does not hold a run thread: the same struct serves a blocking and an asynchronous function.\n\tIsAsync bool `json:\"-\"`\n")
        if any(p.get("stored_name_member") for mm in c.get("methods", []) for p in mm["params"]):
            fields.append("\tstored core.Routes\n")
        if kind == "handle":
            fields.append("\tlazy core.Lazy\n")
            if c.get("properties") and (c.get("creator") or {}).get("kind") == "operation":
                fields.append(f"\tcreated *types.{c['creator']['response']}\n")
        return doc(c.get("doc") or f"{n} is the {n} class.") + f"type {n} struct {{\n{''.join(fields)}}}\n\n"

    def member_field(self, c: dict, m: dict) -> str:
        """The exported field of a member: the function of a tool or a subagent is `Run` (the design's name), every other member its name in Pascal case."""
        if c["name"] in ("Tool", "Subagent") and m.get("host") and m["host"].get("kind") == "function":
            return "Run"
        return pascal_words(m["name"])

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
        params, args, names = self.signature_parts(m)
        with_options = self.options_present(m)
        result = self.result_ty(m)
        impl = camel_words(m["name"]) + "Impl"
        lines = ["\trequest := options\n"] if with_options else [f"\trequest := types.{request}{{}}\n"] if request else []
        extra = ["\textra := map[string]any{}\n"]
        for p, name in zip(m["params"], names):
            if p["kind"] == "member":
                if p.get("handle"):
                    extra.append(self.param_handle_go(p, name))
                else:
                    lines.append(f"\t{self.assign(request, p['key'], name, self.rty(p['type']))}\n")
        if not c["kind"] == "static" and call.get("handle_field"):
            lines.append(self.handle_step(c, call["handle_field"]))
            extra.append(f"\textra[{json.dumps(call['handle_field'])}] = handleID\n")
        for key, value in (call.get("fixed") or {}).items():
            extra.append(f"\textra[{json.dumps(key)}] = {json.dumps(value)}\n")
        if m.get("stored_functions") and call["kind"] == "operation":
            # The names a call registers are the functions this object stored (the description's stored_functions).
            extra.append('\textra["registered_handlers"] = c.stored.Names()\n')
        carried = [mm for mm in c.get("members", []) if mm.get("carried") and self.has_key(request, mm["key"])]
        functions = [(p, name) for p, name in zip(m["params"], names) if p["kind"] in ("function", "tools", "subagents")]
        host_options = m["options"]["host"]
        routes, registered = self.routes_go(m, functions, host_options)
        cancellation = self.cancellation_expr(m, with_options)
        body = "".join(lines) + "".join(extra) + routes
        body += self.payload_go(c, carried, request, registered, m)
        call_expr = self.call_expr(m, cancellation, registered)
        sig_ret = f"(result {result}, err error)" if result else "(err error)"
        body += self.finish_go(m, call_expr, response, result)
        body = body.replace("return ZERO, err", "return result, err") if result else body.replace("return ZERO, err", "return err")
        impl_params = ", ".join(x for x in (params, f"options types.{request}" if with_options else "", "allowAsync bool") if x)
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

    def handle_step(self, c: dict, field: str) -> str:
        return "\thandleID, err := c.handleID()\n\tif err != nil {\n\t\treturn " + self.zero_return(c) + "\n\t}\n"

    def zero_return(self, c: dict, m: dict | None = None) -> str:
        return "ZERO, err"

    def param_handle_go(self, p: dict, name: str) -> str:
        h = p["handle"]
        if h.get("list"):
            return (f"\tids := make([]string, 0, len({name}))\n\tfor _, item := range {name} {{\n\t\tid, err := item.{h['class']}Handle()\n\t\tif err != nil {{\n\t\t\treturn ZERO, err\n\t\t}}\n"
                    f"\t\tids = append(ids, id)\n\t}}\n\textra[{json.dumps(p['key'])}] = ids\n")
        return (f"\t{name}ID, err := {name}.{h['class']}Handle()\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n\textra[{json.dumps(p['key'])}] = {name}ID\n")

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
        lines = ["\troutes := map[string]core.Route{}\n"]
        if kind in ("callback", "graph_run"):
            lines.append("\tvar fallback core.Route\n")
        else:
            lines.append("\tnames := []string{} // the registered names, in the order the caller gave the functions\n")
        dispatch = self.entry_info(m) if kind in ("callback", "graph_run") else {}
        reserved_given = []
        for p, name in functions:
            lines.append(self.route_entry_go(m, p, name, False))
        for p in host_options:
            if p["kind"] == "function":
                expr = f"request.{pascal_words(p['name'])}"
                lines.append(self.route_entry_go(m, p, expr, True))
                if p.get("reserved"):
                    reserved_given.append((p["reserved"], expr))
        if kind == "graph_run":
            lines.append("\tfor name, route := range graph.stored.Map() {\n\t\troutes[name] = route\n\t}\n")
        field = dispatch.get("registered_field")
        if kind in ("callback", "graph_run") and field:
            if kind == "graph_run":
                lines.append("\tnames := graph.stored.Names()\n")
            else:
                by = self.fname(m["request"], dispatch["by"])
                ptr = not self.plain_member(self.struct_field(m["request"], dispatch["by"]))
                lines.append(f"\tnames := []string{{{'core.Deref(request.' + by + ')' if ptr else 'request.' + by}}}\n")
                for reserved, expr in reserved_given:
                    lines.append(f"\tif {expr} != nil {{\n\t\tnames = append(names, {json.dumps(reserved)})\n\t}}\n")
            if kind == "graph_run":
                # a fallback serves every step the stored functions do not: Rust is told no registered names then
                lines.append(f"\tif fallback == nil {{\n\t\textra[{json.dumps(field)}] = names\n\t}}\n")
            else:
                lines.append(f"\textra[{json.dumps(field)}] = names\n")
        return "".join(lines), True

    def route_entry_go(self, m: dict, p: dict, expr: str, optional: bool) -> str:
        kind = p["kind"]
        if kind in ("tools", "subagents"):
            note = "" if m["call"]["kind"] in ("callback", "graph_run") else f"\t\tnames = append(names, {self.item_name()})\n"
            out = f"\tfor _, item := range {expr} {{\n\t\troutes[{self.item_name()}] = core.FunctionRoute(item.Run, item.IsAsync)\n{note}\t}}\n"
            if p.get("request_member"):
                out += f"\textra[{json.dumps(p['request_member'])}] = {expr}\n"
            return out
        route = self.function_route(p["signature"], expr)
        call_kind = m["call"]["kind"]
        if call_kind in ("callback", "graph_run") and not p.get("reserved") and not p.get("handler"):
            target = "fallback"
        else:
            target = f"routes[{json.dumps(p.get('handler') or p.get('reserved') or p['name'])}]"
            note_name = json.dumps(p.get('handler') or p.get('reserved') or p['name'])
        if p.get("stored_name_member"):
            by = next((q for q in m["params"] if q["kind"] == "member" and q["name"] == p["stored_name_member"]), None)
            key = camel_words(by["name"]) if by else "name"
            override = next((o for o in m["options"]["members"] if o["key"] == "handler"), None)
            if override:
                field = self.go_field(override["name"])
                key_expr = "stored"
                value = f"request.{field}" if self.plain_member(override) else f"core.Deref(request.{field})"
                pre = f"\tstored := {key}\n\tif core.Set(request.{field}) {{\n\t\tstored = {value}\n\t}}\n"
            else:
                key_expr, pre = key, ""
            track = "" if call_kind in ("callback", "graph_run") else f"\tnames = append(names, {key_expr})\n"
            return (pre + f"\troute := {route}\n\troutes[{key_expr}] = route\n{track}\tc.stored.Add({key_expr}, route)\n")
        note = "" if target == "fallback" or call_kind in ("callback", "graph_run") else f"\t\tnames = append(names, {note_name})\n"
        if optional:
            return f"\tif {expr} != nil {{\n\t\t{target} = {route}\n{note}\t}}\n"
        return f"\t{target} = {route}\n" + note.replace("\t\t", "\t", 1)

    def payload_go(self, c: dict, carried: list, request: str | None, registered: bool, m: dict) -> str:
        if request is None:
            return "\tvar payload any\n"
        reg = ""
        if registered and m["call"].get("kind") == "operation":
            reg = ""
        if carried:
            keys = ", ".join(json.dumps(x["key"]) for x in carried)
            return (f"\tbase, err := core.Members(c.carried(), {keys})\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n"
                    f"\ttop, err := core.WithMembers(nil, extra)\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n"
                    f"\tpayload, err := core.Layer(base, request, top)\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n")
        return f"\tpayload, err := core.WithMembers(request, extra)\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n"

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
            return (f"\tanswer, err := {call_expr}\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n"
                    f"\tid, err := core.HandleField(answer, {json.dumps(hf)})\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n"
                    f"\tobject := &{r['class']}{{}}\n\tobject.lazy.Adopt({json.dumps(r['class'])}, id)\n\treturn object, nil\n")
        return f"\tresponse, err := {call_expr}\n\tif err != nil {{\n\t\treturn ZERO, err\n\t}}\n\treturn {self.expr_of_result(m)}, nil\n"

    def value_class_names(self) -> set[str]:
        return {c["name"] for c in self.public_classes() if self.is_emitted_value(c)}

    def is_emitted_value(self, c: dict) -> bool:
        """Value classes emitted into classes.go: Agent has its own file, Tool and Subagent live in types, the async variants are the same structs."""
        return c["kind"] == "value" and c["name"] not in ("Agent", "Tool", "Subagent", "AsyncTool", "AsyncSubagent")

    def carried_go(self, c: dict) -> str:
        if not any(m.get("carried") for m in c.get("members", [])):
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
        params, args, names = self.signature_parts(m)
        with_options = self.options_present(m) and request is not None
        result = self.result_ty(m)
        impl = camel_words(m["name"]) + "Impl"
        top = [f"\ttop[{json.dumps(p['key'])}] = {name}\n" for p, name in zip(m["params"], names) if p["kind"] == "member"]
        if call.get("prompt_key"):
            top = [t.replace(json.dumps("prompt"), json.dumps(call["prompt_key"])) for t in top]
        members_key = call.get("members_key")
        base = "own" if not members_key else f"map[string]any{{{json.dumps(members_key)}: own}}"
        cancel = self.cancellation_expr(m, with_options).replace("request.", "options.")
        opts_type = f"types.{request}" if request else None
        sig_ret = f"(result {result}, err error)" if result else "(err error)"
        zero = "return result, err" if result else "return err"
        body = ("\tobjects, err := c.objects()\n\tif err != nil {\n\t\t" + zero + "\n\t}\n"
                "\town, err := core.WithMembers(c, objects)\n\tif err != nil {\n\t\t" + zero + "\n\t}\n"
                "\ttop := map[string]any{}\n" + "".join(top)
                + ("\tlayer, err := core.WithMembers(options, nil)\n\tif err != nil {\n\t\t" + zero + "\n\t}\n" if with_options else "\tvar layer any\n")
                + f"\tpayload, err := core.Layer({base}, layer, top)\n\tif err != nil {{\n\t\t{zero}\n\t}}\n")
        call_expr = (f"core.CallCancellable[types.{response}]({cancel}, {json.dumps(call['op'])}, payload, allowAsync)" if m.get("cancellable") else
                     f"core.Call[types.{response}]({json.dumps(call['op'])}, payload)")
        body += self.finish_go(m, call_expr, response, result).replace("return ZERO, err", "return result, err")
        impl_params = ", ".join(x for x in (params, f"options {opts_type}" if with_options else "", "allowAsync bool") if x)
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
