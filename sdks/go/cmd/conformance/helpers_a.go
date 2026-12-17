package main

// helpers_a.go: the Go runner's equivalents of the Rust runner's host.rs glue the leftover, parity and u-errors probes
// use (the envelope of a call, host_primitives, run_agent, stream_agent, the scripted host model, tools and policy),
// built only on the generated SDK's public API.

import (
	"context"
	"errors"
	"sync"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// a_coded is every typed SDK error: the base error and each of its classes.
type a_coded interface {
	error
	Code() *string
	Message() string
	Details() map[string]any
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
		if details := coded.Details(); len(details) > 0 {
			out["details"] = details
		}
	}
	return out
}

// a_call is host::call_envelope: the envelope of one typed operation call from a JSON payload.
func a_call(c ish.IshClient, op string, payload map[string]any) map[string]any {
	if payload == nil {
		payload = map[string]any{}
	}
	data, err := (&IshClient{c: c}).Invoke(op, payload)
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

// a_agentRequest is host::agent_request: the JSON request as the SDK's typed request.
func a_agentRequest(request map[string]any) (ish.AgentRunRequest, error) {
	typed, err := viaJSON[ish.AgentRunRequest](request)
	if err != nil {
		return typed, ish.NewError(err.Error(), codeOf("invalid_argument"), nil, nil)
	}
	return typed, nil
}

// a_hostPrimitives is host::host_primitives: moves the host tools (descriptors without an operation) and the host
// subagents out of the request into the handlers.
func a_hostPrimitives(request map[string]any, handlers *ish.AgentHandlers, tool, subagent ish.ToolHandler) error {
	if request == nil {
		return nil
	}
	if tools, ok := request["tools"].([]any); ok {
		kept := []any{}
		for _, descriptor := range tools {
			if op := asMap(descriptor)["operation"]; op != nil {
				kept = append(kept, descriptor)
				continue
			}
			typed, err := viaJSON[ish.ToolDescriptor](descriptor)
			if err != nil {
				return ish.NewError(err.Error(), codeOf("invalid_argument"), nil, nil)
			}
			handlers.Tools = append(handlers.Tools, ish.HostTool{Descriptor: &typed, Handler: &tool})
		}
		request["tools"] = kept
	}
	// The request's `workflows` descriptors become host workflows, each served by the same handler.
	if workflows, ok := request["workflows"].([]any); ok {
		delete(request, "workflows")
		for _, descriptor := range workflows {
			typed, err := viaJSON[ish.ToolDescriptor](descriptor)
			if err != nil {
				return ish.NewError(err.Error(), codeOf("invalid_argument"), nil, nil)
			}
			handlers.Workflows = append(handlers.Workflows, ish.HostWorkflow{Descriptor: &typed, Handler: &tool})
		}
	}
	if subagents, ok := request["host_subagents"].([]any); ok {
		delete(request, "host_subagents")
		for _, descriptor := range subagents {
			typed, err := viaJSON[ish.HostSubagentDescriptor](descriptor)
			if err != nil {
				return ish.NewError(err.Error(), codeOf("invalid_argument"), nil, nil)
			}
			handlers.HostSubagents = append(handlers.HostSubagents, ish.HostSubagent{Descriptor: &typed, Handler: &subagent})
		}
	}
	delete(request, "registered_tools")
	return nil
}

// a_runAgent is host::run_agent: one agent run (blocking, or the async form); the typed response as JSON.
func a_runAgent(ctx context.Context, c ish.IshClient, request map[string]any, handlers ish.AgentHandlers, async bool) (any, error) {
	typed, err := a_agentRequest(request)
	if err != nil {
		return nil, err
	}
	var response ish.AgentRunResponse
	if async {
		response, err = c.AgentRunAsync(typed, handlers, cancellationOf(ctx)).Wait()
	} else {
		response, err = c.AgentRun(typed, handlers, cancellationOf(ctx))
	}
	if err != nil {
		return nil, err
	}
	return a_json(response), nil
}

// a_streamAgent is host::stream_agent: one streamed run, onEvent sees every event as it is pulled; the run's response
// (nil after an early stop).
func a_streamAgent(ctx context.Context, c ish.IshClient, request map[string]any, handlers ish.AgentHandlers, onEvent func(map[string]any)) (any, error) {
	typed, err := a_agentRequest(request)
	if err != nil {
		return nil, err
	}
	stream, err := c.AgentStream(typed, handlers, cancellationOf(ctx))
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
	if result == nil {
		return nil, nil
	}
	return a_json(*result), nil
}

// a_policyHandler is host::policy_handler: the request as JSON in, the decision out.
func a_policyHandler(f func(map[string]any) (any, error)) ish.PolicyDecisionHandler {
	return ish.PolicyDecisionHandler{}.Blocking(func(request any, _ *ish.Cancellation) (any, error) {
		return f(asMap(a_json(request)))
	})
}

// a_storageHandler serves a host connector's records as a persistence storage connector (host::MemoryConnector).
func a_storageHandler(conn *conformanceStorageConnector) ish.StorageHandler {
	return ish.StorageHandler{}.Blocking(func(storage ish.StorageRequest, _ *ish.Cancellation) (any, error) {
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
			return nil, ish.NewError("unsupported storage operation "+op, nil, nil, nil)
		}
	})
}

// a_tool is a host tool descriptor with one string parameter `value`.
func a_tool(name, description string) map[string]any {
	return map[string]any{"name": name, "description": description,
		"parameters": map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}}}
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
func (s *a_script) handlers(request map[string]any) (map[string]any, ish.AgentHandlers, error) {
	request = cloneMap(request)
	var handlers ish.AgentHandlers
	tool := ish.ToolHandler{}.Blocking(func(name string, arguments any, _ *ish.Cancellation) (any, error) {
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
		policy := a_policyHandler(func(request map[string]any) (any, error) {
			s.mu.Lock()
			s.policyRequests = append(s.policyRequests, request)
			s.mu.Unlock()
			return s.policy(request), nil
		})
		handlers.PolicyDecision = &policy
	}
	return request, handlers, nil
}

// run is a run of request through the SDK's agent run; the envelope.
func (s *a_script) run(c ish.IshClient, request map[string]any) map[string]any {
	request, handlers, err := s.handlers(request)
	if err != nil {
		return a_envelope(nil, err)
	}
	return a_envelope(a_runAgent(context.Background(), c, request, handlers, false))
}

// stream is a streamed run of request (its events pulled one by one); the run's envelope and the events in order.
func (s *a_script) stream(c ish.IshClient, request map[string]any) (map[string]any, []map[string]any) {
	events := []map[string]any{}
	request, handlers, err := s.handlers(request)
	if err != nil {
		return a_envelope(nil, err), events
	}
	data, err := a_streamAgent(context.Background(), c, request, handlers, func(event map[string]any) {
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
func a_sseFrame(c ish.IshClient, event map[string]any) string {
	return asString(a_get(a_call(c, "server.stream_record",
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
