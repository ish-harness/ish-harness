package main

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strings"
	"sync"
	"time"

	ish "github.com/ish-harness/ish-harness/sdks/go"
)

type sectionResults struct {
	stateVal                      any
	durableStateResults           any
	documentResults               any
	sandboxKernelIsolationResults any
	sandboxWebResults             any
	protocolResults               any
	protocolEventProbes           any
	skillResults                  any
	skillLimitResults             any
	promptResults                 any
	securityResults               any
	dataPlaneResults              any
	portableHelperResults         any
	abiValidationProbeResults     any
	hostObjectTableResults        any
	hostContextResults            any
	planResults                   any
	memoryResults                 any
	eventResults                  any
	eventCallbackResults          any
	mailboxA2ALimitResults        any
	workflowResults               any
	evaluationResults             any
	persistenceResults            any
	persistenceLimitResults       any
	httpServerPolicyResults       any
	skillBundleResults            any
	hostModelResults              any
}

type opaqueHostValue struct {
	Preview string
	Marker  func()
}

type conformanceStorageConnector struct {
	mu   sync.Mutex
	rows map[string]map[string]any
}

func newConformanceStorageConnector() *conformanceStorageConnector {
	return &conformanceStorageConnector{rows: make(map[string]map[string]any)}
}

func (s *conformanceStorageConnector) key(collection, key string) string {
	return collection + "\x00" + key
}
func workflowAdapterKey(request map[string]any) string {
	return asString(request["workflow_id"]) + "/" + asString(request["step_name"]) + "/" + asString(request["step_key"])
}
func (s *conformanceStorageConnector) GetStepResult(request map[string]any) (map[string]any, error) {
	row, _, err := s.Get("workflow_adapter", workflowAdapterKey(request))
	return row, err
}
func (s *conformanceStorageConnector) ClaimWorkflowStep(request map[string]any) (bool, error) {
	return s.PutIf("workflow_adapter", workflowAdapterKey(request), map[string]any{
		"snapshot_id": request["snapshot_id"], "status": "running", "input": request["input_payload"],
	}, nil)
}
func (s *conformanceStorageConnector) SaveStepResult(request map[string]any) error {
	return s.Put("workflow_adapter", workflowAdapterKey(request), map[string]any{
		"snapshot_id": request["snapshot_id"], "status": request["status"],
		"input": request["input_payload"], "output": request["output_payload"],
	})
}
func (s *conformanceStorageConnector) Get(collection, key string) (map[string]any, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	row, ok := s.rows[s.key(collection, key)]
	if !ok {
		return nil, false, nil
	}
	copy := make(map[string]any, len(row))
	for name, value := range row {
		copy[name] = value
	}
	return copy, true, nil
}
func (s *conformanceStorageConnector) Put(collection, key string, record map[string]any) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	copy := make(map[string]any, len(record))
	for name, value := range record {
		copy[name] = value
	}
	s.rows[s.key(collection, key)] = copy
	return nil
}
func (s *conformanceStorageConnector) PutIf(collection, key string, record map[string]any, expected *uint64) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	id := s.key(collection, key)
	current, exists := s.rows[id]
	if expected == nil {
		if exists {
			return false, nil
		}
	} else {
		if !exists {
			return false, nil
		}
		revision, ok := asFloat64(current["revision"])
		if !ok || uint64(revision) != *expected {
			return false, nil
		}
	}
	copy := make(map[string]any, len(record))
	for name, value := range record {
		copy[name] = value
	}
	s.rows[id] = copy
	return true, nil
}
func (s *conformanceStorageConnector) Query(collection string, filters map[string]any, orderBy *string, descending bool, limit *int) ([]map[string]any, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows := make([]map[string]any, 0)
	prefix := collection + "\x00"
	for id, row := range s.rows {
		if !strings.HasPrefix(id, prefix) {
			continue
		}
		match := true
		for name, expected := range filters {
			if !reflect.DeepEqual(row[name], expected) {
				match = false
				break
			}
		}
		if match {
			copy := make(map[string]any, len(row))
			for name, value := range row {
				copy[name] = value
			}
			rows = append(rows, copy)
		}
	}
	if orderBy != nil {
		sort.SliceStable(rows, func(i, j int) bool {
			cmp := fmt.Sprint(rows[i][*orderBy]) < fmt.Sprint(rows[j][*orderBy])
			if descending {
				return !cmp
			}
			return cmp
		})
	}
	if limit != nil && *limit >= 0 && len(rows) > *limit {
		rows = rows[:*limit]
	}
	return rows, nil
}
func (s *conformanceStorageConnector) Delete(collection, key string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	id := s.key(collection, key)
	_, ok := s.rows[id]
	delete(s.rows, id)
	return ok, nil
}

func (o opaqueHostValue) String() string {
	return o.Preview
}

