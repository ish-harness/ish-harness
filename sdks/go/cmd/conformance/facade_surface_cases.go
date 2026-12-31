package main

// facade_surface_cases.go runs the facade_surface_* conformance cases: each generated facade method is one Rust
// operation (sdks/c/abi/facades.json), driven here through the operations themselves as the Rust runner does; the
// side-effect case goes through TransactionalSideEffect.Execute with host callbacks.

import (
	"fmt"
	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// fsToolNames is the sorted tool names of an agent-tools array (name, or function.name).
func fsToolNames(tools any) []string {
	names := []string{}
	for _, tool := range asSlice(tools) {
		if name, ok := asMap(tool)["name"].(string); ok {
			names = append(names, name)
		} else if name, ok := c_field(tool, "function", "name").(string); ok {
			names = append(names, name)
		}
	}
	sort.Strings(names)
	return names
}

func runFacadeSurfaceSection(client *IshClient, kind string) (map[string]any, error) {
	tmp, err := os.MkdirTemp("", "ish-facade-surface")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(tmp)
	switch kind {
	case "facade_surface_guardrail_cycle":
		return fsGuardrailCycle(client)
	case "facade_surface_tables":
		return fsTables(client, tmp)
	case "facade_surface_scratchpad":
		return fsScratchpad(client)
	case "facade_surface_security":
		return fsSecurity(client)
	case "facade_surface_event_bus":
		return fsEventBus(client)
	case "facade_surface_durable_mailbox":
		return fsDurableMailbox(client, tmp)
	case "facade_surface_agui":
		return fsAGUI(client)
	case "facade_surface_search_plan":
		return fsSearchPlan(client)
	case "facade_surface_prompt_context_subagent":
		return fsPromptContextSubagent(client)
	case "facade_surface_async_jobs":
		return fsAsyncJobs(client, tmp)
	case "facade_surface_web_code_tools":
		return fsWebCodeTools(client)
	case "facade_surface_side_effect":
		return fsSideEffect(client)
	case "facade_surface_graph_builder":
		return fsGraphBuilder(client)
	case "facade_surface_delegation":
		return fsDelegation()
	}
	return nil, fmt.Errorf("not a facade-surface case kind: %s", kind)
}

// fsCreate is the handle a create operation returned.
func fsCreate(client *IshClient, op string, payload map[string]any) (string, error) {
	created, err := invoke(client, op, payload)
	if err != nil {
		return "", err
	}
	return c_handle(created), nil
}

func fsGuardrailCycle(client *IshClient) (map[string]any, error) {
	guard, err := fsCreate(client, "guardrail.create", map[string]any{"denied_commands": []any{"rm -rf"}, "blocked_keywords": []any{"forbidden"}})
	if err != nil {
		return nil, err
	}
	detector, err := fsCreate(client, "cycle_detector.create", map[string]any{"max_repeated_calls": 2, "window_size": 4})
	if err != nil {
		return nil, err
	}
	recorded := []any{}
	for i := 0; i < 3; i++ {
		r, err := invoke(client, "cycle_detector.record", map[string]any{"handle": detector, "tool_name": "search", "payload": map[string]any{"a": 1}})
		if err != nil {
			return nil, err
		}
		recorded = append(recorded, r["cycle"])
	}
	history, err := invoke(client, "cycle_detector.history", map[string]any{"handle": detector})
	if err != nil {
		return nil, err
	}
	rows := history["cycles"]
	first, err := invoke(client, "guardrail.check", map[string]any{"handle": guard, "payload": "please run rm -rf /"})
	if err != nil {
		return nil, err
	}
	both, err := invoke(client, "guardrail.check_all", map[string]any{"handles": []any{guard}, "stage": "tool_input", "command": "a forbidden word"})
	if err != nil {
		return nil, err
	}
	clean, err := invoke(client, "guardrail.check", map[string]any{"handle": guard, "payload": "hello"})
	if err != nil {
		return nil, err
	}
	if err := c_close(client, guard); err != nil {
		return nil, err
	}
	if err := c_close(client, detector); err != nil {
		return nil, err
	}
	return map[string]any{
		"clean_violation":          clean["violation"],
		"record_cycles":            recorded,
		"denied_violation_type":    c_field(first, "violation", "type"),
		"check_all_stage":          c_field(both, "violation", "stage"),
		"check_all_violation_type": c_field(both, "violation", "violation_type"),
		"cycle_tools":              c_pluck(rows, "tool_name"),
		"cycle_counts":             c_pluck(rows, "count"),
	}, nil
}

func fsTables(client *IshClient, tmp string) (map[string]any, error) {
	objects, err := fsCreate(client, "data.object.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	blobs, err := fsCreate(client, "data.blob.create", map[string]any{"directory": filepath.Join(tmp, "blobs")})
	if err != nil {
		return nil, err
	}
	stored, err := invoke(client, "data.object.store", map[string]any{"handle": objects, "text": "object payload"})
	if err != nil {
		return nil, err
	}
	reference := stored["reference"]
	blob, err := invoke(client, "data.blob.store", map[string]any{"handle": blobs, "text": "blob payload", "mime_type": "text/plain", "filename": "b.txt"})
	if err != nil {
		return nil, err
	}
	blobRef := blob["reference"]
	steps := []struct {
		op      string
		payload map[string]any
	}{
		{"data.object.get_str", map[string]any{"handle": objects, "reference": reference}},
		{"data.object.len", map[string]any{"handle": objects}},
		{"data.object.contains", map[string]any{"handle": objects, "reference": reference}},
		{"data.object.delete", map[string]any{"handle": objects, "reference": reference}},
		{"data.object.len", map[string]any{"handle": objects}},
		{"data.blob.metadata", map[string]any{"handle": blobs, "reference": blobRef}},
		{"data.blob.len", map[string]any{"handle": blobs}},
		{"data.blob.contains", map[string]any{"handle": blobs, "reference": blobRef}},
		{"data.blob.path", map[string]any{"handle": blobs, "reference": blobRef}},
		{"data.blob.clear", map[string]any{"handle": blobs}},
		{"data.blob.len", map[string]any{"handle": blobs}},
	}
	out := make([]map[string]any, len(steps))
	var statErr error
	for i, step := range steps {
		if out[i], err = invoke(client, step.op, step.payload); err != nil {
			return nil, err
		}
		if i == 8 { // the blob's file exists when its path is returned (data.blob.clear then removes the files)
			_, statErr = os.Stat(asString(out[8]["path"]))
		}
	}
	path := asString(out[8]["path"])
	if err := c_close(client, objects); err != nil {
		return nil, err
	}
	if err := c_close(client, blobs); err != nil {
		return nil, err
	}
	return map[string]any{
		"object_text":             out[0]["text"],
		"object_len":              out[1]["count"],
		"object_contains":         out[2]["contains"],
		"object_deleted":          out[3]["deleted"],
		"object_len_after_delete": out[4]["count"],
		"blob_mime_type":          c_field(out[5], "metadata", "mime_type"),
		"blob_len":                out[6]["len"],
		"blob_contains":           out[7]["contains"],
		"blob_path_exists":        path != "" && statErr == nil,
		"blob_len_after_clear":    out[10]["len"],
	}, nil
}

func fsScratchpad(client *IshClient) (map[string]any, error) {
	pad, err := fsCreate(client, "scratchpad.create", map[string]any{"node_id": "node-a"})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "scratchpad.set", map[string]any{"handle": pad, "key": "k", "value": "local", "timestamp": 1.0}); err != nil {
		return nil, err
	}
	merged, err := invoke(client, "scratchpad.merge", map[string]any{"handle": pad, "entries": map[string]any{
		"k": map[string]any{"value": "remote", "timestamp": 2.0}, "j": map[string]any{"value": "new", "timestamp": 1.0}}})
	if err != nil {
		return nil, err
	}
	exported, err := invoke(client, "scratchpad.export", map[string]any{"handle": pad})
	if err != nil {
		return nil, err
	}
	k, err := invoke(client, "scratchpad.get", map[string]any{"handle": pad, "key": "k"})
	if err != nil {
		return nil, err
	}
	j, err := invoke(client, "scratchpad.get", map[string]any{"handle": pad, "key": "j"})
	if err != nil {
		return nil, err
	}
	if err := c_close(client, pad); err != nil {
		return nil, err
	}
	return map[string]any{"merged": merged["merged"], "k": k["value"], "j": j["value"], "j_node_id": c_field(exported, "j", "node_id")}, nil
}

func fsSecurity(client *IshClient) (map[string]any, error) {
	masker, err := fsCreate(client, "security.masker.create", map[string]any{"known_secrets": []any{"sk-live-12345"}, "session_id": "s1",
		"tenant_id": "t1", "default_ttl_secs": 60.0})
	if err != nil {
		return nil, err
	}
	masked, err := invoke(client, "security.masker.mask", map[string]any{"handle": masker, "text": "key sk-live-12345"})
	if err != nil {
		return nil, err
	}
	_, resolveErr := invoke(client, "security.masker.resolve", map[string]any{"handle": masker, "token": "[SECRET:forged]", "principal": "p",
		"target_tool": "t", "argument_path": "$.k"})
	info, err := invoke(client, "security.masker.info", map[string]any{"handle": masker})
	if err != nil {
		return nil, err
	}
	sanitized, err := invoke(client, "security.sanitize", map[string]any{"payload": "email bob@example.com key AKIAIOSFODNN7EXAMPLE"})
	if err != nil {
		return nil, err
	}
	domain := func(url string) (any, error) {
		out, err := invoke(client, "security.check_domain", map[string]any{"url": url, "allowed_domains": []any{"api.example.com"}})
		if err != nil {
			return nil, err
		}
		return out["allowed"], nil
	}
	allowed, err := domain("https://api.example.com/x")
	if err != nil {
		return nil, err
	}
	refused, err := domain("https://evil.test/x")
	if err != nil {
		return nil, err
	}
	if err := c_close(client, masker); err != nil {
		return nil, err
	}
	return map[string]any{
		"masked_hides_secret":  strings.HasPrefix(asString(masked["text"]), "key [SECRET:") && !strings.Contains(asString(masked["text"]), "sk-live-12345"),
		"session_id":           info["session_id"],
		"tenant_id":            info["tenant_id"],
		"resolve_refusal_code": c_code(resolveErr),
		"sanitized":            sanitized["sanitized"],
		"domain_allowed":       allowed,
		"domain_refused":       refused,
	}, nil
}

func fsEventBus(client *IshClient) (map[string]any, error) {
	created, err := invoke(client, "events.create", map[string]any{"grammar": "mqtt", "diagnostic_capacity": 2})
	if err != nil {
		return nil, err
	}
	bus := c_handle(created)
	subscribed, err := invoke(client, "events.subscribe", map[string]any{"handle": bus, "pattern": "tasks.+"})
	if err != nil {
		return nil, err
	}
	sub := subscribed["subscription"]
	empty, err := invoke(client, "events.poll", map[string]any{"handle": bus, "subscription": sub, "limit": 10, "wait_ms": 20})
	if err != nil {
		return nil, err
	}
	for _, event := range []map[string]any{
		{"handle": bus, "topic": "tasks.ready", "payload": map[string]any{"n": 1}, "source": "conformance"},
		{"handle": bus, "topic": "other.ready", "payload": map[string]any{"n": 2}, "source": "conformance"},
	} {
		if _, err := invoke(client, "events.publish", event); err != nil {
			return nil, err
		}
	}
	polled, err := invoke(client, "events.poll", map[string]any{"handle": bus, "subscription": sub, "limit": 10, "wait_ms": 1000})
	if err != nil {
		return nil, err
	}
	matches, err := invoke(client, "events.matches_topic", map[string]any{"handle": bus, "topic": "tasks.ready.now", "pattern": "tasks.#"})
	if err != nil {
		return nil, err
	}
	history, err := invoke(client, "events.history", map[string]any{"handle": bus})
	if err != nil {
		return nil, err
	}
	tools, err := invoke(client, "events.agent_tools", map[string]any{"handle": bus, "agent_name": "a1"})
	if err != nil {
		return nil, err
	}
	if err := c_close(client, bus); err != nil {
		return nil, err
	}
	return map[string]any{
		"topic_grammar":         created["grammar"],
		"empty_poll_count":      len(asSlice(empty["messages"])),
		"polled_messages":       polled["messages"],
		"polled_lagged":         polled["lagged"],
		"matches_mqtt_wildcard": matches["matches"],
		"history_topics":        c_pluck(history["events"], "topic"),
		"agent_tool_names":      fsToolNames(tools["tools"]),
	}, nil
}

func fsDurableMailbox(client *IshClient, tmp string) (map[string]any, error) {
	mailbox, err := fsCreate(client, "events.mailbox.create", map[string]any{"path": filepath.Join(tmp, "mailbox.sqlite"), "max_queue_messages": 5})
	if err != nil {
		return nil, err
	}
	stats := func() (map[string]any, error) {
		return invoke(client, "events.mailbox.stats", map[string]any{"handle": mailbox})
	}
	before, err := stats()
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "events.mailbox.send", map[string]any{"handle": mailbox, "topic": "jobs", "payload": map[string]any{"n": 1}}); err != nil {
		return nil, err
	}
	after, err := stats()
	if err != nil {
		return nil, err
	}
	if err := c_close(client, mailbox); err != nil {
		return nil, err
	}
	return map[string]any{
		"empty_before_send":        before["is_empty"],
		"len":                      after["len"],
		"stats_is_empty":           after["is_empty"],
		"stats_len":                after["len"],
		"quota_max_queue_messages": c_field(after, "quota", "max_queue_messages"),
	}, nil
}

