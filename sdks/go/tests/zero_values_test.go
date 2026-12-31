package tests

import (
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
)

// A zero-value, unopened or closed object answers like the other SDKs' closed object: Rust's own error or a no-op, never a panic.
// There is no client in 0.2.0, so the client subtests become a closed class (an operation, and an object built over a closed one).
func TestZeroValuesNeverPanic(t *testing.T) {
	load(t)
	t.Run("closed class", func(t *testing.T) {
		scratch, err := ish.NewScratchpad(ish.ScratchpadOptions{})
		if err != nil {
			t.Fatal(err)
		}
		_ = scratch.Close()
		_, err = scratch.Entries()
		if code := codeOf(t, err); code != "handle_closed" {
			t.Fatalf("code = %s (%v)", code, err)
		}
	})
	t.Run("closed class opening an object", func(t *testing.T) {
		persistence, err := ish.NewPersistence(ish.PersistenceOptions{})
		if err != nil {
			t.Fatal(err)
		}
		_ = persistence.Close()
		_, err = ish.Agent{Persistence: persistence, ModelHandler: answer("done")}.Run("x")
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
		workflow, err := ish.NewWorkflow("w", ish.WorkflowOptions{})
		if err != nil {
			t.Fatal(err)
		}
		_ = workflow.Close()
		_, err = workflow.RunStep("s", "k", func(map[string]any, *ish.Cancellation) (any, error) { return nil, nil })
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

// With the object and the argument both closed, the error names the argument, as in every SDK.
func TestTheArgumentsClosedErrorComesBeforeTheObjects(t *testing.T) {
	load(t)
	policy, err := ish.NewDataPolicy(ish.DataPolicyOptions{})
	if err != nil {
		t.Fatal(err)
	}
	masker, err := ish.NewSecretMasker(ish.SecretMaskerOptions{})
	if err != nil {
		t.Fatal(err)
	}
	_ = masker.Close()
	_, argument := policy.Unmask(masker)
	_ = policy.Close()
	_, both := policy.Unmask(masker)
	if argument == nil || both == nil || both.Error() != argument.Error() {
		t.Fatalf("the argument alone: %v; both closed: %v", argument, both)
	}
	workflow, err := ish.NewWorkflow("w", ish.WorkflowOptions{})
	if err != nil {
		t.Fatal(err)
	}
	graph, err := ish.NewGraph(ish.GraphOptions{})
	if err != nil {
		t.Fatal(err)
	}
	_ = graph.Close()
	_, argument = workflow.RunGraph(graph, nil)
	_ = workflow.Close()
	_, both = workflow.RunGraph(graph, nil)
	if argument == nil || both == nil || both.Error() != argument.Error() {
		t.Fatalf("the argument alone: %v; both closed: %v", argument, both)
	}
}

// Wait on a nil Cancellation lasts the limit, as on one nobody cancels.
func TestWaitOnANilCancellationLastsItsLimit(t *testing.T) {
	load(t)
	limit := 0.03
	started := time.Now()
	var token *ish.Cancellation
	cancelled, err := token.Wait(&limit)
	if cancelled || err != nil || time.Since(started) < 30*time.Millisecond {
		t.Fatalf("Wait = %v, %v after %v", cancelled, err, time.Since(started))
	}
}
