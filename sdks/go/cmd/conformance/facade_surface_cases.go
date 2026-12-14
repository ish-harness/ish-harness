package main

// facade_surface_cases.go runs the facade_surface_* conformance cases: the generated facades of
// sdks/c/abi/facades.json answering from Rust, with the same class and method names in every SDK.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"

	gen "github.com/ish-harness/ish-harness/sdks/go/ish"
)

// fsReq decodes a request literal into the generated request type.
func fsReq[T any](js string) T {
	var v T
	if err := json.Unmarshal([]byte(js), &v); err != nil {
		panic(fmt.Sprintf("bad facade request %s: %v", js, err))
	}
	return v
}

// fsJSON is a value as plain JSON data (maps, slices, numbers).
func fsJSON(v any) any {
	if raw, ok := v.(json.RawMessage); ok {
		var out any
		_ = json.Unmarshal(raw, &out)
		return out
	}
	raw, err := json.Marshal(v)
	if err != nil {
		return nil
	}
	var out any
	_ = json.Unmarshal(raw, &out)
	return out
}

func fsCode(err error) any {
	var e *gen.Error
	if errors.As(err, &e) {
		return e.Code
	}
	return nil
}

func fsToolNames(tools []map[string]any) []string {
	names := []string{}
	for _, tool := range tools {
		names = append(names, fmt.Sprint(tool["name"]))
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
	c := client.c
	switch kind {
	case "facade_surface_guardrail_cycle":
		return fsGuardrailCycle(c)
	case "facade_surface_tables":
		return fsTables(c, tmp)
	case "facade_surface_scratchpad":
		return fsScratchpad(c)
	case "facade_surface_security":
		return fsSecurity(c)
	case "facade_surface_event_bus":
		return fsEventBus(c)
	case "facade_surface_durable_mailbox":
		return fsDurableMailbox(c, tmp)
	case "facade_surface_agui":
		return fsAGUI(c)
	case "facade_surface_search_plan":
		return fsSearchPlan(c)
	case "facade_surface_prompt_context_subagent":
		return fsPromptContextSubagent(c)
	case "facade_surface_async_jobs":
		return fsAsyncJobs(c, tmp)
	case "facade_surface_web_code_tools":
		return fsWebCodeTools(c)
	case "facade_surface_side_effect":
		return fsSideEffect(c)
	case "facade_surface_graph_builder":
		return fsGraphBuilder(c)
	case "facade_surface_delegation":
		return fsDelegation()
	}
	return nil, fmt.Errorf("not a facade surface case kind: %s", kind)
}

func fsGuardrailCycle(c gen.Client) (_ map[string]any, closeErr error) {
	guard, err := gen.CreateGuardrailChecker(c, fsReq[gen.GuardrailCreateRequest](`{"denied_commands":["rm -rf"],"blocked_keywords":["forbidden"]}`))
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, guard)
	detector, err := gen.CreateCycleDetector(c, fsReq[gen.CycleDetectorCreateRequest](`{"max_repeated_calls":2,"window_size":4}`))
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, detector)
	recorded := []bool{}
	for i := 0; i < 3; i++ {
		r, err := detector.Record(fsReq[gen.CycleDetectorRecordRequest](`{"tool_name":"search","payload_hash":"h1"}`))
		if err != nil {
			return nil, err
		}
		recorded = append(recorded, r.Cycle)
	}
	for i := 0; i < 3; i++ {
		if _, err := detector.RecordEvent(fsReq[gen.CycleDetectorRecordEventRequest](`{"tool_name":"search","payload_json":"{\"a\": 1}"}`)); err != nil {
			return nil, err
		}
	}
	history, err := detector.History(gen.CycleDetectorHistoryRequest{})
	if err != nil {
		return nil, err
	}
	first, err := guard.Check(fsReq[gen.GuardrailCheckRequest](`{"payload":"please run rm -rf /"}`))
	if err != nil {
		return nil, err
	}
	both, err := guard.CheckAll(gen.GuardrailCheckAllRequest{Handles: []string{hid(guard)}, Stage: ref(fsReq[gen.GuardrailCheckAllRequestStage](`"tool_input"`)), Payload: ref("a forbidden word")})
	if err != nil {
		return nil, err
	}
	clean, err := guard.Check(fsReq[gen.GuardrailCheckRequest](`{"payload":"hello"}`))
	if err != nil {
		return nil, err
	}
	tools, counts := []any{}, []any{}
	for _, entry := range fsJSON(history).([]any) {
		m := entry.(map[string]any)
		tools, counts = append(tools, m["tool_name"]), append(counts, m["count"])
	}
	return map[string]any{
		"clean_violation":          fsJSON(clean),
		"record_cycles":            recorded,
		"denied_violation_type":    fsJSON(first).(map[string]any)["type"],
		"check_all_stage":          both.Stage,
		"check_all_violation_type": both.ViolationType,
		"cycle_tools":              tools,
		"cycle_counts":             counts,
	}, nil
}

