"""Module-level items of every SDK that are not one Rust operation each (surface/functions.json lists those):

  * the primitive factories `tool`, `workflow` and `subagent`: the module form of the Tool, Workflow and Subagent
    constructors (Python's decorators), taking the host function and the constructor's options. Python has them in its
    spec (ish.primitives.base); Go spells them New<Type> by the collision rule of surface_spec.go_constructor_function,
    which are its constructors; C#, Java and TypeScript get them here;
  * `filesystem_tools`: Rust's filesystem tool set (operation `sandbox.tools`) bound to a LocalSandbox, ProcessSandbox or
    KernelSandbox (targets/sandboxes.py), or to a new LocalSandbox at a root directory, as a SandboxToolSet: its `tools`
    and `close`. The tool set owns a sandbox it opened (closing it closes the sandbox), never one the caller passed;
    when Rust refuses the tool set (`sandbox.tools` fails), a sandbox opened for it is closed before the error is raised;
  * `resolve_persistence`: Rust's `persistence.resolve`: nothing or a SQLite path / DSN opens a store (a PersistenceStore
    owning it), an open PersistenceStore is returned as it is; Rust refuses other backends.

Module functions take no client: they run on the process-wide native library. The options of resolve_persistence are
the persistence.resolve request fields (except the handle and path the persistence argument fills), from the schema.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

from spec import camel, pascal

# The primitive factories: (module name, type, takes a name argument, takes an agent option, the constructor options).
# The options are those of the Python decorators (checked against python_spec below).
FACTORIES = [
    ("tool", "Tool", True, False, ["name", "description", "requires_approval", "read_only", "return_direct", "raw_handles",
                                   "secret_inputs", "unfoldable", "unfold_strategy", "output_schema", "mutates",
                                   "parallel_safe", "parameters"]),
    ("workflow", "Workflow", False, False, ["name", "description", "requires_approval", "return_direct", "parameters"]),
    ("subagent", "Subagent", False, True, ["agent_instance", "name", "description", "requires_approval", "return_direct", "parameters"]),
]
SANDBOXES = ["LocalSandbox", "ProcessSandbox", "KernelSandbox"]
RESOLVE = "persistence.resolve"
TOOLSET_DOC = "Rust's filesystem tool set (operation sandbox.tools) bound to a sandbox's Rust handle. It owns the sandbox filesystem_tools opened for a path, which closing the tool set closes; a sandbox the caller passed stays open."
RESOLVE_FILLED = ("handle", "path")  # filled from the persistence argument


def _check_python_factories() -> None:
    """The factory options are the Python decorators' keyword options (one feature, one option set)."""
    doc = json.loads((Path(__file__).with_name("python_spec") / "api/ish.primitives.base.json").read_text(encoding="utf-8"))
    sigs = {it["def"]: it["sig"] for it in doc["items"] if "def" in it}
    for name, _, _, _, options in FACTORIES:
        kw = sigs[name].split("*,", 1)[1]
        while "[" in kw:
            kw = re.sub(r"\[[^\[\]]*\]", "", kw)
        got = [re.split(r"[:=]", part)[0].strip() for part in kw.rstrip(")").split(",")]
        assert got == options, (name, got, options)


def _resolve_options(spec) -> list[tuple[str, dict]]:
    props = spec.schemas[RESOLVE]["request_schema"]["properties"]
    assert all(f in props for f in RESOLVE_FILLED)
    assert spec.schemas[RESOLVE]["response_schema"]["properties"].keys() >= {"handle", "created"}
    return [(k, v) for k, v in props.items() if k not in RESOLVE_FILLED]


def _scalar(prop: dict) -> str:
    if "enum" in prop:
        return "enum"
    t = prop.get("type")
    t = next(x for x in t if x != "null") if isinstance(t, list) else t
    return {"string": "str", "integer": "int"}[t]


def _types(spec, table: dict, enum_type) -> list[tuple[str, str]]:
    return [(k, enum_type(pascal(RESOLVE) + "Request" + pascal(k)) if _scalar(v) == "enum" else table[_scalar(v)])
            for k, v in _resolve_options(spec)]


