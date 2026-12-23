"""Go emission of the agent: `Agent` (a value: Run, Stream, Validate, each in its short, With and Async forms), the host functions it reports to Rust, and `AgentStream`.

A run lays the agent, the per-run request and the prompt over each other through Rust (`agent.request.layer`), reports the host functions the agent carries to
`agent.request.compose` and runs what Rust returns. The SDK never builds, merges, defaults or validates a request member itself."""

from __future__ import annotations

import json

from go_native import retained_entries
from go_util import BANNER, camel_words, doc, pascal_words

MODULE = "github.com/ish-harness/ish-harness/sdks/go"


COMPOSE_HEAD = '''type composeReply struct {
	HostMembers []struct {
		Member string `json:"member"`
		Layer  int    `json:"layer"`
	} `json:"host_members"`
	HostPrimitives []struct {
		Name   string `json:"name"`
		Member string `json:"member"`
		Layer  int    `json:"layer"`
		Index  int    `json:"index"`
	} `json:"host_primitives"`
	Request json.RawMessage `json:"request"`
}

// hostLayer is the host members one layer (the agent's own, or the run's own) carries: the facts reported to `agent.request.compose`, and the routes
// that serve each member. A layer reports every member it carries; Rust chooses the layer that serves each member.
type hostLayer struct {
	members []any
	tables  map[string][]core.Route
	routes  map[string]core.Route
}

// hostCallback is the reserved callback name a function member is served under and the bit that names it to Rust.
type hostCallback struct {
	name string
	mask uint32
}

// hostFunctions is the host functions of the layers of a call: the agent's own (layer 0) and, for a run, the run's own (layer 1).
type hostFunctions struct {
	layers []hostLayer
}

func newHostLayer() hostLayer {
	return hostLayer{members: []any{}, tables: map[string][]core.Route{}, routes: map[string]core.Route{}}
}

'''

