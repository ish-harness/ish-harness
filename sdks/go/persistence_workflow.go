package ish

import (
	"context"
	"errors"
	"fmt"
	"runtime/cgo"
	"sync"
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
	if p.closed {
		return errors.New("PersistenceStore is closed")
	}
	payload := map[string]any{"handle": p.Handle, "seq": sequence}
	if timeoutMs != nil {
		payload["timeout_ms"] = *timeoutMs
	}
	_, err := p.client.Invoke("persistence.await_durable_ack", payload)
	return err
}

func (p *PersistenceStore) GetRingBufferStats() (RingBufferStats, error) {
	if p.closed {
		return RingBufferStats{}, errors.New("PersistenceStore is closed")
	}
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
	if p.closed {
		return errors.New("PersistenceStore is closed")
	}
	if agentName == "" {
		agentName = "agent"
	}
	payload := map[string]any{
		"handle": p.Handle, "trace_id": traceID, "agent_name": agentName, "input_prompt": inputPrompt,
	}
	if startTime != nil {
		payload["start_time"] = *startTime
	}
	_, err := p.client.Invoke("persistence.trace.start", payload)
	return err
}

func (p *PersistenceStore) FinishTrace(traceID string, status string, endTime *float64) error {
	if p.closed {
		return errors.New("PersistenceStore is closed")
	}
	if status == "" {
		status = "completed"
	}
	payload := map[string]any{"handle": p.Handle, "trace_id": traceID, "status": status}
	if endTime != nil {
		payload["end_time"] = *endTime
	}
	_, err := p.client.Invoke("persistence.trace.finish", payload)
	return err
}

func (p *PersistenceStore) ListTraces(limit *uint64) ([]map[string]any, error) {
	if p.closed {
		return nil, errors.New("PersistenceStore is closed")
	}
	l := uint64(100)
	if limit != nil {
		l = *limit
	}
	res, err := p.client.Invoke("persistence.trace.list", map[string]any{"handle": p.Handle, "limit": l})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["traces"]), nil
}

func (p *PersistenceStore) LogSpan(spanID string, traceID string, name string, entityType string, output any, parentSpanID *string, durationMs *float64) error {
	if p.closed {
		return errors.New("PersistenceStore is closed")
	}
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
	if p.closed {
		return nil, errors.New("PersistenceStore is closed")
	}
	res, err := p.client.Invoke("persistence.span.list", map[string]any{"handle": p.Handle, "trace_id": traceID})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["spans"]), nil
}

func (p *PersistenceStore) SaveSessionMessage(sessionID string, role string, content *string, toolCalls any, toolCallID *string, name *string, createdAt *float64) error {
	if p.closed {
		return errors.New("PersistenceStore is closed")
	}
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
	if p.closed {
		return nil, errors.New("PersistenceStore is closed")
	}
	res, err := p.client.Invoke("persistence.session.get_messages", map[string]any{"handle": p.Handle, "session_id": sessionID})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["messages"]), nil
}

func (p *PersistenceStore) SaveStep(workflowID string, stepName string, snapshotID string, stepKey string, status string, input any, output any, errMsg *string, durationMs float64) (string, error) {
	if p.closed {
		return "", errors.New("PersistenceStore is closed")
	}
	if status == "" {
		status = "completed"
	}
	payload := map[string]any{
		"handle":      p.Handle,
		"workflow_id": workflowID,
		"step_name":   stepName,
		"status":      status,
		"duration_ms": durationMs,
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
	if p.closed {
		return nil, false, errors.New("PersistenceStore is closed")
	}
	res, err := p.client.Invoke("persistence.step.get", map[string]any{"handle": p.Handle, "snapshot_id": snapshotID})
	if err != nil {
		return nil, false, err
	}
	step, _ := res["step"].(map[string]any)
	return step, step != nil, nil
}

func (p *PersistenceStore) GetWorkflowSteps(workflowID string) ([]map[string]any, error) {
	if p.closed {
		return nil, errors.New("PersistenceStore is closed")
	}
	res, err := p.client.Invoke("persistence.workflow.steps", map[string]any{"handle": p.Handle, "workflow_id": workflowID})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["steps"]), nil
}

func (p *PersistenceStore) ListWorkflows(limit *uint64) ([]map[string]any, error) {
	if p.closed {
		return nil, errors.New("PersistenceStore is closed")
	}
	l := uint64(100)
	if limit != nil {
		l = *limit
	}
	res, err := p.client.Invoke("persistence.workflow.list", map[string]any{"handle": p.Handle, "limit": l})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["workflows"]), nil
}

