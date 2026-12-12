package tests

// Generated conveniences that close the gaps against the removed hand-written SDK: facade tool shortcuts, byte and
// duration helpers, key/value maps, request defaults, plan tools, execution claims, approval sessions held in Rust.

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func toolNames(t *testing.T, tools []map[string]any) []string {
	t.Helper()
	var names []string
	for _, tool := range tools {
		names = append(names, tool["name"].(string))
	}
	return names
}

func TestConvenienceFacadeAgentToolsAreBoundToTheirHandle(t *testing.T) {
	c := open(t)

	ms, err := ish.NewMemoryStore(c, ish.MemoryCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer ms.Close()
	memTools, err := ms.AgentTools()
	if err != nil || len(memTools) == 0 {
		t.Fatalf("memory tools=%v err=%v", memTools, err)
	}
	for _, tool := range memTools {
		if tool.BasePayload["handle"] != ms.Handle {
			t.Fatalf("memory tool %q is not bound to the facade handle: %v", tool.Name, tool.BasePayload)
		}
	}

	root := t.TempDir()
	sb, err := ish.NewSandbox(c, ish.SandboxCreateRequest{RootDir: &root})
	if err != nil {
		t.Fatal(err)
	}
	defer sb.Close()
	if real, _ := filepath.EvalSymlinks(root); sb.RootDir != real {
		t.Fatalf("Sandbox.RootDir = %q, want the canonical root %q", sb.RootDir, real)
	}
	sbTools, err := sb.AgentTools(ish.SandboxToolsRequest{})
	if err != nil || len(sbTools) == 0 {
		t.Fatalf("sandbox tools=%v err=%v", sbTools, err)
	}
	for _, tool := range sbTools {
		payload, _ := tool["base_payload"].(map[string]any)
		if payload["handle"] != sb.Handle {
			t.Fatalf("sandbox tool %v is not bound to the facade handle", tool["name"])
		}
	}
	if names := strings.Join(toolNames(t, sbTools), ","); !strings.Contains(names, "read_file") {
		t.Fatalf("sandbox tool names %s", names)
	}

	catalog, err := ish.NewSkillCatalog(c)
	if err != nil {
		t.Fatal(err)
	}
	defer catalog.Close()
	skillTools, err := catalog.AgentTools(ish.SkillsAgentToolsRequest{MaxActive: ptr(int64(1))})
	if err != nil || len(skillTools) == 0 {
		t.Fatalf("skill tools=%v err=%v", skillTools, err)
	}
	for _, tool := range skillTools {
		payload, _ := tool["base_payload"].(map[string]any)
		if payload["handle"] != catalog.Handle {
			t.Fatalf("skill tool %v is not bound to the facade handle", tool["name"])
		}
	}
}

func TestConvenienceBytesRoundTripThroughBase64AndByteArrays(t *testing.T) {
	c := open(t)

	// base64 string fields (sandbox.wasm.execute): the exit-code-7 module of the facade tests.
	wasm := []byte{0, 'a', 's', 'm', 1, 0, 0, 0,
		1, 8, 2, 0x60, 1, 0x7f, 0, 0x60, 0, 0,
		2, 0x24, 1, 22, 'w', 'a', 's', 'i', '_', 's', 'n', 'a', 'p', 's', 'h', 'o', 't', '_', 'p', 'r', 'e', 'v', 'i', 'e', 'w', '1',
		9, 'p', 'r', 'o', 'c', '_', 'e', 'x', 'i', 't', 0, 0,
		3, 2, 1, 1,
		7, 10, 1, 6, '_', 's', 't', 'a', 'r', 't', 0, 1,
		10, 8, 1, 6, 0, 0x41, 7, 0x10, 0, 0x0b}
	root := t.TempDir()
	sb, err := ish.NewSandbox(c, ish.SandboxCreateRequest{RootDir: &root})
	if err != nil {
		t.Fatal(err)
	}
	defer sb.Close()
	var req ish.SandboxWasmExecuteRequest
	req.SetModuleBytes(wasm)
	req.SetStdinBytes([]byte("in"))
	if req.ModuleB64 != base64.StdEncoding.EncodeToString(wasm) {
		t.Fatalf("module not base64 encoded: %q", req.ModuleB64)
	}
	if got, err := req.ModuleBytes(); err != nil || string(got) != string(wasm) {
		t.Fatalf("module round trip: %v %v", got, err)
	}
	res, err := sb.RunWasiModule(req)
	if err != nil || res.ExitCode == nil || *res.ExitCode != 7 {
		t.Fatalf("wasi result=%+v err=%v", res, err)
	}
	if out, err := res.StdoutBytes(); err != nil || len(out) != 0 {
		t.Fatalf("stdout=%v err=%v", out, err)
	}
	bad := ish.SandboxWasmExecuteResponse{StdoutB64: "***"}
	if _, err := bad.StdoutBytes(); err == nil {
		t.Fatal("invalid base64 must be an error, not silently empty")
	}

	// byte arrays (data.blob.*): the wire carries a JSON number array, the host passes []byte.
	blobs, _, err := c.DataBlobCreateHandle(ish.DataBlobCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer blobs.Close()
	var store ish.DataBlobStoreRequest
	store.SetRawBytes([]byte{0, 1, 254, 255})
	if len(store.Bytes) != 4 || store.Bytes[3] != 255 {
		t.Fatalf("raw bytes not widened: %v", store.Bytes)
	}
	stored, err := blobs.Store(store)
	if err != nil {
		t.Fatal(err)
	}
	got, err := blobs.Get(ish.DataBlobGetRequest{Reference: stored.Reference})
	if err != nil {
		t.Fatal(err)
	}
	if b := got.RawBytes(); string(b) != string([]byte{0, 1, 254, 255}) {
		t.Fatalf("blob bytes=%v", b)
	}
}

func TestConvenienceDurationsConvertToTheWireUnit(t *testing.T) {
	var proc ish.SandboxProcessExecuteRequest
	proc.SetTimeoutDuration(1500 * time.Millisecond)
	proc.SetCpuTimeDuration(1500 * time.Millisecond) // integer seconds round up, never down to 0
	if proc.TimeoutMs == nil || *proc.TimeoutMs != 1500 || proc.CpuTimeSeconds == nil || *proc.CpuTimeSeconds != 2 {
		t.Fatalf("timeout_ms=%v cpu_time_seconds=%v", proc.TimeoutMs, proc.CpuTimeSeconds)
	}
	if proc.TimeoutDuration() != 1500*time.Millisecond || proc.CpuTimeDuration() != 2*time.Second {
		t.Fatalf("getters: %v %v", proc.TimeoutDuration(), proc.CpuTimeDuration())
	}
	if (ish.SandboxProcessExecuteRequest{}).TimeoutDuration() != 0 {
		t.Fatal("unset duration must read as 0")
	}

	// fractional seconds keep their precision where Rust takes a number
	var exec ish.SandboxExecuteRequest
	exec.SetTimeoutDuration(2500 * time.Millisecond)
	if exec.Timeout == nil || *exec.Timeout != 2.5 {
		t.Fatalf("timeout=%v", exec.Timeout)
	}
	raw, _ := json.Marshal(exec)
	if !strings.Contains(string(raw), `"timeout":2.5`) {
		t.Fatalf("wire form %s", raw)
	}
	var agent ish.AgentRunRequest
	agent.SetTimeoutDuration(30 * time.Second)
	if agent.Timeout == nil || *agent.Timeout != 30 {
		t.Fatalf("agent timeout=%v", agent.Timeout)
	}
	var poll ish.EventsPollRequest
	poll.SetWaitDuration(250 * time.Millisecond)
	if poll.WaitMs == nil || *poll.WaitMs != 250 {
		t.Fatalf("wait_ms=%v", poll.WaitMs)
	}
}

func TestConvenienceKeyValueListsTakeAMap(t *testing.T) {
	c := open(t)
	var req ish.SubagentTaskPrepareRequest
	req.Prompt = "Review invoice totals"
	req.SetSourceDataMap(map[string]string{"private_notes": "secret", "invoice_data": "total = 12"})
	if len(req.SourceData) != 2 || req.SourceData[0].Key != "invoice_data" || req.SourceData[1].Key != "private_notes" {
		t.Fatalf("source data must be sorted by key: %+v", req.SourceData)
	}
	got, err := c.SubagentTaskPrepare(req)
	if err != nil {
		t.Fatal(err)
	}
	// Rust decides which entries a subagent may see: the private note is withheld.
	if got.SourceData["invoice_data"] != "total = 12" || len(got.SourceData) != 1 || len(got.ContextKeys) != 1 {
		t.Fatalf("prepared=%+v", got)
	}
}

func TestConvenienceDecisionsClientFillsDefaults(t *testing.T) {
	c := open(t)
	var seen string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		seen = string(body) + "|" + r.Header.Get("Authorization")
		w.Header().Set("content-type", "application/json")
		_, _ = w.Write([]byte(`{"answers":[{"name":"c","choice":"yes","confidence":0.9}],"usage":{"input_tokens":5,"output_tokens":3}}`))
	}))
	defer srv.Close()
	questions := []ish.ModelDecideRequestQuestionsItem{{Type: "choice", Name: "c", Instructions: "i", Choices: []string{"yes", "no"}}}
	d := ish.NewDecisionsClientWithDefaults(c, ish.DecisionsClientDefaults{
		Provider: ptr("openai"), Model: ptr("default-model"), BaseUrl: ptr(srv.URL), ApiKey: ptr("default-key"),
	})
	res, err := d.Decide(ish.ModelDecideRequest{Input: "pick", Questions: questions})
	if err != nil || res.Model != "default-model" || len(res.Answers) != 1 {
		t.Fatalf("decision=%+v err=%v", res, err)
	}
	if !strings.Contains(seen, "default-model") || !strings.Contains(seen, "default-key") {
		t.Fatalf("defaults did not reach the provider: %s", seen)
	}
	// A field set on the request wins over the default.
	res, err = d.Decide(ish.ModelDecideRequest{Input: "pick", Questions: questions, Model: ptr("explicit-model")})
	if err != nil || res.Model != "explicit-model" || !strings.Contains(seen, "explicit-model") {
		t.Fatalf("decision=%+v err=%v seen=%s", res, err, seen)
	}
}

