package ish

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"strings"
	"sync"
)

// ClientOptions configures native library loading for IshClient.
type ClientOptions struct {
	LibraryPath string
}

// IshError represents an error envelope or callback failure returned by the ISH Rust core.
type IshError struct {
	Message      string
	Code         string
	ResponseJSON string
	Cause        error
}

func (e *IshError) Error() string {
	if e == nil {
		return ""
	}
	return e.Message
}

func (e *IshError) Unwrap() error {
	if e == nil {
		return nil
	}
	return e.Cause
}

// HostModelProvider implements model inference in Go while Rust retains orchestration.
type HostModelProvider func(ctx context.Context, request map[string]any) (map[string]any, error)

// LifecycleHook inspects or mutates Rust runner lifecycle context payloads.
type LifecycleHook func(request map[string]any) (any, bool, error)

// PolicyCheckFunc returns whether a data-plane operation is permitted.
type PolicyCheckFunc func(request map[string]any) (bool, error)

// PolicyDecisionFunc evaluates and optionally sanitizes a data-plane payload.
type PolicyDecisionFunc func(request map[string]any) (any, error)

// StreamEventHandler receives parsed streaming events from an agent stream run.
type StreamEventHandler func(event map[string]any)

// ContextOffloadOptions configures automatic offloading of large tool outputs in Rust.
type ContextOffloadOptions struct {
	MaxBytes     *int   `json:"max_bytes,omitempty"`
	OffloadDir   string `json:"offload_dir,omitempty"`
	PreviewChars *int   `json:"preview_chars,omitempty"`
}

// AgentModel configures the provider/model endpoint used for an agent run.
type AgentModel struct {
	Provider                         string           `json:"provider,omitempty"`
	Name                             string           `json:"name,omitempty"`
	BaseUrl                          string           `json:"base_url,omitempty"`
	ApiKey                           string           `json:"api_key,omitempty"`
	Temperature                      *float64         `json:"temperature,omitempty"`
	RetryAttempts                    *int             `json:"retry_attempts,omitempty"`
	MaxOutputTokens                  *int             `json:"max_output_tokens,omitempty"`
	ReasoningEffort                  string           `json:"reasoning_effort,omitempty"`
	Timeout                          *float64         `json:"timeout,omitempty"`
	Store                            *bool            `json:"store,omitempty"`
	ExtraHeaders                     any              `json:"extra_headers,omitempty"`
	ExtraBody                        any              `json:"extra_body,omitempty"`
	StreamOptionsIncludeUsage        *bool            `json:"stream_options_include_usage,omitempty"`
	AnthropicPromptCaching           *bool            `json:"anthropic_prompt_caching,omitempty"`
	PromptCostPerMillionTokens       *float64         `json:"prompt_cost_per_million_tokens,omitempty"`
	CompletionCostPerMillionTokens   *float64         `json:"completion_cost_per_million_tokens,omitempty"`
	CachedPromptCostPerMillionTokens *float64         `json:"cached_prompt_cost_per_million_tokens,omitempty"`
	CacheWriteCostPerMillionTokens   *float64         `json:"cache_write_cost_per_million_tokens,omitempty"`
	CostRateProvenance               any              `json:"cost_rate_provenance,omitempty"`
	Providers                        []map[string]any `json:"providers,omitempty"`
	AdditionalProperties             map[string]any   `json:"-"`
}

// ModelCascade configures ordered provider fallback for the shared Rust runner.
type ModelCascade struct {
	Providers []map[string]any
}

// NewModelCascade builds an ordered ModelCascade matching TypeScript/C#/Java/Python.
func NewModelCascade(providers []AgentModel) (*ModelCascade, error) {
	items := make([]map[string]any, 0, len(providers))
	for _, p := range providers {
		m, err := structToMap(p, p.AdditionalProperties)
		if err != nil {
			return nil, err
		}
		items = append(items, m)
	}
	client, err := NewClient()
	if err != nil {
		return nil, err
	}
	defer client.Close()
	result, err := client.Invoke("model.cascade.normalize", map[string]any{"providers": items})
	if err != nil {
		return nil, err
	}
	normalized, _ := result["providers"].([]any)
	items = make([]map[string]any, 0, len(normalized))
	for _, value := range normalized {
		item, ok := value.(map[string]any)
		if !ok {
			return nil, errors.New("Rust returned invalid normalized model cascade")
		}
		items = append(items, item)
	}
	return &ModelCascade{Providers: items}, nil
}

