package ish

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"net"
	"net/http"
	"os"
	"strings"
	"sync"
	"time"
)

// PermissionRule defines a glob-based filesystem read/write rule.
type PermissionRule struct {
	Paths      []string `json:"paths"`
	Operations []string `json:"operations"`
	Mode       string   `json:"mode"`
}

// RegisterAccessRule defines a register/data-plane access control rule.
type RegisterAccessRule struct {
	AgentPattern      string `json:"agent_pattern"`
	SourceToolPattern string `json:"source_tool_pattern"`
	TargetToolPattern string `json:"target_tool_pattern,omitempty"`
	Mode              string `json:"mode"`
}

// PolicyDecision normalizes a host authorization/sanitization policy response.
type PolicyDecision struct {
	Allowed          bool    `json:"allowed"`
	Reason           *string `json:"reason,omitempty"`
	SanitizedPayload *string `json:"sanitized_payload,omitempty"`
}

// DataPlanePolicyError indicates a host data-plane callback or normalization failure.
type DataPlanePolicyError struct {
	Message string
	Cause   error
}

func (e *DataPlanePolicyError) Error() string { return e.Message }
func (e *DataPlanePolicyError) Unwrap() error { return e.Cause }

// PermissionsManager wraps Rust's permissions.* rule evaluator.
type PermissionsManager struct {
	client *IshClient
	Handle string
	closed bool
}

func NewPermissionsManager(client *IshClient, rules []PermissionRule, defaultMode string) (*PermissionsManager, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{"rules": rules}
	if defaultMode != "" {
		payload["default_mode"] = defaultMode
	}
	res, err := client.Invoke("permissions.create", payload)
	if err != nil {
		return nil, err
	}
	return &PermissionsManager{client: client, Handle: asString(res["handle"])}, nil
}

func (p *PermissionsManager) Explain(operation string, path string) (map[string]any, error) {
	if p.closed {
		return nil, errors.New("PermissionsManager is closed")
	}
	return p.client.Invoke("permissions.check", map[string]any{"handle": p.Handle, "operation": operation, "path": path})
}

func (p *PermissionsManager) Check(operation string, path string) (bool, error) {
	res, err := p.Explain(operation, path)
	if err != nil {
		return false, err
	}
	a, _ := res["allowed"].(bool)
	return a, nil
}

func (p *PermissionsManager) CheckFileTool(toolName string, path string) (*bool, error) {
	if p.closed {
		return nil, errors.New("PermissionsManager is closed")
	}
	res, err := p.client.Invoke("permissions.check_file_tool", map[string]any{"handle": p.Handle, "tool_name": toolName, "path": path})
	if err != nil {
		return nil, err
	}
	b, ok := res["allowed"].(bool)
	if !ok || res["allowed"] == nil {
		return nil, nil
	}
	return &b, nil
}

func (p *PermissionsManager) ExplainFileTool(toolName string, path string) (map[string]any, bool, error) {
	if p.closed {
		return nil, false, errors.New("PermissionsManager is closed")
	}
	res, err := p.client.Invoke("permissions.explain_file_tool", map[string]any{"handle": p.Handle, "tool_name": toolName, "path": path})
	if err != nil {
		return nil, false, err
	}
	d, _ := res["decision"].(map[string]any)
	return d, d != nil, nil
}

func (p *PermissionsManager) CheckToolCall(toolName string, inputPayload map[string]any) (map[string]any, error) {
	if p.closed {
		return nil, errors.New("PermissionsManager is closed")
	}
	return p.client.Invoke("permissions.check_tool_call", map[string]any{"handle": p.Handle, "tool_name": toolName, "input_payload": inputPayload})
}

func (p *PermissionsManager) Close() error {
	if p.closed {
		return nil
	}
	p.closed = true
	_, err := p.client.Invoke("permissions.remove", map[string]any{"handle": p.Handle})
	return err
}

// DataPlanePolicy wraps Rust's data_policy.* handle and optional host decision callback.
type DataPlanePolicy struct {
	client       *IshClient
	Handle       string
	policyEngine PolicyDecisionFunc
	closed       bool
}

func NewDataPlanePolicy(client *IshClient, rules []RegisterAccessRule, defaultMode string, maskSecrets bool, maskPII bool, customPatterns [][]string, policyEngine PolicyDecisionFunc) (*DataPlanePolicy, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	if rules == nil {
		rules = []RegisterAccessRule{}
	}
	if customPatterns == nil {
		customPatterns = [][]string{}
	}
	payload := map[string]any{
		"rules":           rules,
		"mask_secrets":    maskSecrets,
		"mask_pii":        maskPII,
		"custom_patterns": customPatterns,
	}
	if defaultMode != "" {
		payload["default_mode"] = defaultMode
	}
	res, err := client.Invoke("data_policy.create", payload)
	if err != nil {
		return nil, err
	}
	return &DataPlanePolicy{client: client, Handle: asString(res["handle"]), policyEngine: policyEngine}, nil
}

func (d *DataPlanePolicy) hasCustomEngine() bool {
	return d != nil && d.policyEngine != nil
}

func (d *DataPlanePolicy) evaluateHostCallback(request map[string]any) (any, error) {
	if d.closed {
		return nil, &DataPlanePolicyError{Message: "DataPlanePolicy is closed"}
	}
	if d.policyEngine == nil {
		return nil, &DataPlanePolicyError{Message: "No custom policy engine is configured"}
	}
	res, err := d.policyEngine(request)
	if err != nil {
		if action, _ := request["action"].(string); action == "authorize" && !strings.HasPrefix(err.Error(), "StreamCancelled:") {
			return false, nil
		}
		return nil, &DataPlanePolicyError{Message: "Custom policy callback failed", Cause: err}
	}
	return res, nil
}

func (d *DataPlanePolicy) Check(agentName string, sourceTool string, targetTool string, payload string) (bool, error) {
	if d.closed {
		return false, errors.New("DataPlanePolicy is closed")
	}
	if d.policyEngine != nil {
		result, err := d.client.Invoke("data_policy.payload_length", map[string]any{"payload": payload})
		if err != nil {
			return false, nil
		}
		count, ok := result["payload_length"].(json.Number)
		if !ok {
			return false, nil
		}
		length, err := count.Int64()
		if err != nil {
			return false, nil
		}
		raw, err := d.policyEngine(map[string]any{
			"calling_agent":  agentName,
			"source_tool":    sourceTool,
			"target_tool":    targetTool,
			"payload_length": int(length),
		})
		if err != nil {
			return false, nil
		}
		norm, err := d.client.Invoke("data_policy.normalize_callback_result", map[string]any{"action": "authorize", "result": raw})
		if err != nil {
			return false, nil
		}
		allowed, _ := norm["allowed"].(bool)
		return allowed, nil
	}
	res, err := d.client.Invoke("data_policy.check", map[string]any{
		"handle": d.Handle, "agent_name": agentName, "source_tool": sourceTool, "target_tool": targetTool,
	})
	if err != nil {
		return false, err
	}
	allowed, _ := res["allowed"].(bool)
	return allowed, nil
}

func (d *DataPlanePolicy) Sanitize(payload string, callingAgent string, sourceTool string, targetTool string) (string, error) {
	if d.closed {
		return "", errors.New("DataPlanePolicy is closed")
	}
	if d.policyEngine != nil {
		req := map[string]any{"action": "sanitize", "payload": payload}
		if callingAgent != "" {
			req["calling_agent"] = callingAgent
		}
		if sourceTool != "" {
			req["source_tool"] = sourceTool
		}
		if targetTool != "" {
			req["target_tool"] = targetTool
		}
		raw, err := d.policyEngine(req)
		if err != nil {
			return "", &DataPlanePolicyError{Message: "Custom sanitization callback failed", Cause: err}
		}
		dec, err := d.client.Invoke("data_policy.normalize_callback_result", map[string]any{"action": "sanitize", "result": raw})
		if err != nil {
			return "", &DataPlanePolicyError{Message: "Invalid custom policy callback result", Cause: err}
		}
		if allowed, _ := dec["allowed"].(bool); !allowed {
			reason := asString(dec["reason"])
			if reason == "" {
				reason = "Custom policy denied sanitization"
			}
			return "", errors.New(reason)
		}
		if s, ok := dec["sanitized_payload"].(string); ok {
			return s, nil
		}
	}
	res, err := d.client.Invoke("data_policy.sanitize", map[string]any{"handle": d.Handle, "payload": payload})
	if err != nil {
		return "", err
	}
	return asString(res["sanitized"]), nil
}

func (d *DataPlanePolicy) Close() error {
	if d.closed {
		return nil
	}
	d.closed = true
	_, err := d.client.Invoke("handle.close", map[string]any{"handle": d.Handle})
	return err
}

// SecretMasker wraps Rust's security.masker.* tokenization and capability unmasking.
type SecretMasker struct {
	client *IshClient
	Handle string
	closed bool
}

func NewSecretMasker(client *IshClient, knownSecrets []string, sessionID string, tenantID string, defaultTTLSecs float64) (*SecretMasker, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	if knownSecrets == nil {
		knownSecrets = []string{}
	}
	payload := map[string]any{"known_secrets": knownSecrets}
	if defaultTTLSecs != 0 {
		payload["default_ttl_secs"] = defaultTTLSecs
	}
	if sessionID != "" {
		payload["session_id"] = sessionID
	}
	if tenantID != "" {
		payload["tenant_id"] = tenantID
	}
	res, err := client.Invoke("security.masker.create", payload)
	if err != nil {
		return nil, err
	}
	return &SecretMasker{client: client, Handle: asString(res["handle"])}, nil
}

func (m *SecretMasker) Info() (map[string]any, error) {
	if m.closed {
		return nil, errors.New("SecretMasker is closed")
	}
	return m.client.Invoke("security.masker.info", map[string]any{"handle": m.Handle})
}

func (m *SecretMasker) HasToken(token string) (bool, error) {
	if m.closed {
		return false, errors.New("SecretMasker is closed")
	}
	res, err := m.client.Invoke("security.masker.has", map[string]any{"handle": m.Handle, "token": token})
	if err != nil {
		return false, err
	}
	h, _ := res["has_token"].(bool)
	return h, nil
}

func (m *SecretMasker) IsValidToken(token string) (bool, error) {
	if m.closed {
		return false, errors.New("SecretMasker is closed")
	}
	res, err := m.client.Invoke("security.masker.valid", map[string]any{"handle": m.Handle, "token": token})
	if err != nil {
		return false, err
	}
	v, _ := res["valid"].(bool)
	return v, nil
}

func (m *SecretMasker) Register(secret string, provenance string) (string, error) {
	if m.closed {
		return "", errors.New("SecretMasker is closed")
	}
	payload := map[string]any{"handle": m.Handle, "secret": secret}
	if provenance != "" {
		payload["provenance"] = provenance
	}
	res, err := m.client.Invoke("security.masker.register", payload)
	if err != nil {
		return "", err
	}
	return asString(res["reference"]), nil
}

func (m *SecretMasker) RegisterCapability(secret string, provenance string, callingPrincipal string, allowedTargets []string, allowedArgumentPaths []string, ttlSecs *float64) (string, error) {
	if m.closed {
		return "", errors.New("SecretMasker is closed")
	}
	payload := map[string]any{
		"handle": m.Handle,
		"secret": secret,
	}
	if provenance != "" {
		payload["provenance"] = provenance
	}
	if callingPrincipal != "" {
		payload["calling_principal"] = callingPrincipal
	}
	if allowedTargets != nil {
		payload["allowed_targets"] = allowedTargets
	}
	if allowedArgumentPaths != nil {
		payload["allowed_argument_paths"] = allowedArgumentPaths
	}
	if ttlSecs != nil {
		payload["ttl_secs"] = *ttlSecs
	}
	res, err := m.client.Invoke("security.masker.register_capability", payload)
	if err != nil {
		return "", err
	}
	return asString(res["reference"]), nil
}

func (m *SecretMasker) Mask(text string, provenance string) (string, error) {
	if m.closed {
		return "", errors.New("SecretMasker is closed")
	}
	payload := map[string]any{"handle": m.Handle, "text": text}
	if provenance != "" {
		payload["provenance"] = provenance
	}
	res, err := m.client.Invoke("security.masker.mask", payload)
	if err != nil {
		return "", err
	}
	return asString(res["text"]), nil
}

func (m *SecretMasker) Unmask(text string, principal string, targetTool string, policyHandle string) (string, error) {
	if m.closed {
		return "", errors.New("SecretMasker is closed")
	}
	payload := map[string]any{"handle": m.Handle, "text": text}
	if principal != "" {
		payload["principal"] = principal
	}
	if targetTool != "" {
		payload["target_tool"] = targetTool
	}
	if policyHandle != "" {
		payload["policy_handle"] = policyHandle
	}
	res, err := m.client.Invoke("security.masker.unmask", payload)
	if err != nil {
		return "", err
	}
	return asString(res["text"]), nil
}

func (m *SecretMasker) ResolveSecretReference(token string, principal string, targetTool string, argumentPath string, policyHandle string) (string, error) {
	if m.closed {
		return "", errors.New("SecretMasker is closed")
	}
	payload := map[string]any{"handle": m.Handle, "token": token}
	if principal != "" {
		payload["principal"] = principal
	}
	if targetTool != "" {
		payload["target_tool"] = targetTool
	}
	if argumentPath != "" {
		payload["argument_path"] = argumentPath
	}
	if policyHandle != "" {
		payload["policy_handle"] = policyHandle
	}
	res, err := m.client.Invoke("security.masker.resolve", payload)
	if err != nil {
		return "", err
	}
	return asString(res["secret"]), nil
}

func (m *SecretMasker) UnmaskNested(value any, principal string, targetTool string, argumentPath string, policyHandle string, failClosed bool) (map[string]any, error) {
	if m.closed {
		return nil, errors.New("SecretMasker is closed")
	}
	payload := map[string]any{"handle": m.Handle, "value": value, "fail_closed": failClosed}
	if principal != "" {
		payload["principal"] = principal
	}
	if targetTool != "" {
		payload["target_tool"] = targetTool
	}
	if argumentPath != "" {
		payload["argument_path"] = argumentPath
	}
	if policyHandle != "" {
		payload["policy_handle"] = policyHandle
	}
	return m.client.Invoke("security.masker.unmask_nested", payload)
}

func (m *SecretMasker) Revoke(token string) (bool, error) {
	if m.closed {
		return false, errors.New("SecretMasker is closed")
	}
	res, err := m.client.Invoke("security.masker.revoke", map[string]any{"handle": m.Handle, "token": token})
	if err != nil {
		return false, err
	}
	r, _ := res["revoked"].(bool)
	return r, nil
}

func (m *SecretMasker) Close() error {
	if m.closed {
		return nil
	}
	m.closed = true
	_, err := m.client.Invoke("handle.close", map[string]any{"handle": m.Handle})
	return err
}

// SecurityClient wraps stateless Rust security sanitization and network domain checks.
type SecurityClient struct {
	client *IshClient
}

func NewSecurityClient(client *IshClient) *SecurityClient {
	return &SecurityClient{client: client}
}

func (s *SecurityClient) Sanitize(payload string, maskSecrets bool, maskPII bool) (string, error) {
	res, err := s.client.Invoke("security.sanitize", map[string]any{
		"payload": payload, "mask_secrets": maskSecrets, "mask_pii": maskPII,
	})
	if err != nil {
		return "", err
	}
	return asString(res["sanitized"]), nil
}

func (s *SecurityClient) CheckDomain(url string, allowedDomains []string, defaultAllow bool) (bool, error) {
	if allowedDomains == nil {
		allowedDomains = []string{}
	}
	res, err := s.client.Invoke("security.check_domain", map[string]any{
		"url": url, "allowed_domains": allowedDomains, "default_allow": defaultAllow,
	})
	if err != nil {
		return false, err
	}
	a, _ := res["allowed"].(bool)
	return a, nil
}

// GuardrailChecker wraps Rust's guardrail.create and guardrail.check.
type GuardrailChecker struct {
	client *IshClient
	Handle string
	closed bool
}

func NewGuardrailChecker(client *IshClient, deniedCommands []string, blockedKeywords []string) (*GuardrailChecker, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	if deniedCommands == nil {
		deniedCommands = []string{}
	}
	if blockedKeywords == nil {
		blockedKeywords = []string{}
	}
	res, err := client.Invoke("guardrail.create", map[string]any{
		"denied_commands": deniedCommands, "blocked_keywords": blockedKeywords,
	})
	if err != nil {
		return nil, err
	}
	return &GuardrailChecker{client: client, Handle: asString(res["handle"])}, nil
}