func TestConvenienceExecutionClaimsAreRustsFilteredList(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "claims.sqlite"))
	claims, err := store.ExecutionClaims(ish.PersistenceWorkflowStepsRequest{WorkflowId: ptr("w1")})
	if err != nil || len(claims) != 0 {
		t.Fatalf("claims=%v err=%v", claims, err)
	}
	// A host step that fails leaves an uncertain claim; Rust reports it in the same response as the steps.
	_, err = c.WorkflowCallbackStepRunHandler(context.Background(), ish.WorkflowCallbackStepRunRequest{
		Handle: store.Handle, WorkflowId: "w1", StepName: "charge", StepKey: "charge-1", Input: map[string]any{"amount": 7},
	}, func(context.Context, any) (any, error) { return nil, errors.New("boom") })
	if err == nil {
		t.Fatal("expected host step failure")
	}
	claims, err = store.ExecutionClaims(ish.PersistenceWorkflowStepsRequest{WorkflowId: ptr("w1")})
	if err != nil || len(claims) != 1 || claims[0].Status != "uncertain" || claims[0].StepKey != "charge-1" {
		t.Fatalf("claims=%+v err=%v", claims, err)
	}
	all, err := store.GetWorkflowSteps(ish.PersistenceWorkflowStepsRequest{WorkflowId: ptr("w1")})
	if err != nil || len(all.ExecutionClaims) != 1 {
		t.Fatalf("steps=%+v err=%v", all, err)
	}
}

