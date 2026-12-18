package tests

import (
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
)

// A zero-value, unopened or closed object answers like the other SDKs' closed object: Rust's own error or a no-op, never a panic.
// There is no client in 0.2.0, so the client subtests become a closed class (an operation, and an object built over a closed one).
func TestZeroValuesNeverPanic(t *testing.T) {
	load(t)
	t.Run("closed class", func(t *testing.T) {
		scratch := &ish.Scratchpad{}
		if _, err := scratch.ScratchpadHandle(); err != nil {
			t.Fatal(err)
		}
		_ = scratch.Close()
		_, err := scratch.Entries()
		if code := codeOf(t, err); code != "handle_closed" {
			t.Fatalf("code = %s (%v)", code, err)
		}
	})
	t.Run("closed class opening an object", func(t *testing.T) {
		persistence := &ish.Persistence{}
		if _, err := persistence.PersistenceHandle(); err != nil {
			t.Fatal(err)
		}
		_ = persistence.Close()
		_, err := ish.Agent{Persistence: persistence, ModelHandler: answer("done")}.Run("x")
		if code := codeOf(t, err); code != "handle_closed" {
			t.Fatalf("code = %s (%v)", code, err)
		}
	})
	t.Run("cancellation", func(t *testing.T) {
		var zero ish.Cancellation
		zero.Cancel()
		(&ish.Cancellation{}).Cancel()
	})
	t.Run("durable workflow close", func(t *testing.T) {
		if err := (&ish.Workflow{}).Close(); err != nil {
			t.Fatalf("Close of an unopened workflow: %v", err)
		}
	})
	t.Run("durable workflow run step", func(t *testing.T) {
		workflow := &ish.Workflow{WorkflowID: new("w")}
		if _, err := workflow.WorkflowHandle(); err != nil {
			t.Fatal(err)
		}
		_ = workflow.Close()
		_, err := workflow.RunStep("s", "k", func(map[string]any, *ish.Cancellation) (any, error) { return nil, nil })
		if code := codeOf(t, err); code != "handle_closed" {
			t.Fatalf("code = %s (%v)", code, err)
		}
	})
	t.Run("ambiguity error", func(t *testing.T) {
		zero := &isherrors.AmbiguityError{}
		if zero.Error() != "" || zero.Message() != "" || zero.Code() != nil || zero.Details != nil || zero.Cause() != nil || zero.Unwrap() != nil {
			t.Fatalf("a zero error class carries nothing: %q %v %v", zero.Error(), zero.Code(), zero.Details)
		}
	})
}
