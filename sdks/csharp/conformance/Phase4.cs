// Port of run_case statements of sdks/conformance/rust/src/main.rs lines 5059-6126 (slice S7): skill catalog, skill limits,
// prompt helpers, security policy, data plane tables and the portable Rust helper probes.
using System.Text;
using System.Text.Json.Nodes;
using Ish.Harness;

namespace Ish.Harness.Conformance;

public static partial class Runner
{
    public static void Phase4(Ctx c)
    {
        c.SkillResults = null;
        if (Js.Bool(Js.At(c.TestCase, "skill_catalog")) ?? false)
        {
            Phase4SkillCatalog(c);
        }

        c.SkillLimitResults = null;
        if (Js.Bool(Js.At(c.TestCase, "skill_catalog_limits")) ?? false)
        {
            Phase4SkillCatalogLimits(c);
        }

        c.PromptResults = (Js.Bool(Js.At(c.TestCase, "prompt_helpers")) ?? false) ? Phase4PromptHelpers(c) : null;

        c.SecurityResults = null;
        if (Js.Bool(Js.At(c.TestCase, "security_policy")) ?? false)
        {
            Phase4SecurityPolicy(c);
        }

        c.DataPlaneResults = null;
        if (Js.Bool(Js.At(c.TestCase, "data_plane_tables")) ?? false)
        {
            Phase4DataPlaneTables(c);
        }

        c.PortableHelperResults = null;
        c.AbiValidationProbeResults = null;
        if (c.Kind == "portable_rust_helpers")
        {
            Phase4PortableRustHelpers(c);
        }
    }

    private static string Phase4Handle(JsonNode? response) => Js.Str(Js.At(response, "handle")) ?? "";

    /// <summary>`.as_array().map(|arr| arr.iter().filter_map(|v| v.as_u64().map(|n| n as u8)).collect()).unwrap_or_default()` then `String::from_utf8(..).unwrap_or_default()`.</summary>
    private static string Phase4BytesText(JsonNode? bytes)
    {
        var list = new List<byte>();
        if (Js.AsArray(bytes) is { } arr)
        {
            foreach (var v in arr)
            {
                if (Js.U64(v) is { } n) list.Add(unchecked((byte)n));
            }
        }
        try
        {
            return new UTF8Encoding(false, true).GetString(list.ToArray());
        }
        catch (DecoderFallbackException)
        {
            return "";
        }
    }

    private static bool Phase4IsErr(Func<JsonNode?> call)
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

    private static string? Phase4ErrMessage(Func<JsonNode?> call)
    {
        try
        {
            call();
            return null;
        }
        catch (InvokeError e)
        {
            return e.Message;
        }
    }

    private static void Phase4SkillCatalog(Ctx c)
    {
        var skH = Phase4Handle(Host.Invoke("skills.create", Js.Obj()));
        Host.Invoke(
            "skills.register",
            Js.Obj(("handle", skH), ("name", "incident-review"), ("description", "Review incident evidence"), ("content", "Check the timeline and preserve supporting evidence.")));
        Host.Invoke(
            "skills.register",
            Js.Obj(("handle", skH), ("name", "deployment"), ("description", "Deploy changes safely"), ("content", "Confirm rollback steps before deployment.")));
        var catalogPrompt = Js.Clone(Js.At(Host.Invoke("skills.prompt", Js.Obj(("handle", skH), ("max_items", 10))), "prompt"));
        var catalogCompact = Js.Clone(Js.At(Host.Invoke(
            "skills.prompt",
            Js.Obj(("handle", skH), ("max_items", 10), ("catalog_format", "compact"))), "prompt"));
        var invalidFmtRej = Phase4IsErr(() => Host.Invoke(
            "skills.prompt",
            Js.Obj(("handle", skH), ("max_items", 10), ("catalog_format", "unsupported"))));
        var searchNames = Js.Clone(Js.At(Host.Invoke(
            "skills.search",
            Js.Obj(("handle", skH), ("query", "incident"), ("limit", 5))), "skills"));
        var act1 = Host.Invoke(
            "skills.activate",
            Js.Obj(("handle", skH), ("name", "incident-review"), ("max_active", 1)));
        var act2 = Host.Invoke(
            "skills.activate",
            Js.Obj(("handle", skH), ("name", "deployment"), ("max_active", 1)));
        var activeSkills = Js.Clone(Js.At(Host.Invoke("skills.active", Js.Obj(("handle", skH))), "active_skills"));
        var skDirRoot = UniqueTempDir("ish-conformance-skill-");
        var skDir = Path.Combine(skDirRoot, "field-guide");
        var refDir = Path.Combine(skDir, "references");
        Directory.CreateDirectory(refDir);
        var refMd = "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n";
        File.WriteAllText(Path.Combine(skDir, "SKILL.md"), refMd);
        File.WriteAllText(Path.Combine(refDir, "trace.md"), "trace-id: span-7\n");
        var load1 = Host.Invoke(
            "skills.add_search_path",
            Js.Obj(("handle", skH), ("path", skDirRoot)));
        var load2 = Host.Invoke(
            "skills.add_search_path",
            Js.Obj(("handle", skH), ("path", skDirRoot)));
        var parsed = Host.Invoke("skills.parse_markdown", Js.Obj(("content", refMd)));
        var refFiles = Js.Clone(Js.At(Host.Invoke(
            "skills.list_files",
            Js.Obj(("skill_dir", skDir), ("subdir", "references"))), "files"));
        var refText = Js.Clone(Js.At(Host.Invoke(
            "skills.read_reference",
            Js.Obj(("skill_dir", skDir), ("skill_name", "field-guide"), ("relative_path", "references/trace.md"))), "content"));
        Host.Invoke(
            "skills.register",
            Js.Obj(("handle", skH), ("name", "retire-me"), ("description", "Temporary"), ("content", "Remove this skill")));
        var rem1 = Js.Clone(Js.At(Host.Invoke(
            "skills.remove",
            Js.Obj(("handle", skH), ("name", "retire-me"))), "removed"));
        var rem2 = Js.Clone(Js.At(Host.Invoke(
            "skills.remove",
            Js.Obj(("handle", skH), ("name", "retire-me"))), "removed"));
        var missingAfter = Js.At(Host.Invoke("skills.get", Js.Obj(("handle", skH), ("name", "retire-me"))), "content") is null;
        Host.Invoke("handle.close", Js.Obj(("handle", skH)));
        c.TempGuards.Add(new TempDirGuard(skDirRoot));

        c.SkillResults = Js.Obj(
            ("catalog_prompt", catalogPrompt),
            ("catalog_compact_prompt", catalogCompact),
            ("invalid_catalog_format_rejected", invalidFmtRej),
            ("search_names", searchNames),
            ("activation_content", Js.At(act1, "content")),
            ("second_activation_content", Js.At(act2, "content")),
            ("active_skills", activeSkills),
            ("evicted", Js.At(act2, "evicted")),
            ("reference_files", refFiles),
            ("reference_text", refText),
            ("reference_frontmatter", Js.At(parsed, "frontmatter")),
            ("reference_body", Js.At(parsed, "body")),
            ("loaded_skills", Js.At(load1, "loaded")),
            ("load_diagnostic_count", (long)(Js.AsArray(Js.At(load1, "diagnostics"))?.Count ?? 0)),
            ("duplicate_loaded_skills", Js.At(load2, "loaded")),
            ("removed", rem1),
            ("removed_again", rem2),
            ("removed_skill_is_missing", missingAfter));
    }