# ---------------------------------------------------------------------------------------------------------------------
# Python (ish.integrations.sandbox: the tool set and filesystem_tools; the factories are in the Python spec)
# ---------------------------------------------------------------------------------------------------------------------


def python_module_items(schemas) -> list[str]:
    return [
        "class SandboxToolSet:",
        f'    """{TOOLSET_DOC}"""', "",
        "    @property", "    def tools(self) -> list[Tool]:", '        """The tool set: Rust operation tools bound to the sandbox\'s handle."""',
        "        return self._tools", "",
        "    def close(self) -> None:", '        """Closes the sandbox the tool set owns, once; a sandbox the caller passed stays open."""',
        "        owned, self._owned = self._owned, None", "        if owned is not None:", "            owned.close()", "",
        "    @classmethod", "    def _bind(cls, tools: list[Tool], sandbox: LocalSandbox, owned: Optional[LocalSandbox]) -> 'SandboxToolSet':",
        '        """The tool set of Rust\'s tools bound to sandbox (owned: the sandbox filesystem_tools opened, closed with the set)."""',
        "        tool_set = cls.__new__(cls)", "        tool_set._tools, tool_set._owned = tools, owned",
        "        for item in tools:",
        "            item._sandbox = sandbox  # the tools keep the sandbox's handle reachable (a collected sandbox closes it)",
        "        return tool_set", "",
        "    def __enter__(self) -> 'SandboxToolSet':", "        return self", "",
        "    def __exit__(self, *exc) -> None:", "        self.close()", "", "",
        "def filesystem_tools(sandbox_or_path: Union[LocalSandbox, str, Path, None]=None, *, root_dir: Optional[Union[str, Path]]=None) -> SandboxToolSet:",
        '    """Calls Rust operation sandbox.tools and returns Rust\'s filesystem tool set bound to a sandbox: sandbox_or_path is a',
        "    LocalSandbox (ProcessSandbox, KernelSandbox), or the root directory of a new LocalSandbox (root_dir when None), which",
        '    the returned tool set owns."""',
        "    # The host fact (is it a sandbox or a path) goes to Rust, which refuses a value that is neither.",
        "    _ish_core._require_value('sandbox_or_path', sandbox_or_path, matches=isinstance(sandbox_or_path, (LocalSandbox, str, Path, type(None))))",
        "    owned = None if isinstance(sandbox_or_path, LocalSandbox) else LocalSandbox(sandbox_or_path if sandbox_or_path is not None else root_dir)",
        "    sandbox = sandbox_or_path if owned is None else owned",
        "    try:",
        "        return SandboxToolSet._bind(Tool.from_descriptors(_sandbox_operation(Op.SandboxTools, {'handle': sandbox._native._handle})['tools']), sandbox, owned)",
        "    except BaseException:",
        "        if owned is not None:",
        "            owned.close()  # the sandbox opened here has no owner when Rust refuses the tool set",
        "        raise"]


# ---------------------------------------------------------------------------------------------------------------------
# Go
# ---------------------------------------------------------------------------------------------------------------------


