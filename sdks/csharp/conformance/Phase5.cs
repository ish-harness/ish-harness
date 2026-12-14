// run_case lines 6127-7161 (slice S8): plan, AGENTS.md and memory store, event bus, mailbox/A2A limits and the workflow
// result cases (facade dispatch, approval resume helpers, callback-step adapter/lifecycle, approval resume/reject,
// implicit positions, subagent portable ops, subagent config validation).
using System.Diagnostics;
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;

namespace Ish.Harness.Conformance;

public static partial class Runner
{
    public static void Phase5(Ctx c)
    {
        Phase5Plan(c);
        Phase5Memory(c);
        Phase5Events(c);
        Phase5MailboxA2aLimits(c);
        Phase5Workflow(c);
    }

    private static JsonNode? Inv5(string op, JsonNode? payload) => Host.Invoke(op, payload);

    private static string HandleOf5(JsonNode? response) => Js.Str(Js.At(response, "handle")) ?? "";

    private static bool CaseFlag5(Ctx c, string key) => Js.Bool(Js.At(c.TestCase, key)) ?? false;

    private static int ArrLen5(JsonNode? node) => Js.AsArray(node)?.Count ?? 0;

    private static List<JsonNode?> ArrList5(JsonNode? node) => Js.AsArray(node)?.Select(n => Js.Clone(n)).ToList() ?? new List<JsonNode?>();

    private static void Phase5Plan(Ctx c)
    {
        c.PlanResults = null;
        if (c.PlanningHandle is { } ph0)
        {
            c.PlanResults = Js.Obj(
                ("steps", Js.At(Inv5("plan.steps", Js.Obj(("handle", ph0))), "steps")),
                ("markdown", Js.At(Inv5("plan.markdown", Js.Obj(("handle", ph0))), "markdown")));
        }
        if (CaseFlag5(c, "plan_state"))
        {
            var ph = HandleOf5(Inv5("plan.create", new JsonObject()));
            Inv5("plan.update", Js.Obj(
                ("handle", ph),
                ("steps", Js.Arr(
                    Js.Obj(("title", "Inspect"), ("status", "completed"), ("notes", "evidence collected")),
                    Js.Obj(("id", "custom"), ("title", "Implement"), ("status", "in_progress"), ("notes", "patch pending"))))));
            c.PlanResults = Js.Obj(
                ("steps", Js.At(Inv5("plan.steps", Js.Obj(("handle", ph))), "steps")),
                ("markdown", Js.At(Inv5("plan.markdown", Js.Obj(("handle", ph))), "markdown")));
            Inv5("handle.close", Js.Obj(("handle", ph)));
        }
    }

