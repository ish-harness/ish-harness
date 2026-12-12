package tests

import (
	"encoding/json"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func facBStr(s string) *string { return &s }
func facBI64(n int64) *int64   { return &n }

// facBArtifactJSON builds an artifact through eval.suite and returns it as the
// JSON string that eval.run.save / eval.diff take (artifact_json).
// The eval.suite response IS the artifact; it is taken verbatim (raw) so that
// artifact_json is exactly what Rust produced.
func facBArtifact(t *testing.T, c *ish.Client, id string) string {
	t.Helper()
	raw, err := c.Invoke("eval.suite", map[string]any{"cases": []any{map[string]any{
		"id":       id,
		"observed": map[string]any{"content": "ok", "history": []any{}},
		"expected": map[string]any{"expected_output_contains": "ok"},
	}}})
	if err != nil {
		t.Fatalf("eval.suite: %v", err)
	}
	return string(raw)
}

func facBJSON(t *testing.T, v any) string {
	t.Helper()
	b, err := json.Marshal(v)
	if err != nil {
		t.Fatal(err)
	}
	return string(b)
}

// TestCoverageEvaluationClientCaseHelpers
func TestFacadeBEvaluationCaseHelpers(t *testing.T) {
	c := open(t)
	ev := ish.NewEvaluationClient(c)

	id, err := ev.CaseId(ish.EvalCaseIdRequest{Input: facBStr("hello")})
	if err != nil || id != "case_2cf24dba" {
		t.Fatalf("case id=%q err=%v", id, err)
	}
	if again, _ := ev.CaseId(ish.EvalCaseIdRequest{Input: facBStr("hello")}); again != id {
		t.Fatalf("case ids must be deterministic: %q vs %q", again, id)
	}

	if n, err := ev.NormalizeConcurrency(ish.EvalNormalizeConcurrencyRequest{}); err != nil || n < 1 {
		t.Fatalf("default concurrency=%d err=%v", n, err)
	}
	if n, err := ev.NormalizeConcurrency(ish.EvalNormalizeConcurrencyRequest{Concurrency: facBI64(2)}); err != nil || n != 2 {
		t.Fatalf("concurrency=%d err=%v", n, err)
	}
	if n, err := ev.NormalizeConcurrency(ish.EvalNormalizeConcurrencyRequest{Concurrency: facBI64(0)}); err != nil || n != 1 {
		t.Fatalf("zero concurrency=%d err=%v", n, err)
	}

	cases, err := ev.ValidateCases(ish.EvalValidateCasesRequest{Cases: []map[string]any{{"input": "hi"}}})
	if err != nil || len(cases) != 1 || cases[0]["input"] != "hi" || cases[0]["id"] != "case_8f434346" {
		t.Fatalf("cases=%#v err=%v", cases, err)
	}

	passed, err := ev.AssertCase(ish.EvalAssertRequest{Content: facBStr("42"), ExpectedOutputContains: facBStr("42")})
	if err != nil || !passed.Passed || len(passed.Failures) != 0 {
		t.Fatalf("passed=%#v err=%v", passed, err)
	}
	failed, err := ev.AssertCase(ish.EvalAssertRequest{Content: facBStr("41"), ExpectedOutputContains: facBStr("42")})
	if err != nil || failed.Passed || !strings.Contains(strings.Join(failed.Failures, ";"), "Output missing substring") {
		t.Fatalf("failed=%#v err=%v", failed, err)
	}

	agg, err := ev.Aggregate(ish.EvalAggregateRequest{Results: []map[string]any{
		{"passed": true, "duration_ms": 5}, {"passed": false, "duration_ms": 7},
	}})
	if err != nil || agg.Total == nil || *agg.Total != 2 || *agg.Passed != 1 || *agg.Failed != 1 || *agg.AccuracyPct != 50 {
		t.Fatalf("aggregate=%#v err=%v", agg, err)
	}
}

// TestCoverageEvaluationRunClaimAndRelease
func TestFacadeBEvaluationRunClaimAndRelease(t *testing.T) {
	c := open(t)
	mode := ish.PersistenceCreateRequestModeDiskSync
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{
		Path: facBStr(filepath.Join(t.TempDir(), "eval.sqlite")), Mode: &mode})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	ev := ish.NewEvaluationClient(c)
	claim := ish.EvalRunClaimRequest{Handle: store.Handle, RunId: "run-1"}
	if r, err := ev.ClaimRun(claim); err != nil || !r.Claimed {
		t.Fatalf("claim: %v %v", r, err)
	}
	if _, err := ev.ClaimRun(claim); err == nil || !strings.Contains(err.Error(), "already in progress") {
		t.Fatalf("second claim must be rejected by Rust, got %v", err)
	}
	rel := ish.EvalRunReleaseRequest{Handle: store.Handle, RunId: "run-1"}
	if released, err := ev.ReleaseRunClaim(rel); err != nil || !released {
		t.Fatalf("released=%v err=%v", released, err)
	}
	if released, err := ev.ReleaseRunClaim(rel); err != nil || released {
		t.Fatalf("second release=%v err=%v", released, err)
	}
	if _, err := ev.ClaimRun(claim); err != nil {
		t.Fatalf("claim after release: %v", err)
	}
}