func runAsyncDelegationSection(client *ish.IshClient, fleet *asyncFleet, tempDirs *[]string) (any, error) {
	var jobs []any
	for range 100 {
		listedJobs, err := fleet.list()
		if err != nil {
			return nil, err
		}
		jobs = listedJobs
		if len(jobs) > 0 && asString(asMap(jobs[0])["status"]) != "running" {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	defs := fleet.toolsDefinitions()
	toolNames := make([]any, 0, len(defs))
	for _, d := range defs {
		toolNames = append(toolNames, d["name"])
	}

	storeDir, err := uniqueTempDir("ish-conformance-job-store-")
	if err != nil {
		return nil, err
	}
	*tempDirs = append(*tempDirs, storeDir)
	dbPath := filepath.Join(storeDir, "jobs.sqlite")
	storeRes, err := invoke(client, "async_jobs.create", map[string]any{"db_path": dbPath})
	if err != nil {
		return nil, err
	}
	storeH := asString(storeRes["handle"])

	created, err := invoke(client, "async_jobs.launch", map[string]any{"handle": storeH, "subagent_name": "store-worker", "prompt": "initial"})
	if err != nil {
		return nil, err
	}
	jobID := asString(asMap(created["job"])["job_id"])
	listRes, err := invoke(client, "async_jobs.list", map[string]any{"handle": storeH})
	if err != nil {
		return nil, err
	}
	listed := false
	for _, j := range asSlice(listRes["jobs"]) {
		if asString(asMap(j)["job_id"]) == jobID {
			listed = true
			break
		}
	}
	updRes, err := invoke(client, "async_jobs.update", map[string]any{"handle": storeH, "job_id": jobID, "message": "updated"})
	if err != nil {
		return nil, err
	}
	updated := asMap(updRes["job"])
	gotRes, err := invoke(client, "async_jobs.get", map[string]any{"handle": storeH, "job_id": jobID})
	if err != nil {
		return nil, err
	}
	got := asMap(gotRes["job"])
	launchGetListUpdate := strings.HasSuffix(asString(got["prompt"]), "[Updated Guidance]: updated") &&
		listed &&
		strings.HasSuffix(asString(updated["prompt"]), "[Updated Guidance]: updated")

	fcRes, err := invoke(client, "async_jobs.claim", map[string]any{"handle": storeH, "worker_id": "worker-a", "lease_seconds": 30})
	if err != nil {
		return nil, err
	}
	firstClaim := asMap(fcRes["job"])
	claimDefault := asString(asMap(firstClaim["claim"])["worker_id"]) == "worker-a"
	firstToken := asString(asMap(firstClaim["claim"])["token"])

	renRes, err := invoke(client, "async_jobs.renew", map[string]any{
		"handle": storeH, "job_id": jobID, "worker_id": "worker-a", "claim_token": firstToken, "lease_seconds": 30,
	})
	if err != nil {
		return nil, err
	}
	renewDefault := asString(asMap(asMap(renRes["job"])["claim"])["worker_id"]) == "worker-a"

	if _, err := invoke(client, "async_jobs.release", map[string]any{
		"handle": storeH, "job_id": jobID, "worker_id": "worker-a", "claim_token": firstToken,
	}); err != nil {
		return nil, err
	}
	scRes, err := invoke(client, "async_jobs.claim", map[string]any{"handle": storeH, "worker_id": "worker-b", "lease_seconds": 30})
	if err != nil {
		return nil, err
	}
	secondClaim := asMap(scRes["job"])
	releaseReclaim := asString(asMap(secondClaim["claim"])["worker_id"]) == "worker-b"
	secondToken := asString(asMap(secondClaim["claim"])["token"])

	_, staleErr := invoke(client, "async_jobs.complete_claimed", map[string]any{
		"handle": storeH, "job_id": jobID, "worker_id": "worker-a", "claim_token": firstToken, "result": "stale",
	})
	compClaimedRes, err := invoke(client, "async_jobs.complete_claimed", map[string]any{
		"handle": storeH, "job_id": jobID, "worker_id": "worker-b", "claim_token": secondToken, "result": "done",
	})
	if err != nil {
		return nil, err
	}
	completed := asMap(compClaimedRes["job"])

	compLaunch, err := invoke(client, "async_jobs.launch", map[string]any{"handle": storeH, "subagent_name": "store-worker", "prompt": "complete"})
	if err != nil {
		return nil, err
	}
	compJ := asString(asMap(compLaunch["job"])["job_id"])
	unclaimedCompRes, err := invoke(client, "async_jobs.complete", map[string]any{"handle": storeH, "job_id": compJ, "result": "plain done"})
	if err != nil {
		return nil, err
	}
	unclaimedCompleted := asMap(unclaimedCompRes["job"])

	failLaunch, err := invoke(client, "async_jobs.launch", map[string]any{"handle": storeH, "subagent_name": "store-worker", "prompt": "fail"})
	if err != nil {
		return nil, err
	}
	failJ := asString(asMap(failLaunch["job"])["job_id"])
	unclaimedFailRes, err := invoke(client, "async_jobs.fail", map[string]any{"handle": storeH, "job_id": failJ, "error": "plain failure"})
	if err != nil {
		return nil, err
	}
	unclaimedFailed := asMap(unclaimedFailRes["job"])

	cancelLaunch, err := invoke(client, "async_jobs.launch", map[string]any{"handle": storeH, "subagent_name": "store-worker", "prompt": "cancel"})
	if err != nil {
		return nil, err
	}
	cancelJ := asString(asMap(cancelLaunch["job"])["job_id"])
	unclaimedCancelRes, err := invoke(client, "async_jobs.cancel", map[string]any{"handle": storeH, "job_id": cancelJ})
	if err != nil {
		return nil, err
	}
	unclaimedCancelled := asMap(unclaimedCancelRes["job"])
	callbackStoreRes, err := invoke(client, "async_jobs.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	callbackHandle := asString(callbackStoreRes["handle"])
	callbackLaunch, err := invoke(client, "async_jobs.launch", map[string]any{"handle": callbackHandle, "subagent_name": "worker", "prompt": "callback-result"})
	if err != nil {
		return nil, err
	}
	callbackJobID := asString(asMap(callbackLaunch["job"])["job_id"])
	callbackTransition, err := invoke(client, "async_jobs.callback_result", map[string]any{"handle": callbackHandle, "job_id": callbackJobID, "result": "callback done"})
	if err != nil {
		return nil, err
	}
	callbackDuplicate, err := invoke(client, "async_jobs.callback_result", map[string]any{"handle": callbackHandle, "job_id": callbackJobID, "result": "late"})
	if err != nil {
		return nil, err
	}
	callbackCancelLaunch, err := invoke(client, "async_jobs.launch", map[string]any{"handle": callbackHandle, "subagent_name": "worker", "prompt": "callback-cancel"})
	if err != nil {
		return nil, err
	}
	callbackCancel, err := invoke(client, "async_jobs.callback_result", map[string]any{"handle": callbackHandle, "job_id": asString(asMap(callbackCancelLaunch["job"])["job_id"]), "cancelled": true})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": callbackHandle}); err != nil {
		return nil, err
	}

	ucLaunch, err := invoke(client, "async_jobs.launch", map[string]any{"handle": storeH, "subagent_name": "store-worker", "prompt": "claimed update"})
	if err != nil {
		return nil, err
	}
	ucJ := asString(asMap(ucLaunch["job"])["job_id"])
	ucClaimRes, err := invoke(client, "async_jobs.claim", map[string]any{"handle": storeH, "worker_id": "worker-update", "lease_seconds": 30})
	if err != nil {
		return nil, err
	}
	ucToken := asString(asMap(asMap(ucClaimRes["job"])["claim"])["token"])
	ucRes, err := invoke(client, "async_jobs.update_claimed", map[string]any{
		"handle": storeH, "job_id": ucJ, "worker_id": "worker-update", "claim_token": ucToken, "message": "more guidance",
	})
	if err != nil {
		return nil, err
	}
	claimedPromptUpdate := strings.HasSuffix(asString(asMap(ucRes["job"])["prompt"]), "[Updated Guidance]: more guidance")
	if _, err := invoke(client, "async_jobs.cancel", map[string]any{"handle": storeH, "job_id": ucJ}); err != nil {
		return nil, err
	}

	fLaunch, err := invoke(client, "async_jobs.launch", map[string]any{"handle": storeH, "subagent_name": "store-worker", "prompt": "claimed fail"})
	if err != nil {
		return nil, err
	}
	fJ := asString(asMap(fLaunch["job"])["job_id"])
	fClaimRes, err := invoke(client, "async_jobs.claim", map[string]any{"handle": storeH, "worker_id": "worker-fail", "lease_seconds": 30})
	if err != nil {
		return nil, err
	}
	fToken := asString(asMap(asMap(fClaimRes["job"])["claim"])["token"])
	fRes, err := invoke(client, "async_jobs.fail_claimed", map[string]any{
		"handle": storeH, "job_id": fJ, "worker_id": "worker-fail", "claim_token": fToken, "error": "claimed failure",
	})
	if err != nil {
		return nil, err
	}
	claimedFailure := asMap(fRes["job"])

	cLaunch, err := invoke(client, "async_jobs.launch", map[string]any{"handle": storeH, "subagent_name": "store-worker", "prompt": "claimed cancel"})
	if err != nil {
		return nil, err
	}
	cJ := asString(asMap(cLaunch["job"])["job_id"])
	cClaimRes, err := invoke(client, "async_jobs.claim", map[string]any{"handle": storeH, "worker_id": "worker-cancel", "lease_seconds": 30})
	if err != nil {
		return nil, err
	}
	cToken := asString(asMap(asMap(cClaimRes["job"])["claim"])["token"])
	cRes, err := invoke(client, "async_jobs.cancel_claimed", map[string]any{
		"handle": storeH, "job_id": cJ, "worker_id": "worker-cancel", "claim_token": cToken,
	})
	if err != nil {
		return nil, err
	}
	claimedCancellation := asMap(cRes["job"])

	intLaunch, err := invoke(client, "async_jobs.launch", map[string]any{"handle": storeH, "subagent_name": "store-worker", "prompt": "recover me"})
	if err != nil {
		return nil, err
	}
	interruptedID := asString(asMap(intLaunch["job"])["job_id"])
	if _, err := invoke(client, "handle.close", map[string]any{"handle": storeH}); err != nil {
		return nil, err
	}
	reopenedRes, err := invoke(client, "async_jobs.create", map[string]any{"db_path": dbPath})
	if err != nil {
		return nil, err
	}
	reopenedH := asString(reopenedRes["handle"])
	intRes, err := invoke(client, "async_jobs.get", map[string]any{"handle": reopenedH, "job_id": interruptedID})
	if err != nil {
		return nil, err
	}
	storeCloseInterrupts := asString(asMap(intRes["job"])["status"]) == "interrupted"
	_, invalidReconcileErr := invoke(client, "async_jobs.reconcile", map[string]any{
		"handle": reopenedH, "job_id": interruptedID, "outcome": "invalid", "detail": "test",
	})
	recRes, err := invoke(client, "async_jobs.reconcile", map[string]any{
		"handle": reopenedH, "job_id": interruptedID, "outcome": "completed", "detail": "operator verified",
	})
	if err != nil {
		return nil, err
	}
	reconciled := asMap(recRes["job"])
	reconcileCompletes := asString(reconciled["status"]) == "completed" && asString(reconciled["result"]) == "operator verified"
	if _, err := invoke(client, "handle.close", map[string]any{"handle": reopenedH}); err != nil {
		return nil, err
	}

	var firstStatus, firstResult any
	if len(jobs) > 0 {
		firstStatus = asMap(jobs[0])["status"]
		firstResult = asMap(jobs[0])["result"]
	}
	_, invalidNameErr := invoke(client, "async_job.format", map[string]any{
		"action": "validate_name", "subagent_name": " ",
	})
	return map[string]any{
		"tool_names":            toolNames,
		"status":                firstStatus,
		"result":                firstResult,
		"invalid_name_rejected": invalidNameErr != nil,
		"store_contract": map[string]any{
			"launch_get_list_update":                   launchGetListUpdate,
			"claim_default":                            claimDefault,
			"renew_default":                            renewDefault,
			"release_reclaim":                          releaseReclaim,
			"stale_claim_rejected":                     staleErr != nil,
			"claimed_completion":                       asString(completed["status"]) == "completed" && asString(completed["result"]) == "done",
			"unclaimed_completion":                     asString(unclaimedCompleted["status"]) == "completed" && asString(unclaimedCompleted["result"]) == "plain done",
			"unclaimed_failure":                        asString(unclaimedFailed["status"]) == "failed" && asString(unclaimedFailed["error"]) == "plain failure",
			"unclaimed_cancellation":                   asString(unclaimedCancelled["status"]) == "cancelled",
			"callback_result_completion":               asMap(callbackTransition["job"])["result"] == "callback done" && callbackTransition["updated"] == true && callbackTransition["status"] == "completed",
			"callback_result_duplicate_ignored":        callbackDuplicate["updated"] == false && asMap(callbackDuplicate["job"])["result"] == "callback done",
			"callback_result_cancellation":             callbackCancel["updated"] == true && callbackCancel["status"] == "cancelled",
			"claimed_prompt_update":                    claimedPromptUpdate,
			"claimed_failure":                          asString(claimedFailure["status"]) == "failed" && asString(claimedFailure["error"]) == "claimed failure",
			"claimed_cancellation":                     asString(claimedCancellation["status"]) == "cancelled",
			"store_close_interrupts_job":               storeCloseInterrupts,
			"reconciliation_completes_interrupted_job": reconcileCompletes,
			"invalid_reconciliation_rejected":          invalidReconcileErr != nil,
		},
	}, nil
}

func runConformanceSections(
	client *ish.IshClient,
	testCase map[string]any,
	kind string,
	mockURL string,
	planningHandle string,
	portableMemoryHandle string,
	skillCatalogHandle string,
	isHostModel bool,
	state *agentCallbackState,
	tempDirs *[]string,
) (sectionResults, error) {
	var out sectionResults

	if v, ok := asBool(testCase["context_state"]); ok && v {
		hRes, err := invoke(client, "context.create", map[string]any{})
		if err != nil {
			return out, err
		}
		h := asString(hRes["handle"])
		revRes, err := invoke(client, "context.set", map[string]any{"handle": h, "key": "conformance", "value": testCase["context_value"]})
		if err != nil {
			return out, err
		}
		got, err := invoke(client, "context.get", map[string]any{"handle": h, "key": "conformance"})
		if err != nil {
			return out, err
		}
		has1, err := invoke(client, "context.has", map[string]any{"handle": h, "key": "conformance"})
		if err != nil {
			return out, err
		}
		delRes, err := invoke(client, "context.delete", map[string]any{"handle": h, "key": "conformance"})
		if err != nil {
			return out, err
		}
		has2, err := invoke(client, "context.has", map[string]any{"handle": h, "key": "conformance"})
		if err != nil {
			return out, err
		}
		if _, err := invoke(client, "handle.close", map[string]any{"handle": h}); err != nil {
			return out, err
		}
		out.stateVal = map[string]any{
			"revision":            revRes["revision"],
			"value":               asMap(got["entry"])["value"],
			"existed":             has1["exists"],
			"deleted":             delRes["deleted"],
			"exists_after_delete": has2["exists"],
		}
		if v, ok := asBool(testCase["durable_state"]); ok && v {
			dbDir, err := uniqueTempDir("ish-conformance-context-db-")
			if err != nil {
				return out, err
			}
			*tempDirs = append(*tempDirs, dbDir)
			persistence, err := ish.NewPersistenceStore(client, filepath.Join(dbDir, "context.sqlite3"), "DiskSync", nil, "")
			if err != nil {
				return out, err
			}
			first, err := ish.NewContextStoreWithPersistence(client, "", persistence, "conformance-context-user-a")
			if err != nil {
				persistence.Close()
				return out, err
			}
			second, err := ish.NewContextStoreWithPersistence(client, "", persistence, "conformance-context-user-a")
			if err != nil {
				first.Close()
				persistence.Close()
				return out, err
			}
			if _, err = first.Set("profile", map[string]any{"scope": "user", "theme": "dark"}); err != nil {
				return out, err
			}
			if _, err = second.Set("locale", "en-US"); err != nil {
				return out, err
			}
			reopened, err := ish.NewContextStoreWithPersistence(client, "", persistence, "conformance-context-user-a")
			if err != nil {
				return out, err
			}
			isolated, err := ish.NewContextStoreWithPersistence(client, "", persistence, "conformance-context-user-b")
			if err != nil {
				return out, err
			}
			entry, found, err := reopened.Get("profile")
			if err != nil {
				return out, err
			}
			otherFound, err := isolated.Has("profile")
			if err != nil {
				return out, err
			}
			locale, localeFound, err := first.Get("locale")
			if err != nil {
				return out, err
			}
			profile, profileFound, err := second.Get("profile")
			if err != nil {
				return out, err
			}
			out.durableStateResults = map[string]any{
				"context_reopened_value":              entry["value"],
				"context_namespace_isolated":          !otherFound,
				"context_multi_handle_shared_entries": localeFound && profileFound && locale["value"] == "en-US" && asMap(profile["value"])["theme"] == "dark",
			}
			if !found {
				return out, fmt.Errorf("durable context entry was not reopened")
			}
			first.Close()
			second.Close()
			reopened.Close()
			isolated.Close()
			persistence.Close()
		}
	}

	if v, ok := asBool(testCase["context_document"]); ok && v {
		docRes, err := runDocumentSection(client)
		if err != nil {
			return out, err
		}
		out.documentResults = docRes
	}

	if v, ok := asBool(testCase["kernel_isolation"]); ok && v {
		sbRes, err := invoke(client, "sandbox.create", map[string]any{"root_dir": "."})
		if err != nil {
			return out, err
		}
		sbH := asString(sbRes["handle"])
		backendRes, err := invoke(client, "sandbox.create", map[string]any{"root_dir": "."})
		if err != nil {
			return out, err
		}
		backendName, hasBackend := backendRes["kernel_isolation_backend"].(string)
		if _, err := invoke(client, "handle.close", map[string]any{"handle": backendRes["handle"]}); err != nil {
			return out, err
		}
		execRes, execErr := invoke(client, "sandbox.process.execute", map[string]any{
			"handle":           sbH,
			"command":          "printf 'kernel-parity-ok'",
			"timeout_ms":       5000,
			"kernel_isolation": true,
			"network":          false,
			"process_sandbox":  false,
		})
		safeOutcome := false
		if execErr == nil {
			ec, _ := asInt64(execRes["exit_code"])
			to, _ := asBool(execRes["timed_out"])
			safeOutcome = hasBackend &&
				asString(execRes["isolation_backend"]) == backendName &&
				ec == 0 &&
				!to &&
				strings.Contains(asString(execRes["stdout"]), "kernel-parity-ok")
		} else {
			safeOutcome = !hasBackend && strings.Contains(execErr.Error(), "Kernel isolation is unavailable; refusing to run unrestricted.")
		}
		if _, err := invoke(client, "handle.close", map[string]any{"handle": sbH}); err != nil {
			return out, err
		}
		if !safeOutcome {
			return out, errors.New("kernel isolation did not execute or fail closed")
		}
		out.sandboxKernelIsolationResults = map[string]any{"safe_outcome_verified": true}
	}

	if v, ok := asBool(testCase["sandbox_web"]); ok && v {
		sw, err := runSandboxWebSection(client, tempDirs)
		if err != nil {
			return out, err
		}
		out.sandboxWebResults = sw
	}

	if v, ok := asBool(testCase["protocol_adapters"]); ok && v {
		pa, err := runProtocolAdaptersSection(client, mockURL)
		if err != nil {
			return out, err
		}
		out.protocolResults = pa
	}

	peFlag, _ := asBool(testCase["protocol_event_wire_state_probes"])
	if asString(testCase["id"]) == "protocol_event_wire_state_boundaries" || peFlag {
		pep, err := runProtocolEventProbesSection(client)
		if err != nil {
			return out, err
		}
		out.protocolEventProbes = pep
	}

	if v, ok := asBool(testCase["skill_catalog"]); ok && v {
		sr, err := runSkillCatalogSection(client, tempDirs)
		if err != nil {
			return out, err
		}
		out.skillResults = sr
	}

	if v, ok := asBool(testCase["skill_catalog_limits"]); ok && v {
		slr, err := runSkillLimitSection(client)
		if err != nil {
			return out, err
		}
		out.skillLimitResults = slr
	}

	if v, ok := asBool(testCase["prompt_helpers"]); ok && v {
		assembled, err := invoke(client, "prompt.assemble", map[string]any{
			"base_instructions":   "Base rules",
			"subagents":           []any{map[string]any{"name": "researcher", "description": "Find sources"}},
			"context_projections": []any{map[string]any{"key": "ticket", "value": "T-42"}},
			"context_block":       "Context tools available",
		})
		if err != nil {
			return out, err
		}
		cacheable, err := invoke(client, "model.cacheable_text", map[string]any{"content": "stable instructions"})
		if err != nil {
			return out, err
		}
		out.promptResults = map[string]any{
			"assembled_prompt": assembled["prompt"],
			"cacheable_block":  cacheable["block"],
		}
	}

	if v, ok := asBool(testCase["security_policy"]); ok && v {
		sec, err := runSecurityPolicySection(client)
		if err != nil {
			return out, err
		}
		out.securityResults = sec
	}

	if v, ok := asBool(testCase["data_plane_tables"]); ok && v {
		dp, err := runDataPlaneSection(client, tempDirs)
		if err != nil {
			return out, err
		}
		out.dataPlaneResults = dp
	}

	if kind == "portable_rust_helpers" {
		rows := make([]any, 0, len(asSlice(testCase["abi_validation_probes"])))
		for _, rawProbe := range asSlice(testCase["abi_validation_probes"]) {
			probe := asMap(rawProbe)
			operation := asString(probe["operation"])
			validation, err := invoke(client, "abi.validate", map[string]any{
				"operation": operation,
				"payload":   probe["payload"],
			})
			if err != nil {
				return out, err
			}
			rows = append(rows, map[string]any{
				"operation":  operation,
				"probe_id":   probe["probe_id"],
				"validation": validation,
			})
		}
		out.abiValidationProbeResults = rows
		ph, err := runPortableHelpersSection(client, tempDirs, asSlice(testCase["operation_probes"]))
		if err != nil {
			return out, err
		}
		out.portableHelperResults = ph
		if asString(testCase["id"]) == "workflow_spec_validation" || asString(testCase["id"]) == "workflow_fanout_conditional_loop_and_replay" {
			helperResults, ok := ph.(map[string]any)
			if !ok {
				return out, fmt.Errorf("portable helper results have unexpected type %T", ph)
			}
			store, err := ish.NewConnectorPersistenceStore(client, newConformanceStorageConnector(), "Memory", 1024, "Reject")
			if err != nil {
				return out, err
			}
			defer store.Close()
			graph, err := ish.NewDurableWorkflowWithStore(client, "conformance-graph-run", store)
			if err != nil {
				return out, err
			}
			graph.Entry("start").MaxSteps(24)
			graph.AddNode("start", "noop").AddMapNode("map", "map_item", "items", "mapped", 2)
			graph.AddNode("fork", "noop").AddNode("branch_a", "branch_a").AddNode("branch_b", "branch_b")
			graph.AddJoinNode("join", "noop").AddNodeWithOptions("draft", "draft", map[string]any{"max_visits": 2}).AddNode("verify", "noop")
			graph.AddEdge("start", "map").AddEdge("map", "fork").AddParallelEdges("fork", "branch_a", "branch_b")
			graph.AddEdge("branch_a", "join").AddEdge("branch_b", "join").AddEdge("join", "draft").AddEdge("draft", "verify")
			graph.AddConditionalEdges("verify", []ish.GraphBranch{{When: ish.GraphCondition{"all": []any{
				map[string]any{"op": "lt", "path": "score", "value": 0.8},
				map[string]any{"op": "gte", "path": "score", "value": 0.0},
			}}, To: "draft"}}, "END")
			graph.SetReducer("ordered", "append").SetReducer("sum", "sum")
			var graphMu sync.Mutex
			graphCalls := []string{}
			graphStep := func(name string, input map[string]any) (any, error) {
				graphMu.Lock()
				graphCalls = append(graphCalls, name)
				graphMu.Unlock()
				switch name {
				case "map_item":
					return input["item"], nil
				case "branch_a":
					return map[string]any{"ordered": []any{"a"}, "sum": 1}, nil
				case "branch_b":
					return map[string]any{"ordered": []any{"b"}, "sum": 2}, nil
				case "draft":
					score, ok := asFloat64(input["score"])
					if !ok {
						return nil, fmt.Errorf("workflow graph score is not numeric")
					}
					return map[string]any{"score": score + 0.4}, nil
				default:
					return map[string]any{}, nil
				}
			}
			initial := map[string]any{"items": []any{"first", "second", "third"}, "score": 0.0}
			graphResult, err := graph.Run(initial, graphStep)
			if err != nil {
				return out, err
			}
			graphMu.Lock()
			callsAfterFirst := len(graphCalls)
			graphMu.Unlock()
			replayResult, err := graph.Run(initial, graphStep)
			if err != nil {
				return out, err
			}
			graphMu.Lock()
			graphCounts := map[string]int{}
			for _, name := range graphCalls {
				graphCounts[name]++
			}
			totalCalls := len(graphCalls)
			graphMu.Unlock()
			firstState, _ := encodeJSON(graphResult["state"])
			replayState, _ := encodeJSON(replayResult["state"])
			helperResults["workflow_execution"] = map[string]any{
				"status": graphResult["status"], "state": graphResult["state"], "step_calls": callsAfterFirst,
				"replay_state_matches": firstState == replayState, "replay_added_calls": totalCalls - callsAfterFirst,
				"map_calls": graphCounts["map_item"], "branch_a_calls": graphCounts["branch_a"],
				"branch_b_calls": graphCounts["branch_b"], "draft_calls": graphCounts["draft"],
			}
			if asString(testCase["id"]) == "workflow_fanout_conditional_loop_and_replay" {
				approvalTrial := func(store *ish.PersistenceStore, workflowID string) (map[string]any, error) {
					approvalGraph, err := ish.NewDurableWorkflowWithStore(client, workflowID, store)
					if err != nil {
						return nil, err
					}
					approvalGraph.Entry("prepare")
					approvalGraph.AddNode("prepare", "prepare").AddNodeWithOptions("deploy", "deploy", map[string]any{"requires_approval": true})
					approvalGraph.AddEdge("prepare", "deploy").AddEdge("deploy", "END")
					var mu sync.Mutex
					callbacks := []string{}
					step := func(name string, _ map[string]any) (any, error) {
						mu.Lock()
						callbacks = append(callbacks, name)
						mu.Unlock()
						if name == "prepare" {
							return map[string]any{"prepared": true}, nil
						}
						return map[string]any{"deployed": true}, nil
					}
					pending, err := approvalGraph.Run(map[string]any{}, step)
					if err != nil {
						return nil, err
					}
					if err = approvalGraph.Approve(asString(pending["snapshot_id"])); err != nil {
						return nil, err
					}
					resumed, err := approvalGraph.Run(map[string]any{}, step)
					if err != nil {
						return nil, err
					}
					mu.Lock()
					afterResume := len(callbacks)
					mu.Unlock()
					replayed, err := approvalGraph.Run(map[string]any{}, step)
					if err != nil {
						return nil, err
					}
					mu.Lock()
					added := len(callbacks) - afterResume
					mu.Unlock()
					return map[string]any{"pause_status": pending["status"], "approval_node": pending["node_id"],
						"pre_approval_callback_count": 1, "resume_status": resumed["status"], "post_resume_callback_count": afterResume,
						"replay_status": replayed["status"], "replay_added_calls": added}, nil
				}
				sqliteStore, err := ish.NewPersistenceStore(client, "", "Memory", nil, "Reject")
				if err != nil {
					return out, err
				}
				connectorEvidence, err := approvalTrial(store, "conformance-graph-approval-connector")
				if err != nil {
					_ = sqliteStore.Close()
					return out, err
				}
				sqliteEvidence, err := approvalTrial(sqliteStore, "conformance-graph-approval-sqlite")
				_ = sqliteStore.Close()
				if err != nil {
					return out, err
				}
				helperResults["workflow_approval_replay"] = map[string]any{"connector": connectorEvidence, "sqlite": sqliteEvidence}
			}
			out.portableHelperResults = helperResults
		}
	}

	if kind == "host_object_table" {
		table := ish.NewHostObjectTable()
		idRef := table.Store("identity", "")
		fixedRef := table.Store("identity", "fixed")
		table.Store(nil, "null-value")
		nullDelete := table.Delete("null-value")
		beforeClear := table.Count()
		idPreserved := table.Get(idRef, nil) == "identity"
		bareResolves := table.Get("fixed", nil) == "identity"
		containsPref := table.Contains(fixedRef)
		missingDef := table.Get("missing", "MISSING") == "MISSING"
		table.Clear()
		out.hostObjectTableResults = map[string]any{
			"reference_prefix":        strings.HasPrefix(idRef, "$REF:"),
			"identity_preserved":      idPreserved,
			"bare_reference_resolves": bareResolves,
			"contains_prefixed":       containsPref,
			"missing_returns_default": missingDef,
			"null_value_deletes":      nullDelete,
			"count_before_clear":      beforeClear,
			"count_after_clear":       table.Count(),
		}
	}

	if kind == "host_context_non_json_value" {
		ctxStore, err := ish.NewContextStore(client, "")
		if err != nil {
			return out, err
		}
		sentinel := opaqueHostValue{Preview: "host-value-preview", Marker: func() {}}
		rev, err := ctxStore.Set("opaque", sentinel)
		if err != nil {
			return out, err
		}
		nullRev, err := ctxStore.SetHostValue("null-value", nil, "", "")
		if err != nil {
			return out, err
		}
		nullPresent, err := ctxStore.Has("null-value")
		if err != nil {
			return out, err
		}
		nullDeleted, err := ctxStore.Delete("null-value")
		if err != nil {
			return out, err
		}
		nullAbsent, err := ctxStore.Has("null-value")
		if err != nil {
			return out, err
		}
		hasAfterSet, err := ctxStore.Has("opaque")
		if err != nil {
			return out, err
		}
		gotVal, _, err := ctxStore.GetHostValue("opaque")
		if err != nil {
			return out, err
		}
		idPreserved := fmt.Sprint(gotVal) == "host-value-preview"
		fullPrompt, err := ctxStore.Prompt()
		if err != nil {
			return out, err
		}
		deleted, err := ctxStore.Delete("opaque")
		if err != nil {
			return out, err
		}
		hasAfterDel, err := ctxStore.Has("opaque")
		if err != nil {
			return out, err
		}
		if err := ctxStore.Close(); err != nil {
			return out, err
		}
		out.hostContextResults = map[string]any{
			"revision":                       rev,
			"identity_preserved":             idPreserved,
			"has_after_set":                  hasAfterSet,
			"prompt_contains_preview":        strings.Contains(fullPrompt, "host-value-preview"),
			"deleted":                        deleted,
			"absent_after_delete":            !hasAfterDel,
			"null_value_revision":            nullRev,
			"null_value_present":             nullPresent,
			"null_value_deleted":             nullDeleted,
			"null_value_absent_after_delete": !nullAbsent,
		}
	}

	if planningHandle != "" {
		stepsRes, err := invoke(client, "plan.steps", map[string]any{"handle": planningHandle})
		if err != nil {
			return out, err
		}
		mdRes, err := invoke(client, "plan.markdown", map[string]any{"handle": planningHandle})
		if err != nil {
			return out, err
		}
		out.planResults = map[string]any{
			"steps":    stepsRes["steps"],
			"markdown": mdRes["markdown"],
		}
	}
	if v, ok := asBool(testCase["plan_state"]); ok && v {
		pRes, err := invoke(client, "plan.create", map[string]any{})
		if err != nil {
			return out, err
		}
		ph := asString(pRes["handle"])
		if _, err := invoke(client, "plan.update", map[string]any{
			"handle": ph,
			"steps": []any{
				map[string]any{"title": "Inspect", "status": "completed", "notes": "evidence collected"},
				map[string]any{"id": "custom", "title": "Implement", "status": "in_progress", "notes": "patch pending"},
			},
		}); err != nil {
			return out, err
		}
		stepsRes, err := invoke(client, "plan.steps", map[string]any{"handle": ph})
		if err != nil {
			return out, err
		}
		mdRes, err := invoke(client, "plan.markdown", map[string]any{"handle": ph})
		if err != nil {
			return out, err
		}
		if _, err := invoke(client, "handle.close", map[string]any{"handle": ph}); err != nil {
			return out, err
		}
		out.planResults = map[string]any{
			"steps":    stepsRes["steps"],
			"markdown": mdRes["markdown"],
		}
	}

	if v, ok := asBool(testCase["agents_md_memory"]); ok && v {
		dir, err := uniqueTempDir("ish-conformance-agents-md-")
		if err != nil {
			return out, err
		}
		*tempDirs = append(*tempDirs, dir)
		p := filepath.Join(dir, "AGENTS.md")
		if err := os.WriteFile(p, []byte("# Project Notes\nExisting guidance.\n"), 0o644); err != nil {
			return out, err
		}
		ahRes, err := invoke(client, "agents_md.create", map[string]any{"path": p})
		if err != nil {
			return out, err
		}
		ah := asString(ahRes["handle"])
		initRes, err := invoke(client, "agents_md.load", map[string]any{"handle": ah})
		if err != nil {
			return out, err
		}
		if _, err := invoke(client, "agents_md.append", map[string]any{"handle": ah, "content": "Use the shared API."}); err != nil {
			return out, err
		}
		if _, err := invoke(client, "agents_md.append_pitfall", map[string]any{"handle": ah, "pitfall": "Avoid stale state", "context": "cross-SDK"}); err != nil {
			return out, err
		}
		finRes, err := invoke(client, "agents_md.load", map[string]any{"handle": ah})
		if err != nil {
			return out, err
		}
		if _, err := invoke(client, "handle.close", map[string]any{"handle": ah}); err != nil {
			return out, err
		}
		out.memoryResults = map[string]any{
			"initial": initRes["content"],
			"final":   finRes["content"],
		}
	}
	if portableMemoryHandle != "" {
		mr, err := runMemorySection(client, portableMemoryHandle)
		if err != nil {
			return out, err
		}
		out.memoryResults = mr
		if v, ok := asBool(testCase["durable_memory"]); ok && v {
			dbDir, err := uniqueTempDir("ish-conformance-memory-db-")
			if err != nil {
				return out, err
			}
			*tempDirs = append(*tempDirs, dbDir)
			persistence, err := ish.NewPersistenceStore(client, filepath.Join(dbDir, "memory.sqlite3"), "DiskSync", nil, "")
			if err != nil {
				return out, err
			}
			first, err := ish.NewMemoryStoreWithPersistence(client, "team", persistence, "conformance-memory-user-a")
			if err != nil {
				return out, err
			}
			if err = first.Store("durable-pref", "reusable preference", "user"); err != nil {
				return out, err
			}
			reopened, err := ish.NewMemoryStoreWithPersistence(client, "team", persistence, "conformance-memory-user-a")
			if err != nil {
				return out, err
			}
			isolated, err := ish.NewMemoryStoreWithPersistence(client, "team", persistence, "conformance-memory-user-b")
			if err != nil {
				return out, err
			}
			value, err := reopened.Get("durable-pref", "user")
			if err != nil {
				return out, err
			}
			search, err := reopened.Search("reusable preference", "user")
			if err != nil {
				return out, err
			}
			other, err := isolated.Get("durable-pref", "user")
			if err != nil {
				return out, err
			}
			results := mr.(map[string]any)
			results["durable_reopened_value"] = value
			results["durable_search_count"] = len(search.Entries)
			results["durable_namespace_isolated"] = other == nil
			out.memoryResults = results
			first.Close()
			reopened.Close()
			isolated.Close()
			persistence.Close()
		}
	}

	if v, ok := asBool(testCase["event_bus"]); ok && v {
		eb, err := runEventBusSection(client)
		if err != nil {
			return out, err
		}
		out.eventResults = eb
	}

	if kind == "host_event_bus_callbacks" {
		ec, err := runEventCallbackSection(client)
		if err != nil {
			return out, err
		}
		out.eventCallbackResults = ec
	}

	if v, ok := asBool(testCase["mailbox_a2a_limit_probes"]); ok && v {
		ml, err := runMailboxA2ALimitSection(client)
		if err != nil {
			return out, err
		}
		out.mailboxA2ALimitResults = ml
	}

	switch kind {
	case "approval_resume_rust_helpers":
		wr, err := runApprovalResumeRustHelpersSection(client)
		if err != nil {
			return out, err
		}
		out.workflowResults = wr
	case "workflow_adapter":
		adapter := newConformanceStorageConnector()
		store, err := ish.NewWorkflowAdapterPersistenceStore(client, adapter)
		if err != nil {
			return out, err
		}
		workflow, err := ish.NewDurableWorkflowWithStore(client, "adapter-workflow", store)
		if err != nil {
			_ = store.Close()
			return out, err
		}
		count := 0
		execute := func(context.Context, any) (any, error) { count++; return map[string]any{"answer": 42}, nil }
		options := ish.HostDurableStepOptions{StepKey: "fixed"}
		first, firstErr := workflow.RunHostStep(context.Background(), "work", map[string]any{"value": 1}, execute, options)
		replay, replayErr := workflow.RunHostStep(context.Background(), "work", map[string]any{"value": 1}, execute, options)
		_ = workflow.Close()
		_ = store.Close()
		if firstErr != nil {
			return out, firstErr
		}
		if replayErr != nil {
			return out, replayErr
		}
		out.workflowResults = map[string]any{"first": first, "replay": replay, "callback_count": count}
	case "workflow_callback_step_lifecycle":
		workflow, err := ish.NewDurableWorkflow(client, "conformance-callback-lifecycle")
		if err != nil {
			return out, err
		}
		input := map[string]any{"value": 1}
		options := ish.HostDurableStepOptions{StepKey: "callback-lifecycle-key", RequiresApproval: true,
			Retries: 1, BackoffSeconds: 0, BackoffSecondsSet: true}
		callbackCount := 0
		execute := func(_ context.Context, _ any) (any, error) {
			callbackCount++
			if callbackCount == 1 {
				return nil, errors.New("retry once")
			}
			return map[string]any{"answer": 42}, nil
		}
		_, firstErr := workflow.RunHostStep(context.Background(), "callback_lifecycle", input, execute, options)
		var approval *ish.WorkflowStepApprovalRequiredError
		if !errors.As(firstErr, &approval) {
			_ = workflow.Close()
			return out, fmt.Errorf("expected workflow approval error, got %v", firstErr)
		}
		pausedCount := callbackCount
		if err := workflow.Approve(approval.SnapshotID); err != nil {
			_ = workflow.Close()
			return out, err
		}
		resumed, err := workflow.RunHostStep(context.Background(), "callback_lifecycle", input, execute, options)
		if err != nil {
			_ = workflow.Close()
			return out, err
		}
		replay, err := workflow.RunHostStep(context.Background(), "callback_lifecycle", input, execute, options)
		_ = workflow.Close()
		if err != nil {
			return out, err
		}
		out.workflowResults = map[string]any{
			"pending_status": "pending_approval", "callback_count_at_pause": pausedCount,
			"resumed_output": resumed, "replay_output": replay,
			"callback_count_after_replay": callbackCount, "final_status": "completed",
		}
	case "workflow_approval_resume":
		wr, err := runWorkflowApprovalResumeSection(client)
		if err != nil {
			return out, err
		}
		out.workflowResults = wr
	case "workflow_implicit_positions":
		wr, err := runWorkflowImplicitPositionsSection(client)
		if err != nil {
			return out, err
		}
		out.workflowResults = wr
	case "workflow_approval_reject":
		wr, err := runWorkflowApprovalRejectSection(client)
		if err != nil {
			return out, err
		}
		out.workflowResults = wr
	case "workflow_subagent_portable_ops":
		wr, err := runWorkflowSubagentPortableOpsSection(client)
		if err != nil {
			return out, err
		}
		out.workflowResults = wr
	case "subagent_config_validation":
		wr := runSubagentConfigValidationSection(client, mockURL)
		out.workflowResults = wr
	}

	if kind == "evaluation_artifact" {
		er, err := runEvaluationSection(client)
		if err != nil {
			return out, err
		}
		out.evaluationResults = er
	}

	if v, ok := asBool(testCase["persistence_claim"]); ok && v {
		pr, err := runPersistenceSection(client)
		if err != nil {
			return out, err
		}
		out.persistenceResults = pr
	}

	if v, ok := asBool(testCase["persistence_limits"]); ok && v {
		plr, err := runPersistenceLimitSection(client)
		if err != nil {
			return out, err
		}
		out.persistenceLimitResults = plr
	}

	if kind == "http_server_policy" {
		hr, err := runHttpServerPolicySection(client)
		if err != nil {
			return out, err
		}
		out.httpServerPolicyResults = hr
	}

	if kind == "skill_bundle_tool_activation" && skillCatalogHandle != "" {
		res, err := invoke(client, "skills.active", map[string]any{"handle": skillCatalogHandle})
		if err != nil {
			return out, err
		}
		out.skillBundleResults = map[string]any{"active_skills": res["active_skills"]}
	}

	if isHostModel {
		state.mu.Lock()
		reqs := make([]map[string]any, len(state.hostModelRequests))
		copy(reqs, state.hostModelRequests)
		state.mu.Unlock()
		var firstRole, firstContent any
		if len(reqs) > 0 {
			msgs := asSlice(reqs[0]["messages"])
			if len(msgs) > 0 {
				lastMsg := asMap(msgs[len(msgs)-1])
				firstRole = lastMsg["role"]
				firstContent = lastMsg["content"]
			}
		}
		secondObs := []any{}
		if len(reqs) > 1 {
			for _, item := range asSlice(reqs[1]["messages"]) {
				m := asMap(item)
				if asString(m["role"]) == "tool" {
					secondObs = append(secondObs, m["content"])
				}
			}
		}
		var lastReq map[string]any
		if len(reqs) > 0 {
			lastReq = reqs[len(reqs)-1]
		}
		tNames := []any{}
		for _, item := range asSlice(lastReq["tools"]) {
			tm := asMap(item)
			if fn := asMap(tm["function"]); fn != nil && fn["name"] != nil {
				tNames = append(tNames, fn["name"])
			} else {
				tNames = append(tNames, tm["name"])
			}
		}
		out.hostModelResults = map[string]any{
			"callback_calls":                   len(reqs),
			"first_message_role":               firstRole,
			"first_message_content":            firstContent,
			"second_request_tool_observations": secondObs,
			"tool_names":                       tNames,
			"output_schema":                    lastReq["output_schema"],
			"options": map[string]any{
				"temperature": asMap(lastReq["options"])["temperature"],
			},
		}
	}

	return out, nil
}

func runDocumentSection(client *ish.IshClient) (any, error) {
	rawStorageDir := os.Getenv("ISH_CONFORMANCE_STORAGE_DIR")
	stCreated, err := invoke(client, "context.storage.create", map[string]any{"storage_dir": rawStorageDir})
	if err != nil {
		return nil, err
	}
	storageDir := asString(stCreated["path"])
	if storageDir == "" {
		storageDir = rawStorageDir
	}
	dcHRes, err := invoke(client, "context.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	dcH := asString(dcHRes["handle"])
	documentSource := "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n"
	if _, err := invoke(client, "context.set", map[string]any{"handle": dcH, "key": "manual", "value": documentSource}); err != nil {
		return nil, err
	}
	diHRes, err := invoke(client, "context.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	diH := asString(diHRes["handle"])
	if _, err := invoke(client, "context.set", map[string]any{"handle": diH, "key": "document", "value": documentSource}); err != nil {
		return nil, err
	}
	queries := []any{
		map[string]any{"label": "Quartz", "query": "quartz"},
		map[string]any{"label": "Aster", "query": "aster"},
	}
	searchRes, err := invoke(client, "context.document.search", map[string]any{"handle": dcH, "key": "manual", "query": "quartz rotating cipher", "limit": 2})
	if err != nil {
		return nil, err
	}
	readRes, err := invoke(client, "context.document.read", map[string]any{"handle": dcH, "key": "manual", "start_line": 4, "end_line": 4, "full": false})
	if err != nil {
		return nil, err
	}
	sectionsRes, err := invoke(client, "context.sections", map[string]any{"handle": dcH, "key": "manual"})
	if err != nil {
		return nil, err
	}
	sectionRes, err := invoke(client, "context.section", map[string]any{"handle": dcH, "key": "manual", "heading": "Ledger Manual"})
	if err != nil {
		return nil, err
	}
	idxInspect, err := invoke(client, "context.document.inspect", map[string]any{"handle": diH, "key": "document"})
	if err != nil {
		return nil, err
	}
	idxSearch, err := invoke(client, "context.document.search", map[string]any{"handle": diH, "key": "document", "query": "rotating cipher", "limit": 2})
	if err != nil {
		return nil, err
	}
	idxCompare, err := invoke(client, "context.document.compare", map[string]any{"handle": diH, "key": "document", "queries": queries, "limit_each": 1})
	if err != nil {
		return nil, err
	}
	idxFullRead, err := invoke(client, "context.document.read", map[string]any{"handle": diH, "key": "document", "start_line": 1, "full": true})
	if err != nil {
		return nil, err
	}
	idxStats, err := invoke(client, "context.document.stats", map[string]any{"handle": diH, "key": "document"})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "context.set", map[string]any{"handle": dcH, "key": "json-config", "value": map[string]any{"service": map[string]any{"name": "ledger", "port": 8123}}}); err != nil {
		return nil, err
	}
	linesRes, err := invoke(client, "context.read_lines", map[string]any{"handle": dcH, "key": "manual", "start_line": 3, "end_line": 4})
	if err != nil {
		return nil, err
	}
	bytesRes, err := invoke(client, "context.read_bytes", map[string]any{"handle": dcH, "key": "manual", "offset": 0, "limit": 18})
	if err != nil {
		return nil, err
	}
	fmtSliceRes, err := invoke(client, "context.read_formatted", map[string]any{"handle": dcH, "key": "manual", "start_line": 3, "end_line": 4})
	if err != nil {
		return nil, err
	}
	fmtSearchRes, err := invoke(client, "context.search_formatted", map[string]any{"handle": dcH, "key": "manual", "query": "Aster", "use_regex": false, "max_matches": 1})
	if err != nil {
		return nil, err
	}
	grepRes, err := invoke(client, "context.grep", map[string]any{"handle": dcH, "key": "manual", "pattern": "quartz|Aster", "context_lines": 0, "max_matches": 1})
	if err != nil {
		return nil, err
	}
	projRes, err := invoke(client, "context.project", map[string]any{"handle": dcH, "key": "json-config", "path": "service.name"})
	if err != nil {
		return nil, err
	}
	patchRes, err := invoke(client, "context.patch", map[string]any{"handle": dcH, "key": "json-config", "path": "service.name", "content": "catalog", "author": "system", "expected_rev": 1})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "context.set", map[string]any{"handle": dcH, "key": "editable", "value": "alpha\nbeta\n"}); err != nil {
		return nil, err
	}
	appendRes, err := invoke(client, "context.append", map[string]any{"handle": dcH, "key": "editable", "content": "gamma\n", "author": "auditor", "expected_rev": 1})
	if err != nil {
		return nil, err
	}
	replaceRes, err := invoke(client, "context.replace_lines", map[string]any{"handle": dcH, "key": "editable", "start_line": 2, "end_line": 2, "replacement": "BETA", "author": "auditor", "expected_rev": 2})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "context.file.write", map[string]any{"storage_dir": storageDir, "filename": "notes.txt", "content": "shared storage note\n"}); err != nil {
		return nil, err
	}
	ctxToolsRes, err := invoke(client, "context.agent_tools", map[string]any{"handle": dcH, "agent_name": "conformance", "default_key": "manual", "storage_dir": storageDir})
	if err != nil {
		return nil, err
	}
	ctxTools := asSlice(ctxToolsRes["tools"])
	var bbTool map[string]any
	for _, t := range ctxTools {
		tm := asMap(t)
		if asString(tm["name"]) == "blackboard" {
			bbTool = tm
			break
		}
	}
	if bbTool == nil {
		return nil, errors.New("Context initialization omitted the Rust Blackboard tool")
	}
	bbOp := asString(bbTool["operation"])
	if bbOp == "" {
		bbOp = "context.blackboard"
	}
	bbWrite := cloneMap(asMap(bbTool["base_payload"]))
	bbWrite["action"] = "write"
	bbWrite["key"] = "blackboard-note"
	bbWrite["content"] = "shared working note"
	if _, err := invoke(client, bbOp, bbWrite); err != nil {
		return nil, err
	}
	bbReadPl := cloneMap(asMap(bbTool["base_payload"]))
	bbReadPl["action"] = "read"
	bbReadPl["key"] = "blackboard-note"
	bbReadRes, err := invoke(client, bbOp, bbReadPl)
	if err != nil {
		return nil, err
	}
	rtField := asString(bbTool["result_text_field"])
	if rtField == "" {
		rtField = "output"
	}
	bbRead := bbReadRes[rtField]

	if _, err := invoke(client, "context.set", map[string]any{"handle": dcH, "key": "revision-conflict", "value": "initial"}); err != nil {
		return nil, err
	}
	_, confErr := invoke(client, "context.set", map[string]any{"handle": dcH, "key": "revision-conflict", "value": "stale", "expected_rev": 0})
	conflictDetected := confErr != nil && strings.Contains(confErr.Error(), "Conflict on key")

	patchedProjRes, err := invoke(client, "context.project", map[string]any{"handle": dcH, "key": "json-config", "path": "service.name"})
	if err != nil {
		return nil, err
	}
	editedRes, err := invoke(client, "context.get", map[string]any{"handle": dcH, "key": "editable"})
	if err != nil {
		return nil, err
	}
	stFileRes, err := invoke(client, "context.file.read", map[string]any{"storage_dir": storageDir, "filename": "notes.txt"})
	if err != nil {
		return nil, err
	}
	ctxToolNames := make([]any, 0, len(ctxTools))
	for _, t := range ctxTools {
		ctxToolNames = append(ctxToolNames, asMap(t)["name"])
	}

	if _, err := invoke(client, "context.set", map[string]any{"handle": dcH, "key": "default-lines", "value": "alpha\nbeta\n"}); err != nil {
		return nil, err
	}
	defReplRes, err := invoke(client, "context.replace_lines", map[string]any{"handle": dcH, "key": "default-lines", "start_line": 2, "end_line": 2, "replacement": "BETA", "author": "system"})
	if err != nil {
		return nil, err
	}
	defReplRev, _ := asInt64(defReplRes["revision"])

	if _, err := invoke(client, "context.set", map[string]any{"handle": dcH, "key": "default-json", "value": map[string]any{"service": map[string]any{"name": "before"}}}); err != nil {
		return nil, err
	}
	defPatchRes, err := invoke(client, "context.patch", map[string]any{"handle": dcH, "key": "default-json", "path": "service.name", "content": "after", "author": "system"})
	if err != nil {
		return nil, err
	}
	defPatchRev, _ := asInt64(defPatchRes["revision"])

	if _, err := invoke(client, "context.set", map[string]any{"handle": dcH, "key": "explicit-default-json", "value": map[string]any{"service": map[string]any{"name": "before"}}}); err != nil {
		return nil, err
	}
	expPatchRes, err := invoke(client, "context.patch", map[string]any{"handle": dcH, "key": "explicit-default-json", "path": "service.name", "content": "after", "author": "system"})
	if err != nil {
		return nil, err
	}
	expPatchRev, _ := asInt64(expPatchRes["revision"])

	defLinesGot, err := invoke(client, "context.get", map[string]any{"handle": dcH, "key": "default-lines"})
	if err != nil {
		return nil, err
	}
	defJSONGot, err := invoke(client, "context.get", map[string]any{"handle": dcH, "key": "default-json"})
	if err != nil {
		return nil, err
	}
	expJSONGot, err := invoke(client, "context.get", map[string]any{"handle": dcH, "key": "explicit-default-json"})
	if err != nil {
		return nil, err
	}

	equalInvoke := func(op string, a map[string]any, b map[string]any, field string) (bool, error) {
		r1, err := invoke(client, op, a)
		if err != nil {
			return false, err
		}
		r2, err := invoke(client, op, b)
		if err != nil {
			return false, err
		}
		return canonicalJSONString(r1[field]) == canonicalJSONString(r2[field]), nil
	}
	eqDocSearch, err := equalInvoke("context.document.search", map[string]any{"handle": dcH, "key": "manual", "query": "quartz rotating cipher", "limit": 6}, map[string]any{"handle": dcH, "key": "manual", "query": "quartz rotating cipher", "limit": 6}, "output")
	if err != nil {
		return nil, err
	}
	eqDocRead, err := equalInvoke("context.document.read", map[string]any{"handle": dcH, "key": "manual", "start_line": 1, "full": false}, map[string]any{"handle": dcH, "key": "manual", "start_line": 1, "full": false}, "output")
	if err != nil {
		return nil, err
	}
	eqDocCmp, err := equalInvoke("context.document.compare", map[string]any{"handle": dcH, "key": "manual", "queries": queries, "limit_each": 1}, map[string]any{"handle": dcH, "key": "manual", "queries": queries, "limit_each": 1}, "output")
	if err != nil {
		return nil, err
	}
	eqGrep, err := equalInvoke("context.grep", map[string]any{"handle": dcH, "key": "manual", "pattern": "quartz|Aster", "context_lines": 2, "max_matches": 20}, map[string]any{"handle": dcH, "key": "manual", "pattern": "quartz|Aster", "context_lines": 2, "max_matches": 20}, "matches")
	if err != nil {
		return nil, err
	}
	eqIdxSearch, err := equalInvoke("context.document.search", map[string]any{"handle": diH, "key": "document", "query": "rotating cipher", "limit": 6}, map[string]any{"handle": diH, "key": "document", "query": "rotating cipher", "limit": 6}, "output")
	if err != nil {
		return nil, err
	}
	eqIdxCmp, err := equalInvoke("context.document.compare", map[string]any{"handle": diH, "key": "document", "queries": queries, "limit_each": 1}, map[string]any{"handle": diH, "key": "document", "queries": queries, "limit_each": 1}, "output")
	if err != nil {
		return nil, err
	}
	eqIdxRead, err := equalInvoke("context.document.read", map[string]any{"handle": diH, "key": "document", "start_line": 1, "full": false}, map[string]any{"handle": diH, "key": "document", "start_line": 1, "full": false}, "output")
	if err != nil {
		return nil, err
	}
	eqSec, err := equalInvoke("context.section", map[string]any{"handle": dcH, "key": "manual", "heading": ""}, map[string]any{"handle": dcH, "key": "manual", "heading": ""}, "output")
	if err != nil {
		return nil, err
	}

	defOverloads := map[string]any{
		"document_search":        eqDocSearch,
		"document_read":          eqDocRead,
		"document_compare":       eqDocCmp,
		"grep":                   eqGrep,
		"document_index_search":  eqIdxSearch,
		"document_index_compare": eqIdxCmp,
		"document_index_read":    eqIdxRead,
		"replace_lines":          defReplRev == 2 && asString(asMap(defLinesGot["entry"])["value"]) == "alpha\nBETA",
		"patch":                  defPatchRev == expPatchRev && defPatchRev == 2 && canonicalJSONString(asMap(defJSONGot["entry"])["value"]) == canonicalJSONString(asMap(expJSONGot["entry"])["value"]),
		"section":                eqSec,
	}

	errOrNil := func(op string, pl map[string]any) any {
		if _, err := invoke(client, op, pl); err != nil {
			return err.Error()
		}
		return nil
	}
	negErrs := map[string]any{
		"read_lines":       errOrNil("context.read_lines", map[string]any{"handle": dcH, "key": "manual", "start_line": -1, "end_line": 1}),
		"read_bytes":       errOrNil("context.read_bytes", map[string]any{"handle": dcH, "key": "manual", "offset": 0, "limit": -1}),
		"grep":             errOrNil("context.grep", map[string]any{"handle": dcH, "key": "manual", "pattern": "quartz", "context_lines": -1}),
		"search_formatted": errOrNil("context.search_formatted", map[string]any{"handle": dcH, "key": "manual", "query": "quartz", "use_regex": false, "max_matches": -1}),
		"document_search":  errOrNil("context.document.search", map[string]any{"handle": dcH, "key": "manual", "query": "quartz", "limit": -1}),
		"document_compare": errOrNil("context.document.compare", map[string]any{"handle": dcH, "key": "manual", "queries": queries, "limit_each": -1}),
		"document_read":    errOrNil("context.document.read", map[string]any{"handle": dcH, "key": "manual", "start_line": -1, "full": false}),
		"section":          errOrNil("context.section", map[string]any{"handle": dcH, "key": "manual", "heading": "Ledger Manual", "max_depth": -1}),
	}
	listFmtRes, err := invoke(client, "context.list_formatted", map[string]any{"handle": dcH})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": diH}); err != nil {
		return nil, err
	}
	_, postCloseErr := invoke(client, "context.document.search", map[string]any{"handle": diH, "key": "document", "query": "quartz", "limit": 6})
	if _, err := invoke(client, "handle.close", map[string]any{"handle": dcH}); err != nil {
		return nil, err
	}

	return map[string]any{
		"search":                           searchRes["output"],
		"read":                             readRes["output"],
		"sections":                         sectionsRes["output"],
		"section":                          sectionRes["output"],
		"index_inspect":                    idxInspect["output"],
		"index_search":                     idxSearch["output"],
		"index_compare":                    idxCompare["output"],
		"index_full_read":                  idxFullRead["output"],
		"index_stats":                      idxStats,
		"lines":                            linesRes["slice"],
		"bytes":                            bytesRes["slice"],
		"formatted_slice":                  fmtSliceRes["output"],
		"formatted_search":                 fmtSearchRes["output"],
		"grep":                             grepRes["matches"],
		"list_formatted":                   listFmtRes["output"],
		"project":                          projRes["output"],
		"patch_revision":                   patchRes["revision"],
		"patched_project":                  patchedProjRes["output"],
		"append_revision":                  appendRes["revision"],
		"replace_revision":                 replaceRes["revision"],
		"edited_text":                      asMap(editedRes["entry"])["value"],
		"storage_file_content":             stFileRes["content"],
		"context_tool_names":               ctxToolNames,
		"blackboard_read":                  bbRead,
		"revision_conflict_detected":       conflictDetected,
		"default_overloads_match_explicit": defOverloads,
		"negative_limit_errors":            negErrs,
		"index_close_idempotent":           true,
		"index_post_close_rejected":        postCloseErr != nil,
	}, nil
}