func (p *PersistenceStore) SaveIntent(intent SideEffectIntent) (uint64, error) {
	if p.closed {
		return 0, errors.New("PersistenceStore is closed")
	}
	res, err := p.client.Invoke("persistence.intent.save", map[string]any{"handle": p.Handle, "intent": intent})
	if err != nil {
		return 0, err
	}
	return toUint64(res["sequence"]), nil
}

func (p *PersistenceStore) ClaimIrreversibleIntent(intent SideEffectIntent) (IrreversibleIntentClaim, error) {
	if p.closed {
		return IrreversibleIntentClaim{}, errors.New("PersistenceStore is closed")
	}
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
	if p.closed {
		return nil, false, errors.New("PersistenceStore is closed")
	}
	res, err := p.client.Invoke("persistence.intent.get", map[string]any{"handle": p.Handle, "intent_id": intentID})
	if err != nil {
		return nil, false, err
	}
	m, _ := res["intent"].(map[string]any)
	return m, m != nil, nil
}

func (p *PersistenceStore) GetIntentByIdempotencyKey(key string) (map[string]any, bool, error) {
	if p.closed {
		return nil, false, errors.New("PersistenceStore is closed")
	}
	res, err := p.client.Invoke("persistence.intent.get_by_key", map[string]any{"handle": p.Handle, "idempotency_key": key})
	if err != nil {
		return nil, false, err
	}
	m, _ := res["intent"].(map[string]any)
	return m, m != nil, nil
}

func (p *PersistenceStore) UpdateIntentStatus(intentID string, status SideEffectStatus, resultJSON *string, errMsg *string) (uint64, error) {
	if p.closed {
		return 0, errors.New("PersistenceStore is closed")
	}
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
	if p.closed {
		return errors.New("PersistenceStore is closed")
	}
	req := map[string]any{"handle": p.Handle, "snapshot_id": snapshotID, "payload": payload}
	if updatedAt != nil {
		req["updated_at"] = *updatedAt
	}
	_, err := p.client.Invoke("persistence.snapshot.save", req)
	return err
}

func (p *PersistenceStore) GetSnapshot(snapshotID string) (*Snapshot, error) {
	if p.closed {
		return nil, errors.New("PersistenceStore is closed")
	}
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
	if p.closed {
		return SnapshotSaveResult{}, errors.New("PersistenceStore is closed")
	}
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
	if p.closed {
		return false, errors.New("PersistenceStore is closed")
	}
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
	if p.closed {
		return false, errors.New("PersistenceStore is closed")
	}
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
	if p.closed {
		return nil, false, errors.New("PersistenceStore is closed")
	}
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
	if p.closed {
		return false, errors.New("PersistenceStore is closed")
	}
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
	if p.closed {
		return errors.New("PersistenceStore is closed")
	}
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
	if databasePath == "" {
		return nil, errors.New("databasePath must not be empty")
	}
	res, err := client.Invoke("persistence.create", map[string]any{"path": databasePath, "mode": "DiskSync"})
	if err != nil {
		return nil, err
	}
	return &RunnerCheckpointStore{client: client, Handle: asString(res["handle"])}, nil
}

func (s *RunnerCheckpointStore) Get(runID string) (map[string]any, bool, error) {
	if s.closed {
		return nil, false, errors.New("RunnerCheckpointStore is closed")
	}
	res, err := s.client.Invoke("runner.checkpoint.get", map[string]any{"handle": s.Handle, "run_id": runID})
	if err != nil {
		return nil, false, err
	}
	cp, _ := res["checkpoint"].(map[string]any)
	return cp, cp != nil, nil
}