    private static void Phase5Memory(Ctx c)
    {
        c.MemoryResults = null;
        if (CaseFlag5(c, "agents_md_memory"))
        {
            var dir = UniqueTempDir("ish-conformance-agents-md-");
            var p = Path.Combine(dir, "AGENTS.md");
            File.WriteAllText(p, "# Project Notes\nExisting guidance.\n");
            var ah = HandleOf5(Inv5("agents_md.create", Js.Obj(("path", p))));
            var initial = Js.Clone(Js.At(Inv5("agents_md.load", Js.Obj(("handle", ah))), "content"));
            Inv5("agents_md.append", Js.Obj(("handle", ah), ("content", "Use the shared API.")));
            Inv5("agents_md.append_pitfall", Js.Obj(("handle", ah), ("pitfall", "Avoid stale state"), ("context", "cross-SDK")));
            var finalC = Js.Clone(Js.At(Inv5("agents_md.load", Js.Obj(("handle", ah))), "content"));
            c.MemoryResults = Js.Obj(("initial", initial), ("final", finalC));
            Inv5("handle.close", Js.Obj(("handle", ah)));
            c.TempGuards.Add(new TempDirGuard(dir));
        }
        if (c.PortableMemoryHandle is { } mh)
        {
            var facH = HandleOf5(Inv5("memory.create", new JsonObject()));
            Inv5("memory.store", Js.Obj(("handle", facH), ("key", "default-scope-probe"), ("content", "Default scope is Rust-owned.")));
            var facEntry = Js.Clone(Js.At(Js.At(Inv5("memory.search", Js.Obj(("handle", facH), ("query", "Default scope is Rust-owned."))), "results"), 0));
            var emptyScopeH = HandleOf5(Inv5("memory.create", Js.Obj(("default_scope", ""))));
            Inv5("memory.store", Js.Obj(("handle", emptyScopeH), ("key", "empty-default-scope-probe"), ("content", "Empty default scope is Rust-owned.")));
            var emptyScopeDefaultEntry = Js.Clone(Js.At(Js.At(Inv5("memory.search", Js.Obj(("handle", emptyScopeH), ("query", "Empty default scope is Rust-owned."))), "results"), 0));
            var search = Inv5("memory.search", Js.Obj(("handle", mh), ("query", "quartz ledger invoice"), ("scope", "project")));
            var defEntry = Js.Clone(Js.At(Js.At(Inv5("memory.search", Js.Obj(("handle", mh), ("query", "Remember the shared API."))), "results"), 0));
            var emptyEntry = Js.Clone(Js.At(Js.At(Inv5("memory.search", Js.Obj(("handle", mh), ("query", "A deliberate empty scope."))), "results"), 0));
            var defVal = Js.Clone(Js.At(Inv5("memory.get", Js.Obj(("handle", mh), ("key", "default-note"))), "value"));
            var ovrVal = Js.Clone(Js.At(Inv5("memory.get", Js.Obj(("handle", mh), ("key", "invoice"), ("scope", "project"))), "value"));
            var recall = Js.Clone(Js.At(Inv5("memory.recall", Js.Obj(("handle", mh), ("query", "quartz ledger invoice"), ("scope", "project"))), "text"));
            var promptB = Js.Clone(Js.At(Inv5("memory.prompt", Js.Obj(("handle", mh))), "prompt_block"));
            var toolNames = new JsonArray();
            foreach (var t in Js.AsArray(Js.At(Inv5("memory.agent_tools", Js.Obj(("handle", mh))), "tools")) ?? new JsonArray())
            {
                toolNames.Add(Js.Clone(Js.At(t, "name")));
            }
            var persVal = Js.Clone(Js.At(Inv5("memory.get", Js.Obj(("handle", mh), ("key", "model-note"))), "value"));

            Inv5("memory.store", Js.Obj(("handle", mh), ("key", "async-adapter-probe"), ("content", "Stored through async API"), ("scope", "async")));
            var asyncM = ArrList5(Js.At(Inv5("memory.search", Js.Obj(("handle", mh), ("query", "Stored through async API"), ("scope", "async"))), "results"));
            var asyncV = Js.Clone(Js.At(Inv5("memory.get", Js.Obj(("handle", mh), ("key", "async-adapter-probe"), ("scope", "async"))), "value"));
            var asyncEq = Js.Str(asyncV) == "Stored through async API"
                && asyncM.Count == 1
                && Js.Str(Js.At(asyncM[0], "scope")) == "async"
                && Js.Str(Js.At(asyncM[0], "key")) == "async-adapter-probe"
                && Js.Str(Js.At(asyncM[0], "content")) == "Stored through async API";

            Inv5("memory.store", Js.Obj(("handle", mh), ("key", "shared-config"), ("content", "Alpha deployment target"), ("scope", "team")));
            Inv5("memory.store", Js.Obj(("handle", mh), ("key", "shared-config"), ("content", "Beta deployment target"), ("scope", "project")));
            Inv5("memory.store", Js.Obj(("handle", mh), ("key", "shared-config"), ("content", "Gamma deployment target"), ("scope", "team")));
            var dupProj = Js.Clone(Js.At(Inv5("memory.get", Js.Obj(("handle", mh), ("key", "shared-config"), ("scope", "project"))), "value"));
            var dupUnscoped = Js.Clone(Js.At(Inv5("memory.get", Js.Obj(("handle", mh), ("key", "shared-config"))), "value"));
            var oldResults = Js.AsArray(Js.At(Inv5("memory.search", Js.Obj(("handle", mh), ("query", "Alpha deployment target"))), "results"));
            var oldRemoved = oldResults is not null && oldResults.Count == 0;
            var updS = ArrList5(Js.At(Inv5("memory.search", Js.Obj(("handle", mh), ("query", "Gamma deployment target"))), "results"));
            var newSearchable = updS.Count == 1
                && Js.Str(Js.At(updS[0], "scope")) == "team"
                && Js.Str(Js.At(updS[0], "key")) == "shared-config"
                && Js.Str(Js.At(updS[0], "content")) == "Gamma deployment target";
            Inv5("memory.clear", Js.Obj(("handle", mh)));
            var clearedV = Js.Clone(Js.At(Inv5("memory.get", Js.Obj(("handle", mh), ("key", "invoice"), ("scope", "project"))), "value"));
            Inv5("handle.close", Js.Obj(("handle", facH)));
            Inv5("handle.close", Js.Obj(("handle", emptyScopeH)));

            c.MemoryResults = Js.Obj(
                ("default_scope_name", Js.At(defEntry, "scope")),
                ("factory_default_scope_name", Js.At(facEntry, "scope")),
                ("empty_default_scope_name", Js.At(emptyScopeDefaultEntry, "scope")),
                ("empty_scope_name", Js.At(emptyEntry, "scope")),
                ("default_scope_value", defVal),
                ("override_scope_value", ovrVal),
                ("search_entries", Js.At(search, "results")),
                ("recall_contains", recall),
                ("prompt_contains", promptB),
                ("tool_names", toolNames),
                ("persisted_value", persVal),
                ("store_get_search_roundtrip", asyncEq),
                ("duplicate_scope_project_value", dupProj),
                ("duplicate_scope_unscoped_value", dupUnscoped),
                ("old_terms_removed_after_overwrite", oldRemoved),
                ("new_terms_searchable_after_overwrite", newSearchable),
                ("cleared_value", clearedV));
            if (CaseFlag5(c, "durable_memory"))
            {
                Inv5("memory.store", Js.Obj(("handle", mh), ("key", "durable-pref"), ("content", "reusable preference"), ("scope", "user")));
                var persistence = c.DurableMemoryPersistenceHandle ?? throw new InvalidOperationException("called `Option::unwrap()` on a `None` value");
                var reopened = HandleOf5(Inv5("memory.create", Js.Obj(("default_scope", "team"), ("persistence_handle", persistence), ("namespace", "conformance-memory-user-a"))));
                var isolated = HandleOf5(Inv5("memory.create", Js.Obj(("default_scope", "team"), ("persistence_handle", persistence), ("namespace", "conformance-memory-user-b"))));
                var reopenedValue = Js.Clone(Js.At(Inv5("memory.get", Js.Obj(("handle", reopened), ("key", "durable-pref"), ("scope", "user"))), "value"));
                var searchCount = ArrLen5(Js.At(Inv5("memory.search", Js.Obj(("handle", reopened), ("query", "reusable preference"), ("scope", "user"))), "results"));
                var isolatedValue = Js.At(Inv5("memory.get", Js.Obj(("handle", isolated), ("key", "durable-pref"), ("scope", "user"))), "value") is null;
                var results = (JsonObject)c.MemoryResults;
                results["durable_reopened_value"] = reopenedValue;
                results["durable_search_count"] = Js.Node(searchCount);
                results["durable_namespace_isolated"] = Js.Node(isolatedValue);
                Inv5("handle.close", Js.Obj(("handle", reopened)));
                Inv5("handle.close", Js.Obj(("handle", isolated)));
            }
        }
    }

