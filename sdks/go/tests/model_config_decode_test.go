// A model configuration read from JSON: a name the type lacks reaches Rust as written and is refused there; Rust gets `extra` as that member.
package tests

import (
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// runDecoded runs an agent with the configuration `member` is added to, and answers the provider's requests and the run's error.
func runDecoded(t *testing.T, member string) (string, error) {
	var sent strings.Builder
	provider := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		body, _ := io.ReadAll(request.Body)
		sent.Write(body)
		http.Error(writer, `{"error":{"message":"no"}}`, http.StatusBadRequest)
	}))
	defer provider.Close()
	var config types.ModelConfig
	text := `{"provider":"openai_chat","name":"m","api_key":"fixture","base_url":"` + provider.URL + `/v1",` + member + `}`
	if err := json.Unmarshal([]byte(text), &config); err != nil {
		t.Fatal(err)
	}
	_, err := ish.Agent{ModelConfig: config}.Run("hi")
	return sent.String(), err
}

func TestANameAModelConfigurationReadFromJSONLacksIsRefused(t *testing.T) {
	sent, err := runDecoded(t, `"modle":1`)
	if err == nil || !strings.Contains(err.Error(), "unknown option 'modle'") || sent != "" {
		t.Fatalf("the run: %v; the provider got %q", err, sent)
	}
}

func TestRustGetsTheExtraOfAModelConfigurationReadFromJSONAsExtra(t *testing.T) {
	sent, err := runDecoded(t, `"extra":{"temperature":1}`)
	if err == nil || !strings.Contains(err.Error(), "extra member 'temperature' collides") || sent != "" {
		t.Fatalf("the run: %v; the provider got %q", err, sent)
	}
}
