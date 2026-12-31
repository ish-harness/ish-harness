package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strconv"
	"sync"
)

// An `agent.run` step goes the way Python's runner sends it. Python's Agent takes the options it has, whatever their values, and
// every other payload is written to Rust itself; a typed SDK takes an option only when its value has the member's type. On the
// wire the two are one, so a payload that is not surely held by the typed request is written as it is.

// described is the part of api.json that says which values a run's typed request holds.
type describedTypes map[string]struct {
	Kind      string `json:"kind"`
	Shorthand string `json:"string_shorthand"`
	Fields    []struct {
		Key      string         `json:"key"`
		Required bool           `json:"required"`
		Type     map[string]any `json:"type"`
	} `json:"fields"`
	Values []struct {
		Value string `json:"value"`
	} `json:"values"`
	Variants []string                       `json:"variants"`
	Guards   map[string]map[string][]string `json:"guards"`
}

var runTypes = sync.OnceValue(func() describedTypes {
	raw := must(os.ReadFile(filepath.Join(filepath.Dir(os.Getenv("ISH_CONFORMANCE_FILLED_MEMBERS")), "..", "generator", "describe", "api.json")))
	var description struct {
		Types describedTypes `json:"types"`
	}
	if err := json.Unmarshal(raw, &description); err != nil {
		panic(err)
	}
	return description.Types
})

// runOptions is the members Python's Agent takes as options of a run, by their wire key, with their types.
var runOptions = sync.OnceValue(func() map[string]map[string]any {
	options := map[string]map[string]any{}
	for _, field := range runTypes()["AgentRunRequest"].Fields {
		if !slices.Contains([]string{"", "tools", "workflows", "host_subagents", "host_persistence", "user_prompt"}, field.Key) {
			options[field.Key] = field.Type
		}
	}
	return options
})

// truthy is Python's truth of a JSON value.
func truthy(value any) bool {
	switch value := value.(type) {
	case nil:
		return false
	case bool:
		return value
	case string:
		return value != ""
	case []any:
		return len(value) > 0
	case map[string]any:
		return len(value) > 0
	}
	number, ok := asFloat64(value)
	return !ok || number != 0
}

// expressible says that Python's Agent takes the run: the prompt is text, every other member is an option, and there is no descriptor.
func expressible(payload map[string]any) bool {
	for key, value := range payload {
		_, option := runOptions()[key]
		switch {
		case key == "user_prompt":
			if _, text := value.(string); !text {
				return false
			}
		case key == "tools" || key == "workflows":
			if truthy(value) {
				return false
			}
		case !option:
			return false
		}
	}
	return true
}

// runMembers is the members of an expressible run that are set: Python's Agent leaves a null option unset.
func runMembers(payload map[string]any) map[string]any {
	members := map[string]any{}
	for key, value := range payload {
		if value != nil && key != "tools" && key != "workflows" {
			members[key] = value
		}
	}
	return members
}

// heldRun says that the typed request surely holds the payload.
func heldRun(sent any) bool {
	payload, object := sent.(map[string]any)
	if !object || !expressible(payload) {
		return false
	}
	for key, value := range runMembers(payload) {
		if key != "user_prompt" && !fits(runOptions()[key], value) {
			return false
		}
	}
	return true
}

func fits(kind map[string]any, value any) bool {
	if value == "" || isEmptyList(value) {
		return false // a typed SDK may leave an empty text or list out
	}
	of, _ := kind["of"].(map[string]any)
	switch kind["k"] {
	case "json":
		return true
	case "string", "class":
		_, ok := value.(string)
		return ok
	case "boolean":
		_, ok := value.(bool)
		return ok
	case "integer":
		number, ok := value.(json.Number)
		if !ok {
			return false
		}
		whole, err := strconv.ParseInt(number.String(), 10, 64)
		return err == nil && whole >= 0
	case "number":
		_, ok := value.(json.Number)
		return ok
	case "json_object":
		_, ok := value.(map[string]any)
		return ok
	case "list":
		items, ok := value.([]any)
		return ok && !slices.ContainsFunc(items, func(item any) bool { return !fits(of, item) })
	case "map":
		members, ok := value.(map[string]any)
		for _, member := range members {
			ok = ok && fits(of, member)
		}
		return ok
	case "type":
		return fitsType(asString(kind["name"]), value)
	}
	return false
}