func (g *GuardrailChecker) Check(payload string) (map[string]any, error) {
	if g.closed {
		return nil, errors.New("GuardrailChecker is closed")
	}
	res, err := g.client.Invoke("guardrail.check", map[string]any{"handle": g.Handle, "payload": payload})
	if err != nil {
		return nil, err
	}
	v, ok := res["violation"].(map[string]any)
	if !ok || res["violation"] == nil {
		return nil, nil
	}
	return v, nil
}

func (g *GuardrailChecker) Close() error {
	if g.closed {
		return nil
	}
	g.closed = true
	_, err := g.client.Invoke("handle.close", map[string]any{"handle": g.Handle})
	return err
}

// CycleDetector wraps Rust's cycle_detector.* circuit breaker tracking.
type CycleDetector struct {
	client *IshClient
	Handle string
	closed bool
}

func NewCycleDetector(client *IshClient, maxRepeatedCalls int, windowSize int) (*CycleDetector, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	res, err := client.Invoke("cycle_detector.create", map[string]any{
		"max_repeated_calls": maxRepeatedCalls, "window_size": windowSize,
	})
	if err != nil {
		return nil, err
	}
	return &CycleDetector{client: client, Handle: asString(res["handle"])}, nil
}

func (c *CycleDetector) Record(toolName string, payloadHash string) (map[string]any, error) {
	if c.closed {
		return nil, errors.New("CycleDetector is closed")
	}
	return c.client.Invoke("cycle_detector.record", map[string]any{
		"handle": c.Handle, "tool_name": toolName, "payload_hash": payloadHash,
	})
}

func (c *CycleDetector) RecordEvent(toolName string, payload any) (map[string]any, error) {
	if c.closed {
		return nil, errors.New("CycleDetector is closed")
	}
	raw, err := encodeJSONValue(payload)
	if err != nil {
		return nil, err
	}
	return c.client.Invoke("cycle_detector.record_event", map[string]any{
		"handle": c.Handle, "tool_name": toolName, "payload_json": raw,
	})
}

func (c *CycleDetector) BeforeTool(toolName string, payload any, action ...string) (map[string]any, error) {
	if c.closed {
		return nil, errors.New("CycleDetector is closed")
	}
	mode := "raise"
	if len(action) > 0 {
		mode = action[0]
	}
	return c.client.Invoke("cycle_detector.before_tool", map[string]any{
		"handle": c.Handle, "tool_name": toolName, "payload": payload, "action": mode,
	})
}

func (c *CycleDetector) History() ([]map[string]any, error) {
	if c.closed {
		return nil, errors.New("CycleDetector is closed")
	}
	res, err := c.client.Invoke("cycle_detector.history", map[string]any{"handle": c.Handle})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["cycles"]), nil
}

func (c *CycleDetector) Close() error {
	if c.closed {
		return nil
	}
	c.closed = true
	_, err := c.client.Invoke("handle.close", map[string]any{"handle": c.Handle})
	return err
}

// PlanStep describes a step inside Plan.
type PlanStep struct {
	ID     string  `json:"id"`
	Title  string  `json:"title"`
	Status string  `json:"status"`
	Notes  *string `json:"notes,omitempty"`
}

// Plan manages structured execution plan state in Rust.
type Plan struct {
	client *IshClient
	Handle string
	closed bool
}

func NewPlan(client *IshClient) (*Plan, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	res, err := client.Invoke("plan.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	return &Plan{client: client, Handle: asString(res["handle"])}, nil
}

func (p *Plan) Update(steps []PlanStep) (string, error) {
	if p.closed {
		return "", errors.New("Plan is closed")
	}
	res, err := p.client.Invoke("plan.update", map[string]any{"handle": p.Handle, "steps": steps})
	if err != nil {
		return "", err
	}
	return asString(res["markdown"]), nil
}

func (p *Plan) Steps() ([]PlanStep, error) {
	if p.closed {
		return nil, errors.New("Plan is closed")
	}
	res, err := p.client.Invoke("plan.steps", map[string]any{"handle": p.Handle})
	if err != nil {
		return nil, err
	}
	rows := toMapSlice(res["steps"])
	out := make([]PlanStep, 0, len(rows))
	for _, r := range rows {
		var notes *string
		if s, ok := r["notes"].(string); ok {
			notes = &s
		}
		out = append(out, PlanStep{
			ID:     asString(r["id"]),
			Title:  asString(r["title"]),
			Status: asString(r["status"]),
			Notes:  notes,
		})
	}
	return out, nil
}

func (p *Plan) ToMarkdown() (string, error) {
	if p.closed {
		return "", errors.New("Plan is closed")
	}
	res, err := p.client.Invoke("plan.markdown", map[string]any{"handle": p.Handle})
	if err != nil {
		return "", err
	}
	return asString(res["markdown"]), nil
}

func (p *Plan) AgentTools() ([]AgentTool, error) {
	if p.closed {
		return nil, errors.New("Plan is closed")
	}
	res, err := p.client.Invoke("plan.markdown", map[string]any{"handle": p.Handle})
	if err != nil {
		return nil, err
	}
	return decodeAgentTools(res["tools"])
}

func (p *Plan) Close() error {
	if p.closed {
		return nil
	}
	p.closed = true
	_, err := p.client.Invoke("handle.close", map[string]any{"handle": p.Handle})
	return err
}

// WasiResult reports output from Sandbox.RunWasiModule.
type WasiResult struct {
	ExitCode        int
	TimedOut        bool
	OutputTruncated bool
	Stdout          []byte
	Stderr          []byte
}

// ProcessExecution reports output from Sandbox process execution.
type ProcessExecution struct {
	Stdout           string
	Stderr           string
	ExitCode         *int
	TimedOut         bool
	IsolationBackend *string
}

// Sandbox wraps Rust's sandbox.* filesystem, process, kernel-isolation, and WASI execution APIs.
type Sandbox struct {
	client                 *IshClient
	Handle                 string
	KernelIsolationBackend *string
	closed                 bool
}

func NewSandbox(client *IshClient, rootDir string) (*Sandbox, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{}
	if rootDir != "" {
		payload["root_dir"] = rootDir
	}
	res, err := client.Invoke("sandbox.create", payload)
	if err != nil {
		return nil, err
	}
	var backend *string
	if b, ok := res["kernel_isolation_backend"].(string); ok {
		backend = &b
	}
	return &Sandbox{client: client, Handle: asString(res["handle"]), KernelIsolationBackend: backend}, nil
}

func (s *Sandbox) ReadFile(path string, offset int, limit int) (string, error) {
	return s.output("sandbox.read_file", map[string]any{"handle": s.Handle, "path": path, "offset": offset, "limit": limit})
}

// EvaluateExpression evaluates a restricted expression using the shared Rust evaluator.
func (s *Sandbox) EvaluateExpression(code string) (string, error) {
	if s.closed {
		return "", errors.New("Sandbox is closed")
	}
	res, err := s.client.Invoke("sandbox.eval_expression", map[string]any{"code": code})
	if err != nil {
		return "", err
	}
	return asString(res["output"]), nil
}

type DecisionsClient struct {
	client   *IshClient
	defaults map[string]any
}

func NewDecisionsClient(client *IshClient, defaults map[string]any) (*DecisionsClient, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	d := map[string]any{}
	for k, v := range defaults {
		d[k] = v
	}
	return &DecisionsClient{client, d}, nil
}
func (d *DecisionsClient) Decide(input string, questions []any, options map[string]any) (map[string]any, error) {
	p := maps.Clone(d.defaults)
	if p == nil {
		p = make(map[string]any)
	}
	for k, v := range options {
		p[k] = v
	}
	p["input"] = input
	p["questions"] = questions
	return d.client.Invoke("model.decide", p)
}

type RemoteAgent struct {
	client  *IshClient
	URL     string
	Name    string
	APIKey  string
	Timeout time.Duration
}

func NewRemoteAgent(client *IshClient, url string, options map[string]any) (*RemoteAgent, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	r := &RemoteAgent{client: client, URL: url, Name: "remote_agent"}
	if v, ok := options["name"].(string); ok && v != "" {
		r.Name = v
	}
	if v, ok := options["api_key"].(string); ok {
		r.APIKey = v
	}
	switch v := options["timeout"].(type) {
	case time.Duration:
		r.Timeout = v
	case float64:
		r.Timeout = time.Duration(v * float64(time.Second))
	case int:
		r.Timeout = time.Duration(v) * time.Second
	case int64:
		r.Timeout = time.Duration(v) * time.Second
	}
	return r, nil
}
func (r *RemoteAgent) Run(prompt string) (map[string]any, error) {
	payload := map[string]any{"url": r.URL, "prompt": prompt, "api_key": r.APIKey}
	if r.Timeout != 0 {
		payload["timeout"] = r.Timeout.Seconds()
	}
	out, err := r.client.Invoke("remote_agent.run", payload)
	if err != nil {
		return nil, err
	}
	v, ok := out["result"].(map[string]any)
	if !ok {
		return nil, errors.New("Rust returned no remote agent result")
	}
	return v, nil
}
func (r *RemoteAgent) Call(task string) (string, error) {
	v, e := r.Run(task)
	if e != nil {
		return "", e
	}
	return asString(v["content"]), nil
}

func (s *Sandbox) ProcessOptions(options map[string]any) (map[string]any, error) {
	if s.closed {
		return nil, errors.New("Sandbox is closed")
	}
	return s.client.Invoke("sandbox.process.options", options)
}
func (s *Sandbox) FormatProcessOutput(options map[string]any) (string, error) {
	if s.closed {
		return "", errors.New("Sandbox is closed")
	}
	out, err := s.client.Invoke("sandbox.process.format", options)
	if err != nil {
		return "", err
	}
	return asString(out["text"]), nil
}

func (s *Sandbox) WriteFile(path string, content string) (string, error) {
	return s.output("sandbox.write_file", map[string]any{"handle": s.Handle, "path": path, "content": content})
}

func (s *Sandbox) EditFile(path string, target string, replacement string) (string, error) {
	return s.output("sandbox.edit_file", map[string]any{"handle": s.Handle, "path": path, "target": target, "replacement": replacement})
}

func (s *Sandbox) Delete(path string, recursive bool) (string, error) {
	return s.output("sandbox.delete", map[string]any{"handle": s.Handle, "path": path, "recursive": recursive})
}

func (s *Sandbox) List(path string) (string, error) {
	payload := map[string]any{"handle": s.Handle}
	if path != "" {
		payload["path"] = path
	}
	return s.output("sandbox.ls", payload)
}

func (s *Sandbox) Glob(pattern string, path string) (string, error) {
	payload := map[string]any{"handle": s.Handle}
	if pattern != "" {
		payload["pattern"] = pattern
	}
	if path != "" {
		payload["path"] = path
	}
	return s.output("sandbox.glob", payload)
}

func (s *Sandbox) Grep(query string, path string, caseSensitive bool) (string, error) {
	payload := map[string]any{"handle": s.Handle, "query": query, "case_sensitive": caseSensitive}
	if path != "" {
		payload["path"] = path
	}
	return s.output("sandbox.grep", payload)
}

func (s *Sandbox) AgentTools() ([]AgentTool, error) {
	if s.closed {
		return nil, errors.New("Sandbox is closed")
	}
	res, err := s.client.Invoke("sandbox.tools", map[string]any{})
	if err != nil {
		return nil, err
	}
	tools, err := decodeAgentTools(res["tools"])
	if err != nil {
		return nil, err
	}
	for i := range tools {
		if tools[i].BasePayload == nil {
			tools[i].BasePayload = map[string]any{}
		}
		tools[i].BasePayload["handle"] = s.Handle
	}
	return tools, nil
}

func (s *Sandbox) ExecuteProcess(command string, timeout time.Duration, cpuTimeSeconds *uint64, memoryBytes *uint64) (ProcessExecution, error) {
	return s.execProc(command, timeout, cpuTimeSeconds, memoryBytes, false, false, true)
}

func (s *Sandbox) ExecuteProcessSandbox(command string, timeout time.Duration, cpuTimeSeconds *uint64, memoryBytes *uint64) (ProcessExecution, error) {
	return s.execProc(command, timeout, cpuTimeSeconds, memoryBytes, true, false, true)
}

func (s *Sandbox) ExecuteKernelProcess(command string, timeout time.Duration, cpuTimeSeconds *uint64, memoryBytes *uint64, network bool, processSandbox bool) (ProcessExecution, error) {
	return s.execProc(command, timeout, cpuTimeSeconds, memoryBytes, processSandbox, true, network)
}

func (s *Sandbox) execProc(command string, timeout time.Duration, cpu *uint64, mem *uint64, procSandbox bool, kernel bool, network bool) (ProcessExecution, error) {
	if s.closed {
		return ProcessExecution{}, errors.New("Sandbox is closed")
	}
	payload := map[string]any{"handle": s.Handle, "command": command}
	if timeout != 0 {
		timeoutMs := timeout.Milliseconds()
		// Preserve even sub-millisecond negative durations as invalid input for
		// Rust's unsigned timeout validation instead of truncating them to zero.
		if timeout < 0 && timeoutMs == 0 {
			timeoutMs = -1
		}
		payload["timeout_ms"] = timeoutMs
	}
	if procSandbox {
		payload["process_sandbox"] = true
	}
	if kernel {
		payload["kernel_isolation"] = true
		payload["network"] = network
		payload["process_sandbox"] = procSandbox
	}
	if cpu != nil {
		if *cpu > 0 {
			payload["cpu_time_seconds"] = *cpu
		} else {
			payload["disable_cpu_limit"] = true
		}
	}
	if mem != nil {
		if *mem > 0 {
			payload["memory_bytes"] = *mem
		} else {
			payload["disable_memory_limit"] = true
		}
	}
	res, err := s.client.Invoke("sandbox.process.execute", payload)
	if err != nil {
		return ProcessExecution{}, err
	}
	var exitCode *int
	if res["exit_code"] != nil {
		ec := int(toInt64(res["exit_code"]))
		exitCode = &ec
	}
	var backend *string
	if b, ok := res["isolation_backend"].(string); ok {
		backend = &b
	}
	timedOut, _ := res["timed_out"].(bool)
	return ProcessExecution{
		Stdout:           asString(res["stdout"]),
		Stderr:           asString(res["stderr"]),
		ExitCode:         exitCode,
		TimedOut:         timedOut,
		IsolationBackend: backend,
	}, nil
}

func (s *Sandbox) AssessProfile(profile any, capabilities any) (map[string]any, error) {
	if s.closed {
		return nil, errors.New("Sandbox is closed")
	}
	return s.client.Invoke("sandbox.assess", map[string]any{"profile": profile, "capabilities": capabilities})
}

func (s *Sandbox) RunWasiModule(module []byte, profile any, args []string, env map[string]string, stdin []byte, fuelLimit *uint64) (WasiResult, error) {
	if s.closed {
		return WasiResult{}, errors.New("Sandbox is closed")
	}
	if args == nil {
		args = []string{}
	}
	if env == nil {
		env = map[string]string{}
	}
	payload := map[string]any{
		"module_b64": base64.StdEncoding.EncodeToString(module),
		"args":       args,
		"env":        env,
		"stdin_b64":  base64.StdEncoding.EncodeToString(stdin),
	}
	if profile != nil {
		payload["profile"] = profile
	}
	if fuelLimit != nil {
		payload["fuel_limit"] = *fuelLimit
	}
	res, err := s.client.Invoke("sandbox.wasm.execute", payload)
	if err != nil {
		return WasiResult{}, err
	}
	stdout, _ := base64.StdEncoding.DecodeString(asString(res["stdout_b64"]))
	stderr, _ := base64.StdEncoding.DecodeString(asString(res["stderr_b64"]))
	timedOut, _ := res["timed_out"].(bool)
	truncated, _ := res["output_truncated"].(bool)
	return WasiResult{
		ExitCode:        int(toInt64(res["exit_code"])),
		TimedOut:        timedOut,
		OutputTruncated: truncated,
		Stdout:          stdout,
		Stderr:          stderr,
	}, nil
}

func (s *Sandbox) output(op string, payload map[string]any) (string, error) {
	if s.closed {
		return "", errors.New("Sandbox is closed")
	}
	res, err := s.client.Invoke(op, payload)
	if err != nil {
		return "", err
	}
	return asString(res["output"]), nil
}

func (s *Sandbox) Close() error {
	if s.closed {
		return nil
	}
	s.closed = true
	_, err := s.client.Invoke("handle.close", map[string]any{"handle": s.Handle})
	return err
}

// WebFetchOptions customizes HTTP client settings for FetchWebPageWithOptions.
type WebFetchOptions struct {
	TimeoutSeconds   *float64
	MaxRedirects     *int
	UserAgent        string
	MaxResponseBytes *int64
}

// FetchWebPage fetches a URL via Rust's web.fetch_page operation.
func FetchWebPage(client *IshClient, url string, maxChars int) (string, error) {
	return FetchWebPageWithOptions(client, url, maxChars, WebFetchOptions{})
}

// FetchWebPageWithOptions fetches a URL with optional HTTP client overrides via Rust's web.fetch_page operation.
func FetchWebPageWithOptions(client *IshClient, url string, maxChars int, options WebFetchOptions) (string, error) {
	if client == nil {
		return "", errors.New("client must not be nil")
	}
	payload := map[string]any{"url": url, "max_chars": maxChars}
	if options.TimeoutSeconds != nil {
		payload["timeout_seconds"] = *options.TimeoutSeconds
	}
	if options.MaxRedirects != nil {
		payload["max_redirects"] = *options.MaxRedirects
	}
	if options.UserAgent != "" {
		payload["user_agent"] = options.UserAgent
	}
	if options.MaxResponseBytes != nil {
		payload["max_response_bytes"] = *options.MaxResponseBytes
	}
	res, err := client.Invoke("web.fetch_page", payload)
	if err != nil {
		return "", err
	}
	return asString(res["output"]), nil
}

// WebAgentTools returns Rust's web.tools descriptors.
func WebAgentTools(client *IshClient) ([]AgentTool, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	res, err := client.Invoke("web.tools", map[string]any{})
	if err != nil {
		return nil, err
	}
	return decodeAgentTools(res["tools"])
}

// EvalCase specifies evaluation assertions scored in Rust.
type EvalCase struct {
	Input                  string           `json:"input"`
	ID                     string           `json:"id,omitempty"`
	ExpectedTools          []string         `json:"expected_tools,omitempty"`
	ForbiddenTools         []string         `json:"forbidden_tools,omitempty"`
	ExpectedOutputContains string           `json:"expected_output_contains,omitempty"`
	ExpectedRegex          string           `json:"expected_regex,omitempty"`
	MaxTurns               *int             `json:"max_turns,omitempty"`
	MaxTokens              *int             `json:"max_tokens,omitempty"`
	ExpectedOutputSchema   any              `json:"expected_output_schema,omitempty"`
	ExpectedToolSequence   []string         `json:"expected_tool_sequence,omitempty"`
	ExpectedToolCalls      []map[string]any `json:"expected_tool_calls,omitempty"`
}

// EvalArtifactCase describes one captured evaluation case inside an artifact bundle.
type EvalArtifactCase struct {
	ID       string   `json:"id"`
	Observed any      `json:"observed"`
	Expected any      `json:"expected"`
	Input    string   `json:"input,omitempty"`
	Tags     []string `json:"tags,omitempty"`
}

// EvaluationClient wraps Rust's eval.* scoring, artifact, quality gate, and persistence APIs.
type EvaluationClient struct {
	client *IshClient
}

func NewEvaluationClient(client *IshClient) *EvaluationClient {
	return &EvaluationClient{client: client}
}

func (e *EvaluationClient) ParseJsonl(text string) ([]EvalCase, error) {
	out, err := e.client.Invoke("eval.parse_jsonl", map[string]any{"text": text})
	if err != nil {
		return nil, err
	}
	raw, err := encodeJSONValue(out["cases"])
	if err != nil {
		return nil, err
	}
	var cases []EvalCase
	err = json.Unmarshal([]byte(raw), &cases)
	return cases, err
}
func (e *EvaluationClient) FormatScoreboard(suite map[string]any) (string, error) {
	out, err := e.client.Invoke("eval.format_scoreboard", map[string]any{"suite": suite})
	if err != nil {
		return "", err
	}
	return asString(out["scoreboard"]), nil
}

func (e *EvaluationClient) CaseID(input string) (string, error) {
	res, err := e.client.Invoke("eval.case_id", map[string]any{"input": input})
	if err != nil {
		return "", err
	}
	return asString(res["id"]), nil
}

func (e *EvaluationClient) NormalizeConcurrency(concurrency *int) (int, error) {
	payload := map[string]any{}
	if concurrency != nil {
		payload["concurrency"] = *concurrency
	}
	res, err := e.client.Invoke("eval.normalize_concurrency", payload)
	if err != nil {
		return 0, err
	}
	return int(toInt64(res["concurrency"])), nil
}

func (e *EvaluationClient) ValidateCases(cases []EvalCase) ([]EvalCase, error) {
	res, err := e.client.Invoke("eval.validate_cases", map[string]any{"cases": cases})
	if err != nil {
		return nil, err
	}
	encoded, err := encodeJSONValue(res["cases"])
	if err != nil {
		return nil, err
	}
	var out []EvalCase
	if err := json.Unmarshal([]byte(encoded), &out); err != nil {
		return nil, err
	}
	return out, nil
}

func (e *EvaluationClient) EvaluateCase(request map[string]any) (map[string]any, error) {
	return e.client.Invoke("eval.case", request)
}

func (e *EvaluationClient) AssertCase(request map[string]any) (map[string]any, error) {
	return e.client.Invoke("eval.assert", request)
}

func (e *EvaluationClient) Aggregate(results []map[string]any) (map[string]any, error) {
	return e.client.Invoke("eval.aggregate", map[string]any{"results": results})
}

func (e *EvaluationClient) BuildArtifact(cases []EvalArtifactCase) (map[string]any, error) {
	return e.client.Invoke("eval.suite", map[string]any{"cases": cases})
}

func (e *EvaluationClient) finalizeRun(cases []EvalCase, captures []map[string]any, captureArtifact, captureInputs bool, handle, runID string) (map[string]any, error) {
	request := map[string]any{"cases": cases, "captures": captures, "capture_artifact": captureArtifact, "capture_inputs": captureInputs}
	if handle != "" {
		request["handle"], request["run_id"] = handle, runID
	}
	return e.client.Invoke("eval.suite", request)
}

func (e *EvaluationClient) ReplayArtifact(artifact map[string]any) (map[string]any, error) {
	response, err := e.client.Invoke("eval.replay_artifact", map[string]any{"artifact": artifact})
	if err != nil {
		return nil, err
	}
	replayed, ok := response["artifact"].(map[string]any)
	if !ok {
		return nil, errors.New("Rust returned no replay artifact")
	}
	return replayed, nil
}

func (e *EvaluationClient) AggregateByTag(artifact map[string]any) (map[string]any, error) {
	return e.client.Invoke("eval.aggregate_by_tag", map[string]any{"artifact": artifact})
}

func (e *EvaluationClient) QualityGate(artifact map[string]any, policy map[string]any) (map[string]any, error) {
	return e.client.Invoke("eval.quality_gate", map[string]any{"artifact": artifact, "policy": policy})
}

func (e *EvaluationClient) Diff(beforeArtifact map[string]any, afterArtifact map[string]any) (map[string]any, error) {
	beforeJSON, err := encodeJSONValue(beforeArtifact)
	if err != nil {
		return nil, err
	}
	afterJSON, err := encodeJSONValue(afterArtifact)
	if err != nil {
		return nil, err
	}
	return e.client.Invoke("eval.diff", map[string]any{
		"before_artifact_json": beforeJSON,
		"after_artifact_json":  afterJSON,
	})
}

func (e *EvaluationClient) SaveRun(persistenceHandle string, runID string, artifact map[string]any) (map[string]any, error) {
	artifactJSON, err := encodeJSONValue(artifact)
	if err != nil {
		return nil, err
	}
	_, err = e.client.Invoke("eval.run.save", map[string]any{
		"handle":        persistenceHandle,
		"run_id":        runID,
		"artifact_json": artifactJSON,
	})
	if err != nil {
		return nil, err
	}
	return artifact, nil
}

func (e *EvaluationClient) ClaimRun(persistenceHandle string, runID string) error {
	_, err := e.client.Invoke("eval.run.claim", map[string]any{"handle": persistenceHandle, "run_id": runID})
	return err
}

func (e *EvaluationClient) ReleaseRunClaim(persistenceHandle string, runID string) (bool, error) {
	res, err := e.client.Invoke("eval.run.release", map[string]any{"handle": persistenceHandle, "run_id": runID})
	if err != nil {
		return false, err
	}
	rel, _ := res["released"].(bool)
	return rel, nil
}

func (e *EvaluationClient) SaveClaimedRun(persistenceHandle string, runID string, artifact map[string]any) (map[string]any, error) {
	raw, err := encodeJSONValue(artifact)
	if err != nil {
		return nil, err
	}
	res, err := e.client.Invoke("eval.run.save_claimed", map[string]any{
		"handle": persistenceHandle, "run_id": runID, "artifact_json": raw,
	})
	if err != nil {
		return nil, err
	}
	var out map[string]any
	if err := decodeJSONString(asString(res["artifact_json"]), &out); err != nil {
		return nil, err
	}
	return out, nil
}

func (e *EvaluationClient) GetRun(persistenceHandle string, runID string) (map[string]any, bool, error) {
	res, err := e.client.Invoke("eval.run.get", map[string]any{"handle": persistenceHandle, "run_id": runID})
	if err != nil {
		return nil, false, err
	}
	s, ok := res["artifact_json"].(string)
	if !ok || res["artifact_json"] == nil {
		return nil, false, nil
	}
	var out map[string]any
	if err := decodeJSONString(s, &out); err != nil {
		return nil, false, err
	}
	return out, true, nil
}

func (e *EvaluationClient) ListRuns(persistenceHandle string, limit int) ([]map[string]any, error) {
	res, err := e.client.Invoke("eval.run.list", map[string]any{"handle": persistenceHandle, "limit": limit})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["runs"]), nil
}

