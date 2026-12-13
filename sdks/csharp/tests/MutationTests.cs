using System.Collections.Concurrent;
using System.Diagnostics;
using System.Reflection;
using System.Runtime.ExceptionServices;
using System.Text;
using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>Mutation test over every generated facade method, plus typed client methods and a typed handle method.
///
/// sdks/c/abi/facades.json lists the facade methods. For each there is a probe that builds a fresh facade and calls the
/// method with valid input. With ISH_ABI_MUTATE=&lt;operation&gt; (set in a child process) Rust poisons that operation's
/// successful answer; the method's result must then differ from the unmutated result, unless the spec says the method
/// returns nothing (an acknowledgement). Probes are keyed "Class.method" with the spec's names, and the test fails if
/// the spec and the probe table disagree in either direction.</summary>
public static class MutationTests
{
    private sealed class Env(IshClient client, string root) : IDisposable
    {
        private readonly List<IDisposable> _owned = [];
        public IshClient Client => client;
        public string Root => root;

        public T Own<T>(T value) where T : IDisposable
        {
            _owned.Add(value);
            return value;
        }

        public void Dispose()
        {
            for (var i = _owned.Count - 1; i >= 0; i--) _owned[i].Dispose();
        }

        public string Dir(string name) => Directory.CreateDirectory(Path.Combine(root, name)).FullName;

        public PersistenceStore Persistence() => Own(new PersistenceStore(client, new PersistenceCreateRequest
        {
            Path = Path.Combine(Dir("db"), "p.sqlite"), Mode = PersistenceCreateRequestMode.DiskSync,
        }));

        public ContextStore Context()
        {
            var store = Own(new ContextStore(client));
            Call(store, "set", """{"key":"note","value":"# Guide\n\nQuartz ledger cipher.\nline three\n"}""");
            Call(store, "set", """{"key":"cfg","value":{"a":{"b":1}} }""");
            return store;
        }

        /// <summary>A context whose handle carries the storage directory (context.create storage_dir).</summary>
        public ContextStore BoundContext()
        {
            var store = Own(new ContextStore(client, new ContextCreateRequest { StorageDir = Dir("context-storage") }));
            Call(store, "write_file", """{"filename":"in.txt","content":"payload"}""");
            return store;
        }

        public MemoryStore Memory()
        {
            var store = Own(new MemoryStore(client));
            Call(store, "store", """{"key":"k","content":"reusable preference"}""");
            return store;
        }

        public Sandbox Sandbox()
        {
            var sandbox = Own(new Sandbox(client, new SandboxCreateRequest { RootDir = Dir("sandbox") }));
            Call(sandbox, "write_file", """{"path":"a.txt","content":"first\nsecond\n"}""");
            return sandbox;
        }

        public string SkillsDir()
        {
            var dir = Dir("skills");
            Directory.CreateDirectory(Path.Combine(dir, "demo", "references"));
            File.WriteAllText(Path.Combine(dir, "demo", "SKILL.md"), "---\nname: demo\ndescription: Demo skill\n---\nBody.\n");
            File.WriteAllText(Path.Combine(dir, "demo", "references", "ref.md"), "reference text");
            Directory.CreateDirectory(Path.Combine(dir, "other"));
            File.WriteAllText(Path.Combine(dir, "other", "SKILL.md"), "---\nname: other\ndescription: Other skill\n---\nOther body.\n");
            return dir;
        }

        public SkillCatalog Skills()
        {
            var catalog = Own(new SkillCatalog(client));
            catalog.AddSearchPath(new SkillsAddSearchPathRequest { Path = SkillsDir() });
            return catalog;
        }

        public string Artifact()
        {
            var suite = client.Invoke(Ops.EvalSuite, Check.Json($$"""{"cases":{{ArtifactCases}} }"""));
            return (suite.TryGetProperty("artifact", out var artifact) ? artifact : suite).GetRawText();
        }
    }

    private const string ArtifactCases = """[{"id":"good","input":"q1","tags":["quality"],"observed":{"content":"Answer 42","history":[],"duration_ms":2,"total_tokens":5,"total_cost_usd":0},"expected":{"expected_output_contains":"42"}}]""";

    private static string Intent(string tier = "StableIdempotency") =>
        $$"""{"intent_id":"i1","step_id":"s1","idempotency_key":"k1","tool_name":"charge","arguments_json":"{}","capability_tier":"{{tier}}","status":"PendingIntent","created_at":1,"updated_at":1}""";

    private static string Quote(string text) => JsonSerializer.Serialize(text);

    /// <summary>Calls the generated method for a facade-spec method name. The request is decoded from JSON into the
    /// method's generated request record, so a probe cannot send anything the typed API cannot express.</summary>
    private static object? Call(object target, string specMethod, string? requestJson = null)
    {
        var method = target.GetType().GetMethods().Single(m => m.Name == SmokeTests.Pascal(specMethod) && m.GetParameters().Length <= 1);
        var parameters = method.GetParameters();
        if (parameters.Length == 0 && requestJson is not null) throw new CheckFailed($"{specMethod} takes no request");
        object?[] arguments = parameters.Length == 0 ? [] : [JsonSerializer.Deserialize(requestJson ?? "{}", parameters[0].ParameterType, IshJson.Options)];
        try { return method.Invoke(target, arguments); }
        catch (TargetInvocationException error)
        {
            ExceptionDispatchInfo.Capture(error.InnerException!).Throw();
            throw;
        }
    }

    private delegate object? Probe(Env env);