def go(spec, banner: str) -> str:
    _check_python_factories()
    opts = _types(spec, {"str": "*string", "int": "*int64"}, lambda t: "*" + t)
    sig = ", ".join(f"{camel(k)} {t}" for k, t in opts)
    fields = ", ".join(f"{pascal(k)}: {camel(k)}" for k, _ in opts)
    nils = ", ".join("nil" for _ in spec.schemas["sandbox.create"]["request_schema"]["properties"])
    return "\n".join([
        banner, "", "package ish", "", "import (", '\t"sync"', ")", "",
        "// sandboxHandle is a LocalSandbox, ProcessSandbox or KernelSandbox: the Rust sandbox handle it owns.",
        "type sandboxHandle interface {", "\tsandboxHandle() string", "}", "",
        "// FilesystemTools calls Rust operation 'sandbox.tools' and returns Rust's filesystem tool set bound to a sandbox:",
        "// sandboxOrPath is a *LocalSandbox, *ProcessSandbox or *KernelSandbox, or the root directory (a string) of a new",
        "// LocalSandbox (rootDir when sandboxOrPath is nil), which the returned tool set owns.",
        "func FilesystemTools(sandboxOrPath any, rootDir *string) (*SandboxToolSet, error) {",
        "\tvar sandbox sandboxHandle",
        "\tvar owned *LocalSandbox",
        "\tswitch v := sandboxOrPath.(type) {",
        "\tcase sandboxHandle:", "\t\tsandbox = v",
        "\tcase string, nil:",
        "\t\troot := rootDir", "\t\tif s, ok := v.(string); ok {", "\t\t\troot = &s", "\t\t}",
        f"\t\tlocal, err := NewLocalSandbox(root, {nils.split(', ', 1)[1]})", "\t\tif err != nil {", "\t\t\treturn nil, err", "\t\t}",
        "\t\tsandbox, owned = local, local",
        "\tdefault:",
        '\t\tc, err := processClient()', '\t\tif err != nil {', '\t\t\treturn nil, err', '\t\t}',
        '\t\tmatches := false\n\t\t_, err = c.HostValueRequire(HostValueRequireRequest{Rule: "sandbox_or_path", Kind: hostKind(sandboxOrPath), Matches: &matches}) // Rust refuses a value that is neither',
        '\t\treturn nil, err',
        "\t}",
        "\tc, err := processClient()", "\tif err != nil {", "\t\treturn nil, err", "\t}",
        "\thandle := sandbox.sandboxHandle()",
        "\tout, err := c.SandboxTools(SandboxToolsRequest{Handle: &handle})", "\tif err != nil {",
        "\t\tif owned != nil {", "\t\t\t_ = owned.Close() // the sandbox opened here has no owner when Rust refuses the tool set", "\t\t}",
        "\t\treturn nil, err", "\t}",
        "\treturn &SandboxToolSet{tools: out.Tools, owned: owned}, nil", "}", "",
        "// SandboxToolSet is " + TOOLSET_DOC.replace("filesystem_tools", "FilesystemTools"),
        "type SandboxToolSet struct {", "\ttools []map[string]any", "\towned *LocalSandbox", "\tonce  sync.Once", "}", "",
        "// Tools is the tool set: Rust operation tools bound to the sandbox's handle.",
        "func (s *SandboxToolSet) Tools() []map[string]any {", "\treturn s.tools", "}", "",
        "// Close closes the sandbox the tool set owns, once; a sandbox the caller passed stays open.",
        "func (s *SandboxToolSet) Close() error {", "\tvar err error", "\tif s.owned != nil {",
        "\t\ts.once.Do(func() { err = s.owned.Close() })", "\t}", "\treturn err", "}", "",
        "// ResolvePersistence calls Rust operation 'persistence.resolve' on the process-wide native library: persistence nil or",
        "// a SQLite path / sqlite: DSN (a string) opens a store, returned as a new *PersistenceStore owning it; an open",
        "// *PersistenceStore is returned as it is. Rust refuses other backends; an omitted option keeps Rust's default.",
        f"func ResolvePersistence(persistence any, {sig}) (*PersistenceStore, error) {{",
        f"\treq := PersistenceResolveRequest{{{fields}}}",
        "\tvar existing *PersistenceStore",
        "\tkind := PersistenceArgumentCheckRequestKindOther // the host fact Rust judges: what the argument is",
        "\tswitch v := persistence.(type) {",
        "\tcase nil:", "\t\tkind = PersistenceArgumentCheckRequestKindNone",
        "\tcase string:", "\t\tkind = PersistenceArgumentCheckRequestKindString", "\t\treq.Path = &v",
        "\tcase *PersistenceStore:", "\t\tkind = PersistenceArgumentCheckRequestKindRustStore", "\t\texisting = v", "\t\treq.Handle = &v.Handle",
        "\t}",
        "\tc, err := processClient()", "\tif err != nil {", "\t\treturn nil, err", "\t}",
        "\tif _, err := c.PersistenceArgumentCheck(PersistenceArgumentCheckRequest{Argument: PersistenceArgumentCheckRequestArgumentResolve, Kind: kind}); err != nil {",
        "\t\treturn nil, err", "\t}",
        "\tout, err := c.PersistenceResolve(req)", "\tif err != nil {", "\t\treturn nil, err", "\t}",
        "\tif !out.Created {", "\t\treturn existing, nil", "\t}",
        "\treturn PersistenceStoreFromHandle(c, out.Handle), nil", "}", ""])


