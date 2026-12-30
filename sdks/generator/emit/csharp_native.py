"""C# native layer: the library loader and the raw FFI binding, generated from sdks/c/include/ish.h and the description's `library` rules.

One binding per entry point the runtime uses: the core set below plus the retained-session open entries of the entry classes and the
persistence connector. Their signatures are parsed from the header, not written by hand.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library as nl  # noqa: E402

from csharp_util import BANNER, camel, pascal  # noqa: E402

CORE = [
    "ish_ffi_abi_version", "ish_ffi_abi_check", "ish_ffi_union_variant", "ish_ffi_envelope_normalize", "ish_ffi_error_details", "ish_ffi_wire_depth", "ish_ffi_host_error",
    "ish_ffi_free", "ish_ffi_call", "ish_ffi_callback_complete", "ish_ffi_callback_fail", "ish_ffi_callback_answers_later", "ish_ffi_callback_on_loop",
    "ish_ffi_callback_chunk", "ish_ffi_cancellation_token_create", "ish_ffi_cancellation_token_cancel_id", "ish_ffi_cancellation_token_release",
    "ish_ffi_cancellation_token_is_cancelled_id", "ish_ffi_cancellation_token_live_count",
    "ish_ffi_spawn_completion", "ish_ffi_host_quiesce", "ish_ffi_host_stream_wait",
]
SCALARS = {"uint64_t": "ulong", "uint32_t": "uint", "int32_t": "int", "int": "int", "void": "void", "size_t": "nuint"}


def strip_comments(text: str) -> str:
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    return re.sub(r"//[^\n]*", "", text)


def parse_header(text: str) -> tuple[dict, dict]:
    """(callback typedefs, functions): name -> (return type, [(type, name)])."""
    text = strip_comments(text)
    callbacks = {}
    for m in re.finditer(r"typedef\s+([\w\s\*]+?)\s*\(\s*\*\s*(\w+)\s*\)\s*\(([^)]*)\)\s*;", text):
        callbacks[m.group(2)] = (m.group(1).strip(), params(m.group(3)))
    functions = {}
    for m in re.finditer(r"(?m)^\s*((?:const\s+)?[A-Za-z_][\w]*(?:\s*\*+)?)\s*\b(ish_ffi_\w+)\s*\(([^)]*)\)\s*;", text):
        functions[m.group(2)] = (m.group(1).strip(), params(m.group(3)))
    return callbacks, functions


def params(text: str) -> list[tuple[str, str]]:
    text = " ".join(text.split())
    if text in ("", "void"):
        return []
    out = []
    for part in text.split(","):
        m = re.match(r"^(.*?)(\w+)$", part.strip())
        if not m:
            raise SystemExit(f"cannot parse the C parameter {part!r}")
        out.append((m.group(1).strip(), m.group(2)))
    return out


def norm(t: str) -> str:
    return " ".join(re.sub(r"\bconst\b", "", t).split()).replace(" *", "*")


def pointer_type(t: str, callbacks: dict) -> str:
    """The C# function-pointer or pointer type of a C type used inside a function pointer or as a pass-through parameter."""
    t = norm(t)
    if t in callbacks:
        ret, ps = callbacks[t]
        inner = ", ".join([pointer_type(pt, callbacks) for pt, _ in ps] + [pointer_type(ret, callbacks)])
        return f"delegate* unmanaged[Cdecl]<{inner}>"
    if t == "char*":
        return "byte*"
    if t.endswith("*"):
        return "void*"
    if t in SCALARS:
        return SCALARS[t]
    raise SystemExit(f"unmapped C type {t!r}")


def wrapper(name: str, ret: str, ps: list, callbacks: dict) -> str:
    short = name.removeprefix("ish_ffi_")
    method = pascal(short)
    decl, args, fixed = [], [], []
    for index, (t, pname) in enumerate(ps):
        cname = camel(pname)
        if re.match(r"^const\s+char\s*\*$", t.strip()):
            decl.append(f"string? {cname}")
            fixed.append(f"fixed (byte* p{index} = Z({cname}))")
            args.append(f"p{index}")
        else:
            decl.append(f"{pointer_type(t, callbacks)} {cname}")
            args.append(cname)
    call = f"_{short}({', '.join(args)})"
    r = norm(ret)
    if r == "char*":
        rtype, body = "string?", f"return Take({call});"
    elif r == "void":
        rtype, body = "void", f"{call};"
    else:
        rtype, body = pointer_type(ret, callbacks), f"return {call};"
    indent = "        "
    lines = []
    for f in fixed:
        lines.append(f"{indent}{f}")
    block = f"{indent}{body}"
    if fixed:
        inner = "\n".join(f"{indent}{'    ' * 0}{f}" for f in fixed)
        return (f"    /// <summary>Wraps {name}.</summary>\n    public static {rtype} {method}({', '.join(decl)})\n    {{\n        Ensure();\n{inner}\n        {{\n            {body}\n        }}\n    }}\n")
    return f"    /// <summary>Wraps {name}.</summary>\n    public static {rtype} {method}({', '.join(decl)})\n    {{\n        Ensure();\n        {body}\n    }}\n"


