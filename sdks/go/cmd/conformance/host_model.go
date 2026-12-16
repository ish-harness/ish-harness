package main

import (
	"context"
	"encoding/json"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// mapModel is a host model whose handler takes Rust's model request and answers with its response as JSON maps; no
// handler is no host model (the run uses its Rust-side model).
func mapModel(fn func(context.Context, map[string]any) (map[string]any, error)) *ish.ModelHandler {
	if fn == nil {
		return nil
	}
	handler := ish.ModelHandler{}.Blocking(func(request ish.HostModelRequest, _ *ish.ModelChunks, cancellation *ish.Cancellation) (ish.ModelResponse, error) {
		ctx := contextOf(cancellation)
		out, err := fn(ctx, modelMap(request))
		if err != nil {
			return ish.ModelResponse{}, err
		}
		return asResponse(out)
	})
	return &handler
}

// mapModelAsync is mapModel with an asynchronous handler: the run starts the work and returns the function that awaits it.
func mapModelAsync(fn func(context.Context, map[string]any) func() (map[string]any, error)) *ish.ModelHandler {
	if fn == nil {
		return nil
	}
	handler := ish.ModelHandler{}.Asynchronous(func(request ish.HostModelRequest, _ *ish.ModelChunks, cancellation *ish.Cancellation) func() (ish.ModelResponse, error) {
		pending := fn(contextOf(cancellation), modelMap(request))
		return func() (ish.ModelResponse, error) {
			out, err := pending()
			if err != nil {
				return ish.ModelResponse{}, err
			}
			return asResponse(out)
		}
	})
	return &handler
}

func modelMap(v any) map[string]any {
	raw, _ := json.Marshal(v)
	var out map[string]any
	_ = decodeJSON(string(raw), &out)
	return out
}

func asResponse(m map[string]any) (ish.ModelResponse, error) {
	var out ish.ModelResponse
	raw, err := json.Marshal(m)
	if err != nil {
		return out, err
	}
	return out, json.Unmarshal(raw, &out)
}