    private static void Phase5Events(Ctx c)
    {
        c.EventResults = null;
        if (!CaseFlag5(c, "event_bus")) return;
        var ebH = HandleOf5(Inv5("events.create", new JsonObject()));
        var mbH = HandleOf5(Inv5("events.mailbox.create", new JsonObject()));
        var sub = Js.Str(Js.At(Inv5("events.subscribe", Js.Obj(("handle", ebH), ("pattern", "tasks.ready"))), "subscription")) ?? "";
        Inv5("events.publish", Js.Obj(("handle", ebH), ("topic", "tasks.ready"), ("payload", Js.Obj(("task", "inspect"), ("attempt", 2))), ("source", "conformance")));
        var poll = Inv5("events.poll", Js.Obj(("subscription", sub)));
        var ev = Js.Clone(Js.At(Js.At(Inv5("events.history", Js.Obj(("handle", ebH))), "events"), 0));
        var defSub = Js.Str(Js.At(Inv5("events.subscribe", Js.Obj(("handle", ebH), ("pattern", "limit.default"))), "subscription")) ?? "";
        for (var idx = 0; idx < 102; idx++)
        {
            Inv5("events.publish", Js.Obj(("handle", ebH), ("topic", "limit.default"), ("payload", Js.Obj(("sequence", idx))), ("source", "conformance")));
        }
        var defPoll = Inv5("events.poll", Js.Obj(("subscription", defSub)));
        var zSub = Js.Str(Js.At(Inv5("events.subscribe", Js.Obj(("handle", ebH), ("pattern", "limit.zero"))), "subscription")) ?? "";
        for (var idx = 0; idx < 2; idx++)
        {
            Inv5("events.publish", Js.Obj(("handle", ebH), ("topic", "limit.zero"), ("payload", Js.Obj(("sequence", idx))), ("source", "conformance")));
        }
        var zPoll = Inv5("events.poll", Js.Obj(("subscription", zSub), ("limit", 0)));
        JsonNode? negErr;
        try
        {
            Inv5("events.poll", Js.Obj(("subscription", zSub), ("limit", -1)));
            negErr = null;
        }
        catch (InvokeError e)
        {
            negErr = JsonValue.Create(e.Message);
        }
        Inv5("events.publish", Js.Obj(("handle", ebH), ("topic", "inbox.worker"), ("payload", Js.Obj(("message", "timestamp probe"))), ("source", "conformance")));
        var inbox0 = ArrLen5(Js.At(Inv5("events.inbox", Js.Obj(("handle", ebH), ("agent", "worker"), ("since_timestamp", 0))), "events"));
        var inboxF = ArrLen5(Js.At(Inv5("events.inbox", Js.Obj(("handle", ebH), ("agent", "worker"), ("since_timestamp", 4102444800UL))), "events"));
        Inv5("events.mailbox.send", Js.Obj(("handle", mbH), ("topic", "stats.probe"), ("payload", Js.Obj(("sequence", 1)))));
        var mbStats = Inv5("events.mailbox.stats", Js.Obj(("handle", mbH)));
        var ovrMbH = HandleOf5(Inv5("events.mailbox.create", Js.Obj(("max_queue_messages", 1))));
        Inv5("events.mailbox.send", Js.Obj(("handle", ovrMbH), ("topic", "override.probe"), ("payload", Js.Obj(("sequence", 1)))));
        Inv5("events.mailbox.send", Js.Obj(("handle", ovrMbH), ("topic", "override.probe"), ("payload", Js.Obj(("sequence", 2)))));
        var ovrStats = Inv5("events.mailbox.stats", Js.Obj(("handle", ovrMbH)));
        var telTags = Js.Clone(Js.At(Inv5("events.mailbox.telemetry_tags", Js.Obj(("message_class", "WorkflowStateTransitions"), ("status", "success"))), "tags"));
        Inv5("handle.close", Js.Obj(("handle", ovrMbH)));
        Inv5("handle.close", Js.Obj(("handle", mbH)));
        bool closedMbRej;
        try
        {
            Inv5("events.mailbox.stats", Js.Obj(("handle", mbH)));
            closedMbRej = false;
        }
        catch (InvokeError)
        {
            closedMbRej = true;
        }
        Inv5("handle.close", Js.Obj(("handle", ebH)));

        JsonNode? firstPayload;
        try
        {
            firstPayload = Js.Parse(Js.Str(Js.At(Js.At(poll, "messages"), 0)) ?? "{}");
        }
        catch (JsonException)
        {
            firstPayload = null;
        }
        c.EventResults = Js.Obj(
            ("topic", Js.At(ev, "topic")),
            ("source", Js.At(ev, "source")),
            ("payload", firstPayload),
            ("lagged", Js.At(poll, "lagged")),
            ("count", ArrLen5(Js.At(poll, "messages"))),
            ("default_limit_count", ArrLen5(Js.At(defPoll, "messages"))),
            ("zero_limit_count", ArrLen5(Js.At(zPoll, "messages"))),
            ("negative_limit_error", negErr),
            ("telemetry_tags", telTags),
            ("inbox_since_zero_count", inbox0),
            ("inbox_since_future_count", inboxF),
            ("mailbox_stats_len", Js.At(mbStats, "len")),
            ("mailbox_stats_has_bytes", (Js.U64(Js.At(mbStats, "current_bytes")) ?? 0) > 0),
            ("single_quota_override_len", Js.At(ovrStats, "len")),
            ("closed_mailbox_rejected", closedMbRej));
    }

