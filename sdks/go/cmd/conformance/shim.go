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
type IshClient struct{ c *ish.Client }

func newClient() (*IshClient, error) {
	c, err := ish.OpenClient(ish.ClientOptions{})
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
		return ish.NewError("invalid_argument", err.Error())
	}
	return nil
}

// Invoke runs one operation through the typed client method the SDK generated for it.
func (c *IshClient) Invoke(op string, payload any) (map[string]any, error) {
	call, ok := typedCalls[op]
	if !ok {
		return nil, ish.NewError("invalid_argument", "the SDK has no client method for operation "+op)
	}
	raw, err := encodeJSON(payload)
	if err != nil {
		return nil, ish.NewError("invalid_argument", err.Error())
	}
	response, err := call(c.c, []byte(raw))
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
// toSDK maps them onto the SDK's ish.AgentRequest. All agent-run behaviour lives in the SDK (ish/agent_gen.go).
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
	Lifecycle            ish.LifecycleFunc
	ModelCallback        func(context.Context, map[string]any) (map[string]any, error)
	Model                *ish.ModelConfig
	ReasoningEffort      *string
	AdditionalProperties map[string]any
}

func (r AgentRunRequest) toSDK() ish.AgentRequest {
	out := ish.AgentRequest{Lifecycle: r.Lifecycle, ModelProvider: mapModel(r.ModelCallback),
		Model: r.Model, ReasoningEffort: r.ReasoningEffort, Extra: r.AdditionalProperties}
	if r.PolicyDecision != nil { // a nil func in the handler interface would be a policy engine that cannot answer
		out.PolicyEngine = ish.PolicyDecisionFunc(r.PolicyDecision)
	}
	if r.AgentName != "" {
		out.AgentName = &r.AgentName
	}
	for _, t := range r.Tools {
		tool := ish.Tool{Name: t.Name, Extra: t.AdditionalProperties}
		if t.Execute != nil { // a Rust operation tool has no host executor
			tool.Execute = ish.ToolFunc(t.Execute)
		}
		out.Tools = append(out.Tools, tool)
	}
	for _, s := range r.Subagents {
		// the upstream executor sees the invocation Rust passed: the subagent, its prompt and context, the delegation
		name, execute := s.Name, s.HostExecute
		host, err := ish.NewHostSubagent(name, s.Description, ish.HostSubagentFunc(func(ctx context.Context, task string, taskContext *string) (any, error) {
			args := map[string]any{"subagent_name": name, "prompt": task, "context": nil}
			if taskContext != nil {
				args["context"] = *taskContext
			}
			if d := ish.DelegationFromContext(ctx); d != nil {
				args["delegation"] = d
			}
			return execute(ctx, args)
		}), map[string]any{})
		if err != nil {
			panic(err)
		}
		host.ReturnDirect, host.RequiresApproval = s.ReturnDirect, s.RequiresApproval
		out.AddSubagent(host)
	}
	return out
}

func (c *IshClient) Run(ctx context.Context, req AgentRunRequest) (map[string]any, error) {
	return decodeRunResponse(c.c.Run(ctx, req.toSDK()))
}

func (c *IshClient) Stream(ctx context.Context, req AgentRunRequest, onEvent func(map[string]any)) (map[string]any, error) {
	return decodeRunResponse(c.c.StreamTo(ctx, req.toSDK(), ish.EventFunc(func(event ish.StreamEvent) error {
		raw, err := json.Marshal(event)
		if err != nil {
			return err
		}
		var asMap map[string]any
		if err := json.Unmarshal(raw, &asMap); err != nil {
			return err
		}
		onEvent(asMap)
		return nil
	})))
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
