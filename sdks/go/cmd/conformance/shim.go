package main

// shim.go is test-harness glue, not SDK code. It gives the adapted upstream conformance runner the
// few map-based names it was written against (IshClient.Invoke, AgentTool, AgentRunRequest,
// Run/Stream), implemented only with the generated SDK's public API.

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func errUnsupported(what string) error {
	return fmt.Errorf("not available in the generated SDK: %s", what)
}

// IshClient adapts the generated client to the map-based calls the runner makes.
type IshClient struct{ c ish.IshClient }

func newClient() (*IshClient, error) {
	c, err := ish.NewIshClient(ish.ClientOptions{})
	if err != nil {
		return nil, err
	}
	return &IshClient{c: c}, nil
}

func (c *IshClient) Close() error { return c.c.Close() }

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

// withoutHandle is the payload of an entry-only operation without its `handle`: the facade that serves it pins the handle itself.
func withoutHandle(payload []byte) []byte {
	var members map[string]json.RawMessage
	if err := json.Unmarshal(payload, &members); err != nil {
		return payload
	}
	delete(members, "handle")
	out, err := json.Marshal(members)
	if err != nil {
		return payload
	}
	return out
}

// Invoke runs one operation through the typed client method the SDK generated for it.
func (c *IshClient) Invoke(op string, payload any) (map[string]any, error) {
	call, ok := typedCalls[op]
	if !ok && op == "agent.run" {
		call, ok = typedAgentRun, true
	}
	raw, err := encodeJSON(payload)
	if err != nil {
		return nil, ish.NewError(err.Error(), codeOf("invalid_argument"), nil, nil)
	}
	var response any
	if !ok {
		return nil, fmt.Errorf("operation '%s' has no typed client method", op)
	}
	response, err = call(c.c, []byte(raw))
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
// toSDK maps them onto the SDK's typed request and handlers. All agent-run behaviour lives in the SDK.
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
	PolicyDecision       func(map[string]any) (any, error)
	Lifecycle            func(context.Context, map[string]any) (any, bool, error)
	ModelCallback        func(context.Context, map[string]any) (map[string]any, error)
	Model                *ish.ModelConfig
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

func hostToolHandler(execute func(ctx context.Context, args map[string]any) (any, error)) ish.ToolHandler {
	return ish.ToolHandler{}.Blocking(func(_ string, arguments any, cancellation *ish.Cancellation) (any, error) {
		ctx := contextOf(cancellation)
		return execute(ctx, asMap(arguments))
	})
}

func (r AgentRunRequest) toSDK() (ish.AgentRunRequest, ish.AgentHandlers, error) {
	var handlers ish.AgentHandlers
	members := cloneMap(r.AdditionalProperties)
	var operationTools []any
	for _, t := range r.Tools {
		descriptor := map[string]any{"name": t.Name}
		for k, v := range t.AdditionalProperties {
			descriptor[k] = v
		}
		if t.Execute == nil { // a Rust operation tool has no host executor
			operationTools = append(operationTools, descriptor)
			continue
		}
		typed, err := viaJSON[ish.ToolDescriptor](descriptor)
		if err != nil {
			return ish.AgentRunRequest{}, handlers, err
		}
		handlers.Tools = append(handlers.Tools, ish.HostTool{Descriptor: &typed, Handler: ref(hostToolHandler(t.Execute))})
	}
	if len(operationTools) > 0 {
		members["tools"] = append(asSlice(members["tools"]), operationTools...)
	}
	for _, s := range r.Subagents {
		descriptor := ish.HostSubagentDescriptor{Name: ref(s.Name), Description: ref(s.Description), ReturnDirect: s.ReturnDirect, RequiresApproval: s.RequiresApproval}
		handlers.HostSubagents = append(handlers.HostSubagents, ish.HostSubagent{Descriptor: &descriptor, Handler: ref(hostToolHandler(s.HostExecute))})
	}
	request, err := viaJSON[ish.AgentRunRequest](members)
	if err != nil {
		return request, handlers, err
	}
	if r.AgentName != "" {
		request.AgentName = &r.AgentName
	}
	if r.Model != nil {
		request.Model = r.Model
	}
	if r.ReasoningEffort != nil {
		request.ReasoningEffort = r.ReasoningEffort
	}
	if r.PolicyDecision != nil {
		policy := ish.PolicyDecisionHandler{}.Blocking(func(request any, _ *ish.Cancellation) (any, error) { return r.PolicyDecision(asMap(request)) })
		handlers.PolicyDecision = &policy
	}
	if r.Lifecycle != nil {
		lifecycle := lifecycleHandler(r.Lifecycle)
		handlers.Lifecycle = &lifecycle
	}
	handlers.Model = mapModel(r.ModelCallback)
	return request, handlers, nil
}

// lifecycleHandler is a host lifecycle hook given Rust's request as a JSON map; the context it answers with replaces the run's (none: nil).
func lifecycleHandler(f func(context.Context, map[string]any) (any, bool, error)) ish.LifecycleHandler {
	return ish.LifecycleHandler{}.Blocking(func(request ish.LifecycleRequest, cancellation *ish.Cancellation) (any, error) {
		ctx := contextOf(cancellation)
		answer, replace, err := f(ctx, modelMap(request))
		if !replace {
			return nil, err
		}
		return answer, err
	})
}

func undecodable(_ AgentRunRequest, decodeErr error) error { return decodeErr }

func (c *IshClient) Run(ctx context.Context, req AgentRunRequest) (map[string]any, error) {
	request, handlers, err := req.toSDK()
	if err != nil {
		return nil, undecodable(req, err)
	}
	var response ish.AgentRunResponse
	if asyncRuns {
		response, err = c.c.AgentRunAsync(request, handlers, nil).Wait()
	} else {
		response, err = c.c.AgentRun(request, handlers, nil)
	}
	return decodeRunResponse(&response, err)
}

// asyncRuns makes Run use the async form: a blocking call serves one handler at a time (Rust decides), so a case that
// proves tool calls running concurrently runs through the async form.
var asyncRuns bool

func (c *IshClient) Stream(ctx context.Context, req AgentRunRequest, onEvent func(map[string]any)) (map[string]any, error) {
	request, handlers, err := req.toSDK()
	if err != nil {
		return nil, undecodable(req, err)
	}
	return streamAgent(ctx, c.c, request, handlers, onEvent)
}

// streamAgent pulls every event of a streamed run (onEvent sees each as it arrives) and returns the run's response.
func streamAgent(ctx context.Context, c ish.IshClient, request ish.AgentRunRequest, handlers ish.AgentHandlers, onEvent func(map[string]any)) (map[string]any, error) {
	stream, err := c.AgentStream(request, handlers, nil)
	if err != nil {
		return nil, err
	}
	var failure error
	for event, err := range stream.Iter() {
		if err != nil {
			failure = err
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
	return decodeRunResponse(result, nil)
}

func decodeRunResponse(resp *ish.AgentRunResponse, err error) (map[string]any, error) {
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

// ---- helpers that reshape generated-facade results for the upstream runner's assertions (no behaviour) ----

func ref[T any](v T) *T { return &v }

// entryMap presents a generated context entry the way the runner reads it.
func entryMap(e *ish.ContextEntry) (map[string]any, bool) {
	if e == nil {
		return nil, false
	}
	return map[string]any{"value": e.Value, "key": e.Key, "revision": e.Revision}, true
}

type wasiResult struct {
	ExitCode        int
	TimedOut        bool
	OutputTruncated bool
	Stdout, Stderr  []byte
}

// decodeWasi decodes the base64 output fields Rust returns.
func decodeWasi(r *ish.SandboxWasmExecuteResponse) wasiResult {
	if r == nil {
		return wasiResult{}
	}
	out, _ := base64.StdEncoding.DecodeString(val(r.StdoutB64))
	errb, _ := base64.StdEncoding.DecodeString(val(r.StderrB64))
	code := 0
	if r.ExitCode != nil {
		code = int(*r.ExitCode)
	}
	return wasiResult{ExitCode: code, TimedOut: val(r.TimedOut), OutputTruncated: val(r.OutputTruncated), Stdout: out, Stderr: errb}
}

// persistence.telemetry answers with typed members; the conformance runner compares plain data.
func telemetryDiagnostics(s *ish.PersistenceStore) ([]any, error) {
	res, err := s.Diagnostics(ish.PersistenceTelemetryRequest{})
	if err != nil {
		return nil, err
	}
	return asSlice(plain(res.Diagnostics)), nil
}

func telemetryLatency(s *ish.PersistenceStore) (map[string]any, error) {
	res, err := s.GetCommitLatencyPercentiles(ish.PersistenceTelemetryRequest{})
	if err != nil {
		return nil, err
	}
	return asMap(plain(res)), nil
}

// hid is the handle a facade is bound to (the probes only read a handle of an open class).
func hid(facade interface{ HandleID() (string, error) }) string {
	id, _ := facade.HandleID()
	return id
}

// typedAgentRun is the agent.run operation: the payload as the SDK's typed request, run with no host handlers.
func typedAgentRun(c ish.IshClient, payload []byte) (any, error) {
	var request ish.AgentRunRequest
	if err := decodeRequest(payload, &request); err != nil {
		return nil, err
	}
	return c.AgentRun(request, ish.AgentHandlers{}, nil)
}

// contextOf is the context.Context form of the cancellation a handler receives (the runner's own helpers take a context).
func contextOf(cancellation *ish.Cancellation) context.Context {
	ctx, cancel := context.WithCancel(context.Background())
	cancellation.OnCancel(cancel)
	return ctx
}

// cancellationOf is the SDK cancellation that fires when ctx is done (nil for a context that never is).
func cancellationOf(ctx context.Context) *ish.Cancellation {
	if ctx.Done() == nil {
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
