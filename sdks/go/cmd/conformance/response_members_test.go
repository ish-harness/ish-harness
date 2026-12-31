package main

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

type memberSample struct {
	Op    string          `json:"op"`
	Type  string          `json:"type"`
	Value json.RawMessage `json:"value"`
}

func memberSamples(t *testing.T, side string) []memberSample {
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "conformance", "member_samples", side+".json"))
	if err != nil {
		t.Fatal(err)
	}
	var samples []memberSample
	if err := json.Unmarshal(raw, &samples); err != nil {
		t.Fatal(err)
	}
	return samples
}

// readMembers names the members of `want` that a caller cannot read from `got` by an exported field.
func readMembers(got reflect.Value, want any, at string) []string {
	for got.Kind() == reflect.Pointer || got.Kind() == reflect.Interface {
		if got.IsNil() {
			return []string{at + " is not set"}
		}
		got = got.Elem()
	}
	var out []string
	switch value := want.(type) {
	case map[string]any:
		if got.Kind() == reflect.Struct {
			fields := map[string]reflect.Value{}
			for _, field := range reflect.VisibleFields(got.Type()) {
				if name, _, _ := strings.Cut(field.Tag.Get("json"), ","); field.IsExported() && name != "" && name != "-" {
					fields[name] = got.FieldByIndex(field.Index)
				}
			}
			for key, member := range value {
				if field, ok := fields[key]; ok {
					out = append(out, readMembers(field, member, at+"."+key)...)
				} else if !hidden[at+"."+key] {
					out = append(out, at+"."+key+" has no field")
				}
			}
			return out
		}
		if got.Kind() == reflect.Map && got.Len() == len(value) {
			for _, key := range got.MapKeys() {
				out = append(out, readMembers(got.MapIndex(key), value[key.String()], at+"."+key.String())...)
			}
			return out
		}
	case []any:
		if got.Kind() == reflect.Slice && got.Len() == len(value) && got.Type().Elem().Kind() != reflect.Uint8 {
			for index, member := range value {
				out = append(out, readMembers(got.Index(index), member, at)...)
			}
			return out
		}
	}
	// a leaf: what the field holds, written as JSON
	held, err := json.Marshal(got.Interface())
	wanted, wantErr := json.Marshal(want)
	if got.Kind() == reflect.Slice && got.Type().Elem().Kind() == reflect.Uint8 {
		if text, ok := want.(string); ok {
			data, decodeErr := base64.StdEncoding.DecodeString(text)
			if decodeErr == nil && string(got.Bytes()) == string(data) {
				return nil
			}
		}
	}
	var a, b any
	if err != nil || wantErr != nil || json.Unmarshal(held, &a) != nil || json.Unmarshal(wanted, &b) != nil || !reflect.DeepEqual(a, b) {
		return []string{fmt.Sprintf("%s reads %s for %s", at, held, wanted)}
	}
	return nil
}

// hidden are the members the SDK's class holds, which no caller reads (api.json `shown` false), by their place in a sample.
var hidden = map[string]bool{}

func hideMembers(d *sentDescription, kind, at string, value any, depth int) {
	switch value := value.(type) {
	case []any:
		for _, member := range value {
			hideMembers(d, kind, at, member, depth)
		}
	case map[string]any:
		for key, member := range value {
			for _, field := range d.fields(kind) {
				if field.Key == key {
					if field.Shown != nil && !*field.Shown {
						hidden[at+"."+key] = true
					}
					of := field.Type.Name
					if of == "" {
						of = field.Type.Of.Name
					}
					hideMembers(d, of, at+"."+key, member, depth+1)
				}
			}
		}
	}
}

// Every declared member of every operation's response type, filled, is read back by an exported field.
func TestEveryResponseTypeShowsEveryMember(t *testing.T) {
	t.Setenv("ISH_CONFORMANCE_FILLED_MEMBERS", filepath.Join("..", "..", "..", "conformance", "filled_members.json"))
	requests := map[string]json.RawMessage{}
	for _, sample := range memberSamples(t, "requests") {
		requests[sample.Op] = sample.Value
	}
	defer func() { nativeSend, read = core.Call[core.Raw], nil }()
	// the operations served only through a handler-taking entry point have no typed call
	entry := map[string]func(core.Raw) any{
		"a2a.message.send":       func(a core.Raw) any { return answered[types.A2aMessageSendResponse]("a2a.message.send", a) },
		"mcp.server.handle":      func(a core.Raw) any { return answered[types.McpServerHandleResponse]("mcp.server.handle", a) },
		"mcp.server.serve_stdio": func(a core.Raw) any { return answered[types.McpServerServeStdioResponse]("mcp.server.serve_stdio", a) },
		"agent.run":              func(a core.Raw) any { return answered[types.AgentRunResponse]("agent.run", a) },
	}
	samples := memberSamples(t, "responses")
	if len(samples) < 400 {
		t.Fatalf("only %d samples", len(samples))
	}
	for _, sample := range samples {
		var want any
		if err := json.Unmarshal(sample.Value, &want); err != nil {
			t.Fatal(err)
		}
		var got any
		read = func(typed any) { got = typed }
		nativeSend = func(string, any) (core.Raw, error) { return core.Raw(sample.Value), nil }
		func() {
			defer func() {
				if failed := recover(); failed != nil {
					t.Errorf("%s: %v", sample.Op, failed)
				}
			}()
			if answer := entry[sample.Op]; answer != nil {
				answer(core.Raw(sample.Value))
			} else if call := typedCalls[sample.Op]; call == nil {
				t.Errorf("%s: no typed call", sample.Op)
			} else if _, err := call(requests[sample.Op], false); err != nil {
				t.Errorf("%s: %v", sample.Op, err)
			}
		}()
		if got == nil {
			t.Errorf("%s: no typed response was read", sample.Op)
			continue
		}
		hideMembers(apiDescription(), sample.Type, sample.Type, want, 0)
		if problems := readMembers(reflect.ValueOf(got), want, sample.Type); len(problems) > 0 {
			t.Errorf("%s: %v", sample.Op, problems)
		}
	}
}
