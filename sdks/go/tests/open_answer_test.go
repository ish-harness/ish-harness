package tests

import (
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	_ "github.com/ish-harness/ish-harness/sdks/go/ish"
)

// The answer of an open call stays raw in the handle cell: a member is decoded when it is read.
func TestABadMemberOfAnOpenAnswerIsDecodeFailedWhenReadAndTheObjectCloses(t *testing.T) {
	load(t)
	answer, err := core.CreatedCell(core.Raw(`{"handle":"cycle_detector_unknown","warnings":5}`), nil, "handle", "Fleet")
	if err != nil {
		t.Fatal(err)
	}
	_, err = core.CreatedMember[[]string](answer, "warnings")
	if failureCode(err) != "decode_failed" {
		t.Fatalf("a bad member: %v", err)
	}
	if err := answer.Close(); err != nil {
		t.Fatal(err)
	}
}
