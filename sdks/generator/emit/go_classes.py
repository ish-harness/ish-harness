"""Go emission of the classes: facades, entry classes, the agent entry methods and the stream."""

from __future__ import annotations

import json

from go_util import BANNER, camel_words, doc, pascal_words


class ClassesMixin:
    # ---- shared pieces ----
    def has_key(self, struct: str | None, key: str) -> bool:
        return bool(struct) and any(f["key"] == key for f in self.T[struct]["fields"])

    def member(self, struct: str, key: str) -> dict:
        return next(f for f in self.T[struct]["fields"] if f["key"] == key)

    def mname(self, struct: str, key: str) -> str:
        return self.go_field(self.member(struct, key)["name"])

    def assign(self, struct: str, key: str, base_expr: str) -> str:
        """`request.<member> = <value>` where the value is the base (non-pointer) expression."""
        f = self.member(struct, key)
        ty, _ = self.field_ty(self.T[struct], f)
        value = f"ptr({base_expr})" if ty.startswith("*") else base_expr
        return f"request.{self.go_field(f['name'])} = {value}"

    def literal(self, struct: str, key: str, value) -> str:
        t = self.member(struct, key)["type"]
        if t["k"] == "boolean":
            return "true" if value else "false"
        if t["k"] == "type":
            return f"{t['name']}({json.dumps(value)})"
        if t["k"] == "string":
            return json.dumps(value)
        raise SystemExit(f"fixed value for {struct}.{key} of type {t}")

    def result_parts(self, resp: str | None, result: dict) -> tuple[str, str]:
        """(Go result type or '' for none, expression of `response`)."""
        if result["kind"] == "ack":
            return "", ""
        if result["kind"] == "whole":
            return resp or "any", "response"
        f = self.member(resp, result["field"])
        ty, _ = self.field_ty(self.T[resp], f)
        return ty, f"response.{self.go_field(f['name'])}"

    def fills(self, request_type: str | None, fixed: dict, owner, recv: str = "f") -> tuple[list[str], bool, list[tuple[str, str, str]]]:
        """Statements filling the fixed members of one request, whether the handle is needed and the (key, option member) pairs the
        class's options lay under the request (Rust's `agent.request.layer` merges them)."""
        lines: list[str] = []
        layers: list[tuple[str, str, str]] = []
        if request_type is None:
            return lines, False, layers
        needs_id = bool(owner.get("handle_field") and self.has_key(request_type, owner["handle_field"]))
        if needs_id:
            layers.append((owner["handle_field"], "", "id"))
        for key, value in fixed.items():
            layers.append((key, "", self.literal(request_type, key, value)))
        for item in owner.get("constructor_fields", []) + owner.get("request_defaults", []):
            if self.has_key(request_type, item["key"]):
                layers.append((item["key"], self.go_field(item["name"]), ""))
        return lines, needs_id, layers

    def layer_step(self, layers: list[tuple[str, str, str]], recv: str = "f") -> str:
        """Lays the options a class carries under the request, and the operation's fixed members over it, through Rust: the request to send is then `payload`."""
        if not layers:
            return ""
        keys = ", ".join(json.dumps(key) for key, opt, lit in layers if opt)
        handle = [key for key, opt, lit in layers if not opt and lit == "id"]
        fixed = ", ".join(f"{json.dumps(key)}: {lit}" for key, opt, lit in layers if not opt and lit != "id")
        top = f"map[string]any{{{fixed}}}" if fixed else "nil"
        # The handle is read by the layering call itself (it is the one fixed member that is not a literal).
        if handle:
            pin = f"{recv}.handle, {json.dumps(handle[0])}, "
            call = (f"layeredPinned({recv}.client, {pin}{recv}.options, []string{{{keys}}}, request, {top})" if keys
                    else f"layeredPinnedPlain({recv}.client, {pin}request, {top})")
        else:
            call = f"layered({recv}.client, {recv}.options, []string{{{keys}}}, request, {top})" if keys else f"layeredPlain({recv}.client, request, {top})"
        return f"\tvar payload any\n\tif payload, err = {call}; err != nil {{\n\t\treturn\n\t}}\n"

    @staticmethod
    def sent(layers) -> str:
        return "payload" if layers else "request"

    def id_step(self, recv: str = "f") -> str:
        """The handle is read by the layering call (`layer_step`), so a method has no step of its own for it."""
        return ""

    # ---- facades ----
    CREATION = ("Create", "CreateAsync", "Attach", "Borrow")

    def facade_go(self, f: dict) -> str:
        n = f["name"]
        opt_items = f["constructor_fields"] + f["request_defaults"]
        has_opts = bool(opt_items)
        out = []
        if has_opts:
            fields = "".join(f"\t{self.go_field(i['name'])} {self.opt_ty(i['type'])} `json:\"{i['name']},omitzero\"`\n" for i in opt_items)
            out.append(f"// {n}Options are the values the constructor of {n} carries and a request that leaves them unset gets.\ntype {n}Options struct {{\n{fields}}}\n\n")
        creator = f["creator"]
        fields = ["\tclient %%CLIENT%%\n", "\thandle *handleCell\n"]
        if has_opts:
            fields.append(f"\toptions {n}Options\n")
        if f["properties"]:
            fields.append(f"\tcreated *{creator['response']}\n")
        if f["host_engine"]:
            fields.append("\tengine *ToolHandler\n")
        out.append(doc(f"{n} is the {n} class: {f['handle_kind'] or 'uses the handle of ' + str(f['owner_kind'])}.") + f"type {n} struct {{\n{''.join(fields)}}}\n\n")
        taken = {pascal_words(m["name"]) for m in f["methods"] + f["callback_methods"] + f["dynamic_handler_methods"]} | {"Close", "CloseAsync", "HandleID"}
        if f["graph"]:
            taken |= {"ValidateGraph", "ValidateGraphAsync", "RunGraph", "RunGraphAsync"}
        for entry in self.CREATION:
            if entry in taken:
                raise SystemExit(f"{n} has a method named {entry}, which is the class's own entry point")
        opts_param = f", options {n}Options" if has_opts else ""
        init_opts = ", options: options" if has_opts else ""

        def make(owned: str, created: str = "") -> str:
            return f"&{n}{{client: client, handle: newHandleCell(handle, {owned}, {json.dumps(n)}){init_opts}{created}}}"

        if creator:
            rq, rs = creator["request"], creator["response"]
            handle_field = self.member(rs, "handle")
            optional = self.field_ty(self.T[rs], handle_field)[0].startswith("*")
            created = ", created: &response" if f["properties"] else ""
            hexpr = 'required(response.%s)' % self.go_field(handle_field["name"]) if optional else f"response.{self.go_field(handle_field['name'])}, error(nil)"
            body = (f"\tresponse, err := callOp[{rs}](client, {json.dumps(creator['op'])}, request)\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n"
                    + (f"\thandle, err := {hexpr}\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n" if optional else f"\thandle := response.{self.go_field(handle_field['name'])}\n")
                    + f"\treturn {make('true', created)}, nil\n")
            out.append(f"// Create creates the handle (`{creator['op']}`) and owns it. Call it on the zero value: `{n}{{}}.Create(client, request)`.\nfunc ({n}) Create(client %%CLIENT%%, request {rq}{opts_param}) (*{n}, error) {{\n{body}}}\n\n"
                       f"// CreateAsync is the async form of Create.\nfunc (c {n}) CreateAsync(client %%CLIENT%%, request {rq}{opts_param}) *Future[*{n}] {{\n\treturn spawn(func() (*{n}, error) {{ return c.Create(client, request{', options' if has_opts else ''}) }})\n}}\n\n")
        if f["handle_kind"]:
            out.append(f"// Attach wraps a handle the host already holds; Close releases it.\nfunc ({n}) Attach(client %%CLIENT%%, handle string{opts_param}) *{n} {{\n\treturn {make('true')}\n}}\n\n")
        if f["uses_handle"]:
            out.append(f"// Borrow borrows a handle another class owns; Close never releases it.\nfunc ({n}) Borrow(client %%CLIENT%%, handle string{opts_param}) *{n} {{\n\treturn {make('false')}\n}}\n\n")
        if not (creator or f["handle_kind"] or f["uses_handle"]):
            out.append(f"// New{n} makes the class over a client (it holds no handle).\nfunc New{n}(client %%CLIENT%%{opts_param}) *{n} {{\n\thandle := \"\"\n\treturn {make('false')}\n}}\n\n")
        out.append(f"// HandleID is the handle this class is bound to.\nfunc (f *{n}) HandleID() (string, error) {{\n\treturn f.handle.id()\n}}\n\n"
                   f"// Close releases the handle (`handle.close`) when this class owns it. Idempotent; later calls fail with Rust's handle_closed error.\nfunc (f *{n}) Close() error {{\n\treturn f.handle.close()\n}}\n\n"
                   f"// CloseAsync is the async form of Close.\nfunc (f *{n}) CloseAsync() *Future[struct{{}}] {{\n\treturn spawn(func() (struct{{}}, error) {{ return struct{{}}{{}}, f.Close() }})\n}}\n\n")
        if f["host_engine"]:
            out.append(f"// WithEngine installs the `{f['host_engine']}` handler the *WithEngine methods use when given none.\nfunc (f *{n}) WithEngine(engine ToolHandler) *{n} {{\n\tf.engine = &engine\n\treturn f\n}}\n\n")
        for p in f["properties"]:
            mf = self.member(creator["response"], p["field"])
            ft, optional = self.field_ty(self.T[creator["response"]], mf)
            pname = self.go_field(mf["name"])
            nilable = self.nilable(mf["type"])
            base = self.rty(mf["type"])
            if nilable or ft.startswith("*"):  # every property is optional in every SDK: the creator's answer has only optional members
                ret, expr, none = ft, f"f.created.{pname}", "return nil"
            else:
                ret, expr, none = "*" + ft, f"ptr(f.created.{pname})", "return nil"
            out.append(f"// {self.go_field(p['name'])} is `{p['field']}` of the creator's answer (nil for an attached or borrowed handle).\nfunc (f *{n}) {self.go_field(p['name'])}() {ret} {{\n"
                       f"\tif f.created == nil {{\n\t\t{none}\n\t}}\n\treturn {expr}\n}}\n\n")
        for m in f["methods"]:
            out.append(self.facade_method(f, m))
        for c in f["callback_methods"]:
            out.append(self.callback_method(f, c))
        for m in f["dynamic_handler_methods"]:
            out.append(self.dynamic_method(f, m))
        if f["graph"]:
            out.append(self.graph_methods(f))
        return "".join(out)

    def facade_method(self, f: dict, m: dict) -> str:
        n = f["name"]
        go = pascal_words(m["name"])
        rq = m["request"] or "any"
        rs = m["response"] or "any"
        rt, expr = self.result_parts(m["response"], m["result"])
        stmts, needs_id, layers = self.fills(m["request"], m["fixed"], f)
        if m["handlers"] or m.get("cancellable"):
            return self.handler_method(f, m, go, rq, rs, rt, expr, stmts, needs_id, layers)
        sig_ret = f"(result {rt}, err error)" if rt else "(err error)"
        lines = ""
        if needs_id:
            lines += self.id_step()
        lines += "".join(f"\t{s}\n" for s in stmts) + self.layer_step(layers)
        sent = self.sent(layers)
        if rt:
            lines += f"\tvar response {rs}\n\tif response, err = callOp[{rs}](f.client, {json.dumps(m['op'])}, {sent}); err != nil {{\n\t\treturn\n\t}}\n\treturn {expr}, nil\n"
        else:
            lines += f"\t_, err = callOp[{rs}](f.client, {json.dumps(m['op'])}, {sent})\n\treturn\n"
        fut = rt or "struct{}"
        call_expr = f"f.{go}(request)"
        spawn_body = f"return {call_expr}" if rt else f"return struct{{}}{{}}, {call_expr}"
        return (doc(m["doc"] or f"{go} runs `{m['op']}`.") + f"func (f *{n}) {go}(request {rq}) {sig_ret} {{\n{lines}}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (f *{n}) {go}Async(request {rq}) *Future[{fut}] {{\n\treturn spawn(func() ({fut}, error) {{ {spawn_body} }})\n}}\n\n")

    def handler_method(self, f, m, go, rq, rs, rt, expr, stmts, needs_id, layers) -> str:
        n = f["name"]
        engine = f.get("host_engine")
        params = "".join(f", {camel_words(h)} *ToolHandler" for h in m["handlers"])
        use = "".join(f", {camel_words(h)}" for h in m["handlers"])
        entries = ", ".join(f'{json.dumps(h)}: {camel_words(h)}' for h in m["handlers"])
        sig_ret = f"(result {rt}, err error)" if rt else "(err error)"
        lines = ""
        if needs_id:
            lines += self.id_step()
        lines += "".join(f"\t{s}\n" for s in stmts) + self.layer_step(layers)
        if engine in m["handlers"]:
            lines += f"\tif {camel_words(engine)} == nil {{\n\t\t{camel_words(engine)} = f.engine\n\t}}\n"
        sent = self.sent(layers)
        call = (f"runHandlersAs[{rs}](cancellation, f.client, {json.dumps(m['op'])}, {sent}, map[string]*ToolHandler{{{entries}}}, allowAsync)" if m["handlers"]
                else f"runOperationAs[{rs}](cancellation, f.client, {json.dumps(m['op'])}, {sent}, allowAsync)")
        if rt:
            lines += f"\tvar response {rs}\n\tif response, err = {call}; err != nil {{\n\t\treturn\n\t}}\n\treturn {expr}, nil\n"
        else:
            lines += f"\t_, err = {call}\n\treturn\n"
        impl = go[:1].lower() + go[1:] + "Impl"
        fut = rt or "struct{}"
        cancellable = bool(m.get("cancellable"))
        cp, ca = (", cancellation *Cancellation", "cancellation") if cancellable else ("", "nil")
        spawn_body = f"return f.{impl}(request{use}, {ca}, true)" if rt else f"return struct{{}}{{}}, f.{impl}(request{use}, {ca}, true)"
        call_blocking = f"f.{impl}(request{use}, {ca}, false)"
        return (f"func (f *{n}) {impl}(request {rq}{params}, cancellation *Cancellation, allowAsync bool) {sig_ret} {{\n{lines}}}\n\n"
                + doc(m["doc"] or f"{go} runs `{m['op']}` with the handlers it names (each optional) " + ("and the cancellation primitive (nil for none)." if cancellable else ""))
                + f"func (f *{n}) {go}(request {rq}{params}{cp}) {sig_ret} {{\n\treturn {call_blocking}\n}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (f *{n}) {go}Async(request {rq}{params}{cp}) *Future[{fut}] {{\n\treturn spawn(func() ({fut}, error) {{ {spawn_body} }})\n}}\n\n")

    def callback_method(self, f: dict, c: dict) -> str:
        n = f["name"]
        go = pascal_words(c["name"])
        rq = c["request"]
        rs = c["response"] or "any"
        rt, expr = self.result_parts(c["response"], c["result"])
        stmts, needs_id, layers = self.fills(rq, {}, f)
        entry = self.d["entries"][c["entry"].removeprefix("ish_ffi_")]
        completion = entry["completion_entry"] or c["entry"] + "_completion"
        by = (entry["dispatch"] or {}).get("by")
        reg_field = (entry["dispatch"] or {}).get("registered_field")
        reserved = [r.removeprefix("__ish_") for r in c["reserved"]]
        params = "".join(f", {camel_words(r)} *ToolHandler" for r in reserved)
        use = "".join(f", {camel_words(r)}" for r in reserved)
        reserved_map = "map[string]*ToolHandler{" + ", ".join(f'"__ish_{r}": {camel_words(r)}' for r in reserved) + "}"
        reg = ""
        if reg_field and self.has_key(rq, reg_field):
            if self.member(rq, reg_field)["type"]["of"]["k"] != "string":
                raise SystemExit(f"{rq}.{reg_field} must list strings")
            primary = "nil"
            if by and self.has_key(rq, by):
                by_ty, _ = self.field_ty(self.T[rq], self.member(rq, by))
                if by_ty not in ("string", "*string"):
                    raise SystemExit(f"{rq}.{by} must be a string")
                primary = f"named(request.{self.mname(rq, by)})" if by_ty == "*string" else f"[]string{{request.{self.mname(rq, by)}}}"
            reg = (f"\tvar sent any = {self.sent(layers)}\n\tif sent, err = withRegistered(sent, registeredNames({primary}, {reserved_map})); err != nil {{\n\t\treturn\n\t}}\n")
        cp, ca = (", cancellation *Cancellation", "cancellation") if entry.get("cancellable") else ("", "nil")
        sig_ret = f"(result {rt}, err error)" if rt else "(err error)"
        lines = self.id_step() if needs_id else ""
        lines += "".join(f"\t{s}\n" for s in stmts) + self.layer_step(layers) + reg
        call = f"runEntryAs[{rs}](cancellation, f.client, {json.dumps(completion)}, {'sent' if reg else self.sent(layers)}, handler.route(), routeMap({reserved_map}), allowAsync, 0)"
        if rt:
            lines += f"\tvar response {rs}\n\tif response, err = {call}; err != nil {{\n\t\treturn\n\t}}\n\treturn {expr}, nil\n"
        else:
            lines += f"\t_, err = {call}\n\treturn\n"
        impl = go[:1].lower() + go[1:] + "Impl"
        fut = rt or "struct{}"
        spawn_body = f"return f.{impl}(request, handler{use}, {ca}, true)" if rt else f"return struct{{}}{{}}, f.{impl}(request, handler{use}, {ca}, true)"
        return (f"func (f *{n}) {impl}(request {rq}, handler ToolHandler{params}, cancellation *Cancellation, allowAsync bool) {sig_ret} {{\n{lines}}}\n\n"
                + doc(f"{go} runs the host callback entry point `{c['entry']}`: the request, the host handler that serves every callback.")
                + f"func (f *{n}) {go}(request {rq}, handler ToolHandler{params}{cp}) {sig_ret} {{\n\treturn f.{impl}(request, handler{use}, {ca}, false)\n}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (f *{n}) {go}Async(request {rq}, handler ToolHandler{params}{cp}) *Future[{fut}] {{\n\treturn spawn(func() ({fut}, error) {{ {spawn_body} }})\n}}\n\n")

    def dynamic_method(self, f: dict, m: dict) -> str:
        n = f["name"]
        go = pascal_words(m["name"])
        rq = m["request"]
        rs = m["response"] or "any"
        rt, expr = self.result_parts(m["response"], m["result"])
        stmts, needs_id, layers = self.fills(rq, {}, f)
        cp, ca = (", cancellation *Cancellation", "cancellation") if m.get("cancellable") else ("", "nil")
        sig_ret = f"(result {rt}, err error)" if rt else "(err error)"
        lines = self.id_step() if needs_id else ""
        lines += "".join(f"\t{s}\n" for s in stmts) + self.layer_step(layers)
        call = f"runHandlersAs[{rs}](cancellation, f.client, {json.dumps(m['op'])}, {self.sent(layers)}, pointers(handlers), allowAsync)"
        if rt:
            lines += f"\tvar response {rs}\n\tif response, err = {call}; err != nil {{\n\t\treturn\n\t}}\n\treturn {expr}, nil\n"
        else:
            lines += f"\t_, err = {call}\n\treturn\n"
        impl = go[:1].lower() + go[1:] + "Impl"
        fut = rt or "struct{}"
        spawn_body = f"return f.{impl}(request, handlers, {ca}, true)" if rt else f"return struct{{}}{{}}, f.{impl}(request, handlers, {ca}, true)"
        return (f"func (f *{n}) {impl}(request {rq}, handlers map[string]ToolHandler, cancellation *Cancellation, allowAsync bool) {sig_ret} {{\n{lines}}}\n\n"
                + doc(f"{go} runs `{m['op']}` with one host handler per registered name (the names `register` answered).")
                + f"func (f *{n}) {go}(request {rq}, handlers map[string]ToolHandler{cp}) {sig_ret} {{\n\treturn f.{impl}(request, handlers, {ca}, false)\n}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (f *{n}) {go}Async(request {rq}, handlers map[string]ToolHandler{cp}) *Future[{fut}] {{\n\treturn spawn(func() ({fut}, error) {{ {spawn_body} }})\n}}\n\n")

    def graph_methods(self, f: dict) -> str:
        n = f["name"]
        g = f["graph"]
        rq, rs = g["run_request"], g["run_response"]
        vrq, vrs = g["validate_request"], g["validate_response"]
        stmts, needs_id, layers = self.fills(rq, {}, f)
        vstmts, vneeds_id, vlayers = self.fills(vrq, {}, f)
        reg = self.mname(rq, "registered_handlers")
        cp, ca = (", cancellation *Cancellation", "cancellation") if self.d["entries"][g["run_entry"].removeprefix("ish_ffi_")].get("cancellable") else ("", "nil")
        completion = self.d["entries"][g["run_entry"].removeprefix("ish_ffi_")]["completion_entry"] or g["run_entry"] + "_completion"
        vlines = (self.id_step() if vneeds_id else "") + "".join(f"\t{s}\n" for s in vstmts) + self.layer_step(vlayers)
        lines = (self.id_step() if needs_id else "") + "".join(f"\t{s}\n" for s in stmts)
        return (f"// ValidateGraph validates a graph definition or a graph builder handle (`{g['validate_op']}`).\nfunc (f *{n}) ValidateGraph(request {vrq}) (result {vrs}, err error) {{\n{vlines}"
                f"\treturn callOp[{vrs}](f.client, {json.dumps(g['validate_op'])}, {self.sent(vlayers)})\n}}\n\n"
                f"// ValidateGraphAsync is the async form of ValidateGraph.\nfunc (f *{n}) ValidateGraphAsync(request {vrq}) *Future[{vrs}] {{\n\treturn spawn(func() ({vrs}, error) {{ return f.ValidateGraph(request) }})\n}}\n\n"
                f"func (f *{n}) runGraphImpl(request {rq}, handlers map[string]ToolHandler, fallback *ToolHandler, cancellation *Cancellation, allowAsync bool) (result {rs}, err error) {{\n{lines}"
                f"{self.layer_step(layers)}\tvar sent any = {self.sent(layers)}\n\tif fallback == nil {{\n\t\tif sent, err = withRegistered(sent, hookNames(handlers)); err != nil {{\n\t\t\treturn\n\t\t}}\n\t}}\n\treturn runEntryAs[{rs}](cancellation, f.client, {json.dumps(completion)}, sent, routeOf(fallback), routeMap(pointers(handlers)), allowAsync, 0)\n}}\n\n"
                f"// RunGraph runs the graph with one step handler per node handler name, an optional fallback handler \nfunc (f *{n}) RunGraph(request {rq}, handlers map[string]ToolHandler, fallback *ToolHandler{cp}) ({rs}, error) {{\n\treturn f.runGraphImpl(request, handlers, fallback, {ca}, false)\n}}\n\n"
                f"// RunGraphAsync is the async form of RunGraph.\nfunc (f *{n}) RunGraphAsync(request {rq}, handlers map[string]ToolHandler, fallback *ToolHandler{cp}) *Future[{rs}] {{\n\treturn spawn(func() ({rs}, error) {{ return f.runGraphImpl(request, handlers, fallback, {ca}, true) }})\n}}\n\n")

    def facades_go(self) -> str:
        head = BANNER + '\npackage ish\n\n'
        return head + "".join(self.facade_go(f) for f in self.d["facades"].values())

    # ---- entry classes (fleet, HTTP server), the persistence connector and the agent entry points ----
    def entry_class_go(self, c: dict) -> str:
        n = c["name"]
        h = c["handlers"]
        names_field = self.member(c["request"], h["names_field"])
        names_ty = self.rty(names_field["type"]["of"])
        creator_resp = c["response"]
        handle_field = self.member(creator_resp, "handle")
        optional = self.field_ty(self.T[creator_resp], handle_field)[0].startswith("*")
        hname = self.go_field(handle_field["name"])
        owner = {"handle_field": "handle", "constructor_fields": [], "request_defaults": []}
        methods = []
        for m in c["methods"]:
            go = pascal_words(m["name"])
            rq = m["request"] or "any"
            rs = m["response"] or "any"
            rt, expr = self.result_parts(m["response"], m["result"])
            stmts, needs_id, layers = self.fills(m["request"], {}, owner, recv="e")
            sig_ret = f"(result {rt}, err error)" if rt else "(err error)"
            lines = (self.id_step("e") if needs_id else "") + "".join(f"\t{s}\n" for s in stmts) + self.layer_step(layers, "e")
            sent = self.sent(layers)
            if rt:
                lines += f"\tvar response {rs}\n\tif response, err = callOp[{rs}](e.client, {json.dumps(m['op'])}, {sent}); err != nil {{\n\t\treturn\n\t}}\n\treturn {expr}, nil\n"
            else:
                lines += f"\t_, err = callOp[{rs}](e.client, {json.dumps(m['op'])}, {sent})\n\treturn\n"
            fut = rt or "struct{}"
            body = f"return e.{go}(request)" if rt else f"return struct{{}}{{}}, e.{go}(request)"
            methods.append(doc(m["doc"] or f"{go} runs `{m['op']}`.") + f"func (e *{n}) {go}(request {rq}) {sig_ret} {{\n{lines}}}\n\n"
                           f"// {go}Async is the async form of {go}.\nfunc (e *{n}) {go}Async(request {rq}) *Future[{fut}] {{\n\treturn spawn(func() ({fut}, error) {{ {body} }})\n}}\n\n")
        unlisted = "".join(f", {json.dumps(x)}" for x in h.get("unlisted", []))
        names_assign = f"\trequest.{self.go_field(names_field['name'])} = handlerNames[{names_ty}](handlers{unlisted})\n"
        native_name = pascal_words(c["entry"].removeprefix("ish_ffi_").removesuffix("_completion"))
        handle_get = (f"\thandle, err := required(response.{hname})\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n" if optional
                      else f"\thandle := response.{hname}\n")
        return (doc(c["doc"]) + f"type {n} struct {{\n\tclient %%CLIENT%%\n\thandle *handleCell\n\topened {creator_resp}\n}}\n\n"
                f"// Opened is the open call's answer, as Rust gave it.\nfunc (e *{n}) Opened() {creator_resp} {{\n\treturn e.opened\n}}\n\n"
                f"// HandleID is the handle of the opened object.\nfunc (e *{n}) HandleID() (string, error) {{\n\treturn e.handle.id()\n}}\n\n"
                f"// Close releases the handle (`handle.close`); Rust ends the host session with its closed notice. Idempotent.\nfunc (e *{n}) Close() error {{\n\treturn e.handle.close()\n}}\n\n"
                f"// CloseAsync is the async form of Close.\nfunc (e *{n}) CloseAsync() *Future[struct{{}}] {{\n\treturn spawn(func() (struct{{}}, error) {{ return struct{{}}{{}}, e.Close() }})\n}}\n\n"
                + "".join(methods) +
                f"// {c['open'] and pascal_words(c['open'])} opens the object. {c['doc']} The handlers' names are the request's `{h['names_field']}`.\n"
                f"func (c %%CLIENT%%) {pascal_words(c['open'])}(request {c['request']}, handlers map[string]ToolHandler) (*{n}, error) {{\n{names_assign}"
                f"\tsession := newSession(nil, nil, toolTable(handlers), true, []string{{{json.dumps(c['close_notice'])}}})\n"
                f"\tresponse, err := openOn[{creator_resp}](c, native.Loaded().{native_name}, request, session)\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n{handle_get}"
                f"\treturn &{n}{{client: c, handle: newHandleCell(handle, true, {json.dumps(n)}), opened: response}}, nil\n}}\n\n"
                f"// {pascal_words(c['open'])}Async is the async form of {pascal_words(c['open'])}.\nfunc (c %%CLIENT%%) {pascal_words(c['open'])}Async(request {c['request']}, handlers map[string]ToolHandler) *Future[*{n}] {{\n\treturn spawn(func() (*{n}, error) {{ return c.{pascal_words(c['open'])}(request, handlers) }})\n}}\n\n")

    def connector_go(self) -> str:
        c = self.d["connector"]
        rq = c["request"]
        resp = self.d["entries"][c["spec_entry"].removeprefix("ish_ffi_")]["response"]
        handle_field = self.member(resp, "handle")
        optional = self.field_ty(self.T[resp], handle_field)[0].startswith("*")
        hname = self.go_field(handle_field["name"])
        native_name = pascal_words(c["entry"].removeprefix("ish_ffi_").removesuffix("_completion"))
        opts = self.d["facades"][c["returns_facade"]]
        if opts["constructor_fields"] or opts["request_defaults"]:
            raise SystemExit("the persistence connector's facade must have no options")
        handle_get = (f"\thandle, err := required(response.{hname})\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n" if optional
                      else f"\thandle := response.{hname}\n")
        go = pascal_words(c["open"])
        return (f"// {go} opens a persistence store whose records the host stores. {c['doc']}\n"
                f"func (c %%CLIENT%%) {go}(request {rq}, storage StorageHandler, storageClose *StorageCloseHandler) (*{c['returns_facade']}, error) {{\n"
                f"\tsession := newSession(nil, map[string]route{{\"__ish_storage\": storage.route()}}, nil, true, []string{{{json.dumps(c['close_notice'])}}})\n"
                f"\tsession.setOnClosed(closeAction(storageClose))\n"
                f"\tresponse, err := openOn[{resp}](c, native.Loaded().{native_name}, request, session)\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n{handle_get}"
                f"\treturn {c['returns_facade']}{{}}.Attach(c, handle), nil\n}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (c %%CLIENT%%) {go}Async(request {rq}, storage StorageHandler, storageClose *StorageCloseHandler) *Future[*{c['returns_facade']}] {{\n"
                f"\treturn spawn(func() (*{c['returns_facade']}, error) {{ return c.{go}(request, storage, storageClose) }})\n}}\n\n")

    def agent_go(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        mask_rows = "".join(f"\t\taddRoute(routes, {json.dumps(f['callback'])}, {f['mask']}, handlers.{pascal_words(f['name'])}) |\n" for f in ah["fields"] if f.get("mask"))
        classes = "".join(self.entry_class_go(c) for c in self.d["entry_classes"])
        adv = "AgentStreamAdvanceResponse"
        event = self.member(adv, "event")
        event_ty, _ = self.field_ty(self.T[adv], event)
        if not event_ty.startswith("*"):
            raise SystemExit(f"stream event type {event_ty} must be a pointer (nil at the end)")
        stream_id = lambda struct: self.mname(struct, "stream")  # noqa: E731
        stream_field_opt = lambda struct: self.field_ty(self.T[struct], self.member(struct, "stream"))[0].startswith("*")  # noqa: E731
        for s in ("AgentStreamAdvanceRequest", "AgentStreamDemandRequest", "AgentStreamResultRequest", "AgentStreamCloseRequest"):
            if not stream_field_opt(s):
                raise SystemExit(f"{s}.stream must be optional")
        opened_stream = f"opened.{self.mname('AgentStreamOpenResponse', 'stream')}"
        if stream_field_opt("AgentStreamOpenResponse"):
            opened_stream = f"deref({opened_stream})"
        n_field = self.mname("AgentStreamDemandRequest", "n")
        return (BANNER + '''
package ish

import (
	"iter"
	"sync/atomic"

	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
)

var _ = native.Loaded

type composeReply struct {
	PrimitiveOrder []string       `json:"primitive_order"`
	Request        map[string]any `json:"request"`
}

// composeAgent reports the handlers' facts to `agent.request.compose` and builds the table of handlers Rust's answer names.
func (c %%CLIENT%%) composeAgent(request AgentRunRequest, handlers AgentHandlers) (map[string]any, map[string]route, uint32, error) {
	primitives, table := hostPrimitives(handlers)
	reply, err := callOp[composeReply](c, "agent.request.compose", map[string]any{"request": request, "host": hostFacts(request, handlers, primitives)})
	if err != nil {
		return nil, nil, 0, err
	}
	routes, mask := agentRoutes(handlers, reply.PrimitiveOrder, table)
	return reply.Request, routes, mask, nil
}

// hostPrimitive is the facts of one host primitive as given: an absent descriptor or handler is sent absent and Rust decides.
func hostPrimitive[D any](kind string, name *string, descriptor *D, handler *ToolHandler) map[string]any {
	primitive := map[string]any{"kind": kind, "has_executor": handler != nil}
	if name != nil {
		primitive["name"] = name
	}
	if descriptor != nil {
		primitive["descriptor"] = descriptor
	}
	return primitive
}

func (d *ToolDescriptor) hostName() *string {
	if d == nil {
		return nil
	}
	return d.Name
}

func (d *HostSubagentDescriptor) hostName() *string {
	if d == nil {
		return nil
	}
	return d.Name
}

func hostPrimitives(handlers AgentHandlers) ([]any, []*ToolHandler) {
	primitives, table := []any{}, []*ToolHandler{}
	for _, tool := range handlers.Tools {
		primitives = append(primitives, hostPrimitive("tool", tool.Descriptor.hostName(), tool.Descriptor, tool.Handler))
		table = append(table, tool.Handler)
	}
	for _, workflow := range handlers.Workflows {
		primitives = append(primitives, hostPrimitive("workflow", workflow.Descriptor.hostName(), workflow.Descriptor, workflow.Handler))
		table = append(table, workflow.Handler)
	}
	for _, subagent := range handlers.HostSubagents {
		primitives = append(primitives, hostPrimitive("host_subagent", subagent.Descriptor.hostName(), subagent.Descriptor, subagent.Handler))
		table = append(table, subagent.Handler)
	}
	return primitives, table
}

// hostFacts are the facts the host reports about what it was given; Rust decides from them (and orders them).
func hostFacts(request AgentRunRequest, handlers AgentHandlers, primitives []any) map[string]any {
	facts := map[string]any{"primitives": primitives, "persistence_hooks": hookNames(handlers.HostPersistence), "model_arguments": modelArguments(handlers)}
	if request.Model != nil {
		facts["model_provider_options"] = request.Model
	}
	return facts
}

func modelArguments(handlers AgentHandlers) []any {
	arguments := []any{}
	arguments = appendIf(arguments, handlers.Model != nil, modelFact("model_provider"))
	return appendIf(arguments, handlers.DraftModel != nil, modelFact("draft_model_provider"))
}

func modelFact(field string) map[string]any {
	return map[string]any{"field": field, "host_provider": true}
}

func agentRoutes(handlers AgentHandlers, order []string, table []*ToolHandler) (map[string]route, uint32) {
	routes := map[string]route{}
	tools, subagents := splitTable(order, table, len(handlers.Tools)+len(handlers.Workflows))
	addRoutes(routes, tools)
	addSelected(routes, "__ish_host_subagent", subagents, "subagent_name", "subagent")
	addSelected(routes, "__ish_host_persistence", pointers(handlers.HostPersistence), "hook", "host_persistence")
	return routes, agentMask(routes, handlers)
}

func agentMask(routes map[string]route, handlers AgentHandlers) uint32 {
	return (
''' + mask_rows + '''		0)
}

func (c %%CLIENT%%) runAgent(request AgentRunRequest, handlers AgentHandlers, cancellation *Cancellation, allowAsync bool) (AgentRunResponse, error) {
	if err := c.requireOpen(); err != nil {
		return AgentRunResponse{}, err
	}
	composed, routes, mask, err := c.composeAgent(request, handlers)
	if err != nil {
		return AgentRunResponse{}, err
	}
	return runEntryAs[AgentRunResponse](cancellation, c, "ish_ffi_agent_run_completion_v2", composed, nil, routes, allowAsync, mask)
}

// AgentRun runs the agent (`agent.run`): the request, the handlers and the cancellation primitive.
func (c %%CLIENT%%) AgentRun(request AgentRunRequest, handlers AgentHandlers, cancellation *Cancellation) (AgentRunResponse, error) {
	return c.runAgent(request, handlers, cancellation, false)
}

// AgentRunAsync is the async form of AgentRun.
func (c %%CLIENT%%) AgentRunAsync(request AgentRunRequest, handlers AgentHandlers, cancellation *Cancellation) *Future[AgentRunResponse] {
	return spawn(func() (AgentRunResponse, error) { return c.runAgent(request, handlers, cancellation, true) })
}

func (c %%CLIENT%%) openStream(request AgentRunRequest, handlers AgentHandlers, cancellation *Cancellation, allowAsync bool) (*AgentStream, error) {
	if err := c.requireOpen(); err != nil {
		return nil, err
	}
	opened, err := callOp[AgentStreamOpenResponse](c, "agent.stream.open", AgentStreamOpenRequest{})
	if err != nil {
		return nil, err
	}
	return c.startStream(''' + opened_stream + ''', request, handlers, cancellation, allowAsync)
}

func (c %%CLIENT%%) startStream(id string, request AgentRunRequest, handlers AgentHandlers, cancellation *Cancellation, allowAsync bool) (*AgentStream, error) {
	composed, routes, mask, err := c.composeAgent(request, handlers)
	if err != nil {
		return nil, err
	}
	composed["stream_handle"] = id
	payload, err := encode(composed)
	if err != nil {
		return nil, err
	}
	return c.launchStream(id, payload, newSession(cancellation, routes, nil, allowAsync, nil), cancellation, mask)
}

func (c %%CLIENT%%) launchStream(id, payload string, session *session, cancellation *Cancellation, mask uint32) (*AgentStream, error) {
	if err := spawnEntry("ish_ffi_agent_run_completion_v2", payload, session, cancellation, mask); err != nil {
		return nil, err
	}
	return &AgentStream{client: c, stream: newSubjectCell(id, true, nil, "stream"), session: session}, nil
}

// AgentStream starts an agent stream (`agent.stream.open` and the run entry point); the run starts with the first pull.
func (c %%CLIENT%%) AgentStream(request AgentRunRequest, handlers AgentHandlers, cancellation *Cancellation) (*AgentStream, error) {
	return c.openStream(request, handlers, cancellation, false)
}

// AgentStreamAsync is the async form of AgentStream.
func (c %%CLIENT%%) AgentStreamAsync(request AgentRunRequest, handlers AgentHandlers, cancellation *Cancellation) *Future[*AgentStream] {
	return spawn(func() (*AgentStream, error) { return c.openStream(request, handlers, cancellation, true) })
}

// AgentStream is one Rust pull stream of an agent run: synchronous iteration (All), asynchronous iteration (NextAsync),
// Result and Close.
type AgentStream struct {
	client  %%CLIENT%%
	stream  *handleCell
	session *session
	ended   atomic.Bool
}

type streamResult struct {
	Result *AgentRunResponse `json:"result"`
}

// Next takes the next event; nil at the end (`agent.stream.advance`).
func (s *AgentStream) Next() (%%EVENT%%, error) {
	id, err := s.stream.id()
	if err != nil {
		return nil, err
	}
	response, err := callOp[AgentStreamAdvanceResponse](s.client, "agent.stream.advance", AgentStreamAdvanceRequest{''' + stream_id("AgentStreamAdvanceRequest") + ''': ptr(id)})
	if err != nil {
		return nil, withCause(err, s.session)
	}
	s.ended.Store(response.''' + self.go_field(event["name"]) + ''' == nil)
	if response.''' + self.go_field(event["name"]) + ''' == nil {
		return nil, nil
	}
	return response.''' + self.go_field(event["name"]) + ''', nil
}

// NextAsync is the async form of Next.
func (s *AgentStream) NextAsync() *Future[%%EVENT%%] {
	return spawn(s.Next)
}

// Iter iterates the events of the stream until its end or its first error (pulling each with Next).
func (s *AgentStream) Iter() iter.Seq2[%%EVENT%%, error] {
	return func(yield func(%%EVENT%%, error) bool) {
		for !s.ended.Load() {
			event, err := s.Next()
			if !deliver(yield, event, err) {
				return
			}
		}
	}
}

// AIter is Iter over the async form: each event is pulled with NextAsync.
func (s *AgentStream) AIter() iter.Seq2[%%EVENT%%, error] {
	return func(yield func(%%EVENT%%, error) bool) {
		for !s.ended.Load() {
			event, err := s.NextAsync().Wait()
			if !deliver(yield, event, err) {
				return
			}
		}
	}
}

func deliver(yield func(%%EVENT%%, error) bool, event %%EVENT%%, err error) bool {
	if event == nil && err == nil {
		return false
	}
	return yield(event, err) && err == nil
}

// Request adds n to the outstanding demand (`agent.stream.demand`).
func (s *AgentStream) Request(n int64) (AgentStreamDemandResponse, error) {
	id, err := s.stream.id()
	if err != nil {
		return AgentStreamDemandResponse{}, err
	}
	return callOp[AgentStreamDemandResponse](s.client, "agent.stream.demand", AgentStreamDemandRequest{''' + stream_id("AgentStreamDemandRequest") + ''': ptr(id), ''' + n_field + ''': ptr(n)})
}

// RequestAsync is the async form of Request.
func (s *AgentStream) RequestAsync(n int64) *Future[AgentStreamDemandResponse] {
	return spawn(func() (AgentStreamDemandResponse, error) { return s.Request(n) })
}

// Result waits for the run and returns its response; nil after an early stop (`agent.stream.result`).
func (s *AgentStream) Result() (*AgentRunResponse, error) {
	id, err := s.stream.id()
	if err != nil {
		return nil, err
	}
	response, err := callOp[streamResult](s.client, "agent.stream.result", AgentStreamResultRequest{''' + stream_id("AgentStreamResultRequest") + ''': ptr(id)})
	if err != nil {
		return nil, withCause(err, s.session)
	}
	return response.Result, nil
}

// ResultAsync is the async form of Result.
func (s *AgentStream) ResultAsync() *Future[*AgentRunResponse] {
	return spawn(s.Result)
}

func (s *AgentStream) stop() error {
	if s.stream.isClosed() {
		return nil
	}
	id, err := s.stream.id()
	if err != nil {
		return err
	}
	_, err = callOp[AgentStreamCloseResponse](s.client, "agent.stream.close", AgentStreamCloseRequest{''' + stream_id("AgentStreamCloseRequest") + ''': ptr(id)})
	return err
}

// Close stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent.
func (s *AgentStream) Close() error {
	err := s.stop()
	closeErr := s.stream.close()
	if err != nil {
		return err
	}
	return closeErr
}

// CloseAsync is the async form of Close.
func (s *AgentStream) CloseAsync() *Future[struct{}] {
	return spawn(func() (struct{}, error) { return struct{}{}, s.Close() })
}

''' + classes + self.connector_go()).replace("%%EVENT%%", event_ty)
