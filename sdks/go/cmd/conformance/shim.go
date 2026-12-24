package main

// shim.go is test-harness glue, not SDK code. It gives the adapted upstream conformance runner the
// few map-based names it was written against (IshClient.Invoke, AgentTool, AgentRunRequest,
// Run/Stream). Operations run through the SDK's internal operation layer (typedCalls: the request and
// response are the SDK's types); agent runs go through the public ish.Agent.

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strings"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func errUnsupported(what string) error {
	return fmt.Errorf("not available in the generated SDK: %s", what)
}

// IshClient is the runner's handle for map-based operation calls; the SDK has no client, so it holds nothing.
type IshClient struct{}

func newClient() (*IshClient, error) { return &IshClient{}, nil }

func (c *IshClient) Close() error { return nil }

// closeInto closes c when the deferring function returns and reports c's Close failure (a Rust
// error, such as a failed close operation) through *err unless the function already failed. A plain
// `defer c.Close()` drops that error, so a case would pass while Rust failed the close.
func closeInto(err *error, c interface{ Close() error }) {
	if closeErr := c.Close(); closeErr != nil && *err == nil {
		*err = closeErr
	}
}

// decodeRequest is the payload of an operation as the SDK's request type (a payload Rust would refuse as invalid is refused the same way).
func decodeRequest(payload []byte, target any) error {
	if err := decodeJSON(string(payload), target); err != nil {
		return fmt.Errorf("the typed request cannot express this payload: %w", err)
	}
	return nil
}

// Invoke runs one operation through the typed call the SDK generated for it.
func (c *IshClient) Invoke(op string, payload any) (map[string]any, error) {
	if op == "agent.run" { // the run is the SDK's Agent (its host functions are the SDK's), not a typed call
		members, err := viaJSON[map[string]any](payload)
		if err != nil {
			return nil, core.HostError("invalid_argument", nil, err)
		}
		return b_agentRun(c, members)
	}
	call, ok := typedCalls[op]
	raw, err := encodeJSON(payload)
	if err != nil {
		return nil, core.HostError("invalid_argument", nil, err)
	}
	if ok {
		// The SDK's request and response types leave out the members the SDK fills itself (handle ids, registered handler
		// names): a map-based call names and reads them, so the operation runs on the same internal operation layer with the
		// payload as given and answers Rust's answer as it came.
		call = func(payload []byte) (any, error) { return rawCall(op, json.RawMessage(payload)) }
	}
	if entry, isEntryOnly := entryOnlyCalls[op]; !ok && isEntryOnly {
		// An entry-only operation (served through the handler-taking entry point) with no host handler given: the payload,
		// its handle and registered_handlers included, goes to Rust as given; the answer is the operation's typed response.
		var members map[string]any
		if err := decodeJSON(raw, &members); err != nil {
			return nil, core.HostError("invalid_argument", nil, err)
		}
		call, ok = func([]byte) (any, error) { return entry(members) }, true
	}
	if !ok {
		return nil, fmt.Errorf("operation '%s' has no typed call", op)
	}
	response, err := call([]byte(raw))
	if err != nil {
		return nil, err
	}
	text, err := encodeJSON(response)
	if err != nil {
		return nil, err
	}
	var data any
	if err := decodeJSON(text, &data); err != nil {
		return nil, err
	}
	if data == nil {
		return map[string]any{}, nil
	}
	m, ok := data.(map[string]any)
	if !ok {
		return nil, fmt.Errorf("operation '%s' returned non-object data (%T)", op, data)
	}
	return m, nil
}

type decisionsClient struct{ c *IshClient }

func newDecisionsClient(c *IshClient) *decisionsClient { return &decisionsClient{c: c} }

func (d *decisionsClient) Decide(req map[string]any) (map[string]any, error) {
	return d.c.Invoke("model.decide", req)
}

