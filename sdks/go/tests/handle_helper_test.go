package tests

import (
	"reflect"

	ish "github.com/ish-harness/ish-harness/sdks/go/ish"
)

// rawHandle is a Rust handle a test created through a typed creator operation: its id and the client that releases it.
type rawHandle struct {
	c  *ish.Client
	ID string
}

func (h *rawHandle) Close() error {
	_, err := h.c.HandleClose(ish.HandleCloseRequest{Handle: h.ID})
	return err
}

// handleOf wraps the handle of a creator operation's response: handleOf(c)(c.XCreate(req)) -> (handle, response, err).
func handleOf(c *ish.Client) func(out any, err error) (*rawHandle, any, error) {
	return func(out any, err error) (*rawHandle, any, error) {
		if err != nil {
			return nil, out, err
		}
		f := reflect.ValueOf(out).Elem().FieldByName("Handle")
		if f.Kind() == reflect.Pointer {
			f = f.Elem()
		}
		return &rawHandle{c: c, ID: f.String()}, out, nil
	}
}
