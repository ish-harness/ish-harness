// A failure of Go's own JSON codec is Rust's error, a handle is read by Rust, and a loop's stream is closed before the loop reads an error.
package tests

import (
	"encoding/json"
	"errors"
	"reflect"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/internal/wire"
	_ "github.com/ish-harness/ish-harness/sdks/go/ish"
)

func failureCode(err error) string {
	var typed interface{ Code() *string }
	if !errors.As(err, &typed) || typed.Code() == nil {
		return ""
	}
	return *typed.Code()
}

func TestAFailureOfTheCodecIsRustsError(t *testing.T) {
	must(core.LoadedLibrary())
	_, err := wire.Ask[any]("HostShape", func() {})
	if code := failureCode(core.Lift(err)); code != "encode_failed" {
		t.Fatalf("a question that cannot be written: %q (%v)", code, err)
	}
	var target []string
	err = wire.DecodeOn(nil, []byte("not json"), &target)
	if code := failureCode(core.Lift(err)); code != "decode_failed" {
		t.Fatalf("an answer that cannot be read: %q (%v)", code, err)
	}
}

func TestRustReadsTheHandleUnderTheMemberAsked(t *testing.T) {
	must(core.LoadedLibrary())
	handle, err := core.HandleField(core.Raw(`{"run_handle":"r1"}`), "run_handle")
	if err != nil || handle != "r1" {
		t.Fatalf("%q %v", handle, err)
	}
	_, err = core.HandleField(core.Raw(`{"handle":"h1"}`), "stream")
	if code := failureCode(err); code != "no_handle" {
		t.Fatalf("an answer without the member: %q (%v)", code, err)
	}
	if _, err = core.HandleField(core.Raw("not json"), "handle"); failureCode(err) == "" {
		t.Fatalf("an answer that cannot be read has no code of Rust's: %v", err)
	}
}

func TestAStreamIsClosedBeforeItsLoopReadsAnError(t *testing.T) {
	opened := must(core.UnionAs[struct {
		Stream  string          `json:"stream"`
		Request json.RawMessage `json:"request"`
	}]("HostStream", []byte(`{"action":"start","request":{}}`)))
	stream := core.NewSubjectCell(opened.Stream, true, nil, "stream", nil)
	failure := errors.New("the event does not decode")
	var closed []bool
	core.Pull(stream, func() (*int, error) { return nil, failure }, func(_ int, err error) bool {
		closed = append(closed, errors.Is(err, failure) && closedCell(t, stream))
		return true
	})
	if !reflect.DeepEqual(closed, []bool{true}) {
		t.Fatalf("the loop read the error of an open stream: %v", closed)
	}
}

func TestAHandleMemberTheAnswerDoesNotHoldIsTheZeroValue(t *testing.T) {
	cell := core.NewSubjectCell("h", false, nil, "handle", json.RawMessage(`{"name":"n","empty":null}`))
	if name, err := core.CreatedMember[string](cell, "name"); err != nil || name != "n" {
		t.Fatalf("%q %v", name, err)
	}
	for _, field := range []string{"empty", "missing"} {
		text, err := core.CreatedMember[string](cell, field)
		flag, flagErr := core.CreatedMember[bool](cell, field)
		list, listErr := core.CreatedMember[[]string](cell, field)
		if err != nil || flagErr != nil || listErr != nil || text != "" || flag || len(list) != 0 {
			t.Fatalf("%s: %q %v %v, %v %v %v", field, text, flag, list, err, flagErr, listErr)
		}
	}
}