# ---------------------------------------------------------------------------------------------------------------------
# C#
# ---------------------------------------------------------------------------------------------------------------------

CS_HANDLERS = {False: ("Func<JsonElement, CancellationToken, object?>", "Func<JsonElement, CancellationToken, ValueTask<object?>>"),
               True: ("Func<string, string?, CancellationToken, object?>", "Func<string, string?, CancellationToken, ValueTask<object?>>")}


def csharp(spec, banner: str, ns: str) -> str:
    _check_python_factories()
    opts = _types(spec, {"str": "string?", "int": "long?"}, lambda t: t + "?")
    sig = ", ".join(f"{t} {camel(k)} = null" for k, t in opts)
    init = ", ".join(f"{pascal(k)} = {camel(k)}" for k, _ in opts)
    L = [banner, "", "#nullable enable", "using System;", "using System.Collections.Generic;", "using System.Text.Json;",
         "using System.Threading;", "using System.Threading.Tasks;", "", f"namespace {ns};", "",
         "public static partial class Functions", "{"]
    dict_t = "IReadOnlyDictionary<string, object?>?"
    for name, typ, named, agent, _ in FACTORIES:
        full = f"global::{ns}.{typ}"
        sync_t, async_t = CS_HANDLERS[agent]
        doc = (f"    /// <summary>Builds a {typ} from a host function: the module form of its constructor (Python's {name} decorator);"
               f" options are the constructor's.</summary>")
        if agent:
            L += [doc, f"    public static {full} {pascal(name)}({sync_t}? execute = null, Agent? agentInstance = null, {dict_t} options = null) => new(execute, agentInstance, options);", "",
                  doc, f"    public static {full} {pascal(name)}({async_t} execute, Agent? agentInstance = null, {dict_t} options = null) => new(execute, agentInstance, options);", ""]
        elif named:
            L += [doc, f"    public static {full} {pascal(name)}(string name, {sync_t} execute, {dict_t} options = null) => new(name, execute: execute, options: options);", "",
                  doc, f"    public static {full} {pascal(name)}(string name, {async_t} execute, {dict_t} options = null) => new(name, executeAsync: execute, options: options);", ""]
        else:
            L += [doc, f"    public static {full} {pascal(name)}({sync_t} execute, {dict_t} options = null) => new(execute, options);", "",
                  doc, f"    public static {full} {pascal(name)}({async_t} execute, {dict_t} options = null) => new(execute, options);", ""]
    cases = "".join(f"            {s} s => s.SandboxHandle,\n" for s in SANDBOXES)
    L += ["    /// <summary>Calls Rust operation 'sandbox.tools' and returns Rust's filesystem tool set bound to a sandbox: sandboxOrPath is a",
          "    /// LocalSandbox, ProcessSandbox or KernelSandbox, or the root directory of a new LocalSandbox (rootDir when null). A sandbox",
          "    /// opened here is owned by the returned tool set.</summary>",
          "    public static SandboxToolSet FilesystemTools(object? sandboxOrPath = null, string? rootDir = null)",
          "    {", "        LocalSandbox? owned = null;", "        var handle = sandboxOrPath switch", "        {",
          cases + "            string path => (owned = new LocalSandbox(rootDir: path)).SandboxHandle,",
          "            null => (owned = new LocalSandbox(rootDir: rootDir)).SandboxHandle,",
          "            _ => ProcessClient.HostValueRequire(new HostValueRequireRequest { Rule = \"sandbox_or_path\", Kind = AgentRules.KindOf(sandboxOrPath), Matches = false }).Rule, // Rust refuses a value that is neither",
          "        };", "        try", "        {",
          "            return new SandboxToolSet(ProcessClient.SandboxTools(new SandboxToolsRequest { Handle = handle }).Tools, owned);", "        }",
          "        catch", "        {", "            owned?.Dispose(); // the sandbox opened here has no owner when Rust refuses the tool set", "            throw;", "        }",
          "    }", "",
          "    /// <summary>Calls Rust operation 'persistence.resolve' on the process-wide native library: persistence null or a SQLite path /",
          "    /// sqlite: DSN opens a store, returned as a new PersistenceStore owning it; an open PersistenceStore is returned as it is.",
          "    /// Rust refuses other backends; an omitted option keeps Rust's default.</summary>",
          f"    public static PersistenceStore? ResolvePersistence(object? persistence = null, {sig})", "    {",
          f"        var req = new PersistenceResolveRequest {{ {init} }};",
          "        var existing = persistence as PersistenceStore;",
          "        // The kind of the argument is the host fact; Rust refuses a kind persistence does not accept.",
          "        CheckPersistenceArgument(PersistenceArgumentCheckRequestArgument.Resolve, persistence switch",
          "        {", "            null => PersistenceArgumentCheckRequestKind.None,", "            string => PersistenceArgumentCheckRequestKind.String,",
          "            PersistenceStore => PersistenceArgumentCheckRequestKind.RustStore,", "            _ => PersistenceArgumentCheckRequestKind.Other,", "        });",
          "        req = persistence switch",
          "        {", "            string path => req with { Path = path },",
          "            PersistenceStore store => req with { Handle = store.Handle },", "            _ => req,",
          "        };", "        var resolved = ProcessClient.PersistenceResolve(req);",
          "        return resolved.Created ? PersistenceStore.FromHandle(ProcessClient, resolved.Handle) : existing;", "    }", "",
          "    /// <summary>Reports the kind of a persistence argument to Rust (persistence.argument.check), which refuses a kind the argument does not accept.</summary>",
          "    internal static void CheckPersistenceArgument(PersistenceArgumentCheckRequestArgument argument, PersistenceArgumentCheckRequestKind kind) =>",
          "        ProcessClient.PersistenceArgumentCheck(new PersistenceArgumentCheckRequest { Argument = argument, Kind = kind });", "",
          "    /// <summary>The persistence store, after Rust has checked that one was given.</summary>",
          "    internal static PersistenceStore RequirePersistence(PersistenceStore? persistence)", "    {",
          "        CheckPersistenceArgument(PersistenceArgumentCheckRequestArgument.Store, persistence is null ? PersistenceArgumentCheckRequestKind.None : PersistenceArgumentCheckRequestKind.RustStore);",
          "        return persistence!;", "    }", "}", "",
          f"/// <summary>{TOOLSET_DOC.replace('filesystem_tools', 'Functions.FilesystemTools').replace('closing the tool set', 'disposing the tool set')}</summary>",
          "public sealed class SandboxToolSet : IDisposable", "{", "    private readonly LocalSandbox? owned;", "    private int disposed;", "",
          "    internal SandboxToolSet(IReadOnlyList<IReadOnlyDictionary<string, object?>> tools, LocalSandbox? owned)", "    {",
          "        Tools = tools;", "        this.owned = owned;", "    }", "",
          "    /// <summary>The tool set: Rust operation tools bound to the sandbox's handle.</summary>",
          "    public IReadOnlyList<IReadOnlyDictionary<string, object?>> Tools { get; }", "",
          "    /// <summary>Disposes the sandbox the tool set owns, once; a sandbox the caller passed stays open.</summary>",
          "    public void Dispose()", "    {", "        if (Interlocked.Exchange(ref disposed, 1) == 0) owned?.Dispose();", "    }", "}", ""]
    return "\n".join(L)