// TestMutationEvalParseJsonlAndListRuns
func TestFacadeBEvalParseJsonlAndListRuns(t *testing.T) {
	c := open(t)
	ev := ish.NewEvaluationClient(c)
	cases, err := ev.ParseJsonl(ish.EvalParseJsonlRequest{Text: "{\"input\":\"hi there\",\"id\":\"c1\",\"expected_output_contains\":\"hi\"}\n{\"input\":\"second\"}\n"})
	if err != nil || len(cases) != 2 || cases[0].Input != "hi there" || cases[0].Extra["id"] != "c1" ||
		cases[0].Extra["expected_output_contains"] != "hi" || cases[1].Input != "second" ||
		!strings.HasPrefix(cases[1].Extra["id"].(string), "case_") {
		t.Fatalf("cases=%#v err=%v", cases, err)
	}
	mode := ish.PersistenceCreateRequestModeMemory
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{Path: facBStr(":memory:"), Mode: &mode})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	artifact := facBArtifact(t, c, "a1")
	if _, err := ev.SaveRun(ish.EvalRunSaveRequest{Handle: store.Handle, RunId: "run-listed", ArtifactJson: artifact}); err != nil {
		t.Fatal(err)
	}
	runs, err := ev.ListRuns(ish.EvalRunListRequest{Handle: store.Handle, Limit: facBI64(10)})
	if err != nil || len(runs) != 1 {
		t.Fatalf("runs=%#v err=%v", runs, err)
	}
	if runs[0].RunId != "run-listed" {
		t.Fatalf("run=%#v", runs[0])
	}
}

// TestEvalProtocolsHttpServerMetricsAndHostModelAgent (eval part)
func TestFacadeBEvalBuildSuiteArtifact(t *testing.T) {
	ev := ish.NewEvaluationClient(open(t))
	resp, err := ev.BuildSuite(ish.EvalSuiteRequest{Cases: []ish.EvalSuiteRequestCasesItem{{
		Id: "c1", Input: facBStr("q"),
		Observed: map[string]any{"content": "42", "duration_ms": 1, "total_tokens": 1, "total_cost_usd": 0},
		Expected: map[string]any{"expected_output_contains": "42"},
	}}})
	if err != nil {
		t.Fatalf("BuildSuite failed: %+v err=%v", resp, err)
	}
	if resp.Aggregate == nil || facBNum(resp.Aggregate["passed"]) != 1 {
		t.Fatalf("aggregate=%#v", resp.Aggregate)
	}
}

func facBNum(v any) float64 {
	switch n := v.(type) {
	case json.Number:
		f, _ := n.Float64()
		return f
	case float64:
		return n
	case string:
		var f float64
		_ = json.Unmarshal([]byte(n), &f)
		return f
	}
	return -1
}

// TestEvaluationArtifactsAreValidatedByRustWithoutCaseExtraction
func TestFacadeBEvaluationArtifactsAreValidatedByRust(t *testing.T) {
	c := open(t)
	ev := ish.NewEvaluationClient(c)
	artifact := facBArtifact(t, c, "valid")
	var invalid map[string]any
	if err := json.Unmarshal([]byte(artifact), &invalid); err != nil {
		t.Fatal(err)
	}
	invalid["artifact_version"] = 1
	good, bad := artifact, facBJSON(t, invalid)
	if _, err := ev.Diff(ish.EvalDiffRequest{BeforeArtifactJson: &bad, AfterArtifactJson: &good}); err == nil {
		t.Fatal("Diff accepted an invalid complete artifact")
	}
	if _, err := ev.Diff(ish.EvalDiffRequest{BeforeArtifactJson: &good, AfterArtifactJson: &good}); err != nil {
		t.Fatalf("Diff rejected a valid artifact: %v", err)
	}
	mode := ish.PersistenceCreateRequestModeMemory
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{Path: facBStr(":memory:"), Mode: &mode})
	if err != nil {
		t.Fatalf("NewPersistenceStore failed: %v", err)
	}
	defer store.Close()
	if _, err := ev.SaveRun(ish.EvalRunSaveRequest{Handle: store.Handle, RunId: "invalid-eval-run", ArtifactJson: bad}); err == nil {
		t.Fatal("SaveRun accepted an invalid complete artifact")
	}
	if _, err := ev.SaveClaimedRun(ish.EvalRunSaveClaimedRequest{Handle: store.Handle, RunId: "invalid-claimed-run", ArtifactJson: bad}); err == nil {
		t.Fatal("SaveClaimedRun accepted an invalid complete artifact")
	}
}