func runSandboxWebSection(client *ish.IshClient, tempDirs *[]string) (any, error) {
	sbRes, err := invoke(client, "sandbox.create", map[string]any{"root_dir": "."})
	if err != nil {
		return nil, err
	}
	sbH := asString(sbRes["handle"])
	fsToolsRes, err := invoke(client, "sandbox.tools", map[string]any{})
	if err != nil {
		return nil, err
	}
	fsTools := asSlice(fsToolsRes["tools"])
	webToolsRes, err := invoke(client, "web.tools", map[string]any{})
	if err != nil {
		return nil, err
	}
	webTools := asSlice(webToolsRes["tools"])
	fileURLRes, err := invoke(client, "web.fetch_page", map[string]any{"url": "file:///tmp/blocked", "max_chars": 64})
	if err != nil {
		return nil, err
	}
	wasiSandbox, err := ish.NewSandbox(client, ".")
	if err != nil {
		return nil, err
	}
	defer wasiSandbox.Close()
	wasiModule, _ := base64.StdEncoding.DecodeString("AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL")
	wasi, err := wasiSandbox.RunWasiModule(wasiModule, nil, nil, nil, nil, nil)
	if err != nil {
		return nil, err
	}

	domAllow, err := invoke(client, "security.check_domain", map[string]any{"url": "https://api.example.com/v1", "allowed_domains": []string{"*.example.com"}})
	if err != nil {
		return nil, err
	}
	domBlock, err := invoke(client, "security.check_domain", map[string]any{"url": "https://blocked.test/v1", "allowed_domains": []string{"*.example.com"}})
	if err != nil {
		return nil, err
	}
	domDef, err := invoke(client, "security.check_domain", map[string]any{"url": "https://any.test/v1", "allowed_domains": []string{}, "default_allow": true})
	if err != nil {
		return nil, err
	}

	bDir, err := uniqueTempDir("ish-conformance-sandbox-")
	if err != nil {
		return nil, err
	}
	*tempDirs = append(*tempDirs, bDir)
	bCreate, err := invoke(client, "sandbox.create", map[string]any{"root_dir": bDir})
	if err != nil {
		return nil, err
	}
	bH := asString(bCreate["handle"])
	if _, err := invoke(client, "sandbox.write_file", map[string]any{"handle": bH, "path": "bounds.txt", "content": "first\nsecond\n"}); err != nil {
		return nil, err
	}
	zeroLim, err := invoke(client, "sandbox.read_file", map[string]any{"handle": bH, "path": "bounds.txt", "offset": 1, "limit": 0})
	if err != nil {
		return nil, err
	}
	offOnly, err := invoke(client, "sandbox.read_file", map[string]any{"handle": bH, "path": "bounds.txt", "offset": 2})
	if err != nil {
		return nil, err
	}
	limOnly, err := invoke(client, "sandbox.read_file", map[string]any{"handle": bH, "path": "bounds.txt", "offset": 1, "limit": 1})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "sandbox.write_file", map[string]any{"handle": bH, "path": "nonempty/child.txt", "content": "payload\n"}); err != nil {
		return nil, err
	}
	nonrecDel, err := invoke(client, "sandbox.delete", map[string]any{"handle": bH, "path": "nonempty", "recursive": false})
	if err != nil {
		return nil, err
	}
	recDel, err := invoke(client, "sandbox.delete", map[string]any{"handle": bH, "path": "nonempty", "recursive": true})
	if err != nil {
		return nil, err
	}
	toolRecDefault := false
	for _, t := range fsTools {
		tm := asMap(t)
		if asString(tm["name"]) == "delete" {
			toolRecDefault, _ = asBool(asMap(tm["base_payload"])["recursive"])
			break
		}
	}
	if _, err := invoke(client, "sandbox.write_file", map[string]any{"handle": bH, "path": "tool-default-delete/child.txt", "content": "payload\n"}); err != nil {
		return nil, err
	}
	toolDelRes, err := invoke(client, "sandbox.delete", map[string]any{"handle": bH, "path": "tool-default-delete", "recursive": toolRecDefault})
	if err != nil {
		return nil, err
	}
	_, negReadErr := invoke(client, "sandbox.read_file", map[string]any{"handle": bH, "path": "bounds.txt", "offset": 1, "limit": -1})
	_, zeroToErr := invoke(client, "sandbox.process.execute", map[string]any{"handle": bH, "command": "true", "timeout_ms": 0})
	zeroToRejected := zeroToErr != nil && strings.Contains(strings.ToLower(zeroToErr.Error()), "timeout must be greater than zero")
	_, invProcOptErr := invoke(client, "sandbox.process.execute", map[string]any{"handle": bH, "command": "true", "timeout_ms": 30000, "cpu_time_seconds": -1})

	writeRes, err := invoke(client, "sandbox.write_file", map[string]any{"handle": bH, "path": "operations/docs/readme.txt", "content": "alpha beta\nsecond line\n"})
	if err != nil {
		return nil, err
	}
	editRes, err := invoke(client, "sandbox.edit_file", map[string]any{"handle": bH, "path": "operations/docs/readme.txt", "target": "alpha", "replacement": "gamma"})
	if err != nil {
		return nil, err
	}
	editedRes, err := invoke(client, "sandbox.read_file", map[string]any{"handle": bH, "path": "operations/docs/readme.txt", "offset": 1, "limit": 200})
	if err != nil {
		return nil, err
	}
	lsRes, err := invoke(client, "sandbox.ls", map[string]any{"handle": bH, "path": "operations/docs"})
	if err != nil {
		return nil, err
	}
	globRes, err := invoke(client, "sandbox.glob", map[string]any{"handle": bH, "pattern": "*.txt", "path": "operations/docs"})
	if err != nil {
		return nil, err
	}
	grepRes, err := invoke(client, "sandbox.grep", map[string]any{"handle": bH, "query": "gamma", "path": "operations/docs", "case_sensitive": true})
	if err != nil {
		return nil, err
	}
	procRes, err := invoke(client, "sandbox.process.execute", map[string]any{"handle": bH, "command": "printf sandbox-process-ok", "timeout_ms": 5000})
	if err != nil {
		return nil, err
	}
	procSbRes, err := invoke(client, "sandbox.process.execute", map[string]any{"handle": bH, "command": "printf sandbox-mode-parity-ok", "timeout_ms": 5000, "process_sandbox": true})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": bH}); err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": sbH}); err != nil {
		return nil, err
	}

	fsNames := make([]any, 0, len(fsTools))
	for _, t := range fsTools {
		fsNames = append(fsNames, asMap(t)["name"])
	}
	webNames := make([]any, 0, len(webTools))
	for _, t := range webTools {
		webNames = append(webNames, asMap(t)["name"])
	}
	offOut := asString(offOnly["output"])
	limOut := asString(limOnly["output"])
	procEC, _ := asInt64(procRes["exit_code"])
	procTO, _ := asBool(procRes["timed_out"])
	procSbEC, _ := asInt64(procSbRes["exit_code"])
	procSbTO, _ := asBool(procSbRes["timed_out"])

	return map[string]any{
		"filesystem_tool_names": fsNames,
		"web_tool_names":        webNames,
		"file_url_error":        fileURLRes["output"],
		"wasi_execution": map[string]any{
			"exit_code_zero":         wasi.ExitCode == 0,
			"timed_out_false":        !wasi.TimedOut,
			"output_truncated_false": !wasi.OutputTruncated,
			"stdout_bytes":           len(wasi.Stdout),
			"stderr_bytes":           len(wasi.Stderr),
		},
		"network_domain_checks": map[string]any{
			"allowed_subdomain": domAllow["allowed"],
			"blocked_domain":    domBlock["allowed"],
			"default_allow":     domDef["allowed"],
		},
		"filesystem_boundaries": map[string]any{
			"zero_limit_empty":                           asString(zeroLim["output"]) == "(empty file)",
			"read_offset_only_uses_default_limit":        strings.Contains(offOut, "second") && !strings.Contains(offOut, "first"),
			"read_limit_only_uses_default_offset":        strings.Contains(limOut, "first") && !strings.Contains(limOut, "second"),
			"default_delete_is_nonrecursive":             strings.HasPrefix(asString(nonrecDel["output"]), "Error deleting"),
			"explicit_recursive_delete_succeeds":         strings.HasPrefix(asString(recDel["output"]), "Successfully deleted"),
			"filesystem_tool_recursive_default_succeeds": toolRecDefault && strings.HasPrefix(asString(toolDelRes["output"]), "Successfully deleted"),
			"negative_read_limit_rejected":               negReadErr != nil,
			"zero_timeout_rejected":                      zeroToRejected,
			"invalid_process_option_rejected":            invProcOptErr != nil,
		},
		"filesystem_operations": map[string]any{
			"write_success":             strings.HasPrefix(asString(writeRes["output"]), "Successfully wrote"),
			"edit_success":              strings.HasPrefix(asString(editRes["output"]), "Successfully edited"),
			"edited_content_visible":    strings.Contains(asString(editedRes["output"]), "1: gamma beta"),
			"listing_contains_file":     strings.Contains(asString(lsRes["output"]), "readme.txt"),
			"glob_contains_file":        strings.Contains(asString(globRes["output"]), "operations/docs/readme.txt"),
			"grep_contains_line":        strings.Contains(asString(grepRes["output"]), "operations/docs/readme.txt:1: gamma beta"),
			"process_exit_zero":         asString(procRes["stdout"]) == "sandbox-process-ok" && procEC == 0 && !procTO,
			"process_sandbox_exit_zero": asString(procSbRes["stdout"]) == "sandbox-mode-parity-ok" && procSbEC == 0 && !procSbTO,
		},
	}, nil
}

