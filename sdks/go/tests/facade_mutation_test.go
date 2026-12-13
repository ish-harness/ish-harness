package tests

// Mutation test over every generated facade method.
//
// sdks/c/abi/facades.json lists the methods. For each method there is a probe here that builds a fresh
// facade and calls the method with valid input. With ISH_ABI_MUTATE=<operation> Rust poisons that
// operation's successful answer; the method's result must then differ from the unmutated result, or the
// method must be listed as vacuous with a reason. Probes are keyed "Class.method" using the spec's names,
// and the test fails if the spec and the probe table disagree in either direction.

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

type fmEnv struct {
	t *testing.T
	c *ish.Client
}

func fmReq[T any](t *testing.T, js string) T {
	t.Helper()
	var v T
	if err := json.Unmarshal([]byte(js), &v); err != nil {
		t.Fatalf("bad probe request %s: %v", js, err)
	}
	return v
}

func (e *fmEnv) must(err error) {
	e.t.Helper()
	if err != nil {
		e.t.Fatalf("probe setup failed: %v", err)
	}
}

func (e *fmEnv) persistence() *ish.PersistenceStore {
	mode := ish.PersistenceCreateRequestModeDiskSync
	path := filepath.Join(e.t.TempDir(), "p.sqlite")
	p, err := ish.NewPersistenceStore(e.c, ish.PersistenceCreateRequest{Path: &path, Mode: &mode})
	e.must(err)
	e.t.Cleanup(func() { _ = p.Close() })
	return p
}

func (e *fmEnv) context() *ish.ContextStore {
	s, err := ish.NewContextStore(e.c, ish.ContextCreateRequest{}, nil)
	e.must(err)
	e.t.Cleanup(func() { _ = s.Close() })
	_, err = s.Set(fmReq[ish.ContextSetRequest](e.t, `{"key":"note","value":"# Guide\n\nQuartz ledger cipher.\nline three\n"}`))
	e.must(err)
	_, err = s.Set(fmReq[ish.ContextSetRequest](e.t, `{"key":"cfg","value":{"a":{"b":1}}}`))
	e.must(err)
	return s
}

func (e *fmEnv) memory() *ish.MemoryStore {
	s, err := ish.NewMemoryStore(e.c, ish.MemoryCreateRequest{}, nil)
	e.must(err)
	e.t.Cleanup(func() { _ = s.Close() })
	e.must(s.Store(fmReq[ish.MemoryStoreRequest](e.t, `{"key":"k","content":"reusable preference"}`)))
	return s
}

func (e *fmEnv) sandbox() *ish.Sandbox {
	root := e.t.TempDir()
	s, err := ish.NewSandbox(e.c, ish.SandboxCreateRequest{RootDir: &root})
	e.must(err)
	e.t.Cleanup(func() { _ = s.Close() })
	e.must2(s.WriteFile(fmReq[ish.SandboxWriteFileRequest](e.t, `{"path":"a.txt","content":"first\nsecond\n"}`)))
	return s
}

func (e *fmEnv) must2(_ string, err error) { e.must(err) }

func (e *fmEnv) skills() (*ish.SkillCatalog, string) {
	s, err := ish.NewSkillCatalog(e.c)
	e.must(err)
	e.t.Cleanup(func() { _ = s.Close() })
	dir := e.t.TempDir()
	e.must(os.MkdirAll(filepath.Join(dir, "demo"), 0o755))
	e.must(os.WriteFile(filepath.Join(dir, "demo", "SKILL.md"), []byte("---\nname: demo\ndescription: Demo skill\n---\nBody.\n"), 0o644))
	e.must(os.MkdirAll(filepath.Join(dir, "demo", "references"), 0o755))
	e.must(os.WriteFile(filepath.Join(dir, "demo", "references", "ref.md"), []byte("reference text"), 0o644))
	e.must(os.MkdirAll(filepath.Join(dir, "other"), 0o755))
	e.must(os.WriteFile(filepath.Join(dir, "other", "SKILL.md"), []byte("---\nname: other\ndescription: Other skill\n---\nOther body.\n"), 0o644))
	_, err = s.AddSearchPath(ish.SkillsAddSearchPathRequest{Path: &dir})
	e.must(err)
	return s, dir
}

const fmIntent = `{"intent_id":"i1","step_id":"s1","idempotency_key":"k1","tool_name":"charge","arguments_json":"{}","capability_tier":"StableIdempotency","status":"PendingIntent","created_at":1,"updated_at":1}`

func (e *fmEnv) intent(id, key string) string {
	return strings.NewReplacer(`"i1"`, `"`+id+`"`, `"k1"`, `"`+key+`"`).Replace(fmIntent)
}

const fmArtifactCases = `[{"id":"good","input":"q1","tags":["quality"],"observed":{"content":"Answer 42","history":[],"duration_ms":2,"total_tokens":5,"total_cost_usd":0},"expected":{"expected_output_contains":"42"}}]`

func (e *fmEnv) artifactJSON() string {
	raw, err := e.c.Invoke("eval.suite", json.RawMessage(`{"cases":`+fmArtifactCases+`}`))
	e.must(err)
	var suite map[string]json.RawMessage
	e.must(json.Unmarshal(raw, &suite))
	return string(raw)
}

func fmJSONString(s string) string { b, _ := json.Marshal(s); return string(b) }

type fmProbe func(e *fmEnv) (any, error)

// artifactOnly reduces a suite response to the complete artifact object Rust validates.
func (e *fmEnv) artifact() string {
	var m map[string]any
	e.must(json.Unmarshal([]byte(e.artifactJSON()), &m))
	if a, ok := m["artifact"]; ok {
		b, _ := json.Marshal(a)
		return string(b)
	}
	b, _ := json.Marshal(m)
	return string(b)
}

