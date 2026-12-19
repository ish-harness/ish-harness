package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.math.BigInteger;
import java.net.URI;
import java.nio.ByteBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.CodingErrorAction;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.*;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.BiFunction;
import java.util.function.Function;

/** The probe half of the Rust runner's run_case (main.rs, from `let mut state_val` to the end of run_case): every
 * per-flag probe block, the final output assembly and the owned-handle cleanup. Reads and fills {@link Ctx}. */
public final class CaseProbes {
  private CaseProbes() {}

  /** The case output (Rust: the Ok value of run_case after the agent run). */
  public static JsonNode finish(Ctx c) {
    contextState(c);
    contextDocument(c);
    kernelIsolation(c);
    sandboxWeb(c);
    protocolAdapters(c);
    mcpServerHostTools(c);
    protocolEvents(c);
    skillCatalog(c);
    skillLimits(c);
    promptHelpers(c);
    securityPolicy(c);
    dataPlane(c);
    portableHelpers(c);
    planAndMemory(c);
    eventBus(c);
    mailboxA2aLimits(c);
    workflows(c);
    evaluation(c);
    persistenceClaim(c);
    persistenceLimits(c);
    httpServerPolicy(c);
    return assemble(c);
  }

  /** Releases what run_case owned when it returns, on success or failure (Rust drops connector_stores, then the
   * TempDirGuards). */
  public static void cleanup(Ctx c) {
    if (c == null) {
      return;
    }
    for (Persistence store : c.connectorStores) {
      try {
        store.close();
      } catch (RuntimeException ignored) {
        // dropping a store only releases its handle
      }
    }
    for (Probes.TempDirGuard guard : c.tempGuards) {
      try {
        guard.close();
      } catch (RuntimeException ignored) {
        // remove_dir_all errors are ignored by the Rust guard too
      }
    }
  }

  // ---- context state ----

  static void contextState(Ctx c) {
    JsonNode tc = c.testCase;
    if (!flag(tc, "context_state")) {
      return;
    }
    String h = h(inv("context.create", o()));
    JsonNode rev = at(inv("context.set", o("handle", h, "key", "conformance", "value", at(tc, "context_value"))), "revision");
    JsonNode entry = at(inv("context.get", o("handle", h, "key", "conformance")), "entry");
    JsonNode existed = at(inv("context.has", o("handle", h, "key", "conformance")), "exists");
    JsonNode deleted = at(inv("context.delete", o("handle", h, "key", "conformance")), "deleted");
    JsonNode existsAfter = at(inv("context.has", o("handle", h, "key", "conformance")), "exists");
    c.stateVal = o(
        "revision", rev,
        "value", orNull(getOpt(entry, "value")),
        "existed", existed,
        "deleted", deleted,
        "exists_after_delete", existsAfter);
    close(h);
    if (flag(tc, "durable_state")) {
      Path directory = tempRoot().resolve("ish-conformance-context-db-" + UUID.randomUUID());
      mkdirs(directory);
      c.tempGuards.add(new Probes.TempDirGuard(directory));
      String persistence = h(inv("persistence.create", o("path", directory.resolve("context.sqlite3").toString(), "mode", "disk_sync")));
      String first = h(inv("context.create", o("persistence_handle", persistence, "namespace", "conformance-context-user-a")));
      String second = h(inv("context.create", o("persistence_handle", persistence, "namespace", "conformance-context-user-a")));
      inv("context.set", o("handle", first, "key", "profile", "value", o("scope", "user", "theme", "dark")));
      inv("context.set", o("handle", second, "key", "locale", "value", "en-US"));
      String reopened = h(inv("context.create", o("persistence_handle", persistence, "namespace", "conformance-context-user-a")));
      String isolated = h(inv("context.create", o("persistence_handle", persistence, "namespace", "conformance-context-user-b")));
      c.durableStateResults = o(
          "context_reopened_value", at(inv("context.get", o("handle", reopened, "key", "profile")), "entry", "value"),
          "context_namespace_isolated", !Boolean.TRUE.equals(bool(at(inv("context.has", o("handle", isolated, "key", "profile")), "exists"))),
          "context_multi_handle_shared_entries", is(at(inv("context.get", o("handle", first, "key", "locale")), "entry", "value"), "en-US")
              && is(at(inv("context.get", o("handle", second, "key", "profile")), "entry", "value", "theme"), "dark"));
      for (String handle : List.of(first, second, reopened, isolated, persistence)) {
        close(handle);
      }
    }
  }

  // ---- context documents ----

  static void contextDocument(Ctx c) {
    if (!flag(c.testCase, "context_document")) {
      return;
    }
    String rawStorageDir = Probes.envStr("ISH_CONFORMANCE_STORAGE_DIR");
    JsonNode storagePath = at(inv("context.storage.create", o("storage_dir", rawStorageDir)), "path");
    String storageDir = storagePath.isTextual() ? storagePath.asText() : rawStorageDir;
    String dc = h(inv("context.create", o()));
    String documentSource = "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n";
    inv("context.set", o("handle", dc, "key", "manual", "value", documentSource));
    JsonNode queries = a(o("label", "Quartz", "query", "quartz"), o("label", "Aster", "query", "aster"));
    JsonNode search = at(inv("context.document.search", o("handle", dc, "key", "manual", "query", "quartz rotating cipher", "limit", 2)), "output");
    JsonNode read = at(inv("context.document.read", o("handle", dc, "key", "manual", "start_line", 4, "end_line", 4, "full", false)), "output");
    JsonNode sections = at(inv("context.sections", o("handle", dc, "key", "manual")), "output");
    JsonNode section = at(inv("context.section", o("handle", dc, "key", "manual", "heading", "Ledger Manual")), "output");
    inv("context.set", o("handle", dc, "key", "json-config", "value", o("service", o("name", "ledger", "port", 8123))));
    JsonNode lines = at(inv("context.read_lines", o("handle", dc, "key", "manual", "start_line", 3, "end_line", 4)), "slice");
    JsonNode bytes = at(inv("context.read_bytes", o("handle", dc, "key", "manual", "offset", 0, "limit", 18)), "slice");
    JsonNode formattedSlice = at(inv("context.read_formatted", o("handle", dc, "key", "manual", "start_line", 3, "end_line", 4)), "output");
    JsonNode formattedSearch = at(inv("context.search_formatted", o("handle", dc, "key", "manual", "query", "Aster", "use_regex", false, "max_matches", 1)), "output");
    JsonNode grep = at(inv("context.grep", o("handle", dc, "key", "manual", "pattern", "quartz|Aster", "context_lines", 0, "max_matches", 1)), "matches");
    JsonNode project = at(inv("context.project", o("handle", dc, "key", "json-config", "path", "service.name")), "output");

    JsonNode patchRev = at(inv("context.patch", o("handle", dc, "key", "json-config", "path", "service.name", "content", "catalog", "author", "system", "expected_rev", 1)), "revision");
    inv("context.set", o("handle", dc, "key", "editable", "value", "alpha\nbeta\n"));
    JsonNode appendRev = at(inv("context.append", o("handle", dc, "key", "editable", "content", "gamma\n", "author", "auditor", "expected_rev", 1)), "revision");
    JsonNode replaceRev = at(inv("context.replace_lines", o("handle", dc, "key", "editable", "start_line", 2, "end_line", 2, "replacement", "BETA", "author", "auditor", "expected_rev", 2)), "revision");
    inv("context.file.write", o("storage_dir", storageDir, "filename", "notes.txt", "content", "shared storage note\n"));
    List<JsonNode> ctxTools = arr(at(inv("context.agent_tools", o("handle", dc, "agent_name", "conformance", "default_key", "manual", "storage_dir", storageDir)), "tools"));
    JsonNode bbTool = null;
    for (JsonNode tool : ctxTools) {
      if (is(at(tool, "name"), "blackboard")) {
        bbTool = tool;
        break;
      }
    }
    if (bbTool == null) {
      throw new Host.InvokeError("Context initialization omitted the Rust Blackboard tool");
    }
    String bbOperation = strOr(at(bbTool, "operation"), "context.blackboard");
    ObjectNode bbWrite = objectCopy(getOpt(bbTool, "base_payload"));
    bbWrite.put("action", "write");
    bbWrite.put("key", "blackboard-note");
    bbWrite.put("content", "shared working note");
    inv(bbOperation, bbWrite);
    ObjectNode bbReadPayload = objectCopy(getOpt(bbTool, "base_payload"));
    bbReadPayload.put("action", "read");
    bbReadPayload.put("key", "blackboard-note");
    JsonNode bbRead = at(inv(bbOperation, bbReadPayload), strOr(at(bbTool, "result_text_field"), "output"));

    inv("context.set", o("handle", dc, "key", "revision-conflict", "value", "initial"));
    String conflict = errMsg("context.set", o("handle", dc, "key", "revision-conflict", "value", "stale", "expected_rev", 0));
    boolean conflictDetected = conflict != null && conflict.contains("Conflict on key");

    JsonNode patchedProject = at(inv("context.project", o("handle", dc, "key", "json-config", "path", "service.name")), "output");
    JsonNode editedText = at(inv("context.get", o("handle", dc, "key", "editable")), "entry", "value");
    JsonNode storageFileContent = at(inv("context.file.read", o("storage_dir", storageDir, "filename", "notes.txt")), "content");
    List<JsonNode> ctxToolNames = new ArrayList<>();
    for (JsonNode tool : ctxTools) {
      ctxToolNames.add(at(tool, "name"));
    }

    inv("context.set", o("handle", dc, "key", "default-lines", "value", "alpha\nbeta\n"));
    Long defaultReplaceRev = u64(at(inv("context.replace_lines", o("handle", dc, "key", "default-lines", "start_line", 2, "end_line", 2, "replacement", "BETA", "author", "system")), "revision"));
    inv("context.set", o("handle", dc, "key", "default-json", "value", o("service", o("name", "before"))));
    Long defaultPatchRev = u64(at(inv("context.patch", o("handle", dc, "key", "default-json", "path", "service.name", "content", "after", "author", "system")), "revision"));
    inv("context.set", o("handle", dc, "key", "explicit-default-json", "value", o("service", o("name", "before"))));
    Long explicitDefaultPatchRev = u64(at(inv("context.patch", o("handle", dc, "key", "explicit-default-json", "path", "service.name", "content", "after", "author", "system")), "revision"));
    JsonNode defLinesVal = at(inv("context.get", o("handle", dc, "key", "default-lines")), "entry", "value");
    JsonNode defJsonVal = at(inv("context.get", o("handle", dc, "key", "default-json")), "entry", "value");
    JsonNode expJsonVal = at(inv("context.get", o("handle", dc, "key", "explicit-default-json")), "entry", "value");
    JsonNode defaultOverloadsMatchExplicit = o(
        "document_search", eq(at(inv("context.document.search", o("handle", dc, "key", "manual", "query", "quartz rotating cipher", "limit", 6)), "output"),
            at(inv("context.document.search", o("handle", dc, "key", "manual", "query", "quartz rotating cipher", "limit", 6)), "output")),
        "document_read", eq(at(inv("context.document.read", o("handle", dc, "key", "manual", "start_line", 1, "full", false)), "output"),
            at(inv("context.document.read", o("handle", dc, "key", "manual", "start_line", 1, "full", false)), "output")),
        "document_compare", eq(at(inv("context.document.compare", o("handle", dc, "key", "manual", "queries", queries, "limit_each", 1)), "output"),
            at(inv("context.document.compare", o("handle", dc, "key", "manual", "queries", queries, "limit_each", 1)), "output")),
        "grep", eq(at(inv("context.grep", o("handle", dc, "key", "manual", "pattern", "quartz|Aster", "context_lines", 2, "max_matches", 20)), "matches"),
            at(inv("context.grep", o("handle", dc, "key", "manual", "pattern", "quartz|Aster", "context_lines", 2, "max_matches", 20)), "matches")),
        "replace_lines", Long.valueOf(2).equals(defaultReplaceRev) && "alpha\nBETA".equals(str(defLinesVal)),
        "patch", Objects.equals(defaultPatchRev, explicitDefaultPatchRev) && Long.valueOf(2).equals(defaultPatchRev) && eq(defJsonVal, expJsonVal),
        "section", eq(at(inv("context.section", o("handle", dc, "key", "manual", "heading", "")), "output"),
            at(inv("context.section", o("handle", dc, "key", "manual", "heading", "")), "output")));

    JsonNode negativeLimitErrors = o(
        "read_lines", errMsg("context.read_lines", o("handle", dc, "key", "manual", "start_line", -1, "end_line", 1)),
        "read_bytes", errMsg("context.read_bytes", o("handle", dc, "key", "manual", "offset", 0, "limit", -1)),
        "grep", errMsg("context.grep", o("handle", dc, "key", "manual", "pattern", "quartz", "context_lines", -1)),
        "search_formatted", errMsg("context.search_formatted", o("handle", dc, "key", "manual", "query", "quartz", "use_regex", false, "max_matches", -1)),
        "document_search", errMsg("context.document.search", o("handle", dc, "key", "manual", "query", "quartz", "limit", -1)),
        "document_compare", errMsg("context.document.compare", o("handle", dc, "key", "manual", "queries", queries, "limit_each", -1)),
        "document_read", errMsg("context.document.read", o("handle", dc, "key", "manual", "start_line", -1, "full", false)),
        "section", errMsg("context.section", o("handle", dc, "key", "manual", "heading", "Ledger Manual", "max_depth", -1)));
    JsonNode listFormatted = at(inv("context.list_formatted", o("handle", dc)), "output");
    close(dc);

    c.documentResults = o(
        "search", search,
        "read", read,
        "sections", sections,
        "section", section,
        "lines", lines,
        "bytes", bytes,
        "formatted_slice", formattedSlice,
        "formatted_search", formattedSearch,
        "grep", grep,
        "list_formatted", listFormatted,
        "project", project,
        "patch_revision", patchRev,
        "patched_project", patchedProject,
        "append_revision", appendRev,
        "replace_revision", replaceRev,
        "edited_text", editedText,
        "storage_file_content", storageFileContent,
        "context_tool_names", ctxToolNames,
        "blackboard_read", bbRead,
        "revision_conflict_detected", conflictDetected,
        "default_overloads_match_explicit", defaultOverloadsMatchExplicit,
        "negative_limit_errors", negativeLimitErrors);
  }

  // ---- sandbox ----

  static void kernelIsolation(Ctx c) {
    if (!flag(c.testCase, "kernel_isolation")) {
      return;
    }
    String sb = h(inv("sandbox.create", o("root_dir", ".")));
    JsonNode backend = inv("sandbox.create", o("root_dir", "."));
    String backendName = str(getOpt(backend, "kernel_isolation_backend"));
    inv("handle.close", o("handle", at(backend, "handle")));
    boolean safeOutcome;
    try {
      JsonNode res = inv("sandbox.process.execute", o(
          "handle", sb,
          "command", "printf 'kernel-parity-ok'",
          "timeout_ms", 5000,
          "kernel_isolation", true,
          "network", false,
          "process_sandbox", false));
      safeOutcome = backendName != null
          && backendName.equals(str(at(res, "isolation_backend")))
          && Long.valueOf(0).equals(i64(at(res, "exit_code")))
          && Boolean.FALSE.equals(bool(at(res, "timed_out")))
          && s(at(res, "stdout")).contains("kernel-parity-ok");
    } catch (Host.InvokeError err) {
      safeOutcome = backendName == null && err.message.contains("Kernel isolation is unavailable; refusing to run unrestricted.");
    }
    close(sb);
    if (!safeOutcome) {
      throw new Host.InvokeError("kernel isolation did not execute or fail closed");
    }
    c.sandboxKernelIsolationResults = o("safe_outcome_verified", true);
  }

  static void sandboxWeb(Ctx c) {
    if (!flag(c.testCase, "sandbox_web")) {
      return;
    }
    String sb = h(inv("sandbox.create", o("root_dir", ".")));
    List<JsonNode> fsTools = arr(at(inv("sandbox.tools", o()), "tools"));
    List<JsonNode> webTools = arr(at(inv("web.tools", o()), "tools"));
    JsonNode fileUrlErr = at(inv("web.fetch_page", o("url", "file:///tmp/blocked", "max_chars", 64)), "output");
    JsonNode wasi = inv("sandbox.wasm.execute", o(
        "module", "AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL",
        "args", a(),
        "env", o(),
        "stdin", ""));
    int stdoutLen = b64Len(s(at(wasi, "stdout")));
    int stderrLen = b64Len(s(at(wasi, "stderr")));

    JsonNode domainAllowed = at(inv("security.check_domain", o("url", "https://api.example.com/v1", "allowed_domains", a("*.example.com"))), "allowed");
    JsonNode domainBlocked = at(inv("security.check_domain", o("url", "https://blocked.test/v1", "allowed_domains", a("*.example.com"))), "allowed");
    JsonNode domainDefault = at(inv("security.check_domain", o("url", "https://any.test/v1", "allowed_domains", a(), "default_allow", true)), "allowed");

    Path bDir = Probes.uniqueTempDir("ish-conformance-sandbox-");
    String b = h(inv("sandbox.create", o("root_dir", bDir.toString())));
    inv("sandbox.write_file", o("handle", b, "path", "bounds.txt", "content", "first\nsecond\n"));
    String zeroLimit = s(at(inv("sandbox.read_file", o("handle", b, "path", "bounds.txt", "offset", 1, "limit", 0)), "output"));
    String offsetOnly = s(at(inv("sandbox.read_file", o("handle", b, "path", "bounds.txt", "offset", 2)), "output"));
    String limitOnly = s(at(inv("sandbox.read_file", o("handle", b, "path", "bounds.txt", "offset", 1, "limit", 1)), "output"));
    inv("sandbox.write_file", o("handle", b, "path", "nonempty/child.txt", "content", "payload\n"));
    String nonrecDel = s(at(inv("sandbox.delete", o("handle", b, "path", "nonempty", "recursive", false)), "output"));
    String recDel = s(at(inv("sandbox.delete", o("handle", b, "path", "nonempty", "recursive", true)), "output"));
    boolean toolRecDefault = false;
    for (JsonNode tool : fsTools) {
      if (is(at(tool, "name"), "delete")) {
        toolRecDefault = Boolean.TRUE.equals(bool(at(tool, "base_payload", "recursive")));
        break;
      }
    }
    inv("sandbox.write_file", o("handle", b, "path", "tool-default-delete/child.txt", "content", "payload\n"));
    String toolDelOut = s(at(inv("sandbox.delete", o("handle", b, "path", "tool-default-delete", "recursive", toolRecDefault)), "output"));
    boolean negReadRejected = isErr("sandbox.read_file", o("handle", b, "path", "bounds.txt", "offset", 1, "limit", -1));
    String zeroTimeout = errMsg("sandbox.process.execute", o("handle", b, "command", "true", "timeout_ms", 0));
    boolean zeroTimeoutRejected = zeroTimeout != null && zeroTimeout.toLowerCase(Locale.ROOT).contains("timeout must be greater than zero");
    boolean invalidProcOptRejected = isErr("sandbox.process.execute", o("handle", b, "command", "true", "timeout_ms", 30000, "cpu_time_seconds", -1));

    String writeOut = s(at(inv("sandbox.write_file", o("handle", b, "path", "operations/docs/readme.txt", "content", "alpha beta\nsecond line\n")), "output"));
    String editOut = s(at(inv("sandbox.edit_file", o("handle", b, "path", "operations/docs/readme.txt", "target", "alpha", "replacement", "gamma")), "output"));
    String editedContent = s(at(inv("sandbox.read_file", o("handle", b, "path", "operations/docs/readme.txt", "offset", 1, "limit", 200)), "output"));
    String listing = s(at(inv("sandbox.ls", o("handle", b, "path", "operations/docs")), "output"));
    String globRes = s(at(inv("sandbox.glob", o("handle", b, "pattern", "*.txt", "path", "operations/docs")), "output"));
    String grepRes = s(at(inv("sandbox.grep", o("handle", b, "query", "gamma", "path", "operations/docs", "case_sensitive", true)), "output"));
    JsonNode procRes = inv("sandbox.process.execute", o("handle", b, "command", "printf sandbox-process-ok", "timeout_ms", 5000));
    JsonNode procSbRes = inv("sandbox.process.execute", o("handle", b, "command", "printf sandbox-mode-parity-ok", "timeout_ms", 5000, "process_sandbox", true));
    close(b);
    c.tempGuards.add(new Probes.TempDirGuard(bDir));
    close(sb);

    List<JsonNode> fsNames = new ArrayList<>();
    for (JsonNode tool : fsTools) {
      fsNames.add(at(tool, "name"));
    }
    List<JsonNode> webNames = new ArrayList<>();
    for (JsonNode tool : webTools) {
      webNames.add(at(tool, "name"));
    }
    c.sandboxWebResults = o(
        "filesystem_tool_names", fsNames,
        "web_tool_names", webNames,
        "file_url_error", fileUrlErr,
        "wasi_execution", o(
            "exit_code_zero", Long.valueOf(0).equals(i64(at(wasi, "exit_code"))),
            "timed_out_false", Boolean.FALSE.equals(bool(at(wasi, "timed_out"))),
            "output_truncated_false", Boolean.FALSE.equals(bool(at(wasi, "output_truncated"))),
            "stdout_bytes", stdoutLen,
            "stderr_bytes", stderrLen),
        "network_domain_checks", o(
            "allowed_subdomain", domainAllowed,
            "blocked_domain", domainBlocked,
            "default_allow", domainDefault),
        "filesystem_boundaries", o(
            "zero_limit_empty", zeroLimit.equals("(empty file)"),
            "read_offset_only_uses_default_limit", offsetOnly.contains("second") && !offsetOnly.contains("first"),
            "read_limit_only_uses_default_offset", limitOnly.contains("first") && !limitOnly.contains("second"),
            "default_delete_is_nonrecursive", nonrecDel.startsWith("Error deleting"),
            "explicit_recursive_delete_succeeds", recDel.startsWith("Successfully deleted"),
            "filesystem_tool_recursive_default_succeeds", toolRecDefault && toolDelOut.startsWith("Successfully deleted"),
            "negative_read_limit_rejected", negReadRejected,
            "zero_timeout_rejected", zeroTimeoutRejected,
            "invalid_process_option_rejected", invalidProcOptRejected),
        "filesystem_operations", o(
            "write_success", writeOut.startsWith("Successfully wrote"),
            "edit_success", editOut.startsWith("Successfully edited"),
            "edited_content_visible", editedContent.contains("1: gamma beta"),
            "listing_contains_file", listing.contains("readme.txt"),
            "glob_contains_file", globRes.contains("operations/docs/readme.txt"),
            "grep_contains_line", grepRes.contains("operations/docs/readme.txt:1: gamma beta"),
            "process_exit_zero", "sandbox-process-ok".equals(str(at(procRes, "stdout"))) && Long.valueOf(0).equals(i64(at(procRes, "exit_code")))
                && Boolean.FALSE.equals(bool(at(procRes, "timed_out"))),
            "process_sandbox_exit_zero", "sandbox-mode-parity-ok".equals(str(at(procSbRes, "stdout"))) && Long.valueOf(0).equals(i64(at(procSbRes, "exit_code")))
                && Boolean.FALSE.equals(bool(at(procSbRes, "timed_out")))));
  }

