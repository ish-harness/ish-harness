package ish

/*
#cgo linux LDFLAGS: -ldl
#include <stdlib.h>
#include "bridge.h"
*/
import "C"

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"runtime/cgo"
	"strings"
	"sync"
	"unsafe"
)

const requiredABIMajor uint32 = 1

type nativeBridge struct {
	mu     sync.RWMutex
	lib    *C.IshGoLibrary
	path   string
	closed bool
}

type nativeCallbackState struct {
	mu             sync.Mutex
	onStream       func(map[string]any)
	policyCheck    func(map[string]any) (bool, error)
	policyDecision func(map[string]any) (any, error)
	toolCall       func(string, map[string]any) (string, error)
	lifecycleCall  func(map[string]any) (any, bool, error)
	modelCall      func(map[string]any) (any, error)
	workflowStep   func(context.Context, string, any) (any, error)
	workflowCtx    context.Context
	workflowCancel func()
	workflowErr    error
	failure        error
}

func resolveNativeLibraryPath(explicit string) (string, error) {
	candidates := make([]string, 0, 8)
	if strings.TrimSpace(explicit) != "" {
		candidates = append(candidates, explicit)
	}
	for _, key := range []string{"ISH_CONFORMANCE_NATIVE_LIBRARY", "ISH_NATIVE_LIBRARY", "ISH_CORE_LIBRARY"} {
		if val := strings.TrimSpace(os.Getenv(key)); val != "" {
			candidates = append(candidates, val)
		}
	}
	libNames := []string{"libish_core.so", "ish_core"}
	switch runtime.GOOS {
	case "darwin":
		libNames = []string{"libish_core.dylib", "ish_core"}
	case "windows":
		libNames = []string{"ish_core.dll", "ish_core"}
	}
	if wd, err := os.Getwd(); err == nil {
		dir := wd
		for range 6 {
			candidates = append(candidates, filepath.Join(dir, "target", "release", libNames[0]))
			candidates = append(candidates, filepath.Join(dir, "target", "debug", libNames[0]))
			parent := filepath.Dir(dir)
			if parent == dir {
				break
			}
			dir = parent
		}
	}
	for _, c := range candidates {
		if strings.ContainsRune(c, os.PathSeparator) {
			if info, err := os.Stat(c); err == nil && !info.IsDir() {
				return c, nil
			}
		} else {
			return c, nil
		}
	}
	return libNames[0], nil
}

func openNativeBridge(explicitPath string) (*nativeBridge, uint32, error) {
	resolved, err := resolveNativeLibraryPath(explicitPath)
	if err != nil {
		return nil, 0, err
	}
	cPath := C.CString(resolved)
	defer C.free(unsafe.Pointer(cPath))
	var cErr *C.char
	lib := C.ish_go_open(cPath, &cErr)
	if lib == nil {
		msg := "could not load ISH native library"
		if cErr != nil {
			msg = C.GoString(cErr)
			C.ish_go_free_error(cErr)
		}
		return nil, 0, errors.New(msg)
	}
	ver := uint32(C.ish_go_abi_version(lib))
	if (ver >> 16) != requiredABIMajor {
		C.ish_go_close(lib)
		return nil, 0, fmt.Errorf("unsupported ISH ABI version 0x%08X; expected major %d", ver, requiredABIMajor)
	}
	return &nativeBridge{lib: lib, path: resolved}, ver, nil
}

func (b *nativeBridge) close() {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.closed || b.lib == nil {
		return
	}
	C.ish_go_close(b.lib)
	b.lib = nil
	b.closed = true
}

func (b *nativeBridge) takeResponse(ptr *C.char) (string, error) {
	if ptr == nil {
		return "", errors.New("ISH returned a null response pointer")
	}
	defer C.ish_go_free_string(b.lib, ptr)
	return C.GoString(ptr), nil
}

func (b *nativeBridge) call(operation string, payloadJSON string) (string, error) {
	// The C ABI may enter Tokio synchronously for operations with async
	// transport work. Keep that runtime's thread-local guard on the same OS
	// thread for its entire lifetime; a Go goroutine must not migrate while a
	// native call is active, especially on Windows cgo callbacks.
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.lib == nil {
		return "", errors.New("IshClient is closed")
	}
	cOp := C.CString(operation)
	defer C.free(unsafe.Pointer(cOp))
	cPayload := C.CString(payloadJSON)
	defer C.free(unsafe.Pointer(cPayload))
	return b.takeResponse(C.ish_go_call(b.lib, cOp, cPayload))
}

