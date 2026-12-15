"""LocalSandbox, ProcessSandbox and KernelSandbox in Go, C#, Java and TypeScript (Python has them in python_spec).

One class description (below) is rendered by every target: a class that owns a Rust sandbox handle created by
`sandbox.create` on the process-wide native library, whose methods call the Rust `sandbox.*` operations. The
constructor options, the method parameters and their optionality come from the operation schemas, never from this file;
the three classes differ only in the options they accept and the create fields they fix:

  LocalSandbox    every sandbox.create option
  ProcessSandbox  the limits (process_sandbox is fixed true)
  KernelSandbox   the limits and network (kernel_isolation is fixed true; network also applies to each execute)
"""

from __future__ import annotations

from spec import camel, pascal

CLASSES = {
    "LocalSandbox": {
        "options": ["root_dir", "default_timeout", "max_cpu_seconds", "max_memory_bytes", "strict_cpu", "strict_memory",
                    "process_sandbox", "kernel_isolation", "network"],
        "fixed": {}, "execute_network": False, "backend": False,
        "doc": "A sandbox rooted at a directory: every sandbox.create option is a constructor option."},
    "ProcessSandbox": {
        "options": ["root_dir", "max_memory_bytes", "max_cpu_seconds", "default_timeout", "strict_cpu", "strict_memory"],
        "fixed": {"process_sandbox": True}, "execute_network": False, "backend": False,
        "doc": "A sandbox whose commands run under Rust's process-sandbox limits."},
    "KernelSandbox": {
        "options": ["root_dir", "network", "max_memory_bytes", "max_cpu_seconds", "default_timeout", "strict_cpu", "strict_memory"],
        "fixed": {"kernel_isolation": True}, "execute_network": True, "backend": True,
        "doc": "A sandbox whose commands run under the operating system's kernel isolation."},
}
# The sandbox.* operations the classes forward, in order: (member name, operation).
OPERATIONS = [("read_file", "sandbox.read_file"), ("write_file", "sandbox.write_file"), ("edit_file", "sandbox.edit_file"),
              ("delete", "sandbox.delete"), ("ls", "sandbox.ls"), ("glob", "sandbox.glob"), ("grep", "sandbox.grep")]
EXECUTE = "sandbox.execute"
# Response fields of sandbox.create the classes expose: (member, create-response field, nullable).
PROPERTIES = [("root_dir", False), ("default_timeout", False), ("max_cpu_seconds", True), ("max_memory_bytes", True)]


def _kind(prop: dict) -> str:
    t = prop.get("type")
    t = next(x for x in t if x != "null") if isinstance(t, list) else t
    return {"string": "str", "integer": "int", "number": "num", "boolean": "bool"}[t]


def model(spec) -> dict:
    """The classes' members from the Rust schemas: options [(name, kind)], members [(name, op, [(param, kind, required)])]."""
    def request(op):
        return spec.schemas[op]["request_schema"]

    create = request("sandbox.create")["properties"]
    used = {o for c in CLASSES.values() for o in c["options"]}
    assert used <= set(create), sorted(used - set(create))
    assert set(CLASSES["LocalSandbox"]["options"]) == set(create), "LocalSandbox takes every sandbox.create option"
    assert all(set(c["fixed"]) <= set(create) for c in CLASSES.values())
    kinds = {k: _kind(v) for k, v in create.items()}

    def params(op, skip=("handle",)):
        req = request(op)
        need = set(req.get("required") or ())
        return [(k, _kind(v), k in need) for k, v in req["properties"].items() if k not in skip]

    members = [(name, op, params(op)) for name, op in OPERATIONS]
    execute = [p for p in params(EXECUTE, skip=("handle", "network"))]
    assert [p[0] for p in execute] == ["command", "timeout"], execute
    assert "network" in request(EXECUTE)["properties"]
    for field, _ in PROPERTIES:
        assert field in spec.schemas["sandbox.create"]["response_schema"]["properties"], field
    assert "kernel_isolation_backend" in spec.schemas["sandbox.create"]["response_schema"]["properties"]
    order = {op: list(request(op)["properties"]) for _, op in OPERATIONS} | {EXECUTE: list(request(EXECUTE)["properties"]), "sandbox.create": list(create)}
    return {"kinds": kinds, "members": members, "execute": execute, "classes": CLASSES, "order": order}


def _doc(text: str) -> str:
    return text


