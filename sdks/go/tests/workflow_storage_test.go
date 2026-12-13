package tests

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Ports of the behaviour assertions in sdks/go/{storage_connector,workflow_control_flow,workflow_adapter}_test.go
// onto the generated API. Routing, replay, filtering and validation are Rust's; these tests prove the generated
// glue hands Rust the right inputs and hands the host the right outputs.

type memConnector struct {
	mu   sync.Mutex
	rows map[string]map[string]any
	// scans counts Scan calls so a test can prove Rust, not the host, applied the query.
	scans atomic.Int32
}

func newMemConnector() *memConnector { return &memConnector{rows: map[string]map[string]any{}} }

func (s *memConnector) k(collection, key string) string { return collection + "/" + key }

func (s *memConnector) Get(collection, key string) (map[string]any, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	v, ok := s.rows[s.k(collection, key)]
	return v, ok, nil
}

func (s *memConnector) Put(collection, key string, record map[string]any) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.rows[s.k(collection, key)] = record
	return nil
}

func (s *memConnector) PutIf(collection, key string, record map[string]any, revision *uint64) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	old, ok := s.rows[s.k(collection, key)]
	if revision == nil {
		if ok {
			return false, nil
		}
	} else {
		if !ok {
			return false, nil
		}
		// Records reach a typed connector with exact numbers: the revision is a json.Number.
		current, ok := old["revision"].(json.Number)
		if !ok || current.String() != strconv.FormatUint(*revision, 10) {
			return false, nil
		}
	}
	s.rows[s.k(collection, key)] = record
	return true, nil
}

func (s *memConnector) Scan(collection string) ([]map[string]any, error) {
	s.scans.Add(1)
	s.mu.Lock()
	defer s.mu.Unlock()
	var out []map[string]any
	for key, row := range s.rows {
		if strings.HasPrefix(key, collection+"/") {
			out = append(out, row)
		}
	}
	return out, nil
}

func (s *memConnector) Delete(collection, key string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, ok := s.rows[s.k(collection, key)]
	delete(s.rows, s.k(collection, key))
	return ok, nil
}

func scanOpts() ish.PersistenceOpenConnectorRequest {
	return ish.PersistenceOpenConnectorRequest{ScanMode: ptr(true)}
}

func ptr[T any](v T) *T { return &v }