    private static Dictionary<string, Probe> Probes()
    {
        var P = new Dictionary<string, Probe>();
        void On<T>(string cls, Func<Env, T> setup, string method, Func<Env, T, string?>? request = null) where T : notnull =>
            P[$"{cls}.{method}"] = env =>
            {
                var target = setup(env);
                return Call(target, method, request?.Invoke(env, target));
            };

        // ---------------- PersistenceStore ----------------
        const string trace = """{"trace_id":"t1","agent_name":"a","input_prompt":"p"}""";
        const string span = """{"span_id":"sp1","trace_id":"t1","name":"n","entity_type":"tool"}""";
        const string message = """{"session_id":"s1","role":"user","content":"hello"}""";
        const string step = """{"workflow_id":"w1","step_name":"st","snapshot_id":"sn1","input":{},"output":{"x":1}}""";
        const string snapshot = """{"snapshot_id":"sn1","payload":{"snapshot_id":"sn1","status":"pending_approval","step_index":0,"history_json":"[]","pending_actions_json":"[]"}}""";
        const string diagnostic = """{"operation":"write","error_type":"IOError","message":"boom","timestamp":1}""";
        var saveIntent = $$"""{"intent":{{Intent()}} }""";
        PersistenceStore With(Env env, params (string Method, string Json)[] calls)
        {
            var store = env.Persistence();
            foreach (var (method, json) in calls) Call(store, method, json.Length == 0 ? null : json);
            return store;
        }
        void Persist(string method, string? request = null, params (string Method, string Json)[] before) =>
            On("PersistenceStore", env => With(env, before), method, request is null ? null : (_, _) => request);
        long Revision(PersistenceStore store) => store.GetSnapshot(new PersistenceSnapshotGetRequest { SnapshotId = "sn1" })!.Revision!.Value;
        string Claim(PersistenceStore store) => $$"""{"snapshot_id":"sn1","claim_token":"tok","expected_revision":{{Revision(store)}} }""";
        PersistenceStore Claimed(Env env)
        {
            var store = With(env, ("save_snapshot", snapshot));
            Check.That(Call(store, "claim_resume", Claim(store)) is true, "claim refused");
            return store;
        }

        P["PersistenceStore.await_durable_ack"] = env =>
        {
            var store = env.Persistence();
            var sequence = Call(store, "save_intent", saveIntent);
            return Call(store, "await_durable_ack", $$"""{"seq":{{JsonSerializer.Serialize(sequence, IshJson.Options)}} }""");
        };
        Persist("flush");
        Persist("get_ring_buffer_stats");
        Persist("start_trace", trace);
        Persist("finish_trace", """{"trace_id":"t1","status":"completed"}""", ("start_trace", trace));
        Persist("list_traces", "{}", ("start_trace", trace));
        Persist("log_span", span, ("start_trace", trace));
        Persist("list_spans", """{"trace_id":"t1"}""", ("start_trace", trace), ("log_span", span));
        Persist("save_session_message", message);
        Persist("get_session_messages", """{"session_id":"s1"}""", ("save_session_message", message));
        Persist("save_step", step);
        Persist("get_step", """{"snapshot_id":"sn1"}""", ("save_step", step));
        Persist("wal_mode");
        P["PersistenceStore.commit_latency_samples"] = env =>
        {
            var store = With(env, ("start_trace", trace), ("flush", ""));
            return store.CommitLatencySamples().Select(sample => sample > 7000.0).ToList();
        };
        Persist("list_spans_by_trace", null, ("start_trace", trace), ("log_span", span));
        Persist("get_step_result", """{"workflow_id":"w1","step_name":"st"}""", ("save_step", step));
        Persist("get_workflow_steps", """{"workflow_id":"w1"}""", ("save_step", step));
        Persist("list_workflows", "{}", ("save_step", step));
        Persist("save_intent", saveIntent);
        Persist("claim_irreversible_intent", $$"""{"intent":{{Intent("Neither")}} }""");
        Persist("get_intent", """{"intent_id":"i1"}""", ("save_intent", saveIntent));
        Persist("get_intent_by_idempotency_key", """{"idempotency_key":"k1"}""", ("save_intent", saveIntent));
        Persist("update_intent_status", """{"intent_id":"i1","status":"CommittedIntent"}""", ("save_intent", saveIntent));
        Persist("save_snapshot", snapshot);
        Persist("get_snapshot", """{"snapshot_id":"sn1"}""", ("save_snapshot", snapshot));
        On("PersistenceStore", env => With(env, ("save_snapshot", snapshot)), "claim_resume", (_, store) => Claim(store));
        On("PersistenceStore", Claimed, "save_snapshot_claimed", (_, store) => Claim(store)[..^1] + ""","payload":{"status":"running"}}""");
        On("PersistenceStore", Claimed, "finish_resume", (_, _) => """{"snapshot_id":"sn1","claim_token":"tok","status":"uncertain"}""");
        On("PersistenceStore", Claimed, "get_resume_claim", (_, _) => """{"snapshot_id":"sn1"}""");
        On("PersistenceStore", env =>
        {
            var store = Claimed(env);
            Call(store, "finish_resume", """{"snapshot_id":"sn1","claim_token":"tok","status":"uncertain"}""");
            return store;
        }, "reconcile_resume", (_, _) => """{"snapshot_id":"sn1","resolution":"retry","process_stopped":true,"safe_to_retry":true}""");
        Persist("set_diagnostic_capacity", """{"diagnostic_capacity":2}""");
        Persist("diagnostics", "{}", ("record_diagnostic", diagnostic));
        Persist("clear_diagnostics", "{}");
        Persist("record_diagnostic", diagnostic);
        Persist("record_commit_latency", """{"elapsed_ms":12}""");
        Persist("get_commit_latency_percentiles", "{}", ("record_commit_latency", """{"elapsed_ms":12}"""));

        // ---------------- ContextStore ----------------
        void Ctx(string method, string? request = null) => On("ContextStore", env => env.Context(), method, request is null ? null : (_, _) => request);
        Ctx("set", """{"key":"k2","value":"v"}""");
        Ctx("get", """{"key":"note"}""");
        Ctx("has", """{"key":"note"}""");
        Ctx("delete", """{"key":"note"}""");
        Ctx("list");
        Ctx("tool_action", """{"tool":"read_context","key":"note"}""");
        Ctx("prompt", "{}");
        Ctx("inspect_document", """{"key":"note"}""");
        Ctx("search_document", """{"key":"note","query":"quartz"}""");
        Ctx("compare_document", """{"key":"note","queries":[{"label":"a","query":"quartz"}]}""");
        Ctx("read_document", """{"key":"note","full":true}""");
        Ctx("document_stats", """{"key":"note"}""");
        Ctx("read_lines", """{"key":"note","start_line":1,"end_line":2}""");
        Ctx("read_bytes", """{"key":"note","offset":0,"limit":5}""");
        Ctx("read_formatted_slice", """{"key":"note","start_line":1,"end_line":2}""");
        Ctx("search_formatted", """{"key":"note","query":"Quartz"}""");
        Ctx("list_formatted");
        Ctx("grep", """{"key":"note","pattern":"Quartz"}""");
        Ctx("append", """{"key":"note","content":"more"}""");
        Ctx("replace_lines", """{"key":"note","start_line":1,"end_line":1,"replacement":"# Title"}""");
        Ctx("list_sections", """{"key":"note"}""");
        Ctx("section", """{"key":"note","heading":"Guide"}""");
        Ctx("project", """{"key":"cfg","path":"a.b"}""");
        Ctx("patch", """{"key":"cfg","path":"a.b","content":2}""");
        Ctx("blackboard_action", """{"action":"list"}""");
        Ctx("clear");
        void Bound(string method, string request) => On("ContextStore", env => env.BoundContext(), method, (_, _) => request);
        Bound("agent_tools", "{}");
        Bound("check_storage_path", """{"filename":"report.txt"}""");
        Bound("write_file", """{"filename":"out.txt","content":"payload"}""");
        Bound("read_file", """{"filename":"in.txt"}""");

        // ---------------- MemoryStore ----------------
        void Mem(string method, string? request = null) => On("MemoryStore", env => env.Memory(), method, request is null ? null : (_, _) => request);
        Mem("store", """{"key":"k2","content":"v2"}""");
        Mem("get", """{"key":"k"}""");
        Mem("search", """{"query":"reusable"}""");
        Mem("recall_formatted", """{"query":"reusable"}""");
        Mem("get_system_prompt_block");
        Mem("clear");

        // ---------------- Generated conveniences: agent_tools, execution_claims, DecisionsClient, ApprovalResumeSession ----------------
        P["MemoryStore.agent_tools"] = env => env.Memory().AgentTools().Select(t => t.Name + t.Description).ToList();
        P["Sandbox.agent_tools"] = env => env.Sandbox().AgentTools().Select(t => $"{t["name"]}{t["description"]}").ToList();
        P["SkillCatalog.agent_tools"] = env => env.Skills().AgentTools().Select(t => $"{t["name"]}{t["description"]}").ToList();
        P["PersistenceStore.execution_claims"] = env =>
        {
            var store = env.Persistence();
            // A host step that fails leaves an uncertain execution claim behind.
            var failed = false;
            try
            {
                env.Client.WorkflowCallbackStepRunHandler(new WorkflowCallbackStepRunRequest
                {
                    Handle = store.Handle, WorkflowId = "w1", StepName = "charge", StepKey = "charge-1", Input = new Dictionary<string, object?> { ["amount"] = 7 },
                }, (_, _) => throw new InvalidOperationException("boom"));
            }
            catch (Exception) { failed = true; }
            Check.That(failed, "expected the host step to fail");
            return store.ExecutionClaims(new PersistenceWorkflowStepsRequest { WorkflowId = "w1" });
        };
        P["DecisionsClient.decide"] = env =>
        {
            var probe = System.Net.Sockets.TcpListener.Create(0);
            probe.Start();
            var number = ((System.Net.IPEndPoint)probe.LocalEndpoint).Port;
            probe.Stop();
            var prefix = $"http://127.0.0.1:{number}/";
            using var listener = new System.Net.HttpListener();
            listener.Prefixes.Add(prefix);
            listener.Start();
            var serving = Task.Run(() =>
            {
                var context = listener.GetContext();
                using (var reader = new StreamReader(context.Request.InputStream)) _ = reader.ReadToEnd();
                var body = Encoding.UTF8.GetBytes("""{"answers":[{"name":"c","choice":"yes","confidence":0.9}],"usage":{"input_tokens":5,"output_tokens":3}}""");
                context.Response.ContentType = "application/json";
                context.Response.OutputStream.Write(body);
                context.Response.Close();
            });
            var decisions = new DecisionsClient(env.Client, new DecisionsClientDefaults { Provider = "openai", Model = "m", BaseUrl = prefix.TrimEnd('/'), ApiKey = "k" });
            var result = decisions.Decide(new ModelDecideRequest
            {
                Input = "pick",
                Questions = [new ModelDecideRequestQuestionsItem { Type = ModelDecideRequestQuestionsItemType.Choice, Name = "c", Instructions = "i", Choices = ["yes", "no"] }],
            });
            serving.Wait(TimeSpan.FromSeconds(10));
            return result;
        };
        ApprovalResumeSession Session(Env env)
        {
            var store = env.Persistence();
            store.SaveSnapshot(new PersistenceSnapshotSaveRequest
            {
                SnapshotId = "snap_s",
                Payload = new Dictionary<string, object?>
                {
                    ["snapshot_id"] = "snap_s", ["trace_id"] = "tr_s", ["status"] = "pending_approval", ["step_index"] = 0,
                    ["history_json"] = "[]", ["pending_actions_json"] = """[{"id":"call_1","name":"write","arguments":{}}]""",
                },
            });
            return env.Own(new ApprovalResumeSession(env.Client, new ApprovalResumeSessionBeginRequest { SnapshotId = "snap_s" }, store));
        }
        P["ApprovalResumeSession.state"] = env => Session(env).State();
        P["ApprovalResumeSession.save_progress"] = env => Session(env).SaveProgress(new ApprovalResumeSessionSaveProgressRequest { History = [] });
        P["ApprovalResumeSession.finish"] = env => Session(env).Finish();
        P["ApprovalResumeSession.inspect"] = env => Call(Session(env), "inspect", """{"verify_environment":false}""");
        P["ApprovalResumeSession.settle"] = env => Call(Session(env), "settle", """{"outcome":"completed","history":[]}""");
        P["ApprovalResumeSession.history"] = env => Call(Session(env), "history",
            """{"history":[{"role":"user","content":"go"}],"actions":[{"id":"call_1","name":"write","arguments":{}}],"action_results":[{"id":"call_1","content":"done"}]}""");
        P["ControlPlaneServer.status"] = env =>
        {
            var server = env.Own(new ControlPlaneServer(env.Client, new ControlPlaneStartRequest
            {
                Port = 0, Workspace = env.Dir("control_plane"), AdminApiKey = "csharp-mutation-control-plane-admin-key-01",
            }));
            var status = server.Status();
            // Port, url and uptime differ between runs; compare what is stable.
            return new object?[] { status.Running, status.Host, status.Handle == server.Handle, status.Address == server.Address, status.Url == server.Url };
        };
        P["ControlPlaneServer.stop"] = env =>
        {
            var server = env.Own(new ControlPlaneServer(env.Client, new ControlPlaneStartRequest
            {
                Port = 0, Workspace = env.Dir("control_plane_stop"), AdminApiKey = "csharp-mutation-control-plane-admin-key-02",
            }));
            var stopped = server.Stop(new ControlPlaneStopRequest { TimeoutMs = 2000 });
            return new object?[] { stopped.Stopped, stopped.Drained, server.Port > 0, server.Host };
        };

        // ---------------- EvaluationClient ----------------
        void Eval(string method, Func<Env, EvaluationClient, string> request) => On("EvaluationClient", env => new EvaluationClient(env.Client), method, request);
        string Store(Env env) => Quote(env.Persistence().Handle);
        string SavedRun(Env env, EvaluationClient evaluation)
        {
            var handle = Store(env);
            Call(evaluation, "save_run", $$"""{"handle":{{handle}},"run_id":"r1","artifact_json":{{Quote(env.Artifact())}} }""");
            return handle;
        }
        string ClaimedRun(Env env, EvaluationClient evaluation)
        {
            var handle = Store(env);
            Call(evaluation, "claim_run", $$"""{"handle":{{handle}},"run_id":"r1"}""");
            return handle;
        }
        Eval("parse_jsonl", (_, _) => """{"text":"{\"id\":\"a\",\"input\":\"x\"}\n"}""");
        Eval("format_scoreboard", (_, _) => """{"suite":{"passed":1,"total":1,"accuracy_pct":100.0,"avg_duration_ms":2.5,"total_tokens":5,"results":[{"case_id":"a","passed":true,"turns":1,"duration_ms":2.5,"tokens":5,"tools_called":[],"failure_reasons":[]}]}}""");
        Eval("case_id", (_, _) => """{"input":"q1"}""");
        Eval("normalize_concurrency", (_, _) => """{"concurrency":3}""");
        Eval("validate_cases", (_, _) => """{"cases":[{"id":"a","input":"x"}]}""");
        Eval("evaluate_case", (_, _) => """{"case":{"id":"c1","input":"q","expected_output_contains":"4"},"content":"the answer is 42","history":[],"duration_ms":3,"total_tokens":4}""");
        Eval("assert_case", (_, _) => """{"content":"hello world","expected_output_contains":"hello","turns":1}""");
        Eval("aggregate", (_, _) => """{"results":[{"case_id":"a","passed":true,"turns":1,"duration_ms":2,"tokens":5,"tools_called":[],"failure_reasons":[]}]}""");
        Eval("build_suite", (_, _) => $$"""{"cases":{{ArtifactCases}} }""");
        Eval("prepare_run", (_, _) => """{"cases":[{"id":"a","input":"x"}],"concurrency":2}""");
        Eval("record_run_case", (_, _) => """{"case":{"id":"a","input":"x","expected_output_contains":"y"},"agent_result":{"content":"y","history":[]},"duration_ms":2}""");
        Eval("finish_run", (_, _) => """{"status":"completed","cases":[{"id":"good","input":"q1","expected_output_contains":"42"}],"captures":[{"id":"good","observed":{"content":"Answer 42","history":[],"duration_ms":2}}]}""");
        Eval("replay_artifact", (env, _) => $$"""{"artifact":{{env.Artifact()}} }""");
        Eval("aggregate_by_tag", (env, _) => $$"""{"artifact":{{env.Artifact()}} }""");
        Eval("quality_gate", (env, _) => $$"""{"artifact":{{env.Artifact()}},"policy":{"min_pass_rate_pct":50} }""");
        Eval("diff", (env, _) => $$"""{"before_artifact_json":{{Quote(env.Artifact())}},"after_artifact_json":{{Quote(env.Artifact())}} }""");
        Eval("save_run", (env, _) => $$"""{"handle":{{Store(env)}},"run_id":"r1","artifact_json":{{Quote(env.Artifact())}} }""");
        Eval("claim_run", (env, _) => $$"""{"handle":{{Store(env)}},"run_id":"r1"}""");
        Eval("release_run_claim", (env, evaluation) => $$"""{"handle":{{ClaimedRun(env, evaluation)}},"run_id":"r1"}""");
        Eval("save_claimed_run", (env, evaluation) => $$"""{"handle":{{ClaimedRun(env, evaluation)}},"run_id":"r1","artifact_json":{{Quote(env.Artifact())}} }""");
        Eval("get_run", (env, evaluation) => $$"""{"handle":{{SavedRun(env, evaluation)}},"run_id":"r1"}""");
        Eval("list_runs", (env, evaluation) => $$"""{"handle":{{SavedRun(env, evaluation)}} }""");

        // ---------------- Sandbox ----------------
        void Box(string method, string request) => On("Sandbox", env => env.Sandbox(), method, (_, _) => request);
        Box("read_file", """{"path":"a.txt"}""");
        Box("resolve", """{"path":"a.txt"}""");
        Box("write_file", """{"path":"b.txt","content":"x"}""");
        Box("edit_file", """{"path":"a.txt","target":"first","replacement":"third"}""");
        Box("delete", """{"path":"a.txt"}""");
        Box("list", """{"path":"."}""");
        Box("glob", """{"pattern":"*.txt"}""");
        Box("grep", """{"query":"first"}""");
        Box("evaluate_expression", """{"code":"1 + 2"}""");
        Box("process_options", """{"default_timeout":5}""");
        Box("format_process_output", """{"stdout":"out","stderr":"","exit_code":0,"timed_out":false}""");
        Box("execute_process", """{"command":"echo hi","timeout_ms":5000}""");
        Box("execute", """{"command":"echo hi","timeout":5}""");
        Box("assess_profile", """{"profile":{"network":"deny","required_isolation":"process"},"capabilities":{"backend":"b","isolation_level":"process","deny_network":true}}""");
        byte[] wasm =
        [
            0, (byte)'a', (byte)'s', (byte)'m', 1, 0, 0, 0, 1, 8, 2, 0x60, 1, 0x7f, 0, 0x60, 0, 0,
            2, 0x24, 1, 22, .. "wasi_snapshot_preview1"u8, 9, .. "proc_exit"u8, 0, 0, 3, 2, 1, 1,
            7, 10, 1, 6, .. "_start"u8, 0, 1, 10, 8, 1, 6, 0, 0x41, 7, 0x10, 0, 0x0b,
        ];
        Box("run_wasi_module", $$"""{"module_b64":{{Quote(Convert.ToBase64String(wasm))}} }""");

        // ---------------- HttpServerPolicy ----------------
        void Http(string method, string request) => On("HttpServerPolicy", env => new HttpServerPolicy(env.Client), method, (_, _) => request);
        Http("validate_bind", """{"host":"127.0.0.1","has_auth_token":false}""");
        Http("validate_request", """{"authorization":"Bearer t","auth_token":"t","content_length":1,"max_body_bytes":10}""");
        Http("plan_route", """{"method":"POST","target":"/run","body":"{\"prompt\":\"hello\"}"}""");
        Http("response_plan", """{"outcome":"ok","data":{"ok":true}}""");
        Http("stream_plan", """{"format":"sse"}""");
        Http("stream_record", """{"format":"sse","event_source":"agent","data":{"event_type":"delta","text":"x"}}""");
        Http("sse_frame", """{"event_type":"delta","data":{"a":1}}""");
        Http("json_body", """{"data":{"a":1}}""");
        Http("notify_webhook", """{"url":"http://127.0.0.1:9/hook","snapshot_id":"s1","reason":"r","action":{"tool":"write"},"timeout_seconds":1,"allow_private_hosts":true}""");
        Http("configure_webhooks", """{"max_in_flight":16}""");

        // ---------------- DataPlanePolicy ----------------
        void Data(string method, string request) => On("DataPlanePolicy", env => env.Own(new DataPlanePolicy(env.Client, JsonSerializer.Deserialize<DataPolicyCreateRequest>(
            """{"mask_secrets":true,"rules":[{"agent_pattern":"worker","source_tool_pattern":"fetch","target_tool_pattern":"summarize","mode":"allow"}],"default_mode":"deny"}""", IshJson.Options))), method, (_, _) => request);
        Data("check", """{"agent_name":"worker","source_tool":"fetch","target_tool":"summarize"}""");
        Data("sanitize", """{"payload":"password=hunter2"}""");
        Data("normalize_callback_result", """{"action":"sanitize","result":{"allowed":true,"sanitized_payload":"clean"}}""");
        Data("sanitize_nested", """{"value":{"a":["password=hunter2"]}}""");
        Data("payload_length", """{"payload":"é🙂"}""");
        Data("describe", null!);
        DataPlanePolicy Policy(Env env) => env.Own(new DataPlanePolicy(env.Client, JsonSerializer.Deserialize<DataPolicyCreateRequest>(
            """{"mask_secrets":true,"rules":[{"agent_pattern":"worker","source_tool_pattern":"fetch","target_tool_pattern":"summarize","mode":"allow"}],"default_mode":"deny"}""", IshJson.Options)));
        P["DataPlanePolicy.check_with_engine"] = env => Policy(env).CheckWithEngine(
            JsonSerializer.Deserialize<DataPolicyEngineCheckRequest>("""{"agent_name":"worker","source_tool":"fetch","target_tool":"summarize"}""", IshJson.Options));
        P["DataPlanePolicy.sanitize_with_engine"] = env => Policy(env).SanitizeWithEngine(
            new DataPolicyEngineSanitizeRequest { Payload = "password=hunter2" },
            (args, _) => new Dictionary<string, object?> { ["allowed"] = true, ["sanitized_payload"] = "engine:" + args.GetProperty("payload").GetString() });
        P["DataPlanePolicy.unmask_with_engine"] = env =>
        {
            var masker = env.Own(env.Client.SecurityMaskerCreateHandle());
            var reference = masker.Register(new SecurityMaskerRegisterRequest { Secret = "hunter2-secret" }).Reference;
            return Policy(env).UnmaskWithEngine(new DataPolicyEngineUnmaskRequest { MaskerHandle = masker.Id, Value = new Dictionary<string, object?> { ["a"] = reference } });
        };

        // ---------------- PermissionsManager ----------------
        void Perm(string method, string request) => On("PermissionsManager", env => env.Own(new PermissionsManager(env.Client, JsonSerializer.Deserialize<PermissionsCreateRequest>(
            """{"default_mode":"allow","rules":[{"paths":["/vault/**"],"operations":["read"],"mode":"deny"}]}""", IshJson.Options))), method, (_, _) => request);
        Perm("explain", """{"operation":"read","path":"/vault/a.txt"}""");
        Perm("check", """{"operation":"read","path":"/vault/a.txt"}""");
        Perm("check_file_tool", """{"tool_name":"read_file","path":"/vault/a.txt"}""");
        Perm("explain_file_tool", """{"tool_name":"read_file","path":"/vault/a.txt"}""");
        Perm("check_tool_call", """{"tool_name":"read_file","input_payload":{"path":"/vault/a.txt"}}""");
        Perm("describe", null!);

        // ---------------- DocumentIndex ----------------
        void Doc(string method, string? request = null) => On("DocumentIndex", env => env.Own(new DocumentIndex(env.Client, new DocumentIndexCreateRequest
        {
            Source = "service:\n  name: ledger\n  retries: 4\n",
        })), method, request is null ? null : (_, _) => request);
        Doc("inspect");
        Doc("search", """{"query":"ledger"}""");
        Doc("compare", """{"queries":[{"label":"name","query":"ledger"}]}""");
        Doc("read", """{"path":"service.name"}""");
        Doc("stats");

        // ---------------- SkillCatalog ----------------
        void Skill(string method, Func<Env, string>? request = null, params string[] activate) => On("SkillCatalog", env =>
        {
            var catalog = env.Skills();
            foreach (var name in activate) Call(catalog, "activate", $$"""{"name":{{Quote(name)}} }""");
            return catalog;
        }, method, request is null ? null : (env, _) => request(env));
        string Demo(Env env) => Quote(Path.Combine(env.Dir("skills"), "demo"));
        Skill("register", _ => """{"name":"extra","description":"d","content":"c"}""");
        On("SkillCatalog", env => env.Own(new SkillCatalog(env.Client)), "add_search_path", (env, _) => $$"""{"path":{{Quote(env.SkillsDir())}} }""");
        Skill("remove", _ => """{"name":"demo"}""");
        Skill("get", _ => """{"name":"demo"}""");
        Skill("list");
        Skill("search", _ => """{"query":"demo"}""");
        Skill("get_catalog_prompt", _ => "{}");
        Skill("activate_stateless", _ => """{"name":"demo","active_skills":[]}""");
        Skill("format_activation", _ => """{"name":"demo","content":"Body."}""");
        Skill("activate", _ => """{"name":"demo"}""");
        Skill("active_skills", null, "demo");
        Skill("deactivate", _ => """{"name":"demo"}""", "demo", "other");
        Skill("activation_transition", _ => """{"active_skills":[],"skill_name":"demo","action":"activate"}""");
        Skill("list_files", env => $$"""{"skill_dir":{{Demo(env)}},"subdir":"references"}""");
        Skill("read_reference", env => $$"""{"skill_dir":{{Demo(env)}},"skill_name":"demo","relative_path":"references/ref.md"}""");
        Skill("parse_markdown", _ => """{"content":"---\nname: a\ndescription: d\n---\nbody"}""");
        Skill("attach_prompt", _ => """{"prompt":"base","catalog_prompt":"catalog"}""");
        Skill("bind_tool", _ => """{"tool":{"name":"lookup"},"skill_name":"demo"}""");
        On("ToolDefinitions", env => new ToolDefinitions(env.Client), "to_openai_tool",
            (_, _) => """{"name":"lookup","description":"Find","parameters_schema":{"type":"object","properties":{"q":{"type":"string"}}}}""");
        // ---------------- Restored 0.1.2 facades: DurableWorkflow, RunnerCheckpointStore, ProgressiveContext, BoundedMailbox, ... ----------------
        DurableWorkflow Workflow(Env env) => env.Own(new DurableWorkflow(env.Client, "w1", env.Persistence()));
        string Gated(DurableWorkflow workflow, string key) =>
            workflow.RunHostStep(new WorkflowCallbackStepRunRequest { StepName = key, StepKey = key, RequiresApproval = true }, _ => 1).SnapshotId!;
        DurableWorkflow Ran(Env env)
        {
            var workflow = Workflow(env);
            workflow.RunHostStep(new WorkflowCallbackStepRunRequest { StepName = "charge", StepKey = "charge-1", Input = new { amount = 7 } }, _ => new { ok = 1 });
            try
            {
                workflow.RunHostStep(new WorkflowCallbackStepRunRequest { StepName = "flaky", StepKey = "flaky-1" }, (Func<JsonElement, object?>)(_ => throw new InvalidOperationException("boom")));
            }
            catch (IshException) { }
            return workflow;
        }
        On("DurableWorkflow", Workflow, "run_step", (_, _) => """{"step_name":"cache","step_key":"cache-1","operation":"model.cacheable_text","input":{"content":"hello"}}""");
        On("DurableWorkflow", Workflow, "step_key", (_, _) => """{"step_name":"charge","position":0,"input":{"amount":3}}""");
        On("DurableWorkflow", Workflow, "decide_step", (_, _) => """{"input":{"a":1},"status":"completed","stored_input":{"a":1},"stored_output":{"b":2}}""");
        On("DurableWorkflow", Workflow, "retry_policy", (_, _) => """{"retries":2,"backoff_seconds":0.5,"backoff_factor":2,"failed_attempt":1}""");
        On("DurableWorkflow", Workflow, "approve", (_, workflow) => $$"""{"snapshot_id":{{Quote(Gated(workflow, "gate-a"))}} }""");
        On("DurableWorkflow", Workflow, "reject", (_, workflow) => $$"""{"snapshot_id":{{Quote(Gated(workflow, "gate-r"))}},"feedback":"no"}""");
        On("DurableWorkflow", Ran, "reconcile_claim", (_, _) => """{"step_name":"flaky","step_key":"flaky-1","resolution":"retry","process_stopped":true,"safe_to_retry":true}""");
        On("DurableWorkflow", Ran, "steps");
        On("DurableWorkflow", Ran, "execution_claims");
        RunnerCheckpointStore Checkpoints(Env env)
        {
            var store = env.Own(new RunnerCheckpointStore(env.Client, env.Persistence()));
            try
            {
                PortSupport.RunMockModel(env.Client, new AgentRequest { PersistenceHandle = store.Handle, CheckpointRunId = "run-1" },
                    _ => throw new InvalidOperationException("outage"));
            }
            catch (Exception) { }
            return store;
        }
        // The checkpoint's identity and trace ids differ run to run; compare what is stable.
        P["RunnerCheckpointStore.get"] = env =>
            Checkpoints(env).Get(new RunnerCheckpointGetRequest { RunId = "run-1" }) is { } found ? new[] { found["status"]?.ToString(), found["sequence"]?.ToString(), found["revision"]?.ToString() } : null;
        P["RunnerCheckpointStore.reconcile"] = env =>
        {
            var store = Checkpoints(env);
            var uncertain = store.Get(new RunnerCheckpointGetRequest { RunId = "run-1" })!;
            var state = JsonSerializer.Deserialize<Dictionary<string, object?>>(uncertain["state_json"]!.ToString()!)!;
            var sequence = Convert.ToInt64(uncertain["sequence"]!.ToString()) + 1;
            state["sequence"] = sequence;
            var ready = store.Reconcile(new RunnerCheckpointReconcileRequest
            {
                RunId = "run-1", ExpectedRevision = Convert.ToInt64(uncertain["revision"]!.ToString()), Sequence = sequence, State = state,
            });
            return ready is null ? null : new[] { ready["status"]?.ToString(), ready["sequence"]?.ToString(), ready["revision"]?.ToString() };
        };
        P["RunnerCheckpointStore.flush"] = env => { Checkpoints(env).Flush(); return null; };
        On("ProgressiveContext", env => new ProgressiveContext(env.Context(), "note"), "agent_tools");
        On("ProgressiveContext", env => new ProgressiveContext(env.Context(), "note"), "get_tools", (_, _) => """{"agent_name":"a"}""");
        BoundedMailbox Mailbox(Env env)
        {
            var mailbox = env.Own(new BoundedMailbox(env.Client, new EventsMailboxCreateRequest { MaxQueueMessages = 1, OverflowPolicy = EventsMailboxCreateRequestOverflowPolicy.DropOldest }));
            Call(mailbox, "send", """{"topic":"t","payload":{"n":1}}""");
            return mailbox;
        }
        On("BoundedMailbox", env => env.Own(new BoundedMailbox(env.Client)), "send", (_, _) => """{"topic":"t","payload":{"n":1},"message_class":"OrdinaryNotifications"}""");
        On("BoundedMailbox", Mailbox, "pop");
        On("BoundedMailbox", Mailbox, "stats");
        On("BoundedMailbox", Mailbox, "len");
        On("BoundedMailbox", Mailbox, "is_empty");
        On("BoundedMailbox", Mailbox, "current_bytes");
        On("BoundedMailbox", Mailbox, "quota");
        On("BoundedMailbox", Mailbox, "overflow_policy");
        On("BoundedMailbox", env => { var mailbox = Mailbox(env); Call(mailbox, "send", """{"topic":"t","payload":{"n":2}}"""); return mailbox; }, "drain_delivery_gaps");
        On("BoundedMailbox", Mailbox, "static_telemetry_tags", (_, _) => """{"message_class":"OrdinaryNotifications","status":"sent"}""");
        On("ContextOffloader", env => new ContextOffloader(env.Client), "offload",
            (env, _) => $$"""{"output":{{Quote(new string('x', 2048))}},"max_bytes":16,"directory":{{Quote(env.Dir("offload"))}},"entity_name":"e","span_id":"s1"}""");
        On("PromptCache", env => new PromptCache(env.Client), "mark_cacheable_text", (_, _) => """{"content":"hello"}""");
        On("PromptCache", env => new PromptCache(env.Client), "mark_prompt_cacheable", (_, _) => """{"content":"hello"}""");
        P["RemoteAgent.run"] = env =>
        {
            var probe = System.Net.Sockets.TcpListener.Create(0);
            probe.Start();
            var number = ((System.Net.IPEndPoint)probe.LocalEndpoint).Port;
            probe.Stop();
            var prefix = $"http://127.0.0.1:{number}/";
            using var listener = new System.Net.HttpListener();
            listener.Prefixes.Add(prefix);
            listener.Start();
            var serving = Task.Run(() =>
            {
                var context = listener.GetContext();
                using (var reader = new StreamReader(context.Request.InputStream)) _ = reader.ReadToEnd();
                var body = Encoding.UTF8.GetBytes("""{"content":"remote answer","status":"completed"}""");
                context.Response.ContentType = "application/json";
                context.Response.OutputStream.Write(body);
                context.Response.Close();
            });
            var result = new RemoteAgent(env.Client, prefix.TrimEnd('/'), "k", 5).Run(new RemoteAgentRunRequest { Prompt = "hi" });
            serving.Wait(TimeSpan.FromSeconds(10));
            return result;
        };
        // ---------------- Facades over Rust-held state and stateless Rust helpers ----------------
        static T Req<T>(string json) => JsonSerializer.Deserialize<T>(json, IshJson.Options)!;
        static string Field(object? value, string name) => JsonSerializer.SerializeToElement(value, IshJson.Options).GetProperty(name).ToString();

        GuardrailChecker Guard(Env env) => env.Own(new GuardrailChecker(env.Client, Req<GuardrailCreateRequest>("""{"denied_commands":["rm -rf"],"blocked_keywords":["forbidden"]}""")));
        On("GuardrailChecker", Guard, "check", (_, _) => """{"payload":"please rm -rf / now"}""");
        On("GuardrailChecker", Guard, "check_all", (_, guard) => $$"""{"handles":[{{Quote(guard.Handle)}}],"stage":"tool_input","payload":"a forbidden word"}""");

        CycleDetector Cycles(Env env, int recorded)
        {
            var detector = env.Own(new CycleDetector(env.Client, Req<CycleDetectorCreateRequest>("""{"max_repeated_calls":2,"window_size":5}""")));
            for (var i = 0; i < recorded; i++) Call(detector, "record", """{"tool_name":"ls","payload_hash":"h"}""");
            return detector;
        }
        On("CycleDetector", env => Cycles(env, 1), "record", (_, _) => """{"tool_name":"ls","payload_hash":"h"}""");
        On("CycleDetector", env => Cycles(env, 1), "record_event", (_, _) => """{"tool_name":"ls","payload_json":"{\"a\":1}"}""");
        On("CycleDetector", env => Cycles(env, 1), "before_tool", (_, _) => """{"tool_name":"ls","payload":{"a":1}}""");
        On("CycleDetector", env =>
        {
            var detector = Cycles(env, 0);
            for (var i = 0; i < 3; i++) Call(detector, "record_event", """{"tool_name":"ls","payload_json":"{\"a\":1}"}""");
            return detector;
        }, "history");

        // A request builder that stores first, so the probe can name what it stored.
        string ObjectRef(ObjectTable table) => $$"""{"reference":{{Quote((string)Call(table, "store", """{"text":"quartz ledger"}""")!)}} }""";
        ObjectTable Objects(Env env) => env.Own(new ObjectTable(env.Client));
        ObjectTable StoredObjects(Env env) { var table = Objects(env); Call(table, "store", """{"text":"quartz ledger"}"""); return table; }
        On("ObjectTable", Objects, "store", (_, _) => """{"text":"quartz ledger"}""");
        foreach (var method in new[] { "get", "get_string", "contains", "delete" }) On("ObjectTable", Objects, method, (_, table) => ObjectRef(table));
        On("ObjectTable", StoredObjects, "clear");
        On("ObjectTable", StoredObjects, "len");

        BlobTable Blobs(Env env) => env.Own(new BlobTable(env.Client, Req<DataBlobCreateRequest>($$"""{"directory":{{Quote(env.Dir("blobs"))}},"cache_capacity_bytes":4096}""")));
        const string blob = """{"text":"quartz ledger","mime_type":"text/plain","filename":"q.txt"}""";
        string BlobRef(BlobTable table) => $$"""{"reference":{{Quote(Field(Call(table, "store", blob), "reference"))}} }""";
        BlobTable StoredBlobs(Env env) { var table = Blobs(env); Call(table, "store", blob); return table; }
        On("BlobTable", Blobs, "store", (_, _) => blob);
        foreach (var method in new[] { "get", "metadata", "contains", "get_path", "delete" }) On("BlobTable", Blobs, method, (_, table) => BlobRef(table));
        foreach (var method in new[] { "clear", "clear_cache", "purge", "cache_stats", "cached_bytes", "cache_capacity_bytes", "len", "is_empty" })
            On("BlobTable", StoredBlobs, method);

        Scratchpad Pad(Env env)
        {
            var pad = env.Own(new Scratchpad(env.Client, Req<ScratchpadCreateRequest>("""{"node_id":"node-a"}""")));
            Call(pad, "set", """{"key":"k","value":"v","timestamp":5}""");
            return pad;
        }
        On("Scratchpad", Pad, "set", (_, _) => """{"key":"k2","value":{"n":1},"timestamp":6}""");
        On("Scratchpad", Pad, "get", (_, _) => """{"key":"k"}""");
        On("Scratchpad", Pad, "export");
        On("Scratchpad", Pad, "merge", (_, pad) => """{"entries":{"k":{"value":"newer","timestamp":9},"fresh":{"value":1,"timestamp":1}}}""");

        SecretMasker Masker(Env env) => env.Own(new SecretMasker(env.Client, Req<SecurityMaskerCreateRequest>("""{"known_secrets":["hunter2-quartz"],"session_id":"s1","tenant_id":"t1","default_ttl_secs":120}""")));
        string Token(SecretMasker masker) => Quote((string)Call(masker, "register", """{"secret":"sk-quartz-123456"}""")!);
        foreach (var method in new[] { "info", "session_id", "tenant_id", "default_ttl_secs" }) On("SecretMasker", Masker, method);
        foreach (var method in new[] { "has_token", "is_valid_token", "revoke_token" }) On("SecretMasker", Masker, method, (_, masker) => $$"""{"token":{{Token(masker)}} }""");
        On("SecretMasker", Masker, "register", (_, _) => """{"secret":"sk-quartz-123456"}""");
        On("SecretMasker", Masker, "register_capability", (_, _) => """{"secret":"sk-quartz-123456","calling_principal":"agent","allowed_targets":["http_get"],"ttl_secs":60}""");
        On("SecretMasker", Masker, "mask", (_, _) => """{"text":"the password is hunter2-quartz"}""");
        On("SecretMasker", Masker, "unmask_text", (_, masker) => $$"""{"text":{{Quote("use " + JsonSerializer.Deserialize<string>(Token(masker)))}} }""");
        On("SecretMasker", Masker, "unmask_nested", (_, masker) => $$"""{"value":{"auth":{{Token(masker)}} } }""");
        On("SecretMasker", Masker, "unmask_nested_host", (_, masker) => $$"""{"value":{"auth":{{Token(masker)}} },"host_sanitize":true}""");
        On("SecretMasker", Masker, "resolve_secret_reference", (_, masker) => $$"""{"token":{{Token(masker)}} }""");

        On("SecurityClient", env => new SecurityClient(env.Client), "sanitize", (_, _) => """{"payload":"password=hunter2 mail ada@example.com"}""");
        On("SecurityClient", env => new SecurityClient(env.Client), "check_domain", (_, _) => """{"url":"https://api.example.com/x","allowed_domains":["example.com"]}""");
        On("SecurityClient", env => new SecurityClient(env.Client), "find_forged_secret", (_, _) => """{"value":{"a":[1,{"b":"see [SECRET:forged]"}]}}""");

        EventBus Bus(Env env, bool published = true)
        {
            var bus = env.Own(new EventBus(env.Client));
            if (published) Call(bus, "publish", """{"topic":"inbox.ada","payload":{"n":1},"source":"bob"}""");
            return bus;
        }
        string Subscribed(EventBus bus) => Quote((string)Call(bus, "subscribe", """{"pattern":"orders.*"}""")!);
        On("EventBus", env => Bus(env, false), "publish", (_, _) => """{"topic":"orders.created","payload":{"n":1},"source":"shop"}""");
        On("EventBus", env => Bus(env, false), "publish_batch", (_, _) => """{"events":[{"topic":"orders.a","payload":{"n":1}},{"topic":"orders.b","payload_text":"raw"}],"source":"shop"}""");
        On("EventBus", env => Bus(env, false), "subscribe", (_, _) => """{"pattern":"orders.*"}""");
        On("EventBus", env => Bus(env, false), "unsubscribe", (_, bus) => $$"""{"subscription":{{Subscribed(bus)}} }""");
        On("EventBus", env => Bus(env, false), "poll", (_, bus) =>
        {
            var subscription = Subscribed(bus);
            Call(bus, "publish", """{"topic":"orders.created","payload":{"n":7}}""");
            return $$"""{"subscription":{{subscription}},"limit":5}""";
        });
        On("EventBus", env => Bus(env), "history");
        On("EventBus", env => Bus(env), "clear_history");
        On("EventBus", env => Bus(env), "inbox", (_, _) => """{"agent":"ada"}""");
        On("EventBus", env => Bus(env, false), "matches_topic", (_, _) => """{"topic":"orders.created","pattern":"orders.*"}""");
        // No SDK surface records a delivery failure (SDKs poll subscriptions), so the probe seeds one through the ABI.
        On("EventBus", env =>
        {
            var bus = Bus(env, false);
            env.Client.Invoke(Ops.EventsRecordFailure, Check.Json($$"""{"handle":{{Quote(bus.Handle)}},"failure":{"event_id":"evt_9","topic":"orders.created","handler":"audit"} }"""));
            return bus;
        }, "delivery_failures");
        On("EventBus", env => Bus(env, false), "clear_delivery_failures");
        On("EventBus", env => Bus(env, false), "agent_tools", (_, _) => """{"agent_name":"ada"}""");
        On("EventBus", env => Bus(env), "run_tool", (_, _) => """{"name":"check_inbox","agent_name":"ada"}""");

        DurableMailbox Durable(Env env)
        {
            var mailbox = env.Own(new DurableMailbox(env.Client, Req<EventsDurableMailboxOpenRequest>($$"""{"path":{{Quote(Path.Combine(env.Dir("durable"), "mail.sqlite"))}},"tenant_id":"t1"}""")));
            Call(mailbox, "send", """{"topic":"t","payload":{"n":1}}""");
            return mailbox;
        }
        On("DurableMailbox", Durable, "send", (_, _) => """{"topic":"t","payload":{"n":2}}""");
        On("DurableMailbox", Durable, "pop");
        On("DurableMailbox", Durable, "claim", (_, _) => """{"lease_seconds":30}""");
        On("DurableMailbox", Durable, "ack", (_, mailbox) =>
        {
            var claim = Call(mailbox, "claim", """{"lease_seconds":30}""");
            var message = JsonSerializer.SerializeToElement(claim, IshJson.Options).GetProperty("message");
            return $$"""{"seq":{{message.GetProperty("seq")}},"lease_token":{{Quote(Field(claim, "lease_token"))}} }""";
        });
        foreach (var method in new[] { "stats", "len", "is_empty", "current_bytes", "quota" }) On("DurableMailbox", Durable, method);

        AGUIStream Stream(Env env, bool emitted)
        {
            var stream = env.Own(new AGUIStream(env.Client));
            if (emitted) Call(stream, "emit", """{"event_type":"token","data":{"text":"hi"},"timestamp":1.5}""");
            return stream;
        }
        On("AGUIStream", env => Stream(env, false), "emit", (_, _) => """{"event_type":"status","data":{"state":"busy"},"timestamp":2.5}""");
        On("AGUIStream", env => Stream(env, true), "receive", (_, _) => """{"timeout_ms":0}""");
        On("AGUIStream", env => Stream(env, true), "close_stream");
        AGUIEvent Event(Env env) => new(env.Client, Req<AguiEventValidateRequestEventType>("\"token\""), new Dictionary<string, object?> { ["text"] = "hi" }, 1.5);
        On("AGUIEvent", Event, "validate");
        On("AGUIEvent", Event, "to_sse");

        AgentsMdMemory AgentsMd(Env env)
        {
            var memory = env.Own(new AgentsMdMemory(env.Client, Req<AgentsMdCreateRequest>($$"""{"path":{{Quote(Path.Combine(env.Dir("agents_md"), "AGENTS.md"))}} }""")));
            Call(memory, "append", """{"content":"Prefer quartz ledgers."}""");
            return memory;
        }
        On("AgentsMdMemory", AgentsMd, "load");
        On("AgentsMdMemory", AgentsMd, "append", (_, _) => """{"content":"Second note."}""");
        On("AgentsMdMemory", AgentsMd, "append_pitfall", (_, _) => """{"pitfall":"Do not delete","context":"ledger"}""");

        BM25Index Bm25(Env env)
        {
            var index = env.Own(new BM25Index(env.Client));
            Call(index, "add_document", """{"text":"quartz ledger cipher"}""");
            Call(index, "add_document", """{"text":"granite archive"}""");
            return index;
        }
        On("BM25Index", Bm25, "add_document", (_, _) => """{"text":"ledger of quartz","metadata":{"src":"x"}}""");
        On("BM25Index", Bm25, "num_docs");
        On("BM25Index", Bm25, "search", (_, _) => """{"query":"ledger","top_k":2}""");
        On("BM25Index", Bm25, "tokenize", (_, _) => """{"text":"Quartz Ledger, cipher!"}""");

        const string steps = """{"steps":[{"id":"1","title":"Survey","status":"completed"},{"id":"2","title":"Build","status":"in_progress"}]}""";
        Plan Planned(Env env) { var plan = env.Own(new Plan(env.Client)); Call(plan, "update_steps", steps); return plan; }
        On("Plan", env => env.Own(new Plan(env.Client)), "update_steps", (_, _) => steps);
        On("Plan", Planned, "steps");
        On("Plan", Planned, "to_markdown");
        On("Plan", Planned, "agent_tools");

        On("ContextCompactor", env => new ContextCompactor(env.Client), "compact", (_, _) =>
            $$"""{"messages":[{{string.Join(",", Enumerable.Range(0, 12).Select(i => $$"""{"role":"{{(i % 2 == 0 ? "user" : "assistant")}}","content":"m{{i}}"}"""))}}],"max_messages":4,"keep_first":1,"keep_last":2}""");
        On("PromptAssembler", env => new PromptAssembler(env.Client), "assemble", (_, _) => """{"base_instructions":"Be terse.","context_block":"Ledger: quartz"}""");

        On("SubagentSupport", env => new SubagentSupport(env.Client), "task_schema", (_, _) => """{"subagents":{"researcher":"Finds facts"},"include_description":true}""");
        On("SubagentSupport", env => new SubagentSupport(env.Client), "normalize_task", (_, _) => """{"arguments":{"subagent_name":"researcher","prompt":"find quartz"}}""");
        On("SubagentSupport", env => new SubagentSupport(env.Client), "check_recursion", (_, _) => """{"target_agent":"b","depth":1,"chain":["a"],"max_depth":3}""");
        On("SubagentSupport", env => new SubagentSupport(env.Client), "prepare_task", (_, _) => """{"prompt":"summarise","source_data":[{"key":"doc","value":"quartz ledger"}]}""");

        P["WebTools.fetch_page"] = env =>
        {
            var probe = System.Net.Sockets.TcpListener.Create(0);
            probe.Start();
            var number = ((System.Net.IPEndPoint)probe.LocalEndpoint).Port;
            probe.Stop();
            var prefix = $"http://127.0.0.1:{number}/";
            using var listener = new System.Net.HttpListener();
            listener.Prefixes.Add(prefix);
            listener.Start();
            var serving = Task.Run(() =>
            {
                var context = listener.GetContext();
                var body = Encoding.UTF8.GetBytes("<html><body><h1>Quartz</h1><p>ledger page</p></body></html>");
                context.Response.ContentType = "text/html";
                context.Response.OutputStream.Write(body);
                context.Response.Close();
            });
            var page = Call(new WebTools(env.Client), "fetch_page", $$"""{"url":{{Quote(prefix + "page")}},"allow_private_hosts":true,"timeout_seconds":5}""");
            serving.Wait(TimeSpan.FromSeconds(10));
            // The fetched text names the server's port, which differs run to run.
            return (page as string)?.Replace(number.ToString(), "PORT");
        };
        On("WebTools", env => new WebTools(env.Client), "agent_tools");
        On("CodeEvaluator", env => new CodeEvaluator(env.Client), "eval_code", (_, _) => """{"code":"1 + 2 * 3"}""");
        On("CodeEvaluator", env => new CodeEvaluator(env.Client), "agent_tools");

        // Claim leases need the durable store, so every probe's store is backed by a file.
        AsyncJobStore Jobs(Env env, string? db = null) =>
            new(env.Client, Req<AsyncJobsCreateRequest>($$"""{"db_path":{{Quote(db ?? Path.Combine(env.Dir("jobs"), "live.sqlite"))}} }"""));
        string Launch(AsyncJobStore store) => Field(Call(store, "launch", """{"subagent_name":"researcher","prompt":"find quartz"}"""), "job_id");
        // The job id, timestamps and claim token differ run to run; compare what is stable.
        static object? Stable(object? job) => job is null ? null : JsonSerializer.SerializeToElement(job, IshJson.Options) is var element && element.ValueKind == JsonValueKind.Object
            ? element.EnumerateObject().Where(member => member.Name is not ("job_id" or "started_at" or "completed_at" or "claim_token" or "lease_expires_at" or "claimed_at" or "updated_at"))
                .ToDictionary(member => member.Name, member => member.Value.GetRawText())
            : job;
        void Job(string method, Func<AsyncJobStore, string, string?> request) => P[$"AsyncJobStore.{method}"] = env =>
        {
            var store = env.Own(Jobs(env));
            var id = Launch(store);
            return Stable(Call(store, method, request(store, id)));
        };
        void ClaimedJob(string method, string extra = "") => P[$"AsyncJobStore.{method}"] = env =>
        {
            var store = env.Own(Jobs(env));
            var id = Launch(store);
            var claimed = Call(store, "claim", """{"worker_id":"w1","lease_seconds":60}""");
            var token = JsonSerializer.SerializeToElement(claimed, IshJson.Options).GetProperty("claim").GetProperty("token").GetString()!;
            return Stable(Call(store, method, $$"""{"job_id":{{Quote(id)}},"worker_id":"w1","claim_token":{{Quote(token)}}{{extra}} }"""));
        };
        P["AsyncJobStore.launch"] = env => Stable(Call(env.Own(Jobs(env)), "launch", """{"subagent_name":"researcher","prompt":"find quartz"}"""));
        Job("get", (_, id) => $$"""{"job_id":{{Quote(id)}} }""");
        P["AsyncJobStore.list"] = env =>
        {
            var store = env.Own(Jobs(env));
            Launch(store);
            return ((System.Collections.IEnumerable)Call(store, "list")!).Cast<object?>().Select(Stable).ToList();
        };
        Job("update", (_, id) => $$"""{"job_id":{{Quote(id)}},"message":"halfway"}""");
        Job("complete", (_, id) => $$"""{"job_id":{{Quote(id)}},"result":"found"}""");
        Job("fail", (_, id) => $$"""{"job_id":{{Quote(id)}},"error":"lost"}""");
        Job("cancel", (_, id) => $$"""{"job_id":{{Quote(id)}} }""");
        Job("claim", (_, _) => """{"worker_id":"w1","lease_seconds":60}""");
        ClaimedJob("renew", ",\"lease_seconds\":90");
        ClaimedJob("release_claim");
        ClaimedJob("complete_claimed", ",\"result\":\"found\"");
        ClaimedJob("fail_claimed", ",\"error\":\"lost\"");
        ClaimedJob("cancel_claimed");
        ClaimedJob("update_claimed", ",\"message\":\"halfway\"");
        Job("callback_result", (_, id) => $$"""{"job_id":{{Quote(id)}},"result":"found"}""");
        Job("tool_action", (_, id) => $$"""{"tool_name":"check_subagent","arguments":{"job_id":{{Quote(id)}} },"subagents":["researcher"]}""");
        P["AsyncJobStore.reconcile"] = env =>
        {
            var db = Path.Combine(env.Dir("jobs"), "jobs.sqlite");
            string id;
            using (var first = Jobs(env, db)) id = Launch(first);
            var reopened = env.Own(Jobs(env, db));
            return Stable(Call(reopened, "reconcile", $$"""{"job_id":{{Quote(id)}},"outcome":"completed","detail":"verified externally"}"""));
        };

        // ---------------- MetricsInterceptor, OTelInterceptor, McpClient, McpToolSet ----------------
        const string otelBefore = """{"request":{"event":"before_model","context":{"trace_id":"0123456789abcdef0123456789abcdef","span_id":"0123456789abcdef","entity_type":"model","entity_name":"model-x","duration_ms":7.0}}}""";
        const string otelAfter = """{"request":{"event":"after_model","context":{"trace_id":"0123456789abcdef0123456789abcdef","span_id":"0123456789abcdef","entity_type":"model","entity_name":"model-x","duration_ms":7.0}}}""";
        MetricsInterceptor Metrics(Env env)
        {
            var metrics = env.Own(new MetricsInterceptor(env.Client));
            Call(metrics, "record_call", """{"entity_type":"model","duration_ms":2.5}""");
            Call(metrics, "on_lifecycle", """{"request":{"event":"after_tool","context":{"entity_type":"tool","duration_ms":4.0}}}""");
            Call(metrics, "record_error");
            return metrics;
        }
        OTelInterceptor OTel(Env env)
        {
            var exporter = env.Own(new OTelInterceptor(env.Client, new OtelExporterCreateRequest
            {
                ServiceName = "probe", Headers = new Dictionary<string, string> { ["x-probe"] = "kept" }, ExportToMemory = true, Genai = true,
            }));
            Call(exporter, "on_lifecycle", otelBefore);
            Call(exporter, "on_lifecycle", otelAfter);
            return exporter;
        }
        McpTransportStartRequest McpStart()
        {
            var dir = AppContext.BaseDirectory;
            while (dir is not null && !File.Exists(Path.Combine(dir, "sdks", "c", "abi", "facades.json"))) dir = Path.GetDirectoryName(dir);
            return new McpTransportStartRequest { Command = ["python3", Path.Combine(dir!, "sdks", "conformance", "fixtures", "mcp_stdio_server.py")], Timeout = 5 };
        }
        McpClient Mcp(Env env) => env.Own(new McpClient(env.Client, McpStart()));
        On("MetricsInterceptor", Metrics, "on_lifecycle", (_, _) => """{"request":{"event":"tool_error","context":{}}}""");
        On("MetricsInterceptor", Metrics, "record_call", (_, _) => """{"entity_type":"tool","duration_ms":1.0}""");
        On("MetricsInterceptor", Metrics, "record_error");
        foreach (var method in new[] { "snapshot", "metrics", "call_counts", "errors_count", "total_duration_ms" }) On("MetricsInterceptor", Metrics, method);
        On("MetricsInterceptor", Metrics, "observer", (_, _) => """{"events":["after_model"],"entity_types":["model"]}""");
        On("OTelInterceptor", OTel, "on_lifecycle", (_, _) => otelAfter);
        On("OTelInterceptor", OTel, "observer", (_, _) => """{"entity_types":["model"]}""");
        foreach (var method in new[] { "exported_spans", "describe", "headers" }) On("OTelInterceptor", OTel, method);
        foreach (var method in new[] { "list_tools", "list_resources", "list_prompts" }) On("McpClient", Mcp, method);
        On("McpClient", Mcp, "call_tool", (_, _) => """{"name":"echo","arguments":{"value":3}}""");
        On("McpClient", Mcp, "read_resource", (_, _) => """{"uri":"memo://greeting"}""");
        On("McpClient", Mcp, "get_prompt", (_, _) => """{"name":"greet","arguments":{"who":"ada"}}""");
        On("McpClient", Mcp, "request", (_, _) => """{"method":"ping"}""");
        On("McpClient", Mcp, "notify", (_, _) => """{"method":"notifications/progress","params":{"token":"probe"}}""");
        P["McpClient.agent_tools"] = env => Mcp(env).AgentTools().Select(tool => tool.Name + tool.Description).ToList();
        P["McpToolSet.tools"] = env => env.Own(new McpToolSet(env.Client, McpStart())).Tools().Select(tool => tool.Name + tool.Description).ToList();

        On("ModelProviders", env => new ModelProviders(env.Client), "anthropic", (_, _) => """{"model":"claude-sonnet-4-5","max_output_tokens":256}""");
        On("ModelProviders", env => new ModelProviders(env.Client), "gemini", (_, _) => """{"model":"gemini-2.5-flash","temperature":0.5}""");
        On("ModelProviders", env => new ModelProviders(env.Client), "openai_chat", (_, _) => """{"model":"gpt-4.1-mini","retry_attempts":2}""");
        On("ModelProviders", env => new ModelProviders(env.Client), "openai_responses", (_, _) => """{"model":"gpt-4.1","store":false}""");
        On("ModelProviders", env => new ModelProviders(env.Client), "openai_compatible", (_, _) => """{"model":"llama3","base_url":"http://localhost:11434/v1"}""");
        On("ModelProviders", env => new ModelProviders(env.Client), "resolve", (_, _) => """{"model":"claude-3-5-haiku"}""");
        return P;
    }

