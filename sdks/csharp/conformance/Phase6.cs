// Port of run_case lines 7162-7803 of sdks/conformance/rust/src/main.rs (slice S9): the evaluation artifact, persistence
// claim, persistence limits, HTTP server policy, skill bundle and host model result blocks.
using System.Text.Json.Nodes;

namespace Ish.Harness.Conformance;

public static partial class Runner
{
    public static void Phase6(Ctx c)
    {
        // let mut evaluation_results = Value::Null; if kind == "evaluation_artifact" { .. }
        c.EvaluationResults = null;
        if (c.Kind == "evaluation_artifact") Phase6Evaluation(c);

        // let mut persistence_results = Value::Null; if test_case.persistence_claim { .. }
        c.PersistenceResults = null;
        if (Js.Bool(Js.At(c.TestCase, "persistence_claim")) ?? false) Phase6PersistenceClaim(c);

        // let mut persistence_limit_results = Value::Null; if test_case.persistence_limits { .. }
        c.PersistenceLimitResults = null;
        if (Js.Bool(Js.At(c.TestCase, "persistence_limits")) ?? false) Phase6PersistenceLimits(c);

        // let mut http_server_policy_results = Value::Null; if kind == "http_server_policy" { .. }
        c.HttpServerPolicyResults = null;
        if (c.Kind == "http_server_policy") Phase6HttpServerPolicy(c);

        // let skill_bundle_results = ..
        if (c.Kind == "skill_bundle_tool_activation")
        {
            if (c.SkillCatalogHandle is string scH)
                c.SkillBundleResults = Js.Obj(("active_skills", Js.Clone(Js.At(Host.Invoke("skills.active", Js.Obj(("handle", scH))), "active_skills"))));
            else
                c.SkillBundleResults = null;
        }
        else
        {
            c.SkillBundleResults = null;
        }

        // let host_model_results = ..
        c.HostModelResults = c.IsHostModel ? Phase6HostModel(c) : null;
    }

    /// <summary>`invoke(..).is_err()`.</summary>
    private static bool Phase6IsErr(Func<JsonNode?> call)
    {
        try
        {
            call();
            return false;
        }
        catch (InvokeError)
        {
            return true;
        }
    }

    /// <summary>`invoke(..).err().map(|error| error.message)`.</summary>
    private static string? Phase6ErrMessage(Func<JsonNode?> call)
    {
        try
        {
            call();
            return null;
        }
        catch (InvokeError error)
        {
            return error.Message;
        }
    }

    private static JsonNode? Phase6ParseOrNull(string text)
    {
        try
        {
            return Js.Parse(text);
        }
        catch (System.Text.Json.JsonException)
        {
            return null;
        }
    }