    private static void Phase4SkillCatalogLimits(Ctx c)
    {
        var h = Phase4Handle(Host.Invoke("skills.create", Js.Obj()));
        for (var idx = 0; idx < 41; idx++)
        {
            Host.Invoke(
                "skills.register",
                Js.Obj(
                    ("handle", h),
                    ("name", $"limit-probe-{idx:D2}"),
                    ("description", $"Description {idx}"),
                    ("content", $"Skill content {idx}")));
        }
        var negSearchErr = Phase4ErrMessage(() => Host.Invoke(
            "skills.search",
            Js.Obj(("handle", h), ("query", "limit-probe"), ("limit", -1)))) ?? "";
        var negPromptErr = Phase4ErrMessage(() => Host.Invoke("skills.prompt", Js.Obj(("handle", h), ("max_items", -1)))) ?? "";
        var p41 = Js.Str(Js.At(Host.Invoke("skills.prompt", Js.Obj(("handle", h), ("max_items", 41))), "prompt")) ?? "";
        c.SkillLimitResults = Js.Obj(
            ("default_search_names", Js.At(Host.Invoke("skills.search", Js.Obj(("handle", h), ("query", "limit-probe"), ("limit", 10))), "skills")),
            ("zero_search_names", Js.At(Host.Invoke("skills.search", Js.Obj(("handle", h), ("query", "limit-probe"), ("limit", 0))), "skills")),
            ("default_prompt", Js.At(Host.Invoke("skills.prompt", Js.Obj(("handle", h))), "prompt")),
            ("zero_prompt", Js.At(Host.Invoke("skills.prompt", Js.Obj(("handle", h), ("max_items", 0))), "prompt")),
            ("explicit_prompt_contains_last_skill", p41.Contains("- **limit-probe-40**: Description 40", StringComparison.Ordinal)),
            ("negative_search_error", negSearchErr),
            ("negative_prompt_error", negPromptErr));
        Host.Invoke("handle.close", Js.Obj(("handle", h)));
    }

    private static JsonNode? Phase4PromptHelpers(Ctx c)
    {
        var assembled = Js.Clone(Js.At(Host.Invoke(
            "prompt.assemble",
            Js.Obj(
                ("base_instructions", "Base rules"),
                ("subagents", Js.Arr(Js.Obj(("name", "researcher"), ("description", "Find sources")))),
                ("context_projections", Js.Arr(Js.Obj(("key", "ticket"), ("value", "T-42")))),
                ("context_block", "Context tools available"))), "prompt"));
        var cacheable = Js.Clone(Js.At(Host.Invoke(
            "model.cacheable_text",
            Js.Obj(("content", "stable instructions"))), "block"));
        return Js.Obj(
            ("assembled_prompt", assembled),
            ("cacheable_block", cacheable));
    }