    /// <summary>Typed client methods and a typed handle method, keyed by the operation they forward.</summary>
    private static Dictionary<string, Probe> WrapperProbes() => new()
    {
        ["id.generate"] = env => env.Client.IdGenerate(new IdGenerateRequest()),
        ["abi.schema"] = env => env.Client.AbiSchema(new AbiSchemaRequest { Operation = "context.create" }),
        ["context.create"] = env => env.Client.ContextCreate(),
        ["model.cacheable_text"] = env => env.Client.ModelCacheableText(new ModelCacheableTextRequest { Content = "hello" }),
        ["workflow.step_key"] = env => env.Client.WorkflowStepKey(new WorkflowStepKeyRequest { StepName = "s", Input = new Dictionary<string, object?> { ["a"] = 1 } }),
        ["security.sanitize"] = env => env.Client.SecuritySanitize(new SecuritySanitizeRequest { Payload = "password=hunter2" }),
        ["scratchpad.get"] = env =>
        {
            var handle = env.Own(env.Client.ScratchpadCreateHandle());
            handle.Set(new ScratchpadSetRequest { Key = "k", Value = "v" });
            return handle.Get(new ScratchpadGetRequest { Key = "k" });
        },
    };

    private sealed record SpecMethod(string Op, bool ReturnsData);

