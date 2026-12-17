package tests

import (
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// A zero-value or unopened object answers like the other SDKs' closed object: Rust's own error or a no-op, never a panic.
func TestZeroValuesNeverPanic(t *testing.T) {
	t.Run("client", func(t *testing.T) {
		_, err := ish.IshClient{}.CryptoSha256(sha("abc"))
		if code := codeOf(t, err); code != "client_closed" {
			t.Fatalf("code = %s (%v)", code, err)
		}
	})
	t.Run("client opening an object", func(t *testing.T) {
		_, err := ish.IshClient{}.OpenAsyncFleet(ish.AsyncJobsOpenFleetRequest{}, nil)
		if code := codeOf(t, err); code != "client_closed" {
			t.Fatalf("code = %s (%v)", code, err)
		}
	})
	t.Run("cancellation", func(t *testing.T) {
		var zero ish.Cancellation
		zero.Cancel()
		(&ish.Cancellation{}).Cancel()
	})
	t.Run("durable workflow close", func(t *testing.T) {
		if err := (&ish.DurableWorkflow{}).Close(); err != nil {
			t.Fatalf("Close of an unopened workflow: %v", err)
		}
	})
	t.Run("durable workflow run step", func(t *testing.T) {
		_, err := (&ish.DurableWorkflow{}).RunStep(ish.WorkflowRunStepRequest{}, nil)
		if code := codeOf(t, err); code != "handle_closed" {
			t.Fatalf("code = %s (%v)", code, err)
		}
	})
	t.Run("ambiguity error", func(t *testing.T) {
		zero := &ish.AmbiguityError{}
		if zero.Error() != "" || zero.Message() != "" || zero.Code() != nil || len(zero.Details()) != 0 || zero.Cause() != nil || zero.Unwrap() != nil || zero.TypedDetails() != nil {
			t.Fatalf("a zero error class carries nothing: %q %v %v", zero.Error(), zero.Code(), zero.Details())
		}
	})
}