# ---------------------------------------------------------------------------------------------------------------------
# Go
# ---------------------------------------------------------------------------------------------------------------------

GO_TYPES = {"str": "string", "int": "int64", "num": "float64", "bool": "bool"}


def _go_param(kind: str, required: bool) -> str:
    return GO_TYPES[kind] if required else "*" + GO_TYPES[kind]


def go(spec, banner: str) -> str:
    m = model(spec)
    out = [banner, "", "package ish", ""]
    for name, c in CLASSES.items():
        opts = c["options"]
        sig = ", ".join(f"{camel(o)} {_go_param(m['kinds'][o], False)}" for o in opts)
        pairs = [(pascal(o), camel(o)) for o in opts] + [(pascal(k), "&fixedTrue") for k in c["fixed"]]
        width = max(len(k) for k, _ in pairs) + 1
        literal = [f"\t\t{(k + ':').ljust(width)} {v}," for k, v in pairs]
        out += [f"// {name} is a Rust-owned sandbox rooted at a directory. {c['doc']} It owns a Rust sandbox handle created on the",
                "// process-wide native library; Close releases it.",
                f"type {name} struct {{",
                "\tc       *Client",
                "\tcreated *SandboxCreateResponse"]
        if c["execute_network"]:
            out += ["\tnetwork *bool"]
        out += ["\tonce    sync.Once", "}", "",
                f"// New{name} calls Rust operation 'sandbox.create'; an omitted option keeps Rust's default.",
                f"func New{name}({sig}) (*{name}, error) {{",
                "\tc, err := processClient()", "\tif err != nil {", "\t\treturn nil, err", "\t}"]
        if c["fixed"]:
            out += ["\tfixedTrue := true"]
        out += ["\tcreated, err := c.SandboxCreate(SandboxCreateRequest{", *literal, "\t})",
                "\tif err != nil {", "\t\treturn nil, err", "\t}",
                f"\treturn &{name}{{c: c, created: created{', network: network' if c['execute_network'] else ''}}}, nil", "}", ""]
        out += [f"// Close releases the Rust sandbox handle (operation 'handle.close') once; later calls do nothing.",
                f"func (s *{name}) Close() error {{", "\tvar err error", "\ts.once.Do(func() {",
                "\t\t_, err = s.c.HandleClose(HandleCloseRequest{Handle: s.created.Handle})", "\t})", "\treturn err", "}", "",
                f"// sandboxHandle is the Rust sandbox handle {name} owns (FilesystemTools binds the tools to it).",
                f"func (s *{name}) sandboxHandle() string {{", "\treturn s.created.Handle", "}", ""]
        for field, nullable in PROPERTIES:
            t = {"root_dir": "string", "default_timeout": "float64"}.get(field, "*int64")
            out += [f"// {pascal(field)} is the '{field}' of the creating operation's response.",
                    f"func (s *{name}) {pascal(field)}() {t} {{", f"\treturn s.created.{pascal(field)}", "}", ""]
        if c["backend"]:
            out += ["// IsolationBackend is the kernel isolation backend Rust detected; nil when none is available.",
                    f"func (s *{name}) IsolationBackend() *string {{", "\treturn s.created.KernelIsolationBackend", "}", ""]
        for member, op, params in m["members"]:
            ps = ", ".join(f"{camel(p)} {_go_param(k, r)}" for p, k, r in params)
            fields = ", ".join(f"{pascal(p)}: {camel(p)}" for p, _, _ in params)
            sep = ", " if fields else ""
            out += [f"// {pascal(member)} calls Rust operation '{op}' and returns the response's 'output' field.",
                    f"func (s *{name}) {pascal(member)}({ps}) (string, error) {{",
                    f"\tout, err := s.c.{pascal(op)}({pascal(op)}Request{{Handle: s.created.Handle{sep}{fields}}})",
                    "\tif err != nil {", "\t\treturn \"\", err", "\t}", "\treturn out.Output, nil", "}", ""]
        net = "\t\tNetwork: s.network,\n" if c["execute_network"] else ""
        out += [f"// ExecuteAsync calls Rust operation 'sandbox.execute' and returns the future of the command's output.",
                f"func (s *{name}) ExecuteAsync(command string, timeout *float64) *Future[string] {{",
                "\treturn Go(func() (string, error) {",
                "\t\tout, err := s.c.SandboxExecute(SandboxExecuteRequest{",
                "\t\t\tHandle: s.created.Handle, Command: command, Timeout: timeout,"]
        if c["execute_network"]:
            out += ["\t\t\tNetwork: s.network,"]
        out += ["\t\t})", "\t\tif err != nil {", "\t\t\treturn \"\", err", "\t\t}", "\t\treturn out.Output, nil", "\t})", "}", ""]
    text = "\n".join(out)
    return text.replace('package ish\n', 'package ish\n\nimport "sync"\n', 1)


