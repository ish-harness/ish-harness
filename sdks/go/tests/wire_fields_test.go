package tests

import (
	"encoding/json"
	"reflect"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/wire"
	_ "github.com/ish-harness/ish-harness/sdks/go/ish"
)

func TestPointerHopsDoNotCountAsWireContainers(t *testing.T) {
	value := reflect.ValueOf(7)
	for range 512 {
		pointer := reflect.New(value.Type())
		pointer.Elem().Set(value)
		value = pointer
	}
	encoded, err := wire.EncodeMarked(value.Interface())
	if err != nil || string(encoded) != "7" {
		t.Fatalf("deep pointers: %s, %v", encoded, err)
	}
	var cycle any
	cycle = &cycle
	if _, err := wire.EncodeMarked(cycle); err == nil {
		t.Fatal("a pointer cycle must be refused")
	}
}

type WireLeft struct {
	X      int
	Shared int
	Label  string `json:"label,omitempty"`
}
type WireRight struct {
	X      int
	Shared int
	Label  string `json:"Label"`
}
type wireHidden struct {
	Visible string
	private string
}
type wireZero int

func (value wireZero) IsZero() bool { return value == 7 }

func TestCallerFieldsMatchEncodingJSON(t *testing.T) {
	cases := []any{
		struct {
			WireLeft
			WireRight
		}{WireLeft{1, 2, "left"}, WireRight{3, 4, "right"}},
		struct {
			wireHidden
			Count int      `json:"count,string"`
			Empty string   `json:"empty,omitempty"`
			Zero  wireZero `json:"zero,omitzero"`
		}{wireHidden{"yes", "no"}, 42, "", 7},
		struct {
			*WireLeft
			Name string `json:"name"`
		}{nil, "test"},
		struct {
			WireLeft `json:"nested"`
			X        string `json:"X"`
		}{WireLeft{1, 2, "value"}, "outer"},
		struct {
			A int    `json:"a,string"`
			B bool   `json:"b,string"`
			C string `json:"c,string"`
			D int    `json:"-"`
		}{12, true, "hello", 1},
	}
	for _, value := range cases {
		want, err := json.Marshal(value)
		if err != nil {
			t.Fatal(err)
		}
		got, err := wire.EncodeMarked(value)
		if err != nil {
			t.Fatal(err)
		}
		var a, b any
		if err = json.Unmarshal(want, &a); err != nil {
			t.Fatal(err)
		}
		if err = json.Unmarshal(got, &b); err != nil {
			t.Fatal(err)
		}
		if !reflect.DeepEqual(a, b) {
			t.Errorf("%T: got %s, want %s", value, got, want)
		}
	}
}