    private static void Phase6Evaluation(Ctx c)
    {
        var cases = Js.Parse("""
            [
                {"id": "good", "input": "q1", "tags": ["quality", "answer"], "observed": {"content": "Answer 42", "history": [], "duration_ms": 2, "total_tokens": 5, "total_cost_usd": 0}, "expected": {"expected_output_contains": "42"}},
                {"id": "bad", "input": "q2", "tags": ["quality"], "observed": {"content": "No answer", "history": [], "duration_ms": 3, "total_tokens": 8, "total_cost_usd": 0}, "expected": {"expected_output_contains": "42"}}
            ]
            """);
        var artifact = Host.Invoke("eval.suite", Js.Obj(("cases", cases)));
        var byTag = Host.Invoke("eval.aggregate_by_tag", Js.Obj(("artifact", artifact)));
        var gate = Host.Invoke(
            "eval.quality_gate",
            Js.Obj(("artifact", artifact), ("policy", Js.Obj(("min_pass_rate_pct", 50), ("max_total_tokens", 20)))));
        var replayed = Js.Clone(Js.At(Host.Invoke("eval.replay_artifact", Js.Obj(("artifact", artifact))), "artifact"));
        var parsedJsonl = Host.Invoke(
            "eval.parse_jsonl",
            Js.Obj(("text", "# case\n{\"id\":\"jsonl\",\"input\":\"probe\"}\n")));
        var scoreboard = Host.Invoke(
            "eval.format_scoreboard",
            Js.Parse("""{"suite":{"passed":1,"total":1,"accuracy_pct":100.0,"avg_duration_ms":2.5,"total_tokens":5,"results":[{"case_id":"jsonl","passed":true,"turns":1,"duration_ms":2.5,"tokens":5,"tools_called":[],"failure_reasons":[]}]}}"""));
        var diff = Host.Invoke(
            "eval.diff",
            Js.Obj(
                ("before_artifact_json", Js.Dump(artifact)),
                ("after_artifact_json", Js.Dump(artifact))));
        var ph = Js.Str(Js.At(Host.Invoke("persistence.create", new JsonObject()), "handle")) ?? "";
        var tamperedArtifact = Js.Clone(artifact)!;
        tamperedArtifact["source_cases"]![0]!["observed"]!["content"] = JsonValue.Create("tampered after capture");
        var tamperedDiffRejected = Phase6IsErr(() => Host.Invoke(
            "eval.diff",
            Js.Obj(
                ("before_artifact_json", Js.Dump(artifact)),
                ("after_artifact_json", Js.Dump(tamperedArtifact)))));
        var tamperedRunSaveRejected = Phase6IsErr(() => Host.Invoke(
            "eval.run.save",
            Js.Obj(
                ("handle", ph),
                ("run_id", "conformance-eval-tampered-run"),
                ("artifact_json", Js.Dump(tamperedArtifact)))));
        Host.Invoke(
            "eval.run.save",
            Js.Obj(
                ("handle", ph),
                ("run_id", "conformance-eval-run"),
                ("artifact_json", Js.Dump(artifact))));
        var savedRaw = Host.Invoke(
            "eval.run.get",
            Js.Obj(("handle", ph), ("run_id", "conformance-eval-run")));
        JsonNode? savedArtifact;
        if (Js.Str(Js.At(Js.At(savedRaw, "run"), "artifact_json")) is string s1)
            savedArtifact = Phase6ParseOrNull(s1);
        else if (Js.Str(Js.At(savedRaw, "artifact_json")) is string s2)
            savedArtifact = Phase6ParseOrNull(s2);
        else
            savedArtifact = Js.Clone(Js.At(savedRaw, "run"));
        var savedRuns = Js.AsArray(Js.At(Host.Invoke("eval.run.list", Js.Obj(("handle", ph))), "runs"))?.ToList() ?? new List<JsonNode?>();
        var suiteFinalization = Host.Invoke(
            "eval.suite",
            Js.Parse("""
                {
                    "cases": [
                        {"id":"first","input":"one","expected_output_contains":"1"},
                        {"id":"second","input":"two","expected_output_contains":"2"}
                    ],
                    "captures": [
                        {"id":"second","observed":{"content":"2","history":[],"duration_ms":2}},
                        {"id":"first","observed":{"content":"1","history":[],"duration_ms":1}}
                    ],
                    "capture_artifact":true,"capture_inputs":false
                }
                """));
        var tagNames = new List<string>();
        foreach (var g in Js.AsArray(Js.At(byTag, "groups")) ?? new JsonArray())
        {
            if (Js.Str(Js.At(g, "tag")) is string tag) tagNames.Add(tag);
        }
        tagNames.Sort(StringComparer.Ordinal);

        c.EvaluationResults = Js.Obj(
            ("artifact_version", Js.Clone(Js.At(artifact, "artifact_version"))),
            ("total", Js.Clone(Js.Get(artifact, "aggregate", "total"))),
            ("passed", Js.Clone(Js.Get(artifact, "aggregate", "passed"))),
            ("failed", Js.Clone(Js.Get(artifact, "aggregate", "failed"))),
            ("accuracy_pct", Js.Clone(Js.Get(artifact, "aggregate", "accuracy_pct"))),
            ("total_tokens", Js.Clone(Js.Get(artifact, "aggregate", "total_tokens"))),
            ("tag_count", Js.Clone(Js.At(byTag, "tag_count"))),
            ("tag_names", tagNames),
            ("quality_gate_passed", Js.Clone(Js.At(gate, "passed"))),
            ("quality_gate_failed_case_ids", Js.Clone(Js.At(gate, "failed_case_ids"))),
            ("replay_matches", Js.Eq(Js.At(replayed, "input_sha256"), Js.At(artifact, "input_sha256")) && Js.Eq(Js.At(replayed, "report_sha256"), Js.At(artifact, "report_sha256"))),
            ("jsonl_case_count", Js.AsArray(Js.At(parsedJsonl, "cases"))?.Count ?? 0),
            ("scoreboard", Js.Clone(Js.At(scoreboard, "scoreboard"))),
            ("diff_unchanged", Js.Clone(Js.At(diff, "unchanged"))),
            ("diff_changed_count", Js.AsArray(Js.At(diff, "changed"))?.Count ?? 0),
            ("tampered_diff_rejected", tamperedDiffRejected),
            ("tampered_run_save_rejected", tamperedRunSaveRejected),
            ("saved_run_matches", Js.Eq(Js.At(savedArtifact, "report_sha256"), Js.At(artifact, "report_sha256")) && Js.Eq(Js.At(savedArtifact, "input_sha256"), Js.At(artifact, "input_sha256"))),
            ("saved_run_count", savedRuns.Count),
            ("suite_finalization_order_matches",
                Js.Str(Js.At(Js.At(Js.At(suiteFinalization, "results"), 0), "case_id")) == "first"
                && Js.Str(Js.At(Js.At(Js.At(suiteFinalization, "results"), 1), "case_id")) == "second"
                && Js.Str(Js.At(Js.At(Js.Get(suiteFinalization, "artifact", "source_cases"), 0), "id")) == "first"
                && Js.Str(Js.At(Js.At(Js.Get(suiteFinalization, "artifact", "source_cases"), 1), "id")) == "second"));
        Host.Invoke("handle.close", Js.Obj(("handle", ph)));
    }