# ---------------------------------------------------------------------------------------------------------------------
# Java
# ---------------------------------------------------------------------------------------------------------------------

JAVA_HANDLERS = {False: [("ToolHandler", "execute"), ("CancellableToolHandler", "execute"), ("AsyncToolHandler", "executeAsync"),
                         ("CancellableAsyncToolHandler", "executeAsync")],
                 True: [("HostSubagentHandler", "execute"), ("AsyncHostSubagentHandler", "executeAsync")]}


def java(spec) -> list[str]:
    """Members of the generated `Functions` class (targets/java.py gen_functions)."""
    _check_python_factories()
    opts = _types(spec, {"str": "String", "int": "Long"}, lambda t: t)
    sig = ", ".join(f"{t} {camel(k)}" for k, t in opts)
    build = "".join(f".{camel(k)}({camel(k)})" for k, _ in opts)
    rest = ", ".join("null" for _ in list(spec.schemas["sandbox.create"]["request_schema"]["properties"])[1:])
    L = []
    for name, typ, named, agent, _ in FACTORIES:
        for handler, _ in JAVA_HANDLERS[agent]:
            doc = f"  /** Builds a {typ} from a host function: the module form of its constructor (Python's {name} decorator); options are the constructor's. */"
            if agent:
                L += [doc, f"  public static IshClient.{typ} {name}(IshClient.{handler} execute, Agent agentInstance, java.util.Map<String, ?> options) {{",
                      f"    return new IshClient.{typ}(execute, agentInstance, options);", "  }", ""]
            elif named:
                L += [doc, f"  public static IshClient.{typ} {name}(String name, IshClient.{handler} execute, java.util.Map<String, ?> options) {{",
                      f"    return new IshClient.{typ}(name, execute, options);", "  }", ""]
            else:
                L += [doc, f"  public static IshClient.{typ} {name}(IshClient.{handler} execute, java.util.Map<String, ?> options) {{",
                      f"    return new IshClient.{typ}(execute, options);", "  }", ""]
    checks = "".join(f"    else if (sandboxOrPath instanceof {s} s) handle = s.sandboxHandle();\n" for s in SANDBOXES)
    L += ["  /**", "   * Calls Rust operation 'sandbox.tools' and returns Rust's filesystem tool set bound to a sandbox: sandboxOrPath is a",
          "   * LocalSandbox, ProcessSandbox or KernelSandbox, or the root directory of a new LocalSandbox (rootDir when null). A",
          "   * sandbox opened here is owned by the returned tool set.", "   */",
          "  public static SandboxToolSet filesystemTools(Object sandboxOrPath, String rootDir) {",
          "    String handle;", "    LocalSandbox owned = null;",
          "    if (sandboxOrPath == null) handle = (owned = new LocalSandbox(rootDir, " + rest + ")).sandboxHandle();",
          "    else if (sandboxOrPath instanceof String path) handle = (owned = new LocalSandbox(path, " + rest + ")).sandboxHandle();",
          checks.rstrip("\n"),
          '    else handle = Process.CLIENT.hostValueRequire(HostValueRequireRequest.builder().rule("sandbox_or_path").kind(IshClient.AgentRules.kindOf(sandboxOrPath)).matches(false).build()).rule(); // Rust refuses a value that is neither',
          "    try {", "      return new SandboxToolSet(Process.CLIENT.sandboxTools(SandboxToolsRequest.builder().handle(handle).build()).tools(), owned);",
          "    } catch (RuntimeException | Error e) {",
          "      if (owned != null) owned.close(); // the sandbox opened here has no owner when Rust refuses the tool set", "      throw e;", "    }", "  }", "",
          "  /** filesystemTools of a sandbox, or of a new LocalSandbox at a root directory. */",
          "  public static SandboxToolSet filesystemTools(Object sandboxOrPath) {",
          "    return filesystemTools(sandboxOrPath, null);", "  }", "",
          "  /**", "   * Calls Rust operation 'persistence.resolve' on the process-wide native library: persistence null or a SQLite path /",
          "   * sqlite: DSN opens a store, returned as a new PersistenceStore owning it; an open PersistenceStore is returned as it",
          "   * is. Rust refuses other backends; a null option keeps Rust's default.", "   */",
          f"  public static PersistenceStore resolvePersistence(Object persistence, {sig}) {{",
          f"    PersistenceResolveRequest.Builder req = PersistenceResolveRequest.builder(){build};",
          "    PersistenceStore existing = null;",
          "    PersistenceArgumentCheckRequestKind kind = PersistenceArgumentCheckRequestKind.OTHER; // the host fact Rust judges: what the argument is",
          "    if (persistence == null) kind = PersistenceArgumentCheckRequestKind.NONE;",
          "    else if (persistence instanceof String path) {", "      kind = PersistenceArgumentCheckRequestKind.STRING;", "      req.path(path);", "    } else if (persistence instanceof PersistenceStore store) {",
          "      kind = PersistenceArgumentCheckRequestKind.RUST_STORE;", "      req.handle((existing = store).handle());", "    }",
          "    Process.CLIENT.persistenceArgumentCheck(PersistenceArgumentCheckRequest.builder().argument(PersistenceArgumentCheckRequestArgument.RESOLVE).kind(kind).build());",
          "    PersistenceResolveResponse resolved = Process.CLIENT.persistenceResolve(req.build());",
          "    return resolved.created() ? PersistenceStore.fromHandle(Process.CLIENT, resolved.handle()) : existing;", "  }", "",
          "  /** resolvePersistence with every option left to Rust. */",
          "  public static PersistenceStore resolvePersistence(Object persistence) {",
          f"    return resolvePersistence(persistence, {', '.join('null' for _ in opts)});", "  }", ""]
    return L