    private static void Phase4SecurityPolicy(Ctx c)
    {
        var defP = Phase4Handle(Host.Invoke("permissions.create", Js.Obj()));
        var permH = Phase4Handle(Host.Invoke(
            "permissions.create",
            Js.Obj(("rules", Js.Arr(Js.Obj(("paths", Js.Arr("/safe/*")), ("operations", Js.Arr("read")), ("mode", "allow")))), ("default_mode", "deny"))));
        var dpH = Phase4Handle(Host.Invoke(
            "data_policy.create",
            Js.Obj(
                ("rules", Js.Arr(Js.Obj(("agent_pattern", "worker"), ("source_tool_pattern", "fetch"), ("target_tool_pattern", "summarize"), ("mode", "allow")))),
                ("default_mode", "deny"),
                ("mask_secrets", true),
                ("mask_pii", true))));
        var defDpH = Phase4Handle(Host.Invoke("data_policy.create", Js.Obj()));
        var dec = Host.Invoke(
            "permissions.explain_file_tool",
            Js.Obj(("handle", permH), ("tool_name", "read"), ("path", "/safe/config")));
        // Note (Rust): check permissions.check vs check_file_tool!
        _ = dec;
        var permDefAllow = Js.Clone(Js.At(Host.Invoke(
            "permissions.check",
            Js.Obj(("handle", defP), ("operation", "read"), ("path", "/unmatched"))), "allowed"));
        var permExpCheck = Host.Invoke(
            "permissions.check",
            Js.Obj(("handle", permH), ("operation", "read"), ("path", "/safe/config")));
        var permDefDeny = Js.Clone(Js.At(Host.Invoke(
            "permissions.check",
            Js.Obj(("handle", permH), ("operation", "write"), ("path", "/unmatched"))), "allowed"));
        var dpAllow = Js.Clone(Js.At(Host.Invoke(
            "data_policy.check",
            Js.Obj(("handle", dpH), ("agent_name", "worker"), ("source_tool", "fetch"), ("target_tool", "summarize"))), "allowed"));
        var dpDeny = Js.Clone(Js.At(Host.Invoke(
            "data_policy.check",
            Js.Obj(("handle", dpH), ("agent_name", "worker"), ("source_tool", "other"), ("target_tool", "summarize"))), "allowed"));
        var dpOmitted = Js.Clone(Js.At(Host.Invoke(
            "data_policy.check",
            Js.Obj(("handle", defDpH), ("agent_name", "worker"), ("source_tool", "source"), ("target_tool", "target"))), "allowed"));
        var normSan = Host.Invoke(
            "data_policy.normalize_callback_result",
            Js.Obj(("action", "sanitize"), ("result", Js.Obj(("allowed", true), ("sanitized_payload", "sanitized")))));
        var policyPayloadLengthUtf8 =
            Js.Clone(Js.At(Host.Invoke("data_policy.payload_length", Js.Obj(("payload", "é🙂"))), "payload_length"));
        var normOk = Host.Invoke(
            "data_policy.normalize_callback_result",
            Js.Obj(("action", "authorize"), ("result", Js.Obj(("allowed", true)))));
        var normNo = Host.Invoke(
            "data_policy.normalize_callback_result",
            Js.Obj(("action", "authorize"), ("result", Js.Obj(("allowed", false)))));
        var sanitized = Js.Clone(Js.At(Host.Invoke(
            "data_policy.sanitize",
            Js.Obj(("handle", dpH), ("payload", "password=hunter2 alice@example.com"))), "sanitized"));
        var mH = Phase4Handle(Host.Invoke(
            "security.masker.create",
            Js.Obj(("known_secrets", Js.Arr()), ("session_id", "session-a"), ("tenant_id", "tenant-a"), ("default_ttl_secs", 60))));
        var sRef = Js.Str(Js.At(Host.Invoke(
            "security.masker.register",
            Js.Obj(("handle", mH), ("secret", "secret-value"), ("provenance", "conformance"))), "reference")) ?? "";
        var mInfo = Host.Invoke("security.masker.info", Js.Obj(("handle", mH)));
        var mHas = Js.Clone(Js.At(Host.Invoke(
            "security.masker.has",
            Js.Obj(("handle", mH), ("token", sRef))), "has_token"));
        var mVal = Js.Clone(Js.At(Host.Invoke(
            "security.masker.valid",
            Js.Obj(("handle", mH), ("token", sRef))), "valid"));
        var mRes = Js.Clone(Js.At(Host.Invoke(
            "security.masker.resolve",
            Js.Obj(("handle", mH), ("token", sRef), ("principal", "agent"), ("target_tool", "*"), ("argument_path", "*"))), "secret"));

        c.SecurityResults = Js.Obj(
            ("permissions_default_allow", permDefAllow),
            ("permissions_explicit_allow", Js.At(permExpCheck, "allowed")),
            ("permissions_default_deny", permDefDeny),
            ("permissions_explain_source", Js.At(permExpCheck, "source")),
            ("permissions_matched_pattern", Js.At(permExpCheck, "matched_pattern")),
            ("policy_explicit_allow", dpAllow),
            ("policy_default_deny", dpDeny),
            ("policy_omitted_default_allow", dpOmitted),
            ("policy_callback_payload_allowed", Js.At(normOk, "allowed")),
            ("policy_callback_payload_denied", Js.At(normNo, "allowed")),
            ("policy_callback_payload_length_utf8", policyPayloadLengthUtf8),
            ("policy_callback_sanitized", Js.At(normSan, "sanitized_payload")),
            ("policy_callback_missing_context_is_null", true),
            ("sanitized", sanitized),
            ("masker_session_id", Js.At(mInfo, "session_id")),
            ("masker_tenant_id", Js.At(mInfo, "tenant_id")),
            ("masker_default_ttl_secs", Js.At(mInfo, "default_ttl_secs")),
            ("masker_token_present", mHas),
            ("masker_token_valid", mVal),
            ("masker_resolved_secret", mRes));
        foreach (var h in new[] { defP, permH, dpH, defDpH, mH })
        {
            Host.Invoke("handle.close", Js.Obj(("handle", h)));
        }
    }

