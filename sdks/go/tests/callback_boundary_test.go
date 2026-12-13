package tests

import (
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/native"
)

// The kernel installs the one completion dispatcher every notify of every entry point reaches.
func TestKernelInstallsTheCompletionDispatcher(t *testing.T) {
	_ = ish.NewClient // link the kernel package
	if native.CompletionDispatch == nil {
		t.Fatal("kernel did not install native.CompletionDispatch")
	}
}