# ---------------------------------------------------------------------------------------------------------------------
# C#
# ---------------------------------------------------------------------------------------------------------------------

CS_TYPES = {"str": "string", "int": "long", "num": "double", "bool": "bool"}


def _cs_param(kind: str, required: bool) -> str:
    return CS_TYPES[kind] if required else CS_TYPES[kind] + "?"


def csharp(spec, banner: str) -> str:
    m = model(spec)
    out = [banner, "", "#nullable enable", "using System;", "using System.Threading;", "using System.Threading.Tasks;", "",
           "namespace Ish.Harness;", ""]
    for name, c in CLASSES.items():
        opts = c["options"]
        sig = ", ".join(f"{_cs_param(m['kinds'][o], False)} {camel(o)} = null" for o in opts)
        init = ", ".join(f"{pascal(o)} = {camel(o)}" for o in opts)
        init += "".join(f", {pascal(k)} = true" for k in c["fixed"])
        out += [f"/// <summary>{c['doc']} It owns a Rust sandbox handle created on the process-wide native library; Dispose releases it.</summary>",
                f"public sealed class {name} : IDisposable", "{",
                "    private readonly IshClient client;", "    private readonly SandboxCreateResponse created;"]
        if c["execute_network"]:
            out += ["    private readonly bool? network;"]
        out += ["    private int disposed;", "",
                f"    /// <summary>Calls Rust operation 'sandbox.create'; an omitted option keeps Rust's default.</summary>",
                f"    public {name}({sig})", "    {", "        client = Functions.ProcessClient;",
                f"        created = client.SandboxCreate(new SandboxCreateRequest {{ {init} }});"]
        if c["execute_network"]:
            out += ["        this.network = network;"]
        out += ["    }", "",
                "    /// <summary>Releases the Rust sandbox handle (operation 'handle.close'); later calls do nothing.</summary>",
                "    public void Dispose()", "    {",
                "        if (Interlocked.Exchange(ref disposed, 1) == 0) client.HandleClose(new HandleCloseRequest { Handle = created.Handle });",
                "    }", "",
                "    /// <summary>The Rust sandbox handle this sandbox owns (Functions.FilesystemTools binds the tools to it).</summary>",
                "    internal string SandboxHandle => created.Handle;", ""]
        for field, nullable in PROPERTIES:
            t = {"root_dir": "string", "default_timeout": "double"}.get(field, "long?")
            out += [f"    /// <summary>The '{field}' of the creating operation's response.</summary>",
                    f"    public {t} {pascal(field)} => created.{pascal(field)};", ""]
        if c["backend"]:
            out += ["    /// <summary>The kernel isolation backend Rust detected; null when none is available.</summary>",
                    "    public string? IsolationBackend => created.KernelIsolationBackend;", ""]
        for member, op, params in m["members"]:
            ps = ", ".join(f"{_cs_param(k, r)} {camel(p)}" + ("" if r else " = null") for p, k, r in sorted(params, key=lambda x: not x[2]))
            init = ", ".join(f"{pascal(p)} = {camel(p)}" for p, _, _ in params)
            out += [f"    /// <summary>Calls Rust operation '{op}' and returns the response's 'output' field.</summary>",
                    f"    public string {pascal(member)}({ps}) => client.{pascal(op)}(new {pascal(op)}Request {{ Handle = created.Handle, {init} }}).Output;", ""]
        net = ", Network = network" if c["execute_network"] else ""
        out += ["    /// <summary>Calls Rust operation 'sandbox.execute' and returns the command's output.</summary>",
                "    public async Task<string> ExecuteAsync(string command, double? timeout = null) =>",
                f"        (await client.SandboxExecuteAsync(new SandboxExecuteRequest {{ Handle = created.Handle, Command = command, Timeout = timeout{net} }}).ConfigureAwait(false)).Output;",
                "}", ""]
    return "\n".join(out)


