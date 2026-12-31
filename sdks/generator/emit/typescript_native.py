"""The generated native layer of the TypeScript SDK (src/native.ts): library lookup, ABI check and the koffi binding of every
entry point of sdks/c/include/ish.h. Nothing of it is written by hand: the search order, the one-library rule and the texts
come from the runtime description (describe/runtime.json `library`), the prototypes from the header the ABI manifest ships with."""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

from typescript_util import BANNER

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library as lib  # noqa: E402


def _koffi(ctype: str, callbacks: set, result: bool = False) -> str:
    """The koffi type of a C type of ish.h: a callback typedef is a pointer to its prototype, a `void *` user pointer and a
    token pointer are integers (session and token ids), an owned `char *` result is an IshText the binding releases."""
    if ctype in callbacks:
        return f"{ctype} *"
    if ctype == "char *":
        return "IshText" if result else "void *"
    return ctype if ctype in ("void", "const char *", "uint32_t", "uint64_t", "int32_t") else "intptr_t"


def prototypes(header_text: str) -> tuple[list[str], dict[str, str]]:
    """(callback prototypes, entry point prototypes by name) of the header."""
    text = re.sub(r"/\*.*?\*/", "", header_text, flags=re.S)

    def params(raw):
        out = []
        for p in ([] if raw.strip() in ("", "void") else raw.split(",")):
            m = re.match(r"^(.*?)(\w+)$", " ".join(p.split()))
            out.append((m.group(1).strip(), m.group(2)))
        return out

    defs = list(re.finditer(r"typedef\s+(\w+\s*\**)\s*\(\*(\w+)\)\s*\((.*?)\)\s*;", text, flags=re.S))
    names = {m.group(2) for m in defs}

    def sig(ret, name, raw):
        args = ", ".join(f"{_koffi(t, names)} {n}" for t, n in params(raw))
        return f"{_koffi(' '.join(ret.split()), names, True)} {name}({args})"

    callbacks = [sig(m.group(1), m.group(2), m.group(3)) for m in defs]
    body = re.sub(r"typedef[^;]*;", "", text, flags=re.S)
    protos = {m.group(2): sig(m.group(1), m.group(2), m.group(3)) for m in
              re.finditer(r"^\s*([A-Za-z_][\w\s\*]*?)\b(ish_ffi_\w+)\s*\((.*?)\)\s*;", body, flags=re.S | re.M)}
    return callbacks, protos


