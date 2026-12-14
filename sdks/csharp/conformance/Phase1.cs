// run_case, part 1 (main.rs lines 2241-3206): the early-return kinds, then history, model, stores, handles, tools and the
// base agent request, up to the per-kind probes.
using System.Text.Json.Nodes;
using Ish.Harness;

namespace Ish.Harness.Conformance;

public static partial class Runner
{
    /// <summary>`expr?` on an ish_harness::Error inside run_case: the SDK error becomes the InvokeError run_case returns.</summary>
    private static T Phase1Sdk<T>(Func<T> call)
    {
        try
        {
            return call();
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
    }

    /// <summary>`v.as_array().cloned().unwrap_or_default()`.</summary>
    private static List<JsonNode?> Phase1Items(JsonNode? value) =>
        Js.AsArray(value)?.Select(item => item?.DeepClone()).ToList() ?? new List<JsonNode?>();

    public static void Phase1(Ctx c)
    {
        if (c.Kind == "duplicate_tool_names")
        {
            var req = Js.Obj(
                ("agent_name", "agent"),
                ("model", Js.Obj(
                    ("provider", Js.Str(Js.At(c.TestCase, "provider")) ?? "openai_chat"),
                    ("name", Js.Str(Js.At(c.TestCase, "root_model")) ?? "gpt-4.1"),
                    ("base_url", c.MockUrl),
                    ("api_key", "conformance-test-key"))),
                ("tools", Js.Arr(
                    Js.Obj(("name", "duplicate_lookup"), ("description", ""), ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj())))),
                    Js.Obj(("name", "duplicate_lookup"), ("description", ""), ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj())))))),
                ("user_prompt", "Probe duplicate tool names."));
            if (Js.At(c.TestCase, "temperature") is { } temp)
            {
                ((JsonObject)req["model"]!)["temperature"] = temp.DeepClone();
            }
            var st = new AgentCallbackState(c.Kind, new JsonObject());
            string? errMsg;
            try
            {
                CallAgent(req, false, false, false, false, st);
                errMsg = null;
            }
            catch (InvokeError err)
            {
                errMsg = err.Message;
            }
            var abi = Host.Invoke("abi.schema", Js.Obj());
            throw new Return(Js.Obj(
                ("content", null),
                ("stream_summary", null),
                ("error", errMsg is not null),
                ("error_message", errMsg),
                ("events", Js.Arr()),
                ("tool_arguments", Js.Arr()),
                ("tool_calls", 0),
                ("abi", abi)));
        }

        if (c.Kind == "http_server_socket")
        {
            var results = HttpServerSocketResults(c.TestCase);
            throw new Return(Js.Obj(
                ("content", null),
                ("stream_summary", null),
                ("error", false),
                ("events", Js.Arr()),
                ("tool_arguments", Js.Arr()),
                ("tool_calls", 0),
                ("http_socket_results", results),
                ("abi", Host.Invoke("abi.schema", Js.Obj()))));
        }

        if (c.Kind == "http_server_host_decisions")
        {
            // Rust owns the HTTP server decisions hosts used to make: bind defaults and the stable
            // error codes. The socket facts are the http_server_socket case.
            var bind = Host.Invoke(
                "server.validate_bind",
                Js.Obj(("host", "0.0.0.0"), ("has_auth_token", true), ("port", 0), ("max_body_bytes", 0),
                    ("webhook_url", ""), ("public_base_url", ""), ("handler_timeout_ms", 1500)));
            var bindDefaults = Host.Invoke("server.validate_bind", Js.Obj());
            var negativeTimeout =
                InvokeFailed("server.validate_bind", Js.Obj(("handler_timeout_ms", -1)));
            var missingTool = InvokeFailed(
                "agent.run",
                Js.Obj(("user_prompt", "x"), ("tools", Js.Arr(Js.Obj(("name", "lookup")))), ("registered_tools", Js.Arr())));
            var mcpServer = Phase1Sdk(() => McpServer.Create(
                Host.Client(),
                Host.Typed<McpServerCreateRequest>(Js.Obj(("server_name", ""), ("server_version", "")))));
            var mcpResponse = Phase1Sdk(() => mcpServer.Handle(
                Host.Typed<McpServerHandleRequest>(Js.Obj(("request", Js.Obj(("jsonrpc", "2.0"), ("id", 1), ("method", "initialize"),
                    ("params", Js.Obj(("protocolVersion", "2024-11-05"))))))),
                new Dictionary<string, ToolHandler>()));
            var mcpInfo = Js.Obj(("response", mcpResponse is null
                ? null
                : new JsonObject(mcpResponse.Select(kv => KeyValuePair.Create(kv.Key, Js.FromEl(kv.Value))))));
            Phase1Sdk(() =>
            {
                mcpServer.Close();
                return 0;
            });
            var results = Js.Obj(
                ("bind_resolved", bind),
                ("bind_defaults", bindDefaults),
                ("bind_negative_handler_timeout_rejected", negativeTimeout is not null),
                ("missing_tool_code", missingTool),
                ("mcp_default_identity", Js.Get(mcpInfo, "response", "result", "serverInfo", "name")));
            var abi = Host.Invoke("abi.schema", Js.Obj());
            throw new Return(Js.Obj(
                ("content", null),
                ("stream_summary", null),
                ("error", false),
                ("events", Js.Arr()),
                ("tool_arguments", Js.Arr()),
                ("tool_calls", 0),
                ("http_server_policy_results", results),
                ("abi", abi)));
        }

        // Build history
        if (c.Kind is "context_compaction" or "context_compaction_boundary" or "context_compaction_window")
        {
            var h = new List<JsonNode?>
            {
                Js.Obj(("role", "system"), ("content", "System instruction anchor")),
                Js.Obj(("role", "user"), ("content", "Turn 1: Root objective")),
            };
            if (c.Kind is "context_compaction" or "context_compaction_window")
            {
                var turns = Js.U64(Js.At(c.TestCase, "history_turns")) ?? 0;
                for (ulong idx = 0; idx < turns; idx++)
                {
                    h.Add(Js.Obj(("role", "assistant"), ("content", $"Step {idx} completed")));
                    h.Add(Js.Obj(("role", "tool"), ("name", "read_doc"), ("content", $"Document snippet {idx}")));
                }
                h.Add(Js.Obj(("role", "user"), ("content", "Turn 22: What is the current summary?")));
            }
            else
            {
                h.Add(Js.Obj(("role", "assistant"), ("content", "Prior step")));
                h.Add(Js.Obj(("role", "tool"), ("name", "read_doc"), ("content", "Prior observation")));
            }
            c.History = h;
        }
        else
        {
            c.History = null;
        }
        if (c.Kind is "observation_tombstone" or "nano_preset")
        {
            c.History = new List<JsonNode?>
            {
                Js.Obj(("role", "tool"), ("name", "heavy_query"), ("content", $"old-result:{new string('x', 120)}")),
                Js.Obj(("role", "assistant"), ("content", "Next query")),
                Js.Obj(("role", "tool"), ("name", "heavy_query"), ("content", $"latest-result:{new string('y', 120)}")),
            };
        }

        // Build model object
        c.IsHostModel = c.Kind == "host_model_callback";
        if (c.IsHostModel)
        {
            c.ModelValue = Js.Obj(("temperature", 0.25));
        }
        else if (c.Kind == "model_providers_facade")
        {
            // The run's model is what the ModelProviders facade builds: model.config's `config`, unchanged.
            c.ModelValue = Js.Clone(Js.At(Host.Invoke(
                "model.config",
                Js.Obj(
                    ("provider", "openai_chat"), ("model", "gpt-4.1"), ("base_url", c.MockUrl),
                    ("api_key", "conformance-test-key"), ("temperature", Js.At(c.TestCase, "temperature")))), "config"));
        }
        else if (Js.Bool(Js.At(c.TestCase, "model_by_name")) == true)
        {
            // A model given by name (the schema's string shorthand): Rust resolves the endpoint and key from the environment.
            c.ModelValue = JsonValue.Create(Js.Str(Js.At(c.TestCase, "root_model")) ?? "gpt-4.1");
        }
        else if (Js.AsArray(Js.At(c.TestCase, "providers")) is { } providers)
        {
            var mapped = providers
                .Select(p => (JsonNode?)NormalizeProviderEntry(p, c.MockUrl))
                .ToList();
            c.ModelValue = Js.Obj(("providers", Js.ArrOf(mapped)));
        }
        else
        {
            var m = Js.AsObject(Js.At(c.TestCase, "model_options"))?.DeepClone() as JsonObject ?? new JsonObject();
            m["provider"] = JsonValue.Create(Js.Str(Js.At(c.TestCase, "provider")) ?? "openai_chat");
            m["name"] = JsonValue.Create(Js.Str(Js.At(c.TestCase, "root_model")) ?? "gpt-4.1");
            m["base_url"] = JsonValue.Create(c.MockUrl);
            m["api_key"] = JsonValue.Create("conformance-test-key");
            if (c.Kind != "model_decisions_api")
            {
                if (Js.At(c.TestCase, "retry_attempts") is { } ra)
                {
                    m["retry_attempts"] = ra.DeepClone();
                }
            }
            if (Js.At(c.TestCase, "temperature") is { } temp)
            {
                m["temperature"] = temp.DeepClone();
            }
            c.ModelValue = m;
        }

        // ContextStore setup (shared or implicit)
        c.SharedContextHandle = null;
        if (c.Kind is "portable_subagent_nested" or "portable_subagent_depth" or "context_result_publication" or "implicit_context")
        {
            var h = Js.Str(Js.At(Host.Invoke("context.create", Js.Obj()), "handle")) ?? "";
            c.OwnedHandles.Add(h);
            if (c.Kind != "implicit_context")
            {
                if (Js.AsObject(Js.At(c.TestCase, "initial_source_data")) is { } initial)
                {
                    foreach (var (k, v) in initial)
                    {
                        Host.Invoke("context.set", Js.Obj(("handle", h), ("key", k), ("value", v)));
                    }
                }
            }
            c.SharedContextHandle = h;
        }

        // Trace store / Checkpoint store
        c.StorageConnectorTest = Js.Bool(Js.At(c.TestCase, "storage_connector_test")) ?? false;
        c.AgentTraceConnector = c.StorageConnectorTest ? new MemoryConnector() : null;
        // The store a host connector backs; it lives as long as the case so Drop never closes it early.
        c.ConnectorStores = new List<PersistenceStore>();
        if (c.Kind == "agent_trace_context")
        {
            string h;
            if (c.AgentTraceConnector is { } connector)
            {
                var store = Phase1Sdk(() => Host.Client().OpenPersistenceConnector(
                    Host.Typed<PersistenceOpenConnectorRequest>(Js.Obj(("mode", "Memory"), ("capacity", 128), ("overflow_policy", "Reject"))),
                    connector.Handler(),
                    null));
                var storeHandle = Phase1Sdk(() => store.HandleId());
                c.ConnectorStores.Add(store);
                h = storeHandle;
            }
            else
            {
                h = Js.Str(Js.At(Host.Invoke("persistence.create", Js.Obj(("mode", "Memory"))), "handle")) ?? "";
            }
            c.OwnedHandles.Add(h);
            c.AgentTraceHandle = h;
        }
        else
        {
            c.AgentTraceHandle = null;
        }

        c.NeedsCheckpoint = c.Kind is "agent_checkpoint" or "agent_checkpoint_stream"
            || (Js.Bool(Js.At(c.TestCase, "agent_checkpoint_reconcile")) ?? false);
        if (c.NeedsCheckpoint)
        {
            var cpDir = UniqueTempDir("ish-conformance-checkpoint-store-");
            var dbPath = Path.Combine(cpDir, "runner-checkpoint.sqlite");
            c.TempGuards.Add(new TempDirGuard(cpDir));
            var h = Js.Str(Js.At(Host.Invoke(
                "persistence.create",
                Js.Obj(("path", dbPath), ("mode", "DiskSync"))), "handle")) ?? "";
            c.OwnedHandles.Add(h);
            c.CheckpointHandle = h;
        }
        else
        {
            c.CheckpointHandle = null;
        }

        if (c.Kind == "plan_agent_tool")
        {
            var h = Js.Str(Js.At(Host.Invoke("plan.create", Js.Obj()), "handle")) ?? "";
            c.OwnedHandles.Add(h);
            c.PlanningHandle = h;
        }
        else
        {
            c.PlanningHandle = null;
        }

        // Memory store
        if (Js.Bool(Js.At(c.TestCase, "durable_memory")) ?? false)
        {
            var directory = Path.Combine(Path.GetTempPath(), $"ish-conformance-memory-db-{Guid.NewGuid():D}");
            try
            {
                Directory.CreateDirectory(directory);
            }
            catch (Exception error)
            {
                throw new InvalidOperationException("create durable memory database directory", error);
            }
            c.TempGuards.Add(new TempDirGuard(directory));
            var handle = Js.Str(Js.At(Host.Invoke(
                "persistence.create",
                Js.Obj(("path", Path.Combine(directory, "memory.sqlite3")), ("mode", "DiskSync"))), "handle")) ?? "";
            c.OwnedHandles.Add(handle);
            c.DurableMemoryPersistenceHandle = handle;
        }
        else
        {
            c.DurableMemoryPersistenceHandle = null;
        }
        if (Js.Bool(Js.At(c.TestCase, "memory_store")) ?? false)
        {
            var memoryArgs = Js.Obj(("default_scope", "team"));
            if (c.DurableMemoryPersistenceHandle is { } persistenceHandle)
            {
                memoryArgs["persistence_handle"] = JsonValue.Create(persistenceHandle);
                memoryArgs["namespace"] = JsonValue.Create("conformance-memory-user-a");
            }
            var h = Js.Str(Js.At(Host.Invoke("memory.create", memoryArgs), "handle")) ?? "";
            c.OwnedHandles.Add(h);
            Host.Invoke(
                "memory.store",
                Js.Obj(("handle", h), ("key", "default-note"), ("content", "Remember the shared API.")));
            Host.Invoke(
                "memory.store",
                Js.Obj(("handle", h), ("key", "invoice"), ("content", "Quartz ledger invoice INV-42."), ("scope", "project")));
            Host.Invoke(
                "memory.store",
                Js.Obj(("handle", h), ("key", "empty-scope-note"), ("content", "A deliberate empty scope."), ("scope", "")));
            c.PortableMemoryHandle = h;
        }
        else
        {
            c.PortableMemoryHandle = null;
        }

        // SkillCatalog
        if (c.Kind is "skill_tool_activation" or "skill_tool_roundtrip" or "skill_bundle_tool_activation")
        {
            var h = Js.Str(Js.At(Host.Invoke("skills.create", Js.Obj()), "handle")) ?? "";
            c.OwnedHandles.Add(h);
            Host.Invoke(
                "skills.register",
                Js.Obj(
                    ("handle", h),
                    ("name", "incident-review"),
                    ("description", "Review incident evidence"),
                    ("content", "Use the timestamped source notes.")));
            if (c.Kind == "skill_tool_roundtrip")
            {
                var root = UniqueTempDir("ish-conformance-agent-skill-");
                var skillDir = Path.Combine(root, "field-guide");
                var refDir = Path.Combine(skillDir, "references");
                Directory.CreateDirectory(refDir);
                File.WriteAllText(
                    Path.Combine(skillDir, "SKILL.md"),
                    "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n");
                File.WriteAllText(Path.Combine(refDir, "trace.md"), "trace-id: span-7\n");
                Host.Invoke(
                    "skills.add_search_path",
                    Js.Obj(("handle", h), ("path", root)));
                c.TempGuards.Add(new TempDirGuard(root));
            }
            c.SkillCatalogHandle = h;
        }
        else
        {
            c.SkillCatalogHandle = null;
        }

        // Security / ObjectTable / BlobTable handles attached to Agent
        if (c.Kind == "secret_masker_attachment")
        {
            var h = Js.Str(Js.At(Host.Invoke(
                "security.masker.create",
                Js.Obj(("known_secrets", Js.Arr("private-token-456")))), "handle")) ?? "";
            c.OwnedHandles.Add(h);
            c.AttachedSecretMaskerHandle = h;
        }
        else
        {
            c.AttachedSecretMaskerHandle = null;
        }

        if (c.Kind == "data_policy_handle_attachment")
        {
            var h = Js.Str(Js.At(Host.Invoke(
                "data_policy.create",
                Js.Obj(("mask_secrets", true), ("mask_pii", true))), "handle")) ?? "";
            c.OwnedHandles.Add(h);
            c.AttachedDataPolicyHandle = h;
        }
        else
        {
            c.AttachedDataPolicyHandle = null;
        }

        if (c.Kind is "object_table_handle_resolution" or "object_table_binary_reference_resolution")
        {
            var h = Js.Str(Js.At(Host.Invoke("data.object.create", Js.Obj()), "handle")) ?? "";
            c.OwnedHandles.Add(h);
            var storePayload = Js.Obj(("handle", h));
            if (Js.At(c.TestCase, "object_table_payload_bytes") is { } bytes)
            {
                storePayload["bytes"] = bytes.DeepClone();
            }
            else
            {
                storePayload["text"] = Js.Clone(Js.At(c.TestCase, "object_table_payload"));
            }
            var reference = Js.Str(Js.At(Host.Invoke("data.object.store", storePayload), "reference")) ?? "";
            if (reference != Js.Str(Js.At(c.TestCase, "object_table_reference")))
            {
                throw new InvokeError($"object table reference mismatch: {reference}");
            }
            c.AttachedObjectTableHandle = h;
        }
        else
        {
            c.AttachedObjectTableHandle = null;
        }

        c.BlobTableHandle = null;
        if (c.Kind == "blob_table_reference_resolution")
        {
            var dir = Js.Clone(Js.At(c.TestCase, "storage_path"));
            var h = Js.Str(Js.At(Host.Invoke(
                "data.blob.create",
                dir is null
                    ? Js.Obj()
                    : Js.Obj(("directory", dir))), "handle")) ?? "";
            c.OwnedHandles.Add(h);
            var storePayload = Js.Obj(("handle", h));
            if (Js.At(c.TestCase, "blob_payload_bytes") is { } bytes)
            {
                storePayload["bytes"] = bytes.DeepClone();
            }
            else
            {
                storePayload["text"] = Js.Clone(Js.At(c.TestCase, "blob_payload"));
            }
            var reference = Js.Str(Js.At(Host.Invoke("data.blob.store", storePayload), "reference")) ?? "";
            if (reference != Js.Str(Js.At(c.TestCase, "blob_reference")))
            {
                throw new InvokeError($"blob table reference mismatch: {reference}");
            }
            c.BlobTableHandle = h;
        }
        else if (c.Kind == "auto_virtualize_large_tool_output")
        {
            var h = Js.Str(Js.At(Host.Invoke("data.blob.create", Js.Obj()), "handle")) ?? "";
            c.OwnedHandles.Add(h);
            c.BlobTableHandle = h;
        }

        // Tools list
        c.ConfiguredTools = new List<JsonNode?>();
        c.ToolFlags = Js.AsObject(Js.At(c.TestCase, "tool_flags"))?.DeepClone() as JsonObject ?? new JsonObject();

        if (c.Kind == "skill_bundle_tool_activation")
        {
            var scH = c.SkillCatalogHandle ?? throw new InvalidOperationException("called `Option::unwrap()` on a `None` value");
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "review_document"),
                ("description", "Review a case document."),
                ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj(("case_id", Js.Obj(("type", "string"))))), ("required", Js.Arr("case_id")))),
                ("requires_skill", "incident-review"),
                ("skill_catalog_handle", scH)));
        }
        if (c.Kind == "host_model_callback")
        {
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "lookup"),
                ("description", "Look up a host model callback fixture."),
                ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj(("key", Js.Obj(("type", "string"))))), ("required", Js.Arr("key"))))));
        }
        if (c.Kind == "speculative_prefetch")
        {
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "read_metrics"),
                ("description", "Read system metrics"),
                ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj()))),
                ("read_only", true)));
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "write_metrics"),
                ("description", "Write system metrics"),
                ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj()))),
                ("read_only", false)));
        }
        if (c.Kind == "tool_metadata_batch")
        {
            foreach (var name in new[] { "metadata_a", "metadata_b" })
            {
                var def = Js.Obj(
                    ("name", name),
                    ("description", "Observe tool metadata scheduling."),
                    ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj(("value", Js.Obj(("type", "string"))))), ("required", Js.Arr("value")))));
                var m = def;
                foreach (var (k, v) in c.ToolFlags)
                {
                    m[k] = Js.Clone(v);
                }
                c.ConfiguredTools.Add(def);
            }
        }
        if (c.Kind == "portable_subagent_tool_allowlist")
        {
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "echo"),
                ("description", "Echo the supplied value"),
                ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj(("value", Js.Obj(("type", "string"))))), ("required", Js.Arr("value"))))));
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "flaky_query"),
                ("description", "Look up a record."),
                ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj(("query", Js.Obj(("type", "string"))))), ("required", Js.Arr("query"))))));
        }
        if (c.Kind is "auto_virtualize_large_tool_output" or "context_offload_tool_output")
        {
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "large_output"),
                ("description", "Return a long record body."),
                ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj(("value", Js.Obj(("type", "string"))))), ("required", Js.Arr("value"))))));
        }
        if (c.Kind is "tool_array_strategies" or "tool_array_zip_unequal" or "tool_array_empty")
        {
            string[] strategies = c.Kind == "tool_array_strategies"
                ? new[] { "zip", "cartesian_product" }
                : new[] { "zip" };
            foreach (var strategy in strategies)
            {
                c.ConfiguredTools.Add(Js.Obj(
                    ("name", strategy == "zip" ? "zip_pairs" : "cartesian_pairs"),
                    ("description", strategy == "zip" ? "Pair corresponding entries." : "Pair every left and right entry."),
                    ("parameters", Js.Obj(
                        ("type", "object"),
                        ("properties", Js.Obj(
                            ("left", Js.Obj(("type", "array"), ("items", Js.Obj(("type", "string"))))),
                            ("right", Js.Obj(("type", "array"), ("items", Js.Obj(("type", "string"))))))),
                        ("required", Js.Arr("left", "right")))),
                    ("unfoldable", true),
                    ("unfold_strategy", strategy)));
            }
        }
        if (c.Kind == "tool_array_invalid_strategy")
        {
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "invalid_pairs"),
                ("description", "Pair arrays with an invalid strategy."),
                ("parameters", Js.Obj(
                    ("type", "object"),
                    ("properties", Js.Obj(
                        ("left", Js.Obj(("type", "array"), ("items", Js.Obj(("type", "string"))))),
                        ("right", Js.Obj(("type", "array"), ("items", Js.Obj(("type", "string"))))))),
                    ("required", Js.Arr("left", "right")))),
                ("unfoldable", true),
                ("unfold_strategy", "invalid")));
        }
        if (c.Kind == "tool_errors")
        {
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "failing_lookup"),
                ("description", "Look up a record; this one always fails."),
                ("parameters", Js.Obj(
                    ("type", "object"),
                    ("properties", Js.Obj(("value", Js.Obj(("type", "string"))))),
                    ("required", Js.Arr("value"))))));
        }
        if (c.Kind is "tool_array_fanout" or "tool_array_fanout_limit")
        {
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "batch_lookup"),
                ("description", "Look up each supplied record."),
                ("parameters", Js.Obj(
                    ("type", "object"),
                    ("properties", Js.Obj(("items", Js.Obj(("type", "array"), ("items", Js.Obj(("type", "string"))))))),
                    ("required", Js.Arr("items")))),
                ("unfoldable", true)));
        }
        if (c.Kind == "circuit_breaker")
        {
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "flaky_query"),
                ("description", "Look up a record."),
                ("parameters", Js.Obj(
                    ("type", "object"),
                    ("properties", Js.Obj(("query", Js.Obj(("type", "string"))))),
                    ("required", Js.Arr("query"))))));
        }
        else if (c.Kind is "tool_lifecycle"
            or "tool_input_guardrail"
            or "tool_input_guardrail_denied_command"
            or "tool_output_guardrail"
            or "literal_argument_sanitization"
            or "data_policy_handle_attachment"
            or "object_table_handle_resolution"
            or "object_table_binary_reference_resolution"
            or "blob_table_reference_resolution"
            or "known_secret_masking"
            or "secret_masker_attachment"
            or "sovereign_secret_masking"
            or "provider_tool_call"
            or "source_register_resolution"
            or "context_result_publication"
            or "approved_action_tool")
        {
            var props = Js.Obj(("value", Js.Obj(("type", "string"))));
            if (c.Kind == "source_register_resolution")
            {
                props["worker_id"] = Js.Obj(("type", "integer"));
            }
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "echo"),
                ("description", c.Kind == "approved_action_tool" ? "Execute an approved action." : "Echo the supplied value"),
                ("parameters", Js.Obj(
                    ("type", "object"),
                    ("properties", props),
                    ("required", Js.Arr("value")))),
                ("raw_handles", c.Kind == "source_register_resolution"),
                ("requires_approval", c.Kind == "approved_action_tool")));
        }

        if (c.PortableMemoryHandle is { } memH)
        {
            var t = Phase1Items(Js.At(Host.Invoke("memory.agent_tools", Js.Obj(("handle", memH))), "tools"));
            c.ConfiguredTools.AddRange(t);
        }
        if (c.PlanningHandle is { } planH)
        {
            var t = Phase1Items(Js.At(Host.Invoke("plan.agent_tools", Js.Obj(("handle", planH))), "tools"));
            c.ConfiguredTools.AddRange(t);
        }
        if (c.SkillCatalogHandle is { } scHandle)
        {
            var st = Phase1Items(Js.At(Host.Invoke(
                "skills.agent_tools",
                Js.Obj(("handle", scHandle), ("max_active", 1))), "tools"));
            if (c.Kind == "host_subagent_callback")
            {
                c.ConfiguredTools.RemoveAll(t => Js.Str(Js.At(t, "name")) == "task");
            }
            // Prepend skills tools before configured_tools (matches TS line 1186)
            st.AddRange(c.ConfiguredTools);
            c.ConfiguredTools = st;
        }
        if (c.Kind == "host_subagent_callback")
        {
            c.ConfiguredTools.RemoveAll(t => Js.Str(Js.At(t, "name")) == "task");
            var parameters = Js.Clone(Js.At(Host.Invoke(
                "subagent.task.schema",
                Js.Obj(("subagents", Js.Obj(("reviewer", "Review source evidence"))))), "parameters"));
            c.ConfiguredTools.Add(Js.Obj(
                ("name", "task"),
                ("description", "Delegate a task to a specialized autonomous subagent ('reviewer'). Provide subagent_name and prompt."),
                ("parameters", parameters),
                ("return_direct", true)));
        }

        c.AgentName = Js.Str(Js.At(c.TestCase, "agent_name")) ?? "agent";

        if (c.SharedContextHandle is { } ctxH)
        {
            var ctxTools = Phase1Items(Js.At(Host.Invoke(
                "context.agent_tools",
                Js.Obj(("handle", ctxH), ("agent_name", c.AgentName))), "tools"));
            var ctxNames = new SortedSet<string>(
                ctxTools.Select(t => Js.Str(Js.At(t, "name"))).Where(n => n is not null).Select(n => n!),
                StringComparer.Ordinal);
            c.ConfiguredTools.RemoveAll(t => Js.Str(Js.At(t, "name")) is { } n && ctxNames.Contains(n));
            c.ConfiguredTools.AddRange(ctxTools);
        }

        // Build instructions / system_prompt
        c.OmitSys = Js.Bool(Js.At(c.TestCase, "omit_system_prompt")) ?? false;
        c.BaseParts = new List<string>();
        if (!c.OmitSys)
        {
            c.BaseParts.Add("Follow the user instruction exactly.");
            if (c.PortableMemoryHandle is { } memH2)
            {
                var block = Js.Str(Js.At(Host.Invoke("memory.prompt", Js.Obj(("handle", memH2))), "prompt_block")) ?? "";
                if (block.Length != 0)
                {
                    c.BaseParts.Add(block);
                }
            }
        }
        c.BaseInstructions = c.OmitSys ? "" : string.Join("\n\n", c.BaseParts);
        if (c.SkillCatalogHandle is { } scH2)
        {
            var scPrompt = Js.Str(Js.At(Host.Invoke("skills.prompt", Js.Obj(("handle", scH2))), "prompt")) ?? "";
            if (scPrompt.Length != 0
                && !c.BaseInstructions.Contains("### Available Skills (Progressive Disclosure)", StringComparison.Ordinal))
            {
                if (c.BaseInstructions.Length == 0)
                {
                    c.BaseInstructions = scPrompt;
                }
                else
                {
                    c.BaseInstructions = $"{c.BaseInstructions}\n\n{scPrompt}";
                }
            }
        }

        c.RustSubagents = BuildSubagentsJson(c.TestCase, c.MockUrl);
        c.PromptSubagents = c.RustSubagents
            .Select(s => (
                Js.Str(Js.At(s, "name")) ?? "",
                Js.Str(Js.At(s, "description")) ?? ""))
            .ToList();
        if (c.Kind == "host_subagent_callback")
        {
            c.PromptSubagents.Add(("reviewer", "Review source evidence"));
        }

        if (c.SharedContextHandle is { } ctxH2)
        {
            var cp = Js.Str(Js.At(Host.Invoke("context.prompt", Js.Obj(("handle", ctxH2))), "prompt")) ?? "";
            c.ContextBlock = cp.Length == 0 ? null : cp;
        }
        else
        {
            c.ContextBlock = null;
        }

        if (c.SharedContextHandle is null && c.PromptSubagents.Count == 0)
        {
            c.SystemPrompt = c.OmitSys && c.SkillCatalogHandle is null ? null : c.BaseInstructions;
        }
        else
        {
            c.SystemPrompt = AssembleAgentPrompt(
                c.BaseInstructions,
                c.PromptSubagents,
                c.ContextBlock);
        }

        // Build base agent request object
        c.AgentReq = new JsonObject();
        c.AgentReq["agent_name"] = JsonValue.Create(c.AgentName);
        c.AgentReq["model"] = Js.Node(c.ModelValue);
        if (c.SystemPrompt is { } sp)
        {
            c.AgentReq["system_prompt"] = JsonValue.Create(sp);
        }
        c.AgentReq["user_prompt"] = JsonValue.Create(Js.Str(Js.At(c.TestCase, "user_prompt")) ?? "Return the expected response.");
        if (c.ConfiguredTools.Count != 0)
        {
            c.AgentReq["tools"] = Js.ArrOf(c.ConfiguredTools);
        }
        if (c.History is { } history)
        {
            c.AgentReq["history"] = new JsonArray(history.Select(item => item?.DeepClone()).ToArray());
        }
        if (c.Kind == "speculative_prefetch")
        {
            c.AgentReq["speculative_draft_model"] = Js.Obj(
                ("provider", "openai_chat"),
                ("name", "draft-model"),
                ("base_url", c.MockUrl),
                ("api_key", "conformance-test-key"),
                ("retry_attempts", 0),
                ("temperature", 0));
            c.AgentReq["speculative_gate"] = JsonValue.Create("read_only");
        }
        if (c.AttachedSecretMaskerHandle is { } h1)
        {
            c.AgentReq["secret_masker_handle"] = JsonValue.Create(h1);
        }
        if (c.AttachedDataPolicyHandle is { } h2)
        {
            c.AgentReq["data_policy_handle"] = JsonValue.Create(h2);
        }
        if (c.AttachedObjectTableHandle is { } h3)
        {
            c.AgentReq["object_table_handle"] = JsonValue.Create(h3);
        }
        if (c.BlobTableHandle is { } h4)
        {
            c.AgentReq["blob_table_handle"] = JsonValue.Create(h4);
        }
        if (c.SharedContextHandle is { } h5)
        {
            c.AgentReq["context_handle"] = JsonValue.Create(h5);
        }
        if (c.SkillCatalogHandle is { } h6)
        {
            c.AgentReq["skill_catalog_handle"] = JsonValue.Create(h6);
            c.AgentReq["max_active_skills"] = JsonValue.Create(1);
        }
        if ((c.AgentTraceHandle ?? c.CheckpointHandle) is { } h7)
        {
            c.AgentReq["persistence_handle"] = JsonValue.Create(h7);
        }
        if (c.RustSubagents.Count != 0)
        {
            c.AgentReq["subagents"] = Js.ArrOf(c.RustSubagents);
        }
        if (c.Kind is "artifact_barrier" or "artifact_barrier_complete")
        {
            c.AgentReq["artifact_barrier"] = JsonValue.Create(true);
            c.AgentReq["expected_artifacts"] = Js.Arr(Js.Clone(Js.At(c.TestCase, "artifact_path")));
        }
        CopyAgentFields(c.TestCase, c.AgentReq);
        if (c.Kind is "host_subagent_normalized_arguments" or "host_subagent_unknown_name" or "host_subagent_nested_depth")
        {
            c.AgentReq["host_subagents"] = Js.Arr(Js.Obj(
                ("name", "reviewer"),
                ("description", "Review source evidence"),
                ("return_direct", c.Kind == "host_subagent_normalized_arguments")));
            c.AgentReq["registered_tools"] = Js.Arr();
        }
        if (c.Kind == "host_tool_unregistered")
        {
            // A descriptor with neither an operation nor a host function: Rust rejects it before any model call.
            c.AgentReq["tools"] = Js.Arr(Js.Obj(
                ("name", "lookup"),
                ("description", "Look up a record."),
                ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj())))));
            c.AgentReq["registered_tools"] = Js.Arr();
        }

        c.HasPolicy = c.Kind == "literal_argument_sanitization";
        c.HasLifecycle = c.Kind is "model_lifecycle" or "tool_lifecycle" or "before_model_failure" or "provider_failure";

        c.State = new AgentCallbackState(c.Kind, c.ToolFlags);
        lock (c.State.Gate)
        {
            c.State.NestedModel = Js.Clone(Js.At(c.AgentReq, "model"));
        }
        if (c.Kind == "host_subagent_unknown_name")
        {
            var initial = new JsonObject();
            initial["host_invocations"] = JsonValue.Create(0);
            lock (c.State.Gate)
            {
                c.State.HostSubagentResults = initial;
            }
        }
        if (c.Kind == "host_subagent_nested_depth")
        {
            var initial = new JsonObject();
            initial["outer_invocations"] = JsonValue.Create(0);
            lock (c.State.Gate)
            {
                c.State.HostSubagentResults = initial;
            }
        }

        c.Result = null;
        c.Failed = false;
        c.ErrorMessage = null;
        c.RaisedError = false;
        c.RaisedCallbackId = null;
        c.RaisedCode = null;
        c.StreamSummary = null;
        c.StreamedContent = null;
        c.StreamMetrics = null;
        c.ModelConfigErrors = null;
        c.ImplicitContextResults = null;
        c.TraceContextResults = null;
        c.StorageConnectorResults = null;
        c.CheckpointResults = null;
        c.ContextResultPublication = null;
        c.DecisionResults = null;
        c.OtelResolution = null;
        c.OtelWrapperResolution = null;
        c.OtelLifecycleSpans = null;
        c.OtelNetworkExport = null;
        c.OtelMetricsSnapshot = null;
        c.OtelDirectMetricsSnapshot = null;
        c.OtelDirectMetricsClosedRejected = null;
    }
}
