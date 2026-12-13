// Package kernel is the only hand-written code in the generated Go SDK.
//
// It carries bytes across the C ABI (Call), runs the completion entry points with host handlers (Run, Retain): each
// request Rust sends is served on its own goroutine with its own context and completed with its result or failure
// report; and it turns Go context cancellation into a native token. It knows nothing about operations or payloads.
package kernel

import (
	"context"
	"errors"
	"runtime/cgo"
	"strings"
	"sync"
	"sync/atomic"

	"github.com/ish-harness/ish-harness/sdks/go/native"
)

func init() { native.CompletionDispatch = notify }

// Client is a handle on the process's library: closing it fails its later calls, the library stays loaded (the Rust
// runtime owns threads that outlive any client).
type Client struct {
	lib    *native.Lib
	closed atomic.Bool
}

// Open returns a client of the process's library, which native.Load finds, loads and checks on first use.
func Open(path string) (*Client, error) {
	lib, err := native.Load(path)
	if err != nil {
		return nil, err
	}
	return &Client{lib: lib}, nil
}

// Close closes this client; later calls fail.
func (c *Client) Close() error {
	c.closed.Store(true)
	return nil
}

// ABIVersion returns the encoded ABI version reported by the library.
func (c *Client) ABIVersion() uint32 { return c.lib.AbiVersion() }

var errClosed = errors.New("ISH client is closed")

// Call is the one bridge to Rust: operation name and JSON payload in, JSON envelope out.
func (c *Client) Call(op string, payload []byte) ([]byte, error) {
	if c.closed.Load() {
		return nil, errClosed
	}
	out, err := c.lib.Call(op, string(payload))
	return []byte(out), err
}

// Handler serves one request: its own context, its name and JSON arguments; the result text or a failure.
type Handler func(ctx context.Context, name, args string) (string, error)

// Handlers maps a request name to its handler; "*" serves every other request. A notice (id 0) reaches only the
// handler of its own name.
type Handlers map[string]Handler

// Entry is a completion entry point of the cgo layer, as a *native.Lib method expression.
type Entry func(l *native.Lib, payload string, user uintptr, token *native.Token, timeoutMs, handlers uint32) (string, error)

// Failures holds the host error of each failed request by request id (Rust names the one that failed a call in
// details.callback_id).
type Failures struct{ m sync.Map }

// Get returns the host error of request id, or nil.
func (f *Failures) Get(id uint64) error {
	err, _ := f.m.Load(id)
	e, _ := err.(error)
	return e
}

var retained sync.Map // live retained sessions: their requests fail calls made after the entry point returned

// Cause returns the host error of failed request id: of f (may be nil), else of a live retained session.
func Cause(f *Failures, id uint64) (err error) {
	if f != nil {
		err = f.Get(id)
	}
	retained.Range(func(s, _ any) bool {
		if err == nil {
			err = s.(*session).Get(id)
		}
		return err == nil
	})
	return err
}

type session struct {
	Failures
	ctx     context.Context // the notices' context; release cancels it
	caller  context.Context // every request's context derives from it (the call's own ctx)
	h       Handlers
	lib     *native.Lib
	retain  bool
	pending sync.Map // request id -> the cancel of its context
	release func()
	settle  func() // Run: cancels the token now when the call's ctx is done
}

func (c *Client) session(ctx context.Context, h Handlers, retain bool) (*session, uintptr) {
	s := &session{h: h, lib: c.lib, retain: retain, caller: ctx}
	ctx, stop := context.WithCancel(ctx)
	s.ctx = ctx
	handle := cgo.NewHandle(s)
	var once sync.Once
	// Release cancels the contexts of the requests still pending (Rust abandoned them when the call returned).
	s.release = func() {
		once.Do(func() {
			handle.Delete()
			stop()
			retained.Delete(s)
			s.pending.Range(func(_, cancel any) bool { cancel.(context.CancelFunc)(); return true })
		})
	}
	if retain {
		retained.Store(s, nil)
	}
	return s, uintptr(handle)
}

// Run calls a completion entry point. Cancelling ctx cancels the call's native token (an already cancelled ctx is
// seen before Rust starts); when the call returns, the contexts of its unfinished requests are cancelled.
func (c *Client) Run(ctx context.Context, entry Entry, payload []byte, h Handlers, bits uint32) (string, *Failures, error) {
	if c.closed.Load() {
		return "", nil, errClosed
	}
	if ctx == nil {
		ctx = context.Background()
	}
	tok := c.lib.CancellationTokenNew()
	if tok == nil {
		return "", nil, errors.New("could not allocate native cancellation token")
	}
	defer c.lib.CancellationTokenFree(tok) // Rust checks token handles: a late cancel is ignored
	settle := func() {
		if ctx.Err() != nil {
			c.lib.CancellationTokenCancel(tok)
		}
	}
	defer context.AfterFunc(ctx, settle)()
	settle()
	s, user := c.session(ctx, h, false)
	s.settle = settle
	defer s.release()
	raw, err := entry(c.lib, string(payload), user, tok, 0, bits)
	return raw, &s.Failures, err
}

// Retain calls an entry point whose handlers outlive the call (a storage connector, a fleet, a server): they stay
// registered until Rust's "*_closed" notice. Call release when Rust rejected the call: no notice comes then.
func (c *Client) Retain(entry Entry, payload []byte, h Handlers) (raw string, release func(), failures *Failures, err error) {
	if c.closed.Load() {
		return "", func() {}, nil, errClosed
	}
	s, user := c.session(context.Background(), h, true)
	if raw, err = entry(c.lib, string(payload), user, nil, 0, 0); err != nil {
		s.release()
	}
	return raw, s.release, &s.Failures, err
}

// notify receives every request and notice of a session. It returns at once: a request is served on its own goroutine.
func notify(user uintptr, id uint64, name, args string) {
	s := cgo.Handle(user).Value().(*session)
	if id == 0 { // a notice expects no completion
		if rid, ok := native.CancelNoticeID(args); ok && name == "__ish_cancel" {
			if cancel, ok := s.pending.Load(rid); ok {
				cancel.(context.CancelFunc)()
			}
		}
		h, closed := s.h[name], s.retain && strings.HasSuffix(name, "_closed")
		go func() {
			if h != nil {
				_, _ = native.Serve(h, s.ctx, name, args)
			}
			if closed {
				s.release()
			}
		}()
		return
	}
	h := s.h[name]
	if h == nil {
		h = s.h["*"]
	}
	ctx, cancel := context.WithCancel(context.WithValue(s.caller, native.ChunkKey{}, func(text string) { s.lib.CallbackChunk(id, text) }))
	s.pending.Store(id, cancel)
	go func() {
		out, err := native.Serve(h, ctx, name, args)
		s.pending.Delete(id)
		// A request Rust refused (a pending future in a blocking call: async_handler_in_sync_call) is finished on Rust's
		// side; its context is left alone, so only the caller's own cancellation reaches the handler still pending.
		if !errors.Is(err, native.ErrRejectAsync) {
			cancel()
		}
		// A cancel from inside a handler (or a handler failing with ctx.Err()) reaches Rust before its answer, so Rust
		// sees a cancelled run rather than a failed request.
		if s.settle != nil {
			s.settle()
		}
		if err != nil {
			s.m.Store(id, err)
		}
		s.lib.Settle(id, out, err)
	}()
}

// TokenID returns a native cancellation token id that ctx cancels, and its release (native.Lib.TokenID).
func (c *Client) TokenID(ctx context.Context) (uint64, func()) { return c.lib.TokenID(ctx) }