// AgentTool, AgentSubagent and AgentRunRequest keep the shape the upstream runner was written against;
// toSDK maps them onto the SDK's Agent value. All agent-run behaviour lives in the SDK.
type AgentTool struct {
	Name                 string
	Execute              func(ctx context.Context, args map[string]any) (any, error)
	AdditionalProperties map[string]any
}

type AgentSubagent struct {
	Name             string
	Description      string
	ReturnDirect     *bool
	RequiresApproval *bool
	HostExecute      func(ctx context.Context, args map[string]any) (any, error)
}

type AgentRunRequest struct {
	AgentName            string
	Tools                []AgentTool
	Subagents            []AgentSubagent
	SubagentDefinitions  []types.SubagentDefinition
	PolicyDecision       func(map[string]any) (any, error)
	Lifecycle            func(context.Context, map[string]any) (any, bool, error)
	ModelCallback        func(context.Context, map[string]any) (map[string]any, error)
	Model                *types.ModelConfig
	ReasoningEffort      *string
	AdditionalProperties map[string]any
}

// viaJSON converts a value into another typed value through its JSON form.
func viaJSON[T any](value any) (T, error) {
	var out T
	raw, err := json.Marshal(value)
	if err != nil {
		return out, err
	}
	// The typed request keeps every number as it was written (an integer stays an integer); encoding/json would read it as a float.
	return out, decodeJSON(string(raw), &out)
}

func hostToolFunction(execute func(ctx context.Context, args map[string]any) (any, error)) func(map[string]any, *ish.Cancellation) (any, error) {
	return func(arguments map[string]any, cancellation *ish.Cancellation) (any, error) {
		return execute(contextOf(cancellation), arguments)
	}
}

// toSDK is the agent of the request: its members (the typed members given as JSON, the host functions as functions).
func (r AgentRunRequest) toSDK() (types.AgentRunRequest, error) {
	members := cloneMap(r.AdditionalProperties)
	var tools []ish.Tool
	// Tools given in the request as JSON descriptors (Rust operation tools) come first, then the runner's tools.
	for _, raw := range asSlice(members["tools"]) {
		typed, err := a_toolOf(asMap(raw))
		if err != nil {
			return types.AgentRunRequest{}, err
		}
		tools = append(tools, typed)
	}
	delete(members, "tools")
	for _, t := range r.Tools {
		descriptor := map[string]any{"name": t.Name}
		for k, v := range t.AdditionalProperties {
			descriptor[k] = v
		}
		typed, err := a_toolOf(descriptor)
		if err != nil {
			return types.AgentRunRequest{}, err
		}
		if t.Execute != nil { // a Rust operation tool has no host executor
			typed.Function = hostToolFunction(t.Execute)
		}
		tools = append(tools, typed)
	}
	request, err := typedAgentRequest(members)
	if err != nil {
		return request, err
	}
	request.Tools = tools
	for _, s := range r.Subagents {
		request.Subagents = append(request.Subagents, ish.Subagent{Name: s.Name, Description: s.Description, ReturnDirect: val(s.ReturnDirect), RequiresApproval: val(s.RequiresApproval),
			Function: hostToolFunction(s.HostExecute)})
	}
	if r.AgentName != "" {
		request.Name = new(r.AgentName)
	}
	if r.Model != nil {
		request.ModelConfig = new(any(*r.Model))
	}
	if r.ReasoningEffort != nil {
		request.ReasoningEffort = r.ReasoningEffort
	}
	if r.PolicyDecision != nil {
		request.PolicyHandler = func(request any) (any, error) { return r.PolicyDecision(asMap(request)) }
	}
	if r.Lifecycle != nil {
		request.OnLifecycle = func(request types.LifecycleRequest) (any, error) {
			answer, replace, err := r.Lifecycle(context.Background(), modelMap(request))
			if !replace {
				return nil, err
			}
			return answer, err
		}
	}
	request.ModelHandler = mapModel(r.ModelCallback)
	return request, nil
}

