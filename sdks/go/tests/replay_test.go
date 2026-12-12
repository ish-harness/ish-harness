package tests

import (
	"bytes"
	"encoding/json"
	"os"
	"reflect"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// canonical decodes JSON, drops object members that are null (a nil optional field is omitted, so an
// explicit null and an absent member are the same request) and reads numbers as float64.
func canonical(raw []byte) (any, error) {
	dec := json.NewDecoder(bytes.NewReader(raw))
	var v any
	err := dec.Decode(&v)
	return dropNulls(v), err
}

func dropNulls(v any) any {
	switch x := v.(type) {
	case map[string]any:
		for k, e := range x {
			if e == nil {
				delete(x, k)
			} else {
				x[k] = dropNulls(e)
			}
		}
	case []any:
		for i := range x {
			x[i] = dropNulls(x[i])
		}
	}
	return v
}

// TestTypedRequestsRoundTripRecordedPayloads replays every (operation, payload) pair Rust received
// during the conformance run (ISH_TRACE_ROWS=<file written by run_generated.py --traces>) through the
// generated request structs. A payload the struct accepts must re-encode to the same JSON; payloads
// the closed schema rejects are counted (the conformance suite sends deliberately invalid probes).
func TestTypedRequestsRoundTripRecordedPayloads(t *testing.T) {
	path := os.Getenv("ISH_TRACE_ROWS")
	if path == "" {
		t.Skip("set ISH_TRACE_ROWS to a file written by generated/conformance/run_generated.py --traces")
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var rows [][2]string
	if err := json.Unmarshal(raw, &rows); err != nil {
		t.Fatal(err)
	}
	var accepted, rejected, untyped, mismatched int
	for _, row := range rows {
		ctor, ok := ish.RequestTypes[row[0]]
		if !ok {
			untyped++
			continue
		}
		want, err := canonical([]byte(row[1]))
		if err != nil {
			continue
		}
		req := ctor()
		if err := json.Unmarshal([]byte(row[1]), req); err != nil {
			rejected++
			t.Logf("schema-rejected %s: %.110s -> %v", row[0], row[1], err)
			continue
		}
		again, err := json.Marshal(req)
		if err != nil {
			t.Errorf("%s: marshal: %v", row[0], err)
			continue
		}
		got, _ := canonical(again)
		if !reflect.DeepEqual(got, want) {
			mismatched++
			if mismatched <= 10 {
				t.Errorf("%s: round trip changed payload\n want %s\n  got %s", row[0], row[1], again)
			}
			continue
		}
		accepted++
	}
	t.Logf("rows=%d typed-lossless=%d typed-rejected-by-schema=%d untyped-ops=%d mismatched=%d", len(rows), accepted, rejected, untyped, mismatched)
	if mismatched > 0 {
		t.Fail()
	}
}