    private static void Phase4DataPlaneTables(Ctx c)
    {
        var objH = Phase4Handle(Host.Invoke("data.object.create", Js.Obj()));
        var objRef = Js.Str(Js.At(Host.Invoke(
            "data.object.store",
            Js.Obj(("handle", objH), ("text", "portable object payload"))), "reference")) ?? "";
        var objText = Js.Clone(Js.At(Host.Invoke(
            "data.object.get_str",
            Js.Obj(("handle", objH), ("reference", objRef))), "text"));
        var objMissingNull = Js.At(Host.Invoke(
            "data.object.get",
            Js.Obj(("handle", objH), ("reference", "missing-object-reference"))), "bytes") is null;
        var objContains = Js.Clone(Js.At(Host.Invoke(
            "data.object.contains",
            Js.Obj(("handle", objH), ("reference", objRef))), "contains"));
        var objBeforeDel = Js.Clone(Js.At(Host.Invoke("data.object.len", Js.Obj(("handle", objH))), "count"));
        var binRef = Js.Str(Js.At(Host.Invoke(
            "data.object.store",
            Js.Obj(("handle", objH), ("bytes", Js.Arr(255, 0)))), "reference")) ?? "";
        var binNotText = Js.At(Host.Invoke(
            "data.object.get_str",
            Js.Obj(("handle", objH), ("reference", binRef))), "text") is null;
        var objBinDel = Js.Clone(Js.At(Host.Invoke(
            "data.object.delete",
            Js.Obj(("handle", objH), ("reference", binRef))), "deleted"));
        var objAfterDel = Js.Clone(Js.At(Host.Invoke("data.object.len", Js.Obj(("handle", objH))), "count"));
        Host.Invoke("data.object.clear", Js.Obj(("handle", objH)));
        var objAfterClear = Js.Clone(Js.At(Host.Invoke("data.object.len", Js.Obj(("handle", objH))), "count"));

        var blobDir = UniqueTempDir("ish-conformance-blob-");
        var blH = Phase4Handle(Host.Invoke(
            "data.blob.create",
            Js.Obj(("directory", blobDir))));
        var blob = Host.Invoke(
            "data.blob.store",
            Js.Obj(("handle", blH), ("text", "portable blob payload"), ("mime_type", "text/plain"), ("filename", "conformance.txt")));
        var blobRef = Js.Str(Js.At(blob, "reference")) ?? "";
        var cacheBefore = Host.Invoke("data.blob.cache_stats", Js.Obj(("handle", blH)));
        var defBlobRef = Js.Str(Js.At(Host.Invoke(
            "data.blob.store",
            Js.Obj(("handle", blH), ("text", "default mime payload"))), "reference")) ?? "";
        var blobMeta = Js.Clone(Js.At(Host.Invoke(
            "data.blob.metadata",
            Js.Obj(("handle", blH), ("reference", blobRef))), "metadata"));
        var blobPath = Js.Str(Js.At(Host.Invoke(
            "data.blob.path",
            Js.Obj(("handle", blH), ("reference", blobRef))), "path")) ?? "";
        var pathMatches = Js.Str(Js.At(blobMeta, "path")) == blobPath
            && (File.Exists(blobPath) || Directory.Exists(blobPath));
        var blobContains = Js.Clone(Js.At(Host.Invoke(
            "data.blob.contains",
            Js.Obj(("handle", blH), ("reference", blobRef))), "contains"));
        var blobText = Phase4BytesText(Js.At(Host.Invoke(
            "data.blob.get",
            Js.Obj(("handle", blH), ("reference", blobRef))), "bytes"));
        var defMime = Js.Clone(Js.Get(Host.Invoke(
            "data.blob.metadata",
            Js.Obj(("handle", blH), ("reference", defBlobRef))), "metadata", "mime_type"));
        Host.Invoke("data.blob.clear", Js.Obj(("handle", blH)));
        var cacheAfter = Host.Invoke("data.blob.cache_stats", Js.Obj(("handle", blH)));
        var containsAfter = Js.Clone(Js.At(Host.Invoke(
            "data.blob.contains",
            Js.Obj(("handle", blH), ("reference", blobRef))), "contains"));

        var zH = Phase4Handle(Host.Invoke(
            "data.blob.create",
            Js.Obj(("directory", Path.Combine(blobDir, "zero-cache")), ("cache_capacity_bytes", 0))));
        var zRef = Js.Str(Js.At(Host.Invoke(
            "data.blob.store",
            Js.Obj(("handle", zH), ("text", "uncached blob"), ("mime_type", "text/plain"))), "reference")) ?? "";
        var ovrStats = Host.Invoke("data.blob.cache_stats", Js.Obj(("handle", zH)));
        var ovrText = Phase4BytesText(Js.At(Host.Invoke("data.blob.get", Js.Obj(("handle", zH), ("reference", zRef))), "bytes"));

        var maxH = Phase4Handle(Host.Invoke(
            "data.blob.create",
            Js.Obj(("directory", Path.Combine(blobDir, "max-cache")), ("cache_capacity_bytes", 9007199254740991UL))));
        var maxCap = Js.Clone(Js.At(Host.Invoke("data.blob.cache_stats", Js.Obj(("handle", maxH))), "cache_capacity_bytes"));
        var rejectsNeg = Phase4IsErr(() => Host.Invoke(
            "data.blob.create",
            Js.Obj(("directory", Path.Combine(blobDir, "neg")), ("cache_capacity_bytes", -1))));
        var rejectsUnsafe = Phase4IsErr(() => Host.Invoke(
            "data.blob.create",
            Js.Obj(("directory", Path.Combine(blobDir, "unsafe")), ("cache_capacity_bytes", 9007199254740992UL))));

        var spH = Phase4Handle(Host.Invoke("scratchpad.create", Js.Obj(("node_id", "node-a"))));
        Host.Invoke(
            "scratchpad.set",
            Js.Obj(("handle", spH), ("key", "task"), ("value", Js.Obj(("phase", 1))), ("timestamp", 10)));
        Host.Invoke(
            "scratchpad.merge",
            Js.Obj(("handle", spH), ("entries", Js.Obj(("task", Js.Obj(("value", Js.Obj(("phase", 0))), ("timestamp", 9), ("node_id", "node-b")))))));
        Host.Invoke(
            "scratchpad.merge",
            Js.Obj(("handle", spH), ("entries", Js.Obj(("task", Js.Obj(("value", Js.Obj(("phase", 2))), ("timestamp", 10), ("node_id", "node-z")))))));
        Host.Invoke(
            "scratchpad.merge",
            Js.Obj(("handle", spH), ("entries", Js.Obj(("task", Js.Obj(("value", Js.Obj(("phase", 3))), ("timestamp", 10), ("node_id", "node-y")))))));
        var spVal = Js.Clone(Js.At(Host.Invoke("scratchpad.get", Js.Obj(("handle", spH), ("key", "task"))), "value"));
        var spExp = Js.Clone(Js.At(Host.Invoke("scratchpad.export", Js.Obj(("handle", spH))), "task"));

        c.DataPlaneResults = Js.Obj(
            ("object_text", objText),
            ("object_missing_is_null", objMissingNull),
            ("object_contains", objContains),
            ("object_count_before_delete", objBeforeDel),
            ("object_binary_is_not_text", binNotText),
            ("object_binary_deleted", objBinDel),
            ("object_count_after_delete", objAfterDel),
            ("object_count_after_clear", objAfterClear),
            ("blob_text", blobText),
            ("blob_mime_type", Js.At(blobMeta, "mime_type")),
            ("blob_default_mime_type", defMime),
            ("blob_cache_capacity_bytes", Js.At(cacheBefore, "cache_capacity_bytes")),
            ("blob_cached_bytes_before_clear", Js.At(cacheBefore, "cached_bytes")),
            ("blob_path_matches_metadata", pathMatches),
            ("blob_contains", blobContains),
            ("blob_cached_bytes_after_clear", Js.At(cacheAfter, "cached_bytes")),
            ("blob_contains_after_clear", containsAfter),
            ("blob_override_capacity_bytes", Js.At(ovrStats, "cache_capacity_bytes")),
            ("blob_override_cached_bytes", Js.At(ovrStats, "cached_bytes")),
            ("blob_override_text", ovrText),
            ("blob_max_capacity_bytes", maxCap),
            ("blob_rejects_negative_capacity", rejectsNeg),
            ("blob_rejects_unsafe_capacity", rejectsUnsafe),
            ("scratchpad_value", spVal),
            ("scratchpad_timestamp", Js.At(spExp, "timestamp")),
            ("scratchpad_node_id", Js.At(spExp, "node_id")));
        foreach (var h in new[] { spH, maxH, zH, blH, objH })
        {
            Host.Invoke("handle.close", Js.Obj(("handle", h)));
        }
        c.TempGuards.Add(new TempDirGuard(blobDir));
    }

    /// <summary>`file://...` URL (up to the first `]`) of the offload text as a local path, like `Url::parse(..).to_file_path()`.</summary>
    private static string? Phase4OffloadArtifactPath(string offloaded)
    {
        var start = offloaded.IndexOf("file://", StringComparison.Ordinal);
        if (start < 0) return null;
        var rest = offloaded[start..];
        var end = rest.IndexOf(']');
        var url = end < 0 ? rest : rest[..end];
        if (!Uri.TryCreate(url, UriKind.Absolute, out var uri) || !uri.IsFile) return null;
        if (!(string.IsNullOrEmpty(uri.Host) || uri.Host == "localhost")) return null;
        return uri.LocalPath;
    }