// hostAgent is the agent a run goes through: the host callbacks of the request are the agent's own members; the tools and subagents stay the run's own options.
func hostAgent(request *types.AgentRunRequest, definitions []types.SubagentDefinition) ish.Agent {
	agent := ish.Agent{SubagentDefinitions: definitions, ModelHandler: request.ModelHandler, PolicyHandler: request.PolicyHandler, OnLifecycle: request.OnLifecycle, OnEvent: request.OnEvent}
	request.ModelHandler, request.PolicyHandler, request.OnLifecycle, request.OnEvent = nil, nil, nil, nil
	return agent
}

func undecodable(_ AgentRunRequest, decodeErr error) error { return decodeErr }

func (c *IshClient) Run(ctx context.Context, req AgentRunRequest) (map[string]any, error) {
	request, err := req.toSDK()
	if err != nil {
		return nil, undecodable(req, err)
	}
	request.Cancellation = cancellationOf(ctx)
	prompt := request.UserPrompt
	request.UserPrompt = ""
	agent := hostAgent(&request, req.SubagentDefinitions)
	if names, given := req.AdditionalProperties["registered_tools"].([]any); given && len(names) == 0 {
		agent.RegisteredTools = []string{}
	}
	var response types.AgentRunResponse
	if asyncRuns {
		response, err = agent.RunWithAsync(prompt, request).Wait()
	} else {
		response, err = agent.RunWith(prompt, request)
	}
	return decodeRunResponse(&response, err)
}

// asyncRuns makes Run use the async form: a blocking call serves one handler at a time (Rust decides), so a case that
// proves tool calls running concurrently runs through the async form.
var asyncRuns bool

func (c *IshClient) Stream(ctx context.Context, req AgentRunRequest, onEvent func(map[string]any)) (map[string]any, error) {
	request, err := req.toSDK()
	if err != nil {
		return nil, undecodable(req, err)
	}
	request.Cancellation = cancellationOf(ctx)
	return streamAgent(hostAgent(&request, req.SubagentDefinitions), request, onEvent)
}

// streamAgent pulls every event of a streamed run (onEvent sees each as it arrives) and returns the run's response.
func streamAgent(agent ish.Agent, request types.AgentRunRequest, onEvent func(map[string]any)) (map[string]any, error) {
	// The prompt is the run's own argument (the request's user_prompt member is the same prompt).
	prompt := request.UserPrompt
	request.UserPrompt = ""
	stream, err := agent.StreamWith(prompt, request)
	if err != nil {
		return nil, err
	}
	for event, err := range stream.Events() {
		if err != nil {
			return nil, err
		}
		onEvent(asMap(plain(event)))
	}
	result, resultErr := stream.Result()
	closeErr := stream.Close()
	if resultErr != nil {
		return nil, resultErr
	}
	if closeErr != nil {
		return nil, closeErr
	}
	return decodeRunResponse(&result, nil)
}

func decodeRunResponse(resp *types.AgentRunResponse, err error) (map[string]any, error) {
	if err != nil {
		return nil, err
	}
	raw, err := json.Marshal(resp)
	if err != nil {
		return nil, err
	}
	return decodeRun(raw, nil)
}

func decodeRun(raw json.RawMessage, err error) (map[string]any, error) {
	if err != nil {
		return nil, err
	}
	var out map[string]any
	if err := decodeJSON(string(raw), &out); err != nil {
		return nil, err
	}
	if out == nil {
		return nil, errors.New("agent run returned no object")
	}
	return out, nil
}

// ---- helpers that reshape SDK results for the upstream runner's assertions (no behaviour) ----

func ref[T any](v T) *T { return &v }

type wasiResult struct {
	ExitCode        int
	TimedOut        bool
	OutputTruncated bool
	Stdout, Stderr  []byte
}

