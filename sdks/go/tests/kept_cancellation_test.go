package tests

import (
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// keptCancellation is the Cancellation a function received, kept after its call ended; `outer` is the call's own.
func keptCancellation(t *testing.T, outer *ish.Cancellation) (kept *ish.Cancellation) {
	persistence, err := ish.NewPersistence(ish.PersistenceOptions{Mode: new(types.WalModeMemory)})
	if err != nil {
		t.Fatal(err)
	}
	defer persistence.Close()
	_, err = (&ish.SideEffect{Persistence: persistence}).ExecuteWith("intent", "step", "keep", types.SideEffectCapabilityTierStableIdempotency,
		func(_ map[string]any, cancellation *ish.Cancellation) (any, error) {
			kept = cancellation
			return true, nil
		}, types.TransactionalSideEffectRunRequest{Cancellation: outer})
	if err != nil || kept == nil {
		t.Fatalf("error %v", err)
	}
	return kept
}

func TestAKeptCancellationSeesTheLaterCancelOfItsCall(t *testing.T) {
	outer := must(ish.NewCancellation())
	kept := keptCancellation(t, outer)
	if kept.IsCancelled() {
		t.Fatal("cancelled before anything cancelled it")
	}
	outer.Cancel()
	if !kept.IsCancelled() {
		t.Fatal("the later cancel of the call was missed")
	}
}

func TestAKeptCancellationKeepsItsOwnCancel(t *testing.T) {
	kept := keptCancellation(t, must(ish.NewCancellation()))
	kept.Cancel()
	wait := 0.0
	cancelled, err := kept.Wait(&wait)
	if err != nil || !cancelled || !kept.IsCancelled() {
		t.Fatalf("waited %v, %v; cancelled %v", cancelled, err, kept.IsCancelled())
	}
}

// must is the value of a call that cannot fail here.
func must[T any](value T, err error) T {
	if err != nil {
		panic(err)
	}
	return value
}