func fmProbes() map[string]fmProbe {
	P := map[string]fmProbe{}
	// ---------------- PersistenceStore ----------------
	P["PersistenceStore.await_durable_ack"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		seq, err := p.SaveIntent(fmReq[ish.PersistenceIntentSaveRequest](e.t, `{"intent":`+e.intent("i1", "k1")+`}`))
		e.must(err)
		return p.AwaitDurableAck(ish.PersistenceAwaitDurableAckRequest{Seq: seq})
	}
	P["PersistenceStore.flush"] = func(e *fmEnv) (any, error) { return e.persistence().Flush() }
	P["PersistenceStore.get_ring_buffer_stats"] = func(e *fmEnv) (any, error) { return e.persistence().GetRingBufferStats() }
	P["PersistenceStore.start_trace"] = func(e *fmEnv) (any, error) {
		return nil, e.persistence().StartTrace(fmReq[ish.PersistenceTraceStartRequest](e.t, `{"trace_id":"t1","agent_name":"a","input_prompt":"p"}`))
	}
	P["PersistenceStore.finish_trace"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		e.must(p.StartTrace(fmReq[ish.PersistenceTraceStartRequest](e.t, `{"trace_id":"t1","agent_name":"a","input_prompt":"p"}`)))
		return nil, p.FinishTrace(fmReq[ish.PersistenceTraceFinishRequest](e.t, `{"trace_id":"t1","status":"completed"}`))
	}
	P["PersistenceStore.list_traces"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		e.must(p.StartTrace(fmReq[ish.PersistenceTraceStartRequest](e.t, `{"trace_id":"t1","agent_name":"a","input_prompt":"p"}`)))
		return p.ListTraces(ish.PersistenceTraceListRequest{})
	}
	span := `{"span_id":"sp1","trace_id":"t1","name":"n","entity_type":"tool"}`
	P["PersistenceStore.log_span"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		e.must(p.StartTrace(fmReq[ish.PersistenceTraceStartRequest](e.t, `{"trace_id":"t1","input_prompt":"p"}`)))
		return nil, p.LogSpan(fmReq[ish.PersistenceSpanLogRequest](e.t, span))
	}
	P["PersistenceStore.list_spans"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		e.must(p.StartTrace(fmReq[ish.PersistenceTraceStartRequest](e.t, `{"trace_id":"t1","input_prompt":"p"}`)))
		e.must(p.LogSpan(fmReq[ish.PersistenceSpanLogRequest](e.t, span)))
		return p.ListSpans(fmReq[ish.PersistenceSpanListRequest](e.t, `{"trace_id":"t1"}`))
	}
	msg := `{"session_id":"s1","role":"user","content":"hello"}`
	P["PersistenceStore.save_session_message"] = func(e *fmEnv) (any, error) {
		return nil, e.persistence().SaveSessionMessage(fmReq[ish.PersistenceSessionSaveMessageRequest](e.t, msg))
	}
	P["PersistenceStore.get_session_messages"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		e.must(p.SaveSessionMessage(fmReq[ish.PersistenceSessionSaveMessageRequest](e.t, msg)))
		return p.GetSessionMessages(fmReq[ish.PersistenceSessionGetMessagesRequest](e.t, `{"session_id":"s1"}`))
	}
	step := `{"workflow_id":"w1","step_name":"st","snapshot_id":"sn1","input":{},"output":{"x":1}}`
	P["PersistenceStore.save_step"] = func(e *fmEnv) (any, error) {
		return e.persistence().SaveStep(fmReq[ish.PersistenceStepSaveRequest](e.t, step))
	}
	P["PersistenceStore.get_step"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		_, err := p.SaveStep(fmReq[ish.PersistenceStepSaveRequest](e.t, step))
		e.must(err)
		return p.GetStep(fmReq[ish.PersistenceStepGetRequest](e.t, `{"snapshot_id":"sn1"}`))
	}
	P["PersistenceStore.wal_mode"] = func(e *fmEnv) (any, error) { return e.persistence().WalMode() }
	P["PersistenceStore.commit_latency_samples"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		e.must(p.StartTrace(fmReq[ish.PersistenceTraceStartRequest](e.t, `{"trace_id":"t1","input_prompt":"p"}`)))
		_, err := p.Flush()
		e.must(err)
		return p.CommitLatencySamples()
	}
	P["PersistenceStore.list_spans_by_trace"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		e.must(p.StartTrace(fmReq[ish.PersistenceTraceStartRequest](e.t, `{"trace_id":"t1","input_prompt":"p"}`)))
		e.must(p.LogSpan(fmReq[ish.PersistenceSpanLogRequest](e.t, span)))
		return p.ListSpansByTrace()
	}
	P["PersistenceStore.get_step_result"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		_, err := p.SaveStep(fmReq[ish.PersistenceStepSaveRequest](e.t, step))
		e.must(err)
		return p.GetStepResult(fmReq[ish.PersistenceStepResultRequest](e.t, `{"workflow_id":"w1","step_name":"st"}`))
	}
	P["PersistenceStore.get_workflow_steps"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		_, err := p.SaveStep(fmReq[ish.PersistenceStepSaveRequest](e.t, step))
		e.must(err)
		return p.GetWorkflowSteps(fmReq[ish.PersistenceWorkflowStepsRequest](e.t, `{"workflow_id":"w1"}`))
	}
	P["PersistenceStore.list_workflows"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		_, err := p.SaveStep(fmReq[ish.PersistenceStepSaveRequest](e.t, step))
		e.must(err)
		return p.ListWorkflows(ish.PersistenceWorkflowListRequest{})
	}
	P["PersistenceStore.save_intent"] = func(e *fmEnv) (any, error) {
		return e.persistence().SaveIntent(fmReq[ish.PersistenceIntentSaveRequest](e.t, `{"intent":`+e.intent("i1", "k1")+`}`))
	}
	P["PersistenceStore.claim_irreversible_intent"] = func(e *fmEnv) (any, error) {
		return e.persistence().ClaimIrreversibleIntent(fmReq[ish.PersistenceIntentClaimIrreversibleRequest](e.t, `{"intent":`+strings.Replace(e.intent("i1", "k1"), "StableIdempotency", "Neither", 1)+`}`))
	}
	saved := func(e *fmEnv) *ish.PersistenceStore {
		p := e.persistence()
		_, err := p.SaveIntent(fmReq[ish.PersistenceIntentSaveRequest](e.t, `{"intent":`+e.intent("i1", "k1")+`}`))
		e.must(err)
		return p
	}
	P["PersistenceStore.get_intent"] = func(e *fmEnv) (any, error) {
		return saved(e).GetIntent(fmReq[ish.PersistenceIntentGetRequest](e.t, `{"intent_id":"i1"}`))
	}
	P["PersistenceStore.get_intent_by_idempotency_key"] = func(e *fmEnv) (any, error) {
		return saved(e).GetIntentByIdempotencyKey(fmReq[ish.PersistenceIntentGetByKeyRequest](e.t, `{"idempotency_key":"k1"}`))
	}
	P["PersistenceStore.update_intent_status"] = func(e *fmEnv) (any, error) {
		return saved(e).UpdateIntentStatus(fmReq[ish.PersistenceIntentUpdateRequest](e.t, `{"intent_id":"i1","status":"CommittedIntent"}`))
	}
	snap := `{"snapshot_id":"sn1","payload":{"snapshot_id":"sn1","status":"pending_approval","step_index":0,"history_json":"[]","pending_actions_json":"[]"}}`
	P["PersistenceStore.save_snapshot"] = func(e *fmEnv) (any, error) {
		return nil, e.persistence().SaveSnapshot(fmReq[ish.PersistenceSnapshotSaveRequest](e.t, snap))
	}
	withSnap := func(e *fmEnv) (*ish.PersistenceStore, int64) {
		p := e.persistence()
		e.must(p.SaveSnapshot(fmReq[ish.PersistenceSnapshotSaveRequest](e.t, snap)))
		got, err := p.GetSnapshot(fmReq[ish.PersistenceSnapshotGetRequest](e.t, `{"snapshot_id":"sn1"}`))
		e.must(err)
		return p, *got.Revision
	}
	P["PersistenceStore.get_snapshot"] = func(e *fmEnv) (any, error) {
		p, _ := withSnap(e)
		return p.GetSnapshot(fmReq[ish.PersistenceSnapshotGetRequest](e.t, `{"snapshot_id":"sn1"}`))
	}
	claim := func(e *fmEnv) (*ish.PersistenceStore, int64) {
		p, rev := withSnap(e)
		ok, err := p.ClaimResume(fmReq[ish.PersistenceSnapshotClaimResumeRequest](e.t, fmt.Sprintf(`{"snapshot_id":"sn1","claim_token":"tok","expected_revision":%d}`, rev)))
		e.must(err)
		if !ok {
			e.t.Fatal("claim refused")
		}
		return p, rev
	}
	P["PersistenceStore.claim_resume"] = func(e *fmEnv) (any, error) {
		p, rev := withSnap(e)
		return p.ClaimResume(fmReq[ish.PersistenceSnapshotClaimResumeRequest](e.t, fmt.Sprintf(`{"snapshot_id":"sn1","claim_token":"tok","expected_revision":%d}`, rev)))
	}
	P["PersistenceStore.save_snapshot_claimed"] = func(e *fmEnv) (any, error) {
		p, rev := claim(e)
		return p.SaveSnapshotClaimed(fmReq[ish.PersistenceSnapshotSaveClaimedRequest](e.t, fmt.Sprintf(`{"snapshot_id":"sn1","claim_token":"tok","expected_revision":%d,"payload":{"status":"running"}}`, rev)))
	}
	P["PersistenceStore.finish_resume"] = func(e *fmEnv) (any, error) {
		p, _ := claim(e)
		return p.FinishResume(fmReq[ish.PersistenceSnapshotFinishResumeRequest](e.t, `{"snapshot_id":"sn1","claim_token":"tok","status":"uncertain"}`))
	}
	P["PersistenceStore.get_resume_claim"] = func(e *fmEnv) (any, error) {
		p, _ := claim(e)
		return p.GetResumeClaim(fmReq[ish.PersistenceSnapshotGetResumeClaimRequest](e.t, `{"snapshot_id":"sn1"}`))
	}
	P["PersistenceStore.reconcile_resume"] = func(e *fmEnv) (any, error) {
		p, _ := claim(e)
		_, err := p.FinishResume(fmReq[ish.PersistenceSnapshotFinishResumeRequest](e.t, `{"snapshot_id":"sn1","claim_token":"tok","status":"uncertain"}`))
		e.must(err)
		return p.ReconcileResume(fmReq[ish.PersistenceSnapshotReconcileResumeRequest](e.t, `{"snapshot_id":"sn1","resolution":"retry","process_stopped":true,"safe_to_retry":true}`))
	}
	P["PersistenceStore.set_diagnostic_capacity"] = func(e *fmEnv) (any, error) {
		return nil, e.persistence().SetDiagnosticCapacity(fmReq[ish.PersistenceTelemetryRequest](e.t, `{"diagnostic_capacity":2}`))
	}
	diag := `{"operation":"write","error_type":"IOError","message":"boom","timestamp":1}`
	P["PersistenceStore.diagnostics"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		e.must(p.RecordDiagnostic(fmReq[ish.PersistenceTelemetryRequest](e.t, diag)))
		return p.Diagnostics(ish.PersistenceTelemetryRequest{})
	}
	P["PersistenceStore.clear_diagnostics"] = func(e *fmEnv) (any, error) {
		return nil, e.persistence().ClearDiagnostics(ish.PersistenceTelemetryRequest{})
	}
	P["PersistenceStore.record_diagnostic"] = func(e *fmEnv) (any, error) {
		return nil, e.persistence().RecordDiagnostic(fmReq[ish.PersistenceTelemetryRequest](e.t, diag))
	}
	P["PersistenceStore.record_commit_latency"] = func(e *fmEnv) (any, error) {
		return nil, e.persistence().RecordCommitLatency(fmReq[ish.PersistenceTelemetryRequest](e.t, `{"elapsed_ms":12}`))
	}
	P["PersistenceStore.get_commit_latency_percentiles"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		e.must(p.RecordCommitLatency(fmReq[ish.PersistenceTelemetryRequest](e.t, `{"elapsed_ms":12}`)))
		return p.GetCommitLatencyPercentiles(ish.PersistenceTelemetryRequest{})
	}

	// ---------------- ContextStore ----------------
	cx := func(f func(e *fmEnv, s *ish.ContextStore) (any, error)) fmProbe {
		return func(e *fmEnv) (any, error) { return f(e, e.context()) }
	}
	P["ContextStore.set"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.Set(fmReq[ish.ContextSetRequest](e.t, `{"key":"k2","value":"v"}`))
	})
	P["ContextStore.get"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.Get(fmReq[ish.ContextGetRequest](e.t, `{"key":"note"}`))
	})
	P["ContextStore.has"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.Has(fmReq[ish.ContextHasRequest](e.t, `{"key":"note"}`))
	})
	P["ContextStore.delete"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.Delete(fmReq[ish.ContextDeleteRequest](e.t, `{"key":"note"}`))
	})
	P["ContextStore.tool_action"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.ToolAction(fmReq[ish.ContextToolActionRequest](e.t, `{"tool":"read_context","key":"note"}`))
	})
	P["ContextStore.list"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) { return s.List() })
	P["ContextStore.prompt"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) { return s.Prompt(ish.ContextPromptRequest{}) })
	P["ContextStore.inspect_document"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.InspectDocument(fmReq[ish.ContextDocumentInspectRequest](e.t, `{"key":"note"}`))
	})
	P["ContextStore.search_document"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.SearchDocument(fmReq[ish.ContextDocumentSearchRequest](e.t, `{"key":"note","query":"quartz"}`))
	})
	P["ContextStore.compare_document"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.CompareDocument(fmReq[ish.ContextDocumentCompareRequest](e.t, `{"key":"note","queries":[{"label":"a","query":"quartz"}]}`))
	})
	P["ContextStore.read_document"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.ReadDocument(fmReq[ish.ContextDocumentReadRequest](e.t, `{"key":"note","full":true}`))
	})
	P["ContextStore.document_stats"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.DocumentStats(fmReq[ish.ContextDocumentStatsRequest](e.t, `{"key":"note"}`))
	})
	P["ContextStore.read_lines"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.ReadLines(fmReq[ish.ContextReadLinesRequest](e.t, `{"key":"note","start_line":1,"end_line":2}`))
	})
	P["ContextStore.read_bytes"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.ReadBytes(fmReq[ish.ContextReadBytesRequest](e.t, `{"key":"note","offset":0,"limit":5}`))
	})
	P["ContextStore.read_formatted_slice"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.ReadFormattedSlice(fmReq[ish.ContextReadFormattedRequest](e.t, `{"key":"note","start_line":1,"end_line":2}`))
	})
	P["ContextStore.search_formatted"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.SearchFormatted(fmReq[ish.ContextSearchFormattedRequest](e.t, `{"key":"note","query":"Quartz"}`))
	})
	P["ContextStore.list_formatted"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) { return s.ListFormatted() })
	P["ContextStore.grep"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.Grep(fmReq[ish.ContextGrepRequest](e.t, `{"key":"note","pattern":"Quartz"}`))
	})
	P["ContextStore.append"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.Append(fmReq[ish.ContextAppendRequest](e.t, `{"key":"note","content":"more"}`))
	})
	P["ContextStore.replace_lines"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.ReplaceLines(fmReq[ish.ContextReplaceLinesRequest](e.t, `{"key":"note","start_line":1,"end_line":1,"replacement":"# Title"}`))
	})
	P["ContextStore.list_sections"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.ListSections(fmReq[ish.ContextSectionsRequest](e.t, `{"key":"note"}`))
	})
	P["ContextStore.section"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.Section(fmReq[ish.ContextSectionRequest](e.t, `{"key":"note","heading":"Guide"}`))
	})
	P["ContextStore.project"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.Project(fmReq[ish.ContextProjectRequest](e.t, `{"key":"cfg","path":"a.b"}`))
	})
	P["ContextStore.patch"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.Patch(fmReq[ish.ContextPatchRequest](e.t, `{"key":"cfg","path":"a.b","content":2}`))
	})
	P["ContextStore.blackboard_action"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) {
		return s.BlackboardAction(fmReq[ish.ContextBlackboardActionRequest](e.t, `{"action":"list"}`))
	})
	// The storage-backed methods resolve their directory from the handle (context.create storage_dir).
	bound := func(e *fmEnv) *ish.ContextStore {
		dir := e.t.TempDir()
		s, err := ish.NewContextStore(e.c, ish.ContextCreateRequest{StorageDir: &dir}, nil)
		e.must(err)
		e.t.Cleanup(func() { s.Close() })
		return s
	}
	P["ContextStore.agent_tools"] = func(e *fmEnv) (any, error) {
		return bound(e).AgentTools(ish.ContextAgentToolsRequest{})
	}
	P["ContextStore.check_storage_path"] = func(e *fmEnv) (any, error) {
		return bound(e).CheckStoragePath(ish.ContextCheckStoragePathRequest{Filename: "report.txt"})
	}
	P["ContextStore.write_file"] = func(e *fmEnv) (any, error) {
		return bound(e).WriteFile(ish.ContextFileWriteRequest{Filename: "out.txt", Content: "payload"})
	}
	P["ContextStore.read_file"] = func(e *fmEnv) (any, error) {
		s := bound(e)
		_, err := s.WriteFile(ish.ContextFileWriteRequest{Filename: "in.txt", Content: "payload"})
		e.must(err)
		return s.ReadFile(ish.ContextFileReadRequest{Filename: "in.txt"})
	}
	P["ContextStore.clear"] = cx(func(e *fmEnv, s *ish.ContextStore) (any, error) { return nil, s.Clear() })

	// ---------------- MemoryStore ----------------
	P["MemoryStore.store"] = func(e *fmEnv) (any, error) {
		return nil, e.memory().Store(fmReq[ish.MemoryStoreRequest](e.t, `{"key":"k2","content":"v2"}`))
	}
	P["MemoryStore.get"] = func(e *fmEnv) (any, error) { return e.memory().Get(fmReq[ish.MemoryGetRequest](e.t, `{"key":"k"}`)) }
	P["MemoryStore.search"] = func(e *fmEnv) (any, error) {
		return e.memory().Search(fmReq[ish.MemorySearchRequest](e.t, `{"query":"reusable"}`))
	}
	P["MemoryStore.recall_formatted"] = func(e *fmEnv) (any, error) {
		return e.memory().RecallFormatted(fmReq[ish.MemoryRecallRequest](e.t, `{"query":"reusable"}`))
	}
	P["MemoryStore.get_system_prompt_block"] = func(e *fmEnv) (any, error) { return e.memory().GetSystemPromptBlock() }
	P["MemoryStore.clear"] = func(e *fmEnv) (any, error) { return nil, e.memory().Clear() }

	// ---------------- EvaluationClient ----------------
	ev := func(f func(e *fmEnv, s *ish.EvaluationClient) (any, error)) fmProbe {
		return func(e *fmEnv) (any, error) { return f(e, ish.NewEvaluationClient(e.c)) }
	}
	P["EvaluationClient.parse_jsonl"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.ParseJsonl(fmReq[ish.EvalParseJsonlRequest](e.t, `{"text":"{\"id\":\"a\",\"input\":\"x\"}\n"}`))
	})
	P["EvaluationClient.format_scoreboard"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.FormatScoreboard(fmReq[ish.EvalFormatScoreboardRequest](e.t, `{"suite":{"passed":1,"total":1,"accuracy_pct":100.0,"avg_duration_ms":2.5,"total_tokens":5,"results":[{"case_id":"a","passed":true,"turns":1,"duration_ms":2.5,"tokens":5,"tools_called":[],"failure_reasons":[]}]}}`))
	})
	P["EvaluationClient.case_id"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.CaseId(fmReq[ish.EvalCaseIdRequest](e.t, `{"input":"q1"}`))
	})
	P["EvaluationClient.normalize_concurrency"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.NormalizeConcurrency(fmReq[ish.EvalNormalizeConcurrencyRequest](e.t, `{"concurrency":3}`))
	})
	P["EvaluationClient.validate_cases"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.ValidateCases(fmReq[ish.EvalValidateCasesRequest](e.t, `{"cases":[{"id":"a","input":"x"}]}`))
	})
	P["EvaluationClient.evaluate_case"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.EvaluateCase(fmReq[ish.EvalCaseRequest](e.t, `{"case":{"id":"c1","input":"q","expected_output_contains":"4"},"content":"the answer is 42","history":[],"duration_ms":3,"total_tokens":4}`))
	})
	P["EvaluationClient.assert_case"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.AssertCase(fmReq[ish.EvalAssertRequest](e.t, `{"content":"hello world","expected_output_contains":"hello","turns":1}`))
	})
	P["EvaluationClient.aggregate"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.Aggregate(fmReq[ish.EvalAggregateRequest](e.t, `{"results":[{"case_id":"a","passed":true,"turns":1,"duration_ms":2,"tokens":5,"tools_called":[],"failure_reasons":[]}]}`))
	})
	P["EvaluationClient.build_suite"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.BuildSuite(fmReq[ish.EvalSuiteRequest](e.t, `{"cases":`+fmArtifactCases+`}`))
	})
	P["EvaluationClient.prepare_run"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.PrepareRun(fmReq[ish.EvalRunPrepareRequest](e.t, `{"cases":[{"id":"a","input":"x"}],"concurrency":2}`))
	})
	P["EvaluationClient.record_run_case"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.RecordRunCase(fmReq[ish.EvalRunRecordCaseRequest](e.t, `{"case":{"id":"a","input":"x","expected_output_contains":"y"},"agent_result":{"content":"y","history":[]},"duration_ms":2}`))
	})
	P["EvaluationClient.finish_run"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.FinishRun(fmReq[ish.EvalRunFinishRequest](e.t, `{"status":"completed","cases":[{"id":"good","input":"q1","expected_output_contains":"42"}],"captures":[{"id":"good","observed":{"content":"Answer 42","history":[],"duration_ms":2}}]}`))
	})
	P["EvaluationClient.replay_artifact"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.ReplayArtifact(fmReq[ish.EvalReplayArtifactRequest](e.t, `{"artifact":`+e.artifact()+`}`))
	})
	P["EvaluationClient.aggregate_by_tag"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.AggregateByTag(fmReq[ish.EvalAggregateByTagRequest](e.t, `{"artifact":`+e.artifact()+`}`))
	})
	P["EvaluationClient.quality_gate"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.QualityGate(fmReq[ish.EvalQualityGateRequest](e.t, `{"artifact":`+e.artifact()+`,"policy":{"min_pass_rate_pct":50}}`))
	})
	P["EvaluationClient.diff"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		a := fmJSONString(e.artifact())
		return s.Diff(fmReq[ish.EvalDiffRequest](e.t, `{"before_artifact_json":`+a+`,"after_artifact_json":`+a+`}`))
	})
	runStore := func(e *fmEnv) string { return e.persistence().Handle }
	P["EvaluationClient.save_run"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.SaveRun(fmReq[ish.EvalRunSaveRequest](e.t, `{"handle":`+fmJSONString(runStore(e))+`,"run_id":"r1","artifact_json":`+fmJSONString(e.artifact())+`}`))
	})
	P["EvaluationClient.claim_run"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.ClaimRun(fmReq[ish.EvalRunClaimRequest](e.t, `{"handle":`+fmJSONString(runStore(e))+`,"run_id":"r1"}`))
	})
	P["EvaluationClient.release_run_claim"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		h := fmJSONString(runStore(e))
		_, err := s.ClaimRun(fmReq[ish.EvalRunClaimRequest](e.t, `{"handle":`+h+`,"run_id":"r1"}`))
		e.must(err)
		return s.ReleaseRunClaim(fmReq[ish.EvalRunReleaseRequest](e.t, `{"handle":`+h+`,"run_id":"r1"}`))
	})
	P["EvaluationClient.save_claimed_run"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		h := fmJSONString(runStore(e))
		_, err := s.ClaimRun(fmReq[ish.EvalRunClaimRequest](e.t, `{"handle":`+h+`,"run_id":"r1"}`))
		e.must(err)
		return s.SaveClaimedRun(fmReq[ish.EvalRunSaveClaimedRequest](e.t, `{"handle":`+h+`,"run_id":"r1","artifact_json":`+fmJSONString(e.artifact())+`}`))
	})
	saveRun := func(e *fmEnv, s *ish.EvaluationClient) string {
		h := fmJSONString(runStore(e))
		_, err := s.SaveRun(fmReq[ish.EvalRunSaveRequest](e.t, `{"handle":`+h+`,"run_id":"r1","artifact_json":`+fmJSONString(e.artifact())+`}`))
		e.must(err)
		return h
	}
	P["EvaluationClient.get_run"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.GetRun(fmReq[ish.EvalRunGetRequest](e.t, `{"handle":`+saveRun(e, s)+`,"run_id":"r1"}`))
	})
	P["EvaluationClient.list_runs"] = ev(func(e *fmEnv, s *ish.EvaluationClient) (any, error) {
		return s.ListRuns(fmReq[ish.EvalRunListRequest](e.t, `{"handle":`+saveRun(e, s)+`}`))
	})

	// ---------------- Sandbox ----------------
	sbx := func(f func(e *fmEnv, s *ish.Sandbox) (any, error)) fmProbe {
		return func(e *fmEnv) (any, error) { return f(e, e.sandbox()) }
	}
	P["Sandbox.resolve"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.Resolve(fmReq[ish.SandboxResolveRequest](e.t, `{"path":"a.txt"}`))
	})
	P["Sandbox.read_file"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.ReadFile(fmReq[ish.SandboxReadFileRequest](e.t, `{"path":"a.txt"}`))
	})
	P["Sandbox.write_file"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.WriteFile(fmReq[ish.SandboxWriteFileRequest](e.t, `{"path":"b.txt","content":"x"}`))
	})
	P["Sandbox.edit_file"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.EditFile(fmReq[ish.SandboxEditFileRequest](e.t, `{"path":"a.txt","target":"first","replacement":"third"}`))
	})
	P["Sandbox.delete"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.Delete(fmReq[ish.SandboxDeleteRequest](e.t, `{"path":"a.txt"}`))
	})
	P["Sandbox.list"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.List(fmReq[ish.SandboxLsRequest](e.t, `{"path":"."}`))
	})
	P["Sandbox.glob"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.Glob(fmReq[ish.SandboxGlobRequest](e.t, `{"pattern":"*.txt"}`))
	})
	P["Sandbox.grep"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.Grep(fmReq[ish.SandboxGrepRequest](e.t, `{"query":"first"}`))
	})
	P["Sandbox.evaluate_expression"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.EvaluateExpression(fmReq[ish.SandboxEvalExpressionRequest](e.t, `{"code":"1 + 2"}`))
	})
	P["Sandbox.process_options"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.ProcessOptions(fmReq[ish.SandboxProcessOptionsRequest](e.t, `{"default_timeout":5}`))
	})
	P["Sandbox.format_process_output"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.FormatProcessOutput(fmReq[ish.SandboxProcessFormatRequest](e.t, `{"stdout":"out","stderr":"","exit_code":0,"timed_out":false}`))
	})
	P["Sandbox.execute_process"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.ExecuteProcess(fmReq[ish.SandboxProcessExecuteRequest](e.t, `{"command":"echo hi","timeout_ms":5000}`))
	})
	P["Sandbox.execute"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.Execute(fmReq[ish.SandboxExecuteRequest](e.t, `{"command":"echo hi","timeout":5}`))
	})
	P["Sandbox.assess_profile"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.AssessProfile(fmReq[ish.SandboxAssessRequest](e.t, `{"profile":{"network":"deny","required_isolation":"process"},"capabilities":{"backend":"b","isolation_level":"process","deny_network":true}}`))
	})
	wasm := base64.StdEncoding.EncodeToString([]byte{0, 'a', 's', 'm', 1, 0, 0, 0,
		1, 8, 2, 0x60, 1, 0x7f, 0, 0x60, 0, 0,
		2, 0x24, 1, 22, 'w', 'a', 's', 'i', '_', 's', 'n', 'a', 'p', 's', 'h', 'o', 't', '_', 'p', 'r', 'e', 'v', 'i', 'e', 'w', '1',
		9, 'p', 'r', 'o', 'c', '_', 'e', 'x', 'i', 't', 0, 0,
		3, 2, 1, 1,
		7, 10, 1, 6, '_', 's', 't', 'a', 'r', 't', 0, 1,
		10, 8, 1, 6, 0, 0x41, 7, 0x10, 0, 0x0b})
	P["Sandbox.run_wasi_module"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		return s.RunWasiModule(ish.SandboxWasmExecuteRequest{ModuleB64: wasm})
	})

	// ---------------- HttpServerPolicy ----------------
	hp := func(f func(e *fmEnv, s *ish.HttpServerPolicy) (any, error)) fmProbe {
		return func(e *fmEnv) (any, error) { return f(e, ish.NewHttpServerPolicy(e.c)) }
	}
	P["HttpServerPolicy.validate_bind"] = hp(func(e *fmEnv, s *ish.HttpServerPolicy) (any, error) {
		return s.ValidateBind(fmReq[ish.ServerValidateBindRequest](e.t, `{"host":"127.0.0.1","has_auth_token":false}`))
	})
	P["HttpServerPolicy.validate_request"] = hp(func(e *fmEnv, s *ish.HttpServerPolicy) (any, error) {
		return s.ValidateRequest(fmReq[ish.ServerValidateRequestRequest](e.t, `{"authorization":"Bearer t","auth_token":"t","content_length":1,"max_body_bytes":10}`))
	})
	P["HttpServerPolicy.plan_route"] = hp(func(e *fmEnv, s *ish.HttpServerPolicy) (any, error) {
		return s.PlanRoute(fmReq[ish.ServerRouteRequest](e.t, `{"method":"POST","target":"/run","body":"{\"prompt\":\"hello\"}"}`))
	})
	P["HttpServerPolicy.response_plan"] = hp(func(e *fmEnv, s *ish.HttpServerPolicy) (any, error) {
		return s.ResponsePlan(fmReq[ish.ServerResponsePlanRequest](e.t, `{"outcome":"ok","data":{"ok":true}}`))
	})
	P["HttpServerPolicy.stream_plan"] = hp(func(e *fmEnv, s *ish.HttpServerPolicy) (any, error) {
		return s.StreamPlan(fmReq[ish.ServerStreamPlanRequest](e.t, `{"format":"sse"}`))
	})
	P["HttpServerPolicy.stream_record"] = hp(func(e *fmEnv, s *ish.HttpServerPolicy) (any, error) {
		return s.StreamRecord(fmReq[ish.ServerStreamRecordRequest](e.t, `{"format":"sse","event_source":"agent","data":{"event_type":"delta","text":"x"}}`))
	})
	P["HttpServerPolicy.sse_frame"] = hp(func(e *fmEnv, s *ish.HttpServerPolicy) (any, error) {
		return s.SseFrame(fmReq[ish.ServerSseFrameRequest](e.t, `{"event_type":"delta","data":{"a":1}}`))
	})
	P["HttpServerPolicy.json_body"] = hp(func(e *fmEnv, s *ish.HttpServerPolicy) (any, error) {
		return s.JsonBody(fmReq[ish.ServerJsonBodyRequest](e.t, `{"data":{"a":1}}`))
	})
	P["HttpServerPolicy.notify_webhook"] = hp(func(e *fmEnv, s *ish.HttpServerPolicy) (any, error) {
		return s.NotifyWebhook(fmReq[ish.ServerNotifyWebhookRequest](e.t, `{"url":"http://127.0.0.1:9/hook","snapshot_id":"s1","reason":"r","action":{"tool":"write"},"timeout_seconds":1,"allow_private_hosts":true}`))
	})
	P["HttpServerPolicy.configure_webhooks"] = hp(func(e *fmEnv, s *ish.HttpServerPolicy) (any, error) {
		return s.ConfigureWebhooks(fmReq[ish.ServerConfigureWebhooksRequest](e.t, `{"max_in_flight":16}`))
	})

	// ---------------- DataPlanePolicy ----------------
	dpol := func(f func(e *fmEnv, s *ish.DataPlanePolicy) (any, error)) fmProbe {
		return func(e *fmEnv) (any, error) {
			s, err := ish.NewDataPlanePolicy(e.c, fmReq[ish.DataPolicyCreateRequest](e.t, `{"mask_secrets":true,"rules":[{"agent_pattern":"worker","source_tool_pattern":"fetch","target_tool_pattern":"summarize","mode":"allow"}],"default_mode":"deny"}`))
			e.must(err)
			e.t.Cleanup(func() { _ = s.Close() })
			return f(e, s)
		}
	}
	P["DataPlanePolicy.check"] = dpol(func(e *fmEnv, s *ish.DataPlanePolicy) (any, error) {
		return s.Check(fmReq[ish.DataPolicyCheckRequest](e.t, `{"agent_name":"worker","source_tool":"fetch","target_tool":"summarize"}`))
	})
	P["DataPlanePolicy.sanitize"] = dpol(func(e *fmEnv, s *ish.DataPlanePolicy) (any, error) {
		return s.Sanitize(fmReq[ish.DataPolicySanitizeRequest](e.t, `{"payload":"password=hunter2"}`))
	})
	P["DataPlanePolicy.sanitize_nested"] = dpol(func(e *fmEnv, s *ish.DataPlanePolicy) (any, error) {
		return s.SanitizeNested(fmReq[ish.DataPolicySanitizeNestedRequest](e.t, `{"value":{"a":["password=hunter2"]}}`))
	})
	P["DataPlanePolicy.normalize_callback_result"] = dpol(func(e *fmEnv, s *ish.DataPlanePolicy) (any, error) {
		return s.NormalizeCallbackResult(fmReq[ish.DataPolicyNormalizeCallbackResultRequest](e.t, `{"action":"sanitize","result":{"allowed":true,"sanitized_payload":"clean"}}`))
	})
	P["DataPlanePolicy.payload_length"] = dpol(func(e *fmEnv, s *ish.DataPlanePolicy) (any, error) {
		return s.PayloadLength(fmReq[ish.DataPolicyPayloadLengthRequest](e.t, `{"payload":"é🙂"}`))
	})

	// ---------------- PermissionsManager ----------------
	pm := func(f func(e *fmEnv, s *ish.PermissionsManager) (any, error)) fmProbe {
		return func(e *fmEnv) (any, error) {
			s, err := ish.NewPermissionsManager(e.c, fmReq[ish.PermissionsCreateRequest](e.t, `{"default_mode":"allow","rules":[{"paths":["/vault/**"],"operations":["read"],"mode":"deny"}]}`))
			e.must(err)
			e.t.Cleanup(func() { _ = s.Close() })
			return f(e, s)
		}
	}
	P["PermissionsManager.explain"] = pm(func(e *fmEnv, s *ish.PermissionsManager) (any, error) {
		return s.Explain(fmReq[ish.PermissionsCheckRequest](e.t, `{"operation":"read","path":"/vault/a.txt"}`))
	})
	P["PermissionsManager.check"] = pm(func(e *fmEnv, s *ish.PermissionsManager) (any, error) {
		return s.Check(fmReq[ish.PermissionsCheckRequest](e.t, `{"operation":"read","path":"/vault/a.txt"}`))
	})
	P["PermissionsManager.check_file_tool"] = pm(func(e *fmEnv, s *ish.PermissionsManager) (any, error) {
		return s.CheckFileTool(fmReq[ish.PermissionsCheckFileToolRequest](e.t, `{"tool_name":"read_file","path":"/vault/a.txt"}`))
	})
	P["PermissionsManager.explain_file_tool"] = pm(func(e *fmEnv, s *ish.PermissionsManager) (any, error) {
		return s.ExplainFileTool(fmReq[ish.PermissionsExplainFileToolRequest](e.t, `{"tool_name":"read_file","path":"/vault/a.txt"}`))
	})
	P["PermissionsManager.check_tool_call"] = pm(func(e *fmEnv, s *ish.PermissionsManager) (any, error) {
		return s.CheckToolCall(fmReq[ish.PermissionsCheckToolCallRequest](e.t, `{"tool_name":"read_file","input_payload":{"path":"/vault/a.txt"}}`))
	})

	// ---------------- restored surface (u-surface B1) ----------------
	P["DataPlanePolicy.describe"] = dpol(func(e *fmEnv, s *ish.DataPlanePolicy) (any, error) { return s.Describe() })
	P["DataPlanePolicy.check_with_engine"] = dpol(func(e *fmEnv, s *ish.DataPlanePolicy) (any, error) {
		return s.CheckWithEngine(context.Background(), fmReq[ish.DataPolicyEngineCheckRequest](e.t, `{"agent_name":"worker","source_tool":"fetch","target_tool":"summarize"}`), nil)
	})
	P["DataPlanePolicy.sanitize_with_engine"] = dpol(func(e *fmEnv, s *ish.DataPlanePolicy) (any, error) {
		engine := func(_ context.Context, args map[string]any) (any, error) {
			return map[string]any{"allowed": true, "sanitized_payload": fmt.Sprint("engine:", args["payload"])}, nil
		}
		return s.SanitizeWithEngine(context.Background(), fmReq[ish.DataPolicyEngineSanitizeRequest](e.t, `{"payload":"password=hunter2"}`), ish.HostFunc(engine))
	})
	P["DataPlanePolicy.unmask_with_engine"] = dpol(func(e *fmEnv, s *ish.DataPlanePolicy) (any, error) {
		masker, _, err := handleOf(e.c)(e.c.SecurityMaskerCreate(ish.SecurityMaskerCreateRequest{}))
		e.must(err)
		e.t.Cleanup(func() { _ = masker.Close() })
		registered, err := masker.c.SecurityMaskerRegister(ish.SecurityMaskerRegisterRequest{Handle: masker.ID, Secret: ptr("hunter2-secret")})
		e.must(err)
		return s.UnmaskWithEngine(context.Background(), ish.DataPolicyEngineUnmaskRequest{MaskerHandle: masker.ID, Value: map[string]any{"a": registered.Reference}}, nil)
	})
	P["PermissionsManager.describe"] = pm(func(e *fmEnv, s *ish.PermissionsManager) (any, error) { return s.Describe() })
	P["ToolDefinitions.to_openai_tool"] = func(e *fmEnv) (any, error) {
		return ish.NewToolDefinitions(e.c).ToOpenaiTool(fmReq[ish.ToolOpenaiToolRequest](e.t, `{"name":"lookup","description":"Find","parameters_schema":{"type":"object","properties":{"q":{"type":"string"}}}}`))
	}

	// ---------------- DocumentIndex ----------------
	di := func(f func(e *fmEnv, s *ish.DocumentIndex) (any, error)) fmProbe {
		return func(e *fmEnv) (any, error) {
			s, err := ish.NewDocumentIndex(e.c, fmReq[ish.DocumentIndexCreateRequest](e.t, `{"source":"service:\n  name: ledger\n  retries: 4\n"}`))
			e.must(err)
			e.t.Cleanup(func() { _ = s.Close() })
			return f(e, s)
		}
	}
	P["DocumentIndex.inspect"] = di(func(e *fmEnv, s *ish.DocumentIndex) (any, error) { return s.Inspect() })
	P["DocumentIndex.search"] = di(func(e *fmEnv, s *ish.DocumentIndex) (any, error) {
		return s.Search(fmReq[ish.DocumentIndexSearchRequest](e.t, `{"query":"ledger"}`))
	})
	P["DocumentIndex.compare"] = di(func(e *fmEnv, s *ish.DocumentIndex) (any, error) {
		return s.Compare(fmReq[ish.DocumentIndexCompareRequest](e.t, `{"queries":[{"label":"name","query":"ledger"}]}`))
	})
	P["DocumentIndex.read"] = di(func(e *fmEnv, s *ish.DocumentIndex) (any, error) {
		return s.Read(fmReq[ish.DocumentIndexReadRequest](e.t, `{"path":"service.name"}`))
	})
	P["DocumentIndex.stats"] = di(func(e *fmEnv, s *ish.DocumentIndex) (any, error) { return s.Stats() })

	// ---------------- SkillCatalog ----------------
	sk := func(f func(e *fmEnv, s *ish.SkillCatalog, dir string) (any, error)) fmProbe {
		return func(e *fmEnv) (any, error) { s, dir := e.skills(); return f(e, s, dir) }
	}
	P["SkillCatalog.register"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return nil, s.Register(fmReq[ish.SkillsRegisterRequest](e.t, `{"name":"extra","description":"d","content":"c"}`))
	})
	P["SkillCatalog.add_search_path"] = func(e *fmEnv) (any, error) {
		s, err := ish.NewSkillCatalog(e.c)
		e.must(err)
		defer s.Close()
		dir := e.t.TempDir()
		e.must(os.MkdirAll(filepath.Join(dir, "demo"), 0o755))
		e.must(os.WriteFile(filepath.Join(dir, "demo", "SKILL.md"), []byte("---\nname: demo\ndescription: Demo skill\n---\nBody.\n"), 0o644))
		return s.AddSearchPath(ish.SkillsAddSearchPathRequest{Path: &dir})
	}
	P["SkillCatalog.remove"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return s.Remove(fmReq[ish.SkillsRemoveRequest](e.t, `{"name":"demo"}`))
	})
	P["SkillCatalog.get"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return s.Get(fmReq[ish.SkillsGetRequest](e.t, `{"name":"demo"}`))
	})
	P["SkillCatalog.bind_tool"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return s.BindTool(fmReq[ish.SkillsBindToolRequest](e.t, `{"tool":{"name":"lookup"},"skill_name":"demo"}`))
	})
	P["SkillCatalog.list"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) { return s.List() })
	P["SkillCatalog.search"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return s.Search(fmReq[ish.SkillsSearchRequest](e.t, `{"query":"demo"}`))
	})
	P["SkillCatalog.get_catalog_prompt"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return s.GetCatalogPrompt(ish.SkillsPromptRequest{})
	})
	P["SkillCatalog.activate_stateless"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return s.ActivateStateless(fmReq[ish.SkillsActivateStatelessRequest](e.t, `{"name":"demo","active_skills":[]}`))
	})
	P["SkillCatalog.format_activation"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return s.FormatActivation(fmReq[ish.SkillsActivationFormatRequest](e.t, `{"name":"demo","content":"Body."}`))
	})
	P["SkillCatalog.activate"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return s.Activate(fmReq[ish.SkillsActivateRequest](e.t, `{"name":"demo"}`))
	})
	P["SkillCatalog.active_skills"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		_, err := s.Activate(fmReq[ish.SkillsActivateRequest](e.t, `{"name":"demo"}`))
		e.must(err)
		return s.ActiveSkills()
	})
	P["SkillCatalog.deactivate"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		for _, n := range []string{"demo", "other"} {
			_, err := s.Activate(fmReq[ish.SkillsActivateRequest](e.t, `{"name":"`+n+`"}`))
			e.must(err)
		}
		return s.Deactivate(fmReq[ish.SkillsDeactivateRequest](e.t, `{"name":"demo"}`))
	})
	P["SkillCatalog.activation_transition"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return s.ActivationTransition(fmReq[ish.SkillsActivationTransitionRequest](e.t, `{"active_skills":[],"skill_name":"demo","action":"activate"}`))
	})
	P["SkillCatalog.list_files"] = sk(func(e *fmEnv, s *ish.SkillCatalog, dir string) (any, error) {
		return s.ListFiles(fmReq[ish.SkillsListFilesRequest](e.t, `{"skill_dir":`+fmJSONString(filepath.Join(dir, "demo"))+`,"subdir":"references"}`))
	})
	P["SkillCatalog.read_reference"] = sk(func(e *fmEnv, s *ish.SkillCatalog, dir string) (any, error) {
		return s.ReadReference(fmReq[ish.SkillsReadReferenceRequest](e.t, `{"skill_dir":`+fmJSONString(filepath.Join(dir, "demo"))+`,"skill_name":"demo","relative_path":"references/ref.md"}`))
	})
	P["SkillCatalog.parse_markdown"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return s.ParseMarkdown(fmReq[ish.SkillsParseMarkdownRequest](e.t, `{"content":"---\nname: a\ndescription: d\n---\nbody"}`))
	})
	P["SkillCatalog.attach_prompt"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		return s.AttachPrompt(fmReq[ish.SkillsAttachPromptRequest](e.t, `{"prompt":"base","catalog_prompt":"catalog"}`))
	})

	// ---------------- tool shortcuts and conveniences added to close the migration gaps ----------------
	names := func(tools []map[string]any) []string {
		out := make([]string, 0, len(tools))
		for _, tool := range tools {
			out = append(out, fmt.Sprint(tool["name"], tool["description"]))
		}
		return out
	}
	P["MemoryStore.agent_tools"] = func(e *fmEnv) (any, error) {
		tools, err := e.memory().AgentTools()
		out := make([]string, 0, len(tools))
		for _, tool := range tools {
			out = append(out, tool.Name+tool.Description)
		}
		return out, err
	}
	P["Sandbox.agent_tools"] = sbx(func(e *fmEnv, s *ish.Sandbox) (any, error) {
		tools, err := s.AgentTools(ish.SandboxToolsRequest{})
		return names(tools), err
	})
	P["SkillCatalog.agent_tools"] = sk(func(e *fmEnv, s *ish.SkillCatalog, _ string) (any, error) {
		tools, err := s.AgentTools(ish.SkillsAgentToolsRequest{})
		return names(tools), err
	})
	P["PersistenceStore.execution_claims"] = func(e *fmEnv) (any, error) {
		p := e.persistence()
		// A host step that fails leaves an uncertain execution claim behind.
		_, err := e.c.WorkflowCallbackStepRunHandler(context.Background(), ish.WorkflowCallbackStepRunRequest{
			Handle: p.Handle, WorkflowId: "w1", StepName: "charge", StepKey: "charge-1", Input: map[string]any{"amount": 7},
		}, ish.ExecutorFunc(func(context.Context, any) (any, error) { return nil, errors.New("boom") }))
		if err == nil {
			e.t.Fatal("expected the host step to fail")
		}
		return p.ExecutionClaims(fmReq[ish.PersistenceWorkflowStepsRequest](e.t, `{"workflow_id":"w1"}`))
	}
	P["DecisionsClient.decide"] = func(e *fmEnv) (any, error) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = io.ReadAll(r.Body)
			w.Header().Set("content-type", "application/json")
			_, _ = w.Write([]byte(`{"answers":[{"name":"c","choice":"yes","confidence":0.9}],"usage":{"input_tokens":5,"output_tokens":3}}`))
		}))
		defer srv.Close()
		d := ish.NewDecisionsClient(e.c, ish.DecisionsClientDefaults{Provider: ptr("openai"), Model: ptr("m"), BaseUrl: ptr(srv.URL), ApiKey: ptr("k")})
		return d.Decide(ish.ModelDecideRequest{Input: "pick", Questions: []ish.ModelDecideRequestQuestionsItem{{Type: "choice", Name: "c", Instructions: "i", Choices: []string{"yes", "no"}}}})
	}
	session := func(e *fmEnv) *ish.ApprovalResumeSession {
		p := e.persistence()
		snapshot := map[string]any{
			"snapshot_id": "snap_s", "trace_id": "tr_s", "status": "pending_approval", "step_index": 0,
			"history_json": "[]", "pending_actions_json": `[{"id":"call_1","name":"write","arguments":{}}]`,
		}
		e.must(p.SaveSnapshot(ish.PersistenceSnapshotSaveRequest{SnapshotId: ptr("snap_s"), Payload: snapshot}))
		s, err := ish.NewApprovalResumeSession(e.c, ish.ApprovalResumeSessionBeginRequest{SnapshotId: "snap_s"}, p)
		e.must(err)
		e.t.Cleanup(func() { _ = s.Close() })
		return s
	}
	P["ApprovalResumeSession.state"] = func(e *fmEnv) (any, error) {
		st, err := session(e).State()
		if err != nil {
			return nil, err
		}
		return []any{st.SnapshotId, st.Revision, st.Finished, st.Snapshot["status"], st.Plan["status"], len(st.ClaimToken)}, nil
	}
	P["ApprovalResumeSession.save_progress"] = func(e *fmEnv) (any, error) {
		return session(e).SaveProgress(ish.ApprovalResumeSessionSaveProgressRequest{History: []map[string]any{}})
	}
	P["ApprovalResumeSession.inspect"] = func(e *fmEnv) (any, error) {
		return session(e).Inspect(ish.ApprovalResumeSessionInspectRequest{VerifyEnvironment: ptr(false)})
	}
	P["ApprovalResumeSession.settle"] = func(e *fmEnv) (any, error) {
		return session(e).Settle(ish.ApprovalResumeSessionSettleRequest{Outcome: "completed", History: []any{}})
	}
	P["ApprovalResumeSession.history"] = func(e *fmEnv) (any, error) {
		return session(e).History(fmReq[ish.ApprovalResumeHistoryRequest](e.t, `{"history":[{"role":"user","content":"go"}],"actions":[{"id":"call_1","name":"write","arguments":{}}],"action_results":[{"id":"call_1","content":"done"}]}`))
	}
	P["ApprovalResumeSession.finish"] = func(e *fmEnv) (any, error) {
		return session(e).Finish(ish.ApprovalResumeSessionFinishRequest{})
	}
	P["ControlPlaneServer.status"] = func(e *fmEnv) (any, error) {
		port, workspace, key := int64(0), e.t.TempDir(), "go-mutation-control-plane-admin-key-00001"
		server, err := ish.NewControlPlaneServer(e.c, ish.ControlPlaneStartRequest{Port: &port, Workspace: &workspace, AdminApiKey: &key})
		e.must(err)
		e.t.Cleanup(func() { _ = server.Close() })
		st, err := server.Status()
		if err != nil {
			return nil, err
		}
		// Port, url and uptime differ between runs; compare what is stable.
		return []any{st.Running, st.Host, st.Handle == server.Handle, st.Address == server.Address, st.Url == server.Url}, nil
	}
	P["ControlPlaneServer.stop"] = func(e *fmEnv) (any, error) {
		port, workspace, key := int64(0), e.t.TempDir(), "go-mutation-control-plane-admin-key-00002"
		server, err := ish.NewControlPlaneServer(e.c, ish.ControlPlaneStartRequest{Port: &port, Workspace: &workspace, AdminApiKey: &key})
		e.must(err)
		timeout := int64(2000)
		out, err := server.Stop(ish.ControlPlaneStopRequest{TimeoutMs: &timeout})
		if err != nil {
			return nil, err
		}
		return []any{out.Stopped, out.Drained, server.Port > 0, server.Host}, nil
	}
	fmRestoredProbes(P)
	fmSurfaceProbes(P)
	fmObservabilityMcpProbes(P)
	return P
}