// AgentEvaluator executes evaluation cases through a Go agent callback and scores results in Rust.
type AgentEvaluator struct {
	evaluation *EvaluationClient
	runAgent   func(ctx context.Context, input string) (map[string]any, error)
}

func NewAgentEvaluator(evaluation *EvaluationClient, runAgent func(ctx context.Context, input string) (map[string]any, error)) (*AgentEvaluator, error) {
	if evaluation == nil || runAgent == nil {
		return nil, errors.New("evaluation and runAgent are required")
	}
	return &AgentEvaluator{evaluation: evaluation, runAgent: runAgent}, nil
}

func (ev *AgentEvaluator) RunJsonl(ctx context.Context, path string, concurrency int) (map[string]any, error) {
	text, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	cases, err := ev.evaluation.ParseJsonl(string(text))
	if err != nil {
		return nil, err
	}
	return ev.RunCases(ctx, cases, concurrency, false, false, "", "")
}

func (ev *AgentEvaluator) RunCases(ctx context.Context, cases []EvalCase, concurrency int, captureArtifact bool, captureInputs bool, persistenceHandle string, runID string) (map[string]any, error) {
	prepareRequest := map[string]any{
		"cases": cases, "concurrency": concurrency,
		"capture_artifact": captureArtifact, "capture_inputs": captureInputs,
		"scheduler": true,
	}
	if persistenceHandle != "" || runID != "" {
		prepareRequest["handle"], prepareRequest["run_id"] = persistenceHandle, runID
	}
	prepared, err := ev.evaluation.client.Invoke("eval.run.prepare", prepareRequest)
	if err != nil {
		return nil, err
	}
	runHandle := asString(prepared["run_handle"])
	assignments, _ := prepared["assignments"].([]any)
	errs := make(chan error, len(assignments))
	var wg sync.WaitGroup
	for _, initial := range assignments {
		wg.Add(1)
		go func(initial map[string]any) {
			defer wg.Done()
			current := initial
			for current != nil {
				encoded, encodeErr := encodeJSONValue(current["case"])
				if encodeErr != nil {
					errs <- encodeErr
					return
				}
				var item EvalCase
				if decodeErr := json.Unmarshal([]byte(encoded), &item); decodeErr != nil {
					errs <- decodeErr
					return
				}
				timer, timerErr := ev.evaluation.client.Invoke("eval.run.record_case", map[string]any{"start_timer": true})
				if timerErr != nil {
					errs <- timerErr
					return
				}
				timerHandle := asString(timer["timer_handle"])
				agentResult, runErr := ev.runAgent(ctx, item.Input)
				if ctx.Err() != nil {
					_, _ = ev.evaluation.client.Invoke("eval.run.record_case", map[string]any{
						"run_handle": runHandle, "assignment_id": current["assignment_id"], "case": item,
						"agent_result": map[string]any{"cancelled": true}, "timer_handle": timerHandle,
					})
					errs <- ctx.Err()
					return
				}
				rawResult := agentResult
				if runErr != nil {
					rawResult = map[string]any{"execution_error": runErr.Error()}
				}
				recorded, recordErr := ev.evaluation.client.Invoke("eval.run.record_case", map[string]any{
					"run_handle": runHandle, "assignment_id": current["assignment_id"], "case": item,
					"agent_result": rawResult, "timer_handle": timerHandle,
				})
				if recordErr != nil {
					errs <- recordErr
					return
				}
				current = asMapValue(recorded["next_assignment"])
				if len(current) == 0 {
					current = nil
				}
			}
		}(asMapValue(initial))
	}
	wg.Wait()
	close(errs)
	var firstErr error
	for runErr := range errs {
		if firstErr == nil {
			firstErr = runErr
		}
	}
	if firstErr != nil {
		status := "failed"
		if errors.Is(firstErr, context.Canceled) || errors.Is(firstErr, context.DeadlineExceeded) || ctx.Err() != nil {
			status = "cancelled"
		}
		_, terminalizationErr := ev.evaluation.client.Invoke("eval.run.finish", map[string]any{"run_handle": runHandle, "status": status})
		if terminalizationErr != nil {
			firstErr = errors.Join(firstErr, fmt.Errorf("Rust failed to terminalize evaluation run: %w", terminalizationErr))
		}
		return nil, firstErr
	}
	finished, err := ev.evaluation.client.Invoke("eval.run.finish", map[string]any{"run_handle": runHandle, "status": "completed"})
	if err != nil {
		_, terminalizationErr := ev.evaluation.client.Invoke("eval.run.finish", map[string]any{"run_handle": runHandle, "status": "failed"})
		if terminalizationErr != nil {
			err = errors.Join(err, fmt.Errorf("Rust failed to terminalize evaluation run: %w", terminalizationErr))
		}
		return nil, err
	}
	return asMapValue(finished["result"]), nil
}

func asMapValue(value any) map[string]any {
	if result, ok := value.(map[string]any); ok {
		return result
	}
	return map[string]any{}
}

// EventBusEvent is delivered to EventBus Go handlers.
type EventBusEvent struct {
	EventID   string
	Topic     string
	Source    string
	Payload   any
	Timestamp float64
}

// EventDeliveryFailure captures a bounded diagnostic record when an EventBus handler fails.
type EventDeliveryFailure struct {
	EventID   string
	Topic     string
	Handler   string
	ErrorType string
	Timestamp float64
}

type eventRegistration struct {
	registrationID string
	callbackID     string
	handlerLabel   string
	handler        func(EventBusEvent) error
}

// EventBus wraps Rust's events.* pub/sub and bridges planned Rust callback IDs to Go handlers.
type EventBus struct {
	client        *IshClient
	Handle        string
	mu            sync.Mutex
	registrations []eventRegistration
	closed        bool
}

func NewEventBus(client *IshClient, topicGrammar *string, diagnosticCapacity int) (*EventBus, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{}
	if diagnosticCapacity != 0 {
		payload["diagnostic_capacity"] = diagnosticCapacity
	}
	if topicGrammar != nil {
		payload["grammar"] = *topicGrammar
	}
	res, err := client.Invoke("events.create", payload)
	if err != nil {
		return nil, err
	}
	return &EventBus{
		client: client,
		Handle: asString(res["handle"]),
	}, nil
}

func (b *EventBus) DeliveryFailures() []EventDeliveryFailure {
	res, err := b.client.Invoke("events.failures", map[string]any{"handle": b.Handle})
	if err != nil {
		return nil
	}
	rows := toMapSlice(res["failures"])
	out := make([]EventDeliveryFailure, 0, len(rows))
	for _, row := range rows {
		out = append(out, EventDeliveryFailure{EventID: asString(row["event_id"]), Topic: asString(row["topic"]), Handler: asString(row["handler"]), ErrorType: asString(row["error_type"]), Timestamp: toFloat64(row["timestamp"])})
	}
	return out
}

func (b *EventBus) ClearDeliveryFailures() {
	_, _ = b.client.Invoke("events.clear_failures", map[string]any{"handle": b.Handle})
}

