// The number of native calls a request takes does not grow with the number of values in it.
package tests

import (
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

const nativeCallsChild = "ISH_TEST_NATIVE_CALLS_CHILD"

type counted struct {
	Name  string  `json:"name"`
	Score float64 `json:"score,omitempty"`
	Data  []byte  `json:"data"`
}

func TestARequestTakesTheSameNativeCallsWhateverItsSize(t *testing.T) {
	if size := os.Getenv(nativeCallsChild); size != "" {
		values, err := strconv.Atoi(size)
		if err != nil {
			t.Fatal(err)
		}
		sendValues(t, values)
		return
	}
	calls := func(values int) []string {
		t.Helper()
		trace := filepath.Join(t.TempDir(), "trace")
		child := exec.Command(os.Args[0], "-test.run=^TestARequestTakesTheSameNativeCallsWhateverItsSize$")
		child.Env = append(os.Environ(), nativeCallsChild+"="+strconv.Itoa(values), "ISH_ABI_UNION_TRACE_FILE="+trace)
		if output, err := child.CombinedOutput(); err != nil {
			t.Fatalf("the child: %v\n%s", err, output)
		}
		written, err := os.ReadFile(trace)
		if err != nil {
			t.Fatal(err)
		}
		return strings.Split(strings.TrimSpace(string(written)), "\n")
	}
	// Rust judges the path of a walk every 4096 steps, and no value takes 64: nothing else is asked more often for more values
	small, large := calls(2), calls(5000)
	judged := 0
	for _, name := range large {
		if strings.HasPrefix(name, "WireWalkPath") {
			judged++
		}
	}
	if judged > 3*5000*64/4096 || len(large)-judged > len(small) {
		t.Fatalf("2 values took %d native calls, 5000 took %d, %d of them to judge a path", len(small), len(large), judged)
	}
}

func sendValues(t *testing.T, values int) {
	t.Helper()
	pad, err := ish.NewScratchpad(ish.ScratchpadOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = pad.Close() }()
	held := make([]any, 0, values)
	stamp := 1.5
	for index := range values {
		text := "value " + strconv.Itoa(index)
		held = append(held, []any{text, float64(index) + 0.5, &counted{Name: text, Score: 1, Data: []byte(text)}, map[string]any{text: true},
			&types.A2aEndpointRegisterRequest{}, &types.A2aMessageInput{Sender: text, Recipient: "b", Payload: index, Timestamp: &stamp}})
	}
	if err := pad.Set("k", held); err != nil {
		t.Fatal(err)
	}
	// a value Rust refuses is still refused, in a large request too
	if err := pad.Set("k", append(held, math.Inf(1))); err == nil {
		t.Fatal("an infinite number was accepted")
	}
	if err := pad.Set("k", append(held, "\xff")); err == nil {
		t.Fatal("a string that is not Unicode was accepted")
	}
}
