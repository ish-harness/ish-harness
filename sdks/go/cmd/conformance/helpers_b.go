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

	gen "github.com/ish-harness/ish-harness/sdks/go/ish"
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

func (m *b_memoryConnector) query(collection string, filters map[string]any, orderBy *string, descending bool, limit *int64) []any {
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
	if orderBy != nil {
		key := *orderBy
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
	if limit != nil && *limit >= 0 && int64(len(rows)) > *limit {
		rows = rows[:*limit]
	}
	out := make([]any, 0, len(rows))
	for _, row := range rows {
		out = append(out, row)
	}
	return out
}

func (m *b_memoryConnector) serve(request gen.StorageRequest) (any, error) {
	switch r := request.(type) {
	case gen.StorageGet:
		m.mu.Lock()
		defer m.mu.Unlock()
		return m.rows[[2]string{b_deref(r.Collection), b_deref(r.Key)}], nil
	case gen.StoragePut:
		m.mu.Lock()
		defer m.mu.Unlock()
		m.rows[[2]string{b_deref(r.Collection), b_deref(r.Key)}] = plain(r.Record)
		return nil, nil
	case gen.StoragePutIf:
		m.mu.Lock()
		defer m.mu.Unlock()
		slot := [2]string{b_deref(r.Collection), b_deref(r.Key)}
		existing, exists := m.rows[slot]
		allowed := false
		switch {
		case !exists && r.ExpectedRevision == nil:
			allowed = true
		case exists && r.ExpectedRevision != nil:
			revision, ok := asInt64(asMap(existing)["revision"])
			allowed = ok && revision >= 0 && revision == *r.ExpectedRevision
		}
		if allowed {
			m.rows[slot] = plain(r.Record)
		}
		return allowed, nil
	case gen.StorageQuery:
		descending := r.Descending != nil && *r.Descending
		return m.query(b_deref(r.Collection), r.Filters, r.OrderBy, descending, r.Limit), nil
	case gen.StorageScan:
		return m.query(b_deref(r.Collection), nil, nil, false, nil), nil
	case gen.StorageDelete:
		m.mu.Lock()
		defer m.mu.Unlock()
		slot := [2]string{b_deref(r.Collection), b_deref(r.Key)}
		_, ok := m.rows[slot]
		delete(m.rows, slot)
		return ok, nil
	}
	return nil, fmt.Errorf("unsupported storage operation %T", request)
}

func (m *b_memoryConnector) handler() gen.StorageHandler {
	return gen.BlockingStorageHandler(func(_ context.Context, request gen.StorageRequest) (any, error) {
		return m.serve(request)
	})
}

// b_workflowAdapterHandler is the workflow_adapter step store of the workflow_adapter case: rows keyed by
// workflow_id/step_name/step_key, answering get_step_result, claim_workflow_step and save_step_result.
func b_workflowAdapterHandler() gen.StorageHandler {
	var mu sync.Mutex
	rows := map[string]any{}
	return gen.BlockingStorageHandler(func(_ context.Context, request gen.StorageRequest) (any, error) {
		adapter, ok := request.(gen.StorageWorkflowAdapter)
		if !ok {
			return nil, fmt.Errorf("unexpected storage request %T", request)
		}
		method := ""
		if adapter.Method != nil {
			method = string(*adapter.Method)
		}
		payload := adapter.Arguments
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
	})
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

func (p *b_graphProbe) handler() gen.ToolHandler {
	return gen.BlockingToolHandler(func(_ context.Context, name string, arguments any) (any, error) {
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
	})
}

// b_graphRun is one DurableWorkflow.RunGraph of request (its handle member names the store) with the probe's host steps.
func b_graphRun(client *IshClient, request map[string]any, probe *b_graphProbe) (map[string]any, error) {
	typed, err := viaJSON[gen.WorkflowGraphRunRequest](request)
	if err != nil {
		return nil, err
	}
	workflow := gen.BorrowDurableWorkflow(client.c, asString(request["handle"]), gen.DurableWorkflowOptions{})
	fallback := probe.handler()
	result, err := workflow.RunGraph(context.Background(), typed, nil, &fallback)
	if err != nil {
		return nil, err
	}
	return asMap(plain(result)), nil
}

// b_callbackStepProbe is the host step of the workflow_callback_step_lifecycle case: the first call fails, the
// second answers.
func b_callbackStepProbe(calls *int, mu *sync.Mutex) gen.ToolHandler {
	return gen.BlockingToolHandler(func(_ context.Context, name string, _ any) (any, error) {
		if name != "callback_lifecycle" {
			return nil, errors.New("unexpected workflow callback name")
		}
		mu.Lock()
		defer mu.Unlock()
		*calls++
		if *calls == 1 {
			return nil, errors.New("retry once")
		}
		return map[string]any{"answer": 42}, nil
	})
}

// b_agentRun is the Rust runner's agent.run fallback (host.rs call): the payload as the SDK's typed request, run
// with no host handlers; the typed response as JSON.
func b_agentRun(client *IshClient, payload map[string]any) (map[string]any, error) {
	request, err := viaJSON[gen.AgentRunRequest](payload)
	if err != nil {
		return nil, undecodable(AgentRunRequest{AdditionalProperties: payload}, err)
	}
	response, err := client.c.AgentRun(context.Background(), request, gen.AgentHandlers{})
	if err != nil {
		return nil, err
	}
	return asMap(plain(response)), nil
}