// ---------------- Restored 0.1.2 facades: DurableWorkflow, RunnerCheckpointStore, ProgressiveContext, BoundedMailbox, ... ----------------

func (e *fmEnv) workflow() *ish.DurableWorkflow {
	w, err := ish.NewDurableWorkflow(nil, "w1", ish.PersistenceCreateRequest{}, e.persistence())
	e.must(err)
	return w
}

// gated runs a host step that needs approval and returns the snapshot Rust parked it under.
func (e *fmEnv) gated(w *ish.DurableWorkflow, key string) string {
	out, err := w.RunHostStep(context.Background(), ish.WorkflowCallbackStepRunRequest{StepName: key, StepKey: key, RequiresApproval: ptr(true)},
		ish.ExecutorFunc(func(context.Context, any) (any, error) { return 1, nil }))
	e.must(err)
	if out.SnapshotId == nil {
		e.t.Fatalf("gated step %s returned no snapshot: %+v", key, out)
	}
	return *out.SnapshotId
}

// ranWorkflow has one completed step and one claim left by a failed host step.
func (e *fmEnv) ranWorkflow() *ish.DurableWorkflow {
	w := e.workflow()
	_, err := w.RunHostStep(context.Background(), ish.WorkflowCallbackStepRunRequest{StepName: "charge", StepKey: "charge-1", Input: map[string]any{"amount": 7}},
		ish.ExecutorFunc(func(context.Context, any) (any, error) { return map[string]any{"ok": 1}, nil }))
	e.must(err)
	_, _ = w.RunHostStep(context.Background(), ish.WorkflowCallbackStepRunRequest{StepName: "flaky", StepKey: "flaky-1"},
		ish.ExecutorFunc(func(context.Context, any) (any, error) { return nil, errors.New("boom") }))
	return w
}

