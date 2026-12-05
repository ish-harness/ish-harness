package ish

import (
	"strings"
	"sync"
	"testing"
)

type testStorageConnector struct {
	mu   sync.Mutex
	rows map[string]map[string]any
}

func newTestStorageConnector() *testStorageConnector {
	return &testStorageConnector{rows: map[string]map[string]any{}}
}
func (s *testStorageConnector) recordKey(collection, key string) string {
	return collection + "/" + key
}
func (s *testStorageConnector) Get(collection, key string) (map[string]any, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	value, ok := s.rows[s.recordKey(collection, key)]
	return value, ok, nil
}
func (s *testStorageConnector) Put(collection, key string, record map[string]any) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.rows[s.recordKey(collection, key)] = record
	return nil
}
func (s *testStorageConnector) PutIf(collection, key string, record map[string]any, revision *uint64) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	k := s.recordKey(collection, key)
	old, ok := s.rows[k]
	if revision == nil {
		if ok {
			return false, nil
		}
	} else {
		if !ok {
			return false, nil
		}
		current, _ := old["revision"].(float64)
		if uint64(current) != *revision {
			return false, nil
		}
	}
	s.rows[k] = record
	return true, nil
}
func (s *testStorageConnector) Query(collection string, filters map[string]any, orderBy *string, descending bool, limit *int) ([]map[string]any, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows := []map[string]any{}
	for key, row := range s.rows {
		if len(key) >= len(collection)+1 && key[:len(collection)+1] == collection+"/" {
			match := true
			for field, expected := range filters {
				if row[field] != expected {
					match = false
					break
				}
			}
			if match {
				rows = append(rows, row)
			}
		}
	}
	if limit != nil && len(rows) > *limit {
		rows = rows[:*limit]
	}
	return rows, nil
}
func (s *testStorageConnector) Delete(collection, key string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	k := s.recordKey(collection, key)
	_, ok := s.rows[k]
	delete(s.rows, k)
	return ok, nil
}

func TestConnectorPersistenceStoreRoundTrip(t *testing.T) {
	client := testClient(t)
	connector := newTestStorageConnector()
	store, err := NewConnectorPersistenceStore(client, connector, "Memory", 16, "Reject")
	if err != nil {
		t.Fatal(err)
	}
	if err := store.StartTrace("go-connector-trace", "agent", "hello", nil); err != nil {
		t.Fatal(err)
	}
	limit := uint64(10)
	traces, err := store.ListTraces(&limit)
	if err != nil || len(traces) != 1 {
		t.Fatalf("traces=%v err=%v", traces, err)
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestConnectorPersistenceStoreForwardsExplicitInvalidOptionsToRust(t *testing.T) {
	client := testClient(t)
	connector := newTestStorageConnector()
	if _, err := NewConnectorPersistenceStore(client, connector, "", 16, "Reject"); err == nil || !strings.Contains(err.Error(), "unsupported persistence mode ''") {
		t.Fatalf("empty mode should be rejected by Rust, got %v", err)
	}
	if _, err := NewConnectorPersistenceStore(client, connector, "Memory", 16, ""); err == nil || !strings.Contains(err.Error(), "unsupported overflow policy ''") {
		t.Fatalf("empty overflow policy should be rejected by Rust, got %v", err)
	}
}

type wideTestStorageConnector struct {
	*testStorageConnector
	queryLimit *uint64
}

func (s *wideTestStorageConnector) QueryWide(collection string, filters map[string]any, orderBy *string, descending bool, limit *uint64) ([]map[string]any, error) {
	s.queryLimit = limit
	return nil, nil
}

func TestStorageConnectorWideQueryLimitsAreLossless(t *testing.T) {
	wide := &wideTestStorageConnector{testStorageConnector: newTestStorageConnector()}
	maxUint := ^uint64(0)
	if _, err := queryStorageConnector(wide, "traces", nil, nil, false, &maxUint); err != nil {
		t.Fatal(err)
	}
	if wide.queryLimit == nil || *wide.queryLimit != maxUint {
		t.Fatalf("wide connector received limit %v, want %d", wide.queryLimit, maxUint)
	}

	legacy := newTestStorageConnector()
	tooLargeForInt := uint64(^uint(0)>>1) + 1
	if _, err := queryStorageConnector(legacy, "traces", nil, nil, false, &tooLargeForInt); err == nil {
		t.Fatal("legacy int-based connector should reject a limit it cannot represent")
	}
}