    private static Dictionary<string, SpecMethod> Spec()
    {
        var dir = AppContext.BaseDirectory;
        while (dir is not null && !File.Exists(Path.Combine(dir, "sdks", "c", "abi", "facades.json"))) dir = Path.GetDirectoryName(dir);
        Check.That(dir is not null, "sdks/c/abi/facades.json not found above the test binary");
        var spec = Check.Json(File.ReadAllText(Path.Combine(dir!, "sdks", "c", "abi", "facades.json")));
        var methods = new Dictionary<string, SpecMethod>();
        // Rust-internal operations get no public method in the generated SDKs, facade methods included.
        var internalOps = Check.Json(File.ReadAllText(Path.Combine(dir!, "sdks", "conformance", "operation_exposure.json"))).GetProperty("rust_internal")
            .EnumerateObject().Select(entry => entry.Name).ToHashSet();
        foreach (var facade in spec.GetProperty("facades").EnumerateObject())
        foreach (var method in facade.Value.GetProperty("methods").EnumerateArray().Where(m => !internalOps.Contains(m.GetProperty("op").GetString()!)))
            methods[$"{facade.Name}.{method.GetProperty("name").GetString()}"] =
                new SpecMethod(method.GetProperty("op").GetString()!, method.GetProperty("result").ValueKind != JsonValueKind.Null);
        return methods;
    }