func (b *nativeBridge) openStorageConnector(optionsJSON string, handle cgo.Handle) (string, error) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.lib == nil {
		handle.Delete()
		return "", errors.New("IshClient is closed")
	}
	cOptions := C.CString(optionsJSON)
	defer C.free(unsafe.Pointer(cOptions))
	response := C.ish_go_storage_open_connector(b.lib, cOptions, C.uintptr_t(uintptr(handle)))
	if response == nil {
		handle.Delete()
		return "", errors.New("ISH returned a null storage connector response")
	}
	defer C.ish_go_free_string(b.lib, response)
	return C.GoString(response), nil
}

func (b *nativeBridge) runWorkflowGraph(graphJSON, workflowID, initialStateJSON, persistenceHandle string, handle cgo.Handle) (string, error) {
	// This C ABI call can synchronously re-enter Go from Rust-created native
	// threads while its Tokio workflow runtime is active. Keep the originating
	// cgo call pinned to one OS thread, as in call(), so Windows' M:N scheduler
	// cannot migrate the blocked goroutine across the native callback boundary.
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.lib == nil {
		return "", errors.New("IshClient is closed")
	}
	request, err := json.Marshal(map[string]any{
		"handle":        persistenceHandle,
		"workflow_id":   workflowID,
		"graph":         json.RawMessage(graphJSON),
		"initial_state": json.RawMessage(initialStateJSON),
	})
	if err != nil {
		return "", err
	}
	cRequest := C.CString(string(request))
	defer C.free(unsafe.Pointer(cRequest))
	ptr := C.ish_go_workflow_graph_run(b.lib, cRequest, C.uintptr_t(uintptr(handle)))
	return b.takeResponse(ptr)
}

func (b *nativeBridge) runWorkflowCallbackStep(ctx context.Context, requestJSON string, handle cgo.Handle) (string, error) {
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.lib == nil {
		return "", errors.New("IshClient is closed")
	}
	var token *C.IshCancellationToken
	var stopWatch chan struct{}
	var watcher sync.WaitGroup
	if ctx != nil && ctx.Done() != nil {
		token = C.ish_go_cancellation_token_new(b.lib)
		if token == nil {
			return "", errors.New("could not allocate native cancellation token")
		}
		stopWatch = make(chan struct{})
		watcher.Add(1)
		if state, ok := handle.Value().(*nativeCallbackState); ok {
			state.mu.Lock()
			state.workflowCancel = func() { C.ish_go_cancellation_token_cancel(b.lib, token) }
			state.mu.Unlock()
		}
		go func() {
			defer watcher.Done()
			select {
			case <-ctx.Done():
				C.ish_go_cancellation_token_cancel(b.lib, token)
			case <-stopWatch:
			}
		}()
	}
	request := C.CString(requestJSON)
	defer C.free(unsafe.Pointer(request))
	ptr := C.ish_go_workflow_callback_step_run(b.lib, request, C.uintptr_t(uintptr(handle)), token)
	if stopWatch != nil {
		close(stopWatch)
		watcher.Wait()
	}
	if token != nil {
		C.ish_go_cancellation_token_free(b.lib, token)
	}
	return b.takeResponse(ptr)
}

func (b *nativeBridge) runTransactionalSideEffect(requestJSON string, handle cgo.Handle) (string, error) {
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.lib == nil {
		return "", errors.New("IshClient is closed")
	}
	request := C.CString(requestJSON)
	defer C.free(unsafe.Pointer(request))
	return b.takeResponse(C.ish_go_transactional_side_effect_run(b.lib, request, C.uintptr_t(uintptr(handle))))
}

func (b *nativeBridge) newCancelToken() (*C.IshCancellationToken, error) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.lib == nil {
		return nil, errors.New("IshClient is closed")
	}
	tok := C.ish_go_cancellation_token_new(b.lib)
	if tok == nil {
		return nil, errors.New("could not allocate native cancellation token")
	}
	return tok, nil
}

func (b *nativeBridge) cancelToken(tok *C.IshCancellationToken) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if !b.closed && b.lib != nil && tok != nil {
		C.ish_go_cancellation_token_cancel(b.lib, tok)
	}
}