func (s *RunnerCheckpointStore) Reconcile(runID string, expectedRevision uint64, sequence uint64, state map[string]any) (map[string]any, error) {
	if s.closed {
		return nil, errors.New("RunnerCheckpointStore is closed")
	}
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
	if s.closed {
		return errors.New("RunnerCheckpointStore is closed")
	}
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

// HostDurableStepOptions configures host callback steps inside DurableWorkflow.
type HostDurableStepOptions struct {
	Position         *int
	StepKey          string
	RequiresApproval bool
	Retries          int
	BackoffSeconds   float64
	BackoffFactor    float64
	// Set these flags when explicitly requesting a zero backoff value. When
	// unset, zero-valued fields are omitted and Rust applies its shared defaults.
	BackoffSecondsSet bool
	BackoffFactorSet  bool
}

// WorkflowStepApprovalRequiredError indicates a workflow paused for human approval.
type WorkflowStepApprovalRequiredError struct {
	StepName   string
	SnapshotID string
}

func (e *WorkflowStepApprovalRequiredError) Error() string {
	return fmt.Sprintf("Workflow step '%s' requires approval (snapshot %s).", e.StepName, e.SnapshotID)
}

// DurableWorkflow orchestrates durable steps through Rust SQLite WAL snapshots.
type DurableWorkflow struct {
	client            *IshClient
	workflowID        string
	persistenceHandle string
	positionsMu       sync.Mutex
	positionsHandle   string
	ownsPersistence   bool
	store             *PersistenceStore
	closed            atomic.Bool
	graphEntry        string
	graphMaxSteps     int
	graphNodes        []map[string]any
	graphEdges        map[string][]string
	graphParallel     map[string][]string
	graphConditional  map[string]map[string]any
	graphReducers     map[string]string
	graphCompensate   bool
	graphHandlers     map[string]func(map[string]any) (any, error)
	specErr           error
}

func NewDurableWorkflow(client *IshClient, workflowID string, databasePaths ...string) (*DurableWorkflow, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	if workflowID == "" {
		return nil, errors.New("workflowID must not be empty")
	}
	payload := map[string]any{}
	databasePath := ""
	if len(databasePaths) > 0 {
		databasePath = databasePaths[0]
	}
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
		graphNodes:        []map[string]any{},
		graphEdges:        map[string][]string{}, graphParallel: map[string][]string{},
		graphConditional: map[string]map[string]any{}, graphReducers: map[string]string{},
		graphHandlers: map[string]func(map[string]any) (any, error){},
	}, nil
}

// NewDurableWorkflowWithStore shares a caller-owned persistence handle. Close
// releases only this workflow wrapper; the caller remains responsible for the store.
func NewDurableWorkflowWithStore(client *IshClient, workflowID string, store *PersistenceStore) (*DurableWorkflow, error) {
	if store == nil || store.closed {
		return nil, errors.New("PersistenceStore is closed")
	}
	if client == nil || client.closed {
		return nil, errors.New("IshClient is closed")
	}
	if store.client != client {
		return nil, errors.New("PersistenceStore belongs to a different IshClient")
	}
	if workflowID == "" {
		return nil, errors.New("workflowID must not be empty")
	}
	return &DurableWorkflow{client: client, workflowID: workflowID, persistenceHandle: store.Handle,
		store: store, graphNodes: []map[string]any{},
		graphEdges: map[string][]string{}, graphParallel: map[string][]string{},
		graphConditional: map[string]map[string]any{}, graphReducers: map[string]string{},
		graphHandlers: map[string]func(map[string]any) (any, error){}}, nil
}

func (w *DurableWorkflow) Handle() string { return w.persistenceHandle }