    private static void Phase5MailboxA2aLimits(Ctx c)
    {
        c.MailboxA2aLimitResults = null;
        if (!CaseFlag5(c, "mailbox_a2a_limit_probes")) return;
        string CapErr(string op, JsonNode? pl)
        {
            try
            {
                Inv5(op, pl);
                return "accepted";
            }
            catch (InvokeError e)
            {
                return e.Message;
            }
        }
        var defMb = HandleOf5(Inv5("events.mailbox.create", new JsonObject()));
        var zMb = HandleOf5(Inv5("events.mailbox.create", Js.Obj(("max_queue_messages", 0))));
        var defA2a = HandleOf5(Inv5("a2a.create", new JsonObject()));
        var zCapA2a = HandleOf5(Inv5("a2a.create", Js.Obj(("max_messages", 0))));
        var zHistA2a = HandleOf5(Inv5("a2a.create", new JsonObject()));

        c.MailboxA2aLimitResults = Js.Obj(
            ("mailbox_default_len", Js.At(Inv5("events.mailbox.stats", Js.Obj(("handle", defMb))), "len")),
            ("mailbox_zero_len", Js.At(Inv5("events.mailbox.stats", Js.Obj(("handle", zMb))), "len")),
            ("mailbox_negative_errors", Js.Obj(
                ("max_queue_messages", CapErr("events.mailbox.create", Js.Obj(("max_queue_messages", -1)))),
                ("max_queue_bytes", CapErr("events.mailbox.create", Js.Obj(("max_queue_bytes", -1)))),
                ("max_message_bytes", CapErr("events.mailbox.create", Js.Obj(("max_message_bytes", -1)))),
                ("max_tenant_backlog_bytes", CapErr("events.mailbox.create", Js.Obj(("max_tenant_backlog_bytes", -1)))))),
            ("mailbox_fractional_errors", Js.Obj(
                ("max_queue_messages", CapErr("events.mailbox.create", Js.Obj(("max_queue_messages", 1.5)))),
                ("max_queue_bytes", CapErr("events.mailbox.create", Js.Obj(("max_queue_bytes", 1.5)))),
                ("max_message_bytes", CapErr("events.mailbox.create", Js.Obj(("max_message_bytes", 1.5)))),
                ("max_tenant_backlog_bytes", CapErr("events.mailbox.create", Js.Obj(("max_tenant_backlog_bytes", 1.5)))))),
            ("a2a_default_history_count", ArrLen5(Js.At(Inv5("a2a.history", Js.Obj(("handle", defA2a))), "messages"))),
            ("a2a_zero_capacity_history_count", ArrLen5(Js.At(Inv5("a2a.history", Js.Obj(("handle", zCapA2a))), "messages"))),
            ("a2a_zero_history_limit_count", ArrLen5(Js.At(Inv5("a2a.history", Js.Obj(("handle", zHistA2a), ("limit", 0))), "messages"))),
            ("a2a_negative_errors", Js.Obj(
                ("max_messages", CapErr("a2a.create", Js.Obj(("max_messages", -1)))),
                ("max_bytes", CapErr("a2a.create", Js.Obj(("max_bytes", -1)))),
                ("history_limit", CapErr("a2a.history", Js.Obj(("handle", defA2a), ("limit", -1)))))),
            ("a2a_fractional_errors", Js.Obj(
                ("max_messages", CapErr("a2a.create", Js.Obj(("max_messages", 1.5)))),
                ("max_bytes", CapErr("a2a.create", Js.Obj(("max_bytes", 1.5)))),
                ("history_limit", CapErr("a2a.history", Js.Obj(("handle", defA2a), ("limit", 1.5)))))),
            ("protocol_registration_errors", Js.Obj(
                ("mcp_tool_without_name", CapErr("mcp.server.register", Js.Obj(("kind", "tool"), ("descriptor", Js.Obj(("description", "no name"))), ("has_handler", true)))),
                ("mcp_resource_with_numeric_uri", CapErr("mcp.server.register", Js.Obj(("kind", "resource"), ("descriptor", Js.Obj(("uri", 1))), ("has_handler", true)))),
                ("mcp_template_without_handler", CapErr("mcp.server.register", Js.Obj(("kind", "template"), ("descriptor", Js.Obj(("uriTemplate", "file:///{id}"))), ("has_handler", false)))),
                ("mcp_prompt_without_handler", CapErr("mcp.server.register", Js.Obj(("kind", "prompt"), ("descriptor", Js.Obj(("name", "greet"))), ("has_handler", false)))),
                ("a2a_endpoint_without_handler", CapErr("a2a.endpoint.register", Js.Obj(("handle", defA2a), ("name", "worker"), ("has_handler", false)))))));
        foreach (var h in new[] { defMb, zMb, defA2a, zCapA2a, zHistA2a })
        {
            Inv5("handle.close", Js.Obj(("handle", h)));
        }
    }

    private static void Phase5Workflow(Ctx c)
    {
        var kind = c.Kind;
        c.WorkflowResults = null;
        if (kind is "persistence_diagnostics" or "approval_resume_session" or "durable_workflow_methods")
        {
            c.WorkflowResults = FacadeMethodResults(kind);
        }
        if (kind.StartsWith("facade_surface_", StringComparison.Ordinal))
        {
            c.WorkflowResults = FacadeSurfaceResults(kind);
        }
        if (kind is "persistence_write_diagnostics"
            or "snapshot_payload_validation"
            or "persistence_db_path"
            or "tool_openai_tool"
            or "mailbox_stats_fields"
            or "approval_resume_session_settle"
            or "skills_bind_tool"
            or "data_policy_engine"
            or "policy_rule_json")
        {
            c.WorkflowResults = RestoredSurfaceResults(kind);
        }
        if (kind is "metrics_interceptor_facade"
            or "otel_interceptor_facade"
            or "mcp_client_facade"
            or "mcp_tool_set_facade"
            or "model_providers_facade")
        {
            c.WorkflowResults = ObservabilityMcpFacadeResults(c.TestCase);
        }
        if (kind == "approval_resume_rust_helpers")
        {
            Phase5ApprovalResumeRustHelpers(c);
        }
        if (kind == "workflow_adapter")
        {
            Phase5WorkflowAdapter(c);
        }
        if (kind == "workflow_callback_step_lifecycle")
        {
            Phase5WorkflowCallbackStepLifecycle(c);
        }
        if (kind == "workflow_approval_resume")
        {
            Phase5WorkflowApprovalResume(c);
        }
        else if (kind == "workflow_implicit_positions")
        {
            Phase5WorkflowImplicitPositions(c);
        }
        else if (kind == "workflow_approval_reject")
        {
            Phase5WorkflowApprovalReject(c);
        }
        else if (kind == "workflow_subagent_portable_ops")
        {
            Phase5WorkflowSubagentPortableOps(c);
        }
        else if (kind == "subagent_config_validation")
        {
            Phase5SubagentConfigValidation(c);
        }
    }

