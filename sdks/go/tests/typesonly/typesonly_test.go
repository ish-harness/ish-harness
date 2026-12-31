// A program that imports only package ish/types: a value Rust refuses is returned as an error.
package typesonly

import (
	"encoding/json"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func TestARefusedValueReturnsItsError(t *testing.T) {
	var message types.ChatMessage
	if err := json.Unmarshal([]byte(`{"role":"user","content":[{"type":"no such part"}]}`), &message); err == nil || err.Error() == "" {
		t.Fatalf("decoding answered %v", err)
	}
}