func fsTables(c gen.Client, tmp string) (_ map[string]any, closeErr error) {
	objects, err := gen.CreateObjectTable(c, gen.DataObjectCreateRequest{})
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, objects)
	blobs, err := gen.CreateBlobTable(c, gen.DataBlobCreateRequest{Directory: ref(filepath.Join(tmp, "blobs"))})
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, blobs)
	reference, err := objects.Store(fsReq[gen.DataObjectStoreRequest](`{"text":"object payload"}`))
	if err != nil {
		return nil, err
	}
	refJS, _ := json.Marshal(map[string]string{"reference": reference})
	text, err := objects.GetString(fsReq[gen.DataObjectGetStrRequest](string(refJS)))
	if err != nil {
		return nil, err
	}
	objectLen, err := objects.Len(gen.DataObjectLenRequest{})
	if err != nil {
		return nil, err
	}
	contains, err := objects.Contains(fsReq[gen.DataObjectContainsRequest](string(refJS)))
	if err != nil {
		return nil, err
	}
	deleted, err := objects.Delete(fsReq[gen.DataObjectDeleteRequest](string(refJS)))
	if err != nil {
		return nil, err
	}
	lenAfter, err := objects.Len(gen.DataObjectLenRequest{})
	if err != nil {
		return nil, err
	}
	blob, err := blobs.Store(fsReq[gen.DataBlobStoreRequest](`{"text":"blob payload","mime_type":"text/plain","filename":"b.txt"}`))
	if err != nil {
		return nil, err
	}
	blobJS, _ := json.Marshal(map[string]string{"reference": blob.Reference})
	metadata, err := blobs.Metadata(fsReq[gen.DataBlobMetadataRequest](string(blobJS)))
	if err != nil {
		return nil, err
	}
	blobLen, err := blobs.Len(gen.DataBlobLenRequest{})
	if err != nil {
		return nil, err
	}
	blobEmpty, err := blobs.IsEmpty(gen.DataBlobLenRequest{})
	if err != nil {
		return nil, err
	}
	blobContains, err := blobs.Contains(fsReq[gen.DataBlobContainsRequest](string(blobJS)))
	if err != nil {
		return nil, err
	}
	path, err := blobs.GetPath(fsReq[gen.DataBlobPathRequest](string(blobJS)))
	if err != nil {
		return nil, err
	}
	pathExists := false
	if path != nil {
		_, statErr := os.Stat(*path)
		pathExists = statErr == nil
	}
	if err := blobs.Clear(gen.DataBlobClearRequest{}); err != nil {
		return nil, err
	}
	emptyAfter, err := blobs.IsEmpty(gen.DataBlobLenRequest{})
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"object_text":               fsJSON(text),
		"object_len":                objectLen,
		"object_contains":           contains,
		"object_deleted":            deleted,
		"object_len_after_delete":   lenAfter,
		"blob_mime_type":            fsJSON(metadata).(map[string]any)["mime_type"],
		"blob_len":                  blobLen,
		"blob_is_empty":             blobEmpty,
		"blob_contains":             fsJSON(blobContains),
		"blob_path_exists":          pathExists,
		"blob_is_empty_after_clear": emptyAfter,
	}, nil
}