func (w *DurableWorkflow) RunStep(stepName string, operation string, input any, position *int, stepKey string, basePayload any, requiresApproval *bool, retries *int, backoffSeconds *float64, backoffFactor *float64) (map[string]any, error) {
	if w.closed.Load() {
		return nil, errors.New("DurableWorkflow is closed")
	}
	if position == nil && stepKey == "" {
		pos, err := w.nextStepPosition(stepName)
		if err != nil {
			return nil, err
		}
		position = &pos
	}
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

func (w *DurableWorkflow) RunHostStep(ctx context.Context, stepName string, input any, execute func(ctx context.Context, input any) (any, error), opts HostDurableStepOptions) (any, error) {
	if w.closed.Load() {
		return nil, errors.New("DurableWorkflow is closed")
	}
	if stepName == "" || execute == nil {
		return nil, errors.New("stepName and execute are required")
	}
	if ctx != nil && ctx.Err() != nil {
		return nil, ctx.Err()
	}
	stepKey := opts.StepKey
	if stepKey == "" {
		pos := 0
		var err error
		if opts.Position != nil {
			pos = *opts.Position
		} else {
			pos, err = w.nextStepPosition(stepName)
			if err != nil {
				return nil, err
			}
		}
		stepKey, err = w.StepKey(stepName, pos, input)
		if err != nil {
			return nil, err
		}
	}
	request := map[string]any{
		"handle": w.persistenceHandle, "workflow_id": w.workflowID,
		"step_name": stepName, "step_key": stepKey, "input": input,
		"requires_approval": opts.RequiresApproval, "retries": opts.Retries,
	}
	if opts.BackoffSeconds != 0 || opts.BackoffSecondsSet {
		request["backoff_seconds"] = opts.BackoffSeconds
	}
	if opts.BackoffFactor != 0 || opts.BackoffFactorSet {
		request["backoff_factor"] = opts.BackoffFactor
	}
	encoded, err := encodeJSONString(request)
	if err != nil {
		return nil, err
	}
	state := &nativeCallbackState{workflowCtx: ctx, workflowStep: func(callbackCtx context.Context, name string, callbackInput any) (any, error) {
		return execute(callbackCtx, callbackInput)
	}}
	handle := cgo.NewHandle(state)
	defer handle.Delete()
	raw, err := w.client.bridge.runWorkflowCallbackStep(ctx, encoded, handle)
	if err != nil {
		return nil, err
	}
	data, err := parseEnvelope(raw)
	if ctx != nil && ctx.Err() != nil {
		return nil, ctx.Err()
	}
	if err != nil {
		if callbackErr := state.getWorkflowError(); callbackErr != nil {
			return nil, callbackErr
		}
		return nil, err
	}
	result, ok := data.(map[string]any)
	if !ok {
		return nil, fmt.Errorf("workflow callback-step runner returned non-object data (%T)", data)
	}
	if asString(result["status"]) == "pending_approval" {
		return nil, &WorkflowStepApprovalRequiredError{StepName: stepName, SnapshotID: asString(result["snapshot_id"])}
	}
	return result["output"], nil
}

func (w *DurableWorkflow) StepKey(stepName string, position int, input any) (string, error) {
	if w.closed.Load() {
		return "", errors.New("DurableWorkflow is closed")
	}
	res, err := w.client.Invoke("workflow.step_key", map[string]any{"step_name": stepName, "position": position, "input": input})
	if err != nil {
		return "", err
	}
	return asString(res["step_key"]), nil
}

func (w *DurableWorkflow) DecideStep(status *string, storedInput any, storedOutput any, input any, requiresApproval bool) (map[string]any, error) {
	if w.closed.Load() {
		return nil, errors.New("DurableWorkflow is closed")
	}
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
	if w.closed.Load() {
		return nil, errors.New("DurableWorkflow is closed")
	}
	payload := map[string]any{
		"retries": retries, "backoff_seconds": backoffSeconds, "backoff_factor": backoffFactor,
	}
	if failedAttempt != nil {
		payload["failed_attempt"] = *failedAttempt
	}
	return w.client.Invoke("workflow.retry_policy", payload)
}

func (w *DurableWorkflow) Approve(snapshotID string) error {
	if w.closed.Load() {
		return errors.New("DurableWorkflow is closed")
	}
	_, err := w.client.Invoke("workflow.approve", map[string]any{"handle": w.persistenceHandle, "snapshot_id": snapshotID})
	return err
}

func (w *DurableWorkflow) Reject(snapshotID string, feedback string) error {
	if w.closed.Load() {
		return errors.New("DurableWorkflow is closed")
	}
	payload := map[string]any{"handle": w.persistenceHandle, "snapshot_id": snapshotID}
	if feedback != "" {
		payload["feedback"] = feedback
	}
	_, err := w.client.Invoke("workflow.reject", payload)
	return err
}

func (w *DurableWorkflow) ReconcileClaim(workflowID string, stepName string, stepKey string, resolution string, output any, processStopped bool, safeToRetry bool) (map[string]any, error) {
	if w.closed.Load() {
		return nil, errors.New("DurableWorkflow is closed")
	}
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
	if w.closed.Load() {
		return nil, errors.New("DurableWorkflow is closed")
	}
	res, err := w.client.Invoke("persistence.workflow.steps", map[string]any{"handle": w.persistenceHandle, "workflow_id": w.workflowID})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["steps"]), nil
}

func (w *DurableWorkflow) ExecutionClaims() ([]map[string]any, error) {
	if w.closed.Load() {
		return nil, errors.New("DurableWorkflow is closed")
	}
	res, err := w.client.Invoke("persistence.workflow.steps", map[string]any{"handle": w.persistenceHandle, "workflow_id": w.workflowID})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["execution_claims"]), nil
}