func TestConnectorPersistenceStoreRoundTrip(t *testing.T) {
	c := open(t)
	connector := newMemConnector()
	store, err := c.OpenStorageConnector(context.Background(), scanOpts(), connector)
	if err != nil {
		t.Fatal(err)
	}
	if err := store.StartTrace(ish.PersistenceTraceStartRequest{TraceId: ptr("go-connector-trace"), AgentName: ptr("agent"), InputPrompt: ptr("hello")}); err != nil {
		t.Fatal(err)
	}
	traces, err := store.ListTraces(ish.PersistenceTraceListRequest{Limit: ptr(int64(10))})
	if err != nil || len(traces) != 1 {
		t.Fatalf("traces=%v err=%v", traces, err)
	}
	if connector.scans.Load() == 0 {
		t.Fatal("scan mode never reached the host connector's Scan")
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestConnectorOptionsAreValidatedByRust(t *testing.T) {
	c := open(t)
	bad := ish.PersistenceOpenConnectorRequestMode("")
	_, err := c.OpenStorageConnector(context.Background(), ish.PersistenceOpenConnectorRequest{Mode: &bad, ScanMode: ptr(true)}, newMemConnector())
	if err == nil || !strings.Contains(err.Error(), "unsupported persistence mode ''") {
		t.Fatalf("empty mode should be rejected by Rust, got %v", err)
	}
	badPolicy := ish.PersistenceOpenConnectorRequestOverflowPolicy("")
	_, err = c.OpenStorageConnector(context.Background(), ish.PersistenceOpenConnectorRequest{OverflowPolicy: &badPolicy, ScanMode: ptr(true)}, newMemConnector())
	if err == nil || !strings.Contains(err.Error(), "unsupported overflow policy ''") {
		t.Fatalf("empty overflow policy should be rejected by Rust, got %v", err)
	}
}

func TestConnectorsAreAlwaysOpenedInScanMode(t *testing.T) {
	c := open(t)
	connector := newMemConnector()
	store, err := c.OpenStorageConnector(context.Background(), ish.PersistenceOpenConnectorRequest{}, connector)
	if err != nil {
		t.Fatal(err)
	}
	maxLimit := int64(1<<62 - 1)
	if _, err := store.ListTraces(ish.PersistenceTraceListRequest{Limit: &maxLimit}); err != nil {
		t.Fatal(err)
	}
	if connector.scans.Load() == 0 {
		t.Fatal("Rust never scanned: the connector was not opened in scan mode")
	}
	_ = store.Close()
}

func TestConditionBuildersAndGraphBuilder(t *testing.T) {
	condition := ish.ConditionAll(ish.ConditionGte("score", 1), ish.ConditionNot(ish.ConditionExists("error")))
	encoded, err := json.Marshal(condition)
	if err != nil {
		t.Fatal(err)
	}
	if got, want := string(encoded), `{"all":[{"op":"gte","path":"score","value":1},{"not":{"op":"exists","path":"error"}}]}`; got != want {
		t.Fatalf("condition JSON = %s, want %s", got, want)
	}
	step, approval, visits, undo := ish.GraphNodeKindStep, true, int64(3), "undo_review"
	b := ish.NewWorkflowGraphBuilder().Entry("start").AddNode(ish.GraphNode{Id: "start", Kind: &step, Handler: "review",
		RequiresApproval: &approval, MaxVisits: &visits, Compensate: &undo})
	graph := b.Build()
	if graph.CompensateOnFailure != nil {
		t.Fatal("default compensation flag should be left to Rust")
	}
	b.CompensateOnFailure(true)
	if g := b.Build(); g.CompensateOnFailure == nil || !*g.CompensateOnFailure {
		t.Fatalf("explicit compensation flag = %v, want true", g.CompensateOnFailure)
	}
	n := b.Build().Nodes[0]
	if n.RequiresApproval == nil || !*n.RequiresApproval || n.MaxVisits == nil || *n.MaxVisits != 3 || n.Compensate == nil || *n.Compensate != "undo_review" {
		t.Fatalf("node options not carried: %+v", n)
	}
}

func TestMaxStepsZeroIsForwardedForRustValidation(t *testing.T) {
	c := open(t)
	g := ish.NewWorkflowGraphBuilder().Entry("step").MaxSteps(0).AddStep("step", "noop").Build()
	if _, err := c.WorkflowGraphValidate(ish.WorkflowGraphValidateRequest{Graph: g}); err == nil || !strings.Contains(err.Error(), "max_steps") {
		t.Fatalf("MaxSteps(0) validation = %v, want Rust max_steps validation", err)
	}
}

func TestInvalidHandlerValidationComesFromRust(t *testing.T) {
	c := open(t)
	g := ish.NewWorkflowGraphBuilder().Entry("step").AddStep("step", "").Build()
	if _, err := c.WorkflowGraphValidate(ish.WorkflowGraphValidateRequest{Graph: g}); err == nil {
		t.Fatal("an empty handler must be rejected by the Rust schema/validation")
	}
	mapKind, items, results, concurrency := ish.GraphNodeKindMapFanOut, "items", "results", int64(2)
	m := ish.NewWorkflowGraphBuilder().Entry("map").AddNode(ish.GraphNode{Id: "map", Kind: &mapKind, ItemsPath: &items, OutputKey: &results, MaxConcurrency: &concurrency}).Build()
	if _, err := c.WorkflowGraphValidate(ish.WorkflowGraphValidateRequest{Graph: m}); err == nil {
		t.Fatal("a map step without a handler must be rejected by Rust")
	}
}

func TestUnregisteredHandlerFailsBeforeRunning(t *testing.T) {
	c := open(t)
	store, err := c.OpenStorageConnector(context.Background(), scanOpts(), newMemConnector())
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	g := ish.NewWorkflowGraphBuilder().Entry("a").AddStep("a", "known").AddStep("b", "missing").AddEdge("a", "b").AddEdge("b", "END").Build()
	var ran atomic.Int32
	_, err = c.WorkflowGraphRunHandlers(context.Background(), ish.WorkflowGraphRunRequest{Graph: g, Handle: store.Handle, WorkflowId: "unreg", InitialState: map[string]any{}},
		map[string]ish.StepHandler{"known": ish.StepFunc(func(context.Context, string, any) (any, error) { ran.Add(1); return map[string]any{}, nil })}, nil)
	if err == nil || !strings.Contains(err.Error(), "no callback registered for workflow step 'missing'") {
		t.Fatalf("want Rust's missing-handler error, got %v", err)
	}
	if ran.Load() != 0 {
		t.Fatal("a handler ran although the graph could not be served")
	}
}

func num(t *testing.T, v any) float64 {
	t.Helper()
	switch n := v.(type) {
	case json.Number:
		f, err := n.Float64()
		if err != nil {
			t.Fatal(err)
		}
		return f
	case float64:
		return n
	}
	t.Fatalf("not numeric: %#v", v)
	return 0
}

func TestDurableWorkflowRunsRustRoutingAndConnectorWAL(t *testing.T) {
	c := open(t)
	store, err := c.OpenStorageConnector(context.Background(), scanOpts(), newMemConnector())
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	lt := ish.ConditionLt("score", 1.0)
	stepKind, mapKind, items, mapped, concurrency, join := ish.GraphNodeKindStep, ish.GraphNodeKindMapFanOut, "items", "mapped", int64(2), true
	g := ish.NewWorkflowGraphBuilder().Entry("start").MaxSteps(24).
		AddStep("start", "noop").
		AddNode(ish.GraphNode{Id: "map", Kind: &mapKind, Handler: "map_item", ItemsPath: &items, OutputKey: &mapped, MaxConcurrency: &concurrency}).
		AddStep("fork", "noop").AddStep("branch_a", "branch_a").AddStep("branch_b", "branch_b").
		AddNode(ish.GraphNode{Id: "join", Kind: &stepKind, Handler: "noop", Join: &join}).AddStep("draft", "increment").AddStep("verify", "noop").
		AddEdge("start", "map").AddEdge("map", "fork").AddParallelEdge("fork", "branch_a", "branch_b").
		AddEdge("branch_a", "join").AddEdge("branch_b", "join").AddEdge("join", "draft").AddEdge("draft", "verify").
		SetConditionalEdge("verify", ish.ConditionalEdges{Branches: []ish.ConditionalBranch{{When: lt, To: "draft"}}, Default: "END"}).
		SetReducer("ordered", ish.StateReducerAppend).SetReducer("sum", ish.StateReducerSum).Build()
	if v, err := c.WorkflowGraphValidate(ish.WorkflowGraphValidateRequest{Graph: g}); err != nil || !v.Valid {
		t.Fatalf("Rust workflow validation = %#v, err=%v", v, err)
	}
	var calls atomic.Int32
	handlers := map[string]ish.StepHandler{
		"noop": ish.StepFunc(func(context.Context, string, any) (any, error) { calls.Add(1); return map[string]any{}, nil }),
		"map_item": ish.StepFunc(func(_ context.Context, _ string, in any) (any, error) {
			calls.Add(1)
			return map[string]any{"seen": in.(map[string]any)["item"]}, nil
		}),
		"branch_a": ish.StepFunc(func(context.Context, string, any) (any, error) {
			calls.Add(1)
			return map[string]any{"ordered": []any{"a"}, "sum": 1}, nil
		}),
		"branch_b": ish.StepFunc(func(context.Context, string, any) (any, error) {
			calls.Add(1)
			return map[string]any{"ordered": []any{"b"}, "sum": 2}, nil
		}),
		"increment": ish.StepFunc(func(_ context.Context, _ string, in any) (any, error) {
			calls.Add(1)
			s, ok := in.(map[string]any)
			if !ok {
				return nil, fmt.Errorf("state is not an object: %#v", in)
			}
			score, nerr := s["score"].(json.Number).Float64()
			if nerr != nil {
				return nil, nerr
			}
			return map[string]any{"score": score + 0.5}, nil
		}),
	}
	out, err := c.WorkflowGraphRunHandlers(context.Background(), ish.WorkflowGraphRunRequest{Graph: g, Handle: store.Handle, WorkflowId: "go-durable-fanout",
		InitialState: map[string]any{"items": []any{0, 1, 2}, "score": 0.0}}, handlers, nil)
	if err != nil {
		t.Fatal(err)
	}
	state := out.State.(map[string]any)
	if got := state["ordered"].([]any); len(got) != 2 || got[0] != "a" || got[1] != "b" {
		t.Fatalf("parallel reducer order = %#v", got)
	}
	if num(t, state["score"]) != 1 {
		t.Fatalf("loop score = %v", state["score"])
	}
	if got := calls.Load(); got != 12 {
		t.Fatalf("step calls = %d, want 12", got)
	}
	// the caller-owned store stays usable after the run
	if _, err := store.GetRingBufferStats(); err != nil {
		t.Fatalf("workflow closed caller-owned persistence: %v", err)
	}
}

type stepStore struct {
	mu   sync.Mutex
	rows map[string]map[string]any
}

func (a *stepStore) key(req map[string]any) string {
	return req["workflow_id"].(string) + "/" + req["step_name"].(string) + "/" + req["step_key"].(string)
}

func (a *stepStore) GetStepResult(req map[string]any) (map[string]any, error) {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.rows[a.key(req)], nil
}

func (a *stepStore) ClaimWorkflowStep(req map[string]any) (bool, error) {
	a.mu.Lock()
	defer a.mu.Unlock()
	k := a.key(req)
	if _, exists := a.rows[k]; exists {
		return false, nil
	}
	a.rows[k] = map[string]any{"snapshot_id": req["snapshot_id"], "status": "running", "input": req["input_payload"]}
	return true, nil
}

func (a *stepStore) SaveStepResult(req map[string]any) error {
	a.mu.Lock()
	defer a.mu.Unlock()
	a.rows[a.key(req)] = map[string]any{"snapshot_id": req["snapshot_id"], "status": req["status"], "input": req["input_payload"], "output": req["output_payload"]}
	return nil
}

func TestWorkflowAdapterUsesRustStepStateMachine(t *testing.T) {
	c := open(t)
	steps := &stepStore{rows: map[string]map[string]any{}}
	store, err := c.OpenWorkflowStepStore(context.Background(), steps)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	executions := 0
	run := func(context.Context, any) (any, error) { executions++; return map[string]any{"answer": 42}, nil }
	req := ish.WorkflowCallbackStepRunRequest{Handle: store.Handle, WorkflowId: "go-adapter", StepName: "work", StepKey: "fixed", Input: map[string]any{"value": 1}}
	first, err := c.WorkflowCallbackStepRunHandler(context.Background(), req, ish.ExecutorFunc(run))
	if err != nil {
		t.Fatal(err)
	}
	second, err := c.WorkflowCallbackStepRunHandler(context.Background(), req, ish.ExecutorFunc(run))
	if err != nil {
		t.Fatal(err)
	}
	if executions != 1 || fmt.Sprint(first.Output) != fmt.Sprint(second.Output) {
		t.Fatalf("expected one execution and replay, got executions=%d first=%v second=%v", executions, first, second)
	}
}

func TestWorkflowHostStepCancellationInterruptsRetryDelayAndPersistsFailure(t *testing.T) {
	c := open(t)
	steps := &stepStore{rows: map[string]map[string]any{}}
	store, err := c.OpenWorkflowStepStore(context.Background(), steps)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	ctx, cancel := context.WithCancel(context.Background())
	executions := 0
	started := time.Now()
	_, err = c.WorkflowCallbackStepRunHandler(ctx, ish.WorkflowCallbackStepRunRequest{
		Handle: store.Handle, WorkflowId: "go-cancel-retry", StepName: "work", StepKey: "cancel-retry", Input: map[string]any{"value": 1},
		Retries: ptr(int64(3)), BackoffSeconds: ptr(10.0),
	}, ish.ExecutorFunc(func(context.Context, any) (any, error) {
		executions++
		cancel()
		return nil, errors.New("transient callback failure")
	}))
	if err == nil {
		t.Fatal("expected Rust callback-step runner to report the cancelled failed attempt")
	}
	if elapsed := time.Since(started); elapsed > time.Second {
		t.Fatalf("retry delay ignored cancellation for %s", elapsed)
	}
	if executions != 1 {
		t.Fatalf("callback ran %d times after cancellation", executions)
	}
	steps.mu.Lock()
	row := steps.rows["go-cancel-retry/work/cancel-retry"]
	steps.mu.Unlock()
	if row == nil || row["status"] != "uncertain" {
		t.Fatalf("cancellation did not persist the uncertain claim state: %#v", row)
	}
}