    // Temporary files live at a path fixed per probe, so a path in a result is the same in every run.
    private static string Root(string key) => Path.Combine(Path.GetTempPath(), "ish-gen-cs-mutation", key);

    /// <summary>Child mode: runs the probes that forward `only` (all when empty) and prints their results as one line.</summary>
    public static int Child(string only)
    {
        var spec = Spec();
        var probes = Probes().Select(pair => (Key: pair.Key, Op: spec.TryGetValue(pair.Key, out var method) ? method.Op : "", Probe: pair.Value))
            .Concat(WrapperProbes().Select(pair => (Key: "Wrapper." + pair.Key, Op: pair.Key, Probe: pair.Value)));
        var results = new SortedDictionary<string, string>(StringComparer.Ordinal);
        using var client = new IshClient();
        foreach (var (key, op, probe) in probes)
        {
            if (only.Length > 0 && op != only) continue;
            var root = Root(key);
            if (Directory.Exists(root)) Directory.Delete(root, true);
            Directory.CreateDirectory(root);
            try
            {
                using var env = new Env(client, root);
                results[key] = JsonSerializer.Serialize(probe(env), IshJson.Options);
            }
            catch (Exception error)
            {
                results[key] = "ERROR: " + error.Message;
            }
            finally
            {
                try { Directory.Delete(root, true); }
                catch (IOException) { }
            }
        }
        Console.WriteLine("SNAPSHOT:" + JsonSerializer.Serialize(results));
        return 0;
    }

