package ish

import (
	"encoding/json"
	"fmt"
	"strings"
	"sync/atomic"
	"testing"
)

func TestWorkflowConditionBuildersAndDurableWorkflowBuilder(t *testing.T) {
	condition := ConditionAll(ConditionGte("score", 1), ConditionNot(ConditionExists("error")))
	encoded, err := json.Marshal(condition)
	if err != nil {
		t.Fatal(err)
	}
	if got, want := string(encoded), `{"all":[{"op":"gte","path":"score","value":1},{"not":{"op":"exists","path":"error"}}]}`; got != want {
		t.Fatalf("condition JSON = %s, want %s", got, want)
	}
	w := &DurableWorkflow{graphNodes: []map[string]any{}, graphEdges: map[string][]string{}, graphParallel: map[string][]string{}, graphConditional: map[string]map[string]any{}, graphReducers: map[string]string{}, graphHandlers: map[string]func(map[string]any) (any, error){}}
	w.Entry("start").AddStepWithOptions("start", "review", map[string]any{"requires_approval": true, "max_visits": 3, "compensate": "undo_review"})
	if _, exists := w.graphSpec()["compensate_on_failure"]; exists {
		t.Fatal("default false compensation flag should be left to Rust")
	}
	w.CompensateOnFailure(true)
	if got := w.graphSpec()["compensate_on_failure"]; got != true {
		t.Fatalf("explicit compensation flag = %v, want true", got)
	}
	if got := w.graphNodes[0]; got["requires_approval"] != true || got["max_visits"] != 3 || got["compensate"] != "undo_review" {
		t.Fatalf("node options not preserved: %#v", got)
	}
	w.AddMapStep("map", "map_item", "items", "mapped", 4,
		map[string]any{"max_visits": 2},
		map[string]any{"requires_approval": true, "compensate": "undo_map"},
	)
	if got := w.graphNodes[1]; got["max_visits"] != 2 || got["requires_approval"] != true || got["compensate"] != "undo_map" {
		t.Fatalf("map step options not preserved: %#v", got)
	}
}

func TestWorkflowMaxStepsZeroIsForwardedForRustValidation(t *testing.T) {
	client := testClient(t)
	wf, err := NewDurableWorkflow(client, "zero-max-steps", "")
	if err != nil {
		t.Fatal(err)
	}
	defer wf.Close()
	wf.Entry("step").MaxSteps(0).AddStep("step", "noop")
	if _, err := wf.Validate(); err == nil || !strings.Contains(err.Error(), "workflow graph max_steps must be at least 1") {
		t.Fatalf("MaxSteps(0) validation = %v, want Rust max_steps validation", err)
	}
}

func TestWorkflowInvalidHandlerValidationComesFromRust(t *testing.T) {
	client := testClient(t)
	wf, err := NewDurableWorkflow(client, "invalid-handler", "")
	if err != nil {
		t.Fatal(err)
	}
	defer wf.Close()
	wf.Entry("step").AddStep("step", 42)
	if _, err := wf.Validate(); err == nil || !strings.Contains(err.Error(), "requires handler") {
		t.Fatalf("Rust validation error = %v, want missing-handler error", err)
	}

	mapWf, err := NewDurableWorkflow(client, "invalid-map-handler", "")
	if err != nil {
		t.Fatal(err)
	}
	defer mapWf.Close()
	mapWf.Entry("map").AddMapStep("map", nil, "items", "results", 2)
	if _, err := mapWf.Validate(); err == nil || !strings.Contains(err.Error(), "requires handler") {
		t.Fatalf("Rust map validation error = %v, want missing-handler error", err)
	}

	typedNilWf, err := NewDurableWorkflow(client, "typed-nil-handler", "")
	if err != nil {
		t.Fatal(err)
	}
	defer typedNilWf.Close()
	var nilHandler func(map[string]any) (any, error)
	typedNilWf.Entry("step").AddStep("step", nilHandler)
	if _, err := typedNilWf.Validate(); err == nil || !strings.Contains(err.Error(), "requires handler") {
		t.Fatalf("Rust typed-nil validation error = %v, want missing-handler error", err)
	}
}

func TestDurableWorkflowRunsRustRoutingAndConnectorWAL(t *testing.T) {
	client := testClient(t)
	connector := newTestStorageConnector()
	store, err := NewConnectorPersistenceStore(client, connector, "Memory", 64, "Reject")
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	wf, err := NewDurableWorkflowWithStore(client, "go-durable-fanout", store)
	if err != nil {
		t.Fatal(err)
	}
	var calls atomic.Int32
	wf.Entry("start").MaxSteps(24)
	wf.AddStep("start", "noop").AddMapStep("map", "map_item", "items", "mapped", 2)
	wf.AddStep("fork", "noop").AddStep("branch_a", "branch_a").AddStep("branch_b", "branch_b")
	wf.AddJoinStep("join", "noop").AddStep("draft", "increment").AddStep("verify", "noop")
	wf.AddEdge("start", "map").AddEdge("map", "fork").AddParallel("fork", "branch_a", "branch_b")
	wf.AddEdge("branch_a", "join").AddEdge("branch_b", "join").AddEdge("join", "draft")
	wf.AddEdge("draft", "verify").AddConditional("verify", []WorkflowBranch{{When: ConditionLt("score", 1.0), To: "draft"}}, "END")
	wf.SetReducer("ordered", "append").SetReducer("sum", "sum")
	validation, err := wf.Validate()
	if err != nil || validation["valid"] != true {
		t.Fatalf("Rust workflow validation = %#v, err=%v", validation, err)
	}
	result, err := wf.Run(map[string]any{"items": []any{0, 1, 2}, "score": 0.0}, func(name string, input map[string]any) (any, error) {
		calls.Add(1)
		switch name {
		case "map_item":
			return map[string]any{"seen": input["item"]}, nil
		case "branch_a":
			return map[string]any{"ordered": []any{"a"}, "sum": 1}, nil
		case "branch_b":
			return map[string]any{"ordered": []any{"b"}, "sum": 2}, nil
		case "increment":
			var score float64
			switch value := input["score"].(type) {
			case json.Number:
				parsed, err := value.Float64()
				if err != nil {
					return nil, err
				}
				score = parsed
			case float64:
				score = value
			default:
				return nil, fmt.Errorf("score is not numeric: %#v", input["score"])
			}
			return map[string]any{"score": score + 0.5}, nil
		default:
			return map[string]any{}, nil
		}
	})
	if err != nil {
		t.Fatal(err)
	}
	state := result["state"].(map[string]any)
	if got := state["ordered"].([]any); len(got) != 2 || got[0] != "a" || got[1] != "b" {
		t.Fatalf("parallel reducer order = %#v", got)
	}
	score, err := state["score"].(json.Number).Float64()
	if err != nil || score != 1 {
		t.Fatalf("loop score = %v err=%v", state["score"], err)
	}
	if got := calls.Load(); got != 12 {
		t.Fatalf("step calls = %d, want 12", got)
	}
	if err := wf.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := store.GetRingBufferStats(); err != nil {
		t.Fatalf("workflow closed caller-owned persistence: %v", err)
	}
}