func fsAGUI(client *IshClient) (map[string]any, error) {
	event := map[string]any{"event_type": "token", "data": map[string]any{"delta": "hi"}, "timestamp": 1.5}
	validated, err := invoke(client, "agui.event.validate", event)
	if err != nil {
		return nil, err
	}
	sse, err := invoke(client, "agui.event.sse", event)
	if err != nil {
		return nil, err
	}
	stream, err := fsCreate(client, "agui.stream.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "agui.stream.emit", map[string]any{"handle": stream, "event_type": "status", "data": map[string]any{"run_id": "r1"}, "timestamp": 2.0}); err != nil {
		return nil, err
	}
	received, err := invoke(client, "agui.stream.receive", map[string]any{"handle": stream, "timeout_ms": 1000})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "agui.stream.close", map[string]any{"handle": stream}); err != nil {
		return nil, err
	}
	after, err := invoke(client, "agui.stream.receive", map[string]any{"handle": stream, "timeout_ms": 50})
	if err != nil {
		return nil, err
	}
	if err := c_close(client, stream); err != nil {
		return nil, err
	}
	return map[string]any{
		"validated":          validated,
		"sse":                sse["sse"],
		"received_status":    received["status"],
		"received_event":     received["event"],
		"after_close_status": after["status"],
	}, nil
}

