package ish

import (
	"encoding/json"
	"errors"
	"fmt"
	"runtime/cgo"
)

// StorageConnector is a thread-safe host implementation of the flat JSON
// record contract used by the Rust-owned WAL and workflow persistence layer.
// Implementations must provide atomic revision compare-and-swap in PutIf.
type StorageConnector interface {
	Get(collection, key string) (map[string]any, bool, error)
	Put(collection, key string, record map[string]any) error
	PutIf(collection, key string, record map[string]any, expectedRevision *uint64) (bool, error)
	Query(collection string, filters map[string]any, orderBy *string, descending bool, limit *int) ([]map[string]any, error)
	Delete(collection, key string) (bool, error)
}

// WideStorageConnector is an optional extension for connectors that need the
// full Rust usize query-limit range. Existing StorageConnector implementations
// remain source-compatible; their int-based Query method is used when the
// requested limit fits the host int range and otherwise fails explicitly.
type WideStorageConnector interface {
	StorageConnector
	QueryWide(collection string, filters map[string]any, orderBy *string, descending bool, limit *uint64) ([]map[string]any, error)
}

func queryStorageConnector(connector StorageConnector, collection string, filters map[string]any, orderBy *string, descending bool, limit *uint64) ([]map[string]any, error) {
	if wide, ok := connector.(WideStorageConnector); ok {
		return wide.QueryWide(collection, filters, orderBy, descending, limit)
	}
	if limit == nil {
		return connector.Query(collection, filters, orderBy, descending, nil)
	}
	maxInt := uint64(^uint(0) >> 1)
	if *limit > maxInt {
		return nil, fmt.Errorf("storage connector query limit %d exceeds this connector's int range; implement WideStorageConnector.QueryWide", *limit)
	}
	legacyLimit := int(*limit)
	return connector.Query(collection, filters, orderBy, descending, &legacyLimit)
}

type storageConnectorState struct {
	connector       StorageConnector
	workflowAdapter WorkflowPersistenceAdapter
}

// WorkflowPersistenceAdapter supplies storage callbacks, never workflow policy.
// Requests are Rust-built JSON records using the shared workflow field names.
type WorkflowPersistenceAdapter interface {
	GetStepResult(request map[string]any) (map[string]any, error)
	ClaimWorkflowStep(request map[string]any) (bool, error)
	SaveStepResult(request map[string]any) error
}

// NewWorkflowAdapterPersistenceStore registers storage for durable host steps.
func NewWorkflowAdapterPersistenceStore(client *IshClient, adapter WorkflowPersistenceAdapter) (*PersistenceStore, error) {
	if client == nil || client.closed || client.bridge == nil {
		return nil, errors.New("IshClient is closed")
	}
	if adapter == nil {
		return nil, errors.New("WorkflowPersistenceAdapter is required")
	}
	handle := cgo.NewHandle(&storageConnectorState{workflowAdapter: adapter})
	response, err := client.bridge.openStorageConnector(`{"workflow_adapter":true}`, handle)
	if err != nil {
		handle.Delete()
		return nil, err
	}
	var envelope struct {
		OK   bool `json:"ok"`
		Data struct {
			Handle string `json:"handle"`
		} `json:"data"`
		Error string `json:"error"`
	}
	if err := json.Unmarshal([]byte(response), &envelope); err != nil {
		handle.Delete()
		return nil, err
	}
	if !envelope.OK {
		handle.Delete()
		return nil, errors.New(envelope.Error)
	}
	return &PersistenceStore{client: client, Handle: envelope.Data.Handle}, nil
}

// NewConnectorPersistenceStore registers a host StorageConnector as a normal
// Rust persistence handle. Closing the returned store releases the cgo handle.
func NewConnectorPersistenceStore(client *IshClient, connector StorageConnector, mode string, capacity uint64, overflowPolicy string) (*PersistenceStore, error) {
	if client == nil || client.closed || client.bridge == nil {
		return nil, errors.New("IshClient is closed")
	}
	if connector == nil {
		return nil, errors.New("StorageConnector is required")
	}
	// These are required constructor arguments. Preserve their supplied values,
	// including zero/empty values, so the shared Rust constructor validates them
	// instead of silently substituting defaults in this SDK.
	optionsPayload := map[string]any{
		"capacity":        capacity,
		"mode":            mode,
		"overflow_policy": overflowPolicy,
	}
	options, err := json.Marshal(optionsPayload)
	if err != nil {
		return nil, err
	}
	handle := cgo.NewHandle(&storageConnectorState{connector: connector})
	response, err := client.bridge.openStorageConnector(string(options), handle)
	if err != nil {
		handle.Delete()
		return nil, err
	}
	var envelope struct {
		OK   bool `json:"ok"`
		Data struct {
			Handle string `json:"handle"`
		} `json:"data"`
		Error string `json:"error"`
	}
	if err := json.Unmarshal([]byte(response), &envelope); err != nil {
		handle.Delete()
		return nil, err
	}
	if !envelope.OK {
		handle.Delete()
		return nil, fmt.Errorf("%s", envelope.Error)
	}
	if envelope.Data.Handle == "" {
		handle.Delete()
		return nil, errors.New("Rust returned an empty persistence handle")
	}
	return &PersistenceStore{client: client, Handle: envelope.Data.Handle}, nil
}