// checkpoints leaves an in-flight runner checkpoint for run-1 (its model call failed).
func (e *fmEnv) checkpoints() *ish.RunnerCheckpointStore {
	store, err := ish.NewRunnerCheckpointStore(nil, ish.PersistenceCreateRequest{}, e.persistence())
	e.must(err)
	_, _ = e.c.Run(context.Background(), ish.AgentRequest{
		AgentName: ptr("cp"), UserPrompt: ptr("run"), PersistenceHandle: ptr(store.Handle), CheckpointRunId: ptr("run-1"),
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return nil, errors.New("outage") })})
	return store
}

func (e *fmEnv) mailbox() *ish.BoundedMailbox {
	m, err := ish.NewBoundedMailbox(e.c, fmReq[ish.EventsMailboxCreateRequest](e.t, `{"max_queue_messages":1,"overflow_policy":"drop_oldest"}`))
	e.must(err)
	e.t.Cleanup(func() { _ = m.Close() })
	_, err = m.Send(fmReq[ish.EventsMailboxSendRequest](e.t, `{"topic":"t","payload":{"n":1}}`))
	e.must(err)
	return m
}

// checkpointView keeps what is stable across runs (ids and trace ids differ).
func checkpointView(cp map[string]any) any {
	if cp == nil {
		return nil
	}
	return []any{cp["status"], cp["sequence"], cp["revision"]}
}

