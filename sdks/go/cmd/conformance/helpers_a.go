package main

// helpers_a.go: the Go runner's equivalents of the Rust runner's host.rs glue the leftover, parity and u-errors probes
// use (the envelope of a call, host_primitives, run_agent, stream_agent, the scripted host model, tools and policy),
// built only on the generated SDK's public API.

import (
	"context"
	"errors"
	"reflect"
	"strings"
	"sync"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	iserrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// a_coded is every typed SDK error: the base error and each of its classes.
type a_coded interface {
	error
	Code() *string
	Message() string
	Cause() error
	Type() string
}

// codeOf is the code a scripted failure carries: a scenario that names none raises an error with no code.
func codeOf(code string) *string {
	if code == "" {
		return nil
	}
	return &code
}

func a_asCoded(err error) (a_coded, bool) {
	var coded a_coded
	ok := errors.As(err, &coded)
	return coded, ok
}

// a_details is the details object of an SDK error (every class carries the base error's); a reading Rust refuses shows as
// {"refused": code}, never as no details.
func a_details(err error) map[string]any {
	var base *iserrors.Error
	if errors.As(err, &base) {
		raw, refused := base.RawDetails()
		if refused != nil {
			coded, _ := a_asCoded(refused)
			return map[string]any{"refused": coded.Code()}
		}
		return raw
	}
	return nil
}

// a_json is a value as plain JSON data (objects as map[string]any, numbers as json.Number).
func a_json(value any) any {
	if value == nil {
		return nil
	}
	text, err := encodeJSON(value)
	if err != nil {
		return nil
	}
	var out any
	if decodeJSON(text, &out) != nil {
		return nil
	}
	return out
}

// a_envelope is host::envelope: {"ok": true, "data"} or {"ok": false, "error", "code"[, "details"]}.
func a_envelope(data any, err error) map[string]any {
	if err == nil {
		return map[string]any{"ok": true, "data": a_json(data)}
	}
	out := map[string]any{"ok": false, "error": err.Error(), "code": nil}
	if coded, ok := a_asCoded(err); ok {
		out["error"] = coded.Message()
		if coded.Code() != nil {
			out["code"] = *coded.Code()
		}
		if details := a_details(err); len(details) > 0 {
			out["details"] = details
		}
	}
	return out
}

// a_call is host::call_envelope: the envelope of one typed operation call from a JSON payload (the SDK's internal
// operation layer: the shim's Invoke).
func a_call(op string, payload map[string]any) map[string]any {
	if payload == nil {
		payload = map[string]any{}
	}
	data, err := (&IshClient{}).Invoke(op, payload)
	return a_envelope(data, err)
}

// a_get reads a nested member of JSON data (nil when any step is missing).
func a_get(value any, path ...string) any {
	for _, key := range path {
		m := asMap(value)
		if m == nil {
			return nil
		}
		value = m[key]
	}
	return value
}

// a_hostFn is a host function of a probe: the primitive's name and its arguments in; async says the SDK runs it as an
// asynchronous function (IsAsync), which a blocking call refuses.
type a_hostFn struct {
	run   func(name string, arguments map[string]any, cancellation *ish.Cancellation) (any, error)
	async bool
}

// a_blocking is a host function the SDK runs as a blocking one.
func a_blocking(run func(name string, arguments map[string]any, cancellation *ish.Cancellation) (any, error)) a_hostFn {
	return a_hostFn{run: run}
}

func (f a_hostFn) bound(name string) func(map[string]any, *ish.Cancellation) (any, error) {
	if f.run == nil {
		return nil
	}
	return func(arguments map[string]any, cancellation *ish.Cancellation) (any, error) {
		return f.run(name, arguments, cancellation)
	}
}

// a_handlers are the host functions of one agent run: they become the members of the SDK's run options.
type a_handlers struct {
	Tools     []ish.Tool
	Workflows []ish.Tool
	Subagents []ish.Subagent
	Model     func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error)
	Policy    func(any) (any, error)
	Lifecycle func(types.LifecycleRequest) (any, error)
	OnEvent   func(types.StreamEvent) error
}

// a_toolOf is a tool descriptor as the SDK's Tool: its JSON Schema is `schema` (`parameters` is the short form).
func a_toolOf(descriptor any) (ish.Tool, error) {
	members := cloneMap(asMap(descriptor))
	if members == nil {
		members = map[string]any{}
	}
	return viaJSON[ish.Tool](members)
}

