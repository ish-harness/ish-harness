package tests

// The one table of typed and raw error details (sdks/generator/details_cases.json), read by every SDK.

import (
	"encoding/json"
	"errors"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"slices"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	ishErrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

type detailsRow = map[string]any

// detailsRows are the rows of a section this language can write, with its accepted differences in place of the row's values.
func detailsSection(t *testing.T, section string, into any) {
	_, file, _, _ := runtime.Caller(0) // the tests run in a folder of their own (home_test.go)
	text, err := os.ReadFile(filepath.Join(filepath.Dir(file), "../../generator/details_cases.json"))
	if err != nil {
		t.Fatal(err)
	}
	var cases map[string]json.RawMessage
	if err := json.Unmarshal(text, &cases); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(cases[section], into); err != nil {
		t.Fatal(err)
	}
}

func detailsRows(t *testing.T, section string) []detailsRow {
	var rows, mine []detailsRow
	detailsSection(t, section, &rows)
	for _, row := range rows {
		if only, limited := row["only"].([]any); limited && !slices.Contains(only, any("go")) {
			continue
		}
		if differs, ok := row["differs"].(map[string]any); ok {
			for name, value := range asMap(differs["go"]) {
				row[name] = value
			}
		}
		mine = append(mine, row)
	}
	return mine
}

func asMap(value any) map[string]any {
	members, _ := value.(map[string]any)
	return members
}

// compared is a value as JSON reads it, so that an int64 and a float64 of one number are equal.
func compared(t *testing.T, value any) any {
	text, err := json.Marshal(value)
	if err != nil {
		t.Fatalf("%v: %#v", err, value)
	}
	var read any
	if err := json.Unmarshal(text, &read); err != nil {
		t.Fatal(err)
	}
	return read
}

func same(t *testing.T, name string, expected, actual any) {
	if want, got := compared(t, expected), compared(t, actual); !reflect.DeepEqual(want, got) {
		t.Errorf("%s: expected %v, got %v", name, want, got)
	}
}

func rawOf(err error) any {
	raw, refused := err.(interface {
		RawDetails() (map[string]any, error)
	}).RawDetails()
	var typed interface{ Code() *string }
	if errors.As(refused, &typed) && typed.Code() != nil {
		return map[string]any{"refused": *typed.Code()}
	}
	kept := map[string]any{}
	for name, value := range raw {
		if name != "message" && !strings.HasPrefix(name, "callback_") {
			kept[name] = value
		}
	}
	return kept
}

// typedOf is the typed record of an error by its JSON names, unset members left out; nil when there is none.
func typedOf(err error) any {
	record := reflect.ValueOf(err).Elem().FieldByName("Details")
	if record.IsNil() {
		return nil
	}
	members := map[string]any{}
	for i := 0; i < record.Elem().NumField(); i++ {
		field := record.Elem().Field(i)
		name, _, _ := strings.Cut(record.Elem().Type().Field(i).Tag.Get("json"), ",")
		if field.Kind() == reflect.Pointer {
			if field.IsNil() {
				continue
			}
			field = field.Elem()
		}
		if name == "total_tokens" && field.Kind() != reflect.Int64 {
			members[name] = "not an integer"
		} else if value, float := field.Interface().(float64); float && math.IsNaN(value) {
			members[name] = map[string]any{"$": "nan"}
		} else {
			members[name] = field.Interface()
		}
	}
	return members
}

func budgetRecord(members map[string]any) ishErrors.BudgetExceededDetails {
	record := ishErrors.BudgetExceededDetails{}
	if kind, ok := members["kind"].(string); ok {
		record.Kind = &kind
	}
	record.Reason, _ = members["reason"].(string)
	tokens, _ := members["total_tokens"].(float64)
	record.TotalTokens = int64(tokens)
	record.TotalCostUsd, _ = members["total_cost_usd"].(float64)
	if asMap(members["total_cost_usd"])["$"] == "nan" {
		record.TotalCostUsd = math.NaN()
	}
	return record
}

func expectedRaw(row detailsRow) any {
	if code, refused := row["refused"].(string); refused {
		return map[string]any{"refused": code}
	}
	return row["raw"]
}

func raisedInATool[E error](t *testing.T, raised error) E {
	tool := echoTool(func(map[string]any) (any, error) { return nil, raised })
	agent := ish.Agent{Tools: []ish.Tool{tool}, ToolErrors: new(types.ToolErrorPolicyRaise),
		ModelHandler: func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
			return types.ModelResponse{ToolCalls: &[]types.ToolCall{{ID: "c", Name: "echo", Arguments: map[string]any{"text": "x"}}}}, nil
		}}
	_, err := agent.Run("x")
	var arrived E
	if !errors.As(err, &arrived) {
		t.Fatalf("the tool's error did not arrive: %T %v", err, err)
	}
	return arrived
}