def java_files(banner: str) -> dict[str, str]:
    """The SandboxToolSet class (its own file)."""
    return {"SandboxToolSet.java": "\n".join([
        banner, "package io.github.ishharness;", "", "import java.util.List;", "import java.util.Map;",
        "import java.util.concurrent.atomic.AtomicBoolean;", "",
        f"/** {TOOLSET_DOC.replace('filesystem_tools', 'Functions.filesystemTools')} */",
        "public final class SandboxToolSet implements AutoCloseable {", "  private final List<Map<String, Object>> tools;",
        "  private final LocalSandbox owned;", "  private final AtomicBoolean closed = new AtomicBoolean();", "",
        "  SandboxToolSet(List<Map<String, Object>> tools, LocalSandbox owned) {", "    this.tools = tools;", "    this.owned = owned;", "  }", "",
        "  /** The tool set: Rust operation tools bound to the sandbox's handle. */",
        "  public List<Map<String, Object>> tools() {", "    return tools;", "  }", "",
        "  /** Closes the sandbox the tool set owns, once; a sandbox the caller passed stays open. */",
        "  @Override", "  public void close() {", "    if (owned != null && closed.compareAndSet(false, true)) owned.close();", "  }", "}", ""])}


# ---------------------------------------------------------------------------------------------------------------------
# TypeScript
# ---------------------------------------------------------------------------------------------------------------------

