package tests

import (
	"context"
	"encoding/json"
	"fmt"
	"slices"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// mapModel is a host model whose handler takes Rust's model request and answers with its response as JSON maps.
func mapModel(fn func(context.Context, map[string]any) (map[string]any, error)) *ish.HostModelProvider {
	return ish.NewHostModelProvider(ish.HostModelFunc(func(ctx context.Context, request ish.HostModelRequest) (ish.ModelResponse, error) {
		out, err := fn(ctx, modelMap(request))
		if err != nil {
			return ish.ModelResponse{}, err
		}
		return asResponse(out)
	}), nil)
}

// mapModelAsync is mapModel with an asynchronous handler.
func mapModelAsync(fn func(context.Context, map[string]any) *ish.Future[map[string]any]) *ish.HostModelProvider {
	return ish.NewHostModelProvider(ish.AsyncHostModelFunc(func(ctx context.Context, request ish.HostModelRequest) *ish.Future[any] {
		pending := fn(ctx, modelMap(request))
		return ish.Go(func() (any, error) {
			out, err := pending.Wait()
			if err != nil {
				return nil, err
			}
			return asResponse(out)
		})
	}), nil)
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

// streamingModel answers "hello" and sends it as two chunks when Rust asks for a stream.
type streamingModel struct{ streamed atomic.Bool }

func (m *streamingModel) Generate(_ context.Context, _ []ish.ChatMessage, _ []map[string]any, chunks *ish.ModelChunks) (ish.ModelResponse, error) {
	if chunks != nil {
		m.streamed.Store(true)
		chunks.Send("he")
		chunks.Send("llo")
	}
	content := "hello"
	return ish.ModelResponse{Content: &content}, nil
}

func (m *streamingModel) GenerateAsync(ctx context.Context, messages []ish.ChatMessage, tools []map[string]any, chunks *ish.ModelChunks) *ish.Future[ish.ModelResponse] {
	return ish.Go(func() (ish.ModelResponse, error) { return m.Generate(ctx, messages, tools, chunks) })
}

// A message-based model (HostModelProviderOf, HostModelProviderOfAsync) streams its chunks as the run's token events.
func TestHostModelProviderOfStreamsChunks(t *testing.T) {
	c, ctx := open(t), context.Background()
	check := func(name string, model *streamingModel, events []ish.StreamEvent, res *ish.AgentRunResponse, err error) {
		var tokens []string
		for _, event := range events {
			if event.EventType == "token" {
				tokens = append(tokens, fmt.Sprint(event.Data))
			}
		}
		if err != nil || res.Content != "hello" || !model.streamed.Load() || !strings.Contains(strings.Join(tokens, ""), "llo") {
			t.Fatalf("%s: %+v %v tokens=%v", name, res, err, tokens)
		}
	}
	blocking := &streamingModel{}
	s := c.Stream(ctx, ish.AgentRequest{UserPrompt: ptr("hi"), ModelProvider: ish.HostModelProviderOf(blocking, nil)})
	events := slices.Collect(s.All())
	res, err := s.Result()
	check("blocking", blocking, events, res, err)
	async := &streamingModel{}
	as := c.StreamAsync(ctx, ish.AgentRequest{UserPrompt: ptr("hi"), ModelProvider: ish.HostModelProviderOfAsync(async, nil)})
	events = nil
	for event := range as.Items() {
		events = append(events, event)
	}
	res, err = as.Result().Wait()
	check("async", async, events, res, err)
}
