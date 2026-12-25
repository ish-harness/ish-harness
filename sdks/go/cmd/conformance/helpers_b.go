package main

// helpers_b.go holds the host-side helpers of the workflow, persistence-connector, protocol and HTTP socket cases
// (the Go forms of the Rust runner's host.rs MemoryConnector, graph probe and socket host).

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"reflect"
	"sort"
	"sync"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// b_memoryConnector is a host-owned record map served as a persistence storage connector (Rust host.rs MemoryConnector).
type b_memoryConnector struct {
	mu   sync.Mutex
	rows map[[2]string]any
}

func b_newMemoryConnector() *b_memoryConnector {
	return &b_memoryConnector{rows: map[[2]string]any{}}
}

func b_deref(s *string) string {
	if s == nil {
		return ""
	}
	return *s
}

// b_compareValues orders two optional JSON values the way the Rust MemoryConnector does.
func b_compareValues(left, right any, leftOK, rightOK bool) int {
	switch {
	case !leftOK && !rightOK:
		return 0
	case !leftOK:
		return -1
	case !rightOK:
		return 1
	}
	if a, ok := asFloat64(left); ok {
		if b, ok := asFloat64(right); ok {
			switch {
			case a < b:
				return -1
			case a > b:
				return 1
			}
			return 0
		}
	}
	if a, ok := left.(string); ok {
		if b, ok := right.(string); ok {
			switch {
			case a < b:
				return -1
			case a > b:
				return 1
			}
			return 0
		}
	}
	la, _ := json.Marshal(left)
	lb, _ := json.Marshal(right)
	switch {
	case string(la) < string(lb):
		return -1
	case string(la) > string(lb):
		return 1
	}
	return 0
}

func (m *b_memoryConnector) query(collection string, filters map[string]any, orderBy string, descending bool, limit *int) []any {
	m.mu.Lock()
	rows := []map[string]any{}
	for slot, value := range m.rows {
		if slot[0] != collection {
			continue
		}
		row := asMap(plain(value))
		match := true
		for k, v := range filters {
			got, ok := row[k]
			if !ok || !reflect.DeepEqual(plain(got), plain(v)) {
				match = false
				break
			}
		}
		if match {
			rows = append(rows, row)
		}
	}
	m.mu.Unlock()
	if orderBy != "" {
		key := orderBy
		sort.SliceStable(rows, func(i, j int) bool {
			li, lok := rows[i][key]
			ri, rok := rows[j][key]
			c := b_compareValues(li, ri, lok, rok)
			if c == 0 {
				lk, lkok := rows[i]["key"]
				rk, rkok := rows[j]["key"]
				c = b_compareValues(lk, rk, lkok, rkok)
			}
			return c < 0
		})
		if descending {
			for i, j := 0, len(rows)-1; i < j; i, j = i+1, j-1 {
				rows[i], rows[j] = rows[j], rows[i]
			}
		}
	}
	if limit != nil && *limit >= 0 && len(rows) > *limit {
		rows = rows[:*limit]
	}
	out := make([]any, 0, len(rows))
	for _, row := range rows {
		out = append(out, row)
	}
	return out
}

func (m *b_memoryConnector) serve(request types.StorageRequest) (any, error) {
	switch r := request.(type) {
	case types.StorageGet:
		m.mu.Lock()
		defer m.mu.Unlock()
		return m.rows[[2]string{r.Collection, r.Key}], nil
	case types.StoragePut:
		m.mu.Lock()
		defer m.mu.Unlock()
		m.rows[[2]string{r.Collection, r.Key}] = plain(r.Record)
		return nil, nil
	case types.StoragePutIf:
		m.mu.Lock()
		defer m.mu.Unlock()
		slot := [2]string{r.Collection, r.Key}
		existing, exists := m.rows[slot]
		allowed := false
		switch {
		case !exists && r.ExpectedRevision == nil:
			allowed = true
		case exists && r.ExpectedRevision != nil:
			revision, ok := asInt64(asMap(existing)["revision"])
			allowed = ok && revision >= 0 && revision == int64(*r.ExpectedRevision)
		}
		if allowed {
			m.rows[slot] = plain(r.Record)
		}
		return allowed, nil
	case types.StorageQuery:
		return m.query(r.Collection, asMap(plain(r.Filters)), core.Deref(r.OrderBy), r.Descending, r.Limit), nil
	case types.StorageScan:
		return m.query(r.Collection, nil, "", false, nil), nil
	case types.StorageDelete:
		m.mu.Lock()
		defer m.mu.Unlock()
		slot := [2]string{r.Collection, r.Key}
		_, ok := m.rows[slot]
		delete(m.rows, slot)
		return ok, nil
	}
	return nil, fmt.Errorf("unsupported storage operation %T", request)
}

