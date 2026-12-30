package tests

import (
	"bytes"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"runtime"
	"runtime/cgo"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// neverIssued is an id no request of Rust has: a request that is over is not started.
const neverIssued = uint64(1) << 62

// A __ish_cancel notice delivered right after the request it names (before the worker goroutine has run) reaches the handler: the request
// is registered on the dispatching thread, not by the worker.
func TestACancelNoticeDeliveredRightAfterTheRequestReachesTheHandler(t *testing.T) {
	load(t) // the handler's Cancellation reads Rust's token state
	cancelled := make(chan bool, 1)
	route := func(_ string, _ []byte, _ uint64, cancellation *core.Cancellation) core.Work {
		seen := make(chan struct{})
		cancellation.OnCancel(func() { cancelled <- true; close(seen) })
		// The handler runs until its request is cancelled (a handler that returned is not cancelled: its callbacks are dropped).
		select {
		case <-seen:
		case <-time.After(5 * time.Second):
		}
		// Rust is not answered here (no library is loaded for the request): end the goroutine without a reply.
		runtime.Goexit()
		return core.Work{}
	}
	session := core.NewSession(nil, map[string]core.Route{"work": route}, nil, true, nil)
	handle := cgo.NewHandle(session)
	defer handle.Delete()
	core.Dispatch(uintptr(handle), neverIssued, "work", "{}")
	core.Dispatch(uintptr(handle), 0, "__ish_cancel", fmt.Sprintf(`{"id":%d}`, neverIssued))
	select {
	case <-cancelled:
	case <-time.After(5 * time.Second):
		t.Fatal("the handler's Cancellation was not cancelled by a __ish_cancel notice delivered right after its request")
	}
}

// Rust's notifying thread is never held by a user callback: a slow OnCancel callback does not delay the next request reaching its handler.
func TestASlowOnCancelCallbackDoesNotDelayAnotherRequest(t *testing.T) {
	load(t)
	registered, release, other := make(chan struct{}), make(chan struct{}), make(chan struct{})
	defer close(release)
	slow := func(_ string, _ []byte, _ uint64, cancellation *core.Cancellation) core.Work {
		cancellation.OnCancel(func() { <-release })
		close(registered)
		<-release
		runtime.Goexit()
		return core.Work{}
	}
	quick := func(string, []byte, uint64, *core.Cancellation) core.Work {
		close(other)
		runtime.Goexit()
		return core.Work{}
	}
	session := core.NewSession(nil, map[string]core.Route{"slow": slow, "quick": quick}, nil, true, nil)
	handle := cgo.NewHandle(session)
	defer handle.Delete()
	core.Dispatch(uintptr(handle), neverIssued, "slow", "{}")
	<-registered
	notified := make(chan struct{})
	go func() {
		core.Dispatch(uintptr(handle), 0, "__ish_cancel", fmt.Sprintf(`{"id":%d}`, neverIssued))
		core.Dispatch(uintptr(handle), neverIssued+1, "quick", "{}")
		close(notified)
	}()
	select {
	case <-other:
	case <-time.After(2 * time.Second):
		t.Fatal("the next request waited for a slow OnCancel callback on Rust's notifying thread")
	}
	<-notified
}

// A slow close function does not hold Rust's notifying thread either.
func TestASlowCloseFunctionDoesNotHoldTheNotifyingThread(t *testing.T) {
	load(t)
	release, closing := make(chan struct{}), make(chan struct{})
	defer close(release)
	route := core.StorageCloseRoute(func() error { close(closing); <-release; return nil })
	session := core.NewSession(nil, map[string]core.Route{"__ish_storage_close": route}, nil, true, []string{"closed"})
	handle := cgo.NewHandle(session)
	notified := make(chan struct{})
	go func() {
		core.Dispatch(uintptr(handle), 1<<62, "__ish_storage_close", "{}")
		close(notified)
	}()
	select {
	case <-notified:
	case <-time.After(2 * time.Second):
		t.Fatal("the close request waited for a slow close function")
	}
	<-closing
}

// The Cancellation a handler receives reads its call's token too: once the call is cancelled, Wait returns at once and OnCancel runs at
// once, before (or without) the request's own cancel notice.
func TestAHandlersWaitAndOnCancelSeeACallThatIsAlreadyCancelled(t *testing.T) {
	load(t)
	call := must(core.NewCancellation())
	call.Cancel()
	type seen struct {
		woke    bool
		elapsed time.Duration
		ran     bool
	}
	result := make(chan seen, 1)
	route := func(_ string, _ []byte, _ uint64, cancellation *core.Cancellation) core.Work {
		timeout := 10.0
		began := time.Now()
		woke, _ := cancellation.Wait(&timeout)
		elapsed := time.Since(began)
		ran := false
		cancellation.OnCancel(func() { ran = true })
		result <- seen{woke, elapsed, ran}
		// Rust is not answered here (no library call serves the request): end the goroutine without a reply.
		runtime.Goexit()
		return core.Work{}
	}
	session := core.NewSession(call, map[string]core.Route{"work": route}, nil, true, nil)
	handle := cgo.NewHandle(session)
	defer handle.Delete()
	core.Dispatch(uintptr(handle), neverIssued, "work", "{}")
	select {
	case got := <-result:
		if !got.woke || got.elapsed >= 5*time.Second {
			t.Fatalf("Wait slept although the call was cancelled (woke %v after %v)", got.woke, got.elapsed)
		}
		if !got.ran {
			t.Fatal("OnCancel did not run although the call was cancelled")
		}
	case <-time.After(20 * time.Second):
		t.Fatal("the handler never finished")
	}
}

// Rust can give a request up before its goroutine runs: its function is not started.
func TestARequestThatIsOverBeforeItsGoroutineRunsStartsNoHandler(t *testing.T) {
	load(t)
	var calls atomic.Int64
	if _, err := (&ish.Agent{Tools: []ish.Tool{echoTool(func(map[string]any) (any, error) { return "x", nil })}, ModelHandler: hostModel(&calls)}).Run("x"); err != nil {
		t.Fatal(err)
	}
	if native.Loaded().CallbackOnLoop(1, 0) != 2 {
		t.Fatal("request 1 is not over: the test proves nothing")
	}
	var started atomic.Bool
	served := make(chan struct{})
	route := func(string, []byte, uint64, *core.Cancellation) core.Work {
		started.Store(true)
		return core.Done(nil, nil)
	}
	last := func(string, []byte, uint64, *core.Cancellation) core.Work {
		close(served)
		return core.Done(nil, nil)
	}
	session := core.NewSession(nil, map[string]core.Route{"work": route, "last": last}, nil, true, nil)
	handle := cgo.NewHandle(session)
	defer handle.Delete()
	for range 50 {
		core.Dispatch(uintptr(handle), 1, "work", "{}")
	}
	core.Dispatch(uintptr(handle), neverIssued, "last", "{}")
	<-served
	time.Sleep(50 * time.Millisecond)
	if started.Load() {
		t.Fatal("the function of a request that is over was started")
	}
}

func TestACallbackThatPanicsOnACancelNoticeIsOneWarningAndTheOthersRun(t *testing.T) {
	const childOf = "ISH_TEST_CANCEL_CALLBACK_CHILD"
	if os.Getenv(childOf) == "" {
		child := exec.Command(os.Args[0], "-test.run=^TestACallbackThatPanicsOnACancelNoticeIsOneWarningAndTheOthersRun$")
		child.Env = append(os.Environ(), childOf+"=1")
		var written bytes.Buffer
		child.Stderr = &written
		if output, err := child.Output(); err != nil {
			t.Fatalf("%v\n%s%s", err, output, &written)
		}
		if strings.Count(written.String(), "ish: warning: an error nobody was waiting for") != 1 || !strings.Contains(written.String(), "first callback") {
			t.Fatalf("the warnings:\n%s", &written)
		}
		return
	}
	load(t)
	registered, second := make(chan struct{}), make(chan struct{})
	route := func(_ string, _ []byte, _ uint64, cancellation *core.Cancellation) core.Work {
		cancellation.OnCancel(func() { panic("first callback") })
		cancellation.OnCancel(func() { close(second) })
		close(registered)
		<-second
		runtime.Goexit()
		return core.Work{}
	}
	session := core.NewSession(nil, map[string]core.Route{"work": route}, nil, true, nil)
	handle := cgo.NewHandle(session)
	defer handle.Delete()
	core.Dispatch(uintptr(handle), neverIssued, "work", "{}")
	<-registered
	core.Dispatch(uintptr(handle), 0, "__ish_cancel", fmt.Sprintf(`{"id":%d}`, neverIssued))
	select {
	case <-second:
	case <-time.After(5 * time.Second):
		t.Fatal("the second callback did not run")
	}
}

func TestWithoutALibraryDebugTextIsThePlaceholderAndTheNextCallRaisesTheLoadError(t *testing.T) {
	const childOf, token = "ISH_TEST_UNLOADED_CHILD", "tok-never-printed"
	if os.Getenv(childOf) != "" {
		spec := types.McpServerSpec{Name: "s", Env: []types.NameValue{{Name: "n", Value: token}}}
		if text := fmt.Sprintf("%+v", spec); strings.Contains(text, token) || !strings.Contains(text, "<redacted>") {
			t.Fatalf("debug text: %s", text)
		}
		_, err := ish.NewCancellation()
		if code := codeOf(t, err); code != "library_not_found" {
			t.Fatalf("the next call: %v", err)
		}
		var unloaded *isherrors.NativeLibraryError // its details are read with no library to ask
		if !errors.As(err, &unloaded) || unloaded.Details == nil || *unloaded.Details.Path != "/nonexistent/ish" {
			t.Fatalf("details: %#v", unloaded)
		}
		return
	}
	child := exec.Command(os.Args[0], "-test.run=^TestWithoutALibraryDebugTextIsThePlaceholderAndTheNextCallRaisesTheLoadError$")
	child.Env = append(os.Environ(), childOf+"=1", "ISH_NATIVE_LIBRARY=/nonexistent/ish")
	var written bytes.Buffer
	child.Stderr = &written
	if output, err := child.Output(); err != nil || written.Len() != 0 {
		t.Fatalf("%v\n%s%s", err, output, &written)
	}
}