func (b *nativeBridge) freeCancelToken(tok *C.IshCancellationToken) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if !b.closed && b.lib != nil && tok != nil {
		C.ish_go_cancellation_token_free(b.lib, tok)
	}
}

func freeNativeToken(b *nativeBridge, raw any) {
	if tok, ok := raw.(*C.IshCancellationToken); ok {
		b.freeCancelToken(tok)
	}
}

func (b *nativeBridge) runAgentV3(ctx context.Context, payloadJSON string, stream bool, state *nativeCallbackState) (string, error) {
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.lib == nil {
		return "", errors.New("IshClient is closed")
	}
	cPayload := C.CString(payloadJSON)
	defer C.free(unsafe.Pointer(cPayload))

	var token *C.IshCancellationToken
	var stopWatch func()
	if ctx != nil && ctx.Done() != nil {
		token = C.ish_go_cancellation_token_new(b.lib)
		if token == nil {
			return "", errors.New("could not allocate native cancellation token")
		}
		done := make(chan struct{})
		go func() {
			select {
			case <-ctx.Done():
				C.ish_go_cancellation_token_cancel(b.lib, token)
			case <-done:
			}
		}()
		stopWatch = func() {
			close(done)
			C.ish_go_cancellation_token_free(b.lib, token)
		}
		defer stopWatch()
	}

	if state == nil {
		state = &nativeCallbackState{}
	}
	h := cgo.NewHandle(state)
	defer h.Delete()

	usePolicyCheck := boolToCInt(state.policyCheck != nil)
	usePolicyDecision := boolToCInt(state.policyDecision != nil)
	useTool := boolToCInt(state.toolCall != nil)
	useLifecycle := boolToCInt(state.lifecycleCall != nil)
	useModel := boolToCInt(state.modelCall != nil)

	var ptr *C.char
	if stream {
		ptr = C.ish_go_agent_stream_callbacks_v3(
			b.lib,
			cPayload,
			usePolicyCheck,
			usePolicyDecision,
			useTool,
			useLifecycle,
			useModel,
			C.uintptr_t(h),
			token,
		)
	} else {
		ptr = C.ish_go_agent_run_callbacks_v3(
			b.lib,
			cPayload,
			usePolicyCheck,
			usePolicyDecision,
			useTool,
			useLifecycle,
			useModel,
			C.uintptr_t(h),
			token,
		)
	}
	raw, err := b.takeResponse(ptr)
	if err != nil {
		return "", err
	}
	state.mu.Lock()
	cbErr := state.failure
	state.mu.Unlock()
	if cbErr != nil {
		return "", &IshError{Message: cbErr.Error(), ResponseJSON: raw, Cause: cbErr}
	}
	return raw, nil
}

func boolToCInt(v bool) C.int {
	if v {
		return 1
	}
	return 0
}

func (s *nativeCallbackState) setFailure(err error) {
	if err == nil {
		return
	}
	s.mu.Lock()
	if s.failure == nil {
		s.failure = err
	}
	s.mu.Unlock()
}

