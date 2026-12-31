package tests

import (
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// The function given to SideEffect.Execute is registered under the tool's name.
func TestASideEffectRunsTheFunctionGivenForItsTool(t *testing.T) {
	persistence, err := ish.NewPersistence(ish.PersistenceOptions{Mode: new(types.WalModeMemory)})
	if err != nil {
		t.Fatal(err)
	}
	defer persistence.Close()
	effect := &ish.SideEffect{Persistence: persistence}
	calls := 0
	_, err = effect.Execute("intent", "step", "send_email", types.SideEffectCapabilityTierStableIdempotency,
		func(map[string]any, *ish.Cancellation) (any, error) {
			calls++
			return map[string]any{"sent": true}, nil
		})
	if err != nil || calls != 1 {
		t.Fatalf("error %v after %d calls", err, calls)
	}
}