    private static void Phase4PortableRustHelpers(Ctx c)
    {
        var probes = Js.AsArray(Js.At(c.TestCase, "abi_validation_probes"))?.Select(Js.Clone).ToList() ?? new List<JsonNode?>();
        var validationRows = new JsonArray();
        foreach (var probe in probes)
        {
            var operation = Js.Str(Js.At(probe, "operation")) ?? "";
            var payload = Js.Clone(Js.At(probe, "payload"));
            var validation = Host.Invoke(
                "abi.validate",
                Js.Obj(("operation", operation), ("payload", payload)));
            validationRows.Add(Js.Obj(
                ("operation", operation),
                ("probe_id", Js.At(probe, "probe_id")),
                ("validation", validation)));
        }
        c.AbiValidationProbeResults = validationRows;
        var bmH = Phase4Handle(Host.Invoke("bm25.create", Js.Obj(("k1", 1.2), ("b", 0.4))));
        var permH = Phase4Handle(Host.Invoke(
            "permissions.create",
            Js.Obj(("rules", Js.Arr(Js.Obj(("paths", Js.Arr("secret/**")), ("operations", Js.Arr("read")), ("mode", "deny")))), ("default_mode", "allow"))));
        var envDir = UniqueTempDir("ish-conformance-env-");
        var srcPath = Path.Combine(envDir, "source.txt");
        File.WriteAllText(srcPath, "environment baseline");
        var fp = Host.Invoke(
            "env.fingerprint",
            Js.Obj(("base_dir", envDir), ("max_files", 1)));
        var emptyFp = Host.Invoke(
            "env.fingerprint",
            Js.Obj(("base_dir", envDir), ("max_files", 0)));
        var maxSafeFp = Host.Invoke(
            "env.fingerprint",
            Js.Obj(("base_dir", envDir), ("max_files", 9007199254740991UL)));
        var unchanged = Js.Clone(Js.At(Host.Invoke(
            "env.verify",
            Js.Obj(("base_dir", envDir), ("file_hashes", Js.At(fp, "file_hashes")))), "drift"));
        File.WriteAllText(srcPath, "environment changed");
        var modified = Js.Clone(Js.At(Host.Invoke(
            "env.verify",
            Js.Obj(("base_dir", envDir), ("file_hashes", Js.At(fp, "file_hashes")))), "drift"));
        File.Delete(srcPath);
        var deleted = Js.Clone(Js.At(Host.Invoke(
            "env.verify",
            Js.Obj(("base_dir", envDir), ("file_hashes", Js.At(fp, "file_hashes")))), "drift"));
        JsonNode? unknownErr = Phase4ErrMessage(() => Host.Invoke("not.a.real.operation", Js.Obj())) is { } unknownMessage
            ? JsonValue.Create(unknownMessage)
            : null;
        var rejectsNegMf = Phase4IsErr(() => Host.Invoke(
            "env.fingerprint",
            Js.Obj(("base_dir", envDir), ("max_files", -1))));
        var rejectsUnsafeMf = Phase4IsErr(() => Host.Invoke(
            "env.fingerprint",
            Js.Obj(("base_dir", envDir), ("max_files", 9007199254740992UL))));

        var offDir = UniqueTempDir("ish-conformance-offload-");
        var atLimit = Js.Clone(Js.At(Host.Invoke(
            "context.offload_output",
            Js.Obj(("output", "0123456789"), ("max_bytes", 10), ("directory", offDir))), "offloaded"));
        var offloaded = Js.Str(Js.At(Host.Invoke(
            "context.offload_output",
            Js.Obj(("output", "0123456789"), ("max_bytes", 4), ("directory", offDir), ("entity_name", "parity"), ("span_id", "probe"), ("preview_chars", 3))), "offloaded")) ?? "";
        var artPath = Phase4OffloadArtifactPath(offloaded);
        var artMatches = false;
        if (artPath is not null)
        {
            try
            {
                artMatches = File.ReadAllText(artPath, new UTF8Encoding(false, true)) == "0123456789";
            }
            catch (Exception e) when (e is IOException or UnauthorizedAccessException or DecoderFallbackException or ArgumentException or NotSupportedException)
            {
                artMatches = false;
            }
        }
        var prevMatches =
            offloaded.Contains("10 bytes offloaded", StringComparison.Ordinal) && offloaded.Contains("Preview:\n012...", StringComparison.Ordinal);
        var rejNegOff = Phase4IsErr(() => Host.Invoke(
            "context.offload_output",
            Js.Obj(("output", "x"), ("max_bytes", -1), ("directory", offDir))));
        var rejNegPrev = Phase4IsErr(() => Host.Invoke(
            "context.offload_output",
            Js.Obj(("output", "x"), ("max_bytes", 0), ("directory", offDir), ("preview_chars", -1))));
        JsonNode? invOutErr = Phase4ErrMessage(() => Host.Invoke(
            "context.offload_output",
            Js.Obj(("output", 3), ("directory", offDir)))) is { } invOutMessage
            ? JsonValue.Create(invOutMessage)
            : null;

        var firstId = Js.Clone(Js.At(Host.Invoke(
            "bm25.add",
            Js.Obj(("handle", bmH), ("text", "Aster deployment rollback"), ("metadata", Js.Obj(("tag", "ops"))))), "doc_id"));
        Host.Invoke("bm25.add", Js.Obj(("handle", bmH), ("text", "Beta incident")));
        var tokens = Js.Clone(Js.At(Host.Invoke(
            "bm25.tokenize",
            Js.Obj(("handle", bmH), ("text", "Aster BETA_2"))), "tokens"));
        var docCount = Js.Clone(Js.At(Host.Invoke("bm25.num_docs", Js.Obj(("handle", bmH))), "num_docs"));
        var searchHits = Js.AsArray(Js.At(Host.Invoke(
            "bm25.search",
            Js.Obj(("handle", bmH), ("query", "aster"), ("top_k", 5))), "results"))
            ?.Select(hit => Js.Clone(Js.At(hit, "doc_id"))).ToList() ?? new List<JsonNode?>();
        var searchMetadata = Js.Clone(Js.At(Js.At(Js.At(Host.Invoke(
            "bm25.search",
            Js.Obj(("handle", bmH), ("query", "aster"), ("top_k", 5))), "results"), 0), "metadata"));

        var pRead = Js.Clone(Js.At(Host.Invoke(
            "permissions.check_file_tool",
            Js.Obj(("handle", permH), ("tool_name", "read_file"), ("path", "secret/api-key"))), "allowed"));
        var pExp = Js.Clone(Js.At(Host.Invoke(
            "permissions.explain_file_tool",
            Js.Obj(("handle", permH), ("tool_name", "read_file"), ("path", "secret/api-key"))), "decision"));
        var pWrite = Js.Clone(Js.At(Host.Invoke(
            "permissions.check_file_tool",
            Js.Obj(("handle", permH), ("tool_name", "write_file"), ("path", "secret/config"))), "allowed"));
        var pUnk = Js.Clone(Js.At(Host.Invoke(
            "permissions.check_file_tool",
            Js.Obj(("handle", permH), ("tool_name", "custom_tool"), ("path", "secret/api-key"))), "allowed"));
        var pUnkExp = Js.Clone(Js.At(Host.Invoke(
            "permissions.explain_file_tool",
            Js.Obj(("handle", permH), ("tool_name", "custom_tool"), ("path", "secret/api-key"))), "decision"));

        var sha = Js.Clone(Js.At(Host.Invoke("crypto.sha256", Js.Obj(("text", "conformance"))), "sha256"));
        var detectsMod = false;
        if (Js.AsArray(Js.At(modified, "source.txt")) is { } modifiedRow)
        {
            // `a.get(1) != fp["file_hashes"].get("source.txt")`: Option comparison (absent == absent).
            var leftHas = modifiedRow.Count > 1;
            var left = leftHas ? modifiedRow[1] : null;
            var fileHashes = Js.At(fp, "file_hashes") as JsonObject;
            var rightHas = fileHashes is not null && fileHashes.ContainsKey("source.txt");
            var right = rightHas ? fileHashes!["source.txt"] : null;
            detectsMod = !(leftHas == rightHas && (!leftHas || Js.Eq(left, right)));
        }
        var detectsDel = Js.Str(Js.At(Js.AsArray(Js.At(deleted, "source.txt")), 1)) == "DELETED";

        var skillHandle = Phase4Handle(Host.Invoke("skills.create", Js.Obj()));
        Host.Invoke(
            "skills.register",
            Js.Obj(
                ("handle", skillHandle), ("name", "release"), ("description", "release checks"),
                ("content", "Run tests before release.")));
        var activation = Host.Invoke(
            "skills.activate_stateless",
            Js.Obj(
                ("handle", skillHandle), ("name", "release"), ("active_skills", Js.Arr("previous")), ("max_active", 1)));
        var skillGetDefault = Host.Raw(
            "skills.get",
            Js.Obj(("handle", skillHandle), ("name", "release")));
        var skillGetDirectory = Host.Raw(
            "skills.get",
            Js.Obj(("handle", skillHandle), ("name", "release"), ("include_directory", true)));
        var providerConfig = Host.Invoke(
            "model.provider.normalize",
            Js.Obj(
                ("provider", "openai_chat"), ("model", "fixture-model"),
                ("base_url", "https://fixture.example/v1///"), ("api_key", "fixture-key"),
                ("max_output_tokens", 128), ("retry_attempts", 2),
                ("prompt_cost_per_million_tokens", 1.0)));
        var sqliteConfig = Host.Invoke(
            "sqlite.dsn.parse",
            Js.Obj(("dsn", "sqlite:///tmp/ish-conformance.db")));
        var percentileConfig = Host.Invoke("statistics.percentiles", Js.Obj(("values", Js.Arr(1, 2, 3, 4))));
        Host.Invoke("handle.close", Js.Obj(("handle", skillHandle)));
        var operationProbes = new JsonObject();
        foreach (var probe in Js.AsArray(Js.At(c.TestCase, "operation_probes"))?.ToList() ?? new List<JsonNode?>())
        {
            var operation = Js.Str(Js.At(probe, "operation")) ?? "";
            var key = Js.Str(Js.At(probe, "key")) ?? operation;
            var payload = Js.Clone(Js.At(probe, "payload"));
            operationProbes[key] = Host.Invoke(operation, payload);
        }
        var centralizedOps = Js.Obj(
            ("skill_activation", Js.Obj(
                ("name", Js.At(activation, "name")), ("content", Js.At(activation, "content")),
                ("active_skills", Js.At(activation, "active_skills")), ("evicted", Js.At(activation, "evicted")))),
            ("model_provider", Js.Obj(
                ("model", Js.At(providerConfig, "model")), ("base_url", Js.At(providerConfig, "base_url")),
                ("api_key", Js.At(providerConfig, "api_key")), ("max_output_tokens", Js.At(providerConfig, "max_output_tokens")),
                ("retry_attempts", Js.At(providerConfig, "retry_attempts")),
                ("prompt_cost_per_million_tokens", Js.At(providerConfig, "prompt_cost_per_million_tokens")))),
            ("sqlite_dsn", Js.Obj(("scheme", Js.At(sqliteConfig, "scheme")), ("path", Js.At(sqliteConfig, "path")))),
            ("percentiles", percentileConfig),
            ("skill_get_directory", Js.Obj(
                ("default_omitted", !(skillGetDefault is JsonObject defaultObject && defaultObject.ContainsKey("directory"))),
                ("requested_included", skillGetDirectory is JsonObject directoryObject && directoryObject.ContainsKey("directory")),
                ("requested_is_null", Js.At(skillGetDirectory, "directory") is null))),
            ("operation_probes", operationProbes));
        c.PortableHelperResults = Js.Obj(
            ("abi_generic_sha256", sha),
            ("abi_generic_unknown_error", unknownErr),
            ("bm25_tokens", tokens),
            ("bm25_doc_count", docCount),
            ("bm25_first_id", firstId),
            ("bm25_search_ids", Js.ArrOf(searchHits)),
            ("bm25_search_metadata", searchMetadata),
            ("permission_file_tool_allowed", pRead),
            ("permission_explanation", pExp),
            ("permission_write_tool_allowed", pWrite),
            ("permission_unknown_tool_allowed", pUnk),
            ("permission_unknown_tool_explanation", pUnkExp),
            ("environment_max_files_one_count", (long)((Js.At(fp, "file_hashes") as JsonObject)?.Count ?? 0)),
            ("environment_max_files_zero_count", (long)((Js.At(emptyFp, "file_hashes") as JsonObject)?.Count ?? 0)),
            ("environment_max_files_safe_boundary_count", (long)((Js.At(maxSafeFp, "file_hashes") as JsonObject)?.Count ?? 0)),
            ("environment_unchanged_empty", unchanged is JsonObject unchangedObject && unchangedObject.Count == 0),
            ("environment_detects_modification", detectsMod),
            ("environment_detects_deletion", detectsDel),
            ("environment_rejects_negative_max_files", rejectsNegMf),
            ("environment_rejects_unsafe_max_files", rejectsUnsafeMf),
            ("context_offload_exact_limit_returns_none", atLimit is null),
            ("context_offload_over_limit_preview_matches", prevMatches),
            ("context_offload_artifact_content_matches", artMatches),
            ("context_offload_rejects_negative_max_bytes", rejNegOff),
            ("context_offload_rejects_negative_preview_chars", rejNegPrev),
            ("context_offload_invalid_output_error", invOutErr),
            ("centralized_ops", centralizedOps));
        if (Js.Str(Js.At(c.TestCase, "id")) == "portable_rust_helper_apis")
        {
            Phase4AsyncDocumentAgui(c);
        }
        if (Js.Str(Js.At(c.TestCase, "id")) is "workflow_spec_validation" or "workflow_fanout_conditional_loop_and_replay")
        {
            Phase4WorkflowGraph(c);
        }
        Host.Invoke("handle.close", Js.Obj(("handle", bmH)));
        Host.Invoke("handle.close", Js.Obj(("handle", permH)));
        c.TempGuards.Add(new TempDirGuard(offDir));
        c.TempGuards.Add(new TempDirGuard(envDir));
    }

