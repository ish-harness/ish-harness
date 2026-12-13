// FacadeSurfaceCases.cs is test-harness glue: the facade_surface_* conformance cases run through the generated facades
// (sdks/c/abi/facades.json), the same class and method names as every other SDK.

using System.Text.Json;
using System.Text.Json.Nodes;
using Gen = Ish.Harness;

namespace Ish.Conformance.Glue;

internal static class FacadeSurfaceCases
{
    private static JsonElement Wire(object? value) => JsonDocument.Parse(JsonSerializer.Serialize(value, Gen.IshJson.Options)).RootElement.Clone();

    private static T Req<T>(string json) => JsonSerializer.Deserialize<T>(json, Gen.IshJson.Options)!;

    private static string J(object? value) => JsonSerializer.Serialize(value, Gen.IshJson.Options);

    private static List<string> Names(IEnumerable<IReadOnlyDictionary<string, object?>> tools) =>
        tools.Select(tool => Wire(tool).GetProperty("name").GetString()!).OrderBy(name => name, StringComparer.Ordinal).ToList();

    public static JsonElement Run(IshClient wrapper, string kind)
    {
        var client = wrapper.G;
        var tmp = Directory.CreateTempSubdirectory("ish-facade-surface-").FullName;
        try
        {
            return Wire(kind switch
            {
                "facade_surface_guardrail_cycle" => GuardrailCycle(client),
                "facade_surface_tables" => Tables(client, tmp),
                "facade_surface_scratchpad" => ScratchpadMerge(client),
                "facade_surface_security" => Security(client),
                "facade_surface_event_bus" => Bus(client),
                "facade_surface_durable_mailbox" => Mailbox(client, tmp),
                "facade_surface_agui" => Agui(client),
                "facade_surface_search_plan" => SearchPlan(client),
                "facade_surface_prompt_context_subagent" => PromptContextSubagent(client),
                "facade_surface_async_jobs" => AsyncJobs(client, tmp),
                "facade_surface_web_code_tools" => WebCode(client),
                "facade_surface_side_effect" => SideEffect(client),
                "facade_surface_graph_builder" => GraphBuilder(client),
                "facade_surface_delegation" => Delegation(),
                _ => throw new InvalidOperationException($"not a facade-surface case kind: {kind}"),
            });
        }
        finally
        {
            Directory.Delete(tmp, recursive: true);
        }
    }

    private static object GuardrailCycle(Gen.IshClient client)
    {
        using var guard = new Gen.GuardrailChecker(client, Req<Gen.GuardrailCreateRequest>("""{"denied_commands":["rm -rf"],"blocked_keywords":["forbidden"]}"""));
        using var detector = new Gen.CycleDetector(client, Req<Gen.CycleDetectorCreateRequest>("""{"max_repeated_calls":2,"window_size":4}"""));
        var recorded = new List<bool>();
        for (var i = 0; i < 3; i++)
            recorded.Add(Wire(detector.Record(Req<Gen.CycleDetectorRecordRequest>("""{"handle":"","tool_name":"search","payload_hash":"h1"}"""))).GetProperty("cycle").GetBoolean());
        for (var i = 0; i < 3; i++)
            detector.RecordEvent(Req<Gen.CycleDetectorRecordEventRequest>("""{"handle":"","tool_name":"search","payload_json":"{\"a\": 1}"}"""));
        var history = Wire(detector.History()).EnumerateArray().ToList();
        var first = Wire(guard.Check(Req<Gen.GuardrailCheckRequest>("""{"handle":"","payload":"please run rm -rf /"}""")));
        var both = Wire(guard.CheckAll(Req<Gen.GuardrailCheckAllRequest>(
            $$"""{"handles":[{{J(guard.Handle)}}],"stage":"tool_input","payload":"a forbidden word"}""")));
        return new Dictionary<string, object?>
        {
            ["clean_violation"] = Wire(guard.Check(Req<Gen.GuardrailCheckRequest>("""{"handle":"","payload":"hello"}"""))),
            ["record_cycles"] = recorded,
            ["denied_violation_type"] = first.GetProperty("type"),
            ["check_all_stage"] = both.GetProperty("stage"),
            ["check_all_violation_type"] = both.GetProperty("violation_type"),
            ["cycle_tools"] = history.Select(entry => entry.GetProperty("tool_name")).ToList(),
            ["cycle_counts"] = history.Select(entry => entry.GetProperty("count")).ToList(),
        };
    }

