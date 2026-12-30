// A loop whose event cannot be decoded gets decode_failed and its stream is closed once; a close that fails there has no
// caller, so it is a warning of Rust's.
package tests

import (
	"bytes"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"reflect"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

const loopEventChild = "ISH_TEST_LOOP_EVENT_CHILD"

// refusedEvent is a type no event decodes to; `refusing` runs while one is being decoded.
type refusedEvent struct{}

var refusing = func() {}

func (*refusedEvent) UnmarshalJSON([]byte) error {
	refusing()
	return errors.New("no event decodes to this")
}

func loopOverAnUnreadableEvent(t *testing.T, closeFails bool) {
	stream, err := (ish.Agent{ModelHandler: streamingModel("a")}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	pulls := *(**core.Pulls)(reflect.ValueOf(stream).Elem().FieldByName("pulls").Addr().UnsafePointer())
	cell := *(**core.HandleCell)(reflect.ValueOf(pulls).Elem().FieldByName("stream").Addr().UnsafePointer())
	id, err := cell.ID()
	if err != nil {
		t.Fatal(err)
	}
	if closeFails {
		// released behind the SDK's back once the event is here: the close of the stream is then refused
		refusing = func() {
			if _, err := core.NativeCall("handle.close", fmt.Sprintf(`{"handle":%q}`, id)); err != nil {
				t.Error(err)
			}
		}
	}
	var failures []string
	core.Pull(cell, func() (*refusedEvent, error) { return core.NextEvent[refusedEvent](pulls, pulls.Loop(), nil, false) },
		func(_ refusedEvent, err error) bool {
			failures = append(failures, failureCode(err))
			return len(failures) < 3
		})
	if !reflect.DeepEqual(failures, []string{"decode_failed"}) || !closedCell(t, cell) {
		t.Fatalf("the loop read %v; closed: %v", failures, closedCell(t, cell))
	}
	if _, err := stream.Result(); codeOf(t, err) != "stream_closed" {
		t.Fatalf("the result: %v", err)
	}
}

// A stream released by its id is refused at the loop's turn, as in every SDK: stream_closed, no cause, nothing for the warnings.
func loopOverAReleasedStream(t *testing.T) {
	stream, err := (ish.Agent{ModelHandler: streamingModel("a")}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	pulls := *(**core.Pulls)(reflect.ValueOf(stream).Elem().FieldByName("pulls").Addr().UnsafePointer())
	cell := *(**core.HandleCell)(reflect.ValueOf(pulls).Elem().FieldByName("stream").Addr().UnsafePointer())
	id, err := cell.ID()
	if err != nil {
		t.Fatal(err)
	}
	if _, err := core.NativeCall("handle.close", fmt.Sprintf(`{"handle":%q}`, id)); err != nil {
		t.Fatal(err)
	}
	var failures []error
	for _, err := range stream.Events() {
		failures = append(failures, err)
		if len(failures) == 3 {
			break
		}
	}
	if len(failures) != 1 || codeOf(t, failures[0]) != "stream_closed" || errors.Unwrap(failures[0]) != nil {
		t.Fatalf("the loop read %v", failures)
	}
	if _, err := stream.Result(); codeOf(t, err) != "stream_closed" {
		t.Fatalf("the result: %v", err)
	}
	// closing it says so once, and then nothing
	if code := codeOf(t, stream.Close()); code != "stream_closed" {
		t.Fatalf("the close: %v", code)
	}
	if err := stream.Close(); err != nil {
		t.Fatalf("the second close: %v", err)
	}
}

func TestALoopEventThatCannotBeDecodedClosesItsStreamOnce(t *testing.T) {
	if part := os.Getenv(loopEventChild); part != "" {
		if part == "released" {
			loopOverAReleasedStream(t)
		} else {
			loopOverAnUnreadableEvent(t, part == "close fails")
		}
		return
	}
	for part, warnings := range map[string]int{"close": 0, "close fails": 1, "released": 0} {
		child := exec.Command(os.Args[0], "-test.run=^TestALoopEventThatCannotBeDecodedClosesItsStreamOnce$")
		child.Env = append(os.Environ(), loopEventChild+"="+part)
		var written bytes.Buffer
		child.Stderr = &written
		if output, err := child.Output(); err != nil {
			t.Fatalf("%s: %v\n%s%s", part, err, output, &written)
		}
		if got := strings.Count(written.String(), "ish: warning: an error nobody was waiting for"); got != warnings {
			t.Fatalf("%s: %d warnings\n%s", part, got, &written)
		}
	}
}

func closedCell(t *testing.T, cell interface{ IsClosed() (bool, error) }) bool {
	closed, err := cell.IsClosed()
	if err != nil {
		t.Fatal(err)
	}
	return closed
}
