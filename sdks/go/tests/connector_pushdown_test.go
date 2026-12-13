package tests

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strings"
	"sync"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

type recordingPushdownConnector struct {
	*memConnector
	mu  sync.Mutex
	ops []string
}

func (r *recordingPushdownConnector) record(op string) {
	r.mu.Lock()
	r.ops = append(r.ops, op)
	r.mu.Unlock()
}

func (r *recordingPushdownConnector) Get(collection, key string) (map[string]any, bool, error) {
	r.record("get")
	return r.memConnector.Get(collection, key)
}

func (r *recordingPushdownConnector) Put(collection, key string, record map[string]any) error {
	r.record("put")
	return r.memConnector.Put(collection, key, record)
}

func (r *recordingPushdownConnector) PutIf(collection, key string, record map[string]any, expected *uint64) (bool, error) {
	r.record("put_if")
	return r.memConnector.PutIf(collection, key, record, expected)
}

func (r *recordingPushdownConnector) Delete(collection, key string) (bool, error) {
	r.record("delete")
	return r.memConnector.Delete(collection, key)
}

func (r *recordingPushdownConnector) Scan(collection string) ([]map[string]any, error) {
	r.record("scan")
	return r.memConnector.Scan(collection)
}

func (r *recordingPushdownConnector) Query(collection string, filters map[string]any, orderBy *string, descending bool, limit *uint64) ([]map[string]any, error) {
	r.record("query")
	rows, err := r.memConnector.scanQuiet(collection)
	if rows == nil {
		rows = []map[string]any{}
	}
	return rows, err
}