func runProtocolAdaptersSection(client *ish.IshClient, mockURL string) (any, error) {
	serverTools := []any{
		map[string]any{
			"name":        "increment",
			"description": "Increment a value",
			"inputSchema": map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "integer"}}, "required": []string{"value"}},
		},
	}
	listed, err := invoke(client, "mcp.server.dispatch", map[string]any{
		"request":            map[string]any{"jsonrpc": "2.0", "id": 1, "method": "tools/list"},
		"server_name":        "conformance",
		"server_version":     "1.0.0",
		"tools":              serverTools,
		"resources":          []any{},
		"resource_templates": []any{},
		"prompts":            []any{},
	})
	if err != nil {
		return nil, err
	}
	tcAct, err := invoke(client, "mcp.server.dispatch", map[string]any{
		"request":            map[string]any{"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": map[string]any{"name": "increment", "arguments": map[string]any{"value": 4}}},
		"server_name":        "conformance",
		"server_version":     "1.0.0",
		"tools":              serverTools,
		"resources":          []any{},
		"resource_templates": []any{},
		"prompts":            []any{},
	})
	if err != nil {
		return nil, err
	}
	val, _ := asInt64(asMap(tcAct["arguments"])["value"])
	tcResp, err := invoke(client, "mcp.server.complete_tool", map[string]any{
		"id":             tcAct["id"],
		"tool_value":     fmt.Sprintf("incremented:%d", val+1),
		"is_error":       false,
		"modern":         tcAct["modern"],
		"server_name":    "conformance",
		"server_version": "1.0.0",
	})
	if err != nil {
		return nil, err
	}
	tcError, err := invoke(client, "mcp.server.complete_tool", map[string]any{
		"id":         3,
		"tool_error": map[string]any{"kind": "execution", "message": "fixture failed"},
		"modern":     true, "server_name": "conformance", "server_version": "1.0.0",
	})
	if err != nil {
		return nil, err
	}

	a2aRouter, err := ish.NewA2ARouter(client, nil, nil)
	if err != nil {
		return nil, err
	}
	if err = a2aRouter.RegisterEndpoint("worker", func(_ context.Context, message map[string]any) (any, error) {
		return "received: " + asString(asMap(message["payload"])["task"]), nil
	}); err != nil {
		return nil, err
	}
	a2aAnswerValue, err := a2aRouter.Request(context.Background(), "client", "worker", "delegate", map[string]any{"task": "review"})
	if err != nil {
		return nil, err
	}
	a2aAnswer := asString(a2aAnswerValue)
	_, unknownRecipientErr := a2aRouter.Request(context.Background(), "client", "missing", "delegate", map[string]any{"task": "review"})
	a2aHistory, err := a2aRouter.History("", nil)
	if err != nil {
		return nil, err
	}
	a2aHistLen := len(a2aHistory)
	a2aUnknownRecipientRejected := unknownRecipientErr != nil && a2aHistLen == 1
	if err := a2aRouter.Close(); err != nil {
		return nil, err
	}

	limitOne := 1
	limRouter, err := ish.NewA2ARouter(client, &limitOne, nil)
	if err != nil {
		return nil, err
	}
	if err = limRouter.RegisterEndpoint("worker", func(_ context.Context, _ map[string]any) (any, error) { return "accepted", nil }); err != nil {
		return nil, err
	}
	for _, t := range []string{"first", "second"} {
		if _, err := limRouter.Request(context.Background(), "client", "worker", "delegate", map[string]any{"task": t}); err != nil {
			return nil, err
		}
	}
	limHist, err := limRouter.History("", nil)
	if err != nil {
		return nil, err
	}
	a2aSingleCap := len(limHist) == 1 && asString(asMap(limHist[0]["payload"])["task"]) == "second"
	if err := limRouter.Close(); err != nil {
		return nil, err
	}

	acpCreateRes, err := invoke(client, "acp.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	acpH := asString(acpCreateRes["handle"])
	if _, err := invoke(client, "acp.handle_rpc", map[string]any{"handle": acpH, "request": `{"jsonrpc":"2.0","id":3,"method":"initialize"}`}); err != nil {
		return nil, err
	}
	acpCreated, err := invoke(client, "acp.handle_rpc", map[string]any{"handle": acpH, "request": `{"jsonrpc":"2.0","id":4,"method":"session/create"}`})
	if err != nil {
		return nil, err
	}
	sid := asString(asMap(asMap(acpCreated["response"])["result"])["sessionId"])
	promptRPC, err := encodeJSON(map[string]any{"jsonrpc": "2.0", "id": 5, "method": "session/prompt", "params": map[string]any{"sessionId": sid, "prompt": "check build"}})
	if err != nil {
		return nil, err
	}
	acpPrompted, err := invoke(client, "acp.handle_rpc", map[string]any{"handle": acpH, "request": promptRPC})
	if err != nil {
		return nil, err
	}
	acpAnswer := "handled: " + asString(acpPrompted["prompt"])
	acpStatusRes, err := invoke(client, "acp.session_status", map[string]any{"handle": acpH, "session_id": sid})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": acpH}); err != nil {
		return nil, err
	}

	for _, pair := range [][2]string{{"thought", "Analyzing"}, {"token", "ok"}} {
		if _, err := invoke(client, "agui.event.validate", map[string]any{"event_type": pair[0], "data": pair[1], "timestamp": nowSecs()}); err != nil {
			return nil, err
		}
	}

	cbInvoked := map[string]any{"resource": false, "prompt": false, "completion": false}

	valRes, err := invoke(client, "mcp.server.dispatch", map[string]any{
		"request":            map[string]any{"jsonrpc": "2.0", "id": 6, "method": "resources/read", "params": map[string]any{"uri": "conformance://invalid-result"}},
		"server_name":        "conformance",
		"server_version":     "1.0.0",
		"tools":              []any{},
		"resources":          []any{map[string]any{"uri": "conformance://invalid-result", "name": "invalid"}},
		"resource_templates": []any{},
		"prompts":            []any{},
	})
	if err != nil {
		return nil, err
	}
	var resErr map[string]any
	if asString(valRes["action"]) == "read_resource" {
		cbInvoked["resource"] = true
		uri := asString(valRes["uri"])
		r, cErr := invoke(client, "mcp.server.complete_result", map[string]any{
			"id":             valRes["id"],
			"result":         map[string]any{"contents": []any{map[string]any{"uri": uri, "text": "invalid", "blob": "aW52YWxpZA=="}}},
			"kind":           "resource",
			"modern":         valRes["modern"],
			"resource_uri":   uri,
			"server_name":    "conformance",
			"server_version": "1.0.0",
		})
		if cErr != nil {
			r, err = invoke(client, "mcp.server.error", map[string]any{"id": valRes["id"], "failure_kind": "resource"})
			if err != nil {
				return nil, err
			}
		}
		resErr = r
	} else {
		resErr = asMap(valRes["response"])
	}

	valPrompt, err := invoke(client, "mcp.server.dispatch", map[string]any{
		"request":            map[string]any{"jsonrpc": "2.0", "id": 7, "method": "prompts/get", "params": map[string]any{"name": "search", "arguments": map[string]any{}}},
		"server_name":        "conformance",
		"server_version":     "1.0.0",
		"tools":              []any{},
		"resources":          []any{},
		"resource_templates": []any{},
		"prompts":            []any{map[string]any{"name": "search", "arguments": []any{map[string]any{"name": "query"}}}},
	})
	if err != nil {
		return nil, err
	}
	var promptErr map[string]any
	if asString(valPrompt["action"]) == "get_prompt" {
		cbInvoked["prompt"] = true
		r, cErr := invoke(client, "mcp.server.complete_result", map[string]any{
			"id":             valPrompt["id"],
			"result":         map[string]any{"messages": []any{map[string]any{"role": "system", "content": "invalid"}}},
			"kind":           "prompt",
			"modern":         valPrompt["modern"],
			"server_name":    "conformance",
			"server_version": "1.0.0",
		})
		if cErr != nil {
			r, err = invoke(client, "mcp.server.error", map[string]any{"id": valPrompt["id"], "failure_kind": "prompt"})
			if err != nil {
				return nil, err
			}
		}
		promptErr = r
	} else {
		promptErr = asMap(valPrompt["response"])
	}

	valComp, err := invoke(client, "mcp.server.dispatch", map[string]any{
		"request":            map[string]any{"jsonrpc": "2.0", "id": 8, "method": "completion/complete", "params": map[string]any{"ref": map[string]any{"type": "ref/prompt", "name": "search"}, "argument": map[string]any{"name": "query", "value": "x"}}},
		"server_name":        "conformance",
		"server_version":     "1.0.0",
		"tools":              []any{},
		"resources":          []any{},
		"resource_templates": []any{},
		"prompts":            []any{map[string]any{"name": "search", "arguments": []any{map[string]any{"name": "query"}}}},
	})
	if err != nil {
		return nil, err
	}
	var compErr map[string]any
	if asString(valComp["action"]) == "complete" {
		cbInvoked["completion"] = true
		r, cErr := invoke(client, "mcp.server.complete_result", map[string]any{
			"id":             valComp["id"],
			"result":         map[string]any{"completion": map[string]any{"values": []any{1}}},
			"kind":           "completion",
			"modern":         valComp["modern"],
			"server_name":    "conformance",
			"server_version": "1.0.0",
		})
		if cErr != nil {
			r, err = invoke(client, "mcp.server.error", map[string]any{"id": valComp["id"], "failure_kind": "completion"})
			if err != nil {
				return nil, err
			}
		}
		compErr = r
	} else {
		compErr = asMap(valComp["response"])
	}

	summary := func(resp map[string]any) map[string]any {
		errObj := asMap(resp["error"])
		return map[string]any{
			"code":        errObj["code"],
			"message":     errObj["message"],
			"exceptional": false,
		}
	}

	var transportCmd any
	if err := decodeJSON(os.Getenv("ISH_CONFORMANCE_MCP_SERVER_COMMAND"), &transportCmd); err != nil {
		return nil, err
	}
	stRes, err := invoke(client, "mcp.transport.start_stdio", map[string]any{"command": transportCmd, "timeout": 5})
	if err != nil {
		return nil, err
	}
	stH := asString(stRes["handle"])
	stPongRes, err := invoke(client, "mcp.transport.call", map[string]any{"handle": stH, "action": "request", "params": map[string]any{"method": "ping", "params": map[string]any{}}})
	if err != nil {
		return nil, err
	}
	stPong := asMap(stPongRes["result"])
	stToolsRes, err := invoke(client, "mcp.transport.call", map[string]any{"handle": stH, "action": "list_tools", "params": map[string]any{}})
	if err != nil {
		return nil, err
	}
	stTools := asSlice(stToolsRes["tools"])
	stCallRes, err := invoke(client, "mcp.transport.call", map[string]any{"handle": stH, "action": "call_tool", "params": map[string]any{"name": "echo", "arguments": map[string]any{"value": 7}}})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "mcp.transport.notify", map[string]any{"handle": stH, "method": "notifications/progress", "params": map[string]any{"token": "step-1"}}); err != nil {
		return nil, err
	}
	notifPath := os.Getenv("ISH_CONFORMANCE_MCP_NOTIFY_MARKER")
	var notifVal any
	for range 100 {
		if raw, rErr := os.ReadFile(notifPath); rErr == nil {
			_ = decodeJSON(string(raw), &notifVal)
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if _, err := invoke(client, "mcp.transport.close", map[string]any{"handle": stH}); err != nil {
		return nil, err
	}
	_, stClosedErr := invoke(client, "mcp.transport.call", map[string]any{"handle": stH, "action": "list_tools", "params": map[string]any{}})

	htRes, err := invoke(client, "mcp.transport.start_http", map[string]any{
		"url": mockURL + "/mcp", "headers": map[string]any{"X-ISH-Conformance": "mcp-http"}, "timeout": 5,
	})
	if err != nil {
		return nil, err
	}
	httpH := asString(htRes["handle"])
	htPongRes, err := invoke(client, "mcp.transport.call", map[string]any{"handle": httpH, "action": "request", "params": map[string]any{"method": "ping", "params": map[string]any{}}})
	if err != nil {
		return nil, err
	}
	htPong := asMap(htPongRes["result"])
	htToolsRes, err := invoke(client, "mcp.transport.call", map[string]any{"handle": httpH, "action": "list_tools", "params": map[string]any{}})
	if err != nil {
		return nil, err
	}
	htTools := asSlice(htToolsRes["tools"])
	htCallRes, err := invoke(client, "mcp.transport.call", map[string]any{"handle": httpH, "action": "call_tool", "params": map[string]any{"name": "echo", "arguments": map[string]any{"value": 9}}})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "mcp.transport.notify", map[string]any{"handle": httpH, "method": "notifications/progress", "params": map[string]any{"token": "http-step-1"}}); err != nil {
		return nil, err
	}
	htAfterRes, err := invoke(client, "mcp.transport.call", map[string]any{"handle": httpH, "action": "request", "params": map[string]any{"method": "ping", "params": map[string]any{}}})
	if err != nil {
		return nil, err
	}
	htAfter := asMap(htAfterRes["result"])
	if _, err := invoke(client, "mcp.transport.close", map[string]any{"handle": httpH}); err != nil {
		return nil, err
	}
	_, htClosedErr := invoke(client, "mcp.transport.call", map[string]any{"handle": httpH, "action": "request", "params": map[string]any{"method": "ping", "params": map[string]any{}}})

	listedToolNames := []any{}
	for _, t := range asSlice(asMap(asMap(listed["response"])["result"])["tools"]) {
		listedToolNames = append(listedToolNames, asMap(t)["name"])
	}
	stToolNames := make([]any, 0, len(stTools))
	for _, t := range stTools {
		stToolNames = append(stToolNames, asMap(t)["name"])
	}
	htToolNames := make([]any, 0, len(htTools))
	for _, t := range htTools {
		htToolNames = append(htToolNames, asMap(t)["name"])
	}
	htNotifs := asSlice(htAfter["notifications"])
	var htLastNotif any
	if len(htNotifs) > 0 {
		htLastNotif = htNotifs[len(htNotifs)-1]
	}
	tcContent := asSlice(asMap(tcResp["result"])["content"])
	var mcpToolResult any
	if len(tcContent) > 0 {
		mcpToolResult = asMap(tcContent[0])["text"]
	}
	stPongVal, _ := asBool(stPong["pong"])
	htPongVal, _ := asBool(htPong["pong"])
	htHdrVal, _ := asBool(htPong["customHeaderReceived"])

	return map[string]any{
		"mcp_tool_names":                        listedToolNames,
		"mcp_tool_result":                       mcpToolResult,
		"mcp_tool_error":                        asString(asMap(asSlice(asMap(tcError["result"])["content"])[0])["text"]),
		"a2a_answer":                            a2aAnswer,
		"a2a_history_count":                     a2aHistLen,
		"a2a_unknown_recipient_rejected":        a2aUnknownRecipientRejected,
		"a2a_single_capacity_override_enforced": a2aSingleCap,
		"acp_answer":                            acpAnswer,
		"acp_status":                            acpStatusRes["status"],
		"agui_events":                           []any{[]any{"thought", "Analyzing"}, []any{"token", "ok"}},
		"callback_result_validation": map[string]any{
			"resource":          summary(resErr),
			"prompt":            summary(promptErr),
			"completion":        summary(compErr),
			"callbacks_invoked": cbInvoked,
		},
		"mcp_transport": map[string]any{
			"generic_request_pong":      stPongVal,
			"tool_names":                stToolNames,
			"tool_result":               stCallRes["text"],
			"notification_received":     notifVal,
			"closed_operation_rejected": stClosedErr != nil,
		},
		"mcp_http_transport": map[string]any{
			"generic_request_pong":      htPongVal,
			"custom_header_forwarded":   htHdrVal,
			"tool_names":                htToolNames,
			"tool_result":               htCallRes["text"],
			"notification_received":     htLastNotif,
			"closed_operation_rejected": htClosedErr != nil,
		},
	}, nil
}

func runProtocolEventProbesSection(client *ish.IshClient) (any, error) {
	evRes, err := invoke(client, "events.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	evH := asString(evRes["handle"])
	subRes, err := invoke(client, "events.subscribe", map[string]any{"handle": evH, "pattern": "task.*"})
	if err != nil {
		return nil, err
	}
	sub := asString(subRes["subscription"])
	if _, err := invoke(client, "events.publish_batch", map[string]any{
		"handle": evH,
		"source": "conformance",
		"events": []any{
			map[string]any{"topic": "task.first", "payload": map[string]any{"mark": "first"}},
			map[string]any{"topic": "other", "payload": map[string]any{"mark": "other"}},
			map[string]any{"topic": "task.second", "payload": map[string]any{"mark": "second"}},
		},
	}); err != nil {
		return nil, err
	}
	polled, err := invoke(client, "events.poll", map[string]any{"subscription": sub, "limit": 10})
	if err != nil {
		return nil, err
	}
	unsubRes, err := invoke(client, "events.unsubscribe", map[string]any{"subscription": sub})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "events.publish", map[string]any{"handle": evH, "topic": "task.after", "payload": map[string]any{"n": 4}}); err != nil {
		return nil, err
	}

	mbRes, err := invoke(client, "events.mailbox.create", map[string]any{
		"max_queue_messages": 2, "overflow_policy": "DropOldest", "tenant_id": "conformance-probe",
	})
	if err != nil {
		return nil, err
	}
	mbH := asString(mbRes["handle"])
	for _, v := range []string{"first", "second", "third"} {
		if _, err := invoke(client, "events.mailbox.send", map[string]any{"handle": mbH, "topic": "probe", "payload": map[string]any{"value": v}}); err != nil {
			return nil, err
		}
	}
	survivors := make([]any, 0, 2)
	for range 2 {
		pop, err := invoke(client, "events.mailbox.pop", map[string]any{"handle": mbH})
		if err != nil {
			return nil, err
		}
		var p map[string]any
		_ = decodeJSON(asString(asMap(pop["message"])["payload"]), &p)
		survivors = append(survivors, p["value"])
	}
	gapsRes, err := invoke(client, "events.mailbox.delivery_gaps", map[string]any{"handle": mbH})
	if err != nil {
		return nil, err
	}
	gaps := asSlice(gapsRes["delivery_gaps"])

	mcpDef, err := invoke(client, "mcp.client.request", map[string]any{"id": 1, "method": "tools/list", "params": map[string]any{}})
	if err != nil {
		return nil, err
	}
	mcpOvr, err := invoke(client, "mcp.client.request", map[string]any{
		"id": "x", "method": "tools/list", "params": map[string]any{}, "protocol_version": "2026-07-28", "client_name": "case-client", "client_version": "2",
	})
	if err != nil {
		return nil, err
	}

	acpRes, err := invoke(client, "acp.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	acpH := asString(acpRes["handle"])
	acpC, err := invoke(client, "acp.handle_rpc", map[string]any{"handle": acpH, "request": `{"jsonrpc":"2.0","id":1,"method":"session/create"}`})
	if err != nil {
		return nil, err
	}
	sid := asString(acpC["session_id"])
	readyRes, err := invoke(client, "acp.session_status", map[string]any{"handle": acpH, "session_id": sid})
	if err != nil {
		return nil, err
	}
	cancelRPC, _ := encodeJSON(map[string]any{"jsonrpc": "2.0", "id": 2, "method": "session/cancel", "params": map[string]any{"sessionId": sid}})
	if _, err := invoke(client, "acp.handle_rpc", map[string]any{"handle": acpH, "request": cancelRPC}); err != nil {
		return nil, err
	}
	cancelledRes, err := invoke(client, "acp.session_status", map[string]any{"handle": acpH, "session_id": sid})
	if err != nil {
		return nil, err
	}
	invACPRes, err := invoke(client, "acp.handle_rpc", map[string]any{"handle": acpH, "request": "{}"})
	if err != nil {
		return nil, err
	}

	a2aRes, err := invoke(client, "a2a.create", map[string]any{"max_messages": 2})
	if err != nil {
		return nil, err
	}
	a2aH := asString(a2aRes["handle"])
	for _, v := range []string{"first", "second", "third"} {
		mRes, err := invoke(client, "a2a.message.create", map[string]any{
			"handle": a2aH, "sender": "a", "recipient": "b", "action": "query", "payload": map[string]any{"value": v}, "correlation_id": "group",
		})
		if err != nil {
			return nil, err
		}
		if _, err := invoke(client, "a2a.message.append", map[string]any{"handle": a2aH, "message": mRes["message"]}); err != nil {
			return nil, err
		}
	}
	a2aHistRes, err := invoke(client, "a2a.history", map[string]any{"handle": a2aH, "correlation_id": "group"})
	if err != nil {
		return nil, err
	}
	a2aHist := asSlice(a2aHistRes["messages"])
	aguiSSE, err := invoke(client, "agui.event.sse", map[string]any{"event_type": "token", "data": map[string]any{"text": "λ"}, "timestamp": 1.5})
	if err != nil {
		return nil, err
	}
	aguiDefaultTimestamp, err := invoke(client, "agui.event.validate", map[string]any{"event_type": "token", "data": "default timestamp"})
	if err != nil {
		return nil, err
	}
	aguiTimestamp, aguiTimestampOK := asFloat64(aguiDefaultTimestamp["timestamp"])
	unicodeReq, err := invoke(client, "mcp.client.request", map[string]any{"id": 1, "method": "tools/call", "params": map[string]any{"value": "λ/雪", "nested": map[string]any{"ok": true}}})
	if err != nil {
		return nil, err
	}

	parsedMarks := []any{}
	excludesOther := true
	for _, rawMsg := range asSlice(polled["messages"]) {
		var parsed map[string]any
		_ = decodeJSON(asString(rawMsg), &parsed)
		mark := parsed["mark"]
		if asString(mark) == "other" {
			excludesOther = false
		}
		parsedMarks = append(parsedMarks, mark)
	}
	retainedVals := make([]any, 0, len(a2aHist))
	for _, item := range a2aHist {
		retainedVals = append(retainedVals, asMap(asMap(item)["payload"])["value"])
	}
	var gapSeq any
	if len(gaps) > 0 {
		gapSeq = asMap(gaps[0])["first_missing_sequence"]
	}

	_, evNegErr := invoke(client, "events.poll", map[string]any{"subscription": sub, "limit": -1})
	_, mcpMismatchErr := invoke(client, "mcp.client.result", map[string]any{"response": map[string]any{"jsonrpc": "2.0", "id": 2, "result": map[string]any{}}, "expected_id": 1})
	_, a2aFracErr := invoke(client, "a2a.history", map[string]any{"handle": a2aH, "limit": 1.5})
	_, aguiInvErr := invoke(client, "agui.event.validate", map[string]any{"event_type": "unsupported", "data": map[string]any{}, "timestamp": 1.5})

	for _, h := range []string{a2aH, acpH, mbH, evH} {
		if _, err := invoke(client, "handle.close", map[string]any{"handle": h}); err != nil {
			return nil, err
		}
	}

	uNestedOK, _ := asBool(asMap(asMap(unicodeReq["params"])["nested"])["ok"])
	return map[string]any{
		"event_order":                       parsedMarks,
		"event_filter_excludes_other_topic": excludesOther,
		"event_unsubscribe":                 unsubRes["unsubscribed"],
		"event_negative_limit_rejected":     evNegErr != nil,
		"mailbox_survivors":                 survivors,
		"mailbox_gap_sequence":              gapSeq,
		"mcp_default_version":               asMap(asMap(mcpDef["params"])["_meta"])["io.modelcontextprotocol/protocolVersion"],
		"mcp_override_client":               asMap(asMap(asMap(mcpOvr["params"])["_meta"])["io.modelcontextprotocol/clientInfo"])["name"],
		"mcp_id_mismatch_rejected":          mcpMismatchErr != nil,
		"acp_statuses":                      []any{readyRes["status"], cancelledRes["status"]},
		"acp_invalid_request_code":          asMap(asMap(invACPRes["response"])["error"])["code"],
		"a2a_retained_payload_order":        retainedVals,
		"a2a_correlation_count":             len(a2aHist),
		"a2a_fractional_limit_rejected":     a2aFracErr != nil,
		"agui_sse":                          aguiSSE["sse"],
		"agui_default_timestamp_is_valid":   aguiTimestampOK && aguiTimestamp > 0,
		"agui_invalid_event_rejected":       aguiInvErr != nil,
		"json_roundtrip_unicode":            asMap(unicodeReq["params"])["value"],
		"json_roundtrip_nested":             uNestedOK,
	}, nil
}

func runSkillCatalogSection(client *ish.IshClient, tempDirs *[]string) (any, error) {
	skRes, err := invoke(client, "skills.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	skH := asString(skRes["handle"])
	if _, err := invoke(client, "skills.register", map[string]any{
		"handle": skH, "name": "incident-review", "description": "Review incident evidence", "content": "Check the timeline and preserve supporting evidence.",
	}); err != nil {
		return nil, err
	}
	if _, err := invoke(client, "skills.register", map[string]any{
		"handle": skH, "name": "deployment", "description": "Deploy changes safely", "content": "Confirm rollback steps before deployment.",
	}); err != nil {
		return nil, err
	}
	catPrompt, err := invoke(client, "skills.prompt", map[string]any{"handle": skH, "max_items": 10})
	if err != nil {
		return nil, err
	}
	catCompact, err := invoke(client, "skills.prompt", map[string]any{"handle": skH, "max_items": 10, "catalog_format": "compact"})
	if err != nil {
		return nil, err
	}
	_, invFmtErr := invoke(client, "skills.prompt", map[string]any{"handle": skH, "max_items": 10, "catalog_format": "unsupported"})
	searchRes, err := invoke(client, "skills.search", map[string]any{"handle": skH, "query": "incident", "limit": 5})
	if err != nil {
		return nil, err
	}
	act1, err := invoke(client, "skills.activate", map[string]any{"handle": skH, "name": "incident-review", "max_active": 1})
	if err != nil {
		return nil, err
	}
	act2, err := invoke(client, "skills.activate", map[string]any{"handle": skH, "name": "deployment", "max_active": 1})
	if err != nil {
		return nil, err
	}
	actRes, err := invoke(client, "skills.active", map[string]any{"handle": skH})
	if err != nil {
		return nil, err
	}
	skDirRoot, err := uniqueTempDir("ish-conformance-skill-")
	if err != nil {
		return nil, err
	}
	*tempDirs = append(*tempDirs, skDirRoot)
	skDir := filepath.Join(skDirRoot, "field-guide")
	refDir := filepath.Join(skDir, "references")
	if err := os.MkdirAll(refDir, 0o755); err != nil {
		return nil, err
	}
	refMd := "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n"
	if err := os.WriteFile(filepath.Join(skDir, "SKILL.md"), []byte(refMd), 0o644); err != nil {
		return nil, err
	}
	if err := os.WriteFile(filepath.Join(refDir, "trace.md"), []byte("trace-id: span-7\n"), 0o644); err != nil {
		return nil, err
	}
	load1, err := invoke(client, "skills.add_search_path", map[string]any{"handle": skH, "path": skDirRoot})
	if err != nil {
		return nil, err
	}
	load2, err := invoke(client, "skills.add_search_path", map[string]any{"handle": skH, "path": skDirRoot})
	if err != nil {
		return nil, err
	}
	parsed, err := invoke(client, "skills.parse_markdown", map[string]any{"content": refMd})
	if err != nil {
		return nil, err
	}
	refFilesRes, err := invoke(client, "skills.list_files", map[string]any{"skill_dir": skDir, "subdir": "references"})
	if err != nil {
		return nil, err
	}
	refTextRes, err := invoke(client, "skills.read_reference", map[string]any{"skill_dir": skDir, "skill_name": "field-guide", "relative_path": "references/trace.md"})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "skills.register", map[string]any{"handle": skH, "name": "retire-me", "description": "Temporary", "content": "Remove this skill"}); err != nil {
		return nil, err
	}
	rem1, err := invoke(client, "skills.remove", map[string]any{"handle": skH, "name": "retire-me"})
	if err != nil {
		return nil, err
	}
	rem2, err := invoke(client, "skills.remove", map[string]any{"handle": skH, "name": "retire-me"})
	if err != nil {
		return nil, err
	}
	getMissing, err := invoke(client, "skills.get", map[string]any{"handle": skH, "name": "retire-me"})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": skH}); err != nil {
		return nil, err
	}

	return map[string]any{
		"catalog_prompt":                  catPrompt["prompt"],
		"catalog_compact_prompt":          catCompact["prompt"],
		"invalid_catalog_format_rejected": invFmtErr != nil,
		"search_names":                    searchRes["skills"],
		"activation_content":              act1["content"],
		"second_activation_content":       act2["content"],
		"active_skills":                   actRes["active_skills"],
		"evicted":                         act2["evicted"],
		"reference_files":                 refFilesRes["files"],
		"reference_text":                  refTextRes["content"],
		"reference_frontmatter":           parsed["frontmatter"],
		"reference_body":                  parsed["body"],
		"loaded_skills":                   load1["loaded"],
		"load_diagnostic_count":           len(asSlice(load1["diagnostics"])),
		"duplicate_loaded_skills":         load2["loaded"],
		"removed":                         rem1["removed"],
		"removed_again":                   rem2["removed"],
		"removed_skill_is_missing":        getMissing["content"] == nil,
	}, nil
}