func fsScratchpad(c gen.Client) (_ map[string]any, closeErr error) {
	pad, err := gen.CreateScratchpad(c, fsReq[gen.ScratchpadCreateRequest](`{"node_id":"node-a"}`))
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, pad)
	if err := pad.Set(fsReq[gen.ScratchpadSetRequest](`{"key":"k","value":"local","timestamp":1.0}`)); err != nil {
		return nil, err
	}
	merged, err := pad.Merge(fsReq[gen.ScratchpadMergeRequest](`{"entries":{"k":{"value":"remote","timestamp":2.0},"j":{"value":"new","timestamp":1.0}}}`))
	if err != nil {
		return nil, err
	}
	exported, err := pad.Export(gen.ScratchpadExportRequest{})
	if err != nil {
		return nil, err
	}
	k, err := pad.Get(fsReq[gen.ScratchpadGetRequest](`{"key":"k"}`))
	if err != nil {
		return nil, err
	}
	j, err := pad.Get(fsReq[gen.ScratchpadGetRequest](`{"key":"j"}`))
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"merged":    merged.Merged,
		"k":         fsJSON(k),
		"j":         fsJSON(j),
		"j_node_id": fsJSON(exported).(map[string]any)["j"].(map[string]any)["node_id"],
	}, nil
}

func fsSecurity(c gen.Client) (_ map[string]any, closeErr error) {
	masker, err := gen.CreateSecretMasker(c, fsReq[gen.SecurityMaskerCreateRequest](`{"known_secrets":["sk-live-12345"],"session_id":"s1","tenant_id":"t1","default_ttl_secs":60.0}`))
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, masker)
	client := gen.NewSecurityClient(c)
	masked, err := masker.Mask(fsReq[gen.SecurityMaskerMaskRequest](`{"text":"key sk-live-12345"}`))
	if err != nil {
		return nil, err
	}
	var resolveCode any
	if _, err := masker.ResolveSecretReference(fsReq[gen.SecurityMaskerResolveRequest](`{"token":"[SECRET:forged]","principal":"p","target_tool":"t","argument_path":"$.k"}`)); err != nil {
		resolveCode = fsCode(err)
	}
	session, err := masker.SessionId(gen.SecurityMaskerInfoRequest{})
	if err != nil {
		return nil, err
	}
	tenant, err := masker.TenantId(gen.SecurityMaskerInfoRequest{})
	if err != nil {
		return nil, err
	}
	sanitized, err := client.Sanitize(fsReq[gen.SecuritySanitizeRequest](`{"payload":"email bob@example.com key AKIAIOSFODNN7EXAMPLE"}`))
	if err != nil {
		return nil, err
	}
	allowed, err := client.CheckDomain(fsReq[gen.SecurityCheckDomainRequest](`{"url":"https://api.example.com/x","allowed_domains":["api.example.com"]}`))
	if err != nil {
		return nil, err
	}
	refused, err := client.CheckDomain(fsReq[gen.SecurityCheckDomainRequest](`{"url":"https://evil.test/x","allowed_domains":["api.example.com"]}`))
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"masked_hides_secret":  !containsText(masked, "sk-live-12345"),
		"session_id":           session,
		"tenant_id":            tenant,
		"resolve_refusal_code": resolveCode,
		"sanitized":            sanitized,
		"domain_allowed":       allowed,
		"domain_refused":       refused,
	}, nil
}

func containsText(s, sub string) bool {
	for i := 0; i+len(sub) <= len(s); i++ {
		if s[i:i+len(sub)] == sub {
			return true
		}
	}
	return false
}