func fmRestoredProbes(P map[string]fmProbe) {
	P["DurableWorkflow.run_step"] = func(e *fmEnv) (any, error) {
		return e.workflow().RunStep(fmReq[ish.WorkflowRunStepRequest](e.t, `{"step_name":"cache","step_key":"cache-1","operation":"model.cacheable_text","input":{"content":"hello"}}`))
	}
	P["DurableWorkflow.step_key"] = func(e *fmEnv) (any, error) {
		return e.workflow().StepKey(fmReq[ish.WorkflowStepKeyRequest](e.t, `{"step_name":"charge","position":0,"input":{"amount":3}}`))
	}
	P["DurableWorkflow.decide_step"] = func(e *fmEnv) (any, error) {
		return e.workflow().DecideStep(fmReq[ish.WorkflowStepDecisionRequest](e.t, `{"input":{"a":1},"status":"completed","stored_input":{"a":1},"stored_output":{"b":2}}`))
	}
	P["DurableWorkflow.retry_policy"] = func(e *fmEnv) (any, error) {
		return e.workflow().RetryPolicy(fmReq[ish.WorkflowRetryPolicyRequest](e.t, `{"retries":2,"backoff_seconds":0.5,"backoff_factor":2,"failed_attempt":1}`))
	}
	P["DurableWorkflow.approve"] = func(e *fmEnv) (any, error) {
		w := e.workflow()
		return nil, w.Approve(ish.WorkflowApproveRequest{SnapshotId: e.gated(w, "gate-a")})
	}
	P["DurableWorkflow.reject"] = func(e *fmEnv) (any, error) {
		w := e.workflow()
		return nil, w.Reject(ish.WorkflowRejectRequest{SnapshotId: e.gated(w, "gate-r"), Feedback: ptr("no")})
	}
	P["DurableWorkflow.reconcile_claim"] = func(e *fmEnv) (any, error) {
		return e.ranWorkflow().ReconcileClaim(fmReq[ish.WorkflowReconcileClaimRequest](e.t,
			`{"step_name":"flaky","step_key":"flaky-1","resolution":"retry","process_stopped":true,"safe_to_retry":true}`))
	}
	P["DurableWorkflow.steps"] = func(e *fmEnv) (any, error) {
		steps, err := e.ranWorkflow().Steps(ish.PersistenceWorkflowStepsRequest{})
		if err != nil {
			return nil, err
		}
		// Snapshot ids and timestamps differ run to run; compare what is stable.
		out := []any{}
		for _, s := range steps {
			b, _ := json.Marshal(s)
			var m map[string]any
			_ = json.Unmarshal(b, &m)
			out = append(out, []any{m["step_name"], m["status"], m["output"]})
		}
		return out, nil
	}
	P["DurableWorkflow.execution_claims"] = func(e *fmEnv) (any, error) {
		claims, err := e.ranWorkflow().ExecutionClaims(ish.PersistenceWorkflowStepsRequest{})
		if err != nil {
			return nil, err
		}
		out := []any{}
		for _, c := range claims {
			b, _ := json.Marshal(c)
			var m map[string]any
			_ = json.Unmarshal(b, &m)
			out = append(out, []any{m["step_name"], m["step_key"], m["status"]})
		}
		return out, nil
	}
	P["RunnerCheckpointStore.get"] = func(e *fmEnv) (any, error) {
		cp, err := e.checkpoints().Get(ish.RunnerCheckpointGetRequest{RunId: "run-1"})
		return checkpointView(cp), err
	}
	P["RunnerCheckpointStore.reconcile"] = func(e *fmEnv) (any, error) {
		store := e.checkpoints()
		uncertain, err := store.Get(ish.RunnerCheckpointGetRequest{RunId: "run-1"})
		e.must(err)
		if uncertain == nil {
			e.t.Fatal("no runner checkpoint to reconcile")
		}
		var state map[string]any
		e.must(json.Unmarshal([]byte(uncertain["state_json"].(string)), &state))
		seq := int64(num(e.t, uncertain["sequence"])) + 1
		state["sequence"] = seq
		ready, err := store.Reconcile(ish.RunnerCheckpointReconcileRequest{RunId: "run-1", ExpectedRevision: int64(num(e.t, uncertain["revision"])), Sequence: seq, State: state})
		return checkpointView(ready), err
	}
	P["RunnerCheckpointStore.flush"] = func(e *fmEnv) (any, error) { return nil, e.checkpoints().Flush() }
	P["ProgressiveContext.agent_tools"] = func(e *fmEnv) (any, error) {
		p, err := ish.NewProgressiveContext(e.context(), ptr("note"))
		e.must(err)
		return p.AgentTools(ish.ContextAgentToolsRequest{})
	}
	P["ProgressiveContext.get_tools"] = func(e *fmEnv) (any, error) {
		p, err := ish.NewProgressiveContext(e.context(), ptr("note"))
		e.must(err)
		return p.GetTools(ish.ContextAgentToolsRequest{AgentName: ptr("a")})
	}
	P["BoundedMailbox.send"] = func(e *fmEnv) (any, error) {
		m, err := ish.NewBoundedMailbox(e.c, ish.EventsMailboxCreateRequest{})
		e.must(err)
		e.t.Cleanup(func() { _ = m.Close() })
		return m.Send(fmReq[ish.EventsMailboxSendRequest](e.t, `{"topic":"t","payload":{"n":1},"message_class":"OrdinaryNotifications"}`))
	}
	P["BoundedMailbox.pop"] = func(e *fmEnv) (any, error) { return e.mailbox().Pop() }
	P["BoundedMailbox.stats"] = func(e *fmEnv) (any, error) { return e.mailbox().Stats() }
	P["BoundedMailbox.len"] = func(e *fmEnv) (any, error) { return e.mailbox().Len() }
	P["BoundedMailbox.is_empty"] = func(e *fmEnv) (any, error) { return e.mailbox().IsEmpty() }
	P["BoundedMailbox.current_bytes"] = func(e *fmEnv) (any, error) { return e.mailbox().CurrentBytes() }
	P["BoundedMailbox.quota"] = func(e *fmEnv) (any, error) { return e.mailbox().Quota() }
	P["BoundedMailbox.overflow_policy"] = func(e *fmEnv) (any, error) { return e.mailbox().OverflowPolicy() }
	P["BoundedMailbox.drain_delivery_gaps"] = func(e *fmEnv) (any, error) {
		m := e.mailbox()
		_, err := m.Send(fmReq[ish.EventsMailboxSendRequest](e.t, `{"topic":"t","payload":{"n":2}}`))
		e.must(err)
		return m.DrainDeliveryGaps()
	}
	P["BoundedMailbox.static_telemetry_tags"] = func(e *fmEnv) (any, error) {
		return e.mailbox().StaticTelemetryTags(ish.EventsMailboxTelemetryTagsRequest{MessageClass: "OrdinaryNotifications", Status: "sent"})
	}
	P["ContextOffloader.offload"] = func(e *fmEnv) (any, error) {
		dir := filepath.Join(e.t.TempDir(), "offload")
		return ish.NewContextOffloader(e.c).Offload(ish.ContextOffloadOutputRequest{Output: strings.Repeat("x", 2048), MaxBytes: ptr(int64(16)),
			Directory: &dir, EntityName: ptr("e"), SpanId: ptr("s1")})
	}
	P["PromptCache.mark_cacheable_text"] = func(e *fmEnv) (any, error) {
		return ish.NewPromptCache(e.c).MarkCacheableText(ish.ModelCacheableTextRequest{Content: "hello"})
	}
	P["PromptCache.mark_prompt_cacheable"] = func(e *fmEnv) (any, error) {
		return ish.NewPromptCache(e.c).MarkPromptCacheable(ish.ModelCacheableTextRequest{Content: "hello"})
	}
	P["RemoteAgent.run"] = func(e *fmEnv) (any, error) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = io.ReadAll(r.Body)
			w.Header().Set("content-type", "application/json")
			_, _ = w.Write([]byte(`{"content":"remote answer","status":"completed"}`))
		}))
		defer srv.Close()
		return ish.NewRemoteAgent(e.c, srv.URL, ptr("k"), ptr(5.0)).Run(ish.RemoteAgentRunRequest{Prompt: "hi"})
	}
}

