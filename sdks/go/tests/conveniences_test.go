package tests

// Generated conveniences that close the gaps against the removed hand-written SDK: facade tool shortcuts,
// request defaults, plan tools, execution claims, approval sessions held in Rust.

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"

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
	d := ish.NewDecisionsClient(c, ish.DecisionsClientDefaults{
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
	}, ish.ExecutorFunc(func(context.Context, any) (any, error) { return nil, errors.New("boom") }))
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
	plan, _, err := handleOf(c)(c.PlanCreate(ish.PlanCreateRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	defer plan.Close()
	tools, err := plan.c.PlanAgentTools(ish.PlanAgentToolsRequest{Handle: plan.ID})
	if err != nil || len(tools.Tools) != 1 {
		t.Fatalf("tools=%+v err=%v", tools, err)
	}
	tool := tools.Tools[0]
	if tool.Name != "update_plan" || tool.Operation != "plan.update" || tool.BasePayload["handle"] != plan.ID {
		t.Fatalf("tool=%+v", tool)
	}
	// The same descriptor plan.markdown has always carried.
	md, err := plan.c.PlanMarkdown(ish.PlanMarkdownRequest{Handle: plan.ID})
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