func fsEventBus(c gen.Client) (_ map[string]any, closeErr error) {
	bus, err := gen.CreateEventBus(c, fsReq[gen.EventsCreateRequest](`{"grammar":"mqtt","diagnostic_capacity":2}`))
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, bus)
	sub, err := bus.Subscribe(fsReq[gen.EventsSubscribeRequest](`{"pattern":"tasks.+"}`))
	if err != nil {
		return nil, err
	}
	subJS, _ := json.Marshal(*sub)
	empty, err := bus.Poll(fsReq[gen.EventsPollRequest](`{"subscription":` + string(subJS) + `,"limit":10,"wait_ms":20}`))
	if err != nil {
		return nil, err
	}
	for _, js := range []string{`{"topic":"tasks.ready","payload":{"n":1},"source":"conformance"}`, `{"topic":"other.ready","payload":{"n":2},"source":"conformance"}`} {
		if _, err := bus.Publish(fsReq[gen.EventsPublishRequest](js)); err != nil {
			return nil, err
		}
	}
	polled, err := bus.Poll(fsReq[gen.EventsPollRequest](`{"subscription":` + string(subJS) + `,"limit":10,"wait_ms":1000}`))
	if err != nil {
		return nil, err
	}
	matches, err := bus.MatchesTopic(fsReq[gen.EventsMatchesTopicRequest](`{"topic":"tasks.ready.now","pattern":"tasks.#"}`))
	if err != nil {
		return nil, err
	}
	history, err := bus.History(gen.EventsHistoryRequest{})
	if err != nil {
		return nil, err
	}
	topics := []any{}
	for _, event := range fsJSON(history).([]any) {
		topics = append(topics, event.(map[string]any)["topic"])
	}
	tools, err := bus.AgentTools(fsReq[gen.EventsAgentToolsRequest](`{"agent_name":"a1"}`))
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"topic_grammar":         fsJSON(bus.TopicGrammar),
		"empty_poll_count":      len(empty.Messages),
		"polled_messages":       polled.Messages,
		"polled_lagged":         polled.Lagged,
		"matches_mqtt_wildcard": matches,
		"history_topics":        topics,
		"agent_tool_names":      fsToolNames(tools),
	}, nil
}

func fsDurableMailbox(c gen.Client, tmp string) (_ map[string]any, closeErr error) {
	path, _ := json.Marshal(filepath.Join(tmp, "mailbox.sqlite"))
	mailbox, err := gen.CreateDurableMailbox(c, fsReq[gen.EventsDurableMailboxOpenRequest](`{"path":`+string(path)+`,"max_queue_messages":5}`))
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, mailbox)
	empty, err := mailbox.IsEmpty(gen.EventsDurableMailboxStatsRequest{})
	if err != nil {
		return nil, err
	}
	if _, err := mailbox.Send(fsReq[gen.EventsDurableMailboxSendRequest](`{"topic":"jobs","payload":{"n":1}}`)); err != nil {
		return nil, err
	}
	stats, err := mailbox.Stats(gen.EventsDurableMailboxStatsRequest{})
	if err != nil {
		return nil, err
	}
	length, err := mailbox.Len(gen.EventsDurableMailboxStatsRequest{})
	if err != nil {
		return nil, err
	}
	quota, err := mailbox.Quota(gen.EventsDurableMailboxStatsRequest{})
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"empty_before_send":        empty,
		"len":                      length,
		"stats_is_empty":           stats.IsEmpty,
		"stats_len":                stats.Len,
		"quota_max_queue_messages": fsJSON(quota).(map[string]any)["max_queue_messages"],
	}, nil
}

func fsAGUI(c gen.Client) (_ map[string]any, closeErr error) {
	event := gen.NewAGUIEvent(c, fsReq[gen.AguiEventValidateRequestEventType](`"token"`), map[string]any{"delta": "hi"}, ref(1.5))
	stream, err := gen.CreateAGUIStream(c)
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, stream)
	if _, err := stream.Emit(fsReq[gen.AguiStreamEmitRequest](`{"event_type":"status","data":{"run_id":"r1"},"timestamp":2.0}`)); err != nil {
		return nil, err
	}
	received, err := stream.Receive(fsReq[gen.AguiStreamReceiveRequest](`{"timeout_ms":1000}`))
	if err != nil {
		return nil, err
	}
	if _, err := stream.CloseStream(gen.AguiStreamCloseRequest{}); err != nil {
		return nil, err
	}
	after, err := stream.Receive(fsReq[gen.AguiStreamReceiveRequest](`{"timeout_ms":50}`))
	if err != nil {
		return nil, err
	}
	validated, err := event.Validate(gen.AguiEventValidateRequest{})
	if err != nil {
		return nil, err
	}
	sse, err := event.ToSse(gen.AguiEventSseRequest{})
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"validated":          fsJSON(validated),
		"sse":                fsJSON(sse),
		"received_status":    fsJSON(received.Status),
		"received_event":     fsJSON(received.Event),
		"after_close_status": fsJSON(after.Status),
	}, nil
}