func fitsType(name string, value any) bool {
	described := runTypes()[name]
	if text, ok := value.(string); ok {
		if described.Shorthand != "" {
			return true
		}
		return slices.ContainsFunc(described.Values, func(one struct {
			Value string `json:"value"`
		}) bool {
			return one.Value == text
		})
	}
	object, ok := value.(map[string]any)
	if !ok {
		return false
	}
	switch described.Kind {
	case "union":
		for _, variant := range described.Variants {
			guard := described.Guards[variant]
			matches := len(guard) > 0
			for tag, wanted := range guard {
				matches = matches && slices.Contains(wanted, asString(object[tag]))
			}
			if matches {
				return fitsType(variant, value)
			}
		}
		return false
	case "struct":
		known := 0
		for _, field := range described.Fields {
			member, stated := object[field.Key]
			if !stated {
				if field.Required {
					return false
				}
				continue
			}
			known++
			if member == nil || !fits(field.Type, member) {
				return false
			}
		}
		return known == len(object)
	}
	return false
}

func isEmptyList(value any) bool {
	items, ok := value.([]any)
	return ok && len(items) == 0
}

// caseText is the case as run.py wrote it: a map forgets the order of its members, and Rust names the first member it refuses.
var caseText string

// writtenPayload is the payload of the step `key` as the case writes it.
func writtenPayload(key string) json.RawMessage {
	var written struct {
		Steps []struct {
			Key     string          `json:"key"`
			Payload json.RawMessage `json:"payload"`
		} `json:"operation_sequence"`
	}
	if json.Unmarshal([]byte(caseText), &written) == nil {
		for _, step := range written.Steps {
			if step.Key == key {
				return step.Payload
			}
		}
	}
	return nil
}

// writtenKeys is the member names of an object in the order written, with each member's text.
func writtenKeys(written json.RawMessage) (keys []string, members map[string]json.RawMessage) {
	decoder := json.NewDecoder(bytes.NewReader(written))
	if token, err := decoder.Token(); err != nil || token != json.Delim('{') {
		return nil, nil
	}
	members = map[string]json.RawMessage{}
	for decoder.More() {
		token, err := decoder.Token()
		var member json.RawMessage
		if err != nil || decoder.Decode(&member) != nil {
			break
		}
		key := token.(string)
		if _, seen := members[key]; !seen {
			keys = append(keys, key)
		}
		members[key] = member
	}
	return keys, members
}

// inOrder is the value with its objects' members in the order the case writes them.
func inOrder(value any, written json.RawMessage) json.RawMessage {
	var text bytes.Buffer
	switch value := value.(type) {
	case map[string]any:
		order, members := writtenKeys(written)
		rest := []string{}
		for key := range value {
			if _, listed := members[key]; !listed {
				rest = append(rest, key)
			}
		}
		sort.Strings(rest)
		text.WriteByte('{')
		for _, key := range append(order, rest...) {
			member, has := value[key]
			if !has {
				continue
			}
			if text.Len() > 1 {
				text.WriteByte(',')
			}
			fmt.Fprintf(&text, "%s:%s", must(encodeJSON(key)), inOrder(member, members[key]))
		}
		text.WriteByte('}')
	case []any:
		var items []json.RawMessage
		_ = json.Unmarshal(written, &items)
		text.WriteByte('[')
		for index, item := range value {
			if index > 0 {
				text.WriteByte(',')
			}
			var member json.RawMessage
			if index < len(items) {
				member = items[index]
			}
			text.Write(inOrder(item, member))
		}
		text.WriteByte(']')
	default:
		return json.RawMessage(must(encodeJSON(value)))
	}
	return text.Bytes()
}

// descriptors is what Python's runner makes primitives of: the members of `payload.get(name) or []`, which of a text are its
// characters and of an object its names; Python cannot walk a number or `true`, and its runner stops there.
func descriptors(value any, written json.RawMessage) ([]any, error) {
	if !truthy(value) {
		return nil, nil
	}
	switch value := value.(type) {
	case []any:
		return value, nil
	case string:
		items := []any{}
		for _, char := range value {
			items = append(items, string(char))
		}
		return items, nil
	case map[string]any:
		keys, _ := writtenKeys(written)
		items := []any{}
		for _, key := range keys {
			items = append(items, key)
		}
		return items, nil
	}
	panic(errors.New("the descriptors of a run are no list"))
}
