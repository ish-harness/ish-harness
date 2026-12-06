package ish

import (
	"context"
	"errors"
	"fmt"
	"runtime/cgo"
	"sync/atomic"
)

// RingBufferStats reports WAL buffer occupancy and durable sequence progress.
type RingBufferStats struct {
	Head            uint64
	DurableSequence uint64
	Buffered        uint64
	Capacity        uint64
}

// Snapshot holds a persisted snapshot payload and its optimistic revision number.
type Snapshot struct {
	Payload  map[string]any
	Revision int64
}

// SnapshotSaveResult holds the outcome of SaveSnapshotClaimed.
type SnapshotSaveResult struct {
	Saved    bool
	Revision *int64
}

// SideEffectCapabilityTier declares idempotency recovery semantics for side-effecting tool calls.
type SideEffectCapabilityTier string

const (
	SideEffectTierStableIdempotency SideEffectCapabilityTier = "StableIdempotency"
	SideEffectTierStatusLookup      SideEffectCapabilityTier = "StatusLookup"
	SideEffectTierNeither           SideEffectCapabilityTier = "Neither"
)

// SideEffectStatus represents the Rust durable intent state machine states.
type SideEffectStatus string

const (
	SideEffectStatusPendingIntent                SideEffectStatus = "PendingIntent"
	SideEffectStatusCommittedIntent              SideEffectStatus = "CommittedIntent"
	SideEffectStatusExecuted                     SideEffectStatus = "Executed"
	SideEffectStatusCompleted                    SideEffectStatus = "Completed"
	SideEffectStatusFailed                       SideEffectStatus = "Failed"
	SideEffectStatusManualReconciliationRequired SideEffectStatus = "ManualReconciliationRequired"
)

// SideEffectIntent models a persisted tool side-effect intent.
type SideEffectIntent struct {
	IntentID       string                   `json:"intent_id"`
	StepID         string                   `json:"step_id"`
	IdempotencyKey string                   `json:"idempotency_key"`
	ToolName       string                   `json:"tool_name"`
	ArgumentsJSON  string                   `json:"arguments_json"`
	CapabilityTier SideEffectCapabilityTier `json:"capability_tier"`
	Status         SideEffectStatus         `json:"status"`
	CreatedAt      float64                  `json:"created_at"`
	UpdatedAt      float64                  `json:"updated_at"`
	ResultJSON     *string                  `json:"result_json,omitempty"`
	ErrorMessage   *string                  `json:"error_message,omitempty"`
}

// IrreversibleIntentClaim reports the outcome of ClaimIrreversibleIntent.
type IrreversibleIntentClaim struct {
	Claimed             bool
	CompletedResultJSON *string
}

// PersistenceStore wraps Rust SQLite WAL persistence operations.
type PersistenceStore struct {
	client *IshClient
	Handle string
	closed bool
}

// NewPersistenceStore opens or creates a Rust SQLite WAL store.
func NewPersistenceStore(client *IshClient, path string, mode string, capacity *uint64, overflowPolicy string) (*PersistenceStore, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{}
	if path != "" {
		payload["path"] = path
	}
	if mode != "" {
		payload["mode"] = mode
	}
	if capacity != nil {
		payload["capacity"] = *capacity
	}
	if overflowPolicy != "" {
		payload["overflow_policy"] = overflowPolicy
	}
	res, err := client.Invoke("persistence.create", payload)
	if err != nil {
		return nil, err
	}
	return &PersistenceStore{client: client, Handle: asString(res["handle"])}, nil
}

func (p *PersistenceStore) AwaitDurableAck(sequence uint64, timeoutMs *float64) error {
	payload := map[string]any{"handle": p.Handle, "seq": sequence}
	if timeoutMs != nil {
		payload["timeout_ms"] = *timeoutMs
	}
	_, err := p.client.Invoke("persistence.await_durable_ack", payload)
	return err
}