func TestTheDetailsOfAnErrorFromRustFollowTheTable(t *testing.T) {
	if err := core.LoadNative(); err != nil {
		t.Fatal(err)
	}
	for _, row := range detailsRows(t, "rust") {
		name := row["name"].(string)
		_, err := core.OpenEnvelope(`{"ok":false,"error":"x","code":"budget_exceeded","details":`+row["sent"].(string)+"}", true)
		var budget *ishErrors.BudgetExceededError
		if errors.As(err, &budget) {
			same(t, "raw, "+name, row["raw"], rawOf(budget))
			same(t, "typed, "+name, row["typed"], typedOf(budget))
		} else {
			same(t, "error, "+name, row["error"], codeOf(t, err))
		}
	}
}

func TestTheDetailsOfAnErrorTheCallerMadeFollowTheTable(t *testing.T) {
	for _, row := range detailsRows(t, "caller") {
		name := row["name"].(string)
		record := budgetRecord(asMap(row["record"]))
		made := ishErrors.NewBudgetExceededError("spent", record)
		same(t, "raw, "+name, expectedRaw(row), rawOf(made))
		same(t, "typed, "+name, row["typed"], typedOf(made))
		arrived := raisedInATool[*ishErrors.BudgetExceededError](t, made)
		same(t, "raised raw, "+name, row["raised_raw"], rawOf(arrived))
		same(t, "raised typed, "+name, row["raised_typed"], typedOf(arrived))
	}
}

func TestARecordAToolReportsFollowsTheTable(t *testing.T) {
	for _, row := range detailsRows(t, "report") {
		var details map[string]any
		read := json.NewDecoder(strings.NewReader(row["sent"].(string)))
		read.UseNumber()
		if err := read.Decode(&details); err != nil {
			t.Fatal(err)
		}
		code := row["code"].(string)
		arrived := raisedInATool[*ishErrors.ApprovalRequiredError](t, ishErrors.NewError("spent", &code, details, nil))
		raw, err := arrived.RawDetails()
		if err != nil {
			t.Fatal(err)
		}
		want, _ := json.Marshal(row["spent"])
		got, _ := json.Marshal(raw["spent"])
		if string(want) != string(got) {
			t.Errorf("%s: expected %s, got %s", row["name"], want, got)
		}
		// raw details keep each number as it is written (json.Number): an integer member is written as one, not as a whole float
		spent := asMap(raw["spent"])
		for _, name := range []string{"turns", "tool_calls", "prompt_tokens", "completion_tokens", "reasoning_tokens"} {
			if number, kept := spent[name].(json.Number); !kept || strings.ContainsAny(number.String(), ".eE") {
				t.Errorf("%s: %s is %#v (%T), not an integer", row["name"], name, spent[name], spent[name])
			}
		}
	}
}

func TestTheDetailsWithNoLibraryFollowTheTable(t *testing.T) {
	if os.Getenv("ISH_TABLE_CHILD") == "" {
		child := exec.Command(os.Args[0], "-test.run=^TestTheDetailsWithNoLibraryFollowTheTable$")
		child.Env = append(os.Environ(), "ISH_TABLE_CHILD=1", "ISH_NATIVE_LIBRARY=/nonexistent/ish")
		if out, err := child.CombinedOutput(); err != nil {
			t.Fatalf("%v\n%s", err, out)
		}
		return
	}
	var unloaded map[string]any
	detailsSection(t, "no_library", &unloaded)
	for _, row := range detailsRows(t, "caller") {
		name := row["name"].(string)
		made := ishErrors.NewBudgetExceededError("spent", budgetRecord(asMap(row["record"])))
		same(t, "raw, "+name, map[string]any{"refused": unloaded["raw_error"]}, rawOf(made))
		same(t, "typed, "+name, row["typed"], typedOf(made))
	}
	for _, row := range detailsRows(t, "loader") {
		name := row["name"].(string)
		raised := core.LoaderHostError(&native.Failure{Code: row["code"].(string), Details: asMap(row["members"])})
		same(t, "loader raw, "+name, row["raw"], rawOf(raised))
		same(t, "loader typed, "+name, row["typed"], typedOf(raised))
	}
}