def native_ts(d: dict, header_text: str) -> str:
    abi = d["abi"]
    callbacks, protos = prototypes(header_text)
    # Node gives Rust no callback (ffi/node_api.rs), so nothing needs a quiesce, and one from a worker that ends would silence every thread.
    del protos["ish_ffi_host_quiesce"]
    host = d["errors"]["host"]
    loader = "".join("  %s: %s,\n" % (json.dumps(code), json.dumps(host[code]["message"]))
                     for code in lib.PRELOAD_CODES)
    trim = "".join("\\x%02x" % ord(c) for c in lib.TRIM)
    cb = ",\n".join(f'  "{c}"' for c in callbacks)
    pr = ",\n".join(f'  {name}: "{sig}"' for name, sig in sorted(protos.items()))
    return BANNER + f'''// The library lookup, the ABI check and the koffi binding of libish_core.
{lib.comment("//")}
import koffi from "koffi";
import {{ statSync }} from "node:fs";
import {{ isAbsolute }} from "node:path";
import {{ fileURLToPath }} from "node:url";
import * as errors from "./error-core.js";

/** The ABI major of libish_core, and the minimum minor. */
export const ABI_MAJOR = {abi["major"]};
export const ABI_MINOR = {abi["minor"]};
const LIBRARY_ENV = "{lib.ENV}";
/** The characters trimmed from both ends of ISH_NATIVE_LIBRARY, and the only ones: the six ASCII white-space characters (String.trim()
 * would also remove a no-break space, a byte order mark and others, which the other SDKs keep). */
const TRIMMED = /^[{trim}]+|[{trim}]+$/g;
const FILES: {{ [system: string]: string }} = {json.dumps(lib.FILES)};
const ARCHITECTURES: {{ [machine: string]: string }} = {json.dumps(lib.ARCHITECTURES)};
const BUNDLED: {{ [platform: string]: string }} = {{
{"".join(f'  "{s}-{a}": "{lib.bundled_relative(s, a)}",' + chr(10) for s, a in lib.PLATFORMS)}}};
const CALLBACKS = [
{cb}
];
const PROTOS: {{ [name: string]: string }} = {{
{pr}
}};

/** The failures the SDK words itself from the catalogue's message (error-codes.json host_codes), never by asking the library (every other
 * host error is Rust's, `hostError` of error-core): the lookup's, raised before a library is open, and the two a library cannot be trusted to word
 * about itself (native_null, envelope_malformed). The message is the catalogue's template with the details filled in. */
const LOADER_MESSAGES: {{ [code: string]: string }} = {{
{loader}}};

export function hostError(code: string, details: {{ [name: string]: string }}, cause?: unknown) {{
  const error = (LOADER_MESSAGES[code] as string).replace(/\\{{(\\w+)\\}}/g, (_, name: string) => details[name] as string);
  return errors.fromEnvelope({{ error, code, details }}, cause);
}}

/** The failure of an answer itself: the loader words it only while no library is loaded, Rust from then on (its answer is read as
 * Rust normalised it). */
export const ofAnswer = {{
  hostError(code: string, cause?: unknown) {{
    if (loaded === undefined) return hostError(code, {{}}, cause);
    return errors.fromEnvelope(JSON.parse((loaded.native.ish_ffi_host_error as NativeFn)(code, null) as string), cause);
  }},
}};

/** A bound entry point of ish.h; an owned `char *` result is returned as a string (null for NULL) and released. */
export type NativeFn = (...args: any[]) => any;
/** The entry points of ish.h the SDK calls, by name, bound at load time. */
export type Native = {{ [name: string]: NativeFn }};
interface Loaded {{ lib: ReturnType<typeof koffi.load>; native: Native; path: string }}
let loaded: Loaded | undefined;
let registerKoffi: (() => void) | undefined;
let freePtr: NativeFn | undefined;

function isFile(path: string): boolean {{
  try {{
    return statSync(path).isFile();
  }} catch {{
    return false;
  }}
}}

/** A fully qualified path (on Windows a drive or a share and a root): any other is completed from the current folder or drive. */
function isQualified(path: string): boolean {{
  const share = {json.dumps(list(lib.WINDOWS_SHARE_STARTS))}.includes(path.slice(0, 2));
  const drive = {json.dumps(list(lib.WINDOWS_DRIVE_ROOTS))}.includes(path.slice(1, 3));
  return process.platform === "win32" ? share || drive : isAbsolute(path);
}}

function mustBeFile(path: string): string {{
  if (path.includes("\\0")) throw hostError("nul_byte", {{}});
  if (!isQualified(path) || !isFile(path)) throw hostError("library_not_found", {{ path }});
  return path;
}}

function systemKey(): string {{
  return process.platform === "win32" ? "windows" : process.platform === "darwin" ? "macos" : "linux";
}}

/** The package-relative path of the bundled copy for an operating system key and a processor name, or undefined. */
export function bundledRelative(system: string, machine: string): string | undefined {{
  return BUNDLED[`${{system}}-${{ARCHITECTURES[machine.toLowerCase()]}}`];
}}

function bundledLibrary(): string | undefined {{
  const relative = bundledRelative(systemKey(), process.arch);
  const path = relative ? fileURLToPath(new URL(`../${{relative}}`, import.meta.url)) : undefined;
  return path && isFile(path) ? path : undefined;
}}

/** The library to load, always by its absolute path (never a bare name the system loader would search for): `configured` (the value of
 * ISH_NATIVE_LIBRARY; blank is none), an existing file; else the bundled copy; else library_not_found. */
export function locateLibrary(configured?: string): string {{
  const given = configured?.replace(TRIMMED, "");
  if (given) return mustBeFile(given);
  const bundled = bundledLibrary();
  if (bundled === undefined) throw hostError("library_not_found", {{ path: FILES[systemKey()] as string }});
  return bundled;
}}

/** On Windows: the system's own text of the call that failed last (FormatMessageW: from the system, its inserts left as they are). koffi keeps
 * the value of GetLastError from one call to the next. */
function lastError(kernel32: ReturnType<typeof koffi.load>): Error {{
  const code: unknown = kernel32.func("uint32_t __stdcall GetLastError()")();
  const text = Buffer.alloc(4096);
  const format = kernel32.func("uint32_t __stdcall FormatMessageW(uint32_t flags, void *source, uint32_t code, uint32_t language, void *text, uint32_t size, void *inserts)");
  const length = format({0x1000 | 0x0200:#x}, null, code, 0, text, text.length / 2, null) as number;
  return new Error(text.toString("utf16le", 0, length * 2).trimEnd());
}}

/** On Windows: opens the library with LoadLibraryExW and the safe search flags (its dependencies are searched for in its folder, the
 * application's folder and the system folders only, never in the current folder or on PATH) and answers what releases that reference.
 * koffi's own load cannot say the flags; once the library is in the process, that load finds it there and searches for nothing.
 * kernel32 is in every process: for its name the system answers the loaded module. A refusal is library_load_failed with the system's
 * own text as its cause; nothing else is tried. */
function searchedSafely(path: string): () => void {{
  const kernel32 = koffi.load("kernel32.dll");
  const module: unknown = kernel32.func("void * __stdcall LoadLibraryExW(str16 path, void *file, uint32_t flags)")(path, null, {lib.WINDOWS_SEARCH:#x});
  if (module === null) throw hostError("library_load_failed", {{ path }}, lastError(kernel32));
  return () => {{
    kernel32.func("int __stdcall FreeLibrary(void *module)")(module);
  }};
}}

function open(path: string): ReturnType<typeof koffi.load> {{
  const release = systemKey() === "windows" ? searchedSafely(path) : undefined;
  try {{
    return koffi.load(path);
  }} catch (error) {{
    throw hostError("library_load_failed", {{ path }}, error);
  }} finally {{
    release?.();
  }}
}}

/** Opens the library at `path` and unloads it again: the system loader's part of loading, without binding or the ABI check (the lookup
 * tests load a copy from a folder whose name is not ASCII). */
export function openAndRelease(path: string): void {{
  open(path).unload();
}}

/** A bound entry point; a string given to it must not hold a NUL, which the C string ABI cannot carry. */
function bind(lib: ReturnType<typeof koffi.load>, name: string): NativeFn {{
  let native: NativeFn;
  try {{
    native = lib.func(PROTOS[name] as string) as NativeFn;
  }} catch {{
    throw hostError("library_symbol_missing", {{ symbol: name }});
  }}
  return (...args) => {{
    if (args.some((arg) => typeof arg === "string" && arg.includes("\\0"))) {{
      throw errors.fromEnvelope(JSON.parse((lib.func(PROTOS.ish_ffi_host_error as string) as NativeFn)("nul_byte", null) as string));
    }}
    return native(...args);
  }};
}}

/** Rust decides whether the library can serve this SDK's ABI (library_abi_mismatch is its answer, normalised by ish_ffi_envelope_normalize
 * like every answer). The library under check is not yet the process's library: when its normalize answers no text (native_null) or text
 * that is not JSON (envelope_malformed), the loader words the failure itself; it never asks that library and never starts the lookup again. */
export function checkAbi(native: Native, major: number, minor: number): void {{
  const answer = native.ish_ffi_envelope_normalize(native.ish_ffi_abi_check(major, minor) as string | null) as string | null;
  if (answer === null) throw ofAnswer.hostError("native_null");
  const envelope = parsed(answer);
  if (!envelope.ok) throw errors.fromEnvelope(envelope);
}}

function parsed(text: string): Parameters<typeof errors.fromEnvelope>[0] & {{ ok: boolean }} {{
  try {{
    return JSON.parse(text);
  }} catch (error) {{
    throw ofAnswer.hostError("envelope_malformed", error);
  }}
}}

function registerTypes(): void {{
  registerKoffi ??= (() => {{
    koffi.disposable("IshText", "str", (ptr: unknown) => freePtr?.(ptr));
    for (const proto of CALLBACKS) koffi.proto(proto);
    return () => undefined;
  }})();
}}

/** The library when it is already loaded (an error raised while it cannot load has no Rust to type its details). */
export function loadedNative(): Native | undefined {{
  return loaded?.native;
}}

/** The process's library, loaded, bound and ABI-checked on first use. */
export function loadNative(): Native {{
  if (loaded) return loaded.native;
  const path = locateLibrary(process.env[LIBRARY_ENV]);
  const lib = open(path);
  try {{
    registerTypes();
    freePtr = bind(lib, "ish_ffi_free");
    const native = Object.fromEntries(Object.keys(PROTOS).map((name) => [name, name === "ish_ffi_free" ? freePtr! : bind(lib, name)])) as Native;
    checkAbi(native, ABI_MAJOR, ABI_MINOR);
    loaded = {{ lib, native, path }};
    return native;
  }} catch (error) {{
    freePtr = undefined;
    lib.unload();
    throw error;
  }}
}}

/** What the loaded library offers Node itself, as a Node-API module: the address of the callback the sessions name, and the wake-up of this
 * environment's event loop, which ends with the environment. */
export interface NodeSide {{ notify: bigint; watch(pump: number, wake: () => void): bigint }}

export function nodeSide(): NodeSide {{
  const {{ path }} = loaded as Loaded;
  const module = {{ exports: {{}} as Partial<NodeSide> }};
  try {{
    process.dlopen(module, path);
  }} catch (error) {{
    throw errors.hostError("library_load_failed", {{ path }}, error);
  }}
  // The library's module is empty when Node does not offer what it needs.
  if (module.exports.watch === undefined) throw errors.hostError("library_load_failed", {{ path }});
  return module.exports as NodeSide;
}}
'''