func (p *PersistenceStore) GetRingBufferStats() (RingBufferStats, error) {
	res, err := p.client.Invoke("persistence.ring_buffer_stats", map[string]any{"handle": p.Handle})
	if err != nil {
		return RingBufferStats{}, err
	}
	return RingBufferStats{
		Head:            toUint64(res["head"]),
		DurableSequence: toUint64(res["durable_seq"]),
		Buffered:        toUint64(res["buffered"]),
		Capacity:        toUint64(res["capacity"]),
	}, nil
}

func (p *PersistenceStore) StartTrace(traceID string, agentName string, inputPrompt string, startTime *float64) error {
	payload := map[string]any{"handle": p.Handle, "trace_id": traceID, "input_prompt": inputPrompt}
	if agentName != "" {
		payload["agent_name"] = agentName
	}
	if startTime != nil {
		payload["start_time"] = *startTime
	}
	_, err := p.client.Invoke("persistence.trace.start", payload)
	return err
}

func (p *PersistenceStore) FinishTrace(traceID string, status string, endTime *float64) error {
	payload := map[string]any{"handle": p.Handle, "trace_id": traceID}
	if status != "" {
		payload["status"] = status
	}
	if endTime != nil {
		payload["end_time"] = *endTime
	}
	_, err := p.client.Invoke("persistence.trace.finish", payload)
	return err
}

func (p *PersistenceStore) ListTraces(limit *uint64) ([]map[string]any, error) {
	payload := map[string]any{"handle": p.Handle}
	if limit != nil {
		payload["limit"] = *limit
	}
	res, err := p.client.Invoke("persistence.trace.list", payload)
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["traces"]), nil
}

func (p *PersistenceStore) LogSpan(spanID string, traceID string, name string, entityType string, output any, parentSpanID *string, durationMs *float64) error {
	payload := map[string]any{
		"handle": p.Handle, "span_id": spanID, "trace_id": traceID, "name": name, "entity_type": entityType,
	}
	if output != nil {
		payload["output"] = output
	}
	if parentSpanID != nil {
		payload["parent_span_id"] = *parentSpanID
	}
	if durationMs != nil {
		payload["duration_ms"] = *durationMs
	}
	_, err := p.client.Invoke("persistence.span.log", payload)
	return err
}

func (p *PersistenceStore) ListSpans(traceID string) ([]map[string]any, error) {
	res, err := p.client.Invoke("persistence.span.list", map[string]any{"handle": p.Handle, "trace_id": traceID})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["spans"]), nil
}

func (p *PersistenceStore) SaveSessionMessage(sessionID string, role string, content *string, toolCalls any, toolCallID *string, name *string, createdAt *float64) error {
	payload := map[string]any{"handle": p.Handle, "session_id": sessionID, "role": role}
	if content != nil {
		payload["content"] = *content
	}
	if toolCalls != nil {
		payload["tool_calls"] = toolCalls
	}
	if toolCallID != nil {
		payload["tool_call_id"] = *toolCallID
	}
	if name != nil {
		payload["name"] = *name
	}
	if createdAt != nil {
		payload["created_at"] = *createdAt
	}
	_, err := p.client.Invoke("persistence.session.save_message", payload)
	return err
}

func (p *PersistenceStore) GetSessionMessages(sessionID string) ([]map[string]any, error) {
	res, err := p.client.Invoke("persistence.session.get_messages", map[string]any{"handle": p.Handle, "session_id": sessionID})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["messages"]), nil
}

func (p *PersistenceStore) SaveStep(workflowID string, stepName string, snapshotID string, stepKey string, status string, input any, output any, errMsg *string, durationMs float64) (string, error) {
	payload := map[string]any{
		"handle":      p.Handle,
		"workflow_id": workflowID,
		"step_name":   stepName,
		"duration_ms": durationMs,
	}
	if status != "" {
		payload["status"] = status
	}
	if snapshotID != "" {
		payload["snapshot_id"] = snapshotID
	}
	if stepKey != "" {
		payload["step_key"] = stepKey
	}
	if input != nil {
		payload["input"] = input
	}
	if output != nil {
		payload["output"] = output
	}
	if errMsg != nil {
		payload["error"] = *errMsg
	}
	res, err := p.client.Invoke("persistence.step.save", payload)
	if err != nil {
		return "", err
	}
	return asString(res["snapshot_id"]), nil
}

