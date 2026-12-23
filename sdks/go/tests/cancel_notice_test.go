package tests

import (
	"runtime"
	"runtime/cgo"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
)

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
	core.Dispatch(uintptr(handle), 7, "work", "{}")
	core.Dispatch(uintptr(handle), 0, "__ish_cancel", `{"id":7}`)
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
	core.Dispatch(uintptr(handle), 7, "slow", "{}")
	<-registered
	notified := make(chan struct{})
	go func() {
		core.Dispatch(uintptr(handle), 0, "__ish_cancel", `{"id":7}`)
		core.Dispatch(uintptr(handle), 8, "quick", "{}")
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
	session := core.NewSession(nil, map[string]core.Route{}, nil, true, []string{"closed"})
	session.SetOnClosed(func() { close(closing); <-release })
	handle := cgo.NewHandle(session)
	notified := make(chan struct{})
	go func() {
		core.Dispatch(uintptr(handle), 0, "closed", "{}")
		close(notified)
	}()
	select {
	case <-notified:
	case <-time.After(2 * time.Second):
		t.Fatal("the closed notice waited for a slow close function")
	}
	<-closing
}

// The Cancellation a handler receives reads its call's token too: once the call is cancelled, Wait returns at once and OnCancel runs at
// once, before (or without) the request's own cancel notice.
func TestAHandlersWaitAndOnCancelSeeACallThatIsAlreadyCancelled(t *testing.T) {
	load(t)
	call := core.NewCancellation()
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
	core.Dispatch(uintptr(handle), 7, "work", "{}")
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
