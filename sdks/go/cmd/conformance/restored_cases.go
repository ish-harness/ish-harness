package main

// restored_cases.go runs the restored-surface conformance cases (u-surface B1): every behaviour is one Rust operation
// (or a field of one); the data-policy engine operations run on the policy handle with a host policy engine.

import (
	"encoding/json"
	"fmt"
	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"os"
	"path/filepath"
	"reflect"
	"strings"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// typed decodes a JSON request literal into a generated request type.
func typed[T any](text string) T {
	var out T
	if err := json.Unmarshal([]byte(text), &out); err != nil {
		panic(fmt.Sprintf("bad request literal %s: %v", text, err))
	}
	return out
}

// plain is a generated value as plain JSON data.
func plain(v any) any {
	raw, err := json.Marshal(v)
	if err != nil {
		return nil
	}
	var out any
	_ = json.Unmarshal(raw, &out)
	return out
}

func runRestoredSurfaceSection(client *IshClient, kind string) (map[string]any, error) {
	create := func(op string, payload map[string]any) (string, error) {
		created, err := invoke(client, op, payload)
		if err != nil {
			return "", err
		}
		return c_handle(created), nil
	}
	codeOf := func(_ map[string]any, err error) any { return c_code(err) }
	switch kind {
	case "persistence_write_diagnostics":
		store, err := create("persistence.create", map[string]any{})
		if err != nil {
			return nil, err
		}
		failed := codeOf(invoke(client, "persistence.span.log", map[string]any{"handle": store, "span_id": "s1", "trace_id": "t1", "name": "n",
			"output": map[string]any{"a": 1}, "output_text": "x"}))
		telemetry := map[string]any{"handle": store, "action": "diagnostics"}
		before, err := invoke(client, "persistence.telemetry", telemetry)
		if err != nil {
			return nil, err
		}
		rows := before["diagnostics"]
		if _, err := invoke(client, "persistence.trace.start", map[string]any{"handle": store, "trace_id": "t1"}); err != nil {
			return nil, err
		}
		after, err := invoke(client, "persistence.telemetry", telemetry)
		if err != nil {
			return nil, err
		}
		if err := c_close(client, store); err != nil {
			return nil, err
		}
		return map[string]any{
			"failed_write_code":                  failed,
			"diagnostic_operations":              c_pluck(rows, "operation"),
			"diagnostic_error_types":             c_pluck(rows, "error_type"),
			"diagnostic_messages":                c_pluck(rows, "message"),
			"diagnostics_after_successful_write": len(asSlice(after["diagnostics"])),
		}, nil
	case "snapshot_payload_validation":
		store, err := create("persistence.create", map[string]any{})
		if err != nil {
			return nil, err
		}
		save := func(payload any) (map[string]any, error) {
			return invoke(client, "persistence.snapshot.save", map[string]any{"handle": store, "snapshot_id": "bad", "payload": payload})
		}
		stringCode := codeOf(save("text"))
		arrayCode := codeOf(save([]any{1}))
		if _, err := invoke(client, "persistence.snapshot.save", map[string]any{"handle": store, "snapshot_id": "good",
			"payload": map[string]any{"status": "running"}}); err != nil {
			return nil, err
		}
		saved, err := invoke(client, "persistence.snapshot.get", map[string]any{"handle": store, "snapshot_id": "good"})
		if err != nil {
			return nil, err
		}
		if err := c_close(client, store); err != nil {
			return nil, err
		}
		return map[string]any{"string_payload_code": stringCode, "array_payload_code": arrayCode, "object_payload": saved["payload"]}, nil
	case "persistence_db_path":
		directory, err := os.MkdirTemp("", "ish-db-path-")
		if err != nil {
			return nil, err
		}
		defer os.RemoveAll(directory)
		path := filepath.Join(directory, "store.db")
		onDisk, err := invoke(client, "persistence.create", map[string]any{"path": path})
		if err != nil {
			return nil, err
		}
		inMemory, err := invoke(client, "persistence.create", map[string]any{})
		if err != nil {
			return nil, err
		}
		for _, opened := range []map[string]any{onDisk, inMemory} {
			if _, err := invoke(client, "handle.close", map[string]any{"handle": opened["handle"]}); err != nil {
				return nil, err
			}
		}
		dbPath, isText := onDisk["db_path"].(string)
		return map[string]any{"file_db_path_matches": isText && dbPath == path, "memory_db_path": inMemory["db_path"]}, nil
	case "tool_openai_tool":
		tool := func(request map[string]any) (map[string]any, error) {
			return invoke(client, "tool.openai_tool", request)
		}
		described, err := tool(map[string]any{"name": "lookup", "description": "Find a record", "parameters_schema": map[string]any{
			"type": "object", "properties": map[string]any{"query": map[string]any{"type": "string", "description": "What to find"}},
			"required": []any{"query"}}})
		if err != nil {
			return nil, err
		}
		nameOnly, err := tool(map[string]any{"name": "ping"})
		if err != nil {
			return nil, err
		}
		return map[string]any{"tool": described["tool"], "name_only_tool": nameOnly["tool"],
			"empty_name_code": codeOf(tool(map[string]any{"name": ""}))}, nil
	case "mailbox_stats_fields":
		mailbox, err := create("events.mailbox.create", map[string]any{"max_queue_messages": 2, "overflow_policy": "drop_oldest"})
		if err != nil {
			return nil, err
		}
		stats := func() (map[string]any, error) {
			return invoke(client, "events.mailbox.stats", map[string]any{"handle": mailbox})
		}
		empty, err := stats()
		if err != nil {
			return nil, err
		}
		for index := 0; index < 3; index++ {
			if _, err := invoke(client, "events.mailbox.send", map[string]any{"handle": mailbox, "topic": "t", "payload": map[string]any{"n": index}}); err != nil {
				return nil, err
			}
		}
		full, err := stats()
		if err != nil {
			return nil, err
		}
		if err := c_close(client, mailbox); err != nil {
			return nil, err
		}
		return map[string]any{
			"empty_len": empty["len"], "empty_is_empty": empty["is_empty"], "empty_current_bytes": empty["current_bytes"],
			"len": full["len"], "is_empty": full["is_empty"], "current_bytes": full["current_bytes"],
			"quota": full["quota"], "overflow_policy": full["overflow_policy"],
		}, nil
	case "approval_resume_session_settle":
		store, err := create("persistence.create", map[string]any{})
		if err != nil {
			return nil, err
		}
		if _, err := invoke(client, "persistence.snapshot.save", map[string]any{"handle": store, "snapshot_id": "snap_settle", "payload": map[string]any{
			"snapshot_id": "snap_settle", "trace_id": "tr_settle", "status": "pending_approval", "step_index": 0,
			"history_json": "[]", "pending_actions_json": `[{"id":"call_1","name":"write","arguments":{}}]`}}); err != nil {
			return nil, err
		}
		session, err := create("approval.resume.session.begin", map[string]any{"persistence_handle": store, "snapshot_id": "snap_settle", "approved": true})
		if err != nil {
			return nil, err
		}
		inspected, err := invoke(client, "approval.resume.session.inspect", map[string]any{"handle": session, "verify_environment": false})
		if err != nil {
			return nil, err
		}
		resumed, err := invoke(client, "approval.resume.history", map[string]any{
			"history":        []any{map[string]any{"role": "user", "content": []any{map[string]any{"type": "text", "text": "go"}}}},
			"actions":        []any{map[string]any{"id": "call_1", "name": "write", "arguments": map[string]any{}}},
			"action_results": []any{map[string]any{"id": "call_1", "content": "done"}}})
		if err != nil {
			return nil, err
		}
		history := resumed["history"]
		settled, err := invoke(client, "approval.resume.session.settle", map[string]any{"handle": session, "outcome": "completed", "history": history})
		if err != nil {
			return nil, err
		}
		_, secondErr := invoke(client, "approval.resume.session.settle", map[string]any{"handle": session, "outcome": "completed"})
		state, err := invoke(client, "approval.resume.session.state", map[string]any{"handle": session})
		if err != nil {
			return nil, err
		}
		if err := c_close(client, session); err != nil {
			return nil, err
		}
		claim, err := invoke(client, "persistence.snapshot.get_resume_claim", map[string]any{"handle": store, "snapshot_id": "snap_settle"})
		if err != nil {
			return nil, err
		}
		if err := c_close(client, store); err != nil {
			return nil, err
		}
		return map[string]any{
			"inspect_blocked": inspected["blocked"], "inspect_revision": inspected["revision"],
			"inspect_snapshot_status": c_field(inspected, "snapshot", "status"), "history": history,
			"settled": settled["settled"], "settle_status": settled["status"],
			"second_settle_refused": secondErr != nil && strings.Contains(secondErr.Error(), "already finished"),
			"claim_status":          c_field(claim, "claim", "status"), "finished": state["finished"],
		}, nil
	case "skills_bind_tool":
		catalog, err := create("skills.create", map[string]any{})
		if err != nil {
			return nil, err
		}
		if _, err := invoke(client, "skills.register", map[string]any{"handle": catalog, "name": "demo", "description": "Demo", "content": "Body"}); err != nil {
			return nil, err
		}
		boundOut, err := invoke(client, "skills.bind_tool", map[string]any{"handle": catalog, "tool": map[string]any{"name": "lookup", "description": "Find"},
			"skill_name": "demo"})
		if err != nil {
			return nil, err
		}
		bound := asMap(boundOut["tool"])
		empty := codeOf(invoke(client, "skills.bind_tool", map[string]any{"handle": catalog, "tool": map[string]any{"name": "lookup"}, "skill_name": ""}))
		if err := c_close(client, catalog); err != nil {
			return nil, err
		}
		boundHandle, isText := bound["skill_catalog_handle"].(string)
		return map[string]any{
			"tool_name": bound["name"], "tool_description": bound["description"], "requires_skill": bound["requires_skill"],
			"catalog_handle_matches": isText && boundHandle == catalog, "empty_skill_name_code": empty,
		}, nil
	case "data_policy_engine":
		return restoredDataPolicyEngine(client, create)
	case "policy_rule_json":
		permissions, err := create("permissions.create", map[string]any{"default_mode": "deny",
			"rules": []any{map[string]any{"paths": []any{"/vault/**"}, "operations": []any{"read"}, "mode": "allow"}}})
		if err != nil {
			return nil, err
		}
		policy, err := create("data_policy.create", map[string]any{"rules": []any{
			map[string]any{"agent_pattern": "worker", "source_tool_pattern": "fetch", "target_tool_pattern": "summarize", "mode": "deny"},
			map[string]any{"agent_pattern": "*", "source_tool_pattern": "db", "mode": "allow"}},
			"default_mode": "allow", "mask_secrets": true, "custom_patterns": []any{[]any{"SECRET-[0-9]+", "[secret]"}}})
		if err != nil {
			return nil, err
		}
		described, err := invoke(client, "permissions.describe", map[string]any{"handle": permissions})
		if err != nil {
			return nil, err
		}
		policyDescribed, err := invoke(client, "data_policy.describe", map[string]any{"handle": policy})
		if err != nil {
			return nil, err
		}
		again, err := create("permissions.create", cloneMap(described))
		if err != nil {
			return nil, err
		}
		policyAgain, err := create("data_policy.create", cloneMap(policyDescribed))
		if err != nil {
			return nil, err
		}
		againDescribed, err := invoke(client, "permissions.describe", map[string]any{"handle": again})
		if err != nil {
			return nil, err
		}
		policyAgainDescribed, err := invoke(client, "data_policy.describe", map[string]any{"handle": policyAgain})
		if err != nil {
			return nil, err
		}
		for _, handle := range []string{permissions, policy, again, policyAgain} {
			if err := c_close(client, handle); err != nil {
				return nil, err
			}
		}
		return map[string]any{
			"permissions": described, "permissions_round_trip": reflect.DeepEqual(againDescribed, described),
			"data_policy": policyDescribed, "data_policy_round_trip": reflect.DeepEqual(policyAgainDescribed, policyDescribed),
		}, nil
	}
	return nil, fmt.Errorf("not a restored-surface case kind: %s", kind)
}

// restoredDataPolicyEngine is the data_policy_engine case: check, sanitize and unmask with and without a host engine.
func restoredDataPolicyEngine(client *IshClient, create func(string, map[string]any) (string, error)) (map[string]any, error) {
	// Rust makes the policy and the masker, then drives check, sanitize and unmask through the DataPolicy class
	// (with and without a host engine): so does Go.
	target := "summarize"
	policy, err := ish.NewDataPolicy(ish.DataPolicyOptions{
		Rules:       []types.RegisterAccessRule{{AgentPattern: ptr("worker"), SourceToolPattern: ptr("fetch"), TargetToolPattern: &target, Mode: ptr("deny")}},
		DefaultMode: new("allow"), MaskSecrets: true,
	})
	if err != nil {
		return nil, err
	}
	policyHandle, err := core.HandleOf(policy)
	if err != nil {
		return nil, err
	}
	defer policy.Close()
	maskerObject, err := ish.NewSecretMasker(ish.SecretMaskerOptions{})
	if err != nil {
		return nil, err
	}
	maskerClosed := false
	defer func() {
		if !maskerClosed {
			_ = maskerObject.Close()
		}
	}()
	masker, err := core.HandleOf(maskerObject)
	if err != nil {
		return nil, err
	}
	probe := func(answer func(map[string]any) any) *c_engineProbe { return &c_engineProbe{answer: answer} }
	engineOf := func(engine *c_engineProbe) func(map[string]any, *ish.Cancellation) (any, error) {
		if engine == nil {
			return nil
		}
		return func(args map[string]any, cancellation *ish.Cancellation) (any, error) {
			return engine.handler()("engine", args, cancellation)
		}
	}
	check := func(engine *c_engineProbe) (map[string]any, error) {
		return c_map(policy.CheckWith("fetch", "summarize", types.DataPolicyEngineCheckRequest{AgentName: new("worker"), Payload: "hello", Engine: engineOf(engine)}))
	}
	sanitize := func(payload string, agent, source *string, engine *c_engineProbe) (map[string]any, error) {
		sanitized, err := policy.SanitizeWith(payload, types.DataPolicyEngineSanitizeRequest{AgentName: agent, SourceTool: source, Engine: engineOf(engine)})
		if err != nil {
			return nil, err
		}
		return map[string]any{"sanitized": sanitized}, nil
	}
	unmask := func(value any, engine *c_engineProbe) (map[string]any, error) {
		unmasked, err := policy.UnmaskWith(maskerObject, types.DataPolicyEngineUnmaskRequest{Value: value, Engine: engineOf(engine)})
		if err != nil {
			return nil, err
		}
		return map[string]any{"value": unmasked}, nil
	}
	without, err := check(nil)
	if err != nil {
		return nil, err
	}
	allow := probe(func(map[string]any) any { return map[string]any{"allowed": true} })
	withAllow, err := check(allow)
	if err != nil {
		return nil, err
	}
	plainSanitized, err := sanitize("api_key=sk-abcdef1234567890abcdef", nil, nil, nil)
	if err != nil {
		return nil, err
	}
	rewrite := probe(func(args map[string]any) any {
		return map[string]any{"allowed": true, "sanitized_payload": "engine:" + asString(args["payload"])}
	})
	engined, err := sanitize("hello", new("worker"), new("db"), rewrite)
	if err != nil {
		return nil, err
	}
	deny := probe(func(map[string]any) any { return map[string]any{"allowed": false, "reason": "blocked by engine"} })
	_, denial := sanitize("hello", nil, nil, deny)
	registered, err := invoke(client, "security.masker.register", map[string]any{"handle": masker, "secret": "hunter2-secret"})
	if err != nil {
		return nil, err
	}
	reference := registered["reference"]
	unmasked, err := unmask(map[string]any{"a": reference, "b": []any{reference}}, nil)
	if err != nil {
		return nil, err
	}
	replace := probe(func(map[string]any) any { return map[string]any{"allowed": true, "sanitized_payload": "[engine]"} })
	unmaskedEngine, err := unmask(map[string]any{"a": reference}, replace)
	if err != nil {
		return nil, err
	}
	forged := map[string]any{"token": "[SECRET:forged]"}
	unmaskedOpaque, err := policy.UnmaskWith(maskerObject, types.DataPolicyEngineUnmaskRequest{Value: forged, FailClosed: true, OpaquePaths: [][]any{{"token"}}})
	if err != nil {
		return nil, err
	}
	// The masker and the policy are each closed by id here (one handle.close each); the policy class then closes again
	// when it drops (deferred): the masker once, the policy twice, as every other runner.
	maskerClosed = true
	if err := c_close(client, masker); err != nil {
		return nil, err
	}
	if err := c_close(client, policyHandle); err != nil {
		return nil, err
	}
	unmaskPayloads := []any{}
	replace.mu.Lock()
	for _, args := range replace.seen {
		unmaskPayloads = append(unmaskPayloads, asMap(args)["payload"])
	}
	replace.mu.Unlock()
	var denialMessage any
	if denial != nil {
		denialMessage = denial.Error()
	}
	return map[string]any{
		"check_without_engine": without["allowed"], "check_with_engine": withAllow["allowed"],
		"engine_check_request":     allow.c_first(),
		"sanitized_without_engine": plainSanitized["sanitized"], "sanitized_with_engine": engined["sanitized"],
		"engine_sanitize_request": rewrite.c_first(),
		"engine_denial_code":      c_code(denial),
		"engine_denial_message":   denialMessage,
		"unmasked_without_engine": unmasked["value"], "unmasked_with_engine": unmaskedEngine["value"],
		"unmask_engine_payloads": unmaskPayloads,
		"unmasked_opaque":        unmaskedOpaque,
	}, nil
}