TS_OPTION_TYPES = {"name": "string", "description": "string", "requires_approval": "boolean", "read_only": "boolean",
                   "return_direct": "boolean", "raw_handles": "boolean", "secret_inputs": "string[]", "unfoldable": "boolean",
                   "unfold_strategy": '"zip" | "cartesian_product"', "output_schema": "JsonObject", "mutates": "boolean",
                   "parallel_safe": "boolean", "parameters": "JsonObject", "agent_instance": "Agent"}
TS_HANDLER = {False: "(arguments_: JsonValue, signal?: AbortSignal) => unknown | Promise<unknown>", True: "HostSubagentHandler"}


def typescript(spec) -> str:
    _check_python_factories()
    L = []
    for name, typ, named, agent, options in FACTORIES:
        fields = "; ".join(f"{o}?: {TS_OPTION_TYPES[o]}" for o in options)
        L += ["", f"/** Builds a {typ} from a host function: the module form of its constructor (Python's {name} decorator); options are the constructor's. */"]
        # Rust's tool.schema_from_signature names the primitive: the name option, else the function's name.
        inferred = (f"  const {{ name }} = invokeRustOperation<ops.ToolSchemaFromSignatureResponse>(Op.ToolSchemaFromSignature, "
                    f"{{ name: options.name, entity_type: \"{name}\", function: {{ name: execute{'?' if agent else ''}.name }} }} as unknown as JsonObject);")
        if agent:
            L += [f"export function {name}(execute?: {TS_HANDLER[agent]}, options: {{ {fields} }} = {{}}): {typ} {{", inferred,
                  f"  return new {typ}({{ ...options, name: name as string, ...(execute === undefined ? {{}} : {{ execute }}) }});", "}"]
        else:
            L += [f"export function {name}(execute: {TS_HANDLER[agent]}, options: {{ {fields} }} = {{}}): {typ} {{", inferred,
                  f"  return new {typ}({{ ...options, name: name as string, execute }});", "}"]
    union = " | ".join(SANDBOXES)
    fields = "; ".join(f"{camel(k)}?: {' | '.join(json.dumps(x) for x in v['enum']) if 'enum' in v else {'str': 'string', 'int': 'number'}[_scalar(v)]}"
                       for k, v in _resolve_options(spec))
    payload = ", ".join(f"{k}: options.{camel(k)}" for k, _ in _resolve_options(spec))
    L += ["", "/**", " * Calls Rust operation sandbox.tools and returns Rust's filesystem tool set bound to a sandbox: sandboxOrPath is a",
          " * LocalSandbox, ProcessSandbox or KernelSandbox, or the root directory of a new LocalSandbox (options.rootDir when omitted).",
          " * A sandbox opened here is owned by the returned tool set.", " */",
          f"export function filesystemTools(sandboxOrPath?: {union} | string | null, options: {{ rootDir?: string }} = {{}}): SandboxToolSet {{",
          "  const client = new IshClient();",
          "  // The host fact (is it a sandbox or a path) goes to Rust, which refuses a value that is neither.",
          "  requireValue(\"sandbox_or_path\", sandboxOrPath, undefined, [sandboxOrPath == null, typeof sandboxOrPath === \"string\", sandboxOrPath instanceof Object].some(Boolean));",
          "  const owned = sandboxOrPath instanceof Object ? undefined : new LocalSandbox({ rootDir: (sandboxOrPath ?? options.rootDir) as string });",
          "  const handle = ((owned ?? sandboxOrPath) as unknown as { handle: string }).handle; // the Rust sandbox handle the sandbox owns",
          "  let tools: readonly Tool[];",
          "  try {",
          "    tools = bindRustOperationTools(client, client.invoke<ops.SandboxToolsResponse>(Op.SandboxTools, { handle }).tools as unknown as Tool[]);",
          "  } catch (error) {",
          "    owned?.close(); // the sandbox opened here has no owner when Rust refuses the tool set",
          "    throw error;",
          "  }",
          "  return new (SandboxToolSet as unknown as new (tools: readonly Tool[], owned: LocalSandbox | undefined) => SandboxToolSet)(tools, owned);",
          "}", "",
          f"/** {TOOLSET_DOC.replace('filesystem_tools', 'filesystemTools')} */",
          "export class SandboxToolSet {", "  private closed = false;", "",
          "  private constructor(", "    /** The tool set: Rust operation tools bound to the sandbox's handle. */",
          "    readonly tools: readonly Tool[],", "    private readonly owned: LocalSandbox | undefined,", "  ) {}", "",
          "  /** Closes the sandbox the tool set owns, once; a sandbox the caller passed stays open. */",
          "  close(): void {", "    if (this.closed) return;", "    this.closed = true;", "    this.owned?.close();", "  }", "}", "", "/**",
          " * Calls Rust operation persistence.resolve on the process-wide native library: nothing or a SQLite path or `sqlite:` DSN",
          " * opens a store (in memory when omitted), returned as a new PersistenceStore owning it; an open PersistenceStore is",
          " * returned as it is. Rust refuses other backends; an omitted option keeps Rust's default.", " */",
          f"export function resolvePersistence(persistence?: string | PersistenceStore | null, options: {{ {fields} }} = {{}}): PersistenceStore {{",
          "  const client = new IshClient();",
          "  const existing = persistence instanceof PersistenceStore ? persistence : undefined;",
          "  const resolved = client.invoke<ops.PersistenceResolveResponse>(Op.PersistenceResolve, {",
          "    handle: existing?.handle,", "    path: existing ? undefined : (persistence as string | null | undefined),",
          f"    {payload},", "  });",
          "  return resolved.created ? PersistenceStore.fromHandle(client, resolved.handle) : (existing as PersistenceStore);", "}"]
    return "\n".join(L)