func fsSearchPlan(client *IshClient) (map[string]any, error) {
	index, err := fsCreate(client, "bm25.create", map[string]any{"k1": 1.2, "b": 0.75})
	if err != nil {
		return nil, err
	}
	plan, err := fsCreate(client, "plan.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	for _, text := range []string{"rust ownership and borrowing", "python asyncio event loop"} {
		if _, err := invoke(client, "bm25.add", map[string]any{"handle": index, "text": text}); err != nil {
			return nil, err
		}
	}
	hits, err := invoke(client, "bm25.search", map[string]any{"handle": index, "query": "rust borrowing", "top_k": 1})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "plan.update", map[string]any{"handle": plan, "steps": []any{map[string]any{"id": "1", "title": "Inspect", "status": "completed"}}}); err != nil {
		return nil, err
	}
	numDocs, err := invoke(client, "bm25.num_docs", map[string]any{"handle": index})
	if err != nil {
		return nil, err
	}
	tokens, err := invoke(client, "bm25.tokenize", map[string]any{"handle": index, "text": "Rust Ownership"})
	if err != nil {
		return nil, err
	}
	markdown, err := invoke(client, "plan.markdown", map[string]any{"handle": plan})
	if err != nil {
		return nil, err
	}
	tools, err := invoke(client, "plan.agent_tools", map[string]any{"handle": plan})
	if err != nil {
		return nil, err
	}
	var topHit any
	if results := asSlice(hits["results"]); len(results) > 0 {
		topHit = asMap(results[0])["doc_id"]
	}
	result := map[string]any{
		"num_docs":        numDocs["num_docs"],
		"top_hit_doc_id":  topHit,
		"tokens":          tokens["tokens"],
		"plan_markdown":   markdown["markdown"],
		"plan_tool_names": fsToolNames(tools["tools"]),
	}
	if err := c_close(client, index); err != nil {
		return nil, err
	}
	if err := c_close(client, plan); err != nil {
		return nil, err
	}
	return result, nil
}