func (p *PersistenceStore) GetStep(snapshotID string) (map[string]any, bool, error) {
	res, err := p.client.Invoke("persistence.step.get", map[string]any{"handle": p.Handle, "snapshot_id": snapshotID})
	if err != nil {
		return nil, false, err
	}
	step, _ := res["step"].(map[string]any)
	return step, step != nil, nil
}

func (p *PersistenceStore) GetWorkflowSteps(workflowID string) ([]map[string]any, error) {
	res, err := p.client.Invoke("persistence.workflow.steps", map[string]any{"handle": p.Handle, "workflow_id": workflowID})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["steps"]), nil
}

func (p *PersistenceStore) ListWorkflows(limit *uint64) ([]map[string]any, error) {
	res, err := p.client.Invoke("persistence.workflow.list", persistenceWorkflowListRequest(p.Handle, limit))
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["workflows"]), nil
}

func persistenceWorkflowListRequest(handle string, limit *uint64) map[string]any {
	payload := map[string]any{"handle": handle}
	if limit != nil {
		payload["limit"] = *limit
	}
	return payload
}

func (p *PersistenceStore) SaveIntent(intent SideEffectIntent) (uint64, error) {
	res, err := p.client.Invoke("persistence.intent.save", map[string]any{"handle": p.Handle, "intent": intent})
	if err != nil {
		return 0, err
	}
	return toUint64(res["sequence"]), nil
}

func (p *PersistenceStore) ClaimIrreversibleIntent(intent SideEffectIntent) (IrreversibleIntentClaim, error) {
	res, err := p.client.Invoke("persistence.intent.claim_irreversible", map[string]any{"handle": p.Handle, "intent": intent})
	if err != nil {
		return IrreversibleIntentClaim{}, err
	}
	claimed, _ := res["claimed"].(bool)
	var completed *string
	if s, ok := res["completed_result_json"].(string); ok {
		completed = &s
	}
	return IrreversibleIntentClaim{Claimed: claimed, CompletedResultJSON: completed}, nil
}

func (p *PersistenceStore) GetIntent(intentID string) (map[string]any, bool, error) {
	res, err := p.client.Invoke("persistence.intent.get", map[string]any{"handle": p.Handle, "intent_id": intentID})
	if err != nil {
		return nil, false, err
	}
	m, _ := res["intent"].(map[string]any)
	return m, m != nil, nil
}

func (p *PersistenceStore) GetIntentByIdempotencyKey(key string) (map[string]any, bool, error) {
	res, err := p.client.Invoke("persistence.intent.get_by_key", map[string]any{"handle": p.Handle, "idempotency_key": key})
	if err != nil {
		return nil, false, err
	}
	m, _ := res["intent"].(map[string]any)
	return m, m != nil, nil
}

func (p *PersistenceStore) UpdateIntentStatus(intentID string, status SideEffectStatus, resultJSON *string, errMsg *string) (uint64, error) {
	payload := map[string]any{"handle": p.Handle, "intent_id": intentID, "status": string(status)}
	if resultJSON != nil {
		payload["result_json"] = *resultJSON
	}
	if errMsg != nil {
		payload["error"] = *errMsg
	}
	res, err := p.client.Invoke("persistence.intent.update", payload)
	if err != nil {
		return 0, err
	}
	return toUint64(res["sequence"]), nil
}

func (p *PersistenceStore) SaveSnapshot(snapshotID string, payload any, updatedAt *float64) error {
	req := map[string]any{"handle": p.Handle, "snapshot_id": snapshotID, "payload": payload}
	if updatedAt != nil {
		req["updated_at"] = *updatedAt
	}
	_, err := p.client.Invoke("persistence.snapshot.save", req)
	return err
}

