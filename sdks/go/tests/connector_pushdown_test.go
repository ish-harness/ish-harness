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

// OpenStorageConnector always opens in scan mode. A host that wants to run queries in its backing store opens the raw
// connector with ScanMode false and a Storage callback: Rust then sends {"op":"query",...} and never "scan". This path is
// pinned here.
func TestRawConnectorWithoutScanModeReceivesQueryPushdown(t *testing.T) {
	c := open(t)
	backing := newMemConnector()
	var mu sync.Mutex
	var ops []string
	str := func(request map[string]any, key string) string { s, _ := request[key].(string); return s }
	storage := func(request map[string]any) (any, error) {
		op := str(request, "op")
		mu.Lock()
		ops = append(ops, op)
		mu.Unlock()
		collection, key := str(request, "collection"), str(request, "key")
		record, _ := request["record"].(map[string]any)
		switch op {
		case "get":
			row, found, err := backing.Get(collection, key)
			if !found {
				return nil, err
			}
			return row, err
		case "put":
			return nil, backing.Put(collection, key, record)
		case "put_if":
			var expected *uint64
			if n, ok := request["expected_revision"].(json.Number); ok {
				v, _ := n.Int64()
				u := uint64(v)
				expected = &u
			}
			return backing.PutIf(collection, key, record, expected)
		case "delete":
			return backing.Delete(collection, key)
		case "query": // the host's own query engine would run here; this one returns the whole collection
			rows, err := backing.Scan(collection)
			if rows == nil {
				rows = []map[string]any{}
			}
			return rows, err
		}
		t.Errorf("unexpected storage op %q", op)
		return nil, nil
	}
	out, err := c.PersistenceOpenConnector(ish.PersistenceOpenConnectorRequest{ScanMode: ptr(false)}, storageRequests(storage))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := c.PersistenceTraceStart(ish.PersistenceTraceStartRequest{Handle: out.Handle, TraceId: ptr("go-pushdown"), AgentName: ptr("a"), InputPrompt: ptr("p")}); err != nil {
		t.Fatal(err)
	}
	traces, err := c.PersistenceTraceList(ish.PersistenceTraceListRequest{Handle: out.Handle, Limit: ptr(int64(5))})
	if err != nil || len(traces.Traces) != 1 {
		t.Fatalf("traces=%+v err=%v", traces, err)
	}
	if err := c.CloseHandle(out.Handle); err != nil {
		t.Fatal(err)
	}
	mu.Lock()
	defer mu.Unlock()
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
	backing := newMemConnector()
	storage := func(request map[string]any) (any, error) {
		op, _ := request["op"].(string)
		collection, _ := request["collection"].(string)
		key, _ := request["key"].(string)
		record, _ := request["record"].(map[string]any)
		switch op {
		case "get":
			row, found, err := backing.Get(collection, key)
			if !found {
				return nil, err
			}
			return row, err
		case "put":
			return nil, backing.Put(collection, key, record)
		case "query":
			rows, err := backing.scanQuiet(collection)
			if rows == nil {
				rows = []map[string]any{}
			}
			return rows, err
		}
		return nil, fmt.Errorf("unexpected op %q", op)
	}
	out, err := c.PersistenceOpenConnector(ish.PersistenceOpenConnectorRequest{ScanMode: ptr(false)}, storageRequests(storage))
	if err != nil {
		t.Fatal(err)
	}
	store := ish.PersistenceStoreFromHandle(c, out.Handle)
	if store.Handle != out.Handle {
		t.Fatalf("handle %q, want %q", store.Handle, out.Handle)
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

// storageRequests serves Rust's "__ish_storage" requests (JSON with exact numbers) with storage.
func storageRequests(storage func(map[string]any) (any, error)) ish.Handlers {
	return ish.Handlers{"__ish_storage": func(_ context.Context, _, args string) (string, error) {
		decoder := json.NewDecoder(strings.NewReader(args))
		decoder.UseNumber()
		var request map[string]any
		if err := decoder.Decode(&request); err != nil {
			return "", err
		}
		out, err := storage(request)
		if err != nil {
			return "", err
		}
		encoded, err := json.Marshal(out)
		return string(encoded), err
	}}
}

// A storage request that fails a later plain call is that call's *Error Cause, as in every SDK.
func TestStorageFailureIsTheCauseOfTheCallItFailed(t *testing.T) {
	c := open(t)
	boom := errors.New("disk on fire")
	out, err := c.PersistenceOpenConnector(ish.PersistenceOpenConnectorRequest{ScanMode: ptr(true)},
		storageRequests(func(map[string]any) (any, error) { return nil, boom }))
	if err != nil {
		t.Fatal(err)
	}
	defer c.CloseHandle(out.Handle)
	_, err = c.PersistenceTraceStart(ish.PersistenceTraceStartRequest{Handle: out.Handle, TraceId: ptr("t"), AgentName: ptr("a"), InputPrompt: ptr("p")})
	if !errors.Is(err, boom) {
		t.Fatalf("want the storage error as cause, got %#v", err)
	}
}
