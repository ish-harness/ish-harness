package tests

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"path/filepath"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Probes for the facades listed in item 2.16 (guardrails, cycle detection, data tables, scratchpad,
// secret masking, events, durable mailbox, AG-UI, AGENTS.md memory, plan, compaction, async jobs,
// prompt assembly, subagents, web and code tools).

func (e *fmEnv) guardrail() *ish.GuardrailChecker {
	g, err := ish.NewGuardrailChecker(e.c, fmReq[ish.GuardrailCreateRequest](e.t, `{"denied_commands":["rm -rf"],"blocked_keywords":["forbidden"]}`))
	e.must(err)
	e.t.Cleanup(func() { _ = g.Close() })
	return g
}

func (e *fmEnv) cycles() *ish.CycleDetector {
	d, err := ish.NewCycleDetector(e.c, fmReq[ish.CycleDetectorCreateRequest](e.t, `{"max_repeated_calls":2,"window_size":8}`))
	e.must(err)
	e.t.Cleanup(func() { _ = d.Close() })
	return d
}

func (e *fmEnv) objects() *ish.ObjectTable {
	o, err := ish.NewObjectTable(e.c, ish.DataObjectCreateRequest{})
	e.must(err)
	e.t.Cleanup(func() { _ = o.Close() })
	return o
}

func (e *fmEnv) blobs() (*ish.BlobTable, string) {
	dir := filepath.Join(e.t.TempDir(), "blobs")
	b, err := ish.NewBlobTable(e.c, ish.DataBlobCreateRequest{Directory: &dir, CacheCapacityBytes: ptr(int64(4096))})
	e.must(err)
	e.t.Cleanup(func() { _ = b.Close() })
	stored, err := b.Store(fmReq[ish.DataBlobStoreRequest](e.t, `{"text":"blob body","filename":"a.txt","mime_type":"text/plain"}`))
	e.must(err)
	return b, stored.Reference
}

func (e *fmEnv) scratchpad() *ish.Scratchpad {
	s, err := ish.NewScratchpad(e.c, ish.ScratchpadCreateRequest{NodeId: ptr("n1")})
	e.must(err)
	e.t.Cleanup(func() { _ = s.Close() })
	e.must(s.Set(fmReq[ish.ScratchpadSetRequest](e.t, `{"key":"k","value":{"v":1}}`)))
	return s
}

func (e *fmEnv) masker() (*ish.SecretMasker, string) {
	m, err := ish.NewSecretMasker(e.c, fmReq[ish.SecurityMaskerCreateRequest](e.t, `{"known_secrets":["hunter2-secret"],"session_id":"s1","tenant_id":"t1","default_ttl_secs":60}`))
	e.must(err)
	e.t.Cleanup(func() { _ = m.Close() })
	ref, err := m.Register(fmReq[ish.SecurityMaskerRegisterRequest](e.t, `{"secret":"reg-secret-value"}`))
	e.must(err)
	return m, ref
}

func (e *fmEnv) bus() *ish.EventBus {
	b, err := ish.NewEventBus(e.c, fmReq[ish.EventsCreateRequest](e.t, `{"diagnostic_capacity":8}`))
	e.must(err)
	e.t.Cleanup(func() { _ = b.Close() })
	return b
}

func (e *fmEnv) durableMailbox() *ish.DurableMailbox {
	m, err := ish.NewDurableMailbox(e.c, ish.EventsDurableMailboxOpenRequest{Path: filepath.Join(e.t.TempDir(), "mb.sqlite")})
	e.must(err)
	e.t.Cleanup(func() { _ = m.Close() })
	_, err = m.Send(fmReq[ish.EventsDurableMailboxSendRequest](e.t, `{"topic":"t","payload":"hello one"}`))
	e.must(err)
	return m
}

func (e *fmEnv) aguiStream() *ish.AGUIStream {
	s, err := ish.NewAGUIStream(e.c)
	e.must(err)
	e.t.Cleanup(func() { _ = s.Close() })
	return s
}

func (e *fmEnv) agentsMd() *ish.AgentsMdMemory {
	path := filepath.Join(e.t.TempDir(), "AGENTS.md")
	m, err := ish.NewAgentsMdMemory(e.c, ish.AgentsMdCreateRequest{Path: &path})
	e.must(err)
	e.t.Cleanup(func() { _ = m.Close() })
	return m
}

func (e *fmEnv) plan() *ish.Plan {
	p, err := ish.NewPlan(e.c)
	e.must(err)
	e.t.Cleanup(func() { _ = p.Close() })
	_, err = p.UpdateSteps(fmReq[ish.PlanUpdateRequest](e.t, `{"steps":[{"name":"one","status":"in_progress"},{"name":"two"}]}`))
	e.must(err)
	return p
}

func (e *fmEnv) jobs() (*ish.AsyncJobStore, string) {
	db := filepath.Join(e.t.TempDir(), "jobs.sqlite")
	s, err := ish.NewAsyncJobStore(e.c, ish.AsyncJobsCreateRequest{DbPath: &db})
	e.must(err)
	e.t.Cleanup(func() { _ = s.Close() })
	job, err := s.Launch(fmReq[ish.AsyncJobsLaunchRequest](e.t, `{"subagent_name":"worker","prompt":"do it"}`))
	e.must(err)
	return s, job.JobId
}

// claimed launches a job and claims it, returning the claim's job id and token.
func (e *fmEnv) claimed() (*ish.AsyncJobStore, string, string) {
	s, _ := e.jobs()
	job, err := s.Claim(ish.AsyncJobsClaimRequest{WorkerId: "w1", LeaseSeconds: 30})
	e.must(err)
	id, _ := job["job_id"].(string)
	claim, _ := job["claim"].(map[string]any)
	token, _ := claim["token"].(string)
	return s, id, token
}

func fmClaimJSON(id, token, extra string) string {
	return `{"job_id":` + fmJSONString(id) + `,"worker_id":"w1","claim_token":` + fmJSONString(token) + extra + `}`
}

func fmSurfaceProbes(P map[string]fmProbe) {
	// ---------------- GuardrailChecker ----------------
	P["GuardrailChecker.check"] = func(e *fmEnv) (any, error) {
		return e.guardrail().Check(ish.GuardrailCheckRequest{Payload: "please rm -rf /"})
	}
	P["GuardrailChecker.check_all"] = func(e *fmEnv) (any, error) {
		g := e.guardrail()
		return g.CheckAll(ish.GuardrailCheckAllRequest{Handles: []string{g.Handle}, Stage: ish.GuardrailCheckAllRequestStageToolInput, Payload: "a forbidden word"})
	}
	// ---------------- CycleDetector ----------------
	P["CycleDetector.record"] = func(e *fmEnv) (any, error) {
		return e.cycles().Record(fmReq[ish.CycleDetectorRecordRequest](e.t, `{"tool_name":"ls","payload_hash":"h1"}`))
	}
	P["CycleDetector.record_event"] = func(e *fmEnv) (any, error) {
		return e.cycles().RecordEvent(ish.CycleDetectorRecordEventRequest{ToolName: "ls", PayloadJson: ptr(`{"a":1}`)})
	}
	P["CycleDetector.before_tool"] = func(e *fmEnv) (any, error) {
		return e.cycles().BeforeTool(ish.CycleDetectorBeforeToolRequest{ToolName: ptr("ls"), Payload: map[string]any{"a": 1}})
	}
	P["CycleDetector.history"] = func(e *fmEnv) (any, error) {
		d := e.cycles()
		for i := 0; i < 3; i++ {
			_, err := d.RecordEvent(ish.CycleDetectorRecordEventRequest{ToolName: "ls", PayloadJson: ptr(`{"a":1}`)})
			e.must(err)
		}
		return d.History()
	}
	// ---------------- ObjectTable ----------------
	objRef := func(e *fmEnv) (*ish.ObjectTable, string) {
		o := e.objects()
		ref, err := o.Store(fmReq[ish.DataObjectStoreRequest](e.t, `{"text":"hello object"}`))
		e.must(err)
		return o, ref
	}
	P["ObjectTable.store"] = func(e *fmEnv) (any, error) {
		return e.objects().Store(fmReq[ish.DataObjectStoreRequest](e.t, `{"text":"hello object"}`))
	}
	P["ObjectTable.get"] = func(e *fmEnv) (any, error) {
		o, ref := objRef(e)
		return o.Get(fmReq[ish.DataObjectGetRequest](e.t, `{"reference":`+fmJSONString(ref)+`}`))
	}
	P["ObjectTable.get_string"] = func(e *fmEnv) (any, error) {
		o, ref := objRef(e)
		return o.GetString(fmReq[ish.DataObjectGetStrRequest](e.t, `{"reference":`+fmJSONString(ref)+`}`))
	}
	P["ObjectTable.contains"] = func(e *fmEnv) (any, error) {
		o, ref := objRef(e)
		return o.Contains(fmReq[ish.DataObjectContainsRequest](e.t, `{"reference":`+fmJSONString(ref)+`}`))
	}
	P["ObjectTable.delete"] = func(e *fmEnv) (any, error) {
		o, ref := objRef(e)
		return o.Delete(fmReq[ish.DataObjectDeleteRequest](e.t, `{"reference":`+fmJSONString(ref)+`}`))
	}
	P["ObjectTable.clear"] = func(e *fmEnv) (any, error) {
		o, _ := objRef(e)
		return nil, o.Clear()
	}
	P["ObjectTable.len"] = func(e *fmEnv) (any, error) {
		o, _ := objRef(e)
		return o.Len()
	}
	// ---------------- BlobTable ----------------
	blobRef := func(e *fmEnv, op string) (any, error) {
		b, ref := e.blobs()
		body := `{"reference":` + fmJSONString(ref) + `}`
		switch op {
		case "get":
			return b.Get(fmReq[ish.DataBlobGetRequest](e.t, body))
		case "metadata":
			return b.Metadata(fmReq[ish.DataBlobMetadataRequest](e.t, body))
		case "contains":
			return b.Contains(fmReq[ish.DataBlobContainsRequest](e.t, body))
		case "get_path":
			p, err := b.GetPath(fmReq[ish.DataBlobPathRequest](e.t, body))
			if p != nil {
				return filepath.Base(*p), err
			}
			return p, err
		case "delete":
			return b.Delete(fmReq[ish.DataBlobDeleteRequest](e.t, body))
		}
		return nil, nil
	}
	P["BlobTable.store"] = func(e *fmEnv) (any, error) {
		b, _ := e.blobs()
		return b.Store(fmReq[ish.DataBlobStoreRequest](e.t, `{"text":"second body"}`))
	}
	for _, op := range []string{"get", "metadata", "contains", "get_path", "delete"} {
		op := op
		P["BlobTable."+op] = func(e *fmEnv) (any, error) { return blobRef(e, op) }
	}
	P["BlobTable.clear"] = func(e *fmEnv) (any, error) { b, _ := e.blobs(); return nil, b.Clear() }
	P["BlobTable.clear_cache"] = func(e *fmEnv) (any, error) { b, _ := e.blobs(); return nil, b.ClearCache() }
	P["BlobTable.purge"] = func(e *fmEnv) (any, error) { b, _ := e.blobs(); return nil, b.Purge() }
	P["BlobTable.cache_stats"] = func(e *fmEnv) (any, error) { b, _ := e.blobs(); return b.CacheStats() }
	P["BlobTable.cached_bytes"] = func(e *fmEnv) (any, error) { b, _ := e.blobs(); return b.CachedBytes() }
	P["BlobTable.cache_capacity_bytes"] = func(e *fmEnv) (any, error) { b, _ := e.blobs(); return b.CacheCapacityBytes() }
	P["BlobTable.len"] = func(e *fmEnv) (any, error) { b, _ := e.blobs(); return b.Len() }
	P["BlobTable.is_empty"] = func(e *fmEnv) (any, error) { b, _ := e.blobs(); return b.IsEmpty() }
	// ---------------- Scratchpad ----------------
	P["Scratchpad.set"] = func(e *fmEnv) (any, error) {
		return nil, e.scratchpad().Set(fmReq[ish.ScratchpadSetRequest](e.t, `{"key":"k2","value":2}`))
	}
	P["Scratchpad.get"] = func(e *fmEnv) (any, error) {
		return e.scratchpad().Get(fmReq[ish.ScratchpadGetRequest](e.t, `{"key":"k"}`))
	}
	P["Scratchpad.export"] = func(e *fmEnv) (any, error) { return e.scratchpad().Export() }
	P["Scratchpad.merge"] = func(e *fmEnv) (any, error) {
		return e.scratchpad().Merge(fmReq[ish.ScratchpadMergeRequest](e.t, `{"entries":{"m":{"value":3,"timestamp":1000.5,"node_id":"n2"}},"node_id":"n2"}`))
	}
	// ---------------- SecretMasker ----------------
	P["SecretMasker.info"] = func(e *fmEnv) (any, error) { m, _ := e.masker(); return m.Info() }
	P["SecretMasker.session_id"] = func(e *fmEnv) (any, error) { m, _ := e.masker(); return m.SessionId() }
	P["SecretMasker.tenant_id"] = func(e *fmEnv) (any, error) { m, _ := e.masker(); return m.TenantId() }
	P["SecretMasker.default_ttl_secs"] = func(e *fmEnv) (any, error) { m, _ := e.masker(); return m.DefaultTtlSecs() }
	P["SecretMasker.has_token"] = func(e *fmEnv) (any, error) {
		m, ref := e.masker()
		return m.HasToken(ish.SecurityMaskerHasRequest{Token: &ref})
	}
	P["SecretMasker.is_valid_token"] = func(e *fmEnv) (any, error) {
		m, ref := e.masker()
		return m.IsValidToken(ish.SecurityMaskerValidRequest{Token: &ref})
	}
	P["SecretMasker.revoke_token"] = func(e *fmEnv) (any, error) {
		m, ref := e.masker()
		return m.RevokeToken(ish.SecurityMaskerRevokeRequest{Token: &ref})
	}
	P["SecretMasker.register"] = func(e *fmEnv) (any, error) {
		m, _ := e.masker()
		return m.Register(fmReq[ish.SecurityMaskerRegisterRequest](e.t, `{"secret":"another-secret-1"}`))
	}
	P["SecretMasker.register_capability"] = func(e *fmEnv) (any, error) {
		m, _ := e.masker()
		return m.RegisterCapability(fmReq[ish.SecurityMaskerRegisterCapabilityRequest](e.t,
			`{"secret":"cap-secret-value","calling_principal":"agent-a","allowed_targets":["deploy"],"allowed_argument_paths":["payload.token"]}`))
	}
	P["SecretMasker.mask"] = func(e *fmEnv) (any, error) {
		m, _ := e.masker()
		return m.Mask(fmReq[ish.SecurityMaskerMaskRequest](e.t, `{"text":"pw is reg-secret-value ok"}`))
	}
	P["SecretMasker.unmask_text"] = func(e *fmEnv) (any, error) {
		m, ref := e.masker()
		return m.UnmaskText(fmReq[ish.SecurityMaskerUnmaskRequest](e.t, `{"text":`+fmJSONString("use "+ref)+`}`))
	}
	P["SecretMasker.unmask_nested"] = func(e *fmEnv) (any, error) {
		m, ref := e.masker()
		return m.UnmaskNested(ish.SecurityMaskerUnmaskNestedRequest{Value: map[string]any{"token": ref}})
	}
	P["SecretMasker.unmask_nested_host"] = func(e *fmEnv) (any, error) {
		m, ref := e.masker()
		return m.UnmaskNestedHost(fmReq[ish.SecurityMaskerUnmaskNestedHostRequest](e.t, `{"value":{"token":`+fmJSONString(ref)+`}}`))
	}
	P["SecretMasker.resolve_secret_reference"] = func(e *fmEnv) (any, error) {
		m, ref := e.masker()
		return m.ResolveSecretReference(ish.SecurityMaskerResolveRequest{Token: &ref})
	}
	// ---------------- SecurityClient ----------------
	P["SecurityClient.sanitize"] = func(e *fmEnv) (any, error) {
		return ish.NewSecurityClient(e.c).Sanitize(fmReq[ish.SecuritySanitizeRequest](e.t, `{"payload":"mail bob@example.com","mask_pii":true}`))
	}
	P["SecurityClient.check_domain"] = func(e *fmEnv) (any, error) {
		return ish.NewSecurityClient(e.c).CheckDomain(fmReq[ish.SecurityCheckDomainRequest](e.t, `{"url":"https://example.com/x","allowed_domains":["example.com"]}`))
	}
	P["SecurityClient.find_forged_secret"] = func(e *fmEnv) (any, error) {
		return ish.NewSecurityClient(e.c).FindForgedSecret(ish.SecurityFindForgedSecretRequest{Value: map[string]any{"a": "[SECRET:abcdef]"}})
	}
	// ---------------- EventBus ----------------
	publish := func(e *fmEnv, b *ish.EventBus, topic string) {
		_, err := b.Publish(fmReq[ish.EventsPublishRequest](e.t, `{"topic":`+fmJSONString(topic)+`,"payload":{"n":1},"source":"src"}`))
		e.must(err)
	}
	subscribed := func(e *fmEnv) (*ish.EventBus, string) {
		b := e.bus()
		sub, err := b.Subscribe(fmReq[ish.EventsSubscribeRequest](e.t, `{"pattern":"a.*"}`))
		e.must(err)
		return b, *sub
	}
	P["EventBus.publish"] = func(e *fmEnv) (any, error) {
		return e.bus().Publish(fmReq[ish.EventsPublishRequest](e.t, `{"topic":"a.b","payload":{"n":1},"source":"src"}`))
	}
	P["EventBus.publish_batch"] = func(e *fmEnv) (any, error) {
		return e.bus().PublishBatch(fmReq[ish.EventsPublishBatchRequest](e.t, `{"events":[{"topic":"a.b","payload":{"n":1}}],"source":"src"}`))
	}
	P["EventBus.subscribe"] = func(e *fmEnv) (any, error) {
		return e.bus().Subscribe(fmReq[ish.EventsSubscribeRequest](e.t, `{"pattern":"a.*"}`))
	}
	P["EventBus.unsubscribe"] = func(e *fmEnv) (any, error) {
		b, sub := subscribed(e)
		return b.Unsubscribe(ish.EventsUnsubscribeRequest{Subscription: &sub})
	}
	P["EventBus.poll"] = func(e *fmEnv) (any, error) {
		b, sub := subscribed(e)
		publish(e, b, "a.b")
		return b.Poll(fmReq[ish.EventsPollRequest](e.t, `{"subscription":`+fmJSONString(sub)+`,"limit":5}`))
	}
	P["EventBus.history"] = func(e *fmEnv) (any, error) {
		b := e.bus()
		publish(e, b, "a.b")
		return b.History()
	}
	P["EventBus.clear_history"] = func(e *fmEnv) (any, error) {
		b := e.bus()
		publish(e, b, "a.b")
		return nil, b.ClearHistory()
	}
	P["EventBus.inbox"] = func(e *fmEnv) (any, error) {
		b := e.bus()
		publish(e, b, "inbox.bob")
		return b.Inbox(fmReq[ish.EventsInboxRequest](e.t, `{"agent":"bob"}`))
	}
	P["EventBus.matches_topic"] = func(e *fmEnv) (any, error) {
		return e.bus().MatchesTopic(fmReq[ish.EventsMatchesTopicRequest](e.t, `{"topic":"a.b","pattern":"a.*"}`))
	}
	P["EventBus.delivery_failures"] = func(e *fmEnv) (any, error) { return e.bus().DeliveryFailures() }
	P["EventBus.clear_delivery_failures"] = func(e *fmEnv) (any, error) { return nil, e.bus().ClearDeliveryFailures() }
	P["EventBus.agent_tools"] = func(e *fmEnv) (any, error) {
		return e.bus().AgentTools(ish.EventsAgentToolsRequest{AgentName: ptr("bob")})
	}
	P["EventBus.run_tool"] = func(e *fmEnv) (any, error) {
		b := e.bus()
		tools, err := b.AgentTools(ish.EventsAgentToolsRequest{AgentName: ptr("bob")})
		e.must(err)
		name := "publish_event"
		for _, tool := range tools {
			if n, _ := tool["name"].(string); n != "" {
				name = n
				break
			}
		}
		return b.RunTool(ish.EventsToolActionRequest{Name: name, AgentName: ptr("bob"), Arguments: map[string]any{"topic": "a.b", "payload": map[string]any{"n": 1}}})
	}
	// ---------------- DurableMailbox ----------------
	P["DurableMailbox.send"] = func(e *fmEnv) (any, error) {
		return e.durableMailbox().Send(fmReq[ish.EventsDurableMailboxSendRequest](e.t, `{"topic":"t","payload":"hello two"}`))
	}
	P["DurableMailbox.pop"] = func(e *fmEnv) (any, error) {
		msg, err := e.durableMailbox().Pop()
		delete(msg, "enqueued_at")
		return msg, err
	}
	P["DurableMailbox.claim"] = func(e *fmEnv) (any, error) {
		claim, err := e.durableMailbox().Claim(fmReq[ish.EventsDurableMailboxClaimRequest](e.t, `{"lease_seconds":30}`))
		if claim == nil {
			return nil, err
		}
		return []any{claim.Message.Seq, claim.Message.Topic, claim.Message.Payload, claim.Message.Class, claim.LeaseToken != ""}, err
	}
	P["DurableMailbox.ack"] = func(e *fmEnv) (any, error) {
		m := e.durableMailbox()
		claim, err := m.Claim(fmReq[ish.EventsDurableMailboxClaimRequest](e.t, `{"lease_seconds":30}`))
		e.must(err)
		return m.Ack(ish.EventsDurableMailboxAckRequest{Seq: claim.Message.Seq, LeaseToken: claim.LeaseToken})
	}
	P["DurableMailbox.stats"] = func(e *fmEnv) (any, error) { return e.durableMailbox().Stats() }
	P["DurableMailbox.len"] = func(e *fmEnv) (any, error) { return e.durableMailbox().Len() }
	P["DurableMailbox.is_empty"] = func(e *fmEnv) (any, error) { return e.durableMailbox().IsEmpty() }
	P["DurableMailbox.current_bytes"] = func(e *fmEnv) (any, error) { return e.durableMailbox().CurrentBytes() }
	P["DurableMailbox.quota"] = func(e *fmEnv) (any, error) { return e.durableMailbox().Quota() }
	// ---------------- AGUIStream / AGUIEvent ----------------
	P["AGUIStream.emit"] = func(e *fmEnv) (any, error) {
		return e.aguiStream().Emit(ish.AguiStreamEmitRequest{EventType: ish.AguiStreamEmitRequestEventTypeToken, Data: map[string]any{"t": "hi"}, Timestamp: ptr(12.5)})
	}
	P["AGUIStream.receive"] = func(e *fmEnv) (any, error) {
		s := e.aguiStream()
		_, err := s.Emit(ish.AguiStreamEmitRequest{EventType: ish.AguiStreamEmitRequestEventTypeToken, Data: map[string]any{"t": "hi"}, Timestamp: ptr(12.5)})
		e.must(err)
		return s.Receive(ish.AguiStreamReceiveRequest{TimeoutMs: ptr(int64(100))})
	}
	P["AGUIStream.close_stream"] = func(e *fmEnv) (any, error) { return e.aguiStream().CloseStream() }
	P["AGUIEvent.validate"] = func(e *fmEnv) (any, error) {
		return ish.NewAGUIEvent(e.c, ish.AguiEventValidateRequestEventTypeToken, map[string]any{"t": "hi"}, ptr(12.5)).Validate(ish.AguiEventValidateRequest{})
	}
	P["AGUIEvent.to_sse"] = func(e *fmEnv) (any, error) {
		return ish.NewAGUIEvent(e.c, ish.AguiEventValidateRequestEventTypeToken, map[string]any{"t": "hi"}, ptr(12.5)).ToSse(ish.AguiEventSseRequest{})
	}
	// ---------------- AgentsMdMemory ----------------
	P["AgentsMdMemory.load"] = func(e *fmEnv) (any, error) {
		m := e.agentsMd()
		e.must(m.Append(fmReq[ish.AgentsMdAppendRequest](e.t, `{"content":"remember this"}`)))
		return m.Load()
	}
	P["AgentsMdMemory.append"] = func(e *fmEnv) (any, error) {
		return nil, e.agentsMd().Append(fmReq[ish.AgentsMdAppendRequest](e.t, `{"content":"remember this"}`))
	}
	P["AgentsMdMemory.append_pitfall"] = func(e *fmEnv) (any, error) {
		return nil, e.agentsMd().AppendPitfall(fmReq[ish.AgentsMdAppendPitfallRequest](e.t, `{"pitfall":"p","context":"c"}`))
	}
	// ---------------- Plan ----------------
	P["Plan.update_steps"] = func(e *fmEnv) (any, error) {
		p, err := ish.NewPlan(e.c)
		e.must(err)
		e.t.Cleanup(func() { _ = p.Close() })
		return p.UpdateSteps(fmReq[ish.PlanUpdateRequest](e.t, `{"steps":[{"name":"one","status":"in_progress"}]}`))
	}
	P["Plan.steps"] = func(e *fmEnv) (any, error) { return e.plan().Steps() }
	P["Plan.to_markdown"] = func(e *fmEnv) (any, error) { return e.plan().ToMarkdown() }
	P["Plan.agent_tools"] = func(e *fmEnv) (any, error) { return e.plan().AgentTools() }
	// ---------------- ContextCompactor ----------------
	P["ContextCompactor.compact"] = func(e *fmEnv) (any, error) {
		return ish.NewContextCompactor(e.c).Compact(fmReq[ish.ContextCompactMessagesRequest](e.t,
			`{"messages":[{"role":"user","content":"1"},{"role":"assistant","content":"2"},{"role":"user","content":"3"},{"role":"assistant","content":"4"},{"role":"user","content":"5"}],"max_messages":3,"keep_first":1,"keep_last":2}`))
	}
	// ---------------- AsyncJobStore ----------------
	jobView := func(v any, err error) (any, error) {
		m := map[string]any{}
		if v != nil {
			b, _ := json.Marshal(v)
			_ = json.Unmarshal(b, &m)
		}
		for _, k := range []string{"job_id", "started_at", "completed_at"} {
			delete(m, k)
		}
		if claim, ok := m["claim"].(map[string]any); ok {
			delete(claim, "token")
			delete(claim, "expires_at")
		}
		return m, err
	}
	idJSON := func(id, extra string) string { return `{"job_id":` + fmJSONString(id) + extra + `}` }
	P["AsyncJobStore.launch"] = func(e *fmEnv) (any, error) {
		s, _ := e.jobs()
		return jobView(s.Launch(fmReq[ish.AsyncJobsLaunchRequest](e.t, `{"subagent_name":"worker","prompt":"again"}`)))
	}
	P["AsyncJobStore.get"] = func(e *fmEnv) (any, error) {
		s, id := e.jobs()
		return jobView(s.Get(fmReq[ish.AsyncJobsGetRequest](e.t, idJSON(id, ""))))
	}
	P["AsyncJobStore.list"] = func(e *fmEnv) (any, error) {
		s, _ := e.jobs()
		jobs, err := s.List()
		out := []any{}
		for _, j := range jobs {
			v, _ := jobView(j, nil)
			out = append(out, v)
		}
		return out, err
	}
	P["AsyncJobStore.update"] = func(e *fmEnv) (any, error) {
		s, id := e.jobs()
		return jobView(s.Update(fmReq[ish.AsyncJobsUpdateRequest](e.t, idJSON(id, `,"message":"progress"`))))
	}
	P["AsyncJobStore.complete"] = func(e *fmEnv) (any, error) {
		s, id := e.jobs()
		return jobView(s.Complete(fmReq[ish.AsyncJobsCompleteRequest](e.t, idJSON(id, `,"result":"done"`))))
	}
	P["AsyncJobStore.fail"] = func(e *fmEnv) (any, error) {
		s, id := e.jobs()
		return jobView(s.Fail(fmReq[ish.AsyncJobsFailRequest](e.t, idJSON(id, `,"error":"boom"`))))
	}
	P["AsyncJobStore.cancel"] = func(e *fmEnv) (any, error) {
		s, id := e.jobs()
		return jobView(s.Cancel(fmReq[ish.AsyncJobsCancelRequest](e.t, idJSON(id, ""))))
	}
	P["AsyncJobStore.reconcile"] = func(e *fmEnv) (any, error) {
		db := filepath.Join(e.t.TempDir(), "jobs.sqlite")
		s, err := ish.NewAsyncJobStore(e.c, ish.AsyncJobsCreateRequest{DbPath: &db})
		e.must(err)
		e.t.Cleanup(func() { _ = s.Close() })
		job, err := s.Launch(fmReq[ish.AsyncJobsLaunchRequest](e.t, `{"subagent_name":"worker","prompt":"external"}`))
		e.must(err)
		e.must(s.Close())
		reopened, err := ish.NewAsyncJobStore(e.c, ish.AsyncJobsCreateRequest{DbPath: &db})
		e.must(err)
		e.t.Cleanup(func() { _ = reopened.Close() })
		return jobView(reopened.Reconcile(ish.AsyncJobsReconcileRequest{JobId: job.JobId, Outcome: "completed", Detail: "verified externally"}))
	}
	P["AsyncJobStore.claim"] = func(e *fmEnv) (any, error) {
		s, _ := e.jobs()
		return jobView(s.Claim(ish.AsyncJobsClaimRequest{WorkerId: "w1", LeaseSeconds: 30}))
	}
	P["AsyncJobStore.renew"] = func(e *fmEnv) (any, error) {
		s, id, token := e.claimed()
		return jobView(s.Renew(fmReq[ish.AsyncJobsRenewRequest](e.t, fmClaimJSON(id, token, `,"lease_seconds":60`))))
	}
	P["AsyncJobStore.release_claim"] = func(e *fmEnv) (any, error) {
		s, id, token := e.claimed()
		return s.ReleaseClaim(fmReq[ish.AsyncJobsReleaseRequest](e.t, fmClaimJSON(id, token, "")))
	}
	P["AsyncJobStore.complete_claimed"] = func(e *fmEnv) (any, error) {
		s, id, token := e.claimed()
		return jobView(s.CompleteClaimed(fmReq[ish.AsyncJobsCompleteClaimedRequest](e.t, fmClaimJSON(id, token, `,"result":"done"`))))
	}
	P["AsyncJobStore.fail_claimed"] = func(e *fmEnv) (any, error) {
		s, id, token := e.claimed()
		return jobView(s.FailClaimed(fmReq[ish.AsyncJobsFailClaimedRequest](e.t, fmClaimJSON(id, token, `,"error":"boom"`))))
	}
	P["AsyncJobStore.cancel_claimed"] = func(e *fmEnv) (any, error) {
		s, id, token := e.claimed()
		return jobView(s.CancelClaimed(fmReq[ish.AsyncJobsCancelClaimedRequest](e.t, fmClaimJSON(id, token, ""))))
	}
	P["AsyncJobStore.update_claimed"] = func(e *fmEnv) (any, error) {
		s, id, token := e.claimed()
		return jobView(s.UpdateClaimed(fmReq[ish.AsyncJobsUpdateClaimedRequest](e.t, fmClaimJSON(id, token, `,"message":"progress"`))))
	}
	P["AsyncJobStore.callback_result"] = func(e *fmEnv) (any, error) {
		s, id := e.jobs()
		return jobView(s.CallbackResult(ish.AsyncJobsCallbackResultRequest{JobId: id, Result: ptr("done"), Cancelled: ptr(false)}))
	}
	P["AsyncJobStore.tool_action"] = func(e *fmEnv) (any, error) {
		s, _ := e.jobs()
		return s.ToolAction(ish.AsyncJobsToolActionRequest{ToolName: ish.AsyncJobsToolActionRequestToolNameListSubagents, Arguments: map[string]any{}})
	}
	// ---------------- PromptAssembler ----------------
	P["PromptAssembler.assemble"] = func(e *fmEnv) (any, error) {
		return ish.NewPromptAssembler(e.c).Assemble(fmReq[ish.PromptAssembleRequest](e.t, `{"base_instructions":"Be helpful.","context_block":"ctx"}`))
	}
	// ---------------- SubagentSupport ----------------
	P["SubagentSupport.task_schema"] = func(e *fmEnv) (any, error) {
		return ish.NewSubagentSupport(e.c).TaskSchema(fmReq[ish.SubagentTaskSchemaRequest](e.t, `{"subagents":{"researcher":"finds things"}}`))
	}
	P["SubagentSupport.normalize_task"] = func(e *fmEnv) (any, error) {
		return ish.NewSubagentSupport(e.c).NormalizeTask(ish.SubagentTaskNormalizeRequest{Arguments: map[string]any{"subagent_type": "researcher", "description": "look"}})
	}
	P["SubagentSupport.check_recursion"] = func(e *fmEnv) (any, error) {
		return ish.NewSubagentSupport(e.c).CheckRecursion(ish.SubagentGuardCheckRequest{Chain: []string{"root"}, Depth: 1, MaxDepth: 3, TargetAgent: "child"})
	}
	P["SubagentSupport.prepare_task"] = func(e *fmEnv) (any, error) {
		return ish.NewSubagentSupport(e.c).PrepareTask(ish.SubagentTaskPrepareRequest{Prompt: "do the thing", SubagentInstructions: ptr("be brief")})
	}
	// ---------------- BM25Index ----------------
	bm25 := func(e *fmEnv) *ish.BM25Index {
		ix, err := ish.NewBM25Index(e.c, ish.Bm25CreateRequest{})
		e.must(err)
		e.t.Cleanup(func() { _ = ix.Close() })
		for _, text := range []string{"the quick brown fox", "lazy dogs sleep all day", "a fox and a dog"} {
			_, err := ix.AddDocument(fmReq[ish.Bm25AddRequest](e.t, `{"text":`+fmJSONString(text)+`}`))
			e.must(err)
		}
		return ix
	}
	P["BM25Index.add_document"] = func(e *fmEnv) (any, error) {
		return bm25(e).AddDocument(fmReq[ish.Bm25AddRequest](e.t, `{"text":"another fox document","metadata":{"k":"v"}}`))
	}
	P["BM25Index.num_docs"] = func(e *fmEnv) (any, error) { return bm25(e).NumDocs() }
	P["BM25Index.search"] = func(e *fmEnv) (any, error) {
		return bm25(e).Search(fmReq[ish.Bm25SearchRequest](e.t, `{"query":"fox","top_k":2}`))
	}
	P["BM25Index.tokenize"] = func(e *fmEnv) (any, error) {
		return bm25(e).Tokenize(fmReq[ish.Bm25TokenizeRequest](e.t, `{"text":"The Quick, brown FOX!"}`))
	}
	// ---------------- WebTools / CodeEvaluator ----------------
	P["WebTools.fetch_page"] = func(e *fmEnv) (any, error) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("content-type", "text/html")
			_, _ = w.Write([]byte(`<html><body><h1>Title</h1><p>page body</p></body></html>`))
		}))
		defer srv.Close()
		return ish.NewWebTools(e.c).FetchPage(ish.WebFetchPageRequest{Url: srv.URL, AllowPrivateHosts: ptr(true)})
	}
	P["WebTools.agent_tools"] = func(e *fmEnv) (any, error) { return ish.NewWebTools(e.c).AgentTools() }
	P["CodeEvaluator.eval_code"] = func(e *fmEnv) (any, error) {
		return ish.NewCodeEvaluator(e.c).EvalCode(ish.SandboxEvalExpressionRequest{Code: "1 + 2"})
	}
	P["CodeEvaluator.agent_tools"] = func(e *fmEnv) (any, error) {
		return ish.NewCodeEvaluator(e.c).AgentTools(ish.SandboxToolsRequest{})
	}
}