func (p *PersistenceStore) GetSnapshot(snapshotID string) (*Snapshot, error) {
	res, err := p.client.Invoke("persistence.snapshot.get", map[string]any{"handle": p.Handle, "snapshot_id": snapshotID})
	if err != nil {
		return nil, err
	}
	payload, _ := res["payload"].(map[string]any)
	if payload == nil || res["revision"] == nil {
		return nil, nil
	}
	return &Snapshot{Payload: payload, Revision: toInt64(res["revision"])}, nil
}

func (p *PersistenceStore) SaveSnapshotClaimed(snapshotID string, expectedRevision int64, claimToken string, payload any, updatedAt *float64) (SnapshotSaveResult, error) {
	req := map[string]any{
		"handle":            p.Handle,
		"snapshot_id":       snapshotID,
		"expected_revision": expectedRevision,
		"claim_token":       claimToken,
		"payload":           payload,
	}
	if updatedAt != nil {
		req["updated_at"] = *updatedAt
	}
	res, err := p.client.Invoke("persistence.snapshot.save_claimed", req)
	if err != nil {
		return SnapshotSaveResult{}, err
	}
	saved, _ := res["saved"].(bool)
	var rev *int64
	if res["revision"] != nil {
		v := toInt64(res["revision"])
		rev = &v
	}
	return SnapshotSaveResult{Saved: saved, Revision: rev}, nil
}

func (p *PersistenceStore) ClaimResume(snapshotID string, expectedRevision int64, claimToken string) (bool, error) {
	res, err := p.client.Invoke("persistence.snapshot.claim_resume", map[string]any{
		"handle": p.Handle, "snapshot_id": snapshotID, "expected_revision": expectedRevision, "claim_token": claimToken,
	})
	if err != nil {
		return false, err
	}
	c, _ := res["claimed"].(bool)
	return c, nil
}

func (p *PersistenceStore) FinishResume(snapshotID string, claimToken string, status string) (bool, error) {
	res, err := p.client.Invoke("persistence.snapshot.finish_resume", map[string]any{
		"handle": p.Handle, "snapshot_id": snapshotID, "claim_token": claimToken, "status": status,
	})
	if err != nil {
		return false, err
	}
	f, _ := res["finished"].(bool)
	return f, nil
}

func (p *PersistenceStore) GetResumeClaim(snapshotID string) (map[string]any, bool, error) {
	res, err := p.client.Invoke("persistence.snapshot.get_resume_claim", map[string]any{
		"handle": p.Handle, "snapshot_id": snapshotID,
	})
	if err != nil {
		return nil, false, err
	}
	c, _ := res["claim"].(map[string]any)
	return c, c != nil, nil
}

func (p *PersistenceStore) ReconcileResume(snapshotID string, resolution string, processStopped bool, safeToRetry bool) (bool, error) {
	res, err := p.client.Invoke("persistence.snapshot.reconcile_resume", map[string]any{
		"handle":          p.Handle,
		"snapshot_id":     snapshotID,
		"resolution":      resolution,
		"process_stopped": processStopped,
		"safe_to_retry":   safeToRetry,
	})
	if err != nil {
		return false, err
	}
	r, _ := res["reconciled"].(bool)
	return r, nil
}

func (p *PersistenceStore) Flush() error {
	_, err := p.client.Invoke("persistence.flush", map[string]any{"handle": p.Handle})
	return err
}

func (p *PersistenceStore) Close() error {
	if p.closed {
		return nil
	}
	_, err := p.client.Invoke("handle.close", map[string]any{"handle": p.Handle})
	if err != nil {
		return err
	}
	p.closed = true
	return err
}

// RunnerCheckpointStore inspects and reconciles durable Rust runner checkpoints.
type RunnerCheckpointStore struct {
	client *IshClient
	Handle string
	closed bool
}

