"""C# native layer: the library loader and the raw FFI binding, generated from sdks/c/include/ish.h and the description's `library` rules.

One binding per entry point the runtime uses: the core set below plus the retained-session open entries of the entry classes and the
persistence connector. Their signatures are parsed from the header, not written by hand.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "targets"))
import native_library as nl  # noqa: E402

from csharp_util import BANNER, camel, pascal  # noqa: E402

CORE = [
    "ish_ffi_abi_version", "ish_ffi_free", "ish_ffi_call", "ish_ffi_callback_complete", "ish_ffi_callback_fail", "ish_ffi_callback_reject_async",
    "ish_ffi_callback_chunk", "ish_ffi_cancellation_token_create", "ish_ffi_cancellation_token_cancel_id", "ish_ffi_cancellation_token_release",
    "ish_ffi_spawn_completion",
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
    entries = [c["entry"] for c in description["entry_classes"]] + [description["connector"]["entry"]]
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
    return BANNER + f'''#nullable enable
{"".join("// " + line + chr(10) for line in nl.ORDER)}
using System.Runtime.InteropServices;
using System.Text;

namespace Ish.Harness.Native;

/// <summary>Loads the native ISH library and binds its entry points (sdks/c/include/ish.h).</summary>
internal static unsafe class Library
{{
    /// <summary>The environment variable that names the native library.</summary>
    public const string Env = "{nl.ENV}";

    private static readonly object Gate = new();
    private static nint _library;
    private static string? _path;
{"".join(fields)}
    /// <summary>The platform file name of the native library.</summary>
    public static string FileName => OperatingSystem.IsWindows() ? "{nl.FILES['windows']}"
        : OperatingSystem.IsMacOS() ? "{nl.FILES['macos']}" : "{nl.FILES['linux']}";

    /// <summary>The trimmed text, or null when it is empty or blank.</summary>
    private static string? Present(string? text) => string.IsNullOrWhiteSpace(text) ? null : text.Trim();

    /// <summary>The library ISH_NATIVE_LIBRARY names (null when unset); it must be an existing file.</summary>
    private static string? Configured()
    {{
        var configured = Present(Environment.GetEnvironmentVariable(Env));
        return configured is null || new FileInfo(configured).Exists ? configured : Errors.Host<string>(null, $"{nl.NOT_FILE.replace('%s', '{configured}')}");
    }}

    /// <summary>The library to load: the explicit path, else the environment's, else the platform file name, which the system loader finds
    /// (the copy bundled next to the assembly first).</summary>
    private static string Locate(string? explicitPath) => Present(explicitPath) ?? Configured() ?? FileName;

    private static nint Open(string path)
    {{
        try
        {{
            return NativeLibrary.Load(path, typeof(Library).Assembly, null);
        }}
        catch (Exception error) when (error is DllNotFoundException or BadImageFormatException)
        {{
            return Errors.Host<nint>(null, error.Message + "{nl.HINT}", error);
        }}
    }}

    /// <summary>Loads the process's library (the first load decides) and checks its ABI version.</summary>
    public static void Load(string? explicitPath)
    {{
        lock (Gate)
        {{
            if (_library != 0) Reuse(Present(explicitPath));
            else Adopt(Locate(explicitPath));
        }}
    }}

    private static void Adopt(string path)
    {{
        var handle = Open(path);
        try
        {{
            Bind(handle);
            CheckAbi();
        }}
        catch
        {{
            NativeLibrary.Free(handle);
            throw;
        }}
        _library = handle;
        _path = path;
    }}

    private static void CheckAbi()
    {{
        var abi = _abi_version();
        if (abi >> 16 != {abi['major']}u || (abi & 0xFFFF) < {abi['minor']}u)
            Errors.Fail(null, $"unsupported ISH ABI version 0x{{abi:X8}}; this SDK needs major {abi['major']}, minor >= {abi['minor']}");
    }}

    /// <summary>A later explicit path must name the file already loaded; the system loader answers that by handing back the same module.</summary>
    private static void Reuse(string? asked)
    {{
        if (asked is not null && !Same(asked))
            Errors.Fail(null, $"{nl.ALREADY.replace('%s', '{_path}', 1).replace('%s', '{asked}', 1)}");
    }}

    private static bool Same(string path)
    {{
        var found = NativeLibrary.TryLoad(path, out var module);
        if (found) NativeLibrary.Free(module);
        return found && module == _library;
    }}

    private static void* Export(nint handle, string name) =>
        NativeLibrary.TryGetExport(handle, name, out var address) ? (void*)address : (void*)Errors.Host<nint>(null, $"missing ISH native symbol '{{name}}'");

    private static void Bind(nint handle)
    {{
{"".join(binds)}    }}

    private static void Ensure()
    {{
        if (Volatile.Read(ref _library) == 0) Errors.Fail(null, "the native ISH library is not loaded");
    }}

    // Copies a string as UTF-8 and appends the NUL terminator C expects.
    private static byte[]? Z(string? text)
    {{
        if (text is null) return null;
        if (text.Contains('\\0')) Errors.Fail("invalid_argument", "text contains a NUL byte");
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
        OpenEntries.TryGetValue(entry, out var open) ? open(payload, notify, userData, timeoutMs) : Errors.Host<string?>(null, $"unknown open entry point {{entry}}");
}}
'''