// specMethods maps "Class.method" to its operation and result kind from the Rust-owned facade spec.
type fmMethod struct {
	Op     string
	Result *string
}

func fmSpec(t *testing.T) map[string]fmMethod {
	t.Helper()
	raw, err := os.ReadFile("../../../sdks/c/abi/facades.json")
	if err != nil {
		t.Fatal(err)
	}
	var spec struct {
		Facades map[string]struct {
			Methods []struct {
				Name   string  `json:"name"`
				Op     string  `json:"op"`
				Result *string `json:"result"`
			} `json:"methods"`
		} `json:"facades"`
	}
	if err := json.Unmarshal(raw, &spec); err != nil {
		t.Fatal(err)
	}
	// Rust-internal operations get no public method in the generated SDKs, facade methods included.
	exposure, err := os.ReadFile("../../../sdks/conformance/operation_exposure.json")
	if err != nil {
		t.Fatal(err)
	}
	var internal struct {
		RustInternal map[string]string `json:"rust_internal"`
	}
	if err := json.Unmarshal(exposure, &internal); err != nil {
		t.Fatal(err)
	}
	out := map[string]fmMethod{}
	for cls, f := range spec.Facades {
		for _, m := range f.Methods {
			if _, hidden := internal.RustInternal[m.Op]; hidden {
				continue
			}
			out[cls+"."+m.Name] = fmMethod{Op: m.Op, Result: m.Result}
		}
	}
	return out
}