func fsPromptContextSubagent(client *IshClient) (map[string]any, error) {
	messages := []any{}
	for i := 0; i < 6; i++ {
		messages = append(messages, map[string]any{"role": "user", "content": []any{map[string]any{"type": "text", "text": fmt.Sprintf("m%d", i)}}})
	}
	compacted, err := c_invokeAny(client, "context.compact_messages", map[string]any{"messages": messages, "max_messages": 3, "keep_first": 1, "keep_last": 2})
	if err != nil {
		return nil, err
	}
	compactedMessages := compacted
	if list, ok := asMap(compacted)["messages"]; ok {
		compactedMessages = list
	}
	prompt, err := invoke(client, "prompt.assemble", map[string]any{"base_instructions": "Be brief."})
	if err != nil {
		return nil, err
	}
	depth, err := invoke(client, "subagent.guard.check", map[string]any{"target_agent": "child", "depth": 3, "chain": []any{"root", "a", "b"}, "max_depth": 2})
	if err != nil {
		return nil, err
	}
	cycle, err := invoke(client, "subagent.guard.check", map[string]any{"target_agent": "a", "depth": 1, "chain": []any{"root", "a"}, "max_depth": 5})
	if err != nil {
		return nil, err
	}
	normalized, err := invoke(client, "subagent.task.normalize", map[string]any{"arguments": map[string]any{"task": "do x"}, "standalone": true})
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"compacted_contents": c_pluck(compactedMessages, "content"),
		"prompt":             prompt["prompt"],
		"depth_check":        depth,
		"cycle_check":        cycle,
		"normalized_task":    normalized,
	}, nil
}