    private static Dictionary<string, string> RunChild(string mutate)
    {
        var start = new ProcessStartInfo(Environment.ProcessPath!) { RedirectStandardOutput = true, RedirectStandardError = true, StandardOutputEncoding = Encoding.UTF8 };
        start.ArgumentList.Add(typeof(MutationTests).Assembly.Location);
        start.Environment["ISH_MUTATION_CHILD"] = mutate;
        start.Environment["ISH_ABI_MUTATE"] = mutate;
        using var process = Process.Start(start)!;
        var stderr = process.StandardError.ReadToEndAsync();
        var stdout = process.StandardOutput.ReadToEnd();
        process.WaitForExit();
        var line = stdout.Split('\n').LastOrDefault(text => text.StartsWith("SNAPSHOT:", StringComparison.Ordinal));
        Check.That(process.ExitCode == 0 && line is not null, $"mutation child failed ({process.ExitCode}): {stdout}\n{stderr.Result}");
        return JsonSerializer.Deserialize<Dictionary<string, string>>(line!["SNAPSHOT:".Length..])!;
    }

    [Test]
    public static void ProbesCoverEveryFacadeSpecMethod()
    {
        var spec = Spec();
        var probes = Probes();
        var missing = spec.Keys.Except(probes.Keys).Order().ToList();
        var unknown = probes.Keys.Except(spec.Keys).Order().ToList();
        Check.That(missing.Count == 0, $"facade methods with no mutation probe: {string.Join(", ", missing)}");
        Check.That(unknown.Count == 0, $"probes that are not methods in sdks/c/abi/facades.json: {string.Join(", ", unknown)}");
        foreach (var key in spec.Keys)
        {
            var parts = key.Split('.');
            var type = typeof(IshClient).Assembly.GetType($"Ish.Harness.{parts[0]}");
            Check.That(type?.GetMethods().Any(m => m.Name == SmokeTests.Pascal(parts[1])) == true, $"generated facade method missing for {key}");
        }
    }