    private static void Phase6PersistenceClaim(Ctx c)
    {
        var ph = Js.Str(Js.At(Host.Invoke("persistence.create", new JsonObject()), "handle")) ?? "";
        var intent = Js.Parse("""
            {
                "intent_id": "conformance-irreversible-claim",
                "step_id": "step-51",
                "idempotency_key": "conformance-key-51",
                "tool_name": "charge_card",
                "arguments_json": "{\"amount\":51}",
                "capability_tier": "Neither",
                "status": "PendingIntent",
                "created_at": 1,
                "updated_at": 1
            }
            """)!;
        var firstClaim = Host.Invoke(
            "persistence.intent.claim_irreversible",
            Js.Obj(("handle", ph), ("intent", Js.Clone(intent))));
        const string compRes = "{\"receipt\":\"RCPT-51\"}";
        Host.Invoke(
            "persistence.intent.update",
            Js.Obj(("handle", ph), ("intent_id", "conformance-irreversible-claim"), ("status", "Completed"), ("result_json", compRes)));
        var replayIntent = intent.DeepClone();
        replayIntent["status"] = JsonValue.Create("Completed");
        replayIntent["updated_at"] = JsonValue.Create(2);
        replayIntent["result_json"] = JsonValue.Create(compRes);
        var completedReplay = Host.Invoke(
            "persistence.intent.claim_irreversible",
            Js.Obj(("handle", ph), ("intent", replayIntent)));
        Host.Invoke(
            "persistence.trace.start",
            Js.Obj(("handle", ph), ("trace_id", "default-trace"), ("agent_name", "agent"), ("input_prompt", "")));
        Host.Invoke(
            "persistence.trace.finish",
            Js.Obj(("handle", ph), ("trace_id", "default-trace"), ("status", "completed")));
        var traceDefs = Js.Clone(Js.At(Js.At(Host.Invoke(
            "persistence.trace.list",
            Js.Obj(("handle", ph), ("limit", 100))), "traces"), 0));
        Host.Invoke(
            "persistence.span.log",
            Js.Obj(("handle", ph), ("span_id", "child-span"), ("trace_id", "default-trace"), ("name", "child"), ("entity_type", "tool"), ("parent_span_id", "parent-span"), ("output", Js.Obj(("ok", true))), ("duration_ms", 1)));
        var spanParentId = Js.Clone(Js.At(Js.At(Js.At(Host.Invoke(
            "persistence.span.list",
            Js.Obj(("handle", ph), ("trace_id", "default-trace"))), "spans"), 0), "parent_span_id"));
        Host.Invoke(
            "persistence.snapshot.save",
            Js.Obj(("handle", ph), ("snapshot_id", "shared-snapshot"), ("payload", Js.Obj(("value", Js.Arr(1, true)), ("nested", Js.Obj(("format", "json")))))));
        var restoredSnap = Host.Invoke(
            "persistence.snapshot.get",
            Js.Obj(("handle", ph), ("snapshot_id", "shared-snapshot")));
        var snapRt = Js.I64(Js.At(Js.Get(restoredSnap, "payload", "value"), 0)) == 1
            && Js.Bool(Js.At(Js.Get(restoredSnap, "payload", "value"), 1)) == true
            && Js.Str(Js.Get(restoredSnap, "payload", "nested", "format")) == "json";
        Host.Invoke(
            "persistence.session.save_message",
            Js.Obj(("handle", ph), ("session_id", "shared-session"), ("role", "assistant"), ("content", "session-value"), ("name", "session-agent")));
        var sessMsgs = Js.AsArray(Js.At(Host.Invoke(
            "persistence.session.get_messages",
            Js.Obj(("handle", ph), ("session_id", "shared-session"))), "messages"))?.ToList() ?? new List<JsonNode?>();
        var sessRt = sessMsgs.Count == 1
            && Js.Str(Js.At(sessMsgs[0], "role")) == "assistant"
            && Js.Str(Js.At(sessMsgs[0], "content")) == "session-value"
            && Js.Str(Js.At(sessMsgs[0], "name")) == "session-agent";
        Host.Invoke(
            "persistence.step.save",
            Js.Obj(("handle", ph), ("snapshot_id", "shared-step"), ("workflow_id", "shared-workflow"), ("step_name", "persist"), ("step_key", "key"), ("input", Js.Obj(("source", "test"))), ("output", Js.Obj(("ok", true))), ("duration_ms", 7)));
        var restoredStep = Js.Clone(Js.At(Host.Invoke(
            "persistence.step.get",
            Js.Obj(("handle", ph), ("snapshot_id", "shared-step"))), "step"));
        var wfStepRt = restoredStep is not null
            && Js.Str(Js.At(restoredStep, "workflow_id")) == "shared-workflow"
            && Js.Str(Js.At(restoredStep, "step_name")) == "persist"
            && Js.Str(Js.At(restoredStep, "step_key")) == "key"
            && Js.Str(Js.Get(restoredStep, "input", "source")) == "test"
            && Js.Bool(Js.Get(restoredStep, "output", "ok")) == true
            && Js.Str(Js.At(restoredStep, "status")) == "completed";
        Host.Invoke(
            "persistence.snapshot.save",
            Js.Obj(("handle", ph), ("snapshot_id", "claimed-snapshot"), ("payload", Js.Obj(("snapshot_id", "claimed-snapshot"), ("value", 1)))));
        var claimRev = Js.U64(Js.At(Host.Invoke(
            "persistence.snapshot.get",
            Js.Obj(("handle", ph), ("snapshot_id", "claimed-snapshot"))), "revision")) ?? 0UL;
        var owned = Js.Bool(Js.At(Host.Invoke(
            "persistence.snapshot.claim_resume",
            Js.Obj(("handle", ph), ("snapshot_id", "claimed-snapshot"), ("expected_revision", claimRev), ("claim_token", "conformance-claim"))), "claimed")) ?? false;
        if (!owned)
        {
            throw new InvokeError("could not claim snapshot for conformance write");
        }
        var snapClaimOk = Host.Invoke(
            "persistence.snapshot.save_claimed",
            Js.Obj(("handle", ph), ("snapshot_id", "claimed-snapshot"), ("expected_revision", claimRev), ("claim_token", "conformance-claim"), ("payload", Js.Obj(("snapshot_id", "claimed-snapshot"), ("value", 2))), ("updated_at", 1700000001)));
        var snapClaimConf = Host.Invoke(
            "persistence.snapshot.save_claimed",
            Js.Obj(("handle", ph), ("snapshot_id", "claimed-snapshot"), ("expected_revision", claimRev), ("claim_token", "conformance-claim"), ("payload", Js.Obj(("snapshot_id", "claimed-snapshot"), ("value", 3))), ("updated_at", 1700000002)));
        for (var idx = 0; idx < 25; idx++)
        {
            Host.Invoke(
                "persistence.step.save",
                Js.Obj(("handle", ph), ("workflow_id", $"default-workflow-{idx}"), ("step_name", "step"), ("input", new JsonObject()), ("output", new JsonObject())));
        }
        var wfDefs = Js.AsArray(Js.At(Host.Invoke(
            "persistence.workflow.list",
            Js.Obj(("handle", ph), ("limit", 100))), "workflows"))?.ToList() ?? new List<JsonNode?>();
        // `wf_defs[0]` panics on an empty Vec in Rust; List indexing throws likewise.
        var shapeKeys = Js.AsObject(wfDefs[0])?.Select(m => m.Key).ToList() ?? new List<string>();
        shapeKeys.Sort(StringComparer.Ordinal);
        Host.Invoke("handle.close", Js.Obj(("handle", ph)));
        var closedRej = Phase6IsErr(() => Host.Invoke(
            "persistence.trace.list",
            Js.Obj(("handle", ph), ("limit", 100))));

        c.PersistenceResults = Js.Obj(
            ("first_claim", firstClaim),
            ("completed_replay", completedReplay),
            ("trace_defaults", Js.Obj(("agent_name", Js.Clone(Js.At(traceDefs, "agent_name"))), ("input_prompt", Js.Clone(Js.At(traceDefs, "input_prompt"))), ("status", Js.Clone(Js.At(traceDefs, "status"))))),
            ("workflow_default_count", wfDefs.Count),
            ("span_parent_id", spanParentId),
            ("snapshot_round_trip", snapRt),
            ("session_round_trip", sessRt),
            ("workflow_step_round_trip", wfStepRt),
            ("snapshot_claim_success", snapClaimOk),
            ("snapshot_claim_conflict", snapClaimConf),
            ("workflow_default_shape_keys", shapeKeys),
            ("closed_rejects_operations", closedRej));
    }