// ToAgentModel converts the cascade into an AgentModel carrying Providers.
func (c *ModelCascade) ToAgentModel() *AgentModel {
	if c == nil {
		return nil
	}
	cloned := make([]map[string]any, len(c.Providers))
	for i, item := range c.Providers {
		cloned[i] = maps.Clone(item)
	}
	return &AgentModel{Providers: cloned}
}

// AgentTool defines a Rust-operation-backed or Go-callback tool exposed to an agent.
type AgentTool struct {
	Name                 string                                                           `json:"name"`
	Operation            string                                                           `json:"operation,omitempty"`
	Description          string                                                           `json:"description,omitempty"`
	Parameters           any                                                              `json:"parameters,omitempty"`
	ResultTextField      string                                                           `json:"result_text_field,omitempty"`
	BasePayload          map[string]any                                                   `json:"base_payload,omitempty"`
	RequiresApproval     *bool                                                            `json:"requires_approval,omitempty"`
	ReadOnly             *bool                                                            `json:"read_only,omitempty"`
	ReturnDirect         *bool                                                            `json:"return_direct,omitempty"`
	ExposedToModel       *bool                                                            `json:"exposed_to_model,omitempty"`
	SecretInputs         []string                                                         `json:"secret_inputs,omitempty"`
	RawHandles           *bool                                                            `json:"raw_handles,omitempty"`
	ParallelSafe         *bool                                                            `json:"parallel_safe,omitempty"`
	Mutates              *bool                                                            `json:"mutates,omitempty"`
	Unfoldable           *bool                                                            `json:"unfoldable,omitempty"`
	UnfoldStrategy       string                                                           `json:"unfold_strategy,omitempty"`
	RequiresSkill        string                                                           `json:"requires_skill,omitempty"`
	SkillCatalogHandle   string                                                           `json:"skill_catalog_handle,omitempty"`
	AdditionalProperties map[string]any                                                   `json:"-"`
	Execute              func(ctx context.Context, arguments map[string]any) (any, error) `json:"-"`
}

// AgentSubagent configures a portable Rust child agent or Go host subagent callback.
type AgentSubagent struct {
	Name             string                                                      `json:"name"`
	Description      string                                                      `json:"description,omitempty"`
	Instructions     string                                                      `json:"instructions,omitempty"`
	Model            *AgentModel                                                 `json:"model,omitempty"`
	Tools            []string                                                    `json:"tools,omitempty"`
	MaxTurns         *int                                                        `json:"max_turns,omitempty"`
	MaxDepth         *int                                                        `json:"max_depth,omitempty"`
	PassByReference  *bool                                                       `json:"pass_by_reference,omitempty"`
	ReturnDirect     *bool                                                       `json:"return_direct,omitempty"`
	RequiresApproval *bool                                                       `json:"requires_approval,omitempty"`
	Subagents        []AgentSubagent                                             `json:"subagents,omitempty"`
	HostExecute      func(ctx context.Context, args map[string]any) (any, error) `json:"-"`
}