// fmVacuous lists probes whose result cannot change under poisoning, with the reason.
var fmVacuous = map[string]string{
	"EventBus.delivery_failures": "the failure buffer is written only by Rust-internal operations (events.record_failure, events.callback.failure); no SDK call can add a row, so the list is always empty and poisoning an empty array changes nothing",
}

const fmAckReason = "spec result is null: the response is an acknowledgement and the method returns only success or failure"

func fmSnapshot(t *testing.T, only string) map[string]string {
	spec := fmSpec(t)
	probes := fmProbes()
	out := map[string]string{}
	for key, probe := range probes {
		if only != "" && spec[key].Op != only {
			continue
		}
		key, probe := key, probe
		t.Run(key, func(t *testing.T) {
			e := &fmEnv{t: t, c: open(t)}
			v, err := probe(e)
			if err != nil {
				out[key] = "ERROR: " + err.Error()
				return
			}
			b, _ := json.Marshal(v)
			out[key] = string(b)
		})
	}
	return out
}

// TestFacadeMutationChild prints probe results; the parent re-runs it with ISH_ABI_MUTATE set.
func TestFacadeMutationChild(t *testing.T) {
	if os.Getenv("ISH_FACADE_MUTATION_CHILD") == "" {
		t.Skip("run via TestFacadeResultsChangeWhenRustMutates")
	}
	snap := fmSnapshot(t, os.Getenv("ISH_FACADE_MUTATION_ONLY"))
	b, _ := json.Marshal(snap)
	os.Stdout.WriteString("FACADE_SNAPSHOT:" + string(b) + "\n")
}