    private static object Tables(Gen.IshClient client, string tmp)
    {
        using var objects = new Gen.ObjectTable(client);
        using var blobs = new Gen.BlobTable(client, Req<Gen.DataBlobCreateRequest>($$"""{"directory":{{J(Path.Combine(tmp, "blobs"))}}}"""));
        var reference = objects.Store(Req<Gen.DataObjectStoreRequest>("""{"handle":"","text":"object payload"}"""));
        var blobRef = Wire(blobs.Store(Req<Gen.DataBlobStoreRequest>(
            """{"handle":"","text":"blob payload","mime_type":"text/plain","filename":"b.txt"}"""))).GetProperty("reference").GetString()!;
        var refJson = $$"""{"handle":"","reference":{{J(reference)}}}""";
        var blobJson = $$"""{"handle":"","reference":{{J(blobRef)}}}""";
        var results = new Dictionary<string, object?>
        {
            ["object_text"] = objects.GetString(Req<Gen.DataObjectGetStrRequest>(refJson)),
            ["object_len"] = objects.Len(),
            ["object_contains"] = objects.Contains(Req<Gen.DataObjectContainsRequest>(refJson)),
            ["object_deleted"] = objects.Delete(Req<Gen.DataObjectDeleteRequest>(refJson)),
            ["object_len_after_delete"] = objects.Len(),
            ["blob_mime_type"] = Wire(blobs.Metadata(Req<Gen.DataBlobMetadataRequest>(blobJson))).GetProperty("mime_type"),
            ["blob_len"] = blobs.Len(),
            ["blob_is_empty"] = blobs.IsEmpty(),
            ["blob_contains"] = blobs.Contains(Req<Gen.DataBlobContainsRequest>(blobJson)),
            ["blob_path_exists"] = File.Exists(blobs.GetPath(Req<Gen.DataBlobPathRequest>(blobJson))),
        };
        blobs.Clear();
        results["blob_is_empty_after_clear"] = blobs.IsEmpty();
        return results;
    }

    private static object ScratchpadMerge(Gen.IshClient client)
    {
        using var pad = new Gen.Scratchpad(client, Req<Gen.ScratchpadCreateRequest>("""{"node_id":"node-a"}"""));
        pad.Set(Req<Gen.ScratchpadSetRequest>("""{"handle":"","key":"k","value":"local","timestamp":1.0}"""));
        var merged = Wire(pad.Merge(Req<Gen.ScratchpadMergeRequest>(
            """{"handle":"","entries":{"k":{"value":"remote","timestamp":2.0},"j":{"value":"new","timestamp":1.0}}}""")));
        var exported = Wire(pad.Export());
        return new Dictionary<string, object?>
        {
            ["merged"] = merged.GetProperty("merged"),
            ["k"] = Wire(pad.Get(Req<Gen.ScratchpadGetRequest>("""{"handle":"","key":"k"}"""))),
            ["j"] = Wire(pad.Get(Req<Gen.ScratchpadGetRequest>("""{"handle":"","key":"j"}"""))),
            ["j_node_id"] = exported.GetProperty("j").GetProperty("node_id"),
        };
    }

    private static object Security(Gen.IshClient client)
    {
        using var masker = new Gen.SecretMasker(client, Req<Gen.SecurityMaskerCreateRequest>(
            """{"known_secrets":["sk-live-12345"],"session_id":"s1","tenant_id":"t1","default_ttl_secs":60.0}"""));
        var security = new Gen.SecurityClient(client);
        var masked = masker.Mask(Req<Gen.SecurityMaskerMaskRequest>("""{"handle":"","text":"key sk-live-12345"}"""));
        string? resolveCode;
        try
        {
            masker.ResolveSecretReference(Req<Gen.SecurityMaskerResolveRequest>(
                """{"handle":"","token":"[SECRET:forged]","principal":"p","target_tool":"t","argument_path":"$.k"}"""));
            resolveCode = null;
        }
        catch (Gen.IshException error)
        {
            resolveCode = error.Code;
        }
        return new Dictionary<string, object?>
        {
            ["masked_hides_secret"] = !masked.Contains("sk-live-12345"),
            ["session_id"] = masker.SessionId(),
            ["tenant_id"] = masker.TenantId(),
            ["resolve_refusal_code"] = resolveCode,
            ["sanitized"] = security.Sanitize(Req<Gen.SecuritySanitizeRequest>("""{"payload":"email bob@example.com key AKIAIOSFODNN7EXAMPLE"}""")),
            ["domain_allowed"] = security.CheckDomain(Req<Gen.SecurityCheckDomainRequest>("""{"url":"https://api.example.com/x","allowed_domains":["api.example.com"]}""")),
            ["domain_refused"] = security.CheckDomain(Req<Gen.SecurityCheckDomainRequest>("""{"url":"https://evil.test/x","allowed_domains":["api.example.com"]}""")),
        };
    }