// AgentRunRequest carries every option for Rust's agent.run operation plus Go host adapters.
type AgentRunRequest struct {
	Model                            *AgentModel        `json:"model,omitempty"`
	Tools                            []AgentTool        `json:"tools,omitempty"`
	MaxTurns                         *int               `json:"max_turns,omitempty"`
	AgentName                        string             `json:"agent_name,omitempty"`
	Preset                           string             `json:"preset,omitempty"`
	Sovereign                        *bool              `json:"sovereign,omitempty"`
	SpeculativeDraftModel            *AgentModel        `json:"speculative_draft_model,omitempty"`
	SpeculativeGate                  string             `json:"speculative_gate,omitempty"`
	Subagents                        []AgentSubagent    `json:"subagents,omitempty"`
	MaxDepth                         *int               `json:"max_depth,omitempty"`
	PassByReference                  *bool              `json:"pass_by_reference,omitempty"`
	TraceId                          string             `json:"trace_id,omitempty"`
	SystemPrompt                     *string            `json:"system_prompt,omitempty"`
	UserPrompt                       *string            `json:"user_prompt,omitempty"`
	History                          []map[string]any   `json:"history,omitempty"`
	ApprovedActions                  []map[string]any   `json:"approved_actions,omitempty"`
	Timeout                          *float64           `json:"timeout,omitempty"`
	MaxCostUsd                       *float64           `json:"max_cost_usd,omitempty"`
	CostRateProvenance               any                `json:"cost_rate_provenance,omitempty"`
	PromptCostPerMillionTokens       *float64           `json:"prompt_cost_per_million_tokens,omitempty"`
	CompletionCostPerMillionTokens   *float64           `json:"completion_cost_per_million_tokens,omitempty"`
	CachedPromptCostPerMillionTokens *float64           `json:"cached_prompt_cost_per_million_tokens,omitempty"`
	CacheWriteCostPerMillionTokens   *float64           `json:"cache_write_cost_per_million_tokens,omitempty"`
	MaxTotalTokens                   *int64             `json:"max_total_tokens,omitempty"`
	StructuredOutputSchema           any                `json:"structured_output_schema,omitempty"`
	StructuredOutputRetries          *int               `json:"structured_output_retries,omitempty"`
	OnBudgetExceeded                 string             `json:"on_budget_exceeded,omitempty"`
	AutoVirtualize                   *bool              `json:"auto_virtualize,omitempty"`
	VirtualizeThreshold              *int               `json:"virtualize_threshold,omitempty"`
	ContextOffload                   any                `json:"context_offload,omitempty"`
	TombstoneObservations            *bool              `json:"tombstone_observations,omitempty"`
	TombstoneThreshold               *int               `json:"tombstone_threshold,omitempty"`
	ContextCompaction                any                `json:"context_compaction,omitempty"`
	CompactionTurnThreshold          *int               `json:"compaction_turn_threshold,omitempty"`
	EnableCircuitBreaker             *bool              `json:"enable_circuit_breaker,omitempty"`
	SkipRustDeref                    *bool              `json:"skip_rust_deref,omitempty"`
	ResolveSourceDataInRust          *bool              `json:"resolve_source_data_in_rust,omitempty"`
	SanitizeLiteralArguments         *bool              `json:"sanitize_literal_arguments,omitempty"`
	MaxUnfoldedCalls                 *int               `json:"max_unfolded_calls,omitempty"`
	KnownSecrets                     []string           `json:"known_secrets,omitempty"`
	ExpectedArtifacts                []string           `json:"expected_artifacts,omitempty"`
	ArtifactBarrier                  any                `json:"artifact_barrier,omitempty"`
	MaxArtifactRetries               *int               `json:"max_artifact_retries,omitempty"`
	InitialSourceData                map[string]any     `json:"initial_source_data,omitempty"`
	InheritedSourceData              map[string]any     `json:"inherited_source_data,omitempty"`
	WorkerId                         *int64             `json:"worker_id,omitempty"`
	Guardrails                       map[string]any     `json:"guardrails,omitempty"`
	BlobTableHandle                  string             `json:"blob_table_handle,omitempty"`
	ObjectTableHandle                string             `json:"object_table_handle,omitempty"`
	PersistenceHandle                string             `json:"persistence_handle,omitempty"`
	SessionId                        string             `json:"session_id,omitempty"`
	DataPolicyHandle                 string             `json:"data_policy_handle,omitempty"`
	SecretMaskerHandle               string             `json:"secret_masker_handle,omitempty"`
	DataPlanePolicy                  any                `json:"data_plane_policy,omitempty"`
	CheckpointRunId                  string             `json:"checkpoint_run_id,omitempty"`
	ResumeCheckpoint                 *bool              `json:"resume_checkpoint,omitempty"`
	ExecutionFingerprint             string             `json:"execution_fingerprint,omitempty"`
	TraceContext                     map[string]any     `json:"trace_context,omitempty"`
	ContextWindowTokens              *int               `json:"context_window_tokens,omitempty"`
	SkillCatalogHandle               string             `json:"skill_catalog_handle,omitempty"`
	Context                          *ContextStore      `json:"-"`
	ContextKeys                      []string           `json:"-"`
	PolicyCheck                      PolicyCheckFunc    `json:"-"`
	PolicyDecision                   PolicyDecisionFunc `json:"-"`
	Policy                           *DataPlanePolicy   `json:"-"`
	Lifecycle                        LifecycleHook      `json:"-"`
	ModelCallback                    HostModelProvider  `json:"-"`
	AdditionalProperties             map[string]any     `json:"-"`
}