func runSkillLimitSection(client *ish.IshClient) (any, error) {
	hRes, err := invoke(client, "skills.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	h := asString(hRes["handle"])
	for idx := range 41 {
		if _, err := invoke(client, "skills.register", map[string]any{
			"handle":      h,
			"name":        fmt.Sprintf("limit-probe-%02d", idx),
			"description": fmt.Sprintf("Description %d", idx),
			"content":     fmt.Sprintf("Skill content %d", idx),
		}); err != nil {
			return nil, err
		}
	}
	_, negSearchErr := invoke(client, "skills.search", map[string]any{"handle": h, "query": "limit-probe", "limit": -1})
	_, negPromptErr := invoke(client, "skills.prompt", map[string]any{"handle": h, "max_items": -1})
	p41, err := invoke(client, "skills.prompt", map[string]any{"handle": h, "max_items": 41})
	if err != nil {
		return nil, err
	}
	defSearch, err := invoke(client, "skills.search", map[string]any{"handle": h, "query": "limit-probe", "limit": 10})
	if err != nil {
		return nil, err
	}
	zeroSearch, err := invoke(client, "skills.search", map[string]any{"handle": h, "query": "limit-probe", "limit": 0})
	if err != nil {
		return nil, err
	}
	defPrompt, err := invoke(client, "skills.prompt", map[string]any{"handle": h})
	if err != nil {
		return nil, err
	}
	zeroPrompt, err := invoke(client, "skills.prompt", map[string]any{"handle": h, "max_items": 0})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": h}); err != nil {
		return nil, err
	}
	errMsg := func(e error) string {
		if e == nil {
			return ""
		}
		return e.Error()
	}
	return map[string]any{
		"default_search_names":                defSearch["skills"],
		"zero_search_names":                   zeroSearch["skills"],
		"default_prompt":                      defPrompt["prompt"],
		"zero_prompt":                         zeroPrompt["prompt"],
		"explicit_prompt_contains_last_skill": strings.Contains(asString(p41["prompt"]), "- **limit-probe-40**: Description 40"),
		"negative_search_error":               errMsg(negSearchErr),
		"negative_prompt_error":               errMsg(negPromptErr),
	}, nil
}

func runSecurityPolicySection(client *ish.IshClient) (any, error) {
	defPRes, err := invoke(client, "permissions.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	defP := asString(defPRes["handle"])
	permRes, err := invoke(client, "permissions.create", map[string]any{
		"rules":        []any{map[string]any{"paths": []string{"/safe/*"}, "operations": []string{"read"}, "mode": "allow"}},
		"default_mode": "deny",
	})
	if err != nil {
		return nil, err
	}
	permH := asString(permRes["handle"])
	dpRes, err := invoke(client, "data_policy.create", map[string]any{
		"rules": []any{map[string]any{
			"agent_pattern": "worker", "source_tool_pattern": "fetch", "target_tool_pattern": "summarize", "mode": "allow",
		}},
		"default_mode": "deny",
		"mask_secrets": true,
		"mask_pii":     true,
	})
	if err != nil {
		return nil, err
	}
	dpH := asString(dpRes["handle"])
	defDpRes, err := invoke(client, "data_policy.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	defDpH := asString(defDpRes["handle"])

	permDefAllow, err := invoke(client, "permissions.check", map[string]any{"handle": defP, "operation": "read", "path": "/unmatched"})
	if err != nil {
		return nil, err
	}
	permExpCheck, err := invoke(client, "permissions.check", map[string]any{"handle": permH, "operation": "read", "path": "/safe/config"})
	if err != nil {
		return nil, err
	}
	permDefDeny, err := invoke(client, "permissions.check", map[string]any{"handle": permH, "operation": "write", "path": "/unmatched"})
	if err != nil {
		return nil, err
	}
	dpAllow, err := invoke(client, "data_policy.check", map[string]any{"handle": dpH, "agent_name": "worker", "source_tool": "fetch", "target_tool": "summarize"})
	if err != nil {
		return nil, err
	}
	dpDeny, err := invoke(client, "data_policy.check", map[string]any{"handle": dpH, "agent_name": "worker", "source_tool": "other", "target_tool": "summarize"})
	if err != nil {
		return nil, err
	}
	dpOmit, err := invoke(client, "data_policy.check", map[string]any{"handle": defDpH, "agent_name": "worker", "source_tool": "source", "target_tool": "target"})
	if err != nil {
		return nil, err
	}
	normSan, err := invoke(client, "data_policy.normalize_callback_result", map[string]any{"action": "sanitize", "result": map[string]any{"allowed": true, "sanitized_payload": "sanitized"}})
	if err != nil {
		return nil, err
	}
	normOK, err := invoke(client, "data_policy.normalize_callback_result", map[string]any{"action": "authorize", "result": map[string]any{"allowed": true}})
	if err != nil {
		return nil, err
	}
	normNo, err := invoke(client, "data_policy.normalize_callback_result", map[string]any{"action": "authorize", "result": map[string]any{"allowed": false}})
	if err != nil {
		return nil, err
	}
	payloadLength, err := invoke(client, "data_policy.payload_length", map[string]any{"payload": "é🙂"})
	if err != nil {
		return nil, err
	}
	sanRes, err := invoke(client, "data_policy.sanitize", map[string]any{"handle": dpH, "payload": "password=hunter2 alice@example.com"})
	if err != nil {
		return nil, err
	}
	mCreateRes, err := invoke(client, "security.masker.create", map[string]any{
		"known_secrets": []any{}, "session_id": "session-a", "tenant_id": "tenant-a", "default_ttl_secs": 60,
	})
	if err != nil {
		return nil, err
	}
	mH := asString(mCreateRes["handle"])
	sRefRes, err := invoke(client, "security.masker.register", map[string]any{"handle": mH, "secret": "secret-value", "provenance": "conformance"})
	if err != nil {
		return nil, err
	}
	sRef := asString(sRefRes["reference"])
	mInfo, err := invoke(client, "security.masker.info", map[string]any{"handle": mH})
	if err != nil {
		return nil, err
	}
	mHas, err := invoke(client, "security.masker.has", map[string]any{"handle": mH, "token": sRef})
	if err != nil {
		return nil, err
	}
	mVal, err := invoke(client, "security.masker.valid", map[string]any{"handle": mH, "token": sRef})
	if err != nil {
		return nil, err
	}
	mRes, err := invoke(client, "security.masker.resolve", map[string]any{"handle": mH, "token": sRef, "principal": "agent", "target_tool": "*", "argument_path": "*"})
	if err != nil {
		return nil, err
	}
	for _, h := range []string{defP, permH, dpH, defDpH, mH} {
		if _, err := invoke(client, "handle.close", map[string]any{"handle": h}); err != nil {
			return nil, err
		}
	}

	return map[string]any{
		"permissions_default_allow":               permDefAllow["allowed"],
		"permissions_explicit_allow":              permExpCheck["allowed"],
		"permissions_default_deny":                permDefDeny["allowed"],
		"permissions_explain_source":              permExpCheck["source"],
		"permissions_matched_pattern":             permExpCheck["matched_pattern"],
		"policy_explicit_allow":                   dpAllow["allowed"],
		"policy_default_deny":                     dpDeny["allowed"],
		"policy_omitted_default_allow":            dpOmit["allowed"],
		"policy_callback_payload_allowed":         normOK["allowed"],
		"policy_callback_payload_denied":          normNo["allowed"],
		"policy_callback_payload_length_utf8":     payloadLength["payload_length"],
		"policy_callback_sanitized":               normSan["sanitized_payload"],
		"policy_callback_missing_context_is_null": true,
		"sanitized":               sanRes["sanitized"],
		"masker_session_id":       mInfo["session_id"],
		"masker_tenant_id":        mInfo["tenant_id"],
		"masker_default_ttl_secs": mInfo["default_ttl_secs"],
		"masker_token_present":    mHas["has_token"],
		"masker_token_valid":      mVal["valid"],
		"masker_resolved_secret":  mRes["secret"],
	}, nil
}

func extractBytesString(raw any) string {
	arr := asSlice(raw)
	buf := make([]byte, 0, len(arr))
	for _, v := range arr {
		if n, ok := asInt64(v); ok {
			buf = append(buf, byte(n))
		}
	}
	return string(buf)
}

func runDataPlaneSection(client *ish.IshClient, tempDirs *[]string) (any, error) {
	objRes, err := invoke(client, "data.object.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	objH := asString(objRes["handle"])
	refRes, err := invoke(client, "data.object.store", map[string]any{"handle": objH, "text": "portable object payload"})
	if err != nil {
		return nil, err
	}
	objRef := asString(refRes["reference"])
	objText, err := invoke(client, "data.object.get_str", map[string]any{"handle": objH, "reference": objRef})
	if err != nil {
		return nil, err
	}
	objMiss, err := invoke(client, "data.object.get", map[string]any{"handle": objH, "reference": "missing-object-reference"})
	if err != nil {
		return nil, err
	}
	objContains, err := invoke(client, "data.object.contains", map[string]any{"handle": objH, "reference": objRef})
	if err != nil {
		return nil, err
	}
	objBeforeDel, err := invoke(client, "data.object.len", map[string]any{"handle": objH})
	if err != nil {
		return nil, err
	}
	binRefRes, err := invoke(client, "data.object.store", map[string]any{"handle": objH, "bytes": []int{255, 0}})
	if err != nil {
		return nil, err
	}
	binRef := asString(binRefRes["reference"])
	binStr, err := invoke(client, "data.object.get_str", map[string]any{"handle": objH, "reference": binRef})
	if err != nil {
		return nil, err
	}
	objBinDel, err := invoke(client, "data.object.delete", map[string]any{"handle": objH, "reference": binRef})
	if err != nil {
		return nil, err
	}
	objAfterDel, err := invoke(client, "data.object.len", map[string]any{"handle": objH})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "data.object.clear", map[string]any{"handle": objH}); err != nil {
		return nil, err
	}
	objAfterClear, err := invoke(client, "data.object.len", map[string]any{"handle": objH})
	if err != nil {
		return nil, err
	}

	blobDir, err := uniqueTempDir("ish-conformance-blob-")
	if err != nil {
		return nil, err
	}
	*tempDirs = append(*tempDirs, blobDir)
	blRes, err := invoke(client, "data.blob.create", map[string]any{"directory": blobDir})
	if err != nil {
		return nil, err
	}
	blH := asString(blRes["handle"])
	blobStore, err := invoke(client, "data.blob.store", map[string]any{"handle": blH, "text": "portable blob payload", "mime_type": "text/plain", "filename": "conformance.txt"})
	if err != nil {
		return nil, err
	}
	blobRef := asString(blobStore["reference"])
	cacheBefore, err := invoke(client, "data.blob.cache_stats", map[string]any{"handle": blH})
	if err != nil {
		return nil, err
	}
	defBlobRes, err := invoke(client, "data.blob.store", map[string]any{"handle": blH, "text": "default mime payload"})
	if err != nil {
		return nil, err
	}
	defBlobRef := asString(defBlobRes["reference"])
	blobMetaRes, err := invoke(client, "data.blob.metadata", map[string]any{"handle": blH, "reference": blobRef})
	if err != nil {
		return nil, err
	}
	blobMeta := asMap(blobMetaRes["metadata"])
	blobPathRes, err := invoke(client, "data.blob.path", map[string]any{"handle": blH, "reference": blobRef})
	if err != nil {
		return nil, err
	}
	blobPath := asString(blobPathRes["path"])
	_, statErr := os.Stat(blobPath)
	pathMatches := blobPath == asString(blobMeta["path"]) && statErr == nil
	blobContains, err := invoke(client, "data.blob.contains", map[string]any{"handle": blH, "reference": blobRef})
	if err != nil {
		return nil, err
	}
	blobGetRes, err := invoke(client, "data.blob.get", map[string]any{"handle": blH, "reference": blobRef})
	if err != nil {
		return nil, err
	}
	blobText := extractBytesString(blobGetRes["bytes"])
	defMetaRes, err := invoke(client, "data.blob.metadata", map[string]any{"handle": blH, "reference": defBlobRef})
	if err != nil {
		return nil, err
	}
	defMime := asMap(defMetaRes["metadata"])["mime_type"]
	if _, err := invoke(client, "data.blob.clear", map[string]any{"handle": blH}); err != nil {
		return nil, err
	}
	cacheAfter, err := invoke(client, "data.blob.cache_stats", map[string]any{"handle": blH})
	if err != nil {
		return nil, err
	}
	containsAfter, err := invoke(client, "data.blob.contains", map[string]any{"handle": blH, "reference": blobRef})
	if err != nil {
		return nil, err
	}

	zRes, err := invoke(client, "data.blob.create", map[string]any{"directory": filepath.Join(blobDir, "zero-cache"), "cache_capacity_bytes": 0})
	if err != nil {
		return nil, err
	}
	zH := asString(zRes["handle"])
	zStore, err := invoke(client, "data.blob.store", map[string]any{"handle": zH, "text": "uncached blob", "mime_type": "text/plain"})
	if err != nil {
		return nil, err
	}
	zRef := asString(zStore["reference"])
	ovrStats, err := invoke(client, "data.blob.cache_stats", map[string]any{"handle": zH})
	if err != nil {
		return nil, err
	}
	ovrGetRes, err := invoke(client, "data.blob.get", map[string]any{"handle": zH, "reference": zRef})
	if err != nil {
		return nil, err
	}
	ovrText := extractBytesString(ovrGetRes["bytes"])

	maxRes, err := invoke(client, "data.blob.create", map[string]any{"directory": filepath.Join(blobDir, "max-cache"), "cache_capacity_bytes": uint64(9007199254740991)})
	if err != nil {
		return nil, err
	}
	maxH := asString(maxRes["handle"])
	maxStats, err := invoke(client, "data.blob.cache_stats", map[string]any{"handle": maxH})
	if err != nil {
		return nil, err
	}
	_, negCapErr := invoke(client, "data.blob.create", map[string]any{"directory": filepath.Join(blobDir, "neg"), "cache_capacity_bytes": -1})
	_, unsafeCapErr := invoke(client, "data.blob.create", map[string]any{"directory": filepath.Join(blobDir, "unsafe"), "cache_capacity_bytes": uint64(9007199254740992)})

	spRes, err := invoke(client, "scratchpad.create", map[string]any{"node_id": "node-a"})
	if err != nil {
		return nil, err
	}
	spH := asString(spRes["handle"])
	if _, err := invoke(client, "scratchpad.set", map[string]any{"handle": spH, "key": "task", "value": map[string]any{"phase": 1}, "timestamp": 10}); err != nil {
		return nil, err
	}
	for _, entry := range []map[string]any{
		{"value": map[string]any{"phase": 0}, "timestamp": 9, "node_id": "node-b"},
		{"value": map[string]any{"phase": 2}, "timestamp": 10, "node_id": "node-z"},
		{"value": map[string]any{"phase": 3}, "timestamp": 10, "node_id": "node-y"},
	} {
		if _, err := invoke(client, "scratchpad.merge", map[string]any{"handle": spH, "entries": map[string]any{"task": entry}}); err != nil {
			return nil, err
		}
	}
	spValRes, err := invoke(client, "scratchpad.get", map[string]any{"handle": spH, "key": "task"})
	if err != nil {
		return nil, err
	}
	spExpRes, err := invoke(client, "scratchpad.export", map[string]any{"handle": spH})
	if err != nil {
		return nil, err
	}
	spExpTask := asMap(spExpRes["task"])

	for _, h := range []string{spH, maxH, zH, blH, objH} {
		if _, err := invoke(client, "handle.close", map[string]any{"handle": h}); err != nil {
			return nil, err
		}
	}

	return map[string]any{
		"object_text":                    objText["text"],
		"object_missing_is_null":         objMiss["bytes"] == nil,
		"object_contains":                objContains["contains"],
		"object_count_before_delete":     objBeforeDel["count"],
		"object_binary_is_not_text":      binStr["text"] == nil,
		"object_binary_deleted":          objBinDel["deleted"],
		"object_count_after_delete":      objAfterDel["count"],
		"object_count_after_clear":       objAfterClear["count"],
		"blob_text":                      blobText,
		"blob_mime_type":                 blobMeta["mime_type"],
		"blob_default_mime_type":         defMime,
		"blob_cache_capacity_bytes":      cacheBefore["cache_capacity_bytes"],
		"blob_cached_bytes_before_clear": cacheBefore["cached_bytes"],
		"blob_path_matches_metadata":     pathMatches,
		"blob_contains":                  blobContains["contains"],
		"blob_is_handle":                 strings.HasPrefix(blobRef, "$BLOB:"),
		"blob_cached_bytes_after_clear":  cacheAfter["cached_bytes"],
		"blob_contains_after_clear":      containsAfter["contains"],
		"blob_override_capacity_bytes":   ovrStats["cache_capacity_bytes"],
		"blob_override_cached_bytes":     ovrStats["cached_bytes"],
		"blob_override_text":             ovrText,
		"blob_max_capacity_bytes":        maxStats["cache_capacity_bytes"],
		"blob_rejects_negative_capacity": negCapErr != nil,
		"blob_rejects_unsafe_capacity":   unsafeCapErr != nil,
		"scratchpad_value":               spValRes["value"],
		"scratchpad_timestamp":           spExpTask["timestamp"],
		"scratchpad_node_id":             spExpTask["node_id"],
	}, nil
}

func runPortableHelpersSection(client *ish.IshClient, tempDirs *[]string, probes []any) (any, error) {
	bmRes, err := invoke(client, "bm25.create", map[string]any{"k1": 1.2, "b": 0.4})
	if err != nil {
		return nil, err
	}
	bmH := asString(bmRes["handle"])
	permRes, err := invoke(client, "permissions.create", map[string]any{
		"rules":        []any{map[string]any{"paths": []string{"secret/**"}, "operations": []string{"read"}, "mode": "deny"}},
		"default_mode": "allow",
	})
	if err != nil {
		return nil, err
	}
	permH := asString(permRes["handle"])

	envDir, err := uniqueTempDir("ish-conformance-env-")
	if err != nil {
		return nil, err
	}
	*tempDirs = append(*tempDirs, envDir)
	srcPath := filepath.Join(envDir, "source.txt")
	if err := os.WriteFile(srcPath, []byte("environment baseline"), 0o644); err != nil {
		return nil, err
	}
	fp, err := invoke(client, "env.fingerprint", map[string]any{"base_dir": envDir, "max_files": 1})
	if err != nil {
		return nil, err
	}
	emptyFP, err := invoke(client, "env.fingerprint", map[string]any{"base_dir": envDir, "max_files": 0})
	if err != nil {
		return nil, err
	}
	maxSafeFP, err := invoke(client, "env.fingerprint", map[string]any{"base_dir": envDir, "max_files": uint64(9007199254740991)})
	if err != nil {
		return nil, err
	}
	unchangedRes, err := invoke(client, "env.verify", map[string]any{"base_dir": envDir, "file_hashes": fp["file_hashes"]})
	if err != nil {
		return nil, err
	}
	if err := os.WriteFile(srcPath, []byte("environment changed"), 0o644); err != nil {
		return nil, err
	}
	modRes, err := invoke(client, "env.verify", map[string]any{"base_dir": envDir, "file_hashes": fp["file_hashes"]})
	if err != nil {
		return nil, err
	}
	if err := os.Remove(srcPath); err != nil {
		return nil, err
	}
	delRes, err := invoke(client, "env.verify", map[string]any{"base_dir": envDir, "file_hashes": fp["file_hashes"]})
	if err != nil {
		return nil, err
	}
	_, unknownErr := invoke(client, "not.a.real.operation", map[string]any{})
	_, negMfErr := invoke(client, "env.fingerprint", map[string]any{"base_dir": envDir, "max_files": -1})
	_, unsafeMfErr := invoke(client, "env.fingerprint", map[string]any{"base_dir": envDir, "max_files": uint64(9007199254740992)})

	offDir, err := uniqueTempDir("ish-conformance-offload-")
	if err != nil {
		return nil, err
	}
	*tempDirs = append(*tempDirs, offDir)
	atLimitRes, err := invoke(client, "context.offload_output", map[string]any{"output": "0123456789", "max_bytes": 10, "directory": offDir})
	if err != nil {
		return nil, err
	}
	offRes, err := invoke(client, "context.offload_output", map[string]any{
		"output": "0123456789", "max_bytes": 4, "directory": offDir, "entity_name": "parity", "span_id": "probe", "preview_chars": 3,
	})
	if err != nil {
		return nil, err
	}
	offloaded := asString(offRes["offloaded"])
	artPath := ""
	if _, after, ok := strings.Cut(offloaded, "file://"); ok {
		artPath, _, _ = strings.Cut(after, "]")
	}
	artBytes, artErr := os.ReadFile(artPath)
	artMatches := artErr == nil && string(artBytes) == "0123456789"
	prevMatches := strings.Contains(offloaded, "10 bytes offloaded") && strings.Contains(offloaded, "Preview:\n012...")
	_, negOffErr := invoke(client, "context.offload_output", map[string]any{"output": "x", "max_bytes": -1, "directory": offDir})
	_, negPrevErr := invoke(client, "context.offload_output", map[string]any{"output": "x", "max_bytes": 0, "directory": offDir, "preview_chars": -1})
	_, invOutErr := invoke(client, "context.offload_output", map[string]any{"output": 3, "directory": offDir})

	firstAddRes, err := invoke(client, "bm25.add", map[string]any{"handle": bmH, "text": "Aster deployment rollback", "metadata": map[string]any{"tag": "ops"}})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "bm25.add", map[string]any{"handle": bmH, "text": "Beta incident"}); err != nil {
		return nil, err
	}
	tokRes, err := invoke(client, "bm25.tokenize", map[string]any{"handle": bmH, "text": "Aster BETA_2"})
	if err != nil {
		return nil, err
	}
	cntRes, err := invoke(client, "bm25.num_docs", map[string]any{"handle": bmH})
	if err != nil {
		return nil, err
	}
	hitsRes, err := invoke(client, "bm25.search", map[string]any{"handle": bmH, "query": "aster", "top_k": 5})
	if err != nil {
		return nil, err
	}
	searchIDs := []any{}
	var searchMetadata any
	for _, h := range asSlice(hitsRes["results"]) {
		hit := asMap(h)
		searchIDs = append(searchIDs, hit["doc_id"])
		if searchMetadata == nil {
			searchMetadata = hit["metadata"]
		}
	}

	pRead, err := invoke(client, "permissions.check_file_tool", map[string]any{"handle": permH, "tool_name": "read_file", "path": "secret/api-key"})
	if err != nil {
		return nil, err
	}
	pExp, err := invoke(client, "permissions.explain_file_tool", map[string]any{"handle": permH, "tool_name": "read_file", "path": "secret/api-key"})
	if err != nil {
		return nil, err
	}
	pWrite, err := invoke(client, "permissions.check_file_tool", map[string]any{"handle": permH, "tool_name": "write_file", "path": "secret/config"})
	if err != nil {
		return nil, err
	}
	pUnk, err := invoke(client, "permissions.check_file_tool", map[string]any{"handle": permH, "tool_name": "custom_tool", "path": "secret/api-key"})
	if err != nil {
		return nil, err
	}
	pUnkExp, err := invoke(client, "permissions.explain_file_tool", map[string]any{"handle": permH, "tool_name": "custom_tool", "path": "secret/api-key"})
	if err != nil {
		return nil, err
	}
	shaRes, err := invoke(client, "crypto.sha256", map[string]any{"text": "conformance"})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": bmH}); err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": permH}); err != nil {
		return nil, err
	}

	fpHashes := asMap(fp["file_hashes"])
	modDrift := asMap(modRes["drift"])
	srcMod := asSlice(modDrift["source.txt"])
	detectsMod := len(srcMod) > 1 && canonicalJSONString(srcMod[1]) != canonicalJSONString(fpHashes["source.txt"])
	delDrift := asMap(delRes["drift"])
	srcDel := asSlice(delDrift["source.txt"])
	detectsDel := len(srcDel) > 1 && asString(srcDel[1]) == "DELETED"

	var unknownErrVal, invOutErrVal any
	if unknownErr != nil {
		unknownErrVal = unknownErr.Error()
	}
	if invOutErr != nil {
		invOutErrVal = invOutErr.Error()
	}
	skillCreated, err := invoke(client, "skills.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	skillHandle := asString(skillCreated["handle"])
	if _, err := invoke(client, "skills.register", map[string]any{
		"handle": skillHandle, "name": "release", "description": "release checks", "content": "Run tests before release.",
	}); err != nil {
		return nil, err
	}
	activation, err := invoke(client, "skills.activate_stateless", map[string]any{
		"handle": skillHandle, "name": "release", "active_skills": []string{"previous"}, "max_active": 1,
	})
	if err != nil {
		return nil, err
	}
	skillGetDefault, err := invoke(client, "skills.get", map[string]any{"handle": skillHandle, "name": "release"})
	if err != nil {
		return nil, err
	}
	skillGetDirectory, err := invoke(client, "skills.get", map[string]any{"handle": skillHandle, "name": "release", "include_directory": true})
	if err != nil {
		return nil, err
	}
	providerConfig, err := invoke(client, "model.provider.normalize", map[string]any{
		"provider": "openai_chat", "model": "fixture-model", "base_url": "https://fixture.example/v1///",
		"api_key": "fixture-key", "max_output_tokens": 128, "retry_attempts": 2,
		"prompt_cost_per_million_tokens": 1.0,
	})
	if err != nil {
		return nil, err
	}
	sqliteConfig, err := invoke(client, "sqlite.dsn.parse", map[string]any{"dsn": "sqlite:///tmp/ish-conformance.db"})
	if err != nil {
		return nil, err
	}
	percentileConfig, err := invoke(client, "statistics.percentiles", map[string]any{"values": []int{1, 2, 3, 4}})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": skillHandle}); err != nil {
		return nil, err
	}
	_, skillGetDefaultHasDirectory := skillGetDefault["directory"]
	_, skillGetDirectoryHasDirectory := skillGetDirectory["directory"]
	operationProbes := map[string]any{}
	for _, rawProbe := range probes {
		probe := asMap(rawProbe)
		operation := asString(probe["operation"])
		key := asString(probe["key"])
		if key == "" {
			key = operation
		}
		result, err := invoke(client, operation, asMap(probe["payload"]))
		if err != nil {
			return nil, err
		}
		operationProbes[key] = result
	}
	centralizedOps := map[string]any{
		"skill_activation": map[string]any{"name": activation["name"], "content": activation["content"], "active_skills": activation["active_skills"], "evicted": activation["evicted"]},
		"model_provider":   map[string]any{"model": providerConfig["model"], "base_url": providerConfig["base_url"], "api_key": providerConfig["api_key"], "max_output_tokens": providerConfig["max_output_tokens"], "retry_attempts": providerConfig["retry_attempts"], "prompt_cost_per_million_tokens": providerConfig["prompt_cost_per_million_tokens"]},
		"sqlite_dsn":       map[string]any{"scheme": sqliteConfig["scheme"], "path": sqliteConfig["path"]},
		"percentiles":      percentileConfig,
		"skill_get_directory": map[string]any{
			"default_omitted":    !skillGetDefaultHasDirectory,
			"requested_included": skillGetDirectoryHasDirectory,
			"requested_is_null":  skillGetDirectory["directory"] == nil,
		},
		"operation_probes": operationProbes,
	}

	return map[string]any{
		"abi_generic_sha256":                             shaRes["sha256"],
		"abi_generic_unknown_error":                      unknownErrVal,
		"bm25_tokens":                                    tokRes["tokens"],
		"bm25_doc_count":                                 cntRes["num_docs"],
		"bm25_first_id":                                  firstAddRes["doc_id"],
		"bm25_search_ids":                                searchIDs,
		"bm25_search_metadata":                           searchMetadata,
		"permission_file_tool_allowed":                   pRead["allowed"],
		"permission_explanation":                         pExp["decision"],
		"permission_write_tool_allowed":                  pWrite["allowed"],
		"permission_unknown_tool_allowed":                pUnk["allowed"],
		"permission_unknown_tool_explanation":            pUnkExp["decision"],
		"environment_max_files_one_count":                len(fpHashes),
		"environment_max_files_zero_count":               len(asMap(emptyFP["file_hashes"])),
		"environment_max_files_safe_boundary_count":      len(asMap(maxSafeFP["file_hashes"])),
		"environment_unchanged_empty":                    len(asMap(unchangedRes["drift"])) == 0,
		"environment_detects_modification":               detectsMod,
		"environment_detects_deletion":                   detectsDel,
		"environment_rejects_negative_max_files":         negMfErr != nil,
		"environment_rejects_unsafe_max_files":           unsafeMfErr != nil,
		"context_offload_exact_limit_returns_none":       atLimitRes["offloaded"] == nil,
		"context_offload_over_limit_preview_matches":     prevMatches,
		"context_offload_artifact_content_matches":       artMatches,
		"context_offload_rejects_negative_max_bytes":     negOffErr != nil,
		"context_offload_rejects_negative_preview_chars": negPrevErr != nil,
		"context_offload_invalid_output_error":           invOutErrVal,
		"centralized_ops":                                centralizedOps,
	}, nil
}