// AgentTools returns the Rust-owned schemas for EventBus tools.
func (b *EventBus) AgentTools(agentName *string) ([]map[string]any, error) {
	payload := map[string]any{}
	if agentName != nil {
		payload["agent_name"] = *agentName
	}
	res, err := b.client.Invoke("events.agent_tools", payload)
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["tools"]), nil
}

// RunTool executes one Rust-defined EventBus agent tool action.
func (b *EventBus) RunTool(name string, arguments map[string]any, agentName *string) (string, error) {
	if b.closed {
		return "", errors.New("EventBus is closed")
	}
	payload := map[string]any{"handle": b.Handle, "name": name, "arguments": arguments}
	if agentName != nil {
		payload["agent_name"] = *agentName
	}
	res, err := b.client.Invoke("events.tool_action", payload)
	if err != nil {
		return "", err
	}
	return asString(res["text"]), nil
}

func (b *EventBus) Publish(topic string, payload any, source *string) (map[string]any, error) {
	if b.closed {
		return nil, errors.New("EventBus is closed")
	}
	req := map[string]any{"handle": b.Handle, "topic": topic, "payload": payload}
	if source != nil {
		req["source"] = *source
	}
	res, err := b.client.Invoke("events.publish", req)
	if err != nil {
		return nil, err
	}
	evt, _ := res["event"].(map[string]any)
	b.deliverCallbacks([]map[string]any{evt})
	return evt, nil
}

func (b *EventBus) PublishBatch(events []map[string]any, source *string) ([]map[string]any, error) {
	if b.closed {
		return nil, errors.New("EventBus is closed")
	}
	req := map[string]any{"handle": b.Handle, "events": events}
	if source != nil {
		req["source"] = *source
	}
	res, err := b.client.Invoke("events.publish_batch", req)
	if err != nil {
		return nil, err
	}
	published := toMapSlice(res["events"])
	b.deliverCallbacks(published)
	return published, nil
}

func (b *EventBus) Subscribe(pattern *string) (string, error) {
	if b.closed {
		return "", errors.New("EventBus is closed")
	}
	payload := map[string]any{"handle": b.Handle}
	if pattern != nil {
		payload["pattern"] = *pattern
	}
	res, err := b.client.Invoke("events.subscribe", payload)
	if err != nil {
		return "", err
	}
	return asString(res["subscription"]), nil
}

func (b *EventBus) SubscribeCallback(pattern *string, handler func(EventBusEvent) error) (func(), error) {
	if handler == nil {
		return nil, errors.New("handler must not be nil")
	}
	return b.subscribeCallback(pattern, fmt.Sprintf("go-func:%p", handler), "handler", handler)
}

func (b *EventBus) SubscribeCallbackID(pattern *string, handlerKey string, handler func(EventBusEvent) error) (func(), error) {
	if handler == nil {
		return nil, errors.New("handler must not be nil")
	}
	if strings.TrimSpace(handlerKey) == "" {
		return nil, errors.New("handlerKey must not be blank")
	}
	return b.subscribeCallback(pattern, "go-key:"+handlerKey, handlerKey, handler)
}

func (b *EventBus) subscribeCallback(pattern *string, callbackID, handlerLabel string, handler func(EventBusEvent) error) (func(), error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.closed {
		return nil, errors.New("EventBus is closed")
	}
	payload := map[string]any{
		"handle": b.Handle, "callback_id": callbackID, "handler_label": handlerLabel,
	}
	if pattern != nil {
		payload["pattern"] = *pattern
	}
	registered, err := b.client.Invoke("events.callback.register", payload)
	if err != nil {
		return nil, err
	}
	registrationID := asString(registered["registration_id"])
	if registrationID == "" {
		return nil, errors.New("Rust did not return an event callback registration ID")
	}
	b.registrations = append(b.registrations, eventRegistration{
		registrationID: registrationID, callbackID: callbackID,
		handlerLabel: handlerLabel, handler: handler,
	})
	return func() {
		b.mu.Lock()
		defer b.mu.Unlock()
		if b.closed {
			return
		}
		_, _ = b.client.Invoke("events.callback.unregister", map[string]any{
			"handle": b.Handle, "registration_id": registrationID,
		})
		filtered := b.registrations[:0]
		for _, registration := range b.registrations {
			if registration.registrationID != registrationID {
				filtered = append(filtered, registration)
			}
		}
		b.registrations = filtered
	}, nil
}

func (b *EventBus) deliverCallbacks(events []map[string]any) {
	b.mu.Lock()
	regs := append([]eventRegistration(nil), b.registrations...)
	b.mu.Unlock()
	if len(regs) == 0 {
		return
	}
	for _, raw := range events {
		if raw == nil {
			continue
		}
		payload := raw["payload"]
		if s, ok := payload.(string); ok {
			var parsed any
			if err := decodeJSONString(s, &parsed); err == nil {
				payload = parsed
			}
		}
		item := EventBusEvent{
			EventID:   asString(raw["event_id"]),
			Topic:     asString(raw["topic"]),
			Source:    asString(raw["source"]),
			Payload:   payload,
			Timestamp: toFloat64(raw["timestamp"]),
		}
		planned, err := b.client.Invoke("events.callback.plan", map[string]any{
			"handle": b.Handle, "topic": item.Topic,
		})
		if err != nil {
			continue
		}
		byID := make(map[string]eventRegistration, len(regs))
		for _, registration := range regs {
			if _, exists := byID[registration.callbackID]; !exists {
				byID[registration.callbackID] = registration
			}
		}
		for _, callback := range toMapSlice(planned["callbacks"]) {
			callbackID := asString(callback["callback_id"])
			registration, exists := byID[callbackID]
			if !exists {
				continue
			}
			if err := registration.handler(item); err != nil {
				_, _ = b.client.Invoke("events.callback.failure", map[string]any{
					"handle": b.Handle, "event_id": item.EventID, "topic": item.Topic,
					"handler_label": asString(callback["handler_label"]),
				})
			}
		}
	}
}

func (b *EventBus) Poll(subscription string, limit *int) (map[string]any, error) {
	if b.closed {
		return nil, errors.New("EventBus is closed")
	}
	payload := map[string]any{"subscription": subscription}
	if limit != nil {
		payload["limit"] = *limit
	}
	return b.client.Invoke("events.poll", payload)
}

func (b *EventBus) History() ([]map[string]any, error) {
	if b.closed {
		return nil, errors.New("EventBus is closed")
	}
	res, err := b.client.Invoke("events.history", map[string]any{"handle": b.Handle})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["events"]), nil
}

func (b *EventBus) Inbox(agent string, unreadOnly *bool, sinceTimestamp *float64) ([]map[string]any, error) {
	if b.closed {
		return nil, errors.New("EventBus is closed")
	}
	payload := map[string]any{"handle": b.Handle, "agent": agent}
	if unreadOnly != nil {
		payload["unread_only"] = *unreadOnly
	}
	if sinceTimestamp != nil {
		payload["since_timestamp"] = *sinceTimestamp
	}
	res, err := b.client.Invoke("events.inbox", payload)
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["events"]), nil
}

func (b *EventBus) Unsubscribe(subscription string) (bool, error) {
	if b.closed {
		return false, errors.New("EventBus is closed")
	}
	res, err := b.client.Invoke("events.unsubscribe", map[string]any{"subscription": subscription})
	if err != nil {
		return false, err
	}
	u, _ := res["unsubscribed"].(bool)
	return u, nil
}

func (b *EventBus) ClearHistory() error {
	if b.closed {
		return errors.New("EventBus is closed")
	}
	_, err := b.client.Invoke("events.clear_history", map[string]any{"handle": b.Handle})
	return err
}

func (b *EventBus) Close() error {
	if b.closed {
		return nil
	}
	b.closed = true
	b.mu.Lock()
	b.registrations = nil
	b.mu.Unlock()
	_, err := b.client.Invoke("handle.close", map[string]any{"handle": b.Handle})
	return err
}

// BoundedMailbox wraps Rust's events.mailbox.* bounded in-memory queues.
type BoundedMailbox struct {
	client *IshClient
	Handle string
	closed bool
}

func NewBoundedMailbox(client *IshClient, maxQueueMessages *int, maxQueueBytes *int64, maxMessageBytes *int64, maxTenantBacklogBytes *int64, overflowPolicy string, tenantID string) (*BoundedMailbox, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{}
	if maxQueueMessages != nil {
		payload["max_queue_messages"] = *maxQueueMessages
	}
	if maxQueueBytes != nil {
		payload["max_queue_bytes"] = *maxQueueBytes
	}
	if maxMessageBytes != nil {
		payload["max_message_bytes"] = *maxMessageBytes
	}
	if maxTenantBacklogBytes != nil {
		payload["max_tenant_backlog_bytes"] = *maxTenantBacklogBytes
	}
	if overflowPolicy != "" {
		payload["overflow_policy"] = overflowPolicy
	}
	if tenantID != "" {
		payload["tenant_id"] = tenantID
	}
	res, err := client.Invoke("events.mailbox.create", payload)
	if err != nil {
		return nil, err
	}
	return &BoundedMailbox{client: client, Handle: asString(res["handle"])}, nil
}

func (m *BoundedMailbox) Send(topic string, payload any, messageClass string) (int64, error) {
	if m.closed {
		return 0, errors.New("BoundedMailbox is closed")
	}
	payloadArgs := map[string]any{
		"handle": m.Handle, "topic": topic, "payload": payload,
	}
	if messageClass != "" {
		payloadArgs["message_class"] = messageClass
	}
	res, err := m.client.Invoke("events.mailbox.send", payloadArgs)
	if err != nil {
		return 0, err
	}
	return toInt64(res["sequence"]), nil
}

func (m *BoundedMailbox) Pop() (map[string]any, bool, error) {
	if m.closed {
		return nil, false, errors.New("BoundedMailbox is closed")
	}
	res, err := m.client.Invoke("events.mailbox.pop", map[string]any{"handle": m.Handle})
	if err != nil {
		return nil, false, err
	}
	msg, _ := res["message"].(map[string]any)
	return msg, msg != nil, nil
}

func (m *BoundedMailbox) Stats() (map[string]any, error) {
	if m.closed {
		return nil, errors.New("BoundedMailbox is closed")
	}
	return m.client.Invoke("events.mailbox.stats", map[string]any{"handle": m.Handle})
}

func (m *BoundedMailbox) DrainDeliveryGaps() ([]map[string]any, error) {
	if m.closed {
		return nil, errors.New("BoundedMailbox is closed")
	}
	res, err := m.client.Invoke("events.mailbox.delivery_gaps", map[string]any{"handle": m.Handle})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["delivery_gaps"]), nil
}

func (m *BoundedMailbox) StaticTelemetryTags(messageClass string, status string) (map[string]string, error) {
	if m.closed {
		return nil, errors.New("BoundedMailbox is closed")
	}
	res, err := m.client.Invoke("events.mailbox.telemetry_tags", map[string]any{"message_class": messageClass, "status": status})
	if err != nil {
		return nil, err
	}
	tags, _ := res["tags"].(map[string]any)
	return map[string]string{
		"event_class": asString(tags["event_class"]),
		"status":      asString(tags["status"]),
	}, nil
}

func (m *BoundedMailbox) Close() error {
	if m.closed {
		return nil
	}
	m.closed = true
	_, err := m.client.Invoke("handle.close", map[string]any{"handle": m.Handle})
	return err
}

// DurableMailbox wraps Rust's SQLite-backed lease/ack mailbox.
type DurableMailbox struct {
	client *IshClient
	Handle string
	closed bool
}

func NewDurableMailbox(client *IshClient, path string, maxQueueMessages *int, maxQueueBytes *int64, maxMessageBytes *int64, maxTenantBacklogBytes *int64, tenantID string) (*DurableMailbox, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{"path": path}
	if maxQueueMessages != nil {
		payload["max_queue_messages"] = *maxQueueMessages
	}
	if maxQueueBytes != nil {
		payload["max_queue_bytes"] = *maxQueueBytes
	}
	if maxMessageBytes != nil {
		payload["max_message_bytes"] = *maxMessageBytes
	}
	if maxTenantBacklogBytes != nil {
		payload["max_tenant_backlog_bytes"] = *maxTenantBacklogBytes
	}
	if tenantID != "" {
		payload["tenant_id"] = tenantID
	}
	res, err := client.Invoke("events.durable_mailbox.open", payload)
	if err != nil {
		return nil, err
	}
	return &DurableMailbox{client: client, Handle: asString(res["handle"])}, nil
}

func (m *DurableMailbox) Send(topic string, payload any) (int64, error) {
	if m.closed {
		return 0, errors.New("DurableMailbox is closed")
	}
	res, err := m.client.Invoke("events.durable_mailbox.send", map[string]any{"handle": m.Handle, "topic": topic, "payload": payload})
	if err != nil {
		return 0, err
	}
	return toInt64(res["sequence"]), nil
}

func (m *DurableMailbox) Pop() (map[string]any, bool, error) {
	if m.closed {
		return nil, false, errors.New("DurableMailbox is closed")
	}
	res, err := m.client.Invoke("events.durable_mailbox.pop", map[string]any{"handle": m.Handle})
	if err != nil {
		return nil, false, err
	}
	msg, _ := res["message"].(map[string]any)
	return msg, msg != nil, nil
}

func (m *DurableMailbox) Claim(leaseSeconds float64) (map[string]any, bool, error) {
	if m.closed {
		return nil, false, errors.New("DurableMailbox is closed")
	}
	res, err := m.client.Invoke("events.durable_mailbox.claim", map[string]any{"handle": m.Handle, "lease_seconds": leaseSeconds})
	if err != nil {
		return nil, false, err
	}
	c, _ := res["claim"].(map[string]any)
	return c, c != nil, nil
}

func (m *DurableMailbox) Ack(sequence int64, leaseToken string) (bool, error) {
	if m.closed {
		return false, errors.New("DurableMailbox is closed")
	}
	res, err := m.client.Invoke("events.durable_mailbox.ack", map[string]any{
		"handle": m.Handle, "seq": sequence, "lease_token": leaseToken,
	})
	if err != nil {
		return false, err
	}
	ack, _ := res["acknowledged"].(bool)
	return ack, nil
}

func (m *DurableMailbox) Stats() (map[string]any, error) {
	if m.closed {
		return nil, errors.New("DurableMailbox is closed")
	}
	return m.client.Invoke("events.durable_mailbox.stats", map[string]any{"handle": m.Handle})
}

func (m *DurableMailbox) Close() error {
	if m.closed {
		return nil
	}
	m.closed = true
	_, err := m.client.Invoke("events.durable_mailbox.close", map[string]any{"handle": m.Handle})
	return err
}

// AsyncJobStore wraps Rust's durable async delegation job state machine.
type AsyncJobStore struct {
	client *IshClient
	Handle string
	closed bool
}

func NewAsyncJobStore(client *IshClient, databasePath string) (*AsyncJobStore, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{}
	if databasePath != "" {
		payload["db_path"] = databasePath
	}
	res, err := client.Invoke("async_jobs.create", payload)
	if err != nil {
		return nil, err
	}
	return &AsyncJobStore{client: client, Handle: asString(res["handle"])}, nil
}

func (s *AsyncJobStore) Launch(subagentName string, prompt string) (map[string]any, error) {
	return s.job("async_jobs.launch", map[string]any{"subagent_name": subagentName, "prompt": prompt})
}

func (s *AsyncJobStore) Get(jobID string) (map[string]any, bool, error) {
	if s.closed {
		return nil, false, errors.New("AsyncJobStore is closed")
	}
	res, err := s.client.Invoke("async_jobs.get", map[string]any{"handle": s.Handle, "job_id": jobID})
	if err != nil {
		return nil, false, err
	}
	job, _ := res["job"].(map[string]any)
	return job, job != nil, nil
}

func (s *AsyncJobStore) List() ([]map[string]any, error) {
	if s.closed {
		return nil, errors.New("AsyncJobStore is closed")
	}
	res, err := s.client.Invoke("async_jobs.list", map[string]any{"handle": s.Handle})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["jobs"]), nil
}