COMPOSE_TAIL = '''// layer lays the agent, the run's request and the prompt over each other through Rust (`agent.request.layer`).
func (a Agent) layered(prompt string, options types.AgentRunRequest) (any, error) {
	definition, err := core.OwnMembers(a, a.objects)
	if err != nil {
		return nil, err
	}
	run, err := core.OwnMembers(options, func() (map[string]any, error) { return optionObjects(options) })
	if err != nil {
		return nil, err
	}
	return core.Layer(definition, run, map[string]any{PROMPT_KEY: prompt})
}

// compose lays the agent, the run's request and the prompt over each other through Rust (`agent.request.layer`), reports the host functions of both layers
// to `agent.request.compose`, and returns the request Rust composed, the routes serving the host functions Rust chose and their handler mask.
func (a Agent) compose(prompt string, options types.AgentRunRequest) (json.RawMessage, map[string]core.Route, uint32, error) {
	layered, err := a.layered(prompt, options)
	if err != nil {
		return nil, nil, 0, err
	}
	return composeLayers(layered, a.hosts(), runHosts(options))
}

// composeLayers reports the host functions of the layers to `agent.request.compose`: the request Rust composed, the routes serving the functions Rust chose
// and their handler mask.
func composeLayers(layered any, layers ...hostLayer) (json.RawMessage, map[string]core.Route, uint32, error) {
	h := hostFunctions{layers: layers}
	facts := []any{}
	for _, layer := range layers {
		facts = append(facts, map[string]any{"members": layer.members})
	}
	reply, err := core.Call[composeReply]("agent.request.compose", map[string]any{"request": layered, "host": map[string]any{"layers": facts}})
	if err != nil {
		return nil, nil, 0, err
	}
	routes, mask := h.serve(reply)
	return reply.Request, routes, mask, nil
}

// composeOwn composes the agent as a run does, without a prompt or run options.
func (a Agent) composeOwn() (json.RawMessage, map[string]core.Route, uint32, error) {
	own, err := core.OwnMembers(a, a.objects)
	if err != nil {
		return nil, nil, 0, err
	}
	layered, err := core.Layer(own)
	if err != nil {
		return nil, nil, 0, err
	}
	return composeLayers(layered, a.hosts())
}

// openHost opens the functions of the composed agent (`SESSIONS_ENTRY`) for the sessions of one call: the members that
// carry the agent and its functions in the call's request, and the handle the call closes when it ends. Rust calls the functions until its closed notice.
func (a Agent) openHost() (map[string]any, *core.HandleCell, error) {
	request, routes, mask, err := a.composeOwn()
	if err != nil {
		return nil, nil, err
	}
	library, err := core.LoadedLibrary()
	if err != nil {
		return nil, nil, err
	}
	session := core.NewSession(nil, routes, nil, true, []string{SESSIONS_NOTICE})
	raw, err := core.OpenOn[core.Raw](library.SESSIONS_METHOD, map[string]any{"handlers": mask}, session)
	id, err := core.Created(raw, err, nil, "handle")
	if err != nil {
		return nil, nil, err
	}
	return map[string]any{SESSIONS_MEMBERS: request, SESSIONS_HOST: id}, core.NewHandleCell(id, true, "Agent"), nil
}

// serve is the routes of the run once Rust chose the layer of each host member: a function or hook member is served under its callback name, a tool or a
// workflow under its name, a subagent through the one callback that selects it by name.
func (h *hostFunctions) serve(reply composeReply) (map[string]core.Route, uint32) {
	routes := map[string]core.Route{}
	mask := h.serveMembers(reply, routes)
	hosted := h.servePrimitives(reply, routes)
	_ = core.Offer(routes, nil, []core.Offered{{Name: SUBAGENT_CALLBACK, Given: core.Set(hosted), Route: core.SelectedHosted(hosted, SUBAGENT_SELECT, "subagent")}})
	return routes, mask
}

// serveMembers adds the route of each function or hook member Rust chose, under its callback name, and returns the handler mask of those members.
func (h *hostFunctions) serveMembers(reply composeReply, routes map[string]core.Route) uint32 {
	var mask uint32
	for _, chosen := range reply.HostMembers {
		if route, ok := h.layers[chosen.Layer].routes[chosen.Member]; ok {
			routes[hostCallbacks[chosen.Member].name] = route
			mask |= hostCallbacks[chosen.Member].mask
		}
	}
	return mask
}

// servePrimitives adds the route of each tool and workflow Rust named, under its name, and returns the host subagents Rust named by name.
func (h *hostFunctions) servePrimitives(reply composeReply, routes map[string]core.Route) map[string]core.Route {
	hosted := map[string]core.Route{}
	for _, chosen := range reply.HostPrimitives {
		route := h.layers[chosen.Layer].tables[chosen.Member][chosen.Index]
		if chosen.Member == SUBAGENT_MEMBER {
			hosted[chosen.Name] = route
		} else {
			routes[chosen.Name] = route
		}
	}
	return hosted
}

'''


