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
	handler := ish.BlockingModelHandler(func(ctx context.Context, request ish.HostModelRequest, _ *ish.ModelChunks) (ish.ModelResponse, error) {
		out, err := fn(ctx, modelMap(request))
		if err != nil {
			return ish.ModelResponse{}, err
		}
		return asResponse(out)
	})
	return &handler
}

// mapModelAsync is mapModel with an asynchronous handler.
func mapModelAsync(fn func(context.Context, map[string]any) *ish.Future[map[string]any]) *ish.ModelHandler {
	if fn == nil {
		return nil
	}
	handler := ish.AsynchronousModelHandler(func(ctx context.Context, request ish.HostModelRequest, _ *ish.ModelChunks) *ish.Future[ish.ModelResponse] {
		pending := fn(ctx, modelMap(request))
		done := ish.NewFuture[ish.ModelResponse]()
		go func() {
			out, err := pending.Wait()
			if err != nil {
				done.Complete(ish.ModelResponse{}, err)
				return
			}
			done.Complete(asResponse(out))
		}()
		return done
	})
	return &handler
}

func modelMap(v any) map[string]any {
	raw, _ := json.Marshal(v)
	var out map[string]any
	_ = json.Unmarshal(raw, &out)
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
