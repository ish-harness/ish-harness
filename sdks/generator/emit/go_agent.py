"""Go emission of the agent: `Agent` (a value: Run, Stream, Validate, each in its short, With and Async forms), the host functions it reports to Rust, and `AgentStream`.

A run lays the agent, the per-run request and the prompt over each other through Rust (`agent.request.layer`), reports the host functions the agent carries to
`agent.request.compose` and runs what Rust returns. The SDK never builds, merges, defaults or validates a request member itself."""

from __future__ import annotations

import json

from go_util import BANNER, camel_words, doc, pascal_words

MODULE = "github.com/ish-harness/ish-harness/sdks/go"


COMPOSE_HEAD = '''// pick is what the run sets (a non-empty list or map, a function) else what the agent carries.
func pick[T any](override, definition T) T {
	if reflect.ValueOf(override).IsZero() {
		return definition
	}
	return override
}

type composeReply struct {
	PrimitiveOrder []string        `json:"primitive_order"`
	Request        json.RawMessage `json:"request"`
}

// hostFunctions is the host functions of a run: the routes serving them, the facts reported to `agent.request.compose`, the primitives
// (tools, workflows, subagents) with their routes in order, and the handler mask.
type hostFunctions struct {
	routes         map[string]core.Route
	facts          map[string]any
	primitives     []any
	table          []core.Route
	modelArguments []any
	subagents      int
	mask           uint32
}

func newHostFunctions() *hostFunctions {
	return &hostFunctions{routes: map[string]core.Route{}, facts: map[string]any{"persistence_hooks": []string{}}, primitives: []any{}, table: []core.Route{}, modelArguments: []any{}}
}

'''

