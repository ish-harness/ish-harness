package tests

import (
	"fmt"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// A secret Go cannot write shows what Rust answers for `{"unwritable":true}`: the words every SDK shows, none of them Go's.
func TestAnUnwritableSecretShowsRustsWords(t *testing.T) {
	value := any(make(chan int))
	for _, union := range []string{"DebugText", "DebugValues"} {
		said, err := core.UnionAs[struct {
			Text string `json:"text"`
		}](union, []byte(`{"unwritable":true}`))
		if err != nil || said.Text == "" {
			t.Fatalf("%s: Rust answered %q, %v", union, said.Text, err)
		}
		if shown := core.Redacted(value, union); shown != said.Text {
			t.Fatalf("%s: Go shows %q, Rust says %q", union, shown, said.Text)
		}
	}
	said := fmt.Sprint(core.Redacted(value, "DebugValues"))
	if shown := fmt.Sprintf("%+v", types.ModelConfig{ExtraBody: &value}); !strings.Contains(shown, said) {
		t.Fatalf("%q does not show %q", shown, said)
	}
}
