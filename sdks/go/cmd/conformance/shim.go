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
	c, err := ish.Open("")
	if err != nil {
		return nil, err
	}
	return &IshClient{c: c}, nil
}

func (c *IshClient) Close() error { return c.c.Close() }

func (c *IshClient) Invoke(op string, payload any) (map[string]any, error) {
	raw, err := c.c.Invoke(op, payload)
	if err != nil {
		return nil, err
	}
	var data any
	if err := decodeJSON(string(raw), &data); err != nil {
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
	out := ish.AgentRequest{PolicyDecision: r.PolicyDecision, Lifecycle: r.Lifecycle, Model: r.ModelCallback,
		Request: ish.AgentRunRequest{Model: r.Model, ReasoningEffort: r.ReasoningEffort, Extra: r.AdditionalProperties}}
	if r.AgentName != "" {
		out.Request.AgentName = &r.AgentName
	}
	for _, t := range r.Tools {
		out.Tools = append(out.Tools, ish.AgentTool{Execute: t.Execute,
			Descriptor: ish.AgentRunRequestToolsItem{Name: t.Name, Extra: t.AdditionalProperties}})
	}
	for _, s := range r.Subagents {
		out.Subagents = append(out.Subagents, ish.AgentSubagent{Name: s.Name, Description: s.Description,
			ReturnDirect: s.ReturnDirect, RequiresApproval: s.RequiresApproval, Execute: s.HostExecute})
	}
	return out
}

func (c *IshClient) Run(ctx context.Context, req AgentRunRequest) (map[string]any, error) {
	return decodeRun(c.c.RunRaw(ctx, req.toSDK()))
}

func (c *IshClient) Stream(ctx context.Context, req AgentRunRequest, onEvent func(map[string]any)) (map[string]any, error) {
	return decodeRun(c.c.StreamRaw(ctx, req.toSDK(), func(event map[string]any) error {
		onEvent(event)
		return nil
	}))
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
func entryMap(e *ish.ContextGetResponseEntry) (map[string]any, bool) {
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