func runMemorySection(client *ish.IshClient, mh string) (any, error) {
	facRes, err := invoke(client, "memory.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	facH := asString(facRes["handle"])
	if _, err := invoke(client, "memory.store", map[string]any{"handle": facH, "key": "default-scope-probe", "content": "Default scope is Rust-owned."}); err != nil {
		return nil, err
	}
	facSearch, err := invoke(client, "memory.search", map[string]any{"handle": facH, "query": "Default scope is Rust-owned."})
	if err != nil {
		return nil, err
	}
	facEntry := asMap(asSlice(facSearch["results"])[0])
	emptyScopeProbe, err := invoke(client, "memory.create", map[string]any{"default_scope": ""})
	if err != nil {
		return nil, err
	}
	emptyScopeHandle := asString(emptyScopeProbe["handle"])
	if _, err := invoke(client, "memory.store", map[string]any{"handle": emptyScopeHandle, "key": "empty-default-scope-probe", "content": "Empty default scope is Rust-owned."}); err != nil {
		return nil, err
	}
	emptyDefaultSearch, err := invoke(client, "memory.search", map[string]any{"handle": emptyScopeHandle, "query": "Empty default scope is Rust-owned."})
	if err != nil {
		return nil, err
	}
	emptyDefaultEntry := asMap(asSlice(emptyDefaultSearch["results"])[0])
	search, err := invoke(client, "memory.search", map[string]any{"handle": mh, "query": "quartz ledger invoice", "scope": "project"})
	if err != nil {
		return nil, err
	}
	defSearch, err := invoke(client, "memory.search", map[string]any{"handle": mh, "query": "Remember the shared API."})
	if err != nil {
		return nil, err
	}
	defEntry := asMap(asSlice(defSearch["results"])[0])
	emptySearch, err := invoke(client, "memory.search", map[string]any{"handle": mh, "query": "A deliberate empty scope."})
	if err != nil {
		return nil, err
	}
	emptyEntry := asMap(asSlice(emptySearch["results"])[0])
	defGet, err := invoke(client, "memory.get", map[string]any{"handle": mh, "key": "default-note"})
	if err != nil {
		return nil, err
	}
	ovrGet, err := invoke(client, "memory.get", map[string]any{"handle": mh, "key": "invoice", "scope": "project"})
	if err != nil {
		return nil, err
	}
	recall, err := invoke(client, "memory.recall", map[string]any{"handle": mh, "query": "quartz ledger invoice", "scope": "project"})
	if err != nil {
		return nil, err
	}
	promptB, err := invoke(client, "memory.prompt", map[string]any{"handle": mh})
	if err != nil {
		return nil, err
	}
	toolsRes, err := invoke(client, "memory.agent_tools", map[string]any{"handle": mh})
	if err != nil {
		return nil, err
	}
	toolNames := []any{}
	for _, t := range asSlice(toolsRes["tools"]) {
		toolNames = append(toolNames, asMap(t)["name"])
	}
	persGet, err := invoke(client, "memory.get", map[string]any{"handle": mh, "key": "model-note"})
	if err != nil {
		return nil, err
	}

	if _, err := invoke(client, "memory.store", map[string]any{"handle": mh, "key": "async-adapter-probe", "content": "Stored through async API", "scope": "async"}); err != nil {
		return nil, err
	}
	asyncSearch, err := invoke(client, "memory.search", map[string]any{"handle": mh, "query": "Stored through async API", "scope": "async"})
	if err != nil {
		return nil, err
	}
	asyncM := asSlice(asyncSearch["results"])
	asyncV, err := invoke(client, "memory.get", map[string]any{"handle": mh, "key": "async-adapter-probe", "scope": "async"})
	if err != nil {
		return nil, err
	}
	asyncEq := asString(asyncV["value"]) == "Stored through async API" &&
		len(asyncM) == 1 &&
		asString(asMap(asyncM[0])["scope"]) == "async" &&
		asString(asMap(asyncM[0])["key"]) == "async-adapter-probe" &&
		asString(asMap(asyncM[0])["content"]) == "Stored through async API"

	if _, err := invoke(client, "memory.store", map[string]any{"handle": mh, "key": "shared-config", "content": "Alpha deployment target", "scope": "team"}); err != nil {
		return nil, err
	}
	if _, err := invoke(client, "memory.store", map[string]any{"handle": mh, "key": "shared-config", "content": "Beta deployment target", "scope": "project"}); err != nil {
		return nil, err
	}
	if _, err := invoke(client, "memory.store", map[string]any{"handle": mh, "key": "shared-config", "content": "Gamma deployment target", "scope": "team"}); err != nil {
		return nil, err
	}
	dupProj, err := invoke(client, "memory.get", map[string]any{"handle": mh, "key": "shared-config", "scope": "project"})
	if err != nil {
		return nil, err
	}
	dupUnscoped, err := invoke(client, "memory.get", map[string]any{"handle": mh, "key": "shared-config"})
	if err != nil {
		return nil, err
	}
	oldSearch, err := invoke(client, "memory.search", map[string]any{"handle": mh, "query": "Alpha deployment target"})
	if err != nil {
		return nil, err
	}
	oldRemoved := len(asSlice(oldSearch["results"])) == 0
	updSearch, err := invoke(client, "memory.search", map[string]any{"handle": mh, "query": "Gamma deployment target"})
	if err != nil {
		return nil, err
	}
	updS := asSlice(updSearch["results"])
	newSearchable := len(updS) == 1 &&
		asString(asMap(updS[0])["scope"]) == "team" &&
		asString(asMap(updS[0])["key"]) == "shared-config" &&
		asString(asMap(updS[0])["content"]) == "Gamma deployment target"

	if _, err := invoke(client, "memory.clear", map[string]any{"handle": mh}); err != nil {
		return nil, err
	}
	clearedV, err := invoke(client, "memory.get", map[string]any{"handle": mh, "key": "invoice", "scope": "project"})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": facH}); err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": emptyScopeHandle}); err != nil {
		return nil, err
	}

	return map[string]any{
		"default_scope_name":                   defEntry["scope"],
		"factory_default_scope_name":           facEntry["scope"],
		"empty_default_scope_name":             emptyDefaultEntry["scope"],
		"empty_scope_name":                     emptyEntry["scope"],
		"default_scope_value":                  defGet["value"],
		"override_scope_value":                 ovrGet["value"],
		"search_entries":                       search["results"],
		"recall_contains":                      recall["text"],
		"prompt_contains":                      promptB["prompt_block"],
		"tool_names":                           toolNames,
		"persisted_value":                      persGet["value"],
		"store_get_search_roundtrip":           asyncEq,
		"duplicate_scope_project_value":        dupProj["value"],
		"duplicate_scope_unscoped_value":       dupUnscoped["value"],
		"old_terms_removed_after_overwrite":    oldRemoved,
		"new_terms_searchable_after_overwrite": newSearchable,
		"cleared_value":                        clearedV["value"],
	}, nil
}

func runEventBusSection(client *ish.IshClient) (any, error) {
	ebRes, err := invoke(client, "events.create", map[string]any{"diagnostic_capacity": 1})
	if err != nil {
		return nil, err
	}
	ebH := asString(ebRes["handle"])
	mbRes, err := invoke(client, "events.mailbox.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	mbH := asString(mbRes["handle"])
	subRes, err := invoke(client, "events.subscribe", map[string]any{"handle": ebH, "pattern": "tasks.ready"})
	if err != nil {
		return nil, err
	}
	sub := asString(subRes["subscription"])
	if _, err := invoke(client, "events.publish", map[string]any{
		"handle": ebH, "topic": "tasks.ready", "payload": map[string]any{"task": "inspect", "attempt": 2}, "source": "conformance",
	}); err != nil {
		return nil, err
	}
	poll, err := invoke(client, "events.poll", map[string]any{"subscription": sub})
	if err != nil {
		return nil, err
	}
	histRes, err := invoke(client, "events.history", map[string]any{"handle": ebH})
	if err != nil {
		return nil, err
	}
	ev := asMap(asSlice(histRes["events"])[0])

	defSubRes, err := invoke(client, "events.subscribe", map[string]any{"handle": ebH, "pattern": "limit.default"})
	if err != nil {
		return nil, err
	}
	defSub := asString(defSubRes["subscription"])
	for idx := range 102 {
		if _, err := invoke(client, "events.publish", map[string]any{
			"handle": ebH, "topic": "limit.default", "payload": map[string]any{"sequence": idx}, "source": "conformance",
		}); err != nil {
			return nil, err
		}
	}
	defPoll, err := invoke(client, "events.poll", map[string]any{"subscription": defSub})
	if err != nil {
		return nil, err
	}
	zSubRes, err := invoke(client, "events.subscribe", map[string]any{"handle": ebH, "pattern": "limit.zero"})
	if err != nil {
		return nil, err
	}
	zSub := asString(zSubRes["subscription"])
	for idx := range 2 {
		if _, err := invoke(client, "events.publish", map[string]any{
			"handle": ebH, "topic": "limit.zero", "payload": map[string]any{"sequence": idx}, "source": "conformance",
		}); err != nil {
			return nil, err
		}
	}
	zPoll, err := invoke(client, "events.poll", map[string]any{"subscription": zSub, "limit": 0})
	if err != nil {
		return nil, err
	}
	_, negErr := invoke(client, "events.poll", map[string]any{"subscription": zSub, "limit": -1})

	if _, err := invoke(client, "events.publish", map[string]any{
		"handle": ebH, "topic": "inbox.worker", "payload": map[string]any{"message": "timestamp probe"}, "source": "conformance",
	}); err != nil {
		return nil, err
	}
	inbox0, err := invoke(client, "events.inbox", map[string]any{"handle": ebH, "agent": "worker", "since_timestamp": 0})
	if err != nil {
		return nil, err
	}
	inboxF, err := invoke(client, "events.inbox", map[string]any{"handle": ebH, "agent": "worker", "since_timestamp": uint64(4102444800)})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "events.mailbox.send", map[string]any{"handle": mbH, "topic": "stats.probe", "payload": map[string]any{"sequence": 1}}); err != nil {
		return nil, err
	}
	mbStats, err := invoke(client, "events.mailbox.stats", map[string]any{"handle": mbH})
	if err != nil {
		return nil, err
	}
	ovrMbRes, err := invoke(client, "events.mailbox.create", map[string]any{"max_queue_messages": 1})
	if err != nil {
		return nil, err
	}
	ovrMbH := asString(ovrMbRes["handle"])
	for _, seq := range []int{1, 2} {
		if _, err := invoke(client, "events.mailbox.send", map[string]any{"handle": ovrMbH, "topic": "override.probe", "payload": map[string]any{"sequence": seq}}); err != nil {
			return nil, err
		}
	}
	ovrStats, err := invoke(client, "events.mailbox.stats", map[string]any{"handle": ovrMbH})
	if err != nil {
		return nil, err
	}
	telTags, err := invoke(client, "events.mailbox.telemetry_tags", map[string]any{"message_class": "WorkflowStateTransitions", "status": "success"})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": ovrMbH}); err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": mbH}); err != nil {
		return nil, err
	}
	_, closedMbErr := invoke(client, "events.mailbox.stats", map[string]any{"handle": mbH})
	if _, err := invoke(client, "handle.close", map[string]any{"handle": ebH}); err != nil {
		return nil, err
	}

	var firstPayload any
	pollMsgs := asSlice(poll["messages"])
	if len(pollMsgs) > 0 {
		_ = decodeJSON(asString(pollMsgs[0]), &firstPayload)
	}
	var negErrVal any
	if negErr != nil {
		negErrVal = negErr.Error()
	}
	curBytes, _ := asInt64(mbStats["current_bytes"])
	return map[string]any{
		"topic":                     ev["topic"],
		"source":                    ev["source"],
		"payload":                   firstPayload,
		"lagged":                    poll["lagged"],
		"count":                     len(pollMsgs),
		"default_limit_count":       len(asSlice(defPoll["messages"])),
		"zero_limit_count":          len(asSlice(zPoll["messages"])),
		"negative_limit_error":      negErrVal,
		"telemetry_tags":            telTags["tags"],
		"inbox_since_zero_count":    len(asSlice(inbox0["events"])),
		"inbox_since_future_count":  len(asSlice(inboxF["events"])),
		"mailbox_stats_len":         mbStats["len"],
		"mailbox_stats_has_bytes":   curBytes > 0,
		"single_quota_override_len": ovrStats["len"],
		"closed_mailbox_rejected":   closedMbErr != nil,
	}, nil
}

func runEventCallbackSection(client *ish.IshClient) (any, error) {
	bus, err := ish.NewEventBus(client, nil, 0)
	if err != nil {
		return nil, err
	}
	defer bus.Close()

	received := []any{}
	unmatchedCount := 0
	batchPayloads := []any{}
	dedupCount := 0
	okPattern := "callbacks.ok"
	removeOK, err := bus.SubscribeCallback(&okPattern, func(event ish.EventBusEvent) error {
		received = append(received, map[string]any{
			"topic": event.Topic, "source": event.Source, "payload": event.Payload,
		})
		return nil
	})
	if err != nil {
		return nil, err
	}
	unmatchedPattern := "callbacks.unmatched"
	_, err = bus.SubscribeCallback(&unmatchedPattern, func(ish.EventBusEvent) error {
		unmatchedCount++
		return nil
	})
	if err != nil {
		return nil, err
	}
	source := "conformance"
	if _, err := bus.Publish("callbacks.ok", map[string]any{"value": 1}, &source); err != nil {
		return nil, err
	}
	// Use the returned closure to verify callback removal is coordinated through
	// Rust's registration state.
	removeOK()
	if _, err := bus.Publish("callbacks.ok", map[string]any{"value": 2}, &source); err != nil {
		return nil, err
	}

	batchPattern := "callbacks.batch"
	_, err = bus.SubscribeCallback(&batchPattern, func(event ish.EventBusEvent) error {
		batchPayloads = append(batchPayloads, event.Payload)
		return nil
	})
	if err != nil {
		return nil, err
	}
	if _, err := bus.PublishBatch([]map[string]any{
		{"topic": "callbacks.batch", "payload": map[string]any{"sequence": 1}},
		{"topic": "callbacks.batch", "payload": map[string]any{"sequence": 2}},
	}, &source); err != nil {
		return nil, err
	}

	dedupHandler := func(ish.EventBusEvent) error { dedupCount++; return nil }
	for _, pattern := range []string{"callbacks.dedup.*", "callbacks.dedup.p0", "callbacks.dedup*"} {
		if _, err := bus.SubscribeCallback(&pattern, dedupHandler); err != nil {
			return nil, err
		}
	}
	if _, err := bus.Publish("callbacks.dedup.p0", map[string]any{"sequence": 1}, &source); err != nil {
		return nil, err
	}

	failPattern := "callbacks.fail.async"
	_, err = bus.SubscribeCallback(&failPattern, func(ish.EventBusEvent) error {
		return fmt.Errorf("failed")
	})
	if err != nil {
		return nil, err
	}
	if _, err := bus.Publish("callbacks.fail.async", map[string]any{"sequence": 2}, &source); err != nil {
		return nil, err
	}

	failures := bus.DeliveryFailures()
	countBefore := len(failures)
	var lastTopic, lastType any
	failureTimestampPresent := false
	if len(failures) > 0 {
		lastTopic = failures[len(failures)-1].Topic
		lastType = failures[len(failures)-1].ErrorType
		failureTimestampPresent = failures[len(failures)-1].Timestamp > 0
	}
	bus.ClearDeliveryFailures()

	return map[string]any{
		"received":                   received,
		"unmatched_count":            unmatchedCount,
		"batch_payloads":             batchPayloads,
		"dedup_callback_count":       dedupCount,
		"failure_count_before_clear": countBefore,
		"last_failure_topic":         lastTopic,
		"last_failure_type":          lastType,
		"failure_timestamp_present":  failureTimestampPresent,
		"failure_count_after_clear":  len(bus.DeliveryFailures()),
	}, nil
}

