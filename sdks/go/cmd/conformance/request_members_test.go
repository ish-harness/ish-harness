package main

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/inner"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

type description struct {
	Types   map[string]describedType `json:"types"`
	Methods []struct {
		Op      string `json:"op"`
		Request string `json:"request"`
	} `json:"operation_methods"`
	// empties sends the empty value of each member for which it is one.
	empties bool
}

type describedType struct {
	Kind     string            `json:"kind"`
	Fields   []describedMember `json:"fields"`
	Values   []struct{ Value any }
	Variants []string `json:"variants"`
}

type describedMember struct {
	Key      string       `json:"key"`
	Type     describedRef `json:"type"`
	Render   string       `json:"render"`
	Required bool         `json:"required"`
	Const    any          `json:"const"`
	Empty    bool         `json:"empty_is_a_value"`
}

type describedRef struct {
	K    string        `json:"k"`
	Name string        `json:"name"`
	Of   *describedRef `json:"of"`
}

// sample is a value of the type with every member a caller writes set; false for a member no JSON holds (a callback, a class).
func (d *description) sample(ref describedRef, depth int) (any, bool) {
	switch ref.K {
	case "string":
		return "x", true
	case "integer":
		return 1, true
	case "number":
		return 1.5, true
	case "boolean":
		return true, true
	case "bytes":
		return "YWI=", true
	case "json", "json_object":
		return map[string]any{"k": 1}, true
	case "list":
		item, ok := d.sample(*ref.Of, depth)
		return []any{item}, ok
	case "map":
		item, ok := d.sample(*ref.Of, depth)
		return map[string]any{"k": item}, ok
	case "type":
		described := d.Types[ref.Name]
		switch described.Kind {
		case "enum":
			return described.Values[0].Value, true
		case "union":
			return d.object(d.Types[described.Variants[0]], depth+1), true
		}
		return d.object(described, depth+1), true
	}
	return nil, false
}

// empties are the values `empty_is_a_value` speaks of: a request must write them like any other.
var empties = map[string]any{"string": "", "integer": 0, "number": 0, "boolean": false, "list": []any{}, "map": map[string]any{}, "json_object": map[string]any{}}

// object fills every member; below three levels only the required ones, so that a type holding itself ends.
func (d *description) object(described describedType, depth int) map[string]any {
	out := map[string]any{}
	for _, member := range described.Fields {
		if member.Key == "" || member.Render == "filled" || (depth > 2 && !member.Required) || depth > 5 {
			continue
		}
		if member.Const != nil {
			out[member.Key] = member.Const
		} else if empty, ok := empties[member.Type.K]; ok && d.empties && member.Empty {
			out[member.Key] = empty
		} else if value, ok := d.sample(member.Type, depth); ok {
			out[member.Key] = value
		}
	}
	return out
}

// fill sets every member of `given` that the type holds. A member the type does not have stays unset and shows as lost.
func fill(t *testing.T, value reflect.Value, given any) {
	members, _ := given.(map[string]any)
	switch value.Kind() {
	case reflect.Pointer:
		value.Set(reflect.New(value.Type().Elem()))
		fill(t, value.Elem(), given)
	case reflect.Struct:
		for index := range value.NumField() {
			field := value.Type().Field(index)
			name, _, _ := strings.Cut(field.Tag.Get("json"), ",")
			if member, ok := members[name]; ok && field.IsExported() {
				fill(t, value.Field(index), member)
			}
		}
	case reflect.Slice:
		if list, ok := given.([]any); ok {
			value.Set(reflect.MakeSlice(value.Type(), len(list), len(list)))
			for index, member := range list {
				fill(t, value.Index(index), member)
			}
		} else if value.Type().Elem().Kind() == reflect.Uint8 {
			value.SetBytes([]byte("ab"))
		}
	case reflect.Map:
		value.Set(reflect.MakeMap(value.Type()))
		for key, member := range members {
			held := reflect.New(value.Type().Elem()).Elem()
			fill(t, held, member)
			value.SetMapIndex(reflect.ValueOf(key).Convert(value.Type().Key()), held)
		}
	case reflect.Interface:
		if value.NumMethod() == 0 {
			value.Set(reflect.ValueOf(given))
			return
		}
		// a union: the variant the sample holds, which is the first the description names
		variant, ok := map[reflect.Type]any{reflect.TypeFor[types.ContentPart](): types.TextPart{}, reflect.TypeFor[types.Condition](): types.ConditionAll{}}[value.Type()]
		if !ok {
			t.Errorf("%s: no variant to fill", value.Type())
			return
		}
		held := reflect.New(reflect.TypeOf(variant)).Elem()
		fill(t, held, given)
		value.Set(held)
	default:
		if held := reflect.ValueOf(given); held.IsValid() && held.CanConvert(value.Type()) {
			value.Set(held.Convert(value.Type()))
		}
	}
}