func fsSearchPlan(c gen.Client) (_ map[string]any, closeErr error) {
	index, err := gen.CreateBM25Index(c, fsReq[gen.Bm25CreateRequest](`{"k1":1.2,"b":0.75}`))
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, index)
	plan, err := gen.CreatePlan(c)
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, plan)
	for _, text := range []string{"rust ownership and borrowing", "python asyncio event loop"} {
		js, _ := json.Marshal(map[string]string{"text": text})
		if _, err := index.AddDocument(fsReq[gen.Bm25AddRequest](string(js))); err != nil {
			return nil, err
		}
	}
	hits, err := index.Search(fsReq[gen.Bm25SearchRequest](`{"query":"rust borrowing","top_k":1}`))
	if err != nil {
		return nil, err
	}
	if _, err := plan.UpdateSteps(fsReq[gen.PlanUpdateRequest](`{"steps":[{"id":"1","title":"Inspect","status":"completed"}]}`)); err != nil {
		return nil, err
	}
	numDocs, err := index.NumDocs(gen.Bm25NumDocsRequest{})
	if err != nil {
		return nil, err
	}
	tokens, err := index.Tokenize(fsReq[gen.Bm25TokenizeRequest](`{"text":"Rust Ownership"}`))
	if err != nil {
		return nil, err
	}
	markdown, err := plan.ToMarkdown(gen.PlanMarkdownRequest{})
	if err != nil {
		return nil, err
	}
	tools, err := plan.AgentTools(gen.PlanAgentToolsRequest{})
	if err != nil {
		return nil, err
	}
	names := []string{}
	for _, tool := range tools {
		names = append(names, tool.Name)
	}
	sort.Strings(names)
	return map[string]any{
		"num_docs":        numDocs,
		"top_hit_doc_id":  hits[0].DocId,
		"tokens":          tokens,
		"plan_markdown":   markdown,
		"plan_tool_names": names,
	}, nil
}

func fsPromptContextSubagent(c gen.Client) (map[string]any, error) {
	messages := []map[string]any{}
	for i := 0; i < 6; i++ {
		messages = append(messages, map[string]any{"role": "user", "content": fmt.Sprintf("m%d", i)})
	}
	js, _ := json.Marshal(map[string]any{"messages": messages, "max_messages": 3, "keep_first": 1, "keep_last": 2})
	compacted, err := gen.NewContextCompactor(c).Compact(fsReq[gen.ContextCompactMessagesRequest](string(js)))
	if err != nil {
		return nil, err
	}
	compactedData := fsJSON(*compacted)
	if m, ok := compactedData.(map[string]any); ok {
		compactedData = m["messages"]
	}
	contents := []any{}
	for _, message := range compactedData.([]any) {
		contents = append(contents, message.(map[string]any)["content"])
	}
	prompt, err := gen.NewPromptAssembler(c).Assemble(fsReq[gen.PromptAssembleRequest](`{"base_instructions":"Be brief."}`))
	if err != nil {
		return nil, err
	}
	support := gen.NewSubagentSupport(c)
	depth, err := support.CheckRecursion(fsReq[gen.SubagentGuardCheckRequest](`{"target_agent":"child","depth":3,"chain":["root","a","b"],"max_depth":2}`))
	if err != nil {
		return nil, err
	}
	cycle, err := support.CheckRecursion(fsReq[gen.SubagentGuardCheckRequest](`{"target_agent":"a","depth":1,"chain":["root","a"],"max_depth":5}`))
	if err != nil {
		return nil, err
	}
	normalized, err := support.NormalizeTask(fsReq[gen.SubagentTaskNormalizeRequest](`{"arguments":{"task":"do x"},"standalone":true}`))
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"compacted_contents": contents,
		"prompt":             prompt,
		"depth_check":        fsJSON(depth),
		"cycle_check":        fsJSON(cycle),
		"normalized_task":    fsJSON(normalized),
	}, nil
}