    private static object Bus(Gen.IshClient client)
    {
        using var bus = new Gen.EventBus(client, Req<Gen.EventsCreateRequest>("""{"grammar":"mqtt","diagnostic_capacity":2}"""));
        var subscription = bus.Subscribe(Req<Gen.EventsSubscribeRequest>("""{"handle":"","pattern":"tasks.+"}"""))!;
        var empty = Wire(bus.Poll(Req<Gen.EventsPollRequest>($$"""{"handle":"","subscription":{{J(subscription)}},"limit":10,"wait_ms":20}""")));
        bus.Publish(Req<Gen.EventsPublishRequest>("""{"handle":"","topic":"tasks.ready","payload":{"n":1},"source":"conformance"}"""));
        bus.Publish(Req<Gen.EventsPublishRequest>("""{"handle":"","topic":"other.ready","payload":{"n":2},"source":"conformance"}"""));
        var polled = Wire(bus.Poll(Req<Gen.EventsPollRequest>($$"""{"handle":"","subscription":{{J(subscription)}},"limit":10,"wait_ms":1000}""")));
        return new Dictionary<string, object?>
        {
            ["topic_grammar"] = Wire(bus.TopicGrammar),
            ["empty_poll_count"] = empty.GetProperty("messages").GetArrayLength(),
            ["polled_messages"] = polled.GetProperty("messages"),
            ["polled_lagged"] = polled.GetProperty("lagged"),
            ["matches_mqtt_wildcard"] = bus.MatchesTopic(Req<Gen.EventsMatchesTopicRequest>("""{"handle":"","topic":"tasks.ready.now","pattern":"tasks.#"}""")),
            ["history_topics"] = Wire(bus.History()).EnumerateArray().Select(entry => entry.GetProperty("topic")).ToList(),
            ["agent_tool_names"] = Names(bus.AgentTools(Req<Gen.EventsAgentToolsRequest>("""{"handle":"","agent_name":"a1"}"""))),
        };
    }

    private static object Mailbox(Gen.IshClient client, string tmp)
    {
        using var mailbox = new Gen.DurableMailbox(client, Req<Gen.EventsDurableMailboxOpenRequest>(
            $$"""{"path":{{J(Path.Combine(tmp, "mailbox.sqlite"))}},"max_queue_messages":5}"""));
        var empty = mailbox.IsEmpty();
        mailbox.Send(Req<Gen.EventsDurableMailboxSendRequest>("""{"handle":"","topic":"jobs","payload":{"n":1}}"""));
        var stats = Wire(mailbox.Stats());
        return new Dictionary<string, object?>
        {
            ["empty_before_send"] = empty,
            ["len"] = mailbox.Len(),
            ["stats_is_empty"] = stats.GetProperty("is_empty"),
            ["stats_len"] = stats.GetProperty("len"),
            ["quota_max_queue_messages"] = Wire(mailbox.Quota()).GetProperty("max_queue_messages"),
        };
    }

    private static object Agui(Gen.IshClient client)
    {
        var agEvent = new Gen.AGUIEvent(client, Req<Gen.AguiEventValidateRequestEventType>("\"token\""), JsonNode.Parse("""{"delta":"hi"}"""), 1.5);
        using var stream = new Gen.AGUIStream(client);
        stream.Emit(Req<Gen.AguiStreamEmitRequest>("""{"handle":"","event_type":"status","data":{"run_id":"r1"},"timestamp":2.0}"""));
        var received = Wire(stream.Receive(Req<Gen.AguiStreamReceiveRequest>("""{"handle":"","timeout_ms":1000}""")));
        stream.CloseStream();
        return new Dictionary<string, object?>
        {
            ["validated"] = Wire(agEvent.Validate(new Gen.AguiEventValidateRequest())),
            ["sse"] = agEvent.ToSse(new Gen.AguiEventSseRequest()),
            ["received_status"] = received.GetProperty("status"),
            ["received_event"] = received.GetProperty("event"),
            ["after_close_status"] = Wire(stream.Receive(Req<Gen.AguiStreamReceiveRequest>("""{"handle":"","timeout_ms":50}"""))).GetProperty("status"),
        };
    }

