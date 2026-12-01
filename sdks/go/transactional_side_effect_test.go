package ish

import (
	"context"
	"errors"
	"path/filepath"
	"testing"
)

func TestTransactionalSideEffectUsesRustRunnerForReplayAndStatusRecovery(t *testing.T) {
	client := testClient(t)
	store, err := NewPersistenceStore(client, filepath.Join(t.TempDir(), "side-effects.sqlite"), "DiskSync", nil, "")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = store.Close() })
	support, err := NewTransactionalSideEffectSupport(client, store.Handle)
	if err != nil {
		t.Fatal(err)
	}
	ctx := context.Background()
	executions := 0
	req := TransactionalSideEffectRequest{
		IntentID: "go-runner-stable", StepID: "step", IdempotencyKey: "go-runner-key",
		ToolName: "charge", Arguments: map[string]any{"amount": 7}, CapabilityTier: SideEffectTierStableIdempotency,
	}
	execute := func(_ context.Context, _ string, args any, _ string) (any, error) {
		executions++
		return map[string]any{"charged": args.(map[string]any)["amount"]}, nil
	}
	first, err := support.Execute(ctx, req, execute, nil)
	if err != nil || first.(map[string]any)["charged"] == nil {
		t.Fatalf("first execute result=%v err=%v", first, err)
	}
	replay, err := support.Execute(ctx, req, execute, nil)
	if err != nil || replay.(map[string]any)["charged"] == nil || executions != 1 {
		t.Fatalf("replay result=%v executions=%d err=%v", replay, executions, err)
	}

	seed := SideEffectIntent{
		IntentID: "go-runner-status", StepID: "step", IdempotencyKey: "go-runner-status-key",
		ToolName: "transfer", ArgumentsJSON: "{}", CapabilityTier: SideEffectTierStatusLookup,
		Status: SideEffectStatusPendingIntent,
	}
	if _, err := store.SaveIntent(seed); err != nil {
		t.Fatal(err)
	}
	if _, err := store.UpdateIntentStatus(seed.IntentID, SideEffectStatusCommittedIntent, nil, nil); err != nil {
		t.Fatal(err)
	}
	statusReq := TransactionalSideEffectRequest{
		IntentID: seed.IntentID, StepID: seed.StepID, IdempotencyKey: seed.IdempotencyKey,
		ToolName: seed.ToolName, Arguments: map[string]any{}, CapabilityTier: SideEffectTierStatusLookup,
	}
	statusExecutions := 0
	resolved, err := support.Execute(ctx, statusReq,
		func(context.Context, string, any, string) (any, error) { statusExecutions++; return "wrong", nil },
		func(context.Context, string) (any, error) { return map[string]any{"settled": true}, nil })
	if err != nil || resolved.(map[string]any)["settled"] != true || statusExecutions != 0 {
		t.Fatalf("found status result=%v executions=%d err=%v", resolved, statusExecutions, err)
	}

	missSeed := seed
	missSeed.IntentID = "go-runner-miss"
	missSeed.IdempotencyKey = "go-runner-miss-key"
	if _, err := store.SaveIntent(missSeed); err != nil {
		t.Fatal(err)
	}
	if _, err := store.UpdateIntentStatus(missSeed.IntentID, SideEffectStatusCommittedIntent, nil, nil); err != nil {
		t.Fatal(err)
	}
	missReq := statusReq
	missReq.IntentID = missSeed.IntentID
	missReq.IdempotencyKey = missSeed.IdempotencyKey
	missResult, err := support.Execute(ctx, missReq,
		func(context.Context, string, any, string) (any, error) {
			statusExecutions++
			return map[string]any{"retried": true}, nil
		},
		func(context.Context, string) (any, error) { return nil, nil })
	if err != nil || missResult.(map[string]any)["retried"] != true || statusExecutions != 1 {
		t.Fatalf("miss result=%v executions=%d err=%v", missResult, statusExecutions, err)
	}

	errorSeed := seed
	errorSeed.IntentID = "go-runner-manual"
	errorSeed.IdempotencyKey = "go-runner-manual-key"
	if _, err := store.SaveIntent(errorSeed); err != nil {
		t.Fatal(err)
	}
	if _, err := store.UpdateIntentStatus(errorSeed.IntentID, SideEffectStatusCommittedIntent, nil, nil); err != nil {
		t.Fatal(err)
	}
	errorReq := statusReq
	errorReq.IntentID = errorSeed.IntentID
	errorReq.IdempotencyKey = errorSeed.IdempotencyKey
	_, err = support.Execute(ctx, errorReq,
		func(context.Context, string, any, string) (any, error) {
			t.Fatal("execute must not run after uncertain lookup")
			return nil, nil
		},
		func(context.Context, string) (any, error) { return nil, errors.New("provider unavailable") })
	if err == nil {
		t.Fatal("expected manual reconciliation error")
	}
	intent, ok, getErr := store.GetIntent(errorSeed.IntentID)
	if getErr != nil || !ok || intent["status"] != string(SideEffectStatusManualReconciliationRequired) {
		t.Fatalf("intent=%v ok=%v err=%v", intent, ok, getErr)
	}
}