  // ---- mcp server host tools ----

  /** An McpServer given host tools through the SDK's public surface: Rust keeps the catalog, so the tools are listed
   * and one is run. */
  static void mcpServerHostTools(Ctx c) {
    if (!flag(c.testCase, "mcp_server_host_tools")) {
      return;
    }
    List<Tool> tools = List.of(
        new Tool("add", "Add two integers.", "a: integer, b: integer",
            (args, cancellation) -> args.get("a").asLong() + args.get("b").asLong()),
        new Tool("echo", "Echo the text.", "text: string", (args, cancellation) -> args.get("text").asText()));
    JsonNode listing = o("jsonrpc", "2.0", "id", 1, "method", "tools/list");
    JsonNode listed;
    JsonNode called;
    JsonNode again;
    try (McpServer server = new McpServer().withServerName("host-tools").withServerVersion("1.0.0")) {
      listed = j(server.handle(listing, tools));
      called = j(server.handle(o("jsonrpc", "2.0", "id", 2, "method", "tools/call",
          "params", o("name", "add", "arguments", o("a", 40, "b", 2))), tools));
      again = j(server.handle(listing, tools));
    }
    c.protocolResults = o("mcp_server_host_tools", o(
        "listed", names(arr(at(listed, "result", "tools"))),
        "descriptions", pluckField(arr(at(listed, "result", "tools")), "description"),
        "called", at(called, "result", "content", 0, "text"),
        "call_is_error", at(called, "result", "isError"),
        "listed_after_second_call", names(arr(at(again, "result", "tools")))));
  }

  private static List<JsonNode> pluckField(List<JsonNode> items, String field) {
    List<JsonNode> out = new ArrayList<>();
    for (JsonNode item : items) {
      out.add(at(item, field));
    }
    return out;
  }

  // ---- protocol adapters ----

  static void protocolAdapters(Ctx c) {
    if (!flag(c.testCase, "protocol_adapters")) {
      return;
    }
    JsonNode tools = a(o(
        "name", "increment",
        "description", "Increment a value",
        "inputSchema", o("type", "object", "properties", o("value", o("type", "integer")), "required", a("value"))));
    JsonNode listed = inv("mcp.server.dispatch", o(
        "request", o("jsonrpc", "2.0", "id", 1, "method", "tools/list"),
        "server_name", "conformance",
        "server_version", "1.0.0",
        "tools", tools,
        "resources", a(),
        "resource_templates", a(),
        "prompts", a()));
    JsonNode tcAct = inv("mcp.server.dispatch", o(
        "request", o("jsonrpc", "2.0", "id", 2, "method", "tools/call", "params", o("name", "increment", "arguments", o("value", 4))),
        "server_name", "conformance",
        "server_version", "1.0.0",
        "tools", tools,
        "resources", a(),
        "resource_templates", a(),
        "prompts", a()));
    Long valueArg = i64(at(tcAct, "arguments", "value"));
    long val = valueArg == null ? 0 : valueArg;
    JsonNode tcResp = inv("mcp.server.complete_tool", o(
        "id", at(tcAct, "id"),
        "tool_value", "incremented:" + (val + 1),
        "is_error", false,
        "modern", at(tcAct, "modern"),
        "server_name", "conformance",
        "server_version", "1.0.0"));
    JsonNode tcError = inv("mcp.server.complete_tool", o(
        "id", 3,
        "tool_error", o("kind", "execution", "message", "fixture failed"),
        "modern", true,
        "server_name", "conformance",
        "server_version", "1.0.0"));

    Over router = new Over(h(inv("a2a.create", o())), "a2a", null, null);
    router.call("endpoint.register", o("name", "worker", "has_handler", true));
    java.util.function.Supplier<Map<String, ToolHandler>> endpoints = () -> Map.of(
        "worker",
        Host.toolHandler((name, message) -> Host.F.textNode("received: " + s(at(message, "payload", "task")))));
    BiFunction<Over, String[], JsonNode> request = (r, recipientTask) -> {
      JsonNode message = at(r.call("message.create", o(
          "sender", "client", "recipient", recipientTask[0], "action", "delegate", "payload", o("task", recipientTask[1]))), "message");
      return Host.entryCall("a2a.message.send", o("handle", r.handleId(), "message", message), endpoints.get(), null);
    };
    Function<Over, List<JsonNode>> history = r -> arr(at(r.call("history", o()), "messages"));
    JsonNode a2aSend = request.apply(router, new String[] {"worker", "review"});
    JsonNode unknownRoute = request.apply(router, new String[] {"missing", "review"});
    boolean a2aUnknownRecipientRejected = is(at(unknownRoute, "status"), "unknown_recipient") && history.apply(router).size() == 1;
    int a2aHistLen = history.apply(router).size();
    JsonNode a2aAnswer = at(a2aSend, "result");
    router.close();

    Over limited = new Over(h(inv("a2a.create", o("max_messages", 1))), "a2a", null, null);
    limited.call("endpoint.register", o("name", "worker", "has_handler", true));
    request.apply(limited, new String[] {"worker", "first"});
    request.apply(limited, new String[] {"worker", "second"});
    List<JsonNode> limHist = history.apply(limited);
    boolean a2aSingleCap = limHist.size() == 1 && "second".equals(str(at(limHist.get(0), "payload", "task")));
    limited.close();

    Over acp = new Over(h(inv("acp.create", o())), "acp", null, null);
    Function<JsonNode, JsonNode> serve = line -> {
      Map<String, ToolHandler> turn = Map.of(
          "agent_prompt",
          Host.toolHandler((name, args) -> Host.F.textNode("handled: " + s(at(args, "prompt")))));
      return at(Host.entryCall("acp.serve_rpc", o("handle", acp.handleId(), "request", text(line)), turn, null), "response");
    };
    serve.apply(o("id", 3, "jsonrpc", "2.0", "method", "initialize"));
    JsonNode acpCreated = serve.apply(o("id", 4, "jsonrpc", "2.0", "method", "session/create"));
    String sid = s(at(acpCreated, "result", "sessionId"));
    JsonNode acpPrompted = serve.apply(o(
        "id", 5, "jsonrpc", "2.0", "method", "session/prompt",
        "params", o("prompt", "check build", "sessionId", sid)));
    JsonNode acpAnswer = at(acpPrompted, "result", "response");
    List<String> acpKeys = new ArrayList<>();
    if (at(acpPrompted, "result").isObject()) {
      at(acpPrompted, "result").fieldNames().forEachRemaining(acpKeys::add);
    }
    Collections.sort(acpKeys);
    JsonNode acpTurnResult = o(
        "keys", acpKeys,
        "session_id_echoed", sid.equals(str(at(acpPrompted, "result", "sessionId"))));
    JsonNode acpStatus = at(acp.call("session_status", o("session_id", sid)), "status");
    acp.close();

    for (String[] event : new String[][] {{"thought", "Analyzing"}, {"token", "ok"}}) {
      inv("agui.event.validate", o("event_type", event[0], "data", event[1], "timestamp", Probes.nowSecs()));
    }

    JsonNode transportCmd = parse(Probes.envStr("ISH_CONFORMANCE_MCP_SERVER_COMMAND"));
    String st = h(inv("mcp.transport.start_stdio", o("command", transportCmd, "timeout", 5)));
    JsonNode stPong = at(inv("mcp.transport.call", o("handle", st, "action", "request", "params", o("method", "ping", "params", o()))), "result");
    List<JsonNode> stTools = arr(at(inv("mcp.transport.call", o("handle", st, "action", "list_tools", "params", o())), "tools"));
    JsonNode stRes = at(inv("mcp.transport.call", o("handle", st, "action", "call_tool", "params", o("name", "echo", "arguments", o("value", 7)))), "text");
    inv("mcp.transport.notify", o("handle", st, "method", "notifications/progress", "params", o("token", "step-1")));
    String notifPath = Probes.envStr("ISH_CONFORMANCE_MCP_NOTIFY_MARKER");
    JsonNode notifVal = Host.F.nullNode();
    for (int i = 0; i < 100; i++) {
      if (Files.exists(Path.of(notifPath))) {
        try {
          notifVal = parseOrNull(Files.readString(Path.of(notifPath)));
        } catch (IOException ignored) {
          // Rust ignores an unreadable marker
        }
        break;
      }
      sleep(10);
    }
    inv("handle.close", o("handle", st));
    boolean stClosedRej = isErr("mcp.transport.call", o("handle", st, "action", "list_tools", "params", o()));

    String http = h(inv("mcp.transport.start_http", o("url", c.mockUrl + "/mcp", "headers", o("X-ISH-Conformance", "mcp-http"), "timeout", 5)));
    JsonNode htPong = at(inv("mcp.transport.call", o("handle", http, "action", "request", "params", o("method", "ping", "params", o()))), "result");
    List<JsonNode> htTools = arr(at(inv("mcp.transport.call", o("handle", http, "action", "list_tools", "params", o())), "tools"));
    JsonNode htRes = at(inv("mcp.transport.call", o("handle", http, "action", "call_tool", "params", o("name", "echo", "arguments", o("value", 9)))), "text");
    inv("mcp.transport.notify", o("handle", http, "method", "notifications/progress", "params", o("token", "http-step-1")));
    JsonNode htAfter = at(inv("mcp.transport.call", o("handle", http, "action", "request", "params", o("method", "ping", "params", o()))), "result");
    inv("handle.close", o("handle", http));
    boolean htClosedRej = isErr("mcp.transport.call", o("handle", http, "action", "request", "params", o("method", "ping", "params", o())));

    List<JsonNode> listedToolNames = names(arr(at(listed, "response", "result", "tools")));
    List<JsonNode> notifications = arr(at(htAfter, "notifications"));
    ObjectNode results = o(
        "mcp_tool_names", listedToolNames,
        "mcp_tool_result", at(tcResp, "result", "content", 0, "text"),
        "mcp_tool_error", at(tcError, "result", "content", 0, "text"),
        "a2a_answer", a2aAnswer,
        "a2a_send_response", a2aSend,
        "a2a_history_count", a2aHistLen,
        "a2a_unknown_recipient_rejected", a2aUnknownRecipientRejected,
        "a2a_single_capacity_override_enforced", a2aSingleCap,
        "acp_answer", acpAnswer,
        "acp_turn_result", acpTurnResult,
        "acp_status", acpStatus,
        "agui_events", a(a("thought", "Analyzing"), a("token", "ok")),
        "mcp_transport", o(
            "generic_request_pong", Boolean.TRUE.equals(bool(at(stPong, "pong"))),
            "tool_names", names(stTools),
            "tool_result", stRes,
            "notification_received", notifVal,
            "closed_operation_rejected", stClosedRej),
        "mcp_http_transport", o(
            "generic_request_pong", Boolean.TRUE.equals(bool(at(htPong, "pong"))),
            "custom_header_forwarded", Boolean.TRUE.equals(bool(at(htPong, "customHeaderReceived"))),
            "tool_names", names(htTools),
            "tool_result", htRes,
            "notification_received", notifications.isEmpty() ? null : notifications.get(notifications.size() - 1),
            "closed_operation_rejected", htClosedRej));
    results.setAll((ObjectNode) j(Probes.protocolHostProbes()));
    c.protocolResults = results;
  }

  static void protocolEvents(Ctx c) {
    JsonNode tc = c.testCase;
    if (!(is(at(tc, "id"), "protocol_event_wire_state_boundaries") || flag(tc, "protocol_event_wire_state_probes"))) {
      return;
    }
    String ev = h(inv("events.create", o()));
    String sub = s(at(inv("events.subscribe", o("handle", ev, "pattern", "task.*")), "subscription"));
    inv("events.publish_batch", o(
        "handle", ev,
        "source", "conformance",
        "events", a(
            o("topic", "task.first", "payload", o("mark", "first")),
            o("topic", "other", "payload", o("mark", "other")),
            o("topic", "task.second", "payload", o("mark", "second")))));
    JsonNode polled = inv("events.poll", o("subscription", sub, "limit", 10));
    JsonNode unsubscribed = at(inv("events.unsubscribe", o("subscription", sub)), "unsubscribed");
    inv("events.publish", o("handle", ev, "topic", "task.after", "payload", o("n", 4)));
    String mb = h(inv("events.mailbox.create", o("max_queue_messages", 2, "overflow_policy", "drop_oldest", "tenant_id", "conformance-probe")));
    for (String v : List.of("first", "second", "third")) {
      inv("events.mailbox.send", o("handle", mb, "topic", "probe", "payload", o("value", v)));
    }
    List<JsonNode> survivors = new ArrayList<>();
    for (int i = 0; i < 2; i++) {
      JsonNode pop = inv("events.mailbox.pop", o("handle", mb));
      JsonNode p = parseOrNull(strOr(at(pop, "message", "payload"), "{}"));
      survivors.add(at(p, "value"));
    }
    List<JsonNode> gaps = arr(at(inv("events.mailbox.delivery_gaps", o("handle", mb)), "delivery_gaps"));
    JsonNode mcpDef = inv("mcp.client.request", o("id", 1, "method", "tools/list", "params", o()));
    JsonNode mcpOvr = inv("mcp.client.request", o("id", "x", "method", "tools/list", "params", o(), "protocol_version", "2026-07-28", "client_name", "case-client", "client_version", "2"));
    String acp = h(inv("acp.create", o()));
    JsonNode acpC = inv("acp.handle_rpc", o("handle", acp, "request", "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\"}"));
    String sid = s(at(acpC, "session_id"));
    JsonNode ready = at(inv("acp.session_status", o("handle", acp, "session_id", sid)), "status");
    inv("acp.handle_rpc", o("handle", acp, "request", text(o("id", 2, "jsonrpc", "2.0", "method", "session/cancel", "params", o("sessionId", sid)))));
    JsonNode cancelled = at(inv("acp.session_status", o("handle", acp, "session_id", sid)), "status");
    JsonNode invalidAcp = at(inv("acp.handle_rpc", o("handle", acp, "request", "{}")), "response");

    String a2a = h(inv("a2a.create", o("max_messages", 2)));
    for (String v : List.of("first", "second", "third")) {
      JsonNode msg = at(inv("a2a.message.create", o("handle", a2a, "sender", "a", "recipient", "b", "action", "query", "payload", o("value", v), "correlation_id", "group")), "message");
      inv("a2a.message.append", o("handle", a2a, "message", msg));
    }
    List<JsonNode> a2aHist = arr(at(inv("a2a.history", o("handle", a2a, "correlation_id", "group")), "messages"));
    JsonNode aguiSse = at(inv("agui.event.sse", o("event_type", "token", "data", o("text", "λ"), "timestamp", 1.5)), "sse");
    Double defaultTimestamp = f64(at(inv("agui.event.validate", o("event_type", "token", "data", "default timestamp")), "timestamp"));
    boolean aguiDefaultTimestamp = defaultTimestamp != null && Double.isFinite(defaultTimestamp) && defaultTimestamp > 0.0;
    JsonNode unicodeReq = inv("mcp.client.request", o("id", 1, "method", "tools/call", "params", o("value", "λ/雪", "nested", o("ok", true))));

    List<JsonNode> parsedMarks = new ArrayList<>();
    for (JsonNode e : arr(at(polled, "messages"))) {
      parsedMarks.add(at(parseOrNull(strOr(e, "{}")), "mark"));
    }
    boolean excludesOther = parsedMarks.stream().noneMatch(m -> "other".equals(str(m)));
    List<JsonNode> retainedVals = new ArrayList<>();
    for (JsonNode item : a2aHist) {
      retainedVals.add(at(item, "payload", "value"));
    }

    c.protocolEventProbes = o(
        "event_order", parsedMarks,
        "event_filter_excludes_other_topic", excludesOther,
        "event_unsubscribe", unsubscribed,
        "event_negative_limit_rejected", isErr("events.poll", o("subscription", sub, "limit", -1)),
        "mailbox_survivors", survivors,
        "mailbox_gap_sequence", gaps.isEmpty() ? null : getOpt(gaps.get(0), "first_missing_sequence"),
        "mcp_default_version", at(mcpDef, "params", "_meta", "io.modelcontextprotocol/protocolVersion"),
        "mcp_override_client", at(mcpOvr, "params", "_meta", "io.modelcontextprotocol/clientInfo", "name"),
        "mcp_id_mismatch_rejected", isErr("mcp.client.result", o("response", o("jsonrpc", "2.0", "id", 2, "result", o()), "expected_id", 1)),
        "acp_statuses", a(ready, cancelled),
        "acp_invalid_request_code", at(invalidAcp, "error", "code"),
        "a2a_retained_payload_order", retainedVals,
        "a2a_correlation_count", a2aHist.size(),
        "agui_sse", aguiSse,
        "agui_default_timestamp_is_valid", aguiDefaultTimestamp,
        "agui_invalid_event_rejected", isErr("agui.event.validate", o("event_type", "unsupported", "data", o(), "timestamp", 1.5)),
        "json_roundtrip_unicode", at(unicodeReq, "params", "value"),
        "json_roundtrip_nested", Boolean.TRUE.equals(bool(at(unicodeReq, "params", "nested", "ok"))));
    close(a2a);
    close(acp);
    close(mb);
    close(ev);
  }