    private static void Phase4AsyncDocumentAgui(Ctx c)
    {
        var fleetHandle = Phase4Handle(Host.Invoke("async_jobs.create", Js.Obj()));
        var fleetTools = Js.Clone(Js.At(Host.Invoke("async_job.tool_definitions", Js.Obj()), "tools"));
        var unknown = Host.Invoke(
            "async_jobs.tool_action",
            Js.Obj(
                ("handle", fleetHandle), ("tool_name", "launch_subagent"),
                ("arguments", Js.Obj(("subagent_name", "missing"), ("prompt", "work"))), ("subagents", Js.Arr("worker"))));
        var launched = Host.Invoke(
            "async_jobs.tool_action",
            Js.Obj(
                ("handle", fleetHandle), ("tool_name", "launch_subagent"),
                ("arguments", Js.Obj(("subagent_name", "worker"), ("prompt", "work"))), ("subagents", Js.Arr("worker"))));
        var jobId = Js.Str(Js.Get(launched, "job", "job_id")) ?? "";
        var callbackResult = Host.Invoke(
            "async_jobs.callback_result",
            Js.Obj(
                ("handle", fleetHandle), ("job_id", jobId), ("result", "fixture result")));
        var @checked = Host.Invoke(
            "async_jobs.tool_action",
            Js.Obj(
                ("handle", fleetHandle), ("tool_name", "check_subagent"),
                ("arguments", Js.Obj(("job_id", jobId))), ("subagents", Js.Arr("worker"))));
        var toolNames = new JsonArray();
        foreach (var t in Js.AsArray(fleetTools)?.ToList() ?? new List<JsonNode?>())
        {
            if (Js.Str(Js.At(t, "name")) is { } name) toolNames.Add(name);
        }
        c.PortableHelperResults!["async_delegation"] = Js.Obj(
            ("tool_names", toolNames),
            ("unknown_subagent_text", Js.At(unknown, "text")),
            ("launch_action", Js.At(launched, "action")),
            ("launch_status", Js.Get(launched, "job", "status")),
            ("callback_updated", Js.At(callbackResult, "updated")),
            ("completed_status", Js.At(callbackResult, "status")),
            ("completed_text_contains_result", (Js.Str(Js.At(@checked, "text")) ?? "").Contains("fixture result", StringComparison.Ordinal)));
        Host.Invoke("handle.close", Js.Obj(("handle", fleetHandle)));
        var source =
            "# Release Guide\n\nAlpha describes deployment.\n\nBeta describes rollback.\n";
        var indexHandle = Phase4Handle(Host.Invoke(
            "document_index.create",
            Js.Obj(("source", source), ("format_hint", "markdown"))));
        var indexArgs = Js.Obj(("handle", indexHandle));
        var inspected = Js.Str(Js.At(Host.Invoke("document_index.inspect", Js.Clone(indexArgs)), "output")) ?? "";
        var searched = Js.Str(Js.At(Host.Invoke(
            "document_index.search",
            Js.Obj(("handle", indexHandle), ("query", "deployment"))), "output")) ?? "";
        var compared = Js.Str(Js.At(Host.Invoke("document_index.compare", Js.Obj(("handle", indexHandle), ("queries", Js.Arr(Js.Obj(("label", "deploy"), ("query", "deployment")), Js.Obj(("label", "rollback"), ("query", "rollback")))))), "output")) ?? "";
        var read = Js.Str(Js.At(Host.Invoke(
            "document_index.read",
            Js.Obj(("handle", indexHandle), ("start_line", 1), ("end_line", 2))), "output")) ?? "";
        var indexStats = Host.Invoke("document_index.stats", indexArgs);
        c.PortableHelperResults!["document_index"] = Js.Obj(
            ("format", Js.At(indexStats, "format")), ("inspect_has_section", inspected.Contains("Release Guide", StringComparison.Ordinal)),
            ("search_has_deployment", searched.Contains("deployment", StringComparison.Ordinal)),
            ("compare_has_labels", compared.Contains("deploy:", StringComparison.Ordinal) && compared.Contains("rollback:", StringComparison.Ordinal)),
            ("read_has_title", read.Contains("Release Guide", StringComparison.Ordinal)), ("inspect_calls", Js.At(indexStats, "inspect_calls")),
            ("search_calls", Js.At(indexStats, "search_calls")), ("read_calls", Js.At(indexStats, "read_calls")));
        Host.Invoke("handle.close", Js.Obj(("handle", indexHandle)));
        var streamHandle = Phase4Handle(Host.Invoke("agui.stream.create", Js.Obj()));
        Host.Invoke(
            "agui.stream.emit",
            Js.Obj(("handle", streamHandle), ("event_type", "token"), ("data", Js.Obj(("text", "hello"))), ("timestamp", 123.0)));
        var streamEvent = Host.Invoke("agui.stream.receive", Js.Obj(("handle", streamHandle)));
        Host.Invoke("agui.stream.close", Js.Obj(("handle", streamHandle)));
        var closedEvent = Host.Invoke("agui.stream.receive", Js.Obj(("handle", streamHandle)));
        var closedEmitRejected = Phase4IsErr(() => Host.Invoke(
            "agui.stream.emit",
            Js.Obj(("handle", streamHandle), ("event_type", "done"), ("data", Js.Obj()), ("timestamp", 123.0))));
        c.PortableHelperResults!["agui_stream"] = Js.Obj(
            ("status", Js.At(streamEvent, "status")), ("event_type", Js.Get(streamEvent, "event", "event_type")),
            ("data", Js.Get(streamEvent, "event", "data")), ("sse", Js.At(streamEvent, "sse")),
            ("closed_status", Js.At(closedEvent, "status")), ("closed_emit_rejected", closedEmitRejected));
        Host.Invoke("handle.close", Js.Obj(("handle", streamHandle)));
    }

