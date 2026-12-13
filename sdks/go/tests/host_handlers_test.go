package tests

import (
	"context"
	"errors"
	"slices"
	"sync"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// hostHandlers is the table of handlers; Rust checks every name.
func hostHandlers(t *testing.T, handlers map[string]ish.HostHandler) ish.HostHandlers {
	t.Helper()
	table, err := ish.NewHostHandlers(handlers)
	if err != nil {
		t.Fatal(err)
	}
	return table
}

func echoHandler(context.Context, map[string]any) (any, error) { return "ok", nil }

// Rust keeps the table's names (host.handlers.add): it refuses an empty name, keeps the order and the place of a name
// registered again, and a copy of a table is independent of it.
func TestHostHandlersNamesAreRusts(t *testing.T) {
	var table ish.HostHandlers
	for _, name := range []string{"b", "a", "b"} {
		if err := table.Add(name, ish.HostFunc(echoHandler)); err != nil {
			t.Fatal(err)
		}
	}
	if got := table.Names(); !slices.Equal(got, []string{"b", "a"}) {
		t.Fatalf("names: %v", got)
	}
	if err := table.Add("", ish.HostFunc(echoHandler)); !errors.Is(err, ish.ErrInvalidArgument) {
		t.Fatalf("an empty name must be refused by Rust: %v", err)
	}
	if err := table.Add("c", nil); err == nil {
		t.Fatal("a nil handler must be refused")
	}
	if _, err := ish.NewHostHandlers(map[string]ish.HostHandler{"": ish.HostFunc(echoHandler)}); !errors.Is(err, ish.ErrInvalidArgument) {
		t.Fatalf("an empty name must be refused by Rust: %v", err)
	}
	copied := table
	if err := copied.Add("c", ish.HostFunc(echoHandler)); err != nil {
		t.Fatal(err)
	}
	if len(table.Names()) != 2 || len(copied.Names()) != 3 {
		t.Fatalf("a copy must be independent: %v %v", table.Names(), copied.Names())
	}
}

// a2aMessage is a message to the "worker" endpoint of a new router.
func a2aMessage(t *testing.T, c *ish.Client) ish.A2aMessageSendRequest {
	t.Helper()
	router, _, err := handleOf(c)(c.A2aCreate(ish.A2aCreateRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = router.Close() })
	if _, err := c.A2aEndpointRegister(ish.A2aEndpointRegisterRequest{Handle: router.ID, Name: "worker"}); err != nil {
		t.Fatal(err)
	}
	created, err := c.A2aMessageCreate(ish.A2aMessageCreateRequest{Handle: router.ID, Sender: ptr("c"), Recipient: ptr("worker"), Action: ptr("a")})
	if err != nil {
		t.Fatal(err)
	}
	return ish.A2aMessageSendRequest{Handle: router.ID, Message: ptRecode[map[string]any](t, created.Message)}
}

// A blocking call refuses an asynchronous handler that is still pending (async_handler_in_sync_call); the
// asynchronous form awaits it.
func TestHostHandlersBlockingCallRefusesPendingAsyncHandler(t *testing.T) {
	c := open(t)
	handlers := hostHandlers(t, map[string]ish.HostHandler{"worker": ish.AsyncHostFunc(func(context.Context, map[string]any) *ish.Future[any] {
		return pending[any](1)
	})})
	if _, err := c.A2aMessageSend(context.Background(), a2aMessage(t, c), handlers); !errors.Is(err, ish.ErrAsyncHandlerInSyncCall) {
		t.Fatalf("blocking: %v", err)
	}
	if sent, err := c.A2aMessageSendAsync(context.Background(), a2aMessage(t, c), handlers).Wait(); err != nil || sent.Status != ish.A2aMessageSendResponseStatusDispatched {
		t.Fatalf("async: %+v %v", sent, err)
	}
}

// Handlers run during the call that dispatches to them, with that call's requests: one table serves calls running at
// the same time on several goroutines.
func TestHostHandlersServeConcurrentCalls(t *testing.T) {
	c := open(t)
	var mu sync.Mutex
	runs := 0
	handlers := hostHandlers(t, map[string]ish.HostHandler{"worker": ish.HostFunc(func(context.Context, map[string]any) (any, error) {
		mu.Lock()
		defer mu.Unlock()
		runs++
		return 1, nil
	})})
	var wg sync.WaitGroup
	errs := make(chan error, 8)
	for range 8 {
		request := a2aMessage(t, c)
		wg.Add(1)
		go func() {
			defer wg.Done()
			sent, err := c.A2aMessageSend(context.Background(), request, handlers)
			if err == nil && sent.Status != ish.A2aMessageSendResponseStatusDispatched {
				err = errors.New(string(sent.Status))
			}
			errs <- err
		}()
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		if err != nil {
			t.Fatal(err)
		}
	}
	if runs != 8 {
		t.Fatalf("each call runs its handler once: %d", runs)
	}
}
