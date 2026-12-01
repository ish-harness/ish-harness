package ish

import (
	"encoding/json"
	"errors"
	"fmt"
	"runtime/cgo"
)

// WorkflowCondition is a JSON predicate evaluated entirely by Rust.
type WorkflowCondition map[string]any
type GraphCondition = WorkflowCondition

func conditionCompare(op, path string, value any) WorkflowCondition {
	result := WorkflowCondition{"op": op, "path": path}
	if value != nil {
		result["value"] = value
	}
	return result
}
func ConditionEq(path string, value any) WorkflowCondition {
	return conditionCompare("eq", path, value)
}
func ConditionNe(path string, value any) WorkflowCondition {
	return conditionCompare("ne", path, value)
}
func ConditionGt(path string, value any) WorkflowCondition {
	return conditionCompare("gt", path, value)
}
func ConditionGte(path string, value any) WorkflowCondition {
	return conditionCompare("gte", path, value)
}
func ConditionLt(path string, value any) WorkflowCondition {
	return conditionCompare("lt", path, value)
}
func ConditionLte(path string, value any) WorkflowCondition {
	return conditionCompare("lte", path, value)
}
func ConditionIn(path string, values any) WorkflowCondition {
	return conditionCompare("in", path, values)
}
func ConditionNotIn(path string, values any) WorkflowCondition {
	return conditionCompare("not_in", path, values)
}
func ConditionContains(path string, value any) WorkflowCondition {
	return conditionCompare("contains", path, value)
}
func ConditionStartsWith(path string, value any) WorkflowCondition {
	return conditionCompare("starts_with", path, value)
}
func ConditionExists(path string) WorkflowCondition  { return conditionCompare("exists", path, nil) }
func ConditionIsEmpty(path string) WorkflowCondition { return conditionCompare("is_empty", path, nil) }
func ConditionAll(items ...WorkflowCondition) WorkflowCondition {
	return WorkflowCondition{"all": items}
}
func ConditionAny(items ...WorkflowCondition) WorkflowCondition {
	return WorkflowCondition{"any": items}
}
func ConditionNot(item WorkflowCondition) WorkflowCondition { return WorkflowCondition{"not": item} }

type WorkflowBranch struct {
	When WorkflowCondition `json:"when"`
	To   string            `json:"to"`
}
type GraphBranch = WorkflowBranch

// Entry sets the entry node for declarative execution.
func (w *DurableWorkflow) Entry(stepID string) *DurableWorkflow { w.graphEntry = stepID; return w }

// AddStep registers a named Rust-routed step. handler may be a handler name or
// func(map[string]any) (any, error); all control flow remains in Rust.
func (w *DurableWorkflow) AddStep(id string, handler any) *DurableWorkflow {
	return w.AddStepWithOptions(id, handler, nil)
}
func (w *DurableWorkflow) AddNode(id, handler string) *DurableWorkflow { return w.AddStep(id, handler) }
func (w *DurableWorkflow) AddStepWithOptions(id string, handler any, options map[string]any) *DurableWorkflow {
	name := id
	switch value := handler.(type) {
	case string:
		name = value
	case func(map[string]any) (any, error):
		if value == nil {
			w.specErr = fmt.Errorf("workflow step '%s' handler must not be nil", id)
			return w
		}
		w.graphHandlers[name] = value
	default:
		w.specErr = fmt.Errorf("workflow step '%s' handler must be a string or func(map[string]any) (any, error), got %T", id, handler)
		return w
	}
	node := map[string]any{"id": id, "kind": "step", "handler": name}
	for key, value := range options {
		node[key] = value
	}
	w.graphNodes = append(w.graphNodes, node)
	return w
}
func (w *DurableWorkflow) AddNodeWithOptions(id, handler string, options map[string]any) *DurableWorkflow {
	return w.AddStepWithOptions(id, handler, options)
}
func (w *DurableWorkflow) AddJoinStep(id string, handler any) *DurableWorkflow {
	return w.AddStepWithOptions(id, handler, map[string]any{"join": true})
}
func (w *DurableWorkflow) AddJoinNode(id, handler string) *DurableWorkflow {
	return w.AddJoinStep(id, handler)
}
func (w *DurableWorkflow) AddMapStep(id string, handler any, itemsPath, outputKey string, maxConcurrency int, options ...map[string]any) *DurableWorkflow {
	name := id
	switch value := handler.(type) {
	case string:
		name = value
	case func(map[string]any) (any, error):
		if value == nil {
			w.specErr = fmt.Errorf("workflow map step '%s' handler must not be nil", id)
			return w
		}
		w.graphHandlers[name] = value
	default:
		w.specErr = fmt.Errorf("workflow map step '%s' handler must be a string or func(map[string]any) (any, error), got %T", id, handler)
		return w
	}
	node := map[string]any{"id": id, "kind": "map_fan_out", "handler": name,
		"items_path": itemsPath, "output_key": outputKey, "max_concurrency": maxConcurrency}
	for _, optionSet := range options {
		for key, value := range optionSet {
			node[key] = value
		}
	}
	w.graphNodes = append(w.graphNodes, node)
	return w
}
func (w *DurableWorkflow) AddMapNode(id, handler, itemsPath, outputKey string, maxConcurrency int, options ...map[string]any) *DurableWorkflow {
	return w.AddMapStep(id, handler, itemsPath, outputKey, maxConcurrency, options...)
}
func (w *DurableWorkflow) AddEdge(from, to string) *DurableWorkflow {
	w.graphEdges[from] = append(w.graphEdges[from], to)
	return w
}
func (w *DurableWorkflow) AddParallel(from string, targets ...string) *DurableWorkflow {
	w.graphParallel[from] = append([]string(nil), targets...)
	return w
}
func (w *DurableWorkflow) AddParallelEdges(from string, targets ...string) *DurableWorkflow {
	return w.AddParallel(from, targets...)
}
func (w *DurableWorkflow) AddConditional(from string, branches []WorkflowBranch, defaultTo string) *DurableWorkflow {
	w.graphConditional[from] = map[string]any{"branches": branches, "default": defaultTo}
	return w
}
func (w *DurableWorkflow) AddConditionalEdges(from string, branches []WorkflowBranch, defaultTo string) *DurableWorkflow {
	return w.AddConditional(from, branches, defaultTo)
}
func (w *DurableWorkflow) SetReducer(field, reducer string) *DurableWorkflow {
	w.graphReducers[field] = reducer
	return w
}
func (w *DurableWorkflow) MaxSteps(max int) *DurableWorkflow     { w.graphMaxSteps = max; return w }
func (w *DurableWorkflow) WithMaxSteps(max int) *DurableWorkflow { return w.MaxSteps(max) }
func (w *DurableWorkflow) CompensateOnFailure(enabled bool) *DurableWorkflow {
	w.graphCompensate = enabled
	return w
}

