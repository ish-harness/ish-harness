// Port of run_case in sdks/conformance/rust/src/main.rs, the statements whose first line is in 3931-5058: context state,
// context documents, sandbox kernel isolation, sandbox/web, protocol adapters and protocol event/wire probes.
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static partial class Runner
{
    public static void Phase3(Ctx c)
    {
        Phase3ContextState(c);
        Phase3ContextDocument(c);
        Phase3KernelIsolation(c);
        Phase3SandboxWeb(c);
        Phase3ProtocolAdapters(c);
        Phase3ProtocolEventProbes(c);
    }

    /// <summary>`invoke(op, pl)?["handle"].as_str().unwrap_or_default().to_string()`.</summary>
    private static string P3Handle(string operation, JsonNode? payload) =>
        Js.Str(Js.At(Host.Invoke(operation, payload), "handle")) ?? "";

    /// <summary>`invoke(op, pl)?[path...].clone()`.</summary>
    private static JsonNode? P3Field(string operation, JsonNode? payload, params string[] path) =>
        Js.Clone(Js.Get(Host.Invoke(operation, payload), path));

    /// <summary>`invoke(op, pl)?[path...].as_str().unwrap_or_default().to_string()`.</summary>
    private static string P3Text(string operation, JsonNode? payload, params string[] path) =>
        Js.Str(Js.Get(Host.Invoke(operation, payload), path)) ?? "";

    /// <summary>`invoke(op, pl)?[key].as_array().cloned().unwrap_or_default()`.</summary>
    private static List<JsonNode?> P3List(string operation, JsonNode? payload, string key) =>
        Js.At(Host.Invoke(operation, payload), key) is JsonArray items ? items.Select(Js.Clone).ToList() : new List<JsonNode?>();

    /// <summary>`invoke(op, pl).is_err()`.</summary>
    private static bool P3IsErr(string operation, JsonNode? payload)
    {
        try
        {
            Host.Invoke(operation, payload);
            return false;
        }
        catch (InvokeError)
        {
            return true;
        }
    }

    /// <summary>`serde_json::from_str::<Value>(text).unwrap_or(Value::Null)`.</summary>
    private static JsonNode? P3ParseOrNull(string text)
    {
        try
        {
            return Js.Parse(text);
        }
        catch (JsonException)
        {
            return null;
        }
    }

    /// <summary>`B64.decode(text).map(|v| v.len()).unwrap_or(0)`.</summary>
    private static int P3B64Len(string text)
    {
        try
        {
            return Convert.FromBase64String(text).Length;
        }
        catch (FormatException)
        {
            return 0;
        }
    }

    private static void Phase3ContextState(Ctx c)
    {
        c.StateVal = null;
        c.DurableStateResults = null;
        if (Js.Bool(Js.At(c.TestCase, "context_state")) ?? false)
        {
            var h = P3Handle("context.create", Js.Obj());
            var rev = P3Field("context.set", Js.Obj(("handle", h), ("key", "conformance"), ("value", Js.At(c.TestCase, "context_value"))), "revision");
            var entry = P3Field("context.get", Js.Obj(("handle", h), ("key", "conformance")), "entry");
            var existed = P3Field("context.has", Js.Obj(("handle", h), ("key", "conformance")), "exists");
            var deleted = P3Field("context.delete", Js.Obj(("handle", h), ("key", "conformance")), "deleted");
            var existsAfter = P3Field("context.has", Js.Obj(("handle", h), ("key", "conformance")), "exists");
            c.StateVal = Js.Obj(
                ("revision", rev),
                ("value", Js.At(entry, "value")),
                ("existed", existed),
                ("deleted", deleted),
                ("exists_after_delete", existsAfter));
            Host.Invoke("handle.close", Js.Obj(("handle", h)));
            if (Js.Bool(Js.At(c.TestCase, "durable_state")) ?? false)
            {
                var directory = Path.Combine(Path.GetTempPath(), $"ish-conformance-context-db-{Guid.NewGuid()}");
                Directory.CreateDirectory(directory);
                c.TempGuards.Add(new TempDirGuard(directory));
                var persistence = P3Handle("persistence.create", Js.Obj(("path", Path.Combine(directory, "context.sqlite3")), ("mode", "disk_sync")));
                var first = P3Handle("context.create", Js.Obj(("persistence_handle", persistence), ("namespace", "conformance-context-user-a")));
                var second = P3Handle("context.create", Js.Obj(("persistence_handle", persistence), ("namespace", "conformance-context-user-a")));
                Host.Invoke("context.set", Js.Obj(("handle", first), ("key", "profile"), ("value", Js.Obj(("scope", "user"), ("theme", "dark")))));
                Host.Invoke("context.set", Js.Obj(("handle", second), ("key", "locale"), ("value", "en-US")));
                var reopened = P3Handle("context.create", Js.Obj(("persistence_handle", persistence), ("namespace", "conformance-context-user-a")));
                var isolated = P3Handle("context.create", Js.Obj(("persistence_handle", persistence), ("namespace", "conformance-context-user-b")));
                c.DurableStateResults = Js.Obj(
                    ("context_reopened_value", Js.Get(Host.Invoke("context.get", Js.Obj(("handle", reopened), ("key", "profile"))), "entry", "value")),
                    ("context_namespace_isolated", !(Js.Bool(Js.At(Host.Invoke("context.has", Js.Obj(("handle", isolated), ("key", "profile"))), "exists")) ?? false)),
                    ("context_multi_handle_shared_entries",
                        Js.Str(Js.Get(Host.Invoke("context.get", Js.Obj(("handle", first), ("key", "locale"))), "entry", "value")) == "en-US"
                        && Js.Str(Js.Get(Host.Invoke("context.get", Js.Obj(("handle", second), ("key", "profile"))), "entry", "value", "theme")) == "dark"));
                foreach (var handle in new[] { first, second, reopened, isolated, persistence })
                {
                    Host.Invoke("handle.close", Js.Obj(("handle", handle)));
                }
            }
        }
    }

    private static void Phase3ContextDocument(Ctx c)
    {
        c.DocumentResults = null;
        if (!(Js.Bool(Js.At(c.TestCase, "context_document")) ?? false)) return;

        var rawStorageDir = EnvStr("ISH_CONFORMANCE_STORAGE_DIR");
        var storageDir = Js.Str(Js.At(Host.Invoke("context.storage.create", Js.Obj(("storage_dir", rawStorageDir))), "path")) ?? rawStorageDir;
        var dcH = P3Handle("context.create", Js.Obj());
        var documentSource = "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n";
        Host.Invoke("context.set", Js.Obj(("handle", dcH), ("key", "manual"), ("value", documentSource)));
        JsonNode queries = Js.Arr(Js.Obj(("label", "Quartz"), ("query", "quartz")), Js.Obj(("label", "Aster"), ("query", "aster")));
        var search = P3Field("context.document.search", Js.Obj(("handle", dcH), ("key", "manual"), ("query", "quartz rotating cipher"), ("limit", 2)), "output");
        var read = P3Field("context.document.read", Js.Obj(("handle", dcH), ("key", "manual"), ("start_line", 4), ("end_line", 4), ("full", false)), "output");
        var sections = P3Field("context.sections", Js.Obj(("handle", dcH), ("key", "manual")), "output");
        var section = P3Field("context.section", Js.Obj(("handle", dcH), ("key", "manual"), ("heading", "Ledger Manual")), "output");
        Host.Invoke("context.set", Js.Obj(("handle", dcH), ("key", "json-config"), ("value", Js.Obj(("service", Js.Obj(("name", "ledger"), ("port", 8123)))))));
        var lines = P3Field("context.read_lines", Js.Obj(("handle", dcH), ("key", "manual"), ("start_line", 3), ("end_line", 4)), "slice");
        var bytes = P3Field("context.read_bytes", Js.Obj(("handle", dcH), ("key", "manual"), ("offset", 0), ("limit", 18)), "slice");
        var formattedSlice = P3Field("context.read_formatted", Js.Obj(("handle", dcH), ("key", "manual"), ("start_line", 3), ("end_line", 4)), "output");
        var formattedSearch = P3Field("context.search_formatted", Js.Obj(("handle", dcH), ("key", "manual"), ("query", "Aster"), ("use_regex", false), ("max_matches", 1)), "output");
        var grep = P3Field("context.grep", Js.Obj(("handle", dcH), ("key", "manual"), ("pattern", "quartz|Aster"), ("context_lines", 0), ("max_matches", 1)), "matches");
        var project = P3Field("context.project", Js.Obj(("handle", dcH), ("key", "json-config"), ("path", "service.name")), "output");

        var patchRev = P3Field("context.patch", Js.Obj(("handle", dcH), ("key", "json-config"), ("path", "service.name"), ("content", "catalog"), ("author", "system"), ("expected_rev", 1)), "revision");
        Host.Invoke("context.set", Js.Obj(("handle", dcH), ("key", "editable"), ("value", "alpha\nbeta\n")));
        var appendRev = P3Field("context.append", Js.Obj(("handle", dcH), ("key", "editable"), ("content", "gamma\n"), ("author", "auditor"), ("expected_rev", 1)), "revision");
        var replaceRev = P3Field("context.replace_lines", Js.Obj(("handle", dcH), ("key", "editable"), ("start_line", 2), ("end_line", 2), ("replacement", "BETA"), ("author", "auditor"), ("expected_rev", 2)), "revision");
        Host.Invoke("context.file.write", Js.Obj(("storage_dir", storageDir), ("filename", "notes.txt"), ("content", "shared storage note\n")));
        var ctxTools = P3List("context.agent_tools", Js.Obj(("handle", dcH), ("agent_name", "conformance"), ("default_key", "manual"), ("storage_dir", storageDir)), "tools");
        var bbTool = ctxTools.FirstOrDefault(t => Js.Str(Js.At(t, "name")) == "blackboard")
            ?? throw new InvokeError("Context initialization omitted the Rust Blackboard tool");
        var bbWrite = Js.At(bbTool, "base_payload") is JsonObject bbWriteBase ? (JsonObject)bbWriteBase.DeepClone() : new JsonObject();
        bbWrite["action"] = "write";
        bbWrite["key"] = "blackboard-note";
        bbWrite["content"] = "shared working note";
        Host.Invoke(Js.Str(Js.At(bbTool, "operation")) ?? "context.blackboard", bbWrite);
        var bbReadPl = Js.At(bbTool, "base_payload") is JsonObject bbReadBase ? (JsonObject)bbReadBase.DeepClone() : new JsonObject();
        bbReadPl["action"] = "read";
        bbReadPl["key"] = "blackboard-note";
        var bbRead = Js.Clone(Js.At(
            Host.Invoke(Js.Str(Js.At(bbTool, "operation")) ?? "context.blackboard", bbReadPl),
            Js.Str(Js.At(bbTool, "result_text_field")) ?? "output"));

        Host.Invoke("context.set", Js.Obj(("handle", dcH), ("key", "revision-conflict"), ("value", "initial")));
        bool conflictDetected;
        try
        {
            Host.Invoke("context.set", Js.Obj(("handle", dcH), ("key", "revision-conflict"), ("value", "stale"), ("expected_rev", 0)));
            conflictDetected = false;
        }
        catch (InvokeError e)
        {
            conflictDetected = e.Message.Contains("Conflict on key");
        }

        var patchedProject = P3Field("context.project", Js.Obj(("handle", dcH), ("key", "json-config"), ("path", "service.name")), "output");
        var editedText = P3Field("context.get", Js.Obj(("handle", dcH), ("key", "editable")), "entry", "value");
        var storageFileContent = P3Field("context.file.read", Js.Obj(("storage_dir", storageDir), ("filename", "notes.txt")), "content");
        List<JsonNode?> ctxToolNames = ctxTools.Select(t => Js.Clone(Js.At(t, "name"))).ToList();

        Host.Invoke("context.set", Js.Obj(("handle", dcH), ("key", "default-lines"), ("value", "alpha\nbeta\n")));
        var defaultReplaceRev = Js.U64(Js.At(Host.Invoke("context.replace_lines", Js.Obj(("handle", dcH), ("key", "default-lines"), ("start_line", 2), ("end_line", 2), ("replacement", "BETA"), ("author", "system"))), "revision"));
        Host.Invoke("context.set", Js.Obj(("handle", dcH), ("key", "default-json"), ("value", Js.Obj(("service", Js.Obj(("name", "before")))))));
        var defaultPatchRev = Js.U64(Js.At(Host.Invoke("context.patch", Js.Obj(("handle", dcH), ("key", "default-json"), ("path", "service.name"), ("content", "after"), ("author", "system"))), "revision"));
        Host.Invoke("context.set", Js.Obj(("handle", dcH), ("key", "explicit-default-json"), ("value", Js.Obj(("service", Js.Obj(("name", "before")))))));
        var explicitDefaultPatchRev = Js.U64(Js.At(Host.Invoke("context.patch", Js.Obj(("handle", dcH), ("key", "explicit-default-json"), ("path", "service.name"), ("content", "after"), ("author", "system"))), "revision"));
        var defLinesVal = P3Field("context.get", Js.Obj(("handle", dcH), ("key", "default-lines")), "entry", "value");
        var defJsonVal = P3Field("context.get", Js.Obj(("handle", dcH), ("key", "default-json")), "entry", "value");
        var expJsonVal = P3Field("context.get", Js.Obj(("handle", dcH), ("key", "explicit-default-json")), "entry", "value");
        var defaultOverloadsMatchExplicit = Js.Obj(
            ("document_search", Js.Eq(
                Js.At(Host.Invoke("context.document.search", Js.Obj(("handle", dcH), ("key", "manual"), ("query", "quartz rotating cipher"), ("limit", 6))), "output"),
                Js.At(Host.Invoke("context.document.search", Js.Obj(("handle", dcH), ("key", "manual"), ("query", "quartz rotating cipher"), ("limit", 6))), "output"))),
            ("document_read", Js.Eq(
                Js.At(Host.Invoke("context.document.read", Js.Obj(("handle", dcH), ("key", "manual"), ("start_line", 1), ("full", false))), "output"),
                Js.At(Host.Invoke("context.document.read", Js.Obj(("handle", dcH), ("key", "manual"), ("start_line", 1), ("full", false))), "output"))),
            ("document_compare", Js.Eq(
                Js.At(Host.Invoke("context.document.compare", Js.Obj(("handle", dcH), ("key", "manual"), ("queries", queries), ("limit_each", 1))), "output"),
                Js.At(Host.Invoke("context.document.compare", Js.Obj(("handle", dcH), ("key", "manual"), ("queries", queries), ("limit_each", 1))), "output"))),
            ("grep", Js.Eq(
                Js.At(Host.Invoke("context.grep", Js.Obj(("handle", dcH), ("key", "manual"), ("pattern", "quartz|Aster"), ("context_lines", 2), ("max_matches", 20))), "matches"),
                Js.At(Host.Invoke("context.grep", Js.Obj(("handle", dcH), ("key", "manual"), ("pattern", "quartz|Aster"), ("context_lines", 2), ("max_matches", 20))), "matches"))),
            ("replace_lines", defaultReplaceRev == 2UL && Js.Str(defLinesVal) == "alpha\nBETA"),
            ("patch", defaultPatchRev == explicitDefaultPatchRev && defaultPatchRev == 2UL && Js.Eq(defJsonVal, expJsonVal)),
            ("section", Js.Eq(
                Js.At(Host.Invoke("context.section", Js.Obj(("handle", dcH), ("key", "manual"), ("heading", ""))), "output"),
                Js.At(Host.Invoke("context.section", Js.Obj(("handle", dcH), ("key", "manual"), ("heading", ""))), "output"))));

        Func<string, JsonNode?, JsonNode?> errOrNull = (op, pl) =>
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
        };
        var negativeLimitErrors = Js.Obj(
            ("read_lines", errOrNull("context.read_lines", Js.Obj(("handle", dcH), ("key", "manual"), ("start_line", -1), ("end_line", 1)))),
            ("read_bytes", errOrNull("context.read_bytes", Js.Obj(("handle", dcH), ("key", "manual"), ("offset", 0), ("limit", -1)))),
            ("grep", errOrNull("context.grep", Js.Obj(("handle", dcH), ("key", "manual"), ("pattern", "quartz"), ("context_lines", -1)))),
            ("search_formatted", errOrNull("context.search_formatted", Js.Obj(("handle", dcH), ("key", "manual"), ("query", "quartz"), ("use_regex", false), ("max_matches", -1)))),
            ("document_search", errOrNull("context.document.search", Js.Obj(("handle", dcH), ("key", "manual"), ("query", "quartz"), ("limit", -1)))),
            ("document_compare", errOrNull("context.document.compare", Js.Obj(("handle", dcH), ("key", "manual"), ("queries", queries), ("limit_each", -1)))),
            ("document_read", errOrNull("context.document.read", Js.Obj(("handle", dcH), ("key", "manual"), ("start_line", -1), ("full", false)))),
            ("section", errOrNull("context.section", Js.Obj(("handle", dcH), ("key", "manual"), ("heading", "Ledger Manual"), ("max_depth", -1)))));
        var listFormatted = P3Field("context.list_formatted", Js.Obj(("handle", dcH)), "output");
        Host.Invoke("handle.close", Js.Obj(("handle", dcH)));

        c.DocumentResults = Js.Obj(
            ("search", search),
            ("read", read),
            ("sections", sections),
            ("section", section),
            ("lines", lines),
            ("bytes", bytes),
            ("formatted_slice", formattedSlice),
            ("formatted_search", formattedSearch),
            ("grep", grep),
            ("list_formatted", listFormatted),
            ("project", project),
            ("patch_revision", patchRev),
            ("patched_project", patchedProject),
            ("append_revision", appendRev),
            ("replace_revision", replaceRev),
            ("edited_text", editedText),
            ("storage_file_content", storageFileContent),
            ("context_tool_names", ctxToolNames),
            ("blackboard_read", bbRead),
            ("revision_conflict_detected", conflictDetected),
            ("default_overloads_match_explicit", defaultOverloadsMatchExplicit),
            ("negative_limit_errors", negativeLimitErrors));
    }

    private static void Phase3KernelIsolation(Ctx c)
    {
        c.SandboxKernelIsolationResults = null;
        if (!(Js.Bool(Js.At(c.TestCase, "kernel_isolation")) ?? false)) return;

        var sbH = P3Handle("sandbox.create", Js.Obj(("root_dir", ".")));
        var backend = Host.Invoke("sandbox.create", Js.Obj(("root_dir", ".")));
        string? backendName = Js.Str(Js.At(backend, "kernel_isolation_backend"));
        Host.Invoke("handle.close", Js.Obj(("handle", Js.At(backend, "handle"))));
        bool safeOutcome;
        JsonNode? res = null;
        InvokeError? err = null;
        try
        {
            res = Host.Invoke("sandbox.process.execute", Js.Obj(
                ("handle", sbH),
                ("command", "printf 'kernel-parity-ok'"),
                ("timeout_ms", 5000),
                ("kernel_isolation", true),
                ("network", false),
                ("process_sandbox", false)));
        }
        catch (InvokeError e)
        {
            err = e;
        }
        if (err is null)
        {
            safeOutcome = backendName is not null
                && Js.Str(Js.At(res, "isolation_backend")) == backendName
                && Js.I64(Js.At(res, "exit_code")) == 0L
                && Js.Bool(Js.At(res, "timed_out")) == false
                && (Js.Str(Js.At(res, "stdout")) ?? "").Contains("kernel-parity-ok");
        }
        else
        {
            safeOutcome = backendName is null
                && err.Message.Contains("Kernel isolation is unavailable; refusing to run unrestricted.");
        }
        Host.Invoke("handle.close", Js.Obj(("handle", sbH)));
        if (!safeOutcome)
        {
            throw new InvokeError("kernel isolation did not execute or fail closed");
        }
        c.SandboxKernelIsolationResults = Js.Obj(("safe_outcome_verified", true));
    }

    private static void Phase3SandboxWeb(Ctx c)
    {
        c.SandboxWebResults = null;
        if (!(Js.Bool(Js.At(c.TestCase, "sandbox_web")) ?? false)) return;

        var sbH = P3Handle("sandbox.create", Js.Obj(("root_dir", ".")));
        var fsTools = P3List("sandbox.tools", Js.Obj(), "tools");
        var webTools = P3List("web.tools", Js.Obj(), "tools");
        var fileUrlErr = P3Field("web.fetch_page", Js.Obj(("url", "file:///tmp/blocked"), ("max_chars", 64)), "output");
        var wasi = Host.Invoke("sandbox.wasm.execute", Js.Obj(
            ("module", "AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL"),
            ("args", Js.Arr()),
            ("env", Js.Obj()),
            ("stdin", "")));
        var stdoutLen = P3B64Len(Js.Str(Js.At(wasi, "stdout")) ?? "");
        var stderrLen = P3B64Len(Js.Str(Js.At(wasi, "stderr")) ?? "");

        var domainAllowed = P3Field("security.check_domain", Js.Obj(("url", "https://api.example.com/v1"), ("allowed_domains", Js.Arr("*.example.com"))), "allowed");
        var domainBlocked = P3Field("security.check_domain", Js.Obj(("url", "https://blocked.test/v1"), ("allowed_domains", Js.Arr("*.example.com"))), "allowed");
        var domainDefault = P3Field("security.check_domain", Js.Obj(("url", "https://any.test/v1"), ("allowed_domains", Js.Arr()), ("default_allow", true)), "allowed");

        var bDir = UniqueTempDir("ish-conformance-sandbox-");
        var bH = P3Handle("sandbox.create", Js.Obj(("root_dir", bDir)));
        Host.Invoke("sandbox.write_file", Js.Obj(("handle", bH), ("path", "bounds.txt"), ("content", "first\nsecond\n")));
        var zeroLimit = P3Text("sandbox.read_file", Js.Obj(("handle", bH), ("path", "bounds.txt"), ("offset", 1), ("limit", 0)), "output");
        var offsetOnly = P3Text("sandbox.read_file", Js.Obj(("handle", bH), ("path", "bounds.txt"), ("offset", 2)), "output");
        var limitOnly = P3Text("sandbox.read_file", Js.Obj(("handle", bH), ("path", "bounds.txt"), ("offset", 1), ("limit", 1)), "output");
        Host.Invoke("sandbox.write_file", Js.Obj(("handle", bH), ("path", "nonempty/child.txt"), ("content", "payload\n")));
        var nonrecDel = P3Text("sandbox.delete", Js.Obj(("handle", bH), ("path", "nonempty"), ("recursive", false)), "output");
        var recDel = P3Text("sandbox.delete", Js.Obj(("handle", bH), ("path", "nonempty"), ("recursive", true)), "output");
        var toolRecDefault = Js.Bool(Js.Get(fsTools.FirstOrDefault(t => Js.Str(Js.At(t, "name")) == "delete"), "base_payload", "recursive")) ?? false;
        Host.Invoke("sandbox.write_file", Js.Obj(("handle", bH), ("path", "tool-default-delete/child.txt"), ("content", "payload\n")));
        var toolDelOut = P3Text("sandbox.delete", Js.Obj(("handle", bH), ("path", "tool-default-delete"), ("recursive", toolRecDefault)), "output");
        var negReadRejected = P3IsErr("sandbox.read_file", Js.Obj(("handle", bH), ("path", "bounds.txt"), ("offset", 1), ("limit", -1)));
        bool zeroTimeoutRejected;
        try
        {
            Host.Invoke("sandbox.process.execute", Js.Obj(("handle", bH), ("command", "true"), ("timeout_ms", 0)));
            zeroTimeoutRejected = false;
        }
        catch (InvokeError e)
        {
            zeroTimeoutRejected = e.Message.ToLowerInvariant().Contains("timeout must be greater than zero");
        }
        var invalidProcOptRejected = P3IsErr("sandbox.process.execute", Js.Obj(("handle", bH), ("command", "true"), ("timeout_ms", 30000), ("cpu_time_seconds", -1)));

        var writeOut = P3Text("sandbox.write_file", Js.Obj(("handle", bH), ("path", "operations/docs/readme.txt"), ("content", "alpha beta\nsecond line\n")), "output");
        var editOut = P3Text("sandbox.edit_file", Js.Obj(("handle", bH), ("path", "operations/docs/readme.txt"), ("target", "alpha"), ("replacement", "gamma")), "output");
        var editedContent = P3Text("sandbox.read_file", Js.Obj(("handle", bH), ("path", "operations/docs/readme.txt"), ("offset", 1), ("limit", 200)), "output");
        var listing = P3Text("sandbox.ls", Js.Obj(("handle", bH), ("path", "operations/docs")), "output");
        var globRes = P3Text("sandbox.glob", Js.Obj(("handle", bH), ("pattern", "*.txt"), ("path", "operations/docs")), "output");
        var grepRes = P3Text("sandbox.grep", Js.Obj(("handle", bH), ("query", "gamma"), ("path", "operations/docs"), ("case_sensitive", true)), "output");
        var procRes = Host.Invoke("sandbox.process.execute", Js.Obj(("handle", bH), ("command", "printf sandbox-process-ok"), ("timeout_ms", 5000)));
        var procSbRes = Host.Invoke("sandbox.process.execute", Js.Obj(("handle", bH), ("command", "printf sandbox-mode-parity-ok"), ("timeout_ms", 5000), ("process_sandbox", true)));
        Host.Invoke("handle.close", Js.Obj(("handle", bH)));
        c.TempGuards.Add(new TempDirGuard(bDir));
        Host.Invoke("handle.close", Js.Obj(("handle", sbH)));

        c.SandboxWebResults = Js.Obj(
            ("filesystem_tool_names", fsTools.Select(t => Js.Clone(Js.At(t, "name"))).ToList()),
            ("web_tool_names", webTools.Select(t => Js.Clone(Js.At(t, "name"))).ToList()),
            ("file_url_error", fileUrlErr),
            ("wasi_execution", Js.Obj(
                ("exit_code_zero", Js.I64(Js.At(wasi, "exit_code")) == 0L),
                ("timed_out_false", Js.Bool(Js.At(wasi, "timed_out")) == false),
                ("output_truncated_false", Js.Bool(Js.At(wasi, "output_truncated")) == false),
                ("stdout_bytes", stdoutLen),
                ("stderr_bytes", stderrLen))),
            ("network_domain_checks", Js.Obj(
                ("allowed_subdomain", domainAllowed),
                ("blocked_domain", domainBlocked),
                ("default_allow", domainDefault))),
            ("filesystem_boundaries", Js.Obj(
                ("zero_limit_empty", zeroLimit == "(empty file)"),
                ("read_offset_only_uses_default_limit", offsetOnly.Contains("second") && !offsetOnly.Contains("first")),
                ("read_limit_only_uses_default_offset", limitOnly.Contains("first") && !limitOnly.Contains("second")),
                ("default_delete_is_nonrecursive", nonrecDel.StartsWith("Error deleting", StringComparison.Ordinal)),
                ("explicit_recursive_delete_succeeds", recDel.StartsWith("Successfully deleted", StringComparison.Ordinal)),
                ("filesystem_tool_recursive_default_succeeds", toolRecDefault && toolDelOut.StartsWith("Successfully deleted", StringComparison.Ordinal)),
                ("negative_read_limit_rejected", negReadRejected),
                ("zero_timeout_rejected", zeroTimeoutRejected),
                ("invalid_process_option_rejected", invalidProcOptRejected))),
            ("filesystem_operations", Js.Obj(
                ("write_success", writeOut.StartsWith("Successfully wrote", StringComparison.Ordinal)),
                ("edit_success", editOut.StartsWith("Successfully edited", StringComparison.Ordinal)),
                ("edited_content_visible", editedContent.Contains("1: gamma beta")),
                ("listing_contains_file", listing.Contains("readme.txt")),
                ("glob_contains_file", globRes.Contains("operations/docs/readme.txt")),
                ("grep_contains_line", grepRes.Contains("operations/docs/readme.txt:1: gamma beta")),
                ("process_exit_zero", Js.Str(Js.At(procRes, "stdout")) == "sandbox-process-ok" && Js.I64(Js.At(procRes, "exit_code")) == 0L && Js.Bool(Js.At(procRes, "timed_out")) == false),
                ("process_sandbox_exit_zero", Js.Str(Js.At(procSbRes, "stdout")) == "sandbox-mode-parity-ok" && Js.I64(Js.At(procSbRes, "exit_code")) == 0L && Js.Bool(Js.At(procSbRes, "timed_out")) == false))));
    }

    /// <summary>An McpServer given host tools through the SDK's public surface: Rust keeps the catalog, so the tools are listed and one is run.</summary>
    private static JsonNode McpServerHostTools()
    {
        var tools = new List<Ish.Harness.Tool>
        {
            new Ish.Harness.Tool("add", "Add two integers.", "a: integer, b: integer",
                (arguments, _) => (Js.I64(Js.At(arguments, "a")) ?? 0L) + (Js.I64(Js.At(arguments, "b")) ?? 0L)),
            new Ish.Harness.Tool("echo", "Echo the text.", "text: string",
                (arguments, _) => Js.Str(Js.At(arguments, "text")) ?? ""),
        };
        JsonNode? Node(object? value) => value is null ? null : JsonSerializer.SerializeToNode(value);
        var listing = Js.Obj(("jsonrpc", "2.0"), ("id", 1), ("method", "tools/list"));
        JsonNode? listed, called, again;
        using (var server = new Ish.Harness.McpServer(serverName: "host-tools", serverVersion: "1.0.0"))
        {
            listed = Node(server.Handle(listing, tools));
            called = Node(server.Handle(
                Js.Obj(("jsonrpc", "2.0"), ("id", 2), ("method", "tools/call"),
                    ("params", Js.Obj(("name", "add"), ("arguments", Js.Obj(("a", 40), ("b", 2)))))), tools));
            again = Node(server.Handle(Js.Obj(("jsonrpc", "2.0"), ("id", 1), ("method", "tools/list")), tools));
        }
        JsonArray Field(JsonNode? response, string field)
        {
            var array = new JsonArray();
            foreach (var t in Js.AsArray(Js.Get(response, "result", "tools")) ?? new JsonArray()) array.Add(Js.Clone(Js.At(t, field)));
            return array;
        }
        var result = Js.Get(called, "result");
        return Js.Obj(("mcp_server_host_tools", Js.Obj(
            ("listed", Field(listed, "name")),
            ("descriptions", Field(listed, "description")),
            ("called", Js.Clone(Js.At(Js.At(Js.At(result, "content"), 0), "text"))),
            ("call_is_error", Js.Clone(Js.At(result, "isError"))),
            ("listed_after_second_call", Field(again, "name")))));
    }

    private static void Phase3ProtocolAdapters(Ctx c)
    {
        c.ProtocolResults = null;
        if (Js.Bool(Js.At(c.TestCase, "mcp_server_host_tools")) == true)
        {
            c.ProtocolResults = McpServerHostTools();
            return;
        }
        if (!(Js.Bool(Js.At(c.TestCase, "protocol_adapters")) ?? false)) return;

        var serverCfg = Js.Obj(
            ("server_name", "conformance"),
            ("server_version", "1.0.0"),
            ("tools", Js.Arr(Js.Obj(
                ("name", "increment"),
                ("description", "Increment a value"),
                ("inputSchema", Js.Obj(
                    ("type", "object"),
                    ("properties", Js.Obj(("value", Js.Obj(("type", "integer"))))),
                    ("required", Js.Arr("value"))))))));
        var listed = Host.Invoke("mcp.server.dispatch", Js.Obj(
            ("request", Js.Obj(("jsonrpc", "2.0"), ("id", 1), ("method", "tools/list"))),
            ("server_name", "conformance"),
            ("server_version", "1.0.0"),
            ("tools", Js.At(serverCfg, "tools")),
            ("resources", Js.Arr()),
            ("resource_templates", Js.Arr()),
            ("prompts", Js.Arr())));
        var tcAct = Host.Invoke("mcp.server.dispatch", Js.Obj(
            ("request", Js.Obj(("jsonrpc", "2.0"), ("id", 2), ("method", "tools/call"), ("params", Js.Obj(("name", "increment"), ("arguments", Js.Obj(("value", 4))))))),
            ("server_name", "conformance"),
            ("server_version", "1.0.0"),
            ("tools", Js.At(serverCfg, "tools")),
            ("resources", Js.Arr()),
            ("resource_templates", Js.Arr()),
            ("prompts", Js.Arr())));
        var val = Js.I64(Js.Get(tcAct, "arguments", "value")) ?? 0L;
        var tcResp = Host.Invoke("mcp.server.complete_tool", Js.Obj(
            ("id", Js.At(tcAct, "id")),
            ("tool_value", $"incremented:{val + 1}"),
            ("is_error", false),
            ("modern", Js.At(tcAct, "modern")),
            ("server_name", "conformance"),
            ("server_version", "1.0.0")));
        var tcError = Host.Invoke("mcp.server.complete_tool", Js.Obj(
            ("id", 3),
            ("tool_error", Js.Obj(("kind", "execution"), ("message", "fixture failed"))),
            ("modern", true),
            ("server_name", "conformance"),
            ("server_version", "1.0.0")));

        using var router = Bridge.Create("a2a.create", Js.Obj(), "A2ARouter");
        router.Op("a2a.endpoint.register", Js.Obj(("name", "worker"), ("has_handler", true)));
        SortedDictionary<string, ToolHandler> Endpoints() => new(StringComparer.Ordinal)
        {
            ["worker"] = Host.ToolHandlerOf((_name, message) => JsonValue.Create($"received: {Js.Str(Js.Get(message, "payload", "task")) ?? ""}")),
        };
        JsonNode? RouterRequest(Owned target, string recipient, string task)
        {
            var created = target.Op("a2a.message.create",
                Js.Obj(("sender", "client"), ("recipient", recipient), ("action", "delegate"), ("payload", Js.Obj(("task", task)))));
            var message = Js.At(created, "message");
            return target.Handlers("a2a.message.send", Js.Obj(("message", message)), Endpoints());
        }
        List<JsonNode?> RouterHistory(Owned target) =>
            Js.At(target.Op("a2a.history", Js.Obj()), "messages")?.AsArray().ToList() ?? new List<JsonNode?>();
        var a2aSend = RouterRequest(router, "worker", "review");
        var unknownRoute = RouterRequest(router, "missing", "review");
        var a2aUnknownRecipientRejected = Js.Str(Js.At(unknownRoute, "status")) == "unknown_recipient" && RouterHistory(router).Count == 1;
        var a2aHistLen = RouterHistory(router).Count;
        var a2aAnswer = Js.Clone(Js.At(a2aSend, "result"));
        router.Close();

        using var limited = Bridge.Create("a2a.create", Js.Obj(("max_messages", 1)), "A2ARouter");
        limited.Op("a2a.endpoint.register", Js.Obj(("name", "worker"), ("has_handler", true)));
        RouterRequest(limited, "worker", "first");
        RouterRequest(limited, "worker", "second");
        var limHist = RouterHistory(limited);
        var a2aSingleCap = limHist.Count == 1 && Js.Str(Js.Get(limHist[0], "payload", "task")) == "second";
        limited.Close();

        using var acp = Bridge.Create("acp.create", Js.Obj(), "ACPServer");
        JsonNode? Serve(JsonNode? line)
        {
            var turn = new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal)
            {
                ["agent_prompt"] = Host.ToolHandlerOf((_name, args) => JsonValue.Create($"handled: {Js.Str(Js.At(args, "prompt")) ?? ""}")),
            };
            return Js.At(acp.Handlers("acp.serve_rpc", Js.Obj(("request", Js.Dump(line))), turn), "response");
        }
        Serve(Js.Obj(("jsonrpc", "2.0"), ("id", 3), ("method", "initialize")));
        var acpCreated = Serve(Js.Obj(("jsonrpc", "2.0"), ("id", 4), ("method", "session/create")));
        var sid = Js.Str(Js.Get(acpCreated, "result", "sessionId")) ?? "";
        var acpPrompted = Serve(Js.Obj(("jsonrpc", "2.0"), ("id", 5), ("method", "session/prompt"), ("params", Js.Obj(("sessionId", sid), ("prompt", "check build")))));
        var acpAnswer = Js.Clone(Js.Get(acpPrompted, "result", "response"));
        var acpKeys = (Js.At(acpPrompted, "result") as JsonObject)?.Select(p => p.Key).OrderBy(k => k, StringComparer.Ordinal).ToList() ?? new List<string>();
        var acpTurnResult = Js.Obj(
            ("keys", Js.ArrOf(acpKeys)),
            ("session_id_echoed", Js.Str(Js.Get(acpPrompted, "result", "sessionId")) == sid));
        var acpStatus = Js.At(acp.Op("acp.session_status", Js.Obj(("session_id", sid))), "status");
        acp.Close();

        foreach (var (et, d) in new[] { ("thought", "Analyzing"), ("token", "ok") })
        {
            Host.Invoke("agui.event.validate", Js.Obj(("event_type", et), ("data", d), ("timestamp", NowSecs())));
        }

        JsonNode? transportCmd = Js.Parse(EnvStr("ISH_CONFORMANCE_MCP_SERVER_COMMAND"));
        var stH = P3Handle("mcp.transport.start_stdio", Js.Obj(("command", transportCmd), ("timeout", 5)));
        var stPong = P3Field("mcp.transport.call", Js.Obj(("handle", stH), ("action", "request"), ("params", Js.Obj(("method", "ping"), ("params", Js.Obj())))), "result");
        var stTools = P3List("mcp.transport.call", Js.Obj(("handle", stH), ("action", "list_tools"), ("params", Js.Obj())), "tools");
        var stRes = P3Field("mcp.transport.call", Js.Obj(("handle", stH), ("action", "call_tool"), ("params", Js.Obj(("name", "echo"), ("arguments", Js.Obj(("value", 7)))))), "text");
        Host.Invoke("mcp.transport.notify", Js.Obj(("handle", stH), ("method", "notifications/progress"), ("params", Js.Obj(("token", "step-1")))));
        var notifPath = EnvStr("ISH_CONFORMANCE_MCP_NOTIFY_MARKER");
        JsonNode? notifVal = null;
        for (var i = 0; i < 100; i++)
        {
            if (Path.Exists(notifPath))
            {
                string? txt = null;
                try
                {
                    txt = File.ReadAllText(notifPath);
                }
                catch (Exception)
                {
                    txt = null;
                }
                if (txt is not null)
                {
                    notifVal = P3ParseOrNull(txt);
                }
                break;
            }
            Thread.Sleep(TimeSpan.FromMilliseconds(10));
        }
        Host.Invoke("mcp.transport.close", Js.Obj(("handle", stH)));
        var stClosedRej = P3IsErr("mcp.transport.call", Js.Obj(("handle", stH), ("action", "list_tools"), ("params", Js.Obj())));

        var httpH = P3Handle("mcp.transport.start_http", Js.Obj(("url", $"{c.MockUrl}/mcp"), ("headers", Js.Obj(("X-ISH-Conformance", "mcp-http"))), ("timeout", 5)));
        var htPong = P3Field("mcp.transport.call", Js.Obj(("handle", httpH), ("action", "request"), ("params", Js.Obj(("method", "ping"), ("params", Js.Obj())))), "result");
        var htTools = P3List("mcp.transport.call", Js.Obj(("handle", httpH), ("action", "list_tools"), ("params", Js.Obj())), "tools");
        var htRes = P3Field("mcp.transport.call", Js.Obj(("handle", httpH), ("action", "call_tool"), ("params", Js.Obj(("name", "echo"), ("arguments", Js.Obj(("value", 9)))))), "text");
        Host.Invoke("mcp.transport.notify", Js.Obj(("handle", httpH), ("method", "notifications/progress"), ("params", Js.Obj(("token", "http-step-1")))));
        var htAfter = P3Field("mcp.transport.call", Js.Obj(("handle", httpH), ("action", "request"), ("params", Js.Obj(("method", "ping"), ("params", Js.Obj())))), "result");
        Host.Invoke("mcp.transport.close", Js.Obj(("handle", httpH)));
        var htClosedRej = P3IsErr("mcp.transport.call", Js.Obj(("handle", httpH), ("action", "request"), ("params", Js.Obj(("method", "ping"), ("params", Js.Obj())))));

        List<JsonNode?> listedToolNames = Js.Get(listed, "response", "result", "tools") is JsonArray listedTools
            ? listedTools.Select(t => Js.Clone(Js.At(t, "name"))).ToList()
            : new List<JsonNode?>();

        c.ProtocolResults = Js.Obj(
            ("mcp_tool_names", listedToolNames),
            ("mcp_tool_result", Js.At(Js.At(Js.Get(tcResp, "result", "content"), 0), "text")),
            ("mcp_tool_error", Js.At(Js.At(Js.Get(tcError, "result", "content"), 0), "text")),
            ("a2a_answer", a2aAnswer),
            ("a2a_send_response", a2aSend),
            ("a2a_history_count", a2aHistLen),
            ("a2a_unknown_recipient_rejected", a2aUnknownRecipientRejected),
            ("a2a_single_capacity_override_enforced", a2aSingleCap),
            ("acp_answer", acpAnswer),
            ("acp_turn_result", acpTurnResult),
            ("acp_status", acpStatus),
            ("agui_events", Js.Arr(Js.Arr("thought", "Analyzing"), Js.Arr("token", "ok"))),
            ("mcp_transport", Js.Obj(
                ("generic_request_pong", Js.Bool(Js.At(stPong, "pong")) == true),
                ("tool_names", stTools.Select(t => Js.Clone(Js.At(t, "name"))).ToList()),
                ("tool_result", stRes),
                ("notification_received", notifVal),
                ("closed_operation_rejected", stClosedRej))),
            ("mcp_http_transport", Js.Obj(
                ("generic_request_pong", Js.Bool(Js.At(htPong, "pong")) == true),
                ("custom_header_forwarded", Js.Bool(Js.At(htPong, "customHeaderReceived")) == true),
                ("tool_names", htTools.Select(t => Js.Clone(Js.At(t, "name"))).ToList()),
                ("tool_result", htRes),
                ("notification_received", Js.At(htAfter, "notifications") is JsonArray notifications && notifications.Count > 0
                    ? Js.Clone(notifications[notifications.Count - 1])
                    : null),
                ("closed_operation_rejected", htClosedRej))));
        if (c.ProtocolResults is JsonObject results)
        {
            foreach (var (key, value) in ProtocolHostProbes().ToList())
            {
                results[key] = Js.Clone(value);
            }
        }
    }

    private static void Phase3ProtocolEventProbes(Ctx c)
    {
        c.ProtocolEventProbes = null;
        if (!(Js.Str(Js.At(c.TestCase, "id")) == "protocol_event_wire_state_boundaries"
            || (Js.Bool(Js.At(c.TestCase, "protocol_event_wire_state_probes")) ?? false))) return;

        var evH = P3Handle("events.create", Js.Obj());
        var sub = Js.Str(Js.At(Host.Invoke("events.subscribe", Js.Obj(("handle", evH), ("pattern", "task.*"))), "subscription")) ?? "";
        Host.Invoke("events.publish_batch", Js.Obj(
            ("handle", evH),
            ("source", "conformance"),
            ("events", Js.Arr(
                Js.Obj(("topic", "task.first"), ("payload", Js.Obj(("mark", "first")))),
                Js.Obj(("topic", "other"), ("payload", Js.Obj(("mark", "other")))),
                Js.Obj(("topic", "task.second"), ("payload", Js.Obj(("mark", "second"))))))));
        var polled = Host.Invoke("events.poll", Js.Obj(("subscription", sub), ("limit", 10)));
        var unsubscribed = P3Field("events.unsubscribe", Js.Obj(("subscription", sub)), "unsubscribed");
        Host.Invoke("events.publish", Js.Obj(("handle", evH), ("topic", "task.after"), ("payload", Js.Obj(("n", 4)))));
        var mbH = P3Handle("events.mailbox.create", Js.Obj(("max_queue_messages", 2), ("overflow_policy", "drop_oldest"), ("tenant_id", "conformance-probe")));
        foreach (var v in new[] { "first", "second", "third" })
        {
            Host.Invoke("events.mailbox.send", Js.Obj(("handle", mbH), ("topic", "probe"), ("payload", Js.Obj(("value", v)))));
        }
        var survivors = new List<JsonNode?>();
        for (var i = 0; i < 2; i++)
        {
            var pop = Host.Invoke("events.mailbox.pop", Js.Obj(("handle", mbH)));
            var p = P3ParseOrNull(Js.Str(Js.Get(pop, "message", "payload")) ?? "{}");
            survivors.Add(Js.Clone(Js.At(p, "value")));
        }
        var gaps = P3List("events.mailbox.delivery_gaps", Js.Obj(("handle", mbH)), "delivery_gaps");
        var mcpDef = Host.Invoke("mcp.client.request", Js.Obj(("id", 1), ("method", "tools/list"), ("params", Js.Obj())));
        var mcpOvr = Host.Invoke("mcp.client.request", Js.Obj(("id", "x"), ("method", "tools/list"), ("params", Js.Obj()), ("protocol_version", "2026-07-28"), ("client_name", "case-client"), ("client_version", "2")));
        var acpH = P3Handle("acp.create", Js.Obj());
        var acpC = Host.Invoke("acp.handle_rpc", Js.Obj(("handle", acpH), ("request", "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\"}")));
        var sid = Js.Str(Js.At(acpC, "session_id")) ?? "";
        var ready = P3Field("acp.session_status", Js.Obj(("handle", acpH), ("session_id", sid)), "status");
        // json!(..).to_string() of serde_json (no preserve_order): keys sorted.
        Host.Invoke("acp.handle_rpc", Js.Obj(
            ("handle", acpH),
            ("request", Js.Dump(Js.Obj(("id", 2), ("jsonrpc", "2.0"), ("method", "session/cancel"), ("params", Js.Obj(("sessionId", sid))))))));
        var cancelled = P3Field("acp.session_status", Js.Obj(("handle", acpH), ("session_id", sid)), "status");
        var invalidAcp = P3Field("acp.handle_rpc", Js.Obj(("handle", acpH), ("request", "{}")), "response");

        var a2aH = P3Handle("a2a.create", Js.Obj(("max_messages", 2)));
        foreach (var v in new[] { "first", "second", "third" })
        {
            var msg = P3Field("a2a.message.create", Js.Obj(("handle", a2aH), ("sender", "a"), ("recipient", "b"), ("action", "query"), ("payload", Js.Obj(("value", v))), ("correlation_id", "group")), "message");
            Host.Invoke("a2a.message.append", Js.Obj(("handle", a2aH), ("message", msg)));
        }
        var a2aHist = P3List("a2a.history", Js.Obj(("handle", a2aH), ("correlation_id", "group")), "messages");
        var aguiSse = P3Field("agui.event.sse", Js.Obj(("event_type", "token"), ("data", Js.Obj(("text", "λ"))), ("timestamp", 1.5)), "sse");
        var aguiDefaultTimestamp = Js.F64(Js.At(Host.Invoke("agui.event.validate", Js.Obj(("event_type", "token"), ("data", "default timestamp"))), "timestamp"))
            is double timestamp && double.IsFinite(timestamp) && timestamp > 0.0;
        var unicodeReq = Host.Invoke("mcp.client.request", Js.Obj(("id", 1), ("method", "tools/call"), ("params", Js.Obj(("value", "λ/雪"), ("nested", Js.Obj(("ok", true)))))));

        var polledMsgs = Js.At(polled, "messages") is JsonArray polledItems ? polledItems.Select(Js.Clone).ToList() : new List<JsonNode?>();
        List<JsonNode?> parsedMarks = polledMsgs
            .Select(e => Js.Clone(Js.At(P3ParseOrNull(Js.Str(e) ?? "{}"), "mark")))
            .ToList();
        var excludesOther = parsedMarks.All(m => Js.Str(m) != "other");
        List<JsonNode?> retainedVals = a2aHist.Select(item => Js.Clone(Js.Get(item, "payload", "value"))).ToList();

        c.ProtocolEventProbes = Js.Obj(
            ("event_order", parsedMarks),
            ("event_filter_excludes_other_topic", excludesOther),
            ("event_unsubscribe", unsubscribed),
            ("event_negative_limit_rejected", P3IsErr("events.poll", Js.Obj(("subscription", sub), ("limit", -1)))),
            ("mailbox_survivors", survivors),
            ("mailbox_gap_sequence", gaps.Count > 0 ? Js.Clone(Js.At(gaps[0], "first_missing_sequence")) : null),
            ("mcp_default_version", Js.Get(mcpDef, "params", "_meta", "io.modelcontextprotocol/protocolVersion")),
            ("mcp_override_client", Js.Get(mcpOvr, "params", "_meta", "io.modelcontextprotocol/clientInfo", "name")),
            ("mcp_id_mismatch_rejected", P3IsErr("mcp.client.result", Js.Obj(("response", Js.Obj(("jsonrpc", "2.0"), ("id", 2), ("result", Js.Obj()))), ("expected_id", 1)))),
            ("acp_statuses", Js.Arr(ready, cancelled)),
            ("acp_invalid_request_code", Js.Get(invalidAcp, "error", "code")),
            ("a2a_retained_payload_order", retainedVals),
            ("a2a_correlation_count", a2aHist.Count),
            ("agui_sse", aguiSse),
            ("agui_default_timestamp_is_valid", aguiDefaultTimestamp),
            ("agui_invalid_event_rejected", P3IsErr("agui.event.validate", Js.Obj(("event_type", "unsupported"), ("data", Js.Obj()), ("timestamp", 1.5)))),
            ("json_roundtrip_unicode", Js.Get(unicodeReq, "params", "value")),
            ("json_roundtrip_nested", Js.Bool(Js.Get(unicodeReq, "params", "nested", "ok")) == true));
        Host.Invoke("handle.close", Js.Obj(("handle", a2aH)));
        Host.Invoke("handle.close", Js.Obj(("handle", acpH)));
        Host.Invoke("handle.close", Js.Obj(("handle", mbH)));
        Host.Invoke("handle.close", Js.Obj(("handle", evH)));
    }
}