func (s *AsyncJobStore) Update(jobID string, message string) (map[string]any, error) {
	return s.job("async_jobs.update", map[string]any{"job_id": jobID, "message": message})
}
func (s *AsyncJobStore) Complete(jobID string, result string) (map[string]any, error) {
	return s.job("async_jobs.complete", map[string]any{"job_id": jobID, "result": result})
}
func (s *AsyncJobStore) Fail(jobID string, errMsg string) (map[string]any, error) {
	return s.job("async_jobs.fail", map[string]any{"job_id": jobID, "error": errMsg})
}
func (s *AsyncJobStore) Cancel(jobID string) (map[string]any, error) {
	return s.job("async_jobs.cancel", map[string]any{"job_id": jobID})
}
func (s *AsyncJobStore) callbackResult(jobID string, result string, callbackErr error, cancelled bool) (map[string]any, error) {
	if s.closed {
		return nil, errors.New("AsyncJobStore is closed")
	}
	payload := map[string]any{"handle": s.Handle, "job_id": jobID, "cancelled": cancelled}
	if callbackErr != nil {
		payload["error"] = callbackErr.Error()
	} else if !cancelled {
		payload["result"] = result
	}
	return s.client.Invoke("async_jobs.callback_result", payload)
}
func (s *AsyncJobStore) Reconcile(jobID string, outcome string, detail string) (map[string]any, error) {
	return s.job("async_jobs.reconcile", map[string]any{"job_id": jobID, "outcome": outcome, "detail": detail})
}
func (s *AsyncJobStore) Claim(workerID string, leaseSeconds float64) (map[string]any, bool, error) {
	if s.closed {
		return nil, false, errors.New("AsyncJobStore is closed")
	}
	res, err := s.client.Invoke("async_jobs.claim", map[string]any{"handle": s.Handle, "worker_id": workerID, "lease_seconds": leaseSeconds})
	if err != nil {
		return nil, false, err
	}
	job, _ := res["job"].(map[string]any)
	return job, job != nil, nil
}
func (s *AsyncJobStore) Renew(jobID string, workerID string, claimToken string, leaseSeconds float64) (map[string]any, error) {
	return s.job("async_jobs.renew", map[string]any{"job_id": jobID, "worker_id": workerID, "claim_token": claimToken, "lease_seconds": leaseSeconds})
}
func (s *AsyncJobStore) Release(jobID string, workerID string, claimToken string) error {
	if s.closed {
		return errors.New("AsyncJobStore is closed")
	}
	_, err := s.client.Invoke("async_jobs.release", map[string]any{"handle": s.Handle, "job_id": jobID, "worker_id": workerID, "claim_token": claimToken})
	return err
}
func (s *AsyncJobStore) CompleteClaimed(jobID string, workerID string, claimToken string, result string) (map[string]any, error) {
	return s.job("async_jobs.complete_claimed", map[string]any{"job_id": jobID, "worker_id": workerID, "claim_token": claimToken, "result": result})
}
func (s *AsyncJobStore) FailClaimed(jobID string, workerID string, claimToken string, errMsg string) (map[string]any, error) {
	return s.job("async_jobs.fail_claimed", map[string]any{"job_id": jobID, "worker_id": workerID, "claim_token": claimToken, "error": errMsg})
}
func (s *AsyncJobStore) CancelClaimed(jobID string, workerID string, claimToken string) (map[string]any, error) {
	return s.job("async_jobs.cancel_claimed", map[string]any{"job_id": jobID, "worker_id": workerID, "claim_token": claimToken})
}
func (s *AsyncJobStore) UpdateClaimed(jobID string, workerID string, claimToken string, message string) (map[string]any, error) {
	return s.job("async_jobs.update_claimed", map[string]any{"job_id": jobID, "worker_id": workerID, "claim_token": claimToken, "message": message})
}

func (s *AsyncJobStore) job(op string, payload map[string]any) (map[string]any, error) {
	if s.closed {
		return nil, errors.New("AsyncJobStore is closed")
	}
	payload["handle"] = s.Handle
	res, err := s.client.Invoke(op, payload)
	if err != nil {
		return nil, err
	}
	job, _ := res["job"].(map[string]any)
	return job, nil
}

func (s *AsyncJobStore) Close() error {
	if s.closed {
		return nil
	}
	s.closed = true
	_, err := s.client.Invoke("handle.close", map[string]any{"handle": s.Handle})
	return err
}

func asyncJobSlice(value any) []any {
	items, _ := value.([]any)
	return items
}

func asyncJobMap(value any) map[string]any {
	item, _ := value.(map[string]any)
	return item
}

// AsyncDelegationFleet schedules Go subagent goroutines while Rust manages durable job state.
type AsyncDelegationFleet struct {
	mu            sync.Mutex
	jobs          *AsyncJobStore
	subagents     map[string]func(ctx context.Context, prompt string) (string, error)
	cancels       map[string]context.CancelFunc
	wg            sync.WaitGroup
	closed        bool
	transitionErr error
}

func NewAsyncDelegationFleet(client *IshClient, databasePath string) (*AsyncDelegationFleet, error) {
	jobs, err := NewAsyncJobStore(client, databasePath)
	if err != nil {
		return nil, err
	}
	return &AsyncDelegationFleet{
		jobs:      jobs,
		subagents: make(map[string]func(context.Context, string) (string, error)),
		cancels:   make(map[string]context.CancelFunc),
	}, nil
}

func (f *AsyncDelegationFleet) RegisterSubagent(name string, execute func(ctx context.Context, prompt string) (string, error)) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.closed {
		return errors.New("AsyncDelegationFleet is closed")
	}
	if execute == nil {
		return errors.New("execute callback must not be nil")
	}
	if _, err := f.jobs.client.Invoke("async_job.format", map[string]any{
		"action": "validate_name", "subagent_name": name,
	}); err != nil {
		return err
	}
	f.subagents[name] = execute
	return nil
}

func (f *AsyncDelegationFleet) Launch(subagentName string, prompt string) (string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.closed {
		return "", errors.New("AsyncDelegationFleet is closed")
	}
	execFn, ok := f.subagents[subagentName]
	if !ok {
		names := make([]string, 0, len(f.subagents))
		for name := range f.subagents {
			names = append(names, name)
		}
		return f.format("unknown_subagent", map[string]any{"subagent_name": subagentName, "available": names})
	}
	job, err := f.jobs.Launch(subagentName, prompt)
	if err != nil {
		return "", err
	}
	jobID := asString(job["job_id"])
	jobPrompt := asString(job["prompt"])
	ctx, cancel := context.WithCancel(context.Background())
	f.cancels[jobID] = cancel
	f.wg.Add(1)
	go func() {
		defer f.wg.Done()
		defer func() {
			f.mu.Lock()
			delete(f.cancels, jobID)
			f.mu.Unlock()
		}()
		var res string
		var runErr error
		func() {
			defer func() {
				if recovered := recover(); recovered != nil {
					runErr = fmt.Errorf("subagent callback panicked: %v", recovered)
				}
			}()
			res, runErr = execFn(ctx, jobPrompt)
		}()
		_, transitionErr := f.jobs.callbackResult(jobID, res, runErr, runErr != nil && ctx.Err() != nil)
		if transitionErr != nil {
			f.mu.Lock()
			if f.transitionErr == nil {
				f.transitionErr = fmt.Errorf("persist async job callback result %s: %w", jobID, transitionErr)
			}
			f.mu.Unlock()
		}
	}()
	return f.format("launch", map[string]any{"subagent_name": subagentName, "job_id": jobID})
}

func (f *AsyncDelegationFleet) Get(jobID string) (map[string]any, bool, error) {
	return f.jobs.Get(jobID)
}
func (f *AsyncDelegationFleet) List() ([]map[string]any, error) {
	return f.jobs.List()
}
func (f *AsyncDelegationFleet) Update(jobID string, message string) (map[string]any, error) {
	return f.jobs.Update(jobID, message)
}
func (f *AsyncDelegationFleet) Reconcile(jobID string, outcome string, detail string) (map[string]any, error) {
	return f.jobs.Reconcile(jobID, outcome, detail)
}
func (f *AsyncDelegationFleet) Cancel(jobID string) (string, error) {
	f.mu.Lock()
	cancel := f.cancels[jobID]
	f.mu.Unlock()
	result, err := f.jobs.callbackResult(jobID, "", nil, true)
	if err != nil {
		return "", err
	}
	job := asyncJobMap(result["job"])
	if job == nil {
		return f.format("describe", map[string]any{"job_id": jobID, "job": nil})
	}
	if result["updated"] != true || cancel == nil {
		return f.format("already_finished", map[string]any{"job_id": jobID, "status": asString(result["status"])})
	}
	cancel()
	return f.format("cancelled", map[string]any{"job_id": jobID})
}

func (f *AsyncDelegationFleet) format(action string, payload map[string]any) (string, error) {
	payload["action"] = action
	payload["now"] = float64(time.Now().UnixNano()) / 1e9
	result, err := f.jobs.client.Invoke("async_job.format", payload)
	if err != nil {
		return "", err
	}
	return asString(result["text"]), nil
}

func (f *AsyncDelegationFleet) GetTools() []AgentTool {
	toolDefinitions, _ := f.jobs.client.Invoke("async_job.tool_definitions", map[string]any{})
	shared := map[string]map[string]any{}
	for _, item := range asyncJobSlice(toolDefinitions["tools"]) {
		definition := item.(map[string]any)
		shared[asString(definition["name"])] = definition
	}
	definition := func(name string) map[string]any { return shared[name] }
	return []AgentTool{
		{
			Name:        "launch_subagent",
			Description: asString(definition("launch_subagent")["description"]),
			Parameters:  asyncJobMap(definition("launch_subagent")["parameters"]),
			Execute: func(_ context.Context, args map[string]any) (any, error) {
				return f.Launch(asString(args["subagent_name"]), asString(args["prompt"]))
			},
		},
		{
			Name:        "check_subagent",
			Description: asString(definition("check_subagent")["description"]),
			Parameters:  asyncJobMap(definition("check_subagent")["parameters"]),
			Execute: func(_ context.Context, args map[string]any) (any, error) {
				return f.describe(asString(args["job_id"]))
			},
		},
		{
			Name:        "update_subagent",
			Description: asString(definition("update_subagent")["description"]),
			Parameters:  asyncJobMap(definition("update_subagent")["parameters"]),
			Execute: func(_ context.Context, args map[string]any) (any, error) {
				u, err := f.Update(asString(args["job_id"]), asString(args["message"]))
				if err != nil {
					return nil, err
				}
				return encodeJSONValue(u)
			},
		},
		{
			Name:        "cancel_subagent",
			Description: asString(definition("cancel_subagent")["description"]),
			Parameters:  asyncJobMap(definition("cancel_subagent")["parameters"]),
			Execute: func(_ context.Context, args map[string]any) (any, error) {
				return f.Cancel(asString(args["job_id"]))
			},
		},
		{
			Name:        "list_subagents",
			Description: asString(definition("list_subagents")["description"]),
			Parameters:  asyncJobMap(definition("list_subagents")["parameters"]),
			Execute: func(_ context.Context, _ map[string]any) (any, error) {
				return f.describeAll()
			},
		},
		{
			Name:        "reconcile_subagent",
			Description: asString(definition("reconcile_subagent")["description"]),
			Parameters:  asyncJobMap(definition("reconcile_subagent")["parameters"]),
			Execute: func(_ context.Context, args map[string]any) (any, error) {
				r, err := f.Reconcile(asString(args["job_id"]), asString(args["outcome"]), asString(args["detail"]))
				if err != nil {
					return nil, err
				}
				return encodeJSONValue(r)
			},
		},
	}
}

func (f *AsyncDelegationFleet) describe(jobID string) (string, error) {
	job, found, err := f.jobs.Get(jobID)
	if err != nil {
		return "", err
	}
	if !found {
		job = nil
	}
	return f.format("describe", map[string]any{"job_id": jobID, "job": job})
}

func (f *AsyncDelegationFleet) describeAll() (string, error) {
	jobs, err := f.jobs.List()
	if err != nil {
		return "", err
	}
	return f.format("describe_all", map[string]any{"jobs": jobs})
}

func (f *AsyncDelegationFleet) Close() error {
	f.mu.Lock()
	if f.closed {
		f.mu.Unlock()
		return nil
	}
	f.closed = true
	cancels := maps.Clone(f.cancels)
	f.mu.Unlock()
	for jobID, cancel := range cancels {
		result, err := f.jobs.callbackResult(jobID, "", nil, true)
		if err != nil {
			f.mu.Lock()
			if f.transitionErr == nil {
				f.transitionErr = fmt.Errorf("cancel async job %s during close: %w", jobID, err)
			}
			f.mu.Unlock()
		} else if result["updated"] == true {
			cancel()
			continue
		}
		cancel()
	}
	f.wg.Wait()
	closeErr := f.jobs.Close()
	f.mu.Lock()
	transitionErr := f.transitionErr
	f.mu.Unlock()
	if closeErr != nil {
		return closeErr
	}
	return transitionErr
}

// SubagentSupport wraps Rust's subagent.* task schema and context scoping operations.
type SubagentSupport struct {
	client *IshClient
}

func NewSubagentSupport(client *IshClient) *SubagentSupport {
	return &SubagentSupport{client: client}
}

func (s *SubagentSupport) TaskSchema(subagents map[string]string) (any, error) {
	res, err := s.client.Invoke("subagent.task.schema", map[string]any{"subagents": subagents})
	if err != nil {
		return nil, err
	}
	return res["parameters"], nil
}

func (s *SubagentSupport) NormalizeTask(arguments map[string]any) (map[string]any, error) {
	return s.client.Invoke("subagent.task.normalize", map[string]any{"arguments": arguments})
}

func (s *SubagentSupport) CheckRecursion(targetAgent string, depth int, chain []string, maxDepth int) (map[string]any, error) {
	return s.client.Invoke("subagent.guard.check", map[string]any{
		"target_agent": targetAgent, "depth": depth, "chain": chain, "max_depth": maxDepth,
	})
}

func (s *SubagentSupport) PrepareTask(prompt string, sourceData []KeyValueEntry, passByReference bool, subagentInstructions string) (map[string]any, error) {
	return s.client.Invoke("subagent.task.prepare", map[string]any{
		"prompt":                prompt,
		"source_data":           sourceData,
		"pass_by_reference":     passByReference,
		"subagent_instructions": subagentInstructions,
	})
}

// KeyValueEntry represents a key/value pair passed to Rust subagent or prompt helpers.
type KeyValueEntry struct {
	Key   string `json:"key"`
	Value string `json:"value"`
}

// SubagentPromptEntry describes a subagent name/description pair for system prompt assembly.
type SubagentPromptEntry struct {
	Name        string `json:"name"`
	Description string `json:"description"`
}

// ContextProjection describes a key/value projection included in prompt assembly.
type ContextProjection struct {
	Key   string `json:"key"`
	Value string `json:"value"`
}

// McpProtocol wraps Rust's mcp.client.* and mcp.server.* JSON-RPC protocol operations.
type McpProtocol struct {
	client *IshClient
}

func NewMcpProtocol(client *IshClient) *McpProtocol { return &McpProtocol{client: client} }

func (m *McpProtocol) ClientRequest(id any, method string, params any, protocolVersion string, clientName string, clientVersion string) (map[string]any, error) {
	payload := map[string]any{"id": id, "method": method, "params": params}
	if protocolVersion != "" {
		payload["protocol_version"] = protocolVersion
	}
	if clientName != "" {
		payload["client_name"] = clientName
	}
	if clientVersion != "" {
		payload["client_version"] = clientVersion
	}
	return m.client.Invoke("mcp.client.request", payload)
}

func (m *McpProtocol) ClientNotification(method string, params any) (map[string]any, error) {
	return m.client.Invoke("mcp.client.notification", map[string]any{"method": method, "params": params})
}

func (m *McpProtocol) ClientResult(response map[string]any, expectedID any) (map[string]any, error) {
	payload := map[string]any{"response": response}
	if expectedID != nil {
		payload["expected_id"] = expectedID
	}
	return m.client.Invoke("mcp.client.result", payload)
}

func (m *McpProtocol) RouteResponse(responseJSON string) (map[string]any, error) {
	return m.client.Invoke("mcp.client.route_response", map[string]any{"response_json": responseJSON})
}

func (m *McpProtocol) Tools(result map[string]any) ([]map[string]any, error) {
	res, err := m.client.Invoke("mcp.client.tools", map[string]any{"result": result})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["tools"]), nil
}

func (m *McpProtocol) Catalog(result map[string]any, kind string) ([]map[string]any, error) {
	res, err := m.client.Invoke("mcp.client.catalog", map[string]any{"result": result, "kind": kind})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["items"]), nil
}

func (m *McpProtocol) CatalogPage(result map[string]any, kind string) (map[string]any, error) {
	return m.client.Invoke("mcp.client.catalog_page", map[string]any{"result": result, "kind": kind})
}