// handler is the connector as the SDK's storage function (ish.PersistenceConnect).
func (m *b_memoryConnector) handler() func(types.StorageRequest) (any, error) {
	return m.serve
}

// b_workflowAdapterHandler is the workflow_adapter step store of the workflow_adapter case: rows keyed by
// workflow_id/step_name/step_key, answering get_step_result, claim_workflow_step and save_step_result.
func b_workflowAdapterHandler() func(types.StorageRequest) (any, error) {
	var mu sync.Mutex
	rows := map[string]any{}
	return func(request types.StorageRequest) (any, error) {
		adapter, ok := request.(types.StorageWorkflowAdapter)
		if !ok {
			return nil, fmt.Errorf("unexpected storage request %T", request)
		}
		method := string(adapter.Method)
		// The record as Rust wrote it (an integer stays an integer: Rust compares the stored input with the request input).
		payload, err := viaJSON[map[string]any](adapter.Arguments)
		if err != nil {
			return nil, err
		}
		key := fmt.Sprintf("%s/%s/%s", asString(payload["workflow_id"]), asString(payload["step_name"]), asString(payload["step_key"]))
		mu.Lock()
		defer mu.Unlock()
		switch method {
		case "get_step_result":
			if row, ok := rows[key]; ok {
				return row, nil
			}
			return payload["absent"], nil
		case "claim_workflow_step":
			if _, exists := rows[key]; exists {
				return false, nil
			}
			row := cloneMap(payload)
			row["status"] = "running"
			row["input"] = payload["input_payload"]
			rows[key] = row
			return true, nil
		case "save_step_result":
			row := cloneMap(payload)
			row["input"] = payload["input_payload"]
			row["output"] = payload["output_payload"]
			rows[key] = row
			return payload["absent"], nil
		}
		return nil, fmt.Errorf("unknown workflow adapter callback %s", method)
	}
}

// b_graphProbe counts the host step calls of the graph workflow cases by step name (Rust WorkflowGraphProbeState).
type b_graphProbe struct {
	mu    sync.Mutex
	calls map[string]int
}

func b_newGraphProbe() *b_graphProbe { return &b_graphProbe{calls: map[string]int{}} }

func (p *b_graphProbe) snapshot() map[string]int {
	p.mu.Lock()
	defer p.mu.Unlock()
	out := make(map[string]int, len(p.calls))
	for k, v := range p.calls {
		out[k] = v
	}
	return out
}

func b_sumCalls(calls map[string]int) int {
	total := 0
	for _, v := range calls {
		total += v
	}
	return total
}

// handler serves every host step of the graph by its handler name.
func (p *b_graphProbe) handler() c_hostFunction {
	return func(name string, arguments any, _ *ish.Cancellation) (any, error) {
		p.mu.Lock()
		p.calls[name]++
		p.mu.Unlock()
		input := asMap(arguments)
		switch name {
		case "map_item":
			return input["item"], nil
		case "branch_a":
			return map[string]any{"ordered": []any{"a"}, "sum": 1}, nil
		case "branch_b":
			return map[string]any{"ordered": []any{"b"}, "sum": 2}, nil
		case "draft":
			score, _ := asFloat64(input["score"])
			return map[string]any{"score": score + 0.4}, nil
		}
		return map[string]any{}, nil
	}
}

// b_graphRun is one graph run of request (its handle member names the persistence store, its graph member the
// graph definition) with the probe's host steps.
func b_graphRun(client *IshClient, request map[string]any, probe *b_graphProbe) (map[string]any, error) {
	return b_runGraphRequest(client, request, probe.handler())
}

// b_buildGraph builds a workflow graph handle from a graph definition (entry, max_steps, compensate_on_failure, nodes,
// edges, parallel_edges, conditional_edges, reducers) through the workflow.graph.* builder operations: Rust takes a
// graph handle, not an inline definition. The caller closes the handle.
func b_buildGraph(client *IshClient, definition map[string]any) (_ string, err error) {
	create := map[string]any{}
	for _, key := range []string{"entry", "max_steps", "compensate_on_failure"} {
		if value, ok := definition[key]; ok && value != nil {
			create[key] = value
		}
	}
	created, err := invoke(client, "workflow.graph.create", create)
	if err != nil {
		return "", err
	}
	handle := asString(created["handle"])
	defer func() {
		if err != nil {
			_ = c_close(client, handle)
		}
	}()
	for _, raw := range asSlice(definition["nodes"]) {
		node := map[string]any{"handle": handle}
		for key, value := range asMap(raw) {
			if key == "id" {
				key = "name"
			}
			node[key] = value
		}
		if _, err := invoke(client, "workflow.graph.add_node", node); err != nil {
			return "", err
		}
	}
	for _, source := range b_sortedKeys(asMap(definition["edges"])) {
		for _, target := range asSlice(asMap(definition["edges"])[source]) {
			if _, err := invoke(client, "workflow.graph.add_edge", map[string]any{"handle": handle, "source": source, "target": target}); err != nil {
				return "", err
			}
		}
	}
	for _, source := range b_sortedKeys(asMap(definition["parallel_edges"])) {
		targets := asSlice(asMap(definition["parallel_edges"])[source])
		if _, err := invoke(client, "workflow.graph.add_parallel", map[string]any{"handle": handle, "source": source, "targets": targets}); err != nil {
			return "", err
		}
	}
	for _, source := range b_sortedKeys(asMap(definition["conditional_edges"])) {
		edge := asMap(asMap(definition["conditional_edges"])[source])
		if _, err := invoke(client, "workflow.graph.add_conditional", map[string]any{"handle": handle, "source": source,
			"branches": asSlice(edge["branches"]), "default": edge["default"]}); err != nil {
			return "", err
		}
	}
	for _, field := range b_sortedKeys(asMap(definition["reducers"])) {
		if _, err := invoke(client, "workflow.graph.set_reducer", map[string]any{"handle": handle, "field": field,
			"reducer": asMap(definition["reducers"])[field]}); err != nil {
			return "", err
		}
	}
	return handle, nil
}