func fmChild(t *testing.T, mutate string) map[string]string {
	cmd := exec.Command(os.Args[0], "-test.run", "^TestFacadeMutationChild$", "-test.v")
	cmd.Env = append(os.Environ(), "ISH_FACADE_MUTATION_CHILD=1", "ISH_ABI_MUTATE="+mutate, "ISH_FACADE_MUTATION_ONLY="+mutate)
	raw, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("child failed: %v\n%s", err, raw)
	}
	for _, line := range strings.Split(string(raw), "\n") {
		if rest, ok := strings.CutPrefix(line, "FACADE_SNAPSHOT:"); ok {
			var m map[string]string
			if err := json.Unmarshal([]byte(rest), &m); err != nil {
				t.Fatal(err)
			}
			return m
		}
	}
	t.Fatalf("no snapshot in child output:\n%s", raw)
	return nil
}

// Every method in the spec has a probe and every probe is a spec method.
func TestFacadeProbesCoverEverySpecMethod(t *testing.T) {
	spec, probes := fmSpec(t), fmProbes()
	for key := range spec {
		if probes[key] == nil {
			t.Errorf("facade method %s has no mutation probe", key)
		}
	}
	for key := range probes {
		if _, ok := spec[key]; !ok {
			t.Errorf("probe %s is not a method in sdks/c/abi/facades.json", key)
		}
	}
	for key, reason := range fmVacuous {
		if _, ok := spec[key]; !ok || reason == "" {
			t.Errorf("vacuous entry %s must name a spec method and give a reason", key)
		}
	}
}

// Poisoning one operation's Rust answer must change every facade method's result that returns Rust data.
func TestFacadeResultsChangeWhenRustMutates(t *testing.T) {
	spec := fmSpec(t)
	baseline := fmChild(t, "")
	for key, v := range baseline {
		switch {
		case strings.HasPrefix(v, "ERROR:"):
			t.Errorf("%s fails unmutated: %s", key, v)
		}
	}
	again := fmChild(t, "")
	ops := map[string][]string{}
	for key, m := range spec {
		ops[m.Op] = append(ops[m.Op], key)
	}
	names := make([]string, 0, len(ops))
	for op := range ops {
		names = append(names, op)
	}
	sort.Strings(names)
	vacuous, killed, killedByError := 0, 0, 0
	for _, op := range names {
		mutated := fmChild(t, op)
		for _, key := range ops[op] {
			reason := fmVacuous[key]
			if spec[key].Result == nil {
				reason = fmAckReason
			}
			if mutated[key] != baseline[key] {
				killed++
				if strings.HasPrefix(mutated[key], "ERROR:") {
					killedByError++
					t.Logf("changed only by a decode/validation error: %s", key)
				}
				if reason != "" && spec[key].Result != nil {
					t.Errorf("%s is listed vacuous (%s) but the mutation changed its result", key, reason)
				}
				continue
			}
			if reason == "" {
				t.Errorf("%s: result did not change under ISH_ABI_MUTATE=%s (baseline %.80s; second baseline %.80s)", key, op, baseline[key], again[key])
				continue
			}
			vacuous++
			t.Logf("vacuous %-48s %s", key, reason)
		}
	}
	t.Logf("facade methods: %d, killed by mutation: %d (of which by error: %d), vacuous (listed): %d", len(spec), killed, killedByError, vacuous)
}