    private static void Phase6PersistenceLimits(Ctx c)
    {
        var defH = Js.Str(Js.At(Host.Invoke("persistence.create", Js.Obj(("mode", "Memory"))), "handle")) ?? "";
        var zH = Js.Str(Js.At(Host.Invoke(
            "persistence.create",
            Js.Obj(("mode", "Memory"), ("capacity", 0))), "handle")) ?? "";
        Host.Invoke(
            "persistence.trace.start",
            Js.Obj(("handle", defH), ("trace_id", "limit-trace"), ("agent_name", "agent"), ("input_prompt", "")));
        Host.Invoke(
            "persistence.trace.finish",
            Js.Obj(("handle", defH), ("trace_id", "limit-trace"), ("status", "completed")));
        Host.Invoke(
            "persistence.step.save",
            Js.Obj(("handle", defH), ("workflow_id", "limit-workflow"), ("step_name", "step"), ("snapshot_id", "limit-snapshot"), ("input", new JsonObject()), ("output", new JsonObject())));
        var invErrs = new JsonObject();
        JsonNode? CapErr(string op, JsonNode? pl)
        {
            try
            {
                Host.Invoke(op, pl);
                return null;
            }
            catch (InvokeError e)
            {
                return JsonValue.Create(e.Message);
            }
        }
        foreach (var (label, val) in new (string, object)[] { ("negative", -1), ("fractional", 1.5) })
        {
            invErrs[$"capacity_{label}"] = CapErr(
                "persistence.create",
                Js.Obj(("mode", "Memory"), ("capacity", val)));
            invErrs[$"trace_limit_{label}"] = CapErr(
                "persistence.trace.list",
                Js.Obj(("handle", defH), ("limit", val)));
            invErrs[$"workflow_limit_{label}"] = CapErr(
                "persistence.workflow.list",
                Js.Obj(("handle", defH), ("limit", val)));
        }
        var defCap = Js.Clone(Js.At(Host.Invoke("persistence.ring_buffer_stats", Js.Obj(("handle", defH))), "capacity"));
        var zCap = Js.Clone(Js.At(Host.Invoke("persistence.ring_buffer_stats", Js.Obj(("handle", zH))), "capacity"));
        var defTl = Js.AsArray(Js.At(Host.Invoke(
            "persistence.trace.list",
            Js.Obj(("handle", defH), ("limit", 100))), "traces"))?.Count ?? 0;
        var zTl = Js.AsArray(Js.At(Host.Invoke(
            "persistence.trace.list",
            Js.Obj(("handle", defH), ("limit", 0))), "traces"))?.Count ?? 0;
        var defWl = Js.AsArray(Js.At(Host.Invoke(
            "persistence.workflow.list",
            Js.Obj(("handle", defH), ("limit", 100))), "workflows"))?.Count ?? 0;
        var zWl = Js.AsArray(Js.At(Host.Invoke(
            "persistence.workflow.list",
            Js.Obj(("handle", defH), ("limit", 0))), "workflows"))?.Count ?? 0;
        Host.Invoke("handle.close", Js.Obj(("handle", defH)));
        Host.Invoke("handle.close", Js.Obj(("handle", zH)));
        var telemetryHandle = Js.Str(Js.At(Host.Invoke("persistence.create", Js.Obj(("mode", "Memory"))), "handle")) ?? "";
        JsonNode? TelemetryOp(JsonNode? extra)
        {
            var request = Js.Obj(("handle", telemetryHandle));
            foreach (var (key, value) in (Js.AsObject(extra)?.ToList() ?? new List<KeyValuePair<string, JsonNode?>>()))
            {
                request[key] = Js.Clone(value);
            }
            return Host.Invoke("persistence.telemetry", request);
        }
        TelemetryOp(Js.Obj(("action", "configure"), ("diagnostic_capacity", 2)));
        for (var index = 1; index <= 3; index++)
        {
            TelemetryOp(Js.Obj(("action", "record_diagnostic"), ("operation", "write"),
                ("error_type", "IOError"), ("message", $"failure-{index}"),
                ("timestamp", (double)index)));
            TelemetryOp(Js.Obj(("action", "record_latency"), ("elapsed_ms", (double)(index * 10))));
        }
        var telemetryMessages = (Js.AsArray(Js.At(TelemetryOp(Js.Obj(("action", "diagnostics"))), "diagnostics"))?.ToList() ?? new List<JsonNode?>())
            .Select(row => Js.Str(Js.At(row, "message")) ?? "")
            .ToList();
        var telemetryLatency = TelemetryOp(Js.Obj(("action", "latency_percentiles")));
        TelemetryOp(Js.Obj(("action", "clear_diagnostics")));
        var clearedRows = Js.AsArray(Js.At(TelemetryOp(Js.Obj(("action", "diagnostics"))), "diagnostics"));
        var telemetryCleared = clearedRows is null || clearedRows.Count == 0;
        var telemetryRejected = Phase6IsErr(() => TelemetryOp(Js.Obj(("action", "configure"), ("diagnostic_capacity", 0))));
        Host.Invoke("handle.close", Js.Obj(("handle", telemetryHandle)));
        c.PersistenceLimitResults = Js.Obj(
            ("default_capacity", defCap),
            ("zero_capacity", zCap),
            ("default_trace_limit_count", defTl),
            ("zero_trace_limit_count", zTl),
            ("default_workflow_limit_count", defWl),
            ("zero_workflow_limit_count", zWl),
            ("invalid_errors", invErrs),
            ("telemetry", Js.Obj(("fifo_messages", telemetryMessages), ("latency", telemetryLatency), ("cleared", telemetryCleared), ("invalid_capacity_rejected", telemetryRejected))));
    }