def native_cs(description: dict, header_text: str) -> str:
    callbacks, functions = parse_header(header_text)
    entries = [c["creator"]["completion_entry"] for c in description["classes"].values() if c["creator"]["kind"] == "entry"] + [description["runtime"]["connector"]["entry"], description["runtime"]["agent"]["sessions"]["entry"]]
    used = CORE + entries
    for name in used:
        if name not in functions:
            raise SystemExit(f"{name} is not declared in sdks/c/include/ish.h")
    fields, binds, wrappers = [], [], []
    for name in used:
        ret, ps = functions[name]
        short = name.removeprefix("ish_ffi_")
        ptypes = [pointer_type(t, callbacks) for t, _ in ps] + [pointer_type(ret, callbacks)]
        fields.append(f"    private static delegate* unmanaged[Cdecl]<{', '.join(ptypes)}> _{short};\n")
        binds.append(f"        _{short} = (delegate* unmanaged[Cdecl]<{', '.join(ptypes)}>)Export(handle, \"{name}\");\n")
        wrappers.append(wrapper(name, ret, ps, callbacks))
    notify = pointer_type("ish_completion_callback", callbacks)
    arms = "".join(f"        [\"{e}\"] = {pascal(e.removeprefix('ish_ffi_'))},\n" for e in entries)
    abi = description["abi"]
    trimmed = json.dumps(nl.TRIM)
    return BANNER + f'''#nullable enable
{nl.comment("//")}
using System.Runtime.InteropServices;
using System.Text;
using Ish.Harness.Errors;

namespace Ish.Harness.Native;

/// <summary>Loads the native ISH library and binds its entry points (sdks/c/include/ish.h).</summary>
internal static unsafe class Library
{{
    /// <summary>The environment variable that names the native library.</summary>
    public const string Env = "{nl.ENV}";

    private static readonly object Gate = new();
    internal static nint _library;
    /// <summary>Set once the library is bound and its ABI checked: until then another thread's first call waits in `Load` (it must never call an unbound entry point).</summary>
    internal static int Ready;
{"".join(fields)}
    private static readonly IReadOnlyDictionary<string, string> Files = new Dictionary<string, string>
    {{
{"".join(f'        ["{s}"] = "{f}",' + chr(10) for s, f in nl.FILES.items())}    }};

    private static readonly IReadOnlyDictionary<string, string> Architectures = new Dictionary<string, string>
    {{
{"".join(f'        ["{m}"] = "{a}",' + chr(10) for m, a in nl.ARCHITECTURES.items())}    }};

    private static readonly IReadOnlyDictionary<string, string> Bundled = new Dictionary<string, string>
    {{
{"".join(f'        ["{s}-{a}"] = "{nl.bundled_relative(s, a)}",' + chr(10) for s, a in nl.PLATFORMS)}    }};

    /// <summary>The operating system key: windows, macos or linux.</summary>
    internal static string OsKey => OperatingSystem.IsWindows() ? "windows" : OperatingSystem.IsMacOS() ? "macos" : "linux";

    /// <summary>The platform file name of the native library.</summary>
    public static string FileName => Files[OsKey];

    /// <summary>The package-relative path of the bundled copy for an operating system key and a processor name, or null.</summary>
    internal static string? BundledRelative(string system, string machine) =>
        Architectures.TryGetValue(machine.ToLowerInvariant(), out var architecture) && Bundled.TryGetValue($"{{system}}-{{architecture}}", out var relative) ? relative : null;

    /// <summary>The characters trimmed from both ends of ISH_NATIVE_LIBRARY, and the only ones: the six ASCII white-space characters
    /// (`Trim()` alone would also remove a no-break space and others, which the other SDKs keep).</summary>
    private static readonly char[] Trimmed = {trimmed}.ToCharArray();

    /// <summary>The trimmed text, or null when nothing is left; a NUL byte fails with `nul_byte`.</summary>
    private static string? Present(string? text)
    {{
        if (text is not null && text.Contains('\\0')) HostErrors.Fail("nul_byte", null);
        var trimmed = text?.Trim(Trimmed);
        return string.IsNullOrEmpty(trimmed) ? null : trimmed;
    }}

    /// <summary>A fully qualified path (on Windows a drive or a share and a root): any other is completed from the current folder or drive.</summary>
    private static bool IsQualified(string path, bool rooted) =>
        OperatingSystem.IsWindows() ? Array.Exists(new[] {{ {", ".join(map(json.dumps, nl.WINDOWS_SHARE_STARTS))} }}, path.StartsWith) || Array.Exists(new[] {{ {", ".join(map(json.dumps, nl.WINDOWS_DRIVE_ROOTS))} }}, root => path.IndexOf(root, StringComparison.Ordinal) == 1) : rooted;

    private static string MustBeFile(string path) =>
        IsQualified(path, Path.Combine(".", path) == path) && new FileInfo(path).Exists ? path : HostErrors.Raise<string>("library_not_found", null, ("path", path));

    /// <summary>The bundled copy beside the application (null when this platform has none or the file is absent). The processor is the
    /// process's (an x64 process on an ARM64 Windows runs the x64 library under emulation), not the operating system's.</summary>
    private static string? BundledCopy()
    {{
        var relative = BundledRelative(OsKey, RuntimeInformation.ProcessArchitecture.ToString());
        var path = relative is null ? null : Path.Combine(AppContext.BaseDirectory, relative);
        return path is not null && new FileInfo(path).Exists ? path : null;
    }}

    /// <summary>The library to load, always by its absolute path (never a bare name the system loader would search for): the value of ISH_NATIVE_LIBRARY (an existing file); else the bundled copy; else library_not_found.</summary>
    internal static string Locate(string? configured)
    {{
        var given = Present(configured);
        if (given is not null) return MustBeFile(given);
        return BundledCopy() ?? HostErrors.Raise<string>("library_not_found", null, ("path", FileName));
    }}

    internal static nint Open(string path)
    {{
        try
        {{
            // Windows: the library's own dependencies are searched for in its folder and the system folders only, never the current folder or PATH.
            return NativeLibrary.Load(path, typeof(Library).Assembly, DllImportSearchPath.SafeDirectories | DllImportSearchPath.UseDllDirectoryForDependencies);
        }}
        catch (Exception error) when (error is DllNotFoundException or BadImageFormatException)
        {{
            return HostErrors.Raise<nint>("library_load_failed", error, ("path", path));
        }}
    }}

    /// <summary>Loads the process's library once, on first use, and checks its ABI version.</summary>
    internal static void Load()
    {{
        lock (Gate)
        {{
            if (_library == 0) Adopt(Locate(Environment.GetEnvironmentVariable(Env)));
        }}
    }}

    private static void Adopt(string path)
    {{
        var handle = Open(path);
        _library = handle;
        try
        {{
            Bind(handle);
            CheckAbi();
            Volatile.Write(ref Ready, 1);
            AppDomain.CurrentDomain.ProcessExit += Quiesce;
        }}
        catch
        {{
            _library = 0;
            NativeLibrary.Free(handle);
            throw;
        }}
    }}

    /// <summary>At process exit Rust stops calling into .NET; a run that is still alive ends with an error first, for whoever waits for it.</summary>
    private static void Quiesce(object? sender, EventArgs exit) => HostQuiesce();

    private static void CheckAbi()
    {{
        Ish.Harness.Runtime.OpenEnvelope(Take(_abi_check({abi['major']}u, {abi['minor']}u)));
    }}

    private static void* Export(nint handle, string name) =>
        NativeLibrary.TryGetExport(handle, name, out var address) ? (void*)address : (void*)HostErrors.Raise<nint>("library_symbol_missing", null, ("symbol", name));

    private static void Bind(nint handle)
    {{
{"".join(binds)}    }}

    private static void Ensure()
    {{
        // The library loads on first use: ISH_NATIVE_LIBRARY, else the bundled copy (no client opens it).
        if (Volatile.Read(ref Ready) == 0) Load();
    }}

    // Copies a string as UTF-8 and appends the NUL terminator C expects.
    private static byte[]? Z(string? text)
    {{
        if (text is null) return null;
        if (text.Contains('\\0')) HostErrors.Fail("nul_byte", null);
        var utf8 = new byte[Encoding.UTF8.GetByteCount(text) + 1];
        Encoding.UTF8.GetBytes(text, 0, text.Length, utf8, 0);
        return utf8;
    }}

    // Takes an owned C string: copies it and frees it with ish_ffi_free.
    private static string? Take(byte* text)
    {{
        if (text == null) return null;
        try
        {{
            return Marshal.PtrToStringUTF8((nint)text);
        }}
        finally
        {{
            _free(text);
        }}
    }}

{chr(10).join(wrappers)}
    private delegate string? OpenEntry(string? payload, {notify} notify, void* userData, uint timeoutMs);

    private static readonly IReadOnlyDictionary<string, OpenEntry> OpenEntries = new Dictionary<string, OpenEntry>
    {{
{arms}    }};

    /// <summary>Runs one retained-session open entry point by name.</summary>
    public static string? OpenCompletion(string entry, string? payload, {notify} notify, void* userData, uint timeoutMs) =>
        OpenEntries.TryGetValue(entry, out var open) ? open(payload, notify, userData, timeoutMs) : Ish.Harness.Runtime.Require<string?>("open_entry", "unknown", null);
}}
'''