    private static void Phase5ApprovalResumeRustHelpers(Ctx c)
    {
        var storeHandle = HandleOf5(Inv5("persistence.create", new JsonObject()));
        JsonNode? result = null;
        InvokeError? failure = null;
        try
        {
            result = ApprovalResumeRustHelpersBody5(storeHandle);
        }
        catch (InvokeError error)
        {
            failure = error;
        }
        Inv5("handle.close", Js.Obj(("handle", storeHandle)));
        if (failure is not null) throw failure;
        c.WorkflowResults = result;
    }

    private static JsonNode? ApprovalResumeRustHelpersBody5(string storeHandle)
    {
        var history = Js.Clone(Js.At(Inv5("approval.resume.history", Js.Obj(
            ("history", Js.Arr(Js.Obj(("role", "assistant"), ("content", "seed")))),
            ("warning", "[ENVIRONMENT DRIFT WARNING: 1 files modified.]"),
            ("actions", Js.Arr(
                Js.Obj(("id", "call_success"), ("name", "write"), ("arguments", new JsonObject())),
                Js.Obj(("id", "call_missing"), ("name", "missing_tool"), ("arguments", new JsonObject())))),
            ("action_results", Js.Arr(Js.Obj(("id", "call_success"), ("content", "written")))))), "history"));
        var statuses = new Dictionary<string, JsonNode?>();
        var failedClaimToken = "";
        foreach (var (snapshotId, actionId, outcome) in new[]
                 {
                     ("conformance-approval-completed", "call_complete", "completed"),
                     ("conformance-approval-failed", "call_fail", "failed"),
                 })
        {
            Inv5("persistence.snapshot.save", Js.Obj(
                ("handle", storeHandle), ("snapshot_id", snapshotId), ("updated_at", 1.0),
                ("payload", Js.Obj(
                    ("snapshot_id", snapshotId), ("status", "pending_approval"), ("trace_id", "tr_conformance"),
                    ("step_index", 0), ("history_json", "[]"),
                    // serde_json::to_string of a json! object: keys sorted (no preserve_order).
                    ("pending_actions_json", Js.Dump(Js.Arr(Js.Obj(("arguments", new JsonObject()), ("id", actionId), ("name", "write")))))))));
            var begun = Inv5("approval.resume.begin", Js.Obj(("handle", storeHandle), ("snapshot_id", snapshotId), ("approved", true)));
            var claimToken = Js.Str(Js.At(begun, "claim_token")) ?? "";
            if (outcome == "failed")
            {
                failedClaimToken = claimToken;
            }
            Inv5("approval.resume.settle", Js.Obj(("handle", storeHandle), ("snapshot_id", snapshotId), ("claim_token", claimToken), ("outcome", outcome)));
            statuses[snapshotId] = Js.Clone(Js.At(Js.At(Inv5("persistence.snapshot.get_resume_claim", Js.Obj(("handle", storeHandle), ("snapshot_id", snapshotId))), "claim"), "status"));
        }
        bool duplicateRejected;
        try
        {
            Inv5("approval.resume.settle", Js.Obj(
                ("handle", storeHandle), ("snapshot_id", "conformance-approval-failed"),
                ("claim_token", failedClaimToken), ("outcome", "failed")));
            duplicateRejected = false;
        }
        catch (InvokeError)
        {
            duplicateRejected = true;
        }
        var historyItems = Js.AsArray(history) ?? throw new InvalidOperationException("called `Option::unwrap()` on a `None` value");
        var contents = new JsonArray();
        foreach (var item in historyItems) contents.Add(Js.Clone(Js.At(item, "content")));
        var toolIds = new JsonArray();
        foreach (var item in historyItems) toolIds.Add(JsonValue.Create(Js.Str(Js.At(item, "tool_call_id")) ?? ""));
        var progressId = "conformance-approval-progress";
        Inv5("persistence.snapshot.save", Js.Obj(
            ("handle", storeHandle), ("snapshot_id", progressId), ("updated_at", 1.0),
            ("payload", Js.Obj(("snapshot_id", progressId), ("status", "pending_approval"), ("trace_id", "tr_conformance"),
                ("step_index", 0), ("history_json", "[]"), ("pending_actions_json", "[{\"id\":\"call-progress\",\"name\":\"write\",\"arguments\":{}}]")))));
        var progressBegin = Inv5("approval.resume.begin", Js.Obj(("handle", storeHandle), ("snapshot_id", progressId), ("approved", true)));
        var progressSaved = Inv5("approval.resume.save_progress", Js.Obj(
            ("handle", storeHandle), ("snapshot_id", progressId),
            ("expected_revision", Js.At(progressBegin, "revision")), ("claim_token", Js.At(progressBegin, "claim_token")),
            ("approved", true), ("history", history)));
        var progressPersisted = Js.Clone(Js.At(Inv5("persistence.snapshot.get", Js.Obj(("handle", storeHandle), ("snapshot_id", progressId))), "payload"));
        return Js.Obj(
            ("history_contents", contents), ("history_tool_ids", toolIds),
            ("completed_settled", Js.Str(statuses["conformance-approval-completed"]) == "completed"),
            ("failed_settled", Js.Str(statuses["conformance-approval-failed"]) == "uncertain"),
            ("duplicate_settlement_rejected", duplicateRejected),
            ("completed_claim_status", statuses["conformance-approval-completed"]),
            ("failed_claim_status", statuses["conformance-approval-failed"]),
            ("progress_snapshot_matches_persisted", Js.Eq(Js.At(progressSaved, "snapshot"), progressPersisted)),
            ("progress_revision", Js.At(progressSaved, "revision")));
    }