func (s *nativeCallbackState) getFailure() error {
	if s == nil {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.failure
}

func (s *nativeCallbackState) setWorkflowError(err error) {
	if s == nil {
		return
	}
	s.mu.Lock()
	s.workflowErr = err
	s.mu.Unlock()
}

func (s *nativeCallbackState) getWorkflowError() error {
	if s == nil {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.workflowErr
}

func goCallbackPanic(kind string, recovered any) error {
	return fmt.Errorf("Go %s callback panicked: %v", kind, recovered)
}

//export goIshStreamCallback
func goIshStreamCallback(eventJSON *C.char, userData unsafe.Pointer) {
	var state *nativeCallbackState
	defer func() {
		if recovered := recover(); recovered != nil && state != nil {
			state.setFailure(goCallbackPanic("stream", recovered))
		}
	}()
	h := cgo.Handle(uintptr(userData))
	state = h.Value().(*nativeCallbackState)
	if state.onStream == nil {
		return
	}
	raw := "null"
	if eventJSON != nil {
		raw = C.GoString(eventJSON)
	}
	var parsed map[string]any
	if err := decodeJSONString(raw, &parsed); err != nil {
		state.setFailure(err)
		return
	}
	state.onStream(parsed)
}

//export goIshPolicyCheckCallback
func goIshPolicyCheckCallback(requestJSON *C.char, userData unsafe.Pointer) (status C.int32_t) {
	var state *nativeCallbackState
	defer func() {
		if recovered := recover(); recovered != nil {
			if state != nil {
				state.setFailure(goCallbackPanic("policy check", recovered))
			}
			status = -1
		}
	}()
	h := cgo.Handle(uintptr(userData))
	state = h.Value().(*nativeCallbackState)
	if state.policyCheck == nil {
		return 1
	}
	var req map[string]any
	if err := decodeJSONString(C.GoString(requestJSON), &req); err != nil {
		state.setFailure(err)
		return -1
	}
	allowed, err := state.policyCheck(req)
	if err != nil {
		state.setFailure(err)
		return -1
	}
	if allowed {
		return 1
	}
	return 0
}

//export goIshPolicyDecisionCallback
func goIshPolicyDecisionCallback(requestJSON *C.char, resultJSON **C.char, userData unsafe.Pointer) (status C.int32_t) {
	var state *nativeCallbackState
	defer func() {
		if recovered := recover(); recovered != nil {
			err := goCallbackPanic("policy decision", recovered)
			if state != nil {
				state.setFailure(err)
			}
			if resultJSON != nil {
				*resultJSON = C.CString(err.Error())
			}
			status = -1
		}
	}()
	if resultJSON != nil {
		*resultJSON = nil
	}
	h := cgo.Handle(uintptr(userData))
	state = h.Value().(*nativeCallbackState)
	if state.policyDecision == nil {
		return -1
	}
	var req map[string]any
	if err := decodeJSONString(C.GoString(requestJSON), &req); err != nil {
		state.setFailure(err)
		return -1
	}
	dec, err := state.policyDecision(req)
	if err != nil {
		if action, _ := req["action"].(string); action == "authorize" && !strings.HasPrefix(err.Error(), "StreamCancelled:") {
			*resultJSON = C.CString("false")
			return 0
		}
		state.setFailure(err)
		return -1
	}
	encoded, err := encodeJSONString(dec)
	if err != nil {
		state.setFailure(err)
		return -1
	}
	*resultJSON = C.CString(encoded)
	return 0
}

//export goIshToolCallback
func goIshToolCallback(toolName *C.char, argumentsJSON *C.char, resultUTF8 **C.char, userData unsafe.Pointer) (status C.int32_t) {
	var state *nativeCallbackState
	defer func() {
		if recovered := recover(); recovered != nil {
			err := goCallbackPanic("tool", recovered)
			if state != nil {
				state.setFailure(err)
			}
			if resultUTF8 != nil {
				*resultUTF8 = C.CString(err.Error())
			}
			status = 1
		}
	}()
	if resultUTF8 != nil {
		*resultUTF8 = nil
	}
	h := cgo.Handle(uintptr(userData))
	state = h.Value().(*nativeCallbackState)
	if state.toolCall == nil {
		*resultUTF8 = C.CString("No Go tool callback is registered")
		return 1
	}
	name := C.GoString(toolName)
	var args map[string]any
	if argumentsJSON != nil {
		if err := decodeJSONString(C.GoString(argumentsJSON), &args); err != nil {
			*resultUTF8 = C.CString(err.Error())
			return 1
		}
	}
	if args == nil {
		args = map[string]any{}
	}
	out, err := state.toolCall(name, args)
	if err != nil {
		*resultUTF8 = C.CString(err.Error())
		return 1
	}
	*resultUTF8 = C.CString(out)
	return 0
}

//export goIshWorkflowStepCallback
func goIshWorkflowStepCallback(stepName *C.char, inputJSON *C.char, resultJSON **C.char, userData unsafe.Pointer) (status C.int32_t) {
	var state *nativeCallbackState
	defer func() {
		if recovered := recover(); recovered != nil {
			err := goCallbackPanic("workflow step", recovered)
			if state != nil {
				state.setWorkflowError(err)
			}
			if resultJSON != nil {
				*resultJSON = C.CString(err.Error())
			}
			status = 1
		}
	}()
	if resultJSON != nil {
		*resultJSON = nil
	}
	h := cgo.Handle(uintptr(userData))
	state = h.Value().(*nativeCallbackState)
	if state.workflowStep == nil {
		err := errors.New("No Go workflow step callback is registered")
		state.setWorkflowError(err)
		if resultJSON != nil {
			*resultJSON = C.CString(err.Error())
		}
		return 1
	}
	name := C.GoString(stepName)
	raw := "null"
	if inputJSON != nil {
		raw = C.GoString(inputJSON)
	}
	var input any
	if err := decodeJSONString(raw, &input); err != nil {
		state.setWorkflowError(err)
		if resultJSON != nil {
			*resultJSON = C.CString(err.Error())
		}
		return 1
	}
	ctx := state.workflowCtx
	if ctx == nil {
		ctx = context.Background()
	}
	output, err := state.workflowStep(ctx, name, input)
	// Cancellation may be requested by the callback itself. Signal the native
	// token synchronously before returning across the callback boundary so Rust
	// observes it before beginning a retry delay; the watcher remains necessary
	// for cancellation from other goroutines while a callback is running.
	if ctx.Err() != nil {
		state.mu.Lock()
		cancel := state.workflowCancel
		state.mu.Unlock()
		if cancel != nil {
			cancel()
		}
	}
	if err != nil {
		state.setWorkflowError(err)
		if resultJSON != nil {
			*resultJSON = C.CString(err.Error())
		}
		return 1
	}
	state.setWorkflowError(nil)
	encoded, err := encodeJSONValue(output)
	if err != nil {
		state.setWorkflowError(err)
		if resultJSON != nil {
			*resultJSON = C.CString(err.Error())
		}
		return 1
	}
	if resultJSON != nil {
		*resultJSON = C.CString(encoded)
	}
	return 0
}

//export goIshLifecycleCallback
func goIshLifecycleCallback(requestJSON *C.char, resultContextJSON **C.char, userData unsafe.Pointer) (status C.int32_t) {
	var state *nativeCallbackState
	bestEffort := false
	defer func() {
		if recovered := recover(); recovered != nil {
			err := goCallbackPanic("lifecycle", recovered)
			if state != nil && !bestEffort {
				state.setFailure(err)
			}
			if resultContextJSON != nil {
				*resultContextJSON = C.CString(err.Error())
			}
			status = -1
		}
	}()
	if resultContextJSON != nil {
		*resultContextJSON = nil
	}
	h := cgo.Handle(uintptr(userData))
	state = h.Value().(*nativeCallbackState)
	if state.lifecycleCall == nil {
		return 1
	}
	var req map[string]any
	if err := decodeJSONString(C.GoString(requestJSON), &req); err != nil {
		state.setFailure(err)
		return -1
	}
	eventName, _ := req["event"].(string)
	bestEffort = eventName == "model_chunk" || eventName == "model_error"
	updated, mutated, err := state.lifecycleCall(req)
	if err != nil {
		if !bestEffort {
			state.setFailure(err)
		}
		*resultContextJSON = C.CString(err.Error())
		return -1
	}
	if !mutated || updated == nil {
		return 1
	}
	encoded, err := encodeJSONString(updated)
	if err != nil {
		if !bestEffort {
			state.setFailure(err)
		}
		*resultContextJSON = C.CString(err.Error())
		return -1
	}
	*resultContextJSON = C.CString(encoded)
	return 0
}

//export goIshModelCallback
func goIshModelCallback(requestJSON *C.char, responseJSON **C.char, userData unsafe.Pointer) (status C.int32_t) {
	var state *nativeCallbackState
	defer func() {
		if recovered := recover(); recovered != nil {
			err := goCallbackPanic("model", recovered)
			if state != nil {
				state.setFailure(err)
			}
			if responseJSON != nil {
				*responseJSON = C.CString(err.Error())
			}
			status = -1
		}
	}()
	if responseJSON != nil {
		*responseJSON = nil
	}
	h := cgo.Handle(uintptr(userData))
	state = h.Value().(*nativeCallbackState)
	if state.modelCall == nil {
		*responseJSON = C.CString("No Go model callback is registered")
		return -1
	}
	var req map[string]any
	if err := decodeJSONString(C.GoString(requestJSON), &req); err != nil {
		state.setFailure(err)
		*responseJSON = C.CString(err.Error())
		return -1
	}
	resp, err := state.modelCall(req)
	if err != nil {
		state.setFailure(err)
		*responseJSON = C.CString(err.Error())
		return -1
	}
	encoded, err := encodeJSONString(resp)
	if err != nil {
		state.setFailure(err)
		*responseJSON = C.CString(err.Error())
		return -1
	}
	*responseJSON = C.CString(encoded)
	return 0
}

//export goIshStorageCallback
func goIshStorageCallback(requestJSON *C.char, responseJSON **C.char, userData unsafe.Pointer) (status C.int32_t) {
	var state *storageConnectorState
	defer func() {
		if recovered := recover(); recovered != nil {
			if responseJSON != nil {
				*responseJSON = C.CString(fmt.Sprintf(`{"error":%q}`, goCallbackPanic("storage", recovered).Error()))
			}
			status = -1
		}
	}()
	if responseJSON != nil {
		*responseJSON = nil
	}
	h := cgo.Handle(uintptr(userData))
	state = h.Value().(*storageConnectorState)
	var request struct {
		Method           string         `json:"method"`
		Arguments        map[string]any `json:"arguments"`
		Op               string         `json:"op"`
		Collection       string         `json:"collection"`
		Key              string         `json:"key"`
		Record           map[string]any `json:"record"`
		ExpectedRevision *uint64        `json:"expected_revision"`
		Filters          map[string]any `json:"filters"`
		OrderBy          *string        `json:"order_by"`
		Descending       bool           `json:"descending"`
		Limit            *uint64        `json:"limit"`
	}
	if err := json.Unmarshal([]byte(C.GoString(requestJSON)), &request); err != nil {
		*responseJSON = C.CString(fmt.Sprintf(`{"error":%q}`, err.Error()))
		return -1
	}
	connector := state.connector
	var result any
	var err error
	switch request.Op {
	case "workflow_adapter":
		switch request.Method {
		case "get_step_result":
			var row map[string]any
			row, err = state.workflowAdapter.GetStepResult(request.Arguments)
			if err == nil && row == nil {
				*responseJSON = C.CString("null")
				return 0
			}
			result = row
		case "claim_workflow_step":
			result, err = state.workflowAdapter.ClaimWorkflowStep(request.Arguments)
		case "save_step_result":
			err = state.workflowAdapter.SaveStepResult(request.Arguments)
		default:
			err = fmt.Errorf("unknown workflow persistence callback %q", request.Method)
		}
	case "get":
		var value map[string]any
		var found bool
		value, found, err = connector.Get(request.Collection, request.Key)
		if found {
			result = value
		} else {
			// encodeJSONString(nil) intentionally emits an object for other Go
			// APIs. StorageConnector.get uses JSON null to mean “not found”.
			*responseJSON = C.CString("null")
			return 0
		}
	case "put":
		err = connector.Put(request.Collection, request.Key, request.Record)
	case "put_if":
		var claimed bool
		claimed, err = connector.PutIf(request.Collection, request.Key, request.Record, request.ExpectedRevision)
		result = claimed
	case "query":
		var values []map[string]any
		values, err = queryStorageConnector(connector, request.Collection, request.Filters, request.OrderBy, request.Descending, request.Limit)
		result = values
	case "delete":
		var deleted bool
		deleted, err = connector.Delete(request.Collection, request.Key)
		result = deleted
	default:
		err = fmt.Errorf("unknown storage connector operation %q", request.Op)
	}
	if err != nil {
		*responseJSON = C.CString(fmt.Sprintf(`{"error":%q}`, err.Error()))
		return -1
	}
	encoded, err := encodeJSONString(result)
	if err != nil {
		*responseJSON = C.CString(fmt.Sprintf(`{"error":%q}`, err.Error()))
		return -1
	}
	*responseJSON = C.CString(encoded)
	return 0
}

//export goIshStorageCloseCallback
func goIshStorageCloseCallback(userData unsafe.Pointer) {
	defer func() { _ = recover() }()
	cgo.Handle(uintptr(userData)).Delete()
}

func encodeJSONString(v any) (string, error) {
	if v == nil {
		return "{}", nil
	}
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(v); err != nil {
		return "", err
	}
	return strings.TrimSuffix(buf.String(), "\n"), nil
}

func encodeJSONValue(v any) (string, error) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(v); err != nil {
		return "", err
	}
	return strings.TrimSuffix(buf.String(), "\n"), nil
}

func decodeJSONString(raw string, target any) error {
	dec := json.NewDecoder(strings.NewReader(raw))
	dec.UseNumber()
	return dec.Decode(target)
}

func encodeRaw(v any) (json.RawMessage, error) {
	s, err := encodeJSONValue(v)
	if err != nil {
		return nil, err
	}
	return json.RawMessage(s), nil
}
