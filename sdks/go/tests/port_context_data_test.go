package tests

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Ports of sdks/go/{ish,ops_coverage_context,ops_mutation_context,document_index}_test.go assertions for the
// classes that have no facade: BM25Index, LwwScratchpad, ObjectTable, BlobTable, AgentsMdMemory, CycleDetector.
// They use the generated handle types (one operation per method). See sdks/generator/TEST_PORT_LEDGER.md.

// ptBytes turns Rust's byte-array JSON (a list of integers) into a string.
func ptBytes(ints []int64) string {
	raw := make([]byte, len(ints))
	for i, v := range ints {
		raw[i] = byte(v)
	}
	return string(raw)
}

// ptRecode re-encodes one JSON-shaped value as another type (no behaviour: same bytes, different Go type).
func ptRecode[T any](t *testing.T, v any) T {
	t.Helper()
	var out T
	raw, err := json.Marshal(v)
	if err == nil {
		err = json.Unmarshal(raw, &out)
	}
	if err != nil {
		t.Fatalf("recode %T: %v", out, err)
	}
	return out
}

// TestContextDocumentBM25AndScratchpad (BM25 and scratchpad parts).
func TestPortBM25AddSearchReturnsRustMetadata(t *testing.T) {
	c := open(t)
	bm, _, err := c.Bm25CreateHandle(ish.Bm25CreateRequest{K1: ptr(1.2), B: ptr(0.4)})
	if err != nil {
		t.Fatalf("bm25.create failed: %v", err)
	}
	defer bm.Close()
	added, err := bm.Add(ish.Bm25AddRequest{Text: "Aster rollback guide", Metadata: map[string]any{"tag": "ops"}})
	if err != nil || added.DocId != 0 {
		t.Fatalf("bm25.add failed: %+v err=%v", added, err)
	}
	hits, err := bm.Search(ish.Bm25SearchRequest{Query: "rollback", TopK: ptr(int64(3))})
	if err != nil || len(hits.Results) == 0 || hits.Results[0].DocId != 0 {
		t.Fatalf("bm25.search failed: hits=%+v err=%v", hits, err)
	}
	if metadata, ok := hits.Results[0].Metadata.(map[string]any); !ok || metadata["tag"] != "ops" {
		t.Fatalf("BM25 metadata was not returned from Rust: %#v", hits.Results[0].Metadata)
	}
}

func TestPortScratchpadSetGet(t *testing.T) {
	c := open(t)
	sp, _, err := c.ScratchpadCreateHandle(ish.ScratchpadCreateRequest{NodeId: ptr("node-a")})
	if err != nil {
		t.Fatalf("scratchpad.create failed: %v", err)
	}
	defer sp.Close()
	if _, err := sp.Set(ish.ScratchpadSetRequest{Key: "phase", Value: 2, Timestamp: ptr(10.0)}); err != nil {
		t.Fatalf("scratchpad.set failed: %v", err)
	}
	got, err := sp.Get(ish.ScratchpadGetRequest{Key: "phase"})
	if err != nil || !got.Exists || num(t, got.Value) != 2 {
		t.Fatalf("scratchpad.get failed: %+v err=%v", got, err)
	}
}

// TestMutationScratchpadMergeAndSet
func TestPortScratchpadMergeAndSet(t *testing.T) {
	c := open(t)
	sp, _, err := c.ScratchpadCreateHandle(ish.ScratchpadCreateRequest{NodeId: ptr("node-m")})
	if err != nil {
		t.Fatal(err)
	}
	defer sp.Close()
	if _, err := sp.Set(ish.ScratchpadSetRequest{Key: "a", Value: "one", Timestamp: ptr(5.0)}); err != nil {
		t.Fatal(err)
	}
	other, _, err := c.ScratchpadCreateHandle(ish.ScratchpadCreateRequest{NodeId: ptr("node-n")})
	if err != nil {
		t.Fatal(err)
	}
	defer other.Close()
	if _, err := other.Set(ish.ScratchpadSetRequest{Key: "a", Value: "newer", Timestamp: ptr(9.0)}); err != nil {
		t.Fatal(err)
	}
	if _, err := other.Set(ish.ScratchpadSetRequest{Key: "b", Value: "bee", Timestamp: ptr(1.0)}); err != nil {
		t.Fatal(err)
	}
	exported, err := other.Export(ish.ScratchpadExportRequest{})
	if err != nil {
		t.Fatal(err)
	}
	// The old wrapper passed the whole export response as `entries`; the response schema is open, so it is Extra.
	merged, err := sp.Merge(ish.ScratchpadMergeRequest{Entries: exported.Extra})
	if err != nil || merged.Merged != 2 {
		t.Fatalf("merged=%+v err=%v", merged, err)
	}
	if v, err := sp.Get(ish.ScratchpadGetRequest{Key: "a"}); err != nil || v.Value != "newer" {
		t.Fatalf("a=%+v err=%v", v, err)
	}
}