func NewRunnerCheckpointStore(client *IshClient, databasePath string) (*RunnerCheckpointStore, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{}
	if databasePath != "" {
		payload["path"] = databasePath
	}
	res, err := client.Invoke("persistence.create", payload)
	if err != nil {
		return nil, err
	}
	return &RunnerCheckpointStore{client: client, Handle: asString(res["handle"])}, nil
}

func (s *RunnerCheckpointStore) Get(runID string) (map[string]any, bool, error) {
	res, err := s.client.Invoke("runner.checkpoint.get", map[string]any{"handle": s.Handle, "run_id": runID})
	if err != nil {
		return nil, false, err
	}
	cp, _ := res["checkpoint"].(map[string]any)
	return cp, cp != nil, nil
}

func (s *RunnerCheckpointStore) Reconcile(runID string, expectedRevision uint64, sequence uint64, state map[string]any) (map[string]any, error) {
	res, err := s.client.Invoke("runner.checkpoint.reconcile", map[string]any{
		"handle":            s.Handle,
		"run_id":            runID,
		"expected_revision": expectedRevision,
		"sequence":          sequence,
		"state":             state,
	})
	if err != nil {
		return nil, err
	}
	cp, _ := res["checkpoint"].(map[string]any)
	return cp, nil
}

func (s *RunnerCheckpointStore) Flush() error {
	_, err := s.client.Invoke("persistence.flush", map[string]any{"handle": s.Handle})
	return err
}

func (s *RunnerCheckpointStore) Close() error {
	if s.closed {
		return nil
	}
	s.closed = true
	_, err := s.client.Invoke("handle.close", map[string]any{"handle": s.Handle})
	return err
}

// HostDurableStepOptions contains values forwarded to Rust's callback-step ABI.
type HostDurableStepOptions struct {
	StepKey           string
	RequiresApproval  bool
	Retries           int
	BackoffSeconds    float64
	BackoffFactor     float64
	BackoffSecondsSet bool
	BackoffFactorSet  bool
}

// DurableWorkflow wraps Rust durable step and graph operations.
type DurableWorkflow struct {
	client            *IshClient
	workflowID        string
	persistenceHandle string
	ownsPersistence   bool
	store             *PersistenceStore
	closed            atomic.Bool
	graphEntry        string
	graphMaxSteps     *int
	graphNodes        []map[string]any
	graphEdges        map[string][]string
	graphParallel     map[string][]string
	graphConditional  map[string]map[string]any
	graphReducers     map[string]string
	graphCompensate   bool
	graphHandlers     map[string]func(map[string]any) (any, error)
}

func NewDurableWorkflow(client *IshClient, workflowID string, databasePath string) (*DurableWorkflow, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{}
	if databasePath != "" {
		payload["path"] = databasePath
	}
	res, err := client.Invoke("persistence.create", payload)
	if err != nil {
		return nil, err
	}
	return &DurableWorkflow{
		client:            client,
		workflowID:        workflowID,
		persistenceHandle: asString(res["handle"]),
		ownsPersistence:   true,
		graphNodes:        []map[string]any{}, graphEdges: map[string][]string{}, graphParallel: map[string][]string{},
		graphConditional: map[string]map[string]any{}, graphReducers: map[string]string{},
		graphHandlers: map[string]func(map[string]any) (any, error){},
	}, nil
}

// NewDurableWorkflowWithStore shares a caller-owned persistence handle. Close
// releases only this workflow wrapper; the caller remains responsible for the store.
func NewDurableWorkflowWithStore(client *IshClient, workflowID string, store *PersistenceStore) (*DurableWorkflow, error) {
	if store == nil {
		return nil, errors.New("store must not be nil")
	}
	if client == nil || client.closed {
		return nil, errors.New("IshClient is closed")
	}
	if store.client != client {
		return nil, errors.New("PersistenceStore belongs to a different IshClient")
	}
	return &DurableWorkflow{client: client, workflowID: workflowID, persistenceHandle: store.Handle,
		store: store, graphNodes: []map[string]any{}, graphEdges: map[string][]string{}, graphParallel: map[string][]string{},
		graphConditional: map[string]map[string]any{}, graphReducers: map[string]string{},
		graphHandlers: map[string]func(map[string]any) (any, error){}}, nil
}

