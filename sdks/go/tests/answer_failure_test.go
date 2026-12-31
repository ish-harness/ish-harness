package tests

import (
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
	"github.com/ish-harness/ish-harness/sdks/go/internal/wire"
	ishErrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
)

// With a library loaded the failure of an answer is Rust's to word: the SDK hands it the code and the loader words nothing.
func TestWithALibraryLoadedAnAnswerFailureIsWordedByRust(t *testing.T) {
	if err := core.LoadNative(); err != nil {
		t.Fatal(err)
	}
	_, err := wire.UnionAnswer(nil, "x\x00", []byte("1"))
	var unworded *wire.Failure
	if !errors.As(err, &unworded) || unworded.Code != "nul_byte" || unworded.Message != "" {
		t.Fatalf("got %T %#v", err, err)
	}
	if lifted := core.Lift(err); codeOf(t, lifted) != "nul_byte" || lifted.Error() == "" {
		t.Fatalf("lifted: %v", lifted)
	}
}

// A library that was passed is the one asked, also while none is the process's (in a process of its own, inside the ABI check).
func TestAPassedLibraryWordsTheFailureOfItsAnswer(t *testing.T) {
	if os.Getenv("ISH_PASSED_CHILD") == "" {
		child := exec.Command(os.Args[0], "-test.run=^TestAPassedLibraryWordsTheFailureOfItsAnswer$")
		child.Env = append(os.Environ(), "ISH_PASSED_CHILD=1")
		if out, err := child.CombinedOutput(); err != nil {
			t.Fatalf("%v\n%s", err, out)
		}
		return
	}
	err := native.Load(func(library *native.Lib) error {
		_, answered := wire.UnionAnswer(library, "x\x00", []byte("1"))
		var unworded *wire.Failure
		if !errors.As(answered, &unworded) || unworded.Code != "nul_byte" || unworded.Library != library {
			t.Errorf("got %T %#v", answered, answered)
		}
		if lifted := core.Lift(answered); codeOf(t, lifted) != "nul_byte" || lifted.Error() == "" {
			t.Errorf("lifted: %v", lifted)
		}
		// raised for this library while it is still being checked: it words the failure, and no second load is waited for
		if raised := core.HostErrorOn(library, "envelope_malformed", nil, nil); codeOf(t, raised) != "envelope_malformed" || raised.Error() == "" {
			t.Errorf("raised: %v", raised)
		}
		var number int
		if refused := wire.DecodeOn(library, []byte(`"x"`), &number); !errors.As(refused, &unworded) || unworded.Library != library {
			t.Errorf("a decode failure of this library: %T %#v", refused, refused)
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
}

// A detail of another type in a loader failure is left out; no other load is started and the failure stays itself.
func TestALoaderDetailOfAnotherTypeKeepsTheLoaderFailure(t *testing.T) {
	if os.Getenv("ISH_LOADER_CHILD") == "" {
		child := exec.Command(os.Args[0], "-test.run=^TestALoaderDetailOfAnotherTypeKeepsTheLoaderFailure$")
		child.Env = append(os.Environ(), "ISH_LOADER_CHILD=1", "ISH_NATIVE_LIBRARY=/nonexistent/ish")
		if out, err := child.CombinedOutput(); err != nil {
			t.Fatalf("%v\n%s", err, out)
		}
		return
	}
	raised := core.LoaderHostError(&native.Failure{Code: "library_not_found", Details: map[string]any{"path": 123}})
	var failure *ishErrors.NativeLibraryError
	if !errors.As(raised, &failure) {
		t.Fatalf("got %T %v", raised, raised)
	}
	if details := failure.Details; details == nil || details.Path != nil {
		t.Fatalf("%+v", details)
	}
}

// A detail that cannot be written is encode_failed, worded by Rust, with the writer's error as its cause.
func TestDetailsThatCannotBeWrittenAreEncodeFailed(t *testing.T) {
	if err := core.LoadNative(); err != nil {
		t.Fatal(err)
	}
	raised := core.HostError("envelope_malformed", map[string]any{"value": make(chan int)}, nil)
	if codeOf(t, raised) != "encode_failed" || raised.Error() == "" {
		t.Fatalf("raised: %v", raised)
	}
	var unwritable *json.UnsupportedTypeError
	if !errors.As(raised, &unwritable) {
		t.Fatalf("the cause: %v", raised)
	}
}