// CancellationToken manages an explicit native cancellation token handle.
type CancellationToken struct {
	mu     sync.Mutex
	bridge *nativeBridge
	raw    any
	cancel func()
	closed bool
}

// NewCancellationToken allocates an explicit native Rust cancellation token.
func (c *IshClient) NewCancellationToken() (*CancellationToken, error) {
	if c == nil || c.closed || c.bridge == nil {
		return nil, errors.New("IshClient is closed")
	}
	rawTok, err := c.bridge.newCancelToken()
	if err != nil {
		return nil, err
	}
	return &CancellationToken{
		bridge: c.bridge,
		raw:    rawTok,
		cancel: func() { c.bridge.cancelToken(rawTok) },
	}, nil
}

// Cancel signals the underlying Rust cancellation token.
func (t *CancellationToken) Cancel() {
	if t == nil {
		return
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	if !t.closed && t.cancel != nil {
		t.cancel()
	}
}

// Close releases the native cancellation token.
func (t *CancellationToken) Close() {
	if t == nil {
		return
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	if t.closed {
		return
	}
	t.closed = true
	if t.bridge != nil && t.raw != nil {
		freeNativeToken(t.bridge, t.raw)
	}
	t.raw = nil
	t.cancel = nil
}

// IshClient manages a loaded libish_core runtime instance.
type IshClient struct {
	bridge      *nativeBridge
	abiVersion  uint32
	libraryPath string
	mu          sync.RWMutex
	closed      bool
}

// NewClient initializes an IshClient using environment or repository library search paths.
func NewClient() (*IshClient, error) {
	return NewClientWithOptions(ClientOptions{})
}

// NewClientWithOptions initializes an IshClient with explicit ClientOptions.
func NewClientWithOptions(options ClientOptions) (*IshClient, error) {
	bridge, ver, err := openNativeBridge(options.LibraryPath)
	if err != nil {
		return nil, err
	}
	return &IshClient{
		bridge:      bridge,
		abiVersion:  ver,
		libraryPath: bridge.path,
	}, nil
}

// Close releases the underlying native library handle.
func (c *IshClient) Close() error {
	if c == nil {
		return nil
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.closed {
		return nil
	}
	c.closed = true
	if c.bridge != nil {
		c.bridge.close()
	}
	return nil
}

// AbiVersion returns the packed major/minor ABI version reported by libish_core.
func (c *IshClient) AbiVersion() uint32 {
	return c.abiVersion
}

// InvokeRaw executes a Rust JSON ABI operation and returns its decoded `data` payload as any.
func (c *IshClient) InvokeRaw(operation string, payload any) (any, error) {
	c.mu.RLock()
	closed := c.closed
	bridge := c.bridge
	c.mu.RUnlock()
	if closed || bridge == nil {
		return nil, errors.New("IshClient is closed")
	}
	if strings.TrimSpace(operation) == "" {
		return nil, errors.New("operation must not be empty")
	}
	if payload == nil {
		payload = map[string]any{}
	}
	encoded, err := encodeJSONString(payload)
	if err != nil {
		return nil, err
	}
	raw, err := bridge.call(operation, encoded)
	if err != nil {
		return nil, err
	}
	return parseEnvelope(raw)
}

// Invoke executes a Rust JSON ABI operation whose `data` payload is a JSON object.
func (c *IshClient) Invoke(operation string, payload any) (map[string]any, error) {
	data, err := c.InvokeRaw(operation, payload)
	if err != nil {
		return nil, err
	}
	if data == nil {
		return map[string]any{}, nil
	}
	m, ok := data.(map[string]any)
	if !ok {
		return nil, fmt.Errorf("operation '%s' returned non-object data (%T)", operation, data)
	}
	return m, nil
}

// AbiSchema returns the Rust ABI schema catalog or one operation's schema.
func (c *IshClient) AbiSchema(operation string) (map[string]any, error) {
	payload := map[string]any{}
	if operation != "" {
		payload["operation"] = operation
	}
	return c.Invoke("abi.schema", payload)
}

// AbiValidate validates an operation request payload against the Rust schema catalog.
func (c *IshClient) AbiValidate(operation string, payload any) (map[string]any, error) {
	return c.Invoke("abi.validate", map[string]any{"operation": operation, "payload": payload})
}

// Run executes an AgentRunRequest synchronously with full callback and cancellation support.
func (c *IshClient) Run(ctx context.Context, request AgentRunRequest) (map[string]any, error) {
	return c.runOrStream(ctx, request, false, nil)
}

// RunAgent executes an AgentRunRequest without callbacks or with a nil context helper.
func (c *IshClient) RunAgent(request AgentRunRequest) (map[string]any, error) {
	return c.Run(context.Background(), request)
}

// Stream executes an AgentRunRequest in streaming mode, invoking onEvent for each event.
func (c *IshClient) Stream(ctx context.Context, request AgentRunRequest, onEvent StreamEventHandler) (map[string]any, error) {
	return c.runOrStream(ctx, request, true, onEvent)
}

// StreamAgent streams an AgentRunRequest with a background context.
func (c *IshClient) StreamAgent(request AgentRunRequest, onEvent StreamEventHandler) (map[string]any, error) {
	return c.Stream(context.Background(), request, onEvent)
}

func (c *IshClient) runOrStream(ctx context.Context, request AgentRunRequest, stream bool, onEvent StreamEventHandler) (map[string]any, error) {
	c.mu.RLock()
	closed := c.closed
	bridge := c.bridge
	c.mu.RUnlock()
	if closed || bridge == nil {
		return nil, errors.New("IshClient is closed")
	}
	prepared, err := c.prepareAgentRequest(request)
	if err != nil {
		return nil, err
	}
	if prepared.implicitCtx != nil {
		defer prepared.implicitCtx.Close()
	}

	toolMap := make(map[string]func(context.Context, map[string]any) (any, error))
	for _, t := range prepared.request.Tools {
		if t.Execute != nil {
			toolMap[t.Name] = t.Execute
		}
	}
	payloadMap, err := serializeAgentRequest(prepared.request)
	if err != nil {
		return nil, err
	}
	payloadJSON, err := encodeJSONString(payloadMap)
	if err != nil {
		return nil, err
	}

	var policyDecision PolicyDecisionFunc
	if prepared.request.PolicyDecision != nil {
		policyDecision = prepared.request.PolicyDecision
	} else if prepared.request.Policy != nil && prepared.request.Policy.hasCustomEngine() {
		policyDecision = prepared.request.Policy.evaluateHostCallback
	}

	hasCallbacks := stream ||
		prepared.request.PolicyCheck != nil ||
		policyDecision != nil ||
		len(toolMap) > 0 ||
		prepared.request.Lifecycle != nil ||
		prepared.request.ModelCallback != nil ||
		(ctx != nil && ctx.Done() != nil)

	if !hasCallbacks {
		return c.Invoke("agent.run", payloadMap)
	}

	state := &nativeCallbackState{
		onStream:       onEvent,
		policyCheck:    prepared.request.PolicyCheck,
		policyDecision: policyDecision,
		lifecycleCall:  prepared.request.Lifecycle,
	}
	if len(toolMap) > 0 {
		state.toolCall = func(name string, args map[string]any) (string, error) {
			fn, ok := toolMap[name]
			if !ok {
				return "", fmt.Errorf("no Go tool is registered as '%s'", name)
			}
			callCtx := ctx
			if callCtx == nil {
				callCtx = context.Background()
			}
			res, err := fn(callCtx, args)
			if err != nil {
				return "", err
			}
			if s, ok := res.(string); ok {
				return s, nil
			}
			return encodeJSONValue(res)
		}
	}
	if prepared.request.ModelCallback != nil {
		cb := prepared.request.ModelCallback
		state.modelCall = func(req map[string]any) (any, error) {
			callCtx := ctx
			if callCtx == nil {
				callCtx = context.Background()
			}
			return cb(callCtx, req)
		}
	}

	raw, err := bridge.runAgentV3(ctx, payloadJSON, stream, state)
	if err != nil {
		return nil, err
	}
	data, err := parseEnvelope(raw)
	if err != nil {
		return nil, err
	}
	m, ok := data.(map[string]any)
	if !ok {
		return nil, fmt.Errorf("agent.run returned non-object data (%T)", data)
	}
	return m, nil
}

type preparedAgentRun struct {
	request     AgentRunRequest
	implicitCtx *ContextStore
}

func (c *IshClient) prepareAgentRequest(req AgentRunRequest) (*preparedAgentRun, error) {
	var implicitCtx *ContextStore
	ctxStore := req.Context
	if ctxStore == nil && req.PassByReference != nil && *req.PassByReference {
		created, err := NewContextStore(c, "")
		if err != nil {
			return nil, err
		}
		ctxStore = created
		implicitCtx = created
	}

	hostSubagents := make([]AgentSubagent, 0)
	rustSubagents := make([]AgentSubagent, 0)
	for _, sub := range req.Subagents {
		if sub.HostExecute != nil {
			hostSubagents = append(hostSubagents, sub)
		} else {
			rustSubagents = append(rustSubagents, sub)
		}
	}

	hostDescriptors := make([]map[string]any, 0, len(hostSubagents))
	byName := make(map[string]AgentSubagent, len(hostSubagents))
	if len(hostSubagents) > 0 {
		for _, sub := range hostSubagents {
			byName[sub.Name] = sub
			hostDescriptors = append(hostDescriptors, map[string]any{
				"name": sub.Name, "description": sub.Description,
				"return_direct":     sub.ReturnDirect != nil && *sub.ReturnDirect,
				"requires_approval": sub.RequiresApproval != nil && *sub.RequiresApproval,
			})
		}
	}

	toolDescriptors := make([]map[string]any, 0, len(req.Tools))
	for _, tool := range req.Tools {
		descriptor, err := structToMap(tool, tool.AdditionalProperties)
		if err != nil {
			if implicitCtx != nil {
				implicitCtx.Close()
			}
			return nil, err
		}
		delete(descriptor, "execute")
		toolDescriptors = append(toolDescriptors, descriptor)
	}
	nativeDescriptors := make([]map[string]any, 0, len(rustSubagents))
	for _, sub := range rustSubagents {
		descriptor, err := structToMap(sub, nil)
		if err != nil {
			if implicitCtx != nil {
				implicitCtx.Close()
			}
			return nil, err
		}
		nativeDescriptors = append(nativeDescriptors, descriptor)
	}
	planArgs := map[string]any{
		"agent_name": req.AgentName, "tools": toolDescriptors,
		"subagents": nativeDescriptors, "host_subagents": hostDescriptors,
		"context_keys":         req.ContextKeys,
		"system_prompt":        req.SystemPrompt,
		"skill_catalog_handle": req.SkillCatalogHandle,
	}
	if ctxStore != nil {
		handle, err := ctxStore.Handle()
		if err != nil {
			if implicitCtx != nil {
				implicitCtx.Close()
			}
			return nil, err
		}
		planArgs["context_handle"] = handle
		if ctxStore.storageDir != "" {
			planArgs["context_storage_dir"] = ctxStore.storageDir
		}
		previews := make([]map[string]any, 0)
		for _, key := range req.ContextKeys {
			if value, ok := ctxStore.tryGetHostValue(key); ok {
				previews = append(previews, map[string]any{"key": key, "text": fmt.Sprint(value)})
			}
		}
		planArgs["context_host_entries"] = previews
	}
	planned, err := c.Invoke("agent.request.plan", planArgs)
	if err != nil {
		if implicitCtx != nil {
			implicitCtx.Close()
		}
		return nil, err
	}
	var tools []AgentTool
	encodedTools, err := json.Marshal(planned["tools"])
	if err == nil {
		err = json.Unmarshal(encodedTools, &tools)
	}
	if err != nil {
		if implicitCtx != nil {
			implicitCtx.Close()
		}
		return nil, fmt.Errorf("Rust returned invalid planned tools: %w", err)
	}
	callbacks := make(map[string]func(context.Context, map[string]any) (any, error), len(req.Tools))
	for _, tool := range req.Tools {
		if tool.Execute != nil {
			callbacks[tool.Name] = tool.Execute
		}
	}
	for index := range tools {
		tools[index].Execute = callbacks[tools[index].Name]
	}
	if len(hostSubagents) > 0 {
		byNameCopy := byName
		descriptorsCopy := hostDescriptors
		for index := range tools {
			if tools[index].Name != "task" {
				continue
			}
			tools[index].Execute = func(ctx context.Context, args map[string]any) (any, error) {
				norm, err := c.Invoke("subagent.task.normalize", map[string]any{"arguments": args})
				if err != nil {
					return nil, err
				}
				childName, _ := norm["subagent_name"].(string)
				child, ok := byNameCopy[childName]
				if !ok || child.HostExecute == nil {
					message, err := c.Invoke("subagent.task.schema", map[string]any{"host_subagents": descriptorsCopy, "unknown_name": childName})
					if err != nil {
						return nil, err
					}
					return asString(message["unknown_message"]), nil
				}
				return child.HostExecute(ctx, norm)
			}
		}
	}
	systemPrompt := req.SystemPrompt
	if value, ok := planned["system_prompt"].(string); ok {
		systemPrompt = &value
	}

	out := req
	out.Context = ctxStore
	out.Tools = tools
	out.Subagents = rustSubagents
	out.SystemPrompt = systemPrompt
	return &preparedAgentRun{request: out, implicitCtx: implicitCtx}, nil
}

func serializeAgentRequest(req AgentRunRequest) (map[string]any, error) {
	if len(req.Subagents) == 0 {
		// Ensure omitted when empty unless explicitly needed
	}
	payload, err := structToMap(req, req.AdditionalProperties)
	if err != nil {
		return nil, err
	}
	if len(req.Tools) > 0 {
		serializedTools := make([]map[string]any, 0, len(req.Tools))
		for _, t := range req.Tools {
			tm, err := structToMap(t, t.AdditionalProperties)
			if err != nil {
				return nil, err
			}
			if t.Execute != nil {
				delete(tm, "operation")
			}
			serializedTools = append(serializedTools, tm)
		}
		payload["tools"] = serializedTools
	}
	if req.Model != nil && len(req.Model.AdditionalProperties) > 0 {
		mm, err := structToMap(req.Model, req.Model.AdditionalProperties)
		if err != nil {
			return nil, err
		}
		payload["model"] = mm
	}
	return payload, nil
}

func structToMap(v any, extra map[string]any) (map[string]any, error) {
	encoded, err := encodeJSONString(v)
	if err != nil {
		return nil, err
	}
	var m map[string]any
	if err := decodeJSONString(encoded, &m); err != nil {
		return nil, err
	}
	if m == nil {
		m = map[string]any{}
	}
	for k, val := range extra {
		m[k] = val
	}
	return m, nil
}

func parseEnvelope(raw string) (any, error) {
	var env map[string]any
	if err := decodeJSONString(raw, &env); err != nil {
		return nil, &IshError{Message: fmt.Sprintf("ISH returned invalid JSON envelope: %v", err), ResponseJSON: raw, Cause: err}
	}
	ok, _ := env["ok"].(bool)
	if !ok {
		msg, _ := env["error"].(string)
		if msg == "" {
			msg = "Unknown ISH error"
		}
		code, _ := env["code"].(string)
		return nil, &IshError{Message: msg, Code: code, ResponseJSON: raw}
	}
	data, exists := env["data"]
	if !exists {
		return nil, &IshError{Message: "ISH returned a successful envelope without a data field", ResponseJSON: raw}
	}
	return data, nil
}

// Agent wraps an IshClient and default AgentRunRequest configuration.
type Agent struct {
	Client  *IshClient
	Request AgentRunRequest
}

// NewAgent constructs an Agent bound to client and base request defaults.
func NewAgent(client *IshClient, defaults AgentRunRequest) *Agent {
	return &Agent{Client: client, Request: defaults}
}

// Run executes the agent with a prompt and optional per-call overrides merged onto defaults.
func (a *Agent) Run(ctx context.Context, prompt string, override ...AgentRunRequest) (map[string]any, error) {
	req := a.mergeRequest(prompt, override...)
	return a.Client.Run(ctx, req)
}

// Stream executes the agent in streaming mode with a prompt and event callback.
func (a *Agent) Stream(ctx context.Context, prompt string, onEvent StreamEventHandler, override ...AgentRunRequest) (map[string]any, error) {
	req := a.mergeRequest(prompt, override...)
	return a.Client.Stream(ctx, req, onEvent)
}

// Close is retained as a lifecycle hook for parity with host SDKs.
func (a *Agent) Close() error { return nil }

func (a *Agent) mergeRequest(prompt string, override ...AgentRunRequest) AgentRunRequest {
	req := a.Request
	if prompt != "" || req.UserPrompt == nil {
		req.UserPrompt = StringPtr(prompt)
	}
	if len(override) > 0 {
		ov := override[0]
		if ov.Model != nil {
			req.Model = ov.Model
		}
		if ov.Tools != nil {
			req.Tools = ov.Tools
		}
		if ov.SystemPrompt != nil {
			req.SystemPrompt = ov.SystemPrompt
		}
		if ov.UserPrompt != nil {
			req.UserPrompt = ov.UserPrompt
		}
		if ov.History != nil {
			req.History = ov.History
		}
		if ov.SessionId != "" {
			req.SessionId = ov.SessionId
		}
		if ov.PersistenceHandle != "" {
			req.PersistenceHandle = ov.PersistenceHandle
		}
		if ov.CheckpointRunId != "" {
			req.CheckpointRunId = ov.CheckpointRunId
		}
		if ov.ResumeCheckpoint != nil {
			req.ResumeCheckpoint = ov.ResumeCheckpoint
		}
		if ov.ExecutionFingerprint != "" {
			req.ExecutionFingerprint = ov.ExecutionFingerprint
		}
		if ov.Lifecycle != nil {
			req.Lifecycle = ov.Lifecycle
		}
		if ov.PolicyDecision != nil {
			req.PolicyDecision = ov.PolicyDecision
		}
		if ov.PolicyCheck != nil {
			req.PolicyCheck = ov.PolicyCheck
		}
		if ov.Policy != nil {
			req.Policy = ov.Policy
		}
		if ov.ModelCallback != nil {
			req.ModelCallback = ov.ModelCallback
		}
	}
	return req
}

func promptProjectionValue(client *IshClient, value any) (string, error) {
	result, err := client.Invoke("context.prompt_projection", map[string]any{"value": value})
	if err != nil {
		return "", err
	}
	text, ok := result["value"].(string)
	if !ok {
		return "", errors.New("Rust context prompt projection omitted value")
	}
	return text, nil
}

// BoolPtr returns a pointer to b.
func BoolPtr(b bool) *bool { return &b }

// IntPtr returns a pointer to v.
func IntPtr(v int) *int { return &v }

// Int64Ptr returns a pointer to v.
func Int64Ptr(v int64) *int64 { return &v }

// Float64Ptr returns a pointer to v.
func Float64Ptr(v float64) *float64 { return &v }

// StringPtr returns a pointer to s.
func StringPtr(s string) *string { return &s }