    private static void Phase5WorkflowAdapter(Ctx c)
    {
        var gate = new object();
        var rows = new Dictionary<string, JsonNode?>();
        var adapter = StorageHandler.Blocking((storageRequest, _) =>
        {
            var request = Host.ToJson(storageRequest);
            var method = Js.Str(Js.At(request, "method")) ?? "";
            var payload = Js.Clone(Js.At(request, "arguments"));
            var key = $"{Js.Str(Js.At(payload, "workflow_id")) ?? ""}/{Js.Str(Js.At(payload, "step_name")) ?? ""}/{Js.Str(Js.At(payload, "step_key")) ?? ""}";
            lock (gate)
            {
                switch (method)
                {
                    case "get_step_result":
                        return Js.El(rows.TryGetValue(key, out var existing) ? Js.Clone(existing) : Js.Clone(Js.At(payload, "absent")));
                    case "claim_workflow_step":
                    {
                        if (rows.ContainsKey(key))
                        {
                            return Js.El(JsonValue.Create(false));
                        }
                        var row = Js.Clone(payload) as JsonObject ?? new JsonObject();
                        row["status"] = "running";
                        row["input"] = Js.Clone(Js.At(payload, "input_payload"));
                        rows[key] = row;
                        return Js.El(JsonValue.Create(true));
                    }
                    case "save_step_result":
                    {
                        var row = Js.Clone(payload) as JsonObject ?? new JsonObject();
                        row["input"] = Js.Clone(Js.At(payload, "input_payload"));
                        row["output"] = Js.Clone(Js.At(payload, "output_payload"));
                        rows[key] = row;
                        return Js.El(Js.Clone(Js.At(payload, "absent")));
                    }
                    default:
                        throw new IshException(null, $"unknown workflow adapter callback {method}");
                }
            }
        });
        PersistenceStore adapterStore;
        string handle;
        try
        {
            adapterStore = Host.SharedClient().OpenPersistenceConnector(
                Host.Typed<PersistenceOpenConnectorRequest>(Js.Obj(("mode", "Memory"), ("workflow_adapter", true),
                    ("connector_methods", Js.Arr("get_step_result", "claim_workflow_step", "save_step_result")))),
                adapter,
                null);
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
        using (adapterStore)
        {
            try
            {
                handle = adapterStore.HandleId();
            }
            catch (IshException error)
            {
                throw InvokeError.From(error);
            }
            var request = Js.Obj(("handle", handle), ("workflow_id", "adapter-workflow"), ("step_name", "work"),
                ("step_key", "fixed"), ("input", Js.Obj(("value", 1))));
            var prepared = Inv5("workflow.callback_step.prepare", Js.Clone(request));
            if (Js.Str(Js.At(prepared, "status")) != "execute")
            {
                throw new InvokeError("callback adapter did not claim the step");
            }
            var finished = Inv5("workflow.callback_step.finish", Js.Obj(("handle", handle),
                ("workflow_id", "adapter-workflow"), ("step_name", "work"), ("step_key", "fixed"),
                ("input", Js.Obj(("value", 1))), ("status", "completed"), ("output", Js.Obj(("answer", 42)))));
            var replay = Inv5("workflow.callback_step.prepare", request);
            Inv5("handle.close", Js.Obj(("handle", handle)));
            c.WorkflowResults = Js.Obj(("first", Js.At(finished, "output")), ("replay", Js.At(replay, "output")), ("callback_count", 1));
        }
    }

    private static void Phase5WorkflowCallbackStepLifecycle(Ctx c)
    {
        var handle = HandleOf5(Inv5("persistence.create", Js.Obj(("mode", "Memory"))));
        var input = Js.Obj(("value", 1));
        var request = Js.Obj(
            ("handle", handle),
            ("workflow_id", "conformance-callback-lifecycle"),
            ("step_name", "callback_lifecycle"),
            ("step_key", "callback-lifecycle-key"),
            ("input", input),
            ("requires_approval", true),
            ("retries", 1),
            ("backoff_seconds", 0.0));
        var state = new WorkflowCallbackStepProbeState();
        JsonNode? Call(JsonNode? req)
        {
            var workflow = DurableWorkflow.Borrow(Host.SharedClient(), HandleText(req), new DurableWorkflowOptions());
            WorkflowCallbackStepRunRequest typedRequest;
            try
            {
                typedRequest = Host.Typed<WorkflowCallbackStepRunRequest>(Js.Clone(req));
            }
            catch (IshException error)
            {
                throw InvokeError.From(error);
            }
            try
            {
                return Host.ToJson(workflow.RunHostStep(typedRequest, WorkflowCallbackStepProbe(state)));
            }
            catch (IshException error)
            {
                throw new InvokeError(error.Message);
            }
        }
        var pending = Call(request);
        if (Js.Str(Js.At(pending, "status")) != "pending_approval")
        {
            throw new InvokeError("callback step did not pause for approval");
        }
        var snapshotId = Js.Str(Js.At(pending, "snapshot_id")) ?? "";
        Inv5("workflow.approve", Js.Obj(("handle", handle), ("snapshot_id", snapshotId)));
        request["requires_approval"] = true;
        var resumed = Call(request);
        var replay = Call(request);
        object calls;
        lock (state.Gate) calls = state.Calls;
        c.WorkflowResults = Js.Obj(
            ("pending_status", Js.At(pending, "status")),
            ("callback_count_at_pause", 0),
            ("resumed_output", Js.At(resumed, "output")),
            ("replay_output", Js.At(replay, "output")),
            ("callback_count_after_replay", calls),
            ("final_status", Js.At(replay, "status")));
        Inv5("handle.close", Js.Obj(("handle", handle)));
    }

    private static void Phase5WorkflowApprovalResume(Ctx c)
    {
        var ph = HandleOf5(Inv5("persistence.create", new JsonObject()));
        var input = Js.Obj(("invoice", "INV-42"));
        var cbCount = 0;
        var prep1 = Inv5("workflow.callback_step.prepare", Js.Obj(
            ("handle", ph),
            ("workflow_id", "conformance-approval-workflow"),
            ("step_name", "approve_invoice"),
            ("step_key", "conformance-approval-step"),
            ("input", input),
            ("requires_approval", true)));
        if (Js.Str(Js.At(prep1, "status")) != "pending_approval")
        {
            throw new InvokeError("workflow step did not pause for approval");
        }
        var snapshotId = Js.Str(Js.At(prep1, "snapshot_id")) ?? "";
        var steps1 = ArrList5(Js.At(Inv5("persistence.workflow.steps", Js.Obj(("handle", ph), ("workflow_id", "conformance-approval-workflow"))), "steps"));
        var pending = steps1.FirstOrDefault(s => Js.Str(Js.At(s, "snapshot_id")) == snapshotId);
        var pausedCount = cbCount;
        Inv5("workflow.approve", Js.Obj(("handle", ph), ("snapshot_id", snapshotId)));

        JsonNode? RunHostStep(string stepKey)
        {
            var p = Inv5("workflow.callback_step.prepare", Js.Obj(
                ("handle", ph),
                ("workflow_id", "conformance-approval-workflow"),
                ("step_name", "approve_invoice"),
                ("step_key", stepKey),
                ("input", input),
                ("requires_approval", true)));
            if (Js.Str(Js.At(p, "status")) == "replay")
            {
                return Js.Clone(Js.At(p, "output"));
            }
            var started = Stopwatch.StartNew();
            cbCount += 1;
            var output = Js.Obj(("invoice", Js.At(input, "invoice")), ("decision", "approved"));
            var fin = Inv5("workflow.callback_step.finish", Js.Obj(
                ("handle", ph),
                ("workflow_id", "conformance-approval-workflow"),
                ("step_name", "approve_invoice"),
                ("step_key", stepKey),
                ("input", input),
                ("status", "completed"),
                ("output", output),
                ("duration_ms", started.Elapsed.TotalSeconds * 1000.0)));
            return Js.Clone(Js.At(fin, "output"));
        }

        var resumed = RunHostStep("conformance-approval-step");
        var replayed = RunHostStep("conformance-approval-step");
        var steps2 = ArrList5(Js.At(Inv5("persistence.workflow.steps", Js.Obj(("handle", ph), ("workflow_id", "conformance-approval-workflow"))), "steps"));
        var finalStep = steps2.LastOrDefault(s => Js.Str(Js.At(s, "step_name")) == "approve_invoice");

        c.WorkflowResults = Js.Obj(
            ("pending_status", Js.At(pending, "status")),
            ("callback_count_at_pause", pausedCount),
            ("resumed_output", resumed),
            ("replay_output", replayed),
            ("callback_count_after_replay", cbCount),
            ("final_status", Js.At(finalStep, "status")));
        Inv5("handle.close", Js.Obj(("handle", ph)));
    }

    private static void Phase5WorkflowImplicitPositions(Ctx c)
    {
        var store = Js.Clone(Js.At(Inv5("persistence.create", Js.Obj(("mode", "Memory"))), "handle"));
        var workflowId = "implicit-position-workflow";
        var stepName = "repeat_same";
        var input = Js.Obj(("args", Js.Arr(Js.Obj(("value", "same")))), ("kwargs", new JsonObject()));
        var calls = 0;
        for (var round = 0; round < 2; round++)
        {
            var handle = Js.Clone(Js.At(Inv5("workflow.positions.create", new JsonObject()), "handle"));
            foreach (var key in new string?[] { null, "explicit-key", null })
            {
                JsonNode? stepKey;
                if (key is not null)
                {
                    stepKey = JsonValue.Create(key);
                }
                else
                {
                    var position = Js.Clone(Js.At(Inv5("workflow.positions.next", Js.Obj(("handle", handle), ("step_name", stepName))), "position"));
                    stepKey = Js.Clone(Js.At(Inv5("workflow.step_key", Js.Obj(("step_name", stepName), ("position", position), ("input", input))), "step_key"));
                }
                var request = Js.Obj(
                    ("handle", store), ("workflow_id", workflowId), ("step_name", stepName),
                    ("step_key", stepKey), ("input", input));
                var prepared = Inv5("workflow.callback_step.prepare", Js.Clone(request));
                if (Js.Str(Js.At(prepared, "status")) != "replay")
                {
                    calls += 1;
                    request["status"] = "completed";
                    request["output"] = Js.Clone(Js.At(Js.At(input, "args"), 0));
                    Inv5("workflow.callback_step.finish", request);
                }
            }
            Inv5("handle.close", Js.Obj(("handle", handle)));
        }
        var snapshots = Inv5("persistence.workflow.steps", Js.Obj(("handle", store), ("workflow_id", workflowId)));
        var stepKeys = new SortedSet<string>(StringComparer.Ordinal);
        foreach (var step in Js.AsArray(Js.At(snapshots, "steps")) ?? new JsonArray())
        {
            if (Js.Str(Js.At(step, "step_key")) is { } k) stepKeys.Add(k);
        }
        c.WorkflowResults = Js.Obj(("step_keys", Js.ArrOf(stepKeys)), ("callback_count", calls));
        Inv5("handle.close", Js.Obj(("handle", store)));
    }

    private static void Phase5WorkflowApprovalReject(Ctx c)
    {
        var ph = HandleOf5(Inv5("persistence.create", new JsonObject()));
        var prep = Inv5("workflow.callback_step.prepare", Js.Obj(
            ("handle", ph),
            ("workflow_id", "conformance-reject-workflow"),
            ("step_name", "reject_publish"),
            ("step_key", "conformance-reject-step"),
            ("input", Js.Obj(("draft", "hello"))),
            ("requires_approval", true)));
        var sid = Js.Str(Js.At(prep, "snapshot_id")) ?? "";
        var steps1 = ArrList5(Js.At(Inv5("persistence.workflow.steps", Js.Obj(("handle", ph), ("workflow_id", "conformance-reject-workflow"))), "steps"));
        var pending = steps1.FirstOrDefault(s => Js.Str(Js.At(s, "snapshot_id")) == sid);
        Inv5("workflow.reject", Js.Obj(("handle", ph), ("snapshot_id", sid), ("feedback", "policy denied")));
        var steps2 = ArrList5(Js.At(Inv5("persistence.workflow.steps", Js.Obj(("handle", ph), ("workflow_id", "conformance-reject-workflow"))), "steps"));
        var finalStep = steps2.FirstOrDefault(s => Js.Str(Js.At(s, "snapshot_id")) == sid);
        c.WorkflowResults = Js.Obj(
            ("pending_status", Js.At(pending, "status")),
            ("final_status", Js.At(finalStep, "status")),
            ("feedback", Js.At(finalStep, "error")),
            ("callback_count", 0));
        Inv5("handle.close", Js.Obj(("handle", ph)));
    }

    private static void Phase5WorkflowSubagentPortableOps(Ctx c)
    {
        var can = Inv5("subagent.task.normalize", Js.Obj(("arguments", Js.Obj(("subagent_name", "reviewer"), ("prompt", "Review invoice_data"), ("context", "source note")))));
        var ali = Inv5("subagent.task.normalize", Js.Obj(("arguments", Js.Obj(("subagent_type", "reviewer"), ("description", "Review invoice_data"), ("context", "source note")))));
        var prep = Inv5("subagent.task.prepare", Js.Obj(
            ("prompt", "Review invoice_data"),
            ("source_data", Js.Arr(
                Js.Obj(("key", "invoice_data"), ("value", "Invoice total 42")),
                Js.Obj(("key", "private_notes"), ("value", "do not expose")))),
            ("pass_by_reference", true)));
        var allowed = Inv5("subagent.guard.check", Js.Obj(("target_agent", "reviewer"), ("depth", 0), ("chain", new JsonArray()), ("max_depth", 2)));
        var blocked = Inv5("subagent.guard.check", Js.Obj(("target_agent", "auditor"), ("depth", 2), ("chain", Js.Arr("reviewer", "verifier")), ("max_depth", 2)));
        var defRetry = Inv5("workflow.retry_policy", Js.Obj(("retries", 0), ("failed_attempt", 1)));
        var ovrRetry = Inv5("workflow.retry_policy", Js.Obj(("retries", 2), ("backoff_seconds", 1.25), ("backoff_factor", 3), ("failed_attempt", 1)));
        var k1 = Js.Clone(Js.At(Inv5("workflow.step_key", Js.Obj(("step_name", "charge"), ("position", 0), ("input", Js.Obj(("a", 1), ("b", 2))))), "step_key"));
        var k2 = Js.Clone(Js.At(Inv5("workflow.step_key", Js.Obj(("step_name", "charge"), ("position", 0), ("input", Js.Obj(("b", 2), ("a", 1))))), "step_key"));
        var decisions = Js.Obj(
            ("completed_same_input", Js.At(Inv5("workflow.step_decision", Js.Obj(("status", "completed"), ("stored_input", Js.Obj(("amount", 10))), ("stored_output", Js.Obj(("receipt", "r1"))), ("input", Js.Obj(("amount", 10))))), "decision")),
            ("running", Js.At(Inv5("workflow.step_decision", Js.Obj(("status", "running"), ("input", Js.Obj(("amount", 10))))), "decision")),
            ("approval_required", Js.At(Inv5("workflow.step_decision", Js.Obj(("input", Js.Obj(("amount", 10))), ("requires_approval", true))), "decision")),
            ("default", Js.At(Inv5("workflow.step_decision", Js.Obj(("input", Js.Obj(("amount", 10))))), "decision")));
        var taskAliasesMatch = new[] { "subagent_name", "prompt", "context" }
            .All(k => Js.Eq(Js.At(can, k), Js.At(ali, k)));
        c.WorkflowResults = Js.Obj(
            ("task_aliases_match", taskAliasesMatch),
            ("prepared_context_keys", Js.At(prep, "context_keys")),
            ("prepared_reference_marker", (Js.Str(Js.At(prep, "prompt")) ?? "").Contains("[Context Reference]", StringComparison.Ordinal)),
            ("unrelated_source_excluded", !(Js.AsObject(Js.At(prep, "source_data"))?.ContainsKey("private_notes") ?? false)),
            ("recursion_allowed", Js.At(allowed, "allowed")),
            ("depth_guard_reason", Js.At(blocked, "reason")),
            ("retry_default_max_attempts", Js.At(defRetry, "max_attempts")),
            ("retry_default_has_no_retry_delay", Js.At(defRetry, "delay_after_failure") is null),
            ("retry_override_max_attempts", Js.At(ovrRetry, "max_attempts")),
            ("retry_override_first_delay_seconds", Js.At(ovrRetry, "delay_after_failure")),
            ("replay_keys_canonical_json_equal", Js.Eq(k1, k2)),
            ("step_decisions", decisions));
    }

    private static void Phase5SubagentConfigValidation(Ctx c)
    {
        string ProbeErr(JsonNode? def)
        {
            var sub = Js.Obj(("name", "reviewer"));
            if (Js.AsObject(def) is { } m)
            {
                foreach (var (k, v) in m)
                {
                    sub[k] = Js.Clone(v);
                }
            }
            try
            {
                Inv5("agent.run", Js.Obj(
                    ("agent_name", "validation-probe"),
                    ("model", Js.Obj(("provider", "openai_chat"), ("name", "gpt-4.1"), ("base_url", c.MockUrl), ("api_key", "conformance-test-key"))),
                    ("system_prompt", "Validate subagent configuration."),
                    ("user_prompt", "Probe."),
                    ("subagents", Js.Arr(sub))));
                return "";
            }
            catch (InvokeError e)
            {
                return e.Message;
            }
        }
        c.WorkflowResults = Js.Obj(
            ("max_turns_zero_rejected", ProbeErr(Js.Obj(("max_turns", 0))).Contains("max_turns must be a positive integer", StringComparison.Ordinal)),
            ("max_depth_negative_rejected", ProbeErr(Js.Obj(("max_depth", -1))).Contains("max_depth must be a non-negative integer", StringComparison.Ordinal)),
            ("pass_by_reference_type_rejected", ProbeErr(Js.Obj(("pass_by_reference", "yes"))).Contains("pass_by_reference must be a boolean", StringComparison.Ordinal)),
            ("return_direct_type_rejected", ProbeErr(Js.Obj(("return_direct", 1))).Contains("return_direct must be a boolean", StringComparison.Ordinal)),
            ("unknown_tool_rejected", ProbeErr(Js.Obj(("tools", Js.Arr("missing")))).Contains("unknown tool 'missing'", StringComparison.Ordinal)),
            ("task_tool_rejected", ProbeErr(Js.Obj(("tools", Js.Arr("task")))).Contains("cannot use 'task' as a regular tool", StringComparison.Ordinal)));
    }
}