func (w *DurableWorkflow) Handle() string { return w.persistenceHandle }

func (w *DurableWorkflow) RunStep(stepName string, operation string, input any, position *int, stepKey string, basePayload any, requiresApproval *bool, retries *int, backoffSeconds *float64, backoffFactor *float64) (map[string]any, error) {

	payload := map[string]any{
		"handle":      w.persistenceHandle,
		"workflow_id": w.workflowID,
		"step_name":   stepName,
		"operation":   operation,
		"input":       input,
	}
	if position != nil {
		payload["position"] = *position
	}
	if stepKey != "" {
		payload["step_key"] = stepKey
	}
	if basePayload != nil {
		payload["base_payload"] = basePayload
	}
	if requiresApproval != nil {
		payload["requires_approval"] = *requiresApproval
	}
	if retries != nil {
		payload["retries"] = *retries
	}
	if backoffSeconds != nil {
		payload["backoff_seconds"] = *backoffSeconds
	}
	if backoffFactor != nil {
		payload["backoff_factor"] = *backoffFactor
	}
	return w.client.Invoke("workflow.run_step", payload)
}

// RunHostStep asks Rust to run the durable callback-step lifecycle. Go only
// forwards the options, bridges cancellation, and invokes the callback Rust requests.
type hostStepPayload struct {
	Handle           string   `json:"handle"`
	WorkflowID       string   `json:"workflow_id"`
	StepName         string   `json:"step_name"`
	Input            any      `json:"input"`
	StepKey          string   `json:"step_key,omitempty"`
	RequiresApproval bool     `json:"requires_approval,omitempty"`
	Retries          int      `json:"retries,omitempty"`
	BackoffSeconds   *float64 `json:"backoff_seconds,omitempty"`
	BackoffFactor    *float64 `json:"backoff_factor,omitempty"`
}

func hostDurableStepRequest(persistenceHandle, workflowID, stepName string, input any, opts HostDurableStepOptions) hostStepPayload {
	request := hostStepPayload{
		Handle:           persistenceHandle,
		WorkflowID:       workflowID,
		StepName:         stepName,
		Input:            input,
		StepKey:          opts.StepKey,
		RequiresApproval: opts.RequiresApproval,
		Retries:          opts.Retries,
	}
	if opts.BackoffSeconds != 0 || opts.BackoffSecondsSet {
		request.BackoffSeconds = &opts.BackoffSeconds
	}
	if opts.BackoffFactor != 0 || opts.BackoffFactorSet {
		request.BackoffFactor = &opts.BackoffFactor
	}
	return request
}

func (w *DurableWorkflow) RunHostStep(ctx context.Context, stepName string, input any, execute func(context.Context, any) (any, error), opts HostDurableStepOptions) (any, error) {
	if execute == nil {
		return nil, errors.New("execute callback is required")
	}
	encoded, err := encodeJSONString(hostDurableStepRequest(w.persistenceHandle, w.workflowID, stepName, input, opts))
	if err != nil {
		return nil, err
	}
	state := &nativeCallbackState{workflowCtx: ctx, workflowStep: func(callbackCtx context.Context, _ string, callbackInput any) (any, error) {
		return execute(callbackCtx, callbackInput)
	}}
	handle := cgo.NewHandle(state)
	defer handle.Delete()
	raw, err := w.client.bridge.runWorkflowCallbackStep(ctx, encoded, handle)
	if err != nil {
		return nil, err
	}
	data, err := parseEnvelope(raw)
	if err != nil {
		if callbackErr := state.getWorkflowError(); callbackErr != nil {
			return nil, callbackErr
		}
		return nil, err
	}
	return data, nil
}

