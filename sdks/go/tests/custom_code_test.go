package tests

import (
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish/errors"
)

// An error built with a code of its own keeps it, as in every SDK.
func TestAConstructedErrorKeepsTheCodeItWasGiven(t *testing.T) {
	code := "custom_code"
	err := errors.NewError("boom", &code, nil, nil)
	if got := codeOf(t, err); got != code || err.Error() != "boom" {
		t.Fatalf("%v (%s)", err, got)
	}
}