// TestObjectHostAndBlobTables (ObjectTable part)
func TestPortObjectTableStoreGetString(t *testing.T) {
	c := open(t)
	ot, _, err := c.DataObjectCreateHandle(ish.DataObjectCreateRequest{})
	if err != nil {
		t.Fatalf("data.object.create failed: %v", err)
	}
	defer ot.Close()
	stored, err := ot.Store(ish.DataObjectStoreRequest{Text: ptr("hello object")})
	if err != nil {
		t.Fatalf("data.object.store failed: %v", err)
	}
	if got, err := ot.GetStr(ish.DataObjectGetStrRequest{Reference: stored.Reference}); err != nil || got.Text == nil || *got.Text != "hello object" {
		t.Fatalf("data.object.get_str failed: %+v err=%v", got, err)
	}
}

// TestMutationObjectTableCountContainsDelete
func TestPortObjectTableCountContainsDelete(t *testing.T) {
	c := open(t)
	tbl, _, err := c.DataObjectCreateHandle(ish.DataObjectCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer tbl.Close()
	first, err := tbl.Store(ish.DataObjectStoreRequest{Text: ptr("first")})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := tbl.Store(ish.DataObjectStoreRequest{Text: ptr("second")}); err != nil {
		t.Fatal(err)
	}
	if n, err := tbl.Len(ish.DataObjectLenRequest{}); err != nil || n.Count != 2 {
		t.Fatalf("count=%+v err=%v", n, err)
	}
	if ok, err := tbl.Contains(ish.DataObjectContainsRequest{Reference: first.Reference}); err != nil || !ok.Contains {
		t.Fatalf("contains=%+v err=%v", ok, err)
	}
	if ok, err := tbl.Contains(ish.DataObjectContainsRequest{Reference: "missing"}); err != nil || ok.Contains {
		t.Fatalf("contains missing=%+v err=%v", ok, err)
	}
	if ok, err := tbl.Delete(ish.DataObjectDeleteRequest{Reference: first.Reference}); err != nil || !ok.Deleted {
		t.Fatalf("delete=%+v err=%v", ok, err)
	}
	if ok, err := tbl.Delete(ish.DataObjectDeleteRequest{Reference: first.Reference}); err != nil || ok.Deleted {
		t.Fatalf("second delete=%+v err=%v", ok, err)
	}
	if n, err := tbl.Len(ish.DataObjectLenRequest{}); err != nil || n.Count != 1 {
		t.Fatalf("count after delete=%+v err=%v", n, err)
	}
	if _, err := tbl.Clear(ish.DataObjectClearRequest{}); err != nil {
		t.Fatal(err)
	}
	if n, err := tbl.Len(ish.DataObjectLenRequest{}); err != nil || n.Count != 0 {
		t.Fatalf("count after clear=%+v err=%v", n, err)
	}
}

// TestObjectHostAndBlobTables (BlobTable part)
func TestPortBlobTableStoreResolve(t *testing.T) {
	c := open(t)
	bt, _, err := c.DataBlobCreateHandle(ish.DataBlobCreateRequest{Directory: ptr(t.TempDir())})
	if err != nil {
		t.Fatalf("data.blob.create failed: %v", err)
	}
	defer bt.Close()
	stored, err := bt.Store(ish.DataBlobStoreRequest{Text: ptr("hello blob"), MimeType: ptr("text/plain"), Filename: ptr("hello.txt")})
	if err != nil {
		t.Fatalf("data.blob.store failed: %v", err)
	}
	raw, err := bt.Get(ish.DataBlobGetRequest{Reference: stored.Reference})
	if err != nil || ptBytes(raw.Bytes) != "hello blob" {
		t.Fatalf("data.blob.get failed: raw=%+v err=%v", raw, err)
	}
}

// TestCoverageBlobTableDelete
func TestPortBlobTableDelete(t *testing.T) {
	c := open(t)
	blobs, _, err := c.DataBlobCreateHandle(ish.DataBlobCreateRequest{Directory: ptr(t.TempDir())})
	if err != nil {
		t.Fatal(err)
	}
	defer blobs.Close()
	data, err := blobs.Store(ish.DataBlobStoreRequest{Text: ptr("payload"), MimeType: ptr("text/plain"), Filename: ptr("p.txt")})
	if err != nil {
		t.Fatal(err)
	}
	contains := func() bool {
		t.Helper()
		res, err := blobs.Contains(ish.DataBlobContainsRequest{Reference: data.Reference})
		if err != nil || res.Contains == nil {
			t.Fatalf("contains=%+v err=%v", res, err)
		}
		return *res.Contains
	}
	if !contains() {
		t.Fatal("stored blob is not contained")
	}
	deleted, err := blobs.Delete(ish.DataBlobDeleteRequest{Reference: data.Reference})
	if err != nil || !deleted.Deleted {
		t.Fatalf("deleted=%+v err=%v", deleted, err)
	}
	if contains() {
		t.Fatal("blob still contained after delete")
	}
	if deleted, err := blobs.Delete(ish.DataBlobDeleteRequest{Reference: data.Reference}); err != nil || deleted.Deleted {
		t.Fatalf("second delete=%+v err=%v", deleted, err)
	}
}

// TestMutationVoidContextOperationsRunAgainstRust (BlobTable.Clear and AgentsMdMemory.AppendPitfall parts;
// the MemoryStore part is TestFacadeAMemoryStoreClear).
func TestPortBlobClearAndAgentsMdPitfall(t *testing.T) {
	c := open(t)
	blobs, _, err := c.DataBlobCreateHandle(ish.DataBlobCreateRequest{Directory: ptr(t.TempDir())})
	if err != nil {
		t.Fatal(err)
	}
	defer blobs.Close()
	if _, err := blobs.Store(ish.DataBlobStoreRequest{Text: ptr("blob"), MimeType: ptr("text/plain"), Filename: ptr("b.txt")}); err != nil {
		t.Fatal(err)
	}
	if cleared, err := blobs.Clear(ish.DataBlobClearRequest{}); err != nil || cleared.Cleared == nil || !*cleared.Cleared {
		t.Fatalf("cleared=%+v err=%v", cleared, err)
	}

	md := filepath.Join(t.TempDir(), "AGENTS.md")
	if err := os.WriteFile(md, []byte("# N\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	amd, _, err := c.AgentsMdCreateHandle(ish.AgentsMdCreateRequest{FilePath: ptr(md)})
	if err != nil {
		t.Fatal(err)
	}
	defer amd.Close()
	if _, err := amd.AppendPitfall(ish.AgentsMdAppendPitfallRequest{Pitfall: ptr("never do X"), Context: ptr("when Y")}); err != nil {
		t.Fatal(err)
	}
	loaded, err := amd.Load(ish.AgentsMdLoadRequest{})
	if err != nil || !strings.Contains(loaded.Content, "never do X") {
		t.Fatalf("loaded=%+v err=%v", loaded, err)
	}
}

// TestMemoryAgentsMdAndSkillCatalog (AgentsMdMemory part)
func TestPortAgentsMdAppendLoad(t *testing.T) {
	c := open(t)
	mdPath := filepath.Join(t.TempDir(), "AGENTS.md")
	if err := os.WriteFile(mdPath, []byte("# Notes\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	amd, _, err := c.AgentsMdCreateHandle(ish.AgentsMdCreateRequest{FilePath: ptr(mdPath)})
	if err != nil {
		t.Fatalf("agents_md.create failed: %v", err)
	}
	defer amd.Close()
	if _, err := amd.Append(ish.AgentsMdAppendRequest{Content: ptr("Always verify Go tests.")}); err != nil {
		t.Fatalf("agents_md.append failed: %v", err)
	}
	if loaded, err := amd.Load(ish.AgentsMdLoadRequest{}); err != nil || !strings.Contains(loaded.Content, "Always verify Go tests.") {
		t.Fatalf("agents_md.load unexpected: %+v err=%v", loaded, err)
	}
}

// TestCycleDetectorForwardsAllOptionalActionsToRust. The typed Action field is a single *string, so the
// non-scalar action is sent through the request's open Extra properties, which reach Rust unchanged.
func TestPortCycleDetectorForwardsNonScalarActionToRust(t *testing.T) {
	c := open(t)
	detector, _, err := c.CycleDetectorCreateHandle(ish.CycleDetectorCreateRequest{MaxRepeatedCalls: ptr(int64(2)), WindowSize: ptr(int64(4))})
	if err != nil {
		t.Fatal(err)
	}
	defer detector.Close()
	payload := map[string]any{"q": "same"}
	if _, err := detector.BeforeTool(ish.CycleDetectorBeforeToolRequest{ToolName: ptr("lookup"), Payload: payload}); err != nil {
		t.Fatal(err)
	}
	result, err := detector.BeforeTool(ish.CycleDetectorBeforeToolRequest{
		ToolName: ptr("lookup"), Payload: payload, Extra: map[string]any{"action": []string{"warn", "raise"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	message, _ := result.Extra["message"].(string)
	if !strings.HasPrefix(message, "Infinite cycle detected:") {
		t.Fatalf("multiple actions should be forwarded as a non-scalar for Rust handling, got %q (%v)", message, result.Extra)
	}
}

// TestCoverageCycleDetectorRecordHistoryAndEvents
func TestPortCycleDetectorRecordHistoryAndEvents(t *testing.T) {
	c := open(t)
	detector, _, err := c.CycleDetectorCreateHandle(ish.CycleDetectorCreateRequest{MaxRepeatedCalls: ptr(int64(2)), WindowSize: ptr(int64(4))})
	if err != nil {
		t.Fatal(err)
	}
	defer detector.Close()
	first, err := detector.Record(ish.CycleDetectorRecordRequest{ToolName: "lookup", PayloadHash: ptr("hash-1")})
	if err != nil || first.Cycle || first.RepeatedCalls != 1 {
		t.Fatalf("first=%+v err=%v", first, err)
	}
	second, err := detector.Record(ish.CycleDetectorRecordRequest{ToolName: "lookup", PayloadHash: ptr("hash-1")})
	if err != nil || !second.Cycle || second.RepeatedCalls != 2 {
		t.Fatalf("second=%+v err=%v", second, err)
	}
	if history, err := detector.History(ish.CycleDetectorHistoryRequest{}); err != nil || len(history.Cycles) != 0 {
		t.Fatalf("hash-only records are not payload cycles: %+v err=%v", history, err)
	}
	for i := 1; i <= 2; i++ {
		event, err := detector.RecordEvent(ish.CycleDetectorRecordEventRequest{ToolName: "search", PayloadJson: ptr(`{"q":"same"}`)})
		if err != nil || event.Cycle != (i == 2) || event.RepeatedCalls != int64(i) {
			t.Fatalf("event %d=%+v err=%v", i, event, err)
		}
	}
	history, err := detector.History(ish.CycleDetectorHistoryRequest{})
	if err != nil || len(history.Cycles) == 0 || history.Cycles[0].ToolName != "search" || history.Cycles[0].Count != 2 {
		t.Fatalf("history=%+v err=%v", history, err)
	}
}

// TestContextStoreBlackboardToolsUsesTheRustDescriptorFilter
func TestPortContextBlackboardToolsUsesTheRustDescriptorFilter(t *testing.T) {
	c := open(t)
	store, err := ish.NewContextStore(c, ish.ContextCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	tools, err := c.ContextAgentTools(ish.ContextAgentToolsRequest{Handle: store.Handle, BlackboardOnly: ptr(true), DefaultKey: ptr("manual")})
	if err != nil || len(tools.Tools) != 1 || tools.Tools[0]["name"] != "blackboard" {
		t.Fatalf("unexpected blackboard-only tools %v (%v)", tools, err)
	}
}

// TestContextHelpersAndApprovalHistoryDelegateToRust
func TestPortContextCompactionAndApprovalHistoryDelegateToRust(t *testing.T) {
	c := open(t)
	compacted, err := c.ContextCompactMessages(ish.ContextCompactMessagesRequest{
		Messages: []ish.ContextCompactMessagesRequestMessagesItem{{Role: "user", Content: ptr("hello")}},
	})
	if err != nil {
		t.Fatal(err)
	}
	var list []map[string]any
	if err := json.Unmarshal(*compacted, &list); err != nil {
		t.Fatalf("expected Rust message list, got %s (%v)", *compacted, err)
	}
	// Stronger than the old test (which only checked the type): Rust returns the uncompacted message.
	if len(list) != 1 || list[0]["role"] != "user" || list[0]["content"] != "hello" {
		t.Fatalf("compacted=%s", *compacted)
	}
	result, err := c.ApprovalResumeHistory(ish.ApprovalResumeHistoryRequest{
		History:       []any{map[string]any{"role": "user", "content": "hello"}},
		ActionResults: []ish.ApprovalResumeHistoryRequestActionResultsItem{},
	})
	if err != nil {
		t.Fatal(err)
	}
	if len(result.History) == 0 {
		t.Fatalf("missing formatted history: %#v", result)
	}
	if first, _ := result.History[0].(map[string]any); len(result.History) != 1 || first["role"] != "user" || first["content"] != "hello" {
		t.Fatalf("history=%v", result.History)
	}
}

// TestContextDeleteForwardsAllOptionalRevisionValuesToRust. The typed ContextDeleteRequest has one *int64
// ExpectedRev, so a non-scalar cannot be built with it; the Rust scalar validation the old test asserted is
// reached through the generated untyped Invoke.
func TestPortContextDeleteNonScalarRevisionReachesRustValidation(t *testing.T) {
	c := open(t)
	store, err := ish.NewContextStore(c, ish.ContextCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if _, err := store.Set(ish.ContextSetRequest{Key: "entry", Value: "value"}); err != nil {
		t.Fatal(err)
	}
	_, err = c.Invoke(ish.OpContextDelete, map[string]any{"handle": store.Handle, "key": "entry", "expected_rev": []int{1, 2}})
	if err == nil || !strings.Contains(err.Error(), "expected_rev must be a non-negative integer") {
		t.Fatalf("multiple expected revisions should reach Rust scalar validation, got %v", err)
	}
}