func b_sortedKeys(m map[string]any) []string {
	keys := make([]string, 0, len(m))
	for key := range m {
		keys = append(keys, key)
	}
	sort.Strings(keys)
	return keys
}

// b_runGraphRequest runs a graph run request through the workflow graph entry point (the internal layer: the store
// is a persistence handle the case opened, which the public Workflow cannot take): its graph member is built into a
// graph handle first, and fallback serves every host step by its handler name. The response data or the error.
func b_runGraphRequest(_ *IshClient, request map[string]any, fallback c_hostFunction) (map[string]any, error) {
	return wfRunGraph(asString(request["handle"]), request, wfHandlers{steps: wfStepOf(fallback)}, nil, false)
}

// wfStepOf is a probe's host function as the host step of a class run.
func wfStepOf(function c_hostFunction) wfStep {
	return func(name string, arguments map[string]any, cancellation *ish.Cancellation) (any, error) {
		return function(name, arguments, cancellation)
	}
}

// b_callbackStepProbe is the host step of the workflow_callback_step_lifecycle case: the first call fails, the
// second answers.
func b_callbackStepProbe(calls *int, mu *sync.Mutex) func(map[string]any, *ish.Cancellation) (any, error) {
	return func(_ map[string]any, _ *ish.Cancellation) (any, error) {
		mu.Lock()
		defer mu.Unlock()
		*calls++
		if *calls == 1 {
			return nil, errors.New("retry once")
		}
		return map[string]any{"answer": 42}, nil
	}
}

// b_agentRun is the Rust runner's agent.run fallback (host.rs call): the payload as the SDK's typed request, run
// with no host functions; the typed response as JSON.
func b_agentRun(client *IshClient, payload map[string]any) (map[string]any, error) {
	// A tool descriptor with an operation has no function (Rust runs it): no public Tool stands for it, so it goes to Rust as written, as in
	// every other runner.
	tools := asSlice(payload["tools"])
	for _, tool := range tools {
		if asMap(tool)["operation"] == nil {
			tools = nil
			break
		}
	}
	if len(tools) == 0 {
		return client.Run(context.Background(), AgentRunRequest{AdditionalProperties: payload})
	}
	return b_runDescribed(payload, tools)
}

// b_runDescribed layers and composes the request and its descriptors in Rust and runs it.
func b_runDescribed(payload map[string]any, descriptors []any) (map[string]any, error) {
	members := cloneMap(payload)
	delete(members, "tools")
	typed, err := typedAgentRequest(members)
	if err != nil {
		return nil, err
	}
	prompt := typed.UserPrompt
	typed.UserPrompt = ""
	layered, err := core.Layer(map[string]any{}, typed, map[string]any{"user_prompt": prompt})
	if err != nil {
		return nil, err
	}
	primitives := []any{}
	for _, descriptor := range descriptors {
		primitives = append(primitives, map[string]any{"kind": "tool", "name": asMap(descriptor)["name"], "has_executor": false, "descriptor": descriptor})
	}
	composed, err := core.Call[struct {
		Request json.RawMessage `json:"request"`
	}]("agent.request.compose", map[string]any{"request": layered, "host": map[string]any{"layers": []any{
		map[string]any{"members": []any{}}, map[string]any{"members": []any{map[string]any{"member": "tools", "primitives": primitives}}}}}})
	if err != nil {
		return nil, err
	}
	response, err := core.RunEntryAs[types.AgentRunResponse](nil, "ish_ffi_agent_run_completion_v2", composed.Request, nil, map[string]core.Route{}, asyncRuns, 0)
	return decodeRunResponse(&response, err)
}