func fsAsyncJobs(c gen.Client, tmp string) (_ map[string]any, closeErr error) {
	path := filepath.Join(tmp, "jobs.sqlite")
	store, err := gen.CreateAsyncJobStore(c, gen.AsyncJobsCreateRequest{DbPath: ref(path)})
	if err != nil {
		return nil, err
	}
	job, err := store.Launch(fsReq[gen.AsyncJobsLaunchRequest](`{"subagent_name":"worker","prompt":"p"}`))
	if err != nil {
		store.Close()
		return nil, err
	}
	jobData := fsJSON(job).(map[string]any)
	jobID := fmt.Sprint(jobData["job_id"])
	claimed, err := store.Claim(fsReq[gen.AsyncJobsClaimRequest](`{"worker_id":"w1","lease_seconds":30.0}`))
	if err != nil {
		store.Close()
		return nil, err
	}
	token := claimed["claim"].(map[string]any)["token"]
	releaseJS, _ := json.Marshal(map[string]any{"job_id": jobID, "worker_id": "w1", "claim_token": token})
	released, err := store.ReleaseClaim(fsReq[gen.AsyncJobsReleaseRequest](string(releaseJS)))
	store.Close()
	if err != nil {
		return nil, err
	}
	store, err = gen.CreateAsyncJobStore(c, gen.AsyncJobsCreateRequest{DbPath: ref(path)}) // reopening interrupts the running job
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, store)
	idJS, _ := json.Marshal(map[string]any{"job_id": jobID})
	interrupted, err := store.Get(fsReq[gen.AsyncJobsGetRequest](string(idJS)))
	if err != nil {
		return nil, err
	}
	reconcileJS, _ := json.Marshal(map[string]any{"job_id": jobID, "outcome": "completed", "detail": "settled out of band"})
	reconciled, err := store.Reconcile(fsReq[gen.AsyncJobsReconcileRequest](string(reconcileJS)))
	if err != nil {
		return nil, err
	}
	reconciledData := fsJSON(reconciled).(map[string]any)
	return map[string]any{
		"launched_status":     jobData["status"],
		"claimed_job_matches": claimed["job_id"] == jobID,
		"released":            released,
		"reopened_status":     fsJSON(interrupted).(map[string]any)["status"],
		"reconciled_status":   reconciledData["status"],
		"reconciled_is_job":   reconciledData["job_id"] == jobID,
	}, nil
}

func fsWebCodeTools(c gen.Client) (map[string]any, error) {
	webTools, err := gen.NewWebTools(c).AgentTools(gen.WebToolsRequest{})
	if err != nil {
		return nil, err
	}
	evaluator := gen.NewCodeEvaluator(c)
	codeTools, err := evaluator.AgentTools(gen.SandboxToolsRequest{})
	if err != nil {
		return nil, err
	}
	output, err := evaluator.EvalCode(fsReq[gen.SandboxEvalExpressionRequest](`{"code":"1 + 2 * 3"}`))
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"web_tool_names":  fsToolNames(webTools),
		"code_tool_names": fsToolNames(codeTools),
		"eval_output":     output,
	}, nil
}

