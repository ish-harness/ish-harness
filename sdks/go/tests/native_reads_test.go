// Reading an answer takes one native call whatever the number of its values, and no text a caller sends is read as anything else.
package tests

import (
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func TestReadingAnAnswerTakesTheSameNativeCallsWhateverItsSize(t *testing.T) {
	const child = "ISH_TEST_NATIVE_READS_CHILD"
	if size := os.Getenv(child); size != "" {
		count, _ := strconv.Atoi(size)
		message := `{"sender":"a","recipient":"b","action":"x","payload":{"n":[1,18446744073709551616,1.5]},"message_id":"m","timestamp":2,"late":1}`
		read, err := core.DecodeAs[types.A2aHistoryResponse]([]byte(`{"messages":[` + strings.TrimSuffix(strings.Repeat(message+",", count), ",") + `]}`))
		if err != nil {
			t.Fatal(err)
		}
		numbers := read.Messages[count-1].Payload.(map[string]any)["n"].([]any)
		if len(read.Messages) != count || numbers[0] != int64(1) || reflect.TypeOf(numbers[1]).String() != "*big.Int" || numbers[2] != 1.5 {
			t.Fatalf("read %d messages, numbers %#v", len(read.Messages), numbers)
		}
		return
	}
	calls := func(count int) int {
		trace := filepath.Join(t.TempDir(), "trace")
		run := exec.Command(os.Args[0], "-test.run=^TestReadingAnAnswerTakesTheSameNativeCallsWhateverItsSize$")
		run.Env = append(os.Environ(), child+"="+strconv.Itoa(count), "ISH_ABI_UNION_TRACE_FILE="+trace)
		if output, err := run.CombinedOutput(); err != nil {
			t.Fatalf("the child: %v\n%s", err, output)
		}
		written, err := os.ReadFile(trace)
		if err != nil {
			t.Fatal(err)
		}
		return strings.Count(string(written), "\n")
	}
	if small, large := calls(2), calls(500); small != large || small > 2 {
		t.Fatalf("2 records took %d native calls, 500 took %d", small, large)
	}
}

func TestATextTheCodecCouldMistakeForAMarkArrivesAsGiven(t *testing.T) {
	reserved := []string{"1e+9998", "0e+9994", "-1e+900", "NaN", "Infinity", "bytes", `{"t":"int"}`, "$ish", "\u001fish"}
	prompt, given, sent := strings.Join(reserved, " "), map[string]any{}, map[string]any{}
	for _, text := range reserved {
		given[text] = text
	}
	var prompts []string
	echo := echoTool(func(arguments map[string]any) (any, error) {
		sent = arguments
		return "ok", nil
	})
	echo.Parameters, echo.Schema = "", map[string]any{"type": "object"}
	agent := ish.Agent{Tools: []ish.Tool{echo}, ModelHandler: func(request types.HostModelRequest, _ *ish.ModelChunks) (types.ModelResponse, error) {
		last := request.Messages[len(request.Messages)-1]
		if last.Role == "tool" {
			return types.ModelResponse{Content: new("done")}, nil
		}
		prompts = append(prompts, (*last.Content)[0].(types.TextPart).Text)
		return types.ModelResponse{ToolCalls: &[]types.ToolCall{{ID: "call_1", Name: "echo", Arguments: given}}}, nil
	}}
	if _, err := agent.Run(prompt); err != nil {
		t.Fatal(err)
	}
	if len(prompts) != 1 || prompts[0] != prompt || !reflect.DeepEqual(sent, given) {
		t.Fatalf("prompts %q, arguments %#v", prompts, sent)
	}
	pad, err := ish.NewScratchpad(ish.ScratchpadOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = pad.Close() }()
	if err := pad.Set("k", given); err != nil { // metadata keys and values are members of a request like these
		t.Fatal(err)
	}
	if held, err := pad.Get("k"); err != nil || !reflect.DeepEqual(held.Value, any(given)) {
		t.Fatalf("held %#v: %v", held, err)
	}
}
