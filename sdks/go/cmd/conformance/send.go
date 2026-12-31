package main

// The typed send of one operation, as every runner has it: the payload becomes the SDK's request type, that request goes
// to Rust, and Rust's answer is decoded as the SDK's response type. Whether a step may send its payload as written is
// decided before anything is sent, from building the request alone (`unholdable`). A request that loses a member its type
// declares, and an answer the response type cannot read, fail the run: no expected error answers for them.

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sync"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
)

// refused says that the step wants an error from Rust.
func typedSend[R any](op string, payload []byte, request any, refused bool) (any, error) {
	encoded, err := core.Encode(request)
	if err != nil {
		return nil, err
	}
	var given, sent any
	if err := decodeJSON(string(payload), &given); err != nil {
		return nil, err
	}
	if err := decodeJSON(string(encoded), &sent); err != nil {
		return nil, err
	}
	description := apiDescription()
	kind := ""
	for _, method := range description.Methods {
		if method.Op == op {
			kind = method.Request
		}
	}
	found := &comparison{refused: refused}
	out, err := found.whole(description, kind, given, sent, "")
	if err != nil {
		panic(fmt.Sprintf("the typed request of %s loses the declared member `%v`", op, err))
	}
	if found.asWritten != "" {
		return nil, cannotHold(fmt.Errorf("the typed request of %s does not hold `%s` as the payload has it", op, found.asWritten))
	}
	// core.Call is what the SDK's generated operation calls. The request type has no member for those the SDK fills (its classes
	// write them below the type), so where the payload has one, the typed JSON with it added is the request.
	if found.filled {
		text, err := encodeJSON(out)
		if err != nil {
			return nil, err
		}
		request = json.RawMessage(text)
	}
	answer, err := nativeSend(op, request)
	if err != nil || len(answer) == 0 {
		return nil, err
	}
	return answered[R](op, answer), nil
}

// nativeSend is the call of a typed request; read, when set, takes each typed response (response_members_test.go sets both).
var (
	nativeSend = core.Call[core.Raw]
	read       func(typed any)
)

// unholdable: the typed request cannot hold the payload, found before anything is sent. Only this sends a payload as written.
type unholdable struct{ error }

func (u unholdable) Unwrap() error { return u.error }

func cannotHold(err error) error { return unholdable{core.HostError("decode_failed", nil, err)} }

// answered is Rust's answer once the SDK's response type has read it. One it cannot read fails the run.
func answered[R any](op string, answer core.Raw) any {
	var data any
	typed, err := core.DecodeAs[R](answer)
	if err == nil {
		if read != nil {
			read(typed)
		}
		err = decodeJSON(string(answer), &data)
	}
	if err != nil {
		panic(fmt.Sprintf("the response type of %s cannot read the answer: %v", op, err))
	}
	return data
}

type sentField struct {
	Key          string `json:"key"`
	Required     bool   `json:"required"`
	Render       string `json:"render"`
	EmptyIsValue bool   `json:"empty_is_a_value"`
	Shown        *bool  `json:"shown"`
	Type         struct {
		K    string `json:"k"`
		Name string `json:"name"`
		Of   struct {
			K    string `json:"k"`
			Name string `json:"name"`
		} `json:"of"`
	} `json:"type"`
}

type sentDescription struct {
	Methods []struct {
		Op      string `json:"op"`
		Request string `json:"request"`
	} `json:"operation_methods"`
	Types map[string]struct {
		Fields   []sentField `json:"fields"`
		Variants []string    `json:"variants"`
	} `json:"types"`
}

// fields are the members a type declares; those of a union are its variants'.
func (d *sentDescription) fields(kind string) []sentField {
	fields := d.Types[kind].Fields
	for _, variant := range d.Types[kind].Variants {
		fields = append(fields, d.fields(variant)...)
	}
	return fields
}

// apiDescription is sdks/generator/describe/api.json, beside the filled members data the run names.
var apiDescription = sync.OnceValue(func() *sentDescription {
	raw := must(os.ReadFile(filepath.Join(filepath.Dir(os.Getenv("ISH_CONFORMANCE_FILLED_MEMBERS")), "..", "generator", "describe", "api.json")))
	description := new(sentDescription)
	if err := json.Unmarshal(raw, description); err != nil {
		panic(err)
	}
	return description
})

// comparison is what comparing of a payload with its typed request found: a member the SDK fills itself was added (`filled`), or
// the payload has something the request cannot hold (`asWritten` names it).
type comparison struct {
	refused, filled bool
	asWritten       string
}

// whole checks that `sent` has every member of `given`, at any depth, where it was, and answers it with the members the SDK
// fills itself (handle ids, registered handler names, objects given as such) added, which is what the SDK's class writes.
// `kind` is the description's type of them. A declared member left out that may not be is the error.
func (h *comparison) whole(description *sentDescription, kind string, given, sent any, at string) (any, error) {
	switch value := given.(type) {
	case []any:
		list, ok := sent.([]any)
		if !ok {
			return sent, nil
		}
		if len(list) != len(value) {
			return nil, fmt.Errorf("%s", at)
		}
		for index, member := range value {
			out, err := h.whole(description, kind, member, list[index], fmt.Sprintf("%s[%d]", at, index))
			if err != nil {
				return nil, err
			}
			list[index] = out
		}
	case map[string]any:
		object, ok := sent.(map[string]any)
		if !ok {
			return sent, nil
		}
		// The rule for a required member the payload leaves out: sdks/conformance/README.md, "The typed send".
		for _, field := range description.fields(kind) {
			if h.refused && object[field.Key] != nil && value[field.Key] == nil && field.Required && field.Render != "filled" {
				h.asWritten = at + "." + field.Key
			}
		}
		for key, member := range value {
			var field sentField
			for _, candidate := range description.fields(kind) {
				if candidate.Key == key {
					field = candidate
				}
			}
			of := field.Type.Name
			if of == "" {
				of = field.Type.Of.Name
			}
			found, has := object[key]
			switch {
			case has:
				out, err := h.whole(description, of, member, found, at+"."+key)
				if err != nil {
					return nil, err
				}
				object[key] = out
			case field.Render == "filled" || field.Type.K == "class" || field.Type.Of.K == "class":
				object[key], h.filled = member, true
			case omitted(field, member):
				if h.refused {
					h.asWritten = at + "." + key
				}
			case description.Types[kind].Fields != nil || description.Types[kind].Variants != nil:
				if field.Key == "" {
					h.asWritten = at + "." + key
					continue
				}
				return nil, fmt.Errorf("%s.%s", at, key)
			default:
				return nil, fmt.Errorf("%s.%s", at, key)
			}
		}
	}
	return sent, nil
}

// omitted: JSON null is no value, the SDK fills the member itself (handle ids, registered handler names, objects given as
// such), or the member is plain (its zero or empty value is not set and reads as none).
func omitted(field sentField, value any) bool {
	if value == nil || field.Render == "filled" || field.Type.K == "class" || field.Type.Of.K == "class" {
		return true
	}
	if field.Render != "plain" || field.EmptyIsValue {
		return false
	}
	switch text := fmt.Sprint(value); value.(type) {
	case []any, map[string]any:
		return text == "[]" || text == "map[]"
	default:
		return value == false || value == "" || text == "0" || text == "0.0"
	}
}