func fsAsyncJobs(client *IshClient, tmp string) (map[string]any, error) {
	path := filepath.Join(tmp, "jobs.sqlite")
	store, err := fsCreate(client, "async_jobs.create", map[string]any{"db_path": path})
	if err != nil {
		return nil, err
	}
	launched, err := invoke(client, "async_jobs.launch", map[string]any{"handle": store, "subagent_name": "worker", "prompt": "p"})
	if err != nil {
		return nil, err
	}
	job := asMap(launched["job"])
	jobID := job["job_id"]
	claimedOut, err := invoke(client, "async_jobs.claim", map[string]any{"handle": store, "worker_id": "w1", "lease_seconds": 30.0})
	if err != nil {
		return nil, err
	}
	claimed := asMap(claimedOut["job"])
	released, err := invoke(client, "async_jobs.release", map[string]any{"handle": store, "job_id": jobID, "worker_id": "w1",
		"claim_token": c_field(claimed, "claim", "token")})
	if err != nil {
		return nil, err
	}
	if err := c_close(client, store); err != nil {
		return nil, err
	}
	store, err = fsCreate(client, "async_jobs.create", map[string]any{"db_path": path})
	if err != nil {
		return nil, err
	}
	interrupted, err := invoke(client, "async_jobs.get", map[string]any{"handle": store, "job_id": jobID})
	if err != nil {
		return nil, err
	}
	reconciled, err := invoke(client, "async_jobs.reconcile", map[string]any{"handle": store, "job_id": jobID, "outcome": "completed",
		"detail": "settled out of band"})
	if err != nil {
		return nil, err
	}
	if err := c_close(client, store); err != nil {
		return nil, err
	}
	return map[string]any{
		"launched_status":     job["status"],
		"claimed_job_matches": claimed["job_id"] == jobID,
		"released":            released["released"],
		"reopened_status":     c_field(interrupted, "job", "status"),
		"reconciled_status":   c_field(reconciled, "job", "status"),
		"reconciled_is_job":   c_field(reconciled, "job", "job_id") == jobID,
	}, nil
}

func fsWebCodeTools(client *IshClient) (map[string]any, error) {
	web, err := invoke(client, "web.tools", map[string]any{})
	if err != nil {
		return nil, err
	}
	code, err := invoke(client, "sandbox.tools", map[string]any{"tool": "eval_code"})
	if err != nil {
		return nil, err
	}
	eval, err := invoke(client, "sandbox.eval_expression", map[string]any{"code": "1 + 2 * 3"})
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"web_tool_names":  fsToolNames(web["tools"]),
		"code_tool_names": fsToolNames(code["tools"]),
		"eval_output":     eval["output"],
	}, nil
}

