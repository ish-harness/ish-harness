// Port of run_case (sdks/conformance/rust/src/main.rs) lines 3207-3930: the agent run of the case (model option probes,
// provider defaults, checkpoints, OTel exporters, model decisions, streaming, implicit context, trace context) and the
// context result publication.
using System.Text.Json.Nodes;

namespace Ish.Harness.Conformance;

public static partial class Runner
{
    public static void Phase2(Ctx c)
    {
        if (c.Kind is "fractional_model_options" or "model_option_probes")
        {
            var defaultProbes = Js.Obj(("retry_attempts", Js.Arr(1.5)), ("max_output_tokens", Js.Arr(1.5)));
            var probes = Js.AsObject(Js.At(c.TestCase, "model_option_probes")) ?? defaultProbes;
            var errorsMap = new JsonObject();
            // serde_json's Map (no preserve_order) iterates its keys sorted.
            foreach (var (field, values) in probes.OrderBy(p => p.Key, StringComparer.Ordinal).ToList())
            {
                var errs = new List<JsonNode?>();
                foreach (var val in Js.AsArray(values)?.ToList() ?? new List<JsonNode?>())
                {
                    var m = Js.Obj(
                        ("provider", "openai_chat"),
                        ("model", "gpt-4.1"),
                        ("base_url", c.MockUrl),
                        ("api_key", "conformance-test-key"));
                    m[field] = Js.Clone(val);
                    var probeReq = Js.Obj(
                        ("agent_name", "model-option-probes"),
                        ("model", m),
                        ("system_prompt", "Follow the user instruction exactly."),
                        ("user_prompt", "Return the expected response."));
                    JsonNode? outcome;
                    try
                    {
                        Host.Invoke("agent.run", probeReq);
                        outcome = null;
                    }
                    catch (InvokeError err)
                    {
                        outcome = JsonValue.Create(err.Message);
                    }
                    errs.Add(outcome);
                }
                if (c.Kind == "fractional_model_options")
                {
                    errorsMap[field] = errs.Count > 0 ? errs[0] : null;
                }
                else
                {
                    errorsMap[field] = Js.ArrOf(errs);
                }
            }
            c.ModelConfigErrors = errorsMap;
        }
        else if (c.Kind is "provider_model_name_default" or "provider_inference")
        {
            JsonNode? mc;
            if (c.Kind == "provider_model_name_default")
            {
                mc = Js.Obj(
                    ("provider", "openai_chat"),
                    ("base_url", c.MockUrl),
                    ("api_key", "conformance-test-key"));
            }
            else
            {
                var m = (Js.AsObject(Js.At(c.TestCase, "model_config"))?.DeepClone() as JsonObject) ?? new JsonObject();
                m["base_url"] = c.MockUrl;
                mc = m;
            }
            try
            {
                var res = Host.Invoke(
                    "agent.run",
                    Js.Obj(
                        ("agent_name", "provider-default-probe"),
                        ("model", mc),
                        ("system_prompt", "Follow the user instruction exactly."),
                        ("user_prompt", "Return the expected response."),
                        ("max_turns", 1)));
                c.StreamedContent = Js.Str(Js.At(res, "content"));
                c.Result = res;
            }
            catch (InvokeError err)
            {
                c.Failed = true;
                c.ErrorMessage = err.Message;
            }
        }
        else if (Js.Bool(Js.At(c.TestCase, "agent_checkpoint_reconcile")) ?? false)
        {
            var cpH = c.CheckpointHandle!;
            var runId = Js.Str(Js.Get(c.TestCase, "agent_options", "checkpoint_run_id")) ?? "";
            try
            {
                var res = CallAgent(
                    c.AgentReq.DeepClone(),
                    false,
                    c.HasPolicy,
                    c.HasLifecycle,
                    c.IsHostModel,
                    c.State);
                c.Result = res;
                c.Failed = false;
                c.ErrorMessage = "provider failure was expected";
            }
            catch (InvokeError err)
            {
                c.Failed = true;
                c.ErrorMessage = err.Message;
            }
            var before = Js.Clone(Js.At(
                Host.Invoke("runner.checkpoint.get", Js.Obj(("handle", cpH), ("run_id", runId))),
                "checkpoint"));
            if (before is null)
            {
                throw new InvokeError("provider failure did not persist a runner checkpoint");
            }
            var seq = (Js.U64(Js.At(before, "sequence")) ?? 0) + 1;
            var rev = Js.U64(Js.At(before, "revision")) ?? 0;
            var cpState = Js.Obj(
                ("checkpoint_version", 1),
                ("sequence", seq),
                ("conformance", "verified"),
                ("details", Js.Obj(("mode", "explicit-reconciliation"))));
            var after = Js.Clone(Js.At(
                Host.Invoke(
                    "runner.checkpoint.reconcile",
                    Js.Obj(
                        ("handle", cpH),
                        ("run_id", runId),
                        ("expected_revision", rev),
                        ("sequence", seq),
                        ("state", cpState))),
                "checkpoint"));
            Host.Invoke("persistence.flush", Js.Obj(("handle", cpH)));
            JsonNode? parsedState;
            try
            {
                parsedState = Js.Parse(Js.Str(Js.At(after, "state_json")) ?? "null");
            }
            catch (System.Text.Json.JsonException)
            {
                parsedState = null;
            }
            c.CheckpointResults = Js.Obj(
                ("checkpoint_status_before", Js.At(before, "status")),
                ("checkpoint_status_after", Js.At(after, "status")),
                ("revision_incremented", Js.U64(Js.At(after, "revision")) == rev + 1),
                ("sequence_incremented", Js.U64(Js.At(after, "sequence")) == seq),
                ("reconciled_state_preserved", Js.Eq(CanonicalJson(parsedState), CanonicalJson(cpState))));
        }
        else if (c.Kind is "agent_checkpoint" or "agent_checkpoint_stream")
        {
            var cpH = c.CheckpointHandle!;
            var runId = Js.Str(Js.Get(c.TestCase, "agent_options", "checkpoint_run_id")) ?? "";
            var req1 = (JsonObject)c.AgentReq.DeepClone();
            var req2 = (JsonObject)c.AgentReq.DeepClone();
            req2["resume_checkpoint"] = true;
            string? firstContent;
            string? resumedContent;
            JsonNode? resVal;
            if (c.Kind == "agent_checkpoint_stream")
            {
                CallAgent(req1, true, c.HasPolicy, c.HasLifecycle, c.IsHostModel, c.State);
                string? fc;
                lock (c.State.Gate)
                {
                    fc = c.State.StreamedContent;
                    c.State.StreamedContent = null;
                }
                lock (c.State.Gate)
                {
                    c.State.StreamSummary.Clear();
                }
                lock (c.State.Gate)
                {
                    c.State.StreamMetrics = null;
                }
                var secondRes = CallAgent(req2, true, c.HasPolicy, c.HasLifecycle, c.IsHostModel, c.State);
                string? rc;
                lock (c.State.Gate)
                {
                    rc = c.State.StreamedContent;
                    c.State.StreamedContent = null;
                }
                JsonNode? sm;
                lock (c.State.Gate)
                {
                    sm = c.State.StreamMetrics;
                    c.State.StreamMetrics = null;
                }
                firstContent = fc;
                resumedContent = rc;
                resVal = sm ?? secondRes;
            }
            else
            {
                var r1 = CallAgent(req1, false, c.HasPolicy, c.HasLifecycle, c.IsHostModel, c.State);
                var r2 = CallAgent(req2, false, c.HasPolicy, c.HasLifecycle, c.IsHostModel, c.State);
                var fc = Js.Str(Js.At(r1, "content"));
                var rc = Js.Str(Js.At(r2, "content"));
                firstContent = fc;
                resumedContent = rc;
                resVal = r2;
            }
            c.Result = resVal;
            var cp = Js.Clone(Js.At(
                Host.Invoke("runner.checkpoint.get", Js.Obj(("handle", cpH), ("run_id", runId))),
                "checkpoint"));
            Host.Invoke("persistence.flush", Js.Obj(("handle", cpH)));
            var missingIsNull = Js.At(
                Host.Invoke("runner.checkpoint.get", Js.Obj(("handle", cpH), ("run_id", "missing-conformance-run"))),
                "checkpoint") is null;
            string missingRecErr;
            try
            {
                Host.Invoke(
                    "runner.checkpoint.reconcile",
                    Js.Obj(
                        ("handle", cpH),
                        ("run_id", "missing-conformance-run"),
                        ("expected_revision", 1),
                        ("sequence", 0),
                        ("state", Js.Obj(("checkpoint_version", 1)))));
                missingRecErr = "";
            }
            catch (InvokeError e)
            {
                missingRecErr = e.Message;
            }
            c.CheckpointResults = Js.Obj(
                ("first_content", firstContent),
                ("resumed_content", resumedContent),
                ("checkpoint_status", Js.At(cp, "status")),
                ("checkpoint_present", cp is not null),
                ("store_flush_succeeded", true),
                ("missing_get_is_null", missingIsNull),
                ("missing_reconcile_rejected", missingRecErr.Length != 0),
                ("missing_reconcile_error_contains", missingRecErr.Contains("does not exist", StringComparison.Ordinal) ? "does not exist" : ""));
        }
        else if (c.Kind == "otel_exporter_preset_resolution")
        {
            var reqs = Js.AsArray(Js.At(c.TestCase, "otel_requests"))?.Select(Js.Clone).ToList() ?? new List<JsonNode?>();
            var resolutions = new List<JsonNode?>();
            foreach (var r in reqs)
            {
                resolutions.Add(Host.Invoke("otel.resolve_exporter", r));
            }
            c.OtelResolution = Js.ArrOf(resolutions);

            var wrapperResolved = Host.Invoke(
                "otel.resolve_exporter",
                Js.Obj(
                    ("preset", "langtrace"),
                    ("api_key", "trace-token"),
                    ("headers", Js.Obj(("x-custom", "kept")))));
            var wrapperHeaders = new JsonObject();
            if (Js.AsObject(Js.At(wrapperResolved, "headers")) is { } hmap)
            {
                foreach (var (k, v) in hmap.OrderBy(p => p.Key, StringComparer.Ordinal).ToList())
                {
                    if (k.ToLowerInvariant() != "content-type")
                    {
                        wrapperHeaders[k] = Js.Clone(v);
                    }
                }
            }
            c.OtelWrapperResolution = Js.Obj(
                ("endpoint", Js.At(wrapperResolved, "endpoint")),
                ("headers", wrapperHeaders));

            var contexts = Js.AsArray(Js.At(c.TestCase, "otel_lifecycle_contexts"))?.Select(Js.Clone).ToList() ?? new List<JsonNode?>();
            var firstCtx = Js.Clone(Js.At(contexts[0], "context"));
            var standardSpans = new List<JsonNode?>();
            var genaiSpans = new List<JsonNode?>();
            foreach (var entry in contexts)
            {
                var ev = Js.Str(Js.At(entry, "event")) ?? "";
                if (ev is "after_model" or "after_tool" or "model_error" or "tool_error")
                {
                    standardSpans.Add(Host.Invoke(
                        "otel.lifecycle_span",
                        Js.Obj(
                            ("service_name", "conformance-otel"),
                            ("mode", "full"),
                            ("context", Js.At(entry, "context")),
                            ("genai", false),
                            ("now_ns", NowNs()))));
                    genaiSpans.Add(Host.Invoke(
                        "otel.lifecycle_span",
                        Js.Obj(
                            ("service_name", "conformance-otel"),
                            ("mode", "full"),
                            ("context", Js.At(entry, "context")),
                            ("genai", true),
                            ("now_ns", NowNs()))));
                }
            }
            c.OtelLifecycleSpans = Js.Obj(
                ("standard", Js.ArrOf(standardSpans)),
                ("genai", Js.ArrOf(genaiSpans)));

            var span = Host.Invoke(
                "otel.lifecycle_span",
                Js.Obj(
                    ("service_name", "conformance-otel-network"),
                    ("mode", "digest"),
                    ("context", firstCtx),
                    ("genai", false),
                    ("now_ns", NowNs())));
            var exportPayload = Host.Invoke(
                "otel.export_payload",
                Js.Obj(
                    ("service_name", "conformance-otel-network"),
                    ("spans", Js.Arr(span))));
            using var http = new System.Net.Http.HttpClient { Timeout = TimeSpan.FromSeconds(5) };
            try
            {
                using var post = new System.Net.Http.HttpRequestMessage(System.Net.Http.HttpMethod.Post, $"{c.MockUrl}/traces");
                post.Content = new System.Net.Http.StringContent(Js.Dump(exportPayload), System.Text.Encoding.UTF8, "application/json");
                post.Headers.TryAddWithoutValidation("x-conformance-export", "kept");
                using var postResponse = http.Send(post);
            }
            catch (Exception)
            {
            }
            System.Net.Http.HttpResponseMessage barrierResponse;
            try
            {
                barrierResponse = http.Send(new System.Net.Http.HttpRequestMessage(System.Net.Http.HttpMethod.Get, $"{c.MockUrl}/__wait_for_otel"));
            }
            catch (Exception e)
            {
                throw new InvokeError($"otel barrier failed: {e.Message}");
            }
            JsonNode? barrier;
            try
            {
                using (barrierResponse)
                {
                    using var reader = new StreamReader(barrierResponse.Content.ReadAsStream());
                    barrier = Js.Parse(reader.ReadToEnd());
                }
            }
            catch (Exception e)
            {
                throw new InvokeError($"otel barrier json failed: {e.Message}");
            }
            var cap = Js.At(Js.At(barrier, "requests"), 0);
            var payload = Js.At(cap, "body");
            var resourceSpans = Js.AsArray(Js.At(payload, "resourceSpans"))?.Select(Js.Clone).ToList() ?? new List<JsonNode?>();
            var firstRs = resourceSpans.Count > 0 ? Js.Clone(resourceSpans[0]) : null;
            var scopeSpans = Js.AsArray(Js.At(firstRs, "scopeSpans"))?.Select(Js.Clone).ToList() ?? new List<JsonNode?>();
            var spans = (scopeSpans.Count > 0 ? Js.AsArray(Js.At(scopeSpans[0], "spans")) : null)?.Select(Js.Clone).ToList() ?? new List<JsonNode?>();
            var resAttrs = Js.AsArray(Js.Get(firstRs, "resource", "attributes"))?.Select(Js.Clone).ToList() ?? new List<JsonNode?>();
            var svcAttr = resAttrs.FirstOrDefault(a => Js.Str(Js.At(a, "key")) == "service.name");
            var svcName = svcAttr is null ? null : Js.Str(Js.Get(svcAttr, "value", "stringValue"));
            var ctype = (Js.Str(Js.Get(cap, "headers", "content-type")) ?? "").Split(';')[0];
            c.OtelNetworkExport = Js.Obj(
                ("request_count", (long)(Js.AsArray(Js.At(barrier, "requests"))?.Count ?? 0)),
                ("content_type", ctype),
                ("custom_header", Js.Clone(Js.Get(cap, "headers", "x-conformance-export"))),
                ("service_name", svcName),
                ("span_count", (long)spans.Count),
                ("span_name", spans.Count > 0 ? Js.Str(Js.At(spans[0], "name")) : null));

            var metricsH = Js.Str(Js.At(Host.Invoke("metrics.create", new JsonObject()), "handle")) ?? "";
            foreach (var entry in contexts)
            {
                Host.Invoke(
                    "metrics.on_lifecycle",
                    Js.Obj(
                        ("handle", metricsH),
                        ("request", Js.Obj(
                            ("phase", Js.At(entry, "metrics_phase")),
                            ("context", Js.At(entry, "context"))))));
            }
            c.OtelMetricsSnapshot = Host.Invoke("metrics.snapshot", Js.Obj(("handle", metricsH)));
            Host.Invoke("handle.close", Js.Obj(("handle", metricsH)));

            var directH = Js.Str(Js.At(Host.Invoke("metrics.create", new JsonObject()), "handle")) ?? "";
            Host.Invoke(
                "metrics.record_call",
                Js.Obj(("handle", directH), ("entity_type", "model"), ("duration_ms", 125)));
            Host.Invoke(
                "metrics.record_call",
                Js.Obj(("handle", directH), ("entity_type", "tool"), ("duration_ms", 21)));
            Host.Invoke("metrics.record_error", Js.Obj(("handle", directH)));
            c.OtelDirectMetricsSnapshot = Host.Invoke("metrics.snapshot", Js.Obj(("handle", directH)));
            Host.Invoke("handle.close", Js.Obj(("handle", directH)));
            bool closedRejected;
            try
            {
                Host.Invoke("metrics.snapshot", Js.Obj(("handle", directH)));
                closedRejected = false;
            }
            catch (InvokeError)
            {
                closedRejected = true;
            }
            c.OtelDirectMetricsClosedRejected = closedRejected;
        }
        else if (c.Kind == "model_decisions_api")
        {
            var req = Js.Obj(
                ("provider", Js.At(c.TestCase, "provider")),
                ("model", Js.At(c.TestCase, "model")),
                ("base_url", c.MockUrl),
                ("api_key", "conformance-test-key"),
                ("input", Js.At(c.TestCase, "input")),
                ("questions", Js.At(c.TestCase, "questions")));
            if (Js.At(c.TestCase, "timeout") is { } t)
            {
                req["timeout"] = Js.Clone(t);
            }
            if (Js.At(c.TestCase, "retry_attempts") is { } ra)
            {
                req["retry_attempts"] = Js.Clone(ra);
            }
            try
            {
                var resp = Host.Invoke("model.decide", req);
                c.DecisionResults = Js.Obj(
                    ("model", Js.At(resp, "model")),
                    ("provider", Js.At(resp, "provider")),
                    ("answers", Js.At(resp, "answers")),
                    ("input_tokens", Js.At(resp, "input_tokens")),
                    ("output_tokens", Js.At(resp, "output_tokens")));
            }
            catch (InvokeError err)
            {
                c.Failed = true;
                c.ErrorMessage = err.Message;
            }
        }
        else if (c.Kind == "provider_streaming")
        {
            try
            {
                CallAgent(c.AgentReq.DeepClone(), true, c.HasPolicy, c.HasLifecycle, c.IsHostModel, c.State);
                lock (c.State.Gate)
                {
                    c.StreamSummary = c.State.StreamSummary.Select(Js.Clone).ToList();
                }
                lock (c.State.Gate)
                {
                    c.StreamedContent = c.State.StreamedContent;
                    c.State.StreamedContent = null;
                }
                lock (c.State.Gate)
                {
                    c.StreamMetrics = c.State.StreamMetrics;
                    c.State.StreamMetrics = null;
                }
            }
            catch (InvokeError err)
            {
                c.Failed = true;
                c.ErrorMessage = err.Message;
                List<JsonNode?> ss;
                lock (c.State.Gate)
                {
                    ss = c.State.StreamSummary.Select(Js.Clone).ToList();
                }
                c.StreamSummary = ss.Count == 0 ? null : ss;
            }
        }
        else if (c.Kind == "implicit_context")
        {
            var req1 = c.AgentReq.DeepClone();
            var req2Map = (JsonObject)c.AgentReq.DeepClone();
            req2Map["user_prompt"] = Js.Str(Js.At(c.TestCase, "second_prompt")) ?? "Read the shared value.";
            JsonNode? first;
            JsonNode? second;
            bool ok;
            try
            {
                first = CallAgent(req1, false, c.HasPolicy, c.HasLifecycle, c.IsHostModel, c.State);
                if (c.SharedContextHandle is { } ctxH)
                {
                    var cp = Js.Str(Js.At(Host.Invoke("context.prompt", Js.Obj(("handle", ctxH))), "prompt")) ?? "";
                    string? cb = cp.Length == 0 ? null : cp;
                    var sp2 = AssembleAgentPrompt(c.BaseInstructions, c.PromptSubagents, cb);
                    req2Map["system_prompt"] = sp2;
                }
                second = CallAgent(req2Map, false, c.HasPolicy, c.HasLifecycle, c.IsHostModel, c.State);
                ok = true;
            }
            catch (InvokeError err)
            {
                first = null;
                second = null;
                ok = false;
                c.Failed = true;
                c.ErrorMessage = err.Message;
            }
            if (ok)
            {
                c.ImplicitContextResults = Js.Obj(
                    ("first_content", Js.At(first, "content")),
                    ("second_content", Js.At(second, "content")),
                    ("first_tool_calls", Js.At(first, "tool_calls_count")),
                    ("second_tool_calls", Js.At(second, "tool_calls_count")));
                c.Result = second;
            }
        }
        else
        {
            var runReq = (JsonObject)c.AgentReq.DeepClone();
            if (c.Kind == "agent_trace_context")
            {
                runReq["trace_context"] = Js.Clone(Js.At(c.TestCase, "trace_context"));
            }
            JsonNode? res = null;
            var ok = false;
            try
            {
                res = CallAgent(runReq, false, c.HasPolicy, c.HasLifecycle, c.IsHostModel, c.State);
                ok = true;
            }
            catch (InvokeError err)
            {
                c.Failed = true;
                // The SDK keeps the host error that failed the run as the error's cause.
                c.RaisedCallbackId = err.CauseMessage is not null ? 1UL : null;
                c.RaisedError = true;
                c.RaisedCode = err.Code;
                c.ErrorMessage = err.Message;
            }
            if (ok)
            {
                if (c.Kind == "agent_trace_context")
                {
                    var th = c.AgentTraceHandle!;
                    var tp = Js.Str(Js.Get(c.TestCase, "trace_context", "traceparent")) ?? "";
                    var tpParts = tp.Split('-');
                    var traceId = tpParts.Length > 1 ? tpParts[1] : "";
                    var spans = Js.AsArray(Js.At(
                        Host.Invoke("persistence.span.list", Js.Obj(("handle", th), ("trace_id", traceId))),
                        "spans"))?.Select(Js.Clone).ToList() ?? new List<JsonNode?>();
                    var roots = spans.Where(s => Js.Str(Js.At(s, "entity_type")) == "agent_run").ToList();
                    var tr = Js.Obj(
                        ("trace_id", traceId),
                        ("root_parent_span_id", roots.Count > 0 ? Js.At(roots[0], "parent_span_id") : null),
                        ("root_span_count", (long)roots.Count),
                        ("model_span_count", (long)spans.Count(s => Js.Str(Js.At(s, "entity_type")) == "model")));
                    if (Js.Str(Js.Get(c.TestCase, "agent_options", "session_id")) is { } sid)
                    {
                        var msgs = Js.AsArray(Js.At(
                            Host.Invoke("persistence.session.get_messages", Js.Obj(("handle", th), ("session_id", sid))),
                            "messages"))?.Select(Js.Clone).ToList() ?? new List<JsonNode?>();
                        tr["session_message_roles"] = Js.ArrOf(msgs.Select(m => (object?)Js.Clone(Js.At(m, "role"))));
                        var userMsg = msgs.FirstOrDefault(m => Js.Str(Js.At(m, "role")) == "user");
                        tr["session_user_content"] = Js.Clone(Js.At(userMsg, "content"));
                        var assistantMsg = msgs.FirstOrDefault(m => Js.Str(Js.At(m, "role")) == "assistant");
                        tr["session_assistant_content"] = Js.Clone(Js.At(assistantMsg, "content"));
                    }
                    c.TraceContextResults = tr;
                    if (c.StorageConnectorTest)
                    {
                        Host.Invoke(
                            "persistence.snapshot.save",
                            Js.Obj(
                                ("handle", th), ("snapshot_id", "connector-cas"), ("payload", Js.Obj(("value", 1))), ("updated_at", 1)));
                        var approval = Host.Invoke(
                            "persistence.snapshot.claim_resume",
                            Js.Obj(
                                ("handle", th), ("snapshot_id", "connector-cas"), ("expected_revision", 1), ("claim_token", "connector-owner")));
                        var first = Host.Invoke(
                            "persistence.snapshot.save_claimed",
                            Js.Obj(
                                ("handle", th), ("snapshot_id", "connector-cas"), ("expected_revision", 1),
                                ("claim_token", "connector-owner"), ("payload", Js.Obj(("value", 2))), ("updated_at", 2)));
                        var stale = Host.Invoke(
                            "persistence.snapshot.save_claimed",
                            Js.Obj(
                                ("handle", th), ("snapshot_id", "connector-cas"), ("expected_revision", 1),
                                ("claim_token", "stale-owner"), ("payload", Js.Obj(("value", 3))), ("updated_at", 3)));
                        var duplicate = Host.Invoke(
                            "persistence.snapshot.claim_resume",
                            Js.Obj(
                                ("handle", th), ("snapshot_id", "connector-cas"), ("expected_revision", 2), ("claim_token", "approval-duplicate")));
                        var finished = Host.Invoke(
                            "persistence.snapshot.finish_resume",
                            Js.Obj(
                                ("handle", th), ("snapshot_id", "connector-cas"), ("claim_token", "connector-owner"), ("status", "completed")));
                        var traceRows = Host.Invoke(
                            "persistence.trace.list",
                            Js.Obj(("handle", th), ("limit", 100)));
                        var spanRows = Host.Invoke(
                            "persistence.span.list",
                            Js.Obj(("handle", th), ("trace_id", traceId)));
                        var sessionId = Js.Str(Js.Get(c.TestCase, "agent_options", "session_id")) ?? "";
                        var messages = Host.Invoke(
                            "persistence.session.get_messages",
                            Js.Obj(("handle", th), ("session_id", sessionId)));
                        c.StorageConnectorResults = Js.Obj(
                            ("trace_count", (long)(Js.AsArray(Js.At(traceRows, "traces"))?.Count ?? 0)),
                            ("span_count", (long)(Js.AsArray(Js.At(spanRows, "spans"))?.Count ?? 0)),
                            ("session_message_count", (long)(Js.AsArray(Js.At(messages, "messages"))?.Count ?? 0)),
                            ("snapshot_first_claim_saved", Js.At(first, "saved")),
                            ("snapshot_stale_claim_rejected", !(Js.Bool(Js.At(stale, "saved")) ?? true)),
                            ("approval_resume_claimed", Js.At(approval, "claimed")),
                            ("approval_resume_duplicate_rejected", !(Js.Bool(Js.At(duplicate, "claimed")) ?? true)),
                            ("approval_resume_finished", Js.At(finished, "finished")));
                        var checkpointPresent = false;
                        var checkpointDigestRejected = false;
                        if (c.AgentTraceConnector is { } connector)
                        {
                            var runId = Js.Str(Js.Get(c.TestCase, "agent_options", "checkpoint_run_id")) ?? "";
                            var checkpointRecord = connector.Get("runner_checkpoints", runId);
                            checkpointPresent = checkpointRecord is not null;
                            if (checkpointRecord is { } row)
                            {
                                ((JsonObject)row)["state_sha256"] = new string('0', 64);
                                connector.Put("runner_checkpoints", runId, row);
                                try
                                {
                                    Host.Invoke("runner.checkpoint.get", Js.Obj(("handle", th), ("run_id", runId)));
                                    checkpointDigestRejected = false;
                                }
                                catch (InvokeError)
                                {
                                    checkpointDigestRejected = true;
                                }
                            }
                            else
                            {
                                checkpointDigestRejected = false;
                            }
                        }
                        try
                        {
                            Host.Invoke("handle.close", Js.Obj(("handle", th)));
                        }
                        catch (InvokeError)
                        {
                        }
                        bool postCloseRejected;
                        try
                        {
                            Host.Invoke("persistence.trace.list", Js.Obj(("handle", th), ("limit", 10)));
                            postCloseRejected = false;
                        }
                        catch (InvokeError)
                        {
                            postCloseRejected = true;
                        }
                        if (c.StorageConnectorResults is { } results)
                        {
                            results["checkpoint_present"] = checkpointPresent;
                            results["checkpoint_digest_rejected"] = checkpointDigestRejected;
                            results["post_close_rejected"] = postCloseRejected;
                        }
                    }
                }
                c.Result = res;
            }
        }

        if (c.Kind == "context_result_publication" && !c.Failed)
        {
            if (c.SharedContextHandle is { } h)
            {
                var entry = Js.Clone(Js.At(
                    Host.Invoke("context.get", Js.Obj(("handle", h), ("key", "echo"))),
                    "entry"));
                c.ContextResultPublication = Js.Obj(
                    ("value", Js.At(entry, "value")),
                    ("author", Js.At(entry, "author")));
            }
        }
    }
}