class AgentMixin:
    def agent_class(self) -> dict:
        return self.classes()["Agent"]

    def agent_runtime(self) -> dict:
        return self.d["runtime"]["agent"]

    def agent_member(self, name: str) -> dict | None:
        return next((m for m in self.agent_class()["members"] if m["name"] == name), None)

    def run_method(self, name: str) -> dict:
        return next(m for m in self.agent_class()["methods"] if m["name"] == name)

    # ---- object members: their handle ids ----
    def ids_func_go(self, func: str, receiver_type: str, members: list[dict]) -> str:
        """`func (o T) objects() (map[string]any, error)`: the handle id of every object member that is set, under its wire key."""
        lines = []
        for m in members:
            h = m.get("handle")
            if not h:
                continue
            field = f"o.{pascal_words(m['name'])}"
            add = "Objects" if h.get("list") else "Object"
            lines.append(f"\tcore.{add}(objects, {json.dumps(m['key'])}, {field}, {self.handle_getter(h['class'], receiver_type.startswith('types.'))})\n")
        return (f"// objects is the handle id of every object member of the {receiver_type} that is set, under its wire key (an object that has no handle yet creates it).\n"
                f"func (o {receiver_type}) objects() (map[string]any, error) {{\n\tobjects := core.NewExtra()\n{''.join(lines)}\treturn objects.Done()\n}}\n\n")

    @staticmethod
    def handle_getter(cls: str, interface: bool) -> str:
        """The method expression answering the handle id of an object member: of the class itself, or of its interface in core (a member of a types struct)."""
        return f"core.{cls}.{cls}Handle" if interface else f"(*{cls}).{cls}Handle"

    # ---- host functions ----
    def agent_host_methods(self) -> tuple[str, str, str]:
        """The methods of `hostLayer` that collect the host functions one layer carries, one per runtime member (primitives: tools, workflows,
        subagents; persistence hooks; callbacks), the functions building the agent's layer and the run's layer with them, and the table of
        the reserved callback each function member is served under."""
        methods, own, run, callbacks = [], [], [], []
        for member in self.agent_runtime()["members"]:
            name = member["name"]
            field = pascal_words(name)
            kind = member["kind"]
            if kind in ("tools", "subagents"):
                ty, body = f"[]{member['item']}", self.primitive_block(member)
            elif kind == "functions_by_name":
                fn = self.function_ty(member["signature"], "types.")
                ty, body = f"map[string]{fn}", (
                    f"\tl.members = append(l.members, map[string]any{{\"member\": {json.dumps(name)}, {json.dumps(member['fact_field'])}: core.Names(value)}})\n"
                    f"\tl.routes[{json.dumps(name)}] = core.SelectedRoute(value, func(hook {fn}) core.Route {{\n"
                    f"\t\treturn {self.function_route(member['signature'], 'hook')}\n\t}}, {json.dumps(member['select'])}, \"host_persistence\")\n")
                callbacks.append(f"\t{json.dumps(name)}: {{{json.dumps(member['callback'])}, 0}},\n")
            elif kind == "function":
                ty, body = self.function_ty(member["signature"], "types."), self.callback_block(member)
                callbacks.append(f"\t{json.dumps(name)}: {{{json.dumps(member['callback'])}, {member['mask']}}},\n")
            else:
                continue
            methods.append(f"// add{field} collects the {name} the layer carries (a member the layer does not set is not carried).\n"
                           f"func (l *hostLayer) add{field}(value {ty}) {{\n\tif !core.Set(value) {{\n\t\treturn\n\t}}\n{body}}}\n\n")
            own.append(f"\tl.add{field}(a.{field})\n")
            run.append(f"\tl.add{field}(options.{field})\n")
        table = "// hostCallbacks is the reserved callback name each function member is served under, and the bit that names it to Rust.\nvar hostCallbacks = map[string]hostCallback{\n" + "".join(callbacks) + "}\n\n"
        layers = ("// hosts is the host functions the agent carries.\nfunc (a Agent) hosts() hostLayer {\n\tl := newHostLayer()\n" + "".join(own) + "\treturn l\n}\n\n"
                  "// runHosts is the host functions the options of a run carry.\nfunc runHosts(options types.AgentRunRequest) hostLayer {\n\tl := newHostLayer()\n" + "".join(run) + "\treturn l\n}\n\n")
        return "".join(methods), layers, table

    def primitive_block(self, member: dict) -> str:
        fact = member["fact"]
        name = json.dumps(member["name"])
        return (f"\tprimitives := []any{{}}\n\troutes := []core.Route{{}}\n\tfor _, item := range value {{\n"
                f"\t\tprimitive := map[string]any{{\"kind\": {json.dumps(fact)}, \"has_executor\": item.Function != nil, \"descriptor\": item}}\n"
                f"\t\tcore.SetMember(primitive, \"name\", {self.item_name()})\n\t\tprimitives = append(primitives, primitive)\n"
                f"\t\troutes = append(routes, core.FunctionRoute(item.Function, item.IsAsync))\n\t}}\n"
                f"\tl.members = append(l.members, map[string]any{{\"member\": {name}, \"primitives\": primitives}})\n\tl.tables[{name}] = routes\n")

    def callback_block(self, member: dict) -> str:
        sig = member["signature"]
        asynchronous = bool(member.get("async_function"))
        route = self.function_route(sig, "value", asynchronous)
        name = json.dumps(member["name"])
        extra = ""
        if member["handler_kind"] == "model":
            provider = "draft_model_provider" if "draft" in member["name"] else "model_provider"
            extra = f", \"model_arguments\": []any{{map[string]any{{\"field\": {json.dumps(provider)}, \"host_provider\": true}}}}"
        return f"\tl.members = append(l.members, map[string]any{{\"member\": {name}{extra}}})\n\tl.routes[{name}] = {route}\n"

    def function_route(self, signature: str, expr: str, asynchronous: bool = False) -> str:
        fn = self.d["runtime"]["functions"]["kinds"][signature]
        params = fn["params"]
        wants_cancel = any(p["type"].get("k") == "cancellation" for p in params)
        wants_chunks = any(p["type"].get("k") == "chunk_sink" for p in params)
        request = next((p for p in params if p["type"].get("k") not in ("cancellation", "chunk_sink")), None)
        arg_ty = self.qualify(self.rty(request["type"])) if request else None
        args = ", ".join(x for x in ("input" if request else "", "core.NewChunks(id)" if wants_chunks else "", "cancellation" if wants_cancel else "") if x)
        call = f"{expr}({args})"
        returns = fn.get("returns")
        result = f"core.Done({call})" if returns else f"core.Done(nil, {call})"
        if asynchronous:
            result = f"core.Later(func() (any, error) {{ return {call} }})" if returns else f"core.Later(func() (any, error) {{ return nil, {call} }})"
        head = "func(_ string, raw []byte, id uint64, cancellation *core.Cancellation) core.Work {\n\t\t"
        if request:
            if self.kind_of(request["type"]) == "union":
                union = self.d["types"][request["type"]["name"]]
                rows = "".join(f"\"{v}\": func(raw []byte) ({arg_ty}, error) {{ return core.DecodeAs[types.{v}](raw) }}, " for v in union["variants"])
                decode = (f"func(raw []byte) ({arg_ty}, error) {{ return core.DecodeRustVariant({json.dumps(union['name'])}, raw, "
                          f"map[string]func([]byte) ({arg_ty}, error){{{rows}}}) }}")  # the `types` package's decoder is private: this package reads the union by its own variants
                return f"{head}return core.DecodeWith(raw, {decode}, func(input {arg_ty}) core.Work {{ return {result} }})\n\t}}"
            return f"{head}return core.DecodeThen(raw, func(input {arg_ty}) core.Work {{ return {result} }})\n\t}}"
        return f"{head}return {result}\n\t}}"

    # ---- the agent ----
    def agent_value_go(self) -> str:
        c = self.agent_class()
        run = self.run_method("run")
        out = [self.class_struct_go(c)]
        out.append(self.ids_func_go("objects", "Agent", c["members"]))
        out.append(self.ids_func_go("objects", "types.AgentRunRequest", run["options"]["members"]).replace("func (o types.AgentRunRequest) objects()", "func optionObjects(o types.AgentRunRequest)"))
        out.append(self.compose_go())
        for m in c["methods"]:
            if m["call"]["kind"] in ("agent_run", "agent_stream"):
                out.append(self.agent_call_go(m))
            else:
                out.append(self.method_go(c, m))
        return "".join(out)

    def compose_go(self) -> str:
        methods, layers, table = self.agent_host_methods()
        sessions = self.agent_runtime()["sessions"]
        members_key = self.run_method("start_session")["call"]["members_key"]
        subagents = next(m for m in self.agent_runtime()["members"] if m["kind"] == "subagents")
        prompt_key = json.dumps(self.run_method("run")["call"].get("prompt_key", "user_prompt"))
        return (COMPOSE_HEAD + methods + layers + table
                + COMPOSE_TAIL.replace("SUBAGENT_CALLBACK", json.dumps(subagents["callback"])).replace("SUBAGENT_SELECT", json.dumps(subagents["select"]))
                .replace("SUBAGENT_MEMBER", json.dumps(subagents["name"]))
                .replace("PROMPT_KEY", prompt_key).replace("SESSIONS_ENTRY", sessions["entry"]).replace("SESSIONS_NOTICE", json.dumps(sessions["closed_notice"]))
                .replace("SESSIONS_METHOD", retained_entries(self.d)[sessions["entry"]]).replace("SESSIONS_MEMBERS", json.dumps(members_key))
                .replace("SESSIONS_HOST", json.dumps(sessions["host_key"])))

    def agent_call_go(self, m: dict) -> str:
        name = m["name"]
        go = pascal_words(name)
        entry = m["call"]["entry"]
        with_options = True
        result = "types.AgentRunResponse" if name == "run" else "*AgentStream"
        impl = f"{name}Impl"
        docs = doc(m.get("doc") or f"{go} runs the agent on the prompt.")
        keep = "\tdefer core.KeepAlive(a, options)\n"  # the agent and what it borrows stay reachable for the whole run
        if name == "run":
            body = (keep + f"\tpayload, routes, mask, err := a.compose(prompt, options)\n\tif err != nil {{\n\t\treturn result, err\n\t}}\n"
                    f"\treturn core.RunEntryAs[types.AgentRunResponse](options.Cancellation, {json.dumps(entry)}, payload, nil, routes, allowAsync, mask)\n")
        else:
            body = (keep + f"\tpayload, routes, mask, err := a.compose(prompt, options)\n\tif err != nil {{\n\t\treturn result, err\n\t}}\n"
                    f"\treturn openStream(payload, routes, mask, options.Cancellation, allowAsync, {json.dumps(self.agent_runtime()['run']['entry'])})\n")
        out = [f"func (a Agent) {impl}(prompt string, options types.AgentRunRequest, allowAsync bool) (result {result}, err error) {{\n{body}}}\n\n"]
        out.append(docs + f"func (a Agent) {go}(prompt string) (result {result}, err error) {{\n\treturn a.{impl}(prompt, types.AgentRunRequest{{}}, false)\n}}\n\n")
        out.append(f"// {go}Async is the async form of {go}.\nfunc (a Agent) {go}Async(prompt string) *Future[{result}] {{\n\treturn core.Spawn(func() ({result}, error) {{ return a.{impl}(prompt, types.AgentRunRequest{{}}, true) }})\n}}\n\n")
        out.append(docs + f"func (a Agent) {go}With(prompt string, options types.AgentRunRequest) (result {result}, err error) {{\n\treturn a.{impl}(prompt, options, false)\n}}\n\n")
        out.append(f"// {go}WithAsync is the async form of {go}With.\nfunc (a Agent) {go}WithAsync(prompt string, options types.AgentRunRequest) *Future[{result}] {{\n\treturn core.Spawn(func() ({result}, error) {{ return a.{impl}(prompt, options, true) }})\n}}\n\n")
        return "".join(out)

    # ---- the stream ----
    def stream_go(self) -> str:
        adv = "AgentStreamAdvanceResponse"
        event_field = next(f for f in self.T[adv]["fields"] if f["key"] == "event")
        event_name = self.go_field(event_field["name"])
        event_ty, _ = self.field_ty(self.T[adv], event_field)
        pointer = event_ty.startswith("*")
        stream_key = lambda struct: self.fname(struct, "stream")  # noqa: E731
        n_field = self.fname("AgentStreamDemandRequest", "n")
        n_value = "n" if self.plain_member(self.struct_field("AgentStreamDemandRequest", "n")) else "core.Ptr(n)"
        ev = "types.StreamEvent"
        nxt = (f"\tif response.{event_name} == nil {{\n\t\ts.ended.Store(true)\n\t\treturn nil, nil\n\t}}\n\treturn response.{event_name}, nil\n" if pointer
               else f"\treturn &response.{event_name}, nil\n")
        ptr_stream = lambda struct, arg: f"{stream_key(struct)}: {arg}"  # noqa: E731
        sid = lambda struct: self.field_ty(self.T[struct], self.struct_field(struct, "stream"))[0].startswith("*")  # noqa: E731
        sval = lambda struct: f"core.Ptr(id)" if sid(struct) else "id"  # noqa: E731
        opened_stream = "opened." + self.fname("AgentStreamOpenResponse", "stream")
        if sid("AgentStreamOpenResponse"):
            opened_stream = f"core.Deref({opened_stream})"
        return f'''
// AgentStream is one Rust pull stream of an agent run: its events (Events, Next), Demand, Result and Close.
type AgentStream struct {{
	stream  *core.HandleCell
	session *core.Session
	ended   atomic.Bool
}}

// streamPayload is the run's request with the stream it runs on, as JSON text.
func streamPayload(payload json.RawMessage, id string) (string, error) {{
	members, err := core.WithMembers(payload, map[string]any{{"stream_handle": id}})
	if err != nil {{
		return "", err
	}}
	return core.Encode(members)
}}

// openStream opens the stream (`agent.stream.open`), starts the run on it and returns at once: the run starts with the first pull.
func openStream(payload json.RawMessage, routes map[string]core.Route, mask uint32, cancellation *core.Cancellation, allowAsync bool, entry string) (*AgentStream, error) {{
	opened, err := core.Call[types.AgentStreamOpenResponse]("agent.stream.open", types.AgentStreamOpenRequest{{}})
	if err != nil {{
		return nil, err
	}}
	id := {opened_stream}
	stream := core.NewSubjectCell(id, true, nil, "stream")
	text, err := streamPayload(payload, id)
	if err != nil {{
		_ = stream.Close()
		return nil, err
	}}
	session := core.NewSession(cancellation, routes, nil, allowAsync, nil)
	if err := core.Launch(entry, text, session, cancellation, mask); err != nil {{
		_ = stream.Close()
		return nil, err
	}}
	return &AgentStream{{stream: stream, session: session}}, nil
}}

// Next takes the next event; nil at the end (`agent.stream.advance`). The first call starts the run.
func (s *AgentStream) Next() (*{ev}, error) {{
	defer core.KeepAlive(s)
	id, err := s.stream.ID()
	if err != nil {{
		return nil, err
	}}
	response, err := core.CallCause[types.{adv}](s.session, "agent.stream.advance", types.AgentStreamAdvanceRequest{{{ptr_stream("AgentStreamAdvanceRequest", sval("AgentStreamAdvanceRequest"))}}})
	if err != nil {{
		s.ended.Store(true)
		return nil, err
	}}
{nxt}}}

// NextAsync is the async form of Next.
func (s *AgentStream) NextAsync() *Future[*{ev}] {{
	return core.Spawn(s.Next)
}}

// Events is the events of the stream, in order, each with a nil error, until its end; Result then returns the run's response. An error from a pull
// is yielded once, with the zero event, and closes the stream, after which Result fails with Rust's stream_closed. Leaving the loop early closes
// the stream too (its run ends).
func (s *AgentStream) Events() iter.Seq2[{ev}, error] {{
	return func(yield func({ev}, error) bool) {{
		core.Pull(&s.ended, s.Next, yield, s.Close)
	}}
}}

// Demand adds n to the outstanding demand (`agent.stream.demand`).
func (s *AgentStream) Demand(n int) (types.AgentStreamDemandResponse, error) {{
	defer core.KeepAlive(s)
	id, err := s.stream.ID()
	if err != nil {{
		return types.AgentStreamDemandResponse{{}}, err
	}}
	return core.Call[types.AgentStreamDemandResponse]("agent.stream.demand", types.AgentStreamDemandRequest{{{stream_key("AgentStreamDemandRequest")}: {sval("AgentStreamDemandRequest")}, {n_field}: {n_value}}})
}}

// DemandAsync is the async form of Demand.
func (s *AgentStream) DemandAsync(n int) *Future[types.AgentStreamDemandResponse] {{
	return core.Spawn(func() (types.AgentStreamDemandResponse, error) {{ return s.Demand(n) }})
}}

// Result waits for the run and returns its response (`agent.stream.result`); before the end of the stream it fails with Rust's stream_not_finished.
func (s *AgentStream) Result() (types.AgentRunResponse, error) {{
	var zero types.AgentRunResponse
	defer core.KeepAlive(s)
	id, err := s.stream.ID()
	if err != nil {{
		return zero, err
	}}
	response, err := core.CallCause[types.AgentRunResponse](s.session, "agent.stream.result", types.AgentStreamResultRequest{{{stream_key("AgentStreamResultRequest")}: {sval("AgentStreamResultRequest")}}})
	if err != nil {{
		return zero, err
	}}
	return response, nil
}}

// ResultAsync is the async form of Result.
func (s *AgentStream) ResultAsync() *Future[types.AgentRunResponse] {{
	return core.Spawn(s.Result)
}}

func (s *AgentStream) stop() error {{
	if s.stream.IsClosed() {{
		return nil
	}}
	defer core.KeepAlive(s)
	id, err := s.stream.ID()
	if err != nil {{
		return err
	}}
	_, err = core.Call[types.AgentStreamCloseResponse]("agent.stream.close", types.AgentStreamCloseRequest{{{stream_key("AgentStreamCloseRequest")}: {sval("AgentStreamCloseRequest")}}})
	return err
}}

// Close stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent.
func (s *AgentStream) Close() error {{
	err := s.stop()
	closeErr := s.stream.Close()
	if err != nil {{
		return err
	}}
	return closeErr
}}

// CloseAsync is the async form of Close.
func (s *AgentStream) CloseAsync() *Future[struct{{}}] {{
	return core.Spawn(func() (struct{{}}, error) {{ return struct{{}}{{}}, s.Close() }})
}}

'''

    def event_streams_go(self) -> str:
        """The pull streams other than the agent's own (a session's event stream): `Next`, `NextAsync`, `Events` and `Close`, read from the description."""
        out = []
        for c in self.public_classes():
            if c["kind"] != "stream" or c["name"] == "AgentStream":
                continue
            out.append(self.event_stream_go(c))
        return "".join(out)

    def event_stream_go(self, c: dict) -> str:
        n = c["name"]
        m = next(x for x in c["methods"] if x["name"] == "next")
        op, request, response = m["call"]["op"], m["request"], m["response"]
        field = next(f for f in self.T[response]["fields"] if f["key"] == m["result"]["field"])
        event_name = self.go_field(field["name"])
        event_ty, _ = self.field_ty(self.T[response], field)
        pointer = event_ty.startswith("*")
        item = self.qualify(event_ty.lstrip("*"))
        stream_key = self.fname(request, m["call"]["handle_field"])
        by_pointer = self.field_ty(self.T[request], self.struct_field(request, m["call"]["handle_field"]))[0].startswith("*")
        sval = "core.Ptr(id)" if by_pointer else "id"
        tail = f"\n\treturn response.{event_name}, nil\n" if pointer else f"\n\treturn &response.{event_name}, nil\n"
        nxt = f"\tif response.{event_name} == nil {{\n\t\ts.ended.Store(true)\n\t\treturn nil, nil\n\t}}" + tail
        return f'''
{doc(c["doc"])}type {n} struct {{
	stream *core.HandleCell
	ended  atomic.Bool
}}

// Next takes the next event; nil at the end (`{op}`): the stream ended, its session closed or the stream was closed.
func (s *{n}) Next() (*{item}, error) {{
	defer core.KeepAlive(s)
	id, err := s.stream.ID()
	if err != nil {{
		return nil, err
	}}
	response, err := core.Call[types.{response}]("{op}", types.{request}{{{stream_key}: {sval}}})
	if err != nil {{
		s.ended.Store(true)
		return nil, err
	}}
{nxt}}}

// NextAsync is the async form of Next.
func (s *{n}) NextAsync() *Future[*{item}] {{
	return core.Spawn(s.Next)
}}

// Events is the events of the stream, in order, each with a nil error, until its end. An error from a pull is yielded once, with the zero event,
// and closes the stream. Leaving the loop early closes the stream too.
func (s *{n}) Events() iter.Seq2[{item}, error] {{
	return func(yield func({item}, error) bool) {{
		core.Pull(&s.ended, s.Next, yield, s.Close)
	}}
}}

// Close releases the stream (`handle.close`); a pull waiting on it ends. Idempotent.
func (s *{n}) Close() error {{
	return s.stream.Close()
}}

// CloseAsync is the async form of Close.
func (s *{n}) CloseAsync() *Future[struct{{}}] {{
	return core.Spawn(func() (struct{{}}, error) {{ return struct{{}}{{}}, s.Close() }})
}}

'''

    def agent_file_go(self) -> str:
        head = BANNER + f'''
package ish

import (
	"encoding/json"
	"iter"
	"reflect"
	"sync/atomic"

	"{MODULE}/internal/core"
	"{MODULE}/ish/types"
)

var _ = reflect.ValueOf
var _ iter.Seq[int]
var _ json.RawMessage
var _ atomic.Bool

'''
        return head + self.agent_value_go() + self.stream_go() + self.event_streams_go()