func (m *McpProtocol) ShouldContinueCatalog(nextCursor *string, seenCursors []string, pagesReturned int) (bool, error) {
	res, err := m.client.Invoke("mcp.client.catalog_continue", map[string]any{
		"next_cursor": nextCursor, "seen_cursors": seenCursors, "pages_returned": pagesReturned,
	})
	if err != nil {
		return false, err
	}
	c, _ := res["continue"].(bool)
	return c, nil
}

func (m *McpProtocol) ToolText(result map[string]any) (string, error) {
	res, err := m.client.Invoke("mcp.client.tool_text", map[string]any{"result": result})
	if err != nil {
		return "", err
	}
	return asString(res["text"]), nil
}

func (m *McpProtocol) ServerDispatch(request map[string]any, tools []map[string]any, resources []map[string]any, templates []map[string]any, prompts []map[string]any, instructions *string, serverName string, serverVersion string) (map[string]any, error) {
	if tools == nil {
		tools = []map[string]any{}
	}
	if resources == nil {
		resources = []map[string]any{}
	}
	if templates == nil {
		templates = []map[string]any{}
	}
	if prompts == nil {
		prompts = []map[string]any{}
	}
	payload := map[string]any{
		"request": request, "tools": tools, "resources": resources,
		"resource_templates": templates, "prompts": prompts,
	}
	if serverName != "" {
		payload["server_name"] = serverName
	}
	if instructions != nil {
		payload["instructions"] = *instructions
	}
	if serverVersion != "" {
		payload["server_version"] = serverVersion
	}
	return m.client.Invoke("mcp.server.dispatch", payload)
}

func (m *McpProtocol) CompleteToolValue(id any, value any, outputSchema any, isError bool, modern bool, serverName string, serverVersion string) (map[string]any, error) {
	payload := map[string]any{
		"id": id, "tool_value": value, "is_error": isError, "modern": modern,
	}
	if serverName != "" {
		payload["server_name"] = serverName
	}
	if outputSchema != nil {
		payload["output_schema"] = outputSchema
	}
	if serverVersion != "" {
		payload["server_version"] = serverVersion
	}
	return m.client.Invoke("mcp.server.complete_tool", payload)
}

func (m *McpProtocol) completeToolError(id any, kind string, message string, modern bool, serverName string, serverVersion string) (map[string]any, error) {
	payload := map[string]any{
		"id": id, "tool_error": map[string]any{"kind": kind, "message": message},
		"modern": modern,
	}
	if serverName != "" {
		payload["server_name"] = serverName
	}
	if serverVersion != "" {
		payload["server_version"] = serverVersion
	}
	return m.client.Invoke("mcp.server.complete_tool", payload)
}

func (m *McpProtocol) CompleteResult(id any, result any, kind string, modern bool, resourceUri string, promptDescription string, cacheable bool, serverName string, serverVersion string) (map[string]any, error) {
	if kind == "" {
		kind = "generic"
	}
	payload := map[string]any{
		"id": id, "result": result, "kind": kind, "modern": modern, "cacheable": cacheable,
	}
	if serverName != "" {
		payload["server_name"] = serverName
	}
	if resourceUri != "" {
		payload["resource_uri"] = resourceUri
	}
	if promptDescription != "" {
		payload["prompt_description"] = promptDescription
	}
	if serverVersion != "" {
		payload["server_version"] = serverVersion
	}
	return m.client.Invoke("mcp.server.complete_result", payload)
}

func (m *McpProtocol) ServerError(id any, code int, message string) (map[string]any, error) {
	return m.client.Invoke("mcp.server.error", map[string]any{"id": id, "code": code, "message": message})
}

func (m *McpProtocol) callbackError(id any, failureKind string) (map[string]any, error) {
	return m.client.Invoke("mcp.server.error", map[string]any{"id": id, "failure_kind": failureKind})
}

// McpServerTool registers a Go tool handler on McpServer.
type McpServerTool struct {
	Name         string
	Description  string
	InputSchema  any
	OutputSchema any
	Handler      func(ctx context.Context, args map[string]any) (any, error)
}

// McpServerResource registers a static resource callback on McpServer.
type McpServerResource struct {
	URI         string
	Name        string
	Description string
	MimeType    string
	Read        func(ctx context.Context, uri string) (any, error)
}

// McpServerResourceTemplate registers a URI template callback on McpServer.
type McpServerResourceTemplate struct {
	URITemplate string
	Name        string
	Description string
	MimeType    string
	Read        func(ctx context.Context, args map[string]any) (any, error)
}

// McpServerPrompt registers a prompt callback on McpServer.
type McpServerPrompt struct {
	Name        string
	Description string
	Arguments   []map[string]any
	Handler     func(ctx context.Context, args map[string]any) (any, error)
}

// McpServer handles JSON-RPC MCP requests using Rust dispatch + Go host callbacks.
type McpServer struct {
	protocol     *McpProtocol
	name         string
	version      string
	instructions *string
	tools        map[string]McpServerTool
	resources    map[string]McpServerResource
	templates    map[string]McpServerResourceTemplate
	prompts      map[string]McpServerPrompt
	completion   func(ctx context.Context, ref any, arg any, compCtx any) (any, error)
}

func NewMcpServer(client *IshClient, name string, version string, instructions *string, tools []McpServerTool, resources []McpServerResource, templates []McpServerResourceTemplate, prompts []McpServerPrompt, completion func(context.Context, any, any, any) (any, error)) *McpServer {
	tm := make(map[string]McpServerTool, len(tools))
	for _, t := range tools {
		tm[t.Name] = t
	}
	rm := make(map[string]McpServerResource, len(resources))
	for _, r := range resources {
		rm[r.URI] = r
	}
	rtm := make(map[string]McpServerResourceTemplate, len(templates))
	for _, rt := range templates {
		rtm[rt.URITemplate] = rt
	}
	pm := make(map[string]McpServerPrompt, len(prompts))
	for _, p := range prompts {
		pm[p.Name] = p
	}
	return &McpServer{
		protocol:     NewMcpProtocol(client),
		name:         name,
		version:      version,
		instructions: instructions,
		tools:        tm,
		resources:    rm,
		templates:    rtm,
		prompts:      pm,
		completion:   completion,
	}
}

func (s *McpServer) HandleRequest(ctx context.Context, request map[string]any) (map[string]any, error) {
	toolDescs := make([]map[string]any, 0, len(s.tools))
	for _, t := range s.tools {
		m := map[string]any{"name": t.Name}
		if t.Description != "" {
			m["description"] = t.Description
		}
		if t.InputSchema != nil {
			m["inputSchema"] = t.InputSchema
		}
		if t.OutputSchema != nil {
			m["outputSchema"] = t.OutputSchema
		}
		toolDescs = append(toolDescs, m)
	}
	resDescs := make([]map[string]any, 0, len(s.resources))
	for _, r := range s.resources {
		m := map[string]any{"uri": r.URI, "name": r.Name}
		if r.Description != "" {
			m["description"] = r.Description
		}
		if r.MimeType != "" {
			m["mimeType"] = r.MimeType
		}
		resDescs = append(resDescs, m)
	}
	tmplDescs := make([]map[string]any, 0, len(s.templates))
	for _, rt := range s.templates {
		m := map[string]any{"uriTemplate": rt.URITemplate, "name": rt.Name}
		if rt.Description != "" {
			m["description"] = rt.Description
		}
		if rt.MimeType != "" {
			m["mimeType"] = rt.MimeType
		}
		tmplDescs = append(tmplDescs, m)
	}
	promptDescs := make([]map[string]any, 0, len(s.prompts))
	for _, p := range s.prompts {
		args := p.Arguments
		if args == nil {
			args = []map[string]any{}
		}
		m := map[string]any{"name": p.Name, "arguments": args}
		if p.Description != "" {
			m["description"] = p.Description
		}
		promptDescs = append(promptDescs, m)
	}
	action, err := s.protocol.ServerDispatch(request, toolDescs, resDescs, tmplDescs, promptDescs, s.instructions, s.name, s.version)
	if err != nil {
		return nil, err
	}
	actionName := asString(action["action"])
	if actionName == "ignore" {
		return nil, nil
	}
	if actionName == "respond" {
		resp, _ := action["response"].(map[string]any)
		return resp, nil
	}
	id := action["id"]
	modern, _ := action["modern"].(bool)
	switch actionName {
	case "complete":
		var compRes any = map[string]any{"completion": map[string]any{"values": []string{}}}
		if s.completion != nil {
			v, cErr := s.completion(ctx, action["reference"], action["argument"], action["context"])
			if cErr != nil {
				return s.protocol.callbackError(id, "completion")
			}
			compRes = v
		}
		return s.protocol.CompleteResult(id, compRes, "completion", modern, "", "", false, s.name, s.version)
	case "read_resource":
		uri := asString(action["uri"])
		tmplURI := asString(action["template_uri"])
		args, _ := action["arguments"].(map[string]any)
		var val any
		var mimeType string
		var readErr error
		if tmplURI != "" {
			if rt, ok := s.templates[tmplURI]; ok && rt.Read != nil {
				mimeType = rt.MimeType
				val, readErr = rt.Read(ctx, args)
			} else {
				readErr = errors.New("template not registered")
			}
		} else if r, ok := s.resources[uri]; ok && r.Read != nil {
			mimeType = r.MimeType
			val, readErr = r.Read(ctx, uri)
		} else {
			readErr = errors.New("resource not registered")
		}
		if readErr != nil {
			return s.protocol.callbackError(id, "resource")
		}
		if rawBytes, ok := val.([]byte); ok {
			bytes := make([]int, len(rawBytes))
			for index, value := range rawBytes {
				bytes[index] = int(value)
			}
			val = map[string]any{"mime_type": mimeType, "bytes": bytes}
		}
		return s.protocol.CompleteResult(id, val, "resource", modern, uri, "", false, s.name, s.version)
	case "get_prompt":
		promptName := asString(action["name"])
		p, ok := s.prompts[promptName]
		if !ok || p.Handler == nil {
			return s.protocol.callbackError(id, "prompt")
		}
		args, _ := action["arguments"].(map[string]any)
		val, pErr := p.Handler(ctx, args)
		if pErr != nil {
			return s.protocol.callbackError(id, "prompt")
		}
		return s.protocol.CompleteResult(id, val, "prompt", modern, "", p.Description, false, s.name, s.version)
	default:
		toolName := asString(action["name"])
		t, ok := s.tools[toolName]
		if !ok || t.Handler == nil {
			return s.protocol.completeToolError(id, "unknown_tool", toolName, modern, s.name, s.version)
		}
		args, _ := action["arguments"].(map[string]any)
		val, tErr := t.Handler(ctx, args)
		if tErr != nil {
			return s.protocol.completeToolError(id, "execution", tErr.Error(), modern, s.name, s.version)
		}
		return s.protocol.CompleteToolValue(id, val, action["output_schema"], false, modern, s.name, s.version)
	}
}

// McpTransportClient wraps Rust's stdio and HTTP MCP client transports.
type McpTransportClient struct {
	client *IshClient
	Handle string
	closed bool
}

func StartMcpStdioTransport(client *IshClient, command []string, cwd string, env map[string]string, timeoutSeconds float64) (*McpTransportClient, error) {
	return StartMcpStdioTransportWithClientInfo(client, command, cwd, env, timeoutSeconds, "", "")
}

func StartMcpStdioTransportWithClientInfo(client *IshClient, command []string, cwd string, env map[string]string, timeoutSeconds float64, clientName string, clientVersion string) (*McpTransportClient, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{"command": command, "timeout": timeoutSeconds}
	if cwd != "" {
		payload["cwd"] = cwd
	}
	if env != nil {
		payload["env"] = env
	}
	if clientName != "" {
		payload["client_name"] = clientName
	}
	if clientVersion != "" {
		payload["client_version"] = clientVersion
	}
	res, err := client.Invoke("mcp.transport.start_stdio", payload)
	if err != nil {
		return nil, err
	}
	return &McpTransportClient{client: client, Handle: asString(res["handle"])}, nil
}

func StartMcpHTTPTransport(client *IshClient, url string, headers map[string]string, timeoutSeconds float64) (*McpTransportClient, error) {
	return StartMcpHTTPTransportWithClientInfo(client, url, headers, timeoutSeconds, "", "")
}

func StartMcpHTTPTransportWithClientInfo(client *IshClient, url string, headers map[string]string, timeoutSeconds float64, clientName string, clientVersion string) (*McpTransportClient, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{"url": url, "timeout": timeoutSeconds}
	if headers != nil {
		payload["headers"] = headers
	}
	if clientName != "" {
		payload["client_name"] = clientName
	}
	if clientVersion != "" {
		payload["client_version"] = clientVersion
	}
	res, err := client.Invoke("mcp.transport.start_http", payload)
	if err != nil {
		return nil, err
	}
	return &McpTransportClient{client: client, Handle: asString(res["handle"])}, nil
}

func (c *McpTransportClient) call(action string, params any) (map[string]any, error) {
	if c.closed {
		return nil, errors.New("McpTransportClient is closed")
	}
	if params == nil {
		params = map[string]any{}
	}
	return c.client.Invoke("mcp.transport.call", map[string]any{
		"handle": c.Handle, "action": action, "params": params,
	})
}

func (c *McpTransportClient) ListTools() ([]map[string]any, error) {
	res, err := c.call("list_tools", nil)
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["tools"]), nil
}

func (c *McpTransportClient) CallTool(name string, args any) (string, error) {
	if args == nil {
		args = map[string]any{}
	}
	res, err := c.call("call_tool", map[string]any{"name": name, "arguments": args})
	if err != nil {
		return "", err
	}
	return asString(res["text"]), nil
}

func (c *McpTransportClient) ListResources() ([]map[string]any, error) {
	res, err := c.call("list_resources", nil)
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["resources"]), nil
}

func (c *McpTransportClient) ReadResource(uri string) (any, error) {
	res, err := c.call("read_resource", map[string]any{"uri": uri})
	if err != nil {
		return nil, err
	}
	return res["resource"], nil
}

func (c *McpTransportClient) ListPrompts() ([]map[string]any, error) {
	res, err := c.call("list_prompts", nil)
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["prompts"]), nil
}

func (c *McpTransportClient) GetPrompt(name string, args any) (any, error) {
	if args == nil {
		args = map[string]any{}
	}
	res, err := c.call("get_prompt", map[string]any{"name": name, "arguments": args})
	if err != nil {
		return nil, err
	}
	return res["prompt"], nil
}

func (c *McpTransportClient) Request(method string, params any) (any, error) {
	if params == nil {
		params = map[string]any{}
	}
	res, err := c.call("request", map[string]any{"method": method, "params": params})
	if err != nil {
		return nil, err
	}
	return res["result"], nil
}

func (c *McpTransportClient) Notify(method string, params any) error {
	if c.closed {
		return errors.New("McpTransportClient is closed")
	}
	if params == nil {
		params = map[string]any{}
	}
	_, err := c.client.Invoke("mcp.transport.notify", map[string]any{"handle": c.Handle, "method": method, "params": params})
	return err
}

func (c *McpTransportClient) Close() error {
	if c.closed {
		return nil
	}
	c.closed = true
	_, err := c.client.Invoke("mcp.transport.close", map[string]any{"handle": c.Handle})
	return err
}

// AcpServer wraps Rust's acp.* JSON-RPC session operations.
type AcpServer struct {
	client   *IshClient
	Handle   string
	runAgent func(ctx context.Context, prompt string) (string, error)
	closed   bool
}

