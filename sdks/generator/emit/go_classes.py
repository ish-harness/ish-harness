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

    def fills(self, request_type: str | None, fixed: dict, owner, recv: str = "f") -> tuple[list[str], bool]:
        """Statements filling the fixed members and the constructor values of one request, and whether the handle is needed."""
        lines: list[str] = []
        if request_type is None:
            return lines, False
        needs_id = bool(owner.get("handle_field") and self.has_key(request_type, owner["handle_field"]))
        if needs_id:
            lines.append(self.assign(request_type, owner["handle_field"], "id"))
        for key, value in fixed.items():
            lines.append(self.assign(request_type, key, self.literal(request_type, key, value)))
        for item in owner.get("constructor_fields", []) + owner.get("request_defaults", []):
            if self.has_key(request_type, item["key"]):
                m = self.member(request_type, item["key"])
                name = self.go_field(m["name"])
                opt = self.go_field(item["name"])
                if self.opt_ty(item["type"]) == "*string" and m["type"]["k"] != "string":
                    lines.append(f"request.{name} = coalesceAs(request.{name}, {recv}.options.{opt})")
                else:
                    lines.append(f"request.{name} = orElse(request.{name}, {recv}.options.{opt})")
        return lines, needs_id

    def id_step(self, recv: str = "f") -> str:
        return f"\tvar id string\n\tif id, err = {recv}.handle.id(); err != nil {{\n\t\treturn\n\t}}\n"

    # ---- facades ----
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
        opts_param = f", options {n}Options" if has_opts else ""
        init_opts = ", options: options" if has_opts else ""
        engine_init = ""
        created_init = ""

        def make(owned: str, created: str = "") -> str:
            return f"&{n}{{client: client, handle: newHandleCell(handle, {owned}, {json.dumps(n)}){init_opts}{created}}}"

        if creator:
            rq, rs = creator["request"], creator["response"]
            handle_field = self.member(rs, "handle")
            optional = self.field_ty(self.T[rs], handle_field)[0].startswith("*")
            created = ", created: &response" if f["properties"] else ""
            hexpr = 'required(response.%s, "the creator answered no handle")' % self.go_field(handle_field["name"]) if optional else f"response.{self.go_field(handle_field['name'])}, error(nil)"
            body = (f"\tresponse, err := callOp[{rs}](client, {json.dumps(creator['op'])}, request)\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n"
                    + (f"\thandle, err := {hexpr}\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n" if optional else f"\thandle := response.{self.go_field(handle_field['name'])}\n")
                    + f"\treturn {make('true', created)}, nil\n")
            out.append(f"// Create{n} creates the handle (`{creator['op']}`) and owns it.\nfunc Create{n}(client %%CLIENT%%, request {rq}{opts_param}) (*{n}, error) {{\n{body}}}\n\n"
                       f"// Create{n}Async is the async form of Create{n}.\nfunc Create{n}Async(client %%CLIENT%%, request {rq}{opts_param}) *Future[*{n}] {{\n\treturn spawn(func() (*{n}, error) {{ return Create{n}(client, request{', options' if has_opts else ''}) }})\n}}\n\n")
        if f["handle_kind"]:
            out.append(f"// Attach{n} wraps a handle the host already holds; Close releases it.\nfunc Attach{n}(client %%CLIENT%%, handle string{opts_param}) *{n} {{\n\treturn {make('true')}\n}}\n\n")
        if f["uses_handle"]:
            out.append(f"// Borrow{n} borrows a handle another class owns; Close never releases it.\nfunc Borrow{n}(client %%CLIENT%%, handle string{opts_param}) *{n} {{\n\treturn {make('false')}\n}}\n\n")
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
            if not p["optional"]:
                ret, expr = base, (f"*f.created.{pname}" if ft.startswith("*") else f"f.created.{pname}")
                none = f"var zero {base}\n\t\treturn zero"
            elif nilable or ft.startswith("*"):
                ret, expr, none = ft, f"f.created.{pname}", "return nil"
            else:
                ret, expr, none = "*" + ft, f"ptr(f.created.{pname})", "return nil"
            out.append(f"// {self.go_field(p['name'])} is `{p['field']}` of the creator's answer (the zero value for an attached or borrowed handle).\nfunc (f *{n}) {self.go_field(p['name'])}() {ret} {{\n"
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

    def async_form(self, recv: str, go: str, params: str, args: str, rt: str, ctx: bool = False) -> str:
        fut = rt or "struct{}"
        call = f"{recv}.{go}({args})"
        body = f"return {call}" if rt else f"return struct{{}}{{}}, {call}"
        return f"// {go}Async is the async form of {go}.\nfunc ({recv[:1] if False else 'f'} *{{OWNER}}) {go}Async({params}) *Future[{fut}] {{\n\treturn spawn(func() ({fut}, error) {{ {body} }})\n}}\n\n"

    def facade_method(self, f: dict, m: dict) -> str:
        n = f["name"]
        go = pascal_words(m["name"])
        rq = m["request"] or "any"
        rs = m["response"] or "any"
        rt, expr = self.result_parts(m["response"], m["result"])
        stmts, needs_id = self.fills(m["request"], m["fixed"], f)
        if m["handlers"]:
            return self.handler_method(f, m, go, rq, rs, rt, expr, stmts, needs_id)
        sig_ret = f"(result {rt}, err error)" if rt else "(err error)"
        lines = ""
        if needs_id:
            lines += self.id_step()
        lines += "".join(f"\t{s}\n" for s in stmts if not s.startswith("request.") or True)
        if rt:
            lines += f"\tvar response {rs}\n\tif response, err = callOp[{rs}](f.client, {json.dumps(m['op'])}, request); err != nil {{\n\t\treturn\n\t}}\n\treturn {expr}, nil\n"
        else:
            lines += f"\t_, err = callOp[{rs}](f.client, {json.dumps(m['op'])}, request)\n\treturn\n"
        fut = rt or "struct{}"
        call_expr = f"f.{go}(request)"
        spawn_body = f"return {call_expr}" if rt else f"return struct{{}}{{}}, {call_expr}"
        return (doc(m["doc"] or f"{go} runs `{m['op']}`.") + f"func (f *{n}) {go}(request {rq}) {sig_ret} {{\n{lines}}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (f *{n}) {go}Async(request {rq}) *Future[{fut}] {{\n\treturn spawn(func() ({fut}, error) {{ {spawn_body} }})\n}}\n\n")

    def handler_method(self, f, m, go, rq, rs, rt, expr, stmts, needs_id) -> str:
        n = f["name"]
        engine = f.get("host_engine")
        params = "".join(f", {camel_words(h)} *ToolHandler" for h in m["handlers"])
        use = "".join(f", {camel_words(h)}" for h in m["handlers"])
        entries = ", ".join(f'{json.dumps(h)}: ' + (f"orElse({camel_words(h)}, f.engine)" if engine == h else camel_words(h)) for h in m["handlers"])
        sig_ret = f"(result {rt}, err error)" if rt else "(err error)"
        lines = ""
        if needs_id:
            lines += self.id_step()
        lines += "".join(f"\t{s}\n" for s in stmts)
        if rt:
            lines += (f"\tvar response {rs}\n\tif response, err = runHandlersAs[{rs}](ctx, f.client, {json.dumps(m['op'])}, request, map[string]*ToolHandler{{{entries}}}, allowAsync); err != nil {{\n\t\treturn\n\t}}\n\treturn {expr}, nil\n")
        else:
            lines += f"\t_, err = runHandlersAs[{rs}](ctx, f.client, {json.dumps(m['op'])}, request, map[string]*ToolHandler{{{entries}}}, allowAsync)\n\treturn\n"
        impl = go[:1].lower() + go[1:] + "Impl"
        fut = rt or "struct{}"
        spawn_body = f"return f.{impl}(ctx, request{use}, true)" if rt else f"return struct{{}}{{}}, f.{impl}(ctx, request{use}, true)"
        call = f"f.{impl}(ctx, request{use}, false)"
        return (f"func (f *{n}) {impl}(ctx context.Context, request {rq}{params}, allowAsync bool) {sig_ret} {{\n{lines}}}\n\n"
                + doc(m["doc"] or f"{go} runs `{m['op']}` with the handlers it names (each optional) and the cancellation primitive.")
                + f"func (f *{n}) {go}(ctx context.Context, request {rq}{params}) {sig_ret} {{\n\treturn {call}\n}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (f *{n}) {go}Async(ctx context.Context, request {rq}{params}) *Future[{fut}] {{\n\treturn spawn(func() ({fut}, error) {{ {spawn_body} }})\n}}\n\n")

    def callback_method(self, f: dict, c: dict) -> str:
        n = f["name"]
        go = pascal_words(c["name"])
        rq = c["request"]
        rs = c["response"] or "any"
        rt, expr = self.result_parts(c["response"], c["result"])
        stmts, needs_id = self.fills(rq, {}, f)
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
            primary = f"namesOf(request.{self.mname(rq, by)})" if by and self.has_key(rq, by) else "nil"
            if primary != "nil" and self.rty(self.member(rq, by)["type"]) != "string":
                raise SystemExit(f"{rq}.{by} must be a string")
            reg = f"\trequest.{self.mname(rq, reg_field)} = registeredNames({primary}, {reserved_map})\n"
        sig_ret = f"(result {rt}, err error)" if rt else "(err error)"
        lines = self.id_step() if needs_id else ""
        lines += "".join(f"\t{s}\n" for s in stmts) + reg
        call = f"runEntryAs[{rs}](ctx, f.client, {json.dumps(completion)}, request, handler.route(), routeMap({reserved_map}), allowAsync, 0)"
        if rt:
            lines += f"\tvar response {rs}\n\tif response, err = {call}; err != nil {{\n\t\treturn\n\t}}\n\treturn {expr}, nil\n"
        else:
            lines += f"\t_, err = {call}\n\treturn\n"
        impl = go[:1].lower() + go[1:] + "Impl"
        fut = rt or "struct{}"
        spawn_body = f"return f.{impl}(ctx, request, handler{use}, true)" if rt else f"return struct{{}}{{}}, f.{impl}(ctx, request, handler{use}, true)"
        return (f"func (f *{n}) {impl}(ctx context.Context, request {rq}, handler ToolHandler{params}, allowAsync bool) {sig_ret} {{\n{lines}}}\n\n"
                + doc(f"{go} runs the host callback entry point `{c['entry']}`: the request, the host handler that serves every callback and the cancellation primitive.")
                + f"func (f *{n}) {go}(ctx context.Context, request {rq}, handler ToolHandler{params}) {sig_ret} {{\n\treturn f.{impl}(ctx, request, handler{use}, false)\n}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (f *{n}) {go}Async(ctx context.Context, request {rq}, handler ToolHandler{params}) *Future[{fut}] {{\n\treturn spawn(func() ({fut}, error) {{ {spawn_body} }})\n}}\n\n")

    def dynamic_method(self, f: dict, m: dict) -> str:
        n = f["name"]
        go = pascal_words(m["name"])
        rq = m["request"]
        rs = m["response"] or "any"
        rt, expr = self.result_parts(m["response"], m["result"])
        stmts, needs_id = self.fills(rq, {}, f)
        sig_ret = f"(result {rt}, err error)" if rt else "(err error)"
        lines = self.id_step() if needs_id else ""
        lines += "".join(f"\t{s}\n" for s in stmts)
        call = f"runHandlersAs[{rs}](ctx, f.client, {json.dumps(m['op'])}, request, pointers(handlers), allowAsync)"
        if rt:
            lines += f"\tvar response {rs}\n\tif response, err = {call}; err != nil {{\n\t\treturn\n\t}}\n\treturn {expr}, nil\n"
        else:
            lines += f"\t_, err = {call}\n\treturn\n"
        impl = go[:1].lower() + go[1:] + "Impl"
        fut = rt or "struct{}"
        spawn_body = f"return f.{impl}(ctx, request, handlers, true)" if rt else f"return struct{{}}{{}}, f.{impl}(ctx, request, handlers, true)"
        return (f"func (f *{n}) {impl}(ctx context.Context, request {rq}, handlers map[string]ToolHandler, allowAsync bool) {sig_ret} {{\n{lines}}}\n\n"
                + doc(f"{go} runs `{m['op']}` with one host handler per registered name (the names `register` answered).")
                + f"func (f *{n}) {go}(ctx context.Context, request {rq}, handlers map[string]ToolHandler) {sig_ret} {{\n\treturn f.{impl}(ctx, request, handlers, false)\n}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (f *{n}) {go}Async(ctx context.Context, request {rq}, handlers map[string]ToolHandler) *Future[{fut}] {{\n\treturn spawn(func() ({fut}, error) {{ {spawn_body} }})\n}}\n\n")

    def graph_methods(self, f: dict) -> str:
        n = f["name"]
        g = f["graph"]
        rq, rs = g["run_request"], g["run_response"]
        vrq, vrs = g["validate_request"], g["validate_response"]
        stmts, needs_id = self.fills(rq, {}, f)
        vstmts, vneeds_id = self.fills(vrq, {}, f)
        reg = self.mname(rq, "registered_handlers")
        completion = self.d["entries"][g["run_entry"].removeprefix("ish_ffi_")]["completion_entry"] or g["run_entry"] + "_completion"
        vlines = (self.id_step() if vneeds_id else "") + "".join(f"\t{s}\n" for s in vstmts)
        lines = (self.id_step() if needs_id else "") + "".join(f"\t{s}\n" for s in stmts)
        return (f"// ValidateGraph validates a graph definition or a graph builder handle (`{g['validate_op']}`).\nfunc (f *{n}) ValidateGraph(request {vrq}) (result {vrs}, err error) {{\n{vlines}"
                f"\treturn callOp[{vrs}](f.client, {json.dumps(g['validate_op'])}, request)\n}}\n\n"
                f"// ValidateGraphAsync is the async form of ValidateGraph.\nfunc (f *{n}) ValidateGraphAsync(request {vrq}) *Future[{vrs}] {{\n\treturn spawn(func() ({vrs}, error) {{ return f.ValidateGraph(request) }})\n}}\n\n"
                f"func (f *{n}) runGraphImpl(ctx context.Context, request {rq}, handlers map[string]ToolHandler, fallback *ToolHandler, allowAsync bool) (result {rs}, err error) {{\n{lines}"
                f"\trequest.{reg} = graphNames(handlers, fallback)\n\treturn runEntryAs[{rs}](ctx, f.client, {json.dumps(completion)}, request, routeOf(fallback), routeMap(pointers(handlers)), allowAsync, 0)\n}}\n\n"
                f"// RunGraph runs the graph with one step handler per node handler name, an optional fallback handler and the cancellation primitive.\nfunc (f *{n}) RunGraph(ctx context.Context, request {rq}, handlers map[string]ToolHandler, fallback *ToolHandler) ({rs}, error) {{\n\treturn f.runGraphImpl(ctx, request, handlers, fallback, false)\n}}\n\n"
                f"// RunGraphAsync is the async form of RunGraph.\nfunc (f *{n}) RunGraphAsync(ctx context.Context, request {rq}, handlers map[string]ToolHandler, fallback *ToolHandler) *Future[{rs}] {{\n\treturn spawn(func() ({rs}, error) {{ return f.runGraphImpl(ctx, request, handlers, fallback, true) }})\n}}\n\n")

    def facades_go(self) -> str:
        head = (BANNER + '\npackage ish\n\nimport (\n\t"context"\n)\n\nvar _ context.Context\n\n')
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
            stmts, needs_id = self.fills(m["request"], {}, owner, recv="e")
            sig_ret = f"(result {rt}, err error)" if rt else "(err error)"
            lines = (self.id_step("e") if needs_id else "") + "".join(f"\t{s}\n" for s in stmts)
            if rt:
                lines += f"\tvar response {rs}\n\tif response, err = callOp[{rs}](e.client, {json.dumps(m['op'])}, request); err != nil {{\n\t\treturn\n\t}}\n\treturn {expr}, nil\n"
            else:
                lines += f"\t_, err = callOp[{rs}](e.client, {json.dumps(m['op'])}, request)\n\treturn\n"
            fut = rt or "struct{}"
            body = f"return e.{go}(request)" if rt else f"return struct{{}}{{}}, e.{go}(request)"
            methods.append(doc(m["doc"] or f"{go} runs `{m['op']}`.") + f"func (e *{n}) {go}(request {rq}) {sig_ret} {{\n{lines}}}\n\n"
                           f"// {go}Async is the async form of {go}.\nfunc (e *{n}) {go}Async(request {rq}) *Future[{fut}] {{\n\treturn spawn(func() ({fut}, error) {{ {body} }})\n}}\n\n")
        fixed = ""
        if h.get("fixed"):
            fixed = f"\tif err := checkFixed(handlers, []string{{{', '.join(json.dumps(x) for x in h['fixed'])}}}); err != nil {{\n\t\treturn nil, err\n\t}}\n"
        unlisted = ", ".join(json.dumps(x) for x in h.get("unlisted", []))
        names_assign = f"\trequest.{self.go_field(names_field['name'])} = handlerNames[{names_ty}](handlers, {unlisted})\n"
        native_name = pascal_words(c["entry"].removeprefix("ish_ffi_").removesuffix("_completion"))
        handle_get = (f"\thandle, err := required(response.{hname}, \"the open call answered no handle\")\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n" if optional
                      else f"\thandle := response.{hname}\n")
        return (doc(c["doc"]) + f"type {n} struct {{\n\tclient %%CLIENT%%\n\thandle *handleCell\n\topened {creator_resp}\n}}\n\n"
                f"// Opened is the open call's answer, as Rust gave it.\nfunc (e *{n}) Opened() {creator_resp} {{\n\treturn e.opened\n}}\n\n"
                f"// HandleID is the handle of the opened object.\nfunc (e *{n}) HandleID() (string, error) {{\n\treturn e.handle.id()\n}}\n\n"
                f"// Close releases the handle (`handle.close`); Rust ends the host session with its closed notice. Idempotent.\nfunc (e *{n}) Close() error {{\n\treturn e.handle.close()\n}}\n\n"
                f"// CloseAsync is the async form of Close.\nfunc (e *{n}) CloseAsync() *Future[struct{{}}] {{\n\treturn spawn(func() (struct{{}}, error) {{ return struct{{}}{{}}, e.Close() }})\n}}\n\n"
                + "".join(methods) +
                f"// {c['open'] and pascal_words(c['open'])} opens the object. {c['doc']} The handlers' names are the request's `{h['names_field']}`.\n"
                f"func (c %%CLIENT%%) {pascal_words(c['open'])}(request {c['request']}, handlers map[string]ToolHandler) (*{n}, error) {{\n{fixed}{names_assign}"
                f"\tsession := newSession(context.Background(), nil, toolTable(handlers), true, []string{{{json.dumps(c['close_notice'])}}})\n"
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
        handle_get = (f"\thandle, err := required(response.{hname}, \"the open call answered no handle\")\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n" if optional
                      else f"\thandle := response.{hname}\n")
        go = pascal_words(c["open"])
        return (f"// {go} opens a persistence store whose records the host stores. {c['doc']}\n"
                f"func (c %%CLIENT%%) {go}(request {rq}, storage StorageHandler, storageClose *StorageCloseHandler) (*{c['returns_facade']}, error) {{\n"
                f"\tsession := newSession(context.Background(), map[string]route{{\"__ish_storage\": storage.route()}}, nil, true, []string{{{json.dumps(c['close_notice'])}}})\n"
                f"\tsession.setOnClosed(closeAction(storageClose))\n"
                f"\tresponse, err := openOn[{resp}](c, native.Loaded().{native_name}, request, session)\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n{handle_get}"
                f"\treturn Attach{c['returns_facade']}(c, handle), nil\n}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (c %%CLIENT%%) {go}Async(request {rq}, storage StorageHandler, storageClose *StorageCloseHandler) *Future[*{c['returns_facade']}] {{\n"
                f"\treturn spawn(func() (*{c['returns_facade']}, error) {{ return c.{go}(request, storage, storageClose) }})\n}}\n\n")

    def agent_go(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        mask_rows = "".join(f"\t\taddRoute(routes, {json.dumps(f['callback'])}, {f['mask']}, handlers.{pascal_words(f['name'])}) |\n" for f in ah["fields"] if f.get("mask"))
        classes = "".join(self.entry_class_go(c) for c in self.d["entry_classes"])
        adv = "AgentStreamAdvanceResponse"
        event = self.member(adv, "event")
        event_ty, _ = self.field_ty(self.T[adv], event)
        if event_ty != "*map[string]any":
            raise SystemExit(f"stream event type {event_ty}")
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
	"context"
	"iter"
	"runtime"
	"sync/atomic"

	"github.com/ish-harness/ish-harness/sdks/go/native"
)

var _ = native.Loaded

type composeReply struct {
	PrimitiveOrder []string       `json:"primitive_order"`
	Request        map[string]any `json:"request"`
}

// composeAgent reports the handlers' facts to `agent.request.compose` and builds the table of handlers Rust's answer names.
func (c %%CLIENT%%) composeAgent(request AgentRunRequest, handlers AgentHandlers) (map[string]any, map[string]route, uint32, error) {
	primitives, table := hostPrimitives(handlers)
	host, err := hostFacts(request, handlers, primitives)
	if err != nil {
		return nil, nil, 0, err
	}
	reply, err := callOp[composeReply](c, "agent.request.compose", map[string]any{"request": request, "host": host})
	if err != nil {
		return nil, nil, 0, err
	}
	routes, mask := agentRoutes(handlers, reply.PrimitiveOrder, table)
	return reply.Request, routes, mask, nil
}

func hostPrimitives(handlers AgentHandlers) ([]any, []ToolHandler) {
	primitives, table := []any{}, []ToolHandler{}
	for _, tool := range handlers.Tools {
		primitives = append(primitives, map[string]any{"kind": "tool", "name": tool.Descriptor.Name, "has_executor": true, "descriptor": tool.Descriptor})
		table = append(table, tool.Handler)
	}
	for _, workflow := range handlers.Workflows {
		primitives = append(primitives, map[string]any{"kind": "workflow", "name": workflow.Descriptor.Name, "has_executor": true, "descriptor": workflow.Descriptor})
		table = append(table, workflow.Handler)
	}
	for _, subagent := range handlers.HostSubagents {
		primitives = append(primitives, map[string]any{"kind": "host_subagent", "name": subagent.Descriptor.Name, "has_executor": true, "descriptor": subagent.Descriptor})
		table = append(table, subagent.Handler)
	}
	return primitives, table
}

func hostFacts(request AgentRunRequest, handlers AgentHandlers, primitives []any) (map[string]any, error) {
	host := map[string]any{"primitives": primitives}
	if len(handlers.HostPersistence) > 0 {
		host["persistence_hooks"] = sortedKeys(handlers.HostPersistence)
	}
	if arguments := modelArguments(request, handlers); len(arguments) > 0 {
		host["model_arguments"], host["model_provider_options"] = arguments, request.Model
	}
	return host, nil
}

func modelArguments(request AgentRunRequest, handlers AgentHandlers) []any {
	arguments := []any{}
	for field, given := range map[string]bool{"model_provider": handlers.Model != nil, "draft_model_provider": handlers.DraftModel != nil} {
		arguments = appendIf(arguments, given, map[string]any{"field": field, "host_provider": true, "config": request.Model != nil})
	}
	return arguments
}

func agentRoutes(handlers AgentHandlers, order []string, table []ToolHandler) (map[string]route, uint32) {
	routes := map[string]route{}
	tools, subagents := splitTable(order, table, len(handlers.Tools)+len(handlers.Workflows))
	for name, handler := range tools {
		routes[name] = handler.route()
	}
	addSelected(routes, "__ish_host_subagent", subagents, "subagent_name", "subagent")
	addSelected(routes, "__ish_host_persistence", handlers.HostPersistence, "hook", "host_persistence")
	return routes, agentMask(routes, handlers)
}

func agentMask(routes map[string]route, handlers AgentHandlers) uint32 {
	return (
''' + mask_rows + '''		0)
}

func (c %%CLIENT%%) runAgent(ctx context.Context, request AgentRunRequest, handlers AgentHandlers, allowAsync bool) (AgentRunResponse, error) {
	if err := c.requireOpen(); err != nil {
		return AgentRunResponse{}, err
	}
	composed, routes, mask, err := c.composeAgent(request, handlers)
	if err != nil {
		return AgentRunResponse{}, err
	}
	return runEntryAs[AgentRunResponse](ctx, c, "ish_ffi_agent_run_completion_v2", composed, nil, routes, allowAsync, mask)
}

// AgentRun runs the agent (`agent.run`): the request, the handlers and the cancellation primitive.
func (c %%CLIENT%%) AgentRun(ctx context.Context, request AgentRunRequest, handlers AgentHandlers) (AgentRunResponse, error) {
	return c.runAgent(ctx, request, handlers, false)
}

// AgentRunAsync is the async form of AgentRun.
func (c %%CLIENT%%) AgentRunAsync(ctx context.Context, request AgentRunRequest, handlers AgentHandlers) *Future[AgentRunResponse] {
	return spawn(func() (AgentRunResponse, error) { return c.runAgent(ctx, request, handlers, true) })
}

func (c %%CLIENT%%) openStream(ctx context.Context, request AgentRunRequest, handlers AgentHandlers, allowAsync bool) (*AgentStream, error) {
	if err := c.requireOpen(); err != nil {
		return nil, err
	}
	opened, err := callOp[AgentStreamOpenResponse](c, "agent.stream.open", AgentStreamOpenRequest{})
	if err != nil {
		return nil, err
	}
	return c.startStream(ctx, ''' + opened_stream + ''', request, handlers, allowAsync)
}

func (c %%CLIENT%%) startStream(ctx context.Context, id string, request AgentRunRequest, handlers AgentHandlers, allowAsync bool) (*AgentStream, error) {
	composed, routes, mask, err := c.composeAgent(request, handlers)
	if err != nil {
		return nil, err
	}
	composed["stream_handle"] = id
	payload, err := encode(composed)
	if err != nil {
		return nil, err
	}
	return c.launchStream(ctx, id, payload, newSession(ctx, routes, nil, allowAsync, nil), mask)
}

func (c %%CLIENT%%) launchStream(ctx context.Context, id, payload string, session *session, mask uint32) (*AgentStream, error) {
	token := newToken(ctx)
	if err := spawnEntry("ish_ffi_agent_run_completion_v2", payload, session, token, mask); err != nil {
		token.release()
		return nil, err
	}
	stream := &AgentStream{client: c, stream: newSubjectCell(id, true, "", "stream"), session: session, token: token}
	runtime.AddCleanup(stream, releaseToken, token)
	return stream, nil
}

func releaseToken(token *nativeToken) { token.release() }

// AgentStream starts an agent stream (`agent.stream.open` and the run entry point); the run starts with the first pull.
func (c %%CLIENT%%) AgentStream(ctx context.Context, request AgentRunRequest, handlers AgentHandlers) (*AgentStream, error) {
	return c.openStream(ctx, request, handlers, false)
}

// AgentStreamAsync is the async form of AgentStream.
func (c %%CLIENT%%) AgentStreamAsync(ctx context.Context, request AgentRunRequest, handlers AgentHandlers) *Future[*AgentStream] {
	return spawn(func() (*AgentStream, error) { return c.openStream(ctx, request, handlers, true) })
}

// AgentStream is one Rust pull stream of an agent run: synchronous iteration (All), asynchronous iteration (NextAsync),
// Result and Close.
type AgentStream struct {
	client  %%CLIENT%%
	stream  *handleCell
	session *session
	token   *nativeToken
	ended   atomic.Bool
}

type streamResult struct {
	Result *AgentRunResponse `json:"result"`
}

// Next takes the next event; nil at the end (`agent.stream.advance`).
func (s *AgentStream) Next() (map[string]any, error) {
	id, err := s.stream.id()
	if err != nil {
		return nil, err
	}
	response, err := callOp[AgentStreamAdvanceResponse](s.client, "agent.stream.advance", AgentStreamAdvanceRequest{''' + stream_id("AgentStreamAdvanceRequest") + ''': ptr(id)})
	if err != nil {
		return nil, err
	}
	s.ended.Store(response.''' + self.go_field(event["name"]) + ''' == nil)
	if response.''' + self.go_field(event["name"]) + ''' == nil {
		return nil, nil
	}
	return *response.''' + self.go_field(event["name"]) + ''', nil
}

// NextAsync is the async form of Next.
func (s *AgentStream) NextAsync() *Future[map[string]any] {
	return spawn(s.Next)
}

// Iter iterates the events of the stream until its end or its first error (pulling each with Next).
func (s *AgentStream) Iter() iter.Seq2[map[string]any, error] {
	return func(yield func(map[string]any, error) bool) {
		for !s.ended.Load() {
			event, err := s.Next()
			if !deliver(yield, event, err) {
				return
			}
		}
	}
}

// AIter is Iter over the async form: each event is pulled with NextAsync.
func (s *AgentStream) AIter() iter.Seq2[map[string]any, error] {
	return func(yield func(map[string]any, error) bool) {
		for !s.ended.Load() {
			event, err := s.NextAsync().Wait()
			if !deliver(yield, event, err) {
				return
			}
		}
	}
}

func deliver(yield func(map[string]any, error) bool, event map[string]any, err error) bool {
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
	return response.Result, err
}

// ResultAsync is the async form of Result.
func (s *AgentStream) ResultAsync() *Future[*AgentRunResponse] {
	return spawn(s.Result)
}

func (s *AgentStream) stop() error {
	id, err := s.stream.id()
	if err != nil {
		return nil
	}
	_, err = callOp[AgentStreamCloseResponse](s.client, "agent.stream.close", AgentStreamCloseRequest{''' + stream_id("AgentStreamCloseRequest") + ''': ptr(id)})
	return err
}

// Close stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent.
func (s *AgentStream) Close() error {
	if err := s.stop(); err != nil {
		return err
	}
	s.token.release()
	return s.stream.close()
}

// CloseAsync is the async form of Close.
func (s *AgentStream) CloseAsync() *Future[struct{}] {
	return spawn(func() (struct{}, error) { return struct{}{}, s.Close() })
}

''' + classes + self.connector_go())