    private static void Phase6HttpServerPolicy(Ctx c)
    {
        JsonNode NormRoute(string method, string target, string body)
        {
            var v = Host.Invoke(
                "server.route",
                Js.Obj(("method", method), ("target", target), ("body", body), ("accept", "")));
            return Js.Obj(
                ("action", Js.Clone(Js.At(v, "action"))),
                ("prompt", Js.Clone(Js.At(v, "prompt"))),
                ("ndjson", Js.Bool(Js.At(v, "ndjson")) ?? false),
                ("topic", Js.Clone(Js.At(v, "topic"))),
                ("snapshot_id", Js.Clone(Js.At(v, "snapshot_id"))),
                ("approved", Js.Bool(Js.At(v, "approved")) ?? false),
                ("feedback", Js.Clone(Js.At(v, "feedback"))),
                ("path", Js.Clone(Js.At(v, "path"))));
        }
        JsonNode NormVal(string auth, JsonNode? tok, ulong cl, ulong maxb, string te, bool hasCl)
        {
            var v = Host.Invoke(
                "server.validate_request",
                Js.Obj(("authorization", auth), ("auth_token", tok), ("content_length", cl), ("max_body_bytes", maxb), ("transfer_encoding", te), ("has_content_length", hasCl)));
            return Js.Obj(
                ("allowed", Js.Clone(Js.At(v, "allowed"))),
                ("status", Js.Clone(Js.At(v, "status"))),
                ("error", Js.Clone(Js.At(v, "error"))));
        }
        var outcomes = new List<JsonNode?>
        {
            Js.Parse("""{"outcome":"ok","data":{"ok":true}}"""),
            Js.Parse("""{"outcome":"approval_required","snapshot_id":"s1","reason":"review","action":{"tool":"write"}}"""),
            Js.Parse("""{"outcome":"unauthorized"}"""),
            Js.Parse("""{"outcome":"bad_request","error":"no"}"""),
            Js.Parse("""{"outcome":"timeout"}"""),
            Js.Parse("""{"outcome":"request_too_large"}"""),
            Js.Parse("""{"outcome":"not_found","path":"/missing"}"""),
            Js.Parse("""{"outcome":"lookup_error","error":"snapshot missing"}"""),
            Js.Parse("""{"outcome":"not_configured","error":"Not configured"}"""),
            Js.Parse("""{"outcome":"server_error","error":"failed"}"""),
            Js.Parse("""{"outcome":"resume_error","error":"failed"}"""),
        };
        var responseStatuses = new List<JsonNode?>();
        foreach (var outcome in outcomes)
        {
            responseStatuses.Add(Js.Clone(Js.At(Host.Invoke("server.response_plan", Js.Clone(outcome)), "status")));
        }
        var responseOk = Host.Invoke("server.response_plan", Js.Clone(outcomes[0]));
        var responseApproval = Host.Invoke("server.response_plan", Js.Clone(outcomes[1]));
        var streamSseAgent = Host.Invoke(
            "server.stream_record",
            Js.Parse("""{"format":"sse","event_source":"agent","data":{"event_type":"delta","text":"λ"}}"""));
        var streamSseBus = Host.Invoke(
            "server.stream_record",
            Js.Parse("""{"format":"sse","event_source":"bus","data":{"topic":"inventory.updated"}}"""));
        var streamPlanSse = Host.Invoke("server.stream_plan", Js.Parse("""{"format":"sse"}"""));
        var streamPlanNdjson = Host.Invoke("server.stream_plan", Js.Parse("""{"format":"ndjson"}"""));
        var notFoundStatusPath = Host.Invoke(
            "server.response_plan",
            Js.Parse("""{"status":404,"data":{"path":"/missing"}}"""));
        var streamNdjson = Host.Invoke(
            "server.stream_record",
            Js.Parse("""{"format":"ndjson","data":{"text":"λ"}}"""));
        var streamKeepalive = Host.Invoke(
            "server.stream_record",
            Js.Parse("""{"format":"sse","data":null,"comment":"keepalive"}"""));
        var streamSseError = Host.Invoke(
            "server.stream_record",
            Js.Parse("""{"format":"sse","event_source":"error","data":{"error":"failed"}}"""));
        var streamNdjsonError = Host.Invoke(
            "server.stream_record",
            Js.Parse("""{"format":"ndjson","event_source":"error","data":{"error":"failed"}}"""));
        var statusInputs = new List<JsonNode?>
        {
            Js.Parse("""{"status":200,"data":{"ok":true}}"""),
            Js.Parse("""{"status":202,"data":{"snapshot_id":"s1","reason":"review","action":{"tool":"write"},"resume_url":"/resume/s1"}}"""),
            Js.Parse("""{"status":401,"data":{"error":"ignored"}}"""),
            Js.Parse("""{"status":400,"data":{"error":"bad"}}"""),
            Js.Parse("""{"status":408,"data":{}}"""),
            Js.Parse("""{"status":413,"data":{}}"""),
            Js.Parse("""{"status":404,"data":{"error":"snapshot missing"}}"""),
            Js.Parse("""{"status":500,"data":{"error":"failed"}}"""),
            Js.Parse("""{"status":501,"data":{"error":"Not configured"}}"""),
        };
        var statusPlans = new List<JsonNode?>();
        foreach (var input in statusInputs)
        {
            statusPlans.Add(Host.Invoke("server.response_plan", Js.Clone(input)));
        }
        var statusPathStatuses = statusPlans.Select(plan => Js.Clone(Js.At(plan, "status"))).ToList();
        var statusPathBodies = statusPlans.Select(plan => Js.Clone(Js.At(plan, "body"))).ToList();
        // json! evaluates its members in order (and `?` propagates from the first failing one); C# arguments evaluate left to right.
        c.HttpServerPolicyResults = Js.Obj(
            ("bind_default_allowed", !Phase6IsErr(() => Host.Invoke("server.validate_bind", Js.Obj(("host", "127.0.0.1"), ("has_auth_token", false))))),
            ("bind_remote_with_auth_allowed", !Phase6IsErr(() => Host.Invoke("server.validate_bind", Js.Obj(("host", "0.0.0.0"), ("has_auth_token", true))))),
            ("bind_remote_without_auth_rejected", Phase6IsErr(() => Host.Invoke("server.validate_bind", Js.Obj(("host", "0.0.0.0"), ("has_auth_token", false))))),
            ("timeout_normalization", Js.Obj(
                ("default", Js.Clone(Js.At(Host.Invoke("server.validate_bind", new JsonObject()), "request_timeout_seconds"))),
                ("negative", Js.Clone(Js.At(Host.Invoke("server.validate_bind", Js.Obj(("request_timeout_seconds", -5.0))), "request_timeout_seconds"))),
                ("below_minimum", Js.Clone(Js.At(Host.Invoke("server.validate_bind", Js.Obj(("request_timeout_seconds", 0.05))), "request_timeout_seconds"))),
                ("normal", Js.Clone(Js.At(Host.Invoke("server.validate_bind", Js.Obj(("request_timeout_seconds", 1.25))), "request_timeout_seconds"))))),
            ("request_default", NormVal("", null, 0, 1_048_576, "", false)),
            ("request_authenticated", NormVal("Bearer token", JsonValue.Create("token"), 10, 10, "", false)),
            ("request_rejected_auth", NormVal("Bearer wrong", JsonValue.Create("token"), 1, 10, "", false)),
            ("request_rejected_size", NormVal("", null, 11, 10, "", false)),
            ("request_rejected_framing", NormVal("", null, 0, 10, "gzip, chunked", false)),
            ("request_chunked", NormVal("", null, 0, 10, "chunked", false)),
            ("request_conflicting_framing", NormVal("", null, 0, 10, "chunked", true)),
            ("route_health", NormRoute("GET", "/health", "")),
            ("route_run", NormRoute("POST", "/run", "{\"prompt\":\"hello\"}")),
            ("route_stream", NormRoute("GET", "/stream?prompt=hello+world&format=ndjson", "")),
            ("route_events", NormRoute("GET", "/events?topic=agent%2Fdone", "")),
            ("route_lookup", NormRoute("GET", "/v1/approvals/snap-1", "")),
            ("route_resume", NormRoute("POST", "/resume/snap-2", "{\"approved\":false,\"feedback\":\"retry\"}")),
            ("route_not_found", NormRoute("GET", "/missing", "")),
            ("invalid_enum_error", Phase6ErrMessage(() => Host.Invoke("server.stream_plan", Js.Obj(("format", "bogus"))))),
            ("invalid_route_body_rejected", Phase6IsErr(() => Host.Invoke("server.route", Js.Obj(("method", "POST"), ("target", "/run"), ("body", "not-json"), ("accept", ""))))),
            ("response_outcome_statuses", responseStatuses),
            ("response_ok_body", Js.Clone(Js.At(responseOk, "body"))),
            ("response_plan_headers", Js.Obj(("status", Js.Clone(Js.At(responseOk, "status"))), ("reason_phrase", Js.Clone(Js.At(responseOk, "reason_phrase"))), ("content_type", Js.Clone(Js.At(responseOk, "content_type"))), ("connection", Js.Clone(Js.At(responseOk, "connection"))))),
            ("approval_response_body", Js.Clone(Js.At(responseApproval, "body"))),
            ("stream_sse_agent", Js.Clone(Js.At(streamSseAgent, "record"))),
            ("stream_sse_bus", Js.Clone(Js.At(streamSseBus, "record"))),
            ("stream_plan_sse", streamPlanSse),
            ("stream_plan_ndjson", streamPlanNdjson),
            ("not_found_status_path_body", Js.Clone(Js.At(notFoundStatusPath, "body"))),
            ("stream_ndjson", Js.Clone(Js.At(streamNdjson, "record"))),
            ("stream_keepalive", Js.Clone(Js.At(streamKeepalive, "record"))),
            ("stream_sse_error", Js.Clone(Js.At(streamSseError, "record"))),
            ("stream_ndjson_error", Js.Clone(Js.At(streamNdjsonError, "record"))),
            ("response_status_path_statuses", statusPathStatuses),
            ("response_status_path_bodies", statusPathBodies));
    }

