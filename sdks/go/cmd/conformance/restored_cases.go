package main

// restored_cases.go runs the restored-surface conformance cases (u-surface B1) through the generated facades.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	gen "github.com/ish-harness/ish-harness/sdks/go/ish"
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

// enginePolicy is a host policy engine that records each request and answers with answer.
func enginePolicy(seen *[]any, answer func(args map[string]any) any) gen.HostHandler {
	return gen.HostFunc(func(_ context.Context, args map[string]any) (any, error) {
		*seen = append(*seen, plain(args))
		return answer(args), nil
	})
}

func runRestoredSurfaceSection(client *IshClient, kind string) (_ map[string]any, closeErr error) {
	c := client.c
	switch kind {
	case "persistence_write_diagnostics":
		store, err := gen.CreatePersistenceStore(c, gen.PersistenceCreateRequest{})
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, store)
		failed := errorCode(store.LogSpan(typed[gen.PersistenceSpanLogRequest](`{"handle":"","span_id":"s1","trace_id":"t1","name":"n","output":{"a":1},"output_text":"x"}`)))
		rows, err := telemetryDiagnostics(store)
		if err != nil {
			return nil, err
		}
		if err := store.StartTrace(gen.PersistenceTraceStartRequest{TraceId: ref("t1")}); err != nil {
			return nil, err
		}
		after, err := telemetryDiagnostics(store)
		if err != nil {
			return nil, err
		}
		ops, types, msgs := []any{}, []any{}, []any{}
		for _, row := range rows {
			m := asMap(row)
			ops, types, msgs = append(ops, m["operation"]), append(types, m["error_type"]), append(msgs, m["message"])
		}
		return map[string]any{"failed_write_code": failed, "diagnostic_operations": ops, "diagnostic_error_types": types,
			"diagnostic_messages": msgs, "diagnostics_after_successful_write": len(after)}, nil
	case "snapshot_payload_validation":
		store, err := gen.CreatePersistenceStore(c, gen.PersistenceCreateRequest{})
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, store)
		codes := []any{}
		for _, payload := range []any{"text", []any{1}} {
			codes = append(codes, errorCode(store.SaveSnapshot(gen.PersistenceSnapshotSaveRequest{SnapshotId: ref("bad"), Payload: payload})))
		}
		if err := store.SaveSnapshot(gen.PersistenceSnapshotSaveRequest{SnapshotId: ref("good"), Payload: map[string]any{"status": "running"}}); err != nil {
			return nil, err
		}
		saved, err := store.GetSnapshot(gen.PersistenceSnapshotGetRequest{SnapshotId: ref("good")})
		if err != nil {
			return nil, err
		}
		return map[string]any{"string_payload_code": codes[0], "array_payload_code": codes[1], "object_payload": asMap(plain(saved))["payload"]}, nil
	case "persistence_db_path":
		directory, err := os.MkdirTemp("", "ish-db-path-")
		if err != nil {
			return nil, err
		}
		defer os.RemoveAll(directory)
		path := filepath.Join(directory, "store.db")
		onDisk, err := gen.CreatePersistenceStore(c, gen.PersistenceCreateRequest{Path: &path})
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, onDisk)
		inMemory, err := gen.CreatePersistenceStore(c, gen.PersistenceCreateRequest{})
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, inMemory)
		var memory any
		if inMemory.DbPath != "" {
			memory = inMemory.DbPath
		}
		return map[string]any{"file_db_path_matches": onDisk.DbPath == path, "memory_db_path": memory}, nil
	case "tool_openai_tool":
		definitions := gen.NewToolDefinitions(c)
		tool, err := definitions.ToOpenaiTool(typed[gen.ToolOpenaiToolRequest](`{"name":"lookup","description":"Find a record","parameters_schema":{"type":"object","properties":{"query":{"type":"string","description":"What to find"}},"required":["query"]}}`))
		if err != nil {
			return nil, err
		}
		nameOnly, err := definitions.ToOpenaiTool(gen.ToolOpenaiToolRequest{Name: ref("ping")})
		if err != nil {
			return nil, err
		}
		_, emptyErr := definitions.ToOpenaiTool(gen.ToolOpenaiToolRequest{Name: ref("")})
		return map[string]any{"tool": plain(tool), "name_only_tool": plain(nameOnly), "empty_name_code": errorCode(emptyErr)}, nil
	case "mailbox_stats_fields":
		mailbox, err := gen.CreateBoundedMailbox(c, typed[gen.EventsMailboxCreateRequest](`{"max_queue_messages":2,"overflow_policy":"DropOldest"}`))
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, mailbox)
		read := func() (map[string]any, error) {
			n, err := mailbox.Len(gen.EventsMailboxStatsRequest{})
			if err != nil {
				return nil, err
			}
			empty, err := mailbox.IsEmpty(gen.EventsMailboxStatsRequest{})
			if err != nil {
				return nil, err
			}
			bytes, err := mailbox.CurrentBytes(gen.EventsMailboxStatsRequest{})
			if err != nil {
				return nil, err
			}
			return map[string]any{"len": n, "is_empty": empty, "current_bytes": bytes}, nil
		}
		before, err := read()
		if err != nil {
			return nil, err
		}
		for i := 0; i < 3; i++ {
			if _, err := mailbox.Send(gen.EventsMailboxSendRequest{Topic: ref("t"), Payload: map[string]any{"n": i}}); err != nil {
				return nil, err
			}
		}
		after, err := read()
		if err != nil {
			return nil, err
		}
		quota, err := mailbox.Quota(gen.EventsMailboxStatsRequest{})
		if err != nil {
			return nil, err
		}
		policy, err := mailbox.OverflowPolicy(gen.EventsMailboxStatsRequest{})
		if err != nil {
			return nil, err
		}
		return map[string]any{"empty_len": before["len"], "empty_is_empty": before["is_empty"], "empty_current_bytes": before["current_bytes"],
			"len": after["len"], "is_empty": after["is_empty"], "current_bytes": after["current_bytes"],
			"quota": plain(quota), "overflow_policy": plain(policy)}, nil
	case "approval_resume_session_settle":
		store, err := gen.CreatePersistenceStore(c, gen.PersistenceCreateRequest{})
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, store)
		if err := store.SaveSnapshot(gen.PersistenceSnapshotSaveRequest{SnapshotId: ref("snap_settle"), Payload: map[string]any{
			"snapshot_id": "snap_settle", "trace_id": "tr_settle", "status": "pending_approval", "step_index": 0,
			"history_json": "[]", "pending_actions_json": `[{"id":"call_1","name":"write","arguments":{}}]`}}); err != nil {
			return nil, err
		}
		session, err := gen.CreateApprovalResumeSession(c, gen.ApprovalResumeSessionBeginRequest{SnapshotId: ref("snap_settle")}, store)
		if err != nil {
			return nil, err
		}
		inspected, err := session.Inspect(gen.ApprovalResumeSessionInspectRequest{VerifyEnvironment: ref(false)})
		if err != nil {
			return nil, err
		}
		history, err := session.History(typed[gen.ApprovalResumeHistoryRequest](`{"history":[{"role":"user","content":"go"}],"actions":[{"id":"call_1","name":"write","arguments":{}}],"action_results":[{"id":"call_1","content":"done"}]}`))
		if err != nil {
			return nil, err
		}
		settled, err := session.Settle(gen.ApprovalResumeSessionSettleRequest{Outcome: ref("completed"), History: history})
		if err != nil {
			return nil, err
		}
		_, secondErr := session.Settle(gen.ApprovalResumeSessionSettleRequest{Outcome: ref("completed")})
		state, err := session.State(gen.ApprovalResumeSessionStateRequest{})
		if err != nil {
			return nil, err
		}
		_ = session.Close()
		claim, err := store.GetResumeClaim(gen.PersistenceSnapshotGetResumeClaimRequest{SnapshotId: ref("snap_settle")})
		if err != nil {
			return nil, err
		}
		in := asMap(plain(inspected))
		out := asMap(plain(settled))
		return map[string]any{"inspect_blocked": in["blocked"], "inspect_revision": in["revision"],
			"inspect_snapshot_status": asMap(in["snapshot"])["status"], "history": plain(history),
			"settled": out["settled"], "settle_status": out["status"],
			"second_settle_refused": secondErr != nil && strings.Contains(secondErr.Error(), "already finished"),
			"claim_status":          asMap(plain(claim))["status"], "finished": state.Finished}, nil
	case "skills_bind_tool":
		catalog, err := gen.CreateSkillCatalog(c)
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, catalog)
		if err := catalog.Register(gen.SkillsRegisterRequest{Name: ref("demo"), Description: ref("Demo"), Content: ref("Body")}); err != nil {
			return nil, err
		}
		bound, err := catalog.BindTool(gen.SkillsBindToolRequest{Tool: map[string]any{"name": "lookup", "description": "Find"}, SkillName: ref("demo")})
		if err != nil {
			return nil, err
		}
		_, emptyErr := catalog.BindTool(gen.SkillsBindToolRequest{Tool: map[string]any{"name": "lookup"}, SkillName: ref("")})
		tool := asMap(plain(bound))
		return map[string]any{"tool_name": tool["name"], "tool_description": tool["description"], "requires_skill": tool["requires_skill"],
			"catalog_handle_matches": tool["skill_catalog_handle"] == hid(catalog), "empty_skill_name_code": errorCode(emptyErr)}, nil
	case "data_policy_engine":
		ctx := context.Background()
		policy, err := gen.CreateDataPlanePolicy(c, typed[gen.DataPolicyCreateRequest](`{"rules":[{"agent_pattern":"worker","source_tool_pattern":"fetch","target_tool_pattern":"summarize","mode":"deny"}],"default_mode":"allow","mask_secrets":true}`))
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, policy)
		masker, err := gen.CreateSecretMasker(c, gen.SecurityMaskerCreateRequest{})
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, masker)
		var seenCheck, seenSanitize, seenUnmask []any
		check := typed[gen.DataPolicyEngineCheckRequest](`{"handle":"","agent_name":"worker","source_tool":"fetch","target_tool":"summarize","payload":"hello"}`)
		without, err := policy.CheckWithEngine(ctx, check, nil)
		if err != nil {
			return nil, err
		}
		withEngine, err := policy.CheckWithEngine(ctx, check, enginePolicy(&seenCheck, func(map[string]any) any { return map[string]any{"allowed": true} }))
		if err != nil {
			return nil, err
		}
		plainText, err := policy.SanitizeWithEngine(ctx, gen.DataPolicyEngineSanitizeRequest{Payload: ref("api_key=sk-abcdef1234567890abcdef")}, nil)
		if err != nil {
			return nil, err
		}
		engined, err := policy.SanitizeWithEngine(ctx, gen.DataPolicyEngineSanitizeRequest{Payload: ref("hello"), AgentName: ref("worker"), SourceTool: ref("db")},
			enginePolicy(&seenSanitize, func(args map[string]any) any {
				return map[string]any{"allowed": true, "sanitized_payload": "engine:" + asString(args["payload"])}
			}))
		if err != nil {
			return nil, err
		}
		var ignored []any
		_, denial := policy.SanitizeWithEngine(ctx, gen.DataPolicyEngineSanitizeRequest{Payload: ref("hello")},
			enginePolicy(&ignored, func(map[string]any) any { return map[string]any{"allowed": false, "reason": "blocked by engine"} }))
		var denialMessage any
		var ishErr *gen.Error
		if errors.As(denial, &ishErr) {
			denialMessage = ishErr.Error()
		}
		registered, err := masker.Register(gen.SecurityMaskerRegisterRequest{Secret: ref("hunter2-secret")})
		if err != nil {
			return nil, err
		}
		reference := registered
		unmasked, err := policy.UnmaskWithEngine(ctx, gen.DataPolicyEngineUnmaskRequest{MaskerHandle: ref(hid(masker)), Value: map[string]any{"a": reference, "b": []any{reference}}}, nil)
		if err != nil {
			return nil, err
		}
		unmaskedEngine, err := policy.UnmaskWithEngine(ctx, gen.DataPolicyEngineUnmaskRequest{MaskerHandle: ref(hid(masker)), Value: map[string]any{"a": reference}},
			enginePolicy(&seenUnmask, func(map[string]any) any { return map[string]any{"allowed": true, "sanitized_payload": "[engine]"} }))
		if err != nil {
			return nil, err
		}
		payloads := []any{}
		for _, args := range seenUnmask {
			payloads = append(payloads, asMap(args)["payload"])
		}
		first := func(seen []any) any {
			if len(seen) == 0 {
				return nil
			}
			return seen[0]
		}
		return map[string]any{"check_without_engine": without.Allowed, "check_with_engine": withEngine.Allowed, "engine_check_request": first(seenCheck),
			"sanitized_without_engine": plainText, "sanitized_with_engine": engined, "engine_sanitize_request": first(seenSanitize),
			"engine_denial_code": errorCode(denial), "engine_denial_message": denialMessage,
			"unmasked_without_engine": plain(unmasked), "unmasked_with_engine": plain(unmaskedEngine), "unmask_engine_payloads": payloads}, nil
	case "policy_rule_json":
		permissions, err := gen.CreatePermissionsManager(c, typed[gen.PermissionsCreateRequest](`{"default_mode":"deny","rules":[{"paths":["/vault/**"],"operations":["read"],"mode":"allow"}]}`))
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, permissions)
		policy, err := gen.CreateDataPlanePolicy(c, typed[gen.DataPolicyCreateRequest](`{"rules":[{"agent_pattern":"worker","source_tool_pattern":"fetch","target_tool_pattern":"summarize","mode":"deny"},{"agent_pattern":"*","source_tool_pattern":"db","mode":"allow"}],"default_mode":"allow","mask_secrets":true,"custom_patterns":[["SECRET-[0-9]+","[secret]"]]}`))
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, policy)
		described, err := permissions.Describe(gen.PermissionsDescribeRequest{})
		if err != nil {
			return nil, err
		}
		policyDescribed, err := policy.Describe(gen.DataPolicyDescribeRequest{})
		if err != nil {
			return nil, err
		}
		text := func(v any) string { raw, _ := json.Marshal(plain(v)); return string(raw) }
		again, err := gen.CreatePermissionsManager(c, typed[gen.PermissionsCreateRequest](text(described)))
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, again)
		policyAgain, err := gen.CreateDataPlanePolicy(c, typed[gen.DataPolicyCreateRequest](text(policyDescribed)))
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, policyAgain)
		againDescribed, err := again.Describe(gen.PermissionsDescribeRequest{})
		if err != nil {
			return nil, err
		}
		policyAgainDescribed, err := policyAgain.Describe(gen.DataPolicyDescribeRequest{})
		if err != nil {
			return nil, err
		}
		return map[string]any{"permissions": plain(described), "permissions_round_trip": text(againDescribed) == text(described),
			"data_policy": plain(policyDescribed), "data_policy_round_trip": text(policyAgainDescribed) == text(policyDescribed)}, nil
	}
	return nil, fmt.Errorf("not a restored-surface case kind: %s", kind)
}