// a_hostPrimitives is host::host_primitives: moves the tools, the workflows and the host subagents out of the request
// into the handlers; a tool without an operation is served by tool.
func a_hostPrimitives(request map[string]any, handlers *a_handlers, tool, subagent a_hostFn) error {
	if request == nil {
		return nil
	}
	invalid := func(err error) error { return iserrors.NewError(err.Error(), codeOf("invalid_argument"), nil, nil) }
	if tools, ok := request["tools"].([]any); ok {
		delete(request, "tools")
		for _, descriptor := range tools {
			typed, err := a_toolOf(descriptor)
			if err != nil {
				return invalid(err)
			}
			if asMap(descriptor)["operation"] == nil {
				typed.Function, typed.IsAsync = tool.bound(typed.Name), tool.async
			}
			handlers.Tools = append(handlers.Tools, typed)
		}
	}
	// The request's `workflows` descriptors become host workflows, each served by the same handler.
	if workflows, ok := request["workflows"].([]any); ok {
		delete(request, "workflows")
		for _, descriptor := range workflows {
			typed, err := a_toolOf(descriptor)
			if err != nil {
				return invalid(err)
			}
			typed.Function, typed.IsAsync = tool.bound(typed.Name), tool.async
			handlers.Workflows = append(handlers.Workflows, typed)
		}
	}
	if subagents, ok := request["host_subagents"].([]any); ok {
		delete(request, "host_subagents")
		for _, descriptor := range subagents {
			typed, err := viaJSON[ish.Subagent](descriptor)
			if err != nil {
				return invalid(err)
			}
			typed.Function, typed.IsAsync = subagent.bound(typed.Name), subagent.async
			handlers.Subagents = append(handlers.Subagents, typed)
		}
	}
	delete(request, "registered_tools")
	return nil
}

// a_agentRequest is host::agent_request: the JSON request and the host functions as the SDK's run options, and the
// prompt (the request's user_prompt) the run is given.
func a_agentRequest(ctx context.Context, request map[string]any, handlers a_handlers) (string, types.AgentRunRequest, error) {
	typed, err := typedAgentRequest(request)
	if err != nil {
		return "", typed, iserrors.NewError(err.Error(), codeOf("invalid_argument"), nil, nil)
	}
	prompt := typed.UserPrompt
	typed.UserPrompt = ""
	typed.Tools, typed.Workflows, typed.Subagents = handlers.Tools, handlers.Workflows, handlers.Subagents
	typed.Cancellation = cancellationOf(ctx)
	return prompt, typed, nil
}

// a_agentOf is the agent a run goes through: the handlers' callbacks are its own members; the tools, workflows and subagents are the run's own options.
func a_agentOf(handlers a_handlers) ish.Agent {
	return ish.Agent{ModelHandler: handlers.Model, PolicyHandler: handlers.Policy, OnLifecycle: handlers.Lifecycle, OnEvent: handlers.OnEvent}
}

// a_runAgent is host::run_agent: one agent run (blocking, or the async form); the typed response as JSON.
func a_runAgent(ctx context.Context, request map[string]any, handlers a_handlers, async bool) (any, error) {
	prompt, typed, err := a_agentRequest(ctx, request, handlers)
	if err != nil {
		return nil, err
	}
	var response types.AgentRunResponse
	if async {
		response, err = a_agentOf(handlers).RunWithAsync(prompt, typed).Wait()
	} else {
		response, err = a_agentOf(handlers).RunWith(prompt, typed)
	}
	if err != nil {
		return nil, err
	}
	return a_json(response), nil
}

// a_openStream opens the agent stream of request (the run starts at the first pull).
func a_openStream(ctx context.Context, request map[string]any, handlers a_handlers) (*ish.AgentStream, error) {
	prompt, typed, err := a_agentRequest(ctx, request, handlers)
	if err != nil {
		return nil, err
	}
	return a_agentOf(handlers).StreamWith(prompt, typed)
}

// a_streamAgent is host::stream_agent: one streamed run, onEvent sees every event as it is pulled; the run's response.
func a_streamAgent(ctx context.Context, request map[string]any, handlers a_handlers, onEvent func(map[string]any)) (any, error) {
	stream, err := a_openStream(ctx, request, handlers)
	if err != nil {
		return nil, err
	}
	var failure error
	for {
		event, err := stream.Next()
		if err != nil {
			failure = err
			break
		}
		if event == nil {
			break
		}
		onEvent(asMap(plain(event)))
	}
	result, resultErr := stream.Result()
	closeErr := stream.Close()
	if failure != nil {
		return nil, failure
	}
	if resultErr != nil {
		return nil, resultErr
	}
	if closeErr != nil {
		return nil, closeErr
	}
	if reflect.ValueOf(result).IsZero() {
		return nil, nil
	}
	return a_json(result), nil
}

// a_policyHandler is host::policy_handler: the request as JSON in, the decision out.
func a_policyHandler(f func(map[string]any) (any, error)) func(any) (any, error) {
	return func(request any) (any, error) {
		return f(asMap(a_json(request)))
	}
}

// a_storageHandler serves a host connector's records as a persistence storage connector (host::MemoryConnector): the
// function ish.PersistenceConnect takes.
func a_storageHandler(conn *conformanceStorageConnector) func(types.StorageRequest) (any, error) {
	return func(storage types.StorageRequest) (any, error) {
		request := asMap(a_json(storage))
		collection, key := asString(request["collection"]), asString(request["key"])
		switch op := asString(request["op"]); op {
		case "get":
			row, ok, err := conn.Get(collection, key)
			if err != nil || !ok {
				return nil, err
			}
			return row, nil
		case "put":
			return nil, conn.Put(collection, key, asMap(request["record"]))
		case "put_if":
			var expected *uint64
			if revision, ok := asInt64(request["expected_revision"]); ok && revision >= 0 {
				value := uint64(revision)
				expected = &value
			}
			return conn.PutIf(collection, key, asMap(request["record"]), expected)
		case "query", "scan":
			var orderBy *string
			if name, ok := request["order_by"].(string); ok {
				orderBy = &name
			}
			descending, _ := asBool(request["descending"])
			var limit *int
			if n, ok := asInt64(request["limit"]); ok {
				value := int(n)
				limit = &value
			}
			return conn.Query(collection, asMap(request["filters"]), orderBy, descending, limit)
		case "delete":
			return conn.Delete(collection, key)
		default:
			return nil, iserrors.NewError("unsupported storage operation "+op, nil, nil, nil)
		}
	}
}