func fsSideEffect(client *IshClient) (map[string]any, error) {
	// Rust drives the side effect through the SideEffect class over a Persistence: so does Go.
	storeObject, err := ish.NewPersistence(ish.PersistenceOptions{})
	if err != nil {
		return nil, err
	}
	defer storeObject.Close()
	store, err := core.HandleOf(storeObject)
	if err != nil {
		return nil, err
	}
	executed, lookedUp := []any{}, []any{}
	// lookup nil: no status lookup registered; a non-nil pointer (to nil: a confirmed miss) registers one.
	run := func(intentID, key, tier string, lookup *any) any {
		registered := []any{"charge"}
		probe := &c_sideEffectProbe{}
		if lookup != nil {
			registered = append(registered, "__ish_status_lookup")
			probe.lookup = *lookup
		}
		request := map[string]any{"handle": store, "intent_id": intentID, "step_id": "s1", "idempotency_key": key, "tool_name": "charge",
			"capability_tier": tier, "arguments": map[string]any{"amount": 5}, "registered_handlers": registered}
		result, err := c_sideEffectEntry(storeObject, request, probe)
		if err != nil {
			result = map[string]any{"error_code": c_code(err)}
		}
		for _, call := range probe.calls {
			if call.name == "__ish_status_lookup" {
				lookedUp = append(lookedUp, call.input)
			} else {
				executed = append(executed, call.input)
			}
		}
		return result
	}
	pending := func(intentID, key string) error {
		_, err := invoke(client, "persistence.intent.save", map[string]any{"handle": store, "intent": map[string]any{"intent_id": intentID,
			"step_id": "s1", "idempotency_key": key, "tool_name": "charge", "arguments": map[string]any{"amount": 5}, "capability_tier": "status_lookup",
			"status": "pending_intent", "created_at": 1, "updated_at": 1}})
		return err
	}
	first := run("i1", "k1", "stable_idempotency", nil)
	replay := run("i1", "k1", "stable_idempotency", nil)
	if err := pending("i2", "k2"); err != nil {
		return nil, err
	}
	found := run("i2-retry", "k2", "status_lookup", ref[any](map[string]any{"charged": "found"}))
	if err := pending("i3", "k3"); err != nil {
		return nil, err
	}
	missed := run("i3-retry", "k3", "status_lookup", ref[any](nil))
	if err := pending("i4", "k4"); err != nil {
		return nil, err
	}
	unregistered := run("i4-retry", "k4", "status_lookup", nil)
	// Rust closes the store by id here and again when the Persistence class drops: two handle.close requests, as here.
	if err := c_close(client, store); err != nil {
		return nil, err
	}
	return map[string]any{
		"first": first, "replay": replay, "lookup_found": found, "lookup_missed": missed,
		"lookup_unregistered": unregistered, "execute_inputs": executed, "lookup_inputs": lookedUp,
	}, nil
}

func fsGraphBuilder(client *IshClient) (map[string]any, error) {
	graph := map[string]any{
		"entry": "fetch", "max_steps": 5,
		"nodes": []any{
			map[string]any{"id": "fetch", "handler": "fetch", "kind": "step", "output_key": "page"},
			map[string]any{"id": "summarize", "handler": "summarize", "kind": "step", "requires_approval": true},
		},
		"edges": map[string]any{"fetch": []any{"summarize"}, "summarize": []any{"END"}},
	}
	built, err := b_buildGraph(client, graph)
	if err != nil {
		return nil, err
	}
	validated, err := invoke(client, "workflow.graph.validate", map[string]any{"handle": built, "registered_handlers": []any{"fetch", "summarize"}})
	if err != nil {
		return nil, err
	}
	if err := c_close(client, built); err != nil {
		return nil, err
	}
	return map[string]any{"graph": graph, "valid": validated["valid"], "node_count": validated["node_count"]}, nil
}

// fsDelegation is the facade_surface_delegation case (delegation_from_context / with_delegation in Python and
// TypeScript, AgentDelegation in C#, withDelegation in Java). The generated Go SDK exposes no delegation-context API,
// so the case fails here instead of the runner imitating one.
func fsDelegation() (map[string]any, error) {
	return nil, errUnsupported("delegation context (WithDelegation / DelegationFromContext)")
}