# ---------------------------------------------------------------------------------------------------------------------
# Java
# ---------------------------------------------------------------------------------------------------------------------

JAVA_TYPES = {"str": "String", "int": "Long", "num": "Double", "bool": "Boolean"}


def _java_new(request: str, keys: list[str], given: dict[str, str]) -> str:
    """`new <request>(...)` of a request whose members are all optional: the given ones set, every other one absent."""
    return f"new {request}({', '.join(f'Optional.ofNullable({given[k]})' if k in given else 'Optional.empty()' for k in keys)})"


def java(spec, banner: str) -> dict[str, str]:
    m = model(spec)
    files = {}
    for name, c in CLASSES.items():
        opts = c["options"]
        sig = ", ".join(f"{JAVA_TYPES[m['kinds'][o]]} {camel(o)}" for o in opts)
        create = _java_new("SandboxCreateRequest", m["order"]["sandbox.create"], {**{o: camel(o) for o in opts}, **{k: "true" for k in c["fixed"]}})
        out = [banner, "package io.github.ishharness;", "", "import java.util.Optional;",
               "import java.util.concurrent.CompletableFuture;", "import java.util.concurrent.atomic.AtomicBoolean;", "",
               f"/** {c['doc']} It owns a Rust sandbox handle created on the process-wide native library; close releases it. */",
               f"public final class {name} implements AutoCloseable {{",
               "  private final IshClient client;", "  private final SandboxCreateResponse created;"]
        if c["execute_network"]:
            out += ["  private final Boolean network;"]
        out += ["  private final AtomicBoolean closed = new AtomicBoolean();", "",
                "  /** Calls Rust operation 'sandbox.create'; a null option keeps Rust's default. */",
                f"  public {name}({sig}) {{", "    this.client = Functions.processClient();",
                f"    this.created = client.sandboxCreate({create});"]
        if c["execute_network"]:
            out += ["    this.network = network;"]
        out += ["  }", "", "  /** Calls Rust operation 'sandbox.create' with every option left to Rust. */",
                f"  public {name}() {{", f"    this({', '.join('null' for _ in opts)});", "  }", "",
                "  /** Releases the Rust sandbox handle (operation 'handle.close'); later calls do nothing. */",
                "  @Override", "  public void close() {",
                "    if (closed.compareAndSet(false, true)) client.handleClose(new HandleCloseRequest(Optional.of(created.handle())));",
                "  }", "",
                "  /** The Rust sandbox handle this sandbox owns (Functions.filesystemTools binds the tools to it). */",
                "  String sandboxHandle() {", "    return created.handle();", "  }", ""]
        for field, nullable in PROPERTIES:
            t = {"root_dir": "String", "default_timeout": "double"}.get(field, "Long")
            out += [f"  /** The '{field}' of the creating operation's response. */",
                    f"  public {t} {camel(field)}() {{", f"    return created.{camel(field)}();", "  }", ""]
        if c["backend"]:
            out += ["  /** The kernel isolation backend Rust detected; null when none is available. */",
                    "  public String isolationBackend() {", "    return created.kernelIsolationBackend();", "  }", ""]
        for member, op, params in m["members"]:
            ordered = sorted(params, key=lambda x: not x[2])
            required = [p for p in ordered if p[2]]
            full = ", ".join(f"{JAVA_TYPES[k]} {camel(p)}" for p, k, _ in ordered)
            call = _java_new(f"{pascal(op)}Request", m["order"][op], {"handle": "created.handle()", **{p: camel(p) for p, _, _ in params}})
            out += [f"  /** Calls Rust operation '{op}' and returns the response's 'output' field. */",
                    f"  public String {camel(member)}({full}) {{",
                    f"    return client.{camel(pascal(op))}({call}).output();", "  }", ""]
            if len(required) != len(ordered):
                short = ", ".join(f"{JAVA_TYPES[k]} {camel(p)}" for p, k, _ in required)
                args = ", ".join(camel(p) if r else "null" for p, _, r in ordered)
                out += [f"  /** {camel(member)} with only its required arguments. */",
                        f"  public String {camel(member)}({short}) {{", f"    return {camel(member)}({args});", "  }", ""]
        execute = _java_new("SandboxExecuteRequest", m["order"][EXECUTE], {"handle": "created.handle()", "command": "command", "timeout": "timeout", **({"network": "network"} if c["execute_network"] else {})})
        out += ["  /** Calls Rust operation 'sandbox.execute' on a worker thread and returns the future of the command's output. */",
                "  public CompletableFuture<String> executeAsync(String command, Double timeout) {",
                f"    return client.sandboxExecuteAsync({execute})",
                "        .thenApply(SandboxExecuteResponse::output);", "  }", "",
                "  /** executeAsync with the sandbox's default timeout. */",
                "  public CompletableFuture<String> executeAsync(String command) {", "    return executeAsync(command, null);", "  }", "}", ""]
        files[f"{name}.java"] = "\n".join(out)
    return files