func NewAcpServer(client *IshClient, runAgent func(ctx context.Context, prompt string) (string, error)) (*AcpServer, error) {
	if client == nil || runAgent == nil {
		return nil, errors.New("client and runAgent are required")
	}
	res, err := client.Invoke("acp.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	return &AcpServer{client: client, Handle: asString(res["handle"]), runAgent: runAgent}, nil
}

func (a *AcpServer) HandleMessage(ctx context.Context, line string) (map[string]any, error) {
	if a.closed {
		return nil, errors.New("AcpServer is closed")
	}
	dispatch, err := a.client.Invoke("acp.handle_rpc", map[string]any{"handle": a.Handle, "request": line})
	if err != nil {
		return nil, err
	}
	if needs, _ := dispatch["needs_agent_prompt"].(bool); !needs {
		resp, _ := dispatch["response"].(map[string]any)
		return resp, nil
	}
	answer, err := a.runAgent(ctx, asString(dispatch["prompt"]))
	if err != nil {
		return nil, err
	}
	return a.client.Invoke("acp.complete_turn", map[string]any{
		"id": dispatch["id"], "response": answer, "session_id": dispatch["session_id"],
	})
}

func (a *AcpServer) SessionStatus(sessionID string) (*string, error) {
	if a.closed {
		return nil, errors.New("AcpServer is closed")
	}
	res, err := a.client.Invoke("acp.session_status", map[string]any{"handle": a.Handle, "session_id": sessionID})
	if err != nil {
		return nil, err
	}
	s, ok := res["status"].(string)
	if !ok || res["status"] == nil {
		return nil, nil
	}
	return &s, nil
}

func (a *AcpServer) Close() error {
	if a.closed {
		return nil
	}
	a.closed = true
	_, err := a.client.Invoke("handle.close", map[string]any{"handle": a.Handle})
	return err
}

// A2ARouter wraps Rust's a2a.* message history operations with Go endpoint handlers.
type A2ARouter struct {
	client    *IshClient
	Handle    string
	mu        sync.RWMutex
	endpoints map[string]func(ctx context.Context, msg map[string]any) (any, error)
	closed    bool
}

func NewA2ARouter(client *IshClient, maxMessages *int, maxBytes *int64) (*A2ARouter, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{}
	if maxMessages != nil {
		payload["max_messages"] = *maxMessages
	}
	if maxBytes != nil {
		payload["max_bytes"] = *maxBytes
	}
	res, err := client.Invoke("a2a.create", payload)
	if err != nil {
		return nil, err
	}
	return &A2ARouter{
		client:    client,
		Handle:    asString(res["handle"]),
		endpoints: make(map[string]func(context.Context, map[string]any) (any, error)),
	}, nil
}

func (r *A2ARouter) RegisterEndpoint(name string, handler func(ctx context.Context, msg map[string]any) (any, error)) error {
	if r.closed {
		return errors.New("A2ARouter is closed")
	}
	if handler == nil {
		return errors.New("name and handler are required")
	}
	if _, err := r.client.Invoke("a2a.endpoint.register", map[string]any{"handle": r.Handle, "name": name}); err != nil {
		return err
	}
	r.mu.Lock()
	r.endpoints[name] = handler
	r.mu.Unlock()
	return nil
}

func (r *A2ARouter) CreateMessage(sender string, recipient string, action string, payload any, correlationID string) (map[string]any, error) {
	if r.closed {
		return nil, errors.New("A2ARouter is closed")
	}
	req := map[string]any{
		"handle": r.Handle, "sender": sender, "recipient": recipient, "action": action, "payload": payload,
	}
	if correlationID != "" {
		req["correlation_id"] = correlationID
	}
	res, err := r.client.Invoke("a2a.message.create", req)
	if err != nil {
		return nil, err
	}
	msg, _ := res["message"].(map[string]any)
	return msg, nil
}

func (r *A2ARouter) Send(ctx context.Context, message map[string]any) (any, error) {
	if r.closed {
		return nil, errors.New("A2ARouter is closed")
	}
	recipient := asString(message["recipient"])
	r.mu.RLock()
	handler := r.endpoints[recipient]
	r.mu.RUnlock()
	route, err := r.client.Invoke("a2a.message.route", map[string]any{"handle": r.Handle, "message": message})
	if err != nil {
		return nil, err
	}
	if status := asString(route["status"]); status != "dispatched" {
		return nil, errors.New(asString(route["error"]))
	}
	if handler == nil {
		return nil, errors.New("Rust A2A routing accepted an endpoint without a callback")
	}
	return handler(ctx, message)
}

func (r *A2ARouter) Request(ctx context.Context, sender string, recipient string, action string, payload any) (any, error) {
	msg, err := r.CreateMessage(sender, recipient, action, payload, "")
	if err != nil {
		return nil, err
	}
	return r.Send(ctx, msg)
}

func (r *A2ARouter) History(correlationID string, limit *int) ([]map[string]any, error) {
	if r.closed {
		return nil, errors.New("A2ARouter is closed")
	}
	payload := map[string]any{"handle": r.Handle}
	if correlationID != "" {
		payload["correlation_id"] = correlationID
	}
	if limit != nil {
		payload["limit"] = *limit
	}
	res, err := r.client.Invoke("a2a.history", payload)
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["messages"]), nil
}

func (r *A2ARouter) Clear() error {
	if r.closed {
		return errors.New("A2ARouter is closed")
	}
	_, err := r.client.Invoke("a2a.clear", map[string]any{"handle": r.Handle})
	return err
}

func (r *A2ARouter) Close() error {
	if r.closed {
		return nil
	}
	r.closed = true
	r.mu.Lock()
	r.endpoints = nil
	r.mu.Unlock()
	_, err := r.client.Invoke("handle.close", map[string]any{"handle": r.Handle})
	return err
}

// HttpRequestValidation represents the Rust-validated auth/body policy check.
type HttpRequestValidation struct {
	Allowed bool
	Status  int
	Error   *string
}

// HttpRoutePlan holds Rust's server.route decision.
type HttpRoutePlan struct {
	Action     string
	Prompt     *string
	Ndjson     bool
	Topic      *string
	SnapshotID *string
	Approved   bool
	Feedback   any
	Path       *string
}

// HttpServerPolicy wraps Rust's server.* bind, request validation, and routing policies.
type HttpServerPolicy struct {
	client *IshClient
}

func NewHttpServerPolicy(client *IshClient) *HttpServerPolicy {
	return &HttpServerPolicy{client: client}
}

func (p *HttpServerPolicy) ValidateBind(host string, hasAuthToken bool) error {
	_, err := p.validateBindOptions(host, hasAuthToken, nil)
	return err
}

// ValidateBindOptions validates the bind settings and returns Rust's canonical request timeout in seconds.
func (p *HttpServerPolicy) validateBindOptions(host string, hasAuthToken bool, requestTimeoutSeconds *float64) (float64, error) {
	payload := map[string]any{"has_auth_token": hasAuthToken}
	if host != "" {
		payload["host"] = host
	}
	if requestTimeoutSeconds != nil {
		payload["request_timeout_seconds"] = *requestTimeoutSeconds
	}
	result, err := p.client.Invoke("server.validate_bind", payload)
	if err != nil {
		return 0, err
	}
	value, ok := result["request_timeout_seconds"]
	if !ok {
		return 0, errors.New("Rust server.validate_bind omitted request_timeout_seconds")
	}
	switch number := value.(type) {
	case json.Number:
		seconds, parseErr := number.Float64()
		if parseErr != nil {
			return 0, fmt.Errorf("Rust server.validate_bind returned invalid request_timeout_seconds: %w", parseErr)
		}
		return seconds, nil
	case float64:
		return number, nil
	default:
		return 0, fmt.Errorf("Rust server.validate_bind returned non-numeric request_timeout_seconds (%T)", value)
	}
}

func (p *HttpServerPolicy) ValidateRequest(authorization string, authToken *string, contentLength int64, maxBodyBytes int64, transferEncoding string, hasContentLength bool) (HttpRequestValidation, error) {
	payload := map[string]any{
		"authorization":      authorization,
		"content_length":     contentLength,
		"max_body_bytes":     maxBodyBytes,
		"transfer_encoding":  transferEncoding,
		"has_content_length": hasContentLength,
	}
	if authToken != nil {
		payload["auth_token"] = *authToken
	}
	res, err := p.client.Invoke("server.validate_request", payload)
	if err != nil {
		return HttpRequestValidation{}, err
	}
	var errPtr *string
	if s, ok := res["error"].(string); ok {
		errPtr = &s
	}
	allowed, _ := res["allowed"].(bool)
	return HttpRequestValidation{Allowed: allowed, Status: int(toInt64(res["status"])), Error: errPtr}, nil
}

func (p *HttpServerPolicy) PlanRoute(method string, target string, body string, accept string) (HttpRoutePlan, error) {
	res, err := p.client.Invoke("server.route", map[string]any{
		"method": method, "target": target, "body": body, "accept": accept,
	})
	if err != nil {
		return HttpRoutePlan{}, err
	}
	strPtr := func(v any) *string {
		if s, ok := v.(string); ok {
			return &s
		}
		return nil
	}
	ndjson, _ := res["ndjson"].(bool)
	approved, _ := res["approved"].(bool)
	return HttpRoutePlan{
		Action:     asString(res["action"]),
		Prompt:     strPtr(res["prompt"]),
		Ndjson:     ndjson,
		Topic:      strPtr(res["topic"]),
		SnapshotID: strPtr(res["snapshot_id"]),
		Approved:   approved,
		Feedback:   res["feedback"],
		Path:       strPtr(res["path"]),
	}, nil
}

// HttpAgentAdapter provides callbacks for AgentHttpServer.
type HttpAgentAdapter interface {
	Run(ctx context.Context, prompt string) (any, error)
}

// HttpStreamingAgentAdapter is an optional stream capability used by /stream.
// Its event callback is synchronous so HTTP backpressure reaches the agent.
type HttpStreamingAgentAdapter interface {
	Stream(ctx context.Context, prompt string, onEvent StreamEventHandler) (map[string]any, error)
}

// HttpAgentEventsAdapter is an optional event-bus stream used by /events.
type HttpAgentEventsAdapter interface {
	Events(ctx context.Context, topic string, onEvent StreamEventHandler) error
}

// HttpAgentApprovalLookupAdapter provides optional approval snapshot lookup.
type HttpAgentApprovalLookupAdapter interface {
	LookupApproval(ctx context.Context, snapshotID string) (any, error)
}

// HttpAgentApprovalResumeAdapter provides optional approval resume handling.
type HttpAgentApprovalResumeAdapter interface {
	Resume(ctx context.Context, snapshotID string, approved bool, feedback any) (any, error)
}

// HttpAgentApprovalNotifier receives approval pauses raised during /run.
type HttpAgentApprovalNotifier interface {
	OnApprovalRequired(ctx context.Context, approval *ApprovalRequiredError)
}

// AgentHttpServer binds a Go net/http server while delegating policy & routing to Rust.
type AgentHttpServer struct {
	policy         *HttpServerPolicy
	agent          HttpAgentAdapter
	authToken      *string
	maxBodyBytes   int64
	timeout        time.Duration
	server         *http.Server
	listener       net.Listener
	host           string
	webhookURL     string
	publicBaseURL  string
	webhookTimeout *time.Duration
}

func NewAgentHttpServer(client *IshClient, agent HttpAgentAdapter, host string, port int, authToken *string, maxBodyBytes int64, requestTimeout time.Duration) (*AgentHttpServer, error) {
	if client == nil || agent == nil {
		return nil, errors.New("client and agent are required")
	}
	if host == "" {
		host = "127.0.0.1"
	}
	policy := NewHttpServerPolicy(client)
	timeoutSeconds := requestTimeout.Seconds()
	normalizedTimeout, err := policy.validateBindOptions(host, authToken != nil, &timeoutSeconds)
	if err != nil {
		return nil, err
	}
	requestTimeout = time.Duration(normalizedTimeout * float64(time.Second))
	ln, err := net.Listen("tcp", fmt.Sprintf("%s:%d", host, port))
	if err != nil {
		return nil, err
	}
	s := &AgentHttpServer{
		policy:       policy,
		agent:        agent,
		authToken:    authToken,
		maxBodyBytes: maxBodyBytes,
		timeout:      requestTimeout,
		listener:     ln,
		host:         host,
	}
	s.server = &http.Server{
		Handler:           http.HandlerFunc(s.serveHTTP),
		ReadHeaderTimeout: requestTimeout,
	}
	return s, nil
}

// SetApprovalWebhook configures best-effort Rust-owned approval webhook delivery.
func (s *AgentHttpServer) SetApprovalWebhook(url, publicBaseURL string, timeout time.Duration) {
	s.webhookURL, s.publicBaseURL = url, publicBaseURL
	s.webhookTimeout = &timeout
}

func (s *AgentHttpServer) Start() {
	go func() {
		_ = s.server.Serve(s.listener)
	}()
}

func (s *AgentHttpServer) Addr() string { return s.listener.Addr().String() }

func (s *AgentHttpServer) Close() error {
	return s.server.Close()
}

func (s *AgentHttpServer) serveHTTP(w http.ResponseWriter, r *http.Request) {
	hasCL := r.ContentLength >= 0
	cl := r.ContentLength
	if cl < 0 {
		cl = 0
	}
	val, err := s.policy.ValidateRequest(r.Header.Get("Authorization"), s.authToken, cl, s.maxBodyBytes, strings.Join(r.TransferEncoding, ","), hasCL)
	if err != nil {
		s.writeAgentJSON(w, http.StatusInternalServerError, map[string]any{"error": err.Error()})
		return
	}
	if !val.Allowed {
		message := "Request rejected"
		if val.Error != nil {
			message = *val.Error
		}
		s.writeAgentJSON(w, val.Status, map[string]any{"error": message})
		return
	}
	r.Body = http.MaxBytesReader(w, r.Body, s.maxBodyBytes)
	bodyBytes, readErr := io.ReadAll(r.Body)
	if readErr != nil {
		var maxErr *http.MaxBytesError
		if errors.As(readErr, &maxErr) {
			s.writeAgentJSON(w, http.StatusRequestEntityTooLarge, map[string]any{"error": "Request body too large"})
			return
		}
		s.writeAgentJSON(w, http.StatusRequestTimeout, map[string]any{"error": "Request timed out"})
		return
	}
	plan, err := s.policy.PlanRoute(r.Method, r.URL.RequestURI(), string(bodyBytes), r.Header.Get("Accept"))
	if err != nil {
		s.writeAgentJSON(w, http.StatusBadRequest, map[string]any{"error": err.Error()})
		return
	}
	switch plan.Action {
	case "health":
		s.writeAgentJSON(w, http.StatusOK, map[string]any{"status": "ok"})
	case "run":
		prompt := ""
		if plan.Prompt != nil {
			prompt = *plan.Prompt
		}
		out, rErr := s.agent.Run(r.Context(), prompt)
		if rErr != nil {
			var approval *ApprovalRequiredError
			if errors.As(rErr, &approval) {
				if notifier, ok := s.agent.(HttpAgentApprovalNotifier); ok {
					notifier.OnApprovalRequired(r.Context(), approval)
				}
				port := 0
				if addr, ok := s.listener.Addr().(*net.TCPAddr); ok {
					port = addr.Port
				}
				approvalRequest := map[string]any{
					"outcome":     "approval_required",
					"snapshot_id": approval.SnapshotID, "reason": approval.Reason, "action": approval.Action,
				}
				if s.publicBaseURL != "" {
					approvalRequest["public_base_url"] = s.publicBaseURL
				}
				approvalPlan, planErr := s.policy.client.Invoke("server.response_plan", approvalRequest)
				if planErr != nil {
					s.writeAgentJSON(w, http.StatusInternalServerError, map[string]any{"error": planErr.Error()})
					return
				}
				if s.webhookURL != "" {
					webhookRequest := map[string]any{
						"url": s.webhookURL, "host": s.host, "port": port,
						"snapshot_id": approval.SnapshotID,
						"reason":      approval.Reason, "action": approval.Action,
					}
					if s.publicBaseURL != "" {
						webhookRequest["public_base_url"] = s.publicBaseURL
					}
					if s.webhookTimeout != nil {
						webhookRequest["timeout_seconds"] = s.webhookTimeout.Seconds()
					}
					_, _ = s.policy.client.Invoke("server.notify_webhook", webhookRequest)
				}
				s.writeAgentJSON(w, int(toInt64(approvalPlan["status"])), approvalPlan["data"])
				return
			}
			s.writeAgentJSON(w, http.StatusInternalServerError, map[string]any{"error": rErr.Error()})
			return
		}
		s.writeAgentJSON(w, http.StatusOK, out)
	case "stream":
		streamingAgent, ok := s.agent.(HttpStreamingAgentAdapter)
		if !ok {
			s.writeAgentJSON(w, http.StatusNotImplemented, map[string]any{"error": "Agent streaming is not configured"})
			return
		}
		format := "sse"
		if plan.Ndjson {
			format = "ndjson"
		}
		streamPlan, err := s.policy.client.Invoke("server.stream_plan", map[string]any{"format": format})
		if err != nil {
			s.writeAgentJSON(w, http.StatusInternalServerError, map[string]any{"error": err.Error()})
			return
		}
		w.Header().Set("Content-Type", asString(streamPlan["content_type"]))
		w.Header().Set("Cache-Control", asString(streamPlan["cache_control"]))
		w.Header().Set("Connection", asString(streamPlan["connection"]))
		w.WriteHeader(int(toInt64(streamPlan["status"])))
		flusher, _ := w.(http.Flusher)
		if flusher != nil {
			flusher.Flush()
		}
		prompt := ""
		if plan.Prompt != nil {
			prompt = *plan.Prompt
		}
		var writeErr error
		_, streamErr := streamingAgent.Stream(r.Context(), prompt, func(event map[string]any) {
			if writeErr != nil {
				return
			}
			format := "sse"
			var eventSource any = "agent"
			if plan.Ndjson {
				format = "ndjson"
				eventSource = nil
			}
			var encoded map[string]any
			encoded, writeErr = s.policy.client.Invoke("server.stream_record", map[string]any{
				"format": format, "event_source": eventSource, "data": event,
			})
			frame := asString(encoded["record"])
			if writeErr == nil {
				_, writeErr = io.WriteString(w, frame)
				if writeErr == nil && flusher != nil {
					flusher.Flush()
				}
			}
		})
		if writeErr != nil || streamErr != nil {
			message := "HTTP stream write failed"
			if streamErr != nil {
				message = streamErr.Error()
			}
			if plan.Ndjson {
				if frame, frameErr := s.policy.client.Invoke("server.stream_record", map[string]any{
					"format": "ndjson", "event_source": "error", "data": map[string]any{"error": message},
				}); frameErr == nil {
					_, _ = io.WriteString(w, asString(frame["record"]))
				}
			} else if frame, frameErr := s.policy.client.Invoke("server.stream_record", map[string]any{
				"format": "sse", "event_source": "error", "data": map[string]any{"error": message},
			}); frameErr == nil {
				_, _ = io.WriteString(w, asString(frame["record"]))
			}
			if flusher != nil {
				flusher.Flush()
			}
		}
	case "events":
		eventAgent, ok := s.agent.(HttpAgentEventsAdapter)
		if !ok {
			s.writeAgentJSON(w, http.StatusNotImplemented, map[string]any{"error": "Agent event stream is not configured"})
			return
		}
		streamPlan, err := s.policy.client.Invoke("server.stream_plan", map[string]any{"format": "sse"})
		if err != nil {
			s.writeAgentJSON(w, http.StatusInternalServerError, map[string]any{"error": err.Error()})
			return
		}
		w.Header().Set("Content-Type", asString(streamPlan["content_type"]))
		w.Header().Set("Cache-Control", asString(streamPlan["cache_control"]))
		w.Header().Set("Connection", asString(streamPlan["connection"]))
		w.WriteHeader(int(toInt64(streamPlan["status"])))
		flusher, _ := w.(http.Flusher)
		if flusher != nil {
			flusher.Flush()
		}
		topic := "*"
		if plan.Topic != nil {
			topic = *plan.Topic
		}
		var writeErr error
		_ = eventAgent.Events(r.Context(), topic, func(event map[string]any) {
			if writeErr != nil {
				return
			}
			encoded, encodeErr := s.policy.client.Invoke("server.stream_record", map[string]any{
				"format": "sse", "event_source": "bus", "data": event,
			})
			if encodeErr != nil {
				writeErr = encodeErr
				return
			}
			_, writeErr = io.WriteString(w, asString(encoded["record"]))
			if writeErr == nil && flusher != nil {
				flusher.Flush()
			}
		})
	case "approval_lookup":
		approvalAgent, ok := s.agent.(HttpAgentApprovalLookupAdapter)
		if !ok {
			s.writeAgentJSON(w, http.StatusNotImplemented, map[string]any{"error": "Approval lookup is not configured"})
			return
		}
		snapshotID := ""
		if plan.SnapshotID != nil {
			snapshotID = *plan.SnapshotID
		}
		result, lookupErr := approvalAgent.LookupApproval(r.Context(), snapshotID)
		if lookupErr != nil {
			s.writeAgentJSON(w, http.StatusNotFound, map[string]any{"error": lookupErr.Error()})
			return
		}
		s.writeAgentJSON(w, http.StatusOK, result)
	case "approval_resume":
		approvalAgent, ok := s.agent.(HttpAgentApprovalResumeAdapter)
		if !ok {
			s.writeAgentJSON(w, http.StatusNotImplemented, map[string]any{"error": "Approval resume is not configured"})
			return
		}
		snapshotID := ""
		if plan.SnapshotID != nil {
			snapshotID = *plan.SnapshotID
		}
		result, resumeErr := approvalAgent.Resume(r.Context(), snapshotID, plan.Approved, plan.Feedback)
		if resumeErr != nil {
			s.writeAgentJSON(w, http.StatusInternalServerError, map[string]any{"error": resumeErr.Error()})
			return
		}
		s.writeAgentJSON(w, http.StatusOK, result)
	default:
		path := r.URL.Path
		if plan.Path != nil {
			path = *plan.Path
		}
		s.writeAgentJSON(w, http.StatusNotFound, map[string]any{"path": path})
	}
}