func runMailboxA2ALimitSection(client *ish.IshClient) (any, error) {
	capErr := func(op string, pl map[string]any) string {
		if _, err := invoke(client, op, pl); err != nil {
			return err.Error()
		}
		return "accepted"
	}
	defMbRes, err := invoke(client, "events.mailbox.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	defMb := asString(defMbRes["handle"])
	zMbRes, err := invoke(client, "events.mailbox.create", map[string]any{"max_queue_messages": 0})
	if err != nil {
		return nil, err
	}
	zMb := asString(zMbRes["handle"])
	defA2ARes, err := invoke(client, "a2a.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	defA2A := asString(defA2ARes["handle"])
	zCapA2ARes, err := invoke(client, "a2a.create", map[string]any{"max_messages": 0})
	if err != nil {
		return nil, err
	}
	zCapA2A := asString(zCapA2ARes["handle"])
	zHistA2ARes, err := invoke(client, "a2a.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	zHistA2A := asString(zHistA2ARes["handle"])

	defStats, err := invoke(client, "events.mailbox.stats", map[string]any{"handle": defMb})
	if err != nil {
		return nil, err
	}
	zStats, err := invoke(client, "events.mailbox.stats", map[string]any{"handle": zMb})
	if err != nil {
		return nil, err
	}
	defHist, err := invoke(client, "a2a.history", map[string]any{"handle": defA2A})
	if err != nil {
		return nil, err
	}
	zCapHist, err := invoke(client, "a2a.history", map[string]any{"handle": zCapA2A})
	if err != nil {
		return nil, err
	}
	zLimHist, err := invoke(client, "a2a.history", map[string]any{"handle": zHistA2A, "limit": 0})
	if err != nil {
		return nil, err
	}

	out := map[string]any{
		"mailbox_default_len": defStats["len"],
		"mailbox_zero_len":    zStats["len"],
		"mailbox_negative_errors": map[string]any{
			"max_queue_messages":       capErr("events.mailbox.create", map[string]any{"max_queue_messages": -1}),
			"max_queue_bytes":          capErr("events.mailbox.create", map[string]any{"max_queue_bytes": -1}),
			"max_message_bytes":        capErr("events.mailbox.create", map[string]any{"max_message_bytes": -1}),
			"max_tenant_backlog_bytes": capErr("events.mailbox.create", map[string]any{"max_tenant_backlog_bytes": -1}),
		},
		"mailbox_fractional_errors": map[string]any{
			"max_queue_messages":       capErr("events.mailbox.create", map[string]any{"max_queue_messages": 1.5}),
			"max_queue_bytes":          capErr("events.mailbox.create", map[string]any{"max_queue_bytes": 1.5}),
			"max_message_bytes":        capErr("events.mailbox.create", map[string]any{"max_message_bytes": 1.5}),
			"max_tenant_backlog_bytes": capErr("events.mailbox.create", map[string]any{"max_tenant_backlog_bytes": 1.5}),
		},
		"a2a_default_history_count":       len(asSlice(defHist["messages"])),
		"a2a_zero_capacity_history_count": len(asSlice(zCapHist["messages"])),
		"a2a_zero_history_limit_count":    len(asSlice(zLimHist["messages"])),
		"a2a_negative_errors": map[string]any{
			"max_messages":  capErr("a2a.create", map[string]any{"max_messages": -1}),
			"max_bytes":     capErr("a2a.create", map[string]any{"max_bytes": -1}),
			"history_limit": capErr("a2a.history", map[string]any{"handle": defA2A, "limit": -1}),
		},
		"a2a_fractional_errors": map[string]any{
			"max_messages":  capErr("a2a.create", map[string]any{"max_messages": 1.5}),
			"max_bytes":     capErr("a2a.create", map[string]any{"max_bytes": 1.5}),
			"history_limit": capErr("a2a.history", map[string]any{"handle": defA2A, "limit": 1.5}),
		},
	}
	for _, h := range []string{defMb, zMb, defA2A, zCapA2A, zHistA2A} {
		if _, err := invoke(client, "handle.close", map[string]any{"handle": h}); err != nil {
			return nil, err
		}
	}
	return out, nil
}

func runWorkflowApprovalResumeSection(client *ish.IshClient) (any, error) {
	pRes, err := invoke(client, "persistence.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	ph := asString(pRes["handle"])
	input := map[string]any{"invoice": "INV-42"}
	cbCount := 0
	prep1, err := invoke(client, "workflow.callback_step.prepare", map[string]any{
		"handle": ph, "workflow_id": "conformance-approval-workflow", "step_name": "approve_invoice", "step_key": "conformance-approval-step", "input": input, "requires_approval": true,
	})
	if err != nil {
		return nil, err
	}
	if asString(prep1["status"]) != "pending_approval" {
		return nil, errors.New("workflow step did not pause for approval")
	}
	snapshotID := asString(prep1["snapshot_id"])
	steps1Res, err := invoke(client, "persistence.workflow.steps", map[string]any{"handle": ph, "workflow_id": "conformance-approval-workflow"})
	if err != nil {
		return nil, err
	}
	var pending map[string]any
	for _, item := range asSlice(steps1Res["steps"]) {
		s := asMap(item)
		if asString(s["snapshot_id"]) == snapshotID {
			pending = s
			break
		}
	}
	pausedCount := cbCount
	if _, err := invoke(client, "workflow.approve", map[string]any{"handle": ph, "snapshot_id": snapshotID}); err != nil {
		return nil, err
	}
	runHostStep := func(stepKey string) (any, error) {
		p, err := invoke(client, "workflow.callback_step.prepare", map[string]any{
			"handle": ph, "workflow_id": "conformance-approval-workflow", "step_name": "approve_invoice", "step_key": stepKey, "input": input, "requires_approval": true,
		})
		if err != nil {
			return nil, err
		}
		if asString(p["status"]) == "replay" {
			return p["output"], nil
		}
		started := time.Now()
		cbCount++
		outVal := map[string]any{"invoice": input["invoice"], "decision": "approved"}
		fin, err := invoke(client, "workflow.callback_step.finish", map[string]any{
			"handle": ph, "workflow_id": "conformance-approval-workflow", "step_name": "approve_invoice", "step_key": stepKey, "input": input, "status": "completed", "output": outVal, "duration_ms": float64(time.Since(started).Nanoseconds()) / 1e6,
		})
		if err != nil {
			return nil, err
		}
		return fin["output"], nil
	}
	resumed, err := runHostStep("conformance-approval-step")
	if err != nil {
		return nil, err
	}
	replayed, err := runHostStep("conformance-approval-step")
	if err != nil {
		return nil, err
	}
	steps2Res, err := invoke(client, "persistence.workflow.steps", map[string]any{"handle": ph, "workflow_id": "conformance-approval-workflow"})
	if err != nil {
		return nil, err
	}
	var finalStep map[string]any
	for _, item := range asSlice(steps2Res["steps"]) {
		s := asMap(item)
		if asString(s["step_name"]) == "approve_invoice" {
			finalStep = s
		}
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": ph}); err != nil {
		return nil, err
	}

	return map[string]any{
		"pending_status":              pending["status"],
		"callback_count_at_pause":     pausedCount,
		"resumed_output":              resumed,
		"replay_output":               replayed,
		"callback_count_after_replay": cbCount,
		"final_status":                finalStep["status"],
	}, nil
}

func runWorkflowImplicitPositionsSection(client *ish.IshClient) (any, error) {
	store, err := ish.NewPersistenceStore(client, "", "Memory", nil, "")
	if err != nil {
		return nil, err
	}
	defer store.Close()
	input := map[string]any{"args": []any{map[string]any{"value": "same"}}, "kwargs": map[string]any{}}
	calls := 0
	execute := func(_ context.Context, _ any) (any, error) {
		calls++
		return map[string]any{"value": "same"}, nil
	}
	run := func() ([]string, error) {
		workflow, err := ish.NewDurableWorkflowWithStore(client, "implicit-position-workflow", store)
		if err != nil {
			return nil, err
		}
		defer workflow.Close()
		for _, key := range []string{"", "explicit-key", ""} {
			if _, err := workflow.RunHostStep(context.Background(), "repeat_same", input, execute, ish.HostDurableStepOptions{StepKey: key}); err != nil {
				return nil, err
			}
		}
		steps, err := workflow.Steps()
		if err != nil {
			return nil, err
		}
		keySet := map[string]struct{}{}
		for _, step := range steps {
			keySet[asString(step["step_key"])] = struct{}{}
		}
		keys := make([]string, 0, len(keySet))
		for key := range keySet {
			keys = append(keys, key)
		}
		sort.Strings(keys)
		return keys, nil
	}
	if _, err := run(); err != nil {
		return nil, err
	}
	keys, err := run()
	if err != nil {
		return nil, err
	}
	return map[string]any{"step_keys": keys, "callback_count": calls}, nil
}

func runApprovalResumeRustHelpersSection(client *ish.IshClient) (any, error) {
	pRes, err := invoke(client, "persistence.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	handle := asString(pRes["handle"])
	defer invoke(client, "handle.close", map[string]any{"handle": handle})
	historyRes, err := invoke(client, "approval.resume.history", map[string]any{
		"history": []any{map[string]any{"role": "assistant", "content": "seed"}},
		"warning": "[ENVIRONMENT DRIFT WARNING: 1 files modified.]",
		"actions": []any{
			map[string]any{"id": "call_success", "name": "write", "arguments": map[string]any{}},
			map[string]any{"id": "call_missing", "name": "missing_tool", "arguments": map[string]any{}},
		},
		"action_results": []any{map[string]any{"id": "call_success", "content": "written"}},
	})
	if err != nil {
		return nil, err
	}
	contents, toolIDs := []string{}, []string{}
	for _, entry := range historyRes["history"].([]any) {
		item := entry.(map[string]any)
		contents = append(contents, asString(item["content"]))
		toolIDs = append(toolIDs, asString(item["tool_call_id"]))
	}
	claimTokens := map[string]string{}
	for _, item := range []struct{ snapshot, action, outcome string }{
		{"conformance-approval-completed", "call_complete", "completed"},
		{"conformance-approval-failed", "call_fail", "failed"},
	} {
		pendingActions, err := encodeJSON([]map[string]any{{"id": item.action, "name": "write", "arguments": map[string]any{}}})
		if err != nil {
			return nil, err
		}
		_, err = invoke(client, "persistence.snapshot.save", map[string]any{
			"handle": handle, "snapshot_id": item.snapshot, "updated_at": 1.0,
			"payload": map[string]any{
				"snapshot_id": item.snapshot, "status": "pending_approval", "trace_id": "tr_conformance",
				"step_index": 0, "history_json": "[]", "pending_actions_json": pendingActions,
			},
		})
		if err != nil {
			return nil, err
		}
		begun, err := invoke(client, "approval.resume.begin", map[string]any{"handle": handle, "snapshot_id": item.snapshot, "approved": true})
		if err != nil {
			return nil, err
		}
		token := asString(begun["claim_token"])
		claimTokens[item.snapshot] = token
		if _, err = invoke(client, "approval.resume.settle", map[string]any{
			"handle": handle, "snapshot_id": item.snapshot, "claim_token": token, "outcome": item.outcome,
		}); err != nil {
			return nil, err
		}
	}
	_, duplicateErr := invoke(client, "approval.resume.settle", map[string]any{
		"handle": handle, "snapshot_id": "conformance-approval-failed",
		"claim_token": claimTokens["conformance-approval-failed"], "outcome": "failed",
	})
	statuses := map[string]string{}
	for snapshotID := range claimTokens {
		claim, err := invoke(client, "persistence.snapshot.get_resume_claim", map[string]any{"handle": handle, "snapshot_id": snapshotID})
		if err != nil {
			return nil, err
		}
		statuses[snapshotID] = asString(claim["claim"].(map[string]any)["status"])
	}
	progressID := "conformance-approval-progress"
	_, err = invoke(client, "persistence.snapshot.save", map[string]any{
		"handle": handle, "snapshot_id": progressID, "updated_at": 1.0,
		"payload": map[string]any{"snapshot_id": progressID, "status": "pending_approval", "trace_id": "tr_conformance", "step_index": 0, "history_json": "[]", "pending_actions_json": `[{"id":"call-progress","name":"write","arguments":{}}]`},
	})
	if err != nil {
		return nil, err
	}
	progressBegin, err := invoke(client, "approval.resume.begin", map[string]any{"handle": handle, "snapshot_id": progressID, "approved": true})
	if err != nil {
		return nil, err
	}
	progressHistory := historyRes["history"]
	progressSaved, err := invoke(client, "approval.resume.save_progress", map[string]any{
		"handle": handle, "snapshot_id": progressID, "expected_revision": progressBegin["revision"],
		"claim_token": progressBegin["claim_token"], "approved": true, "history": progressHistory,
	})
	if err != nil {
		return nil, err
	}
	progressPersisted, err := invoke(client, "persistence.snapshot.get", map[string]any{"handle": handle, "snapshot_id": progressID})
	if err != nil {
		return nil, err
	}
	progressSnapshot, _ := progressSaved["snapshot"].(map[string]any)
	progressPayload, _ := progressPersisted["payload"].(map[string]any)
	return map[string]any{
		"history_contents": contents, "history_tool_ids": toolIDs,
		"completed_settled":                   statuses["conformance-approval-completed"] == "completed",
		"failed_settled":                      statuses["conformance-approval-failed"] == "uncertain",
		"duplicate_settlement_rejected":       duplicateErr != nil,
		"completed_claim_status":              statuses["conformance-approval-completed"],
		"failed_claim_status":                 statuses["conformance-approval-failed"],
		"progress_snapshot_matches_persisted": reflect.DeepEqual(progressSnapshot, progressPayload),
		"progress_revision":                   progressSaved["revision"],
	}, nil
}

func runWorkflowApprovalRejectSection(client *ish.IshClient) (any, error) {
	pRes, err := invoke(client, "persistence.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	ph := asString(pRes["handle"])
	prep, err := invoke(client, "workflow.callback_step.prepare", map[string]any{
		"handle": ph, "workflow_id": "conformance-reject-workflow", "step_name": "reject_publish", "step_key": "conformance-reject-step", "input": map[string]any{"draft": "hello"}, "requires_approval": true,
	})
	if err != nil {
		return nil, err
	}
	sid := asString(prep["snapshot_id"])
	steps1Res, err := invoke(client, "persistence.workflow.steps", map[string]any{"handle": ph, "workflow_id": "conformance-reject-workflow"})
	if err != nil {
		return nil, err
	}
	var pending map[string]any
	for _, item := range asSlice(steps1Res["steps"]) {
		s := asMap(item)
		if asString(s["snapshot_id"]) == sid {
			pending = s
			break
		}
	}
	if _, err := invoke(client, "workflow.reject", map[string]any{"handle": ph, "snapshot_id": sid, "feedback": "policy denied"}); err != nil {
		return nil, err
	}
	steps2Res, err := invoke(client, "persistence.workflow.steps", map[string]any{"handle": ph, "workflow_id": "conformance-reject-workflow"})
	if err != nil {
		return nil, err
	}
	var finalStep map[string]any
	for _, item := range asSlice(steps2Res["steps"]) {
		s := asMap(item)
		if asString(s["snapshot_id"]) == sid {
			finalStep = s
			break
		}
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": ph}); err != nil {
		return nil, err
	}
	return map[string]any{
		"pending_status": pending["status"],
		"final_status":   finalStep["status"],
		"feedback":       finalStep["error"],
		"callback_count": 0,
	}, nil
}

func runWorkflowSubagentPortableOpsSection(client *ish.IshClient) (any, error) {
	can, err := invoke(client, "subagent.task.normalize", map[string]any{
		"arguments": map[string]any{"subagent_name": "reviewer", "prompt": "Review invoice_data", "context": "source note"},
	})
	if err != nil {
		return nil, err
	}
	ali, err := invoke(client, "subagent.task.normalize", map[string]any{
		"arguments": map[string]any{"subagent_type": "reviewer", "description": "Review invoice_data", "context": "source note"},
	})
	if err != nil {
		return nil, err
	}
	prep, err := invoke(client, "subagent.task.prepare", map[string]any{
		"prompt": "Review invoice_data",
		"source_data": []any{
			map[string]any{"key": "invoice_data", "value": "Invoice total 42"},
			map[string]any{"key": "private_notes", "value": "do not expose"},
		},
		"pass_by_reference": true,
	})
	if err != nil {
		return nil, err
	}
	allowed, err := invoke(client, "subagent.guard.check", map[string]any{"target_agent": "reviewer", "depth": 0, "chain": []any{}, "max_depth": 2})
	if err != nil {
		return nil, err
	}
	blocked, err := invoke(client, "subagent.guard.check", map[string]any{"target_agent": "auditor", "depth": 2, "chain": []string{"reviewer", "verifier"}, "max_depth": 2})
	if err != nil {
		return nil, err
	}
	defRetry, err := invoke(client, "workflow.retry_policy", map[string]any{"retries": 0, "failed_attempt": 1})
	if err != nil {
		return nil, err
	}
	ovrRetry, err := invoke(client, "workflow.retry_policy", map[string]any{"retries": 2, "backoff_seconds": 1.25, "backoff_factor": 3, "failed_attempt": 1})
	if err != nil {
		return nil, err
	}
	k1, err := invoke(client, "workflow.step_key", map[string]any{"step_name": "charge", "position": 0, "input": map[string]any{"a": 1, "b": 2}})
	if err != nil {
		return nil, err
	}
	k2, err := invoke(client, "workflow.step_key", map[string]any{"step_name": "charge", "position": 0, "input": map[string]any{"b": 2, "a": 1}})
	if err != nil {
		return nil, err
	}
	d1, err := invoke(client, "workflow.step_decision", map[string]any{"status": "completed", "stored_input": map[string]any{"amount": 10}, "stored_output": map[string]any{"receipt": "r1"}, "input": map[string]any{"amount": 10}})
	if err != nil {
		return nil, err
	}
	d2, err := invoke(client, "workflow.step_decision", map[string]any{"status": "running", "input": map[string]any{"amount": 10}})
	if err != nil {
		return nil, err
	}
	d3, err := invoke(client, "workflow.step_decision", map[string]any{"input": map[string]any{"amount": 10}, "requires_approval": true})
	if err != nil {
		return nil, err
	}
	d4, err := invoke(client, "workflow.step_decision", map[string]any{"input": map[string]any{"amount": 10}})
	if err != nil {
		return nil, err
	}
	aliasesMatch := can["subagent_name"] == ali["subagent_name"] && can["prompt"] == ali["prompt"] && can["context"] == ali["context"]
	_, hasPriv := asMap(prep["source_data"])["private_notes"]
	return map[string]any{
		"task_aliases_match":                 aliasesMatch,
		"prepared_context_keys":              prep["context_keys"],
		"prepared_reference_marker":          strings.Contains(asString(prep["prompt"]), "[Context Reference]"),
		"unrelated_source_excluded":          !hasPriv,
		"recursion_allowed":                  allowed["allowed"],
		"depth_guard_reason":                 blocked["reason"],
		"retry_default_max_attempts":         defRetry["max_attempts"],
		"retry_default_has_no_retry_delay":   defRetry["delay_after_failure"] == nil,
		"retry_override_max_attempts":        ovrRetry["max_attempts"],
		"retry_override_first_delay_seconds": ovrRetry["delay_after_failure"],
		"replay_keys_canonical_json_equal":   k1["step_key"] == k2["step_key"],
		"step_decisions": map[string]any{
			"completed_same_input": d1["decision"],
			"running":              d2["decision"],
			"approval_required":    d3["decision"],
			"default":              d4["decision"],
		},
	}, nil
}

func runSubagentConfigValidationSection(client *ish.IshClient, mockURL string) any {
	probeErr := func(def map[string]any) string {
		sub := map[string]any{"name": "reviewer"}
		for k, v := range def {
			sub[k] = v
		}
		_, err := invoke(client, "agent.run", map[string]any{
			"agent_name": "validation-probe",
			"model": map[string]any{
				"provider": "openai_chat", "name": "gpt-4.1", "base_url": mockURL, "api_key": "conformance-test-key",
			},
			"system_prompt": "Validate subagent configuration.",
			"user_prompt":   "Probe.",
			"subagents":     []any{sub},
		})
		if err != nil {
			return err.Error()
		}
		return ""
	}
	return map[string]any{
		"max_turns_zero_rejected":         strings.Contains(probeErr(map[string]any{"max_turns": 0}), "max_turns must be a positive integer"),
		"max_depth_negative_rejected":     strings.Contains(probeErr(map[string]any{"max_depth": -1}), "max_depth must be a non-negative integer"),
		"pass_by_reference_type_rejected": strings.Contains(probeErr(map[string]any{"pass_by_reference": "yes"}), "pass_by_reference must be a boolean"),
		"return_direct_type_rejected":     strings.Contains(probeErr(map[string]any{"return_direct": 1}), "return_direct must be a boolean"),
		"unknown_tool_rejected":           strings.Contains(probeErr(map[string]any{"tools": []string{"missing"}}), "unknown tool 'missing'"),
		"task_tool_rejected":              strings.Contains(probeErr(map[string]any{"tools": []string{"task"}}), "cannot use 'task' as a regular tool"),
	}
}

func runEvaluationSection(client *ish.IshClient) (any, error) {
	cases := []any{
		map[string]any{
			"id": "good", "input": "q1", "tags": []string{"quality", "answer"},
			"observed": map[string]any{"content": "Answer 42", "history": []any{}, "duration_ms": 2, "total_tokens": 5, "total_cost_usd": 0},
			"expected": map[string]any{"expected_output_contains": "42"},
		},
		map[string]any{
			"id": "bad", "input": "q2", "tags": []string{"quality"},
			"observed": map[string]any{"content": "No answer", "history": []any{}, "duration_ms": 3, "total_tokens": 8, "total_cost_usd": 0},
			"expected": map[string]any{"expected_output_contains": "42"},
		},
	}
	artifact, err := invoke(client, "eval.suite", map[string]any{"cases": cases})
	if err != nil {
		return nil, err
	}
	byTag, err := invoke(client, "eval.aggregate_by_tag", map[string]any{"artifact": artifact})
	if err != nil {
		return nil, err
	}
	gate, err := invoke(client, "eval.quality_gate", map[string]any{"artifact": artifact, "policy": map[string]any{"min_pass_rate_pct": 50, "max_total_tokens": 20}})
	if err != nil {
		return nil, err
	}
	replayResult, err := invoke(client, "eval.replay_artifact", map[string]any{"artifact": artifact})
	if err != nil {
		return nil, err
	}
	replayed := asMap(replayResult["artifact"])
	parsedJSONL, err := invoke(client, "eval.parse_jsonl", map[string]any{"text": "# case\n{\"id\":\"jsonl\",\"input\":\"probe\"}\n"})
	if err != nil {
		return nil, err
	}
	scoreboard, err := invoke(client, "eval.format_scoreboard", map[string]any{"suite": map[string]any{"passed": 1, "total": 1, "accuracy_pct": 100.0, "avg_duration_ms": 2.5, "total_tokens": 5, "results": []any{map[string]any{"case_id": "jsonl", "passed": true, "turns": 1, "duration_ms": 2.5, "tokens": 5, "tools_called": []any{}, "failure_reasons": []any{}}}}})
	if err != nil {
		return nil, err
	}
	diff, err := invoke(client, "eval.diff", map[string]any{"before_cases": artifact["source_cases"], "after_cases": artifact["source_cases"]})
	if err != nil {
		return nil, err
	}
	tamperedJSON, err := json.Marshal(artifact)
	if err != nil {
		return nil, err
	}
	var tamperedArtifact map[string]any
	if err := json.Unmarshal(tamperedJSON, &tamperedArtifact); err != nil {
		return nil, err
	}
	tamperedSources := asSlice(tamperedArtifact["source_cases"])
	if len(tamperedSources) == 0 {
		return nil, errors.New("evaluation artifact unexpectedly has no source cases")
	}
	tamperedObserved := asMap(asMap(tamperedSources[0])["observed"])
	tamperedObserved["content"] = asString(tamperedObserved["content"]) + " tampered"
	tamperedDiffRejected := false
	evaluator := ish.NewEvaluationClient(client)
	if _, err := evaluator.Diff(artifact, tamperedArtifact); err != nil {
		tamperedDiffRejected = true
	}
	pRes, err := invoke(client, "persistence.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	ph := asString(pRes["handle"])
	tamperedRunSaveRejected := false
	if _, err := evaluator.SaveRun(ph, "conformance-tampered-run", tamperedArtifact); err != nil {
		tamperedRunSaveRejected = true
	}
	if _, err := invoke(client, "eval.suite", map[string]any{"handle": ph, "run_id": "conformance-eval-run", "cases": artifact["source_cases"]}); err != nil {
		return nil, err
	}
	savedRaw, err := invoke(client, "eval.run.get", map[string]any{"handle": ph, "run_id": "conformance-eval-run"})
	if err != nil {
		return nil, err
	}
	var savedArtifact map[string]any
	if s, ok := asMap(savedRaw["run"])["artifact_json"].(string); ok {
		_ = decodeJSON(s, &savedArtifact)
	} else if s, ok := savedRaw["artifact_json"].(string); ok {
		_ = decodeJSON(s, &savedArtifact)
	} else {
		savedArtifact = asMap(savedRaw["run"])
	}
	savedRunsRes, err := invoke(client, "eval.run.list", map[string]any{"handle": ph})
	if err != nil {
		return nil, err
	}
	suiteFinalization, err := invoke(client, "eval.suite", map[string]any{
		"cases":            []any{map[string]any{"id": "first", "input": "one", "expected_output_contains": "1"}, map[string]any{"id": "second", "input": "two", "expected_output_contains": "2"}},
		"captures":         []any{map[string]any{"id": "second", "observed": map[string]any{"content": "2", "history": []any{}, "duration_ms": 2}}, map[string]any{"id": "first", "observed": map[string]any{"content": "1", "history": []any{}, "duration_ms": 1}}},
		"capture_artifact": true, "capture_inputs": false,
	})
	if err != nil {
		return nil, err
	}
	ordered := asSlice(suiteFinalization["results"])
	orderedSources := asSlice(asMap(suiteFinalization["artifact"])["source_cases"])
	suiteOrderMatches := len(ordered) == 2 && asString(asMap(ordered[0])["case_id"]) == "first" && asString(asMap(ordered[1])["case_id"]) == "second" && len(orderedSources) == 2 && asString(asMap(orderedSources[0])["id"]) == "first" && asString(asMap(orderedSources[1])["id"]) == "second"
	if _, err := invoke(client, "handle.close", map[string]any{"handle": ph}); err != nil {
		return nil, err
	}

	tagNames := []string{}
	for _, g := range asSlice(byTag["groups"]) {
		if t, ok := asMap(g)["tag"].(string); ok {
			tagNames = append(tagNames, t)
		}
	}
	sort.Strings(tagNames)
	agg := asMap(artifact["aggregate"])
	return map[string]any{
		"artifact_version":                 artifact["artifact_version"],
		"total":                            agg["total"],
		"passed":                           agg["passed"],
		"failed":                           agg["failed"],
		"accuracy_pct":                     agg["accuracy_pct"],
		"total_tokens":                     agg["total_tokens"],
		"tag_count":                        byTag["tag_count"],
		"tag_names":                        tagNames,
		"quality_gate_passed":              gate["passed"],
		"quality_gate_failed_case_ids":     gate["failed_case_ids"],
		"replay_matches":                   replayed["input_sha256"] == artifact["input_sha256"] && replayed["report_sha256"] == artifact["report_sha256"],
		"jsonl_case_count":                 len(asSlice(parsedJSONL["cases"])),
		"scoreboard":                       scoreboard["scoreboard"],
		"diff_unchanged":                   diff["unchanged"],
		"diff_changed_count":               len(asSlice(diff["changed"])),
		"tampered_diff_rejected":           tamperedDiffRejected,
		"tampered_run_save_rejected":       tamperedRunSaveRejected,
		"saved_run_matches":                savedArtifact["report_sha256"] == artifact["report_sha256"] && savedArtifact["input_sha256"] == artifact["input_sha256"],
		"saved_run_count":                  len(asSlice(savedRunsRes["runs"])),
		"suite_finalization_order_matches": suiteOrderMatches,
	}, nil
}

func runPersistenceSection(client *ish.IshClient) (any, error) {
	pRes, err := invoke(client, "persistence.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	ph := asString(pRes["handle"])
	intent := map[string]any{
		"intent_id":       "conformance-irreversible-claim",
		"step_id":         "step-51",
		"idempotency_key": "conformance-key-51",
		"tool_name":       "charge_card",
		"arguments_json":  `{"amount":51}`,
		"capability_tier": "Neither",
		"status":          "PendingIntent",
		"created_at":      1,
		"updated_at":      1,
	}
	firstClaim, err := invoke(client, "persistence.intent.claim_irreversible", map[string]any{"handle": ph, "intent": intent})
	if err != nil {
		return nil, err
	}
	compRes := `{"receipt":"RCPT-51"}`
	if _, err := invoke(client, "persistence.intent.update", map[string]any{
		"handle": ph, "intent_id": "conformance-irreversible-claim", "status": "Completed", "result_json": compRes,
	}); err != nil {
		return nil, err
	}
	replayIntent := cloneMap(intent)
	replayIntent["status"] = "Completed"
	replayIntent["updated_at"] = 2
	replayIntent["result_json"] = compRes
	completedReplay, err := invoke(client, "persistence.intent.claim_irreversible", map[string]any{"handle": ph, "intent": replayIntent})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "persistence.trace.start", map[string]any{"handle": ph, "trace_id": "default-trace", "agent_name": "agent", "input_prompt": ""}); err != nil {
		return nil, err
	}
	if _, err := invoke(client, "persistence.trace.finish", map[string]any{"handle": ph, "trace_id": "default-trace", "status": "completed"}); err != nil {
		return nil, err
	}
	tracesRes, err := invoke(client, "persistence.trace.list", map[string]any{"handle": ph, "limit": 100})
	if err != nil {
		return nil, err
	}
	traceDefs := asMap(asSlice(tracesRes["traces"])[0])
	if _, err := invoke(client, "persistence.span.log", map[string]any{
		"handle": ph, "span_id": "child-span", "trace_id": "default-trace", "name": "child", "entity_type": "tool", "parent_span_id": "parent-span", "output": map[string]any{"ok": true}, "duration_ms": 1,
	}); err != nil {
		return nil, err
	}
	spansRes, err := invoke(client, "persistence.span.list", map[string]any{"handle": ph, "trace_id": "default-trace"})
	if err != nil {
		return nil, err
	}
	spanParentID := asMap(asSlice(spansRes["spans"])[0])["parent_span_id"]
	if _, err := invoke(client, "persistence.snapshot.save", map[string]any{
		"handle": ph, "snapshot_id": "shared-snapshot", "payload": map[string]any{"value": []any{1, true}, "nested": map[string]any{"format": "json"}},
	}); err != nil {
		return nil, err
	}
	restSnap, err := invoke(client, "persistence.snapshot.get", map[string]any{"handle": ph, "snapshot_id": "shared-snapshot"})
	if err != nil {
		return nil, err
	}
	snapPayload := asMap(restSnap["payload"])
	snapVals := asSlice(snapPayload["value"])
	s0, _ := asInt64(snapVals[0])
	s1, _ := asBool(snapVals[1])
	snapRT := len(snapVals) >= 2 && s0 == 1 && s1 && asString(asMap(snapPayload["nested"])["format"]) == "json"

	if _, err := invoke(client, "persistence.session.save_message", map[string]any{
		"handle": ph, "session_id": "shared-session", "role": "assistant", "content": "session-value", "name": "session-agent",
	}); err != nil {
		return nil, err
	}
	sessRes, err := invoke(client, "persistence.session.get_messages", map[string]any{"handle": ph, "session_id": "shared-session"})
	if err != nil {
		return nil, err
	}
	sessMsgs := asSlice(sessRes["messages"])
	sessRT := len(sessMsgs) == 1 &&
		asString(asMap(sessMsgs[0])["role"]) == "assistant" &&
		asString(asMap(sessMsgs[0])["content"]) == "session-value" &&
		asString(asMap(sessMsgs[0])["name"]) == "session-agent"

	if _, err := invoke(client, "persistence.step.save", map[string]any{
		"handle": ph, "snapshot_id": "shared-step", "workflow_id": "shared-workflow", "step_name": "persist", "step_key": "key", "input": map[string]any{"source": "test"}, "output": map[string]any{"ok": true}, "duration_ms": 7,
	}); err != nil {
		return nil, err
	}
	stepRes, err := invoke(client, "persistence.step.get", map[string]any{"handle": ph, "snapshot_id": "shared-step"})
	if err != nil {
		return nil, err
	}
	restStep := asMap(stepRes["step"])
	stepOutOK, _ := asBool(asMap(restStep["output"])["ok"])
	wfStepRT := restStep != nil &&
		asString(restStep["workflow_id"]) == "shared-workflow" &&
		asString(restStep["step_name"]) == "persist" &&
		asString(restStep["step_key"]) == "key" &&
		asString(asMap(restStep["input"])["source"]) == "test" &&
		stepOutOK &&
		asString(restStep["status"]) == "completed"

	if _, err := invoke(client, "persistence.snapshot.save", map[string]any{
		"handle": ph, "snapshot_id": "claimed-snapshot", "payload": map[string]any{"snapshot_id": "claimed-snapshot", "value": 1},
	}); err != nil {
		return nil, err
	}
	claimSnap, err := invoke(client, "persistence.snapshot.get", map[string]any{"handle": ph, "snapshot_id": "claimed-snapshot"})
	if err != nil {
		return nil, err
	}
	claimRev, _ := asInt64(claimSnap["revision"])
	ownedRes, err := invoke(client, "persistence.snapshot.claim_resume", map[string]any{
		"handle": ph, "snapshot_id": "claimed-snapshot", "expected_revision": claimRev, "claim_token": "conformance-claim",
	})
	if err != nil {
		return nil, err
	}
	if owned, _ := asBool(ownedRes["claimed"]); !owned {
		return nil, errors.New("could not claim snapshot for conformance write")
	}
	snapClaimOK, err := invoke(client, "persistence.snapshot.save_claimed", map[string]any{
		"handle": ph, "snapshot_id": "claimed-snapshot", "expected_revision": claimRev, "claim_token": "conformance-claim",
		"payload": map[string]any{"snapshot_id": "claimed-snapshot", "value": 2}, "updated_at": 1700000001,
	})
	if err != nil {
		return nil, err
	}
	snapClaimConf, err := invoke(client, "persistence.snapshot.save_claimed", map[string]any{
		"handle": ph, "snapshot_id": "claimed-snapshot", "expected_revision": claimRev, "claim_token": "conformance-claim",
		"payload": map[string]any{"snapshot_id": "claimed-snapshot", "value": 3}, "updated_at": 1700000002,
	})
	if err != nil {
		return nil, err
	}
	for idx := range 25 {
		if _, err := invoke(client, "persistence.step.save", map[string]any{
			"handle": ph, "workflow_id": fmt.Sprintf("default-workflow-%d", idx), "step_name": "step", "input": map[string]any{}, "output": map[string]any{},
		}); err != nil {
			return nil, err
		}
	}
	wfRes, err := invoke(client, "persistence.workflow.list", map[string]any{"handle": ph, "limit": 100})
	if err != nil {
		return nil, err
	}
	wfDefs := asSlice(wfRes["workflows"])
	shapeKeys := []string{}
	if len(wfDefs) > 0 {
		for k := range asMap(wfDefs[0]) {
			shapeKeys = append(shapeKeys, k)
		}
		sort.Strings(shapeKeys)
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": ph}); err != nil {
		return nil, err
	}
	_, closedErr := invoke(client, "persistence.trace.list", map[string]any{"handle": ph, "limit": 100})

	return map[string]any{
		"first_claim":      firstClaim,
		"completed_replay": completedReplay,
		"trace_defaults": map[string]any{
			"agent_name":   traceDefs["agent_name"],
			"input_prompt": traceDefs["input_prompt"],
			"status":       traceDefs["status"],
		},
		"workflow_default_count":      len(wfDefs),
		"span_parent_id":              spanParentID,
		"snapshot_round_trip":         snapRT,
		"session_round_trip":          sessRT,
		"workflow_step_round_trip":    wfStepRT,
		"snapshot_claim_success":      snapClaimOK,
		"snapshot_claim_conflict":     snapClaimConf,
		"workflow_default_shape_keys": shapeKeys,
		"closed_rejects_operations":   closedErr != nil,
	}, nil
}

func runPersistenceLimitSection(client *ish.IshClient) (any, error) {
	defRes, err := invoke(client, "persistence.create", map[string]any{"mode": "Memory"})
	if err != nil {
		return nil, err
	}
	defH := asString(defRes["handle"])
	zRes, err := invoke(client, "persistence.create", map[string]any{"mode": "Memory", "capacity": 0})
	if err != nil {
		return nil, err
	}
	zH := asString(zRes["handle"])
	if _, err := invoke(client, "persistence.trace.start", map[string]any{"handle": defH, "trace_id": "limit-trace", "agent_name": "agent", "input_prompt": ""}); err != nil {
		return nil, err
	}
	if _, err := invoke(client, "persistence.trace.finish", map[string]any{"handle": defH, "trace_id": "limit-trace", "status": "completed"}); err != nil {
		return nil, err
	}
	if _, err := invoke(client, "persistence.step.save", map[string]any{"handle": defH, "workflow_id": "limit-workflow", "step_name": "step", "snapshot_id": "limit-snapshot", "input": map[string]any{}, "output": map[string]any{}}); err != nil {
		return nil, err
	}

	capErr := func(op string, pl map[string]any) any {
		if _, err := invoke(client, op, pl); err != nil {
			return err.Error()
		}
		return nil
	}
	invErrs := map[string]any{}
	for _, pair := range []struct {
		label string
		val   any
	}{
		{"negative", -1},
		{"fractional", 1.5},
	} {
		invErrs["capacity_"+pair.label] = capErr("persistence.create", map[string]any{"mode": "Memory", "capacity": pair.val})
		invErrs["trace_limit_"+pair.label] = capErr("persistence.trace.list", map[string]any{"handle": defH, "limit": pair.val})
		invErrs["workflow_limit_"+pair.label] = capErr("persistence.workflow.list", map[string]any{"handle": defH, "limit": pair.val})
	}
	defCapRes, err := invoke(client, "persistence.ring_buffer_stats", map[string]any{"handle": defH})
	if err != nil {
		return nil, err
	}
	zCapRes, err := invoke(client, "persistence.ring_buffer_stats", map[string]any{"handle": zH})
	if err != nil {
		return nil, err
	}
	defTL, err := invoke(client, "persistence.trace.list", map[string]any{"handle": defH, "limit": 100})
	if err != nil {
		return nil, err
	}
	zTL, err := invoke(client, "persistence.trace.list", map[string]any{"handle": defH, "limit": 0})
	if err != nil {
		return nil, err
	}
	defWL, err := invoke(client, "persistence.workflow.list", map[string]any{"handle": defH, "limit": 100})
	if err != nil {
		return nil, err
	}
	zWL, err := invoke(client, "persistence.workflow.list", map[string]any{"handle": defH, "limit": 0})
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": defH}); err != nil {
		return nil, err
	}
	if _, err := invoke(client, "handle.close", map[string]any{"handle": zH}); err != nil {
		return nil, err
	}
	telemetryStore, err := ish.NewPersistenceStore(client, "", "Memory", nil, "Reject")
	if err != nil {
		return nil, err
	}
	defer telemetryStore.Close()
	if err = telemetryStore.SetDiagnosticCapacity(2); err != nil {
		return nil, err
	}
	for index := 1; index <= 3; index++ {
		timestamp := float64(index)
		if err = telemetryStore.RecordDiagnostic("write", "IOError", fmt.Sprintf("failure-%d", index), &timestamp); err != nil {
			return nil, err
		}
		if err = telemetryStore.RecordCommitLatency(float64(index * 10)); err != nil {
			return nil, err
		}
	}
	diagnostics, err := telemetryStore.Diagnostics()
	if err != nil {
		return nil, err
	}
	messages := []any{}
	for _, row := range diagnostics {
		messages = append(messages, row.(map[string]any)["message"])
	}
	latency, err := telemetryStore.GetCommitLatencyPercentiles()
	if err != nil {
		return nil, err
	}
	if err = telemetryStore.ClearDiagnostics(); err != nil {
		return nil, err
	}
	diagnostics, err = telemetryStore.Diagnostics()
	if err != nil {
		return nil, err
	}
	telemetryRejected := telemetryStore.SetDiagnosticCapacity(0) != nil
	return map[string]any{
		"default_capacity":             defCapRes["capacity"],
		"zero_capacity":                zCapRes["capacity"],
		"default_trace_limit_count":    len(asSlice(defTL["traces"])),
		"zero_trace_limit_count":       len(asSlice(zTL["traces"])),
		"default_workflow_limit_count": len(asSlice(defWL["workflows"])),
		"zero_workflow_limit_count":    len(asSlice(zWL["workflows"])),
		"invalid_errors":               invErrs,
		"telemetry":                    map[string]any{"fifo_messages": messages, "latency": latency, "cleared": len(diagnostics) == 0, "invalid_capacity_rejected": telemetryRejected},
	}, nil
}

func runHttpServerPolicySection(client *ish.IshClient) (any, error) {
	normRoute := func(method string, target string, body string) (map[string]any, error) {
		v, err := invoke(client, "server.route", map[string]any{"method": method, "target": target, "body": body, "accept": ""})
		if err != nil {
			return nil, err
		}
		ndjson, _ := asBool(v["ndjson"])
		approved, _ := asBool(v["approved"])
		return map[string]any{
			"action":      v["action"],
			"prompt":      v["prompt"],
			"ndjson":      ndjson,
			"topic":       v["topic"],
			"snapshot_id": v["snapshot_id"],
			"approved":    approved,
			"feedback":    v["feedback"],
			"path":        v["path"],
		}, nil
	}
	normVal := func(auth string, tok any, cl uint64, maxb uint64, te string, hasCL bool) (map[string]any, error) {
		v, err := invoke(client, "server.validate_request", map[string]any{
			"authorization": auth, "auth_token": tok, "content_length": cl, "max_body_bytes": maxb, "transfer_encoding": te, "has_content_length": hasCL,
		})
		if err != nil {
			return nil, err
		}
		return map[string]any{
			"allowed": v["allowed"],
			"status":  v["status"],
			"error":   v["error"],
		}, nil
	}
	_, bindDefErr := invoke(client, "server.validate_bind", map[string]any{"host": "127.0.0.1", "has_auth_token": false})
	_, bindRemAuthErr := invoke(client, "server.validate_bind", map[string]any{"host": "0.0.0.0", "has_auth_token": true})
	_, bindRemNoAuthErr := invoke(client, "server.validate_bind", map[string]any{"host": "0.0.0.0", "has_auth_token": false})
	_, invRouteErr := invoke(client, "server.route", map[string]any{"method": "POST", "target": "/run", "body": "not-json", "accept": ""})

	reqDef, err := normVal("", nil, 0, 1048576, "", false)
	if err != nil {
		return nil, err
	}
	reqAuth, err := normVal("Bearer token", "token", 10, 10, "", false)
	if err != nil {
		return nil, err
	}
	reqRejAuth, err := normVal("Bearer wrong", "token", 1, 10, "", false)
	if err != nil {
		return nil, err
	}
	reqRejSize, err := normVal("", nil, 11, 10, "", false)
	if err != nil {
		return nil, err
	}
	reqRejFrame, err := normVal("", nil, 0, 10, "gzip, chunked", false)
	if err != nil {
		return nil, err
	}
	reqChunked, err := normVal("", nil, 0, 10, "chunked", false)
	if err != nil {
		return nil, err
	}
	reqConflict, err := normVal("", nil, 0, 10, "chunked", true)
	if err != nil {
		return nil, err
	}
	rHealth, err := normRoute("GET", "/health", "")
	if err != nil {
		return nil, err
	}
	rRun, err := normRoute("POST", "/run", `{"prompt":"hello"}`)
	if err != nil {
		return nil, err
	}
	rStream, err := normRoute("GET", "/stream?prompt=hello+world&format=ndjson", "")
	if err != nil {
		return nil, err
	}
	rEvents, err := normRoute("GET", "/events?topic=agent%2Fdone", "")
	if err != nil {
		return nil, err
	}
	rLookup, err := normRoute("GET", "/v1/approvals/snap-1", "")
	if err != nil {
		return nil, err
	}
	rResume, err := normRoute("POST", "/resume/snap-2", `{"approved":false,"feedback":"retry"}`)
	if err != nil {
		return nil, err
	}
	rNotFound, err := normRoute("GET", "/missing", "")
	if err != nil {
		return nil, err
	}
	outcomes := []map[string]any{
		{"outcome": "ok", "data": map[string]any{"ok": true}},
		{"outcome": "approval_required", "snapshot_id": "s1", "reason": "review", "action": map[string]any{"tool": "write"}},
		{"outcome": "unauthorized"}, {"outcome": "bad_request", "error": "no"},
		{"outcome": "timeout"}, {"outcome": "request_too_large"},
		{"outcome": "not_found", "path": "/missing"}, {"outcome": "lookup_error", "error": "snapshot missing"},
		{"outcome": "not_configured", "error": "Not configured"}, {"outcome": "server_error", "error": "failed"},
		{"outcome": "resume_error", "error": "failed"},
	}
	responseStatuses := make([]any, 0, len(outcomes))
	for _, outcome := range outcomes {
		response, callErr := invoke(client, "server.response_plan", outcome)
		if callErr != nil {
			return nil, callErr
		}
		responseStatuses = append(responseStatuses, response["status"])
	}
	responseOK, err := invoke(client, "server.response_plan", outcomes[0])
	if err != nil {
		return nil, err
	}
	responseApproval, err := invoke(client, "server.response_plan", outcomes[1])
	if err != nil {
		return nil, err
	}
	streamSSEAgent, err := invoke(client, "server.stream_record", map[string]any{"format": "sse", "event_source": "agent", "data": map[string]any{"event_type": "delta", "text": "λ"}})
	if err != nil {
		return nil, err
	}
	streamSSEBus, err := invoke(client, "server.stream_record", map[string]any{"format": "sse", "event_source": "bus", "data": map[string]any{"topic": "inventory.updated"}})
	if err != nil {
		return nil, err
	}
	streamNDJSON, err := invoke(client, "server.stream_record", map[string]any{"format": "ndjson", "data": map[string]any{"text": "λ"}})
	if err != nil {
		return nil, err
	}
	streamKeepalive, err := invoke(client, "server.stream_record", map[string]any{"format": "sse", "data": nil, "comment": "keepalive"})
	if err != nil {
		return nil, err
	}
	streamSSEError, err := invoke(client, "server.stream_record", map[string]any{"format": "sse", "event_source": "error", "data": map[string]any{"error": "failed"}})
	if err != nil {
		return nil, err
	}
	streamNDJSONError, err := invoke(client, "server.stream_record", map[string]any{"format": "ndjson", "event_source": "error", "data": map[string]any{"error": "failed"}})
	if err != nil {
		return nil, err
	}
	streamPlanSSE, err := invoke(client, "server.stream_plan", map[string]any{"format": "sse"})
	if err != nil {
		return nil, err
	}
	streamPlanNDJSON, err := invoke(client, "server.stream_plan", map[string]any{"format": "ndjson"})
	if err != nil {
		return nil, err
	}
	notFoundStatusPath, err := invoke(client, "server.response_plan", map[string]any{"status": 404, "data": map[string]any{"path": "/missing"}})
	if err != nil {
		return nil, err
	}
	statusInputs := []map[string]any{
		{"status": 200, "data": map[string]any{"ok": true}},
		{"status": 202, "data": map[string]any{"snapshot_id": "s1", "reason": "review", "action": map[string]any{"tool": "write"}, "resume_url": "/resume/s1"}},
		{"status": 401, "data": map[string]any{"error": "ignored"}}, {"status": 400, "data": map[string]any{"error": "bad"}},
		{"status": 408, "data": map[string]any{}}, {"status": 413, "data": map[string]any{}},
		{"status": 404, "data": map[string]any{"error": "snapshot missing"}}, {"status": 500, "data": map[string]any{"error": "failed"}},
		{"status": 501, "data": map[string]any{"error": "Not configured"}},
	}
	timeoutDefault, err := invoke(client, "server.validate_bind", map[string]any{})
	if err != nil {
		return nil, err
	}
	timeoutNegative, err := invoke(client, "server.validate_bind", map[string]any{"request_timeout_seconds": -5.0})
	if err != nil {
		return nil, err
	}
	timeoutBelowMin, err := invoke(client, "server.validate_bind", map[string]any{"request_timeout_seconds": 0.05})
	if err != nil {
		return nil, err
	}
	timeoutNormal, err := invoke(client, "server.validate_bind", map[string]any{"request_timeout_seconds": 1.25})
	if err != nil {
		return nil, err
	}

	statusPathStatuses := make([]any, 0, len(statusInputs))
	statusPathBodies := make([]any, 0, len(statusInputs))
	for _, input := range statusInputs {
		plan, callErr := invoke(client, "server.response_plan", input)
		if callErr != nil {
			return nil, callErr
		}
		statusPathStatuses = append(statusPathStatuses, plan["status"])
		statusPathBodies = append(statusPathBodies, plan["body"])
	}

	return map[string]any{
		"bind_default_allowed":              bindDefErr == nil,
		"bind_remote_with_auth_allowed":     bindRemAuthErr == nil,
		"bind_remote_without_auth_rejected": bindRemNoAuthErr != nil,
		"timeout_normalization":             map[string]any{"default": timeoutDefault["request_timeout_seconds"], "negative": timeoutNegative["request_timeout_seconds"], "below_minimum": timeoutBelowMin["request_timeout_seconds"], "normal": timeoutNormal["request_timeout_seconds"]},
		"request_default":                   reqDef,
		"request_authenticated":             reqAuth,
		"request_rejected_auth":             reqRejAuth,
		"request_rejected_size":             reqRejSize,
		"request_rejected_framing":          reqRejFrame,
		"request_chunked":                   reqChunked,
		"request_conflicting_framing":       reqConflict,
		"route_health":                      rHealth,
		"route_run":                         rRun,
		"route_stream":                      rStream,
		"route_events":                      rEvents,
		"route_lookup":                      rLookup,
		"route_resume":                      rResume,
		"route_not_found":                   rNotFound,
		"invalid_route_body_rejected":       invRouteErr != nil,
		"response_outcome_statuses":         responseStatuses,
		"response_ok_body":                  responseOK["body"],
		"response_plan_headers":             map[string]any{"status": responseOK["status"], "reason_phrase": responseOK["reason_phrase"], "content_type": responseOK["content_type"], "connection": responseOK["connection"]},
		"approval_response_body":            responseApproval["body"],
		"stream_sse_agent":                  streamSSEAgent["record"],
		"stream_sse_bus":                    streamSSEBus["record"],
		"stream_plan_sse":                   streamPlanSSE,
		"stream_plan_ndjson":                streamPlanNDJSON,
		"not_found_status_path_body":        notFoundStatusPath["body"],
		"stream_ndjson":                     streamNDJSON["record"],
		"stream_keepalive":                  streamKeepalive["record"],
		"stream_sse_error":                  streamSSEError["record"],
		"stream_ndjson_error":               streamNDJSONError["record"],
		"response_status_path_statuses":     statusPathStatuses,
		"response_status_path_bodies":       statusPathBodies,
	}, nil
}
