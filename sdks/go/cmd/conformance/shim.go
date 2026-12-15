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
	"github.com/ish-harness/ish-harness/sdks/go/native"
)

func errUnsupported(what string) error {
	return fmt.Errorf("not available in the generated SDK: %s", what)
}

// IshClient adapts the generated client to the map-based calls the runner makes.
type IshClient struct{ c ish.IshClient }

func newClient() (*IshClient, error) {
	c, err := ish.OpenIshClient(ish.ClientOptions{})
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
		return typedDecodeError{err}
	}
	return nil
}

// typedDecodeError is a payload the SDK's request type cannot hold (a value of the wrong type for a typed member): no typed call
// can carry it, so the runner hands Rust the payload as given and reports Rust's own verdict on it.
type typedDecodeError struct{ error }

// rawInvoke sends a payload to Rust as given (the operation has no typed client method, or the payload has a member of the wrong type).
func rawInvoke(op string, payload []byte) (any, error) {
	text, answered := native.Loaded().Call(op, string(payload))
	if !answered {
		return nil, ish.NewError("native call returned NULL", "", nil, nil)
	}
	var envelope struct {
		Ok    bool            `json:"ok"`
		Data  json.RawMessage `json:"data"`
		Error string          `json:"error"`
		Code  string          `json:"code"`
	}
	if err := json.Unmarshal([]byte(text), &envelope); err != nil {
		return nil, err
	}
	if !envelope.Ok {
		return nil, ish.NewError(envelope.Error, envelope.Code, nil, nil)
	}
	var data any
	err := decodeJSON(string(envelope.Data), &data)
	return data, err
}

// Invoke runs one operation through the typed client method the SDK generated for it.
func (c *IshClient) Invoke(op string, payload any) (map[string]any, error) {
	if op == "mcp.transport.close" || op == "events.durable_mailbox.close" {
		op = "handle.close"
	}
	call, ok := typedCalls[op]
	if !ok && op == "agent.run" {
		call, ok = typedAgentRun, true
	}
	raw, err := encodeJSON(payload)
	if err != nil {
		return nil, ish.NewError(err.Error(), "invalid_argument", nil, nil)
	}
	var response any
	if ok {
		response, err = call(c.c, []byte(raw))
	}
	var notTyped typedDecodeError
	if !ok || errors.As(err, &notTyped) {
		response, err = rawInvoke(op, []byte(raw))
	}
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
	return out, json.Unmarshal(raw, &out)
}

func hostToolHandler(execute func(ctx context.Context, args map[string]any) (any, error)) ish.ToolHandler {
	return ish.BlockingToolHandler(func(ctx context.Context, _ string, arguments any) (any, error) {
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
		handlers.Tools = append(handlers.Tools, ish.HostTool{Descriptor: typed, Handler: hostToolHandler(t.Execute)})
	}
	if len(operationTools) > 0 {
		members["tools"] = append(asSlice(members["tools"]), operationTools...)
	}
	for _, s := range r.Subagents {
		descriptor := ish.HostSubagentDescriptor{Name: ref(s.Name), Description: ref(s.Description), ReturnDirect: s.ReturnDirect, RequiresApproval: s.RequiresApproval}
		handlers.HostSubagents = append(handlers.HostSubagents, ish.HostSubagent{Descriptor: descriptor, Handler: hostToolHandler(s.HostExecute)})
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
		policy := ish.BlockingPolicyDecisionHandler(func(_ context.Context, request any) (any, error) { return r.PolicyDecision(asMap(request)) })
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
	return ish.BlockingLifecycleHandler(func(ctx context.Context, request ish.LifecycleRequest) (any, error) {
		answer, replace, err := f(ctx, modelMap(request))
		if !replace {
			return nil, err
		}
		return answer, err
	})
}

// undecodable is the verdict of Rust on a request the typed SDK cannot hold (see typedDecodeError); the decode failure when Rust accepts it.
func undecodable(req AgentRunRequest, decodeErr error) error {
	raw, err := encodeJSON(req.AdditionalProperties)
	if err != nil {
		return decodeErr
	}
	if _, rustErr := rawInvoke("agent.run", []byte(raw)); rustErr != nil {
		return rustErr
	}
	return decodeErr
}

func (c *IshClient) Run(ctx context.Context, req AgentRunRequest) (map[string]any, error) {
	request, handlers, err := req.toSDK()
	if err != nil {
		return nil, undecodable(req, err)
	}
	response, err := c.c.AgentRun(ctx, request, handlers)
	return decodeRunResponse(&response, err)
}

func (c *IshClient) Stream(ctx context.Context, req AgentRunRequest, onEvent func(map[string]any)) (map[string]any, error) {
	request, handlers, err := req.toSDK()
	if err != nil {
		return nil, undecodable(req, err)
	}
	return streamAgent(ctx, c.c, request, handlers, onEvent)
}

// streamAgent pulls every event of a streamed run (onEvent sees each as it arrives) and returns the run's response.
func streamAgent(ctx context.Context, c ish.IshClient, request ish.AgentRunRequest, handlers ish.AgentHandlers, onEvent func(map[string]any)) (map[string]any, error) {
	stream, err := c.AgentStream(ctx, request, handlers)
	if err != nil {
		return nil, err
	}
	var failure error
	for event, err := range stream.Iter() {
		if err != nil {
			failure = err
			break
		}
		onEvent(event)
	}
	result, resultErr := stream.Result()
	_ = stream.Close()
	if failure != nil {
		return nil, failure
	}
	if resultErr != nil || result == nil {
		return nil, resultErr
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
	out, _ := base64.StdEncoding.DecodeString(r.StdoutB64)
	errb, _ := base64.StdEncoding.DecodeString(r.StderrB64)
	code := 0
	if r.ExitCode != nil {
		code = int(*r.ExitCode)
	}
	return wasiResult{ExitCode: code, TimedOut: r.TimedOut, OutputTruncated: r.OutputTruncated, Stdout: out, Stderr: errb}
}

// persistence.telemetry publishes an open response schema, so its payload is read from Extra.
func telemetryDiagnostics(s *ish.PersistenceStore) ([]any, error) {
	res, err := s.Diagnostics(ish.PersistenceTelemetryRequest{})
	if err != nil {
		return nil, err
	}
	rows, _ := res.Extra["diagnostics"].([]any)
	return rows, nil
}

func telemetryLatency(s *ish.PersistenceStore) (map[string]any, error) {
	res, err := s.GetCommitLatencyPercentiles(ish.PersistenceTelemetryRequest{})
	if err != nil {
		return nil, err
	}
	return res.Extra, nil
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
	return c.AgentRun(context.Background(), request, ish.AgentHandlers{})
}

// rawProbe runs one operation and returns Rust's answer as an object exactly as given (no typed decode between).
func rawProbe(client *IshClient, op string, payload map[string]any) (map[string]any, error) {
	raw, err := encodeJSON(payload)
	if err != nil {
		return nil, ish.NewError(err.Error(), "invalid_argument", nil, nil)
	}
	data, err := rawInvoke(op, []byte(raw))
	if err != nil {
		return nil, err
	}
	return asMap(data), nil
}