// wasiOfMap decodes the answer of sandbox.wasm.execute as the raw operation returns it (base64 output fields).
func wasiOfMap(m map[string]any) wasiResult {
	decode := func(key string) []byte {
		text, _ := m[key].(string)
		out, _ := base64.StdEncoding.DecodeString(text)
		return out
	}
	code := 0
	if value, ok := m["exit_code"].(float64); ok {
		code = int(value)
	}
	timedOut, _ := m["timed_out"].(bool)
	truncated, _ := m["output_truncated"].(bool)
	return wasiResult{ExitCode: code, TimedOut: timedOut, OutputTruncated: truncated, Stdout: decode("stdout"), Stderr: decode("stderr")}
}

// contextOf is the context.Context form of the cancellation a handler receives (the runner's own helpers take a context).
func contextOf(cancellation *ish.Cancellation) context.Context {
	if cancellation == nil {
		return context.Background()
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancellation.OnCancel(cancel)
	return ctx
}

// cancellationOf is the SDK cancellation that fires when ctx is done (nil for a context that never is).
func cancellationOf(ctx context.Context) *ish.Cancellation {
	if ctx == nil || ctx.Done() == nil {
		return nil
	}
	cancellation := ish.NewCancellation()
	context.AfterFunc(ctx, cancellation.Cancel)
	return cancellation
}

// val is the value of an optional member (the zero value when it is unset).
func val[T any](p *T) T {
	var zero T
	if p == nil {
		return zero
	}
	return *p
}

// modelConfigMember moves a model given as a configuration object to the request's model_config (model is the string form).
func modelConfigMember(members map[string]any) {
	if model, ok := members["model"]; ok {
		if _, isString := model.(string); !isString && model != nil {
			members["model_config"] = model
			delete(members, "model")
		}
	}
}

// handleID is a handle id the runner holds as a string: the SDK's handle members take an object, which this stands in for.
type handleID string

func (h handleID) BlobTableHandle() (string, error)    { return string(h), nil }
func (h handleID) ObjectTableHandle() (string, error)  { return string(h), nil }
func (h handleID) PersistenceHandle() (string, error)  { return string(h), nil }
func (h handleID) DataPolicyHandle() (string, error)   { return string(h), nil }
func (h handleID) SecretMaskerHandle() (string, error) { return string(h), nil }
func (h handleID) SkillsHandle() (string, error)       { return string(h), nil }
func (h handleID) ContextHandle() (string, error)      { return string(h), nil }
func (h handleID) MemoryHandle() (string, error)       { return string(h), nil }
func (h handleID) SandboxHandle() (string, error)      { return string(h), nil }
func (h handleID) PlanHandle() (string, error)         { return string(h), nil }
func (h handleID) EventBusHandle() (string, error)     { return string(h), nil }
func (h handleID) McpClientHandle() (string, error)    { return string(h), nil }

// handleMembers are the agent request members that hold a handle (the typed request keeps them as objects, not JSON).
var handleMembers = []string{"blob_table_handle", "object_table_handle", "persistence_handle", "data_policy_handle", "secret_masker_handle",
	"skill_catalog_handle", "context_handle", "memory_handle", "sandbox_handle", "plan_handle", "event_bus_handle"}

func setHandles(request *types.AgentRunRequest, handles map[string]handleID) {
	for name, id := range handles {
		switch name {
		case "blob_table_handle":
			request.BlobTable = id
		case "object_table_handle":
			request.ObjectTable = id
		case "persistence_handle":
			request.Persistence = id
		case "data_policy_handle":
			request.DataPolicy = id
		case "secret_masker_handle":
			request.SecretMasker = id
		case "skill_catalog_handle":
			request.Skills = id
		case "context_handle":
			request.Context = id
		case "memory_handle":
			request.Memory = id
		case "sandbox_handle":
			request.Sandbox = id
		case "plan_handle":
			request.Plan = id
		case "event_bus_handle":
			request.EventBus = id
		}
	}
}

// typedAgentRequest is an agent request given as JSON members as the SDK's typed request: a model configuration object is
// model_config and the handle members (objects in the typed request) are the handles named.
func typedAgentRequest(members map[string]any) (types.AgentRunRequest, error) {
	members = cloneMap(members)
	modelConfigMember(members)
	handles := map[string]handleID{}
	for _, name := range handleMembers {
		if id, ok := members[name].(string); ok && id != "" {
			handles[name] = handleID(id)
		}
	}
	var mcpClients []core.McpClient
	for _, id := range asSlice(members["mcp_client_handles"]) {
		if text, ok := id.(string); ok {
			mcpClients = append(mcpClients, handleID(text))
		}
	}
	request, err := viaJSON[types.AgentRunRequest](members)
	if err != nil {
		return request, err
	}
	if len(request.Extra) > 0 {
		// a member the public request does not have is never smuggled to Rust through `extra`: the case needs a public member for it
		names := make([]string, 0, len(request.Extra))
		for name := range request.Extra {
			names = append(names, name)
		}
		sort.Strings(names)
		return request, fmt.Errorf("the request holds members with no public API member: %s", strings.Join(names, ", "))
	}
	setHandles(&request, handles)
	// host_persistence names the hooks the host serves: through the public API that is the run's PersistenceHooks, one function per name
	// (an empty list is an empty, non-nil map).
	if persistence, ok := members["host_persistence"].(map[string]any); ok {
		request.PersistenceHooks = map[string]func(map[string]any, *core.Cancellation) (any, error){}
		for _, name := range asSlice(persistence["hooks"]) {
			if text, ok := name.(string); ok {
				request.PersistenceHooks[text] = func(map[string]any, *core.Cancellation) (any, error) { return nil, nil }
			}
		}
	}
	if len(mcpClients) > 0 {
		request.McpClients = mcpClients
	}
	return request, nil
}

// entryOnlyCalls run the operations served only through the handler-taking entry point (no typed call), with no host handler.
var entryOnlyCalls = map[string]func(map[string]any) (any, error){
	"a2a.message.send": func(m map[string]any) (any, error) {
		return entryOnly[types.A2aMessageSendResponse]("a2a.message.send", m)
	},
	"mcp.server.handle": func(m map[string]any) (any, error) {
		return entryOnly[types.McpServerHandleResponse]("mcp.server.handle", m)
	},
	"mcp.server.serve_stdio": func(m map[string]any) (any, error) {
		return entryOnly[types.McpServerServeStdioResponse]("mcp.server.serve_stdio", m)
	},
}

func entryOnly[R any](op string, members map[string]any) (R, error) {
	return core.RunEntryAs[R](nil, "ish_ffi_call_with_completion_handlers", map[string]any{"operation": op, "payload": members}, nil, nil, false, 0)
}

// deref is the value an optional member holds (the zero value when it is unset).
func deref[T any](value *T) T {
	if value == nil {
		var zero T
		return zero
	}
	return *value
}

// callOn runs the operation on a handle: the request's members with the handle id added (the request types carry no
// handle member; a class sends its own).
func callOn[R any](operation, handle string, request any) (R, error) {
	payload, err := core.WithMembers(request, map[string]any{"handle": handle})
	if err != nil {
		var zero R
		return zero, err
	}
	return core.Call[R](operation, payload)
}

// opt is the value as an optional member: unset when it is the zero value (an absent descriptor member).
func opt[T comparable](value T) *T {
	var zero T
	if value == zero {
		return nil
	}
	return &value
}

// rawCall runs the operation with the payload as given and answers Rust's answer as JSON values, every member kept.
func rawCall(op string, payload any) (any, error) {
	answer, err := core.Call[core.Raw](op, payload)
	if err != nil {
		return nil, err
	}
	if len(answer) == 0 {
		return nil, nil
	}
	var data any
	if err := decodeJSON(string(answer), &data); err != nil {
		return nil, err
	}
	return data, nil
}