func (w *DurableWorkflow) StepKey(
	stepName string, position int, input any) (string, error) {
	res, err := w.client.Invoke("workflow.step_key", map[string]any{"step_name": stepName, "position": position, "input": input})
	if err != nil {
		return "", err
	}
	return asString(res["step_key"]), nil
}

func (w *DurableWorkflow) DecideStep(status *string, storedInput any, storedOutput any, input any, requiresApproval bool) (map[string]any, error) {
	payload := map[string]any{"input": input, "requires_approval": requiresApproval}
	if status != nil {
		payload["status"] = *status
	}
	if storedInput != nil {
		payload["stored_input"] = storedInput
	}
	if storedOutput != nil {
		payload["stored_output"] = storedOutput
	}
	return w.client.Invoke("workflow.step_decision", payload)
}

func (w *DurableWorkflow) RetryPolicy(retries int, backoffSeconds float64, backoffFactor float64, failedAttempt *int) (map[string]any, error) {
	payload := map[string]any{
		"retries": retries, "backoff_seconds": backoffSeconds, "backoff_factor": backoffFactor,
	}
	if failedAttempt != nil {
		payload["failed_attempt"] = *failedAttempt
	}
	return w.client.Invoke("workflow.retry_policy", payload)
}

func (w *DurableWorkflow) Approve(snapshotID string) error {
	_, err := w.client.Invoke("workflow.approve", map[string]any{"handle": w.persistenceHandle, "snapshot_id": snapshotID})
	return err
}

func (w *DurableWorkflow) Reject(snapshotID string, feedback string) error {
	payload := map[string]any{"handle": w.persistenceHandle, "snapshot_id": snapshotID}
	if feedback != "" {
		payload["feedback"] = feedback
	}
	_, err := w.client.Invoke("workflow.reject", payload)
	return err
}

func (w *DurableWorkflow) ReconcileClaim(workflowID string, stepName string, stepKey string, resolution string, output any, processStopped bool, safeToRetry bool) (map[string]any, error) {
	return w.client.Invoke("workflow.reconcile_claim", map[string]any{
		"handle":          w.persistenceHandle,
		"workflow_id":     workflowID,
		"step_name":       stepName,
		"step_key":        stepKey,
		"resolution":      resolution,
		"output":          output,
		"process_stopped": processStopped,
		"safe_to_retry":   safeToRetry,
	})
}

func (w *DurableWorkflow) Steps() ([]map[string]any, error) {
	res, err := w.client.Invoke("persistence.workflow.steps", map[string]any{"handle": w.persistenceHandle, "workflow_id": w.workflowID})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["steps"]), nil
}

func (w *DurableWorkflow) ExecutionClaims() ([]map[string]any, error) {
	res, err := w.client.Invoke("persistence.workflow.steps", map[string]any{"handle": w.persistenceHandle, "workflow_id": w.workflowID})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["execution_claims"]), nil
}

func (w *DurableWorkflow) Close() error {
	if w.closed.Swap(true) {
		return nil
	}
	if w.ownsPersistence {
		_, err := w.client.Invoke("handle.close", map[string]any{"handle": w.persistenceHandle})
		return err
	}
	return nil
}

// TransactionalSideEffectRequest defines a tool call executed through Rust's side-effect state machine.

type TransactionalSideEffectRequest struct {
	IntentID       string
	StepID         string
	IdempotencyKey string
	ToolName       string
	Arguments      any
	CapabilityTier SideEffectCapabilityTier
}

// TransactionalSideEffectSupport executes host callbacks around persistence.side_effect.* operations.
type TransactionalSideEffectSupport struct {
	client            *IshClient
	persistenceHandle string
}

func NewTransactionalSideEffectSupport(client *IshClient, persistenceHandle string) (*TransactionalSideEffectSupport, error) {
	if client == nil || persistenceHandle == "" {
		return nil, errors.New("client and persistenceHandle are required")
	}
	return &TransactionalSideEffectSupport{client: client, persistenceHandle: persistenceHandle}, nil
}