    /// <summary>A snapshot of the probe's per-step call counts (`probe_state.calls.lock().clone()`).</summary>
    private static Dictionary<string, long> Phase4Calls(WorkflowGraphProbeState probe)
    {
        lock (probe.Gate) return probe.Calls.ToDictionary(kv => kv.Key, kv => (long)kv.Value);
    }

    private static void Phase4WorkflowGraph(Ctx c)
    {
        var graphConnector = new MemoryConnector();
        PersistenceStore graphStore;
        string persistenceHandle;
        try
        {
            graphStore = Host.SharedClient().OpenPersistenceConnector(
                Host.Typed<PersistenceOpenConnectorRequest>(Js.Obj(("mode", "Memory"), ("capacity", 128), ("overflow_policy", "Reject"))),
                graphConnector.Handler(),
                null);
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
        using (graphStore)
        {
            try
            {
                persistenceHandle = graphStore.HandleId();
            }
            catch (IshException error)
            {
                throw InvokeError.From(error);
            }
            var graph = Js.Parse("""
                {
                    "entry": "start", "max_steps": 24,
                    "nodes": [
                        {"id":"start","kind":"step","handler":"noop"},
                        {"id":"map","kind":"map_fan_out","handler":"map_item","items_path":"items","output_key":"mapped","max_concurrency":2},
                        {"id":"fork","kind":"step","handler":"noop"},
                        {"id":"branch_a","kind":"step","handler":"branch_a"},
                        {"id":"branch_b","kind":"step","handler":"branch_b"},
                        {"id":"join","kind":"step","handler":"noop","join":true},
                        {"id":"draft","kind":"step","handler":"draft","max_visits":2},
                        {"id":"verify","kind":"step","handler":"noop"}
                    ],
                    "edges":{"start":["map"],"map":["fork"],"branch_a":["join"],"branch_b":["join"],"join":["draft"],"draft":["verify"]},
                    "parallel_edges":{"fork":["branch_a","branch_b"]},
                    "conditional_edges":{"verify":{"branches":[{"when":{"all":[{"op":"lt","path":"score","value":0.8},{"op":"gte","path":"score","value":0.0}]},"to":"draft"}],"default":"END"}},
                    "reducers":{"ordered":"append","sum":"sum"}
                }
                """);
            var request = Js.Obj(
                ("handle", persistenceHandle),
                ("workflow_id", "conformance-graph-run"),
                ("graph", graph),
                ("initial_state", Js.Obj(("items", Js.Arr("first", "second", "third")), ("score", Js.Parse("0.0")))));
            var probeState = new WorkflowGraphProbeState();
            JsonNode? RunGraph() => GraphRun(request, probeState);
            var graphResult = RunGraph();
            var callsAfterFirst = Phase4Calls(probeState);
            var replayResult = RunGraph();
            var callsAfterReplay = Phase4Calls(probeState);
            static long CallCount(Dictionary<string, long> counts, string key) => counts.TryGetValue(key, out var n) ? n : 0;
            var evidence = Js.Clone(c.PortableHelperResults) as JsonObject ?? new JsonObject();
            evidence["workflow_execution"] = Js.Obj(
                ("status", Js.At(graphResult, "status")),
                ("state", Js.At(graphResult, "state")),
                ("step_calls", callsAfterFirst.Values.Sum()),
                ("replay_state_matches", Js.Eq(Js.At(replayResult, "state"), Js.At(graphResult, "state"))),
                ("replay_added_calls", callsAfterReplay.Values.Sum() - callsAfterFirst.Values.Sum()),
                ("map_calls", CallCount(callsAfterReplay, "map_item")),
                ("branch_a_calls", CallCount(callsAfterReplay, "branch_a")),
                ("branch_b_calls", CallCount(callsAfterReplay, "branch_b")),
                ("draft_calls", CallCount(callsAfterReplay, "draft")));
            if (Js.Str(Js.At(c.TestCase, "id")) == "workflow_fanout_conditional_loop_and_replay")
            {
                JsonNode ApprovalTrial(string handle, string workflowId)
                {
                    var approvalGraph = Js.Parse("""
                        {
                            "entry":"prepare",
                            "nodes":[
                                {"id":"prepare","kind":"step","handler":"prepare"},
                                {"id":"deploy","kind":"step","handler":"deploy","requires_approval":true}
                            ],
                            "edges":{"prepare":["deploy"],"deploy":["END"]}
                        }
                        """);
                    var trialRequest = Js.Obj(
                        ("handle", handle), ("workflow_id", workflowId), ("graph", approvalGraph), ("initial_state", Js.Obj()));
                    var probe = new WorkflowGraphProbeState();
                    JsonNode? Run() => GraphRun(trialRequest, probe);
                    var pending = Run();
                    Host.Invoke(
                        "workflow.approve",
                        Js.Obj(("handle", handle), ("snapshot_id", Js.At(pending, "snapshot_id"))));
                    var resumed = Run();
                    long afterResume = Phase4Calls(probe).Values.Sum();
                    var replayed = Run();
                    long total = Phase4Calls(probe).Values.Sum();
                    return Js.Obj(
                        ("pause_status", Js.At(pending, "status")), ("approval_node", Js.At(pending, "node_id")),
                        ("pre_approval_callback_count", 1), ("resume_status", Js.At(resumed, "status")),
                        ("post_resume_callback_count", afterResume), ("replay_status", Js.At(replayed, "status")),
                        ("replay_added_calls", total - afterResume));
                }
                var sqliteHandle = Js.Str(Js.At(Host.Invoke("persistence.create", Js.Obj(("mode", "Memory"))), "handle"))
                    ?? throw new InvokeError("SQLite persistence handle missing");
                var approvalEvidence = Js.Obj(
                    ("connector", ApprovalTrial(persistenceHandle, "conformance-graph-approval-connector")),
                    ("sqlite", ApprovalTrial(sqliteHandle, "conformance-graph-approval-sqlite")));
                Host.Invoke("handle.close", Js.Obj(("handle", sqliteHandle)));
                evidence["workflow_approval_replay"] = approvalEvidence;
            }
            c.PortableHelperResults = evidence;
            Host.Invoke("handle.close", Js.Obj(("handle", persistenceHandle)));
        }
    }
}