    private static JsonNode Phase6HostModel(Ctx c)
    {
        lock (c.State.Gate)
        {
            var reqs = c.State.HostModelRequests;
            JsonNode? firstLastMsg = null;
            if (reqs.Count > 0 && Js.AsArray(Js.At(reqs[0], "messages")) is JsonArray firstMessages && firstMessages.Count > 0)
                firstLastMsg = firstMessages[firstMessages.Count - 1];
            var secondToolObs = new List<JsonNode?>();
            if (reqs.Count > 1 && Js.AsArray(Js.At(reqs[1], "messages")) is JsonArray secondMessages)
            {
                foreach (var m in secondMessages)
                {
                    if (Js.Str(Js.At(m, "role")) == "tool") secondToolObs.Add(Js.Clone(Js.At(m, "content")));
                }
            }
            var lastReq = reqs.Count > 0 ? reqs[reqs.Count - 1] : null;
            var tNames = new List<JsonNode?>();
            if (reqs.Count > 0 && Js.AsArray(Js.At(lastReq, "tools")) is JsonArray tools)
            {
                foreach (var t in tools)
                {
                    // t.pointer("/function/name").or_else(|| t.get("name")): a present member (even JSON null) wins.
                    var name = Js.At(t, "function") is JsonObject function && function.ContainsKey("name")
                        ? function["name"]
                        : Js.At(t, "name");
                    tNames.Add(Js.Clone(name));
                }
            }
            return Js.Obj(
                ("callback_calls", reqs.Count),
                ("first_message_role", Js.Clone(Js.At(firstLastMsg, "role"))),
                ("first_message_content", Js.Clone(Js.At(firstLastMsg, "content"))),
                ("second_request_tool_observations", secondToolObs),
                ("tool_names", tNames),
                ("output_schema", Js.Clone(Js.At(lastReq, "output_schema"))),
                ("options", Js.Obj(("temperature", Js.Clone(Js.Get(lastReq, "options", "temperature"))))));
        }
    }
}
