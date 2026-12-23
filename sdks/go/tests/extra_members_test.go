package tests

import (
	"encoding/json"
	"errors"
	"reflect"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
)

// The members of a call are laid out the same in its three request forms: what the caller gave (the request's members and the handle ids of the objects
// given), under it what a value class carries, over it what the call fixes.
func TestTheMembersACallAddsAreLaidOverItsRequest(t *testing.T) {
	id := func(text string) (string, error) { return "id_" + text, nil }
	request := map[string]any{"name": "n", "handle": "the caller's", "carried": "the caller's"}
	added := func(fixes bool) *core.Extra {
		extra := core.NewExtra()
		core.Object(extra, "persistence", "store", id)
		core.Objects(extra, "clients", []string{"a", "b"}, id)
		if fixes {
			core.Object(extra, "both", "given", id)
			extra.Set("both", "fixed")
			extra.ID("handle", func() (string, error) { return "own", nil })
		}
		return extra
	}
	carried := map[string]any{"carried": "the class's", "private": "not a carried member"}
	clients := []any{"id_a", "id_b"}
	for _, form := range []struct {
		name string
		make func(*core.Extra) (any, error)
		want map[string]any
	}{
		{"payload", func(e *core.Extra) (any, error) { return e.Payload(request) }, map[string]any{"carried": "the caller's"}},
		{"opening", func(e *core.Extra) (any, error) { return e.Opening(request) }, map[string]any{"carried": "the caller's"}},
		{"carried", func(e *core.Extra) (any, error) { return e.Carried(carried, request, "carried") }, map[string]any{"carried": "the class's"}},
	} {
		for _, fixes := range []bool{false, true} {
			want := map[string]any{"name": "n", "handle": "the caller's", "persistence": "id_store", "clients": clients}
			for key, value := range form.want {
				want[key] = value
			}
			if fixes {
				want["handle"], want["both"] = "own", "fixed"
			}
			made, err := form.make(added(fixes))
			if err != nil {
				t.Fatalf("%s: %v", form.name, err)
			}
			if got := asObject(t, made); !reflect.DeepEqual(got, want) {
				t.Errorf("%s (fixes members: %v) is %v, want %v", form.name, fixes, got, want)
			}
		}
		closed := core.NewExtra()
		core.Object(closed, "persistence", "store", func(string) (string, error) { return "", errors.New("closed") })
		if made, err := form.make(closed); err == nil || err.Error() != "closed" {
			t.Errorf("%s of an object without a handle is %v, %v", form.name, made, err)
		}
	}
}

func asObject(t *testing.T, value any) map[string]any {
	t.Helper()
	text, err := json.Marshal(value)
	if err != nil {
		t.Fatal(err)
	}
	var object map[string]any
	if err := json.Unmarshal(text, &object); err != nil {
		t.Fatal(err)
	}
	return object
}
