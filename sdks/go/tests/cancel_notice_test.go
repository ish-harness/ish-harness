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
	cancelled := make(chan bool, 1)
	route := func(_ string, _ []byte, _ uint64, cancellation *core.Cancellation) core.Work {
		cancellation.OnCancel(func() { cancelled <- true })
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