    private static object SearchPlan(Gen.IshClient client)
    {
        using var index = new Gen.BM25Index(client, Req<Gen.Bm25CreateRequest>("""{"k1":1.2,"b":0.75}"""));
        using var plan = new Gen.Plan(client);
        index.AddDocument(Req<Gen.Bm25AddRequest>("""{"handle":"","text":"rust ownership and borrowing"}"""));
        index.AddDocument(Req<Gen.Bm25AddRequest>("""{"handle":"","text":"python asyncio event loop"}"""));
        var hits = Wire(index.Search(Req<Gen.Bm25SearchRequest>("""{"handle":"","query":"rust borrowing","top_k":1}""")));
        plan.UpdateSteps(Req<Gen.PlanUpdateRequest>("""{"handle":"","steps":[{"id":"1","title":"Inspect","status":"completed"}]}"""));
        return new Dictionary<string, object?>
        {
            ["num_docs"] = index.NumDocs(),
            ["top_hit_doc_id"] = hits[0].GetProperty("doc_id"),
            ["tokens"] = index.Tokenize(Req<Gen.Bm25TokenizeRequest>("""{"handle":"","text":"Rust Ownership"}""")),
            ["plan_markdown"] = plan.ToMarkdown(),
            ["plan_tool_names"] = Wire(plan.AgentTools()).EnumerateArray().Select(tool => tool.GetProperty("name").GetString()!)
                .OrderBy(name => name, StringComparer.Ordinal).ToList(),
        };
    }

    private static object PromptContextSubagent(Gen.IshClient client)
    {
        var messages = J(Enumerable.Range(0, 6).Select(i => new Dictionary<string, string> { ["role"] = "user", ["content"] = $"m{i}" }));
        var compacted = new Gen.ContextCompactor(client).Compact(Req<Gen.ContextCompactMessagesRequest>(
            $$"""{"messages":{{messages}},"max_messages":3,"keep_first":1,"keep_last":2}"""));
        var support = new Gen.SubagentSupport(client);
        return new Dictionary<string, object?>
        {
            ["compacted_contents"] = compacted.EnumerateArray().Select(message => message.GetProperty("content")).ToList(),
            ["prompt"] = new Gen.PromptAssembler(client).Assemble(Req<Gen.PromptAssembleRequest>("""{"base_instructions":"Be brief."}""")),
            ["depth_check"] = Wire(support.CheckRecursion(Req<Gen.SubagentGuardCheckRequest>(
                """{"target_agent":"child","depth":3,"chain":["root","a","b"],"max_depth":2}"""))),
            ["cycle_check"] = Wire(support.CheckRecursion(Req<Gen.SubagentGuardCheckRequest>(
                """{"target_agent":"a","depth":1,"chain":["root","a"],"max_depth":5}"""))),
            ["normalized_task"] = Wire(support.NormalizeTask(Req<Gen.SubagentTaskNormalizeRequest>("""{"arguments":{"task":"do x"},"standalone":true}"""))),
        };
    }

    private static object AsyncJobs(Gen.IshClient client, string tmp)
    {
        var create = Req<Gen.AsyncJobsCreateRequest>($$"""{"db_path":{{J(Path.Combine(tmp, "jobs.sqlite"))}}}""");
        JsonElement job, claimed;
        bool released;
        using (var store = new Gen.AsyncJobStore(client, create))
        {
            job = Wire(store.Launch(Req<Gen.AsyncJobsLaunchRequest>("""{"handle":"","subagent_name":"worker","prompt":"p"}""")));
            claimed = Wire(store.Claim(Req<Gen.AsyncJobsClaimRequest>("""{"handle":"","worker_id":"w1","lease_seconds":30.0}""")));
            released = store.ReleaseClaim(Req<Gen.AsyncJobsReleaseRequest>(
                $$"""{"handle":"","job_id":{{job.GetProperty("job_id").GetRawText()}},"worker_id":"w1","claim_token":{{claimed.GetProperty("claim").GetProperty("token").GetRawText()}}}"""));
        }
        var jobId = job.GetProperty("job_id").GetRawText();
        using var reopened = new Gen.AsyncJobStore(client, create); // reopening interrupts the running job
        var interrupted = Wire(reopened.Get(Req<Gen.AsyncJobsGetRequest>($$"""{"handle":"","job_id":{{jobId}}}""")));
        var reconciled = Wire(reopened.Reconcile(Req<Gen.AsyncJobsReconcileRequest>(
            $$"""{"handle":"","job_id":{{jobId}},"outcome":"completed","detail":"settled out of band"}""")));
        return new Dictionary<string, object?>
        {
            ["launched_status"] = job.GetProperty("status"),
            ["claimed_job_matches"] = claimed.GetProperty("job_id").GetString() == job.GetProperty("job_id").GetString(),
            ["released"] = released,
            ["reopened_status"] = interrupted.GetProperty("status"),
            ["reconciled_status"] = reconciled.GetProperty("status"),
            ["reconciled_is_job"] = reconciled.GetProperty("job_id").GetString() == job.GetProperty("job_id").GetString(),
        };
    }