# ---------------------------------------------------------------------------------------------------------------------
# TypeScript
# ---------------------------------------------------------------------------------------------------------------------

TS_TYPES = {"str": "string", "int": "number", "num": "number", "bool": "boolean"}


def typescript(spec) -> str:
    m = model(spec)
    out = []
    for name, c in CLASSES.items():
        opts = c["options"]
        fields = "; ".join(f"{camel(o)}?: {TS_TYPES[m['kinds'][o]]}" for o in opts)
        payload = ", ".join(f"{o}: req.{camel(o)}" for o in opts) + "".join(f", {k}: true" for k in c["fixed"])
        out += [f"/** {c['doc']} It owns a Rust sandbox handle created on the process-wide native library; close() releases it. */",
                f"export class {name} {{",
                "  private readonly client: IshClient;", "  private readonly handle: string;"]
        # each field of the creating operation's response, kept as Rust returned it (the getters return them)
        stored = [(f, {"root_dir": "string", "default_timeout": "number"}.get(f, "number | null")) for f, _ in PROPERTIES]
        if c["backend"]:
            stored.append(("kernel_isolation_backend", "string | null"))
        out += [f"  private readonly {camel(f)}Value: {t};" for f, t in stored]
        out += ["  private closed = false;"]
        if c["execute_network"]:
            out += ["  private readonly network: boolean | undefined;"]
        out += ["  /** Calls Rust operation sandbox.create; an omitted option keeps Rust's default. */",
                f"  constructor(req: {{ {fields} }} = {{}}) {{", "    this.client = new IshClient();",
                f"    const created = this.client.invoke<ops.SandboxCreateResponse>(Op.SandboxCreate, {{ {payload} }});", "    this.handle = created.handle;"]
        out += [f"    this.{camel(f)}Value = created.{f};" for f, _ in stored]
        if c["execute_network"]:
            out += ["    this.network = req.network;"]
        out += ["  }", "  /** Releases the Rust sandbox handle (operation handle.close); later calls do nothing. */",
                "  close(): void {", "    if (this.closed) return;", "    this.closed = true;",
                "    this.client.handleClose({ handle: this.handle });", "  }"]
        for field, nullable in PROPERTIES:
            t = {"root_dir": "string", "default_timeout": "number"}.get(field, "number | null")
            out += [f"  /** The '{field}' of the creating operation's response. */",
                    f"  get {camel(field)}(): {t} {{", f"    return this.{camel(field)}Value;", "  }"]
        if c["backend"]:
            out += ["  /** The kernel isolation backend Rust detected; null when none is available. */",
                    "  get isolationBackend(): string | null {", "    return this.kernelIsolationBackendValue;", "  }"]
        for member, op, params in m["members"]:
            ps = "; ".join(f"{camel(p)}{'' if r else '?'}: {TS_TYPES[k]}" for p, k, r in params)
            body = ", ".join(f"{p}: req.{camel(p)}" for p, _, _ in params)
            default = "" if any(r for _, _, r in params) else " = {}"
            out += [f"  /** Calls Rust operation {op} and returns the response's 'output' field. */",
                    f"  {camel(member)}(req: {{ {ps} }}{default}): string {{",
                    f"    return this.client.invoke<ops.{pascal(op)}Response>(Op.{pascal(op)}, {{ handle: this.handle, {body} }}).output;", "  }"]
        net = ", network: this.network" if c["execute_network"] else ""
        out += ["  /** Calls Rust operation sandbox.execute off the event loop and resolves to the command's output. */",
                "  async executeAsync(req: { command: string; timeout?: number }): Promise<string> {",
                f"    return (await invokeRustOperationAsync<ops.SandboxExecuteResponse>(Op.SandboxExecute, {{ handle: this.handle, command: req.command, timeout: req.timeout{net} }})).output;",
                "  }", "}", ""]
    return "\n".join(out)