// a_tool is a host tool descriptor with one string parameter `value`.
func a_tool(name, description string) map[string]any {
	return map[string]any{"name": name, "description": description,
		"schema": map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}}}
}

// a_toolNames are the names of the tools of a host model request (OpenAI function shape or plain).
func a_toolNames(request map[string]any) []any {
	names := []any{}
	for _, t := range asSlice(request["tools"]) {
		tool := asMap(t)
		if name := a_get(tool, "function", "name"); name != nil {
			names = append(names, name)
		} else {
			names = append(names, tool["name"])
		}
	}
	return names
}

// a_script is the Rust runner's Script: a scripted host model, host tools that answer "<name>:ok" and an optional host
// policy, recording what each saw.
type a_script struct {
	mu             sync.Mutex
	responses      []map[string]any
	modelRequests  []map[string]any
	toolCalls      []any
	policyRequests []map[string]any
	policy         func(map[string]any) any
}

func a_newScript(policy func(map[string]any) any, responses ...map[string]any) *a_script {
	return &a_script{responses: responses, policy: policy}
}

// handlers are the handlers of a scripted run; request (a copy) loses its host tools to them.
func (s *a_script) handlers(request map[string]any) (map[string]any, a_handlers, error) {
	request = cloneMap(request)
	var handlers a_handlers
	tool := a_blocking(func(name string, arguments map[string]any, _ *ish.Cancellation) (any, error) {
		s.mu.Lock()
		s.toolCalls = append(s.toolCalls, map[string]any{"name": name, "arguments": a_json(arguments)})
		s.mu.Unlock()
		return name + ":ok", nil
	})
	if err := a_hostPrimitives(request, &handlers, tool, tool); err != nil {
		return request, handlers, err
	}
	handlers.Model = mapModel(func(_ context.Context, model map[string]any) (map[string]any, error) {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.modelRequests = append(s.modelRequests, model)
		if len(s.responses) == 0 {
			return map[string]any{"content": "done"}, nil
		}
		next := s.responses[0]
		s.responses = s.responses[1:]
		return next, nil
	})
	if s.policy != nil {
		handlers.Policy = a_policyHandler(func(request map[string]any) (any, error) {
			s.mu.Lock()
			s.policyRequests = append(s.policyRequests, request)
			s.mu.Unlock()
			return s.policy(request), nil
		})
	}
	return request, handlers, nil
}

// run is a run of request through the SDK's agent run; the envelope.
func (s *a_script) run(request map[string]any) map[string]any {
	request, handlers, err := s.handlers(request)
	if err != nil {
		return a_envelope(nil, err)
	}
	return a_envelope(a_runAgent(context.Background(), request, handlers, false))
}

// stream is a streamed run of request (its events pulled one by one); the run's envelope and the events in order.
func (s *a_script) stream(request map[string]any) (map[string]any, []map[string]any) {
	events := []map[string]any{}
	request, handlers, err := s.handlers(request)
	if err != nil {
		return a_envelope(nil, err), events
	}
	data, err := a_streamAgent(context.Background(), request, handlers, func(event map[string]any) {
		events = append(events, event)
	})
	return a_envelope(data, err), events
}

func (s *a_script) firstModelRequest() map[string]any {
	s.mu.Lock()
	defer s.mu.Unlock()
	if len(s.modelRequests) == 0 {
		return nil
	}
	return s.modelRequests[0]
}

func (s *a_script) calls() []any {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]any{}, s.toolCalls...)
}

func (s *a_script) policyCount() int {
	s.mu.Lock()
	defer s.mu.Unlock()
	return len(s.policyRequests)
}

// a_sseFrame is the SSE frame of one stream event (`server.stream_record`, `event_source: stream_event`).
func a_sseFrame(event map[string]any) string {
	return asString(a_get(a_call("server.stream_record",
		map[string]any{"format": "sse", "event_source": "stream_event", "data": event}), "data", "record"))
}

// a_eventTypes are the event_type members of stream events.
func a_eventTypes(events []map[string]any) []any {
	out := []any{}
	for _, event := range events {
		out = append(out, event["event_type"])
	}
	return out
}

// messageText is the text of a chat message: its text parts joined.
func messageText(message types.ChatMessage) string {
	var text []string
	if message.Content != nil {
		for _, part := range *message.Content {
			if part, ok := part.(types.TextPart); ok {
				text = append(text, part.Text)
			}
		}
	}
	return strings.Join(text, "")
}