// lost names the members of `given` that `sent` does not have, and the plain values it changed.
func lost(given, sent any, at string) []string {
	var out []string
	switch value := given.(type) {
	case map[string]any:
		object, ok := sent.(map[string]any)
		if !ok {
			return []string{at}
		}
		for key, member := range value {
			if held, has := object[key]; has {
				out = append(out, lost(member, held, at+"."+key)...)
			} else {
				out = append(out, at+"."+key)
			}
		}
	case []any:
		list, ok := sent.([]any)
		if !ok || len(list) != len(value) {
			return []string{at}
		}
		for index, member := range value {
			out = append(out, lost(member, list[index], at)...)
		}
	default:
		want, _ := json.Marshal(given)
		got, _ := json.Marshal(sent)
		if string(want) != string(got) {
			out = append(out, at+" = "+string(got))
		}
	}
	return out
}

// Every member of every operation's request type, filled, is what the SDK's codec writes: no conformance step would see one lost.
func TestEveryRequestTypeKeepsEveryMember(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "generator", "describe", "api.json"))
	if err != nil {
		t.Fatal(err)
	}
	var d description
	if err := json.Unmarshal(raw, &d); err != nil {
		t.Fatal(err)
	}
	defer func() { captured = nil }()
	for _, method := range d.Methods {
		call := typedCalls[method.Op]
		if method.Request == "" || call == nil {
			if method.Request != "" {
				t.Errorf("%s: no typed call", method.Op)
			}
			continue
		}
		for _, empty := range []bool{false, true} {
			d.empties = empty
			given := d.object(d.Types[method.Request], 0)
			var request any
			captured = func(target any) { request = target }
			if _, err := call(nil, false); !errors.Is(err, errCaptured) {
				t.Errorf("%s: %v", method.Op, err)
				continue
			}
			fill(t, reflect.ValueOf(request).Elem(), given)
			sent, err := json.Marshal(request)
			if err != nil {
				t.Errorf("%s: %v", method.Op, err)
				continue
			}
			payload, err := json.Marshal(given)
			if err != nil {
				t.Fatal(err)
			}
			var written, wanted any
			if err := errors.Join(json.Unmarshal(sent, &written), json.Unmarshal(payload, &wanted)); err != nil {
				t.Fatal(err)
			}
			if names := lost(wanted, written, method.Request); len(names) > 0 {
				t.Errorf("%s loses %v", method.Op, names)
			}
		}
	}
}

// A type only the SDK writes has no reader of its own: one that asked Rust for a plan it has none of would call itself.
func TestReadingATypeOnlyTheSDKWritesEnds(t *testing.T) {
	for _, target := range []any{new(inner.SubagentTaskSchemaRequest), new(inner.ToolDescriptor), new(inner.HostSubagentDescriptor)} {
		if err := json.Unmarshal([]byte("{}"), target); err != nil {
			t.Errorf("%T: %v", target, err)
		}
	}
}