func (w *DurableWorkflow) nextStepPosition(stepName string) (int, error) {
	w.positionsMu.Lock()
	defer w.positionsMu.Unlock()
	if w.closed.Load() {
		return 0, errors.New("DurableWorkflow is closed")
	}
	if w.positionsHandle == "" {
		created, err := w.client.Invoke("workflow.positions.create", nil)
		if err != nil {
			return 0, err
		}
		w.positionsHandle = asString(created["handle"])
	}
	result, err := w.client.Invoke("workflow.positions.next", map[string]any{
		"handle": w.positionsHandle, "step_name": stepName,
	})
	if err != nil {
		return 0, err
	}
	return int(toInt64(result["position"])), nil
}

func (w *DurableWorkflow) Close() error {
	w.positionsMu.Lock()
	if w.closed.Swap(true) {
		w.positionsMu.Unlock()
		return nil
	}
	positionsHandle := w.positionsHandle
	w.positionsMu.Unlock()
	var positionsErr, persistenceErr error
	if positionsHandle != "" {
		_, positionsErr = w.client.Invoke("handle.close", map[string]any{"handle": positionsHandle})
	}
	if w.ownsPersistence {
		_, persistenceErr = w.client.Invoke("handle.close", map[string]any{"handle": w.persistenceHandle})
	}
	if persistenceErr != nil {
		return persistenceErr
	}
	return positionsErr
}

// ApprovalRequiredError describes a human-approval pause during agent/workflow resumption.
type ApprovalRequiredError struct {
	Reason              string
	Action              map[string]any
	SnapshotID          string
	History             []map[string]any
	SourceData          map[string]any
	InheritedSourceData map[string]any
}

func (e *ApprovalRequiredError) Error() string {
	return fmt.Sprintf("Approval required: %s", e.Reason)
}

// ApprovalEnvironmentDriftError indicates workspace files drifted since snapshot creation.
type ApprovalEnvironmentDriftError struct {
	Drift map[string]any
}

func (e *ApprovalEnvironmentDriftError) Error() string {
	return fmt.Sprintf("Environmental drift: %d files modified.", len(e.Drift))
}

// ApprovalResumeSession tracks a claimed approval-resume attempt in Rust persistence.
type ApprovalResumeSession struct {
	Snapshot   map[string]any
	Plan       map[string]any
	Revision   int64
	ClaimToken string
}