func fsSideEffect(c gen.Client) (_ map[string]any, closeErr error) {
	store, err := gen.CreatePersistenceStore(c, gen.PersistenceCreateRequest{})
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, store)
	effects, err := gen.NewTransactionalSideEffect(store)
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, effects)
	executed, lookedUp := []any{}, []any{}
	execute := func(_ context.Context, input any) (any, error) {
		executed = append(executed, fsJSON(input))
		return map[string]any{"charged": "fresh"}, nil
	}
	run := func(intentID, key, tier string, lookup func(context.Context, any) (any, error)) any {
		js, _ := json.Marshal(map[string]any{"intent_id": intentID, "step_id": "s1", "idempotency_key": key, "tool_name": "charge",
			"capability_tier": tier, "arguments": map[string]any{"amount": 5}})
		var statusLookup gen.ExecutorHandler // nil: not registered (a nil func wrapped as a handler is rejected)
		if lookup != nil {
			statusLookup = gen.ExecutorFunc(lookup)
		}
		out, err := effects.Execute(context.Background(), fsReq[gen.TransactionalSideEffectRunRequest](string(js)), gen.ExecutorFunc(execute), statusLookup)
		if err != nil {
			return map[string]any{"error_code": fsCode(err)}
		}
		return fsJSON(*out)
	}
	pending := func(intentID, key string) error {
		js, _ := json.Marshal(map[string]any{"intent": map[string]any{"intent_id": intentID, "step_id": "s1", "idempotency_key": key,
			"tool_name": "charge", "arguments_json": `{"amount":5}`, "capability_tier": "StatusLookup", "status": "PendingIntent",
			"created_at": 1, "updated_at": 1}})
		_, err := store.SaveIntent(fsReq[gen.PersistenceIntentSaveRequest](string(js)))
		return err
	}
	lookup := func(result any) func(context.Context, any) (any, error) {
		return func(_ context.Context, input any) (any, error) {
			lookedUp = append(lookedUp, fsJSON(input))
			return result, nil
		}
	}
	first := run("i1", "k1", "StableIdempotency", nil)
	replay := run("i1", "k1", "StableIdempotency", nil)
	if err := pending("i2", "k2"); err != nil {
		return nil, err
	}
	found := run("i2-retry", "k2", "StatusLookup", lookup(map[string]any{"charged": "found"}))
	if err := pending("i3", "k3"); err != nil {
		return nil, err
	}
	missed := run("i3-retry", "k3", "StatusLookup", lookup(nil))
	if err := pending("i4", "k4"); err != nil {
		return nil, err
	}
	unregistered := run("i4-retry", "k4", "StatusLookup", nil)
	return map[string]any{
		"first": first, "replay": replay, "lookup_found": found, "lookup_missed": missed,
		"lookup_unregistered": unregistered, "execute_inputs": executed, "lookup_inputs": lookedUp,
	}, nil
}

func fsGraphBuilder(c gen.Client) (map[string]any, error) {
	step, page, approval := gen.GraphNodeKindStep, "page", true
	graph := gen.CreateWorkflowGraphBuilder().Entry("fetch").MaxSteps(5).
		AddNode(gen.GraphNode{Id: ref("fetch"), Kind: &step, Handler: ref("fetch"), OutputKey: &page}).
		AddNode(gen.GraphNode{Id: ref("summarize"), Kind: &step, Handler: ref("summarize"), RequiresApproval: &approval}).
		AddEdge("fetch", "summarize").AddEdge("summarize", "END").Build()
	raw, err := c.Invoke("workflow.graph.validate", map[string]any{"graph": graph, "registered_handlers": []string{"fetch", "summarize"}})
	if err != nil {
		return nil, err
	}
	var validated map[string]any
	if err := json.Unmarshal(raw, &validated); err != nil {
		return nil, err
	}
	return map[string]any{"graph": fsJSON(graph), "valid": validated["valid"], "node_count": validated["node_count"]}, nil
}

func fsDelegation() (map[string]any, error) {
	ctx := context.Background()
	outside := gen.DelegationFromContext(ctx)
	inner := gen.WithDelegation(ctx, map[string]any{"agent": "child", "depth": 1})
	inside := gen.DelegationFromContext(inner)
	after := gen.DelegationFromContext(ctx)
	return map[string]any{"outside": fsJSON(outside), "inside": fsJSON(inside), "after": fsJSON(after)}, nil
}