    private static object WebCode(Gen.IshClient client) => new Dictionary<string, object?>
    {
        ["web_tool_names"] = Names(new Gen.WebTools(client).AgentTools()),
        ["code_tool_names"] = Names(new Gen.CodeEvaluator(client).AgentTools()),
        ["eval_output"] = new Gen.CodeEvaluator(client).EvalCode(Req<Gen.SandboxEvalExpressionRequest>("""{"code":"1 + 2 * 3"}""")),
    };

    private static object SideEffect(Gen.IshClient client)
    {
        using var store = new Gen.PersistenceStore(client);
        using var effects = new Gen.TransactionalSideEffect(store);
        var executed = new List<JsonElement>();
        var lookedUp = new List<JsonElement>();
        object? Execute(JsonElement input)
        {
            executed.Add(input.Clone());
            return new Dictionary<string, object?> { ["charged"] = "fresh" };
        }
        object Run(string intentId, string key, string tier, Func<JsonElement, object?>? statusLookup)
        {
            try
            {
                return effects.Execute(Req<Gen.TransactionalSideEffectRunRequest>(
                    $$$"""{"handle":"","intent_id":{{{J(intentId)}}},"step_id":"s1","idempotency_key":{{{J(key)}}},"tool_name":"charge","capability_tier":{{{J(tier)}}},"arguments":{"amount":5}}"""),
                    Execute, statusLookup);
            }
            catch (Gen.IshException error)
            {
                return new Dictionary<string, object?> { ["error_code"] = error.Code };
            }
        }
        void Pending(string intentId, string key) => store.SaveIntent(Req<Gen.PersistenceIntentSaveRequest>(
            $$$"""{"handle":"","intent":{"intent_id":{{{J(intentId)}}},"step_id":"s1","idempotency_key":{{{J(key)}}},"tool_name":"charge","arguments_json":"{\"amount\":5}","capability_tier":"StatusLookup","status":"PendingIntent","created_at":1,"updated_at":1}}"""));
        var first = Run("i1", "k1", "StableIdempotency", null);
        var replay = Run("i1", "k1", "StableIdempotency", null);
        Pending("i2", "k2");
        var found = Run("i2-retry", "k2", "StatusLookup", input =>
        {
            lookedUp.Add(input.Clone());
            return new Dictionary<string, object?> { ["charged"] = "found" };
        });
        Pending("i3", "k3");
        var missed = Run("i3-retry", "k3", "StatusLookup", input =>
        {
            lookedUp.Add(input.Clone());
            return null;
        });
        Pending("i4", "k4");
        var unregistered = Run("i4-retry", "k4", "StatusLookup", null);
        return new Dictionary<string, object?>
        {
            ["first"] = first, ["replay"] = replay, ["lookup_found"] = found, ["lookup_missed"] = missed,
            ["lookup_unregistered"] = unregistered, ["execute_inputs"] = executed, ["lookup_inputs"] = lookedUp,
        };
    }

    private static object GraphBuilder(Gen.IshClient client)
    {
        var graph = new Gen.WorkflowGraphBuilder().Entry("fetch").MaxSteps(5)
            .AddNode(new Gen.GraphNode { Id = "fetch", Kind = Gen.GraphNodeKind.Step, Handler = "fetch", OutputKey = "page" })
            .AddNode(new Gen.GraphNode { Id = "summarize", Kind = Gen.GraphNodeKind.Step, Handler = "summarize", RequiresApproval = true })
            .AddEdge("fetch", "summarize").AddEdge("summarize", "END").Build();
        var validated = Wire(client.WorkflowGraphValidate(Req<Gen.WorkflowGraphValidateRequest>(
            $$"""{"graph":{{J(graph)}}}""")));
        return new Dictionary<string, object?>
        {
            ["graph"] = Wire(graph),
            ["valid"] = validated.GetProperty("valid"),
            ["node_count"] = validated.GetProperty("node_count"),
        };
    }

    private static object Delegation()
    {
        var outside = Gen.AgentDelegation.DelegationFromContext();
        JsonNode? inside;
        using (Gen.AgentDelegation.WithDelegation(JsonNode.Parse("""{"agent":"child","depth":1}""")))
            inside = Gen.AgentDelegation.DelegationFromContext();
        return new Dictionary<string, object?>
        {
            ["outside"] = outside, ["inside"] = inside, ["after"] = Gen.AgentDelegation.DelegationFromContext(),
        };
    }
}