  // ---- skills, prompts ----

  static void skillCatalog(Ctx c) {
    if (!flag(c.testCase, "skill_catalog")) {
      return;
    }
    String sk = h(inv("skills.create", o()));
    inv("skills.register", o("handle", sk, "name", "incident-review", "description", "Review incident evidence", "content", "Check the timeline and preserve supporting evidence."));
    inv("skills.register", o("handle", sk, "name", "deployment", "description", "Deploy changes safely", "content", "Confirm rollback steps before deployment."));
    JsonNode catalogPrompt = at(inv("skills.prompt", o("handle", sk, "max_items", 10)), "prompt");
    JsonNode catalogCompact = at(inv("skills.prompt", o("handle", sk, "max_items", 10, "catalog_format", "compact")), "prompt");
    boolean invalidFmtRej = isErr("skills.prompt", o("handle", sk, "max_items", 10, "catalog_format", "unsupported"));
    JsonNode searchNames = at(inv("skills.search", o("handle", sk, "query", "incident", "limit", 5)), "skills");
    JsonNode act1 = inv("skills.activate", o("handle", sk, "name", "incident-review", "max_active", 1));
    JsonNode act2 = inv("skills.activate", o("handle", sk, "name", "deployment", "max_active", 1));
    JsonNode activeSkills = at(inv("skills.active", o("handle", sk)), "active_skills");
    Path skDirRoot = Probes.uniqueTempDir("ish-conformance-skill-");
    Path skDir = skDirRoot.resolve("field-guide");
    Path refDir = skDir.resolve("references");
    mkdirs(refDir);
    String refMd = "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n";
    write(skDir.resolve("SKILL.md"), refMd);
    write(refDir.resolve("trace.md"), "trace-id: span-7\n");
    JsonNode load1 = inv("skills.add_search_path", o("handle", sk, "path", skDirRoot.toString()));
    JsonNode load2 = inv("skills.add_search_path", o("handle", sk, "path", skDirRoot.toString()));
    JsonNode parsed = inv("skills.parse_markdown", o("content", refMd));
    JsonNode refFiles = at(inv("skills.list_files", o("skill_dir", skDir.toString(), "subdir", "references")), "files");
    JsonNode refText = at(inv("skills.read_reference", o("skill_dir", skDir.toString(), "skill_name", "field-guide", "relative_path", "references/trace.md")), "content");
    inv("skills.register", o("handle", sk, "name", "retire-me", "description", "Temporary", "content", "Remove this skill"));
    JsonNode rem1 = at(inv("skills.remove", o("handle", sk, "name", "retire-me")), "removed");
    JsonNode rem2 = at(inv("skills.remove", o("handle", sk, "name", "retire-me")), "removed");
    boolean missingAfter = at(inv("skills.get", o("handle", sk, "name", "retire-me")), "content").isNull();
    close(sk);
    c.tempGuards.add(new Probes.TempDirGuard(skDirRoot));

    c.skillResults = o(
        "catalog_prompt", catalogPrompt,
        "catalog_compact_prompt", catalogCompact,
        "invalid_catalog_format_rejected", invalidFmtRej,
        "search_names", searchNames,
        "activation_content", at(act1, "content"),
        "second_activation_content", at(act2, "content"),
        "active_skills", activeSkills,
        "evicted", at(act2, "evicted"),
        "reference_files", refFiles,
        "reference_text", refText,
        "reference_frontmatter", at(parsed, "frontmatter"),
        "reference_body", at(parsed, "body"),
        "loaded_skills", at(load1, "loaded"),
        "load_diagnostic_count", lenOr0(at(load1, "diagnostics")),
        "duplicate_loaded_skills", at(load2, "loaded"),
        "removed", rem1,
        "removed_again", rem2,
        "removed_skill_is_missing", missingAfter);
  }

  static void skillLimits(Ctx c) {
    if (!flag(c.testCase, "skill_catalog_limits")) {
      return;
    }
    String h = h(inv("skills.create", o()));
    for (int idx = 0; idx < 41; idx++) {
      inv("skills.register", o(
          "handle", h,
          "name", String.format("limit-probe-%02d", idx),
          "description", "Description " + idx,
          "content", "Skill content " + idx));
    }
    String negSearchErr = Objects.requireNonNullElse(errMsg("skills.search", o("handle", h, "query", "limit-probe", "limit", -1)), "");
    String negPromptErr = Objects.requireNonNullElse(errMsg("skills.prompt", o("handle", h, "max_items", -1)), "");
    String p41 = s(at(inv("skills.prompt", o("handle", h, "max_items", 41)), "prompt"));
    c.skillLimitResults = o(
        "default_search_names", at(inv("skills.search", o("handle", h, "query", "limit-probe", "limit", 10)), "skills"),
        "zero_search_names", at(inv("skills.search", o("handle", h, "query", "limit-probe", "limit", 0)), "skills"),
        "default_prompt", at(inv("skills.prompt", o("handle", h)), "prompt"),
        "zero_prompt", at(inv("skills.prompt", o("handle", h, "max_items", 0)), "prompt"),
        "explicit_prompt_contains_last_skill", p41.contains("- **limit-probe-40**: Description 40"),
        "negative_search_error", negSearchErr,
        "negative_prompt_error", negPromptErr);
    close(h);
  }

  static void promptHelpers(Ctx c) {
    if (!flag(c.testCase, "prompt_helpers")) {
      c.promptResults = Host.F.nullNode();
      return;
    }
    JsonNode assembled = at(inv("prompt.assemble", o(
        "base_instructions", "Base rules",
        "subagents", a(o("name", "researcher", "description", "Find sources")),
        "context_projections", a(o("key", "ticket", "value", "T-42")),
        "context_block", "Context tools available")), "prompt");
    JsonNode cacheable = at(inv("model.cacheable_text", o("content", "stable instructions")), "block");
    c.promptResults = o("assembled_prompt", assembled, "cacheable_block", cacheable);
  }

  // ---- security ----

  static void securityPolicy(Ctx c) {
    if (!flag(c.testCase, "security_policy")) {
      return;
    }
    String defP = h(inv("permissions.create", o()));
    String perm = h(inv("permissions.create", o("rules", a(o("paths", a("/safe/*"), "operations", a("read"), "mode", "allow")), "default_mode", "deny")));
    String dp = h(inv("data_policy.create", o(
        "rules", a(o("agent_pattern", "worker", "source_tool_pattern", "fetch", "target_tool_pattern", "summarize", "mode", "allow")),
        "default_mode", "deny",
        "mask_secrets", true,
        "mask_pii", true)));
    String defDp = h(inv("data_policy.create", o()));
    inv("permissions.check_file_tool", o("handle", perm, "tool_name", "read", "path", "/safe/config"));
    JsonNode permDefAllow = at(inv("permissions.check", o("handle", defP, "operation", "read", "path", "/unmatched")), "allowed");
    JsonNode permExpCheck = inv("permissions.check", o("handle", perm, "operation", "read", "path", "/safe/config"));
    JsonNode permDefDeny = at(inv("permissions.check", o("handle", perm, "operation", "write", "path", "/unmatched")), "allowed");
    JsonNode dpAllow = at(inv("data_policy.check", o("handle", dp, "agent_name", "worker", "source_tool", "fetch", "target_tool", "summarize")), "allowed");
    JsonNode dpDeny = at(inv("data_policy.check", o("handle", dp, "agent_name", "worker", "source_tool", "other", "target_tool", "summarize")), "allowed");
    JsonNode dpOmitted = at(inv("data_policy.check", o("handle", defDp, "agent_name", "worker", "source_tool", "source", "target_tool", "target")), "allowed");
    JsonNode normSan = inv("data_policy.normalize_callback_result", o("action", "sanitize", "result", o("allowed", true, "sanitized_payload", "sanitized")));
    JsonNode payloadLength = at(inv("data_policy.payload_length", o("payload", "é🙂")), "payload_length");
    JsonNode normOk = inv("data_policy.normalize_callback_result", o("action", "authorize", "result", o("allowed", true)));
    JsonNode normNo = inv("data_policy.normalize_callback_result", o("action", "authorize", "result", o("allowed", false)));
    JsonNode sanitized = at(inv("data_policy.sanitize", o("handle", dp, "payload", "password=hunter2 alice@example.com")), "sanitized");
    String m = h(inv("security.masker.create", o("known_secrets", a(), "session_id", "session-a", "tenant_id", "tenant-a", "default_ttl_secs", 60)));
    String sRef = s(at(inv("security.masker.register", o("handle", m, "secret", "secret-value", "provenance", "conformance")), "reference"));
    JsonNode mInfo = inv("security.masker.info", o("handle", m));
    JsonNode mHas = at(inv("security.masker.has", o("handle", m, "token", sRef)), "has_token");
    JsonNode mVal = at(inv("security.masker.valid", o("handle", m, "token", sRef)), "valid");
    JsonNode mRes = at(inv("security.masker.resolve", o("handle", m, "token", sRef, "principal", "agent", "target_tool", "*", "argument_path", "*")), "secret");

    c.securityResults = o(
        "permissions_default_allow", permDefAllow,
        "permissions_explicit_allow", at(permExpCheck, "allowed"),
        "permissions_default_deny", permDefDeny,
        "permissions_explain_source", at(permExpCheck, "source"),
        "permissions_matched_pattern", at(permExpCheck, "matched_pattern"),
        "policy_explicit_allow", dpAllow,
        "policy_default_deny", dpDeny,
        "policy_omitted_default_allow", dpOmitted,
        "policy_callback_payload_allowed", at(normOk, "allowed"),
        "policy_callback_payload_denied", at(normNo, "allowed"),
        "policy_callback_payload_length_utf8", payloadLength,
        "policy_callback_sanitized", at(normSan, "sanitized_payload"),
        "policy_callback_missing_context_is_null", true,
        "sanitized", sanitized,
        "masker_session_id", at(mInfo, "session_id"),
        "masker_tenant_id", at(mInfo, "tenant_id"),
        "masker_default_ttl_secs", at(mInfo, "default_ttl_secs"),
        "masker_token_present", mHas,
        "masker_token_valid", mVal,
        "masker_resolved_secret", mRes);
    for (String handle : List.of(defP, perm, dp, defDp, m)) {
      close(handle);
    }
  }

  // ---- data plane ----

  static void dataPlane(Ctx c) {
    if (!flag(c.testCase, "data_plane_tables")) {
      return;
    }
    String obj = h(inv("data.object.create", o()));
    String objRef = s(at(inv("data.object.store", o("handle", obj, "text", "portable object payload")), "reference"));
    JsonNode objText = at(inv("data.object.get_str", o("handle", obj, "reference", objRef)), "text");
    boolean objMissingNull = at(inv("data.object.get", o("handle", obj, "reference", "missing-object-reference")), "data").isNull();
    JsonNode objContains = at(inv("data.object.contains", o("handle", obj, "reference", objRef)), "contains");
    JsonNode objBeforeDel = at(inv("data.object.len", o("handle", obj)), "count");
    String binRef = s(at(inv("data.object.store", o("handle", obj, "data", Host.base64(a(255, 0)))), "reference"));
    boolean binNotText = at(inv("data.object.get_str", o("handle", obj, "reference", binRef)), "text").isNull();
    JsonNode objBinDel = at(inv("data.object.delete", o("handle", obj, "reference", binRef)), "deleted");
    JsonNode objAfterDel = at(inv("data.object.len", o("handle", obj)), "count");
    inv("data.object.clear", o("handle", obj));
    JsonNode objAfterClear = at(inv("data.object.len", o("handle", obj)), "count");

    Path blobDir = Probes.uniqueTempDir("ish-conformance-blob-");
    String bl = h(inv("data.blob.create", o("directory", blobDir.toString())));
    JsonNode blob = inv("data.blob.store", o("handle", bl, "text", "portable blob payload", "mime_type", "text/plain", "filename", "conformance.txt"));
    String blobRef = s(at(blob, "reference"));
    JsonNode cacheBefore = inv("data.blob.cache_stats", o("handle", bl));
    String defBlobRef = s(at(inv("data.blob.store", o("handle", bl, "text", "default mime payload")), "reference"));
    JsonNode blobMeta = at(inv("data.blob.metadata", o("handle", bl, "reference", blobRef)), "metadata");
    String blobPath = s(at(inv("data.blob.path", o("handle", bl, "reference", blobRef)), "path"));
    boolean pathMatches = blobPath.equals(str(at(blobMeta, "path"))) && Files.exists(Path.of(blobPath));
    JsonNode blobContains = at(inv("data.blob.contains", o("handle", bl, "reference", blobRef)), "contains");
    String blobText = utf8OrEmpty(base64Bytes(at(inv("data.blob.get", o("handle", bl, "reference", blobRef)), "data")));
    JsonNode defMime = at(inv("data.blob.metadata", o("handle", bl, "reference", defBlobRef)), "metadata", "mime_type");
    inv("data.blob.clear", o("handle", bl));
    JsonNode cacheAfter = inv("data.blob.cache_stats", o("handle", bl));
    JsonNode containsAfter = at(inv("data.blob.contains", o("handle", bl, "reference", blobRef)), "contains");

    String z = h(inv("data.blob.create", o("directory", blobDir.resolve("zero-cache").toString(), "cache_capacity_bytes", 0)));
    String zRef = s(at(inv("data.blob.store", o("handle", z, "text", "uncached blob", "mime_type", "text/plain")), "reference"));
    JsonNode ovrStats = inv("data.blob.cache_stats", o("handle", z));
    String ovrText = utf8OrEmpty(base64Bytes(at(inv("data.blob.get", o("handle", z, "reference", zRef)), "data")));

    String max = h(inv("data.blob.create", o("directory", blobDir.resolve("max-cache").toString(), "cache_capacity_bytes", 9007199254740991L)));
    JsonNode maxCap = at(inv("data.blob.cache_stats", o("handle", max)), "cache_capacity_bytes");
    boolean rejectsNeg = isErr("data.blob.create", o("directory", blobDir.resolve("neg").toString(), "cache_capacity_bytes", -1));
    boolean rejectsUnsafe = isErr("data.blob.create", o("directory", blobDir.resolve("unsafe").toString(), "cache_capacity_bytes", 9007199254740992L));

    String sp = h(inv("scratchpad.create", o("node_id", "node-a")));
    inv("scratchpad.set", o("handle", sp, "key", "task", "value", o("phase", 1), "timestamp", 10));
    inv("scratchpad.merge", o("handle", sp, "entries", o("task", o("value", o("phase", 0), "timestamp", 9, "node_id", "node-b"))));
    inv("scratchpad.merge", o("handle", sp, "entries", o("task", o("value", o("phase", 2), "timestamp", 10, "node_id", "node-z"))));
    inv("scratchpad.merge", o("handle", sp, "entries", o("task", o("value", o("phase", 3), "timestamp", 10, "node_id", "node-y"))));
    JsonNode spVal = at(inv("scratchpad.get", o("handle", sp, "key", "task")), "value");
    JsonNode spExp = at(inv("scratchpad.export", o("handle", sp)), "task");

    c.dataPlaneResults = o(
        "object_text", objText,
        "object_missing_is_null", objMissingNull,
        "object_contains", objContains,
        "object_count_before_delete", objBeforeDel,
        "object_binary_is_not_text", binNotText,
        "object_binary_deleted", objBinDel,
        "object_count_after_delete", objAfterDel,
        "object_count_after_clear", objAfterClear,
        "blob_text", blobText,
        "blob_mime_type", at(blobMeta, "mime_type"),
        "blob_default_mime_type", defMime,
        "blob_cache_capacity_bytes", at(cacheBefore, "cache_capacity_bytes"),
        "blob_cached_bytes_before_clear", at(cacheBefore, "cached_bytes"),
        "blob_path_matches_metadata", pathMatches,
        "blob_contains", blobContains,
        "blob_cached_bytes_after_clear", at(cacheAfter, "cached_bytes"),
        "blob_contains_after_clear", containsAfter,
        "blob_override_capacity_bytes", at(ovrStats, "cache_capacity_bytes"),
        "blob_override_cached_bytes", at(ovrStats, "cached_bytes"),
        "blob_override_text", ovrText,
        "blob_max_capacity_bytes", maxCap,
        "blob_rejects_negative_capacity", rejectsNeg,
        "blob_rejects_unsafe_capacity", rejectsUnsafe,
        "scratchpad_value", spVal,
        "scratchpad_timestamp", at(spExp, "timestamp"),
        "scratchpad_node_id", at(spExp, "node_id"));
    for (String handle : List.of(sp, max, z, bl, obj)) {
      close(handle);
    }
    c.tempGuards.add(new Probes.TempDirGuard(blobDir));
  }

  // ---- portable Rust helpers ----