COMPOSE_TAIL = '''// serve is the routes of the run once Rust named the primitives in order: a tool or a workflow is served under its name, a subagent through the
// one callback that selects it by name.
func (h *hostFunctions) serve(order []string) map[string]core.Route {
	tools := len(h.primitives) - h.subagents
	hosted := map[string]core.Route{}
	for index, name := range order[:min(len(order), len(h.table))] {
		if index < tools {
			h.routes[name] = h.table[index]
		} else {
			hosted[name] = h.table[index]
		}
	}
	_ = core.Offer(h.routes, nil, []core.Offered{{Name: SUBAGENT_CALLBACK, Given: core.Set(hosted), Route: core.SelectedHosted(hosted, SUBAGENT_SELECT, "subagent")}})
	return h.routes
}

// layered lays the agent, the run's request and the prompt over each other through Rust (`agent.request.layer`).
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

// compose lays the agent, the run's request and the prompt over each other through Rust, reports the host functions of the run to
// `agent.request.compose`, and returns the request Rust composed, the routes serving the host functions and their handler mask.
func (a Agent) compose(prompt string, options types.AgentRunRequest) (json.RawMessage, map[string]core.Route, uint32, error) {
	layered, err := a.layered(prompt, options)
	if err != nil {
		return nil, nil, 0, err
	}
	h := newHostFunctions()
HOST_CALLS	reply, err := core.Call[composeReply]("agent.request.compose", map[string]any{"request": layered, "host": h.host(layered)})
	if err != nil {
		return nil, nil, h.mask, err
	}
	return reply.Request, h.serve(reply.PrimitiveOrder), h.mask, nil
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
    def agent_host_methods(self) -> tuple[str, str]:
        """The methods of `hostFunctions` that collect the host functions of the run, one per runtime member (primitives: tools, workflows,
        subagents; persistence hooks; callbacks), and the statements of `compose` calling them."""
        methods, calls = [], []
        for member in self.agent_runtime()["members"]:
            name = member["name"]
            field = pascal_words(name)
            kind = member["kind"]
            pick = f"pick(options.{field}, a.{field})"
            if kind in ("tools", "subagents"):
                body = self.primitive_block(member, field, pick)
            elif kind == "functions_by_name":
                fn = self.function_ty(member["signature"], "types.")
                body = (f"\tif hooks := {pick}; core.Set(hooks) {{\n"
                        f"\t\th.routes[{json.dumps(member['callback'])}] = core.SelectedRoute(hooks, func(hook {fn}) core.Route {{\n"
                        f"\t\t\treturn {self.function_route(member['signature'], 'hook')}\n\t\t}}, {json.dumps(member['select'])}, \"host_persistence\")\n"
                        f"\t\th.facts[{json.dumps(member['fact_field'])}] = core.Names(hooks)\n\t}}\n")
            elif kind == "function":
                body = self.callback_block(member, field, pick)
            else:
                continue
            methods.append(f"// add{field} collects the host functions of the run's {name}.\n"
                           f"func (h *hostFunctions) add{field}(a Agent, options types.AgentRunRequest) {{\n{body}}}\n\n")
            calls.append(f"\th.add{field}(a, options)\n")
        return "".join(methods), "".join(calls)

    def primitive_block(self, member: dict, field: str, pick: str) -> str:
        fact = member["fact"]
        add = (f"\t\tprimitive := map[string]any{{\"kind\": {json.dumps(fact)}, \"has_executor\": item.Function != nil, \"descriptor\": item}}\n"
               f"\t\tcore.SetMember(primitive, \"name\", {self.item_name()})\n\t\th.primitives = append(h.primitives, primitive)\n"
               f"\t\th.table = append(h.table, core.FunctionRoute(item.Function, item.IsAsync))\n")
        return f"\tfor _, item := range {pick} {{\n{add}\t}}\n" if member["kind"] == "tools" else f"\tfor _, item := range {pick} {{\n{add}\t\th.subagents++\n\t}}\n"

    def callback_block(self, member: dict, field: str, pick: str) -> str:
        sig = member["signature"]
        asynchronous = bool(member.get("async_function"))
        route = self.function_route(sig, "function", asynchronous)
        extra = ""
        if member["handler_kind"] == "model":
            provider = "draft_model_provider" if "draft" in member["name"] else "model_provider"
            extra = f"\t\th.modelArguments = append(h.modelArguments, map[string]any{{\"field\": {json.dumps(provider)}, \"host_provider\": true}})\n"
        return (f"\tif function := {pick}; function != nil {{\n\t\th.routes[{json.dumps(member['callback'])}] = {route}\n\t\th.mask |= {member['mask']}\n{extra}\t}}\n")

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

    def request_facts_go(self) -> str:
        """The facts of `runtime.agent.host_facts` that are the value of a data member of the layered request (model_provider_options: the run's model_config)."""
        out = ""
        host_members = {m["name"] for m in self.agent_runtime()["members"]}
        for name, fact in self.d["runtime"]["agent"]["host_facts"]["facts"].items():
            source = fact["from"]
            if "|" in source or source in host_members:
                continue
            out += f"\tcore.CopyLayered(h.facts, {json.dumps(name)}, layered, {json.dumps(source)})\n"
        return out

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
        methods, calls = self.agent_host_methods()
        subagents = next(m for m in self.agent_runtime()["members"] if m["kind"] == "subagents")
        prompt_key = json.dumps(self.run_method("run")["call"].get("prompt_key", "user_prompt"))
        return (COMPOSE_HEAD + methods
                + "// host is the facts reported to `agent.request.compose` about the run whose request Rust layered.\n"
                + "func (h *hostFunctions) host(layered any) map[string]any {\n\th.facts[\"primitives\"] = h.primitives\n\th.facts[\"model_arguments\"] = h.modelArguments\n"
                + self.request_facts_go() + "\treturn h.facts\n}\n\n"
                + COMPOSE_TAIL.replace("SUBAGENT_CALLBACK", json.dumps(subagents["callback"])).replace("SUBAGENT_SELECT", json.dumps(subagents["select"]))
                .replace("PROMPT_KEY", prompt_key).replace("HOST_CALLS", calls))

    def agent_call_go(self, m: dict) -> str:
        name = m["name"]
        go = pascal_words(name)
        entry = m["call"]["entry"]
        with_options = True
        result = "types.AgentRunResponse" if name == "run" else "*AgentStream"
        impl = f"{name}Impl"
        docs = doc(m.get("doc") or f"{go} runs the agent on the prompt.")
        if name == "run":
            body = (f"\tpayload, routes, mask, err := a.compose(prompt, options)\n\tif err != nil {{\n\t\treturn result, err\n\t}}\n"
                    f"\treturn core.RunEntryAs[types.AgentRunResponse](options.Cancellation, {json.dumps(entry)}, payload, nil, routes, allowAsync, mask)\n")
        else:
            body = (f"\tpayload, routes, mask, err := a.compose(prompt, options)\n\tif err != nil {{\n\t\treturn result, err\n\t}}\n"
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
	text, err := streamPayload(payload, id)
	if err != nil {{
		return nil, err
	}}
	session := core.NewSession(cancellation, routes, nil, allowAsync, nil)
	if err := core.Launch(entry, text, session, cancellation, mask); err != nil {{
		return nil, err
	}}
	return &AgentStream{{stream: core.NewSubjectCell(id, true, nil, "stream"), session: session}}, nil
}}

// Next takes the next event; nil at the end (`agent.stream.advance`). The first call starts the run.
func (s *AgentStream) Next() (*{ev}, error) {{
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

// Events is the events of the stream, in order, until its end or its first error; Result then reports the run's error, if it had one.
func (s *AgentStream) Events() iter.Seq[{ev}] {{
	return func(yield func({ev}) bool) {{
		for !s.ended.Load() {{
			if !yielded(s.Next, yield) {{
				return
			}}
		}}
	}}
}}

// yielded is whether the next event was taken and the consumer wants more: false at the end, on an error or when the consumer stops.
func yielded(next func() (*{ev}, error), yield func({ev}) bool) bool {{
	event, err := next()
	if err != nil || event == nil {{
		return false
	}}
	return yield(*event)
}}

// Demand adds n to the outstanding demand (`agent.stream.demand`).
func (s *AgentStream) Demand(n int) (types.AgentStreamDemandResponse, error) {{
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
        return head + self.agent_value_go() + self.stream_go()