func (w *DurableWorkflow) graphSpec() map[string]any {
	graph := map[string]any{"entry": w.graphEntry, "nodes": w.graphNodes, "edges": w.graphEdges,
		"parallel_edges": w.graphParallel, "conditional_edges": w.graphConditional,
		"reducers": w.graphReducers}
	if w.graphCompensate {
		graph["compensate_on_failure"] = true
	}
	if w.graphMaxSteps > 0 {
		graph["max_steps"] = w.graphMaxSteps
	}
	return graph
}
func (w *DurableWorkflow) Validate() (map[string]any, error) {
	if w.specErr != nil {
		return nil, w.specErr
	}
	graphJSON, err := json.Marshal(w.graphSpec())
	if err != nil {
		return nil, err
	}
	return w.client.Invoke("workflow.graph.validate", map[string]any{"graph": json.RawMessage(graphJSON)})
}

// Run executes registered callbacks or the shared handler callback. Parallel
// fan-out callbacks may run concurrently and should be concurrency-safe.
func (w *DurableWorkflow) Run(initialState map[string]any, handler func(string, map[string]any) (any, error)) (map[string]any, error) {
	if w == nil || w.closed.Load() || w.client == nil || w.client.closed || w.client.bridge == nil {
		return nil, errors.New("DurableWorkflow is closed")
	}
	if w.specErr != nil {
		return nil, w.specErr
	}
	if w.graphEntry == "" {
		return nil, errors.New("workflow entry step is required")
	}
	graphJSON, err := json.Marshal(w.graphSpec())
	if err != nil {
		return nil, err
	}
	stateJSON, err := json.Marshal(initialState)
	if err != nil {
		return nil, err
	}
	callback := &nativeCallbackState{toolCall: func(name string, args map[string]any) (string, error) {
		step := w.graphHandlers[name]
		var result any
		if step != nil {
			result, err = step(args)
		} else if handler != nil {
			result, err = handler(name, args)
		} else {
			err = fmt.Errorf("no callback registered for workflow step '%s'", name)
		}
		if err != nil {
			return "", err
		}
		encoded, err := json.Marshal(result)
		if err != nil {
			return "", fmt.Errorf("workflow result is not JSON serializable: %w", err)
		}
		return string(encoded), nil
	}}
	handle := cgo.NewHandle(callback)
	defer handle.Delete()
	raw, err := w.client.bridge.runWorkflowGraph(string(graphJSON), w.workflowID, string(stateJSON), w.persistenceHandle, handle)
	if err != nil {
		return nil, err
	}
	data, err := parseEnvelope(raw)
	if err != nil {
		return nil, err
	}
	result, ok := data.(map[string]any)
	if !ok {
		return nil, errors.New("workflow returned non-object result")
	}
	return result, nil
}
