package main

import (
	"context"
	"encoding/json"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// mapModel is a host model whose handler takes Rust's model request and answers with its response as JSON maps; no
// handler is no host model (the run uses its Rust-side model).
func mapModel(fn func(context.Context, map[string]any) (map[string]any, error)) func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
	if fn == nil {
		return nil
	}
	return func(request types.HostModelRequest, _ *ish.ModelChunks) (types.ModelResponse, error) {
		out, err := fn(context.Background(), modelMap(request))
		if err != nil {
			return types.ModelResponse{}, err
		}
		return asResponse(out)
	}
}

// mapModelAsync is mapModel with an asynchronous handler: the run starts the work and the function awaits it (the SDK runs it as an async model handler).
func mapModelAsync(fn func(context.Context, map[string]any) func() (map[string]any, error)) func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
	if fn == nil {
		return nil
	}
	return func(request types.HostModelRequest, _ *ish.ModelChunks) (types.ModelResponse, error) {
		out, err := fn(context.Background(), modelMap(request))()
		if err != nil {
			return types.ModelResponse{}, err
		}
		return asResponse(out)
	}
}

func modelMap(v any) map[string]any {
	raw, _ := json.Marshal(v)
	var out map[string]any
	_ = decodeJSON(string(raw), &out)
	return out
}

func asResponse(m map[string]any) (types.ModelResponse, error) {
	var out types.ModelResponse
	raw, err := json.Marshal(m)
	if err != nil {
		return out, err
	}
	return out, json.Unmarshal(raw, &out)
}
