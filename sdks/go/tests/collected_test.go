package tests

import (
	"runtime"
	"testing"
	"time"
	"weak"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// held stands for whatever a host function holds: it is collected once Rust's closed notice released the function.
type held struct{ _ [64]byte }

// holding is an agent whose tool and callbacks hold the marker.
func holding(marker *held) ish.Agent {
	return ish.Agent{
		Tools: []ish.Tool{{Name: "run", Description: "Runs.", Parameters: "text: string", Function: func(map[string]any, *ish.Cancellation) (any, error) { return marker, nil }}},
		ModelHandler: func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
			_ = marker
			return types.ModelResponse{Content: new("done")}, nil
		},
		OnEvent: func(types.StreamEvent) error { _ = marker; return nil },
	}
}

// Every object that serves host functions is collected when nobody closes it, and its functions are let go: an owned handle is released and
// Rust's closed notice arrives; a run's functions end with the run.
func TestAnObjectServingHostFunctionsThatNobodyClosesIsCollected(t *testing.T) {
	load(t)
	port := 0
	text := func(marker *held) func(map[string]any, *ish.Cancellation) (any, error) {
		return func(map[string]any, *ish.Cancellation) (any, error) { return marker, nil }
	}
	for name, open := range map[string]func(*held) error{
		"Persistence": func(marker *held) error {
			_, err := ish.NewPersistence(ish.PersistenceOptions{
				Storage:      func(types.StorageRequest) (any, error) { return marker, nil },
				StorageClose: func() error { _ = marker; return nil },
			})
			return err
		},
		"SandboxBackend": func(marker *held) error {
			_, err := ish.NewSandboxBackend(ish.SandboxBackendOptions{
				Execute: func(types.SandboxCommand) (types.SandboxCommandResult, error) {
					_ = marker
					return types.SandboxCommandResult{}, nil
				},
				UploadFiles:   func(types.SandboxUpload) ([]types.SandboxFile, error) { _ = marker; return nil, nil },
				DownloadFiles: func(types.SandboxDownload) ([]types.SandboxFile, error) { _ = marker; return nil, nil },
				Close:         func(types.SandboxSession) error { _ = marker; return nil },
			})
			return err
		},
		"Fleet": func(marker *held) error {
			_, err := ish.NewFleet([]ish.Subagent{{Name: "worker", Description: "Works.", Function: text(marker)}}, ish.FleetOptions{})
			return err
		},
		"HttpServer": func(marker *held) error {
			_, err := ish.NewHttpServer([]ish.Tool{{Name: "run", Description: "Runs.", Parameters: "text: string", Function: text(marker)}}, ish.HttpServerOptionsInit{Port: &port})
			return err
		},
		// Graph keeps its node's function on the object; an Agent's functions serve the run that was given them.
		"Graph": func(marker *held) error {
			graph, err := ish.NewGraph(ish.GraphOptions{})
			if err == nil {
				_, err = graph.AddNode("work", text(marker))
			}
			return err
		},
		"Agent":        func(marker *held) error { _, err := holding(marker).Run("x"); return err },
		"AgentStream":  func(marker *held) error { _, err := holding(marker).Stream("x"); return err },
		"AgentSession": func(marker *held) error { _, err := holding(marker).StartSession(); return err },
	} {
		t.Run(name, func(t *testing.T) {
			marker := func() weak.Pointer[held] {
				value := &held{}
				if err := open(value); err != nil {
					t.Fatal(err)
				}
				return weak.Make(value)
			}()
			for range 500 {
				runtime.GC()
				if marker.Value() == nil {
					return
				}
				time.Sleep(20 * time.Millisecond)
			}
			t.Fatal("never collected")
		})
	}
}