// A connector implementing StorageQuerier opens with query pushdown when ScanMode is false.
func TestRawConnectorWithoutScanModeReceivesQueryPushdown(t *testing.T) {
	c := open(t)
	conn := &recordingPushdownConnector{memConnector: newMemConnector()}
	store, err := c.OpenStorageConnector(context.Background(), ish.PersistenceOpenConnectorRequest{ScanMode: ptr(false)}, conn)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := c.PersistenceTraceStart(ish.PersistenceTraceStartRequest{Handle: store.Handle, TraceId: ptr("go-pushdown"), AgentName: ptr("a"), InputPrompt: ptr("p")}); err != nil {
		t.Fatal(err)
	}
	traces, err := c.PersistenceTraceList(ish.PersistenceTraceListRequest{Handle: store.Handle, Limit: ptr(int64(5))})
	if err != nil || len(traces.Traces) != 1 {
		t.Fatalf("traces=%+v err=%v", traces, err)
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
	conn.mu.Lock()
	ops := append([]string(nil), conn.ops...)
	conn.mu.Unlock()
	seen := map[string]bool{}
	for _, op := range ops {
		seen[op] = true
	}
	if !seen["query"] || seen["scan"] {
		t.Fatalf("want query pushdown and no scan, got ops %v", ops)
	}
}

// queryConnector adds the StorageQuerier capability to memConnector: it runs each query itself, as a backing store would.
type queryConnector struct {
	*memConnector
	qmu     sync.Mutex
	queries []map[string]any
}

func (q *queryConnector) Query(collection string, filters map[string]any, orderBy *string, descending bool, limit *uint64) ([]map[string]any, error) {
	q.qmu.Lock()
	q.queries = append(q.queries, map[string]any{"collection": collection, "filters": filters, "order_by": orderBy, "descending": descending, "limit": limit})
	q.qmu.Unlock()
	rows, _ := q.memConnector.scanQuiet(collection)
	var out []map[string]any
	for _, row := range rows {
		match := true
		for path, want := range filters {
			var got any = row
			for _, part := range strings.Split(path, ".") {
				m, _ := got.(map[string]any)
				got = m[part]
			}
			if fmt.Sprint(got) != fmt.Sprint(want) {
				match = false
			}
		}
		if match {
			out = append(out, row)
		}
	}
	if orderBy != nil {
		sort.SliceStable(out, func(i, j int) bool {
			a, _ := out[i][*orderBy].(json.Number).Float64()
			b, _ := out[j][*orderBy].(json.Number).Float64()
			if descending {
				return a > b
			}
			return a < b
		})
	}
	if limit != nil && uint64(len(out)) > *limit {
		out = out[:*limit]
	}
	return out, nil
}

func (s *memConnector) scanQuiet(collection string) ([]map[string]any, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var out []map[string]any
	for key, row := range s.rows {
		if strings.HasPrefix(key, collection+"/") {
			out = append(out, row)
		}
	}
	return out, nil
}

// A connector that implements StorageQuerier.Query is opened with pushdown:
// it receives the filters, ordering and limit, Scan is never called, and the results equal scan mode's.
func TestStorageQuerierReceivesQueryPushdown(t *testing.T) {
	c := open(t)
	exercise := func(connector ish.StorageConnector) (any, any) {
		store, err := c.OpenStorageConnector(context.Background(), ish.PersistenceOpenConnectorRequest{}, connector)
		if err != nil {
			t.Fatal(err)
		}
		defer store.Close()
		for _, id := range []string{"t1", "t2", "t3"} {
			if err := store.StartTrace(ish.PersistenceTraceStartRequest{TraceId: ptr(id), AgentName: ptr("a"), InputPrompt: ptr("p-" + id)}); err != nil {
				t.Fatal(err)
			}
		}
		for i, trace := range []string{"t2", "t1", "t2"} {
			if err := store.LogSpan(ish.PersistenceSpanLogRequest{TraceId: trace, SpanId: fmt.Sprintf("s%d", i), Name: "n", EntityType: ptr("tool")}); err != nil {
				t.Fatal(err)
			}
		}
		traces, err := store.ListTraces(ish.PersistenceTraceListRequest{Limit: ptr(int64(2))})
		if err != nil {
			t.Fatal(err)
		}
		spans, err := store.ListSpans(ish.PersistenceSpanListRequest{TraceId: "t2"})
		if err != nil {
			t.Fatal(err)
		}
		ids := []string{}
		for _, tr := range traces {
			ids = append(ids, tr.TraceId)
		}
		spanIDs := []string{}
		for _, sp := range spans {
			spanIDs = append(spanIDs, sp.SpanId)
		}
		return ids, spanIDs
	}
	scan := newMemConnector()
	scanTraces, scanSpans := exercise(scan)
	pushed := &queryConnector{memConnector: newMemConnector()}
	pushTraces, pushSpans := exercise(pushed)
	if fmt.Sprint(scanTraces, scanSpans) != fmt.Sprint(pushTraces, pushSpans) || len(scanTraces.([]string)) != 2 || len(scanSpans.([]string)) != 2 {
		t.Fatalf("pushdown results differ from scan mode: scan %v %v, pushdown %v %v", scanTraces, scanSpans, pushTraces, pushSpans)
	}
	if scan.scans.Load() == 0 || pushed.scans.Load() != 0 {
		t.Fatalf("want Scan only in scan mode: scan=%d pushdown=%d", scan.scans.Load(), pushed.scans.Load())
	}
	pushed.qmu.Lock()
	defer pushed.qmu.Unlock()
	var limited, filtered bool
	for _, q := range pushed.queries {
		if l, _ := q["limit"].(*uint64); q["collection"] == "traces" && l != nil && *l == 2 && q["order_by"].(*string) != nil {
			limited = true
		}
		if f, _ := q["filters"].(map[string]any); q["collection"] == "spans" && f["trace_id"] == "t2" {
			filtered = true
		}
	}
	if !limited || !filtered {
		t.Fatalf("Query did not receive the limit/order and filters: %v", pushed.queries)
	}
}

// ScanMode true keeps a StorageQuerier in scan mode.
func TestStorageQuerierHonoursExplicitScanMode(t *testing.T) {
	c := open(t)
	pushed := &queryConnector{memConnector: newMemConnector()}
	store, err := c.OpenStorageConnector(context.Background(), scanOpts(), pushed)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if err := store.StartTrace(ish.PersistenceTraceStartRequest{TraceId: ptr("t"), AgentName: ptr("a"), InputPrompt: ptr("p")}); err != nil {
		t.Fatal(err)
	}
	if _, err := store.ListTraces(ish.PersistenceTraceListRequest{Limit: ptr(int64(1))}); err != nil {
		t.Fatal(err)
	}
	if len(pushed.queries) != 0 || pushed.scans.Load() == 0 {
		t.Fatalf("ScanMode true must scan: queries=%v scans=%d", pushed.queries, pushed.scans.Load())
	}
}

// A raw pushdown handle (PersistenceOpenConnector) is wrapped into a typed store with PersistenceStoreFromHandle.
func TestPersistenceStoreFromHandleWrapsARawHandle(t *testing.T) {
	c := open(t)
	conn := &recordingPushdownConnector{memConnector: newMemConnector()}
	opened, err := c.OpenStorageConnector(context.Background(), ish.PersistenceOpenConnectorRequest{ScanMode: ptr(false)}, conn)
	if err != nil {
		t.Fatal(err)
	}
	store := ish.PersistenceStoreFromHandle(c, opened.Handle)
	if store.Handle != opened.Handle {
		t.Fatalf("handle %q, want %q", store.Handle, opened.Handle)
	}
	if err := store.StartTrace(ish.PersistenceTraceStartRequest{TraceId: ptr("raw"), AgentName: ptr("a"), InputPrompt: ptr("p")}); err != nil {
		t.Fatal(err)
	}
	traces, err := store.ListTraces(ish.PersistenceTraceListRequest{Limit: ptr(int64(5))})
	if err != nil || len(traces) != 1 || traces[0].TraceId != "raw" {
		t.Fatalf("traces=%+v err=%v", traces, err)
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
}

// Records reach a typed connector with exact numbers (json.Number), never float64.
func TestTypedConnectorRecordsKeepExactNumbers(t *testing.T) {
	c := open(t)
	connector := newMemConnector()
	store, err := c.OpenStorageConnector(context.Background(), scanOpts(), connector)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if err := store.SaveSnapshot(ish.PersistenceSnapshotSaveRequest{SnapshotId: ptr("s"), Payload: map[string]any{"a": 1}}); err != nil {
		t.Fatal(err)
	}
	snap, err := store.GetSnapshot(ish.PersistenceSnapshotGetRequest{SnapshotId: "s"})
	if err != nil || snap == nil || snap.Revision == nil {
		t.Fatalf("snapshot=%+v err=%v", snap, err)
	}
	claimed, err := store.ClaimResume(ish.PersistenceSnapshotClaimResumeRequest{SnapshotId: "s", ExpectedRevision: *snap.Revision, ClaimToken: "tok"})
	if err != nil || !claimed {
		t.Fatalf("a json.Number-revision connector must claim: claimed=%v err=%v", claimed, err)
	}
	connector.mu.Lock()
	defer connector.mu.Unlock()
	for key, row := range connector.rows {
		if rev, ok := row["revision"]; ok {
			if _, isNumber := rev.(json.Number); !isNumber {
				t.Fatalf("%s: revision is %T, want json.Number", key, rev)
			}
		}
	}
}

// GetSnapshot of an unknown id is nil, as in 0.1.2 (Rust answers {"payload":null,"revision":null}).
func TestGetSnapshotOfAMissingIDIsNil(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	snap, err := store.GetSnapshot(ish.PersistenceSnapshotGetRequest{SnapshotId: "missing"})
	if err != nil || snap != nil {
		t.Fatalf("want nil, nil; got %+v, %v", snap, err)
	}
	if err := store.SaveSnapshot(ish.PersistenceSnapshotSaveRequest{SnapshotId: ptr("present"), Payload: map[string]any{"a": 1}}); err != nil {
		t.Fatal(err)
	}
	if snap, err = store.GetSnapshot(ish.PersistenceSnapshotGetRequest{SnapshotId: "present"}); err != nil || snap == nil || snap.Revision == nil {
		t.Fatalf("a saved snapshot is returned: %+v, %v", snap, err)
	}
}

type failingConnector struct{ err error }

func (f failingConnector) Get(string, string) (map[string]any, bool, error) { return nil, false, f.err }
func (f failingConnector) Put(string, string, map[string]any) error         { return f.err }
func (f failingConnector) PutIf(string, string, map[string]any, *uint64) (bool, error) {
	return false, f.err
}
func (f failingConnector) Delete(string, string) (bool, error)   { return false, f.err }
func (f failingConnector) Scan(string) ([]map[string]any, error) { return nil, f.err }

// A storage request that fails a later plain call is that call's *Error Cause, as in every SDK.
func TestStorageFailureIsTheCauseOfTheCallItFailed(t *testing.T) {
	c := open(t)
	boom := errors.New("disk on fire")
	store, err := c.OpenStorageConnector(context.Background(), ish.PersistenceOpenConnectorRequest{ScanMode: ptr(true)}, failingConnector{err: boom})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	_, err = c.PersistenceTraceStart(ish.PersistenceTraceStartRequest{Handle: store.Handle, TraceId: ptr("t"), AgentName: ptr("a"), InputPrompt: ptr("p")})
	if !errors.Is(err, boom) {
		t.Fatalf("want the storage error as cause, got %#v", err)
	}
}
