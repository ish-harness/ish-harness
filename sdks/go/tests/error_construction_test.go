package tests

import (
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// Details that cannot be written are Rust's encode_failed, raised from the typed details with the codec's own error as its cause.
func TestDetailsThatCannotBeWrittenAreRustsEncodeFailed(t *testing.T) {
	code := "approval_required"
	err := isherrors.NewError("stop", &code, map[string]any{"reason": make(chan int)}, errors.New("why"))
	var failed *isherrors.CodecError
	var unsupported *json.UnsupportedTypeError
	if !errors.As(err, &failed) || codeOf(t, err) != "encode_failed" || !errors.As(err, &unsupported) {
		t.Fatalf("got %T %v", err, err)
	}
}

func TestTypedDetailsAreNilWhenARequiredMemberIsMissing(t *testing.T) {
	code := "approval_required"
	var typed *isherrors.ApprovalRequiredError
	if err := isherrors.NewError("stop", &code, map[string]any{"kind": "x"}, nil); !errors.As(err, &typed) || typed.Details != nil {
		t.Fatalf("got %T with details %+v", err, typed)
	}
	if err := isherrors.NewError("stop", &code, map[string]any{"reason": "r"}, nil); !errors.As(err, &typed) || typed.Details == nil || typed.Details.Reason != "r" {
		t.Fatalf("complete details were not read: %v", err)
	}
}

func TestACancellationWithNoLibraryIsAnErrorNotAPanic(t *testing.T) {
	const child = "ISH_TEST_NO_LIBRARY_CHILD"
	if os.Getenv(child) != "" {
		if cancellation, err := ish.NewCancellation(); err == nil || cancellation != nil {
			t.Fatal("a cancellation was made with no library")
		}
		return
	}
	run := exec.Command(os.Args[0], "-test.run=^TestACancellationWithNoLibraryIsAnErrorNotAPanic$")
	run.Env = append(os.Environ(), child+"=1", "ISH_NATIVE_LIBRARY="+filepath.Join(t.TempDir(), "absent.so"))
	if output, err := run.CombinedOutput(); err != nil {
		t.Fatalf("the child: %v\n%s", err, output)
	}
}

func TestATypedErrorIsBuiltAndReadWithoutALibrary(t *testing.T) {
	const child = "ISH_TEST_TYPED_ERROR_CHILD"
	if os.Getenv(child) != "" {
		err := isherrors.NewBudgetExceededError("spent", isherrors.BudgetExceededDetails{Kind: new("x")})
		if *err.Code() != "budget_exceeded" || err.Message() != "spent" || *err.Details.Kind != "x" || err.Details.Reason != "" {
			t.Fatalf("built %v %+v", err, err.Details)
		}
		return
	}
	run := exec.Command(os.Args[0], "-test.run=^TestATypedErrorIsBuiltAndReadWithoutALibrary$")
	run.Env = append(os.Environ(), child+"=1", "ISH_NATIVE_LIBRARY="+filepath.Join(t.TempDir(), "absent.so"))
	if output, err := run.CombinedOutput(); err != nil {
		t.Fatalf("the child: %v\n%s", err, output)
	}
}

// The record of an error the caller made is its details as given, and the raw details are written from it when they are read.
func TestTheRecordOfAnErrorTheCallerMadeIsItsDetails(t *testing.T) {
	made := isherrors.NewBudgetExceededError("spent", isherrors.BudgetExceededDetails{Kind: new("x")})
	made.Details.Reason = "changed after"
	if raw := sent(made.RawDetails()); raw["kind"] != "x" || raw["reason"] != "changed after" {
		t.Fatalf("raw details %v", raw)
	}
}

func TestATypedErrorRaisedInAToolArrivesWithItsCodeMessageAndDetails(t *testing.T) {
	var calls atomic.Int64
	agent := ish.Agent{ToolErrors: new(types.ToolErrorPolicyRaise), ModelHandler: hostModel(&calls), Tools: []ish.Tool{echoTool(func(map[string]any) (any, error) {
		return nil, isherrors.NewBudgetExceededError("spent", isherrors.BudgetExceededDetails{Kind: new("x")})
	})}}
	_, err := agent.Run("x")
	var arrived *isherrors.BudgetExceededError
	if !errors.As(err, &arrived) || *arrived.Code() != "budget_exceeded" || arrived.Message() != "spent" || sent(arrived.RawDetails())["kind"] != "x" {
		t.Fatalf("got %T %v", err, err)
	}
}

func TestReplacingDetailsReplacesTheRecordThatIsWritten(t *testing.T) {
	made := isherrors.NewBudgetExceededError("spent", isherrors.BudgetExceededDetails{Kind: new("x")})
	var root *isherrors.Error
	if !errors.As(made, &root) {
		t.Fatal("no root error")
	}
	made.Details = &isherrors.BudgetExceededDetails{Kind: new("y")}
	for _, raw := range []map[string]any{sent(made.RawDetails()), sent(root.RawDetails())} {
		if raw["kind"] != "y" {
			t.Fatalf("raw details %v", raw)
		}
	}
	report, err := json.Marshal(made)
	if err != nil || !strings.Contains(string(report), `"kind":"y"`) {
		t.Fatalf("report %s %v", report, err)
	}
	made.Details = nil
	if raw := sent(made.RawDetails()); raw == nil || len(raw) != 0 {
		t.Fatalf("raw details of no record %v", raw)
	}
}

func TestOnlyAClassWithDocumentedMembersHasDetails(t *testing.T) {
	for _, without := range []any{isherrors.Error{}, isherrors.RunnerClosedError{}} {
		if _, ok := reflect.TypeOf(without).FieldByName("Details"); ok {
			t.Fatalf("%T has Details", without)
		}
	}
}
