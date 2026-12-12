package tests

import (
	"context"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// MetricsInterceptor.Observer and OTelInterceptor.Observer return the LifecycleObserver an agent request takes as is.
func TestInterceptorObserversPassStraightIntoAnAgentRequest(t *testing.T) {
	c := open(t)
	metrics, err := ish.NewMetricsInterceptor(c)
	if err != nil {
		t.Fatal(err)
	}
	defer metrics.Close()
	exporter, err := ish.NewOTelInterceptor(c, ish.OtelExporterCreateRequest{ExportToMemory: ptr(true)})
	if err != nil {
		t.Fatal(err)
	}
	defer exporter.Close()
	metricsObserver, err := metrics.Observer(ish.MetricsObserverRequest{})
	if err != nil {
		t.Fatal(err)
	}
	otelObserver, err := exporter.Observer(ish.OtelExporterObserverRequest{})
	if err != nil {
		t.Fatal(err)
	}
	prompt := "hi"
	_, err = c.Run(context.Background(), ish.AgentRequest{
		Request: ish.AgentRunRequest{UserPrompt: &prompt, LifecycleObservers: []ish.LifecycleObserver{metricsObserver, otelObserver}},
		Model:   func(context.Context, map[string]any) (map[string]any, error) { return modelReply("hello"), nil },
	})
	if err != nil {
		t.Fatal(err)
	}
	snapshot, err := metrics.Snapshot()
	if err != nil {
		t.Fatal(err)
	}
	if len(snapshot.Calls) == 0 {
		t.Fatalf("Rust did not feed the metrics observer: %+v", snapshot)
	}
	spans, err := exporter.ExportedSpans()
	if err != nil || len(spans) == 0 {
		t.Fatalf("Rust did not feed the OTel observer: %v %v", spans, err)
	}
}
