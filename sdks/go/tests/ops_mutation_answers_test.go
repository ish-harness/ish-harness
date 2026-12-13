package tests

// Wrappers whose answer only Rust gives: each test asserts the value Rust returned, so a poisoned answer
// (ISH_ABI_MUTATE) fails it.

import (
	"reflect"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// TestAGUIStreamEmitReturnsRustTimestamp: agui.stream.emit.
func TestAGUIStreamEmitReturnsRustTimestamp(t *testing.T) {
	c := open(t)
	stream, err := ish.NewAGUIStream(c)
	if err != nil {
		t.Fatal(err)
	}
	defer stream.Close()
	timestamp, err := stream.Emit(ish.AguiStreamEmitRequest{EventType: ish.AguiStreamEmitRequestEventTypeToken,
		Data: map[string]any{"t": "hi"}, Timestamp: ptr(12.5)})
	if err != nil || timestamp != 12.5 {
		t.Fatalf("timestamp=%v err=%v", timestamp, err)
	}
}

// TestSubagentDefinitionToDictIsRustNormalized: subagent.definition.normalize.
func TestSubagentDefinitionToDictIsRustNormalized(t *testing.T) {
	open(t)
	definition, err := ish.NewSubagentDefinition("reviewer", map[string]any{
		"model": map[string]any{"provider": "anthropic", "model": "claude-sonnet"}})
	if err != nil {
		t.Fatal(err)
	}
	normalized, err := definition.ToDict()
	if err != nil {
		t.Fatal(err)
	}
	if normalized["name"] != "reviewer" {
		t.Fatalf("name=%v", normalized["name"])
	}
	if want := map[string]any{"provider": "anthropic", "model": "claude-sonnet"}; !reflect.DeepEqual(normalized["model"], want) {
		t.Fatalf("model=%v", normalized["model"])
	}
	if _, ok := normalized["return_direct"]; ok {
		t.Fatalf("unset return_direct is left out: %v", normalized)
	}
}
