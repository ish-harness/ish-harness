// Port of sdks/conformance/rust/src/main.rs lines 436-1118: facade_surface_results and observability_mcp_facade_results.
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static partial class Runner
{
    /// <summary>The facade_surface_* cases: each generated facade method is one Rust operation (sdks/c/abi/facades.json).</summary>
    public static JsonNode? FacadeSurfaceResults(string kind)
    {
        Func<JsonNode?, string> handleOf = value => Js.Str(Js.At(value, "handle")) ?? "";
        Func<string, JsonNode?> close = handle => Host.Invoke("handle.close", Js.Obj(("handle", handle)));
        Func<JsonNode?, List<string>> toolNames = tools =>
        {
            var names = (Js.AsArray(tools)?.ToList() ?? new List<JsonNode?>())
                .Select(tool => Js.Str(Js.At(tool, "name")) ?? Js.Str(Js.Get(tool, "function", "name")))
                .Where(name => name is not null)
                .Select(name => name!)
                .ToList();
            names.Sort(string.CompareOrdinal);
            return names;
        };
        var tmp = UniqueTempDir("ish-facade-surface");
        using var _tmpGuard = new TempDirGuard(tmp);
        switch (kind)
        {
            case "facade_surface_guardrail_cycle":
            {
                var guard = handleOf(Host.Invoke(
                    "guardrail.create",
                    Js.Obj(("denied_commands", Js.Arr("rm -rf")), ("blocked_keywords", Js.Arr("forbidden")))));
                var detector = handleOf(Host.Invoke(
                    "cycle_detector.create",
                    Js.Obj(("max_repeated_calls", 2), ("window_size", 4))));
                var recorded = new JsonArray();
                for (var i = 0; i < 3; i++)
                {
                    recorded.Add(Js.Clone(Js.At(Host.Invoke(
                        "cycle_detector.record",
                        Js.Obj(("handle", detector), ("tool_name", "search"), ("payload", Js.Obj(("a", 1))))), "cycle")));
                }
                var history = Js.Clone(Js.At(Host.Invoke("cycle_detector.history", Js.Obj(("handle", detector))), "cycles"));
                var rows = Js.AsArray(history)?.ToList() ?? new List<JsonNode?>();
                var first = Js.Clone(Js.At(Host.Invoke(
                    "guardrail.check",
                    Js.Obj(("handle", guard), ("payload", "please run rm -rf /"))), "violation"));
                var both = Js.Clone(Js.At(Host.Invoke(
                    "guardrail.check_all",
                    Js.Obj(("handles", Js.Arr(guard)), ("stage", "tool_input"), ("command", "a forbidden word"))), "violation"));
                var clean = Js.Clone(Js.At(Host.Invoke(
                    "guardrail.check",
                    Js.Obj(("handle", guard), ("payload", "hello"))), "violation"));
                close(guard);
                close(detector);
                return Js.Obj(
                    ("clean_violation", clean),
                    ("record_cycles", recorded),
                    ("denied_violation_type", Js.Clone(Js.At(first, "type"))),
                    ("check_all_stage", Js.Clone(Js.At(both, "stage"))),
                    ("check_all_violation_type", Js.Clone(Js.At(both, "violation_type"))),
                    ("cycle_tools", Js.ArrOf(rows.Select(r => (object?)Js.Clone(Js.At(r, "tool_name"))))),
                    ("cycle_counts", Js.ArrOf(rows.Select(r => (object?)Js.Clone(Js.At(r, "count"))))));
            }
            case "facade_surface_tables":
            {
                var objects = handleOf(Host.Invoke("data.object.create", Js.Obj()));
                var blobs = handleOf(Host.Invoke(
                    "data.blob.create",
                    Js.Obj(("directory", Path.Combine(tmp, "blobs")))));
                var reference = Js.Clone(Js.At(Host.Invoke(
                    "data.object.store",
                    Js.Obj(("handle", objects), ("text", "object payload"))), "reference"));
                var blob = Host.Invoke(
                    "data.blob.store",
                    Js.Obj(("handle", blobs), ("text", "blob payload"), ("mime_type", "text/plain"), ("filename", "b.txt")));
                var blobRef = Js.Clone(Js.At(blob, "reference"));
                var objectText = Js.Clone(Js.At(Host.Invoke(
                    "data.object.get_str",
                    Js.Obj(("handle", objects), ("reference", reference))), "text"));
                var objectLen = Js.Clone(Js.At(Host.Invoke("data.object.len", Js.Obj(("handle", objects))), "count"));
                var objectContains = Js.Clone(Js.At(Host.Invoke(
                    "data.object.contains",
                    Js.Obj(("handle", objects), ("reference", reference))), "contains"));
                var objectDeleted = Js.Clone(Js.At(Host.Invoke(
                    "data.object.delete",
                    Js.Obj(("handle", objects), ("reference", reference))), "deleted"));
                var objectLenAfter = Js.Clone(Js.At(Host.Invoke("data.object.len", Js.Obj(("handle", objects))), "count"));
                var metadata = Js.Clone(Js.At(Host.Invoke(
                    "data.blob.metadata",
                    Js.Obj(("handle", blobs), ("reference", blobRef))), "metadata"));
                var blobLen = Host.Invoke("data.blob.len", Js.Obj(("handle", blobs)));
                var blobContains = Js.Clone(Js.At(Host.Invoke(
                    "data.blob.contains",
                    Js.Obj(("handle", blobs), ("reference", blobRef))), "contains"));
                var path = Js.Str(Js.At(Host.Invoke(
                    "data.blob.path",
                    Js.Obj(("handle", blobs), ("reference", blobRef))), "path")) ?? "";
                var pathExists = path != "" && (File.Exists(path) || Directory.Exists(path));
                Host.Invoke("data.blob.clear", Js.Obj(("handle", blobs)));
                var afterClear = Js.Clone(Js.At(Host.Invoke("data.blob.len", Js.Obj(("handle", blobs))), "len"));
                close(objects);
                close(blobs);
                return Js.Obj(
                    ("object_text", objectText),
                    ("object_len", objectLen),
                    ("object_contains", objectContains),
                    ("object_deleted", objectDeleted),
                    ("object_len_after_delete", objectLenAfter),
                    ("blob_mime_type", Js.Clone(Js.At(metadata, "mime_type"))),
                    ("blob_len", Js.Clone(Js.At(blobLen, "len"))),
                    ("blob_contains", blobContains),
                    ("blob_path_exists", pathExists),
                    ("blob_len_after_clear", afterClear));
            }
            case "facade_surface_scratchpad":
            {
                var pad = handleOf(Host.Invoke("scratchpad.create", Js.Obj(("node_id", "node-a"))));
                Host.Invoke(
                    "scratchpad.set",
                    Js.Obj(("handle", pad), ("key", "k"), ("value", "local"), ("timestamp", 1.0)));
                var merged = Host.Invoke(
                    "scratchpad.merge",
                    Js.Obj(("handle", pad), ("entries", Js.Obj(
                        ("k", Js.Obj(("value", "remote"), ("timestamp", 2.0))),
                        ("j", Js.Obj(("value", "new"), ("timestamp", 1.0)))))));
                var exported = Host.Invoke("scratchpad.export", Js.Obj(("handle", pad)));
                var k = Js.Clone(Js.At(Host.Invoke("scratchpad.get", Js.Obj(("handle", pad), ("key", "k"))), "value"));
                var j = Js.Clone(Js.At(Host.Invoke("scratchpad.get", Js.Obj(("handle", pad), ("key", "j"))), "value"));
                close(pad);
                return Js.Obj(("merged", Js.Clone(Js.At(merged, "merged"))), ("k", k), ("j", j), ("j_node_id", Js.Clone(Js.Get(exported, "j", "node_id"))));
            }
            case "facade_surface_security":
            {
                var masker = handleOf(Host.Invoke(
                    "security.masker.create",
                    Js.Obj(("known_secrets", Js.Arr("sk-live-12345")), ("session_id", "s1"), ("tenant_id", "t1"), ("default_ttl_secs", 60.0))));
                var masked = Js.Str(Js.At(Host.Invoke(
                    "security.masker.mask",
                    Js.Obj(("handle", masker), ("text", "key sk-live-12345"))), "text")) ?? "";
                string? resolveCode;
                try
                {
                    Host.Invoke(
                        "security.masker.resolve",
                        Js.Obj(("handle", masker), ("token", "[SECRET:forged]"), ("principal", "p"), ("target_tool", "t"), ("argument_path", "$.k")));
                    resolveCode = null;
                }
                catch (InvokeError error)
                {
                    resolveCode = error.Code;
                }
                var info = Host.Invoke("security.masker.info", Js.Obj(("handle", masker)));
                var sanitized = Js.Clone(Js.At(Host.Invoke(
                    "security.sanitize",
                    Js.Obj(("payload", "email bob@example.com key AKIAIOSFODNN7EXAMPLE"))), "sanitized"));
                Func<string, JsonNode?> domain = url => Js.Clone(Js.At(Host.Invoke(
                    "security.check_domain",
                    Js.Obj(("url", url), ("allowed_domains", Js.Arr("api.example.com")))), "allowed"));
                var allowed = domain("https://api.example.com/x");
                var refused = domain("https://evil.test/x");
                close(masker);
                return Js.Obj(
                    ("masked_hides_secret", masked.StartsWith("key [SECRET:", StringComparison.Ordinal) && !masked.Contains("sk-live-12345")),
                    ("session_id", Js.Clone(Js.At(info, "session_id"))),
                    ("tenant_id", Js.Clone(Js.At(info, "tenant_id"))),
                    ("resolve_refusal_code", resolveCode),
                    ("sanitized", sanitized),
                    ("domain_allowed", allowed),
                    ("domain_refused", refused));
            }
            case "facade_surface_event_bus":
            {
                var created = Host.Invoke(
                    "events.create",
                    Js.Obj(("grammar", "mqtt"), ("diagnostic_capacity", 2)));
                var bus = handleOf(Js.Clone(created));
                var sub = Js.Clone(Js.At(Host.Invoke(
                    "events.subscribe",
                    Js.Obj(("handle", bus), ("pattern", "tasks.+"))), "subscription"));
                var empty = Host.Invoke(
                    "events.poll",
                    Js.Obj(("handle", bus), ("subscription", sub), ("limit", 10), ("wait_ms", 20)));
                Host.Invoke(
                    "events.publish",
                    Js.Obj(("handle", bus), ("topic", "tasks.ready"), ("payload", Js.Obj(("n", 1))), ("source", "conformance")));
                Host.Invoke(
                    "events.publish",
                    Js.Obj(("handle", bus), ("topic", "other.ready"), ("payload", Js.Obj(("n", 2))), ("source", "conformance")));
                var polled = Host.Invoke(
                    "events.poll",
                    Js.Obj(("handle", bus), ("subscription", sub), ("limit", 10), ("wait_ms", 1000)));
                var matches = Js.Clone(Js.At(Host.Invoke(
                    "events.matches_topic",
                    Js.Obj(("handle", bus), ("topic", "tasks.ready.now"), ("pattern", "tasks.#"))), "matches"));
                var history = Js.Clone(Js.At(Host.Invoke("events.history", Js.Obj(("handle", bus))), "events"));
                var tools = Js.Clone(Js.At(Host.Invoke(
                    "events.agent_tools",
                    Js.Obj(("handle", bus), ("agent_name", "a1"))), "tools"));
                close(bus);
                return Js.Obj(
                    ("topic_grammar", Js.Clone(Js.At(created, "grammar"))),
                    ("empty_poll_count", Js.AsArray(Js.At(empty, "messages"))?.Count ?? 0),
                    ("polled_messages", Js.Clone(Js.At(polled, "messages"))),
                    ("polled_lagged", Js.Clone(Js.At(polled, "lagged"))),
                    ("matches_mqtt_wildcard", matches),
                    ("history_topics", Js.ArrOf((Js.AsArray(history)?.ToList() ?? new List<JsonNode?>()).Select(e => (object?)Js.Clone(Js.At(e, "topic"))))),
                    ("agent_tool_names", Js.ArrOf(toolNames(tools))));
            }
            case "facade_surface_durable_mailbox":
            {
                var mailbox = handleOf(Host.Invoke(
                    "events.mailbox.create",
                    Js.Obj(("path", Path.Combine(tmp, "mailbox.sqlite")), ("max_queue_messages", 5))));
                Func<string, JsonNode?> stats = h => Host.Invoke("events.mailbox.stats", Js.Obj(("handle", h)));
                var empty = Js.Clone(Js.At(stats(mailbox), "is_empty"));
                Host.Invoke(
                    "events.mailbox.send",
                    Js.Obj(("handle", mailbox), ("topic", "jobs"), ("payload", Js.Obj(("n", 1)))));
                var after = stats(mailbox);
                close(mailbox);
                return Js.Obj(
                    ("empty_before_send", empty),
                    ("len", Js.Clone(Js.At(after, "len"))),
                    ("stats_is_empty", Js.Clone(Js.At(after, "is_empty"))),
                    ("stats_len", Js.Clone(Js.At(after, "len"))),
                    ("quota_max_queue_messages", Js.Clone(Js.Get(after, "quota", "max_queue_messages"))));
            }
            case "facade_surface_agui":
            {
                var evt = Js.Obj(("event_type", "token"), ("data", Js.Obj(("delta", "hi"))), ("timestamp", 1.5));
                var validated = Host.Invoke("agui.event.validate", Js.Clone(evt));
                var sse = Js.Clone(Js.At(Host.Invoke("agui.event.sse", evt), "sse"));
                var stream = handleOf(Host.Invoke("agui.stream.create", Js.Obj()));
                Host.Invoke(
                    "agui.stream.emit",
                    Js.Obj(("handle", stream), ("event_type", "status"), ("data", Js.Obj(("run_id", "r1"))), ("timestamp", 2.0)));
                var received = Host.Invoke(
                    "agui.stream.receive",
                    Js.Obj(("handle", stream), ("timeout_ms", 1000)));
                Host.Invoke("agui.stream.close", Js.Obj(("handle", stream)));
                var after = Host.Invoke(
                    "agui.stream.receive",
                    Js.Obj(("handle", stream), ("timeout_ms", 50)));
                close(stream);
                return Js.Obj(
                    ("validated", validated),
                    ("sse", sse),
                    ("received_status", Js.Clone(Js.At(received, "status"))),
                    ("received_event", Js.Clone(Js.At(received, "event"))),
                    ("after_close_status", Js.Clone(Js.At(after, "status"))));
            }
            case "facade_surface_search_plan":
            {
                var index = handleOf(Host.Invoke("bm25.create", Js.Obj(("k1", 1.2), ("b", 0.75))));
                var plan = handleOf(Host.Invoke("plan.create", Js.Obj()));
                Host.Invoke(
                    "bm25.add",
                    Js.Obj(("handle", index), ("text", "rust ownership and borrowing")));
                Host.Invoke(
                    "bm25.add",
                    Js.Obj(("handle", index), ("text", "python asyncio event loop")));
                var hits = Js.Clone(Js.At(Host.Invoke(
                    "bm25.search",
                    Js.Obj(("handle", index), ("query", "rust borrowing"), ("top_k", 1))), "results"));
                Host.Invoke(
                    "plan.update",
                    Js.Obj(("handle", plan), ("steps", Js.Arr(Js.Obj(("id", "1"), ("title", "Inspect"), ("status", "completed"))))));
                var result = Js.Obj(
                    ("num_docs", Js.Clone(Js.At(Host.Invoke("bm25.num_docs", Js.Obj(("handle", index))), "num_docs"))),
                    ("top_hit_doc_id", Js.Clone(Js.At(Js.At(hits, 0), "doc_id"))),
                    ("tokens", Js.Clone(Js.At(Host.Invoke("bm25.tokenize", Js.Obj(("handle", index), ("text", "Rust Ownership"))), "tokens"))),
                    ("plan_markdown", Js.Clone(Js.At(Host.Invoke("plan.markdown", Js.Obj(("handle", plan))), "markdown"))),
                    ("plan_tool_names", Js.ArrOf(toolNames(Js.At(Host.Invoke("plan.agent_tools", Js.Obj(("handle", plan))), "tools")))));
                close(index);
                close(plan);
                return result;
            }
            case "facade_surface_prompt_context_subagent":
            {
                var messages = Js.ArrOf(Enumerable.Range(0, 6)
                    .Select(i => (object?)Js.Obj(("role", "user"), ("content", Js.Arr(Js.Obj(("type", "text"), ("text", $"m{i}")))))));
                var compacted = Host.Invoke(
                    "context.compact_messages",
                    Js.Obj(("messages", messages), ("max_messages", 3), ("keep_first", 1), ("keep_last", 2)));
                var compacted2 = compacted is JsonObject co && co.ContainsKey("messages") ? Js.Clone(co["messages"]) : compacted;
                return Js.Obj(
                    ("compacted_contents", Js.ArrOf((Js.AsArray(compacted2)?.ToList() ?? new List<JsonNode?>()).Select(m => (object?)Js.Clone(Js.At(m, "content"))))),
                    ("prompt", Js.Clone(Js.At(Host.Invoke("prompt.assemble", Js.Obj(("base_instructions", "Be brief."))), "prompt"))),
                    ("depth_check", Host.Invoke("subagent.guard.check", Js.Obj(("target_agent", "child"), ("depth", 3), ("chain", Js.Arr("root", "a", "b")), ("max_depth", 2)))),
                    ("cycle_check", Host.Invoke("subagent.guard.check", Js.Obj(("target_agent", "a"), ("depth", 1), ("chain", Js.Arr("root", "a")), ("max_depth", 5)))),
                    ("normalized_task", Host.Invoke("subagent.task.normalize", Js.Obj(("arguments", Js.Obj(("task", "do x"))), ("standalone", true)))));
            }
            case "facade_surface_async_jobs":
            {
                var path = Path.Combine(tmp, "jobs.sqlite");
                var store = handleOf(Host.Invoke("async_jobs.create", Js.Obj(("db_path", path))));
                var job = Js.Clone(Js.At(Host.Invoke(
                    "async_jobs.launch",
                    Js.Obj(("handle", store), ("subagent_name", "worker"), ("prompt", "p"))), "job"));
                var jobId = Js.Clone(Js.At(job, "job_id"));
                var claimed = Js.Clone(Js.At(Host.Invoke(
                    "async_jobs.claim",
                    Js.Obj(("handle", store), ("worker_id", "w1"), ("lease_seconds", 30.0))), "job"));
                var released = Js.Clone(Js.At(Host.Invoke(
                    "async_jobs.release",
                    Js.Obj(("handle", store), ("job_id", jobId), ("worker_id", "w1"), ("claim_token", Js.Clone(Js.Get(claimed, "claim", "token"))))), "released"));
                close(store);
                var store2 = handleOf(Host.Invoke("async_jobs.create", Js.Obj(("db_path", path))));
                var interrupted = Js.Clone(Js.At(Host.Invoke("async_jobs.get", Js.Obj(("handle", store2), ("job_id", jobId))), "job"));
                var reconciled = Js.Clone(Js.At(Host.Invoke(
                    "async_jobs.reconcile",
                    Js.Obj(("handle", store2), ("job_id", jobId), ("outcome", "completed"), ("detail", "settled out of band"))), "job"));
                close(store2);
                return Js.Obj(
                    ("launched_status", Js.Clone(Js.At(job, "status"))),
                    ("claimed_job_matches", Js.Eq(Js.At(claimed, "job_id"), jobId)),
                    ("released", released),
                    ("reopened_status", Js.Clone(Js.At(interrupted, "status"))),
                    ("reconciled_status", Js.Clone(Js.At(reconciled, "status"))),
                    ("reconciled_is_job", Js.Eq(Js.At(reconciled, "job_id"), jobId)));
            }
            case "facade_surface_web_code_tools":
                return Js.Obj(
                    ("web_tool_names", Js.ArrOf(toolNames(Js.At(Host.Invoke("web.tools", Js.Obj()), "tools")))),
                    ("code_tool_names", Js.ArrOf(toolNames(Js.At(Host.Invoke("sandbox.tools", Js.Obj(("tool", "eval_code"))), "tools")))),
                    ("eval_output", Js.Clone(Js.At(Host.Invoke("sandbox.eval_expression", Js.Obj(("code", "1 + 2 * 3"))), "output"))));
            case "facade_surface_side_effect":
            {
                var store = handleOf(Host.Invoke("persistence.create", Js.Obj()));
                // The store object outlives the calls (released after the explicit close, as the Rust runner's attached object is).
                using var storeObject = Persistence.Adopt(store);
                var executed = new JsonArray();
                var lookedUp = new JsonArray();
                Func<string, string, string, JsonNode?, bool, JsonNode?> run = (intentId, key, tier, lookup, hasLookup) =>
                {
                    var registered = new List<string> { "charge" };
                    if (hasLookup)
                    {
                        registered.Add("__ish_status_lookup");
                    }
                    var probe = new SideEffectProbe(new List<(string, JsonNode?)>(), hasLookup ? lookup : null);
                    var request = Js.Obj(("handle", store), ("intent_id", intentId), ("step_id", "s1"), ("idempotency_key", key),
                        ("tool_name", "charge"), ("capability_tier", tier), ("arguments", Js.Obj(("amount", 5))), ("registered_handlers", Js.ArrOf(registered)));
                    JsonNode? result;
                    try
                    {
                        result = SideEffectEntry(request, probe, storeObject);
                    }
                    catch (InvokeError error)
                    {
                        result = Js.Obj(("error_code", error.Code));
                    }
                    List<(string, JsonNode?)> taken;
                    lock (probe.Gate)
                    {
                        taken = probe.Calls.ToList();
                        probe.Calls.Clear();
                    }
                    foreach (var (name, input) in taken)
                    {
                        if (name == "__ish_status_lookup")
                        {
                            lookedUp.Add(input);
                        }
                        else
                        {
                            executed.Add(input);
                        }
                    }
                    return result;
                };
                Func<string, string, JsonNode?> pending = (intentId, key) =>
                    Host.Invoke(
                        "persistence.intent.save",
                        Js.Obj(("handle", store), ("intent", Js.Obj(("intent_id", intentId), ("step_id", "s1"), ("idempotency_key", key),
                            ("tool_name", "charge"), ("arguments", Js.Obj(("amount", 5))), ("capability_tier", "status_lookup"),
                            ("status", "pending_intent"), ("created_at", 1), ("updated_at", 1)))));
                var first = run("i1", "k1", "stable_idempotency", null, false);
                var replay = run("i1", "k1", "stable_idempotency", null, false);
                pending("i2", "k2");
                var found = run(
                    "i2-retry",
                    "k2",
                    "status_lookup",
                    Js.Obj(("charged", "found")), true);
                pending("i3", "k3");
                var missed = run("i3-retry", "k3", "status_lookup", null, true);
                pending("i4", "k4");
                var unregistered = run("i4-retry", "k4", "status_lookup", null, false);
                close(store);
                return Js.Obj(("first", first), ("replay", replay), ("lookup_found", found), ("lookup_missed", missed),
                    ("lookup_unregistered", unregistered), ("execute_inputs", executed), ("lookup_inputs", lookedUp));
            }
            case "facade_surface_graph_builder":
            {
                var graph = Js.Obj(
                    ("entry", "fetch"), ("max_steps", 5),
                    ("nodes", Js.Arr(
                        Js.Obj(("id", "fetch"), ("handler", "fetch"), ("kind", "step"), ("output_key", "page")),
                        Js.Obj(("id", "summarize"), ("handler", "summarize"), ("kind", "step"), ("requires_approval", true)))),
                    ("edges", Js.Obj(("fetch", Js.Arr("summarize")), ("summarize", Js.Arr("END")))));
                using var built = Bridge.BuildGraph(graph);
                var validated = Host.Invoke(
                    "workflow.graph.validate",
                    Js.Obj(("handle", built.HandleId()), ("registered_handlers", Js.Arr("fetch", "summarize"))));
                return Js.Obj(("graph", graph), ("valid", Js.Clone(Js.At(validated, "valid"))), ("node_count", Js.Clone(Js.At(validated, "node_count"))));
            }
            default:
                throw new InvokeError($"not a facade-surface case kind: {kind}");
        }
    }

    /// <summary>The restored-surface cases (u-surface B1): every behaviour is one Rust operation (or a field of one).
    /// The observability and MCP facade cases (MetricsInterceptor, OTelInterceptor, McpClient, McpToolSet) through
    /// the Rust operations the generated facades call.</summary>
    public static JsonNode? ObservabilityMcpFacadeResults(JsonNode? testCase)
    {
        var kind = Js.Str(Js.At(testCase, "kind")) ?? "";
        Func<JsonNode?, string> handleOf = value => Js.Str(Js.At(value, "handle")) ?? "";
        Func<JsonNode?, string, JsonArray> names = (items, field) =>
            Js.AsArray(items) is { } list ? Js.ArrOf(list.Select(item => (object?)Js.Clone(Js.At(item, field)))) : new JsonArray();
        var requests = Js.AsArray(Js.At(testCase, "lifecycle_requests"))?.Select(Js.Clone).ToList() ?? new List<JsonNode?>();
        Func<JsonNode?> mcpCommand = () =>
        {
            try
            {
                // mcp.transport.start takes the server command line as one string (shlex.join of the words).
                var words = Js.AsArray(Js.Parse(Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MCP_SERVER_COMMAND") ?? "")) ?? new JsonArray();
                string Quote(string word) => word.Length > 0 && word.All(ch => char.IsAsciiLetterOrDigit(ch) || "@%+=:,./-_".Contains(ch))
                    ? word : "'" + word.Replace("'", "'\"'\"'") + "'";
                return JsonValue.Create(string.Join(" ", words.Select(word => Quote(Js.Str(word) ?? ""))));
            }
            catch (JsonException e)
            {
                throw new InvokeError(e.Message);
            }
        };
        switch (kind)
        {
            case "metrics_interceptor_facade":
            {
                var metrics = handleOf(Host.Invoke("metrics.create", Js.Obj()));
                foreach (var request in requests)
                {
                    Host.Invoke(
                        "metrics.on_lifecycle",
                        Js.Obj(("handle", metrics), ("request", request)));
                }
                Host.Invoke(
                    "metrics.record_call",
                    Js.Obj(("handle", metrics), ("entity_type", "model"), ("duration_ms", 2.5)));
                Host.Invoke("metrics.record_error", Js.Obj(("handle", metrics)));
                var snapshot = Host.Invoke("metrics.snapshot", Js.Obj(("handle", metrics)));
                var observer = Js.Clone(Js.At(Host.Invoke(
                    "metrics.observer",
                    Js.Obj(("handle", metrics), ("events", Js.Arr("after_model")), ("entity_types", Js.Arr("model")))), "observer"));
                var unfiltered = Js.Clone(Js.At(Host.Invoke("metrics.observer", Js.Obj(("handle", metrics))), "observer"));
                var keys = Js.AsObject(unfiltered)?.Select(p => p.Key).ToList() ?? new List<string>();
                keys.Sort(string.CompareOrdinal);
                Host.Invoke("handle.close", Js.Obj(("handle", metrics)));
                bool closedRejected;
                var o = Js.Obj(
                    ("snapshot", snapshot), ("metrics", Js.Clone(snapshot)), ("call_counts", Js.Clone(Js.At(snapshot, "calls"))),
                    ("errors_count", Js.Clone(Js.At(snapshot, "errors"))), ("total_duration_ms", Js.Clone(Js.At(snapshot, "total_duration_ms"))),
                    ("observer_kind", Js.Clone(Js.At(observer, "kind"))), ("observer_events", Js.Clone(Js.At(observer, "events"))),
                    ("observer_entity_types", Js.Clone(Js.At(observer, "entity_types"))), ("observer_handle_matches", Js.Str(Js.At(observer, "handle")) == metrics),
                    ("unfiltered_observer_keys", Js.ArrOf(keys)));
                try
                {
                    Host.Invoke("metrics.snapshot", Js.Obj(("handle", metrics)));
                    closedRejected = false;
                }
                catch (InvokeError)
                {
                    closedRejected = true;
                }
                o["closed_rejected"] = closedRejected;
                return o;
            }
            case "otel_interceptor_facade":
            {
                var created = Host.Invoke(
                    "otel.exporter.create",
                    Js.Obj(("service_name", "conformance-otel-facade"), ("headers", Js.Obj(("x-facade", "kept"))),
                        ("trace_export_data", "full"), ("export_to_memory", true), ("genai", true)));
                var preset = Host.Invoke(
                    "otel.exporter.create",
                    Js.Obj(("preset", "langtrace"), ("api_key", "trace-token"), ("export_to_memory", true)));
                var exporter = handleOf(created);
                foreach (var request in requests)
                {
                    Host.Invoke(
                        "otel.exporter.on_lifecycle",
                        Js.Obj(("handle", exporter), ("request", request)));
                }
                var described = Host.Invoke("otel.exporter.describe", Js.Obj(("handle", exporter)));
                var spans = Js.Clone(Js.At(Host.Invoke("otel.exporter.spans", Js.Obj(("handle", exporter))), "spans"));
                var observer = Js.Clone(Js.At(Host.Invoke(
                    "otel.exporter.observer",
                    Js.Obj(("handle", exporter), ("entity_types", Js.Arr("model")))), "observer"));
                var presetHeaders = Js.Clone(Js.At(Host.Invoke(
                    "otel.exporter.describe",
                    Js.Obj(("handle", Js.Clone(Js.At(preset, "handle"))))), "headers"));
                foreach (var opened in new[] { created, preset })
                {
                    Host.Invoke("handle.close", Js.Obj(("handle", Js.Clone(Js.At(opened, "handle")))));
                }
                return Js.Obj(
                    ("endpoint", Js.Clone(Js.At(created, "endpoint"))), ("service_name", Js.Clone(Js.At(created, "service_name"))),
                    ("trace_export_data", Js.Clone(Js.At(created, "trace_export_data"))), ("export_to_memory", Js.Clone(Js.At(created, "export_to_memory"))),
                    ("disabled", Js.Clone(Js.At(created, "disabled"))), ("genai", Js.Clone(Js.At(created, "genai"))), ("preset", Js.Clone(Js.At(created, "preset"))),
                    ("headers", Js.Clone(Js.At(described, "headers"))),
                    ("describe_service_name", Js.Clone(Js.At(described, "service_name"))), ("describe_genai", Js.Clone(Js.At(described, "genai"))),
                    ("describe_headers", Js.Clone(Js.At(described, "headers"))),
                    ("exported_span_count", Js.AsArray(spans)?.Count ?? 0),
                    ("observer_kind", Js.Clone(Js.At(observer, "kind"))), ("observer_entity_types", Js.Clone(Js.At(observer, "entity_types"))),
                    ("observer_handle_matches", Js.Str(Js.At(observer, "handle")) == exporter),
                    ("preset_name", Js.Clone(Js.At(preset, "preset"))), ("preset_endpoint", Js.Clone(Js.At(preset, "endpoint"))), ("preset_headers", presetHeaders));
            }
            case "otel_exporter_memory_limit":
            {
                // More tool spans than an exporter keeps in memory: the oldest are dropped and counted.
                var opened = handleOf(Host.Invoke("otel.exporter.create", Js.Obj(("service_name", "conformance-otel-limit"), ("export_to_memory", true))));
                var count = int.Parse(Js.At(testCase, "span_count")!.ToJsonString(), System.Globalization.CultureInfo.InvariantCulture);
                for (var number = 0; number < count; number++)
                {
                    var context = Js.Obj(("trace_id", "0123456789abcdef0123456789abcdef"), ("span_id", "0123456789abcdef"),
                        ("entity_type", "tool"), ("entity_name", $"tool-{number}"), ("duration_ms", 1));
                    Host.Invoke("otel.exporter.on_lifecycle", Js.Obj(("handle", opened), ("request", Js.Obj(("event", "after_tool"), ("context", context)))));
                }
                var answer = Host.Invoke("otel.exporter.spans", Js.Obj(("handle", opened)));
                Host.Invoke("handle.close", Js.Obj(("handle", opened)));
                var spans = Js.At(answer, "spans")!.AsArray();
                return Js.Obj(("kept", spans.Count), ("dropped", Js.Clone(Js.At(answer, "dropped"))),
                    ("first_name", Js.Clone(Js.At(spans[0], "name"))), ("last_name", Js.Clone(Js.At(spans[spans.Count - 1], "name"))));
            }
            case "otel_exporter_telemetry":
            {
                // Model and tool success/error spans, in the standard and the GenAI convention, kept in memory; and one span
                // exported over HTTP to the mock collector (its requests are read through the mock's barrier).
                Func<bool, JsonNode?> memorySpans = genai =>
                {
                    var exporterOptions = Js.Obj(("service_name", "conformance-otel"), ("trace_export_data", "full"), ("export_to_memory", true), ("genai", genai));
                    if (!genai) exporterOptions.Remove("genai");
                    var opened = handleOf(Host.Invoke("otel.exporter.create", exporterOptions));
                    foreach (var request in requests)
                    {
                        Host.Invoke("otel.exporter.on_lifecycle", Js.Obj(("handle", opened), ("request", request)));
                    }
                    var spans = Js.Clone(Js.At(Host.Invoke("otel.exporter.spans", Js.Obj(("handle", opened))), "spans"));
                    Host.Invoke("handle.close", Js.Obj(("handle", opened)));
                    return spans;
                };
                var standardSpans = memorySpans(false);
                var genaiSpans = memorySpans(true);
                var mockUrl = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL") ?? "";
                var network = handleOf(Host.Invoke(
                    "otel.exporter.create",
                    Js.Obj(
                        ("endpoint", $"{mockUrl}/traces"), ("headers", Js.Obj(("x-conformance-export", "kept"))),
                        ("service_name", "conformance-otel-network"), ("trace_export_data", "digest"))));
                Host.Invoke("otel.exporter.on_lifecycle", Js.Obj(("handle", network), ("request", requests[0])));
                JsonNode? collectorRequests;
                try
                {
                    using var http = new System.Net.Http.HttpClient { Timeout = TimeSpan.FromSeconds(15) };
                    var barrier = http.GetStringAsync($"{mockUrl}/__wait_for_otel").GetAwaiter().GetResult();
                    collectorRequests = Js.Clone(Js.At(Js.Parse(barrier), "requests"));
                }
                catch (Exception error)
                {
                    throw new InvokeError($"otel barrier failed: {error.Message}");
                }
                Host.Invoke("handle.close", Js.Obj(("handle", network)));
                return Js.Obj(("standard_spans", standardSpans), ("genai_spans", genaiSpans), ("collector_requests", collectorRequests));
            }
            case "mcp_client_facade":
            {
                var command = mcpCommand();
                var url = $"{Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL") ?? ""}/mcp";
                Func<JsonNode?, JsonNode?> refusal = request =>
                {
                    JsonNode? started;
                    try
                    {
                        started = Host.Invoke("mcp.transport.start", request);
                    }
                    catch (InvokeError error)
                    {
                        return Js.Node(error.Code);
                    }
                    try
                    {
                        Host.Invoke("mcp.transport.close", Js.Obj(("handle", Js.Clone(Js.At(started, "handle")))));
                    }
                    catch (InvokeError)
                    {
                    }
                    return null;
                };
                var missing = refusal(Js.Obj());
                var both = refusal(Js.Obj(("command", Js.Clone(command)), ("url", url)));
                var started = Host.Invoke(
                    "mcp.transport.start",
                    Js.Obj(("command", Js.Clone(command)), ("timeout", 5)));
                var client = handleOf(started);
                Func<string, JsonNode?, JsonNode?> call = (op, extra) =>
                {
                    var payload = extra;
                    payload!["handle"] = client;
                    return Host.Invoke(op, payload);
                };
                var prompt = call(
                    "mcp.transport.get_prompt",
                    Js.Obj(("name", "greet"), ("arguments", Js.Obj(("who", "ada")))));
                var results = Js.Obj(
                    ("transport", Js.Clone(Js.At(started, "transport"))),
                    ("tool_names", names(Js.At(call("mcp.transport.list_tools", Js.Obj()), "tools"), "name")),
                    ("tool_result", Js.Clone(Js.At(call("mcp.transport.call_tool", Js.Obj(("name", "echo"), ("arguments", Js.Obj(("value", 3))))), "text"))),
                    ("resource_uris", names(Js.At(call("mcp.transport.list_resources", Js.Obj()), "resources"), "uri")),
                    ("resource_text", Js.Clone(Js.At(Js.At(Js.Get(call("mcp.transport.read_resource", Js.Obj(("uri", "memo://greeting"))), "resource", "contents"), 0), "text"))),
                    ("prompt_names", names(Js.At(call("mcp.transport.list_prompts", Js.Obj()), "prompts"), "name")),
                    ("prompt_text", Js.Clone(Js.Get(Js.At(Js.Get(prompt, "prompt", "messages"), 0), "content", "text"))),
                    ("request_pong", Js.Bool(Js.Get(call("mcp.transport.request", Js.Obj(("method", "ping"))), "result", "pong")) == true),
                    ("agent_tool_names", names(Js.At(call("mcp.transport.agent_tools", Js.Obj()), "tools"), "name")),
                    ("missing_transport_code", missing), ("both_transports_code", both));
                call(
                    "mcp.transport.notify",
                    Js.Obj(("method", "notifications/progress"), ("params", Js.Obj(("token", "facade")))));
                Host.Invoke("mcp.transport.close", Js.Obj(("handle", client)));
                var results2 = results;
                bool closedRejected;
                try
                {
                    call("mcp.transport.list_tools", Js.Obj());
                    closedRejected = false;
                }
                catch (InvokeError)
                {
                    closedRejected = true;
                }
                results2["closed_rejected"] = closedRejected;
                return results2;
            }
            case "model_providers_facade":
            {
                Func<JsonNode?, JsonNode?> config = request => Js.Clone(Js.At(Host.Invoke("model.config", request), "config"));
                Func<JsonNode?, string?> code = request =>
                {
                    try
                    {
                        Host.Invoke("model.config", request);
                        return null;
                    }
                    catch (InvokeError error)
                    {
                        return error.Code;
                    }
                };
                return Js.Obj(
                    ("anthropic", config(Js.Obj(("provider", "anthropic"), ("model", "claude-sonnet-4-5"), ("max_output_tokens", 256)))),
                    ("gemini", config(Js.Obj(("provider", "gemini"), ("model", "gemini-2.5-flash"), ("temperature", 0.5)))),
                    ("openai_chat", config(Js.Obj(("provider", "openai_chat"), ("model", "gpt-4.1-mini"), ("retry_attempts", 2)))),
                    ("openai_responses", config(Js.Obj(("provider", "openai_responses"), ("model", "gpt-4.1"), ("store", false)))),
                    ("openai_compatible", config(Js.Obj(("provider", "openai_compatible"), ("model", "llama3"), ("base_url", "http://localhost:11434/v1")))),
                    ("resolved_anthropic", config(Js.Obj(("model", "claude-3-5-haiku")))),
                    ("resolved_gemini", config(Js.Obj(("model", "gemini-2.0-flash")))),
                    ("missing_base_url_code", code(Js.Obj(("provider", "openai_compatible"), ("model", "llama3")))),
                    ("missing_model_code", code(Js.Obj())));
            }
            case "mcp_tool_set_facade":
            {
                var command = mcpCommand();
                var owned = handleOf(Host.Invoke(
                    "mcp.transport.start",
                    Js.Obj(("command", Js.Clone(command)), ("timeout", 5))));
                var ownedTools = Js.Clone(Js.At(Host.Invoke("mcp.transport.agent_tools", Js.Obj(("handle", owned))), "tools"));
                Host.Invoke("mcp.transport.close", Js.Obj(("handle", owned)));
                var client = handleOf(Host.Invoke(
                    "mcp.transport.start",
                    Js.Obj(("command", Js.Clone(command)), ("timeout", 5))));
                var borrowedTools = Js.Clone(Js.At(Host.Invoke("mcp.transport.agent_tools", Js.Obj(("handle", client))), "tools"));
                var pong = Js.Bool(Js.Get(Host.Invoke(
                    "mcp.transport.request",
                    Js.Obj(("handle", client), ("method", "ping"))), "result", "pong")) == true;
                Host.Invoke("mcp.transport.close", Js.Obj(("handle", client)));
                return Js.Obj(
                    ("owned_tool_names", names(ownedTools, "name")),
                    ("owned_required", Js.Clone(Js.Get(Js.At(ownedTools, 0), "schema", "required"))),
                    ("borrowed_tool_names", names(borrowedTools, "name")),
                    ("owner_usable_after_borrowed_close", pong));
            }
            default:
                return null;
        }
    }
}