func TestConveniencePlanHandleReturnsItsToolDescriptors(t *testing.T) {
	c := open(t)
	plan, _, err := c.PlanCreateHandle(ish.PlanCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer plan.Close()
	tools, err := plan.AgentTools(ish.PlanAgentToolsRequest{})
	if err != nil || len(tools.Tools) != 1 {
		t.Fatalf("tools=%+v err=%v", tools, err)
	}
	tool := tools.Tools[0]
	if tool.Name != "update_plan" || tool.Operation != "plan.update" || tool.BasePayload["handle"] != plan.ID {
		t.Fatalf("tool=%+v", tool)
	}
	// The same descriptor plan.markdown has always carried.
	md, err := plan.Markdown(ish.PlanMarkdownRequest{})
	if err != nil || len(md.Tools) != 1 || md.Tools[0].Name != tool.Name {
		t.Fatalf("markdown=%+v err=%v", md, err)
	}
	if _, err := c.PlanAgentTools(ish.PlanAgentToolsRequest{Handle: "plan_missing"}); err == nil {
		t.Fatal("an unknown plan handle must be rejected by Rust")
	}
}

func TestConvenienceContextStoreReportsItsResolvedStorageDirectory(t *testing.T) {
	c := open(t)
	dir := filepath.Join(t.TempDir(), "nested", "artifacts")
	store, err := ish.NewContextStore(c, ish.ContextCreateRequest{StorageDir: &dir}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if store.StorageDirectory == "" || !strings.HasSuffix(store.StorageDirectory, filepath.Join("nested", "artifacts")) {
		t.Fatalf("StorageDirectory=%q", store.StorageDirectory)
	}
	unbound, err := ish.NewContextStore(c, ish.ContextCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer unbound.Close()
	if unbound.StorageDirectory != "" {
		t.Fatalf("unbound store has StorageDirectory=%q", unbound.StorageDirectory)
	}
}

func TestConvenienceApprovalResumeSessionIsHeldInRust(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "session.sqlite"))
	snapshot := map[string]any{
		"snapshot_id": "snap_session", "trace_id": "tr_session", "status": "pending_approval", "step_index": 0,
		"history_json":         "[]",
		"pending_actions_json": `[{"id":"call_1","name":"write","arguments":{}}]`,
	}
	if err := store.SaveSnapshot(ish.PersistenceSnapshotSaveRequest{SnapshotId: ptr("snap_session"), Payload: snapshot}); err != nil {
		t.Fatal(err)
	}
	session, err := ish.NewApprovalResumeSession(c, ish.ApprovalResumeSessionBeginRequest{SnapshotId: "snap_session"}, store)
	if err != nil {
		t.Fatal(err)
	}
	defer session.Close()
	first, err := session.State()
	if err != nil || first.ClaimToken == "" || first.SnapshotId != "snap_session" || first.Finished {
		t.Fatalf("state=%+v err=%v", first, err)
	}
	// A second claim on the same snapshot is refused while the session holds it.
	if _, err := ish.NewApprovalResumeSession(c, ish.ApprovalResumeSessionBeginRequest{SnapshotId: "snap_session"}, store); err == nil {
		t.Fatal("a claimed snapshot must not be claimable twice")
	}
	var actions []ish.ApprovalResumeHistoryRequestActionsItem
	for _, a := range first.Plan["actions"].([]any) {
		m := a.(map[string]any)
		actions = append(actions, ish.ApprovalResumeHistoryRequestActionsItem{Id: m["id"].(string), Name: m["name"].(string)})
	}
	history, err := c.ApprovalResumeHistory(ish.ApprovalResumeHistoryRequest{
		History: first.Plan["history"].([]any), Actions: actions,
		ActionResults: []ish.ApprovalResumeHistoryRequestActionResultsItem{{Id: "call_1", Content: "written"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	items := make([]map[string]any, 0, len(history.History))
	for _, h := range history.History {
		items = append(items, h.(map[string]any))
	}
	saved, err := session.SaveProgress(ish.ApprovalResumeSessionSaveProgressRequest{History: items})
	if err != nil || !saved.Saved || saved.Revision == nil || *saved.Revision != first.Revision+1 {
		t.Fatalf("saved=%+v err=%v", saved, err)
	}
	again, err := session.SaveProgress(ish.ApprovalResumeSessionSaveProgressRequest{History: items})
	if err != nil || !again.Saved || *again.Revision != first.Revision+2 {
		t.Fatalf("a later save must use the revision Rust holds: %+v err=%v", again, err)
	}
	now, err := session.State()
	if err != nil || now.Revision != first.Revision+2 || now.ClaimToken != first.ClaimToken {
		t.Fatalf("state=%+v err=%v", now, err)
	}
	finished, err := session.Finish(ish.ApprovalResumeSessionFinishRequest{Status: ptr(ish.ApprovalResumeSessionFinishRequestStatusCompleted)})
	if err != nil || !finished {
		t.Fatalf("finish=%v err=%v", finished, err)
	}
	if _, err := session.Finish(ish.ApprovalResumeSessionFinishRequest{}); err == nil || !strings.Contains(err.Error(), "already finished") {
		t.Fatalf("second finish error=%v", err)
	}
	claim, err := store.GetResumeClaim(ish.PersistenceSnapshotGetResumeClaimRequest{SnapshotId: "snap_session"})
	if err != nil || claim == nil || claim.Status != "completed" {
		t.Fatalf("claim=%+v err=%v", claim, err)
	}
	if err := session.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := session.State(); err == nil || !strings.Contains(err.Error(), "Invalid approval session handle") {
		t.Fatalf("closed session error=%v", err)
	}
}