func (s *AgentHttpServer) writeAgentJSON(w http.ResponseWriter, status int, value any) {
	encoded, err := s.policy.client.Invoke("server.response_plan", map[string]any{"status": status, "data": value})
	if err != nil {
		w.Header().Set("Content-Type", "application/json; charset=utf-8")
		w.WriteHeader(http.StatusInternalServerError)
		_, _ = w.Write([]byte(`{"error":"Could not serialize response"}`))
		return
	}
	status = int(toInt64(encoded["status"]))
	w.Header().Set("Content-Type", asString(encoded["content_type"]))
	w.Header().Set("Connection", asString(encoded["connection"]))
	w.WriteHeader(status)
	_, _ = io.WriteString(w, asString(encoded["body"]))
}

// Metrics wraps Rust's metrics.* accumulator.
type Metrics struct {
	client *IshClient
	Handle string
	closed bool
}

func NewMetrics(client *IshClient) (*Metrics, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	res, err := client.Invoke("metrics.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	return &Metrics{client: client, Handle: asString(res["handle"])}, nil
}

func (m *Metrics) RecordCall(entityType string, durationMs *float64) error {
	if m.closed {
		return errors.New("Metrics is closed")
	}
	payload := map[string]any{"handle": m.Handle, "entity_type": entityType}
	if durationMs != nil {
		payload["duration_ms"] = *durationMs
	}
	_, err := m.client.Invoke("metrics.record_call", payload)
	return err
}

func (m *Metrics) RecordError() error {
	if m.closed {
		return errors.New("Metrics is closed")
	}
	_, err := m.client.Invoke("metrics.record_error", map[string]any{"handle": m.Handle})
	return err
}

func (m *Metrics) OnLifecycle(request map[string]any) error {
	if m.closed {
		return errors.New("Metrics is closed")
	}
	_, err := m.client.Invoke("metrics.on_lifecycle", map[string]any{"handle": m.Handle, "request": request})
	return err
}

func (m *Metrics) Snapshot() (map[string]any, error) {
	if m.closed {
		return nil, errors.New("Metrics is closed")
	}
	return m.client.Invoke("metrics.snapshot", map[string]any{"handle": m.Handle})
}

func (m *Metrics) Close() error {
	if m.closed {
		return nil
	}
	m.closed = true
	_, err := m.client.Invoke("handle.close", map[string]any{"handle": m.Handle})
	return err
}

// MetricsInterceptor adapts Metrics for AgentRunRequest.Lifecycle hooks.
type MetricsInterceptor struct {
	Metrics *Metrics
}

func NewMetricsInterceptor(client *IshClient) (*MetricsInterceptor, error) {
	m, err := NewMetrics(client)
	if err != nil {
		return nil, err
	}
	return &MetricsInterceptor{Metrics: m}, nil
}

func (i *MetricsInterceptor) OnLifecycle(request map[string]any) (any, bool, error) {
	err := i.Metrics.OnLifecycle(request)
	return nil, false, err
}

func (i *MetricsInterceptor) Snapshot() (map[string]any, error) { return i.Metrics.Snapshot() }
func (i *MetricsInterceptor) Close() error                      { return i.Metrics.Close() }

// OTelInterceptorOptions configures Rust OTLP span projection and export.
type OTelInterceptorOptions struct {
	Endpoint        string
	ServiceName     string
	Headers         map[string]string
	TraceExportData string
	ExportToMemory  bool
	Disabled        bool
	ExportTimeout   time.Duration
}

// OTelInterceptor is a thin lifecycle adapter for the Rust-owned exporter.
type OTelInterceptor struct {
	client *IshClient
	handle string
}

func NewOTelInterceptor(client *IshClient, options OTelInterceptorOptions, genai bool, preset string, apiKey string, secretKey string) (*OTelInterceptor, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{
		"export_to_memory": options.ExportToMemory,
		"disabled":         options.Disabled,
		"genai":            genai,
	}
	if options.ServiceName != "" {
		payload["service_name"] = options.ServiceName
	}
	if options.TraceExportData != "" {
		payload["trace_export_data"] = options.TraceExportData
	}
	if options.Headers != nil {
		payload["headers"] = options.Headers
	}
	if options.ExportTimeout > 0 {
		payload["export_timeout"] = options.ExportTimeout.Seconds()
	}
	if options.Endpoint != "" {
		payload["endpoint"] = options.Endpoint
	}
	if preset != "" {
		payload["preset"] = preset
	}
	if apiKey != "" {
		payload["api_key"] = apiKey
	}
	if secretKey != "" {
		payload["secret_key"] = secretKey
	}
	created, err := client.Invoke("otel.exporter.create", payload)
	if err != nil {
		return nil, err
	}
	return &OTelInterceptor{client: client, handle: asString(created["handle"])}, nil
}

func (o *OTelInterceptor) ExportedSpans() ([]map[string]any, error) {
	result, err := o.client.Invoke("otel.exporter.spans", map[string]any{"handle": o.handle})
	if err != nil {
		return nil, err
	}
	rows, ok := result["spans"].([]any)
	if !ok {
		return nil, errors.New("Rust otel.exporter.spans response is missing spans")
	}
	out := make([]map[string]any, 0, len(rows))
	for _, row := range rows {
		value, ok := row.(map[string]any)
		if !ok {
			return nil, errors.New("Rust otel.exporter.spans response contains an invalid span")
		}
		out = append(out, value)
	}
	return out, nil
}

func (o *OTelInterceptor) OnLifecycle(request map[string]any) (any, bool, error) {
	_, err := o.client.Invoke("otel.exporter.on_lifecycle", map[string]any{"handle": o.handle, "request": request})
	return nil, false, err
}

func (o *OTelInterceptor) Close() error {
	_, err := o.client.Invoke("handle.close", map[string]any{"handle": o.handle})
	return err
}

// Package-level portable helper wrappers over Rust JSON operations.

func ValidateAGUIEvent(client *IshClient, eventType string, data any, timestamp float64) (map[string]any, error) {
	return client.Invoke("agui.event.validate", map[string]any{
		"event_type": eventType, "data": data, "timestamp": timestamp,
	})
}

func FormatAGUISSE(client *IshClient, eventType string, data any, timestamp float64) (string, error) {
	res, err := client.Invoke("agui.event.sse", map[string]any{
		"event_type": eventType, "data": data, "timestamp": timestamp,
	})
	if err != nil {
		return "", err
	}
	return asString(res["sse"]), nil
}

func AssembleSystemPrompt(client *IshClient, baseInstructions string, subagents []SubagentPromptEntry, contextProjections []ContextProjection, contextBlock *string) (string, error) {
	if subagents == nil {
		subagents = []SubagentPromptEntry{}
	}
	if contextProjections == nil {
		contextProjections = []ContextProjection{}
	}
	payload := map[string]any{
		"base_instructions":   baseInstructions,
		"subagents":           subagents,
		"context_projections": contextProjections,
	}
	if contextBlock != nil {
		payload["context_block"] = *contextBlock
	}
	res, err := client.Invoke("prompt.assemble", payload)
	if err != nil {
		return "", err
	}
	return asString(res["prompt"]), nil
}

func MarkPromptCacheable(client *IshClient, content string) (map[string]any, error) {
	res, err := client.Invoke("model.cacheable_text", map[string]any{"content": content})
	if err != nil {
		return nil, err
	}
	blk, _ := res["block"].(map[string]any)
	return blk, nil
}

func SupportsTemperature(client *IshClient, model string) (bool, error) {
	res, err := client.Invoke("model.supports_temperature", map[string]any{"model": model})
	if err != nil {
		return false, err
	}
	s, _ := res["supported"].(bool)
	return s, nil
}

func Decide(client *IshClient, payload map[string]any) (map[string]any, error) {
	return client.Invoke("model.decide", payload)
}

func GenerateID(client *IshClient, prefix string, hexChars int) (string, error) {
	res, err := client.Invoke("id.generate", map[string]any{"prefix": prefix, "hex_chars": hexChars})
	if err != nil {
		return "", err
	}
	return asString(res["id"]), nil
}

func Sha256(client *IshClient, text string) (string, error) {
	res, err := client.Invoke("crypto.sha256", map[string]any{"text": text})
	if err != nil {
		return "", err
	}
	return asString(res["sha256"]), nil
}

func CryptoInfo(client *IshClient) (map[string]any, error) {
	return client.Invoke("crypto.info", map[string]any{})
}

// EnvironmentFingerprint holds captured file hashes and timestamp from CaptureEnvironmentFingerprint.
type EnvironmentFingerprint struct {
	FileHashes map[string]string
	Timestamp  float64
}

func CaptureEnvironmentFingerprint(client *IshClient, baseDir string, maxFiles *int64) (EnvironmentFingerprint, error) {
	if client == nil {
		return EnvironmentFingerprint{}, errors.New("client must not be nil")
	}
	request := map[string]any{}
	if baseDir != "" {
		request["base_dir"] = baseDir
	}
	if maxFiles != nil {
		request["max_files"] = *maxFiles
	}
	res, err := client.Invoke("env.fingerprint", request)
	if err != nil {
		return EnvironmentFingerprint{}, err
	}
	hashes := map[string]string{}
	if raw, ok := res["file_hashes"].(map[string]any); ok {
		for k, v := range raw {
			hashes[k] = asString(v)
		}
	}
	return EnvironmentFingerprint{FileHashes: hashes, Timestamp: toFloat64(res["timestamp"])}, nil
}

func VerifyEnvironmentIntegrity(client *IshClient, fileHashes map[string]string, baseDir string) (map[string][2]string, error) {
	if baseDir == "" {
		baseDir = "."
	}
	res, err := client.Invoke("env.verify", map[string]any{"base_dir": baseDir, "file_hashes": fileHashes})
	if err != nil {
		return nil, err
	}
	out := map[string][2]string{}
	if drift, ok := res["drift"].(map[string]any); ok {
		for k, v := range drift {
			if pair, ok := v.([]any); ok && len(pair) >= 2 {
				out[k] = [2]string{asString(pair[0]), asString(pair[1])}
			}
		}
	}
	return out, nil
}

func ParseTraceContext(client *IshClient, traceparent string, tracestate string) (map[string]any, error) {
	payload := map[string]any{"traceparent": traceparent}
	if tracestate != "" {
		payload["tracestate"] = tracestate
	}
	return client.Invoke("trace.context.parse", payload)
}

func FormatTraceContext(client *IshClient, traceID string, parentID string, traceFlags string) (string, error) {
	if traceFlags == "" {
		traceFlags = "01"
	}
	res, err := client.Invoke("trace.context.format", map[string]any{
		"trace_id": traceID, "parent_id": parentID, "trace_flags": traceFlags,
	})
	if err != nil {
		return "", err
	}
	return asString(res["traceparent"]), nil
}

func ChildTraceContext(client *IshClient, traceparent string, childSpanID string, tracestate string) (map[string]any, error) {
	payload := map[string]any{"traceparent": traceparent, "child_span_id": childSpanID}
	if tracestate != "" {
		payload["tracestate"] = tracestate
	}
	return client.Invoke("trace.context.child", payload)
}

func AcceptsSecretPath(client *IshClient, secretInputPaths []string, schema any, path string) (bool, error) {
	res, err := client.Invoke("tool.accepts_secret_path", map[string]any{
		"secret_input_paths": secretInputPaths, "schema": schema, "path": path,
	})
	if err != nil {
		return false, err
	}
	a, _ := res["accepted"].(bool)
	return a, nil
}

func ProjectOtelValue(client *IshClient, value any, mode string) (any, error) {
	if mode == "" {
		mode = "digest"
	}
	res, err := client.Invoke("otel.project", map[string]any{"value": value, "mode": mode})
	if err != nil {
		return nil, err
	}
	return res["projected"], nil
}

func BuildOtlpSpan(client *IshClient, payload map[string]any) (map[string]any, error) {
	return client.Invoke("otel.build_span", payload)
}

func DefaultLibraryEnvPath() string {
	for _, k := range []string{"ISH_CONFORMANCE_NATIVE_LIBRARY", "ISH_NATIVE_LIBRARY", "ISH_CORE_LIBRARY"} {
		if v := strings.TrimSpace(os.Getenv(k)); v != "" {
			return v
		}
	}
	return ""
}
