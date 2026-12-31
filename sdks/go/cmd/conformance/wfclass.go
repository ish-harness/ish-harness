package main

// wfclass.go drives the workflow cases through the public Workflow and Graph classes, as the Rust runner's wf.rs does:
// the graph of a case is built with the class's own builder methods, the run goes through Workflow.RunGraphWith and a
// callback step through Workflow.RunStepWith. The store of a case is the persistence handle its request names; the
// Workflow over it is made like Rust's attach_workflow (a Workflow over a handle the runner holds) and kept, so the
// last holder never closes the handle behind the runner.

import (
	"reflect"
	"sync"
	"unsafe"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

var (
	keptWorkflowsMu sync.Mutex
	keptWorkflows   = map[string]*ish.Workflow{}
)

// keptWorkflow is the Workflow over the store of handle; the same object for every call.
func keptWorkflow(handle string) *ish.Workflow {
	keptWorkflowsMu.Lock()
	defer keptWorkflowsMu.Unlock()
	if workflow, ok := keptWorkflows[handle]; ok {
		return workflow
	}
	workflow := &ish.Workflow{}
	field := reflect.ValueOf(workflow).Elem().FieldByName("cell")
	*(**core.HandleCell)(unsafe.Pointer(field.UnsafeAddr())) = core.NewSubjectCell(handle, true, new("Workflow"), "handle", nil)
	keptWorkflows[handle] = workflow
	return workflow
}

// wfStep is a host step: the handler's name, its arguments and the call's cancellation in, its answer out.
type wfStep func(name string, arguments map[string]any, cancellation *ish.Cancellation) (any, error)

// wfHandlers is how a run reaches its host steps: a function per handler name, or one fallback for every node.
type wfHandlers struct {
	steps    wfStep
	fallback func(map[string]any, *ish.Cancellation) (any, error)
}

func wfNode(graph *ish.Graph, node any, handlers wfHandlers) error {
	flat := cloneMap(asMap(node))
	name := asString(flat["id"])
	if _, has := flat["id"]; has {
		delete(flat, "id")
	} else {
		name = asString(flat["name"])
	}
	key := name
	if handler, ok := flat["handler"].(string); ok {
		key = handler
	}
	flat["name"] = name
	request, err := viaJSON[types.WorkflowGraphAddNodeRequest](flat)
	if err != nil {
		return err
	}
	if handlers.steps != nil {
		step := handlers.steps
		_, err := graph.AddNodeWith(name, func(arguments map[string]any, cancellation *ish.Cancellation) (any, error) {
			return step(key, arguments, cancellation)
		}, request)
		return err
	}
	// The fallback handler serves every node: the node is added without a function of its own.
	handle, err := core.HandleOf(graph)
	if err != nil {
		return err
	}
	_, err = callOn[types.WorkflowGraphAddNodeResponse]("workflow.graph.add_node", handle, request)
	return err
}

// wfGraphOf is the graph of a spec (entry, nodes, edges, conditional and parallel edges, reducers), built through the class.
func wfGraphOf(spec map[string]any, handlers wfHandlers) (*ish.Graph, error) {
	options := ish.GraphOptions{}
	if entry, ok := spec["entry"].(string); ok {
		options.Entry = &entry
	}
	if steps, ok := asInt64(spec["max_steps"]); ok {
		options.MaxSteps = new(int(steps))
	}
	if compensate, ok := spec["compensate_on_failure"].(bool); ok && compensate {
		options.CompensateOnFailure = true
	}
	graph, err := ish.NewGraph(options)
	if err != nil {
		return nil, err
	}
	fail := func(err error) (*ish.Graph, error) {
		_ = graph.Close()
		return nil, err
	}
	for _, node := range asSlice(spec["nodes"]) {
		if err := wfNode(graph, node, handlers); err != nil {
			return fail(err)
		}
	}
	edges := asMap(spec["edges"])
	for _, source := range b_sortedKeys(edges) {
		for _, target := range asSlice(edges[source]) {
			if _, err := graph.AddEdge(source, asString(target)); err != nil {
				return fail(err)
			}
		}
	}
	conditional := asMap(spec["conditional_edges"])
	for _, source := range b_sortedKeys(conditional) {
		edge := conditional[source]
		branches, err := viaJSON[[]types.ConditionalBranch](asMap(edge)["branches"])
		if err != nil {
			return fail(err)
		}
		if _, err := graph.AddBranch(source, branches, asString(asMap(edge)["default"])); err != nil {
			return fail(err)
		}
	}
	parallel := asMap(spec["parallel_edges"])
	for _, source := range b_sortedKeys(parallel) {
		list, err := viaJSON[[]string](parallel[source])
		if err != nil {
			return fail(err)
		}
		if err := graph.AddParallel(source, list); err != nil {
			return fail(err)
		}
	}
	reducers := asMap(spec["reducers"])
	for _, field := range b_sortedKeys(reducers) {
		parsed, err := viaJSON[types.StateReducer](reducers[field])
		if err != nil {
			return fail(err)
		}
		if err := graph.SetReducer(field, parsed); err != nil {
			return fail(err)
		}
	}
	return graph, nil
}

// wfRunGraph is Workflow.RunGraphWith of request over the store handle (blocking, or the async form when async is
// set); the response as JSON.
func wfRunGraph(handle string, request map[string]any, handlers wfHandlers, cancellation *ish.Cancellation, async bool) (map[string]any, error) {
	graph, err := wfGraphOf(asMap(request["graph"]), handlers)
	if err != nil {
		return nil, err
	}
	defer graph.Close()
	rest := cloneMap(request)
	for _, member := range []string{"graph", "initial_state", "handle"} {
		delete(rest, member)
	}
	initialState := request["initial_state"]
	rest["initial_state"] = initialState
	run, err := viaJSON[types.WorkflowGraphRunRequest](rest)
	if err != nil {
		return nil, err
	}
	run.Fallback = handlers.fallback
	run.Cancellation = cancellation
	workflow := keptWorkflow(handle)
	workflow.WorkflowID = asString(request["workflow_id"])
	var response types.WorkflowGraphRunResponse
	if async {
		response, err = workflow.RunGraphWithAsync(graph, initialState, run).Wait()
	} else {
		response, err = workflow.RunGraphWith(graph, initialState, run)
	}
	if err != nil {
		return nil, err
	}
	return asMap(plain(response)), nil
}

// wfRunStep is Workflow.RunStepWith of request (step_name, step_key and the request members) over the store handle.
func wfRunStep(handle string, request map[string]any, step wfStep) (map[string]any, error) {
	rest := cloneMap(request)
	name, key := asString(rest["step_name"]), asString(rest["step_key"])
	delete(rest, "handle")
	rest["step_name"], rest["step_key"] = name, key
	run, err := viaJSON[types.WorkflowCallbackStepRunRequest](rest)
	if err != nil {
		return nil, err
	}
	workflow := keptWorkflow(handle)
	workflow.WorkflowID = asString(request["workflow_id"])
	response, err := workflow.RunStepWith(name, key, func(arguments map[string]any, cancellation *ish.Cancellation) (any, error) {
		return step(name, arguments, cancellation)
	}, run)
	if err != nil {
		return nil, err
	}
	return asMap(plain(response)), nil
}
