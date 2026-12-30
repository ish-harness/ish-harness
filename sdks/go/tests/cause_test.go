package tests

import (
	"errors"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/wire"
	_ "github.com/ish-harness/ish-harness/sdks/go/ish"
)

func TestTheCauseOfAFailureEnvelopeIsTheErrorsCause(t *testing.T) {
	library, err := wire.Asked(nil)
	if err != nil {
		t.Fatal(err)
	}
	_, err = wire.OpenData(library, `{"ok":false,"error":"no","code":"decode_failed","details":{},"cause":"why it failed"}`, true)
	if cause := errors.Unwrap(err); cause == nil || cause.Error() != "why it failed" {
		t.Fatalf("the cause of %v is %v", err, cause)
	}
}