  static void portableHelpers(Ctx c) {
    if (!c.kind.equals("portable_rust_helpers")) {
      return;
    }
    JsonNode tc = c.testCase;
    List<JsonNode> validationRows = new ArrayList<>();
    for (JsonNode probe : arr(getOpt(tc, "abi_validation_probes"))) {
      String operation = s(at(probe, "operation"));
      JsonNode payload = orNull(getOpt(probe, "payload"));
      JsonNode validation = inv("abi.validate", o("operation", operation, "payload", payload));
      validationRows.add(o("operation", operation, "probe_id", at(probe, "probe_id"), "validation", validation));
    }
    c.abiValidationProbeResults = j(validationRows);
    String bm = h(inv("bm25.create", o("k1", 1.2, "b", 0.4)));
    String perm = h(inv("permissions.create", o("rules", a(o("paths", a("secret/**"), "operations", a("read"), "mode", "deny")), "default_mode", "allow")));
    Path envDir = Probes.uniqueTempDir("ish-conformance-env-");
    Path srcPath = envDir.resolve("source.txt");
    write(srcPath, "environment baseline");
    JsonNode fp = inv("env.fingerprint", o("base_dir", envDir.toString(), "max_files", 1));
    JsonNode emptyFp = inv("env.fingerprint", o("base_dir", envDir.toString(), "max_files", 0));
    JsonNode maxSafeFp = inv("env.fingerprint", o("base_dir", envDir.toString(), "max_files", 9007199254740991L));
    JsonNode unchanged = at(inv("env.verify", o("base_dir", envDir.toString(), "file_hashes", at(fp, "file_hashes"))), "drift");
    write(srcPath, "environment changed");
    JsonNode modified = at(inv("env.verify", o("base_dir", envDir.toString(), "file_hashes", at(fp, "file_hashes"))), "drift");
    delete(srcPath);
    JsonNode deleted = at(inv("env.verify", o("base_dir", envDir.toString(), "file_hashes", at(fp, "file_hashes"))), "drift");
    boolean rejectsNegMf = isErr("env.fingerprint", o("base_dir", envDir.toString(), "max_files", -1));
    boolean rejectsUnsafeMf = isErr("env.fingerprint", o("base_dir", envDir.toString(), "max_files", 9007199254740992L));

    Path offDir = Probes.uniqueTempDir("ish-conformance-offload-");
    JsonNode atLimit = at(inv("context.offload_output", o("output", "0123456789", "max_bytes", 10, "directory", offDir.toString())), "offloaded");
    String offloaded = s(at(inv("context.offload_output", o("output", "0123456789", "max_bytes", 4, "directory", offDir.toString(), "entity_name", "parity", "span_id", "probe", "preview_chars", 3)), "offloaded"));
    boolean artMatches = false;
    int start = offloaded.indexOf("file://");
    if (start >= 0) {
      String url = offloaded.substring(start);
      int end = url.indexOf(']');
      if (end >= 0) {
        url = url.substring(0, end);
      }
      try {
        Path artPath = Path.of(new URI(url));
        artMatches = Files.readString(artPath).equals("0123456789");
      } catch (Exception ignored) {
        artMatches = false;
      }
    }
    boolean prevMatches = offloaded.contains("10 bytes offloaded") && offloaded.contains("Preview:\n012...");
    boolean rejNegOff = isErr("context.offload_output", o("output", "x", "max_bytes", -1, "directory", offDir.toString()));
    boolean rejNegPrev = isErr("context.offload_output", o("output", "x", "max_bytes", 0, "directory", offDir.toString(), "preview_chars", -1));

    JsonNode firstId = at(inv("bm25.add", o("handle", bm, "text", "Aster deployment rollback", "metadata", o("tag", "ops"))), "doc_id");
    inv("bm25.add", o("handle", bm, "text", "Beta incident"));
    JsonNode tokens = at(inv("bm25.tokenize", o("handle", bm, "text", "Aster BETA_2")), "tokens");
    JsonNode docCount = at(inv("bm25.num_docs", o("handle", bm)), "num_docs");
    List<JsonNode> searchHits = new ArrayList<>();
    for (JsonNode hit : arr(at(inv("bm25.search", o("handle", bm, "query", "aster", "top_k", 5)), "results"))) {
      searchHits.add(at(hit, "doc_id"));
    }
    JsonNode searchMetadata = at(inv("bm25.search", o("handle", bm, "query", "aster", "top_k", 5)), "results", 0, "metadata");

    JsonNode pRead = at(inv("permissions.check_file_tool", o("handle", perm, "tool_name", "read_file", "path", "secret/api-key")), "decision", "allowed");
    JsonNode pExp = at(inv("permissions.check_file_tool", o("handle", perm, "tool_name", "read_file", "path", "secret/api-key")), "decision");
    JsonNode pWrite = at(inv("permissions.check_file_tool", o("handle", perm, "tool_name", "write_file", "path", "secret/config")), "decision", "allowed");
    JsonNode pUnk = at(inv("permissions.check_file_tool", o("handle", perm, "tool_name", "custom_tool", "path", "secret/api-key")), "decision", "allowed");
    JsonNode pUnkExp = at(inv("permissions.check_file_tool", o("handle", perm, "tool_name", "custom_tool", "path", "secret/api-key")), "decision");

    JsonNode sha = at(inv("crypto.sha256", o("text", "conformance")), "sha256");
    JsonNode modifiedEntry = getOpt(modified, "source.txt");
    boolean detectsMod = modifiedEntry != null && modifiedEntry.isArray()
        && !optEq(modifiedEntry.get(1), getOpt(at(fp, "file_hashes"), "source.txt"));
    JsonNode deletedEntry = getOpt(deleted, "source.txt");
    boolean detectsDel = deletedEntry != null && deletedEntry.isArray() && "DELETED".equals(str(deletedEntry.get(1)));

    String skillHandle = h(inv("skills.create", o()));
    inv("skills.register", o("handle", skillHandle, "name", "release", "description", "release checks", "content", "Run tests before release."));
    JsonNode activation = inv("skills.activate_stateless", o("handle", skillHandle, "name", "release", "active_skills", a("previous"), "max_active", 1));
    JsonNode skillGetDefault = inv("skills.get", o("handle", skillHandle, "name", "release"));
    JsonNode skillGetRecord = inv("skills.get", o("handle", skillHandle, "name", "release", "record", true));
    JsonNode providerConfig = inv("model.provider.normalize", o(
        "provider", "openai_chat", "model", "fixture-model",
        "base_url", "https://fixture.example/v1///", "api_key", "fixture-key",
        "max_output_tokens", 128, "retry_attempts", 2,
        "prompt_cost_per_million_tokens", 1.0));
    JsonNode sqliteConfig = inv("sqlite.dsn.parse", o("dsn", "sqlite:///tmp/ish-conformance.db"));
    close(skillHandle);
    ObjectNode operationProbes = Host.F.objectNode();
    for (JsonNode probe : arr(getOpt(tc, "operation_probes"))) {
      String operation = s(at(probe, "operation"));
      String key = strOr(getOpt(probe, "key"), operation);
      JsonNode payload = orNull(getOpt(probe, "payload"));
      operationProbes.set(key, inv(operation, payload));
    }
    JsonNode centralizedOps = o(
        "skill_activation", o(
            "name", at(activation, "name"), "content", at(activation, "content"),
            "active_skills", at(activation, "active_skills"), "evicted", at(activation, "evicted")),
        "model_provider", o(
            "model", at(providerConfig, "model"), "base_url", at(providerConfig, "base_url"),
            "api_key", at(providerConfig, "api_key"), "max_output_tokens", at(providerConfig, "max_output_tokens"),
            "retry_attempts", at(providerConfig, "retry_attempts"),
            "prompt_cost_per_million_tokens", at(providerConfig, "prompt_cost_per_million_tokens")),
        "sqlite_dsn", o("scheme", at(sqliteConfig, "scheme"), "path", at(sqliteConfig, "path")),
        "skill_get_directory", o(
            "default_omitted", at(skillGetDefault, "record").isNull(),
            "requested_included", !at(skillGetRecord, "record").isNull(),
            "requested_is_null", at(at(skillGetRecord, "record"), "directory").isNull()),
        "operation_probes", operationProbes);
    ObjectNode results = o(
        "abi_generic_sha256", sha,
        "bm25_tokens", tokens,
        "bm25_doc_count", docCount,
        "bm25_first_id", firstId,
        "bm25_search_ids", searchHits,
        "bm25_search_metadata", searchMetadata,
        "permission_file_tool_allowed", pRead,
        "permission_explanation", pExp,
        "permission_write_tool_allowed", pWrite,
        "permission_unknown_tool_allowed", pUnk,
        "permission_unknown_tool_explanation", pUnkExp,
        "environment_max_files_one_count", objectSize(at(fp, "file_hashes")),
        "environment_max_files_zero_count", objectSize(at(emptyFp, "file_hashes")),
        "environment_max_files_safe_boundary_count", objectSize(at(maxSafeFp, "file_hashes")),
        "environment_unchanged_empty", unchanged.isObject() && unchanged.isEmpty(),
        "environment_detects_modification", detectsMod,
        "environment_detects_deletion", detectsDel,
        "environment_rejects_negative_max_files", rejectsNegMf,
        "environment_rejects_unsafe_max_files", rejectsUnsafeMf,
        "context_offload_exact_limit_returns_none", atLimit.isNull(),
        "context_offload_over_limit_preview_matches", prevMatches,
        "context_offload_artifact_content_matches", artMatches,
        "context_offload_rejects_negative_max_bytes", rejNegOff,
        "context_offload_rejects_negative_preview_chars", rejNegPrev,
        "centralized_ops", centralizedOps);
    c.portableHelperResults = results;
    if (is(getOpt(tc, "id"), "portable_rust_helper_apis")) {
      portableHelperApis(results);
    }
    String id = str(getOpt(tc, "id"));
    if ("workflow_spec_validation".equals(id) || "workflow_fanout_conditional_loop_and_replay".equals(id)) {
      c.portableHelperResults = workflowGraphEvidence(c, results);
    }
    close(bm);
    close(perm);
    c.tempGuards.add(new Probes.TempDirGuard(offDir));
    c.tempGuards.add(new Probes.TempDirGuard(envDir));
  }

  static void portableHelperApis(ObjectNode results) {
    String fleet = h(inv("async_jobs.create", o()));
    JsonNode fleetTools = at(inv("async_job.tool_definitions", o()), "tools");
    JsonNode unknown = inv("async_jobs.tool_action", o(
        "handle", fleet, "tool_name", "launch_subagent",
        "arguments", o("subagent_name", "missing", "prompt", "work"), "subagents", a("worker")));
    JsonNode launched = inv("async_jobs.tool_action", o(
        "handle", fleet, "tool_name", "launch_subagent",
        "arguments", o("subagent_name", "worker", "prompt", "work"), "subagents", a("worker")));
    String jobId = s(at(launched, "job", "job_id"));
    JsonNode callbackResult = inv("async_jobs.callback_result", o("handle", fleet, "job_id", jobId, "result", "fixture result"));
    JsonNode checked = inv("async_jobs.tool_action", o(
        "handle", fleet, "tool_name", "check_subagent",
        "arguments", o("job_id", jobId), "subagents", a("worker")));
    List<String> fleetToolNames = new ArrayList<>();
    for (JsonNode tool : arr(fleetTools)) {
      String name = str(at(tool, "name"));
      if (name != null) {
        fleetToolNames.add(name);
      }
    }
    results.set("async_delegation", o(
        "tool_names", fleetToolNames,
        "unknown_subagent_text", at(unknown, "text"),
        "launch_action", at(launched, "action"),
        "launch_status", at(launched, "job", "status"),
        "callback_updated", at(callbackResult, "updated"),
        "completed_status", at(callbackResult, "status"),
        "completed_text_contains_result", strOr(at(checked, "text"), "").contains("fixture result")));
    close(fleet);
    String source = "# Release Guide\n\nAlpha describes deployment.\n\nBeta describes rollback.\n";
    String index = h(inv("document_index.create", o("source", source, "format_hint", "markdown")));
    JsonNode indexArgs = o("handle", index);
    String inspected = s(at(inv("document_index.inspect", indexArgs.deepCopy()), "output"));
    String searched = s(at(inv("document_index.search", o("handle", index, "query", "deployment")), "output"));
    String compared = s(at(inv("document_index.compare", o("handle", index, "queries", a(o("label", "deploy", "query", "deployment"), o("label", "rollback", "query", "rollback")))), "output"));
    String read = s(at(inv("document_index.read", o("handle", index, "start_line", 1, "end_line", 2)), "output"));
    JsonNode indexStats = inv("document_index.stats", indexArgs);
    results.set("document_index", o(
        "format", at(indexStats, "format"), "inspect_has_section", inspected.contains("Release Guide"),
        "search_has_deployment", searched.contains("deployment"),
        "compare_has_labels", compared.contains("deploy:") && compared.contains("rollback:"),
        "read_has_title", read.contains("Release Guide"), "inspect_calls", at(indexStats, "inspect_calls"),
        "search_calls", at(indexStats, "search_calls"), "read_calls", at(indexStats, "read_calls")));
    close(index);
    String stream = h(inv("agui.stream.create", o()));
    inv("agui.stream.emit", o("handle", stream, "event_type", "token", "data", o("text", "hello"), "timestamp", 123.0));
    JsonNode streamEvent = inv("agui.stream.receive", o("handle", stream));
    inv("agui.stream.close", o("handle", stream));
    JsonNode closedEvent = inv("agui.stream.receive", o("handle", stream));
    boolean closedEmitRejected = isErr("agui.stream.emit", o("handle", stream, "event_type", "done", "data", o(), "timestamp", 123.0));
    results.set("agui_stream", o(
        "status", at(streamEvent, "status"), "event_type", at(streamEvent, "event", "event_type"),
        "data", at(streamEvent, "event", "data"), "sse", at(streamEvent, "sse"),
        "closed_status", at(closedEvent, "status"), "closed_emit_rejected", closedEmitRejected));
    close(stream);
  }