func (s *TransactionalSideEffectSupport) Execute(
	ctx context.Context,
	req TransactionalSideEffectRequest,
	execute func(ctx context.Context, toolName string, arguments any, idempotencyKey string) (any, error),
	statusLookup func(ctx context.Context, idempotencyKey string) (any, error),
) (any, error) {
	if execute == nil {
		return nil, errors.New("execute callback is required")
	}
	if ctx != nil && ctx.Err() != nil {
		return nil, ctx.Err()
	}
	request := map[string]any{
		"handle": s.persistenceHandle, "intent_id": req.IntentID, "step_id": req.StepID,
		"idempotency_key": req.IdempotencyKey, "tool_name": req.ToolName,
		"capability_tier": string(req.CapabilityTier), "arguments": req.Arguments,
	}
	encoded, err := encodeJSONString(request)
	if err != nil {
		return nil, err
	}
	state := &nativeCallbackState{toolCall: func(name string, arguments map[string]any) (string, error) {
		if name == "__ish_status_lookup" {
			if statusLookup == nil {
				return "", errors.New("Status lookup required but not provided")
			}
			value, lookupErr := statusLookup(ctx, req.IdempotencyKey)
			if lookupErr != nil {
				return "", lookupErr
			}
			return encodeJSONValue(value)
		}
		if name != req.ToolName {
			return "", fmt.Errorf("unexpected side-effect callback '%s'", name)
		}
		value, executeErr := execute(ctx, name, arguments, req.IdempotencyKey)
		if executeErr != nil {
			return "", executeErr
		}
		return encodeJSONValue(value)
	}}
	handle := cgo.NewHandle(state)
	defer handle.Delete()
	raw, err := s.client.bridge.runTransactionalSideEffect(encoded, handle)
	if err != nil {
		return nil, err
	}
	data, err := parseEnvelope(raw)
	if err != nil {
		if callbackErr := state.getFailure(); callbackErr != nil {
			return nil, callbackErr
		}
		return nil, err
	}
	return data, nil
}

// SetDiagnosticCapacity changes the Rust-owned bounded diagnostic FIFO.

func (p *PersistenceStore) SetDiagnosticCapacity(capacity int) error {
	_, err := p.client.Invoke("persistence.telemetry", map[string]any{"handle": p.Handle, "action": "configure", "diagnostic_capacity": capacity})
	return err
}
func (p *PersistenceStore) Diagnostics() ([]any, error) {
	result, err := p.client.Invoke("persistence.telemetry", map[string]any{"handle": p.Handle, "action": "diagnostics"})
	if err != nil {
		return nil, err
	}
	values, _ := result["diagnostics"].([]any)
	return values, nil
}
func (p *PersistenceStore) ClearDiagnostics() error {
	_, err := p.client.Invoke("persistence.telemetry", map[string]any{"handle": p.Handle, "action": "clear_diagnostics"})
	return err
}
func (p *PersistenceStore) RecordDiagnostic(operation, errorType, message string, timestamp *float64) error {
	request := map[string]any{"handle": p.Handle, "action": "record_diagnostic", "operation": operation, "error_type": errorType, "message": message}
	if timestamp != nil {
		request["timestamp"] = *timestamp
	}
	_, err := p.client.Invoke("persistence.telemetry", request)
	return err
}
func (p *PersistenceStore) RecordCommitLatency(elapsedMs float64) error {
	_, err := p.client.Invoke("persistence.telemetry", map[string]any{"handle": p.Handle, "action": "record_latency", "elapsed_ms": elapsedMs})
	return err
}
func (p *PersistenceStore) GetCommitLatencyPercentiles() (map[string]any, error) {
	return p.client.Invoke("persistence.telemetry", map[string]any{"handle": p.Handle, "action": "latency_percentiles"})
}