// ApprovalResumeContext is passed to continuation callbacks on resume.
type ApprovalResumeContext struct {
	Snapshot           map[string]any
	Plan               map[string]any
	History            []any
	EnvironmentDrift   map[string]any
	EnvironmentWarning string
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

// ApprovalResumeSupport orchestrates approval.resume.* persistence checkpoints around host continuations.
type ApprovalResumeSupport struct {
	client            *IshClient
	persistenceHandle string
	sideEffects       *TransactionalSideEffectSupport
}

func NewApprovalResumeSupport(client *IshClient, persistenceHandle string) (*ApprovalResumeSupport, error) {
	se, err := NewTransactionalSideEffectSupport(client, persistenceHandle)
	if err != nil {
		return nil, err
	}
	return &ApprovalResumeSupport{client: client, persistenceHandle: persistenceHandle, sideEffects: se}, nil
}

func (a *ApprovalResumeSupport) Begin(snapshotID string, expectedRevision *int64, approved bool, feedback string) (*ApprovalResumeSession, error) {
	if snapshotID == "" {
		return nil, errors.New("snapshotID must not be empty")
	}
	payload := map[string]any{"handle": a.persistenceHandle, "snapshot_id": snapshotID, "approved": approved}
	if expectedRevision != nil {
		payload["expected_revision"] = *expectedRevision
	}
	if feedback != "" {
		payload["feedback"] = feedback
	}
	res, err := a.client.Invoke("approval.resume.begin", payload)
	if err != nil {
		return nil, err
	}
	snap, _ := res["snapshot"].(map[string]any)
	plan, _ := res["plan"].(map[string]any)
	return &ApprovalResumeSession{
		Snapshot:   snap,
		Plan:       plan,
		Revision:   toInt64(res["revision"]),
		ClaimToken: asString(res["claim_token"]),
	}, nil
}

func (a *ApprovalResumeSupport) SaveProgress(session *ApprovalResumeSession, history any) error {
	if session == nil {
		return errors.New("session must not be nil")
	}
	approved := true
	if v, ok := session.Plan["approved"].(bool); ok {
		approved = v
	}
	res, err := a.client.Invoke("approval.resume.save_progress", map[string]any{
		"handle":            a.persistenceHandle,
		"snapshot_id":       asString(session.Plan["snapshot_id"]),
		"expected_revision": session.Revision,
		"claim_token":       session.ClaimToken,
		"approved":          approved,
		"history":           history,
	})
	if err != nil {
		return err
	}
	if ok, _ := res["saved"].(bool); !ok {
		return errors.New("approval snapshot changed or resume claim was lost")
	}
	session.Revision = toInt64(res["revision"])
	snapshot, ok := res["snapshot"].(map[string]any)
	if !ok {
		return errors.New("Rust approval progress response omitted the saved snapshot")
	}
	session.Snapshot = snapshot
	return nil
}

func (a *ApprovalResumeSupport) Finish(session *ApprovalResumeSession, status string) error {
	if session == nil {
		return errors.New("session must not be nil")
	}
	if status == "" {
		status = "completed"
	}
	if status != "completed" && status != "uncertain" {
		return errors.New("status must be completed or uncertain")
	}
	res, err := a.client.Invoke("approval.resume.finish", map[string]any{
		"handle":      a.persistenceHandle,
		"snapshot_id": asString(session.Plan["snapshot_id"]),
		"claim_token": session.ClaimToken,
		"status":      status,
	})
	if err != nil {
		return err
	}
	if fin, _ := res["finished"].(bool); !fin {
		return errors.New("approval resume claim is no longer owned by this invocation")
	}
	return nil
}

func (a *ApprovalResumeSupport) settleResume(session *ApprovalResumeSession, outcome string, fields map[string]any) error {
	if session == nil {
		return errors.New("session must not be nil")
	}
	request := map[string]any{
		"handle":      a.persistenceHandle,
		"snapshot_id": asString(session.Plan["snapshot_id"]),
		"claim_token": session.ClaimToken,
		"outcome":     outcome,
	}
	for key, value := range fields {
		request[key] = value
	}
	_, err := a.client.Invoke("approval.resume.settle", request)
	return err
}

func (a *ApprovalResumeSupport) Resume(
	ctx context.Context,
	snapshotID string,
	continueRun func(ctx context.Context, rc ApprovalResumeContext) (any, error),
	executeAction func(action map[string]any) (string, error),
	expectedRevision *int64,
	approved bool,
	feedback string,
	verifyEnvironment bool,
	onDrift string,
	baseDir string,
) (any, error) {
	if continueRun == nil {
		return nil, errors.New("continueRun must not be nil")
	}
	inspectPayload := map[string]any{
		"handle": a.persistenceHandle, "snapshot_id": snapshotID,
		"verify_environment": verifyEnvironment,
	}
	if onDrift != "" {
		inspectPayload["on_drift"] = onDrift
	}
	if baseDir != "" {
		inspectPayload["base_dir"] = baseDir
	}
	insp, err := a.client.Invoke("approval.resume.inspect", inspectPayload)
	if err != nil {
		return nil, err
	}
	drift, _ := insp["drift"].(map[string]any)
	if blocked, _ := insp["blocked"].(bool); blocked {
		return nil, &ApprovalEnvironmentDriftError{Drift: drift}
	}
	rev := toInt64(insp["revision"])
	if expectedRevision != nil {
		rev = *expectedRevision
	}
	session, err := a.Begin(snapshotID, &rev, approved, feedback)
	if err != nil {
		return nil, err
	}
	history, _ := session.Plan["history"].([]any)
	if history == nil {
		history = []any{}
	}
	warning := asString(insp["warning"])
	actionResults := make([]any, 0)
	if actions, ok := session.Plan["actions"].([]any); ok {
		for _, rawAct := range actions {
			act, _ := rawAct.(map[string]any)
			name := asString(act["name"])
			id := asString(act["id"])
			if executeAction != nil {
				out, actErr := a.sideEffects.Execute(ctx, TransactionalSideEffectRequest{
					IntentID:       asString(act["intent_id"]),
					StepID:         id,
					IdempotencyKey: asString(act["idempotency_key"]),
					ToolName:       name,
					Arguments:      act["arguments"],
					CapabilityTier: SideEffectTierNeither,
				}, func(_ context.Context, _ string, _ any, _ string) (any, error) {
					return executeAction(act)
				}, nil)
				if actErr != nil {
					_ = a.settleResume(session, "failed", nil)
					return nil, actErr
				}
				actionResults = append(actionResults, map[string]any{"id": id, "content": fmt.Sprint(out)})
			}
		}
	}
	historyArgs := map[string]any{"history": history, "actions": session.Plan["actions"], "action_results": actionResults}
	if warning != "" {
		historyArgs["warning"] = warning
	}
	formatted, err := a.client.Invoke("approval.resume.history", historyArgs)
	if err != nil {
		_ = a.settleResume(session, "failed", nil)
		return nil, err
	}
	history, _ = formatted["history"].([]any)
	if history == nil {
		history = []any{}
	}
	if err := a.SaveProgress(session, history); err != nil {
		_ = a.settleResume(session, "failed", nil)
		return nil, err
	}
	result, err := continueRun(ctx, ApprovalResumeContext{
		Snapshot:           session.Snapshot,
		Plan:               session.Plan,
		History:            history,
		EnvironmentDrift:   drift,
		EnvironmentWarning: warning,
	})
	if err != nil {
		var appErr *ApprovalRequiredError
		if errors.As(err, &appErr) {
			traceID := asString(session.Plan["trace_id"])
			if traceID == "" {
				traceID = "tr_default"
			}
			histAny := any(history)
			if appErr.History != nil {
				histAny = appErr.History
			}
			if perr := a.settleResume(session, "approval_required", map[string]any{
				"previous_snapshot_id":  snapshotID,
				"next_snapshot_id":      appErr.SnapshotID,
				"trace_id":              traceID,
				"history":               histAny,
				"action":                appErr.Action,
				"source_data":           appErr.SourceData,
				"inherited_source_data": appErr.InheritedSourceData,
			}); perr != nil {
				return nil, perr
			}
			return nil, err
		}
		_ = a.settleResume(session, "failed", nil)
		return nil, err
	}
	if err := a.settleResume(session, "completed", nil); err != nil {
		return nil, err
	}
	return result, nil
}

// SetDiagnosticCapacity changes the Rust-owned bounded diagnostic FIFO.
func (p *PersistenceStore) SetDiagnosticCapacity(capacity int) error {
	if p.closed {
		return errors.New("PersistenceStore is closed")
	}
	_, err := p.client.Invoke("persistence.telemetry", map[string]any{"handle": p.Handle, "action": "configure", "diagnostic_capacity": capacity})
	return err
}
func (p *PersistenceStore) Diagnostics() ([]any, error) {
	if p.closed {
		return nil, errors.New("PersistenceStore is closed")
	}
	result, err := p.client.Invoke("persistence.telemetry", map[string]any{"handle": p.Handle, "action": "diagnostics"})
	if err != nil {
		return nil, err
	}
	values, _ := result["diagnostics"].([]any)
	return values, nil
}
func (p *PersistenceStore) ClearDiagnostics() error {
	if p.closed {
		return errors.New("PersistenceStore is closed")
	}
	_, err := p.client.Invoke("persistence.telemetry", map[string]any{"handle": p.Handle, "action": "clear_diagnostics"})
	return err
}
func (p *PersistenceStore) RecordDiagnostic(operation, errorType, message string, timestamp *float64) error {
	if p.closed {
		return errors.New("PersistenceStore is closed")
	}
	request := map[string]any{"handle": p.Handle, "action": "record_diagnostic", "operation": operation, "error_type": errorType, "message": message}
	if timestamp != nil {
		request["timestamp"] = *timestamp
	}
	_, err := p.client.Invoke("persistence.telemetry", request)
	return err
}
func (p *PersistenceStore) RecordCommitLatency(elapsedMs float64) error {
	if p.closed {
		return errors.New("PersistenceStore is closed")
	}
	_, err := p.client.Invoke("persistence.telemetry", map[string]any{"handle": p.Handle, "action": "record_latency", "elapsed_ms": elapsedMs})
	return err
}
func (p *PersistenceStore) GetCommitLatencyPercentiles() (map[string]any, error) {
	if p.closed {
		return nil, errors.New("PersistenceStore is closed")
	}
	return p.client.Invoke("persistence.telemetry", map[string]any{"handle": p.Handle, "action": "latency_percentiles"})
}