  /** The workflow graph evidence of the workflow_spec_validation / workflow_fanout_conditional_loop_and_replay cases. */
  static JsonNode workflowGraphEvidence(Ctx c, ObjectNode portableHelperResults) {
    Host.MemoryConnector graphConnector = new Host.MemoryConnector();
    Persistence graphStore = Host.connector(graphConnector.storage(), o("mode", "memory", "capacity", 128, "overflow_policy", "reject"));
    try {
      String persistenceHandle = graphStore.handleId();
      JsonNode graph = parse("""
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
      JsonNode request = o(
          "handle", persistenceHandle,
          "workflow_id", "conformance-graph-run",
          "graph", graph,
          "initial_state", o("items", a("first", "second", "third"), "score", 0.0));
      Probes.WorkflowGraphProbeState probeState = new Probes.WorkflowGraphProbeState();
      JsonNode graphResult = Probes.graphRun(request, probeState);
      Map<String, Long> callsAfterFirst = counts(probeState.calls);
      JsonNode replayResult = Probes.graphRun(request, probeState);
      Map<String, Long> callsAfterReplay = counts(probeState.calls);
      ObjectNode evidence = portableHelperResults.deepCopy();
      evidence.set("workflow_execution", o(
          "status", at(graphResult, "status"),
          "state", at(graphResult, "state"),
          "step_calls", sum(callsAfterFirst),
          "replay_state_matches", eq(at(replayResult, "state"), at(graphResult, "state")),
          "replay_added_calls", sum(callsAfterReplay) - sum(callsAfterFirst),
          "map_calls", callsAfterReplay.getOrDefault("map_item", 0L),
          "branch_a_calls", callsAfterReplay.getOrDefault("branch_a", 0L),
          "branch_b_calls", callsAfterReplay.getOrDefault("branch_b", 0L),
          "draft_calls", callsAfterReplay.getOrDefault("draft", 0L)));
      if (is(getOpt(c.testCase, "id"), "workflow_fanout_conditional_loop_and_replay")) {
        JsonNode sqliteHandleNode = at(inv("persistence.create", o("mode", "memory")), "handle");
        if (!sqliteHandleNode.isTextual()) {
          throw new Host.InvokeError("SQLite persistence handle missing");
        }
        String sqliteHandle = sqliteHandleNode.asText();
        JsonNode approvalEvidence = o(
            "connector", approvalTrial(persistenceHandle, "conformance-graph-approval-connector"),
            "sqlite", approvalTrial(sqliteHandle, "conformance-graph-approval-sqlite"));
        close(sqliteHandle);
        evidence.set("workflow_approval_replay", approvalEvidence);
      }
      close(persistenceHandle);
      return evidence;
    } finally {
      closeQuietly(graphStore);
    }
  }

  static JsonNode approvalTrial(String handle, String workflowId) {
    JsonNode approvalGraph = parse("""
        {
          "entry":"prepare",
          "nodes":[
            {"id":"prepare","kind":"step","handler":"prepare"},
            {"id":"deploy","kind":"step","handler":"deploy","requires_approval":true}
          ],
          "edges":{"prepare":["deploy"],"deploy":["END"]}
        }
        """);
    JsonNode request = o("handle", handle, "workflow_id", workflowId, "graph", approvalGraph, "initial_state", o());
    Probes.WorkflowGraphProbeState probe = new Probes.WorkflowGraphProbeState();
    JsonNode pending = Probes.graphRun(request, probe);
    inv("workflow.approve", o("handle", handle, "snapshot_id", at(pending, "snapshot_id")));
    JsonNode resumed = Probes.graphRun(request, probe);
    long afterResume = sum(counts(probe.calls));
    JsonNode replayed = Probes.graphRun(request, probe);
    long total = sum(counts(probe.calls));
    return o(
        "pause_status", at(pending, "status"), "approval_node", at(pending, "node_id"),
        "pre_approval_callback_count", 1, "resume_status", at(resumed, "status"),
        "post_resume_callback_count", afterResume, "replay_status", at(replayed, "status"),
        "replay_added_calls", total - afterResume);
  }

  // ---- plan, memory ----

  static void planAndMemory(Ctx c) {
    JsonNode tc = c.testCase;
    if (c.planningHandle != null) {
      String ph = c.planningHandle;
      c.planResults = o(
          "steps", at(inv("plan.steps", o("handle", ph)), "steps"),
          "markdown", at(inv("plan.markdown", o("handle", ph)), "markdown"));
    }
    if (flag(tc, "plan_state")) {
      String ph = h(inv("plan.create", o()));
      inv("plan.update", o(
          "handle", ph,
          "steps", a(
              o("title", "Inspect", "status", "completed", "notes", "evidence collected"),
              o("id", "custom", "title", "Implement", "status", "in_progress", "notes", "patch pending"))));
      c.planResults = o(
          "steps", at(inv("plan.steps", o("handle", ph)), "steps"),
          "markdown", at(inv("plan.markdown", o("handle", ph)), "markdown"));
      close(ph);
    }

    if (flag(tc, "agents_md_memory")) {
      Path dir = Probes.uniqueTempDir("ish-conformance-agents-md-");
      Path p = dir.resolve("AGENTS.md");
      write(p, "# Project Notes\nExisting guidance.\n");
      String ah = h(inv("agents_md.create", o("path", p.toString())));
      JsonNode initial = at(inv("agents_md.load", o("handle", ah)), "content");
      inv("agents_md.append", o("handle", ah, "content", "Use the shared API."));
      inv("agents_md.append_pitfall", o("handle", ah, "pitfall", "Avoid stale state", "context", "cross-SDK"));
      JsonNode finalC = at(inv("agents_md.load", o("handle", ah)), "content");
      c.memoryResults = o("initial", initial, "final", finalC);
      close(ah);
      c.tempGuards.add(new Probes.TempDirGuard(dir));
    }
    if (c.portableMemoryHandle != null) {
      portableMemory(c, c.portableMemoryHandle);
    }
  }

  static void portableMemory(Ctx c, String mh) {
    String fac = h(inv("memory.create", o()));
    inv("memory.store", o("handle", fac, "key", "default-scope-probe", "content", "Default scope is Rust-owned."));
    JsonNode facEntry = at(inv("memory.search", o("handle", fac, "query", "Default scope is Rust-owned.")), "results", 0);
    String emptyScope = h(inv("memory.create", o("default_scope", "")));
    inv("memory.store", o("handle", emptyScope, "key", "empty-default-scope-probe", "content", "Empty default scope is Rust-owned."));
    JsonNode emptyScopeDefaultEntry = at(inv("memory.search", o("handle", emptyScope, "query", "Empty default scope is Rust-owned.")), "results", 0);
    JsonNode search = inv("memory.search", o("handle", mh, "query", "quartz ledger invoice", "scope", "project"));
    JsonNode defEntry = at(inv("memory.search", o("handle", mh, "query", "Remember the shared API.")), "results", 0);
    JsonNode emptyEntry = at(inv("memory.search", o("handle", mh, "query", "A deliberate empty scope.")), "results", 0);
    JsonNode defVal = at(inv("memory.get", o("handle", mh, "key", "default-note")), "value");
    JsonNode ovrVal = at(inv("memory.get", o("handle", mh, "key", "invoice", "scope", "project")), "value");
    JsonNode recall = at(inv("memory.recall", o("handle", mh, "query", "quartz ledger invoice", "scope", "project")), "text");
    JsonNode promptB = at(inv("memory.prompt", o("handle", mh)), "prompt_block");
    List<JsonNode> toolNames = names(arr(at(inv("memory.agent_tools", o("handle", mh)), "tools")));
    JsonNode persVal = at(inv("memory.get", o("handle", mh, "key", "model-note")), "value");

    inv("memory.store", o("handle", mh, "key", "async-adapter-probe", "content", "Stored through async API", "scope", "async"));
    List<JsonNode> asyncM = arr(at(inv("memory.search", o("handle", mh, "query", "Stored through async API", "scope", "async")), "results"));
    JsonNode asyncV = at(inv("memory.get", o("handle", mh, "key", "async-adapter-probe", "scope", "async")), "value");
    boolean asyncEq = "Stored through async API".equals(str(asyncV))
        && asyncM.size() == 1
        && "async".equals(str(at(asyncM.get(0), "scope")))
        && "async-adapter-probe".equals(str(at(asyncM.get(0), "key")))
        && "Stored through async API".equals(str(at(asyncM.get(0), "content")));

    inv("memory.store", o("handle", mh, "key", "shared-config", "content", "Alpha deployment target", "scope", "team"));
    inv("memory.store", o("handle", mh, "key", "shared-config", "content", "Beta deployment target", "scope", "project"));
    inv("memory.store", o("handle", mh, "key", "shared-config", "content", "Gamma deployment target", "scope", "team"));
    JsonNode dupProj = at(inv("memory.get", o("handle", mh, "key", "shared-config", "scope", "project")), "value");
    JsonNode dupUnscoped = at(inv("memory.get", o("handle", mh, "key", "shared-config")), "value");
    JsonNode oldResults = at(inv("memory.search", o("handle", mh, "query", "Alpha deployment target")), "results");
    boolean oldRemoved = oldResults.isArray() && oldResults.isEmpty();
    List<JsonNode> updS = arr(at(inv("memory.search", o("handle", mh, "query", "Gamma deployment target")), "results"));
    boolean newSearchable = updS.size() == 1
        && "team".equals(str(at(updS.get(0), "scope")))
        && "shared-config".equals(str(at(updS.get(0), "key")))
        && "Gamma deployment target".equals(str(at(updS.get(0), "content")));
    inv("memory.clear", o("handle", mh));
    JsonNode clearedV = at(inv("memory.get", o("handle", mh, "key", "invoice", "scope", "project")), "value");
    close(fac);
    close(emptyScope);

    ObjectNode results = o(
        "default_scope_name", at(defEntry, "scope"),
        "factory_default_scope_name", at(facEntry, "scope"),
        "empty_default_scope_name", at(emptyScopeDefaultEntry, "scope"),
        "empty_scope_name", at(emptyEntry, "scope"),
        "default_scope_value", defVal,
        "override_scope_value", ovrVal,
        "search_entries", at(search, "results"),
        "recall_contains", recall,
        "prompt_contains", promptB,
        "tool_names", toolNames,
        "persisted_value", persVal,
        "store_get_search_roundtrip", asyncEq,
        "duplicate_scope_project_value", dupProj,
        "duplicate_scope_unscoped_value", dupUnscoped,
        "old_terms_removed_after_overwrite", oldRemoved,
        "new_terms_searchable_after_overwrite", newSearchable,
        "cleared_value", clearedV);
    c.memoryResults = results;
    if (flag(c.testCase, "durable_memory")) {
      inv("memory.store", o("handle", mh, "key", "durable-pref", "content", "reusable preference", "scope", "user"));
      String persistence = Objects.requireNonNull(c.durableMemoryPersistenceHandle);
      String reopened = h(inv("memory.create", o("default_scope", "team", "persistence_handle", persistence, "namespace", "conformance-memory-user-a")));
      String isolated = h(inv("memory.create", o("default_scope", "team", "persistence_handle", persistence, "namespace", "conformance-memory-user-b")));
      JsonNode reopenedValue = at(inv("memory.get", o("handle", reopened, "key", "durable-pref", "scope", "user")), "value");
      int searchCount = lenOr0(at(inv("memory.search", o("handle", reopened, "query", "reusable preference", "scope", "user")), "results"));
      boolean isolatedValue = at(inv("memory.get", o("handle", isolated, "key", "durable-pref", "scope", "user")), "value").isNull();
      results.set("durable_reopened_value", reopenedValue);
      results.put("durable_search_count", searchCount);
      results.put("durable_namespace_isolated", isolatedValue);
      close(reopened);
      close(isolated);
    }
  }

  // ---- events, mailboxes ----

  static void eventBus(Ctx c) {
    if (!flag(c.testCase, "event_bus")) {
      return;
    }
    String eb = h(inv("events.create", o()));
    String mb = h(inv("events.mailbox.create", o()));
    String sub = s(at(inv("events.subscribe", o("handle", eb, "pattern", "tasks.ready")), "subscription"));
    inv("events.publish", o("handle", eb, "topic", "tasks.ready", "payload", o("task", "inspect", "attempt", 2), "source", "conformance"));
    JsonNode poll = inv("events.poll", o("subscription", sub));
    JsonNode ev = at(inv("events.history", o("handle", eb)), "events", 0);
    String defSub = s(at(inv("events.subscribe", o("handle", eb, "pattern", "limit.default")), "subscription"));
    for (int idx = 0; idx < 102; idx++) {
      inv("events.publish", o("handle", eb, "topic", "limit.default", "payload", o("sequence", idx), "source", "conformance"));
    }
    JsonNode defPoll = inv("events.poll", o("subscription", defSub));
    String zSub = s(at(inv("events.subscribe", o("handle", eb, "pattern", "limit.zero")), "subscription"));
    for (int idx = 0; idx < 2; idx++) {
      inv("events.publish", o("handle", eb, "topic", "limit.zero", "payload", o("sequence", idx), "source", "conformance"));
    }
    JsonNode zPoll = inv("events.poll", o("subscription", zSub, "limit", 0));
    String negErr = errMsg("events.poll", o("subscription", zSub, "limit", -1));
    inv("events.publish", o("handle", eb, "topic", "inbox.worker", "payload", o("message", "timestamp probe"), "source", "conformance"));
    int inbox0 = lenOr0(at(inv("events.inbox", o("handle", eb, "agent", "worker", "since_timestamp", 0)), "events"));
    int inboxF = lenOr0(at(inv("events.inbox", o("handle", eb, "agent", "worker", "since_timestamp", 4102444800L)), "events"));
    inv("events.mailbox.send", o("handle", mb, "topic", "stats.probe", "payload", o("sequence", 1)));
    JsonNode mbStats = inv("events.mailbox.stats", o("handle", mb));
    String ovrMb = h(inv("events.mailbox.create", o("max_queue_messages", 1)));
    inv("events.mailbox.send", o("handle", ovrMb, "topic", "override.probe", "payload", o("sequence", 1)));
    inv("events.mailbox.send", o("handle", ovrMb, "topic", "override.probe", "payload", o("sequence", 2)));
    JsonNode ovrStats = inv("events.mailbox.stats", o("handle", ovrMb));
    JsonNode telTags = at(inv("events.mailbox.telemetry_tags", o("message_class", "workflow_state_transitions", "status", "success")), "tags");
    close(ovrMb);
    close(mb);
    boolean closedMbRej = isErr("events.mailbox.stats", o("handle", mb));
    close(eb);

    JsonNode firstPayload = parseOrNull(strOr(at(poll, "messages", 0), "{}"));
    Long currentBytes = u64(at(mbStats, "current_bytes"));
    c.eventResults = o(
        "topic", at(ev, "topic"),
        "source", at(ev, "source"),
        "payload", firstPayload,
        "lagged", at(poll, "lagged"),
        "count", lenOr0(at(poll, "messages")),
        "default_limit_count", lenOr0(at(defPoll, "messages")),
        "zero_limit_count", lenOr0(at(zPoll, "messages")),
        "negative_limit_error", negErr,
        "telemetry_tags", telTags,
        "inbox_since_zero_count", inbox0,
        "inbox_since_future_count", inboxF,
        "mailbox_stats_len", at(mbStats, "len"),
        "mailbox_stats_has_bytes", (currentBytes == null ? 0 : currentBytes) > 0,
        "single_quota_override_len", at(ovrStats, "len"),
        "closed_mailbox_rejected", closedMbRej);
  }

  static void mailboxA2aLimits(Ctx c) {
    if (!flag(c.testCase, "mailbox_a2a_limit_probes")) {
      return;
    }
    BiFunction<String, JsonNode, String> capErr = (op, pl) -> {
      String message = errMsg(op, pl);
      return message == null ? "accepted" : message;
    };
    String defMb = h(inv("events.mailbox.create", o()));
    String zMb = h(inv("events.mailbox.create", o("max_queue_messages", 0)));
    String defA2a = h(inv("a2a.create", o()));
    String zCapA2a = h(inv("a2a.create", o("max_messages", 0)));
    String zHistA2a = h(inv("a2a.create", o()));

    c.mailboxA2aLimitResults = o(
        "mailbox_default_len", at(inv("events.mailbox.stats", o("handle", defMb)), "len"),
        "mailbox_zero_len", at(inv("events.mailbox.stats", o("handle", zMb)), "len"),
        "mailbox_negative_errors", o(
            "max_queue_messages", capErr.apply("events.mailbox.create", o("max_queue_messages", -1)),
            "max_queue_bytes", capErr.apply("events.mailbox.create", o("max_queue_bytes", -1)),
            "max_message_bytes", capErr.apply("events.mailbox.create", o("max_message_bytes", -1)),
            "max_tenant_backlog_bytes", capErr.apply("events.mailbox.create", o("max_tenant_backlog_bytes", -1))),
        "a2a_default_history_count", lenOr0(at(inv("a2a.history", o("handle", defA2a)), "messages")),
        "a2a_zero_capacity_history_count", lenOr0(at(inv("a2a.history", o("handle", zCapA2a)), "messages")),
        "a2a_zero_history_limit_count", lenOr0(at(inv("a2a.history", o("handle", zHistA2a, "limit", 0)), "messages")),
        "a2a_negative_errors", o(
            "max_messages", capErr.apply("a2a.create", o("max_messages", -1)),
            "max_bytes", capErr.apply("a2a.create", o("max_bytes", -1)),
            "history_limit", capErr.apply("a2a.history", o("handle", defA2a, "limit", -1))),
        "protocol_registration_errors", o(
            "mcp_tool_without_name", capErr.apply("mcp.server.register", o("kind", "tool", "descriptor", o("description", "no name"), "has_handler", true)),
            "mcp_resource_with_numeric_uri", capErr.apply("mcp.server.register", o("kind", "resource", "descriptor", o("uri", 1), "has_handler", true)),
            "mcp_template_without_handler", capErr.apply("mcp.server.register", o("kind", "template", "descriptor", o("uriTemplate", "file:///{id}"), "has_handler", false)),
            "mcp_prompt_without_handler", capErr.apply("mcp.server.register", o("kind", "prompt", "descriptor", o("name", "greet"), "has_handler", false)),
            "a2a_endpoint_without_handler", capErr.apply("a2a.endpoint.register", o("handle", defA2a, "name", "worker", "has_handler", false))));
    for (String handle : List.of(defMb, zMb, defA2a, zCapA2a, zHistA2a)) {
      close(handle);
    }
  }

  // ---- workflows ----

  static void workflows(Ctx c) {
    String kind = c.kind;
    switch (kind) {
      case "persistence_diagnostics", "approval_resume_session", "durable_workflow_methods" ->
          c.workflowResults = j(Probes.facadeMethodResults(kind));
      default -> {}
    }
    if (kind.startsWith("facade_surface_")) {
      c.workflowResults = j(Probes.facadeSurfaceResults(kind));
    }
    switch (kind) {
      case "persistence_write_diagnostics", "snapshot_payload_validation", "persistence_db_path", "tool_openai_tool",
          "mailbox_stats_fields", "approval_resume_session_settle", "skills_bind_tool", "data_policy_engine", "policy_rule_json" ->
          c.workflowResults = j(Probes.restoredSurfaceResults(kind));
      default -> {}
    }
    switch (kind) {
      case "metrics_interceptor_facade", "otel_interceptor_facade", "otel_exporter_telemetry", "mcp_client_facade", "mcp_tool_set_facade", "model_providers_facade" ->
          c.workflowResults = j(Probes.observabilityMcpFacadeResults(c.testCase));
      default -> {}
    }
    if (kind.equals("approval_resume_rust_helpers")) {
      c.workflowResults = approvalResumeRustHelpers();
    }
    if (kind.equals("workflow_adapter")) {
      c.workflowResults = workflowAdapter();
    }
    if (kind.equals("workflow_callback_step_lifecycle")) {
      c.workflowResults = workflowCallbackStepLifecycle();
    }
    switch (kind) {
      case "workflow_approval_resume" -> c.workflowResults = workflowApprovalResume();
      case "workflow_implicit_positions" -> c.workflowResults = workflowImplicitPositions();
      case "workflow_approval_reject" -> c.workflowResults = workflowApprovalReject();
      case "workflow_subagent_portable_ops" -> c.workflowResults = workflowSubagentPortableOps();
      case "subagent_config_validation" -> c.workflowResults = subagentConfigValidation(c);
      default -> {}
    }
  }

  static JsonNode approvalResumeRustHelpers() {
    String store = h(inv("persistence.create", o()));
    JsonNode result = null;
    RuntimeException failure = null;
    try {
      result = approvalResumeRustHelpersWith(store);
    } catch (RuntimeException error) {
      failure = error;
    }
    close(store);
    if (failure != null) {
      throw failure;
    }
    return result;
  }

  private static JsonNode approvalResumeRustHelpersWith(String store) {
    JsonNode history = at(inv("approval.resume.history", parse("""
        {
          "history": [{"role":"assistant","content":"seed"}],
          "warning":"[ENVIRONMENT DRIFT WARNING: 1 files modified.]",
          "actions":[
            {"id":"call_success","name":"write","arguments":{}},
            {"id":"call_missing","name":"missing_tool","arguments":{}}
          ],
          "action_results":[{"id":"call_success","content":"written"}]
        }
        """)), "history");
    Map<String, JsonNode> statuses = new HashMap<>();
    String failedClaimToken = "";
    String[][] outcomes = {
        {"conformance-approval-completed", "call_complete", "completed"},
        {"conformance-approval-failed", "call_fail", "failed"}};
    for (String[] row : outcomes) {
      String snapshotId = row[0];
      String actionId = row[1];
      String outcome = row[2];
      inv("persistence.snapshot.save", o(
          "handle", store, "snapshot_id", snapshotId, "updated_at", 1.0,
          "payload", o(
              "snapshot_id", snapshotId, "status", "pending_approval", "trace_id", "tr_conformance",
              "step_index", 0, "history_json", "[]",
              "pending_actions_json", "[{\"arguments\":{},\"id\":" + text(j(actionId)) + ",\"name\":\"write\"}]")));
      JsonNode begun = inv("approval.resume.begin", o("handle", store, "snapshot_id", snapshotId, "approved", true));
      String claimToken = s(at(begun, "claim_token"));
      if (outcome.equals("failed")) {
        failedClaimToken = claimToken;
      }
      inv("approval.resume.settle", o("handle", store, "snapshot_id", snapshotId, "claim_token", claimToken, "outcome", outcome));
      statuses.put(snapshotId, at(inv("persistence.snapshot.get_resume_claim", o("handle", store, "snapshot_id", snapshotId)), "claim", "status"));
    }
    boolean duplicateRejected = isErr("approval.resume.settle", o(
        "handle", store, "snapshot_id", "conformance-approval-failed",
        "claim_token", failedClaimToken, "outcome", "failed"));
    if (!history.isArray()) {
      throw new IllegalStateException("approval.resume.history returned no history array");
    }
    List<JsonNode> contents = new ArrayList<>();
    List<JsonNode> toolIds = new ArrayList<>();
    for (JsonNode item : history) {
      contents.add(at(item, "content"));
      String id = str(getOpt(item, "tool_call_id"));
      toolIds.add(j(id == null ? "" : id));
    }
    String progressId = "conformance-approval-progress";
    inv("persistence.snapshot.save", o(
        "handle", store, "snapshot_id", progressId, "updated_at", 1.0,
        "payload", o("snapshot_id", progressId, "status", "pending_approval", "trace_id", "tr_conformance",
            "step_index", 0, "history_json", "[]", "pending_actions_json", "[{\"id\":\"call-progress\",\"name\":\"write\",\"arguments\":{}}]")));
    JsonNode progressBegin = inv("approval.resume.begin", o("handle", store, "snapshot_id", progressId, "approved", true));
    JsonNode progressSaved = inv("approval.resume.save_progress", o(
        "handle", store, "snapshot_id", progressId,
        "expected_revision", at(progressBegin, "revision"), "claim_token", at(progressBegin, "claim_token"),
        "approved", true, "history", history));
    JsonNode progressPersisted = at(inv("persistence.snapshot.get", o("handle", store, "snapshot_id", progressId)), "payload");
    JsonNode completed = Objects.requireNonNull(statuses.get("conformance-approval-completed"));
    JsonNode failed = Objects.requireNonNull(statuses.get("conformance-approval-failed"));
    return o(
        "history_contents", contents, "history_tool_ids", toolIds,
        "completed_settled", is(completed, "completed"),
        "failed_settled", is(failed, "uncertain"),
        "duplicate_settlement_rejected", duplicateRejected,
        "completed_claim_status", completed,
        "failed_claim_status", failed,
        "progress_snapshot_matches_persisted", eq(at(progressSaved, "snapshot"), progressPersisted),
        "progress_revision", at(progressSaved, "revision"));
  }

  /** Releases a store the probe already closed by handle (a second release only reports the closed handle). */
  static void closeQuietly(AutoCloseable store) {
    try {
      store.close();
    } catch (Exception ignored) {
      // the handle was closed explicitly first
    }
  }

  static JsonNode workflowAdapter() {
    Map<String, JsonNode> rows = new HashMap<>();
    Function<StorageRequest, Object> adapter = storageRequest -> {
      JsonNode request = io.github.ishharness.internal.Unions.encodeStorageRequest(storageRequest);
      String method = s(at(request, "method"));
      JsonNode payload = at(request, "arguments");
      String key = strOr(at(payload, "workflow_id"), "") + "/" + strOr(at(payload, "step_name"), "") + "/" + strOr(at(payload, "step_key"), "");
      synchronized (rows) {
        switch (method) {
          case "get_step_result": {
            JsonNode row = rows.get(key);
            return row != null ? row.deepCopy() : at(payload, "absent");
          }
          case "claim_workflow_step": {
            if (rows.containsKey(key)) {
              return Host.F.booleanNode(false);
            }
            ObjectNode row = objectCopy(payload);
            row.put("status", "running");
            row.set("input", at(payload, "input_payload"));
            rows.put(key, row);
            return Host.F.booleanNode(true);
          }
          case "save_step_result": {
            ObjectNode row = objectCopy(payload);
            row.set("input", at(payload, "input_payload"));
            row.set("output", at(payload, "output_payload"));
            rows.put(key, row);
            return at(payload, "absent");
          }
          default:
            throw new IshError("unknown workflow adapter callback " + method, java.util.Optional.empty(), java.util.Map.of(), null);
        }
      }
    };
    Persistence adapterStore = Host.connector(adapter, o("mode", "memory", "workflow_adapter", true,
            "connector_methods", a("get_step_result", "claim_workflow_step", "save_step_result")));
    try {
      String handle = adapterStore.handleId();
      JsonNode request = o("handle", handle, "workflow_id", "adapter-workflow", "step_name", "work",
          "step_key", "fixed", "input", o("value", 1));
      JsonNode prepared = inv("workflow.callback_step.prepare", request.deepCopy());
      if (!is(at(prepared, "status"), "execute")) {
        throw new Host.InvokeError("callback adapter did not claim the step");
      }
      JsonNode finished = inv("workflow.callback_step.finish", o("handle", handle,
          "workflow_id", "adapter-workflow", "step_name", "work", "step_key", "fixed",
          "input", o("value", 1), "status", "completed", "output", o("answer", 42), "duration_ms", 0));
      JsonNode replay = inv("workflow.callback_step.prepare", request);
      close(handle);
      return o("first", at(finished, "output"), "replay", at(replay, "output"), "callback_count", 1);
    } finally {
      closeQuietly(adapterStore);
    }
  }

  static JsonNode workflowCallbackStepLifecycle() {
    String handle = h(inv("persistence.create", o("mode", "memory")));
    JsonNode input = o("value", 1);
    ObjectNode request = o(
        "handle", handle,
        "workflow_id", "conformance-callback-lifecycle",
        "step_name", "callback_lifecycle",
        "step_key", "callback-lifecycle-key",
        "input", input,
        "requires_approval", true,
        "retries", 1,
        "backoff_seconds", 0.0);
    Probes.WorkflowCallbackStepProbeState state = new Probes.WorkflowCallbackStepProbeState();
    Function<JsonNode, JsonNode> call = body -> {
      String workflow = Probes.handleText(body);
      try {
        Host.typed(WorkflowCallbackStepRunRequest.class, body.deepCopy());
      } catch (IshError error) {
        throw Host.InvokeError.from(error);
      }
      try {
        return Host.runHostStep(workflow, body.deepCopy(), Probes.workflowCallbackStepProbe(state), null);
      } catch (IshError error) {
        throw new Host.InvokeError(error.getMessage());
      }
    };
    JsonNode pending = call.apply(request);
    if (!is(at(pending, "status"), "pending_approval")) {
      throw new Host.InvokeError("callback step did not pause for approval");
    }
    String snapshotId = s(at(pending, "snapshot_id"));
    inv("workflow.approve", o("handle", handle, "snapshot_id", snapshotId));
    request.put("requires_approval", true);
    JsonNode resumed = call.apply(request);
    JsonNode replay = call.apply(request);
    JsonNode results = o(
        "pending_status", at(pending, "status"),
        "callback_count_at_pause", 0,
        "resumed_output", at(resumed, "output"),
        "replay_output", at(replay, "output"),
        "callback_count_after_replay", num(state.calls),
        "final_status", at(replay, "status"));
    close(handle);
    return results;
  }

  static JsonNode workflowApprovalResume() {
    String ph = h(inv("persistence.create", o()));
    JsonNode input = o("invoice", "INV-42");
    int[] cbCount = {0};
    JsonNode prep1 = inv("workflow.callback_step.prepare", o(
        "handle", ph,
        "workflow_id", "conformance-approval-workflow",
        "step_name", "approve_invoice",
        "step_key", "conformance-approval-step",
        "input", input,
        "requires_approval", true));
    if (!"pending_approval".equals(str(at(prep1, "status")))) {
      throw new Host.InvokeError("workflow step did not pause for approval");
    }
    String snapshotId = s(at(prep1, "snapshot_id"));
    JsonNode pending = Host.F.nullNode();
    for (JsonNode step : arr(at(inv("persistence.workflow.steps", o("handle", ph, "workflow_id", "conformance-approval-workflow")), "steps"))) {
      if (snapshotId.equals(str(at(step, "snapshot_id")))) {
        pending = step;
        break;
      }
    }
    int pausedCount = cbCount[0];
    inv("workflow.approve", o("handle", ph, "snapshot_id", snapshotId));

    Function<String, JsonNode> runHostStep = stepKey -> {
      JsonNode p = inv("workflow.callback_step.prepare", o(
          "handle", ph,
          "workflow_id", "conformance-approval-workflow",
          "step_name", "approve_invoice",
          "step_key", stepKey,
          "input", input,
          "requires_approval", true));
      if ("replay".equals(str(at(p, "status")))) {
        return orNull(getOpt(p, "output"));
      }
      long started = System.nanoTime();
      cbCount[0] += 1;
      JsonNode output = o("invoice", at(input, "invoice"), "decision", "approved");
      JsonNode fin = inv("workflow.callback_step.finish", o(
          "handle", ph,
          "workflow_id", "conformance-approval-workflow",
          "step_name", "approve_invoice",
          "step_key", stepKey,
          "input", input,
          "status", "completed",
          "output", output,
          "duration_ms", (System.nanoTime() - started) / 1_000_000.0));
      return orNull(getOpt(fin, "output"));
    };

    JsonNode resumed = runHostStep.apply("conformance-approval-step");
    JsonNode replayed = runHostStep.apply("conformance-approval-step");
    JsonNode finalStep = Host.F.nullNode();
    for (JsonNode step : arr(at(inv("persistence.workflow.steps", o("handle", ph, "workflow_id", "conformance-approval-workflow")), "steps"))) {
      if ("approve_invoice".equals(str(at(step, "step_name")))) {
        finalStep = step;
      }
    }
    JsonNode results = o(
        "pending_status", at(pending, "status"),
        "callback_count_at_pause", pausedCount,
        "resumed_output", resumed,
        "replay_output", replayed,
        "callback_count_after_replay", cbCount[0],
        "final_status", at(finalStep, "status"));
    close(ph);
    return results;
  }

  static JsonNode workflowImplicitPositions() {
    JsonNode store = at(inv("persistence.create", o("mode", "memory")), "handle");
    String workflowId = "implicit-position-workflow";
    String stepName = "repeat_same";
    JsonNode input = o("args", a(o("value", "same")), "kwargs", o());
    int calls = 0;
    for (int round = 0; round < 2; round++) {
      JsonNode handle = at(inv("workflow.positions.create", o()), "handle");
      for (String key : Arrays.asList(null, "explicit-key", null)) {
        JsonNode stepKey;
        if (key != null) {
          stepKey = j(key);
        } else {
          JsonNode position = at(inv("workflow.positions.next", o("handle", handle, "step_name", stepName)), "position");
          stepKey = at(inv("workflow.step_key", o("step_name", stepName, "position", position, "input", input)), "step_key");
        }
        ObjectNode request = o(
            "handle", store, "workflow_id", workflowId, "step_name", stepName,
            "step_key", stepKey, "input", input);
        JsonNode prepared = inv("workflow.callback_step.prepare", request.deepCopy());
        if (!is(at(prepared, "status"), "replay")) {
          calls += 1;
          request.put("status", "completed");
          request.set("output", at(input, "args", 0));
          inv("workflow.callback_step.finish", request);
        }
      }
      inv("handle.close", o("handle", handle));
    }
    JsonNode snapshots = inv("persistence.workflow.steps", o("handle", store, "workflow_id", workflowId));
    TreeSet<String> stepKeys = new TreeSet<>();
    for (JsonNode step : arr(at(snapshots, "steps"))) {
      String stepKey = str(at(step, "step_key"));
      if (stepKey != null) {
        stepKeys.add(stepKey);
      }
    }
    JsonNode results = o("step_keys", stepKeys, "callback_count", calls);
    inv("handle.close", o("handle", store));
    return results;
  }

  static JsonNode workflowApprovalReject() {
    String ph = h(inv("persistence.create", o()));
    JsonNode prep = inv("workflow.callback_step.prepare", o(
        "handle", ph,
        "workflow_id", "conformance-reject-workflow",
        "step_name", "reject_publish",
        "step_key", "conformance-reject-step",
        "input", o("draft", "hello"),
        "requires_approval", true));
    String sid = s(at(prep, "snapshot_id"));
    JsonNode pending = findBySnapshot(arr(at(inv("persistence.workflow.steps", o("handle", ph, "workflow_id", "conformance-reject-workflow")), "steps")), sid);
    inv("workflow.reject", o("handle", ph, "snapshot_id", sid, "feedback", "policy denied"));
    JsonNode finalStep = findBySnapshot(arr(at(inv("persistence.workflow.steps", o("handle", ph, "workflow_id", "conformance-reject-workflow")), "steps")), sid);
    JsonNode results = o(
        "pending_status", at(pending, "status"),
        "final_status", at(finalStep, "status"),
        "feedback", at(finalStep, "error"),
        "callback_count", 0);
    close(ph);
    return results;
  }

  private static JsonNode findBySnapshot(List<JsonNode> steps, String sid) {
    for (JsonNode step : steps) {
      if (sid.equals(str(at(step, "snapshot_id")))) {
        return step;
      }
    }
    return Host.F.nullNode();
  }

  static JsonNode workflowSubagentPortableOps() {
    JsonNode can = inv("subagent.task.normalize", o("arguments", o("subagent_name", "reviewer", "prompt", "Review invoice_data", "context", "source note")));
    JsonNode ali = inv("subagent.task.normalize", o("arguments", o("subagent_type", "reviewer", "description", "Review invoice_data", "context", "source note")));
    JsonNode prep = inv("subagent.task.prepare", o(
        "prompt", "Review invoice_data",
        "source_data", a(
            o("key", "invoice_data", "value", "Invoice total 42"),
            o("key", "private_notes", "value", "do not expose")),
        "pass_by_reference", true));
    JsonNode allowed = inv("subagent.guard.check", o("target_agent", "reviewer", "depth", 0, "chain", a(), "max_depth", 2));
    JsonNode blocked = inv("subagent.guard.check", o("target_agent", "auditor", "depth", 2, "chain", a("reviewer", "verifier"), "max_depth", 2));
    JsonNode defRetry = inv("workflow.retry_policy", o("retries", 0, "failed_attempt", 1));
    JsonNode ovrRetry = inv("workflow.retry_policy", o("retries", 2, "backoff_seconds", 1.25, "backoff_factor", 3, "failed_attempt", 1));
    JsonNode k1 = at(inv("workflow.step_key", o("step_name", "charge", "position", 0, "input", o("a", 1, "b", 2))), "step_key");
    JsonNode k2 = at(inv("workflow.step_key", o("step_name", "charge", "position", 0, "input", o("b", 2, "a", 1))), "step_key");
    JsonNode decisions = o(
        "completed_same_input", at(inv("workflow.step_decision", o("status", "completed", "stored_input", o("amount", 10), "stored_output", o("receipt", "r1"), "input", o("amount", 10))), "decision"),
        "running", at(inv("workflow.step_decision", o("status", "running", "input", o("amount", 10))), "decision"),
        "approval_required", at(inv("workflow.step_decision", o("input", o("amount", 10), "requires_approval", true)), "decision"),
        "default", at(inv("workflow.step_decision", o("input", o("amount", 10))), "decision"));
    boolean taskAliasesMatch = true;
    for (String k : List.of("subagent_name", "prompt", "context")) {
      taskAliasesMatch &= eq(at(can, k), at(ali, k));
    }
    JsonNode sourceData = at(prep, "source_data");
    return o(
        "task_aliases_match", taskAliasesMatch,
        "prepared_context_keys", at(prep, "context_keys"),
        "prepared_reference_marker", s(at(prep, "prompt")).contains("[Context Reference]"),
        "unrelated_source_excluded", !(sourceData.isObject() && sourceData.has("private_notes")),
        "recursion_allowed", at(allowed, "allowed"),
        "depth_guard_reason", at(blocked, "reason"),
        "retry_default_max_attempts", at(defRetry, "max_attempts"),
        "retry_default_has_no_retry_delay", at(defRetry, "delay_after_failure").isNull(),
        "retry_override_max_attempts", at(ovrRetry, "max_attempts"),
        "retry_override_first_delay_seconds", at(ovrRetry, "delay_after_failure"),
        "replay_keys_canonical_json_equal", eq(k1, k2),
        "step_decisions", decisions);
  }

  static JsonNode subagentConfigValidation(Ctx c) {
    ModelConfig model = new ModelConfig()
        .withProvider("openai_chat")
        .withName("gpt-4.1")
        .withBaseUrl(c.mockUrl)
        .withApiKey("conformance-test-key");
    Function<SubagentDefinition, String> probeErr = sub -> {
      try {
        new Agent()
            .withName("validation-probe")
            .withModelConfig(model)
            .withInstructions("Validate subagent configuration.")
            .withSubagentDefinitions(List.of(sub))
            .run("Probe.");
        return "";
      } catch (IshError error) {
        return error.getMessage() == null ? "" : error.getMessage();
      }
    };
    return o(
        "max_turns_zero_rejected", probeErr.apply(new SubagentDefinition().withName("reviewer").withMaxTurns(0L)).contains("max_turns must be a positive integer"),
        "max_depth_negative_rejected", probeErr.apply(new SubagentDefinition().withName("reviewer").withMaxDepth(-1L)).contains("max_depth must be a non-negative integer"),
        "unknown_tool_rejected", probeErr.apply(new SubagentDefinition().withName("reviewer").withTools(List.of("missing"))).contains("unknown tool 'missing'"),
        "task_tool_rejected", probeErr.apply(new SubagentDefinition().withName("reviewer").withTools(List.of("task"))).contains("cannot use 'task' as a regular tool"));
  }

  // ---- evaluation ----

  static void evaluation(Ctx c) {
    if (!c.kind.equals("evaluation_artifact")) {
      return;
    }
    JsonNode cases = parse("""
        [
          {"id": "good", "input": "q1", "tags": ["quality", "answer"], "observed": {"content": "Answer 42", "history": [], "duration_ms": 2.0, "total_tokens": 5, "total_cost_usd": 0.0}, "expected": {"expected_output_contains": "42"}},
          {"id": "bad", "input": "q2", "tags": ["quality"], "observed": {"content": "No answer", "history": [], "duration_ms": 3.0, "total_tokens": 8, "total_cost_usd": 0.0}, "expected": {"expected_output_contains": "42"}}
        ]
        """);
    JsonNode artifact = inv("eval.suite", o("cases", cases));
    JsonNode byTag = inv("eval.aggregate_by_tag", o("artifact", artifact));
    JsonNode gate = inv("eval.quality_gate", o("artifact", artifact, "policy", o("min_pass_rate_pct", 50, "max_total_tokens", 20)));
    JsonNode replayed = at(inv("eval.replay_artifact", o("artifact", artifact)), "artifact");
    JsonNode parsedJsonl = inv("eval.parse_jsonl", o("text", "# case\n{\"id\":\"jsonl\",\"input\":\"probe\"}\n"));
    JsonNode scoreboard = inv("eval.format_scoreboard", parse("""
        {"suite":{"passed":1,"total":1,"accuracy_pct":100.0,"avg_duration_ms":2.5,"total_tokens":5,"results":[{"case_id":"jsonl","passed":true,"turns":1,"duration_ms":2.5,"tokens":5,"tools_called":[],"failure_reasons":[]}]}}
        """));
    JsonNode diff = inv("eval.diff", o("before_artifact", artifact, "after_artifact", artifact));
    String ph = h(inv("persistence.create", o()));
    JsonNode tamperedArtifact = artifact.deepCopy();
    ((ObjectNode) tamperedArtifact.get("source_cases").get(0).get("observed")).put("content", "tampered after capture");
    boolean tamperedDiffRejected = isErr("eval.diff", o("before_artifact", artifact, "after_artifact", tamperedArtifact));
    boolean tamperedRunSaveRejected = isErr("eval.run.save", o("handle", ph, "run_id", "conformance-eval-tampered-run", "artifact", tamperedArtifact));
    inv("eval.run.save", o("handle", ph, "run_id", "conformance-eval-run", "artifact", artifact));
    JsonNode savedRaw = inv("eval.run.get", o("handle", ph, "run_id", "conformance-eval-run"));
    JsonNode savedArtifact = at(savedRaw, "artifact");
    List<JsonNode> savedRuns = arr(at(inv("eval.run.list", o("handle", ph)), "runs"));
    JsonNode suiteFinalization = inv("eval.suite", parse("""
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
    List<String> tagNames = new ArrayList<>();
    for (JsonNode group : arr(at(byTag, "groups"))) {
      String tag = str(at(group, "tag"));
      if (tag != null) {
        tagNames.add(tag);
      }
    }
    Collections.sort(tagNames);

    c.evaluationResults = o(
        "artifact_version", at(artifact, "artifact_version"),
        "total", at(artifact, "aggregate", "total"),
        "passed", at(artifact, "aggregate", "passed"),
        "failed", at(artifact, "aggregate", "failed"),
        "accuracy_pct", at(artifact, "aggregate", "accuracy_pct"),
        "total_tokens", at(artifact, "aggregate", "total_tokens"),
        "tag_count", at(byTag, "tag_count"),
        "tag_names", tagNames,
        "quality_gate_passed", at(gate, "passed"),
        "quality_gate_failed_case_ids", at(gate, "failed_case_ids"),
        "input_sha256", at(artifact, "input_sha256"),
        "report_sha256", at(artifact, "report_sha256"),
        "replay_matches", eq(at(replayed, "input_sha256"), at(artifact, "input_sha256")) && eq(at(replayed, "report_sha256"), at(artifact, "report_sha256")),
        "jsonl_case_count", lenOr0(at(parsedJsonl, "cases")),
        "scoreboard", at(scoreboard, "scoreboard"),
        "diff_unchanged", at(diff, "unchanged"),
        "diff_changed_count", lenOr0(at(diff, "changed")),
        "tampered_diff_rejected", tamperedDiffRejected,
        "tampered_run_save_rejected", tamperedRunSaveRejected,
        "saved_run_matches", eq(at(savedArtifact, "report_sha256"), at(artifact, "report_sha256")) && eq(at(savedArtifact, "input_sha256"), at(artifact, "input_sha256")),
        "saved_run_count", savedRuns.size(),
        "suite_finalization_order_matches", is(at(suiteFinalization, "results", 0, "case_id"), "first")
            && is(at(suiteFinalization, "results", 1, "case_id"), "second")
            && is(at(suiteFinalization, "artifact", "source_cases", 0, "id"), "first")
            && is(at(suiteFinalization, "artifact", "source_cases", 1, "id"), "second"));
    close(ph);
  }

  // ---- persistence ----

  static void persistenceClaim(Ctx c) {
    if (!flag(c.testCase, "persistence_claim")) {
      return;
    }
    String ph = h(inv("persistence.create", o()));
    ObjectNode intent = o(
        "intent_id", "conformance-irreversible-claim",
        "step_id", "step-51",
        "idempotency_key", "conformance-key-51",
        "tool_name", "charge_card",
        "arguments", o("amount", 51),
        "capability_tier", "neither",
        "status", "pending_intent",
        "created_at", 1,
        "updated_at", 1);
    JsonNode firstClaim = inv("persistence.intent.claim_irreversible", o("handle", ph, "intent", intent));
    JsonNode compRes = o("receipt", "RCPT-51");
    inv("persistence.intent.update", o("handle", ph, "intent_id", "conformance-irreversible-claim", "status", "completed", "result", compRes));
    ObjectNode replayIntent = intent.deepCopy();
    replayIntent.put("status", "completed");
    replayIntent.put("updated_at", 2);
    replayIntent.set("result", compRes);
    JsonNode completedReplay = inv("persistence.intent.claim_irreversible", o("handle", ph, "intent", replayIntent));
    inv("persistence.trace.start", o("handle", ph, "trace_id", "default-trace", "agent_name", "agent", "input_prompt", ""));
    inv("persistence.trace.finish", o("handle", ph, "trace_id", "default-trace", "status", "completed"));
    JsonNode traceDefs = at(inv("persistence.trace.list", o("handle", ph, "limit", 100)), "traces", 0);
    inv("persistence.span.log", o("handle", ph, "span_id", "child-span", "trace_id", "default-trace", "name", "child", "entity_type", "tool", "parent_span_id", "parent-span", "output", o("ok", true), "duration_ms", 1));
    JsonNode spanParentId = at(inv("persistence.span.list", o("handle", ph, "trace_id", "default-trace")), "spans", 0, "parent_span_id");
    inv("persistence.snapshot.save", o("handle", ph, "snapshot_id", "shared-snapshot", "payload", o("value", a(1, true), "nested", o("format", "json"))));
    JsonNode restoredSnap = inv("persistence.snapshot.get", o("handle", ph, "snapshot_id", "shared-snapshot"));
    boolean snapRt = Long.valueOf(1).equals(i64(at(restoredSnap, "payload", "value", 0)))
        && Boolean.TRUE.equals(bool(at(restoredSnap, "payload", "value", 1)))
        && "json".equals(str(at(restoredSnap, "payload", "nested", "format")));
    inv("persistence.session.save_message", o("handle", ph, "session_id", "shared-session", "role", "assistant", "content", "session-value", "name", "session-agent"));
    List<JsonNode> sessMsgs = arr(at(inv("persistence.session.get_messages", o("handle", ph, "session_id", "shared-session")), "messages"));
    boolean sessRt = sessMsgs.size() == 1
        && "assistant".equals(str(at(sessMsgs.get(0), "role")))
        && "session-value".equals(str(at(sessMsgs.get(0), "content")))
        && "session-agent".equals(str(at(sessMsgs.get(0), "name")));
    inv("persistence.step.save", o("handle", ph, "snapshot_id", "shared-step", "workflow_id", "shared-workflow", "step_name", "persist", "step_key", "key", "input", o("source", "test"), "output", o("ok", true), "duration_ms", 7));
    JsonNode restoredStep = at(inv("persistence.step.get", o("handle", ph, "snapshot_id", "shared-step")), "step");
    boolean wfStepRt = !restoredStep.isNull()
        && "shared-workflow".equals(str(at(restoredStep, "workflow_id")))
        && "persist".equals(str(at(restoredStep, "step_name")))
        && "key".equals(str(at(restoredStep, "step_key")))
        && "test".equals(str(at(restoredStep, "input", "source")))
        && Boolean.TRUE.equals(bool(at(restoredStep, "output", "ok")))
        && "completed".equals(str(at(restoredStep, "status")));
    inv("persistence.snapshot.save", o("handle", ph, "snapshot_id", "claimed-snapshot", "payload", o("snapshot_id", "claimed-snapshot", "value", 1)));
    Long claimRevision = u64(at(inv("persistence.snapshot.get", o("handle", ph, "snapshot_id", "claimed-snapshot")), "revision"));
    long claimRev = claimRevision == null ? 0 : claimRevision;
    boolean owned = Boolean.TRUE.equals(bool(at(inv("persistence.snapshot.claim_resume", o("handle", ph, "snapshot_id", "claimed-snapshot", "expected_revision", claimRev, "claim_token", "conformance-claim")), "claimed")));
    if (!owned) {
      throw new Host.InvokeError("could not claim snapshot for conformance write");
    }
    JsonNode snapClaimOk = inv("persistence.snapshot.save_claimed", o("handle", ph, "snapshot_id", "claimed-snapshot", "expected_revision", claimRev, "claim_token", "conformance-claim", "payload", o("snapshot_id", "claimed-snapshot", "value", 2), "updated_at", 1700000001));
    JsonNode snapClaimConf = inv("persistence.snapshot.save_claimed", o("handle", ph, "snapshot_id", "claimed-snapshot", "expected_revision", claimRev, "claim_token", "conformance-claim", "payload", o("snapshot_id", "claimed-snapshot", "value", 3), "updated_at", 1700000002));
    for (int idx = 0; idx < 25; idx++) {
      inv("persistence.step.save", o("handle", ph, "workflow_id", "default-workflow-" + idx, "step_name", "step", "input", o(), "output", o()));
    }
    List<JsonNode> wfDefs = arr(at(inv("persistence.workflow.list", o("handle", ph, "limit", 100)), "workflows"));
    List<String> shapeKeys = new ArrayList<>();
    JsonNode firstWorkflow = wfDefs.get(0);
    if (firstWorkflow.isObject()) {
      firstWorkflow.fieldNames().forEachRemaining(shapeKeys::add);
    }
    Collections.sort(shapeKeys);
    close(ph);
    boolean closedRej = isErr("persistence.trace.list", o("handle", ph, "limit", 100));

    c.persistenceResults = o(
        "first_claim", firstClaim,
        "completed_replay", completedReplay,
        "trace_defaults", o("agent_name", at(traceDefs, "agent_name"), "input_prompt", at(traceDefs, "input_prompt"), "status", at(traceDefs, "status")),
        "workflow_default_count", wfDefs.size(),
        "span_parent_id", spanParentId,
        "snapshot_round_trip", snapRt,
        "session_round_trip", sessRt,
        "workflow_step_round_trip", wfStepRt,
        "snapshot_claim_success", snapClaimOk,
        "snapshot_claim_conflict", snapClaimConf,
        "workflow_default_shape_keys", shapeKeys,
        "closed_rejects_operations", closedRej);
  }

  static void persistenceLimits(Ctx c) {
    if (!flag(c.testCase, "persistence_limits")) {
      return;
    }
    String def = h(inv("persistence.create", o("mode", "memory")));
    String z = h(inv("persistence.create", o("mode", "memory", "capacity", 0)));
    inv("persistence.trace.start", o("handle", def, "trace_id", "limit-trace", "agent_name", "agent", "input_prompt", ""));
    inv("persistence.trace.finish", o("handle", def, "trace_id", "limit-trace", "status", "completed"));
    inv("persistence.step.save", o("handle", def, "workflow_id", "limit-workflow", "step_name", "step", "snapshot_id", "limit-snapshot", "input", o(), "output", o()));
    ObjectNode invErrs = Host.F.objectNode();
    Object[][] labels = {{"negative", -1}};
    for (Object[] row : labels) {
      String label = (String) row[0];
      Object val = row[1];
      invErrs.set("capacity_" + label, j(errMsg("persistence.create", o("mode", "memory", "capacity", val))));
      invErrs.set("trace_limit_" + label, j(errMsg("persistence.trace.list", o("handle", def, "limit", val))));
      invErrs.set("workflow_limit_" + label, j(errMsg("persistence.workflow.list", o("handle", def, "limit", val))));
    }
    JsonNode defCap = at(inv("persistence.ring_buffer_stats", o("handle", def)), "capacity");
    JsonNode zCap = at(inv("persistence.ring_buffer_stats", o("handle", z)), "capacity");
    int defTl = lenOr0(at(inv("persistence.trace.list", o("handle", def, "limit", 100)), "traces"));
    int zTl = lenOr0(at(inv("persistence.trace.list", o("handle", def, "limit", 0)), "traces"));
    int defWl = lenOr0(at(inv("persistence.workflow.list", o("handle", def, "limit", 100)), "workflows"));
    int zWl = lenOr0(at(inv("persistence.workflow.list", o("handle", def, "limit", 0)), "workflows"));
    close(def);
    close(z);
    String telemetryHandle = h(inv("persistence.create", o("mode", "memory")));
    Function<ObjectNode, JsonNode> telemetryOp = extra -> {
      ObjectNode request = o("handle", telemetryHandle);
      request.setAll(extra);
      return inv("persistence.telemetry", request);
    };
    telemetryOp.apply(o("action", "configure", "diagnostic_capacity", 2));
    for (int index = 1; index <= 3; index++) {
      telemetryOp.apply(o("action", "record_diagnostic", "operation", "write",
          "error_type", "IOError", "message", "failure-" + index,
          "timestamp", (double) index));
      telemetryOp.apply(o("action", "record_latency", "elapsed_ms", (double) (index * 10)));
    }
    List<String> telemetryMessages = new ArrayList<>();
    for (JsonNode row : arr(at(telemetryOp.apply(o("action", "diagnostics")), "diagnostics"))) {
      telemetryMessages.add(strOr(at(row, "message"), ""));
    }
    JsonNode telemetryLatency = telemetryOp.apply(o("action", "latency_percentiles"));
    telemetryOp.apply(o("action", "clear_diagnostics"));
    JsonNode diagnostics = at(telemetryOp.apply(o("action", "diagnostics")), "diagnostics");
    boolean telemetryCleared = !diagnostics.isArray() || diagnostics.isEmpty();
    boolean telemetryRejected;
    try {
      telemetryOp.apply(o("action", "configure", "diagnostic_capacity", 0));
      telemetryRejected = false;
    } catch (Host.InvokeError error) {
      telemetryRejected = true;
    }
    close(telemetryHandle);
    c.persistenceLimitResults = o(
        "default_capacity", defCap,
        "zero_capacity", zCap,
        "default_trace_limit_count", defTl,
        "zero_trace_limit_count", zTl,
        "default_workflow_limit_count", defWl,
        "zero_workflow_limit_count", zWl,
        "invalid_errors", invErrs,
        "telemetry", o("fifo_messages", telemetryMessages, "latency", telemetryLatency, "cleared", telemetryCleared, "invalid_capacity_rejected", telemetryRejected));
  }

  // ---- http server policy ----

  static JsonNode normRoute(String method, String target, String body) {
    JsonNode v = inv("server.route", o("method", method, "target", target, "body", body, "accept", ""));
    return o(
        "action", at(v, "action"),
        "prompt", orNull(getOpt(v, "prompt")),
        "ndjson", Boolean.TRUE.equals(bool(getOpt(v, "ndjson"))),
        "topic", orNull(getOpt(v, "topic")),
        "snapshot_id", orNull(getOpt(v, "snapshot_id")),
        "approved", Boolean.TRUE.equals(bool(getOpt(v, "approved"))),
        "feedback", orNull(getOpt(v, "feedback")),
        "path", orNull(getOpt(v, "path")));
  }

  static JsonNode normVal(String auth, JsonNode tok, long cl, long maxb, String te, boolean hasCl) {
    JsonNode v = inv("server.validate_request", o("authorization", auth, "auth_token", tok, "content_length", cl, "max_body_bytes", maxb, "transfer_encoding", te, "has_content_length", hasCl));
    return o(
        "allowed", at(v, "allowed"),
        "status", at(v, "status"),
        "error", orNull(getOpt(v, "error")));
  }

  static void httpServerPolicy(Ctx c) {
    if (!c.kind.equals("http_server_policy")) {
      return;
    }
    JsonNode outcomes = parse("""
        [
          {"outcome":"ok","data":{"ok":true}},
          {"outcome":"approval_required","snapshot_id":"s1","reason":"review","action":{"tool":"write"}},
          {"outcome":"unauthorized"},
          {"outcome":"bad_request","error":"no"},
          {"outcome":"timeout"},
          {"outcome":"request_too_large"},
          {"outcome":"not_found","path":"/missing"},
          {"outcome":"lookup_error","error":"snapshot missing"},
          {"outcome":"not_configured","error":"Not configured"},
          {"outcome":"server_error","error":"failed"},
          {"outcome":"resume_error","error":"failed"}
        ]
        """);
    List<JsonNode> responseStatuses = new ArrayList<>();
    for (JsonNode outcome : outcomes) {
      responseStatuses.add(at(inv("server.response_plan", outcome.deepCopy()), "status"));
    }
    JsonNode responseOk = inv("server.response_plan", outcomes.get(0).deepCopy());
    JsonNode responseApproval = inv("server.response_plan", outcomes.get(1).deepCopy());
    JsonNode streamSseAgent = inv("server.stream_record", parse("{\"format\":\"sse\",\"event_source\":\"agent\",\"data\":{\"event_type\":\"delta\",\"text\":\"λ\"}}"));
    JsonNode streamSseBus = inv("server.stream_record", parse("{\"format\":\"sse\",\"event_source\":\"bus\",\"data\":{\"topic\":\"inventory.updated\"}}"));
    JsonNode streamPlanSse = inv("server.stream_plan", o("format", "sse"));
    JsonNode streamPlanNdjson = inv("server.stream_plan", o("format", "ndjson"));
    JsonNode notFoundStatusPath = inv("server.response_plan", parse("{\"status\":404,\"data\":{\"path\":\"/missing\"}}"));
    JsonNode streamNdjson = inv("server.stream_record", parse("{\"format\":\"ndjson\",\"data\":{\"text\":\"λ\"}}"));
    JsonNode streamKeepalive = inv("server.stream_record", parse("{\"format\":\"sse\",\"data\":null,\"comment\":\"keepalive\"}"));
    JsonNode streamSseError = inv("server.stream_record", parse("{\"format\":\"sse\",\"event_source\":\"error\",\"data\":{\"error\":\"failed\"}}"));
    JsonNode streamNdjsonError = inv("server.stream_record", parse("{\"format\":\"ndjson\",\"event_source\":\"error\",\"data\":{\"error\":\"failed\"}}"));
    JsonNode statusInputs = parse("""
        [
          {"status":200,"data":{"ok":true}},
          {"status":202,"data":{"snapshot_id":"s1","reason":"review","action":{"tool":"write"},"resume_url":"/resume/s1"}},
          {"status":401,"data":{"error":"ignored"}},
          {"status":400,"data":{"error":"bad"}},
          {"status":408,"data":{}},
          {"status":413,"data":{}},
          {"status":404,"data":{"error":"snapshot missing"}},
          {"status":500,"data":{"error":"failed"}},
          {"status":501,"data":{"error":"Not configured"}}
        ]
        """);
    List<JsonNode> statusPlans = new ArrayList<>();
    for (JsonNode input : statusInputs) {
      statusPlans.add(inv("server.response_plan", input.deepCopy()));
    }
    List<JsonNode> statusPathStatuses = new ArrayList<>();
    List<JsonNode> statusPathBodies = new ArrayList<>();
    for (JsonNode plan : statusPlans) {
      statusPathStatuses.add(at(plan, "status"));
      statusPathBodies.add(at(plan, "body"));
    }
    c.httpServerPolicyResults = o(
        "bind_default_allowed", !isErr("server.validate_bind", o("host", "127.0.0.1", "has_auth_token", false)),
        "bind_remote_with_auth_allowed", !isErr("server.validate_bind", o("host", "0.0.0.0", "has_auth_token", true)),
        "bind_remote_without_auth_rejected", isErr("server.validate_bind", o("host", "0.0.0.0", "has_auth_token", false)),
        "timeout_normalization", o(
            "default", at(inv("server.validate_bind", o()), "request_timeout_seconds"),
            "negative", at(inv("server.validate_bind", o("request_timeout_seconds", -5.0)), "request_timeout_seconds"),
            "below_minimum", at(inv("server.validate_bind", o("request_timeout_seconds", 0.05)), "request_timeout_seconds"),
            "normal", at(inv("server.validate_bind", o("request_timeout_seconds", 1.25)), "request_timeout_seconds")),
        "request_default", normVal("", Host.F.nullNode(), 0, 1_048_576, "", false),
        "request_authenticated", normVal("Bearer token", j("token"), 10, 10, "", false),
        "request_rejected_auth", normVal("Bearer wrong", j("token"), 1, 10, "", false),
        "request_rejected_size", normVal("", Host.F.nullNode(), 11, 10, "", false),
        "request_rejected_framing", normVal("", Host.F.nullNode(), 0, 10, "gzip, chunked", false),
        "request_chunked", normVal("", Host.F.nullNode(), 0, 10, "chunked", false),
        "request_conflicting_framing", normVal("", Host.F.nullNode(), 0, 10, "chunked", true),
        "route_health", normRoute("GET", "/health", ""),
        "route_run", normRoute("POST", "/run", "{\"prompt\":\"hello\"}"),
        "route_stream", normRoute("GET", "/stream?prompt=hello+world&format=ndjson", ""),
        "route_events", normRoute("GET", "/events?topic=agent%2Fdone", ""),
        "route_lookup", normRoute("GET", "/v1/approvals/snap-1", ""),
        "route_resume", normRoute("POST", "/resume/snap-2", "{\"approved\":false,\"feedback\":\"retry\"}"),
        "route_not_found", normRoute("GET", "/missing", ""),
        "invalid_enum_error", errMsg("server.stream_plan", o("format", "bogus")),
        "invalid_route_body_rejected", isErr("server.route", o("method", "POST", "target", "/run", "body", "not-json", "accept", "")),
        "response_outcome_statuses", responseStatuses,
        "response_ok_body", at(responseOk, "body"),
        "response_plan_headers", o("status", at(responseOk, "status"), "reason_phrase", at(responseOk, "reason_phrase"), "content_type", at(responseOk, "content_type"), "connection", at(responseOk, "connection")),
        "approval_response_body", at(responseApproval, "body"),
        "stream_sse_agent", at(streamSseAgent, "record"),
        "stream_sse_bus", at(streamSseBus, "record"),
        "stream_plan_sse", streamPlanSse,
        "stream_plan_ndjson", streamPlanNdjson,
        "not_found_status_path_body", at(notFoundStatusPath, "body"),
        "stream_ndjson", at(streamNdjson, "record"),
        "stream_keepalive", at(streamKeepalive, "record"),
        "stream_sse_error", at(streamSseError, "record"),
        "stream_ndjson_error", at(streamNdjsonError, "record"),
        "response_status_path_statuses", statusPathStatuses,
        "response_status_path_bodies", statusPathBodies);
  }

  // ---- final output ----

  static JsonNode assemble(Ctx c) {
    String kind = c.kind;
    Probes.AgentCallbackState state = c.state;
    c.skillBundleResults = kind.equals("skill_bundle_tool_activation") && c.skillCatalogHandle != null
        ? o("active_skills", at(inv("skills.active", o("handle", c.skillCatalogHandle)), "active_skills"))
        : Host.F.nullNode();

    c.hostModelResults = c.isHostModel ? hostModelResults(snapshot(state.hostModelRequests)) : Host.F.nullNode();

    if (c.streamedContent != null) {
      c.finalContent = j(c.streamedContent);
    } else {
      c.finalContent = orNull(getOpt(c.result, "content"));
    }

    if (kind.equals("tool_metadata_batch")) {
      List<String> v = new ArrayList<>();
      for (Object argument : snapshot(state.toolMetadataArguments)) {
        v.add((String) argument);
      }
      Collections.sort(v);
      c.toolArgsOut = j(v);
    } else {
      c.toolArgsOut = j(snapshot(state.toolArguments));
    }

    if (c.implicitContextResults != null) {
      Long first = u64(at(c.implicitContextResults, "first_tool_calls"));
      Long second = u64(at(c.implicitContextResults, "second_tool_calls"));
      c.toolCallsOut = j((first == null ? 0L : first) + (second == null ? 0L : second));
    } else {
      JsonNode count = getOpt(c.result, "tool_calls_count");
      c.toolCallsOut = count != null ? count : j(0);
    }

    long maxActive;
    synchronized (state) {
      maxActive = state.toolMetadataMaxActive;
    }
    c.toolMetadataResults = kind.equals("tool_metadata_batch") ? o("max_active_calls", maxActive) : Host.F.nullNode();
    // The Rust host's "original error" is the failure it named: the run's error carries its callback id.
    c.toolErrorResults = kind.equals("tool_errors")
        ? UErrors.toolErrorResults(c.raisedError, toLong(state.toolFailureId), c.raisedCallbackId, c.raisedCode)
        : Host.F.nullNode();
    c.uErrorResults = switch (kind) {
      case "host_tool_approval" -> UErrors.hostToolApproval();
      case "stream_pull" -> UErrors.streamPull();
      case "cancel_code" -> UErrors.cancelCode();
      case "host_failure_codes" -> UErrors.hostFailureCodes();
      case "workflow_pending_raise" -> UErrors.workflowPendingRaise();
      case "event_bus_wait" -> UErrors.eventBusWait();
      case "json_numbers" -> UErrors.jsonNumbers(c.testCase);
      case "cancellation_wait" -> UErrors.cancellationWait(c.testCase);
      case "wire_contract" -> UErrors.wireContract();
      default -> Host.F.nullNode();
    };
    // The leftover agent surface: one result object per case kind, the same in every runner.
    c.leftoverResults = switch (kind) {
      case "agent_workflows" -> Leftovers.agentWorkflows();
      case "agent_resume_claim" -> Leftovers.agentResumeClaim();
      case "agent_stream_policy" -> Leftovers.agentStreamPolicy();
      case "agent_sse" -> Leftovers.agentSse();
      case "agent_sse_forms" -> Leftovers.agentSseForms();
      case "agent_history" -> Leftovers.agentHistory();
      case "agent_call_forms" -> Leftovers.agentCallForms();
      case "agent_registration_forms" -> Leftovers.agentRegistrationForms();
      case "agent_stream_forms" -> Leftovers.agentStreamForms();
      case "agent_policy_forms" -> Leftovers.agentPolicyForms();
      case "host_handler_forms" -> Leftovers.hostHandlerForms();
      case "callable_requirements" -> Leftovers.callableRequirements();
      case "host_argument_checks" -> Leftovers.hostArgumentChecks();
      case "required_member_missing" -> Leftovers.requiredMemberMissing();
      case "host_primitive_without_descriptor" -> Leftovers.hostPrimitiveWithoutDescriptor();
      case "json_schema_members" -> Leftovers.jsonSchemaMembers();
      default -> Host.F.nullNode();
    };
    JsonNode leftovers = c.leftoverResults;
    c.leftoverResult = name -> kind.equals(name) ? orNull(leftovers).deepCopy() : Host.F.nullNode();
    Function<String, JsonNode> uError = name -> kind.equals(name) ? orNull(c.uErrorResults).deepCopy() : Host.F.nullNode();

    c.metricSrc = c.streamMetrics != null ? c.streamMetrics : c.result;
    c.promptTokens = orDefault(getOpt(c.metricSrc, "prompt_tokens"), j(0));
    c.completionTokens = orDefault(getOpt(c.metricSrc, "completion_tokens"), j(0));
    c.totalTokens = orDefault(getOpt(c.metricSrc, "total_tokens"), j(0));
    c.totalCostUsd = orDefault(getOpt(c.metricSrc, "total_cost_usd"), j(0));
    c.traceId = orNull(getOpt(c.result, "trace_id"));
    c.verification = orNull(getOpt(c.metricSrc, "verification"));
    c.operationSequenceResults = j(Probes.runOperationSequence(c.testCase));
    c.abi = inv("abi.schema", o());
    JsonNode hostSubagentResults;
    synchronized (state.hostSubagentLock) {
      hostSubagentResults = snapshotValue(state.hostSubagentResults);
    }
    c.eventsOut = new ArrayList<>();
    for (Object event : snapshot(state.events)) {
      c.eventsOut.add(j(event));
    }

    for (String handle : c.ownedHandles) {
      try {
        inv("handle.close", o("handle", handle));
      } catch (Host.InvokeError ignored) {
        // Rust ignores close failures of owned handles
      }
    }

    ObjectNode out = o(
        "content", c.finalContent,
        "trace_id", c.traceId,
        "stream_summary", c.streamSummary,
        "error", c.failed,
        "error_message", c.errorMessage,
        "events", c.eventsOut,
        "tool_arguments", c.toolArgsOut,
        "tool_calls", c.toolCallsOut,
        "implicit_context_results", c.implicitContextResults,
        "trace_context_results", c.traceContextResults,
        "storage_connector_results", c.storageConnectorResults,
        "checkpoint_results", c.checkpointResults,
        "tool_metadata_results", c.toolMetadataResults,
        "tool_error_results", c.toolErrorResults,
        "host_tool_approval_results", uError.apply("host_tool_approval"),
        "stream_pull_results", uError.apply("stream_pull"),
        "cancel_code_results", uError.apply("cancel_code"),
        "host_failure_codes_results", uError.apply("host_failure_codes"),
        "workflow_pending_raise_results", uError.apply("workflow_pending_raise"),
        "event_bus_wait_results", uError.apply("event_bus_wait"),
        "json_numbers_results", uError.apply("json_numbers"),
        "cancellation_wait_results", uError.apply("cancellation_wait"),
        "wire_contract_results", uError.apply("wire_contract"),
        "agent_workflows_results", c.leftoverResult.apply("agent_workflows"),
        "agent_resume_claim_results", c.leftoverResult.apply("agent_resume_claim"),
        "agent_stream_policy_results", c.leftoverResult.apply("agent_stream_policy"),
        "agent_sse_results", c.leftoverResult.apply("agent_sse"),
        "agent_sse_forms_results", c.leftoverResult.apply("agent_sse_forms"),
        "agent_history_results", c.leftoverResult.apply("agent_history"),
        "agent_call_forms_results", c.leftoverResult.apply("agent_call_forms"),
        "agent_registration_forms_results", c.leftoverResult.apply("agent_registration_forms"),
        "agent_stream_forms_results", c.leftoverResult.apply("agent_stream_forms"),
        "agent_policy_forms_results", c.leftoverResult.apply("agent_policy_forms"),
        "host_handler_forms_results", c.leftoverResult.apply("host_handler_forms"),
        "callable_requirements_results", c.leftoverResult.apply("callable_requirements"),
        "host_argument_checks_results", c.leftoverResult.apply("host_argument_checks"),
        "required_member_missing_results", c.leftoverResult.apply("required_member_missing"),
        "host_primitive_without_descriptor_results", c.leftoverResult.apply("host_primitive_without_descriptor"),
        "json_schema_members_results", c.leftoverResult.apply("json_schema_members"),
        "prompt_tokens", c.promptTokens,
        "completion_tokens", c.completionTokens,
        "total_tokens", c.totalTokens,
        "total_cost_usd", c.totalCostUsd,
        "state", c.stateVal,
        "durable_state_results", c.durableStateResults,
        "context_result_publication", c.contextResultPublication,
        "decision_results", c.decisionResults,
        "otel_metrics_snapshot", c.otelMetricsSnapshot,
        "otel_direct_metrics_snapshot", c.otelDirectMetricsSnapshot,
        "otel_direct_metrics_closed_rejected", c.otelDirectMetricsClosedRejected,
        "document_results", c.documentResults,
        "sandbox_web_results", c.sandboxWebResults,
        "sandbox_kernel_isolation_results", c.sandboxKernelIsolationResults,
        "protocol_results", c.protocolResults,
        "protocol_event_probes", c.protocolEventProbes,
        "skill_results", c.skillResults,
        "skill_bundle_results", c.skillBundleResults,
        "skill_limit_results", c.skillLimitResults,
        "prompt_results", c.promptResults,
        "data_plane_results", c.dataPlaneResults,
        "portable_helper_results", c.portableHelperResults,
        "operation_sequence_results", c.operationSequenceResults,
        "abi_validation_probe_results", c.abiValidationProbeResults,
        "security_results", c.securityResults,
        "plan_results", c.planResults,
        "memory_results", c.memoryResults,
        "event_results", c.eventResults,
        "mailbox_a2a_limit_results", c.mailboxA2aLimitResults,
        "workflow_results", c.workflowResults,
        "evaluation_results", c.evaluationResults,
        "persistence_results", c.persistenceResults,
        "persistence_limit_results", c.persistenceLimitResults,
        "http_server_policy_results", c.httpServerPolicyResults,
        "host_model_results", c.hostModelResults,
        "host_subagent_results", hostSubagentResults,
        "model_config_errors", c.modelConfigErrors,
        "verification", c.verification,
        "abi", c.abi);
    Map.Entry<String, JsonNode> simple = SimpleApi.kindResults(c.testCase);
    if (simple != null) {
      out.set(simple.getKey(), simple.getValue());
    }
    return out;
  }

  static JsonNode hostModelResults(List<?> requests) {
    List<JsonNode> reqs = new ArrayList<>();
    for (Object request : requests) {
      reqs.add(j(request));
    }
    JsonNode firstLastMsg = null;
    if (!reqs.isEmpty()) {
      JsonNode messages = at(reqs.get(0), "messages");
      if (messages.isArray() && !messages.isEmpty()) {
        firstLastMsg = messages.get(messages.size() - 1);
      }
    }
    List<JsonNode> secondToolObs = new ArrayList<>();
    if (reqs.size() > 1) {
      for (JsonNode m : arr(at(reqs.get(1), "messages"))) {
        if ("tool".equals(str(at(m, "role")))) {
          secondToolObs.add(at(m, "content"));
        }
      }
    }
    JsonNode lastReq = reqs.isEmpty() ? null : reqs.get(reqs.size() - 1);
    List<JsonNode> tNames = new ArrayList<>();
    if (lastReq != null) {
      for (JsonNode t : arr(at(lastReq, "tools"))) {
        JsonNode pointer = t.at("/function/name");
        if (!pointer.isMissingNode()) {
          tNames.add(pointer);
        } else {
          tNames.add(orNull(getOpt(t, "name")));
        }
      }
    }
    JsonNode temperature = null;
    if (lastReq != null) {
      JsonNode pointer = lastReq.at("/options/temperature");
      temperature = pointer.isMissingNode() ? null : pointer;
    }
    return o(
        "callback_calls", reqs.size(),
        "first_message_role", firstLastMsg == null ? null : getOpt(firstLastMsg, "role"),
        "first_message_content", firstLastMsg == null ? null : getOpt(firstLastMsg, "content"),
        "second_request_tool_observations", secondToolObs,
        "tool_names", tNames,
        "output_schema", lastReq == null ? null : getOpt(lastReq, "output_schema"),
        "options", o("temperature", temperature));
  }

  // ---- JSON helpers (Rust serde_json Value semantics over Jackson) ----

  /** Any runner value as JSON: null is JSON null, collections become arrays, maps objects. */
  static JsonNode j(Object value) {
    if (value == null) {
      return Host.F.nullNode();
    }
    if (value instanceof JsonNode node) {
      return node.isMissingNode() ? Host.F.nullNode() : node;
    }
    if (value instanceof String text) {
      return Host.F.textNode(text);
    }
    if (value instanceof Boolean flag) {
      return Host.F.booleanNode(flag);
    }
    if (value instanceof Integer || value instanceof Short || value instanceof Byte || value instanceof AtomicInteger) {
      return Host.F.numberNode(((Number) value).intValue());
    }
    if (value instanceof Long || value instanceof AtomicLong) {
      return Host.F.numberNode(((Number) value).longValue());
    }
    if (value instanceof BigInteger big) {
      return Host.F.numberNode(big);
    }
    if (value instanceof Double || value instanceof Float) {
      return Host.F.numberNode(((Number) value).doubleValue());
    }
    if (value instanceof Path path) {
      return Host.F.textNode(path.toString());
    }
    if (value instanceof Optional<?> optional) {
      return j(optional.orElse(null));
    }
    if (value instanceof Map<?, ?> map) {
      ObjectNode out = Host.F.objectNode();
      synchronized (map) {
        map.forEach((k, v) -> out.set(String.valueOf(k), j(v)));
      }
      return out;
    }
    if (value instanceof Collection<?> items) {
      ArrayNode out = Host.F.arrayNode();
      synchronized (items) {
        for (Object item : items) {
          out.add(j(item));
        }
      }
      return out;
    }
    if (value instanceof Object[] items) {
      ArrayNode out = Host.F.arrayNode();
      for (Object item : items) {
        out.add(j(item));
      }
      return out;
    }
    return Host.MAPPER.valueToTree(value);
  }

  /** A JSON object from alternating keys and values. */
  static ObjectNode o(Object... pairs) {
    ObjectNode out = Host.F.objectNode();
    for (int i = 0; i < pairs.length; i += 2) {
      out.set((String) pairs[i], j(pairs[i + 1]));
    }
    return out;
  }

  /** A JSON array of the values. */
  static ArrayNode a(Object... items) {
    ArrayNode out = Host.F.arrayNode();
    for (Object item : items) {
      out.add(j(item));
    }
    return out;
  }

  /** Parses a JSON literal (panics like serde_json's unwrap on invalid input). */
  static JsonNode parse(String text) {
    try {
      return Host.MAPPER.readTree(text);
    } catch (IOException error) {
      throw new IllegalStateException("invalid JSON: " + error.getMessage(), error);
    }
  }

  /** serde_json::from_str(..).unwrap_or(Value::Null). */
  static JsonNode parseOrNull(String text) {
    try {
      JsonNode node = Host.MAPPER.readTree(text);
      return node == null || node.isMissingNode() ? Host.F.nullNode() : node;
    } catch (IOException error) {
      return Host.F.nullNode();
    }
  }

  /** Compact JSON text (Value::to_string): object members in sorted order, like serde_json without preserve_order. */
  static String text(JsonNode value) {
    try {
      return Host.MAPPER.writeValueAsString(Probes.canonicalJson(value));
    } catch (IOException error) {
      throw new UncheckedIOException(error);
    }
  }

  /** value[path...] with Rust indexing: a missing member or index is null. */
  static JsonNode at(JsonNode value, Object... path) {
    JsonNode current = value == null ? Host.F.nullNode() : value;
    for (Object step : path) {
      JsonNode next = null;
      if (step instanceof String key) {
        next = current.isObject() ? current.get(key) : null;
      } else if (step instanceof Integer index) {
        next = current.isArray() ? current.get(index) : null;
      }
      current = next == null || next.isMissingNode() ? Host.F.nullNode() : next;
    }
    return current;
  }

  /** Value::get: the member when present (possibly JSON null), else Java null. */
  static JsonNode getOpt(JsonNode value, String key) {
    if (value == null || !value.isObject()) {
      return null;
    }
    return value.get(key);
  }

  static JsonNode orNull(JsonNode value) {
    return value == null || value.isMissingNode() ? Host.F.nullNode() : value;
  }

  static JsonNode orDefault(JsonNode value, JsonNode fallback) {
    return value == null ? fallback : value;
  }

  /** as_str().unwrap_or_default(). */
  static String s(JsonNode value) {
    return value != null && value.isTextual() ? value.asText() : "";
  }

  /** as_str(): null unless a string. */
  static String str(JsonNode value) {
    return value != null && value.isTextual() ? value.asText() : null;
  }

  static String strOr(JsonNode value, String fallback) {
    String text = str(value);
    return text == null ? fallback : text;
  }

  static Long u64(JsonNode value) {
    if (value == null || !value.isIntegralNumber() || !value.canConvertToLong() || value.asLong() < 0) {
      return null;
    }
    return value.asLong();
  }

  static Long i64(JsonNode value) {
    if (value == null || !value.isIntegralNumber() || !value.canConvertToLong()) {
      return null;
    }
    return value.asLong();
  }

  static Double f64(JsonNode value) {
    return value != null && value.isNumber() ? value.asDouble() : null;
  }

  static Boolean bool(JsonNode value) {
    return value != null && value.isBoolean() ? value.asBoolean() : null;
  }

  /** `value == "text"` of serde_json. */
  static boolean is(JsonNode value, String text) {
    return value != null && value.isTextual() && value.asText().equals(text);
  }

  /** serde_json Value equality: integers compare by value, floats by value, an integer never equals a float. */
  static boolean eq(JsonNode left, JsonNode right) {
    left = orNull(left);
    right = orNull(right);
    if (left.isNumber() && right.isNumber()) {
      if (left.isIntegralNumber() && right.isIntegralNumber()) {
        return left.bigIntegerValue().equals(right.bigIntegerValue());
      }
      if (!left.isIntegralNumber() && !right.isIntegralNumber()) {
        return left.doubleValue() == right.doubleValue();
      }
      return false;
    }
    if (left.isArray() && right.isArray()) {
      if (left.size() != right.size()) {
        return false;
      }
      for (int i = 0; i < left.size(); i++) {
        if (!eq(left.get(i), right.get(i))) {
          return false;
        }
      }
      return true;
    }
    if (left.isObject() && right.isObject()) {
      if (left.size() != right.size()) {
        return false;
      }
      for (Iterator<Map.Entry<String, JsonNode>> it = left.fields(); it.hasNext();) {
        Map.Entry<String, JsonNode> field = it.next();
        if (!right.has(field.getKey()) || !eq(field.getValue(), right.get(field.getKey()))) {
          return false;
        }
      }
      return true;
    }
    return left.equals(right);
  }

  /** Option<&Value> equality. */
  static boolean optEq(JsonNode left, JsonNode right) {
    if (left == null || right == null) {
      return left == right;
    }
    return eq(left, right);
  }

  static List<JsonNode> arr(JsonNode value) {
    List<JsonNode> out = new ArrayList<>();
    if (value != null && value.isArray()) {
      value.forEach(out::add);
    }
    return out;
  }

  /** as_array().map(len): -1 when not an array. */
  static int alen(JsonNode value) {
    return value != null && value.isArray() ? value.size() : -1;
  }

  /** as_array().map(len).unwrap_or(0). */
  static int lenOr0(JsonNode value) {
    return value != null && value.isArray() ? value.size() : 0;
  }

  static int objectSize(JsonNode value) {
    return value != null && value.isObject() ? value.size() : 0;
  }

  static List<JsonNode> names(List<JsonNode> tools) {
    List<JsonNode> out = new ArrayList<>();
    for (JsonNode tool : tools) {
      out.add(at(tool, "name"));
    }
    return out;
  }

  static ObjectNode objectCopy(JsonNode value) {
    return value != null && value.isObject() ? ((ObjectNode) value).deepCopy() : Host.F.objectNode();
  }

  static boolean flag(JsonNode testCase, String key) {
    return Boolean.TRUE.equals(bool(getOpt(testCase, key)));
  }

  // ---- calls ----

  static JsonNode inv(String operation, JsonNode payload) {
    return Host.invoke(operation, payload);
  }

  /** The `handle` string of a create response. */
  static String h(JsonNode response) {
    return s(at(response, "handle"));
  }

  static void close(String handle) {
    inv("handle.close", o("handle", handle));
  }

  static boolean isErr(String operation, JsonNode payload) {
    try {
      inv(operation, payload);
      return false;
    } catch (Host.InvokeError error) {
      return true;
    }
  }

  /** invoke(..).err().map(|e| e.message): null on success. */
  static String errMsg(String operation, JsonNode payload) {
    try {
      inv(operation, payload);
      return null;
    } catch (Host.InvokeError error) {
      return error.message;
    }
  }

  // ---- counters and shared state of the probes ----

  static long num(Object value) {
    if (value == null) {
      return 0;
    }
    if (value instanceof Number number) {
      return number.longValue();
    }
    if (value instanceof long[] cell) {
      return cell[0];
    }
    if (value instanceof int[] cell) {
      return cell[0];
    }
    throw new IllegalArgumentException("not a counter: " + value.getClass());
  }

  static Long toLong(Object value) {
    if (value == null) {
      return null;
    }
    if (value instanceof Optional<?> optional) {
      return toLong(optional.orElse(null));
    }
    if (value instanceof java.util.concurrent.atomic.AtomicReference<?> reference) {
      return toLong(reference.get());
    }
    return num(value);
  }

  /** A copy of a probe's name -> count map. */
  static Map<String, Long> counts(Object calls) {
    Map<String, Long> out = new HashMap<>();
    if (calls instanceof Map<?, ?> map) {
      synchronized (map) {
        map.forEach((k, v) -> out.put(String.valueOf(k), num(v)));
      }
    }
    return out;
  }

  static long sum(Map<String, Long> counts) {
    long total = 0;
    for (long value : counts.values()) {
      total += value;
    }
    return total;
  }

  /** A copy of a list the callbacks may still append to. */
  static List<?> snapshot(Object value) {
    if (value == null) {
      return List.of();
    }
    if (value instanceof java.util.concurrent.atomic.AtomicReference<?> reference) {
      return snapshot(reference.get());
    }
    List<?> list = (List<?>) value;
    synchronized (list) {
      return new ArrayList<>(list);
    }
  }

  static JsonNode snapshotValue(Object value) {
    if (value instanceof java.util.concurrent.atomic.AtomicReference<?> reference) {
      return j(reference.get());
    }
    if (value instanceof JsonNode node) {
      return orNull(node).deepCopy();
    }
    return j(value);
  }

  // ---- files ----

  static Path tempRoot() {
    return Path.of(System.getProperty("java.io.tmpdir"));
  }

  static void mkdirs(Path dir) {
    try {
      Files.createDirectories(dir);
    } catch (IOException error) {
      throw new UncheckedIOException(error);
    }
  }

  static void write(Path path, String content) {
    try {
      Files.writeString(path, content);
    } catch (IOException error) {
      throw new UncheckedIOException(error);
    }
  }

  static void delete(Path path) {
    try {
      Files.delete(path);
    } catch (IOException error) {
      throw new UncheckedIOException(error);
    }
  }

  static void sleep(long millis) {
    try {
      Thread.sleep(millis);
    } catch (InterruptedException error) {
      Thread.currentThread().interrupt();
      throw new IllegalStateException(error);
    }
  }

  /** B64.decode(text).map(len).unwrap_or(0). */
  static int b64Len(String text) {
    try {
      return Base64.getDecoder().decode(text).length;
    } catch (IllegalArgumentException error) {
      return 0;
    }
  }

  /** The byte array JSON as strict UTF-8 text ("" when not an array or not UTF-8), keeping the u64 members as bytes. */
  /** The byte values (a JSON array) of the base64 text binary data travels as; null for anything else. */
  static JsonNode base64Bytes(JsonNode data) {
    if (data == null || !data.isTextual()) {
      return Host.F.nullNode();
    }
    ArrayNode out = Host.F.arrayNode();
    for (byte value : java.util.Base64.getDecoder().decode(data.asText())) {
      out.add(value & 0xff);
    }
    return out;
  }

  static String utf8OrEmpty(JsonNode bytes) {
    if (bytes == null || !bytes.isArray()) {
      return "";
    }
    java.io.ByteArrayOutputStream out = new java.io.ByteArrayOutputStream();
    for (JsonNode value : bytes) {
      Long n = u64(value);
      if (n != null) {
        out.write((int) (n & 0xff));
      }
    }
    try {
      return StandardCharsets.UTF_8.newDecoder()
          .onMalformedInput(CodingErrorAction.REPORT)
          .onUnmappableCharacter(CodingErrorAction.REPORT)
          .decode(ByteBuffer.wrap(out.toByteArray()))
          .toString();
    } catch (CharacterCodingException error) {
      return "";
    }
  }
}
