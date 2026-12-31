// Port of sdks/conformance/rust/src/main.rs lines 1120-1398: restored_surface_results.
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static partial class Runner
{
    public static JsonNode? RestoredSurfaceResults(string kind)
    {
        Func<JsonNode?, string> handleOf = value => Js.Str(Js.At(value, "handle")) ?? "";
        Func<Func<JsonNode?>, string?> codeOf = result =>
        {
            try
            {
                result();
                return null;
            }
            catch (InvokeError error)
            {
                return error.Code;
            }
        };
        switch (kind)
        {
            case "persistence_write_diagnostics":
            {
                var store = handleOf(Host.Invoke("persistence.create", Js.Obj()));
                var failed = codeOf(() => Host.Invoke(
                    "persistence.span.log",
                    Js.Obj(("handle", store), ("span_id", "s1"), ("trace_id", "t1"), ("name", "n"), ("output", Js.Obj(("a", 1))), ("output_text", "x"))));
                var telemetry = Js.Obj(("handle", store), ("action", "diagnostics"));
                var rows = Js.AsArray(Js.At(Host.Invoke("persistence.telemetry", Js.Clone(telemetry)), "diagnostics"))?.Select(Js.Clone).ToList()
                    ?? new List<JsonNode?>();
                Host.Invoke(
                    "persistence.trace.start",
                    Js.Obj(("handle", store), ("trace_id", "t1")));
                var after = Js.AsArray(Js.At(Host.Invoke("persistence.telemetry", telemetry), "diagnostics"))?.Count ?? 0;
                Host.Invoke("handle.close", Js.Obj(("handle", store)));
                return Js.Obj(
                    ("failed_write_code", failed),
                    ("diagnostic_operations", Js.ArrOf(rows.Select(r => (object?)Js.Clone(Js.At(r, "operation"))))),
                    ("diagnostic_error_types", Js.ArrOf(rows.Select(r => (object?)Js.Clone(Js.At(r, "error_type"))))),
                    ("diagnostic_messages", Js.ArrOf(rows.Select(r => (object?)Js.Clone(Js.At(r, "message"))))),
                    ("diagnostics_after_successful_write", after));
            }
            case "snapshot_payload_validation":
            {
                var store = handleOf(Host.Invoke("persistence.create", Js.Obj()));
                Func<JsonNode?, Func<JsonNode?>> save = payload => () =>
                    Host.Invoke(
                        "persistence.snapshot.save",
                        Js.Obj(("handle", store), ("snapshot_id", "bad"), ("payload", payload)));
                var stringCode = codeOf(save(JsonValue.Create("text")));
                var arrayCode = codeOf(save(Js.Arr(1)));
                Host.Invoke(
                    "persistence.snapshot.save",
                    Js.Obj(("handle", store), ("snapshot_id", "good"), ("payload", Js.Obj(("status", "running")))));
                var saved = Host.Invoke(
                    "persistence.snapshot.get",
                    Js.Obj(("handle", store), ("snapshot_id", "good")));
                Host.Invoke("handle.close", Js.Obj(("handle", store)));
                return Js.Obj(("string_payload_code", stringCode), ("array_payload_code", arrayCode), ("object_payload", Js.Clone(Js.At(saved, "payload"))));
            }
            case "persistence_db_path":
            {
                var directory = Path.Combine(Path.GetTempPath(), $"ish-db-path-{Guid.NewGuid()}");
                try
                {
                    Directory.CreateDirectory(directory);
                }
                catch (Exception e)
                {
                    throw new InvokeError(e.Message);
                }
                var path = Path.Combine(directory, "store.db");
                var onDisk = Host.Invoke("persistence.create", Js.Obj(("path", path)));
                var inMemory = Host.Invoke("persistence.create", Js.Obj());
                foreach (var opened in new[] { onDisk, inMemory })
                {
                    Host.Invoke("handle.close", Js.Obj(("handle", Js.Clone(Js.At(opened, "handle")))));
                }
                try
                {
                    Directory.Delete(directory, true);
                }
                catch (Exception)
                {
                }
                return Js.Obj(("file_db_path_matches", Js.Str(Js.At(onDisk, "db_path")) == path), ("memory_db_path", Js.Clone(Js.At(inMemory, "db_path"))));
            }
            case "tool_openai_tool":
            {
                Func<JsonNode?, JsonNode?> tool = request => Host.Invoke("tool.openai_tool", request);
                return Js.Obj(
                    ("tool", Js.Clone(Js.At(tool(Js.Obj(("name", "lookup"), ("description", "Find a record"), ("parameters_schema", Js.Obj(
                        ("type", "object"), ("properties", Js.Obj(("query", Js.Obj(("type", "string"), ("description", "What to find"))))), ("required", Js.Arr("query")))))), "tool"))),
                    ("name_only_tool", Js.Clone(Js.At(tool(Js.Obj(("name", "ping"))), "tool"))),
                    ("empty_name_code", codeOf(() => tool(Js.Obj(("name", ""))))));
            }
            case "mailbox_stats_fields":
            {
                var mailbox = handleOf(Host.Invoke(
                    "events.mailbox.create",
                    Js.Obj(("max_queue_messages", 2), ("overflow_policy", "drop_oldest"))));
                Func<JsonNode?> stats = () => Host.Invoke("events.mailbox.stats", Js.Obj(("handle", mailbox)));
                var empty = stats();
                for (var index = 0; index < 3; index++)
                {
                    Host.Invoke(
                        "events.mailbox.send",
                        Js.Obj(("handle", mailbox), ("topic", "t"), ("payload", Js.Obj(("n", index)))));
                }
                var full = stats();
                Host.Invoke("handle.close", Js.Obj(("handle", mailbox)));
                return Js.Obj(
                    ("empty_len", Js.Clone(Js.At(empty, "len"))), ("empty_is_empty", Js.Clone(Js.At(empty, "is_empty"))), ("empty_current_bytes", Js.Clone(Js.At(empty, "current_bytes"))),
                    ("len", Js.Clone(Js.At(full, "len"))), ("is_empty", Js.Clone(Js.At(full, "is_empty"))), ("current_bytes", Js.Clone(Js.At(full, "current_bytes"))),
                    ("quota", Js.Clone(Js.At(full, "quota"))), ("overflow_policy", Js.Clone(Js.At(full, "overflow_policy"))));
            }
            case "approval_resume_session_settle":
            {
                var store = handleOf(Host.Invoke("persistence.create", Js.Obj()));
                Host.Invoke(
                    "persistence.snapshot.save",
                    Js.Obj(("handle", store), ("snapshot_id", "snap_settle"), ("payload", Js.Obj(
                        ("snapshot_id", "snap_settle"), ("trace_id", "tr_settle"), ("status", "pending_approval"), ("step_index", 0),
                        ("history_json", "[]"), ("pending_actions_json", "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]")))));
                var session = handleOf(Host.Invoke(
                    "approval.resume.session.begin",
                    Js.Obj(("persistence_handle", store), ("snapshot_id", "snap_settle"), ("approved", true))));
                var inspected = Host.Invoke(
                    "approval.resume.session.inspect",
                    Js.Obj(("handle", session), ("verify_environment", false)));
                var history = Js.Clone(Js.At(Host.Invoke(
                    "approval.resume.history",
                    Js.Obj(("history", Js.Arr(Js.Obj(("role", "user"), ("content", Js.Arr(Js.Obj(("type", "text"), ("text", "go"))))))),
                        ("actions", Js.Arr(Js.Obj(("id", "call_1"), ("name", "write"), ("arguments", Js.Obj())))),
                        ("action_results", Js.Arr(Js.Obj(("id", "call_1"), ("content", "done")))))), "history"));
                var settled = Host.Invoke(
                    "approval.resume.session.settle",
                    Js.Obj(("handle", session), ("outcome", "completed"), ("history", Js.Clone(history))));
                InvokeError? secondError;
                try
                {
                    Host.Invoke(
                        "approval.resume.session.settle",
                        Js.Obj(("handle", session), ("outcome", "completed")));
                    secondError = null;
                }
                catch (InvokeError error)
                {
                    secondError = error;
                }
                var finished = Js.Clone(Js.At(Host.Invoke("approval.resume.session.state", Js.Obj(("handle", session))), "finished"));
                Host.Invoke("handle.close", Js.Obj(("handle", session)));
                var claim = Host.Invoke(
                    "persistence.snapshot.get_resume_claim",
                    Js.Obj(("handle", store), ("snapshot_id", "snap_settle")));
                Host.Invoke("handle.close", Js.Obj(("handle", store)));
                return Js.Obj(
                    ("inspect_blocked", Js.Clone(Js.At(inspected, "blocked"))), ("inspect_revision", Js.Clone(Js.At(inspected, "revision"))),
                    ("inspect_snapshot_status", Js.Clone(Js.Get(inspected, "snapshot", "status"))), ("history", history),
                    ("settled", Js.Clone(Js.At(settled, "settled"))), ("settle_status", Js.Clone(Js.At(settled, "status"))),
                    ("second_settle_refused", secondError is not null && secondError.Message.Contains("already finished")),
                    ("claim_status", Js.Clone(Js.Get(claim, "claim", "status"))), ("finished", finished));
            }
            case "skills_bind_tool":
            {
                var catalog = handleOf(Host.Invoke("skills.create", Js.Obj()));
                Host.Invoke(
                    "skills.register",
                    Js.Obj(("handle", catalog), ("name", "demo"), ("description", "Demo"), ("content", "Body")));
                var bound = Js.Clone(Js.At(Host.Invoke(
                    "skills.bind_tool",
                    Js.Obj(("handle", catalog), ("tool", Js.Obj(("name", "lookup"), ("description", "Find"))), ("skill_name", "demo"))), "tool"));
                var empty = codeOf(() => Host.Invoke(
                    "skills.bind_tool",
                    Js.Obj(("handle", catalog), ("tool", Js.Obj(("name", "lookup"))), ("skill_name", ""))));
                Host.Invoke("handle.close", Js.Obj(("handle", catalog)));
                return Js.Obj(
                    ("tool_name", Js.Clone(Js.At(bound, "name"))), ("tool_description", Js.Clone(Js.At(bound, "description"))), ("requires_skill", Js.Clone(Js.At(bound, "requires_skill"))),
                    ("catalog_handle_matches", Js.Str(Js.At(bound, "skill_catalog_handle")) == catalog), ("empty_skill_name_code", empty));
            }
            case "data_policy_engine":
            {
                var policy = handleOf(Host.Invoke(
                    "data_policy.create",
                    Js.Obj(("rules", Js.Arr(Js.Obj(("agent_pattern", "worker"), ("source_tool_pattern", "fetch"), ("target_tool_pattern", "summarize"), ("mode", "deny")))),
                        ("default_mode", "allow"), ("mask_secrets", true))));
                var masker = handleOf(Host.Invoke("security.masker.create", Js.Obj()));
                Func<Func<JsonNode?, JsonNode?>, EngineProbe> probe = answer => new EngineProbe(new List<JsonNode?>(), answer);
                using var policyFacade = DataPolicy.Adopt(policy);
                Func<string, JsonNode?, EngineProbe?, JsonNode?> invokeWithEngine = (op, payload, engine) =>
                    InvokeWithEngine(policyFacade, op, payload, engine);
                var check = Js.Obj(("handle", policy), ("agent_name", "worker"), ("source_tool", "fetch"), ("target_tool", "summarize"), ("payload", "hello"));
                var without = invokeWithEngine("data_policy.engine.check", Js.Clone(check), null);
                var allow = probe(_ => Js.Obj(("allowed", true)));
                var withEngine = invokeWithEngine("data_policy.engine.check", check, allow);
                var plain = invokeWithEngine(
                    "data_policy.engine.sanitize",
                    Js.Obj(("handle", policy), ("payload", "api_key=sk-abcdef1234567890abcdef")),
                    null);
                var rewrite = probe(args => Js.Obj(("allowed", true), ("sanitized_payload", $"engine:{Js.Str(Js.At(args, "payload")) ?? ""}")));
                var engined = invokeWithEngine(
                    "data_policy.engine.sanitize",
                    Js.Obj(("handle", policy), ("payload", "hello"), ("agent_name", "worker"), ("source_tool", "db")),
                    rewrite);
                var deny = probe(_ => Js.Obj(("allowed", false), ("reason", "blocked by engine")));
                InvokeError? denial;
                try
                {
                    invokeWithEngine(
                        "data_policy.engine.sanitize",
                        Js.Obj(("handle", policy), ("payload", "hello")),
                        deny);
                    denial = null;
                }
                catch (InvokeError error)
                {
                    denial = error;
                }
                var reference = Js.Clone(Js.At(Host.Invoke(
                    "security.masker.register",
                    Js.Obj(("handle", masker), ("secret", "hunter2-secret"))), "reference"));
                var unmasked = invokeWithEngine(
                    "data_policy.engine.unmask",
                    Js.Obj(("handle", policy), ("masker_handle", masker), ("value", Js.Obj(("a", Js.Clone(reference)), ("b", Js.Arr(Js.Clone(reference)))))),
                    null);
                var replace = probe(_ => Js.Obj(("allowed", true), ("sanitized_payload", "[engine]")));
                var unmaskedEngine = invokeWithEngine(
                    "data_policy.engine.unmask",
                    Js.Obj(("handle", policy), ("masker_handle", masker), ("value", Js.Obj(("a", Js.Clone(reference))))),
                    replace);
                var unmaskedOpaque = invokeWithEngine(
                    "data_policy.engine.unmask",
                    Js.Obj(("handle", policy), ("masker_handle", masker), ("value", Js.Obj(("token", "[SECRET:forged]"))),
                        ("fail_closed", true), ("opaque_paths", Js.Arr(Js.Arr("token")))),
                    null);
                foreach (var handle in new[] { masker, policy })
                {
                    Host.Invoke("handle.close", Js.Obj(("handle", handle)));
                }
                Func<EngineProbe, JsonNode?> first = p =>
                {
                    lock (p.Gate)
                    {
                        return p.Seen.Count > 0 ? Js.Clone(p.Seen[0]) : null;
                    }
                };
                List<JsonNode?> unmaskPayloads;
                lock (replace.Gate)
                {
                    unmaskPayloads = replace.Seen.Select(args => Js.Clone(Js.At(args, "payload"))).ToList();
                }
                return Js.Obj(
                    ("check_without_engine", Js.Clone(Js.At(without, "allowed"))), ("check_with_engine", Js.Clone(Js.At(withEngine, "allowed"))),
                    ("engine_check_request", first(allow)),
                    ("sanitized_without_engine", Js.Clone(Js.At(plain, "sanitized"))), ("sanitized_with_engine", Js.Clone(Js.At(engined, "sanitized"))),
                    ("engine_sanitize_request", first(rewrite)),
                    ("engine_denial_code", denial?.Code),
                    ("engine_denial_message", denial?.Message),
                    ("unmasked_without_engine", Js.Clone(Js.At(unmasked, "value"))), ("unmasked_with_engine", Js.Clone(Js.At(unmaskedEngine, "value"))),
                    ("unmask_engine_payloads", Js.ArrOf(unmaskPayloads)),
                    ("unmasked_opaque", Js.Clone(Js.At(unmaskedOpaque, "value"))));
            }
            case "policy_rule_json":
            {
                var permissions = handleOf(Host.Invoke(
                    "permissions.create",
                    Js.Obj(("default_mode", "deny"), ("rules", Js.Arr(Js.Obj(("paths", Js.Arr("/vault/**")), ("operations", Js.Arr("read")), ("mode", "allow")))))));
                var policy = handleOf(Host.Invoke(
                    "data_policy.create",
                    Js.Obj(("rules", Js.Arr(
                            Js.Obj(("agent_pattern", "worker"), ("source_tool_pattern", "fetch"), ("target_tool_pattern", "summarize"), ("mode", "deny")),
                            Js.Obj(("agent_pattern", "*"), ("source_tool_pattern", "db"), ("mode", "allow")))),
                        ("default_mode", "allow"), ("mask_secrets", true), ("custom_patterns", Js.Arr(Js.Arr("SECRET-[0-9]+", "[secret]"))))));
                var described = Host.Invoke("permissions.describe", Js.Obj(("handle", permissions)));
                var policyDescribed = Host.Invoke("data_policy.describe", Js.Obj(("handle", policy)));
                var again = handleOf(Host.Invoke("permissions.create", Js.Clone(described)));
                var policyAgain = handleOf(Host.Invoke("data_policy.create", Js.Clone(policyDescribed)));
                var roundTrip = Js.Eq(Host.Invoke("permissions.describe", Js.Obj(("handle", again))), described);
                var policyRoundTrip = Js.Eq(Host.Invoke("data_policy.describe", Js.Obj(("handle", policyAgain))), policyDescribed);
                foreach (var handle in new[] { permissions, policy, again, policyAgain })
                {
                    Host.Invoke("handle.close", Js.Obj(("handle", handle)));
                }
                return Js.Obj(
                    ("permissions", described), ("permissions_round_trip", roundTrip),
                    ("data_policy", policyDescribed), ("data_policy_round_trip", policyRoundTrip));
            }
            default:
                throw new InvokeError($"not a restored-surface case kind: {kind}");
        }
    }
}
