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
	"reflect"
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
	if captured != nil {
		captured(target)
		return errCaptured
	}
	if err := decodeJSON(string(payload), target); err != nil {
		return cannotHold(fmt.Errorf("the typed request cannot express this payload: %w", err))
	}
	return nil
}

// captured, when set, takes the empty typed request of an operation instead of a call being made (request_members_test.go).
var captured func(request any)

var errCaptured = errors.New("the request type was taken")

// Invoke runs one operation through the typed call the SDK generated for it.
func (c *IshClient) Invoke(op string, payload any) (map[string]any, error) {
	return c.invoke(op, payload, false)
}

func (c *IshClient) invoke(op string, payload any, refused bool) (map[string]any, error) {
	if op == "agent.run" { // the run is the SDK's Agent (its host functions are the SDK's), not a typed call
		members, err := viaJSON[map[string]any](payload)
		if err != nil {
			return nil, core.HostError("invalid_argument", nil, err)
		}
		return b_agentRun(c, members)
	}
	if op == "mcp.transport.close" || op == "events.durable_mailbox.close" {
		op = "handle.close"
	}
	call, ok := typedCalls[op]
	raw, err := encodeJSON(payload)
	if err != nil {
		return nil, core.HostError("invalid_argument", nil, err)
	}
	if entry, isEntryOnly := entryOnlyCalls[op]; !ok && isEntryOnly {
		// An entry-only operation (served through the handler-taking entry point) with no host handler given: the payload,
		// its handle and registered_handlers included, goes to Rust as given; the answer is the operation's typed response.
		var members map[string]any
		if err := decodeJSON(raw, &members); err != nil {
			return nil, core.HostError("invalid_argument", nil, err)
		}
		call, ok = func([]byte, bool) (any, error) { return entry(members) }, true
	}
	if !ok {
		return nil, fmt.Errorf("operation '%s' has no typed call", op)
	}
	response, err := call([]byte(raw), refused)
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
			return types.AgentRunRequest{}, cannotHold(err)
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
	cancellation := must(ish.NewCancellation())
	context.AfterFunc(ctx, func() { cancellation.Cancel() })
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
type handleID struct {
	id string
	core.BlobTableSeal
	core.ObjectTableSeal
	core.PersistenceSeal
	core.DataPolicySeal
	core.SecretMaskerSeal
	core.SkillsSeal
	core.ContextSeal
	core.MemorySeal
	core.SandboxSeal
	core.PlanSeal
	core.EventBusSeal
	core.McpClientSeal
}

func init() {
	ofObject := core.HandleOf
	core.HandleOf = func(object any) (string, error) {
		if held, ok := object.(handleID); ok {
			return held.id, nil
		}
		return ofObject(object)
	}
}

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

// unknownMembers names the members that are neither a JSON member of the typed request nor one it holds as objects.
func unknownMembers(members map[string]any) []string {
	known := map[string]bool{"subagents": true, "workflows": true, "mcp_client_handles": true}
	for _, name := range handleMembers {
		known[name] = true
	}
	typed := reflect.TypeFor[types.AgentRunRequest]()
	for index := range typed.NumField() {
		name, _, _ := strings.Cut(typed.Field(index).Tag.Get("json"), ",")
		known[name] = true
	}
	var names []string
	for name := range members {
		if !known[name] {
			names = append(names, name)
		}
	}
	sort.Strings(names)
	return names
}

// typedAgentRequest is an agent request given as JSON members as the SDK's typed request: a model configuration object is
// model_config and the handle members (objects in the typed request) are the handles named.
func typedAgentRequest(members map[string]any) (types.AgentRunRequest, error) {
	members = cloneMap(members)
	modelConfigMember(members)
	handles := map[string]handleID{}
	for _, name := range handleMembers {
		// a handle is text: the typed request cannot hold anything else
		if _, text := members[name].(string); !text && members[name] != nil {
			return types.AgentRunRequest{}, cannotHold(nil)
		}
		if id, ok := members[name].(string); ok && id != "" {
			handles[name] = handleID{id: id}
		}
	}
	var mcpClients []core.McpClient
	for _, id := range asSlice(members["mcp_client_handles"]) {
		if text, ok := id.(string); ok {
			mcpClients = append(mcpClients, handleID{id: text})
		}
	}
	// a member the public request does not have is never dropped on the way to Rust: the case needs a public member for it
	if names := unknownMembers(members); len(names) > 0 {
		return types.AgentRunRequest{}, cannotHold(fmt.Errorf("the request holds members with no public API member: %s", strings.Join(names, ", ")))
	}
	request, err := viaJSON[types.AgentRunRequest](members)
	if err != nil {
		return request, cannotHold(err) // nothing is sent yet: the request cannot be built from these members
	}
	sent, err := viaJSON[map[string]any](request)
	if err != nil {
		return request, err
	}
	for name, value := range members {
		// the runner sets the handles, the MCP clients and the host's persistence hooks itself
		if !strings.HasSuffix(name, "_handle") && name != "mcp_client_handles" && name != "host_persistence" && !held(value, sent[name]) {
			return request, cannotHold(nil)
		}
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

// held reports whether the typed request kept every member of `given` where it was, at any depth: an unknown key is dropped, or
// moved into the type's `extra`. A value the request leaves unset (null, false, zero, empty) is no loss.
func held(given, sent any) bool {
	switch value := given.(type) {
	case map[string]any:
		object, _ := sent.(map[string]any)
		for key, member := range value {
			if !held(member, object[key]) {
				return false
			}
		}
		return true
	case []any:
		list, _ := sent.([]any)
		for index, member := range value {
			if index >= len(list) || !held(member, list[index]) {
				return false
			}
		}
		return true
	}
	return sent != nil || given == nil || given == false || fmt.Sprint(given) == "0" || given == ""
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

func entryOnly[R any](op string, members map[string]any) (any, error) {
	answer, err := core.RunEntryAs[core.Raw](nil, "ish_ffi_call_with_completion_handlers", map[string]any{"operation": op, "payload": members}, nil, nil, false, 0)
	if err != nil || len(answer) == 0 {
		return nil, err
	}
	return answered[R](op, answer), nil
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
// asWritten sends a payload the typed request cannot hold as Python's runner sends it: a run is layered by Rust
// (`agent.request.layer`), composed with the descriptors it holds (`agent.request.compose`) and run through the completion
// entry point.
func asWritten(op string, payload any, written json.RawMessage) (any, error) {
	if op != "agent.run" {
		return rawCall(op, payload)
	}
	given, isObject := payload.(map[string]any)
	if !isObject {
		return nil, refusedAsRequest(payload)
	}
	members := cloneMap(given)
	if expressible(given) {
		members = runMembers(given)
	}
	prompt, stated := members["user_prompt"]
	if !stated {
		prompt = ""
	}
	delete(members, "user_prompt")
	_, inText := writtenKeys(written)
	run := []any{}
	for _, list := range [][2]string{{"tools", "tool"}, {"workflows", "workflow"}} {
		held, err := descriptors(members[list[0]], inText[list[0]])
		if err != nil {
			return nil, err
		}
		primitives := []any{}
		for _, descriptor := range held {
			primitive := map[string]any{"kind": list[1], "has_executor": false}
			if descriptor != nil {
				primitive["descriptor"] = descriptor
			}
			if name := asMap(descriptor)["name"]; name != nil {
				primitive["name"] = name
			}
			primitives = append(primitives, primitive)
		}
		delete(members, list[0])
		if len(primitives) > 0 {
			run = append(run, map[string]any{"member": list[0], "primitives": primitives})
		}
	}
	layered, err := core.Layer(map[string]any{}, inOrder(members, written), map[string]any{"user_prompt": prompt})
	if err != nil {
		return nil, err
	}
	composed, err := core.Call[struct {
		Request json.RawMessage `json:"request"`
	}]("agent.request.compose", map[string]any{"request": layered, "host": map[string]any{"layers": []any{
		map[string]any{"members": []any{}}, map[string]any{"members": run}}}})
	if err != nil {
		return nil, err
	}
	response, err := core.RunEntryAs[types.AgentRunResponse](nil, "ish_ffi_agent_run_completion_v2", composed.Request, nil, map[string]core.Route{
		"__ish_host_subagent":    core.SelectedHosted(map[string]core.Route{}, "subagent_name", "subagent"),
		"__ish_host_persistence": core.SelectedHosted(map[string]core.Route{}, "hook", "host_persistence"),
	}, false, 0)
	return decodeRunResponse(&response, err)
}

// refusedAsRequest is Rust's reading of a run's payload that is no object as the request's members, as Python's runner reads it.
func refusedAsRequest(payload any) error {
	raw, err := json.Marshal(map[string]any{"type": map[string]any{"k": "map", "of": map[string]any{"k": "json"}}, "value": payload})
	if err != nil {
		return err
	}
	_, err = core.UnionAnswer("WireDecode", raw)
	if coded, ok := a_asCoded(err); ok {
		return uncatalogued{coded}
	}
	return err
}

// uncatalogued is an SDK error the runners report as the base IshError: the error code catalogue, which Python's runner
// reads the type from, gives its code none.
type uncatalogued struct{ a_coded }

func (uncatalogued) Type() string { return "" }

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

// must is the value of a call that cannot fail here.
func must[T any](value T, err error) T {
	if err != nil {
		panic(err)
	}
	return value
}
