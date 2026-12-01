package ish

import "testing"

func TestExportedCallbacksRecoverBeforeReturningToC(t *testing.T) {
	// A zero cgo.Handle panics on Value/Delete. Calling every exported entry
	// point with it verifies that no panic can escape back through C.
	goIshStreamCallback(nil, nil)
	if status := goIshPolicyCheckCallback(nil, nil); status != -1 {
		t.Fatalf("policy check panic status = %d, want -1", status)
	}
	if status := goIshPolicyDecisionCallback(nil, nil, nil); status != -1 {
		t.Fatalf("policy decision panic status = %d, want -1", status)
	}
	if status := goIshToolCallback(nil, nil, nil, nil); status != 1 {
		t.Fatalf("tool panic status = %d, want 1", status)
	}
	if status := goIshLifecycleCallback(nil, nil, nil); status != -1 {
		t.Fatalf("lifecycle panic status = %d, want -1", status)
	}
	if status := goIshModelCallback(nil, nil, nil); status != -1 {
		t.Fatalf("model panic status = %d, want -1", status)
	}
	if status := goIshStorageCallback(nil, nil, nil); status != -1 {
		t.Fatalf("storage panic status = %d, want -1", status)
	}
	goIshStorageCloseCallback(nil)
}