    /// <summary>Poisoning one operation's Rust answer must change the result of every method that returns Rust data.</summary>
    [Test]
    public static void ResultsChangeWhenRustMutatesTheAnswer()
    {
        var spec = Spec();
        var methods = spec.ToDictionary(pair => pair.Key, pair => pair.Value);
        foreach (var op in WrapperProbes().Keys) methods["Wrapper." + op] = new SpecMethod(op, true);
        var baseline = RunChild("");
        var again = RunChild("");
        var failing = baseline.Where(pair => pair.Value.StartsWith("ERROR:", StringComparison.Ordinal)).Select(pair => $"{pair.Key}: {pair.Value}").ToList();
        Check.That(failing.Count == 0, "probes fail unmutated:\n  " + string.Join("\n  ", failing));
        Check.That(baseline.Count == methods.Count, $"child ran {baseline.Count} of {methods.Count} probes");
        var unstable = baseline.Keys.Where(key => baseline[key] != again[key]).Order().ToList();

        var mutated = new ConcurrentDictionary<string, string>();
        Parallel.ForEach(methods.Values.Select(method => method.Op).Distinct(), new ParallelOptions { MaxDegreeOfParallelism = 6 }, op =>
        {
            foreach (var (key, value) in RunChild(op)) mutated[key] = value;
        });
        int killed = 0, killedByError = 0, acknowledgements = 0;
        var survivors = new List<string>();
        foreach (var (key, method) in methods.OrderBy(pair => pair.Key, StringComparer.Ordinal))
        {
            // A baseline that differs run to run (ids, timestamps) cannot be compared whole: the mutation must then show
            // in a value that is stable across both baselines, or carry Rust's poison marker.
            var changed = unstable.Contains(key)
                ? mutated[key].StartsWith("ERROR:", StringComparison.Ordinal) || mutated[key].Contains("~MUTATED") || StableLeafChanged(baseline[key], again[key], mutated[key])
                : mutated[key] != baseline[key];
            if (changed)
            {
                killed++;
                if (mutated[key].StartsWith("ERROR:", StringComparison.Ordinal)) killedByError++;
            }
            else if (!method.ReturnsData) acknowledgements++;
            else survivors.Add($"{key} (ISH_ABI_MUTATE={method.Op}): {baseline[key][..Math.Min(80, baseline[key].Length)]}");
        }
        Console.WriteLine($"      mutation: {methods.Count} methods, {killed} changed ({killedByError} by a decode error), " +
                          $"{acknowledgements} acknowledgements (spec result is null), {unstable.Count} with a nondeterministic baseline" +
                          (unstable.Count > 0 ? $" (compared on stable values or the poison marker): {string.Join(", ", unstable)}" : ""));
        Check.That(survivors.Count == 0, "results did not change under mutation:\n  " + string.Join("\n  ", survivors));
    }

    private static Dictionary<string, string> Leaves(string json)
    {
        var leaves = new Dictionary<string, string>();
        void Walk(JsonElement value, string path)
        {
            switch (value.ValueKind)
            {
                case JsonValueKind.Object:
                    foreach (var member in value.EnumerateObject()) Walk(member.Value, $"{path}/{member.Name}");
                    break;
                case JsonValueKind.Array:
                    var index = 0;
                    foreach (var item in value.EnumerateArray()) Walk(item, $"{path}/{index++}");
                    break;
                default:
                    leaves[path] = value.GetRawText();
                    break;
            }
        }
        Walk(Check.Json(json), "");
        return leaves;
    }

    private static bool StableLeafChanged(string baseline, string again, string mutated)
    {
        var (first, second, poisoned) = (Leaves(baseline), Leaves(again), Leaves(mutated));
        return first.Any(leaf => second.TryGetValue(leaf.Key, out var same) && same == leaf.Value
                                 && (!poisoned.TryGetValue(leaf.Key, out var now) || now != leaf.Value));
    }
}
